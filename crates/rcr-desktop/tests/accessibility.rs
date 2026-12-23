//! Names and states exposed to assistive technology (PRD §7 Accessibility).
use rcr_app::Journal;
use rcr_core::{Lba, ReleaseCandidate};
use rcr_desktop::{
    AppScreen, ArchiveExportState, DesktopController, InlineEditTarget, RustyCdRipperView,
};
use rcr_drive::{FaultKind, FixtureConfig, ScriptedFault, SimulatedDrive};

#[gpui::test]
fn every_screen_exposes_named_controls_track_results_and_status(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut ctrl = DesktopController::new(
        Journal::open_in_memory().unwrap(),
        dir.path().join("archive"),
    );
    ctrl.load_default_simulator();
    let mut drive = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
    ctrl.run_extraction(&mut drive, false).unwrap();
    let (view, cx) = cx.add_window_view(|_, cx| RustyCdRipperView::new(ctrl, cx));
    cx.simulate_accessibility_activation();

    for (screen, expected) in [
        (
            AppScreen::FirstRun,
            vec!["Run Guided Read-Only Check", "Proceed to Disc Workspace"],
        ),
        (
            AppScreen::Workspace,
            vec![
                "Rip (Secure)",
                "Deselect track 1",
                "Edit composer of track 2",
                "Choose local cover art",
                "Switch to light theme",
            ],
        ),
        (
            AppScreen::Review,
            vec![
                "Verify Saved Files Offline",
                "MP3 Preset: ",
                "Secure locally: 2",
            ],
        ),
        (
            AppScreen::History,
            vec!["Clear History (Keep Archived Files)", "Resume session"],
        ),
    ] {
        view.update(cx, |v, cx| {
            v.controller.screen = screen;
            v.controller.status_banner = "Status for assistive technology".into();
            cx.notify();
        });
        cx.run_until_parked();
        let tree = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("accessibility tree");
        for name in
            expected
                .into_iter()
                .chain(["Eject", "History (1)", "Status for assistive technology"])
        {
            assert!(tree.contains(name), "{screen:?} does not expose {name:?}");
        }
    }

    view.update(cx, |v, cx| {
        v.controller.screen = AppScreen::Workspace;
        v.controller.track_rows[0].expanded = true;
        cx.notify();
    });
    cx.run_until_parked();
    let tree = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap();
    // The row carries the result text, never colour alone.
    assert!(tree.contains("Track 1: "), "{tree}");
    assert!(tree.contains("Secure locally"), "{tree}");
}

/// Text that explains a screen or reports a result, not just the buttons (PRD §7).
#[gpui::test]
fn visible_text_is_exposed_on_every_screen(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut ctrl = DesktopController::new(
        Journal::open_in_memory().unwrap(),
        dir.path().join("archive"),
    );
    ctrl.load_default_simulator();
    // One sector of each track reads differently at first and is then recovered.
    let fixture = FixtureConfig {
        faults: [100, 500]
            .map(|lba| ScriptedFault {
                lba: Lba(lba),
                fault: FaultKind::CorruptByte {
                    attempt: Some(1),
                    byte_offset: 100,
                    xor_mask: 0x01,
                },
            })
            .into(),
        ..Default::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim:golden", fixture);
    ctrl.run_extraction(&mut drive, false).unwrap();
    ctrl.reverify_last_archive().unwrap();
    ctrl.analyze_last_archive_listening_advice().unwrap();
    ctrl.last_probe_notes = vec!["First probe note".into(), "Second probe note".into()];
    ctrl.last_replaygain_summary = Some("ReplayGain summary".into());
    ctrl.last_diagnostics_preview = Some("Diagnostics preview".into());
    ctrl.archive_export = Some(ArchiveExportState::Cancelled);
    let export_state = ctrl.archive_export.as_ref().unwrap().description();
    let metadata = ctrl.metadata.clone().unwrap();
    ctrl.release_candidates = vec![ReleaseCandidate {
        release_mbid: "release".into(),
        title: "A pressing".into(),
        artist: "Artist".into(),
        country: None,
        date: None,
        catalog_number: None,
        barcode: None,
        label: None,
        medium_position: 1,
        medium_count: 1,
        track_count: 2,
        exact_disc_id_match: true,
        max_duration_diff_ms: None,
        missing_tracks: Vec::new(),
        metadata,
    }];
    let explanations = ctrl.review_actionable_explanations();
    assert_eq!(explanations.len(), 2);
    ctrl.track_rows[0].recovered_ranges.clear();
    for row in &mut ctrl.track_rows {
        row.expanded = true;
        row.attempts = 7;
    }
    ctrl.begin_inline_edit(InlineEditTarget::ArchiveRoot);
    let (view, cx) = cx.add_window_view(|_, cx| RustyCdRipperView::new(ctrl, cx));
    cx.simulate_accessibility_activation();

    let mut missing = Vec::new();
    for (screen, expected) in [
        (
            AppScreen::FirstRun,
            vec![
                "First-Run Setup & Drive Qualification",
                "Network Mode: ",
                "Privacy: No telemetry",
                "Detected Drive: ",
                "Editing ArchiveRoot",
                "First probe note",
                "Second probe note",
            ],
        ),
        (
            AppScreen::Workspace,
            vec![
                "Album & Extraction Settings",
                "Disc ID: ",
                "Cover: ",
                "Archive: ",
                "Preview: ",
                "Phase: ",
                "Speed: ",
                "Keys: Tab buttons",
                "Editing ArchiveRoot",
                "Matching Releases (1)",
                "7 attempts",
                "[====================] clean",
                "1 recovered, 0 unresolved",
                "No problem ranges recorded.",
            ],
        ),
        (
            AppScreen::Review,
            vec![
                "Extraction Review & Verification",
                "Result Counts",
                "Recovered locally: 2",
                "Reference — Match: ",
                "CTDB — TOC ID: ",
                "Listening Advice (advisory only",
                "Track 01 — Peak: ",
                "Track 02 — Peak: ",
                "ReplayGain summary",
                "Latest Reverification (",
                "Track 01 01 - ",
                "Track 02 02 - ",
                "Diagnostics preview",
            ]
            .into_iter()
            .chain(explanations.iter().map(String::as_str))
            .collect(),
        ),
        (
            AppScreen::History,
            vec![
                "Session History",
                export_state.as_str(),
                "The copy is checked offline.",
                "complete=true",
            ],
        ),
    ] {
        let tree = screen_tree(&view, cx, screen);
        missing.extend(
            expected
                .into_iter()
                .chain(["Qualified (Secure)"])
                .filter(|text| !tree.contains(text))
                .map(|text| format!("{screen:?}: {text}")),
        );
    }
    view.update(cx, |v, _| {
        v.controller.clear_history_keep_audio().unwrap();
    });
    if !screen_tree(&view, cx, AppScreen::History).contains("No rip sessions recorded yet.") {
        missing.push("History: No rip sessions recorded yet.".into());
    }
    assert!(missing.is_empty(), "not exposed: {missing:#?}");
}

fn screen_tree(
    view: &gpui::Entity<RustyCdRipperView>,
    cx: &mut gpui::VisualTestContext,
    screen: AppScreen,
) -> String {
    view.update(cx, |v, cx| {
        v.controller.screen = screen;
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|window, _| window.debug_a11y_tree_json())
        .expect("accessibility tree")
}
