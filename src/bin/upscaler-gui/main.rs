//! The window app: a queue of videos on the left, the chosen one's options, preview and
//! progress in the middle, and the queue's totals and Start button along the bottom.
//!
//! - **Add videos** by dropping files or folders anywhere, with "Add videos…", or by opening
//!   one with the app. Each is read in the background and gets a thumbnail and options that
//!   fit it: the recommendation, with the choices made last time carried over where they
//!   fit (remembered in `%APPDATA%\Video Upscaler\settings.toml`).
//! - **Preview** a frame before and after, with the method and size chosen.
//! - **Start** runs every ready video one after the other. A video's options can still be
//!   changed until its turn comes. Cancel stops the current one; Stop all also unqueues the
//!   rest.
//!
//! All slow work (finding the tools, testing the card, reading files, previews, jobs) runs
//! on named threads and reports through a channel, so the window never freezes.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod compare;
mod prefs;
mod theme;
mod views;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui;

use upscaler::config::Config;
use upscaler::estimate::{self, Estimate};
use upscaler::fetch;
use upscaler::gpu::{self, Gpu};
use upscaler::job::{self, Cancel, Cancelled, Progress, Settings};
use upscaler::media::Media;
use upscaler::options::{self, Choices, Method, Offer, Plan, Preferred};
use upscaler::preview::{self, Picture};
use upscaler::tools::{self, Tools};

pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "m2ts", "mts", "wmv", "flv", "mpg", "mpeg", "vob", "3gp"];

fn main() -> eframe::Result {
    let filter = tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Video Upscaler")
            .with_inner_size([1280.0, 860.0])
            .with_min_inner_size([980.0, 640.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Video Upscaler",
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx)))
        }),
    )
}

pub enum Msg {
    Setup(Box<Result<(Tools, Gpu), String>>),
    Analysed(u64, Result<(Box<Offer>, Option<Picture>), String>),
    Progress(u64, Progress),
    Finished(u64, Result<PathBuf, String>),
    Preview(u64, PreviewKey, Result<(Picture, Picture), String>),
    Downloaded(u64, Result<PathBuf, String>),
    YtdlpUpdated(Result<String, String>),
    /// The original of a finished item went to the Recycle Bin (or didn't).
    OriginalRecycled(u64, Result<(), String>),
}

/// What a preview was made for; a new one is needed when any of it changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewKey {
    pub method: Method,
    pub resolution: u32,
    pub deinterlace: bool,
    pub at_ms: u64,
}

pub enum Status {
    /// Coming from a web link (see `upscaler::fetch`).
    Downloading(Box<Work>),
    /// The download failed; the item keeps its link so it can be tried again.
    DownloadFailed(String),
    /// Being read (or waiting for the start-up check to finish first).
    Analysing,
    /// Can't be upscaled: unreadable, too big already, or the like.
    Unusable(String),
    Ready,
    Queued,
    Working(Box<Work>),
    Done(Box<Done>),
    Failed(String),
}

pub struct Work {
    pub progress: Progress,
    pub started: Instant,
    pub cancel: Cancel,
    pub cancelling: bool,
}

pub struct Done {
    pub output: PathBuf,
    pub took: Duration,
    pub bytes: u64,
    /// The original went to the Recycle Bin, so the video can't be done again.
    pub original_gone: bool,
    /// The original is on its way to the Recycle Bin.
    pub deleting: bool,
    /// Why the last delete didn't work.
    pub delete_error: Option<String>,
}

#[derive(Default)]
pub struct PreviewState {
    /// Where in the video, 0 to 1.
    pub at: f32,
    pub shown: Option<(PreviewKey, egui::TextureHandle, egui::TextureHandle)>,
    pub pending: Option<PreviewKey>,
    pub error: Option<String>,
    pub view: compare::View,
}

