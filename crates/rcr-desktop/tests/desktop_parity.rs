use rcr_app::Journal;
use rcr_core::{
    AlbumMetadata, EditableField, GOLDEN_TRACK1_SHA256, GOLDEN_TRACK2_SHA256, ReleaseCandidate,
    RipManifestV1, TrackNumber,
};
use rcr_desktop::{DesktopController, ThemeMode};
use rcr_drive::{FaultKind, FixtureConfig, ScriptedFault, SimulatedDrive};
use std::path::PathBuf;
use tempfile::tempdir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn desktop_and_cli_produce_identical_normalized_evidence_on_golden_fixture() {
    // FR-17: Same synthetic input produces identical evidence in both clients after removing run-specific fields!
    let dir_desktop = tempdir().unwrap();
    let dir_cli = tempdir().unwrap();

    let fixture_path = repo_root().join("fixtures/two-track.json");

    // 1. Desktop controller run
    let mut ctrl = DesktopController::new(
        Journal::open_in_memory().unwrap(),
        dir_desktop.path().to_path_buf(),
    );
    let mut sim_desktop = ctrl.load_fixture_file(&fixture_path).unwrap();
    let desktop_manifest = ctrl
        .run_extraction(&mut sim_desktop, true)
        .unwrap()
        .manifest
        .normalized_for_parity();

    // 2. Direct shared RipService run matching CLI `rcr simulate --fixture ... --offline --json`
    let raw = std::fs::read_to_string(&fixture_path).unwrap();
    let cfg: FixtureConfig = serde_json::from_str(&raw).unwrap();
    let mut sim_cli = SimulatedDrive::from_fixture(format!("sim:{}", cfg.name), cfg);
    let cli_service = rcr_app::RipService::new(Journal::open_in_memory().unwrap());
    let mut cli_req = rcr_app::RipRequest::default_secure_flac(dir_cli.path().to_path_buf());
    cli_req.dry_run_no_publish = true;
    let cli_manifest = cli_service
        .run_rip(
            &mut sim_cli,
            &cli_req,
            &rcr_drive::ExtractionControl::default(),
            None,
        )
        .unwrap()
        .manifest
        .normalized_for_parity();

    assert_eq!(desktop_manifest, cli_manifest);
    assert_eq!(
        desktop_manifest.tracks[0].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK1_SHA256)
    );
    assert_eq!(
        desktop_manifest.tracks[1].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK2_SHA256)
    );
}

