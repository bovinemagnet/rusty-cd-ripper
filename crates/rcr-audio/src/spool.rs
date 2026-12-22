use rcr_core::{AccurateRipCalculator, AccurateRipChecksums, BYTES_PER_FRAME, StreamingSha256};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("WAV codec error: {0}")]
    Wav(String),
    #[error("FLAC codec error: {0}")]
    Flac(String),
    #[error("MP3 codec error: {0}")]
    Mp3(String),
    #[error("decode verification failed: {0}")]
    DecodeFailed(String),
    #[error("PCM verification mismatch: expected {expected}, got {actual}")]
    PcmMismatch { expected: String, actual: String },
    #[error("audio format mismatch: {0}")]
    FormatMismatch(String),
    #[error("CUE validation error: {0}")]
    CueError(String),
    #[error("unit error: {0}")]
    Unit(#[from] rcr_core::UnitError),
}

/// Bounded-memory file-backed spool for accepted canonical 44.1 kHz 16-bit stereo LE PCM (ADR-07, PRD §7).
pub struct PcmSpool {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    sha256: Option<StreamingSha256>,
    ar_calc: Option<AccurateRipCalculator>,
    total_frames: u64,
    peak_sample: u16,
    final_sha256: Option<String>,
    final_ar: Option<AccurateRipChecksums>,
}

impl PcmSpool {
    pub fn create(
        path: impl AsRef<Path>,
        expected_total_frames: u64,
        is_first_track: bool,
        is_last_track: bool,
    ) -> Result<Self, AudioError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(&path)?;
        Ok(Self {
            path,
            writer: Some(BufWriter::with_capacity(64 * 1024, file)),
            sha256: Some(StreamingSha256::new()),
            ar_calc: Some(AccurateRipCalculator::new(
                expected_total_frames,
                is_first_track,
                is_last_track,
            )),
            total_frames: 0,
            peak_sample: 0,
            final_sha256: None,
            final_ar: None,
        })
    }

    pub fn write_pcm_bytes(&mut self, bytes: &[u8]) -> Result<(), AudioError> {
        if !bytes.len().is_multiple_of(BYTES_PER_FRAME) {
            return Err(AudioError::FormatMismatch(format!(
                "PCM spool write of {} bytes is not frame-aligned",
                bytes.len()
            )));
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| AudioError::FormatMismatch("spool already finalized".into()))?;
        writer.write_all(bytes)?;
        if let Some(ref mut sha) = self.sha256 {
            sha.update(bytes);
        }
        if let Some(ref mut ar) = self.ar_calc {
            ar.update_pcm_bytes(bytes);
        }
        for &chunk in bytes.as_chunks::<BYTES_PER_FRAME>().0 {
            let l = i16::from_le_bytes([chunk[0], chunk[1]]).unsigned_abs();
            let r = i16::from_le_bytes([chunk[2], chunk[3]]).unsigned_abs();
            self.peak_sample = self.peak_sample.max(l).max(r);
        }
        self.total_frames += (bytes.len() / BYTES_PER_FRAME) as u64;
        Ok(())
    }

    pub fn finalize(&mut self) -> Result<(String, AccurateRipChecksums), AudioError> {
        if let Some(mut writer) = self.writer.take() {
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }
        let sha = self
            .sha256
            .take()
            .map(StreamingSha256::finalize_hex)
            .or_else(|| self.final_sha256.clone())
            .ok_or_else(|| AudioError::FormatMismatch("missing sha256 state".into()))?;
        let ar = if let Some(calc) = self.ar_calc.take() {
            calc.finish()?
        } else {
            self.final_ar
                .ok_or_else(|| AudioError::FormatMismatch("missing AR state".into()))?
        };
        self.final_sha256 = Some(sha.clone());
        self.final_ar = Some(ar);
        Ok((sha, ar))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Exact unmodified digital peak sample magnitude (`0..=32768`) observed while streaming PCM (Arch §3).
    pub fn peak_sample(&self) -> u16 {
        self.peak_sample
    }

    pub fn pcm_sha256(&self) -> Option<&str> {
        self.final_sha256.as_deref()
    }

    pub fn accuraterip(&self) -> Option<AccurateRipChecksums> {
        self.final_ar
    }

    /// Stream canonical stereo frames `[i16; 2]` from the finalized spool in bounded chunks.
    pub fn stream_frames<F>(&self, chunk_frames: usize, mut cb: F) -> Result<(), AudioError>
    where
        F: FnMut(&[[i16; 2]]) -> Result<(), AudioError>,
    {
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let buf_bytes = chunk_frames.max(1) * BYTES_PER_FRAME;
        let mut raw = vec![0u8; buf_bytes];
        let mut frames = Vec::with_capacity(chunk_frames.max(1));

        loop {
            let mut filled = 0usize;
            while filled < raw.len() {
                let n = reader.read(&mut raw[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            if !filled.is_multiple_of(BYTES_PER_FRAME) {
                return Err(AudioError::FormatMismatch(format!(
                    "truncated PCM spool ({filled} trailing bytes)"
                )));
            }
            frames.clear();
            for &chunk in raw[..filled].as_chunks::<BYTES_PER_FRAME>().0 {
                let l = i16::from_le_bytes([chunk[0], chunk[1]]);
                let r = i16::from_le_bytes([chunk[2], chunk[3]]);
                frames.push([l, r]);
            }
            cb(&frames)?;
        }
        Ok(())
    }
}
