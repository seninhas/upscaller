//! The window of Cubiculum: creating and editing pictures and short clips.
//!
//! What to make is asked for on the right ([`panels`]), waits in a queue on the left, and is done
//! by [`studio::run`], one at a time. The middle ([`canvas`]) shows what is worked on or what
//! came out, and everything made is along the bottom and in the gallery ([`works`]).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod canvas;
mod film;
mod panels;
#[cfg(test)]
mod tests;
mod works;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;

use upscaler::animate::WanInventory;
use upscaler::comfy::{Comfy, LoraFile};
use upscaler::config::Config;
use upscaler::create::{self, ClipModel};
use upscaler::handover::{self, Window};
use upscaler::job::{self, Cancel, Cancelled, Progress};
use upscaler::media::Media;
use upscaler::preview::{self, Picture};
use upscaler::studio::brush::Mask;
use upscaler::studio::finish::Finish;
use upscaler::studio::gallery::{Gallery, Work};
use upscaler::studio::queue::{Queue, State};
use upscaler::studio::settings::Settings;
use upscaler::studio::storyboard::Shot;
use upscaler::studio::{self, Request, Studio, Task};
use upscaler::tools::Tools;
use upscaler::track::Followed;
use upscaler::ui::{compare, theme};
use upscaler::video_edit::V2vInventory;
use upscaler::{edit, library, notify, shell};

/// Clips up to this long play in the window; longer ones open in the user's player.
pub const PLAYS_HERE: f64 = 10.0;

fn main() -> eframe::Result {
    let filter = tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(|a| std::path::absolute(&a).unwrap_or_else(|_| a.into())).filter(|p| p.is_file()).collect();
    let window = match studio::data_dir().map(|d| Window::claim(&d).map(|w| (d, w))) {
        // There is a window already: it gets the files, and comes to the front.
        Some(Ok((dir, None))) => {
            if let Err(e) = handover::send(&dir, &files) {
                tracing::error!("{e:#}");
            }
            return Ok(());
        }
        Some(Ok((_, w))) => w,
        Some(Err(e)) => {
            tracing::warn!("{e:#}");
            None
        }
        None => None,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title(studio::APP_NAME).with_icon(upscaler::ui::icon(include_bytes!("../../../assets/icons/cubiculum.png"))).with_inner_size([1360.0, 880.0]).with_min_inner_size([1040.0, 660.0]).with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        studio::APP_NAME,
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            let mut app = App::new(&cc.egui_ctx, window);
            if let Some(g) = &app.gallery {
                if let Ok(all) = g.all() {
                    studio::sweep_masks(&all, &app.queue.jobs);
                }
                g.sweep_thumbs();
            }
            app.open(files);
            app.news.watch(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CreateKind {
    #[default]
    Picture,
    Clip,
    Storyboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Create,
    Edit,
    Animate,
    EditVideo,
    Film,
    Gallery,
}

impl Mode {
    pub const ALL: [Mode; 6] = [Mode::Create, Mode::Edit, Mode::Animate, Mode::EditVideo, Mode::Film, Mode::Gallery];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Create => "CREATE",
            Mode::Edit => "EDIT",
            Mode::Animate => "ANIMATE",
            Mode::EditVideo => "EDIT VIDEO",
            Mode::Film => "FILM",
            Mode::Gallery => "GALLERY",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Mode::Create => "Make a picture, clip, or multi-shot storyboard",
            Mode::Edit => "Change a picture by saying what to change",
            Mode::Animate => "Turn a picture into a clip",
            Mode::EditVideo => "Change a few seconds of a video",
            Mode::Film => "Plan shots, make them one by one and cut them together",
            Mode::Gallery => "Everything you made, and how",
        }
    }

    /// Where a finished task is shown.
    fn of(task: &Task) -> Mode {
        match task {
            Task::Picture(_) | Task::Clip(_) | Task::Storyboard(_) => Mode::Create,
            Task::Edit(_) => Mode::Edit,
            Task::Animate(_) => Mode::Animate,
            Task::EditVideo(_) | Task::Frame { .. } | Task::Splice { .. } => Mode::EditVideo,
            Task::Film(_) => Mode::Film,
        }
    }
}

/// What the middle shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Stage {
    /// The picture or video that is worked on.
    #[default]
    Source,
    Work(String),
    /// Two or more next to each other: takes of one request, or two the user compares.
    Side(Vec<String>),
}

/// The picture or video that is worked on.
pub struct Source {
    pub path: PathBuf,
    pub media: Option<Arc<Media>>,
    pub error: Option<String>,
    /// Seconds into a video (live slider readout).
    pub at: f64,
    /// Debounced timestamp used for frame extraction so dragging doesn't flood FFmpeg.
    pub shown_at: f64,
    pub scrub_until: Option<Instant>,
    /// Which parts may change, once something is painted.
    pub mask: Option<Painting>,
}

pub struct Painting {
    pub mask: Mask,
    pub shown: Option<egui::TextureHandle>,
}

impl Source {
    fn new(path: PathBuf) -> Self {
        Self { path, media: None, error: None, at: 0.0, shown_at: 0.0, scrub_until: None, mask: None }
    }

    pub fn name(&self) -> String {
        name_of(&self.path)
    }
}

