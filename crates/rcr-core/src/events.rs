use crate::evidence::ExtractionResult;
use crate::units::TrackNumber;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Planned,
    Reading,
    Retrying,
    Comparing,
    Accepted,
    Encoding,
    Validating,
    Publishing,
    Saved,
    Unresolved,
    Cancelled,
    Interrupted,
    Failed,
}

impl JobPhase {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Saved | Self::Unresolved | Self::Cancelled | Self::Interrupted | Self::Failed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    JobStarted,
    TrackPhaseChanged {
        phase: JobPhase,
    },
    Progress {
        phase: JobPhase,
        track_sectors_done: u32,
        track_sectors_total: u32,
        album_sectors_done: u32,
        album_sectors_total: u32,
        attempts: u32,
        speed_x: Option<f64>,
        elapsed_ms: u64,
        eta_ms: Option<u64>,
    },
    TrackCompleted {
        result: ExtractionResult,
        retries: u32,
    },
    Warning {
        message: String,
    },
    JobFinished {
        phase: JobPhase,
        complete: bool,
    },
}

impl EventKind {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::JobFinished { .. } | Self::TrackCompleted { .. })
    }

    pub fn is_progress(&self) -> bool {
        matches!(self, Self::Progress { .. })
    }
}

/// Immutable job event carrying job ID, media generation, sequence, and optional track (ADR-01).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    pub job_id: String,
    pub media_generation: u64,
    pub seq: u64,
    pub timestamp_utc: DateTime<Utc>,
    pub track: Option<TrackNumber>,
    pub kind: EventKind,
}

/// Coalesces progress events to <= 10 Hz (100 ms interval), never drops terminal events,
/// and rejects stale media generations (ADR-01).
pub struct ProgressCoalescer {
    expected_generation: u64,
    min_interval_ms: i64,
    last_progress_ms: Option<i64>,
}

impl ProgressCoalescer {
    pub fn new(expected_generation: u64) -> Self {
        Self {
            expected_generation,
            min_interval_ms: 100, // 10 Hz
            last_progress_ms: None,
        }
    }

    pub fn should_emit(&mut self, event: &JobEvent) -> bool {
        if event.media_generation != self.expected_generation {
            return false;
        }
        if event.kind.is_terminal() || !event.kind.is_progress() {
            return true;
        }
        let now_ms = event.timestamp_utc.timestamp_millis();
        match self.last_progress_ms {
            Some(prev) if now_ms - prev < self.min_interval_ms => false,
            _ => {
                self.last_progress_ms = Some(now_ms);
                true
            }
        }
    }
}

/// Estimate effective CD speed (in 1x = 75 sectors/sec) and stable ETA in milliseconds (PRD §3).
/// Returns `eta_ms = None` until progress is stable (>= 3000 ms elapsed and >= 5% done) to avoid jitter.
pub fn compute_speed_and_stable_eta(
    sectors_done: u32,
    sectors_total: u32,
    elapsed_ms: u64,
) -> (Option<f64>, Option<u64>) {
    if sectors_done == 0 || elapsed_ms == 0 {
        return (None, None);
    }
    let secs = (elapsed_ms as f64) / 1000.0;
    let sectors_per_sec = (sectors_done as f64) / secs;
    let speed_x = Some((sectors_per_sec / 75.0 * 10.0).round() / 10.0);

    let stable = elapsed_ms >= 3_000 && sectors_total > 0 && (sectors_done * 20 >= sectors_total);
    if !stable || sectors_done >= sectors_total {
        return (speed_x, None);
    }
    let remaining = (sectors_total - sectors_done) as f64;
    let eta_ms = ((remaining / sectors_per_sec) * 1000.0).round() as u64;
    (speed_x, Some(eta_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_limits_progress_to_10hz_keeps_terminals_and_ignores_stale_generation() {
        let mut c = ProgressCoalescer::new(5);
        let base = DateTime::<Utc>::from_timestamp_millis(1_000_000).unwrap();

        let mk = |generation: u64, offset_ms: i64, kind: EventKind| JobEvent {
            job_id: "j".into(),
            media_generation: generation,
            seq: 1,
            timestamp_utc: base + chrono::Duration::milliseconds(offset_ms),
            track: None,
            kind,
        };

        let prog = EventKind::Progress {
            phase: JobPhase::Reading,
            track_sectors_done: 1,
            track_sectors_total: 10,
            album_sectors_done: 1,
            album_sectors_total: 10,
            attempts: 1,
            speed_x: Some(4.0),
            elapsed_ms: 50,
            eta_ms: None,
        };

        // Stale generation dropped even if terminal!
        assert!(!c.should_emit(&mk(
            4,
            0,
            EventKind::JobFinished {
                phase: JobPhase::Saved,
                complete: true
            }
        )));

        // First progress passes
        assert!(c.should_emit(&mk(5, 0, prog.clone())));
        // Progress 50ms later coalesced
        assert!(!c.should_emit(&mk(5, 50, prog.clone())));
        // Terminal event at 55ms NEVER dropped
        assert!(c.should_emit(&mk(
            5,
            55,
            EventKind::JobFinished {
                phase: JobPhase::Saved,
                complete: true
            }
        )));
        // Progress at 100ms passes
        assert!(c.should_emit(&mk(5, 100, prog)));
    }

    #[test]
    fn stable_eta_suppressed_early_and_computed_when_stable() {
        // Too early (1s elapsed) -> speed present, ETA suppressed!
        let (spd_early, eta_early) = compute_speed_and_stable_eta(150, 1000, 1_000);
        assert_eq!(spd_early, Some(2.0));
        assert_eq!(eta_early, None);

        // Too little progress (1% done) -> ETA suppressed!
        let (_spd_low, eta_low) = compute_speed_and_stable_eta(10, 1000, 5_000);
        assert_eq!(eta_low, None);

        // Stable (5s elapsed, 25% done -> 15s remaining) -> ETA reported!
        let (spd, eta) = compute_speed_and_stable_eta(250, 1000, 5_000);
        assert!(spd.is_some());
        assert_eq!(eta, Some(15_000));
    }
}
