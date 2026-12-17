use crate::controller::{AppScreen, DesktopController, ThemeMode};
use gpui::{Context, Window, div, prelude::*, px, rgb};
use rcr_drive::{FixtureConfig, SimulatedDrive};

/// Main GPUI desktop view for Rusty CD Ripper (PRD §3, ADR-01).
pub struct RustyCdRipperView {
    pub controller: DesktopController,
}

impl RustyCdRipperView {
    pub fn new(controller: DesktopController) -> Self {
        Self { controller }
    }

    fn palette(&self) -> (u32, u32, u32, u32, u32) {
        match self.controller.theme {
            // (bg, surface, border, fg, accent)
            ThemeMode::Dark => (0x12151B, 0x1B202A, 0x2F3747, 0xEDF2F7, 0x3B82F6),
            ThemeMode::Light => (0xF5F7FA, 0xFFFFFF, 0xCBD5E1, 0x0F172A, 0x2563EB),
        }
    }
}

impl Render for RustyCdRipperView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (bg, surface, border, fg, accent) = self.palette();
        let qualified = self
            .controller
            .active_profile
            .as_ref()
            .is_some_and(|p| p.qualified_for_secure());

        let top_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_2()
            .bg(rgb(surface))
            .border_b_1()
            .border_color(rgb(border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().text_lg().child("Rusty CD Ripper"))
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(format!("Drive: {}", self.controller.active_drive_id)),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if qualified { 0x166534 } else { 0x92400E }))
                            .text_color(rgb(0xFFFFFF))
                            .child(if qualified {
                                "Qualified (Secure)"
                            } else {
                                "Unqualified (Downgraded)"
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-workspace")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Workspace")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::Workspace;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Review")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::Review;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-history")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(format!("History ({})", self.controller.history.len()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::History;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-theme")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(match self.controller.theme {
                                ThemeMode::Dark => "Light Theme",
                                ThemeMode::Light => "Dark Theme",
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.toggle_theme();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-rip")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(accent))
                            .text_color(rgb(0xFFFFFF))
                            .child(if self.controller.is_ripping {
                                "Ripping..."
                            } else {
                                "Rip Selected (Secure)"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.controller.is_ripping {
                                    let mut sim = SimulatedDrive::from_fixture(
                                        this.controller.active_drive_id.clone(),
                                        FixtureConfig::default(),
                                    );
                                    let _ = this.controller.run_extraction(&mut sim, false);
                                    cx.notify();
                                }
                            })),
                    ),
            );

        let album_title = self
            .controller
            .metadata
            .as_ref()
            .map(|m| m.album.value.clone())
            .unwrap_or_else(|| "No Disc Loaded".into());
        let album_artist = self
            .controller
            .metadata
            .as_ref()
            .map(|m| m.album_artist.value.clone())
            .unwrap_or_default();

        let sidebar = div()
            .w(px(260.0))
            .p_3()
            .bg(rgb(surface))
            .border_r_1()
            .border_color(rgb(border))
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_base().child("Album Details"))
            .child(div().child(format!("Album: {album_title}")))
            .child(div().child(format!("Artist: {album_artist}")))
            .child(div().child(format!(
                "Archive Root: {}",
                self.controller.archive_root.display()
            )))
            .child(div().child(format!(
                "Mode: {:?} | Offline: {}",
                self.controller.mode, self.controller.offline_mode
            )))
            .child(div().child(format!("Phase: {}", self.controller.active_phase_label)));

        // Central track table with SEPARATE Extraction, Reference, and File Check columns (PRD §5)
        let mut table = div().flex_1().p_3().flex().flex_col().gap_2().child(
            div()
                .flex()
                .justify_between()
                .px_2()
                .py_1()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .child("# | Title | Artist | Duration | Extraction | Reference | File Check"),
        );

        for (idx, row) in self.controller.track_rows.iter().enumerate() {
            let sel_mark = if row.selected { "[x]" } else { "[ ]" };
            let line = format!(
                "{sel_mark} {:02} | {} | {} | {} | {} | {} | {}",
                row.number.get(),
                row.title,
                row.artist,
                row.duration_label,
                row.extraction_badge,
                row.reference_badge,
                row.file_check_badge
            );
            let mut row_el = div()
                .id(("track-row", idx))
                .flex()
                .flex_col()
                .px_2()
                .py_1()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .child(line)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.controller.toggle_row_expanded(idx);
                    cx.notify();
                }));

            if row.expanded {
                let details = row.problem_details_text();
                if details.is_empty() {
                    row_el = row_el.child("  No problem ranges recorded.");
                } else {
                    for d in details {
                        row_el = row_el.child(format!("  {d}"));
                    }
                }
            }
            table = table.child(row_el);
        }

        let footer = div()
            .px_4()
            .py_2()
            .bg(rgb(surface))
            .border_t_1()
            .border_color(rgb(border))
            .child(self.controller.status_banner.clone());

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .text_color(rgb(fg))
            .child(top_bar)
            .child(div().flex_1().flex().child(sidebar).child(table))
            .child(footer)
    }
}
