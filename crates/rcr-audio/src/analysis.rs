use crate::spool::AudioError;
use crate::verify::stream_decode_lossless_frames;
use rcr_core::format_track_time;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A single listening-advice finding in track time and frame indices (PRD §8 #2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdviceSpan {
    pub start_frame: u64,
    pub end_frame_exclusive: u64,
    pub start_time: String,
    pub end_time: String,
}

/// Non-destructive listening-advice audio analysis (PRD §8 #2, Architecture §3 peak reporting).
/// Explicitly decoupled from extraction security: a mastering defect can exist on a bit-perfect rip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListeningAdviceReport {
    pub total_frames: u64,
    pub peak_sample: u16,
    pub peak_percent: String,
    pub clipped_runs: Vec<AdviceSpan>,
    pub click_events: Vec<AdviceSpan>,
    pub dropout_runs: Vec<AdviceSpan>,
    pub notice: String,
}

/// Format an unsigned peak sample (`0..=32768`) as a percentage string (`0.00%`..`100.00%`).
pub fn format_peak_percent(peak_sample: u16) -> String {
    let pct = (peak_sample as f64 / 32_768.0) * 100.0;
    format!("{pct:.2}%")
}

/// Streaming O(1)-memory listening-advice analyzer for canonical 44.1 kHz 16-bit stereo frames.
#[derive(Debug, Default)]
pub struct StreamingListeningAnalyzer {
    frame_index: u64,
    peak_sample: u16,
    // Clipping detector (>= 3 consecutive full-scale samples on either channel)
    clip_run_start: Option<u64>,
    clip_run_len: u64,
    clipped_runs: Vec<AdviceSpan>,
    // Click/pop transient detector (single-sample spike >= 24_000 above immediate neighbours)
    prev2: Option<[i16; 2]>,
    prev1: Option<[i16; 2]>,
    click_events: Vec<AdviceSpan>,
    // Digital silence dropout detector (active audio -> >= 20 exact-zero frames -> active audio)
    seen_active_audio: bool,
    zero_run_start: Option<u64>,
    zero_run_len: u64,
    dropout_runs: Vec<AdviceSpan>,
}

const MAX_RECORDED_SPANS: usize = 256;

impl StreamingListeningAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, frames: &[[i16; 2]]) {
        for &cur in frames {
            let idx = self.frame_index;
            let abs_l = cur[0].unsigned_abs();
            let abs_r = cur[1].unsigned_abs();
            self.peak_sample = self.peak_sample.max(abs_l).max(abs_r);

            // 1. Clipping detection (full-scale i16::MIN or i16::MAX)
            let is_clipped = cur[0] == i16::MAX
                || cur[0] == i16::MIN
                || cur[1] == i16::MAX
                || cur[1] == i16::MIN;
            if is_clipped {
                if self.clip_run_start.is_none() {
                    self.clip_run_start = Some(idx);
                }
                self.clip_run_len += 1;
            } else {
                self.flush_clip_run(idx);
            }

            // 2. Click/pop spike detection on `prev1` once we have `prev2`, `prev1`, `cur`
            if let (Some(p2), Some(p1)) = (self.prev2, self.prev1) {
                let mut is_click = false;
                for ch in 0..2 {
                    let avg = ((p2[ch] as i32) + (cur[ch] as i32)) / 2;
                    let diff_prev = ((p1[ch] as i32) - (p2[ch] as i32)).abs();
                    let diff_next = ((p1[ch] as i32) - (cur[ch] as i32)).abs();
                    let diff_avg = ((p1[ch] as i32) - avg).abs();
                    if diff_avg >= 24_000 && diff_prev >= 20_000 && diff_next >= 20_000 {
                        is_click = true;
                        break;
                    }
                }
                if is_click && self.click_events.len() < MAX_RECORDED_SPANS {
                    let click_idx = idx.saturating_sub(1);
                    self.click_events.push(make_span(click_idx, click_idx + 1));
                }
            }
            self.prev2 = self.prev1;
            self.prev1 = Some(cur);

            // 3. Dropout detection (abrupt zero silence inside active audio)
            let is_zero = cur[0] == 0 && cur[1] == 0;
            let is_active = abs_l >= 256 || abs_r >= 256;
            if is_zero {
                if self.seen_active_audio {
                    if self.zero_run_start.is_none() {
                        self.zero_run_start = Some(idx);
                    }
                    self.zero_run_len += 1;
                }
            } else {
                if let Some(start) = self.zero_run_start.take()
                    && self.zero_run_len >= 20
                    && is_active
                    && self.dropout_runs.len() < MAX_RECORDED_SPANS
                {
                    self.dropout_runs.push(make_span(start, idx));
                }
                self.zero_run_len = 0;
                if is_active {
                    self.seen_active_audio = true;
                }
            }

            self.frame_index += 1;
        }
    }

    fn flush_clip_run(&mut self, end_idx: u64) {
        if let Some(start) = self.clip_run_start.take()
            && self.clip_run_len >= 3
            && self.clipped_runs.len() < MAX_RECORDED_SPANS
        {
            self.clipped_runs.push(make_span(start, end_idx));
        }
        self.clip_run_len = 0;
    }

    pub fn finish(mut self) -> ListeningAdviceReport {
        self.flush_clip_run(self.frame_index);
        ListeningAdviceReport {
            total_frames: self.frame_index,
            peak_sample: self.peak_sample,
            peak_percent: format_peak_percent(self.peak_sample),
            clipped_runs: self.clipped_runs,
            click_events: self.click_events,
            dropout_runs: self.dropout_runs,
            notice: "Listening advice only — mastering defects can exist on a bit-perfect rip; archive PCM is unmodified."
                .into(),
        }
    }
}

