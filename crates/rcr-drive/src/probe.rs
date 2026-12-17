use chrono::Utc;
use rcr_core::{
    CachePolicy, CapabilityState, Drive, DriveError, DriveProfile, Lba, ReadFlags, ReadRequest,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveProbeReport {
    pub drive_id: String,
    pub toc_readable: bool,
    pub raw_audio_readable: bool,
    pub repeat_read_stable: bool,
    pub c2_reported: bool,
    pub cache_eviction_tested: bool,
    pub qualified_for_secure: bool,
    pub limitations: Vec<String>,
    pub updated_profile: DriveProfile,
}

/// Guided read-only drive capability probe (FR-03, ADR-03).
/// Tests TOC read, raw audio read, repeat stability, and cache policy conservatively.
/// Never infers cache safety from a single timing measurement or C2 reliability from a feature bit.
pub fn run_readonly_drive_probe(drive: &mut dyn Drive) -> Result<DriveProbeReport, DriveError> {
    let mut profile = drive.profile();
    let mut limitations = Vec::new();

    let snapshot = drive.inspect()?;
    let first_audio = &snapshot.layout.audio_tracks[0];
    let probe_lba = first_audio.start_lba;

    let req1 = ReadRequest {
        request_id: 900_001,
        start_lba: probe_lba,
        sector_count: 1,
        expected_generation: snapshot.media_generation,
        deadline_ms: 10_000,
        flags: ReadFlags {
            request_c2: true,
            force_unit_access: false,
        },
    };
    let obs1 = drive.read_once(req1)?;
    let req2 = ReadRequest {
        request_id: 900_002,
        start_lba: probe_lba,
        sector_count: 1,
        expected_generation: snapshot.media_generation,
        deadline_ms: 10_000,
        flags: ReadFlags {
            request_c2: true,
            force_unit_access: true,
        },
    };
    let obs2 = drive.read_once(req2)?;

    let repeat_read_stable =
        obs1.data == obs2.data && obs1.data.len() == rcr_core::BYTES_PER_SECTOR;
    if repeat_read_stable && profile.caps.accurate_stream == CapabilityState::Unknown {
        // Note: a single matching repeat does NOT prove accurate_stream on real hardware
        // without multi-offset verification, so we only record Reported unless already Tested!
        profile.caps.accurate_stream = CapabilityState::Reported;
        limitations.push(
            "Single-sector repeat matched, but full accurate-stream qualification requires multi-boundary hardware testing"
                .into(),
        );
    }

    if obs2.provenance.served_from_cache_suspected {
        profile.caps.cache_policy = CachePolicy::Unknown;
        limitations.push(
            "Repeat read showed suspected cache hit; validated eviction bound required before secure badge"
                .into(),
        );
    }

    if obs1.provenance.hidden_retries_possible || obs2.provenance.hidden_retries_possible {
        limitations.push(
            "Backend may perform hidden internal retries; observations cannot earn independent votes"
                .into(),
        );
    }

    let c2_reported = obs1.c2_availability == rcr_core::C2Availability::Available;
    if c2_reported && profile.caps.c2_pointers == CapabilityState::Unknown {
        profile.caps.c2_pointers = CapabilityState::Reported;
    }

    for gap in profile.qualification_gaps() {
        limitations.push(gap);
    }

    profile.evidence_date_utc = Some(Utc::now());
    let qualified = profile.qualified_for_secure();

    Ok(DriveProbeReport {
        drive_id: drive.id().to_string(),
        toc_readable: true,
        raw_audio_readable: true,
        repeat_read_stable,
        c2_reported,
        cache_eviction_tested: matches!(
            profile.caps.cache_policy,
            CachePolicy::NonCachingTested | CachePolicy::EvictionValidated { .. }
        ),
        qualified_for_secure: qualified,
        limitations,
        updated_profile: profile,
    })
}

/// Build an explicit cache eviction test plan: returns target LBA and disjoint flush LBA range.
pub fn plan_cache_eviction_range(
    target: Lba,
    min_permitted: Lba,
    max_permitted_excl: Lba,
    required_sectors: u32,
) -> Option<(Lba, u32)> {
    let before = (target.0 - min_permitted.0).max(0) as u32;
    if before >= required_sectors {
        return Some((min_permitted, required_sectors));
    }
    let after_start = Lba(target.0 + 1);
    let after = (max_permitted_excl.0 - after_start.0).max(0) as u32;
    if after >= required_sectors {
        return Some((after_start, required_sectors));
    }
    None
}

/// Detect exact signed sample offset `k` (in stereo sample frames, range `[-max_offset, +max_offset]`)
/// by matching raw sectors read from `drive` against a known canonical reference PCM buffer (FR-03, ADR-02).
///
/// Output frame `i` equals raw frame `i + k`.
/// Returns `Some(OffsetCorrection::Known { frames: k, source: MeasuredZero | Calibrated, .. })`
/// only when a UNIQUE exact match exists (never guesses on silence or repeating patterns!).
pub fn calibrate_offset_against_reference(
    drive: &mut dyn Drive,
    anchor_lba: Lba,
    reference_frames: &[[i16; 2]],
    reference_start_lba: Lba,
    max_offset_frames: i32,
) -> Result<Option<rcr_core::OffsetCorrection>, DriveError> {
    let snapshot = drive.inspect()?;
    let req = ReadRequest {
        request_id: 950_001,
        start_lba: anchor_lba,
        sector_count: 1,
        expected_generation: snapshot.media_generation,
        deadline_ms: 10_000,
        flags: ReadFlags::default(),
    };
    let obs = drive.read_once(req)?;
    let raw_frames =
        rcr_core::le_bytes_to_frames(&obs.data).map_err(|e| DriveError::Fatal(e.to_string()))?;
    if raw_frames.len() != rcr_core::FRAMES_PER_SECTOR {
        return Err(DriveError::ShortTransfer {
            expected: rcr_core::BYTES_PER_SECTOR,
            actual: obs.data.len(),
        });
    }

    let anchor_abs_frame = (anchor_lba.0 as i64) * (rcr_core::FRAMES_PER_SECTOR as i64);
    let ref_base_frame = (reference_start_lba.0 as i64) * (rcr_core::FRAMES_PER_SECTOR as i64);
    let mut matches: Vec<i32> = Vec::new();

    for k in -max_offset_frames..=max_offset_frames {
        // Since raw[j] = reference[j - k], raw sector at `anchor_abs_frame` corresponds to
        // reference frames starting at `anchor_abs_frame - k`.
        let ref_rel = (anchor_abs_frame - k as i64) - ref_base_frame;
        if ref_rel < 0 {
            continue;
        }
        let start_idx = ref_rel as usize;
        let end_idx = start_idx + rcr_core::FRAMES_PER_SECTOR;
        if end_idx > reference_frames.len() {
            continue;
        }
        if reference_frames[start_idx..end_idx] == raw_frames[..] {
            matches.push(k);
            if matches.len() > 1 {
                // Ambiguous (e.g., silence or repeating pattern) — refuse to guess!
                return Ok(None);
            }
        }
    }

    if let [k] = matches.as_slice() {
        let source = if *k == 0 {
            rcr_core::OffsetSource::MeasuredZero
        } else {
            rcr_core::OffsetSource::Calibrated
        };
        Ok(Some(rcr_core::OffsetCorrection::Known {
            frames: *k,
            source,
            calibrated_utc: Some(Utc::now()),
        }))
    } else {
        Ok(None)
    }
}
