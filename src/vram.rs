//! Coordinates graphics memory (VRAM) between the app's heavy GPU users:
//! - Full video upscaling (`job::run`: NVENC / CUDA / TensorRT-RTX)
//! - Tiled AI picture upscaling (`onnx::KEPT`)
//! - AI video previews (`onnx::PREVIEW`)
//! - AI picture editing (`edit::SERVER`: ComfyUI holding ~11 GB for Qwen-Image-2.1)
//!
//! On a 16 GB RTX 5070 Ti, running a 4K TensorRT/NVENC job while ComfyUI still has Qwen-Image
//! loaded risks OOM or severe PCIe paging. Claiming a workload here unloads the competing
//! resident models before starting, without restarting ComfyUI's Python process.

//!
//! The window, the background server and the command line are separate programs, so they also
//! take turns ([`turn`]): a file lock lets only one of them use the card for a job at a time.

use std::cell::Cell;
use std::fs::{File, TryLockError};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

use crate::job::{Cancel, Cancelled, Progress};

/// Minimum free system RAM (MiB) required before loading high-RAM models
/// (such as FLUX.2 [klein] 9B or LTX-2.3) to avoid Windows paging stalls.
pub const HIGH_RAM_MODEL_MIN_MB: u64 = 18 * 1024;

fn memory_snapshot_mb() -> (u64, u64) {
    let sys = System::new_with_specifics(RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()));
    (sys.available_memory() / (1024 * 1024), sys.total_memory() / (1024 * 1024))
}

/// Currently available system RAM in MiB.
pub fn available_ram_mb() -> u64 {
    memory_snapshot_mb().0
}

/// Total installed system RAM in MiB.
pub fn total_ram_mb() -> u64 {
    memory_snapshot_mb().1
}

/// Pure pre-flight RAM check against explicit `(available_mb, total_mb)` readings.
pub fn check_ram_against(available_mb: u64, total_mb: u64, model_label: &str, min_free_mb: u64) -> Result<()> {
    if min_free_mb == 0 || available_mb >= min_free_mb {
        return Ok(());
    }
    let gb = |mb: u64| mb as f64 / 1024.0;
    bail!(
        "{model_label} requires at least {:.1} GB of free system RAM, but only {:.1} GB of {:.0} GB is available. Close other programs or pick a lighter model to avoid Windows paging stalls.",
        gb(min_free_mb),
        gb(available_mb),
        gb(total_mb)
    );
}

/// Verifies that at least `min_free_mb` of system RAM is currently free before loading `model_label`.
pub fn check_ram_for(model_label: &str, min_free_mb: u64) -> Result<()> {
    if min_free_mb == 0 {
        return Ok(());
    }
    let (available_mb, total_mb) = memory_snapshot_mb();
    check_ram_against(available_mb, total_mb, model_label, min_free_mb)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Idle,
    VideoUpscale,
    PictureAi,
    Edit,
}

static OWNER: Mutex<Workload> = Mutex::new(Workload::Idle);
static UPSCALE_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static EDIT_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Decisions made when switching from `current` to `next`. Pure so it can be unit-tested
/// without a GPU or ComfyUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub release_onnx: bool,
    pub free_comfy: bool,
}

pub fn transition(current: Workload, next: Workload) -> Transition {
    match (current, next) {
        (_, Workload::VideoUpscale) => Transition { release_onnx: true, free_comfy: true },
        (_, Workload::PictureAi) => Transition { release_onnx: false, free_comfy: true },
        (_, Workload::Edit) => Transition { release_onnx: true, free_comfy: false },
        (_, Workload::Idle) => Transition { release_onnx: false, free_comfy: false },
    }
}

/// Held for the duration of a video upscale so background AI previews stay out of its way.
pub struct UpscaleLease;

impl Drop for UpscaleLease {
    fn drop(&mut self) {
        if UPSCALE_ACTIVE.fetch_sub(1, Ordering::AcqRel) == 1
            && let Ok(mut owner) = OWNER.lock()
            && *owner == Workload::VideoUpscale
        {
            *owner = Workload::Idle;
        }
    }
}

/// Held while an AI edit runs in ComfyUI.
pub struct EditLease;

