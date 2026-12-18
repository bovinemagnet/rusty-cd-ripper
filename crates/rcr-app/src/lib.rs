//! Application service, SQLite journal, crash-safe publisher, scheduler, recovery, and offline verification.

pub mod journal;
pub mod publish;
pub mod queue;
pub mod service;

pub use journal::{
    ArtifactIntentRecord, JOURNAL_SCHEMA_VERSION, JobRecord, Journal, JournalError, TrackRunRecord,
};
pub use publish::{
    FailPoint, PublishError, cleanup_stale_temp_files, preflight_capacity,
    publish_bytes_no_clobber, publish_file_no_clobber, publish_manifest_snapshot,
    resolve_safe_destination,
};
pub use queue::ParallelDriveQueue;
pub use service::{
    AppError, DriveLockGuard, DriveLockRegistry, RipOutcome, RipRequest, RipService,
    export_sanitized_diagnostics,
};