#[test]
fn desktop_workspace_preserves_edits_undo_separate_badges_and_problem_timeline() {
    let dir = tempdir().unwrap();
    let mut ctrl =
        DesktopController::new(Journal::open_in_memory().unwrap(), dir.path().to_path_buf());

    let cfg = FixtureConfig {
        name: "scratched".into(),
        faults: vec![
            ScriptedFault {
                lba: rcr_core::Lba(20),
                fault: FaultKind::CorruptByte {
                    attempt: Some(1),
                    byte_offset: 0,
                    xor_mask: 0xAA,
                },
            },
            ScriptedFault {
                lba: rcr_core::Lba(460),
                fault: FaultKind::AlternatingBytes {
                    xor_a: 0x0F,
                    xor_b: 0xF0,
                },
            },
        ],
        ..FixtureConfig::default()
    };
    let mut sim = SimulatedDrive::from_fixture("sim:scratched", cfg);
    ctrl.load_drive(&mut sim).unwrap();

    // Edit album & track titles -> undo -> edit again -> preview another release preserves locked edits!
    ctrl.edit_album_title("Collector Vault Vol. 1");
    ctrl.edit_track_title(TrackNumber::new(1).unwrap(), "Custom Track One");
    assert!(!ctrl.request_discard_edits(false));
    assert!(ctrl.pending_discard_confirmation);

    let t1 = TrackNumber::new(1).unwrap();
    let t2 = TrackNumber::new(2).unwrap();
    let mut cand_meta = AlbumMetadata::fallback("d", &[t1, t2]);
    cand_meta.album = EditableField::from_provider("Provider Album Name");
    cand_meta.tracks[0].title = EditableField::from_provider("Provider Title 1");
    cand_meta.tracks[1].title = EditableField::from_provider("Provider Title 2");
    let candidate = ReleaseCandidate {
        release_mbid: "mbid-1".into(),
        title: "Provider Album Name".into(),
        artist: "Artist".into(),
        country: Some("US".into()),
        date: Some("2001".into()),
        catalog_number: None,
        barcode: None,
        label: None,
        medium_position: 1,
        medium_count: 1,
        track_count: 2,
        exact_disc_id_match: true,
        max_duration_diff_ms: Some(0),
        missing_tracks: Vec::new(),
        metadata: cand_meta,
    };

    ctrl.preview_release_candidate(&candidate);
    // Locked manual edit survived candidate preview; unlocked Track 2 updated!
    assert_eq!(
        ctrl.metadata.as_ref().unwrap().album.value,
        "Collector Vault Vol. 1"
    );
    assert_eq!(ctrl.track_rows[0].title, "Custom Track One");
    assert_eq!(ctrl.track_rows[1].title, "Provider Title 2");

    // Theme toggle works (accessibility light & dark)
    assert_eq!(ctrl.theme, ThemeMode::Dark);
    ctrl.toggle_theme();
    assert_eq!(ctrl.theme, ThemeMode::Light);

    // Output preview reflects editable naming & metadata
    let preview = ctrl.output_preview_paths();
    assert_eq!(preview.len(), 2);
    assert!(preview[0].contains("Custom Track One.flac"));

    // Run extraction: Track 1 recovers locally, Track 2 is unresolved & NOT published!
    let outcome = ctrl.run_extraction(&mut sim, false).unwrap();
    let manifest: RipManifestV1 = outcome.manifest.clone();
    assert!(!manifest.complete_lossless_archive);
    assert_eq!(ctrl.track_rows[0].extraction_badge, "Recovered locally");
    assert_eq!(ctrl.track_rows[0].file_check_badge, "File checked");
    assert_eq!(ctrl.track_rows[1].extraction_badge, "Unresolved");
    assert_eq!(ctrl.track_rows[1].file_check_badge, "Not published");

    // Problem timeline text lists both recovered and unresolved regions with track time & LBA
    assert!(ctrl.track_rows[0].compact_timeline_symbols().contains('R'));
    assert!(ctrl.track_rows[1].compact_timeline_symbols().contains('!'));
    let counts = ctrl.review_result_counts().unwrap();
    assert_eq!(counts.recovered_local, 1);
    assert_eq!(counts.unresolved_or_interrupted, 1);
    let explanations = ctrl.review_actionable_explanations();
    assert!(
        explanations
            .iter()
            .any(|l| l.contains("Track 2 has inconsistent reads")
                && l.contains("No archive file was published"))
    );
    assert!(
        explanations
            .iter()
            .any(|l| l.contains("Track 1 recovered locally"))
    );
    let t1_details = ctrl.track_rows[0].problem_details_text();
    assert!(
        t1_details
            .iter()
            .any(|l| l.contains("[RECOVERED]") && l.contains("LBA 20..21"))
    );
    let t2_details = ctrl.track_rows[1].problem_details_text();
    assert!(
        t2_details
            .iter()
            .any(|l| l.contains("[UNRESOLVED]") && l.contains("LBA 460..461"))
    );

    // Save sanitized diagnostic report to archive folder
    let diag_path = ctrl.save_sanitized_diagnostics().unwrap();
    assert!(diag_path.exists());

    // Affected tracks for retry lists ONLY Track 2!
    assert_eq!(
        ctrl.affected_tracks_for_retry(),
        vec![TrackNumber::new(2).unwrap()]
    );

    // Undo restores previous metadata cleanly
    assert!(ctrl.undo_metadata_edit());
}

