use crate::units::{BYTES_PER_SECTOR, Lba};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionMode {
    #[default]
    Secure,
    Burst,
    TestAndCopy,
}

/// Separate extraction outcome (PRD §5 — never collapsed with reference or file check).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionResult {
    SecureLocal,
    RecoveredLocal,
    RepeatedUnconfirmed,
    Burst,
    Unresolved,
    Interrupted,
    Cancelled,
}

impl ExtractionResult {
    pub fn display_label(&self) -> &'static str {
        match self {
            Self::SecureLocal => "Secure locally",
            Self::RecoveredLocal => "Recovered locally",
            Self::RepeatedUnconfirmed => "Repeated, unconfirmed",
            Self::Burst => "Burst",
            Self::Unresolved => "Unresolved",
            Self::Interrupted => "Interrupted",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn qualifies_for_complete_lossless_archive(&self) -> bool {
        matches!(self, Self::SecureLocal | Self::RecoveredLocal)
    }

    pub fn is_publishable_pcm(&self) -> bool {
        matches!(
            self,
            Self::SecureLocal | Self::RecoveredLocal | Self::RepeatedUnconfirmed | Self::Burst
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemCause {
    ReadMismatch,
    C2Alert,
    ReadFailure,
    ShortTransfer,
    OverlapMismatch,
    UnavailableEdge,
    TestAndCopyMismatch,
    MediaChanged,
    BudgetExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemOutcome {
    Recovered,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemRange {
    pub start_lba: Lba,
    pub end_lba_exclusive: Lba,
    pub cause: ProblemCause,
    pub attempts: u32,
    pub outcome: ProblemOutcome,
}

/// Policy configuration for Secure Extraction v1 (ADR-04).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurePolicyConfig {
    pub window_sectors: u32,
    pub overlap_sectors: u32,
    pub clean_required_votes: u32,
    pub conflict_required_votes: u32,
    pub conflict_required_lead: u32,
    pub max_attempts_per_sector: u32,
    pub max_recovery_ms_per_sector: u64,
}

impl Default for SecurePolicyConfig {
    fn default() -> Self {
        Self {
            window_sectors: 16,
            overlap_sectors: 2,
            clean_required_votes: 2,
            conflict_required_votes: 3,
            conflict_required_lead: 2,
            max_attempts_per_sector: 12,
            max_recovery_ms_per_sector: 60_000,
        }
    }
}

/// Whether an observation counts as independent evidence (assigned ONLY by scheduler, never caller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceIndependence {
    /// Verified non-caching or validated eviction before read.
    Independent,
    /// Drive cache/alignment/offset is unqualified; tracked separately, at best RepeatedUnconfirmed.
    RepeatedUnqualified,
    /// Failed command, hidden retry, or overlap; never creates votes.
    NonVoting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextAction {
    Accept(Vec<u8>),
    Reread {
        lba: Lba,
        require_eviction: bool,
        individual_sector: bool,
    },
    Unresolved(ProblemCause),
}

pub trait SectorPolicy {
    fn next(&mut self, state: &SectorEvidence) -> NextAction;
}

/// Candidate byte buffer with separate independent vs unqualified vote tallies.
/// Compares bytes directly; never trusts a hash alone (ADR-04 §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateVotes {
    pub bytes: Vec<u8>,
    pub independent_clean_votes: u32,
    pub unqualified_clean_votes: u32,
    pub suspect_votes: u32,
}

/// Accumulated evidence for a single physical sector LBA.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectorEvidence {
    pub lba: Lba,
    pub attempts: u32,
    pub had_conflict: bool,
    pub had_c2_alert: bool,
    pub had_read_failure: bool,
    pub had_short_transfer: bool,
    pub had_overlap_mismatch: bool,
    pub recovery_elapsed_ms: u64,
    pub candidates: Vec<CandidateVotes>,
    pub last_cause: Option<ProblemCause>,
}

impl SectorEvidence {
    pub fn new(lba: Lba) -> Self {
        Self {
            lba,
            attempts: 0,
            had_conflict: false,
            had_c2_alert: false,
            had_read_failure: false,
            had_short_transfer: false,
            had_overlap_mismatch: false,
            recovery_elapsed_ms: 0,
            candidates: Vec::new(),
            last_cause: None,
        }
    }

    pub fn is_disputed(&self) -> bool {
        self.had_conflict
            || self.had_c2_alert
            || self.had_read_failure
            || self.had_short_transfer
            || self.had_overlap_mismatch
    }

    /// Record a raw sector read observation.
    pub fn record_observation(
        &mut self,
        bytes: &[u8],
        c2_alert: bool,
        independence: EvidenceIndependence,
        elapsed_ms: u64,
    ) {
        self.attempts += 1;
        if self.is_disputed() {
            self.recovery_elapsed_ms = self.recovery_elapsed_ms.saturating_add(elapsed_ms);
        }

        if bytes.len() != BYTES_PER_SECTOR {
            self.had_short_transfer = true;
            self.last_cause = Some(ProblemCause::ShortTransfer);
            return;
        }

        if c2_alert {
            self.had_c2_alert = true;
            self.last_cause = Some(ProblemCause::C2Alert);
        }

        if independence == EvidenceIndependence::NonVoting {
            return;
        }

        // Exact byte comparison against existing candidates (ADR-04 §4).
        if let Some(existing) = self.candidates.iter_mut().find(|c| c.bytes == bytes) {
            if c2_alert {
                existing.suspect_votes += 1;
            } else {
                match independence {
                    EvidenceIndependence::Independent => existing.independent_clean_votes += 1,
                    EvidenceIndependence::RepeatedUnqualified => {
                        existing.unqualified_clean_votes += 1
                    }
                    EvidenceIndependence::NonVoting => {}
                }
            }
        } else {
            // If we already saw a different candidate, mark conflict!
            if !self.candidates.is_empty() {
                self.had_conflict = true;
                self.last_cause = Some(ProblemCause::ReadMismatch);
            }
            let mut cand = CandidateVotes {
                bytes: bytes.to_vec(),
                independent_clean_votes: 0,
                unqualified_clean_votes: 0,
                suspect_votes: 0,
            };
            if c2_alert {
                cand.suspect_votes = 1;
            } else {
                match independence {
                    EvidenceIndependence::Independent => cand.independent_clean_votes = 1,
                    EvidenceIndependence::RepeatedUnqualified => cand.unqualified_clean_votes = 1,
                    EvidenceIndependence::NonVoting => {}
                }
            }
            self.candidates.push(cand);
        }
    }

    pub fn record_read_failure(&mut self, cause: ProblemCause, elapsed_ms: u64) {
        self.attempts += 1;
        self.had_read_failure = true;
        self.last_cause = Some(cause);
        self.recovery_elapsed_ms = self.recovery_elapsed_ms.saturating_add(elapsed_ms);
    }

    pub fn mark_overlap_mismatch(&mut self) {
        self.had_overlap_mismatch = true;
        self.last_cause = Some(ProblemCause::OverlapMismatch);
    }

    pub fn best_independent_winner(&self, cfg: &SecurePolicyConfig) -> Option<&[u8]> {
        self.best_winner(cfg, true)
    }

    pub fn best_unqualified_winner(&self, cfg: &SecurePolicyConfig) -> Option<&[u8]> {
        self.best_winner(cfg, false)
    }

    fn best_winner(&self, cfg: &SecurePolicyConfig, independent: bool) -> Option<&[u8]> {
        let count_of = |c: &CandidateVotes| -> u32 {
            if independent {
                c.independent_clean_votes
            } else {
                c.unqualified_clean_votes
            }
        };

        let mut ranked: Vec<(u32, usize)> = self
            .candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (count_of(c), i))
            .collect();
        ranked.sort_by_key(|a| std::cmp::Reverse(a.0));

        let (top_votes, top_idx) = *ranked.first()?;
        let second_votes = ranked.get(1).map(|x| x.0).unwrap_or(0);

        if self.is_disputed() {
            if top_votes >= cfg.conflict_required_votes
                && top_votes >= second_votes + cfg.conflict_required_lead
            {
                Some(&self.candidates[top_idx].bytes)
            } else {
                None
            }
        } else if top_votes >= cfg.clean_required_votes && second_votes == 0 {
            Some(&self.candidates[top_idx].bytes)
        } else {
            None
        }
    }

    pub fn budget_exhausted(&self, cfg: &SecurePolicyConfig) -> bool {
        self.attempts >= cfg.max_attempts_per_sector
            || self.recovery_elapsed_ms >= cfg.max_recovery_ms_per_sector
    }
}

/// Secure Policy v1 implementation of `SectorPolicy` (ADR-04).
#[derive(Debug, Clone)]
pub struct SecureSectorPolicy {
    pub config: SecurePolicyConfig,
    pub independent_rereads_available: bool,
    pub requires_eviction: bool,
}

impl SectorPolicy for SecureSectorPolicy {
    fn next(&mut self, state: &SectorEvidence) -> NextAction {
        if self.independent_rereads_available {
            if let Some(winner) = state.best_independent_winner(&self.config) {
                return NextAction::Accept(winner.to_vec());
            }
        } else if let Some(winner) = state.best_unqualified_winner(&self.config) {
            return NextAction::Accept(winner.to_vec());
        }

        if state.budget_exhausted(&self.config) {
            return NextAction::Unresolved(
                state.last_cause.unwrap_or(ProblemCause::BudgetExhausted),
            );
        }

        NextAction::Reread {
            lba: state.lba,
            require_eviction: self.requires_eviction,
            individual_sector: state.is_disputed(),
        }
    }
}

/// Merge contiguous per-sector problem entries with identical cause and outcome into compact ranges.
pub fn coalesce_problem_ranges(
    entries: &BTreeMap<Lba, (ProblemCause, u32, ProblemOutcome)>,
) -> Vec<ProblemRange> {
    let mut ranges: Vec<ProblemRange> = Vec::new();
    for (&lba, &(cause, attempts, outcome)) in entries {
        if let Some(last) = ranges.last_mut()
            && last.end_lba_exclusive == lba
            && last.cause == cause
            && last.outcome == outcome
        {
            last.end_lba_exclusive = Lba(lba.0 + 1);
            last.attempts = last.attempts.max(attempts);
            continue;
        }
        ranges.push(ProblemRange {
            start_lba: lba,
            end_lba_exclusive: Lba(lba.0 + 1),
            cause,
            attempts,
            outcome,
        });
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sector(byte: u8) -> Vec<u8> {
        vec![byte; BYTES_PER_SECTOR]
    }

    #[test]
    fn clean_sector_accepts_on_two_independent_identical_reads() {
        let cfg = SecurePolicyConfig::default();
        let mut policy = SecureSectorPolicy {
            config: cfg,
            independent_rereads_available: true,
            requires_eviction: false,
        };
        let mut ev = SectorEvidence::new(Lba(10));
        ev.record_observation(&sector(0xAA), false, EvidenceIndependence::Independent, 1);
        assert!(matches!(policy.next(&ev), NextAction::Reread { .. }));

        ev.record_observation(&sector(0xAA), false, EvidenceIndependence::Independent, 1);
        assert_eq!(policy.next(&ev), NextAction::Accept(sector(0xAA)));
    }

    #[test]
    fn single_wrong_sector_then_three_independent_correct_reads_recovers() {
        // PRD §7 qualification test: One wrong sector then three matching independent correct reads
        let cfg = SecurePolicyConfig::default();
        let mut policy = SecureSectorPolicy {
            config: cfg,
            independent_rereads_available: true,
            requires_eviction: false,
        };
        let mut ev = SectorEvidence::new(Lba(42));
        ev.record_observation(&sector(0x01), false, EvidenceIndependence::Independent, 1);
        ev.record_observation(&sector(0xFF), false, EvidenceIndependence::Independent, 1);
        assert!(ev.had_conflict);
        assert!(matches!(
            policy.next(&ev),
            NextAction::Reread {
                individual_sector: true,
                ..
            }
        ));

        // Second clean correct read: 2 vs 1 -> lead is only 1, and count < 3
        ev.record_observation(&sector(0xFF), false, EvidenceIndependence::Independent, 1);
        assert!(matches!(policy.next(&ev), NextAction::Reread { .. }));

        // Third clean correct read: 3 vs 1 -> count >= 3 and lead >= 2 -> RECOVERED!
        ev.record_observation(&sector(0xFF), false, EvidenceIndependence::Independent, 1);
        assert_eq!(policy.next(&ev), NextAction::Accept(sector(0xFF)));
    }

    #[test]
    fn alternating_bytes_exhaust_budget_and_never_accept() {
        // PRD FR-05 & §7: Alternating results exhaust budget and block publication
        let cfg = SecurePolicyConfig::default();
        let mut policy = SecureSectorPolicy {
            config: cfg,
            independent_rereads_available: true,
            requires_eviction: false,
        };
        let mut ev = SectorEvidence::new(Lba(7));
        for i in 0..12 {
            let b = if i % 2 == 0 { 0x11 } else { 0x22 };
            ev.record_observation(&sector(b), false, EvidenceIndependence::Independent, 1);
            let act = policy.next(&ev);
            if i < 11 {
                assert!(matches!(act, NextAction::Reread { .. }));
            } else {
                assert_eq!(act, NextAction::Unresolved(ProblemCause::ReadMismatch));
            }
        }
    }

    #[test]
    fn c2_alert_makes_observation_suspect_and_requires_three_clean_votes() {
        let cfg = SecurePolicyConfig::default();
        let mut policy = SecureSectorPolicy {
            config: cfg,
            independent_rereads_available: true,
            requires_eviction: false,
        };
        let mut ev = SectorEvidence::new(Lba(5));
        ev.record_observation(&sector(0x55), true, EvidenceIndependence::Independent, 1);
        assert!(ev.had_c2_alert);
        // C2-flagged vote does NOT count as a clean vote!
        ev.record_observation(&sector(0x55), false, EvidenceIndependence::Independent, 1);
        ev.record_observation(&sector(0x55), false, EvidenceIndependence::Independent, 1);
        assert!(matches!(policy.next(&ev), NextAction::Reread { .. }));

        ev.record_observation(&sector(0x55), false, EvidenceIndependence::Independent, 1);
        assert_eq!(policy.next(&ev), NextAction::Accept(sector(0x55)));
    }

    #[test]
    fn non_voting_cached_or_hidden_retries_never_create_independent_votes() {
        let cfg = SecurePolicyConfig::default();
        let mut policy = SecureSectorPolicy {
            config: cfg,
            independent_rereads_available: true,
            requires_eviction: false,
        };
        let mut ev = SectorEvidence::new(Lba(3));
        for _ in 0..12 {
            ev.record_observation(&sector(0x99), false, EvidenceIndependence::NonVoting, 1);
        }
        assert!(matches!(policy.next(&ev), NextAction::Unresolved(_)));
    }
}
