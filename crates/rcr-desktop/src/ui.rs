use crate::controller::{AppScreen, DesktopController, InlineEditTarget, ThemeMode};
use gpui::{
    Context, FocusHandle, Focusable, Image, ImageFormat, KeyDownEvent, Window, div, img,
    prelude::*, px, rgb,
};
use rcr_app::{Journal, RipService};
use rcr_core::{ExtractionMode, JobEvent};
use rcr_providers::{
    CoverArtClient, DEFAULT_CAA_BASE_URL, DEFAULT_MB_BASE_URL, MusicBrainzClient, MusicBrainzError,
    ProviderCache,
};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

/// Main GPUI desktop view for Rusty CD Ripper (PRD §3, ADR-01).
/// Performs all optical I/O and encoding on a background executor so the GPUI thread never blocks.
pub struct RustyCdRipperView {
    pub controller: DesktopController,
    focus_handle: FocusHandle,
}

impl RustyCdRipperView {
    pub fn new(controller: DesktopController, cx: &mut Context<Self>) -> Self {
        Self {
            controller,
            focus_handle: cx.focus_handle(),
        }
    }

    fn palette(&self) -> (u32, u32, u32, u32, u32, u32) {
        match self.controller.theme {
            // (bg, surface, border, fg, accent, muted)
            ThemeMode::Dark => (0x12151B, 0x1B202A, 0x2F3747, 0xEDF2F7, 0x3B82F6, 0x94A3B8),
            ThemeMode::Light => (0xF5F7FA, 0xFFFFFF, 0xCBD5E1, 0x0F172A, 0x2563EB, 0x475569),
        }
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        // When inline-editing a metadata field, route typing to the edit buffer!
        if self.controller.active_edit.is_some() {
            match ev.keystroke.key.as_str() {
                "enter" => {
                    self.controller.commit_inline_edit();
                    if let Some(q) = self.controller.pending_search_query.take() {
                        self.start_background_search(q, cx);
                    }
                    cx.notify();
                }
                "escape" => {
                    self.controller.cancel_inline_edit();
                    cx.notify();
                }
                "backspace" => {
                    self.controller.backspace_edit_text();
                    cx.notify();
                }
                _ => {
                    if let Some(ref ch) = ev.keystroke.key_char
                        && !ev.keystroke.modifiers.control
                        && !ev.keystroke.modifiers.platform
                    {
                        self.controller.push_edit_text(ch);
                        cx.notify();
                    }
                }
            }
            return;
        }

        match ev.keystroke.key.as_str() {
            "up" => {
                self.controller.move_focus_up();
                cx.notify();
            }
            "down" => {
                self.controller.move_focus_down();
                cx.notify();
            }
            "space" => {
                self.controller.toggle_focused_selection();
                cx.notify();
            }
            "enter" => {
                self.controller.toggle_focused_expanded();
                cx.notify();
            }
            "escape" => {
                if self.controller.is_ripping {
                    self.controller.request_cancel();
                    cx.notify();
                }
            }
            "z" if ev.keystroke.modifiers.platform || ev.keystroke.modifiers.control => {
                self.controller.undo_metadata_edit();
                cx.notify();
            }
            "r" if ev.keystroke.modifiers.platform || ev.keystroke.modifiers.control => {
                self.start_background_rip(cx);
            }
            "l" if ev.keystroke.modifiers.platform || ev.keystroke.modifiers.control => {
                self.start_background_lookup(cx);
            }
            "tab" => {
                self.controller.cycle_screen();
                cx.notify();
            }
            _ => {}
        }
    }

