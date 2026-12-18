use crate::spool::AudioError;
use crate::verify::stream_decode_lossless_frames;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// ReplayGain 2.0 target reference loudness (-18.0 LUFS per Hydrogenaudio ReplayGain 2.0 spec).
pub const REPLAYGAIN2_REFERENCE_LUFS: f64 = -18.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayGainMeasurement {
    pub integrated_lufs: f64,
    pub gain_db: f64,
    pub peak: f64,
    pub peak_sample: u16,
    pub gain_tag: String,
    pub peak_tag: String,
}

/// Second-order IIR biquad filter (Direct Form II Transposed) for 44.1 kHz ITU-R BS.1770 K-weighting.
#[derive(Debug, Clone)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Stage 1 K-weighting high-shelf pre-filter calibrated for 44,100 Hz.
    fn k_shelf_44100() -> Self {
        Self::new(
            1.5308412300503478,
            -2.6509799951547297,
            1.1690790799215869,
            -1.6636551132560204,
            0.7125954280732254,
        )
    }

    /// Stage 2 K-weighting RLB high-pass filter calibrated for 44,100 Hz.
    fn k_highpass_44100() -> Self {
        Self::new(1.0, -2.0, 1.0, -1.9891696736297957, 0.9891990357870394)
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Streaming K-weighted loudness & exact sample peak calculator (PRD §8 #4).
/// Never modifies archive PCM; computes non-destructive ReplayGain 2.0 metadata values only.
pub struct StreamingReplayGain {
    shelf_l: Biquad,
    shelf_r: Biquad,
    hp_l: Biquad,
    hp_r: Biquad,
    block_sum_sq: f64,
    block_frames: usize,
    block_energies: Vec<f64>,
    peak_sample: u16,
    total_frames: u64,
}

/// 400 ms gating block at 44,100 Hz = 17,640 stereo frames.
const BLOCK_FRAMES_400MS: usize = 17_640;

impl Default for StreamingReplayGain {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingReplayGain {
    pub fn new() -> Self {
        Self {
            shelf_l: Biquad::k_shelf_44100(),
            shelf_r: Biquad::k_shelf_44100(),
            hp_l: Biquad::k_highpass_44100(),
            hp_r: Biquad::k_highpass_44100(),
            block_sum_sq: 0.0,
            block_frames: 0,
            block_energies: Vec::new(),
            peak_sample: 0,
            total_frames: 0,
        }
    }

    pub fn update(&mut self, frames: &[[i16; 2]]) {
        for &[l, r] in frames {
            self.peak_sample = self.peak_sample.max(l.unsigned_abs()).max(r.unsigned_abs());
            let fl = (l as f64) / 32_768.0;
            let fr = (r as f64) / 32_768.0;
            let kl = self.hp_l.process(self.shelf_l.process(fl));
            let kr = self.hp_r.process(self.shelf_r.process(fr));
            self.block_sum_sq += kl * kl + kr * kr;
            self.block_frames += 1;
            self.total_frames += 1;

            if self.block_frames == BLOCK_FRAMES_400MS {
                self.block_energies
                    .push(self.block_sum_sq / (BLOCK_FRAMES_400MS as f64));
                self.block_sum_sq = 0.0;
                self.block_frames = 0;
            }
        }
    }

    pub fn block_energies(&self) -> &[f64] {
        &self.block_energies
    }

    pub fn peak_sample(&self) -> u16 {
        self.peak_sample
    }

    pub fn finish(&self) -> ReplayGainMeasurement {
        let mut energies = self.block_energies.clone();
        if energies.is_empty() && self.block_frames > 0 {
            energies.push(self.block_sum_sq / (self.block_frames as f64));
        }
        finalize_from_energies(&energies, self.peak_sample)
    }
}

/// Compute ReplayGain 2.0 integrated loudness and gain from ITU-R BS.1770 400ms block energies.
pub fn finalize_from_energies(energies: &[f64], peak_sample: u16) -> ReplayGainMeasurement {
    // 1. Absolute gate at -70 LUFS: -0.691 + 10 * log10(z) > -70 => z > 10^((-70 + 0.691)/10)
    let abs_thresh = 10f64.powf((-70.0 + 0.691) / 10.0);
    let above_abs: Vec<f64> = energies
        .iter()
        .copied()
        .filter(|&z| z > abs_thresh)
        .collect();

    let integrated_lufs = if above_abs.is_empty() {
        -70.0
    } else {
        let mean_abs = above_abs.iter().sum::<f64>() / (above_abs.len() as f64);
        let rel_lufs = -0.691 + 10.0 * mean_abs.log10() - 10.0;
        let rel_thresh = 10f64.powf((rel_lufs + 0.691) / 10.0);
        let gated: Vec<f64> = above_abs.into_iter().filter(|&z| z > rel_thresh).collect();
        let mean_final = if gated.is_empty() {
            mean_abs
        } else {
            gated.iter().sum::<f64>() / (gated.len() as f64)
        };
        -0.691 + 10.0 * mean_final.log10()
    };

    let gain_db = if peak_sample == 0 {
        0.0
    } else {
        REPLAYGAIN2_REFERENCE_LUFS - integrated_lufs
    };
    let peak = (peak_sample as f64) / 32_768.0;

    ReplayGainMeasurement {
        integrated_lufs,
        gain_db,
        peak,
        peak_sample,
        gain_tag: format!("{gain_db:+.2} dB"),
        peak_tag: format!("{peak:.6}"),
    }
}

/// Compute non-destructive ReplayGain 2.0 track measurement on an archived lossless FLAC/WAV file.
pub fn measure_lossless_file_replaygain(
    path: &Path,
) -> Result<(ReplayGainMeasurement, Vec<f64>), AudioError> {
    let mut calc = StreamingReplayGain::new();
    stream_decode_lossless_frames(path, |chunk| {
        calc.update(chunk);
        Ok(())
    })?;
    let m = calc.finish();
    let energies = calc.block_energies().to_vec();
    Ok((m, energies))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_deterministic_replaygain_for_1khz_sine_and_silence() {
        // 1 second of 1 kHz stereo sine at -6 dBFS (~0.5 amplitude)
        let amp = 0.5 * 32_768.0;
        let frames: Vec<[i16; 2]> = (0..44_100)
            .map(|i| {
                let s = ((2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 44_100.0).sin() * amp)
                    .round() as i16;
                [s, s]
            })
            .collect();

        let mut calc = StreamingReplayGain::new();
        calc.update(&frames);
        let m = calc.finish();
        // -6 dBFS stereo sine is ~-6 LUFS, so ReplayGain 2.0 (-18 LUFS ref) gain is ~-12 dB
        assert!(m.integrated_lufs > -10.0 && m.integrated_lufs < -3.0);
        assert!(m.gain_db < -8.0 && m.gain_db > -16.0);
        assert!((m.peak - 0.5).abs() < 0.01);
        assert!(m.gain_tag.ends_with(" dB"));

        // Pure silence -> peak 0, gain 0.00 dB (never NaN/Inf!)
        let mut sil = StreamingReplayGain::new();
        sil.update(&vec![[0i16, 0i16]; 44_100]);
        let ms = sil.finish();
        assert_eq!(ms.peak_sample, 0);
        assert_eq!(ms.gain_tag, "+0.00 dB");
        assert!(ms.integrated_lufs.is_finite());
    }
}
