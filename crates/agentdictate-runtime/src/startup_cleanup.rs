//! Daemon-start cleanup of finished jobs and the recordings directory.
//!
//! `dictation_jobs` only holds in-flight and recoverable dictations: delivered,
//! empty, and deleted jobs leave it as they finish. These passes finish what a
//! crash interrupted, the first run migrates databases from before finished
//! jobs were deleted, and the retention rules run once at every start.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use agentdictate_core::{JobId, Settings};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};

use crate::{Runtime, RuntimeError};

/// Filename prefix for audio-mode recordings, which stay on disk for 24 hours
/// so pasted targets and `paste-last` can read the file asynchronously.
pub const AUDIO_RECORDING_PREFIX: &str = "Voice Note";

/// Recordings younger than this are never orphans: they may belong to a
/// dictation that is still being written or cleaned up.
const ORPHAN_RECORDING_AGE: Duration = Duration::from_secs(60 * 60);

/// Audio-mode recordings stay available on disk for 24 hours before orphan
/// pruning removes them, unless `preserve_temp_audio` keeps them forever.
const AUDIO_ORPHAN_RECORDING_AGE: Duration = Duration::from_secs(24 * 60 * 60);

const QUARANTINE_PREFIX: &str = ".agentdictate-delete-";
const QUARANTINE_SUFFIX: &str = ".pending";

/// What `Runtime::clean_up_finished_jobs` did, for the daemon's log.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FinishedJobCleanup {
    /// Deliveries a crash left before their dictation was recorded.
    pub recorded_deliveries: usize,
    pub removed_jobs: usize,
    pub removed_recordings: usize,
    /// Dictations whose text Keep transcripts no longer allows.
    pub purged_transcripts: usize,
    /// Recovery items deleted because they expired.
    pub expired_recoveries: usize,
    /// Recordings and expired Recovery items that could not be deleted. A
    /// finished job whose audio could not be deleted keeps its row, so the
    /// next start retries it.
    pub failed_removals: usize,
}

