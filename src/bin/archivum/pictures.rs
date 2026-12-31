//! Pictures of files for the window, made when they come into view and kept for a while.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui;

use upscaler::media::Media;
use upscaler::preview;
use upscaler::tools::Tools;

/// Longest side of a small picture, and of the large one.
const SMALL: u32 = 320;
const LARGE: u32 = 1280;
/// Kept small pictures, about 0.3 MB each.
const KEPT: usize = 700;
const LOADERS: usize = 4;
/// Seconds that play in the window.
pub const PLAYS: f64 = 6.0;

/// A picture of a file: which file, tenths of a second into it, and how.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Want {
    pub path: PathBuf,
    tenths: u32,
    how: How,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum How {
    Small,
    Large,
    Moving,
}

impl Want {
    fn new(path: &std::path::Path, at: f64, how: How) -> Self {
        Self { path: path.to_path_buf(), tenths: (at.max(0.0) * 10.0) as u32, how }
    }

    pub fn small(path: &std::path::Path, at: f64) -> Self {
        Self::new(path, at, How::Small)
    }

    pub fn large(path: &std::path::Path, at: f64) -> Self {
        Self::new(path, at, How::Large)
    }

    pub fn moving(path: &std::path::Path, at: f64) -> Self {
        Self::new(path, at, How::Moving)
    }
}

enum Look {
    Ready(Vec<egui::TextureHandle>),
    Failed(String),
}

pub enum Shown {
    Loading,
    Ready(egui::TextureHandle),
    Failed(String),
}

type Made = (Want, Result<Vec<egui::ColorImage>, String>);
type Waiting = Arc<(Mutex<Vec<Want>>, Condvar)>;

pub struct Pictures {
    ctx: egui::Context,
    looks: HashMap<Want, (Look, u64)>,
    turn: u64,
    /// What this frame asked for that isn't there yet.
    wanted: Vec<Want>,
    /// The last one is made first.
    waiting: Waiting,
    making: HashSet<Want>,
    made: Receiver<Made>,
}

fn make(tools: &Tools, w: &Want) -> anyhow::Result<Vec<egui::ColorImage>> {
    let media = Media::probe(tools, &w.path)?;
    let at = f64::from(w.tenths) / 10.0;
    let pictures = match w.how {
        How::Small => vec![preview::frame(tools, &media, at, SMALL)?],
        How::Large => vec![preview::frame(tools, &media, at, LARGE)?],
        How::Moving => preview::clip_from(tools, &media, 480, at, PLAYS)?,
    };
    Ok(pictures.into_iter().map(|p| egui::ColorImage::from_rgba_unmultiplied([p.width as usize, p.height as usize], &p.rgba)).collect())
}

fn load(tools: Arc<Tools>, waiting: Waiting, tx: Sender<Made>, ctx: egui::Context) {
    loop {
        let want = {
            let mut w = waiting.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                // The window is gone when nobody else holds the list.
                if let Some(want) = w.pop() {
                    break want;
                }
                if Arc::strong_count(&waiting) <= LOADERS {
                    return;
                }
                w = waiting.1.wait_timeout(w, std::time::Duration::from_secs(2)).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let result = make(&tools, &want).map_err(|e| upscaler::archive::scan::plain(&format!("{e:#}")));
        if tx.send((want, result)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

impl Pictures {
    pub fn new(ctx: &egui::Context, tools: Option<Arc<Tools>>) -> Self {
        let waiting = Waiting::default();
        let (tx, made) = channel();
        for _ in 0..LOADERS {
            let Some(tools) = tools.clone() else { break };
            let (waiting, tx, ctx) = (waiting.clone(), tx.clone(), ctx.clone());
            std::thread::spawn(move || load(tools, waiting, tx, ctx));
        }
        Self { ctx: ctx.clone(), looks: HashMap::new(), turn: 0, wanted: Vec::new(), waiting, making: HashSet::new(), made }
    }

    pub fn get(&mut self, want: &Want, now: f64) -> Shown {
        if let Some((look, used)) = self.looks.get_mut(want) {
            *used = self.turn;
            return match look {
                Look::Failed(why) => Shown::Failed(why.clone()),
                Look::Ready(all) => {
                    if all.len() > 1 {
                        self.ctx.request_repaint_after(std::time::Duration::from_millis(40));
                    }
                    let at = (now / PLAYS * all.len() as f64) as usize % all.len();
                    Shown::Ready(all[at].clone())
                }
            };
        }
        self.wanted.push(want.clone());
        Shown::Loading
    }

    /// At the end of each frame: takes in what is made, and asks for what is in view only.
    pub fn turn(&mut self) {
        for (want, result) in self.made.try_iter() {
            self.making.remove(&want);
            let look = match result {
                Ok(p) if p.is_empty() => Look::Failed("There is nothing to see.".into()),
                Ok(p) => Look::Ready(p.into_iter().map(|p| self.ctx.load_texture("archivum", p, egui::TextureOptions::LINEAR)).collect()),
                Err(e) => Look::Failed(e),
            };
            // Clips are large, so there is one at a time.
            if want.how == How::Moving {
                self.looks.retain(|w, _| w.how != How::Moving);
            }
            self.looks.insert(want, (look, self.turn));
            self.ctx.request_repaint();
        }
        self.turn += 1;
        let mut waiting = self.waiting.0.lock().unwrap_or_else(|e| e.into_inner());
        for w in waiting.drain(..) {
            self.making.remove(&w);
        }
        // From the top of the window down.
        for w in std::mem::take(&mut self.wanted).into_iter().rev() {
            if !self.looks.contains_key(&w) && self.making.insert(w.clone()) {
                waiting.push(w);
            }
        }
        drop(waiting);
        self.waiting.1.notify_all();
        if self.looks.len() > KEPT + KEPT / 4 {
            let mut used: Vec<u64> = self.looks.values().map(|l| l.1).collect();
            used.sort_unstable();
            let from = used[used.len() - KEPT];
            self.looks.retain(|_, l| l.1 >= from);
        }
        let mut large: Vec<u64> = self.looks.iter().filter(|(w, _)| w.how == How::Large).map(|(_, l)| l.1).collect();
        if large.len() > 12 {
            large.sort_unstable();
            let from = large[large.len() - 8];
            self.looks.retain(|w, l| w.how != How::Large || l.1 >= from);
        }
    }

    /// Forgets pictures that couldn't be made, to try again.
    pub fn retry(&mut self) {
        self.looks.retain(|_, l| matches!(l.0, Look::Ready(_)));
    }
}
