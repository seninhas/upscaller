//! Recent works strip, Gallery provenance browser, and 1-click actions.

use std::sync::Arc;

use eframe::egui::{self, Color32, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use upscaler::edit;
use upscaler::shell;
use upscaler::studio::film::MAX_CAST_REFS;
use upscaler::studio::gallery::Work;
use upscaler::studio::{Request, Task};
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, BORDER, CANVAS, RADIUS, SIDEBAR, WEAK};
use upscaler::units;

use crate::{App, Ask, Mode, Stage, StudioIntent, TargetKind, Want, canvas, name_of};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Favourites,
    Private,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MediaFilter {
    #[default]
    All,
    Images,
    Videos,
}

/// Cached filtered gallery list so searching doesn't allocate lowercased strings on every frame.
#[derive(Default)]
pub struct ShownCache {
    works_version: u64,
    filter: Filter,
    media_filter: MediaFilter,
    search: String,
    initialized: bool,
    results: Vec<Arc<Work>>,
}

/// "832×480 · 3.1 s"
pub fn about(w: &Work) -> String {
    let seconds = w.seconds.map(|s| format!(" · {s:.1} s")).unwrap_or_default();
    format!("{}×{}{seconds} · {}", w.width, w.height, units::bytes(w.bytes))
}

pub fn short_title(w: &Work) -> String {
    let text = match w.task.prompt() {
        "" => name_of(&w.file),
        p => p.to_string(),
    };
    if text.chars().count() > 28 { text.chars().take(27).chain(['…']).collect() } else { text }
}

/// Fits a work's aspect ratio inside `rect`.
pub fn fit(rect: Rect, w: &Work) -> Rect {
    let k = (rect.width() / w.width.max(1) as f32).min(rect.height() / w.height.max(1) as f32);
    Rect::from_center_size(rect.center(), Vec2::new(w.width as f32, w.height as f32) * k)
}

/// UV rect that fills `rect` with a `(w, h)` image by cropping the excess evenly from both sides.
pub fn cover_uv((w, h): (u32, u32), rect: Rect) -> Rect {
    let (pic, room) = (w.max(1) as f32 / h.max(1) as f32, rect.width() / rect.height().max(1.0));
    let cut = if pic > room { Vec2::new((1.0 - room / pic) / 2.0, 0.0) } else { Vec2::new(0.0, (1.0 - pic / room) / 2.0) };
    Rect::from_min_max(cut.to_pos2(), (Vec2::splat(1.0) - cut).to_pos2())
}

pub fn badge(painter: &egui::Painter, at: Pos2, text: &str, accent: bool) {
    if text.is_empty() {
        return;
    }
    let galley = painter.layout_no_wrap(text.into(), egui::FontId::monospace(10.0), Color32::WHITE);
    let r = Rect::from_min_size(at, galley.size() + Vec2::new(10.0, 4.0));
    painter.rect_filled(r, RADIUS, if accent { ACCENT } else { Color32::from_rgba_unmultiplied(15, 16, 18, 215) });
    painter.galley(r.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE);
}

/// Newest first. Private works only show up in their dedicated filter while adult mode is enabled.
pub fn shown(app: &mut App) -> Vec<Arc<Work>> {
    if app.shown_cache.initialized
        && app.shown_cache.works_version == app.works_version
        && app.shown_cache.filter == app.filter
        && app.shown_cache.media_filter == app.media_filter
        && app.shown_cache.search == app.search
    {
        return app.shown_cache.results.clone();
    }
    let results: Vec<Arc<Work>> = app
        .works
        .iter()
        .rev()
        .filter(|w| match app.filter {
            Filter::All => !w.adult,
            Filter::Favourites => w.favourite && !w.adult,
            Filter::Private => app.s.adult && w.adult,
        })
        .filter(|w| match app.media_filter {
            MediaFilter::All => true,
            MediaFilter::Images => !w.is_clip(),
            MediaFilter::Videos => w.is_clip(),
        })
        .filter(|w| app.search.trim().is_empty() || w.matches(&app.search))
        .cloned()
        .collect();
    app.shown_cache.works_version = app.works_version;
    app.shown_cache.filter = app.filter;
    app.shown_cache.media_filter = app.media_filter;
    app.shown_cache.search.clone_from(&app.search);
    app.shown_cache.initialized = true;
    app.shown_cache.results = results.clone();
    results
}

