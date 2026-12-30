//! The FILM tab: a film's shots along the bottom, the one that is worked on in the middle, and
//! what it asks for on the right. What a film is and what still fits is in [`upscaler::studio::film`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Color32, Margin, Rect, RichText, Sense, Stroke, Vec2};

use upscaler::ingest::IngestSource;
use upscaler::job::{self, Cancel, Cancelled};
use upscaler::look::Preset;
use upscaler::media::{Dynamic, Media};
use upscaler::options::Codec;
use upscaler::studio::film::{CastKind, Film, Films, Fit, MAX_CAST_REFS, MAX_INJECTED_REFS, MAX_SHOTS, Shot, Spot, Start};
use upscaler::studio::gallery::Work;
use upscaler::studio::queue::State;
use upscaler::studio::{self, Request, Studio};
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, ACCENT_SOFT, BAD, BORDER, CANVAS, DIVIDER, GOOD, GOOD_SOFT, RADIUS, RAISED, SIDEBAR, SURFACE, TEXT, WARN, WEAK};
use upscaler::{animate, shell, units};

use crate::{App, Ask, IngestDest, Mode, Msg, Stage, StudioIntent, TargetKind, Want, canvas, name_of, panels, works};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Shot,
    Film,
}

/// What a drag on the strip does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    Move(usize),
    /// Pulls the start or the end of a shot in or out again.
    Start(usize),
    End(usize),
}

pub struct Drafting {
    pub cancel: Cancel,
    pub stage: String,
}

/// A film in the list, with what looking through the whole gallery says about it.
struct Listed {
    film: Film,
    about: String,
    face: Option<Face>,
}

/// The films, and the one that is open.
#[derive(Default)]
pub struct Room {
    films: Option<Films>,
    list: Option<Vec<Listed>>,
    broken: Vec<String>,
    name: String,
    pub open: Option<Film>,
    /// The open film as it is on the disk, and since when it differs.
    kept: Option<Film>,
    on_disk: Option<SystemTime>,
    unsaved: Option<Instant>,
    pub shot: usize,
    pub tab: Tab,
    /// The clip of the shot and not its picture.
    pub show_clip: bool,
    pub draft: Option<Drafting>,
    last_draft: Option<PathBuf>,
    drag: Option<Drag>,
    /// Back to the list, once this frame is drawn.
    leaving: bool,
    /// Requests on their way into the queue.
    pub asking: bool,
    /// The shot whose picture is open in Studio, and what to call it.
    pub for_shot: Option<(Spot, String)>,
    /// Adult content is turned on.
    adult: bool,
    /// Quick creator fields for the Cast & Locations panel.
    pub cast_draft_name: String,
    pub cast_draft_kind: CastKind,
}

/// Toggles explicit binding of `cast_id` on `f.shots[shot_idx]`.
pub fn toggle_shot_cast(f: &mut Film, shot_idx: usize, cast_id: &str) {
    let Some(shot) = f.shots.get_mut(shot_idx) else { return };
    if let Some(pos) = shot.cast_ids.iter().position(|id| id == cast_id) {
        shot.cast_ids.remove(pos);
    } else {
        shot.cast_ids.push(cast_id.to_string());
    }
}

impl Room {
    pub fn new(films: Option<Films>) -> Self {
        Self { films, ..Self::default() }
    }

    /// Opens a film. The one that is open has been saved or closed before.
    pub fn start(&mut self, film: Film) {
        self.on_disk = self.films.as_ref().and_then(|f| f.changed(&film.id));
        self.kept = self.on_disk.is_some().then(|| film.clone());
        self.open = Some(film);
        self.shot = 0;
        self.tab = Tab::Shot;
        self.show_clip = true;
        self.list = None;
        self.for_shot = None;
    }

    /// Writes the open film if it changed. What went wrong is for the user, and it is tried again.
    pub fn save(&mut self) -> Option<String> {
        self.unsaved = None;
        let (Some(films), Some(film)) = (&self.films, &mut self.open) else { return None };
        if self.kept.as_ref() == Some(film) {
            return None;
        }
        film.mark_private(self.adult);
        if let Err(e) = films.save(film) {
            return Some(format!("The film couldn't be saved: {e:#}"));
        }
        self.kept = Some(film.clone());
        self.on_disk = films.changed(&film.id);
        None
    }

    /// Saves a moment after the last change, and takes in what the command line did.
    fn keep(&mut self, ctx: &egui::Context) -> Option<String> {
        if self.open != self.kept {
            let since = *self.unsaved.get_or_insert_with(Instant::now);
            let wait = Duration::from_millis(800);
            if since.elapsed() >= wait {
                return self.save();
            }
            ctx.request_repaint_after(wait);
            return None;
        }
        self.unsaved = None;
        let (Some(films), Some(film)) = (&self.films, &self.open) else { return None };
        let changed = films.changed(&film.id);
        if changed.is_some() && changed != self.on_disk {
            self.on_disk = changed;
            if let Ok(now) = films.load(&film.id) {
                self.kept = Some(now.clone());
                self.open = Some(now);
            }
        }
        None
    }

    pub fn close(&mut self) -> Option<String> {
        let problem = self.save();
        self.open = None;
        self.kept = None;
        self.list = None;
        self.for_shot = None;
        problem
    }

    /// Shows a new take in the open film. The saved one knows of it already.
    pub fn made(&mut self, work: &Work) {
        let (Some(f), Some(spot)) = (&mut self.open, &work.film) else { return };
        f.show_take(work);
        if *spot == f.spot(self.shot) {
            self.show_clip = work.is_clip();
        }
    }

    /// Reads the films again the next time they are listed.
    pub fn look_again(&mut self) {
        self.list = None;
    }

    pub fn forget(&mut self, id: &str) -> Result<(), String> {
        let Some(films) = &self.films else { return Ok(()) };
        self.list = None;
        shell::recycle(&films.path(id).map_err(|e| format!("{e:#}"))?)
    }

    pub fn drop_draft(&mut self) {
        // It may still be open in the player.
        if let Some(p) = self.last_draft.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

type Works = [Arc<Work>];

impl App {
    /// Puts requests for the open film into the queue. It is saved first, as a shot that carries on
    /// looks up in the saved film where it starts.
    fn ask_for(&mut self, film: &Film, requests: Vec<anyhow::Result<Request>>) {
        self.room.open = Some(film.clone());
        if let Some(why) = self.room.save() {
            self.problem = Some(why);
            return;
        }
        match requests.into_iter().collect::<anyhow::Result<Vec<_>>>() {
            Ok(r) if r.is_empty() => {}
            Ok(r) => {
                self.problem = None;
                self.room.asking = true;
                self.add(r, None);
                // It never reached the check.
                self.room.asking = self.problem.is_none();
            }
            Err(e) => self.problem = Some(format!("{e:#}")),
        }
    }

    /// Makes a quick version of the film as it is, and opens it in the user's player.
    fn play_film(&mut self, film: &Film, works: &Works) {
        let cut = match film.cut(works, true) {
            Ok(c) => c,
            Err(e) => {
                self.problem = Some(format!("{e:#}"));
                return;
            }
        };
        let (Some(Ok(tools)), Some(gallery)) = (self.tools.clone(), self.gallery.clone()) else { return };
        self.problem = None;
        self.room.drop_draft();
        let cancel = Cancel::default();
        self.room.draft = Some(Drafting { cancel: cancel.clone(), stage: "Starting".into() });
        let (scratch, folder, adult) = (job::scratch_dir(&self.config.work_dir), self.s.folder(), self.s.adult);
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let s = Studio { tools: &tools, comfy: Err(""), scratch: &scratch, gallery: &gallery, folder: &folder, adult };
            let result = studio::draft(&s, &cut, &cancel, &mut |p| {
                let _ = tx.send(Msg::Drafting(p));
                ctx.request_repaint();
            });
            let _ = tx.send(Msg::Drafted(match result {
                Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
                r => Some(r.map(|m| m.path).map_err(|e| format!("{e:#}"))),
            }));
        });
    }

