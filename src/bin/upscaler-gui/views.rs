//! Preview-First Studio views (`M3 · Cold Steel + Signal Red`):
//! - Top bar: brand mark + hardware/LAN telemetry LEDs
//! - Left rail: slim Queue list with quick `+FILE` / `URL` ingest & filters
//! - Center canvas: non-scrolling hero before/after compare viewer + file spec bar + status strip
//! - Right panel: compact fixed Inspector (`VIDEO PARAMETERS`, or tabbed `UPSCALE | AI EDIT` for photos)
//! - Bottom bar: monospace batch totals + Signal Red `START` CTA

use std::time::Duration;

use eframe::egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use upscaler::config::Config;
use upscaler::fetch::Browser;
use upscaler::media::Dynamic;
use upscaler::options::{AiEngine, Area, Codec, Container, Engine, Method, Provider, Quality};
use upscaler::picture::{self, Format};
use upscaler::report::{CheckStatus, PhoneReport};
use upscaler::share;
use upscaler::units;

use crate::theme::{self, ACCENT, ACCENT_HI, BAD, BORDER, DIVIDER, GOOD, RAISED, RADIUS, SIDEBAR, SURFACE, TEXT, WARN, WEAK};
use crate::{Action, App, Item, Status, auto, compare};

// ---------------------------------------------------------------------------------------
// Shared UI temp state helpers

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PictureTab {
    Upscale,
    Edit,
    Animate,
}

fn picture_tab(ctx: &egui::Context, id: u64) -> PictureTab {
    ctx.data(|d| d.get_temp(egui::Id::unique(("pic-tab", id))).unwrap_or(PictureTab::Upscale))
}

fn set_picture_tab(ctx: &egui::Context, id: u64, tab: PictureTab) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(("pic-tab", id)), tab));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoTab {
    Upscale,
    Edit,
}

fn video_tab(ctx: &egui::Context, id: u64) -> VideoTab {
    ctx.data(|d| d.get_temp(egui::Id::unique(("vid-tab", id))).unwrap_or(VideoTab::Upscale))
}

fn set_video_tab(ctx: &egui::Context, id: u64, tab: VideoTab) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(("vid-tab", id)), tab));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineChoice {
    Fast,
    AiNatural,
    AiSharp,
}

// ---------------------------------------------------------------------------------------
// Top bar

pub fn top_bar(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::symmetric(14, 8)).stroke(Stroke::new(1.0, BORDER));
    egui::Panel::top("top").frame(frame).show(ui, |ui| {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(24.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, ACCENT);
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "⬆", egui::FontId::proportional(13.5), Color32::WHITE);
            ui.add_space(2.0);
            ui.label(theme::strong("UPSCALER", 14.5));
            ui.label(theme::mono("STUDIO", 11.0, WEAK));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let lan_label = if app.companion.active() {
                    format!("LAN :{}", app.companion.port)
                } else {
                    "LAN OFF".into()
                };
                if theme::pill_button(ui, lan_label, ACCENT, app.companion.active())
                    .on_hover_text("Android companion proxy & QR pairing")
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
                            Some(AiEngine::RealEsrgan) => ("ESRGAN", GOOD),
                            None => ("AI OFF", WEAK),
                        };
                        theme::pill_dot(ui, ai_lbl, ai_col).on_hover_text(match tools.ai {
                            Some(AiEngine::Span(Provider::TensorRtRtx)) => "SPAN running on NVIDIA TensorRT-RTX.".to_string(),
                            Some(AiEngine::Span(Provider::DirectMl)) => format!(
                                "SPAN running on DirectML. Add TensorRT-RTX in \"{}\" for ~2× speed.",
                                upscaler::tools::TENSORRT_RTX_FOLDER
                            ),
                            Some(AiEngine::RealEsrgan) => "Real-ESRGAN (ai_engine = \"realesrgan\").".to_string(),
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
            (Method::Ai, true) => "AI SHARP",
            (Method::Ai, false) => "AI",
        };
        return format!("→ {} · {method} · {}", p.choices.size.label(), p.choices.format.label());
    }
    let Some(offer) = &item.offer else { return String::new() };
    let to = offer.resolution(item.choices.resolution).map(|r| short_name(r.short)).unwrap_or_default();
    let method = match (item.choices.method, item.choices.sharp && offer.sharp_ok) {
        (Method::Fast, _) => "FAST",
        (Method::Ai, true) => "AI SHARP",
        (Method::Ai, false) => "AI",
    };
    let smooth = if item.choices.smooth { " · SMOOTH" } else { "" };
    format!("→ {to} · {method} · {}{smooth}", codec_short(item.choices.codec))
}

fn short_name(short: u32) -> String {
    if short == 2160 { "4K".into() } else { format!("{short}p") }
}

fn codec_short(c: Codec) -> &'static str {
    match c {
        Codec::Av1 => "AV1",
        Codec::Hevc => "HEVC",
        Codec::H264 => "H.264",
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueFilter {
    All,
    Active,
    Done,
}

pub fn queue_panel(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(10)).stroke(Stroke::new(1.0, BORDER));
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

        let filter_id = egui::Id::unique("queue-filter");
        let mut filter: QueueFilter = ui.ctx().data(|d| d.get_temp(filter_id).unwrap_or(QueueFilter::All));
        let done_count = app.items.iter().filter(|i| matches!(i.status, Status::Done(_))).count();
        let active_count = app.items.len() - done_count;
        if app.items.len() >= 4 && done_count > 0 && active_count > 0 {
            ui.add_space(4.0);
            let segs = [
                theme::Segment { value: QueueFilter::All, label: format!("ALL {}", app.items.len()), enabled: Ok(()), hover: String::new(), recommended: false },
                theme::Segment { value: QueueFilter::Active, label: format!("ACT {active_count}"), enabled: Ok(()), hover: String::new(), recommended: false },
                theme::Segment { value: QueueFilter::Done, label: format!("DONE {done_count}"), enabled: Ok(()), hover: String::new(), recommended: false },
            ];
            theme::segmented(ui, &mut filter, &segs);
        } else {
            filter = QueueFilter::All;
        }
        ui.ctx().data_mut(|d| d.insert_temp(filter_id, filter));

        link_box(ui, app, actions);
        ui.add_space(6.0);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            for item in &app.items {
                let is_done = matches!(item.status, Status::Done(_));
                if (filter == QueueFilter::Active && is_done) || (filter == QueueFilter::Done && !is_done) {
                    continue;
                }
                let selected = app.selected == Some(item.id);
                let fill = if selected { RAISED } else { theme::BG };
                let stroke = Stroke::new(1.0, if selected { BORDER } else { DIVIDER });
                let inner = egui::Frame::new().fill(fill).stroke(stroke).corner_radius(RADIUS).inner_margin(Margin::same(7)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        thumbnail(ui, item, Vec2::new(56.0, 36.0));
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.set_width((ui.available_width() - 16.0).max(40.0));
                            ui.horizontal(|ui| {
                                ui.set_max_width(ui.available_width());
                                ui.add(egui::Label::new(theme::strong(item.name(), 12.5)).truncate());
                            });
                            let (line, color) = status_line(item);
                            ui.add(egui::Label::new(theme::mono(line, 10.5, color)).truncate());
                            if let Status::Working(w) | Status::Downloading(w) = &item.status {
                                theme::progress(ui, w.progress.fraction, 3.0);
                            }
                        });
                    });
                });
                let r = inner.response.interact(egui::Sense::click());
                if selected {
                    let bar = egui::Rect::from_min_size(r.rect.left_top() + Vec2::new(0.0, 1.0), Vec2::new(2.5, (r.rect.height() - 2.0).max(8.0)));
                    ui.painter().rect_filled(bar, 1, ACCENT);
                } else if r.hovered() {
                    ui.painter().rect_stroke(r.rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
                }
                // Hover remove button in top-right corner.
                let close = egui::Rect::from_center_size(r.rect.right_top() + Vec2::new(-11.0, 11.0), Vec2::splat(16.0));
                let mut removed = false;
                if r.hovered() || ui.rect_contains_pointer(close) {
                    let c = ui.interact(close, ui.scope_id().with(("remove", item.id)), egui::Sense::click());
                    if c.hovered() {
                        ui.painter().rect_filled(close, 3, ACCENT);
                    }
                    let col = if c.hovered() { Color32::WHITE } else { WEAK };
                    ui.painter().text(close.center(), egui::Align2::CENTER_CENTER, "×", egui::FontId::proportional(10.0), col);
                    let tip = match item.status {
                        Status::Working(_) => "Cancel current job",
                        Status::Downloading(_) => "Stop download and remove",
                        _ => "Remove (Delete)",
                    };
                    if c.on_hover_text(tip).clicked() {
                        actions.push(Action::Remove(item.id));
                        removed = true;
                    }
                }
                if r.clicked() && !removed {
                    actions.push(Action::Select(item.id));
                }
            }
            auto::server_section(ui, app, actions);
        });
    });
}

// ---------------------------------------------------------------------------------------
// Bottom action bar

