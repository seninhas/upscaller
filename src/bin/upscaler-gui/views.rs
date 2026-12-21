//! What the window shows: the top bar, the queue, the chosen video or picture (options,
//! preview, progress or result) and the bottom bar with the queue's totals and Start.
//!
//! Views only draw and collect [`Action`]s; `App::handle` acts on them after the frame.

use std::time::Duration;

use eframe::egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use upscaler::config::Config;
use upscaler::fetch::Browser;
use upscaler::media::Dynamic;
use upscaler::options::{AiEngine, Codec, Container, Engine, Method, Provider, Quality};
use upscaler::picture::{self, Format};
use upscaler::units;

use crate::theme::{self, ACCENT, BAD, BORDER, GOOD, RAISED, SIDEBAR, SURFACE, TEXT, WARN, WEAK};
use crate::{Action, App, Item, Status, compare};

// ---------------------------------------------------------------------------------------
// Top bar

pub fn top_bar(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(theme::BG).inner_margin(Margin::symmetric(18, 11)).stroke(Stroke::new(1.0, BORDER));
    egui::Panel::top("top").frame(frame).show(ui, |ui| {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 8, ACCENT);
            ui.painter().rect_stroke(rect, 8, Stroke::new(1.0, theme::ACCENT_HI.gamma_multiply(0.55)), egui::StrokeKind::Inside);
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "⬆", egui::FontId::proportional(15.0), Color32::WHITE);
            ui.add_space(2.0);
            ui.label(theme::strong(upscaler::APP_NAME, 17.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (phone_text, phone_col) = if app.companion.external_daemon {
                    ("Phone · Daemon", GOOD)
                } else if app.companion.active() {
                    ("Phone · Ready", GOOD)
                } else {
                    ("Phone", WEAK)
                };
                if theme::pill_button(ui, phone_text, phone_col, app.companion.active())
                    .on_hover_text("Android companion app: Wi-Fi LAN ingest proxy & QR pairing")
                    .clicked()
                {
                    actions.push(Action::ToggleCompanionModal);
                }
                match &app.setup {
                    None => {
                        ui.label(theme::weak("Checking the graphics card…"));
                        ui.spinner();
                    }
                    Some(Err(_)) => {
                        theme::pill_dot(ui, "Setup needed", BAD);
                    }
                    Some(Ok((tools, g))) => {
                        let (text, color) = match tools.ai {
                            Some(AiEngine::Span(Provider::TensorRtRtx)) => ("AI · TensorRT", GOOD),
                            Some(AiEngine::Span(Provider::DirectMl)) => ("AI · DirectML", GOOD),
                            Some(AiEngine::RealEsrgan) => ("AI · Real-ESRGAN", GOOD),
                            None => ("AI unavailable", WEAK),
                        };
                        theme::pill_dot(ui, text, color).on_hover_text(match tools.ai {
                            Some(AiEngine::Span(Provider::TensorRtRtx)) => "The AI method runs SPAN on NVIDIA TensorRT-RTX, the fastest way on this card.".to_string(),
                            Some(AiEngine::Span(Provider::DirectMl)) => format!(
                                "The AI method runs SPAN on DirectML. Put NVIDIA's TensorRT-RTX files in a \"{}\" folder next to this app to make it about twice as fast.",
                                upscaler::tools::TENSORRT_RTX_FOLDER
                            ),
                            Some(AiEngine::RealEsrgan) => "The AI method runs Real-ESRGAN (ai_engine = \"realesrgan\" in upscaler.toml).".to_string(),
                            None => "No AI runtime was found.".to_string(),
                        });
                        if g.has_nvenc() {
                            let ready = g.nvenc.iter().map(|c| c.label()).collect::<Vec<_>>().join(", ");
                            theme::pill_dot(ui, g.summary(), GOOD).on_hover_text(format!("GPU encoding ready for {ready}"));
                        } else {
                            theme::pill_dot(ui, format!("{} · No GPU encoder", g.summary()), WARN).on_hover_text(g.nvenc_error.clone().unwrap_or_default());
                            if ui.small_button("Check again").clicked() {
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
// Queue

fn status_line(item: &Item) -> (String, Color32) {
    match &item.status {
        Status::Downloading(w) => {
            let pct = w.progress.fraction.map(|f| format!("Downloading {:.0}%", f * 100.0)).unwrap_or_else(|| "Looking up the video".into());
            let speed = w.progress.stage.split_once(" · ").map(|(_, s)| format!(" · {s}")).unwrap_or_default();
            (if w.cancelling { "Stopping…".into() } else { format!("{pct}{speed}") }, theme::ACCENT_HI)
        }
        Status::DownloadWaiting => ("Waiting to download".into(), WEAK),
        Status::DownloadFailed(_) => ("Download failed".into(), BAD),
        Status::Analysing => ("Reading…".into(), WEAK),
        Status::Unusable(_) => ("Can't be upscaled".into(), BAD),
        Status::Ready => (summary(item), WEAK),
        Status::Queued => (format!("Queued · {}", summary(item)), theme::ACCENT_HI),
        Status::Working(w) => {
            let pct = w.progress.fraction.map(|f| format!("{:.0}%", f * 100.0)).unwrap_or_else(|| "Starting".into());
            let eta = w.progress.eta.map(|e| format!(" · {} left", units::duration(e.as_secs_f64()))).unwrap_or_default();
            (if w.cancelling { "Stopping…".into() } else { format!("{pct}{eta}") }, theme::ACCENT_HI)
        }
        Status::Done(d) => (format!("Done · {} · {}", units::bytes(d.bytes), units::duration(d.took.as_secs_f64())), GOOD),
        Status::Failed(_) => ("Failed".into(), BAD),
    }
}

fn summary(item: &Item) -> String {
    if let Some(p) = &item.pic {
        let v = &p.offer.media.video;
        let method = match (p.choices.method, p.choices.sharp && p.offer.styles) {
            (Method::Fast, _) => "Fast",
            (Method::Ai, true) => "AI Sharp",
            (Method::Ai, false) => "AI",
        };
        let (w, h) = p.choices.size.of(v.width, v.height);
        return format!("{} × {} → {w} × {h} · {method} · {}", v.width, v.height, p.choices.format.label());
    }
    let Some(offer) = &item.offer else { return String::new() };
    let to = offer.resolution(item.choices.resolution).map(|r| short_name(r.short)).unwrap_or_default();
    let method = if item.choices.method == Method::Ai { "AI" } else { "Fast" };
    format!("{} → {to} · {method} · {} {}", short_name(offer.media.short_side()), codec_short(item.choices.codec), item.choices.quality.label())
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

fn thumbnail(ui: &mut egui::Ui, item: &Item, size: Vec2, show_badge: bool) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(rect, 7, RAISED);
    if let Some(t) = &item.thumb {
        let tex = t.size_vec2();
        let k = (size.x / tex.x).min(size.y / tex.y);
        let inner = egui::Rect::from_center_size(rect.center(), tex * k);
        ui.painter().image(t.id(), inner, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE);
    } else if matches!(item.status, Status::Analysing | Status::Downloading(_)) {
        ui.put(rect, egui::Spinner::new());
    }
    ui.painter().rect_stroke(rect, 7, Stroke::new(1.0, Color32::from_white_alpha(18)), egui::StrokeKind::Inside);
    if show_badge {
        let tag = if item.is_picture() {
            Some(("PIC".to_string(), theme::ACCENT_HI))
        } else {
            item.offer.as_ref().map(|o| (short_name(o.media.short_side()), TEXT))
        };
        if let Some((lbl, col)) = tag {
            let galley = ui.painter().layout_no_wrap(lbl, egui::FontId::proportional(9.5), col);
            let pill_rect = egui::Align2::RIGHT_BOTTOM.anchor_size(rect.right_bottom() + Vec2::new(-3.0, -3.0), galley.size() + Vec2::new(8.0, 3.0));
            ui.painter().rect_filled(pill_rect, 4, Color32::from_rgba_unmultiplied(13, 15, 20, 210));
            ui.painter().galley(pill_rect.min + Vec2::new(4.0, 1.5), galley, col);
        }
    }
    r
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueFilter {
    All,
    Active,
    Done,
}

pub fn queue_panel(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, BORDER));
    egui::Panel::left("queue").frame(frame).resizable(false).exact_size(326.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::strong("Queue", 16.0));
            theme::pill(ui, app.items.len().to_string(), WEAK);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add(egui::Button::new(RichText::new("+ Add").color(Color32::WHITE).size(13.0)).fill(ACCENT).stroke(Stroke::NONE).corner_radius(8))
                    .on_hover_text("Add videos or pictures (Ctrl+O)")
                    .clicked()
                {
                    actions.push(Action::Pick);
                }
                if ui.add(egui::Button::new(RichText::new("Link").size(13.0)).corner_radius(8)).on_hover_text("Add a video or picture from a web link (or press Ctrl+V with a link copied)").clicked() {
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
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (val, lbl) in [
                    (QueueFilter::All, format!("All ({})", app.items.len())),
                    (QueueFilter::Active, format!("Active ({active_count})")),
                    (QueueFilter::Done, format!("Done ({done_count})")),
                ] {
                    let on = filter == val;
                    let b = egui::Button::new(RichText::new(lbl).size(11.5).color(if on { Color32::WHITE } else { WEAK }))
                        .fill(if on { ACCENT } else { theme::BG })
                        .stroke(Stroke::new(1.0, if on { ACCENT } else { BORDER }))
                        .corner_radius(255)
                        .min_size(Vec2::new(0.0, 22.0));
                    if ui.add(b).clicked() {
                        filter = val;
                    }
                }
            });
        } else {
            filter = QueueFilter::All;
        }
        ui.ctx().data_mut(|d| d.insert_temp(filter_id, filter));

        link_box(ui, app, actions);
        ui.add_space(6.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for item in &app.items {
                let is_done = matches!(item.status, Status::Done(_));
                if (filter == QueueFilter::Active && is_done) || (filter == QueueFilter::Done && !is_done) {
                    continue;
                }
                let selected = app.selected == Some(item.id);
                let fill = if selected { RAISED } else { Color32::TRANSPARENT };
                let stroke = if selected { Stroke::new(1.0, ACCENT.gamma_multiply(0.85)) } else { Stroke::NONE };
                let inner = egui::Frame::new().fill(fill).stroke(stroke).corner_radius(10).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        thumbnail(ui, item, Vec2::new(88.0, 50.0), true);
                        ui.vertical(|ui| {
                            ui.set_width((ui.available_width() - 22.0).max(40.0));
                            ui.add(egui::Label::new(theme::strong(item.name(), 13.5)).truncate());
                            let (line, color) = status_line(item);
                            let prefix = match &item.status {
                                Status::Done(_) => "✔ ",
                                Status::Working(_) | Status::Downloading(_) => "● ",
                                Status::Failed(_) | Status::DownloadFailed(_) | Status::Unusable(_) => "⚠ ",
                                _ => "",
                            };
                            ui.add(egui::Label::new(RichText::new(format!("{prefix}{line}")).color(color).size(12.0)).truncate());
                            if let Status::Working(w) | Status::Downloading(w) = &item.status {
                                ui.add_space(2.0);
                                theme::progress(ui, w.progress.fraction, 5.0);
                            }
                        });
                    });
                });
                let r = inner.response.interact(egui::Sense::click());
                if selected {
                    let bar = egui::Rect::from_min_size(r.rect.left_top() + Vec2::new(1.0, 8.0), Vec2::new(3.0, (r.rect.height() - 16.0).max(8.0)));
                    ui.painter().rect_filled(bar, 2, ACCENT);
                } else if r.hovered() {
                    ui.painter().rect_filled(r.rect, 10, Color32::from_white_alpha(8));
                }
                // A small remove button in the corner, on hover.
                let close = egui::Rect::from_center_size(r.rect.right_top() + Vec2::new(-14.0, 14.0), Vec2::splat(20.0));
                let mut removed = false;
                if r.hovered() || ui.rect_contains_pointer(close) {
                    let c = ui.interact(close, ui.scope_id().with(("remove", item.id)), egui::Sense::click());
                    if c.hovered() {
                        ui.painter().circle_filled(close.center(), 9.0, BAD.gamma_multiply(0.22));
                    }
                    let col = if c.hovered() { BAD } else { WEAK };
                    ui.painter().text(close.center(), egui::Align2::CENTER_CENTER, "✕", egui::FontId::proportional(11.5), col);
                    let tip = match item.status {
                        Status::Working(_) => "Cancel and keep in the queue",
                        Status::Downloading(_) => "Stop the download and remove it",
                        _ => "Remove from the queue (Delete)",
                    };
                    if c.on_hover_text(tip).clicked() {
                        actions.push(Action::Remove(item.id));
                        removed = true;
                    }
                }
                if r.clicked() && !removed {
                    actions.push(Action::Select(item.id));
                }
                ui.add_space(2.0);
            }
        });
    });
}

