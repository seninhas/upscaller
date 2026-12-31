//! Preview-First Studio views (`M3 · Cold Steel + Signal Red`):
//! - Top bar: brand mark + hardware/LAN telemetry LEDs
//! - Left rail: slim Queue list with quick `+FILE` / `URL` ingest & filters
//! - Center canvas: non-scrolling hero before/after compare viewer + file spec bar + status strip
//! - Right panel: compact fixed Inspector
//! - Bottom bar: monospace batch totals + Signal Red `START` CTA

use std::time::Duration;

use eframe::egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use upscaler::config::Config;
use upscaler::fetch::Browser;
use upscaler::media::Dynamic;
use upscaler::options::{AiEngine, AiStyle, Area, Codec, Container, Engine, Method, Provider, Quality, TargetVmaf};
use upscaler::picture::{self, Format};
use upscaler::report::{CheckStatus, PhoneReport};
use upscaler::share;
use upscaler::units;

use crate::theme::{self, ACCENT, ACCENT_HI, BAD, BORDER, CANVAS, DIVIDER, GOOD, MUTED, RAISED, RADIUS, SIDEBAR, SURFACE, TEXT, TOP_BAR_HEIGHT, WARN, WEAK};
use crate::{Action, App, Item, QueueFilter, Status, auto, colours, compare, post, presets, restore};

// ---------------------------------------------------------------------------------------
// Shared UI temp state helpers

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PictureEngineChoice {
    Fast,
    AiNatural,
    AiSharp,
}

struct TrimCommit {
    changed: bool,
    parsed_start: Result<Option<f64>, String>,
    parsed_end: Result<Option<f64>, String>,
}

/// Parses and commits trim text fields into `choices.trim_start` / `choices.trim_end` on the
/// same frame after `TextEdit` or `IN`/`OUT`/`×` buttons mutate the strings.
fn commit_trim_text(
    start_text: &str,
    end_text: &str,
    trim_edited: bool,
    trim_start: &mut Option<f64>,
    trim_end: &mut Option<f64>,
) -> TrimCommit {
    let parsed_start = if start_text.trim().is_empty() {
        Ok(None)
    } else {
        units::parse_timestamp(start_text).map(Some).map_err(|e| format!("{e:#}"))
    };
    let parsed_end = if end_text.trim().is_empty() {
        Ok(None)
    } else {
        units::parse_timestamp(end_text).map(Some).map_err(|e| format!("{e:#}"))
    };
    let mut changed = false;
    if trim_edited {
        if let Ok(s) = parsed_start
            && *trim_start != s
        {
            *trim_start = s;
            changed = true;
        }
        if let Ok(e) = parsed_end
            && *trim_end != e
        {
            *trim_end = e;
            changed = true;
        }
    }
    TrimCommit { changed, parsed_start, parsed_end }
}

// ---------------------------------------------------------------------------------------
// Top bar

pub fn top_bar(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    egui::Panel::top("top").frame(theme::top_bar_frame()).exact_size(TOP_BAR_HEIGHT).show(ui, |ui| {
        ui.horizontal_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(24.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, ACCENT);
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "⬆", egui::FontId::proportional(13.5), Color32::WHITE);
            ui.add_space(2.0);
            ui.label(theme::strong("OFFICINA", 14.0));
            ui.label(theme::mono("STUDIO", 11.0, WEAK));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let settings_busy = app.settings.open || app.settings.ai_setup_running.is_some() || app.settings.update_running.is_some();
                if theme::pill_button(ui, "SETTINGS", ACCENT, settings_busy)
                    .on_hover_text("AI runtime & models, signed updates, GPU memory, logs & diagnostics")
                    .clicked()
                {
                    actions.push(Action::ToggleSettingsModal);
                }
                let lan_label = if app.companion.active() {
                    format!("LAN :{}", app.companion.port)
                } else {
                    "LAN OFF".into()
                };
                if theme::pill_button(ui, lan_label, ACCENT, app.companion.active())
                    .on_hover_text("Nuntius Android companion proxy, TLS/SPKI & QR pairing")
                    .clicked()
                {
                    actions.push(Action::ToggleCompanionModal);
                }
                if theme::pill_button(ui, "AUTO", ACCENT, auto::anything_on(app)).on_hover_text("Followed channels, watched folder and yt-dlp updates").clicked() {
                    actions.push(Action::Auto(auto::Auto::TogglePanel));
                }
                match &app.setup {
                    None => {
                        ui.label(theme::mono("PROBING GPU…", 11.5, WEAK));
                        ui.spinner();
                    }
                    Some(Err(_)) => {
                        theme::pill_dot(ui, "SETUP NEEDED", BAD);
                    }
                    Some(Ok((tools, g))) => {
                        let (ai_lbl, ai_col) = match tools.ai {
                            Some(AiEngine::Span(Provider::TensorRtRtx)) => ("SPAN · TRT", GOOD),
                            Some(AiEngine::Span(Provider::DirectMl)) => ("SPAN · DML", GOOD),
                            None => ("AI OFF", WEAK),
                        };
                        theme::pill_dot(ui, ai_lbl, ai_col).on_hover_text(match tools.ai {
                            Some(AiEngine::Span(Provider::TensorRtRtx)) => "SPAN running on NVIDIA TensorRT-RTX.".to_string(),
                            Some(AiEngine::Span(Provider::DirectMl)) => format!(
                                "SPAN running on DirectML. Use SETTINGS -> Setup AI Runtime for ~2× speed via TensorRT-RTX (\"{}\").",
                                upscaler::tools::TENSORRT_RTX_FOLDER
                            ),
                            None => "No AI runtime found.".to_string(),
                        });
                        if g.has_nvenc() {
                            let ready = g.nvenc.iter().map(|c| c.label()).collect::<Vec<_>>().join(", ");
                            theme::pill_dot(ui, g.summary(), GOOD).on_hover_text(format!("NVENC ready: {ready}"));
                        } else {
                            theme::pill_dot(ui, format!("{} · CPU", g.summary()), WARN).on_hover_text(g.nvenc_error.clone().unwrap_or_default());
                            if theme::micro_btn(ui, "RETRY").clicked() {
                                actions.push(Action::RetrySetup);
                            }
                        }
                    }
                }
            });
        });
    });
}

// ---------------------------------------------------------------------------------------
// Left Queue Rail

fn status_line(item: &Item) -> (String, Color32) {
    match &item.status {
        Status::Downloading(w) => {
            let pct = w.progress.fraction.map(|f| format!("DL {:.0}%", f * 100.0)).unwrap_or_else(|| "DL…".into());
            let speed = w.progress.stage.split_once(" · ").map(|(_, s)| format!(" · {s}")).unwrap_or_default();
            (if w.cancelling { "STOPPING…".into() } else { format!("{pct}{speed}") }, ACCENT_HI)
        }
        Status::DownloadWaiting => ("DL QUEUED".into(), WEAK),
        Status::DownloadFailed(_) => ("DL FAILED".into(), BAD),
        Status::Analysing => ("PROBING…".into(), WEAK),
        Status::Unusable(_) => ("UNUSABLE".into(), BAD),
        Status::Ready => (summary(item), WEAK),
        Status::Queued => (format!("QUEUED · {}", summary(item)), ACCENT_HI),
        Status::Working(w) => {
            let pct = w.progress.fraction.map(|f| format!("{:.0}%", f * 100.0)).unwrap_or_else(|| "RUN".into());
            let eta = w.progress.eta.map(|e| format!(" · {}", units::duration(e.as_secs_f64()))).unwrap_or_default();
            (if w.cancelling { "STOPPING…".into() } else { format!("{pct}{eta}") }, ACCENT_HI)
        }
        Status::Done(d) => (format!("DONE · {} · {}", units::bytes(d.bytes), units::duration(d.took.as_secs_f64())), GOOD),
        Status::Failed(_) => ("FAILED".into(), BAD),
    }
}

fn summary(item: &Item) -> String {
    if let Some(p) = &item.pic {
        let method = match (p.choices.method, p.choices.sharp && p.offer.styles) {
            (Method::Fast, _) => "FAST",
            (Method::Ai, true) => &sharp_name(p.choices.strength),
            (Method::Ai, false) => "AI",
        };
        let faces = if p.choices.faces.is_some() { " · FACES" } else { "" };
        let colours = if p.choices.colours.is_neutral() { "" } else { " · COLOURS" };
        let old = if p.choices.old_photo { " · OLD PHOTO" } else { "" };
        return format!("→ {} · {method} · {}{old}{faces}{colours}", p.choices.size.label(), p.choices.format.label());
    }
    let Some(offer) = &item.offer else { return String::new() };
    let to = offer.resolution(item.choices.resolution).map(|r| short_name(r.short)).unwrap_or_default();
    let method = match (item.choices.method, item.choices.sharp && offer.sharp_ok) {
        (Method::Fast, _) => "FAST",
        (Method::Ai, true) => "AI SHARP",
        (Method::Ai, false) => "AI",
    };
    let smooth = if item.choices.smooth { " · SMOOTH" } else { "" };
    let faces = if item.choices.faces.is_some() { " · FACES" } else { "" };
    let colours = if item.choices.colours.is_neutral() { "" } else { " · COLOURS" };
    format!("→ {to} · {method} · {}{smooth}{faces}{colours}{}", codec_short(item.choices.codec), restore::tags(item))
}

/// The Sharp style for a picture, with its strength when that isn't all of it.
fn sharp_name(strength: u8) -> String {
    if strength == picture::FULL { "AI SHARP".into() } else { format!("AI SHARP {strength}") }
}

fn short_name(short: u32) -> String {
    if short == 2160 { "4K".into() } else { format!("{short}p") }
}

fn codec_short(c: Codec) -> &'static str {
    match c {
        Codec::Av1 => "AV1",
        Codec::Hevc => "HEVC",
        Codec::H264 => "H.264",
        Codec::ProRes => "PRORES",
        Codec::DnxHr => "DNXHR",
    }
}

fn ai_style_short(style: AiStyle) -> &'static str {
    match style {
        AiStyle::Natural => "AI",
        AiStyle::Balanced => "BAL",
        AiStyle::Sharp => "SHARP",
        AiStyle::Temporal => "TEMP",
        AiStyle::LegacyX4 => "SHARP",
    }
}

/// Compact monospace summary pills for a Queue Rail card (e.g. `["4K", "AV1", "AI"]` or `["2×", "PNG", "SHARP"]`).
pub fn card_badges(item: &Item) -> Vec<String> {
    if let Some(p) = &item.pic {
        let mut pills = vec![p.choices.size.label(), p.choices.format.label().to_string()];
        let mode = match (p.choices.method, p.choices.sharp && p.offer.styles) {
            (Method::Fast, _) => "FAST",
            (Method::Ai, true) => "SHARP",
            (Method::Ai, false) => "AI",
        };
        pills.push(mode.into());
        if p.choices.faces.is_some() {
            pills.push("FACES".into());
        }
        if p.choices.old_photo {
            pills.push("OLD PHOTO".into());
        }
        return pills;
    }
    let Some(offer) = &item.offer else { return Vec::new() };
    let mut pills = Vec::with_capacity(4);
    if let Some(r) = offer.resolution(item.choices.resolution) {
        pills.push(short_name(r.short));
    }
    pills.push(codec_short(item.choices.codec).into());
    let mode = match item.choices.method {
        Method::Fast => "FAST",
        Method::Ai => ai_style_short(item.effective_ai_style()),
    };
    pills.push(mode.into());
    if let Some(tv) = item.overrides.target_vmaf {
        pills.push(format!("VMAF {}", tv.score));
    } else if item.choices.smooth {
        pills.push("SMOOTH".into());
    }
    pills
}

fn micro_badge(ui: &mut egui::Ui, text: &str, accent: bool) {
    let stroke = if accent { ACCENT.gamma_multiply(0.75) } else { BORDER };
    let fg = if accent { ACCENT_HI } else { WEAK };
    egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.label(theme::mono(text, 9.5, fg));
        });
}

fn thumbnail(ui: &mut egui::Ui, item: &Item, size: Vec2) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(rect, RADIUS, theme::BG);
    if let Some(t) = &item.thumb {
        let tex = t.size_vec2();
        let k = (size.x / tex.x).min(size.y / tex.y);
        let inner = egui::Rect::from_center_size(rect.center(), tex * k);
        ui.painter().image(t.id(), inner, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE);
    } else if matches!(item.status, Status::Analysing | Status::Downloading(_)) {
        ui.put(rect, egui::Spinner::new());
    }
    ui.painter().rect_stroke(rect, RADIUS, Stroke::new(1.0, DIVIDER), egui::StrokeKind::Inside);
    r
}