fn filters(ui: &mut egui::Ui, app: &mut App, show_media_chips: bool) {
    let private = app.works.iter().filter(|w| w.adult).count();
    let mut options = vec![(Filter::All, "ALL".to_string()), (Filter::Favourites, "★ FAVORITES".into())];
    if app.s.adult {
        options.push((Filter::Private, format!("PRIVATE [{private}]")));
    } else if app.filter == Filter::Private {
        app.filter = Filter::All;
    }
    for (f, text) in options {
        if theme::pill_button(ui, text, ACCENT, app.filter == f).clicked() {
            app.filter = f;
        }
    }
    if show_media_chips {
        ui.add_space(4.0);
        for (mf, label) in [(MediaFilter::All, "ALL"), (MediaFilter::Images, "IMAGES"), (MediaFilter::Videos, "VIDEOS")] {
            if theme::chip(ui, label, app.media_filter == mf, ACCENT).clicked() {
                app.media_filter = mf;
            }
        }
    }
    let search_w = if show_media_chips {
        (ui.available_width() - 120.0).clamp(110.0, 180.0)
    } else {
        (ui.available_width() - 32.0).clamp(72.0, 160.0)
    };
    ui.add(egui::TextEdit::singleline(&mut app.search).hint_text("Search").desired_width(search_w));
    if !app.search.is_empty() && theme::micro_btn(ui, "×").on_hover_text("Clear search").clicked() {
        app.search.clear();
    }
}

fn thumb(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>, size: Vec2, on: bool) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    if !ui.is_rect_visible(rect) {
        return r;
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, RADIUS, CANVAS);
    let hidden = app.hidden(w);
    let want = if hidden { Want::Blur(w.file.clone()) } else { Want::Thumb(w.file.clone()) };
    if let Some(t) = app.look(&want) {
        painter.image(t.id(), rect, cover_uv((w.width, w.height), rect), if hidden { Color32::from_gray(130) } else { Color32::WHITE });
    } else if app.look_failed(&want).is_some() {
        painter.text(rect.center(), egui::Align2::CENTER_CENTER, "GONE", egui::FontId::monospace(11.0), WEAK);
    }
    let stroke = if on { Stroke::new(2.0, ACCENT) } else { Stroke::new(1.0, if r.hovered() { theme::BORDER_HI } else { BORDER }) };
    painter.rect_stroke(rect, RADIUS, stroke, egui::StrokeKind::Inside);
    if hidden {
        badge(&painter, rect.left_top() + Vec2::splat(5.0), "PRIVATE", false);
    } else if let Some(s) = w.seconds {
        badge(&painter, rect.left_top() + Vec2::splat(5.0), &format!("▶ {s:.0} s"), false);
    }
    if w.favourite {
        painter.text(rect.right_top() + Vec2::new(-6.0, 4.0), egui::Align2::RIGHT_TOP, "★", egui::FontId::proportional(15.0), theme::WARN);
    }
    let r = r.on_hover_cursor(egui::CursorIcon::PointingHand);
    if hidden {
        r
    } else {
        r.on_hover_text(format!(
            "{}\n{} · {}",
            match w.task.prompt() {
                "" => name_of(&w.file),
                p => p.into(),
            },
            w.task.label(),
            upscaler::ui::ago(w.made_unix)
        ))
    }
}