// ---------------------------------------------------------------------------------------
// Bottom bar

pub fn bottom_bar(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    if app.items.is_empty() {
        return;
    }
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::symmetric(18, 12)).stroke(Stroke::new(1.0, BORDER));
    egui::Panel::bottom("bottom").frame(frame).show(ui, |ui| {
        ui.horizontal(|ui| {
            let ready: Vec<&Item> = app.items.iter().filter(|i| matches!(i.status, Status::Ready) && i.blocker(&app.config).is_none()).collect();
            let queued: Vec<&Item> = app.items.iter().filter(|i| matches!(i.status, Status::Queued)).collect();
            let done = app.items.iter().filter(|i| matches!(i.status, Status::Done(_))).count();
            let ahead: Vec<&Item> = if app.running { queued.clone() } else { ready.clone() };
            let time: Duration = ahead.iter().filter_map(|i| i.estimate.map(|e| e.time)).sum();
            let bytes: u64 = ahead.iter().filter_map(|i| i.estimate.map(|e| e.bytes)).sum();

            ui.vertical(|ui| {
                if let Some(Item { status: Status::Working(w), .. }) = app.working() {
                    let name = app.working().map(Item::name).unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.label(theme::strong(format!("Upscaling {name}"), 14.0));
                        if let Some(f) = w.progress.fraction {
                            theme::pill(ui, format!("{:.0}%", f * 100.0), theme::ACCENT_HI);
                        }
                        if !queued.is_empty() {
                            theme::pill(ui, format!("+{} queued", queued.len()), WEAK);
                        }
                    });
                    let left = w.progress.eta.map(|e| format!(" · {} left", units::duration(e.as_secs_f64()))).unwrap_or_default();
                    ui.label(theme::weak(format!("{}{left}", w.progress.stage)));
                } else if ahead.is_empty() {
                    let text = if done > 0 { format!("{done} finished") } else { "Nothing ready to start yet".into() };
                    ui.label(theme::strong(text, 14.0));
                    ui.label(theme::weak("Add videos or pictures on the left, drop them anywhere, or press Ctrl+V with a link."));
                } else {
                    ui.label(theme::strong(format!("{} ready", things(&ahead)), 14.0));
                    ui.label(theme::weak(format!("About {} · about {} in all", units::duration(time.as_secs_f64()), units::bytes(bytes))));
                }
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let setup_ok = matches!(app.setup, Some(Ok(_)));
                if app.running {
                    if theme::danger(ui, "Stop all").on_hover_text("Cancel the current one and unqueue the rest").clicked() {
                        actions.push(Action::StopAll);
                    }
                    if theme::secondary(ui, "Cancel current").clicked() {
                        actions.push(Action::CancelCurrent);
                    }
                    if !ready.is_empty() && theme::primary(ui, &format!("Queue {} more", ready.len()), true).clicked() {
                        actions.push(Action::Start);
                    }
                } else {
                    let label = if ready.len() > 1 { format!("Start all ({})", ready.len()) } else { "Start upscaling".into() };
                    if theme::primary(ui, &label, setup_ok && !ready.is_empty()).on_hover_text("Start upscaling ready items (Ctrl+Enter)").clicked() {
                        actions.push(Action::Start);
                    }
                }
                if done > 0 && theme::secondary(ui, "Clear finished").clicked() {
                    actions.push(Action::ClearFinished);
                }
            });
        });
    });
}

/// "3 videos", "1 picture", "2 videos and 4 pictures".
fn things(items: &[&Item]) -> String {
    let pictures = items.iter().filter(|i| i.is_picture()).count();
    let videos = items.len() - pictures;
    let n = |k: usize, one: &str| format!("{k} {one}{}", if k == 1 { "" } else { "s" });
    match (videos, pictures) {
        (v, 0) => n(v, "video"),
        (0, p) => n(p, "picture"),
        (v, p) => format!("{} and {}", n(v, "video"), n(p, "picture")),
    }
}

/// "video" or "picture", for messages about one item.
fn kind(item: &Item) -> &'static str {
    if item.is_picture() { "picture" } else { "video" }
}

// ---------------------------------------------------------------------------------------
// Middle

pub fn central(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    let frame = egui::Frame::new().fill(theme::BG).inner_margin(Margin::symmetric(24, 18));
    egui::CentralPanel::default_margins().frame(frame).show(ui, |ui| {
        if let Some(Err(message)) = &app.setup {
            setup_needed(ui, message, actions);
            return;
        }
        let selected = app.selected.and_then(|id| app.items.iter().position(|i| i.id == id));
        let Some(index) = selected else {
            welcome(ui, app, actions);
            return;
        };
        let item_count = app.items.iter().filter(|i| i.editable()).count();
        let config = app.config.clone();
        let sign_in = (app.prefs.sign_in(), app.browsers.clone());
        let comfy = app.comfy.clone();
        let loras = app.loras.clone();
        let item = &mut app.items[index];
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            detail(ui, item, &config, &sign_in, (&comfy, &loras), item_count, actions);
        });
    });
}

fn setup_needed(ui: &mut egui::Ui, message: &str, actions: &mut Vec<Action>) {
    ui.add_space(40.0);
    theme::card(ui, |ui| {
        ui.label(theme::strong("FFmpeg is needed", 20.0));
        ui.add_space(4.0);
        ui.label(theme::weak(message));
        ui.add_space(8.0);
        ui.hyperlink_to("Download FFmpeg (choose a \"full\" build)", upscaler::tools::FFMPEG_DOWNLOAD);
        ui.label(theme::weak("Put ffmpeg.exe and ffprobe.exe next to this app, then check again."));
        ui.add_space(8.0);
        if theme::primary(ui, "Check again", true).clicked() {
            actions.push(Action::RetrySetup);
        }
    });
}

fn welcome(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let avail = ui.available_size();
    ui.add_space((avail.y * 0.09).max(16.0));
    ui.vertical_centered(|ui| {
        ui.set_max_width(680.0);
        let fill = if hovering { theme::ACCENT_SOFT } else { SURFACE };
        let stroke = if hovering { Stroke::new(2.0, ACCENT) } else { Stroke::new(1.5, BORDER) };
        egui::Frame::new().fill(fill).stroke(stroke).corner_radius(18).inner_margin(Margin::symmetric(36, 40)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), egui::Sense::hover());
                ui.painter().rect_filled(icon_rect, 15, ACCENT.gamma_multiply(0.18));
                ui.painter().rect_stroke(icon_rect, 15, Stroke::new(1.2, ACCENT.gamma_multiply(0.6)), egui::StrokeKind::Inside);
                ui.painter().text(icon_rect.center(), egui::Align2::CENTER_CENTER, "⬆", egui::FontId::proportional(26.0), theme::ACCENT_HI);
                ui.add_space(12.0);
                ui.label(theme::strong(if hovering { "Drop to add them" } else { "Drop videos or pictures here" }, 26.0));
                ui.add_space(4.0);
                ui.label(theme::weak("Files, folders, or web links. Each item automatically gets tailored options."));
                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    let row_w = 430.0_f32.min(ui.available_width());
                    ui.add_space(((ui.available_width() - row_w) * 0.5).max(0.0));
                    if theme::primary(ui, "Add files…", true).on_hover_text("Browse for videos or pictures (Ctrl+O)").clicked() {
                        actions.push(Action::Pick);
                    }
                    if theme::secondary(ui, "Add folder…").on_hover_text("Add every video and picture inside a folder").clicked() {
                        actions.push(Action::PickFolder);
                    }
                    if theme::secondary(ui, "From link…").on_hover_text("Download a video or picture from a URL (or press Ctrl+V)").clicked() {
                        toggle_link_box(ui);
                    }
                });
                ui.add_space(8.0);
                ui.label(RichText::new("Tip: Press Ctrl+V anywhere with a link copied, or share from the Phone Companion.").color(WEAK).size(12.0));
                ui.add_space(6.0);
                link_box(ui, app, actions);
            });
        });
        ui.add_space(18.0);
        ui.columns(3, |cols| {
            let facts = [
                ("Fast", "NVENC", "Sharp Lanczos scaling and hardware encoding on your GPU at several times real time."),
                ("AI detail", "SPAN · ESRGAN", "Neural upscaling restores fine texture in soft or low-resolution video and photos."),
                ("Queue & Phone", "Wi-Fi LAN", "Batch local files, web links, or phone shares — your last choices carry over."),
            ];
            for (col, (title, tag, text)) in cols.iter_mut().zip(facts) {
                theme::card(col, |ui| {
                    ui.set_min_height(92.0);
                    ui.horizontal(|ui| {
                        ui.label(theme::strong(title, 14.0));
                        theme::pill(ui, tag, theme::ACCENT_HI);
                    });
                    ui.add_space(4.0);
                    ui.label(RichText::new(text).color(WEAK).size(12.5));
                });
            }
        });
        if let Some(Ok((tools, _))) = &app.setup
            && tools.ai.is_none()
        {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::weak("ai_engine = \"realesrgan\" is set, so for the AI method put realesrgan-ncnn-vulkan.exe and its models folder next to this app."));
                ui.hyperlink_to("Get Real-ESRGAN", upscaler::tools::REALESRGAN_DOWNLOAD);
            });
        }
    });
}

