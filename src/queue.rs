//! Headless ingestion, download and upscaling queue shared by the companion server,
//! `officina serve`, and `officina-daemon`.
//!
//! Keeps at most [`MAX_DOWNLOADS`] web downloads in flight concurrently and runs at most one
//! GPU upscale job at a time (two concurrent NVENC/ONNX jobs contend on VRAM and finish slower
//! than running sequentially). When idle, zero background polling threads or GPU sessions are
//! held, so the daemon uses negligible CPU and zero VRAM.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::estimate::{self, Estimate};
use crate::fetch::{self, SignIn};
use crate::gpu::{self, Gpu};
use crate::job::{self, Cancel, Cancelled, Progress, Settings};
use crate::media::{Kind, Media};
use crate::library::{self, Origin};
use crate::options::{self, Choices, Method, Offer, Saved, Wish};
use crate::picture;
use crate::prefs::Prefs;
use crate::preset;
use crate::preview;
use crate::tools::Tools;

/// Concurrent web downloads allowed at once (matches the window app).
pub const MAX_DOWNLOADS: usize = 2;

/// What to do with an ingested web link or uploaded photo/video once it lands on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum IngestMode {
    /// Save the downloaded/uploaded file into the download folder and stop (no upscaling).
    DownloadOnly,
    /// Download/save, probe and add to the queue as Ready (wait for Start).
    #[default]
    Queue,
    /// Download/save, probe and immediately upscale with the recommended/preferred settings.
    Upscale,
}

impl IngestMode {
    pub fn as_str(self) -> &'static str {
        match self {
            IngestMode::DownloadOnly => "download_only",
            IngestMode::Queue => "queue",
            IngestMode::Upscale => "upscale",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "download_only" | "download-only" | "download" => Some(IngestMode::DownloadOnly),
            "queue" => Some(IngestMode::Queue),
            "upscale" | "auto_upscale" | "auto-upscale" => Some(IngestMode::Upscale),
            _ => None,
        }
    }
}

/// Wire-friendly status name for REST and SSE clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    DownloadWaiting,
    Downloading,
    DownloadFailed,
    Analysing,
    Unusable,
    Ready,
    Queued,
    Working,
    Done,
    Failed,
}

/// Read-only snapshot of one queue item, serialized over HTTP/SSE.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemSnapshot {
    pub id: u64,
    pub name: String,
    pub kind: Option<Kind>,
    pub link: Option<String>,
    pub mode: IngestMode,
    pub state: ItemState,
    pub stage: String,
    pub fraction: Option<f32>,
    pub fps: Option<f32>,
    pub speed: Option<f32>,
    pub eta_secs: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub out_width: Option<u32>,
    pub out_height: Option<u32>,
    pub file_bytes: Option<u64>,
    pub out_bytes: Option<u64>,
    pub est_bytes: Option<u64>,
    pub est_secs: Option<u64>,
    pub summary: String,
    pub error: Option<String>,
    pub has_thumbnail: bool,
    pub has_output: bool,
    pub output_name: Option<String>,
    pub created_unix_ms: u64,
    /// For an item a phone sent: its lasting name, and the phone's public one.
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    /// The file on this PC. Not told to anyone over the network.
    #[serde(skip)]
    pub path: Option<PathBuf>,
}

impl ItemState {
    /// Being worked on, or about to be without anyone doing anything.
    pub fn is_busy(self) -> bool {
        matches!(self, Self::DownloadWaiting | Self::Downloading | Self::Analysing | Self::Queued | Self::Working)
    }
}

impl ItemSnapshot {
    /// An item of which nothing is known yet.
    pub fn placeholder(id: u64, name: String, mode: IngestMode) -> Self {
        Self {
            id,
            name,
            kind: None,
            link: None,
            mode,
            state: ItemState::DownloadWaiting,
            stage: "Queued".into(),
            fraction: None,
            fps: None,
            speed: None,
            eta_secs: None,
            width: None,
            height: None,
            out_width: None,
            out_height: None,
            file_bytes: None,
            out_bytes: None,
            est_bytes: None,
            est_secs: None,
            summary: String::new(),
            error: None,
            has_thumbnail: false,
            has_output: false,
            output_name: None,
            created_unix_ms: 0,
            key: None,
            phone: None,
            path: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.state.is_busy()
    }
}

/// Events broadcast to SSE subscribers and UI listeners.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QueueEvent {
    Snapshot { items: Vec<ItemSnapshot> },
    Updated { item: Box<ItemSnapshot> },
    Removed { id: u64 },
    /// Something waits for the phone with this tag (see `outbox`).
    Outbox { phone: String },
}

/// Optional millisecond video trim bounds attached to a queued upload or link
/// (e.g. from `X-Trim-Start-Ms` / `X-Trim-End-Ms` HTTP headers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IngestTrim {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_end_ms: Option<u64>,
}

impl IngestTrim {
    pub fn is_none(&self) -> bool {
        self.trim_start_ms.is_none() && self.trim_end_ms.is_none()
    }

    /// Parses optional `X-Trim-Start-Ms` / `X-Trim-End-Ms` header values (non-numeric values ignored).
    pub fn from_headers(start_ms: Option<&str>, end_ms: Option<&str>) -> Self {
        Self {
            trim_start_ms: start_ms.and_then(|s| s.trim().parse::<u64>().ok()),
            trim_end_ms: end_ms.and_then(|s| s.trim().parse::<u64>().ok()),
        }
    }

    /// Applies valid millisecond trim bounds to `choices` (`ms as f64 / 1000.0`), ignoring invalid
    /// ranges where `end <= start`.
    pub fn apply_to(self, choices: &mut Choices) {
        apply_trim_ms(choices, self.trim_start_ms, self.trim_end_ms);
    }
}

/// Applies optional `trim_start_ms` / `trim_end_ms` to [`Choices`] (`ms as f64 / 1000.0`),
/// ignoring invalid ranges where `end <= start` (with implicit `start = 0` when only `end` is set).
pub fn apply_trim_ms(choices: &mut Choices, trim_start_ms: Option<u64>, trim_end_ms: Option<u64>) {
    match (trim_start_ms, trim_end_ms) {
        (None, None) => {}
        (Some(start_ms), None) => {
            choices.trim_start = Some(start_ms as f64 / 1000.0);
        }
        (None, Some(end_ms)) => {
            if end_ms > 0 {
                choices.trim_end = Some(end_ms as f64 / 1000.0);
            }
        }
        (Some(start_ms), Some(end_ms)) => {
            if end_ms > start_ms {
                choices.trim_start = Some(start_ms as f64 / 1000.0);
                choices.trim_end = Some(end_ms as f64 / 1000.0);
            }
        }
    }
}

