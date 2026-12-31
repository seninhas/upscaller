//! The window app: a queue of videos and pictures on the left, the chosen one's options,
//! preview and progress in the middle, and the queue's totals and Start button along the
//! bottom.
//!
//! - **Add videos and pictures** by dropping files or folders anywhere, with "Add…", or by
//!   opening one with the app. Each is read in the background and gets a thumbnail and
//!   options that fit it: the recommendation, with the choices made last time carried over
//!   where they fit (remembered in `%APPDATA%\Officina\settings.toml`, videos and pictures
//!   apart).
//! - **Preview** a frame before and after, with the method and size chosen. For a picture
//!   the preview is the finished result, and Start saves it without doing the work again.
//! - **Edit in Cubiculum** opens a video or picture in the app for making and editing them,
//!   which can send its results back here.
//! - **Start** runs every ready item one after the other. An item's options can still be
//!   changed until its turn comes. Cancel stops the current one; Stop all also unqueues the
//!   rest.
//!
//! - **The background server's items** (`officina-daemon`, mostly from Nuntius) are shown under
//!   the window's own, with controls (`auto.rs`, which also has playlists, followed channels,
//!   the watched folder, and sleep when done).
//!
//! All slow work (finding the tools, testing the card, reading files, previews, jobs) runs
//! on named threads and reports through a channel, so the window never freezes.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod auto;
mod colours;
mod companion;
mod post;
mod presets;
mod restore;
mod views;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui;

use upscaler::shell::{play, recycle, reveal};
use upscaler::ui::{compare, theme};
use upscaler::comfy;
use upscaler::config::Config;
use upscaler::estimate::{self, Estimate};
use upscaler::fetch;
use upscaler::gpu::{self, Gpu};
use upscaler::job::{self, Cancel, Cancelled, Progress, Settings};
use upscaler::handover::{self, Window};
use upscaler::library::Origin;
use upscaler::media::{self, IMAGE_EXTENSIONS, Media, VIDEO_EXTENSIONS};
use upscaler::options::{self, Choices, Method, Offer, Plan, Preferred, Wish};
use upscaler::notify;
use upscaler::picture;
use upscaler::prefs;
use upscaler::preview::{self, Picture};
use upscaler::queue::{self, IngestMode, placed};
use upscaler::share;
use upscaler::tools::{self, Tools};