pub fn queue_panel(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::same(10));
    egui::Panel::left("queue").frame(frame).resizable(false).exact_size(274.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::mono(format!("QUEUE [{}]", app.items.len()), 11.5, TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if theme::micro_btn(ui, "+FILE").on_hover_text("Add videos or pictures (Ctrl+O)").clicked() {
                    actions.push(Action::Pick);
                }
                if theme::micro_btn(ui, "URL").on_hover_text("Download from web link (or Ctrl+V anywhere)").clicked() {
                    toggle_link_box(ui);
                }
            });
        });

        let mut filter = app.effective_filter();
        let done_count = app.items.iter().filter(|i| matches!(i.status, Status::Done(_))).count();
        let active_count = app.items.len() - done_count;
        if app.items.len() >= 4 && done_count > 0 && active_count > 0 {
            ui.add_space(4.0);
            let segs = [
                theme::Segment { value: QueueFilter::All, label: format!("ALL {}", app.items.len()), enabled: Ok(()), hover: String::new(), recommended: false },
                theme::Segment { value: QueueFilter::Active, label: format!("ACT {active_count}"), enabled: Ok(()), hover: String::new(), recommended: false },
                theme::Segment { value: QueueFilter::Done, label: format!("DONE {done_count}"), enabled: Ok(()), hover: String::new(), recommended: false },
            ];
            if theme::segmented(ui, &mut filter, &segs) {
                actions.push(Action::SetQueueFilter(filter));
            }
        }

        link_box(ui, app, actions);
        ui.add_space(6.0);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            let chosen = app.chosen();
            let drag_state_id = egui::Id::unique("queue-drag-ready-id");
            let mut dragging_id: Option<u64> = ui.ctx().data(|d| d.get_temp(drag_state_id));
            if dragging_id.is_some_and(|id| !app.item(id).is_some_and(|it| matches!(it.status, Status::Ready))) {
                dragging_id = None;
            }
            let pointer_released = ui.input(|i| i.pointer.any_released());
            let primary_down = ui.input(|i| i.pointer.primary_down());
            let pointer_pos = ui.input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos()));

            for item in &app.items {
                if !app.item_visible(item) {
                    continue;
                }
                let selected = app.selected == Some(item.id);
                let is_ready = matches!(item.status, Status::Ready);
                let is_dragged = dragging_id == Some(item.id);
                let fill = if chosen.contains(&item.id) { RAISED } else { theme::BG };
                let stroke = Stroke::new(1.0, if is_dragged { ACCENT } else if selected { BORDER } else { DIVIDER });
                let badges = if matches!(item.status, Status::Ready | Status::Queued | Status::Done(_)) {
                    card_badges(item)
                } else {
                    Vec::new()
                };
                let inner = egui::Frame::new().fill(fill).stroke(stroke).corner_radius(RADIUS).inner_margin(Margin::same(7)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if is_ready {
                            ui.label(theme::mono("⋮⋮", 10.0, if is_dragged { ACCENT_HI } else { WEAK }))
                                .on_hover_text("Drag to reorder Ready queue items");
                        }
                        thumbnail(ui, item, Vec2::new(52.0, 34.0));
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.set_width((ui.available_width() - 16.0).max(40.0));
                            ui.horizontal(|ui| {
                                ui.set_max_width(ui.available_width());
                                ui.add(egui::Label::new(theme::strong(item.name(), 12.0)).truncate());
                            });
                            if !badges.is_empty() && matches!(item.status, Status::Ready) {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(3.0, 2.0);
                                    for (idx, b) in badges.iter().take(4).enumerate() {
                                        let accent = idx == 2 && b != "FAST" || b.starts_with("VMAF");
                                        micro_badge(ui, b, accent);
                                    }
                                });
                            } else {
                                let (line, color) = status_line(item);
                                ui.add(egui::Label::new(theme::mono(line, 10.5, color)).truncate());
                                if !badges.is_empty() && matches!(item.status, Status::Queued | Status::Done(_)) {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(3.0, 2.0);
                                        for (idx, b) in badges.iter().take(3).enumerate() {
                                            micro_badge(ui, b, idx == 2 && b != "FAST");
                                        }
                                    });
                                }
                            }
                            if let Status::Working(w) | Status::Downloading(w) = &item.status {
                                theme::progress(ui, w.progress.fraction, 3.0);
                            }
                        });
                    });
                });
                let sense = if is_ready { egui::Sense::click_and_drag() } else { egui::Sense::click() };
                let r = inner.response.interact(sense);
                if is_ready && r.drag_started() {
                    dragging_id = Some(item.id);
                }
                if is_dragged {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                let hovered_for_drop = is_ready
                    && dragging_id.is_some_and(|from| from != item.id)
                    && pointer_pos.is_some_and(|p| r.rect.contains(p));
                if hovered_for_drop {
                    let top_half = pointer_pos.is_some_and(|p| p.y < r.rect.center().y);
                    let y = if top_half { r.rect.top() } else { r.rect.bottom() };
                    ui.painter().line_segment(
                        [egui::pos2(r.rect.left() + 4.0, y), egui::pos2(r.rect.right() - 4.0, y)],
                        Stroke::new(2.0, ACCENT),
                    );
                    if pointer_released
                        && let Some(from_id) = dragging_id.take()
                    {
                        actions.push(Action::Reorder(from_id, item.id, !top_half));
                    }
                }
                if selected {
                    let bar = egui::Rect::from_min_size(r.rect.left_top() + Vec2::new(0.0, 1.0), Vec2::new(2.5, (r.rect.height() - 2.0).max(8.0)));
                    ui.painter().rect_filled(bar, 1, ACCENT);
                } else if r.hovered() && dragging_id.is_none() {
                    ui.painter().rect_stroke(r.rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
                }
                // Hover remove button in top-right corner (hidden on active Working cards so users cannot 1-click abort).
                let close = egui::Rect::from_center_size(r.rect.right_top() + Vec2::new(-11.0, 11.0), Vec2::splat(16.0));
                let mut removed = false;
                if !matches!(item.status, Status::Working(_)) && dragging_id.is_none() && (r.hovered() || ui.rect_contains_pointer(close)) {
                    let c = ui.interact(close, ui.scope_id().with(("remove", item.id)), egui::Sense::click());
                    if c.hovered() {
                        ui.painter().rect_filled(close, 3, ACCENT);
                    }
                    let col = if c.hovered() { Color32::WHITE } else { WEAK };
                    ui.painter().text(close.center(), egui::Align2::CENTER_CENTER, "×", egui::FontId::proportional(10.0), col);
                    let tip = match item.status {
                        Status::Downloading(_) => "Stop download and remove",
                        _ => "Remove (Delete)",
                    };
                    if c.on_hover_text(tip).clicked() {
                        actions.push(Action::Remove(item.id));
                        removed = true;
                    }
                }
                if r.clicked() && !removed && dragging_id.is_none() {
                    let held = ui.input(|i| i.modifiers);
                    actions.push(if held.command || held.shift { Action::SelectMore(item.id, held.shift) } else { Action::Select(item.id) });
                }
            }
            if pointer_released || !primary_down {
                dragging_id = None;
            }
            ui.ctx().data_mut(|d| d.insert_temp(drag_state_id, dragging_id));
            auto::server_section(ui, app, actions);
        });
    });
}

// ---------------------------------------------------------------------------------------
// Bottom action bar

pub fn bottom_bar(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    // Before a preview is on the card too: then nobody can tell whose memory it is.
    upscaler::vram::glance();
    if app.items.is_empty() && app.auto.server.as_ref().is_none_or(|s| s.items.is_empty()) {
        return;
    }
    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::same(0));
    egui::Panel::bottom("bottom").frame(frame).show(ui, |ui| {
        let ready: Vec<&Item> = app.items.iter().filter(|i| matches!(i.status, Status::Ready) && i.blocker(&app.config).is_none()).collect();
        let queued: Vec<&Item> = app.items.iter().filter(|i| matches!(i.status, Status::Queued)).collect();
        let done = app.items.iter().filter(|i| matches!(i.status, Status::Done(_))).count();
        let working = app.working();
        let batch_total = done + usize::from(working.is_some()) + queued.len();

        // 3 px aggregate batch progress bar painted cleanly along the top edge of bottom_bar while running.
        if app.running && batch_total > 0 {
            let active_frac = working
                .and_then(|it| match &it.status {
                    Status::Working(w) => w.progress.fraction,
                    _ => None,
                })
                .unwrap_or(0.0);
            let agg = ((done as f32 + active_frac) / batch_total as f32).clamp(0.0, 1.0);
            let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 3.0), egui::Sense::hover());
            let painter = ui.painter_at(bar_rect);
            painter.rect_filled(bar_rect, 0, RAISED);
            let fill_rect = egui::Rect::from_min_size(bar_rect.min, Vec2::new(bar_rect.width() * agg, bar_rect.height()));
            painter.rect_filled(fill_rect, 0, ACCENT);
        }

        egui::Frame::new().inner_margin(Margin::symmetric(14, 8)).show(ui, |ui| {
            // Pictures make do with what is left.
            let with_ai = app.items.iter().filter(|i| matches!(i.status, Status::Ready) && i.pic.is_none() && i.choices.method == Method::Ai);
            if !app.running && let Some(needs) = with_ai.map(|i| upscaler::vram::video_needs_mb_for_style(i.effective_ai_style())).max() {
                upscaler::ui::crowded(ui, needs);
            }
            ui.horizontal(|ui| {
                let ahead: Vec<&Item> = if app.running { queued.clone() } else { ready.clone() };
                let time: Duration = ahead.iter().filter_map(|i| i.estimate.map(|e| e.time)).sum();
                let bytes: u64 = ahead.iter().filter_map(|i| i.estimate.map(|e| e.bytes)).sum();

                let (status_text, status_col) = if let Some(w_item) = working
                    && let Status::Working(w) = &w_item.status
                {
                    let pct = w.progress.fraction.map(|f| format!("{:.0}%", f * 100.0)).unwrap_or_else(|| "RUN".into());
                    let eta = w.progress.eta.map(|e| format!(" · {} LEFT", units::duration(e.as_secs_f64()))).unwrap_or_default();
                    let idx_tag = if batch_total > 1 {
                        format!("{} / {} · ", done + 1, batch_total)
                    } else {
                        String::new()
                    };
                    (format!("{idx_tag}{} · {pct}{eta}", w_item.name()), TEXT)
                } else if ahead.is_empty() {
                    let text = if done > 0 { format!("{done} DONE") } else { "IDLE".into() };
                    (text, if done > 0 { GOOD } else { WEAK })
                } else {
                    (
                        format!("{} READY · ≈ {} · ≈ {}", ahead.len(), units::bytes(bytes), units::duration(time.as_secs_f64())),
                        TEXT,
                    )
                };

                // Lay out right-aligned actions first so narrow 1040 px windows truncate telemetry cleanly instead of clipping buttons.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let setup_ok = matches!(app.setup, Some(Ok(_)));
                    if app.running {
                        if theme::danger(ui, "Stop all").on_hover_text("Cancel current job and unqueue rest").clicked() {
                            actions.push(Action::StopAll);
                        }
                        if theme::secondary(ui, "Cancel").clicked() {
                            actions.push(Action::CancelCurrent);
                        }
                        if !ready.is_empty() && theme::primary(ui, &format!("Queue +{}", ready.len()), true).clicked() {
                            actions.push(Action::Start);
                        }
                    } else {
                        let label = if ready.len() > 1 { format!("Start queue ({})", ready.len()) } else { "Start".into() };
                        if theme::primary(ui, &label, setup_ok && !ready.is_empty()).on_hover_text("Start upscaling (Ctrl+Enter)").clicked() {
                            actions.push(Action::Start);
                        }
                    }
                    if done > 0 && theme::secondary(ui, "Clear done").clicked() {
                        actions.push(Action::ClearFinished);
                    }
                    auto::when_done_menu(ui, app, actions);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(theme::mono(&status_text, 11.5, status_col)).truncate())
                            .on_hover_text(&status_text);
                    });
                });
            });
        });
    });
}

fn kind(item: &Item) -> &'static str {
    if item.is_picture() { "picture" } else { "video" }
}

// ---------------------------------------------------------------------------------------
// Right Inspector Panel (compact fixed controls)

pub fn inspector_panel(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    if matches!(app.setup, Some(Err(_))) {
        return;
    }
    let Some(index) = app.selected.and_then(|id| app.items.iter().position(|i| i.id == id)) else {
        return;
    };
    if app.items[index].offer.is_none() && app.items[index].pic.is_none() {
        return;
    }
    let face_label = app.tools().and_then(|t| t.face.as_ref()).map(|f| f.kind.label());
    let is_pic = app.items[index].is_picture();
    let item_count = app.items.iter().filter(|i| i.editable() && i.is_picture() == is_pic).count();
    let config = app.config.clone();

    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::same(0));
    egui::Panel::right("inspector").frame(frame).resizable(false).exact_size(336.0).show(ui, |ui| {
        presets::row(ui, app, actions);
        let item = &mut app.items[index];
        let get_face = &mut app.get_face;
        if item.is_picture() {
            picture_inspector(ui, item, &config, item_count, face_label, get_face, actions);
        } else {
            video_inspector(ui, item, &config, item_count, face_label, get_face, actions);
        }
    });
}

/// Shared "Restore Faces" inspector control (toggle + strength slider when models are ready,
/// or 1-click download button when models aren't installed yet).
fn faces_control(
    ui: &mut egui::Ui,
    faces: &mut Option<f32>,
    face_label: Option<&str>,
    can_faces: Result<(), String>,
    config: &Config,
    get_face: &mut upscaler::ui::face::GetFaceModels,
    actions: &mut Vec<Action>,
) -> bool {
    let mut changed = false;
    let readout = match (face_label, *faces) {
        (Some(lbl), Some(s)) => format!("{:.0}% · {}", s * 100.0, lbl.to_uppercase()),
        (Some(_), None) => "OFF".into(),
        (None, _) => "NOT INSTALLED".into(),
    };
    theme::spec_header(ui, "Restore Faces", &readout);
    if face_label.is_some() {
        let mut on = faces.is_some();
        let enabled = can_faces.is_ok();
        let hover = can_faces.err().unwrap_or_else(|| "Detects faces with YuNet and restores crisp facial detail with ONNX.".into());
        let resp = ui.add_enabled(enabled, egui::Checkbox::new(&mut on, "Restore faces")).on_hover_text(&hover).on_disabled_hover_text(&hover);
        if resp.changed() {
            *faces = on.then_some(upscaler::face::DEFAULT_STRENGTH);
            changed = true;
        }
        if let Some(strength) = faces.as_mut() {
            ui.horizontal(|ui| {
                ui.label(theme::mono("STRENGTH", 10.5, WEAK));
                ui.spacing_mut().slider_width = (ui.available_width() - 56.0).max(60.0);
                let r = ui
                    .add(egui::Slider::new(strength, 0.2..=1.0).step_by(0.05).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)))
                    .on_hover_text("Blend between the upscaled face and the restored face (20%–100%).");
                changed |= r.drag_stopped() || (r.changed() && !r.dragged());
            });
        }
    } else if get_face.show_for(ui, &config.models) {
        actions.push(Action::RetrySetup);
    }
    changed
}

