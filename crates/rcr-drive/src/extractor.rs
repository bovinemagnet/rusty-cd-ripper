use crate::evidence_store::EvidenceStore;
use rcr_core::{
    AudioTrackLayout, BYTES_PER_FRAME, BYTES_PER_SECTOR, C2Availability, CachePolicy, DiscSnapshot,
    Drive, DriveError, EvidenceIndependence, ExtractionMode, ExtractionResult, Lba, NextAction,
    Observation, OffsetReadPlan, ProblemCause, ProblemOutcome, ProblemRange, ReadFlags,
    ReadRequest, SectorEvidence, SectorPolicy, SecurePolicyConfig, SecureSectorPolicy,
    StreamingSha256, coalesce_problem_ranges, plan_offset_read,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::NamedTempFile;
use thiserror::Error;

const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("drive error: {0}")]
    Drive(#[from] DriveError),
    #[error("unit calculation error: {0}")]
    Unit(#[from] rcr_core::UnitError),
    #[error("spool I/O error: {0}")]
    Io(#[from] std::io::Error),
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

/// Summary of an individual Test & Copy cycle (ADR-04 §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleSummary {
    pub cycle: u32,
    pub result: ExtractionResult,
    pub pcm_sha256: Option<String>,
    pub retries: u32,
    pub min_independent_reads: u32,
}

#[derive(Debug, Clone)]
pub struct TrackExtractionOutcome {
    pub result: ExtractionResult,
    /// Private bounded-RAM disk spool containing canonical trimmed PCM bytes (auto-cleaned on Drop).
    pub pcm_spool: Option<Arc<NamedTempFile>>,
    pub pcm_byte_len: Option<u64>,
    pub pcm_sha256: Option<String>,
    pub min_independent_reads: u32,
    pub retries: u32,
    pub recovered: Vec<ProblemRange>,
    pub unresolved: Vec<ProblemRange>,
    pub test_and_copy_match: Option<bool>,
    pub cycle_summaries: Vec<CycleSummary>,
    pub warnings: Vec<String>,
}

impl TrackExtractionOutcome {
    pub fn has_pcm(&self) -> bool {
        self.pcm_spool.is_some()
    }

    /// Stream canonical trimmed PCM bytes from the private disk spool in bounded chunks.
    pub fn stream_pcm_chunks<E, F>(&self, chunk_bytes: usize, mut on_chunk: F) -> Result<(), E>
    where
        F: FnMut(&[u8]) -> Result<(), E>,
        E: From<std::io::Error>,
    {
        let Some(ref spool) = self.pcm_spool else {
            return Err(E::from(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no PCM spool present on extraction outcome",
            )));
        };
        let mut f = File::open(spool.path())?;
        let aligned_chunk = (chunk_bytes.max(BYTES_PER_FRAME) / BYTES_PER_FRAME) * BYTES_PER_FRAME;
        let mut buf = vec![0u8; aligned_chunk];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            on_chunk(&buf[..n])?;
        }
        Ok(())
    }

    /// Convenience helper (primarily for tests) to read the spooled PCM bytes into memory.
    pub fn read_pcm_bytes(&self) -> Option<Vec<u8>> {
        let spool = self.pcm_spool.as_ref()?;
        std::fs::read(spool.path()).ok()
    }
}

pub type ProgressCallback<'a> = &'a mut dyn FnMut(u32, u32, u32, bool);

