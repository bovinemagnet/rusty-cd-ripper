use crate::encoder::{TrackTags, hash_file_sha256, hash_file_sha256_cancellable};
use crate::spool::AudioError;
use rcr_core::{CHANNELS, FileRecheckStatus, SAMPLE_RATE_HZ, StreamingSha256};
use std::fs::File;
use std::path::Path;
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVerification {
    pub file_sha256: String,
    pub byte_length: u64,
    pub decoded_pcm_sha256: String,
    pub decoded_frames: u64,
    pub sample_rate: u32,
    pub channels: usize,
}

/// Independently reopen an encoded lossless file (FLAC or WAV) from disk, decode to exact
/// integer 16-bit stereo LE PCM via `symphonia`, and verify sample rate, channels, frame count,
/// and complete PCM SHA-256 against the accepted source (FR-08, ADR-07).
pub fn decode_and_hash_lossless(path: &Path) -> Result<DecodedVerification, AudioError> {
    decode_and_hash_lossless_cancellable(path, &|| false)
}

fn decode_and_hash_lossless_cancellable(
    path: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<DecodedVerification, AudioError> {
    let (file_sha256, byte_length) = hash_file_sha256_cancellable(path, cancelled)?;
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AudioError::DecodeFailed(format!("probe failed: {e}")))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| AudioError::DecodeFailed("no default audio track".into()))?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();

    let sample_rate = codec_params
        .sample_rate
        .ok_or_else(|| AudioError::DecodeFailed("missing sample rate".into()))?;
    let channels = codec_params
        .channels
        .map(|c| c.count())
        .ok_or_else(|| AudioError::DecodeFailed("missing channel count".into()))?;

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions { verify: true })
        .map_err(|e| AudioError::DecodeFailed(format!("decoder init failed: {e}")))?;

    let mut pcm_hasher = StreamingSha256::new();
    let mut decoded_frames: u64 = 0;

    loop {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                return Err(AudioError::DecodeFailed("unexpected stream reset".into()));
            }
            Err(e) => {
                return Err(AudioError::DecodeFailed(format!("packet read failed: {e}")));
            }
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = decoder
            .decode(&packet)
            .map_err(|e| AudioError::DecodeFailed(format!("frame decode failed: {e}")))?;

        let frame_count = decoded.frames();
        if decoded.spec().channels.count() != channels {
            return Err(AudioError::FormatMismatch(
                "mid-stream channel count change".into(),
            ));
        }

        let mut chunk_bytes = Vec::with_capacity(frame_count * channels * 2);
        match decoded {
            AudioBufferRef::S16(buf) => {
                let l = buf.chan(0);
                let r = buf.chan(1);
                for i in 0..frame_count {
                    chunk_bytes.extend_from_slice(&l[i].to_le_bytes());
                    chunk_bytes.extend_from_slice(&r[i].to_le_bytes());
                }
            }
            AudioBufferRef::S32(buf) => {
                // Symphonia's FLAC decoder returns 16-bit samples in S32 (sign-extended in low 16 bits or shifted depending on codec).
                // For FLAC, symphonia shifts samples to the top of S32 (left-shifted by 16 for 16-bit)!
                let shift = if codec_params.bits_per_sample == Some(16) {
                    16
                } else {
                    0
                };
                let l = buf.chan(0);
                let r = buf.chan(1);
                for i in 0..frame_count {
                    let ls = (l[i] >> shift) as i16;
                    let rs = (r[i] >> shift) as i16;
                    chunk_bytes.extend_from_slice(&ls.to_le_bytes());
                    chunk_bytes.extend_from_slice(&rs.to_le_bytes());
                }
            }
            other => {
                return Err(AudioError::FormatMismatch(format!(
                    "unexpected non-integer sample buffer format: {:?}",
                    other.spec()
                )));
            }
        }

        pcm_hasher.update(&chunk_bytes);
        decoded_frames += frame_count as u64;
    }

    Ok(DecodedVerification {
        file_sha256,
        byte_length,
        decoded_pcm_sha256: pcm_hasher.finalize_hex(),
        decoded_frames,
        sample_rate,
        channels,
    })
}