/// Tells the GUI where the user is dropping files.
pub fn drop_overlay(ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop-overlay")));
    let rect = ctx.content_rect();
    painter.rect_filled(rect, 0, Color32::from_rgba_unmultiplied(14, 16, 21, 200));
    painter.rect_stroke(rect.shrink(12.0), 16, Stroke::new(2.0, ACCENT), egui::StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, "Drop to add to the queue", egui::FontId::new(26.0, egui::FontFamily::Name(theme::SEMIBOLD.into())), TEXT);
}

fn header(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        thumbnail(ui, item, Vec2::new(144.0, 81.0), false);
        ui.add_space(8.0);
        ui.vertical(|ui| {
            ui.add(egui::Label::new(theme::strong(item.name(), 21.0)).truncate());
            if let Some(parent) = item.path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let path_resp = ui
                    .add(egui::Label::new(theme::weak(parent.display().to_string())).truncate().sense(egui::Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to show file in Explorer");
                if path_resp.clicked() && item.path.exists() {
                    crate::reveal(&item.path);
                }
            }
            ui.add_space(2.0);
            if let Some(p) = &item.pic {
                let m = &p.offer.media;
                let v = &m.video;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    theme::pill(ui, "Picture", theme::ACCENT_HI);
                    theme::pill(ui, format!("{} × {}", v.width, v.height), TEXT);
                    theme::pill(ui, format!("{:.1} MP", f64::from(v.width) * f64::from(v.height) / 1e6), TEXT);
                    let codec = if v.codec == "mjpeg" { "JPEG".to_string() } else { v.codec.to_uppercase() };
                    theme::pill(ui, format!("{codec} {}-bit", v.bit_depth), TEXT);
                    if v.alpha {
                        theme::pill(ui, "Transparency", TEXT);
                    }
                    theme::pill(ui, units::bytes(m.file_size), TEXT);
                });
            }
            if let Some(offer) = &item.offer {
                let m = &offer.media;
                let v = &m.video;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    theme::pill(ui, format!("{} × {}{}", v.width, v.height, if v.interlaced { " interlaced" } else { "" }), TEXT);
                    theme::pill(ui, format!("{} fps", units::fps(v.fps)), TEXT);
                    if let Some(d) = m.duration {
                        theme::pill(ui, units::duration(d), TEXT);
                    }
                    theme::pill(ui, format!("{} {}-bit", v.codec.to_uppercase(), v.bit_depth), TEXT).on_hover_text(format!("{} {}", v.codec_long, v.profile));
                    match m.dynamic() {
                        Dynamic::Sdr => {}
                        Dynamic::Hdr10 => {
                            theme::pill(ui, "HDR10", WARN);
                        }
                        Dynamic::Hlg => {
                            theme::pill(ui, "HLG", WARN);
                        }
                    }
                    theme::pill(ui, units::bytes(m.file_size), TEXT);
                    if !m.audio.is_empty() {
                        let tip = m.audio.iter().map(|a| format!("{} {}{}", a.codec.to_uppercase(), units::channels(a.channels), a.language.as_ref().map(|l| format!(" ({l})")).unwrap_or_default())).collect::<Vec<_>>().join("\n");
                        theme::pill(ui, format!("{} audio", m.audio.len()), TEXT).on_hover_text(tip);
                    }
                    if !m.subtitles.is_empty() {
                        theme::pill(ui, format!("{} subtitles", m.subtitles.len()), TEXT);
                    }
                });
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            if !matches!(item.status, Status::Working(_)) && ui.add(egui::Button::new("Remove").corner_radius(8)).on_hover_text("Remove from queue (Delete)").clicked() {
                actions.push(Action::Remove(item.id));
            }
        });
    });
}

/// The browser whose sign-ins downloads use, and the browsers on this PC.
type SignIn = (Option<upscaler::fetch::SignIn>, Vec<Browser>);

fn detail(ui: &mut egui::Ui, item: &mut Item, config: &Config, sign_in: &SignIn, comfy: Ai<'_>, editable_items: usize, actions: &mut Vec<Action>) {
    header(ui, item, actions);
    ui.add_space(14.0);
    match &item.status {
        Status::Downloading(_) => {
            download_card(ui, item, actions);
            return;
        }
        Status::DownloadWaiting => {
            theme::card(ui, |ui| {
                ui.label(theme::strong("Waiting to download", 16.0));
                ui.label(theme::weak(format!("{} downloads run at a time; this one starts when one of them finishes.", crate::MAX_DOWNLOADS)));
            });
            return;
        }
        Status::DownloadFailed(message) => {
            let message = message.clone();
            let site = item.link.as_deref().is_some_and(|l| !upscaler::fetch::is_direct(l));
            theme::card(ui, |ui| {
                ui.label(theme::strong("The download didn't work", 16.0).color(BAD));
                let mut text = message;
                ui.add(egui::TextEdit::multiline(&mut text).desired_rows(3).desired_width(f32::INFINITY));
                if site {
                    sign_in_picker(ui, sign_in, "try-again", actions);
                    ui.add_space(4.0);
                }
                ui.horizontal(|ui| {
                    if theme::primary(ui, "Try again", true).clicked() {
                        actions.push(Action::RetryDownload(item.id));
                    }
                    if site && ui.add(egui::Button::new("Update yt-dlp").corner_radius(8)).on_hover_text("Sites change often; a newer yt-dlp usually fixes failed downloads.").clicked() {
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
                    ui.label("Reading the file…");
                });
            });
            return;
        }
        Status::Unusable(message) => {
            theme::card(ui, |ui| {
                ui.label(theme::strong("This file can't be upscaled", 16.0).color(BAD));
                ui.label(theme::weak(message));
            });
            return;
        }
        Status::Working(_) => working_card(ui, item, actions),
        Status::Done(_) => done_card(ui, item, actions),
        Status::Failed(message) => {
            let message = message.clone();
            theme::card(ui, |ui| {
                ui.label(theme::strong("Something went wrong", 16.0).color(BAD));
                let mut text = message;
                ui.add(egui::TextEdit::multiline(&mut text).desired_rows(3).desired_width(f32::INFINITY));
                if theme::primary(ui, "Try again", true).clicked() {
                    actions.push(Action::Retry(item.id));
                }
            });
            ui.add_space(12.0);
        }
        Status::Ready | Status::Queued => {}
    }

    let wide = ui.available_width() > 860.0;
    let editable = item.editable();
    if item.is_picture() {
        if wide {
            ui.columns(2, |cols| {
                cols[0].set_max_width(cols[0].available_width());
                picture_options(&mut cols[0], item, config, editable, editable_items, actions);
                picture_preview(&mut cols[1], item, actions);
                cols[1].add_space(12.0);
                edit_card(&mut cols[1], item, comfy, actions);
            });
        } else {
            picture_options(ui, item, config, editable, editable_items, actions);
            ui.add_space(12.0);
            picture_preview(ui, item, actions);
            ui.add_space(12.0);
            edit_card(ui, item, comfy, actions);
        }
        return;
    }
    if wide {
        ui.columns(2, |cols| {
            cols[0].set_max_width(cols[0].available_width());
            options_column(&mut cols[0], item, config, editable, editable_items, actions);
            preview_card(&mut cols[1], item, actions);
        });
    } else {
        options_column(ui, item, config, editable, editable_items, actions);
        ui.add_space(12.0);
        preview_card(ui, item, actions);
    }
}

fn download_card(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Downloading(w) = &item.status else { return };
    theme::card(ui, |ui| {
        let p = &w.progress;
        ui.horizontal(|ui| {
            let stage = if w.cancelling { "Stopping…" } else if p.stage.is_empty() { "Starting…" } else { p.stage.split(" · ").next().unwrap_or("") };
            ui.add(egui::Label::new(theme::strong(stage, 16.0)).truncate());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!w.cancelling, egui::Button::new("Cancel").corner_radius(8)).clicked() {
                    actions.push(Action::Remove(item.id));
                }
                if let Some(f) = p.fraction {
                    ui.label(theme::strong(format!("{:.0}%", f * 100.0), 20.0).color(theme::ACCENT_HI));
                }
            });
        });
        ui.add_space(4.0);
        theme::progress(ui, p.fraction, 10.0);
        ui.add_space(6.0);
        let mut facts = vec![format!("{} elapsed", units::duration(w.started.elapsed().as_secs_f64()))];
        if let Some((_, speed)) = p.stage.split_once(" · ") {
            facts.push(speed.to_string());
        }
        if let Some(eta) = p.eta {
            facts.push(format!("about {} left", units::duration(eta.as_secs_f64())));
        }
        ui.label(theme::weak(facts.join("   ·   ")));
        ui.add_space(4.0);
        ui.label(theme::weak("When it has downloaded, it is read and gets its options like any other video."));
    });
}

