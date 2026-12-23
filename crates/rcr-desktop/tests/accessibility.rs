//! Names and states exposed to assistive technology (PRD §7 Accessibility).
use rcr_app::Journal;
use rcr_desktop::{AppScreen, DesktopController, RustyCdRipperView};
use rcr_drive::{FixtureConfig, SimulatedDrive};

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
