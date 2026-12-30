//! Primary Target Stage, `@1..@9` Reference Tray, non-destructive lineage breadcrumbs,
//! before/after hold-to-compare, and side-by-side take viewer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use upscaler::edit;
use upscaler::ingest::IngestSource;
use upscaler::options::Area;
use upscaler::studio::Task;
use upscaler::studio::brush::Mask;
use upscaler::studio::gallery::Work;
use upscaler::ui::compare::{self, Pair};
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, ACCENT_SOFT, BAD, BORDER, CANVAS, RADIUS, RAISED, SURFACE, TEXT, WARN, WEAK};
use upscaler::{units, video_edit};

use crate::{App, Ask, BRUSH_RADIUS_MAX, BRUSH_RADIUS_MIN, IngestDest, PLAYS_HERE, Painting, STUDIO_IMAGE_EXTENSIONS, Stage, StudioIntent, TargetKind, Want, name_of, panels, works};

/// Always-reachable `@1..@9` Reference Tray in `STUDIO`.
pub fn ref_tray(ui: &mut egui::Ui, app: &mut App) {
    let has_refs = !app.refs.is_empty();
    let height = if has_refs { 84.0 } else { 36.0 };
    let frame = theme::panel_frame(SURFACE).inner_margin(Margin::symmetric(12, 6));
    egui::Panel::bottom("ref-tray").frame(frame).exact_size(height).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::mono(format!("REFS [{}/{}]", app.refs.len(), edit::MAX_REFS), 10.5, TEXT));
            let can_add = app.refs.len() < edit::MAX_REFS;
            if ui
                .add_enabled(can_add, theme::micro_button("+ ADD REF"))
                .on_hover_text("Add reference images (@1..@9) for multi-reference generation or editing")
                .clicked()
            {
                let more = rfd::FileDialog::new()
                    .set_title("Add reference images")
                    .add_filter("Images (incl. HEIC/JXR)", STUDIO_IMAGE_EXTENSIONS)
                    .add_filter("All files", &["*"])
                    .pick_files()
                    .unwrap_or_default();
                let room = edit::MAX_REFS.saturating_sub(app.refs.len());
                for p in more.into_iter().take(room) {
                    app.ingest(IngestSource::File(p), IngestDest::Ref);
                }
            }
            if ui
                .add_enabled(can_add, theme::micro_button("+ PASTE / URL"))
                .on_hover_text("Paste an image URL or clipboard bitmap into the Reference Tray")
                .clicked()
            {
                app.url_dest = IngestDest::Ref;
                app.url_input_open = true;
            }
            if has_refs {
                let swap_lbl = if app.target_kind() == Some(TargetKind::Image) {
                    "⇄ SWAP @1 WITH STAGE"
                } else {
                    "↑ PROMOTE @1 TO STAGE"
                };
                if theme::micro_btn(ui, swap_lbl)
                    .on_hover_text("Swap @1 with the Primary Target Stage image, or promote @1 onto Stage")
                    .clicked()
                {
                    app.swap_ref1_with_stage();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(theme::mono("Cite refs in prompt as @1, @2…", 10.5, WEAK));
                });
            } else {
                ui.label(theme::weak("Attach up to 9 reference images to cite as @1, @2… in your prompt.").size(11.0));
            }
        });

        if has_refs {
            ui.add_space(4.0);
            let mut remove_idx: Option<usize> = None;
            let mut promote_idx: Option<usize> = None;
            let refs = app.refs.clone();
            egui::ScrollArea::horizontal().id_salt("ref-tray-scroll").auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for (idx, path) in refs.iter().enumerate() {
                        egui::Frame::new()
                            .fill(RAISED)
                            .stroke(Stroke::new(1.0, if idx == 0 { ACCENT } else { BORDER }))
                            .corner_radius(RADIUS)
                            .inner_margin(Margin::same(3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let (rect, r) = ui.allocate_exact_size(Vec2::splat(38.0), Sense::click());
                                    let painter = ui.painter_at(rect);
                                    painter.rect_filled(rect, RADIUS, CANVAS);
                                    if let Some(t) = app.look(&Want::Thumb(path.clone())) {
                                        let [tw, th] = t.size();
                                        painter.image(t.id(), rect, works::cover_uv((tw as u32, th as u32), rect), Color32::WHITE);
                                    }
                                    works::badge(&painter, rect.left_top() + Vec2::splat(2.0), &format!("@{}", idx + 1), idx == 0);
                                    if r.on_hover_text(format!("@{}: {}\nDouble-click to load onto Stage", idx + 1, path.display()))
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .double_clicked()
                                    {
                                        promote_idx = Some(idx);
                                    }
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.add(egui::Label::new(theme::mono(name_of(path), 10.0, TEXT)).truncate());
                                        if theme::micro_btn(ui, "×").on_hover_text("Remove reference").clicked() {
                                            remove_idx = Some(idx);
                                        }
                                    });
                                });
                            });
                    }
                });
            });
            if let Some(i) = remove_idx {
                app.refs.remove(i);
            } else if let Some(i) = promote_idx {
                if i == 0 {
                    app.swap_ref1_with_stage();
                } else if i < app.refs.len() {
                    let chosen = app.refs.remove(i);
                    app.work_on_with(chosen, TargetKind::Image, StudioIntent::EditImage);
                }
            }
        }
    });
}

