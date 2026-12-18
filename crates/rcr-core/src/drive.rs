use crate::profile::{DriveCaps, DriveProfile};
use crate::toc::{DiscLayout, GuardAvailability, RawToc};
use crate::units::Lba;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DriveError {
    #[error("operation unsupported by drive or backend: {0}")]
    Unsupported(String),
    #[error("no media in drive tray")]
    NoMedia,
    #[error("media changed (expected generation {expected}, observed {actual})")]
    MediaChanged { expected: u64, actual: u64 },
    #[error("permission denied accessing drive: {0}")]
    PermissionDenied(String),
    #[error("device command timed out after {0} ms")]
    Timeout(u64),
    #[error("short transfer: expected {expected} bytes, received {actual} bytes")]
    ShortTransfer { expected: usize, actual: usize },
    #[error("uncorrectable read error at LBA {lba}: {detail}")]
    Uncorrectable { lba: i32, detail: String },
    #[error("drive disconnected during operation")]
    Disconnected,
    #[error("fatal device failure: {0}")]
    Fatal(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscSnapshot {
    pub media_generation: u64,
    pub raw_toc: RawToc,
    pub layout: DiscLayout,
    pub guards: GuardAvailability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFlags {
    pub request_c2: bool,
    pub force_unit_access: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadRequest {
    pub request_id: u64,
    pub start_lba: Lba,
    pub sector_count: u32,
    pub expected_generation: u64,
    pub deadline_ms: u64,
    pub flags: ReadFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    Ok,
    C2Alert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum C2Availability {
    Unavailable,
    Available,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IoProvenance {
    pub backend_name: String,
    pub hidden_retries_possible: bool,
    pub served_from_cache_suspected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub request_id: u64,
    pub media_generation: u64,
    pub actual_start_lba: Lba,
    pub sector_count: u32,
    pub data: Vec<u8>,
    pub status: ObservationStatus,
    pub c2_availability: C2Availability,
    /// Per-sector C2 alert flags (length == sector_count when C2Availability::Available).
    pub c2_sector_alerts: Vec<bool>,
    pub provenance: IoProvenance,
    pub elapsed_ms: u64,
}

/// Core hardware abstraction port (ADR-01).
pub trait Drive: Send {
    fn id(&self) -> &str;
    fn profile(&self) -> DriveProfile;
    fn capabilities(&self) -> DriveCaps {
        self.profile().caps
    }
    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError>;
    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError>;
    fn eject(&mut self) -> Result<(), DriveError>;
    /// Optional read-only CD-Text query (PRD §8 #4); defaults to `None` when unsupported or absent.
    fn read_cdtext(&self) -> Option<crate::cdtext::CdTextData> {
        None
    }
    /// Optional Media Catalog Number (MCN) readback (may seek the optical head; opt-in).
    fn read_mcn(&self) -> Option<String> {
        None
    }
    /// Optional per-track ISRC readback (may seek the optical head; opt-in).
    fn read_isrc(&self, _track_number: u8) -> Option<String> {
        None
    }
}
