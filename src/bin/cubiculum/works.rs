//! What was made: the strip along the bottom, the gallery, and what can be done with one.

use std::sync::Arc;

use eframe::egui::{self, Color32, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use upscaler::edit;
use upscaler::shell;
use upscaler::studio::gallery::Work;
use upscaler::studio::{Request, Task};
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, BORDER, DIVIDER, RADIUS, SIDEBAR, TEXT, WEAK};
use upscaler::units;

use crate::{App, Ask, CreateKind, Mode, Stage, Want, canvas, name_of};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Favourites,
    Private,
}

/// Cached filtered gallery list so searching doesn't allocate lowercased strings on every frame.
#[derive(Default)]
pub struct ShownCache {
    works_version: u64,
    filter: Filter,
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

/// Where a work goes to be seen whole in `rect`.
pub fn fit(rect: Rect, w: &Work) -> Rect {
    let k = (rect.width() / w.width.max(1) as f32).min(rect.height() / w.height.max(1) as f32);
    Rect::from_center_size(rect.center(), Vec2::new(w.width as f32, w.height as f32) * k)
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

/// The newest first. Private ones only show up in their own part.
fn shown(app: &mut App) -> Vec<Arc<Work>> {
    if app.shown_cache.initialized
        && app.shown_cache.works_version == app.works_version
        && app.shown_cache.filter == app.filter
        && app.shown_cache.search == app.search
    {
        return app.shown_cache.results.clone();
    }
    let terms: Vec<String> = app.search.to_lowercase().split_whitespace().map(String::from).collect();
    let results: Vec<Arc<Work>> = app
        .works
        .iter()
        .rev()
        .filter(|w| match app.filter {
            Filter::All => !w.adult,
            Filter::Favourites => w.favourite && !w.adult,
            Filter::Private => w.adult,
        })
        .filter(|w| {
            if terms.is_empty() {
                return true;
            }
            let text = format!("{} {} {}", w.task.all_prompts(), w.task.label(), w.file.file_name().unwrap_or_default().to_string_lossy()).to_lowercase();
            terms.iter().all(|term| text.contains(term))
        })
        .cloned()
        .collect();
    app.shown_cache.works_version = app.works_version;
    app.shown_cache.filter = app.filter;
    app.shown_cache.search.clone_from(&app.search);
    app.shown_cache.initialized = true;
    app.shown_cache.results = results.clone();
    results
}

fn filters(ui: &mut egui::Ui, app: &mut App) {
    let private = app.works.iter().filter(|w| w.adult).count();
    let mut options = vec![(Filter::All, "ALL".to_string()), (Filter::Favourites, "★ FAVOURITES".into())];
    // Turned off, there is no trace of them.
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
    ui.add(egui::TextEdit::singleline(&mut app.search).hint_text("Search").desired_width(170.0));
}

fn thumb(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>, size: Vec2, on: bool) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    if !ui.is_rect_visible(rect) {
        return r;
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, RADIUS, Color32::from_rgb(10, 11, 13));
    let hidden = app.hidden(w);
    let want = if hidden { Want::Blur(w.file.clone()) } else { Want::Thumb(w.file.clone()) };
    if let Some(t) = app.look(&want) {
        // Filled, with what sticks out cut off evenly.
        let (pic, room) = (w.width.max(1) as f32 / w.height.max(1) as f32, rect.width() / rect.height());
        let cut = if pic > room { Vec2::new((1.0 - room / pic) / 2.0, 0.0) } else { Vec2::new(0.0, (1.0 - pic / room) / 2.0) };
        painter.image(t.id(), rect, Rect::from_min_max(cut.to_pos2(), (Vec2::splat(1.0) - cut).to_pos2()), if hidden { Color32::from_gray(130) } else { Color32::WHITE });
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
    if hidden { r } else { r.on_hover_text(format!("{}\n{} · {}", match w.task.prompt() { "" => name_of(&w.file), p => p.into() }, w.task.label(), upscaler::ui::ago(w.made_unix))) }
}

pub fn strip(ui: &mut egui::Ui, app: &mut App) {
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::symmetric(12, 8)).stroke(Stroke::new(1.0, DIVIDER));
    egui::Panel::bottom("strip").frame(frame).exact_size(148.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::mono("MADE HERE", 11.5, TEXT));
            filters(ui, app);
        });
        let works = shown(app);
        if works.is_empty() {
            ui.label(theme::weak(if app.works.is_empty() { "What you make shows up here, with its settings." } else { "Nothing like that." }));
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
                    let r = thumb(ui, app, w, Vec2::new(88.0 * k, 88.0), on);
                    if r.clicked() {
                        app.set_stage(Stage::Work(w.id.clone()));
                    }
                    r.context_menu(|ui| menu(ui, app, w));
                }
            });
        });
    });
}

