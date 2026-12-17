use std::path::PathBuf;

use agentdictate_app::{
    CaptureEnd, CapturedRecording, Daemon, FinishingEncode, ProcessingTicket, RecordingController,
    StopOutcome, Transcriber,
};
use agentdictate_core::JobStage;
use agentdictate_runtime::{Deliverer, ExternalError, Recorder, RecordingJob, Runtime, Transcript};

pub(crate) struct InspectingRecorder {
    pub(crate) database: PathBuf,
    pub(crate) started_after_checkpoint: bool,
}

impl Recorder for InspectingRecorder {
    fn start(&mut self, job: &RecordingJob) -> Result<(), ExternalError> {
        let observer = Runtime::open_observer(&self.database).map_err(ExternalError::from)?;
        self.started_after_checkpoint = observer
            .job(job.id)
            .map_err(ExternalError::from)?
            .is_some_and(|stored| stored.stage == JobStage::Starting);
        std::fs::write(&job.audio_path, b"RIFFcaptured audio").unwrap();
        Ok(())
    }
}

impl RecordingController for InspectingRecorder {
    fn finish(
        &mut self,
        _job: &RecordingJob,
        _end: CaptureEnd,
    ) -> Result<CapturedRecording, ExternalError> {
        Ok(CapturedRecording {
            duration_seconds: 12.5,
            encoding: None,
        })
    }
}

#[derive(Clone)]
pub(crate) struct FixedTranscriber;

impl Transcriber for FixedTranscriber {
    fn transcribe(
        &mut self,
        _job: &RecordingJob,
        _: Option<FinishingEncode>,
    ) -> Result<Transcript, ExternalError> {
        Ok(Transcript {
            text: "Final transcript.".into(),
            model: "gpt-transcribe".into(),
        })
    }
}

pub(crate) struct FailingStartRecorder;

impl Recorder for FailingStartRecorder {
    fn start(&mut self, _job: &RecordingJob) -> Result<(), ExternalError> {
        Err(ExternalError::new("microphone permission denied"))
    }
}

impl RecordingController for FailingStartRecorder {
    fn finish(
        &mut self,
        _job: &RecordingJob,
        _end: CaptureEnd,
    ) -> Result<CapturedRecording, ExternalError> {
        unreachable!("a recorder that did not start cannot be finalized")
    }
}

/// Stops a text-mode recording and returns its transcription ticket.
pub(crate) fn stop_ticket<R, T, D>(daemon: &mut Daemon<R, T, D>) -> ProcessingTicket<T>
where
    R: RecordingController,
    T: Transcriber,
    D: Deliverer,
{
    match daemon.stop_recording().unwrap() {
        StopOutcome::Transcribe(ticket) => ticket,
        StopOutcome::Delivered(job) => {
            panic!("expected transcription ticket, got delivered {job:?}")
        }
    }
}

/// Stops the recording and runs its transcription to completion (or returns
/// the immediately delivered audio-mode job).
pub(crate) fn finish<R, T, D>(daemon: &mut Daemon<R, T, D>) -> RecordingJob
where
    R: RecordingController,
    T: Transcriber,
    D: Deliverer,
{
    match daemon.stop_recording().unwrap() {
        StopOutcome::Transcribe(ticket) => daemon.complete_transcription(ticket.run()).unwrap(),
        StopOutcome::Delivered(job) => job,
    }
}