pub fn bottom_bar(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    if app.items.is_empty() && app.auto.server.as_ref().is_none_or(|s| s.items.is_empty()) {
        return;
    }
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::symmetric(14, 8)).stroke(Stroke::new(1.0, BORDER));
    egui::Panel::bottom("bottom").frame(frame).show(ui, |ui| {
        ui.horizontal(|ui| {
            let ready: Vec<&Item> = app.items.iter().filter(|i| matches!(i.status, Status::Ready) && i.blocker(&app.config).is_none()).collect();
            let queued: Vec<&Item> = app.items.iter().filter(|i| matches!(i.status, Status::Queued)).collect();
            let done = app.items.iter().filter(|i| matches!(i.status, Status::Done(_))).count();
            let ahead: Vec<&Item> = if app.running { queued.clone() } else { ready.clone() };
            let time: Duration = ahead.iter().filter_map(|i| i.estimate.map(|e| e.time)).sum();
            let bytes: u64 = ahead.iter().filter_map(|i| i.estimate.map(|e| e.bytes)).sum();

            if let Some(w_item) = app.working()
                && let Status::Working(w) = &w_item.status
            {
                let pct = w.progress.fraction.map(|f| format!("{:.0}%", f * 100.0)).unwrap_or_else(|| "RUN".into());
                let eta = w.progress.eta.map(|e| format!(" · {} LEFT", units::duration(e.as_secs_f64()))).unwrap_or_default();
                let q = if queued.is_empty() { String::new() } else { format!(" · +{} QUEUED", queued.len()) };
                ui.label(theme::mono(format!("ACTIVE: {} · {pct}{eta}{q}", w_item.name()), 11.5, TEXT));
            } else if ahead.is_empty() {
                let text = if done > 0 { format!("{done} DONE") } else { "IDLE".into() };
                ui.label(theme::mono(text, 11.5, if done > 0 { GOOD } else { WEAK }));
            } else {
                ui.label(theme::mono(
                    format!("{} READY · ≈ {} · ≈ {}", ahead.len(), units::bytes(bytes), units::duration(time.as_secs_f64())),
                    11.5,
                    TEXT,
                ));
            }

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
    let item_count = app.items.iter().filter(|i| i.editable()).count();
    let config = app.config.clone();
    let comfy = app.comfy.clone();
    let comfy_base = app.comfy_base.clone();
    let loras = app.loras.clone();
    let wan = app.wan.clone();
    let wan_loras = app.wan_loras.clone();
    let v2v = app.v2v.clone();
    let v2v_loras = app.v2v_loras.clone();
    let item = &mut app.items[index];

    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(0)).stroke(Stroke::new(1.0, BORDER));
    egui::Panel::right("inspector").frame(frame).resizable(false).exact_size(336.0).show(ui, |ui| {
        if item.is_picture() {
            picture_inspector(ui, item, &config, (&comfy, &loras), (&comfy_base, &wan, &wan_loras), item_count, actions);
        } else {
            video_inspector(ui, item, &config, (&comfy_base, &v2v, &v2v_loras), item_count, actions);
        }
    });
}

type V2vCtx<'a> = (&'a Result<upscaler::comfy::Comfy, String>, &'a upscaler::video_edit::V2vInventory, &'a [upscaler::comfy::LoraFile]);

fn video_inspector(ui: &mut egui::Ui, item: &mut Item, config: &Config, v2v_ctx: V2vCtx<'_>, editable_items: usize, actions: &mut Vec<Action>) {
    let id = item.id;
    let active_tab = video_tab(ui.ctx(), id);

    // Tabbed Header: UPSCALE | AI EDIT
    egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(0)).stroke(Stroke::new(1.0, DIVIDER)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let tab_w = ui.available_width() / 2.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (tab, label) in [(VideoTab::Upscale, "UPSCALE"), (VideoTab::Edit, "AI EDIT")] {
                let on = active_tab == tab;
                let (rect, r) = ui.allocate_exact_size(Vec2::new(tab_w, 34.0), egui::Sense::click());
                if on {
                    ui.painter().rect_filled(rect, 0, RAISED);
                    let line = egui::Rect::from_min_max(egui::Pos2::new(rect.left(), rect.bottom() - 2.0), rect.max);
                    ui.painter().rect_filled(line, 0, ACCENT);
                } else if r.hovered() {
                    ui.painter().rect_filled(rect, 0, theme::HOVER.gamma_multiply(0.5));
                }
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::new(11.0, egui::FontFamily::Monospace),
                    if on { TEXT } else { WEAK },
                );
                if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    set_video_tab(ui.ctx(), id, tab);
                }
            }
        });
    });

    match active_tab {
        VideoTab::Upscale => video_upscale_inspector(ui, item, config, editable_items, actions),
        VideoTab::Edit => video_edit_inspector(ui, item, v2v_ctx, actions),
    }
}