pub fn strip(ui: &mut egui::Ui, app: &mut App) {
    let total_visible = app.works.iter().filter(|w| app.s.adult || !w.adult).count();
    if !app.recent_strip_open {
        let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::symmetric(12, 2));
        egui::Panel::bottom("strip").frame(frame).exact_size(28.0).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                if theme::micro_btn(ui, &format!("RECENT [{total_visible}] ▾"))
                    .on_hover_text("Expand recent works strip")
                    .clicked()
                {
                    app.recent_strip_open = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(theme::weak("Recent works from Gallery").size(11.0));
                });
            });
        });
        return;
    }
    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::symmetric(12, 8));
    egui::Panel::bottom("strip").frame(frame).exact_size(142.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            if theme::micro_btn(ui, &format!("RECENT [{total_visible}] ▴"))
                .on_hover_text("Collapse recent works strip to reclaim canvas space")
                .clicked()
            {
                app.recent_strip_open = false;
            }
            filters(ui, app, false);
        });
        let works = shown(app);
        if works.is_empty() {
            ui.label(theme::weak(if app.works.is_empty() { "What you create shows up here with full provenance." } else { "No matching works." }));
            return;
        }
        let stage = app.stage();
        egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                for w in works.iter().take(60) {
                    let on = match &stage {
                        Stage::Work(id) => *id == w.id,
                        Stage::Side(ids) => ids.contains(&w.id),
                        Stage::Source => false,
                    };
                    let k = (w.width as f32 / w.height.max(1) as f32).clamp(0.6, 1.8);
                    let r = thumb(ui, app, w, Vec2::new(82.0 * k, 82.0), on);
                    if r.clicked() {
                        app.set_stage(Stage::Work(w.id.clone()));
                    }
                    r.context_menu(|ui| menu(ui, app, w));
                }
            });
        });
    });
}

fn go_studio(app: &mut App, kind: TargetKind, intent: StudioIntent, w: &Work) {
    if w.adult {
        app.revealed.insert(w.id.clone());
    }
    app.work_on_with(w.file.clone(), kind, intent);
}

/// Context menu for works in the strip and Gallery.
fn menu(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>) {
    ui.set_min_width(205.0);
    let mut done = false;
    let mut item = |ui: &mut egui::Ui, text: &str| {
        let hit = ui.button(text).clicked();
        done |= hit;
        hit
    };
    if w.is_clip() {
        if item(ui, "Load as Target (Edit Video)") {
            go_studio(app, TargetKind::Video, StudioIntent::EditVideo, w);
        }
        if item(ui, "Extend this clip…") {
            app.extend_work(w);
        }
    } else {
        if item(ui, "Load as Target (Edit Image)") {
            go_studio(app, TargetKind::Image, StudioIntent::EditImage, w);
        }
        if item(ui, "Animate to Video") {
            go_studio(app, TargetKind::Image, StudioIntent::Animate, w);
        }
        if app.refs.len() < edit::MAX_REFS && item(ui, "Add as Reference (@1..@9)") {
            if w.adult {
                app.revealed.insert(w.id.clone());
            }
            app.add_ref(w.file.clone());
            app.mode = Mode::Studio;
        }
        ui.separator();
        if app.mode == Mode::Studio && app.intent == StudioIntent::Storyboard && item(ui, "Start storyboard from this") {
            app.storyboard_source = Some(w.file.clone());
            app.s.storyboard.prepend_clip = None;
        }
        if app.mode == Mode::Studio && app.intent == StudioIntent::Animate && item(ui, "Use as End Frame") {
            app.s.animate.end_frame = Some(w.file.clone());
        }
        if app.mode == Mode::Studio && app.intent == StudioIntent::EditVideo && item(ui, "Use as Video Reference") {
            app.s.edit_video.ref_image = Some(w.file.clone());
        }
        if let Some(film) = &app.room.open {
            let cast_targets: Vec<(usize, String)> = film
                .cast
                .iter()
                .enumerate()
                .filter(|(_, m)| m.refs.len() < MAX_CAST_REFS)
                .map(|(i, m)| (i, if m.name.is_empty() { format!("Cast #{}", i + 1) } else { m.name.clone() }))
                .collect();
            for (idx, cname) in cast_targets {
                if item(ui, &format!("Add ref to Cast \"@{cname}\""))
                    && let Some(f) = &mut app.room.open
                    && let Some(m) = f.cast.get_mut(idx)
                    && m.refs.len() < MAX_CAST_REFS
                    && !m.refs.contains(&w.file)
                {
                    m.refs.push(w.file.clone());
                }
            }
        }
    }
    let other = match (app.mode, app.stage()) {
        (Mode::Gallery, _) => app.picked.clone(),
        (_, Stage::Work(id)) => Some(id),
        _ => None,
    };
    if let Some(other) = other.filter(|o| *o != w.id)
        && item(ui, "Compare with open work")
    {
        app.mode = Mode::Studio;
        app.set_stage(Stage::Side(vec![other, w.id.clone()]));
    }
    if let Some(name) = app.room.open.as_ref().map(|f| f.name.clone())
        && item(ui, &format!("Put in film \"{name}\""))
    {
        app.put_in_film(w);
    }
    ui.separator();
    if w.task.seed().is_some() {
        if item(ui, "Another take") {
            app.another_take(w);
        }
        if item(ui, "Use its settings") {
            app.use_settings(w);
        }
    }
    if item(ui, if w.favourite { "Remove favorite" } else { "Favorite" }) {
        app.update_work(&w.id, |w| w.favourite = !w.favourite);
    }
    if !w.is_clip() && item(ui, "Copy image") {
        app.copy_image_file(&w.file);
    }
    if item(ui, "Send to Officina") {
        app.send_to_officina(&w.file);
    }
    if item(ui, "Show in folder") {
        shell::reveal(&w.file);
    }
    if item(ui, "Delete…") {
        app.ask = Some(Ask::Delete(vec![w.id.clone()]));
    }
    if done {
        ui.close();
    }
}