/// Shared interface between the HTTP companion server and either the headless [`Queue`] or
/// the live `officina-gui` window.
pub trait CompanionBackend: Send + Sync {
    fn health(&self) -> HealthSnapshot;
    fn link_info(&self, url: &str) -> Result<fetch::LinkInfo>;
    fn items(&self) -> Vec<ItemSnapshot>;
    /// `from` is the phone that sent it, if it said so, and `wish` how it wants it.
    fn ingest_link(&self, url: String, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot>;
    fn ingest_file(&self, path: PathBuf, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot>;
    /// Like [`Self::ingest_link`], with optional millisecond trim points (`X-Trim-Start-Ms` / `X-Trim-End-Ms`).
    fn ingest_link_trimmed(&self, url: String, mode: IngestMode, wish: Wish, trim: IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
        let _ = trim;
        self.ingest_link(url, mode, wish, from)
    }
    /// Like [`Self::ingest_file`], with optional millisecond trim points (`X-Trim-Start-Ms` / `X-Trim-End-Ms`).
    fn ingest_file_trimmed(&self, path: PathBuf, mode: IngestMode, wish: Wish, trim: IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
        let _ = trim;
        self.ingest_file(path, mode, wish, from)
    }
    /// Upscales a file from the watched folder into `out_dir`.
    fn ingest_watched(&self, path: PathBuf, out_dir: PathBuf, wish: Wish) -> Result<()>;
    /// The videos of a playlist or channel, at most `max`.
    fn playlist(&self, url: &str, max: usize) -> Result<fetch::Playlist>;
    /// Whether this link is a page with pictures, which [`Self::playlist`] can list.
    fn is_gallery(&self, url: &str) -> bool {
        self.tools().is_some_and(|t| crate::gallery_page::is_one(&t, url))
    }
    fn start_item(&self, id: u64) -> Result<ItemSnapshot>;
    fn start_all(&self) -> usize;
    fn cancel_item(&self, id: u64) -> Result<()>;
    fn retry_item(&self, id: u64) -> Result<()>;
    fn remove_item(&self, id: u64) -> Result<()>;
    fn thumbnail_png(&self, id: u64) -> Option<Vec<u8>>;
    fn output_file(&self, id: u64) -> Option<PathBuf>;
    fn update_ytdlp(&self) -> Result<String>;
    fn subscribe(&self) -> Receiver<QueueEvent>;
    /// Subscribes by delivering events directly into `tx`, avoiding extra forwarding threads.
    fn subscribe_into(&self, tx: Sender<QueueEvent>) {
        let rx = self.subscribe();
        let _ = std::thread::Builder::new().name("upscaler-sse-fwd".into()).spawn(move || {
            while let Ok(ev) = rx.recv() {
                if tx.send(ev).is_err() {
                    break;
                }
            }
        });
    }
    fn download_dir(&self) -> PathBuf;
    /// For making small copies; none while the program is still starting.
    fn tools(&self) -> Option<Tools>;
    /// Where the phones' finished items are listed.
    fn library(&self) -> Option<library::Library> {
        library::Library::open()
    }
    /// What is on its way to the phones.
    fn outbox(&self) -> Option<crate::outbox::Outbox> {
        crate::outbox::Outbox::open()
    }
    /// Where the phones' pictures are kept, if this program keeps them.
    fn backup(&self) -> Option<crate::backup::Backup> {
        None
    }
    /// The followed channels.
    fn follows(&self) -> Option<crate::follow::Follows> {
        crate::follow::Follows::open()
    }
    /// Where self-check reports from the phone are kept.
    fn report_dir(&self) -> Option<PathBuf> {
        crate::report::dir()
    }
    /// A self-check report from the phone has been saved.
    fn phone_report(&self, _report: crate::report::PhoneReport) {}
    /// Makes a picture a phone asked for, and says where it is.
    fn make_picture(&self, request: &crate::studio::Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf>;
    /// Why [`Self::make_picture`] can't work on this PC, if so.
    fn why_no_pictures(&self) -> Option<String>;
    /// Why a specific Cubiculum task can't run on this PC, if so.
    fn why_not_for_task(&self, _task: &crate::studio::Task) -> Option<String> {
        self.why_no_pictures()
    }
    /// Where the pictures still to be made are kept.
    fn makes_file(&self) -> Option<PathBuf> {
        crate::make::store_path()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub app: String,
    pub host_name: String,
    pub gpu: String,
    pub has_nvenc: bool,
    pub ai_engine: Option<String>,
    pub ytdlp_ready: bool,
    pub deno_ready: bool,
    pub comfy_ready: bool,
    pub free_download_bytes: Option<u64>,
    pub active_downloads: usize,
    pub active_upscale: bool,
    pub queued_count: usize,
    pub default_mode: IngestMode,
}

struct Entry {
    id: u64,
    path: PathBuf,
    link: Option<String>,
    mode: IngestMode,
    state: ItemState,
    progress: Progress,
    cancel: Option<Cancel>,
    offer: Option<Offer>,
    video_choices: Option<Choices>,
    pic_offer: Option<picture::Offer>,
    pic_choices: Option<picture::Choices>,
    output: PathBuf,
    estimate: Option<Estimate>,
    out_bytes: Option<u64>,
    error: Option<String>,
    thumb_png: Option<Vec<u8>>,
    created_unix_ms: u64,
    /// Upscale it once it has been read: asked for with the mode, or started since.
    start: bool,
    wish: Wish,
    trim_start_ms: Option<u64>,
    trim_end_ms: Option<u64>,
    from: Option<Origin>,
    /// Its phone's library has it.
    recorded: bool,
    /// From the watched folder: where the result goes. `chores.rs` brings it again after a
    /// restart, so it isn't kept on disk here.
    out_dir: Option<PathBuf>,
}

/// An unfinished item as it is kept on disk. The phone deletes its own copy once the PC has
/// accepted an item, so this is the only one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SavedEntry {
    link: Option<String>,
    path: Option<PathBuf>,
    mode: IngestMode,
    start: bool,
    /// Why its download failed. It then waits for Retry, as before.
    download_error: Option<String>,
    created_unix_ms: u64,
    #[serde(skip_serializing_if = "Wish::is_none")]
    wish: Wish,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trim_start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trim_end_ms: Option<u64>,
    from: Option<Origin>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SavedEntries {
    items: Vec<SavedEntry>,
}

/// The file the unfinished items are kept in, locked for this process.
struct Store {
    path: PathBuf,
    saved: SavedEntries,
    _lock: File,
}

impl Store {
    fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let lock_path = path.with_extension("lock");
        let lock = File::options().create(true).truncate(false).write(true).open(&lock_path).with_context(|| format!("opening {}", lock_path.display()))?;
        if lock.try_lock().is_err() {
            bail!("another Officina server is using {}", path.display());
        }
        let saved = match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str(&text) {
                Ok(s) => s,
                Err(e) => {
                    // Kept for a look by hand: it may be the only record of some links.
                    let aside = path.with_extension("unreadable.toml");
                    let _ = std::fs::rename(path, &aside);
                    tracing::warn!("{}: {e}; moved to {}", path.display(), aside.display());
                    SavedEntries::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SavedEntries::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self { path: path.to_path_buf(), saved, _lock: lock })
    }

    /// Written beside the file and renamed, so a crash leaves the old list or the new one.
    fn save(&mut self, now: SavedEntries) {
        if now == self.saved {
            return;
        }
        let done = toml::to_string_pretty(&now).map_err(std::io::Error::other).and_then(|text| crate::prefs::atomic_write(&self.path, text));
        match done {
            Ok(()) => self.saved = now,
            Err(e) => tracing::warn!("could not save {}: {e}", self.path.display()),
        }
    }
}

impl Entry {
    /// Stops what is done with it, or keeps that from starting. True if that changed it here and now;
    /// what runs already tells of its end itself.
    fn stop(&mut self) -> bool {
        if let Some(c) = &self.cancel {
            c.cancel();
            return false;
        }
        match self.state {
            ItemState::DownloadWaiting => {
                self.state = ItemState::DownloadFailed;
                self.error = Some("Cancelled".into());
            }
            ItemState::Queued => self.state = ItemState::Ready,
            // Read to its end, but not started then.
            ItemState::Analysing => {}
            _ => return false,
        }
        self.start = false;
        true
    }

    fn new(id: u64, link: Option<String>, path: PathBuf, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Self {
        let (state, stage) = if path.as_os_str().is_empty() { (ItemState::DownloadWaiting, "Waiting to download") } else { (ItemState::Analysing, "Reading file") };
        Self {
            id,
            path,
            link,
            mode,
            state,
            progress: Progress { stage: stage.into(), ..Progress::default() },
            cancel: None,
            offer: None,
            video_choices: None,
            pic_offer: None,
            pic_choices: None,
            output: PathBuf::new(),
            estimate: None,
            out_bytes: None,
            error: None,
            thumb_png: None,
            created_unix_ms: now_unix_ms(),
            start: mode == IngestMode::Upscale,
            wish,
            trim_start_ms: None,
            trim_end_ms: None,
            from,
            recorded: false,
            out_dir: None,
        }
    }

    fn with_trim(mut self, trim: IngestTrim) -> Self {
        self.trim_start_ms = trim.trim_start_ms;
        self.trim_end_ms = trim.trim_end_ms;
        self
    }

    fn trim(&self) -> IngestTrim {
        IngestTrim { trim_start_ms: self.trim_start_ms, trim_end_ms: self.trim_end_ms }
    }

    /// Where a result goes that would be saved as `beside`, next to the original.
    fn place(&self, beside: PathBuf) -> PathBuf {
        placed(beside, self.out_dir.as_deref())
    }

    /// What to keep of it on disk; nothing once it is finished.
    fn saved(&self) -> Option<SavedEntry> {
        (self.state != ItemState::Done && self.out_dir.is_none()).then(|| SavedEntry {
            link: self.link.clone(),
            path: (!self.path.as_os_str().is_empty()).then(|| self.path.clone()),
            mode: self.mode,
            start: self.start,
            download_error: if self.state == ItemState::DownloadFailed { self.error.clone() } else { None },
            created_unix_ms: self.created_unix_ms,
            wish: self.wish.clone(),
            trim_start_ms: self.trim_start_ms,
            trim_end_ms: self.trim_end_ms,
            from: self.from.clone(),
        })
    }

    /// The item again after a restart, or `None` if there is nothing left to do it with.
    fn restore(id: u64, s: SavedEntry) -> Option<Self> {
        let path = s.path.filter(|p| p.is_file()).unwrap_or_default();
        if path.as_os_str().is_empty() && s.link.is_none() {
            return None;
        }
        let mut e = Self::new(id, s.link, path, s.mode, s.wish, s.from)
            .with_trim(IngestTrim { trim_start_ms: s.trim_start_ms, trim_end_ms: s.trim_end_ms });
        (e.start, e.created_unix_ms) = (s.start, s.created_unix_ms);
        if e.state == ItemState::DownloadWaiting && s.download_error.is_some() {
            (e.state, e.error, e.progress) = (ItemState::DownloadFailed, s.download_error, Progress::default());
        }
        Some(e)
    }

    /// Finished with the original as it is: that was all that was wanted, or it can't get bigger.
    fn keep_original(&mut self) {
        self.output = self.path.clone();
        self.out_bytes = std::fs::metadata(&self.path).ok().map(|m| m.len());
        self.state = ItemState::Done;
        self.progress = Progress { stage: "Downloaded".into(), fraction: Some(1.0), ..Progress::default() };
    }

    fn name(&self) -> String {
        if self.path.as_os_str().is_empty()
            && let Some(link) = &self.link
        {
            return fetch::link_label(link);
        }
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.path.display().to_string())
    }

    fn media(&self) -> Option<&Media> {
        self.offer.as_ref().map(|o| &o.media).or_else(|| self.pic_offer.as_ref().map(|o| &o.media))
    }

    fn out_size(&self) -> Option<(u32, u32)> {
        if self.state == ItemState::Done && self.output == self.path {
            return self.media().map(|m| (m.video.width, m.video.height));
        }
        if let (Some(o), Some(c)) = (&self.pic_offer, &self.pic_choices) {
            return Some(c.size.of(o.media.video.width, o.media.video.height));
        }
        if let (Some(o), Some(c)) = (&self.offer, &self.video_choices) {
            return o.output_size(c);
        }
        None
    }

    fn summary(&self) -> String {
        if self.mode == IngestMode::DownloadOnly && matches!(self.state, ItemState::Done) {
            return "Downloaded".into();
        }
        if let (Some(o), Some(c)) = (&self.pic_offer, &self.pic_choices) {
            let (w, h) = c.size.of(o.media.video.width, o.media.video.height);
            return format!("{} × {} → {w} × {h} · {}", o.media.video.width, o.media.video.height, c.format.label());
        }
        if let (Some(o), Some(c)) = (&self.offer, &self.video_choices) {
            let to = o.resolution(c.resolution).map(|r| if r.short == 2160 { "4K".into() } else { format!("{}p", r.short) }).unwrap_or_default();
            return format!("{}p → {to} · {} {}", o.media.short_side(), c.codec.label(), c.quality.label());
        }
        String::new()
    }

    fn snapshot(&self) -> ItemSnapshot {
        let media = self.media();
        let out_size = self.out_size();
        let has_output = !self.output.as_os_str().is_empty() && self.output.is_file() && self.state == ItemState::Done;
        ItemSnapshot {
            id: self.id,
            name: self.name(),
            kind: media.map(|m| m.kind),
            link: self.link.clone(),
            mode: self.mode,
            state: self.state,
            stage: self.progress.stage.clone(),
            fraction: self.progress.fraction,
            fps: self.progress.fps,
            speed: self.progress.speed,
            eta_secs: self.progress.eta.map(|d| d.as_secs()),
            width: media.map(|m| m.video.width),
            height: media.map(|m| m.video.height),
            out_width: out_size.map(|s| s.0),
            out_height: out_size.map(|s| s.1),
            file_bytes: media.map(|m| m.file_size),
            out_bytes: self.out_bytes,
            est_bytes: self.estimate.map(|e| e.bytes),
            est_secs: self.estimate.map(|e| e.time.as_secs()),
            summary: self.summary(),
            error: self.error.clone(),
            has_thumbnail: self.thumb_png.is_some(),
            has_output,
            output_name: has_output.then(|| self.output.file_name().map(|n| n.to_string_lossy().into_owned())).flatten(),
            created_unix_ms: self.created_unix_ms,
            key: self.from.as_ref().map(|f| f.key.clone()),
            phone: self.from.as_ref().map(Origin::tag),
            path: (!self.path.as_os_str().is_empty()).then(|| self.path.clone()),
        }
    }

    /// Puts it in its phone's library once it is finished.
    fn record(&mut self, tools: &Tools) {
        if self.state == ItemState::Done && !self.recorded && let Some(from) = &self.from {
            library::record(from, self.link.clone(), &self.output, tools);
            self.recorded = true;
        }
    }
}

/// `beside`, or the same name in `dir` if the result goes there.
pub fn placed(beside: PathBuf, dir: Option<&Path>) -> PathBuf {
    match (dir, beside.file_name()) {
        (Some(d), Some(name)) => d.join(name),
        _ => beside,
    }
}

/// The choices for a video that starts from `saved` and was sent with a `wish`. AI needs scratch
/// space for its frame work; when free space is too tight, it falls back to `Method::Fast` while
/// preserving colour grading, motion smoothing, resolution, codec, and other non-AI choices.
pub fn video_choices(offer: &Offer, saved: &Saved, wish: &Wish, config: &Config) -> Choices {
    video_choices_with_free(offer, saved, wish, IngestTrim::default(), config, job::free_space)
}

/// Like [`video_choices`], also applying optional millisecond trim bounds (`X-Trim-Start-Ms` /
/// `X-Trim-End-Ms`) before checking scratch space and building the upscale plan.
pub fn video_choices_trimmed(offer: &Offer, saved: &Saved, wish: &Wish, trim: IngestTrim, config: &Config) -> Choices {
    video_choices_with_free(offer, saved, wish, trim, config, job::free_space)
}

fn video_choices_with_free(offer: &Offer, saved: &Saved, wish: &Wish, trim: IngestTrim, config: &Config, free_space: impl Fn(&Path) -> Option<u64>) -> Choices {
    let mut wished = offer.choices_wished(saved, wish);
    trim.apply_to(&mut wished);
    if wished.method != Method::Ai {
        return wished;
    }
    let fallback = Choices { method: Method::Fast, sharp: false, faces: None, ..wished };
    let Some(res) = offer.resolution(wished.resolution) else { return fallback };
    let output = options::default_output(&offer.media.path, res.width, res.height, wished.container());
    let Ok(plan) = offer.plan(&wished, output) else { return fallback };
    let base = job::ai_work_base(&config.work_dir, &plan);
    let fits = free_space(&base).is_none_or(|free| job::scratch_fits(job::ai_space_needed(&base, &plan), free));
    if fits { wished } else { fallback }
}

struct State {
    items: Vec<Entry>,
    listeners: Vec<Sender<QueueEvent>>,
    store: Option<Store>,
}

impl State {
    fn save(&mut self) {
        if let Some(store) = &mut self.store {
            store.save(SavedEntries { items: self.items.iter().filter_map(Entry::saved).collect() });
        }
    }
}

/// TTL for caching filesystem/ComfyUI checks in `Queue::health()`.
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(10);

/// Thread-safe headless ingestion and upscaling queue.
pub struct Queue {
    config: Config,
    tools: Tools,
    gpu: Mutex<Option<Gpu>>,
    /// The window app's choices and sign-in, read anew for each item, as they can change
    /// while the server runs.
    prefs: fn() -> Prefs,
    host_name: String,
    next_id: AtomicU64,
    state: Mutex<State>,
    health_cache: Mutex<Option<(Instant, bool, Option<u64>)>>,
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn host_name() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "Officina PC".into())
}

/// Looks up link metadata for either a direct media URL or a yt-dlp-supported page.
pub fn link_info(tools: &Tools, url: &str, sign_in: Option<&SignIn>) -> Result<fetch::LinkInfo> {
    let url = url.trim();
    if let Some(why) = fetch::why_not(tools, url) {
        bail!("{why}");
    }
    if fetch::is_direct(url) {
        let m = Media::probe(tools, Path::new(fetch::plain_link(url)))?;
        return Ok(fetch::LinkInfo {
            site: "Direct link".into(),
            title: fetch::direct_name(url),
            seconds: m.duration,
            width: Some(m.video.width),
            height: Some(m.video.height),
            fps: (!m.is_image()).then_some(m.video.fps),
            video_codec: Some(m.video.codec),
            audio_codec: m.audio.first().map(|a| a.codec.clone()),
            size: (m.file_size > 0).then_some(m.file_size),
        });
    }
    fetch::link_info(tools, url, sign_in)
}

impl Queue {
    /// Creates a new headless queue. GPU detection is lazy so starting the background daemon
    /// uses zero GPU time and practically zero memory until a video actually needs probing/upscaling.
    pub fn new(config: Config, tools: Tools, gpu: Option<Gpu>, prefs: fn() -> Prefs) -> Arc<Self> {
        Arc::new(Self {
            config,
            tools,
            gpu: Mutex::new(gpu),
            prefs,
            host_name: host_name(),
            next_id: AtomicU64::new(1),
            state: Mutex::new(State { items: Vec::new(), listeners: Vec::new(), store: None }),
            health_cache: Mutex::new(None),
        })
    }

    /// Where the background server keeps its unfinished items: apart from the window's queue.
    pub fn store_path() -> Option<PathBuf> {
        crate::app_data_file("server-queue.toml")
    }

    /// Takes up the unfinished items kept in `path`, and keeps the queue there from now on.
    pub fn keep_in(self: &Arc<Self>, path: &Path) -> Result<()> {
        let mut store = Store::open(path)?;
        let mut to_read = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for s in std::mem::take(&mut store.saved).items {
                if s.link.is_some() && st.items.iter().any(|i| i.link == s.link) {
                    continue;
                }
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let Some(item) = Entry::restore(id, s) else { continue };
                if item.state == ItemState::Analysing {
                    to_read.push((id, item.path.clone()));
                }
                st.items.push(item);
                self.broadcast_item(&mut st, id);
            }
            st.store = Some(store);
            st.save();
            if !st.items.is_empty() {
                tracing::info!(items = st.items.len(), "carrying on with the queue from before");
            }
        }
        for (id, path) in to_read {
            self.spawn_probe(id, path);
        }
        self.kick_downloads();
        Ok(())
    }

    /// `sign_in_browser` in upscaler.toml if it is set, else the window's.
    fn sign_in(&self) -> Option<SignIn> {
        SignIn::parse(&self.config.sign_in_browser).ok().flatten().or_else(|| (self.prefs)().sign_in())
    }

    fn gpu(&self) -> Gpu {
        let mut g = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(gpu) = g.as_ref() {
            return gpu.clone();
        }
        let detected = gpu::detect(&self.tools);
        *g = Some(detected.clone());
        detected
    }

    fn broadcast(&self, event: QueueEvent) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.listeners.retain(|tx| tx.send(event.clone()).is_ok());
    }

    /// Tells the listeners about a changed item, and keeps the change on disk.
    fn broadcast_item(&self, st: &mut State, id: u64) {
        if let Some(item) = st.items.iter_mut().find(|i| i.id == id) {
            item.record(&self.tools);
        }
        st.save();
        self.broadcast_progress(st, id);
    }

    /// Tells the listeners about a volatile progress update without writing to disk.
    fn broadcast_progress(&self, st: &mut State, id: u64) {
        if let Some(snap) = st.items.iter().find(|i| i.id == id).map(Entry::snapshot) {
            st.listeners.retain(|tx| tx.send(QueueEvent::Updated { item: Box::new(snap.clone()) }).is_ok());
        }
    }

    fn kick_downloads(self: &Arc<Self>) {
        let to_start: Vec<(u64, String)> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let running = st.items.iter().filter(|i| i.state == ItemState::Downloading).count();
            let slots = MAX_DOWNLOADS.saturating_sub(running);
            let mut picked = Vec::new();
            for item in st.items.iter_mut() {
                if picked.len() >= slots {
                    break;
                }
                if item.state == ItemState::DownloadWaiting
                    && let Some(url) = item.link.clone()
                {
                    item.state = ItemState::Downloading;
                    item.error = None;
                    item.progress = Progress { stage: "Starting download".into(), ..Progress::default() };
                    item.cancel = Some(Cancel::default());
                    picked.push((item.id, url));
                }
            }
            for (id, _) in &picked {
                self.broadcast_item(&mut st, *id);
            }
            picked
        };

        for (id, url) in to_start {
            let q = Arc::clone(self);
            let cancel = {
                let st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                st.items.iter().find(|i| i.id == id).and_then(|i| i.cancel.clone()).unwrap_or_default()
            };
            let _ = std::thread::Builder::new().name(format!("upscaler-dl-{id}")).spawn(move || {
                let dir = fetch::download_dir(&q.config);
                let sign_in = q.sign_in();
                let mut last_emit = Instant::now() - Duration::from_secs(1);
                let result = fetch::download(&q.tools, &url, &dir, sign_in.as_ref(), &cancel, &mut |p| {
                    let now = Instant::now();
                    if now.duration_since(last_emit) < Duration::from_millis(250) {
                        return;
                    }
                    last_emit = now;
                    let mut st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(item) = st.items.iter_mut().find(|i| i.id == id) {
                        item.progress = p;
                        q.broadcast_progress(&mut st, id);
                    }
                });
                let next_probe = {
                    let mut st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                    let mut probe_path = None;
                    if let Some(item) = st.items.iter_mut().find(|i| i.id == id) {
                        item.cancel = None;
                        match result {
                            Ok(path) => {
                                item.path = path.clone();
                                item.state = ItemState::Analysing;
                                item.progress = Progress { stage: "Reading file".into(), ..Progress::default() };
                                probe_path = Some(path);
                            }
                            Err(e) if e.is::<Cancelled>() => {
                                item.state = ItemState::DownloadFailed;
                                item.error = Some("Cancelled".into());
                            }
                            Err(e) => {
                                item.state = ItemState::DownloadFailed;
                                item.error = Some(format!("{e:#}"));
                            }
                        }
                        q.broadcast_item(&mut st, id);
                    }
                    probe_path
                };
                if let Some(path) = next_probe {
                    q.spawn_probe(id, path);
                }
                q.kick_downloads();
            });
        }
    }

