use crate::evidence::{ExtractionMode, ExtractionResult, ProblemRange};
use crate::naming::validate_safe_relative_path;
use crate::toc::RawToc;
use crate::units::{Lba, TrackNumber, format_track_time};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use thiserror::Error;

pub const MANIFEST_SCHEMA_VERSION: &str = "1.0";
pub const POLICY_VERSION: &str = "secure-v1";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ManifestError {
    #[error("unsupported manifest major schema version: {0} (expected 1.x)")]
    UnsupportedMajorVersion(String),
    #[error("duplicate physical track number in manifest: {0}")]
    DuplicateTrackNumber(u8),
    #[error("unsafe artifact relative path in manifest: {0}")]
    UnsafeArtifactPath(String),
    #[error("invalid SHA-256 hex digest: {0}")]
    InvalidSha256(String),
    #[error("invalid AccurateRip hex checksum: {0}")]
    InvalidAccurateRipHex(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccurateRipStatus {
    Verified,
    Mismatch,
    NotFound,
    NotChecked,
}

impl AccurateRipStatus {
    pub fn display_label(&self, reason: &str) -> String {
        match self {
            Self::Verified => "Reference match".into(),
            Self::Mismatch => "Reference mismatch (review required)".into(),
            Self::NotFound => "Absent in reference database".into(),
            Self::NotChecked => format!("Not checked ({reason})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileValidationOutcome {
    FileChecked,
    FileFailed,
}

impl FileValidationOutcome {
    pub fn display_label(&self) -> &'static str {
        match self {
            Self::FileChecked => "File checked",
            Self::FileFailed => "File failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationManifest {
    pub name: String,
    pub version: String,
    pub policy_version: String,
    #[serde(default)]
    pub backends: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveManifest {
    pub vendor: String,
    pub model: String,
    pub firmware: String,
    pub transport: String,
    pub usb_bridge: Option<String>,
    pub offset_frames: Option<i32>,
    pub offset_units: String,
    pub offset_source: String,
    pub cache_policy: String,
    pub qualified_for_secure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscManifest {
    pub raw_toc: RawToc,
    pub audio_lead_out_lba: Lba,
    pub music_brainz_disc_id: String,
    pub accurate_rip_disc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdb_toc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdb_disc_crc32: Option<String>,
    pub release_mbid: Option<String>,
    pub medium_position: Option<u16>,
    pub catalog_number: Option<String>,
    pub barcode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsManifest {
    pub mode: ExtractionMode,
    pub requested_targets: Vec<String>,
    pub offline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionManifest {
    pub selected_tracks: Vec<TrackNumber>,
    pub omitted_tracks: Vec<TrackNumber>,
    pub full_disc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionManifest {
    pub mode: ExtractionMode,
    pub result: ExtractionResult,
    pub min_independent_reads: u32,
    pub retries: u32,
    pub unresolved: Vec<ProblemRange>,
    pub recovered: Vec<ProblemRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_and_copy_match: Option<bool>,
}

/// Individual pressing record checked during AccurateRip comparison (ADR-05: retain per-record detail).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccurateRipMatchRecord {
    pub algorithm: String,
    pub checksum: String,
    pub confidence: u32,
    pub matched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccurateRipManifest {
    pub status: AccurateRipStatus,
    pub reason: String,
    pub v1: Option<String>,
    pub v2: Option<String>,
    pub confidence: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<AccurateRipMatchRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactManifest {
    pub relative_path: String,
    pub codec: String,
    pub byte_length: u64,
    pub file_sha256: String,
    pub decoded_pcm_sha256: Option<String>,
    pub validation_outcome: FileValidationOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackManifest {
    pub number: TrackNumber,
    pub start_lba: Lba,
    pub end_lba_exclusive: Lba,
    pub frames: u64,
    pub pcm_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_sample: Option<u16>,
    pub extraction: ExtractionManifest,
    pub accurate_rip: AccurateRipManifest,
    pub artifacts: Vec<ArtifactManifest>,
}

/// Distinct offline reverification status for archived files (FR-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRecheckStatus {
    Verified,
    Missing,
    Retagged,
    Corrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReverificationEntry {
    pub track_number: TrackNumber,
    pub relative_path: String,
    pub status: FileRecheckStatus,
    pub observed_file_sha256: Option<String>,
    pub observed_pcm_sha256: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReverificationRecord {
    pub checked_utc: DateTime<Utc>,
    pub all_passed: bool,
    pub entries: Vec<ReverificationEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RipManifestV1 {
    pub schema_version: String,
    pub job_id: String,
    pub created_utc: DateTime<Utc>,
    pub application: ApplicationManifest,
    pub drive: DriveManifest,
    pub disc: DiscManifest,
    pub settings: SettingsManifest,
    pub selection: SelectionManifest,
    pub complete: bool,
    #[serde(default)]
    pub complete_lossless_archive: bool,
    pub tracks: Vec<TrackManifest>,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverifications: Vec<ReverificationRecord>,
}

impl RipManifestV1 {
    /// Enforce Manifest v1 invariants (§3):
    /// - Reject unknown major versions; tolerate additional minor versions (`1.x`).
    /// - Require unique physical track numbers.
    /// - Require safe relative paths for all artifacts.
    /// - Validate lowercase 64-hex SHA-256 and 8-digit uppercase AR hex.
    pub fn validate(&self) -> Result<(), ManifestError> {
        let valid_v1 = self
            .schema_version
            .split_once('.')
            .is_some_and(|(major, minor)| {
                major == "1" && !minor.is_empty() && minor.chars().all(|c| c.is_ascii_digit())
            });
        if !valid_v1 {
            return Err(ManifestError::UnsupportedMajorVersion(
                self.schema_version.clone(),
            ));
        }

        let mut seen_tracks = BTreeSet::new();
        for t in &self.tracks {
            if !seen_tracks.insert(t.number.get()) {
                return Err(ManifestError::DuplicateTrackNumber(t.number.get()));
            }
            if let Some(ref sha) = t.pcm_sha256 {
                validate_sha256_hex(sha)?;
            }
            if let Some(ref v1) = t.accurate_rip.v1 {
                validate_ar_hex(v1)?;
            }
            if let Some(ref v2) = t.accurate_rip.v2 {
                validate_ar_hex(v2)?;
            }
            for art in &t.artifacts {
                validate_safe_relative_path(Path::new(&art.relative_path))
                    .map_err(|_| ManifestError::UnsafeArtifactPath(art.relative_path.clone()))?;
                validate_sha256_hex(&art.file_sha256)?;
                if let Some(ref dec_sha) = art.decoded_pcm_sha256 {
                    validate_sha256_hex(dec_sha)?;
                }
            }
        }
        Ok(())
    }

    /// Evaluate the strict PRD §5 rule for "complete lossless archive":
    /// ONLY true when:
    /// 1. Full disc selected (no omitted audio tracks)
    /// 2. Every physical audio track has `SecureLocal` or `RecoveredLocal`
    /// 3. Every requested lossless target passed `FileChecked`
    /// 4. No track has `AccurateRipStatus::Mismatch`
    pub fn compute_complete_lossless_archive(&self) -> bool {
        if !self.selection.full_disc || !self.selection.omitted_tracks.is_empty() {
            return false;
        }
        let requested_lossless: Vec<&str> = self
            .settings
            .requested_targets
            .iter()
            .map(String::as_str)
            .filter(|c| *c == "flac" || *c == "wav")
            .collect();
        if requested_lossless.is_empty() || self.tracks.is_empty() {
            return false;
        }
        self.tracks.iter().all(|t| {
            let extraction_ok = t
                .extraction
                .result
                .qualifies_for_complete_lossless_archive();
            let reference_not_conflict = t.accurate_rip.status != AccurateRipStatus::Mismatch;
            let lossless_artifacts_ok = requested_lossless.iter().all(|codec| {
                t.artifacts.iter().any(|a| {
                    a.codec == *codec
                        && a.validation_outcome == FileValidationOutcome::FileChecked
                        && a.decoded_pcm_sha256.is_some()
                        && a.decoded_pcm_sha256 == t.pcm_sha256
                })
            });
            extraction_ok && reference_not_conflict && lossless_artifacts_ok
        })
    }

    /// Strip run-specific fields (jobId, createdUtc) for CLI/Desktop parity comparisons (FR-17).
    pub fn normalized_for_parity(&self) -> Self {
        let mut copy = self.clone();
        copy.job_id = "NORMALIZED".into();
        copy.created_utc = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        copy
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackComparisonStatus {
    IdenticalPcm,
    PcmMismatch,
    LengthMismatch,
    MissingInLeft,
    MissingInRight,
    UnresolvedPcm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackComparison {
    pub track_number: TrackNumber,
    pub status: TrackComparisonStatus,
    pub left_frames: Option<u64>,
    pub right_frames: Option<u64>,
    pub left_pcm_sha256: Option<String>,
    pub right_pcm_sha256: Option<String>,
}

/// Drive-to-drive / rip-to-rip comparison summary between two Manifest v1 files (PRD §7 & §8 #4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestComparison {
    pub left_drive: String,
    pub right_drive: String,
    pub left_disc_id: String,
    pub right_disc_id: String,
    pub all_tracks_identical_pcm: bool,
    pub tracks: Vec<TrackComparison>,
}

pub fn compare_manifests(left: &RipManifestV1, right: &RipManifestV1) -> ManifestComparison {
    let mut track_nums: BTreeSet<TrackNumber> = BTreeSet::new();
    for t in &left.tracks {
        track_nums.insert(t.number);
    }
    for t in &right.tracks {
        track_nums.insert(t.number);
    }

    let mut tracks = Vec::with_capacity(track_nums.len());
    for tn in track_nums {
        let lt = left.tracks.iter().find(|t| t.number == tn);
        let rt = right.tracks.iter().find(|t| t.number == tn);
        let status = match (lt, rt) {
            (None, Some(_)) => TrackComparisonStatus::MissingInLeft,
            (Some(_), None) => TrackComparisonStatus::MissingInRight,
            (Some(a), Some(b)) => {
                if a.frames != b.frames {
                    TrackComparisonStatus::LengthMismatch
                } else {
                    match (&a.pcm_sha256, &b.pcm_sha256) {
                        (Some(sa), Some(sb)) if sa == sb => TrackComparisonStatus::IdenticalPcm,
                        (Some(_), Some(_)) => TrackComparisonStatus::PcmMismatch,
                        _ => TrackComparisonStatus::UnresolvedPcm,
                    }
                }
            }
            (None, None) => unreachable!(),
        };
        tracks.push(TrackComparison {
            track_number: tn,
            status,
            left_frames: lt.map(|t| t.frames),
            right_frames: rt.map(|t| t.frames),
            left_pcm_sha256: lt.and_then(|t| t.pcm_sha256.clone()),
            right_pcm_sha256: rt.and_then(|t| t.pcm_sha256.clone()),
        });
    }

    let all_tracks_identical_pcm = !tracks.is_empty()
        && tracks
            .iter()
            .all(|t| t.status == TrackComparisonStatus::IdenticalPcm);

    ManifestComparison {
        left_drive: format!(
            "{} {} (FW {})",
            left.drive.vendor, left.drive.model, left.drive.firmware
        ),
        right_drive: format!(
            "{} {} (FW {})",
            right.drive.vendor, right.drive.model, right.drive.firmware
        ),
        left_disc_id: left.disc.music_brainz_disc_id.clone(),
        right_disc_id: right.disc.music_brainz_disc_id.clone(),
        all_tracks_identical_pcm,
        tracks,
    }
}

/// MyMediaScanner read-only track interchange record (Architecture §3).
/// Never promotes local secure matches to AccurateRip verified; leaves unavailable
/// legacy quality percentages and defect counts explicitly `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MyMediaScannerTrackRecord {
    pub track_number: u8,
    pub relative_path: Option<String>,
    pub pcm_sha256: Option<String>,
    pub accurate_rip_status: AccurateRipStatus,
    pub accurate_rip_reason: String,
    pub accurate_rip_v1: Option<String>,
    pub accurate_rip_v2: Option<String>,
    pub accurate_rip_confidence: Option<u32>,
    pub peak_level_percent: Option<String>,
    pub extraction_result: ExtractionResult,
    pub quality_percentage: Option<u8>,
    pub defect_count: Option<u32>,
}

/// MyMediaScanner album interchange projection (Architecture §3 & PRD §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MyMediaScannerExport {
    pub source: String,
    pub source_version: String,
    pub schema_version: String,
    pub job_id: String,
    pub music_brainz_disc_id: String,
    pub release_mbid: Option<String>,
    pub complete_lossless_archive: bool,
    pub tracks: Vec<MyMediaScannerTrackRecord>,
}

pub fn to_mymediascanner_export(manifest: &RipManifestV1) -> MyMediaScannerExport {
    let tracks = manifest
        .tracks
        .iter()
        .map(|t| MyMediaScannerTrackRecord {
            track_number: t.number.get(),
            relative_path: t.artifacts.first().map(|a| a.relative_path.clone()),
            pcm_sha256: t.pcm_sha256.clone(),
            // Architecture §3: NEVER promote local SecureLocal to AccurateRip verified!
            accurate_rip_status: t.accurate_rip.status,
            accurate_rip_reason: t.accurate_rip.reason.clone(),
            accurate_rip_v1: t.accurate_rip.v1.clone(),
            accurate_rip_v2: t.accurate_rip.v2.clone(),
            accurate_rip_confidence: t.accurate_rip.confidence,
            peak_level_percent: t.peak_sample.map(|p| {
                let pct = (p as f64 / 32_768.0) * 100.0;
                format!("{pct:.2}%")
            }),
            extraction_result: t.extraction.result,
            quality_percentage: None,
            defect_count: None,
        })
        .collect();

    MyMediaScannerExport {
        source: "rusty-cd-ripper".into(),
        source_version: manifest.application.version.clone(),
        schema_version: manifest.schema_version.clone(),
        job_id: manifest.job_id.clone(),
        music_brainz_disc_id: manifest.disc.music_brainz_disc_id.clone(),
        release_mbid: manifest.disc.release_mbid.clone(),
        complete_lossless_archive: manifest.complete_lossless_archive,
        tracks,
    }
}

fn validate_sha256_hex(s: &str) -> Result<(), ManifestError> {
    if s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(ManifestError::InvalidSha256(s.to_string()))
    }
}

fn validate_ar_hex(s: &str) -> Result<(), ManifestError> {
    if s.len() == 8 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F')) {
        Ok(())
    } else {
        Err(ManifestError::InvalidAccurateRipHex(s.to_string()))
    }
}

/// Render the human-readable `album.rip.txt` report, clearly branded as Rusty CD Ripper (FR-14, PRD §1).
pub fn render_text_report(manifest: &RipManifestV1) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Rusty CD Ripper {} — Extraction Report (Policy: {})\n",
        manifest.application.version, manifest.application.policy_version
    ));
    out.push_str("========================================================================\n");
    out.push_str(&format!("Job ID:           {}\n", manifest.job_id));
    out.push_str(&format!(
        "Created (UTC):    {}\n",
        manifest.created_utc.to_rfc3339()
    ));
    out.push_str(&format!(
        "Drive:            {} {} (FW: {}, Transport: {})\n",
        manifest.drive.vendor,
        manifest.drive.model,
        manifest.drive.firmware,
        manifest.drive.transport
    ));
    out.push_str(&format!(
        "Offset:           {} ({}, source: {})\n",
        manifest
            .drive
            .offset_frames
            .map(|f| format!("{f:+}"))
            .unwrap_or_else(|| "unknown".into()),
        manifest.drive.offset_units,
        manifest.drive.offset_source
    ));
    out.push_str(&format!(
        "Cache Policy:     {} (Secure qualified: {})\n",
        manifest.drive.cache_policy, manifest.drive.qualified_for_secure
    ));
    out.push_str(&format!(
        "MusicBrainz ID:   {}\n",
        manifest.disc.music_brainz_disc_id
    ));
    if let Some(ref ctdb_id) = manifest.disc.ctdb_toc_id {
        out.push_str(&format!("CTDB TOC ID:      {ctdb_id}\n"));
    }
    if let Some(ref ctdb_crc) = manifest.disc.ctdb_disc_crc32 {
        out.push_str(&format!("CTDB Disc CRC32:  {ctdb_crc}\n"));
    }
    out.push_str(&format!(
        "Archive Status:   {}\n",
        if manifest.complete_lossless_archive {
            "COMPLETE LOSSLESS ARCHIVE"
        } else if !manifest.selection.full_disc {
            "PARTIAL SELECTION (NOT A FULL DISC ARCHIVE)"
        } else {
            "INCOMPLETE / REVIEW REQUIRED"
        }
    ));

    if !manifest.selection.omitted_tracks.is_empty() {
        let omitted: Vec<String> = manifest
            .selection
            .omitted_tracks
            .iter()
            .map(|t| t.get().to_string())
            .collect();
        out.push_str(&format!("Omitted Tracks:   {}\n", omitted.join(", ")));
    }

    if !manifest.warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for w in &manifest.warnings {
            out.push_str(&format!("  - {w}\n"));
        }
    }

    out.push_str("\nTracks:\n");
    out.push_str("------------------------------------------------------------------------\n");
    for t in &manifest.tracks {
        out.push_str(&format!(
            "Track {:02} | LBA {}..{} ({} frames)\n",
            t.number.get(),
            t.start_lba.0,
            t.end_lba_exclusive.0,
            t.frames
        ));
        out.push_str(&format!(
            "  Extraction: {} (mode={:?}, min_indep_reads={}, retries={})\n",
            t.extraction.result.display_label(),
            t.extraction.mode,
            t.extraction.min_independent_reads,
            t.extraction.retries
        ));
        out.push_str(&format!(
            "  Reference:  {} (v1={}, v2={}, conf={})\n",
            t.accurate_rip.status.display_label(&t.accurate_rip.reason),
            t.accurate_rip.v1.as_deref().unwrap_or("n/a"),
            t.accurate_rip.v2.as_deref().unwrap_or("n/a"),
            t.accurate_rip
                .confidence
                .map(|c| c.to_string())
                .unwrap_or_else(|| "n/a".into())
        ));
        if let Some(ref sha) = t.pcm_sha256 {
            out.push_str(&format!("  PCM SHA256: {sha}\n"));
        }
        if let Some(peak) = t.peak_sample {
            let pct = (peak as f64 / 32_768.0) * 100.0;
            out.push_str(&format!("  Peak Level: {pct:.2}% ({peak}/32768)\n"));
        }
        for r in &t.extraction.recovered {
            let rel_start_frames = ((r.start_lba.0 - t.start_lba.0).max(0) as u64) * 588;
            let rel_end_frames = ((r.end_lba_exclusive.0 - t.start_lba.0).max(0) as u64) * 588;
            out.push_str(&format!(
                "  Recovered:  {}–{} (LBA {}..{}, cause={:?}, attempts={})\n",
                format_track_time(rel_start_frames),
                format_track_time(rel_end_frames),
                r.start_lba.0,
                r.end_lba_exclusive.0,
                r.cause,
                r.attempts
            ));
        }
        for u in &t.extraction.unresolved {
            let rel_start_frames = ((u.start_lba.0 - t.start_lba.0).max(0) as u64) * 588;
            let rel_end_frames = ((u.end_lba_exclusive.0 - t.start_lba.0).max(0) as u64) * 588;
            out.push_str(&format!(
                "  UNRESOLVED: {}–{} (LBA {}..{}, cause={:?}, attempts={})\n",
                format_track_time(rel_start_frames),
                format_track_time(rel_end_frames),
                u.start_lba.0,
                u.end_lba_exclusive.0,
                u.cause,
                u.attempts
            ));
        }
        if t.artifacts.is_empty() {
            out.push_str("  Artifacts:  none published\n");
        } else {
            for a in &t.artifacts {
                out.push_str(&format!(
                    "  Artifact:   {} [{}] {} ({} bytes, file_sha256={})\n",
                    a.relative_path,
                    a.codec,
                    a.validation_outcome.display_label(),
                    a.byte_length,
                    a.file_sha256
                ));
            }
        }
    }

    if !manifest.reverifications.is_empty() {
        out.push_str("\nReverification History:\n");
        for rev in &manifest.reverifications {
            out.push_str(&format!(
                "  Checked {} — all_passed={}\n",
                rev.checked_utc.to_rfc3339(),
                rev.all_passed
            ));
            for e in &rev.entries {
                out.push_str(&format!(
                    "    Track {:02} {}: {:?} ({})\n",
                    e.track_number.get(),
                    e.relative_path,
                    e.status,
                    e.detail
                ));
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{GOLDEN_TRACK1_SHA256, golden_two_track_toc};

    fn sample_manifest() -> RipManifestV1 {
        RipManifestV1 {
            schema_version: "1.0".into(),
            job_id: "job-1".into(),
            created_utc: Utc::now(),
            application: ApplicationManifest {
                name: "Rusty CD Ripper".into(),
                version: "0.1.0".into(),
                policy_version: POLICY_VERSION.into(),
                backends: BTreeMap::new(),
            },
            drive: DriveManifest {
                vendor: "RCR".into(),
                model: "Sim".into(),
                firmware: "1.0".into(),
                transport: "virtual".into(),
                usb_bridge: None,
                offset_frames: Some(0),
                offset_units: "stereo_sample_frames".into(),
                offset_source: "measured_zero".into(),
                cache_policy: "non_caching_tested".into(),
                qualified_for_secure: true,
            },
            disc: DiscManifest {
                raw_toc: golden_two_track_toc(),
                audio_lead_out_lba: Lba(900),
                music_brainz_disc_id: "test".into(),
                accurate_rip_disc_id: None,
                ctdb_toc_id: None,
                ctdb_disc_crc32: None,
                release_mbid: None,
                medium_position: None,
                catalog_number: None,
                barcode: None,
            },
            settings: SettingsManifest {
                mode: ExtractionMode::Secure,
                requested_targets: vec!["flac".into()],
                offline: true,
            },
            selection: SelectionManifest {
                selected_tracks: vec![TrackNumber::new(1).unwrap()],
                omitted_tracks: vec![TrackNumber::new(2).unwrap()],
                full_disc: false,
            },
            complete: false,
            complete_lossless_archive: false,
            tracks: vec![TrackManifest {
                number: TrackNumber::new(1).unwrap(),
                start_lba: Lba(0),
                end_lba_exclusive: Lba(450),
                frames: 264_600,
                pcm_sha256: Some(GOLDEN_TRACK1_SHA256.into()),
                peak_sample: Some(32_768),
                extraction: ExtractionManifest {
                    mode: ExtractionMode::Secure,
                    result: ExtractionResult::SecureLocal,
                    min_independent_reads: 2,
                    retries: 0,
                    unresolved: vec![],
                    recovered: vec![],
                    test_and_copy_match: None,
                },
                accurate_rip: AccurateRipManifest {
                    status: AccurateRipStatus::NotChecked,
                    reason: "disabled".into(),
                    v1: None,
                    v2: None,
                    confidence: None,
                    records: Vec::new(),
                },
                artifacts: vec![ArtifactManifest {
                    relative_path: "01 - Track 01.flac".into(),
                    codec: "flac".into(),
                    byte_length: 1234,
                    file_sha256: GOLDEN_TRACK1_SHA256.into(),
                    decoded_pcm_sha256: Some(GOLDEN_TRACK1_SHA256.into()),
                    validation_outcome: FileValidationOutcome::FileChecked,
                }],
            }],
            warnings: vec![],
            reverifications: vec![],
        }
    }

    #[test]
    fn validates_major_version_and_path_safety_and_partial_archive_rule() {
        let m = sample_manifest();
        assert!(m.validate().is_ok());
        // Partial selection cannot claim complete lossless archive!
        assert!(!m.compute_complete_lossless_archive());

        let mut bad_ver = m.clone();
        bad_ver.schema_version = "2.0".into();
        assert!(matches!(
            bad_ver.validate(),
            Err(ManifestError::UnsupportedMajorVersion(_))
        ));

        let mut bad_path = m.clone();
        bad_path.tracks[0].artifacts[0].relative_path = "../evil.flac".into();
        assert!(matches!(
            bad_path.validate(),
            Err(ManifestError::UnsafeArtifactPath(_))
        ));

        let report = render_text_report(&m);
        assert!(report.contains("Rusty CD Ripper"));
        assert!(!report.contains("Exact Audio Copy"));
        assert!(report.contains("Omitted Tracks:   2"));
    }

    #[test]
    fn validates_committed_schema_and_fixture_samples() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();

        let schema_raw = std::fs::read_to_string(root.join("docs/schema/rip-v1.schema.json"))
            .expect("schema exists");
        let schema_json: serde_json::Value =
            serde_json::from_str(&schema_raw).expect("valid JSON schema");
        assert!(schema_json["properties"]["schemaVersion"].is_object());

        let valid_raw = std::fs::read_to_string(root.join("fixtures/schema/valid-v1.json"))
            .expect("valid sample exists");
        let valid: RipManifestV1 = serde_json::from_str(&valid_raw).expect("parses valid sample");
        assert!(valid.validate().is_ok());

        let bad_trav_raw =
            std::fs::read_to_string(root.join("fixtures/schema/invalid-path-traversal.json"))
                .expect("invalid traversal sample exists");
        let bad_trav: RipManifestV1 =
            serde_json::from_str(&bad_trav_raw).expect("parses traversal sample");
        assert!(matches!(
            bad_trav.validate(),
            Err(ManifestError::UnsafeArtifactPath(_))
        ));

        let bad_maj_raw =
            std::fs::read_to_string(root.join("fixtures/schema/invalid-unknown-major.json"))
                .expect("invalid major sample exists");
        let bad_maj: RipManifestV1 =
            serde_json::from_str(&bad_maj_raw).expect("parses major sample");
        assert!(matches!(
            bad_maj.validate(),
            Err(ManifestError::UnsupportedMajorVersion(_))
        ));
    }

    #[test]
    fn compare_manifests_distinguishes_identical_pcm_mismatch_and_missing_tracks() {
        let m1 = sample_manifest();
        let m2 = sample_manifest();
        let same = compare_manifests(&m1, &m2);
        assert!(same.all_tracks_identical_pcm);
        assert_eq!(same.tracks[0].status, TrackComparisonStatus::IdenticalPcm);

        let mut m3 = sample_manifest();
        m3.tracks[0].pcm_sha256 = Some(crate::GOLDEN_TRACK2_SHA256.into());
        let diff = compare_manifests(&m1, &m3);
        assert!(!diff.all_tracks_identical_pcm);
        assert_eq!(diff.tracks[0].status, TrackComparisonStatus::PcmMismatch);

        let mut m4 = sample_manifest();
        m4.tracks.clear();
        let missing = compare_manifests(&m1, &m4);
        assert!(!missing.all_tracks_identical_pcm);
        assert_eq!(
            missing.tracks[0].status,
            TrackComparisonStatus::MissingInRight
        );

        // Architecture §3: MyMediaScanner export NEVER promotes local SecureLocal to AccurateRip verified
        // and leaves unavailable qualityPercentage and defectCount explicitly null!
        let mms = to_mymediascanner_export(&m1);
        assert_eq!(mms.source, "rusty-cd-ripper");
        assert_eq!(
            mms.tracks[0].extraction_result,
            ExtractionResult::SecureLocal
        );
        assert_eq!(
            mms.tracks[0].accurate_rip_status,
            AccurateRipStatus::NotChecked
        );
        assert_eq!(mms.tracks[0].peak_level_percent.as_deref(), Some("100.00%"));
        assert!(mms.tracks[0].quality_percentage.is_none());
        assert!(mms.tracks[0].defect_count.is_none());
    }
}
