use rcr_core::{
    AccurateRipChecksums, AccurateRipDiscId, AccurateRipManifest, AccurateRipMatchRecord,
    AccurateRipStatus,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AccurateRipError {
    #[error("AccurateRip online lookup is disabled in this build (ADR-05)")]
    OnlineDisabled,
    #[error("malformed AccurateRip binary response: {0}")]
    MalformedResponse(String),
    #[error("network/HTTP error: {0}")]
    Network(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccurateRipTrackRecord {
    pub confidence: u8,
    pub crc: u32,
    pub offset_450_crc: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccurateRipPressing {
    pub track_count: u8,
    pub disc_id1: u32,
    pub disc_id2: u32,
    pub cddb_disc_id: u32,
    pub tracks: Vec<AccurateRipTrackRecord>,
}

/// Parse an AccurateRip binary response buffer (`dBAR-*.bin`) into pressing records (ADR-05).
/// Distinctly rejects truncated or malformed payloads rather than treating them as absent.
pub fn parse_accuraterip_response(
    bytes: &[u8],
) -> Result<Vec<AccurateRipPressing>, AccurateRipError> {
    if bytes.is_empty() {
        return Err(AccurateRipError::MalformedResponse(
            "empty response body".into(),
        ));
    }

    let mut pressings = Vec::new();
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        if bytes.len() - cursor < 13 {
            return Err(AccurateRipError::MalformedResponse(format!(
                "truncated pressing header at offset {cursor}"
            )));
        }
        let track_count = bytes[cursor];
        if track_count == 0 || track_count > 99 {
            return Err(AccurateRipError::MalformedResponse(format!(
                "invalid track count {track_count} at offset {cursor}"
            )));
        }
        let disc_id1 = u32::from_le_bytes(bytes[cursor + 1..cursor + 5].try_into().unwrap());
        let disc_id2 = u32::from_le_bytes(bytes[cursor + 5..cursor + 9].try_into().unwrap());
        let cddb_disc_id = u32::from_le_bytes(bytes[cursor + 9..cursor + 13].try_into().unwrap());
        cursor += 13;

        let tracks_bytes = (track_count as usize) * 9;
        if bytes.len() - cursor < tracks_bytes {
            return Err(AccurateRipError::MalformedResponse(format!(
                "truncated track records at offset {cursor}: need {tracks_bytes} bytes"
            )));
        }

        let mut tracks = Vec::with_capacity(track_count as usize);
        for _ in 0..track_count {
            let confidence = bytes[cursor];
            let crc = u32::from_le_bytes(bytes[cursor + 1..cursor + 5].try_into().unwrap());
            let offset_450_crc =
                u32::from_le_bytes(bytes[cursor + 5..cursor + 9].try_into().unwrap());
            cursor += 9;
            tracks.push(AccurateRipTrackRecord {
                confidence,
                crc,
                offset_450_crc,
            });
        }

        pressings.push(AccurateRipPressing {
            track_count,
            disc_id1,
            disc_id2,
            cddb_disc_id,
            tracks,
        });
    }

    Ok(pressings)
}

/// Encode pressing records into the canonical binary `dBAR-*.bin` wire format (for fixtures & tests).
pub fn encode_accuraterip_response(pressings: &[AccurateRipPressing]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in pressings {
        out.push(p.track_count);
        out.extend_from_slice(&p.disc_id1.to_le_bytes());
        out.extend_from_slice(&p.disc_id2.to_le_bytes());
        out.extend_from_slice(&p.cddb_disc_id.to_le_bytes());
        for t in &p.tracks {
            out.push(t.confidence);
            out.extend_from_slice(&t.crc.to_le_bytes());
            out.extend_from_slice(&t.offset_450_crc.to_le_bytes());
        }
    }
    out
}

/// Compare local AccurateRip v1/v2 checksums for a physical track against parsed pressing records (ADR-05).
///
/// Rules:
/// - Matches full disc identity (`track_count`, `disc_id1`, `disc_id2`, `cddb_disc_id`) and physical track index.
/// - Prefers v2 match over v1 match; retains per-record confidence (never sums unrelated matches!).
/// - If comparable entries exist and none match, returns `AccurateRipStatus::Mismatch`.
/// - If no eligible pressing entries match disc identity, returns `AccurateRipStatus::NotFound`.
/// - If drive offset is unknown, returns `AccurateRipStatus::NotChecked` (`incomparable_unknown_offset`).
pub fn compare_track_against_pressings(
    disc_id: &AccurateRipDiscId,
    physical_track_1based: u8,
    local: AccurateRipChecksums,
    offset_known: bool,
    pressings: &[AccurateRipPressing],
) -> AccurateRipManifest {
    if !offset_known {
        return AccurateRipManifest {
            status: AccurateRipStatus::NotChecked,
            reason: "incomparable_unknown_offset".into(),
            v1: Some(local.v1_hex()),
            v2: Some(local.v2_hex()),
            confidence: None,
            records: Vec::new(),
        };
    }

    let track_idx = (physical_track_1based as usize).saturating_sub(1);
    let eligible: Vec<&AccurateRipTrackRecord> = pressings
        .iter()
        .filter(|p| {
            p.track_count == disc_id.track_count
                && p.disc_id1 == disc_id.disc_id1
                && p.disc_id2 == disc_id.disc_id2
                && p.cddb_disc_id == disc_id.cddb_disc_id
        })
        .filter_map(|p| p.tracks.get(track_idx))
        .filter(|t| t.confidence > 0)
        .collect();

    if eligible.is_empty() {
        return AccurateRipManifest {
            status: AccurateRipStatus::NotFound,
            reason: "absent_in_response".into(),
            v1: Some(local.v1_hex()),
            v2: Some(local.v2_hex()),
            confidence: None,
            records: Vec::new(),
        };
    }

    // Retain per-record detail (ADR-05: algorithm, checksum, confidence — never collapsing unrelated pressings!)
    let records: Vec<AccurateRipMatchRecord> = eligible
        .iter()
        .map(|t| {
            let (algorithm, matched) = if t.crc == local.v2 {
                ("v2".to_string(), true)
            } else if t.crc == local.v1 {
                ("v1".to_string(), true)
            } else {
                ("comparable".to_string(), false)
            };
            AccurateRipMatchRecord {
                algorithm,
                checksum: format!("{:08X}", t.crc),
                confidence: t.confidence as u32,
                matched,
            }
        })
        .collect();

    // Check v2 match first (taking single best matching pressing confidence — never summing unrelated records!)
    if let Some(best_v2) = eligible
        .iter()
        .filter(|t| t.crc == local.v2)
        .max_by_key(|t| t.confidence)
    {
        return AccurateRipManifest {
            status: AccurateRipStatus::Verified,
            reason: "matched_accuraterip_v2".into(),
            v1: Some(local.v1_hex()),
            v2: Some(local.v2_hex()),
            confidence: Some(best_v2.confidence as u32),
            records,
        };
    }

    // Check v1 match next
    if let Some(best_v1) = eligible
        .iter()
        .filter(|t| t.crc == local.v1)
        .max_by_key(|t| t.confidence)
    {
        return AccurateRipManifest {
            status: AccurateRipStatus::Verified,
            reason: "matched_accuraterip_v1".into(),
            v1: Some(local.v1_hex()),
            v2: Some(local.v2_hex()),
            confidence: Some(best_v1.confidence as u32),
            records,
        };
    }

    // Comparable entries exist, none matched -> explicit Mismatch!
    AccurateRipManifest {
        status: AccurateRipStatus::Mismatch,
        reason: format!(
            "comparable_pressings_mismatch ({} pressing records checked)",
            eligible.len()
        ),
        v1: Some(local.v1_hex()),
        v2: Some(local.v2_hex()),
        confidence: None,
        records,
    }
}

/// Build an offline/disabled AccurateRip manifest preserving local v1/v2 values without falsely calling it a mismatch (FR-15).
pub fn offline_accuraterip_manifest(
    local: Option<AccurateRipChecksums>,
    reason: &str,
) -> AccurateRipManifest {
    AccurateRipManifest {
        status: AccurateRipStatus::NotChecked,
        reason: reason.to_string(),
        v1: local.map(|c| c.v1_hex()),
        v2: local.map(|c| c.v2_hex()),
        confidence: None,
        records: Vec::new(),
    }
}

/// Fetch AccurateRip response from an explicit endpoint when `accuraterip-online` feature is enabled.
/// In default public builds, this is disabled at compile time per ADR-05.
pub async fn fetch_accuraterip_online(
    _base_url: &str,
    _disc_id: &AccurateRipDiscId,
) -> Result<Option<Vec<AccurateRipPressing>>, AccurateRipError> {
    #[cfg(not(feature = "accuraterip-online"))]
    {
        Err(AccurateRipError::OnlineDisabled)
    }

    #[cfg(feature = "accuraterip-online")]
    {
        let url = format!(
            "{}/{}",
            _base_url.trim_end_matches('/'),
            _disc_id.relative_url_path()
        );
        let client = reqwest::Client::builder()
            .user_agent(format!("RustyCdRipper/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| AccurateRipError::Network(e.to_string()))?;
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| AccurateRipError::Network(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(AccurateRipError::Network(format!("HTTP {}", resp.status())));
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| AccurateRipError::Network(e.to_string()))?;
        let parsed = parse_accuraterip_response(&body)?;
        Ok(Some(parsed))
    }
}