/// "Use my sign-in from [browser]": for videos a site shows only to signed-in viewers.
fn sign_in_picker(ui: &mut egui::Ui, (current, installed): &SignIn, salt: &str, actions: &mut Vec<Action>) {
    use upscaler::fetch::SignIn as Who;
    let mut choices: Vec<Browser> = installed.clone();
    if let Some(Who::Browser(b)) = current
        && !choices.contains(b)
    {
        choices.push(*b);
    }
    let name = |s: &Option<Who>| s.as_ref().map_or_else(|| "Nobody (download as a guest)".to_string(), Who::label);
    let mut picked = current.clone();
    let mut pick_file = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Use my sign-in from").color(TEXT).size(12.5));
        egui::ComboBox::from_id_salt(("sign-in", salt)).selected_text(name(&picked)).width(230.0).show_ui(ui, |ui| {
            ui.selectable_value(&mut picked, None, name(&None));
            for b in &choices {
                ui.selectable_value(&mut picked, Some(Who::Browser(*b)), b.label());
            }
            if let Some(file @ Who::Cookies(_)) = current {
                ui.selectable_value(&mut picked, Some(file.clone()), file.label());
            }
            if ui.selectable_label(false, "Cookies file (cookies.txt)\u{2026}").on_hover_text("A cookies.txt file exported from your browser with an extension, while signed in to the site. Works when Chrome, Edge or Brave won't let their own sign-ins be read. yt-dlp may update the file.").clicked() {
                pick_file = true;
            }
        });
    })
    .response
    .on_hover_text(
        "For videos a site shows only to signed-in viewers (on X, posts marked sensitive). yt-dlp reads that site's sign-in cookies from the browser, or from a cookies file, and sends them only to the site. Firefox works best: Edge and Chrome must be closed completely, and newer versions may refuse; a cookies file works with any browser.",
    );
    if pick_file {
        actions.push(Action::PickCookies);
    } else if picked != *current {
        actions.push(Action::SetSignIn(picked));
    }
}

/// Opens or closes the "Add from link" box.
fn toggle_link_box(ui: &egui::Ui) {
    let id = egui::Id::unique("link-box-open");
    ui.ctx().data_mut(|d| {
        let open = d.get_temp::<bool>(id).unwrap_or(false);
        d.insert_temp(id, !open);
    });
}

/// Closes the "Add from link" box (for Escape shortcut).
pub fn close_link_box(ui: &egui::Ui) {
    let id = egui::Id::unique("link-box-open");
    ui.ctx().data_mut(|d| d.insert_temp(id, false));
}

/// The "Add from link" box, when open: a link in, a queue item out.
fn link_box(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let (open_id, text_id) = (egui::Id::unique("link-box-open"), egui::Id::unique("link-box-text"));
    if !ui.ctx().data(|d| d.get_temp::<bool>(open_id).unwrap_or(false)) {
        return;
    }
    let mut text: String = ui.ctx().data(|d| d.get_temp(text_id).unwrap_or_default());
    let tools = app.tools();
    let mut close = false;
    egui::Frame::new().fill(RAISED).corner_radius(10).inner_margin(Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::strong("Add a video from the web", 13.5));
        let edit = ui.add(egui::TextEdit::singleline(&mut text).hint_text("Paste a link: YouTube, Vimeo, or a video file").desired_width(f32::INFINITY));
        // egui's text boxes have no menu of their own; this one pastes on right-click.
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
            ui.label(RichText::new(why).color(WARN).size(12.0));
        }
        ui.horizontal(|ui| {
            let ok = tools.is_some() && !text.trim().is_empty() && why.is_none();
            if (theme::primary(ui, "Download", ok).clicked() || (entered && ok)) && ok {
                actions.push(Action::AddLink(text.trim().to_string()));
                text.clear();
                close = true;
            }
            if ui.add(egui::Button::new("Close").corner_radius(8)).clicked() {
                close = true;
            }
        });
        if tools.is_some_and(|t| t.ytdlp.is_some()) {
            sign_in_picker(ui, &(app.prefs.sign_in(), app.browsers.clone()), "link-box", actions);
        }
        let saved_to = upscaler::fetch::download_dir(&app.config);
        ui.label(RichText::new(format!("Saved to {}. Only download videos you have the right to: your own, Creative Commons or public domain.", saved_to.display())).color(WEAK).size(11.5));
        if tools.is_some_and(|t| t.ytdlp.is_none()) {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Direct links to video files work as they are. For YouTube and other sites, put yt-dlp.exe and deno.exe next to this app.").color(WEAK).size(11.5));
                ui.hyperlink_to(RichText::new("Get yt-dlp").size(11.5), upscaler::fetch::YTDLP_DOWNLOAD);
            });
        }
        if let Some(update) = &app.ytdlp_update {
            let (msg, color) = match update {
                None => ("Updating yt-dlp…".to_string(), WEAK),
                Some(Ok(m)) => (format!("yt-dlp: {m}"), GOOD),
                Some(Err(e)) => (e.clone(), BAD),
            };
            ui.label(RichText::new(msg).color(color).size(11.5));
        }
    });
    ui.ctx().data_mut(|d| {
        d.insert_temp(text_id, text);
        if close {
            d.insert_temp(open_id, false);
        }
    });
}

fn working_card(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Working(w) = &item.status else { return };
    theme::card(ui, |ui| {
        let p = &w.progress;
        ui.horizontal(|ui| {
            let stage = if w.cancelling {
                "Stopping…"
            } else if p.stage.is_empty() {
                "Starting…"
            } else {
                &p.stage
            };
            ui.label(theme::strong(stage, 16.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!w.cancelling, egui::Button::new("Cancel").corner_radius(8)).clicked() {
                    actions.push(Action::CancelCurrent);
                }
                if let Some(f) = p.fraction {
                    ui.label(theme::strong(format!("{:.0}%", f * 100.0), 20.0).color(theme::ACCENT_HI));
                }
            });
        });
        ui.add_space(4.0);
        theme::progress(ui, p.fraction, 10.0);
        ui.add_space(6.0);
        let mut facts = vec![format!("{} elapsed", units::duration(w.started.elapsed().as_secs_f64()))];
        if let Some(eta) = p.eta {
            facts.push(format!("about {} left", units::duration(eta.as_secs_f64())));
        }
        if let Some(fps) = p.fps {
            facts.push(format!("{fps:.0} frames/s"));
        }
        if let Some(speed) = p.speed {
            facts.push(format!("{speed:.1}× real time"));
        }
        ui.label(theme::weak(facts.join("   ·   ")));
    });
    ui.add_space(12.0);
}

fn done_card(ui: &mut egui::Ui, item: &Item, actions: &mut Vec<Action>) {
    let Status::Done(d) = &item.status else { return };
    theme::card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::strong("✔  Finished", 17.0).color(GOOD));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::secondary(ui, "Show in folder").clicked() {
                    crate::reveal(&d.output);
                }
                if theme::primary(ui, if item.is_picture() { "Open" } else { "▶  Play" }, true).clicked() {
                    crate::play(&d.output);
                }
            });
        });
        ui.add(egui::Label::new(theme::weak(d.output.display().to_string())).truncate());
        let secs = d.took.as_secs_f64().max(0.001);
        let mut facts = vec![units::bytes(d.bytes), format!("took {}", units::duration(secs))];
        if let Some(offer) = &item.offer {
            if let Some(frames) = offer.media.video.frames {
                facts.push(format!("{:.0} frames/s", frames as f64 / secs));
            }
            if let Some(len) = offer.media.duration {
                facts.push(format!("{:.1}× real time", len / secs));
            }
        }
        ui.label(RichText::new(facts.join("   ·   ")).color(TEXT));
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        let busy = d.deleting;
        ui.horizontal_wrapped(|ui| {
            if !d.original_gone
                && ui
                    .add_enabled(!busy, egui::Button::new("↻  Redo with other options").corner_radius(8))
                    .on_hover_text(format!("Not what you hoped for? Opens the options again; starting replaces this upscaled {}.", kind(item)))
                    .clicked()
            {
                actions.push(Action::Redo(item.id));
            }
            if !d.original_gone
                && ui
                    .add_enabled(!busy && d.output.is_file(), egui::Button::new("Delete original…").corner_radius(8))
                    .on_hover_text(format!("Keeps only the upscaled {}. The original goes to the Recycle Bin.", kind(item)))
                    .clicked()
            {
                actions.push(Action::AskDeleteOriginal(item.id));
            }
        });
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(theme::weak("Moving to the Recycle Bin…"));
            });
        }
        if d.original_gone {
            ui.label(theme::weak(format!("The original is in the Recycle Bin; restore it from there to do this {} again.", kind(item))));
        }
        if let Some(e) = &d.delete_error {
            ui.label(RichText::new(e).color(BAD).size(12.5));
        }
    });
    ui.add_space(12.0);
}

/// "Delete the original?" over the window, waiting for the user's yes.
pub fn confirm_delete(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let Some(id) = app.confirm else { return };
    let Some(item) = app.items.iter().find(|i| i.id == id) else { return };
    if !matches!(item.status, Status::Done(_)) {
        return;
    }
    let (title, path, after) = (format!("Delete the original {}?", kind(item)), &item.path, format!("Only the upscaled {} will be left.", kind(item)));
    let modal = egui::Modal::new(egui::Id::unique("confirm-delete")).show(ui.ctx(), |ui| {
        ui.set_width(460.0);
        ui.label(theme::strong(title, 16.0));
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(path.display().to_string()).color(TEXT)).wrap());
        ui.add_space(4.0);
        ui.label(theme::weak(format!("It goes to the Recycle Bin, where you can restore it. {after}")));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new(RichText::new("Move to Recycle Bin").color(egui::Color32::WHITE)).fill(BAD).corner_radius(8)).clicked() {
                actions.push(Action::DeleteOriginal(id));
            }
            if ui.add(egui::Button::new("Cancel").corner_radius(8)).clicked() {
                actions.push(Action::CancelDelete);
            }
        });
    });
    if modal.should_close() {
        actions.push(Action::CancelDelete);
    }
}

