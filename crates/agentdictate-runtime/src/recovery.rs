use agentdictate_core::{JobStage, RecoverySnapshot};

use crate::retention::recovery_lifetime;
use crate::{DeliveryStatus, Runtime, RuntimeError};

impl Runtime {
    /// The saved recordings the user can retry or delete in History, newest
    /// first, each with when it expires: failed dictations, which Recovery
    /// lists, and recordings cancelled with Esc, which it lists apart. Jobs
    /// still recording or processing are not listed.
    pub fn recoveries(&self) -> Result<Vec<RecoverySnapshot>, RuntimeError> {
        Ok(self
            .recoverable_jobs()?
            .into_iter()
            .filter(|job| {
                matches!(
                    job.stage,
                    JobStage::Captured
                        | JobStage::ReadyToDeliver
                        | JobStage::Interrupted
                        | JobStage::Failed
                        | JobStage::Cancelled
                )
            })
            .map(|job| {
                let audio_only = job.is_audio_only();
                RecoverySnapshot {
                    job_id: job.id,
                    stage: job.stage,
                    updated_at: job.updated_at,
                    expires_at: job.updated_at + recovery_lifetime(job.stage),
                    duration_seconds: job.duration_seconds,
                    raw_transcript: job.raw_transcript,
                    final_text: job.final_text,
                    error_message: job.error_message,
                    failure: job.failure,
                    audio_present: job.audio_path.is_file(),
                    audio_only,
                    delivery_ambiguous: job.delivery_status == DeliveryStatus::Ambiguous,
                }
            })
            .collect())
    }
}
