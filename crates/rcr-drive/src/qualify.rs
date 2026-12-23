//! Measures whether rereads come from the disc and whether audio stays aligned after a seek
//! (FR-03, ADR-03, ADR-04 §2). Only reads the disc.

use crate::extractor::ExtractionControl;
use chrono::Utc;
use rcr_core::{
    BYTES_PER_FRAME, BYTES_PER_SECTOR, CachePolicy, CapabilityState, Drive, DriveError,
    DriveProfile, Lba, ReadFlags, ReadRequest,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QualifyError {
    #[error("the drive test was cancelled")]
    Cancelled,
    /// Nothing was learned about the drive, so any saved evidence still stands.
    #[error("the drive could not be tested: {0}")]
    NotMeasured(String),
    #[error(transparent)]
    Drive(#[from] DriveError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveQualificationReport {
    pub drive_id: String,
    pub cache_eviction_proven: bool,
    pub accurate_stream_proven: bool,
    pub qualified_for_secure: bool,
    /// Random reads that came from the disc and matched a sequential read of the same audio.
    pub alignment_reads_matched: u32,
    pub notes: Vec<String>,
    pub updated_profile: DriveProfile,
}

/// Amounts of other audio, in sectors, tried in turn for clearing the cache.
const CACHE_BOUNDS: [u32; 5] = [64, 256, 1024, 2048, 4096];
/// The largest bound with its margin.
const MAX_FILLER: i32 = 6144;
/// Gap kept between test positions and the filler, so that read-ahead cannot reach them.
const READ_AHEAD: i32 = 2048;
/// Test positions, each far enough from the last to have its own unread neighbour.
const POSITIONS: i32 = 48;
const POSITION_SPACING: i32 = 256;
/// Distance back from a test position to audio that has not been read.
const UNREAD: i32 = 64;
const ALIGNMENT_READS: u32 = 100;
const REGIONS: i32 = 5;
const REGION_SECTORS: i32 = 520;

/// Test how a drive reads, using the disc in it, and record only what was measured.
///
/// Earlier claims in the drive's profile are ignored and replaced. The offset is left alone.
/// A drive is never recorded as having no cache: when rereads are not measurably faster than
/// first reads, a missing cache and a hidden one look the same.
pub fn qualify_drive_behaviour(
    drive: &mut dyn Drive,
    control: &ExtractionControl,
) -> Result<DriveQualificationReport, QualifyError> {
    let mut profile = drive.profile();
    profile.caps.accurate_stream = CapabilityState::Unknown;
    profile.caps.cache_policy = CachePolicy::Unknown;
    profile.cache_test_method = None;

    let snapshot = drive.inspect()?;
    let start = snapshot.layout.audio_start_lba.0;
    let end = snapshot.layout.audio_lead_out_lba.0;
    let max_read = profile.caps.max_sectors_per_read.max(1) as i32;
    let first = start + MAX_FILLER + READ_AHEAD;
    let last = end - MAX_FILLER - max_read;
    if last - first < POSITIONS * POSITION_SPACING {
        return Err(QualifyError::NotMeasured(
            "the disc is too short; use one with at least 7 minutes of audio".into(),
        ));
    }
    let mut test = Test {
        drive,
        control,
        generation: snapshot.media_generation,
        request_id: 960_000,
        max_read,
        start,
        next_position: last,
        spacing: (last - first) / POSITIONS,
    };
    let mut notes = Vec::new();
    let mut alignment_reads_matched = 0;

    // One sector and many take different times, so each size has its own threshold.
    test.read_span(start, 1024)?; // Let the drive spin up first.
    if let Some(one) = test.fresh_read_threshold(1, &mut notes)?
        && let Some(many) = test.fresh_read_threshold(max_read, &mut notes)?
    {
        let sizes = [(1, one), (max_read, many)];
        for bound in CACHE_BOUNDS {
            let margin = bound / 2;
            if test.clears_cache(bound, 2, sizes)?.is_some()
                && let Some([one_ms, many_ms]) = test.clears_cache(bound + margin, 4, sizes)?
            {
                profile.caps.cache_policy = CachePolicy::EvictionValidated {
                    cache_bound_sectors: bound,
                    margin_sectors: margin,
                };
                let method = format!(
                    "After reading {bound} + {margin} other sectors, the fastest rereads took {one_ms} ms (1 sector) and {many_ms} ms ({max_read} sectors), as slow as unread audio"
                );
                notes.push(method.clone());
                profile.cache_test_method = Some(method);
                break;
            }
        }
        if profile.cache_test_method.is_none() {
            notes.push("No amount of other audio reliably cleared the drive's cache".into());
        } else {
            alignment_reads_matched = test.aligned_reads(end, many, &mut notes)?;
            if alignment_reads_matched >= ALIGNMENT_READS {
                profile.caps.accurate_stream = CapabilityState::Tested;
            }
        }
    }

    notes.extend(profile.qualification_gaps());
    profile.evidence_date_utc = Some(Utc::now());
    profile.engine_version = env!("CARGO_PKG_VERSION").into();
    Ok(DriveQualificationReport {
        drive_id: drive.id().to_string(),
        cache_eviction_proven: profile.caps.cache_policy.supports_independent_reread(),
        accurate_stream_proven: profile.caps.accurate_stream == CapabilityState::Tested,
        qualified_for_secure: profile.qualified_for_secure(),
        alignment_reads_matched,
        notes,
        updated_profile: profile,
    })
}

struct Test<'a> {
    drive: &'a mut dyn Drive,
    control: &'a ExtractionControl,
    generation: u64,
    request_id: u64,
    max_read: i32,
    start: i32,
    next_position: i32,
    spacing: i32,
}

impl Test<'_> {
    fn read(&mut self, lba: i32, count: i32) -> Result<(Vec<u8>, u64), QualifyError> {
        if self.control.is_cancelled() {
            return Err(QualifyError::Cancelled);
        }
        self.request_id += 1;
        let obs = match self.drive.read_once(ReadRequest {
            request_id: self.request_id,
            start_lba: Lba(lba),
            sector_count: count as u32,
            expected_generation: self.generation,
            deadline_ms: 10_000,
            flags: ReadFlags::default(),
        }) {
            Ok(obs) => obs,
            Err(
                e @ (DriveError::Uncorrectable { .. }
                | DriveError::ShortTransfer { .. }
                | DriveError::Timeout(_)),
            ) => {
                return Err(QualifyError::NotMeasured(format!("{e}; try a clean disc")));
            }
            Err(e) => return Err(e.into()),
        };
        if obs.data.len() != count as usize * BYTES_PER_SECTOR {
            return Err(QualifyError::NotMeasured(format!(
                "incomplete read at sector {lba}; try a clean disc"
            )));
        }
        if obs.provenance.hidden_retries_possible {
            return Err(QualifyError::NotMeasured(
                "the system may repeat reads by itself, which hides the drive's behaviour".into(),
            ));
        }
        Ok((obs.data, obs.elapsed_ms))
    }

    fn read_span(&mut self, lba: i32, sectors: i32) -> Result<Vec<u8>, QualifyError> {
        let mut data = Vec::with_capacity(sectors as usize * BYTES_PER_SECTOR);
        for at in (lba..lba + sectors).step_by(self.max_read as usize) {
            data.extend(self.read(at, self.max_read.min(lba + sectors - at))?.0);
        }
        Ok(data)
    }

    /// Positions run backwards, so the audio before each one has never been read.
    fn position(&mut self) -> i32 {
        let position = self.next_position;
        self.next_position -= self.spacing;
        position
    }

    /// The time that separates cached reads from reads of the disc, if the two are distinct.
    fn fresh_read_threshold(
        &mut self,
        count: i32,
        notes: &mut Vec<String>,
    ) -> Result<Option<u64>, QualifyError> {
        let (mut fresh, mut cached) = (Vec::new(), Vec::new());
        for _ in 0..8 {
            let at = self.position();
            self.read(at, count)?;
            fresh.push(self.read(at - UNREAD, count)?.1);
            cached.push(self.read(at - UNREAD, count)?.1);
        }
        fresh.sort_unstable();
        cached.sort_unstable();
        let (fresh, cached) = (fresh[0], cached[cached.len() / 2]);
        notes.push(format!(
            "Sectors read at once: {count}. First reads took at least {fresh} ms and immediate rereads typically {cached} ms"
        ));
        if fresh < cached * 2 + 2 {
            notes.push(
                "Rereads were not clearly faster, so cached reads cannot be recognised".into(),
            );
            return Ok(None);
        }
        Ok(Some((fresh + cached).div_ceil(2)))
    }

    /// Whether reading `filler` other sectors always makes the drive read a sector from the
    /// disc again. Returns the fastest reread of each size if so. Rips clear the cache in the
    /// same way: with the start of the disc, repeatedly for one sector, or with the audio after
    /// a track at the start.
    fn clears_cache(
        &mut self,
        filler: u32,
        rounds: u32,
        sizes: [(i32, u64); 2],
    ) -> Result<Option<[u64; 2]>, QualifyError> {
        let mut fastest = [u64::MAX; 2];
        for round in 0..rounds * 2 {
            let size = (round % 4 / 2) as usize;
            let (count, threshold_ms) = sizes[size];
            let at = self.position();
            let filler_at = if round % 2 == 0 {
                self.start
            } else {
                at + count
            };
            self.read(at, count)?;
            // The last read is of unread audio, to show that the threshold still holds.
            for target in [at, at, at - UNREAD] {
                self.read_span(filler_at, filler as i32)?;
                let elapsed_ms = self.read(target, count)?.1;
                if elapsed_ms < threshold_ms {
                    return Ok(None);
                }
                if target == at {
                    fastest[size] = fastest[size].min(elapsed_ms);
                }
            }
        }
        Ok(Some(fastest))
    }

    /// Count random reads that came from the disc and matched a sequential read.
    fn aligned_reads(
        &mut self,
        end: i32,
        threshold_ms: u64,
        notes: &mut Vec<String>,
    ) -> Result<u32, QualifyError> {
        let step = (end - self.start - REGION_SECTORS) / (REGIONS - 1);
        let mut regions = Vec::new();
        for i in 0..REGIONS {
            let at = self.start + i * step;
            regions.push((at, self.read_span(at, REGION_SECTORS)?));
        }
        let mut matched = 0;
        let mut seed = 0x2545_F491_u32;
        let mut random = |limit: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % limit as u32) as i32
        };
        for _ in 0..ALIGNMENT_READS * 4 {
            if matched == ALIGNMENT_READS {
                break;
            }
            let (region_at, expected) = &regions[random(REGIONS) as usize];
            let count = 1 + random(self.max_read);
            let offset = 2 + random(REGION_SECTORS - self.max_read - 4);
            let from = offset as usize * BYTES_PER_SECTOR;
            // Silence or repeating audio looks the same wherever it is read from.
            if shifts(expected, from, &expected[from..][..BYTES_PER_SECTOR]).len() != 1 {
                continue;
            }
            let (data, elapsed_ms) = self.read(region_at + offset, count)?;
            if data != expected[from..][..data.len()] {
                let found = shifts(expected, from, &data[..BYTES_PER_SECTOR]);
                let Some(shift) = found.first().filter(|&&s| found.len() == 1 && s != 0) else {
                    return Err(QualifyError::NotMeasured(format!(
                        "sector {} read differently the second time; try a clean disc",
                        region_at + offset
                    )));
                };
                notes.push(format!(
                    "Audio moved by {shift} frames after a seek, so reads cannot be compared"
                ));
                return Ok(0);
            }
            matched += u32::from(elapsed_ms >= threshold_ms);
        }
        notes.push(format!(
            "{matched} random reads from the disc matched a sequential read ({ALIGNMENT_READS} needed) and none differed"
        ));
        Ok(matched)
    }
}

/// Every distance in frames, up to two sectors, at which `sector` occurs in `audio` around `from`.
fn shifts(audio: &[u8], from: usize, sector: &[u8]) -> Vec<i64> {
    let reach = 2 * BYTES_PER_SECTOR;
    (from - reach..=from + reach)
        .step_by(BYTES_PER_FRAME)
        .filter(|&at| audio.get(at..at + sector.len()) == Some(sector))
        .map(|at| (at as i64 - from as i64) / BYTES_PER_FRAME as i64)
        .collect()
}