pub fn actions(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>) {
    ui.horizontal_wrapped(|ui| {
        if w.is_clip() {
            if theme::micro_btn(ui, "PLAY").on_hover_text("Open in your video player, with sound").clicked() {
                shell::play(&w.file);
            }
            if theme::micro_btn(ui, "EXTEND").on_hover_text("Continue this clip seamlessly with Wan 2.2").clicked() {
                app.extend_work(w);
            }
            if theme::micro_btn(ui, "EDIT THIS").on_hover_text("Load as Stage target to edit this video").clicked() {
                go_studio(app, TargetKind::Video, StudioIntent::EditVideo, w);
            }
        } else {
            if theme::micro_btn(ui, "EDIT THIS").on_hover_text("Load as Stage target to edit this image").clicked() {
                go_studio(app, TargetKind::Image, StudioIntent::EditImage, w);
            }
            if theme::micro_btn(ui, "ANIMATE").on_hover_text("Load on Stage and animate to video").clicked() {
                go_studio(app, TargetKind::Image, StudioIntent::Animate, w);
            }
            if ui
                .add_enabled(app.refs.len() < edit::MAX_REFS, theme::micro_button("+ REF"))
                .on_hover_text("Add as a reference (@1..@9) in Studio")
                .clicked()
            {
                if w.adult {
                    app.revealed.insert(w.id.clone());
                }
                app.add_ref(w.file.clone());
            }
            if theme::micro_btn(ui, "COPY").on_hover_text("Copy image (Ctrl+C)").clicked() {
                app.copy_image_file(&w.file);
            }
        }
        if let (Some((start, duration)), Some(source)) = (w.span, &w.source)
            && source.is_file()
            && theme::micro_btn(ui, "PUT BACK INTO THE VIDEO")
                .on_hover_text("Creates a new video with this edited window spliced back in. The original is never modified.")
                .clicked()
        {
            app.add(
                vec![Request {
                    task: Task::Splice { clip: w.file.clone(), start, duration, mask: w.changed_in().map(Into::into) },
                    source: Some(source.clone()),
                    group: None,
                    finish: Default::default(),
                    film: None,
                }],
                None,
            );
        }
        if w.task.seed().is_some() {
            if theme::micro_btn(ui, "ANOTHER TAKE").on_hover_text("Run the same settings with the next seed").clicked() {
                app.another_take(w);
            }
            if theme::micro_btn(ui, "USE ITS SETTINGS").on_hover_text("Restore prompt and settings into Studio").clicked() {
                app.use_settings(w);
            }
        }
        if theme::micro_btn(ui, if w.favourite { "★" } else { "☆" }).on_hover_text("Toggle favorite (F)").clicked() {
            app.update_work(&w.id, |w| w.favourite = !w.favourite);
        }
        if theme::micro_btn(ui, "UPSCALE").on_hover_text("Send to Officina").clicked() {
            app.send_to_officina(&w.file);
        }
        if theme::micro_btn(ui, "FOLDER").on_hover_text(format!("Show in folder — {}", w.file.display())).clicked() {
            shell::reveal(&w.file);
        }
        if theme::micro_btn(ui, "DELETE").on_hover_text("Move to Recycle Bin (Delete)").clicked() {
            app.ask = Some(Ask::Delete(vec![w.id.clone()]));
        }
    });
}

