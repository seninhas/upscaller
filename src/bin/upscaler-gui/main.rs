//! The window app: a queue of videos and pictures on the left, the chosen one's options,
//! preview and progress in the middle, and the queue's totals and Start button along the
//! bottom.
//!
//! - **Add videos and pictures** by dropping files or folders anywhere, with "Add…", or by
//!   opening one with the app. Each is read in the background and gets a thumbnail and
//!   options that fit it: the recommendation, with the choices made last time carried over
//!   where they fit (remembered in `%APPDATA%\Upscaler\settings.toml`, videos and pictures
//!   apart).
//! - **Preview** a frame before and after, with the method and size chosen. For a picture
//!   the preview is the finished result, and Start saves it without doing the work again.
//! - **Edit with AI** changes a picture from a text prompt, with Qwen-Image-2.1 in the user's
//!   ComfyUI (`upscaler::edit`). A kept edit joins the queue, ready to upscale.
//! - **Start** runs every ready item one after the other. An item's options can still be
//!   changed until its turn comes. Cancel stops the current one; Stop all also unqueues the
//!   rest.
//!
//! - **The background server's items** (`upscaler-daemon`, mostly from a phone) are shown under
//!   the window's own, with controls (`auto.rs`, which also has playlists, followed channels,
//!   the watched folder, and sleep when done).
//!
//! All slow work (finding the tools, testing the card, reading files, previews, jobs) runs
//! on named threads and reports through a channel, so the window never freezes.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod auto;
mod companion;
mod compare;
mod theme;
mod views;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui;

use upscaler::animate;
use upscaler::comfy;
use upscaler::config::Config;
use upscaler::estimate::{self, Estimate};
use upscaler::fetch;
use upscaler::gpu::{self, Gpu};
use upscaler::job::{self, Cancel, Cancelled, Progress, Settings};
use upscaler::edit;
use upscaler::library::Origin;
use upscaler::media::{self, IMAGE_EXTENSIONS, Media, VIDEO_EXTENSIONS};
use upscaler::options::{self, Choices, Method, Offer, Plan, Preferred};
use upscaler::notify;
use upscaler::picture;
use upscaler::prefs;
use upscaler::preview::{self, Picture};
use upscaler::queue::{IngestMode, placed};
use upscaler::share;
use upscaler::tools::{self, Tools};
use upscaler::video_edit;

fn main() -> eframe::Result {
    let filter = tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(upscaler::APP_NAME)
            .with_inner_size([1280.0, 860.0])
            .with_min_inner_size([980.0, 640.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        upscaler::APP_NAME,
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx)))
        }),
    )
}

pub enum Msg {
    Setup(Box<Result<(Tools, Gpu), String>>),
    Analysed(u64, Result<(Analysis, Option<Picture>), String>),
    Progress(u64, Progress),
    Finished(u64, Result<PathBuf, String>),
    Preview(u64, PreviewKey, Result<PreviewDone, String>),
    Downloaded(u64, Result<PathBuf, String>),
    YtdlpUpdated(Result<String, String>),
    /// The original of a finished item went to the Recycle Bin (or didn't).
    OriginalRecycled(u64, Result<(), String>),
    EditProgress(u64, Progress),
    Edited(u64, Result<EditDone, String>),
    /// A picture as it is, to mark a place in.
    Original(u64, Result<Picture, String>),
    AnimateProgress(u64, Progress),
    Animated(u64, Result<AnimateDone, String>),
    VideoEditProgress(u64, Progress),
    VideoEdited(u64, Result<VideoEditDone, String>),
    VideoSpliced(u64, Result<PathBuf, String>),
    FrameCaptured(u64, Result<PathBuf, String>),
    CopyProgress(u64, Option<f32>),
    Copied(u64, Result<(PathBuf, u64), String>),
    Remote(companion::RemoteCmd),
    Auto(auto::News),
}

/// A finished AI video edit clip in ComfyUI's output folder.
pub struct VideoEditDone {
    pub made: PathBuf,
    pub backend_label: String,
    pub start: f64,
    pub duration: f64,
    pub warning: Option<String>,
    pub choices: video_edit::Choices,
    pub preview_frame: Option<Picture>,
    pub size: (u32, u32),
    pub fps: f64,
    pub bytes: u64,
}

/// The AI Video Editing (V2V) state of a video item.
#[derive(Default)]
pub struct VideoEditState {
    pub choices: video_edit::Choices,
    pub running: Option<(Cancel, Progress)>,
    pub result: Option<VideoEditResult>,
    pub splicing: bool,
    pub error: Option<String>,
}

pub struct VideoEditResult {
    pub made: PathBuf,
    pub backend_label: String,
    pub start: f64,
    pub duration: f64,
    pub warning: Option<String>,
    pub choices: video_edit::Choices,
    pub preview_frame: Option<egui::TextureHandle>,
    pub size: (u32, u32),
    pub fps: f64,
    pub bytes: u64,
}

impl VideoEditState {
    fn drop_result(&mut self) {
        if let Some((cancel, _)) = &self.running {
            cancel.cancel();
        }
        if let Some(r) = self.result.take() {
            let _ = std::fs::remove_file(r.made);
        }
    }
}

/// A finished Wan 2.2 Image-to-Video clip in ComfyUI's output folder.
pub struct AnimateDone {
    pub made: PathBuf,
    pub backend_label: String,
    pub warning: Option<String>,
    pub choices: animate::Choices,
    pub preview_frame: Option<Picture>,
    pub size: (u32, u32),
    pub duration: f64,
    pub fps: f64,
    pub bytes: u64,
}

/// The Image-to-Video state of a picture.
#[derive(Default)]
pub struct AnimateState {
    pub choices: animate::Choices,
    pub running: Option<(Cancel, Progress)>,
    pub result: Option<AnimateResult>,
    pub error: Option<String>,
}

pub struct AnimateResult {
    pub made: PathBuf,
    pub backend_label: String,
    pub warning: Option<String>,
    pub choices: animate::Choices,
    pub preview_frame: Option<egui::TextureHandle>,
    pub size: (u32, u32),
    pub duration: f64,
    pub fps: f64,
    pub bytes: u64,
}

impl AnimateState {
    fn drop_result(&mut self) {
        if let Some((cancel, _)) = &self.running {
            cancel.cancel();
        }
        if let Some(r) = self.result.take() {
            let _ = std::fs::remove_file(r.made);
        }
    }
}

/// A finished AI edit: ComfyUI's file, what it was made with, and before/after to show.
pub struct EditDone {
    pub made: PathBuf,
    /// Something to know about how it went, e.g. a LoRA that didn't fully apply.
    pub warning: Option<String>,
    pub choices: edit::Choices,
    pub before: Picture,
    pub after: Picture,
    pub size: (u32, u32),
}

/// The AI edit of a picture: the request, and the edit running or made.
#[derive(Default)]
pub struct EditState {
    pub choices: edit::Choices,
    pub running: Option<(Cancel, Progress)>,
    pub result: Option<EditResult>,
    pub error: Option<String>,
    pub view: compare::View,
    /// The picture as it is, once a place is to be marked in it.
    pub original: Option<egui::TextureHandle>,
}

pub struct EditResult {
    pub made: PathBuf,
    pub warning: Option<String>,
    pub choices: edit::Choices,
    pub before: egui::TextureHandle,
    pub after: egui::TextureHandle,
    pub size: (u32, u32),
}

impl EditState {
    /// Stops a running edit and forgets the made one, removing its file.
    fn drop_result(&mut self) {
        if let Some((cancel, _)) = &self.running {
            cancel.cancel();
        }
        if let Some(r) = self.result.take() {
            let _ = std::fs::remove_file(r.made);
        }
    }
}

/// What reading a file found: a video or a picture, and what is on offer for it.
pub enum Analysis {
    Video(Box<Offer>),
    Picture(Box<picture::Offer>),
}

/// A finished preview: before and after, and for a picture the finished file it showed.
pub struct PreviewDone {
    pub before: Picture,
    pub after: Picture,
    pub made: Option<(picture::Choices, PathBuf)>,
}

/// What a preview was made for; a new one is needed when any of it changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewKey {
    pub method: Method,
    /// The short side for a video, the output width for a picture.
    pub resolution: u32,
    pub deinterlace: bool,
    pub sharp: bool,
    /// A picture's format: its preview is the finished file, so that Start can save it.
    pub format: Option<picture::Format>,
    /// Picture only: fast single-tile 1:1 center-crop preview instead of full-picture preview.
    pub quick_crop: bool,
    pub at_ms: u64,
    pub clean: Option<options::Area>,
}

/// A picture's offer and choices.
pub struct PictureItem {
    pub offer: Box<picture::Offer>,
    pub choices: picture::Choices,
    /// The preview's finished file, and the choices it was made with: Start saves it when the
    /// choices are still the same.
    pub made: Option<(picture::Choices, PathBuf)>,
    pub edit: EditState,
    pub animate: AnimateState,
}

impl PictureItem {
    /// Forgets the preview's rendered file, removing it from scratch.
    fn drop_preview_made(&mut self) {
        if let Some((_, f)) = self.made.take() {
            let _ = std::fs::remove_file(f);
        }
    }

    /// Forgets the preview's file and any AI edit or animation, removing their files.
    fn drop_made(&mut self) {
        self.drop_preview_made();
        self.edit.drop_result();
        self.animate.drop_result();
    }
}

