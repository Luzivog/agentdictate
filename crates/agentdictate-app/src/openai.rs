use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex, PoisonError, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use agentdictate_core::{ApiKeyCheck, DictationOptions, FailureKind, Settings};
use agentdictate_linux::command::{
    PlatformCapability, PlatformCommandError, PlatformExecutable, PlatformTool, SystemCommandRunner,
};
use agentdictate_runtime::{ExternalError, RecordingJob, Transcript};

use crate::Transcriber;
use crate::opus_encoder::{FinishingEncode, encode_file};
use reqwest::StatusCode;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::Value;

const OPENAI_API_BASE: &str = "https://api.openai.com/v1";

/// How long resolved addresses are served directly before a background refresh
/// runs on the next lookup.
const DNS_FRESH_TTL: Duration = Duration::from_secs(60);
/// How long stale addresses may still be served immediately while a background
/// lookup refreshes them. A connection failure invalidates the cache at once.
const DNS_STALE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Keep idle pooled connections past typical gaps between dictations.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// OS-level TCP keepalive probes keep NAT mappings alive and detect silently
/// dropped sockets before a dictation stops.
const TCP_KEEPALIVE: Duration = Duration::from_secs(20);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const TCP_KEEPALIVE_RETRIES: u32 = 3;
/// Fail writes on a silently broken TCP connection promptly so the immediate
/// retry runs instead of stalling.
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounds background connection warming started when a recording begins.
const PRECONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Skip redundant preconnect probes right after a recent request or warmup.
const WARM_FRESH_INTERVAL: Duration = Duration::from_secs(25);

/// Container of the audio sent to the transcription endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadFormat {
    /// Opus in WebM, a format OpenAI documents for transcription uploads.
    WebmOpus,
    /// The captured recording itself, about 8x larger.
    Wav,
    /// Lossless FLAC, about half the WAV. Only evaluations upload it.
    Flac,
}

impl UploadFormat {
    const fn file_name(self) -> &'static str {
        match self {
            Self::WebmOpus => "recording.webm",
            Self::Wav => "recording.wav",
            Self::Flac => "recording.flac",
        }
    }

    const fn mime(self) -> &'static str {
        match self {
            Self::WebmOpus => "audio/webm",
            Self::Wav => "audio/wav",
            Self::Flac => "audio/flac",
        }
    }
}

/// Audio payload actually sent to the transcription endpoint: the WebM/Opus
/// encoding of the captured WAV when ffmpeg is available, or the raw WAV
/// bytes as a fallback so a missing encoder can never lose a dictation.
struct UploadAudio {
    bytes: Vec<u8>,
    format: UploadFormat,
    /// How long the upload waited for the encode after the recording stopped.
    encode_ms: Option<u64>,
    /// Whether ffmpeg encoded the audio while it was recorded.
    encoded_during_recording: bool,
}

/// Bounds a hung encoder. ffmpeg normally needs ~13 ms per audio-second, so
/// this only fires when it is stuck; the WAV is uploaded instead.
fn encode_deadline(audio_seconds: f64) -> Instant {
    let scaled = Duration::try_from_secs_f64(audio_seconds.max(0.0) / 2.0).unwrap_or_default();
    Instant::now() + Duration::from_secs(10) + scaled
}