/// Strictly validate a lossless file against expected PCM SHA-256 and exact frame count (FR-08).
pub fn verify_lossless_against_source(
    path: &Path,
    expected_pcm_sha256: &str,
    expected_frames: u64,
) -> Result<DecodedVerification, AudioError> {
    verify_lossless_against_source_cancellable(path, expected_pcm_sha256, expected_frames, &|| {
        false
    })
}

pub fn verify_lossless_against_source_cancellable(
    path: &Path,
    expected_pcm_sha256: &str,
    expected_frames: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<DecodedVerification, AudioError> {
    let dec = decode_and_hash_lossless_cancellable(path, cancelled)?;
    if dec.sample_rate != SAMPLE_RATE_HZ {
        return Err(AudioError::FormatMismatch(format!(
            "expected sample rate {SAMPLE_RATE_HZ} Hz, got {} Hz",
            dec.sample_rate
        )));
    }
    if dec.channels != CHANNELS as usize {
        return Err(AudioError::FormatMismatch(format!(
            "expected {CHANNELS} channels, got {}",
            dec.channels
        )));
    }
    if dec.decoded_frames != expected_frames {
        return Err(AudioError::FormatMismatch(format!(
            "expected {expected_frames} frames, decoded {}",
            dec.decoded_frames
        )));
    }
    if dec.decoded_pcm_sha256 != expected_pcm_sha256 {
        return Err(AudioError::PcmMismatch {
            expected: expected_pcm_sha256.to_string(),
            actual: dec.decoded_pcm_sha256,
        });
    }
    Ok(dec)
}

/// Validate a lossy MP3 derivative: decodable, 44.1 kHz, 2 channels, duration within LAME encoder delay/padding (FR-09).
/// Never claims bit-exact PCM!
pub fn verify_mp3_derivative(
    path: &Path,
    expected_source_frames: u64,
) -> Result<(String, u64, u64), AudioError> {
    verify_mp3_derivative_cancellable(path, expected_source_frames, &|| false)
}

pub fn verify_mp3_derivative_cancellable(
    path: &Path,
    expected_source_frames: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<(String, u64, u64), AudioError> {
    let (file_sha256, byte_length) = hash_file_sha256_cancellable(path, cancelled)?;
    // Verify ID3v2.4 tag block header + frame structure (ADR-07 / FR-09)
    {
        use std::io::Read;
        let mut hdr = [0u8; 10];
        let mut f = File::open(path)?;
        f.read_exact(&mut hdr).map_err(|e| {
            AudioError::FormatMismatch(format!("MP3 too short for ID3 header: {e}"))
        })?;
        if &hdr[0..3] != b"ID3" || hdr[3] != 4 {
            return Err(AudioError::FormatMismatch(
                "MP3 missing required ID3v2.4 tag block".into(),
            ));
        }
        let tag_size = (((hdr[6] & 0x7F) as usize) << 21)
            | (((hdr[7] & 0x7F) as usize) << 14)
            | (((hdr[8] & 0x7F) as usize) << 7)
            | ((hdr[9] & 0x7F) as usize);
        if tag_size < 10 {
            return Err(AudioError::FormatMismatch(
                "ID3v2.4 tag block contains no metadata frames".into(),
            ));
        }
        let inspect_len = tag_size.min(256 * 1024);
        let mut tag_buf = vec![0u8; inspect_len];
        f.read_exact(&mut tag_buf)
            .map_err(|e| AudioError::FormatMismatch(format!("truncated ID3v2.4 tag block: {e}")))?;
        // Walk ID3v2.4 frames to ensure at least one valid metadata frame (TIT2/TRCK/TALB/TPE1/APIC/TXXX) exists.
        let mut off = 0usize;
        let mut valid_frames = 0usize;
        while off + 10 <= tag_buf.len() {
            let id = &tag_buf[off..off + 4];
            if id == [0, 0, 0, 0] {
                break;
            }
            if !id
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(AudioError::FormatMismatch(
                    "malformed ID3v2.4 frame identifier".into(),
                ));
            }
            let fsize = (((tag_buf[off + 4] & 0x7F) as usize) << 21)
                | (((tag_buf[off + 5] & 0x7F) as usize) << 14)
                | (((tag_buf[off + 6] & 0x7F) as usize) << 7)
                | ((tag_buf[off + 7] & 0x7F) as usize);
            if fsize == 0 || off + 10 + fsize > tag_size {
                return Err(AudioError::FormatMismatch(
                    "malformed ID3v2.4 frame length".into(),
                ));
            }
            valid_frames += 1;
            off += 10 + fsize;
        }
        if valid_frames == 0 {
            return Err(AudioError::FormatMismatch(
                "ID3v2.4 tag block contains zero valid metadata frames".into(),
            ));
        }
    }
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mp3");

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AudioError::DecodeFailed(format!("MP3 probe failed: {e}")))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| AudioError::DecodeFailed("no MP3 track found".into()))?;
    let track_id = track.id;
    let params = track.codec_params.clone();

    if params.sample_rate != Some(SAMPLE_RATE_HZ) {
        return Err(AudioError::FormatMismatch(format!(
            "MP3 sample rate {:?} != {SAMPLE_RATE_HZ}",
            params.sample_rate
        )));
    }
    if params.channels.map(|c| c.count()) != Some(CHANNELS as usize) {
        return Err(AudioError::FormatMismatch("MP3 is not stereo".into()));
    }

    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|e| AudioError::DecodeFailed(format!("MP3 decoder init failed: {e}")))?;

    let mut decoded_frames: u64 = 0;
    loop {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(e) => {
                return Err(AudioError::DecodeFailed(format!("MP3 packet error: {e}")));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = decoder
            .decode(&packet)
            .map_err(|e| AudioError::DecodeFailed(format!("MP3 decode error: {e}")))?;
        decoded_frames += decoded.frames() as u64;
    }

    // Account for LAME Xing/Info encoder delay + trailing padding when reported by Symphonia,
    // falling back to the bounded 4096-frame window when delay/padding metadata is absent (FR-09, ADR-07).
    let delay_padding = params.delay.unwrap_or(0) as u64 + params.padding.unwrap_or(0) as u64;
    let effective_frames = if delay_padding > 0 && decoded_frames > delay_padding {
        decoded_frames - delay_padding
    } else {
        decoded_frames
    };
    let diff = effective_frames.abs_diff(expected_source_frames);
    let max_tolerance = if delay_padding > 0 { 2304 } else { 4096 };
    if diff > max_tolerance {
        return Err(AudioError::FormatMismatch(format!(
            "MP3 playback length {effective_frames} frames (raw {decoded_frames}, delay+pad {delay_padding}) deviates from source {expected_source_frames} by {diff} frames"
        )));
    }

    Ok((file_sha256, byte_length, decoded_frames))
}