fn video_upscale_inspector(ui: &mut egui::Ui, item: &mut Item, config: &Config, editable_items: usize, actions: &mut Vec<Action>) {
    let Some(offer) = item.offer.clone() else { return };
    let rec = offer.recommended;
    let editable = item.editable();
    let mut changed = false;

    // Reserve anchored telemetry footer at bottom of inspector
    let footer_h = if item.blocker(config).is_some() || item.output.exists() || item.free_output.is_some_and(|f| item.estimate.is_some_and(|e| f < e.bytes)) {
        66.0
    } else {
        42.0
    };
    let scroll_h = (ui.available_height() - footer_h).max(120.0);

    egui::ScrollArea::vertical().max_height(scroll_h).auto_shrink([false, false]).show(ui, |ui| {
        egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(editable, |ui| {
                // TARGET
                let res_readout = offer
                    .resolution(item.choices.resolution)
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
                changed |= theme::segmented(ui, &mut item.choices.resolution, &res_segs);

                // ENGINE (unified 3-way: FAST | AI NAT | AI SHARP)
                ui.add_space(6.0);
                let scratch = item.ai_scratch(config).unwrap_or(0);
                let fits = item.free_scratch.is_none_or(|f| upscaler::job::scratch_fits(scratch, f));
                let ai_enabled = match &offer.ai {
                    Ok(()) if fits => Ok(()),
                    Ok(()) => Err(format!("Needs {} free scratch; only {} free.", units::bytes(scratch), units::bytes(item.free_scratch.unwrap_or(0)))),
                    Err(why) => Err(why.clone()),
                };
                let engine_readout = match (item.choices.method, item.choices.sharp && offer.sharp_ok) {
                    (Method::Fast, _) => match offer.engine {
                        Engine::Nvidia => "NVENC LANCZOS",
                        Engine::Cpu => "CPU LANCZOS",
                    },
                    (Method::Ai, true) => "ESRGAN X4PLUS",
                    (Method::Ai, false) => match offer.ai_engine {
                        Some(AiEngine::Span(Provider::TensorRtRtx)) => "SPAN · TRT",
                        Some(AiEngine::Span(Provider::DirectMl)) => "SPAN · DML",
                        _ => "AI NEURAL",
                    },
                };
                theme::spec_header(ui, "Engine", engine_readout);
                let mut eng = match (item.choices.method, item.choices.sharp && offer.sharp_ok) {
                    (Method::Fast, _) => EngineChoice::Fast,
                    (Method::Ai, false) => EngineChoice::AiNatural,
                    (Method::Ai, true) => EngineChoice::AiSharp,
                };
                let mut eng_segs = vec![
                    theme::Segment {
                        value: EngineChoice::Fast,
                        label: "FAST".into(),
                        enabled: Ok(()),
                        hover: "Lanczos GPU scaling + hardware encode. Multi-realtime speed.".into(),
                        recommended: rec.method == Method::Fast,
                    },
                    theme::Segment {
                        value: EngineChoice::AiNatural,
                        label: if offer.sharp_ok { "AI NAT".into() } else { "AI".into() },
                        enabled: ai_enabled.clone(),
                        hover: "SPAN neural upscale: faithful detail without hallucinated texture (~40 fps 720p→4K on TRT).".into(),
                        recommended: rec.method == Method::Ai && !rec.sharp,
                    },
                ];
                if offer.sharp_ok {
                    let sharp_ok = ai_enabled.and_then(|()| offer.sharp_model.clone());
                    eng_segs.push(theme::Segment {
                        value: EngineChoice::AiSharp,
                        label: "AI SHARP".into(),
                        enabled: sharp_ok,
                        hover: "Real-ESRGAN x4plus: crisp edges for soft/compressed footage (~10× slower).".into(),
                        recommended: rec.method == Method::Ai && rec.sharp,
                    });
                }
                if theme::segmented(ui, &mut eng, &eng_segs) {
                    match eng {
                        EngineChoice::Fast => {
                            item.choices.method = Method::Fast;
                        }
                        EngineChoice::AiNatural => {
                            item.choices.method = Method::Ai;
                            item.choices.sharp = false;
                        }
                        EngineChoice::AiSharp => {
                            item.choices.method = Method::Ai;
                            item.choices.sharp = true;
                        }
                    }
                    changed = true;
                }

                // CODEC
                ui.add_space(6.0);
                let codec_readout = format!("{}{}", codec_short(item.choices.codec), if item.choices.codec.ten_bit() { " 10-BIT" } else { " 8-BIT" });
                theme::spec_header(ui, "Codec", &codec_readout);
                let res = offer.resolution(item.choices.resolution).cloned();
                let codec_segs: Vec<theme::Segment<Codec>> = [Codec::Av1, Codec::Hevc, Codec::H264]
                    .into_iter()
                    .map(|c| {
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
                    })
                    .collect();
                changed |= theme::segmented(ui, &mut item.choices.codec, &codec_segs);

                // QUALITY
                ui.add_space(6.0);
                theme::spec_header(ui, "Quality", &item.choices.quality.label().to_uppercase());
                let q_segs: Vec<theme::Segment<Quality>> = [
                    (Quality::Balanced, "BAL"),
                    (Quality::High, "HIGH"),
                    (Quality::Maximum, "MAX"),
                ]
                .into_iter()
                .map(|(q, lbl)| theme::Segment { value: q, label: lbl.into(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == rec.quality })
                .collect();
                changed |= theme::segmented(ui, &mut item.choices.quality, &q_segs);

                // TRIM (inline right in inspector)
                ui.add_space(6.0);
                let start_id = egui::Id::unique(("trim-start", item.id));
                let end_id = egui::Id::unique(("trim-end", item.id));
                let mut start_text: String = ui.ctx().data(|d| {
                    d.get_temp(start_id).unwrap_or_else(|| item.choices.trim_start.map(units::duration).unwrap_or_default())
                });
                let mut end_text: String = ui.ctx().data(|d| {
                    d.get_temp(end_id).unwrap_or_else(|| item.choices.trim_end.map(units::duration).unwrap_or_default())
                });
                let parsed_start = if start_text.trim().is_empty() { Ok(None) } else { units::parse_timestamp(&start_text).map(Some) };
                let parsed_end = if end_text.trim().is_empty() { Ok(None) } else { units::parse_timestamp(&end_text).map(Some) };
                let trim_readout = if item.choices.trim_start.is_some() || item.choices.trim_end.is_some() {
                    let s = item.choices.trim_start.unwrap_or(0.0);
                    let e = match (offer.media.duration, item.choices.trim_end) {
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
                let preview_at = upscaler::preview::moment(&offer.media, f64::from(item.preview.at));
                let mut trim_edited = false;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let r1 = ui.add(egui::TextEdit::singleline(&mut start_text).hint_text("0:00").font(egui::TextStyle::Monospace).desired_width(68.0));
                    if theme::micro_btn(ui, "IN").on_hover_text(format!("Set In to preview ({})", units::duration(preview_at))).clicked() {
                        start_text = units::duration(preview_at.floor());
                        trim_edited = true;
                    }
                    let end_hint = offer.media.duration.map(units::duration).unwrap_or_else(|| "end".into());
                    let r2 = ui.add(egui::TextEdit::singleline(&mut end_text).hint_text(end_hint).font(egui::TextStyle::Monospace).desired_width(68.0));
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
                if trim_edited {
                    if let Ok(s) = parsed_start
                        && item.choices.trim_start != s
                    {
                        item.choices.trim_start = s;
                        changed = true;
                    }
                    if let Ok(e) = parsed_end
                        && item.choices.trim_end != e
                    {
                        item.choices.trim_end = e;
                        changed = true;
                    }
                }
                let range_err = match (item.choices.trim_start, item.choices.trim_end) {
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
                let fps = offer.media.video.fps * if item.choices.deinterlace { 2.0 } else { 1.0 };
                theme::spec_header(ui, "Motion", &format!("{} FPS", units::fps(if item.choices.smooth { fps * 2.0 } else { fps })));
                let motion = [
                    theme::Segment { value: false, label: "AS IT IS".into(), enabled: Ok(()), hover: "Keeps the original's frame rate.".into(), recommended: true },
                    theme::Segment { value: true, label: "SMOOTHER".into(), enabled: offer.can_smooth(), hover: "Twice the frames: your ComfyUI makes one between every two. Takes longer, and films lose some of their film look.".into(), recommended: false },
                ];
                changed |= theme::segmented(ui, &mut item.choices.smooth, &motion);

                if item.own_file() {
                    ui.add_space(6.0);
                    if let Some(mark) = mark_row(ui, item.choices.clean, item.preview.view.marking, offer.can_clean()) {
                        item.preview.view.marking = mark;
                        if !mark {
                            changed |= item.choices.clean.take().is_some();
                        }
                    }
                    if item.choices.clean.is_some() {
                        ui.label(RichText::new("Best for small marks on a plain background; over detail it leaves a soft patch.").color(WEAK).size(11.0));
                    }
                }

                // MORE (Container, Deinterlace, Smaller, Output Path)
                ui.add_space(6.0);
                let mut more_tags: Vec<&str> = Vec::new();
                more_tags.push(if item.choices.container == Container::Mp4 { "MP4" } else { "MKV" });
                if item.choices.deinterlace {
                    more_tags.push("DEINT");
                }
                if item.choices.smaller {
                    more_tags.push("UHQ");
                }
                if item.custom_output {
                    more_tags.push("CUSTOM PATH");
                }
                egui::CollapsingHeader::new(theme::mono(format!("MORE · {}", more_tags.join(" · ")), 11.0, WEAK))
                    .id_salt(("more", item.id))
                    .show(ui, |ui| {
                        let losses = offer.mp4_losses();
                        let mp4_hover = if losses.is_empty() { "Widest device compatibility.".to_string() } else { losses.join(" ") };
                        let cont_segs = [
                            theme::Segment { value: Container::Mkv, label: "MKV".into(), enabled: Ok(()), hover: "Keeps every audio and subtitle track.".into(), recommended: true },
                            theme::Segment { value: Container::Mp4, label: "MP4".into(), enabled: Ok(()), hover: mp4_hover, recommended: false },
                        ];
                        changed |= theme::segmented(ui, &mut item.choices.container, &cont_segs);
                        if item.choices.container == Container::Mp4 && !losses.is_empty() {
                            ui.label(RichText::new(losses.join(" ")).color(WARN).size(11.5));
                        }
                        if offer.media.video.interlaced || item.choices.deinterlace {
                            changed |= ui.checkbox(&mut item.choices.deinterlace, "Deinterlace").changed();
                        }
                        if offer.smaller_ok && item.choices.codec == Codec::Av1 {
                            changed |= ui.checkbox(&mut item.choices.smaller, "UHQ AV1 (smaller, ~3× slower)").changed();
                        }
                        ui.add_space(4.0);
                        ui.add(egui::Label::new(theme::mono(item.output.display().to_string(), 10.5, WEAK)).truncate());
                        ui.horizontal(|ui| {
                            if theme::micro_btn(ui, "SAVE AS…").clicked() {
                                let ext = item.choices.container.ext();
                                let mut dialog = rfd::FileDialog::new().set_title("Save upscaled video as").add_filter(ext.to_uppercase(), &[ext]);
                                if let Some(dir) = item.output.parent() {
                                    dialog = dialog.set_directory(dir);
                                }
                                if let Some(name) = item.output.file_name() {
                                    dialog = dialog.set_file_name(name.to_string_lossy());
                                }
                                if let Some(path) = dialog.save_file() {
                                    item.output = path;
                                    item.custom_output = true;
                                    changed = true;
                                }
                            }
                            if item.custom_output && theme::micro_btn(ui, "DEFAULT").clicked() {
                                item.custom_output = false;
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
                                actions.push(Action::ApplyToAll(item.id));
                            }
                        });
                    });
                }
            });
        });
    });

    // Anchored Estimate Footer Strip
    estimate_footer(ui, item, config);

    if changed {
        actions.push(Action::Changed(item.id));
    }
}

fn video_edit_inspector(ui: &mut egui::Ui, item: &mut Item, (comfy_base, v2v, v2v_loras): V2vCtx<'_>, actions: &mut Vec<Action>) {
    use upscaler::animate::{self, Quality as V2vQuality, Resolution};
    use upscaler::comfy::{LORA_STRENGTH, Lora};
    use upscaler::video_edit::{self, MAX_CLIP_SECONDS, MIN_CLIP_SECONDS, STRENGTH_RANGE};

    let Some(offer) = item.offer.clone() else { return };
    let id = item.id;
    let busy = matches!(item.status, Status::Working(_));
    let item_parent = item.path.parent().map(std::path::Path::to_path_buf);
    let (src_w, src_h) = (offer.media.video.width, offer.media.video.height);
    let total_dur = offer.media.duration.filter(|&d| d > 0.0);
    let preview_at = upscaler::preview::moment(&offer.media, f64::from(item.preview.at));
    let trim_span = match (item.choices.trim_start, item.choices.trim_end) {
        (Some(s), Some(e)) if e > s => Some((s, (e - s).clamp(MIN_CLIP_SECONDS, MAX_CLIP_SECONDS))),
        (Some(s), None) => Some((s, MAX_CLIP_SECONDS)),
        _ => None,
    };

    let ve = &mut item.video_edit;
    let selected_backend = v2v.pick(ve.choices.backend_id.as_deref()).cloned();

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(theme::mono("WAN 2.2 · V2V", 10.5, WEAK));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::micro_btn(ui, "↻").on_hover_text("Rescan ComfyUI models folder for Wan 2.2 VACE / Lucy Edit checkpoints & LoRAs").clicked() {
                        actions.push(Action::RefreshV2v);
                    }
                    if comfy_base.is_err() {
                        ui.label(theme::mono("● NO COMFYUI", 10.5, WEAK));
                    } else if v2v.is_ready() {
                        ui.label(theme::mono("● READY", 10.5, GOOD));
                    } else {
                        ui.label(theme::mono("● NO MODELS", 10.5, WARN));
                    }
                });
            });

            if let Err(why) = comfy_base {
                ui.label(RichText::new(why).color(WARN).size(11.5));
            } else if !v2v.is_ready() {
                egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(theme::mono("DROP VACE / LUCY MODELS IN COMFYUI:", 10.5, WARN));
                    for m in &v2v.missing {
                        ui.label(RichText::new(format!("• {m}")).color(WEAK).size(11.0));
                    }
                    ui.label(RichText::new("Uses 100% stock ComfyUI WanVaceToVideo + your 4-step LightX2V LoRAs. Press ↻ once downloaded.").color(WEAK).size(10.5));
                });
                ui.add_space(6.0);
            }

            let running = ve.running.is_some();
            ui.add_enabled_ui(!running, |ui| {
                if v2v.backends.len() > 1
                    && let Some(cur) = &selected_backend
                {
                    theme::spec_header(ui, "Model", &format!("{:.0} FPS", cur.fps()));
                    egui::ComboBox::from_id_salt(("v2v-backend", id)).selected_text(cur.label()).width(ui.available_width()).show_ui(ui, |ui| {
                        for b in &v2v.backends {
                            let on = b.id() == cur.id();
                            if ui.selectable_label(on, b.label()).clicked() {
                                ve.choices.backend_id = Some(b.id().to_string());
                            }
                        }
                    });
                    ui.add_space(6.0);
                } else if let Some(cur) = &selected_backend {
                    ui.label(theme::mono(cur.label(), 10.5, TEXT));
                    ui.add_space(4.0);
                }

                // CLIP SPAN (1–5s guardrail)
                let fps = selected_backend.as_ref().map_or(16.0, video_edit::V2vBackend::fps);
                let (eff_start, eff_dur) = video_edit::clip_window(ve.choices.start, ve.choices.duration, total_dur);
                let frames = video_edit::frame_count_f64(eff_dur, fps);
                theme::spec_header(ui, "Clip Span (1–5s)", &format!("{frames}F · {fps:.0} FPS"));
                let max_start = total_dur.map_or(3600.0, |t| (t - MIN_CLIP_SECONDS).max(0.0));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(theme::mono("IN", 10.0, WEAK));
                    ui.add(egui::DragValue::new(&mut ve.choices.start).range(0.0..=max_start).speed(0.1).fixed_decimals(1).suffix("s"));
                    ui.label(theme::mono("DUR", 10.0, WEAK));
                    ui.add(egui::DragValue::new(&mut ve.choices.duration).range(MIN_CLIP_SECONDS..=MAX_CLIP_SECONDS).speed(0.1).fixed_decimals(1).suffix("s"));
                    if theme::micro_btn(ui, "PREVIEW").on_hover_text(format!("Start clip at preview scrubber ({})", units::duration(preview_at))).clicked() {
                        ve.choices.start = preview_at.min(max_start);
                    }
                    if let Some((ts, td)) = trim_span
                        && theme::micro_btn(ui, "TRIM").on_hover_text("Copy In/Out span from Upscale tab (clamped to 5s)").clicked()
                    {
                        ve.choices.start = ts.min(max_start);
                        ve.choices.duration = td;
                    }
                });
                let span_note = match total_dur {
                    Some(t) => format!("{} → {} ({:.1}S OF {})", units::duration(eff_start), units::duration(eff_start + eff_dur), eff_dur, units::duration(t)),
                    None => format!("{} → {} ({:.1}S)", units::duration(eff_start), units::duration(eff_start + eff_dur), eff_dur),
                };
                ui.label(theme::mono(span_note, 10.0, WEAK));

                // EDIT PROMPT
                ui.add_space(6.0);
                theme::spec_header(ui, "Edit Prompt", "VERBATIM");
                ui.add(
                    egui::TextEdit::multiline(&mut ve.choices.prompt)
                        .hint_text("Describe video edit (e.g. \"neon cyberpunk rain at night\", \"replace jacket with red leather\")")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );

                ui.add_space(4.0);
                egui::CollapsingHeader::new(theme::mono("NEGATIVE PROMPT", 10.5, WEAK))
                    .id_salt(("v2v-neg", id))
                    .show(ui, |ui| {
                        ui.add(egui::TextEdit::multiline(&mut ve.choices.negative_prompt).desired_rows(2).desired_width(f32::INFINITY));
                    });

                // SIZE
                ui.add_space(6.0);
                let step = selected_backend.as_ref().map_or(16, video_edit::V2vBackend::spatial_step);
                let (tw, th) = animate::target_size(src_w, src_h, ve.choices.resolution.short_side(), step);
                theme::spec_header(ui, "Size", &format!("{tw}×{th}"));
                let res_segs: Vec<theme::Segment<Resolution>> = Resolution::ALL
                    .into_iter()
                    .map(|r| {
                        let (rw, rh) = animate::target_size(src_w, src_h, r.short_side(), step);
                        theme::Segment {
                            value: r,
                            label: r.label().into(),
                            enabled: Ok(()),
                            hover: format!("{rw} × {rh} — upscale to 4K afterwards with SPAN."),
                            recommended: r == Resolution::P480,
                        }
                    })
                    .collect();
                theme::segmented(ui, &mut ve.choices.resolution, &res_segs);

                // QUALITY
                ui.add_space(6.0);
                let q_tag = if ve.choices.quality == V2vQuality::Fast && selected_backend.as_ref().is_some_and(video_edit::V2vBackend::has_fast_accel) {
                    "4-STEP ACCEL"
                } else {
                    ve.choices.quality.label()
                };
                theme::spec_header(ui, "Quality", &q_tag.to_uppercase());
                let q_segs: Vec<theme::Segment<V2vQuality>> = [V2vQuality::Fast, V2vQuality::Best]
                    .into_iter()
                    .map(|q| theme::Segment { value: q, label: q.label().to_uppercase(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == V2vQuality::Fast })
                    .collect();
                theme::segmented(ui, &mut ve.choices.quality, &q_segs);

                // VACE CONTROLS: STRENGTH, REFERENCE IMAGE, REGION MASK
                if selected_backend.as_ref().is_none_or(video_edit::V2vBackend::supports_vace_controls) {
                    ui.add_space(6.0);
                    theme::spec_header(ui, "Strength", &format!("{:.2}", ve.choices.strength));
                    ui.add(egui::Slider::new(&mut ve.choices.strength, STRENGTH_RANGE).step_by(0.05).show_value(false));

                    ui.add_space(6.0);
                    theme::spec_header(ui, "Ref Image", if ve.choices.ref_image.is_some() { "ANCHORED" } else { "OPTIONAL" });
                    ui.horizontal_wrapped(|ui| {
                        if theme::micro_btn(ui, "REF IMAGE…")
                            .on_hover_text("Optional reference subject/style image (e.g. a Qwen-edited keyframe)")
                            .clicked()
                        {
                            let mut dialog = rfd::FileDialog::new()
                                .set_title("Choose optional reference image")
                                .add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS)
                                .add_filter("All files", &["*"]);
                            if let Some(dir) = &item_parent {
                                dialog = dialog.set_directory(dir);
                            }
                            if let Some(path) = dialog.pick_file() {
                                ve.choices.ref_image = Some(path);
                            }
                        }
                        if theme::micro_btn(ui, "GRAB FRAME")
                            .on_hover_text("Save current preview frame as PNG and open it in Queue (edit with Qwen, then pick as Ref Image)")
                            .clicked()
                        {
                            actions.push(Action::CaptureFrame(id));
                        }
                        if let Some(ref_img) = &ve.choices.ref_image {
                            let name = ref_img.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| ref_img.display().to_string());
                            theme::pill(ui, name, ACCENT_HI).on_hover_text(ref_img.display().to_string());
                            if theme::micro_btn(ui, "×").on_hover_text("Clear reference image").clicked() {
                                ve.choices.ref_image = None;
                            }
                        }
                    });

                    ui.add_space(6.0);
                    theme::spec_header(ui, "Mask", if ve.choices.mask.is_some() { "INPAINT" } else { "FULL FRAME" });
                    ui.horizontal_wrapped(|ui| {
                        if theme::micro_btn(ui, "MASK FILE…")
                            .on_hover_text("Grayscale mask: white = edit region, black = keep original")
                            .clicked()
                        {
                            let mut dialog = rfd::FileDialog::new()
                                .set_title("Choose mask image (white = edit, black = keep)")
                                .add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS)
                                .add_filter("All files", &["*"]);
                            if let Some(dir) = &item_parent {
                                dialog = dialog.set_directory(dir);
                            }
                            if let Some(path) = dialog.pick_file() {
                                ve.choices.mask = Some(path);
                            }
                        }
                        if let Some(mask) = &ve.choices.mask {
                            let name = mask.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| mask.display().to_string());
                            theme::pill(ui, name, ACCENT_HI).on_hover_text(mask.display().to_string());
                            if theme::micro_btn(ui, "×").on_hover_text("Clear mask").clicked() {
                                ve.choices.mask = None;
                            }
                        }
                    });
                }

                // OPTIONAL LORA
                if !v2v_loras.is_empty() {
                    ui.add_space(6.0);
                    theme::spec_header(ui, "LoRA", "");
                    let shown = ve.choices.lora.as_ref().map_or_else(
                        || "None".to_string(),
                        |l| v2v_loras.iter().find(|f| f.name == l.name).map_or_else(|| l.name.clone(), |f| f.label()),
                    );
                    egui::ComboBox::from_id_salt(("v2v-lora", id)).selected_text(shown).width(ui.available_width()).show_ui(ui, |ui| {
                        if ui.selectable_label(ve.choices.lora.is_none(), "None").clicked() {
                            ve.choices.lora = None;
                        }
                        for f in v2v_loras {
                            let picked = ve.choices.lora.as_ref().is_some_and(|l| l.name == f.name);
                            let mut text = RichText::new(f.label());
                            if f.fit.note_for("Wan 2.2 VACE").is_some() && f.fit.usable() {
                                text = text.color(WARN);
                            }
                            let r = ui.add_enabled(f.fit.usable(), egui::Button::selectable(picked, text));
                            let r = match f.fit.note_for("Wan 2.2 VACE") {
                                Some(n) => r.on_hover_text(&n).on_disabled_hover_text(n),
                                None => r.on_hover_text(&f.name),
                            };
                            if r.clicked() {
                                let strength = ve.choices.lora.as_ref().map_or(1.0, |l| l.strength);
                                ve.choices.lora = Some(Lora { name: f.name.clone(), strength });
                            }
                        }
                    });
                    if let Some(l) = ve.choices.lora.as_mut() {
                        ui.add(egui::Slider::new(&mut l.strength, LORA_STRENGTH).step_by(0.05).text("str"));
                    }
                }
            });

            // RUN / CANCEL
            ui.add_space(10.0);
            if let Some((_, progress)) = &ve.running {
                theme::progress(ui, progress.fraction, 4.0);
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    let eta = progress.eta.map(|t| format!(" · {}", units::duration(t.as_secs_f64()))).unwrap_or_default();
                    ui.label(theme::mono(format!("{}{eta}", progress.stage), 11.0, TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "CANCEL").clicked() {
                            actions.push(Action::CancelVideoEdit(id));
                        }
                    });
                });
            } else {
                let ready = v2v.is_ready() && !ve.choices.prompt.trim().is_empty() && !busy;
                let lbl = if ve.result.is_some() { "EDIT AGAIN" } else { "EDIT VIDEO" };
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            ready,
                            egui::Button::new(theme::mono(lbl, 11.5, if ready { Color32::WHITE } else { WEAK }))
                                .fill(if ready { ACCENT } else { RAISED })
                                .stroke(Stroke::new(1.0, if ready { ACCENT_HI } else { BORDER }))
                                .corner_radius(RADIUS)
                                .min_size(Vec2::new(if ve.result.is_some() { 180.0 } else { ui.available_width() }, 32.0)),
                        )
                        .clicked()
                    {
                        actions.push(Action::EditVideo(id));
                    }
                    if ve.result.is_some() && theme::secondary(ui, "SEED+1").on_hover_text("Same prompt with next seed").clicked() {
                        ve.choices.seed = ve.choices.seed.wrapping_add(1);
                        actions.push(Action::EditVideo(id));
                    }
                });
            }

            if let Some(why) = &ve.error {
                ui.add_space(6.0);
                ui.label(RichText::new(why).color(BAD).size(11.5));
            }
            if let Some(r) = &ve.result {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(theme::mono(format!("EDITED · {}×{} · {:.1}S · {}", r.size.0, r.size.1, r.duration, units::bytes(r.bytes)), 11.0, GOOD));
                if let Some(w) = &r.warning {
                    ui.label(RichText::new(w).color(WARN).size(11.5));
                }
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if theme::primary(ui, "Keep & Queue", !ve.splicing)
                        .on_hover_text("Saves \"name (edited).mp4\" and adds it to the queue ready for 4K upscaling")
                        .clicked()
                    {
                        actions.push(Action::KeepVideoEdit(id));
                    }
                    if total_dur.is_some_and(|t| t > r.duration + 0.15) {
                        if ve.splicing {
                            ui.spinner();
                            ui.label(theme::mono("SPLICING…", 10.5, WEAK));
                        } else if theme::secondary(ui, "Splice")
                            .on_hover_text("Splices this edited clip back into the full original video as \"name (spliced).mp4\"")
                            .clicked()
                        {
                            actions.push(Action::SpliceVideoEdit(id));
                        }
                    }
                    if theme::secondary(ui, "Play").clicked() {
                        crate::play(&r.made);
                    }
                    if theme::secondary(ui, "Discard").clicked() {
                        actions.push(Action::DiscardVideoEdit(id));
                    }
                });
            }
        });
    });
}

