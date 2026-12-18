use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Decoded CD-Text metadata extracted from MMC READ TOC format 5 (18-byte packs, PRD §8 #4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdTextData {
    pub album_title: Option<String>,
    pub album_performer: Option<String>,
    pub album_songwriter: Option<String>,
    pub album_composer: Option<String>,
    pub disc_id: Option<String>,
    pub upc_ean: Option<String>,
    pub track_titles: BTreeMap<u8, String>,
    pub track_performers: BTreeMap<u8, String>,
    pub track_composers: BTreeMap<u8, String>,
    pub track_isrcs: BTreeMap<u8, String>,
    pub valid_packs: usize,
    pub invalid_crc_packs: usize,
}

/// Compute inverted CRC-16-CCITT used by Red Book / MMC CD-Text 18-byte packs (polynomial 0x1021).
pub fn cdtext_crc16(header_and_payload: &[u8; 16]) -> u16 {
    let mut crc: u16 = 0x0000;
    for &b in header_and_payload {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    !crc
}

/// Encode a single 18-byte CD-Text pack (primarily for deterministic round-trip tests).
pub fn encode_cdtext_pack(
    pack_type: u8,
    track_number: u8,
    seq: u8,
    block_and_char_pos: u8,
    payload: [u8; 12],
) -> [u8; 18] {
    let mut body = [0u8; 16];
    body[0] = pack_type;
    body[1] = track_number & 0x7F;
    body[2] = seq;
    body[3] = block_and_char_pos;
    body[4..16].copy_from_slice(&payload);
    let crc = cdtext_crc16(&body);
    let mut out = [0u8; 18];
    out[..16].copy_from_slice(&body);
    out[16] = (crc >> 8) as u8;
    out[17] = (crc & 0xFF) as u8;
    out
}

/// Parse raw MMC READ TOC (format 5) CD-Text bytes (with optional 4-byte TOC response header).
/// Validates CRC-16 on every 18-byte pack and never panics on malformed or truncated inputs.
pub fn parse_cdtext_bytes(raw: &[u8], has_4byte_toc_header: bool) -> CdTextData {
    let packs_slice = if has_4byte_toc_header {
        if raw.len() < 4 {
            return CdTextData::default();
        }
        &raw[4..]
    } else {
        raw
    };

    let mut data = CdTextData::default();
    let mut buffers: BTreeMap<u8, (u8, Vec<u8>)> = BTreeMap::new();

    for pack in packs_slice.as_chunks::<18>().0 {
        let mut body = [0u8; 16];
        body.copy_from_slice(&pack[..16]);
        let stored_crc = u16::from_be_bytes([pack[16], pack[17]]);
        // Accept CRC match OR zeroed CRC (some drives zero CRC bytes on READ TOC format 5)
        if stored_crc != 0 && stored_crc != cdtext_crc16(&body) {
            data.invalid_crc_packs += 1;
            continue;
        }

        let pack_type = body[0];
        let track_num = body[1] & 0x7F;
        let is_extension = (body[1] & 0x80) != 0;
        let block_num = (body[3] >> 4) & 0x07;
        let double_byte = (body[3] & 0x80) != 0;

        if is_extension || block_num != 0 || double_byte {
            // Focus on primary single-byte block 0 in this parser
            continue;
        }
        data.valid_packs += 1;

        let entry = buffers
            .entry(pack_type)
            .or_insert_with(|| (track_num, Vec::new()));
        if entry.1.is_empty() {
            entry.0 = track_num;
        }

        for &b in &body[4..16] {
            if b == 0 {
                if !entry.1.is_empty() {
                    let text = decode_cdtext_latin1(&entry.1);
                    store_field(&mut data, pack_type, entry.0, text);
                    entry.1.clear();
                }
                entry.0 = entry.0.saturating_add(1);
            } else {
                entry.1.push(b);
            }
        }
    }

    for (pack_type, (track_num, rem)) in buffers {
        if !rem.is_empty() {
            let text = decode_cdtext_latin1(&rem);
            store_field(&mut data, pack_type, track_num, text);
        }
    }

    data
}

fn decode_cdtext_latin1(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| b as char)
        .collect::<String>()
        .trim()
        .to_string()
}

fn store_field(out: &mut CdTextData, pack_type: u8, track: u8, text: String) {
    if text.is_empty() {
        return;
    }
    match (pack_type, track) {
        (0x80, 0) => out.album_title = Some(text),
        (0x80, t) => {
            out.track_titles.insert(t, text);
        }
        (0x81, 0) => out.album_performer = Some(text),
        (0x81, t) => {
            out.track_performers.insert(t, text);
        }
        (0x82, 0) => out.album_songwriter = Some(text),
        (0x83, 0) => out.album_composer = Some(text),
        (0x83, t) => {
            out.track_composers.insert(t, text);
        }
        (0x86, _) => out.disc_id = Some(text),
        (0x8E, 0) => out.upc_ean = Some(text),
        (0x8E, t) => {
            out.track_isrcs.insert(t, text);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn decodes_valid_cdtext_packs_and_rejects_corrupt_crc() {
        let mut raw = vec![0x00, 0x26, 0x00, 0x00]; // 4-byte TOC header
        // Pack 0x80 (Title): "Cosmic\0Love\0" -> album="Cosmic", track 1="Love"
        raw.extend_from_slice(&encode_cdtext_pack(0x80, 0, 0, 0, *b"Cosmic\0Love\0"));
        // Pack 0x81 (Performer): "B-52's\0\0\0\0\0\0"
        raw.extend_from_slice(&encode_cdtext_pack(0x81, 0, 1, 0, *b"B-52's\0\0\0\0\0\0"));
        // Corrupt CRC pack should be counted and ignored
        let mut bad = encode_cdtext_pack(0x80, 2, 2, 0, *b"CorruptName\0");
        bad[17] ^= 0xFF;
        raw.extend_from_slice(&bad);

        let parsed = parse_cdtext_bytes(&raw, true);
        assert_eq!(parsed.album_title.as_deref(), Some("Cosmic"));
        assert_eq!(
            parsed.track_titles.get(&1).map(String::as_str),
            Some("Love")
        );
        assert_eq!(parsed.album_performer.as_deref(), Some("B-52's"));
        assert_eq!(parsed.valid_packs, 2);
        assert_eq!(parsed.invalid_crc_packs, 1);
        assert!(!parsed.track_titles.contains_key(&2));
    }

    proptest! {
        #[test]
        fn cdtext_parser_never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_cdtext_bytes(&bytes, true);
            let _ = parse_cdtext_bytes(&bytes, false);
        }
    }
}
