//! Cubiculum: unified AI creation, editing, animation, and multi-shot Film Room studio.
//!
//! Organized into three top-level rooms:
//! - **STUDIO**: Unified Primary Target Stage + `@1..@9` Reference Tray + intent-driven prompt deck
//!   (`IMAGE | VIDEO | STORYBOARD` when empty, `EDIT IMAGE | ANIMATE` with an image,
//!   `EDIT VIDEO | EXTEND` with a video).
//! - **FILM ROOM**: Multi-shot planning, reusable Cast & Locations sheets, editorial trim,
//!   Oklab color grading, and NLE export.
//! - **GALLERY**: Filterable provenance browser, instant compare, and 1-click load/reference/upscale.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod canvas;
mod film;
mod models_drawer;
mod panels;
#[cfg(test)]
mod tests;
mod works;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use eframe::egui;

use upscaler::animate::WanInventory;
use upscaler::comfy::{Comfy, LoraFile};
use upscaler::config::Config;
use upscaler::create::{self, ClipModel};
use upscaler::handover::{self, Window};
use upscaler::ingest::{self, IngestSource, PreparedMedia};
use upscaler::job::{self, Cancel, Cancelled, Progress};
use upscaler::media::Media;
use upscaler::models::{DownloadProgress, LocalScan, Slot};
use upscaler::preview::{self, Picture};
use upscaler::rewrite::Tier;
use upscaler::studio::brush::Mask;
use upscaler::studio::finish::Finish;
use upscaler::studio::gallery::{Gallery, Work};
use upscaler::studio::queue::{Queue, State};
use upscaler::studio::settings::{DEFAULT_WINDOW_SIZE, MIN_WINDOW_SIZE, Settings, clamp_window_size};
use upscaler::studio::storyboard::Shot;
use upscaler::studio::{self, Request, Studio, Task};
use upscaler::tools::Tools;
use upscaler::track::Followed;
use upscaler::ui::{compare, theme};
use upscaler::video_edit::V2vInventory;
use upscaler::{edit, library, notify, shell};

/// Clips up to this long play in the window; longer ones open in the user's player.
pub const PLAYS_HERE: f64 = 10.0;

/// Valid mask brush radius bounds (fraction of image width).
pub const BRUSH_RADIUS_MIN: f32 = 0.005;
pub const BRUSH_RADIUS_MAX: f32 = 0.25;

/// Idle debounce delay before modified draft settings are auto-flushed to disk.
pub const SETTINGS_AUTOSAVE_DELAY: Duration = Duration::from_millis(1500);

/// Image extensions accepted by Studio (includes HEIC/HEIF and JXR HDR captures routed through ingest).
pub const STUDIO_IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jfif", "webp", "avif", "bmp", "tif", "tiff", "gif", "heic", "heif", "jxr", "wdp", "hdp",
];

/// Calibrated 2D Camera Motion presets (`label`, `glyph`, `prompt_cue`).
pub const CAMERA_MOTIONS: &[(&str, &str, &str)] = &[
    ("Static", "■", "static locked-off camera"),
    ("Push In", "⊕", "smooth slow camera push in"),
    ("Pull Out", "⊖", "smooth slow camera pull out"),
    ("Pan Left", "←", "smooth camera pan left"),
    ("Pan Right", "→", "smooth camera pan right"),
    ("Tilt Up", "↑", "smooth camera tilt up"),
    ("Tilt Down", "↓", "smooth camera tilt down"),
    ("Orbit", "↻", "smooth orbital camera arc around the subject"),
    ("Handheld", "≈", "subtle handheld camera motion"),
];

/// Appends the calibrated camera cue for `motion` to `prompt` without mutating stored text.
pub fn apply_camera_motion(prompt: &str, motion: Option<&str>) -> String {
    let trimmed = prompt.trim();
    let Some(cue) = motion.and_then(|m| CAMERA_MOTIONS.iter().find(|(label, _, _)| label.eq_ignore_ascii_case(m)).map(|(_, _, cue)| *cue)) else {
        return trimmed.to_string();
    };
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.to_ascii_lowercase().contains(&cue.to_ascii_lowercase()) {
        trimmed.to_string()
    } else {
        format!("{trimmed}, {cue}")
    }
}

/// Formats the dynamic window title showing active job progress and queued count.
pub fn format_window_title(progress: Option<&Progress>, queued_extra: usize) -> String {
    let Some(p) = progress else {
        return studio::APP_NAME.to_string();
    };
    let short_stage = {
        let s = p.stage.trim();
        if s.chars().count() > 32 {
            s.chars().take(31).chain(['…']).collect::<String>()
        } else {
            s.to_string()
        }
    };
    let mut parts = vec![studio::APP_NAME.to_string()];
    if let Some(frac) = p.fraction.filter(|f| f.is_finite()) {
        let pct = (frac.clamp(0.0, 1.0) * 100.0).round() as u32;
        parts.push(format!("{pct}%"));
        if !short_stage.is_empty() {
            parts.push(short_stage);
        }
    } else if !short_stage.is_empty() {
        parts.push(short_stage);
    } else {
        parts.push("Working".to_string());
    }
    if queued_extra > 0 {
        parts.push(format!("+{queued_extra} queued"));
    }
    parts.join(" · ")
}

/// Returns up to `limit` most recent unique non-blank prompts from non-private works (newest first).
pub fn recent_prompts(works: &[Arc<Work>], limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for w in works.iter().rev() {
        if w.adult {
            continue;
        }
        let trimmed = w.task.prompt().trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Resolves the companion Officina GUI binary next to `current_exe`, falling back to legacy `upscaler-gui.exe`.
pub fn officina_exe_for(current_exe: &Path) -> PathBuf {
    let officina = current_exe.with_file_name("officina-gui.exe");
    if officina.is_file() { officina } else { current_exe.with_file_name("upscaler-gui.exe") }
}

/// Decodes a still image file into RGBA8 `(width, height, bytes)`.
/// Decodes PNG natively first (fast, no subprocess), falling back to FFmpeg for JPEG/WebP/BMP/TIFF/etc.
pub fn decode_image_rgba(path: &Path, tools: Option<&Tools>) -> anyhow::Result<(usize, usize, Vec<u8>)> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        && let Ok(icon) = eframe::icon_data::from_png_bytes(&bytes)
        && icon.width > 0
        && icon.height > 0
    {
        return Ok((icon.width as usize, icon.height as usize, icon.rgba));
    }
    let tools = tools.ok_or_else(|| anyhow::anyhow!("FFmpeg isn't ready yet to decode this image format."))?;
    let media = Media::probe(tools, path)?;
    if !media.is_image() {
        anyhow::bail!("Only still images can be copied to the clipboard.");
    }
    let pic = preview::original_picture(tools, path, (media.video.width, media.video.height))?;
    Ok((pic.width as usize, pic.height as usize, pic.rgba))
}

/// Copies a still image file to the Windows clipboard as RGBA8 bitmap data.
pub fn copy_image_to_clipboard(path: &Path, tools: Option<&Tools>) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let (width, height, rgba) = decode_image_rgba(path, tools)?;
        let mut clipboard = arboard::Clipboard::new().context("opening Windows clipboard")?;
        clipboard
            .set_image(arboard::ImageData { width, height, bytes: std::borrow::Cow::Owned(rgba) })
            .context("writing image to Windows clipboard")?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (path, tools);
        anyhow::bail!("Image clipboard copy is only supported on Windows.")
    }
}

fn main() -> eframe::Result {
    upscaler::logging::init(studio::APP_NAME);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        upscaler::update::sweep_previous(dir);
    }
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
    let saved = Settings::load().unwrap_or_default();
    let initial_size = saved.window_size.map(clamp_window_size).unwrap_or(DEFAULT_WINDOW_SIZE);
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(studio::APP_NAME)
        .with_icon(upscaler::ui::icon(include_bytes!("../../../assets/icons/cubiculum.png")))
        .with_inner_size(initial_size)
        .with_min_inner_size(MIN_WINDOW_SIZE)
        .with_drag_and_drop(true);
    if saved.window_maximized {
        viewport = viewport.with_maximized(true);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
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
            let keep: Vec<PathBuf> = app
                .queue
                .jobs
                .iter()
                .flat_map(|j| j.request.source.iter().cloned().chain(j.request.task.inputs().into_iter().map(PathBuf::from)))
                .collect();
            if let Err(e) = std::thread::Builder::new().name("ingest-sweep".into()).spawn(move || {
                ingest::sweep_lru(&ingest::ingest_dir(), &keep);
            }) {
                tracing::warn!("could not start ingest LRU sweep thread: {e}");
            }
            app.open(files);
            app.news.watch(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

/// Top-level 3-room navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Studio,
    Film,
    Gallery,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Studio, Mode::Film, Mode::Gallery];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Studio => "STUDIO",
            Mode::Film => "FILM ROOM",
            Mode::Gallery => "GALLERY",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Mode::Studio => "Create, edit, animate, or extend images and videos on one unified stage",
            Mode::Film => "Plan multi-shot films with Cast & Locations, trim, grade, and export",
            Mode::Gallery => "Browse everything you made, compare takes, and load as target or reference",
        }
    }

    /// Room where a finished task is displayed.
    fn of(task: &Task) -> Mode {
        match task {
            Task::Film(_) => Mode::Film,
            _ => Mode::Studio,
        }
    }

    pub fn as_key(self) -> &'static str {
        match self {
            Mode::Studio => "studio",
            Mode::Film => "film",
            Mode::Gallery => "gallery",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "studio" => Some(Mode::Studio),
            "film" => Some(Mode::Film),
            "gallery" => Some(Mode::Gallery),
            _ => None,
        }
    }
}

/// Media kind currently loaded on the Primary Target Stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetKind {
    Image,
    Video,
}

/// Active media target on the Primary Target Stage.
pub struct StageTarget {
    pub kind: TargetKind,
    pub source: Source,
}

/// Intent active in the unified `STUDIO` workspace, driven by what is on Stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StudioIntent {
    /// Empty stage: text-to-image (with optional `@1..@9` references).
    #[default]
    Image,
    /// Empty stage: text-to-video clip.
    Video,
    /// Empty stage: multi-shot storyboard.
    Storyboard,
    /// Image on stage: instruction editing, masked inpainting, or box fill.
    EditImage,
    /// Image on stage: animate to video (Wan 2.2 / LTX I2V).
    Animate,
    /// Video on stage: edit 1–5 s window with VACE / Lucy Edit + SAM 3.1 tracking.
    EditVideo,
    /// Video on stage: extend seamlessly with chained storyboard shots.
    Extend,
}

impl StudioIntent {
    pub fn is_clip(self) -> bool {
        matches!(self, StudioIntent::Video | StudioIntent::Storyboard | StudioIntent::Animate | StudioIntent::EditVideo | StudioIntent::Extend)
    }