    fn spawn_probe(self: &Arc<Self>, id: u64, path: PathBuf) {
        let q = Arc::clone(self);
        let _ = std::thread::Builder::new().name(format!("upscaler-probe-{id}")).spawn(move || {
            let (mode, wish, trim) = {
                let st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                st.items.iter().find(|i| i.id == id).map(|i| (i.mode, i.wish.clone(), i.trim())).unwrap_or_default()
            };
            let (saved, saved_picture) = preset::settings(&(q.prefs)(), &preset::all(), &wish);
            let smoother = || {
                if saved.smooth {
                    crate::smooth::find_preferred(&q.tools, &q.config.comfyui, &q.config.comfyui_models)
                } else {
                    Err(String::new())
                }
            };
            let probed = Media::probe(&q.tools, &path);
            let thumb_png = probed.as_ref().ok().and_then(|m| make_thumbnail_png(&q.tools, m).ok());
            let mut kick_gpu = false;
            {
                let mut st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(item) = st.items.iter_mut().find(|i| i.id == id) else { return };
                item.thumb_png = thumb_png;
                match probed {
                    Err(e) => {
                        if mode == IngestMode::DownloadOnly && path.is_file() {
                            item.keep_original();
                        } else {
                            item.state = ItemState::Unusable;
                            item.error = Some(format!("{e:#}"));
                        }
                    }
                    Ok(media) => {
                        if mode == IngestMode::DownloadOnly {
                            // Still store basic Offer/media if possible so dimensions show in UI.
                            if media.is_image() {
                                if let Ok(o) = q.tools.picture_offer(&media) {
                                    item.pic_choices = Some(o.choices_saved(&saved_picture));
                                    item.pic_offer = Some(o);
                                }
                            } else {
                                let g = q.gpu();
                                if let Ok(o) = q.tools.video_offer(&media, &g, smoother()) {
                                    let mut c = o.choices_saved(&saved);
                                    trim.apply_to(&mut c);
                                    item.video_choices = Some(c);
                                    item.offer = Some(o);
                                }
                            }
                            item.keep_original();
                        } else if media.is_image() {
                            match q.tools.picture_offer(&media) {
                                Ok(offer) => {
                                    let c = offer.choices_wished(&saved_picture, &wish);
                                    let (w, h) = c.size.of(media.video.width, media.video.height);
                                    let out = item.place(picture::default_output(&media.path, w, h, c.format));
                                    item.estimate = offer.plan(&c, out.clone()).ok().map(|p| estimate::picture(&p));
                                    item.output = out;
                                    item.pic_choices = Some(c);
                                    item.pic_offer = Some(offer);
                                    item.state = if item.start { ItemState::Queued } else { ItemState::Ready };
                                    item.progress = Progress::default();
                                    kick_gpu = item.start;
                                }
                                Err(e) if item.link.is_some() && options::is_largest_already(&e.to_string()) => item.keep_original(),
                                Err(e) => {
                                    item.state = ItemState::Unusable;
                                    item.error = Some(format!("{e:#}"));
                                }
                            }
                        } else {
                            let g = q.gpu();
                            match q.tools.video_offer(&media, &g, smoother()) {
                                Ok(offer) => {
                                    let c = video_choices_trimmed(&offer, &saved, &wish, trim, &q.config);
                                    let res = offer.resolution(c.resolution).cloned();
                                    let out = res.map(|r| item.place(options::default_output(&media.path, r.width, r.height, c.container()))).unwrap_or_default();
                                    item.estimate = offer.plan(&c, out.clone()).ok().and_then(|p| estimate::estimate(&p));
                                    item.output = out;
                                    item.video_choices = Some(c);
                                    item.offer = Some(offer);
                                    item.state = if item.start { ItemState::Queued } else { ItemState::Ready };
                                    item.progress = Progress::default();
                                    kick_gpu = item.start;
                                }
                                Err(e) if item.link.is_some() && options::is_largest_already(&e.to_string()) => item.keep_original(),
                                Err(e) => {
                                    item.state = ItemState::Unusable;
                                    item.error = Some(format!("{e:#}"));
                                }
                            }
                        }
                    }
                }
                q.broadcast_item(&mut st, id);
            }
            if kick_gpu {
                q.kick_upscale();
            }
        });
    }