type WanCtx<'a> = (&'a Result<upscaler::comfy::Comfy, String>, &'a upscaler::animate::WanInventory, &'a [upscaler::comfy::LoraFile]);

fn picture_inspector(ui: &mut egui::Ui, item: &mut Item, config: &Config, comfy: Ai<'_>, wan_ctx: WanCtx<'_>, editable_items: usize, actions: &mut Vec<Action>) {
    let id = item.id;
    let active_tab = picture_tab(ui.ctx(), id);

    // Tabbed Header: UPSCALE | AI EDIT | ANIMATE
    egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(0)).stroke(Stroke::new(1.0, DIVIDER)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let tab_w = ui.available_width() / 3.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (tab, label) in [(PictureTab::Upscale, "UPSCALE"), (PictureTab::Edit, "AI EDIT"), (PictureTab::Animate, "ANIMATE")] {
                let on = active_tab == tab;
                let (rect, r) = ui.allocate_exact_size(Vec2::new(tab_w, 34.0), egui::Sense::click());
                if on {
                    ui.painter().rect_filled(rect, 0, RAISED);
                    let line = egui::Rect::from_min_max(egui::Pos2::new(rect.left(), rect.bottom() - 2.0), rect.max);
                    ui.painter().rect_filled(line, 0, ACCENT);
                } else if r.hovered() {
                    ui.painter().rect_filled(rect, 0, theme::HOVER.gamma_multiply(0.5));
                }
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::new(11.0, egui::FontFamily::Monospace),
                    if on { TEXT } else { WEAK },
                );
                if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    set_picture_tab(ui.ctx(), id, tab);
                }
            }
        });
    });

    match active_tab {
        PictureTab::Upscale => picture_upscale_inspector(ui, item, config, editable_items, actions),
        PictureTab::Edit => picture_edit_inspector(ui, item, comfy, actions),
        PictureTab::Animate => picture_animate_inspector(ui, item, wan_ctx, actions),
    }
}