    fn start_background_lookup(&mut self, cx: &mut Context<Self>) {
        let offline = self.controller.offline_mode;
        let cache_path = self.controller.cache_path.clone();
        if offline && cache_path.is_none() {
            self.controller.status_banner =
                "Offline mode active — zero network connections made (enable Online in Setup to look up MusicBrainz)"
                    .into();
            cx.notify();
            return;
        }
        let Some(layout) = self
            .controller
            .active_snapshot
            .as_ref()
            .map(|s| s.layout.clone())
        else {
            self.controller.status_banner = "No disc loaded for metadata lookup".into();
            cx.notify();
            return;
        };

        self.controller.status_banner = if offline {
            "Checking local metadata cache (offline — zero network connections)...".into()
        } else {
            "Querying MusicBrainz (serial 1 req/s rate limit)...".into()
        };
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let rt = tokio::runtime::Runtime::new()
                        .map_err(|e| MusicBrainzError::Network(e.to_string()))?;
                    let cache = cache_path.as_deref().and_then(|p| ProviderCache::open(p).ok());
                    let client = MusicBrainzClient::new(DEFAULT_MB_BASE_URL, offline)?;
                    rt.block_on(client.lookup_disc(&layout, cache.as_ref()))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(outcome) => {
                        let count = outcome.candidates.len();
                        let stale_note = if outcome.stale_offline {
                            " [stale offline cache]"
                        } else if outcome.from_cache {
                            " [cached]"
                        } else {
                            ""
                        };
                        view.controller.release_candidates = outcome.candidates;
                        if count == 0 {
                            view.controller.status_banner = format!(
                                "MusicBrainz returned no matching releases{stale_note} — edit fields manually"
                            );
                        } else if count == 1 {
                            view.controller.select_release_candidate(0);
                            if !stale_note.is_empty() {
                                view.controller.status_banner.push_str(stale_note);
                            }
                        } else {
                            // FR-10: Never silently pick between ambiguous releases!
                            view.controller.status_banner = format!(
                                "Found {count} matching releases{stale_note} — select the exact pressing in the sidebar"
                            );
                        }
                    }
                    Err(MusicBrainzError::OfflineMode) => {
                        view.controller.status_banner =
                            "Offline mode active — no cached release found (zero network connections made)"
                                .into();
                    }
                    Err(e) => {
                        view.controller.status_banner =
                            format!("MusicBrainz lookup unavailable (manual editing remains usable): {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_search(&mut self, query: String, cx: &mut Context<Self>) {
        if self.controller.offline_mode {
            self.controller.status_banner =
                "Offline mode active — barcode/text search suppressed (enable Online in Setup)"
                    .into();
            cx.notify();
            return;
        }
        let Some(layout) = self
            .controller
            .active_snapshot
            .as_ref()
            .map(|s| s.layout.clone())
        else {
            self.controller.status_banner = "No disc loaded for metadata search".into();
            cx.notify();
            return;
        };

        self.controller.status_banner = format!("Searching MusicBrainz for \"{query}\"...");
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let rt = tokio::runtime::Runtime::new()
                        .map_err(|e| MusicBrainzError::Network(e.to_string()))?;
                    let client = MusicBrainzClient::new(DEFAULT_MB_BASE_URL, false)?;
                    let digits_only = !query.is_empty()
                        && query
                            .chars()
                            .all(|c| c.is_ascii_digit() || c == '-' || c == ' ');
                    if digits_only {
                        rt.block_on(client.lookup_by_barcode(&query, &layout))
                    } else {
                        rt.block_on(client.search_releases(&query, &layout))
                    }
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(outcome) => {
                        let count = outcome.candidates.len();
                        view.controller.release_candidates = outcome.candidates;
                        view.controller.status_banner = if count == 0 {
                            "No matching releases found for search query".into()
                        } else {
                            format!(
                                "Found {count} release(s) — select the exact pressing in the sidebar"
                            )
                        };
                    }
                    Err(e) => {
                        view.controller.status_banner =
                            format!("MusicBrainz search unavailable: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_cover_fetch(&mut self, cx: &mut Context<Self>) {
        if self.controller.offline_mode {
            self.controller.status_banner =
                "Offline mode active — cover art download suppressed".into();
            cx.notify();
            return;
        }
        let Some(mbid) = self
            .controller
            .metadata
            .as_ref()
            .and_then(|m| m.release_mbid.clone())
        else {
            self.controller.status_banner =
                "Select a MusicBrainz release first to fetch Cover Art Archive artwork".into();
            cx.notify();
            return;
        };

        self.controller.status_banner = format!("Fetching front cover for release {mbid}...");
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let rt = tokio::runtime::Runtime::new()
                        .map_err(|e| rcr_providers::CoverArtError::Network(e.to_string()))?;
                    let client = CoverArtClient::new(DEFAULT_CAA_BASE_URL, false, false)?;
                    rt.block_on(client.fetch_front_cover(&mbid))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(cover) => {
                        if let Some(ref mut meta) = view.controller.metadata {
                            view.controller.undo_stack.push(meta.clone());
                            view.controller.status_banner = format!(
                                "Front cover validated ({}, {}x{})",
                                cover.mime_type, cover.width, cover.height
                            );
                            meta.cover_art = Some(cover);
                        }
                    }
                    Err(e) => {
                        // FR-12: Missing or invalid artwork leaves audio and metadata completely unaffected.
                        view.controller.status_banner =
                            format!("Cover art unavailable (audio unaffected): {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_eject(&mut self, cx: &mut Context<Self>) {
        // PRD §3: Prevent app-initiated ejection while reading!
        if !self.controller.can_eject() {
            self.controller.status_banner =
                "Cannot eject drive while extraction is in progress".into();
            cx.notify();
            return;
        }
        let Ok(mut drive) = self.controller.open_active_drive() else {
            return;
        };
        self.controller.status_banner = format!("Ejecting {}...", self.controller.active_drive_id);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { drive.eject() })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(()) => {
                        view.controller.active_snapshot = None;
                        view.controller.track_rows.clear();
                        view.controller.status_banner = "Disc ejected".into();
                    }
                    Err(e) => {
                        view.controller.status_banner = format!("Eject failed: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_rip(&mut self, cx: &mut Context<Self>) {
        if self.controller.is_ripping {
            return;
        }
        let Ok(mut drive) = self.controller.open_active_drive() else {
            self.controller.status_banner =
                format!("Failed to open drive {}", self.controller.active_drive_id);
            cx.notify();
            return;
        };

        self.controller.is_ripping = true;
        self.controller.is_paused = false;
        self.controller
            .control
            .cancel
            .store(false, Ordering::SeqCst);
        self.controller.control.pause.store(false, Ordering::SeqCst);
        self.controller.active_phase_label = "Reading (background worker)".into();
        self.controller.album_progress_pct = 0;
        self.controller.status_banner = format!(
            "Extracting from {} in {:?} mode...",
            self.controller.active_drive_id, self.controller.mode
        );

        let req = self.controller.build_rip_request(false);
        let ctrl = self.controller.control.clone();
        let journal_path = self.controller.journal_path.clone();
        let (ev_tx, ev_rx) = mpsc::channel::<JobEvent>();
        cx.notify();

        // ADR-01: Dedicated background worker for optical I/O & encoding, streaming <= 10 Hz JobEvents to UI!
        cx.spawn(async move |this, cx| {
            let worker_handle = std::sync::Arc::new(std::sync::Mutex::new(None));
            let wh_clone = worker_handle.clone();
            cx.background_executor()
                .spawn(async move {
                    let res = (|| {
                        let journal = match journal_path.as_deref() {
                            Some(path) => Journal::open(path)?,
                            None => Journal::open_in_memory()?,
                        };
                        let svc = RipService::new(journal);
                        let mut cb = |ev: &JobEvent| {
                            let _ = ev_tx.send(ev.clone());
                        };
                        svc.run_rip(drive.as_mut(), &req, &ctrl, Some(&mut cb))
                    })();
                    *wh_clone.lock().unwrap() = Some(res);
                })
                .detach();

            let result_opt;
            loop {
                while let Ok(ev) = ev_rx.try_recv() {
                    let _ = this.update(cx, |view, cx| {
                        view.controller.apply_live_event(&ev);
                        cx.notify();
                    });
                }
                if let Some(res) = worker_handle.lock().unwrap().take() {
                    result_opt = Some(res);
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }

            while let Ok(ev) = ev_rx.try_recv() {
                let _ = this.update(cx, |view, cx| {
                    view.controller.apply_live_event(&ev);
                    cx.notify();
                });
            }

            if let Some(result) = result_opt {
                let _ = this.update(cx, |view, cx| {
                    match result {
                        Ok(outcome) => view.controller.finish_background_extraction(outcome),
                        Err(e) => {
                            view.controller.is_ripping = false;
                            view.controller.is_paused = false;
                            view.controller.active_phase_label = "Failed".into();
                            view.controller.status_banner = format!("Extraction failed: {e}");
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_first_run(
        &self,
        surface: u32,
        border: u32,
        accent: u32,
        muted: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let drive_summary = match &self.controller.active_profile {
            Some(p) => format!(
                "{} {} (FW {}, {:?}, bridge={}) | Offset: {:?} | Cache: {} | Qualified: {}",
                p.key.vendor,
                p.key.model,
                p.key.firmware,
                p.key.transport,
                p.key.usb_bridge.as_deref().unwrap_or("none"),
                p.offset.source(),
                p.caps.cache_policy.label(),
                p.qualified_for_secure()
            ),
            None => "No drive inspected yet".into(),
        };

        let mut panel = div()
            .id("scroll-first-run")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_xl().child("First-Run Setup & Drive Qualification"))
            .child(
                div()
                    .p_3()
                    .bg(rgb(surface))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id("edit-archive-root")
                            .child(format!(
                                "Archive Root: {} [edit]",
                                self.controller.archive_root.display()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::ArchiveRoot);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-portable-root")
                            .child(format!(
                                "Portable Root: {} [edit]",
                                self.controller
                                    .portable_root
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "(disabled)".into())
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::PortableRoot);
                                cx.notify();
                            })),
                    )
                    .child(format!(
                        "Network Mode: {}",
                        if self.controller.offline_mode {
                            "Offline (zero network connections)"
                        } else {
                            "Online lookups enabled (sends only Disc ID / TOC; never uploads audio or local paths)"
                        }
                    ))
                    .child(
                        div()
                            .text_color(rgb(muted))
                            .child("Privacy: No telemetry, no audio uploads, and no serial numbers or home paths in diagnostics."),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .bg(rgb(surface))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(format!("Detected Drive: {drive_summary}"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-first-run-probe")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child("Run Guided Read-Only Check")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let _ = this.controller.probe_active_drive();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-offset")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child("Declare Manual Offset")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::ManualOffset);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-offline")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child(if self.controller.offline_mode {
                                        "Enable Online Lookups"
                                    } else {
                                        "Stay Offline"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.offline_mode = !this.controller.offline_mode;
                                        this.controller.save_settings();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-clear-cache")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child("Clear Metadata Cache (Keep Audio)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let _ = this.controller.clear_metadata_cache_keep_audio();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-scale")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child(format!("UI Scale: {}%", self.controller.ui_scale_pct))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.cycle_ui_scale();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-continue")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(accent))
                                    .text_color(rgb(0xFFFFFF))
                                    .child("Proceed to Disc Workspace")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.network_disclosure_acknowledged = true;
                                        this.controller.screen = AppScreen::Workspace;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );

        if let Some((target, ref buf)) = self.controller.active_edit {
            panel = panel.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(accent))
                    .text_color(rgb(0xFFFFFF))
                    .child(format!(
                        "Editing {:?}: \"{buf}_\" (Enter=save, Esc=cancel)",
                        target
                    )),
            );
        }

        for note in &self.controller.last_probe_notes {
            panel = panel.child(div().text_color(rgb(muted)).child(format!("  • {note}")));
        }

        panel
    }

    fn render_review(
        &self,
        surface: u32,
        border: u32,
        accent: u32,
        muted: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let affected = self.controller.affected_tracks_for_retry();
        let mut panel = div()
            .id("scroll-review")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_xl().child("Extraction Review & Verification"))
            .child(
                div()
                    .p_3()
                    .bg(rgb(surface))
                    .border_1()
                    .border_color(rgb(border))
                    .child(self.controller.status_banner.clone()),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-review-retry")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if affected.is_empty() { surface } else { accent }))
                            .border_1()
                            .border_color(rgb(border))
                            .child(format!("Retry Affected Tracks ({})", affected.len()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.select_only_affected_tracks();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-reverify")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Verify Saved Files Offline")
                            .on_click(cx.listener(|this, _, _, cx| {
                                match this.controller.reverify_last_archive() {
                                    Ok(rec) => {
                                        this.controller.status_banner = format!(
                                            "Offline reverification: all_passed={} ({} file(s) checked)",
                                            rec.all_passed,
                                            rec.entries.len()
                                        );
                                    }
                                    Err(e) => {
                                        this.controller.status_banner =
                                            format!("Reverification unavailable: {e}");
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-diag")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Save Sanitized Diagnostic Report")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.last_diagnostics_preview =
                                    this.controller.export_last_diagnostics();
                                match this.controller.save_sanitized_diagnostics() {
                                    Ok(p) => {
                                        this.controller.status_banner =
                                            format!("Saved sanitized report to {}", p.display());
                                    }
                                    Err(e) => {
                                        this.controller.status_banner =
                                            format!("Diagnostic preview ready (not saved: {e})");
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-portable")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Re-encode Portable MP3 (V0)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                match this
                                    .controller
                                    .reencode_last_archive_to_portable(rcr_audio::Mp3Preset::V0)
                                {
                                    Ok(files) => {
                                        this.controller.status_banner = format!(
                                            "Created {} portable MP3 file(s) from verified lossless archive (zero disc reads)",
                                            files.len()
                                        );
                                    }
                                    Err(e) => {
                                        this.controller.status_banner = format!(
                                            "Portable MP3 unavailable (lossless archive intact): {e}"
                                        );
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-advice")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Run Listening Advice")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Err(e) =
                                    this.controller.analyze_last_archive_listening_advice()
                                {
                                    this.controller.status_banner =
                                        format!("Listening advice unavailable: {e}");
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-replaygain")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Compute ReplayGain 2.0")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Err(e) = this.controller.compute_last_archive_replaygain() {
                                    this.controller.status_banner =
                                        format!("ReplayGain unavailable: {e}");
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-image")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Export Single-Image FLAC+CUE")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Err(e) = this.controller.build_last_archive_single_image() {
                                    this.controller.status_banner =
                                        format!("Single-image export unavailable: {e}");
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-open-folder")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Open Archive Folder")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(ref out) = this.controller.last_outcome {
                                    let _ = open_folder_in_os(&out.archive_dir);
                                    this.controller.status_banner =
                                        format!("Opened {}", out.archive_dir.display());
                                    cx.notify();
                                }
                            })),
                    ),
            );

        if let Some(counts) = self.controller.review_result_counts() {
            panel = panel.child(
                div()
                    .p_3()
                    .bg(rgb(surface))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child("Result Counts (Separate Extraction / Reference / File Check):")
                    .child(format!(
                        "  Extraction — Secure locally: {} | Recovered locally: {} | Repeated, unconfirmed: {} | Burst: {} | Unresolved/interrupted: {}",
                        counts.secure_local,
                        counts.recovered_local,
                        counts.repeated_unconfirmed,
                        counts.burst,
                        counts.unresolved_or_interrupted
                    ))
                    .child(format!(
                        "  Reference — Match: {} | Mismatch: {} | Not checked/other: {}   ||   File Check — Checked: {} | Failed: {}",
                        counts.reference_match,
                        counts.reference_mismatch,
                        counts.reference_not_checked,
                        counts.file_checked,
                        counts.file_failed
                    )),
            );
        }

        let explanations = self.controller.review_actionable_explanations();
        if !explanations.is_empty() {
            let mut exp_box = div()
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_1()
                .child("Actionable Track Explanations:");
            for line in explanations {
                exp_box = exp_box.child(format!("  • {line}"));
            }
            panel = panel.child(exp_box);
        }

        if !self.controller.last_listening_advice.is_empty() {
            let mut adv_box = div()
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_1()
                .child("Listening Advice (advisory only — mastering defects can exist on a perfect rip):");
            for (tn, rep) in &self.controller.last_listening_advice {
                adv_box = adv_box.child(format!(
                    "  Track {:02} — Peak: {} | Clipped runs: {} | Clicks: {} | Dropouts: {}",
                    tn.get(),
                    rep.peak_percent,
                    rep.clipped_runs.len(),
                    rep.click_events.len(),
                    rep.dropout_runs.len()
                ));
            }
            panel = panel.child(adv_box);
        }

        if let Some(ref rg) = self.controller.last_replaygain_summary {
            panel = panel.child(
                div()
                    .p_3()
                    .bg(rgb(surface))
                    .border_1()
                    .border_color(rgb(border))
                    .child(rg.clone()),
            );
        }

        if let Some(ref rev) = self.controller.last_reverification {
            let mut rev_box = div()
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_1()
                .child(format!(
                    "Latest Reverification ({}) — all_passed={}",
                    rev.checked_utc.to_rfc3339(),
                    rev.all_passed
                ));
            for e in &rev.entries {
                rev_box = rev_box.child(format!(
                    "  Track {:02} {} => {:?} ({})",
                    e.track_number.get(),
                    e.relative_path,
                    e.status,
                    e.detail
                ));
            }
            panel = panel.child(rev_box);
        }

        if let Some(ref diag) = self.controller.last_diagnostics_preview {
            panel = panel.child(
                div()
                    .p_3()
                    .bg(rgb(surface))
                    .border_1()
                    .border_color(rgb(border))
                    .text_color(rgb(muted))
                    .child(diag.lines().take(18).collect::<Vec<_>>().join("\n")),
            );
        }

        panel
    }

    fn render_history(
        &self,
        surface: u32,
        border: u32,
        muted: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut panel = div()
            .id("scroll-history")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xl().child("Session History"))
                    .child(
                        div()
                            .id("btn-clear-history")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Clear History (Keep Audio)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let _ = this.controller.clear_history_keep_audio();
                                cx.notify();
                            })),
                    ),
            );

        if self.controller.history.is_empty() {
            panel = panel.child(
                div()
                    .text_color(rgb(muted))
                    .child("No rip sessions recorded yet."),
            );
        } else {
            for job in &self.controller.history {
                panel = panel.child(
                    div()
                        .p_2()
                        .bg(rgb(surface))
                        .border_1()
                        .border_color(rgb(border))
                        .child(format!(
                            "{} | {} | {:?} | {:?} | complete={} | {}",
                            job.created_utc.to_rfc3339(),
                            job.drive_id,
                            job.mode,
                            job.phase,
                            job.complete,
                            job.archive_dir
                        )),
                );
            }
        }

        panel
    }
}

impl Focusable for RustyCdRipperView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RustyCdRipperView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (bg, surface, border, fg, accent, muted) = self.palette();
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
                    .gap_2()
                    .child(div().text_lg().child("Rusty CD Ripper"))
                    .child(
                        div()
                            .id("btn-drive-cycle")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(format!("Drive: {}", self.controller.active_drive_id))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cycle_drive();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-refresh")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.refresh_drives();
                                let _ = this.controller.load_active_drive();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-eject")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(if self.controller.can_eject() {
                                "Eject"
                            } else {
                                "Eject (Locked)"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_eject(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-lookup")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Lookup")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_lookup(cx);
                            })),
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
                            .id("btn-setup")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child("Setup")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::FirstRun;
                                cx.notify();
                            })),
                    )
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
                                ThemeMode::Dark => "Light",
                                ThemeMode::Light => "Dark",
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.toggle_theme();
                                cx.notify();
                            })),
                    )
                    .child(if self.controller.is_ripping {
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-pause")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child(if self.controller.is_paused {
                                        "Resume"
                                    } else {
                                        "Pause"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.toggle_pause();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0xB91C1C))
                                    .text_color(rgb(0xFFFFFF))
                                    .child("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.request_cancel();
                                        cx.notify();
                                    })),
                            )
                    } else {
                        div().child(
                            div()
                                .id("btn-rip")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(accent))
                                .text_color(rgb(0xFFFFFF))
                                .child(match self.controller.mode {
                                    ExtractionMode::Secure => "Rip (Secure)",
                                    ExtractionMode::TestAndCopy => "Rip (Test & Copy)",
                                    ExtractionMode::Burst => "Rip (Burst)",
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.start_background_rip(cx);
                                })),
                        )
                    }),
            );

        let body = match self.controller.screen {
            AppScreen::FirstRun => div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.render_first_run(surface, border, accent, muted, cx)),
            AppScreen::Review => div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.render_review(surface, border, accent, muted, cx)),
            AppScreen::History => div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.render_history(surface, border, muted, cx)),
            AppScreen::Workspace => {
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
                let formats_label: String = self
                    .controller
                    .targets
                    .iter()
                    .map(|c| c.name().to_uppercase())
                    .collect::<Vec<_>>()
                    .join(" + ");

                let cover_label = self
                    .controller
                    .metadata
                    .as_ref()
                    .and_then(|m| m.cover_art.as_ref())
                    .map(|c| format!("Cover: {} ({}x{})", c.mime_type, c.width, c.height))
                    .unwrap_or_else(|| "Cover: none".into());
                let edit_banner = self.controller.active_edit.as_ref().map(|(t, buf)| {
                    format!("Editing {:?}: \"{buf}_\" (Enter=save, Esc=cancel)", t)
                });
                let preview_first = self
                    .controller
                    .output_preview_paths()
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "(no tracks selected)".into());

                let album_date = self
                    .controller
                    .metadata
                    .as_ref()
                    .map(|m| m.release_date.value.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(none)".into());
                let album_genre = self
                    .controller
                    .metadata
                    .as_ref()
                    .map(|m| m.genre.value.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(none)".into());
                let is_compilation = self
                    .controller
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m.is_compilation);
                let cover_image = self
                    .controller
                    .metadata
                    .as_ref()
                    .and_then(|m| m.cover_art.as_ref())
                    .and_then(|c| {
                        let fmt = match c.mime_type.as_str() {
                            "image/png" => ImageFormat::Png,
                            "image/jpeg" => ImageFormat::Jpeg,
                            "image/webp" => ImageFormat::Webp,
                            _ => return None,
                        };
                        Some(std::sync::Arc::new(Image::from_bytes(fmt, c.data.clone())))
                    });

                let mut sidebar = div()
                    .id("scroll-sidebar")
                    .w(px(290.0))
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .bg(rgb(surface))
                    .border_r_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_base().child("Album & Extraction Settings"));

                if let Some(cover_img) = cover_image {
                    sidebar = sidebar.child(
                        div()
                            .w(px(120.0))
                            .h(px(120.0))
                            .border_1()
                            .border_color(rgb(border))
                            .child(img(cover_img).w(px(120.0)).h(px(120.0))),
                    );
                }

                sidebar = sidebar
                    .child(
                        div()
                            .id("edit-album-title")
                            .child(format!("Album: {album_title} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::AlbumTitle);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-album-artist")
                            .child(format!("Artist: {album_artist} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::AlbumArtist);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-album-date")
                            .child(format!("Date: {album_date} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::ReleaseDate);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-album-genre")
                            .child(format!("Genre: {album_genre} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.begin_inline_edit(InlineEditTarget::Genre);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-toggle-compilation")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child(if is_compilation {
                                        "Compilation: Yes"
                                    } else {
                                        "Compilation: No"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.toggle_compilation();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-search-mb")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child("Search MB")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::SearchQuery);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-read-cdtext")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child("CD-Text")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.read_cdtext_from_active_drive();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(rgb(muted)).child(cover_label))
                            .child(
                                div()
                                    .id("btn-fetch-cover")
                                    .px_1()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .rounded_sm()
                                    .child("Fetch")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_background_cover_fetch(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-local-cover")
                                    .px_1()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .rounded_sm()
                                    .child("Local")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::LocalCoverPath);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-rm-cover")
                                    .px_1()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .rounded_sm()
                                    .child("Clear")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.remove_cover_art();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_color(rgb(muted)).child(format!(
                        "Archive: {}",
                        self.controller.archive_root.display()
                    )))
                    .child(
                        div()
                            .id("edit-naming-template")
                            .child(format!(
                                "Template: {} [edit]",
                                self.controller.naming.track_file_template
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::NamingTemplate);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_color(rgb(muted))
                            .child(format!("Preview: {preview_first}")),
                    )
                    .child(
                        div()
                            .id("btn-mode")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(format!(
                                "Mode: {:?} (click to switch)",
                                self.controller.mode
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cycle_mode();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-format")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(border))
                            .child(format!("Format: {formats_label} (click to switch)"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cycle_lossless_format();
                                cx.notify();
                            })),
                    )
                    .child(div().child(format!(
                        "Phase: {} ({}%)",
                        self.controller.active_phase_label, self.controller.album_progress_pct
                    )))
                    .child(
                        div()
                            .text_color(rgb(muted))
                            .child(self.controller.timing_summary_label()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-undo")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child(format!("Undo ({})", self.controller.undo_stack.len()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.undo_metadata_edit();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-discard")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(border))
                                    .child(if self.controller.pending_discard_confirmation {
                                        "Confirm Discard?"
                                    } else {
                                        "Discard Edits"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let confirmed =
                                            this.controller.pending_discard_confirmation;
                                        this.controller.request_discard_edits(confirmed);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_color(rgb(muted)).child(
                        "Keys: ↑/↓ focus, Space select, Enter expand, Cmd+R rip, Cmd+Z undo",
                    ));

                if let Some(banner) = edit_banner {
                    sidebar = sidebar.child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(rgb(accent))
                            .text_color(rgb(0xFFFFFF))
                            .child(banner),
                    );
                }

                // FR-10: Release candidate picker when multiple pressings match (never silently chooses!)
                if !self.controller.release_candidates.is_empty() {
                    let mut picker = div()
                        .p_2()
                        .border_1()
                        .border_color(rgb(border))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(format!(
                            "Matching Releases ({}) — choose pressing:",
                            self.controller.release_candidates.len()
                        ));
                    for (ci, cand) in self.controller.release_candidates.iter().enumerate() {
                        let label = format!(
                            "[{}] {} ({}, {}, cat={})",
                            ci + 1,
                            cand.title,
                            cand.country.as_deref().unwrap_or("?"),
                            cand.date.as_deref().unwrap_or("?"),
                            cand.catalog_number.as_deref().unwrap_or("n/a")
                        );
                        picker = picker.child(
                            div()
                                .id(("release-cand", ci))
                                .px_1()
                                .border_1()
                                .border_color(rgb(border))
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.controller.select_release_candidate(ci);
                                    cx.notify();
                                })),
                        );
                    }
                    sidebar = sidebar.child(picker);
                }

                // Central track table with SEPARATE Extraction, Reference, and File Check columns (PRD §5)
                let mut table = div()
                    .id("scroll-tracks")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                    div()
                        .flex()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .bg(rgb(surface))
                        .border_1()
                        .border_color(rgb(border))
                        .child(
                            "# | Title | Artist | Duration | Progress | Attempts | Extraction | Reference | File Check",
                        ),
                );

                for (idx, row) in self.controller.track_rows.iter().enumerate() {
                    let is_focused = idx == self.controller.focused_row;
                    let sel_mark = if row.selected { "[x]" } else { "[ ]" };
                    let line = format!(
                        "{sel_mark} {:02} | {} | {} | {} | {}% | {} | {} | {} | {}",
                        row.number.get(),
                        row.title,
                        row.artist,
                        row.duration_label,
                        row.progress_pct,
                        row.attempts,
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
                        .border_color(rgb(if is_focused { accent } else { border }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(div().id(("track-sel", idx)).child(line).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.controller.focused_row = idx;
                                        this.controller.toggle_row_expanded(idx);
                                        cx.notify();
                                    }),
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .id(("track-toggle", idx))
                                                .px_1()
                                                .border_1()
                                                .border_color(rgb(border))
                                                .child(if row.selected {
                                                    "Deselect"
                                                } else {
                                                    "Select"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.toggle_track_selection(idx);
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(("track-edit", idx))
                                                .px_1()
                                                .border_1()
                                                .border_color(rgb(border))
                                                .child("Edit")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.begin_inline_edit(
                                                        InlineEditTarget::TrackTitle(idx),
                                                    );
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        );

                    if row.expanded {
                        let timeline = row.compact_timeline_symbols();
                        let timeline_color = if !row.unresolved_ranges.is_empty() {
                            0xDC2626
                        } else if !row.recovered_ranges.is_empty() {
                            0xD97706
                        } else {
                            0x16A34A
                        };
                        row_el = row_el.child(
                            div()
                                .text_color(rgb(timeline_color))
                                .child(format!("  Timeline: {timeline}")),
                        );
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

                div().flex_1().min_h_0().flex().child(sidebar).child(table)
            }
        };

        let footer = div()
            .px_4()
            .py_2()
            .bg(rgb(surface))
            .border_t_1()
            .border_color(rgb(border))
            .child(self.controller.status_banner.clone());

        let scaled_font_px = 14.0 * (self.controller.ui_scale_pct as f32) / 100.0;
        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .text_size(px(scaled_font_px))
            .flex()
            .flex_col()
            .bg(rgb(bg))
            .text_color(rgb(fg))
            .child(top_bar)
            .child(body)
            .child(footer)
    }
}

fn open_folder_in_os(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(path).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(path).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer").arg(path).spawn()?;
    }
    Ok(())
}