    fn kick_upscale(self: &Arc<Self>) {
        enum NextJob {
            Video(u64, Box<options::Plan>, Cancel),
            Picture(u64, Box<picture::Plan>, Cancel),
        }
        let next = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.items.iter().any(|i| i.state == ItemState::Working) {
                return;
            }
            let mut picked = None;
            let mut failed_ids = Vec::new();
            for item in st.items.iter_mut() {
                if item.state != ItemState::Queued {
                    continue;
                }
                let cancel = Cancel::default();
                if let (Some(offer), Some(choices)) = (&item.pic_offer, &item.pic_choices) {
                    match offer.plan(choices, item.output.clone()) {
                        Ok(plan) => {
                            item.state = ItemState::Working;
                            item.error = None;
                            item.cancel = Some(cancel.clone());
                            item.progress = Progress { stage: "Starting".into(), ..Progress::default() };
                            picked = Some(NextJob::Picture(item.id, Box::new(plan), cancel));
                            break;
                        }
                        Err(e) => {
                            item.state = ItemState::Failed;
                            item.error = Some(format!("{e:#}"));
                            failed_ids.push(item.id);
                            continue;
                        }
                    }
                } else if let (Some(offer), Some(choices)) = (&item.offer, &item.video_choices) {
                    let mut choices = *choices;
                    item.trim().apply_to(&mut choices);
                    match offer.plan(&choices, item.output.clone()) {
                        Ok(plan) => {
                            item.state = ItemState::Working;
                            item.error = None;
                            item.cancel = Some(cancel.clone());
                            item.progress = Progress { stage: "Starting".into(), ..Progress::default() };
                            picked = Some(NextJob::Video(item.id, Box::new(plan), cancel));
                            break;
                        }
                        Err(e) => {
                            item.state = ItemState::Failed;
                            item.error = Some(format!("{e:#}"));
                            failed_ids.push(item.id);
                            continue;
                        }
                    }
                }
            }
            for id in failed_ids {
                self.broadcast_item(&mut st, id);
            }
            if let Some(NextJob::Video(id, _, _) | NextJob::Picture(id, _, _)) = &picked {
                self.broadcast_item(&mut st, *id);
            }
            picked
        };

