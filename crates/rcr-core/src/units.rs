use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const BYTES_PER_SECTOR: usize = 2352;
pub const FRAMES_PER_SECTOR: usize = 588;
pub const BYTES_PER_FRAME: usize = 4;
pub const SECTORS_PER_SECOND: u32 = 75;
pub const FRAMES_PER_SECOND: u32 = 44_100;
pub const SAMPLE_RATE_HZ: u32 = 44_100;
pub const CHANNELS: u16 = 2;
pub const BITS_PER_SAMPLE: u16 = 16;
pub const MSF_PREGAP_OFFSET: i32 = 150;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UnitError {
    #[error("invalid track number {0}: must be in 1..=99")]
    InvalidTrackNumber(u8),
    #[error("arithmetic overflow in {0}")]
    Overflow(&'static str),
    #[error("negative MSF sector conversion from LBA {0}")]
    NegativeMsf(i32),
    #[error("invalid interval [{start}, {end})")]
    InvalidInterval { start: i64, end: i64 },
    #[error("byte length {0} is not a multiple of canonical stereo frame size (4 bytes)")]
    UnalignedFrameBytes(usize),
    #[error("byte length {0} is not a multiple of CD audio sector size (2352 bytes)")]
    UnalignedSectorBytes(usize),
}

/// Signed Logical Block Address (sector index; may be negative when overreading lead-in).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Lba(pub i32);

impl Lba {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: i32) -> Self {
        Self(value)
    }

    pub const fn as_i32(self) -> i32 {
        self.0
    }

    pub fn checked_add(self, sectors: i32) -> Result<Self, UnitError> {
        self.0
            .checked_add(sectors)
            .map(Self)
            .ok_or(UnitError::Overflow("Lba::checked_add"))
    }

    pub fn checked_sub(self, sectors: i32) -> Result<Self, UnitError> {
        self.0
            .checked_sub(sectors)
            .map(Self)
            .ok_or(UnitError::Overflow("Lba::checked_sub"))
    }

    pub fn to_msf_sectors(self) -> Result<MsfSectors, UnitError> {
        let val = self
            .0
            .checked_add(MSF_PREGAP_OFFSET)
            .ok_or(UnitError::Overflow("Lba::to_msf_sectors"))?;
        if val < 0 {
            return Err(UnitError::NegativeMsf(self.0));
        }
        Ok(MsfSectors(val as u32))
    }

    pub fn to_frame_index(self) -> Result<FrameIndex, UnitError> {
        let f = (self.0 as i64)
            .checked_mul(FRAMES_PER_SECTOR as i64)
            .ok_or(UnitError::Overflow("Lba::to_frame_index"))?;
        Ok(FrameIndex(f))
    }
}

/// Absolute MSF sector count (= LBA + 150 for ordinary audio discs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MsfSectors(pub u32);

impl MsfSectors {
    pub fn to_lba(self) -> Result<Lba, UnitError> {
        let v = i32::try_from(self.0).map_err(|_| UnitError::Overflow("MsfSectors::to_lba"))?;
        v.checked_sub(MSF_PREGAP_OFFSET)
            .map(Lba)
            .ok_or(UnitError::Overflow("MsfSectors::to_lba"))
    }

    /// Format as MM:SS:FF (75 sectors per second).
    pub fn format_msf(self) -> String {
        let total_seconds = self.0 / SECTORS_PER_SECOND;
        let frames = self.0 % SECTORS_PER_SECOND;
        let minutes = total_seconds / 60;
        let seconds = total_seconds % 60;
        format!("{minutes:02}:{seconds:02}:{frames:02}")
    }
}

/// Signed stereo sample frame index (1 frame = 1 left + 1 right 16-bit sample = 4 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FrameIndex(pub i64);

impl FrameIndex {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    pub const fn as_i64(self) -> i64 {
        self.0
    }

    pub fn checked_add(self, delta: i64) -> Result<Self, UnitError> {
        self.0
            .checked_add(delta)
            .map(Self)
            .ok_or(UnitError::Overflow("FrameIndex::checked_add"))
    }