    pub fn drafted(&mut self, result: Option<Result<PathBuf, String>>) {
        self.room.draft = None;
        match result {
            Some(Ok(path)) => {
                if !cfg!(test) {
                    shell::play(&path);
                }
                self.room.last_draft = Some(path);
            }
            Some(Err(why)) => self.problem = Some(why),
            None => {}
        }
    }

    /// Makes `path` the clip of a shot, once it is known how long it is.
    fn use_own(&mut self, spot: Spot, path: PathBuf) {
        let Some(Ok(tools)) = self.tools.clone() else {
            self.problem = Some("FFmpeg isn't ready yet.".into());
            return;
        };
        self.spawn(move |tx| {
            let found = Media::probe(&tools, &path).map_err(|e| format!("{e:#}")).and_then(|m| match m {
                m if m.is_image() => Err(format!("{} is a picture. Shots of your own are videos.", name_of(&path))),
                m if m.dynamic() != Dynamic::Sdr => Err(format!("{} is an HDR video, and films are made in SDR. Turn it into SDR in Officina first.", name_of(&path))),
                m => Ok(studio::video_seconds(&m)),
            });
            let _ = tx.send(Msg::OwnClip(spot, path, found));
        });
    }

    pub fn own_clip(&mut self, spot: &Spot, path: PathBuf, found: Result<Option<f64>, String>) {
        match (found, self.room.open.as_mut().filter(|f| f.id == spot.film)) {
            (Ok(seconds), Some(f)) => {
                if let Some(n) = f.at(&spot.shot) {
                    let s = &mut f.shots[n];
                    // What was written for it stays, for when it is to be made after all.
                    (s.start, s.own, s.own_seconds, s.off_start, s.off_end) = (Start::Own, Some(path), seconds, 0.0, 0.0);
                }
            }
            (Err(why), _) => self.problem = Some(why),
            _ => {}
        }
    }

    /// Adds shots for files dropped on the open film.
    pub fn drop_on_film(&mut self, files: Vec<PathBuf>) {
        let Some(film) = &mut self.room.open else { return };
        let mut added = Vec::new();
        for p in files {
            if crate::is_picture(&p) {
                self.problem = Some("The pictures shots start from are made here. To use a photo, change it under EDIT first: the result can go into the film.".into());
            } else if film.shots.len() < MAX_SHOTS {
                film.shots.push(Shot { start: Start::Own, ..Shot::default() });
                added.push((film.spot(film.shots.len() - 1), p));
            }
        }
        for (spot, p) in added {
            self.use_own(spot, p);
        }
    }

    /// Puts something from the gallery into the open film, as a new shot at its end.
    pub fn put_in_film(&mut self, w: &Work) {
        let Some(film) = &mut self.room.open else { return };
        if film.shots.len() >= MAX_SHOTS {
            self.problem = Some(format!("A film has at most {MAX_SHOTS} shots."));
            return;
        }
        film.shots.push(if w.is_clip() {
            Shot { start: Start::Own, own: Some(w.file.clone()), own_seconds: w.seconds, ..Shot::default() }
        } else {
            Shot { still: Some(w.id.clone()), picture: w.task.prompt().to_string(), ..Shot::default() }
        });
        self.room.shot = film.shots.len() - 1;
        self.room.show_clip = w.is_clip();
        self.mode = Mode::Film;
        self.set_stage(Stage::Source);
    }

    /// Goes on from a storyboard's words, with every shot on its own.
    pub fn storyboard_to_film(&mut self) {
        let name = self.s.storyboard.shots.iter().map(|s| s.prompt.trim()).find(|p| !p.is_empty()).map_or("New film".to_string(), |p| p.chars().take(32).collect());
        if let Some(why) = self.room.save() {
            self.problem = Some(why);
            return;
        }
        let mut film = Film::from_storyboard(&name, &self.s.storyboard);
        if self.s.storyboard.prepend_clip.is_none()
            && let Some(src) = &self.storyboard_source
            && let Some(w) = self.works.iter().find(|w| !w.is_clip() && w.file == *src && (self.s.adult || !w.adult))
            && let Some(first) = film.shots.first_mut()
        {
            first.still = Some(w.id.clone());
        }
        // How long the clip it goes on from is, is still to be found out.
        let own = film.shots[0].own.clone().map(|p| (film.spot(0), p));
        self.room.start(film);
        if let Some((spot, path)) = own {
            self.use_own(spot, path);
        }
        self.mode = Mode::Film;
        self.set_stage(Stage::Source);
    }
}

/// What the queue is doing for a shot.
fn queued<'a>(app: &'a App, spot: &Spot, clip: Option<bool>) -> Option<&'a State> {
    app.queue.jobs.iter().filter(|j| j.request.film.as_ref() == Some(spot) && clip.is_none_or(|c| c == j.request.task.makes_clip())).map(|j| &j.state).next_back()
}

fn is_busy(app: &App, spot: &Spot, clip: bool) -> bool {
    matches!(queued(app, spot, Some(clip)), Some(State::Waiting | State::Running))
}

pub fn show(ui: &mut egui::Ui, app: &mut App) {
    app.room.adult = app.s.adult;
    if app.room.open.is_none() {
        chooser(ui, app);
        return;
    }
    if let Some(why) = app.room.keep(ui.ctx()) {
        app.problem = Some(why);
    }
    // Taken out while it is drawn, so that the rest of the app can be changed next to it.
    let Some(mut film) = app.room.open.take() else { return };
    if film.shots.is_empty() {
        film.shots.push(Shot::default());
    }
    app.room.shot = app.room.shot.min(film.shots.len() - 1);
    // What was made for it or put in it. Only these are looked through for every shot.
    let picked: HashSet<&String> = film.shots.iter().flat_map(|s| [&s.still, &s.approved, &s.clip]).flatten().collect();
    let own: HashSet<&PathBuf> = film.shots.iter().filter_map(|s| s.own.as_ref()).collect();
    let works: Vec<Arc<Work>> = app.works.iter().filter(|w| w.film.as_ref().is_some_and(|s| s.film == film.id) || picked.contains(&w.id) || own.contains(&w.file)).cloned().collect();
    right(ui, app, &mut film, &works);
    strip(ui, app, &mut film, &works);
    middle(ui, app, &mut film, &works);
    app.room.open = Some(film);
    if std::mem::take(&mut app.room.leaving) {
        // One that can't be saved stays open, or what changed in it would be lost.
        app.problem = app.room.save();
        if app.problem.is_none() {
            app.room.close();
            app.set_stage(Stage::Source);
        }
    }
}

