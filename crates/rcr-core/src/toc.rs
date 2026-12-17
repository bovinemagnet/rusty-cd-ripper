use crate::units::{FRAMES_PER_SECTOR, FrameIndex, Lba, TrackNumber, UnitError, plan_offset_read};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TocError {
    #[error("TOC has no tracks")]
    EmptyToc,
    #[error("disc contains no audio tracks (data-only disc cannot be ripped)")]
    DataOnlyDisc,
    #[error("track {0} uses unsupported four-channel audio layout")]
    UnsupportedFourChannel(u8),
    #[error("duplicate physical track number {0}")]
    DuplicateTrackNumber(u8),
    #[error("track numbers must be strictly increasing (found {prev} then {next})")]
    NonIncreasingTrackNumbers { prev: u8, next: u8 },
    #[error("track {track} start LBA {start} is not strictly greater than previous start {prev}")]
    NonIncreasingLba { track: u8, prev: i32, start: i32 },
    #[error("track {track} start LBA {start} is negative or exceeds lead-out {lead_out}")]
    TrackOutOfRange {
        track: u8,
        start: i32,
        lead_out: i32,
    },
    #[error("lead-out LBA {0} must be positive")]
    InvalidLeadOut(i32),
    #[error(
        "ambiguous multi-session / CD-Extra boundary before data track {data_track}: explicit audio session lead-out is required"
    )]
    AmbiguousDataSessionBoundary { data_track: u8 },
    #[error(
        "audio session lead-out {audio_lead_out} conflicts with data track {data_track} start {data_start} or last audio track start {last_audio_start}"
    )]
    InvalidAudioSessionBoundary {
        audio_lead_out: i32,
        data_track: u8,
        data_start: i32,
        last_audio_start: i32,
    },
    #[error("interleaved data track {0} before audio track is unsupported")]
    UnsupportedInterleavedDataTrack(u8),
    #[error(transparent)]
    Unit(#[from] UnitError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Audio,
    Data,
}

