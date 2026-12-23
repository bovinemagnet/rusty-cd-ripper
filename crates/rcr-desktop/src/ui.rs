use crate::archive_export::ArchiveExportState;
use crate::controller::{AppScreen, DesktopController, InlineEditTarget, ThemeMode};
use gpui::{
    AnyElement, App, Context, Div, FocusHandle, Focusable, Image, ImageFormat, Interactivity,
    KeyDownEvent, Role, ScrollHandle, SharedString, Stateful, StyleRefinement, Subscription,
    Window, canvas, div, img, point, prelude::*, px, rgb, text,
};
use rcr_app::{Journal, RipService};
use rcr_core::{Drive, ExtractionMode, JobEvent};
use rcr_providers::{
    CoverArtClient, DEFAULT_CAA_BASE_URL, DEFAULT_MB_BASE_URL, MusicBrainzClient, MusicBrainzError,
    ProviderCache,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

/// Button text that is also its accessible name, so the two cannot drift apart (PRD §7).
trait ButtonText: Sized {
    fn tab_stop_button(self) -> TabStop;

    fn button_text(self, text: impl Into<SharedString>) -> TabStop {
        let text = text.into();
        self.tab_stop_button()
            .role(Role::Button)
            .aria_label(text.clone())
            .child(text)
    }
}

impl ButtonText for Stateful<Div> {
    fn tab_stop_button(self) -> TabStop {
        TabStop { button: self }
    }
}

/// A button that Tab can reach and that scrolls into view when it gains the focus.
#[derive(IntoElement)]
struct TabStop {
    button: Stateful<Div>,
}

impl RenderOnce for TabStop {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = self.button.interactivity().element_id.clone();
        let state = window.use_keyed_state(id.expect("buttons have ids"), cx, |_, cx| {
            (
                cx.focus_handle().tab_index(0).tab_stop(true),
                Rc::new(Cell::new(false)),
            )
        });
        let (focus, was_focused) = state.read(cx).clone();
        let is_focused = focus.is_focused(window);
        // Only when the focus arrives, so the mouse wheel can still scroll away from it.
        let gained_focus = !was_focused.replace(is_focused) && is_focused;
        // The colours contrast with both themes, and no size changes, so nothing moves.
        self.button
            .track_focus(&focus)
            .focus_visible(|style| style.bg(rgb(0xB45309)).text_color(rgb(0xFFFFFF)))
            .when(is_focused, |button| {
                button.debug_selector(|| "focused-button".into())
            })
            .when(gained_focus, |button| button.child(scroll_into_view()))
    }
}

/// Added to an element for one frame, asks the pane around it to bring it into view.
fn scroll_into_view() -> impl IntoElement {
    canvas(
        |bounds, window, _| window.request_autoscroll(bounds),
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// A vertically scrolling pane that answers [`scroll_into_view`].
fn scroll_pane(id: &'static str, window: &mut Window, cx: &mut App) -> Stateful<Div> {
    let scroll = window
        .use_keyed_state(id, cx, |_, _| ScrollHandle::new())
        .read(cx)
        .clone();
    let handle = scroll.clone();
    div()
        .on_children_prepainted(move |_, window, cx| {
            let Some(item) = window.take_autoscroll() else {
                return;
            };
            let pane = scroll.bounds();
            let margin = px(8.0);
            let shift = if item.top() < pane.top() || item.size.height > pane.size.height {
                pane.top() + margin - item.top()
            } else if item.bottom() > pane.bottom() {
                pane.bottom() - margin - item.bottom()
            } else {
                return;
            };
            // The pane limits the offset to its content when it is next drawn.
            scroll.set_offset(scroll.offset() + point(px(0.0), shift));
            window.defer(cx, |window, _| window.refresh());
        })
        .id(id)
        .debug_selector(|| id.into())
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&handle)
}

impl Styled for TabStop {
    fn style(&mut self) -> &mut StyleRefinement {
        self.button.style()
    }
}

impl InteractiveElement for TabStop {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.button.interactivity()
    }
}

impl StatefulInteractiveElement for TabStop {}

impl ParentElement for TabStop {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.button.extend(elements);
    }
}

/// Main GPUI desktop view for Rusty CD Ripper (PRD §3, ADR-01).
/// Performs all optical I/O and encoding on a background executor so the GPUI thread never blocks.
pub struct RustyCdRipperView {
    pub controller: DesktopController,
    focus_handle: FocusHandle,
    focus_lost: Option<Subscription>,
    reveal_active_row: bool,
}

impl RustyCdRipperView {
    pub fn new(controller: DesktopController, cx: &mut Context<Self>) -> Self {
        Self {
            controller,
            focus_handle: cx.focus_handle(),
            focus_lost: None,
            reveal_active_row: false,
        }
    }

    fn palette(&self) -> (u32, u32, u32, u32, u32, u32, u32) {
        match self.controller.theme {
            // (bg, surface, button_bg, border, fg, accent, muted)
            ThemeMode::Dark => (
                0x12151B, 0x1B202A, 0x252D3B, 0x364152, 0xEDF2F7, 0x3B82F6, 0x94A3B8,
            ),
            ThemeMode::Light => (
                0xF5F7FA, 0xFFFFFF, 0xE8EEF6, 0xCBD5E1, 0x0F172A, 0x2563EB, 0x475569,
            ),
        }
    }

