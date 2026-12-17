use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use agentdictate_core::{JobId, PasteShortcut, Settings};
use agentdictate_linux::{
    audio_ducking::{PlaybackDucker, SystemPactl},
    clipboard::{ClipboardContent, ClipboardError, ClipboardSelection, SelectionOwner},
    command::{PlatformExecutable, PlatformTool, SystemCommandRunner},
    focus::{FocusError, observe_x11_focus},
    injection::{PasteInjector, wait_for_released_modifiers},
    paste::{
        DeliveryAction, DeliveryFailure, DeliveryObservation, PasteDelivery, ShortcutMode,
        X11FocusObservation, resolve_focus_target,
    },
    recorder::{PwRecordRecorder, Recording, RecordingStatus},
};
use agentdictate_runtime::{
    Deliverer, DeliveryDisposition, DeliveryMethod, ExternalError, ObservedFocus, Recorder,
    RecordingJob,
};

use crate::captured_audio::AudioLevels;
use crate::opus_encoder::OpusEncoder;
use crate::{CaptureEnd, CapturedRecording, DaemonDeliverer, RecorderEvent, RecordingController};

const RECORDER_START_TIMEOUT: Duration = Duration::from_secs(10);
const RECORDER_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a recording stopped for transcription keeps capturing. People
/// often press stop while their last word still sounds, and capture
/// otherwise ends at the press, clipping it. The overlay leaves its
/// recording look at the press; only the capture runs on. Esc and Quit do
/// not wait.
const STOP_TAIL: Duration = Duration::from_millis(300);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long reading the focused window may take outside a paste.
const FOCUS_OBSERVATION_TIMEOUT: Duration = Duration::from_millis(250);
/// How long a paste the user asked for waits for them to let go of the
/// shortcut's modifier keys.
const MODIFIER_RELEASE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// How long after the paste key press a target may take to request the
/// text and still count as having taken the paste. The chord itself takes
/// 50–75 ms of this.
const PASTE_REQUEST_WINDOW: Duration = Duration::from_millis(150);
/// How often the recorder owner checks the active recording.
const SUPERVISION_TICK: Duration = Duration::from_millis(500);
/// A microphone that delivers no audio this long has stalled. Bluetooth
/// headsets pause for 1–2 s when they switch profiles.
const STALL_AFTER: Duration = Duration::from_secs(3);

/// What the recorder owner watches for while a recording runs.
#[derive(Clone, Copy, Debug)]
struct RecorderLimits {
    /// From the "Stop recording after" setting; `None` when it is off.
    max_duration: Option<Duration>,
    stall_after: Duration,
    tick: Duration,
}

/// The recording the owner thread supervises. At most one event is
/// reported for it; the daemon answers by stopping or preserving it.
struct ActiveRecording {
    job_id: JobId,
    /// For the maximum length only; the recording's own length comes from
    /// its WAV.
    started_at: Instant,
    recording: Recording,
    limits: RecorderLimits,
    /// The file size when it last grew, and when.
    last_growth: (u64, Instant),
    reported: bool,
    /// Encodes the upload while the recording runs; `None` when ffmpeg
    /// could not start, so the saved WAV is encoded at transcription.
    encoder: Option<OpusEncoder>,
}

impl ActiveRecording {
    fn supervise(&mut self, events: &Sender<RecorderEvent>) {
        if self.reported {
            return;
        }
        let job_id = self.job_id;
        let event = match self.recording.status() {
            Ok(RecordingStatus::Exited { status }) => {
                tracing::warn!(%job_id, %status, "recorder exited without being stopped");
                Some(RecorderEvent::Exited { job_id })
            }
            Ok(RecordingStatus::Capturing { bytes }) if bytes > self.last_growth.0 => {
                self.last_growth = (bytes, Instant::now());
                None
            }
            Ok(RecordingStatus::Capturing { .. })
                if self.last_growth.1.elapsed() >= self.limits.stall_after =>
            {
                tracing::warn!(%job_id, "the microphone stopped delivering audio");
                Some(RecorderEvent::Stalled { job_id })
            }
            Ok(RecordingStatus::Capturing { .. }) => None,
            Err(error) => {
                tracing::warn!(%job_id, %error, "recorder status unavailable");
                None
            }
        }
        .or_else(|| {
            self.limits
                .max_duration
                .filter(|max_duration| self.started_at.elapsed() >= *max_duration)
                .map(|_| RecorderEvent::MaxDurationReached { job_id })
        });
        if let Some(event) = event {
            self.reported = true;
            let _ = events.send(event);
        }
    }
}

pub struct SystemRecordingController {
    recorder: RecorderOwner,
    ducker: PlaybackDucker,
    settings: Settings,
    stall_after: Duration,
    tick: Duration,
    /// `STOP_TAIL`, except in tests.
    stop_tail: Duration,
}

enum RecorderOwnerCommand {
    Start {
        job_id: JobId,
        audio_path: PathBuf,
        encode_opus: bool,
        deadline: Instant,
        limits: RecorderLimits,
        reply: SyncSender<Result<(), String>>,
    },
    Finish {
        job_id: JobId,
        /// How long capture continues before the recorder is interrupted.
        tail: Duration,
        deadline: Instant,
        reply: SyncSender<Result<CapturedRecording, String>>,
    },
    Shutdown,
}

/// Owns every dictation's `pw-record` child from one daemon-lifetime thread.
/// Linux ties `PR_SET_PDEATHSIG` to the thread that forks, so spawning from
/// per-client IPC threads would make a successful request kill its own
/// recorder on return. Only the Setup screen's microphone test spawns
/// `pw-record` on an IPC thread, because it also stops it before replying.
/// The thread also starts each recording's `OpusEncoder`, supervises the
/// active recording, and reports its exit, stall, or maximum length as a
/// `RecorderEvent`. It never waits for the daemon: the daemon holds its lock
/// while it waits for this thread, including through a stop's tail.
struct RecorderOwner {
    commands: SyncSender<RecorderOwnerCommand>,
    worker: Option<JoinHandle<()>>,
}

