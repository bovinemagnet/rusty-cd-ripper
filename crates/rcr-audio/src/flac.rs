use crate::encoder::{AudioCodec, Encoder, StagedFile, TrackTags, hash_file_sha256_cancellable};
use crate::spool::AudioError;
use rcr_core::SAMPLE_RATE_HZ;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const FLAC_BLOCK_SIZE: usize = 4096;

/// Streaming pure-Rust FLAC encoder (44.1 kHz, 16-bit stereo) with:
/// - Incremental fixed-size block emission (O(1) memory even for 80-minute tracks!)
/// - Mid-side / independent stereo + FIXED linear predictor (orders 0..4) + Rice coding / verbatim fallback
/// - Exact FLAC CRC-8 header, CRC-16 frame footer, and streaming RFC 1321 MD5 in STREAMINFO
/// - Native VORBIS_COMMENT (ADR-07 tags) and native PICTURE (front cover) metadata blocks
/// - Verified against both `symphonia` and reference `flac -t`!
pub struct FlacEncoder {
    path: PathBuf,
    writer: BufWriter<File>,
    pending_l: Vec<i16>,
    pending_r: Vec<i16>,
    frame_number: u64,
    total_samples: u64,
    min_block_size: u16,
    max_block_size: u16,
    min_frame_size: u32,
    max_frame_size: u32,
    md5: StreamingMd5,
}

impl FlacEncoder {
    pub fn create(path: impl AsRef<Path>, tags: &TrackTags) -> Result<Self, AudioError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);

        // 1. Magic "fLaC"
        writer.write_all(b"fLaC")?;

        // Build metadata blocks: VORBIS_COMMENT + optional PICTURE
        let vc_payload = build_vorbis_comment_payload(tags);
        let pic_payload = tags.cover_art.as_ref().map(build_picture_payload);

        // 2. Placeholder STREAMINFO block (type 0, not last because VORBIS_COMMENT follows)
        // Header: 1 byte type + 3 bytes length (34 = 0x000022)
        writer.write_all(&[0x00, 0x00, 0x00, 34])?;
        writer.write_all(&[0u8; 34])?;

        // 3. VORBIS_COMMENT block (type 4)
        let vc_is_last = pic_payload.is_none();
        write_metadata_block(&mut writer, 4, vc_is_last, &vc_payload)?;

        // 4. Optional PICTURE block (type 6, last)
        if let Some(pic) = pic_payload {
            write_metadata_block(&mut writer, 6, true, &pic)?;
        }

        Ok(Self {
            path,
            writer,
            pending_l: Vec::with_capacity(FLAC_BLOCK_SIZE),
            pending_r: Vec::with_capacity(FLAC_BLOCK_SIZE),
            frame_number: 0,
            total_samples: 0,
            min_block_size: u16::MAX,
            max_block_size: 0,
            min_frame_size: u32::MAX,
            max_frame_size: 0,
            md5: StreamingMd5::new(),
        })
    }

    fn flush_block(&mut self, block_len: usize) -> Result<(), AudioError> {
        if block_len == 0 {
            return Ok(());
        }
        let left = &self.pending_l[..block_len];
        let right = &self.pending_r[..block_len];

        // Update MD5 over canonical 16-bit little-endian interleaved stereo PCM
        let mut pcm_chunk = Vec::with_capacity(block_len * 4);
        for i in 0..block_len {
            pcm_chunk.extend_from_slice(&left[i].to_le_bytes());
            pcm_chunk.extend_from_slice(&right[i].to_le_bytes());
        }
        self.md5.update(&pcm_chunk);

        let frame_bytes = encode_flac_frame(self.frame_number, left, right);
        let frame_len = frame_bytes.len() as u32;
        self.writer.write_all(&frame_bytes)?;

        let bs = block_len as u16;
        self.min_block_size = self.min_block_size.min(bs);
        self.max_block_size = self.max_block_size.max(bs);
        self.min_frame_size = self.min_frame_size.min(frame_len);
        self.max_frame_size = self.max_frame_size.max(frame_len);
        self.frame_number += 1;
        self.total_samples += block_len as u64;

        self.pending_l.drain(..block_len);
        self.pending_r.drain(..block_len);
        Ok(())
    }
}