fn chooser(ui: &mut egui::Ui, app: &mut App) {
    if app.room.list.is_none() {
        let (mut all, broken) = app.room.films.as_ref().map(Films::all).unwrap_or_default();
        // Turned off, there is no trace of private ones.
        all.retain(|f| app.s.adult || !f.is_adult(&app.works));
        let listed = |film: Film| {
            let seconds: f64 = (0..film.shots.len()).map(|n| film.seconds(n, &app.works)).sum();
            let ready = (0..film.shots.len()).filter(|&n| film.file(n, &app.works).is_some()).count();
            let about = format!("{} shots, {ready} with a clip · {} · {}", film.shots.len(), units::duration(seconds), upscaler::ui::ago(film.made_unix));
            Listed { about, face: (0..film.shots.len()).find_map(|n| face_of(&film, n, &app.works)), film }
        };
        app.room.list = Some(all.into_iter().map(listed).collect());
        app.room.broken = broken;
    }
    let list = app.room.list.take().unwrap_or_default();
    let mut open = None;
    egui::CentralPanel::default_margins().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(20))).show(ui, |ui| {
        ui.label(theme::strong("Films", 18.0));
        ui.label(theme::weak("Plan the shots, look at a picture of each, turn the ones you like into clips, then cut them together. Any shot can be redone without the others."));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut app.room.name).id_salt("film name").hint_text("Name of a new film").desired_width(260.0));
            let entered = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if theme::primary(ui, "New Film", true).clicked() || entered {
                let name = std::mem::take(&mut app.room.name);
                app.room.start(Film::new(if name.trim().is_empty() { "New film" } else { &name }));
            }
        });
        for why in &app.room.broken {
            ui.label(RichText::new(why).color(WARN).size(11.5));
        }
        ui.add_space(10.0);
        if list.is_empty() {
            ui.set_max_width(580.0);
            theme::card(ui, |ui| {
                ui.label(theme::mono("FILM ROOM · WORKFLOW", 10.5, ACCENT_HI));
                ui.add_space(4.0);
                ui.label(theme::strong("Plan Shots → Approve Stills → Cut & Export", 15.0));
                ui.add_space(6.0);
                ui.label(theme::weak(
                    "1. Plan Shots: describe each shot's frame & motion, and attach reusable Cast & Locations (@Name) references.\n\
                     2. Approve Stills: generate quick keyframe pictures for each shot and approve the takes you like before animating.\n\
                     3. Cut & Export: turn approved shots into clips, drag shot edges to trim, grade in Oklab, and export MP4, ProRes, or DNxHR.",
                ).size(12.0));
            });
            return;
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for Listed { film: f, about, face } in &list {
                egui::Frame::new().fill(SIDEBAR).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(96.0, 56.0), Sense::hover());
                        paint(ui, app, rect, face.as_ref());
                        ui.vertical(|ui| {
                            ui.label(theme::strong(&f.name, 14.0));
                            ui.label(theme::weak(about).size(11.5));
                            ui.horizontal(|ui| {
                                if theme::micro_btn(ui, "OPEN").clicked() {
                                    open = Some(f.clone());
                                }
                                if theme::micro_btn(ui, "DELETE").clicked() {
                                    app.ask = Some(Ask::DeleteFilm(f.id.clone(), f.name.clone()));
                                }
                            });
                        });
                    });
                });
            }
        });
    });
    if let Some(film) = open {
        app.room.start(film);
        app.problem = None;
    } else if app.room.open.is_none() {
        app.room.list = Some(list);
    }
}

/// What stands for a shot on the strip: its clip, or the picture until there is one.
enum Face {
    Work(Arc<Work>),
    File(PathBuf),
}

fn face_of(f: &Film, n: usize, works: &Works) -> Option<Face> {
    let find = |w: &Work| works.iter().find(|o| o.id == w.id).cloned().map(Face::Work);
    if f.start(n) == Start::Own {
        let own = f.shots[n].own.clone()?;
        return Some(works.iter().find(|w| w.file == own).cloned().map_or(Face::File(own), Face::Work));
    }
    f.clip(n, works).or_else(|| f.still(n, works)).and_then(find)
}

/// Fills `rect` with it, and cuts off evenly what sticks out.
fn paint(ui: &egui::Ui, app: &mut App, rect: Rect, face: Option<&Face>) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, RADIUS, CANVAS);
    let Some(face) = face else { return };
    let (file, hidden) = match face {
        Face::Work(w) => (w.file.clone(), app.hidden(w)),
        Face::File(p) => (p.clone(), false),
    };
    let want = if hidden { Want::Blur(file) } else { Want::Thumb(file) };
    if let Some(t) = app.look(&want) {
        let [w, h] = t.size();
        painter.image(t.id(), rect, works::cover_uv((w as u32, h as u32), rect), if hidden { Color32::from_gray(130) } else { Color32::WHITE });
    } else if app.look_failed(&want).is_some() {
        painter.text(rect.center(), egui::Align2::CENTER_CENTER, "GONE", egui::FontId::monospace(11.0), WEAK);
    }
}

/// One word on where a shot stands, and its colour.
fn state(app: &App, f: &Film, n: usize, works: &Works) -> (&'static str, Color32) {
    match queued(app, &f.spot(n), None) {
        Some(State::Running) => return ("WORKING", ACCENT_HI),
        Some(State::Waiting) => return ("WAITING", TEXT),
        Some(State::Failed(_)) => return ("FAILED", BAD),
        None => {}
    }
    match f.clip_fit(n, works) {
        Fit::Good if f.still_fit(n, works) == Fit::Changed => ("CHANGED", WARN),
        Fit::Good => ("READY", GOOD),
        Fit::Changed => ("CHANGED", WARN),
        Fit::OutOfDate => ("OUT OF DATE", WARN),
        Fit::Missing if f.start(n) == Start::Own => ("CHOOSE", WARN),
        Fit::Missing if f.still_fit(n, works) == Fit::Changed => ("CHANGED", WARN),
        Fit::Missing if f.is_approved(n, works) => ("APPROVED", TEXT),
        Fit::Missing if f.still(n, works).is_some() => ("PICTURE", TEXT),
        Fit::Missing => ("EMPTY", WEAK),
    }
}

/// A second on the strip, as far as there is room for it.
const SECOND: f32 = 34.0;