fn video_inspector(
    ui: &mut egui::Ui,
    item: &mut Item,
    config: &Config,
    editable_items: usize,
    face_label: Option<&str>,
    get_face: &mut upscaler::ui::face::GetFaceModels,
    actions: &mut Vec<Action>,
) {
    if item.offer.is_none() {
        return;
    }
    let editable = item.editable();
    let own_file = item.own_file();
    let item_id = item.id;
    let has_blocker = item.blocker(config).is_some();
    let scratch = item.ai_scratch(config).unwrap_or(0);
    let free_scratch = item.free_scratch;
    let mut changed = false;

    // Reserve anchored telemetry footer at bottom of inspector
    let footer_h = if has_blocker || item.output_exists || item.free_output.is_some_and(|f| item.estimate.is_some_and(|e| f < e.bytes)) {
        66.0
    } else {
        42.0
    };
    let scroll_h = (ui.available_height() - footer_h).max(120.0);

    {
        let Some(offer) = item.offer.as_deref() else { return };
        let rec = offer.recommended;
        let choices = &mut item.choices;
        let overrides = &mut item.overrides;
        let preview = &mut item.preview;
        let restored = &item.restore;
        let output = &mut item.output;
        let custom_output = &mut item.custom_output;

        egui::ScrollArea::vertical().max_height(scroll_h).auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add_enabled_ui(editable, |ui| {
                    // TARGET
                    let res_readout = offer
                        .resolution(choices.resolution)
                        .map(|r| format!("{:.1}× · {}×{}", f64::from(r.short) / f64::from(offer.media.short_side()), r.width, r.height))
                        .unwrap_or_default();
                    theme::spec_header(ui, "Target", &res_readout);
                    let res_segs: Vec<theme::Segment<u32>> = offer
                        .resolutions
                        .iter()
                        .map(|r| theme::Segment {
                            value: r.short,
                            label: short_name(r.short),
                            enabled: Ok(()),
                            hover: format!("{} × {} ({:.1}× source)", r.width, r.height, f64::from(r.short) / f64::from(offer.media.short_side())),
                            recommended: r.short == rec.resolution,
                        })
                        .collect();
                    changed |= theme::segmented(ui, &mut choices.resolution, &res_segs);

                    // ENGINE (clean 2-way: FAST | AI) + unified AI Style row + Pre-clean SD (1×)
                    ui.add_space(6.0);
                    let fits = free_scratch.is_none_or(|f| upscaler::job::scratch_fits(scratch, f));
                    let ai_enabled = match &offer.ai {
                        Ok(()) if fits => Ok(()),
                        Ok(()) => Err(format!("Needs {} free scratch; only {} free.", units::bytes(scratch), units::bytes(free_scratch.unwrap_or(0)))),
                        Err(why) => Err(why.clone()),
                    };
                    let mut active_style = overrides.style.unwrap_or(if choices.sharp && offer.sharp_ok {
                        if offer.plksr_tiny_model { AiStyle::Sharp } else { AiStyle::LegacyX4 }
                    } else {
                        AiStyle::Natural
                    });
                    if active_style == AiStyle::LegacyX4 && offer.plksr_tiny_model {
                        active_style = AiStyle::Sharp;
                    }
                    let engine_readout = match choices.method {
                        Method::Fast => match offer.engine {
                            Engine::Nvidia => "NVENC LANCZOS",
                            Engine::Cpu => "CPU LANCZOS",
                        },
                        Method::Ai => match active_style {
                            AiStyle::Natural => match offer.ai_engine {
                                Some(AiEngine::Span(Provider::TensorRtRtx)) => "SPAN · TRT",
                                Some(AiEngine::Span(Provider::DirectMl)) => "SPAN · DML",
                                _ => "AI NEURAL",
                            },
                            AiStyle::Balanced => "SRVGG · BAL",
                            AiStyle::Sharp => "PLKSR · SHARP",
                            AiStyle::Temporal => "TEMP · SPAN",
                            AiStyle::LegacyX4 => "ESRGAN X4PLUS",
                        },
                    };
                    theme::spec_header(ui, "Engine", engine_readout);
                    let eng_segs = [
                        theme::Segment {
                            value: Method::Fast,
                            label: "FAST".into(),
                            enabled: Ok(()),
                            hover: "Lanczos GPU scaling + hardware encode. Multi-realtime speed.".into(),
                            recommended: rec.method == Method::Fast,
                        },
                        theme::Segment {
                            value: Method::Ai,
                            label: "AI".into(),
                            enabled: ai_enabled,
                            hover: "Neural upscaling on GPU. Choose style below (Natural, Balanced, Sharp/ESRGAN, Temporal).".into(),
                            recommended: rec.method == Method::Ai,
                        },
                    ];
                    if theme::segmented(ui, &mut choices.method, &eng_segs) {
                        match choices.method {
                            Method::Fast => {
                                choices.faces = None;
                                overrides.style = None;
                                overrides.preclean = false;
                            }
                            Method::Ai => {
                                let default_style = if rec.sharp && offer.plksr_tiny_model {
                                    AiStyle::Sharp
                                } else if rec.sharp && offer.sharp_ok && offer.sharp_model.is_ok() {
                                    AiStyle::LegacyX4
                                } else {
                                    AiStyle::Natural
                                };
                                overrides.style = Some(default_style);
                                choices.sharp = matches!(default_style, AiStyle::LegacyX4);
                            }
                        }
                        changed = true;
                    }

                    // AI STYLE (single unified row: NAT | BAL | SHARP/ESRGAN | TEMP)
                    if choices.method == Method::Ai {
                        ui.add_space(4.0);
                        theme::spec_header(ui, "AI Style", &active_style.label().to_uppercase());
                        let sharp_seg = if offer.plksr_tiny_model {
                            theme::Segment {
                                value: AiStyle::Sharp,
                                label: "SHARP".into(),
                                enabled: Ok(()),
                                hover: AiStyle::Sharp.blurb().into(),
                                recommended: rec.sharp,
                            }
                        } else if offer.sharp_ok {
                            theme::Segment {
                                value: AiStyle::LegacyX4,
                                label: "ESRGAN".into(),
                                enabled: offer.sharp_model.clone(),
                                hover: AiStyle::LegacyX4.blurb().into(),
                                recommended: rec.sharp,
                            }
                        } else {
                            theme::Segment {
                                value: AiStyle::Sharp,
                                label: "SHARP".into(),
                                enabled: Err(format!("Requires {} in \"{}\".", upscaler::onnx::PLKSR_TINY_FILE, upscaler::tools::MODELS_FOLDER)),
                                hover: AiStyle::Sharp.blurb().into(),
                                recommended: false,
                            }
                        };
                        let style_segs = [
                            theme::Segment {
                                value: AiStyle::Natural,
                                label: "NAT".into(),
                                enabled: Ok(()),
                                hover: AiStyle::Natural.blurb().into(),
                                recommended: !rec.sharp,
                            },
                            theme::Segment {
                                value: AiStyle::Balanced,
                                label: "BAL".into(),
                                enabled: if offer.srvgg_balanced_model {
                                    Ok(())
                                } else {
                                    Err(format!("Requires {} in \"{}\".", upscaler::onnx::SRVGG_BALANCED_FILE, upscaler::tools::MODELS_FOLDER))
                                },
                                hover: AiStyle::Balanced.blurb().into(),
                                recommended: false,
                            },
                            sharp_seg,
                            theme::Segment {
                                value: AiStyle::Temporal,
                                label: "TEMP".into(),
                                enabled: if offer.temporal_span_model {
                                    Ok(())
                                } else {
                                    Err(format!("Requires {} in \"{}\".", upscaler::onnx::TEMPORAL_SPAN_FILE, upscaler::tools::MODELS_FOLDER))
                                },
                                hover: AiStyle::Temporal.blurb().into(),
                                recommended: false,
                            },
                        ];
                        if theme::segmented(ui, &mut active_style, &style_segs) {
                            overrides.style = Some(active_style);
                            choices.sharp = matches!(active_style, AiStyle::LegacyX4);
                            changed = true;
                        }

                        // Pre-clean SD (1×) for SD sources (<= 576p)
                        if offer.media.short_side() <= 576 {
                            ui.add_space(3.0);
                            let preclean_tip = if offer.preclean_model {
                                "Runs a 1× neural de-blocking pass before upscaling to clean compressed SD artifacts.".to_string()
                            } else {
                                format!(
                                    "Requires {} in \"{}\" to de-block compressed SD video before upscaling.",
                                    upscaler::onnx::PRECLEAN_SD_FILE,
                                    upscaler::tools::MODELS_FOLDER
                                )
                            };
                            let cb = ui
                                .add_enabled(offer.preclean_model, egui::Checkbox::new(&mut overrides.preclean, "Pre-clean SD (1×)"))
                                .on_hover_text(&preclean_tip)
                                .on_disabled_hover_text(&preclean_tip);
                            if cb.changed() {
                                changed = true;
                            }
                        }
                    }

                    // FACES
                    ui.add_space(6.0);
                    let video_can_faces = if choices.method != Method::Ai {
                        Err("Switch Engine to AI to restore faces on video.".into())
                    } else {
                        offer.can_faces()
                    };
                    changed |= faces_control(ui, &mut choices.faces, face_label, video_can_faces, config, get_face, actions);

                    // CODEC
                    ui.add_space(6.0);
                    let codec_readout = format!("{}{}", codec_short(choices.codec), if choices.codec.ten_bit() { " 10-BIT" } else { " 8-BIT" });
                    theme::spec_header(ui, "Codec", &codec_readout);
                    let res = offer.resolution(choices.resolution).cloned();
                    let codec_segs = |of: &[Codec]| -> Vec<theme::Segment<Codec>> {
                        of.iter().map(|&c| {
                            let why = match &res {
                                Some(r) => offer.why_not(c, r),
                                None => Some("Pick a target resolution first."),
                            };
                            theme::Segment {
                                value: c,
                                label: codec_short(c).into(),
                                enabled: why.map_or(Ok(()), |w| Err(w.to_string())),
                                hover: c.blurb().into(),
                                recommended: c == rec.codec,
                            }
                        }).collect()
                    };
                    changed |= theme::segmented(ui, &mut choices.codec, &codec_segs(&[Codec::Av1, Codec::Hevc, Codec::H264]));
                    ui.label(theme::mono("FOR EDITING", 10.5, WEAK));
                    changed |= theme::segmented(ui, &mut choices.codec, &codec_segs(&Codec::EDITING));
                    let editing = choices.codec.for_editing();

                    // QUALITY
                    ui.add_space(6.0);
                    let q_readout = if editing {
                        "ALWAYS FULL".into()
                    } else if let Some(tv) = overrides.target_vmaf {
                        format!("VMAF {}", tv.score)
                    } else {
                        choices.quality.label().to_uppercase()
                    };
                    theme::spec_header(ui, "Quality", &q_readout);
                    let q_segs: Vec<theme::Segment<Quality>> = [
                        (Quality::Balanced, "BAL"),
                        (Quality::High, "HIGH"),
                        (Quality::Maximum, "MAX"),
                    ]
                    .into_iter()
                    .map(|(q, lbl)| theme::Segment { value: q, label: lbl.into(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == rec.quality })
                    .collect();
                    if !editing {
                        if theme::segmented(ui, &mut choices.quality, &q_segs) {
                            overrides.target_vmaf = None;
                            changed = true;
                        }
                        // Opt-in Target VMAF 3-step secant CQ search for Fast SDR jobs.
                        if choices.method == Method::Fast && offer.media.dynamic() == Dynamic::Sdr {
                            let backend_lbl = if offer.libvmaf_cuda {
                                Some("libvmaf_cuda")
                            } else if offer.libvmaf {
                                Some("libvmaf")
                            } else if offer.xpsnr {
                                Some("xpsnr")
                            } else {
                                None
                            };
                            let mut vmaf_on = overrides.target_vmaf.is_some();
                            let hover = match backend_lbl {
                                Some(b) => format!("3-step secant CQ search targeting perceptual VMAF (harmonic mean via {b})."),
                                None => "Requires FFmpeg built with libvmaf_cuda, libvmaf, or xpsnr.".into(),
                            };
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                let cb = ui
                                    .add_enabled(backend_lbl.is_some(), egui::Checkbox::new(&mut vmaf_on, "Target VMAF"))
                                    .on_hover_text(&hover)
                                    .on_disabled_hover_text(&hover);
                                if cb.changed() {
                                    overrides.target_vmaf = vmaf_on.then(TargetVmaf::default);
                                    changed = true;
                                }
                                if let Some(tv) = overrides.target_vmaf.as_mut() {
                                    ui.spacing_mut().slider_width = (ui.available_width() - 48.0).max(56.0);
                                    let r = ui
                                        .add(egui::Slider::new(&mut tv.score, TargetVmaf::MIN..=TargetVmaf::MAX))
                                        .on_hover_text("Target perceptual quality score (80–99; 95 is visually transparent).");
                                    changed |= r.drag_stopped() || (r.changed() && !r.dragged());
                                }
                            });
                        }
                    }

                    // TRIM (inline right in inspector; parses AFTER widget/button mutation so IN/OUT/× commit same-frame)
                    ui.add_space(6.0);
                    let start_id = egui::Id::unique(("trim-start", item_id));
                    let end_id = egui::Id::unique(("trim-end", item_id));
                    let mut start_text: String = ui.ctx().data(|d| {
                        d.get_temp(start_id).unwrap_or_else(|| choices.trim_start.map(units::duration).unwrap_or_default())
                    });
                    let mut end_text: String = ui.ctx().data(|d| {
                        d.get_temp(end_id).unwrap_or_else(|| choices.trim_end.map(units::duration).unwrap_or_default())
                    });
                    let trim_readout = if choices.trim_start.is_some() || choices.trim_end.is_some() {
                        let s = choices.trim_start.unwrap_or(0.0);
                        let e = match (offer.media.duration, choices.trim_end) {
                            (Some(t), Some(end)) => Some(end.min(t)),
                            (Some(t), None) => Some(t),
                            (None, Some(end)) => Some(end),
                            (None, None) => None,
                        };
                        e.map(|end| format!("{} CLIP", units::duration((end - s).max(0.0)))).unwrap_or_else(|| "CUSTOM".into())
                    } else {
                        "FULL".into()
                    };
                    theme::spec_header(ui, "Trim (In / Out)", &trim_readout);
                    let preview_at = upscaler::preview::moment(&offer.media, f64::from(preview.at));
                    let mut trim_edited = false;
                    let (mut r1_focused, mut r2_focused) = (false, false);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let r1 = ui.add(egui::TextEdit::singleline(&mut start_text).hint_text("0:00").font(egui::TextStyle::Monospace).desired_width(68.0));
                        r1_focused = r1.has_focus();
                        if theme::micro_btn(ui, "IN").on_hover_text(format!("Set In to preview ({})", units::duration(preview_at))).clicked() {
                            start_text = units::duration(preview_at.floor());
                            trim_edited = true;
                        }
                        let end_hint = offer.media.duration.map(units::duration).unwrap_or_else(|| "end".into());
                        let r2 = ui.add(egui::TextEdit::singleline(&mut end_text).hint_text(end_hint).font(egui::TextStyle::Monospace).desired_width(68.0));
                        r2_focused = r2.has_focus();
                        if theme::micro_btn(ui, "OUT").on_hover_text(format!("Set Out to preview ({})", units::duration(preview_at))).clicked() {
                            end_text = units::duration(preview_at.ceil());
                            trim_edited = true;
                        }
                        if r1.changed() || r2.changed() {
                            trim_edited = true;
                        }
                        if (!start_text.is_empty() || !end_text.is_empty()) && theme::micro_btn(ui, "×").on_hover_text("Clear trim").clicked() {
                            start_text.clear();
                            end_text.clear();
                            trim_edited = true;
                        }
                    });
                    // Sync external updates (e.g. phone trim ingest) when user is not actively typing.
                    if !trim_edited && !r1_focused {
                        let cur_parsed = if start_text.trim().is_empty() { Ok(None) } else { units::parse_timestamp(&start_text).map(Some) };
                        if cur_parsed.is_ok_and(|v| v != choices.trim_start) {
                            start_text = choices.trim_start.map(units::duration).unwrap_or_default();
                        }
                    }
                    if !trim_edited && !r2_focused {
                        let cur_parsed = if end_text.trim().is_empty() { Ok(None) } else { units::parse_timestamp(&end_text).map(Some) };
                        if cur_parsed.is_ok_and(|v| v != choices.trim_end) {
                            end_text = choices.trim_end.map(units::duration).unwrap_or_default();
                        }
                    }
                    let TrimCommit { changed: trim_changed, parsed_start, parsed_end } = commit_trim_text(
                        &start_text,
                        &end_text,
                        trim_edited,
                        &mut choices.trim_start,
                        &mut choices.trim_end,
                    );
                    changed |= trim_changed;
                    let range_err = match (choices.trim_start, choices.trim_end) {
                        (Some(s), Some(e)) if e <= s => Some("End must be after start.".to_string()),
                        (None, Some(e)) if e <= 0.0 => Some("End must be after 0:00.".to_string()),
                        _ => None,
                    };
                    if let Some(err) = parsed_start.as_ref().err().map(|e| format!("In: {e}")).or_else(|| parsed_end.as_ref().err().map(|e| format!("Out: {e}"))).or(range_err) {
                        ui.label(theme::mono(err, 10.5, BAD));
                    }
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(start_id, start_text);
                        d.insert_temp(end_id, end_text);
                    });

                    // MOTION
                    ui.add_space(6.0);
                    let fps = offer.media.video.fps * if choices.deinterlace { 2.0 } else { 1.0 };
                    theme::spec_header(ui, "Motion", &format!("{} FPS", units::fps(if choices.smooth { fps * 2.0 } else { fps })));
                    let motion = [
                        theme::Segment { value: false, label: "AS IT IS".into(), enabled: Ok(()), hover: "Keeps the original's frame rate.".into(), recommended: true },
                        theme::Segment { value: true, label: "SMOOTHER".into(), enabled: offer.can_smooth(), hover: "Twice the frames: your ComfyUI makes one between every two. Takes longer, and films lose some of their film look.".into(), recommended: false },
                    ];
                    changed |= theme::segmented(ui, &mut choices.smooth, &motion);

                    // COLOURS
                    ui.add_space(6.0);
                    changed |= colours::control(ui, item_id, &mut choices.colours, offer.can_colour());

                    // REPAIR and SOUND
                    ui.add_space(6.0);
                    changed |= restore::controls(ui, item_id, offer, choices, restored, actions);

                    if own_file {
                        ui.add_space(6.0);
                        if let Some(mark) = mark_row(ui, choices.clean, preview.view.marking, offer.can_clean()) {
                            preview.view.marking = mark;
                            if !mark {
                                changed |= choices.clean.take().is_some();
                            }
                        }
                        if choices.clean.is_some() {
                            ui.label(RichText::new("Best for small marks on a plain background; over detail it leaves a soft patch.").color(WEAK).size(11.0));
                        }
                    }

                    // MORE (Container, Deinterlace, Smaller, Output Path)
                    ui.add_space(6.0);
                    let mut more_tags: Vec<&str> = Vec::new();
                    more_tags.push(match choices.container() {
                        Container::Mkv => "MKV",
                        Container::Mp4 => "MP4",
                        Container::Mov => "MOV",
                    });
                    if choices.deinterlace {
                        more_tags.push("DEINT");
                    }
                    if choices.smaller {
                        more_tags.push("UHQ");
                    }
                    if *custom_output {
                        more_tags.push("CUSTOM PATH");
                    }
                    egui::CollapsingHeader::new(theme::mono(format!("MORE · {}", more_tags.join(" · ")), 11.0, WEAK))
                        .id_salt(("more", item_id))
                        .show(ui, |ui| {
                            let losses = offer.losses(Container::Mp4);
                            let mp4_hover = if losses.is_empty() { "Widest device compatibility.".to_string() } else { losses.join(" ") };
                            let cont_segs = [
                                theme::Segment { value: Container::Mkv, label: "MKV".into(), enabled: Ok(()), hover: "Keeps every audio and subtitle track.".into(), recommended: true },
                                theme::Segment { value: Container::Mp4, label: "MP4".into(), enabled: Ok(()), hover: mp4_hover, recommended: false },
                            ];
                            if !editing {
                                changed |= theme::segmented(ui, &mut choices.container, &cont_segs);
                            }
                            let losses = offer.losses(choices.container());
                            if !losses.is_empty() {
                                ui.label(RichText::new(losses.join(" ")).color(WARN).size(11.5));
                            }
                            if offer.media.video.interlaced || choices.deinterlace {
                                changed |= ui.checkbox(&mut choices.deinterlace, "Deinterlace").changed();
                            }
                            if offer.smaller_ok && choices.codec == Codec::Av1 {
                                changed |= ui.checkbox(&mut choices.smaller, "UHQ AV1 (smaller, ~3× slower)").changed();
                            }
                            ui.add_space(4.0);
                            ui.add(egui::Label::new(theme::mono(output.display().to_string(), 10.5, WEAK)).truncate());
                            ui.horizontal(|ui| {
                                if theme::micro_btn(ui, "SAVE AS…").clicked() {
                                    let ext = choices.container().ext();
                                    let mut dialog = rfd::FileDialog::new().set_title("Save upscaled video as").add_filter(ext.to_uppercase(), &[ext]);
                                    if let Some(dir) = output.parent() {
                                        dialog = dialog.set_directory(dir);
                                    }
                                    if let Some(name) = output.file_name() {
                                        dialog = dialog.set_file_name(name.to_string_lossy());
                                    }
                                    if let Some(path) = dialog.save_file() {
                                        *output = path;
                                        *custom_output = true;
                                        changed = true;
                                    }
                                }
                                if *custom_output && theme::micro_btn(ui, "DEFAULT").clicked() {
                                    *custom_output = false;
                                    changed = true;
                                }
                            });
                            if !offer.notes.is_empty() {
                                ui.add_space(4.0);
                                for n in &offer.notes {
                                    ui.label(RichText::new(format!("• {n}")).color(WEAK).size(11.0));
                                }
                            }
                        });

                    if editable && editable_items > 1 {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(theme::mono("APPLY TO ALL VIDEOS", 10.5, WEAK));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if theme::micro_btn(ui, "SYNC").clicked() {
                                    actions.push(Action::ApplyToAll(item_id));
                                }
                            });
                        });
                    }
                });
            });
        });
    }

    // Anchored Estimate Footer Strip
    estimate_footer(ui, item, config);

    if changed {
        actions.push(Action::Changed(item.id));
    }
}