        let Some(job) = next else {
            // Nothing left to do: give back the graphics memory kept for the next picture.
            crate::onnx::release_kept();
            return;
        };
        let q = Arc::clone(self);
        let _ = std::thread::Builder::new().name("upscaler-queue-job".into()).spawn(move || {
            let settings = Settings { tools: &q.tools, work_dir: &q.config.work_dir };
            let mut last_emit = Instant::now() - Duration::from_secs(1);
            let (id, result) = match job {
                NextJob::Video(id, plan, cancel) => {
                    let res = job::run(&settings, &plan, &cancel, &mut |p| {
                        let now = Instant::now();
                        if now.duration_since(last_emit) < Duration::from_millis(250) {
                            return;
                        }
                        last_emit = now;
                        let mut st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(item) = st.items.iter_mut().find(|i| i.id == id) {
                            item.progress = p;
                            q.broadcast_progress(&mut st, id);
                        }
                    });
                    (id, res)
                }
                NextJob::Picture(id, plan, cancel) => {
                    let res = job::run_picture(&settings, &plan, &cancel, &mut |p| {
                        let now = Instant::now();
                        if now.duration_since(last_emit) < Duration::from_millis(250) {
                            return;
                        }
                        last_emit = now;
                        let mut st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(item) = st.items.iter_mut().find(|i| i.id == id) {
                            item.progress = p;
                            q.broadcast_progress(&mut st, id);
                        }
                    });
                    (id, res)
                }
            };
            {
                let mut st = q.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(item) = st.items.iter_mut().find(|i| i.id == id) {
                    item.cancel = None;
                    match result {
                        Ok(out) => {
                            item.out_bytes = std::fs::metadata(&out).ok().map(|m| m.len());
                            item.output = out;
                            item.state = ItemState::Done;
                            item.progress = Progress { stage: "Finished".into(), fraction: Some(1.0), ..Progress::default() };
                        }
                        Err(e) if e.is::<Cancelled>() => {
                            item.state = ItemState::Ready;
                            item.start = false;
                            item.progress = Progress::default();
                        }
                        Err(e) => {
                            item.state = ItemState::Failed;
                            item.start = false;
                            item.error = Some(format!("{e:#}"));
                        }
                    }
                    q.broadcast_item(&mut st, id);
                }
            }
            q.kick_upscale();
        });
    }

    /// Updates the millisecond trim points on a queued or ready item.
    pub fn set_item_trim(&self, id: u64, trim: IngestTrim) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let item = st.items.iter_mut().find(|i| i.id == id).context("item not found")?;
        item.trim_start_ms = trim.trim_start_ms;
        item.trim_end_ms = trim.trim_end_ms;
        if let (Some(offer), Some(choices)) = (&item.offer, item.video_choices.as_mut()) {
            (choices.trim_start, choices.trim_end) = (None, None);
            trim.apply_to(choices);
            item.estimate = offer.plan(choices, item.output.clone()).ok().and_then(|p| estimate::estimate(&p));
        }
        self.broadcast_item(&mut st, id);
        Ok(())
    }

    /// Stops running downloads and jobs before the process ends, waiting a moment for them.
    /// The queue on disk stays as it was, so they carry on after the next start.
    pub fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.save();
            st.store = None;
            for item in &st.items {
                if let Some(c) = &item.cancel {
                    c.cancel();
                }
            }
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) && self.state.lock().unwrap_or_else(|e| e.into_inner()).items.iter().any(|i| i.cancel.is_some()) {
            std::thread::sleep(Duration::from_millis(50));
        }
        crate::onnx::release_kept();
        crate::edit::stop_server();
    }
}

