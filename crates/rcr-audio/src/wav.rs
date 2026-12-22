use crate::encoder::{AudioCodec, Encoder, StagedFile, hash_file_sha256_cancellable};
use crate::spool::AudioError;
use hound::{SampleFormat, WavSpec, WavWriter};
use rcr_core::{BITS_PER_SAMPLE, CHANNELS, SAMPLE_RATE_HZ};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

/// Streaming PCM RIFF WAV encoder using `hound` with explicit finalize and checked sizes (ADR-07).
pub struct WavEncoder {
    path: PathBuf,
    writer: WavWriter<BufWriter<File>>,
    total_frames: u64,
}

impl WavEncoder {
    pub fn create(path: impl AsRef<Path>) -> Result<Self, AudioError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let spec = WavSpec {
            channels: CHANNELS,
            sample_rate: SAMPLE_RATE_HZ,
            bits_per_sample: BITS_PER_SAMPLE,
            sample_format: SampleFormat::Int,
        };
        let file = File::create(&path)?;
        let bw = BufWriter::with_capacity(64 * 1024, file);
        let writer = WavWriter::new(bw, spec).map_err(|e| AudioError::Wav(e.to_string()))?;
        Ok(Self {
            path,
            writer,
            total_frames: 0,
        })
    }
}

impl Encoder for WavEncoder {
    fn write_frames(&mut self, frames: &[[i16; 2]]) -> Result<(), AudioError> {
        // Guard standard RIFF 32-bit size limit (~4 GiB -> ~1 billion frames).
        let next_frames = self
            .total_frames
            .checked_add(frames.len() as u64)
            .ok_or_else(|| AudioError::Wav("frame count overflow".into()))?;
        if next_frames.saturating_mul(4) > (u32::MAX as u64 - 1024) {
            return Err(AudioError::Wav(
                "WAV exceeds 4 GiB RIFF container limit".into(),
            ));
        }
        for &[l, r] in frames {
            self.writer
                .write_sample(l)
                .map_err(|e| AudioError::Wav(e.to_string()))?;
            self.writer
                .write_sample(r)
                .map_err(|e| AudioError::Wav(e.to_string()))?;
        }
        self.total_frames = next_frames;
        Ok(())
    }

    fn finish_cancellable(
        self: Box<Self>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedFile, AudioError> {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let path = self.path;
        let total_frames = self.total_frames;
        self.writer
            .finalize()
            .map_err(|e| AudioError::Wav(e.to_string()))?;
        // Windows only flushes handles opened with write access.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .sync_all()?;
        let (file_sha256, byte_length) = hash_file_sha256_cancellable(&path, cancelled)?;
        Ok(StagedFile {
            path,
            codec: AudioCodec::Wav,
            byte_length,
            file_sha256,
            total_frames,
        })
    }
}