pub fn show(ui: &mut egui::Ui, app: &mut App) {
    egui::CentralPanel::default_margins().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(12))).show(ui, |ui| match app.stage() {
        Stage::Source => source(ui, app),
        Stage::Work(id) => match app.work(&id).cloned() {
            Some(w) => work(ui, app, &w),
            None => source(ui, app),
        },
        Stage::Side(ids) => {
            let all: Vec<Arc<Work>> = ids.iter().filter_map(|id| app.work(id).cloned()).collect();
            if all.is_empty() {
                source(ui, app);
            } else {
                side(ui, app, &all);
            }
        }
    });
}

fn head(ui: &mut egui::Ui, app: &mut App, title: &str, about: &str) {
    ui.horizontal(|ui| {
        if app.stage() != Stage::Source && app.source().is_some() && theme::micro_btn(ui, "◀ TARGET").on_hover_text("Back to active Stage target (Esc)").clicked() {
            app.set_stage(Stage::Source);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(theme::mono(about, 11.0, WEAK));
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| ui.add(egui::Label::new(theme::strong(title, 14.0)).truncate()));
        });
    });
    ui.add_space(4.0);
}

pub fn frame_with(ui: &mut egui::Ui, height: f32, text: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    ui.painter().rect_filled(rect, RADIUS, CANVAS);
    ui.painter().rect_stroke(rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
    let galley = ui.painter().layout(text.to_string(), egui::FontId::proportional(13.0), color, rect.width() - 40.0);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
}

fn source(ui: &mut egui::Ui, app: &mut App) {
    let video = app.target_kind() == Some(TargetKind::Video);
    if video
        && let Some(s) = app.source_mut()
        && let Some(until) = s.scrub_until
    {
        let now = Instant::now();
        if now >= until {
            s.shown_at = s.at;
            s.scrub_until = None;
        } else {
            ui.ctx().request_repaint_after(until.saturating_duration_since(now));
        }
    }
    let Some(s) = app.source() else {
        welcome(ui, app);
        return;
    };
    let (path, name, media, error, at, shown_at) = (s.path.clone(), s.name(), s.media.clone(), s.error.clone(), s.at, s.shown_at);
    let about = media
        .as_ref()
        .map(|m| format!("{}×{}{}", m.video.width, m.video.height, m.duration.filter(|_| !m.is_image()).map(|d| format!(" · {}", units::duration(d))).unwrap_or_default()))
        .unwrap_or_default();

    // Stage target header with direct canvas tools (Mask Brush, Box Fill, Clear Target).
    let ready_media = media.is_some();
    let narrow_head = ui.available_width() < 560.0;
    let draw_stage_tools = |ui: &mut egui::Ui, app: &mut App, rtl: bool| {
        let show_clear = |ui: &mut egui::Ui, app: &mut App| {
            if theme::micro_btn(ui, "× CLEAR TARGET").on_hover_text("Clear Stage back to From Scratch").clicked() {
                app.clear_target();
            }
        };
        let show_box = |ui: &mut egui::Ui, app: &mut App| {
            if !video {
                let box_lbl = if app.view.marking { "DRAWING BOX…" } else { "BOX FILL" };
                if ui.add_enabled(ready_media, theme::micro_button(box_lbl)).on_hover_text("Draw a box to fill from surroundings").clicked() {
                    app.set_intent(StudioIntent::EditImage);
                    app.view.marking = !app.view.marking;
                    app.brush.on = false;
                    if let Some(src) = app.source_mut() {
                        src.mask = None;
                    }
                    app.s.edit.mask = None;
                }
            }
        };
        let show_brush = |ui: &mut egui::Ui, app: &mut App| {
            if !video {
                let brush_lbl = if app.brush.on { "DONE BRUSH" } else { "MASK BRUSH" };
                if ui.add_enabled(ready_media, theme::micro_button(brush_lbl)).on_hover_text("Paint an edit mask directly on the Stage (B)").clicked() {
                    app.set_intent(StudioIntent::EditImage);
                    app.brush.on = !app.brush.on;
                    app.view.marking = false;
                    app.s.edit.area = None;
                }
            } else if app.intent == StudioIntent::EditVideo {
                let brush_lbl = if app.brush.on { "DONE BRUSH" } else { "MASK BRUSH" };
                if ui.add_enabled(ready_media, theme::micro_button(brush_lbl)).on_hover_text("Paint on Frame 0 to edit or track with SAM 3.1 (B)").clicked() {
                    app.brush.on = !app.brush.on;
                    app.view.marking = false;
                }
            }
        };
        if rtl {
            show_clear(ui, app);
            show_box(ui, app);
            show_brush(ui, app);
        } else {
            show_brush(ui, app);
            show_box(ui, app);
            show_clear(ui, app);
        }
    };

    if narrow_head {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !about.is_empty() {
                    ui.label(theme::mono(&about, 10.5, WEAK));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(theme::strong(&name, 13.5)).truncate()).on_hover_text(path.display().to_string());
                });
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            draw_stage_tools(ui, app, false);
        });
    } else {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                draw_stage_tools(ui, app, true);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(theme::strong(&name, 14.0)).truncate()).on_hover_text(path.display().to_string());
                    if !about.is_empty() {
                        ui.label(theme::mono(&about, 11.0, WEAK));
                    }
                });
            });
        });
    }
    ui.add_space(4.0);

    // Target might have been cleared above.
    if app.target.is_none() {
        return;
    }

    // Docked Brush Mini-Bar right below the Stage header whenever Brush mode is active.
    if app.brush.on {
        brush_mini_bar(ui, app);
        ui.add_space(4.0);
    }

    let scrubber_reserve = if !video {
        4.0
    } else if ui.available_width() < 460.0 {
        66.0
    } else {
        40.0
    };
    let height = (ui.available_height() - scrubber_reserve).max(120.0);
    if let Some(why) = error {
        frame_with(ui, height, &why, BAD);
        return;
    }
    let Some(media) = media else {
        frame_with(ui, height, "Opening…", WEAK);
        return;
    };
    let size = (media.video.width, media.video.height);
    let want = Want::Full(path.clone(), if video { (shown_at * 10.0).round() as u64 * 100 } else { 0 });
    let texture = app.look(&want).or_else(|| app.last_frame.as_ref().filter(|(p, _)| *p == path).map(|(_, t)| t.clone()));
    match texture {
        Some(t) => {
            let overlay = painted(ui, app, size);
            let overlay = if video && app.s.edit_video.follow { followed(ui, app, at, overlay) } else { overlay };
            let area = app.s.edit.area.filter(|_| app.intent == StudioIntent::EditImage);
            app.view.brush = app.brush.on.then_some(app.brush.radius);
            if !app.view.marking {
                let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
                app.view.marked = area.map(|a| Rect::from_min_size(Pos2::new(a.x as f32 / w, a.y as f32 / h), Vec2::new(a.w as f32 / w, a.h as f32 / h)));
            }
            let pair = Pair {
                before: None,
                after: t.id(),
                aspect: size.0 as f32 / size.1.max(1) as f32,
                after_px: t.size()[0] as u32,
                labels: ("", "ORIGINAL"),
                overlay,
            };
            if compare::show(ui, &mut app.view, &pair, height)
                && let Some(m) = app.view.marked
            {
                app.s.edit.area = Area::between(m.min.into(), m.max.into(), size);
            }
        }
        None => match app.look_failed(&want) {
            Some(why) => frame_with(ui, height, why, BAD),
            None => frame_with(ui, height, "Opening…", WEAK),
        },
    }
    if video {
        scrubber(ui, app, media.duration.unwrap_or(0.0));
    }
}