pub fn grid(ui: &mut egui::Ui, app: &mut App) {
    egui::CentralPanel::default_margins().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(12))).show(ui, |ui| {
        let mut works = Vec::new();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            filters(ui, app, true);
            works = shown(app);
            let n = works.len();
            ui.label(theme::mono(format!("{n} WORK{}", if n == 1 { "" } else { "S" }), 10.5, WEAK));
        });
        ui.add_space(6.0);
        if works.is_empty() {
            ui.label(theme::weak(if app.works.is_empty() { "What you create shows up here with full provenance." } else { "No matching works." }));
            return;
        }
        let gap = 8.0;
        let columns = ((ui.available_width() + gap) / 188.0).floor().max(1.0) as usize;
        let side = (ui.available_width() - 8.0 - gap * (columns - 1) as f32) / columns as f32;
        ui.spacing_mut().item_spacing = Vec2::splat(gap);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, side, works.len().div_ceil(columns), |ui, rows| {
            for row in rows {
                ui.horizontal(|ui| {
                    for w in works.iter().skip(row * columns).take(columns) {
                        let on = app.picked.as_ref() == Some(&w.id);
                        let r = thumb(ui, app, w, Vec2::splat(side), on);
                        if r.double_clicked() {
                            app.picked = Some(w.id.clone());
                            app.lightbox = Some(w.id.clone());
                            app.view = Default::default();
                        } else if r.clicked() {
                            app.picked = Some(w.id.clone());
                            app.view = Default::default();
                        }
                        r.context_menu(|ui| menu(ui, app, w));
                    }
                });
            }
        });
    });
}

/// Provenance key-value pairs for the Gallery inspector.
fn settings_of(w: &Work) -> Vec<(&'static str, String)> {
    let lora = |l: &Option<upscaler::comfy::Lora>| l.as_ref().map(|l| ("LoRA", format!("{} at {:.2}", l.name, l.strength)));
    let refs = |all: &[std::path::PathBuf]| (!all.is_empty()).then(|| ("References", all.iter().map(|p| name_of(p)).collect::<Vec<_>>().join(", ")));
    let mut out = vec![("Kind", w.task.label().to_string()), ("Size", about(w))];
    match &w.task {
        Task::Picture(c) => {
            out.extend([("Shape", c.shape.label().into()), ("Quality", c.quality.label().into()), ("Seed", c.seed.to_string())]);
            out.extend(refs(&c.refs));
            out.extend(lora(&c.lora));
        }
        Task::Clip(c) => {
            out.extend([("Shape", c.shape.label().into()), ("Quality", c.quality.label().into()), ("Seed", c.seed.to_string())]);
            out.extend(lora(&c.lora));
        }
        Task::Edit(c) => {
            out.extend([("Quality", c.quality.label().into()), ("Seed", c.seed.to_string())]);
            if c.mask.is_some() || c.area.is_some() {
                out.push(("Where", "only a part".into()));
            }
            out.extend(refs(&c.refs));
            out.extend(lora(&c.lora));
        }
        Task::Animate(c) => {
            out.extend([("Quality", c.quality.label().into()), ("Seed", c.seed.to_string())]);
            out.extend(c.end_frame.as_ref().map(|p| ("End frame", name_of(p))));
            out.extend(lora(&c.lora));
        }
        Task::EditVideo(c) => {
            out.extend([("Quality", c.quality.label().into()), ("Seed", c.seed.to_string()), ("Follows", format!("{:.0} %", c.strength * 100.0))]);
            out.extend(c.ref_image.as_ref().map(|p| ("Looks like", name_of(p))));
            out.extend(lora(&c.lora));
        }
        Task::Frame { at } => out.push(("From", units::duration(*at))),
        Task::Splice { start, .. } => out.push(("Put at", units::duration(*start))),
        Task::Storyboard(c) => {
            if let Some(clip) = &c.prepend_clip {
                out.push(("Extended", name_of(clip)));
            }
            out.extend([
                ("Shots", format!("{} ({} s)", c.shots.len(), c.total_seconds())),
                ("Quality", c.quality.label().into()),
                ("Seed", c.seed.to_string()),
            ]);
            out.extend(lora(&c.lora));
        }
        Task::Film(c) => {
            out.push(("Shots", c.pieces.len().to_string()));
            if c.look.preset != upscaler::look::Preset::None {
                out.push(("Look", format!("{} at {:.2}", c.look.preset.label(), c.look.strength)));
            }
        }
    }
    if !w.model.is_empty() {
        out.push(("Model", w.model.clone()));
    }
    out.push(("Made", upscaler::ui::ago(w.made_unix)));
    out
}