#[gpui::test]
fn gpui_headless_window_renders_all_four_screens_and_keyboard_controls(
    cx: &mut gpui::TestAppContext,
) {
    // M0/A07 exit condition: GPUI headless window instantiates and renders FirstRun, Workspace, Review, and History
    let dir = tempdir().unwrap();
    let mut ctrl =
        DesktopController::new(Journal::open_in_memory().unwrap(), dir.path().to_path_buf());
    ctrl.load_default_simulator();
    assert_eq!(ctrl.track_rows.len(), 2);

    let (view, cx) = cx.add_window_view(|_, cx| rcr_desktop::RustyCdRipperView::new(ctrl, cx));
    cx.run_until_parked();

    for screen in [
        rcr_desktop::AppScreen::FirstRun,
        rcr_desktop::AppScreen::Workspace,
        rcr_desktop::AppScreen::Review,
        rcr_desktop::AppScreen::History,
    ] {
        view.update(cx, |v, cx| {
            v.controller.screen = screen;
            cx.notify();
        });
        cx.run_until_parked();
    }

    // Exercise keyboard focus/selection/mode/format cycling without panics
    view.update(cx, |v, cx| {
        v.controller.screen = rcr_desktop::AppScreen::Workspace;
        v.controller.move_focus_down();
        assert_eq!(v.controller.focused_row, 1);
        v.controller.toggle_focused_selection();
        assert!(!v.controller.track_rows[1].selected);
        v.controller.toggle_focused_expanded();
        assert!(v.controller.track_rows[1].expanded);
        v.controller.cycle_mode();
        v.controller.cycle_lossless_format();
        assert!(v.controller.can_eject());

        // Exercise inline metadata edit + commit + undo + live JobEvent progress updates
        v.controller
            .begin_inline_edit(rcr_desktop::InlineEditTarget::AlbumTitle);
        v.controller.push_edit_text(" Deluxe");
        assert!(v.controller.commit_inline_edit());
        assert!(
            v.controller
                .metadata
                .as_ref()
                .unwrap()
                .album
                .value
                .ends_with(" Deluxe")
        );
        v.controller.apply_live_event(&rcr_core::JobEvent {
            job_id: "j1".into(),
            media_generation: 1,
            seq: 1,
            timestamp_utc: chrono::Utc::now(),
            track: Some(TrackNumber::new(1).unwrap()),
            kind: rcr_core::EventKind::Progress {
                phase: rcr_core::JobPhase::Reading,
                track_sectors_done: 225,
                track_sectors_total: 450,
                album_sectors_done: 225,
                album_sectors_total: 900,
                attempts: 1,
                speed_x: Some(8.0),
                elapsed_ms: 1000,
                eta_ms: Some(3000),
            },
        });
        assert_eq!(v.controller.album_progress_pct, 25);
        assert_eq!(v.controller.track_rows[0].progress_pct, 50);
        cx.notify();
    });
    cx.run_until_parked();
}

#[test]
fn desktop_cover_art_validates_png_and_rejects_corrupt_file_without_affecting_metadata() {
    let dir = tempdir().unwrap();
    let mut ctrl =
        DesktopController::new(Journal::open_in_memory().unwrap(), dir.path().to_path_buf());
    ctrl.load_default_simulator();

    // Corrupt cover file rejected without mutating metadata
    let bad_path = dir.path().join("bad.jpg");
    std::fs::write(&bad_path, b"not-an-image").unwrap();
    assert!(ctrl.load_local_cover_art(&bad_path).is_err());
    assert!(ctrl.metadata.as_ref().unwrap().cover_art.is_none());

    // Valid PNG cover accepted, then removable
    let good_path = dir.path().join("cover.png");
    let img = image::RgbImage::from_pixel(4, 4, image::Rgb([12, 34, 56]));
    img.save(&good_path).unwrap();
    ctrl.load_local_cover_art(&good_path).unwrap();
    let cover = ctrl.metadata.as_ref().unwrap().cover_art.as_ref().unwrap();
    assert_eq!(cover.mime_type, "image/png");
    assert_eq!((cover.width, cover.height), (4, 4));

    ctrl.remove_cover_art();
    assert!(ctrl.metadata.as_ref().unwrap().cover_art.is_none());
}

