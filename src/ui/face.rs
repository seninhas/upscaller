//! The button that downloads models: for face restoration (YuNet + GFPGAN 1.4), or others.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use eframe::egui::{self, RichText};

use super::theme::{self, BAD, WEAK};
use crate::face::{self, ModelFile};
use crate::job::{Cancel, Cancelled, Progress};
use crate::units;

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Working(Progress),
    Failed(String),
    Done,
}

/// Downloads `files`, which are called `what` on the button.
pub struct GetModels {
    what: &'static str,
    files: &'static [ModelFile],
    hover: &'static str,
    state: Arc<Mutex<State>>,
    cancel: Cancel,
    worker: Option<JoinHandle<()>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`GetModels`] for face restoration.
pub struct GetFaceModels(GetModels);

impl Default for GetFaceModels {
    fn default() -> Self {
        Self(GetModels::new("face models", &face::INSTALL_MODELS, "Downloads verified YuNet face detector + GFPGAN 1.4 restorer (SHA-256 checked) into models/."))
    }
}

impl std::ops::Deref for GetFaceModels {
    type Target = GetModels;

    fn deref(&self) -> &GetModels {
        &self.0
    }
}

impl std::ops::DerefMut for GetFaceModels {
    fn deref_mut(&mut self) -> &mut GetModels {
        &mut self.0
    }
}

impl GetModels {
    pub fn new(what: &'static str, files: &'static [ModelFile], hover: &'static str) -> Self {
        Self { what, files, hover, state: Arc::default(), cancel: Cancel::default(), worker: None }
    }

    /// Whether a download is currently running.
    pub fn is_working(&self) -> bool {
        matches!(&*lock(&self.state), State::Working(_))
    }

    /// Shows the compact download button or live progress bar, installing into the default
    /// `models/` folder next to the app. Returns `true` once when the models are in place.
    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        self.show_into(ui, None)
    }

    /// Same as [`Self::show`], using `models_dir` when configured in `upscaler.toml`.
    pub fn show_for(&mut self, ui: &mut egui::Ui, models_dir: &Path) -> bool {
        let dir = (!models_dir.as_os_str().is_empty()).then(|| models_dir.to_path_buf());
        self.show_into(ui, dir)
    }

    fn show_into(&mut self, ui: &mut egui::Ui, configured: Option<PathBuf>) -> bool {
        let (mut start, mut stop) = (false, false);
        let mut state = lock(&self.state);
        match &*state {
            State::Done => {
                *state = State::Idle;
                return true;
            }
            State::Working(p) => {
                let left = p.eta.map(|e| format!(" · {} left", units::duration(e.as_secs_f64().ceil()))).unwrap_or_default();
                let done = p.fraction.map(|f| format!(" · {:.0}%{left}", f * 100.0)).unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label(theme::mono(format!("{}{done}", p.stage.to_uppercase()), 10.5, WEAK));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        stop = theme::micro_btn(ui, "CANCEL").clicked();
                    });
                });
                theme::progress(ui, p.fraction, 4.0);
            }
            State::Idle | State::Failed(_) => {
                let size = units::bytes(self.files.iter().map(|f| f.bytes).sum());
                let label = format!("GET {} ({size})", self.what.to_uppercase());
                let r = ui.add_enabled(cfg!(windows), theme::micro_button(&label));
                start = r
                    .on_hover_text(self.hover)
                    .clicked();
                if let State::Failed(why) = &*state {
                    ui.add_space(2.0);
                    ui.label(RichText::new(why).size(11.0).color(BAD));
                }
            }
        }
        drop(state);
        if stop {
            self.cancel.cancel();
        }
        if start {
            self.start(ui.ctx().clone(), configured);
        }
        false
    }

    fn start(&mut self, ctx: egui::Context, configured: Option<PathBuf>) {
        self.cancel = Cancel::default();
        *lock(&self.state) = State::Working(Progress { stage: "Starting".into(), ..Default::default() });
        let (state, cancel, what, files) = (self.state.clone(), self.cancel.clone(), self.what, self.files);
        self.worker = Some(std::thread::spawn(move || {
            let dir = match configured {
                Some(path) => face::models_dir_for(&path),
                None => face::default_models_dir(),
            };
            let result = dir.and_then(|folder| {
                face::install_files(what, files, &folder, &cancel, &mut |p| {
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

/// Closing the window stops any in-flight download and cleans up partial files.
impl Drop for GetModels {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
