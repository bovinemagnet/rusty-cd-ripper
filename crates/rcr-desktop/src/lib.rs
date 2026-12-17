//! GPUI desktop application and shared reactive workspace controller for Rusty CD Ripper.

pub mod controller;
pub mod ui;

pub use controller::{
    AppScreen, DesktopController, InlineEditTarget, ReviewResultCounts, ThemeMode, TrackRowState,
    summarize_manifest_prioritizing_problems,
};
pub use ui::RustyCdRipperView;