/// Prefers the encode made while the recording ran. When it failed, the
/// saved WAV is encoded now, and without ffmpeg the WAV itself is uploaded.
/// Both encodes share `deadline`.
fn prepare_upload_audio(
    ffmpeg: &PlatformExecutable,
    audio_path: &Path,
    encoding: Option<FinishingEncode>,
    deadline: Instant,
) -> Result<UploadAudio, ExternalError> {
    if let Some(encoding) = encoding {
        match encoding.wait(deadline) {
            Ok((bytes, waited)) => {
                return Ok(UploadAudio {
                    bytes,
                    format: UploadFormat::WebmOpus,
                    encode_ms: Some(waited.as_millis() as u64),
                    encoded_during_recording: true,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "the encode during the recording failed; encoding the saved audio");
            }
        }
    }
    let encode_started = Instant::now();
    match encode_file(ffmpeg, audio_path, deadline) {
        Ok(bytes) => Ok(UploadAudio {
            bytes,
            format: UploadFormat::WebmOpus,
            encode_ms: Some(encode_started.elapsed().as_millis() as u64),
            encoded_during_recording: false,
        }),
        Err(error) => {
            tracing::warn!(%error, "audio compression unavailable; uploading raw WAV");
            wav_upload(audio_path)
        }
    }
}

/// Uploads exactly `format`, with no fallback, so an evaluation compares
/// what it asked for. WebM/Opus uses the production encoder's arguments.
fn forced_upload_audio(
    ffmpeg: &PlatformExecutable,
    audio_path: &Path,
    format: UploadFormat,
    deadline: Instant,
) -> Result<UploadAudio, ExternalError> {
    let encode_started = Instant::now();
    let encoded = match format {
        UploadFormat::Wav => return wav_upload(audio_path),
        UploadFormat::WebmOpus => encode_file(ffmpeg, audio_path, deadline),
        UploadFormat::Flac => encode_flac(ffmpeg, audio_path, deadline),
    };
    let bytes = encoded.map_err(|error| {
        ExternalError::new(format!("Could not encode the audio as {format:?}: {error}"))
    })?;
    Ok(UploadAudio {
        bytes,
        format,
        encode_ms: Some(encode_started.elapsed().as_millis() as u64),
        encoded_during_recording: false,
    })
}

/// Encodes a saved recording as mono FLAC in one ffmpeg run, killed at
/// `deadline`.
fn encode_flac(
    ffmpeg: &PlatformExecutable,
    audio_path: &Path,
    deadline: Instant,
) -> Result<Vec<u8>, PlatformCommandError> {
    let mut arguments = vec![OsString::from("-loglevel"), "error".into(), "-i".into()];
    arguments.push(audio_path.into());
    arguments.extend(["-ac", "1", "-c:a", "flac", "-f", "flac", "pipe:1"].map(OsString::from));
    SystemCommandRunner.run_output(
        PlatformCapability::AudioCompression,
        ffmpeg,
        &arguments,
        deadline,
    )
}

fn wav_upload(audio_path: &Path) -> Result<UploadAudio, ExternalError> {
    let bytes = std::fs::read(audio_path).map_err(|error| {
        ExternalError::new(format!("Could not read the captured recording: {error}"))
    })?;
    Ok(UploadAudio {
        bytes,
        format: UploadFormat::Wav,
        encode_ms: None,
        encoded_during_recording: false,
    })
}

/// Phrases of OpenAI's answers when it could not decode the uploaded audio,
/// lowercase: "Invalid file format. Supported formats: …", "The audio file
/// could not be decoded or its format is not supported.", and "Audio file
/// might be corrupted or unsupported".
const UNDECODABLE_AUDIO_PHRASES: &[&str] = &[
    "invalid file format",
    "could not be decoded",
    "format is not supported",
    "corrupted or unsupported",
];

/// True when OpenAI answered HTTP 400 because it could not decode the
/// uploaded audio or does not support its format. The WAV original is then
/// worth one more attempt; any other 400, such as a prompt too long or an
/// audio too short, would fail the same way again. An error that names
/// another parameter never counts, and one that names the file counts for
/// `invalid_value` or a phrase above.
fn rejects_upload_format(status: StatusCode, body: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let error = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|payload| payload.get("error").cloned());
    let field = |name: &str| {
        error
            .as_ref()
            .and_then(|error| error.get(name))
            .and_then(Value::as_str)
    };
    match field("param") {
        Some("file") if field("code") == Some("invalid_value") => return true,
        Some("file") | None => {}
        Some(_) => return false,
    }
    let message = field("message").unwrap_or(body).to_ascii_lowercase();
    UNDECODABLE_AUDIO_PHRASES
        .iter()
        .any(|phrase| message.contains(phrase))
}

/// Builds the multipart body for one transcription attempt, in the request
/// shape of `gpt-transcribe`: a JSON response, a `languages[]` list and
/// vocabulary `keywords[]`. A multipart form is consumed by sending, so every
/// attempt builds its own.
fn transcription_form(
    request: &TranscriptionRequest<'_>,
    upload: &UploadAudio,
) -> Result<reqwest::blocking::multipart::Form, ExternalError> {
    let file = reqwest::blocking::multipart::Part::bytes(upload.bytes.clone())
        .file_name(upload.format.file_name())
        .mime_str(upload.format.mime())
        .map_err(|error| ExternalError::new(format!("Invalid audio upload: {error}")))?;
    let mut form = reqwest::blocking::multipart::Form::new()
        .text("model", request.model.to_owned())
        .text("response_format", "json")
        .part("file", file);
    let prompt = request.prompt.trim();
    for language in request
        .language
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        form = form.text("languages[]", language.to_owned());
    }
    for keyword in request.keywords {
        form = form.text("keywords[]", keyword.clone());
    }
    if !prompt.is_empty() {
        form = form.text("prompt", prompt.to_owned());
    }
    Ok(form)
}

type LookupFn = Arc<dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

/// In-memory stale-while-revalidate DNS cache for the OpenAI HTTP client.
///
/// Short DNS TTLs combined with lossy upstream resolvers can trigger a 5 s
/// OS resend timeout right when a dictation stops. Serving recently resolved
/// addresses immediately while refreshing them asynchronously keeps DNS off
/// the stop-to-paste path; any connection failure invalidates the cache so IP
/// rotations or network changes self-heal on retry.
struct CachedDnsResolver {
    lookup: LookupFn,
    fresh_ttl: Duration,
    stale_ttl: Duration,
    entries: Arc<Mutex<HashMap<String, DnsEntry>>>,
}

#[derive(Default)]
struct DnsEntry {
    cached: Option<(Vec<SocketAddr>, Instant)>,
    in_flight: Option<Arc<InFlightLookup>>,
}

struct InFlightLookup {
    state: Mutex<InFlightState>,
}

enum InFlightState {
    Pending(Vec<Waker>),
    Ready(Result<Vec<SocketAddr>, String>),
}