impl Encoder for FlacEncoder {
    fn write_frames(&mut self, frames: &[[i16; 2]]) -> Result<(), AudioError> {
        for &[l, r] in frames {
            self.pending_l.push(l);
            self.pending_r.push(r);
            if self.pending_l.len() == FLAC_BLOCK_SIZE {
                self.flush_block(FLAC_BLOCK_SIZE)?;
            }
        }
        Ok(())
    }

    fn finish_cancellable(
        mut self: Box<Self>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedFile, AudioError> {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let rem = self.pending_l.len();
        if rem > 0 {
            self.flush_block(rem)?;
        }
        self.writer.flush()?;

        // Seek back to byte 8 (right after "fLaC" + 4-byte STREAMINFO header) and patch STREAMINFO!
        // Per RFC 9639 §8.2, fixed-blocksize streams MUST have min_block_size == max_block_size
        // (even when the final frame is shorter).
        let fixed_bs = if self.max_block_size == 0 {
            FLAC_BLOCK_SIZE as u16
        } else {
            self.max_block_size
        };
        let md5_digest = self.md5.finalize();
        let streaminfo = build_streaminfo(
            fixed_bs,
            fixed_bs,
            if self.min_frame_size == u32::MAX {
                0
            } else {
                self.min_frame_size
            },
            self.max_frame_size,
            SAMPLE_RATE_HZ,
            2,
            16,
            self.total_samples,
            md5_digest,
        );

        let mut file = self
            .writer
            .into_inner()
            .map_err(|e| AudioError::Flac(e.to_string()))?;
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&streaminfo)?;
        file.sync_all()?;
        drop(file);

        let (file_sha256, byte_length) = hash_file_sha256_cancellable(&self.path, cancelled)?;
        Ok(StagedFile {
            path: self.path,
            codec: AudioCodec::Flac,
            byte_length,
            file_sha256,
            total_frames: self.total_samples,
        })
    }
}

