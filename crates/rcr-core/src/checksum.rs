use crate::units::{BYTES_PER_FRAME, FRAMES_PER_SECTOR, UnitError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// AccurateRip boundary exclusion constants (ADR-05):
/// First audio track skips first 5*588 - 1 = 2939 stereo frames (positions 1..=2939).
/// Last audio track skips last 5*588 = 2940 stereo frames.
pub const AR_FIRST_TRACK_SKIP_FRAMES: u64 = (5 * FRAMES_PER_SECTOR as u64) - 1; // 2939
pub const AR_LAST_TRACK_SKIP_FRAMES: u64 = 5 * FRAMES_PER_SECTOR as u64; // 2940

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Streaming SHA-256 hasher for canonical PCM or files.
#[derive(Default)]
pub struct StreamingSha256 {
    hasher: Sha256,
    bytes_written: u64,
}

impl StreamingSha256 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.bytes_written += bytes.len() as u64;
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn finalize_hex(self) -> String {
        hex::encode(self.hasher.finalize())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccurateRipChecksums {
    pub v1: u32,
    pub v2: u32,
}

impl AccurateRipChecksums {
    pub fn v1_hex(&self) -> String {
        format!("{:08X}", self.v1)
    }

    pub fn v2_hex(&self) -> String {
        format!("{:08X}", self.v2)
    }
}

/// Streaming AccurateRip v1 & v2 calculator over corrected track PCM (ADR-05).
///
/// Rules:
/// - 1-based position within the physical track (never renumbered after exclusions).
/// - Stereo 32-bit word formed from little-endian `[left_lo, left_hi, right_lo, right_hi]`.
/// - Widened `u64` product `word * pos`.
/// - `v1 += (prod as u32)` mod 2^32.
/// - `v2 += (prod as u32) + ((prod >> 32) as u32)` mod 2^32.
/// - If `is_first_track`: exclude 0-based frames `0..2939` (1-based `1..=2939`).
/// - If `is_last_track`: exclude 0-based frames `(total_frames - 2940)..total_frames`.
pub struct AccurateRipCalculator {
    total_frames: u64,
    include_start_idx: u64,
    include_end_idx_exclusive: u64,
    current_idx: u64,
    v1: u32,
    v2: u32,
    pending: [u8; 4],
    pending_len: usize,
}

impl AccurateRipCalculator {
    pub fn new(total_frames: u64, is_first_track: bool, is_last_track: bool) -> Self {
        let include_start_idx = if is_first_track {
            AR_FIRST_TRACK_SKIP_FRAMES.min(total_frames)
        } else {
            0
        };
        let include_end_idx_exclusive = if is_last_track {
            total_frames.saturating_sub(AR_LAST_TRACK_SKIP_FRAMES)
        } else {
            total_frames
        };
        Self {
            total_frames,
            include_start_idx,
            include_end_idx_exclusive,
            current_idx: 0,
            v1: 0,
            v2: 0,
            pending: [0; 4],
            pending_len: 0,
        }
    }

    pub fn update_pcm_bytes(&mut self, mut bytes: &[u8]) {
        if self.pending_len > 0 {
            let need = BYTES_PER_FRAME - self.pending_len;
            let take = need.min(bytes.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&bytes[..take]);
            self.pending_len += take;
            bytes = &bytes[take..];
            if self.pending_len == BYTES_PER_FRAME {
                let word = u32::from_le_bytes(self.pending);
                self.push_word(word);
                self.pending_len = 0;
            }
        }

        let (chunks, rem) = bytes.as_chunks::<BYTES_PER_FRAME>();
        for &chunk in chunks {
            let word = u32::from_le_bytes(chunk);
            self.push_word(word);
        }

        if !rem.is_empty() {
            self.pending[..rem.len()].copy_from_slice(rem);
            self.pending_len = rem.len();
        }
    }

    #[inline]
    fn push_word(&mut self, word: u32) {
        let idx = self.current_idx;
        self.current_idx += 1;
        if idx >= self.include_start_idx && idx < self.include_end_idx_exclusive {
            let pos = idx + 1; // 1-based physical track frame position
            let prod = (word as u64).wrapping_mul(pos);
            let lo = prod as u32;
            let hi = (prod >> 32) as u32;
            self.v1 = self.v1.wrapping_add(lo);
            self.v2 = self.v2.wrapping_add(lo).wrapping_add(hi);
        }
    }

    pub fn finish(self) -> Result<AccurateRipChecksums, UnitError> {
        if self.pending_len != 0 {
            return Err(UnitError::UnalignedFrameBytes(self.pending_len));
        }
        debug_assert_eq!(self.current_idx, self.total_frames);
        Ok(AccurateRipChecksums {
            v1: self.v1,
            v2: self.v2,
        })
    }
}

pub fn compute_accuraterip(
    pcm_bytes: &[u8],
    is_first_track: bool,
    is_last_track: bool,
) -> Result<AccurateRipChecksums, UnitError> {
    if !pcm_bytes.len().is_multiple_of(BYTES_PER_FRAME) {
        return Err(UnitError::UnalignedFrameBytes(pcm_bytes.len()));
    }
    let total_frames = (pcm_bytes.len() / BYTES_PER_FRAME) as u64;
    let mut calc = AccurateRipCalculator::new(total_frames, is_first_track, is_last_track);
    calc.update_pcm_bytes(pcm_bytes);
    calc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accuraterip_first_and_last_track_cutoffs_exact() {
        // Construct a single-track disc with 6000 frames where only boundary frames are non-zero.
        // First track excludes 0..2939 (so 2938 excluded, 2939 included with 1-based pos 2940).
        // Last track excludes (6000-2940)..6000 = 3060..6000 (so 3059 included with pos 3060, 3060 excluded).
        let total = 6000usize;
        let mut pcm = vec![0u8; total * 4];

        // Put sample word = 1 at index 2938 (should be EXCLUDED)
        pcm[2938 * 4..2938 * 4 + 4].copy_from_slice(&1u32.to_le_bytes());
        // Put sample word = 1 at index 3060 (should be EXCLUDED)
        pcm[3060 * 4..3060 * 4 + 4].copy_from_slice(&1u32.to_le_bytes());
        let excluded_only = compute_accuraterip(&pcm, true, true).unwrap();
        assert_eq!(excluded_only.v1, 0);
        assert_eq!(excluded_only.v2, 0);

        // Now put sample word = 1 at index 2939 (1-based pos 2940, INCLUDED!)
        pcm[2939 * 4..2939 * 4 + 4].copy_from_slice(&1u32.to_le_bytes());
        // And sample word = 2 at index 3059 (1-based pos 3060, INCLUDED!)
        pcm[3059 * 4..3059 * 4 + 4].copy_from_slice(&2u32.to_le_bytes());

        let single = compute_accuraterip(&pcm, true, true).unwrap();
        // Expected: 1 * 2940 + 2 * 3060 = 2940 + 6120 = 9060 (no high-32 overflow)
        assert_eq!(single.v1, 9060);
        assert_eq!(single.v2, 9060);
        assert_eq!(single.v1_hex(), "00002364");
    }

    #[test]
    fn accuraterip_v1_vs_v2_high_word_wraparound() {
        // Middle track (no exclusions), single frame with word = 0xFFFF_FFFF at index 1 (pos = 2)
        // prod = 0xFFFF_FFFF * 2 = 0x1_FFFF_FFFE
        // lo = 0xFFFF_FFFE, hi = 1
        // v1 = 0xFFFF_FFFE, v2 = 0xFFFF_FFFE + 1 = 0xFFFF_FFFF
        let mut pcm = vec![0u8; 8];
        pcm[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let ar = compute_accuraterip(&pcm, false, false).unwrap();
        assert_eq!(ar.v1, 0xFFFF_FFFE);
        assert_eq!(ar.v2, 0xFFFF_FFFF);
    }

    #[test]
    fn accuraterip_streaming_arbitrary_chunk_sizes_identical() {
        let pcm = crate::fixture::generate_golden_pcm(0, 10_000);
        let one_shot = compute_accuraterip(&pcm, true, false).unwrap();

        let mut streamed = AccurateRipCalculator::new(10_000, true, false);
        for chunk in pcm.chunks(7) {
            streamed.update_pcm_bytes(chunk);
        }
        assert_eq!(streamed.finish().unwrap(), one_shot);
    }

    #[test]
    fn accuraterip_short_single_track_does_not_underflow() {
        let pcm = vec![0x11u8; 100 * 4];
        let ar = compute_accuraterip(&pcm, true, true).unwrap();
        assert_eq!(ar.v1, 0);
        assert_eq!(ar.v2, 0);
    }

    #[test]
    fn accuraterip_known_answer_independent_vectors() {
        // Independently computed known-answer vectors for 10,000 stereo frames:
        // frame k -> L = (k * 17) & 0x7FFF, R = (k * 31) & 0x7FFF
        let mut pcm = Vec::with_capacity(10_000 * 4);
        for k in 0..10_000usize {
            let l = ((k * 17) & 0x7FFF) as i16;
            let r = ((k * 31) & 0x7FFF) as i16;
            pcm.extend_from_slice(&l.to_le_bytes());
            pcm.extend_from_slice(&r.to_le_bytes());
        }
        let interior = compute_accuraterip(&pcm, false, false).unwrap();
        assert_eq!(
            (interior.v1_hex().as_str(), interior.v2_hex().as_str()),
            ("28ECFD50", "29A877A4")
        );
        let first = compute_accuraterip(&pcm, true, false).unwrap();
        assert_eq!(
            (first.v1_hex().as_str(), first.v2_hex().as_str()),
            ("0683BEF8", "072EBEB5")
        );
        let last = compute_accuraterip(&pcm, false, true).unwrap();
        assert_eq!(
            (last.v1_hex().as_str(), last.v2_hex().as_str()),
            ("A6D5E224", "A73390B0")
        );
    }
}
