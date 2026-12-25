//! Pictures that a phone asks for: from a description, or a photo of the phone's with a request.
//!
//! They are made like any other of Cubiculum's ([`studio::run`]) and land in its gallery and in
//! the phone's library. Whatever Cubiculum's own setting, nothing adult is ever made for a phone.
//! The companion server keeps them, so it is the same with the window as with the background
//! server. They are made one after another, and never beside another job on the graphics card.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::animate;
use crate::comfy::Comfy;
use crate::config::Config;
use crate::create::{ClipChoices, PictureChoices, Shape};
use crate::edit::{self, Quality};
use crate::job::{self, Cancel, Cancelled, Progress};
use crate::library::{self, Origin};
use crate::media::{Kind, Media};
use crate::queue::{CompanionBackend, IngestMode, ItemSnapshot, ItemState, QueueEvent};
use crate::studio::finish::{Finish, FinishScale};
use crate::studio::gallery::Gallery;
use crate::studio::settings::Settings;
use crate::studio::store::Store;
use crate::studio::{self, Lineage, Request, Studio, Task};
use crate::tools::Tools;

/// ComfyUI keeps about 11 GB of memory, so it is closed when nothing used it for this long.
pub const IDLE: Duration = Duration::from_secs(10 * 60);
/// The longest description taken.
pub const MAX_PROMPT: usize = 4000;
/// Items of the server's own queue count from 1; these from here.
const FIRST_ID: u64 = 1 << 40;
/// How many finished ones stay listed. All of them are in the phone's library.
const LISTED: usize = 30;

/// What a phone asks for.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Wanted {
    /// `"picture"` | `"edit"` | `"animate"` | `"clip"` (empty: `"edit"` if `photo` else `"picture"`).
    pub kind: String,
    pub prompt: String,
    pub shape: String,
    pub quality: String,
    /// Target clip duration in seconds for `"animate"` / `"clip"`: 2 | 3 | 5 (default 3).
    pub duration: u32,
    /// It sent a photo to change or animate, under the same key.
    pub photo: bool,
    /// It sent a grayscale mask PNG for an edit, under the same key.
    pub mask: bool,
    /// Optional post-generation AI upscale pass: `"off"` | `"hd"` | `"2x"` | `"1080p"` | `"uhd4k"` | `"4k"`.
    pub finish_scale: String,
    /// Optional 2× motion smoothing for video outputs.
    pub finish_smooth: bool,
    /// Optional ONNX face restoration pass.
    pub finish_faces: bool,
}

impl Wanted {
    fn effective_kind(&self, has_photo: bool) -> String {
        let k = self.kind.trim();
        if k.is_empty() {
            if self.photo || has_photo { "edit".into() } else { "picture".into() }
        } else {
            k.to_ascii_lowercase()
        }
    }

    fn needs_photo(&self) -> bool {
        matches!(self.effective_kind(false).as_str(), "edit" | "animate")
    }

    fn request(&self, photo: Option<PathBuf>, mask: Option<PathBuf>) -> Result<Request> {
        let prompt = self.prompt.trim().to_string();
        if prompt.is_empty() {
            bail!("Say what you want to see.");
        }
        if prompt.chars().count() > MAX_PROMPT {
            bail!("The description is too long. {MAX_PROMPT} characters fit.");
        }
        let kind = self.effective_kind(photo.is_some());
        let pic_quality = if self.quality.trim().eq_ignore_ascii_case("best") { Quality::Best } else { Quality::Fast };
        let vid_quality = if self.quality.trim().eq_ignore_ascii_case("best") { animate::Quality::Best } else { animate::Quality::Fast };
        let length = match self.duration {
            2 => animate::Length::S2,
            5 => animate::Length::S5,
            _ => animate::Length::S3,
        };
        let shape = match self.shape.trim().to_ascii_lowercase().as_str() {
            "tall" => Shape::Tall,
            "portrait" => Shape::Portrait,
            "landscape" => Shape::Landscape,
            "wide" => Shape::Wide,
            _ => Shape::Square,
        };
        let seed = u64::from_str_radix(&library::new_key()[..8], 16).unwrap_or(42);
        let (task, source) = match kind.as_str() {
            "picture" => (Task::Picture(PictureChoices { prompt, shape, quality: pic_quality, seed, ..Default::default() }), None),
            "edit" => {
                let src = photo.context("The photo didn't arrive. Send it again.")?;
                let edit_mask = if self.mask {
                    Some(mask.context("The mask didn't arrive. Send it again.")?)
                } else {
                    None
                };
                (Task::Edit(edit::Choices { prompt, quality: pic_quality, seed, mask: edit_mask, ..Default::default() }), Some(src))
            }
            "animate" => {
                let src = photo.context("The photo didn't arrive. Send it again.")?;
                (Task::Animate(animate::Choices { prompt, length, quality: vid_quality, seed, ..Default::default() }), Some(src))
            }
            "clip" => (Task::Clip(ClipChoices { prompt, shape, length, quality: vid_quality, seed, ..Default::default() }), None),
            _ => bail!("Unknown creation kind '{}'. Expected picture, edit, animate, or clip.", self.kind.trim()),
        };
        let is_clip = matches!(task, Task::Animate(_) | Task::Clip(_) | Task::Storyboard(_));
        let finish = Finish {
            scale: FinishScale::parse(&self.finish_scale).unwrap_or(FinishScale::Off),
            smooth: self.finish_smooth && is_clip,
            faces: self.finish_faces.then_some(crate::face::DEFAULT_STRENGTH),
        };
        let request = Request { task, source, group: None, finish, film: None };
        // The same check comes again before it is made. This one answers the phone at once.
        // Remote phone creation is always non-adult (adult_on = false), whatever Cubiculum's setting.
        studio::allowed(&request, &Lineage { imported: request.source.is_some(), ..Default::default() }, None, false)?;
        Ok(request)
    }
}