fn strip(ui: &mut egui::Ui, app: &mut App, f: &mut Film, works: &Works) {
    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::symmetric(12, 8));
    egui::Panel::bottom("shots").frame(frame).exact_size(148.0).show(ui, |ui| {
        let total: f64 = (0..f.shots.len()).map(|n| f.seconds(n, works)).sum();
        ui.horizontal(|ui| {
            ui.label(theme::mono(format!("{} SHOTS · {}", f.shots.len(), units::duration(total)), 11.5, TEXT));
            if ui.add_enabled(f.shots.len() < MAX_SHOTS, theme::micro_button("+ SHOT")).on_hover_text("A new shot after this one").clicked() {
                app.room.shot += 1;
                f.shots.insert(app.room.shot, Shot::default());
                app.room.tab = Tab::Shot;
                app.set_stage(Stage::Source);
            }
            ui.label(theme::weak("Drag a shot to move it, or its edges to trim it. ← / → step shots.").size(11.0));
        });
        egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let mut places = Vec::new();
                for n in 0..f.shots.len() {
                    let seconds = f.seconds(n, works);
                    let width = (seconds as f32 * SECOND).clamp(72.0, 300.0);
                    let (rect, r) = ui.allocate_exact_size(Vec2::new(width, 88.0), Sense::click_and_drag());
                    places.push(rect);
                    let r = r.on_hover_cursor(egui::CursorIcon::PointingHand);
                    let can_trim = f.file(n, works).is_some_and(|(_, l)| l.is_some());
                    if ui.is_rect_visible(rect) {
                        tile(ui, app, f, n, works, rect, seconds, r.hovered(), can_trim);
                    }
                    let edge_zone = if width <= 84.0 { 6.0 } else { 8.0 };
                    let edge = |x: f32| (r.interact_pointer_pos().or(r.hover_pos())).is_some_and(|p| (p.x - x).abs() < edge_zone);
                    if can_trim && r.hovered() && (edge(rect.left()) || edge(rect.right())) {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    }
                    if r.drag_started() {
                        // Where it was pressed, as it has moved a little by now.
                        let at = ui.input(|i| i.pointer.press_origin()).map_or(rect.center().x, |p| p.x);
                        app.room.drag = Some(if can_trim && (at - rect.left()).abs() < edge_zone {
                            Drag::Start(n)
                        } else if can_trim && (at - rect.right()).abs() < edge_zone {
                            Drag::End(n)
                        } else {
                            Drag::Move(n)
                        });
                    }
                    if r.clicked() || r.drag_started() {
                        if app.room.shot != n {
                            app.room.show_clip = true;
                        }
                        app.room.shot = n;
                        app.room.tab = Tab::Shot;
                        app.problem = None;
                        app.set_stage(Stage::Source);
                    }
                    if r.dragged() {
                        let by = f64::from(r.drag_delta().x) * seconds.max(0.2) / f64::from(width);
                        match app.room.drag {
                            Some(Drag::Start(n)) => trim(f, n, works, by, 0.0),
                            Some(Drag::End(n)) => trim(f, n, works, 0.0, -by),
                            _ => {}
                        }
                    }
                }
                if let (Some(Drag::Move(from)), Some(at)) = (app.room.drag, ui.input(|i| i.pointer.interact_pos())) {
                    let to = places.iter().filter(|p| p.center().x < at.x).count();
                    let x = places.get(to).map_or_else(|| places.last().map_or(0.0, |p| p.right() + 2.5), |p| p.left() - 2.5);
                    if to != from && to != from + 1 {
                        ui.painter().vline(x, places[0].y_range(), Stroke::new(3.0, ACCENT_HI));
                    }
                    if ui.input(|i| i.pointer.any_released()) {
                        let to = if to > from { to - 1 } else { to };
                        let shot = f.shots.remove(from);
                        f.shots.insert(to, shot);
                        app.room.shot = to;
                    }
                }
                if ui.input(|i| i.pointer.any_released()) {
                    app.room.drag = None;
                }
            });
        });
    });
}

/// Cuts more or less off a shot. A fifth of a second always stays.
fn trim(f: &mut Film, n: usize, works: &Works, start: f64, end: f64) {
    let Some((_, Some(length))) = f.file(n, works) else { return };
    let s = &mut f.shots[n];
    if start != 0.0 {
        s.off_start = (s.off_start + start).clamp(0.0, (length - s.off_end - 0.2).max(0.0));
    }
    if end != 0.0 {
        s.off_end = (s.off_end + end).clamp(0.0, (length - s.off_start - 0.2).max(0.0));
    }
}

#[allow(clippy::too_many_arguments)]
fn tile(ui: &egui::Ui, app: &mut App, f: &Film, n: usize, works: &Works, rect: Rect, seconds: f64, hovered: bool, can_trim: bool) {
    paint(ui, app, rect, face_of(f, n, works).as_ref());
    let painter = ui.painter_at(rect);
    let on = app.room.shot == n;
    let (word, color) = state(app, f, n, works);
    works::badge(&painter, rect.left_top() + Vec2::splat(4.0), &format!("{}{}", if f.start(n) == Start::CarryOn { "↳" } else { "" }, n + 1), on);
    let bar = Rect::from_min_max(rect.left_bottom() - Vec2::new(0.0, 18.0), rect.right_bottom());
    painter.rect_filled(bar, 0.0, Color32::from_rgba_unmultiplied(15, 16, 18, 220));
    painter.text(bar.left_center() + Vec2::new(5.0, 0.0), egui::Align2::LEFT_CENTER, word, egui::FontId::monospace(9.5), color);
    if rect.width() > 110.0 {
        painter.text(bar.right_center() - Vec2::new(5.0, 0.0), egui::Align2::RIGHT_CENTER, format!("{seconds:.1} s"), egui::FontId::monospace(9.5), WEAK);
    }
    for (off, x) in [(f.shots[n].off_start, rect.left() + 2.0), (f.shots[n].off_end, rect.right() - 2.0)] {
        if off > 0.0 {
            painter.vline(x, rect.y_range(), Stroke::new(4.0, WARN));
        }
    }
    // Subtle hover trim-grip ticks on left & right edges when the shot can be trimmed.
    if hovered && can_trim {
        let mid_y = (rect.top() + bar.top()) * 0.5;
        let grip_range = (mid_y - 7.0)..=(mid_y + 7.0);
        let grip_stroke = Stroke::new(1.5, TEXT.gamma_multiply(0.65));
        painter.vline(rect.left() + 4.0, grip_range.clone(), grip_stroke);
        painter.vline(rect.right() - 4.0, grip_range, grip_stroke);
    }
    let stroke = if on { Stroke::new(2.0, ACCENT) } else { Stroke::new(1.0, if hovered { theme::BORDER_HI } else { BORDER }) };
    painter.rect_stroke(rect, RADIUS, stroke, egui::StrokeKind::Inside);
}

fn note(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).color(color).size(11.5));
}

fn middle(ui: &mut egui::Ui, app: &mut App, f: &mut Film, works: &Works) {
    egui::CentralPanel::default_margins().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(12))).show(ui, |ui| {
        // The finished film, or something else from the gallery.
        if let Stage::Work(id) = app.stage()
            && let Some(w) = app.work(&id).cloned()
        {
            if theme::micro_btn(ui, "◀ BACK TO THE SHOTS").clicked() {
                app.set_stage(Stage::Source);
            }
            canvas::work(ui, app, &w);
            return;
        }
        let n = app.room.shot;
        let (still, clip) = (f.still(n, works).cloned(), f.clip(n, works).cloned());
        let own = f.start(n) == Start::Own;
        ui.horizontal(|ui| {
            ui.label(theme::strong(format!("Shot {}", n + 1), 14.0));
            if still.is_some() && clip.is_some() {
                for (value, text) in [(false, "PICTURE"), (true, "CLIP")] {
                    if theme::pill_button(ui, text, ACCENT, app.room.show_clip == value).clicked() {
                        app.room.show_clip = value;
                        app.view = Default::default();
                    }
                }
            }
            let (word, color) = state(app, f, n, works);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(theme::mono(word, 11.0, color)));
        });
        ui.add_space(4.0);
        let clips = clip.is_some() && (app.room.show_clip || still.is_none());
        let takes: Vec<Arc<Work>> = f.takes(n, clips, works).iter().filter_map(|t| works.iter().find(|w| w.id == t.id)).cloned().collect();
        let height = (ui.available_height() - if takes.len() > 1 { 134.0 } else { 56.0 }).max(80.0);
        let shown = if clips { clip } else { still };
        match (&shown, own.then(|| f.shots[n].own.clone()).flatten()) {
            (_, Some(file)) => own_view(ui, app, &file, height),
            (Some(w), _) => canvas::look_at(ui, app, w, height),
            (None, None) => {
                let text = match f.start(n) {
                    Start::Own => "Choose a clip on the right, or drop one on the window.",
                    Start::Picture => "Say on the right what this shot shows, then make its picture. It takes a few seconds, and nothing slow starts before you say yes to it.",
                    Start::CarryOn => "It goes on where the shot before ends, so there is no picture to choose. Say on the right what happens, then make its clip.",
                };
                canvas::frame_with(ui, height, text, WEAK);
            }
        }
        ui.add_space(4.0);
        if takes.len() > 1 {
            egui::ScrollArea::horizontal().id_salt(("film-takes", n, clips)).auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    for t in &takes {
                        let (rect, r) = ui.allocate_exact_size(Vec2::new(104.0, 60.0), Sense::click());
                        paint(ui, app, rect, Some(&Face::Work(t.clone())));
                        let on = shown.as_ref().is_some_and(|w| w.id == t.id);
                        ui.painter().rect_stroke(rect, RADIUS, if on { Stroke::new(2.0, ACCENT) } else { Stroke::new(1.0, BORDER) }, egui::StrokeKind::Inside);
                        if r.on_hover_text("Use this take").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            if clips {
                                if shown.as_ref().map(|w| w.id.as_str()) != Some(t.id.as_str()) {
                                    f.shots[n].clip = Some(t.id.clone());
                                    (f.shots[n].off_start, f.shots[n].off_end) = (0.0, 0.0);
                                }
                            } else {
                                f.shots[n].still = Some(t.id.clone());
                            }
                        }
                    }
                });
            });
            ui.add_space(4.0);
        }
        if !own {
            shot_actions(ui, app, f, n, works, shown.as_ref(), clips);
        }
    });
}