impl RecorderOwner {
    fn start(
        recorder: PwRecordRecorder,
        ffmpeg: PlatformExecutable,
        pactl: SystemPactl,
        events: Sender<RecorderEvent>,
    ) -> Self {
        let (commands, receiver) = sync_channel(0);
        let worker = std::thread::Builder::new()
            .name("agentdictate-recorder-owner".into())
            .spawn(move || recorder_owner_loop(&recorder, &ffmpeg, &pactl, &receiver, &events))
            .expect("recorder owner thread should start");
        Self {
            commands,
            worker: Some(worker),
        }
    }

    fn begin(
        &self,
        job_id: JobId,
        audio_path: PathBuf,
        encode_opus: bool,
        deadline: Instant,
        limits: RecorderLimits,
    ) -> Result<(), ExternalError> {
        let (reply, response) = sync_channel(0);
        self.commands
            .send(RecorderOwnerCommand::Start {
                job_id,
                audio_path,
                encode_opus,
                deadline,
                limits,
                reply,
            })
            .map_err(|_| ExternalError::new("the recorder owner is unavailable"))?;
        response
            .recv()
            .map_err(|_| ExternalError::new("the recorder owner stopped before replying"))?
            .map_err(ExternalError::new)
    }

    fn finish(
        &self,
        job_id: JobId,
        tail: Duration,
        deadline: Instant,
    ) -> Result<CapturedRecording, ExternalError> {
        let (reply, response) = sync_channel(0);
        self.commands
            .send(RecorderOwnerCommand::Finish {
                job_id,
                tail,
                deadline,
                reply,
            })
            .map_err(|_| ExternalError::new("the recorder owner is unavailable"))?;
        response
            .recv()
            .map_err(|_| ExternalError::new("the recorder owner stopped before replying"))?
            .map_err(ExternalError::new)
    }
}