impl InFlightLookup {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(InFlightState::Pending(Vec::new())),
        })
    }

    fn complete(&self, result: Result<Vec<SocketAddr>, String>) {
        let wakers = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match std::mem::replace(&mut *state, InFlightState::Ready(result)) {
                InFlightState::Pending(wakers) => wakers,
                InFlightState::Ready(_) => Vec::new(),
            }
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

struct InFlightFuture {
    in_flight: Arc<InFlightLookup>,
}

impl Future for InFlightFuture {
    type Output = Result<Addrs, Box<dyn std::error::Error + Send + Sync>>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &mut *state {
            InFlightState::Pending(wakers) => {
                if !wakers.iter().any(|waker| waker.will_wake(context.waker())) {
                    wakers.push(context.waker().clone());
                }
                Poll::Pending
            }
            InFlightState::Ready(Ok(addrs)) => {
                let addrs: Addrs = Box::new(addrs.clone().into_iter());
                Poll::Ready(Ok(addrs))
            }
            InFlightState::Ready(Err(message)) => {
                Poll::Ready(Err(Box::new(io::Error::other(message.clone()))))
            }
        }
    }
}

impl CachedDnsResolver {
    fn system() -> Self {
        Self::new(
            DNS_FRESH_TTL,
            DNS_STALE_TTL,
            Arc::new(|host| {
                (host, 0)
                    .to_socket_addrs()
                    .map(|addrs| addrs.collect::<Vec<_>>())
            }),
        )
    }

    fn new(fresh_ttl: Duration, stale_ttl: Duration, lookup: LookupFn) -> Self {
        Self {
            lookup,
            fresh_ttl,
            stale_ttl,
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn invalidate_all(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn resolve_host(&self, host: String) -> Resolving {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.entry(host.clone()).or_default();
        if let Some((addrs, resolved_at)) = &entry.cached {
            let age = now.saturating_duration_since(*resolved_at);
            if age < self.fresh_ttl {
                let cached: Addrs = Box::new(addrs.clone().into_iter());
                return Box::pin(std::future::ready(Ok(cached)));
            }
            if age < self.stale_ttl {
                if entry.in_flight.is_none() {
                    let in_flight = self.spawn_lookup(host);
                    entry.in_flight = Some(in_flight);
                }
                let cached: Addrs = Box::new(addrs.clone().into_iter());
                return Box::pin(std::future::ready(Ok(cached)));
            }
        }
        let in_flight = if let Some(existing) = &entry.in_flight {
            Arc::clone(existing)
        } else {
            let created = self.spawn_lookup(host);
            entry.in_flight = Some(Arc::clone(&created));
            created
        };
        Box::pin(InFlightFuture { in_flight })
    }

    fn spawn_lookup(&self, host: String) -> Arc<InFlightLookup> {
        let in_flight = InFlightLookup::new();
        let lookup = Arc::clone(&self.lookup);
        let entries = Arc::clone(&self.entries);
        let worker_flight = Arc::clone(&in_flight);
        let spawned = std::thread::Builder::new()
            .name("agentdictate-dns".into())
            .spawn(move || {
                let result = (lookup)(&host)
                    .and_then(|addrs| {
                        if addrs.is_empty() {
                            Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                format!("no addresses resolved for {host}"),
                            ))
                        } else {
                            Ok(addrs)
                        }
                    })
                    .map_err(|error| error.to_string());
                {
                    let mut map = entries.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(entry) = map.get_mut(&host)
                        && entry
                            .in_flight
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &worker_flight))
                    {
                        entry.in_flight = None;
                        if let Ok(addrs) = &result {
                            entry.cached = Some((addrs.clone(), Instant::now()));
                        }
                    }
                }
                worker_flight.complete(result);
            });
        if let Err(error) = spawned {
            in_flight.complete(Err(format!("could not start DNS lookup thread: {error}")));
        }
        in_flight
    }
}

impl Resolve for CachedDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        self.resolve_host(name.as_str().to_owned())
    }
}

/// The shared HTTP client configuration for OpenAI requests.
fn http_client(dns: Arc<CachedDnsResolver>) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .dns_resolver(dns)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE)
        .tcp_keepalive_interval(TCP_KEEPALIVE_INTERVAL)
        .tcp_keepalive_retries(TCP_KEEPALIVE_RETRIES)
        .tcp_user_timeout(TCP_USER_TIMEOUT)
        .tcp_nodelay(true)
        .http2_adaptive_window(true)
        .build()
        .expect("the rustls HTTP client must be constructible")
}

/// True when a request failed before OpenAI returned any status, so OpenAI
/// cannot have answered it. The total 180 s timeout is excluded: the upload
/// may already be processing, and a second full wait is worse than handing
/// the audio to Recovery.
fn failed_before_status(error: &reqwest::Error) -> bool {
    (error.is_request() || error.is_body()) && (error.is_connect() || !error.is_timeout())
}