pub fn name_of(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Brush settings.
pub struct Brush {
    pub on: bool,
    pub radius: f32,
    pub soft: f32,
    pub erase: bool,
}

/// What ComfyUI has here.
pub struct Models {
    pub comfy: Result<Comfy, String>,
    /// Whether the picture model is complete.
    pub picture: Result<(), String>,
    pub picture_loras: Vec<LoraFile>,
    pub clip: Vec<ClipModel>,
    pub clip_loras: Vec<LoraFile>,
    pub wan: WanInventory,
    pub wan_loras: Vec<LoraFile>,
    pub v2v: V2vInventory,
    pub v2v_loras: Vec<LoraFile>,
}

impl Models {
    fn find(config: &Config) -> Self {
        let comfy = Comfy::find(&config.comfyui, &config.comfyui_models).map_err(|e| format!("{e:#}"));
        let Ok(c) = &comfy else {
            let why = comfy.as_ref().err().cloned().unwrap_or_default();
            return Self { picture: Err(why), comfy, picture_loras: vec![], clip: vec![], clip_loras: vec![], wan: WanInventory::default(), wan_loras: vec![], v2v: V2vInventory::default(), v2v_loras: vec![] };
        };
        let missing = c.missing();
        let (clip, wan, v2v) = (c.clip_models(), c.wan_inventory(), c.v2v_inventory());
        Self {
            picture: if missing.is_empty() { Ok(()) } else { Err(format!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}.", c.models.display(), missing.join(", "))) },
            picture_loras: c.loras(),
            clip_loras: clip.first().map(|m| c.loras_for(m.diffusion_model())).unwrap_or_default(),
            wan_loras: wan.backends.first().map(|b| c.wan_loras(b)).unwrap_or_default(),
            v2v_loras: v2v.backends.first().map(|b| c.v2v_loras(b)).unwrap_or_default(),
            clip,
            wan,
            v2v,
            comfy,
        }
    }
}

/// Something to look at, loaded when it is first asked for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Want {
    Thumb(PathBuf),
    /// So small that it only shows colours.
    Blur(PathBuf),
    /// A picture, or a video's frame at some milliseconds.
    Full(PathBuf, u64),
    /// A picture enlarged or shrunk to this size, to lie under another.
    Sized(PathBuf, (u32, u32)),
    Clip(PathBuf),
}

enum Look {
    Loading,
    Ready(Vec<Arc<egui::ColorImage>>, egui::TextureHandle, usize),
    Failed(String),
}

struct Looks {
    all: HashMap<Want, (Look, u64)>,
    waiting: Vec<Want>,
    loading: usize,
    turn: u64,
}

pub enum Msg {
    Tools(Result<Box<Tools>, String>),
    Models(Box<Models>),
    Opened(PathBuf, Result<Box<Media>, String>),
    Looked(Want, Result<Vec<Picture>, String>),
    /// Whether these requests may be done; they carry their painted masks by now.
    Checked(Vec<Request>, Result<(), String>),
    Progress(u64, Progress),
    /// None is cancelled.
    Done(u64, Option<Result<Box<Work>, String>>),
    Deleted(Vec<String>, Result<(), String>),
    Writing(Progress),
    /// A request, written out. None is cancelled.
    Written(Option<Result<String, String>>),
    Following(Progress),
    /// Where the painted thing is through the piece. None is cancelled.
    Followed(Option<Result<Box<Followed>, String>>),
    Drafting(Progress),
    /// A quick version of the film, to play. None is cancelled.
    Drafted(Option<Result<PathBuf, String>>),
    /// The user's clip for a shot, and how long it is.
    OwnClip(upscaler::studio::film::Spot, PathBuf, Result<Option<f64>, String>),
}

/// The rewriter at work on a request.
pub struct Writing {
    pub cancel: Cancel,
    pub stage: String,
    pub since: Instant,
    /// What it was asked to write out, and where that stands.
    prompt: String,
    field: Field,
}

/// The requests that can be written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Edit,
    Clip,
    Animate,
}

/// Looking for what was painted, through the piece of a video.
pub struct Following {
    pub cancel: Cancel,
    pub stage: String,
    pub since: Instant,
    of: Place,
}

/// What was asked to be followed. Another painting or piece needs another look.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    start: f64,
    duration: f64,
    mask: Option<PathBuf>,
    painted: Vec<u8>,
}

/// What was found, and the frame of it on show.
pub struct Found {
    of: Place,
    pub place: Followed,
    pub shown: Option<(u64, egui::TextureHandle)>,
}

pub enum Ask {
    Settings,
    Adult,
    Delete(Vec<String>),
    /// A film, by id and name.
    DeleteFilm(String, String),
}

pub struct App {
    ctx: egui::Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    config: Config,
    window: Option<Window>,
    pub tools: Option<Result<Tools, String>>,
    pub get_ffmpeg: upscaler::ui::ffmpeg::Getter,
    pub news: upscaler::ui::news::Notice,
    pub models: Option<Models>,
    /// The choices on the panels, and the settings proper.
    pub s: Settings,
    gallery: Option<Gallery>,
    pub works: Vec<Arc<Work>>,
    pub works_version: u64,
    works_changed: Option<SystemTime>,
    pub shown_cache: works::ShownCache,
    pub queue: Queue,
    /// Jobs from the last run wait until the user says so.
    pub paused: bool,
    pub running: Option<(u64, Cancel, Progress)>,
    pub writing: Option<Writing>,
    /// A request as the user wrote it, and written out.
    pub written: Option<(String, String)>,
    pub following: Option<Following>,
    pub found: Option<Found>,
    /// Finished and failed while nobody looked.
    unseen: (usize, usize),

    pub mode: Mode,
    pub create_kind: CreateKind,
    /// Optional starting picture for Storyboard mode (when not extending an existing clip).
    pub storyboard_source: Option<PathBuf>,
    /// Post-generation AI finishing options applied before saving into the gallery.
    pub finish: Finish,
    /// Shot index whose prompt field should take keyboard focus on the next frame (set by EXTEND).
    pub focus_shot_prompt: Option<usize>,
    pub picture: Option<Source>,
    pub video: Option<Source>,
    stages: HashMap<Mode, Stage>,
    pub view: compare::View,
    pub brush: Brush,
    pub takes: u8,
    pub keep_seed: bool,
    pub problem: Option<String>,
    pub ask: Option<Ask>,
    /// Private works the user has clicked to see.
    pub revealed: HashSet<String>,
    pub filter: works::Filter,
    pub search: String,
    /// Which one the gallery tells about.
    pub picked: Option<String>,
    /// The takes to keep, of those side by side.
    pub chosen: HashSet<String>,
    /// The films.
    pub room: film::Room,
    looks: Looks,
    pub last_frame: Option<(PathBuf, egui::TextureHandle)>,
    looked_for_mail: Instant,
    last_idle_check: Instant,
}

impl App {
    fn new(ctx: &egui::Context, window: Option<Window>) -> Self {
        let (tx, rx) = channel();
        let mut problem = None;
        let mut noted = |r: anyhow::Error| problem = Some(format!("{r:#}"));
        let config = Config::load(None).unwrap_or_else(|e| {
            noted(e);
            Config::default()
        });
        let mut s = Settings::load().unwrap_or_else(|e| {
            noted(e);
            Settings::default()
        });
        if s.storyboard.shots.is_empty() {
            s.storyboard.shots = vec![Shot::default(), Shot::default()];
        }
        let finish = s.finish;
        let queue = Queue::load().unwrap_or_else(|e| {
            noted(e);
            Queue::default()
        });
        let mut app = Self {
            ctx: ctx.clone(),
            tx,
            rx,
            config,
            window,
            tools: None,
            get_ffmpeg: Default::default(),
            news: Default::default(),
            models: None,
            s,
            gallery: Gallery::open(),
            works: Vec::new(),
            works_version: 0,
            works_changed: None,
            shown_cache: works::ShownCache::default(),
            paused: queue.waiting() > 0,
            queue,
            running: None,
            writing: None,
            written: None,
            following: None,
            found: None,
            unseen: (0, 0),
            mode: Mode::Create,
            create_kind: CreateKind::Picture,
            storyboard_source: None,
            finish,
            focus_shot_prompt: None,
            picture: None,
            video: None,
            stages: HashMap::new(),
            view: compare::View::default(),
            brush: Brush { on: false, radius: 0.05, soft: 0.3, erase: false },
            takes: 1,
            keep_seed: false,
            problem,
            ask: None,
            revealed: HashSet::new(),
            filter: works::Filter::All,
            search: String::new(),
            picked: None,
            chosen: HashSet::new(),
            room: film::Room::new(upscaler::studio::film::Films::open()),
            looks: Looks { all: HashMap::new(), waiting: Vec::new(), loading: 0, turn: 0 },
            last_frame: None,
            looked_for_mail: Instant::now(),
            last_idle_check: Instant::now(),
        };
        app.read_gallery();
        app.find_programs();
        app
    }