pub enum Status {
    /// A link waiting for one of the [`MAX_DOWNLOADS`] running downloads to finish.
    DownloadWaiting,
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

/// Downloads that run at once: more would share the connection without finishing sooner, and
/// sites throttle or block many requests from one address.
pub const MAX_DOWNLOADS: usize = 2;

/// Which waiting downloads (by position) to start now, given every item's status.
pub fn downloads_to_start(statuses: &[&Status]) -> Vec<usize> {
    let running = statuses.iter().filter(|s| matches!(s, Status::Downloading(_))).count();
    statuses.iter().enumerate().filter(|(_, s)| matches!(s, Status::DownloadWaiting)).map(|(k, _)| k).take(MAX_DOWNLOADS.saturating_sub(running)).collect()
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
    /// Large pictures (> 4 MP): preview a single 768×768 center crop at 1:1 instead of
    /// upscaling the whole picture up front.
    pub quick_crop: bool,
    pub shown: Option<(PreviewKey, egui::TextureHandle, egui::TextureHandle)>,
    pub pending: Option<PreviewKey>,
    pub cancel: Option<Cancel>,
    pub debounce_until: Option<Instant>,
    pub error: Option<String>,
    pub view: compare::View,
}

impl PreviewState {
    pub fn cancel_pending(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.cancel();
        }
        self.pending = None;
    }

    pub fn debounce(&mut self) {
        self.cancel_pending();
        self.error = None;
        self.debounce_until = Some(Instant::now() + Duration::from_millis(250));
    }
}

pub struct Item {
    pub id: u64,
    /// Empty until a video from a link has been downloaded.
    pub path: PathBuf,
    /// The web link the video came from.
    pub link: Option<String>,
    pub thumb: Option<egui::TextureHandle>,
    /// A video's offer and choices (none for a picture).
    pub offer: Option<Box<Offer>>,
    pub choices: Choices,
    /// Set for a picture.
    pub pic: Option<PictureItem>,
    pub output: PathBuf,
    /// The user named the output, so changing options keeps their name.
    pub custom_output: bool,
    pub status: Status,
    pub estimate: Option<Estimate>,
    /// Free space where the AI method keeps frames, and where the output goes.
    pub free_scratch: Option<u64>,
    pub free_output: Option<u64>,
    pub preview: PreviewState,
    /// AI video editing (Wan 2.2 VACE / Lucy Edit) state for videos.
    pub video_edit: VideoEditState,
    /// When added via the Android companion app, what to do once downloaded/probed.
    pub remote_mode: Option<IngestMode>,
    /// The phone that sent it, if one did.
    pub from: Option<Origin>,
    /// That phone's library has it.
    recorded: bool,
    /// The last small copy asked for.
    pub copy: Option<CopyState>,
    /// From the watched folder: where the result goes.
    out_dir: Option<PathBuf>,
    probing: bool,
}

/// A small copy of a finished item, being made or made.
pub struct CopyState {
    pub preset: share::Preset,
    pub cancel: Cancel,
    pub fraction: Option<f32>,
    /// The copy and its size, once made.
    pub result: Option<Result<(PathBuf, u64), String>>,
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

    pub fn picture_plan(&self) -> Option<picture::Plan> {
        let p = self.pic.as_ref()?;
        p.offer.plan(&p.choices, self.output.clone()).ok()
    }

    /// What was read from the file, for a video or a picture.
    pub fn media(&self) -> Option<&Media> {
        self.offer.as_ref().map(|o| &o.media).or_else(|| self.pic.as_ref().map(|p| &p.offer.media))
    }

    pub fn is_picture(&self) -> bool {
        self.pic.is_some()
    }

    /// The output's size with the current choices.
    pub fn out_size(&self) -> Option<(u32, u32)> {
        if let Some(p) = &self.pic {
            return Some(p.choices.size.of(p.offer.media.video.width, p.offer.media.video.height));
        }
        self.offer.as_ref()?.resolution(self.choices.resolution).map(|r| (r.width, r.height))
    }

    /// A file the user added here themselves: not from a link, a phone or the watched folder.
    /// Only these can have a place in them cleaned up.
    pub fn own_file(&self) -> bool {
        self.link.is_none() && self.from.is_none() && self.remote_mode.is_none() && self.out_dir.is_none()
    }

    pub fn editable(&self) -> bool {
        matches!(self.status, Status::Ready | Status::Queued | Status::Failed(_))
    }

    /// Keeps the codec, the suggested output name, the estimate and free space in step with
    /// the choices.
    pub fn refresh(&mut self, config: &Config) {
        if let Some(p) = &mut self.pic {
            if p.offer.ai.is_err() {
                p.choices.method = Method::Fast;
            }
            if p.offer.why_not(p.choices.format, p.choices.size).is_some() {
                p.choices.format = picture::Format::Png;
            }
            let (w, h) = p.choices.size.of(p.offer.media.video.width, p.offer.media.video.height);
            if self.custom_output {
                self.output.set_extension(p.choices.format.ext());
            } else {
                self.output = placed(picture::default_output(&p.offer.media.path, w, h, p.choices.format), self.out_dir.as_deref());
            }
            self.estimate = self.picture_plan().map(|plan| estimate::picture(&plan));
            self.free_output = self.output.parent().and_then(job::free_space);
            return;
        }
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
            self.output = placed(options::default_output(&offer.media.path, res.width, res.height, self.choices.container), self.out_dir.as_deref());
        }
        let plan = self.plan(&config.realesrgan_model);
        self.estimate = plan.as_ref().and_then(estimate::estimate);
        self.free_scratch = self.ai_work(config).and_then(|(base, _)| job::free_space(&base));
        self.free_output = self.output.parent().and_then(job::free_space);
    }

    /// Where the AI method would work with the current choices, and the space it needs there.
    pub fn ai_work(&self, config: &Config) -> Option<(PathBuf, u64)> {
        let mut choices = self.choices;
        choices.method = Method::Ai;
        let plan = self.offer.as_ref()?.plan(&choices, self.output.clone(), &config.realesrgan_model).ok()?;
        let base = job::ai_work_base(&config.work_dir, &plan);
        let need = job::ai_space_needed(&base, &plan);
        Some((base, need))
    }

    /// Space the AI method would need with the current choices.
    pub fn ai_scratch(&self, config: &Config) -> Option<u64> {
        self.ai_work(config).map(|(_, need)| need)
    }

    pub fn preview_key(&self) -> PreviewKey {
        if let Some(p) = &self.pic {
            let (w, _) = self.out_size().unwrap_or_default();
            let quick_crop = self.preview.quick_crop;
            return PreviewKey {
                method: p.choices.method,
                resolution: w,
                deinterlace: false,
                sharp: p.choices.sharp,
                format: if quick_crop { None } else { Some(p.choices.format) },
                quick_crop,
                at_ms: 0,
                clean: None,
            };
        }
        let at = self.offer.as_ref().map_or(0.0, |o| preview::moment(&o.media, f64::from(self.preview.at)));
        PreviewKey { method: self.choices.method, resolution: self.choices.resolution, deinterlace: self.choices.deinterlace, sharp: self.choices.sharp, format: None, quick_crop: false, at_ms: (at * 1000.0) as u64, clean: self.choices.clean }
    }

    /// Why this item can't start as it is, if it can't.
    pub fn blocker(&self, config: &Config) -> Option<String> {
        if self.media().is_some_and(|m| m.path == self.output) {
            return Some("The output can't replace the original. Choose another name under More options.".into());
        }
        // The AI's scratch space is a video matter: pictures need none.
        if let Some(offer) = &self.offer {
            if let Err(e) = offer.plan(&self.choices, self.output.clone(), &config.realesrgan_model) {
                return Some(format!("{e:#}"));
            }
            if self.choices.method == Method::Ai
                && let (Some(need), Some(free)) = (self.ai_scratch(config), self.free_scratch)
                && !job::scratch_fits(need, free)
            {
                return Some("Not enough free disk space for the AI method's frames.".into());
            }
        }
        None
    }
}

