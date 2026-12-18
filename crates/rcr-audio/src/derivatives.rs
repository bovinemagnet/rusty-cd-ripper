use crate::encoder::hash_file_sha256;
use crate::spool::AudioError;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivativeFormat {
    Alac,
    Opus { bitrate_kbps: u16 },
}

impl DerivativeFormat {
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Alac => "m4a",
            Self::Opus { .. } => "opus",
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Alac => "alac".into(),
            Self::Opus { bitrate_kbps } => format!("opus-{bitrate_kbps}k"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivativeOutput {
    pub path: PathBuf,
    pub format: DerivativeFormat,
    pub byte_length: u64,
    pub file_sha256: String,
}

pub fn is_ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Transcode a verified lossless archive file (FLAC or WAV) to ALAC (`.m4a`) or Opus (`.opus`)
/// with zero optical reads, then verify decodability via `ffmpeg -v error -i <dest> -f null -` (PRD §8 #4).
pub fn transcode_lossless_derivative(
    source_lossless: &Path,
    dest_path: &Path,
    format: DerivativeFormat,
) -> Result<DerivativeOutput, AudioError> {
    if !is_ffmpeg_available() {
        return Err(AudioError::Mp3(
            "ffmpeg binary not available on PATH for ALAC/Opus derivative encoding".into(),
        ));
    }
    if dest_path.exists() {
        return Err(AudioError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "refusing to overwrite existing derivative file: {}",
                dest_path.display()
            ),
        )));
    }
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_name = format!(
        ".rcr-tmp-{}-{}",
        std::process::id(),
        dest_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("derivative")
    );
    let tmp_path = dest_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name)
        .with_extension(format!("tmp.{}", format.extension()));
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-y", "-i"])
        .arg(source_lossless)
        .args(["-map_metadata", "0"]);

    match format {
        DerivativeFormat::Alac => {
            // Lossless Apple Lossless in M4A container (audio stream only; copy metadata)
            cmd.args(["-vn", "-c:a", "alac"]);
        }
        DerivativeFormat::Opus { bitrate_kbps } => {
            let br = format!("{}k", bitrate_kbps.clamp(64, 510));
            cmd.args(["-vn", "-c:a", "libopus", "-b:a", &br, "-vbr", "on"]);
        }
    }
    cmd.arg(&tmp_path);

    let status = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| AudioError::Mp3(format!("failed to invoke ffmpeg: {e}")))?;
    if !status.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AudioError::Mp3(format!(
            "ffmpeg {} encode failed: {}",
            format.label(),
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }

    // Verify encoded derivative decodes cleanly without errors!
    let verify_out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&tmp_path)
        .args(["-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| AudioError::DecodeFailed(format!("ffmpeg verify failed: {e}")))?;
    if !verify_out.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AudioError::DecodeFailed(format!(
            "derivative decode validation failed: {}",
            String::from_utf8_lossy(&verify_out.stderr).trim()
        )));
    }

    // Strict no-clobber commit via hard_link (never silently overwrite an existing derivative!)
    match std::fs::hard_link(&tmp_path, dest_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp_path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AudioError::Io(e));
        }
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            let mut src = std::fs::File::open(&tmp_path)?;
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest_path)?;
            std::io::copy(&mut src, &mut out)?;
            out.flush()?;
            out.sync_all()?;
            let _ = std::fs::remove_file(&tmp_path);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AudioError::Io(e));
        }
    }
    let (file_sha256, byte_length) = hash_file_sha256(dest_path)?;
    Ok(DerivativeOutput {
        path: dest_path.to_path_buf(),
        format,
        byte_length,
        file_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{Encoder, TrackTags};
    use crate::flac::FlacEncoder;
    use tempfile::tempdir;

    #[test]
    fn alac_and_opus_adapters_transcode_and_verify_from_lossless_flac_when_ffmpeg_present() {
        if !is_ffmpeg_available() {
            return;
        }
        let dir = tempdir().unwrap();
        let src = dir.path().join("track01.flac");
        let tags = TrackTags {
            album: "Test Album".into(),
            title: "Test Track".into(),
            artist: "Test Artist".into(),
            album_artist: "Test Artist".into(),
            track_number: 1,
            track_total: 1,
            replaygain_track_gain: Some("-6.50 dB".into()),
            replaygain_track_peak: Some("0.500000".into()),
            ..TrackTags::default()
        };
        let mut enc: Box<dyn Encoder> = Box::new(FlacEncoder::create(&src, &tags).unwrap());
        let frames: Vec<[i16; 2]> = (0..44_100)
            .map(|i| {
                let s = (((i as f64) * 0.05).sin() * 12_000.0) as i16;
                [s, -s]
            })
            .collect();
        enc.write_frames(&frames).unwrap();
        enc.finish().unwrap();

        let alac_dest = dir.path().join("track01.m4a");
        let alac = transcode_lossless_derivative(&src, &alac_dest, DerivativeFormat::Alac).unwrap();
        assert!(alac.path.exists());
        assert!(alac.byte_length > 1000);

        let opus_dest = dir.path().join("track01.opus");
        let opus = transcode_lossless_derivative(
            &src,
            &opus_dest,
            DerivativeFormat::Opus { bitrate_kbps: 160 },
        )
        .unwrap();
        assert!(opus.path.exists());
        assert!(opus.byte_length > 500);
    }
}
