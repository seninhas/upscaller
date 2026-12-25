//! The middle of the window: the picture or video that is worked on, or what came out.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use upscaler::options::Area;
use upscaler::studio::Task;
use upscaler::studio::brush::Mask;
use upscaler::studio::gallery::Work;
use upscaler::ui::compare::{self, Pair};
use upscaler::ui::theme::{self, ACCENT, BAD, BORDER, RADIUS, SURFACE, TEXT, WARN, WEAK};
use upscaler::units;

use crate::{App, Ask, CreateKind, Mode, PLAYS_HERE, Painting, Stage, Want, name_of, panels, works};

const CANVAS: Color32 = Color32::from_rgb(10, 11, 13);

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
        if app.stage() != Stage::Source && app.source().is_some() && theme::micro_btn(ui, "◀ ORIGINAL").on_hover_text("Back to what you work on (Esc)").clicked() {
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
    let video = app.mode == Mode::EditVideo;
    if video
        && let Some(s) = app.video.as_mut()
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
    let about = media.as_ref().map(|m| format!("{}×{}{}", m.video.width, m.video.height, m.duration.filter(|_| !m.is_image()).map(|d| format!(" · {}", units::duration(d))).unwrap_or_default())).unwrap_or_default();
    head(ui, app, &name, &about);
    let height = ui.available_height() - if video { 40.0 } else { 4.0 };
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
    // While scrubbing, the frame before stays until the next is there.
    let texture = app.look(&want).or_else(|| app.last_frame.as_ref().filter(|(p, _)| *p == path).map(|(_, t)| t.clone()));
    match texture {
        Some(t) => {
            let overlay = painted(ui, app, size);
            let overlay = if video && app.s.edit_video.follow { followed(ui, app, at, overlay) } else { overlay };
            let area = app.s.edit.area.filter(|_| app.mode == Mode::Edit);
            app.view.brush = app.brush.on.then_some(app.brush.radius);
            if !app.view.marking {
                let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
                app.view.marked = area.map(|a| Rect::from_min_size(Pos2::new(a.x as f32 / w, a.y as f32 / h), Vec2::new(a.w as f32 / w, a.h as f32 / h)));
            }
            let pair = Pair { before: None, after: t.id(), aspect: size.0 as f32 / size.1.max(1) as f32, after_px: t.size()[0] as u32, labels: ("", "ORIGINAL"), overlay };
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

fn scrubber(ui: &mut egui::Ui, app: &mut App, total: f64) {
    ui.horizontal(|ui| {
        let Some(s) = app.video.as_mut() else { return };
        let path = s.path.clone();
        ui.label(theme::mono(units::duration(s.at), 11.0, TEXT));
        ui.spacing_mut().slider_width = (ui.available_width() - 210.0).max(80.0);
        let r = ui.add(egui::Slider::new(&mut s.at, 0.0..=total.max(0.1)).show_value(false));
        if r.drag_stopped() || (r.changed() && !r.dragged()) {
            s.shown_at = s.at;
            s.scrub_until = None;
        } else if r.changed() {
            s.scrub_until = Some(Instant::now() + Duration::from_millis(150));
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
        let at = s.at;
        if theme::micro_btn(ui, "SAVE FRAME").on_hover_text("Keep this frame as a picture, to edit and use under LOOK LIKE").clicked() {
            app.add(vec![upscaler::studio::Request { task: Task::Frame { at }, source: Some(path.clone()), group: None, finish: Default::default(), film: None }], None);
        }
        if theme::micro_btn(ui, "PLAY").on_hover_text("Open in your video player").clicked() {
            upscaler::shell::play(&path);
        }
    });
}

/// Where the painted thing is at this moment. The painting itself only counts on the first frame.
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

/// Takes what the brush did, and gives what is painted as something to lay over the picture.
fn painted(ui: &egui::Ui, app: &mut App, (w, h): (u32, u32)) -> Option<egui::TextureId> {
    let strokes = std::mem::take(&mut app.view.painted);
    let (radius, soft, erase, on) = (app.brush.radius, app.brush.soft, app.brush.erase, app.brush.on);
    let s = app.source_mut()?;
    if on && !strokes.is_empty() {
        let p = s.mask.get_or_insert_with(|| Painting { mask: Mask::new(w, h), shown: None });
        for (at, begins) in strokes {
            if begins || !p.mask.can_undo() { p.mask.begin((at.x, at.y), radius, soft, erase) } else { p.mask.extend((at.x, at.y)) }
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

pub fn work(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>) {
    let title = match w.task.prompt() {
        _ if app.hidden(w) => "Private".to_string(),
        "" => name_of(&w.file),
        p => p.to_string(),
    };
    head(ui, app, &title, &works::about(w));
    let height = ui.available_height() - if w.warning.is_some() { 62.0 } else { 40.0 };
    look_at(ui, app, w, height);
    if let Some(why) = &w.warning {
        ui.add(egui::Label::new(RichText::new(why).color(WARN).size(11.5)).truncate()).on_hover_text(why);
    }
    ui.add_space(4.0);
    works::actions(ui, app, w);
}

/// One work, large: a picture against what it was made from, or a clip going round.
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
            Some(_) if !w.file.is_file() => frame_with(ui, height, "The file isn't there any more.", BAD),
            Some(why) => frame_with(ui, height, why, BAD),
            None => frame_with(ui, height, "Opening…", WEAK),
        }
        return;
    };
    let before = match (&w.task, &w.source) {
        // An edit keeps the shape of its original, so they can lie on each other.
        (Task::Edit(_), Some(s)) if s.is_file() => app.look(&Want::Sized(s.clone(), (w.width, w.height))),
        _ => None,
    };
    let pair = Pair { before: before.as_ref().map(egui::TextureHandle::id), after: after.id(), aspect, after_px: after.size()[0] as u32, labels: ("BEFORE", if before.is_some() { "AFTER" } else { "RESULT" }), overlay: None };
    app.view.brush = None;
    app.view.marking = false;
    app.view.marked = None;
    compare::show(ui, &mut app.view, &pair, height);
}

/// A private work as nothing but its colours.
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

/// Whether two pictures can lie on each other.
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
        let height = ui.available_height() - 40.0;
        let (first, second) = (app.look(&Want::Sized(a.file.clone(), (b.width, b.height))), app.look(&Want::Full(b.file.clone(), 0)));
        match (first, second) {
            (Some(x), Some(y)) => {
                let (la, lb) = (works::short_title(a), works::short_title(b));
                let pair = Pair { before: Some(x.id()), after: y.id(), aspect: b.width as f32 / b.height.max(1) as f32, after_px: y.size()[0] as u32, labels: (&la, &lb), overlay: None };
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
    let area = Vec2::new(ui.available_width(), ui.available_height() - 40.0);
    let aspect = all.first().map_or(1.0, |w| w.width as f32 / w.height.max(1) as f32);
    let n = all.len().max(1);
    // As many next to each other as makes them largest.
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
        let r = child.allocate_rect(rect, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Click to choose, double-click to open");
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
        if ui.add_enabled(some, theme::micro_button("KEEP ONLY THE CHOSEN")).on_disabled_hover_text("Click the ones you like first").on_hover_text("Moves the others to the Recycle Bin").clicked() {
            app.ask = Some(Ask::Delete(all.iter().filter(|w| !app.chosen.contains(&w.id)).map(|w| w.id.clone()).collect()));
        }
        ui.label(theme::weak("All of them are in your gallery already.").size(11.5));
    });
}

/// How large one of `n` pictures gets in `columns`.
fn cell(area: Vec2, columns: usize, n: usize, aspect: f32) -> f32 {
    let rows = n.div_ceil(columns);
    (area.x / columns as f32).min(area.y / rows as f32 * aspect)
}

fn welcome(ui: &mut egui::Ui, app: &mut App) {
    let (title, text) = match (app.mode, app.create_kind) {
        (Mode::Edit, _) => ("Open a picture to change", "Drop it here, or pick one of your works below. The original is never changed."),
        (Mode::Animate, _) => ("Open a picture to bring to life", "Drop it here, or pick one of your works below."),
        (Mode::EditVideo, _) => ("Open a video to change", "Drop it here. You change 1 to 5 seconds at a time and can put them back into the video."),
        (Mode::Create, CreateKind::Storyboard) => ("Build a storyboard on the right", "Chain up to 8 shots seamlessly on Wan 2.2, or click EXTEND on any clip below to continue where it left off."),
        (Mode::Create | Mode::Film | Mode::Gallery, _) => ("Describe it on the right", "A picture takes seconds, a clip a minute or two. Everything runs on this PC, and what you make shows up here and below."),
    };
    ui.add_space((ui.available_height() * 0.3).max(20.0));
    ui.vertical_centered(|ui| {
        ui.set_max_width(520.0);
        egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::same(28)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::strong(title, 18.0));
            ui.add_space(6.0);
            ui.label(theme::weak(text));
            if app.mode != Mode::Create {
                ui.add_space(12.0);
                if theme::primary(ui, "Open…", true).clicked() {
                    panels::pick_source(app);
                }
            }
        });
    });
}