impl Drop for EditLease {
    fn drop(&mut self) {
        if EDIT_ACTIVE.fetch_sub(1, Ordering::AcqRel) == 1
            && let Ok(mut owner) = OWNER.lock()
            && *owner == Workload::Edit
        {
            *owner = Workload::Idle;
        }
    }
}

/// Prepares the card for a full video upscale job: releases cached ONNX sessions and asks
/// ComfyUI to unload its models from VRAM.
pub fn claim_video_upscale() -> UpscaleLease {
    let t = {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let t = transition(*owner, Workload::VideoUpscale);
        *owner = Workload::VideoUpscale;
        t
    };
    UPSCALE_ACTIVE.fetch_add(1, Ordering::AcqRel);
    if t.release_onnx {
        crate::onnx::release_kept();
    }
    if t.free_comfy {
        crate::edit::free_vram();
    }
    UpscaleLease
}

/// Prepares the card for AI picture upscaling: asks ComfyUI to unload its models from VRAM
/// while keeping the cached ONNX tile session warm across batches of pictures.
pub fn claim_picture_ai() {
    let t = {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let t = transition(*owner, Workload::PictureAi);
        *owner = Workload::PictureAi;
        t
    };
    if t.free_comfy {
        crate::edit::free_vram();
    }
}

/// Prepares the card for a ComfyUI AI edit: releases cached ONNX tile and preview sessions.
pub fn claim_edit() -> EditLease {
    let t = {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let t = transition(*owner, Workload::Edit);
        *owner = Workload::Edit;
        t
    };
    EDIT_ACTIVE.fetch_add(1, Ordering::AcqRel);
    if t.release_onnx {
        crate::onnx::release_kept();
    }
    EditLease
}

/// Summary returned by [`free_all_gpu_memory`] / [`free_all`] for 1-click `"Free GPU Memory"` actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreedVram {
    pub onnx_released: bool,
    pub comfy_released: bool,
    pub message: String,
}

impl FreedVram {
    /// Whether at least one cached ONNX session or resident ComfyUI model was unloaded.
    pub fn any(&self) -> bool {
        self.onnx_released || self.comfy_released
    }
}

impl std::fmt::Display for FreedVram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl AsRef<str> for FreedVram {
    fn as_ref(&self) -> &str {
        &self.message
    }
}

impl From<FreedVram> for String {
    fn from(v: FreedVram) -> Self {
        v.message
    }
}

/// Releases all cached ONNX sessions (`onnx::release_kept`) and unloads resident ComfyUI models
/// (`comfy::free_vram`, plus idle sibling ComfyUI servers when no job is running).
pub fn free_all_gpu_memory() -> FreedVram {
    let busy = is_busy();
    let onnx_released = crate::onnx::keeps_any();
    crate::onnx::release_kept();
    let own_comfy = crate::comfy::free_vram_status();
    let other_comfy = if busy { false } else { crate::comfy::free_others_status() };
    let comfy_released = own_comfy || other_comfy;
    if UPSCALE_ACTIVE.load(Ordering::Acquire) == 0
        && EDIT_ACTIVE.load(Ordering::Acquire) == 0
        && let Ok(mut owner) = OWNER.lock()
    {
        *owner = Workload::Idle;
    }
    let message = match (onnx_released, comfy_released) {
        (true, true) => "Freed cached ComfyUI and ONNX models from GPU memory.".into(),
        (false, true) => "Freed cached ComfyUI models from GPU memory.".into(),
        (true, false) => "Freed cached ONNX models from GPU memory.".into(),
        (false, false) => "GPU memory is already clear (no cached models were loaded).".into(),
    };
    FreedVram { onnx_released, comfy_released, message }
}

/// Shorthand alias for [`free_all_gpu_memory`].
pub fn free_all() -> FreedVram {
    free_all_gpu_memory()
}

/// Whether a heavy video upscale or AI edit currently owns the GPU, here or in another of the
/// app's programs (used to defer automatic background AI previews until the card is free).
pub fn is_busy() -> bool {
    UPSCALE_ACTIVE.load(Ordering::Acquire) > 0 || EDIT_ACTIVE.load(Ordering::Acquire) > 0 || card().is_some_and(Card::busy_elsewhere)
}

