use crate::spool::AudioError;
use rcr_core::{AlbumMetadata, CoverArt, TrackNumber};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mp3Preset {
    V0,
    V2,
    Cbr320,
}

impl Mp3Preset {
    pub fn label(&self) -> &'static str {
        match self {
            Self::V0 => "v0",
            Self::V2 => "v2",
            Self::Cbr320 => "320",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Flac,
    Wav,
    Mp3(Mp3Preset),
}

impl AudioCodec {
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Mp3(_) => "mp3",
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Mp3(_) => "mp3",
        }
    }

    pub fn is_lossless(&self) -> bool {
        matches!(self, Self::Flac | Self::Wav)
    }
}

/// Complete ADR-07 tag bundle frozen before encoding.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackTags {
    pub album: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub track_number: u8,
    pub track_total: u8,
    pub disc_number: u16,
    pub disc_total: u16,
    pub date: String,
    pub original_date: String,
    pub genre: String,
    pub composer: String,
    pub isrc: String,
    pub musicbrainz_album_id: Option<String>,
    pub musicbrainz_track_id: Option<String>,
    pub replaygain_track_gain: Option<String>,
    pub replaygain_track_peak: Option<String>,
    pub replaygain_album_gain: Option<String>,
    pub replaygain_album_peak: Option<String>,
    pub cover_art: Option<CoverArt>,
}

impl TrackTags {
    pub fn from_metadata(meta: &AlbumMetadata, track_num: TrackNumber, track_total: u8) -> Self {
        let track = meta.tracks.iter().find(|t| t.number == track_num);
        Self {
            album: meta.album.value.clone(),
            title: track
                .map(|t| t.title.value.clone())
                .unwrap_or_else(|| format!("Track {:02}", track_num.get())),
            artist: track
                .map(|t| t.artist.value.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| meta.album_artist.value.clone()),
            album_artist: meta.album_artist.value.clone(),
            track_number: track_num.get(),
            track_total,
            disc_number: meta.disc_number.max(1),
            disc_total: meta.disc_total.max(1),
            date: meta.release_date.value.clone(),
            original_date: meta.original_date.value.clone(),
            genre: meta.genre.value.clone(),
            composer: track.map(|t| t.composer.value.clone()).unwrap_or_default(),
            isrc: track.map(|t| t.isrc.value.clone()).unwrap_or_default(),
            musicbrainz_album_id: meta.release_mbid.clone(),
            musicbrainz_track_id: track.and_then(|t| t.recording_mbid.clone()),
            replaygain_track_gain: None,
            replaygain_track_peak: None,
            replaygain_album_gain: None,
            replaygain_album_peak: None,
            cover_art: meta.cover_art.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    pub path: PathBuf,
    pub codec: AudioCodec,
    pub byte_length: u64,
    pub file_sha256: String,
    pub total_frames: u64,
}

/// Core streaming encoder port (ADR-01).
pub trait Encoder {
    fn write_frames(&mut self, frames: &[[i16; 2]]) -> Result<(), AudioError>;
    fn finish(self: Box<Self>) -> Result<StagedFile, AudioError> {
        self.finish_cancellable(&|| false)
    }
    fn finish_cancellable(
        self: Box<Self>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedFile, AudioError>;
}

/// Compute lowercase hex SHA-256 and byte length of a file on disk via streaming read.
pub fn hash_file_sha256(path: &std::path::Path) -> Result<(String, u64), AudioError> {
    hash_file_sha256_cancellable(path, &|| false)
}

pub fn hash_file_sha256_cancellable(
    path: &std::path::Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(String, u64), AudioError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = rcr_core::StreamingSha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let len = hasher.bytes_written();
    Ok((hasher.finalize_hex(), len))
}