impl Runtime {
    /// Finishes or undoes recovery deletes that a crash interrupted. A delete
    /// renames the audio to a quarantine file next to it, deletes the job row,
    /// then unlinks the quarantine file. A leftover quarantine file whose job
    /// is gone was committed and is removed; if the job still exists the
    /// delete never committed, so its audio is moved back. Run this before the
    /// daemon accepts commands, so it never races a live delete.
    pub fn reconcile_recovery_deletions(&self, recordings: &Path) -> Result<(), RuntimeError> {
        let entries = match fs::read_dir(recordings) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let Some(id) = quarantined_job_id(&entry.file_name()) else {
                continue;
            };
            let job: Option<(String, PathBuf)> = self
                .connection
                .query_row(
                    "SELECT stage, audio_path FROM dictation_jobs WHERE runtime_id = ?1",
                    [id.to_string()],
                    |row| Ok((row.get(0)?, PathBuf::from(row.get::<_, String>(1)?))),
                )
                .optional()?;
            match job {
                // Rows in `deleted` exist only in databases from before
                // deleted jobs were removed; that delete did commit.
                Some((stage, audio_path)) if stage != "deleted" && !audio_path.exists() => {
                    fs::rename(entry.path(), audio_path)?;
                }
                _ => {
                    remove_if_present(&entry.path())?;
                }
            }
        }
        Ok(())
    }

    /// Removes finished jobs left in the job table and recordings no job
    /// needs, then applies the retention rules. Delivered jobs get their
    /// dictation recorded exactly once, as `Runtime::complete_delivered`
    /// records it. Audio of finished text-mode jobs is deleted first, unless
    /// `preserve_temp_audio` keeps it; delivered `audio-*.wav` files stay on
    /// disk until the 24-hour orphan window passes; the user deleted `deleted`
    /// jobs, so their audio always goes. With `preserve_temp_audio` off,
    /// `.wav` files in `recordings` that no job owns are deleted once older
    /// than 1 hour (or 24 hours for `audio-*.wav`); a live recording always
    /// owns a job row, so it is never one of them.
    pub fn clean_up_finished_jobs(
        &mut self,
        settings: &Settings,
        recordings: &Path,
    ) -> Result<FinishedJobCleanup, RuntimeError> {
        let mut cleanup = FinishedJobCleanup::default();
        for (id, stage, audio_path) in self.finished_jobs()? {
            let remove_audio = match stage {
                FinishedStage::Deleted => true,
                FinishedStage::Delivered if is_audio_recording_file(&audio_path) => false,
                FinishedStage::Delivered | FinishedStage::NoSpeech => !settings.preserve_temp_audio,
            };
            if remove_audio {
                match remove_if_present(&audio_path) {
                    Ok(true) => cleanup.removed_recordings += 1,
                    Ok(false) => {}
                    Err(_) => {
                        cleanup.failed_removals += 1;
                        continue;
                    }
                }
            }
            match stage {
                FinishedStage::Delivered => {
                    if self.complete_delivered_job(id, settings)? {
                        cleanup.recorded_deliveries += 1;
                    }
                }
                FinishedStage::NoSpeech | FinishedStage::Deleted => {
                    self.connection.execute(
                        "DELETE FROM dictation_jobs WHERE runtime_id = ?1",
                        params![id.to_string()],
                    )?;
                }
            }
            cleanup.removed_jobs += 1;
        }
        if !settings.preserve_temp_audio {
            self.remove_orphan_recordings(recordings, &mut cleanup)?;
        }
        let retention = self.apply_retention(settings, Utc::now())?;
        cleanup.purged_transcripts = retention.purged_transcripts;
        cleanup.expired_recoveries = retention.expired_recoveries;
        cleanup.failed_removals += retention.failed_expiries;
        Ok(cleanup)
    }

    fn finished_jobs(&self) -> Result<Vec<(JobId, FinishedStage, PathBuf)>, RuntimeError> {
        let mut statement = self.connection.prepare(
            r#"
            SELECT runtime_id, stage, audio_path
            FROM dictation_jobs
            WHERE stage IN ('delivered', 'no_speech', 'deleted')
            ORDER BY id ASC
            "#,
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    PathBuf::from(row.get::<_, String>(2)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(runtime_id, stage, audio_path)| {
                let id = runtime_id
                    .parse::<JobId>()
                    .map_err(|_| RuntimeError::InvalidJobId(runtime_id))?;
                let stage = match stage.as_str() {
                    "delivered" => FinishedStage::Delivered,
                    "no_speech" => FinishedStage::NoSpeech,
                    // The query selects only finished stages.
                    _ => FinishedStage::Deleted,
                };
                Ok((id, stage, audio_path))
            })
            .collect()
    }

    fn remove_orphan_recordings(
        &self,
        recordings: &Path,
        cleanup: &mut FinishedJobCleanup,
    ) -> Result<(), RuntimeError> {
        let entries = match fs::read_dir(recordings) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        // File names, not full paths: a differently spelled recordings path
        // must never make an owned recording look like an orphan.
        let owned = {
            let mut statement = self
                .connection
                .prepare("SELECT audio_path FROM dictation_jobs")?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter_map(|path| Path::new(&path).file_name().map(OsStr::to_owned))
                .collect::<HashSet<OsString>>()
        };
        let now = SystemTime::now();
        let regular_cutoff = now.checked_sub(ORPHAN_RECORDING_AGE);
        let audio_cutoff = now.checked_sub(AUDIO_ORPHAN_RECORDING_AGE);
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension() != Some(OsStr::new("wav")) || owned.contains(&entry.file_name()) {
                continue;
            }
            let Some(cutoff) = (if is_audio_recording_file(&path) {
                audio_cutoff
            } else {
                regular_cutoff
            }) else {
                continue;
            };
            let old_file = entry.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.modified().is_ok_and(|modified| modified < cutoff)
            });
            if !old_file {
                continue;
            }
            match remove_if_present(&path) {
                Ok(true) => cleanup.removed_recordings += 1,
                Ok(false) => {}
                Err(_) => cleanup.failed_removals += 1,
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FinishedStage {
    Delivered,
    NoSpeech,
    Deleted,
}

fn is_audio_recording_file(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(AUDIO_RECORDING_PREFIX))
}

/// Where a recovery delete parks a job's audio until the delete commits.
pub(crate) fn recovery_delete_path(audio_path: &Path, id: JobId) -> PathBuf {
    audio_path.with_file_name(format!("{QUARANTINE_PREFIX}{id}{QUARANTINE_SUFFIX}"))
}

fn quarantined_job_id(file_name: &OsStr) -> Option<JobId> {
    file_name
        .to_str()?
        .strip_prefix(QUARANTINE_PREFIX)?
        .strip_suffix(QUARANTINE_SUFFIX)?
        .parse()
        .ok()
}

/// Returns whether a file was removed; a missing file is not an error.
fn remove_if_present(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