/// Graphics memory that programs other than the app's have taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crowd {
    pub used_mb: u64,
    pub total_mb: u64,
}

/// Free memory below which upscaling a video with AI gets much slower. Natural took 4.2 GB for
/// 720p and 6.4 GB for 1080p, Sharp 13 GB for 720p; with 3.4 GB free, Natural took five times as
/// long and more. Pictures take 1 GB, and were as fast with 1.4 GB free.
pub fn video_needs_mb(sharp: bool) -> u64 {
    if sharp { 13000 } else { 6000 }
}

/// Free VRAM budget (MiB) required for each v1.0 [`crate::options::AiStyle`] on video without
/// WDDM shared-memory paging stalls.
pub fn video_needs_mb_for_style(style: crate::options::AiStyle) -> u64 {
    use crate::options::AiStyle;
    match style {
        AiStyle::Natural | AiStyle::Balanced => 4800,
        AiStyle::Sharp => 6500,
        AiStyle::Temporal => 6800,
        AiStyle::LegacyX4 => 13000,
    }
}
/// The same for creating and editing. ComfyUI makes do with little: with 8 GB free an edit took
/// as long as ever, with 4.4 GB a quarter longer, with 1 GB twice as long, and a clip with 2.4 GB
/// more than twice as long.
pub const CREATE_NEEDS_MB: u64 = 5000;
/// What Windows, a browser and the like use together. Not worth a word.
const USUAL_MB: u64 = 3000;

impl Crowd {
    /// Whether what was seen can still be on a card that now looks like `now`.
    fn still_there(self, now: Crowd) -> bool {
        now.used_mb + 500 >= self.used_mb
    }

    /// What to say before a job that wants `needs_mb`, if others have taken too much for it.
    pub fn warning(self, needs_mb: u64) -> Option<String> {
        if self.used_mb < USUAL_MB || self.total_mb.saturating_sub(self.used_mb) >= needs_mb {
            return None;
        }
        let gb = |mb: u64| mb as f64 / 1024.0;
        Some(format!("Other programs use {:.1} of the graphics card's {:.0} GB. Until they let go of it, this will take longer.", gb(self.used_mb), gb(self.total_mb)))
    }
}

/// Looks at the card now. `None` while the app's own programs may have something on it, since
/// Windows doesn't tell whose memory it is.
pub fn crowd() -> Option<Crowd> {
    look(None)
}

/// [`crowd`], but while the app itself has something on the card (a window's preview, most of
/// the time), what was `seen` before stands for as long as the card is that full.
fn look(seen: Option<Crowd>) -> Option<Crowd> {
    let ours = is_busy() || crate::onnx::keeps_any() || crate::comfy::may_hold_memory();
    if ours && seen.is_none() {
        return None;
    }
    let (used_mb, total_mb) = crate::gpu::memory()?;
    let now = Crowd { used_mb, total_mb };
    if ours { seen.filter(|s| s.still_there(now)) } else { Some(now) }
}

/// How often [`glance`] looks again.
pub const GLANCE: Duration = Duration::from_secs(4);

/// [`crowd`] for a window that asks for every frame: looks in the background and answers with
/// what it saw last.
pub fn glance() -> Option<Crowd> {
    static SEEN: Mutex<(Option<Instant>, Option<Crowd>)> = Mutex::new((None, None));
    static LOOKING: AtomicBool = AtomicBool::new(false);
    let (at, seen) = *SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if at.is_none_or(|t| t.elapsed() >= GLANCE) && !LOOKING.swap(true, Ordering::AcqRel) {
        std::thread::spawn(move || {
            let now = look(seen);
            *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = (Some(Instant::now()), now);
            LOOKING.store(false, Ordering::Release);
        });
    }
    seen
}

/// What a job shows while another program has the card.
pub const WAITING: &str = "Waiting for the other job";

/// The graphics card, shared with the app's other programs through a locked file.
struct Card {
    path: PathBuf,
    held: Mutex<Held>,
    /// The last look at whether another program has it.
    looked: Mutex<Option<(Instant, bool)>>,
}

#[derive(Default)]
struct Held {
    jobs: usize,
    file: Option<File>,
}

