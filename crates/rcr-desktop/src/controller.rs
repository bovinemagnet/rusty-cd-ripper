use crate::archive_export::{ArchiveExportJob, ArchiveExportState};
use crate::single_image::{SingleImageJob, SingleImageState};
use rcr_app::{
    AppError, JobRecord, Journal, RipOutcome, RipRequest, RipService, export_sanitized_diagnostics,
};
use rcr_audio::AudioCodec;
use rcr_core::{
    AccurateRipStatus, AlbumMetadata, DiscSnapshot, Drive, DriveProfile, EventKind, ExtractionMode,
    ExtractionResult, FileValidationOutcome, JobEvent, NamingTemplate, ProblemRange,
    ReleaseCandidate, ReverificationRecord, RipManifestV1, TrackNumber, format_track_time,
    musicbrainz_disc_id, plan_album_paths,
};
use rcr_drive::{
    DiscoveredDrive, DriveQualificationReport, ExtractionControl, FixtureConfig, QualifyError,
    SimulatedDrive, discover_system_drives, open_system_drive, run_readonly_drive_probe,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineEditTarget {
    AlbumTitle,
    AlbumArtist,
    ReleaseDate,
    OriginalDate,
    Genre,
    DiscNumber,
    DiscTotal,
    EditionSuffix,
    TrackTitle(usize),
    TrackArtist(usize),
    TrackComposer(usize),
    TrackIsrc(usize),
    ArchiveRoot,
    PortableRoot,
    ManualOffset,
    SearchQuery,
    LocalCoverPath,
    NamingTemplate,
    AlbumDirTemplate,
    CompilationTrackTemplate,
}

/// Separate count-by-result breakdown for the Review screen (PRD §3 & §5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewResultCounts {
    pub secure_local: usize,
    pub recovered_local: usize,
    pub repeated_unconfirmed: usize,
    pub burst: usize,
    pub unresolved_or_interrupted: usize,
    pub file_checked: usize,
    pub file_failed: usize,
    pub reference_match: usize,
    pub reference_mismatch: usize,
    pub reference_not_checked: usize,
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
    /// Compact symbol-coded timeline string (accessible alternative to colour, PRD §3 & §7):
    /// `=` clean, `R` recovered, `!` unresolved.
    pub fn compact_timeline_symbols(&self) -> String {
        if self.unresolved_ranges.is_empty() && self.recovered_ranges.is_empty() {
            return "[====================] clean".into();
        }
        let mut bar = String::from("[");
        let rec_count = self.recovered_ranges.len().min(6);
        let unres_count = self.unresolved_ranges.len().min(6);
        let clean_count = 20usize.saturating_sub(rec_count + unres_count);
        for _ in 0..clean_count / 2 {
            bar.push('=');
        }
        for _ in 0..rec_count {
            bar.push('R');
        }
        for _ in 0..unres_count {
            bar.push('!');
        }
        for _ in 0..(clean_count - clean_count / 2) {
            bar.push('=');
        }
        bar.push_str(&format!(
            "] {} recovered, {} unresolved",
            self.recovered_ranges.len(),
            self.unresolved_ranges.len()
        ));
        bar
    }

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
    pub journal_path: Option<PathBuf>,
    pub cache_path: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub ui_scale_pct: u16,
    pub offline_mode: bool,
    pub write_cover_sidecar: bool,
    pub network_disclosure_acknowledged: bool,

    pub available_drives: Vec<String>,
    pub discovered_system_drives: Vec<DiscoveredDrive>,
    pub active_drive_id: String,
    pub active_profile: Option<DriveProfile>,
    pub active_snapshot: Option<DiscSnapshot>,
    pub last_probe_notes: Vec<String>,
    pub mode: ExtractionMode,
    pub targets: Vec<AudioCodec>,
    pub portable_mp3_preset: rcr_audio::Mp3Preset,
    pub naming: NamingTemplate,

    pub metadata: Option<AlbumMetadata>,
    pub baseline_metadata: Option<AlbumMetadata>,
    pub undo_stack: Vec<AlbumMetadata>,
    pub release_candidates: Vec<ReleaseCandidate>,
    pub pending_discard_confirmation: bool,
    pub active_edit: Option<(InlineEditTarget, String)>,
    pub pending_search_query: Option<String>,
    pub resume_job_id: Option<String>,

    pub track_rows: Vec<TrackRowState>,
    pub focused_row: usize,

    pub is_ripping: bool,
    pub is_paused: bool,
    /// Cancels the drive test that is running, if any.
    drive_test: Option<ExtractionControl>,
    pub control: ExtractionControl,
    pub active_phase_label: String,
    pub album_progress_pct: u8,
    pub effective_speed_x: Option<f64>,
    pub elapsed_ms: u64,
    pub stable_eta_ms: Option<u64>,
    pub status_banner: String,
    pub last_diagnostics_preview: Option<String>,

    pub last_outcome: Option<RipOutcome>,
    pub last_reverification: Option<ReverificationRecord>,
    pub last_listening_advice: Vec<(TrackNumber, rcr_audio::ListeningAdviceReport)>,
    pub last_replaygain_summary: Option<String>,
    pub last_single_image_path: Option<PathBuf>,
    pub history: Vec<JobRecord>,
    pub archive_export: Option<ArchiveExportState>,
    export_control: ExtractionControl,
    pub single_image: Option<SingleImageState>,
    image_control: ExtractionControl,

    service: RipService,
}

impl Drop for DesktopController {
    fn drop(&mut self) {
        self.export_control.cancel.store(true, Ordering::SeqCst);
        self.image_control.cancel.store(true, Ordering::SeqCst);
        if let Some(control) = &self.drive_test {
            control.cancel.store(true, Ordering::SeqCst);
        }
    }
}

impl DesktopController {
    pub fn new(journal: Journal, archive_root: PathBuf) -> Self {
        let system_drives = discover_system_drives();
        let mut drives: Vec<String> = system_drives.iter().map(|d| d.id.clone()).collect();
        drives.push("sim:golden".into());

        let service = RipService::new(journal);
        let history = service.journal().list_jobs().unwrap_or_default();

        Self {
            screen: AppScreen::Workspace,
            theme: ThemeMode::Dark,
            archive_root,
            portable_root: None,
            journal_path: None,
            cache_path: None,
            settings_path: None,
            ui_scale_pct: 100,
            offline_mode: true,
            write_cover_sidecar: true,
            network_disclosure_acknowledged: false,
            available_drives: drives,
            discovered_system_drives: system_drives,
            active_drive_id: "sim:golden".into(),
            active_profile: None,
            active_snapshot: None,
            last_probe_notes: Vec::new(),
            mode: ExtractionMode::Secure,
            targets: vec![AudioCodec::Flac],
            portable_mp3_preset: rcr_audio::Mp3Preset::V0,
            naming: NamingTemplate::default(),
            metadata: None,
            baseline_metadata: None,
            undo_stack: Vec::new(),
            release_candidates: Vec::new(),
            pending_discard_confirmation: false,
            active_edit: None,
            pending_search_query: None,
            resume_job_id: None,
            track_rows: Vec::new(),
            focused_row: 0,
            is_ripping: false,
            is_paused: false,
            drive_test: None,
            control: ExtractionControl::default(),
            active_phase_label: "Idle".into(),
            album_progress_pct: 0,
            effective_speed_x: None,
            elapsed_ms: 0,
            stable_eta_ms: None,
            status_banner: "Ready — offline mode active (no network connections will be made)"
                .into(),
            last_diagnostics_preview: None,
            last_outcome: None,
            last_reverification: None,
            last_listening_advice: Vec::new(),
            last_replaygain_summary: None,
            last_single_image_path: None,
            history,
            archive_export: None,
            export_control: ExtractionControl::default(),
            single_image: None,
            image_control: ExtractionControl::default(),
            service,
        }
    }