#[test]
fn desktop_first_run_roots_scale_screen_cycle_and_cache_clear_keep_audio_and_history() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("rcr.sqlite");
    let cache_path = dir.path().join("cache.sqlite");
    let archive_path = dir.path().join("Archive");

    // Seed metadata cache & run one rip into persistent journal
    let cache = rcr_providers::ProviderCache::open(&cache_path).unwrap();
    cache
        .put_hit(
            "musicbrainz",
            "discid:test",
            r#"{"releases":[]}"#,
            chrono::Utc::now(),
        )
        .unwrap();
    drop(cache);

    let mut ctrl = DesktopController::new(Journal::open(&db_path).unwrap(), archive_path.clone())
        .with_journal_path(Some(db_path.clone()))
        .with_cache_path(Some(cache_path.clone()));
    let mut sim = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
    ctrl.load_drive(&mut sim).unwrap();
    let out = ctrl.run_extraction(&mut sim, false).unwrap();
    let manifest_file = out.manifest_path.clone().unwrap();
    assert!(manifest_file.exists());
    assert_eq!(ctrl.history.len(), 1);

    // Clear metadata cache: cache empties, audio & history stay intact (PRD §7 Privacy)
    ctrl.clear_metadata_cache_keep_audio().unwrap();
    assert!(manifest_file.exists());
    assert_eq!(ctrl.history.len(), 1);
    let cache2 = rcr_providers::ProviderCache::open(&cache_path).unwrap();
    assert_eq!(
        cache2
            .get("musicbrainz", "discid:test", chrono::Utc::now(), false)
            .unwrap(),
        rcr_providers::CacheLookup::Miss
    );

    // Edit ArchiveRoot & PortableRoot inline (PRD §3 First Run)
    let custom_portable = dir.path().join("MyPortable");
    ctrl.begin_inline_edit(rcr_desktop::InlineEditTarget::PortableRoot);
    ctrl.push_edit_text(&custom_portable.display().to_string());
    assert!(ctrl.commit_inline_edit());
    assert_eq!(
        ctrl.portable_root.as_deref(),
        Some(custom_portable.as_path())
    );

    // Scale UI & keyboard-only screen cycling (PRD §7 Accessibility)
    assert_eq!(ctrl.ui_scale_pct, 100);
    ctrl.cycle_ui_scale();
    assert_eq!(ctrl.ui_scale_pct, 125);
    ctrl.cycle_ui_scale();
    assert_eq!(ctrl.ui_scale_pct, 150);
    ctrl.cycle_ui_scale();
    assert_eq!(ctrl.ui_scale_pct, 100);

    let s0 = ctrl.screen;
    ctrl.cycle_screen();
    assert_ne!(ctrl.screen, s0);

    // Review counts-by-result reflect 2 secure_local + 2 file_checked tracks (PRD §3)
    let counts = ctrl.review_result_counts().unwrap();
    assert_eq!(counts.secure_local, 2);
    assert_eq!(counts.file_checked, 2);
    assert_eq!(counts.unresolved_or_interrupted, 0);

    // Listening advice analyzes both archived tracks without touching the drive (PRD §8 #2)
    let advice = ctrl.analyze_last_archive_listening_advice().unwrap();
    assert_eq!(advice.len(), 2);
    assert!(advice[0].1.peak_sample > 0);

    // ReplayGain 2.0 & Single-Image FLAC+CUE run from saved archive with zero optical reads (PRD §8 #1 & #4)
    let rg = ctrl.compute_last_archive_replaygain().unwrap();
    assert!(rg.contains("ReplayGain 2.0"));
    let img_flac = ctrl.build_last_archive_single_image().unwrap();
    assert!(img_flac.exists());

    // CD-Text applies unlocked fields while preserving manually locked edits (FR-11, PRD §8 #4)
    ctrl.edit_album_title("Locked Album Title");
    let mut cdtext = rcr_core::CdTextData {
        album_title: Some("CD-Text Album".into()),
        album_performer: Some("CD-Text Artist".into()),
        valid_packs: 2,
        ..Default::default()
    };
    cdtext.track_titles.insert(1, "CD-Text Track One".into());
    ctrl.apply_cdtext_preserving_locks(&cdtext);
    assert_eq!(
        ctrl.metadata.as_ref().unwrap().album.value,
        "Locked Album Title"
    );
    assert_eq!(
        ctrl.metadata.as_ref().unwrap().album_artist.value,
        "CD-Text Artist"
    );
    assert_eq!(ctrl.track_rows[0].title, "CD-Text Track One");

    // Persistent settings.json reloads theme, scale, mode, and roots across restarts!
    let settings_path = dir.path().join("settings.json");
    ctrl.settings_path = Some(settings_path.clone());
    ctrl.toggle_theme();
    ctrl.cycle_ui_scale();
    ctrl.save_settings();
    let reloaded =
        DesktopController::new(Journal::open(&db_path).unwrap(), dir.path().join("Default"))
            .with_settings_path(Some(settings_path));
    assert_eq!(reloaded.theme, ThemeMode::Light);
    assert_eq!(reloaded.ui_scale_pct, 125);
    assert_eq!(reloaded.archive_root, archive_path);

    // Manual offset persists in SQLite and NEVER qualifies an unqualified drive (FR-03, ADR-03)
    ctrl.active_profile.as_mut().unwrap().caps.cache_policy = rcr_core::CachePolicy::Unknown;
    ctrl.set_manual_offset(6).unwrap();
    assert!(!ctrl.active_profile.as_ref().unwrap().qualified_for_secure());
    assert_eq!(
        ctrl.active_profile.as_ref().unwrap().offset.source(),
        rcr_core::OffsetSource::ManualDeclaration
    );
    let persisted = Journal::open(&db_path)
        .unwrap()
        .get_drive_profile(&ctrl.active_profile.as_ref().unwrap().key.canonical_id())
        .unwrap()
        .unwrap();
    assert_eq!(persisted.offset.effective_frames(), 6);
    assert_eq!(
        persisted.offset.source(),
        rcr_core::OffsetSource::ManualDeclaration
    );

    // open_active_drive() applies the persisted drive profile for GUI rips (FR-03)!
    ctrl.active_drive_id = "sim:golden".into();
    let opened = ctrl.open_active_drive().unwrap();
    assert_eq!(opened.profile().offset.effective_frames(), 6);
    assert_eq!(
        opened.profile().offset.source(),
        rcr_core::OffsetSource::ManualDeclaration
    );

    // Inline NamingTemplate updates live output preview (FR-13)
    ctrl.begin_inline_edit(rcr_desktop::InlineEditTarget::NamingTemplate);
    ctrl.active_edit = Some((
        rcr_desktop::InlineEditTarget::NamingTemplate,
        "Track_{track:02}_{title}".into(),
    ));
    assert!(ctrl.commit_inline_edit());
    assert!(
        ctrl.output_preview_paths()[0].contains("Track_01_"),
        "preview was: {:?}",
        ctrl.output_preview_paths()
    );

    // Inline LocalCoverPath loads valid PNG cleanly (FR-12)
    let cover_png = dir.path().join("local_cover.png");
    image::RgbImage::from_pixel(4, 4, image::Rgb([1, 2, 3]))
        .save(&cover_png)
        .unwrap();
    ctrl.begin_inline_edit(rcr_desktop::InlineEditTarget::LocalCoverPath);
    ctrl.push_edit_text(&cover_png.display().to_string());
    assert!(ctrl.commit_inline_edit());
    assert!(ctrl.metadata.as_ref().unwrap().cover_art.is_some());
}

