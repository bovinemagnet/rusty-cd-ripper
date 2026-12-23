//! Application service, SQLite journal, crash-safe publisher, scheduler, recovery, and offline verification.

pub mod export;
pub mod journal;
pub mod publish;
pub mod queue;
mod retained;
pub mod service;

pub use export::{
    ExportError, ExportFile, ExportOutcome, ExportPhase, ExportReceipt, export_archive,
};

pub use journal::{
    ArtifactIntentRecord, JOURNAL_SCHEMA_VERSION, JobRecord, Journal, JournalError, TrackRunRecord,
};
pub use publish::{
    FailPoint, PublishError, cleanup_stale_temp_files, preflight_capacity,
    preflight_capacity_for_paths, publish_bytes_no_clobber, publish_file_no_clobber,
    publish_manifest_snapshot, query_available_space_bytes, resolve_safe_destination,
    verify_job_owns_directory,
};
pub use queue::ParallelDriveQueue;
pub use service::{
    AppError, DriveLockGuard, DriveLockRegistry, RipOutcome, RipRequest, RipService,
    export_sanitized_diagnostics, sanitize_diagnostic_text,
};
