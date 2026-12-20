//! Cancellable desktop single-image work, independent of optical extraction.
use rcr_audio::{
    AudioError, SingleImageBuildResult, SingleImagePhase,
    build_single_image_from_manifest_cancellable,
};
use rcr_drive::ExtractionControl;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum SingleImageState {
    Running {
        destination: PathBuf,
        phase: SingleImagePhase,
        current_file: Option<String>,
        cancel_requested: bool,
    },
    Completed(SingleImageBuildResult),
    Cancelled,
    Failed(String),
}

impl SingleImageState {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub fn description(&self) -> String {
        match self {
            Self::Running {
                destination,
                phase,
                current_file,
                cancel_requested,
            } => {
                let label = if *cancel_requested {
                    "Cancelling image export"
                } else {
                    phase.label()
                };
                format!(
                    "{label}: {} → {}",
                    current_file.as_deref().unwrap_or("archive"),
                    destination.display()
                )
            }
            Self::Completed(result) => format!(
                "Verified single-image export: {}",
                result.image_flac_path.display()
            ),
            Self::Cancelled => "Single-image export cancelled".into(),
            Self::Failed(error) => format!("Single-image export failed: {error}"),
        }
    }
}

pub struct SingleImageJob {
    pub manifest_path: PathBuf,
    pub destination: PathBuf,
    pub control: ExtractionControl,
}

impl SingleImageJob {
    pub fn run(
        &self,
        progress: impl FnMut(SingleImagePhase, &Path),
    ) -> Result<SingleImageBuildResult, AudioError> {
        build_single_image_from_manifest_cancellable(
            &self.manifest_path,
            &self.destination,
            &|| self.control.is_cancelled(),
            progress,
        )
    }
}