/// Phone Companion LAN server & QR pairing modal.
pub fn companion_modal(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    if !app.companion.open {
        return;
    }
    let c = &app.companion;
    let copied_id = egui::Id::unique("companion-copied-at");
    let modal = egui::Modal::new(egui::Id::unique("phone-companion")).show(ui.ctx(), |ui| {
        ui.set_width(440.0);
        ui.horizontal(|ui| {
            ui.label(theme::strong("Phone Companion", 18.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if c.external_daemon {
                    theme::pill_dot(ui, "Background daemon", GOOD);
                } else if c.server.is_some() {
                    theme::pill_dot(ui, "Listening on Wi-Fi", GOOD);
                } else {
                    theme::pill_dot(ui, "Off", WEAK);
                }
            });
        });
        ui.add_space(4.0);
        ui.label(theme::weak("Share links, photos or videos from the Android companion app straight to this PC over your home Wi-Fi."));
        ui.add_space(10.0);
        if !c.external_daemon {
            let mut enabled = c.server.is_some();
            if ui.checkbox(&mut enabled, "Allow phone companion while this window is open").changed() {
                actions.push(Action::SetCompanionEnabled(enabled));
            }
        } else {
            egui::Frame::new()
                .fill(GOOD.gamma_multiply(0.10))
                .stroke(Stroke::new(1.0, GOOD.gamma_multiply(0.30)))
                .corner_radius(8)
                .inner_margin(Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("The low-energy background daemon (upscaler-daemon) is active on this port.").color(GOOD).size(12.5));
                });
        }
        ui.add_space(10.0);
        if let Some(qr) = &c.qr {
            let lan_url = format!("http://{}:{}", c.host_ip, c.port);
            ui.vertical_centered(|ui| {
                egui::Frame::new().fill(Color32::WHITE).corner_radius(12).inner_margin(Margin::same(10)).show(ui, |ui| {
                    ui.add(egui::Image::new((qr.id(), Vec2::splat(200.0))));
                });
                ui.add_space(8.0);
                ui.label(RichText::new(&lan_url).monospace().color(TEXT).size(13.0));
                ui.add_space(4.0);
                let just_copied = ui
                    .ctx()
                    .data(|d| d.get_temp::<std::time::Instant>(copied_id))
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                ui.horizontal(|ui| {
                    ui.add_space(92.0);
                    if ui.small_button(if just_copied { "✔ Copied" } else { "Copy LAN URL" }).clicked() {
                        ui.ctx().copy_text(lan_url);
                        ui.ctx().data_mut(|d| d.insert_temp(copied_id, std::time::Instant::now()));
                    }
                    if ui.small_button("Copy pair URI").on_hover_text("Copies the upscaler://pair URI containing host, port and token").clicked() {
                        ui.ctx().copy_text(c.pairing_uri());
                        ui.ctx().data_mut(|d| d.insert_temp(copied_id, std::time::Instant::now()));
                    }
                });
            });
        }
        ui.add_space(10.0);
        if let Some(err) = &c.error {
            ui.label(RichText::new(err).color(BAD).size(12.5));
        }
        if let Some(note) = &c.startup_note {
            ui.label(RichText::new(note).color(GOOD).size(12.5));
        }
        ui.separator();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Rotate token").on_hover_text("Invalidates previous phone pairings and generates a new QR code").clicked() {
                actions.push(Action::RotateCompanionToken);
            }
            if ui.button("Start daemon with Windows").on_hover_text("Runs upscaler-daemon.exe silently on login so your phone can sync even when this window is closed").clicked() {
                actions.push(Action::InstallCompanionDaemon);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    actions.push(Action::ToggleCompanionModal);
                }
            });
        });
    });
    if modal.should_close() {
        actions.push(Action::ToggleCompanionModal);
    }
}

fn options_column(ui: &mut egui::Ui, item: &mut Item, config: &Config, editable: bool, editable_items: usize, actions: &mut Vec<Action>) {
    let Some(offer) = item.offer.clone() else { return };
    let rec = offer.recommended;
    let mut changed = false;
    ui.add_enabled_ui(editable, |ui| {
        theme::card(ui, |ui| {
            theme::section_first(ui, "Upscale to");
            let segments: Vec<theme::Segment<u32>> = offer
                .resolutions
                .iter()
                .map(|r| theme::Segment {
                    value: r.short,
                    label: short_name(r.short),
                    enabled: Ok(()),
                    hover: format!("{} · {:.1}× the original", r.label(), f64::from(r.short) / f64::from(offer.media.short_side())),
                    recommended: r.short == rec.resolution,
                })
                .collect();
            changed |= theme::segmented(ui, &mut item.choices.resolution, &segments);
            if let Some(r) = offer.resolution(item.choices.resolution) {
                ui.label(theme::weak(format!("{} × {} · {:.1}× the original", r.width, r.height, f64::from(r.short) / f64::from(offer.media.short_side()))));
            }

            theme::section(ui, "Method");
            ui.columns(2, |cols| {
                let fast_blurb = match offer.engine {
                    Engine::Nvidia => "Sharp Lanczos scaling on the graphics card. Several times real time.",
                    Engine::Cpu => "Sharp Lanczos scaling, on the CPU because the GPU encoder is unavailable.",
                };
                let badge = (rec.method == Method::Fast).then_some(("Recommended", GOOD));
                let w = cols[0].available_width();
                if theme::tile(&mut cols[0], item.choices.method == Method::Fast, true, "Fast", badge, fast_blurb, w).clicked() && item.choices.method != Method::Fast {
                    item.choices.method = Method::Fast;
                    changed = true;
                }
                let scratch = item.ai_scratch(config).unwrap_or(0);
                let fits = item.free_scratch.is_none_or(|f| upscaler::job::scratch_fits(scratch, f));
                let (ai_ok, ai_blurb) = match &offer.ai {
                    Ok(()) if fits => (true, match offer.ai_engine {
                        Some(AiEngine::Span(_)) => "A neural network (SPAN) redraws fine detail and texture. Slower than Fast: about 40 frames a second for 720p to 4K on TensorRT.".to_string(),
                        _ => format!("A neural network redraws detail. Much slower. Needs about {} of disk space while it works.", units::bytes(scratch)),
                    }),
                    Ok(()) => (false, format!("Needs about {} of disk space while it works, but only {} is free there.", units::bytes(scratch), units::bytes(item.free_scratch.unwrap_or(0)))),
                    Err(why) => (false, why.clone()),
                };
                let badge = (rec.method == Method::Ai).then_some(("Recommended", GOOD));
                let w = cols[1].available_width();
                if theme::tile(&mut cols[1], item.choices.method == Method::Ai, ai_ok, "AI detail", badge, &ai_blurb, w).clicked() && item.choices.method != Method::Ai {
                    item.choices.method = Method::Ai;
                    changed = true;
                }
            });
            if item.choices.method == Method::Ai && offer.sharp_ok {
                theme::section(ui, "AI style");
                let segments = [
                    theme::Segment {
                        value: false,
                        label: "Natural".into(),
                        enabled: Ok(()),
                        hover: "SPAN: true to the source, never invents texture. Fast. Best for video that is already fairly clean.".into(),
                        recommended: !rec.sharp,
                    },
                    theme::Segment {
                        value: true,
                        label: "Sharp".into(),
                        enabled: offer.sharp_model.clone(),
                        hover: "Real-ESRGAN x4plus: crisp edges on soft, blurry or heavily compressed video, with a slightly painted look on fine texture. About ten times slower.".into(),
                        recommended: rec.sharp,
                    },
                ];
                changed |= theme::segmented(ui, &mut item.choices.sharp, &segments);
                ui.label(theme::weak(if item.choices.sharp {
                    "Crisp edges for soft or blurry video. Slow: about 4 frames a second for 480p."
                } else {
                    "Faithful detail, nothing invented. For soft or blurry video, try Sharp."
                }));
            }

            theme::section(ui, "Format");
            let res = offer.resolution(item.choices.resolution).cloned();
            let segments: Vec<theme::Segment<Codec>> = [Codec::Av1, Codec::Hevc, Codec::H264]
                .into_iter()
                .map(|c| {
                    let why = match &res {
                        Some(r) => offer.why_not(c, r),
                        None => Some("Pick a size first."),
                    };
                    theme::Segment {
                        value: c,
                        label: format!("{}{}", codec_short(c), if c.ten_bit() { " 10-bit" } else { "" }),
                        enabled: why.map_or(Ok(()), |w| Err(w.to_string())),
                        hover: c.blurb().into(),
                        recommended: c == rec.codec,
                    }
                })
                .collect();
            changed |= theme::segmented(ui, &mut item.choices.codec, &segments);
            ui.label(theme::weak(item.choices.codec.blurb()));

            theme::section(ui, "Quality");
            let segments: Vec<theme::Segment<Quality>> = [Quality::Balanced, Quality::High, Quality::Maximum]
                .into_iter()
                .map(|q| theme::Segment { value: q, label: q.label().into(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == rec.quality })
                .collect();
            changed |= theme::segmented(ui, &mut item.choices.quality, &segments);
            ui.label(theme::weak(item.choices.quality.blurb()));

            ui.add_space(8.0);
            let mut active_more: Vec<&str> = Vec::new();
            if item.choices.container == Container::Mp4 {
                active_more.push("MP4");
            }
            if item.choices.deinterlace {
                active_more.push("Deinterlace");
            }
            if item.choices.smaller {
                active_more.push("Smaller");
            }
            if item.choices.trim_start.is_some() || item.choices.trim_end.is_some() {
                active_more.push("Trimmed");
            }
            if item.custom_output {
                active_more.push("Custom name");
            }
            let more_label = if active_more.is_empty() {
                "More options".to_string()
            } else {
                format!("More options  ·  {}", active_more.join(", "))
            };
            egui::CollapsingHeader::new(RichText::new(more_label).color(TEXT)).id_salt(("more", item.id)).show(ui, |ui| {
                theme::section(ui, "Container");
                let losses = offer.mp4_losses();
                let mp4_hover = if losses.is_empty() { "Plays on the widest range of devices.".to_string() } else { format!("Plays on more devices. {}", losses.join(" ")) };
                let segments = [
                    theme::Segment { value: Container::Mkv, label: "MKV".into(), enabled: Ok(()), hover: "Keeps every audio and subtitle track exactly as it is.".into(), recommended: true },
                    theme::Segment { value: Container::Mp4, label: "MP4".into(), enabled: Ok(()), hover: mp4_hover, recommended: false },
                ];
                changed |= theme::segmented(ui, &mut item.choices.container, &segments);
                if item.choices.container == Container::Mp4 && !losses.is_empty() {
                    ui.label(RichText::new(losses.join(" ")).color(WARN).size(12.5));
                }
                if offer.media.video.interlaced || item.choices.deinterlace {
                    changed |= ui
                        .checkbox(&mut item.choices.deinterlace, "Deinterlace (the source is interlaced)")
                        .on_hover_text("Makes a frame of each field, so 50i becomes 50p and motion stays as smooth as on a TV.")
                        .changed();
                }
                if offer.smaller_ok && item.choices.codec == Codec::Av1 {
                    changed |= ui
                        .checkbox(&mut item.choices.smaller, "Smaller files, much slower encode")
                        .on_hover_text("About 15–20% smaller at the same quality, but about 3× slower to encode. Uses NVENC's ultra-high-quality AV1 mode on RTX 50 series cards.")
                        .changed();
                }
                theme::section(ui, "Trim");
                let start_id = egui::Id::unique(("trim-start", item.id));
                let end_id = egui::Id::unique(("trim-end", item.id));
                let mut start_text: String = ui.ctx().data(|d| {
                    d.get_temp(start_id).unwrap_or_else(|| item.choices.trim_start.map(units::duration).unwrap_or_default())
                });
                let mut end_text: String = ui.ctx().data(|d| {
                    d.get_temp(end_id).unwrap_or_else(|| item.choices.trim_end.map(units::duration).unwrap_or_default())
                });
                let mut trim_edited = false;
                let preview_at = upscaler::preview::moment(&offer.media, f64::from(item.preview.at));
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::weak("Start"));
                    let r1 = ui
                        .add(egui::TextEdit::singleline(&mut start_text).hint_text("0:00").desired_width(72.0))
                        .on_hover_text("Optional in-point (SS, MM:SS, or HH:MM:SS)");
                    if ui.small_button("In").on_hover_text(format!("Set Start to current preview frame ({})", units::duration(preview_at))).clicked() {
                        start_text = units::duration(preview_at.floor());
                        trim_edited = true;
                    }
                    ui.add_space(6.0);
                    ui.label(theme::weak("End"));
                    let end_hint = offer.media.duration.map(units::duration).unwrap_or_else(|| "end".into());
                    let r2 = ui
                        .add(egui::TextEdit::singleline(&mut end_text).hint_text(end_hint).desired_width(72.0))
                        .on_hover_text("Optional out-point (SS, MM:SS, or HH:MM:SS)");
                    if ui.small_button("Out").on_hover_text(format!("Set End to current preview frame ({})", units::duration(preview_at))).clicked() {
                        end_text = units::duration(preview_at.ceil());
                        trim_edited = true;
                    }
                    if r1.changed() || r2.changed() {
                        trim_edited = true;
                    }
                    if (!start_text.is_empty() || !end_text.is_empty()) && ui.small_button("Clear").clicked() {
                        start_text.clear();
                        end_text.clear();
                        trim_edited = true;
                    }
                });
                let parsed_start = if start_text.trim().is_empty() { Ok(None) } else { units::parse_timestamp(&start_text).map(Some) };
                let parsed_end = if end_text.trim().is_empty() { Ok(None) } else { units::parse_timestamp(&end_text).map(Some) };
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
                let start_err = parsed_start.as_ref().err().map(|e| format!("Start: {e}"));
                let end_err = parsed_end.as_ref().err().map(|e| format!("End: {e}"));
                let range_err = match (item.choices.trim_start, item.choices.trim_end) {
                    (Some(s), Some(e)) if e <= s => Some("End must be after start.".to_string()),
                    (None, Some(e)) if e <= 0.0 => Some("End must be after 0:00.".to_string()),
                    _ => None,
                };
                if let Some(err) = start_err.or(end_err).or(range_err) {
                    ui.label(RichText::new(err).color(BAD).size(12.0));
                } else if item.choices.trim_start.is_some() || item.choices.trim_end.is_some() {
                    let s = item.choices.trim_start.unwrap_or(0.0);
                    let e = match (offer.media.duration, item.choices.trim_end) {
                        (Some(total), Some(end)) => Some(end.min(total)),
                        (Some(total), None) => Some(total),
                        (None, Some(end)) => Some(end),
                        (None, None) => None,
                    };
                    if let Some(e) = e {
                        ui.label(theme::weak(format!("Trimmed length: {}", units::duration((e - s).max(0.0)))));
                    }
                }
                ui.ctx().data_mut(|d| {
                    d.insert_temp(start_id, start_text);
                    d.insert_temp(end_id, end_text);
                });
                theme::section(ui, "Save as");
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new(item.output.display().to_string()).size(12.5)).truncate());
                });
                ui.horizontal(|ui| {
                    if ui.button("Change…").clicked() {
                        let ext = item.choices.container.ext();
                        let mut dialog = rfd::FileDialog::new().set_title("Save the upscaled video as").add_filter(ext.to_uppercase(), &[ext]);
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
                    if item.custom_output && ui.button("Use the default name").clicked() {
                        item.custom_output = false;
                        changed = true;
                    }
                });
                if item.choices.method == Method::Ai
                    && let Some((place, _)) = item.ai_work(config)
                {
                    let what = if matches!(offer.ai_engine, Some(AiEngine::Span(_))) { "finished parts of the video" } else { "AI frames" };
                    ui.label(theme::weak(format!("The {what} are kept in {} while it works, so a stopped job can carry on (work_dir in upscaler.toml changes it).", place.display())));
                }
            });
            if !offer.notes.is_empty() {
                ui.add_space(6.0);
                for n in &offer.notes {
                    ui.label(RichText::new(format!("•  {n}")).color(WEAK).size(12.5));
                }
            }
        });
    });

    ui.add_space(10.0);
    estimate_card(ui, item, config);
    if editable && editable_items > 1 {
        ui.add_space(6.0);
        if ui.button("Use these settings for every video in the queue").on_hover_text("Each video gets the closest choices it allows").clicked() {
            actions.push(Action::ApplyToAll(item.id));
        }
    }
    if changed {
        actions.push(Action::Changed(item.id));
    }
}