fn main() -> eframe::Result {
    upscaler::logging::init(upscaler::APP_NAME);
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == upscaler::outbox::TO_PHONE) {
        // From Explorer's "Send to" menu: no window for that, only a notification.
        let tag = args.next().unwrap_or_default().to_string_lossy().into_owned();
        let files: Vec<PathBuf> = args.map(PathBuf::from).collect();
        if let Some(outbox) = upscaler::outbox::Outbox::open() {
            let (title, text) = upscaler::outbox::from_explorer(&outbox, &tag, &files);
            notify::show(upscaler::APP_NAME, &title, &text);
        }
        return Ok(());
    }
    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent()
    {
        upscaler::update::sweep_previous(dir);
    }
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(|a| std::path::absolute(&a).unwrap_or_else(|_| a.into())).filter(|p| p.exists()).collect();
    let window = match prefs::data_dir().map(|d| Window::claim(&d).map(|w| (d, w))) {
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
    let saved_prefs = prefs::Prefs::load();
    let init_size = saved_prefs
        .window_size
        .map(|[w, h]| [w.max(1040.0), h.max(660.0)])
        .unwrap_or([1280.0, 860.0]);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(upscaler::APP_NAME)
            .with_icon(upscaler::ui::icon(include_bytes!("../../../assets/icons/upscaler.png")))
            .with_inner_size(init_size)
            .with_min_inner_size([1040.0, 660.0])
            .with_maximized(saved_prefs.window_maximized)
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        upscaler::APP_NAME,
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            let app = App::new(&cc.egui_ctx, window);
            app.news.watch(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

pub enum Msg {
    Setup(Box<Result<(Tools, Gpu, bool), String>>),
    Analysed(u64, Result<(Analysis, Option<Picture>), String>),
    Progress(u64, Progress),
    Finished(u64, Result<PathBuf, String>),
    Preview(u64, PreviewKey, Result<PreviewDone, String>),
    /// Immediate `< 20 ms` 1:1 viewport-cropped AI preview patch shown while full-frame AI renders.
    PreviewPartial(u64, PreviewKey, Box<PreviewDone>),
    /// Instant source/Lanczos frame shown while dragging the timeline scrubber.
    ScrubPreview(u64, u64, Result<Picture, String>),
    Downloaded(u64, Result<PathBuf, String>),
    YtdlpUpdated(Result<String, String>),
    /// The original of a finished item went to the Recycle Bin (or didn't).
    OriginalRecycled(u64, Result<(), String>),
    CopyProgress(u64, Option<f32>),
    Copied(u64, Result<(PathBuf, u64), String>),
    WakeDiag(upscaler::wake::WakeDiag),
    AiSetupProgress(Progress),
    AiSetupDone(Result<tools::SetupAiReport, String>),
    UpdateProgress(Progress),
    UpdateDone(Result<String, String>),
    GpuMemoryFreed(String),
    Remote(companion::RemoteCmd),
    Auto(auto::News),
    Restore(u64, restore::News),
    /// A phone was added to Explorer's "Send to" menu, or taken out of it, or not.
    InExplorer(String, bool, Result<(), String>),
}

/// What reading a file found: a video or a picture, and what is on offer for it.
pub enum Analysis {
    Video(Box<Offer>),
    Picture(Box<picture::Offer>),
}

/// A finished preview: before, optional fast Lanczos frame, after, and for a picture the finished file it showed.
pub struct PreviewDone {
    pub before: Picture,
    pub fast: Option<Picture>,
    pub after: Picture,
    pub made: Option<(picture::Choices, u64, PathBuf)>,
}

/// What a preview was made for; a new one is needed when any of it changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewKey {
    pub method: Method,
    /// The short side for a video, the output width for a picture.
    pub resolution: u32,
    pub deinterlace: bool,
    pub sharp: bool,
    pub ai_style: options::AiStyle,
    pub preclean: bool,
    /// Picture only: how much of the Sharp style.
    pub strength: u8,
    /// A picture's format: its preview is the finished file, so that Start can save it.
    pub format: Option<picture::Format>,
    /// Picture only: fast single-tile 1:1 center-crop preview instead of full-picture preview.
    pub quick_crop: bool,
    pub at_ms: u64,
    pub clean: Option<options::Area>,
    /// Face restoration strength quantized to `0..=100`, or `None` when off.
    pub faces: Option<u8>,
    pub colours: upscaler::look::Grade,
    pub colours_mark: u64,
    pub old_photo: bool,
    pub repair: upscaler::repair::Repair,
}

fn quantize_faces(s: f32) -> u8 {
    (s.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// A picture's offer and choices.
pub struct PictureItem {
    pub offer: Box<picture::Offer>,
    pub choices: picture::Choices,
    /// The preview's finished file, and the choices it was made with: Start saves it when the
    /// choices and colour table mark (`made_colours_mark`) are still the same.
    pub made: Option<(picture::Choices, PathBuf)>,
    pub made_colours_mark: u64,
}

impl PictureItem {
    /// Forgets the preview's rendered file, removing it from scratch.
    pub fn drop_made(&mut self) {
        if let Some((_, f)) = self.made.take() {
            let _ = std::fs::remove_file(f);
        }
        self.made_colours_mark = 0;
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

/// Timeline scrub AI preview debounce interval (milliseconds).
pub const SCRUB_DEBOUNCE_MS: u64 = 150;

pub struct Work {
    pub progress: Progress,
    pub started: Instant,
    pub cancel: Cancel,
    pub cancelling: bool,
    pub rolling_eta: Option<estimate::RollingEta>,
    pub total_frames: Option<u64>,
}

impl Work {
    pub fn new(cancel: Cancel, prior_fps: Option<f64>, total_frames: Option<u64>) -> Self {
        Self {
            progress: Progress::default(),
            started: Instant::now(),
            cancel,
            cancelling: false,
            rolling_eta: prior_fps.map(estimate::RollingEta::new),
            total_frames,
        }
    }
}

pub struct Done {
    pub output: PathBuf,
    pub output_is_file: bool,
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
    /// Optional Lanczos fast comparison texture paired with `shown` for 3-way `ORIGINAL | FAST | AI`.
    pub fast_tex: Option<(PreviewKey, egui::TextureHandle)>,
    /// True while `shown` holds an immediate `< 20 ms` 1:1 viewport-cropped AI patch awaiting full-frame completion.
    pub viewport_staged: bool,
    pub pending: Option<PreviewKey>,
    pub cancel: Option<Cancel>,
    pub debounce_until: Option<Instant>,
    /// Instant scrub preview throttling during slider drag.
    pub scrub_in_flight: bool,
    pub last_scrub_sent: Option<Instant>,
    pub error: Option<String>,
    pub view: compare::View,
}

impl PreviewState {
    pub fn cancel_pending(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.cancel();
        }
        self.pending = None;
        self.viewport_staged = false;
    }

    pub fn debounce(&mut self) {
        self.cancel_pending();
        self.error = None;
        self.debounce_until = Some(Instant::now() + Duration::from_millis(SCRUB_DEBOUNCE_MS));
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
    /// Optional v1.0 overrides (`AiStyle`, `TargetVmaf`, 1× SD `preclean`).
    pub overrides: options::PlanOverrides,
    /// Set for a picture.
    pub pic: Option<PictureItem>,
    pub output: PathBuf,
    /// Cached `output.exists()` updated on refresh/state changes to avoid per-frame UI syscalls.
    pub output_exists: bool,
    /// Cached `path.is_file()` updated on ingest/download/recycle to avoid per-frame UI syscalls.
    pub path_exists: bool,
    /// The user named the output, so changing options keeps their name.
    pub custom_output: bool,
    pub status: Status,
    pub estimate: Option<Estimate>,
    /// Free space where the AI method keeps frames, and where the output goes.
    pub free_scratch: Option<u64>,
    pub free_output: Option<u64>,
    pub preview: PreviewState,
    pub restore: restore::State,
    /// Why it couldn't be opened in Cubiculum.
    pub hand_error: Option<String>,
    /// When added via the Android companion app, what to do once downloaded/probed.
    pub remote_mode: Option<IngestMode>,
    /// And how the phone wants it.
    wish: Wish,
    /// Optional trim points sent from Nuntius (`X-Trim-Start-Ms` / `X-Trim-End-Ms`), applied once probed.
    pub pending_trim: queue::IngestTrim,
    /// The phone that sent it, if one did.
    pub from: Option<Origin>,
    /// That phone's library has it.
    recorded: bool,
    /// What was set for it in the last run, until the file has been read again.
    kept: (Option<Choices>, Option<picture::Choices>),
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
            return fetch::link_label(link);
        }
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.path.display().to_string())
    }

    pub fn effective_ai_style(&self) -> options::AiStyle {
        if self.choices.method != Method::Ai {
            return options::AiStyle::Natural;
        }
        self.overrides.style.unwrap_or_else(|| {
            if self.choices.sharp && self.offer.as_ref().is_some_and(|o| o.sharp_ok) {
                options::AiStyle::LegacyX4
            } else {
                options::AiStyle::Natural
            }
        })
    }

    pub fn plan(&self) -> Option<Plan> {
        self.offer.as_ref()?.plan_with(&self.choices, self.overrides, self.output.clone()).ok()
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
        self.offer.as_ref()?.output_size(&self.choices)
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
            self.output_exists = self.output.exists();
            self.free_output = self.output.parent().and_then(job::free_space);
            return;
        }
        let Some(offer) = &self.offer else { return };
        let Some(res) = offer.resolution(self.choices.resolution).cloned() else { return };
        let (width, height) = offer.output_size(&self.choices).unwrap_or((res.width, res.height));
        let codecs = offer.codecs_for(&res);
        if !codecs.contains(&self.choices.codec)
            && let Some(&c) = codecs.first()
        {
            self.choices.codec = c;
        }
        if offer.ai.is_err() {
            self.choices.method = Method::Fast;
            self.choices.faces = None;
        }
        if self.choices.method != Method::Ai {
            self.choices.faces = None;
            self.overrides.style = None;
            self.overrides.preclean = false;
        } else if let Some(style) = self.overrides.style
            && !offer.supports_style(style)
        {
            self.overrides.style = None;
        }
        if self.choices.method != Method::Fast
            || self.choices.codec.for_editing()
            || offer.media.dynamic() != media::Dynamic::Sdr
            || !offer.supports_target_vmaf()
        {
            self.overrides.target_vmaf = None;
        }
        if self.custom_output {
            self.output.set_extension(self.choices.container().ext());
        } else {
            self.output = placed(options::default_output(&offer.media.path, width, height, self.choices.container()), self.out_dir.as_deref());
        }
        let plan = self.plan();
        self.estimate = plan.as_ref().and_then(estimate::estimate);
        self.output_exists = self.output.exists();
        self.free_scratch = self.ai_work(config).and_then(|(base, _)| job::free_space(&base));
        self.free_output = self.output.parent().and_then(job::free_space);
    }

    /// Where the AI method would work with the current choices, and the space it needs there.
    pub fn ai_work(&self, config: &Config) -> Option<(PathBuf, u64)> {
        let mut choices = self.choices;
        choices.method = Method::Ai;
        let plan = self.offer.as_ref()?.plan(&choices, self.output.clone()).ok()?;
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
                ai_style: options::AiStyle::from_legacy_sharp(p.choices.sharp),
                preclean: false,
                strength: p.choices.strength,
                format: if quick_crop { None } else { Some(p.choices.format) },
                quick_crop,
                at_ms: 0,
                clean: None,
                faces: p.choices.faces.map(quantize_faces),
                colours: p.choices.colours,
                colours_mark: p.choices.colours.mark(),
                old_photo: p.choices.old_photo,
                repair: Default::default(),
            };
        }
        let at = self.offer.as_ref().map_or(0.0, |o| preview::moment(&o.media, f64::from(self.preview.at)));
        PreviewKey {
            method: self.choices.method,
            resolution: self.choices.resolution,
            deinterlace: self.choices.deinterlace,
            sharp: self.choices.sharp,
            ai_style: self.effective_ai_style(),
            preclean: self.overrides.preclean,
            strength: picture::FULL,
            format: None,
            quick_crop: false,
            at_ms: (at * 1000.0) as u64,
            clean: self.choices.clean,
            faces: self.choices.faces.map(quantize_faces),
            colours: self.choices.colours,
            colours_mark: self.choices.colours.mark(),
            old_photo: false,
            repair: self.choices.repair,
        }
    }

    /// Why this item can't start as it is, if it can't.
    pub fn blocker(&self, config: &Config) -> Option<String> {
        if self.media().is_some_and(|m| m.path == self.output) {
            return Some("The output can't replace the original. Choose another name under More options.".into());
        }
        if let Some(p) = &self.pic
            && let Err(e) = p.offer.plan(&p.choices, self.output.clone())
        {
            return Some(format!("{e:#}"));
        }
        // The AI's scratch space is a video matter: pictures need none.
        if let Some(offer) = &self.offer {
            if let Err(e) = offer.plan_with(&self.choices, self.overrides, self.output.clone()) {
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QueueFilter {
    #[default]
    All,
    Active,
    Done,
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
    /// Instant lightweight scrub frame while dragging the timeline slider.
    ScrubPreview(u64, f32),
    /// Reorders a `Ready` queue item before or after another `Ready` item without disturbing `Working`/`Done` items.
    Reorder(u64, u64, bool),
    /// Switches a picture between the fast 1:1 center-crop preview and full-picture preview.
    ToggleQuickCrop(u64),
    RetrySetup,
    /// A finished video back to Ready, with its options open, to be done again.
    Redo(u64),
    /// Asks before the original of a finished item goes to the Recycle Bin.
    AskDeleteOriginal(u64),
    CancelDelete,
    DeleteOriginal(u64),
    /// Opens the original, or the finished file, in Cubiculum to edit it there.
    OpenInCubiculum(u64),
    /// Opens or closes the Phone Companion QR pairing dialog.
    ToggleCompanionModal,
    /// Starts or stops the embedded LAN companion server.
    SetCompanionEnabled(bool),
    /// Rotates the shared pairing Bearer token.
    RotateCompanionToken,
    /// Registers and starts the background `officina-daemon.exe` on Windows login.
    InstallCompanionDaemon,
    /// Opens or closes the Settings & AI Runtime modal.
    ToggleSettingsModal,
    /// Opens Settings & AI modal and starts checking for signed updates.
    OpenSettingsAndUpdate,
    /// Runs `upscaler::tools::setup_ai` on a background thread.
    RunSetupAi { models_only: bool },
    /// Cancels an active `setup_ai` download/extraction.
    CancelSetupAi,
    /// Checks for (or applies) a signed release update via `upscaler::update`.
    CheckForUpdates { apply: bool },
    /// Cancels an active update check/download.
    CancelUpdate,
    /// Unloads resident ONNX and ComfyUI models from GPU memory.
    FreeGpuMemory,
    /// Opens Officina's rolling logs directory in Explorer.
    OpenLogsFolder,
    /// Copies a privacy-scrubbed diagnostics report to the clipboard.
    CopyDiagnostics,
    /// Makes a small copy of a finished item.
    Copy(u64, share::Preset),
    CancelCopy(u64),
    /// The background server's items, playlists, followed channels, the watched folder.
    Auto(auto::Auto),
    Preset(presets::Do),
    /// Looking for what to repair, and samples of repairs and sound.
    Restore(u64, restore::Do),
    /// Sending to a phone.
    Post(post::Do),
    /// One more file selected, or all up to it.
    SelectMore(u64, bool),
    SelectAll,
    SetQueueFilter(QueueFilter),
}

/// Link queued before startup setup finished; started once tools are ready.
struct PendingLink {
    url: String,
    mode: Option<IngestMode>,
    wish: Wish,
    trim: queue::IngestTrim,
    from: Option<Origin>,
}

/// State for the top-bar `SETTINGS & AI` modal.
#[derive(Default)]
pub struct SettingsState {
    pub open: bool,
    pub ai_setup_running: Option<(Cancel, Progress)>,
    pub ai_report: Option<Result<tools::SetupAiReport, String>>,
    pub update_running: Option<(Cancel, Progress)>,
    pub update_status: Option<Result<String, String>>,
    pub gpu_freed_note: Option<String>,
    pub diag_copied_at: Option<Instant>,
}

pub struct App {
    pub config: Config,
    pub prefs: prefs::Prefs,
    /// Last persisted window geometry `(size, maximized)` so idle frames never write `settings.toml`.
    last_saved_window: (Option<[f32; 2]>, bool),
    /// Browsers with a profile on this PC, for "Use my sign-in from".
    pub browsers: Vec<fetch::Browser>,
    pub setup: Option<Result<(Tools, Gpu), String>>,
    pub get_ffmpeg: upscaler::ui::ffmpeg::Getter,
    pub get_face: upscaler::ui::face::GetFaceModels,
    pub items: Vec<Item>,
    pub selected: Option<u64>,
    pub queue_filter: QueueFilter,
    /// Start was pressed and there may be more to do.
    pub running: bool,
    next_id: Arc<AtomicU64>,
    /// What the last yt-dlp update said, or that one is running (`None` in the result).
    pub ytdlp_update: Option<Option<Result<String, String>>>,
    /// A delete waiting for the user's yes.
    pub confirm: Option<u64>,
    /// Links given before the start-up check finished; they start once it has.
    pending_links: Vec<PendingLink>,
    watcher: notify::Watcher,
    /// ComfyUI is there, for smoother motion.
    comfy: bool,
    /// This app's one window: others leave files for it.
    window: Option<Window>,
    looked_for_mail: Instant,
    pub companion: companion::CompanionState,
    pub settings: SettingsState,
    pub news: upscaler::ui::news::Notice,
    pub auto: auto::AutoState,
    pub presets: presets::PresetState,
    pub post: post::Post,
    _chores: upscaler::chores::Chores,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    title: String,
}

impl App {
    fn new(ctx: &egui::Context, window: Option<Window>) -> Self {
        let (tx, rx) = channel();
        let config = Config::load(None).unwrap_or_else(|e| {
            tracing::warn!("{e:#}; using defaults");
            Config::default()
        });
        let scratch = job::scratch_dir(&config.work_dir);
        let _ = std::thread::Builder::new().name("upscaler-sweep".into()).spawn(move || sweep_previews(&scratch));
        let prefs = prefs::Prefs::load();
        let last_saved_window = (prefs.window_size, prefs.window_maximized);
        let next_id = Arc::new(AtomicU64::new(1));
        let companion = companion::CompanionState::new(&config, prefs.companion_enabled, Arc::clone(&next_id), tx.clone(), ctx);
        let mut app = Self {
            config,
            prefs,
            last_saved_window,
            browsers: fetch::Browser::installed(),
            setup: None,
            get_ffmpeg: Default::default(),
            get_face: Default::default(),
            items: Vec::new(),
            selected: None,
            queue_filter: QueueFilter::All,
            running: false,
            next_id,
            ytdlp_update: None,
            confirm: None,
            pending_links: Vec::new(),
            watcher: notify::Watcher::default(),
            comfy: false,
            window,
            looked_for_mail: Instant::now(),
            news: Default::default(),
            _chores: upscaler::chores::start(companion.bridge.clone(), prefs::Prefs::load),
            companion,
            settings: SettingsState::default(),
            auto: auto::AutoState::default(),
            presets: presets::PresetState::load(),
            post: Default::default(),
            tx,
            rx,
            ctx: ctx.clone(),
            title: String::new(),
        };
        app.load_follows();
        app.check_setup();
        // Restore unfinished items from the previous run.
        let saved = prefs::SavedQueue::load();
        let mut restore_files = Vec::new();
        let mut from_before = Vec::new();
        let mut restore_links = Vec::new();
        for mut s in saved.items {
            if let Some(p) = s.path.take().filter(|p| p.is_file()) {
                restore_files.push(p.clone());
                from_before.push(prefs::SavedItem { path: Some(p), ..s });
            } else if let Some(l) = s.link.filter(|l| fetch::is_link(l)) {
                restore_links.push(PendingLink {
                    url: l,
                    mode: s.download_only.then_some(IngestMode::DownloadOnly),
                    wish: s.wish,
                    trim: queue::IngestTrim::default(),
                    from: s.from,
                });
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
        for s in from_before {
            if let Some(i) = app.items.iter_mut().find(|i| Some(&i.path) == s.path.as_ref()) {
                i.remote_mode = s.download_only.then_some(IngestMode::DownloadOnly);
                (i.wish, i.from, i.kept) = (s.wish, s.from, (s.video, s.picture));
                if let Some(output) = s.custom_output {
                    (i.output, i.custom_output) = (output, true);
                }
            }
        }
        app.save_queue();
        restore_links.extend(links.iter().map(|l| PendingLink {
            url: l.to_string_lossy().into_owned(),
            mode: None,
            wish: Wish::default(),
            trim: queue::IngestTrim::default(),
            from: None,
        }));
        app.pending_links = restore_links;
        if open_pair {
            app.companion.open = true;
            app.companion.refresh_for_modal(&app.tx, ctx);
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
                wish: i.wish.clone(),
                from: i.from.clone(),
                video: if i.offer.is_some() { Some(i.choices) } else { i.kept.0 },
                picture: i.pic.as_ref().map(|p| p.choices).or(i.kept.1),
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
                let comfy = comfy::Comfy::find(&config.comfyui, &config.comfyui_models).is_ok();
                (t, g, comfy)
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

    pub fn effective_filter(&self) -> QueueFilter {
        let done = self.items.iter().filter(|i| matches!(i.status, Status::Done(_))).count();
        let active = self.items.len() - done;
        if self.items.len() >= 4 && done > 0 && active > 0 {
            self.queue_filter
        } else {
            QueueFilter::All
        }
    }

    pub fn item_visible(&self, item: &Item) -> bool {
        let is_done = matches!(item.status, Status::Done(_));
        match self.effective_filter() {
            QueueFilter::All => true,
            QueueFilter::Active => !is_done,
            QueueFilter::Done => is_done,
        }
    }

    pub fn visible_item_ids(&self) -> Vec<u64> {
        self.items.iter().filter(|i| self.item_visible(i)).map(|i| i.id).collect()
    }

    fn release_kept_models(&self) {
        if upscaler::onnx::keeps_any() {
            self.spawn("upscaler-release", |_| upscaler::onnx::release_kept());
        }
    }

    /// Adds videos and pictures, and those directly inside folders, skipping ones already
    /// waiting and unfinished outputs. Returns the first added item's ID, if any.
    fn add(&mut self, paths: Vec<PathBuf>) -> Option<u64> {
        self.add_with_reserved_id(paths, None)
    }

    fn add_with_reserved_id(&mut self, paths: Vec<PathBuf>, mut reserved_id: Option<u64>) -> Option<u64> {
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
            return None;
        }
        let mut first_id = None;
        for path in files {
            let waiting = self.items.iter().any(|i| i.path == path && !matches!(i.status, Status::Done(_)));
            if waiting || path.to_string_lossy().contains(".partial.") {
                continue;
            }
            if let Some(dir) = path.parent() {
                self.prefs.last_dir = Some(dir.to_path_buf());
            }
            let id = reserved_id.take().unwrap_or_else(|| self.next_id.fetch_add(1, Ordering::Relaxed));
            if first_id.is_none() {
                first_id = Some(id);
            }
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
                    faces: None,
                    colours: Default::default(),
                    repair: Default::default(),
                    sound: Default::default(),
                },
                overrides: options::PlanOverrides::default(),
                pic: None,
                output: PathBuf::new(),
                output_exists: false,
                path_exists: true,
                custom_output: false,
                status: Status::Analysing,
                estimate: None,
                free_scratch: None,
                free_output: None,
                preview: PreviewState { at: 0.33, ..Default::default() },
            restore: Default::default(),
                hand_error: None,
                remote_mode: None,
                wish: Wish::default(),
                pending_trim: queue::IngestTrim::default(),
                from: None,
                recorded: false,
                kept: (None, None),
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
        first_id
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
            let bridge = self.companion.bridge.clone();
            self.spawn("upscaler-probe", move |tx| {
                let result = Media::probe(&tools, &path)
                    .and_then(|m| {
                        if m.is_image() {
                            tools.picture_offer(&m).map(|o| Analysis::Picture(Box::new(o)))
                        } else {
                            tools.video_offer(&m, &gpu, upscaler::smooth::find(&comfyui, &models)).map(|o| Analysis::Video(Box::new(o)))
                        }
                    })
                    .map(|analysis| {
                        let media = match &analysis {
                            Analysis::Video(o) => &o.media,
                            Analysis::Picture(o) => &o.media,
                        };
                        let thumb = preview::thumbnail(&tools, media, 320, 180).map_err(|e| tracing::warn!("thumbnail: {e:#}")).ok();
                        if let Some(p) = &thumb
                            && let Some(png) = upscaler::ui::encode_png_rgba(p.width, p.height, &p.rgba)
                        {
                            bridge.set_thumb_png(id, png);
                        }
                        (analysis, thumb)
                    });
                let _ = tx.send(Msg::Analysed(id, result.map_err(|e| format!("{e:#}"))));
            });
        }
    }

    /// Adds a video from a web link: it is downloaded first, then read like a dropped file.
    /// `mode` and `wish` are what the phone asked for, if it came from there.
    fn add_link(&mut self, url: String, mode: Option<IngestMode>, wish: Wish, from: Option<Origin>) {
        self.add_link_with_id(None, url, mode, wish, queue::IngestTrim::default(), from);
    }

    fn add_link_with_id(&mut self, reserved_id: Option<u64>, url: String, mode: Option<IngestMode>, wish: Wish, trim: queue::IngestTrim, from: Option<Origin>) {
        let url = url.trim().to_string();
        if let Some(item) = self.items.iter_mut().find(|i| i.link.as_deref() == Some(url.as_str()) && !matches!(i.status, Status::Done(_))) {
            if item.from.is_none() {
                item.from = from;
            }
            if !trim.is_none() {
                if item.offer.is_some() {
                    trim.apply_to(&mut item.choices);
                } else {
                    item.pending_trim = trim;
                }
            }
            // Sent again after it failed: try again, the way it is asked for now.
            if mode.is_some() && matches!(item.status, Status::DownloadFailed(_)) {
                (item.remote_mode, item.wish) = (mode, wish);
                let id = item.id;
                self.save_queue();
                self.download(id);
            }
            return;
        }
        let id = reserved_id.unwrap_or_else(|| self.next_id.fetch_add(1, Ordering::Relaxed));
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
                faces: None,
                colours: Default::default(),
                repair: Default::default(),
                sound: Default::default(),
            },
            overrides: options::PlanOverrides::default(),
            pic: None,
            output: PathBuf::new(),
            output_exists: false,
            path_exists: false,
            custom_output: false,
            status: Status::DownloadFailed(String::new()),
            estimate: None,
            free_scratch: None,
            free_output: None,
            preview: PreviewState { at: 0.33, ..Default::default() },
            restore: Default::default(),
            hand_error: None,
            remote_mode: mode,
            wish,
            pending_trim: trim,
            from,
            recorded: false,
            kept: (None, None),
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
        item.status = Status::Downloading(Box::new(Work::new(cancel.clone(), None, None)));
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
        let Some(item) = self.item_mut(id) else { return };
        if result.is_ok() {
            item.path_exists = false;
        }
        let Status::Done(d) = &mut item.status else { return };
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
                    match *result {
                        Ok((tools, gpu, comfy)) => {
                            let has_face = tools.face.is_some();
                            for item in &mut self.items {
                                if let Some(o) = &mut item.offer {
                                    o.face_models = has_face;
                                }
                                if let Some(p) = &mut item.pic {
                                    p.offer.face_models = has_face;
                                }
                            }
                            self.comfy = comfy;
                            self.setup = Some(Ok((tools, gpu)));
                        }
                        Err(e) => self.setup = Some(Err(e)),
                    }
                    self.analyse_waiting();
                    // Links that came in from the phone meanwhile.
                    let waiting: Vec<u64> = self.items.iter().filter(|i| matches!(i.status, Status::DownloadWaiting)).map(|i| i.id).collect();
                    for id in waiting {
                        self.download(id);
                    }
                    for p in std::mem::take(&mut self.pending_links) {
                        self.add_link_with_id(None, p.url, p.mode, p.wish, p.trim, p.from);
                    }
                }
                Msg::Downloaded(id, result) => {
                    let Some(item) = self.item_mut(id) else { continue };
                    match result {
                        Ok(path) => {
                            item.path_exists = path.is_file();
                            item.path = path;
                            item.status = Status::Analysing;
                            self.analyse_waiting();
                        }
                        Err(m) if m == CANCELLED => {
                            let at = self.items.iter().position(|i| i.id == id);
                            self.items.retain(|i| i.id != id);
                            self.selection_after_remove(id, at);
                            if self.items.is_empty() {
                                self.release_kept_models();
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
                    let Some((saved, saved_picture)) = self.item(id).map(|i| upscaler::preset::settings(&self.prefs, &self.presets.all, &i.wish)) else { continue };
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
                                    let kept = item.kept.0.take().and_then(|was| offer.choices_again(&was));
                                    item.choices = kept.unwrap_or_else(|| queue::video_choices(&offer, &saved, &item.wish, &config));
                                    item.pending_trim.apply_to(&mut item.choices);
                                    item.pending_trim = queue::IngestTrim::default();
                                    item.offer = Some(offer);
                                }
                                Analysis::Picture(offer) => {
                                    let kept = item.kept.1.take().and_then(|was| offer.choices_again(&was));
                                    let v = &offer.media.video;
                                    item.preview.quick_crop = preview::is_large_picture(v.width, v.height);
                                    item.pic = Some(PictureItem {
                                        choices: kept.unwrap_or_else(|| offer.choices_wished(&saved_picture, &item.wish)),
                                        offer,
                                        made: None,
                                        made_colours_mark: 0,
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
                Msg::Progress(id, mut p) => {
                    if let Some(Item { status: Status::Working(w) | Status::Downloading(w), .. }) = self.item_mut(id) {
                        if let (Some(rolling), Some(total)) = (&mut w.rolling_eta, w.total_frames)
                            && p.frames_done > 0
                            && let Some(blended_eta) = rolling.eta(p.frames_done, total, w.started.elapsed())
                        {
                            p.eta = Some(blended_eta);
                        }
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
                                let output_is_file = output.is_file();
                                let bytes = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
                                item.output_exists = output_is_file;
                                Status::Done(Box::new(Done { output, output_is_file, took, bytes, original_gone: false, deleting: false, delete_error: None }))
                            }
                            Err(m) if m == CANCELLED => Status::Ready,
                            Err(m) => Status::Failed(m),
                        };
                    }
                    self.save_queue();
                    self.start_next();
                }
                Msg::PreviewPartial(id, key, done) => {
                    let b = self.texture(format!("before-{id}"), &done.before);
                    let a = self.texture(format!("after-{id}"), &done.after);
                    let f = done.fast.as_ref().map(|p| self.texture(format!("fast-{id}"), p));
                    if let Some(item) = self.item_mut(id)
                        && item.preview.pending == Some(key)
                    {
                        item.preview.shown = Some((key, b, a));
                        item.preview.fast_tex = f.map(|t| (key, t));
                        item.preview.viewport_staged = true;
                        item.preview.error = None;
                    }
                }
                Msg::ScrubPreview(id, at_ms, result) => {
                    let tex = result.ok().map(|p| self.texture(format!("before-{id}"), &p));
                    if let Some(item) = self.item_mut(id) {
                        item.preview.scrub_in_flight = false;
                        if let Some(frame_tex) = tex {
                            let mut key = item.preview_key();
                            key.at_ms = at_ms;
                            // Show instant source frame on both sides while scrubbing so UI stays crisp.
                            item.preview.shown = Some((key, frame_tex.clone(), frame_tex));
                            item.preview.fast_tex = None;
                            item.preview.viewport_staged = false;
                        }
                    }
                }
                Msg::Preview(id, key, result) => {
                    let textures = result.as_ref().ok().map(|d| {
                        (
                            self.texture(format!("before-{id}"), &d.before),
                            d.fast.as_ref().map(|f| self.texture(format!("fast-{id}"), f)),
                            self.texture(format!("after-{id}"), &d.after),
                        )
                    });
                    let Some(item) = self.item_mut(id) else {
                        if let Ok(PreviewDone { made: Some((_, _, f)), .. }) = result {
                            let _ = std::fs::remove_file(f);
                        }
                        continue;
                    };
                    if item.preview.pending == Some(key) {
                        item.preview.pending = None;
                        item.preview.cancel = None;
                        item.preview.viewport_staged = false;
                    } else {
                        // Stale preview from before an option change; clean up any temp file.
                        if let Ok(PreviewDone { made: Some((_, _, f)), .. }) = result {
                            let _ = std::fs::remove_file(f);
                        }
                        continue;
                    }
                    match (result, textures) {
                        (Ok(done), Some((b, f, a))) => {
                            item.preview.shown = Some((key, b, a));
                            item.preview.fast_tex = f.map(|t| (key, t));
                            item.preview.error = None;
                            if let (Some(p), Some((choices, mark, path))) = (&mut item.pic, done.made) {
                                p.drop_made();
                                p.made = Some((choices, path));
                                p.made_colours_mark = mark;
                            }
                        }
                        (Err(e), _) if e == CANCELLED => {}
                        (Err(e), _) => item.preview.error = Some(e),
                        (Ok(_), None) => {}
                    }
                }
                Msg::Restore(id, news) => self.restore_news(id, news),
                Msg::InExplorer(id, on, done) => self.in_explorer(id, on, done),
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
                Msg::WakeDiag(diag) => {
                    self.companion.wake_checking = false;
                    self.companion.wake = Some(diag);
                }
                Msg::AiSetupProgress(p) => {
                    if let Some((_, prog)) = &mut self.settings.ai_setup_running {
                        *prog = p;
                    }
                }
                Msg::AiSetupDone(res) => {
                    let ok = res.is_ok();
                    self.settings.ai_setup_running = None;
                    self.settings.ai_report = Some(res);
                    if ok {
                        self.setup = None;
                        self.check_setup();
                    }
                }
                Msg::UpdateProgress(p) => {
                    if let Some((_, prog)) = &mut self.settings.update_running {
                        *prog = p;
                    }
                }
                Msg::UpdateDone(res) => {
                    self.settings.update_running = None;
                    self.settings.update_status = Some(res);
                }
                Msg::GpuMemoryFreed(msg) => {
                    self.settings.gpu_freed_note = Some(msg);
                }
                Msg::Remote(cmd) => self.handle_remote(cmd),
                Msg::Auto(news) => self.auto_news(news),
            }
        }
        self.record_finished();
        // Always asked, so that what happens in front of the user isn't told later.
        let news = self.watcher.update(self.items.iter().map(|i| (i.id, companion::state_of(&i.status))));
        if let Some((title, text)) = news
            && !self.ctx.input(|i| i.viewport().focused.unwrap_or(i.focused))
        {
            self.spawn("upscaler-notify", move |_| notify::show(upscaler::APP_NAME, &title, &text));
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
            RemoteCmd::IngestLink(id, url, mode, wish, trim, from) => {
                self.add_link_with_id(Some(id), url, Some(mode), wish, trim, from);
            }
            RemoteCmd::IngestFile(id, path, mode, wish, trim, from) => {
                if let Some(added_id) = self.add_with_reserved_id(vec![path], Some(id))
                    && let Some(item) = self.item_mut(added_id)
                {
                    item.remote_mode = Some(mode);
                    (item.wish, item.pending_trim, item.from) = (wish, trim, from);
                    self.save_queue();
                }
            }
            RemoteCmd::IngestWatched(path, out_dir, wish) => {
                // In the queue already, from an earlier run or added by hand: that one goes there.
                if !self.items.iter().any(|i| i.path == path && !matches!(i.status, Status::Done(_)))
                    && let Some(added) = self.add(vec![path.clone()]).and_then(|id| self.item_mut(id))
                {
                    added.wish = wish;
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
                } else if let Some(item) = self.item_mut(id) {
                    match item.status {
                        Status::Queued => item.status = Status::Ready,
                        // As with one that has begun.
                        Status::DownloadWaiting => self.handle(Action::Remove(id)),
                        // Read, but not started then.
                        Status::Analysing if item.remote_mode == Some(IngestMode::Upscale) => {
                            item.remote_mode = Some(IngestMode::Queue);
                            self.save_queue();
                        }
                        _ => {}
                    }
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
        let Some(Ok((tools, gpu))) = &self.setup else { return };
        let (tools, gpu) = (tools.clone(), gpu.clone());
        let config = self.config.clone();
        let Some(item) = self.items.iter_mut().find(|i| matches!(i.status, Status::Queued)) else {
            self.running = false;
            self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
            let ai_selected = self.selected.and_then(|id| self.item(id)).is_some_and(|it| {
                it.editable()
                    && (it.pic.as_ref().is_some_and(|p| p.choices.method == Method::Ai || p.choices.faces.is_some())
                        || (it.offer.is_some() && it.choices.method == Method::Ai))
            });
            if !ai_selected {
                self.release_kept_models();
            }
            return;
        };
        if item.pic.is_some() {
            return self.start_picture();
        }
        let mut plan = match item.offer.as_ref().map(|o| o.plan_with(&item.choices, item.overrides, item.output.clone())) {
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
        let total_frames = plan.out_frames();
        let prior_fps = total_frames.zip(item.estimate).and_then(|(f, e)| {
            let secs = e.time.as_secs_f64();
            (secs > 0.1).then(|| f as f64 / secs)
        });
        item.status = Status::Working(Box::new(Work::new(cancel.clone(), prior_fps, total_frames)));
        let work_dir = config.work_dir.clone();
        self.spawn("upscaler-job", move |tx| {
            let settings = Settings { tools: &tools, work_dir: &work_dir };
            let progress_tx = tx.clone();
            if let Some(tv) = plan.target_vmaf
                && plan.engine == options::Engine::Nvidia
            {
                match estimate::search_target_vmaf_cq(&tools, &gpu, &plan, tv.score, &cancel, &mut |p| {
                    let _ = progress_tx.send(Msg::Progress(id, p));
                }) {
                    Ok(res) => {
                        tracing::info!(
                            target_vmaf = res.target_vmaf,
                            cq = res.cq,
                            score = format!("{:.2}", res.achieved_score),
                            backend = res.backend.label(),
                            "Target VMAF search converged"
                        );
                        plan = plan.with_cq_override(res.cq);
                    }
                    Err(e) if e.is::<Cancelled>() => {
                        let _ = tx.send(Msg::Finished(id, Err(CANCELLED.to_string())));
                        return;
                    }
                    Err(e) => {
                        tracing::warn!("Target VMAF search failed ({e:#}); falling back to preset quality");
                        plan.choices.quality = options::QualityTarget::TargetVmaf(tv).preset_fallback();
                    }
                }
            }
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
            let mark = p.choices.colours.mark();
            let fits = use_made && p.made_colours_mark == mark && p.made.as_ref().is_some_and(|(c, f)| *c == p.choices && f.is_file());
            if fits {
                p.made_colours_mark = 0;
                p.made.take().map(|(_, f)| f)
            } else {
                p.drop_made();
                None
            }
        });
        let cancel = Cancel::default();
        item.status = Status::Working(Box::new(Work::new(cancel.clone(), None, None)));
        let work_dir = config.work_dir.clone();
        self.spawn("upscaler-job", move |tx| {
            let result = match made {
                Some(file) => save_made(&file, &plan.output),
                None => {
                    let settings = Settings { tools: &tools, work_dir: &work_dir };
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

    fn drops_go_to_phone(&self) -> bool {
        self.companion.open && !self.post.phones.is_empty()
    }

    fn request_preview(&mut self, id: u64) {
        let Some(tools) = self.tools().cloned() else { return };
        let config = self.config.clone();
        let Some(item) = self.item_mut(id) else { return };
        let key = item.preview_key();
        if item.is_picture() {
            return Self::request_picture_preview(self, id, key, tools, config);
        }
        let Some(plan) = item.plan() else { return };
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
        let zoom_crop = (plan.choices.method == Method::Ai && item.preview.view.zoom > 1.05).then(|| {
            let uv = item.preview.view.visible();
            preview::ViewportCrop::from_uv(uv.min.x, uv.min.y, uv.max.x, uv.max.y, plan.media.video.width, plan.media.video.height)
        });
        let ctx = self.ctx.clone();
        self.spawn("upscaler-preview", move |tx| {
            let result = if plan.choices.method == Method::Ai {
                preview::before(&tools, &plan, at).and_then(|before| {
                    // Render fast Lanczos frame first for instant 3-way ORIGINAL | FAST | AI toggle
                    // and as the canvas backing for `< 20 ms` 1:1 viewport-cropped AI staging.
                    let fast_plan = Plan { choices: Choices { method: Method::Fast, ..plan.choices }, ..plan.clone() };
                    let fast = preview::after(&tools, &fast_plan, at, &cancel)?;
                    if let Some(crop) = zoom_crop
                        && let Ok(vp) = preview::ai_viewport_frame(&tools, &plan, at, crop, &cancel)
                    {
                        let mut staged = fast.clone();
                        preview::composite_patch(&mut staged, &vp.patch, vp.plan.output_rect.x, vp.plan.output_rect.y);
                        let _ = tx.send(Msg::PreviewPartial(
                            id,
                            key,
                            Box::new(PreviewDone { before: before.clone(), fast: Some(fast.clone()), after: staged, made: None }),
                        ));
                        ctx.request_repaint();
                    }
                    preview::after(&tools, &plan, at, &cancel).map(|after| PreviewDone { before, fast: Some(fast), after, made: None })
                })
            } else {
                preview::before(&tools, &plan, at)
                    .and_then(|before| preview::after(&tools, &plan, at, &cancel).map(|after| PreviewDone { before, fast: None, after, made: None }))
            };
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Preview(id, key, result));
        });
    }

    fn request_scrub_preview(&mut self, id: u64, at_frac: f32) {
        let Some(tools) = self.tools().cloned() else { return };
        let Some(item) = self.item_mut(id) else { return };
        if item.is_picture() || item.preview.scrub_in_flight {
            return;
        }
        if item.preview.last_scrub_sent.is_some_and(|t| t.elapsed() < Duration::from_millis(80)) {
            return;
        }
        let Some(plan) = item.plan() else { return };
        let at = preview::moment(&plan.media, f64::from(at_frac));
        let at_ms = (at * 1000.0) as u64;
        item.preview.scrub_in_flight = true;
        item.preview.last_scrub_sent = Some(Instant::now());
        self.spawn("upscaler-scrub", move |tx| {
            let res = preview::before(&tools, &plan, at).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::ScrubPreview(id, at_ms, res));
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
            self.spawn("upscaler-preview", move |tx| {
                let result = preview::picture_crop_pair(&tools, &plan, &cancel)
                    .map(|(before, after)| PreviewDone { before, fast: None, after, made: None });
                let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
                let _ = tx.send(Msg::Preview(id, key, result));
            });
            return;
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let colours_mark = key.colours_mark;
        plan.output = job::scratch_dir(&config.work_dir).join(format!("upscaler-preview-{}-{id}-{stamp}.{}", std::process::id(), choices.format.ext()));
        self.spawn("upscaler-preview", move |tx| {
            let settings = Settings { tools: &tools, work_dir: &config.work_dir };
            let result = job::preview_picture(&settings, &plan, &cancel).and_then(|made| {
                let pair = preview::picture_pair(&tools, &plan.input, &made, (plan.width, plan.height));
                if pair.is_err() {
                    let _ = std::fs::remove_file(&made);
                }
                pair.map(|(before, after)| PreviewDone { before, fast: None, after, made: Some((choices, colours_mark, made)) })
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Preview(id, key, result));
        });
    }

    /// Files from Cubiculum or a second start of the app.
    fn take_mail(&mut self) {
        self.ctx.request_repaint_after(handover::LOOK);
        if self.looked_for_mail.elapsed() < handover::LOOK {
            return;
        }
        self.looked_for_mail = Instant::now();
        if let Some(files) = self.window.as_ref().and_then(Window::take) {
            if let Some(first) = self.add(files) {
                self.selected = Some(first);
            }
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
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
            Action::Add(paths) => {
                self.add(paths);
            }
            Action::Select(id) => {
                self.presets.forget_note();
                self.select_all(vec![id]);
            }
            Action::SelectMore(id, range) => self.select_more(id, range),
            Action::SelectAll => {
                let mut all = self.visible_item_ids();
                // The one that is shown stays.
                all.sort_by_key(|id| Some(*id) != self.selected);
                self.select_all(all);
            }
            Action::SetQueueFilter(f) => {
                self.queue_filter = f;
                self.prune_selection();
            }
            Action::Preset(p) => self.preset_do(p),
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
                    if let Some(c) = &item.copy {
                        c.cancel.cancel();
                    }
                    if let Some(p) = item.pic.as_mut() {
                        p.drop_made();
                    }
                }
                self.items.retain(|i| i.id != id);
                self.selection_after_remove(id, at);
                if self.items.is_empty() {
                    self.release_kept_models();
                }
                self.save_queue();
            }
            Action::ClearFinished => {
                for i in self.items.iter_mut().filter(|i| matches!(i.status, Status::Done(_))) {
                    if let Some(p) = &mut i.pic {
                        p.drop_made();
                    }
                }
                self.items.retain(|i| !matches!(i.status, Status::Done(_)));
                self.prune_selection();
                if self.items.is_empty() {
                    self.release_kept_models();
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
                self.presets.forget_note();
                if let Some(item) = self.item_mut(id) {
                    item.refresh(&config);
                    // What is set here by hand counts from now on.
                    item.wish = Wish::default();
                    item.preview.debounce();
                    match &mut item.pic {
                        Some(p) => {
                            p.drop_made();
                            // The format is remembered only when it isn't simply the original's.
                            let format = (p.choices.format != p.offer.recommended.format).then_some(p.choices.format);
                            self.prefs.picture = picture::Preferred { size: Some(p.choices.size), format, strength: (p.choices.strength != picture::FULL).then_some(p.choices.strength) };
                        }
                        // A format for editing is for the file at hand: the next ones, and those from
                        // a phone, would be many times larger without anyone asking for it.
                        None if item.choices.codec.for_editing() => self.prefs.choices.resolution = Some(item.choices.resolution),
                        None => self.prefs.choices = Preferred::from(&item.choices),
                    }
                    self.prefs.save();
                    self.save_queue();
                }
            }
            Action::ApplyToAll(id) => {
                let config = self.config.clone();
                let Some(from) = self.item(id) else { return };
                // The style isn't carried over to other videos: it is right for soft, small ones only.
                let video = from.offer.as_ref().map(|o| options::Saved { sharp: None, ..o.to_save(&from.choices) });
                let picture = from.pic.as_ref().map(|p| {
                    let preferred = picture::Preferred { size: Some(p.choices.size), format: Some(p.choices.format), strength: Some(p.choices.strength) };
                    picture::Saved { preferred, sharp: Some(p.choices.sharp), ..p.offer.to_save(&p.choices) }
                });
                for i in self.items.iter_mut().filter(|i| i.id != id && i.editable()) {
                    i.apply(video.as_ref(), picture.as_ref(), &config);
                }
                self.save_queue();
            }
            Action::Retry(id) => {
                if let Some(i) = self.item_mut(id) {
                    i.status = Status::Ready;
                }
            }
            Action::Preview(id) => self.request_preview(id),
            Action::Restore(id, what) => self.restore_do(id, what),
            Action::Post(what) => self.post_do(what),
            Action::ScrubPreview(id, at) => self.request_scrub_preview(id, at),
            Action::Reorder(from_id, to_id, insert_after) => {
                if reorder_ready_item(&mut self.items, from_id, to_id, insert_after) {
                    self.save_queue();
                }
            }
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
                        p.drop_made();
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
            Action::OpenInCubiculum(id) => {
                if let Some(item) = self.item_mut(id) {
                    let file = match &item.status {
                        Status::Done(d) if d.output.is_file() => d.output.clone(),
                        _ => item.path.clone(),
                    };
                    let program = std::env::current_exe().map(|p| p.with_file_name("cubiculum.exe")).unwrap_or_default();
                    let sent = upscaler::studio::data_dir().ok_or_else(|| anyhow::anyhow!("There is no settings folder.")).and_then(|d| handover::open_in(&d, &program, &[file]));
                    item.hand_error = sent.err().map(|e| format!("{e:#}"));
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
            Action::ToggleCompanionModal => {
                self.companion.open = !self.companion.open;
                if self.companion.open {
                    self.companion.refresh_for_modal(&self.tx, &self.ctx);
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
                let (primary, legacy) = if cfg!(windows) { ("officina-daemon.exe", "upscaler-daemon.exe") } else { ("officina-daemon", "upscaler-daemon") };
                match upscaler::sibling_exe(primary, legacy) {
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
            Action::ToggleSettingsModal => {
                self.settings.open = !self.settings.open;
                if self.settings.open && self.settings.ai_report.is_none() && self.settings.ai_setup_running.is_none() {
                    self.start_setup_ai(true);
                }
            }
            Action::OpenSettingsAndUpdate => {
                self.settings.open = true;
                if self.settings.ai_report.is_none() && self.settings.ai_setup_running.is_none() {
                    self.start_setup_ai(true);
                }
                if self.settings.update_running.is_none() {
                    self.start_update_check(true);
                }
            }
            Action::RunSetupAi { models_only } => {
                if self.settings.ai_setup_running.is_none() {
                    self.start_setup_ai(models_only);
                }
            }
            Action::CancelSetupAi => {
                if let Some((cancel, _)) = &self.settings.ai_setup_running {
                    cancel.cancel();
                }
            }
            Action::CheckForUpdates { apply } => {
                if self.settings.update_running.is_none() {
                    self.start_update_check(!apply);
                }
            }
            Action::CancelUpdate => {
                if let Some((cancel, _)) = &self.settings.update_running {
                    cancel.cancel();
                }
            }
            Action::FreeGpuMemory => {
                self.settings.gpu_freed_note = Some("Releasing GPU memory…".into());
                self.spawn("officina-free-vram", |tx| {
                    let freed = upscaler::vram::free_all_gpu_memory();
                    let _ = tx.send(Msg::GpuMemoryFreed(freed.message));
                });
            }
            Action::OpenLogsFolder => {
                if let Some(dir) = upscaler::logging::log_dir(upscaler::APP_NAME) {
                    let _ = std::fs::create_dir_all(&dir);
                    play(&dir);
                }
            }
            Action::CopyDiagnostics => {
                let text = self.diagnostics_text();
                self.ctx.copy_text(text);
                self.settings.diag_copied_at = Some(Instant::now());
            }
        }
    }

    fn start_setup_ai(&mut self, models_only: bool) {
        let cancel = Cancel::default();
        self.settings.ai_setup_running = Some((cancel.clone(), Progress { stage: if models_only { "Scanning AI models…".into() } else { "Starting AI runtime setup…".into() }, ..Default::default() }));
        let ctx = self.ctx.clone();
        self.spawn("officina-setup-ai", move |tx| {
            let ptx = tx.clone();
            let pctx = ctx.clone();
            let res = tools::setup_ai(models_only, &cancel, &mut |p| {
                let _ = ptx.send(Msg::AiSetupProgress(p));
                pctx.request_repaint();
            })
            .map_err(|e| if e.is::<Cancelled>() { "AI setup cancelled.".into() } else { format!("{e:#}") });
            let _ = tx.send(Msg::AiSetupDone(res));
        });
    }

    fn start_update_check(&mut self, check_only: bool) {
        let cancel = Cancel::default();
        self.settings.update_running = Some((cancel.clone(), Progress { stage: if check_only { "Checking for updates…".into() } else { "Downloading signed update…".into() }, ..Default::default() }));
        let ctx = self.ctx.clone();
        self.spawn("officina-update", move |tx| {
            let ptx = tx.clone();
            let pctx = ctx.clone();
            let res = upscaler::update::run_cli_update(None, None, check_only, &cancel, &mut |p| {
                let _ = ptx.send(Msg::UpdateProgress(p));
                pctx.request_repaint();
            })
            .map_err(|e| if e.is::<Cancelled>() { "Update cancelled.".into() } else { format!("{e:#}") });
            let _ = tx.send(Msg::UpdateDone(res));
        });
    }

    fn diagnostics_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Officina Studio v{}\n", env!("CARGO_PKG_VERSION")));
        out.push_str(&format!("OS: {} ({})\n", std::env::consts::OS, std::env::consts::ARCH));
        match &self.setup {
            Some(Ok((t, g))) => {
                out.push_str(&format!("GPU: {} (NVENC: {})\n", g.summary(), if g.has_nvenc() { "yes" } else { "no" }));
                out.push_str(&format!("AI Engine: {}\n", t.ai.map(|a| a.label()).unwrap_or_else(|| "none".into())));
                out.push_str(&format!("FFmpeg: {}\n", t.ffmpeg_version()));
                out.push_str(&format!("yt-dlp: {} | gallery-dl: {}\n", t.ytdlp.is_some(), t.gallery_dl.is_some()));
            }
            Some(Err(e)) => out.push_str(&format!("Setup error: {e}\n")),
            None => out.push_str("Setup: probing…\n"),
        }
        let c = &self.companion;
        out.push_str(&format!(
            "Companion: {} (port {}, TLS={}, SPKI={}, Tailscale={}, WoL={})\n",
            if c.external_daemon { "external-daemon" } else if c.server.is_some() { "embedded" } else { "off" },
            c.port,
            c.require_tls,
            if c.spki_b64url.is_empty() { "none".into() } else { companion::short_spki(&c.spki_b64url) },
            c.tailscale_ip.is_some(),
            c.wake.as_ref().map(|w| w.status.as_str()).unwrap_or("unknown"),
        ));
        let recent = upscaler::logging::recent_error_lines(upscaler::APP_NAME, 25);
        if !recent.is_empty() {
            out.push_str("\nRecent log warnings/errors:\n");
            for line in recent {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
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

/// Removes picture previews and samples an earlier run left behind (one that was closed by force), once
/// they are an hour old so that another window's are left alone.
fn sweep_previews(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3600));
        let name = e.file_name().to_string_lossy().into_owned();
        if old && name.starts_with("upscaler-preview-") {
            let _ = std::fs::remove_file(e.path());
        } else if old && name.starts_with(restore::FOLDER) {
            let _ = std::fs::remove_dir_all(e.path());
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

impl App {
    /// Tells the phone server and the title bar how things stand.
    fn publish(&mut self) {
        let gpu_info = match &self.setup {
            Some(Ok((_, g))) => Some((g.summary(), g.has_nvenc())),
            _ => None,
        };
        self.companion.bridge.sync_from_app(&self.items, self.tools(), gpu_info, self.comfy, self.prefs.sign_in());
        self.update_title();
    }
}

impl eframe::App for App {
    /// What goes on without anyone looking. While the window is minimized only this runs, and
    /// not `ui`: the queue, the phone and "when done" all depend on it.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive();
        self.take_mail();
        self.auto_tick(ctx);
        self.post_tick();
        if self.companion.update_shutdown_requested() && !self.auto.close_anyway {
            tracing::info!("Update shutdown requested via /api/v1/admin/prepare-update; closing cleanly");
            self.handle(Action::StopAll);
            self.companion.stop();
            self.save_queue();
            self.auto.close_anyway = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.publish();
        let busy = self.setup.is_none()
            || self.items.iter().any(|i| {
                matches!(i.status, Status::Analysing | Status::Working(_) | Status::Downloading(_))
                    || i.preview.pending.is_some()
                    || i.copy.as_ref().is_some_and(|c| c.result.is_none())
                    || i.preview.debounce_until.is_some()
            })
            || self.ytdlp_update.as_ref().is_some_and(Option::is_none)
            || self.get_face.is_working()
            || self.settings.ai_setup_running.is_some()
            || self.settings.update_running.is_some();
        let debouncing = self.items.iter().any(|i| i.preview.debounce_until.is_some());
        if debouncing {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if busy {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let mut actions = Vec::new();

        // Track current window geometry in memory (persisted cleanly on exit without dirtying idle frames).
        let (vp_rect, vp_max, vp_min) = ui.ctx().input(|i| (i.viewport().inner_rect, i.viewport().maximized, i.viewport().minimized));
        if !vp_min.unwrap_or(false) {
            let max = vp_max.unwrap_or(false);
            self.prefs.window_maximized = max;
            if !max
                && let Some(r) = vp_rect
                && r.width() >= 640.0
                && r.height() >= 480.0
            {
                self.prefs.window_size = Some([r.width().round(), r.height().round()]);
            }
        }

        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            // On the phone window they are for the phone.
            actions.push(if self.drops_go_to_phone() { Action::Post(post::Do::Dropped(dropped)) } else { Action::Add(dropped) });
        }
        // Global Ctrl+V multi-line URL & file path paste, plus desktop keyboard shortcuts when no text box is focused.
        let modal_open = self.confirm.is_some() || self.companion.open || self.settings.open || self.auto_modal_open();
        if !modal_open && !ui.ctx().egui_wants_keyboard_input() {
            let mut pasted: Vec<String> = ui.ctx().input(|i| {
                i.events.iter().filter_map(|e| if let egui::Event::Paste(t) = e { Some(t.clone()) } else { None }).collect()
            });
            let ctrl_v = ui.ctx().input(|i| i.modifiers.command && i.key_pressed(egui::Key::V));
            if pasted.is_empty() && ctrl_v && let Some(clip) = read_clipboard_text_fallback() {
                pasted.push(clip);
            }
            for text in pasted {
                let entries = parse_pasted_entries(&text);
                for link in entries.urls {
                    actions.push(Action::AddLink(link));
                }
                if !entries.paths.is_empty() {
                    actions.push(Action::Add(entries.paths));
                }
            }
            let (up, down, del, open_files, start_run, esc, every) = ui.ctx().input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowUp),
                    i.key_pressed(egui::Key::ArrowDown),
                    i.key_pressed(egui::Key::Delete),
                    i.modifiers.command && i.key_pressed(egui::Key::O),
                    i.modifiers.command && i.key_pressed(egui::Key::Enter),
                    i.key_pressed(egui::Key::Escape),
                    i.modifiers.command && i.key_pressed(egui::Key::A),
                )
            });
            if open_files {
                actions.push(Action::Pick);
            } else if start_run && matches!(self.setup, Some(Ok(_))) {
                let has_ready = self.items.iter().any(|it| matches!(it.status, Status::Ready) && it.blocker(&self.config).is_none());
                if has_ready {
                    actions.push(Action::Start);
                }
            } else if up || down {
                let visible = self.visible_item_ids();
                if !visible.is_empty() {
                    let cur = self.selected.and_then(|id| visible.iter().position(|&v| v == id));
                    let next_idx = match (cur, down) {
                        (Some(idx), true) => (idx + 1).min(visible.len() - 1),
                        (Some(idx), false) => idx.saturating_sub(1),
                        (None, _) => 0,
                    };
                    if let Some(&next_id) = visible.get(next_idx)
                        && self.selected != Some(next_id)
                    {
                        actions.push(Action::Select(next_id));
                    }
                }
            } else if del {
                let idle = |id: &u64| {
                    self.item(*id)
                        .is_some_and(|it| self.item_visible(it) && !matches!(it.status, Status::Working(_) | Status::Downloading(_)))
                };
                actions.extend(self.chosen().into_iter().filter(idle).map(Action::Remove));
            } else if every {
                actions.push(Action::SelectAll);
            } else if esc {
                views::close_link_box(ui);
            }
        }

        views::top_bar(ui, self, &mut actions);
        if self.news.show_with_update(ui) {
            actions.push(Action::OpenSettingsAndUpdate);
        }
        views::bottom_bar(ui, self, &mut actions);
        if !self.items.is_empty() || self.auto.server.as_ref().is_some_and(|s| !s.items.is_empty()) {
            views::queue_panel(ui, self, &mut actions);
        }
        views::inspector_panel(ui, self, &mut actions);
        views::central(ui, self, &mut actions);
        views::confirm_delete(ui, self, &mut actions);
        views::companion_modal(ui, self, &mut actions);
        views::settings_modal(ui, self, &mut actions);
        auto::modals(ui, self, &mut actions);
        upscaler::ui::drop_overlay(ui, if self.drops_go_to_phone() { "DROP TO SEND TO THE PHONE" } else { "DROP TO QUEUE" });

        if !actions.is_empty() {
            for a in actions {
                self.handle(a);
            }
            self.publish();
            // `logic` sees to what that started.
            ui.ctx().request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if (self.prefs.window_size, self.prefs.window_maximized) != self.last_saved_window {
            self.prefs.save();
            self.last_saved_window = (self.prefs.window_size, self.prefs.window_maximized);
        }
        self.companion.stop();
        self.save_queue();
        for i in &mut self.items {
            i.preview.cancel_pending();
            if let Some(c) = &i.copy {
                c.cancel.cancel();
            }
            if let Some(p) = &mut i.pic {
                p.drop_made();
            }
        }
        // ComfyUI is stopped, freeing the graphics card.
        comfy::stop_server();
        upscaler::onnx::release_kept();
        // Stop the running job and downloads, so FFmpeg and yt-dlp don't carry on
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
    let output_is_file = path.is_file();
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Status::Done(Box::new(Done { output: path.to_path_buf(), output_is_file, took: Duration::ZERO, bytes, original_gone: false, deleting: false, delete_error: None }))
}

/// Parsed URLs and existing local file/folder paths from a single or multi-line paste.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PastedEntries {
    pub urls: Vec<String>,
    pub paths: Vec<PathBuf>,
}

/// Parses multi-line clipboard text into web URLs and existing local file/folder paths.
/// Supports quoted Windows "Copy as path" lines and `file:///` URIs while ignoring plain prose.
pub fn parse_pasted_entries(text: &str) -> PastedEntries {
    let mut out = PastedEntries::default();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if fetch::is_link(line) {
            if !out.urls.iter().any(|u| u == line) {
                out.urls.push(line.to_string());
            }
            continue;
        }
        let unquoted = line
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| line.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(line)
            .trim();
        if unquoted.is_empty() {
            continue;
        }
        let candidate = if let Some(rest) = unquoted.strip_prefix("file:///") {
            PathBuf::from(rest.replace("%20", " "))
        } else {
            PathBuf::from(unquoted)
        };
        if candidate.exists() && !out.paths.iter().any(|p| p == &candidate) {
            out.paths.push(candidate);
        }
    }
    out
}

fn read_clipboard_text_fallback() -> Option<String> {
    #[cfg(windows)]
    {
        arboard::Clipboard::new().ok().and_then(|mut cb| cb.get_text().ok()).filter(|s| !s.trim().is_empty())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Reorders a `Status::Ready` item (`dragged_id`) immediately before (`insert_after == false`)
/// or after (`insert_after == true`) another `Status::Ready` item (`target_id`), shifting ONLY
/// `Ready` items so `Working`, `Queued`, and `Done` items stay pinned at their exact original
/// indices. Returns `true` if the order changed.
pub fn reorder_ready_item(items: &mut [Item], dragged_id: u64, target_id: u64, insert_after: bool) -> bool {
    if dragged_id == target_id {
        return false;
    }
    let ready_slots: Vec<usize> = items.iter().enumerate().filter_map(|(idx, it)| matches!(it.status, Status::Ready).then_some(idx)).collect();
    let Some(from_rank) = ready_slots.iter().position(|&idx| items[idx].id == dragged_id) else {
        return false;
    };
    let Some(target_rank) = ready_slots.iter().position(|&idx| items[idx].id == target_id) else {
        return false;
    };
    let to_rank = if from_rank < target_rank {
        if insert_after { target_rank } else { target_rank - 1 }
    } else if insert_after {
        target_rank + 1
    } else {
        target_rank
    };
    if from_rank == to_rank {
        return false;
    }
    if from_rank < to_rank {
        for r in from_rank..to_rank {
            items.swap(ready_slots[r], ready_slots[r + 1]);
        }
    } else {
        for r in (to_rank..from_rank).rev() {
            items.swap(ready_slots[r], ready_slots[r + 1]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_item(id: u64, status: Status) -> Item {
        Item {
            id,
            path: PathBuf::from(format!("clip-{id}.mp4")),
            link: None,
            thumb: None,
            offer: None,
            choices: Choices {
                resolution: 2160,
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
                faces: None,
                colours: Default::default(),
                repair: Default::default(),
                sound: Default::default(),
            },
            overrides: options::PlanOverrides::default(),
            pic: None,
            output: PathBuf::new(),
            output_exists: false,
            path_exists: true,
            custom_output: false,
            status,
            estimate: None,
            free_scratch: None,
            free_output: None,
            preview: PreviewState::default(),
            restore: Default::default(),
            hand_error: None,
            remote_mode: None,
            wish: Wish::default(),
            pending_trim: queue::IngestTrim::default(),
            from: None,
            recorded: false,
            kept: (None, None),
            copy: None,
            out_dir: None,
            probing: false,
        }
    }

    #[test]
    fn two_downloads_run_at_a_time_oldest_first() {
        let running = || Status::Downloading(Box::new(Work::new(Cancel::default(), None, None)));
        let pick = |s: &[Status]| downloads_to_start(&s.iter().collect::<Vec<_>>());
        use Status::{DownloadWaiting as W, Ready};
        assert_eq!(pick(&[W, Ready, W, W, W]), [0, 2]);
        assert_eq!(pick(&[running(), W, W]), [1]);
        assert_eq!(pick(&[running(), W, running(), W]), Vec::<usize>::new());
        assert_eq!(pick(&[Ready, Status::Queued]), Vec::<usize>::new());
    }

    #[test]
    fn videos_and_pictures_are_known_by_their_extension() {
        assert!(media::is_media_file(Path::new("a/b.MKV")));
        assert!(media::is_media_file(Path::new("a/b.png")));
        assert!(!media::is_media_file(Path::new("a/b.txt")));
    }

    #[test]
    fn parse_pasted_entries_handles_multiline_urls_quoted_paths_and_ignores_prose() {
        let dir = std::env::temp_dir().join(format!("officina-paste-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("clip one.mp4");
        let f2 = dir.join("photo.png");
        std::fs::write(&f1, b"x").unwrap();
        std::fs::write(&f2, b"y").unwrap();

        let text = format!(
            "  https://example.com/a.mp4  \r\n\"{}\"\nnot a link or file\nhttps://example.com/b.mkv\nhttps://example.com/a.mp4\n{}\n",
            f1.display(),
            f2.display()
        );
        let parsed = parse_pasted_entries(&text);
        assert_eq!(parsed.urls, vec!["https://example.com/a.mp4", "https://example.com/b.mkv"]);
        assert_eq!(parsed.paths, vec![f1.clone(), f2.clone()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reorder_ready_item_preserves_working_and_done_positions_and_rejects_invalid_moves() {
        let working = || Status::Working(Box::new(Work::new(Cancel::default(), None, None)));
        let done = || {
            Status::Done(Box::new(Done {
                output: PathBuf::from("out.mkv"),
                output_is_file: true,
                took: Duration::from_secs(1),
                bytes: 100,
                original_gone: false,
                deleting: false,
                delete_error: None,
            }))
        };
        let mut items = vec![
            stub_item(1, working()),
            stub_item(2, Status::Ready),
            stub_item(3, done()),
            stub_item(4, Status::Ready),
            stub_item(5, Status::Ready),
        ];

        // Moving Working or Done items is rejected.
        assert!(!reorder_ready_item(&mut items, 1, 2, false));
        assert!(!reorder_ready_item(&mut items, 2, 3, true));
        assert!(!reorder_ready_item(&mut items, 2, 2, false));
        assert!(!reorder_ready_item(&mut items, 99, 2, false));

        // Dropping Ready(5) onto upper half of Ready(2) places 5 BEFORE 2; Working(1) and Done(3) stay pinned.
        assert!(reorder_ready_item(&mut items, 5, 2, false));
        let ids: Vec<u64> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![1, 5, 3, 2, 4]);

        // Dropping Ready(5) onto upper half of Ready(4) places 5 BEFORE 4 (between 2 and 4).
        assert!(reorder_ready_item(&mut items, 5, 4, false));
        let ids: Vec<u64> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 5, 4]);

        // Dropping Ready(5) onto lower half of Ready(4) places 5 AFTER 4.
        assert!(reorder_ready_item(&mut items, 5, 4, true));
        let ids: Vec<u64> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);

        // Dropping Ready(2) onto upper half of Ready(4) is a no-op since 2 is already before 4.
        assert!(!reorder_ready_item(&mut items, 2, 4, false));
        // Dropping Ready(2) onto lower half of Ready(4) places 2 AFTER 4.
        assert!(reorder_ready_item(&mut items, 2, 4, true));
        let ids: Vec<u64> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![1, 4, 3, 2, 5]);
    }
}