/// Why no pictures can be made here, if so.
pub fn why_not(config: &Config) -> Option<String> {
    match Comfy::find(&config.comfyui, &config.comfyui_models) {
        Err(e) => Some(format!("{e:#}")),
        Ok(c) => Some(c.missing()).filter(|m| !m.is_empty()).map(|m| format!("ComfyUI is missing the model for pictures: {}.", m.join(", "))),
    }
}

/// Why a specific Cubiculum task cannot run on this PC, if ComfyUI or its required models are missing.
pub fn why_not_task(config: &Config, task: &Task) -> Option<String> {
    match Comfy::find(&config.comfyui, &config.comfyui_models) {
        Err(e) => Some(format!("{e:#}")),
        Ok(c) => why_not_for(&c, task),
    }
}

/// Whether ComfyUI is installed with at least one usable model family (pictures/edits, Wan 2.2
/// animation, or Wan 2.2 text-to-video clips).
pub fn any_ready(config: &Config) -> bool {
    Comfy::find(&config.comfyui, &config.comfyui_models)
        .is_ok_and(|c| c.missing().is_empty() || c.wan_inventory().is_ready() || !c.clip_models().is_empty())
}

/// Why a specific Cubiculum task cannot run in `comfy`, if its required models are missing.
fn why_not_for(comfy: &Comfy, task: &Task) -> Option<String> {
    match task {
        Task::Picture(_) | Task::Edit(_) => {
            let m = comfy.missing();
            (!m.is_empty()).then(|| format!("ComfyUI is missing the model for pictures: {}.", m.join(", ")))
        }
        Task::Animate(_) => {
            let inv = comfy.wan_inventory();
            if inv.is_ready() {
                None
            } else {
                let detail = if inv.missing.is_empty() { "Wan 2.2 image-to-video models".into() } else { inv.missing.join(", ") };
                Some(format!("ComfyUI is missing the Wan 2.2 video model for animation: {detail}."))
            }
        }
        Task::Clip(_) => comfy
            .clip_models()
            .is_empty()
            .then(|| "ComfyUI is missing a Wan 2.2 video model (Fun VACE or TI2V-5B) for creating clips.".into()),
        _ => None,
    }
}

/// Makes it as Cubiculum would, for the one server of this PC or the other.
pub fn produce(config: &Config, tools: &Tools, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    let comfy = Comfy::find(&config.comfyui, &config.comfyui_models)?;
    if let Some(why) = why_not_for(&comfy, &request.task) {
        bail!("{why}");
    }
    let gallery = Gallery::open().context("APPDATA isn't set")?;
    let folder = Settings::load()?.folder();
    let scratch = job::scratch_dir(&config.work_dir);
    let _card = crate::vram::alone(cancel, report)?;
    let s = Studio { tools, comfy: Ok(&comfy), scratch: &scratch, gallery: &gallery, folder: &folder, adult: false };
    Ok(studio::run(&s, request, cancel, report)?.file)
}

pub fn store_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join("phone-pictures.json"))
}

static BUSY: AtomicUsize = AtomicUsize::new(0);

/// Whether this program has pictures for a phone to make.
pub fn busy() -> bool {
    BUSY.load(Ordering::Acquire) > 0
}

struct Busy;

impl Busy {
    fn begin() -> Self {
        BUSY.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, Ordering::AcqRel);
    }
}

/// An unfinished one, as it is kept on disk for after a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    from: Origin,
    request: Request,
    created_unix_ms: u64,
    #[serde(default)]
    error: Option<String>,
}

/// A staged photo or mask waiting for its `/api/v1/make` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Staged {
    from: Origin,
    path: PathBuf,
    #[serde(default)]
    staged_unix_ms: u64,
}

impl<'de> Deserialize<'de> for Staged {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            New {
                from: Origin,
                path: PathBuf,
                #[serde(default)]
                staged_unix_ms: u64,
            },
            Legacy(Origin, PathBuf),
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::New { from, path, staged_unix_ms } => Self { from, path, staged_unix_ms },
            Wire::Legacy(from, path) => Self { from, path, staged_unix_ms: 0 },
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct File {
    jobs: Vec<Saved>,
    /// Photos that arrived before the request they are for.
    photos: Vec<Staged>,
    /// Masks that arrived before the request they are for.
    masks: Vec<Staged>,
}

struct Job {
    id: u64,
    from: Origin,
    request: Request,
    created_unix_ms: u64,
    state: ItemState,
    progress: Progress,
    cancel: Cancel,
    error: Option<String>,
    file: Option<PathBuf>,
    size: Option<(u32, u32)>,
    bytes: Option<u64>,
    thumbnail: Option<Vec<u8>>,
}

impl Job {
    fn new(id: u64, s: Saved) -> Self {
        let state = if s.error.is_some() { ItemState::Failed } else { ItemState::Queued };
        Self { id, from: s.from, request: s.request, created_unix_ms: s.created_unix_ms, state, progress: Progress::default(), cancel: Cancel::default(), error: s.error, file: None, size: None, bytes: None, thumbnail: None }
    }