fn brush_mini_bar(ui: &mut egui::Ui, app: &mut App) {
    let can_undo = app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| p.mask.can_undo());
    let can_redo = app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| p.mask.can_redo());
    let mut do_undo = false;
    let mut do_redo = false;
    let mut do_clear = false;
    let mut do_done = false;
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, ACCENT))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.label(theme::mono("SIZE", 10.0, WEAK));
                ui.scope(|ui| {
                    ui.spacing_mut().slider_width = 72.0;
                    ui.add(egui::Slider::new(&mut app.brush.radius, BRUSH_RADIUS_MIN..=BRUSH_RADIUS_MAX).logarithmic(true).show_value(false))
                        .on_hover_text("Brush radius ([ / ])");
                });
                ui.label(theme::mono("SOFT", 10.0, WEAK));
                ui.scope(|ui| {
                    ui.spacing_mut().slider_width = 52.0;
                    ui.add(egui::Slider::new(&mut app.brush.soft, 0.0..=1.0).show_value(false))
                        .on_hover_text("Feather softness");
                });
                if theme::chip(ui, "ERASE", app.brush.erase, ACCENT)
                    .on_hover_text("Erase painted mask strokes")
                    .clicked()
                {
                    app.brush.erase = !app.brush.erase;
                }
                if ui.add_enabled(can_undo, theme::micro_button("UNDO")).on_hover_text("Undo stroke (Ctrl+Z)").clicked() {
                    do_undo = true;
                }
                if ui.add_enabled(can_redo, theme::micro_button("REDO")).on_hover_text("Redo stroke (Ctrl+Y / Ctrl+Shift+Z)").clicked() {
                    do_redo = true;
                }
                if ui.add_enabled(can_undo, theme::micro_button("CLEAR")).on_hover_text("Clear painted mask").clicked() {
                    do_clear = true;
                }
                if theme::micro_primary(ui, "DONE", true).on_hover_text("Exit Mask Brush (B / Esc)").clicked() {
                    do_done = true;
                }
            });
        });
    if do_undo {
        app.brush_undo();
    } else if do_redo {
        app.brush_redo();
    } else if do_clear
        && let Some(p) = app.source_mut().and_then(|s| s.mask.as_mut())
    {
        p.mask.clear();
        p.shown = None;
    } else if do_done {
        app.brush.on = false;
    }
}