    pub fn checked_sub(self, delta: i64) -> Result<Self, UnitError> {
        self.0
            .checked_sub(delta)
            .map(Self)
            .ok_or(UnitError::Overflow("FrameIndex::checked_sub"))
    }

    /// Euclidean floor division by 588 frames/sector.
    pub fn floor_lba(self) -> Result<Lba, UnitError> {
        let q = self.0.div_euclid(FRAMES_PER_SECTOR as i64);
        i32::try_from(q)
            .map(Lba)
            .map_err(|_| UnitError::Overflow("FrameIndex::floor_lba"))
    }

    /// Euclidean ceil division by 588 frames/sector.
    pub fn ceil_lba(self) -> Result<Lba, UnitError> {
        let denom = FRAMES_PER_SECTOR as i64;
        let q = self.0.div_euclid(denom);
        let r = self.0.rem_euclid(denom);
        let ceil = if r == 0 {
            q
        } else {
            q.checked_add(1)
                .ok_or(UnitError::Overflow("FrameIndex::ceil_lba"))?
        };
        i32::try_from(ceil)
            .map(Lba)
            .map_err(|_| UnitError::Overflow("FrameIndex::ceil_lba"))
    }
}

/// Non-negative byte count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ByteCount(pub u64);

impl ByteCount {
    pub fn from_frames(frames: u64) -> Result<Self, UnitError> {
        frames
            .checked_mul(BYTES_PER_FRAME as u64)
            .map(Self)
            .ok_or(UnitError::Overflow("ByteCount::from_frames"))
    }

    pub fn from_sectors(sectors: u64) -> Result<Self, UnitError> {
        sectors
            .checked_mul(BYTES_PER_SECTOR as u64)
            .map(Self)
            .ok_or(UnitError::Overflow("ByteCount::from_sectors"))
    }
}

/// Physical Red Book track number (1..=99).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct TrackNumber(u8);