/// Extract existing VorbisComment / container tags and embedded cover art from a verified lossless file
/// so offline portable re-encoding preserves metadata without optical reads (FR-09).
pub fn read_tags_from_lossless(path: &Path, fallback_track_num: u8, track_total: u8) -> TrackTags {
    use symphonia::core::meta::StandardTagKey;

    let mut tags = TrackTags {
        track_number: fallback_track_num,
        track_total,
        title: format!("Track {:02}", fallback_track_num),
        ..TrackTags::default()
    };

    let Ok(file) = File::open(path) else {
        return tags;
    };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let Ok(mut probed) = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        return tags;
    };

    let mut apply_rev = |rev: &symphonia::core::meta::MetadataRevision| {
        for tag in rev.tags() {
            let val = tag.value.to_string();
            let key_upper = tag.key.to_ascii_uppercase();
            match tag.std_key {
                Some(StandardTagKey::Album) => tags.album = val,
                Some(StandardTagKey::TrackTitle) => tags.title = val,
                Some(StandardTagKey::Artist) => tags.artist = val,
                Some(StandardTagKey::AlbumArtist) => tags.album_artist = val,
                Some(StandardTagKey::Date) => tags.date = val,
                Some(StandardTagKey::OriginalDate) => tags.original_date = val,
                Some(StandardTagKey::Genre) => tags.genre = val,
                Some(StandardTagKey::Composer) => tags.composer = val,
                Some(StandardTagKey::IdentIsrc) => tags.isrc = val,
                Some(StandardTagKey::DiscNumber) => {
                    if let Ok(n) = val.split('/').next().unwrap_or(&val).parse::<u16>() {
                        tags.disc_number = n.max(1);
                    }
                }
                Some(StandardTagKey::DiscTotal) => {
                    if let Ok(n) = val.parse::<u16>() {
                        tags.disc_total = n.max(1);
                    }
                }
                Some(StandardTagKey::TrackNumber) => {
                    if let Ok(n) = val.split('/').next().unwrap_or(&val).parse::<u8>() {
                        tags.track_number = n.max(1);
                    }
                }
                Some(StandardTagKey::TrackTotal) => {
                    if let Ok(n) = val.parse::<u8>() {
                        tags.track_total = n.max(1);
                    }
                }
                Some(StandardTagKey::MusicBrainzAlbumId) => tags.musicbrainz_album_id = Some(val),
                Some(StandardTagKey::MusicBrainzTrackId) => tags.musicbrainz_track_id = Some(val),
                Some(StandardTagKey::ReplayGainTrackGain) => tags.replaygain_track_gain = Some(val),
                Some(StandardTagKey::ReplayGainTrackPeak) => tags.replaygain_track_peak = Some(val),
                Some(StandardTagKey::ReplayGainAlbumGain) => tags.replaygain_album_gain = Some(val),
                Some(StandardTagKey::ReplayGainAlbumPeak) => tags.replaygain_album_peak = Some(val),
                _ => match key_upper.as_str() {
                    "ORIGINALDATE" => tags.original_date = val,
                    "ALBUMARTIST" => tags.album_artist = val,
                    "MUSICBRAINZ_ALBUMID" => tags.musicbrainz_album_id = Some(val),
                    "MUSICBRAINZ_TRACKID" => tags.musicbrainz_track_id = Some(val),
                    "REPLAYGAIN_TRACK_GAIN" => tags.replaygain_track_gain = Some(val),
                    "REPLAYGAIN_TRACK_PEAK" => tags.replaygain_track_peak = Some(val),
                    "REPLAYGAIN_ALBUM_GAIN" => tags.replaygain_album_gain = Some(val),
                    "REPLAYGAIN_ALBUM_PEAK" => tags.replaygain_album_peak = Some(val),
                    _ => {}
                },
            }
        }
        if tags.cover_art.is_none()
            && let Some(vis) = rev.visuals().first()
        {
            tags.cover_art = Some(rcr_core::CoverArt {
                mime_type: vis.media_type.clone(),
                width: vis.dimensions.map(|d| d.width).unwrap_or(0),
                height: vis.dimensions.map(|d| d.height).unwrap_or(0),
                data: vis.data.to_vec(),
                source: "embedded_lossless".into(),
            });
        }
    };

    if let Some(meta) = probed.metadata.get()
        && let Some(rev) = meta.current()
    {
        apply_rev(rev);
    }
    if let Some(rev) = probed.format.metadata().current() {
        apply_rev(rev);
    }

    tags
}