#[derive(Debug)]
pub enum Action {
    Pick,
    PickFolder,
    AddLink(String),
    RetryDownload(u64),
    UpdateYtdlp,
    /// Use this browser's sign-ins for downloads from now on (none: as a guest).
    SetSignIn(Option<fetch::SignIn>),
    /// Asks for a cookies.txt file to sign in with.
    PickCookies,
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
    /// Switches a picture between the fast 1:1 center-crop preview and full-picture preview.
    ToggleQuickCrop(u64),
    RetrySetup,
    /// A finished video back to Ready, with its options open, to be done again.
    Redo(u64),
    /// Asks before the original of a finished item goes to the Recycle Bin.
    AskDeleteOriginal(u64),
    CancelDelete,
    DeleteOriginal(u64),
    /// Runs the AI edit of a picture with its prompt.
    Edit(u64),
    CancelEdit(u64),
    /// Mark a place to fill in on the picture.
    MarkPlace(u64),
    /// Saves the edit as "name (edited).png" and adds it to the queue.
    KeepEdit(u64),
    DiscardEdit(u64),
    /// The LoRA or its strength changed: remember it for next time.
    EditLoraChanged(u64),
    /// Looks in ComfyUI's loras folder again.
    RefreshLoras,
    /// Runs Wan 2.2 Image-to-Video on a picture.
    Animate(u64),
    CancelAnimate(u64),
    /// Saves the animated clip as "name (animated).mp4" and adds it to the queue as a video.
    KeepAnimate(u64),
    DiscardAnimate(u64),
    /// Rescans ComfyUI's models folder for Wan 2.2 I2V models & LoRAs.
    RefreshWan,
    /// Runs AI Video Editing (Wan 2.2 VACE / Lucy Edit) on a video clip.
    EditVideo(u64),
    CancelVideoEdit(u64),
    /// Saves the edited clip as "name (edited).mp4" and adds it to the queue.
    KeepVideoEdit(u64),
    /// Splices the edited clip back into the full original video as "name (spliced).mp4".
    SpliceVideoEdit(u64),
    DiscardVideoEdit(u64),
    /// Rescans ComfyUI's models folder for Wan 2.2 VACE / Lucy Edit models & LoRAs.
    RefreshV2v,
    /// Extracts the current preview frame as "name (frame).png" and adds it to the queue.
    CaptureFrame(u64),
    /// Opens or closes the Phone Companion QR pairing dialog.
    ToggleCompanionModal,
    /// Starts or stops the embedded LAN companion server.
    SetCompanionEnabled(bool),
    /// Rotates the shared pairing Bearer token.
    RotateCompanionToken,
    /// Registers and starts the background `upscaler-daemon.exe` on Windows login.
    InstallCompanionDaemon,
    /// Makes a small copy of a finished item.
    Copy(u64, share::Preset),
    CancelCopy(u64),
    /// The background server's items, playlists, followed channels, the watched folder.
    Auto(auto::Auto),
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
    pending_links: Vec<(String, Option<IngestMode>, Option<Origin>)>,
    watcher: notify::Watcher,
    /// The ComfyUI that runs AI edits, or why there is none.
    pub comfy: Result<edit::Comfy, String>,
    /// Base ComfyUI install (usable for Wan 2.2 I2V even if Qwen-Image-2.1 is absent).
    pub comfy_base: Result<comfy::Comfy, String>,
    /// The LoRAs in ComfyUI's loras folder, with how each fits Qwen-Image-2.1.
    pub loras: Vec<edit::LoraFile>,
    /// Detected Wan 2.2 I2V models & missing hints.
    pub wan: animate::WanInventory,
    /// LoRAs matched against the primary detected Wan 2.2 backend.
    pub wan_loras: Vec<comfy::LoraFile>,
    /// Detected AI Video Editing (VACE / Lucy Edit) models & missing hints.
    pub v2v: video_edit::V2vInventory,
    /// LoRAs matched against the primary detected V2V backend.
    pub v2v_loras: Vec<comfy::LoraFile>,
    pub companion: companion::CompanionState,
    pub auto: auto::AutoState,
    _chores: upscaler::chores::Chores,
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
        let scratch = job::scratch_dir(&config.work_dir);
        let config_for_comfy = config.clone();
        let _ = std::thread::Builder::new().name("upscaler-sweep".into()).spawn(move || sweep_previews(&scratch));
        let prefs = prefs::Prefs::load();
        let companion = companion::CompanionState::new(&config, prefs.companion_enabled, tx.clone(), ctx);
        let mut app = Self {
            config,
            prefs,
            browsers: fetch::Browser::installed(),
            setup: None,
            items: Vec::new(),
            selected: None,
            running: false,
            next_id: 1,
            ytdlp_update: None,
            confirm: None,
            pending_links: Vec::new(),
            watcher: notify::Watcher::default(),
            comfy: comfy_for(&config_for_comfy),
            comfy_base: comfy::Comfy::find(&config_for_comfy.comfyui, &config_for_comfy.comfyui_models).map_err(|e| format!("{e:#}")),
            loras: Vec::new(),
            wan: animate::WanInventory::default(),
            wan_loras: Vec::new(),
            v2v: video_edit::V2vInventory::default(),
            v2v_loras: Vec::new(),
            _chores: upscaler::chores::start(companion.bridge.clone(), prefs::Prefs::load),
            companion,
            auto: auto::AutoState::default(),
            tx,
            rx,
            ctx: ctx.clone(),
            title: String::new(),
        };
        app.refresh_loras();
        app.refresh_wan();
        app.refresh_v2v();
        app.load_follows();
        app.check_setup();
        // Restore unfinished items from the previous run.
        let saved = prefs::SavedQueue::load();
        let mut restore_files = Vec::new();
        let mut from_before = Vec::new();
        let mut restore_links = Vec::new();
        for s in saved.items {
            if let Some(p) = s.path.filter(|p| p.is_file()) {
                if s.from.is_some() || s.download_only {
                    from_before.push((p.clone(), s.download_only, s.from));
                }
                restore_files.push(p);
            } else if let Some(l) = s.link.filter(|l| fetch::is_link(l)) {
                restore_links.push((l, s.download_only.then_some(IngestMode::DownloadOnly), s.from));
            }
        }
        // Videos dropped on the .exe, or opened with "Open with", arrive as arguments.
        // `--pair` (launched from the background daemon's system tray) opens straight to the QR modal.
        let mut open_pair = false;
        let args: Vec<PathBuf> = std::env::args_os()
            .skip(1)
            .filter(|a| {
                if a == "--pair" {
                    open_pair = true;
                    false
                } else {
                    true
                }
            })
            .map(PathBuf::from)
            .collect();
        let (links, files): (Vec<PathBuf>, Vec<PathBuf>) = args.into_iter().partition(|a| fetch::is_link(&a.to_string_lossy()));
        restore_files.extend(files);
        app.add(restore_files);
        for (path, download_only, from) in from_before {
            if let Some(i) = app.items.iter_mut().find(|i| i.path == path) {
                i.remote_mode = download_only.then_some(IngestMode::DownloadOnly);
                i.from = from;
            }
        }
        app.save_queue();
        restore_links.extend(links.iter().map(|l| (l.to_string_lossy().into_owned(), None, None)));
        app.pending_links = restore_links;
        if open_pair {
            app.companion.open = true;
            app.companion.load_report();
            app.companion.host_ip = upscaler::server::local_lan_ip();
            app.companion.rebuild_qr(ctx);
        }
        app
    }

    fn save_queue(&self) {
        let items = self
            .items
            .iter()
            // `upscaler::chores` brings the watched folder's again.
            .filter(|i| !matches!(i.status, Status::Done(_) | Status::Unusable(_)) && i.out_dir.is_none())
            .map(|i| prefs::SavedItem {
                path: (!i.path.as_os_str().is_empty()).then(|| i.path.clone()),
                link: i.link.clone(),
                custom_output: i.custom_output.then(|| i.output.clone()),
                download_only: i.remote_mode == Some(IngestMode::DownloadOnly),
                from: i.from.clone(),
            })
            .collect();
        prefs::SavedQueue { items }.save();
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

    /// Adds videos and pictures, and those directly inside folders, skipping ones already
    /// waiting and unfinished outputs.
    fn add(&mut self, paths: Vec<PathBuf>) {
        let mut files = Vec::new();
        for p in paths {
            if p.is_dir() {
                let mut inside: Vec<PathBuf> = std::fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()).filter(|f| f.is_file() && media::is_media_file(f)).collect();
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
                    trim_start: None,
                    trim_end: None,
                    clean: None,
                    smooth: false,
                },
                pic: None,
                output: PathBuf::new(),
                custom_output: false,
                status: Status::Analysing,
                estimate: None,
                free_scratch: None,
                free_output: None,
                preview: PreviewState { at: 0.33, ..Default::default() },
                video_edit: VideoEditState::default(),
                remote_mode: None,
                from: None,
                recorded: false,
                copy: None,
                out_dir: None,
                probing: false,
            });
            let current = self.selected.and_then(|s| self.item(s));
            if current.is_none_or(|i| matches!(i.status, Status::Done(_) | Status::Unusable(_))) {
                self.selected = Some(id);
            }
        }
        self.prefs.save();
        self.save_queue();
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
            let (comfyui, models) = (self.config.comfyui.clone(), self.config.comfyui_models.clone());
            self.spawn("upscaler-probe", move |tx| {
                let result = Media::probe(&tools, &path)
                    .and_then(|m| {
                        if m.is_image() {
                            picture::Offer::new(&m, tools.ai).map(|o| Analysis::Picture(Box::new(o.with_sharp_model(tools.x4plus.is_some()))))
                        } else {
                            Offer::new(&m, &gpu, tools.ai).map(|o| {
                                let smoother = upscaler::smooth::find(&comfyui, &models);
                                Analysis::Video(Box::new(o.with_sharp_model(tools.x4plus.is_some()).with_span2x_model(tools.span2x.is_some()).with_smoother(smoother)))
                            })
                        }
                    })
                    .map(|analysis| {
                        let media = match &analysis {
                            Analysis::Video(o) => &o.media,
                            Analysis::Picture(o) => &o.media,
                        };
                        let thumb = preview::thumbnail(&tools, media, 320, 180).map_err(|e| tracing::warn!("thumbnail: {e:#}")).ok();
                        (analysis, thumb)
                    });
                let _ = tx.send(Msg::Analysed(id, result.map_err(|e| format!("{e:#}"))));
            });
        }
    }

    /// Adds a video from a web link: it is downloaded first, then read like a dropped file.
    /// `mode` is what the phone asked for, if it came from there.
    fn add_link(&mut self, url: String, mode: Option<IngestMode>, from: Option<Origin>) {
        let url = url.trim().to_string();
        if let Some(item) = self.items.iter_mut().find(|i| i.link.as_deref() == Some(url.as_str()) && !matches!(i.status, Status::Done(_))) {
            if item.from.is_none() {
                item.from = from;
            }
            // Sent again after it failed: try again, the way it is asked for now.
            if mode.is_some() && matches!(item.status, Status::DownloadFailed(_)) {
                item.remote_mode = mode;
                let id = item.id;
                self.save_queue();
                self.download(id);
            }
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
                trim_start: None,
                trim_end: None,
                clean: None,
                smooth: false,
            },
            pic: None,
            output: PathBuf::new(),
            custom_output: false,
            status: Status::DownloadFailed(String::new()),
            estimate: None,
            free_scratch: None,
            free_output: None,
            preview: PreviewState { at: 0.33, ..Default::default() },
            video_edit: VideoEditState::default(),
            remote_mode: mode,
            from,
            recorded: false,
            copy: None,
            out_dir: None,
            probing: false,
        });
        self.selected = Some(id);
        self.save_queue();
        self.download(id);
    }

    /// Puts a link item in line for downloading (again), and starts it if there's room.
    fn download(&mut self, id: u64) {
        // While the app still checks this PC, the link waits: `Msg::Setup` starts it.
        if let Some(Err(why)) = &self.setup {
            let why = why.clone();
            if let Some(item) = self.item_mut(id) {
                item.status = Status::DownloadFailed(why);
            }
            return;
        }
        let Some(item) = self.item_mut(id) else { return };
        item.status = Status::DownloadWaiting;
        self.start_downloads();
    }

    /// Starts waiting downloads, oldest first, while fewer than [`MAX_DOWNLOADS`] run.
    fn start_downloads(&mut self) {
        let statuses: Vec<&Status> = self.items.iter().map(|i| &i.status).collect();
        let ids: Vec<u64> = downloads_to_start(&statuses).into_iter().map(|k| self.items[k].id).collect();
        for id in ids {
            self.begin_download(id);
        }
    }

    fn begin_download(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let dir = fetch::download_dir(&self.config);
        let sign_in = self.prefs.sign_in();
        let Some(item) = self.item_mut(id) else { return };
        let Some(url) = item.link.clone() else { return };
        let cancel = Cancel::default();
        item.status = Status::Downloading(Box::new(Work { progress: Progress::default(), started: Instant::now(), cancel: cancel.clone(), cancelling: false }));
        self.spawn("upscaler-download", move |tx| {
            let progress_tx = tx.clone();
            let result = fetch::download(&tools, &url, &dir, sign_in.as_ref(), &cancel, &mut |p| {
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
                    // Links that came in from the phone meanwhile.
                    let waiting: Vec<u64> = self.items.iter().filter(|i| matches!(i.status, Status::DownloadWaiting)).map(|i| i.id).collect();
                    for id in waiting {
                        self.download(id);
                    }
                    for (link, mode, from) in std::mem::take(&mut self.pending_links) {
                        self.add_link(link, mode, from);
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
                    self.save_queue();
                    self.start_downloads();
                }
                Msg::YtdlpUpdated(result) => self.ytdlp_update = Some(Some(result)),
                Msg::OriginalRecycled(id, result) => self.original_recycled(id, result),
                Msg::Analysed(id, result) => {
                    let (preferred, preferred_picture) = (self.prefs.choices, self.prefs.picture);
                    let edit_state = self.edit_start();
                    let config = self.config.clone();
                    let running = self.running;
                    let thumb = match &result {
                        Ok((_, Some(p))) => Some(self.texture(format!("thumb-{id}"), p)),
                        _ => None,
                    };
                    let Some(item) = self.item_mut(id) else { continue };
                    match result {
                        Ok((analysis, _)) => {
                            match analysis {
                                Analysis::Video(offer) => {
                                    item.choices = offer.choices_for(&preferred);
                                    item.offer = Some(offer);
                                }
                                Analysis::Picture(offer) => {
                                    let v = &offer.media.video;
                                    item.preview.quick_crop = preview::is_large_picture(v.width, v.height);
                                    item.pic = Some(PictureItem {
                                        choices: offer.choices_for(&preferred_picture),
                                        offer,
                                        made: None,
                                        edit: edit_state,
                                        animate: AnimateState::default(),
                                    });
                                }
                            }
                            item.thumb = thumb;
                            item.refresh(&config);
                            // Apply companion ingest mode when the item came from the phone.
                            match item.remote_mode {
                                Some(IngestMode::DownloadOnly) => item.status = downloaded(&item.path),
                                Some(IngestMode::Upscale) if item.blocker(&config).is_none() => {
                                    item.status = Status::Queued;
                                    self.running = true;
                                    self.start_next();
                                }
                                _ => {
                                    // Added while the queue runs: it joins the queue.
                                    item.status = if running && item.blocker(&config).is_none() { Status::Queued } else { Status::Ready };
                                }
                            }
                        }
                        // A link that is 4K already has nothing to upscale: its original is the result.
                        Err(why) if item.link.is_some() && item.path.is_file() && (item.remote_mode == Some(IngestMode::DownloadOnly) || options::is_largest_already(&why)) => {
                            item.output = item.path.clone();
                            item.status = downloaded(&item.path);
                        }
                        Err(message) => item.status = Status::Unusable(message),
                    }
                    self.save_queue();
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
                    self.save_queue();
                    self.start_next();
                }
                Msg::EditProgress(id, p) => {
                    if let Some((_, progress)) = self.item_mut(id).and_then(|i| i.pic.as_mut()).and_then(|p| p.edit.running.as_mut()) {
                        *progress = p;
                    }
                }
                Msg::Edited(id, result) => {
                    let textures = result.as_ref().ok().map(|d| (self.texture(format!("edit-before-{id}"), &d.before), self.texture(format!("edit-after-{id}"), &d.after)));
                    let Some(e) = self.item_mut(id).and_then(|i| i.pic.as_mut()).map(|p| &mut p.edit) else {
                        if let Ok(d) = result {
                            let _ = std::fs::remove_file(d.made);
                        }
                        continue;
                    };
                    e.running = None;
                    match (result, textures) {
                        (Ok(d), Some((before, after))) => {
                            if let Some(old) = e.result.take() {
                                let _ = std::fs::remove_file(old.made);
                            }
                            e.result = Some(EditResult { made: d.made, warning: d.warning, choices: d.choices, before, after, size: d.size });
                            e.error = None;
                            e.view = compare::View::default();
                        }
                        (Err(why), _) => e.error = (why != CANCELLED).then_some(why),
                        (Ok(_), None) => {}
                    }
                }
                Msg::Original(id, result) => {
                    let texture = result.map(|p| self.texture(format!("edit-original-{id}"), &p));
                    if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                        match texture {
                            Ok(t) => p.edit.original = Some(t),
                            Err(why) => {
                                p.edit.view.marking = false;
                                p.edit.error = Some(why);
                            }
                        }
                    }
                }
                Msg::AnimateProgress(id, p) => {
                    if let Some((_, progress)) = self.item_mut(id).and_then(|i| i.pic.as_mut()).and_then(|p| p.animate.running.as_mut()) {
                        *progress = p;
                    }
                }
                Msg::Animated(id, result) => {
                    let tex = result.as_ref().ok().and_then(|d| d.preview_frame.as_ref().map(|f| self.texture(format!("anim-preview-{id}"), f)));
                    let Some(a) = self.item_mut(id).and_then(|i| i.pic.as_mut()).map(|p| &mut p.animate) else {
                        if let Ok(d) = result {
                            let _ = std::fs::remove_file(d.made);
                        }
                        continue;
                    };
                    a.running = None;
                    match result {
                        Ok(d) => {
                            if let Some(old) = a.result.take() {
                                let _ = std::fs::remove_file(old.made);
                            }
                            a.result = Some(AnimateResult {
                                made: d.made,
                                backend_label: d.backend_label,
                                warning: d.warning,
                                choices: d.choices,
                                preview_frame: tex,
                                size: d.size,
                                duration: d.duration,
                                fps: d.fps,
                                bytes: d.bytes,
                            });
                            a.error = None;
                        }
                        Err(why) => a.error = (why != CANCELLED).then_some(why),
                    }
                }
                Msg::VideoEditProgress(id, p) => {
                    if let Some((_, progress)) = self.item_mut(id).and_then(|i| i.video_edit.running.as_mut()) {
                        *progress = p;
                    }
                }
                Msg::VideoEdited(id, result) => {
                    let tex = result.as_ref().ok().and_then(|d| d.preview_frame.as_ref().map(|f| self.texture(format!("v2v-preview-{id}"), f)));
                    let Some(ve) = self.item_mut(id).map(|i| &mut i.video_edit) else {
                        if let Ok(d) = result {
                            let _ = std::fs::remove_file(d.made);
                        }
                        continue;
                    };
                    ve.running = None;
                    match result {
                        Ok(d) => {
                            if let Some(old) = ve.result.take() {
                                let _ = std::fs::remove_file(old.made);
                            }
                            ve.result = Some(VideoEditResult {
                                made: d.made,
                                backend_label: d.backend_label,
                                start: d.start,
                                duration: d.duration,
                                warning: d.warning,
                                choices: d.choices,
                                preview_frame: tex,
                                size: d.size,
                                fps: d.fps,
                                bytes: d.bytes,
                            });
                            ve.error = None;
                        }
                        Err(why) => ve.error = (why != CANCELLED).then_some(why),
                    }
                }
                Msg::VideoSpliced(id, result) => {
                    if let Some(item) = self.item_mut(id) {
                        item.video_edit.splicing = false;
                        match result {
                            Ok(target) => {
                                item.video_edit.error = None;
                                let next = self.next_id;
                                self.add(vec![target]);
                                if self.item(next).is_some() {
                                    self.selected = Some(next);
                                }
                            }
                            Err(why) => item.video_edit.error = Some(why),
                        }
                    }
                }
                Msg::FrameCaptured(id, result) => match result {
                    Ok(target) => {
                        let next = self.next_id;
                        self.add(vec![target]);
                        if self.item(next).is_some() {
                            self.selected = Some(next);
                        }
                    }
                    Err(why) => {
                        if let Some(item) = self.item_mut(id) {
                            item.video_edit.error = Some(why);
                        }
                    }
                },
                Msg::Preview(id, key, result) => {
                    let textures = result.as_ref().ok().map(|d| (self.texture(format!("before-{id}"), &d.before), self.texture(format!("after-{id}"), &d.after)));
                    let Some(item) = self.item_mut(id) else {
                        if let Ok(PreviewDone { made: Some((_, f)), .. }) = result {
                            let _ = std::fs::remove_file(f);
                        }
                        continue;
                    };
                    if item.preview.pending == Some(key) {
                        item.preview.pending = None;
                        item.preview.cancel = None;
                    } else {
                        // Stale preview from before an option change; clean up any temp file.
                        if let Ok(PreviewDone { made: Some((_, f)), .. }) = result {
                            let _ = std::fs::remove_file(f);
                        }
                        continue;
                    }
                    match (result, textures) {
                        (Ok(done), Some((b, a))) => {
                            item.preview.shown = Some((key, b, a));
                            item.preview.error = None;
                            if let (Some(p), Some(made)) = (&mut item.pic, done.made) {
                                p.drop_preview_made();
                                p.made = Some(made);
                            }
                        }
                        (Err(e), _) if e == CANCELLED => {}
                        (Err(e), _) => item.preview.error = Some(e),
                        (Ok(_), None) => {}
                    }
                }
                Msg::CopyProgress(id, f) => {
                    if let Some(c) = self.item_mut(id).and_then(|i| i.copy.as_mut()) {
                        c.fraction = f;
                    }
                }
                Msg::Copied(id, result) => {
                    if let Some(i) = self.item_mut(id) {
                        if result.as_ref().is_err_and(|e| e == CANCELLED) {
                            i.copy = None;
                        } else if let Some(c) = &mut i.copy {
                            c.result = Some(result);
                        }
                    }
                }
                Msg::Remote(cmd) => self.handle_remote(cmd),
                Msg::Auto(news) => self.auto_news(news),
            }
        }
        self.record_finished();
        // Always asked, so that what happens in front of the user isn't told later.
        let news = self.watcher.update(self.items.iter().map(|i| (i.id, companion::state_of(&i.status))));
        if let Some((title, text)) = news
            && !self.ctx.input(|i| i.focused)
        {
            self.spawn("upscaler-notify", move |_| notify::show(&title, &text));
        }
    }

    /// Puts finished items that a phone sent into its library.
    fn record_finished(&mut self) {
        let Some(tools) = self.tools().cloned() else { return };
        for i in &mut self.items {
            let Status::Done(d) = &i.status else {
                i.recorded = false;
                continue;
            };
            if i.recorded {
                continue;
            }
            i.recorded = true;
            if let Some(from) = &i.from {
                upscaler::library::record(from, i.link.clone(), &d.output, &tools);
            }
        }
    }

    fn start_copy(&mut self, id: u64, preset: share::Preset) {
        let Some(tools) = self.tools().cloned() else { return };
        let Some(item) = self.item_mut(id) else { return };
        let Status::Done(d) = &item.status else { return };
        let (file, cancel) = (d.output.clone(), Cancel::default());
        item.copy = Some(CopyState { preset, cancel: cancel.clone(), fraction: None, result: None });
        self.spawn("upscaler-copy", move |tx| {
            let progress_tx = tx.clone();
            let result = share::make(&tools, &file, preset, &cancel, &mut |p| {
                let _ = progress_tx.send(Msg::CopyProgress(id, p.fraction));
            });
            let result = result.map(|f| {
                let bytes = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
                (f, bytes)
            });
            let _ = tx.send(Msg::Copied(id, result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") })));
        });
    }

    fn handle_remote(&mut self, cmd: companion::RemoteCmd) {
        use companion::RemoteCmd;
        match cmd {
            RemoteCmd::IngestLink(url, mode, from) => {
                self.add_link(url, Some(mode), from);
            }
            RemoteCmd::IngestFile(path, mode, from) => {
                let before = self.items.len();
                self.add(vec![path]);
                if self.items.len() > before
                    && let Some(item) = self.items.last_mut()
                {
                    item.remote_mode = Some(mode);
                    item.from = from;
                    self.save_queue();
                }
            }
            RemoteCmd::IngestWatched(path, out_dir) => {
                // In the queue already, from an earlier run or added by hand: that one goes there.
                if !self.items.iter().any(|i| i.path == path && !matches!(i.status, Status::Done(_))) {
                    self.add(vec![path.clone()]);
                }
                let config = self.config.clone();
                let Some(item) = self.items.iter_mut().rfind(|i| i.path == path && !matches!(i.status, Status::Done(_))) else { return };
                item.remote_mode = Some(IngestMode::Upscale);
                item.out_dir = Some(out_dir);
                item.refresh(&config);
                let id = item.id;
                self.save_queue();
                self.handle_remote(RemoteCmd::Start(id));
            }
            RemoteCmd::Start(id) => {
                let config = self.config.clone();
                if let Some(item) = self.item_mut(id)
                    && matches!(item.status, Status::Ready | Status::Failed(_))
                    && item.blocker(&config).is_none()
                {
                    item.status = Status::Queued;
                    self.running = true;
                    self.start_next();
                }
            }
            RemoteCmd::StartAll => self.handle(Action::Start),
            RemoteCmd::PhoneReport(report) => {
                self.companion.report = Some(report);
                self.companion.open = true;
            }
            RemoteCmd::Cancel(id) => {
                if let Some(Item { status: Status::Working(w) | Status::Downloading(w), .. }) = self.item_mut(id) {
                    w.cancel.cancel();
                    w.cancelling = true;
                } else if let Some(item) = self.item_mut(id)
                    && matches!(item.status, Status::Queued)
                {
                    item.status = Status::Ready;
                }
            }
            RemoteCmd::Retry(id) => {
                let is_dl = self.item(id).is_some_and(|i| matches!(i.status, Status::DownloadFailed(_)));
                if is_dl {
                    self.download(id);
                } else {
                    self.handle(Action::Retry(id));
                }
            }
            RemoteCmd::Remove(id) => self.handle(Action::Remove(id)),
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
        if item.pic.is_some() {
            return self.start_picture();
        }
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

    /// Starts the next queued item, a picture: its preview's file when that was made with the
    /// same choices, else the job.
    fn start_picture(&mut self) {
        let Some(tools) = self.tools().cloned() else { return };
        let config = self.config.clone();
        let Some(item) = self.items.iter_mut().find(|i| matches!(i.status, Status::Queued)) else { return };
        let plan = match item.picture_plan() {
            Some(p) => p,
            None => {
                item.status = Status::Failed("these options can't be used for this picture".into());
                return self.start_next();
            }
        };
        let id = item.id;
        let use_made = !item.preview.quick_crop;
        let made = item.pic.as_mut().and_then(|p| {
            let fits = use_made && p.made.as_ref().is_some_and(|(c, f)| *c == p.choices && f.is_file());
            if fits {
                p.made.take().map(|(_, f)| f)
            } else {
                p.drop_preview_made();
                None
            }
        });
        let cancel = Cancel::default();
        item.status = Status::Working(Box::new(Work { progress: Progress::default(), started: Instant::now(), cancel: cancel.clone(), cancelling: false }));
        let (model, work_dir) = (config.realesrgan_model.clone(), config.work_dir.clone());
        self.spawn("upscaler-job", move |tx| {
            let result = match made {
                Some(file) => save_made(&file, &plan.output),
                None => {
                    let settings = Settings { tools: &tools, realesrgan_model: &model, work_dir: &work_dir };
                    let progress_tx = tx.clone();
                    job::run_picture(&settings, &plan, &cancel, &mut |p| {
                        let _ = progress_tx.send(Msg::Progress(id, p));
                    })
                }
            };
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Finished(id, result));
        });
    }

    fn request_preview(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let config = self.config.clone();
        let Some(item) = self.item_mut(id) else { return };
        let key = item.preview_key();
        if item.is_picture() {
            return Self::request_picture_preview(self, id, key, tools, config);
        }
        let Some(plan) = item.plan(&config.realesrgan_model) else { return };
        if item.preview.pending == Some(key) {
            return;
        }
        item.preview.cancel_pending();
        let cancel = Cancel::default();
        item.preview.pending = Some(key);
        item.preview.cancel = Some(cancel.clone());
        item.preview.debounce_until = None;
        item.preview.error = None;
        let at = key.at_ms as f64 / 1000.0;
        let scratch = job::scratch_dir(&config.work_dir);
        self.spawn("upscaler-preview", move |tx| {
            let result = preview::before(&tools, &plan, at)
                .and_then(|before| preview::after(&tools, &plan, at, &config.realesrgan_model, &scratch, &cancel).map(|after| PreviewDone { before, after, made: None }));
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Preview(id, key, result));
        });
    }

    /// A picture's preview is the job itself, written to the scratch folder; the result is
    /// shown, and kept for Start.
    fn request_picture_preview(&mut self, id: u64, key: PreviewKey, tools: Tools, config: Config) {
        let Some(item) = self.item_mut(id) else { return };
        let Some(mut plan) = item.picture_plan() else { return };
        if item.preview.pending == Some(key) {
            return;
        }
        let Some(choices) = item.pic.as_ref().map(|p| p.choices) else { return };
        item.preview.cancel_pending();
        let cancel = Cancel::default();
        item.preview.pending = Some(key);
        item.preview.cancel = Some(cancel.clone());
        item.preview.debounce_until = None;
        item.preview.error = None;
        if key.quick_crop {
            let scratch = job::scratch_dir(&config.work_dir);
            self.spawn("upscaler-preview", move |tx| {
                let result = preview::picture_crop_pair(&tools, &plan, &scratch, &cancel)
                    .map(|(before, after)| PreviewDone { before, after, made: None });
                let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
                let _ = tx.send(Msg::Preview(id, key, result));
            });
            return;
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        plan.output = job::scratch_dir(&config.work_dir).join(format!("upscaler-preview-{}-{id}-{stamp}.{}", std::process::id(), choices.format.ext()));
        self.spawn("upscaler-preview", move |tx| {
            let settings = Settings { tools: &tools, realesrgan_model: &config.realesrgan_model, work_dir: &config.work_dir };
            let result = job::run_picture(&settings, &plan, &cancel, &mut |_| {}).and_then(|made| {
                let pair = preview::picture_pair(&tools, &plan.input, &made, (plan.width, plan.height));
                if pair.is_err() {
                    let _ = std::fs::remove_file(&made);
                }
                pair.map(|(before, after)| PreviewDone { before, after, made: Some((choices, made)) })
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Preview(id, key, result));
        });
    }

    /// Runs the AI edit of the picture `id` on a thread, with the kept ComfyUI server.
    fn start_edit(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        if self.comfy.is_err() {
            self.comfy = comfy_for(&self.config);
            self.refresh_loras();
        }
        let comfy = match &self.comfy {
            Ok(c) => c.clone(),
            Err(e) => {
                let e = e.clone();
                if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                    p.edit.error = Some(e);
                }
                return;
            }
        };
        let scratch = job::scratch_dir(&self.config.work_dir);
        let Some(item) = self.item_mut(id) else { return };
        let original = item.path.clone();
        let Some(p) = item.pic.as_mut() else { return };
        if p.edit.running.is_some() {
            return;
        }
        let cancel = Cancel::default();
        let choices = p.edit.choices.clone();
        p.edit.running = Some((cancel.clone(), Progress { stage: "Starting".into(), ..Progress::default() }));
        p.edit.error = None;
        self.spawn("upscaler-edit", move |tx| {
            let progress_tx = tx.clone();
            let result = edit::run(&tools, &comfy, &scratch, &original, &choices, &cancel, &mut |p| {
                let _ = progress_tx.send(Msg::EditProgress(id, p));
            })
            .and_then(|made| {
                let edit::Edited { path: made, warning } = made;
                let m = Media::probe(&tools, &made)?;
                let size = (m.video.width, m.video.height);
                let (before, after) = preview::picture_pair(&tools, &original, &made, size)?;
                Ok(EditDone { made, warning, choices, before, after, size })
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Edited(id, result));
        });
    }

    /// The next drag on picture `id` marks the place to fill in. That needs the whole picture
    /// on show, which is read the first time.
    fn mark_place(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let Some(item) = self.item_mut(id) else { return };
        let path = item.path.clone();
        let Some(p) = item.pic.as_mut() else { return };
        p.edit.view.marking = true;
        p.edit.error = None;
        if p.edit.original.is_some() || p.edit.result.is_some() {
            return;
        }
        let v = &p.offer.media.video;
        let size = (v.width, v.height);
        self.spawn("upscaler-original", move |tx| {
            let _ = tx.send(Msg::Original(id, preview::original_picture(&tools, &path, size).map_err(|e| format!("{e:#}"))));
        });
    }

    /// Lists ComfyUI's LoRAs again (reading each file's header, which is quick).
    fn refresh_loras(&mut self) {
        self.loras = self.comfy.as_ref().map(|c| c.loras()).unwrap_or_default();
    }

    /// Rescans ComfyUI's models folder for installed Wan 2.2 I2V models and LoRAs.
    fn refresh_wan(&mut self) {
        if self.comfy_base.is_err() {
            self.comfy_base = comfy::Comfy::find(&self.config.comfyui, &self.config.comfyui_models).map_err(|e| format!("{e:#}"));
        }
        if let Ok(c) = &self.comfy_base {
            self.wan = c.wan_inventory();
            self.wan_loras = self.wan.backends.first().map(|b| c.wan_loras(b)).unwrap_or_default();
        } else {
            self.wan = animate::WanInventory::default();
            self.wan_loras.clear();
        }
    }

    /// Runs Wan 2.2 Image-to-Video on picture `id` using the shared kept ComfyUI server.
    fn start_animate(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        if self.comfy_base.is_err() || !self.wan.is_ready() {
            self.refresh_wan();
        }
        let comfy = match &self.comfy_base {
            Ok(c) => c.clone(),
            Err(e) => {
                let e = e.clone();
                if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                    p.animate.error = Some(e);
                }
                return;
            }
        };
        let scratch = job::scratch_dir(&self.config.work_dir);
        let Some(item) = self.item_mut(id) else { return };
        let original = item.path.clone();
        let Some(p) = item.pic.as_mut() else { return };
        if p.animate.running.is_some() {
            return;
        }
        let cancel = Cancel::default();
        let choices = p.animate.choices.clone();
        p.animate.running = Some((cancel.clone(), Progress { stage: "Starting".into(), ..Progress::default() }));
        p.animate.error = None;
        self.spawn("upscaler-animate", move |tx| {
            let progress_tx = tx.clone();
            let result = animate::run(&tools, &comfy, &scratch, &original, &choices, &cancel, &mut |p| {
                let _ = progress_tx.send(Msg::AnimateProgress(id, p));
            })
            .and_then(|made| {
                let animate::Animated { path: made, backend_label, warning } = made;
                let m = Media::probe(&tools, &made)?;
                let size = (m.video.width, m.video.height);
                let duration = m.duration.unwrap_or(0.0);
                let fps = m.video.fps;
                let bytes = std::fs::metadata(&made).map(|md| md.len()).unwrap_or(m.file_size);
                let preview_frame = preview::thumbnail(&tools, &m, 960, 540).ok();
                Ok(AnimateDone { made, backend_label, warning, choices, preview_frame, size, duration, fps, bytes })
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Animated(id, result));
        });
    }

    /// Saves the generated video clip next to the original photo and adds it to the queue, selected.
    fn keep_animate(&mut self, id: u64) {
        let Some(item) = self.item_mut(id) else { return };
        let original = item.path.clone();
        let Some(r) = item.pic.as_mut().and_then(|p| p.animate.result.take()) else { return };
        let target = animate::default_output(&original, Path::exists);
        match animate::save(&r.made, &target) {
            Ok(()) => {
                let next = self.next_id;
                self.add(vec![target]);
                if self.item(next).is_some() {
                    self.selected = Some(next);
                }
            }
            Err(e) => {
                if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                    p.animate.error = Some(format!("{e:#}"));
                    p.animate.result = Some(r);
                }
            }
        }
    }

    /// Rescans ComfyUI's models folder for installed AI Video Editing (VACE / Lucy Edit) models & LoRAs.
    fn refresh_v2v(&mut self) {
        if self.comfy_base.is_err() {
            self.comfy_base = comfy::Comfy::find(&self.config.comfyui, &self.config.comfyui_models).map_err(|e| format!("{e:#}"));
        }
        if let Ok(c) = &self.comfy_base {
            self.v2v = c.v2v_inventory();
            self.v2v_loras = self.v2v.backends.first().map(|b| c.v2v_loras(b)).unwrap_or_default();
        } else {
            self.v2v = video_edit::V2vInventory::default();
            self.v2v_loras.clear();
        }
    }

    /// Runs AI Video Editing on video `id` using the shared kept ComfyUI server.
    fn start_video_edit(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        if self.comfy_base.is_err() || !self.v2v.is_ready() {
            self.refresh_v2v();
        }
        let comfy = match &self.comfy_base {
            Ok(c) => c.clone(),
            Err(e) => {
                let e = e.clone();
                if let Some(item) = self.item_mut(id) {
                    item.video_edit.error = Some(e);
                }
                return;
            }
        };
        let scratch = job::scratch_dir(&self.config.work_dir);
        let Some(item) = self.item_mut(id) else { return };
        if item.offer.is_none() || item.video_edit.running.is_some() {
            return;
        }
        let original = item.path.clone();
        let cancel = Cancel::default();
        let choices = item.video_edit.choices.clone();
        item.video_edit.running = Some((cancel.clone(), Progress { stage: "Starting".into(), ..Progress::default() }));
        item.video_edit.error = None;
        self.spawn("upscaler-v2v", move |tx| {
            let progress_tx = tx.clone();
            let result = video_edit::run(&tools, &comfy, &scratch, &original, &choices, &cancel, &mut |p| {
                let _ = progress_tx.send(Msg::VideoEditProgress(id, p));
            })
            .and_then(|made| {
                let video_edit::EditedVideo { path: made, backend_label, start, duration, warning } = made;
                let m = Media::probe(&tools, &made)?;
                let size = (m.video.width, m.video.height);
                let fps = m.video.fps;
                let bytes = std::fs::metadata(&made).map(|md| md.len()).unwrap_or(m.file_size);
                let preview_frame = preview::thumbnail(&tools, &m, 960, 540).ok();
                Ok(VideoEditDone { made, backend_label, start, duration, warning, choices, preview_frame, size, fps, bytes })
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::VideoEdited(id, result));
        });
    }

    /// Saves the edited clip next to the original video and adds it to the queue, selected.
    fn keep_video_edit(&mut self, id: u64) {
        let Some(item) = self.item_mut(id) else { return };
        let original = item.path.clone();
        let Some(r) = item.video_edit.result.take() else { return };
        let target = video_edit::default_output(&original, Path::exists);
        match video_edit::save(&r.made, &target) {
            Ok(()) => {
                let next = self.next_id;
                self.add(vec![target]);
                if self.item(next).is_some() {
                    self.selected = Some(next);
                }
            }
            Err(e) => {
                if let Some(item) = self.item_mut(id) {
                    item.video_edit.error = Some(format!("{e:#}"));
                    item.video_edit.result = Some(r);
                }
            }
        }
    }

    /// Splices the edited short clip back into the full original video in the background.
    fn splice_video_edit(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let Some(item) = self.item_mut(id) else { return };
        if item.video_edit.splicing {
            return;
        }
        let original = item.path.clone();
        let Some(r) = &item.video_edit.result else { return };
        let clip = r.made.clone();
        let (start, duration) = (r.start, r.duration);
        let target = video_edit::default_spliced_output(&original, Path::exists);
        item.video_edit.splicing = true;
        item.video_edit.error = None;
        self.spawn("upscaler-splice", move |tx| {
            let res = video_edit::splice(&tools, &original, &clip, start, duration, &target)
                .map(|()| target)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::VideoSpliced(id, res));
        });
    }

    /// Extracts the current preview frame of video `id` to a PNG and adds it to the queue.
    fn capture_frame(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let Some(item) = self.item(id) else { return };
        let Some(offer) = &item.offer else { return };
        let original = item.path.clone();
        let at_secs = preview::moment(&offer.media, f64::from(item.preview.at));
        let target = video_edit::default_frame_output(&original, Path::exists);
        self.spawn("upscaler-frame", move |tx| {
            let res = video_edit::extract_frame(&tools, &original, at_secs, &target)
                .map(|()| target)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::FrameCaptured(id, res));
        });
    }

    /// The edit choices a new picture starts with: the remembered LoRA, if it is still there.
    fn edit_start(&self) -> EditState {
        let lora = self.prefs.edit_lora.as_ref().filter(|name| self.loras.iter().any(|f| &f.name == *name && f.fit.usable()));
        let lora = lora.map(|name| edit::Lora { name: name.clone(), strength: self.prefs.edit_lora_strength.unwrap_or(1.0) });
        EditState { choices: edit::Choices { lora, ..edit::Choices::default() }, ..EditState::default() }
    }

    /// Saves the made edit next to the original and adds it to the queue, selected.
    fn keep_edit(&mut self, id: u64) {
        let Some(item) = self.item_mut(id) else { return };
        let original = item.path.clone();
        let Some(r) = item.pic.as_mut().and_then(|p| p.edit.result.take()) else { return };
        let target = edit::default_output(&original, Path::exists);
        match edit::save(&r.made, &target) {
            Ok(()) => {
                let next = self.next_id;
                self.add(vec![target]);
                if self.item(next).is_some() {
                    self.selected = Some(next);
                }
            }
            Err(e) => {
                if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                    p.edit.error = Some(format!("{e:#}"));
                    p.edit.result = Some(r);
                }
            }
        }
    }

    fn handle(&mut self, action: Action) {
        match action {
            Action::Pick => {
                let both: Vec<&str> = VIDEO_EXTENSIONS.iter().chain(IMAGE_EXTENSIONS).copied().collect();
                let mut dialog = rfd::FileDialog::new()
                    .set_title("Add videos or pictures to upscale")
                    .add_filter("Videos and pictures", &both)
                    .add_filter("Videos", VIDEO_EXTENSIONS)
                    .add_filter("Pictures", IMAGE_EXTENSIONS)
                    .add_filter("All files", &["*"]);
                if let Some(dir) = &self.prefs.last_dir {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(paths) = dialog.pick_files() {
                    self.add(paths);
                }
            }
            Action::PickFolder => {
                let mut dialog = rfd::FileDialog::new().set_title("Add a folder of videos or pictures");
                if let Some(dir) = &self.prefs.last_dir {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(dir) = dialog.pick_folder() {
                    self.add(vec![dir]);
                }
            }
            Action::Add(paths) => self.add(paths),
            Action::Select(id) => self.selected = Some(id),
            Action::AddLink(url) => self.link_given(url),
            Action::Auto(a) => self.auto_do(a),
            Action::Copy(id, preset) => self.start_copy(id, preset),
            Action::CancelCopy(id) => {
                if let Some(c) = self.item_mut(id).and_then(|i| i.copy.as_mut()) {
                    c.cancel.cancel();
                }
            }
            Action::RetryDownload(id) => self.download(id),
            Action::UpdateYtdlp => self.update_ytdlp(),
            Action::PickCookies => {
                let file = rfd::FileDialog::new().set_title("Cookies file (cookies.txt, Netscape format)").add_filter("Cookies file", &["txt"]).pick_file();
                if let Some(file) = file {
                    self.handle(Action::SetSignIn(Some(fetch::SignIn::Cookies(file))));
                }
            }
            Action::SetSignIn(s) => {
                (self.prefs.sign_in, self.prefs.cookies_file) = match s {
                    Some(fetch::SignIn::Browser(b)) => (Some(b), None),
                    Some(fetch::SignIn::Cookies(f)) => (None, Some(f)),
                    None => (None, None),
                };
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
                if let Some(item) = self.item_mut(id) {
                    item.preview.cancel_pending();
                    item.video_edit.drop_result();
                    if let Some(c) = &item.copy {
                        c.cancel.cancel();
                    }
                    if let Some(p) = item.pic.as_mut() {
                        p.drop_made();
                    }
                }
                self.items.retain(|i| i.id != id);
                if self.selected == Some(id) {
                    self.selected = at.and_then(|a| self.items.get(a.min(self.items.len().saturating_sub(1)))).map(|i| i.id);
                }
                self.save_queue();
            }
            Action::ClearFinished => {
                for i in self.items.iter_mut().filter(|i| matches!(i.status, Status::Done(_))) {
                    i.video_edit.drop_result();
                    if let Some(p) = &mut i.pic {
                        p.drop_made();
                    }
                }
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
                // The user is here, and has other plans.
                self.auto_do(auto::Auto::WhenDone(upscaler::power::WhenDone::Nothing));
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
                    item.preview.debounce();
                    match &item.pic {
                        Some(p) => {
                            // The format is remembered only when it isn't simply the original's.
                            let format = (p.choices.format != p.offer.recommended.format).then_some(p.choices.format);
                            self.prefs.picture = picture::Preferred { size: Some(p.choices.size), format };
                        }
                        None => self.prefs.choices = Preferred::from(&item.choices),
                    }
                    self.prefs.save();
                    self.save_queue();
                }
            }
            Action::ApplyToAll(id) => {
                let config = self.config.clone();
                if let Some(p) = self.item(id).and_then(|i| i.pic.as_ref()) {
                    let preferred = picture::Preferred { size: Some(p.choices.size), format: Some(p.choices.format) };
                    let (method, sharp) = (p.choices.method, p.choices.sharp);
                    for i in self.items.iter_mut().filter(|i| i.id != id && i.editable()) {
                        if let Some(q) = &mut i.pic {
                            let mut c = q.offer.choices_for(&preferred);
                            c.method = if q.offer.ai.is_ok() { method } else { Method::Fast };
                            c.sharp = sharp && q.offer.styles;
                            q.choices = c;
                            i.refresh(&config);
                        }
                    }
                    return;
                }
                let Some((preferred, method, smooth)) = self.item(id).map(|i| (Preferred::from(&i.choices), i.choices.method, i.choices.smooth)) else { return };
                for i in self.items.iter_mut().filter(|i| i.id != id && i.editable()) {
                    if let Some(offer) = &i.offer {
                        let mut c = offer.choices_for(&preferred);
                        c.method = if offer.ai.is_ok() { method } else { Method::Fast };
                        c.deinterlace = i.choices.deinterlace;
                        c.trim_start = i.choices.trim_start;
                        c.trim_end = i.choices.trim_end;
                        c.clean = i.choices.clean;
                        c.smooth = smooth && offer.can_smooth().is_ok();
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
            Action::ToggleQuickCrop(id) => {
                if let Some(item) = self.item_mut(id) {
                    item.preview.quick_crop = !item.preview.quick_crop;
                    item.preview.cancel_pending();
                    item.preview.debounce_until = None;
                    item.preview.error = None;
                    item.preview.view = compare::View::default();
                    if item.preview.quick_crop
                        && let Some(p) = &mut item.pic
                    {
                        p.drop_preview_made();
                    }
                }
            }
            Action::Redo(id) => {
                if let Some(i) = self.item_mut(id)
                    && let Status::Done(d) = &i.status
                    && !d.original_gone
                {
                    i.status = Status::Ready;
                    self.selected = Some(id);
                }
            }
            Action::Edit(id) => self.start_edit(id),
            Action::CancelEdit(id) => {
                if let Some((cancel, _)) = self.item_mut(id).and_then(|i| i.pic.as_mut()).and_then(|p| p.edit.running.as_ref()) {
                    cancel.cancel();
                }
            }
            Action::KeepEdit(id) => self.keep_edit(id),
            Action::MarkPlace(id) => self.mark_place(id),
            Action::EditLoraChanged(id) => {
                let lora = self.item(id).and_then(|i| i.pic.as_ref()).map(|p| p.edit.choices.lora.clone());
                if let Some(lora) = lora {
                    self.prefs.edit_lora = lora.as_ref().map(|l| l.name.clone());
                    if let Some(l) = lora {
                        self.prefs.edit_lora_strength = Some(l.strength);
                    }
                    self.prefs.save();
                }
            }
            Action::RefreshLoras => self.refresh_loras(),
            Action::DiscardEdit(id) => {
                if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                    p.edit.drop_result();
                }
            }
            Action::Animate(id) => self.start_animate(id),
            Action::CancelAnimate(id) => {
                if let Some((cancel, _)) = self.item_mut(id).and_then(|i| i.pic.as_mut()).and_then(|p| p.animate.running.as_ref()) {
                    cancel.cancel();
                }
            }
            Action::KeepAnimate(id) => self.keep_animate(id),
            Action::DiscardAnimate(id) => {
                if let Some(p) = self.item_mut(id).and_then(|i| i.pic.as_mut()) {
                    p.animate.drop_result();
                }
            }
            Action::RefreshWan => self.refresh_wan(),
            Action::EditVideo(id) => self.start_video_edit(id),
            Action::CancelVideoEdit(id) => {
                if let Some((cancel, _)) = self.item_mut(id).and_then(|i| i.video_edit.running.as_ref()) {
                    cancel.cancel();
                }
            }
            Action::KeepVideoEdit(id) => self.keep_video_edit(id),
            Action::SpliceVideoEdit(id) => self.splice_video_edit(id),
            Action::DiscardVideoEdit(id) => {
                if let Some(item) = self.item_mut(id) {
                    item.video_edit.drop_result();
                }
            }
            Action::RefreshV2v => self.refresh_v2v(),
            Action::CaptureFrame(id) => self.capture_frame(id),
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
            Action::ToggleCompanionModal => {
                self.companion.open = !self.companion.open;
                if self.companion.open {
                    self.companion.load_report();
                    self.companion.host_ip = upscaler::server::local_lan_ip();
                    self.companion.rebuild_qr(&self.ctx);
                }
            }
            Action::SetCompanionEnabled(on) => {
                self.prefs.companion_enabled = on;
                self.prefs.save();
                if on {
                    self.companion.start(&self.config, &self.ctx);
                } else {
                    self.companion.stop();
                }
            }
            Action::RotateCompanionToken => {
                self.companion.rotate(&self.config, &self.ctx);
            }
            Action::InstallCompanionDaemon => {
                match std::env::current_exe().map(|e| e.with_file_name(if cfg!(windows) { "upscaler-daemon.exe" } else { "upscaler-daemon" })) {
                    Ok(exe) => match upscaler::server::install_startup(&exe) {
                        Ok(link) => {
                            if exe.is_file() {
                                let _ = tools::command(&exe).spawn();
                            }
                            self.companion.startup_note = Some(format!("Registered background daemon in Startup ({})", link.display()));
                        }
                        Err(e) => self.companion.error = Some(format!("{e:#}")),
                    },
                    Err(e) => self.companion.error = Some(format!("{e:#}")),
                }
            }
        }
    }

    fn update_title(&mut self) {
        let title = match self.working().map(|i| &i.status) {
            Some(Status::Working(w)) => match w.progress.fraction {
                Some(f) => format!("{:.0}% · {}", f * 100.0, upscaler::APP_NAME),
                None => format!("Working · {}", upscaler::APP_NAME),
            },
            _ => upscaler::APP_NAME.into(),
        };
        if title != self.title {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }
}

pub const CANCELLED: &str = "cancelled";

/// The ComfyUI for AI edits, with Qwen-Image-2.1's files, or why it can't edit.
fn comfy_for(config: &Config) -> Result<edit::Comfy, String> {
    let comfy = edit::Comfy::find(&config.comfyui, &config.comfyui_models).map_err(|e| format!("{e:#}"))?;
    let missing = comfy.missing();
    if missing.is_empty() {
        Ok(comfy)
    } else {
        Err(format!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}.", comfy.models.display(), missing.join(", ")))
    }
}

/// Removes picture previews an earlier run left behind (one that was closed by force), once
/// they are an hour old so that another window's are left alone.
fn sweep_previews(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3600));
        if old && e.file_name().to_string_lossy().starts_with("upscaler-preview-") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Puts a picture made by the preview at `output`: moved when it can be, copied across drives.
fn save_made(made: &Path, output: &Path) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if std::fs::rename(made, output).is_err() {
        let partial = job::partial_path(output);
        std::fs::copy(made, &partial).with_context(|| format!("copying the picture to {}", output.display()))?;
        std::fs::rename(&partial, output).with_context(|| format!("renaming {} into place", partial.display()))?;
        let _ = std::fs::remove_file(made);
    }
    Ok(output.to_path_buf())
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive();
        self.auto_tick(ui);
        let mut actions = Vec::new();

        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            actions.push(Action::Add(dropped));
        }
        // Ctrl+V of a web link anywhere, plus desktop keyboard shortcuts when no text box is focused.
        let modal_open = self.confirm.is_some() || self.companion.open || self.auto_modal_open();
        if !modal_open && ui.ctx().memory(|m| m.focused().is_none()) {
            let pasted: Vec<String> = ui.ctx().input(|i| {
                i.events.iter().filter_map(|e| if let egui::Event::Paste(t) = e { Some(t.clone()) } else { None }).collect()
            });
            for text in pasted {
                for link in text.lines().map(str::trim).filter(|l| fetch::is_link(l)) {
                    actions.push(Action::AddLink(link.to_string()));
                }
            }
            let (up, down, del, open_files, start_run, esc) = ui.ctx().input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowUp),
                    i.key_pressed(egui::Key::ArrowDown),
                    i.key_pressed(egui::Key::Delete),
                    i.modifiers.command && i.key_pressed(egui::Key::O),
                    i.modifiers.command && i.key_pressed(egui::Key::Enter),
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if open_files {
                actions.push(Action::Pick);
            } else if start_run && !self.running && matches!(self.setup, Some(Ok(_))) {
                let has_ready = self.items.iter().any(|it| matches!(it.status, Status::Ready) && it.blocker(&self.config).is_none());
                if has_ready {
                    actions.push(Action::Start);
                }
            } else if (up || down) && !self.items.is_empty() {
                let cur = self.selected.and_then(|id| self.items.iter().position(|it| it.id == id));
                let next_idx = match (cur, down) {
                    (Some(idx), true) => (idx + 1).min(self.items.len() - 1),
                    (Some(idx), false) => idx.saturating_sub(1),
                    (None, _) => 0,
                };
                if let Some(next) = self.items.get(next_idx)
                    && self.selected != Some(next.id)
                {
                    actions.push(Action::Select(next.id));
                }
            } else if del
                && let Some(id) = self.selected
                && self.item(id).is_some_and(|it| !matches!(it.status, Status::Working(_) | Status::Downloading(_)))
            {
                actions.push(Action::Remove(id));
            } else if esc {
                views::close_link_box(ui);
            }
        }

        views::top_bar(ui, self, &mut actions);
        views::bottom_bar(ui, self, &mut actions);
        if !self.items.is_empty() || self.auto.server.as_ref().is_some_and(|s| !s.items.is_empty()) {
            views::queue_panel(ui, self, &mut actions);
        }
        views::inspector_panel(ui, self, &mut actions);
        views::central(ui, self, &mut actions);
        views::confirm_delete(ui, self, &mut actions);
        views::companion_modal(ui, self, &mut actions);
        auto::modals(ui, self, &mut actions);
        views::drop_overlay(ui);

        for a in actions {
            self.handle(a);
        }
        let gpu_info = match &self.setup {
            Some(Ok((_, g))) => Some((g.summary(), g.has_nvenc())),
            _ => None,
        };
        self.companion.bridge.sync_from_app(&self.items, self.tools(), gpu_info, self.comfy.is_ok(), self.prefs.sign_in());
        self.update_title();
        let busy = self.setup.is_none()
            || self.items.iter().any(|i| {
                matches!(i.status, Status::Analysing | Status::Working(_) | Status::Downloading(_))
                    || i.preview.pending.is_some()
                    || i.copy.as_ref().is_some_and(|c| c.result.is_none())
                    || i.preview.debounce_until.is_some()
                    || i.video_edit.running.is_some()
                    || i.video_edit.splicing
                    || i.pic.as_ref().is_some_and(|p| p.edit.running.is_some() || p.animate.running.is_some())
            })
            || self.ytdlp_update.as_ref().is_some_and(Option::is_none);
        if busy {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.companion.stop();
        self.save_queue();
        for i in &mut self.items {
            i.preview.cancel_pending();
            i.video_edit.drop_result();
            if let Some(c) = &i.copy {
                c.cancel.cancel();
            }
            if let Some(p) = &mut i.pic {
                p.drop_made();
            }
        }
        // Edits stop at their next check; then ComfyUI is stopped, freeing the graphics card.
        edit::stop_server();
        upscaler::onnx::release_kept();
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

/// A link of which only the original was wanted, once it is here.
fn downloaded(path: &Path) -> Status {
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Status::Done(Box::new(Done { output: path.to_path_buf(), took: Duration::ZERO, bytes, original_gone: false, deleting: false, delete_error: None }))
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

    #[test]
    fn two_downloads_run_at_a_time_oldest_first() {
        let running = || Status::Downloading(Box::new(Work { progress: Progress::default(), started: Instant::now(), cancel: Cancel::default(), cancelling: false }));
        let pick = |s: &[Status]| downloads_to_start(&s.iter().collect::<Vec<_>>());
        use Status::{DownloadWaiting as W, Ready};
        assert_eq!(pick(&[W, Ready, W, W, W]), [0, 2]);
        assert_eq!(pick(&[running(), W, W]), [1]);
        assert_eq!(pick(&[running(), W, running(), W]), Vec::<usize>::new());
        assert_eq!(pick(&[Ready, Status::Queued]), Vec::<usize>::new());
    }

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
    fn videos_and_pictures_are_known_by_their_extension() {
        assert!(media::is_media_file(Path::new("a/b.MKV")));
        assert!(media::is_media_file(Path::new("a/b.png")));
        assert!(!media::is_media_file(Path::new("a/b.txt")));
    }
}
