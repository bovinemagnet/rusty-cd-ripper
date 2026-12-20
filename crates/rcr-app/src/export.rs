//! Offline archive transfer with verification before an exclusive directory commit.
use chrono::{DateTime, Utc};
use rcr_audio::{
    AudioError, encoder::hash_file_sha256_cancellable, parse_and_validate_cue,
    verify::verify_lossless_against_source_cancellable,
};
use rcr_core::{
    FileValidationOutcome, RipManifestV1, StreamingSha256, sha256_hex, validate_safe_relative_path,
};
use rcr_drive::ExtractionControl;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("archive export cancelled")]
    Cancelled,
    #[error("invalid archive export: {0}")]
    Invalid(String),
    #[error("archive integrity check failed: {0}")]
    Integrity(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPhase {
    Copying,
    Validating,
    Committing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportFile {
    pub relative_path: String,
    pub byte_length: u64,
    pub sha256: String,
}

/// Copy verification is independent of the original optical extraction result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReceipt {
    pub schema_version: String,
    pub status: String,
    pub export_id: String,
    pub exported_utc: DateTime<Utc>,
    pub source_job_id: String,
    pub source_manifest_sha256: String,
    pub files: Vec<ExportFile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutcome {
    pub directory: PathBuf,
    pub manifest_path: PathBuf,
    pub receipt: ExportReceipt,
}

/// Export one archive manifest's FLAC/WAV artifacts and recognised sidecars.
/// The destination must be a new directory with an existing parent. All copies
/// and decode checks happen in a private sibling directory. No optical access,
/// journal writes, hard links, overwrites, or changes to extraction evidence.
pub fn export_archive(
    manifest_path: &Path,
    destination: &Path,
    control: &ExtractionControl,
    mut progress: impl FnMut(ExportPhase, &Path),
) -> Result<ExportOutcome, ExportError> {
    check_cancel(control)?;
    let source = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let name = manifest_path
        .file_name()
        .ok_or_else(|| invalid("missing manifest filename"))?;
    let manifest_path = regular_source(&source, Path::new(name))?;
    let raw = std::fs::read(&manifest_path)?;
    let manifest: RipManifestV1 =
        serde_json::from_slice(&raw).map_err(|e| invalid(&e.to_string()))?;
    manifest.validate().map_err(|e| invalid(&e.to_string()))?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let dest_name = destination
        .file_name()
        .ok_or_else(|| invalid("missing destination name"))?;
    validate_safe_relative_path(Path::new(dest_name)).map_err(|e| invalid(&e.to_string()))?;
    let destination = parent.join(dest_name);
    if destination.starts_with(&source) {
        return Err(invalid(
            "destination must be outside the source archive directory",
        ));
    }
    if destination.try_exists()? || std::fs::symlink_metadata(&destination).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "export destination already exists; choose a new directory",
        )
        .into());
    }

    let mut artifacts = BTreeMap::new();
    for track in &manifest.tracks {
        for artifact in &track.artifacts {
            if !matches!(artifact.codec.as_str(), "flac" | "wav") {
                return Err(invalid("archive export supports FLAC/WAV manifests only"));
            }
            if artifact.validation_outcome != FileValidationOutcome::FileChecked
                || track.pcm_sha256.is_none()
                || artifact.decoded_pcm_sha256 != track.pcm_sha256
            {
                return Err(invalid("artifact has no consistent validated PCM anchor"));
            }
            let relative = artifact.relative_path.as_str();
            if matches!(
                relative,
                "album.rip.json"
                    | "export.json"
                    | "album.cue"
                    | "album.rip.txt"
                    | "cover.jpg"
                    | "cover.png"
                    | "cover.webp"
            ) || artifacts.insert(relative, (track, artifact)).is_some()
            {
                return Err(invalid("duplicate or reserved artifact path"));
            }
        }
    }
    if artifacts.is_empty() {
        return Err(invalid("manifest contains no lossless artifacts"));
    }

    let stage = tempfile::Builder::new()
        .prefix(".rcr-export-")
        .suffix(".partial")
        .tempdir_in(&parent)?;
    let mut files = Vec::new();
    for (relative, (track, artifact)) in &artifacts {
        let src = regular_source(&source, Path::new(relative))?;
        let dest = stage.path().join(relative);
        std::fs::create_dir_all(dest.parent().unwrap())?;
        let copied = copy_checked(&src, &dest, relative, control, &mut progress)?;
        if copied.sha256 != artifact.file_sha256 || copied.byte_length != artifact.byte_length {
            return Err(ExportError::Integrity(format!(
                "source bytes differ from manifest: {relative}"
            )));
        }
        progress(ExportPhase::Validating, &dest);
        let verified = verify_lossless_against_source_cancellable(
            &dest,
            track.pcm_sha256.as_deref().unwrap(),
            track.frames,
            &|| control.is_cancelled(),
        )
        .map_err(audio_error)?;
        if verified.file_sha256 != artifact.file_sha256
            || verified.byte_length != artifact.byte_length
        {
            return Err(ExportError::Integrity(format!(
                "copied file changed: {relative}"
            )));
        }
        files.push(copied);
    }
    for relative in [
        "album.cue",
        "album.rip.txt",
        "cover.jpg",
        "cover.png",
        "cover.webp",
    ] {
        match std::fs::symlink_metadata(source.join(relative)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let src = regular_source(&source, Path::new(relative))?;
        let dest = stage.path().join(relative);
        let copied = copy_checked(&src, &dest, relative, control, &mut progress)?;
        progress(ExportPhase::Validating, &dest);
        let (hash, bytes) =
            hash_file_sha256_cancellable(&dest, &|| control.is_cancelled()).map_err(audio_error)?;
        if hash != copied.sha256 || bytes != copied.byte_length {
            return Err(ExportError::Integrity(format!(
                "sidecar changed: {relative}"
            )));
        }
        if relative == "album.cue" {
            let cue = std::fs::read_to_string(&dest)?;
            let tracks = parse_and_validate_cue(&cue, Some(stage.path())).map_err(audio_error)?;
            let expected: BTreeSet<_> = artifacts.values().map(|(t, _)| t.number.get()).collect();
            let mut seen = BTreeSet::new();
            for track in tracks {
                let Some((original, _)) = artifacts.get(track.file.as_str()) else {
                    return Err(invalid("CUE references a file outside the manifest"));
                };
                if track.track_number != original.number.get()
                    || track.index01 != "00:00:00"
                    || !seen.insert(track.track_number)
                {
                    return Err(invalid("CUE does not describe the per-file archive tracks"));
                }
            }
            if seen != expected {
                return Err(invalid("CUE omits archived tracks"));
            }
        }
        files.push(copied);
    }
    // Preserve the source manifest byte-for-byte, including original results and
    // reverification history. The receipt makes no new secure-extraction claim.
    write_synced(&stage.path().join("album.rip.json"), &raw)?;
    let manifest_hash = sha256_hex(&raw);
    files.push(ExportFile {
        relative_path: "album.rip.json".into(),
        byte_length: raw.len() as u64,
        sha256: manifest_hash.clone(),
    });
    let receipt = ExportReceipt {
        schema_version: "1.0".into(),
        status: "verified_export".into(),
        export_id: uuid::Uuid::new_v4().to_string(),
        exported_utc: Utc::now(),
        source_job_id: manifest.job_id,
        source_manifest_sha256: manifest_hash,
        files,
    };
    write_synced(
        &stage.path().join("export.json"),
        &serde_json::to_vec_pretty(&receipt).map_err(|e| invalid(&e.to_string()))?,
    )?;
    sync_directories(stage.path())?;
    progress(ExportPhase::Committing, &destination);
    check_cancel(control)?;
    rcr_audio::publication::rename_directory_exclusive(stage.path(), &destination)?;
    #[cfg(unix)]
    File::open(&parent)?.sync_all()?;
    Ok(ExportOutcome {
        manifest_path: destination.join("album.rip.json"),
        directory: destination,
        receipt,
    })
}