pub struct TranscriptionRequest<'a> {
    pub keywords: &'a [String],
    pub audio_path: &'a Path,
    /// The audio encoded while it recorded; `None` encodes `audio_path`.
    pub encoding: Option<FinishingEncode>,
    pub model: &'a str,
    pub language: &'a str,
    pub prompt: &'a str,
    pub duration_seconds: f64,
    /// Uploads exactly this format, without the WAV fallback or retry.
    /// `None` is the production choice: WebM/Opus, or the WAV without
    /// ffmpeg or when OpenAI cannot decode the WebM.
    pub upload_format: Option<UploadFormat>,
}

/// The speech-to-text service boundary; tests substitute a fake.
pub trait SpeechTransport: Clone + Send + 'static {
    fn set_api_key(&mut self, _api_key: &str) {}

    /// Warms DNS and the TLS/HTTP connection in the background while a
    /// recording is active. Must never block.
    fn prepare_connection(&self) {}

    fn transcribe_audio(
        &mut self,
        request: TranscriptionRequest<'_>,
    ) -> Result<String, ExternalError>;
}

/// The production `Transcriber`: sends the recording to the speech transport
/// with the options stored on its job.
#[derive(Clone)]
pub struct TranscriptionPipeline<S> {
    settings: Settings,
    speech: S,
}

impl<S> TranscriptionPipeline<S> {
    #[must_use]
    pub const fn new(settings: Settings, speech: S) -> Self {
        Self { settings, speech }
    }
}

impl<S: SpeechTransport> Transcriber for TranscriptionPipeline<S> {
    /// Transcribes the saved audio. An empty result counts as no speech only
    /// when the audio is near-silent; otherwise the audio is kept for another
    /// attempt, so a misheard dictation is never silently dropped.
    fn transcribe(
        &mut self,
        job: &RecordingJob,
        encoding: Option<FinishingEncode>,
    ) -> Result<Transcript, ExternalError> {
        let options = job
            .options
            .clone()
            .unwrap_or_else(|| DictationOptions::from_settings(&self.settings));
        let keywords = options.keywords();
        let text = match self.speech.transcribe_audio(TranscriptionRequest {
            keywords: &keywords,
            audio_path: &job.audio_path,
            encoding,
            model: &job.transcription_model,
            language: &options.language,
            prompt: &options.context,
            duration_seconds: job.duration_seconds,
            upload_format: None,
        }) {
            Err(ExternalError::NoSpeech)
                if !crate::captured_audio::is_near_silent(&job.audio_path) =>
            {
                return Err(ExternalError::of_kind(
                    FailureKind::NoSpeech,
                    "No speech was recognized. Audio is saved for another attempt.",
                ));
            }
            result => result?,
        };
        if text.trim().is_empty() {
            return Err(if crate::captured_audio::is_near_silent(&job.audio_path) {
                ExternalError::NoSpeech
            } else {
                ExternalError::of_kind(
                    FailureKind::NoSpeech,
                    "Transcription returned an empty result; audio is saved",
                )
            });
        }
        Ok(Transcript {
            text,
            model: job.transcription_model.clone(),
        })
    }

    fn update_settings(&mut self, settings: &Settings) {
        self.speech.set_api_key(&settings.openai_api_key);
        self.settings = settings.clone();
    }

    fn prepare_connection(&self) {
        self.speech.prepare_connection();
    }
}

struct SharedTransport {
    dns: Arc<CachedDnsResolver>,
    client: RwLock<reqwest::blocking::Client>,
    last_activity: Mutex<Option<Instant>>,
    warming: AtomicBool,
}

impl SharedTransport {
    fn new() -> Self {
        let dns = Arc::new(CachedDnsResolver::system());
        let client = http_client(Arc::clone(&dns));
        Self {
            dns,
            client: RwLock::new(client),
            last_activity: Mutex::new(None),
            warming: AtomicBool::new(false),
        }
    }

    fn client(&self) -> reqwest::blocking::Client {
        self.client
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Invalidates cached DNS entries and replaces the shared HTTP connection
    /// pool so every clone picks up the fresh client on retry and later jobs.
    fn reset_client(&self) {
        self.dns.invalidate_all();
        let fresh = http_client(Arc::clone(&self.dns));
        *self.client.write().unwrap_or_else(PoisonError::into_inner) = fresh;
        *self
            .last_activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn note_activity(&self) {
        *self
            .last_activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    fn recently_active(&self, within: Duration) -> bool {
        self.last_activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < within)
    }
}

struct ClearWarming<'a>(&'a AtomicBool);

impl Drop for ClearWarming<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct TranscriptionResponse {
    status: StatusCode,
    body: String,
    openai_processing_ms: Option<u64>,
}

/// OpenAI's HTTP transcription endpoint. Clones share one connection pool and
/// DNS cache.
#[derive(Clone)]
pub struct ReqwestOpenAiTransport {
    shared: Arc<SharedTransport>,
    api_key: String,
    api_base: String,
    ffmpeg: PlatformExecutable,
}

impl ReqwestOpenAiTransport {
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_api_base(api_key, OPENAI_API_BASE)
    }

