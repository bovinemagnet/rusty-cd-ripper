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

/// Scrolling is checked by where things are drawn, which release builds do not record.
#[cfg(debug_assertions)]
mod scrolling {
    use super::*;
    use gpui::{Bounds, Pixels, ScrollDelta, ScrollEvent, point, px, size};
    use rcr_drive::{FixtureConfig, SimulatedDrive};

    /// A ripped disc with more tracks and sessions than fit in a short window.
    fn open_short(
        cx: &mut TestAppContext,
        screen: AppScreen,
    ) -> (Entity<RustyCdRipperView>, &mut VisualTestContext) {
        let (view, cx) = open(cx, screen);
        view.update(cx, |v, cx| {
            let mut drive = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
            v.controller.run_extraction(&mut drive, false).unwrap();
            v.controller.screen = screen;
            let rows = v.controller.track_rows.clone();
            let sessions = v.controller.history.clone();
            for _ in 0..4 {
                v.controller.track_rows.extend(rows.clone());
                v.controller.history.extend(sessions.clone());
            }
            cx.notify();
        });
        cx.simulate_resize(size(px(1600.0), px(280.0)));
        cx.run_until_parked();
        (view, cx)
    }

    fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not drawn"))
    }

    fn is_visible(cx: &mut VisualTestContext, selector: &'static str, pane: &'static str) -> bool {
        let (item, pane) = (bounds(cx, selector), bounds(cx, pane));
        pane.top() <= item.top() && item.bottom() <= pane.bottom()
    }

    fn wheel(cx: &mut VisualTestContext, pane: &'static str, lines: f32) {
        let position = bounds(cx, pane).center();
        cx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0.0, lines)),
            ..Default::default()
        });
        cx.run_until_parked();
    }

    /// Fails if everything in the pane fits, because scrolling would then go untested.
    fn assert_overflows(cx: &mut VisualTestContext, item: &'static str, pane: &'static str) {
        assert!(is_visible(cx, item, pane), "{item} starts outside {pane}");
        wheel(cx, pane, -1000.0);
        assert!(!is_visible(cx, item, pane), "{pane} does not overflow");
        wheel(cx, pane, 1000.0);
        assert!(is_visible(cx, item, pane));
    }

    /// Tabs from the `first` button in the panes to the last, then back again.
    fn assert_tab_shows_every_button(
        cx: &mut TestAppContext,
        screen: AppScreen,
        panes: &[&'static str],
        first: &str,
    ) {
        let (_, cx) = open_short(cx, screen);
        tab_to(cx, first);
        assert_overflows(cx, "focused-button", panes[0]);
        if panes.contains(&"scroll-tracks") {
            assert_overflows(cx, "active-row", "scroll-tracks");
        }
        let mut hidden = Vec::new();
        let mut count = 0;
        for key in ["tab", "shift-tab"] {
            loop {
                let x = bounds(cx, "focused-button").center().x;
                let pane = *panes
                    .iter()
                    .find(|pane| {
                        let pane = bounds(cx, pane);
                        pane.left() <= x && x <= pane.right()
                    })
                    .unwrap();
                if !is_visible(cx, "focused-button", pane) {
                    hidden.push(format!(
                        "{key} to {:?} at {:?} in {pane} at {:?}",
                        focused(cx),
                        bounds(cx, "focused-button"),
                        bounds(cx, pane),
                    ));
                }
                if key == "shift-tab" && focused(cx).starts_with(first) {
                    break;
                }
                press(cx, key);
                if focused(cx).starts_with("Drive: ") {
                    press(cx, "shift-tab");
                    break;
                }
                count += 1;
            }
        }
        assert!(count > 5, "visited only {count}");
        assert!(hidden.is_empty(), "hidden:\n{}", hidden.join("\n"));
    }

    #[gpui::test]
    fn tab_scrolls_the_setup_screen(cx: &mut TestAppContext) {
        assert_tab_shows_every_button(
            cx,
            AppScreen::FirstRun,
            &["scroll-first-run"],
            "Archive Root: ",
        );
    }

    #[gpui::test]
    fn tab_scrolls_the_workspace(cx: &mut TestAppContext) {
        assert_tab_shows_every_button(
            cx,
            AppScreen::Workspace,
            &["scroll-sidebar", "scroll-tracks"],
            "Album: ",
        );
    }

    #[gpui::test]
    fn tab_scrolls_the_review(cx: &mut TestAppContext) {
        assert_tab_shows_every_button(cx, AppScreen::Review, &["scroll-review"], "Retry Affected");
    }

    #[gpui::test]
    fn tab_scrolls_the_history(cx: &mut TestAppContext) {
        assert_tab_shows_every_button(cx, AppScreen::History, &["scroll-history"], "Clear History");
    }

    #[gpui::test]
    fn arrow_keys_keep_the_active_track_in_view(cx: &mut TestAppContext) {
        let (view, cx) = open_short(cx, AppScreen::Workspace);
        let last = view.update(cx, |v, _| v.controller.track_rows.len() - 1);
        for (key, target) in [("down", last), ("up", 0)] {
            for _ in 0..last {
                press(cx, key);
                assert!(
                    is_visible(cx, "active-row", "scroll-tracks"),
                    "{:?} is outside {:?}",
                    bounds(cx, "active-row"),
                    bounds(cx, "scroll-tracks"),
                );
            }
            view.update(cx, |v, _| assert_eq!(v.controller.focused_row, target));
        }
    }

    #[gpui::test]
    fn details_opened_with_enter_are_scrolled_into_view(cx: &mut TestAppContext) {
        let (view, cx) = open_short(cx, AppScreen::Workspace);
        // Stop on the last row that fits without scrolling.
        let first = bounds(cx, "active-row");
        let pane = bounds(cx, "scroll-tracks");
        let mut last = first;
        while last.bottom() + first.size.height <= pane.bottom() {
            press(cx, "down");
            last = bounds(cx, "active-row");
        }
        press(cx, "enter");
        view.update(cx, |v, _| {
            assert!(v.controller.track_rows[v.controller.focused_row].expanded)
        });
        assert!(bounds(cx, "active-row").size.height > last.size.height);
        assert!(
            is_visible(cx, "active-row", "scroll-tracks"),
            "{:?} is outside {pane:?}",
            bounds(cx, "active-row"),
        );
    }

    #[gpui::test]
    fn a_pane_moves_only_when_the_focus_would_be_hidden(cx: &mut TestAppContext) {
        let (view, cx) = open_short(cx, AppScreen::Workspace);

        tab_to(cx, "Album: ");
        let album = bounds(cx, "focused-button");

        // The first track is already visible, so reaching its buttons moves nothing.
        let row = bounds(cx, "active-row");
        tab_to(cx, "Deselect track 1");
        assert_eq!(bounds(cx, "active-row"), row);

        // An arrow key leaves the buttons, so Tab starts again from the top bar.
        press(cx, "up");
        tab_to(cx, "Album: ");

        // Scrolling away with the wheel is not undone by the next redraw.
        wheel(cx, "scroll-sidebar", -20.0);
        assert!(!is_visible(cx, "focused-button", "scroll-sidebar"));
        let scrolled = bounds(cx, "focused-button");
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(bounds(cx, "focused-button"), scrolled);

        // Visiting the top bar moves neither pane.
        wheel(cx, "scroll-sidebar", 100.0);
        wheel(cx, "scroll-sidebar", -1.0);
        wheel(cx, "scroll-tracks", -20.0);
        let scrolled = bounds(cx, "focused-button");
        assert!(scrolled.top() < album.top());
        assert!(is_visible(cx, "focused-button", "scroll-sidebar"));
        let row = bounds(cx, "active-row");
        press(cx, "shift-tab");
        assert_eq!(focused(cx), "Rip (Secure)");
        assert_eq!(bounds(cx, "active-row"), row);
        press(cx, "tab");
        assert_eq!(bounds(cx, "focused-button"), scrolled);
    }
}
