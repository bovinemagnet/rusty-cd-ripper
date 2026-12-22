use rcr_app::{ExportError, ExportPhase, Journal, RipService};
#[cfg(debug_assertions)]
use rcr_desktop::RustyCdRipperView;
use rcr_desktop::{AppScreen, ArchiveExportState, DesktopController};
use rcr_drive::{FixtureConfig, SimulatedDrive};
use std::path::{Path, PathBuf};

fn archived_controller(root: &Path) -> (DesktopController, PathBuf) {
    let mut controller =
        DesktopController::new(Journal::open_in_memory().unwrap(), root.join("source"));
    controller.load_default_simulator();
    let mut drive = SimulatedDrive::from_fixture("sim:export-ui", FixtureConfig::default());
    let manifest = controller
        .run_extraction(&mut drive, false)
        .unwrap()
        .manifest_path
        .clone()
        .unwrap();
    controller.screen = AppScreen::History;
    (controller, manifest)
}

#[test]
fn desktop_export_preserves_history_and_evidence_without_a_drive() {
    let temp = tempfile::tempdir().unwrap();
    let (mut controller, manifest) = archived_controller(temp.path());
    let original = std::fs::read(&manifest).unwrap();
    let history_count = controller.history.len();
    let original_evidence = controller.last_outcome.as_ref().unwrap().manifest.clone();
    controller.active_snapshot = None;
    controller.available_drives.clear();
    controller.active_drive_id = "no-drive".into();
    assert!(controller.prepare_archive_export(manifest.clone()));
    assert!(!controller.can_rip());
    assert!(!controller.prepare_archive_export(manifest));
    let job = controller
        .begin_archive_export(temp.path().join("copy"))
        .unwrap();
    assert!(!controller.is_ripping);
    let result = job.run(|phase, path| controller.apply_export_progress(phase, path));
    controller.finish_archive_export(result);
    let Some(ArchiveExportState::Completed(outcome)) = &controller.archive_export else {
        panic!("export failed")
    };
    assert_eq!(std::fs::read(&outcome.manifest_path).unwrap(), original);
    assert_eq!(outcome.receipt.status, "verified_export");
    assert_eq!(controller.history.len(), history_count);
    assert_eq!(
        controller.last_outcome.as_ref().unwrap().manifest,
        original_evidence
    );
    assert!(
        RipService::new(Journal::open_in_memory().unwrap())
            .verify_manifest_offline(&outcome.manifest_path, false)
            .unwrap()
            .all_passed
    );
    assert!(!controller.is_exporting());
}

#[test]
fn desktop_cancellation_cleans_staging_and_retry_uses_a_fresh_control() {
    let temp = tempfile::tempdir().unwrap();
    let (mut controller, manifest) = archived_controller(temp.path());
    let dest = temp.path().join("copy");
    controller.prepare_archive_export(manifest.clone());
    let job = controller.begin_archive_export(dest.clone()).unwrap();
    let mut chunks = 0;
    let result = job.run(|phase, path| {
        controller.apply_export_progress(phase, path);
        if phase == ExportPhase::Copying {
            chunks += 1;
            if chunks == 2 {
                controller.request_cancel();
            }
        }
    });
    assert!(matches!(result, Err(ExportError::Cancelled)));
    assert!(
        !controller.control.is_cancelled(),
        "optical control is independent"
    );
    controller.finish_archive_export(result);
    assert!(matches!(
        controller.archive_export,
        Some(ArchiveExportState::Cancelled)
    ));
    assert!(!dest.exists());
    assert!(!std::fs::read_dir(temp.path()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rcr-export-")
    }));
    assert!(controller.prepare_archive_export(manifest));
    let retry = controller.begin_archive_export(dest).unwrap();
    assert!(job.control.is_cancelled());
    assert!(!retry.control.is_cancelled());
    controller.finish_archive_export(retry.run(|_, _| {}));
    assert!(matches!(
        controller.archive_export,
        Some(ArchiveExportState::Completed(_))
    ));
}