impl CompanionBackend for Arc<Queue> {
    fn make_picture(&self, request: &crate::studio::Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
        crate::make::produce(&self.config, &self.tools, request, cancel, report)
    }

    fn why_no_pictures(&self) -> Option<String> {
        crate::make::why_not(&self.config)
    }

    fn why_not_for_task(&self, task: &crate::studio::Task) -> Option<String> {
        crate::make::why_not_task(&self.config, task)
    }

    fn health(&self) -> HealthSnapshot {
        let (comfy_ready, free_download_bytes) = {
            let cached = *self.health_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, comfy, free)) = cached.filter(|(at, _, _)| at.elapsed() < HEALTH_CACHE_TTL) {
                let _ = at;
                (comfy, free)
            } else {
                let dl_dir = fetch::download_dir(&self.config);
                let comfy = crate::make::any_ready(&self.config);
                let free = job::free_space(&dl_dir);
                *self.health_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), comfy, free));
                (comfy, free)
            }
        };
        let g = self.gpu.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        HealthSnapshot {
            app: crate::APP_NAME.into(),
            host_name: self.host_name.clone(),
            gpu: g.as_ref().map_or_else(|| "Idle (checked on first job)".into(), Gpu::summary),
            has_nvenc: g.as_ref().is_none_or(Gpu::has_nvenc),
            ai_engine: self.tools.ai.map(|a| a.label()),
            ytdlp_ready: self.tools.ytdlp.is_some(),
            deno_ready: self.tools.deno.is_some(),
            comfy_ready,
            free_download_bytes,
            active_downloads: st.items.iter().filter(|i| i.state == ItemState::Downloading).count(),
            active_upscale: st.items.iter().any(|i| i.state == ItemState::Working),
            queued_count: st.items.iter().filter(|i| matches!(i.state, ItemState::Queued | ItemState::Ready | ItemState::DownloadWaiting)).count(),
            default_mode: self.config.companion.default_mode,
        }
    }

    fn link_info(&self, url: &str) -> Result<fetch::LinkInfo> {
        link_info(&self.tools, url, self.sign_in().as_ref())
    }

    fn items(&self) -> Vec<ItemSnapshot> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.items.iter().map(Entry::snapshot).collect()
    }

    fn ingest_link(&self, url: String, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
        self.ingest_link_trimmed(url, mode, wish, IngestTrim::default(), from)
    }

    fn ingest_link_trimmed(&self, url: String, mode: IngestMode, wish: Wish, trim: IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
        let url = url.trim().to_string();
        if let Some(why) = fetch::why_not(&self.tools, &url) {
            bail!("{why}");
        }
        let snap = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = st.items.iter_mut().find(|i| i.link.as_deref() == Some(url.as_str()) && i.state != ItemState::Done) {
                if existing.from.is_none() {
                    existing.from = from;
                }
                if existing.state != ItemState::DownloadFailed {
                    return Ok(existing.snapshot());
                }
                // Sent again after it failed: try again, the way it is asked for now.
                let id = existing.id;
                (existing.mode, existing.wish) = (mode, wish);
                (existing.trim_start_ms, existing.trim_end_ms) = (trim.trim_start_ms, trim.trim_end_ms);
                existing.start = mode == IngestMode::Upscale;
                drop(st);
                self.retry_item(id)?;
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                return st.items.iter().find(|i| i.id == id).map(|i| i.snapshot()).context("the item is gone");
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            st.items.push(Entry::new(id, Some(url), PathBuf::new(), mode, wish, from).with_trim(trim));
            self.broadcast_item(&mut st, id);
            st.items.last().expect("just pushed").snapshot()
        };
        self.kick_downloads();
        Ok(snap)
    }

    fn ingest_file(&self, path: PathBuf, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
        self.ingest_file_trimmed(path, mode, wish, IngestTrim::default(), from)
    }

    fn ingest_file_trimmed(&self, path: PathBuf, mode: IngestMode, wish: Wish, trim: IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
        if !path.is_file() {
            bail!("{} does not exist", path.display());
        }
        let (id, snap) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            st.items.push(Entry::new(id, None, path.clone(), mode, wish, from).with_trim(trim));
            self.broadcast_item(&mut st, id);
            (id, st.items.last().expect("just pushed").snapshot())
        };
        self.spawn_probe(id, path);
        Ok(snap)
    }

    fn ingest_watched(&self, path: PathBuf, out_dir: PathBuf, wish: Wish) -> Result<()> {
        let id = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            st.items.push(Entry { out_dir: Some(out_dir), ..Entry::new(id, None, path.clone(), IngestMode::Upscale, wish, None) });
            self.broadcast_item(&mut st, id);
            id
        };
        self.spawn_probe(id, path);
        Ok(())
    }

    fn playlist(&self, url: &str, max: usize) -> Result<fetch::Playlist> {
        fetch::playlist(&self.tools, url, self.sign_in().as_ref(), max)
    }

    fn start_item(&self, id: u64) -> Result<ItemSnapshot> {
        let snap = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let item = st.items.iter_mut().find(|i| i.id == id).context("item not found")?;
            if matches!(item.state, ItemState::Ready | ItemState::Failed) {
                item.state = ItemState::Queued;
                item.start = true;
                item.error = None;
                self.broadcast_item(&mut st, id);
            }
            st.items.iter().find(|i| i.id == id).expect("exists").snapshot()
        };
        self.kick_upscale();
        Ok(snap)
    }

    fn start_all(&self) -> usize {
        let count = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut ids = Vec::new();
            for item in st.items.iter_mut() {
                if item.state == ItemState::Ready {
                    item.state = ItemState::Queued;
                    item.start = true;
                    ids.push(item.id);
                }
            }
            for id in &ids {
                self.broadcast_item(&mut st, *id);
            }
            ids.len()
        };
        self.kick_upscale();
        count
    }

    fn cancel_item(&self, id: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let item = st.items.iter_mut().find(|i| i.id == id).context("item not found")?;
        if item.stop() {
            self.broadcast_item(&mut st, id);
        }
        Ok(())
    }

    fn retry_item(&self, id: u64) -> Result<()> {
        let (is_dl, is_up) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let item = st.items.iter_mut().find(|i| i.id == id).context("item not found")?;
            let (mut dl, mut up) = (false, false);
            match item.state {
                ItemState::DownloadFailed if item.link.is_some() => {
                    item.state = ItemState::DownloadWaiting;
                    item.error = None;
                    dl = true;
                }
                ItemState::Failed => {
                    item.state = ItemState::Queued;
                    item.start = true;
                    item.error = None;
                    up = true;
                }
                _ => {}
            }
            self.broadcast_item(&mut st, id);
            (dl, up)
        };
        if is_dl {
            self.kick_downloads();
        }
        if is_up {
            self.kick_upscale();
        }
        Ok(())
    }

    fn remove_item(&self, id: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = st.items.iter().find(|i| i.id == id)
            && let Some(c) = &item.cancel
        {
            c.cancel();
        }
        let before = st.items.len();
        st.items.retain(|i| i.id != id);
        if st.items.len() == before {
            bail!("item not found");
        }
        st.save();
        drop(st);
        self.broadcast(QueueEvent::Removed { id });
        Ok(())
    }

    fn thumbnail_png(&self, id: u64) -> Option<Vec<u8>> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.items.iter().find(|i| i.id == id).and_then(|i| i.thumb_png.clone())
    }

    fn output_file(&self, id: u64) -> Option<PathBuf> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let item = st.items.iter().find(|i| i.id == id)?;
        if item.state == ItemState::Done && item.output.is_file() {
            return Some(item.output.clone());
        }
        if !item.path.as_os_str().is_empty() && item.path.is_file() {
            return Some(item.path.clone());
        }
        None
    }

    fn update_ytdlp(&self) -> Result<String> {
        fetch::update_ytdlp(&self.tools)
    }

    fn subscribe(&self) -> Receiver<QueueEvent> {
        let (tx, rx) = mpsc::channel();
        self.subscribe_into(tx);
        rx
    }

    fn subscribe_into(&self, tx: Sender<QueueEvent>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let items = st.items.iter().map(Entry::snapshot).collect();
        let _ = tx.send(QueueEvent::Snapshot { items });
        st.listeners.push(tx);
    }

    fn download_dir(&self) -> PathBuf {
        fetch::download_dir(&self.config)
    }
    fn backup(&self) -> Option<crate::backup::Backup> {
        crate::backup::Backup::open(&self.config.phone_folder)
    }

    fn tools(&self) -> Option<Tools> {
        Some(self.tools.clone())
    }
}