fn scrubber(ui: &mut egui::Ui, app: &mut App, total: f64) {
    let mut extract = false;
    let mut set_start = None;
    let mut play_path: Option<std::path::PathBuf> = None;
    let narrow = ui.available_width() < 460.0;
    let is_edit_video = app.intent == StudioIntent::EditVideo;
    let (win_start, win_len) = video_edit::clip_window(app.s.edit_video.start, app.s.edit_video.duration, (total > 0.0).then_some(total));
    let mut current_at = 0.0;
    let mut source_path = None;

    let draw_slider = |ui: &mut egui::Ui, app: &mut App, slider_w: f32| -> Option<(f64, std::path::PathBuf)> {
        let s = app.source_mut()?;
        let path = s.path.clone();
        ui.label(theme::mono(units::duration(s.at), 11.0, TEXT));
        ui.spacing_mut().slider_width = slider_w;
        let r = ui.add(egui::Slider::new(&mut s.at, 0.0..=total.max(0.1)).show_value(false));
        if r.drag_stopped() || (r.changed() && !r.dragged()) {
            s.shown_at = s.at;
            s.scrub_until = None;
        } else if r.changed() {
            s.scrub_until = Some(Instant::now() + Duration::from_millis(150));
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
        if total > 0.0 && is_edit_video {
            let sr = r.rect;
            let x0 = sr.left() + ((win_start / total).clamp(0.0, 1.0) as f32) * sr.width();
            let x1 = sr.left() + (((win_start + win_len) / total).clamp(0.0, 1.0) as f32) * sr.width();
            ui.painter().rect_filled(Rect::from_min_max(Pos2::new(x0, sr.bottom() - 4.0), Pos2::new(x1.max(x0 + 3.0), sr.bottom())), 1.0, ACCENT);
        }
        Some((s.at, path))
    };

    if narrow {
        ui.horizontal(|ui| {
            let slider_w = (ui.available_width() - 56.0).max(80.0);
            if let Some((at, path)) = draw_slider(ui, app, slider_w) {
                current_at = at;
                source_path = Some(path);
            }
        });
        if let Some(path) = source_path {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                if is_edit_video
                    && theme::micro_btn(ui, "SET IN").on_hover_text("Start <= 5.0 s edit window at the current frame").clicked()
                {
                    set_start = Some(current_at);
                }
                if theme::micro_btn(ui, "EXTRACT FRAME")
                    .on_hover_text("Extract current scrubbed frame and promote it straight onto Stage as an Image")
                    .clicked()
                {
                    extract = true;
                }
                if theme::micro_btn(ui, "PLAY").on_hover_text("Open in your video player").clicked() {
                    play_path = Some(path);
                }
            });
        }
    } else {
        ui.horizontal(|ui| {
            let reserve = if is_edit_video { 285.0 } else { 225.0 };
            let slider_w = (ui.available_width() - reserve).max(80.0);
            if let Some((at, path)) = draw_slider(ui, app, slider_w) {
                if is_edit_video
                    && theme::micro_btn(ui, "SET IN").on_hover_text("Start <= 5.0 s edit window at the current frame").clicked()
                {
                    set_start = Some(at);
                }
                if theme::micro_btn(ui, "EXTRACT FRAME")
                    .on_hover_text("Extract current scrubbed frame and promote it straight onto Stage as an Image")
                    .clicked()
                {
                    extract = true;
                }
                if theme::micro_btn(ui, "PLAY").on_hover_text("Open in your video player").clicked() {
                    play_path = Some(path);
                }
            }
        });
    }
    if let Some(path) = play_path {
        upscaler::shell::play(&path);
    }
    if let Some(at) = set_start {
        let last = if total > 0.0 { (total - video_edit::MIN_CLIP_SECONDS).max(0.0) } else { 3600.0 };
        app.s.edit_video.start = at.min(last);
    }
    if extract {
        app.extract_current_frame();
    }
}