fn picture_inspector(
    ui: &mut egui::Ui,
    item: &mut Item,
    config: &Config,
    editable_items: usize,
    face_label: Option<&str>,
    get_face: &mut upscaler::ui::face::GetFaceModels,
    actions: &mut Vec<Action>,
) {
    let editable = item.editable();
    let has_blocker = item.blocker(config).is_some();
    let footer_h = if has_blocker || item.output_exists { 66.0 } else { 42.0 };
    let scroll_h = (ui.available_height() - footer_h).max(120.0);

    let Some(p) = &item.pic else { return };
    let offer = p.offer.as_ref();
    let (w0, h0) = (offer.media.video.width, offer.media.video.height);
    let rec = offer.recommended;
    let mut c = p.choices;
    let mut changed = false;
    let mut save_as = None;
    let mut default_name = false;

    egui::ScrollArea::vertical().max_height(scroll_h).auto_shrink([false, false]).show(ui, |ui| {
        egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(editable, |ui| {
                // SCALE
                let (w, h) = c.size.of(w0, h0);
                theme::spec_header(ui, "Scale", &format!("{w}×{h} · {:.1} MP", f64::from(w) * f64::from(h) / 1e6));
                let size_segs: Vec<theme::Segment<picture::Size>> = offer
                    .sizes
                    .iter()
                    .map(|&s| {
                        let (sw, sh) = s.of(w0, h0);
                        theme::Segment {
                            value: s,
                            label: s.label(),
                            enabled: Ok(()),
                            hover: format!("{sw} × {sh} ({:.1}×)", f64::from(sw) / f64::from(w0)),
                            recommended: s == rec.size,
                        }
                    })
                    .collect();
                changed |= theme::segmented(ui, &mut c.size, &size_segs);

                // ENGINE (unified 3-way)
                ui.add_space(6.0);
                let eng_lbl = match (c.method, c.sharp && offer.styles) {
                    (Method::Fast, _) => "LANCZOS",
                    (Method::Ai, true) => "ESRGAN X4PLUS",
                    (Method::Ai, false) => "SPAN · NATURAL",
                };
                theme::spec_header(ui, "Engine", eng_lbl);
                let mut eng = match (c.method, c.sharp && offer.styles) {
                    (Method::Fast, _) => PictureEngineChoice::Fast,
                    (Method::Ai, false) => PictureEngineChoice::AiNatural,
                    (Method::Ai, true) => PictureEngineChoice::AiSharp,
                };
                let mut eng_segs = vec![
                    theme::Segment { value: PictureEngineChoice::Fast, label: "FAST".into(), enabled: Ok(()), hover: "Instant Lanczos scaling.".into(), recommended: rec.method == Method::Fast },
                    theme::Segment {
                        value: PictureEngineChoice::AiNatural,
                        label: if offer.styles { "AI NAT".into() } else { "AI".into() },
                        enabled: offer.ai.clone(),
                        hover: "SPAN neural upscale: faithful detail, under a second for most photos.".into(),
                        recommended: rec.method == Method::Ai && !rec.sharp,
                    },
                ];
                if offer.styles {
                    let sharp_ok = offer.ai.clone().and_then(|()| offer.sharp_model.clone());
                    eng_segs.push(theme::Segment {
                        value: PictureEngineChoice::AiSharp,
                        label: "AI SHARP".into(),
                        enabled: sharp_ok,
                        hover: "Real-ESRGAN x4plus: crisp redrawn texture for soft/small photos.".into(),
                        recommended: rec.method == Method::Ai && rec.sharp,
                    });
                }
                if theme::segmented(ui, &mut eng, &eng_segs) {
                    match eng {
                        PictureEngineChoice::Fast => c.method = Method::Fast,
                        PictureEngineChoice::AiNatural => {
                            c.method = Method::Ai;
                            c.sharp = false;
                        }
                        PictureEngineChoice::AiSharp => {
                            c.method = Method::Ai;
                            c.sharp = true;
                        }
                    }
                    changed = true;
                }
                if c.method == Method::Ai && c.sharp && offer.styles {
                    ui.horizontal(|ui| {
                        ui.label(theme::mono("STRENGTH", 10.5, WEAK));
                        ui.spacing_mut().slider_width = (ui.available_width() - 48.0).max(60.0);
                        let r = ui.add(egui::Slider::new(&mut c.strength, 0..=picture::FULL)).on_hover_text("0 looks like AI NAT, 100 is all of AI SHARP. Between them both models run, and their pictures are mixed.");
                        // While it is dragged the preview follows; the rest waits for the end.
                        changed |= r.drag_stopped() || (r.changed() && !r.dragged());
                    });
                }

                // OLD PHOTO
                ui.add_space(6.0);
                theme::spec_header(ui, "Repair", if c.old_photo { "GRAIN · FADED COLOURS" } else { "OFF" });
                let can = offer.can_repair();
                let hover = can.clone().err().unwrap_or_else(|| "Takes out grain and brings faded colours back, as much as this picture needs. The original stays as it is.".into());
                changed |= ui.add_enabled(can.is_ok(), egui::Checkbox::new(&mut c.old_photo, "Old photo")).on_hover_text(&hover).on_disabled_hover_text(&hover).changed();

                // FACES
                ui.add_space(6.0);
                changed |= faces_control(ui, &mut c.faces, face_label, offer.can_faces(), config, get_face, actions);

                // FORMAT
                ui.add_space(6.0);
                let orig = Some(Format::of(&offer.media)).filter(|&f| f != Format::Png || offer.media.video.codec == "png");
                let fmt_note = if Some(c.format) == orig { "AS ORIGINAL" } else { c.format.label() };
                theme::spec_header(ui, "Format", fmt_note);
                let fmt_segs: Vec<theme::Segment<Format>> = Format::ALL
                    .into_iter()
                    .map(|f| theme::Segment {
                        value: f,
                        label: f.label().into(),
                        enabled: offer.why_not(f, c.size).map_or(Ok(()), |w| Err(w.to_string())),
                        hover: f.blurb().into(),
                        recommended: f == rec.format,
                    })
                    .collect();
                changed |= theme::segmented(ui, &mut c.format, &fmt_segs);

                // COLOURS
                ui.add_space(6.0);
                changed |= colours::control(ui, item.id, &mut c.colours, offer.can_colour());

                // OUTPUT PATH & SYNC
                ui.add_space(6.0);
                let path_tag = if item.custom_output { "CUSTOM PATH" } else { "DEFAULT PATH" };
                egui::CollapsingHeader::new(theme::mono(format!("MORE · {path_tag}"), 11.0, WEAK))
                    .id_salt(("more", item.id))
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(theme::mono(item.output.display().to_string(), 10.5, WEAK)).truncate());
                        ui.horizontal(|ui| {
                            if theme::micro_btn(ui, "SAVE AS…").clicked() {
                                let ext = c.format.ext();
                                let mut dialog = rfd::FileDialog::new().set_title("Save upscaled picture as").add_filter(ext.to_uppercase(), &[ext]);
                                if let Some(dir) = item.output.parent() {
                                    dialog = dialog.set_directory(dir);
                                }
                                if let Some(name) = item.output.file_name() {
                                    dialog = dialog.set_file_name(name.to_string_lossy());
                                }
                                save_as = dialog.save_file();
                            }
                            if item.custom_output && theme::micro_btn(ui, "DEFAULT").clicked() {
                                default_name = true;
                            }
                        });
                        for n in &offer.notes {
                            ui.label(RichText::new(format!("• {n}")).color(WEAK).size(11.0));
                        }
                    });

                if editable && editable_items > 1 {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(theme::mono("APPLY TO ALL PICTURES", 10.5, WEAK));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::micro_btn(ui, "SYNC").clicked() {
                                actions.push(Action::ApplyToAll(item.id));
                            }
                        });
                    });
                }
            });
        });
    });

    if let Some(path) = save_as {
        item.output = path;
        item.custom_output = true;
        changed = true;
    }
    if default_name {
        item.custom_output = false;
        changed = true;
    }
    if let Some(p) = &mut item.pic {
        p.choices = c;
    }

    estimate_footer(ui, item, config);

    if changed {
        actions.push(Action::Changed(item.id));
    }
}

