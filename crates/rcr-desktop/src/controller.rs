use rcr_app::{
    AppError, JobRecord, Journal, RipOutcome, RipRequest, RipService, export_sanitized_diagnostics,
};
use rcr_audio::AudioCodec;
use rcr_core::{
    AccurateRipStatus, AlbumMetadata, DiscSnapshot, Drive, DriveProfile, ExtractionMode,
    ExtractionResult, FileValidationOutcome, NamingTemplate, ProblemRange, ReleaseCandidate,
    ReverificationRecord, RipManifestV1, TrackNumber, format_track_time, musicbrainz_disc_id,
    plan_album_paths,
};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive, discover_system_drives};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppScreen {
    FirstRun,
    Workspace,
    Review,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRowState {
    pub number: TrackNumber,
    pub selected: bool,
    pub artist: String,
    pub title: String,
    pub duration_label: String,
    pub progress_pct: u8,
    pub attempts: u32,
    pub expanded: bool,
    /// Separate columns per PRD §5 — NEVER collapsed into a single quality percentage!
    pub extraction_badge: String,
    pub reference_badge: String,
    pub file_check_badge: String,
    pub recovered_ranges: Vec<ProblemRange>,
    pub unresolved_ranges: Vec<ProblemRange>,
    pub track_start_lba: i32,
}

impl TrackRowState {
    /// Text-only alternative to colour timeline listing recovered and unresolved regions in track time & LBA (PRD §3 & §7).
    pub fn problem_details_text(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for r in &self.recovered_ranges {
            let s = ((r.start_lba.0 - self.track_start_lba).max(0) as u64) * 588;
            let e = ((r.end_lba_exclusive.0 - self.track_start_lba).max(0) as u64) * 588;
            lines.push(format!(
                "[RECOVERED] {}–{} (LBA {}..{}, cause={:?}, attempts={})",
                format_track_time(s),
                format_track_time(e),
                r.start_lba.0,
                r.end_lba_exclusive.0,
                r.cause,
                r.attempts
            ));
        }
        for u in &self.unresolved_ranges {
            let s = ((u.start_lba.0 - self.track_start_lba).max(0) as u64) * 588;
            let e = ((u.end_lba_exclusive.0 - self.track_start_lba).max(0) as u64) * 588;
            lines.push(format!(
                "[UNRESOLVED] {}–{} (LBA {}..{}, cause={:?}, attempts={})",
                format_track_time(s),
                format_track_time(e),
                u.start_lba.0,
                u.end_lba_exclusive.0,
                u.cause,
                u.attempts
            ));
        }
        lines
    }
}

/// Complete, UI-framework-independent controller backing the GPUI desktop workspace (ADR-01, FR-17).
pub struct DesktopController {
    pub screen: AppScreen,
    pub theme: ThemeMode,
    pub archive_root: PathBuf,
    pub portable_root: Option<PathBuf>,
    pub offline_mode: bool,
    pub network_disclosure_acknowledged: bool,

    pub available_drives: Vec<String>,
    pub active_drive_id: String,
    pub active_profile: Option<DriveProfile>,
    pub active_snapshot: Option<DiscSnapshot>,
    pub mode: ExtractionMode,
    pub targets: Vec<AudioCodec>,
    pub naming: NamingTemplate,

    pub metadata: Option<AlbumMetadata>,
    pub undo_stack: Vec<AlbumMetadata>,
    pub release_candidates: Vec<ReleaseCandidate>,
    pub pending_discard_confirmation: bool,

    pub track_rows: Vec<TrackRowState>,
    pub focused_row: usize,

    pub is_ripping: bool,
    pub active_phase_label: String,
    pub album_progress_pct: u8,
    pub status_banner: String,

    pub last_outcome: Option<RipOutcome>,
    pub last_reverification: Option<ReverificationRecord>,
    pub history: Vec<JobRecord>,

    service: RipService,
}

impl DesktopController {
    pub fn new(journal: Journal, archive_root: PathBuf) -> Self {
        let mut drives: Vec<String> = discover_system_drives().into_iter().map(|d| d.id).collect();
        drives.push("sim:golden".into());

        let service = RipService::new(journal);
        let history = service.journal().list_jobs().unwrap_or_default();

        Self {
            screen: AppScreen::Workspace,
            theme: ThemeMode::Dark,
            archive_root,
            portable_root: None,
            offline_mode: true,
            network_disclosure_acknowledged: false,
            available_drives: drives,
            active_drive_id: "sim:golden".into(),
            active_profile: None,
            active_snapshot: None,
            mode: ExtractionMode::Secure,
            targets: vec![AudioCodec::Flac],
            naming: NamingTemplate::default(),
            metadata: None,
            undo_stack: Vec::new(),
            release_candidates: Vec::new(),
            pending_discard_confirmation: false,
            track_rows: Vec::new(),
            focused_row: 0,
            is_ripping: false,
            active_phase_label: "Idle".into(),
            album_progress_pct: 0,
            status_banner: "Ready — offline mode active (no network connections will be made)"
                .into(),
            last_outcome: None,
            last_reverification: None,
            history,
            service,
        }
    }

    pub fn load_drive(&mut self, drive: &mut dyn Drive) -> Result<(), AppError> {
        let profile = drive.profile();
        let snap = drive.inspect()?;
        let mb_id = musicbrainz_disc_id(&snap.layout)?;
        let nums: Vec<TrackNumber> = snap.layout.audio_tracks.iter().map(|t| t.number).collect();
        let meta = AlbumMetadata::fallback(&mb_id, &nums);

        self.active_drive_id = drive.id().to_string();
        self.active_profile = Some(profile.clone());
        self.track_rows = snap
            .layout
            .audio_tracks
            .iter()
            .map(|t| {
                let tm = meta.tracks.iter().find(|m| m.number == t.number);
                TrackRowState {
                    number: t.number,
                    selected: true,
                    artist: tm.map(|m| m.artist.value.clone()).unwrap_or_default(),
                    title: tm.map(|m| m.title.value.clone()).unwrap_or_default(),
                    duration_label: format_track_time(t.frames),
                    progress_pct: 0,
                    attempts: 0,
                    expanded: false,
                    extraction_badge: "Pending".into(),
                    reference_badge: "Not checked".into(),
                    file_check_badge: "Pending".into(),
                    recovered_ranges: Vec::new(),
                    unresolved_ranges: Vec::new(),
                    track_start_lba: t.start_lba.0,
                }
            })
            .collect();
        self.active_snapshot = Some(snap);
        self.metadata = Some(meta);
        self.undo_stack.clear();
        self.status_banner = if profile.qualified_for_secure() {
            format!(
                "Loaded {} {} — qualified for local secure extraction",
                profile.key.vendor, profile.key.model
            )
        } else {
            format!(
                "Loaded {} {} — UNQUALIFIED drive (secure claims downgraded until calibrated)",
                profile.key.vendor, profile.key.model
            )
        };
        Ok(())
    }

    pub fn toggle_theme(&mut self) {
        self.theme = match self.theme {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
    }

    pub fn toggle_track_selection(&mut self, index: usize) {
        if let Some(row) = self.track_rows.get_mut(index) {
            row.selected = !row.selected;
        }
    }

    pub fn toggle_row_expanded(&mut self, index: usize) {
        if let Some(row) = self.track_rows.get_mut(index) {
            row.expanded = !row.expanded;
        }
    }

    pub fn edit_album_title(&mut self, new_title: impl Into<String>) {
        if let Some(ref mut meta) = self.metadata {
            self.undo_stack.push(meta.clone());
            meta.album.set_manual(new_title);
        }
    }

    pub fn edit_track_title(&mut self, track_number: TrackNumber, new_title: impl Into<String>) {
        let title_str = new_title.into();
        if let Some(ref mut meta) = self.metadata {
            self.undo_stack.push(meta.clone());
            if let Some(t) = meta.tracks.iter_mut().find(|t| t.number == track_number) {
                t.title.set_manual(title_str.clone());
            }
        }
        if let Some(row) = self
            .track_rows
            .iter_mut()
            .find(|r| r.number == track_number)
        {
            row.title = title_str;
        }
    }

    pub fn undo_metadata_edit(&mut self) -> bool {
        if let Some(prev) = self.undo_stack.pop() {
            for row in &mut self.track_rows {
                if let Some(t) = prev.tracks.iter().find(|t| t.number == row.number) {
                    row.title = t.title.value.clone();
                    row.artist = t.artist.value.clone();
                }
            }
            self.metadata = Some(prev);
            true
        } else {
            false
        }
    }

    /// Apply a candidate release while keeping all manually locked user edits intact (PRD §3, FR-11).
    pub fn preview_release_candidate(&mut self, candidate: &ReleaseCandidate) {
        if let Some(ref mut meta) = self.metadata {
            self.undo_stack.push(meta.clone());
            meta.apply_candidate_preserving_locks(&candidate.metadata);
            for row in &mut self.track_rows {
                if let Some(t) = meta.tracks.iter().find(|t| t.number == row.number) {
                    row.title = t.title.value.clone();
                    row.artist = t.artist.value.clone();
                }
            }
        }
    }

    /// Guard discarding unsaved manual edits with explicit confirmation (PRD §3).
    pub fn request_discard_edits(&mut self, confirmed: bool) -> bool {
        let has_edits = self
            .metadata
            .as_ref()
            .is_some_and(AlbumMetadata::has_manual_edits);
        if has_edits && !confirmed {
            self.pending_discard_confirmation = true;
            return false;
        }
        self.pending_discard_confirmation = false;
        self.undo_stack.clear();
        true
    }

    pub fn can_eject(&self) -> bool {
        !self.is_ripping && !self.service.locks().is_locked(&self.active_drive_id)
    }

    pub fn output_preview_paths(&self) -> Vec<String> {
        let Some(ref meta) = self.metadata else {
            return Vec::new();
        };
        let selected: Vec<TrackNumber> = self
            .track_rows
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.number)
            .collect();
        if selected.is_empty() {
            return Vec::new();
        }
        let ext = self
            .targets
            .first()
            .map(AudioCodec::extension)
            .unwrap_or("flac");
        match plan_album_paths(&self.naming, meta, &selected, ext) {
            Ok(plan) => plan
                .track_rel_paths
                .into_iter()
                .map(|(_, f)| {
                    self.archive_root
                        .join(&plan.album_rel_dir)
                        .join(f)
                        .display()
                        .to_string()
                })
                .collect(),
            Err(e) => vec![format!("Naming error: {e}")],
        }
    }

    /// Execute extraction through the EXACT same `RipService` as `rcr-cli` (FR-17 parity!).
    pub fn run_extraction(
        &mut self,
        drive: &mut dyn Drive,
        dry_run_no_publish: bool,
    ) -> Result<&RipOutcome, AppError> {
        let selected: Vec<TrackNumber> = self
            .track_rows
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.number)
            .collect();

        let mut req = RipRequest::default_secure_flac(self.archive_root.clone());
        req.mode = self.mode;
        req.targets = self.targets.clone();
        req.portable_root = self.portable_root.clone();
        req.selected_tracks = Some(selected);
        req.metadata = self.metadata.clone();
        req.naming = self.naming.clone();
        req.offline = self.offline_mode;
        req.dry_run_no_publish = dry_run_no_publish;

        self.is_ripping = true;
        self.active_phase_label = "Extracting".into();
        let res = self
            .service
            .run_rip(drive, &req, &ExtractionControl::default(), None);
        self.is_ripping = false;

        let outcome = res?;
        self.apply_manifest_to_rows(&outcome.manifest);
        self.album_progress_pct = 100;
        self.active_phase_label = if outcome.manifest.complete_lossless_archive {
            "Complete lossless archive".into()
        } else {
            "Review required".into()
        };
        self.status_banner = summarize_manifest_prioritizing_problems(&outcome.manifest);
        self.history = self.service.journal().list_jobs().unwrap_or_default();
        self.last_outcome = Some(outcome);
        self.screen = AppScreen::Review;
        Ok(self.last_outcome.as_ref().unwrap())
    }

    pub fn reverify_last_archive(&mut self) -> Result<ReverificationRecord, AppError> {
        let mp = self
            .last_outcome
            .as_ref()
            .and_then(|o| o.manifest_path.as_ref())
            .ok_or_else(|| AppError::InvalidSelection("no published manifest to verify".into()))?
            .clone();
        let rec = self.service.verify_manifest_offline(&mp, true)?;
        self.last_reverification = Some(rec.clone());
        Ok(rec)
    }

    pub fn export_last_diagnostics(&self) -> Option<String> {
        self.last_outcome
            .as_ref()
            .map(|o| export_sanitized_diagnostics(&o.manifest))
    }

    pub fn affected_tracks_for_retry(&self) -> Vec<TrackNumber> {
        let Some(ref out) = self.last_outcome else {
            return Vec::new();
        };
        out.manifest
            .tracks
            .iter()
            .filter(|t| {
                !t.extraction
                    .result
                    .qualifies_for_complete_lossless_archive()
            })
            .map(|t| t.number)
            .collect()
    }

    fn apply_manifest_to_rows(&mut self, manifest: &RipManifestV1) {
        let seen: BTreeSet<u8> = manifest.tracks.iter().map(|t| t.number.get()).collect();
        for row in &mut self.track_rows {
            if !seen.contains(&row.number.get()) {
                continue;
            }
            if let Some(tm) = manifest.tracks.iter().find(|t| t.number == row.number) {
                row.progress_pct = 100;
                row.attempts = tm.extraction.min_independent_reads + tm.extraction.retries;
                row.extraction_badge = tm.extraction.result.display_label().into();
                row.reference_badge = tm
                    .accurate_rip
                    .status
                    .display_label(&tm.accurate_rip.reason);
                row.file_check_badge = if tm.artifacts.is_empty() {
                    if tm.extraction.result.is_publishable_pcm() {
                        "Not published (dry run)".into()
                    } else {
                        "Not published".into()
                    }
                } else if tm
                    .artifacts
                    .iter()
                    .all(|a| a.validation_outcome == FileValidationOutcome::FileChecked)
                {
                    "File checked".into()
                } else {
                    "File failed".into()
                };
                row.recovered_ranges = tm.extraction.recovered.clone();
                row.unresolved_ranges = tm.extraction.unresolved.clone();
                if !row.unresolved_ranges.is_empty() || !row.recovered_ranges.is_empty() {
                    row.expanded = true;
                }
            }
        }
    }

    /// Convenience helper to load the built-in §5 golden simulator disc for immediate desktop startup.
    pub fn load_default_simulator(&mut self) {
        let mut sim = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
        let _ = self.load_drive(&mut sim);
    }

    pub fn load_fixture_file(&mut self, path: &Path) -> Result<SimulatedDrive, AppError> {
        let raw = std::fs::read_to_string(path)?;
        let cfg: FixtureConfig = serde_json::from_str(&raw)?;
        let mut sim = SimulatedDrive::from_fixture(format!("sim:{}", cfg.name), cfg);
        self.load_drive(&mut sim)?;
        Ok(sim)
    }
}