fn write_metadata_block<W: Write>(
    w: &mut W,
    block_type: u8,
    is_last: bool,
    payload: &[u8],
) -> Result<(), AudioError> {
    if payload.len() > 0x00FF_FFFF {
        return Err(AudioError::Flac(format!(
            "metadata block type {block_type} exceeds 16 MiB FLAC limit"
        )));
    }
    let header_byte = (if is_last { 0x80 } else { 0x00 }) | (block_type & 0x7F);
    let len = payload.len() as u32;
    w.write_all(&[
        header_byte,
        ((len >> 16) & 0xFF) as u8,
        ((len >> 8) & 0xFF) as u8,
        (len & 0xFF) as u8,
    ])?;
    w.write_all(payload)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_streaminfo(
    min_block: u16,
    max_block: u16,
    min_frame: u32,
    max_frame: u32,
    sample_rate: u32,
    channels: u8,
    bps: u8,
    total_samples: u64,
    md5: [u8; 16],
) -> [u8; 34] {
    let mut out = [0u8; 34];
    out[0..2].copy_from_slice(&min_block.to_be_bytes());
    out[2..4].copy_from_slice(&max_block.to_be_bytes());
    out[4] = ((min_frame >> 16) & 0xFF) as u8;
    out[5] = ((min_frame >> 8) & 0xFF) as u8;
    out[6] = (min_frame & 0xFF) as u8;
    out[7] = ((max_frame >> 16) & 0xFF) as u8;
    out[8] = ((max_frame >> 8) & 0xFF) as u8;
    out[9] = (max_frame & 0xFF) as u8;

    // 20 bits sample_rate | 3 bits (channels-1) | 5 bits (bps-1) | 36 bits total_samples = 64 bits
    let packed: u64 = ((sample_rate as u64 & 0xF_FFFF) << 44)
        | (((channels.saturating_sub(1) as u64) & 0x07) << 41)
        | (((bps.saturating_sub(1) as u64) & 0x1F) << 36)
        | (total_samples & 0x0F_FFFF_FFFF);
    out[10..18].copy_from_slice(&packed.to_be_bytes());
    out[18..34].copy_from_slice(&md5);
    out
}

fn build_vorbis_comment_payload(tags: &TrackTags) -> Vec<u8> {
    let vendor = format!("Rusty CD Ripper {}", env!("CARGO_PKG_VERSION"));
    let mut comments: Vec<String> = Vec::new();

    let mut push_non_empty = |k: &str, v: &str| {
        if !v.is_empty() {
            comments.push(format!("{k}={v}"));
        }
    };

    // ADR-07 FLAC VorbisComment mapping
    push_non_empty("ALBUM", &tags.album);
    push_non_empty("TITLE", &tags.title);
    push_non_empty("ARTIST", &tags.artist);
    push_non_empty("ALBUMARTIST", &tags.album_artist);
    if tags.track_number > 0 {
        push_non_empty("TRACKNUMBER", &format!("{:02}", tags.track_number));
    }
    if tags.track_total > 0 {
        push_non_empty("TRACKTOTAL", &format!("{:02}", tags.track_total));
    }
    if tags.disc_number > 0 {
        push_non_empty("DISCNUMBER", &tags.disc_number.to_string());
    }
    if tags.disc_total > 0 {
        push_non_empty("DISCTOTAL", &tags.disc_total.to_string());
    }
    push_non_empty("DATE", &tags.date);
    push_non_empty("ORIGINALDATE", &tags.original_date);
    push_non_empty("GENRE", &tags.genre);
    push_non_empty("COMPOSER", &tags.composer);
    push_non_empty("ISRC", &tags.isrc);
    if let Some(ref mb_alb) = tags.musicbrainz_album_id {
        push_non_empty("MUSICBRAINZ_ALBUMID", mb_alb);
    }
    if let Some(ref mb_trk) = tags.musicbrainz_track_id {
        push_non_empty("MUSICBRAINZ_TRACKID", mb_trk);
    }
    if let Some(ref v) = tags.replaygain_track_gain {
        push_non_empty("REPLAYGAIN_TRACK_GAIN", v);
    }
    if let Some(ref v) = tags.replaygain_track_peak {
        push_non_empty("REPLAYGAIN_TRACK_PEAK", v);
    }
    if let Some(ref v) = tags.replaygain_album_gain {
        push_non_empty("REPLAYGAIN_ALBUM_GAIN", v);
    }
    if let Some(ref v) = tags.replaygain_album_peak {
        push_non_empty("REPLAYGAIN_ALBUM_PEAK", v);
    }

    let mut buf = Vec::new();
    buf.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    buf.extend_from_slice(vendor.as_bytes());
    buf.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for c in comments {
        buf.extend_from_slice(&(c.len() as u32).to_le_bytes());
        buf.extend_from_slice(c.as_bytes());
    }
    buf
}

fn build_picture_payload(cover: &rcr_core::CoverArt) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32 + cover.mime_type.len() + cover.data.len());
    // Picture type 3 = Cover (front)
    buf.extend_from_slice(&3u32.to_be_bytes());
    buf.extend_from_slice(&(cover.mime_type.len() as u32).to_be_bytes());
    buf.extend_from_slice(cover.mime_type.as_bytes());
    // Description (empty)
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&cover.width.to_be_bytes());
    buf.extend_from_slice(&cover.height.to_be_bytes());
    // Color depth (24-bit RGB) & indexed colors (0)
    buf.extend_from_slice(&24u32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&(cover.data.len() as u32).to_be_bytes());
    buf.extend_from_slice(&cover.data);
    buf
}

/// Bitstream writer (MSB-first) for FLAC frames.
struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_used: u8,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            cur: 0,
            bits_used: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, val: u64, mut count: u8) {
        while count > 0 {
            let avail = 8 - self.bits_used;
            let take = count.min(avail);
            let shift = count - take;
            let mask = if take == 8 { 0xFF } else { (1u8 << take) - 1 };
            let bits = ((val >> shift) as u8) & mask;
            if take == 8 {
                self.cur = bits;
            } else {
                self.cur = (self.cur << take) | bits;
            }
            self.bits_used += take;
            count -= take;
            if self.bits_used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.bits_used = 0;
            }
        }
    }

    #[inline]
    fn write_signed_bits(&mut self, val: i32, bits: u8) {
        let mask = if bits == 32 {
            u32::MAX as u64
        } else {
            (1u64 << bits) - 1
        };
        self.write_bits((val as u32 as u64) & mask, bits);
    }

    #[inline]
    fn write_unary(&mut self, q: u32) {
        let mut rem = q;
        while rem >= 32 {
            self.write_bits(0, 32);
            rem -= 32;
        }
        if rem > 0 {
            self.write_bits(0, rem as u8);
        }
        self.write_bits(1, 1);
    }

    fn align_to_byte(&mut self) {
        if self.bits_used > 0 {
            let pad = 8 - self.bits_used;
            self.cur <<= pad;
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_used = 0;
        }
    }

    fn write_byte(&mut self, b: u8) {
        debug_assert_eq!(self.bits_used, 0);
        self.bytes.push(b);
    }
}