    /// When inline-editing a metadata field, route typing, paste, and clear to the edit buffer
    /// before the focused button can treat Enter or Space as a click.
    fn capture_edit_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.active_edit.is_some() {
            if ev.keystroke.key != "tab" {
                cx.stop_propagation();
            }
            match ev.keystroke.key.as_str() {
                // Tab saves too, then carries on to move the focus.
                "enter" | "tab" => {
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
                "backspace"
                    if ev.keystroke.modifiers.platform || ev.keystroke.modifiers.control =>
                {
                    if let Some((_, ref mut buf)) = self.controller.active_edit {
                        buf.clear();
                    }
                    cx.notify();
                }
                "u" if ev.keystroke.modifiers.control => {
                    if let Some((_, ref mut buf)) = self.controller.active_edit {
                        buf.clear();
                    }
                    cx.notify();
                }
                "v" if ev.keystroke.modifiers.platform || ev.keystroke.modifiers.control => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(text) = item.text()
                    {
                        let single_line = text.replace(['\r', '\n'], " ");
                        self.controller.push_edit_text(&single_line);
                        cx.notify();
                    }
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
        }
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A focused button handles its own Enter and Space.
        let on_track_table = self.focus_handle.is_focused(window);
        match ev.keystroke.key.as_str() {
            "up" => {
                window.focus(&self.focus_handle, cx);
                self.controller.move_focus_up();
                self.reveal_active_row = true;
                cx.notify();
            }
            "down" => {
                window.focus(&self.focus_handle, cx);
                self.controller.move_focus_down();
                self.reveal_active_row = true;
                cx.notify();
            }
            "space" if on_track_table => {
                self.controller.toggle_focused_selection();
                cx.notify();
            }
            "enter" if on_track_table => {
                if self.controller.screen == AppScreen::FirstRun {
                    let online = !self.controller.offline_mode;
                    self.controller.acknowledge_first_run(online);
                } else {
                    self.controller.toggle_focused_expanded();
                    self.reveal_active_row = true;
                }
                cx.notify();
            }
            "escape" => {
                if self.controller.drive_in_use() || self.controller.is_exporting() {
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
            "1" => {
                self.controller.screen = AppScreen::FirstRun;
                cx.notify();
            }
            "2" => {
                self.controller.screen = AppScreen::Workspace;
                cx.notify();
            }
            "3" => {
                self.controller.screen = AppScreen::Review;
                cx.notify();
            }
            "4" => {
                self.controller.screen = AppScreen::History;
                cx.notify();
            }
            "m" if !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.control => {
                self.controller.cycle_mode();
                cx.notify();
            }
            "f" if !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.control => {
                self.controller.cycle_lossless_format();
                cx.notify();
            }
            "p" if !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.control => {
                self.controller.cycle_portable_mp3_target();
                cx.notify();
            }
            "d" if !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.control => {
                self.start_background_cycle_drive(cx);
            }
            "e" if !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.control => {
                if self.controller.screen == AppScreen::Workspace
                    && !self.controller.track_rows.is_empty()
                {
                    let idx = self.controller.focused_row;
                    self.controller
                        .begin_inline_edit(InlineEditTarget::TrackTitle(idx));
                    cx.notify();
                }
            }
            "a" if !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.control => {
                if self.controller.screen == AppScreen::Workspace
                    && !self.controller.track_rows.is_empty()
                {
                    let idx = self.controller.focused_row;
                    self.controller
                        .begin_inline_edit(InlineEditTarget::TrackArtist(idx));
                    cx.notify();
                }
            }
            "tab" if ev.keystroke.modifiers.control => {
                self.controller.cycle_screen();
                cx.notify();
            }
            "tab" if ev.keystroke.modifiers.shift => window.focus_prev(cx),
            "tab" => window.focus_next(cx),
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
                                "MusicBrainz returned no matching releases{stale_note} — edit fields manually or try Search MB"
                            );
                        } else if count == 1 {
                            view.controller.screen = AppScreen::Workspace;
                            view.controller.select_release_candidate(0);
                            if !stale_note.is_empty() {
                                view.controller.status_banner.push_str(stale_note);
                            }
                            if !view.controller.offline_mode
                                && let Some(mbid) = view
                                    .controller
                                    .metadata
                                    .as_ref()
                                    .and_then(|m| m.release_mbid.clone())
                            {
                                view.start_background_enrich_release(mbid, cx);
                            }
                        } else {
                            // FR-10: Never silently pick between ambiguous releases!
                            view.controller.screen = AppScreen::Workspace;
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

    fn start_background_enrich_release(&mut self, release_mbid: String, cx: &mut Context<Self>) {
        if self.controller.offline_mode {
            return;
        }
        let Some(layout) = self
            .controller
            .active_snapshot
            .as_ref()
            .map(|s| s.layout.clone())
        else {
            return;
        };
        let cache_path = self.controller.cache_path.clone();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let rt = tokio::runtime::Runtime::new()
                        .map_err(|e| MusicBrainzError::Network(e.to_string()))?;
                    let cache = cache_path.as_deref().and_then(|p| ProviderCache::open(p).ok());
                    let client = MusicBrainzClient::new(DEFAULT_MB_BASE_URL, false)?;
                    rt.block_on(client.lookup_release_by_mbid(
                        &release_mbid,
                        &layout,
                        cache.as_ref(),
                    ))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                if let Ok(Some(enriched)) = res {
                    let still_selected = view
                        .controller
                        .metadata
                        .as_ref()
                        .and_then(|m| m.release_mbid.as_deref())
                        == Some(enriched.release_mbid.as_str());
                    if still_selected {
                        view.controller.preview_release_candidate(&enriched);
                        view.controller.status_banner = format!(
                            "Enriched release \"{}\" ({}, {}) with MusicBrainz composer/ISRC credits",
                            enriched.title,
                            enriched.country.as_deref().unwrap_or("?"),
                            enriched.date.as_deref().unwrap_or("?")
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn start_background_search(&mut self, query: String, cx: &mut Context<Self>) {
        let offline = self.controller.offline_mode;
        let cache_path = self.controller.cache_path.clone();
        if offline && cache_path.is_none() {
            self.controller.status_banner =
                "Offline mode active — barcode/text search suppressed (enable Online to search MusicBrainz)"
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

        self.controller.status_banner = if offline {
            format!("Checking local cache for \"{query}\" (offline)...")
        } else {
            format!("Searching MusicBrainz for \"{query}\"...")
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
                    let digits_only = !query.is_empty()
                        && query
                            .chars()
                            .all(|c| c.is_ascii_digit() || c == '-' || c == ' ');
                    if digits_only {
                        rt.block_on(client.lookup_by_barcode_cached(&query, &layout, cache.as_ref()))
                    } else {
                        rt.block_on(client.search_releases_cached(&query, &layout, cache.as_ref()))
                    }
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
                                "No matching releases found for search query{stale_note}"
                            );
                        } else {
                            view.controller.screen = AppScreen::Workspace;
                            view.controller.status_banner = format!(
                                "Found {count} release(s){stale_note} — select the exact pressing in the sidebar"
                            );
                        }
                    }
                    Err(MusicBrainzError::OfflineMode) => {
                        view.controller.status_banner =
                            "Offline mode active — no cached search results found (zero network calls)"
                                .into();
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
                        view.controller.persist_metadata();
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
                "Cannot eject drive while extraction or a drive test is in progress".into();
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
        if !self.controller.can_rip() {
            if self.controller.is_testing_drive() {
                self.controller.status_banner =
                    "Wait for the drive test to finish, or cancel it, before ripping".into();
                cx.notify();
            } else if !self.controller.is_ripping && !self.controller.is_exporting() {
                self.controller.status_banner = "Select at least one track to rip".into();
                cx.notify();
            }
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
        let shared_locks = self.controller.drive_locks();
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
                        let svc = RipService::with_locks(journal, shared_locks);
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
                            view.controller.active_phase_label =
                                if matches!(e, rcr_app::AppError::Cancelled) {
                                    "Cancelled"
                                } else {
                                    "Failed"
                                }
                                .into();
                            view.controller.refresh_history();
                            view.controller.status_banner = format!("Extraction failed: {e}");
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_background_probe(&mut self, cx: &mut Context<Self>) {
        if self.controller.drive_in_use() {
            return;
        }
        let drv = match self.controller.open_active_drive() {
            Ok(d) => d,
            Err(e) => {
                self.controller.status_banner = format!("Drive open failed: {e}");
                cx.notify();
                return;
            }
        };
        self.controller.status_banner = format!(
            "Running guided read-only probe on {} (background)...",
            self.controller.active_drive_id
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let mut d = drv;
                    rcr_drive::run_readonly_drive_probe(d.as_mut())
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(report) => view.controller.apply_probe_report(report),
                    Err(e) => {
                        view.controller.status_banner = format!("Drive probe failed: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_drive_test(&mut self, cx: &mut Context<Self>) {
        let started = self.controller.begin_drive_test();
        cx.notify();
        let Some((mut drive, control)) = started else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { rcr_drive::qualify_drive_behaviour(drive.as_mut(), &control) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.controller.finish_drive_test(result);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_refresh_drives(&mut self, cx: &mut Context<Self>) {
        if self.controller.drive_in_use() {
            return;
        }
        let current_id = self.controller.active_drive_id.clone();
        self.controller.status_banner = "Refreshing optical drives (background)...".into();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let system = rcr_drive::discover_system_drives();
                    let chosen_id = if system.iter().any(|d| d.id == current_id) {
                        current_id
                    } else {
                        system
                            .first()
                            .map(|d| d.id.clone())
                            .unwrap_or_else(|| "sim:golden".into())
                    };
                    let inspect_res =
                        if let Some(sys) = system.iter().find(|d| d.id == chosen_id).cloned() {
                            rcr_drive::open_system_drive(sys).and_then(|mut d| {
                                let prof = d.profile();
                                let snap = d.inspect()?;
                                Ok((d.id().to_string(), prof, snap))
                            })
                        } else {
                            let mut sim = rcr_drive::SimulatedDrive::from_fixture(
                                chosen_id.clone(),
                                rcr_drive::FixtureConfig::default(),
                            );
                            let prof = sim.profile();
                            sim.inspect().map(|s| (sim.id().to_string(), prof, s))
                        };
                    (system, chosen_id, inspect_res)
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                let (system, chosen_id, inspect_res) = res;
                view.controller.apply_refreshed_drives(system);
                view.controller.active_drive_id = chosen_id;
                match inspect_res {
                    Ok((id, prof, snap)) => {
                        if let Err(e) = view.controller.apply_loaded_snapshot(id, prof, snap) {
                            view.controller.status_banner = format!("Drive inspect failed: {e}");
                        }
                    }
                    Err(e) => {
                        view.controller.status_banner =
                            format!("Drive {}: {e}", view.controller.active_drive_id);
                        if matches!(e, rcr_core::DriveError::NoMedia) {
                            view.controller.active_snapshot = None;
                            view.controller.track_rows.clear();
                            view.controller.metadata = None;
                            view.controller.baseline_metadata = None;
                            view.controller.release_candidates.clear();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_cycle_drive(&mut self, cx: &mut Context<Self>) {
        if self.controller.available_drives.is_empty() || self.controller.drive_in_use() {
            return;
        }
        let idx = self
            .controller
            .available_drives
            .iter()
            .position(|d| d == &self.controller.active_drive_id)
            .unwrap_or(0);
        let next_id = self.controller.available_drives
            [(idx + 1) % self.controller.available_drives.len()]
        .clone();
        self.controller.active_drive_id = next_id.clone();
        let sys_opt = self
            .controller
            .discovered_system_drives
            .iter()
            .find(|d| d.id == next_id)
            .cloned();
        self.controller.status_banner = format!("Inspecting {next_id} (background)...");
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    if let Some(sys) = sys_opt {
                        rcr_drive::open_system_drive(sys).and_then(|mut d| {
                            let prof = d.profile();
                            let snap = d.inspect()?;
                            Ok((d.id().to_string(), prof, snap))
                        })
                    } else {
                        let mut sim = rcr_drive::SimulatedDrive::from_fixture(
                            next_id,
                            rcr_drive::FixtureConfig::default(),
                        );
                        let prof = sim.profile();
                        sim.inspect().map(|s| (sim.id().to_string(), prof, s))
                    }
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok((id, prof, snap)) => {
                        if let Err(e) = view.controller.apply_loaded_snapshot(id, prof, snap) {
                            view.controller.status_banner = format!("Drive inspect failed: {e}");
                        }
                    }
                    Err(e) => {
                        view.controller.status_banner =
                            format!("Drive {}: {e}", view.controller.active_drive_id);
                        if matches!(e, rcr_core::DriveError::NoMedia) {
                            view.controller.active_snapshot = None;
                            view.controller.track_rows.clear();
                            view.controller.metadata = None;
                            view.controller.baseline_metadata = None;
                            view.controller.release_candidates.clear();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_cdtext(&mut self, cx: &mut Context<Self>) {
        if self.controller.drive_in_use() {
            return;
        }
        let drv = match self.controller.open_active_drive() {
            Ok(d) => d,
            Err(e) => {
                self.controller.status_banner = format!("CD-Text unavailable: {e}");
                cx.notify();
                return;
            }
        };
        self.controller.status_banner = "Reading disc CD-Text (background)...".into();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let d = drv;
                    d.read_cdtext()
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Some(cdtext) => view.controller.apply_cdtext_preserving_locks(&cdtext),
                    None => {
                        view.controller.status_banner =
                            "No CD-Text data found on this disc or drive".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask for a new directory without creating it; the shared exporter owns all
    /// validation and publication.
    fn choose_archive_export_destination(
        &mut self,
        manifest_path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !self
            .controller
            .prepare_archive_export(manifest_path.clone())
        {
            return;
        }
        let album = manifest_path.parent().unwrap_or(std::path::Path::new("."));
        let parent = album.parent().unwrap_or(album);
        let name = format!(
            "{} - verified copy",
            album.file_name().unwrap_or_default().to_string_lossy()
        );
        let picker = cx.prompt_for_new_path(parent, Some(&name));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let selection = picker.await;
            let _ =
                this.update(cx, |view, cx| {
                    match selection {
                        Ok(Ok(Some(destination))) => {
                            view.start_background_archive_export(destination, cx)
                        }
                        Ok(Ok(None)) => view.controller.cancel_export_selection(),
                        Ok(Err(error)) => view.controller.finish_archive_export(Err(
                            rcr_app::ExportError::Invalid(format!("destination picker: {error}")),
                        )),
                        Err(_) => view.controller.cancel_export_selection(),
                    }
                    cx.notify();
                });
        })
        .detach();
    }

    fn start_background_archive_export(
        &mut self,
        destination: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.controller.begin_archive_export(destination) else {
            return;
        };
        self.run_background_output(
            job.control.clone(),
            move |report| job.run(|phase, path| report((phase, path.to_path_buf()))),
            |controller, (phase, path)| controller.apply_export_progress(phase, &path),
            |controller, result| controller.finish_archive_export(result),
            cx,
        );
    }

    /// Run disk/codec work off the UI thread, with one bounded progress slot and
    /// at most ten UI updates per second. Dropping the view requests cancellation
    /// and leaves the worker alive long enough to clean its staging directory.
    fn run_background_output<T: Send + Unpin + 'static, P: Send + 'static>(
        &mut self,
        control: rcr_drive::ExtractionControl,
        run: impl FnOnce(&mut dyn FnMut(P)) -> T + Send + 'static,
        apply: impl Fn(&mut DesktopController, P) + 'static,
        finish: impl FnOnce(&mut DesktopController, T) + 'static,
        cx: &mut Context<Self>,
    ) {
        let latest = std::sync::Arc::new(std::sync::Mutex::new(None));
        let worker_progress = latest.clone();
        let mut worker = cx.background_executor().spawn(async move {
            run(&mut |progress| {
                *worker_progress.lock().unwrap() = Some(progress);
            })
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            use std::future::Future;
            use std::pin::Pin;
            use std::task::Poll;
            let mut finish = Some(finish);
            loop {
                let mut tick = cx.background_executor().timer(Duration::from_millis(100));
                let result = std::future::poll_fn(|context| {
                    if let Poll::Ready(result) = Pin::new(&mut worker).poll(context) {
                        return Poll::Ready(Some(result));
                    }
                    if Pin::new(&mut tick).poll(context).is_ready() {
                        return Poll::Ready(None);
                    }
                    Poll::Pending
                })
                .await;
                let progress = latest.lock().unwrap().take();
                let finished = result.is_some();
                let updated = this.update(cx, |view, cx| {
                    if let Some(progress) = progress {
                        apply(&mut view.controller, progress);
                    }
                    if let Some(result) = result {
                        finish.take().unwrap()(&mut view.controller, result);
                    }
                    cx.notify();
                });
                if finished {
                    break;
                }
                if updated.is_err() {
                    control.cancel.store(true, Ordering::SeqCst);
                    let _ = worker.await;
                    break;
                }
            }
        })
        .detach();
    }

    fn start_background_reverify_manifest(
        &mut self,
        manifest_path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_exporting() {
            return;
        }
        let journal_path = self.controller.journal_path.clone();
        self.controller.status_banner = format!(
            "Verifying saved lossless files offline: {} (background)...",
            manifest_path.display()
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let journal = match journal_path.as_deref() {
                        Some(p) => Journal::open(p)?,
                        None => Journal::open_in_memory()?,
                    };
                    let svc = RipService::new(journal);
                    svc.verify_manifest_offline(&manifest_path, true)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(rec) => {
                        view.controller.status_banner = format!(
                            "Offline reverification: all_passed={} ({} file(s) checked)",
                            rec.all_passed,
                            rec.entries.len()
                        );
                        view.controller.last_reverification = Some(rec);
                    }
                    Err(e) => {
                        view.controller.status_banner = format!("Reverification unavailable: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_reencode_portable(&mut self, cx: &mut Context<Self>) {
        let Some(mp) = self
            .controller
            .last_outcome
            .as_ref()
            .and_then(|o| o.manifest_path.clone())
        else {
            self.controller.status_banner =
                "Portable MP3 unavailable: no published lossless manifest".into();
            cx.notify();
            return;
        };
        let preset = self.controller.portable_mp3_preset;
        let portable_root = self.controller.portable_root.clone().unwrap_or_else(|| {
            self.controller
                .archive_root
                .parent()
                .unwrap_or(&self.controller.archive_root)
                .join("Portable")
        });
        let meta = self.controller.metadata.clone();
        let journal_path = self.controller.journal_path.clone();
        self.controller.status_banner = format!(
            "Re-encoding portable MP3 ({}) from verified lossless archive (background)...",
            preset.label()
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let journal = match journal_path.as_deref() {
                        Some(p) => Journal::open(p)?,
                        None => Journal::open_in_memory()?,
                    };
                    let svc = RipService::new(journal);
                    svc.reencode_portable_from_manifest(&mp, preset, &portable_root, meta.as_ref())
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(files) => {
                        view.controller.status_banner = format!(
                            "Created {} portable MP3 ({}) file(s) from verified lossless archive (zero disc reads)",
                            files.len(),
                            preset.label()
                        );
                    }
                    Err(e) => {
                        view.controller.status_banner = format!(
                            "Portable MP3 unavailable (lossless archive intact): {e}"
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_listening_advice(&mut self, cx: &mut Context<Self>) {
        let Some(ref out) = self.controller.last_outcome else {
            self.controller.status_banner =
                "Listening advice unavailable: no completed archive".into();
            cx.notify();
            return;
        };
        let tracks: Vec<(rcr_core::TrackNumber, std::path::PathBuf)> = out
            .manifest
            .tracks
            .iter()
            .filter_map(|t| {
                let art = t.artifacts.first()?;
                let p = out.archive_dir.join(&art.relative_path);
                p.exists().then_some((t.number, p))
            })
            .collect();
        self.controller.status_banner =
            "Running non-destructive listening advice (background)...".into();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res: Result<Vec<(rcr_core::TrackNumber, rcr_audio::ListeningAdviceReport)>, rcr_audio::AudioError> = cx
                .background_executor()
                .spawn(async move {
                    let mut results = Vec::new();
                    for (tn, p) in tracks {
                        let report = rcr_audio::analyze_lossless_file_listening_advice(&p)?;
                        results.push((tn, report));
                    }
                    Ok(results)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(results) => {
                        view.controller.status_banner = format!(
                            "Listening advice complete for {} track(s) (advisory only; archive PCM unmodified)",
                            results.len()
                        );
                        view.controller.last_listening_advice = results;
                    }
                    Err(e) => {
                        view.controller.status_banner = format!("Listening advice unavailable: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_replaygain(&mut self, cx: &mut Context<Self>) {
        let Some(ref out) = self.controller.last_outcome else {
            self.controller.status_banner = "ReplayGain unavailable: no completed archive".into();
            cx.notify();
            return;
        };
        let paths: Vec<(rcr_core::TrackNumber, std::path::PathBuf)> = out
            .manifest
            .tracks
            .iter()
            .filter_map(|t| {
                let art = t.artifacts.first()?;
                let p = out.archive_dir.join(&art.relative_path);
                p.exists().then_some((t.number, p))
            })
            .collect();
        self.controller.status_banner = "Computing ReplayGain 2.0 (background)...".into();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res: Result<String, rcr_audio::AudioError> = cx
                .background_executor()
                .spawn(async move {
                    let mut all_energies = Vec::new();
                    let mut album_peak = 0u16;
                    let mut parts = Vec::new();
                    for (tn, p) in paths {
                        let (m, energies) = rcr_audio::measure_lossless_file_replaygain(&p)?;
                        album_peak = album_peak.max(m.peak_sample);
                        all_energies.extend(energies);
                        parts.push(format!(
                            "T{:02} {} (peak {})",
                            tn.get(),
                            m.gain_tag,
                            m.peak_tag
                        ));
                    }
                    let album = rcr_audio::finalize_from_energies(&all_energies, album_peak);
                    Ok(format!(
                        "Album {} (peak {}) | {}",
                        album.gain_tag,
                        album.peak_tag,
                        parts.join(", ")
                    ))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(summary) => {
                        view.controller.last_replaygain_summary = Some(summary.clone());
                        view.controller.status_banner = format!("ReplayGain 2.0: {summary}");
                    }
                    Err(e) => {
                        view.controller.status_banner = format!("ReplayGain unavailable: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_background_single_image(&mut self, cx: &mut Context<Self>) {
        if self.controller.is_ripping || self.controller.is_exporting() {
            return;
        }
        let Some(mp) = self
            .controller
            .last_outcome
            .as_ref()
            .and_then(|o| o.manifest_path.clone())
        else {
            self.controller.status_banner =
                "Single-image export unavailable: no published manifest".into();
            cx.notify();
            return;
        };
        let out_dir = self
            .controller
            .archive_root
            .parent()
            .unwrap_or(&self.controller.archive_root)
            .join("Images")
            .join(mp.parent().and_then(|p| p.file_name()).unwrap_or_default());
        let Some(job) = self.controller.begin_single_image(mp, out_dir) else {
            return;
        };
        self.run_background_output(
            job.control.clone(),
            move |report| job.run(|phase, path| report((phase, path.to_path_buf()))),
            |controller, (phase, path)| controller.apply_image_progress(phase, &path),
            |controller, result| controller.finish_single_image(result),
            cx,
        );
    }

    fn render_first_run(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (_, surface, btn_bg, border, _, accent, muted) = self.palette();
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

        let mut panel = scroll_pane("scroll-first-run", window, cx)
            .flex_1()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_xl().child(text!("First-Run Setup & Drive Qualification")))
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
                            .button_text(format!(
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
                            .button_text(format!(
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
                    .child(text!(format!(
                        "Network Mode: {}",
                        if self.controller.offline_mode {
                            "Offline (zero network connections)"
                        } else {
                            "Online lookups enabled (sends only Disc ID / TOC; never uploads audio or local paths)"
                        }
                    )))
                    .child(
                        div()
                            .text_color(rgb(muted))
                            .child(text!("Privacy: No telemetry, no audio uploads, and no serial numbers or home paths in diagnostics.")),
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
                    .child(text!(format!("Detected Drive: {drive_summary}")))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-first-run-probe")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text("Run Guided Read-Only Check")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_background_probe(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-drive-test")
                                    .debug_selector(|| "drive-test".into())
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text("Test Drive for Secure Mode")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_background_drive_test(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-offset")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text("Declare Manual Offset")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::ManualOffset);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-offline")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(if self.controller.offline_mode {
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
                                    .id("btn-first-run-cover-sidecar")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(if self.controller.write_cover_sidecar {
                                        "Cover Sidecar: On"
                                    } else {
                                        "Cover Sidecar: Off"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.toggle_cover_sidecar();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-clear-cache")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text("Clear Metadata Cache (Keep Audio)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let _ = this.controller.clear_metadata_cache_keep_audio();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-scale")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(format!("UI Scale: {}%", self.controller.ui_scale_pct))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.cycle_ui_scale();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-first-run-continue")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(accent))
                                    .text_color(rgb(0xFFFFFF))
                                    .button_text("Proceed to Disc Workspace")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let online = !this.controller.offline_mode;
                                        this.controller.acknowledge_first_run(online);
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
                    .child(text!(format!(
                        "Editing {:?}: \"{buf}_\" (Enter=save, Esc=cancel)",
                        target
                    ))),
            );
        }

        for (i, note) in self.controller.last_probe_notes.iter().enumerate() {
            panel = panel.child(
                div()
                    .text_color(rgb(muted))
                    .child(text!(id = ("probe-note", i), format!("  • {note}"))),
            );
        }

        panel
    }

    fn render_review(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (_, surface, btn_bg, border, _, accent, muted) = self.palette();
        let affected = self.controller.affected_tracks_for_retry();
        let mut panel = scroll_pane("scroll-review", window, cx)
            .flex_1()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_xl()
                    .child(text!("Extraction Review & Verification")),
            )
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
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-review-retry")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if affected.is_empty() { btn_bg } else { accent }))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!("Retry Affected Tracks ({})", affected.len()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.select_only_affected_tracks();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-reverify")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Verify Saved Files Offline")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(mp) = this
                                    .controller
                                    .last_outcome
                                    .as_ref()
                                    .and_then(|o| o.manifest_path.clone())
                                {
                                    this.start_background_reverify_manifest(mp, cx);
                                } else {
                                    this.controller.status_banner =
                                        "Reverification unavailable: no published manifest".into();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-diag")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Save Sanitized Diagnostic Report")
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
                            .id("btn-review-mp3-preset")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!(
                                "MP3 Preset: {}",
                                self.controller.portable_mp3_preset.label()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cycle_review_mp3_preset();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-portable")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!(
                                "Re-encode Portable MP3 ({})",
                                self.controller.portable_mp3_preset.label()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_reencode_portable(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-advice")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Run Listening Advice")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_listening_advice(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-replaygain")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Compute ReplayGain 2.0")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_replaygain(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-image")
                            .debug_selector(|| "build-image".into())
                            .opacity(
                                if self.controller.is_ripping || self.controller.is_exporting() {
                                    0.5
                                } else {
                                    1.0
                                },
                            )
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Export Single-Image FLAC+CUE")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_single_image(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review-open-folder")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Open Archive Folder")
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
            let ctdb_line = self.controller.last_outcome.as_ref().and_then(|o| {
                let id = o.manifest.disc.ctdb_toc_id.as_deref()?;
                let crc = o
                    .manifest
                    .disc
                    .ctdb_disc_crc32
                    .as_deref()
                    .unwrap_or("n/a (partial)");
                Some(format!("  CTDB — TOC ID: {id} | Disc CRC32: {crc}"))
            });
            let extraction_counts = format!(
                "  Extraction — Secure locally: {} | Recovered locally: {} | Repeated, unconfirmed: {} | Burst: {} | Unresolved/interrupted: {}",
                counts.secure_local,
                counts.recovered_local,
                counts.repeated_unconfirmed,
                counts.burst,
                counts.unresolved_or_interrupted
            );
            let reference_counts = format!(
                "  Reference — Match: {} | Mismatch: {} | Not checked/other: {}   ||   File Check — Checked: {} | Failed: {}",
                counts.reference_match,
                counts.reference_mismatch,
                counts.reference_not_checked,
                counts.file_checked,
                counts.file_failed
            );
            let mut summary_box = div()
                .id("review-counts")
                .role(Role::Group)
                .aria_label("Result counts")
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_1()
                .child(text!(
                    "Result Counts (Separate Extraction / Reference / File Check):"
                ))
                .child(text!(extraction_counts))
                .child(text!(reference_counts));
            if let Some(line) = ctdb_line {
                summary_box = summary_box.child(text!(line));
            }
            panel = panel.child(summary_box);
        }

        let explanations = self.controller.review_actionable_explanations();
        if !explanations.is_empty() {
            let mut exp_box = div()
                .id("review-explanations")
                .role(Role::Group)
                .aria_label("Track explanations")
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_1()
                .child(text!("Actionable Track Explanations:"));
            for (i, line) in explanations.into_iter().enumerate() {
                exp_box = exp_box.child(text!(id = ("explanation", i), format!("  • {line}")));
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
                .child(text!("Listening Advice (advisory only — mastering defects can exist on a perfect rip):"));
            for (tn, rep) in &self.controller.last_listening_advice {
                adv_box = adv_box.child(text!(
                    id = ("advice", tn.get() as usize),
                    format!(
                        "  Track {:02} — Peak: {} | Clipped runs: {} | Clicks: {} | Dropouts: {}",
                        tn.get(),
                        rep.peak_percent,
                        rep.clipped_runs.len(),
                        rep.click_events.len(),
                        rep.dropout_runs.len()
                    )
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
                    .child(text!(rg.clone())),
            );
        }

        if let Some(ref rev) = self.controller.last_reverification {
            let mut rev_box = div()
                .id("review-reverification")
                .role(Role::Group)
                .aria_label(if rev.all_passed {
                    "Latest reverification: all files passed"
                } else {
                    "Latest reverification: problems found"
                })
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_1()
                .child(text!(format!(
                    "Latest Reverification ({}) — all_passed={}",
                    rev.checked_utc.to_rfc3339(),
                    rev.all_passed
                )));
            for (i, e) in rev.entries.iter().enumerate() {
                rev_box = rev_box.child(text!(
                    id = ("reverification", i),
                    format!(
                        "  Track {:02} {} => {:?} ({})",
                        e.track_number.get(),
                        e.relative_path,
                        e.status,
                        e.detail
                    )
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
                    .child(text!(diag.lines().take(18).collect::<Vec<_>>().join("\n"))),
            );
        }

        panel
    }

    fn render_history(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (_, surface, btn_bg, border, _, _, muted) = self.palette();
        let mut panel = scroll_pane("scroll-history", window, cx)
            .flex_1()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xl().child(text!("Session History")))
                    .child(
                        div()
                            .id("btn-clear-history")
                            .cursor_pointer()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Clear History (Keep Archived Files)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let _ = this.controller.clear_history_keep_audio();
                                cx.notify();
                            })),
                    ),
            );

        if let Some(state) = &self.controller.archive_export {
            let mut export_panel = div()
                .p_3()
                .bg(rgb(surface))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap_2()
                .child(div().child(text!(state.description())))
                .child(div().text_sm().text_color(rgb(muted)).child(text!(
                    "The copy is checked offline. Original extraction results are preserved."
                )));
            if let ArchiveExportState::Completed(outcome) = state {
                let directory = outcome.directory.clone();
                export_panel = export_panel.child(
                    div()
                        .id("btn-open-export")
                        .cursor_pointer()
                        .px_2()
                        .py_1()
                        .bg(rgb(btn_bg))
                        .button_text("Open Export")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(error) = open_folder_in_os(&directory) {
                                this.controller.status_banner =
                                    format!("Could not open export: {error}");
                            }
                            cx.notify();
                        })),
                );
            }
            panel = panel.child(export_panel);
        }

        if self.controller.history.is_empty() {
            panel = panel.child(
                div()
                    .text_color(rgb(muted))
                    .child(text!("No rip sessions recorded yet.")),
            );
        } else {
            for (hi, job) in self.controller.history.iter().enumerate() {
                let job_id_resume = job.job_id.clone();
                let archive_dir_open = std::path::PathBuf::from(&job.archive_dir);
                let manifest_opt = job.manifest_path.as_ref().map(std::path::PathBuf::from);
                let mut actions = div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .id(("hist-resume", hi))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Resume")
                            .aria_label(format!("Resume session {}", job.created_utc.to_rfc3339()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.controller.prepare_resume_history_job(&job_id_resume);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id(("hist-open", hi))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Open Folder")
                            .aria_label(format!(
                                "Open folder for session {}",
                                job.created_utc.to_rfc3339()
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let _ = open_folder_in_os(&archive_dir_open);
                                this.controller.status_banner =
                                    format!("Opened {}", archive_dir_open.display());
                                cx.notify();
                            })),
                    );
                if let Some(mp) = manifest_opt {
                    let export_manifest = mp.clone();
                    let export_enabled =
                        !self.controller.is_ripping && !self.controller.is_exporting();
                    actions = actions.child(
                        div()
                            .id(("hist-export", hi))
                            .debug_selector(move || format!("hist-export-{hi}"))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .opacity(if export_enabled { 1.0 } else { 0.5 })
                            .button_text("Export Verified Copy…")
                            .aria_label(format!(
                                "Export verified copy of session {}",
                                job.created_utc.to_rfc3339()
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_archive_export_destination(export_manifest.clone(), cx);
                            })),
                    );
                    actions = actions.child(
                        div()
                            .id(("hist-verify", hi))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Verify Offline")
                            .aria_label(format!(
                                "Verify files offline for session {}",
                                job.created_utc.to_rfc3339()
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_background_reverify_manifest(mp.clone(), cx);
                            })),
                    );
                }
                panel = panel.child(
                    div()
                        .p_2()
                        .bg(rgb(surface))
                        .border_1()
                        .border_color(rgb(border))
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap_2()
                        .child(text!(
                            id = ("hist-summary", hi),
                            format!(
                                "{} | {} | {:?} | {:?} | complete={} | {}",
                                job.created_utc.to_rfc3339(),
                                job.drive_id,
                                job.mode,
                                job.phase,
                                job.complete,
                                job.archive_dir
                            )
                        ))
                        .child(actions),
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shortcuts are heard from the root, so return there when a focused button disappears.
        if self.focus_lost.is_none() {
            self.focus_lost = Some(cx.on_focus_lost(window, |this, window, cx| {
                window.focus(&this.focus_handle, cx);
            }));
        }
        let reveal_active_row = std::mem::take(&mut self.reveal_active_row);
        let (bg, surface, btn_bg, border, fg, accent, muted) = self.palette();
        let qualified = self
            .controller
            .active_profile
            .as_ref()
            .is_some_and(|p| p.qualified_for_secure());

        let top_bar = div()
            // Always in view, so its buttons must not scroll the panes drawn after it.
            .on_children_prepainted(|_, window, _| {
                window.take_autoscroll();
            })
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py_2()
            .bg(rgb(surface))
            .border_b_1()
            .border_color(rgb(border))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(div().text_lg().child("Rusty CD Ripper"))
                    .child(
                        div()
                            .id("btn-drive-cycle")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!("Drive: {}", self.controller.active_drive_id))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_cycle_drive(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-refresh")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_refresh_drives(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-eject")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(if self.controller.can_eject() {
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
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Lookup")
                            .aria_label("Look up disc on MusicBrainz")
.on_click(cx.listener(|this, _, _, cx| {
                                this.start_background_lookup(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("btn-net-toggle")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if self.controller.offline_mode {
                                btn_bg
                            } else {
                                0x0F766E
                            }))
                            .text_color(rgb(if self.controller.offline_mode {
                                fg
                            } else {
                                0xFFFFFF
                            }))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(if self.controller.offline_mode {
                                "Offline"
                            } else {
                                "Online"
                            })
                            .aria_label(if self.controller.offline_mode {
    "Network lookups: offline"
} else {
    "Network lookups: online"
})
.on_click(cx.listener(|this, _, _, cx| {
                                this.controller.offline_mode = !this.controller.offline_mode;
                                this.controller.network_disclosure_acknowledged = true;
                                this.controller.save_settings();
                                this.controller.status_banner = if this.controller.offline_mode {
                                    "Offline mode enabled — zero network connections will be made"
                                        .into()
                                } else {
                                    "Online mode enabled — click Lookup to query MusicBrainz by Disc ID"
                                        .into()
                                };
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if qualified { 0x166534 } else { 0x92400E }))
                            .text_color(rgb(0xFFFFFF))
                            .child(text!(if qualified {
                                "Qualified (Secure)"
                            } else {
                                "Unqualified (Downgraded)"
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-setup")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if self.controller.screen == AppScreen::FirstRun {
                                accent
                            } else {
                                btn_bg
                            }))
                            .text_color(rgb(if self.controller.screen == AppScreen::FirstRun {
                                0xFFFFFF
                            } else {
                                fg
                            }))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Setup")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::FirstRun;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-workspace")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if self.controller.screen == AppScreen::Workspace {
                                accent
                            } else {
                                btn_bg
                            }))
                            .text_color(rgb(if self.controller.screen == AppScreen::Workspace {
                                0xFFFFFF
                            } else {
                                fg
                            }))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Workspace")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::Workspace;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-review")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if self.controller.screen == AppScreen::Review {
                                accent
                            } else {
                                btn_bg
                            }))
                            .text_color(rgb(if self.controller.screen == AppScreen::Review {
                                0xFFFFFF
                            } else {
                                fg
                            }))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text("Review")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::Review;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-history")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if self.controller.screen == AppScreen::History {
                                accent
                            } else {
                                btn_bg
                            }))
                            .text_color(rgb(if self.controller.screen == AppScreen::History {
                                0xFFFFFF
                            } else {
                                fg
                            }))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!("History ({})", self.controller.history.len()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.screen = AppScreen::History;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-theme").debug_selector(|| "theme".into())
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(match self.controller.theme {
                                ThemeMode::Dark => "Light",
                                ThemeMode::Light => "Dark",
                            })
                            .aria_label(match self.controller.theme {
    ThemeMode::Dark => "Switch to light theme",
    ThemeMode::Light => "Switch to dark theme",
})
.on_click(cx.listener(|this, _, _, cx| {
                                this.controller.toggle_theme();
                                cx.notify();
                            })),
                    )
                    .child(if self.controller.is_building_image() {
                        div().child(div().id("btn-cancel-image").debug_selector(|| "cancel-image".into()).cursor_pointer()
                            .px_3().py_1().rounded_md().bg(rgb(0x7F1D1D)).text_color(rgb(0xFFFFFF))
                            .button_text("Cancel Image")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cancel_single_image();
                                cx.notify();
                            })))
                    } else if matches!(self.controller.archive_export, Some(ArchiveExportState::Running { .. })) {
                        div().child(div().id("btn-cancel-export").debug_selector(|| "cancel-export".into()).cursor_pointer()
                            .px_3().py_1().rounded_md().bg(rgb(0x7F1D1D)).text_color(rgb(0xFFFFFF))
                            .button_text("Cancel Export")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cancel_archive_export();
                                cx.notify();
                            })))
                    } else if self.controller.is_testing_drive() {
                        div().child(div().id("btn-cancel-drive-test").debug_selector(|| "cancel-drive-test".into()).cursor_pointer()
                            .px_3().py_1().rounded_md().bg(rgb(0x7F1D1D)).text_color(rgb(0xFFFFFF))
                            .button_text("Cancel Drive Test")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cancel_drive_test();
                                cx.notify();
                            })))
                    } else if self.controller.is_ripping {
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-pause")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(if self.controller.is_paused {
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
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0xB91C1C))
                                    .text_color(rgb(0xFFFFFF))
                                    .button_text("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.request_cancel();
                                        cx.notify();
                                    })),
                            )
                    } else {
                        div().child(
                            div()
                                .id("btn-rip")
                                .cursor_pointer()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(if self.controller.can_rip() { accent } else { btn_bg }))
                                .text_color(rgb(0xFFFFFF))
                                .button_text(match self.controller.mode {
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
                .child(self.render_first_run(window, cx)),
            AppScreen::Review => div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.render_review(window, cx)),
            AppScreen::History => div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.render_history(window, cx)),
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

                let disc_id_label = self
                    .controller
                    .active_snapshot
                    .as_ref()
                    .and_then(|s| rcr_core::musicbrainz_disc_id(&s.layout).ok())
                    .map(|id| format!("Disc ID: {id}"))
                    .unwrap_or_else(|| "Disc ID: (no disc)".into());

                let mut sidebar = scroll_pane("scroll-sidebar", window, cx)
                    .w(px(300.0))
                    .p_3()
                    .bg(rgb(surface))
                    .border_r_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_base()
                            .child(text!("Album & Extraction Settings")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(muted))
                            .child(text!(disc_id_label)),
                    );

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
                            .button_text(format!("Album: {album_title} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::AlbumTitle);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-album-artist")
                            .button_text(format!("Artist: {album_artist} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::AlbumArtist);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-album-date")
                            .button_text(format!("Date: {album_date} [edit]"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::ReleaseDate);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-album-genre")
                            .button_text(format!("Genre: {album_genre} [edit]"))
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
                                    .id("edit-orig-date")
                                    .button_text(format!(
                                        "Orig: {} [edit]",
                                        self.controller
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.original_date.value.as_str())
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or("—")
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::OriginalDate);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("edit-disc-num")
                                    .button_text(format!(
                                        "Disc {}/{} [edit]",
                                        self.controller
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.disc_number)
                                            .unwrap_or(1),
                                        self.controller
                                            .metadata
                                            .as_ref()
                                            .map(|m| m.disc_total)
                                            .unwrap_or(1)
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::DiscNumber);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("edit-disc-total")
                                    .button_text("[total]")
                                    .aria_label("Edit disc total")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::DiscTotal);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("edit-edition")
                            .button_text(format!(
                                "Edition: {} [edit]",
                                self.controller
                                    .metadata
                                    .as_ref()
                                    .and_then(|m| m.edition_suffix.as_deref())
                                    .unwrap_or("—")
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::EditionSuffix);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-toggle-compilation")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(if is_compilation {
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
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text("Search MB")
                                    .aria_label("Search MusicBrainz")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::SearchQuery);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-read-cdtext")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text("CD-Text")
                                    .aria_label("Read CD-Text")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_background_cdtext(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(rgb(muted)).child(text!(cover_label)))
                            .child(
                                div()
                                    .id("btn-fetch-cover")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .rounded_sm()
                                    .button_text("Fetch")
                                    .aria_label("Fetch cover art")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_background_cover_fetch(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-local-cover")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .rounded_sm()
                                    .button_text("Local")
                                    .aria_label("Choose local cover art")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .begin_inline_edit(InlineEditTarget::LocalCoverPath);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-rm-cover")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .rounded_sm()
                                    .button_text("Clear")
                                    .aria_label("Remove cover art")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.remove_cover_art();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_color(rgb(muted)).child(text!(format!(
                        "Archive: {}",
                        self.controller.archive_root.display()
                    ))))
                    .child(
                        div()
                            .id("edit-album-dir-template")
                            .button_text(format!(
                                "Dir Tpl: {} [edit]",
                                self.controller.naming.album_dir_template
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller
                                    .begin_inline_edit(InlineEditTarget::AlbumDirTemplate);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("edit-naming-template")
                            .button_text(format!(
                                "Track Tpl: {} [edit]",
                                if is_compilation {
                                    &self.controller.naming.compilation_track_template
                                } else {
                                    &self.controller.naming.track_file_template
                                }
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
                            .child(text!(format!("Preview: {preview_first}"))),
                    )
                    .child(
                        div()
                            .id("btn-mode")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!(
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
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!("Format: {formats_label} (click to switch)"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cycle_lossless_format();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("btn-portable-mp3")
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(btn_bg))
                            .border_1()
                            .border_color(rgb(border))
                            .button_text(format!(
                                "Portable MP3: {} (click to cycle)",
                                self.controller.portable_mp3_target_label()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.cycle_portable_mp3_target();
                                cx.notify();
                            })),
                    )
                    .child(div().child(text!(format!(
                        "Phase: {} ({}%)",
                        self.controller.active_phase_label, self.controller.album_progress_pct
                    ))))
                    .child(
                        div()
                            .text_color(rgb(muted))
                            .child(text!(self.controller.timing_summary_label())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-undo")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(format!(
                                        "Undo ({})",
                                        self.controller.undo_stack.len()
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.undo_metadata_edit();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("btn-discard")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(btn_bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .button_text(if self.controller.pending_discard_confirmation {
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
                    .child(div().text_color(rgb(muted)).child(text!(
                        "Keys: Tab buttons, ↑/↓ tracks, Space select, Enter expand, 1–4 screens, Cmd+R rip, Cmd+Z undo"
                    )));

                if let Some(banner) = edit_banner {
                    sidebar = sidebar.child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(rgb(accent))
                            .text_color(rgb(0xFFFFFF))
                            .child(text!(banner)),
                    );
                }

                // FR-10: Release candidate picker when multiple pressings match (never silently chooses!)
                if !self.controller.release_candidates.is_empty() {
                    let active_mbid = self
                        .controller
                        .metadata
                        .as_ref()
                        .and_then(|m| m.release_mbid.as_deref());
                    let mut picker = div()
                        .p_2()
                        .border_1()
                        .border_color(rgb(border))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(text!(format!(
                            "Matching Releases ({}) — choose pressing:",
                            self.controller.release_candidates.len()
                        )));
                    for (ci, cand) in self.controller.release_candidates.iter().enumerate() {
                        let is_selected = active_mbid == Some(cand.release_mbid.as_str());
                        let match_tag = if cand.exact_disc_id_match {
                            "exact"
                        } else {
                            "fuzzy"
                        };
                        let diff_label = cand
                            .max_duration_diff_ms
                            .map(|ms| format!("Δ{}ms", ms))
                            .unwrap_or_else(|| "Δ?".into());
                        let missing_label = if cand.missing_tracks.is_empty() {
                            "0 missing".into()
                        } else {
                            format!("{} missing", cand.missing_tracks.len())
                        };
                        let label = format!(
                            "[{}] [{}] {} | {}, {} | {} | cat={} | bc={} | disc {}/{} | {}, {}",
                            ci + 1,
                            match_tag,
                            cand.title,
                            cand.country.as_deref().unwrap_or("?"),
                            cand.date.as_deref().unwrap_or("?"),
                            cand.label.as_deref().unwrap_or("n/a"),
                            cand.catalog_number.as_deref().unwrap_or("n/a"),
                            cand.barcode.as_deref().unwrap_or("n/a"),
                            cand.medium_position,
                            cand.medium_count,
                            diff_label,
                            missing_label
                        );
                        let mbid_for_enrich = cand.release_mbid.clone();
                        picker = picker.child(
                            div()
                                .id(("release-cand", ci))
                                .cursor_pointer()
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(rgb(if is_selected { accent } else { btn_bg }))
                                .text_color(rgb(if is_selected { 0xFFFFFF } else { fg }))
                                .border_1()
                                .border_color(rgb(if is_selected { accent } else { border }))
                                .button_text(label)
                                .aria_selected(is_selected)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.controller.select_release_candidate(ci);
                                    this.start_background_enrich_release(
                                        mbid_for_enrich.clone(),
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        );
                    }
                    sidebar = sidebar.child(picker);
                }

                // Central track table with aligned flex columns and SEPARATE Extraction, Reference, and File Check columns (PRD §5)
                let mut table = scroll_pane("scroll-tracks", window, cx)
                    .flex_1()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .bg(rgb(surface))
                            .border_1()
                            .border_color(rgb(border))
                            .text_color(rgb(muted))
                            .child(div().w(px(54.0)).child("#"))
                            .child(div().flex_1().child("Title"))
                            .child(div().w(px(130.0)).child("Artist"))
                            .child(div().w(px(56.0)).child("Dur"))
                            .child(div().w(px(42.0)).child("Prog"))
                            .child(div().w(px(34.0)).child("Att"))
                            .child(div().w(px(120.0)).child("Extraction"))
                            .child(div().w(px(96.0)).child("Reference"))
                            .child(div().w(px(88.0)).child("File Check"))
                            .child(div().w(px(185.0)).child("Actions")),
                    );

                for (idx, row) in self.controller.track_rows.iter().enumerate() {
                    let is_focused = idx == self.controller.focused_row;
                    let sel_mark = if row.selected { "[x]" } else { "[ ]" };
                    let row_label = format!(
                        "Track {}: {}, {}, {}, {}% complete, {} attempts. Extraction: {}. Reference: {}. File check: {}.",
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
                    let row_details = row.problem_details_text().join("; ");
                    let mut row_el = div()
                        .id(("track-row", idx))
                        .when(is_focused, |row| row.debug_selector(|| "active-row".into()))
                        .when(is_focused && reveal_active_row, |row| {
                            row.child(scroll_into_view())
                        })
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
                                .gap_2()
                                .child(
                                    div()
                                        .id(("track-sel", idx))
                                        .role(Role::Button)
                                        .aria_label(row_label)
                                        .aria_description(row_details)
                                        .aria_selected(row.selected)
                                        .aria_expanded(row.expanded)
                                        .when(
                                            is_focused && self.focus_handle.is_focused(window),
                                            |row| row.aria_active_descendant(),
                                        )
                                        .tab_stop_button()
                                        .flex_1()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div().w(px(54.0)).child(format!(
                                                "{sel_mark} {:02}",
                                                row.number.get()
                                            )),
                                        )
                                        .child(div().flex_1().child(row.title.clone()))
                                        .child(div().w(px(130.0)).child(row.artist.clone()))
                                        .child(div().w(px(56.0)).child(row.duration_label.clone()))
                                        .child(
                                            div()
                                                .w(px(42.0))
                                                .child(format!("{}%", row.progress_pct)),
                                        )
                                        .child(div().w(px(34.0)).child(format!("{}", row.attempts)))
                                        .child(
                                            div().w(px(120.0)).child(row.extraction_badge.clone()),
                                        )
                                        .child(div().w(px(96.0)).child(row.reference_badge.clone()))
                                        .child(
                                            div().w(px(88.0)).child(row.file_check_badge.clone()),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.controller.focused_row = idx;
                                            this.controller.toggle_row_expanded(idx);
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .id(("track-toggle", idx))
                                                .cursor_pointer()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(btn_bg))
                                                .border_1()
                                                .border_color(rgb(border))
                                                .button_text(if row.selected {
                                                    "Deselect"
                                                } else {
                                                    "Select"
                                                })
                                                .aria_label(format!(
                                                    "{} track {}",
                                                    if row.selected {
                                                        "Deselect"
                                                    } else {
                                                        "Select"
                                                    },
                                                    row.number.get()
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.toggle_track_selection(idx);
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(("track-edit", idx))
                                                .cursor_pointer()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(btn_bg))
                                                .border_1()
                                                .border_color(rgb(border))
                                                .button_text("Title")
                                                .aria_label(format!(
                                                    "Edit title of track {}",
                                                    row.number.get()
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.begin_inline_edit(
                                                        InlineEditTarget::TrackTitle(idx),
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(("track-edit-artist", idx))
                                                .cursor_pointer()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(btn_bg))
                                                .border_1()
                                                .border_color(rgb(border))
                                                .button_text("Artist")
                                                .aria_label(format!(
                                                    "Edit artist of track {}",
                                                    row.number.get()
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.begin_inline_edit(
                                                        InlineEditTarget::TrackArtist(idx),
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(("track-edit-composer", idx))
                                                .cursor_pointer()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(btn_bg))
                                                .border_1()
                                                .border_color(rgb(border))
                                                .button_text("Comp")
                                                .aria_label(format!(
                                                    "Edit composer of track {}",
                                                    row.number.get()
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.begin_inline_edit(
                                                        InlineEditTarget::TrackComposer(idx),
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(("track-edit-isrc", idx))
                                                .cursor_pointer()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(btn_bg))
                                                .border_1()
                                                .border_color(rgb(border))
                                                .button_text("ISRC")
                                                .aria_label(format!(
                                                    "Edit ISRC of track {}",
                                                    row.number.get()
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.begin_inline_edit(
                                                        InlineEditTarget::TrackIsrc(idx),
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
                                .child(text!(format!("  Timeline: {timeline}"))),
                        );
                        let details = row.problem_details_text();
                        if details.is_empty() {
                            row_el = row_el.child(text!("  No problem ranges recorded."));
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
            .id("status")
            .role(Role::Status)
            .aria_label(self.controller.status_banner.clone())
            .px_4()
            .py_2()
            .bg(rgb(surface))
            .border_t_1()
            .border_color(rgb(border))
            .child(self.controller.status_banner.clone());

        let scaled_font_px = 14.0 * (self.controller.ui_scale_pct as f32) / 100.0;
        div()
            .id("root")
            .role(Role::Application)
            .aria_label("Rusty CD Ripper")
            .track_focus(&self.focus_handle)
            // Mouse clicks leave Space and Enter with the track table, not the clicked button.
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                window.prevent_default();
            }))
            .capture_key_down(cx.listener(Self::capture_edit_key))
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