    /// Contextual model registry [`Slot`] corresponding to this intent.
    pub fn slot(self) -> Slot {
        match self {
            StudioIntent::Image => Slot::ImageCreate,
            StudioIntent::EditImage => Slot::ImageEdit,
            StudioIntent::Video => Slot::VideoCreate,
            StudioIntent::Animate | StudioIntent::Storyboard | StudioIntent::Extend => Slot::VideoAnimate,
            StudioIntent::EditVideo => Slot::VideoEdit,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            StudioIntent::Image => "IMAGE",
            StudioIntent::Video => "VIDEO",
            StudioIntent::Storyboard => "STORYBOARD",
            StudioIntent::EditImage => "EDIT IMAGE",
            StudioIntent::Animate => "ANIMATE TO VIDEO",
            StudioIntent::EditVideo => "EDIT VIDEO",
            StudioIntent::Extend => "EXTEND",
        }
    }
}

/// Destination for universal ingest (drops, `Ctrl+V`, or inline URL/file pickers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestDest {
    Stage,
    Ref,
    EndFrame,
    FilmCast(usize),
}

/// Active background ingest/normalization operation.
pub struct Ingesting {
    pub cancel: Cancel,
    pub stage: String,
    pub dest: IngestDest,
    pub since: Instant,
}

/// Brief non-blocking completion notice (e.g., `"Converted from HEIC/HEIF"`).
pub struct IngestNote {
    pub text: String,
    pub until: Instant,
}

/// What the central Stage displays.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Stage {
    /// The active target on Stage (or empty drop zone).
    #[default]
    Source,
    Work(String),
    /// Two or more next to each other: takes of one request, or two the user compares.
    Side(Vec<String>),
}

/// The picture or video loaded as the active Stage target.
pub struct Source {
    pub path: PathBuf,
    pub media: Option<Arc<Media>>,
    pub error: Option<String>,
    /// Seconds into a video (live slider readout).
    pub at: f64,
    /// Debounced timestamp used for frame extraction so dragging doesn't flood FFmpeg.
    pub shown_at: f64,
    pub scrub_until: Option<Instant>,
    /// Painted mask region, once drawn.
    pub mask: Option<Painting>,
}

pub struct Painting {
    pub mask: Mask,
    pub shown: Option<egui::TextureHandle>,
}