/// Offline recheck of an archived lossless file distinguishing Missing, Retagged, Corrupted, and Verified (FR-17).
pub fn recheck_lossless_artifact(
    path: &Path,
    expected_file_sha256: &str,
    expected_pcm_sha256: &str,
    expected_frames: u64,
) -> (FileRecheckStatus, Option<String>, Option<String>, String) {
    if !path.exists() {
        return (
            FileRecheckStatus::Missing,
            None,
            None,
            "archived file is missing from disk".into(),
        );
    }
    match decode_and_hash_lossless(path) {
        Ok(dec) => {
            if dec.sample_rate != SAMPLE_RATE_HZ
                || dec.channels != CHANNELS as usize
                || dec.decoded_frames != expected_frames
                || dec.decoded_pcm_sha256 != expected_pcm_sha256
            {
                (
                    FileRecheckStatus::Corrupted,
                    Some(dec.file_sha256),
                    Some(dec.decoded_pcm_sha256),
                    format!(
                        "decoded PCM mismatch or format error (frames={}, sr={}, ch={})",
                        dec.decoded_frames, dec.sample_rate, dec.channels
                    ),
                )
            } else if dec.file_sha256 != expected_file_sha256 {
                // FR-08 & FR-17: PCM intact, file bytes changed -> separately identifiable as Retagged!
                (
                    FileRecheckStatus::Retagged,
                    Some(dec.file_sha256),
                    Some(dec.decoded_pcm_sha256),
                    "decoded PCM matches original archive, but container/tags changed".into(),
                )
            } else {
                (
                    FileRecheckStatus::Verified,
                    Some(dec.file_sha256),
                    Some(dec.decoded_pcm_sha256),
                    "file SHA-256 and decoded PCM SHA-256 match manifest".into(),
                )
            }
        }
        Err(e) => {
            let file_sha = hash_file_sha256(path).ok().map(|(h, _)| h);
            (
                FileRecheckStatus::Corrupted,
                file_sha,
                None,
                format!("decode failed: {e}"),
            )
        }
    }
}