pub struct Item {
    pub id: u64,
    /// Empty until a video from a link has been downloaded.
    pub path: PathBuf,
    /// The web link the video came from.
    pub link: Option<String>,
    pub thumb: Option<egui::TextureHandle>,
    pub offer: Option<Box<Offer>>,
    pub choices: Choices,
    pub output: PathBuf,
    /// The user named the output, so changing options keeps their name.
    pub custom_output: bool,
    pub status: Status,
    pub estimate: Option<Estimate>,
    /// Free space where the AI method keeps frames, and where the output goes.
    pub free_scratch: Option<u64>,
    pub free_output: Option<u64>,
    pub preview: PreviewState,
    probing: bool,
}

impl Item {
    pub fn name(&self) -> String {
        if self.path.as_os_str().is_empty()
            && let Some(link) = &self.link
        {
            return link.clone();
        }
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.path.display().to_string())
    }

    pub fn plan(&self, model: &str) -> Option<Plan> {
        self.offer.as_ref()?.plan(&self.choices, self.output.clone(), model).ok()
    }

    pub fn editable(&self) -> bool {
        matches!(self.status, Status::Ready | Status::Queued | Status::Failed(_))
    }

    /// Keeps the codec, the suggested output name, the estimate and free space in step with
    /// the choices.
    pub fn refresh(&mut self, config: &Config) {
        let Some(offer) = &self.offer else { return };
        let Some(res) = offer.resolution(self.choices.resolution).cloned() else { return };
        let codecs = offer.codecs_for(&res);
        if !codecs.contains(&self.choices.codec)
            && let Some(&c) = codecs.first()
        {
            self.choices.codec = c;
        }
        if offer.ai.is_err() {
            self.choices.method = Method::Fast;
        }
        if self.custom_output {
            self.output.set_extension(self.choices.container.ext());
        } else {
            self.output = options::default_output(&offer.media.path, res.width, res.height, self.choices.container);
        }
        let plan = self.plan(&config.realesrgan_model);
        self.estimate = plan.as_ref().and_then(estimate::estimate);
        self.free_scratch = job::free_space(&job::scratch_dir(&config.work_dir));
        self.free_output = self.output.parent().and_then(job::free_space);
    }

    /// Scratch space the AI method would need with the current choices.
    pub fn ai_scratch(&self, config: &Config) -> Option<u64> {
        let mut choices = self.choices;
        choices.method = Method::Ai;
        let plan = self.offer.as_ref()?.plan(&choices, self.output.clone(), &config.realesrgan_model).ok()?;
        Some(estimate::ai_scratch_bytes(&plan))
    }

    pub fn preview_key(&self) -> PreviewKey {
        let at = self.offer.as_ref().map_or(0.0, |o| preview::moment(&o.media, f64::from(self.preview.at)));
        PreviewKey { method: self.choices.method, resolution: self.choices.resolution, deinterlace: self.choices.deinterlace, at_ms: (at * 1000.0) as u64 }
    }

    /// Why this item can't start as it is, if it can't.
    pub fn blocker(&self, config: &Config) -> Option<String> {
        let offer = self.offer.as_ref()?;
        if self.output == offer.media.path {
            return Some("The output can't replace the original. Choose another name under More options.".into());
        }
        if self.choices.method == Method::Ai
            && let (Some(need), Some(free)) = (self.ai_scratch(config), self.free_scratch)
            && !job::scratch_fits(need, free)
        {
            return Some("Not enough free disk space for the AI method's frames.".into());
        }
        None
    }
}

#[derive(Debug)]
pub enum Action {
    Pick,
    AddLink(String),
    RetryDownload(u64),
    UpdateYtdlp,
    /// Use this browser's sign-ins for downloads from now on (none: as a guest).
    SetSignIn(Option<fetch::Browser>),
    Add(Vec<PathBuf>),
    Select(u64),
    Remove(u64),
    ClearFinished,
    Start,
    CancelCurrent,
    StopAll,
    Changed(u64),
    ApplyToAll(u64),
    Retry(u64),
    Preview(u64),
    RetrySetup,
    /// A finished video back to Ready, with its options open, to be done again.
    Redo(u64),
    /// Asks before the original of a finished item goes to the Recycle Bin.
    AskDeleteOriginal(u64),
    CancelDelete,
    DeleteOriginal(u64),
}