    fn spawn(&self, work: impl FnOnce(Sender<Msg>) + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let spawned = std::thread::Builder::new().name("cubiculum-work".into()).spawn(move || {
            work(tx);
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            tracing::error!("could not start a worker thread: {e}");
        }
    }

    /// Looks for FFmpeg, and for ComfyUI with its models.
    pub fn find_programs(&self) {
        let config = self.config.clone();
        self.spawn(move |tx| {
            let _ = tx.send(Msg::Tools(Tools::find(&config).map(Box::new).map_err(|e| format!("{e:#}"))));
            let _ = tx.send(Msg::Models(Box::new(Models::find(&config))));
        });
    }

    fn read_gallery(&mut self) {
        let Some(g) = &self.gallery else { return };
        let changed = g.changed();
        if changed == self.works_changed && changed.is_some() {
            return;
        }
        match g.all() {
            Ok(all) => {
                self.works = all.into_iter().map(Arc::new).collect();
                self.room.look_again();
                self.works_version = self.works_version.wrapping_add(1);
            }
            Err(e) => self.problem = Some(format!("{e:#}")),
        }
        self.works_changed = changed;
    }

    pub fn work(&self, id: &str) -> Option<&Arc<Work>> {
        self.works.iter().find(|w| w.id == id && (self.s.adult || !w.adult))
    }

    pub fn is_private_path(&self, path: &Path) -> bool {
        if self.works.iter().any(|w| w.adult && w.file == path) {
            return true;
        }
        path_in_dir(path, &self.s.folder().join("Private"))
    }

    pub fn request_uses_private_path(&self, request: &Request) -> bool {
        request.source.as_deref().into_iter().chain(request.task.inputs()).any(|p| self.is_private_path(p))
    }

    /// Turns adult mode off and purges any private work IDs, paths, refs, and cached private
    /// textures from active UI state so nothing leaks after `TURN OFF`.
    pub fn turn_off_adult(&mut self) {
        self.s.adult = false;
        self.problem = self.room.close();
        self.revealed.clear();

        let private_ids: HashSet<String> = self.works.iter().filter(|w| w.adult).map(|w| w.id.clone()).collect();
        for stage in self.stages.values_mut() {
            match stage {
                Stage::Work(id) if private_ids.contains(id) => *stage = Stage::Source,
                Stage::Side(ids) => {
                    ids.retain(|id| !private_ids.contains(id));
                    match ids.as_slice() {
                        [] => *stage = Stage::Source,
                        [one] => *stage = Stage::Work(one.clone()),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if self.picked.as_ref().is_some_and(|id| private_ids.contains(id)) {
            self.picked = None;
        }
        self.chosen.retain(|id| !private_ids.contains(id));

        if self.picture.as_ref().is_some_and(|s| self.is_private_path(&s.path)) {
            self.picture = None;
            self.s.edit.mask = None;
            self.s.edit.area = None;
        }
        if self.video.as_ref().is_some_and(|s| self.is_private_path(&s.path)) {
            self.video = None;
            self.s.edit_video.mask = None;
            self.found = None;
        }
        if self.storyboard_source.as_deref().is_some_and(|p| self.is_private_path(p)) {
            self.storyboard_source = None;
        }
        if self.s.storyboard.prepend_clip.as_deref().is_some_and(|p| self.is_private_path(p)) {
            self.s.storyboard.prepend_clip = None;
        }
        let private_dir = self.s.folder().join("Private");
        let private_files: HashSet<PathBuf> = self.works.iter().filter(|w| w.adult).map(|w| w.file.clone()).collect();
        let is_priv = |p: &Path| private_files.contains(p) || path_in_dir(p, &private_dir);

        self.s.edit.refs.retain(|p| !is_priv(p));
        self.s.picture.refs.retain(|p| !is_priv(p));
        if self.s.animate.end_frame.as_deref().is_some_and(is_priv) {
            self.s.animate.end_frame = None;
        }
        if self.s.edit_video.ref_image.as_deref().is_some_and(is_priv) {
            self.s.edit_video.ref_image = None;
        }
        for shot in &mut self.s.storyboard.shots {
            if shot.end_frame.as_deref().is_some_and(is_priv) {
                shot.end_frame = None;
            }
        }
        if self.last_frame.as_ref().is_some_and(|(p, _)| is_priv(p)) {
            self.last_frame = None;
        }
        self.looks.all.retain(|w, _| {
            let p = match w {
                Want::Thumb(p) | Want::Blur(p) | Want::Full(p, _) | Want::Sized(p, _) | Want::Clip(p) => p,
            };
            !is_priv(p)
        });
        if self.filter == works::Filter::Private {
            self.filter = works::Filter::All;
        }
        self.works_version = self.works_version.wrapping_add(1);
    }

    pub fn hidden(&self, w: &Work) -> bool {
        w.adult && !self.revealed.contains(&w.id)
    }

    pub fn stage(&self) -> Stage {
        self.stages.get(&self.mode).cloned().unwrap_or_default()
    }

    pub fn set_stage(&mut self, stage: Stage) {
        self.view = compare::View::default();
        self.chosen.clear();
        self.stages.insert(self.mode, stage);
    }

    /// What the current mode works on.
    pub fn source(&self) -> Option<&Source> {
        match self.mode {
            Mode::Edit | Mode::Animate => self.picture.as_ref(),
            Mode::EditVideo => self.video.as_ref(),
            Mode::Create | Mode::Film | Mode::Gallery => None,
        }
    }

    pub fn source_mut(&mut self) -> Option<&mut Source> {
        match self.mode {
            Mode::Edit | Mode::Animate => self.picture.as_mut(),
            Mode::EditVideo => self.video.as_mut(),
            Mode::Create | Mode::Film | Mode::Gallery => None,
        }
    }

    /// Opens the first file; more pictures become references of the edit.
    fn open(&mut self, files: Vec<PathBuf>) {
        if self.mode == Mode::Film && self.room.open.is_some() {
            self.drop_on_film(files.into_iter().filter(|p| upscaler::media::is_media_file(p)).collect());
            return;
        }
        let mut files = files.into_iter().filter(|p| upscaler::media::is_media_file(p));
        let Some(first) = files.next() else { return };
        let is_picture = is_picture(&first);
        if self.mode == Mode::Create && self.create_kind == CreateKind::Storyboard {
            if is_picture {
                self.storyboard_source = Some(first);
                self.s.storyboard.prepend_clip = None;
            } else {
                self.s.storyboard.prepend_clip = Some(first);
                self.storyboard_source = None;
                if self.s.storyboard.shots.is_empty() {
                    self.s.storyboard.shots.push(Shot::default());
                }
            }
            self.problem = None;
            return;
        }
        if !is_picture {
            self.mode = Mode::EditVideo;
        } else if !matches!(self.mode, Mode::Edit | Mode::Animate) {
            self.mode = Mode::Edit;
        }
        self.work_on(first);
        if is_picture && self.mode == Mode::Edit {
            let room = edit::MAX_REFS.saturating_sub(self.s.edit.refs.len());
            self.s.edit.refs.extend(files.filter(|p| self::is_picture(p)).take(room));
        }
    }

    /// Makes `path` what the current mode works on.
    pub fn work_on(&mut self, path: PathBuf) {
        // Going on from what was made for a shot is still for that shot.
        let same_shot = |spot| self.works.iter().any(|w| w.file == path && w.film.as_ref() == Some(spot));
        if !self.room.for_shot.as_ref().is_some_and(|(spot, _)| self.mode == Mode::Edit && same_shot(spot)) {
            self.room.for_shot = None;
        }
        let source = Some(Source::new(path.clone()));
        if self.mode == Mode::EditVideo {
            self.video = source;
            self.s.edit_video.start = 0.0;
            self.s.edit_video.mask = None;
            self.found = None;
        } else {
            self.picture = source;
            self.s.edit.mask = None;
            self.s.edit.area = None;
            self.s.edit.refs.clear();
        }
        self.brush.on = false;
        self.problem = None;
        self.set_stage(Stage::Source);
        self.probe(path);
    }

    fn probe(&self, path: PathBuf) {
        let Some(Ok(tools)) = self.tools.clone() else { return };
        self.spawn(move |tx| {
            let media = Media::probe(&tools, &path).map(Box::new).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Opened(path, media));
        });
    }

    /// Whether the active panel produces a video clip rather than a still picture.
    pub fn current_is_clip(&self) -> bool {
        matches!(
            (self.mode, self.create_kind),
            (Mode::Create, CreateKind::Clip | CreateKind::Storyboard) | (Mode::Animate | Mode::EditVideo | Mode::Film, _)
        )
    }

    /// Finish options normalized for the target media kind (strips `smooth` for pictures).
    pub fn active_finish(&self, is_clip: bool) -> Finish {
        self.finish.for_kind(is_clip)
    }

    /// One-click clip extension: switches to Create -> Storyboard with `w` prepended and 1 fresh shot.
    pub fn extend_work(&mut self, w: &Work) {
        self.mode = Mode::Create;
        self.create_kind = CreateKind::Storyboard;
        if w.adult {
            self.revealed.insert(w.id.clone());
        }
        self.storyboard_source = None;
        let (resolution, quality, seed) = match &w.task {
            Task::Clip(c) => (c.resolution, c.quality, c.seed.wrapping_add(1)),
            Task::Animate(c) => (c.resolution, c.quality, c.seed.wrapping_add(1)),
            Task::EditVideo(c) => (c.resolution, c.quality, c.seed.wrapping_add(1)),
            Task::Storyboard(c) => (c.resolution, c.quality, c.seed.wrapping_add(c.shots.len().max(1) as u64)),
            _ => (self.s.storyboard.resolution, self.s.storyboard.quality, self.s.storyboard.seed.wrapping_add(1)),
        };
        self.s.storyboard.prepend_clip = Some(w.file.clone());
        self.s.storyboard.shots = vec![Shot { prompt: String::new(), length: upscaler::animate::Length::S3, end_frame: None }];
        self.s.storyboard.resolution = resolution;
        self.s.storyboard.quality = quality;
        self.s.storyboard.seed = seed;
        self.focus_shot_prompt = Some(0);
        self.brush.on = false;
        self.problem = None;
        self.set_stage(Stage::Work(w.id.clone()));
    }

    /// Whether the faster picture model is there.
    pub fn has_turbo(&self) -> bool {
        self.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).is_some_and(Comfy::has_turbo)
    }

    /// What the panel asks for, once per take. The painted mask goes with it.
    pub fn requests(&self) -> Result<Vec<Request>, String> {
        let mut source = self.source().map(|s| s.path.clone());
        let (task, is_clip) = match (self.mode, self.create_kind) {
            (Mode::Create, CreateKind::Picture) => (Task::Picture(self.s.picture.clone()), false),
            (Mode::Create, CreateKind::Clip) => (Task::Clip(self.s.clip.clone()), true),
            (Mode::Create, CreateKind::Storyboard) => {
                self.s.storyboard.validate().map_err(|e| format!("{e:#}"))?;
                source = if self.s.storyboard.prepend_clip.is_some() { None } else { self.storyboard_source.clone() };
                (Task::Storyboard(self.s.storyboard.clone()), true)
            }
            (Mode::Edit, _) => (Task::Edit(self.s.edit.clone()), false),
            (Mode::Animate, _) => (Task::Animate(self.s.animate.clone()), true),
            (Mode::EditVideo, _) => (Task::EditVideo(self.s.edit_video.clone()), true),
            (Mode::Gallery | Mode::Film, _) => return Err(String::new()),
        };
        if self.mode != Mode::Create && source.is_none() {
            return Err(if self.mode == Mode::EditVideo { "Open a video first." } else { "Open a picture first." }.into());
        }
        let filling = matches!(&task, Task::Edit(c) if c.area.is_some());
        if !matches!(&task, Task::Storyboard(_)) && task.prompt().trim().is_empty() && !filling {
            return Err("Say what you want first.".into());
        }
        let group = (self.takes > 1).then(library::new_key);
        let seed = task.seed().unwrap_or(0);
        let finish = self.active_finish(is_clip);
        let film = self.room.for_shot.as_ref().filter(|_| self.mode == Mode::Edit).map(|(spot, _)| spot.clone());
        Ok((0..self.takes)
            .map(|n| {
                let mut task = task.clone();
                task.set_seed(seed.wrapping_add(n.into()));
                Request { task, source: source.clone(), group: group.clone(), finish, film: film.clone() }
            })
            .collect())
    }

    pub fn run_panel(&mut self) {
        let requests = match self.requests() {
            Ok(r) => r,
            Err(why) => {
                self.problem = Some(why);
                return;
            }
        };
        let mask = self.source().and_then(|s| s.mask.as_ref()).map(|p| p.mask.clone()).filter(|m| !m.is_empty());
        if !self.keep_seed {
            let n = u64::from(self.takes);
            match (self.mode, self.create_kind) {
                (Mode::Create, CreateKind::Picture) => self.s.picture.seed = self.s.picture.seed.wrapping_add(n),
                (Mode::Create, CreateKind::Clip) => self.s.clip.seed = self.s.clip.seed.wrapping_add(n),
                (Mode::Create, CreateKind::Storyboard) => self.s.storyboard.seed = self.s.storyboard.seed.wrapping_add(n),
                (Mode::Edit, _) => self.s.edit.seed = self.s.edit.seed.wrapping_add(n),
                (Mode::Animate, _) => self.s.animate.seed = self.s.animate.seed.wrapping_add(n),
                (Mode::EditVideo, _) => self.s.edit_video.seed = self.s.edit_video.seed.wrapping_add(n),
                (Mode::Gallery | Mode::Film, _) => {}
            }
        }
        self.brush.on = false;
        self.save_settings();
        self.add(requests, mask);
    }

    /// Checks requests and puts them in the queue. `mask` is saved first and goes with them.
    pub fn add(&mut self, mut requests: Vec<Request>, mask: Option<Mask>) {
        self.problem = None;
        let Some(Ok(tools)) = self.tools.clone() else {
            self.problem = Some("FFmpeg isn't ready yet.".into());
            return;
        };
        let comfy = self.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).cloned();
        let (gallery, adult) = (self.gallery.clone(), self.s.adult);
        self.spawn(move |tx| {
            let result = (|| {
                if let (Some(mask), Some(dir)) = (mask, studio::masks_dir()) {
                    let to = dir.join(format!("{}.png", library::new_key()));
                    mask.save(&tools, &to)?;
                    for r in &mut requests {
                        match &mut r.task {
                            Task::Edit(c) => c.mask = Some(to.clone()),
                            Task::EditVideo(c) => c.mask = Some(to.clone()),
                            _ => {}
                        }
                    }
                }
                let works = gallery.map_or_else(|| Ok(Vec::new()), |g| g.all())?;
                // Takes only differ in their seed; the shots of a film are requests of their own.
                let different = requests.iter().enumerate().filter(|(n, r)| *n == 0 || r.film.is_some());
                for (_, r) in different {
                    studio::allowed(r, &studio::lineage(r, &works), comfy.as_ref(), adult)?;
                }
                anyhow::Ok(())
            })();
            let _ = tx.send(Msg::Checked(requests, result.map_err(|e| format!("{e:#}"))));
        });
    }

    pub fn save_settings(&mut self) {
        self.s.finish = self.finish;
        let s = self.s.clone().without_content();
        if let Err(e) = Settings::change(|now| *now = s) {
            self.problem = Some(format!("{e:#}"));
        }
    }

    pub fn save_queue(&mut self) {
        if let Err(e) = self.queue.save() {
            self.problem = Some(format!("The queue couldn't be saved: {e:#}"));
        }
    }

    /// Starts the next job, if nothing runs.
    fn go_on(&mut self) {
        if self.paused || self.running.is_some() || self.writing.is_some() || self.following.is_some() || self.models.is_none() {
            return;
        }
        let (Some(Ok(tools)), Some(gallery)) = (self.tools.clone(), self.gallery.clone()) else { return };
        let Some(job) = self.queue.start_next() else { return };
        self.save_queue();
        let cancel = Cancel::default();
        self.running = Some((job.id, cancel.clone(), Progress { stage: "Starting".into(), ..Progress::default() }));
        let comfy = self.models.as_ref().map(|m| m.comfy.clone()).unwrap_or_else(|| Err(String::new()));
        let (scratch, folder, adult) = (job::scratch_dir(&self.config.work_dir), self.s.folder(), self.s.adult);
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let s = Studio { tools: &tools, comfy: comfy.as_ref().map_err(String::as_str), scratch: &scratch, gallery: &gallery, folder: &folder, adult };
            let result = studio::run(&s, &job.request, &cancel, &mut |p| {
                let _ = tx.send(Msg::Progress(job.id, p));
                ctx.request_repaint();
            });
            let result = match result {
                Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
                r => Some(r.map(Box::new).map_err(|e| format!("{e:#}"))),
            };
            let _ = tx.send(Msg::Done(job.id, result));
        });
    }

