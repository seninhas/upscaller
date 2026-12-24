//! The button that gets FFmpeg, for the first start of either app.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use eframe::egui::{self, RichText};

use super::theme::{self, BAD, WEAK};
use crate::ffmpeg::{self, BUILD};
use crate::job::{Cancel, Cancelled, Progress};
use crate::{tools, units};

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Working(Progress),
    Failed(String),
    Done,
}

#[derive(Default)]
pub struct Getter {
    state: Arc<Mutex<State>>,
    cancel: Cancel,
    worker: Option<JoinHandle<()>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl Getter {
    /// Shows the button, or how far the download is. True once, when FFmpeg is in place.
    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let (mut start, mut stop) = (false, false);
        let mut state = lock(&self.state);
        match &*state {
            State::Done => {
                *state = State::Idle;
                return true;
            }
            State::Working(p) => {
                let left = p.eta.map(|e| format!(", about {} left", units::duration(e.as_secs_f64().ceil()))).unwrap_or_default();
                let done = p.fraction.map(|f| format!(" · {:.0}%{left}", f * 100.0)).unwrap_or_default();
                ui.label(theme::weak(format!("{}{done}", p.stage)));
                theme::progress(ui, p.fraction, 6.0);
                ui.add_space(4.0);
                stop = theme::secondary(ui, "Cancel").clicked();
            }
            State::Idle | State::Failed(_) => {
                let size = units::bytes(BUILD.bytes);
                ui.label(theme::weak("The app needs FFmpeg, a free program, to read and write pictures and video."));
                ui.add_space(6.0);
                start = theme::primary(ui, &format!("Download FFmpeg ({size})"), cfg!(windows)).clicked();
                ui.add_space(4.0);
                let into = ffmpeg::folder().map(|f| f.display().to_string()).unwrap_or_else(|_| "the app's folder".into());
                let small = |text: String| RichText::new(text).size(11.0).color(WEAK);
                ui.label(small(format!("From github.com/GyanD/codexffmpeg, into {into}. It takes {} there.", units::bytes(BUILD.unpacked))));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    ui.label(small("Or put ffmpeg.exe and ffprobe.exe there yourself:".into()));
                    ui.hyperlink_to(RichText::new("get a full build").size(11.0), tools::FFMPEG_DOWNLOAD);
                });
                if let State::Failed(why) = &*state {
                    ui.add_space(4.0);
                    ui.label(RichText::new(why).size(11.5).color(BAD));
                }
            }
        }
        drop(state);
        if stop {
            self.cancel.cancel();
        }
        if start {
            self.start(ui.ctx().clone());
        }
        false
    }

    fn start(&mut self, ctx: egui::Context) {
        self.cancel = Cancel::default();
        *lock(&self.state) = State::Working(Progress { stage: "Starting".into(), ..Default::default() });
        let (state, cancel) = (self.state.clone(), self.cancel.clone());
        self.worker = Some(std::thread::spawn(move || {
            let result = ffmpeg::folder().and_then(|folder| {
                ffmpeg::install(&BUILD, &folder, &cancel, &mut |p| {
                    *lock(&state) = State::Working(p);
                    ctx.request_repaint();
                })
            });
            *lock(&state) = match result {
                Ok(()) => State::Done,
                Err(e) if e.is::<Cancelled>() => State::Idle,
                Err(e) => State::Failed(format!("{e:#}")),
            };
            ctx.request_repaint();
        }));
    }
}

/// Closing the window stops the download and clears up what there is of it.
impl Drop for Getter {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