/// Overlay for SAM 3.1 tracked video mask at the scrubbed timestamp.
fn followed(ui: &egui::Ui, app: &mut App, at: f64, painting: Option<egui::TextureId>) -> Option<egui::TextureId> {
    let into = at - app.s.edit_video.start;
    let on_first = into.abs() < 0.05;
    let Some(f) = app.found_now().filter(|_| into > -0.05) else { return painting.filter(|_| on_first) };
    let n = (into.max(0.0) * 100.0).round() as u64;
    if f.shown.as_ref().is_none_or(|(of, _)| *of != n) {
        let pixels = f.place.at(into)?.iter().map(|&a| Color32::from_rgba_unmultiplied(239, 68, 68, (u16::from(a) * 3 / 5) as u8)).collect();
        let image = egui::ColorImage::new([f.place.width as usize, f.place.height as usize], pixels);
        f.shown = Some((n, ui.ctx().load_texture("followed", image, egui::TextureOptions::LINEAR)));
    }
    f.shown.as_ref().map(|(_, t)| t.id())
}

/// Consumes brush strokes from `compare::View` and updates the mask overlay texture.
fn painted(ui: &egui::Ui, app: &mut App, (w, h): (u32, u32)) -> Option<egui::TextureId> {
    let strokes = std::mem::take(&mut app.view.painted);
    let (radius, soft, erase, on) = (app.brush.radius, app.brush.soft, app.brush.erase, app.brush.on);
    let s = app.source_mut()?;
    if on && !strokes.is_empty() {
        let p = s.mask.get_or_insert_with(|| Painting { mask: Mask::new(w, h), shown: None });
        for (at, begins) in strokes {
            if begins || !p.mask.can_undo() {
                p.mask.begin((at.x, at.y), radius, soft, erase);
            } else {
                p.mask.extend((at.x, at.y));
            }
        }
        p.shown = None;
    }
    let p = s.mask.as_mut()?;
    if p.shown.is_none() {
        let pixels = p.mask.amount.iter().map(|&a| Color32::from_rgba_unmultiplied(239, 68, 68, (u16::from(a) * 3 / 5) as u8)).collect();
        let image = egui::ColorImage::new([p.mask.width as usize, p.mask.height as usize], pixels);
        p.shown = Some(ui.ctx().load_texture("painted", image, egui::TextureOptions::LINEAR));
    }
    p.shown.as_ref().map(egui::TextureHandle::id)
}