/// Generates a compact JPEG thumbnail (320×180 max) via FFmpeg for serving to companion apps.
pub(crate) fn make_thumbnail_png(tools: &Tools, media: &Media) -> Result<Vec<u8>> {
    let at = preview::moment(media, 0.1);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if at > 0.0 && !media.is_image() {
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    cmd.arg("-i").arg(&media.path);
    cmd.args([
        "-map",
        "0:v:0",
        "-frames:v",
        "1",
        "-vf",
        "scale=320:180:force_original_aspect_ratio=decrease",
        "-c:v",
        "png",
        "-f",
        "image2pipe",
        "pipe:1",
    ]);
    let out = cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).output().context("making thumbnail")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!("thumbnail failed");
    }
    Ok(out.stdout)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn whatever_an_item_waits_for_it_can_be_stopped() {
        let entry = |state| {
            let mut e = Entry::new(1, Some("https://e.com/v".into()), PathBuf::from("v.mp4"), IngestMode::Upscale, Wish::default(), None);
            e.state = state;
            e
        };
        for (before, changed, after) in [
            (ItemState::DownloadWaiting, true, ItemState::DownloadFailed),
            (ItemState::Analysing, true, ItemState::Analysing),
            (ItemState::Queued, true, ItemState::Ready),
            (ItemState::Done, false, ItemState::Done),
        ] {
            let mut e = entry(before);
            assert!(e.start);
            assert_eq!((e.stop(), e.state, e.start), (changed, after, !changed));
            assert_eq!(e.error.as_deref(), (after == ItemState::DownloadFailed).then_some("Cancelled"));
        }
        // One that runs says so itself once it has stopped.
        let mut e = entry(ItemState::Working);
        let c = Cancel::default();
        e.cancel = Some(c.clone());
        assert!(!e.stop() && c.is_cancelled() && e.state == ItemState::Working);
    }

    /// A queue that only notes what it is given.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub items: Mutex<Vec<ItemSnapshot>>,
        pub watched: Mutex<Vec<(PathBuf, PathBuf, Wish)>>,
        pub links: Mutex<Vec<(String, IngestMode, Wish)>>,
        pub playlist: Mutex<fetch::Playlist>,
    }

    impl CompanionBackend for Fake {
        fn make_picture(&self, _: &crate::studio::Request, _: &Cancel, _: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
            unimplemented!()
        }
        fn why_no_pictures(&self) -> Option<String> {
            None
        }
        fn makes_file(&self) -> Option<PathBuf> {
            None
        }
        fn health(&self) -> HealthSnapshot {
            unimplemented!()
        }
        fn link_info(&self, _: &str) -> Result<fetch::LinkInfo> {
            unimplemented!()
        }
        fn items(&self) -> Vec<ItemSnapshot> {
            self.items.lock().unwrap().clone()
        }
        fn ingest_link(&self, url: String, mode: IngestMode, wish: Wish, _: Option<Origin>) -> Result<ItemSnapshot> {
            if url.contains("refused") {
                bail!("no");
            }
            self.links.lock().unwrap().push((url.clone(), mode, wish));
            Ok(ItemSnapshot::placeholder(0, url, mode))
        }
        fn ingest_file(&self, _: PathBuf, _: IngestMode, _: Wish, _: Option<Origin>) -> Result<ItemSnapshot> {
            unimplemented!()
        }
        fn ingest_watched(&self, path: PathBuf, out_dir: PathBuf, wish: Wish) -> Result<()> {
            self.watched.lock().unwrap().push((path, out_dir, wish));
            Ok(())
        }
        fn playlist(&self, _: &str, max: usize) -> Result<fetch::Playlist> {
            let mut p = self.playlist.lock().unwrap().clone();
            p.entries.truncate(max);
            Ok(p)
        }
        fn start_item(&self, _: u64) -> Result<ItemSnapshot> {
            unimplemented!()
        }
        fn start_all(&self) -> usize {
            0
        }
        fn cancel_item(&self, _: u64) -> Result<()> {
            Ok(())
        }
        fn retry_item(&self, _: u64) -> Result<()> {
            Ok(())
        }
        fn remove_item(&self, _: u64) -> Result<()> {
            Ok(())
        }
        fn thumbnail_png(&self, _: u64) -> Option<Vec<u8>> {
            None
        }
        fn output_file(&self, _: u64) -> Option<PathBuf> {
            None
        }
        fn update_ytdlp(&self) -> Result<String> {
            unimplemented!()
        }
        fn subscribe(&self) -> Receiver<QueueEvent> {
            mpsc::channel().1
        }
        fn download_dir(&self) -> PathBuf {
            std::env::temp_dir()
        }
        fn tools(&self) -> Option<Tools> {
            None
        }
    }

    fn saved_items(list: &[Entry]) -> Vec<SavedEntry> {
        list.iter().filter_map(Entry::saved).collect()
    }

    #[test]
    fn unfinished_items_come_back_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("upscaler-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("phone.mp4");
        std::fs::write(&file, b"x").unwrap();
        let link = |n: u8| Some(format!("https://example.com/{n}.mp4"));

        let waiting = Entry::new(1, link(1), PathBuf::new(), IngestMode::DownloadOnly, Wish::default(), Some(Origin { phone: "p".into(), key: "k".into() }));
        let mut failed = Entry::new(2, link(2), PathBuf::new(), IngestMode::Queue, Wish::default(), None);
        (failed.state, failed.error) = (ItemState::DownloadFailed, Some("gone".into()));
        let mut working = Entry::new(3, None, file.clone(), IngestMode::Queue, Wish::default(), None);
        (working.state, working.start) = (ItemState::Working, true);
        let mut stopped = Entry::new(4, None, file.clone(), IngestMode::Upscale, Wish::parse(Some("sharp"), Some("4k")), None);
        (stopped.state, stopped.start) = (ItemState::Ready, false);
        let mut done = Entry::new(5, link(5), file.clone(), IngestMode::Queue, Wish::default(), None);
        done.state = ItemState::Done;
        let deleted = Entry::new(6, None, dir.join("deleted.mp4"), IngestMode::Queue, Wish::default(), None);

        let path = dir.join("server-queue.toml");
        let mut store = Store::open(&path).unwrap();
        assert!(Store::open(&path).is_err(), "one server at a time");
        store.save(SavedEntries { items: saved_items(&[waiting, failed, working, stopped, done, deleted]) });
        drop(store);

        let back: Vec<Entry> = Store::open(&path).unwrap().saved.items.into_iter().filter_map(|s| Entry::restore(9, s)).collect();
        let states: Vec<_> = back.iter().map(|e| (e.state, e.mode, e.start)).collect();
        assert_eq!(
            states,
            [
                (ItemState::DownloadWaiting, IngestMode::DownloadOnly, false),
                (ItemState::DownloadFailed, IngestMode::Queue, false),
                (ItemState::Analysing, IngestMode::Queue, true),
                (ItemState::Analysing, IngestMode::Upscale, false),
            ]
        );
        assert_eq!(back[0].from.as_ref().map(|f| f.key.as_str()), Some("k"));
        assert_eq!(back[1].error.as_deref(), Some("gone"));
        assert_eq!((&back[2].wish, &back[3].wish), (&Wish::default(), &Wish::parse(Some("sharp"), Some("4k"))));

        std::fs::write(&path, "not toml [").unwrap();
        assert!(Store::open(&path).unwrap().saved.items.is_empty());
        assert!(dir.join("server-queue.unreadable.toml").is_file(), "a damaged list is kept aside");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ingest_modes_parse_and_round_trip() {
        for m in [IngestMode::DownloadOnly, IngestMode::Queue, IngestMode::Upscale] {
            assert_eq!(IngestMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(IngestMode::parse("auto-upscale"), Some(IngestMode::Upscale));
        assert_eq!(IngestMode::parse("download"), Some(IngestMode::DownloadOnly));
        assert_eq!(IngestMode::parse("unknown"), None);
    }

    #[test]
    fn video_choices_falls_back_to_fast_preserving_grade_on_tight_scratch_for_720p() {
        use crate::look::Grade;
        use crate::options::{AiEngine, Provider};

        let media = crate::options::tests::media(1280, 720);
        let gpu = crate::options::tests::rtx();
        let offer = Offer::new(&media, &gpu, Some(AiEngine::Span(Provider::DirectMl)))
            .unwrap()
            .with_sharp_model(true)
            .with_face_models(true);
        let grade = Grade { brightness: 10, contrast: 20, saturation: -5, temperature: 15, cube: None };
        let saved = Saved {
            preferred: options::Preferred { resolution: Some(2160), ..Default::default() },
            method: Some(Method::Ai),
            sharp: Some(false),
            smooth: false,
            faces: Some(0.6),
            colours: grade,
            noise: Default::default(),
            sound: Default::default(),
        };
        let cfg = Config::default();

        // With plenty of scratch space, Natural AI + faces + grade stay intact.
        let ok = video_choices_with_free(&offer, &saved, &Wish::default(), IngestTrim::default(), &cfg, |_| Some(u64::MAX));
        assert_eq!(ok.method, Method::Ai);
        assert!(!ok.sharp);
        assert_eq!(ok.faces, Some(0.6));
        assert_eq!(ok.colours, grade);

        // With tight scratch space, 720p must fall back to Method::Fast + sharp: false + faces: None
        // while preserving colour grade and target resolution (never staying on Method::Ai or flipping Natural -> Sharp).
        let tight = video_choices_with_free(&offer, &saved, &Wish::default(), IngestTrim::default(), &cfg, |_| Some(1024));
        assert_eq!(tight.method, Method::Fast);
        assert!(!tight.sharp);
        assert_eq!(tight.faces, None);
        assert_eq!(tight.colours, grade);
        assert_eq!(tight.resolution, ok.resolution);
    }

    #[test]
    fn trim_ms_propagates_to_choices_and_ignores_invalid_ranges() {
        use crate::options::{AiEngine, Provider};

        let media = crate::options::tests::media(1280, 720);
        let gpu = crate::options::tests::rtx();
        let offer = Offer::new(&media, &gpu, Some(AiEngine::Span(Provider::DirectMl))).unwrap();
        let saved = Saved::default();
        let cfg = Config::default();

        // Valid start + end range propagates cleanly into `Choices` and builds a valid trimmed `Plan`.
        let trim = IngestTrim::from_headers(Some("1500"), Some("4500"));
        assert_eq!(trim, IngestTrim { trim_start_ms: Some(1500), trim_end_ms: Some(4500) });
        let c = video_choices_with_free(&offer, &saved, &Wish::default(), trim, &cfg, |_| Some(u64::MAX));
        assert_eq!(c.trim_start, Some(1.5));
        assert_eq!(c.trim_end, Some(4.5));
        let plan = offer.plan(&c, PathBuf::from("out.mkv")).unwrap();
        assert_eq!(plan.trimmed_duration(), Some(3.0));

        // Start-only and end-only valid ranges.
        let mut c_start = offer.recommended;
        apply_trim_ms(&mut c_start, Some(2250), None);
        assert_eq!((c_start.trim_start, c_start.trim_end), (Some(2.25), None));
        assert!(offer.plan(&c_start, PathBuf::from("out.mkv")).is_ok());

        let mut c_end = offer.recommended;
        apply_trim_ms(&mut c_end, None, Some(6500));
        assert_eq!((c_end.trim_start, c_end.trim_end), (None, Some(6.5)));
        assert!(offer.plan(&c_end, PathBuf::from("out.mkv")).is_ok());

        // Invalid ranges (`end <= start` or `end == 0` with no start) are ignored so `Offer::plan` stays valid.
        for (start_ms, end_ms) in [(Some(5000), Some(5000)), (Some(7000), Some(3000)), (None, Some(0)), (Some(0), Some(0))] {
            let mut c_bad = offer.recommended;
            apply_trim_ms(&mut c_bad, start_ms, end_ms);
            assert_eq!((c_bad.trim_start, c_bad.trim_end), (None, None), "({start_ms:?}, {end_ms:?})");
            assert!(offer.plan(&c_bad, PathBuf::from("out.mkv")).is_ok());
        }

        // Non-numeric header strings are safely ignored.
        assert_eq!(IngestTrim::from_headers(Some("abc"), Some("-5")), IngestTrim::default());

        // `SavedEntry` round-trips trim metadata and omits it when `None`.
        let e = Entry::new(1, None, PathBuf::from("v.mp4"), IngestMode::Upscale, Wish::default(), None).with_trim(trim);
        let saved_entry = e.saved().unwrap();
        let toml_str = toml::to_string(&saved_entry).unwrap();
        assert!(toml_str.contains("trim_start_ms = 1500") && toml_str.contains("trim_end_ms = 4500"), "{toml_str}");
        let back: SavedEntry = toml::from_str(&toml_str).unwrap();
        assert_eq!((back.trim_start_ms, back.trim_end_ms), (Some(1500), Some(4500)));

        let plain = Entry::new(2, None, PathBuf::from("v.mp4"), IngestMode::Queue, Wish::default(), None).saved().unwrap();
        let plain_toml = toml::to_string(&plain).unwrap();
        assert!(!plain_toml.contains("trim_start_ms") && !plain_toml.contains("trim_end_ms"), "{plain_toml}");
    }
}
