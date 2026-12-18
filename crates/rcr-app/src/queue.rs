use crate::journal::Journal;
use crate::service::{AppError, DriveLockRegistry, RipOutcome, RipRequest, RipService};
use rcr_core::Drive;
use rcr_drive::ExtractionControl;
use std::path::PathBuf;

/// Multi-drive parallel extraction coordinator (PRD §8 #4) that strictly preserves FR-01:
/// - Distinct drives execute concurrently on dedicated OS worker threads (ADR-01).
/// - Two jobs targeting the SAME drive ID are strictly rejected with `AppError::DriveBusy`.
pub struct ParallelDriveQueue {
    journal_path: Option<PathBuf>,
    locks: DriveLockRegistry,
}

impl ParallelDriveQueue {
    pub fn new(journal_path: Option<PathBuf>) -> Self {
        Self {
            journal_path,
            locks: DriveLockRegistry::default(),
        }
    }

    /// Run a batch of `(drive, request)` jobs in parallel across distinct drives.
    /// Rejects duplicate drive IDs immediately with `AppError::DriveBusy` before spawning work.
    pub fn run_parallel(
        &self,
        jobs: Vec<(Box<dyn Drive>, RipRequest)>,
        control: &ExtractionControl,
    ) -> Vec<Result<RipOutcome, AppError>> {
        // Ensure SQLite journal schema and WAL mode are initialized once before spawning parallel workers (ADR-08).
        if let Some(ref p) = self.journal_path {
            let _ = Journal::open(p);
        }

        // First acquire per-drive locks for every job (rejecting duplicates atomically per FR-01!)
        let mut guards_or_err = Vec::with_capacity(jobs.len());
        for (drv, req) in jobs {
            let lock_res = self.locks.try_lock(drv.id());
            guards_or_err.push((drv, req, lock_res));
        }

        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(guards_or_err.len());
            for (mut drv, req, lock_res) in guards_or_err {
                let journal_path = self.journal_path.clone();
                let ctrl = control.clone();
                handles.push(s.spawn(move || {
                    let _guard = lock_res?;
                    let journal = match journal_path.as_deref() {
                        Some(p) => Journal::open(p)?,
                        None => Journal::open_in_memory()?,
                    };
                    let svc = RipService::new(journal);
                    svc.run_rip(drv.as_mut(), &req, &ctrl, None)
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(AppError::InvalidSelection("worker thread panicked".into()))
                    })
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcr_drive::{FixtureConfig, SimulatedDrive};
    use tempfile::tempdir;

    #[test]
    fn parallel_queue_runs_distinct_drives_concurrently_and_blocks_duplicate_drive_id() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("parallel.sqlite");
        let queue = ParallelDriveQueue::new(Some(db.clone()));

        let d1: Box<dyn Drive> = Box::new(SimulatedDrive::from_fixture(
            "sim:drive-a",
            FixtureConfig::default(),
        ));
        let d2: Box<dyn Drive> = Box::new(SimulatedDrive::from_fixture(
            "sim:drive-b",
            FixtureConfig::default(),
        ));
        let d_dup: Box<dyn Drive> = Box::new(SimulatedDrive::from_fixture(
            "sim:drive-a",
            FixtureConfig::default(),
        ));

        let r1 = RipRequest::default_secure_flac(dir.path().join("ArchiveA"));
        let r2 = RipRequest::default_secure_flac(dir.path().join("ArchiveB"));
        let r_dup = RipRequest::default_secure_flac(dir.path().join("ArchiveDup"));

        let results = queue.run_parallel(
            vec![(d1, r1), (d2, r2), (d_dup, r_dup)],
            &ExtractionControl::default(),
        );
        assert_eq!(results.len(), 3);
        assert!(
            results[0]
                .as_ref()
                .unwrap()
                .manifest
                .complete_lossless_archive
        );
        assert!(
            results[1]
                .as_ref()
                .unwrap()
                .manifest
                .complete_lossless_archive
        );
        assert!(matches!(results[2], Err(AppError::DriveBusy(_))));

        // Both distinct jobs persisted cleanly to WAL SQLite journal!
        let jobs = Journal::open(&db).unwrap().list_jobs().unwrap();
        assert_eq!(jobs.len(), 2);
    }
}