fn estimate_card(ui: &mut egui::Ui, item: &Item, config: &Config) {
    let Some(e) = item.estimate else { return };
    theme::card(ui, |ui| {
        ui.columns(3, |cols| {
            let stat = |ui: &mut egui::Ui, value: String, label: &str| {
                ui.label(theme::strong(value, 18.0));
                ui.label(theme::weak(label));
            };
            stat(&mut cols[0], format!("≈ {}", units::bytes(e.bytes)), "file size");
            stat(&mut cols[1], format!("≈ {}", units::duration(e.time.as_secs_f64())), "to finish");
            if let Some((w, h)) = item.out_size() {
                stat(&mut cols[2], format!("{w} × {h}"), "output");
            }
        });
        if item.free_output.is_some_and(|free| free < e.bytes) {
            ui.label(RichText::new(format!("Only {} is free where the output goes.", units::bytes(item.free_output.unwrap_or(0)))).color(WARN));
        }
        if item.output.exists() && !matches!(item.status, Status::Done(_)) {
            ui.label(RichText::new("A file with the output's name already exists and will be replaced.").color(WARN).size(12.5));
        }
        if let Some(why) = item.blocker(config) {
            ui.label(RichText::new(why).color(BAD));
        }
        let note = if item.is_picture() {
            "Estimates from measurements on this PC; file sizes vary a lot from picture to picture."
        } else {
            "Estimates from measurements of busy game footage on this PC; calm video comes out smaller."
        };
        ui.label(RichText::new(note).color(WEAK).size(11.5));
    });
}

fn preview_card(ui: &mut egui::Ui, item: &mut Item, actions: &mut Vec<Action>) {
    let Some(offer) = item.offer.clone() else { return };
    theme::card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::strong("Preview", 16.0));
            if item.preview.pending.is_some() {
                ui.spinner();
                let what = if item.choices.method == Method::Ai { "Running the AI on one frame…" } else { "Scaling one frame…" };
                ui.label(theme::weak(what));
            }
        });
        ui.add_space(4.0);
        let wanted = item.preview_key();
        match &item.preview.shown {
            Some((key, before, after)) => {
                let aspect = before.size_vec2().x / before.size_vec2().y.max(1.0);
                let method = if key.method == Method::Ai { "AI" } else { "Fast" };
                let after_label = format!("After · {method} · {}", short_name(key.resolution));
                let pair = compare::Pair { before: before.id(), after: after.id(), aspect, after_px: after.size()[0] as u32, labels: ("Before", &after_label) };
                compare::show(ui, &mut item.preview.view, &pair, 520.0);
                if *key != wanted && item.preview.pending.is_none() {
                    ui.label(theme::weak("Shows the earlier settings; updating…"));
                }
            }
            None => {
                let h = (ui.available_width() / 16.0 * 9.0).min(400.0);
                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), egui::Sense::hover());
                ui.painter().rect_filled(rect, 10, Color32::BLACK);
                let text = if item.preview.error.is_some() { "No preview" } else { "Making a preview…" };
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(14.0), WEAK);
            }
        }
        if let Some(e) = &item.preview.error {
            ui.label(RichText::new(e).color(BAD).size(12.5));
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let at = upscaler::preview::moment(&offer.media, f64::from(item.preview.at));
            let total_s = offer.media.duration.filter(|&d| d > 0.0);
            let stamp = match total_s {
                Some(total) => format!("{} / {}", units::duration(at), units::duration(total)),
                None => units::duration(at),
            };
            ui.label(RichText::new(stamp).monospace().color(TEXT).size(12.5));
            let mut nudged = false;
            if let Some(total) = total_s {
                let step = (5.0 / total) as f32;
                if ui.small_button("−5s").on_hover_text("Step back 5 seconds").clicked() {
                    item.preview.at = (item.preview.at - step).clamp(0.0, 1.0);
                    nudged = true;
                }
                if ui.small_button("+5s").on_hover_text("Step forward 5 seconds").clicked() {
                    item.preview.at = (item.preview.at + step).clamp(0.0, 1.0);
                    nudged = true;
                }
            }
            ui.spacing_mut().slider_width = (ui.available_width() - 10.0).max(80.0);
            let r = ui.add(egui::Slider::new(&mut item.preview.at, 0.0..=1.0).show_value(false));
            let dragging = r.dragged();
            if nudged || r.drag_stopped() || (r.changed() && !dragging) {
                item.preview.debounce();
            }
            let settled = item.preview.debounce_until.is_none_or(|t| std::time::Instant::now() >= t);
            let gpu_paused = item.choices.method == Method::Ai && upscaler::vram::is_busy();
            if !dragging && settled && !gpu_paused && item.preview.pending.is_none() && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) && item.preview.error.is_none() {
                actions.push(Action::Preview(item.id));
            }
        });
        if item.choices.method == Method::Ai && upscaler::vram::is_busy() && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) {
            ui.label(RichText::new("AI preview paused while the graphics card is busy with another job.").color(WEAK).size(11.5));
        }
        ui.label(RichText::new("Shows the scaling only: the video's compression isn't in the preview.").color(WEAK).size(11.5));
    });
}