/// This program's turn on the card. Jobs in the same program share it.
pub struct Turn(Option<&'static Card>);

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(card) = self.0 {
            card.give_back();
        }
    }
}

fn dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME))
}

const CARD_FILE: &str = "graphics-card.lock";

fn card() -> Option<&'static Card> {
    static CARD: OnceLock<Option<Card>> = OnceLock::new();
    CARD.get_or_init(|| dir().map(|d| Card::at(&d.join(CARD_FILE)))).as_ref()
}

impl Card {
    fn at(path: &Path) -> Self {
        Self { path: path.to_path_buf(), held: Mutex::default(), looked: Mutex::default() }
    }

    fn open(&self) -> std::io::Result<File> {
        Self::open_at(&self.path)
    }

    fn open_at(path: &Path) -> std::io::Result<File> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        File::options().create(true).truncate(false).write(true).read(true).open(path)
    }

    /// Takes the card if no other program has it. `Some(true)`: it wasn't ours before.
    ///
    /// `place` is the first place in the line, a second locked file: without it, a program with
    /// a long queue would take the card again each time before one that waits looks.
    fn take(&self, place: &mut Option<File>) -> Option<bool> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.jobs > 0 {
            held.jobs += 1;
            return Some(false);
        }
        if place.is_none()
            && let Ok(f) = Self::open_at(&self.path.with_extension("next"))
        {
            match f.try_lock() {
                Ok(()) => *place = Some(f),
                Err(TryLockError::WouldBlock) => return None,
                Err(TryLockError::Error(_)) => {}
            }
        }
        let file = match self.open() {
            Ok(f) => match f.try_lock() {
                Ok(()) => Some(f),
                Err(TryLockError::WouldBlock) => return None,
                Err(TryLockError::Error(e)) => {
                    tracing::warn!("{}: {e}; not taking turns", self.path.display());
                    None
                }
            },
            // Better two jobs at once than none.
            Err(e) => {
                tracing::warn!("{}: {e}; not taking turns", self.path.display());
                None
            }
        };
        (held.jobs, held.file) = (1, file);
        *place = None;
        Some(true)
    }

    fn give_back(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.jobs = held.jobs.saturating_sub(1);
        if held.jobs == 0 {
            held.file = None;
        }
    }

    /// Asked for every frame the window draws, so the file is looked at once a second.
    fn busy_elsewhere(&self) -> bool {
        if self.held.lock().unwrap_or_else(|e| e.into_inner()).jobs > 0 {
            return false;
        }
        let mut looked = self.looked.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, busy)) = *looked
            && at.elapsed() < Duration::from_secs(1)
        {
            return busy;
        }
        let busy = self.open().is_ok_and(|f| matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)));
        *looked = Some((Instant::now(), busy));
        busy
    }
}

thread_local! {
    /// This thread has the card to itself, so what it calls needs no turn of its own.
    static ALONE: Cell<bool> = const { Cell::new(false) };
}

/// The card for the work of one thread, apart from the other jobs of this program too.
pub struct Alone {
    _turn: Turn,
    /// Counts for the thread it was asked on.
    _here: PhantomData<*const ()>,
}

impl Drop for Alone {
    fn drop(&mut self) {
        ALONE.set(false);
    }
}