#[test]
fn desktop_ui_interaction_p95_under_100ms_under_live_event_load() {
    let dir = tempdir().unwrap();
    let mut ctrl =
        DesktopController::new(Journal::open_in_memory().unwrap(), dir.path().to_path_buf());
    ctrl.load_default_simulator();

    let mut samples_us: Vec<u128> = Vec::with_capacity(500);
    for i in 0..500u64 {
        let start = std::time::Instant::now();
        ctrl.apply_live_event(&rcr_core::JobEvent {
            job_id: "perf-1".into(),
            media_generation: 1,
            seq: i + 1,
            timestamp_utc: chrono::Utc::now(),
            track: Some(TrackNumber::new(1).unwrap()),
            kind: rcr_core::EventKind::Progress {
                phase: rcr_core::JobPhase::Reading,
                track_sectors_done: (i % 450) as u32,
                track_sectors_total: 450,
                album_sectors_done: (i % 900) as u32,
                album_sectors_total: 900,
                attempts: 1,
                speed_x: Some(12.0),
                elapsed_ms: (i + 1) * 100,
                eta_ms: Some(4_000),
            },
        });
        ctrl.move_focus_down();
        ctrl.toggle_focused_selection();
        ctrl.toggle_focused_expanded();
        ctrl.move_focus_up();
        samples_us.push(start.elapsed().as_micros());
    }
    samples_us.sort_unstable();
    let p95_us = samples_us[(samples_us.len() * 95) / 100];
    // PRD §7 Responsiveness: p95 UI interaction under load < 100 ms (100_000 us)
    assert!(
        p95_us < 100_000,
        "UI interaction p95 was {} us (>= 100_000 us PRD §7 budget)",
        p95_us
    );
}

