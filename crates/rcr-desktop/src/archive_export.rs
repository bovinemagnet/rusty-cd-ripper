//! Desktop state and an immutable background request for the shared offline exporter.
use rcr_app::{ExportError, ExportOutcome, ExportPhase, export_archive};
use rcr_drive::ExtractionControl;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum ArchiveExportState {
    ChoosingDestination {
        manifest_path: PathBuf,
    },
    Running {
        destination: PathBuf,
        phase: Option<ExportPhase>,
        current_file: Option<String>,
        cancel_requested: bool,
    },
    Completed(ExportOutcome),
    Cancelled,
    Failed(String),
}

impl ArchiveExportState {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::ChoosingDestination { .. } | Self::Running { .. }
        )
    }

    pub fn description(&self) -> String {
        match self {
            Self::ChoosingDestination { .. } => "Choose a new folder for the verified copy".into(),
            Self::Running {
                destination,
                phase,
                current_file,
                cancel_requested,
            } => {
                let action = if *cancel_requested {
                    "Cancelling export"
                } else {
                    match phase {
                        None => "Checking archive",
                        Some(ExportPhase::Copying) => "Copying",
                        Some(ExportPhase::Validating) => "Validating copied file",
                        Some(ExportPhase::Committing) => "Finishing export",
                    }
                };
                format!(
                    "{action}: {} → {}",
                    current_file.as_deref().unwrap_or("archive"),
                    destination.display()
                )
            }
            Self::Completed(outcome) => format!("Verified export: {}", outcome.directory.display()),
            Self::Cancelled => "Archive export cancelled".into(),
            Self::Failed(error) => format!("Archive export failed: {error}"),
        }
    }
}

/// Contains no drive, journal, or GPUI entity. Only this snapshot crosses threads.
pub struct ArchiveExportJob {
    pub manifest_path: PathBuf,
    pub destination: PathBuf,
    pub control: ExtractionControl,
}

impl ArchiveExportJob {
    pub fn run(
        &self,
        progress: impl FnMut(ExportPhase, &Path),
    ) -> Result<ExportOutcome, ExportError> {
        export_archive(
            &self.manifest_path,
            &self.destination,
            &self.control,
            progress,
        )
    }
}