fn own_view(ui: &mut egui::Ui, app: &mut App, file: &Path, height: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height - 28.0), Sense::hover());
    ui.painter().rect_filled(rect, RADIUS, CANVAS);
    let want = Want::Full(file.to_path_buf(), 0);
    match app.look(&want) {
        Some(t) => {
            let size = t.size_vec2();
            let k = (rect.width() / size.x).min(rect.height() / size.y);
            ui.painter().image(t.id(), Rect::from_center_size(rect.center(), size * k), Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
        None => {
            let text = if app.look_failed(&want).is_some() { "The file can't be opened. Has it moved?" } else { "Opening…" };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(13.0), WEAK);
        }
    }
    ui.horizontal(|ui| {
        if theme::micro_btn(ui, "PLAY").on_hover_text("Open all of it in your video player").clicked() {
            shell::play(file);
        }
        ui.add(egui::Label::new(theme::mono(name_of(file), 11.0, TEXT)).truncate());
    });
}

fn shot_actions(ui: &mut egui::Ui, app: &mut App, f: &mut Film, n: usize, works: &Works, shown: Option<&Work>, clips: bool) {
    let spot = f.spot(n);
    let (busy_still, busy_clip) = (is_busy(app, &spot, false) || app.room.asking, is_busy(app, &spot, true) || app.room.asking);
    ui.horizontal_wrapped(|ui| {
        if f.start(n) == Start::Picture && !clips {
            let label = if shown.is_some() { "ANOTHER PICTURE" } else { "MAKE THE PICTURE" };
            if ui.add_enabled(!busy_still, theme::micro_button(label)).on_disabled_hover_text("It is in the queue").on_hover_text("A few seconds. The ones before stay to choose from.").clicked() {
                app.ask_for(f, vec![f.ask_still(n, works)]);
            }
            if let Some(w) = shown {
                if theme::micro_btn(ui, "CHANGE IT").on_hover_text("Opens in Studio to edit. Results become another take of this shot's picture.").clicked() {
                    app.room.for_shot = Some((spot.clone(), format!("SHOT {} OF {}", n + 1, f.name)));
                    app.work_on_with(w.file.clone(), TargetKind::Image, StudioIntent::EditImage);
                }
                let approved = f.is_approved(n, works);
                if theme::micro_btn(ui, if approved { "✔ APPROVED" } else { "APPROVE" }).on_hover_text("Its clip is made from this picture").clicked() {
                    f.shots[n].approved = (!approved).then(|| w.id.clone());
                }
            }
        }
        let can = f.start(n) == Start::CarryOn || f.still(n, works).is_some();
        let prev_ready = f.start(n) != Start::CarryOn || (n > 0 && (f.file(n - 1, works).is_some() || is_busy(app, &f.spot(n - 1), true)));
        if can {
            let label = if f.clip(n, works).is_some() { "ANOTHER CLIP" } else { "MAKE THE CLIP" };
            let why = if busy_clip { "It is in the queue".to_string() } else { format!("Make the clip of shot {n} first") };
            let r = ui.add_enabled(!busy_clip && prev_ready, theme::micro_button(label)).on_disabled_hover_text(why);
            if r.on_hover_text("A minute or more. Clips made before stay to choose from.").clicked() {
                if let Some(w) = f.still(n, works) {
                    f.shots[n].approved = Some(w.id.clone());
                }
                app.ask_for(f, vec![f.ask_clip(n, works)]);
            }
        }
        if let Some(w) = shown.filter(|_| clips)
            && theme::micro_btn(ui, "PLAY").on_hover_text("Open it in your video player").clicked()
        {
            shell::play(&w.file);
        }
        let fit = if clips { f.clip_fit(n, works) } else { f.still_fit(n, works) };
        match fit {
            Fit::OutOfDate if f.start(n) == Start::CarryOn => note(ui, "The shot before was changed, so this one no longer starts where that ends.", WARN),
            Fit::OutOfDate => note(ui, "This clip was made from another picture.", WARN),
            Fit::Changed => note(ui, "Changed since this take was made (prompt, settings, or cast refs updated).", WARN),
            Fit::Missing | Fit::Good => {}
        }
    });
}

fn right(ui: &mut egui::Ui, app: &mut App, f: &mut Film, works: &Works) {
    let frame = theme::panel_frame(SIDEBAR);
    egui::Panel::right("film").frame(frame).resizable(false).exact_size(336.0).show(ui, |ui| {
        egui::Panel::bottom("make").frame(egui::Frame::new().inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, DIVIDER))).show(ui, |ui| make_row(ui, app, f, works));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if theme::micro_btn(ui, "◀ FILMS").on_hover_text("All your films. This one is saved.").clicked() {
                        app.room.leaving = true;
                    }
                    ui.add(egui::Label::new(theme::strong(&f.name, 14.0)).truncate());
                });
                if let Err(why) = panels::ready(app) {
                    note(ui, &why, WARN);
                }
                panels::gap(ui);
                cast_section(ui, app, f);
                panels::gap(ui);
                for_tabs(ui, &mut app.room.tab, app.room.shot);
                match app.room.tab {
                    Tab::Shot => shot_panel(ui, app, f, works),
                    Tab::Film => film_panel(ui, app, f, works),
                }
            });
        });
    });
}

fn for_tabs(ui: &mut egui::Ui, tab: &mut Tab, shot: usize) {
    let segment = |value, label: String, hover: &str| theme::Segment { value, label, enabled: Ok(()), hover: hover.into(), recommended: false };
    theme::segmented(ui, tab, &[segment(Tab::Shot, format!("SHOT {}", shot + 1), "What this shot is"), segment(Tab::Film, "WHOLE FILM".into(), "Shape, style, colours and finish")]);
}