impl Drop for RecorderOwner {
    fn drop(&mut self) {
        let _ = self.commands.send(RecorderOwnerCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn recorder_owner_loop(
    recorder: &PwRecordRecorder,
    ffmpeg: &PlatformExecutable,
    pactl: &SystemPactl,
    commands: &Receiver<RecorderOwnerCommand>,
    events: &Sender<RecorderEvent>,
) {
    let mut active: Option<ActiveRecording> = None;
    let mut next_check = Instant::now();
    loop {
        let command = match &active {
            None => match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => return,
            },
            Some(_) => {
                match commands.recv_timeout(next_check.saturating_duration_since(Instant::now())) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        };
        match command {
            Some(RecorderOwnerCommand::Start {
                job_id,
                audio_path,
                encode_opus,
                deadline,
                limits,
                reply,
            }) => {
                let result = if active.is_some() {
                    Err("a recorder process is already active".to_owned())
                } else {
                    let started_at = Instant::now();
                    recorder
                        .start(&audio_path, deadline)
                        .map_err(|error| error.to_string())
                        .map(|recording| {
                            active = Some(ActiveRecording {
                                job_id,
                                started_at,
                                recording,
                                limits,
                                last_growth: (0, Instant::now()),
                                reported: false,
                                encoder: None,
                            });
                            next_check = Instant::now() + limits.tick;
                        })
                };
                let started = result.is_ok();
                let _ = reply.send(result);
                // Started after the reply, so they never delay the recording.
                if started && let Some(recording) = &mut active {
                    if encode_opus {
                        recording.encoder = OpusEncoder::start(ffmpeg, &audio_path)
                            .inspect_err(|error| {
                                tracing::warn!(%job_id, %error, "could not encode during the recording; the saved audio will be encoded");
                            })
                            .ok();
                    }
                    log_source(job_id, pactl.clone());
                }
            }
            Some(RecorderOwnerCommand::Finish {
                job_id,
                tail,
                deadline,
                reply,
            }) => {
                let mut finalized = None;
                let result = match active.take() {
                    None => Err("the recorder process is not active".to_owned()),
                    Some(recording) if recording.job_id != job_id => {
                        let active_job = recording.job_id;
                        active = Some(recording);
                        Err(format!(
                            "the active recorder belongs to {active_job}, not {job_id}"
                        ))
                    }
                    Some(ActiveRecording {
                        recording, encoder, ..
                    }) => {
                        // The encoder finishes only once pw-record finalized
                        // the WAV, tail included; a failed stop drops, and so
                        // kills, it.
                        recording
                            .stop(tail, deadline)
                            .map(|artifact| {
                                // Opened before the reply: a discard may
                                // delete the file once it has the reply.
                                finalized = File::open(&artifact.path).ok();
                                CapturedRecording {
                                    duration_seconds: artifact.audio_seconds(),
                                    encoding: encoder.map(OpusEncoder::finish),
                                }
                            })
                            .map_err(|error| error.to_string())
                    }
                };
                let _ = reply.send(result);
                if let Some(mut wav) = finalized {
                    log_levels(job_id, &mut wav);
                }
            }
            Some(RecorderOwnerCommand::Shutdown) => return,
            None => {}
        }
        if let Some(recording) = &mut active
            && Instant::now() >= next_check
        {
            recording.supervise(events);
            next_check = Instant::now() + recording.limits.tick;
        }
    }
}

/// Logs which microphone `pw-record` follows, from its own thread: pactl
/// may take up to its 1 s deadline and must never delay a recording.
fn log_source(job_id: JobId, pactl: SystemPactl) {
    let spawned = std::thread::Builder::new()
        .name("agentdictate-recording-source".into())
        .spawn(move || match pactl.default_source() {
            Ok(source) => tracing::info!(%job_id, %source, "recording source"),
            Err(error) => tracing::warn!(%job_id, %error, "could not read the recording source"),
        });
    if let Err(error) = spawned {
        tracing::warn!(%job_id, %error, "could not read the recording source");
    }
}

/// Logs a finalized recording's length and levels, never its audio, so a
/// quiet, clipping, or wrong microphone shows in the log.
fn log_levels(job_id: JobId, wav: &mut File) {
    match AudioLevels::scan(wav) {
        Ok(levels) => tracing::info!(
            %job_id,
            audio_seconds = levels.seconds(),
            peak_dbfs = levels.peak_dbfs(),
            rms_dbfs = levels.rms_dbfs(),
            clipped_samples = levels.clipped_samples(),
            clipped_fraction = levels.clipped_fraction(),
            "recording levels"
        ),
        Err(error) => tracing::warn!(%job_id, %error, "could not read the recording's levels"),
    }
}

impl SystemRecordingController {
    /// Creates the daemon's recorder and the channel its recording events
    /// arrive on. Opening the ducker restores an output volume that a
    /// previous daemon left ducked when it died.
    #[must_use]
    pub fn for_system(
        settings: &Settings,
        ducking_state_file: &Path,
    ) -> (Self, Receiver<RecorderEvent>) {
        Self::new(
            settings,
            "pw-record",
            PlatformExecutable::discover(PlatformTool::Ffmpeg),
            SystemPactl::discover(),
            PlaybackDucker::open(SystemPactl::discover(), ducking_state_file),
        )
    }

    fn new(
        settings: &Settings,
        recorder_program: impl Into<PathBuf>,
        ffmpeg: PlatformExecutable,
        pactl: SystemPactl,
        ducker: PlaybackDucker,
    ) -> (Self, Receiver<RecorderEvent>) {
        let (events, receiver) = channel();
        let controller = Self {
            recorder: RecorderOwner::start(
                PwRecordRecorder::new(SystemCommandRunner, recorder_program),
                ffmpeg,
                pactl,
                events,
            ),
            ducker,
            settings: settings.clone(),
            stall_after: STALL_AFTER,
            tick: SUPERVISION_TICK,
            stop_tail: STOP_TAIL,
        };
        (controller, receiver)
    }

    #[cfg(test)]
    fn for_programs(
        settings: &Settings,
        state_directory: &Path,
        recorder_program: &Path,
        ffmpeg: PlatformExecutable,
    ) -> (Self, Receiver<RecorderEvent>) {
        Self::new(
            settings,
            recorder_program,
            ffmpeg,
            // No pactl, so tests never query the session's sound server.
            SystemPactl::at(PlatformExecutable::at(
                PlatformTool::Pactl,
                state_directory.join("no-pactl"),
            )),
            PlaybackDucker::open(
                SystemPactl::discover(),
                state_directory.join("ducking.json"),
            ),
        )
    }

    fn limits(&self) -> RecorderLimits {
        RecorderLimits {
            max_duration: (self.settings.max_recording_seconds > 0)
                .then(|| Duration::from_secs(u64::from(self.settings.max_recording_seconds))),
            stall_after: self.stall_after,
            tick: self.tick,
        }
    }
}

impl Recorder for SystemRecordingController {
    fn start(&mut self, job: &RecordingJob) -> Result<(), ExternalError> {
        // Ducking only hands its work to a worker, so the recorder starts at
        // once while the output fades down beside it.
        self.ducker.duck(&self.settings);
        let started = self.recorder.begin(
            job.id,
            job.audio_path.clone(),
            !job.is_audio_only(),
            Instant::now() + RECORDER_START_TIMEOUT,
            self.limits(),
        );
        if started.is_err() {
            self.ducker.restore();
        }
        started
    }

    fn abort_start(&mut self, job: &RecordingJob) -> Result<(), ExternalError> {
        let result = self
            .recorder
            .finish(
                job.id,
                Duration::ZERO,
                Instant::now() + RECORDER_STOP_TIMEOUT,
            )
            .map(|_| ());
        // Ducking is a best-effort side effect and must never survive a failed
        // durable Recording checkpoint, even when recorder finalization fails.
        self.ducker.restore();
        result
    }
}

impl RecordingController for SystemRecordingController {
    fn finish(
        &mut self,
        job: &RecordingJob,
        end: CaptureEnd,
    ) -> Result<CapturedRecording, ExternalError> {
        let tail = match end {
            CaptureEnd::Transcribe => self.stop_tail,
            CaptureEnd::Now => Duration::ZERO,
        };
        let result = self
            .recorder
            .finish(job.id, tail, Instant::now() + RECORDER_STOP_TIMEOUT);
        self.ducker.restore();
        result
    }

    fn update_settings(&mut self, settings: &Settings) {
        self.settings = settings.clone();
        if !settings.audio_ducking_enabled {
            self.ducker.restore();
        }
    }
}

/// Reads the active X11 window before a paste; tests substitute a fake.
type FocusReader = fn(Instant) -> Result<X11FocusObservation, FocusError>;

/// The X selections a delivery publishes to; tests substitute a fake.
trait Selections: Send {
    /// Serves `content` on exactly `selections` once the X server confirms
    /// AgentDictate owns them.
    fn publish_content(
        &mut self,
        content: ClipboardContent,
        selections: &[ClipboardSelection],
        deadline: Instant,
    ) -> Result<(), ClipboardError>;

    /// When an application requested the published content at or after `since`,
    /// waiting until `until` for it.
    fn content_requested_since(&self, since: Instant, until: Instant) -> Option<Instant>;
}

impl Selections for SelectionOwner {
    fn publish_content(
        &mut self,
        content: ClipboardContent,
        selections: &[ClipboardSelection],
        deadline: Instant,
    ) -> Result<(), ClipboardError> {
        SelectionOwner::publish_content(self, content, selections, deadline)
    }

    fn content_requested_since(&self, since: Instant, until: Instant) -> Option<Instant> {
        SelectionOwner::content_requested_since(self, since, until)
    }
}

pub struct SystemDeliverer {
    /// Serves the published text until the next delivery or until another
    /// application takes the selection, so a target that reads
    /// asynchronously never finds it empty.
    selections: Box<dyn Selections>,
    focus: FocusReader,
    injector: PasteInjector,
    shortcut_mode: ShortcutMode,
    wayland_session: bool,
}

impl SystemDeliverer {
    #[must_use]
    pub fn for_environment(paste_shortcut: PasteShortcut) -> Self {
        Self {
            selections: Box::new(SelectionOwner::new()),
            focus: observe_x11_focus,
            injector: PasteInjector::new(),
            shortcut_mode: paste_shortcut.into(),
            wayland_session: std::env::var("XDG_SESSION_TYPE")
                .is_ok_and(|session| session.eq_ignore_ascii_case("wayland")),
        }
    }

    fn focus_target(
        &self,
        deadline: Instant,
    ) -> Result<agentdictate_linux::paste::FocusTarget, ExternalError> {
        match (self.focus)(deadline) {
            Ok(observation) => Ok(resolve_focus_target(
                self.wayland_session,
                Some(observation),
            )),
            Err(_) if self.wayland_session => Ok(resolve_focus_target(true, None)),
            Err(error) => Err(ExternalError::new(error.to_string())),
        }
    }

    fn publish_delivery(
        &mut self,
        job: &RecordingJob,
        deadline: Instant,
    ) -> Result<(), ClipboardError> {
        if job.is_audio_only() {
            return self.selections.publish_content(
                ClipboardContent::File(job.audio_path.clone()),
                &[ClipboardSelection::Clipboard],
                deadline,
            );
        }
        let selections: &[ClipboardSelection] = match self.shortcut_mode {
            // Automatic mode's Shift+Insert pastes the primary selection in
            // terminals and the clipboard everywhere else.
            ShortcutMode::Auto => &[ClipboardSelection::Primary, ClipboardSelection::Clipboard],
            ShortcutMode::Standard | ShortcutMode::Terminal => &[ClipboardSelection::Clipboard],
        };
        self.selections.publish_content(
            ClipboardContent::Text(job.final_text.clone()),
            selections,
            deadline,
        )
    }

    /// Pastes with exactly one injected shortcut. Every failure before that
    /// shortcut is `NotSent`, so the content can be delivered again safely.
    fn paste(&mut self, job: &RecordingJob) -> DeliveryDisposition {
        let deadline = Instant::now() + DELIVERY_TIMEOUT;
        // Shift+Insert does not reliably populate clipboardData.files in
        // Electron/Chromium on Linux, so audio file paste uses Ctrl+V unless
        // the user explicitly configured Terminal (Ctrl+Shift+V).
        let shortcut_mode = if job.is_audio_only() {
            match self.shortcut_mode {
                ShortcutMode::Auto | ShortcutMode::Standard => ShortcutMode::Standard,
                ShortcutMode::Terminal => ShortcutMode::Terminal,
            }
        } else {
            self.shortcut_mode
        };
        let mut delivery = PasteDelivery::new(shortcut_mode);
        let mut copied_this_attempt = false;
        // Time per stage, logged with the submitted paste.
        let (mut focus_time, mut clipboard_time) = (Duration::ZERO, Duration::ZERO);
        loop {
            let next = match delivery.action() {
                DeliveryAction::ObserveFocus => {
                    if Instant::now() >= deadline {
                        delivery.advance(DeliveryObservation::DeadlineReached)
                    } else {
                        let started = Instant::now();
                        let observed = self.focus_target(deadline);
                        focus_time += started.elapsed();
                        match observed {
                            Ok(target) => delivery.advance(DeliveryObservation::Focus(target)),
                            Err(error) => {
                                return DeliveryDisposition::NotSent {
                                    copied_to_clipboard: copied_this_attempt,
                                    reason: format!(
                                        "could not find the focused window, so nothing was pasted: {error}"
                                    ),
                                };
                            }
                        }
                    }
                }
                DeliveryAction::PublishClipboard => {
                    let started = Instant::now();
                    let published = self.publish_delivery(job, deadline);
                    clipboard_time += started.elapsed();
                    if let Err(error) = published {
                        let kind = if job.is_audio_only() {
                            "audio file"
                        } else {
                            "text"
                        };
                        return DeliveryDisposition::NotSent {
                            copied_to_clipboard: false,
                            reason: format!(
                                "could not copy the {kind}, so nothing was pasted: {error}"
                            ),
                        };
                    }
                    copied_this_attempt = true;
                    delivery.advance(DeliveryObservation::ClipboardReady)
                }
                DeliveryAction::InjectPaste { target, shortcut } => {
                    // This is deliberately exactly one injection. Once the
                    // command starts, an error is ambiguous and must not retry.
                    let protocol = target.protocol();
                    let started = Instant::now();
                    let injected = self.injector.inject(shortcut, deadline);
                    let inject_ms = started.elapsed().as_millis() as u64;
                    match injected {
                        Ok(key_pressed) => {
                            // Clipboard managers fetch content as soon as it
                            // is published; only a request after the key
                            // press comes from the paste.
                            let requested = self.selections.content_requested_since(
                                key_pressed,
                                key_pressed + PASTE_REQUEST_WINDOW,
                            );
                            tracing::info!(
                                job_id = %job.id,
                                ?protocol,
                                window_class = target.window_class(),
                                ?shortcut,
                                method = "uinput",
                                focus_ms = focus_time.as_millis() as u64,
                                clipboard_ms = clipboard_time.as_millis() as u64,
                                inject_ms,
                                consumed = requested.is_some(),
                                "paste command submitted"
                            );
                            if let Some(requested) = requested {
                                tracing::info!(
                                    job_id = %job.id,
                                    request_ms =
                                        requested.duration_since(key_pressed).as_millis() as u64,
                                    "target requested the clipboard content"
                                );
                            }
                            delivery.advance(DeliveryObservation::PasteSent {
                                consumed: requested.is_some(),
                            })
                        }
                        Err(error) => {
                            tracing::warn!(
                                ?protocol,
                                ?shortcut,
                                %error,
                                "paste command outcome is ambiguous"
                            );
                            delivery.advance(DeliveryObservation::InjectionFailed)
                        }
                    }
                }
                DeliveryAction::Finished(result) => {
                    return match result.failure {
                        None => DeliveryDisposition::Submitted {
                            copied_to_clipboard: result.copied,
                            paste_triggered: result.paste_triggered,
                            consumed: result.consumed,
                        },
                        Some(DeliveryFailure::InjectionAmbiguous) => {
                            DeliveryDisposition::Ambiguous {
                                copied_to_clipboard: result.copied,
                            }
                        }
                        Some(DeliveryFailure::FocusUnstable) => DeliveryDisposition::NotSent {
                            copied_to_clipboard: result.copied,
                            reason: "the focused window kept changing, so nothing was pasted"
                                .to_owned(),
                        },
                        Some(DeliveryFailure::ClipboardUnavailable) => {
                            DeliveryDisposition::NotSent {
                                copied_to_clipboard: result.copied,
                                reason: "the clipboard was not ready, so nothing was pasted"
                                    .to_owned(),
                            }
                        }
                    };
                }
            };
            if matches!(next, DeliveryAction::Finished(_)) {
                continue;
            }
        }
    }
}

impl DaemonDeliverer for SystemDeliverer {
    fn copy_text(&mut self, text: &str) -> Result<(), ExternalError> {
        self.selections
            .publish_content(
                ClipboardContent::Text(text.to_owned()),
                &[ClipboardSelection::Clipboard],
                Instant::now() + DELIVERY_TIMEOUT,
            )
            .map_err(|error| ExternalError::new(error.to_string()))
    }

    fn update_settings(&mut self, settings: &Settings) {
        self.shortcut_mode = settings.paste_shortcut.into();
    }
}

impl Deliverer for SystemDeliverer {
    fn wait_for_released_keys(&mut self) {
        if !wait_for_released_modifiers(MODIFIER_RELEASE_TIMEOUT) {
            tracing::warn!("a modifier key is still held; pasting anyway");
        }
    }

    fn observe_focus(&mut self) -> ObservedFocus {
        match self.focus_target(Instant::now() + FOCUS_OBSERVATION_TIMEOUT) {
            Ok(target) => target
                .x11_window()
                .map_or(ObservedFocus::Wayland, ObservedFocus::X11),
            Err(_) => ObservedFocus::Unknown,
        }
    }

    fn deliver(
        &mut self,
        job: &RecordingJob,
        method: DeliveryMethod,
    ) -> Result<DeliveryDisposition, ExternalError> {
        Ok(match method {
            DeliveryMethod::Paste => self.paste(job),
            DeliveryMethod::CopyOnly => {
                let copied = if job.is_audio_only() {
                    self.selections
                        .publish_content(
                            ClipboardContent::File(job.audio_path.clone()),
                            &[ClipboardSelection::Clipboard],
                            Instant::now() + DELIVERY_TIMEOUT,
                        )
                        .map_err(|error| ExternalError::new(error.to_string()))
                } else {
                    self.copy_text(&job.final_text)
                };
                match copied {
                    Ok(()) => DeliveryDisposition::Submitted {
                        copied_to_clipboard: true,
                        paste_triggered: false,
                        consumed: false,
                    },
                    Err(error) => {
                        let kind = if job.is_audio_only() {
                            "audio file"
                        } else {
                            "text"
                        };
                        DeliveryDisposition::NotSent {
                            copied_to_clipboard: false,
                            reason: format!("could not copy the {kind}: {error}"),
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Write,
        os::unix::fs::PermissionsExt,
        sync::{Arc, Mutex},
        thread,
    };

    use agentdictate_core::{JobId, JobStage};
    use agentdictate_runtime::{DeliveryStatus, Recorder};
    use chrono::Utc;
    use tempfile::tempdir;

    use evdev::{Device as EvdevReader, EventType as EvdevEventType, KeyCode as EvdevKeyCode};

    /// Grabs the given injector's own uinput device (EVIOCGRAB) so injected
    /// chords are consumed by the test instead of reaching the live desktop.
    /// Targeting the injector's node keeps this unambiguous even while a real
    /// agentdictated daemon (with an identically named device) is running.
    /// `None` when this environment creates the device but exposes no
    /// grabbable node for it (e.g. CI containers without udev); callers skip.
    fn grab_injection_device(injector: &mut PasteInjector) -> Option<EvdevReader> {
        let node = injector.device_node()?;
        // udev applies the session ACL to a fresh uinput node asynchronously;
        // retry the open briefly instead of failing on the race.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut reader = loop {
            match EvdevReader::open(&node) {
                Ok(reader) => break reader,
                Err(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        };
        reader.grab().ok()?;
        reader.set_nonblocking(true).ok()?;
        Some(reader)
    }

    /// Written straight to stderr because libtest hides `eprintln!` output of
    /// passing tests.
    fn skip(test: &str) {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED {test}: no grabbable uinput paste keyboard"
        );
    }

    fn injected_key_events(reader: &mut EvdevReader, expected: usize) -> Vec<(EvdevKeyCode, i32)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        while events.len() < expected && Instant::now() < deadline {
            match reader.fetch_events() {
                Ok(batch) => events.extend(
                    batch
                        .filter(|event| event.event_type() == EvdevEventType::KEY)
                        .map(|event| (EvdevKeyCode::new(event.code()), event.value())),
                ),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("reading injected events failed: {error}"),
            }
        }
        events
    }

    /// Records publications instead of owning the desktop's selections, and
    /// reports every paste as requested by its target.
    #[derive(Clone, Default)]
    struct FakeSelections {
        published: Arc<Mutex<Vec<Publication>>>,
    }

    type Publication = (ClipboardContent, Vec<ClipboardSelection>);

    impl Selections for FakeSelections {
        fn publish_content(
            &mut self,
            content: ClipboardContent,
            selections: &[ClipboardSelection],
            _deadline: Instant,
        ) -> Result<(), ClipboardError> {
            self.published
                .lock()
                .unwrap()
                .push((content, selections.to_vec()));
            Ok(())
        }

        fn content_requested_since(&self, since: Instant, _until: Instant) -> Option<Instant> {
            Some(since)
        }
    }

    fn ready_job(directory: &std::path::Path, final_text: &str) -> RecordingJob {
        let now = Utc::now();
        RecordingJob {
            options: None,
            id: JobId::new(),
            started_at: now,
            updated_at: now,
            stage: JobStage::ReadyToDeliver,
            audio_path: directory.join("recording.wav"),
            duration_seconds: 1.0,
            transcription_model: "test".to_owned(),
            raw_transcript: final_text.to_lowercase(),
            final_text: final_text.to_owned(),
            copied_to_clipboard: false,
            paste_triggered: false,
            delivery_status: DeliveryStatus::NotAttempted,
            error_message: None,
            failure: None,
        }
    }

    #[test]
    fn successful_paste_command_is_reported_as_submitted() {
        if !std::path::Path::new("/dev/uinput").exists() {
            skip("successful_paste_command_is_reported_as_submitted");
            return;
        }
        let mut injector = PasteInjector::new();
        let Some(mut reader) = grab_injection_device(&mut injector) else {
            skip("successful_paste_command_is_reported_as_submitted");
            return;
        };
        let directory = tempdir().unwrap();
        let selections = FakeSelections::default();
        let mut deliverer = SystemDeliverer {
            selections: Box::new(selections.clone()),
            focus: |_| {
                Ok(X11FocusObservation {
                    window_id: 42,
                    window_class: "chatgpt Chatgpt".to_owned(),
                    focused: true,
                })
            },
            injector,
            shortcut_mode: ShortcutMode::Standard,
            wayland_session: false,
        };
        let job = ready_job(directory.path(), "Submitted words.");

        let disposition = deliverer.deliver(&job, DeliveryMethod::Paste).unwrap();

        assert_eq!(
            disposition,
            DeliveryDisposition::Submitted {
                copied_to_clipboard: true,
                paste_triggered: true,
                consumed: true,
            }
        );
        assert_eq!(
            *selections.published.lock().unwrap(),
            [(
                ClipboardContent::Text(job.final_text.clone()),
                vec![ClipboardSelection::Clipboard]
            )]
        );
        assert_eq!(
            injected_key_events(&mut reader, 4),
            vec![
                (EvdevKeyCode::KEY_LEFTCTRL, 1),
                (EvdevKeyCode::KEY_V, 1),
                (EvdevKeyCode::KEY_V, 0),
                (EvdevKeyCode::KEY_LEFTCTRL, 0),
            ],
        );
    }

    #[test]
    fn automatic_delivery_to_a_terminal_publishes_both_selections_before_one_universal_paste() {
        if !std::path::Path::new("/dev/uinput").exists() {
            skip(
                "automatic_delivery_to_a_terminal_publishes_both_selections_before_one_universal_paste",
            );
            return;
        }
        let mut injector = PasteInjector::new();
        let Some(mut reader) = grab_injection_device(&mut injector) else {
            skip(
                "automatic_delivery_to_a_terminal_publishes_both_selections_before_one_universal_paste",
            );
            return;
        };
        let directory = tempdir().unwrap();
        let selections = FakeSelections::default();
        let mut deliverer = SystemDeliverer {
            selections: Box::new(selections.clone()),
            focus: |_| {
                Ok(X11FocusObservation {
                    window_id: 84,
                    window_class: "xterm XTerm".to_owned(),
                    focused: true,
                })
            },
            injector,
            shortcut_mode: ShortcutMode::Auto,
            wayland_session: true,
        };
        let job = ready_job(directory.path(), "Terminal transcript.");

        let disposition = deliverer.deliver(&job, DeliveryMethod::Paste).unwrap();

        assert_eq!(
            disposition,
            DeliveryDisposition::Submitted {
                copied_to_clipboard: true,
                paste_triggered: true,
                consumed: true,
            }
        );
        assert_eq!(
            *selections.published.lock().unwrap(),
            [(
                ClipboardContent::Text(job.final_text.clone()),
                vec![ClipboardSelection::Primary, ClipboardSelection::Clipboard]
            )]
        );
        assert_eq!(
            injected_key_events(&mut reader, 4),
            vec![
                (EvdevKeyCode::KEY_LEFTSHIFT, 1),
                (EvdevKeyCode::KEY_INSERT, 1),
                (EvdevKeyCode::KEY_INSERT, 0),
                (EvdevKeyCode::KEY_LEFTSHIFT, 0),
            ],
        );
    }

    use super::*;

    #[test]
    fn recorder_survives_the_ipc_worker_thread_that_started_it() {
        let directory = tempdir().unwrap();
        let recorder = directory.path().join("fake-pw-record");
        let stopped = directory.path().join("stopped");
        fs::write(
            &recorder,
            format!(
                "#!/bin/sh\n\
                 for output do :; done\n\
                 trap 'printf stopped > \"{}\"; exit 0' INT TERM\n\
                 printf 'RIFF\\000\\000\\000\\000WAVEfmt \\020\\000\\000\\000\\001\\000\\001\\000\\200\\076\\000\\000\\000\\175\\000\\000\\002\\000\\020\\000data\\000\\000\\000\\000' > \"$output\"\n\
                 while :; do printf '0000000000000000' >> \"$output\"; sleep 0.01; done\n",
                stopped.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();
        let settings = Settings {
            audio_ducking_enabled: false,
            ..Settings::default()
        };
        let (controller, _events) = SystemRecordingController::for_programs(
            &settings,
            directory.path(),
            &recorder,
            fake_ffmpeg(directory.path()),
        );
        let controller = Arc::new(Mutex::new(controller));
        let job = starting_job(directory.path());
        let starter = {
            let controller = Arc::clone(&controller);
            let job = job.clone();
            thread::spawn(move || controller.lock().unwrap().start(&job))
        };

        starter.join().unwrap().unwrap();
        let observation_deadline = Instant::now() + Duration::from_millis(200);
        while !stopped.exists() && Instant::now() < observation_deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            !stopped.exists(),
            "the recorder inherited the lifetime of a completed IPC thread"
        );

        controller.lock().unwrap().abort_start(&job).unwrap();
        assert!(
            stopped.exists(),
            "checkpoint-failure compensation still reaches the recorder"
        );
    }

    fn starting_job(directory: &std::path::Path) -> RecordingJob {
        let now = Utc::now();
        RecordingJob {
            options: None,
            id: JobId::new(),
            started_at: now,
            updated_at: now,
            stage: JobStage::Starting,
            audio_path: directory.join("recording.wav"),
            duration_seconds: 0.0,
            transcription_model: "test".to_owned(),
            raw_transcript: String::new(),
            final_text: String::new(),
            copied_to_clipboard: false,
            paste_triggered: false,
            delivery_status: DeliveryStatus::NotAttempted,
            error_message: None,
            failure: None,
        }
    }

    /// A fake pw-record that writes a WAV header and first samples, then
    /// runs `then` (shell) until it is interrupted.
    fn fake_pw_record(directory: &std::path::Path, then: &str) -> std::path::PathBuf {
        let recorder = directory.join("fake-pw-record");
        fs::write(
            &recorder,
            format!(
                "#!/bin/sh\n\
                 for output do :; done\n\
                 trap 'exit 0' INT TERM\n\
                 printf 'RIFF\\000\\000\\000\\000WAVEfmt \\020\\000\\000\\000\\001\\000\\001\\000\\200\\076\\000\\000\\000\\175\\000\\000\\002\\000\\020\\000data\\000\\000\\000\\0000000000000000000' > \"$output\"\n\
                 {then}\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();
        recorder
    }

    /// A fake ffmpeg that "encodes" by copying its input.
    fn fake_ffmpeg(directory: &std::path::Path) -> PlatformExecutable {
        crate::opus_encoder::fake_ffmpeg(directory, "exec cat")
    }

    /// Starts one recording with the fakes, supervised every 20 ms.
    fn supervised_recording(
        directory: &std::path::Path,
        settings: &Settings,
        then: &str,
    ) -> (
        SystemRecordingController,
        Receiver<RecorderEvent>,
        RecordingJob,
    ) {
        let recorder = fake_pw_record(directory, then);
        let (mut controller, events) = SystemRecordingController::for_programs(
            settings,
            directory,
            &recorder,
            fake_ffmpeg(directory),
        );
        controller.tick = Duration::from_millis(20);
        controller.stall_after = Duration::from_millis(200);
        let job = starting_job(directory);
        controller.start(&job).unwrap();
        (controller, events, job)
    }

    #[test]
    fn max_duration_is_enforced_for_every_start() {
        let directory = tempdir().unwrap();
        let settings = Settings {
            max_recording_seconds: 1,
            ..quiet_settings()
        };
        let (mut controller, events, job) = supervised_recording(
            directory.path(),
            &settings,
            "while :; do printf '0000000000000000' >> \"$output\"; sleep 0.01; done",
        );

        let event = events.recv_timeout(Duration::from_secs(3)).unwrap();

        assert_eq!(event, RecorderEvent::MaxDurationReached { job_id: job.id });
        controller.finish(&job, CaptureEnd::Transcribe).unwrap();
    }

    #[test]
    fn stalled_recorder_is_reported_once() {
        let directory = tempdir().unwrap();
        let (mut controller, events, job) = supervised_recording(
            directory.path(),
            &quiet_settings(),
            "while :; do sleep 1; done",
        );

        let event = events.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(event, RecorderEvent::Stalled { job_id: job.id });
        assert!(events.recv_timeout(Duration::from_millis(300)).is_err());
        controller.finish(&job, CaptureEnd::Now).unwrap();
    }

    #[test]
    fn recorder_exit_is_reported_without_ipc() {
        let directory = tempdir().unwrap();
        let (mut controller, events, job) =
            supervised_recording(directory.path(), &quiet_settings(), "sleep 0.1");

        let event = events.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(event, RecorderEvent::Exited { job_id: job.id });
        controller.finish(&job, CaptureEnd::Now).unwrap();
    }

    #[test]
    fn a_finished_recording_carries_the_encode_of_exactly_its_audio() {
        let directory = tempdir().unwrap();
        let (mut controller, _events, job) = supervised_recording(
            directory.path(),
            &quiet_settings(),
            "while :; do printf '0123456789abcdef' >> \"$output\"; sleep 0.01; done",
        );
        thread::sleep(Duration::from_millis(200));

        let capture = controller.finish(&job, CaptureEnd::Transcribe).unwrap();
        let (encoded, _) = capture
            .encoding
            .expect("the recording was encoded while it ran")
            .wait(Instant::now() + Duration::from_secs(3))
            .unwrap();

        let audio = fs::read(&job.audio_path).unwrap();
        assert!(encoded.len() > 16 * 10, "only {} bytes", encoded.len());
        assert_eq!(encoded, audio[44..]);
    }

    #[test]
    fn only_a_stop_for_transcription_keeps_capturing_and_the_length_is_the_wav_s() {
        for (end, keeps_capturing) in [(CaptureEnd::Transcribe, true), (CaptureEnd::Now, false)] {
            let directory = tempdir().unwrap();
            let (mut controller, _events, job) = supervised_recording(
                directory.path(),
                &quiet_settings(),
                "while :; do printf '0123456789abcdef' >> \"$output\"; sleep 0.01; done",
            );
            controller.stop_tail = Duration::from_millis(1500);
            let stopped = Instant::now();

            let capture = controller.finish(&job, end).unwrap();

            assert_eq!(
                stopped.elapsed() >= controller.stop_tail,
                keeps_capturing,
                "{end:?}"
            );
            // The fake never writes the data chunk's size, so its samples
            // run from the 44-byte header to the end of the file.
            let samples = fs::metadata(&job.audio_path).unwrap().len() - 44;
            assert_eq!(capture.duration_seconds, samples as f64 / 32_000.0);
        }
    }

    fn quiet_settings() -> Settings {
        Settings {
            audio_ducking_enabled: false,
            ..Settings::default()
        }
    }

    #[test]
    fn audio_only_recording_never_spawns_ffmpeg_encoder() {
        let directory = tempdir().unwrap();
        let ffmpeg_invoked = directory.path().join("ffmpeg-was-invoked");
        let ffmpeg = crate::opus_encoder::fake_ffmpeg(
            directory.path(),
            &format!(
                "printf invoked > \"{}\"; exec cat",
                ffmpeg_invoked.display()
            ),
        );
        let recorder = fake_pw_record(
            directory.path(),
            "while :; do printf '0123456789abcdef' >> \"$output\"; sleep 0.01; done",
        );
        let (mut controller, _events) = SystemRecordingController::for_programs(
            &quiet_settings(),
            directory.path(),
            &recorder,
            ffmpeg,
        );
        controller.stop_tail = Duration::ZERO;
        let mut job = starting_job(directory.path());
        job.options = Some(agentdictate_core::DictationOptions::from_settings(
            &Settings {
                dictation_mode: agentdictate_core::DictationMode::Audio,
                ..Settings::default()
            },
        ));

        controller.start(&job).unwrap();
        thread::sleep(Duration::from_millis(80));
        let capture = controller.finish(&job, CaptureEnd::Transcribe).unwrap();

        assert!(capture.encoding.is_none());
        assert!(
            !ffmpeg_invoked.exists(),
            "audio-only recording must never spawn ffmpeg"
        );
    }

    #[test]
    fn audio_only_copy_only_publishes_wav_file_on_clipboard_selection_only() {
        let directory = tempdir().unwrap();
        let selections = FakeSelections::default();
        let mut deliverer = SystemDeliverer {
            selections: Box::new(selections.clone()),
            focus: |_| {
                Ok(X11FocusObservation {
                    window_id: 42,
                    window_class: "electron Electron".to_owned(),
                    focused: true,
                })
            },
            injector: PasteInjector::new(),
            shortcut_mode: ShortcutMode::Auto,
            wayland_session: false,
        };
        let mut job = ready_job(directory.path(), "");
        job.options = Some(agentdictate_core::DictationOptions::from_settings(
            &Settings {
                dictation_mode: agentdictate_core::DictationMode::Audio,
                ..Settings::default()
            },
        ));

        let disposition = deliverer.deliver(&job, DeliveryMethod::CopyOnly).unwrap();

        assert_eq!(
            disposition,
            DeliveryDisposition::Submitted {
                copied_to_clipboard: true,
                paste_triggered: false,
                consumed: false,
            }
        );
        assert_eq!(
            *selections.published.lock().unwrap(),
            [(
                ClipboardContent::File(job.audio_path),
                vec![ClipboardSelection::Clipboard]
            )]
        );
    }

    #[test]
    fn audio_only_paste_in_auto_mode_publishes_file_on_clipboard_and_sends_ctrl_v() {
        if !std::path::Path::new("/dev/uinput").exists() {
            skip("audio_only_paste_in_auto_mode_publishes_file_on_clipboard_and_sends_ctrl_v");
            return;
        }
        let mut injector = PasteInjector::new();
        let Some(mut reader) = grab_injection_device(&mut injector) else {
            skip("audio_only_paste_in_auto_mode_publishes_file_on_clipboard_and_sends_ctrl_v");
            return;
        };
        let directory = tempdir().unwrap();
        let selections = FakeSelections::default();
        let mut deliverer = SystemDeliverer {
            selections: Box::new(selections.clone()),
            focus: |_| {
                Ok(X11FocusObservation {
                    window_id: 99,
                    window_class: "chromium Chromium".to_owned(),
                    focused: true,
                })
            },
            injector,
            shortcut_mode: ShortcutMode::Auto,
            wayland_session: false,
        };
        let mut job = ready_job(directory.path(), "");
        job.options = Some(agentdictate_core::DictationOptions::from_settings(
            &Settings {
                dictation_mode: agentdictate_core::DictationMode::Audio,
                ..Settings::default()
            },
        ));

        let disposition = deliverer.deliver(&job, DeliveryMethod::Paste).unwrap();

        assert_eq!(
            disposition,
            DeliveryDisposition::Submitted {
                copied_to_clipboard: true,
                paste_triggered: true,
                consumed: true,
            }
        );
        assert_eq!(
            *selections.published.lock().unwrap(),
            [(
                ClipboardContent::File(job.audio_path),
                vec![ClipboardSelection::Clipboard]
            )]
        );
        assert_eq!(
            injected_key_events(&mut reader, 4),
            vec![
                (EvdevKeyCode::KEY_LEFTCTRL, 1),
                (EvdevKeyCode::KEY_V, 1),
                (EvdevKeyCode::KEY_V, 0),
                (EvdevKeyCode::KEY_LEFTCTRL, 0),
            ],
        );
    }
}