pub fn details(ui: &mut egui::Ui, app: &mut App) {
    let Some(w) = app.picked.as_ref().and_then(|id| app.work(id)).cloned() else { return };
    let width = (ui.available_width() * 0.36).clamp(310.0, 420.0);
    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::same(12));
    let mut close_details = false;
    let mut open_lightbox = false;
    egui::Panel::right("details").frame(frame).resizable(false).exact_size(width).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if theme::micro_btn(ui, "×").on_hover_text("Close details panel").clicked() {
                    close_details = true;
                }
                if theme::micro_btn(ui, "LIGHTBOX").on_hover_text("Open fullscreen Lightbox (double-click any thumbnail)").clicked() {
                    open_lightbox = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let heading = if app.hidden(&w) { "Private".to_string() } else { short_title(&w) };
                    ui.add(egui::Label::new(theme::strong(heading, 13.0)).truncate());
                });
            });
        });
        ui.add_space(6.0);
        let preview_h = (ui.available_height() * 0.42).clamp(200.0, 300.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            canvas::look_at(ui, app, &w, preview_h);
            ui.add_space(6.0);
            if app.hidden(&w) {
                return;
            }
            actions(ui, app, &w);
            ui.add_space(8.0);
            let asked = w.task.all_prompts();
            if !asked.is_empty() {
                theme::spec_header(ui, "Prompt", "");
                ui.add(egui::Label::new(asked).selectable(true).wrap());
                ui.add_space(6.0);
            }
            if let Some(why) = &w.warning {
                ui.label(RichText::new(why).color(theme::WARN).size(11.5));
            }
            egui::Grid::new("settings").num_columns(2).spacing(Vec2::new(12.0, 3.0)).show(ui, |ui| {
                for (name, value) in settings_of(&w) {
                    ui.label(theme::mono(name.to_uppercase(), 10.5, WEAK));
                    ui.add(egui::Label::new(RichText::new(value).size(12.0)).wrap());
                    ui.end_row();
                }
            });
            let parents: Vec<Arc<Work>> = w.parents.iter().filter_map(|id| app.work(id).cloned()).collect();
            let children: Vec<Arc<Work>> = app.works.iter().filter(|c| (app.s.adult || !c.adult) && c.parents.contains(&w.id)).cloned().collect();
            if let Some(s) = &w.source {
                ui.add_space(8.0);
                theme::spec_header(ui, "Made from", "");
                ui.add(egui::Label::new(theme::mono(name_of(s), 11.0, ACCENT_HI)).truncate()).on_hover_text(s.display().to_string());
            }
            family(ui, app, &parents);
            if !children.is_empty() {
                ui.add_space(8.0);
                theme::spec_header(ui, "Made from this", &children.len().to_string());
                family(ui, app, &children);
            }
        });
    });
    if close_details {
        app.picked = None;
    } else if open_lightbox {
        app.lightbox = Some(w.id.clone());
        app.view = Default::default();
    }
}

