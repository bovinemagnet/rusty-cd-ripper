use rcr_app::Journal;
use rcr_audio::{AudioError, SingleImagePhase};
use rcr_core::GOLDEN_BOTH_SHA256;
use rcr_desktop::{DesktopController, SingleImageState};
use rcr_drive::{FixtureConfig, SimulatedDrive};
use std::path::{Path, PathBuf};

fn archived_controller(root: &Path) -> (DesktopController, PathBuf) {
    let mut controller =
        DesktopController::new(Journal::open_in_memory().unwrap(), root.join("source"));
    controller.load_default_simulator();
    let mut drive = SimulatedDrive::from_fixture("sim:image-ui", FixtureConfig::default());
    let manifest = controller
        .run_extraction(&mut drive, false)
        .unwrap()
        .manifest_path
        .clone()
        .unwrap();
    (controller, manifest)
}

#[test]
fn image_cancel_retry_and_busy_guards_preserve_extraction_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let (mut controller, manifest) = archived_controller(temp.path());
    let original = std::fs::read(&manifest).unwrap();
    controller.prepare_archive_export(manifest.clone());
    assert!(
        controller
            .begin_single_image(manifest.clone(), temp.path().join("image"))
            .is_none()
    );
    controller.cancel_export_selection();
    let job = controller
        .begin_single_image(manifest.clone(), temp.path().join("image"))
        .unwrap();
    assert!(!controller.prepare_archive_export(manifest.clone()));
    assert!(!controller.can_rip());
    assert!(!controller.is_ripping);
    assert!(
        controller
            .begin_single_image(manifest.clone(), temp.path().join("other"))
            .is_none()
    );
    let result = job.run(|phase, path| {
        controller.apply_image_progress(phase, path);
        if phase == SingleImagePhase::Encoding {
            controller.request_cancel();
        }
    });
    assert!(matches!(result, Err(AudioError::Cancelled)));
    assert!(!controller.control.is_cancelled());
    controller.finish_single_image(result);
    assert!(matches!(
        controller.single_image,
        Some(SingleImageState::Cancelled)
    ));
    assert!(controller.can_rip());
    assert!(!temp.path().join("image").exists());
    assert!(controller.last_single_image_path.is_none());
    let retry = controller
        .begin_single_image(manifest.clone(), temp.path().join("image"))
        .unwrap();
    assert!(!retry.control.is_cancelled());
    assert!(job.control.is_cancelled());
    controller.finish_single_image(retry.run(|_, _| {}));
    let Some(SingleImageState::Completed(result)) = &controller.single_image else {
        panic!("image retry failed")
    };
    assert_eq!(result.combined_pcm_sha256, GOLDEN_BOTH_SHA256);
    assert_eq!(std::fs::read(manifest).unwrap(), original);
    assert_eq!(controller.history.len(), 1);
}

#[test]
fn dropping_controller_cancels_pending_image_work() {
    let temp = tempfile::tempdir().unwrap();
    let (mut controller, manifest) = archived_controller(temp.path());
    let job = controller
        .begin_single_image(manifest, temp.path().join("image"))
        .unwrap();
    drop(controller);
    assert!(job.control.is_cancelled());
    assert!(matches!(job.run(|_, _| {}), Err(AudioError::Cancelled)));
    assert!(!temp.path().join("image").exists());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn image_cancel_button_and_escape_work_from_any_screen(cx: &mut gpui::TestAppContext) {
    use gpui::Focusable;
    let temp = tempfile::tempdir().unwrap();
    let (controller, manifest) = archived_controller(temp.path());
    let (view, cx) =
        cx.add_window_view(|_, cx| rcr_desktop::RustyCdRipperView::new(controller, cx));
    for keyboard in [false, true] {
        let job = view.update(cx, |v, cx| {
            let job = v
                .controller
                .begin_single_image(manifest.clone(), temp.path().join("image"))
                .unwrap();
            v.controller.screen = rcr_desktop::AppScreen::History;
            cx.notify();
            job
        });
        cx.run_until_parked();
        if keyboard {
            cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
            cx.simulate_keystrokes("escape");
        } else {
            let bounds = cx
                .debug_bounds("cancel-image")
                .expect("global image cancellation button");
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            cx.run_until_parked();
        }
        assert!(job.control.is_cancelled());
        view.update(cx, |v, cx| {
            assert!(!v.controller.control.is_cancelled());
            assert!(
                v.controller
                    .single_image
                    .as_ref()
                    .unwrap()
                    .description()
                    .starts_with("Cancelling image")
            );
            v.controller.finish_single_image(job.run(|_, _| {}));
            cx.notify();
        });
    }
    assert!(!temp.path().join("image").exists());
}

#[cfg(debug_assertions)]
#[gpui::test]
fn rendered_image_action_runs_background_builder_and_reports_collision(
    cx: &mut gpui::TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let (controller, manifest) = archived_controller(temp.path());
    let (view, cx) =
        cx.add_window_view(|_, cx| rcr_desktop::RustyCdRipperView::new(controller, cx));
    cx.run_until_parked();
    let bounds = cx.debug_bounds("build-image").expect("Review image action");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    let image = view.update(cx, |v, _| {
        assert!(
            matches!(
                v.controller.single_image,
                Some(SingleImageState::Completed(_))
            ),
            "{:?}",
            v.controller.single_image
        );
        assert!(v.controller.can_rip());
        v.controller.last_single_image_path.clone().unwrap()
    });
    let original = std::fs::read(&image).unwrap();
    let bounds = cx.debug_bounds("build-image").unwrap();
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    view.update(cx, |v, _| {
        assert!(matches!(
            v.controller.single_image,
            Some(SingleImageState::Failed(_))
        ));
        assert!(v.controller.can_rip());
        assert_eq!(v.controller.last_single_image_path.as_ref(), Some(&image));
    });
    assert_eq!(std::fs::read(image).unwrap(), original);
    assert!(manifest.exists());
}