/// What the buttons under a work do, and more, on a right click.
fn menu(ui: &mut egui::Ui, app: &mut App, w: &Arc<Work>) {
    ui.set_min_width(190.0);
    let mut done = false;
    let mut item = |ui: &mut egui::Ui, text: &str| {
        let hit = ui.button(text).clicked();
        done |= hit;
        hit
    };
    if w.is_clip() {
        if item(ui, "Extend this clip…") {
            app.extend_work(w);
        }
        if item(ui, "Edit this clip") {
            go(app, Mode::EditVideo, w);
        }
    } else {
        if item(ui, "Edit this") {
            go(app, Mode::Edit, w);
        }
        if item(ui, "Animate this") {
            go(app, Mode::Animate, w);
        }
        ui.separator();
        if app.mode == Mode::Create && app.create_kind == CreateKind::Storyboard && item(ui, "Start storyboard from this") {
            app.storyboard_source = Some(w.file.clone());
            app.s.storyboard.prepend_clip = None;
        }
        if app.mode == Mode::Edit && app.s.edit.refs.len() < edit::MAX_REFS && item(ui, "Take something from this") {
            app.s.edit.refs.push(w.file.clone());
        }
        if app.mode == Mode::Animate && item(ui, "End the clip on this") {
            app.s.animate.end_frame = Some(w.file.clone());
        }
        if app.mode == Mode::EditVideo && item(ui, "Make the video look like this") {
            app.s.edit_video.ref_image = Some(w.file.clone());
        }
    }
    let other = match (app.mode, app.stage()) {
        (Mode::Gallery, _) => app.picked.clone(),
        (_, Stage::Work(id)) => Some(id),
        _ => None,
    };
    if let Some(other) = other.filter(|o| *o != w.id)
        && item(ui, "Compare with the open one")
    {
        if app.mode == Mode::Gallery {
            app.mode = if w.is_clip() { Mode::EditVideo } else { Mode::Edit };
        }
        app.set_stage(Stage::Side(vec![other, w.id.clone()]));
    }
    if let Some(name) = app.room.open.as_ref().map(|f| f.name.clone())
        && item(ui, &format!("Put it in the film \"{name}\""))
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
    if item(ui, if w.favourite { "Not a favourite" } else { "Favourite" }) {
        app.update_work(&w.id, |w| w.favourite = !w.favourite);
    }
    if item(ui, "Send to Upscaler") {
        app.send_to_upscaler(&w.file);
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

/// Works on `w` in another mode.
fn go(app: &mut App, mode: Mode, w: &Work) {
    app.mode = mode;
    if w.adult {
        app.revealed.insert(w.id.clone());
    }
    app.work_on(w.file.clone());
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
            if theme::micro_btn(ui, "EDIT THIS").on_hover_text("Go on from this version").clicked() {
                go(app, Mode::EditVideo, w);
            }
        } else {
            if theme::micro_btn(ui, "EDIT THIS").on_hover_text("Go on from this version").clicked() {
                go(app, Mode::Edit, w);
            }
            if theme::micro_btn(ui, "ANIMATE").on_hover_text("Turn it into a clip").clicked() {
                go(app, Mode::Animate, w);
            }
        }
        if let (Some((start, duration)), Some(source)) = (w.span, &w.source)
            && source.is_file()
            && theme::micro_btn(ui, "PUT BACK INTO THE VIDEO").on_hover_text("Makes a new video with this piece in place. The original isn't changed.").clicked()
        {
            app.add(vec![Request { task: Task::Splice { clip: w.file.clone(), start, duration, mask: w.changed_in().map(Into::into) }, source: Some(source.clone()), group: None, finish: Default::default(), film: None }], None);
        }
        if w.task.seed().is_some() {
            if theme::micro_btn(ui, "ANOTHER TAKE").on_hover_text("The same again with another seed").clicked() {
                app.another_take(w);
            }
            if theme::micro_btn(ui, "USE ITS SETTINGS").on_hover_text("Puts the text and settings back on the right, to change them").clicked() {
                app.use_settings(w);
            }
        }
        if theme::micro_btn(ui, if w.favourite { "★" } else { "☆" }).on_hover_text("Favourite").clicked() {
            app.update_work(&w.id, |w| w.favourite = !w.favourite);
        }
        if theme::micro_btn(ui, "UPSCALE").on_hover_text("Opens it in Upscaler, to make it larger").clicked() {
            app.send_to_upscaler(&w.file);
        }
        if theme::micro_btn(ui, "FOLDER").on_hover_text(w.file.display().to_string()).clicked() {
            shell::reveal(&w.file);
        }
        if theme::micro_btn(ui, "DELETE").clicked() {
            app.ask = Some(Ask::Delete(vec![w.id.clone()]));
        }
    });
}

pub fn grid(ui: &mut egui::Ui, app: &mut App) {
    egui::CentralPanel::default_margins().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(12))).show(ui, |ui| {
        ui.horizontal(|ui| filters(ui, app));
        ui.add_space(6.0);
        let works = shown(app);
        if works.is_empty() {
            ui.label(theme::weak(if app.works.is_empty() { "What you make shows up here, with its settings." } else { "Nothing like that." }));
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
                        if r.clicked() {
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

/// How a work was made, as names and values.
fn settings_of(w: &Work) -> Vec<(&'static str, String)> {
    let lora = |l: &Option<upscaler::comfy::Lora>| l.as_ref().map(|l| ("LoRA", format!("{} at {:.2}", l.name, l.strength)));
    let refs = |all: &[std::path::PathBuf]| (!all.is_empty()).then(|| ("Also used", all.iter().map(|p| name_of(p)).collect::<Vec<_>>().join(", ")));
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
            out.extend(c.end_frame.as_ref().map(|p| ("Ends on", name_of(p))));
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
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, DIVIDER));
    egui::Panel::right("details").frame(frame).resizable(false).exact_size(420.0).show(ui, |ui| {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            canvas::look_at(ui, app, &w, 300.0);
            ui.add_space(6.0);
            if app.hidden(&w) {
                return;
            }
            actions(ui, app, &w);
            ui.add_space(8.0);
            let asked = w.task.all_prompts();
            if !asked.is_empty() {
                theme::spec_header(ui, "Asked for", "");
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
            let children: Vec<Arc<Work>> = app.works.iter().filter(|c| c.parents.contains(&w.id)).cloned().collect();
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
}

fn family(ui: &mut egui::Ui, app: &mut App, all: &[Arc<Work>]) {
    ui.horizontal_wrapped(|ui| {
        for w in all {
            // A private relative shows up only where private ones do.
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