// ---------------------------------------------------------------------------------------
// Pictures

fn picture_options(ui: &mut egui::Ui, item: &mut Item, config: &Config, editable: bool, editable_items: usize, actions: &mut Vec<Action>) {
    let Some(p) = &item.pic else { return };
    let offer = p.offer.clone();
    let (w0, h0) = (offer.media.video.width, offer.media.video.height);
    let rec = offer.recommended;
    let mut c = p.choices;
    let mut changed = false;
    let mut save_as = None;
    let mut default_name = false;
    ui.add_enabled_ui(editable, |ui| {
        theme::card(ui, |ui| {
            theme::section_first(ui, "Upscale to");
            let segments: Vec<theme::Segment<picture::Size>> = offer
                .sizes
                .iter()
                .map(|&s| {
                    let (w, h) = s.of(w0, h0);
                    theme::Segment { value: s, label: s.label(), enabled: Ok(()), hover: format!("{w} × {h} · {:.1}× the original", f64::from(w) / f64::from(w0)), recommended: s == rec.size }
                })
                .collect();
            changed |= theme::segmented(ui, &mut c.size, &segments);
            let (w, h) = c.size.of(w0, h0);
            ui.label(theme::weak(format!("{w} × {h} · {:.1} megapixels", f64::from(w) * f64::from(h) / 1e6)));

            theme::section(ui, "Method");
            ui.columns(2, |cols| {
                let badge = (rec.method == Method::Fast).then_some(("Recommended", GOOD));
                let width = cols[0].available_width();
                if theme::tile(&mut cols[0], c.method == Method::Fast, true, "Fast", badge, "Lanczos scaling. Instant, and adds no detail that isn't there.", width).clicked() && c.method != Method::Fast {
                    c.method = Method::Fast;
                    changed = true;
                }
                let (ai_ok, blurb) = match &offer.ai {
                    Ok(()) => (true, "A neural network redraws detail and texture. A few seconds for a photo.".to_string()),
                    Err(why) => (false, why.clone()),
                };
                let badge = (rec.method == Method::Ai).then_some(("Recommended", GOOD));
                let width = cols[1].available_width();
                if theme::tile(&mut cols[1], c.method == Method::Ai, ai_ok, "AI detail", badge, &blurb, width).clicked() && c.method != Method::Ai {
                    c.method = Method::Ai;
                    changed = true;
                }
            });
            if c.method == Method::Ai && offer.styles {
                theme::section(ui, "AI style");
                let segments = [
                    theme::Segment { value: false, label: "Natural".into(), enabled: Ok(()), hover: "SPAN: true to the original, never invents texture. Under a second for most photos.".into(), recommended: !rec.sharp },
                    theme::Segment { value: true, label: "Sharp".into(), enabled: offer.sharp_model.clone(), hover: "Real-ESRGAN x4plus: crisp edges and redrawn texture, best for soft, small or compressed pictures. About a second per megapixel.".into(), recommended: rec.sharp },
                ];
                changed |= theme::segmented(ui, &mut c.sharp, &segments);
                ui.label(theme::weak(if c.sharp { "Crisp edges and redrawn texture." } else { "Faithful detail, nothing invented. For soft pictures, try Sharp." }));
            }

            theme::section(ui, "Format");
            // BMP, TIFF and GIF come out as PNG, which isn't "as original".
            let original = Some(Format::of(&offer.media)).filter(|&f| f != Format::Png || offer.media.video.codec == "png");
            let segments: Vec<theme::Segment<Format>> = Format::ALL
                .into_iter()
                .map(|f| theme::Segment {
                    value: f,
                    label: if Some(f) == original { format!("{} (as original)", f.label()) } else { f.label().into() },
                    enabled: offer.why_not(f, c.size).map_or(Ok(()), |w| Err(w.to_string())),
                    hover: f.blurb().into(),
                    recommended: f == rec.format,
                })
                .collect();
            changed |= theme::segmented(ui, &mut c.format, &segments);
            ui.label(theme::weak(c.format.blurb()));

            ui.add_space(8.0);
            let mut active_more: Vec<&str> = Vec::new();
            if item.choices.container == Container::Mp4 {
                active_more.push("MP4");
            }
            if item.choices.deinterlace {
                active_more.push("Deinterlace");
            }
            if item.choices.smaller {
                active_more.push("Smaller");
            }
            if item.choices.trim_start.is_some() || item.choices.trim_end.is_some() {
                active_more.push("Trimmed");
            }
            if item.custom_output {
                active_more.push("Custom name");
            }
            let more_label = if active_more.is_empty() {
                "More options".to_string()
            } else {
                format!("More options  ·  {}", active_more.join(", "))
            };
            egui::CollapsingHeader::new(RichText::new(more_label).color(TEXT)).id_salt(("more", item.id)).show(ui, |ui| {
                theme::section(ui, "Save as");
                ui.add(egui::Label::new(RichText::new(item.output.display().to_string()).size(12.5)).truncate());
                ui.horizontal(|ui| {
                    if ui.button("Change…").clicked() {
                        let ext = c.format.ext();
                        let mut dialog = rfd::FileDialog::new().set_title("Save the upscaled picture as").add_filter(ext.to_uppercase(), &[ext]);
                        if let Some(dir) = item.output.parent() {
                            dialog = dialog.set_directory(dir);
                        }
                        if let Some(name) = item.output.file_name() {
                            dialog = dialog.set_file_name(name.to_string_lossy());
                        }
                        save_as = dialog.save_file();
                    }
                    if item.custom_output && ui.button("Use the default name").clicked() {
                        default_name = true;
                    }
                });
            });
            if !offer.notes.is_empty() {
                ui.add_space(6.0);
                for n in &offer.notes {
                    ui.label(RichText::new(format!("•  {n}")).color(WEAK).size(12.5));
                }
            }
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

    ui.add_space(10.0);
    estimate_card(ui, item, config);
    if editable && editable_items > 1 {
        ui.add_space(6.0);
        if ui.button("Use these settings for every picture in the queue").on_hover_text("Each picture gets the closest choices it allows").clicked() {
            actions.push(Action::ApplyToAll(item.id));
        }
    }
    if changed {
        actions.push(Action::Changed(item.id));
    }
}

fn picture_preview(ui: &mut egui::Ui, item: &mut Item, actions: &mut Vec<Action>) {
    let Some(p) = &item.pic else { return };
    let ai = p.choices.method == Method::Ai;
    let styles = p.offer.styles;
    let (sw, sh) = (p.offer.media.video.width, p.offer.media.video.height);
    let large = upscaler::preview::is_large_picture(sw, sh);
    let quick_crop = item.preview.quick_crop;
    let (w, h) = item.out_size().unwrap_or((1, 1));
    theme::card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::strong("Preview", 16.0));
            if item.preview.pending.is_some() {
                ui.spinner();
                let what = match (quick_crop, ai) {
                    (true, true) => "Running AI on 1:1 crop…",
                    (true, false) => "Scaling 1:1 crop…",
                    (false, true) => "Running AI on picture…",
                    (false, false) => "Scaling picture…",
                };
                ui.label(theme::weak(what));
            }
            if large {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut mode = quick_crop;
                    let segs = [
                        theme::Segment {
                            value: true,
                            label: "1:1 Crop".into(),
                            enabled: Ok(()),
                            hover: "Fast single-tile 768 × 768 center crop at 1:1 pixels".into(),
                            recommended: false,
                        },
                        theme::Segment {
                            value: false,
                            label: "Full".into(),
                            enabled: Ok(()),
                            hover: "Render the entire picture (slower, but Start saves it directly)".into(),
                            recommended: false,
                        },
                    ];
                    if theme::segmented(ui, &mut mode, &segs) {
                        actions.push(Action::ToggleQuickCrop(item.id));
                    }
                });
            }
        });
        ui.add_space(4.0);
        let wanted = item.preview_key();
        match &item.preview.shown {
            Some((key, before, after)) => {
                let aspect = before.size_vec2().x / before.size_vec2().y.max(1.0);
                let method = match (key.method, key.sharp && styles) {
                    (Method::Fast, _) => "Fast",
                    (Method::Ai, true) => "AI Sharp",
                    (Method::Ai, false) => "AI",
                };
                let after_label = if key.quick_crop {
                    format!("After · {method} · 1:1 crop")
                } else {
                    format!("After · {method} · {} px wide", key.resolution)
                };
                let pair = compare::Pair { before: before.id(), after: after.id(), aspect, after_px: after.size()[0] as u32, labels: ("Before", &after_label) };
                compare::show(ui, &mut item.preview.view, &pair, 520.0);
                if *key != wanted && item.preview.pending.is_none() {
                    ui.label(theme::weak("Shows the earlier settings; updating…"));
                }
            }
            None => {
                let (pw, ph) = if quick_crop { (sw.min(768), sh.min(768)) } else { (w, h) };
                let height = (ui.available_width() * ph as f32 / pw.max(1) as f32).min(400.0);
                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), egui::Sense::hover());
                ui.painter().rect_filled(rect, 10, Color32::BLACK);
                let text = if item.preview.error.is_some() { "No preview" } else { "Making a preview…" };
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(14.0), WEAK);
            }
        }
        let mut retry = false;
        if let Some(e) = &item.preview.error {
            ui.label(RichText::new(e).color(BAD).size(12.5));
            retry = ui.button("Try again").clicked();
        }
        if retry {
            item.preview.error = None;
        }
        let settled = item.preview.debounce_until.is_none_or(|t| std::time::Instant::now() >= t);
        let gpu_paused = ai && upscaler::vram::is_busy();
        let idle = settled && !gpu_paused && item.preview.pending.is_none() && item.preview.error.is_none();
        if idle && item.editable() && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) {
            actions.push(Action::Preview(item.id));
        }
        if gpu_paused && item.preview.shown.as_ref().is_none_or(|(k, _, _)| *k != wanted) {
            ui.label(RichText::new("AI preview paused while the graphics card is busy with another job.").color(WEAK).size(11.5));
        }
        let max = upscaler::preview::PICTURE_PREVIEW_MAX;
        let note = if quick_crop {
            "1:1 center-crop preview (1 tile) for speed; Start upscales the full picture.".to_string()
        } else if w.max(h) > max {
            format!("This is the finished picture, shown at up to {max} pixels across; Start saves it without redoing the work.")
        } else {
            "This is the finished picture; Start saves it without redoing the work.".to_string()
        };
        ui.label(RichText::new(note).color(WEAK).size(11.5));
    });
}

