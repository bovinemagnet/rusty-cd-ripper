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
        let journal = Journal::open_in_memory().expect("initialize local journal");
        let mut controller = DesktopController::new(journal, archive_root);
        controller.load_default_simulator();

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
