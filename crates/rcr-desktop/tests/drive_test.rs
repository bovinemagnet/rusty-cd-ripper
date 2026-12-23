//! The desktop's drive test for Secure mode (FR-03, ADR-03).

use rcr_app::Journal;
use rcr_core::{CapabilityState, DriveProfile, Lba, OffsetSource, golden_two_track_toc};
use rcr_desktop::DesktopController;
use rcr_drive::{
    DriveQualificationReport, ExtractionControl, FixtureConfig, GeneratorKind, QualifyError,
    SimulatedDrive, qualify_drive_behaviour,
};
use std::path::Path;

fn controller(dir: &Path) -> DesktopController {
    let journal = Journal::open(dir.join("rcr.sqlite")).unwrap();
    let mut controller = DesktopController::new(journal, dir.join("archive"));
    controller.load_default_simulator();
    controller
}

/// The result of testing the default simulator's drive with a long enough disc.
fn passing_report() -> DriveQualificationReport {
    let mut toc = golden_two_track_toc();
    toc.tracks[1].start_lba = Lba(20_000);
    toc.lead_out_lba = Lba(45_000);
    let mut drive = SimulatedDrive::from_fixture(
        "sim:golden",
        FixtureConfig {
            generator: GeneratorKind::NonPeriodic,
            custom_toc: Some(toc),
            cache_sectors: 50,
            accurate_stream: false,
            offset_unknown: true,
            disc_read_ms: 20,
            ..FixtureConfig::default()
        },
    );
    let report = qualify_drive_behaviour(&mut drive, &ExtractionControl::default()).unwrap();
    assert!(report.cache_eviction_proven && report.accurate_stream_proven);
    report
}

fn saved(controller: &DesktopController) -> DriveProfile {
    controller.open_active_drive().unwrap().profile()
}

#[test]
fn a_drive_test_is_saved_and_blocks_other_uses_of_the_drive() {
    let dir = tempfile::tempdir().unwrap();
    let mut controller = controller(dir.path());
    let (_, control) = controller.begin_drive_test().unwrap();
    assert!(controller.is_testing_drive());
    assert!(!controller.can_rip() && !controller.can_eject());
    assert!(controller.begin_drive_test().is_none());
    let drive_id = controller.active_drive_id.clone();
    controller.available_drives = vec![drive_id.clone(), "sim:other".into()];
    controller.cycle_drive();
    assert_eq!(controller.active_drive_id, drive_id);

    // An offset declared during the test is newer than the one the test started with.
    controller.set_manual_offset(6).unwrap();
    controller.finish_drive_test(Ok(passing_report()));
    assert!(!control.is_cancelled() && !controller.is_testing_drive());
    assert!(controller.can_rip() && controller.can_eject());
    let profile = saved(&controller);
    assert_eq!(profile.caps.accurate_stream, CapabilityState::Tested);
    assert!(profile.caps.cache_policy.supports_independent_reread());
    assert_eq!(profile.offset.effective_frames(), 6);
    assert_eq!(profile.offset.source(), OffsetSource::ManualDeclaration);
    assert_eq!(controller.active_profile, Some(profile));
    assert!(!controller.last_probe_notes.is_empty());
}

#[test]
fn a_test_that_measured_nothing_keeps_the_saved_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut controller = controller(dir.path());
    controller.begin_drive_test().unwrap();
    controller.finish_drive_test(Ok(passing_report()));
    let before = saved(&controller);
    for error in [
        QualifyError::Cancelled,
        QualifyError::NotMeasured("the disc is too short".into()),
    ] {
        controller.begin_drive_test().unwrap();
        controller.finish_drive_test(Err(error.clone()));
        assert!(!controller.is_testing_drive());
        assert!(controller.status_banner.contains(&error.to_string()));
        assert_eq!(saved(&controller), before);
    }
}

#[test]
fn closing_the_window_stops_the_drive_test() {
    let dir = tempfile::tempdir().unwrap();
    let mut controller = controller(dir.path());
    let (_, control) = controller.begin_drive_test().unwrap();
    drop(controller);
    assert!(control.is_cancelled());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn the_drive_test_can_be_cancelled_by_button_or_escape(cx: &mut gpui::TestAppContext) {
    use gpui::Focusable;
    let dir = tempfile::tempdir().unwrap();
    let controller = controller(dir.path());
    let (view, cx) =
        cx.add_window_view(|_, cx| rcr_desktop::RustyCdRipperView::new(controller, cx));
    for keyboard in [false, true] {
        let control = view.update(cx, |v, cx| {
            v.controller.screen = rcr_desktop::AppScreen::History;
            cx.notify();
            v.controller.begin_drive_test().unwrap().1
        });
        cx.run_until_parked();
        if keyboard {
            cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
            cx.simulate_keystrokes("escape");
        } else {
            let bounds = cx.debug_bounds("cancel-drive-test").unwrap();
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        }
        cx.run_until_parked();
        assert!(control.is_cancelled());
        view.update(cx, |v, _| {
            v.controller.finish_drive_test(Err(QualifyError::Cancelled));
        });
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn the_setup_button_runs_the_drive_test(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut controller = controller(dir.path());
    controller.screen = rcr_desktop::AppScreen::FirstRun;
    let (view, cx) =
        cx.add_window_view(|_, cx| rcr_desktop::RustyCdRipperView::new(controller, cx));
    cx.run_until_parked();
    let bounds = cx.debug_bounds("drive-test").unwrap();
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    // The simulator's disc is too short to test a drive with.
    view.update(cx, |v, _| {
        assert!(!v.controller.is_testing_drive());
        let banner = &v.controller.status_banner;
        assert!(banner.contains("too short"), "{banner}");
    });
}