fn picture_upscale_inspector(ui: &mut egui::Ui, item: &mut Item, config: &Config, editable_items: usize, actions: &mut Vec<Action>) {
    let Some(p) = &item.pic else { return };
    let offer = p.offer.clone();
    let (w0, h0) = (offer.media.video.width, offer.media.video.height);
    let rec = offer.recommended;
    let editable = item.editable();
    let mut c = p.choices;
    let mut changed = false;
    let mut save_as = None;
    let mut default_name = false;

    let footer_h = if item.blocker(config).is_some() || item.output.exists() { 66.0 } else { 42.0 };
    let scroll_h = (ui.available_height() - footer_h).max(120.0);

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
                    (Method::Fast, _) => EngineChoice::Fast,
                    (Method::Ai, false) => EngineChoice::AiNatural,
                    (Method::Ai, true) => EngineChoice::AiSharp,
                };
                let mut eng_segs = vec![
                    theme::Segment { value: EngineChoice::Fast, label: "FAST".into(), enabled: Ok(()), hover: "Instant Lanczos scaling.".into(), recommended: rec.method == Method::Fast },
                    theme::Segment {
                        value: EngineChoice::AiNatural,
                        label: if offer.styles { "AI NAT".into() } else { "AI".into() },
                        enabled: offer.ai.clone(),
                        hover: "SPAN neural upscale: faithful detail, under a second for most photos.".into(),
                        recommended: rec.method == Method::Ai && !rec.sharp,
                    },
                ];
                if offer.styles {
                    let sharp_ok = offer.ai.clone().and_then(|()| offer.sharp_model.clone());
                    eng_segs.push(theme::Segment {
                        value: EngineChoice::AiSharp,
                        label: "AI SHARP".into(),
                        enabled: sharp_ok,
                        hover: "Real-ESRGAN x4plus: crisp redrawn texture for soft/small photos.".into(),
                        recommended: rec.method == Method::Ai && rec.sharp,
                    });
                }
                if theme::segmented(ui, &mut eng, &eng_segs) {
                    match eng {
                        EngineChoice::Fast => c.method = Method::Fast,
                        EngineChoice::AiNatural => {
                            c.method = Method::Ai;
                            c.sharp = false;
                        }
                        EngineChoice::AiSharp => {
                            c.method = Method::Ai;
                            c.sharp = true;
                        }
                    }
                    changed = true;
                }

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

type Ai<'a> = (&'a Result<upscaler::edit::Comfy, String>, &'a [upscaler::edit::LoraFile]);

fn picture_edit_inspector(ui: &mut egui::Ui, item: &mut Item, (comfy, loras): Ai<'_>, actions: &mut Vec<Action>) {
    use upscaler::edit::{LORA_STRENGTH, Lora, Quality as EditQuality, SIZES};
    let id = item.id;
    let busy = matches!(item.status, Status::Working(_));
    let item_parent = item.path.parent().map(std::path::Path::to_path_buf);
    let own_file = item.own_file();
    let Some(p) = item.pic.as_mut() else { return };
    let e = &mut p.edit;

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(theme::mono("PROMPT", 10.5, WEAK));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if comfy.is_ok() {
                        ui.label(theme::mono("● COMFYUI", 10.5, GOOD));
                    } else {
                        ui.label(theme::mono("● OFFLINE", 10.5, WEAK));
                    }
                });
            });
            if let Err(why) = comfy {
                ui.label(RichText::new(why).color(WARN).size(11.5));
            }

            let running = e.running.is_some();
            ui.add_enabled_ui(!running, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut e.choices.prompt)
                        .hint_text("Describe change (e.g. \"stormy sky\", \"remove car\")")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );

                ui.add_space(6.0);
                theme::spec_header(ui, "Quality", &e.choices.quality.label().to_uppercase());
                let q_segs: Vec<theme::Segment<EditQuality>> = [EditQuality::Fast, EditQuality::Best]
                    .into_iter()
                    .map(|q| theme::Segment { value: q, label: q.label().to_uppercase(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == EditQuality::Fast })
                    .collect();
                theme::segmented(ui, &mut e.choices.quality, &q_segs);

                ui.add_space(6.0);
                theme::spec_header(ui, "Working size", &format!("{} PX", e.choices.side));
                let s_segs: Vec<theme::Segment<u32>> = SIZES
                    .into_iter()
                    .map(|s| theme::Segment {
                        value: s,
                        label: format!("{:.1}MP", f64::from(s) * f64::from(s) / 1e6),
                        enabled: Ok(()),
                        hover: format!("Edit at ~{s}×{s}, then upscale result."),
                        recommended: s == 1024,
                    })
                    .collect();
                theme::segmented(ui, &mut e.choices.side, &s_segs);

                if comfy.is_ok() {
                    ui.add_space(6.0);
                    theme::spec_header(ui, "LoRA", "");
                    ui.horizontal(|ui| {
                        let shown = e.choices.lora.as_ref().map_or_else(
                            || "None".to_string(),
                            |l| loras.iter().find(|f| f.name == l.name).map_or_else(|| l.name.clone(), |f| f.label()),
                        );
                        let before = e.choices.lora.clone();
                        egui::ComboBox::from_id_salt(("edit-lora", id)).selected_text(shown).width(236.0).show_ui(ui, |ui| {
                            if ui.selectable_label(e.choices.lora.is_none(), "None").clicked() {
                                e.choices.lora = None;
                            }
                            for f in loras {
                                let picked = e.choices.lora.as_ref().is_some_and(|l| l.name == f.name);
                                let mut text = RichText::new(f.label());
                                if f.fit.note().is_some() && f.fit.usable() {
                                    text = text.color(WARN);
                                }
                                let r = ui.add_enabled(f.fit.usable(), egui::Button::selectable(picked, text));
                                let r = match f.fit.note() {
                                    Some(n) => r.on_hover_text(&n).on_disabled_hover_text(n),
                                    None => r.on_hover_text(&f.name),
                                };
                                if r.clicked() {
                                    let strength = e.choices.lora.as_ref().map_or(1.0, |l| l.strength);
                                    e.choices.lora = Some(Lora { name: f.name.clone(), strength });
                                }
                            }
                        });
                        if theme::micro_btn(ui, "↻").on_hover_text("Refresh LoRAs").clicked() {
                            actions.push(Action::RefreshLoras);
                        }
                        let renamed = before.as_ref().map(|b| &b.name) != e.choices.lora.as_ref().map(|l| &l.name);
                        if renamed {
                            actions.push(Action::EditLoraChanged(id));
                        }
                    });
                    if let Some(l) = e.choices.lora.as_mut() {
                        let r = ui.add(egui::Slider::new(&mut l.strength, LORA_STRENGTH).step_by(0.05).text("str"));
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            actions.push(Action::EditLoraChanged(id));
                        }
                    }
                }

                // MASK
                ui.add_space(6.0);
                theme::spec_header(ui, "Mask", if e.choices.mask.is_some() { "ACTIVE" } else { "FULL" });
                ui.horizontal_wrapped(|ui| {
                    if theme::micro_btn(ui, "MASK FILE…")
                        .on_hover_text("Grayscale mask: white = edit, black = keep original")
                        .clicked()
                    {
                        let mut dialog = rfd::FileDialog::new()
                            .set_title("Choose mask image (white = edit, black = keep)")
                            .add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS)
                            .add_filter("All files", &["*"]);
                        if let Some(dir) = &item_parent {
                            dialog = dialog.set_directory(dir);
                        }
                        if let Some(path) = dialog.pick_file() {
                            e.choices.mask = Some(path);
                            e.choices.area = None;
                        }
                    }
                    if let Some(mask) = &e.choices.mask {
                        let name = mask.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| mask.display().to_string());
                        theme::pill(ui, name, ACCENT_HI).on_hover_text(mask.display().to_string());
                        if theme::micro_btn(ui, "×").on_hover_text("Clear mask").clicked() {
                            e.choices.mask = None;
                        }
                    }
                });

                if own_file {
                    ui.add_space(6.0);
                    match mark_row(ui, e.choices.area, e.view.marking, comfy.as_ref().map(|_| ()).map_err(Clone::clone)) {
                        Some(true) => actions.push(Action::MarkPlace(id)),
                        Some(false) => {
                            e.view.marking = false;
                            e.choices.area = None;
                        }
                        None => {}
                    }
                    if e.choices.area.is_some() {
                        ui.label(RichText::new("The AI fills in the box. The prompt can stay empty, or say what should be there.").color(WEAK).size(11.0));
                    }
                }
            });

            ui.add_space(10.0);
            if let Some((_, progress)) = &e.running {
                theme::progress(ui, progress.fraction, 4.0);
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    let eta = progress.eta.map(|t| format!(" · {}", units::duration(t.as_secs_f64()))).unwrap_or_default();
                    ui.label(theme::mono(format!("{}{eta}", progress.stage), 11.0, TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "CANCEL").clicked() {
                            actions.push(Action::CancelEdit(id));
                        }
                    });
                });
            } else {
                let ready = (!e.choices.prompt.trim().is_empty() || e.choices.area.is_some()) && !busy;
                let lbl = if e.result.is_some() { "RUN EDIT AGAIN" } else { "RUN AI EDIT" };
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            ready,
                            egui::Button::new(theme::mono(lbl, 11.5, if ready { Color32::WHITE } else { WEAK }))
                                .fill(if ready { ACCENT } else { RAISED })
                                .stroke(Stroke::new(1.0, if ready { ACCENT_HI } else { BORDER }))
                                .corner_radius(RADIUS)
                                .min_size(Vec2::new(if e.result.is_some() { 180.0 } else { ui.available_width() }, 32.0)),
                        )
                        .clicked()
                    {
                        actions.push(Action::Edit(id));
                    }
                    if e.result.is_some() && theme::secondary(ui, "SEED+1").on_hover_text("Same prompt with next seed").clicked() {
                        e.choices.seed = e.choices.seed.wrapping_add(1);
                        actions.push(Action::Edit(id));
                    }
                });
            }

            if let Some(why) = &e.error {
                ui.add_space(6.0);
                ui.label(RichText::new(why).color(BAD).size(11.5));
            }
            if let Some(r) = &e.result {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(theme::mono(format!("RESULT · {}×{}", r.size.0, r.size.1), 11.0, GOOD));
                if let Some(w) = &r.warning {
                    ui.label(RichText::new(w).color(WARN).size(11.5));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, "Keep to queue", true)
                        .on_hover_text("Saves \"name (edited).png\" and adds to queue")
                        .clicked()
                    {
                        actions.push(Action::KeepEdit(id));
                    }
                    if theme::secondary(ui, "Discard").clicked() {
                        actions.push(Action::DiscardEdit(id));
                    }
                });
            }
        });
    });
}

