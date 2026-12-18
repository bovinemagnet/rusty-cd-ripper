use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyRipperKind {
    ExactAudioCopy,
    XLosslessDecoder,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyTrackLog {
    pub number: u8,
    pub peak_level_percent: Option<String>,
    pub test_crc: Option<String>,
    pub copy_crc: Option<String>,
    pub test_and_copy_match: Option<bool>,
    pub accurate_rip_status: String,
    pub accurate_rip_confidence: Option<u32>,
    pub copy_ok: Option<bool>,
}

/// Read-only structured summary of a historical EAC or XLD rip log (PRD §8 #2).
/// Never promotes local-only results to AccurateRip verified and never alters archived audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyRipLogSummary {
    pub ripper: LegacyRipperKind,
    pub drive_model: Option<String>,
    pub read_offset_correction: Option<i32>,
    pub accurate_stream: Option<bool>,
    pub defeat_audio_cache: Option<bool>,
    pub c2_pointers_used: Option<bool>,
    pub tracks: Vec<LegacyTrackLog>,
}

/// Parse a historical EAC or XLD text log read-only without panicking on arbitrary text.
pub fn parse_legacy_rip_log(text: &str) -> LegacyRipLogSummary {
    let mut ripper = LegacyRipperKind::Unknown;
    let mut drive_model = None;
    let mut read_offset_correction = None;
    let mut accurate_stream = None;
    let mut defeat_audio_cache = None;
    let mut c2_pointers_used = None;
    let mut tracks: Vec<LegacyTrackLog> = Vec::new();
    let mut current_track: Option<LegacyTrackLog> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if ripper == LegacyRipperKind::Unknown {
            if line.contains("Exact Audio Copy") {
                ripper = LegacyRipperKind::ExactAudioCopy;
            } else if line.contains("X Lossless Decoder")
                || line.starts_with("XLD extraction logfile")
            {
                ripper = LegacyRipperKind::XLosslessDecoder;
            }
        }

        if let Some(v) = after_colon(line, "Used drive") {
            drive_model = Some(v.to_string());
        } else if let Some(v) = after_colon(line, "Read offset correction") {
            read_offset_correction = parse_leading_signed_int(v);
        } else if let Some(v) = after_colon(line, "Utilize accurate stream") {
            accurate_stream = parse_yes_no(v);
        } else if let Some(v) = after_colon(line, "Defeat audio cache") {
            defeat_audio_cache = parse_yes_no(v);
        } else if let Some(v) = after_colon(line, "Make use of C2 pointers")
            .or_else(|| after_colon(line, "Use C2 information"))
        {
            c2_pointers_used = parse_yes_no(v);
        }

        // Track section header: "Track  1" or "Track 01"
        if let Some(rest) = line.strip_prefix("Track ")
            && let Some(num) = rest
                .split_whitespace()
                .next()
                .and_then(|tok| tok.parse::<u8>().ok())
            && (1..=99).contains(&num)
        {
            if let Some(prev) = current_track.take() {
                tracks.push(prev);
            }
            current_track = Some(LegacyTrackLog {
                number: num,
                peak_level_percent: None,
                test_crc: None,
                copy_crc: None,
                test_and_copy_match: None,
                accurate_rip_status: "not_checked".into(),
                accurate_rip_confidence: None,
                copy_ok: None,
            });
            continue;
        }

        if let Some(ref mut trk) = current_track {
            if let Some(v) =
                after_key_optional_colon(line, "Peak level").or_else(|| after_colon(line, "Peak"))
            {
                trk.peak_level_percent = Some(v.to_string());
            } else if let Some(v) = after_key_optional_colon(line, "Test CRC")
                .or_else(|| after_colon(line, "CRC32 hash (test run)"))
            {
                trk.test_crc = v.split_whitespace().next().map(|s| s.to_uppercase());
            } else if let Some(v) = after_key_optional_colon(line, "Copy CRC")
                .or_else(|| after_colon(line, "CRC32 hash"))
            {
                trk.copy_crc = v.split_whitespace().next().map(|s| s.to_uppercase());
            } else if line.contains("Accurately ripped") {
                trk.accurate_rip_status = "verified".into();
                trk.accurate_rip_confidence = extract_confidence(line);
            } else if line.contains("Cannot be verified as accurate")
                || line.contains("AccurateRip mismatch")
            {
                trk.accurate_rip_status = "mismatch".into();
            } else if line.contains("Track not present in AccurateRip")
                || line.contains("Not found in AccurateRip")
            {
                trk.accurate_rip_status = "not_found".into();
            } else if line.eq_ignore_ascii_case("Copy OK") || line.contains("No errors occurred") {
                trk.copy_ok = Some(true);
            } else if line.contains("Copy finished") && line.contains("error") {
                trk.copy_ok = Some(false);
            }

            if let (Some(tc), Some(cc)) = (&trk.test_crc, &trk.copy_crc) {
                trk.test_and_copy_match = Some(tc == cc);
            }
        }
    }

    if let Some(last) = current_track.take() {
        tracks.push(last);
    }

    LegacyRipLogSummary {
        ripper,
        drive_model,
        read_offset_correction,
        accurate_stream,
        defeat_audio_cache,
        c2_pointers_used,
        tracks,
    }
}