#[test]
fn desktop_discard_restores_baseline_first_run_persists_mp3_presets_and_fr11_edits() {
    let dir = tempdir().unwrap();
    let settings = dir.path().join("settings.json");

    // 1. Fresh launch with settings_path starts on FirstRun until acknowledged!
    let mut ctrl = DesktopController::new(
        Journal::open_in_memory().unwrap(),
        dir.path().join("Archive"),
    )
    .with_settings_path(Some(settings.clone()));
    assert_eq!(ctrl.screen, rcr_desktop::AppScreen::FirstRun);
    ctrl.acknowledge_first_run(false);
    assert_eq!(ctrl.screen, rcr_desktop::AppScreen::Workspace);
    assert!(ctrl.network_disclosure_acknowledged);

    // Second launch with persisted settings.json skips FirstRun directly to Workspace!
    let mut ctrl2 = DesktopController::new(
        Journal::open_in_memory().unwrap(),
        dir.path().join("Archive"),
    )
    .with_settings_path(Some(settings));
    assert_eq!(ctrl2.screen, rcr_desktop::AppScreen::Workspace);
    assert!(ctrl2.network_disclosure_acknowledged);

    // 2. Discard Edits ACTUALLY restores baseline metadata & track rows!
    ctrl2.load_default_simulator();
    let orig_album = ctrl2.metadata.as_ref().unwrap().album.value.clone();
    let orig_t1 = ctrl2.track_rows[0].title.clone();
    ctrl2.edit_album_title("Temporary Edited Title");
    ctrl2.edit_track_title(TrackNumber::new(1).unwrap(), "Edited Track 1");
    assert!(ctrl2.metadata.as_ref().unwrap().has_manual_edits());
    assert!(!ctrl2.request_discard_edits(false)); // requires confirmation first!
    assert!(ctrl2.pending_discard_confirmation);
    assert!(ctrl2.request_discard_edits(true));
    assert_eq!(ctrl2.metadata.as_ref().unwrap().album.value, orig_album);
    assert_eq!(ctrl2.track_rows[0].title, orig_t1);
    assert!(!ctrl2.metadata.as_ref().unwrap().has_manual_edits());

    // 3. Portable MP3 target cycles Off -> V0 -> V2 -> 320 -> Off
    assert_eq!(ctrl2.portable_mp3_target_label(), "Off");
    ctrl2.cycle_portable_mp3_target();
    assert_eq!(ctrl2.portable_mp3_target_label(), "MP3 v0");
    ctrl2.cycle_portable_mp3_target();
    assert_eq!(ctrl2.portable_mp3_target_label(), "MP3 v2");
    ctrl2.cycle_portable_mp3_target();
    assert_eq!(ctrl2.portable_mp3_target_label(), "MP3 320");
    ctrl2.cycle_portable_mp3_target();
    assert_eq!(ctrl2.portable_mp3_target_label(), "Off");

    // 4. FR-11 inline edits (TrackArtist, OriginalDate, DiscNumber/Total, EditionSuffix, TrackComposer, TrackIsrc, AlbumDirTemplate)
    for (target, val) in [
        (
            rcr_desktop::InlineEditTarget::TrackArtist(0),
            "Guest Artist",
        ),
        (rcr_desktop::InlineEditTarget::OriginalDate, "1989"),
        (rcr_desktop::InlineEditTarget::DiscNumber, "2"),
        (rcr_desktop::InlineEditTarget::DiscTotal, "3"),
        (rcr_desktop::InlineEditTarget::EditionSuffix, "Deluxe"),
        (
            rcr_desktop::InlineEditTarget::TrackComposer(0),
            "Composer X",
        ),
        (rcr_desktop::InlineEditTarget::TrackIsrc(0), "USRC17607839"),
        (
            rcr_desktop::InlineEditTarget::AlbumDirTemplate,
            "{genre}/{album_artist}/{album}",
        ),
    ] {
        ctrl2.begin_inline_edit(target);
        if let Some((_, ref mut buf)) = ctrl2.active_edit {
            buf.clear();
            buf.push_str(val);
        }
        ctrl2.commit_inline_edit();
    }
    let m = ctrl2.metadata.as_ref().unwrap();
    assert_eq!(m.tracks[0].artist.value, "Guest Artist");
    assert_eq!(ctrl2.track_rows[0].artist, "Guest Artist");
    assert_eq!(m.original_date.value, "1989");
    assert_eq!((m.disc_number, m.disc_total), (2, 3));
    assert_eq!(m.edition_suffix.as_deref(), Some("Deluxe"));
    assert_eq!(m.tracks[0].composer.value, "Composer X");
    assert_eq!(m.tracks[0].isrc.value, "USRC17607839");
    assert_eq!(
        ctrl2.naming.album_dir_template,
        "{genre}/{album_artist}/{album}"
    );
}

