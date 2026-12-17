use gpui::{App, Bounds, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_platform::application;
use rcr_app::Journal;
use rcr_desktop::{DesktopController, RustyCdRipperView};

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
        let archive_root = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join("Archive");
        let journal = default_journal_path()
            .and_then(|p| Journal::open(p).ok())
            .unwrap_or_else(|| Journal::open_in_memory().expect("initialize fallback journal"));
        let mut controller = DesktopController::new(journal, archive_root);
        // Load first detected physical optical drive if present, otherwise built-in simulator.
        if controller.load_active_drive().is_err() {
            controller.load_default_simulator();
        }

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| RustyCdRipperView::new(controller, cx)),
        )
        .detach();
    });
}

fn default_journal_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let base = std::path::PathBuf::from(home);
    #[cfg(target_os = "macos")]
    {
        Some(base.join("Library/Application Support/RustyCdRipper/rcr.sqlite"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(base.join(".local/share/rusty-cd-ripper/rcr.sqlite"))
    }
}
