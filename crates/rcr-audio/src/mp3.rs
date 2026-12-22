use crate::encoder::{
    AudioCodec, Encoder, Mp3Preset, StagedFile, TrackTags, hash_file_sha256_cancellable,
};
use crate::spool::AudioError;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

/// Optional MP3 portable derivative encoder (FR-09, ADR-07, A11).
/// Streams PCM directly into external `lame` binary stdin (no extra uncompressed PCM temp file on disk)
/// with presets V0, V2, or 320 kbps CBR and prepends an ID3v2.4 tag block following ADR-07 Picard mapping.
pub struct Mp3Encoder {
    path: PathBuf,
    raw_mp3_path: PathBuf,
    preset: Mp3Preset,
    tags: TrackTags,
    child: Child,
    stdin: Option<ChildStdin>,
    total_frames: u64,
}

impl Drop for Mp3Encoder {
    fn drop(&mut self) {
        // Encoding errors and cancellation must not leave a LAME child running or unreaped.
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.raw_mp3_path);
    }
}

impl Mp3Encoder {
    pub fn is_lame_available() -> bool {
        Command::new("lame")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn create(
        path: impl AsRef<Path>,
        preset: Mp3Preset,
        tags: TrackTags,
    ) -> Result<Self, AudioError> {
        if !Self::is_lame_available() {
            return Err(AudioError::Mp3(
                "LAME encoder binary ('lame') not available on PATH".into(),
            ));
        }
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw_mp3_path = path.with_extension("mp3.raw.tmp");

        let mut cmd = Command::new("lame");
        cmd.args([
            "-r",
            "-s",
            "44.1",
            "--bitwidth",
            "16",
            "--signed",
            "--little-endian",
            "-m",
            "j",
            "--silent",
        ]);
        match preset {
            Mp3Preset::V0 => {
                cmd.args(["-V", "0"]);
            }
            Mp3Preset::V2 => {
                cmd.args(["-V", "2"]);
            }
            Mp3Preset::Cbr320 => {
                cmd.args(["-b", "320"]);
            }
        }
        cmd.arg("-")
            .arg(&raw_mp3_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|e| AudioError::Mp3(format!("failed to spawn lame: {e}")))?;
        let stdin = child.stdin.take();

        Ok(Self {
            path,
            raw_mp3_path,
            preset,
            tags,
            child,
            stdin,
            total_frames: 0,
        })
    }
}

impl Encoder for Mp3Encoder {
    fn write_frames(&mut self, frames: &[[i16; 2]]) -> Result<(), AudioError> {
        let mut buf = Vec::with_capacity(frames.len() * 4);
        for &[l, r] in frames {
            buf.extend_from_slice(&l.to_le_bytes());
            buf.extend_from_slice(&r.to_le_bytes());
        }
        if let Some(ref mut stdin) = self.stdin {
            stdin.write_all(&buf)?;
        }
        self.total_frames += frames.len() as u64;
        Ok(())
    }