    fn snapshot(&self) -> ItemSnapshot {
        let is_clip = matches!(self.request.task, Task::Animate(_) | Task::Clip(_) | Task::Storyboard(_));
        let mut i = ItemSnapshot::placeholder(self.id, self.request.task.prompt().chars().take(80).collect(), IngestMode::DownloadOnly);
        i.kind = Some(if is_clip { Kind::Video } else { Kind::Image });
        i.state = self.state;
        i.stage = match self.state {
            ItemState::Queued => "Waiting its turn".into(),
            ItemState::Done => "Finished".into(),
            _ => self.progress.stage.clone(),
        };
        i.fraction = if self.state == ItemState::Done { Some(1.0) } else { self.progress.fraction };
        i.eta_secs = self.progress.eta.map(|d| d.as_secs());
        (i.width, i.height) = (self.size.map(|s| s.0), self.size.map(|s| s.1));
        (i.out_width, i.out_height) = (i.width, i.height);
        (i.file_bytes, i.out_bytes) = (self.bytes, self.bytes);
        let base = match &self.request.task {
            Task::Picture(_) => "Picture from text",
            Task::Edit(_) => "Changed photo",
            Task::Animate(_) => "Animated photo",
            Task::Clip(_) => "Clip from text",
            Task::Storyboard(_) => "Storyboard clip",
            _ => {
                if self.request.source.is_some() {
                    "Changed photo"
                } else {
                    "Picture from text"
                }
            }
        };
        let finish_text = self.request.finish.summary(is_clip);
        i.summary = if finish_text.is_empty() { base.into() } else { format!("{base} · {finish_text}") };
        i.error = self.error.clone();
        i.has_thumbnail = self.thumbnail.is_some();
        i.has_output = self.state == ItemState::Done && self.file.as_deref().is_some_and(Path::is_file);
        i.output_name = self.file.as_deref().filter(|_| i.has_output).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
        i.created_unix_ms = self.created_unix_ms;
        i.key = Some(self.from.key.clone());
        i.phone = Some(self.from.tag());
        i
    }
}

/// How long a cancelled upload's origin is remembered so a racing mask/photo upload is discarded.
const CANCELLED_REMEMBERED: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    jobs: Vec<Job>,
    photos: Vec<Staged>,
    masks: Vec<Staged>,
    cancelled_staged: Vec<(Origin, Instant)>,
    listeners: Vec<Sender<QueueEvent>>,
    next: u64,
    /// A thread is making them.
    working: bool,
    stopping: bool,
}

/// What phones asked this PC to make.
pub struct Makes {
    store: Option<Store>,
    upload_dir: Option<PathBuf>,
    state: Mutex<State>,
}

impl Makes {
    /// With what is left from before, if it is kept in `file`.
    pub fn open(file: Option<PathBuf>, upload_dir: Option<PathBuf>) -> Arc<Self> {
        let store = file.map(Store::at);
        let kept: File = store.as_ref().and_then(|s| s.read().map_err(|e| tracing::warn!("{e:#}")).ok()).unwrap_or_default();
        let mut state = State { photos: kept.photos, masks: kept.masks, ..State::default() };
        for s in kept.jobs {
            state.jobs.push(Job::new(FIRST_ID + state.next, s));
            state.next += 1;
        }
        Arc::new(Self { store, upload_dir, state: Mutex::new(state) })
    }

    /// Removes an uploaded source photo or mask if it lives inside our upload or temp directory.
    fn cleanup_temp_file(&self, path: Option<&Path>) {
        let Some(p) = path else { return };
        let in_upload = self.upload_dir.as_deref().is_some_and(|d| p.starts_with(d));
        let in_temp = p.starts_with(std::env::temp_dir());
        if in_upload || in_temp {
            let _ = std::fs::remove_file(p);
        }
    }

    fn cleanup_request_files(&self, request: &Request) {
        self.cleanup_temp_file(request.source.as_deref());
        self.cleanup_temp_file(request.task.mask());
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, st: &State) {
        let Some(store) = &self.store else { return };
        let now = File {
            jobs: st.jobs.iter().filter(|j| j.state != ItemState::Done).map(|j| Saved { from: j.from.clone(), request: j.request.clone(), created_unix_ms: j.created_unix_ms, error: j.error.clone() }).collect(),
            photos: st.photos.clone(),
            masks: st.masks.clone(),
        };
        if let Err(e) = store.change(|f: &mut File| *f = now) {
            tracing::warn!("what phones asked for was not kept: {e:#}");
        }
    }

    fn tell(st: &mut State, event: QueueEvent) {
        st.listeners.retain(|l| l.send(event.clone()).is_ok());
    }

    /// Changes one and tells the phones. `None`: it is gone.
    fn change<R>(&self, id: u64, f: impl FnOnce(&mut Job) -> R) -> Option<R> {
        let mut st = self.lock();
        let j = st.jobs.iter_mut().find(|j| j.id == id)?;
        let r = f(j);
        let item = Box::new(j.snapshot());
        Self::tell(&mut st, QueueEvent::Updated { item });
        Some(r)
    }

    pub fn owns(id: u64) -> bool {
        id >= FIRST_ID
    }

    pub fn items(&self) -> Vec<ItemSnapshot> {
        self.lock().jobs.iter().map(Job::snapshot).collect()
    }

    pub fn subscribe(&self) -> Receiver<QueueEvent> {
        let (tx, rx) = channel();
        self.subscribe_into(tx);
        rx
    }

    pub fn subscribe_into(&self, tx: Sender<QueueEvent>) {
        self.lock().listeners.push(tx);
    }

    fn prune_cancelled_staged(st: &mut State) {
        st.cancelled_staged.retain(|(_, at)| at.elapsed() < CANCELLED_REMEMBERED);
    }