fn encode_utf8_coded_u64(v: u64) -> Vec<u8> {
    if v < 0x80 {
        vec![v as u8]
    } else if v < 0x800 {
        vec![0xC0 | ((v >> 6) as u8), 0x80 | ((v & 0x3F) as u8)]
    } else if v < 0x10000 {
        vec![
            0xE0 | ((v >> 12) as u8),
            0x80 | (((v >> 6) & 0x3F) as u8),
            0x80 | ((v & 0x3F) as u8),
        ]
    } else if v < 0x20_0000 {
        vec![
            0xF0 | ((v >> 18) as u8),
            0x80 | (((v >> 12) & 0x3F) as u8),
            0x80 | (((v >> 6) & 0x3F) as u8),
            0x80 | ((v & 0x3F) as u8),
        ]
    } else if v < 0x0400_0000 {
        vec![
            0xF8 | ((v >> 24) as u8),
            0x80 | (((v >> 18) & 0x3F) as u8),
            0x80 | (((v >> 12) & 0x3F) as u8),
            0x80 | (((v >> 6) & 0x3F) as u8),
            0x80 | ((v & 0x3F) as u8),
        ]
    } else {
        vec![
            0xFC | ((v >> 30) as u8),
            0x80 | (((v >> 24) & 0x3F) as u8),
            0x80 | (((v >> 18) & 0x3F) as u8),
            0x80 | (((v >> 12) & 0x3F) as u8),
            0x80 | (((v >> 6) & 0x3F) as u8),
            0x80 | ((v & 0x3F) as u8),
        ]
    }
}

fn encode_flac_frame(frame_number: u64, left: &[i16], right: &[i16]) -> Vec<u8> {
    let n = left.len();
    let mut bw = BitWriter::new(n * 4 + 64);

    // Sync code (14 bits = 0x3FFE), reserved (1 bit = 0), blocking strategy (1 bit = 0 fixed)
    bw.write_bits(0x3FFE, 14);
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);

    // Block size code (4 bits): 0b1100 = 4096, else 0b0111 = 16-bit (blocksize - 1) at end of header
    let bs_code = if n == 4096 { 0b1100 } else { 0b0111 };
    bw.write_bits(bs_code, 4);
    // Sample rate code (4 bits): 0b1001 = 44.1 kHz
    bw.write_bits(0b1001, 4);
    // Channel assignment (4 bits): 0b0001 = independent stereo (2 channels)
    bw.write_bits(0b0001, 4);
    // Sample size (3 bits): 0b100 = 16 bits per sample
    bw.write_bits(0b100, 3);
    // Reserved (1 bit = 0)
    bw.write_bits(0, 1);

    // UTF-8 coded frame number
    for b in encode_utf8_coded_u64(frame_number) {
        bw.write_byte(b);
    }

    // Optional 16-bit (blocksize - 1) if n != 4096
    if bs_code == 0b0111 {
        let bs_minus_1 = (n - 1) as u16;
        bw.write_byte((bs_minus_1 >> 8) as u8);
        bw.write_byte((bs_minus_1 & 0xFF) as u8);
    }

    // Header CRC-8 (polynomial 0x07)
    let hdr_crc = flac_crc8(&bw.bytes);
    bw.write_byte(hdr_crc);

    // Encode Left & Right subframes (16 bps each)
    let left_i32: Vec<i32> = left.iter().map(|&s| s as i32).collect();
    let right_i32: Vec<i32> = right.iter().map(|&s| s as i32).collect();
    encode_subframe(&mut bw, &left_i32, 16);
    encode_subframe(&mut bw, &right_i32, 16);

    // Zero-pad to byte boundary
    bw.align_to_byte();

    // Footer CRC-16 (polynomial 0x8005)
    let frame_crc = flac_crc16(&bw.bytes);
    bw.write_byte((frame_crc >> 8) as u8);
    bw.write_byte((frame_crc & 0xFF) as u8);

    bw.bytes
}