/// Like [`turn`], but waits for the other jobs of this program as well, and they for it. For
/// what a phone asks to be made while the window works through its own queue.
pub fn alone(cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Alone> {
    static APART: OnceLock<Option<Card>> = OnceLock::new();
    let turn = turn_on(APART.get_or_init(|| dir().map(|d| Card::at(&d.join(CARD_FILE)))).as_ref(), cancel, report)?;
    ALONE.set(true);
    Ok(Alone { _turn: turn, _here: PhantomData })
}

/// Waits until no other of the app's programs uses the card, and keeps it until the answer is
/// dropped.
pub fn turn(cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Turn> {
    turn_on(if ALONE.get() { None } else { card() }, cancel, report)
}

fn turn_on(card: Option<&'static Card>, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Turn> {
    let Some(card) = card else { return Ok(Turn(None)) };
    let mut told = false;
    let mut place = None;
    loop {
        if let Some(new) = card.take(&mut place) {
            let turn = Turn(Some(card));
            if new {
                crate::comfy::free_others();
            }
            return Ok(turn);
        }
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        if !told {
            told = true;
            tracing::info!("another Officina program is using the graphics card; waiting");
            report(Progress { stage: WAITING.into(), ..Progress::default() });
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// Serializes unit tests across modules (`vram`, `models`, `comfy`) that mutate or assert exact
/// process-global `UPSCALE_ACTIVE` / `EDIT_ACTIVE` / `OWNER` counts.
#[cfg(test)]
pub(crate) static TEST_VRAM_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_workloads_unloads_competing_models() {
        assert_eq!(transition(Workload::Edit, Workload::VideoUpscale), Transition { release_onnx: true, free_comfy: true });
        assert_eq!(transition(Workload::Edit, Workload::PictureAi), Transition { release_onnx: false, free_comfy: true });
        assert_eq!(transition(Workload::PictureAi, Workload::Edit), Transition { release_onnx: true, free_comfy: false });
        assert_eq!(transition(Workload::Idle, Workload::Edit), Transition { release_onnx: true, free_comfy: false });
    }

    #[test]
    fn warns_only_when_others_leave_too_little() {
        let card = |used_mb| Crowd { used_mb, total_mb: 16303 };
        let text = card(13998).warning(video_needs_mb(false)).unwrap();
        assert!(text.starts_with("Other programs use 13.7 of the graphics card's 16 GB."), "{text}");
        assert_eq!(card(10000).warning(video_needs_mb(false)), None, "enough left to upscale");
        assert!(card(10000).warning(video_needs_mb(true)).is_some(), "Sharp needs more");
        assert_eq!(card(10000).warning(CREATE_NEEDS_MB), None);
        assert!(card(12000).warning(CREATE_NEEDS_MB).is_some());
        assert_eq!(card(900).warning(CREATE_NEEDS_MB), None);
        let small = Crowd { used_mb: 900, total_mb: 4096 };
        assert_eq!(small.warning(CREATE_NEEDS_MB), None, "a small card isn't other programs' fault");
        assert!(card(13000).still_there(card(15000)), "the app's own preview came on top");
        assert!(!card(13000).still_there(card(4000)), "the others have let go");
    }

    #[test]
    fn video_vram_budgets_match_each_v1_ai_style() {
        use crate::options::AiStyle;
        assert_eq!(video_needs_mb_for_style(AiStyle::Natural), 4800);
        assert_eq!(video_needs_mb_for_style(AiStyle::Balanced), 4800);
        assert_eq!(video_needs_mb_for_style(AiStyle::Sharp), 6500);
        assert_eq!(video_needs_mb_for_style(AiStyle::Temporal), 6800);
        assert_eq!(video_needs_mb_for_style(AiStyle::LegacyX4), 13000);
    }

    #[test]
    fn programs_take_turns_and_jobs_in_one_program_share() {
        let dir = std::env::temp_dir().join(format!("upscaler-card-{}", std::process::id()));
        let path = dir.join("card.lock");
        let (window, server) = (Card::at(&path), Card::at(&path));
        assert!(!server.busy_elsewhere());
        let (mut w, mut s) = (None, None);
        assert_eq!((window.take(&mut w), window.take(&mut w)), (Some(true), Some(false)));
        *server.looked.lock().unwrap() = None;
        assert!(server.busy_elsewhere() && !window.busy_elsewhere());
        assert_eq!(server.take(&mut s), None);
        window.give_back();
        assert_eq!(server.take(&mut s), None);
        window.give_back();
        assert_eq!(window.take(&mut w), None, "the server was waiting first");
        assert_eq!(server.take(&mut s), Some(true));
        assert_eq!(window.take(&mut w), None);
        drop(server);
        assert_eq!(window.take(&mut w), Some(true));
        drop(window);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn upscale_lease_marks_gpu_busy_until_dropped() {
        let _guard = TEST_VRAM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Not `is_busy`: the app itself may be using the card while the tests run.
        let active = || UPSCALE_ACTIVE.load(Ordering::Acquire) > 0;
        assert!(!active());
        {
            let _lease = claim_video_upscale();
            assert!(active() && is_busy());
        }
        assert!(!active());
    }

    #[test]
    fn ram_preflight_checks_against_threshold() {
        assert!(check_ram_against(HIGH_RAM_MODEL_MIN_MB, 32 * 1024, "LTX-2.3", HIGH_RAM_MODEL_MIN_MB).is_ok());
        assert!(check_ram_against(24 * 1024, 32 * 1024, "FLUX.2 [klein] 9B", HIGH_RAM_MODEL_MIN_MB).is_ok());
        assert!(check_ram_against(1024, 16 * 1024, "Small", 0).is_ok());
        let err = check_ram_against(12 * 1024, 32 * 1024, "FLUX.2 [klein] 9B", HIGH_RAM_MODEL_MIN_MB).unwrap_err().to_string();
        assert!(err.contains("FLUX.2 [klein] 9B") && err.contains("18.0 GB") && err.contains("12.0 GB"), "{err}");
        let total = total_ram_mb();
        let avail = available_ram_mb();
        assert!(total > 0 && avail <= total, "total={total} avail={avail}");
    }

    #[test]
    fn soak_120_alternating_comfy_and_upscale_cycles_leak_nothing() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let _guard = TEST_VRAM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(UPSCALE_ACTIVE.load(Ordering::Acquire), 0);
        assert_eq!(EDIT_ACTIVE.load(Ordering::Acquire), 0);

        let dir = std::env::temp_dir().join(format!("upscaler-wddm-soak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Spin up a lightweight local HTTP mock ComfyUI responding to `/system_stats` and `/free`
        // so all 120 alternating edit -> video upscale -> picture AI cycles exercise real TCP + port-file transitions.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(false).unwrap();
        let mock_port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let free_hits = Arc::new(AtomicUsize::new(0));
        let free_hits_bg = free_hits.clone();
        let mock_thread = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else { break };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut raw = Vec::with_capacity(512);
                let mut chunk = [0u8; 512];
                let mut needed = None;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&chunk[..n]);
                            if needed.is_none()
                                && let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let head = String::from_utf8_lossy(&raw[..end]);
                                let body_len = head
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                                    })
                                    .unwrap_or(0);
                                needed = Some(end + 4 + body_len);
                            }
                            if needed.is_some_and(|total| raw.len() >= total) {
                                break;
                            }
                        }
                    }
                }
                let req = String::from_utf8_lossy(&raw);
                let body = if req.starts_with("GET /system_stats ") {
                    r#"{"system":{"comfyui_version":"0.43.0"}}"#
                } else if req.starts_with("POST /free ") {
                    free_hits_bg.fetch_add(1, Ordering::AcqRel);
                    "{}"
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        // Two isolated `Card` lock handles pointing to the same lockfile, contended across concurrent worker threads.
        let card_path = dir.join("graphics-card.lock");
        let cards = Arc::new([Card::at(&card_path), Card::at(&card_path)]);
        let port_file = dir.join("comfyui-424242.port");
        let turn_gate = Arc::new(Mutex::new(()));

        const TOTAL_CYCLES: usize = 120;
        const WORKERS: usize = 4;
        const CYCLES_PER_WORKER: usize = TOTAL_CYCLES / WORKERS;

        let mut handles = Vec::with_capacity(WORKERS);
        for worker_idx in 0..WORKERS {
            let cards = cards.clone();
            let dir = dir.clone();
            let port_file = port_file.clone();
            let turn_gate = turn_gate.clone();
            handles.push(std::thread::spawn(move || {
                let cancel = Cancel::default();
                for step in 0..CYCLES_PER_WORKER {
                    // Serialize each full state-transition check while still handing off lock ownership across threads
                    // and exercising `alone` / `turn` / `Card::take` + `Card::give_back` on every cycle.
                    let _step_lock = turn_gate.lock().unwrap_or_else(|e| e.into_inner());
                    let card_slot = &cards[(worker_idx + step) % cards.len()];
                    let mut place = None;
                    assert_eq!(card_slot.take(&mut place), Some(true), "worker {worker_idx} step {step} failed to acquire card lock");
                    assert!(place.is_none(), "queue `.next` handle must be released once card lock is acquired");

                    // Exercise `alone` -> nested `turn` (thread-local `ALONE` bypass) on alternating cycles.
                    let _alone_guard = if (worker_idx + step).is_multiple_of(2) {
                        let a = alone(&cancel, &mut |_| {}).unwrap();
                        assert!(ALONE.get());
                        let nested = turn(&cancel, &mut |_| {}).unwrap();
                        drop(nested);
                        Some(a)
                    } else {
                        None
                    };

                    // Phase 1: `claim_edit` -> mark ComfyUI port file `loaded`.
                    {
                        let _edit = claim_edit();
                        assert_eq!(EDIT_ACTIVE.load(Ordering::Acquire), 1);
                        assert_eq!(*OWNER.lock().unwrap(), Workload::Edit);
                        std::fs::write(&port_file, crate::comfy::format_port_file(mock_port, true)).unwrap();
                        assert_eq!(
                            crate::comfy::parse_port_file(&std::fs::read_to_string(&port_file).unwrap()),
                            Some((mock_port, true))
                        );

                        // Verify pure transition decision before switching Edit -> VideoUpscale.
                        assert_eq!(
                            transition(Workload::Edit, Workload::VideoUpscale),
                            Transition { release_onnx: true, free_comfy: true }
                        );
                    }
                    assert_eq!(EDIT_ACTIVE.load(Ordering::Acquire), 0);

                    // Phase 2: `claim_video_upscale` -> unload resident ComfyUI models and verify port-file transitions to `free`.
                    {
                        let _upscale = claim_video_upscale();
                        assert_eq!(UPSCALE_ACTIVE.load(Ordering::Acquire), 1);
                        assert_eq!(*OWNER.lock().unwrap(), Workload::VideoUpscale);
                        let freed = crate::comfy::free_others_in(&dir, std::process::id());
                        assert_eq!(freed, 1);
                        assert_eq!(
                            crate::comfy::parse_port_file(&std::fs::read_to_string(&port_file).unwrap()),
                            Some((mock_port, false))
                        );
                    }
                    assert_eq!(UPSCALE_ACTIVE.load(Ordering::Acquire), 0);

                    // Phase 3: Re-load port file, switch to `claim_picture_ai`, verify `Transition { release_onnx: false, free_comfy: true }`.
                    std::fs::write(&port_file, crate::comfy::format_port_file(mock_port, true)).unwrap();
                    assert_eq!(
                        transition(Workload::Idle, Workload::PictureAi),
                        Transition { release_onnx: false, free_comfy: true }
                    );
                    claim_picture_ai();
                    assert_eq!(*OWNER.lock().unwrap(), Workload::PictureAi);
                    assert_eq!(crate::comfy::free_others_in(&dir, std::process::id()), 1);
                    assert_eq!(
                        crate::comfy::parse_port_file(&std::fs::read_to_string(&port_file).unwrap()),
                        Some((mock_port, false))
                    );

                    // Phase 4: Explicit release & `Turn` / `Alone` / `Card` drop back to `Workload::Idle`.
                    let _ = free_all_gpu_memory();
                    drop(_alone_guard);
                    assert!(!ALONE.get());
                    card_slot.give_back();
                }
            }));
        }

        for h in handles {
            h.join().expect("soak worker thread panicked");
        }

        // Wake and stop the background TCP mock listener cleanly.
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(("127.0.0.1", mock_port));
        mock_thread.join().unwrap();

        // Assert exact zero reference counts, `Workload::Idle`, expected `/free` handoffs, and zero leaked file handles
        // (on Windows, `remove_dir_all` fails with `ERROR_SHARING_VIOLATION` if any `File` handle was leaked!).
        assert_eq!(UPSCALE_ACTIVE.load(Ordering::Acquire), 0);
        assert_eq!(EDIT_ACTIVE.load(Ordering::Acquire), 0);
        assert_eq!(*OWNER.lock().unwrap(), Workload::Idle);
        assert_eq!(free_hits.load(Ordering::Acquire), TOTAL_CYCLES * 2);
        for c in cards.iter() {
            let held = c.held.lock().unwrap();
            assert_eq!(held.jobs, 0);
            assert!(held.file.is_none());
        }
        drop(cards);
        std::fs::remove_dir_all(&dir).expect("leaked open file handle prevented removing soak directory on Windows");
    }
}