/// Non-destructive lineage ancestor breadcrumbs (`Source -> Edit 1 -> Edit 2 -> Current`).
fn lineage_breadcrumbs(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>) -> bool {
    let (root_source, chain) = app.lineage_chain(&w.id);
    if root_source.is_none() && chain.len() <= 1 {
        return false;
    }
    let mut jump_work: Option<String> = None;
    let mut load_source: Option<std::path::PathBuf> = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(theme::mono("LINEAGE", 10.0, WEAK));
        if let Some(src) = &root_source {
            if theme::micro_btn(ui, &format!("SOURCE: {}", name_of(src)))
                .on_hover_text(format!("Load original source {}\n{}", src.display(), "Click to jump back to the original file"))
                .clicked()
            {
                load_source = Some(src.clone());
            }
            ui.label(theme::mono("→", 10.0, WEAK));
        }
        let total = chain.len();
        for (idx, step) in chain.iter().enumerate() {
            let is_current = idx + 1 == total;
            let lbl = if is_current {
                "CURRENT".to_string()
            } else {
                format!("{} {}", step.task.label().to_uppercase(), idx + 1)
            };
            let btn = egui::Button::new(theme::mono(lbl, 10.0, if is_current { Color32::WHITE } else { TEXT }))
                .fill(if is_current { ACCENT_SOFT } else { RAISED })
                .stroke(Stroke::new(1.0, if is_current { ACCENT } else { BORDER }))
                .corner_radius(RADIUS)
                .min_size(Vec2::new(0.0, 20.0));
            if ui
                .add(btn)
                .on_hover_text(if is_current { "Currently displayed step".to_string() } else { format!("Inspect step: {}", works::short_title(step)) })
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
                && !is_current
            {
                jump_work = Some(step.id.clone());
            }
            if !is_current {
                ui.label(theme::mono("→", 10.0, WEAK));
            }
        }
    });
    if let Some(id) = jump_work {
        app.set_stage(Stage::Work(id));
    } else if let Some(src) = load_source {
        app.work_on(src);
    }
    true
}

pub fn work(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>) {
    let title = match w.task.prompt() {
        _ if app.hidden(w) => "Private".to_string(),
        "" => name_of(&w.file),
        p => p.to_string(),
    };
    let has_original = !w.is_clip() && !app.hidden(w) && original_source_of(app, w).is_some();
    let about = if has_original {
        format!("{} · HOLD SPACE / RMB FOR ORIGINAL", works::about(w))
    } else {
        works::about(w)
    };
    head(ui, app, &title, &about);
    let has_crumbs = !app.hidden(w) && lineage_breadcrumbs(ui, app, w);
    if has_crumbs {
        ui.add_space(4.0);
    }
    let reserve = 42.0 + if w.warning.is_some() { 22.0 } else { 0.0 };
    let height = (ui.available_height() - reserve).max(120.0);
    look_at(ui, app, w, height);
    if let Some(why) = &w.warning {
        ui.add(egui::Label::new(RichText::new(why).color(WARN).size(11.5)).truncate()).on_hover_text(why);
    }
    ui.add_space(4.0);
    works::actions(ui, app, w);
}

/// Finds the original source image (either `w.source` or its first parent work's file).
fn original_source_of(app: &App, w: &Work) -> Option<std::path::PathBuf> {
    if let Some(s) = w.source.as_ref().filter(|p| p.is_file() && crate::is_picture(p)) {
        return Some(s.clone());
    }
    w.parents
        .first()
        .and_then(|pid| app.work(pid))
        .filter(|p| !p.is_clip() && p.file.is_file())
        .map(|p| p.file.clone())
}