fn shot_panel(ui: &mut egui::Ui, app: &mut App, f: &mut Film, works: &Works) {
    let n = app.room.shot;
    panels::gap(ui);
    theme::spec_header(ui, "Starts from", "");
    let mut start = f.start(n);
    let segment = |value, label: &str, enabled, hover: &str| theme::Segment { value, label: label.into(), enabled, hover: hover.into(), recommended: false };
    let segments = [
        segment(Start::Picture, "PICTURE", Ok(()), "A picture of its own: a cut"),
        segment(Start::CarryOn, "SHOT BEFORE", if n == 0 { Err("The first shot has none before it".to_string()) } else { Ok(()) }, "Goes on where the shot before ends, without a cut"),
        segment(Start::Own, "MY CLIP", Ok(()), "A video of yours, or a clip from the gallery"),
    ];
    if theme::segmented(ui, &mut start, &segments) {
        f.shots[n].start = start;
    }
    let mut chosen = None;
    if start == Start::Own {
        ui.horizontal(|ui| {
            if theme::micro_btn(ui, "CHOOSE…").clicked() {
                chosen = rfd::FileDialog::new().set_title("A clip of yours").add_filter("Videos", upscaler::media::VIDEO_EXTENSIONS).pick_file();
            }
            if let Some(p) = &f.shots[n].own {
                ui.add(egui::Label::new(theme::mono(name_of(p), 11.0, ACCENT_HI)).truncate()).on_hover_text(p.display().to_string());
            }
        });
        ui.checkbox(&mut f.shots[n].fill, RichText::new("fill the frame").size(12.0)).on_hover_text("Cuts off what sticks out, instead of black bars where its shape is another");
    }
    if let Some(p) = chosen {
        app.use_own(f.spot(n), p);
    }
    if start == Start::Picture {
        let s = &mut f.shots[n];
        text(ui, ("picture", &s.id), "What it shows", "Who and what is there, from where it is seen, in what light (cite @Name for Cast)", &mut s.picture, 3);
        shot_cast_chips(ui, f, n);
    }
    let s = &mut f.shots[n];
    if start != Start::Own {
        text(ui, ("motion", &s.id), "What happens", "What moves, and how the camera does (\"slow push in, a gull lands\")", &mut s.motion, 3);
        let fps = app.models.as_ref().and_then(|m| m.wan.pick(None)).map_or(16.0, animate::WanBackend::fps);
        panels::clip_length(ui, &mut s.length, fps);
    }
    if let Some((_, Some(length))) = f.file(n, works) {
        let s = &mut f.shots[n];
        if s.off_start + s.off_end > (length - 0.2).max(0.0) {
            s.clamp_trims(Some(length));
        }
        panels::gap(ui);
        theme::spec_header(ui, "Trim", &format!("{:.1} OF {length:.1} S", (length - s.off_start - s.off_end).max(0.0)));
        ui.horizontal(|ui| {
            ui.label(theme::mono("START", 10.0, WEAK));
            let most = (length - s.off_end - 0.2).max(0.0);
            ui.add(egui::DragValue::new(&mut s.off_start).range(0.0..=most).speed(0.02).fixed_decimals(2).suffix(" s"));
            ui.label(theme::mono("END", 10.0, WEAK));
            let most = (length - s.off_start - 0.2).max(0.0);
            ui.add(egui::DragValue::new(&mut s.off_end).range(0.0..=most).speed(0.02).fixed_decimals(2).suffix(" s"));
            if (s.off_start > 0.0 || s.off_end > 0.0) && theme::micro_btn(ui, "×").on_hover_text("All of it again").clicked() {
                (s.off_start, s.off_end) = (0.0, 0.0);
            }
        });
        panels::gap(ui);
        theme::spec_header(ui, "Colours", "");
        let mut lead = f.match_to.as_ref() == Some(&f.shots[n].id);
        if ui.checkbox(&mut lead, RichText::new("the others follow this shot").size(12.0)).on_hover_text("Moves the light and colours of the other shots towards this one").changed() {
            f.match_to = lead.then(|| f.shots[n].id.clone());
        }
        ui.checkbox(&mut f.shots[n].own_colours, RichText::new("leave this shot's colours alone").size(12.0));
    }
    ui.add_space(12.0);
    if f.shots.len() > 1 && theme::micro_btn(ui, "REMOVE THIS SHOT").on_hover_text("Ask before removing this shot; generated works stay in your Gallery").clicked() {
        app.ask = Some(Ask::DeleteShot { index: n, label: format!("Shot {}", n + 1) });
    }
}

fn text(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, title: &str, hint: &str, value: &mut String, rows: usize) {
    panels::gap(ui);
    theme::spec_header(ui, title, "");
    ui.add(egui::TextEdit::multiline(value).id_salt(id).hint_text(hint).desired_rows(rows).desired_width(f32::INFINITY));
}

fn film_panel(ui: &mut egui::Ui, app: &mut App, f: &mut Film, works: &Works) {
    panels::gap(ui);
    theme::spec_header(ui, "Name", "");
    ui.add(egui::TextEdit::singleline(&mut f.name).id_salt("name").desired_width(f32::INFINITY));
    text(ui, "style", "In every picture", "Added to what each picture shows: the light, the time, the style (\"35 mm film, overcast, muted colours\")", &mut f.style, 2);
    panels::shape(ui, &mut f.shape, "");
    panels::clip_side(ui, &mut f.resolution, "");
    panels::picture_quality(ui, "Quality of the pictures", &mut f.picture_quality, true, app.has_turbo() && f.picture_lora.is_none());
    let wan = app.models.as_ref().and_then(|m| m.wan.pick(None));
    panels::clip_quality(ui, "Quality of the clips", &mut f.quality, wan.is_some_and(animate::WanBackend::has_fast_accel));

    panels::gap(ui);
    theme::spec_header(ui, "Look", if f.look.preset == Preset::None { "" } else { f.look.preset.label() });
    egui::ComboBox::from_id_salt("look").selected_text(f.look.preset.label()).width(ui.available_width()).show_ui(ui, |ui| {
        for p in Preset::ALL {
            ui.selectable_value(&mut f.look.preset, p, p.label()).on_hover_text(p.blurb());
        }
    });
    ui.horizontal(|ui| {
        if theme::micro_btn(ui, ".CUBE…").on_hover_text("A colour table of your own, from another program").clicked()
            && let Some(p) = rfd::FileDialog::new().set_title("A colour table").add_filter("Colour tables", &["cube"]).pick_file()
        {
            match upscaler::look::Table::read(&p) {
                Ok(_) => f.look.cube = Some(p),
                Err(e) => app.problem = Some(format!("{e:#}")),
            }
        }
        let mut clear = false;
        if let Some(p) = &f.look.cube {
            clear = theme::micro_btn(ui, "×").on_hover_text("Leave it out").clicked();
            ui.add(egui::Label::new(theme::mono(name_of(p), 11.0, ACCENT_HI)).truncate()).on_hover_text(p.display().to_string());
        }
        if clear {
            f.look.cube = None;
        }
    });
    if f.look.preset != Preset::None || f.look.cube.is_some() {
        ui.add(egui::Slider::new(&mut f.look.strength, 0.0..=1.0).step_by(0.05).fixed_decimals(2).text("strength"));
    }
    let lead = f.match_to.as_deref().and_then(|id| f.at(id));
    ui.horizontal(|ui| {
        match lead {
            Some(n) => {
                ui.label(theme::weak(format!("Colours follow shot {}.", n + 1)).size(11.5));
                if theme::micro_btn(ui, "×").on_hover_text("Leave the colours as they are").clicked() {
                    f.match_to = None;
                }
            }
            None => {
                ui.label(theme::weak("Shots can follow the colours of one: tick it on that shot.").size(11.0));
            }
        }
    });

    panels::gap(ui);
    let rates = [(None, "AS MADE"), (Some(24), "24"), (Some(25), "25"), (Some(30), "30")];
    theme::spec_header(ui, "Frames a second", "");
    let segments = rates.map(|(value, label)| theme::Segment { value, label: label.to_string(), enabled: Ok(()), hover: if value.is_none() { "What most clips have, so that none is shown twice. SMOOTH 2× below makes it flow better.".to_string() } else { "Some frames are shown twice to get there".to_string() }, recommended: value.is_none() });
    theme::segmented(ui, &mut f.rate, &segments);

    let none = Vec::new();
    ui.push_id("picture lora", |ui| panels::lora(ui, &mut f.picture_lora, app.models.as_ref().map_or(&none, |m| &m.picture_loras), "Qwen-Image-2.1"));
    ui.push_id("clip lora", |ui| panels::lora(ui, &mut f.clip_lora, app.models.as_ref().map_or(&none, |m| &m.wan_loras), "Wan 2.2"));
    panels::negative(ui, &mut f.negative);
    panels::finish_section(ui, app);
    let mut exported = works.iter().rev().filter(|w| w.film.as_ref().is_some_and(|s| s.film == f.id && s.shot.is_empty())).take(5).peekable();
    if exported.peek().is_some() {
        panels::gap(ui);
        theme::spec_header(ui, "Exported", "");
        for w in exported {
            if theme::micro_btn(ui, &upscaler::ui::ago(w.made_unix)).on_hover_text(name_of(&w.file)).clicked() {
                app.set_stage(Stage::Work(w.id.clone()));
            }
        }
    }
    ui.add_space(8.0);
    ui.label(theme::weak("For yourself: the picture model, Qwen-Image-2.1, may only be used for research and evaluation.").size(11.0));
}

