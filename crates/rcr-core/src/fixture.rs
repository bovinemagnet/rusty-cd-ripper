use crate::toc::{AudioFlags, DiscLayout, RawToc, RawTocTrack, TrackKind};
use crate::units::{BYTES_PER_FRAME, FRAMES_PER_SECTOR, Lba, TrackNumber};

/// Expected §5 SHA-256 digests for the golden two-track offline fixture.
pub const GOLDEN_TRACK1_SHA256: &str =
    "c189a8728a078ad668885460b82986cd7d631e3e7a76334e1fe4302d6bbca09a";
pub const GOLDEN_TRACK2_SHA256: &str =
    "43fdd78252fa2b926c9d99125ed1b65e3b55c310bddfd3471f45181a6e5aed28";
pub const GOLDEN_BOTH_SHA256: &str =
    "1c346d94ac19833ffabd0403ff2edb42af214fcf1a90377b8888f496f4bc9249";

pub const GOLDEN_TRACK1_LBA: i32 = 0;
pub const GOLDEN_TRACK2_LBA: i32 = 450;
pub const GOLDEN_LEAD_OUT_LBA: i32 = 900;
pub const GOLDEN_TOTAL_FRAMES: usize = 900 * FRAMES_PER_SECTOR; // 529,200

/// Generate stereo frame at absolute frame index `i` for the §5 golden fixture.
///
/// For `i >= 0` in `0..529200`:
///   left  = low 16 bits of `i`
///   right = low 16 bits of `17*i + 3`
/// For guard frames outside `[0, 529200)` (negative lead-in or lead-out overread),
/// uses the same deterministic wrapping formula on signed `i` so offset tests are reproducible.
pub fn golden_frame_at(frame_index: i64) -> [i16; 2] {
    let i_u64 = frame_index as u64;
    let left = (i_u64 & 0xFFFF) as u16 as i16;
    let right = ((i_u64.wrapping_mul(17).wrapping_add(3)) & 0xFFFF) as u16 as i16;
    [left, right]
}

/// Generate canonical little-endian PCM bytes for frame range `[start_frame, end_frame_exclusive)`.
pub fn generate_golden_pcm(start_frame: i64, end_frame_exclusive: i64) -> Vec<u8> {
    assert!(end_frame_exclusive >= start_frame);
    let count = (end_frame_exclusive - start_frame) as usize;
    let mut out = Vec::with_capacity(count * BYTES_PER_FRAME);
    for i in start_frame..end_frame_exclusive {
        let [l, r] = golden_frame_at(i);
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
    out
}

/// Generate a non-periodic pseudo-random stereo frame for alignment tests (§5).
pub fn nonperiodic_frame_at(frame_index: i64) -> [i16; 2] {
    // SplitMix64 hash of frame index for non-periodic deterministic audio.
    let mut z = (frame_index as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let left = (z & 0xFFFF) as u16 as i16;
    let right = ((z >> 16) & 0xFFFF) as u16 as i16;
    [left, right]
}

/// Generate a repeating pattern frame for ambiguity tests (§5).
pub fn repeating_pattern_frame_at(frame_index: i64) -> [i16; 2] {
    let idx = frame_index.rem_euclid(16) as i16;
    [idx * 1024, -idx * 512]
}

/// Build the §5 golden two-track RawToc (LBAs 0, 450, lead-out 900).
pub fn golden_two_track_toc() -> RawToc {
    RawToc {
        first_track: TrackNumber::new(1).unwrap(),
        last_track: TrackNumber::new(2).unwrap(),
        lead_out_lba: Lba(GOLDEN_LEAD_OUT_LBA),
        audio_session_lead_out_lba: None,
        tracks: vec![
            RawTocTrack {
                number: TrackNumber::new(1).unwrap(),
                start_lba: Lba(GOLDEN_TRACK1_LBA),
                kind: TrackKind::Audio,
                session: 1,
                flags: AudioFlags {
                    provenance: "synthetic-golden".into(),
                    ..AudioFlags::default()
                },
                isrc: Some("USRC12600001".into()),
            },
            RawTocTrack {
                number: TrackNumber::new(2).unwrap(),
                start_lba: Lba(GOLDEN_TRACK2_LBA),
                kind: TrackKind::Audio,
                session: 1,
                flags: AudioFlags {
                    provenance: "synthetic-golden".into(),
                    ..AudioFlags::default()
                },
                isrc: Some("USRC12600002".into()),
            },
        ],
        media_catalog_number: Some("0123456789012".into()),
    }
}

pub fn golden_two_track_layout() -> DiscLayout {
    DiscLayout::from_raw_toc(golden_two_track_toc()).expect("golden TOC is always valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::sha256_hex;

    #[test]
    fn golden_fixture_matches_prd_section_5_exact_hashes() {
        let track1_frames = (450 * FRAMES_PER_SECTOR) as i64;
        let total_frames = (900 * FRAMES_PER_SECTOR) as i64;

        let t1 = generate_golden_pcm(0, track1_frames);
        let t2 = generate_golden_pcm(track1_frames, total_frames);
        let both = generate_golden_pcm(0, total_frames);

        assert_eq!(t1.len(), 1_058_400);
        assert_eq!(t2.len(), 1_058_400);
        assert_eq!(both.len(), 2_116_800);

        assert_eq!(sha256_hex(&t1), GOLDEN_TRACK1_SHA256);
        assert_eq!(sha256_hex(&t2), GOLDEN_TRACK2_SHA256);
        assert_eq!(sha256_hex(&both), GOLDEN_BOTH_SHA256);

        let mut concat = Vec::with_capacity(both.len());
        concat.extend_from_slice(&t1);
        concat.extend_from_slice(&t2);
        assert_eq!(concat, both);
    }
}
