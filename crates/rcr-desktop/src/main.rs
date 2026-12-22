use gpui::{
    App, Bounds, Focusable, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;
use rcr_app::Journal;
use rcr_desktop::{DesktopController, RustyCdRipperView};

fn main() {
    application().run(|cx: &mut App| {
        cx.activate(true);
        let bounds = Bounds::centered(None, size(px(1280.0), px(780.0)), cx);
        // Desktop launchers do not provide a useful writable working directory.
        // Saved output settings still take precedence in the controller.
        let archive_root = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .map(|home| home.join("Music/Rusty CD Ripper"))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("Archive");
        let journal_path = default_journal_path();
        let cache_path = default_cache_path();
        let settings_path = default_settings_path();
        let journal = journal_path
            .as_deref()
            .and_then(|p| Journal::open(p).ok())
            .unwrap_or_else(|| Journal::open_in_memory().expect("initialize fallback journal"));
        let mut controller = DesktopController::new(journal, archive_root)
            .with_journal_path(journal_path)
            .with_cache_path(cache_path)
            .with_settings_path(settings_path);
        // Load first detected physical optical drive if present; keep physical drive selected even on
        // empty tray/permission error so we never silently mask hardware with sim:golden (FR-01)!
        if let Some(first_drive) = controller.available_drives.first().cloned() {
            controller.active_drive_id = first_drive;
        }
        if controller.discovered_system_drives.is_empty() {
            controller.load_default_simulator();
        } else {
            let _ = controller.load_active_drive();
        }

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Rusty CD Ripper".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                let view = cx.new(|cx| RustyCdRipperView::new(controller, cx));
                window.focus(&view.read(cx).focus_handle(cx), cx);
                view
            },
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

fn default_cache_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let base = std::path::PathBuf::from(home);
    #[cfg(target_os = "macos")]
    {
        Some(base.join("Library/Application Support/RustyCdRipper/provider_cache.sqlite"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(base.join(".local/share/rusty-cd-ripper/provider_cache.sqlite"))
    }
}

fn default_settings_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let base = std::path::PathBuf::from(home);
    #[cfg(target_os = "macos")]
    {
        Some(base.join("Library/Application Support/RustyCdRipper/settings.json"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(base.join(".local/share/rusty-cd-ripper/settings.json"))
    }
}