impl TrackNumber {
    pub fn new(number: u8) -> Result<Self, UnitError> {
        if (1..=99).contains(&number) {
            Ok(Self(number))
        } else {
            Err(UnitError::InvalidTrackNumber(number))
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for TrackNumber {
    type Error = UnitError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<TrackNumber> for u8 {
    fn from(value: TrackNumber) -> Self {
        value.0
    }
}

/// Planned raw sector read range and exact frame trim for offset correction k (ADR-02).
///
/// Output frame `i` uses raw frame `i + k`.
/// For interval `[a, b)`, we read sectors `[floor((a+k)/588), ceil((b+k)/588))`
/// and then slice starting at `(a+k) - raw_start_lba * 588` for `(b - a)` frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffsetReadPlan {
    pub raw_start_lba: Lba,
    pub raw_end_lba_exclusive: Lba,
    pub trim_leading_frames: usize,
    pub output_frames: usize,
}

impl OffsetReadPlan {
    pub fn sector_count(&self) -> u32 {
        (self.raw_end_lba_exclusive.0 - self.raw_start_lba.0) as u32
    }
}

pub fn plan_offset_read(
    output_start: FrameIndex,
    output_end_exclusive: FrameIndex,
    offset_frames_k: i32,
) -> Result<OffsetReadPlan, UnitError> {
    if output_end_exclusive < output_start {
        return Err(UnitError::InvalidInterval {
            start: output_start.0,
            end: output_end_exclusive.0,
        });
    }
    let output_len_i64 = output_end_exclusive
        .0
        .checked_sub(output_start.0)
        .ok_or(UnitError::Overflow("plan_offset_read len"))?;
    let output_frames =
        usize::try_from(output_len_i64).map_err(|_| UnitError::Overflow("output_frames"))?;

    if output_frames == 0 {
        let raw_start_lba = output_start
            .checked_add(offset_frames_k as i64)?
            .floor_lba()?;
        return Ok(OffsetReadPlan {
            raw_start_lba,
            raw_end_lba_exclusive: raw_start_lba,
            trim_leading_frames: 0,
            output_frames: 0,
        });
    }

    let raw_start_frame = output_start.checked_add(offset_frames_k as i64)?;
    let raw_end_frame = output_end_exclusive.checked_add(offset_frames_k as i64)?;
    let raw_start_lba = raw_start_frame.floor_lba()?;
    let raw_end_lba_exclusive = raw_end_frame.ceil_lba()?;

    let raw_base_frame = raw_start_lba.to_frame_index()?;
    let trim = raw_start_frame
        .0
        .checked_sub(raw_base_frame.0)
        .ok_or(UnitError::Overflow("trim_leading_frames"))?;
    let trim_leading_frames =
        usize::try_from(trim).map_err(|_| UnitError::Overflow("trim_leading_frames"))?;

    Ok(OffsetReadPlan {
        raw_start_lba,
        raw_end_lba_exclusive,
        trim_leading_frames,
        output_frames,
    })
}

/// Extract exact corrected stereo PCM bytes from raw sector bytes according to an `OffsetReadPlan`.
pub fn trim_raw_sector_bytes<'a>(
    raw_bytes: &'a [u8],
    plan: &OffsetReadPlan,
) -> Result<&'a [u8], UnitError> {
    let expected_raw_bytes = (plan.sector_count() as usize)
        .checked_mul(BYTES_PER_SECTOR)
        .ok_or(UnitError::Overflow("expected_raw_bytes"))?;
    if raw_bytes.len() != expected_raw_bytes {
        return Err(UnitError::UnalignedSectorBytes(raw_bytes.len()));
    }
    let byte_start = plan
        .trim_leading_frames
        .checked_mul(BYTES_PER_FRAME)
        .ok_or(UnitError::Overflow("byte_start"))?;
    let byte_len = plan
        .output_frames
        .checked_mul(BYTES_PER_FRAME)
        .ok_or(UnitError::Overflow("byte_len"))?;
    let byte_end = byte_start
        .checked_add(byte_len)
        .ok_or(UnitError::Overflow("byte_end"))?;
    raw_bytes
        .get(byte_start..byte_end)
        .ok_or(UnitError::Overflow("slice out of bounds"))
}

/// Convert stereo frames `[left, right]` into canonical interleaved 16-bit little-endian PCM bytes.
pub fn frames_to_le_bytes(frames: &[[i16; 2]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frames.len() * BYTES_PER_FRAME);
    for &[l, r] in frames {
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
    out
}

/// Parse canonical interleaved 16-bit little-endian PCM bytes into stereo frames `[left, right]`.
pub fn le_bytes_to_frames(bytes: &[u8]) -> Result<Vec<[i16; 2]>, UnitError> {
    if !bytes.len().is_multiple_of(BYTES_PER_FRAME) {
        return Err(UnitError::UnalignedFrameBytes(bytes.len()));
    }
    let mut frames = Vec::with_capacity(bytes.len() / BYTES_PER_FRAME);
    for &chunk in bytes.as_chunks::<BYTES_PER_FRAME>().0 {
        let l = i16::from_le_bytes([chunk[0], chunk[1]]);
        let r = i16::from_le_bytes([chunk[2], chunk[3]]);
        frames.push([l, r]);
    }
    Ok(frames)
}

/// Format a frame offset relative to track start as `MM:SS.mmm`.
pub fn format_track_time(frame_offset: u64) -> String {
    let total_millis = (frame_offset * 1000) / (FRAMES_PER_SECOND as u64);
    let millis = total_millis % 1000;
    let total_secs = total_millis / 1000;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("{mins:02}:{secs:02}.{millis:03}")
}

/// Format a sector offset relative to a file start as CUE `MM:SS:FF` (never adding 150).
pub fn format_cue_msf(relative_sectors: u32) -> String {
    let total_secs = relative_sectors / SECTORS_PER_SECOND;
    let frames = relative_sectors % SECTORS_PER_SECOND;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}:{frames:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn track_number_bounds() {
        assert!(TrackNumber::new(0).is_err());
        assert_eq!(TrackNumber::new(1).unwrap().get(), 1);
        assert_eq!(TrackNumber::new(99).unwrap().get(), 99);
        assert!(TrackNumber::new(100).is_err());
    }

    #[test]
    fn lba_msf_roundtrip() {
        assert_eq!(Lba(0).to_msf_sectors().unwrap(), MsfSectors(150));
        assert_eq!(MsfSectors(150).to_lba().unwrap(), Lba(0));
        assert_eq!(MsfSectors(150).format_msf(), "00:02:00");
        assert!(Lba(-151).to_msf_sectors().is_err());
        assert_eq!(format_cue_msf(0), "00:00:00");
        assert_eq!(format_cue_msf(450), "00:06:00");
    }

    #[test]
    fn positive_and_negative_offset_planning_matches_adr02() {
        // Positive +6 frames on [0, 588) requests raw [6, 594) -> sectors [0, 2)
        let p = plan_offset_read(FrameIndex(0), FrameIndex(588), 6).unwrap();
        assert_eq!(p.raw_start_lba, Lba(0));
        assert_eq!(p.raw_end_lba_exclusive, Lba(2));
        assert_eq!(p.trim_leading_frames, 6);
        assert_eq!(p.output_frames, 588);

        // Negative -6 frames on [0, 588) requests raw [-6, 582) -> sectors [-1, 1)
        let n = plan_offset_read(FrameIndex(0), FrameIndex(588), -6).unwrap();
        assert_eq!(n.raw_start_lba, Lba(-1));
        assert_eq!(n.raw_end_lba_exclusive, Lba(1));
        assert_eq!(n.trim_leading_frames, 582);
        assert_eq!(n.output_frames, 588);

        // Exact sector boundary -588 on [0, 588) -> raw [-588, 0) -> sectors [-1, 0)
        let exact_neg = plan_offset_read(FrameIndex(0), FrameIndex(588), -588).unwrap();
        assert_eq!(exact_neg.raw_start_lba, Lba(-1));
        assert_eq!(exact_neg.raw_end_lba_exclusive, Lba(0));
        assert_eq!(exact_neg.trim_leading_frames, 0);

        // -589 on [0, 588) -> raw [-589, -1) -> sectors [-2, 0)
        let neg_589 = plan_offset_read(FrameIndex(0), FrameIndex(588), -589).unwrap();
        assert_eq!(neg_589.raw_start_lba, Lba(-2));
        assert_eq!(neg_589.raw_end_lba_exclusive, Lba(0));
        assert_eq!(neg_589.trim_leading_frames, 587);
    }

    #[test]
    fn canonical_le_byte_order_asymmetric_signal() {
        let frames = [[0x0102_i16, -0x0304_i16]];
        let bytes = frames_to_le_bytes(&frames);
        assert_eq!(bytes, vec![0x02, 0x01, 0xFC, 0xFC]);
        assert_eq!(le_bytes_to_frames(&bytes).unwrap(), frames);
        assert!(le_bytes_to_frames(&[1, 2, 3]).is_err());
    }

    proptest! {
        #[test]
        fn offset_plan_always_covers_exact_shifted_range(
            start_lba in 0i32..10_000,
            sectors in 1i32..100,
            offset in -2000i32..2000,
        ) {
            let a = FrameIndex((start_lba as i64) * 588);
            let b = FrameIndex(((start_lba + sectors) as i64) * 588);
            let plan = plan_offset_read(a, b, offset).unwrap();
            let raw_begin = plan.raw_start_lba.to_frame_index().unwrap().0 + plan.trim_leading_frames as i64;
            let raw_end = raw_begin + plan.output_frames as i64;
            prop_assert_eq!(raw_begin, a.0 + offset as i64);
            prop_assert_eq!(raw_end, b.0 + offset as i64);
            prop_assert!(plan.trim_leading_frames < FRAMES_PER_SECTOR);
            prop_assert!(raw_end <= plan.raw_end_lba_exclusive.to_frame_index().unwrap().0);
        }
    }
}
