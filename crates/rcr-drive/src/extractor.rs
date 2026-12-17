use rcr_core::{
    AudioTrackLayout, BYTES_PER_SECTOR, C2Availability, CachePolicy, DiscSnapshot, Drive,
    DriveError, EvidenceIndependence, ExtractionMode, ExtractionResult, Lba, NextAction,
    Observation, ProblemCause, ProblemOutcome, ProblemRange, ReadFlags, ReadRequest,
    SectorEvidence, SectorPolicy, SecurePolicyConfig, SecureSectorPolicy, coalesce_problem_ranges,
    plan_offset_read, sha256_hex, trim_raw_sector_bytes,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("drive error: {0}")]
    Drive(#[from] DriveError),
    #[error("unit calculation error: {0}")]
    Unit(#[from] rcr_core::UnitError),
}

#[derive(Debug, Clone, Default)]
pub struct ExtractionControl {
    pub cancel: Arc<AtomicBool>,
    pub pause: Arc<AtomicBool>,
}

impl ExtractionControl {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn wait_while_paused(&self) {
        while self.pause.load(Ordering::SeqCst) && !self.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrackExtractionOutcome {
    pub result: ExtractionResult,
    pub pcm_bytes: Option<Vec<u8>>,
    pub pcm_sha256: Option<String>,
    pub min_independent_reads: u32,
    pub retries: u32,
    pub recovered: Vec<ProblemRange>,
    pub unresolved: Vec<ProblemRange>,
    pub test_and_copy_match: Option<bool>,
    pub warnings: Vec<String>,
}

pub type ProgressCallback<'a> = &'a mut dyn FnMut(u32, u32, u32, bool);

/// Core track extraction engine implementing Secure Policy v1, Burst, and Test & Copy (ADR-04).
pub struct TrackExtractor {
    pub config: SecurePolicyConfig,
    next_request_id: u64,
}

impl Default for TrackExtractor {
    fn default() -> Self {
        Self::new(SecurePolicyConfig::default())
    }
}

impl TrackExtractor {
    pub fn new(config: SecurePolicyConfig) -> Self {
        Self {
            config,
            next_request_id: 1,
        }
    }

    fn alloc_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    pub fn extract_track(
        &mut self,
        drive: &mut dyn Drive,
        snapshot: &DiscSnapshot,
        track: &AudioTrackLayout,
        mode: ExtractionMode,
        control: &ExtractionControl,
        mut progress: Option<ProgressCallback<'_>>,
    ) -> Result<TrackExtractionOutcome, ExtractError> {
        match mode {
            ExtractionMode::Burst => {
                self.extract_burst(drive, snapshot, track, control, &mut progress)
            }
            ExtractionMode::Secure => {
                self.extract_secure_cycle(drive, snapshot, track, control, &mut progress)
            }
            ExtractionMode::TestAndCopy => {
                // ADR-04 §7: Two fresh complete Secure cycles with fresh read provenance.
                let pass1 =
                    self.extract_secure_cycle(drive, snapshot, track, control, &mut progress)?;
                if !pass1.result.is_publishable_pcm() {
                    return Ok(pass1);
                }
                let pass2 =
                    self.extract_secure_cycle(drive, snapshot, track, control, &mut progress)?;
                if !pass2.result.is_publishable_pcm() {
                    return Ok(pass2);
                }

                let same_hash = pass1.pcm_sha256 == pass2.pcm_sha256;
                let same_len = pass1.pcm_bytes.as_ref().map(Vec::len)
                    == pass2.pcm_bytes.as_ref().map(Vec::len);

                let mut warnings = pass1.warnings;
                warnings.extend(pass2.warnings);
                let mut recovered = pass1.recovered;
                recovered.extend(pass2.recovered);

                if same_hash && same_len {
                    let combined_result = match (pass1.result, pass2.result) {
                        (ExtractionResult::SecureLocal, ExtractionResult::SecureLocal) => {
                            ExtractionResult::SecureLocal
                        }
                        (
                            ExtractionResult::SecureLocal | ExtractionResult::RecoveredLocal,
                            ExtractionResult::SecureLocal | ExtractionResult::RecoveredLocal,
                        ) => ExtractionResult::RecoveredLocal,
                        _ => ExtractionResult::RepeatedUnconfirmed,
                    };
                    Ok(TrackExtractionOutcome {
                        result: combined_result,
                        pcm_bytes: pass2.pcm_bytes,
                        pcm_sha256: pass2.pcm_sha256,
                        min_independent_reads: pass1
                            .min_independent_reads
                            .saturating_add(pass2.min_independent_reads),
                        retries: pass1.retries.saturating_add(pass2.retries),
                        recovered,
                        unresolved: Vec::new(),
                        test_and_copy_match: Some(true),
                        warnings,
                    })
                } else {
                    warnings.push(
                        "Test & Copy mismatch: two complete Secure cycles produced differing PCM"
                            .into(),
                    );
                    Ok(TrackExtractionOutcome {
                        result: ExtractionResult::Unresolved,
                        pcm_bytes: None,
                        pcm_sha256: None,
                        min_independent_reads: pass1
                            .min_independent_reads
                            .min(pass2.min_independent_reads),
                        retries: pass1.retries.saturating_add(pass2.retries),
                        recovered,
                        unresolved: vec![ProblemRange {
                            start_lba: track.start_lba,
                            end_lba_exclusive: track.end_lba_exclusive,
                            cause: ProblemCause::TestAndCopyMismatch,
                            attempts: 2,
                            outcome: ProblemOutcome::Unresolved,
                        }],
                        test_and_copy_match: Some(false),
                        warnings,
                    })
                }
            }
        }
    }

    fn extract_burst(
        &mut self,
        drive: &mut dyn Drive,
        snapshot: &DiscSnapshot,
        track: &AudioTrackLayout,
        control: &ExtractionControl,
        progress: &mut Option<ProgressCallback<'_>>,
    ) -> Result<TrackExtractionOutcome, ExtractError> {
        let profile = drive.profile();
        let offset_k = profile.offset.effective_frames();
        let edge = snapshot
            .layout
            .check_track_edges(track, offset_k, snapshot.guards)?;
        if !edge.is_fully_accessible() {
            return Ok(unavailable_edge_outcome(track, &edge));
        }

        let plan = plan_offset_read(track.start_frame(), track.end_frame_exclusive(), offset_k)?;
        let total_sectors = plan.sector_count();
        let max_chunk = self
            .config
            .window_sectors
            .min(profile.caps.max_sectors_per_read.max(1));

        let mut raw_bytes = Vec::with_capacity((total_sectors as usize) * BYTES_PER_SECTOR);
        let mut cursor = plan.raw_start_lba.0;
        let end = plan.raw_end_lba_exclusive.0;
        let mut done = 0u32;

        while cursor < end {
            if control.is_cancelled() {
                return Ok(cancelled_outcome());
            }
            control.wait_while_paused();

            let count = ((end - cursor) as u32).min(max_chunk);
            let req = ReadRequest {
                request_id: self.alloc_request_id(),
                start_lba: Lba(cursor),
                sector_count: count,
                expected_generation: snapshot.media_generation,
                deadline_ms: 10_000,
                flags: ReadFlags::default(),
            };
            match drive.read_once(req) {
                Ok(obs) => {
                    let expected_len = (count as usize) * BYTES_PER_SECTOR;
                    if obs.data.len() != expected_len {
                        return Ok(unresolved_single_range(
                            Lba(cursor),
                            Lba(cursor + count as i32),
                            ProblemCause::ShortTransfer,
                            1,
                        ));
                    }
                    raw_bytes.extend_from_slice(&obs.data);
                    cursor += count as i32;
                    done += count;
                    if let Some(cb) = progress.as_mut() {
                        cb(done, total_sectors, 1, false);
                    }
                }
                Err(DriveError::MediaChanged { .. } | DriveError::Disconnected) => {
                    return Ok(interrupted_outcome(Lba(cursor), Lba(end)));
                }
                Err(_) => {
                    return Ok(unresolved_single_range(
                        Lba(cursor),
                        Lba(cursor + count as i32),
                        ProblemCause::ReadFailure,
                        1,
                    ));
                }
            }
        }

        let trimmed = trim_raw_sector_bytes(&raw_bytes, &plan)?.to_vec();
        let sha = sha256_hex(&trimmed);
        let mut warnings =
            vec!["Burst mode uses a single pass with no local secure consensus claim".into()];
        if track.flags.pre_emphasis == rcr_core::TriState::True {
            warnings.push(format!(
                "Track {:02} carries pre-emphasis flag; original PCM retained unprocessed",
                track.number.get()
            ));
        }
        Ok(TrackExtractionOutcome {
            result: ExtractionResult::Burst,
            pcm_bytes: Some(trimmed),
            pcm_sha256: Some(sha),
            min_independent_reads: 0,
            retries: 0,
            recovered: Vec::new(),
            unresolved: Vec::new(),
            test_and_copy_match: None,
            warnings,
        })
    }

    fn extract_secure_cycle(
        &mut self,
        drive: &mut dyn Drive,
        snapshot: &DiscSnapshot,
        track: &AudioTrackLayout,
        control: &ExtractionControl,
        progress: &mut Option<ProgressCallback<'_>>,
    ) -> Result<TrackExtractionOutcome, ExtractError> {
        let profile = drive.profile();
        let offset_k = profile.offset.effective_frames();
        let mut warnings = Vec::new();

        if track.flags.pre_emphasis == rcr_core::TriState::True {
            warnings.push(format!(
                "Track {:02} carries pre-emphasis flag; original PCM retained unprocessed",
                track.number.get()
            ));
        }

        let edge = snapshot
            .layout
            .check_track_edges(track, offset_k, snapshot.guards)?;
        if !edge.is_fully_accessible() {
            return Ok(unavailable_edge_outcome(track, &edge));
        }

        let plan = plan_offset_read(track.start_frame(), track.end_frame_exclusive(), offset_k)?;
        let raw_start = plan.raw_start_lba.0;
        let raw_end = plan.raw_end_lba_exclusive.0;
        let total_sectors = plan.sector_count();

        let (min_permitted, max_permitted_excl) =
            snapshot.layout.permitted_raw_lba_bounds(snapshot.guards);

        // Determine if independent rereads are provably available on this drive + disc.
        let mut independent_available = profile.qualified_for_secure();
        let mut requires_eviction = false;
        let mut eviction_sectors_needed = 0u32;

        if let CachePolicy::EvictionValidated {
            cache_bound_sectors,
            margin_sectors,
        } = profile.caps.cache_policy
        {
            requires_eviction = true;
            eviction_sectors_needed = cache_bound_sectors.saturating_add(margin_sectors);
            let disc_audio_sectors = (max_permitted_excl.0 - min_permitted.0).max(0) as u32;
            // Must have disjoint permitted audio strictly exceeding cache_bound + margin!
            if disc_audio_sectors <= eviction_sectors_needed + 1 {
                independent_available = false;
                warnings.push(
                    "Disc audio length is too short for validated cache eviction; downgraded to unconfirmed"
                        .into(),
                );
            }
        }

        if !profile.qualified_for_secure() {
            for gap in profile.qualification_gaps() {
                warnings.push(format!("Unqualified drive capability: {gap}"));
            }
        }

        let mut evidence_map: BTreeMap<Lba, SectorEvidence> = (raw_start..raw_end)
            .map(|lba| (Lba(lba), SectorEvidence::new(Lba(lba))))
            .collect();

        let max_read = profile.caps.max_sectors_per_read.max(1);
        let payload_window = self.config.window_sectors.min(max_read);
        let overlap = self
            .config
            .overlap_sectors
            .min(payload_window.saturating_sub(1));

        // --- PASS A: Sequential read with overlap check ---
        let mut prev_tail: BTreeMap<Lba, Vec<u8>> = BTreeMap::new();
        let mut cursor = raw_start;
        let mut done_a = 0u32;

        while cursor < raw_end {
            if control.is_cancelled() {
                return Ok(cancelled_outcome());
            }
            control.wait_while_paused();

            let payload_len = ((raw_end - cursor) as u32).min(payload_window);
            let desired_lead = if cursor > raw_start && overlap > 0 {
                overlap
            } else {
                0
            };
            let lead_start = (cursor - desired_lead as i32).max(min_permitted.0);
            let actual_lead = (cursor - lead_start) as u32;
            let total_req = (actual_lead + payload_len).min(max_read);
            let effective_payload = total_req.saturating_sub(actual_lead).max(1);

            let req = ReadRequest {
                request_id: self.alloc_request_id(),
                start_lba: Lba(lead_start),
                sector_count: actual_lead + effective_payload,
                expected_generation: snapshot.media_generation,
                deadline_ms: 10_000,
                flags: ReadFlags {
                    request_c2: true,
                    force_unit_access: false,
                },
            };

            match drive.read_once(req) {
                Ok(obs) => {
                    if let Err(interrupted) = self.ingest_window_observation(
                        &obs,
                        Lba(cursor),
                        effective_payload,
                        &mut evidence_map,
                        &mut prev_tail,
                        independent_available,
                    ) {
                        return Ok(*interrupted);
                    }
                }
                Err(DriveError::MediaChanged { .. } | DriveError::Disconnected) => {
                    return Ok(interrupted_outcome(Lba(cursor), Lba(raw_end)));
                }
                Err(_) => {
                    // Window failed; record failure on payload sectors so recovery splits down to individual sectors!
                    for lba in cursor..(cursor + effective_payload as i32) {
                        if let Some(ev) = evidence_map.get_mut(&Lba(lba)) {
                            ev.record_read_failure(ProblemCause::ReadFailure, 1);
                        }
                    }
                }
            }

            cursor += effective_payload as i32;
            done_a = (done_a + effective_payload).min(total_sectors);
            if let Some(cb) = progress.as_mut() {
                cb(done_a / 2, total_sectors, 1, false);
            }
        }

        // --- PASS B: Separate read schedule (with eviction if required) ---
        if requires_eviction
            && independent_available
            && let Err(err_outcome) = self.perform_cache_eviction(
                drive,
                snapshot,
                Lba(raw_start),
                Lba(raw_end),
                min_permitted,
                max_permitted_excl,
                eviction_sectors_needed,
                max_read,
                control,
            )
        {
            return Ok(*err_outcome);
        }

        let mut cursor_b = raw_start;
        let mut done_b = 0u32;
        while cursor_b < raw_end {
            if control.is_cancelled() {
                return Ok(cancelled_outcome());
            }
            control.wait_while_paused();

            let payload_len = ((raw_end - cursor_b) as u32).min(payload_window);
            let req = ReadRequest {
                request_id: self.alloc_request_id(),
                start_lba: Lba(cursor_b),
                sector_count: payload_len,
                expected_generation: snapshot.media_generation,
                deadline_ms: 10_000,
                flags: ReadFlags {
                    request_c2: true,
                    force_unit_access: true,
                },
            };

            match drive.read_once(req) {
                Ok(obs) => {
                    let mut dummy_tail = BTreeMap::new();
                    if let Err(interrupted) = self.ingest_window_observation(
                        &obs,
                        Lba(cursor_b),
                        payload_len,
                        &mut evidence_map,
                        &mut dummy_tail,
                        independent_available,
                    ) {
                        return Ok(*interrupted);
                    }
                }
                Err(DriveError::MediaChanged { .. } | DriveError::Disconnected) => {
                    return Ok(interrupted_outcome(Lba(cursor_b), Lba(raw_end)));
                }
                Err(_) => {
                    for lba in cursor_b..(cursor_b + payload_len as i32) {
                        if let Some(ev) = evidence_map.get_mut(&Lba(lba)) {
                            ev.record_read_failure(ProblemCause::ReadFailure, 1);
                        }
                    }
                }
            }

            cursor_b += payload_len as i32;
            done_b = (done_b + payload_len).min(total_sectors);
            if let Some(cb) = progress.as_mut() {
                cb(total_sectors / 2 + done_b / 2, total_sectors, 2, false);
            }
        }

        // --- RECOVERY PHASE: Per-sector evaluation & isolated rereads ---
        let mut policy = SecureSectorPolicy {
            config: self.config.clone(),
            independent_rereads_available: independent_available,
            requires_eviction,
        };

        let mut accepted_raw = Vec::with_capacity((total_sectors as usize) * BYTES_PER_SECTOR);
        let mut problem_entries: BTreeMap<Lba, (ProblemCause, u32, ProblemOutcome)> =
            BTreeMap::new();
        let mut total_retries = 0u32;
        let mut min_independent = u32::MAX;
        let mut any_unresolved = false;

        for lba_i32 in raw_start..raw_end {
            let lba = Lba(lba_i32);
            loop {
                if control.is_cancelled() {
                    return Ok(cancelled_outcome());
                }
                control.wait_while_paused();

                let action = {
                    let ev = evidence_map.get(&lba).expect("sector exists");
                    policy.next(ev)
                };

                match action {
                    NextAction::Accept(bytes) => {
                        let ev = evidence_map.get(&lba).expect("sector exists");
                        let indep_votes = ev
                            .candidates
                            .iter()
                            .find(|c| c.bytes == bytes)
                            .map(|c| c.independent_clean_votes)
                            .unwrap_or(0);
                        min_independent = min_independent.min(indep_votes);

                        if ev.is_disputed() {
                            problem_entries.insert(
                                lba,
                                (
                                    ev.last_cause.unwrap_or(ProblemCause::ReadMismatch),
                                    ev.attempts,
                                    ProblemOutcome::Recovered,
                                ),
                            );
                        }
                        accepted_raw.extend_from_slice(&bytes);
                        break;
                    }
                    NextAction::Unresolved(cause) => {
                        let ev = evidence_map.get(&lba).expect("sector exists");
                        any_unresolved = true;
                        min_independent = 0;
                        problem_entries
                            .insert(lba, (cause, ev.attempts, ProblemOutcome::Unresolved));
                        break;
                    }
                    NextAction::Reread {
                        lba: target_lba,
                        require_eviction,
                        ..
                    } => {
                        total_retries += 1;
                        if let Some(cb) = progress.as_mut() {
                            let done = (lba_i32 - raw_start) as u32;
                            cb(done, total_sectors, total_retries + 2, true);
                        }

                        if require_eviction
                            && independent_available
                            && let Err(err_outcome) = self.perform_cache_eviction(
                                drive,
                                snapshot,
                                target_lba,
                                Lba(target_lba.0 + 1),
                                min_permitted,
                                max_permitted_excl,
                                eviction_sectors_needed,
                                max_read,
                                control,
                            )
                        {
                            return Ok(*err_outcome);
                        }

                        // Individual sector reread (ADR-04 §3)
                        let req = ReadRequest {
                            request_id: self.alloc_request_id(),
                            start_lba: target_lba,
                            sector_count: 1,
                            expected_generation: snapshot.media_generation,
                            deadline_ms: 10_000,
                            flags: ReadFlags {
                                request_c2: true,
                                force_unit_access: true,
                            },
                        };

                        match drive.read_once(req) {
                            Ok(obs) => {
                                let independence =
                                    classify_independence(&obs, independent_available);
                                let ev = evidence_map.get_mut(&target_lba).unwrap();
                                if obs.data.len() != BYTES_PER_SECTOR {
                                    ev.record_observation(
                                        &obs.data,
                                        false,
                                        EvidenceIndependence::NonVoting,
                                        obs.elapsed_ms,
                                    );
                                } else {
                                    let c2_flag = obs.c2_availability == C2Availability::Available
                                        && obs.c2_sector_alerts.first().copied().unwrap_or(false);
                                    ev.record_observation(
                                        &obs.data,
                                        c2_flag,
                                        independence,
                                        obs.elapsed_ms,
                                    );
                                }
                            }
                            Err(DriveError::MediaChanged { .. } | DriveError::Disconnected) => {
                                return Ok(interrupted_outcome(target_lba, Lba(raw_end)));
                            }
                            Err(DriveError::Timeout(_)) => {
                                evidence_map
                                    .get_mut(&target_lba)
                                    .unwrap()
                                    .record_read_failure(ProblemCause::ReadFailure, 1_000);
                            }
                            Err(_) => {
                                evidence_map
                                    .get_mut(&target_lba)
                                    .unwrap()
                                    .record_read_failure(ProblemCause::ReadFailure, 1);
                            }
                        }
                    }
                }
            }
        }

        let all_ranges = coalesce_problem_ranges(&problem_entries);
        let recovered: Vec<ProblemRange> = all_ranges
            .iter()
            .filter(|r| r.outcome == ProblemOutcome::Recovered)
            .cloned()
            .collect();
        let unresolved: Vec<ProblemRange> = all_ranges
            .iter()
            .filter(|r| r.outcome == ProblemOutcome::Unresolved)
            .cloned()
            .collect();

        if any_unresolved {
            return Ok(TrackExtractionOutcome {
                result: ExtractionResult::Unresolved,
                pcm_bytes: None,
                pcm_sha256: None,
                min_independent_reads: 0,
                retries: total_retries,
                recovered,
                unresolved,
                test_and_copy_match: None,
                warnings,
            });
        }

        let trimmed = trim_raw_sector_bytes(&accepted_raw, &plan)?.to_vec();
        let sha = sha256_hex(&trimmed);
        let result = if !independent_available {
            ExtractionResult::RepeatedUnconfirmed
        } else if !recovered.is_empty() {
            ExtractionResult::RecoveredLocal
        } else {
            ExtractionResult::SecureLocal
        };

        Ok(TrackExtractionOutcome {
            result,
            pcm_bytes: Some(trimmed),
            pcm_sha256: Some(sha),
            min_independent_reads: if min_independent == u32::MAX {
                0
            } else {
                min_independent
            },
            retries: total_retries,
            recovered,
            unresolved: Vec::new(),
            test_and_copy_match: None,
            warnings,
        })
    }

    fn ingest_window_observation(
        &self,
        obs: &Observation,
        payload_start: Lba,
        payload_count: u32,
        evidence_map: &mut BTreeMap<Lba, SectorEvidence>,
        prev_tail: &mut BTreeMap<Lba, Vec<u8>>,
        independent_available: bool,
    ) -> Result<(), Box<TrackExtractionOutcome>> {
        let expected_bytes = (obs.sector_count as usize) * BYTES_PER_SECTOR;
        if obs.data.len() != expected_bytes {
            // Short/malformed transfer: mark payload sectors as short transfer (non-voting) so recovery splits them.
            for idx in 0..payload_count {
                let lba = Lba(payload_start.0 + idx as i32);
                if let Some(ev) = evidence_map.get_mut(&lba) {
                    ev.record_observation(
                        &[],
                        false,
                        EvidenceIndependence::NonVoting,
                        obs.elapsed_ms,
                    );
                }
            }
            return Ok(());
        }

        let independence = classify_independence(obs, independent_available);

        // 1. Verify overlap sectors against previous window tail (ADR-04 §1 & §3).
        // Overlap never creates votes; mismatch invalidates neighbouring boundary sectors!
        let mut overlap_mismatch = false;
        for idx in 0..obs.sector_count {
            let lba = Lba(obs.actual_start_lba.0 + idx as i32);
            if lba < payload_start {
                let slice = &obs.data
                    [(idx as usize) * BYTES_PER_SECTOR..(idx as usize + 1) * BYTES_PER_SECTOR];
                if let Some(prev) = prev_tail.get(&lba)
                    && prev.as_slice() != slice
                {
                    overlap_mismatch = true;
                    if let Some(ev) = evidence_map.get_mut(&lba) {
                        ev.mark_overlap_mismatch();
                    }
                }
            }
        }

        // 2. Record payload sectors as observations
        let mut next_tail = BTreeMap::new();
        for idx in 0..obs.sector_count {
            let lba = Lba(obs.actual_start_lba.0 + idx as i32);
            let slice =
                &obs.data[(idx as usize) * BYTES_PER_SECTOR..(idx as usize + 1) * BYTES_PER_SECTOR];

            if lba >= payload_start && lba.0 < payload_start.0 + payload_count as i32 {
                let c2_flag = obs.c2_availability == C2Availability::Available
                    && obs
                        .c2_sector_alerts
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(false);
                if let Some(ev) = evidence_map.get_mut(&lba) {
                    if overlap_mismatch && lba == payload_start {
                        ev.mark_overlap_mismatch();
                    }
                    ev.record_observation(slice, c2_flag, independence, obs.elapsed_ms);
                }
                // Keep last `overlap_sectors` sectors for next window's overlap check
                if (payload_start.0 + payload_count as i32) - lba.0
                    <= self.config.overlap_sectors as i32
                {
                    next_tail.insert(lba, slice.to_vec());
                }
            }
        }
        *prev_tail = next_tail;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn perform_cache_eviction(
        &mut self,
        drive: &mut dyn Drive,
        snapshot: &DiscSnapshot,
        target_start: Lba,
        target_end: Lba,
        min_permitted: Lba,
        max_permitted_excl: Lba,
        sectors_needed: u32,
        max_read: u32,
        control: &ExtractionControl,
    ) -> Result<(), Box<TrackExtractionOutcome>> {
        let mut evicted = 0u32;

        // Read disjoint permitted audio sectors outside [target_start, target_end) until > cache_bound + margin.
        let disjoint_ranges = [
            (min_permitted.0, target_start.0.min(max_permitted_excl.0)),
            (target_end.0.max(min_permitted.0), max_permitted_excl.0),
        ];

        for (r_start, r_end) in disjoint_ranges {
            let mut cur = r_start;
            while cur < r_end && evicted < sectors_needed {
                if control.is_cancelled() {
                    return Err(Box::new(cancelled_outcome()));
                }
                let count = ((r_end - cur) as u32)
                    .min(max_read)
                    .min(sectors_needed - evicted);
                let req = ReadRequest {
                    request_id: self.alloc_request_id(),
                    start_lba: Lba(cur),
                    sector_count: count,
                    expected_generation: snapshot.media_generation,
                    deadline_ms: 10_000,
                    flags: ReadFlags::default(),
                };
                match drive.read_once(req) {
                    Ok(_) => {
                        evicted += count;
                        cur += count as i32;
                    }
                    Err(DriveError::MediaChanged { .. } | DriveError::Disconnected) => {
                        return Err(Box::new(interrupted_outcome(Lba(cur), target_end)));
                    }
                    Err(_) => {
                        cur += count as i32;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Scheduler-assigned evidence independence (ADR-01 & ADR-04 §2).
/// Never counts hidden retries or suspected cache hits as independent votes!
fn classify_independence(obs: &Observation, independent_available: bool) -> EvidenceIndependence {
    if obs.provenance.hidden_retries_possible {
        return EvidenceIndependence::NonVoting;
    }
    if obs.provenance.served_from_cache_suspected {
        return EvidenceIndependence::RepeatedUnqualified;
    }
    if independent_available {
        EvidenceIndependence::Independent
    } else {
        EvidenceIndependence::RepeatedUnqualified
    }
}

fn unavailable_edge_outcome(
    track: &AudioTrackLayout,
    edge: &rcr_core::EdgeCheck,
) -> TrackExtractionOutcome {
    let mut warnings = Vec::new();
    if edge.missing_leading_frames > 0 {
        warnings.push(format!(
            "Track {:02} missing {} leading frames due to drive offset without lead-in overread (no silent padding applied)",
            track.number.get(),
            edge.missing_leading_frames
        ));
    }
    if edge.missing_trailing_frames > 0 {
        warnings.push(format!(
            "Track {:02} missing {} trailing frames due to drive offset without lead-out overread (no silent padding applied)",
            track.number.get(),
            edge.missing_trailing_frames
        ));
    }
    TrackExtractionOutcome {
        result: ExtractionResult::Unresolved,
        pcm_bytes: None,
        pcm_sha256: None,
        min_independent_reads: 0,
        retries: 0,
        recovered: Vec::new(),
        unresolved: vec![ProblemRange {
            start_lba: edge.raw_start_lba,
            end_lba_exclusive: edge.raw_end_lba_exclusive,
            cause: ProblemCause::UnavailableEdge,
            attempts: 0,
            outcome: ProblemOutcome::Unresolved,
        }],
        test_and_copy_match: None,
        warnings,
    }
}

fn unresolved_single_range(
    start: Lba,
    end: Lba,
    cause: ProblemCause,
    attempts: u32,
) -> TrackExtractionOutcome {
    TrackExtractionOutcome {
        result: ExtractionResult::Unresolved,
        pcm_bytes: None,
        pcm_sha256: None,
        min_independent_reads: 0,
        retries: 0,
        recovered: Vec::new(),
        unresolved: vec![ProblemRange {
            start_lba: start,
            end_lba_exclusive: end,
            cause,
            attempts,
            outcome: ProblemOutcome::Unresolved,
        }],
        test_and_copy_match: None,
        warnings: vec![format!(
            "Unresolved range LBA {}..{}: {:?}",
            start.0, end.0, cause
        )],
    }
}

fn interrupted_outcome(start: Lba, end: Lba) -> TrackExtractionOutcome {
    TrackExtractionOutcome {
        result: ExtractionResult::Interrupted,
        pcm_bytes: None,
        pcm_sha256: None,
        min_independent_reads: 0,
        retries: 0,
        recovered: Vec::new(),
        unresolved: vec![ProblemRange {
            start_lba: start,
            end_lba_exclusive: end,
            cause: ProblemCause::MediaChanged,
            attempts: 0,
            outcome: ProblemOutcome::Unresolved,
        }],
        test_and_copy_match: None,
        warnings: vec!["Extraction interrupted by media change or drive disconnect".into()],
    }
}

fn cancelled_outcome() -> TrackExtractionOutcome {
    TrackExtractionOutcome {
        result: ExtractionResult::Cancelled,
        pcm_bytes: None,
        pcm_sha256: None,
        min_independent_reads: 0,
        retries: 0,
        recovered: Vec::new(),
        unresolved: Vec::new(),
        test_and_copy_match: None,
        warnings: vec!["Extraction cancelled by user".into()],
    }
}