fn picture_animate_inspector(ui: &mut egui::Ui, item: &mut Item, (comfy_base, wan, wan_loras): WanCtx<'_>, actions: &mut Vec<Action>) {
    use upscaler::animate::{self, Length, Quality as AnimQuality, Resolution};
    use upscaler::comfy::{LORA_STRENGTH, Lora};

    let id = item.id;
    let busy = matches!(item.status, Status::Working(_));
    let item_parent = item.path.parent().map(std::path::Path::to_path_buf);
    let Some(p) = item.pic.as_mut() else { return };
    let (src_w, src_h) = (p.offer.media.video.width, p.offer.media.video.height);
    let a = &mut p.animate;

    let selected_backend = wan.pick(a.choices.backend_id.as_deref()).cloned();

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(theme::mono("WAN 2.2 · I2V", 10.5, WEAK));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::micro_btn(ui, "↻").on_hover_text("Rescan ComfyUI models folder for Wan 2.2 checkpoints & LoRAs").clicked() {
                        actions.push(Action::RefreshWan);
                    }
                    if comfy_base.is_err() {
                        ui.label(theme::mono("● NO COMFYUI", 10.5, WEAK));
                    } else if wan.is_ready() {
                        ui.label(theme::mono("● READY", 10.5, GOOD));
                    } else {
                        ui.label(theme::mono("● NO MODELS", 10.5, WARN));
                    }
                });
            });

            if let Err(why) = comfy_base {
                ui.label(RichText::new(why).color(WARN).size(11.5));
            } else if !wan.is_ready() {
                egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(theme::mono("DROP WAN 2.2 FILES IN COMFYUI MODELS:", 10.5, WARN));
                    for m in &wan.missing {
                        ui.label(RichText::new(format!("• {m}")).color(WEAK).size(11.0));
                    }
                    ui.label(RichText::new("Supports official & uncensored community Wan 2.2 checkpoints + 4-step Lightning LoRAs. Press ↻ after downloading.").color(WEAK).size(10.5));
                });
                ui.add_space(6.0);
            }

            let running = a.running.is_some();
            ui.add_enabled_ui(!running, |ui| {
                if wan.backends.len() > 1
                    && let Some(cur) = &selected_backend
                {
                    theme::spec_header(ui, "Model", &format!("{:.0} FPS", cur.fps()));
                    egui::ComboBox::from_id_salt(("wan-backend", id)).selected_text(cur.label()).width(ui.available_width()).show_ui(ui, |ui| {
                        for b in &wan.backends {
                            let on = b.id() == cur.id();
                            if ui.selectable_label(on, b.label()).clicked() {
                                a.choices.backend_id = Some(b.id().to_string());
                            }
                        }
                    });
                    ui.add_space(6.0);
                } else if let Some(cur) = &selected_backend {
                    ui.label(theme::mono(cur.label(), 10.5, TEXT));
                    ui.add_space(4.0);
                }

                theme::spec_header(ui, "Motion Prompt", "VERBATIM");
                ui.add(
                    egui::TextEdit::multiline(&mut a.choices.prompt)
                        .hint_text("Describe motion & camera (e.g. \"slow dolly in, hair blowing in wind\")")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );

                ui.add_space(4.0);
                egui::CollapsingHeader::new(theme::mono("NEGATIVE PROMPT", 10.5, WEAK))
                    .id_salt(("wan-neg", id))
                    .show(ui, |ui| {
                        ui.add(egui::TextEdit::multiline(&mut a.choices.negative_prompt).desired_rows(2).desired_width(f32::INFINITY));
                    });

                // DURATION
                ui.add_space(6.0);
                let fps = selected_backend.as_ref().map_or(16.0, animate::WanBackend::fps);
                let frames = animate::frame_count(a.choices.length.seconds(), fps);
                theme::spec_header(ui, "Duration", &format!("{frames}F · {fps:.0} FPS"));
                let len_segs: Vec<theme::Segment<Length>> = Length::ALL
                    .into_iter()
                    .map(|l| theme::Segment {
                        value: l,
                        label: l.label().into(),
                        enabled: Ok(()),
                        hover: format!("{} seconds ({} frames at {fps:.0} fps)", l.seconds(), animate::frame_count(l.seconds(), fps)),
                        recommended: l == Length::S3,
                    })
                    .collect();
                theme::segmented(ui, &mut a.choices.length, &len_segs);

                // SIZE
                ui.add_space(6.0);
                let step = selected_backend.as_ref().map_or(16, animate::WanBackend::spatial_step);
                let (tw, th) = animate::target_size(src_w, src_h, a.choices.resolution.short_side(), step);
                theme::spec_header(ui, "Size", &format!("{tw}×{th}"));
                let res_segs: Vec<theme::Segment<Resolution>> = Resolution::ALL
                    .into_iter()
                    .map(|r| {
                        let (rw, rh) = animate::target_size(src_w, src_h, r.short_side(), step);
                        theme::Segment {
                            value: r,
                            label: r.label().into(),
                            enabled: Ok(()),
                            hover: format!("{rw} × {rh} — upscale to 4K afterwards with SPAN."),
                            recommended: r == Resolution::P480,
                        }
                    })
                    .collect();
                theme::segmented(ui, &mut a.choices.resolution, &res_segs);

                // QUALITY
                ui.add_space(6.0);
                let q_tag = if a.choices.quality == AnimQuality::Fast && selected_backend.as_ref().is_some_and(animate::WanBackend::has_fast_accel) {
                    "4-STEP ACCEL"
                } else {
                    a.choices.quality.label()
                };
                theme::spec_header(ui, "Quality", &q_tag.to_uppercase());
                let q_segs: Vec<theme::Segment<AnimQuality>> = [AnimQuality::Fast, AnimQuality::Best]
                    .into_iter()
                    .map(|q| theme::Segment { value: q, label: q.label().to_uppercase(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == AnimQuality::Fast })
                    .collect();
                theme::segmented(ui, &mut a.choices.quality, &q_segs);

                // OPTIONAL END FRAME (14B backends via WanFirstLastFrameToVideo)
                if selected_backend.as_ref().is_none_or(animate::WanBackend::supports_end_frame) {
                    ui.add_space(6.0);
                    theme::spec_header(ui, "End Frame", if a.choices.end_frame.is_some() { "FIRST→LAST" } else { "OPTIONAL" });
                    ui.horizontal_wrapped(|ui| {
                        if theme::micro_btn(ui, "END IMAGE…")
                            .on_hover_text("Optional target end frame (WanFirstLastFrameToVideo)")
                            .clicked()
                        {
                            let mut dialog = rfd::FileDialog::new()
                                .set_title("Choose optional end-frame picture")
                                .add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS)
                                .add_filter("All files", &["*"]);
                            if let Some(dir) = &item_parent {
                                dialog = dialog.set_directory(dir);
                            }
                            if let Some(path) = dialog.pick_file() {
                                a.choices.end_frame = Some(path);
                            }
                        }
                        if let Some(end) = &a.choices.end_frame {
                            let name = end.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| end.display().to_string());
                            theme::pill(ui, name, ACCENT_HI).on_hover_text(end.display().to_string());
                            if theme::micro_btn(ui, "×").on_hover_text("Clear end frame").clicked() {
                                a.choices.end_frame = None;
                            }
                        }
                    });
                }

                // OPTIONAL LORA
                if !wan_loras.is_empty() {
                    ui.add_space(6.0);
                    theme::spec_header(ui, "LoRA", "");
                    let shown = a.choices.lora.as_ref().map_or_else(
                        || "None".to_string(),
                        |l| wan_loras.iter().find(|f| f.name == l.name).map_or_else(|| l.name.clone(), |f| f.label()),
                    );
                    egui::ComboBox::from_id_salt(("wan-lora", id)).selected_text(shown).width(ui.available_width()).show_ui(ui, |ui| {
                        if ui.selectable_label(a.choices.lora.is_none(), "None").clicked() {
                            a.choices.lora = None;
                        }
                        for f in wan_loras {
                            let picked = a.choices.lora.as_ref().is_some_and(|l| l.name == f.name);
                            let mut text = RichText::new(f.label());
                            if f.fit.note_for("Wan 2.2").is_some() && f.fit.usable() {
                                text = text.color(WARN);
                            }
                            let r = ui.add_enabled(f.fit.usable(), egui::Button::selectable(picked, text));
                            let r = match f.fit.note_for("Wan 2.2") {
                                Some(n) => r.on_hover_text(&n).on_disabled_hover_text(n),
                                None => r.on_hover_text(&f.name),
                            };
                            if r.clicked() {
                                let strength = a.choices.lora.as_ref().map_or(1.0, |l| l.strength);
                                a.choices.lora = Some(Lora { name: f.name.clone(), strength });
                            }
                        }
                    });
                    if let Some(l) = a.choices.lora.as_mut() {
                        ui.add(egui::Slider::new(&mut l.strength, LORA_STRENGTH).step_by(0.05).text("str"));
                    }
                }
            });

            // RUN / CANCEL
            ui.add_space(10.0);
            if let Some((_, progress)) = &a.running {
                theme::progress(ui, progress.fraction, 4.0);
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    let eta = progress.eta.map(|t| format!(" · {}", units::duration(t.as_secs_f64()))).unwrap_or_default();
                    ui.label(theme::mono(format!("{}{eta}", progress.stage), 11.0, TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "CANCEL").clicked() {
                            actions.push(Action::CancelAnimate(id));
                        }
                    });
                });
            } else {
                let ready = wan.is_ready() && !a.choices.prompt.trim().is_empty() && !busy;
                let lbl = if a.result.is_some() { "GENERATE AGAIN" } else { "GENERATE VIDEO" };
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            ready,
                            egui::Button::new(theme::mono(lbl, 11.5, if ready { Color32::WHITE } else { WEAK }))
                                .fill(if ready { ACCENT } else { RAISED })
                                .stroke(Stroke::new(1.0, if ready { ACCENT_HI } else { BORDER }))
                                .corner_radius(RADIUS)
                                .min_size(Vec2::new(if a.result.is_some() { 180.0 } else { ui.available_width() }, 32.0)),
                        )
                        .clicked()
                    {
                        actions.push(Action::Animate(id));
                    }
                    if a.result.is_some() && theme::secondary(ui, "SEED+1").on_hover_text("Same prompt with next seed").clicked() {
                        a.choices.seed = a.choices.seed.wrapping_add(1);
                        actions.push(Action::Animate(id));
                    }
                });
            }

            if let Some(why) = &a.error {
                ui.add_space(6.0);
                ui.label(RichText::new(why).color(BAD).size(11.5));
            }
            if let Some(r) = &a.result {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(theme::mono(format!("CLIP · {}×{} · {:.1}S · {}", r.size.0, r.size.1, r.duration, units::bytes(r.bytes)), 11.0, GOOD));
                if let Some(w) = &r.warning {
                    ui.label(RichText::new(w).color(WARN).size(11.5));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, "Keep & Queue", true)
                        .on_hover_text("Saves \"name (animated).mp4\" and adds it to the queue ready for 4K upscaling")
                        .clicked()
                    {
                        actions.push(Action::KeepAnimate(id));
                    }
                    if theme::secondary(ui, "Play").clicked() {
                        crate::play(&r.made);
                    }
                    if theme::secondary(ui, "Discard").clicked() {
                        actions.push(Action::DiscardAnimate(id));
                    }
                });
            }
        });
    });
}

fn estimate_footer(ui: &mut egui::Ui, item: &Item, config: &Config) {
    let Some(e) = item.estimate else { return };
    egui::Frame::new().fill(theme::BG).inner_margin(Margin::symmetric(12, 8)).stroke(Stroke::new(1.0, BORDER)).show(ui, |ui| {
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
        } else if item.output.exists() && !matches!(item.status, Status::Done(_)) {
            ui.label(theme::mono("OVERWRITES EXISTING FILE", 10.5, WARN));
        }
    });
}

// ---------------------------------------------------------------------------------------
// Center Hero Canvas (Preview-First, Non-Scrolling)

pub fn central(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(12));
    egui::CentralPanel::default_margins().frame(frame).show(ui, |ui| {
        if let Some(Err(message)) = &app.setup {
            setup_needed(ui, message, actions);
            return;
        }
        let Some(index) = app.selected.and_then(|id| app.items.iter().position(|i| i.id == id)) else {
            welcome(ui, app, actions);
            return;
        };
        let sign_in = (app.prefs.sign_in(), app.browsers.clone());
        let item = &mut app.items[index];
        center_stage(ui, item, &sign_in, actions);
    });
}