fn estimate_footer(ui: &mut egui::Ui, item: &Item, config: &Config) {
    let Some(e) = item.estimate else { return };
    theme::panel_frame(theme::BG).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::mono(format!("≈ {}", units::bytes(e.bytes)), 11.5, TEXT));
            ui.label(theme::mono("·", 11.5, WEAK));
            ui.label(theme::mono(format!("≈ {}", units::duration(e.time.as_secs_f64())), 11.5, TEXT));
            if let Some((w, h)) = item.out_size() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(theme::mono(format!("{w}×{h}"), 11.5, WEAK));
                });
            }
        });
        if let Some(why) = item.blocker(config) {
            ui.label(theme::mono(why, 10.5, BAD));
        } else if item.free_output.is_some_and(|free| free < e.bytes) {
            ui.label(theme::mono(format!("LOW DISK: {} FREE", units::bytes(item.free_output.unwrap_or(0))), 10.5, WARN));
        } else if item.output_exists && !matches!(item.status, Status::Done(_)) {
            ui.label(theme::mono("OVERWRITES EXISTING FILE", 10.5, WARN));
        }
    });
}

// ---------------------------------------------------------------------------------------
// Center Hero Canvas (Preview-First, Non-Scrolling)

pub fn central(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(12));
    egui::CentralPanel::default_margins().frame(frame).show(ui, |ui| {
        if let Some(Err(_)) = &app.setup {
            setup_needed(ui, &mut app.get_ffmpeg, actions);
            return;
        }
        let Some(index) = app.selected.and_then(|id| app.items.iter().position(|i| i.id == id)) else {
            welcome(ui, app, actions);
            return;
        };
        let sign_in = (app.prefs.sign_in(), app.browsers.clone());
        let item = &mut app.items[index];
        center_stage(ui, item, &sign_in, &app.post, actions);
    });
}

fn setup_needed(ui: &mut egui::Ui, get: &mut upscaler::ui::ffmpeg::Getter, actions: &mut Vec<Action>) {
    ui.add_space(36.0);
    theme::card(ui, |ui| {
        ui.label(theme::mono("FFMPEG REQUIRED", 14.0, BAD));
        ui.add_space(4.0);
        let here = get.show(ui);
        ui.add_space(8.0);
        if theme::micro_btn(ui, "CHECK AGAIN").clicked() || here {
            actions.push(Action::RetrySetup);
        }
    });
}

fn welcome(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let avail = ui.available_size();
    ui.add_space((avail.y * 0.16).max(20.0));
    ui.vertical_centered(|ui| {
        ui.set_max_width(580.0);
        let fill = if hovering { theme::ACCENT_SOFT } else { SURFACE };
        let stroke = Stroke::new(if hovering { 2.0 } else { 1.0 }, if hovering { ACCENT } else { BORDER });
        egui::Frame::new().fill(fill).stroke(stroke).corner_radius(RADIUS).inner_margin(Margin::symmetric(32, 36)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), egui::Sense::hover());
                ui.painter().rect_filled(icon_rect, RADIUS, ACCENT);
                ui.painter().text(icon_rect.center(), egui::Align2::CENTER_CENTER, "⬆", egui::FontId::proportional(22.0), Color32::WHITE);
                ui.add_space(12.0);
                ui.label(theme::strong(if hovering { "DROP TO QUEUE" } else { "DROP MEDIA OR FOLDERS" }, 20.0));
                ui.add_space(4.0);
                ui.label(theme::mono("VIDEOS · PICTURES · WEB URLS · PHONE LAN", 11.5, WEAK));
                ui.add_space(18.0);
                ui.columns(3, |cols| {
                    cols[0].vertical_centered(|ui| {
                        if theme::primary(ui, "+ Files", true).on_hover_text("Ctrl+O").clicked() {
                            actions.push(Action::Pick);
                        }
                    });
                    cols[1].vertical_centered(|ui| {
                        if theme::secondary(ui, "+ Folder").clicked() {
                            actions.push(Action::PickFolder);
                        }
                    });
                    cols[2].vertical_centered(|ui| {
                        if theme::secondary(ui, "From URL").clicked() {
                            toggle_link_box(ui);
                        }
                    });
                });
                ui.add_space(10.0);
                ui.label(theme::mono("CTRL+O BROWSE · CTRL+V PASTE URLS/FILES · ↑/↓ NAVIGATE", 10.5, WEAK));
                ui.add_space(6.0);
                link_box(ui, app, actions);
            });
        });
        if let Some(Ok((tools, _))) = &app.setup
            && tools.ai.is_none()
        {
            ui.add_space(10.0);
            ui.label(theme::mono("AI ENGINE NOT FOUND", 11.0, WARN));
        }
    });
}

type SignIn = (Option<upscaler::fetch::SignIn>, Vec<Browser>);

fn center_stage(ui: &mut egui::Ui, item: &mut Item, sign_in: &SignIn, post: &post::Post, actions: &mut Vec<Action>) {
    // Non-probed / downloading states fill the center cleanly.
    match &item.status {
        Status::Downloading(_) => {
            download_card(ui, item, actions);
            return;
        }
        Status::DownloadWaiting => {
            theme::card(ui, |ui| {
                ui.label(theme::mono("DOWNLOAD QUEUED", 13.0, TEXT));
                ui.label(theme::weak(format!("Max {} concurrent downloads.", crate::MAX_DOWNLOADS)));
            });
            return;
        }
        Status::DownloadFailed(message) => {
            let message = message.clone();
            let site = item.link.as_deref().is_some_and(|l| !upscaler::fetch::is_direct(l));
            theme::card(ui, |ui| {
                ui.label(theme::mono("DOWNLOAD FAILED", 13.0, BAD));
                let mut text = message;
                ui.add(egui::TextEdit::multiline(&mut text).desired_rows(3).desired_width(f32::INFINITY));
                if site {
                    sign_in_picker(ui, sign_in, "try-again", actions);
                }
                ui.horizontal(|ui| {
                    if theme::primary(ui, "Retry", true).clicked() {
                        actions.push(Action::RetryDownload(item.id));
                    }
                    if site && theme::secondary(ui, "Update yt-dlp").clicked() {
                        actions.push(Action::UpdateYtdlp);
                    }
                });
            });
            return;
        }
        Status::Analysing => {
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(theme::mono(format!("PROBING {}", item.name()), 12.0, TEXT));
                });
            });
            return;
        }
        Status::Unusable(message) => {
            theme::card(ui, |ui| {
                ui.label(theme::mono("UNUSABLE MEDIA", 13.0, BAD));
                ui.label(theme::weak(message));
            });
            return;
        }
        _ => {}
    }

    // 1) Compact File Spec Bar
    spec_bar(ui, item, actions);
    ui.add_space(8.0);

    if let Some(e) = &item.hand_error {
        ui.label(theme::mono(format!("Cubiculum didn't open: {e}"), 11.0, BAD));
        ui.add_space(8.0);
    }

    // 2) Active / Done / Failed compact status strip (only when relevant)
    match &item.status {
        Status::Working(_) => {
            working_strip(ui, item, actions);
            ui.add_space(8.0);
        }
        Status::Done(_) => {
            done_strip(ui, item, post, actions);
            ui.add_space(8.0);
        }
        Status::Failed(msg) => {
            let msg = msg.clone();
            egui::Frame::new().fill(theme::ACCENT_SOFT).stroke(Stroke::new(1.0, BAD)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(theme::mono("JOB FAILED", 11.5, BAD));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "RETRY").clicked() {
                            actions.push(Action::Retry(item.id));
                        }
                    });
                });
                let mut text = msg;
                ui.add(egui::TextEdit::multiline(&mut text).desired_rows(2).desired_width(f32::INFINITY));
            });
            ui.add_space(8.0);
        }
        _ => {}
    }

    // 3) Hero Before/After Preview Canvas filling all remaining height
    if item.is_picture() {
        picture_stage(ui, item, actions);
    } else {
        video_stage(ui, item, actions);
    }
}

fn spec_bar(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::symmetric(10, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let narrow = ui.available_width() < 470.0;
        // Row 1: Right-aligned action controls laid out first so long filenames truncate cleanly at 1040×660.
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if !matches!(item.status, Status::Working(_)) && theme::micro_btn(ui, "×").on_hover_text("Remove (Delete)").clicked() {
                    actions.push(Action::Remove(item.id));
                }
                if !matches!(item.status, Status::Working(_)) {
                    let cub_lbl = if narrow { "CUBICULUM" } else { "EDIT IN CUBICULUM" };
                    if theme::micro_btn(ui, cub_lbl)
                        .on_hover_text("Change it by saying what you want, fill in a place, or turn a picture into a clip. Opens the finished file if there is one.")
                        .clicked()
                    {
                        actions.push(Action::OpenInCubiculum(item.id));
                    }
                }
                if let Some(p) = &item.pic
                    && upscaler::preview::is_large_picture(p.offer.media.video.width, p.offer.media.video.height)
                {
                    let mut mode = item.preview.quick_crop;
                    let segs = [
                        theme::Segment { value: true, label: "1:1".into(), enabled: Ok(()), hover: "Fast 768×768 center crop at 1:1".into(), recommended: false },
                        theme::Segment { value: false, label: "FULL".into(), enabled: Ok(()), hover: "Render full picture (reused on Start)".into(), recommended: false },
                    ];
                    ui.allocate_ui(Vec2::new(104.0, 26.0), |ui| {
                        if theme::segmented(ui, &mut mode, &segs) {
                            actions.push(Action::ToggleQuickCrop(item.id));
                        }
                    });
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let title_r = ui
                        .add(egui::Label::new(theme::strong(item.name(), 14.0)).truncate().sense(egui::Sense::click()))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!("{}\nClick to show in Explorer", item.path.display()));
                    if title_r.clicked() && item.path.exists() {
                        crate::reveal(&item.path);
                    }
                });
            });
        });

        // Row 2: Full-width truncated monospace specs.
        if let Some(p) = &item.pic {
            let m = &p.offer.media;
            let v = &m.video;
            let codec = if v.codec == "mjpeg" { "JPEG".to_string() } else { v.codec.to_uppercase() };
            let alpha = if v.alpha { " · ALPHA" } else { "" };
            let meta = format!(
                "{}×{} · {:.1} MP · {codec} {}-BIT{alpha} · {}",
                v.width,
                v.height,
                f64::from(v.width) * f64::from(v.height) / 1e6,
                v.bit_depth,
                units::bytes(m.file_size)
            );
            ui.add(egui::Label::new(theme::mono(&meta, 11.0, WEAK)).truncate()).on_hover_text(meta);
        } else if let Some(offer) = &item.offer {
            let m = &offer.media;
            let v = &m.video;
            let dur = m.duration.map(|d| format!(" · {}", units::duration(d))).unwrap_or_default();
            let dyn_tag = match m.dynamic() {
                Dynamic::Sdr => "",
                Dynamic::Hdr10 => " · HDR10",
                Dynamic::Hlg => " · HLG",
            };
            let intl = if v.interlaced { "i" } else { "" };
            let meta = format!(
                "{}×{}{intl} · {} FPS{dur} · {} {}-BIT{dyn_tag} · {}",
                v.width,
                v.height,
                units::fps(v.fps),
                v.codec.to_uppercase(),
                v.bit_depth,
                units::bytes(m.file_size)
            );
            ui.add(egui::Label::new(theme::mono(&meta, 11.0, WEAK)).truncate()).on_hover_text(meta);
        }
    });
}

fn working_strip(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Working(w) = &item.status else { return };
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, ACCENT)).corner_radius(RADIUS).inner_margin(Margin::symmetric(10, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let p = &w.progress;
        let stage = if w.cancelling { "STOPPING…" } else if p.stage.is_empty() { "STARTING…" } else { &p.stage };
        let mut facts = vec![units::duration(w.started.elapsed().as_secs_f64())];
        if let Some(eta) = p.eta {
            facts.push(format!("{} left", units::duration(eta.as_secs_f64())));
        }
        if let Some(fps) = p.fps {
            facts.push(format!("{fps:.0} fps"));
        }
        if let Some(speed) = p.speed {
            facts.push(format!("{speed:.1}× RT"));
        }
        let facts_line = facts.join(" · ");

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !w.cancelling,
                        egui::Button::new(theme::mono("CANCEL", 11.0, TEXT))
                            .fill(RAISED)
                            .stroke(Stroke::new(1.0, BORDER))
                            .corner_radius(RADIUS)
                            .min_size(Vec2::new(0.0, 22.0)),
                    )
                    .clicked()
                {
                    actions.push(Action::CancelCurrent);
                }
                if let Some(f) = p.fraction {
                    ui.label(theme::mono(format!("{:.0}%", f * 100.0), 12.5, ACCENT_HI));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(theme::mono(stage.to_uppercase(), 11.5, TEXT)).truncate());
                });
            });
        });
        ui.add(egui::Label::new(theme::mono(&facts_line, 10.5, WEAK)).truncate()).on_hover_text(facts_line);
        ui.add_space(4.0);
        theme::progress(ui, p.fraction, 4.0);
    });
}

