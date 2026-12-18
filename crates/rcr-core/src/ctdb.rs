use crate::toc::DiscLayout;
use crate::units::{BYTES_PER_FRAME, FRAMES_PER_SECTOR, UnitError};
use base64::Engine;
use sha1::{Digest, Sha1};

/// CTDB (CUETools Database) margin frames excluded at disc start and end (5 sectors = 2,940 frames, ADR-05 / PRD §8 #3).
pub const CTDB_MARGIN_FRAMES: u64 = 5 * (FRAMES_PER_SECTOR as u64);

/// Compute the deterministic CUETools Database (CTDB) TOC ID locally from a validated `DiscLayout` (PRD §8 #3).
/// Purely local computation — never makes implicit network requests or submissions (ADR-05).
pub fn ctdb_toc_id(layout: &DiscLayout) -> Result<String, UnitError> {
    // CTDB TOC ID hashes the colon-separated 8-digit uppercase hex sector offsets of all audio tracks + lead-out
    // (using LBA offsets from 0, with SHA-1 encoded in MusicBrainz-style URL-safe base64).
    let mut parts = Vec::with_capacity(layout.audio_tracks.len() + 1);
    for t in &layout.audio_tracks {
        parts.push(format!("{:08X}", t.start_lba.0.max(0)));
    }
    parts.push(format!("{:08X}", layout.audio_lead_out_lba.0.max(0)));
    let toc_string = parts.join(":");

    let mut hasher = Sha1::new();
    hasher.update(toc_string.as_bytes());
    let digest = hasher.finalize();
    let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
    let ctdb_id = b64.replace('+', ".").replace('/', "_").replace('=', "-");
    Ok(ctdb_id)
}

/// Streaming disc-level CRC32 calculator (IEEE 802.3 polynomial `0xEDB88320`) excluding the
/// CTDB 5-sector leading and trailing margins (verification-only; never repairs or alters PCM).
pub struct CtdbDiscCrcCalculator {
    total_disc_frames: u64,
    current_frame: u64,
    crc_full: u32,
    crc_trimmed: u32,
}

impl CtdbDiscCrcCalculator {
    pub fn new(total_disc_frames: u64) -> Self {
        Self {
            total_disc_frames,
            current_frame: 0,
            crc_full: 0xFFFF_FFFF,
            crc_trimmed: 0xFFFF_FFFF,
        }
    }

    pub fn update_pcm_bytes(&mut self, bytes: &[u8]) {
        let trim_start = CTDB_MARGIN_FRAMES;
        let trim_end = self.total_disc_frames.saturating_sub(CTDB_MARGIN_FRAMES);
        for &frame_bytes in bytes.as_chunks::<BYTES_PER_FRAME>().0 {
            self.crc_full = crc32_update(self.crc_full, &frame_bytes);
            if self.current_frame >= trim_start && self.current_frame < trim_end {
                self.crc_trimmed = crc32_update(self.crc_trimmed, &frame_bytes);
            }
            self.current_frame += 1;
        }
    }

    /// Returns `(full_disc_crc32_hex, margin_trimmed_ctdb_crc32_hex)` as 8-digit uppercase hex.
    pub fn finish_hex(self) -> (String, String) {
        (
            format!("{:08X}", !self.crc_full),
            format!("{:08X}", !self.crc_trimmed),
        )
    }
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{GOLDEN_TOTAL_FRAMES, generate_golden_pcm, golden_two_track_layout};

    #[test]
    fn ctdb_toc_id_and_margin_trimmed_crc_are_deterministic_and_chunk_invariant() {
        let layout = golden_two_track_layout();
        let toc_id = ctdb_toc_id(&layout).unwrap();
        assert_eq!(toc_id.len(), 28);
        assert!(!toc_id.contains('+'));
        assert!(!toc_id.contains('/'));
        assert!(!toc_id.contains('='));

        let pcm = generate_golden_pcm(0, GOLDEN_TOTAL_FRAMES as i64);
        let mut c1 = CtdbDiscCrcCalculator::new(GOLDEN_TOTAL_FRAMES as u64);
        c1.update_pcm_bytes(&pcm);
        let (full1, trim1) = c1.finish_hex();

        let mut c2 = CtdbDiscCrcCalculator::new(GOLDEN_TOTAL_FRAMES as u64);
        for chunk in pcm.chunks(4 * 137) {
            c2.update_pcm_bytes(chunk);
        }
        let (full2, trim2) = c2.finish_hex();

        assert_eq!(full1, full2);
        assert_eq!(trim1, trim2);
        assert_ne!(full1, trim1);
        assert_eq!(trim1.len(), 8);
    }
}