    pub fn with_journal_path(mut self, path: Option<PathBuf>) -> Self {
        self.journal_path = path;
        self
    }

    pub fn with_cache_path(mut self, path: Option<PathBuf>) -> Self {
        self.cache_path = path;
        self
    }

    /// Configure persistent desktop preferences JSON file and immediately load saved preferences if present.
    pub fn with_settings_path(mut self, path: Option<PathBuf>) -> Self {
        self.settings_path = path.clone();
        if let Some(p) = path
            && let Ok(raw) = std::fs::read_to_string(p)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            if let Some(ar) = v.get("archiveRoot").and_then(|x| x.as_str())
                && !ar.is_empty()
            {
                self.archive_root = PathBuf::from(ar);
            }
            if let Some(pr) = v.get("portableRoot").and_then(|x| x.as_str())
                && !pr.is_empty()
            {
                self.portable_root = Some(PathBuf::from(pr));
            }
            if let Some(dark) = v.get("darkTheme").and_then(|x| x.as_bool()) {
                self.theme = if dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                };
            }
            if let Some(scale) = v.get("uiScalePct").and_then(|x| x.as_u64())
                && matches!(scale, 100 | 125 | 150)
            {
                self.ui_scale_pct = scale as u16;
            }
            if let Some(off) = v.get("offlineMode").and_then(|x| x.as_bool()) {
                self.offline_mode = off;
            }
            if let Some(wcs) = v.get("writeCoverSidecar").and_then(|x| x.as_bool()) {
                self.write_cover_sidecar = wcs;
            }
            if let Some(m) = v.get("mode").and_then(|x| x.as_str()) {
                self.mode = match m {
                    "burst" => ExtractionMode::Burst,
                    "test_and_copy" => ExtractionMode::TestAndCopy,
                    _ => ExtractionMode::Secure,
                };
            }
            if let Some(ack) = v
                .get("networkDisclosureAcknowledged")
                .and_then(|x| x.as_bool())
            {
                self.network_disclosure_acknowledged = ack;
            }
        }
        // PRD §3 First Run: show First Run & Setup on initial launch until acknowledged!
        if self.settings_path.is_some() && !self.network_disclosure_acknowledged {
            self.screen = AppScreen::FirstRun;
        }
        self
    }

    /// Save current non-secret desktop preferences to `settings_path` (archive/portable roots, theme, scale, mode, offline, disclosure).
    pub fn save_settings(&self) {
        let Some(ref p) = self.settings_path else {
            return;
        };
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mode_str = match self.mode {
            ExtractionMode::Secure => "secure",
            ExtractionMode::Burst => "burst",
            ExtractionMode::TestAndCopy => "test_and_copy",
        };
        let payload = serde_json::json!({
            "archiveRoot": self.archive_root.display().to_string(),
            "portableRoot": self.portable_root.as_ref().map(|x| x.display().to_string()),
            "darkTheme": self.theme == ThemeMode::Dark,
            "uiScalePct": self.ui_scale_pct,
            "offlineMode": self.offline_mode,
            "writeCoverSidecar": self.write_cover_sidecar,
            "mode": mode_str,
            "networkDisclosureAcknowledged": self.network_disclosure_acknowledged,
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
            let _ = std::fs::write(p, bytes);
        }
    }

    pub fn drive_locks(&self) -> rcr_app::DriveLockRegistry {
        self.service.locks().clone()
    }

    pub fn toggle_cover_sidecar(&mut self) {
        self.write_cover_sidecar = !self.write_cover_sidecar;
        self.save_settings();
        self.status_banner = if self.write_cover_sidecar {
            "Cover art sidecar (cover.jpg/cover.png) enabled".into()
        } else {
            "Cover art sidecar disabled (embedded artwork tags only)".into()
        };
    }

    pub fn acknowledge_first_run(&mut self, enable_online: bool) {
        self.network_disclosure_acknowledged = true;
        self.offline_mode = !enable_online;
        self.screen = AppScreen::Workspace;
        self.save_settings();
        self.status_banner = if self.offline_mode {
            "First run complete — offline mode active (zero network calls)".into()
        } else {
            "First run complete — online MusicBrainz & Cover Art Archive enabled".into()
        };
    }

    pub fn apply_refreshed_drives(&mut self, system_drives: Vec<DiscoveredDrive>) {
        self.discovered_system_drives = system_drives;
        let mut drives: Vec<String> = self
            .discovered_system_drives
            .iter()
            .map(|d| d.id.clone())
            .collect();
        drives.push("sim:golden".into());
        self.available_drives = drives;
        if !self.available_drives.contains(&self.active_drive_id) {
            self.active_drive_id = self
                .available_drives
                .first()
                .cloned()
                .unwrap_or_else(|| "sim:golden".into());
        }
    }

    pub fn apply_loaded_snapshot(
        &mut self,
        drive_id: String,
        mut profile: DriveProfile,
        snap: DiscSnapshot,
    ) -> Result<(), AppError> {
        if let Ok(Some(saved)) = self
            .service
            .journal()
            .get_drive_profile(&profile.key.canonical_id())
        {
            profile = saved;
        }
        let mb_id = musicbrainz_disc_id(&snap.layout)?;
        let nums: Vec<TrackNumber> = snap.layout.audio_tracks.iter().map(|t| t.number).collect();
        let same_disc = self
            .active_snapshot
            .as_ref()
            .is_some_and(|old| old.layout.toc_fingerprint == snap.layout.toc_fingerprint);
        self.persist_metadata();
        let fallback = AlbumMetadata::fallback(&mb_id, &nums);
        let (meta, baseline) = if same_disc {
            (
                self.metadata.clone().unwrap_or_else(|| fallback.clone()),
                self.baseline_metadata
                    .clone()
                    .unwrap_or_else(|| fallback.clone()),
            )
        } else {
            self.service
                .journal()
                .load_disc_metadata(&snap.layout.toc_fingerprint)?
                .unwrap_or_else(|| (fallback.clone(), fallback))
        };

        self.active_drive_id = drive_id;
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
        self.baseline_metadata = Some(baseline);
        self.metadata = Some(meta);
        if !same_disc {
            self.undo_stack.clear();
            self.release_candidates.clear();
            self.resume_job_id = None;
        }
        self.pending_discard_confirmation = false;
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

    pub fn persist_metadata(&mut self) {
        if let (Some(snapshot), Some(metadata), Some(baseline)) = (
            &self.active_snapshot,
            &self.metadata,
            &self.baseline_metadata,
        ) && let Err(error) = self.service.journal().save_disc_metadata(
            &snapshot.layout.toc_fingerprint,
            metadata,
            baseline,
        ) {
            self.status_banner = format!("Could not save metadata edits: {error}");
        }
    }

    pub fn can_rip(&self) -> bool {
        !self.drive_in_use()
            && !self.is_exporting()
            && self.track_rows.iter().any(|row| row.selected)
    }

    pub fn is_testing_drive(&self) -> bool {
        self.drive_test.is_some()
    }

    pub fn drive_in_use(&self) -> bool {
        self.is_ripping || self.is_testing_drive()
    }

    /// Claim the active drive for a test of how it reads (FR-03, ADR-03).
    pub fn begin_drive_test(&mut self) -> Option<(Box<dyn Drive>, ExtractionControl)> {
        if self.drive_in_use() {
            return None;
        }
        match self.open_active_drive() {
            Ok(drive) => {
                let control = ExtractionControl::default();
                self.drive_test = Some(control.clone());
                self.status_banner = format!(
                    "Testing how {} reads. This takes a minute or more...",
                    self.active_drive_id
                );
                Some((drive, control))
            }
            Err(e) => {
                self.status_banner = format!("Drive open failed: {e}");
                None
            }
        }
    }

    pub fn finish_drive_test(&mut self, result: Result<DriveQualificationReport, QualifyError>) {
        self.drive_test = None;
        let report = match result {
            Ok(report) => report,
            Err(e) => {
                self.status_banner = format!("Drive test: {e}. Saved results are unchanged");
                return;
            }
        };
        let mut profile = report.updated_profile;
        // The offset may have been declared while the test was running.
        if let Some(active) = &self.active_profile
            && active.key == profile.key
        {
            profile.offset = active.offset.clone();
        }
        self.last_probe_notes = report.notes;
        self.status_banner = match self.service.journal().upsert_drive_profile(&profile) {
            Ok(()) => format!(
                "Drive test complete for {} (CacheClearing={}, Alignment={}, SecureQualified={})",
                report.drive_id,
                report.cache_eviction_proven,
                report.accurate_stream_proven,
                profile.qualified_for_secure()
            ),
            Err(e) => format!("Could not save the drive test: {e}"),
        };
        self.active_profile = Some(profile);
    }

    pub fn is_exporting(&self) -> bool {
        self.archive_export
            .as_ref()
            .is_some_and(ArchiveExportState::is_busy)
            || self.is_building_image()
    }

    pub fn is_building_image(&self) -> bool {
        self.single_image
            .as_ref()
            .is_some_and(SingleImageState::is_running)
    }

    pub fn begin_single_image(
        &mut self,
        manifest_path: PathBuf,
        destination: PathBuf,
    ) -> Option<SingleImageJob> {
        if self.is_ripping || self.is_exporting() {
            return None;
        }
        self.image_control = ExtractionControl::default();
        let job = SingleImageJob {
            manifest_path,
            destination: destination.clone(),
            control: self.image_control.clone(),
        };
        let state = SingleImageState::Running {
            destination,
            phase: rcr_audio::SingleImagePhase::CheckingSources,
            current_file: None,
            cancel_requested: false,
        };
        self.status_banner = state.description();
        self.single_image = Some(state);
        Some(job)
    }

    pub fn apply_image_progress(&mut self, phase: rcr_audio::SingleImagePhase, path: &Path) {
        if let Some(state @ SingleImageState::Running { .. }) = &mut self.single_image {
            if let SingleImageState::Running {
                phase: current,
                current_file,
                ..
            } = state
            {
                *current = phase;
                *current_file = path.file_name().map(|s| s.to_string_lossy().into_owned());
            }
            self.status_banner = state.description();
        }
    }

    pub fn cancel_single_image(&mut self) {
        if let Some(SingleImageState::Running {
            cancel_requested, ..
        }) = &mut self.single_image
        {
            *cancel_requested = true;
            self.image_control.cancel.store(true, Ordering::SeqCst);
            self.status_banner =
                "Cancelling image export; waiting for the current file operation".into();
        }
    }

    pub fn finish_single_image(
        &mut self,
        result: Result<rcr_audio::SingleImageBuildResult, rcr_audio::AudioError>,
    ) {
        let state = match result {
            Ok(result) => {
                self.last_single_image_path = Some(result.image_flac_path.clone());
                SingleImageState::Completed(result)
            }
            Err(rcr_audio::AudioError::Cancelled) => SingleImageState::Cancelled,
            Err(error) => SingleImageState::Failed(error.to_string()),
        };
        self.status_banner = state.description();
        self.single_image = Some(state);
    }

    pub fn prepare_archive_export(&mut self, manifest_path: PathBuf) -> bool {
        if self.is_ripping || self.is_exporting() {
            return false;
        }
        self.archive_export = Some(ArchiveExportState::ChoosingDestination { manifest_path });
        self.status_banner =
            "Choose a new destination folder; existing folders cannot be replaced".into();
        true
    }

    pub fn cancel_export_selection(&mut self) {
        if matches!(
            self.archive_export,
            Some(ArchiveExportState::ChoosingDestination { .. })
        ) {
            self.archive_export = Some(ArchiveExportState::Cancelled);
            self.status_banner = "Archive export cancelled".into();
        }
    }

    pub fn begin_archive_export(&mut self, destination: PathBuf) -> Option<ArchiveExportJob> {
        let Some(ArchiveExportState::ChoosingDestination { manifest_path }) = &self.archive_export
        else {
            return None;
        };
        if self.is_ripping {
            return None;
        }
        // Never reuse a cancelled flag or the optical extraction control.
        self.export_control = ExtractionControl::default();
        let job = ArchiveExportJob {
            manifest_path: manifest_path.clone(),
            destination: destination.clone(),
            control: self.export_control.clone(),
        };
        self.archive_export = Some(ArchiveExportState::Running {
            destination,
            phase: None,
            current_file: None,
            cancel_requested: false,
        });
        self.status_banner = "Exporting saved files offline".into();
        Some(job)
    }

    pub fn apply_export_progress(&mut self, phase: rcr_app::ExportPhase, path: &Path) {
        if let Some(ArchiveExportState::Running {
            phase: current_phase,
            current_file,
            ..
        }) = &mut self.archive_export
        {
            *current_phase = Some(phase);
            *current_file = path.file_name().map(|s| s.to_string_lossy().into_owned());
        }
    }

    pub fn cancel_archive_export(&mut self) {
        if let Some(ArchiveExportState::Running {
            cancel_requested, ..
        }) = &mut self.archive_export
        {
            *cancel_requested = true;
            self.export_control.cancel.store(true, Ordering::SeqCst);
            self.status_banner =
                "Cancelling archive export; waiting for the current file operation".into();
        }
    }

    pub fn finish_archive_export(
        &mut self,
        result: Result<rcr_app::ExportOutcome, rcr_app::ExportError>,
    ) {
        let state = match result {
            Ok(outcome) => ArchiveExportState::Completed(outcome),
            Err(rcr_app::ExportError::Cancelled) => ArchiveExportState::Cancelled,
            Err(error) => ArchiveExportState::Failed(error.to_string()),
        };
        self.status_banner = state.description();
        self.archive_export = Some(state);
    }

    pub fn refresh_history(&mut self) {
        self.history = self.service.journal().list_jobs().unwrap_or_default();
    }

    pub fn apply_probe_report(&mut self, report: rcr_drive::DriveProbeReport) {
        self.last_probe_notes = report.limitations;
        let _ = self
            .service
            .journal()
            .upsert_drive_profile(&report.updated_profile);
        self.active_profile = Some(report.updated_profile);
        self.status_banner = format!(
            "Read-only probe complete for {} (TOC={}, RawAudio={}, SecureQualified={})",
            report.drive_id,
            report.toc_readable,
            report.raw_audio_readable,
            report.qualified_for_secure
        );
    }

    /// Apply decoded CD-Text metadata while preserving all locked manual edits (FR-11, PRD §8 #4).
    pub fn apply_cdtext_preserving_locks(&mut self, cdtext: &rcr_core::CdTextData) {
        let Some(ref mut meta) = self.metadata else {
            return;
        };
        self.undo_stack.push(meta.clone());
        if let Some(ref title) = cdtext.album_title
            && !meta.album.locked
        {
            meta.album.value = title.clone();
        }
        if let Some(ref artist) = cdtext.album_performer
            && !meta.album_artist.locked
        {
            meta.album_artist.value = artist.clone();
        }
        for t in &mut meta.tracks {
            let num = t.number.get();
            if let Some(tt) = cdtext.track_titles.get(&num)
                && !t.title.locked
            {
                t.title.value = tt.clone();
            }
            if let Some(tp) = cdtext.track_performers.get(&num)
                && !t.artist.locked
            {
                t.artist.value = tp.clone();
            }
            if let Some(isrc) = cdtext.track_isrcs.get(&num)
                && !t.isrc.locked
            {
                t.isrc.value = isrc.clone();
            }
        }
        for row in &mut self.track_rows {
            if let Some(t) = meta.tracks.iter().find(|m| m.number == row.number) {
                row.title = t.title.value.clone();
                row.artist = t.artist.value.clone();
            }
        }
        self.status_banner = format!(
            "Applied CD-Text metadata ({} pack(s), locked manual edits preserved)",
            cdtext.valid_packs
        );
        self.persist_metadata();
    }

    pub fn read_cdtext_from_active_drive(&mut self) {
        let Ok(drv) = self.open_active_drive() else {
            self.status_banner = "Unable to open active drive for CD-Text read".into();
            return;
        };
        if let Some(cdtext) = drv.read_cdtext() {
            self.apply_cdtext_preserving_locks(&cdtext);
        } else {
            self.status_banner =
                "No CD-Text found on inserted disc (or unsupported by current drive)".into();
        }
    }

    /// Compute non-destructive ReplayGain 2.0 album & track tags from the last verified archive (PRD §8 #4).
    pub fn compute_last_archive_replaygain(&mut self) -> Result<String, AppError> {
        let Some(ref out) = self.last_outcome else {
            return Err(AppError::InvalidSelection(
                "no completed archive available for ReplayGain analysis".into(),
            ));
        };
        let mut all_energies = Vec::new();
        let mut album_peak = 0u16;
        let mut count = 0usize;
        for t in &out.manifest.tracks {
            if let Some(art) = t.artifacts.first() {
                let p = out.archive_dir.join(&art.relative_path);
                if p.exists() {
                    let (m, energies) = rcr_audio::measure_lossless_file_replaygain(&p)?;
                    album_peak = album_peak.max(m.peak_sample);
                    all_energies.extend(energies);
                    count += 1;
                }
            }
        }
        let album = rcr_audio::finalize_from_energies(&all_energies, album_peak);
        let summary = format!(
            "ReplayGain 2.0 ({count} tracks): Album Gain {} | Album Peak {} ({:.2} LUFS; archive PCM unmodified)",
            album.gain_tag, album.peak_tag, album.integrated_lufs
        );
        self.last_replaygain_summary = Some(summary.clone());
        self.status_banner = summary.clone();
        Ok(summary)
    }

    /// Assemble a verified single-image `album.flac` + `album.image.cue` + `coverage.json` from the last archive (PRD §8 #1).
    pub fn build_last_archive_single_image(&mut self) -> Result<PathBuf, AppError> {
        let mp = self
            .last_outcome
            .as_ref()
            .and_then(|o| o.manifest_path.as_ref())
            .ok_or_else(|| {
                AppError::InvalidSelection(
                    "no published lossless manifest available for single-image export".into(),
                )
            })?
            .clone();
        let out_dir = self
            .archive_root
            .parent()
            .unwrap_or(&self.archive_root)
            .join("SingleImage")
            .join(
                self.last_outcome
                    .as_ref()
                    .unwrap()
                    .archive_dir
                    .file_name()
                    .unwrap_or_default(),
            );
        let res = rcr_audio::build_single_image_from_manifest(&mp, &out_dir)?;
        self.last_single_image_path = Some(res.image_flac_path.clone());
        self.status_banner = format!(
            "Built verified single-image FLAC + CUE ({} frames, PCM SHA-256 {}) at {}",
            res.total_frames,
            &res.combined_pcm_sha256[..12],
            res.image_flac_path.display()
        );
        Ok(res.image_flac_path)
    }

    /// Cycle accessible UI scale (`100%` -> `125%` -> `150%` -> `100%`, PRD §7 Accessibility).
    pub fn cycle_ui_scale(&mut self) {
        self.ui_scale_pct = match self.ui_scale_pct {
            100 => 125,
            125 => 150,
            _ => 100,
        };
        self.save_settings();
    }

    /// Cycle screens via Ctrl+Tab for keyboard-only navigation (PRD §7 Accessibility).
    pub fn cycle_screen(&mut self) {
        self.screen = match self.screen {
            AppScreen::FirstRun => AppScreen::Workspace,
            AppScreen::Workspace => AppScreen::Review,
            AppScreen::Review => AppScreen::History,
            AppScreen::History => AppScreen::FirstRun,
        };
    }

    /// Clear cached provider metadata separately from audio files and session history (PRD §7 Privacy).
    pub fn clear_metadata_cache_keep_audio(&mut self) -> Result<(), String> {
        if let Some(ref path) = self.cache_path {
            let cache = rcr_providers::ProviderCache::open(path).map_err(|e| e.to_string())?;
            cache.clear_all().map_err(|e| e.to_string())?;
        }
        self.release_candidates.clear();
        self.status_banner =
            "Metadata cache cleared (archived audio and session history untouched)".into();
        Ok(())
    }

    pub fn refresh_drives(&mut self) {
        self.discovered_system_drives = discover_system_drives();
        let mut drives: Vec<String> = self
            .discovered_system_drives
            .iter()
            .map(|d| d.id.clone())
            .collect();
        drives.push("sim:golden".into());
        self.available_drives = drives;
        if !self.available_drives.contains(&self.active_drive_id) {
            self.active_drive_id = self
                .available_drives
                .first()
                .cloned()
                .unwrap_or_else(|| "sim:golden".into());
        }
    }

    pub fn cycle_drive(&mut self) {
        if self.available_drives.is_empty() || self.drive_in_use() {
            return;
        }
        let idx = self
            .available_drives
            .iter()
            .position(|d| d == &self.active_drive_id)
            .unwrap_or(0);
        let next = (idx + 1) % self.available_drives.len();
        self.active_drive_id = self.available_drives[next].clone();
        let _ = self.load_active_drive();
    }

    pub fn open_active_drive(&self) -> Result<Box<dyn Drive>, AppError> {
        let base: Box<dyn Drive> = if let Some(sys) = self
            .discovered_system_drives
            .iter()
            .find(|d| d.id == self.active_drive_id)
            .cloned()
        {
            open_system_drive(sys).map_err(AppError::Drive)?
        } else {
            Box::new(SimulatedDrive::from_fixture(
                self.active_drive_id.clone(),
                FixtureConfig::default(),
            ))
        };

        // FR-03: Apply persisted per-drive profile matching exact hardware/firmware/bridge key!
        let key = base.profile().key.canonical_id();
        if let Ok(Some(saved)) = self.service.journal().get_drive_profile(&key) {
            return Ok(Box::new(ProfileOverrideDrive {
                inner: base,
                profile: saved,
            }));
        }
        Ok(base)
    }

    pub fn load_active_drive(&mut self) -> Result<(), AppError> {
        match self
            .open_active_drive()
            .and_then(|mut drv| self.load_drive(drv.as_mut()))
        {
            Ok(()) => Ok(()),
            Err(e) => {
                self.status_banner = format!("Drive {}: {e}", self.active_drive_id);
                if matches!(e, AppError::Drive(rcr_core::DriveError::NoMedia)) {
                    self.active_snapshot = None;
                    self.track_rows.clear();
                    self.metadata = None;
                    self.baseline_metadata = None;
                    self.release_candidates.clear();
                }
                Err(e)
            }
        }
    }

    pub fn probe_active_drive(&mut self) -> Result<(), AppError> {
        let mut drv = self.open_active_drive()?;
        let report = run_readonly_drive_probe(drv.as_mut())?;
        self.last_probe_notes = report.limitations;
        let _ = self
            .service
            .journal()
            .upsert_drive_profile(&report.updated_profile);
        self.active_profile = Some(report.updated_profile);
        self.status_banner = format!(
            "Read-only probe complete for {} (TOC={}, RawAudio={}, SecureQualified={})",
            report.drive_id,
            report.toc_readable,
            report.raw_audio_readable,
            report.qualified_for_secure
        );
        Ok(())
    }

    pub fn cycle_mode(&mut self) {
        if self.is_ripping {
            return;
        }
        self.mode = match self.mode {
            ExtractionMode::Secure => ExtractionMode::TestAndCopy,
            ExtractionMode::TestAndCopy => ExtractionMode::Burst,
            ExtractionMode::Burst => ExtractionMode::Secure,
        };
        self.save_settings();
    }

    pub fn cycle_lossless_format(&mut self) {
        if self.is_ripping {
            return;
        }
        let has_flac = self.targets.contains(&AudioCodec::Flac);
        let has_wav = self.targets.contains(&AudioCodec::Wav);
        let mp3_opt = self
            .targets
            .iter()
            .copied()
            .find(|c| matches!(c, AudioCodec::Mp3(_)));
        let mut next = match (has_flac, has_wav) {
            (true, false) => vec![AudioCodec::Wav],
            (false, true) => vec![AudioCodec::Flac, AudioCodec::Wav],
            _ => vec![AudioCodec::Flac],
        };
        if let Some(m) = mp3_opt {
            next.push(m);
        }
        self.targets = next;
    }

    /// Cycle optional simultaneous portable MP3 derivative target (Off -> V0 -> V2 -> 320 -> Off, FR-09).
    pub fn cycle_portable_mp3_target(&mut self) {
        if self.is_ripping {
            return;
        }
        let cur = self.targets.iter().find_map(|c| match c {
            AudioCodec::Mp3(p) => Some(*p),
            _ => None,
        });
        self.targets.retain(|c| !matches!(c, AudioCodec::Mp3(_)));
        let next = match cur {
            None => Some(rcr_audio::Mp3Preset::V0),
            Some(rcr_audio::Mp3Preset::V0) => Some(rcr_audio::Mp3Preset::V2),
            Some(rcr_audio::Mp3Preset::V2) => Some(rcr_audio::Mp3Preset::Cbr320),
            Some(rcr_audio::Mp3Preset::Cbr320) => None,
        };
        if let Some(p) = next {
            self.portable_mp3_preset = p;
            self.targets.push(AudioCodec::Mp3(p));
        }
    }

    /// Cycle portable MP3 preset for offline re-encode on the Review screen (V0 -> V2 -> 320, FR-09).
    pub fn cycle_review_mp3_preset(&mut self) {
        self.portable_mp3_preset = match self.portable_mp3_preset {
            rcr_audio::Mp3Preset::V0 => rcr_audio::Mp3Preset::V2,
            rcr_audio::Mp3Preset::V2 => rcr_audio::Mp3Preset::Cbr320,
            rcr_audio::Mp3Preset::Cbr320 => rcr_audio::Mp3Preset::V0,
        };
    }

    pub fn portable_mp3_target_label(&self) -> String {
        match self.targets.iter().find_map(|c| match c {
            AudioCodec::Mp3(p) => Some(*p),
            _ => None,
        }) {
            Some(p) => format!("MP3 {}", p.label()),
            None => "Off".into(),
        }
    }

    pub fn move_focus_up(&mut self) {
        if self.focused_row > 0 {
            self.focused_row -= 1;
        }
    }

    pub fn move_focus_down(&mut self) {
        if self.focused_row + 1 < self.track_rows.len() {
            self.focused_row += 1;
        }
    }

    pub fn toggle_focused_selection(&mut self) {
        let idx = self.focused_row;
        self.toggle_track_selection(idx);
    }

    pub fn toggle_focused_expanded(&mut self) {
        let idx = self.focused_row;
        self.toggle_row_expanded(idx);
    }

    pub fn request_cancel(&mut self) {
        if self.is_building_image() {
            self.cancel_single_image();
            return;
        }
        if self.is_exporting() {
            self.cancel_archive_export();
            return;
        }
        if self.is_testing_drive() {
            self.cancel_drive_test();
            return;
        }
        self.control.cancel.store(true, Ordering::SeqCst);
        self.status_banner = "Cancellation requested — waiting for active device command".into();
    }

    pub fn cancel_drive_test(&mut self) {
        if let Some(control) = &self.drive_test {
            control.cancel.store(true, Ordering::SeqCst);
            self.status_banner = "Cancelling the drive test...".into();
        }
    }

    pub fn toggle_pause(&mut self) {
        if !self.is_ripping {
            return;
        }
        self.is_paused = !self.is_paused;
        self.control.pause.store(self.is_paused, Ordering::SeqCst);
        self.status_banner = if self.is_paused {
            "Paused between safe chunks".into()
        } else {
            "Resumed extraction".into()
        };
    }

    pub fn select_only_affected_tracks(&mut self) {
        let affected: BTreeSet<TrackNumber> =
            self.affected_tracks_for_retry().into_iter().collect();
        if affected.is_empty() {
            return;
        }
        for row in &mut self.track_rows {
            row.selected = affected.contains(&row.number);
        }
        // FR-16: Attach prior job_id so Retry resumes the existing session instead of colliding on disk!
        if let Some(ref out) = self.last_outcome {
            self.resume_job_id = Some(out.job_id.clone());
        }
        self.screen = AppScreen::Workspace;
        self.status_banner = format!(
            "Selected {} affected track(s) to resume session {}",
            affected.len(),
            self.resume_job_id
                .as_deref()
                .map(|id| &id[..id.len().min(8)])
                .unwrap_or("new")
        );
    }

    /// Arm resuming a prior session from the History screen (FR-16).
    pub fn prepare_resume_history_job(&mut self, job_id: &str) {
        let req = match self.service.resume_request(job_id) {
            Ok(req) => req,
            Err(err) => {
                self.status_banner = format!("Cannot resume: {err}");
                return;
            }
        };
        self.archive_root = req.archive_root;
        self.portable_root = req.portable_root;
        self.mode = req.mode;
        self.targets = req.targets;
        self.metadata = req.metadata;
        self.naming = req.naming;
        self.write_cover_sidecar = req.write_cover_sidecar;
        self.resume_job_id = Some(job_id.to_string());
        for row in &mut self.track_rows {
            row.selected = req
                .selected_tracks
                .as_ref()
                .is_some_and(|tracks| tracks.contains(&row.number));
            if let Some(track) = self
                .metadata
                .as_ref()
                .and_then(|meta| meta.tracks.iter().find(|track| track.number == row.number))
            {
                row.title = track.title.value.clone();
                row.artist = track.artist.value.clone();
            }
        }
        self.screen = AppScreen::Workspace;
        self.status_banner = format!(
            "Armed resume for job {} — press Rip to skip verified tracks and finish remaining tracks",
            &job_id[..job_id.len().min(8)]
        );
    }

    pub fn clear_history_keep_audio(&mut self) -> Result<(), AppError> {
        self.service.journal().clear_history()?;
        self.history.clear();
        self.status_banner = "Session history cleared (archived audio files untouched)".into();
        Ok(())
    }

    /// Build a `RipRequest` snapshot suitable for running on a background worker thread (ADR-01).
    pub fn build_rip_request(&self, dry_run_no_publish: bool) -> RipRequest {
        if let Some(id) = &self.resume_job_id
            && let Ok(mut req) = self.service.resume_request(id)
        {
            // Keep the original selection so completed tracks remain in the manifest. Other
            // UI changes must reach the service's identity check, never be silently ignored.
            req.archive_root = self.archive_root.clone();
            req.portable_root = self.portable_root.clone();
            req.mode = self.mode;
            req.targets = self.targets.clone();
            req.metadata = self.metadata.clone();
            req.naming = self.naming.clone();
            req.write_cover_sidecar = self.write_cover_sidecar;
            req.offline = self.offline_mode;
            return req;
        }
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
        req.selected_tracks = if self.resume_job_id.is_some() {
            // When resuming a session, pass full track list so completed tracks reconcile cleanly without dropping them from CUE/manifest!
            Some(self.track_rows.iter().map(|r| r.number).collect())
        } else {
            Some(selected)
        };
        req.resume_job_id = self.resume_job_id.clone();
        req.metadata = self.metadata.clone();
        req.naming = self.naming.clone();
        req.offline = self.offline_mode;
        req.write_cover_sidecar = self.write_cover_sidecar;
        req.dry_run_no_publish = dry_run_no_publish;
        req
    }

    /// Apply a live 10 Hz `JobEvent` streamed from the background extraction worker (ADR-01).
    pub fn apply_live_event(&mut self, ev: &JobEvent) {
        match &ev.kind {
            EventKind::JobStarted => {
                self.active_phase_label = "Reading".into();
                self.album_progress_pct = 1;
            }
            EventKind::TrackPhaseChanged { phase } => {
                self.active_phase_label = format!("{phase:?}");
                if let Some(tn) = ev.track
                    && let Some(row) = self.track_rows.iter_mut().find(|r| r.number == tn)
                {
                    row.extraction_badge = format!("{phase:?}");
                }
            }
            EventKind::Progress {
                phase,
                track_sectors_done,
                track_sectors_total,
                album_sectors_done,
                album_sectors_total,
                attempts,
                speed_x,
                elapsed_ms,
                eta_ms,
            } => {
                self.active_phase_label = format!("{phase:?}");
                self.effective_speed_x = *speed_x;
                self.elapsed_ms = *elapsed_ms;
                self.stable_eta_ms = *eta_ms;
                if *album_sectors_total > 0 {
                    self.album_progress_pct = ((*album_sectors_done as u64 * 100)
                        / *album_sectors_total as u64)
                        .min(99) as u8;
                }
                if let Some(tn) = ev.track
                    && let Some(row) = self.track_rows.iter_mut().find(|r| r.number == tn)
                {
                    if *track_sectors_total > 0 {
                        row.progress_pct = ((*track_sectors_done as u64 * 100)
                            / *track_sectors_total as u64)
                            .min(100) as u8;
                    }
                    row.attempts = *attempts;
                }
            }
            EventKind::TrackCompleted { result, retries } => {
                if let Some(tn) = ev.track
                    && let Some(row) = self.track_rows.iter_mut().find(|r| r.number == tn)
                {
                    row.progress_pct = 100;
                    row.attempts = row.attempts.max(1 + *retries);
                    row.extraction_badge = result.display_label().into();
                }
            }
            EventKind::Warning { message } => {
                self.status_banner = message.clone();
            }
            EventKind::JobFinished { phase, .. } => {
                self.active_phase_label = format!("{phase:?}");
            }
        }
    }

    pub fn toggle_compilation(&mut self) {
        if let Some(ref mut meta) = self.metadata {
            self.undo_stack.push(meta.clone());
            meta.is_compilation = !meta.is_compilation;
            if meta.is_compilation && !meta.album_artist.locked {
                meta.album_artist.set_manual("Various Artists");
            }
            self.status_banner = if meta.is_compilation {
                "Marked as compilation album (Various Artists)".into()
            } else {
                "Marked as single-artist album".into()
            };
        }
        self.persist_metadata();
    }

    /// Persist a manual offset declaration for the active drive profile (FR-03, ADR-03).
    /// Manual declarations alone NEVER qualify a drive for local secure rereads.
    pub fn set_manual_offset(&mut self, offset_frames: i32) -> Result<(), AppError> {
        let Some(ref mut profile) = self.active_profile else {
            return Err(AppError::InvalidSelection("no active drive profile".into()));
        };
        profile.offset = rcr_core::OffsetCorrection::Known {
            frames: offset_frames,
            source: rcr_core::OffsetSource::ManualDeclaration,
            calibrated_utc: Some(chrono::Utc::now()),
        };
        profile.evidence_date_utc = Some(chrono::Utc::now());
        self.service.journal().upsert_drive_profile(profile)?;
        self.status_banner = format!(
            "Saved manual offset {:+} frames (source=manual_declaration; qualified_for_secure={})",
            offset_frames,
            profile.qualified_for_secure()
        );
        Ok(())
    }

    /// Compute separate count-by-result tallies for the Review screen (PRD §3 & §5).
    pub fn review_result_counts(&self) -> Option<ReviewResultCounts> {
        let out = self.last_outcome.as_ref()?;
        let mut c = ReviewResultCounts::default();
        for t in &out.manifest.tracks {
            match t.extraction.result {
                ExtractionResult::SecureLocal => c.secure_local += 1,
                ExtractionResult::RecoveredLocal => c.recovered_local += 1,
                ExtractionResult::RepeatedUnconfirmed => c.repeated_unconfirmed += 1,
                ExtractionResult::Burst => c.burst += 1,
                ExtractionResult::Unresolved
                | ExtractionResult::Interrupted
                | ExtractionResult::Cancelled => c.unresolved_or_interrupted += 1,
            }
            if t.artifacts.is_empty() {
                // Pending or blocked publication
            } else if t
                .artifacts
                .iter()
                .all(|a| a.validation_outcome == FileValidationOutcome::FileChecked)
            {
                c.file_checked += 1;
            } else {
                c.file_failed += 1;
            }
            match t.accurate_rip.status {
                rcr_core::AccurateRipStatus::Verified => c.reference_match += 1,
                rcr_core::AccurateRipStatus::Mismatch => c.reference_mismatch += 1,
                _ => c.reference_not_checked += 1,
            }
        }
        Some(c)
    }

    /// Produce actionable track-level explanations in MM:SS.mmm track time (PRD §3 Review).
    pub fn review_actionable_explanations(&self) -> Vec<String> {
        let Some(ref out) = self.last_outcome else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        for t in &out.manifest.tracks {
            let tn = t.number.get();
            if !t.extraction.unresolved.is_empty() {
                let spans: Vec<String> = t
                    .extraction
                    .unresolved
                    .iter()
                    .map(|r| {
                        let s = ((r.start_lba.0 - t.start_lba.0).max(0) as u64) * 588;
                        let e = ((r.end_lba_exclusive.0 - t.start_lba.0).max(0) as u64) * 588;
                        format!("{}–{}", format_track_time(s), format_track_time(e))
                    })
                    .collect();
                lines.push(format!(
                    "Track {tn} has inconsistent reads at {}. No archive file was published for track {tn}. Retry this track or retain the incomplete session.",
                    spans.join(", ")
                ));
            } else if !t.extraction.recovered.is_empty() {
                let spans: Vec<String> = t
                    .extraction
                    .recovered
                    .iter()
                    .map(|r| {
                        let s = ((r.start_lba.0 - t.start_lba.0).max(0) as u64) * 588;
                        let e = ((r.end_lba_exclusive.0 - t.start_lba.0).max(0) as u64) * 588;
                        format!("{}–{}", format_track_time(s), format_track_time(e))
                    })
                    .collect();
                lines.push(format!(
                    "Track {tn} recovered locally after discrepancies at {} (review recorded ranges).",
                    spans.join(", ")
                ));
            } else if t.extraction.result == ExtractionResult::RepeatedUnconfirmed {
                lines.push(format!(
                    "Track {tn} reads agreed but drive capability is unqualified (Repeated, unconfirmed). Calibrate offset/cache or try a qualified drive."
                ));
            }
            if t.accurate_rip.status == rcr_core::AccurateRipStatus::Mismatch {
                lines.push(format!(
                    "Track {tn} has a Reference mismatch against AccurateRip — check pressing, boundaries, and drive correction."
                ));
            }
        }
        lines
    }

    pub fn begin_inline_edit(&mut self, target: InlineEditTarget) {
        let initial = match target {
            InlineEditTarget::AlbumTitle => self
                .metadata
                .as_ref()
                .map(|m| m.album.value.clone())
                .unwrap_or_default(),
            InlineEditTarget::AlbumArtist => self
                .metadata
                .as_ref()
                .map(|m| m.album_artist.value.clone())
                .unwrap_or_default(),
            InlineEditTarget::ReleaseDate => self
                .metadata
                .as_ref()
                .map(|m| m.release_date.value.clone())
                .unwrap_or_default(),
            InlineEditTarget::OriginalDate => self
                .metadata
                .as_ref()
                .map(|m| m.original_date.value.clone())
                .unwrap_or_default(),
            InlineEditTarget::Genre => self
                .metadata
                .as_ref()
                .map(|m| m.genre.value.clone())
                .unwrap_or_default(),
            InlineEditTarget::DiscNumber => self
                .metadata
                .as_ref()
                .map(|m| m.disc_number.to_string())
                .unwrap_or_else(|| "1".into()),
            InlineEditTarget::DiscTotal => self
                .metadata
                .as_ref()
                .map(|m| m.disc_total.to_string())
                .unwrap_or_else(|| "1".into()),
            InlineEditTarget::EditionSuffix => self
                .metadata
                .as_ref()
                .and_then(|m| m.edition_suffix.clone())
                .unwrap_or_default(),
            InlineEditTarget::TrackTitle(idx) => self
                .track_rows
                .get(idx)
                .map(|r| r.title.clone())
                .unwrap_or_default(),
            InlineEditTarget::TrackArtist(idx) => self
                .track_rows
                .get(idx)
                .map(|r| r.artist.clone())
                .unwrap_or_default(),
            InlineEditTarget::TrackComposer(idx) => self
                .track_rows
                .get(idx)
                .and_then(|r| {
                    self.metadata
                        .as_ref()?
                        .tracks
                        .iter()
                        .find(|t| t.number == r.number)
                        .map(|t| t.composer.value.clone())
                })
                .unwrap_or_default(),
            InlineEditTarget::TrackIsrc(idx) => self
                .track_rows
                .get(idx)
                .and_then(|r| {
                    self.metadata
                        .as_ref()?
                        .tracks
                        .iter()
                        .find(|t| t.number == r.number)
                        .map(|t| t.isrc.value.clone())
                })
                .unwrap_or_default(),
            InlineEditTarget::ArchiveRoot => self.archive_root.display().to_string(),
            InlineEditTarget::PortableRoot => self
                .portable_root
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            InlineEditTarget::ManualOffset => self
                .active_profile
                .as_ref()
                .map(|p| p.offset.effective_frames().to_string())
                .unwrap_or_else(|| "0".into()),
            InlineEditTarget::SearchQuery => String::new(),
            InlineEditTarget::LocalCoverPath => String::new(),
            InlineEditTarget::NamingTemplate => {
                if self.metadata.as_ref().is_some_and(|m| m.is_compilation) {
                    self.naming.compilation_track_template.clone()
                } else {
                    self.naming.track_file_template.clone()
                }
            }
            InlineEditTarget::AlbumDirTemplate => self.naming.album_dir_template.clone(),
            InlineEditTarget::CompilationTrackTemplate => {
                self.naming.compilation_track_template.clone()
            }
        };
        self.active_edit = Some((target, initial));
    }

    pub fn push_edit_text(&mut self, text: &str) {
        if let Some((_, ref mut buf)) = self.active_edit {
            buf.push_str(text);
        }
    }

    pub fn backspace_edit_text(&mut self) {
        if let Some((_, ref mut buf)) = self.active_edit {
            buf.pop();
        }
    }

    pub fn cancel_inline_edit(&mut self) {
        self.active_edit = None;
    }

    pub fn commit_inline_edit(&mut self) -> bool {
        let Some((target, value)) = self.active_edit.take() else {
            return false;
        };
        match target {
            InlineEditTarget::AlbumTitle => self.edit_album_title(value),
            InlineEditTarget::AlbumArtist => {
                if let Some(ref mut meta) = self.metadata {
                    self.undo_stack.push(meta.clone());
                    meta.album_artist.set_manual(value);
                }
            }
            InlineEditTarget::ReleaseDate => {
                if let Some(ref mut meta) = self.metadata {
                    self.undo_stack.push(meta.clone());
                    meta.release_date.set_manual(value);
                }
            }
            InlineEditTarget::OriginalDate => {
                if let Some(ref mut meta) = self.metadata {
                    self.undo_stack.push(meta.clone());
                    meta.original_date.set_manual(value);
                }
            }
            InlineEditTarget::Genre => {
                if let Some(ref mut meta) = self.metadata {
                    self.undo_stack.push(meta.clone());
                    meta.genre.set_manual(value);
                }
            }
            InlineEditTarget::DiscNumber => {
                if let Ok(n) = value.trim().parse::<u16>()
                    && n >= 1
                    && let Some(ref mut meta) = self.metadata
                {
                    self.undo_stack.push(meta.clone());
                    meta.disc_number = n;
                    if meta.disc_total < n {
                        meta.disc_total = n;
                    }
                }
            }
            InlineEditTarget::DiscTotal => {
                if let Ok(n) = value.trim().parse::<u16>()
                    && n >= 1
                    && let Some(ref mut meta) = self.metadata
                {
                    self.undo_stack.push(meta.clone());
                    meta.disc_total = n.max(meta.disc_number);
                }
            }
            InlineEditTarget::EditionSuffix => {
                if let Some(ref mut meta) = self.metadata {
                    self.undo_stack.push(meta.clone());
                    let trimmed = value.trim();
                    meta.edition_suffix = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
            }
            InlineEditTarget::TrackTitle(idx) => {
                if let Some(tn) = self.track_rows.get(idx).map(|r| r.number) {
                    self.edit_track_title(tn, value);
                }
            }
            InlineEditTarget::TrackArtist(idx) => {
                if let Some(tn) = self.track_rows.get(idx).map(|r| r.number) {
                    if let Some(ref mut meta) = self.metadata {
                        self.undo_stack.push(meta.clone());
                        if let Some(t) = meta.tracks.iter_mut().find(|t| t.number == tn) {
                            t.artist.set_manual(value.clone());
                        }
                    }
                    if let Some(row) = self.track_rows.get_mut(idx) {
                        row.artist = value;
                    }
                }
            }
            InlineEditTarget::TrackComposer(idx) => {
                if let Some(tn) = self.track_rows.get(idx).map(|r| r.number)
                    && let Some(ref mut meta) = self.metadata
                {
                    self.undo_stack.push(meta.clone());
                    if let Some(t) = meta.tracks.iter_mut().find(|t| t.number == tn) {
                        t.composer.set_manual(value);
                    }
                }
            }
            InlineEditTarget::TrackIsrc(idx) => {
                if let Some(tn) = self.track_rows.get(idx).map(|r| r.number)
                    && let Some(ref mut meta) = self.metadata
                {
                    self.undo_stack.push(meta.clone());
                    if let Some(t) = meta.tracks.iter_mut().find(|t| t.number == tn) {
                        t.isrc.set_manual(value);
                    }
                }
            }
            InlineEditTarget::ArchiveRoot => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    self.archive_root = PathBuf::from(trimmed);
                    self.save_settings();
                    self.status_banner =
                        format!("Archive root updated to {}", self.archive_root.display());
                }
            }
            InlineEditTarget::PortableRoot => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    self.portable_root = None;
                    self.save_settings();
                    self.status_banner = "Portable root disabled".into();
                } else {
                    self.portable_root = Some(PathBuf::from(trimmed));
                    self.save_settings();
                    self.status_banner = format!("Portable root updated to {trimmed}");
                }
            }
            InlineEditTarget::ManualOffset => match value.trim().parse::<i32>() {
                Ok(frames) => {
                    if let Err(e) = self.set_manual_offset(frames) {
                        self.status_banner = format!("Offset update failed: {e}");
                    }
                }
                Err(_) => {
                    self.status_banner =
                        "Invalid offset: enter a signed integer in stereo sample frames (e.g. +6 or -6)"
                            .into();
                }
            },
            InlineEditTarget::SearchQuery => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    self.pending_search_query = Some(trimmed.to_string());
                }
            }
            InlineEditTarget::LocalCoverPath => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    let p = PathBuf::from(trimmed);
                    if let Err(e) = self.load_local_cover_art(&p) {
                        self.status_banner = format!("Cover art ignored (audio unaffected): {e}");
                    }
                }
            }
            InlineEditTarget::NamingTemplate => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    if self.metadata.as_ref().is_some_and(|m| m.is_compilation) {
                        self.naming.compilation_track_template = trimmed.to_string();
                    } else {
                        self.naming.track_file_template = trimmed.to_string();
                    }
                    self.status_banner = format!("Updated track naming template: {trimmed}");
                }
            }
            InlineEditTarget::AlbumDirTemplate => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    self.naming.album_dir_template = trimmed.to_string();
                    self.status_banner = format!("Updated album directory template: {trimmed}");
                }
            }
            InlineEditTarget::CompilationTrackTemplate => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    self.naming.compilation_track_template = trimmed.to_string();
                    self.status_banner = format!("Updated compilation track template: {trimmed}");
                }
            }
        }
        self.persist_metadata();
        true
    }

    /// Load and pre-validate a local cover art image (FR-12). Invalid images return Err and leave audio/metadata intact.
    pub fn load_local_cover_art(&mut self, path: &Path) -> Result<(), String> {
        let bytes = std::fs::read(path).map_err(|e| format!("failed to read cover file: {e}"))?;
        let cover = rcr_providers::validate_cover_art_bytes(
            &bytes,
            format!(
                "local:{}",
                path.file_name().and_then(|s| s.to_str()).unwrap_or("cover")
            ),
        )
        .map_err(|e| e.to_string())?;
        if let Some(ref mut meta) = self.metadata {
            self.undo_stack.push(meta.clone());
            meta.cover_art = Some(cover);
            self.status_banner = "Cover art validated and attached".into();
        }
        self.persist_metadata();
        Ok(())
    }

    pub fn remove_cover_art(&mut self) {
        if let Some(ref mut meta) = self.metadata {
            self.undo_stack.push(meta.clone());
            meta.cover_art = None;
            self.status_banner = "Cover art removed".into();
        }
        self.persist_metadata();
    }

    pub fn select_release_candidate(&mut self, index: usize) -> bool {
        let Some(cand) = self.release_candidates.get(index).cloned() else {
            return false;
        };
        self.preview_release_candidate(&cand);
        self.status_banner = format!(
            "Applied release: {} — {} ({}, locked edits preserved)",
            cand.artist,
            cand.title,
            cand.country.as_deref().unwrap_or("?")
        );
        true
    }

    /// Apply a completed background `RipOutcome` back onto the UI controller state.
    pub fn finish_background_extraction(&mut self, outcome: RipOutcome) {
        self.is_ripping = false;
        self.is_paused = false;
        self.resume_job_id = None;
        self.control.cancel.store(false, Ordering::SeqCst);
        self.control.pause.store(false, Ordering::SeqCst);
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
    }

    pub fn load_drive(&mut self, drive: &mut dyn Drive) -> Result<(), AppError> {
        let profile = drive.profile();
        let snap = drive.inspect()?;
        self.apply_loaded_snapshot(drive.id().to_string(), profile, snap)
    }

    pub fn toggle_theme(&mut self) {
        self.theme = match self.theme {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
        self.save_settings();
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
        self.persist_metadata();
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
        self.persist_metadata();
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
            self.persist_metadata();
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
        self.persist_metadata();
    }

    /// Guard discarding unsaved manual edits with explicit confirmation and ACTUALLY restore baseline metadata (PRD §3).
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
        if let Some(ref baseline) = self.baseline_metadata {
            self.metadata = Some(baseline.clone());
            for row in &mut self.track_rows {
                if let Some(t) = baseline.tracks.iter().find(|t| t.number == row.number) {
                    row.title = t.title.value.clone();
                    row.artist = t.artist.value.clone();
                }
            }
            self.status_banner = "Manual metadata edits discarded and restored to baseline".into();
        }
        self.persist_metadata();
        true
    }

    pub fn can_eject(&self) -> bool {
        !self.drive_in_use() && !self.service.locks().is_locked(&self.active_drive_id)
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
        if self.is_exporting() {
            return Err(AppError::InvalidSelection(
                "wait for archive export to finish".into(),
            ));
        }
        let req = self.build_rip_request(dry_run_no_publish);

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

    /// Run non-destructive listening-advice analysis across saved lossless tracks (PRD §8 #2).
    pub fn analyze_last_archive_listening_advice(
        &mut self,
    ) -> Result<Vec<(TrackNumber, rcr_audio::ListeningAdviceReport)>, AppError> {
        let Some(ref out) = self.last_outcome else {
            return Err(AppError::InvalidSelection(
                "no completed archive to analyze".into(),
            ));
        };
        let mut results = Vec::new();
        for t in &out.manifest.tracks {
            if let Some(art) = t.artifacts.first() {
                let p = out.archive_dir.join(&art.relative_path);
                if p.exists() {
                    let report = rcr_audio::analyze_lossless_file_listening_advice(&p)?;
                    results.push((t.number, report));
                }
            }
        }
        self.last_listening_advice = results.clone();
        self.status_banner = format!(
            "Listening advice complete for {} track(s) (advisory only; archive PCM unmodified)",
            results.len()
        );
        Ok(results)
    }

    pub fn export_last_diagnostics(&self) -> Option<String> {
        self.last_outcome
            .as_ref()
            .map(|o| export_sanitized_diagnostics(&o.manifest))
    }

    /// Save privacy-sanitized diagnostic report into the archive directory (PRD §3 Review, §7 Privacy).
    pub fn save_sanitized_diagnostics(&self) -> Result<PathBuf, AppError> {
        let Some(ref out) = self.last_outcome else {
            return Err(AppError::InvalidSelection(
                "no completed session available for diagnostic export".into(),
            ));
        };
        let text = export_sanitized_diagnostics(&out.manifest);
        std::fs::create_dir_all(&out.archive_dir)?;
        let path = out.archive_dir.join("diagnostic-report.txt");
        std::fs::write(&path, text)?;
        Ok(path)
    }

    /// Re-encode portable MP3 copies from the verified lossless archive with zero optical reads (PRD §3 Review, FR-09).
    pub fn reencode_last_archive_to_portable(
        &self,
        preset: rcr_audio::Mp3Preset,
    ) -> Result<Vec<PathBuf>, AppError> {
        let mp = self
            .last_outcome
            .as_ref()
            .and_then(|o| o.manifest_path.as_ref())
            .ok_or_else(|| {
                AppError::InvalidSelection("no published lossless manifest to re-encode".into())
            })?;
        let portable_root = self.portable_root.clone().unwrap_or_else(|| {
            self.archive_root
                .parent()
                .unwrap_or(&self.archive_root)
                .join("Portable")
        });
        self.service.reencode_portable_from_manifest(
            mp,
            preset,
            &portable_root,
            self.metadata.as_ref(),
        )
    }

    /// Format live speed/elapsed/ETA line showing ETA only when stable (PRD §3).
    pub fn timing_summary_label(&self) -> String {
        let speed = self
            .effective_speed_x
            .map(|s| format!("{s:.1}x"))
            .unwrap_or_else(|| "—".into());
        let elapsed_s = self.elapsed_ms / 1000;
        let eta = self
            .stable_eta_ms
            .map(|ms| format!("{}s", ms / 1000))
            .unwrap_or_else(|| "stabilizing…".into());
        format!("Speed: {speed} | Elapsed: {elapsed_s}s | ETA: {eta}")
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

struct ProfileOverrideDrive {
    inner: Box<dyn Drive>,
    profile: DriveProfile,
}

impl Drive for ProfileOverrideDrive {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn profile(&self) -> DriveProfile {
        self.profile.clone()
    }
    fn inspect(&mut self) -> Result<DiscSnapshot, rcr_core::DriveError> {
        self.inner.inspect()
    }
    fn read_once(
        &mut self,
        req: rcr_core::ReadRequest,
    ) -> Result<rcr_core::Observation, rcr_core::DriveError> {
        self.inner.read_once(req)
    }
    fn eject(&mut self) -> Result<(), rcr_core::DriveError> {
        self.inner.eject()
    }
    fn read_cdtext(&self) -> Option<rcr_core::CdTextData> {
        self.inner.read_cdtext()
    }
}