fn setup_needed(ui: &mut egui::Ui, message: &str, actions: &mut Vec<Action>) {
    ui.add_space(36.0);
    theme::card(ui, |ui| {
        ui.label(theme::mono("FFMPEG REQUIRED", 14.0, BAD));
        ui.add_space(4.0);
        ui.label(theme::weak(message));
        ui.add_space(8.0);
        ui.hyperlink_to("Download FFmpeg (full build)", upscaler::tools::FFMPEG_DOWNLOAD);
        ui.add_space(8.0);
        if theme::primary(ui, "Check again", true).clicked() {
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
                ui.horizontal(|ui| {
                    let row_w = 370.0_f32.min(ui.available_width());
                    ui.add_space(((ui.available_width() - row_w) * 0.5).max(0.0));
                    if theme::primary(ui, "+ Files", true).on_hover_text("Ctrl+O").clicked() {
                        actions.push(Action::Pick);
                    }
                    if theme::secondary(ui, "+ Folder").clicked() {
                        actions.push(Action::PickFolder);
                    }
                    if theme::secondary(ui, "From URL").clicked() {
                        toggle_link_box(ui);
                    }
                });
                ui.add_space(10.0);
                ui.label(theme::mono("CTRL+O BROWSE · CTRL+V PASTE LINK · ↑/↓ NAVIGATE", 10.5, WEAK));
                ui.add_space(6.0);
                link_box(ui, app, actions);
            });
        });
        if let Some(Ok((tools, _))) = &app.setup
            && tools.ai.is_none()
        {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::mono("AI ENGINE NOT FOUND", 11.0, WARN));
                ui.hyperlink_to("Get Real-ESRGAN", upscaler::tools::REALESRGAN_DOWNLOAD);
            });
        }
    });
}

/// Full-window drag-and-drop overlay.
pub fn drop_overlay(ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop-overlay")));
    let rect = ctx.content_rect();
    painter.rect_filled(rect, 0, Color32::from_rgba_unmultiplied(15, 16, 18, 210));
    painter.rect_stroke(rect.shrink(10.0), RADIUS, Stroke::new(2.0, ACCENT), egui::StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, "DROP TO QUEUE", egui::FontId::new(22.0, egui::FontFamily::Monospace), TEXT);
}

type SignIn = (Option<upscaler::fetch::SignIn>, Vec<Browser>);

fn center_stage(ui: &mut egui::Ui, item: &mut Item, sign_in: &SignIn, actions: &mut Vec<Action>) {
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

    // 2) Active / Done / Failed compact status strip (only when relevant)
    match &item.status {
        Status::Working(_) => {
            working_strip(ui, item, actions);
            ui.add_space(8.0);
        }
        Status::Done(_) => {
            done_strip(ui, item, actions);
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
    let tab = if item.is_picture() { picture_tab(ui.ctx(), item.id) } else { PictureTab::Upscale };
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::symmetric(10, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let title_r = ui
                    .add(egui::Label::new(theme::strong(item.name(), 14.0)).truncate().sense(egui::Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("{}\nClick to show in Explorer", item.path.display()));
                if title_r.clicked() && item.path.exists() {
                    crate::reveal(&item.path);
                }
                if let Some(p) = &item.pic {
                    let m = &p.offer.media;
                    let v = &m.video;
                    let codec = if v.codec == "mjpeg" { "JPEG".to_string() } else { v.codec.to_uppercase() };
                    let alpha = if v.alpha { " · ALPHA" } else { "" };
                    ui.label(theme::mono(
                        format!("{}×{} · {:.1} MP · {codec} {}-BIT{alpha} · {}", v.width, v.height, f64::from(v.width) * f64::from(v.height) / 1e6, v.bit_depth, units::bytes(m.file_size)),
                        11.0,
                        WEAK,
                    ));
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
                    ui.label(theme::mono(
                        format!("{}×{}{intl} · {} FPS{dur} · {} {}-BIT{dyn_tag} · {}", v.width, v.height, units::fps(v.fps), v.codec.to_uppercase(), v.bit_depth, units::bytes(m.file_size)),
                        11.0,
                        WEAK,
                    ));
                }
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !matches!(item.status, Status::Working(_)) && theme::micro_btn(ui, "×").on_hover_text("Remove (Delete)").clicked() {
                    actions.push(Action::Remove(item.id));
                }
                if let Some(p) = &item.pic
                    && tab == PictureTab::Upscale
                    && upscaler::preview::is_large_picture(p.offer.media.video.width, p.offer.media.video.height)
                {
                    let mut mode = item.preview.quick_crop;
                    let segs = [
                        theme::Segment { value: true, label: "1:1".into(), enabled: Ok(()), hover: "Fast 768×768 center crop at 1:1".into(), recommended: false },
                        theme::Segment { value: false, label: "FULL".into(), enabled: Ok(()), hover: "Render full picture (reused on Start)".into(), recommended: false },
                    ];
                    ui.allocate_ui(Vec2::new(112.0, 28.0), |ui| {
                        if theme::segmented(ui, &mut mode, &segs) {
                            actions.push(Action::ToggleQuickCrop(item.id));
                        }
                    });
                }
            });
        });
    });
}

fn working_strip(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Working(w) = &item.status else { return };
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, ACCENT)).corner_radius(RADIUS).inner_margin(Margin::symmetric(10, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let p = &w.progress;
        ui.horizontal(|ui| {
            let stage = if w.cancelling { "STOPPING…" } else if p.stage.is_empty() { "STARTING…" } else { &p.stage };
            ui.label(theme::mono(stage.to_uppercase(), 11.5, TEXT));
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
            ui.label(theme::mono(facts.join(" · "), 11.0, WEAK));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!w.cancelling, egui::Button::new(theme::mono("CANCEL", 11.0, TEXT)).corner_radius(RADIUS).min_size(Vec2::new(0.0, 22.0))).clicked() {
                    actions.push(Action::CancelCurrent);
                }
                if let Some(f) = p.fraction {
                    ui.label(theme::mono(format!("{:.0}%", f * 100.0), 12.5, ACCENT_HI));
                }
            });
        });
        ui.add_space(4.0);
        theme::progress(ui, p.fraction, 4.0);
    });
}

fn done_strip(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Done(d) = &item.status else { return };
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, GOOD.gamma_multiply(0.65))).corner_radius(RADIUS).inner_margin(Margin::symmetric(10, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let secs = d.took.as_secs_f64().max(0.001);
            let mut facts = vec![units::bytes(d.bytes), units::duration(secs)];
            if let Some(offer) = &item.offer
                && let Some(len) = offer.media.duration
            {
                facts.push(format!("{:.1}× RT", len / secs));
            }
            let text = if d.output == item.path { format!("● ORIGINAL SAVED · {}", units::bytes(d.bytes)) } else { format!("● DONE · {}", facts.join(" · ")) };
            ui.label(theme::mono(text, 11.5, GOOD));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if !d.original_gone && !d.deleting && d.output != item.path && d.output.is_file() && theme::micro_btn(ui, "TRASH ORIG").on_hover_text("Move original to Recycle Bin").clicked() {
                    actions.push(Action::AskDeleteOriginal(item.id));
                }
                if !d.original_gone && !d.deleting && (item.offer.is_some() || item.pic.is_some()) && theme::micro_btn(ui, "REDO").clicked() {
                    actions.push(Action::Redo(item.id));
                }
                if theme::micro_btn(ui, "FOLDER").clicked() {
                    crate::reveal(&d.output);
                }
                if d.output.is_file() && item.copy.as_ref().is_none_or(|c| c.result.is_some()) {
                    egui::containers::menu::MenuButton::from_button(theme::micro_button("SMALL COPY")).ui(ui, |ui| {
                        for p in share::Preset::ALL {
                            if ui.button(p.label()).clicked() {
                                actions.push(Action::Copy(item.id, p));
                            }
                        }
                    });
                }
                if ui
                    .add(egui::Button::new(theme::mono(if item.is_picture() { "OPEN" } else { "▶ PLAY" }, 11.0, Color32::WHITE)).fill(ACCENT).stroke(Stroke::NONE).corner_radius(RADIUS).min_size(Vec2::new(0.0, 24.0)))
                    .clicked()
                {
                    crate::play(&d.output);
                }
            });
        });
        if d.deleting {
            ui.label(theme::mono("MOVING ORIGINAL TO RECYCLE BIN…", 10.5, WEAK));
        } else if d.original_gone {
            ui.label(theme::mono("ORIGINAL IN RECYCLE BIN", 10.5, WEAK));
        }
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
/// one (none if the box was too small to be meant).
fn show_marking(ui: &mut egui::Ui, view: &mut compare::View, pair: &compare::Pair, max_height: f32, area: Option<Area>, size: (u32, u32)) -> Option<Option<Area>> {
    if !view.marking {
        let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
        view.marked = area.map(|a| egui::Rect::from_min_size(egui::pos2(a.x as f32 / w, a.y as f32 / h), Vec2::new(a.w as f32 / w, a.h as f32 / h)));
    }
    let marked = compare::show(ui, view, pair, max_height);
    marked.then(|| view.marked.and_then(|r| Area::between(r.min.into(), r.max.into(), size)))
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
    let tab = video_tab(ui.ctx(), item.id);
    let Some(offer) = item.offer.clone() else { return };
    let footer_h = 34.0;
    let canvas_h = (ui.available_height() - footer_h).max(200.0);

    // If on AI EDIT tab and an edited clip exists, show its preview frame + Play overlay!
    if tab == VideoTab::Edit
        && let Some(r) = &item.video_edit.result
    {
        let avail_w = ui.available_width().max(120.0);
        let (outer, resp) = ui.allocate_exact_size(Vec2::new(avail_w, canvas_h), egui::Sense::click());
        let painter = ui.painter_at(outer);
        painter.rect_filled(outer, RADIUS, Color32::from_rgb(10, 11, 13));
        if let Some(tex) = &r.preview_frame {
            let sz = tex.size_vec2();
            let k = (avail_w / sz.x.max(1.0)).min(canvas_h / sz.y.max(1.0));
            let img_rect = egui::Rect::from_center_size(outer.center(), sz * k);
            painter.image(tex.id(), img_rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
        painter.rect_stroke(outer, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
        let play_rect = egui::Rect::from_center_size(outer.center(), Vec2::new(112.0, 36.0));
        painter.rect_filled(play_rect, RADIUS, if resp.hovered() { ACCENT } else { Color32::from_rgba_unmultiplied(15, 16, 18, 215) });
        painter.rect_stroke(play_rect, RADIUS, Stroke::new(1.0, if resp.hovered() { Color32::WHITE } else { ACCENT }), egui::StrokeKind::Inside);
        painter.text(play_rect.center(), egui::Align2::CENTER_CENTER, "▶ PLAY CLIP", egui::FontId::new(12.0, egui::FontFamily::Monospace), Color32::WHITE);
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            crate::play(&r.made);
        }
        ui.add_space(6.0);
        ui.label(theme::mono(
            format!(
                "{} · {}×{} · {:.0} FPS · {}→{} · {} · CLICK TO PLAY",
                r.backend_label.to_uppercase(),
                r.size.0,
                r.size.1,
                r.fps,
                units::duration(r.start),
                units::duration(r.start + r.duration),
                units::bytes(r.bytes)
            ),
            11.0,
            WEAK,
        ));
        return;
    }

    let wanted = item.preview_key();

    match &item.preview.shown {
        Some((key, before, after)) => {
            let aspect = before.size_vec2().x / before.size_vec2().y.max(1.0);
            let method = match (key.method, key.sharp && offer.sharp_ok) {
                (Method::Fast, _) => "FAST",
                (Method::Ai, true) => "AI SHARP",
                (Method::Ai, false) => "AI",
            };
            let after_label = format!("{method} · {}", short_name(key.resolution));
            let pair = compare::Pair { before: Some(before.id()), after: after.id(), aspect, after_px: after.size()[0] as u32, labels: ("SRC", &after_label), overlay: None };
            let v = &offer.media.video;
            item.preview.view.marking &= item.editable();
            if let Some(area) = show_marking(ui, &mut item.preview.view, &pair, canvas_h, item.choices.clean, (v.width, v.height)) {
                item.choices.clean = area;
                actions.push(Action::Changed(item.id));
            }
        }
        None => {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), canvas_h), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, Color32::from_rgb(10, 11, 13));
            ui.painter().rect_stroke(rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
            let msg = if item.preview.error.is_some() { "NO PREVIEW" } else { "RENDERING PREVIEW FRAME…" };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::new(12.0, egui::FontFamily::Monospace), WEAK);
        }
    }

    ui.add_space(6.0);
    // Scrubber & status bar
    ui.horizontal(|ui| {
        let at = upscaler::preview::moment(&offer.media, f64::from(item.preview.at));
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
                item.preview.at = (item.preview.at - step).clamp(0.0, 1.0);
                nudged = true;
            }
            if theme::micro_btn(ui, "+5s").clicked() {
                item.preview.at = (item.preview.at + step).clamp(0.0, 1.0);
                nudged = true;
            }
        }
        let status_reserve = if item.preview.pending.is_some() { 110.0 } else { 10.0 };
        ui.spacing_mut().slider_width = (ui.available_width() - status_reserve).max(80.0);
        let r = ui.add(egui::Slider::new(&mut item.preview.at, 0.0..=1.0).show_value(false));
        let dragging = r.dragged();
        if nudged || r.drag_stopped() || (r.changed() && !dragging) {
            item.preview.debounce();
        }
        if item.preview.pending.is_some() {
            ui.spinner();
            ui.label(theme::mono("UPDATING", 10.5, WEAK));
        }
        let settled = item.preview.debounce_until.is_none_or(|t| std::time::Instant::now() >= t);
        let gpu_paused = item.choices.method == Method::Ai && upscaler::vram::is_busy();
        if !dragging && settled && !gpu_paused && item.preview.pending.is_none() && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) && item.preview.error.is_none() {
            actions.push(Action::Preview(item.id));
        }
    });
    if let Some(e) = &item.preview.error {
        ui.label(theme::mono(e, 10.5, BAD));
    }
}

