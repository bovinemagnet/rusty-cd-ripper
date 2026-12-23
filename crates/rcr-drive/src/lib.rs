//! Optical drive simulator, fault injection, capability probes, and platform hardware adapters.

pub mod extractor;
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod platform;
pub mod probe;
pub mod qualify;
pub mod simulator;
pub mod windows;

pub use extractor::{
    CycleSummary, ExtractError, ExtractionControl, TrackExtractionOutcome, TrackExtractor,
};
pub use platform::{
    DiscoveredDrive, ScsiSense, UnqualifiedSystemDrive, build_mmc_read_cd_cdb,
    build_mmc_read_cdtext_cdb, build_mmc_read_toc_cdb, discover_system_drives, open_system_drive,
    unqualified_physical_profile,
};
pub use probe::{
    DriveProbeReport, calibrate_offset_against_reference, plan_cache_eviction_range,
    run_readonly_drive_probe,
};
pub use qualify::{DriveQualificationReport, QualifyError, qualify_drive_behaviour};
pub use simulator::{
    FaultKind, FixtureConfig, GeneratorKind, GuardConfig, ScriptedFault, SimulatedDrive,
};
mod evidence_store;