/// Displays one work full-size, supporting Hold-Spacebar / Hold-RMB 1:1 original flash.
pub fn look_at(ui: &mut egui::Ui, app: &mut App, w: &Work, height: f32) {
    if app.hidden(w) {
        if covered(ui, app, w, Vec2::new(ui.available_width(), height)).clicked() {
            app.revealed.insert(w.id.clone());
        }
        return;
    }
    let aspect = w.width as f32 / w.height.max(1) as f32;
    let want = match w.seconds {
        Some(s) if s <= PLAYS_HERE => Want::Clip(w.file.clone()),
        _ => Want::Full(w.file.clone(), 0),
    };
    let texture = match (&want, w.seconds) {
        (Want::Clip(_), Some(s)) => {
            let now = ui.input(|i| i.time);
            app.play(&want, s, now)
        }
        _ => app.look(&want),
    };
    let Some(after) = texture else {
        match app.look_failed(&want) {
            Some(_) if !w.file.is_file() => frame_with(ui, height, "The file is no longer on disk.", BAD),
            Some(why) => frame_with(ui, height, why, BAD),
            None => frame_with(ui, height, "Opening…", WEAK),
        }
        return;
    };

    let orig_path = (!w.is_clip()).then(|| original_source_of(app, w)).flatten();
    let orig_tex = orig_path.as_ref().and_then(|s| app.look(&Want::Sized(s.clone(), (w.width, w.height))));

    // Before/After Hold-to-Compare: holding Spacebar (unfocused) or Right Mouse Button flashes original 1:1.
    let space_held = ui.ctx().memory(|m| m.focused().is_none()) && ui.input(|i| i.key_down(egui::Key::Space));
    let rmb_held = ui.input(|i| i.pointer.secondary_down()) && ui.rect_contains_pointer(ui.available_rect_before_wrap());
    let flash_original = (space_held || rmb_held) && orig_tex.is_some();

    app.view.brush = None;
    app.view.marking = false;
    app.view.marked = None;

    if flash_original && let Some(orig) = orig_tex.as_ref() {
        let pair = Pair {
            before: None,
            after: orig.id(),
            aspect,
            after_px: orig.size()[0] as u32,
            labels: ("", "ORIGINAL"),
            overlay: None,
        };
        compare::show(ui, &mut app.view, &pair, height);
        return;
    }

    let before = match (&w.task, &orig_tex) {
        (Task::Edit(_), Some(t)) => Some(t.id()),
        _ => None,
    };
    let pair = Pair {
        before,
        after: after.id(),
        aspect,
        after_px: after.size()[0] as u32,
        labels: ("BEFORE", if before.is_some() { "AFTER" } else { "RESULT" }),
        overlay: None,
    };
    compare::show(ui, &mut app.view, &pair, height);
}

/// Blurred cover for a private work until clicked.
fn covered(ui: &mut egui::Ui, app: &mut App, w: &Work, size: Vec2) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, RADIUS, CANVAS);
    if let Some(t) = app.look(&Want::Blur(w.file.clone())) {
        painter.image(t.id(), works::fit(rect, w), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::from_gray(140));
    }
    painter.rect_stroke(rect, RADIUS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, "PRIVATE · CLICK TO SHOW", egui::FontId::monospace(12.0), Color32::WHITE);
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn same_shape(a: &Work, b: &Work) -> bool {
    let ratio = |w: &Work| w.width as f32 / w.height.max(1) as f32;
    !a.is_clip() && !b.is_clip() && (ratio(a) / ratio(b) - 1.0).abs() < 0.02
}