fn picture_stage(ui: &mut egui::Ui, item: &mut Item, actions: &mut Vec<Action>) {
    let tab = picture_tab(ui.ctx(), item.id);
    let footer_h = 26.0;
    let canvas_h = (ui.available_height() - footer_h).max(200.0);

    // If on ANIMATE tab and a generated clip exists, show its preview frame + Play overlay!
    if tab == PictureTab::Animate
        && let Some(p) = &item.pic
        && let Some(r) = &p.animate.result
    {
        let avail_w = ui.available_width().max(120.0);
        let (outer, resp) = ui.allocate_exact_size(Vec2::new(avail_w, canvas_h), egui::Sense::click());
        let painter = ui.painter_at(outer);
        painter.rect_filled(outer, RADIUS, Color32::from_rgb(10, 11, 13));
        if let Some(tex) = &r.preview_frame {
            let sz = tex.size_vec2();
            let k = (avail_w / sz.x.max(1.0)).min(canvas_h / sz.y.max(1.0));
            let img_rect = egui::Rect::from_center_size(outer.center(), sz * k);
            painter.image(tex.id(), img_rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
        painter.rect_stroke(outer, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
        // Center play badge
        let play_rect = egui::Rect::from_center_size(outer.center(), Vec2::new(112.0, 36.0));
        painter.rect_filled(play_rect, RADIUS, if resp.hovered() { ACCENT } else { Color32::from_rgba_unmultiplied(15, 16, 18, 215) });
        painter.rect_stroke(play_rect, RADIUS, Stroke::new(1.0, if resp.hovered() { Color32::WHITE } else { ACCENT }), egui::StrokeKind::Inside);
        painter.text(play_rect.center(), egui::Align2::CENTER_CENTER, "▶ PLAY CLIP", egui::FontId::new(12.0, egui::FontFamily::Monospace), Color32::WHITE);
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            crate::play(&r.made);
        }
        ui.add_space(4.0);
        ui.label(theme::mono(
            format!("{} · {}×{} · {:.0} FPS · {:.1}S · {} · CLICK TO PLAY", r.backend_label.to_uppercase(), r.size.0, r.size.1, r.fps, r.duration, units::bytes(r.bytes)),
            11.0,
            WEAK,
        ));
        return;
    }

    // If on AI Edit tab and an edit result exists, display the Edit comparison hero!
    if tab == PictureTab::Edit
        && let Some(p) = item.pic.as_mut()
        && let Some(r) = &p.edit.result
    {
        let aspect = r.size.0 as f32 / r.size.1.max(1) as f32;
        let after_lbl = format!("EDITED · {}×{}", r.size.0, r.size.1);
        let pair = compare::Pair { before: Some(r.before.id()), after: r.after.id(), aspect, after_px: r.after.size()[0] as u32, labels: ("SRC", &after_lbl), overlay: None };
        let v = &p.offer.media.video;
        if let Some(area) = show_marking(ui, &mut p.edit.view, &pair, canvas_h, p.edit.choices.area, (v.width, v.height)) {
            p.edit.choices.area = area;
            p.edit.choices.mask = None;
        }
        ui.add_space(4.0);
        let what = match r.choices.prompt.trim() {
            "" => "AREA FILLED IN".to_string(),
            prompt => format!("\"{prompt}\""),
        };
        ui.label(theme::mono(format!("QWEN-IMAGE-2.1 · {what} · {}", r.choices.quality.label().to_uppercase()), 11.0, WEAK));
        return;
    }
    // Marking a place needs the whole picture, not the upscale preview's crop.
    if tab == PictureTab::Edit
        && let Some(p) = item.pic.as_mut()
        && (p.edit.view.marking || p.edit.choices.area.is_some())
        && let Some(original) = &p.edit.original
    {
        let v = &p.offer.media.video;
        let size = (v.width, v.height);
        let pair = compare::Pair { before: Some(original.id()), after: original.id(), aspect: size.0 as f32 / size.1.max(1) as f32, after_px: original.size()[0] as u32, labels: ("SRC", "SRC"), overlay: None };
        if let Some(area) = show_marking(ui, &mut p.edit.view, &pair, canvas_h, p.edit.choices.area, size) {
            p.edit.choices.area = area;
            p.edit.choices.mask = None;
        }
        ui.add_space(4.0);
        ui.label(theme::mono("MARK THE PLACE, THEN RUN AI EDIT", 11.0, WEAK));
        return;
    }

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
                (Method::Ai, true) => "AI SHARP",
                (Method::Ai, false) => "AI",
            };
            let after_label = if key.quick_crop { format!("{method} · 1:1 CROP") } else { format!("{method} · {}PX", key.resolution) };
            let pair = compare::Pair { before: Some(before.id()), after: after.id(), aspect, after_px: after.size()[0] as u32, labels: ("SRC", &after_label), overlay: None };
            compare::show(ui, &mut item.preview.view, &pair, canvas_h);
        }
        None => {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), canvas_h), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, Color32::from_rgb(10, 11, 13));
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
        egui::ComboBox::from_id_salt(("sign-in", salt)).selected_text(name(&picked)).width(170.0).show_ui(ui, |ui| {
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
        let why = tools.and_then(|t| upscaler::fetch::why_not(t, text.trim())).filter(|_| !text.trim().is_empty());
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
                actions.push(Action::AddLink(text.trim().to_string()));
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
            if theme::primary(ui, "Recycle original", true).clicked() {
                actions.push(Action::DeleteOriginal(id));
            }
            if theme::secondary(ui, "Cancel").clicked() {
                actions.push(Action::CancelDelete);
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
    let copied_id = egui::Id::unique("companion-copied-at");
    let modal = egui::Modal::new(egui::Id::unique("phone-companion")).show(ui.ctx(), |ui| {
        ui.set_width(420.0);
        ui.horizontal(|ui| {
            ui.label(theme::mono("PHONE COMPANION · LAN", 13.0, TEXT));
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
            ui.label(theme::mono("UPSCALER-DAEMON ACTIVE ON THIS PORT", 11.0, GOOD));
        }
        ui.add_space(8.0);
        if let Some(qr) = &c.qr {
            let lan_url = format!("http://{}:{}", c.host_ip, c.port);
            ui.vertical_centered(|ui| {
                egui::Frame::new().fill(Color32::WHITE).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.add(egui::Image::new((qr.id(), Vec2::splat(196.0))));
                });
                ui.add_space(6.0);
                ui.label(theme::mono(&lan_url, 12.5, TEXT));
                ui.add_space(4.0);
                let just_copied = ui.ctx().data(|d| d.get_temp::<std::time::Instant>(copied_id)).is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                ui.horizontal(|ui| {
                    ui.add_space(82.0);
                    if theme::micro_btn(ui, if just_copied { "COPIED" } else { "COPY URL" }).clicked() {
                        ui.ctx().copy_text(lan_url);
                        ui.ctx().data_mut(|d| d.insert_temp(copied_id, std::time::Instant::now()));
                    }
                    if theme::micro_btn(ui, "COPY PAIR URI").clicked() {
                        ui.ctx().copy_text(c.pairing_uri());
                        ui.ctx().data_mut(|d| d.insert_temp(copied_id, std::time::Instant::now()));
                    }
                });
            });
        }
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
            if theme::micro_btn(ui, "ROTATE TOKEN").on_hover_text("Generate new pairing QR & invalidate old tokens").clicked() {
                actions.push(Action::RotateCompanionToken);
            }
            if theme::micro_btn(ui, "INSTALL DAEMON").on_hover_text("Run upscaler-daemon.exe silently on Windows login").clicked() {
                actions.push(Action::InstallCompanionDaemon);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, "CLOSE").clicked() {
                    actions.push(Action::ToggleCompanionModal);
                }
            });
        });
    });
    if modal.should_close() {
        actions.push(Action::ToggleCompanionModal);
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
