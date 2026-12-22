//! GPUI desktop application and shared reactive workspace controller for Rusty CD Ripper.

pub mod archive_export;
pub mod controller;
pub mod single_image;
pub mod ui;

pub use archive_export::{ArchiveExportJob, ArchiveExportState};
pub use single_image::{SingleImageJob, SingleImageState};

pub use controller::{
    AppScreen, DesktopController, InlineEditTarget, ReviewResultCounts, ThemeMode, TrackRowState,
    summarize_manifest_prioritizing_problems,
};
pub use ui::RustyCdRipperView;