#[test]
fn gpui_platform_enables_native_font_and_windowing_features() {
    // Regression guard: gpui_platform 0.3.0 omits `font-kit` (macOS CoreText) and `wayland`/`x11`
    // (Linux windowing) from default features, silently falling back to NoopTextSystem (blank text).
    let manifest = std::fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    let gpui_platform_line = manifest
        .lines()
        .find(|line| line.trim_start().starts_with("gpui_platform"))
        .expect("workspace Cargo.toml must declare gpui_platform");
    assert!(
        gpui_platform_line.contains("\"font-kit\""),
        "gpui_platform must enable \"font-kit\" so macOS renders text via AppleTextSystem: {gpui_platform_line}"
    );
    assert!(
        gpui_platform_line.contains("\"wayland\"") && gpui_platform_line.contains("\"x11\""),
        "gpui_platform must enable Linux windowing backends: {gpui_platform_line}"
    );
}

#[test]
fn metadata_survives_refresh_restart_and_discard_without_enabling_empty_rips() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("journal.sqlite");
    let mut ctrl = DesktopController::new(Journal::open(&db).unwrap(), dir.path().join("archive"));
    let mut drive = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
    ctrl.load_drive(&mut drive).unwrap();
    let baseline = ctrl.metadata.clone().unwrap();
    ctrl.edit_album_title("Edited compilation");
    ctrl.begin_inline_edit(rcr_desktop::InlineEditTarget::TrackArtist(0));
    ctrl.active_edit.as_mut().unwrap().1 = "Track Artist".into();
    ctrl.commit_inline_edit();
    ctrl.begin_inline_edit(rcr_desktop::InlineEditTarget::DiscNumber);
    ctrl.active_edit.as_mut().unwrap().1 = "2".into();
    ctrl.commit_inline_edit();
    let expected = ctrl.metadata.clone().unwrap();
    let undo_len = ctrl.undo_stack.len();
    ctrl.load_drive(&mut drive).unwrap();
    assert_eq!(ctrl.metadata.as_ref(), Some(&expected));
    assert_eq!(ctrl.undo_stack.len(), undo_len);
    assert_eq!(ctrl.track_rows[0].artist, "Track Artist");
    drop(ctrl);
    let mut restarted =
        DesktopController::new(Journal::open(&db).unwrap(), dir.path().join("archive"));
    restarted.load_drive(&mut drive).unwrap();
    assert_eq!(restarted.metadata.as_ref(), Some(&expected));
    assert_eq!(restarted.metadata.as_ref().unwrap().disc_number, 2);
    assert!(restarted.request_discard_edits(true));
    drop(restarted);
    let mut restarted =
        DesktopController::new(Journal::open(&db).unwrap(), dir.path().join("archive"));
    restarted.load_drive(&mut drive).unwrap();
    assert_eq!(restarted.metadata.as_ref(), Some(&baseline));
    for row in &mut restarted.track_rows {
        row.selected = false;
    }
    assert!(!restarted.can_rip());
    assert_eq!(
        restarted.build_rip_request(false).selected_tracks,
        Some(vec![])
    );
}