    fn prune_finished(st: &mut State) -> Vec<Request> {
        let mut done = st.jobs.iter().filter(|j| j.state == ItemState::Done).count();
        let mut failed = st.jobs.iter().filter(|j| j.state == ItemState::Failed).count();
        let mut gone = Vec::new();
        let mut evicted_reqs = Vec::new();
        st.jobs.retain(|j| {
            let drop_done = j.state == ItemState::Done && done > LISTED;
            let drop_failed = j.state == ItemState::Failed && failed > LISTED;
            if drop_done {
                done -= 1;
                gone.push(j.id);
                false
            } else if drop_failed {
                failed -= 1;
                gone.push(j.id);
                evicted_reqs.push(j.request.clone());
                false
            } else {
                true
            }
        });
        for id in gone {
            Self::tell(st, QueueEvent::Removed { id });
        }
        evicted_reqs
    }

    /// Keeps a photo until its request comes, deleting any displaced photo for the same origin.
    pub fn photo_arrived(&self, from: Origin, file: PathBuf) -> ItemSnapshot {
        let mut displaced = Vec::new();
        let mut st = self.lock();
        Self::prune_cancelled_staged(&mut st);
        if st.cancelled_staged.iter().any(|(o, _)| *o == from) {
            drop(st);
            let _ = std::fs::remove_file(file);
            return Self::photo_item(&from);
        }
        st.photos.retain(|s| {
            if s.from == from {
                if s.path != file {
                    displaced.push(s.path.clone());
                }
                false
            } else {
                true
            }
        });
        st.photos.push(Staged { from: from.clone(), path: file, staged_unix_ms: crate::queue::now_unix_ms() });
        self.save(&st);
        drop(st);
        for old in displaced {
            let _ = std::fs::remove_file(old);
        }
        Self::photo_item(&from)
    }

    /// The answer to a photo: there is no item before its request.
    fn photo_item(from: &Origin) -> ItemSnapshot {
        let mut i = ItemSnapshot::placeholder(0, "Photo".into(), IngestMode::DownloadOnly);
        i.kind = Some(Kind::Image);
        i.state = ItemState::Analysing;
        (i.key, i.phone) = (Some(from.key.clone()), Some(from.tag()));
        i
    }

    /// What to answer when this phone sends a photo again whose arrival it didn't hear of.
    pub fn photo_here(&self, from: &Origin) -> Option<ItemSnapshot> {
        self.lock().photos.iter().any(|s| s.from == *from && s.path.is_file()).then(|| Self::photo_item(from))
    }

    /// The phone changed its mind before it asked.
    pub fn forget_photo(&self, from: &Origin) {
        let mut st = self.lock();
        let Some(n) = st.photos.iter().position(|s| s.from == *from) else { return };
        let staged = st.photos.remove(n);
        self.save(&st);
        drop(st);
        let _ = std::fs::remove_file(staged.path);
    }

    /// Keeps a mask PNG until its edit request comes, deleting any displaced mask for the same origin.
    pub fn stage_mask(&self, from: Origin, file: PathBuf) {
        let mut displaced = Vec::new();
        let mut st = self.lock();
        Self::prune_cancelled_staged(&mut st);
        if st.cancelled_staged.iter().any(|(o, _)| *o == from) {
            drop(st);
            let _ = std::fs::remove_file(file);
            return;
        }
        st.masks.retain(|s| {
            if s.from == from {
                if s.path != file {
                    displaced.push(s.path.clone());
                }
                false
            } else {
                true
            }
        });
        st.masks.push(Staged { from, path: file, staged_unix_ms: crate::queue::now_unix_ms() });
        self.save(&st);
        drop(st);
        for old in displaced {
            let _ = std::fs::remove_file(old);
        }
    }

    /// Pops and returns a staged mask for `from`, if it still exists on disk.
    pub fn take_mask(&self, from: &Origin) -> Option<PathBuf> {
        let mut st = self.lock();
        let n = st.masks.iter().position(|s| s.from == *from)?;
        let staged = st.masks.remove(n);
        self.save(&st);
        Some(staged.path).filter(|p| p.is_file())
    }

    /// Removes any staged mask for `from` from state and disk.
    pub fn forget_mask(&self, from: &Origin) {
        let mut st = self.lock();
        let Some(n) = st.masks.iter().position(|s| s.from == *from) else { return };
        let staged = st.masks.remove(n);
        self.save(&st);
        drop(st);
        let _ = std::fs::remove_file(staged.path);
    }

