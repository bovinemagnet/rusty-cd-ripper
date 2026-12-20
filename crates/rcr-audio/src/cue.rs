use crate::spool::AudioError;
use rcr_core::{AlbumMetadata, TrackNumber, validate_safe_relative_path};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueTrackEntry {
    pub number: TrackNumber,
    pub relative_filename: String,
    pub title: String,
    pub performer: String,
    pub isrc: Option<String>,
}

/// Emit UTF-8 per-file CUE sheet for a complete lossless audio set (FR-14, ADR-07).
/// Uses relative FILE entries, WAVE file-type token (compatible with MyMediaScanner / dart_cue),
/// physical TRACK nn AUDIO and INDEX 01 00:00:00 per file. Never invents INDEX 00 from silence.
pub fn generate_per_file_cue(
    metadata: &AlbumMetadata,
    disc_id: &str,
    entries: &[CueTrackEntry],
    full_disc: bool,
) -> Result<String, AudioError> {
    if !full_disc {
        return Err(AudioError::CueError(
            "CUE omitted for partial selection (only emitted for complete lossless audio set)"
                .into(),
        ));
    }
    if entries.is_empty() {
        return Err(AudioError::CueError(
            "no tracks provided for CUE sheet".into(),
        ));
    }

    let mut out = String::new();
    out.push_str(&format!("REM DISCNUMBER {}\n", metadata.disc_number));
    out.push_str(&format!("REM TOTALDISCS {}\n", metadata.disc_total));
    if !metadata.genre.value.trim().is_empty() {
        out.push_str(&format!("REM GENRE {}\n", quote_cue(&metadata.genre.value)));
    }
    if !metadata.release_date.value.trim().is_empty() {
        out.push_str(&format!(
            "REM DATE {}\n",
            metadata.release_date.value.trim()
        ));
    }
    out.push_str(&format!("REM DISCID {disc_id}\n"));
    out.push_str(&format!(
        "REM COMMENT \"Rusty CD Ripper {}\"\n",
        env!("CARGO_PKG_VERSION")
    ));
    if let Some(ref cat) = metadata.catalog_number
        && cat.len() == 13
        && cat.chars().all(|c| c.is_ascii_digit())
    {
        out.push_str(&format!("CATALOG {cat}\n"));
    }
    out.push_str(&format!(
        "PERFORMER {}\n",
        quote_cue(&metadata.album_artist.value)
    ));
    out.push_str(&format!("TITLE {}\n", quote_cue(&metadata.album.value)));

    for e in entries {
        validate_safe_relative_path(Path::new(&e.relative_filename))
            .map_err(|err| AudioError::CueError(err.to_string()))?;
        out.push_str(&format!("FILE {} WAVE\n", quote_cue(&e.relative_filename)));
        out.push_str(&format!("  TRACK {:02} AUDIO\n", e.number.get()));
        out.push_str(&format!("    TITLE {}\n", quote_cue(&e.title)));
        out.push_str(&format!("    PERFORMER {}\n", quote_cue(&e.performer)));
        if let Some(ref isrc) = e.isrc
            && !isrc.trim().is_empty()
        {
            out.push_str(&format!("    ISRC {}\n", isrc.trim()));
        }
        out.push_str("    INDEX 01 00:00:00\n");
    }

    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCueTrack {
    pub file: String,
    pub track_number: u8,
    pub index01: String,
    pub title: Option<String>,
    pub performer: Option<String>,
}

/// Narrow CUE parser/validator verifying every FILE and INDEX 01 resolves cleanly (FR-14, MyMediaScanner parity).
pub fn parse_and_validate_cue(
    cue_text: &str,
    album_dir: Option<&Path>,
) -> Result<Vec<ParsedCueTrack>, AudioError> {
    let mut tracks = Vec::new();
    let mut current_file: Option<String> = None;
    let mut current_track: Option<ParsedCueTrack> = None;

    for raw_line in cue_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("REM ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("FILE ") {
            if let Some(t) = current_track.take() {
                tracks.push(t);
            }
            let file_name = extract_cue_quoted(rest)
                .ok_or_else(|| AudioError::CueError(format!("malformed FILE line: {line}")))?;
            validate_safe_relative_path(Path::new(&file_name))
                .map_err(|e| AudioError::CueError(e.to_string()))?;
            if let Some(dir) = album_dir
                && !dir.join(&file_name).exists()
            {
                return Err(AudioError::CueError(format!(
                    "CUE FILE target does not exist: {file_name}"
                )));
            }
            current_file = Some(file_name);
        } else if let Some(rest) = line.strip_prefix("TRACK ") {
            if let Some(t) = current_track.take() {
                tracks.push(t);
            }
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() != 2 || parts[1] != "AUDIO" {
                return Err(AudioError::CueError(format!("invalid TRACK line: {line}")));
            }
            let num: u8 = parts[0]
                .parse()
                .map_err(|_| AudioError::CueError(format!("bad track number: {}", parts[0])))?;
            let file = current_file
                .clone()
                .ok_or_else(|| AudioError::CueError("TRACK before FILE".into()))?;
            current_track = Some(ParsedCueTrack {
                file,
                track_number: num,
                index01: String::new(),
                title: None,
                performer: None,
            });
        } else if let Some(rest) = line.strip_prefix("INDEX 01 ") {
            let t = current_track
                .as_mut()
                .ok_or_else(|| AudioError::CueError("INDEX 01 before TRACK".into()))?;
            let ts = rest.trim();
            validate_cue_msf_str(ts)?;
            t.index01 = ts.to_string();
        } else if let Some(rest) = line.strip_prefix("TITLE ") {
            if let Some(t) = current_track.as_mut() {
                t.title = extract_cue_quoted(rest);
            }
        } else if let Some(rest) = line.strip_prefix("PERFORMER ")
            && let Some(t) = current_track.as_mut()
        {
            t.performer = extract_cue_quoted(rest);
        }
    }

    if let Some(t) = current_track.take() {
        tracks.push(t);
    }

    if tracks.is_empty() {
        return Err(AudioError::CueError("CUE contains no tracks".into()));
    }
    for t in &tracks {
        if t.index01.is_empty() {
            return Err(AudioError::CueError(format!(
                "track {:02} missing INDEX 01",
                t.track_number
            )));
        }
    }
    Ok(tracks)
}

fn quote_cue(s: &str) -> String {
    let escaped = s.replace('"', "'").replace(['\r', '\n'], " ");
    format!("\"{escaped}\"")
}

fn extract_cue_quoted(rest: &str) -> Option<String> {
    let start = rest.find('"')?;
    let after = &rest[start + 1..];
    let end = after.find('"')?;
    Some(after[..end].to_string())
}

fn validate_cue_msf_str(ts: &str) -> Result<(), AudioError> {
    let parts: Vec<&str> = ts.split(':').collect();
    if parts.len() != 3 {
        return Err(AudioError::CueError(format!("invalid CUE timestamp: {ts}")));
    }
    let _m: u32 = parts[0]
        .parse()
        .map_err(|_| AudioError::CueError(format!("invalid CUE minutes: {ts}")))?;
    let s: u32 = parts[1]
        .parse()
        .map_err(|_| AudioError::CueError(format!("invalid CUE seconds: {ts}")))?;
    let f: u32 = parts[2]
        .parse()
        .map_err(|_| AudioError::CueError(format!("invalid CUE frames: {ts}")))?;
    if s >= 60 || f >= 75 {
        return Err(AudioError::CueError(format!(
            "out-of-range CUE timestamp: {ts}"
        )));
    }
    Ok(())
}