    /// Creates a transport for an OpenAI-compatible endpoint. Exposing the
    /// base URL keeps the HTTP boundary testable without real network calls.
    #[must_use]
    pub fn with_api_base(api_key: impl Into<String>, api_base: impl Into<String>) -> Self {
        Self {
            shared: Arc::new(SharedTransport::new()),
            api_key: api_key.into().trim().to_owned(),
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            ffmpeg: PlatformExecutable::discover(PlatformTool::Ffmpeg),
        }
    }

    /// Uses `program` instead of the `ffmpeg` found on `PATH` to compress
    /// uploads, so tests can exercise the encoder boundary with a fake.
    #[must_use]
    pub fn with_audio_encoder(mut self, program: impl Into<PathBuf>) -> Self {
        self.ffmpeg = PlatformExecutable::at(PlatformTool::Ffmpeg, program);
        self
    }

    fn authorization(&self) -> Result<String, ExternalError> {
        if self.api_key.is_empty() {
            return Err(ExternalError::of_kind(
                FailureKind::CredentialMissing,
                "OpenAI API key missing. Paste your API key in AgentDictate settings.",
            ));
        }
        Ok(format!("Bearer {}", self.api_key))
    }

    /// Posts one transcription form and returns OpenAI's status, body, and
    /// server processing time header. A failure before any status arrives
    /// (connecting, sending the request, or streaming its body) invalidates
    /// cached DNS entries and retries once, immediately, on a fresh shared
    /// connection pool; the classic cause is a pooled keep-alive connection
    /// that the network silently dropped. Nothing is retried once a status
    /// arrives, so an HTTP error is never repeated here.
    fn send_transcription(
        &mut self,
        form: impl Fn() -> Result<reqwest::blocking::multipart::Form, ExternalError>,
    ) -> Result<TranscriptionResponse, ExternalError> {
        let url = format!("{}/audio/transcriptions", self.api_base);
        let authorization = self.authorization()?;
        let send = |client: &reqwest::blocking::Client, form| {
            client
                .post(&url)
                .header("Authorization", &authorization)
                .multipart(form)
                .send()
        };
        let client = self.shared.client();
        let response = match send(&client, form()?) {
            Ok(response) => response,
            Err(error) if failed_before_status(&error) => {
                tracing::warn!(%error, "transcription request retried");
                self.shared.reset_client();
                let fresh = self.shared.client();
                send(&fresh, form()?).map_err(|error| {
                    ExternalError::of_kind(
                        FailureKind::Offline,
                        format!("Could not reach OpenAI: {error}"),
                    )
                })?
            }
            Err(error) => {
                return Err(ExternalError::of_kind(
                    FailureKind::Offline,
                    format!("Could not reach OpenAI: {error}"),
                ));
            }
        };
        self.shared.note_activity();
        let status = response.status();
        let openai_processing_ms = response
            .headers()
            .get("openai-processing-ms")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let body = response.text().map_err(|error| {
            ExternalError::of_kind(
                FailureKind::Offline,
                format!("Could not read OpenAI's response: {error}"),
            )
        })?;
        Ok(TranscriptionResponse {
            status,
            body,
            openai_processing_ms,
        })
    }

    fn response_error(status: StatusCode, body: &str) -> ExternalError {
        if status == StatusCode::UNAUTHORIZED {
            return ExternalError::of_kind(
                FailureKind::CredentialRejected,
                "OpenAI authentication failed. Check your API key.",
            );
        }
        let message = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|payload| {
                payload
                    .pointer("/error/message")
                    .or_else(|| payload.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| body.trim().to_owned());
        if matches!(
            status,
            StatusCode::REQUEST_TIMEOUT
                | StatusCode::CONFLICT
                | StatusCode::TOO_MANY_REQUESTS
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
        ) {
            let kind = if status == StatusCode::TOO_MANY_REQUESTS {
                FailureKind::RateLimited
            } else {
                FailureKind::ProviderError
            };
            return ExternalError::of_kind(
                kind,
                format!("Could not reach OpenAI or the request was not accepted: {message}"),
            );
        }
        let kind = if status == StatusCode::FORBIDDEN {
            FailureKind::CredentialRejected
        } else {
            FailureKind::ProviderError
        };
        ExternalError::of_kind(
            kind,
            if message.is_empty() {
                format!("OpenAI request failed with status {status}")
            } else {
                message
            },
        )
    }
}

impl SpeechTransport for ReqwestOpenAiTransport {
    fn set_api_key(&mut self, api_key: &str) {
        self.api_key = api_key.trim().to_owned();
    }