fn side(ui: &mut egui::Ui, app: &mut App, all: &[Arc<Work>]) {
    if let [a, b] = all
        && (a.group.is_none() || a.group != b.group)
        && same_shape(a, b)
        && !app.hidden(a)
        && !app.hidden(b)
    {
        head(ui, app, "Compare", "DRAG THE LINE");
        let height = (ui.available_height() - 40.0).max(120.0);
        let (first, second) = (app.look(&Want::Sized(a.file.clone(), (b.width, b.height))), app.look(&Want::Full(b.file.clone(), 0)));
        match (first, second) {
            (Some(x), Some(y)) => {
                let (la, lb) = (works::short_title(a), works::short_title(b));
                let pair = Pair {
                    before: Some(x.id()),
                    after: y.id(),
                    aspect: b.width as f32 / b.height.max(1) as f32,
                    after_px: y.size()[0] as u32,
                    labels: (&la, &lb),
                    overlay: None,
                };
                app.view.brush = None;
                compare::show(ui, &mut app.view, &pair, height);
            }
            _ => frame_with(ui, height, "Opening…", WEAK),
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            for (w, text) in [(a, "OPEN LEFT"), (b, "OPEN RIGHT")] {
                if theme::micro_btn(ui, text).clicked() {
                    app.set_stage(Stage::Work(w.id.clone()));
                }
            }
        });
        return;
    }
    head(ui, app, all.first().filter(|w| !app.hidden(w)).map_or("Side by side", |w| w.task.prompt()), &format!("{} VERSIONS", all.len()));
    let area = Vec2::new(ui.available_width(), (ui.available_height() - 40.0).max(120.0));
    let aspect = all.first().map_or(1.0, |w| w.width as f32 / w.height.max(1) as f32);
    let n = all.len().max(1);
    let columns = (1..=n).max_by(|&a, &b| cell(area, a, n, aspect).total_cmp(&cell(area, b, n, aspect))).unwrap_or(1);
    let rows = n.div_ceil(columns);
    let gap = 8.0;
    let each = Vec2::new((area.x - gap * (columns - 1) as f32) / columns as f32, (area.y - gap * (rows - 1) as f32) / rows as f32);
    let (whole, _) = ui.allocate_exact_size(area, Sense::hover());
    let now = ui.input(|i| i.time);
    for (n, w) in all.iter().enumerate() {
        let at = whole.min + Vec2::new((n % columns) as f32 * (each.x + gap), (n / columns) as f32 * (each.y + gap));
        let rect = Rect::from_min_size(at, each);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).id_salt(&w.id));
        if app.hidden(w) {
            if covered(&mut child, app, w, each).clicked() {
                app.revealed.insert(w.id.clone());
            }
            continue;
        }
        let r = child
            .allocate_rect(rect, Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Click to choose, double-click to open");
        let painter = child.painter_at(rect);
        painter.rect_filled(rect, RADIUS, CANVAS);
        let texture = match w.seconds {
            Some(s) if s <= PLAYS_HERE => app.play(&Want::Clip(w.file.clone()), s, now),
            _ => app.look(&Want::Full(w.file.clone(), 0)),
        };
        if let Some(t) = texture {
            painter.image(t.id(), works::fit(rect, w), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
        let on = app.chosen.contains(&w.id);
        painter.rect_stroke(rect, RADIUS, if on { Stroke::new(3.0, ACCENT) } else { Stroke::new(1.0, BORDER) }, egui::StrokeKind::Inside);
        works::badge(&painter, rect.left_top() + Vec2::splat(8.0), &if on { "CHOSEN".to_string() } else { w.task.seed().map(|s| format!("SEED {s}")).unwrap_or_default() }, on);
        if r.double_clicked() {
            app.set_stage(Stage::Work(w.id.clone()));
        } else if r.clicked() && !app.chosen.remove(&w.id) {
            app.chosen.insert(w.id.clone());
        }
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let some = !app.chosen.is_empty() && app.chosen.len() < all.len();
        if ui
            .add_enabled(some, theme::micro_button("KEEP ONLY THE CHOSEN"))
            .on_disabled_hover_text("Click the takes you want to keep first")
            .on_hover_text("Moves the others to the Recycle Bin")
            .clicked()
        {
            app.ask = Some(Ask::Delete(all.iter().filter(|w| !app.chosen.contains(&w.id)).map(|w| w.id.clone()).collect()));
        }
        ui.label(theme::weak("All takes are saved in your Gallery automatically.").size(11.5));
    });
}

fn cell(area: Vec2, columns: usize, n: usize, aspect: f32) -> f32 {
    let rows = n.div_ceil(columns);
    (area.x / columns as f32).min(area.y / rows as f32 * aspect)
}

/// Empty Primary Target Stage drop zone.
fn welcome(ui: &mut egui::Ui, app: &mut App) {
    let (title, hint) = match app.intent {
        StudioIntent::Storyboard => (
            "Build a multi-shot storyboard",
            "Chain up to 8 shots on the right — or drop / Ctrl+V a clip, image, HEIC/JXR, or URL here.",
        ),
        _ => (
            "Primary Target Stage",
            "Drop or Ctrl+V an image, video, HEIC/JXR, or URL — or type on the right to create from scratch.",
        ),
    };
    ui.add_space((ui.available_height() * 0.26).max(20.0));
    ui.vertical_centered(|ui| {
        ui.set_max_width(540.0);
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(RADIUS)
            .inner_margin(Margin::same(28))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::mono("STUDIO STAGE · EMPTY", 10.5, ACCENT_HI));
                ui.add_space(4.0);
                ui.label(theme::strong(title, 18.0));
                ui.add_space(6.0);
                ui.label(theme::weak(hint));
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, "Open File…", true).on_hover_text("Ctrl+O · Accepts PNG, JPG, WebP, HEIC, JXR, MP4, MOV, MKV…").clicked() {
                        panels::pick_source(app);
                    }
                    if theme::secondary(ui, "+ Paste / URL").on_hover_text("Paste a web link, file path, or clipboard bitmap (Ctrl+V)").clicked() {
                        app.url_dest = IngestDest::Stage;
                        app.url_input_open = true;
                    }
                });
            });
    });
}