    /// Cancels an in-flight staged upload (`DELETE /api/v1/ingest/piece`), cleaning up any
    /// staged photo/mask and discarding racing photo/mask uploads for the same origin.
    pub fn cancel_staged(&self, from: &Origin) {
        let mut removed = Vec::new();
        let mut st = self.lock();
        Self::prune_cancelled_staged(&mut st);
        st.cancelled_staged.retain(|(o, _)| o != from);
        st.cancelled_staged.push((from.clone(), Instant::now()));
        let mut changed = false;
        st.photos.retain(|s| {
            if s.from == *from {
                removed.push(s.path.clone());
                changed = true;
                false
            } else {
                true
            }
        });
        st.masks.retain(|s| {
            if s.from == *from {
                removed.push(s.path.clone());
                changed = true;
                false
            } else {
                true
            }
        });
        if changed {
            self.save(&st);
        }
        drop(st);
        for path in removed {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Sweeps staged photos and masks older than `max_age` (or missing on disk).
    pub fn sweep_stale(&self, max_age: Duration) {
        let now_ms = crate::queue::now_unix_ms();
        let max_ms = max_age.as_millis() as u64;
        let is_stale = |s: &Staged| -> bool {
            if !s.path.is_file() {
                return true;
            }
            if s.staged_unix_ms > 0 {
                now_ms.saturating_sub(s.staged_unix_ms) > max_ms
            } else {
                std::fs::metadata(&s.path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age > max_age)
            }
        };
        let mut to_delete = Vec::new();
        let mut st = self.lock();
        let before = st.photos.len() + st.masks.len();
        st.photos.retain(|s| {
            if is_stale(s) {
                to_delete.push(s.path.clone());
                false
            } else {
                true
            }
        });
        st.masks.retain(|s| {
            if is_stale(s) {
                to_delete.push(s.path.clone());
                false
            } else {
                true
            }
        });
        if st.photos.len() + st.masks.len() != before {
            self.save(&st);
        }
        drop(st);
        for path in to_delete {
            self.cleanup_temp_file(Some(&path));
        }
    }

    /// Takes a phone's wish. The error says why not.
    pub fn ask(self: &Arc<Self>, backend: &Arc<dyn CompanionBackend>, from: Origin, wanted: &Wanted) -> Result<ItemSnapshot> {
        if let Some(j) = self.lock().jobs.iter().find(|j| j.from == from) {
            return Ok(j.snapshot());
        }
        let photo = if wanted.needs_photo() {
            Some(
                self.lock()
                    .photos
                    .iter()
                    .find(|s| s.from == from)
                    .map(|s| s.path.clone())
                    .filter(|p| p.is_file())
                    .context("The photo didn't arrive. Send it again.")?,
            )
        } else {
            None
        };
        let wants_edit_mask = wanted.mask && wanted.effective_kind(photo.is_some()) == "edit";
        let mask = if wants_edit_mask {
            Some(
                self.lock()
                    .masks
                    .iter()
                    .find(|s| s.from == from)
                    .map(|s| s.path.clone())
                    .filter(|p| p.is_file())
                    .context("The mask didn't arrive. Send it again.")?,
            )
        } else {
            None
        };
        let request = match wanted.request(photo, mask) {
            Ok(req) => req,
            Err(e) => {
                self.forget_photo(&from);
                self.forget_mask(&from);
                return Err(e);
            }
        };
        if let Some(why) = backend.why_not_for_task(&request.task) {
            self.forget_photo(&from);
            self.forget_mask(&from);
            bail!("{why}");
        }
        let mut unused_files = Vec::new();
        let mut st = self.lock();
        if let Some(j) = st.jobs.iter().find(|j| j.from == from) {
            return Ok(j.snapshot());
        }
        let used_source = request.source.clone();
        let used_mask = request.task.mask().map(Path::to_path_buf);
        let id = FIRST_ID + st.next;
        st.next += 1;
        let job = Job::new(id, Saved { from: from.clone(), request, created_unix_ms: crate::queue::now_unix_ms(), error: None });
        let item = job.snapshot();
        st.jobs.push(job);
        st.photos.retain(|s| {
            if s.from == from {
                if used_source.as_ref() != Some(&s.path) {
                    unused_files.push(s.path.clone());
                }
                false
            } else {
                true
            }
        });
        st.masks.retain(|s| {
            if s.from == from {
                if used_mask.as_ref() != Some(&s.path) {
                    unused_files.push(s.path.clone());
                }
                false
            } else {
                true
            }
        });
        self.save(&st);
        Self::tell(&mut st, QueueEvent::Updated { item: Box::new(item.clone()) });
        drop(st);
        for unused in unused_files {
            self.cleanup_temp_file(Some(&unused));
        }
        self.kick(backend);
        Ok(item)
    }

    /// Goes to work, unless it is at it.
    pub fn kick(self: &Arc<Self>, backend: &Arc<dyn CompanionBackend>) {
        let mut st = self.lock();
        if st.working || st.stopping || !st.jobs.iter().any(|j| j.state == ItemState::Queued) {
            return;
        }
        st.working = true;
        drop(st);
        let (me, backend, busy) = (Arc::clone(self), Arc::clone(backend), Busy::begin());
        let spawned = std::thread::Builder::new().name("upscaler-make".into()).spawn(move || {
            let _busy = busy;
            while me.next(&*backend) {}
        });
        if let Err(e) = spawned {
            tracing::warn!("nothing can be made for the phone: {e}");
            self.lock().working = false;
        }
    }

    /// Makes the oldest that waits. False when there is none.
    fn next(&self, backend: &dyn CompanionBackend) -> bool {
        let (id, from, request, cancel) = {
            let mut st = self.lock();
            let stopping = st.stopping;
            let Some(j) = st.jobs.iter_mut().find(|j| j.state == ItemState::Queued).filter(|_| !stopping) else {
                st.working = false;
                return false;
            };
            (j.state, j.error, j.progress, j.cancel) = (ItemState::Working, None, Progress { stage: "Starting".into(), ..Progress::default() }, Cancel::default());
            let (job, item) = ((j.id, j.from.clone(), j.request.clone(), j.cancel.clone()), Box::new(j.snapshot()));
            Self::tell(&mut st, QueueEvent::Updated { item });
            job
        };
        let made = backend.make_picture(&request, &cancel, &mut |p| {
            self.change(id, |j| j.progress = p);
        });
        let read = made.as_ref().ok().and_then(|file| {
            let tools = backend.tools()?;
            library::record(&from, None, file, &tools);
            let media = Media::probe(&tools, file).ok()?;
            Some(((media.video.width, media.video.height), crate::queue::make_thumbnail_png(&tools, &media).ok()))
        });
        let stopping = self.lock().stopping;
        let finished_ok = made.is_ok();
        self.change(id, |j| match made {
            Ok(file) => {
                (j.size, j.thumbnail) = read.map_or((None, None), |(s, t)| (Some(s), t));
                j.bytes = std::fs::metadata(&file).ok().map(|m| m.len());
                (j.state, j.file, j.progress) = (ItemState::Done, Some(file), Progress::default());
            }
            // It goes on after the restart.
            Err(e) if e.is::<Cancelled>() && stopping => (j.state, j.progress) = (ItemState::Queued, Progress::default()),
            Err(e) => {
                j.error = Some(if e.is::<Cancelled>() { "Cancelled".into() } else { format!("{e:#}") });
                (j.state, j.progress) = (ItemState::Failed, Progress::default());
            }
        });
        if finished_ok {
            self.cleanup_request_files(&request);
        }
        let evicted = {
            let mut st = self.lock();
            let evicted = Self::prune_finished(&mut st);
            self.save(&st);
            evicted
        };
        for req in evicted {
            self.cleanup_request_files(&req);
        }
        true
    }

    pub fn cancel(&self, id: u64) -> Result<()> {
        let to_clean = {
            let mut st = self.lock();
            let j = st.jobs.iter_mut().find(|j| j.id == id).context("not found")?;
            let mut queued_req = None;
            match j.state {
                ItemState::Queued => {
                    j.state = ItemState::Failed;
                    j.error = Some("Cancelled".into());
                    queued_req = Some(j.request.clone());
                }
                ItemState::Working => j.cancel.cancel(),
                _ => {}
            }
            let item = Box::new(j.snapshot());
            Self::tell(&mut st, QueueEvent::Updated { item });
            let mut evicted = Self::prune_finished(&mut st);
            self.save(&st);
            if let Some(req) = queued_req {
                evicted.push(req);
            }
            evicted
        };
        for req in to_clean {
            self.cleanup_request_files(&req);
        }
        Ok(())
    }

    /// Again, after it failed or was cancelled.
    pub fn retry(self: &Arc<Self>, backend: &Arc<dyn CompanionBackend>, id: u64) -> Result<ItemSnapshot> {
        let item = self
            .change(id, |j| {
                if j.state == ItemState::Failed {
                    (j.state, j.error) = (ItemState::Queued, None);
                }
                j.snapshot()
            })
            .context("not found")?;
        self.save(&self.lock());
        self.kick(backend);
        Ok(item)
    }

    /// Takes it off the list. What was made stays; any temporary uploaded source photo or mask is cleaned up.
    pub fn remove(&self, id: u64) -> Result<()> {
        let removed = {
            let mut st = self.lock();
            let n = st.jobs.iter().position(|j| j.id == id).context("not found")?;
            let job = st.jobs.remove(n);
            job.cancel.cancel();
            self.save(&st);
            Self::tell(&mut st, QueueEvent::Removed { id });
            job.request
        };
        self.cleanup_request_files(&removed);
        Ok(())
    }

    pub fn thumbnail(&self, id: u64) -> Option<Vec<u8>> {
        self.lock().jobs.iter().find(|j| j.id == id)?.thumbnail.clone()
    }

    pub fn file(&self, id: u64) -> Option<PathBuf> {
        self.lock().jobs.iter().find(|j| j.id == id)?.file.clone().filter(|p| p.is_file())
    }

    /// Stops the running one, which goes on after the next start, and waits a moment for it.
    pub fn stop(&self) {
        {
            let mut st = self.lock();
            st.stopping = true;
            for j in st.jobs.iter().filter(|j| j.state == ItemState::Working) {
                j.cancel.cancel();
            }
        }
        let since = Instant::now();
        while self.lock().working && since.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(prompt: &str, photo: Option<&str>) -> Result<Request> {
        Wanted { prompt: prompt.into(), shape: "wide".into(), quality: "best".into(), photo: photo.is_some(), ..Default::default() }.request(photo.map(PathBuf::from), None)
    }

    #[test]
    fn a_wish_becomes_a_picture_or_an_edit() {
        let r = wanted(" a lighthouse ", None).unwrap();
        let Task::Picture(c) = &r.task else { panic!("{r:?}") };
        assert_eq!((c.prompt.as_str(), c.shape, c.quality, r.source), ("a lighthouse", Shape::Wide, Quality::Best, None));
        let r = wanted("make it snow", Some("photo.jpg")).unwrap();
        assert!(matches!(&r.task, Task::Edit(c) if c.prompt == "make it snow" && c.lora.is_none() && c.mask.is_none()) && r.source.is_some());
        assert!(wanted("  ", None).is_err() && wanted(&"a".repeat(MAX_PROMPT + 1), None).is_err());
    }

    #[test]
    fn wanted_parses_all_kinds_masks_and_finish_options() {
        // Edit with mask + finish (smooth ignored for pictures).
        let w: Wanted = serde_json::from_str(
            r#"{"kind":"edit","prompt":"replace hat","photo":true,"mask":true,"finish_scale":"4k","finish_smooth":true,"finish_faces":true}"#,
        )
        .unwrap();
        let r = w.request(Some("in.jpg".into()), Some("mask.png".into())).unwrap();
        let Task::Edit(c) = &r.task else { panic!("{r:?}") };
        assert_eq!(c.mask.as_deref(), Some(Path::new("mask.png")));
        assert_eq!(r.source.as_deref(), Some(Path::new("in.jpg")));
        assert_eq!(r.finish, Finish { scale: FinishScale::Uhd4k, smooth: false, faces: Some(crate::face::DEFAULT_STRENGTH) });

        // Animate with duration 2s, 3s (default), 5s + smooth enabled.
        for (dur, expected_len) in [(2, animate::Length::S2), (0, animate::Length::S3), (3, animate::Length::S3), (5, animate::Length::S5)] {
            let w = Wanted {
                kind: "animate".into(),
                prompt: "clouds drift".into(),
                quality: "best".into(),
                duration: dur,
                photo: true,
                finish_scale: "hd".into(),
                finish_smooth: true,
                finish_faces: false,
                ..Default::default()
            };
            let r = w.request(Some("in.jpg".into()), None).unwrap();
            let Task::Animate(c) = &r.task else { panic!("{r:?}") };
            assert_eq!((c.length, c.quality), (expected_len, animate::Quality::Best));
            assert_eq!(r.finish, Finish { scale: FinishScale::Hd, smooth: true, faces: None });
        }
        // Animate without photo is rejected.
        assert!(Wanted { kind: "animate".into(), prompt: "clouds drift".into(), ..Default::default() }.request(None, None).is_err());

        // Text-to-video clip with shape & duration.
        let w: Wanted = serde_json::from_str(r#"{"kind":"clip","prompt":"waves crashing","shape":"portrait","duration":5,"finish_scale":"1080p","finish_smooth":true}"#).unwrap();
        let r = w.request(None, None).unwrap();
        let Task::Clip(c) = &r.task else { panic!("{r:?}") };
        assert_eq!((c.prompt.as_str(), c.shape, c.length, c.quality), ("waves crashing", Shape::Portrait, animate::Length::S5, animate::Quality::Fast));
        assert!(r.source.is_none());
        assert_eq!(r.finish, Finish { scale: FinishScale::Hd, smooth: true, faces: None });

        // Unknown kind fails cleanly.
        assert!(Wanted { kind: "sculpture".into(), prompt: "marble".into(), ..Default::default() }.request(None, None).is_err());

        // Legacy JSON without `kind` still works for both picture and edit.
        let legacy: Wanted = serde_json::from_str(r#"{"prompt":"a tree"}"#).unwrap();
        assert!(matches!(legacy.request(None, None).unwrap().task, Task::Picture(_)));
        let legacy_edit: Wanted = serde_json::from_str(r#"{"prompt":"add snow","photo":true}"#).unwrap();
        assert!(matches!(legacy_edit.request(Some("p.jpg".into()), None).unwrap().task, Task::Edit(_)));
    }

    #[test]
    fn nothing_adult_is_made_for_a_phone() {
        use crate::studio::content::{NOT_IMPORTED, TURNED_OFF};
        let no = |p: &str, photo| wanted(p, photo).unwrap_err().to_string();
        assert_eq!(no("a nude woman", None), TURNED_OFF);
        assert_eq!(no("remove her clothes", Some("photo.jpg")), NOT_IMPORTED);
        // Less than nude, but still not with somebody's photo.
        assert_eq!(no("put her in a bikini", Some("photo.jpg")), NOT_IMPORTED);
        assert!(wanted("put a hat on her", Some("photo.jpg")).is_ok());
        // Clips and animations from a phone also block adult content.
        assert_eq!(Wanted { kind: "clip".into(), prompt: "a nude dancer".into(), ..Default::default() }.request(None, None).unwrap_err().to_string(), TURNED_OFF);
        assert_eq!(Wanted { kind: "animate".into(), prompt: "remove her clothes".into(), photo: true, ..Default::default() }.request(Some("p.jpg".into()), None).unwrap_err().to_string(), NOT_IMPORTED);
    }

    #[test]
    fn staged_masks_replace_and_clean_up() {
        let dir = std::env::temp_dir().join(format!("upscaler-make-mask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let makes = Makes::open(Some(dir.join("makes.json")), Some(dir.clone()));
        let origin = Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-1111111111111111".into() };
        let m1 = dir.join("m1.png");
        let m2 = dir.join("m2.png");
        std::fs::write(&m1, b"mask1").unwrap();
        std::fs::write(&m2, b"mask2").unwrap();

        makes.stage_mask(origin.clone(), m1.clone());
        assert!(m1.is_file());
        makes.stage_mask(origin.clone(), m2.clone());
        assert!(!m1.exists(), "displaced mask should be removed");
        assert!(m2.is_file());
        assert_eq!(makes.take_mask(&origin), Some(m2.clone()));
        assert_eq!(makes.take_mask(&origin), None);

        makes.stage_mask(origin.clone(), m2.clone());
        makes.forget_mask(&origin);
        assert!(!m2.exists(), "forgotten mask should be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_staged_blocks_racing_mask_and_sweep_stale_removes_old_files() {
        let dir = std::env::temp_dir().join(format!("upscaler-make-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let makes = Makes::open(Some(dir.join("makes.json")), Some(dir.clone()));

        // 1) Racing mask upload after cancel_staged is immediately discarded.
        let cancelled = Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-cancel111111111".into() };
        makes.cancel_staged(&cancelled);
        let late_mask = dir.join("late.png");
        std::fs::write(&late_mask, b"late").unwrap();
        makes.stage_mask(cancelled.clone(), late_mask.clone());
        assert!(!late_mask.exists(), "mask arriving after cancel_staged must be deleted");
        assert!(makes.take_mask(&cancelled).is_none());

        // 2) Stale staged photo and mask are swept while fresh ones stay.
        let old_origin = Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-old111111111111".into() };
        let new_origin = Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-new111111111111".into() };
        let old_photo = dir.join("old.jpg");
        let new_photo = dir.join("new.jpg");
        std::fs::write(&old_photo, b"old").unwrap();
        std::fs::write(&new_photo, b"new").unwrap();
        makes.photo_arrived(old_origin.clone(), old_photo.clone());
        makes.photo_arrived(new_origin.clone(), new_photo.clone());
        // Age only the old entry.
        {
            let mut st = makes.lock();
            if let Some(s) = st.photos.iter_mut().find(|s| s.from == old_origin) {
                s.staged_unix_ms = 1;
            }
        }
        makes.sweep_stale(Duration::from_secs(60));
        assert!(!old_photo.exists(), "stale photo must be deleted");
        assert!(new_photo.is_file(), "fresh photo must stay");
        assert!(makes.photo_here(&old_origin).is_none());
        assert!(makes.photo_here(&new_origin).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_jobs_are_capped_and_cancelled_queued_job_cleans_temp_files() {
        let dir = std::env::temp_dir().join(format!("upscaler-make-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let makes = Makes::open(Some(dir.join("makes.json")), Some(dir.clone()));

        // Seed LISTED + 5 failed jobs with temp source files and trigger prune via cancel on a queued job.
        let mut temp_files = Vec::new();
        {
            let mut st = makes.lock();
            for i in 0..(LISTED + 5) {
                let p = dir.join(format!("src-{i}.jpg"));
                std::fs::write(&p, b"img").unwrap();
                temp_files.push(p.clone());
                let req = Request {
                    task: Task::Edit(edit::Choices { prompt: format!("p{i}"), ..Default::default() }),
                    source: Some(p),
                    group: None,
                    finish: Finish::default(),
                    film: None,
                };
                let id = FIRST_ID + st.next;
                st.next += 1;
                st.jobs.push(Job::new(
                    id,
                    Saved {
                        from: Origin { phone: "phone-aaaaaaaaaaaa".into(), key: format!("key-{i:016}") },
                        request: req,
                        created_unix_ms: i as u64,
                        error: Some("boom".into()),
                    },
                ));
            }
            // Add one queued job with source + mask to cancel.
            let q_src = dir.join("queued-src.jpg");
            let q_mask = dir.join("queued-mask.png");
            std::fs::write(&q_src, b"qsrc").unwrap();
            std::fs::write(&q_mask, b"qmask").unwrap();
            let req = Request {
                task: Task::Edit(edit::Choices { prompt: "cancel me".into(), mask: Some(q_mask), ..Default::default() }),
                source: Some(q_src),
                group: None,
                finish: Finish::default(),
                film: None,
            };
            let id = FIRST_ID + st.next;
            st.next += 1;
            st.jobs.push(Job::new(
                id,
                Saved { from: Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-queued000000000".into() }, request: req, created_unix_ms: 999, error: None },
            ));
        }
        let queued_id = makes.items().last().unwrap().id;
        makes.cancel(queued_id).unwrap();

        assert!(!dir.join("queued-src.jpg").exists(), "cancelled queued source must be deleted");
        assert!(!dir.join("queued-mask.png").exists(), "cancelled queued mask must be deleted");
        let failed_count = makes.items().iter().filter(|i| i.state == ItemState::Failed).count();
        assert_eq!(failed_count, LISTED, "failed jobs must be capped at LISTED");
        for evicted in &temp_files[..6] {
            assert!(!evicted.exists(), "evicted failed job's temp file {} should be deleted", evicted.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_checks_task_specific_models_not_picture_models() {
        struct VideoOnlyBackend;
        impl CompanionBackend for VideoOnlyBackend {
            fn make_picture(&self, _: &Request, _: &Cancel, _: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
                bail!("not run")
            }
            fn why_no_pictures(&self) -> Option<String> {
                Some("missing Qwen-Image".into())
            }
            fn why_not_for_task(&self, task: &Task) -> Option<String> {
                match task {
                    Task::Picture(_) | Task::Edit(_) => Some("missing Qwen-Image".into()),
                    Task::Clip(_) => None,
                    _ => Some("missing Wan I2V".into()),
                }
            }
            fn makes_file(&self) -> Option<PathBuf> {
                None
            }
            fn health(&self) -> crate::queue::HealthSnapshot {
                unimplemented!()
            }
            fn link_info(&self, _: &str) -> Result<crate::fetch::LinkInfo> {
                unimplemented!()
            }
            fn items(&self) -> Vec<ItemSnapshot> {
                vec![]
            }
            fn ingest_link(&self, _: String, _: IngestMode, _: crate::options::Wish, _: Option<Origin>) -> Result<ItemSnapshot> {
                unimplemented!()
            }
            fn ingest_file(&self, _: PathBuf, _: IngestMode, _: crate::options::Wish, _: Option<Origin>) -> Result<ItemSnapshot> {
                unimplemented!()
            }
            fn ingest_watched(&self, _: PathBuf, _: PathBuf, _: crate::options::Wish) -> Result<()> {
                Ok(())
            }
            fn playlist(&self, _: &str, _: usize) -> Result<crate::fetch::Playlist> {
                unimplemented!()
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
                channel().1
            }
            fn download_dir(&self) -> PathBuf {
                std::env::temp_dir()
            }
            fn tools(&self) -> Option<Tools> {
                None
            }
        }

        let backend: Arc<dyn CompanionBackend> = Arc::new(VideoOnlyBackend);
        let makes = Makes::open(None, None);
        // Picture request is rejected because Qwen-Image is missing.
        let pic_err = makes
            .ask(&backend, Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-pic000000000000".into() }, &Wanted { kind: "picture".into(), prompt: "a cat".into(), ..Default::default() })
            .unwrap_err();
        assert!(pic_err.to_string().contains("Qwen-Image"));

        // Clip request is accepted even though picture models are missing!
        let clip_item = makes
            .ask(&backend, Origin { phone: "phone-aaaaaaaaaaaa".into(), key: "key-clip00000000000".into() }, &Wanted { kind: "clip".into(), prompt: "waves".into(), ..Default::default() })
            .unwrap();
        assert!(Makes::owns(clip_item.id));
        makes.stop();
    }
}