    fn prepare_connection(&self) {
        if self.api_key.is_empty() || self.shared.recently_active(WARM_FRESH_INTERVAL) {
            return;
        }
        if self
            .shared
            .warming
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let url = format!("{}/audio/transcriptions", self.api_base);
        let spawned = std::thread::Builder::new()
            .name("agentdictate-preconnect".into())
            .spawn(move || {
                let _guard = ClearWarming(&shared.warming);
                let started = Instant::now();
                let probe = |client: &reqwest::blocking::Client| {
                    client.head(&url).timeout(PRECONNECT_TIMEOUT).send()
                };
                match probe(&shared.client()) {
                    Ok(response) => {
                        shared.note_activity();
                        tracing::info!(
                            preconnect_ms = started.elapsed().as_millis() as u64,
                            status = %response.status(),
                            "transcription connection warmed"
                        );
                    }
                    Err(error) if failed_before_status(&error) => {
                        tracing::debug!(%error, "rebuilding transcription connection during warmup");
                        shared.reset_client();
                        match probe(&shared.client()) {
                            Ok(response) => {
                                shared.note_activity();
                                tracing::info!(
                                    preconnect_ms = started.elapsed().as_millis() as u64,
                                    status = %response.status(),
                                    retried = true,
                                    "transcription connection warmed"
                                );
                            }
                            Err(error) => {
                                tracing::debug!(%error, "transcription connection warmup failed after retry");
                            }
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "transcription connection warmup did not finish");
                    }
                }
            });
        if let Err(error) = spawned {
            self.shared.warming.store(false, Ordering::Release);
            tracing::debug!(%error, "could not spawn transcription preconnect thread");
        }
    }

    fn transcribe_audio(
        &mut self,
        mut request: TranscriptionRequest<'_>,
    ) -> Result<String, ExternalError> {
        let deadline = encode_deadline(request.duration_seconds);
        let mut upload = match request.upload_format {
            None => prepare_upload_audio(
                &self.ffmpeg,
                request.audio_path,
                request.encoding.take(),
                deadline,
            )?,
            Some(format) => {
                forced_upload_audio(&self.ffmpeg, request.audio_path, format, deadline)?
            }
        };
        let request_started = Instant::now();
        let mut response = self.send_transcription(|| transcription_form(&request, &upload))?;
        if request.upload_format.is_none()
            && upload.format == UploadFormat::WebmOpus
            && rejects_upload_format(response.status, &response.body)
        {
            tracing::warn!(
                error = %Self::response_error(response.status, &response.body),
                "OpenAI rejected the compressed audio; retrying with the original WAV"
            );
            upload = wav_upload(request.audio_path)?;
            response = self.send_transcription(|| transcription_form(&request, &upload))?;
        }
        let request_ms = request_started.elapsed().as_millis() as u64;
        if !response.status.is_success() {
            return Err(Self::response_error(response.status, &response.body));
        }
        let text = serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|payload| {
                payload
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .ok_or_else(|| {
                ExternalError::of_kind(
                    FailureKind::ProviderError,
                    "OpenAI returned an invalid transcription response",
                )
            })?;
        let text = text.trim().to_owned();
        tracing::info!(
            model = request.model,
            audio_seconds = request.duration_seconds,
            upload_format = ?upload.format,
            upload_bytes = upload.bytes.len(),
            encode_ms = upload.encode_ms,
            encoded_during_recording = upload.encoded_during_recording,
            request_ms,
            openai_processing_ms = response.openai_processing_ms,
            transcript_chars = text.chars().count(),
            "transcription request completed"
        );
        if text.is_empty() {
            return Err(ExternalError::NoSpeech);
        }
        Ok(text)
    }
}

/// Checks OpenAI API keys with the permission dictation needs: a
/// transcription request without audio. OpenAI checks the key before the
/// request, so a key that may transcribe gets 400 for the missing audio, and
/// nothing is transcribed or billed. Listing the models would refuse a key
/// restricted to transcription. The key is never logged.
#[derive(Clone, Debug)]
pub struct OpenAiKeyCheck {
    api_base: String,
}

impl Default for OpenAiKeyCheck {
    fn default() -> Self {
        Self::with_api_base(OPENAI_API_BASE)
    }
}

impl OpenAiKeyCheck {
    /// Checks keys with an OpenAI-compatible endpoint, so tests need no
    /// network.
    #[must_use]
    pub fn with_api_base(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into().trim_end_matches('/').to_owned(),
        }
    }