    fn finish_cancellable(
        mut self: Box<Self>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedFile, AudioError> {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        // Close stdin so LAME flushes and terminates cleanly.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.flush();
        }
        let status = loop {
            if cancelled() {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err(AudioError::Cancelled);
            }
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        if !status.success() {
            let _ = std::fs::remove_file(&self.raw_mp3_path);
            return Err(AudioError::Mp3(format!(
                "lame exited with non-zero status {status}"
            )));
        }

        // Prepend ID3v2.4 tag block (ADR-07 Picard mapping) to the LAME MP3 stream
        let id3 = build_id3v24_tag(&self.tags);
        let mut final_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        final_file.write_all(&id3)?;
        let mut raw_mp3 = File::open(&self.raw_mp3_path)?;
        let mut copy_buf = [0u8; 64 * 1024];
        loop {
            if cancelled() {
                return Err(AudioError::Cancelled);
            }
            let n = raw_mp3.read(&mut copy_buf)?;
            if n == 0 {
                break;
            }
            final_file.write_all(&copy_buf[..n])?;
        }
        final_file.sync_all()?;
        drop(raw_mp3);
        let _ = std::fs::remove_file(&self.raw_mp3_path);

        let (file_sha256, byte_length) = hash_file_sha256_cancellable(&self.path, cancelled)?;
        Ok(StagedFile {
            path: self.path.clone(),
            codec: AudioCodec::Mp3(self.preset),
            byte_length,
            file_sha256,
            total_frames: self.total_frames,
        })
    }
}

/// Build an ID3v2.4 tag block matching ADR-07 (TALB, TIT2, TPE1, TPE2, TRCK, TPOS, TDRC, TCON, TCOM, TSRC, TXXX, UFID, APIC).
pub fn build_id3v24_tag(tags: &TrackTags) -> Vec<u8> {
    let mut frames = Vec::new();

    let push_text = |out: &mut Vec<u8>, id: &[u8; 4], val: &str| {
        if val.is_empty() {
            return;
        }
        let mut payload = Vec::with_capacity(1 + val.len());
        payload.push(3u8); // UTF-8 encoding in ID3v2.4
        payload.extend_from_slice(val.as_bytes());
        write_id3v24_frame(out, id, &payload);
    };

    push_text(&mut frames, b"TALB", &tags.album);
    push_text(&mut frames, b"TIT2", &tags.title);
    push_text(&mut frames, b"TPE1", &tags.artist);
    push_text(&mut frames, b"TPE2", &tags.album_artist);
    if tags.track_number > 0 {
        let trck = if tags.track_total > 0 {
            format!("{}/{}", tags.track_number, tags.track_total)
        } else {
            tags.track_number.to_string()
        };
        push_text(&mut frames, b"TRCK", &trck);
    }
    if tags.disc_number > 0 {
        let tpos = if tags.disc_total > 0 {
            format!("{}/{}", tags.disc_number, tags.disc_total)
        } else {
            tags.disc_number.to_string()
        };
        push_text(&mut frames, b"TPOS", &tpos);
    }
    push_text(&mut frames, b"TDRC", &tags.date);
    push_text(&mut frames, b"TDOR", &tags.original_date);
    push_text(&mut frames, b"TCON", &tags.genre);
    push_text(&mut frames, b"TCOM", &tags.composer);
    push_text(&mut frames, b"TSRC", &tags.isrc);

    if let Some(ref album_mbid) = tags.musicbrainz_album_id
        && !album_mbid.is_empty()
    {
        let mut payload = Vec::new();
        payload.push(3u8); // UTF-8
        payload.extend_from_slice(b"MusicBrainz Album Id\0");
        payload.extend_from_slice(album_mbid.as_bytes());
        write_id3v24_frame(&mut frames, b"TXXX", &payload);
    }

    if let Some(ref rec_mbid) = tags.musicbrainz_track_id
        && !rec_mbid.is_empty()
    {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"http://musicbrainz.org\0");
        payload.extend_from_slice(rec_mbid.as_bytes());
        write_id3v24_frame(&mut frames, b"UFID", &payload);
    }

    for (desc, val_opt) in [
        ("REPLAYGAIN_TRACK_GAIN", &tags.replaygain_track_gain),
        ("REPLAYGAIN_TRACK_PEAK", &tags.replaygain_track_peak),
        ("REPLAYGAIN_ALBUM_GAIN", &tags.replaygain_album_gain),
        ("REPLAYGAIN_ALBUM_PEAK", &tags.replaygain_album_peak),
    ] {
        if let Some(val) = val_opt
            && !val.is_empty()
        {
            let mut payload = Vec::new();
            payload.push(3u8);
            payload.extend_from_slice(desc.as_bytes());
            payload.push(0);
            payload.extend_from_slice(val.as_bytes());
            write_id3v24_frame(&mut frames, b"TXXX", &payload);
        }
    }

    if let Some(ref cover) = tags.cover_art {
        let mut payload = Vec::new();
        payload.push(3u8); // UTF-8
        payload.extend_from_slice(cover.mime_type.as_bytes());
        payload.push(0);
        payload.push(3u8); // Front cover
        payload.push(0); // Empty description
        payload.extend_from_slice(&cover.data);
        write_id3v24_frame(&mut frames, b"APIC", &payload);
    }

    let mut tag = Vec::with_capacity(10 + frames.len());
    tag.extend_from_slice(b"ID3");
    tag.push(4); // ID3v2.4
    tag.push(0); // Revision 0
    tag.push(0); // Flags
    tag.extend_from_slice(&encode_syncsafe_u32(frames.len() as u32));
    tag.extend_from_slice(&frames);
    tag
}

fn write_id3v24_frame(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&encode_syncsafe_u32(payload.len() as u32));
    out.extend_from_slice(&[0u8, 0u8]); // Flags
    out.extend_from_slice(payload);
}

fn encode_syncsafe_u32(val: u32) -> [u8; 4] {
    [
        ((val >> 21) & 0x7F) as u8,
        ((val >> 14) & 0x7F) as u8,
        ((val >> 7) & 0x7F) as u8,
        (val & 0x7F) as u8,
    ]
}