    /// The request on show that can be written out.
    pub fn field(&self) -> Option<Field> {
        match self.mode {
            Mode::Edit => Some(Field::Edit),
            Mode::Animate => Some(Field::Animate),
            Mode::Create if self.create_kind == CreateKind::Clip => Some(Field::Clip),
            _ => None,
        }
    }

    pub fn text(&mut self, field: Field) -> &mut String {
        match field {
            Field::Edit => &mut self.s.edit.prompt,
            Field::Clip => &mut self.s.clip.prompt,
            Field::Animate => &mut self.s.animate.prompt,
        }
    }

    /// Has the rewriter write out the request, into the same field.
    pub fn write_out(&mut self) {
        let Some(field) = self.field() else { return };
        if self.writing.is_some() || self.following.is_some() || self.running.is_some() {
            return;
        }
        let request = match self.requests() {
            Ok(mut r) => r.swap_remove(0),
            Err(why) => {
                self.problem = Some(why);
                return;
            }
        };
        let (Some(Ok(tools)), Some(gallery), Some(models)) = (self.tools.clone(), self.gallery.clone(), &self.models) else { return };
        self.problem = None;
        let cancel = Cancel::default();
        self.writing = Some(Writing { cancel: cancel.clone(), stage: "Starting".into(), since: Instant::now(), prompt: request.task.prompt().to_string(), field });
        let comfy = models.comfy.clone();
        let (scratch, folder, adult) = (job::scratch_dir(&self.config.work_dir), self.s.folder(), self.s.adult);
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let s = Studio { tools: &tools, comfy: comfy.as_ref().map_err(String::as_str), scratch: &scratch, gallery: &gallery, folder: &folder, adult };
            let result = studio::write_out(&s, &request, &cancel, &mut |p| {
                let _ = tx.send(Msg::Writing(p));
                ctx.request_repaint();
            });
            let result = match result {
                Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
                r => Some(r.map_err(|e| format!("{e:#}"))),
            };
            let _ = tx.send(Msg::Written(result));
        });
    }

    /// What there is to follow now, if anything is painted.
    pub fn place(&self) -> Option<Place> {
        let c = &self.s.edit_video;
        let painted = self.video.as_ref().and_then(|s| s.mask.as_ref()).map(|p| &p.mask).filter(|m| !m.is_empty()).map(|m| m.amount.clone()).unwrap_or_default();
        (c.follow && (!painted.is_empty() || c.mask.is_some())).then(|| Place { start: c.start, duration: c.duration, mask: c.mask.clone().filter(|_| painted.is_empty()), painted })
    }

    /// What was found for the painting and the piece as they are now.
    pub fn found_now(&mut self) -> Option<&mut Found> {
        let now = self.place()?;
        self.found.as_mut().filter(|f| f.of == now)
    }

    /// Looks where the painted thing goes, before anything is edited.
    pub fn follow(&mut self) {
        if self.writing.is_some() || self.following.is_some() || self.running.is_some() {
            return;
        }
        let (Some(of), Some(source)) = (self.place(), self.video.as_ref().map(|s| s.path.clone())) else { return };
        let (Some(Ok(tools)), Some(gallery), Some(models)) = (self.tools.clone(), self.gallery.clone(), &self.models) else { return };
        self.problem = None;
        self.found = None;
        self.brush.on = false;
        let cancel = Cancel::default();
        self.following = Some(Following { cancel: cancel.clone(), stage: "Starting".into(), since: Instant::now(), of });
        let mask = self.video.as_ref().and_then(|s| s.mask.as_ref()).map(|p| p.mask.clone()).filter(|m| !m.is_empty());
        let comfy = models.comfy.clone();
        let mut c = self.s.edit_video.clone();
        let (scratch, folder, adult) = (job::scratch_dir(&self.config.work_dir), self.s.folder(), self.s.adult);
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let s = Studio { tools: &tools, comfy: comfy.as_ref().map_err(String::as_str), scratch: &scratch, gallery: &gallery, folder: &folder, adult };
            let result = (|| {
                let mut drawn = None;
                if let Some(mask) = mask {
                    std::fs::create_dir_all(&scratch)?;
                    let to = scratch.join(format!("paint-{}.png", library::new_key()));
                    mask.save(&tools, &to)?;
                    c.mask = Some(to.clone());
                    drawn = Some(to);
                }
                let request = Request { task: Task::EditVideo(c), source: Some(source), group: None, finish: Default::default(), film: None };
                let found = studio::follow(&s, &request, &cancel, &mut |p| {
                    let _ = tx.send(Msg::Following(p));
                    ctx.request_repaint();
                });
                if let Some(f) = drawn {
                    let _ = std::fs::remove_file(f);
                }
                found
            })();
            let result = match result {
                Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
                r => Some(r.map(|(_, place)| Box::new(place)).map_err(|e| format!("{e:#}"))),
            };
            let _ = tx.send(Msg::Followed(result));
        });
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Tools(t) => {
                    self.tools = Some(t.map(|t| *t));
                    let waiting: Vec<PathBuf> = [&self.picture, &self.video].into_iter().flatten().filter(|s| s.media.is_none()).map(|s| s.path.clone()).collect();
                    waiting.into_iter().for_each(|p| self.probe(p));
                }
                Msg::Models(m) => self.models = Some(*m),
                Msg::Opened(path, media) => {
                    for s in [&mut self.picture, &mut self.video].into_iter().flatten().filter(|s| s.path == path) {
                        match &media {
                            Ok(m) => s.media = Some(Arc::new((**m).clone())),
                            Err(e) => s.error = Some(e.clone()),
                        }
                    }
                }
                Msg::Looked(want, result) => self.looked(want, result),
                Msg::Checked(_, Err(why)) => {
                    self.room.asking = false;
                    self.problem = Some(why);
                }
                Msg::Checked(requests, Ok(())) => {
                    self.room.asking = false;
                    for r in requests {
                        // Asked for again, so that it failed before is no longer news.
                        let same = |o: &Request| o.film.is_some() && o.film == r.film && o.task.makes_clip() == r.task.makes_clip();
                        self.queue.jobs.retain(|j| !(matches!(j.state, State::Failed(_)) && same(&j.request)));
                        self.queue.add(r);
                    }
                    self.save_queue();
                }
                Msg::Progress(id, p) => {
                    if let Some((running, _, now)) = &mut self.running
                        && *running == id
                    {
                        *now = p;
                    }
                }
                Msg::Done(id, result) => self.done(id, result),
                Msg::Writing(p) => {
                    if let Some(w) = self.writing.as_mut().filter(|w| !w.cancel.is_cancelled()) {
                        w.stage = p.stage;
                    }
                }
                Msg::Written(result) => {
                    let Some(Writing { prompt: asked, field, .. }) = self.writing.take() else { continue };
                    match result {
                        // The request may be another one by now.
                        Some(Ok(text)) if *self.text(field) == asked => {
                            self.text(field).clone_from(&text);
                            self.written = Some((asked, text));
                        }
                        Some(Err(why)) => self.problem = Some(why),
                        _ => {}
                    }
                }
                Msg::Following(p) => {
                    if let Some(f) = self.following.as_mut().filter(|f| !f.cancel.is_cancelled()) {
                        f.stage = p.stage;
                    }
                }
                Msg::Followed(result) => {
                    let Some(Following { of, .. }) = self.following.take() else { continue };
                    match result {
                        Some(Ok(place)) => self.found = Some(Found { of, place: *place, shown: None }),
                        Some(Err(why)) => self.problem = Some(why),
                        None => {}
                    }
                }
                Msg::Drafting(p) => {
                    if let Some(d) = self.room.draft.as_mut().filter(|d| !d.cancel.is_cancelled()) {
                        d.stage = p.stage;
                    }
                }
                Msg::Drafted(result) => self.drafted(result),
                Msg::OwnClip(spot, path, found) => self.own_clip(&spot, path, found),
                Msg::Deleted(ids, result) => {
                    if let Err(why) = result {
                        self.problem = Some(why);
                    }
                    self.read_gallery();
                    for stage in self.stages.values_mut() {
                        match stage {
                            Stage::Work(id) if ids.contains(id) => *stage = Stage::Source,
                            Stage::Side(shown) => {
                                shown.retain(|id| !ids.contains(id));
                                match shown.as_slice() {
                                    [] => *stage = Stage::Source,
                                    [one] => *stage = Stage::Work(one.clone()),
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn done(&mut self, id: u64, result: Option<Result<Box<Work>, String>>) {
        self.running = None;
        match result {
            None => self.queue.remove(id),
            Some(Err(why)) => {
                self.unseen.1 += 1;
                self.queue.finished(id, Some(why));
            }
            Some(Ok(work)) => {
                self.unseen.0 += 1;
                self.queue.finished(id, None);
                self.read_gallery();
                self.show_new(*work);
            }
        }
        self.save_queue();
        if self.queue.waiting() == 0 || self.paused {
            let (done, failed) = std::mem::take(&mut self.unseen);
            if !self.ctx.input(|i| i.viewport().focused.unwrap_or(i.focused))
                && let Some((title, text)) = notify::summary(done, failed)
                && !cfg!(test)
            {
                self.spawn(move |_| notify::show(studio::APP_NAME, &title, &text));
            }
        }
    }

    /// Shows what was just made, unless the user is in the middle of painting there.
    fn show_new(&mut self, work: Work) {
        self.room.made(&work);
        // A shot's picture or clip shows up in its film.
        if work.film.as_ref().is_some_and(|s| !s.shot.is_empty()) && !matches!(work.task, Task::Edit(_)) {
            return;
        }
        let mode = Mode::of(&work.task);
        if mode == self.mode && self.brush.on {
            return;
        }
        let takes: Vec<String> = match &work.group {
            Some(g) => self.works.iter().filter(|w| w.group.as_ref() == Some(g)).map(|w| w.id.clone()).collect(),
            None => vec![],
        };
        let stage = if takes.len() > 1 { Stage::Side(takes) } else { Stage::Work(work.id) };
        if mode == self.mode {
            self.view = compare::View::default();
        }
        self.stages.insert(mode, stage);
    }

    pub fn cancel(&mut self, id: u64) {
        match &mut self.running {
            Some((running, cancel, p)) if *running == id => {
                cancel.cancel();
                p.stage = "Stopping".into();
            }
            _ => {
                self.queue.remove(id);
                self.save_queue();
            }
        }
    }

    pub fn update_work(&mut self, id: &str, f: impl FnOnce(&mut Work)) {
        if let Some(Err(e)) = self.gallery.as_ref().map(|g| g.update(id, f)) {
            self.problem = Some(format!("{e:#}"));
        }
        self.read_gallery();
    }

    /// Opens a result in Upscaler, in the window it has or a new one.
    pub fn send_to_upscaler(&mut self, file: &Path) {
        let program = std::env::current_exe().map(|p| p.with_file_name("upscaler-gui.exe")).unwrap_or_default();
        let sent = upscaler::prefs::data_dir().ok_or_else(|| anyhow::anyhow!("There is no settings folder.")).and_then(|d| handover::open_in(&d, &program, &[file.to_path_buf()]));
        if let Err(e) = sent {
            self.problem = Some(format!("Upscaler didn't open: {e:#}"));
        }
    }

    /// Puts the files in the Recycle Bin in a single batch shell call and takes the works off the list.
    pub fn delete(&mut self, ids: Vec<String>) {
        let Some(gallery) = self.gallery.clone() else { return };
        let files: Vec<(String, PathBuf)> = ids.iter().filter_map(|id| self.work(id)).map(|w| (w.id.clone(), w.file.clone())).collect();
        self.spawn(move |tx| {
            let paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
            let there: Vec<bool> = paths.iter().map(|p| p.exists()).collect();
            let mut gone = Vec::new();
            let result = match shell::recycle_many(&paths) {
                Ok(()) => {
                    let mut res = Ok(());
                    for (id, _) in files {
                        match gallery.forget(&id).map_err(|e| format!("{e:#}")) {
                            Ok(()) => gone.push(id),
                            Err(e) => res = Err(e),
                        }
                    }
                    res
                }
                Err(e) => {
                    // Some may be in the Recycle Bin all the same.
                    for (id, _) in files.into_iter().zip(there).filter(|((_, p), there)| *there && !p.exists()).map(|(f, _)| f) {
                        if gallery.forget(&id).is_ok() {
                            gone.push(id);
                        }
                    }
                    Err(e)
                }
            };
            let _ = tx.send(Msg::Deleted(gone, result));
        });
    }

    /// Puts a work's settings back on the panels, to change and run again.
    pub fn use_settings(&mut self, w: &Work) {
        let source = w.source.clone().filter(|p| p.is_file());
        match &w.task {
            Task::Picture(c) => (self.mode, self.create_kind, self.s.picture) = (Mode::Create, CreateKind::Picture, c.clone()),
            Task::Clip(c) => (self.mode, self.create_kind, self.s.clip) = (Mode::Create, CreateKind::Clip, c.clone()),
            Task::Storyboard(c) => {
                self.mode = Mode::Create;
                self.create_kind = CreateKind::Storyboard;
                self.s.storyboard = c.clone();
                if self.s.storyboard.shots.is_empty() {
                    self.s.storyboard.shots.push(Shot::default());
                }
                self.storyboard_source = if c.prepend_clip.is_some() { None } else { source.clone() };
            }
            Task::Edit(_) => self.mode = Mode::Edit,
            Task::Animate(_) => self.mode = Mode::Animate,
            Task::EditVideo(_) => self.mode = Mode::EditVideo,
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => return,
        }
        self.finish = w.finishing();
        if self.mode == Mode::Create {
            self.set_stage(Stage::Source);
        } else {
            match source {
                Some(p) => self.work_on(p),
                None => self.set_stage(Stage::Source),
            }
        }
        match &w.task {
            Task::Edit(c) => self.s.edit = c.clone(),
            Task::Animate(c) => self.s.animate = c.clone(),
            Task::EditVideo(c) => self.s.edit_video = c.clone(),
            _ => {}
        }
    }

    /// The same again with another seed.
    pub fn another_take(&mut self, w: &Work) {
        let mut task = w.task.clone();
        // Past every seed this request was made with before.
        let used = self.works.iter().filter(|o| {
            let mut other = o.task.clone();
            other.set_seed(w.task.seed().unwrap_or(0));
            other == w.task && o.source == w.source
        });
        let next = used.filter_map(|o| o.task.seed()).max().unwrap_or(0).wrapping_add(1);
        task.set_seed(next);
        let finish = w.finishing().for_kind(w.is_clip());
        self.add(vec![Request { task, source: w.source.clone(), group: None, finish, film: w.film.clone() }], None);
    }

    /// A picture or frame to show. Asks for it the first time, and gives None until it is here.
    pub fn look(&mut self, want: &Want) -> Option<egui::TextureHandle> {
        self.looks.turn += 1;
        let turn = self.looks.turn;
        if let Some((look, used)) = self.looks.all.get_mut(want) {
            *used = turn;
            return match look {
                Look::Ready(_, t, _) => Some(t.clone()),
                Look::Loading | Look::Failed(_) => None,
            };
        }
        self.looks.all.insert(want.clone(), (Look::Loading, turn));
        self.looks.waiting.push(want.clone());
        self.load_next();
        None
    }

    pub fn look_failed(&self, want: &Want) -> Option<&str> {
        match self.looks.all.get(want) {
            Some((Look::Failed(why), _)) => Some(why),
            _ => None,
        }
    }

    /// The frame of a clip for now, going round.
    pub fn play(&mut self, want: &Want, seconds: f64, now: f64) -> Option<egui::TextureHandle> {
        let _ready = self.look(want)?;
        let Some((Look::Ready(frames, texture, shown), _)) = self.looks.all.get_mut(want) else { return None };
        let every = (seconds / frames.len().max(1) as f64).max(0.01);
        let at = (now / every) as usize % frames.len().max(1);
        if at != *shown
            && let Some(f) = frames.get(at)
        {
            texture.set(f.clone(), egui::TextureOptions::LINEAR);
            *shown = at;
        }
        self.ctx.request_repaint_after(Duration::from_secs_f64(every));
        Some(texture.clone())
    }

    fn load_next(&mut self) {
        let Some(Ok(tools)) = self.tools.clone() else { return };
        while self.looks.loading < 3 {
            // The latest wish first: it is what is on screen now.
            let Some(want) = self.looks.waiting.pop() else { return };
            // A scrubbed video leaves frames behind that nobody waits for.
            if let Want::Full(path, _) = &want {
                let stale: Vec<Want> = self.looks.waiting.iter().filter(|w| matches!(w, Want::Full(p, _) if p == path)).cloned().collect();
                self.looks.waiting.retain(|w| !stale.contains(w));
                stale.iter().for_each(|w| drop(self.looks.all.remove(w)));
            }
            self.looks.loading += 1;
            let tools = tools.clone();
            let want_path = match &want {
                Want::Thumb(p) | Want::Blur(p) | Want::Full(p, _) | Want::Sized(p, _) | Want::Clip(p) => p,
            };
            let known_media = [&self.video, &self.picture]
                .into_iter()
                .flatten()
                .find(|s| s.path == *want_path)
                .and_then(|s| s.media.clone());
            self.spawn(move |tx| {
                let result = load(&tools, &want, known_media.as_deref()).map_err(|e| format!("{e:#}"));
                let _ = tx.send(Msg::Looked(want, result));
            });
        }
    }

    fn looked(&mut self, want: Want, result: Result<Vec<Picture>, String>) {
        self.looks.loading -= 1;
        let look = match result {
            Ok(pictures) => {
                // Consume each Picture as it converts so raw RGBA buffers drop instead of doubling peak RAM.
                let mut images: Vec<Arc<egui::ColorImage>> = Vec::with_capacity(pictures.len());
                for p in pictures {
                    images.push(Arc::new(egui::ColorImage::from_rgba_unmultiplied([p.width as usize, p.height as usize], &p.rgba)));
                }
                match images.first() {
                    Some(first) => {
                        let texture = self.ctx.load_texture(format!("{want:?}"), first.clone(), egui::TextureOptions::LINEAR);
                        if let Want::Full(path, _) = &want {
                            self.last_frame = Some((path.clone(), texture.clone()));
                        }
                        Look::Ready(if images.len() > 1 { images } else { vec![] }, texture, 0)
                    }
                    None => Look::Failed("There is nothing in it.".into()),
                }
            }
            Err(e) => Look::Failed(e),
        };
        self.looks.turn += 1;
        self.looks.all.insert(want, (look, self.looks.turn));
        self.forget_looks();
        self.load_next();
    }

    /// Lets go of what wasn't looked at for longest. Clips and full pictures are large.
    fn forget_looks(&mut self) {
        type Kind = fn(&Want) -> bool;
        let kinds: [(Kind, usize); 3] = [(|w| matches!(w, Want::Clip(_)), 6), (|w| matches!(w, Want::Full(..) | Want::Sized(..)), 14), (|w| matches!(w, Want::Thumb(_) | Want::Blur(_)), 400)];
        for (kind, most) in kinds {
            let mut found: Vec<(u64, Want)> = self.looks.all.iter().filter(|(w, (l, _))| kind(w) && !matches!(l, Look::Loading)).map(|(w, (_, used))| (*used, w.clone())).collect();
            found.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
            for (_, w) in found.into_iter().skip(most) {
                self.looks.all.remove(&w);
            }
        }
    }

    /// Mail from a second start or from Upscaler, what the command line added, and idle ComfyUI shutdown.
    fn look_around(&mut self) {
        self.ctx.request_repaint_after(handover::LOOK);
        if self.last_idle_check.elapsed() >= Duration::from_secs(30) && self.running.is_none() && self.writing.is_none() && self.following.is_none() {
            self.last_idle_check = Instant::now();
            self.spawn(|_| upscaler::comfy::stop_if_idle(Duration::from_secs(300)));
        }
        if self.looked_for_mail.elapsed() < handover::LOOK {
            return;
        }
        self.looked_for_mail = Instant::now();
        self.read_gallery();
        if let Some(files) = self.window.as_ref().and_then(Window::take) {
            self.open(files);
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }
}

pub fn is_picture(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| upscaler::media::IMAGE_EXTENSIONS.iter().any(|i| i.eq_ignore_ascii_case(e)))
}

fn path_in_dir(path: &Path, dir: &Path) -> bool {
    if path.starts_with(dir) {
        return true;
    }
    #[cfg(windows)]
    {
        let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
        let p = norm(path);
        let d = norm(dir);
        p == d || p.strip_prefix(&d).is_some_and(|rest| rest.starts_with('\\'))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn load(tools: &Tools, want: &Want, known_media: Option<&Media>) -> anyhow::Result<Vec<Picture>> {
    let path = match want {
        Want::Thumb(p) | Want::Blur(p) | Want::Full(p, _) | Want::Sized(p, _) | Want::Clip(p) => p,
    };
    let probed;
    let media = match known_media {
        Some(m) => m,
        None => {
            probed = Media::probe(tools, path)?;
            &probed
        }
    };
    Ok(match want {
        Want::Thumb(_) if media.is_image() => vec![preview::thumbnail(tools, media, 320, 240)?],
        Want::Thumb(_) => vec![preview::frame(tools, media, media.duration.unwrap_or(0.0) * 0.1, 320)?],
        Want::Blur(_) => vec![preview::thumbnail(tools, media, 8, 8)?],
        Want::Full(_, ms) if !media.is_image() => vec![preview::frame(tools, media, *ms as f64 / 1000.0, 1280)?],
        Want::Full(..) => vec![preview::original_picture(tools, path, (media.video.width, media.video.height))?],
        Want::Sized(_, size) => vec![preview::at_size(tools, path, *size)?],
        Want::Clip(_) => preview::clip_frames(tools, media, 960)?,
    })
}

impl eframe::App for App {
    /// What goes on without anyone looking: while the window is minimized only this runs, and
    /// not `ui`.
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive();
        self.look_around();
        self.go_on();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            self.open(dropped);
        }
        if self.ask.is_none() {
            let (open, run, back) = ui.ctx().input(|i| (i.modifiers.command && i.key_pressed(egui::Key::O), i.modifiers.command && i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
            if open && self.mode != Mode::Film {
                panels::pick_source(self);
            }
            if run && !matches!(self.mode, Mode::Gallery | Mode::Film) {
                self.run_panel();
            }
            if back && !self.view.marking && ui.ctx().memory(|m| m.focused().is_none()) {
                if self.brush.on {
                    self.brush.on = false;
                } else {
                    self.set_stage(Stage::Source);
                }
            }
        }

        self.news.show(ui);
        panels::left(ui, self);
        if self.mode != Mode::Film {
            if let Some(why) = self.room.save() {
                self.problem = Some(why);
            }
            self.room.look_again();
        }
        if self.mode == Mode::Gallery {
            works::details(ui, self);
            works::grid(ui, self);
        } else if self.mode == Mode::Film {
            film::show(ui, self);
        } else {
            panels::right(ui, self);
            works::strip(ui, self);
            canvas::show(ui, self);
        }
        panels::modals(ui, self);
        upscaler::ui::drop_overlay(ui, "Drop to work on it");
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let cancel = self.running.as_ref().map(|(_, c, _)| c).or(self.writing.as_ref().map(|w| &w.cancel)).or(self.following.as_ref().map(|f| &f.cancel)).cloned();
        // Saved while it still runs, so it waits in the queue next time.
        self.save_queue();
        self.save_settings();
        if let Some(why) = self.room.save() {
            tracing::error!("{why}");
        }
        if let Some(d) = &self.room.draft {
            d.cancel.cancel();
        }
        self.room.drop_draft();
        if let Some(c) = &cancel {
            c.cancel();
        }
        upscaler::comfy::stop_server();
        let until = Instant::now() + Duration::from_secs(3);
        while cancel.is_some() && Instant::now() < until {
            if let Ok(Msg::Done(..)) = self.rx.recv_timeout(Duration::from_millis(100)) {
                break;
            }
        }
    }
}

/// How big a made picture will be, for the panel.
pub fn picture_size(s: &create::PictureChoices) -> String {
    let (w, h) = s.shape.picture_size(s.side);
    format!("{w}×{h}")
}