fn make_row(ui: &mut egui::Ui, app: &mut App, f: &mut Film, works: &Works) {
    ui.set_width(ui.available_width());
    let ready = panels::ready(app).is_ok();
    let free = |n: &usize, clip: bool| !is_busy(app, &f.spot(*n), clip);
    let stills: Vec<usize> = f.stills_to_make(works).into_iter().filter(|n| free(n, false)).collect();
    let clips: Vec<usize> = f.clips_to_make(works, false).into_iter().filter(|n| free(n, true)).collect();
    let again: Vec<usize> = f.clips_to_make(works, true).into_iter().filter(|n| free(n, true) && !clips.contains(n)).collect();
    let label = |n: usize, what: &str| match n {
        0 => format!("MAKE {what}S"),
        1 => format!("MAKE 1 {what}"),
        n => format!("MAKE {n} {what}S"),
    };
    let can = ready && !app.room.asking;
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(can && !stills.is_empty(), theme::micro_button(&label(stills.len(), "PICTURE"))).on_hover_text("Seconds each").on_disabled_hover_text("Every described shot has its picture, or is in the queue").clicked() {
            app.ask_for(f, stills.iter().map(|&n| f.ask_still(n, works)).collect());
        }
        if ui.add_enabled(can && !clips.is_empty(), theme::micro_button(&label(clips.len(), "CLIP"))).on_hover_text("From the pictures you approved, and for shots that carry on. A minute or more each.").on_disabled_hover_text("Approve a picture first").clicked() {
            app.ask_for(f, clips.iter().map(|&n| f.ask_clip(n, works)).collect());
        }
        if !again.is_empty() && ui.add_enabled(can, theme::micro_button(&format!("REMAKE {} OUT OF DATE", again.len()))).on_hover_text("New takes of the clips that no longer fit, and of those that carry on from them").clicked() {
            app.ask_for(f, again.iter().map(|&n| f.ask_clip(n, works)).collect());
        }
    });
    let tools = matches!(app.tools, Some(Ok(_)));
    let missing = (0..f.shots.len()).filter(|&n| f.file(n, works).is_none()).count();
    if let Some(d) = &app.room.draft {
        ui.horizontal(|ui| {
            if theme::micro_btn(ui, "STOP").clicked() {
                d.cancel.cancel();
            }
            ui.label(theme::mono(&d.stage, 10.5, TEXT));
        });
    }
    ui.horizontal(|ui| {
        let any = missing < f.shots.len() || (0..f.shots.len()).any(|n| f.still(n, works).is_some());
        if ui.add_enabled(tools && any && app.room.draft.is_none(), theme::micro_button("PLAY")).on_hover_text("A small, quick version in your video player. Pictures stand in for clips that aren't made yet.").on_disabled_hover_text("Make a picture first").clicked() {
            app.play_film(f, works);
        }
        let name = |c: Option<Codec>| match c {
            Some(Codec::ProRes) => "PRORES",
            Some(Codec::DnxHr) => "DNXHR",
            _ => "MP4",
        };
        egui::ComboBox::from_id_salt("format").width(70.0).selected_text(theme::mono(name(f.format), 10.5, TEXT)).show_ui(ui, |ui| {
            for c in [None, Some(Codec::ProRes), Some(Codec::DnxHr)] {
                ui.selectable_value(&mut f.format, c, theme::mono(name(c), 10.5, TEXT)).on_hover_text(c.map_or("To watch and to share", Codec::blurb));
            }
        });
        let film_busy = app.queue.jobs.iter().any(|j| {
            matches!(j.state, State::Waiting | State::Running)
                && j.request.film.as_ref().is_some_and(|s| s.film == f.id)
        });
        let waiting = film_busy || app.room.asking;
        let on = tools && missing == 0 && !waiting;
        let b = egui::Button::new(theme::mono("EXPORT", 12.0, if on { Color32::WHITE } else { WEAK })).fill(if on { ACCENT } else { RAISED }).stroke(Stroke::new(1.0, if on { ACCENT_HI } else { BORDER })).corner_radius(RADIUS).min_size(Vec2::new(ui.available_width(), 30.0));
        let why = if waiting { "A job for this film is in the queue".to_string() } else { format!("{missing} shot{} without a clip", if missing == 1 { "" } else { "s" }) };
        if ui.add_enabled(on, b).on_hover_text(if f.format.is_some() { "The whole film for an editing program, into the gallery. A video player may not show it." } else { "The whole film in full quality, into the gallery" }).on_disabled_hover_text(why).clicked() {
            app.ask_for(f, vec![f.ask_film(works, app.finish.for_kind(true))]);
        }
    });
}

