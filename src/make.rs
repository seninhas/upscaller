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

use crate::comfy::Comfy;
use crate::config::Config;
use crate::create::{PictureChoices, Shape};
use crate::edit::{self, Quality};
use crate::job::{self, Cancel, Cancelled, Progress};
use crate::library::{self, Origin};
use crate::media::{Kind, Media};
use crate::queue::{CompanionBackend, IngestMode, ItemSnapshot, ItemState, QueueEvent};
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
    pub prompt: String,
    pub shape: String,
    pub quality: String,
    /// It sent a photo to change, under the same key.
    pub photo: bool,
}

impl Wanted {
    fn request(&self, photo: Option<PathBuf>) -> Result<Request> {
        let prompt = self.prompt.trim().to_string();
        if prompt.is_empty() {
            bail!("Say what you want to see.");
        }
        if prompt.chars().count() > MAX_PROMPT {
            bail!("The description is too long. {MAX_PROMPT} characters fit.");
        }
        let quality = if self.quality.eq_ignore_ascii_case("best") { Quality::Best } else { Quality::Fast };
        let seed = u64::from_str_radix(&library::new_key()[..8], 16).unwrap_or(42);
        let task = match photo {
            Some(_) => Task::Edit(edit::Choices { prompt, quality, seed, ..Default::default() }),
            None => {
                let shape = match self.shape.to_ascii_lowercase().as_str() {
                    "tall" => Shape::Tall,
                    "portrait" => Shape::Portrait,
                    "landscape" => Shape::Landscape,
                    "wide" => Shape::Wide,
                    _ => Shape::Square,
                };
                Task::Picture(PictureChoices { prompt, shape, quality, seed, ..Default::default() })
            }
        };
        let request = Request { task, source: photo, group: None };
        // The same check comes again before it is made. This one answers the phone at once.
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

/// Makes it as Cubiculum would, for the one server of this PC or the other.
pub fn produce(config: &Config, tools: &Tools, request: &Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    let comfy = Comfy::find(&config.comfyui, &config.comfyui_models)?;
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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct File {
    jobs: Vec<Saved>,
    /// Photos that arrived before the request they are for.
    photos: Vec<(Origin, PathBuf)>,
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
        let mut i = ItemSnapshot::placeholder(self.id, self.request.task.prompt().chars().take(80).collect(), IngestMode::DownloadOnly);
        i.kind = Some(Kind::Image);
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
        i.summary = if self.request.source.is_some() { "Changed photo" } else { "Picture from text" }.into();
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

#[derive(Default)]
struct State {
    jobs: Vec<Job>,
    photos: Vec<(Origin, PathBuf)>,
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
        let mut state = State { photos: kept.photos, ..State::default() };
        for s in kept.jobs {
            state.jobs.push(Job::new(FIRST_ID + state.next, s));
            state.next += 1;
        }
        Arc::new(Self { store, upload_dir, state: Mutex::new(state) })
    }

    /// Removes an uploaded source photo if it lives inside our upload or temp directory.
    fn cleanup_source(&self, source: Option<&Path>) {
        let Some(p) = source else { return };
        let in_upload = self.upload_dir.as_deref().is_some_and(|d| p.starts_with(d));
        let in_temp = p.starts_with(std::env::temp_dir());
        if in_upload || in_temp {
            let _ = std::fs::remove_file(p);
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, st: &State) {
        let Some(store) = &self.store else { return };
        let now = File {
            jobs: st.jobs.iter().filter(|j| j.state != ItemState::Done).map(|j| Saved { from: j.from.clone(), request: j.request.clone(), created_unix_ms: j.created_unix_ms, error: j.error.clone() }).collect(),
            photos: st.photos.clone(),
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

    /// Keeps a photo until its request comes, deleting any displaced photo for the same origin.
    pub fn photo_arrived(&self, from: Origin, file: PathBuf) -> ItemSnapshot {
        let mut displaced = Vec::new();
        let mut st = self.lock();
        st.photos.retain(|(o, p)| {
            if *o == from {
                if *p != file {
                    displaced.push(p.clone());
                }
                false
            } else {
                true
            }
        });
        st.photos.push((from.clone(), file));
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
        self.lock().photos.iter().any(|(o, p)| o == from && p.is_file()).then(|| Self::photo_item(from))
    }

    /// The phone changed its mind before it asked.
    pub fn forget_photo(&self, from: &Origin) {
        let mut st = self.lock();
        let Some(n) = st.photos.iter().position(|(o, _)| o == from) else { return };
        let (_, file) = st.photos.remove(n);
        self.save(&st);
        let _ = std::fs::remove_file(file);
    }

    /// Takes a phone's wish. The error says why not.
    pub fn ask(self: &Arc<Self>, backend: &Arc<dyn CompanionBackend>, from: Origin, wanted: &Wanted) -> Result<ItemSnapshot> {
        let photo = if wanted.photo {
            Some(self.lock().photos.iter().find(|(o, _)| *o == from).map(|(_, p)| p.clone()).filter(|p| p.is_file()).context("The photo didn't arrive. Send it again.")?)
        } else {
            None
        };
        let request = match wanted.request(photo) {
            Ok(req) => req,
            Err(e) => {
                if wanted.photo {
                    self.forget_photo(&from);
                }
                return Err(e);
            }
        };
        if let Some(why) = backend.why_no_pictures() {
            if wanted.photo {
                self.forget_photo(&from);
            }
            bail!("{why}");
        }
        let mut st = self.lock();
        if let Some(j) = st.jobs.iter().find(|j| j.from == from) {
            return Ok(j.snapshot());
        }
        let id = FIRST_ID + st.next;
        st.next += 1;
        let job = Job::new(id, Saved { from: from.clone(), request, created_unix_ms: crate::queue::now_unix_ms(), error: None });
        let item = job.snapshot();
        st.jobs.push(job);
        st.photos.retain(|(o, _)| *o != from);
        self.save(&st);
        Self::tell(&mut st, QueueEvent::Updated { item: Box::new(item.clone()) });
        drop(st);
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
        let finished_source = made.is_ok().then(|| request.source.clone()).flatten();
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
        self.cleanup_source(finished_source.as_deref());
        let mut st = self.lock();
        let mut done = st.jobs.iter().filter(|j| j.state == ItemState::Done).count();
        let mut gone = Vec::new();
        st.jobs.retain(|j| {
            let drop = j.state == ItemState::Done && done > LISTED;
            if drop {
                done -= 1;
                gone.push(j.id);
            }
            !drop
        });
        for id in gone {
            Self::tell(&mut st, QueueEvent::Removed { id });
        }
        self.save(&st);
        true
    }

    pub fn cancel(&self, id: u64) -> Result<()> {
        self.change(id, |j| match j.state {
            ItemState::Queued => (j.state, j.error) = (ItemState::Failed, Some("Cancelled".into())),
            ItemState::Working => j.cancel.cancel(),
            _ => {}
        })
        .context("not found")?;
        self.save(&self.lock());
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

    /// Takes it off the list. What was made stays; any temporary uploaded source photo is cleaned up.
    pub fn remove(&self, id: u64) -> Result<()> {
        let removed = {
            let mut st = self.lock();
            let n = st.jobs.iter().position(|j| j.id == id).context("not found")?;
            let job = st.jobs.remove(n);
            job.cancel.cancel();
            self.save(&st);
            Self::tell(&mut st, QueueEvent::Removed { id });
            job.request.source
        };
        self.cleanup_source(removed.as_deref());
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
        Wanted { prompt: prompt.into(), shape: "wide".into(), quality: "best".into(), photo: photo.is_some() }.request(photo.map(PathBuf::from))
    }

    #[test]
    fn a_wish_becomes_a_picture_or_an_edit() {
        let r = wanted(" a lighthouse ", None).unwrap();
        let Task::Picture(c) = &r.task else { panic!("{r:?}") };
        assert_eq!((c.prompt.as_str(), c.shape, c.quality, r.source), ("a lighthouse", Shape::Wide, Quality::Best, None));
        let r = wanted("make it snow", Some("photo.jpg")).unwrap();
        assert!(matches!(&r.task, Task::Edit(c) if c.prompt == "make it snow" && c.lora.is_none()) && r.source.is_some());
        assert!(wanted("  ", None).is_err() && wanted(&"a".repeat(MAX_PROMPT + 1), None).is_err());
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
    }
}