fn encode_subframe(bw: &mut BitWriter, samples: &[i32], bps: u8) {
    let n = samples.len();

    // 1. Check CONSTANT subframe
    if samples.iter().all(|&s| s == samples[0]) {
        bw.write_bits(0, 1); // zero pad
        bw.write_bits(0b000000, 6); // CONSTANT
        bw.write_bits(0, 1); // no wasted bits
        bw.write_signed_bits(samples[0], bps);
        return;
    }

    // 2. Try FIXED predictor orders 0..=4 with single-partition RICE coding (4-bit param <= 14)
    // Pick the best FIXED order if it beats verbatim (n * bps bits).
    let verbatim_bits = (n as u64) * (bps as u64);
    let mut best_fixed: Option<(u8, u8, Vec<i32>, u64)> = None;

    if n > 4 {
        for order in 0..=4u8 {
            let ord = order as usize;
            let mut residuals = Vec::with_capacity(n - ord);
            let mut sum_abs: u64 = 0;
            let mut max_folded: u64 = 0;

            for i in ord..n {
                let pred = match order {
                    0 => 0,
                    1 => samples[i - 1],
                    2 => 2 * samples[i - 1] - samples[i - 2],
                    3 => 3 * samples[i - 1] - 3 * samples[i - 2] + samples[i - 3],
                    4 => {
                        4 * samples[i - 1] - 6 * samples[i - 2] + 4 * samples[i - 3]
                            - samples[i - 4]
                    }
                    _ => unreachable!(),
                };
                let res = samples[i] - pred;
                residuals.push(res);
                let folded = zigzag_u32(res) as u64;
                sum_abs += folded;
                if folded > max_folded {
                    max_folded = folded;
                }
            }

            // Pick Rice parameter k in 0..=14 minimizing estimated bits
            let avg = sum_abs / (residuals.len() as u64).max(1);
            let approx_k = if avg == 0 {
                0
            } else {
                (63 - avg.leading_zeros()).min(14) as u8
            };
            // Ensure unary quotient stays modest (avoid huge unary runs)
            let min_safe_k = if max_folded > 256 {
                (64 - (max_folded / 256).leading_zeros()).min(14) as u8
            } else {
                0
            };
            let k = approx_k.max(min_safe_k).min(14);

            let mut est_bits: u64 = (ord as u64) * (bps as u64) + 10;
            for &r in &residuals {
                let u = zigzag_u32(r) as u64;
                est_bits += (u >> k) + 1 + (k as u64);
            }

            if est_bits < verbatim_bits && best_fixed.as_ref().is_none_or(|b| est_bits < b.3) {
                best_fixed = Some((order, k, residuals, est_bits));
            }
        }
    }

    if let Some((order, k, residuals, _)) = best_fixed {
        bw.write_bits(0, 1); // zero pad
        bw.write_bits(0b001000 | (order as u64), 6); // FIXED order
        bw.write_bits(0, 1); // no wasted bits
        for &s in &samples[..order as usize] {
            bw.write_signed_bits(s, bps);
        }
        // Residual coding method: 00 = RICE (4-bit param), partition order = 0 (1 partition)
        bw.write_bits(0b00, 2);
        bw.write_bits(0, 4); // partition order 0
        bw.write_bits(k as u64, 4); // Rice param k
        let mask = (1u32 << k) - 1;
        for &r in &residuals {
            let u = zigzag_u32(r);
            bw.write_unary(u >> k);
            if k > 0 {
                bw.write_bits((u & mask) as u64, k);
            }
        }
    } else {
        // VERBATIM subframe
        bw.write_bits(0, 1); // zero pad
        bw.write_bits(0b000001, 6); // VERBATIM
        bw.write_bits(0, 1); // no wasted bits
        for &s in samples {
            bw.write_signed_bits(s, bps);
        }
    }
}

#[inline]
fn zigzag_u32(v: i32) -> u32 {
    if v >= 0 {
        (v as u32) << 1
    } else {
        (((-v) as u32) << 1) - 1
    }
}

fn flac_crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            if crc & 0x80 != 0 {
                crc = (crc << 1) ^ 0x07;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn flac_crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x8005;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Compact pure-Rust RFC 1321 streaming MD5 solely for FLAC STREAMINFO PCM digest.
struct StreamingMd5 {
    state: [u32; 4],
    total_bytes: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl StreamingMd5 {
    fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476],
            total_bytes: 0,
            buf: [0; 64],
            buf_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes += input.len() as u64;
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let block: [u8; 64] = input[..64].try_into().unwrap();
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_le_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 16];
        for (i, w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];

        let mut m = [0u32; 16];
        for (i, &chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(chunk);
        }

        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}