impl Source {
    pub fn new(path: PathBuf) -> Self {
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

/// Discovered ComfyUI installation and models.
pub struct Models {
    pub comfy: Result<Comfy, String>,
    /// Whether the default picture model is complete.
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
    pub fn find(config: &Config, s: &Settings) -> Self {
        let (comfy_root, comfy_models) = studio::effective_comfy_paths(config, s);
        let comfy = Comfy::find(&comfy_root, &comfy_models).map_err(|e| format!("{e:#}"));
        let Ok(c) = &comfy else {
            let why = comfy.as_ref().err().cloned().unwrap_or_default();
            return Self {
                picture: Err(why),
                comfy,
                picture_loras: vec![],
                clip: vec![],
                clip_loras: vec![],
                wan: WanInventory::default(),
                wan_loras: vec![],
                v2v: V2vInventory::default(),
                v2v_loras: vec![],
            };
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

/// Something to look at, loaded when first requested.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Want {
    Thumb(PathBuf),
    /// Tiny blurred preview for covered private works.
    Blur(PathBuf),
    /// A picture, or a video's frame at some milliseconds.
    Full(PathBuf, u64),
    /// A picture scaled to match another's dimensions for 1:1 compare.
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
    /// Whether these requests may be queued; they carry their saved masks.
    Checked(Vec<Request>, Result<(), String>),
    Progress(u64, Progress),
    /// None is cancelled.
    Done(u64, Option<Result<Box<Work>, String>>),
    Deleted(Vec<String>, Result<(), String>),
    Writing(Progress),
    /// A rewritten prompt. None is cancelled.
    Written(Option<Result<String, String>>),
    Following(Progress),
    /// Tracked mask sequence. None is cancelled.
    Followed(Option<Result<Box<Followed>, String>>),
    Drafting(Progress),
    /// Quick film preview path. None is cancelled.
    Drafted(Option<Result<PathBuf, String>>),
    /// User-supplied clip duration for a film shot.
    OwnClip(upscaler::studio::film::Spot, PathBuf, Result<Option<f64>, String>),
    /// Universal ingest progress stage.
    IngestProgress(String),
    /// Universal ingest completion. None is cancelled.
    Ingested(IngestDest, Option<Result<PreparedMedia, String>>),
    /// Instant video frame extraction result.
    FrameExtracted(f64, Result<PathBuf, String>),
    /// Local ComfyUI model/LoRA scan completion.
    LocalScanned(Box<LocalScan>),
    /// Model drawer download progress.
    ModelDownloadProgress(DownloadProgress),
    /// Model drawer download completion. None is cancelled.
    ModelDownloadDone(Option<Result<PathBuf, String>>),
    /// Cached ONNX + ComfyUI GPU memory has been released.
    GpuMemoryFreed,
}

/// The prompt rewriter at work on a request.
pub struct Writing {
    pub cancel: Cancel,
    pub stage: String,
    pub since: Instant,
    prompt: String,
    field: Field,
}

/// Prompt fields that support `WRITE IT OUT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Image,
    Edit,
    Clip,
    Animate,
    StoryboardFirst,
}

/// SAM 3.1 tracking job for a painted video mask.
pub struct Following {
    pub cancel: Cancel,
    pub stage: String,
    pub since: Instant,
    of: Place,
}

/// Snapshot of the painted mask and clip window that was tracked.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    start: f64,
    duration: f64,
    mask: Option<PathBuf>,
    painted: Vec<u8>,
}

/// Tracked mask result and its currently displayed frame texture.
pub struct Found {
    of: Place,
    pub place: Followed,
    pub shown: Option<(u64, egui::TextureHandle)>,
}

pub enum Ask {
    Settings { force_shortcuts: Option<bool> },
    Adult,
    Delete(Vec<String>),
    /// A film, by id and name.
    DeleteFilm(String, String),
    /// A shot inside the currently open film.
    DeleteShot { index: usize, label: String },
    /// A Cast & Locations member inside the currently open film.
    DeleteCast { id: String, name: String },
    /// Confirmation guard when window close is requested while a job/download is running.
    CloseWhileWorking,
}

pub struct App {
    pub ctx: egui::Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pub config: Config,
    window: Option<Window>,
    pub tools: Option<Result<Tools, String>>,
    pub get_ffmpeg: upscaler::ui::ffmpeg::Getter,
    pub get_face_models: upscaler::ui::face::GetFaceModels,
    pub news: upscaler::ui::news::Notice,
    pub models: Option<Models>,
    pub models_drawer: models_drawer::DrawerState,
    /// Panel settings and preferences.
    pub s: Settings,
    /// Path to `settings.json` on disk (`None` in unconfigured unit tests so real `%APPDATA%` stays untouched).
    pub settings_path: Option<PathBuf>,
    pub last_saved_settings: Settings,
    pub settings_dirty_since: Option<Instant>,
    pub confirm_exit: bool,
    pub settings_note: Option<String>,
    gallery: Option<Gallery>,
    pub works: Vec<Arc<Work>>,
    pub works_version: u64,
    works_changed: Option<SystemTime>,
    pub shown_cache: works::ShownCache,
    pub queue: Queue,
    /// Jobs from the previous session wait until resumed.
    pub paused: bool,
    pub running: Option<(u64, Cancel, Progress)>,
    pub writing: Option<Writing>,
    /// Original and rewritten prompt for 1-click undo.
    pub written: Option<(String, String)>,
    pub following: Option<Following>,
    pub found: Option<Found>,
    /// Active background ingest/normalization job.
    pub ingesting: Option<Ingesting>,
    /// Brief completion notice for normalized media.
    pub ingest_note: Option<IngestNote>,
    /// Inline `+ PASTE / URL` popover state.
    pub url_input_open: bool,
    pub url_input: String,
    pub url_dest: IngestDest,
    /// Finished and failed while unfocused.
    unseen: (usize, usize),

    pub mode: Mode,
    pub intent: StudioIntent,
    /// Active media loaded on the Primary Target Stage (None = Empty / From Scratch).
    pub target: Option<StageTarget>,
    /// Unified `@1..@9` Reference Tray in `STUDIO`.
    pub refs: Vec<PathBuf>,
    /// Optional starting image for empty-stage Storyboard mode.
    pub storyboard_source: Option<PathBuf>,
    /// When enabled in `EditVideo`, automatically splices the edited clip back into the full video.
    pub splice_back: bool,
    /// Post-generation AI finishing options applied before saving into the gallery.
    pub finish: Finish,
    /// Shot index whose prompt field should take keyboard focus on the next frame (set by EXTEND).
    pub focus_shot_prompt: Option<usize>,
    stages: HashMap<Mode, Stage>,
    pub view: compare::View,
    pub brush: Brush,
    pub takes: u8,
    pub keep_seed: bool,
    pub problem: Option<String>,
    pub ask: Option<Ask>,
    /// Private works the user has clicked to reveal.
    pub revealed: HashSet<String>,
    pub filter: works::Filter,
    pub media_filter: works::MediaFilter,
    pub search: String,
    /// Work selected in the Gallery inspector.
    pub picked: Option<String>,
    /// Work open in the fullscreen Gallery Lightbox.
    pub lightbox: Option<String>,
    /// Collapsible left Queue rail visibility.
    pub queue_rail_open: bool,
    /// Collapsible Recent Works strip visibility in Studio.
    pub recent_strip_open: bool,
    /// Takes marked to keep when viewing side by side.
    pub chosen: HashSet<String>,
    /// Film Room state.
    pub room: film::Room,
    looks: Looks,
    pub last_frame: Option<(PathBuf, egui::TextureHandle)>,
    pub last_window_title: String,
    pub readiness_dismissed: bool,
    looked_for_mail: Instant,
    last_idle_check: Instant,
}

fn use_disk_stores() -> bool {
    !cfg!(test) || std::env::var_os("APPDATA").is_some_and(|a| a.to_string_lossy().contains("scratchpad"))
}

fn cached_gpu_card() -> Option<&'static str> {
    static GPU_CARD: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    GPU_CARD
        .get_or_init(|| {
            let out = upscaler::tools::command("nvidia-smi".as_ref())
                .args(["--query-gpu=name,driver_version,memory.total", "--format=csv,noheader,nounits"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.lines().find(|l| !l.trim().is_empty())?;
            let mut parts = line.split(',').map(str::trim);
            let name = parts.next().filter(|s| !s.is_empty())?;
            let driver = parts.next().unwrap_or("unknown");
            let mem = parts.next().and_then(|m| m.parse::<u64>().ok());
            Some(match mem {
                Some(mb) => format!("{name} (driver {driver}, {:.0} GiB)", mb as f64 / 1024.0),
                None => format!("{name} (driver {driver})"),
            })
        })
        .as_deref()
}

impl App {
    fn new(ctx: &egui::Context, window: Option<Window>) -> Self {
        let (tx, rx) = channel();
        let mut problem = None;
        let mut noted = |r: anyhow::Error| problem = Some(format!("{r:#}"));
        let disk = use_disk_stores();
        let config = if disk {
            Config::load(None).unwrap_or_else(|e| {
                noted(e);
                Config::default()
            })
        } else {
            Config::default()
        };
        let settings_path = disk.then(studio::data_dir).flatten().map(|d| d.join("settings.json"));
        let mut s = match &settings_path {
            Some(p) => upscaler::studio::store::Store::at(p.clone()).read().unwrap_or_else(|e| {
                noted(e);
                Settings::default()
            }),
            None => Settings::default(),
        };
        if s.storyboard.shots.is_empty() {
            s.storyboard.shots = vec![Shot::default(), Shot::default()];
        }
        let finish = s.finish;
        let initial_mode = s.last_mode.as_deref().and_then(Mode::from_key).unwrap_or(Mode::Studio);
        let last_saved_settings = s.clone();
        let queue = if disk {
            Queue::load().unwrap_or_else(|e| {
                noted(e);
                Queue::default()
            })
        } else {
            Queue::default()
        };
        let mut app = Self {
            ctx: ctx.clone(),
            tx,
            rx,
            config,
            window,
            tools: None,
            get_ffmpeg: Default::default(),
            get_face_models: Default::default(),
            news: Default::default(),
            models: None,
            models_drawer: Default::default(),
            s,
            settings_path,
            last_saved_settings,
            settings_dirty_since: None,
            confirm_exit: false,
            settings_note: None,
            gallery: if disk { Gallery::open() } else { None },
            works: Vec::new(),
            works_version: 0,
            works_changed: None,
            shown_cache: works::ShownCache::default(),
            paused: queue.waiting() > 0,
            queue_rail_open: !queue.jobs.is_empty(),
            recent_strip_open: false,
            queue,
            running: None,
            writing: None,
            written: None,
            following: None,
            found: None,
            ingesting: None,
            ingest_note: None,
            url_input_open: false,
            url_input: String::new(),
            url_dest: IngestDest::Stage,
            unseen: (0, 0),
            mode: initial_mode,
            intent: StudioIntent::Image,
            target: None,
            refs: Vec::new(),
            storyboard_source: None,
            splice_back: false,
            finish,
            focus_shot_prompt: None,
            stages: HashMap::new(),
            view: compare::View::default(),
            brush: Brush { on: false, radius: 0.05, soft: 0.3, erase: false },
            takes: 1,
            keep_seed: false,
            problem,
            ask: None,
            revealed: HashSet::new(),
            filter: works::Filter::All,
            media_filter: works::MediaFilter::All,
            search: String::new(),
            picked: None,
            lightbox: None,
            chosen: HashSet::new(),
            room: film::Room::new(if disk { upscaler::studio::film::Films::open() } else { None }),
            looks: Looks { all: HashMap::new(), waiting: Vec::new(), loading: 0, turn: 0 },
            last_frame: None,
            last_window_title: studio::APP_NAME.to_string(),
            readiness_dismissed: false,
            looked_for_mail: Instant::now(),
            last_idle_check: Instant::now(),
        };
        app.read_gallery();
        app.find_programs();
        app
    }

    /// Whether any active generation, export, rewrite, tracking, download, or Film preview is running.
    pub fn is_busy_working(&self) -> bool {
        self.running.is_some()
            || self.writing.is_some()
            || self.following.is_some()
            || self.models_drawer.downloading.is_some()
            || self.room.draft.is_some()
    }

    /// Human-readable summary of active background work for the close-confirmation modal.
    pub fn busy_summary(&self) -> String {
        let mut active = Vec::new();
        if let Some((id, _, p)) = &self.running {
            let kind = self
                .queue
                .jobs
                .iter()
                .find(|j| j.id == *id)
                .map(|j| if matches!(j.request.task, Task::Film(_)) { "film export" } else { j.request.task.label() })
                .unwrap_or("generation");
            if p.stage.is_empty() {
                active.push(format!("active {kind}"));
            } else {
                active.push(format!("active {kind} ({})", p.stage));
            }
        }
        if let Some(dl) = &self.models_drawer.downloading {
            active.push(format!("model download ({})", dl.label));
        }
        if self.writing.is_some() {
            active.push("prompt rewrite".into());
        }
        if self.following.is_some() {
            active.push("SAM 3.1 mask tracking".into());
        }
        if self.room.draft.is_some() {
            active.push("Film Room preview render".into());
        }
        if active.is_empty() {
            "Active work is still running.".into()
        } else {
            format!("Currently running: {}.", active.join(", "))
        }
    }

    /// Number of queue jobs visible under the current adult-mode filter.
    pub fn visible_queue_count(&self) -> usize {
        self.queue
            .jobs
            .iter()
            .filter(|j| {
                let is_priv = !self.s.adult && (studio::is_adult_request(&j.request, &self.works) || self.request_uses_private_path(&j.request));
                !(matches!(j.state, State::Failed(_)) && is_priv)
            })
            .count()
    }

    /// Switches top-level workspace room, flushing any open Film plan first.
    pub fn switch_mode(&mut self, next: Mode) {
        if self.mode == next {
            return;
        }
        let save_err = if self.mode == Mode::Film { self.room.save() } else { None };
        self.mode = next;
        self.s.last_mode = Some(next.as_key().to_string());
        self.brush.on = false;
        self.lightbox = None;
        self.problem = save_err;
        self.view = Default::default();
    }

    /// Toggles the Stage mask brush when an editable Image or Video is currently on Stage.
    pub fn toggle_brush(&mut self) {
        if self.mode != Mode::Studio {
            return;
        }
        if self.brush.on {
            self.brush.on = false;
            return;
        }
        if self.stage() != Stage::Source {
            return;
        }
        let Some(kind) = self.target.as_ref().filter(|t| t.source.error.is_none()).map(|t| t.kind) else {
            return;
        };
        match kind {
            TargetKind::Image => {
                self.set_intent(StudioIntent::EditImage);
                self.brush.on = true;
                self.view.marking = false;
                self.s.edit.area = None;
            }
            TargetKind::Video => {
                self.set_intent(StudioIntent::EditVideo);
                self.brush.on = true;
                self.view.marking = false;
            }
        }
    }

    /// Smoothly scales the active brush radius up or down within [`BRUSH_RADIUS_MIN`]..=[`BRUSH_RADIUS_MAX`].
    pub fn adjust_brush_radius(&mut self, grow: bool) {
        let factor = if grow { 1.25 } else { 0.8 };
        self.brush.radius = (self.brush.radius * factor).clamp(BRUSH_RADIUS_MIN, BRUSH_RADIUS_MAX);
    }

    pub fn brush_undo(&mut self) {
        if let Some(p) = self.source_mut().and_then(|s| s.mask.as_mut())
            && p.mask.can_undo()
        {
            p.mask.undo();
            p.shown = None;
        }
    }

    pub fn brush_redo(&mut self) {
        if let Some(p) = self.source_mut().and_then(|s| s.mask.as_mut())
            && p.mask.redo()
        {
            p.shown = None;
        }
    }

    /// Toggles `★` Favorite on the active `Stage::Work(id)` or selected Gallery work.
    pub fn toggle_active_favourite(&mut self) {
        let target_id = match self.mode {
            Mode::Gallery => self.picked.clone(),
            _ => match self.stage() {
                Stage::Work(id) => Some(id),
                _ => None,
            },
        };
        if let Some(id) = target_id
            && self.work(&id).is_some()
        {
            self.update_work(&id, |w| w.favourite = !w.favourite);
        }
    }

    /// Steps backward (`forward = false`) or forward (`forward = true`) through visible works,
    /// respecting `self.s.adult` and the active Gallery filter.
    pub fn step_visible_work(&mut self, forward: bool) {
        match self.mode {
            Mode::Gallery => {
                let list = works::shown(self);
                if list.is_empty() {
                    return;
                }
                let next_idx = match self.picked.as_deref().and_then(|id| list.iter().position(|w| w.id == id)) {
                    Some(idx) if forward => (idx + 1).min(list.len() - 1),
                    Some(idx) => idx.saturating_sub(1),
                    None => 0,
                };
                let next_id = list[next_idx].id.clone();
                if self.picked.as_deref() != Some(next_id.as_str()) {
                    self.picked = Some(next_id.clone());
                    if self.lightbox.is_some() {
                        self.lightbox = Some(next_id);
                    }
                    self.view = Default::default();
                }
            }
            Mode::Studio => {
                let Stage::Work(cur_id) = self.stage() else { return };
                let mut list = works::shown(self);
                if !list.iter().any(|w| w.id == cur_id) {
                    list = self.works.iter().rev().filter(|w| self.s.adult || !w.adult).cloned().collect();
                }
                let Some(idx) = list.iter().position(|w| w.id == cur_id) else { return };
                let next_idx = if forward { (idx + 1).min(list.len() - 1) } else { idx.saturating_sub(1) };
                if next_idx != idx {
                    self.set_stage(Stage::Work(list[next_idx].id.clone()));
                }
            }
            Mode::Film => {
                if let Some(f) = &self.room.open
                    && !f.shots.is_empty()
                {
                    let next = if forward { (self.room.shot + 1).min(f.shots.len() - 1) } else { self.room.shot.saturating_sub(1) };
                    if next != self.room.shot {
                        self.room.shot = next;
                        self.room.show_clip = true;
                        self.room.tab = film::Tab::Shot;
                        self.set_stage(Stage::Source);
                    }
                }
            }
        }
    }

    /// Opens the Recycle Bin delete confirmation modal for the selected Gallery work or active `Stage::Work`.
    pub fn ask_delete_active_work(&mut self) {
        let target_id = match self.mode {
            Mode::Gallery => self.picked.clone(),
            _ => match self.stage() {
                Stage::Work(id) => Some(id),
                _ => None,
            },
        };
        if let Some(id) = target_id
            && self.work(&id).is_some()
        {
            self.ask = Some(Ask::Delete(vec![id]));
        }
    }

    /// Releases cached ONNX sessions and unloads ComfyUI models from VRAM on a background thread.
    pub fn free_gpu_memory(&mut self) {
        if self.is_busy_working() {
            return;
        }
        self.spawn(|tx| {
            upscaler::onnx::release_kept();
            upscaler::comfy::free_vram();
            let _ = tx.send(Msg::GpuMemoryFreed);
        });
    }

    /// Privacy-safe plain-text system health summary (contains zero prompts, file names, user paths, or tokens).
    pub fn diagnostics_report(&self) -> String {
        let gpu_card = cached_gpu_card().unwrap_or("unavailable");
        let vram = match upscaler::vram::glance() {
            Some(c) => format!("{:.1} / {:.1} GiB ({} / {} MiB)", c.used_mb as f64 / 1024.0, c.total_mb as f64 / 1024.0, c.used_mb, c.total_mb),
            None => "active or unprobed".to_string(),
        };
        let avail_ram = upscaler::vram::available_ram_mb();
        let total_ram = upscaler::vram::total_ram_mb();

        let comfy_status = match &self.models {
            None => "scanning",
            Some(Models { comfy: Ok(_), .. }) => "ready",
            Some(Models { comfy: Err(_), .. }) => "not found",
        };
        let comfy_ver = upscaler::comfy::detected_version()
            .or_else(|| self.models_drawer.registry.as_ref().and_then(|r| r.comfyui_version.clone()))
            .unwrap_or_else(|| "not probed".to_string());
        let comfy_warn = if upscaler::comfy::version_warning().is_some() { " (warning: < 0.40.0)" } else { "" };

        let tools_ok = self.tools.as_ref().and_then(|r| r.as_ref().ok());
        let ffmpeg_status = match &self.tools {
            None => "scanning",
            Some(Ok(_)) => "ready",
            Some(Err(_)) => "missing",
        };
        let onnx_provider = match tools_ok.and_then(|t| t.ai) {
            Some(upscaler::options::AiEngine::Span(p)) => p.label(),
            None => "none",
        };
        let span_status = match tools_ok {
            Some(t) if t.span4x.is_some() || t.span4x_rgb.is_some() => "ready",
            Some(_) => "missing",
            None => "unknown",
        };
        let face_status = match tools_ok {
            Some(t) if t.face.is_some() => "ready",
            Some(_) => "not installed",
            None => "unknown",
        };
        let rife_status = match self.models.as_ref().and_then(|m| m.comfy.as_ref().ok()) {
            Some(c) if upscaler::smooth::find(&c.root, &c.models).is_ok() => "ready",
            Some(_) => "not installed",
            None => "unknown",
        };

        let scratch = job::scratch_dir(&self.config.work_dir);
        let scratch_free = scratch
            .ancestors()
            .find(|d| d.exists())
            .and_then(|d| fs4::available_space(d).ok())
            .map_or_else(|| "unknown".to_string(), upscaler::units::bytes);

        let running = usize::from(self.running.is_some());
        let waiting = self.queue.waiting();
        let failed = self.queue.jobs.iter().filter(|j| matches!(j.state, State::Failed(_))).count();
        let visible_works = self.works.iter().filter(|w| self.s.adult || !w.adult).count();
        let fav_works = self.works.iter().filter(|w| (self.s.adult || !w.adult) && w.favourite).count();

        let mut report = format!(
            "Cubiculum v{} ({}/{})\n\
             GPU: {gpu_card} | VRAM: {vram}\n\
             System RAM: {:.1} / {:.1} GiB free ({avail_ram} / {total_ram} MiB)\n\
             ComfyUI: {comfy_status} | version: {comfy_ver}{comfy_warn}\n\
             FFmpeg: {ffmpeg_status}\n\
             ONNX & Finishing: runtime={onnx_provider} | SPAN={span_status} | Face={face_status} | RIFE={rife_status}\n\
             Scratch free disk: {scratch_free}\n\
             Queue: running={running} | waiting={waiting} | failed={failed} | paused={}\n\
             Gallery: works={visible_works} | favorites={fav_works}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            avail_ram as f64 / 1024.0,
            total_ram as f64 / 1024.0,
            self.paused,
        );
        let recent_logs = upscaler::logging::recent_error_lines(studio::APP_NAME, 10);
        if !recent_logs.is_empty() {
            report.push_str("\nRecent Warnings/Errors:\n");
            report.push_str(&recent_logs.join("\n"));
        }
        report
    }

    pub fn copy_diagnostics(&mut self, ctx: &egui::Context) {
        ctx.copy_text(self.diagnostics_report());
        let msg = "Copied privacy-safe diagnostics to clipboard.".to_string();
        self.models_drawer.note = Some(msg.clone());
        self.settings_note = Some(msg.clone());
        self.ingest_note = Some(IngestNote { text: msg, until: Instant::now() + Duration::from_secs(4) });
    }

    /// Creates (if needed) and opens Cubiculum's rolling logs directory in Explorer.
    pub fn open_logs(&mut self) {
        if let Some(dir) = upscaler::logging::log_dir(studio::APP_NAME) {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                self.problem = Some(format!("Could not create logs folder: {e}"));
                return;
            }
            shell::play(&dir);
        } else {
            self.problem = Some("Logs folder is unavailable (LOCALAPPDATA not set).".into());
        }
    }

    /// Resolves the currently displayed still image path (finished work, Stage target, or Gallery selection).
    pub fn active_still_image_path(&self) -> Option<PathBuf> {
        match self.mode {
            Mode::Gallery => {
                let id = self.picked.as_deref()?;
                let w = self.work(id)?;
                (!self.hidden(w) && !w.is_clip()).then(|| w.file.clone())
            }
            Mode::Studio => match self.stage() {
                Stage::Work(id) => {
                    let w = self.work(&id)?;
                    (!self.hidden(w) && !w.is_clip()).then(|| w.file.clone())
                }
                Stage::Source => self
                    .target
                    .as_ref()
                    .filter(|t| t.kind == TargetKind::Image && t.source.error.is_none())
                    .map(|t| t.source.path.clone()),
                Stage::Side(_) => None,
            },
            Mode::Film => None,
        }
    }

    /// Copies a specific still image file to the OS clipboard and shows a toast.
    pub fn copy_image_file(&mut self, path: &Path) {
        let tools = self.tools.as_ref().and_then(|r| r.as_ref().ok());
        match copy_image_to_clipboard(path, tools) {
            Ok(()) => {
                self.problem = None;
                self.ingest_note = Some(IngestNote {
                    text: "Copied image to clipboard.".into(),
                    until: Instant::now() + Duration::from_secs(4),
                });
            }
            Err(e) => {
                self.problem = Some(format!("Could not copy image: {e:#}"));
            }
        }
    }

    /// Copies the currently shown still image on Stage or in Gallery to the OS clipboard.
    pub fn copy_stage_image(&mut self) {
        let Some(path) = self.active_still_image_path() else { return };
        self.copy_image_file(&path);
    }

    /// Returns a `(headline, detail)` readiness issue for the Studio startup banner ONLY when
    /// ComfyUI is missing, below minimum version, or the active Studio intent lacks a ready model.
    pub fn readiness_issue(&self) -> Option<(String, String)> {
        let m = self.models.as_ref()?;
        let comfy = match &m.comfy {
            Ok(c) => c,
            Err(why) => return Some(("ComfyUI not found".into(), why.clone())),
        };
        if let Some(warn) = self
            .models_drawer
            .registry
            .as_ref()
            .and_then(|r| r.comfyui_warning.clone())
            .or_else(upscaler::comfy::version_warning)
        {
            return Some(("ComfyUI update recommended".into(), warn));
        }
        match self.intent {
            StudioIntent::Image => {
                let flux_ready = self
                    .s
                    .picture
                    .model_override
                    .as_deref()
                    .is_some_and(|ov| edit::is_flux2_override(ov) && comfy.find_flux2(ov).is_some());
                if !flux_ready && m.picture.is_err() {
                    return Some((
                        "Image model missing".into(),
                        "Install Qwen-Image-2.1 or Flux.2 in Models & Updates to generate images.".into(),
                    ));
                }
            }
            StudioIntent::EditImage => {
                let flux_ready = self
                    .s
                    .edit
                    .model_override
                    .as_deref()
                    .is_some_and(|ov| edit::is_flux2_override(ov) && comfy.find_flux2(ov).is_some());
                if !flux_ready && m.picture.is_err() {
                    return Some((
                        "Image edit model missing".into(),
                        "Install Qwen-Image-2.1 or Flux.2 in Models & Updates to edit images.".into(),
                    ));
                }
            }
            StudioIntent::Video => {
                let wanted = self.s.clip.model_override.as_deref().or(self.s.clip.model.as_deref());
                let ltx_ready = wanted.is_some_and(upscaler::animate::is_ltx_override) && comfy.find_ltx().is_some();
                if !ltx_ready && m.clip.is_empty() {
                    return Some((
                        "Video model missing".into(),
                        "Install Wan 2.2 or LTX-2.3 in Models & Updates to create video clips.".into(),
                    ));
                }
            }
            StudioIntent::Animate => {
                let wanted = self.s.animate.model_override.as_deref().or(self.s.animate.backend_id.as_deref());
                let ltx_ready = wanted.is_some_and(upscaler::animate::is_ltx_override) && comfy.find_ltx().is_some();
                if !ltx_ready && !m.wan.is_ready() {
                    return Some((
                        "Animation model missing".into(),
                        "Install Wan 2.2 I2V or LTX-2.3 in Models & Updates to animate images.".into(),
                    ));
                }
            }
            StudioIntent::EditVideo => {
                if !m.v2v.is_ready() {
                    return Some((
                        "Video edit model missing".into(),
                        "Install Wan 2.2 VACE or Lucy Edit in Models & Updates to edit videos.".into(),
                    ));
                }
            }
            StudioIntent::Storyboard => {
                let starts_from_t2v = self.storyboard_source.is_none();
                let needs_i2v = !starts_from_t2v || self.s.storyboard.shots.len() > 1;
                if (starts_from_t2v && m.clip.is_empty()) || (needs_i2v && !m.wan.is_ready()) {
                    return Some((
                        "Storyboard video model missing".into(),
                        "Install Wan 2.2 T2V/I2V in Models & Updates to run storyboards.".into(),
                    ));
                }
            }
            StudioIntent::Extend => {
                if !m.wan.is_ready() {
                    return Some((
                        "Video extension model missing".into(),
                        "Install Wan 2.2 I2V in Models & Updates to extend clips.".into(),
                    ));
                }
            }
        }
        None
    }

    /// Tracks viewport size (when not maximized), maximized state, and active room without marking
    /// settings dirty on idle frames.
    pub fn sync_window_and_mode_settings(&mut self, ctx: &egui::Context) {
        let (inner_size, maximized) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.inner_rect.map(|r| [r.width(), r.height()]), vp.maximized)
        });
        if let Some(max) = maximized
            && max != self.s.window_maximized
        {
            self.s.window_maximized = max;
        }
        if !self.s.window_maximized
            && maximized != Some(true)
            && let Some(raw) = inner_size
            && raw[0].is_finite()
            && raw[1].is_finite()
            && raw[0] >= 100.0
            && raw[1] >= 100.0
        {
            let clamped = clamp_window_size(raw);
            let baseline = self.s.window_size.unwrap_or(DEFAULT_WINDOW_SIZE);
            if (clamped[0] - baseline[0]).abs() > 2.0 || (clamped[1] - baseline[1]).abs() > 2.0 {
                self.s.window_size = Some(clamped);
            }
        }
        let persisted_mode = self.s.last_mode.as_deref().and_then(Mode::from_key).unwrap_or(Mode::Studio);
        if self.mode != persisted_mode {
            self.s.last_mode = Some(self.mode.as_key().to_string());
        }
    }

    /// Updates the OS window title whenever active job progress or queued count changes.
    pub fn sync_window_title(&mut self, ctx: &egui::Context) {
        let progress = self.running.as_ref().map(|(_, _, p)| p);
        let title = format_window_title(progress, self.queue.waiting());
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    pub fn spawn(&self, work: impl FnOnce(Sender<Msg>) + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let spawned = std::thread::Builder::new().name("cubiculum-work".into()).spawn(move || {
            work(tx);
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            tracing::error!("could not start a worker thread: {e}");
        }
    }

    /// Probes FFmpeg and ComfyUI models on a background thread.
    pub fn find_programs(&self) {
        let config = self.config.clone();
        let settings = self.s.clone();
        self.spawn(move |tx| {
            let _ = cached_gpu_card();
            let _ = upscaler::vram::glance();
            let _ = tx.send(Msg::Tools(Tools::find(&config).map(Box::new).map_err(|e| format!("{e:#}"))));
            let _ = tx.send(Msg::Models(Box::new(Models::find(&config, &settings))));
        });
    }

    fn refresh_registry(&mut self) {
        let comfy = self.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
        let tools = self.tools.as_ref().and_then(|r| r.as_ref().ok());
        self.models_drawer.refresh(comfy, tools);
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

    /// Walks parent links back to the oldest ancestor work plus any non-gallery source file.
    pub fn lineage_chain(&self, id: &str) -> (Option<PathBuf>, Vec<Arc<Work>>) {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur_id = Some(id.to_string());
        while let Some(cid) = cur_id {
            if chain.len() >= 16 || !seen.insert(cid.clone()) {
                break;
            }
            let Some(w) = self.work(&cid).cloned() else { break };
            let next = w.parents.first().cloned();
            chain.push(w);
            cur_id = next;
        }
        chain.reverse();
        let root_source = chain
            .first()
            .and_then(|w| w.source.clone())
            .filter(|p| p.is_file() && !chain.iter().any(|w| w.file == *p));
        (root_source, chain)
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
        if self.lightbox.as_ref().is_some_and(|id| private_ids.contains(id)) {
            self.lightbox = None;
        }
        self.chosen.retain(|id| !private_ids.contains(id));

        if self.target.as_ref().is_some_and(|t| self.is_private_path(&t.source.path)) {
            self.clear_target();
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

        self.refs.retain(|p| !is_priv(p));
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

    pub fn target_kind(&self) -> Option<TargetKind> {
        self.target.as_ref().map(|t| t.kind)
    }

    pub fn active_slot(&self) -> Slot {
        match self.mode {
            Mode::Film => Slot::VideoAnimate,
            _ => self.intent.slot(),
        }
    }

    /// Active Stage target source (when in `STUDIO`).
    pub fn source(&self) -> Option<&Source> {
        (self.mode == Mode::Studio).then(|| self.target.as_ref().map(|t| &t.source)).flatten()
    }

    pub fn source_mut(&mut self) -> Option<&mut Source> {
        (self.mode == Mode::Studio).then(|| self.target.as_mut().map(|t| &mut t.source)).flatten()
    }

    /// Ensures `self.intent` is valid for the current Stage target.
    pub fn sync_intent_for_target(&mut self) {
        match self.target_kind() {
            None => {
                if !matches!(self.intent, StudioIntent::Image | StudioIntent::Video | StudioIntent::Storyboard) {
                    self.intent = StudioIntent::Image;
                }
            }
            Some(TargetKind::Image) => {
                if !matches!(self.intent, StudioIntent::EditImage | StudioIntent::Animate) {
                    self.intent = StudioIntent::EditImage;
                }
            }
            Some(TargetKind::Video) => {
                if !matches!(self.intent, StudioIntent::EditVideo | StudioIntent::Extend) {
                    self.intent = StudioIntent::EditVideo;
                }
            }
        }
    }

    /// Switches `StudioIntent` within the current target's valid options.
    pub fn set_intent(&mut self, intent: StudioIntent) {
        self.intent = intent;
        self.sync_intent_for_target();
        self.brush.on = false;
        self.view.marking = false;
        if self.intent == StudioIntent::Extend
            && let Some(t) = self.target.as_ref().filter(|t| t.kind == TargetKind::Video)
        {
            self.s.storyboard.prepend_clip = Some(t.source.path.clone());
            if self.s.storyboard.shots.is_empty() {
                self.s.storyboard.shots.push(Shot::default());
            }
        }
    }

    /// Clears the Primary Target Stage back to empty (`From Scratch`).
    pub fn clear_target(&mut self) {
        let was_extend = self.intent == StudioIntent::Extend;
        self.target = None;
        self.s.edit.mask = None;
        self.s.edit.area = None;
        self.s.edit_video.mask = None;
        self.s.storyboard.prepend_clip = None;
        self.found = None;
        self.brush.on = false;
        self.view.marking = false;
        self.room.for_shot = None;
        self.intent = if was_extend { StudioIntent::Storyboard } else { StudioIntent::Image };
        self.set_stage(Stage::Source);
    }

    /// Adds a picture to the `@1..@9` Reference Tray (deduplicated, capped at `MAX_REFS`).
    pub fn add_ref(&mut self, path: PathBuf) {
        if self.refs.len() >= edit::MAX_REFS {
            self.problem = Some(format!("Reference tray already has the maximum {} images.", edit::MAX_REFS));
            return;
        }
        if !self.refs.contains(&path) {
            self.refs.push(path);
        }
        self.problem = None;
    }

    /// Swaps `@1` in the Reference Tray with the Primary Target Stage image, or promotes `@1`
    /// onto Stage when Stage is empty (or holds a video).
    pub fn swap_ref1_with_stage(&mut self) {
        if self.refs.is_empty() {
            return;
        }
        self.mode = Mode::Studio;
        if let Some(t) = self.target.as_ref().filter(|t| t.kind == TargetKind::Image) {
            let old_stage = t.source.path.clone();
            let new_stage = std::mem::replace(&mut self.refs[0], old_stage);
            let keep_intent = if self.intent == StudioIntent::Animate { StudioIntent::Animate } else { StudioIntent::EditImage };
            self.work_on_with(new_stage, TargetKind::Image, keep_intent);
        } else {
            let new_stage = self.refs.remove(0);
            self.work_on_with(new_stage, TargetKind::Image, StudioIntent::EditImage);
        }
    }

    /// Applies a contextual model choice from either the inspector pill or the Models Drawer.
    pub fn apply_slot_model_selection(&mut self, slot: Slot, model_id: &str) {
        match slot {
            Slot::ImageCreate => self.s.picture.model_override = Some(model_id.to_string()),
            Slot::ImageEdit => self.s.edit.model_override = Some(model_id.to_string()),
            Slot::VideoAnimate => {
                self.s.animate.model_override = Some(model_id.to_string());
                if !upscaler::animate::is_ltx_override(model_id) {
                    self.s.animate.backend_id = Some(model_id.to_string());
                    self.s.storyboard.backend_id = Some(model_id.to_string());
                }
            }
            Slot::VideoCreate => {
                self.s.clip.model_override = Some(model_id.to_string());
                if !upscaler::animate::is_ltx_override(model_id) {
                    self.s.clip.model = Some(model_id.to_string());
                }
            }
            Slot::VideoEdit => {
                self.s.edit_video.model_override = Some(model_id.to_string());
                self.s.edit_video.backend_id = Some(model_id.to_string());
            }
            Slot::PromptRewriter => {
                self.s.rewrite_fast = model_id == "qwen3-4b-fast";
            }
            Slot::Tracker | Slot::Finishing => {}
        }
        self.save_settings();
    }

    /// Extracts the currently scrubbed video frame on a background thread and promotes it onto Stage.
    pub fn extract_current_frame(&mut self) {
        let Some(t) = self.target.as_ref().filter(|t| t.kind == TargetKind::Video) else { return };
        let Some(Ok(tools)) = self.tools.clone() else {
            self.problem = Some("FFmpeg isn't ready yet.".into());
            return;
        };
        let path = t.source.path.clone();
        let at = t.source.at;
        let scratch = job::scratch_dir(&self.config.work_dir);
        self.problem = None;
        self.spawn(move |tx| {
            let result = (|| -> anyhow::Result<PathBuf> {
                std::fs::create_dir_all(&scratch)?;
                let out = scratch.join(format!("frame-{}.png", library::new_key()));
                upscaler::video_edit::extract_frame(&tools, &path, at, &out)?;
                Ok(out)
            })();
            let _ = tx.send(Msg::FrameExtracted(at, result.map_err(|e| format!("{e:#}"))));
        });
    }

    /// Routes an [`IngestSource`] through universal ingest (`ingest::prepare`) on a background
    /// thread whenever conversion/tone-mapping/download is needed, keeping local SDR images zero-copy.
    pub fn ingest(&mut self, source: IngestSource, dest: IngestDest) {
        // Fast zero-copy path for local standard SDR images.
        if let IngestSource::File(ref path) = source
            && is_standard_sdr_image(path)
        {
            self.deliver_prepared(dest, PreparedMedia { path: path.clone(), origin_note: None, normalized: false });
            return;
        }
        // Fallback before FFmpeg finishes probing (e.g., startup or unit tests) for local videos.
        if let IngestSource::File(ref path) = source
            && !matches!(self.tools, Some(Ok(_)))
            && upscaler::media::is_media_file(path)
        {
            self.deliver_prepared(dest, PreparedMedia { path: path.clone(), origin_note: None, normalized: false });
            return;
        }

        let Some(Ok(tools)) = self.tools.clone() else {
            self.problem = Some("FFmpeg isn't ready yet.".into());
            return;
        };
        if let Some(prev) = self.ingesting.take() {
            prev.cancel.cancel();
        }
        let cancel = Cancel::default();
        let initial = match &source {
            IngestSource::Url(_) => "Fetching media from URL…",
            IngestSource::ClipboardImage { .. } => "Saving clipboard image…",
            IngestSource::File(p) => {
                if is_hdr_or_heif_image(p) {
                    "Converting image to sRGB…"
                } else {
                    "Inspecting media…"
                }
            }
        };
        self.ingesting = Some(Ingesting { cancel: cancel.clone(), stage: initial.into(), dest, since: Instant::now() });
        self.problem = None;
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let result = ingest::prepare(&tools, None, source, &cancel, &mut |stage| {
                let _ = tx.send(Msg::IngestProgress(stage));
                ctx.request_repaint();
            });
            let out = match result {
                Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
                r => Some(r.map_err(|e| format!("{e:#}"))),
            };
            let _ = tx.send(Msg::Ingested(dest, out));
        });
    }

    /// Reads the OS clipboard and routes any bitmap image, URL, or file path into `dest`.
    /// When `only_bitmap` is true (e.g. while a text box has focus), plain text/URLs are ignored
    /// so normal text paste keeps working.
    pub fn paste_clipboard(&mut self, dest: IngestDest, only_bitmap: bool) {
        match ingest::read_clipboard() {
            Ok(Some(src @ IngestSource::ClipboardImage { .. })) => self.ingest(src, dest),
            Ok(Some(src)) if !only_bitmap => self.ingest(src, dest),
            Ok(_) => {}
            Err(e) if !only_bitmap => self.problem = Some(format!("Could not read clipboard: {e:#}")),
            Err(_) => {}
        }
    }

    fn deliver_prepared(&mut self, dest: IngestDest, prepared: PreparedMedia) {
        if let Some(note) = prepared.origin_note {
            self.ingest_note = Some(IngestNote { text: note, until: Instant::now() + Duration::from_secs(6) });
        }
        match dest {
            IngestDest::Stage => {
                let kind = if is_picture(&prepared.path) { TargetKind::Image } else { TargetKind::Video };
                let preferred = match kind {
                    TargetKind::Image => {
                        if self.mode == Mode::Studio && self.intent == StudioIntent::Animate {
                            StudioIntent::Animate
                        } else {
                            StudioIntent::EditImage
                        }
                    }
                    TargetKind::Video => {
                        if self.mode == Mode::Studio && self.intent == StudioIntent::Extend {
                            StudioIntent::Extend
                        } else {
                            StudioIntent::EditVideo
                        }
                    }
                };
                self.work_on_with(prepared.path, kind, preferred);
            }
            IngestDest::Ref => {
                self.add_ref(prepared.path);
            }
            IngestDest::EndFrame => {
                self.s.animate.end_frame = Some(prepared.path);
            }
            IngestDest::FilmCast(idx) => {
                if let Some(f) = &mut self.room.open
                    && let Some(member) = f.cast.get_mut(idx)
                    && member.refs.len() < upscaler::studio::film::MAX_CAST_REFS
                    && !member.refs.contains(&prepared.path)
                {
                    member.refs.push(prepared.path);
                }
            }
        }
    }

    /// Opens a file picker to add video clips to the currently open film (`Ctrl+O` in Film Room).
    pub fn pick_film_clips(&mut self) {
        if self.room.open.is_none() {
            return;
        }
        if let Some(files) = rfd::FileDialog::new()
            .set_title("Add video clips to film")
            .add_filter("Videos", upscaler::media::VIDEO_EXTENSIONS)
            .add_filter("All files", &["*"])
            .pick_files()
        {
            self.drop_on_film(files);
        }
    }

    /// Pastes a video clip path or cast reference bitmap/image into the open film (`Ctrl+V` in Film Room).
    pub fn paste_in_film(&mut self, only_bitmap: bool) {
        let Some(film) = &self.room.open else { return };
        let has_cast = !film.cast.is_empty();
        match ingest::read_clipboard() {
            Ok(Some(src @ IngestSource::ClipboardImage { .. })) => {
                if has_cast {
                    self.ingest(src, IngestDest::FilmCast(0));
                } else {
                    self.problem = Some("Add a Cast & Locations entry first to paste a reference image.".into());
                }
            }
            Ok(Some(IngestSource::File(p))) if !only_bitmap => {
                if is_picture(&p) {
                    if has_cast {
                        self.ingest(IngestSource::File(p), IngestDest::FilmCast(0));
                    } else {
                        self.problem = Some("Add a Cast & Locations entry first to paste a reference image.".into());
                    }
                } else if upscaler::media::is_media_file(&p) {
                    self.drop_on_film(vec![p]);
                }
            }
            Ok(Some(src @ IngestSource::Url(_))) if !only_bitmap => {
                if has_cast {
                    self.ingest(src, IngestDest::FilmCast(0));
                }
            }
            Ok(_) => {}
            Err(e) if !only_bitmap => self.problem = Some(format!("Could not read clipboard: {e:#}")),
            Err(_) => {}
        }
    }
    /// Opens dropped or command-line files: first file becomes the Primary Target Stage;
    /// additional images join the `@1..@9` Reference Tray.
    pub fn open(&mut self, files: Vec<PathBuf>) {
        if self.mode == Mode::Film && self.room.open.is_some() {
            self.drop_on_film(files.into_iter().filter(|p| is_ingestable_file(p)).collect());
            return;
        }
        let mut files = files.into_iter().filter(|p| is_ingestable_file(p));
        let Some(first) = files.next() else { return };

        if self.mode == Mode::Studio && self.target.is_none() && self.intent == StudioIntent::Storyboard {
            if is_picture(&first) {
                self.storyboard_source = Some(first);
                self.s.storyboard.prepend_clip = None;
                self.problem = None;
                return;
            }
            // Dropped a video onto Storyboard -> promote to Video Stage in Extend intent.
            self.intent = StudioIntent::Extend;
        }

        self.ingest(IngestSource::File(first), IngestDest::Stage);
        for extra in files.filter(|p| is_picture(p)) {
            if is_standard_sdr_image(&extra) {
                self.add_ref(extra);
            } else {
                self.ingest(IngestSource::File(extra), IngestDest::Ref);
            }
        }
    }

    /// Loads `path` onto the Primary Target Stage, auto-switching intent by media kind.
    pub fn work_on(&mut self, path: PathBuf) {
        let kind = if is_picture(&path) { TargetKind::Image } else { TargetKind::Video };
        let intent = match kind {
            TargetKind::Image => {
                if self.intent == StudioIntent::Animate {
                    StudioIntent::Animate
                } else {
                    StudioIntent::EditImage
                }
            }
            TargetKind::Video => {
                if self.intent == StudioIntent::Extend {
                    StudioIntent::Extend
                } else {
                    StudioIntent::EditVideo
                }
            }
        };
        self.work_on_with(path, kind, intent);
    }

    /// Loads `path` onto the Primary Target Stage with an explicit `TargetKind` and `StudioIntent`.
    pub fn work_on_with(&mut self, path: PathBuf, kind: TargetKind, intent: StudioIntent) {
        // Keep Film Room shot binding when editing another take of the same shot's picture.
        let same_shot = |spot| self.works.iter().any(|w| w.file == path && w.film.as_ref() == Some(spot));
        if !self.room.for_shot.as_ref().is_some_and(|(spot, _)| kind == TargetKind::Image && same_shot(spot)) {
            self.room.for_shot = None;
        }
        self.mode = Mode::Studio;
        self.target = Some(StageTarget { kind, source: Source::new(path.clone()) });
        self.intent = intent;
        self.sync_intent_for_target();
        match kind {
            TargetKind::Video => {
                self.s.edit_video.start = 0.0;
                self.s.edit_video.mask = None;
                self.found = None;
                if self.intent == StudioIntent::Extend {
                    self.s.storyboard.prepend_clip = Some(path.clone());
                    if self.s.storyboard.shots.is_empty() {
                        self.s.storyboard.shots.push(Shot::default());
                    }
                }
            }
            TargetKind::Image => {
                self.s.edit.mask = None;
                self.s.edit.area = None;
            }
        }
        self.brush.on = false;
        self.view.marking = false;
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
        match self.mode {
            Mode::Studio => self.intent.is_clip(),
            Mode::Film => true,
            Mode::Gallery => false,
        }
    }

    /// Finish options normalized for the target media kind (strips `smooth` for pictures).
    pub fn active_finish(&self, is_clip: bool) -> Finish {
        self.finish.for_kind(is_clip)
    }

    /// One-click clip extension: loads `w` on Stage in `EXTEND` intent with 1 fresh shot.
    pub fn extend_work(&mut self, w: &Work) {
        self.mode = Mode::Studio;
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
        self.target = Some(StageTarget { kind: TargetKind::Video, source: Source::new(w.file.clone()) });
        self.intent = StudioIntent::Extend;
        self.s.storyboard.prepend_clip = Some(w.file.clone());
        self.s.storyboard.shots = vec![Shot { prompt: String::new(), length: upscaler::animate::Length::S3, end_frame: None }];
        self.s.storyboard.resolution = resolution;
        self.s.storyboard.quality = quality;
        self.s.storyboard.seed = seed;
        self.focus_shot_prompt = Some(0);
        self.brush.on = false;
        self.problem = None;
        self.set_stage(Stage::Work(w.id.clone()));
        self.probe(w.file.clone());
    }

    /// Whether the faster Qwen Turbo picture model is installed.
    pub fn has_turbo(&self) -> bool {
        self.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).is_some_and(Comfy::has_turbo)
    }

    /// Builds queued requests for the current Studio intent, once per take.
    pub fn requests(&self) -> Result<Vec<Request>, String> {
        if self.mode != Mode::Studio {
            return Err(String::new());
        }
        let mut source = self.source().map(|s| s.path.clone());
        let (task, is_clip) = match self.intent {
            StudioIntent::Image => {
                let mut c = self.s.picture.clone();
                if !self.refs.is_empty() {
                    c.refs = self.refs.clone();
                }
                (Task::Picture(c), false)
            }
            StudioIntent::Video => {
                let mut c = self.s.clip.clone();
                c.prompt = apply_camera_motion(&c.prompt, self.s.camera_motion.as_deref());
                (Task::Clip(c), true)
            }
            StudioIntent::Storyboard => {
                self.s.storyboard.validate().map_err(|e| format!("{e:#}"))?;
                let mut c = self.s.storyboard.clone();
                c.prepend_clip = None;
                source = self.storyboard_source.clone();
                (Task::Storyboard(c), true)
            }
            StudioIntent::EditImage => {
                let mut c = self.s.edit.clone();
                if !self.refs.is_empty() {
                    c.refs = self.refs.clone();
                }
                (Task::Edit(c), false)
            }
            StudioIntent::Animate => {
                let mut c = self.s.animate.clone();
                c.prompt = apply_camera_motion(&c.prompt, self.s.camera_motion.as_deref());
                (Task::Animate(c), true)
            }
            StudioIntent::EditVideo => {
                let mut c = self.s.edit_video.clone();
                if c.ref_image.is_none() && !self.refs.is_empty() {
                    c.ref_image = self.refs.first().cloned();
                }
                (Task::EditVideo(c), true)
            }
            StudioIntent::Extend => {
                let mut c = self.s.storyboard.clone();
                if c.prepend_clip.is_none() {
                    c.prepend_clip = source.clone();
                }
                c.validate().map_err(|e| format!("{e:#}"))?;
                source = None;
                (Task::Storyboard(c), true)
            }
        };
        let needs_source = matches!(self.intent, StudioIntent::EditImage | StudioIntent::Animate | StudioIntent::EditVideo);
        if needs_source && source.is_none() {
            return Err(if self.intent == StudioIntent::EditVideo { "Open a video first." } else { "Open a picture first." }.into());
        }
        let filling = matches!(&task, Task::Edit(c) if c.area.is_some());
        if !matches!(&task, Task::Storyboard(_)) && task.prompt().trim().is_empty() && !filling {
            return Err("Say what you want first.".into());
        }
        let group = (self.takes > 1).then(library::new_key);
        let seed = task.seed().unwrap_or(0);
        let finish = self.active_finish(is_clip);
        let film = self.room.for_shot.as_ref().filter(|_| self.intent == StudioIntent::EditImage).map(|(spot, _)| spot.clone());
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
            match self.intent {
                StudioIntent::Image => self.s.picture.seed = self.s.picture.seed.wrapping_add(n),
                StudioIntent::Video => self.s.clip.seed = self.s.clip.seed.wrapping_add(n),
                StudioIntent::Storyboard | StudioIntent::Extend => self.s.storyboard.seed = self.s.storyboard.seed.wrapping_add(n),
                StudioIntent::EditImage => self.s.edit.seed = self.s.edit.seed.wrapping_add(n),
                StudioIntent::Animate => self.s.animate.seed = self.s.animate.seed.wrapping_add(n),
                StudioIntent::EditVideo => self.s.edit_video.seed = self.s.edit_video.seed.wrapping_add(n),
            }
        }
        self.brush.on = false;
        self.save_settings();
        self.add(requests, mask);
    }

    /// Checks requests and enqueues them. Any painted `mask` is saved first.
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
        let persisted_mode = self.s.last_mode.as_deref().and_then(Mode::from_key).unwrap_or(Mode::Studio);
        if self.mode != persisted_mode {
            self.s.last_mode = Some(self.mode.as_key().to_string());
        }
        let s = self.s.clone();
        if let Some(path) = &self.settings_path
            && let Err(e) = upscaler::studio::store::Store::at(path.clone()).change(|now: &mut Settings| *now = s.clone())
        {
            self.problem = Some(format!("{e:#}"));
            return;
        }
        self.last_saved_settings = s;
        self.settings_dirty_since = None;
    }

    /// Crash-safe debounced draft auto-save: flushes `self.s` 1.5 s after the first detected edit.
    pub fn poll_settings_autosave(&mut self, now: Instant) {
        self.s.finish = self.finish;
        if self.s == self.last_saved_settings {
            self.settings_dirty_since = None;
            return;
        }
        let since = *self.settings_dirty_since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= SETTINGS_AUTOSAVE_DELAY {
            self.save_settings();
        } else {
            self.ctx.request_repaint_after(SETTINGS_AUTOSAVE_DELAY.saturating_sub(elapsed));
        }
    }

    pub fn save_queue(&mut self) {
        if !use_disk_stores() {
            return;
        }
        if let Err(e) = self.queue.save() {
            self.problem = Some(format!("The queue couldn't be saved: {e:#}"));
        }
    }

    /// Starts the next queued job if idle.
    fn go_on(&mut self) {
        if self.paused || self.running.is_some() || self.writing.is_some() || self.following.is_some() || self.models.is_none() {
            return;
        }
        let (Some(Ok(tools)), Some(gallery)) = (self.tools.clone(), self.gallery.clone()) else { return };
        let Some(job) = self.queue.start_next() else { return };
        self.queue_rail_open = true;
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

    /// Active prompt field that supports `WRITE IT OUT`.
    pub fn field(&self) -> Option<Field> {
        if self.mode != Mode::Studio {
            return None;
        }
        match self.intent {
            StudioIntent::Image => Some(Field::Image),
            StudioIntent::EditImage => Some(Field::Edit),
            StudioIntent::Video => Some(Field::Clip),
            StudioIntent::Animate => Some(Field::Animate),
            StudioIntent::Storyboard | StudioIntent::Extend => Some(Field::StoryboardFirst),
            StudioIntent::EditVideo => None,
        }
    }

    pub fn text(&mut self, field: Field) -> &mut String {
        match field {
            Field::Image => &mut self.s.picture.prompt,
            Field::Edit => &mut self.s.edit.prompt,
            Field::Clip => &mut self.s.clip.prompt,
            Field::Animate => &mut self.s.animate.prompt,
            Field::StoryboardFirst => {
                if self.s.storyboard.shots.is_empty() {
                    self.s.storyboard.shots.push(Shot::default());
                }
                &mut self.s.storyboard.shots[0].prompt
            }
        }
    }

    /// Expands the active prompt using the selected rewriter tier (`FAST` or `DEEP`).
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
        let (Some(Ok(tools)), Some(gallery), Some(comfy)) = (self.tools.clone(), self.gallery.clone(), self.models.as_ref().map(|m| m.comfy.clone())) else {
            return;
        };
        let tier = match comfy.as_ref() {
            Ok(c) => {
                let wanted = if self.s.rewrite_fast { Tier::Fast } else { Tier::Deep };
                if upscaler::rewrite::available_tier(c, wanted) {
                    wanted
                } else if let Some(fallback) = upscaler::rewrite::available_tiers(c).into_iter().next() {
                    fallback
                } else {
                    wanted
                }
            }
            Err(_) => if self.s.rewrite_fast { Tier::Fast } else { Tier::Deep },
        };
        let original_prompt = self.text(field).clone();
        self.problem = None;
        let cancel = Cancel::default();
        self.writing = Some(Writing { cancel: cancel.clone(), stage: "Starting".into(), since: Instant::now(), prompt: original_prompt, field });
        let (scratch, folder, adult) = (job::scratch_dir(&self.config.work_dir), self.s.folder(), self.s.adult);
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let s = Studio { tools: &tools, comfy: comfy.as_ref().map_err(String::as_str), scratch: &scratch, gallery: &gallery, folder: &folder, adult };
            let result = studio::write_out_tier(&s, &request, tier, &cancel, &mut |p| {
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

    /// Snapshot of the painted video mask and window to track.
    pub fn place(&self) -> Option<Place> {
        let c = &self.s.edit_video;
        let video = self.target.as_ref().filter(|t| t.kind == TargetKind::Video).map(|t| &t.source);
        let painted = video.and_then(|s| s.mask.as_ref()).map(|p| &p.mask).filter(|m| !m.is_empty()).map(|m| m.amount.clone()).unwrap_or_default();
        (c.follow && (!painted.is_empty() || c.mask.is_some())).then(|| Place { start: c.start, duration: c.duration, mask: c.mask.clone().filter(|_| painted.is_empty()), painted })
    }

    /// Tracked mask matching the current painted region and window.
    pub fn found_now(&mut self) -> Option<&mut Found> {
        let now = self.place()?;
        self.found.as_mut().filter(|f| f.of == now)
    }

    /// Runs SAM 3.1 mask tracking across the selected video edit window.
    pub fn follow(&mut self) {
        if self.writing.is_some() || self.following.is_some() || self.running.is_some() {
            return;
        }
        let video = self.target.as_ref().filter(|t| t.kind == TargetKind::Video).map(|t| &t.source);
        let (Some(of), Some(source)) = (self.place(), video.map(|s| s.path.clone())) else { return };
        let (Some(Ok(tools)), Some(gallery), Some(models)) = (self.tools.clone(), self.gallery.clone(), &self.models) else { return };
        self.problem = None;
        self.found = None;
        self.brush.on = false;
        let cancel = Cancel::default();
        self.following = Some(Following { cancel: cancel.clone(), stage: "Starting".into(), since: Instant::now(), of });
        let mask = video.and_then(|s| s.mask.as_ref()).map(|p| p.mask.clone()).filter(|m| !m.is_empty());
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
                    if let Some(p) = self.target.as_ref().filter(|t| t.source.media.is_none()).map(|t| t.source.path.clone()) {
                        self.probe(p);
                    }
                    self.refresh_registry();
                }
                Msg::Models(m) => {
                    self.models = Some(*m);
                    self.refresh_registry();
                }
                Msg::Opened(path, media) => {
                    if let Some(t) = self.target.as_mut().filter(|t| t.source.path == path) {
                        match &media {
                            Ok(m) => t.source.media = Some(Arc::new((**m).clone())),
                            Err(e) => t.source.error = Some(e.clone()),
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
                    let added = !requests.is_empty();
                    for r in requests {
                        // Asked for again, so that it failed before is no longer news.
                        let same = |o: &Request| o.film.is_some() && o.film == r.film && o.task.makes_clip() == r.task.makes_clip();
                        self.queue.jobs.retain(|j| !(matches!(j.state, State::Failed(_)) && same(&j.request)));
                        self.queue.add(r);
                    }
                    if added {
                        self.queue_rail_open = true;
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
                        // The request may have been edited meanwhile.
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
                Msg::IngestProgress(stage) => {
                    if let Some(ing) = self.ingesting.as_mut().filter(|i| !i.cancel.is_cancelled()) {
                        ing.stage = stage;
                    }
                }
                Msg::Ingested(dest, result) => {
                    self.ingesting = None;
                    match result {
                        Some(Ok(prepared)) => self.deliver_prepared(dest, prepared),
                        Some(Err(why)) => self.problem = Some(why),
                        None => {}
                    }
                }
                Msg::FrameExtracted(at, result) => match result {
                    Ok(path) => {
                        self.deliver_prepared(
                            IngestDest::Stage,
                            PreparedMedia { path, origin_note: Some(format!("Extracted frame at {}", upscaler::units::duration(at))), normalized: true },
                        );
                    }
                    Err(why) => self.problem = Some(why),
                },
                Msg::LocalScanned(scan) => {
                    self.models_drawer.scanning = false;
                    self.models_drawer.local_scan = Some(*scan);
                    self.refresh_registry();
                }
                Msg::ModelDownloadProgress(p) => {
                    if let Some(dl) = self.models_drawer.downloading.as_mut() {
                        dl.progress = p;
                    }
                }
                Msg::ModelDownloadDone(result) => {
                    let prev = self.models_drawer.downloading.take();
                    match result {
                        Some(Ok(path)) => {
                            let label = prev.map_or_else(|| name_of(&path), |d| d.label);
                            self.models_drawer.note = Some(format!("Installed {label}."));
                            self.models_drawer.error = None;
                            self.find_programs();
                        }
                        Some(Err(why)) => {
                            self.models_drawer.error = Some(why);
                        }
                        None => {
                            self.models_drawer.note = Some("Download cancelled.".into());
                        }
                    }
                }
                Msg::GpuMemoryFreed => {
                    let msg = "Released cached GPU models.".to_string();
                    self.models_drawer.note = Some(msg.clone());
                    self.settings_note = Some(msg.clone());
                    self.ingest_note = Some(IngestNote { text: msg, until: Instant::now() + Duration::from_secs(4) });
                }
                Msg::Deleted(ids, result) => {
                    if let Err(why) = result {
                        self.problem = Some(why);
                    }
                    self.read_gallery();
                    if self.picked.as_ref().is_some_and(|id| ids.contains(id)) {
                        self.picked = None;
                    }
                    if self.lightbox.as_ref().is_some_and(|id| ids.contains(id)) {
                        self.lightbox = None;
                    }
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
                // Auto-splice back into the full video when requested on a video edit.
                if self.splice_back
                    && matches!(work.task, Task::EditVideo(_))
                    && let (Some((start, duration)), Some(source)) = (work.span, work.source.as_ref())
                    && source.is_file()
                {
                    let req = Request {
                        task: Task::Splice { clip: work.file.clone(), start, duration, mask: work.changed_in().map(Into::into) },
                        source: Some(source.clone()),
                        group: None,
                        finish: Default::default(),
                        film: None,
                    };
                    self.add(vec![req], None);
                }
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

    /// Displays what was just made unless the user is actively painting on Stage.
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

    pub fn update_work(&mut self, id: &str, mut f: impl FnMut(&mut Work)) {
        if let Some(slot) = self.works.iter_mut().find(|w| w.id == id) {
            let mut copy = (**slot).clone();
            f(&mut copy);
            *slot = Arc::new(copy);
            self.works_version = self.works_version.wrapping_add(1);
        }
        if let Some(Err(e)) = self.gallery.as_ref().map(|g| g.update(id, &mut f)) {
            self.problem = Some(format!("{e:#}"));
        }
        self.read_gallery();
    }

    /// Opens a result in Officina (existing window or new launch), falling back to legacy `upscaler-gui.exe`.
    pub fn send_to_officina(&mut self, file: &Path) {
        let program = std::env::current_exe().map(|p| officina_exe_for(&p)).unwrap_or_default();
        let sent = upscaler::prefs::data_dir().ok_or_else(|| anyhow::anyhow!("There is no settings folder.")).and_then(|d| handover::open_in(&d, &program, &[file.to_path_buf()]));
        if let Err(e) = sent {
            self.problem = Some(format!("Officina didn't open: {e:#}"));
        }
    }

    /// Moves files to the Recycle Bin in one batch call and removes works from the gallery.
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

    /// Restores a work's settings onto the Studio workspace so it can be iterated on.
    pub fn use_settings(&mut self, w: &Work) {
        let source = w.source.clone().filter(|p| p.is_file());
        self.mode = Mode::Studio;
        self.finish = w.finishing();
        match &w.task {
            Task::Picture(c) => {
                self.target = None;
                self.intent = StudioIntent::Image;
                self.s.picture = c.clone();
                self.refs = c.refs.clone();
                self.set_stage(Stage::Source);
            }
            Task::Clip(c) => {
                self.target = None;
                self.intent = StudioIntent::Video;
                self.s.clip = c.clone();
                self.set_stage(Stage::Source);
            }
            Task::Storyboard(c) => {
                self.s.storyboard = c.clone();
                if self.s.storyboard.shots.is_empty() {
                    self.s.storyboard.shots.push(Shot::default());
                }
                if let Some(clip) = c.prepend_clip.clone().filter(|p| p.is_file()) {
                    self.storyboard_source = None;
                    self.work_on_with(clip, TargetKind::Video, StudioIntent::Extend);
                } else {
                    self.target = None;
                    self.intent = StudioIntent::Storyboard;
                    self.storyboard_source = source;
                    self.set_stage(Stage::Source);
                }
            }
            Task::Edit(c) => {
                if let Some(p) = source {
                    self.work_on_with(p, TargetKind::Image, StudioIntent::EditImage);
                } else {
                    self.target = None;
                    self.intent = StudioIntent::Image;
                    self.set_stage(Stage::Source);
                }
                self.s.edit = c.clone();
                self.refs = c.refs.clone();
            }
            Task::Animate(c) => {
                if let Some(p) = source {
                    self.work_on_with(p, TargetKind::Image, StudioIntent::Animate);
                } else {
                    self.target = None;
                    self.intent = StudioIntent::Video;
                    self.set_stage(Stage::Source);
                }
                self.s.animate = c.clone();
            }
            Task::EditVideo(c) => {
                if let Some(p) = source {
                    self.work_on_with(p, TargetKind::Video, StudioIntent::EditVideo);
                } else {
                    self.target = None;
                    self.intent = StudioIntent::Video;
                    self.set_stage(Stage::Source);
                }
                self.s.edit_video = c.clone();
            }
            Task::Frame { .. } | Task::Splice { .. } | Task::Film(_) => {}
        }
    }

    /// Runs the same request again with the next unused seed.
    pub fn another_take(&mut self, w: &Work) {
        let mut task = w.task.clone();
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

    /// Requests a texture on demand, returning `None` until loaded.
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

    /// Advances looping playback of a short clip texture.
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
            let Some(want) = self.looks.waiting.pop() else { return };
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
            let known_media = self.target.as_ref().map(|t| &t.source).filter(|s| s.path == *want_path).and_then(|s| s.media.clone());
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

    /// Handover polling, gallery refresh, and idle ComfyUI shutdown.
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

pub fn is_standard_sdr_image(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| upscaler::media::IMAGE_EXTENSIONS.iter().any(|i| i.eq_ignore_ascii_case(e)))
}

pub fn is_hdr_or_heif_image(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| ["heic", "heif", "jxr", "wdp", "hdp"].iter().any(|i| i.eq_ignore_ascii_case(e)))
}

pub fn is_picture(p: &Path) -> bool {
    is_standard_sdr_image(p) || is_hdr_or_heif_image(p)
}

pub fn is_ingestable_file(p: &Path) -> bool {
    is_picture(p) || upscaler::media::is_media_file(p)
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
    /// Background polling and queue progression (runs even when minimized).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive();
        self.sync_window_title(ctx);
        self.poll_settings_autosave(Instant::now());
        self.look_around();
        self.go_on();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.sync_window_and_mode_settings(ui.ctx());
        if ui.ctx().input(|i| i.viewport().close_requested()) && self.is_busy_working() && !self.confirm_exit {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.models_drawer.open = false;
            self.ask = Some(Ask::CloseWhileWorking);
        }

        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            self.open(dropped);
        }
        if self.ingest_note.as_ref().is_some_and(|n| Instant::now() >= n.until) {
            self.ingest_note = None;
        }

        if self.ask.is_none() && !self.models_drawer.open {
            let text_focused = ui.ctx().memory(|m| m.focused().is_some());
            let wants_kbd = ui.ctx().egui_wants_keyboard_input();
            let (
                room_studio,
                room_film,
                room_gallery,
                open,
                run,
                paste,
                copy,
                back,
                brush_undo,
                brush_redo,
                brush_shrink,
                brush_grow,
                brush_toggle,
                fav_toggle,
                step_prev,
                step_next,
                del_work,
            ) = ui.ctx().input(|i| {
                let hit = |want: egui::Key, cmd: bool, shift: bool, allow_repeat: bool| {
                    i.events.iter().any(|e| match e {
                        egui::Event::Key { key, pressed: true, repeat, modifiers, .. }
                            if *key == want && (allow_repeat || !*repeat) =>
                        {
                            let eff = *modifiers | i.modifiers;
                            let has_cmd = eff.command || eff.ctrl;
                            has_cmd == cmd && !eff.alt && eff.shift == shift
                        }
                        _ => false,
                    })
                };
                (
                    hit(egui::Key::Num1, true, false, false),
                    hit(egui::Key::Num2, true, false, false),
                    hit(egui::Key::Num3, true, false, false),
                    hit(egui::Key::O, true, false, false),
                    hit(egui::Key::Enter, true, false, false) || hit(egui::Key::Enter, true, true, false),
                    hit(egui::Key::V, true, false, false),
                    i.events.iter().any(|e| matches!(e, egui::Event::Copy)) || hit(egui::Key::C, true, false, false),
                    hit(egui::Key::Escape, false, false, false),
                    hit(egui::Key::Z, true, false, true),
                    hit(egui::Key::Y, true, false, true) || hit(egui::Key::Z, true, true, true),
                    hit(egui::Key::OpenBracket, false, false, true),
                    hit(egui::Key::CloseBracket, false, false, true),
                    hit(egui::Key::B, false, false, false),
                    hit(egui::Key::F, false, false, false),
                    hit(egui::Key::ArrowLeft, false, false, true),
                    hit(egui::Key::ArrowRight, false, false, true),
                    hit(egui::Key::Delete, false, false, false),
                )
            });

            if room_studio {
                self.switch_mode(Mode::Studio);
            } else if room_film {
                self.switch_mode(Mode::Film);
            } else if room_gallery {
                self.switch_mode(Mode::Gallery);
            }

            if open {
                if self.mode == Mode::Film {
                    self.pick_film_clips();
                } else {
                    panels::pick_source(self);
                }
            }
            if paste {
                if self.mode == Mode::Film {
                    self.paste_in_film(text_focused);
                } else {
                    self.paste_clipboard(IngestDest::Stage, text_focused);
                }
            }
            if copy && !text_focused && !wants_kbd {
                self.copy_stage_image();
            }
            if run && self.mode == Mode::Studio {
                self.run_panel();
            }

            if !text_focused {
                if back && !self.view.marking {
                    if self.lightbox.is_some() {
                        self.lightbox = None;
                    } else if self.url_input_open {
                        self.url_input_open = false;
                    } else if self.brush.on {
                        self.brush.on = false;
                    } else {
                        self.set_stage(Stage::Source);
                    }
                } else if self.brush.on {
                    if brush_undo {
                        self.brush_undo();
                    } else if brush_redo {
                        self.brush_redo();
                    } else if brush_shrink {
                        self.adjust_brush_radius(false);
                    } else if brush_grow {
                        self.adjust_brush_radius(true);
                    } else if brush_toggle {
                        self.toggle_brush();
                    }
                } else if brush_toggle {
                    self.toggle_brush();
                } else if fav_toggle {
                    self.toggle_active_favourite();
                } else if step_prev {
                    self.step_visible_work(false);
                } else if step_next {
                    self.step_visible_work(true);
                } else if del_work {
                    self.ask_delete_active_work();
                }
            }
        }

        panels::header(ui, self);
        self.news.show(ui);
        panels::ingest_bar(ui, self);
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
            works::lightbox(ui, self);
        } else if self.mode == Mode::Film {
            film::show(ui, self);
        } else {
            panels::readiness_strip(ui, self);
            panels::right(ui, self);
            works::strip(ui, self);
            canvas::ref_tray(ui, self);
            canvas::show(ui, self);
        }
        models_drawer::show(ui, self);
        panels::modals(ui, self);
        upscaler::ui::drop_overlay(ui, "Drop image, video, HEIC/JXR, or URL");
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let cancel = self.running.as_ref().map(|(_, c, _)| c).or(self.writing.as_ref().map(|w| &w.cancel)).or(self.following.as_ref().map(|f| &f.cancel)).cloned();
        if let Some(ing) = &self.ingesting {
            ing.cancel.cancel();
        }
        self.models_drawer.cancel_download();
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

/// Formatted target dimensions for a text-to-image choice.
pub fn picture_size(s: &create::PictureChoices) -> String {
    let (w, h) = s.shape.picture_size(s.side);
    format!("{w}×{h}")
}