pub struct App {
    pub config: Config,
    pub prefs: prefs::Prefs,
    /// Browsers with a profile on this PC, for "Use my sign-in from".
    pub browsers: Vec<fetch::Browser>,
    pub setup: Option<Result<(Tools, Gpu), String>>,
    pub items: Vec<Item>,
    pub selected: Option<u64>,
    /// Start was pressed and there may be more to do.
    pub running: bool,
    next_id: u64,
    /// What the last yt-dlp update said, or that one is running (`None` in the result).
    pub ytdlp_update: Option<Option<Result<String, String>>>,
    /// A delete waiting for the user's yes.
    pub confirm: Option<u64>,
    /// Links given before the start-up check finished; they start once it has.
    pending_links: Vec<String>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    title: String,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let config = Config::load(None).unwrap_or_else(|e| {
            tracing::warn!("{e:#}; using defaults");
            Config::default()
        });
        let mut app = Self {
            config,
            prefs: prefs::Prefs::load(),
            browsers: fetch::Browser::installed(),
            setup: None,
            items: Vec::new(),
            selected: None,
            running: false,
            next_id: 1,
            ytdlp_update: None,
            confirm: None,
            pending_links: Vec::new(),
            tx,
            rx,
            ctx: ctx.clone(),
            title: String::new(),
        };
        app.check_setup();
        // Videos dropped on the .exe, or opened with "Open with", arrive as arguments.
        let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
        let (links, files): (Vec<PathBuf>, Vec<PathBuf>) = args.into_iter().partition(|a| fetch::is_link(&a.to_string_lossy()));
        app.add(files);
        app.pending_links = links.iter().map(|l| l.to_string_lossy().into_owned()).collect();
        app
    }

    fn spawn(&self, name: &str, work: impl FnOnce(Sender<Msg>) + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            work(tx);
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            tracing::error!("could not start a worker thread: {e}");
        }
    }

    fn check_setup(&self) {
        let config = self.config.clone();
        self.spawn("upscaler-setup", move |tx| {
            let result = Tools::find(&config).map(|t| {
                let g = gpu::detect(&t);
                (t, g)
            });
            let _ = tx.send(Msg::Setup(Box::new(result.map_err(|e| format!("{e:#}")))));
        });
    }

    pub fn tools(&self) -> Option<&Tools> {
        match &self.setup {
            Some(Ok((t, _))) => Some(t),
            _ => None,
        }
    }

    pub fn item(&self, id: u64) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    fn item_mut(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    /// Adds videos, and the videos directly inside folders, skipping ones already waiting
    /// and unfinished outputs.
    fn add(&mut self, paths: Vec<PathBuf>) {
        let mut files = Vec::new();
        for p in paths {
            if p.is_dir() {
                let mut inside: Vec<PathBuf> = std::fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()).filter(|f| f.is_file() && is_video(f)).collect();
                inside.sort();
                files.extend(inside);
            } else if p.is_file() {
                files.push(p);
            }
        }
        if files.is_empty() {
            return;
        }
        for path in files {
            let waiting = self.items.iter().any(|i| i.path == path && !matches!(i.status, Status::Done(_)));
            if waiting || path.to_string_lossy().contains(".partial.") {
                continue;
            }
            if let Some(dir) = path.parent() {
                self.prefs.last_dir = Some(dir.to_path_buf());
            }
            let id = self.next_id;
            self.next_id += 1;
            self.items.push(Item {
                id,
                path,
                link: None,
                thumb: None,
                offer: None,
                choices: Choices {
                    resolution: 0,
                    method: Method::Fast,
                    codec: options::Codec::Av1,
                    quality: options::Quality::High,
                    container: options::Container::Mkv,
                    deinterlace: false,
                    smaller: false,
                    sharp: false,
                },
                output: PathBuf::new(),
                custom_output: false,
                status: Status::Analysing,
                estimate: None,
                free_scratch: None,
                free_output: None,
                preview: PreviewState { at: 0.33, ..Default::default() },
                probing: false,
            });
            let current = self.selected.and_then(|s| self.item(s));
            if current.is_none_or(|i| matches!(i.status, Status::Done(_) | Status::Unusable(_))) {
                self.selected = Some(id);
            }
        }
        self.prefs.save();
        self.analyse_waiting();
    }

    /// Reads every added video that hasn't been read, once the start-up check is done.
    fn analyse_waiting(&mut self) {
        let Some(Ok((tools, gpu))) = &self.setup else { return };
        let (tools, gpu) = (tools.clone(), gpu.clone());
        let mut jobs = Vec::new();
        for item in self.items.iter_mut().filter(|i| matches!(i.status, Status::Analysing) && !i.probing) {
            item.probing = true;
            jobs.push((item.id, item.path.clone()));
        }
        for (id, path) in jobs {
            let (tools, gpu) = (tools.clone(), gpu.clone());
            self.spawn("upscaler-probe", move |tx| {
                let result = Media::probe(&tools, &path).and_then(|m| Offer::new(&m, &gpu, tools.ai)).map(|offer| {
                    let thumb = preview::thumbnail(&tools, &offer.media, 320, 180).map_err(|e| tracing::warn!("thumbnail: {e:#}")).ok();
                    (Box::new(offer), thumb)
                });
                let _ = tx.send(Msg::Analysed(id, result.map_err(|e| format!("{e:#}"))));
            });
        }
    }

    /// Adds a video from a web link: it is downloaded first, then read like a dropped file.
    fn add_link(&mut self, url: String) {
        let url = url.trim().to_string();
        if self.items.iter().any(|i| i.link.as_deref() == Some(url.as_str()) && !matches!(i.status, Status::Done(_))) {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Item {
            id,
            path: PathBuf::new(),
            link: Some(url),
            thumb: None,
            offer: None,
            choices: Choices {
                resolution: 0,
                method: Method::Fast,
                codec: options::Codec::Av1,
                quality: options::Quality::High,
                container: options::Container::Mkv,
                deinterlace: false,
                smaller: false,
                sharp: false,
            },
            output: PathBuf::new(),
            custom_output: false,
            status: Status::DownloadFailed(String::new()),
            estimate: None,
            free_scratch: None,
            free_output: None,
            preview: PreviewState { at: 0.33, ..Default::default() },
            probing: false,
        });
        self.selected = Some(id);
        self.download(id);
    }

    /// Starts (or restarts) the download of a link item.
    fn download(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else {
            if let Some(item) = self.item_mut(id) {
                item.status = Status::DownloadFailed("The app is still checking this PC; try again in a moment.".into());
            }
            return;
        };
        let dir = fetch::download_dir(&self.config);
        let sign_in = self.prefs.sign_in;
        let Some(item) = self.item_mut(id) else { return };
        let Some(url) = item.link.clone() else { return };
        let cancel = Cancel::default();
        item.status = Status::Downloading(Box::new(Work { progress: Progress::default(), started: Instant::now(), cancel: cancel.clone(), cancelling: false }));
        self.spawn("upscaler-download", move |tx| {
            let progress_tx = tx.clone();
            let result = fetch::download(&tools, &url, &dir, sign_in, &cancel, &mut |p| {
                let _ = progress_tx.send(Msg::Progress(id, p));
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Downloaded(id, result));
        });
    }

    /// Sends the original of a finished item to the Recycle Bin, once the upscaled video is
    /// really there.
    fn delete_original(&mut self, id: u64) {
        let Some(item) = self.item_mut(id) else { return };
        let original = item.path.clone();
        let Status::Done(d) = &mut item.status else { return };
        if d.deleting || d.original_gone {
            return;
        }
        if !d.output.is_file() || d.output == original {
            d.delete_error = Some("The upscaled video isn't there any more, so the original stays.".into());
            return;
        }
        d.deleting = true;
        d.delete_error = None;
        self.spawn("upscaler-recycle", move |tx| {
            let _ = tx.send(Msg::OriginalRecycled(id, recycle(&original)));
        });
    }

    fn original_recycled(&mut self, id: u64, result: Result<(), String>) {
        let Some(Item { status: Status::Done(d), .. }) = self.item_mut(id) else { return };
        d.deleting = false;
        match result {
            Ok(()) => d.original_gone = true,
            Err(e) => d.delete_error = Some(e),
        }
    }

    fn update_ytdlp(&mut self) {
        let Some(tools) = self.tools().cloned() else { return };
        self.ytdlp_update = Some(None);
        self.spawn("upscaler-ytdlp-update", move |tx| {
            let _ = tx.send(Msg::YtdlpUpdated(fetch::update_ytdlp(&tools).map_err(|e| format!("{e:#}"))));
        });
    }

    fn texture(&self, name: String, p: &Picture) -> egui::TextureHandle {
        let image = egui::ColorImage::from_rgba_unmultiplied([p.width as usize, p.height as usize], &p.rgba);
        self.ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Setup(result) => {
                    self.setup = Some(*result);
                    self.analyse_waiting();
                    for link in std::mem::take(&mut self.pending_links) {
                        self.add_link(link);
                    }
                }
                Msg::Downloaded(id, result) => {
                    let Some(item) = self.item_mut(id) else { continue };
                    match result {
                        Ok(path) => {
                            item.path = path;
                            item.status = Status::Analysing;
                            self.analyse_waiting();
                        }
                        Err(m) if m == CANCELLED => {
                            self.items.retain(|i| i.id != id);
                            if self.selected == Some(id) {
                                self.selected = self.items.first().map(|i| i.id);
                            }
                        }
                        Err(m) => item.status = Status::DownloadFailed(m),
                    }
                }
                Msg::YtdlpUpdated(result) => self.ytdlp_update = Some(Some(result)),
                Msg::OriginalRecycled(id, result) => self.original_recycled(id, result),
                Msg::Analysed(id, result) => {
                    let preferred = self.prefs.choices;
                    let config = self.config.clone();
                    let running = self.running;
                    let thumb = match &result {
                        Ok((_, Some(p))) => Some(self.texture(format!("thumb-{id}"), p)),
                        _ => None,
                    };
                    let Some(item) = self.item_mut(id) else { continue };
                    match result {
                        Ok((offer, _)) => {
                            item.choices = offer.choices_for(&preferred);
                            item.offer = Some(offer);
                            item.thumb = thumb;
                            item.refresh(&config);
                            // Added while the queue runs: it joins the queue.
                            item.status = if running && item.blocker(&config).is_none() { Status::Queued } else { Status::Ready };
                        }
                        Err(message) => item.status = Status::Unusable(message),
                    }
                }
                Msg::Progress(id, p) => {
                    if let Some(Item { status: Status::Working(w) | Status::Downloading(w), .. }) = self.item_mut(id) {
                        w.progress = p;
                    }
                }
                Msg::Finished(id, result) => {
                    if let Some(item) = self.item_mut(id) {
                        let took = match &item.status {
                            Status::Working(w) => w.started.elapsed(),
                            _ => Duration::ZERO,
                        };
                        item.status = match result {
                            Ok(output) => {
                                let bytes = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
                                Status::Done(Box::new(Done { output, took, bytes, original_gone: false, deleting: false, delete_error: None }))
                            }
                            Err(m) if m == CANCELLED => Status::Ready,
                            Err(m) => Status::Failed(m),
                        };
                    }
                    self.start_next();
                }
                Msg::Preview(id, key, result) => {
                    let textures = result.as_ref().ok().map(|(b, a)| (self.texture(format!("before-{id}"), b), self.texture(format!("after-{id}"), a)));
                    if let Some(item) = self.item_mut(id) {
                        if item.preview.pending == Some(key) {
                            item.preview.pending = None;
                        }
                        match (result, textures) {
                            (Ok(_), Some((b, a))) => {
                                item.preview.shown = Some((key, b, a));
                                item.preview.error = None;
                            }
                            (Err(e), _) => item.preview.error = Some(e),
                            (Ok(_), None) => {}
                        }
                    }
                }
            }
        }
    }

    pub fn working(&self) -> Option<&Item> {
        self.items.iter().find(|i| matches!(i.status, Status::Working(_)))
    }

    /// Starts the next queued video if nothing is running; ends the run when none is left.
    fn start_next(&mut self) {
        if !self.running || self.working().is_some() {
            return;
        }
        let Some(tools) = self.tools().cloned() else { return };
        let config = self.config.clone();
        let Some(item) = self.items.iter_mut().find(|i| matches!(i.status, Status::Queued)) else {
            self.running = false;
            self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
            return;
        };
        let plan = match item.offer.as_ref().map(|o| o.plan(&item.choices, item.output.clone(), &config.realesrgan_model)) {
            Some(Ok(p)) => p,
            Some(Err(e)) => {
                item.status = Status::Failed(format!("{e:#}"));
                return self.start_next();
            }
            None => {
                item.status = Status::Failed("the video was not read".into());
                return self.start_next();
            }
        };
        let id = item.id;
        let cancel = Cancel::default();
        item.status = Status::Working(Box::new(Work { progress: Progress::default(), started: Instant::now(), cancel: cancel.clone(), cancelling: false }));
        let (model, work_dir) = (config.realesrgan_model.clone(), config.work_dir.clone());
        self.spawn("upscaler-job", move |tx| {
            let settings = Settings { tools: &tools, realesrgan_model: &model, work_dir: &work_dir };
            let progress_tx = tx.clone();
            let result = job::run(&settings, &plan, &cancel, &mut |p| {
                let _ = progress_tx.send(Msg::Progress(id, p));
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Finished(id, result));
        });
    }

    fn request_preview(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let config = self.config.clone();
        let Some(item) = self.item_mut(id) else { return };
        let key = item.preview_key();
        let Some(plan) = item.plan(&config.realesrgan_model) else { return };
        if item.preview.pending == Some(key) {
            return;
        }
        item.preview.pending = Some(key);
        item.preview.error = None;
        let at = key.at_ms as f64 / 1000.0;
        let scratch = job::scratch_dir(&config.work_dir);
        self.spawn("upscaler-preview", move |tx| {
            let result = preview::before(&tools, &plan, at).and_then(|b| preview::after(&tools, &plan, at, &config.realesrgan_model, &scratch).map(|a| (b, a)));
            let _ = tx.send(Msg::Preview(id, key, result.map_err(|e| format!("{e:#}"))));
        });
    }

    fn handle(&mut self, action: Action) {
        match action {
            Action::Pick => {
                let mut dialog = rfd::FileDialog::new().set_title("Add videos to upscale").add_filter("Video", VIDEO_EXTENSIONS).add_filter("All files", &["*"]);
                if let Some(dir) = &self.prefs.last_dir {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(paths) = dialog.pick_files() {
                    self.add(paths);
                }
            }
            Action::Add(paths) => self.add(paths),
            Action::Select(id) => self.selected = Some(id),
            Action::AddLink(url) => self.add_link(url),
            Action::RetryDownload(id) => self.download(id),
            Action::UpdateYtdlp => self.update_ytdlp(),
            Action::SetSignIn(b) => {
                self.prefs.sign_in = b;
                self.prefs.save();
            }
            Action::Remove(id) => {
                // A download stops first, then the item goes (`Msg::Downloaded`).
                if let Some(Item { status: Status::Working(w) | Status::Downloading(w), .. }) = self.item_mut(id) {
                    w.cancel.cancel();
                    w.cancelling = true;
                    return;
                }
                let at = self.items.iter().position(|i| i.id == id);
                self.items.retain(|i| i.id != id);
                if self.selected == Some(id) {
                    self.selected = at.and_then(|a| self.items.get(a.min(self.items.len().saturating_sub(1)))).map(|i| i.id);
                }
            }
            Action::ClearFinished => {
                self.items.retain(|i| !matches!(i.status, Status::Done(_)));
                if self.selected.is_some_and(|s| self.item(s).is_none()) {
                    self.selected = self.items.first().map(|i| i.id);
                }
            }
            Action::Start => {
                let config = self.config.clone();
                for i in self.items.iter_mut() {
                    if matches!(i.status, Status::Ready) && i.blocker(&config).is_none() {
                        i.status = Status::Queued;
                    }
                }
                self.running = true;
                self.start_next();
            }
            Action::CancelCurrent => {
                for i in self.items.iter_mut() {
                    if let Status::Working(w) = &mut i.status {
                        w.cancel.cancel();
                        w.cancelling = true;
                    }
                }
            }
            Action::StopAll => {
                self.running = false;
                for i in self.items.iter_mut() {
                    match &mut i.status {
                        Status::Queued => i.status = Status::Ready,
                        Status::Working(w) => {
                            w.cancel.cancel();
                            w.cancelling = true;
                        }
                        _ => {}
                    }
                }
            }
            Action::Changed(id) => {
                let config = self.config.clone();
                if let Some(item) = self.item_mut(id) {
                    item.refresh(&config);
                    let remembered = Preferred::from(&item.choices);
                    self.prefs.choices = remembered;
                    self.prefs.save();
                }
            }
            Action::ApplyToAll(id) => {
                let config = self.config.clone();
                let Some((preferred, method)) = self.item(id).map(|i| (Preferred::from(&i.choices), i.choices.method)) else { return };
                for i in self.items.iter_mut().filter(|i| i.id != id && i.editable()) {
                    if let Some(offer) = &i.offer {
                        let mut c = offer.choices_for(&preferred);
                        c.method = if offer.ai.is_ok() { method } else { Method::Fast };
                        c.deinterlace = i.choices.deinterlace;
                        i.choices = c;
                        i.refresh(&config);
                    }
                }
            }
            Action::Retry(id) => {
                if let Some(i) = self.item_mut(id) {
                    i.status = Status::Ready;
                }
            }
            Action::Preview(id) => self.request_preview(id),
            Action::Redo(id) => {
                if let Some(i) = self.item_mut(id)
                    && let Status::Done(d) = &i.status
                    && !d.original_gone
                {
                    i.status = Status::Ready;
                    self.selected = Some(id);
                }
            }
            Action::AskDeleteOriginal(id) => self.confirm = Some(id),
            Action::CancelDelete => self.confirm = None,
            Action::DeleteOriginal(id) => {
                self.confirm = None;
                self.delete_original(id);
            }
            Action::RetrySetup => {
                self.setup = None;
                self.check_setup();
            }
        }
    }

    fn update_title(&mut self) {
        let title = match self.working().map(|i| &i.status) {
            Some(Status::Working(w)) => match w.progress.fraction {
                Some(f) => format!("{:.0}% · Video Upscaler", f * 100.0),
                None => "Working · Video Upscaler".into(),
            },
            _ => "Video Upscaler".into(),
        };
        if title != self.title {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }
}

pub const CANCELLED: &str = "cancelled";

fn is_video(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive();
        let mut actions = Vec::new();

        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            actions.push(Action::Add(dropped));
        }
        // Ctrl+V of a web link anywhere but in a text box adds it.
        if ui.ctx().memory(|m| m.focused().is_none()) {
            let pasted: Vec<String> = ui.ctx().input(|i| {
                i.events.iter().filter_map(|e| if let egui::Event::Paste(t) = e { Some(t.clone()) } else { None }).collect()
            });
            for text in pasted {
                for link in text.lines().map(str::trim).filter(|l| fetch::is_link(l)) {
                    actions.push(Action::AddLink(link.to_string()));
                }
            }
        }

        views::top_bar(ui, self, &mut actions);
        views::bottom_bar(ui, self, &mut actions);
        if !self.items.is_empty() {
            views::queue_panel(ui, self, &mut actions);
        }
        views::central(ui, self, &mut actions);
        views::confirm_delete(ui, self, &mut actions);
        views::drop_overlay(ui);

        for a in actions {
            self.handle(a);
        }
        self.update_title();
        let busy = self.setup.is_none() || self.items.iter().any(|i| matches!(i.status, Status::Analysing | Status::Working(_) | Status::Downloading(_)) || i.preview.pending.is_some())
            || self.ytdlp_update.as_ref().is_some_and(Option::is_none);
        if busy {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Stop the running job and downloads, so FFmpeg, Real-ESRGAN and yt-dlp don't carry on
        // without the app. yt-dlp keeps what it has and carries on from there next time.
        let mut waiting = 0;
        for i in &self.items {
            if let Status::Working(w) | Status::Downloading(w) = &i.status {
                w.cancel.cancel();
                waiting += 1;
            }
        }
        let until = Instant::now() + Duration::from_secs(3);
        while waiting > 0 && Instant::now() < until {
            if let Ok(Msg::Finished(..) | Msg::Downloaded(..)) = self.rx.recv_timeout(Duration::from_millis(100)) {
                waiting -= 1;
            }
        }
    }

}

/// Explorer's `/select,` must be unquoted with only the path in quotes. `Command::arg` would quote
/// the whole argument when the path has spaces, and Explorer then opens Documents instead.
/// Windows paths can't contain `"`, so wrapping the path is enough.
fn explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", path.display())
}

