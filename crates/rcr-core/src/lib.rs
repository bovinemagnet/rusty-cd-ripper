//! Pure domain types, addressing, layout validation, evidence reduction, checksums, and manifest schemas.

pub mod cdtext;
pub mod checksum;
pub mod ctdb;
pub mod discid;
pub mod drive;
pub mod events;
pub mod evidence;
pub mod fixture;
pub mod legacy_log;
pub mod manifest;
pub mod metadata;
pub mod naming;
pub mod profile;
pub mod toc;
pub mod units;

pub use cdtext::{CdTextData, cdtext_crc16, encode_cdtext_pack, parse_cdtext_bytes};
pub use checksum::{
    AR_FIRST_TRACK_SKIP_FRAMES, AR_LAST_TRACK_SKIP_FRAMES, AccurateRipCalculator,
    AccurateRipChecksums, StreamingSha256, compute_accuraterip, sha256_hex,
};
pub use ctdb::{CTDB_MARGIN_FRAMES, CtdbDiscCrcCalculator, ctdb_toc_id};
pub use discid::{
    AccurateRipDiscId, accuraterip_disc_id, musicbrainz_disc_id, musicbrainz_toc_param,
};
pub use drive::{
    C2Availability, DiscSnapshot, Drive, DriveError, IoProvenance, Observation, ObservationStatus,
    ReadFlags, ReadRequest,
};
pub use events::{EventKind, JobEvent, JobPhase, ProgressCoalescer, compute_speed_and_stable_eta};
pub use evidence::{
    CandidateVotes, EvidenceIndependence, ExtractionMode, ExtractionResult, NextAction,
    ProblemCause, ProblemOutcome, ProblemRange, SectorEvidence, SectorPolicy, SecurePolicyConfig,
    SecureSectorPolicy, coalesce_problem_ranges,
};
pub use fixture::{
    GOLDEN_BOTH_SHA256, GOLDEN_LEAD_OUT_LBA, GOLDEN_TOTAL_FRAMES, GOLDEN_TRACK1_LBA,
    GOLDEN_TRACK1_SHA256, GOLDEN_TRACK2_LBA, GOLDEN_TRACK2_SHA256, generate_golden_pcm,
    golden_frame_at, golden_two_track_layout, golden_two_track_toc, nonperiodic_frame_at,
    repeating_pattern_frame_at,
};
pub use legacy_log::{LegacyRipLogSummary, LegacyRipperKind, LegacyTrackLog, parse_legacy_rip_log};
pub use manifest::{
    AccurateRipManifest, AccurateRipMatchRecord, AccurateRipStatus, ApplicationManifest,
    ArtifactManifest, DiscManifest, DriveManifest, ExtractionManifest, FileRecheckStatus,
    FileValidationOutcome, MANIFEST_SCHEMA_VERSION, ManifestComparison, ManifestError,
    MyMediaScannerExport, MyMediaScannerTrackRecord, POLICY_VERSION, ReverificationEntry,
    ReverificationRecord, RipManifestV1, SelectionManifest, SettingsManifest, TrackComparison,
    TrackComparisonStatus, TrackManifest, compare_manifests, render_text_report,
    to_mymediascanner_export,
};
pub use metadata::{
    AlbumMetadata, ArtistCredit, CoverArt, EditableField, ReleaseCandidate, TrackMetadata,
    format_artist_credits,
};
pub use naming::{
    NamingError, NamingTemplate, PlannedAlbumPaths, plan_album_paths, sanitize_path_component,
    validate_safe_relative_path,
};
pub use profile::{
    CachePolicy, CapabilityState, DriveCaps, DriveProfile, DriveProfileKey, OffsetCorrection,
    OffsetSource, Transport,
};
pub use toc::{
    AudioFlags, AudioTrackLayout, DiscLayout, EdgeCheck, GuardAvailability, RawToc, RawTocTrack,
    TocError, TrackKind, TriState,
};
pub use units::{
    BITS_PER_SAMPLE, BYTES_PER_FRAME, BYTES_PER_SECTOR, ByteCount, CHANNELS, FRAMES_PER_SECOND,
    FRAMES_PER_SECTOR, FrameIndex, Lba, MSF_PREGAP_OFFSET, MsfSectors, OffsetReadPlan,
    SAMPLE_RATE_HZ, SECTORS_PER_SECOND, TrackNumber, UnitError, format_cue_msf, format_track_time,
    frames_to_le_bytes, le_bytes_to_frames, plan_offset_read, trim_raw_sector_bytes,
};
