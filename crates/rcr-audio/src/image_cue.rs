use crate::encoder::{Encoder, TrackTags, hash_file_sha256_cancellable};
use crate::flac::FlacEncoder;
use crate::spool::AudioError;
use crate::verify::{
    stream_decode_lossless_frames_cancellable, verify_lossless_against_source_cancellable,
};
use rcr_core::{
    DiscLayout, FRAMES_PER_SECTOR, FileValidationOutcome, Lba, RipManifestV1, StreamingSha256,
    TrackKind, TrackNumber, format_cue_msf, frames_to_le_bytes,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleImagePhase {
    CheckingSources,
    Encoding,
    Finalizing,
    Validating,
    Committing,
}

impl SingleImagePhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::CheckingSources => "Checking image sources",
            Self::Encoding => "Encoding image",
            Self::Finalizing => "Finalizing image",
            Self::Validating => "Validating image",
            Self::Committing => "Finishing image export",
        }
    }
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
    out.push_str(&format!("REM DISCID {}\n", escape_cue(disc_id)));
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
    s.replace('"', "'").replace(['\r', '\n'], " ")
}

/// Assemble a verified single-image `album.flac` + `album.image.cue` + `coverage.json` from an already-archived
/// complete lossless manifest with ZERO optical reads, independently re-decoding and verifying the combined PCM SHA-256!
pub fn build_single_image_from_manifest(
    manifest_path: &Path,
    output_dir: &Path,
) -> Result<SingleImageBuildResult, AudioError> {
    build_single_image_from_manifest_cancellable(manifest_path, output_dir, &|| false, |_, _| {})
}