fn after_colon<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?;
    let (_, val) = rest.split_once(':')?;
    Some(val.trim())
}

fn after_key_optional_colon<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?.trim_start();
    if let Some(after) = rest.strip_prefix(':') {
        Some(after.trim())
    } else if !rest.is_empty() {
        Some(rest.trim())
    } else {
        None
    }
}

fn parse_leading_signed_int(val: &str) -> Option<i32> {
    let tok = val.split_whitespace().next()?;
    tok.parse::<i32>().ok()
}

fn parse_yes_no(val: &str) -> Option<bool> {
    let low = val.to_ascii_lowercase();
    if low.starts_with("yes") || low.starts_with("true") {
        Some(true)
    } else if low.starts_with("no") || low.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn extract_confidence(line: &str) -> Option<u32> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("confidence ")?;
    let after = &lower[idx + "confidence ".len()..];
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_eac_and_xld_logs_accurately() {
        let eac = "\
Exact Audio Copy V1.6 from 23. October 2020
Used drive  : ASUS    BW-16D1HT   Adapter: 1  ID: 0
Utilize accurate stream : Yes
Defeat audio cache      : Yes
Make use of C2 pointers : No
Read offset correction  : +6

Track  1
     Peak level 98.4 %
     Test CRC 501EE8A0
     Copy CRC 501EE8A0
     Accurately ripped (confidence 14)  [614DBD6F]
     Copy OK

Track  2
     Peak level 95.1 %
     Test CRC 3A35B19C
     Copy CRC 3A35B19C
     Track not present in AccurateRip database
     Copy OK
";
        let parsed = parse_legacy_rip_log(eac);
        assert_eq!(parsed.ripper, LegacyRipperKind::ExactAudioCopy);
        assert_eq!(parsed.read_offset_correction, Some(6));
        assert_eq!(parsed.accurate_stream, Some(true));
        assert_eq!(parsed.defeat_audio_cache, Some(true));
        assert_eq!(parsed.c2_pointers_used, Some(false));
        assert_eq!(parsed.tracks.len(), 2);
        assert_eq!(parsed.tracks[0].test_and_copy_match, Some(true));
        assert_eq!(parsed.tracks[0].accurate_rip_status, "verified");
        assert_eq!(parsed.tracks[0].accurate_rip_confidence, Some(14));
        assert_eq!(parsed.tracks[1].accurate_rip_status, "not_found");

        let xld = "\
X Lossless Decoder version 20240101 (156.0)
Used drive : ASUS BW-16D1HT (revision 1.01)
Read offset correction : +6

Track 01
    CRC32 hash (test run) : AABBCCDD
    CRC32 hash            : AABBCCDD
    Peak                  : 0.9912
    AccurateRip mismatch
";
        let xp = parse_legacy_rip_log(xld);
        assert_eq!(xp.ripper, LegacyRipperKind::XLosslessDecoder);
        assert_eq!(xp.tracks.len(), 1);
        assert_eq!(xp.tracks[0].accurate_rip_status, "mismatch");
        assert_eq!(xp.tracks[0].test_and_copy_match, Some(true));
    }

    proptest! {
        #[test]
        fn legacy_log_parser_never_panics_on_arbitrary_text(input in ".*") {
            let _ = parse_legacy_rip_log(&input);
        }
    }
}
