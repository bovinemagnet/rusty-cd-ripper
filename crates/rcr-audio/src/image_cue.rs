use crate::encoder::{Encoder, TrackTags};
use crate::flac::FlacEncoder;
use crate::spool::AudioError;
use crate::verify::{stream_decode_lossless_frames, verify_lossless_against_source};
use rcr_core::{
    FRAMES_PER_SECTOR, Lba, RipManifestV1, StreamingSha256, TrackKind, TrackNumber, format_cue_msf,
    frames_to_le_bytes,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageRegionKind {
    CoveredAudio,
    HtoaDeferred,
    SkippedDataSession,
    UnresolvedGap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageRegion {
    pub start_lba: Lba,
    pub end_lba_exclusive: Lba,
    pub kind: CoverageRegionKind,
    pub track_number: Option<TrackNumber>,
    pub note: String,
}

/// Explicit disc coverage map documenting every physical sector range (PRD §8 #1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscCoverageMap {
    pub disc_id: String,
    pub audio_lead_out_lba: Lba,
    pub total_covered_frames: u64,
    pub regions: Vec<CoverageRegion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SingleImageBuildResult {
    pub image_flac_path: PathBuf,
    pub image_cue_path: PathBuf,
    pub coverage_path: PathBuf,
    pub total_frames: u64,
    pub combined_pcm_sha256: String,
    pub file_sha256: String,
    pub coverage: DiscCoverageMap,
}

/// Build an explicit `DiscCoverageMap` from a validated Manifest v1 without inventing gaps (PRD §8 #1).
pub fn build_disc_coverage_map(manifest: &RipManifestV1) -> DiscCoverageMap {
    let mut regions = Vec::new();
    let mut total_covered_frames = 0u64;

    if let Some(first_audio) = manifest.tracks.first()
        && first_audio.start_lba.0 > 0
    {
        regions.push(CoverageRegion {
            start_lba: Lba(0),
            end_lba_exclusive: first_audio.start_lba,
            kind: CoverageRegionKind::HtoaDeferred,
            track_number: None,
            note: "Pre-track-01 HTOA region deferred (not included in image)".into(),
        });
    }

    for t in &manifest.tracks {
        if t.extraction.result.is_publishable_pcm() && !t.artifacts.is_empty() {
            total_covered_frames += t.frames;
            regions.push(CoverageRegion {
                start_lba: t.start_lba,
                end_lba_exclusive: t.end_lba_exclusive,
                kind: CoverageRegionKind::CoveredAudio,
                track_number: Some(t.number),
                note: format!("Verified audio track {:02}", t.number.get()),
            });
        } else {
            regions.push(CoverageRegion {
                start_lba: t.start_lba,
                end_lba_exclusive: t.end_lba_exclusive,
                kind: CoverageRegionKind::UnresolvedGap,
                track_number: Some(t.number),
                note: format!(
                    "Track {:02} unresolved or missing artifact (omitted from image)",
                    t.number.get()
                ),
            });
        }
    }

    for raw_t in &manifest.disc.raw_toc.tracks {
        if raw_t.kind == TrackKind::Data {
            regions.push(CoverageRegion {
                start_lba: raw_t.start_lba,
                end_lba_exclusive: manifest.disc.raw_toc.lead_out_lba,
                kind: CoverageRegionKind::SkippedDataSession,
                track_number: Some(raw_t.number),
                note: "Data track / session explicitly skipped (never read as audio)".into(),
            });
        }
    }

    DiscCoverageMap {
        disc_id: manifest.disc.music_brainz_disc_id.clone(),
        audio_lead_out_lba: manifest.disc.audio_lead_out_lba,
        total_covered_frames,
        regions,
    }
}

/// Track entry for a single-image CUE sheet (file-relative INDEX 01 + optional measured INDEX 00 + metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleImageCueTrack {
    pub number: TrackNumber,
    pub index01_sectors: u32,
    pub index00_sectors: Option<u32>,
    pub title: Option<String>,
    pub performer: Option<String>,
}

/// Generate a single-image UTF-8 CUE sheet with file-relative `INDEX 01 MM:SS:FF` positions (ADR-02, PRD §8 #1).
/// Never adds 150 to file positions and never invents `INDEX 00` from silence.
pub fn generate_single_image_cue(
    image_filename: &str,
    album_title: &str,
    album_artist: &str,
    disc_id: &str,
    tracks: &[(TrackNumber, u32, Option<u32>)], // (track_num, index01_file_sectors, optional_measured_index00_file_sectors)
) -> String {
    let entries: Vec<SingleImageCueTrack> = tracks
        .iter()
        .map(
            |&(number, index01_sectors, index00_sectors)| SingleImageCueTrack {
                number,
                index01_sectors,
                index00_sectors,
                title: None,
                performer: None,
            },
        )
        .collect();
    generate_single_image_cue_with_tracks(
        image_filename,
        album_title,
        album_artist,
        disc_id,
        &entries,
    )
}

/// Generate a single-image UTF-8 CUE sheet including per-track `TITLE` and `PERFORMER` metadata.
pub fn generate_single_image_cue_with_tracks(
    image_filename: &str,
    album_title: &str,
    album_artist: &str,
    disc_id: &str,
    tracks: &[SingleImageCueTrack],
) -> String {
    let mut out = String::new();
    out.push_str(&format!("REM DISCID {disc_id}\n"));
    out.push_str(&format!(
        "REM COMMENT \"Rusty CD Ripper {} single-image CUE\"\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str(&format!("PERFORMER \"{}\"\n", escape_cue(album_artist)));
    out.push_str(&format!("TITLE \"{}\"\n", escape_cue(album_title)));
    out.push_str(&format!("FILE \"{}\" WAVE\n", escape_cue(image_filename)));

    for t in tracks {
        out.push_str(&format!("  TRACK {:02} AUDIO\n", t.number.get()));
        if let Some(ref title) = t.title
            && !title.trim().is_empty()
        {
            out.push_str(&format!("    TITLE \"{}\"\n", escape_cue(title)));
        }
        if let Some(ref perf) = t.performer
            && !perf.trim().is_empty()
        {
            out.push_str(&format!("    PERFORMER \"{}\"\n", escape_cue(perf)));
        }
        if let Some(idx00) = t.index00_sectors {
            out.push_str(&format!("    INDEX 00 {}\n", format_cue_msf(idx00)));
        }
        out.push_str(&format!(
            "    INDEX 01 {}\n",
            format_cue_msf(t.index01_sectors)
        ));
    }
    out
}

fn escape_cue(s: &str) -> String {
    s.replace('"', "'")
}

/// Assemble a verified single-image `album.flac` + `album.image.cue` + `coverage.json` from an already-archived
/// complete lossless manifest with ZERO optical reads, independently re-decoding and verifying the combined PCM SHA-256!
pub fn build_single_image_from_manifest(
    manifest_path: &Path,
    output_dir: &Path,
) -> Result<SingleImageBuildResult, AudioError> {
    let raw = std::fs::read_to_string(manifest_path)?;
    let manifest: RipManifestV1 = serde_json::from_str(&raw)
        .map_err(|e| AudioError::FormatMismatch(format!("invalid manifest JSON: {e}")))?;
    manifest
        .validate()
        .map_err(|e| AudioError::FormatMismatch(format!("manifest validation failed: {e}")))?;
    if !manifest.complete || !manifest.complete_lossless_archive {
        return Err(AudioError::FormatMismatch(
            "single-image FLAC+CUE requires a complete, verified lossless archive".into(),
        ));
    }

    let source_dir = manifest_path
        .parent()
        .ok_or_else(|| AudioError::FormatMismatch("manifest has no parent directory".into()))?;
    std::fs::create_dir_all(output_dir)?;

    let image_filename = "album.flac";
    let image_flac_path = output_dir.join(image_filename);
    let image_cue_path = output_dir.join("album.image.cue");
    let coverage_path = output_dir.join("coverage.json");

    // Extract real album/artist/date/genre/cover tags from the verified lossless archive instead of dummy strings!
    let first_tags = manifest
        .tracks
        .first()
        .and_then(|t| t.artifacts.first())
        .map(|art| {
            crate::verify::read_tags_from_lossless(
                &source_dir.join(&art.relative_path),
                1,
                manifest.tracks.len() as u8,
            )
        })
        .unwrap_or_default();
    let album_name = if first_tags.album.trim().is_empty() {
        format!("Disc {}", manifest.disc.music_brainz_disc_id)
    } else {
        first_tags.album.clone()
    };
    let album_artist_name = if !first_tags.album_artist.trim().is_empty() {
        first_tags.album_artist.clone()
    } else if !first_tags.artist.trim().is_empty() {
        first_tags.artist.clone()
    } else {
        "Unknown Artist".into()
    };

    let tags = TrackTags {
        album: album_name,
        title: "Full Disc Image".into(),
        artist: album_artist_name.clone(),
        album_artist: album_artist_name,
        date: first_tags.date,
        original_date: first_tags.original_date,
        genre: first_tags.genre,
        musicbrainz_album_id: manifest.disc.release_mbid.clone(),
        cover_art: first_tags.cover_art,
        ..TrackTags::default()
    };

    let mut enc: Box<dyn Encoder> = Box::new(FlacEncoder::create(&image_flac_path, &tags)?);
    let mut combined_sha = StreamingSha256::new();
    let mut total_frames = 0u64;
    let mut cue_tracks: Vec<SingleImageCueTrack> = Vec::new();

    for t in &manifest.tracks {
        let art = t.artifacts.first().ok_or_else(|| {
            AudioError::FormatMismatch(format!("track {:02} has no artifact", t.number.get()))
        })?;
        let track_path = source_dir.join(&art.relative_path);
        let t_tags = crate::verify::read_tags_from_lossless(
            &track_path,
            t.number.get(),
            manifest.tracks.len() as u8,
        );
        let file_sectors = u32::try_from(total_frames / (FRAMES_PER_SECTOR as u64))
            .map_err(|_| AudioError::FormatMismatch("image sector count exceeds u32".into()))?;
        cue_tracks.push(SingleImageCueTrack {
            number: t.number,
            index01_sectors: file_sectors,
            index00_sectors: None,
            title: Some(t_tags.title),
            performer: if t_tags.artist.trim().is_empty() {
                None
            } else {
                Some(t_tags.artist)
            },
        });

        stream_decode_lossless_frames(&track_path, |chunk| {
            combined_sha.update(&frames_to_le_bytes(chunk));
            total_frames += chunk.len() as u64;
            enc.write_frames(chunk)
        })?;
    }

    let staged = enc.finish()?;
    let expected_combined_pcm_sha = combined_sha.finalize_hex();

    // Independently reopen & decode the full single-image FLAC and verify exact concatenated PCM SHA-256!
    let verified =
        verify_lossless_against_source(&staged.path, &expected_combined_pcm_sha, total_frames)?;

    let coverage = build_disc_coverage_map(&manifest);
    let cue_text = generate_single_image_cue_with_tracks(
        image_filename,
        &tags.album,
        &tags.album_artist,
        &manifest.disc.music_brainz_disc_id,
        &cue_tracks,
    );
    std::fs::write(&image_cue_path, cue_text)?;
    let cov_bytes = serde_json::to_vec_pretty(&coverage)
        .map_err(|e| AudioError::FormatMismatch(e.to_string()))?;
    std::fs::write(&coverage_path, cov_bytes)?;

    Ok(SingleImageBuildResult {
        image_flac_path,
        image_cue_path,
        coverage_path,
        total_frames,
        combined_pcm_sha256: verified.decoded_pcm_sha256,
        file_sha256: verified.file_sha256,
        coverage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn build_single_image_rejects_path_traversal_manifest() {
        let dir = tempdir().unwrap();
        let manifest_path = dir.path().join("album.rip.json");
        let traversal_fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/schema/invalid-path-traversal.json");
        std::fs::copy(&traversal_fixture, &manifest_path).unwrap();
        let out_dir = dir.path().join("out");
        let err = build_single_image_from_manifest(&manifest_path, &out_dir).unwrap_err();
        assert!(
            err.to_string().contains("manifest validation failed"),
            "expected path traversal rejection, got: {err}"
        );
    }
}