fn done_strip(ui: &mut egui::Ui, item: &Item, post: &post::Post, actions: &mut Vec<Action>) {
    let Status::Done(d) = &item.status else { return };
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, GOOD.gamma_multiply(0.65))).corner_radius(RADIUS).inner_margin(Margin::symmetric(10, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let narrow = ui.available_width() < 560.0;
        let secs = d.took.as_secs_f64().max(0.001);
        let mut facts = vec![units::bytes(d.bytes), units::duration(secs)];
        if let Some(offer) = &item.offer
            && let Some(len) = offer.media.duration
        {
            facts.push(format!("{:.1}× RT", len / secs));
        }
        let text = if d.output == item.path {
            format!("ORIGINAL SAVED · {}", units::bytes(d.bytes))
        } else {
            format!("DONE · {}", facts.join(" · "))
        };
        let draw_actions = |ui: &mut egui::Ui, actions: &mut Vec<Action>| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if theme::micro_primary(ui, if item.is_picture() { "OPEN" } else { "▶ PLAY" }, true).clicked() {
                crate::play(&d.output);
            }
            if d.output_is_file && item.copy.as_ref().is_none_or(|c| c.result.is_some()) {
                egui::containers::menu::MenuButton::from_button(theme::micro_button("SMALL COPY")).ui(ui, |ui| {
                    for p in share::Preset::ALL {
                        if ui.button(p.label()).clicked() {
                            actions.push(Action::Copy(item.id, p));
                        }
                    }
                });
            }
            if d.output_is_file {
                post::button(ui, post, &d.output, actions);
            }
            if theme::micro_btn(ui, "FOLDER").clicked() {
                crate::reveal(&d.output);
            }
            if !d.original_gone && !d.deleting && (item.offer.is_some() || item.pic.is_some()) && theme::micro_btn(ui, "REDO").clicked() {
                actions.push(Action::Redo(item.id));
            }
            if !d.original_gone && !d.deleting && d.output != item.path && d.output_is_file && theme::micro_btn(ui, "TRASH ORIG").on_hover_text("Move original to Recycle Bin").clicked() {
                actions.push(Action::AskDeleteOriginal(item.id));
            }
        };

        if narrow {
            ui.horizontal(|ui| {
                theme::led(ui, GOOD);
                ui.add(egui::Label::new(theme::mono(&text, 11.5, GOOD)).truncate()).on_hover_text(&text);
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| draw_actions(ui, actions));
        } else {
            ui.horizontal(|ui| {
                theme::led(ui, GOOD);
                ui.add(egui::Label::new(theme::mono(&text, 11.5, GOOD)).truncate()).on_hover_text(&text);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if !d.original_gone && !d.deleting && d.output != item.path && d.output_is_file && theme::micro_btn(ui, "TRASH ORIG").on_hover_text("Move original to Recycle Bin").clicked() {
                        actions.push(Action::AskDeleteOriginal(item.id));
                    }
                    if !d.original_gone && !d.deleting && (item.offer.is_some() || item.pic.is_some()) && theme::micro_btn(ui, "REDO").clicked() {
                        actions.push(Action::Redo(item.id));
                    }
                    if theme::micro_btn(ui, "FOLDER").clicked() {
                        crate::reveal(&d.output);
                    }
                    if d.output_is_file {
                        post::button(ui, post, &d.output, actions);
                    }
                    if d.output_is_file && item.copy.as_ref().is_none_or(|c| c.result.is_some()) {
                        egui::containers::menu::MenuButton::from_button(theme::micro_button("SMALL COPY")).ui(ui, |ui| {
                            for p in share::Preset::ALL {
                                if ui.button(p.label()).clicked() {
                                    actions.push(Action::Copy(item.id, p));
                                }
                            }
                        });
                    }
                    if theme::micro_primary(ui, if item.is_picture() { "OPEN" } else { "▶ PLAY" }, true).clicked() {
                        crate::play(&d.output);
                    }
                });
            });
        }
        if d.deleting {
            ui.label(theme::mono("MOVING ORIGINAL TO RECYCLE BIN…", 10.5, WEAK));
        } else if d.original_gone {
            ui.label(theme::mono("ORIGINAL IN RECYCLE BIN", 10.5, WEAK));
        }
        post::line(ui, post, &d.output);
        if let Some(e) = &d.delete_error {
            ui.label(theme::mono(e, 10.5, BAD));
        }
        if let Some(c) = &item.copy {
            ui.horizontal_wrapped(|ui| match &c.result {
                None => {
                    let done = c.fraction.map(|f| format!(" {:.0}%", f * 100.0)).unwrap_or_default();
                    ui.label(theme::mono(format!("MAKING A COPY · {}{done}", c.preset.label().to_uppercase()), 10.5, WEAK));
                    if theme::micro_btn(ui, "CANCEL").clicked() {
                        actions.push(Action::CancelCopy(item.id));
                    }
                }
                Some(Ok((file, bytes))) => {
                    ui.label(theme::mono(format!("COPY SAVED · {} · {}", c.preset.label().to_uppercase(), units::bytes(*bytes)), 10.5, GOOD));
                    if theme::micro_btn(ui, "SHOW COPY").clicked() {
                        crate::reveal(file);
                    }
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(format!("No copy was made: {e}")).size(11.5).color(BAD));
                }
            });
        }
    });
}

/// The comparison, with the marked place outlined. Some when the user has just marked another
/// one (none if the box was too small to be meant). `shown` is the part of the video that is seen:
/// not its black bars, when they are cut off.
fn show_marking(ui: &mut egui::Ui, view: &mut compare::View, pair: &compare::ModePair, max_height: f32, area: Option<Area>, shown: Area) -> Option<Option<Area>> {
    if !view.marking {
        let (w, h) = (shown.w.max(1) as f32, shown.h.max(1) as f32);
        view.marked = area.map(|a| {
            let corner = egui::pos2((a.x as f32 - shown.x as f32) / w, (a.y as f32 - shown.y as f32) / h);
            egui::Rect::from_min_size(corner, Vec2::new(a.w as f32 / w, a.h as f32 / h))
        });
    }
    let marked = compare::show_with_modes(ui, view, pair, max_height);
    marked.then(|| {
        let a = view.marked.and_then(|r| Area::between(r.min.into(), r.max.into(), (shown.w, shown.h)))?;
        Some(Area { x: a.x + shown.x, y: a.y + shown.y, ..a })
    })
}

/// The row that marks a place and forgets it. Some(true) to mark one, Some(false) to forget.
fn mark_row(ui: &mut egui::Ui, area: Option<Area>, marking: bool, usable: Result<(), String>) -> Option<bool> {
    let readout = area.map_or_else(|| "OFF".to_string(), |a| format!("{}×{} PX", a.w, a.h));
    theme::spec_header(ui, "Clean up an area", &readout);
    let mut asked = None;
    ui.horizontal(|ui| {
        let label = if marking { "DRAW ON THE PREVIEW…" } else if area.is_some() { "DRAW AGAIN" } else { "DRAW A BOX" };
        let r = ui.add_enabled(usable.is_ok() && !marking, theme::micro_button(label));
        let hover = "Fills in a place you mark, such as a date stamp or a scratch, from what is around it. Your original isn't changed.";
        if r.on_hover_text(hover).on_disabled_hover_text(usable.err().unwrap_or_else(|| "Drag over the place in the preview.".into())).clicked() {
            asked = Some(true);
        }
        if (area.is_some() || marking) && theme::micro_btn(ui, "×").on_hover_text("Leave it as it is").clicked() {
            asked = Some(false);
        }
    });
    asked
}

fn video_stage(ui: &mut egui::Ui, item: &mut Item, actions: &mut Vec<Action>) {
    let wanted = item.preview_key();
    let editable = item.editable();
    let item_id = item.id;
    let Some(offer) = item.offer.as_deref() else { return };
    let preview = &mut item.preview;
    let choices = &mut item.choices;
    let footer_h = 34.0;
    let canvas_h = (ui.available_height() - footer_h).max(200.0);

    match &preview.shown {
        Some((key, before, after)) => {
            let aspect = before.size_vec2().x / before.size_vec2().y.max(1.0);
            let method = match key.method {
                Method::Fast => "FAST",
                Method::Ai => match key.ai_style {
                    AiStyle::Natural => "AI",
                    AiStyle::Balanced => "AI BAL",
                    AiStyle::Sharp => "AI SHARP",
                    AiStyle::Temporal => "AI TEMP",
                    AiStyle::LegacyX4 => "AI SHARP",
                },
            };
            let after_label = format!("{method} · {}", short_name(key.resolution));
            let fast = preview.fast_tex.as_ref().filter(|(fk, _)| *fk == *key).map(|(_, t)| t.id());
            let pair = compare::ModePair {
                before: Some(before.id()),
                fast,
                after: after.id(),
                aspect,
                after_px: after.size()[0] as u32,
                labels: ("SRC", &after_label),
                overlay: None,
                is_ai: key.method == Method::Ai,
            };
            let v = &offer.media.video;
            preview.view.marking &= editable;
            let shown = key.repair.bars.unwrap_or(Area { x: 0, y: 0, w: v.width, h: v.height });
            if let Some(area) = show_marking(ui, &mut preview.view, &pair, canvas_h, choices.clean, shown) {
                choices.clean = area;
                actions.push(Action::Changed(item_id));
            }
        }
        None => {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), canvas_h), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, CANVAS);
            ui.painter().rect_stroke(rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
            let msg = if preview.error.is_some() { "NO PREVIEW" } else { "RENDERING PREVIEW FRAME…" };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::new(12.0, egui::FontFamily::Monospace), WEAK);
        }
    }

    ui.add_space(6.0);
    // Scrubber & status bar
    ui.horizontal(|ui| {
        let at = upscaler::preview::moment(&offer.media, f64::from(preview.at));
        let total_s = offer.media.duration.filter(|&d| d > 0.0);
        let stamp = match total_s {
            Some(total) => format!("{} / {}", units::duration(at), units::duration(total)),
            None => units::duration(at),
        };
        ui.label(theme::mono(stamp, 11.5, TEXT));
        let mut nudged = false;
        if let Some(total) = total_s {
            let step = (5.0 / total) as f32;
            if theme::micro_btn(ui, "-5s").clicked() {
                preview.at = (preview.at - step).clamp(0.0, 1.0);
                nudged = true;
            }
            if theme::micro_btn(ui, "+5s").clicked() {
                preview.at = (preview.at + step).clamp(0.0, 1.0);
                nudged = true;
            }
        }
        let status_reserve = if preview.pending.is_some() { 150.0 } else { 10.0 };
        ui.spacing_mut().slider_width = (ui.available_width() - status_reserve).max(80.0);
        let r = ui.add(egui::Slider::new(&mut preview.at, 0.0..=1.0).show_value(false));
        let dragging = r.dragged();
        if dragging && r.changed() {
            preview.cancel_pending();
            actions.push(Action::ScrubPreview(item_id, preview.at));
        }
        if nudged || r.drag_stopped() || (r.changed() && !dragging) {
            preview.debounce();
        }
        if preview.pending.is_some() {
            ui.spinner();
            let lbl = if preview.viewport_staged { "1:1 AI · REFINING" } else { "UPDATING" };
            ui.label(theme::mono(lbl, 10.5, WEAK));
        }
        let settled = preview.debounce_until.is_none_or(|t| std::time::Instant::now() >= t);
        let gpu_paused = choices.method == Method::Ai && upscaler::vram::is_busy();
        if !dragging && settled && !gpu_paused && preview.pending.is_none() && preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) && preview.error.is_none() {
            actions.push(Action::Preview(item_id));
        }
    });
    if let Some(e) = &preview.error {
        ui.label(theme::mono(e, 10.5, BAD));
    }
}

fn picture_stage(ui: &mut egui::Ui, item: &mut Item, actions: &mut Vec<Action>) {
    let footer_h = 26.0;
    let canvas_h = (ui.available_height() - footer_h).max(200.0);

    let Some(p) = &item.pic else { return };
    let ai = p.choices.method == Method::Ai;
    let styles = p.offer.styles;
    let quick_crop = item.preview.quick_crop;
    let wanted = item.preview_key();

    match &item.preview.shown {
        Some((key, before, after)) => {
            let aspect = before.size_vec2().x / before.size_vec2().y.max(1.0);
            let method = match (key.method, key.sharp && styles) {
                (Method::Fast, _) => "FAST",
                (Method::Ai, true) => &sharp_name(key.strength),
                (Method::Ai, false) => "AI",
            };
            let after_label = if key.quick_crop { format!("{method} · 1:1 CROP") } else { format!("{method} · {}PX", key.resolution) };
            let pair = compare::ModePair {
                before: Some(before.id()),
                fast: None,
                after: after.id(),
                aspect,
                after_px: after.size()[0] as u32,
                labels: ("SRC", &after_label),
                overlay: None,
                is_ai: key.method == Method::Ai,
            };
            compare::show_with_modes(ui, &mut item.preview.view, &pair, canvas_h);
        }
        None => {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), canvas_h), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, CANVAS);
            ui.painter().rect_stroke(rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
            let msg = if item.preview.error.is_some() { "NO PREVIEW" } else { "RENDERING PREVIEW…" };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::new(12.0, egui::FontFamily::Monospace), WEAK);
        }
    }

    ui.add_space(4.0);
    let mut retry = false;
    ui.horizontal(|ui| {
        if item.preview.pending.is_some() {
            ui.spinner();
            ui.label(theme::mono(if quick_crop { "RENDERING 1:1 CROP…" } else { "RENDERING FULL PICTURE…" }, 10.5, WEAK));
        } else if let Some(e) = &item.preview.error {
            ui.label(theme::mono(e, 10.5, BAD));
            retry = theme::micro_btn(ui, "RETRY").clicked();
        } else if ai && upscaler::vram::is_busy() && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) {
            ui.label(theme::mono("AI PREVIEW PAUSED · GPU BUSY", 10.5, WARN));
        } else {
            let hint = if quick_crop {
                "1:1 SINGLE-TILE CROP · START UPSCALES FULL IMAGE"
            } else {
                "FULL RENDER CACHED · START SAVES DIRECTLY"
            };
            ui.label(theme::mono(hint, 10.5, WEAK));
        }
    });
    if retry {
        item.preview.error = None;
    }

    let settled = item.preview.debounce_until.is_none_or(|t| std::time::Instant::now() >= t);
    let gpu_paused = ai && upscaler::vram::is_busy();
    let idle = settled && !gpu_paused && item.preview.pending.is_none() && item.preview.error.is_none();
    if idle && item.editable() && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) {
        actions.push(Action::Preview(item.id));
    }
}