/// Decode a verified lossless file (FLAC or WAV) and stream its integer stereo frames to a callback
/// (used for generating portable MP3 copies without re-reading the optical disc, FR-09!).
pub fn stream_decode_lossless_frames<F>(path: &Path, cb: F) -> Result<u64, AudioError>
where
    F: FnMut(&[[i16; 2]]) -> Result<(), AudioError>,
{
    stream_decode_lossless_frames_cancellable(path, &|| false, cb)
}

pub fn stream_decode_lossless_frames_cancellable<F>(
    path: &Path,
    cancelled: &dyn Fn() -> bool,
    mut cb: F,
) -> Result<u64, AudioError>
where
    F: FnMut(&[[i16; 2]]) -> Result<(), AudioError>,
{
    if cancelled() {
        return Err(AudioError::Cancelled);
    }
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AudioError::DecodeFailed(format!("probe failed: {e}")))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| AudioError::DecodeFailed("no default audio track".into()))?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let shift = if params.bits_per_sample == Some(16) {
        16
    } else {
        0
    };

    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions { verify: true })
        .map_err(|e| AudioError::DecodeFailed(format!("decoder init failed: {e}")))?;

    let mut total_frames = 0u64;
    let mut frame_buf = Vec::new();

    loop {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(e) => return Err(AudioError::DecodeFailed(e.to_string())),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = decoder
            .decode(&packet)
            .map_err(|e| AudioError::DecodeFailed(e.to_string()))?;
        let n = decoded.frames();
        frame_buf.clear();
        frame_buf.reserve(n);
        match decoded {
            AudioBufferRef::S16(buf) => {
                let l = buf.chan(0);
                let r = buf.chan(1);
                for i in 0..n {
                    frame_buf.push([l[i], r[i]]);
                }
            }
            AudioBufferRef::S32(buf) => {
                let l = buf.chan(0);
                let r = buf.chan(1);
                for i in 0..n {
                    frame_buf.push([(l[i] >> shift) as i16, (r[i] >> shift) as i16]);
                }
            }
            _ => {
                return Err(AudioError::FormatMismatch(
                    "unsupported sample format".into(),
                ));
            }
        }
        cb(&frame_buf)?;
        total_frames += n as u64;
    }

    Ok(total_frames)
}