/// Compact 4-byte per-sector state keeping an 80-minute track under ~1.5 MiB RAM (PRD §7 Resources; ADR-04 §1).
/// Candidate audio for disputed sectors is held in a bounded disk-backed store.
#[derive(Debug, Clone, Copy, Default)]
struct CompactSectorState {
    has_pass_a_bytes: bool,
    indep_clean_votes: u8,
    unqual_clean_votes: u8,
    disputed: bool,
}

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
                // ADR-04 §7: Two fresh complete Secure cycles into two separate disk spools with monotonic progress.
                let mut pass1_cb = |done: u32, total: u32, attempts: u32, retrying: bool| {
                    if let Some(cb) = progress.as_mut() {
                        cb(done / 2, total, attempts, retrying);
                    }
                };
                let mut p1_opt: Option<ProgressCallback<'_>> = Some(&mut pass1_cb);
                let pass1 =
                    self.extract_secure_cycle(drive, snapshot, track, control, &mut p1_opt)?;
                if !pass1.result.is_publishable_pcm() {
                    return Ok(pass1);
                }

                let mut pass2_cb = |done: u32, total: u32, attempts: u32, retrying: bool| {
                    if let Some(cb) = progress.as_mut() {
                        cb(total / 2 + done / 2, total, attempts, retrying);
                    }
                };
                let mut p2_opt: Option<ProgressCallback<'_>> = Some(&mut pass2_cb);
                let pass2 =
                    self.extract_secure_cycle(drive, snapshot, track, control, &mut p2_opt)?;
                if !pass2.result.is_publishable_pcm() {
                    return Ok(pass2);
                }

                let same_hash = pass1.pcm_sha256 == pass2.pcm_sha256;
                let same_len = pass1.pcm_byte_len == pass2.pcm_byte_len;
                let same_bytes = if same_hash && same_len {
                    match (&pass1.pcm_spool, &pass2.pcm_spool) {
                        (Some(s1), Some(s2)) => {
                            files_equal_streaming(s1.path(), s2.path(), control)?
                        }
                        _ => false,
                    }
                } else {
                    false
                };

                let cycle_summaries = vec![
                    CycleSummary {
                        cycle: 1,
                        result: pass1.result,
                        pcm_sha256: pass1.pcm_sha256.clone(),
                        retries: pass1.retries,
                        min_independent_reads: pass1.min_independent_reads,
                    },
                    CycleSummary {
                        cycle: 2,
                        result: pass2.result,
                        pcm_sha256: pass2.pcm_sha256.clone(),
                        retries: pass2.retries,
                        min_independent_reads: pass2.min_independent_reads,
                    },
                ];

                let mut warnings = pass1.warnings;
                warnings.extend(pass2.warnings);
                let mut recovered = pass1.recovered;
                recovered.extend(pass2.recovered);

                // Drop pass1 spool immediately after streaming byte comparison!
                drop(pass1.pcm_spool);

                if same_hash && same_len && same_bytes {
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
                        pcm_spool: pass2.pcm_spool,
                        pcm_byte_len: pass2.pcm_byte_len,
                        pcm_sha256: pass2.pcm_sha256,
                        min_independent_reads: pass1
                            .min_independent_reads
                            .saturating_add(pass2.min_independent_reads),
                        retries: pass1.retries.saturating_add(pass2.retries),
                        recovered,
                        unresolved: Vec::new(),
                        test_and_copy_match: Some(true),
                        cycle_summaries,
                        warnings,
                    })
                } else {
                    warnings.push(
                        "Test & Copy mismatch: two complete Secure cycles produced differing PCM"
                            .into(),
                    );
                    Ok(TrackExtractionOutcome {
                        result: ExtractionResult::Unresolved,
                        pcm_spool: None,
                        pcm_byte_len: None,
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
                        cycle_summaries,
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

        // Stream directly into a private disk spool with exact on-the-fly offset trimming (O(1) RAM!).
        let mut pcm_spool = NamedTempFile::new()?;
        let mut sha = StreamingSha256::new();
        let trim_start_bytes = (plan.trim_leading_frames as u64) * (BYTES_PER_FRAME as u64);
        let output_bytes = (plan.output_frames as u64) * (BYTES_PER_FRAME as u64);
        let trim_end_bytes = trim_start_bytes + output_bytes;
        let mut raw_offset: u64 = 0;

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
                    let chunk_start = raw_offset;
                    let chunk_end = raw_offset + (obs.data.len() as u64);
                    let overlap_start = chunk_start.max(trim_start_bytes);
                    let overlap_end = chunk_end.min(trim_end_bytes);
                    if overlap_start < overlap_end {
                        let s = (overlap_start - chunk_start) as usize;
                        let e = (overlap_end - chunk_start) as usize;
                        let trimmed_slice = &obs.data[s..e];
                        pcm_spool.as_file_mut().write_all(trimmed_slice)?;
                        sha.update(trimmed_slice);
                    }
                    raw_offset = chunk_end;

                    cursor += count as i32;
                    done += count;
                    if let Some(cb) = progress.as_mut() {
                        cb(done, total_sectors, 1, false);
                    }
                }
                Err(
                    DriveError::MediaChanged { .. }
                    | DriveError::NoMedia
                    | DriveError::Disconnected,
                ) => {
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

        pcm_spool.as_file_mut().flush()?;
        let sha_hex = sha.finalize_hex();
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
            pcm_spool: Some(Arc::new(pcm_spool)),
            pcm_byte_len: Some(output_bytes),
            pcm_sha256: Some(sha_hex),
            min_independent_reads: 0,
            retries: 0,
            recovered: Vec::new(),
            unresolved: Vec::new(),
            test_and_copy_match: None,
            cycle_summaries: Vec::new(),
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

        // Private raw spool file on disk (Pass A writes sequentially; Pass B compares window-by-window;
        // Recovery patches any disputed sectors in-place). Zero full-track RAM allocation!
        let mut pass_a_spool = tempfile::tempfile()?;
        pass_a_spool.set_len((total_sectors as u64) * (BYTES_PER_SECTOR as u64))?;

        let mut states = vec![CompactSectorState::default(); total_sectors as usize];
        let mut disputed_map = EvidenceStore::new()?;

        let max_read = profile.caps.max_sectors_per_read.max(1);
        let payload_window = self.config.window_sectors.min(max_read);
        let overlap = self
            .config
            .overlap_sectors
            .min(payload_window.saturating_sub(1));

        // --- PASS A: Sequential read with overlap verification -> stream to `pass_a_spool` ---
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
                    self.ingest_pass_a_window(
                        &obs,
                        Lba(cursor),
                        effective_payload,
                        raw_start,
                        &mut states,
                        &mut disputed_map,
                        &mut pass_a_spool,
                        &mut prev_tail,
                        independent_available,
                    )?;
                }
                Err(
                    DriveError::MediaChanged { .. }
                    | DriveError::NoMedia
                    | DriveError::Disconnected,
                ) => {
                    return Ok(interrupted_outcome(Lba(cursor), Lba(raw_end)));
                }
                Err(_) => {
                    for lba_i32 in cursor..(cursor + effective_payload as i32) {
                        let lba = Lba(lba_i32);
                        let idx = (lba_i32 - raw_start) as usize;
                        let ev = promote_to_disputed(
                            lba,
                            raw_start,
                            &mut states[idx],
                            &mut disputed_map,
                            &mut pass_a_spool,
                        )?;
                        ev.record_read_failure(ProblemCause::ReadFailure, 1);
                    }
                }
            }

            cursor += effective_payload as i32;
            done_a = (done_a + effective_payload).min(total_sectors);
            if let Some(cb) = progress.as_mut() {
                cb(done_a / 2, total_sectors, 1, false);
            }
        }

        // --- PASS B: Separate read schedule (with validated cache eviction if required) ---
        let mut pass_b_independent = independent_available;
        if requires_eviction && independent_available {
            match self.perform_cache_eviction(
                drive,
                snapshot,
                Lba(raw_start),
                Lba(raw_end),
                min_permitted,
                max_permitted_excl,
                eviction_sectors_needed,
                max_read,
                control,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    pass_b_independent = false;
                    independent_available = false;
                    warnings.push(
                        "Cache eviction could not read enough disjoint sectors before Pass B; downgrading Pass B from independent to repeated_unconfirmed"
                            .into(),
                    );
                }
                Err(err_outcome) => return Ok(*err_outcome),
            }
        }

        let mut pass_a_window_buf = vec![0u8; (payload_window as usize) * BYTES_PER_SECTOR];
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
                    self.ingest_pass_b_window(
                        &obs,
                        Lba(cursor_b),
                        payload_len,
                        raw_start,
                        &mut states,
                        &mut disputed_map,
                        &mut pass_a_spool,
                        &mut pass_a_window_buf,
                        pass_b_independent,
                    )?;
                }
                Err(
                    DriveError::MediaChanged { .. }
                    | DriveError::NoMedia
                    | DriveError::Disconnected,
                ) => {
                    return Ok(interrupted_outcome(Lba(cursor_b), Lba(raw_end)));
                }
                Err(_) => {
                    for lba_i32 in cursor_b..(cursor_b + payload_len as i32) {
                        let lba = Lba(lba_i32);
                        let idx = (lba_i32 - raw_start) as usize;
                        let ev = promote_to_disputed(
                            lba,
                            raw_start,
                            &mut states[idx],
                            &mut disputed_map,
                            &mut pass_a_spool,
                        )?;
                        ev.record_read_failure(ProblemCause::ReadFailure, 1);
                    }
                }
            }

            cursor_b += payload_len as i32;
            done_b = (done_b + payload_len).min(total_sectors);
            if let Some(cb) = progress.as_mut() {
                cb(total_sectors / 2 + done_b / 2, total_sectors, 2, false);
            }
        }

        // --- RECOVERY PHASE: Fast-path clean consensus; isolated rereads only for disputed/unsatisfied sectors ---
        let mut policy = SecureSectorPolicy {
            config: self.config.clone(),
            independent_rereads_available: independent_available,
            requires_eviction,
        };

        let mut problem_entries: BTreeMap<Lba, (ProblemCause, u32, ProblemOutcome)> =
            BTreeMap::new();
        let mut total_retries = 0u32;
        let mut min_independent = u32::MAX;
        let mut any_unresolved = false;
        let required_clean = self.config.clean_required_votes.min(u8::MAX as u32) as u8;

        for (idx, state_ref) in states.iter_mut().enumerate().take(total_sectors as usize) {
            let lba_i32 = raw_start + idx as i32;
            let lba = Lba(lba_i32);
            let st = *state_ref;

            // O(1) fast path: clean matching Pass A & Pass B bytes already stored in `pass_a_spool`!
            if !st.disputed && st.has_pass_a_bytes {
                if policy.independent_rereads_available && st.indep_clean_votes >= required_clean {
                    min_independent = min_independent.min(st.indep_clean_votes as u32);
                    continue;
                }
                if !policy.independent_rereads_available
                    && st.indep_clean_votes.saturating_add(st.unqual_clean_votes) >= required_clean
                {
                    min_independent = min_independent.min(st.indep_clean_votes as u32);
                    continue;
                }
            }

            // Ensure this sector is in `disputed_map` for full SecureSectorPolicy evaluation.
            promote_to_disputed(
                lba,
                raw_start,
                state_ref,
                &mut disputed_map,
                &mut pass_a_spool,
            )?;

            let mut ev = disputed_map.take(&lba)?;

            loop {
                if control.is_cancelled() {
                    return Ok(cancelled_outcome());
                }
                control.wait_while_paused();

                let action = policy.next(&ev);

                match action {
                    NextAction::Accept(bytes) => {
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
                        // Patch winning sector bytes directly into `pass_a_spool` at this sector's slot!
                        write_sector_to_spool(&mut pass_a_spool, idx, &bytes)?;
                        // Reclaim RAM immediately once this disputed sector is resolved!
                        break;
                    }
                    NextAction::Unresolved(cause) => {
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

                        let mut reread_independent = independent_available;
                        if require_eviction && independent_available {
                            match self.perform_cache_eviction(
                                drive,
                                snapshot,
                                target_lba,
                                Lba(target_lba.0 + 1),
                                min_permitted,
                                max_permitted_excl,
                                eviction_sectors_needed,
                                max_read,
                                control,
                            ) {
                                Ok(true) => {}
                                Ok(false) => {
                                    reread_independent = false;
                                    independent_available = false;
                                    policy.independent_rereads_available = false;
                                    let msg = "Cache eviction could not read enough disjoint sectors during recovery; downgrading reread from independent to repeated_unconfirmed";
                                    if !warnings.iter().any(|w| w == msg) {
                                        warnings.push(msg.into());
                                    }
                                }
                                Err(err_outcome) => return Ok(*err_outcome),
                            }
                        }

                        // ADR-04 §3: On overlap mismatch, read with neighboring guard sectors (clamped to permitted bounds)
                        // and verify continuity with neighboring clean spool sectors before accepting a vote!
                        let use_guard_read = ev.had_overlap_mismatch && max_read >= 3;
                        let (req_start, req_count) = if use_guard_read {
                            let gs = (target_lba.0 - 1).max(min_permitted.0);
                            let ge = (target_lba.0 + 2).min(max_permitted_excl.0);
                            (Lba(gs), ((ge - gs) as u32).max(1))
                        } else {
                            (target_lba, 1)
                        };
                        let target_rel = (target_lba.0 - req_start.0) as usize;

                        let req = ReadRequest {
                            request_id: self.alloc_request_id(),
                            start_lba: req_start,
                            sector_count: req_count,
                            expected_generation: snapshot.media_generation,
                            deadline_ms: 10_000,
                            flags: ReadFlags {
                                request_c2: true,
                                force_unit_access: true,
                            },
                        };

                        match drive.read_once(req) {
                            Ok(obs) => {
                                let expected_len = (req_count as usize) * BYTES_PER_SECTOR;
                                if obs.data.len() != expected_len {
                                    ev.record_observation(
                                        &obs.data,
                                        false,
                                        EvidenceIndependence::NonVoting,
                                        obs.elapsed_ms,
                                    );
                                } else {
                                    // Verify guard neighbor continuity when reading with guard sectors!
                                    let mut guard_ok = true;
                                    if use_guard_read {
                                        for gi in 0..(req_count as usize) {
                                            if gi == target_rel {
                                                continue;
                                            }
                                            let g_lba = req_start.0 + gi as i32;
                                            if g_lba >= raw_start && g_lba < raw_end {
                                                let g_sidx = (g_lba - raw_start) as usize;
                                                if g_sidx < idx
                                                    && !disputed_map.contains_key(&Lba(g_lba))
                                                    && let Ok(expected_guard) =
                                                        read_sector_from_spool(
                                                            &mut pass_a_spool,
                                                            g_sidx,
                                                        )
                                                {
                                                    let observed_guard = &obs.data[gi
                                                        * BYTES_PER_SECTOR
                                                        ..(gi + 1) * BYTES_PER_SECTOR];
                                                    if observed_guard != expected_guard.as_slice() {
                                                        guard_ok = false;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    let independence = if guard_ok {
                                        classify_independence(&obs, reread_independent)
                                    } else {
                                        EvidenceIndependence::NonVoting
                                    };
                                    let slice = &obs.data[target_rel * BYTES_PER_SECTOR
                                        ..(target_rel + 1) * BYTES_PER_SECTOR];
                                    let c2_flag = obs.c2_availability == C2Availability::Available
                                        && obs
                                            .c2_sector_alerts
                                            .get(target_rel)
                                            .copied()
                                            .unwrap_or(false);
                                    ev.record_observation(
                                        slice,
                                        c2_flag,
                                        independence,
                                        obs.elapsed_ms,
                                    );
                                }
                            }
                            Err(
                                DriveError::MediaChanged { .. }
                                | DriveError::NoMedia
                                | DriveError::Disconnected,
                            ) => {
                                return Ok(interrupted_outcome(target_lba, Lba(raw_end)));
                            }
                            Err(DriveError::Timeout(_)) => {
                                ev.record_read_failure(ProblemCause::ReadFailure, 1_000);
                            }
                            Err(_) => {
                                ev.record_read_failure(ProblemCause::ReadFailure, 1);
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
                pcm_spool: None,
                pcm_byte_len: None,
                pcm_sha256: None,
                min_independent_reads: 0,
                retries: total_retries,
                recovered,
                unresolved,
                test_and_copy_match: None,
                cycle_summaries: Vec::new(),
                warnings,
            });
        }

        // Stream canonical trimmed PCM from `pass_a_spool` into a clean `NamedTempFile` in 64 KiB chunks!
        let (pcm_spool, output_bytes, sha_hex) =
            stream_trim_raw_spool(&mut pass_a_spool, &plan, control)?;
        let result = if !independent_available {
            ExtractionResult::RepeatedUnconfirmed
        } else if !recovered.is_empty() {
            ExtractionResult::RecoveredLocal
        } else {
            ExtractionResult::SecureLocal
        };

        Ok(TrackExtractionOutcome {
            result,
            pcm_spool: Some(Arc::new(pcm_spool)),
            pcm_byte_len: Some(output_bytes),
            pcm_sha256: Some(sha_hex),
            min_independent_reads: if min_independent == u32::MAX {
                0
            } else {
                min_independent
            },
            retries: total_retries,
            recovered,
            unresolved: Vec::new(),
            test_and_copy_match: None,
            cycle_summaries: Vec::new(),
            warnings,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_pass_a_window(
        &self,
        obs: &Observation,
        payload_start: Lba,
        payload_count: u32,
        raw_start: i32,
        states: &mut [CompactSectorState],
        disputed_map: &mut EvidenceStore,
        pass_a_spool: &mut File,
        prev_tail: &mut BTreeMap<Lba, Vec<u8>>,
        independent_available: bool,
    ) -> Result<(), ExtractError> {
        let expected_bytes = (obs.sector_count as usize) * BYTES_PER_SECTOR;
        if obs.data.len() != expected_bytes {
            for idx in 0..payload_count {
                let lba = Lba(payload_start.0 + idx as i32);
                let sidx = (lba.0 - raw_start) as usize;
                let ev = promote_to_disputed(
                    lba,
                    raw_start,
                    &mut states[sidx],
                    disputed_map,
                    pass_a_spool,
                )?;
                ev.record_observation(&[], false, EvidenceIndependence::NonVoting, obs.elapsed_ms);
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
                    if lba.0 >= raw_start {
                        let sidx = (lba.0 - raw_start) as usize;
                        if sidx < states.len() {
                            let ev = promote_to_disputed(
                                lba,
                                raw_start,
                                &mut states[sidx],
                                disputed_map,
                                pass_a_spool,
                            )?;
                            ev.mark_overlap_mismatch();
                        }
                    }
                }
            }
        }

        // 2. Write payload sectors sequentially into `pass_a_spool` & update compact state.
        let mut next_tail = BTreeMap::new();
        for idx in 0..obs.sector_count {
            let lba = Lba(obs.actual_start_lba.0 + idx as i32);
            let slice =
                &obs.data[(idx as usize) * BYTES_PER_SECTOR..(idx as usize + 1) * BYTES_PER_SECTOR];

            if lba >= payload_start && lba.0 < payload_start.0 + payload_count as i32 {
                let sidx = (lba.0 - raw_start) as usize;
                let c2_flag = obs.c2_availability == C2Availability::Available
                    && obs
                        .c2_sector_alerts
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(false);

                let boundary_mismatch = overlap_mismatch && lba == payload_start;
                if boundary_mismatch
                    || c2_flag
                    || independence == EvidenceIndependence::NonVoting
                    || states[sidx].disputed
                {
                    let ev = promote_to_disputed(
                        lba,
                        raw_start,
                        &mut states[sidx],
                        disputed_map,
                        pass_a_spool,
                    )?;
                    if boundary_mismatch {
                        ev.mark_overlap_mismatch();
                    }
                    ev.record_observation(slice, c2_flag, independence, obs.elapsed_ms);
                } else {
                    write_sector_to_spool(pass_a_spool, sidx, slice)?;
                    states[sidx].has_pass_a_bytes = true;
                    match independence {
                        EvidenceIndependence::Independent => {
                            states[sidx].indep_clean_votes =
                                states[sidx].indep_clean_votes.saturating_add(1);
                        }
                        EvidenceIndependence::RepeatedUnqualified => {
                            states[sidx].unqual_clean_votes =
                                states[sidx].unqual_clean_votes.saturating_add(1);
                        }
                        EvidenceIndependence::NonVoting => {}
                    }
                }

                // Keep last `overlap_sectors` sectors for next window's overlap check (<= 8 KiB)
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
    fn ingest_pass_b_window(
        &self,
        obs: &Observation,
        payload_start: Lba,
        payload_count: u32,
        raw_start: i32,
        states: &mut [CompactSectorState],
        disputed_map: &mut EvidenceStore,
        pass_a_spool: &mut File,
        pass_a_window_buf: &mut [u8],
        pass_b_independent: bool,
    ) -> Result<(), ExtractError> {
        let expected_bytes = (obs.sector_count as usize) * BYTES_PER_SECTOR;
        if obs.data.len() != expected_bytes {
            for idx in 0..payload_count {
                let lba = Lba(payload_start.0 + idx as i32);
                let sidx = (lba.0 - raw_start) as usize;
                let ev = promote_to_disputed(
                    lba,
                    raw_start,
                    &mut states[sidx],
                    disputed_map,
                    pass_a_spool,
                )?;
                ev.record_observation(&[], false, EvidenceIndependence::NonVoting, obs.elapsed_ms);
            }
            return Ok(());
        }

        let independence = classify_independence(obs, pass_b_independent);
        let first_sidx = (payload_start.0 - raw_start) as usize;
        let window_byte_len = (payload_count as usize) * BYTES_PER_SECTOR;
        pass_a_spool.seek(SeekFrom::Start(
            (first_sidx as u64) * (BYTES_PER_SECTOR as u64),
        ))?;
        pass_a_spool.read_exact(&mut pass_a_window_buf[..window_byte_len])?;

        for idx in 0..obs.sector_count {
            let lba = Lba(obs.actual_start_lba.0 + idx as i32);
            if lba >= payload_start && lba.0 < payload_start.0 + payload_count as i32 {
                let rel_idx = (lba.0 - payload_start.0) as usize;
                let sidx = first_sidx + rel_idx;
                let pass_b_slice = &obs.data
                    [(idx as usize) * BYTES_PER_SECTOR..(idx as usize + 1) * BYTES_PER_SECTOR];
                let pass_a_slice = &pass_a_window_buf
                    [rel_idx * BYTES_PER_SECTOR..(rel_idx + 1) * BYTES_PER_SECTOR];

                let c2_flag = obs.c2_availability == C2Availability::Available
                    && obs
                        .c2_sector_alerts
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(false);

                if !states[sidx].disputed
                    && states[sidx].has_pass_a_bytes
                    && !c2_flag
                    && independence != EvidenceIndependence::NonVoting
                    && pass_a_slice == pass_b_slice
                {
                    match independence {
                        EvidenceIndependence::Independent => {
                            states[sidx].indep_clean_votes =
                                states[sidx].indep_clean_votes.saturating_add(1);
                        }
                        EvidenceIndependence::RepeatedUnqualified => {
                            states[sidx].unqual_clean_votes =
                                states[sidx].unqual_clean_votes.saturating_add(1);
                        }
                        EvidenceIndependence::NonVoting => {}
                    }
                } else {
                    let ev = promote_to_disputed(
                        lba,
                        raw_start,
                        &mut states[sidx],
                        disputed_map,
                        pass_a_spool,
                    )?;
                    ev.record_observation(pass_b_slice, c2_flag, independence, obs.elapsed_ms);
                }
            }
        }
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
    ) -> Result<bool, Box<TrackExtractionOutcome>> {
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
                    Ok(obs) if obs.data.len() == (count as usize) * BYTES_PER_SECTOR => {
                        evicted += count;
                        cur += count as i32;
                    }
                    Ok(_) => {
                        cur += count as i32;
                    }
                    Err(
                        DriveError::MediaChanged { .. }
                        | DriveError::NoMedia
                        | DriveError::Disconnected,
                    ) => {
                        return Err(Box::new(interrupted_outcome(Lba(cur), target_end)));
                    }
                    Err(_) => {
                        cur += count as i32;
                    }
                }
            }
        }
        Ok(evicted >= sectors_needed)
    }
}

fn write_sector_to_spool(spool: &mut File, sector_idx: usize, bytes: &[u8]) -> std::io::Result<()> {
    spool.seek(SeekFrom::Start(
        (sector_idx as u64) * (BYTES_PER_SECTOR as u64),
    ))?;
    spool.write_all(bytes)
}

fn read_sector_from_spool(
    spool: &mut File,
    sector_idx: usize,
) -> std::io::Result<[u8; BYTES_PER_SECTOR]> {
    let mut buf = [0u8; BYTES_PER_SECTOR];
    spool.seek(SeekFrom::Start(
        (sector_idx as u64) * (BYTES_PER_SECTOR as u64),
    ))?;
    spool.read_exact(&mut buf)?;
    Ok(buf)
}

fn promote_to_disputed<'a>(
    lba: Lba,
    raw_start: i32,
    state: &mut CompactSectorState,
    disputed_map: &'a mut EvidenceStore,
    pass_a_spool: &mut File,
) -> std::io::Result<&'a mut SectorEvidence> {
    if !disputed_map.contains_key(&lba) {
        let mut ev = SectorEvidence::new(lba);
        if state.has_pass_a_bytes {
            let sidx = (lba.0 - raw_start) as usize;
            let bytes = read_sector_from_spool(pass_a_spool, sidx)?;
            for _ in 0..state.indep_clean_votes {
                ev.record_observation(&bytes, false, EvidenceIndependence::Independent, 0);
            }
            for _ in 0..state.unqual_clean_votes {
                ev.record_observation(&bytes, false, EvidenceIndependence::RepeatedUnqualified, 0);
            }
        }
        state.disputed = true;
        disputed_map.insert(lba, ev)?;
    }
    disputed_map.get_mut(&lba)
}

fn stream_trim_raw_spool(
    raw_spool: &mut File,
    plan: &OffsetReadPlan,
    control: &ExtractionControl,
) -> Result<(NamedTempFile, u64, String), ExtractError> {
    let trim_start_bytes = (plan.trim_leading_frames as u64) * (BYTES_PER_FRAME as u64);
    let output_bytes = (plan.output_frames as u64) * (BYTES_PER_FRAME as u64);
    raw_spool.seek(SeekFrom::Start(trim_start_bytes))?;

    let mut out = NamedTempFile::new()?;
    let mut sha = StreamingSha256::new();
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut remaining = output_bytes;
    while remaining > 0 {
        control.wait_while_paused();
        if control.is_cancelled() {
            return Err(ExtractError::Cancelled);
        }
        let to_read = remaining.min(buf.len() as u64) as usize;
        raw_spool.read_exact(&mut buf[..to_read])?;
        out.as_file_mut().write_all(&buf[..to_read])?;
        sha.update(&buf[..to_read]);
        remaining -= to_read as u64;
    }
    out.as_file_mut().flush()?;
    Ok((out, output_bytes, sha.finalize_hex()))
}

fn files_equal_streaming(
    a: &std::path::Path,
    b: &std::path::Path,
    control: &ExtractionControl,
) -> Result<bool, ExtractError> {
    let mut fa = File::open(a)?;
    let mut fb = File::open(b)?;
    let mut ba = vec![0u8; STREAM_CHUNK_BYTES];
    let mut bb = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        control.wait_while_paused();
        if control.is_cancelled() {
            return Err(ExtractError::Cancelled);
        }
        let na = fa.read(&mut ba)?;
        let nb = fb.read(&mut bb)?;
        if na != nb {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
        if ba[..na] != bb[..nb] {
            return Ok(false);
        }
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
        pcm_spool: None,
        pcm_byte_len: None,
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
        cycle_summaries: Vec::new(),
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
        pcm_spool: None,
        pcm_byte_len: None,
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
        cycle_summaries: Vec::new(),
        warnings: vec![format!(
            "Unresolved range LBA {}..{}: {:?}",
            start.0, end.0, cause
        )],
    }
}

fn interrupted_outcome(start: Lba, end: Lba) -> TrackExtractionOutcome {
    TrackExtractionOutcome {
        result: ExtractionResult::Interrupted,
        pcm_spool: None,
        pcm_byte_len: None,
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
        cycle_summaries: Vec::new(),
        warnings: vec!["Extraction interrupted by media change or drive disconnect".into()],
    }
}

fn cancelled_outcome() -> TrackExtractionOutcome {
    TrackExtractionOutcome {
        result: ExtractionResult::Cancelled,
        pcm_spool: None,
        pcm_byte_len: None,
        pcm_sha256: None,
        min_independent_reads: 0,
        retries: 0,
        recovered: Vec::new(),
        unresolved: Vec::new(),
        test_and_copy_match: None,
        cycle_summaries: Vec::new(),
        warnings: vec!["Extraction cancelled by user".into()],
    }
}