// ---------------------------------------------------------------------------------------
// Download, Link Box, Sign-In, Modals

fn download_card(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Downloading(w) = &item.status else { return };
    theme::card(ui, |ui| {
        let p = &w.progress;
        ui.horizontal(|ui| {
            let stage = if w.cancelling { "STOPPING…" } else if p.stage.is_empty() { "DOWNLOADING…" } else { p.stage.split(" · ").next().unwrap_or("") };
            ui.label(theme::mono(stage.to_uppercase(), 12.5, TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!w.cancelling, egui::Button::new(theme::mono("CANCEL", 11.0, TEXT)).corner_radius(RADIUS)).clicked() {
                    actions.push(Action::Remove(item.id));
                }
                if let Some(f) = p.fraction {
                    ui.label(theme::mono(format!("{:.0}%", f * 100.0), 15.0, ACCENT_HI));
                }
            });
        });
        ui.add_space(6.0);
        theme::progress(ui, p.fraction, 6.0);
        ui.add_space(6.0);
        let mut facts = vec![units::duration(w.started.elapsed().as_secs_f64())];
        if let Some((_, speed)) = p.stage.split_once(" · ") {
            facts.push(speed.to_string());
        }
        if let Some(eta) = p.eta {
            facts.push(format!("{} left", units::duration(eta.as_secs_f64())));
        }
        ui.label(theme::mono(facts.join(" · "), 11.0, WEAK));
    });
}

fn sign_in_picker(ui: &mut egui::Ui, (current, installed): &SignIn, salt: &str, actions: &mut Vec<Action>) {
    use upscaler::fetch::SignIn as Who;
    let mut choices: Vec<Browser> = installed.clone();
    if let Some(Who::Browser(b)) = current
        && !choices.contains(b)
    {
        choices.push(*b);
    }
    let name = |s: &Option<Who>| s.as_ref().map_or_else(|| "Guest".to_string(), Who::label);
    let mut picked = current.clone();
    let mut pick_file = false;
    ui.horizontal(|ui| {
        ui.label(theme::mono("COOKIES", 10.5, WEAK));
        let combo_w = (ui.available_width() - 4.0).clamp(96.0, 170.0);
        egui::ComboBox::from_id_salt(("sign-in", salt)).selected_text(name(&picked)).width(combo_w).truncate().show_ui(ui, |ui| {
            ui.selectable_value(&mut picked, None, "Guest");
            for b in &choices {
                ui.selectable_value(&mut picked, Some(Who::Browser(*b)), b.label());
            }
            if let Some(file @ Who::Cookies(_)) = current {
                ui.selectable_value(&mut picked, Some(file.clone()), file.label());
            }
            if ui.selectable_label(false, "cookies.txt…").clicked() {
                pick_file = true;
            }
        });
    });
    if pick_file {
        actions.push(Action::PickCookies);
    } else if picked != *current {
        actions.push(Action::SetSignIn(picked));
    }
}

fn toggle_link_box(ui: &egui::Ui) {
    let id = egui::Id::unique("link-box-open");
    ui.ctx().data_mut(|d| {
        let open = d.get_temp::<bool>(id).unwrap_or(false);
        d.insert_temp(id, !open);
    });
}

pub fn close_link_box(ui: &egui::Ui) {
    let id = egui::Id::unique("link-box-open");
    ui.ctx().data_mut(|d| d.insert_temp(id, false));
}

fn link_box(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    if !app.auto.looking.is_empty() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(theme::weak("Looking at the link…"));
        });
    }
    let (open_id, text_id) = (egui::Id::unique("link-box-open"), egui::Id::unique("link-box-text"));
    if !ui.ctx().data(|d| d.get_temp::<bool>(open_id).unwrap_or(false)) {
        return;
    }
    let mut text: String = ui.ctx().data(|d| d.get_temp(text_id).unwrap_or_default());
    let tools = app.tools();
    let mut close = false;
    ui.add_space(4.0);
    egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let edit = ui.add(egui::TextEdit::singleline(&mut text).hint_text("https://…").font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
        edit.context_menu(|ui| {
            if ui.button("Paste").clicked() {
                edit.request_focus();
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                ui.close();
            }
            if ui.button("Clear").clicked() {
                text.clear();
                ui.close();
            }
        });
        let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let pasted_entries = crate::parse_pasted_entries(&text);
        let first_url = pasted_entries.urls.first().map(String::as_str).unwrap_or(text.trim());
        let why = tools.and_then(|t| upscaler::fetch::why_not(t, first_url)).filter(|_| !text.trim().is_empty());
        if let Some(why) = &why {
            ui.label(RichText::new(why).color(WARN).size(11.0));
        }
        ui.horizontal(|ui| {
            let ok = tools.is_some() && !text.trim().is_empty() && why.is_none();
            if (ui
                .add_enabled(ok, egui::Button::new(theme::mono("FETCH", 11.0, Color32::WHITE)).fill(if ok { ACCENT } else { RAISED }).corner_radius(RADIUS).min_size(Vec2::new(68.0, 24.0)))
                .clicked()
                || (entered && ok))
                && ok
            {
                if pasted_entries.urls.is_empty() {
                    actions.push(Action::AddLink(text.trim().to_string()));
                } else {
                    for url in pasted_entries.urls {
                        actions.push(Action::AddLink(url));
                    }
                }
                text.clear();
                close = true;
            }
            if theme::micro_btn(ui, "CLOSE").clicked() {
                close = true;
            }
        });
        if tools.is_some_and(|t| t.ytdlp.is_some()) {
            sign_in_picker(ui, &(app.prefs.sign_in(), app.browsers.clone()), "link-box", actions);
        }
        if let Some(update) = &app.ytdlp_update {
            let (msg, color) = match update {
                None => ("Updating yt-dlp…".to_string(), WEAK),
                Some(Ok(m)) => (format!("yt-dlp: {m}"), GOOD),
                Some(Err(e)) => (e.clone(), BAD),
            };
            ui.label(theme::mono(msg, 10.5, color));
        }
    });
    ui.ctx().data_mut(|d| {
        d.insert_temp(text_id, text);
        if close {
            d.insert_temp(open_id, false);
        }
    });
}

pub fn confirm_delete(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let Some(id) = app.confirm else { return };
    let Some(item) = app.items.iter().find(|i| i.id == id) else { return };
    if !matches!(item.status, Status::Done(_)) {
        return;
    }
    let modal = egui::Modal::new(egui::Id::unique("confirm-delete")).show(ui.ctx(), |ui| {
        ui.set_width(420.0);
        ui.label(theme::mono(format!("RECYCLE ORIGINAL {}?", kind(item).to_uppercase()), 13.0, ACCENT_HI));
        ui.add_space(6.0);
        ui.add(egui::Label::new(theme::mono(item.path.display().to_string(), 11.5, TEXT)).wrap());
        ui.add_space(4.0);
        ui.label(theme::weak("Moves the original to the Windows Recycle Bin. Only the upscaled copy remains."));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if theme::secondary(ui, "Cancel").clicked() {
                actions.push(Action::CancelDelete);
            }
            if theme::danger(ui, "Recycle original").clicked() {
                actions.push(Action::DeleteOriginal(id));
            }
        });
    });
    if modal.should_close() {
        actions.push(Action::CancelDelete);
    }
}

pub fn companion_modal(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    if !app.companion.open {
        return;
    }
    let c = &app.companion;
    let copied_url_id = egui::Id::unique("companion-copied-url-at");
    let copied_uri_id = egui::Id::unique("companion-copied-uri-at");
    let confirm_rotate_id = egui::Id::unique("companion-confirm-rotate");
    let mut confirm_rotate = ui.ctx().data(|d| d.get_temp::<bool>(confirm_rotate_id).unwrap_or(false));

    let modal = egui::Modal::new(egui::Id::unique("phone-companion")).show(ui.ctx(), |ui| {
        ui.set_width(456.0);
        ui.horizontal(|ui| {
            ui.label(theme::mono(if app.post.phones.is_empty() { "NUNTIUS COMPANION · PAIRING" } else { "NUNTIUS COMPANION" }, 13.0, TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if c.external_daemon {
                    theme::pill_dot(ui, "DAEMON", GOOD);
                } else if c.server.is_some() {
                    theme::pill_dot(ui, "LISTENING", GOOD);
                } else {
                    theme::pill_dot(ui, "OFF", WEAK);
                }
            });
        });
        ui.add_space(6.0);
        if !c.external_daemon {
            let mut enabled = c.server.is_some();
            if ui.checkbox(&mut enabled, "Enable LAN proxy while GUI is open").changed() {
                actions.push(Action::SetCompanionEnabled(enabled));
            }
        } else {
            ui.label(theme::mono("OFFICINA-DAEMON ACTIVE ON THIS PORT", 11.0, GOOD));
        }
        ui.add_space(8.0);
        let lan_url = c.lan_url();
        let pairing = |ui: &mut egui::Ui| {
            if let Some(qr) = &c.qr {
                ui.vertical_centered(|ui| {
                    egui::Frame::new().fill(Color32::WHITE).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
                        ui.add(egui::Image::new((qr.id(), Vec2::splat(192.0))));
                    });
                });
                ui.add_space(8.0);
                let url_copied = ui.ctx().data(|d| d.get_temp::<std::time::Instant>(copied_url_id)).is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                let uri_copied = ui.ctx().data(|d| d.get_temp::<std::time::Instant>(copied_uri_id)).is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                ui.columns(2, |cols| {
                    cols[0].vertical_centered(|ui| {
                        if theme::micro_btn(ui, if url_copied { "COPIED URL" } else { "COPY URL" }).clicked() {
                            ui.ctx().copy_text(lan_url.clone());
                            ui.ctx().data_mut(|d| d.insert_temp(copied_url_id, std::time::Instant::now()));
                        }
                    });
                    cols[1].vertical_centered(|ui| {
                        if theme::micro_btn(ui, if uri_copied { "COPIED PAIR URI" } else { "COPY PAIR URI" }).clicked() {
                            ui.ctx().copy_text(c.pairing_uri());
                            ui.ctx().data_mut(|d| d.insert_temp(copied_uri_id, std::time::Instant::now()));
                        }
                    });
                });
                ui.add_space(8.0);
            }

            // Structured 3-row telemetry block: LAN + TLS 1.3 SPKI, TAILSCALE, WAKE-ON-LAN (S0ix).
            egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                // Row 1: LAN + TLS 1.3 SPKI pin
                ui.horizontal(|ui| {
                    ui.add_sized([76.0, 18.0], egui::Label::new(theme::mono("LAN", 10.5, WEAK)).halign(egui::Align::Min));
                    ui.add(egui::Label::new(theme::mono(&lan_url, 11.5, TEXT)).truncate());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if c.require_tls && !c.spki_b64url.is_empty() {
                            let pin = crate::companion::short_spki(&c.spki_b64url);
                            theme::pill(ui, format!("TLS 1.3 · {pin}"), GOOD)
                                .on_hover_text(format!("Pinned SHA-256 SPKI fingerprint (v=2 QR):\n{}", c.spki_b64url));
                        } else if !c.require_tls {
                            theme::pill(ui, "HTTP ONLY", WARN).on_hover_text("TLS is disabled in config (companion.require_tls = false).");
                        } else {
                            theme::pill(ui, "TLS INIT", WEAK);
                        }
                    });
                });
                ui.add_space(4.0);

                // Row 2: Tailscale
                ui.horizontal(|ui| {
                    ui.add_sized([76.0, 18.0], egui::Label::new(theme::mono("TAILSCALE", 10.5, WEAK)).halign(egui::Align::Min));
                    if let Some(ts_url) = c.tailscale_url() {
                        ui.add(egui::Label::new(theme::mono(&ts_url, 11.5, TEXT)).truncate());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            theme::pill(ui, "ACTIVE", GOOD).on_hover_text("Included in v=2 QR (&ts=) for remote Tailscale access.");
                        });
                    } else {
                        ui.label(theme::mono("No CGNAT 100.64.0.0/10 interface", 11.0, MUTED));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            theme::pill(ui, "NOT DETECTED", MUTED);
                        });
                    }
                });
                ui.add_space(4.0);

                // Row 3: Wake-on-LAN (S0ix)
                ui.horizontal(|ui| {
                    ui.add_sized([76.0, 18.0], egui::Label::new(theme::mono("WAKE-ON-LAN", 10.5, WEAK)).halign(egui::Align::Min));
                    if let Some(diag) = &c.wake {
                        let (lbl, col) = match diag.status.as_str() {
                            "ready" => ("READY", GOOD),
                            "s0ix_disconnected" => ("S0IX DISCONNECTED", WARN),
                            "magic_packet_disabled" => ("WOL DISABLED", WARN),
                            _ => ("UNKNOWN", MUTED),
                        };
                        if let Some(mac) = &diag.mac {
                            ui.label(theme::mono(mac, 11.0, WEAK));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            theme::pill(ui, lbl, col);
                        });
                    } else {
                        ui.spinner();
                        ui.label(theme::mono("Checking adapter & S0ix power state…", 11.0, WEAK));
                    }
                });
                if let Some(diag) = &c.wake
                    && !diag.hint.is_empty()
                {
                    let hint_col = if diag.status == "ready" { WEAK } else { WARN };
                    ui.add_space(3.0);
                    ui.add(egui::Label::new(RichText::new(&diag.hint).size(11.0).color(hint_col)).wrap());
                }
            });
        };
        // In a small window all of it doesn't fit; the way out always does.
        let room = (ui.ctx().content_rect().height() - 190.0).max(200.0);
        egui::ScrollArea::vertical().max_height(room).show(ui, |ui| {
            if app.post.phones.is_empty() {
                pairing(ui);
            } else {
                post::section(ui, &app.post, actions);
                let more = egui::CollapsingHeader::new(theme::mono("PAIR ANOTHER PHONE", 11.0, WEAK)).id_salt("pair-another");
                restore::into_view(more.show(ui, pairing));
            }
        });

        if let Some(err) = &c.error {
            ui.add_space(6.0);
            ui.label(theme::mono(err, 11.0, BAD));
        }
        if let Some(note) = &c.startup_note {
            ui.add_space(6.0);
            ui.label(theme::mono(note, 11.0, GOOD));
        }
        if let Some(report) = &c.report {
            phone_report(ui, report);
        }
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if confirm_rotate {
                if theme::micro_primary(ui, "CONFIRM ROTATE?", true)
                    .on_hover_text("Invalidates all paired phones immediately and generates a new QR token")
                    .clicked()
                {
                    confirm_rotate = false;
                    actions.push(Action::RotateCompanionToken);
                }
                if theme::micro_btn(ui, "CANCEL").clicked() {
                    confirm_rotate = false;
                }
            } else if theme::micro_btn(ui, "ROTATE TOKEN").on_hover_text("Generate new pairing QR & invalidate old tokens").clicked() {
                confirm_rotate = true;
            }
            if theme::micro_btn(ui, "INSTALL DAEMON").on_hover_text("Run officina-daemon.exe silently on Windows login").clicked() {
                actions.push(Action::InstallCompanionDaemon);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, "CLOSE").clicked() {
                    confirm_rotate = false;
                    actions.push(Action::ToggleCompanionModal);
                }
            });
        });
    });
    if modal.should_close() {
        confirm_rotate = false;
        actions.push(Action::ToggleCompanionModal);
    }
    ui.ctx().data_mut(|d| d.insert_temp(confirm_rotate_id, confirm_rotate));
}