#[test]
fn history_resume_restores_partial_job_settings_and_rejects_new_edits() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("journal.sqlite");
    let service = rcr_app::RipService::new(Journal::open(&db).unwrap());
    let mut drive = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
    let mut req = rcr_app::RipRequest::default_secure_flac(dir.path().join("Original"));
    req.selected_tracks = Some(vec![TrackNumber::new(2).unwrap()]);
    let original = service
        .run_rip(
            &mut drive,
            &req,
            &rcr_drive::ExtractionControl::default(),
            None,
        )
        .unwrap();
    drop(service);
    let mut ctrl = DesktopController::new(Journal::open(&db).unwrap(), dir.path().join("Changed"));
    ctrl.load_drive(&mut drive).unwrap();
    ctrl.prepare_resume_history_job(&original.job_id);
    assert_eq!(ctrl.archive_root, req.archive_root);
    assert!(!ctrl.track_rows[0].selected);
    assert!(ctrl.track_rows[1].selected);
    assert_eq!(
        ctrl.build_rip_request(false).selected_tracks,
        req.selected_tracks
    );
    let resumed = ctrl.run_extraction(&mut drive, false).unwrap();
    assert_eq!(resumed.manifest.tracks.len(), 1);
    assert_eq!(
        resumed.manifest.tracks[0].number,
        TrackNumber::new(2).unwrap()
    );
    ctrl.edit_album_title("Changed after arming resume");
    assert!(matches!(
        ctrl.run_extraction(&mut drive, false),
        Err(rcr_app::AppError::SessionIdentityMismatch(_))
    ));
}