fn invalid(s: &str) -> ExportError {
    ExportError::Invalid(s.into())
}

fn audio_error(e: AudioError) -> ExportError {
    match e {
        AudioError::Cancelled => ExportError::Cancelled,
        AudioError::Io(e) => ExportError::Io(e),
        _ => ExportError::Integrity(e.to_string()),
    }
}

fn check_cancel(control: &ExtractionControl) -> Result<(), ExportError> {
    if control.is_cancelled() {
        Err(ExportError::Cancelled)
    } else {
        Ok(())
    }
}

fn regular_source(root: &Path, relative: &Path) -> Result<PathBuf, ExportError> {
    validate_safe_relative_path(relative).map_err(|e| invalid(&e.to_string()))?;
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component);
        if std::fs::symlink_metadata(&path)?.file_type().is_symlink() {
            return Err(invalid("source symlinks are not supported"));
        }
    }
    if !std::fs::metadata(&path)?.is_file() {
        return Err(invalid("source must be a regular file"));
    }
    Ok(path)
}

fn copy_checked(
    src: &Path,
    dest: &Path,
    relative: &str,
    control: &ExtractionControl,
    progress: &mut impl FnMut(ExportPhase, &Path),
) -> Result<ExportFile, ExportError> {
    let mut input = File::open(src)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(dest)?;
    let mut hash = StreamingSha256::default();
    let mut byte_length = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        progress(ExportPhase::Copying, src);
        check_cancel(control)?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
        byte_length += n as u64;
    }
    output.sync_all()?;
    Ok(ExportFile {
        relative_path: relative.into(),
        byte_length,
        sha256: hash.finalize_hex(),
    })
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), ExportError> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_directories(path: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_directories(&entry.path())?;
        }
    }
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}
