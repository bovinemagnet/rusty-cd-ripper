use crate::journal::{ArtifactIntentRecord, JobRecord, Journal, JournalError, TrackRunRecord};
use crate::publish::{
    FailPoint, PublishError, cleanup_stale_temp_files, preflight_capacity_for_paths,
    publish_bytes_no_clobber, publish_file_no_clobber, publish_file_no_clobber_cancellable,
    publish_manifest_snapshot, resolve_safe_destination, verify_job_owns_directory,
};
use chrono::Utc;
use rcr_audio::{
    AudioCodec, AudioError, CueTrackEntry, Encoder, FlacEncoder, Mp3Encoder, Mp3Preset, PcmSpool,
    TrackTags, WavEncoder, generate_per_file_cue, read_tags_from_lossless,
    recheck_lossless_artifact, stream_decode_lossless_frames, verify_lossless_against_source,
    verify_mp3_derivative,
};
use rcr_core::{
    AccurateRipChecksums, AccurateRipManifest, AlbumMetadata, ApplicationManifest,
    ArtifactManifest, BYTES_PER_FRAME, DiscManifest, Drive, DriveError, DriveManifest, EventKind,
    ExtractionManifest, ExtractionMode, ExtractionResult, FileRecheckStatus, FileValidationOutcome,
    JobEvent, JobPhase, MANIFEST_SCHEMA_VERSION, NamingTemplate, POLICY_VERSION, ProblemOutcome,
    ProgressCoalescer, ReverificationEntry, ReverificationRecord, RipManifestV1,
    SecurePolicyConfig, SelectionManifest, SettingsManifest, TrackManifest, TrackNumber,
    accuraterip_disc_id, musicbrainz_disc_id, plan_album_paths, render_text_report, sha256_hex,
};
use rcr_drive::{ExtractionControl, TrackExtractor};
use rcr_providers::{
    AccurateRipPressing, compare_track_against_pressings, offline_accuraterip_manifest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("drive '{0}' is busy with another active job (FR-01 single-job lock)")]
    DriveBusy(String),
    #[error("eject blocked while extraction is active on drive '{0}'")]
    EjectBlockedWhileReading(String),
    #[error("session identity mismatch on resume: {0}")]
    SessionIdentityMismatch(String),
    #[error("job '{0}' not found in journal")]
    JobNotFound(String),
    #[error("invalid selection: {0}")]
    InvalidSelection(String),
    #[error("drive error: {0}")]
    Drive(#[from] DriveError),
    #[error("extraction error: {0}")]
    Extract(#[from] rcr_drive::ExtractError),
    #[error("audio error: {0}")]
    Audio(#[from] AudioError),
    #[error("naming error: {0}")]
    Naming(#[from] rcr_core::NamingError),
    #[error("unit error: {0}")]
    Unit(#[from] rcr_core::UnitError),
    #[error("journal error: {0}")]
    Journal(#[from] JournalError),
    #[error("publish error: {0}")]
    Publish(#[from] PublishError),
    #[error("manifest error: {0}")]
    Manifest(#[from] rcr_core::ManifestError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Exclusive per-drive lock registry preventing concurrent jobs or app-initiated eject during reads (FR-01, PRD §3).
#[derive(Clone, Default)]
pub struct DriveLockRegistry {
    active_drives: Arc<Mutex<HashSet<String>>>,
}

impl DriveLockRegistry {
    pub fn try_lock(&self, drive_id: &str) -> Result<DriveLockGuard, AppError> {
        let mut set = self.active_drives.lock().unwrap();
        if !set.insert(drive_id.to_string()) {
            return Err(AppError::DriveBusy(drive_id.to_string()));
        }
        Ok(DriveLockGuard {
            drive_id: drive_id.to_string(),
            registry: self.clone(),
        })
    }

    pub fn is_locked(&self, drive_id: &str) -> bool {
        self.active_drives.lock().unwrap().contains(drive_id)
    }

    pub fn guard_eject(&self, drive_id: &str) -> Result<(), AppError> {
        if self.is_locked(drive_id) {
            return Err(AppError::EjectBlockedWhileReading(drive_id.to_string()));
        }
        Ok(())
    }
}

pub struct DriveLockGuard {
    drive_id: String,
    registry: DriveLockRegistry,
}

impl Drop for DriveLockGuard {
    fn drop(&mut self) {
        self.registry
            .active_drives
            .lock()
            .unwrap()
            .remove(&self.drive_id);
    }
}

#[derive(Debug, Clone)]
pub struct RipRequest {
    pub mode: ExtractionMode,
    pub targets: Vec<AudioCodec>,
    pub archive_root: PathBuf,
    /// Optional sibling WAV root when both FLAC and WAV are requested (PRD §6).
    pub wav_root: Option<PathBuf>,
    /// Optional portable MP3 root (PRD §6).
    pub portable_root: Option<PathBuf>,
    pub selected_tracks: Option<Vec<TrackNumber>>,
    pub metadata: Option<AlbumMetadata>,
    pub naming: NamingTemplate,
    pub offline: bool,
    pub policy_config: SecurePolicyConfig,
    /// Optional synthetic AccurateRip pressings for offline/CI verification tests.
    pub synthetic_accuraterip_pressings: Option<Vec<AccurateRipPressing>>,
    /// Simulated free disk space for capacity preflight testing.
    pub simulated_free_bytes: Option<u64>,
    /// Crash injection failpoint for ADR-08 crash-recovery testing.
    pub fail_point: FailPoint,
    /// Optional existing job ID to resume / retry failed tracks.
    pub resume_job_id: Option<String>,
    /// If true, simulate/extract without writing final audio files (for `rcr simulate`).
    pub dry_run_no_publish: bool,
    /// Deterministic fault injection for MP3 derivative failure tests (FR-09, PRD §7).
    pub simulate_mp3_failure: bool,
    /// Optional toggle for writing cover art sidecar (`cover.jpg`/`cover.png`) alongside audio (FR-12; default true).
    pub write_cover_sidecar: bool,
    /// Optional directory for retaining failed/interrupted track diagnostic snapshots under a bounded quota (ADR-08 §5).
    pub failed_spool_dir: Option<PathBuf>,
    /// Maximum total bytes retained under `failed_spool_dir` (default 512 MiB, ADR-08 §5).
    pub failed_spool_quota_bytes: u64,
}

impl RipRequest {
    pub fn default_secure_flac(archive_root: PathBuf) -> Self {
        Self {
            mode: ExtractionMode::Secure,
            targets: vec![AudioCodec::Flac],
            archive_root,
            wav_root: None,
            portable_root: None,
            selected_tracks: None,
            metadata: None,
            naming: NamingTemplate::default(),
            offline: true,
            policy_config: SecurePolicyConfig::default(),
            synthetic_accuraterip_pressings: None,
            simulated_free_bytes: None,
            fail_point: FailPoint::None,
            resume_job_id: None,
            dry_run_no_publish: false,
            simulate_mp3_failure: false,
            write_cover_sidecar: true,
            failed_spool_dir: None,
            failed_spool_quota_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Frozen output and extraction choices. Fault injection and transient UI controls are excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct JobSettings {
    mode: ExtractionMode,
    targets: Vec<AudioCodec>,
    archive_root: PathBuf,
    wav_root: PathBuf,
    portable_root: PathBuf,
    selected_tracks: Vec<TrackNumber>,
    metadata: AlbumMetadata,
    naming: NamingTemplate,
    policy: SecurePolicyConfig,
    write_cover_sidecar: bool,
    dry_run_no_publish: bool,
}

#[derive(Debug, Clone)]
pub struct RipOutcome {
    pub job_id: String,
    pub manifest: RipManifestV1,
    pub archive_dir: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub cue_path: Option<PathBuf>,
    pub portable_dir: Option<PathBuf>,
    pub portable_errors: Vec<String>,
    pub events: Vec<JobEvent>,
}

/// Shared application service powering BOTH `rcr-cli` and `rcr-desktop` (ADR-01, FR-17).
pub struct RipService {
    journal: Journal,
    locks: DriveLockRegistry,
}

impl RipService {
    pub fn new(journal: Journal) -> Self {
        Self {
            journal,
            locks: DriveLockRegistry::default(),
        }
    }

    pub fn with_locks(journal: Journal, locks: DriveLockRegistry) -> Self {
        Self { journal, locks }
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    pub fn locks(&self) -> &DriveLockRegistry {
        &self.locks
    }

    pub fn resume_request(&self, job_id: &str) -> Result<RipRequest, AppError> {
        let job = self
            .journal
            .get_job(job_id)?
            .ok_or_else(|| AppError::JobNotFound(job_id.into()))?;
        let settings: JobSettings =
            serde_json::from_str(job.settings_json.as_deref().ok_or_else(|| {
                AppError::SessionIdentityMismatch(
                    "legacy job has no frozen settings; start a new job".into(),
                )
            })?)?;
        let mut req = RipRequest::default_secure_flac(settings.archive_root);
        req.mode = settings.mode;
        req.targets = settings.targets;
        req.wav_root = Some(settings.wav_root);
        req.portable_root = Some(settings.portable_root);
        req.selected_tracks = Some(settings.selected_tracks);
        req.metadata = Some(settings.metadata);
        req.naming = settings.naming;
        req.policy_config = settings.policy;
        req.write_cover_sidecar = settings.write_cover_sidecar;
        req.dry_run_no_publish = settings.dry_run_no_publish;
        req.resume_job_id = Some(job_id.into());
        Ok(req)
    }

    pub fn safe_eject(&self, drive: &mut dyn Drive) -> Result<(), AppError> {
        self.locks.guard_eject(drive.id())?;
        drive.eject()?;
        Ok(())
    }

    /// Execute a full or partial rip (or resume/retry an interrupted job) with full journaling,
    /// independent decode validation, atomic no-clobber commit, CUE, text report, and Manifest v1!
    pub fn run_rip(
        &self,
        drive: &mut dyn Drive,
        req: &RipRequest,
        control: &ExtractionControl,
        mut on_event: Option<&mut dyn FnMut(&JobEvent)>,
    ) -> Result<RipOutcome, AppError> {
        let _drive_guard = self.locks.try_lock(drive.id())?;
        if control.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let mut last_event = None;
        let mut forward = |ev: &JobEvent| {
            last_event = Some(ev.clone());
            if let Some(cb) = on_event.as_mut() {
                cb(ev);
            }
        };
        let result = self.run_rip_inner(drive, req, control, Some(&mut forward));
        if matches!(
            &result,
            Err(AppError::Cancelled
                | AppError::Extract(rcr_drive::ExtractError::Cancelled)
                | AppError::Audio(AudioError::Cancelled)
                | AppError::Publish(PublishError::Cancelled))
        ) {
            if let Some(mut ev) = last_event {
                self.journal.update_job_status(
                    &ev.job_id,
                    JobPhase::Cancelled,
                    None,
                    false,
                    false,
                    None,
                )?;
                for mut run in self.journal.get_track_runs(&ev.job_id)? {
                    if matches!(
                        run.phase,
                        JobPhase::Reading
                            | JobPhase::Comparing
                            | JobPhase::Accepted
                            | JobPhase::Encoding
                            | JobPhase::Validating
                            | JobPhase::Publishing
                            | JobPhase::Retrying
                    ) {
                        run.phase = JobPhase::Cancelled;
                        run.result = Some(ExtractionResult::Cancelled);
                        self.journal.upsert_track_run(&run)?;
                    }
                }
                ev.seq += 1;
                ev.timestamp_utc = Utc::now();
                ev.track = None;
                ev.kind = EventKind::JobFinished {
                    phase: JobPhase::Cancelled,
                    complete: false,
                };
                self.journal
                    .append_event(&ev.job_id, ev.seq, &serde_json::to_string(&ev)?)?;
                if let Some(cb) = on_event.as_mut() {
                    cb(&ev);
                }
            }
            return Err(AppError::Cancelled);
        }
        result
    }

    fn run_rip_inner(
        &self,
        drive: &mut dyn Drive,
        req: &RipRequest,
        control: &ExtractionControl,
        mut on_event: Option<&mut dyn FnMut(&JobEvent)>,
    ) -> Result<RipOutcome, AppError> {
        let profile = drive.profile();
        // Never overwrite a calibrated/known profile in SQLite with an uncalibrated default profile!
        let existing_profile = self
            .journal
            .get_drive_profile(&profile.key.canonical_id())
            .ok()
            .flatten();
        let should_upsert = match existing_profile {
            None => true,
            Some(ref saved) => profile.offset.is_known() || !saved.offset.is_known(),
        };
        if should_upsert {
            self.journal.upsert_drive_profile(&profile)?;
        }

        let snapshot = drive.inspect()?;
        let layout = &snapshot.layout;
        let mb_disc_id = musicbrainz_disc_id(layout)?;
        let ar_disc_id = accuraterip_disc_id(layout)?;

        let all_audio_tracks: Vec<TrackNumber> =
            layout.audio_tracks.iter().map(|t| t.number).collect();
        let selected_tracks = match &req.selected_tracks {
            Some(sel) => {
                if sel.is_empty() || sel.iter().copied().collect::<HashSet<_>>().len() != sel.len()
                {
                    return Err(AppError::InvalidSelection(
                        "select at least one track, without duplicates".into(),
                    ));
                }
                for &t in sel {
                    if layout.track(t).is_none() {
                        return Err(AppError::InvalidSelection(format!(
                            "track {} not present on disc",
                            t.get()
                        )));
                    }
                }
                sel.clone()
            }
            _ => all_audio_tracks.clone(),
        };
        let omitted_tracks: Vec<TrackNumber> = all_audio_tracks
            .iter()
            .copied()
            .filter(|t| !selected_tracks.contains(t))
            .collect();
        let full_disc = omitted_tracks.is_empty();

        let metadata = req
            .metadata
            .clone()
            .unwrap_or_else(|| AlbumMetadata::fallback(&mb_disc_id, &all_audio_tracks));

        // Plan primary lossless paths & sibling WAV / portable MP3 roots (PRD §6)
        let has_flac = req.targets.contains(&AudioCodec::Flac);
        let has_wav = req.targets.contains(&AudioCodec::Wav);
        let primary_lossless = if has_flac {
            AudioCodec::Flac
        } else if has_wav {
            AudioCodec::Wav
        } else {
            AudioCodec::Flac
        };

        let primary_plan = plan_album_paths(
            &req.naming,
            &metadata,
            &selected_tracks,
            primary_lossless.extension(),
        )?;
        let archive_album_dir = req.archive_root.join(&primary_plan.album_rel_dir);
        let sibling_wav_root = req.wav_root.clone().unwrap_or_else(|| {
            req.archive_root
                .parent()
                .unwrap_or(&req.archive_root)
                .join("WAV")
        });
        let portable_root_resolved = req.portable_root.clone().unwrap_or_else(|| {
            req.archive_root
                .parent()
                .unwrap_or(&req.archive_root)
                .join("Portable")
        });

        let settings = JobSettings {
            mode: req.mode,
            targets: req.targets.clone(),
            archive_root: std::path::absolute(&req.archive_root)?,
            wav_root: std::path::absolute(&sibling_wav_root)?,
            portable_root: std::path::absolute(&portable_root_resolved)?,
            selected_tracks: selected_tracks.clone(),
            metadata: metadata.clone(),
            naming: req.naming.clone(),
            policy: req.policy_config.clone(),
            write_cover_sidecar: req.write_cover_sidecar,
            dry_run_no_publish: req.dry_run_no_publish,
        };

        // Preflight capacity check (PRD §7: never assume FLAC compression savings; 2x PCM for Test & Copy)
        let total_selected_frames: u64 = selected_tracks
            .iter()
            .filter_map(|&tn| layout.track(tn))
            .map(|t| t.frames)
            .sum();
        let pcm_bytes_total = total_selected_frames * (BYTES_PER_FRAME as u64);
        // Includes raw/corrected spools, spilled candidate evidence, and staged copies.
        let spool_multiplier = match req.mode {
            ExtractionMode::TestAndCopy => 9u64,
            ExtractionMode::Secure => 8u64,
            ExtractionMode::Burst => 3u64,
        };
        let required_capacity =
            pcm_bytes_total.saturating_mul(spool_multiplier + req.targets.len().max(1) as u64);
        let scratch_dir_probe = std::env::temp_dir();
        let mut preflight_paths: Vec<&Path> =
            vec![scratch_dir_probe.as_path(), req.archive_root.as_path()];
        if has_flac && has_wav {
            preflight_paths.push(sibling_wav_root.as_path());
        }
        if req.targets.iter().any(|c| matches!(c, AudioCodec::Mp3(_))) {
            preflight_paths.push(portable_root_resolved.as_path());
        }
        preflight_capacity_for_paths(
            &preflight_paths,
            required_capacity,
            req.simulated_free_bytes,
        )?;

        // Check resume identity or create a new job (FR-16, ADR-08 §4)
        let (job_id, existing_completed_tracks, existing_artifacts_by_track) = if let Some(
            ref resume_id,
        ) =
            req.resume_job_id
        {
            let prev = self
                .journal
                .get_job(resume_id)?
                .ok_or_else(|| AppError::JobNotFound(resume_id.clone()))?;
            if prev.toc_fingerprint != layout.toc_fingerprint {
                return Err(AppError::SessionIdentityMismatch(
                    "inserted disc TOC fingerprint differs from original session".into(),
                ));
            }
            let prev_profile: rcr_core::DriveProfile =
                serde_json::from_str(&prev.drive_profile_json)?;
            if prev_profile.key != profile.key
                || prev_profile.caps != profile.caps
                || prev_profile.offset.effective_frames() != profile.offset.effective_frames()
                || prev_profile.offset.source() != profile.offset.source()
                || prev_profile.offset.is_known() != profile.offset.is_known()
                || prev_profile.engine_version != profile.engine_version
            {
                return Err(AppError::SessionIdentityMismatch(
                        "drive identity, correction, or capability evidence changed since original session".into(),
                    ));
            }
            if prev.mode != req.mode {
                return Err(AppError::SessionIdentityMismatch(
                    "extraction mode changed on resume".into(),
                ));
            }

            let saved_settings: JobSettings =
                serde_json::from_str(prev.settings_json.as_deref().ok_or_else(|| {
                    AppError::SessionIdentityMismatch(
                        "legacy job has no frozen settings; start a new job".into(),
                    )
                })?)?;
            if saved_settings != settings {
                return Err(AppError::SessionIdentityMismatch(
                        "settings changed; restore the original selection, metadata, targets, paths, and policy before resuming".into(),
                    ));
            }
            if prev.pcm_anchor_sha256.is_none() {
                return Err(AppError::SessionIdentityMismatch(
                    "original disc identity could not be confirmed; start a new job".into(),
                ));
            }

            // Reconcile any orphaned temp files from a crash during publication!
            if archive_album_dir.exists() {
                cleanup_stale_temp_files(&archive_album_dir);
            }

            // Verify distributed PCM anchor if present (ADR-08 §4: TOC alone cannot distinguish pressings!)
            if let Some(ref expected_anchor) = prev.pcm_anchor_sha256 {
                let current_anchor = compute_disc_pcm_anchor(drive, &snapshot)?;
                if &current_anchor != expected_anchor {
                    return Err(AppError::SessionIdentityMismatch(
                        "disc PCM anchor mismatch: different pressing with identical TOC detected"
                            .into(),
                    ));
                }
            }

            let runs = self.journal.get_track_runs(resume_id)?;
            let mut completed_map: BTreeMap<TrackNumber, TrackRunRecord> = BTreeMap::new();
            for r in runs {
                if r.phase == JobPhase::Saved && r.pcm_sha256.is_some() {
                    completed_map.insert(r.track_number, r);
                }
            }
            let arts = self.journal.get_artifacts(resume_id)?;
            let mut arts_map: BTreeMap<TrackNumber, Vec<ArtifactIntentRecord>> = BTreeMap::new();
            for a in arts {
                arts_map.entry(a.track_number).or_default().push(a);
            }
            (resume_id.clone(), completed_map, arts_map)
        } else {
            let new_id = Uuid::new_v4().to_string();
            let now = Utc::now();
            let anchor = compute_disc_pcm_anchor(drive, &snapshot).ok();
            let rec = JobRecord {
                job_id: new_id.clone(),
                created_utc: now,
                updated_utc: now,
                drive_id: drive.id().to_string(),
                drive_profile_json: serde_json::to_string(&profile)?,
                toc_fingerprint: layout.toc_fingerprint.clone(),
                musicbrainz_disc_id: mb_disc_id.clone(),
                mode: req.mode,
                phase: JobPhase::Planned,
                archive_dir: archive_album_dir.display().to_string(),
                manifest_path: None,
                complete: false,
                complete_lossless_archive: false,
                pcm_anchor_sha256: anchor,
                settings_json: Some(serde_json::to_string(&settings)?),
            };
            self.journal.create_job(&rec)?;
            (new_id, BTreeMap::new(), BTreeMap::new())
        };

        let mut events_log: Vec<JobEvent> = Vec::new();
        let mut coalescer = ProgressCoalescer::new(snapshot.media_generation);
        let mut seq = 1u64;
        let mut emit = |track: Option<TrackNumber>, kind: EventKind| {
            let ev = JobEvent {
                job_id: job_id.clone(),
                media_generation: snapshot.media_generation,
                seq,
                timestamp_utc: Utc::now(),
                track,
                kind,
            };
            seq += 1;
            if coalescer.should_emit(&ev) {
                if let Ok(json) = serde_json::to_string(&ev) {
                    let _ = self.journal.append_event(&job_id, ev.seq, &json);
                }
                if let Some(cb) = on_event.as_mut() {
                    cb(&ev);
                }
                events_log.push(ev);
            }
        };

        emit(None, EventKind::JobStarted);

        let mut extractor = TrackExtractor::new(req.policy_config.clone());
        let mut track_manifests = Vec::with_capacity(selected_tracks.len());
        let mut all_warnings = Vec::new();
        let mut cue_entries: Vec<CueTrackEntry> = Vec::new();
        let mut portable_errors: Vec<String> = Vec::new();
        let mut portable_album_dir: Option<PathBuf> = None;
        let mut portable_artifacts: Vec<serde_json::Value> = Vec::new();
        let mut sibling_wav_album_dir: Option<PathBuf> = None;
        let mut sibling_wav_artifacts: BTreeMap<TrackNumber, ArtifactManifest> = BTreeMap::new();
        let mut sibling_wav_cue_entries: Vec<CueTrackEntry> = Vec::new();

        let staging_dir = tempfile::tempdir()?;
        let total_album_sectors: u32 = selected_tracks
            .iter()
            .filter_map(|&tn| layout.track(tn))
            .map(|t| t.sector_count())
            .sum();
        let mut album_sectors_done = 0u32;

        if layout.possible_hidden_track_one_audio {
            all_warnings.push(
                "Track 01 starts after LBA 0 (possible hidden track one audio; HTOA extraction deferred)"
                    .into(),
            );
        }

        // Pre-check no-clobber destinations across primary Archive, sibling WAV, Portable, and sidecars when NOT resuming (FR-13)
        if !req.dry_run_no_publish && req.resume_job_id.is_none() {
            for &tn in &selected_tracks {
                let rel_file = &primary_plan
                    .track_rel_paths
                    .iter()
                    .find(|(n, _)| *n == tn)
                    .unwrap()
                    .1;
                let dest = resolve_safe_destination(
                    &req.archive_root,
                    &primary_plan.album_rel_dir,
                    rel_file,
                )?;
                if dest.exists() {
                    return Err(AppError::Publish(PublishError::TargetAlreadyExists(dest)));
                }
            }
            for sidecar in ["album.rip.json", "album.rip.txt", "album.cue"] {
                let sp = archive_album_dir.join(sidecar);
                if sp.exists() {
                    return Err(AppError::Publish(PublishError::TargetAlreadyExists(sp)));
                }
            }
            if has_flac && has_wav {
                let wav_plan = plan_album_paths(&req.naming, &metadata, &selected_tracks, "wav")?;
                for &tn in &selected_tracks {
                    let rel_file = &wav_plan
                        .track_rel_paths
                        .iter()
                        .find(|(n, _)| *n == tn)
                        .unwrap()
                        .1;
                    let dest = resolve_safe_destination(
                        &sibling_wav_root,
                        &wav_plan.album_rel_dir,
                        rel_file,
                    )?;
                    if dest.exists() {
                        return Err(AppError::Publish(PublishError::TargetAlreadyExists(dest)));
                    }
                }
            }
            if req.targets.iter().any(|c| matches!(c, AudioCodec::Mp3(_))) {
                let mp3_plan = plan_album_paths(&req.naming, &metadata, &selected_tracks, "mp3")?;
                for &tn in &selected_tracks {
                    let rel_file = &mp3_plan
                        .track_rel_paths
                        .iter()
                        .find(|(n, _)| *n == tn)
                        .unwrap()
                        .1;
                    let dest = resolve_safe_destination(
                        &portable_root_resolved,
                        &mp3_plan.album_rel_dir,
                        rel_file,
                    )?;
                    if dest.exists() {
                        return Err(AppError::Publish(PublishError::TargetAlreadyExists(dest)));
                    }
                }
            }
        }

        let mut any_interrupted = false;
        let mut any_cancelled = false;
        let job_start_time = std::time::Instant::now();
        let total_disc_frames: u64 = layout.audio_tracks.iter().map(|t| t.frames).sum();
        let mut ctdb_calc = if full_disc {
            Some(rcr_core::CtdbDiscCrcCalculator::new(total_disc_frames))
        } else {
            None
        };
        let mut ctdb_all_tracks_fed = full_disc;

        for &track_num in &selected_tracks {
            let track = layout.track(track_num).unwrap();
            let rel_primary_file = &primary_plan
                .track_rel_paths
                .iter()
                .find(|(n, _)| *n == track_num)
                .unwrap()
                .1;

            // FR-16 Resume: If this track was ALREADY saved and its committed files still match hash on disk, skip optical re-read!
            if let Some(prev_run) = existing_completed_tracks.get(&track_num)
                && let Some(prev_arts) = existing_artifacts_by_track.get(&track_num)
            {
                let mut reconciled_archive_artifacts = Vec::new();
                let mut reconciled_wav_artifact: Option<ArtifactManifest> = None;
                let mut all_reconciled = !prev_arts.is_empty();
                let wav_album_dir = sibling_wav_root.join(&primary_plan.album_rel_dir);

                for art in prev_arts {
                    let base_dir = if art.root_kind == "wav" {
                        &wav_album_dir
                    } else if art.root_kind == "portable" {
                        continue;
                    } else {
                        &archive_album_dir
                    };
                    let candidate_path = base_dir.join(&art.relative_path);
                    if candidate_path.exists()
                        && let Some(ref exp_pcm) = art.expected_pcm_sha256
                        && let Ok(ver) =
                            verify_lossless_against_source(&candidate_path, exp_pcm, track.frames)
                        && ver.file_sha256 == art.expected_file_sha256
                    {
                        let _ = self
                            .journal
                            .mark_artifact_committed(&job_id, track_num, &art.codec);
                        let am = ArtifactManifest {
                            relative_path: art.relative_path.clone(),
                            codec: art.codec.clone(),
                            byte_length: ver.byte_length,
                            file_sha256: ver.file_sha256,
                            decoded_pcm_sha256: Some(ver.decoded_pcm_sha256),
                            validation_outcome: FileValidationOutcome::FileChecked,
                        };
                        if art.root_kind == "wav" {
                            reconciled_wav_artifact = Some(am);
                        } else {
                            reconciled_archive_artifacts.push(am);
                        }
                    } else {
                        all_reconciled = false;
                    }
                }
                if all_reconciled && !reconciled_archive_artifacts.is_empty() {
                    let t_meta = metadata.tracks.iter().find(|t| t.number == track_num);
                    let title = t_meta
                        .map(|t| t.title.value.clone())
                        .unwrap_or_else(|| format!("Track {:02}", track_num.get()));
                    let performer = t_meta
                        .map(|t| t.artist.value.clone())
                        .unwrap_or_else(|| metadata.album_artist.value.clone());
                    cue_entries.push(CueTrackEntry {
                        number: track_num,
                        relative_filename: rel_primary_file.to_string_lossy().to_string(),
                        title: title.clone(),
                        performer: performer.clone(),
                        isrc: track.isrc.clone(),
                    });
                    if let Some(wav_art) = reconciled_wav_artifact {
                        sibling_wav_album_dir = Some(wav_album_dir);
                        sibling_wav_cue_entries.push(CueTrackEntry {
                            number: track_num,
                            relative_filename: wav_art.relative_path.clone(),
                            title,
                            performer,
                            isrc: track.isrc.clone(),
                        });
                        sibling_wav_artifacts.insert(track_num, wav_art);
                    }

                    // Restore persisted evidence ranges (never fabricate/drop recovery history!)
                    let persisted_ranges = self
                        .journal
                        .get_evidence_ranges(&job_id, track_num)
                        .unwrap_or_default();
                    let mut restored_recovered = Vec::new();
                    let mut restored_unresolved = Vec::new();
                    for r in persisted_ranges {
                        if r.outcome == ProblemOutcome::Recovered {
                            restored_recovered.push(r);
                        } else {
                            restored_unresolved.push(r);
                        }
                    }

                    // Restore persisted AccurateRip local checksums if available
                    let restored_ar_local = match (&prev_run.ar_v1_hex, &prev_run.ar_v2_hex) {
                        (Some(v1s), Some(v2s)) => {
                            let v1 = u32::from_str_radix(v1s, 16).ok();
                            let v2 = u32::from_str_radix(v2s, 16).ok();
                            match (v1, v2) {
                                (Some(v1), Some(v2)) => Some(AccurateRipChecksums { v1, v2 }),
                                _ => None,
                            }
                        }
                        _ => None,
                    };

                    track_manifests.push(TrackManifest {
                        number: track_num,
                        start_lba: track.start_lba,
                        end_lba_exclusive: track.end_lba_exclusive,
                        frames: track.frames,
                        pcm_sha256: prev_run.pcm_sha256.clone(),
                        peak_sample: prev_run.peak_sample,
                        extraction: ExtractionManifest {
                            mode: req.mode,
                            result: prev_run
                                .result
                                .unwrap_or(ExtractionResult::RepeatedUnconfirmed),
                            min_independent_reads: prev_run.min_independent_reads,
                            retries: prev_run.retries,
                            unresolved: restored_unresolved,
                            recovered: restored_recovered,
                            test_and_copy_match: prev_run.test_and_copy_match,
                        },
                        accurate_rip: offline_accuraterip_manifest(
                            restored_ar_local,
                            "resumed_from_verified",
                        ),
                        artifacts: reconciled_archive_artifacts,
                    });
                    album_sectors_done += track.sector_count();
                    ctdb_all_tracks_fed = false; // Resumed track not freshly streamed in this run
                    continue;
                }
            }

            emit(
                Some(track_num),
                EventKind::TrackPhaseChanged {
                    phase: JobPhase::Reading,
                },
            );
            self.journal.upsert_track_run(&TrackRunRecord {
                job_id: job_id.clone(),
                track_number: track_num,
                cycle: 1,
                phase: JobPhase::Reading,
                result: None,
                pcm_sha256: None,
                frames: track.frames,
                retries: 0,
                min_independent_reads: 0,
                peak_sample: None,
                ar_v1_hex: None,
                ar_v2_hex: None,
                test_and_copy_match: None,
            })?;

            let mut progress_cb = |done: u32, total: u32, attempts: u32, retrying: bool| {
                let elapsed_ms = job_start_time.elapsed().as_millis() as u64;
                let phase = if retrying {
                    JobPhase::Retrying
                } else {
                    JobPhase::Reading
                };
                let album_done = (album_sectors_done + done).min(total_album_sectors);
                let (speed_x, eta_ms) = rcr_core::compute_speed_and_stable_eta(
                    album_done,
                    total_album_sectors,
                    elapsed_ms,
                );
                emit(
                    Some(track_num),
                    EventKind::Progress {
                        phase,
                        track_sectors_done: done,
                        track_sectors_total: total,
                        album_sectors_done: album_done,
                        album_sectors_total: total_album_sectors,
                        attempts,
                        speed_x,
                        elapsed_ms,
                        eta_ms,
                    },
                );
            };

            let outcome = extractor.extract_track(
                drive,
                &snapshot,
                track,
                req.mode,
                control,
                Some(&mut progress_cb),
            )?;

            all_warnings.extend(outcome.warnings.clone());
            let mut combined_ranges = outcome.recovered.clone();
            combined_ranges.extend(outcome.unresolved.clone());
            self.journal
                .record_evidence_ranges(&job_id, track_num, &combined_ranges)?;

            if outcome.result == ExtractionResult::Interrupted {
                any_interrupted = true;
            }
            if outcome.result == ExtractionResult::Cancelled {
                any_cancelled = true;
            }

            if !outcome.result.is_publishable_pcm() {
                let term_phase = match outcome.result {
                    ExtractionResult::Interrupted => JobPhase::Interrupted,
                    ExtractionResult::Cancelled => JobPhase::Cancelled,
                    _ => JobPhase::Unresolved,
                };
                self.journal.upsert_track_run(&TrackRunRecord {
                    job_id: job_id.clone(),
                    track_number: track_num,
                    cycle: 1,
                    phase: term_phase,
                    result: Some(outcome.result),
                    pcm_sha256: None,
                    frames: track.frames,
                    retries: outcome.retries,
                    min_independent_reads: outcome.min_independent_reads,
                    peak_sample: None,
                    ar_v1_hex: None,
                    ar_v2_hex: None,
                    test_and_copy_match: outcome.test_and_copy_match,
                })?;

                if matches!(
                    outcome.result,
                    ExtractionResult::Unresolved | ExtractionResult::Interrupted
                ) && let Some(ref fdir) = req.failed_spool_dir
                    && req.failed_spool_quota_bytes > 0
                {
                    let _ = retain_failed_track_snapshot(
                        fdir,
                        req.failed_spool_quota_bytes,
                        &job_id,
                        track_num,
                        &outcome.unresolved,
                        &outcome.warnings,
                    );
                }
                ctdb_all_tracks_fed = false;
                track_manifests.push(TrackManifest {
                    number: track_num,
                    start_lba: track.start_lba,
                    end_lba_exclusive: track.end_lba_exclusive,
                    frames: track.frames,
                    pcm_sha256: None,
                    peak_sample: None,
                    extraction: ExtractionManifest {
                        mode: req.mode,
                        result: outcome.result,
                        min_independent_reads: outcome.min_independent_reads,
                        retries: outcome.retries,
                        unresolved: outcome.unresolved,
                        recovered: outcome.recovered,
                        test_and_copy_match: outcome.test_and_copy_match,
                    },
                    accurate_rip: offline_accuraterip_manifest(None, "extraction_unresolved"),
                    artifacts: Vec::new(),
                });
                emit(
                    Some(track_num),
                    EventKind::TrackCompleted {
                        result: outcome.result,
                        retries: outcome.retries,
                    },
                );
                if any_interrupted || any_cancelled {
                    break;
                }
                continue;
            }

            // Accepted PCM -> stream from bounded extractor spool into PcmSpool in 64 KiB chunks (O(1) RAM!),
            // computing canonical SHA-256, digital peak, and AccurateRip v1/v2 on the fly!
            let spool_path = staging_dir
                .path()
                .join(format!("track-{:02}.pcm", track_num.get()));
            let mut spool = PcmSpool::create(
                &spool_path,
                track.frames,
                track.is_first_audio,
                track.is_last_audio,
            )?;
            outcome.stream_pcm_chunks::<AudioError, _>(64 * 1024, |chunk| {
                if control.is_cancelled() {
                    return Err(AudioError::Cancelled);
                }
                if let Some(ref mut calc) = ctdb_calc {
                    calc.update_pcm_bytes(chunk);
                }
                spool.write_pcm_bytes(chunk)
            })?;
            let (pcm_sha256, ar_local) = spool.finalize()?;

            let ar_manifest: AccurateRipManifest =
                if let Some(ref pressings) = req.synthetic_accuraterip_pressings {
                    compare_track_against_pressings(
                        &ar_disc_id,
                        track_num.get(),
                        ar_local,
                        profile.offset.is_known(),
                        pressings,
                    )
                } else {
                    offline_accuraterip_manifest(
                        Some(ar_local),
                        if req.offline {
                            "offline"
                        } else {
                            "provider_disabled"
                        },
                    )
                };

            let mut artifacts = Vec::new();
            let tags =
                TrackTags::from_metadata(&metadata, track_num, layout.audio_tracks.len() as u8);

            if !req.dry_run_no_publish {
                emit(
                    Some(track_num),
                    EventKind::TrackPhaseChanged {
                        phase: JobPhase::Encoding,
                    },
                );

                // Encode and validate each requested target sequentially from the SAME accepted PCM spool (ADR-07)!
                for &codec in &req.targets {
                    if control.is_cancelled() {
                        return Err(AppError::Cancelled);
                    }
                    match codec {
                        AudioCodec::Flac | AudioCodec::Wav => {
                            let use_sibling_wav = codec == AudioCodec::Wav && has_flac;
                            let target_root = if use_sibling_wav {
                                req.wav_root.clone().unwrap_or_else(|| {
                                    req.archive_root
                                        .parent()
                                        .unwrap_or(&req.archive_root)
                                        .join("WAV")
                                })
                            } else {
                                req.archive_root.clone()
                            };
                            let plan = plan_album_paths(
                                &req.naming,
                                &metadata,
                                &selected_tracks,
                                codec.extension(),
                            )?;
                            let rel_file = &plan
                                .track_rel_paths
                                .iter()
                                .find(|(n, _)| *n == track_num)
                                .unwrap()
                                .1;

                            let staged_path = staging_dir.path().join(format!(
                                "staged-{:02}.{}",
                                track_num.get(),
                                codec.extension()
                            ));
                            let mut encoder: Box<dyn Encoder> = match codec {
                                AudioCodec::Flac => {
                                    Box::new(FlacEncoder::create(&staged_path, &tags)?)
                                }
                                AudioCodec::Wav => Box::new(WavEncoder::create(&staged_path)?),
                                AudioCodec::Mp3(_) => unreachable!(),
                            };
                            spool.stream_frames(4096, |frames| {
                                control.wait_while_paused();
                                if control.is_cancelled() {
                                    return Err(AudioError::Cancelled);
                                }
                                encoder.write_frames(frames)
                            })?;
                            let staged = encoder.finish_cancellable(&|| control.is_cancelled())?;

                            emit(
                                Some(track_num),
                                EventKind::TrackPhaseChanged {
                                    phase: JobPhase::Validating,
                                },
                            );

                            // FR-08: Always reopen & decode final staged lossless output and compare complete PCM!
                            let verified =
                                rcr_audio::verify::verify_lossless_against_source_cancellable(
                                    &staged.path,
                                    &pcm_sha256,
                                    track.frames,
                                    &|| control.is_cancelled(),
                                )?;

                            emit(
                                Some(track_num),
                                EventKind::TrackPhaseChanged {
                                    phase: JobPhase::Publishing,
                                },
                            );

                            if control.is_cancelled() {
                                return Err(AppError::Cancelled);
                            }

                            let dest = resolve_safe_destination(
                                &target_root,
                                &plan.album_rel_dir,
                                rel_file,
                            )?;

                            // Recheck destination capacity right before publishing each track (ADR-08 §1)
                            preflight_capacity_for_paths(
                                &[target_root.as_path()],
                                verified.byte_length,
                                req.simulated_free_bytes,
                            )?;

                            // Persist intent BEFORE atomic no-clobber commit (ADR-08 §2)
                            self.journal.record_artifact_intent(&ArtifactIntentRecord {
                                job_id: job_id.clone(),
                                track_number: track_num,
                                codec: codec.name().into(),
                                root_kind: if use_sibling_wav { "wav" } else { "archive" }.into(),
                                relative_path: rel_file.to_string_lossy().to_string(),
                                expected_file_sha256: verified.file_sha256.clone(),
                                expected_pcm_sha256: Some(verified.decoded_pcm_sha256.clone()),
                                byte_length: verified.byte_length,
                                committed: false,
                            })?;

                            publish_file_no_clobber_cancellable(
                                &staged.path,
                                &dest,
                                &verified.file_sha256,
                                req.resume_job_id.is_some(),
                                req.fail_point,
                                &|| control.is_cancelled(),
                            )?;

                            self.journal.mark_artifact_committed(
                                &job_id,
                                track_num,
                                codec.name(),
                            )?;

                            let art = ArtifactManifest {
                                relative_path: rel_file.to_string_lossy().to_string(),
                                codec: codec.name().into(),
                                byte_length: verified.byte_length,
                                file_sha256: verified.file_sha256,
                                decoded_pcm_sha256: Some(verified.decoded_pcm_sha256),
                                validation_outcome: FileValidationOutcome::FileChecked,
                            };
                            if use_sibling_wav {
                                sibling_wav_album_dir = Some(target_root.join(&plan.album_rel_dir));
                                sibling_wav_artifacts.insert(track_num, art);
                                let t_meta = metadata.tracks.iter().find(|t| t.number == track_num);
                                sibling_wav_cue_entries.push(CueTrackEntry {
                                    number: track_num,
                                    relative_filename: rel_file.to_string_lossy().to_string(),
                                    title: t_meta
                                        .map(|t| t.title.value.clone())
                                        .unwrap_or_else(|| format!("Track {:02}", track_num.get())),
                                    performer: t_meta
                                        .map(|t| t.artist.value.clone())
                                        .unwrap_or_else(|| metadata.album_artist.value.clone()),
                                    isrc: track.isrc.clone(),
                                });
                            } else {
                                artifacts.push(art);
                            }
                        }
                        AudioCodec::Mp3(preset) => {
                            // FR-09: Portable MP3 failure MUST NOT invalidate the lossless archive!
                            if req.simulate_mp3_failure {
                                let msg = format!(
                                    "Portable MP3 ({}) failed for track {:02} (lossless archive intact): simulated MP3 encoder failure",
                                    preset.label(),
                                    track_num.get()
                                );
                                all_warnings.push(msg.clone());
                                portable_errors.push(msg);
                            } else {
                                let port_root = req.portable_root.clone().unwrap_or_else(|| {
                                    req.archive_root
                                        .parent()
                                        .unwrap_or(&req.archive_root)
                                        .join("Portable")
                                });
                                match encode_and_publish_mp3_from_spool(
                                    &spool,
                                    track.frames,
                                    track_num,
                                    preset,
                                    &tags,
                                    &metadata,
                                    &req.naming,
                                    &selected_tracks,
                                    &port_root,
                                    staging_dir.path(),
                                    req.resume_job_id.is_some(),
                                    control,
                                ) {
                                    Ok((dir, rel_mp3, sha, bytes, decoded_frames)) => {
                                        portable_album_dir = Some(dir);
                                        portable_artifacts.push(serde_json::json!({
                                            "trackNumber": track_num.get(),
                                            "preset": preset.label(),
                                            "relativePath": rel_mp3,
                                            "fileSha256": sha,
                                            "byteLength": bytes,
                                            "decodedFrames": decoded_frames,
                                            "bitExact": false,
                                        }));
                                    }
                                    Err(err) => {
                                        if control.is_cancelled() {
                                            return Err(AppError::Cancelled);
                                        }
                                        let msg = format!(
                                            "Portable MP3 ({}) failed for track {:02} (lossless archive intact): {err}",
                                            preset.label(),
                                            track_num.get()
                                        );
                                        all_warnings.push(msg.clone());
                                        portable_errors.push(msg);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if control.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let t_meta = metadata.tracks.iter().find(|t| t.number == track_num);
            cue_entries.push(CueTrackEntry {
                number: track_num,
                relative_filename: rel_primary_file.to_string_lossy().to_string(),
                title: t_meta
                    .map(|t| t.title.value.clone())
                    .unwrap_or_else(|| format!("Track {:02}", track_num.get())),
                performer: t_meta
                    .map(|t| t.artist.value.clone())
                    .unwrap_or_else(|| metadata.album_artist.value.clone()),
                isrc: track.isrc.clone(),
            });

            for cyc in &outcome.cycle_summaries {
                self.journal.upsert_track_run(&TrackRunRecord {
                    job_id: job_id.clone(),
                    track_number: track_num,
                    cycle: cyc.cycle,
                    phase: JobPhase::Saved,
                    result: Some(cyc.result),
                    pcm_sha256: cyc.pcm_sha256.clone(),
                    frames: track.frames,
                    retries: cyc.retries,
                    min_independent_reads: cyc.min_independent_reads,
                    peak_sample: Some(spool.peak_sample()),
                    ar_v1_hex: Some(ar_local.v1_hex()),
                    ar_v2_hex: Some(ar_local.v2_hex()),
                    test_and_copy_match: outcome.test_and_copy_match,
                })?;
            }
            self.journal.upsert_track_run(&TrackRunRecord {
                job_id: job_id.clone(),
                track_number: track_num,
                cycle: 1,
                phase: JobPhase::Saved,
                result: Some(outcome.result),
                pcm_sha256: Some(pcm_sha256.clone()),
                frames: track.frames,
                retries: outcome.retries,
                min_independent_reads: outcome.min_independent_reads,
                peak_sample: Some(spool.peak_sample()),
                ar_v1_hex: Some(ar_local.v1_hex()),
                ar_v2_hex: Some(ar_local.v2_hex()),
                test_and_copy_match: outcome.test_and_copy_match,
            })?;

            track_manifests.push(TrackManifest {
                number: track_num,
                start_lba: track.start_lba,
                end_lba_exclusive: track.end_lba_exclusive,
                frames: track.frames,
                pcm_sha256: Some(pcm_sha256),
                peak_sample: Some(spool.peak_sample()),
                extraction: ExtractionManifest {
                    mode: req.mode,
                    result: outcome.result,
                    min_independent_reads: outcome.min_independent_reads,
                    retries: outcome.retries,
                    unresolved: outcome.unresolved,
                    recovered: outcome.recovered,
                    test_and_copy_match: outcome.test_and_copy_match,
                },
                accurate_rip: ar_manifest,
                artifacts,
            });

            album_sectors_done += track.sector_count();
            emit(
                Some(track_num),
                EventKind::TrackCompleted {
                    result: outcome.result,
                    retries: outcome.retries,
                },
            );
        }

        if control.is_cancelled() && !any_cancelled {
            return Err(AppError::Cancelled);
        }

        let mut backends = BTreeMap::new();
        backends.insert("drive".into(), drive.id().to_string());
        backends.insert("flac".into(), "rcr-flac-stream-v1".into());
        backends.insert("decoder".into(), "symphonia-0.5.5".into());

        let mut manifest = RipManifestV1 {
            schema_version: MANIFEST_SCHEMA_VERSION.into(),
            job_id: job_id.clone(),
            created_utc: Utc::now(),
            application: ApplicationManifest {
                name: "Rusty CD Ripper".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                policy_version: POLICY_VERSION.into(),
                backends,
            },
            drive: DriveManifest {
                vendor: profile.key.vendor.clone(),
                model: profile.key.model.clone(),
                firmware: profile.key.firmware.clone(),
                transport: format!("{:?}", profile.key.transport).to_lowercase(),
                usb_bridge: profile.key.usb_bridge.clone(),
                offset_frames: if profile.offset.is_known() {
                    Some(profile.offset.effective_frames())
                } else {
                    None
                },
                offset_units: "stereo_sample_frames".into(),
                offset_source: profile.offset.source().as_str().into(),
                cache_policy: profile.caps.cache_policy.label().into(),
                qualified_for_secure: profile.qualified_for_secure(),
            },
            disc: DiscManifest {
                raw_toc: snapshot.raw_toc.clone(),
                audio_lead_out_lba: layout.audio_lead_out_lba,
                music_brainz_disc_id: mb_disc_id.clone(),
                accurate_rip_disc_id: Some(ar_disc_id.formatted()),
                ctdb_toc_id: rcr_core::ctdb_toc_id(layout).ok(),
                ctdb_disc_crc32: if ctdb_all_tracks_fed {
                    ctdb_calc.map(|c| c.finish_hex().0)
                } else {
                    None
                },
                release_mbid: metadata.release_mbid.clone(),
                medium_position: metadata.medium_position,
                catalog_number: metadata.catalog_number.clone(),
                barcode: metadata.barcode.clone(),
            },
            settings: SettingsManifest {
                mode: req.mode,
                requested_targets: req
                    .targets
                    .iter()
                    .filter(|c| !(has_flac && **c == AudioCodec::Wav))
                    .map(|c| c.name().to_string())
                    .collect(),
                offline: req.offline,
            },
            selection: SelectionManifest {
                selected_tracks: selected_tracks.clone(),
                omitted_tracks,
                full_disc,
            },
            complete: false,
            complete_lossless_archive: false,
            tracks: track_manifests,
            warnings: all_warnings,
            reverifications: Vec::new(),
        };

        let all_selected_publishable = manifest.tracks.len() == selected_tracks.len()
            && manifest
                .tracks
                .iter()
                .all(|t| t.extraction.result.is_publishable_pcm());
        manifest.complete = full_disc && all_selected_publishable;
        manifest.complete_lossless_archive = manifest.compute_complete_lossless_archive();
        manifest.validate()?;

        let mut manifest_path = None;
        let mut report_path = None;
        let mut cue_path = None;

        if !req.dry_run_no_publish && !any_cancelled {
            if control.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            std::fs::create_dir_all(&archive_album_dir)?;
            let is_resuming = req.resume_job_id.is_some();
            let archive_job_owned =
                verify_job_owns_directory(&archive_album_dir, &job_id, is_resuming)?;

            // Optional cover sidecar (FR-12: toggleable via `write_cover_sidecar`)
            if req.write_cover_sidecar
                && let Some(ref cover) = metadata.cover_art
            {
                let ext = match cover.mime_type.as_str() {
                    "image/png" => "png",
                    "image/webp" => "webp",
                    _ => "jpg",
                };
                let cover_dest = archive_album_dir.join(format!("cover.{ext}"));
                let _ = publish_bytes_no_clobber(&cover.data, &cover_dest, archive_job_owned);
            }

            // FR-14: Emit per-disc CUE ONLY for a complete lossless set!
            if manifest.complete
                && cue_entries.len() == layout.audio_tracks.len()
                && let Ok(cue_text) =
                    generate_per_file_cue(&metadata, &mb_disc_id, &cue_entries, true)
            {
                let cp = archive_album_dir.join("album.cue");
                publish_bytes_no_clobber(cue_text.as_bytes(), &cp, archive_job_owned)?;
                cue_path = Some(cp);
            }

            // Human-readable report (`album.rip.txt`)
            let report_text = render_text_report(&manifest);
            let rp = archive_album_dir.join("album.rip.txt");
            publish_bytes_no_clobber(report_text.as_bytes(), &rp, archive_job_owned)?;
            report_path = Some(rp);

            // Authoritative Manifest v1 (`album.rip.json`) published LAST (ADR-08 §3)!
            let mp = archive_album_dir.join("album.rip.json");
            if control.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            publish_manifest_snapshot(&manifest, &mp, req.fail_point)?;
            manifest_path = Some(mp);

            // PRD §6: Sibling WAV root gets its own self-contained relative manifest, CUE, and report!
            if let Some(ref wdir) = sibling_wav_album_dir
                && !sibling_wav_artifacts.is_empty()
            {
                std::fs::create_dir_all(wdir)?;
                let wav_job_owned = verify_job_owns_directory(wdir, &job_id, is_resuming)?;
                let mut wav_manifest = manifest.clone();
                wav_manifest.settings.requested_targets = vec!["wav".into()];
                for tm in &mut wav_manifest.tracks {
                    tm.artifacts = sibling_wav_artifacts
                        .get(&tm.number)
                        .cloned()
                        .into_iter()
                        .collect();
                }
                wav_manifest.complete_lossless_archive =
                    wav_manifest.compute_complete_lossless_archive();
                wav_manifest.validate()?;
                if wav_manifest.complete
                    && sibling_wav_cue_entries.len() == layout.audio_tracks.len()
                    && let Ok(wcue) = generate_per_file_cue(
                        &metadata,
                        &mb_disc_id,
                        &sibling_wav_cue_entries,
                        true,
                    )
                {
                    publish_bytes_no_clobber(
                        wcue.as_bytes(),
                        &wdir.join("album.cue"),
                        wav_job_owned,
                    )?;
                }
                let wreport = render_text_report(&wav_manifest);
                publish_bytes_no_clobber(
                    wreport.as_bytes(),
                    &wdir.join("album.rip.txt"),
                    wav_job_owned,
                )?;
                publish_manifest_snapshot(
                    &wav_manifest,
                    &wdir.join("album.rip.json"),
                    FailPoint::None,
                )?;
            }

            // PRD §6: Separate derivative manifest under the portable root linking back to source job!
            if let Some(ref pdir) = portable_album_dir
                && !portable_artifacts.is_empty()
            {
                let pmanifest = serde_json::json!({
                    "schemaVersion": "1.0",
                    "sourceJobId": job_id,
                    "createdUtc": Utc::now().to_rfc3339(),
                    "musicBrainzDiscId": mb_disc_id,
                    "releaseMbid": metadata.release_mbid,
                    "artifacts": portable_artifacts,
                });
                if let Ok(bytes) = serde_json::to_vec_pretty(&pmanifest) {
                    let ppath = pdir.join("portable.rip.json");
                    let allow_replace_portable = if ppath.exists() {
                        std::fs::read_to_string(&ppath)
                            .ok()
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .and_then(|v| v.get("sourceJobId")?.as_str().map(|id| id == job_id))
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    let _ = publish_bytes_no_clobber(&bytes, &ppath, allow_replace_portable);
                }
            }
        }

        let final_phase = if any_cancelled {
            JobPhase::Cancelled
        } else if any_interrupted {
            JobPhase::Interrupted
        } else if manifest
            .tracks
            .iter()
            .any(|t| t.extraction.result == ExtractionResult::Unresolved)
        {
            JobPhase::Unresolved
        } else {
            JobPhase::Saved
        };

        self.journal.update_job_status(
            &job_id,
            final_phase,
            manifest_path.as_ref().and_then(|p| p.to_str()),
            manifest.complete,
            manifest.complete_lossless_archive,
            None,
        )?;

        emit(
            None,
            EventKind::JobFinished {
                phase: final_phase,
                complete: manifest.complete,
            },
        );

        Ok(RipOutcome {
            job_id,
            manifest,
            archive_dir: archive_album_dir,
            manifest_path,
            report_path,
            cue_path,
            portable_dir: portable_album_dir,
            portable_errors,
            events: events_log,
        })
    }

    /// Offline reverification of an archived manifest (`album.rip.json`) against files on disk (FR-17, PRD §3).
    /// Appends a `ReverificationRecord` without altering the original extraction record!
    pub fn verify_manifest_offline(
        &self,
        manifest_path: &Path,
        append_to_manifest: bool,
    ) -> Result<ReverificationRecord, AppError> {
        let raw = std::fs::read_to_string(manifest_path)?;
        let mut manifest: RipManifestV1 = serde_json::from_str(&raw)?;
        manifest.validate()?;

        let album_dir = manifest_path
            .parent()
            .ok_or_else(|| AppError::InvalidSelection("manifest has no parent directory".into()))?;

        let mut entries = Vec::new();
        let mut all_passed = true;

        for track in &manifest.tracks {
            for art in &track.artifacts {
                if art.codec != "flac" && art.codec != "wav" {
                    continue;
                }
                let expected_pcm = art
                    .decoded_pcm_sha256
                    .as_deref()
                    .or(track.pcm_sha256.as_deref())
                    .unwrap_or("");
                let file_path = album_dir.join(&art.relative_path);
                let (status, obs_file_sha, obs_pcm_sha, detail) = recheck_lossless_artifact(
                    &file_path,
                    &art.file_sha256,
                    expected_pcm,
                    track.frames,
                );
                if status != FileRecheckStatus::Verified {
                    all_passed = false;
                }
                entries.push(ReverificationEntry {
                    track_number: track.number,
                    relative_path: art.relative_path.clone(),
                    status,
                    observed_file_sha256: obs_file_sha,
                    observed_pcm_sha256: obs_pcm_sha,
                    detail,
                });
            }
        }

        let record = ReverificationRecord {
            checked_utc: Utc::now(),
            all_passed,
            entries,
        };

        if append_to_manifest {
            // Preserve original extraction records untouched; only append reverification evidence!
            manifest.reverifications.push(record.clone());
            publish_manifest_snapshot(&manifest, manifest_path, FailPoint::None)?;
        }

        Ok(record)
    }

    /// Generate portable MP3 derivatives from an already-archived verified lossless manifest
    /// with ZERO optical drive reads (FR-09, PRD §1)!
    pub fn reencode_portable_from_manifest(
        &self,
        manifest_path: &Path,
        preset: Mp3Preset,
        portable_root: &Path,
        metadata: Option<&AlbumMetadata>,
    ) -> Result<Vec<PathBuf>, AppError> {
        let raw = std::fs::read_to_string(manifest_path)?;
        let manifest: RipManifestV1 = serde_json::from_str(&raw)?;
        manifest.validate()?;

        let album_dir = manifest_path
            .parent()
            .ok_or_else(|| AppError::InvalidSelection("manifest has no parent".into()))?;

        let mut produced = Vec::new();
        let mut portable_artifacts: Vec<serde_json::Value> = Vec::new();
        let staging = tempfile::tempdir()?;
        let audio_track_total = manifest
            .disc
            .raw_toc
            .tracks
            .iter()
            .filter(|t| t.kind == rcr_core::TrackKind::Audio)
            .count()
            .max(manifest.tracks.len()) as u8;

        // Preserve album directory hierarchy under portable_root (e.g., `<Artist>/<Year - Album>`) when available!
        let mut portable_album_dir = portable_root.to_path_buf();
        let mut computed_album_dir = false;

        for track in &manifest.tracks {
            let lossless = track
                .artifacts
                .iter()
                .find(|a| a.codec == "flac" || a.codec == "wav");
            let Some(art) = lossless else {
                continue;
            };
            let src_path = album_dir.join(&art.relative_path);
            let expected_pcm = art
                .decoded_pcm_sha256
                .as_deref()
                .or(track.pcm_sha256.as_deref())
                .ok_or_else(|| {
                    AppError::InvalidSelection(format!(
                        "track {:02} missing PCM SHA-256 in manifest",
                        track.number.get()
                    ))
                })?;

            // Re-verify lossless source before encoding derivative (FR-09)
            verify_lossless_against_source(&src_path, expected_pcm, track.frames)?;

            let tags = if let Some(m) = metadata {
                TrackTags::from_metadata(m, track.number, audio_track_total)
            } else {
                read_tags_from_lossless(&src_path, track.number.get(), audio_track_total)
            };

            if !computed_album_dir {
                computed_album_dir = true;
                if let Some(m) = metadata {
                    let tnums: Vec<TrackNumber> =
                        manifest.tracks.iter().map(|t| t.number).collect();
                    if let Ok(plan) = plan_album_paths(&NamingTemplate::default(), m, &tnums, "mp3")
                    {
                        portable_album_dir = portable_root.join(&plan.album_rel_dir);
                    }
                } else if !tags.album_artist.trim().is_empty() && !tags.album.trim().is_empty() {
                    let artist_seg = rcr_core::sanitize_path_component(&tags.album_artist);
                    let year_prefix = if tags.date.len() >= 4
                        && tags.date[..4].chars().all(|c| c.is_ascii_digit())
                    {
                        format!("{} - ", &tags.date[..4])
                    } else {
                        String::new()
                    };
                    let album_seg =
                        rcr_core::sanitize_path_component(&format!("{year_prefix}{}", tags.album));
                    portable_album_dir = portable_root.join(artist_seg).join(album_seg);
                    if tags.disc_total > 1 {
                        portable_album_dir =
                            portable_album_dir.join(format!("Disc {:02}", tags.disc_number.max(1)));
                    }
                } else if let Some(name) = album_dir.file_name() {
                    portable_album_dir = portable_root.join(name);
                }
            }

            let rel_mp3 = Path::new(&art.relative_path).with_extension("mp3");
            let staged_mp3 = staging
                .path()
                .join(format!("reencode-{:02}.mp3", track.number.get()));
            let mut enc: Box<dyn Encoder> =
                Box::new(Mp3Encoder::create(&staged_mp3, preset, tags)?);
            stream_decode_lossless_frames(&src_path, |chunk| enc.write_frames(chunk))?;
            let staged = enc.finish()?;
            let (mp3_sha, mp3_len, decoded_frames) =
                verify_mp3_derivative(&staged.path, track.frames)?;

            std::fs::create_dir_all(&portable_album_dir)?;
            let dest = portable_album_dir.join(&rel_mp3);
            publish_file_no_clobber(
                &staged.path,
                &dest,
                &staged.file_sha256,
                false,
                FailPoint::None,
            )?;
            portable_artifacts.push(serde_json::json!({
                "trackNumber": track.number.get(),
                "preset": preset.label(),
                "relativePath": rel_mp3.to_string_lossy().to_string(),
                "fileSha256": mp3_sha,
                "byteLength": mp3_len,
                "decodedFrames": decoded_frames,
                "bitExact": false,
            }));
            produced.push(dest);
        }

        // Emit separate derivative manifest linking back to sourceJobId (PRD §6)
        if !portable_artifacts.is_empty() {
            let pmanifest = serde_json::json!({
                "schemaVersion": "1.0",
                "sourceJobId": manifest.job_id,
                "createdUtc": Utc::now().to_rfc3339(),
                "musicBrainzDiscId": manifest.disc.music_brainz_disc_id,
                "releaseMbid": manifest.disc.release_mbid,
                "artifacts": portable_artifacts,
            });
            if let Ok(bytes) = serde_json::to_vec_pretty(&pmanifest) {
                let ppath = portable_album_dir.join("portable.rip.json");
                let _ = publish_bytes_no_clobber(&bytes, &ppath, false);
            }
        }

        Ok(produced)
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_and_publish_mp3_from_spool(
    spool: &PcmSpool,
    track_frames: u64,
    track_num: TrackNumber,
    preset: Mp3Preset,
    tags: &TrackTags,
    metadata: &AlbumMetadata,
    naming: &NamingTemplate,
    selected_tracks: &[TrackNumber],
    portable_root: &Path,
    staging_dir: &Path,
    allow_reconcile: bool,
    control: &ExtractionControl,
) -> Result<(PathBuf, String, String, u64, u64), AppError> {
    let plan = plan_album_paths(naming, metadata, selected_tracks, "mp3")?;
    let rel_file = &plan
        .track_rel_paths
        .iter()
        .find(|(n, _)| *n == track_num)
        .unwrap()
        .1;

    let staged_mp3 = staging_dir.join(format!("staged-{:02}.mp3", track_num.get()));
    let mut enc: Box<dyn Encoder> =
        Box::new(Mp3Encoder::create(&staged_mp3, preset, tags.clone())?);
    spool.stream_frames(4096, |chunk| {
        if control.is_cancelled() {
            return Err(AudioError::Cancelled);
        }
        enc.write_frames(chunk)
    })?;
    let staged = enc.finish_cancellable(&|| control.is_cancelled())?;
    let (sha, byte_len, decoded_frames) =
        rcr_audio::verify::verify_mp3_derivative_cancellable(&staged.path, track_frames, &|| {
            control.is_cancelled()
        })?;

    let dest = resolve_safe_destination(portable_root, &plan.album_rel_dir, rel_file)?;
    publish_file_no_clobber_cancellable(
        &staged.path,
        &dest,
        &staged.file_sha256,
        allow_reconcile,
        FailPoint::None,
        &|| control.is_cancelled(),
    )?;
    Ok((
        portable_root.join(&plan.album_rel_dir),
        rel_file.to_string_lossy().to_string(),
        sha,
        byte_len,
        decoded_frames,
    ))
}

/// Compute a lightweight distributed PCM anchor hash (first, middle, last audio sector)
/// so session resume detects a different pressing even if the raw TOC is identical (ADR-08 §4)!
fn compute_disc_pcm_anchor(
    drive: &mut dyn Drive,
    snapshot: &rcr_core::DiscSnapshot,
) -> Result<String, DriveError> {
    let start = snapshot.layout.audio_start_lba.0;
    let end = snapshot.layout.audio_lead_out_lba.0;
    let mid = start + (end - start) / 2;
    let last = (end - 1).max(start);

    let mut samples = Vec::new();
    for (i, &lba) in [start, mid, last].iter().enumerate() {
        let req = rcr_core::ReadRequest {
            request_id: 800_000 + i as u64,
            start_lba: rcr_core::Lba(lba),
            sector_count: 1,
            expected_generation: snapshot.media_generation,
            deadline_ms: 5_000,
            flags: rcr_core::ReadFlags::default(),
        };
        let obs = drive.read_once(req)?;
        samples.extend_from_slice(&obs.data);
    }
    Ok(sha256_hex(&samples))
}

/// Export a privacy-sanitized diagnostic bundle stripping absolute Unix/Windows home paths and serial numbers (PRD §7 Privacy).
pub fn export_sanitized_diagnostics(manifest: &RipManifestV1) -> String {
    let report = render_text_report(manifest);
    sanitize_diagnostic_text(&report)
}

/// Sanitize arbitrary diagnostic text by stripping HOME/USERPROFILE, `/Users/<user>`, `/home/<user>`,
/// Windows `<Drive>:\Users\<user>`, and serial number patterns (PRD §7 Privacy).
pub fn sanitize_diagnostic_text(input: &str) -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let mut sanitized = if !home.is_empty() {
        input.replace(&home, "<HOME>")
    } else {
        input.to_string()
    };
    sanitized = redact_user_paths(&sanitized);
    sanitized = redact_windows_user_paths(&sanitized);
    sanitized = redact_serial_numbers(&sanitized);
    sanitized
}

fn redact_user_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("/Users/").or_else(|| rest.find("/home/")) {
        out.push_str(&rest[..pos]);
        out.push_str("<HOME>");
        let after = &rest[pos..];
        let mut slashes = 0;
        let mut skip = after.len();
        for (i, ch) in after.char_indices() {
            if ch == '/' {
                slashes += 1;
                if slashes == 3 {
                    skip = i;
                    break;
                }
            } else if ch.is_whitespace() {
                skip = i;
                break;
            }
        }
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

fn redact_windows_user_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Match `<DriveLetter>:\Users\<username>` (case-insensitive)
        if i + 9 <= bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && bytes[i + 2] == b'\\'
            && input[i + 3..].len() >= 6
            && input[i + 3..i + 9].eq_ignore_ascii_case("users\\")
        {
            out.push_str("<HOME>");
            i += 9;
            // Skip `<username>` up to next backslash or whitespace
            while i < bytes.len() && bytes[i] != b'\\' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_serial_numbers(input: &str) -> String {
    let mut lines = Vec::new();
    for line in input.lines() {
        let lower = line.to_ascii_lowercase();
        let mut redacted_line = line.to_string();
        for marker in [
            "serial:",
            "serial=",
            "serial_number:",
            "serial_number=",
            "s/n:",
            "s/n=",
        ] {
            if let Some(pos) = lower.find(marker) {
                let prefix_end = pos + marker.len();
                let mut val_start = prefix_end;
                let lb = redacted_line.as_bytes();
                while val_start < lb.len() && lb[val_start] == b' ' {
                    val_start += 1;
                }
                let mut val_end = val_start;
                while val_end < lb.len()
                    && !lb[val_end].is_ascii_whitespace()
                    && lb[val_end] != b','
                    && lb[val_end] != b')'
                    && lb[val_end] != b';'
                {
                    val_end += 1;
                }
                if val_end > val_start {
                    redacted_line.replace_range(val_start..val_end, "<REDACTED_SERIAL>");
                }
                break;
            }
        }
        lines.push(redacted_line);
    }
    let mut joined = lines.join("\n");
    if input.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// Retain a compact failed-track recovery/diagnostic snapshot under `dir` while enforcing
/// `quota_bytes` by evicting oldest retained files first (ADR-08 §5).
fn retain_failed_track_snapshot(
    dir: &Path,
    quota_bytes: u64,
    job_id: &str,
    track_number: TrackNumber,
    unresolved: &[rcr_core::ProblemRange],
    warnings: &[String],
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let payload = serde_json::to_vec_pretty(&serde_json::json!({
        "jobId": job_id,
        "trackNumber": track_number.get(),
        "savedUtc": Utc::now().to_rfc3339(),
        "unresolved": unresolved,
        "warnings": warnings,
    }))
    .unwrap_or_default();
    let dest = dir.join(format!(
        "{job_id}-track-{:02}.failed.json",
        track_number.get()
    ));
    std::fs::write(&dest, &payload)?;

    // Enforce bounded quota by evicting oldest retained files if total exceeds quota_bytes.
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                let len = meta.len();
                total = total.saturating_add(len);
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                files.push((entry.path(), len, mtime));
            }
        }
    }
    if total > quota_bytes {
        files.sort_by_key(|(_, _, t)| *t);
        for (p, len, _) in files {
            if total <= quota_bytes || p == dest {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
    Ok(dest)
}