/// Preserves distinction between unknown and explicitly false (ADR-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriState {
    #[default]
    Unknown,
    True,
    False,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioFlags {
    pub pre_emphasis: TriState,
    pub four_channel: TriState,
    pub copy_permitted: TriState,
    pub provenance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawTocTrack {
    pub number: TrackNumber,
    pub start_lba: Lba,
    pub kind: TrackKind,
    #[serde(default)]
    pub session: u8,
    #[serde(default)]
    pub flags: AudioFlags,
    #[serde(default)]
    pub isrc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawToc {
    pub first_track: TrackNumber,
    pub last_track: TrackNumber,
    pub lead_out_lba: Lba,
    /// Explicitly determined end of the audio session for CD-Extra / multi-session discs.
    /// If a trailing data track exists and this is None, layout validation refuses the ambiguous boundary (FR-02).
    #[serde(default)]
    pub audio_session_lead_out_lba: Option<Lba>,
    pub tracks: Vec<RawTocTrack>,
    #[serde(default)]
    pub media_catalog_number: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackLayout {
    pub number: TrackNumber,
    pub start_lba: Lba,
    pub end_lba_exclusive: Lba,
    pub frames: u64,
    pub flags: AudioFlags,
    pub isrc: Option<String>,
    pub is_first_audio: bool,
    pub is_last_audio: bool,
}

impl AudioTrackLayout {
    pub fn sector_count(&self) -> u32 {
        (self.end_lba_exclusive.0 - self.start_lba.0) as u32
    }

    pub fn start_frame(&self) -> FrameIndex {
        FrameIndex((self.start_lba.0 as i64) * (FRAMES_PER_SECTOR as i64))
    }

    pub fn end_frame_exclusive(&self) -> FrameIndex {
        FrameIndex((self.end_lba_exclusive.0 as i64) * (FRAMES_PER_SECTOR as i64))
    }
}

/// Permitted physical audio boundaries on the disc for guard reads and offset overreads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardAvailability {
    pub lead_in_readable: bool,
    pub lead_out_readable: bool,
    /// Minimum readable raw LBA when lead_in_readable is true (e.g. -150).
    pub min_lead_in_lba: Lba,
    /// Extra readable sectors past audio_lead_out when lead_out_readable is true and no data session follows.
    pub max_lead_out_overread_sectors: u32,
}

impl Default for GuardAvailability {
    fn default() -> Self {
        Self {
            lead_in_readable: false,
            lead_out_readable: false,
            min_lead_in_lba: Lba(0),
            max_lead_out_overread_sectors: 0,
        }
    }
}

/// Edge accessibility verdict for a track under a given offset correction (FR-07).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeCheck {
    pub raw_start_lba: Lba,
    pub raw_end_lba_exclusive: Lba,
    pub min_permitted_lba: Lba,
    pub max_permitted_lba_exclusive: Lba,
    pub missing_leading_frames: usize,
    pub missing_trailing_frames: usize,
}

impl EdgeCheck {
    pub fn is_fully_accessible(&self) -> bool {
        self.missing_leading_frames == 0 && self.missing_trailing_frames == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscLayout {
    pub raw_toc: RawToc,
    pub audio_tracks: Vec<AudioTrackLayout>,
    pub audio_start_lba: Lba,
    pub audio_lead_out_lba: Lba,
    pub has_trailing_data_session: bool,
    pub possible_hidden_track_one_audio: bool,
    pub toc_fingerprint: String,
}

impl DiscLayout {
    pub fn from_raw_toc(raw_toc: RawToc) -> Result<Self, TocError> {
        if raw_toc.tracks.is_empty() {
            return Err(TocError::EmptyToc);
        }
        if raw_toc.lead_out_lba.0 <= 0 {
            return Err(TocError::InvalidLeadOut(raw_toc.lead_out_lba.0));
        }

        let mut seen_numbers = BTreeSet::new();
        let mut prev_num: Option<u8> = None;
        let mut prev_lba: Option<i32> = None;

        for t in &raw_toc.tracks {
            let num = t.number.get();
            if !seen_numbers.insert(num) {
                return Err(TocError::DuplicateTrackNumber(num));
            }
            if let Some(p) = prev_num
                && num <= p
            {
                return Err(TocError::NonIncreasingTrackNumbers { prev: p, next: num });
            }
            if t.start_lba.0 < 0 || t.start_lba.0 >= raw_toc.lead_out_lba.0 {
                return Err(TocError::TrackOutOfRange {
                    track: num,
                    start: t.start_lba.0,
                    lead_out: raw_toc.lead_out_lba.0,
                });
            }
            if let Some(pl) = prev_lba
                && t.start_lba.0 <= pl
            {
                return Err(TocError::NonIncreasingLba {
                    track: num,
                    prev: pl,
                    start: t.start_lba.0,
                });
            }
            if t.kind == TrackKind::Audio && t.flags.four_channel == TriState::True {
                return Err(TocError::UnsupportedFourChannel(num));
            }
            prev_num = Some(num);
            prev_lba = Some(t.start_lba.0);
        }

        // Partition leading audio tracks and optional trailing data tracks.
        let mut audio_raw: Vec<&RawTocTrack> = Vec::new();
        let mut first_data: Option<&RawTocTrack> = None;
        for t in &raw_toc.tracks {
            match t.kind {
                TrackKind::Audio => {
                    if let Some(d) = first_data {
                        return Err(TocError::UnsupportedInterleavedDataTrack(d.number.get()));
                    }
                    audio_raw.push(t);
                }
                TrackKind::Data => {
                    if first_data.is_none() {
                        first_data = Some(t);
                    }
                }
            }
        }

        if audio_raw.is_empty() {
            return Err(TocError::DataOnlyDisc);
        }

        let last_audio = *audio_raw.last().expect("non-empty audio_raw");
        let (audio_lead_out_lba, has_trailing_data_session) = if let Some(data_track) = first_data {
            // FR-02 & ADR-02: Never read a data sector as audio; refuse ambiguous CD-Extra boundaries.
            let audio_end = raw_toc.audio_session_lead_out_lba.ok_or(
                TocError::AmbiguousDataSessionBoundary {
                    data_track: data_track.number.get(),
                },
            )?;
            if audio_end.0 <= last_audio.start_lba.0 || audio_end.0 > data_track.start_lba.0 {
                return Err(TocError::InvalidAudioSessionBoundary {
                    audio_lead_out: audio_end.0,
                    data_track: data_track.number.get(),
                    data_start: data_track.start_lba.0,
                    last_audio_start: last_audio.start_lba.0,
                });
            }
            (audio_end, true)
        } else {
            let audio_end = raw_toc
                .audio_session_lead_out_lba
                .unwrap_or(raw_toc.lead_out_lba);
            if audio_end.0 <= last_audio.start_lba.0 || audio_end.0 > raw_toc.lead_out_lba.0 {
                return Err(TocError::InvalidLeadOut(audio_end.0));
            }
            (audio_end, false)
        };

        let audio_count = audio_raw.len();
        let mut audio_tracks = Vec::with_capacity(audio_count);
        for (idx, t) in audio_raw.iter().enumerate() {
            let end_lba = if idx + 1 < audio_count {
                audio_raw[idx + 1].start_lba
            } else {
                audio_lead_out_lba
            };
            let sectors = (end_lba.0 - t.start_lba.0) as u64;
            let frames = sectors
                .checked_mul(FRAMES_PER_SECTOR as u64)
                .ok_or(UnitError::Overflow("track frames"))?;
            audio_tracks.push(AudioTrackLayout {
                number: t.number,
                start_lba: t.start_lba,
                end_lba_exclusive: end_lba,
                frames,
                flags: t.flags.clone(),
                isrc: t.isrc.clone(),
                is_first_audio: idx == 0,
                is_last_audio: idx + 1 == audio_count,
            });
        }

        let audio_start_lba = audio_tracks[0].start_lba;
        // FR-07: Track 1 starting after LBA 0 indicates possible hidden track one audio (HTOA).
        let possible_hidden_track_one_audio = audio_start_lba.0 > 0;
        let toc_fingerprint = compute_toc_fingerprint(&raw_toc, audio_lead_out_lba);

        Ok(Self {
            raw_toc,
            audio_tracks,
            audio_start_lba,
            audio_lead_out_lba,
            has_trailing_data_session,
            possible_hidden_track_one_audio,
            toc_fingerprint,
        })
    }

    pub fn track(&self, number: TrackNumber) -> Option<&AudioTrackLayout> {
        self.audio_tracks.iter().find(|t| t.number == number)
    }

    /// Permitted readable raw LBA range `[min_lba, max_lba_exclusive)` respecting data boundaries and guard capabilities.
    /// Adjacent audio is valid guard material; never crosses into data or unsupported lead-in/out (ADR-02).
    pub fn permitted_raw_lba_bounds(&self, guards: GuardAvailability) -> (Lba, Lba) {
        let min_lba = if guards.lead_in_readable {
            Lba(guards.min_lead_in_lba.0.min(self.audio_start_lba.0))
        } else {
            self.audio_start_lba
        };

        let max_lba_exclusive = if guards.lead_out_readable && !self.has_trailing_data_session {
            Lba(self
                .audio_lead_out_lba
                .0
                .saturating_add(guards.max_lead_out_overread_sectors as i32))
        } else {
            self.audio_lead_out_lba
        };

        (min_lba, max_lba_exclusive)
    }

    /// Check whether all required raw frames for a track under offset `k` are accessible without padding (FR-07).
    pub fn check_track_edges(
        &self,
        track: &AudioTrackLayout,
        offset_frames_k: i32,
        guards: GuardAvailability,
    ) -> Result<EdgeCheck, UnitError> {
        let plan = plan_offset_read(
            track.start_frame(),
            track.end_frame_exclusive(),
            offset_frames_k,
        )?;
        let (min_permitted_lba, max_permitted_lba_exclusive) =
            self.permitted_raw_lba_bounds(guards);

        let min_permitted_frame = min_permitted_lba.to_frame_index()?.0;
        let max_permitted_frame = max_permitted_lba_exclusive.to_frame_index()?.0;
        let required_start_frame = track.start_frame().0 + offset_frames_k as i64;
        let required_end_frame = track.end_frame_exclusive().0 + offset_frames_k as i64;

        let missing_leading_frames = if required_start_frame < min_permitted_frame {
            (min_permitted_frame - required_start_frame) as usize
        } else {
            0
        };
        let missing_trailing_frames = if required_end_frame > max_permitted_frame {
            (required_end_frame - max_permitted_frame) as usize
        } else {
            0
        };

        Ok(EdgeCheck {
            raw_start_lba: plan.raw_start_lba,
            raw_end_lba_exclusive: plan.raw_end_lba_exclusive,
            min_permitted_lba,
            max_permitted_lba_exclusive,
            missing_leading_frames,
            missing_trailing_frames,
        })
    }
}

fn compute_toc_fingerprint(raw: &RawToc, audio_lead_out: Lba) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"rcr-toc-v1:");
    hasher.update([raw.first_track.get(), raw.last_track.get()]);
    hasher.update(raw.lead_out_lba.0.to_le_bytes());
    hasher.update(audio_lead_out.0.to_le_bytes());
    for t in &raw.tracks {
        hasher.update([t.number.get()]);
        hasher.update(t.start_lba.0.to_le_bytes());
        hasher.update([match t.kind {
            TrackKind::Audio => 1u8,
            TrackKind::Data => 2u8,
        }]);
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio_track(n: u8, lba: i32) -> RawTocTrack {
        RawTocTrack {
            number: TrackNumber::new(n).unwrap(),
            start_lba: Lba(lba),
            kind: TrackKind::Audio,
            session: 1,
            flags: AudioFlags::default(),
            isrc: None,
        }
    }

    #[test]
    fn rejects_data_only_disc() {
        let toc = RawToc {
            first_track: TrackNumber::new(1).unwrap(),
            last_track: TrackNumber::new(1).unwrap(),
            lead_out_lba: Lba(1000),
            audio_session_lead_out_lba: None,
            tracks: vec![RawTocTrack {
                number: TrackNumber::new(1).unwrap(),
                start_lba: Lba(0),
                kind: TrackKind::Data,
                session: 1,
                flags: AudioFlags::default(),
                isrc: None,
            }],
            media_catalog_number: None,
        };
        assert_eq!(DiscLayout::from_raw_toc(toc), Err(TocError::DataOnlyDisc));
    }

    #[test]
    fn rejects_ambiguous_cd_extra_and_accepts_explicit_audio_end() {
        let mut toc = RawToc {
            first_track: TrackNumber::new(1).unwrap(),
            last_track: TrackNumber::new(2).unwrap(),
            lead_out_lba: Lba(2000),
            audio_session_lead_out_lba: None,
            tracks: vec![
                audio_track(1, 0),
                RawTocTrack {
                    number: TrackNumber::new(2).unwrap(),
                    start_lba: Lba(1200),
                    kind: TrackKind::Data,
                    session: 2,
                    flags: AudioFlags::default(),
                    isrc: None,
                },
            ],
            media_catalog_number: None,
        };
        assert!(matches!(
            DiscLayout::from_raw_toc(toc.clone()),
            Err(TocError::AmbiguousDataSessionBoundary { data_track: 2 })
        ));

        // Provide explicit audio session lead-out (e.g., 11400 sector lead-out gap -> audio ends at 900)
        toc.audio_session_lead_out_lba = Some(Lba(900));
        let layout = DiscLayout::from_raw_toc(toc).unwrap();
        assert!(layout.has_trailing_data_session);
        assert_eq!(layout.audio_lead_out_lba, Lba(900));
        assert_eq!(layout.audio_tracks.len(), 1);
        assert_eq!(layout.audio_tracks[0].end_lba_exclusive, Lba(900));

        // Even if lead_out_readable is true, never cross into data session!
        let guards = GuardAvailability {
            lead_in_readable: true,
            lead_out_readable: true,
            min_lead_in_lba: Lba(-10),
            max_lead_out_overread_sectors: 10,
        };
        let (min_lba, max_lba) = layout.permitted_raw_lba_bounds(guards);
        assert_eq!(min_lba, Lba(-10));
        assert_eq!(max_lba, Lba(900));
    }

    #[test]
    fn rejects_four_channel_audio_and_detects_htoa() {
        let mut t1 = audio_track(1, 150);
        t1.flags.four_channel = TriState::True;
        let toc = RawToc {
            first_track: TrackNumber::new(1).unwrap(),
            last_track: TrackNumber::new(1).unwrap(),
            lead_out_lba: Lba(900),
            audio_session_lead_out_lba: None,
            tracks: vec![t1],
            media_catalog_number: None,
        };
        assert_eq!(
            DiscLayout::from_raw_toc(toc),
            Err(TocError::UnsupportedFourChannel(1))
        );

        let toc_htoa = RawToc {
            first_track: TrackNumber::new(1).unwrap(),
            last_track: TrackNumber::new(1).unwrap(),
            lead_out_lba: Lba(900),
            audio_session_lead_out_lba: None,
            tracks: vec![audio_track(1, 75)],
            media_catalog_number: None,
        };
        let layout = DiscLayout::from_raw_toc(toc_htoa).unwrap();
        assert!(layout.possible_hidden_track_one_audio);
    }

    #[test]
    fn adjacent_audio_provides_guard_for_interior_track_but_missing_edge_blocks_first_track() {
        let toc = RawToc {
            first_track: TrackNumber::new(1).unwrap(),
            last_track: TrackNumber::new(2).unwrap(),
            lead_out_lba: Lba(900),
            audio_session_lead_out_lba: None,
            tracks: vec![audio_track(1, 0), audio_track(2, 450)],
            media_catalog_number: None,
        };
        let layout = DiscLayout::from_raw_toc(toc).unwrap();
        let no_guards = GuardAvailability::default();

        // Track 1 with negative offset -6 needs lead-in -> missing 6 leading frames
        let e1 = layout
            .check_track_edges(&layout.audio_tracks[0], -6, no_guards)
            .unwrap();
        assert!(!e1.is_fully_accessible());
        assert_eq!(e1.missing_leading_frames, 6);
        assert_eq!(e1.missing_trailing_frames, 0);

        // Track 2 with negative offset -6 uses Track 1 as valid audio guard -> fully accessible!
        let e2_neg = layout
            .check_track_edges(&layout.audio_tracks[1], -6, no_guards)
            .unwrap();
        assert!(e2_neg.is_fully_accessible());

        // Track 2 with positive offset +6 needs lead-out -> missing 6 trailing frames
        let e2_pos = layout
            .check_track_edges(&layout.audio_tracks[1], 6, no_guards)
            .unwrap();
        assert!(!e2_pos.is_fully_accessible());
        assert_eq!(e2_pos.missing_trailing_frames, 6);
    }
}