    /// What OpenAI says about `api_key`. It refuses a key with 401 or 403,
    /// as for a transcription, and a key that cannot be sent at all, such as
    /// one with a line break inside, is refused too. Any other answer, or
    /// none, means OpenAI could not say.
    #[must_use]
    pub fn check(&self, api_key: &str) -> ApiKeyCheck {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("the rustls HTTP client must be constructible");
        let response = client
            .post(format!("{}/audio/transcriptions", self.api_base))
            .bearer_auth(api_key.trim())
            .multipart(
                reqwest::blocking::multipart::Form::new()
                    .text("model", agentdictate_core::TRANSCRIPTION_MODEL),
            )
            .send();
        match response.map(|response| response.status()) {
            Ok(status) if status.is_success() || status == StatusCode::BAD_REQUEST => {
                ApiKeyCheck::Works
            }
            Ok(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => ApiKeyCheck::Rejected,
            Ok(status) => {
                tracing::warn!(%status, "OpenAI did not say whether the API key works");
                ApiKeyCheck::Unreachable
            }
            // The key is not a valid header value.
            Err(error) if error.is_builder() => ApiKeyCheck::Rejected,
            Err(error) => {
                tracing::warn!(%error, "could not reach OpenAI to check the API key");
                ApiKeyCheck::Unreachable
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use agentdictate_linux::command::{PlatformExecutable, PlatformTool};

    use super::{UploadAudio, UploadFormat, prepare_upload_audio};
    use crate::opus_encoder::OpusEncoder;

    /// A fake ffmpeg. Its encode during the recording reads the audio, then
    /// runs `then`; its encode of the saved WAV prints a marker.
    fn fake_ffmpeg(directory: &Path, then: &str) -> PlatformExecutable {
        crate::opus_encoder::fake_ffmpeg(
            directory,
            &format!(
                "case \" $* \" in\n\
                 *\" pipe:0 \"*) cat >/dev/null; {then} ;;\n\
                 *) printf SAVED-WAV-WEBM ;;\n\
                 esac"
            ),
        )
    }

    fn upload_after_recording(then: &str) -> UploadAudio {
        let directory = tempfile::tempdir().unwrap();
        let audio_path = directory.path().join("recording.wav");
        std::fs::write(&audio_path, tiny_wav()).unwrap();
        let ffmpeg = fake_ffmpeg(directory.path(), then);
        let encoding = OpusEncoder::start(&ffmpeg, &audio_path).unwrap().finish();
        prepare_upload_audio(
            &ffmpeg,
            &audio_path,
            Some(encoding),
            Instant::now() + Duration::from_secs(3),
        )
        .unwrap()
    }

    #[test]
    fn the_upload_uses_the_encode_made_during_the_recording() {
        let upload = upload_after_recording("printf RECORDING-WEBM");

        assert_eq!(upload.bytes, b"RECORDING-WEBM");
        assert!(upload.encoded_during_recording);
    }

    #[test]
    fn a_failed_encode_during_the_recording_falls_back_to_encoding_the_saved_wav() {
        let upload = upload_after_recording("exit 1");

        assert_eq!(upload.format, UploadFormat::WebmOpus);
        assert_eq!(upload.bytes, b"SAVED-WAV-WEBM");
        assert!(!upload.encoded_during_recording);
    }

    #[test]
    fn a_hung_encoder_is_stopped_at_its_deadline_and_the_wav_is_uploaded() {
        let directory = tempfile::tempdir().unwrap();
        let audio_path = directory.path().join("recording.wav");
        std::fs::write(&audio_path, tiny_wav()).unwrap();
        let ffmpeg = directory.path().join("ffmpeg");
        std::fs::write(&ffmpeg, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();

        let upload = prepare_upload_audio(
            &PlatformExecutable::at(PlatformTool::Ffmpeg, ffmpeg),
            &audio_path,
            None,
            started + Duration::from_millis(200),
        )
        .unwrap();

        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(upload.format, UploadFormat::Wav);
        assert_eq!(upload.bytes, tiny_wav());
    }

    #[test]
    fn a_forced_upload_format_is_sent_as_asked() {
        let directory = tempfile::tempdir().unwrap();
        let audio_path = directory.path().join("recording.wav");
        std::fs::write(&audio_path, tiny_wav()).unwrap();
        let ffmpeg = crate::opus_encoder::fake_ffmpeg(
            directory.path(),
            "case \" $* \" in *\" flac \"*) printf FLAC ;; *) printf WEBM ;; esac",
        );
        let upload = |format| {
            super::forced_upload_audio(
                &ffmpeg,
                &audio_path,
                format,
                Instant::now() + Duration::from_secs(3),
            )
            .unwrap()
        };

        assert_eq!(upload(UploadFormat::Flac).bytes, b"FLAC");
        assert_eq!(upload(UploadFormat::WebmOpus).bytes, b"WEBM");
        assert_eq!(upload(UploadFormat::Wav).bytes, tiny_wav());
    }

    #[test]
    fn only_undecodable_audio_earns_the_wav_retry() {
        use reqwest::StatusCode;

        use super::rejects_upload_format;

        let error = |message: &str, param: Option<&str>, code: Option<&str>| {
            serde_json::json!({"error": {
                "message": message,
                "type": "invalid_request_error",
                "param": param,
                "code": code,
            }})
            .to_string()
        };
        let retried = [
            error(
                "Audio file might be corrupted or unsupported",
                Some("file"),
                Some("invalid_value"),
            ),
            error(
                "Invalid file format. Supported formats: ['flac', 'm4a', 'mp3', 'mp4', 'mpeg', \
                 'mpga', 'oga', 'ogg', 'wav', 'webm']",
                None,
                None,
            ),
            error(
                "The audio file could not be decoded or its format is not supported.",
                None,
                None,
            ),
            "Invalid file format".to_owned(),
        ];
        let not_retried = [
            error(
                "Invalid 'prompt': string too long. Expected a string with maximum length \
                 4096, but got a string with length 5000 instead.",
                Some("prompt"),
                Some("string_above_max_length"),
            ),
            error(
                "Invalid 'keywords[3]': the keyword has an invalid format for this audio file.",
                Some("keywords[3]"),
                Some("invalid_value"),
            ),
            error(
                "Audio file is too short. Minimum audio length is 0.1 seconds.",
                Some("file"),
                Some("audio_too_short"),
            ),
            error("Unsupported language: 'xx'.", None, None),
        ];

        for body in &retried {
            assert!(
                rejects_upload_format(StatusCode::BAD_REQUEST, body),
                "{body}"
            );
        }
        for body in &not_retried {
            assert!(
                !rejects_upload_format(StatusCode::BAD_REQUEST, body),
                "{body}"
            );
        }
        assert!(!rejects_upload_format(
            StatusCode::INTERNAL_SERVER_ERROR,
            &retried[0]
        ));
    }

    fn resolve_now(
        resolver: &super::CachedDnsResolver,
        host: &str,
    ) -> Result<Vec<std::net::SocketAddr>, String> {
        struct ThreadWaker(std::thread::Thread);
        impl std::task::Wake for ThreadWaker {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.unpark();
            }
            fn wake_by_ref(self: &std::sync::Arc<Self>) {
                self.0.unpark();
            }
        }
        let mut future = resolver.resolve_host(host.to_owned());
        let waker =
            std::task::Waker::from(std::sync::Arc::new(ThreadWaker(std::thread::current())));
        let mut context = std::task::Context::from_waker(&waker);
        loop {
            match future.as_mut().poll(&mut context) {
                std::task::Poll::Ready(Ok(addrs)) => return Ok(addrs.collect()),
                std::task::Poll::Ready(Err(error)) => return Err(error.to_string()),
                std::task::Poll::Pending => std::thread::park(),
            }
        }
    }

    #[test]
    fn dns_cache_serves_fresh_entries_without_repeating_lookups() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(162, 159, 140, 245)), 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = super::CachedDnsResolver::new(
            Duration::from_secs(60),
            Duration::from_secs(3600),
            Arc::new({
                let calls = Arc::clone(&calls);
                move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![addr])
                }
            }),
        );

        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![addr]
        );
        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![addr]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        resolver.invalidate_all();
        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![addr]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dns_cache_returns_stale_addresses_immediately_while_refreshing_in_background() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        let first = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(162, 159, 140, 245)), 0);
        let second = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 66, 0, 243)), 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let (refresh_started_tx, refresh_started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let resolver = super::CachedDnsResolver::new(
            Duration::from_millis(10),
            Duration::from_secs(3600),
            Arc::new({
                let calls = Arc::clone(&calls);
                let release_rx = Arc::clone(&release_rx);
                move |_| {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        Ok(vec![first])
                    } else {
                        let _ = refresh_started_tx.send(());
                        let _ = release_rx.lock().unwrap().recv();
                        Ok(vec![second])
                    }
                }
            }),
        );

        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![first]
        );
        std::thread::sleep(Duration::from_millis(20));

        // Even while the background refresh is blocked, callers get the stale IP immediately.
        let started = Instant::now();
        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![first]
        );
        assert!(started.elapsed() < Duration::from_millis(100));
        refresh_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background refresh should start");
        // A second caller while refresh is in flight does not spawn another lookup.
        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![first]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while resolve_now(&resolver, "api.openai.com").unwrap() != vec![second] {
            assert!(
                Instant::now() < deadline,
                "cache never updated after refresh"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn dns_cache_preserves_working_addresses_when_background_refresh_fails() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        let first = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(162, 159, 140, 245)), 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let (failed_tx, failed_rx) = mpsc::channel();
        let resolver = super::CachedDnsResolver::new(
            Duration::from_millis(10),
            Duration::from_secs(3600),
            Arc::new({
                let calls = Arc::clone(&calls);
                move |_| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Ok(vec![first])
                    } else {
                        let _ = failed_tx.send(());
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "dns timeout",
                        ))
                    }
                }
            }),
        );

        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![first]
        );
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![first]
        );
        failed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background refresh should run");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            resolve_now(&resolver, "api.openai.com").unwrap(),
            vec![first]
        );
    }

    #[test]
    fn dns_cache_coalesces_concurrent_cold_lookups() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(162, 159, 140, 245)), 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let resolver = Arc::new(super::CachedDnsResolver::new(
            Duration::from_secs(60),
            Duration::from_secs(3600),
            Arc::new({
                let calls = Arc::clone(&calls);
                let release_rx = Arc::clone(&release_rx);
                move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let _ = started_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(vec![addr])
                }
            }),
        ));

        let first = {
            let resolver = Arc::clone(&resolver);
            std::thread::spawn(move || resolve_now(&resolver, "api.openai.com").unwrap())
        };
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first lookup should start");
        let second = {
            let resolver = Arc::clone(&resolver);
            std::thread::spawn(move || resolve_now(&resolver, "api.openai.com").unwrap())
        };
        std::thread::sleep(Duration::from_millis(20));
        release_tx.send(()).unwrap();

        assert_eq!(first.join().unwrap(), vec![addr]);
        assert_eq!(second.join().unwrap(), vec![addr]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// 100 ms of 16 kHz mono s16 silence with a canonical 44-byte header.
    fn tiny_wav() -> Vec<u8> {
        let samples: u32 = 1600;
        let data_len = samples * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&16000_u32.to_le_bytes());
        bytes.extend_from_slice(&32000_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);
        bytes
    }
}