pub fn settings_modal(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    if !app.settings.open {
        return;
    }
    let st = &app.settings;
    let modal = egui::Modal::new(egui::Id::unique("settings-ai")).show(ui.ctx(), |ui| {
        ui.set_width(520.0);
        ui.horizontal(|ui| {
            ui.label(theme::mono("SETTINGS & AI RUNTIME", 13.0, TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                theme::pill(ui, format!("v{}", env!("CARGO_PKG_VERSION")), WEAK);
            });
        });
        ui.add_space(8.0);

        // 1) AI Runtime & ONNX Model Matrix
        egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let engine_tag = match app.tools().and_then(|t| t.ai) {
                Some(AiEngine::Span(Provider::TensorRtRtx)) => "TENSORRT-RTX",
                Some(AiEngine::Span(Provider::DirectMl)) => "DIRECTML",
                None => "NOT FOUND",
            };
            theme::spec_header(ui, "AI Runtime & Models", engine_tag);
            ui.add_space(4.0);
            if let Some((_, prog)) = &st.ai_setup_running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let label = if prog.stage.is_empty() { "Working…" } else { &prog.stage };
                    ui.add(egui::Label::new(theme::mono(label, 11.0, TEXT)).truncate());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "CANCEL").clicked() {
                            actions.push(Action::CancelSetupAi);
                        }
                    });
                });
                ui.add_space(4.0);
                theme::progress(ui, prog.fraction, 4.0);
            } else {
                ui.horizontal_wrapped(|ui| {
                    if theme::micro_primary(ui, "SETUP AI RUNTIME & MODELS", true)
                        .on_hover_text("Installs NVIDIA TensorRT-RTX ONNX Runtime EP from PyPI and scans local models")
                        .clicked()
                    {
                        actions.push(Action::RunSetupAi { models_only: false });
                    }
                    if theme::micro_btn(ui, "RESCAN MODELS").on_hover_text("Rescan local ONNX model folders without downloading").clicked() {
                        actions.push(Action::RunSetupAi { models_only: true });
                    }
                });
            }

            if let Some(report) = &st.ai_report {
                ui.add_space(6.0);
                match report {
                    Ok(r) => {
                        let installed = r.models.iter().filter(|m| m.installed.is_some()).count();
                        let trt_note = match (&r.tensorrt_rtx_dir, &r.tensorrt_rtx_version) {
                            (Some(_), Some(v)) => format!("TRT-RTX v{v} READY"),
                            (Some(_), None) => "TRT-RTX DETECTED".into(),
                            (None, _) => "DIRECTML FALLBACK".into(),
                        };
                        ui.label(theme::mono(format!("{trt_note} · {installed}/{} MODELS INSTALLED", r.models.len()), 10.5, if installed > 0 { GOOD } else { WARN }));
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical().id_salt("settings-models").max_height(148.0).auto_shrink([false, true]).show(ui, |ui| {
                            for m in &r.models {
                                ui.horizontal(|ui| {
                                    let ok = m.installed.is_some();
                                    theme::led(ui, if ok { GOOD } else { MUTED });
                                    let lbl = ui.add(egui::Label::new(theme::mono(m.name, 10.5, if ok { TEXT } else { WEAK })).truncate());
                                    if let Some(p) = &m.installed {
                                        lbl.on_hover_text(p.display().to_string());
                                    } else {
                                        lbl.on_hover_text(format!("Missing {}\nBuild/install: {}", m.file, m.build_hint));
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.label(theme::mono(if ok { "READY" } else { "MISSING" }, 10.0, if ok { GOOD } else { MUTED }));
                                    });
                                });
                            }
                        });
                    }
                    Err(e) => {
                        ui.add(egui::Label::new(RichText::new(e).size(11.5).color(BAD)).wrap());
                    }
                }
            }
        });

        ui.add_space(8.0);

        // 2) Signed Updates
        egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::spec_header(ui, "Updates", "ED25519 SIGNED");
            ui.add_space(4.0);
            if let Some((_, prog)) = &st.update_running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let label = if prog.stage.is_empty() { "Checking for updates…" } else { &prog.stage };
                    ui.add(egui::Label::new(theme::mono(label, 11.0, TEXT)).truncate());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "CANCEL").clicked() {
                            actions.push(Action::CancelUpdate);
                        }
                    });
                });
                ui.add_space(4.0);
                theme::progress(ui, prog.fraction, 4.0);
            } else {
                ui.horizontal_wrapped(|ui| {
                    if theme::micro_btn(ui, "CHECK FOR UPDATES").clicked() {
                        actions.push(Action::CheckForUpdates { apply: false });
                    }
                    let can_apply = st.update_status.as_ref().is_some_and(|r| {
                        r.as_ref().is_ok_and(|m| m.starts_with("Update available:") && !m.contains("Unsigned build"))
                    });
                    if can_apply && theme::micro_primary(ui, "APPLY UPDATE", true).clicked() {
                        actions.push(Action::CheckForUpdates { apply: true });
                    }
                });
            }
            if let Some(status) = &st.update_status {
                ui.add_space(4.0);
                match status {
                    Ok(msg) => ui.add(egui::Label::new(RichText::new(msg).size(11.5).color(GOOD)).wrap()),
                    Err(err) => ui.add(egui::Label::new(RichText::new(err).size(11.5).color(BAD)).wrap()),
                };
            }
        });

        ui.add_space(8.0);

        // 3) GPU Memory, Logs & Diagnostics
        egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::spec_header(ui, "Maintenance & Diagnostics", "");
            ui.add_space(4.0);
            let diag_copied = st.diag_copied_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            ui.horizontal_wrapped(|ui| {
                if theme::micro_btn(ui, "FREE GPU MEMORY").on_hover_text("Release cached ONNX sessions and resident ComfyUI models from VRAM").clicked() {
                    actions.push(Action::FreeGpuMemory);
                }
                if theme::micro_btn(ui, "OPEN LOGS").on_hover_text("Open Officina rolling logs folder in Explorer").clicked() {
                    actions.push(Action::OpenLogsFolder);
                }
                if theme::micro_btn(ui, if diag_copied { "DIAGNOSTICS COPIED" } else { "COPY DIAGNOSTICS" })
                    .on_hover_text("Copy privacy-scrubbed GPU, runtime, companion, and recent error log summary")
                    .clicked()
                {
                    actions.push(Action::CopyDiagnostics);
                }
            });
            if let Some(note) = &st.gpu_freed_note {
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(note).size(11.5).color(GOOD)).wrap());
            }
        });

        ui.add_space(8.0);

        // 4) Global Preferences
        let mut updates = !app.prefs.no_ytdlp_updates;
        if ui.checkbox(&mut updates, "Keep yt-dlp up to date (once a day, and when a download fails)").changed() {
            actions.push(Action::Auto(auto::Auto::SetYtdlpUpdates(updates)));
        }
        app.news.switch(ui);

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::secondary(ui, "Close").clicked() {
                actions.push(Action::ToggleSettingsModal);
            }
        });
    });
    if modal.should_close() {
        actions.push(Action::ToggleSettingsModal);
    }
}

/// The self-check a phone sent, problems first.
fn phone_report(ui: &mut egui::Ui, report: &PhoneReport) {
    let colour = |s: CheckStatus| match s {
        CheckStatus::Fail => BAD,
        CheckStatus::Warn => WARN,
        CheckStatus::Ok => GOOD,
        CheckStatus::Info => WEAK,
    };
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(theme::mono("PHONE CHECK", 12.0, TEXT));
        let worst = if report.count(CheckStatus::Fail) > 0 {
            BAD
        } else if report.count(CheckStatus::Warn) > 0 {
            WARN
        } else {
            GOOD
        };
        ui.label(theme::mono(report.summary(), 11.0, worst));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::micro_btn(ui, "COPY REPORT").clicked() {
                ui.ctx().copy_text(report.to_text());
            }
        });
    });
    ui.label(theme::mono(format!("{} · {} · {}", report.device, report.android, report.made_at), 10.5, WEAK));
    ui.add_space(4.0);
    let mut checks: Vec<_> = report.checks.iter().collect();
    checks.sort_by_key(|c| c.status as u8);
    egui::ScrollArea::vertical().id_salt("phone-report").max_height(190.0).auto_shrink([false, true]).show(ui, |ui| {
        for c in checks {
            ui.horizontal_top(|ui| {
                ui.allocate_ui(Vec2::new(36.0, 14.0), |ui| {
                    ui.set_min_width(36.0);
                    ui.label(theme::mono(c.status.label(), 10.5, colour(c.status)));
                });
                ui.vertical(|ui| {
                    ui.label(RichText::new(&c.title).size(12.0).color(TEXT));
                    if !c.detail.is_empty() {
                        ui.label(RichText::new(&c.detail).size(11.0).color(WEAK));
                    }
                });
            });
            ui.add_space(3.0);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use upscaler::gpu::Gpu;
    use upscaler::media::Media;
    use upscaler::options::{Choices, Offer, PlanOverrides, TargetVmaf};

    fn sample_video_item(method: Method, style: Option<AiStyle>, target_vmaf: Option<TargetVmaf>) -> Item {
        let json = br#"{"streams":[{"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p","r_frame_rate":"30/1","avg_frame_rate":"30/1"}],"format":{"duration":"10.0","size":"10000000"}}"#;
        let media = Media::parse(json).unwrap();
        let gpu = Gpu { nvenc: vec![Codec::Av1, Codec::Hevc], libvmaf: true, ..Gpu::default() };
        let offer = Offer::new(&media, &gpu, Some(AiEngine::Span(Provider::TensorRtRtx)))
            .unwrap()
            .with_v1_models(true, true, true, false);
        let choices = Choices { resolution: 2160, method, codec: Codec::Av1, ..offer.recommended };
        Item {
            id: 1,
            path: PathBuf::from("clip.mp4"),
            link: None,
            thumb: None,
            offer: Some(Box::new(offer)),
            choices,
            overrides: PlanOverrides { style, preclean: false, target_vmaf, cq_override: None },
            pic: None,
            output: PathBuf::from("clip (upscaled 3840x2160).mkv"),
            output_exists: false,
            path_exists: true,
            custom_output: false,
            status: Status::Ready,
            estimate: None,
            free_scratch: None,
            free_output: None,
            preview: crate::PreviewState::default(),
            restore: Default::default(),
            hand_error: None,
            remote_mode: None,
            wish: Default::default(),
            pending_trim: Default::default(),
            from: None,
            recorded: false,
            kept: (None, None),
            copy: None,
            out_dir: None,
            probing: false,
        }
    }

    #[test]
    fn card_badges_summarize_resolution_codec_style_and_target_vmaf() {
        let ai_nat = sample_video_item(Method::Ai, Some(AiStyle::Natural), None);
        assert_eq!(card_badges(&ai_nat), vec!["4K", "AV1", "AI"]);

        let ai_sharp = sample_video_item(Method::Ai, Some(AiStyle::Sharp), None);
        assert_eq!(card_badges(&ai_sharp), vec!["4K", "AV1", "SHARP"]);

        let ai_temp = sample_video_item(Method::Ai, Some(AiStyle::Temporal), None);
        assert_eq!(card_badges(&ai_temp), vec!["4K", "AV1", "TEMP"]);

        let fast_vmaf = sample_video_item(Method::Fast, None, Some(TargetVmaf { score: 95 }));
        assert_eq!(card_badges(&fast_vmaf), vec!["4K", "AV1", "FAST", "VMAF 95"]);
    }

    #[test]
    fn commit_trim_text_parses_and_commits_on_same_frame() {
        let (mut start, mut end) = (None, None);
        // Clicking IN sets start_text to "0:12" and trim_edited = true -> commits immediately on same frame.
        let r = commit_trim_text("0:12", "", true, &mut start, &mut end);
        assert!(r.changed);
        assert_eq!((start, end), (Some(12.0), None));
        assert_eq!(r.parsed_start, Ok(Some(12.0)));
        assert_eq!(r.parsed_end, Ok(None));

        // Clicking OUT sets end_text to "0:45" -> commits immediately on same frame.
        let r = commit_trim_text("0:12", "0:45", true, &mut start, &mut end);
        assert!(r.changed);
        assert_eq!((start, end), (Some(12.0), Some(45.0)));
        assert_eq!((r.parsed_start, r.parsed_end), (Ok(Some(12.0)), Ok(Some(45.0))));

        // Clicking × clears both strings -> commits None on same frame.
        let r = commit_trim_text("", "", true, &mut start, &mut end);
        assert!(r.changed);
        assert_eq!((start, end), (None, None));
        assert_eq!((r.parsed_start, r.parsed_end), (Ok(None), Ok(None)));
    }
}