/// "Edit with AI": a prompt for Qwen-Image-2.1 in ComfyUI, and the edit's before/after.
/// ComfyUI (or why there is none) and the LoRAs in it, for the Edit with AI card.
type Ai<'a> = (&'a Result<upscaler::edit::Comfy, String>, &'a [upscaler::edit::LoraFile]);

/// The LoRA picker: none or one from ComfyUI's loras folder, and its strength.
fn lora_picker(ui: &mut egui::Ui, id: u64, lora: &mut Option<upscaler::edit::Lora>, loras: &[upscaler::edit::LoraFile], actions: &mut Vec<Action>) {
    use upscaler::edit::{LORA_STRENGTH, Lora};
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::weak("LoRA"));
        let shown = lora.as_ref().map_or_else(|| "None".to_string(), |l| loras.iter().find(|f| f.name == l.name).map_or_else(|| l.name.clone(), |f| f.label()));
        let before = lora.clone();
        egui::ComboBox::from_id_salt(("edit-lora", id)).selected_text(shown).width(220.0).show_ui(ui, |ui| {
            if ui.selectable_label(lora.is_none(), "None").clicked() {
                *lora = None;
            }
            for f in loras {
                let picked = lora.as_ref().is_some_and(|l| l.name == f.name);
                let mut text = RichText::new(f.label());
                if f.fit.note().is_some() && f.fit.usable() {
                    text = text.color(WARN);
                }
                let r = ui.add_enabled(f.fit.usable(), egui::Button::selectable(picked, text));
                let r = match f.fit.note() {
                    Some(n) => r.on_hover_text(n).on_disabled_hover_text(f.fit.note().unwrap_or_default()),
                    None => r.on_hover_text(&f.name),
                };
                if r.clicked() {
                    let strength = lora.as_ref().map_or(1.0, |l| l.strength);
                    *lora = Some(Lora { name: f.name.clone(), strength });
                }
            }
        });
        if ui.small_button("\u{21bb}").on_hover_text("Look in ComfyUI's loras folder again").clicked() {
            actions.push(Action::RefreshLoras);
        }
        let mut released = false;
        if let Some(l) = lora.as_mut() {
            let r = ui.add(egui::Slider::new(&mut l.strength, LORA_STRENGTH).step_by(0.05).text("strength")).on_hover_text("1 applies the LoRA as it was trained; less tones it down, 0 turns it off.");
            released = r.drag_stopped() || (r.changed() && !r.dragged());
        }
        // Remembered when another LoRA is picked, and once a strength drag ends.
        let renamed = before.as_ref().map(|b| &b.name) != lora.as_ref().map(|l| &l.name);
        if renamed || released {
            actions.push(Action::EditLoraChanged(id));
        }
    });
    if loras.is_empty() {
        ui.label(RichText::new("No LoRAs in ComfyUI's loras folder. Put .safetensors LoRAs made for Qwen-Image-2.1 there and press \u{21bb}.").color(WEAK).size(12.0));
    }
}

fn edit_card(ui: &mut egui::Ui, item: &mut Item, (comfy, loras): Ai<'_>, actions: &mut Vec<Action>) {
    use upscaler::edit::{Quality as EditQuality, SIZES};
    let id = item.id;
    let busy = matches!(item.status, Status::Working(_));
    let Some(p) = item.pic.as_mut() else { return };
    let e = &mut p.edit;
    theme::card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::strong("Edit with AI", 16.0));
            ui.label(theme::weak("Qwen-Image-2.1"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if comfy.is_ok() {
                    theme::pill_dot(ui, "ComfyUI ready", GOOD);
                } else {
                    theme::pill_dot(ui, "ComfyUI not found", WEAK);
                }
            });
        });
        if let Err(why) = comfy {
            ui.label(RichText::new(why).color(WEAK).size(12.5));
            ui.label(RichText::new("Install Comfy Desktop and its Qwen Image 2.1 edit template's models, or set comfyui in upscaler.toml; then press Edit to check again.").color(WEAK).size(12.0));
        }
        let running = e.running.is_some();
        ui.add_enabled_ui(!running, |ui| {
            ui.add(egui::TextEdit::multiline(&mut e.choices.prompt).hint_text("What to change, e.g. \"make the sky stormy\" or \"remove the car on the left\"").desired_rows(2).desired_width(f32::INFINITY));
            ui.horizontal_wrapped(|ui| {
                let segments: Vec<theme::Segment<EditQuality>> = [EditQuality::Fast, EditQuality::Best]
                    .into_iter()
                    .map(|q| theme::Segment { value: q, label: q.label().into(), enabled: Ok(()), hover: q.blurb().into(), recommended: q == EditQuality::Fast })
                    .collect();
                theme::segmented(ui, &mut e.choices.quality, &segments);
                ui.add_space(6.0);
                let segments: Vec<theme::Segment<u32>> = SIZES
                    .into_iter()
                    .map(|s| theme::Segment {
                        value: s,
                        label: format!("{:.1} MP", f64::from(s) * f64::from(s) / 1e6),
                        enabled: Ok(()),
                        hover: format!("The edit is made at about {s} × {s} pixels, keeping the picture's shape; bigger is slower. Upscale the result afterwards."),
                        recommended: s == 1024,
                    })
                    .collect();
                theme::segmented(ui, &mut e.choices.side, &segments);
            });
            if comfy.is_ok() {
                lora_picker(ui, id, &mut e.choices.lora, loras, actions);
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::weak("Mask"));
                if ui
                    .button("Mask image…")
                    .on_hover_text("Optional grayscale mask (white = edited region, black = keep original pixels 100% unchanged)")
                    .clicked()
                {
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Choose a mask image (white = edit, black = keep original)")
                        .add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS)
                        .add_filter("All files", &["*"]);
                    if let Some(dir) = item.path.parent() {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(path) = dialog.pick_file() {
                        e.choices.mask = Some(path);
                    }
                }
                if let Some(mask) = &e.choices.mask {
                    let name = mask.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| mask.display().to_string());
                    theme::pill(ui, format!("Mask: {name}"), theme::ACCENT_HI).on_hover_text(mask.display().to_string());
                    if ui.small_button("✕").on_hover_text("Remove the mask and edit the whole picture").clicked() {
                        e.choices.mask = None;
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            if let Some((_, progress)) = &e.running {
                if theme::secondary(ui, "Cancel").clicked() {
                    actions.push(Action::CancelEdit(id));
                }
                ui.spinner();
                let eta = progress.eta.map(|t| format!(" · {} left", units::duration(t.as_secs_f64()))).unwrap_or_default();
                ui.label(theme::weak(format!("{}{eta}", progress.stage)));
            } else {
                let ready = !e.choices.prompt.trim().is_empty() && !busy;
                if theme::primary(ui, if e.result.is_some() { "Edit again" } else { "Edit" }, ready).on_hover_text("The first edit starts ComfyUI and loads the model, which takes a little longer.").clicked() {
                    actions.push(Action::Edit(id));
                }
                if e.result.is_some() && ui.add(egui::Button::new("Try another").corner_radius(8)).on_hover_text("The same request with another seed, for a different take").clicked() {
                    e.choices.seed = e.choices.seed.wrapping_add(1);
                    actions.push(Action::Edit(id));
                }
            }
        });
        if let Some(running) = &e.running {
            theme::progress(ui, running.1.fraction, 5.0);
        }
        if let Some(why) = &e.error {
            ui.label(RichText::new(why).color(BAD).size(12.5));
        }
        if let Some(r) = &e.result {
            ui.add_space(6.0);
            let aspect = r.size.0 as f32 / r.size.1.max(1) as f32;
            let label = format!("Edited · {} × {}", r.size.0, r.size.1);
            let pair = compare::Pair { before: r.before.id(), after: r.after.id(), aspect, after_px: r.after.size()[0] as u32, labels: ("Original", &label) };
            compare::show(ui, &mut e.view, &pair, 480.0);
            let lora = r.choices.lora.as_ref().map(|l| format!(" · LoRA {} at {:.2}", std::path::Path::new(&l.name).file_stem().unwrap_or_default().to_string_lossy(), l.strength)).unwrap_or_default();
            let mask = r.choices.mask.as_ref().map(|m| format!(" · mask {}", m.file_name().unwrap_or_default().to_string_lossy())).unwrap_or_default();
            ui.label(RichText::new(format!("\u{201c}{}\u{201d} · {}{lora}{mask}", r.choices.prompt.trim(), r.choices.quality.label())).color(WEAK).size(12.0));
            if let Some(w) = &r.warning {
                ui.label(RichText::new(w).color(WARN).size(12.5));
            }
            ui.horizontal(|ui| {
                if theme::primary(ui, "Keep", true).on_hover_text("Saves it as \"name (edited).png\" next to the original and adds it to the queue, ready to upscale").clicked() {
                    actions.push(Action::KeepEdit(id));
                }
                if theme::secondary(ui, "Discard").clicked() {
                    actions.push(Action::DiscardEdit(id));
                }
            });
        }
    });
}