/// Cancellation is cooperative between hash/decode/encode chunks. Once the
/// exclusive directory commit succeeds, return success even if cancellation
/// arrives during the final parent-directory sync; the published copy is valid.
pub fn build_single_image_from_manifest_cancellable(
    manifest_path: &Path,
    output_dir: &Path,
    cancelled: &dyn Fn() -> bool,
    mut progress: impl FnMut(SingleImagePhase, &Path),
) -> Result<SingleImageBuildResult, AudioError> {
    let check_cancel = || {
        if cancelled() {
            Err(AudioError::Cancelled)
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let raw = std::fs::read_to_string(manifest_path)?;
    let manifest: RipManifestV1 = serde_json::from_str(&raw)
        .map_err(|e| AudioError::FormatMismatch(format!("invalid manifest JSON: {e}")))?;
    manifest
        .validate()
        .map_err(|e| AudioError::FormatMismatch(format!("manifest validation failed: {e}")))?;
    if !manifest.complete
        || !manifest.complete_lossless_archive
        || !manifest.compute_complete_lossless_archive()
    {
        return Err(AudioError::FormatMismatch(
            "single-image FLAC+CUE requires a complete, verified lossless archive".into(),
        ));
    }

    // Completeness flags alone cannot establish physical ordering or coverage.
    let layout = DiscLayout::from_raw_toc(manifest.disc.raw_toc.clone())
        .map_err(|e| AudioError::FormatMismatch(format!("invalid disc layout: {e}")))?;
    let selected: std::collections::BTreeSet<_> =
        manifest.selection.selected_tracks.iter().copied().collect();
    let expected: std::collections::BTreeSet<_> =
        layout.audio_tracks.iter().map(|t| t.number).collect();
    if manifest.tracks.len() != layout.audio_tracks.len()
        || selected != expected
        || selected.len() != manifest.selection.selected_tracks.len()
        || manifest.disc.audio_lead_out_lba != layout.audio_lead_out_lba
        || manifest
            .tracks
            .iter()
            .zip(&layout.audio_tracks)
            .any(|(t, original)| {
                t.number != original.number
                    || t.start_lba != original.start_lba
                    || t.end_lba_exclusive != original.end_lba_exclusive
                    || t.frames != original.frames
            })
    {
        return Err(AudioError::FormatMismatch(
            "manifest tracks do not match complete ordered TOC coverage".into(),
        ));
    }

    let source_dir = manifest_path
        .parent()
        .ok_or_else(|| AudioError::FormatMismatch("manifest has no parent directory".into()))?;
    let parent = output_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    let name = output_dir.file_name().ok_or_else(|| {
        AudioError::FormatMismatch("image output needs a new directory name".into())
    })?;
    let output_dir = parent.join(name);
    if std::fs::symlink_metadata(&output_dir).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "image destination already exists; choose a new directory",
        )
        .into());
    }
    let mut sources = Vec::new();
    for t in &manifest.tracks {
        check_cancel()?;
        let art = t
            .artifacts
            .iter()
            .find(|a| {
                matches!(a.codec.as_str(), "flac" | "wav")
                    && a.validation_outcome == FileValidationOutcome::FileChecked
                    && a.decoded_pcm_sha256 == t.pcm_sha256
                    && t.pcm_sha256.is_some()
            })
            .ok_or_else(|| {
                AudioError::FormatMismatch("track has no validated lossless PCM anchor".into())
            })?;
        let mut path = source_dir.to_path_buf();
        for component in Path::new(&art.relative_path).components() {
            path.push(component);
            if std::fs::symlink_metadata(&path)?.file_type().is_symlink() {
                return Err(AudioError::FormatMismatch(
                    "image source symlinks are not supported".into(),
                ));
            }
        }
        if !std::fs::metadata(&path)?.is_file() {
            return Err(AudioError::FormatMismatch(
                "image source is not a regular file".into(),
            ));
        }
        progress(SingleImagePhase::CheckingSources, &path);
        check_cancel()?;
        let verified = verify_lossless_against_source_cancellable(
            &path,
            t.pcm_sha256.as_deref().unwrap(),
            t.frames,
            cancelled,
        )?;
        if verified.file_sha256 != art.file_sha256 || verified.byte_length != art.byte_length {
            return Err(AudioError::FormatMismatch(format!(
                "source bytes differ from manifest: {}",
                art.relative_path
            )));
        }
        sources.push((t, art, path));
    }
    let stage = tempfile::Builder::new()
        .prefix(".rcr-image-")
        .suffix(".partial")
        .tempdir_in(&parent)?;

    let image_filename = "album.flac";
    let image_flac_path = output_dir.join(image_filename);
    let image_cue_path = output_dir.join("album.image.cue");
    let coverage_path = output_dir.join("coverage.json");

    // Extract real album/artist/date/genre/cover tags from the verified lossless archive instead of dummy strings!
    let first_tags = crate::verify::read_tags_from_lossless(
        &sources[0].2,
        sources[0].0.number.get(),
        manifest.tracks.len() as u8,
    );
    check_cancel()?;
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
        disc_number: first_tags.disc_number,
        disc_total: first_tags.disc_total,
        track_total: manifest.tracks.len() as u8,
        musicbrainz_album_id: manifest.disc.release_mbid.clone(),
        cover_art: first_tags.cover_art,
        ..TrackTags::default()
    };

    let mut enc: Box<dyn Encoder> = Box::new(FlacEncoder::create(
        stage.path().join(image_filename),
        &tags,
    )?);
    let mut combined_sha = StreamingSha256::new();
    let mut total_frames = 0u64;
    let mut cue_tracks: Vec<SingleImageCueTrack> = Vec::new();

    for (t, art, track_path) in sources {
        check_cancel()?;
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

        let mut track_sha = StreamingSha256::new();
        let decoded_frames =
            stream_decode_lossless_frames_cancellable(&track_path, cancelled, |chunk| {
                progress(SingleImagePhase::Encoding, &track_path);
                check_cancel()?;
                let bytes = frames_to_le_bytes(chunk);
                track_sha.update(&bytes);
                combined_sha.update(&bytes);
                total_frames += chunk.len() as u64;
                enc.write_frames(chunk)
            })?;
        let actual = track_sha.finalize_hex();
        if Some(actual.as_str()) != t.pcm_sha256.as_deref() {
            return Err(AudioError::PcmMismatch {
                expected: t.pcm_sha256.clone().unwrap(),
                actual,
            });
        }
        if decoded_frames != t.frames
            || hash_file_sha256_cancellable(&track_path, cancelled)?
                != (art.file_sha256.clone(), art.byte_length)
        {
            return Err(AudioError::FormatMismatch(
                "source changed while assembling image".into(),
            ));
        }
    }

    progress(
        SingleImagePhase::Finalizing,
        &stage.path().join(image_filename),
    );
    let staged = enc.finish_cancellable(cancelled)?;
    let expected_combined_pcm_sha = combined_sha.finalize_hex();

    // Independently reopen & decode the full single-image FLAC and verify exact concatenated PCM SHA-256!
    progress(SingleImagePhase::Validating, &staged.path);
    check_cancel()?;
    let verified = verify_lossless_against_source_cancellable(
        &staged.path,
        &expected_combined_pcm_sha,
        total_frames,
        cancelled,
    )?;

    let coverage = build_disc_coverage_map(&manifest);
    let cue_text = format!(
        "REM DISCNUMBER {}\nREM TOTALDISCS {}\n{}",
        tags.disc_number,
        tags.disc_total,
        generate_single_image_cue_with_tracks(
            image_filename,
            &tags.album,
            &tags.album_artist,
            &manifest.disc.music_brainz_disc_id,
            &cue_tracks,
        )
    );
    std::fs::write(stage.path().join("album.image.cue"), cue_text)?;
    let cov_bytes = serde_json::to_vec_pretty(&coverage)
        .map_err(|e| AudioError::FormatMismatch(e.to_string()))?;
    std::fs::write(stage.path().join("coverage.json"), cov_bytes)?;
    for filename in [image_filename, "album.image.cue", "coverage.json"] {
        check_cancel()?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(stage.path().join(filename))?
            .sync_all()?;
    }
    #[cfg(unix)]
    std::fs::File::open(stage.path())?.sync_all()?;
    progress(SingleImagePhase::Committing, &output_dir);
    check_cancel()?;
    crate::publication::rename_directory_exclusive(stage.path(), &output_dir)?;
    #[cfg(unix)]
    std::fs::File::open(&parent)?.sync_all()?;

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