/// Collapsible Cast & Locations panel for reusable character, location, and prop reference sheets.
fn cast_section(ui: &mut egui::Ui, app: &mut App, f: &mut Film) {
    let header_title = if f.cast.is_empty() {
        "CAST & LOCATIONS".to_string()
    } else {
        format!("CAST & LOCATIONS [{}]", f.cast.len())
    };
    egui::CollapsingHeader::new(theme::mono(header_title, 10.5, if f.cast.is_empty() { WEAK } else { TEXT }))
        .id_salt(("film-cast-section", &f.id))
        .default_open(!f.cast.is_empty())
        .show(ui, |ui| {
            // 2-row compact Cast quick-creator inside the 336 px panel
            let edit = ui.add(
                egui::TextEdit::singleline(&mut app.room.cast_draft_name)
                    .id_salt("cast-draft-name")
                    .hint_text("Name (e.g. Elena, Noir Diner)")
                    .desired_width(f32::INFINITY),
            );
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can_add = !app.room.cast_draft_name.trim().is_empty();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                egui::ComboBox::from_id_salt("cast-draft-kind")
                    .width(116.0)
                    .selected_text(theme::mono(app.room.cast_draft_kind.label().to_uppercase(), 10.0, TEXT))
                    .show_ui(ui, |ui| {
                        for k in CastKind::ALL {
                            ui.selectable_value(&mut app.room.cast_draft_kind, k, k.label());
                        }
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(can_add, theme::micro_button("+ ADD")).clicked() || (entered && can_add) {
                        let name = std::mem::take(&mut app.room.cast_draft_name);
                        f.add_cast(&name, app.room.cast_draft_kind);
                    }
                });
            });

            if f.cast.is_empty() {
                ui.label(theme::weak("Add characters, locations, or props with 1–3 reference stills, then cite @Name in any shot.").size(11.0));
                return;
            }

            // Recent image works available to pick from Gallery
            let gallery_images: Vec<(String, PathBuf)> = app
                .works
                .iter()
                .rev()
                .filter(|w| !w.is_clip() && (app.s.adult || !w.adult) && w.file.is_file())
                .take(12)
                .map(|w| (works::short_title(w), w.file.clone()))
                .collect();

            ui.add_space(4.0);
            let mut remove_member: Option<(String, String)> = None;
            let mut ingest_ref_for: Option<(usize, PathBuf)> = None;

            for idx in 0..f.cast.len() {
                let member_id = f.cast[idx].id.clone();
                let kind = f.cast[idx].kind;
                let kind_col = match kind {
                    CastKind::Character => ACCENT_HI,
                    CastKind::Location => GOOD,
                    CastKind::Prop => WARN,
                };
                egui::Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(RADIUS)
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        // Header row: kind badge + editable name + delete button
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            theme::pill(ui, kind.label().to_uppercase(), kind_col);
                            ui.add(
                                egui::TextEdit::singleline(&mut f.cast[idx].name)
                                    .id_salt(("cast-name", &member_id))
                                    .hint_text("Name")
                                    .desired_width((ui.available_width() - 32.0).max(80.0)),
                            );
                            if theme::micro_btn(ui, "×").on_hover_text("Remove cast member…").clicked() {
                                let display = if f.cast[idx].name.trim().is_empty() {
                                    format!("Cast #{}", idx + 1)
                                } else {
                                    f.cast[idx].name.trim().to_string()
                                };
                                remove_member = Some((member_id.clone(), display));
                            }
                        });
                        ui.add_space(3.0);
                        // Editable wardrobe / lighting notes
                        ui.add(
                            egui::TextEdit::multiline(&mut f.cast[idx].notes)
                                .id_salt(("cast-notes", &member_id))
                                .hint_text("Wardrobe, lighting, or visual notes (appended when active)…")
                                .desired_rows(2)
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(4.0);
                        // 1..=3 Reference thumbnails + ADD REF / GALLERY buttons
                        let mut remove_ref: Option<usize> = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                            let refs_snapshot = f.cast[idx].refs.clone();
                            for (ridx, rpath) in refs_snapshot.iter().enumerate() {
                                let (rect, r) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
                                let painter = ui.painter_at(rect);
                                painter.rect_filled(rect, RADIUS, CANVAS);
                                if let Some(t) = app.look(&Want::Thumb(rpath.clone())) {
                                    let [tw, th] = t.size();
                                    painter.image(t.id(), rect, works::cover_uv((tw as u32, th as u32), rect), Color32::WHITE);
                                }
                                let x_rect = Rect::from_min_size(rect.right_top() + Vec2::new(-15.0, 1.0), Vec2::splat(14.0));
                                let over_x = r.hover_pos().is_some_and(|p| x_rect.contains(p));
                                painter.rect_stroke(rect, RADIUS, Stroke::new(1.0, if r.hovered() { theme::BORDER_HI } else { BORDER }), egui::StrokeKind::Inside);
                                if r.hovered() {
                                    painter.rect_filled(
                                        x_rect,
                                        2.0,
                                        if over_x { ACCENT } else { Color32::from_rgba_unmultiplied(15, 16, 18, 220) },
                                    );
                                    painter.text(x_rect.center(), egui::Align2::CENTER_CENTER, "×", egui::FontId::monospace(10.0), Color32::WHITE);
                                }
                                let tip = if over_x {
                                    "Remove this reference".to_string()
                                } else {
                                    format!("{}\nClick to open preview · click corner × to remove", rpath.display())
                                };
                                let click_pos = r.interact_pointer_pos();
                                if r.on_hover_text(tip)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    if click_pos.is_some_and(|p| x_rect.contains(p)) {
                                        remove_ref = Some(ridx);
                                    } else {
                                        shell::play(rpath);
                                    }
                                }
                            }
                            if f.cast[idx].refs.len() < MAX_CAST_REFS {
                                if theme::micro_btn(ui, "+ ADD REF")
                                    .on_hover_text(format!("Add reference still ({} of {MAX_CAST_REFS})", f.cast[idx].refs.len()))
                                    .clicked()
                                    && let Some(p) = panels::pick_picture("Add Cast reference image")
                                {
                                    ingest_ref_for = Some((idx, p));
                                }
                                if !gallery_images.is_empty() {
                                    egui::ComboBox::from_id_salt(("cast-gal", &member_id))
                                        .width(86.0)
                                        .selected_text(theme::mono("+ GALLERY", 9.5, TEXT))
                                        .show_ui(ui, |ui| {
                                            for (title, path) in &gallery_images {
                                                if ui.selectable_label(false, title).clicked()
                                                    && !f.cast[idx].refs.contains(path)
                                                    && f.cast[idx].refs.len() < MAX_CAST_REFS
                                                {
                                                    f.cast[idx].refs.push(path.clone());
                                                }
                                            }
                                        });
                                }
                            }
                        });
                        if let Some(ri) = remove_ref {
                            f.cast[idx].refs.remove(ri);
                        }
                    });
                ui.add_space(4.0);
            }

            if let Some((id, name)) = remove_member {
                app.ask = Some(Ask::DeleteCast { id, name });
            }
            if let Some((idx, path)) = ingest_ref_for {
                app.ingest(IngestSource::File(path), IngestDest::FilmCast(idx));
            }
        });
}

/// Compact clickable Cast Chips rendered on each `Start::Picture` shot.
fn shot_cast_chips(ui: &mut egui::Ui, f: &mut Film, shot_idx: usize) {
    if f.cast.is_empty() {
        return;
    }
    let detected = f.detected_cast_ids(shot_idx);
    let injected = f.shot_cast_refs(shot_idx);
    let readout = if injected.is_empty() {
        String::new()
    } else {
        format!("{} / {} REFS ACTIVE", injected.len(), MAX_INJECTED_REFS)
    };
    ui.add_space(4.0);
    theme::spec_header(ui, "Active Cast", &readout);

    let mut toggle_id: Option<String> = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        for member in &f.cast {
            let is_detected = detected.iter().any(|id| id == &member.id);
            let is_explicit = f.shots[shot_idx].cast_ids.iter().any(|id| id == &member.id);
            let active = is_detected || is_explicit;
            let display_name = if member.name.trim().is_empty() { "Unnamed" } else { member.name.trim() };
            let label = format!("@{display_name}");
            let (fill, stroke, text_col) = if is_detected {
                (GOOD_SOFT, GOOD, GOOD)
            } else if is_explicit {
                (ACCENT_SOFT, ACCENT, Color32::WHITE)
            } else {
                (RAISED, BORDER, WEAK)
            };
            let hover = if is_detected && is_explicit {
                format!("Auto-detected in prompt & pinned ({} ref(s)). Click to unpin.", member.refs.len())
            } else if is_detected {
                format!("Auto-detected in prompt ({} ref(s)). Click to also pin explicitly.", member.refs.len())
            } else if is_explicit {
                format!("Pinned to this shot ({} ref(s)). Click to remove.", member.refs.len())
            } else {
                format!("Click to bind {} ({} ref(s)) to this shot.", display_name, member.refs.len())
            };
            let btn = egui::Button::new(theme::mono(label, 10.5, text_col))
                .fill(fill)
                .stroke(Stroke::new(1.0, stroke))
                .corner_radius(RADIUS)
                .min_size(Vec2::new(0.0, 22.0));
            if ui.add(btn).on_hover_text(hover).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                toggle_id = Some(member.id.clone());
            }
            let _ = active;
        }
    });
    if let Some(cid) = toggle_id {
        toggle_shot_cast(f, shot_idx, &cid);
    }
}