#[test]
fn cancelling_picker_and_dropping_controller_do_not_publish() {
    let temp = tempfile::tempdir().unwrap();
    let (mut controller, manifest) = archived_controller(temp.path());
    controller.is_ripping = true;
    assert!(!controller.prepare_archive_export(manifest.clone()));
    controller.is_ripping = false;
    assert!(controller.prepare_archive_export(manifest.clone()));
    controller.cancel_export_selection();
    assert!(
        controller
            .begin_archive_export(temp.path().join("copy"))
            .is_none()
    );
    assert!(controller.can_rip());
    controller.prepare_archive_export(manifest);
    let job = controller
        .begin_archive_export(temp.path().join("copy"))
        .unwrap();
    drop(controller);
    assert!(matches!(job.run(|_, _| {}), Err(ExportError::Cancelled)));
    assert!(!temp.path().join("copy").exists());
}

#[cfg(debug_assertions)]
fn click_export(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    let bounds = cx
        .debug_bounds("hist-export-0")
        .expect("History export button is rendered");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
}

#[cfg(debug_assertions)]
#[gpui::test]
fn native_picker_cancel_export_and_collision_are_visible_in_history(cx: &mut gpui::TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (controller, _) = archived_controller(temp.path());
    let (view, cx) = cx.add_window_view(|_, cx| RustyCdRipperView::new(controller, cx));
    cx.run_until_parked();
    click_export(cx);
    assert!(cx.did_prompt_for_new_path());
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    view.update(cx, |v, _| {
        assert!(matches!(
            v.controller.archive_export,
            Some(ArchiveExportState::Cancelled)
        ));
        assert!(v.controller.can_rip());
    });

    let destination = temp.path().join("copy");
    click_export(cx);
    cx.simulate_new_path_selection(|_| Some(destination.clone()));
    cx.run_until_parked();
    view.update(cx, |v, _| {
        assert!(
            matches!(
                v.controller.archive_export,
                Some(ArchiveExportState::Completed(_))
            ),
            "{:?}",
            v.controller.archive_export
        );
        assert!(v.controller.status_banner.starts_with("Verified export:"));
        assert!(!v.controller.is_ripping);
    });
    let saved = std::fs::read(destination.join("album.rip.json")).unwrap();
    click_export(cx);
    cx.simulate_new_path_selection(|_| Some(destination.clone()));
    cx.run_until_parked();
    view.update(cx, |v, _| {
        assert!(matches!(
            v.controller.archive_export,
            Some(ArchiveExportState::Failed(_))
        ));
        assert!(!v.controller.is_exporting());
    });
    assert_eq!(
        std::fs::read(destination.join("album.rip.json")).unwrap(),
        saved
    );
}

#[cfg(debug_assertions)]
#[gpui::test]
fn cancel_button_and_escape_cancel_only_the_export(cx: &mut gpui::TestAppContext) {
    use gpui::Focusable;
    let temp = tempfile::tempdir().unwrap();
    let (controller, manifest) = archived_controller(temp.path());
    let (view, cx) = cx.add_window_view(|_, cx| RustyCdRipperView::new(controller, cx));
    for via_keyboard in [false, true] {
        let job = view.update(cx, |v, cx| {
            v.controller.prepare_archive_export(manifest.clone());
            let job = v
                .controller
                .begin_archive_export(temp.path().join("copy"))
                .unwrap();
            cx.notify();
            job
        });
        cx.run_until_parked();
        if via_keyboard {
            cx.update(|window, cx| {
                window.focus(&view.read(cx).focus_handle(cx), cx);
            });
            cx.simulate_keystrokes("escape");
        } else {
            let bounds = cx
                .debug_bounds("cancel-export")
                .expect("global Cancel Export button");
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            cx.run_until_parked();
        }
        assert!(job.control.is_cancelled());
        view.update(cx, |v, cx| {
            assert!(!v.controller.control.is_cancelled());
            assert!(
                v.controller
                    .archive_export
                    .as_ref()
                    .unwrap()
                    .description()
                    .starts_with("Cancelling export")
            );
            v.controller.finish_archive_export(job.run(|_, _| {}));
            assert!(v.controller.can_rip());
            cx.notify();
        });
        assert!(!temp.path().join("copy").exists());
    }
}
