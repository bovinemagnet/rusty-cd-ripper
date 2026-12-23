//! Keyboard-only use and focus order (PRD §7 Accessibility).
use gpui::{Entity, Focusable, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext};
use rcr_app::Journal;
use rcr_desktop::{AppScreen, DesktopController, RustyCdRipperView, ThemeMode};

fn open(
    cx: &mut TestAppContext,
    screen: AppScreen,
) -> (Entity<RustyCdRipperView>, &mut VisualTestContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut ctrl = DesktopController::new(
        Journal::open_in_memory().unwrap(),
        dir.path().join("archive"),
    );
    ctrl.load_default_simulator();
    ctrl.screen = screen;
    let (view, cx) = cx.add_window_view(|_, cx| RustyCdRipperView::new(ctrl, cx));
    cx.simulate_accessibility_activation();
    cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
    cx.run_until_parked();
    (view, cx)
}

fn tree(cx: &mut VisualTestContext) -> serde_json::Value {
    let json = cx.update(|window, _| window.debug_a11y_tree_json());
    serde_json::from_str(&json.expect("accessibility tree")).unwrap()
}

/// Accessible name of the control that has keyboard focus.
fn focused(cx: &mut VisualTestContext) -> String {
    let tree = tree(cx);
    let id = tree["gpui_focus"].as_str().unwrap_or_default();
    tree["nodes"][id]["aria"]["label"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Press and release each key; GPUI clicks the focused button on release.
fn press(cx: &mut VisualTestContext, keys: &'static str) {
    for key in keys.split(' ') {
        cx.simulate_keystrokes(key);
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse(key).unwrap(),
        });
        cx.run_until_parked();
    }
}

fn tab_to(cx: &mut VisualTestContext, name: &str) {
    for _ in 0..80 {
        press(cx, "tab");
        if focused(cx).starts_with(name) {
            return;
        }
    }
    panic!("{name:?} cannot be reached with Tab");
}

#[gpui::test]
fn tab_follows_screen_order_and_reaches_every_named_button(cx: &mut TestAppContext) {
    for screen in [
        AppScreen::FirstRun,
        AppScreen::Workspace,
        AppScreen::Review,
        AppScreen::History,
    ] {
        let (view, cx) = open(cx, screen);
        let buttons = tree(cx)["nodes"]
            .as_object()
            .unwrap()
            .values()
            .filter(|node| node["aria"]["role"] == "Button")
            .count();
        assert!(buttons > 5);

        let mut visited = Vec::new();
        for _ in 0..buttons {
            press(cx, "tab");
            visited.push(focused(cx));
        }
        assert!(visited[0].starts_with("Drive: "), "{visited:?}");
        assert_eq!(visited[1], "Refresh");
        assert!(visited.iter().all(|name| !name.is_empty()), "{visited:?}");
        press(cx, "tab");
        assert_eq!(focused(cx), visited[0], "focus wraps after every button");
        press(cx, "shift-tab");
        assert_eq!(&focused(cx), visited.last().unwrap());
        view.update(cx, |v, _| assert_eq!(v.controller.screen, screen));
    }
}

#[gpui::test]
fn enter_and_space_activate_only_the_focused_button(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, AppScreen::FirstRun);
    tab_to(cx, "UI Scale: 100%");
    press(cx, "enter");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.ui_scale_pct, 125);
        assert_eq!(v.controller.screen, AppScreen::FirstRun);
    });

    press(cx, "2");
    tab_to(cx, "Switch to light theme");
    press(cx, "space");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.theme, ThemeMode::Light);
        assert!(v.controller.track_rows[0].selected);
    });

    // Arrow keys hand Space and Enter back to the track table.
    press(cx, "down space enter");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.theme, ThemeMode::Light);
        assert!(!v.controller.track_rows[1].selected);
        assert!(v.controller.track_rows[1].expanded);
    });
}

#[gpui::test]
fn metadata_can_be_edited_and_discarded_without_a_mouse(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, AppScreen::Workspace);
    let album = |v: &RustyCdRipperView| v.controller.metadata.as_ref().unwrap().album.value.clone();
    let original = view.update(cx, |v, _| album(v));

    tab_to(cx, "Album: ");
    press(cx, "enter ctrl-u a space b enter");
    view.update(cx, |v, _| {
        assert_eq!(album(v), "a b");
        assert!(v.controller.active_edit.is_none());
    });
    assert_eq!(focused(cx), "Album: a b [edit]");

    // Tab saves the field and moves on, so a form can be filled in order.
    press(cx, "enter c tab");
    view.update(cx, |v, _| {
        assert_eq!(album(v), "a bc");
        assert!(v.controller.active_edit.is_none());
    });
    assert!(focused(cx).starts_with("Artist: "), "{}", focused(cx));

    tab_to(cx, "Discard Edits");
    press(cx, "enter");
    assert_eq!(focused(cx), "Confirm Discard?");
    view.update(cx, |v, _| assert_eq!(album(v), "a bc"));
    press(cx, "enter");
    view.update(cx, |v, _| assert_eq!(album(v), original));
}

// Locates the button by debug selector, which release builds do not record.
#[cfg(debug_assertions)]
#[gpui::test]
fn shortcuts_survive_mouse_clicks_and_buttons_that_disappear(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, AppScreen::FirstRun);
    tab_to(cx, "Proceed to Disc Workspace");
    press(cx, "enter");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.screen, AppScreen::Workspace)
    });
    // That button is gone; the window must still hear shortcuts.
    press(cx, "ctrl-tab");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.screen, AppScreen::Review)
    });
    press(cx, "4");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.screen, AppScreen::History)
    });

    press(cx, "2");
    let theme = cx.debug_bounds("theme").expect("theme button");
    cx.simulate_click(theme.center(), gpui::Modifiers::default());
    view.update(cx, |v, _| assert_eq!(v.controller.theme, ThemeMode::Light));
    // A clicked button must not swallow the track table's Space key.
    press(cx, "space");
    view.update(cx, |v, _| {
        assert_eq!(v.controller.theme, ThemeMode::Light);
        assert!(!v.controller.track_rows[0].selected);
    });
}