/// Problem-prioritized review summary (PRD §3 & §5 — never hides failures behind a single percentage!).
pub fn summarize_manifest_prioritizing_problems(manifest: &RipManifestV1) -> String {
    let unresolved: Vec<u8> = manifest
        .tracks
        .iter()
        .filter(|t| {
            matches!(
                t.extraction.result,
                ExtractionResult::Unresolved
                    | ExtractionResult::Interrupted
                    | ExtractionResult::Cancelled
            )
        })
        .map(|t| t.number.get())
        .collect();
    let ref_mismatches: Vec<u8> = manifest
        .tracks
        .iter()
        .filter(|t| t.accurate_rip.status == AccurateRipStatus::Mismatch)
        .map(|t| t.number.get())
        .collect();
    let saved_ok = manifest
        .tracks
        .iter()
        .filter(|t| {
            t.extraction.result.is_publishable_pcm()
                && (t.artifacts.is_empty()
                    || t.artifacts
                        .iter()
                        .all(|a| a.validation_outcome == FileValidationOutcome::FileChecked))
        })
        .count();

    if !unresolved.is_empty() {
        format!(
            "{saved_ok} track(s) checked. Unresolved track(s): {:?}. No archive file was published for unresolved tracks. Retry affected tracks or retain the incomplete session.",
            unresolved
        )
    } else if !ref_mismatches.is_empty() {
        format!(
            "{saved_ok} track(s) saved locally, but reference mismatch requires review on track(s): {:?}.",
            ref_mismatches
        )
    } else if manifest.complete_lossless_archive {
        format!(
            "Complete lossless archive: all {saved_ok} track(s) verified locally and checked on disk."
        )
    } else if !manifest.selection.full_disc {
        format!(
            "Partial selection complete: {saved_ok} track(s) saved ({} omitted).",
            manifest.selection.omitted_tracks.len()
        )
    } else {
        format!("{saved_ok} track(s) completed with capability limitations — review report.")
    }
}