pub fn reveal(path: &Path) {
    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        tools::command("explorer".as_ref()).raw_arg(explorer_select_arg(path)).spawn()
    };
    #[cfg(not(windows))]
    let result = tools::command("xdg-open".as_ref()).arg(path.parent().unwrap_or(Path::new("."))).spawn();
    if let Err(e) = result {
        tracing::warn!("could not open the folder: {e}");
    }
}

/// Sends a file to the Recycle Bin, so a delete can be undone from there.
pub fn recycle(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        // The path goes in through the environment, so no character in it needs quoting.
        let script = "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($env:UPSCALER_RECYCLE, 'OnlyErrorDialogs', 'SendToRecycleBin')";
        let out = tools::command("powershell".as_ref())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("UPSCALER_RECYCLE", path)
            .output()
            .map_err(|e| format!("Couldn't start PowerShell to delete it: {e}"))?;
        if path.exists() {
            let why = String::from_utf8_lossy(&out.stderr).lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            return Err(format!("Couldn't move {} to the Recycle Bin. Is it open in a player? {why}", path.display()));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    std::fs::remove_file(path).map_err(|e| format!("Couldn't delete {}: {e}", path.display()))
}

pub fn play(path: &Path) {
    #[cfg(windows)]
    let result = tools::command("explorer".as_ref()).arg(path).spawn();
    #[cfg(not(windows))]
    let result = tools::command("xdg-open".as_ref()).arg(path).spawn();
    if let Err(e) = result {
        tracing::warn!("could not open the video: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Puts a small file in the real Recycle Bin, so not run by default:
    /// `cargo test --bin upscaler-gui recycle -- --ignored`.
    #[test]
    #[ignore]
    fn recycle_moves_awkward_names_to_the_recycle_bin() {
        let dir = std::env::temp_dir().join(format!("upscaler-recycle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("it's 𝐉𝐃 ✨ $env_x [1].mp4");
        std::fs::write(&file, b"x").unwrap();
        recycle(&file).unwrap();
        assert!(!file.exists());
        recycle(&file).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn explorer_select_quotes_only_the_path() {
        let p = Path::new(r"C:\My Videos\clip (upscaled 3840x2160).mkv");
        assert_eq!(explorer_select_arg(p), r#"/select,"C:\My Videos\clip (upscaled 3840x2160).mkv""#);
    }

    #[test]
    fn videos_are_known_by_their_extension() {
        assert!(is_video(Path::new("a/b.MKV")));
        assert!(!is_video(Path::new("a/b.png")));
    }
}