/// Fullscreen matte `CANVAS` Lightbox modal for inspecting Gallery works (`←`/`→`, `F`, Hold-Spacebar compare, `Esc`).
pub fn lightbox(ui: &mut egui::Ui, app: &mut App) {
    let Some(id) = app.lightbox.clone() else { return };
    let Some(w) = app.work(&id).cloned() else {
        app.lightbox = None;
        return;
    };
    let list = shown(app);
    let pos = list.iter().position(|item| item.id == w.id);
    let total = list.len();
    let can_prev = pos.is_some_and(|i| i > 0);
    let can_next = pos.is_some_and(|i| i + 1 < total);

    let mut close = false;
    let mut step: Option<bool> = None;
    let mut edit_now = false;
    let rect = ui.ctx().content_rect();

    egui::Area::new(egui::Id::unique("gallery-lightbox"))
        .order(egui::Order::Foreground)
        .fixed_pos(rect.min)
        .show(ui.ctx(), |ui| {
            egui::Frame::new()
                .fill(CANVAS)
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_min_size(rect.size() - Vec2::splat(32.0));
                    ui.set_max_size(rect.size() - Vec2::splat(32.0));
                    // Top bar
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if theme::micro_btn(ui, "×").on_hover_text("Close Lightbox (Esc)").clicked() {
                                close = true;
                            }
                            if ui.add_enabled(can_next, theme::micro_button("▶")).on_hover_text("Next work (→)").clicked() {
                                step = Some(true);
                            }
                            if ui.add_enabled(can_prev, theme::micro_button("◀")).on_hover_text("Previous work (←)").clicked() {
                                step = Some(false);
                            }
                            if let Some(i) = pos {
                                ui.label(theme::mono(format!("{} / {total}", i + 1), 11.0, WEAK));
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                let title = if app.hidden(&w) { "Private".to_string() } else { short_title(&w) };
                                ui.add(egui::Label::new(theme::strong(title, 14.0)).truncate());
                                ui.label(theme::mono(about(&w), 11.0, WEAK));
                                if !w.is_clip() && !app.hidden(&w) && (w.source.is_some() || !w.parents.is_empty()) {
                                    ui.label(theme::mono("· HOLD SPACE FOR ORIGINAL", 10.5, WEAK));
                                }
                            });
                        });
                    });
                    ui.add_space(8.0);

                    // Main stage media
                    let media_h = (ui.available_height() - 40.0).max(160.0);
                    canvas::look_at(ui, app, &w, media_h);
                    ui.add_space(8.0);

                    // Bottom action bar
                    if !app.hidden(&w) {
                        ui.horizontal_wrapped(|ui| {
                            if theme::micro_primary(ui, "EDIT", true)
                                .on_hover_text("Load as Stage target in Studio")
                                .clicked()
                            {
                                edit_now = true;
                            }
                            if !w.is_clip()
                                && theme::micro_btn(ui, "COPY").on_hover_text("Copy image (Ctrl+C)").clicked()
                            {
                                app.copy_image_file(&w.file);
                            }
                            if theme::micro_btn(ui, if w.favourite { "★ FAVORITE" } else { "☆ FAVORITE" })
                                .on_hover_text("Toggle favorite (F)")
                                .clicked()
                            {
                                app.update_work(&w.id, |w| w.favourite = !w.favourite);
                            }
                            if theme::micro_btn(ui, "UPSCALE").on_hover_text("Send to Officina").clicked() {
                                app.send_to_officina(&w.file);
                            }
                            if theme::micro_btn(ui, "FOLDER").on_hover_text(format!("Show in folder — {}", w.file.display())).clicked() {
                                shell::reveal(&w.file);
                            }
                            if theme::micro_btn(ui, "DELETE").on_hover_text("Move to Recycle Bin (Delete)").clicked() {
                                app.ask = Some(Ask::Delete(vec![w.id.clone()]));
                            }
                        });
                    }
                });
        });

    if edit_now {
        app.lightbox = None;
        if w.is_clip() {
            go_studio(app, TargetKind::Video, StudioIntent::EditVideo, &w);
        } else {
            go_studio(app, TargetKind::Image, StudioIntent::EditImage, &w);
        }
    } else if close {
        app.lightbox = None;
    } else if let Some(forward) = step {
        app.step_visible_work(forward);
    }
}

fn family(ui: &mut egui::Ui, app: &mut App, all: &[Arc<Work>]) {
    ui.horizontal_wrapped(|ui| {
        for w in all {
            if w.adult && !app.s.adult {
                continue;
            }
            if thumb(ui, app, w, Vec2::splat(74.0), false).clicked() {
                app.picked = Some(w.id.clone());
                app.view = Default::default();
            }
        }
    });
}