fn make_span(start_frame: u64, end_frame_exclusive: u64) -> AdviceSpan {
    AdviceSpan {
        start_frame,
        end_frame_exclusive,
        start_time: format_track_time(start_frame),
        end_time: format_track_time(end_frame_exclusive),
    }
}

/// Run streaming non-destructive listening-advice analysis on an archived FLAC or WAV file (PRD §8 #2).
pub fn analyze_lossless_file_listening_advice(
    path: &Path,
) -> Result<ListeningAdviceReport, AudioError> {
    let mut analyzer = StreamingListeningAnalyzer::new();
    stream_decode_lossless_frames(path, |chunk| {
        analyzer.update(chunk);
        Ok(())
    })?;
    Ok(analyzer.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_clipping_click_and_dropout_without_false_positives_on_clean_sine() {
        // 1. Clean low-amplitude signal -> zero defects, exact peak
        let mut frames: Vec<[i16; 2]> = (0..1000)
            .map(|i| {
                let s = (((i as f64) * 0.05).sin() * 10_000.0) as i16;
                [s, -s]
            })
            .collect();
        let mut clean = StreamingListeningAnalyzer::new();
        clean.update(&frames);
        let r_clean = clean.finish();
        assert!(r_clean.clipped_runs.is_empty());
        assert!(r_clean.click_events.is_empty());
        assert!(r_clean.dropout_runs.is_empty());
        assert!(r_clean.peak_sample <= 10_000 && r_clean.peak_sample >= 9_900);

        // 2. Inject a clipped run (frames 100..105), a click spike (frame 300), and a dropout (frames 500..530)
        for f in &mut frames[100..105] {
            *f = [i16::MAX, i16::MAX];
        }
        frames[299] = [500, 500];
        frames[300] = [30_000, 500];
        frames[301] = [500, 500];
        frames[499] = [4_000, -4_000];
        for f in &mut frames[500..530] {
            *f = [0, 0];
        }
        frames[530] = [4_000, -4_000];

        let mut dirty = StreamingListeningAnalyzer::new();
        dirty.update(&frames);
        let r_dirty = dirty.finish();
        assert_eq!(r_dirty.clipped_runs.len(), 1);
        assert_eq!(r_dirty.clipped_runs[0].start_frame, 100);
        assert_eq!(r_dirty.click_events.len(), 1);
        assert_eq!(r_dirty.click_events[0].start_frame, 300);
        assert_eq!(r_dirty.dropout_runs.len(), 1);
        assert_eq!(r_dirty.dropout_runs[0].start_frame, 500);
        assert_eq!(r_dirty.dropout_runs[0].end_frame_exclusive, 530);
        assert_eq!(r_dirty.peak_sample, 32_767);
    }
}
