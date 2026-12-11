//! The window app: choose a video, see what it is, pick from options that fit it, upscale.
//!
//! One screen at a time, each with one obvious next step:
//!
//! 1. **Choose**: a drop zone and a "Choose a video…" button. While the app starts, it finds
//!    FFmpeg and tests the graphics card in the background; if something is missing, this
//!    screen says what and links to it.
//! 2. **Options**: what the file is (size, frame rate, length, codec, HDR, audio, subtitles),
//!    then only the choices that make sense for it, with the recommended one already picked.
//!    Anything the user rarely needs sits under "More options".
//! 3. **Working**: one progress bar, speed and time left, and Cancel.
//! 4. **Finished**: play the file, show it in its folder, or start again.
//!
//! All slow work (probing, testing the card, encoding) runs on named threads and reports
//! through a channel, so the window never freezes.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use upscaler::config::Config;
use upscaler::gpu::{self, Gpu};
use upscaler::job::{self, Cancel, Cancelled, Progress, Settings};
use upscaler::media::{Dynamic, Media};
use upscaler::options::{self, Choices, Codec, Container, Engine, Method, Offer, Quality};
use upscaler::tools::{self, Tools};
use upscaler::units;

const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "m2ts", "mts", "wmv", "flv", "mpg", "mpeg", "vob", "3gp"];
const GOOD: Color32 = Color32::from_rgb(90, 170, 90);

fn main() -> eframe::Result {
    let filter = tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Video Upscaler")
            .with_inner_size([780.0, 820.0])
            .with_min_inner_size([560.0, 520.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("Video Upscaler", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
}

enum Msg {
    Setup(Result<(Tools, Gpu), String>),
    Analysed(Result<Box<Offer>, String>),
    Progress(Progress),
    Finished(Result<PathBuf, String>),
}

enum Screen {
    Choose,
    Analysing(PathBuf),
    Options(Box<OptionsState>),
    Working(Box<WorkState>),
    Finished { output: PathBuf, took: Duration, offer: Box<OptionsState> },
    Failed { message: String, offer: Option<Box<OptionsState>> },
}

struct OptionsState {
    offer: Offer,
    choices: Choices,
    output: PathBuf,
    /// The user picked the output name themselves, so changing options must not overwrite it.
    custom_output: bool,
    /// Free space where the AI method keeps its frames, read once when the file was opened.
    scratch_free: Option<u64>,
}

struct WorkState {
    options: Box<OptionsState>,
    progress: Progress,
    started: Instant,
    cancel: Cancel,
    cancelling: bool,
}

struct App {
    config: Config,
    setup: Option<Result<(Tools, Gpu), String>>,
    screen: Screen,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    /// A file chosen before the start-up check finished; analysed as soon as it does.
    queued: Option<PathBuf>,
}

enum Action {
    Pick,
    Retry,
    Start,
    Back,
    Restart,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let config = Config::load(None).unwrap_or_else(|e| {
            tracing::warn!("{e:#}; using defaults");
            Config::default()
        });
        let mut app = Self { config, setup: None, screen: Screen::Choose, tx, rx, ctx: ctx.clone(), queued: None };
        app.check_setup();
        // A video dropped on the .exe, or opened with "Open with", arrives as the argument.
        if let Some(path) = std::env::args_os().nth(1).map(PathBuf::from).filter(|p| p.is_file()) {
            app.analyse(path);
        }
        app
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
            let _ = tx.send(Msg::Setup(result.map_err(|e| format!("{e:#}"))));
        });
    }

    fn analyse(&mut self, path: PathBuf) {
        let Some(Ok((tools, gpu))) = &self.setup else {
            // Still checking (or FFmpeg is missing): remember the file and show it as pending.
            self.screen = Screen::Analysing(path.clone());
            self.queued = Some(path);
            return;
        };
        let (tools, gpu) = (tools.clone(), gpu.clone());
        self.screen = Screen::Analysing(path.clone());
        self.spawn("upscaler-probe", move |tx| {
            let result = Media::probe(&tools, &path).and_then(|m| Offer::new(&m, &gpu, tools.realesrgan.is_some()));
            let _ = tx.send(Msg::Analysed(result.map(Box::new).map_err(|e| format!("{e:#}"))));
        });
    }

    fn start(&mut self, state: Box<OptionsState>) {
        let Some(Ok((tools, _))) = &self.setup else { return };
        let plan = match state.offer.plan(&state.choices, state.output.clone(), &self.config.realesrgan_model) {
            Ok(p) => p,
            Err(e) => {
                self.screen = Screen::Failed { message: format!("{e:#}"), offer: Some(state) };
                return;
            }
        };
        let cancel = Cancel::default();
        let (tools, model, work_dir, flag) = (tools.clone(), self.config.realesrgan_model.clone(), self.config.work_dir.clone(), cancel.clone());
        self.spawn("upscaler-job", move |tx| {
            let settings = Settings { tools: &tools, realesrgan_model: &model, work_dir: &work_dir };
            let progress_tx = tx.clone();
            let result = job::run(&settings, &plan, &flag, &mut |p| {
                let _ = progress_tx.send(Msg::Progress(p));
            });
            let result = result.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
            let _ = tx.send(Msg::Finished(result));
        });
        self.screen = Screen::Working(Box::new(WorkState { options: state, progress: Progress::default(), started: Instant::now(), cancel, cancelling: false }));
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Setup(result) => {
                    let failed = result.as_ref().err().cloned();
                    self.setup = Some(result);
                    if let Some(path) = self.queued.take() {
                        match failed {
                            None => self.analyse(path),
                            Some(_) => self.screen = Screen::Choose,
                        }
                    }
                }
                Msg::Analysed(Ok(offer)) => {
                    let choices = offer.recommended;
                    let scratch_free = job::free_space(&job::scratch_dir(&self.config.work_dir));
                    let mut state = OptionsState { offer: *offer, choices, output: PathBuf::new(), custom_output: false, scratch_free };
                    refresh_output(&mut state);
                    self.screen = Screen::Options(Box::new(state));
                }
                Msg::Analysed(Err(message)) => self.screen = Screen::Failed { message, offer: None },
                Msg::Progress(p) => {
                    if let Screen::Working(w) = &mut self.screen {
                        w.progress = p;
                    }
                }
                Msg::Finished(result) => {
                    let screen = std::mem::replace(&mut self.screen, Screen::Choose);
                    self.screen = match (screen, result) {
                        (Screen::Working(w), Ok(output)) => Screen::Finished { output, took: w.started.elapsed(), offer: w.options },
                        (Screen::Working(w), Err(m)) if m == CANCELLED => Screen::Options(w.options),
                        (Screen::Working(w), Err(message)) => Screen::Failed { message, offer: Some(w.options) },
                        (other, _) => other,
                    };
                }
            }
        }
    }

    fn last_dir(&self) -> Option<PathBuf> {
        let state = match &self.screen {
            Screen::Finished { offer, .. } => offer,
            Screen::Failed { offer: Some(o), .. } | Screen::Options(o) => o,
            _ => return None,
        };
        state.offer.media.path.parent().map(Path::to_path_buf)
    }
}

const CANCELLED: &str = "cancelled";

/// Keeps the suggested output name in step with the chosen size and container.
fn refresh_output(state: &mut OptionsState) {
    let Some(res) = state.offer.resolution(state.choices.resolution) else { return };
    // A codec that cannot do the new size gives way to the best one that can.
    let codecs = state.offer.codecs_for(res);
    if !codecs.contains(&state.choices.codec)
        && let Some(&c) = codecs.first()
    {
        state.choices.codec = c;
    }
    if state.custom_output {
        state.output.set_extension(state.choices.container.ext());
    } else {
        state.output = options::default_output(&state.offer.media.path, res.width, res.height, state.choices.container);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive();
        let ctx = ui.ctx().clone();

        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("Video Upscaler").strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match &self.setup {
                    None => {
                        ui.label("Checking the graphics card…");
                        ui.spinner();
                    }
                    Some(Ok((_, g))) if g.has_nvenc() => {
                        let ready = g.nvenc.iter().map(|c| c.label()).collect::<Vec<_>>().join(", ");
                        ui.label(RichText::new(g.summary()).color(GOOD)).on_hover_text(format!("GPU encoding ready for {ready}"));
                    }
                    Some(Ok((_, g))) => {
                        let warn = ui.visuals().warn_fg_color;
                        ui.label(RichText::new(format!("{} · GPU encoder unavailable", g.summary())).color(warn)).on_hover_text(g.nvenc_error.clone().unwrap_or_default());
                    }
                    Some(Err(_)) => {
                        let err = ui.visuals().error_fg_color;
                        ui.label(RichText::new("Setup needed").color(err));
                    }
                });
            });
            ui.add_space(4.0);
        });

        // Drag and drop works on every screen that is not busy.
        let dropped: Option<PathBuf> = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(path) = dropped
            && !matches!(self.screen, Screen::Working(_) | Screen::Analysing(_))
        {
            self.analyse(path);
        }

        let mut next: Option<Action> = None;
        let config = self.config.clone();
        egui::CentralPanel::default_margins().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(720.0));
                next = match &mut self.screen {
                    Screen::Choose => choose_screen(ui, &self.setup, &ctx),
                    Screen::Analysing(path) => {
                        ui.add_space(80.0);
                        ui.vertical_centered(|ui| {
                            ui.spinner();
                            ui.label(format!("Reading {}…", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
                        });
                        None
                    }
                    Screen::Options(state) => options_screen(ui, state, &config),
                    Screen::Working(w) => working_screen(ui, w),
                    Screen::Finished { output, took, .. } => finished_screen(ui, output, *took),
                    Screen::Failed { message, offer } => failed_screen(ui, message, offer.is_some()),
                };
            });
        });

        match next {
            Some(Action::Pick) => {
                let mut dialog = rfd::FileDialog::new().set_title("Choose a video to upscale").add_filter("Video", VIDEO_EXTENSIONS).add_filter("All files", &["*"]);
                if let Some(dir) = self.last_dir() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(path) = dialog.pick_file() {
                    self.analyse(path);
                }
            }
            Some(Action::Retry) => {
                self.setup = None;
                self.check_setup();
            }
            Some(Action::Start) => {
                if let Screen::Options(state) = std::mem::replace(&mut self.screen, Screen::Choose) {
                    self.start(state);
                }
            }
            Some(Action::Back) => {
                self.screen = match std::mem::replace(&mut self.screen, Screen::Choose) {
                    Screen::Failed { offer: Some(o), .. } | Screen::Finished { offer: o, .. } => Screen::Options(o),
                    _ => Screen::Choose,
                };
            }
            Some(Action::Restart) => self.screen = Screen::Choose,
            None => {}
        }

        // Keep the elapsed-time counter and spinners moving.
        if matches!(self.screen, Screen::Working(_) | Screen::Analysing(_)) || self.setup.is_none() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(14.0);
    ui.label(RichText::new(title).strong().size(16.0));
    ui.add_space(4.0);
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::group(ui.style())
        .inner_margin(12.0)
        .corner_radius(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn choose_screen(ui: &mut egui::Ui, setup: &Option<Result<(Tools, Gpu), String>>, ctx: &egui::Context) -> Option<Action> {
    let mut action = None;
    if let Some(Err(message)) = setup {
        ui.add_space(20.0);
        card(ui, |ui| {
            ui.label(RichText::new("FFmpeg is needed").strong().size(18.0));
            ui.add_space(6.0);
            ui.label(message);
            ui.add_space(8.0);
            ui.hyperlink_to("Download FFmpeg (choose a \"full\" build)", tools::FFMPEG_DOWNLOAD);
            ui.add_space(8.0);
            if ui.button("Check again").clicked() {
                action = Some(Action::Retry);
            }
        });
        return action;
    }

    let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
    ui.add_space(30.0);
    let stroke = if hovering { egui::Stroke::new(2.0, ui.visuals().selection.stroke.color) } else { ui.visuals().widgets.noninteractive.bg_stroke };
    egui::Frame::new().stroke(stroke).corner_radius(12.0).inner_margin(40.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(if hovering { "Drop it here" } else { "Drop a video here" }).size(22.0));
            ui.add_space(10.0);
            ui.label("or");
            ui.add_space(10.0);
            let button = egui::Button::new(RichText::new("Choose a video…").size(17.0)).min_size(egui::vec2(220.0, 40.0));
            if ui.add(button).clicked() {
                action = Some(Action::Pick);
            }
            ui.add_space(14.0);
            ui.weak("The app reads the file first, then suggests the best options for it.");
        });
    });

    if let Some(Ok((t, g))) = setup {
        ui.add_space(16.0);
        if !g.has_nvenc() {
            card(ui, |ui| {
                let warn = ui.visuals().warn_fg_color;
                ui.label(RichText::new("The GPU encoder is not available").strong().color(warn));
                ui.label("Videos will be encoded on the CPU, which is much slower. Update the NVIDIA driver, and make sure your FFmpeg build includes NVENC (the \"full\" builds do).");
                if let Some(e) = &g.nvenc_error {
                    ui.weak(format!("FFmpeg said: {e}"));
                }
                if ui.button("Check again").clicked() {
                    action = Some(Action::Retry);
                }
            });
        }
        if t.realesrgan.is_none() {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.weak("Optional: for AI upscaling, put realesrgan-ncnn-vulkan.exe and its models folder next to this app.");
                ui.hyperlink_to("Get Real-ESRGAN", tools::REALESRGAN_DOWNLOAD);
            });
        }
    }
    action
}

fn info_row(ui: &mut egui::Ui, name: &str, value: impl Into<egui::WidgetText>) {
    ui.label(RichText::new(name).weak());
    ui.label(value);
    ui.end_row();
}

fn video_card(ui: &mut egui::Ui, offer: &Offer) {
    let m = &offer.media;
    let v = &m.video;
    card(ui, |ui| {
        ui.label(RichText::new(m.file_name()).strong().size(17.0));
        ui.add_space(6.0);
        egui::Grid::new("video-info").num_columns(2).spacing([24.0, 5.0]).show(ui, |ui| {
            info_row(ui, "Picture", format!("{} × {}{}", v.width, v.height, if v.interlaced { " (interlaced)" } else { "" }));
            info_row(ui, "Frame rate", format!("{} fps", units::fps(v.fps)));
            if let Some(d) = m.duration {
                let frames = v.frames.map(|f| format!(" · {f} frames")).unwrap_or_default();
                info_row(ui, "Length", format!("{}{frames}", units::duration(d)));
            }
            let dynamic = match m.dynamic() {
                Dynamic::Sdr => "SDR",
                Dynamic::Hdr10 => "HDR10",
                Dynamic::Hlg => "HLG HDR",
            };
            let profile = if v.profile.is_empty() { String::new() } else { format!(" {}", v.profile) };
            let codec = if v.codec_long.is_empty() { &v.codec } else { &v.codec_long };
            info_row(ui, "Video", format!("{codec}{profile} · {}-bit · {dynamic}", v.bit_depth));
            let rate = m.bit_rate.map(|b| format!(" · {}", units::bitrate(b))).unwrap_or_default();
            info_row(ui, "File", format!("{}{rate} · {}", units::bytes(m.file_size), m.container));
            let audio = if m.audio.is_empty() {
                "none".to_string()
            } else {
                m.audio
                    .iter()
                    .map(|a| format!("{} {}{}", a.codec.to_uppercase(), units::channels(a.channels), a.language.as_ref().map(|l| format!(" ({l})")).unwrap_or_default()))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            info_row(ui, "Audio", audio);
            if !m.subtitles.is_empty() {
                let subs = m.subtitles.iter().map(|s| s.language.clone().unwrap_or_else(|| s.codec.clone())).collect::<Vec<_>>().join(", ");
                info_row(ui, "Subtitles", subs);
            }
        });
        if !offer.notes.is_empty() {
            ui.add_space(8.0);
            for n in &offer.notes {
                ui.label(RichText::new(format!("•  {n}")).size(13.0));
            }
        }
    });
}

/// A radio choice with a grey explanation under it. Returns whether it was clicked.
fn choice<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, this: T, title: String, blurb: &str, enabled: bool, recommended: bool) -> bool {
    let mut changed = false;
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal(|ui| {
            changed = ui.radio_value(value, this, RichText::new(title).size(15.0)).changed();
            if recommended {
                ui.label(RichText::new("Recommended").small().color(GOOD));
            }
        });
        if !blurb.is_empty() {
            ui.indent("blurb", |ui| ui.label(RichText::new(blurb).weak().size(13.0)));
        }
    });
    ui.add_space(4.0);
    changed
}

fn options_screen(ui: &mut egui::Ui, state: &mut OptionsState, config: &Config) -> Option<Action> {
    let mut action = None;
    video_card(ui, &state.offer);
    let rec = state.offer.recommended;
    let mut changed = false;

    section(ui, "Upscale to");
    for r in state.offer.resolutions.clone() {
        let factor = f64::from(r.short) / f64::from(state.offer.media.short_side());
        changed |= choice(ui, &mut state.choices.resolution, r.short, r.label(), &format!("{factor:.1}× the original size"), true, r.short == rec.resolution);
    }

    section(ui, "Method");
    let (fast_label, fast_blurb) = match state.offer.engine {
        Engine::Nvidia => (Method::Fast.label(), Method::Fast.blurb()),
        Engine::Cpu => ("Fast (Lanczos scaling)", "Sharp Lanczos scaling. Running on the CPU because the GPU encoder is unavailable."),
    };
    changed |= choice(ui, &mut state.choices.method, Method::Fast, fast_label.into(), fast_blurb, true, rec.method == Method::Fast);
    let scratch = state.offer.resolution(state.choices.resolution).map(|r| state.offer.ai_scratch_bytes(r)).unwrap_or(0);
    let fits = state.scratch_free.is_none_or(|free| job::scratch_fits(scratch, free));
    let ai_blurb = match &state.offer.ai {
        Ok(()) if fits => {
            let free = state.scratch_free.map(|f| format!(" ({} free)", units::bytes(f))).unwrap_or_default();
            format!("{} Needs about {} of temporary disk space{free}.", Method::Ai.blurb(), units::bytes(scratch))
        }
        Ok(()) => format!(
            "Needs about {} of temporary disk space, but only {} is free. Set work_dir in upscaler.toml to a bigger drive, or pick a smaller size.",
            units::bytes(scratch),
            units::bytes(state.scratch_free.unwrap_or(0))
        ),
        Err(why) => why.clone(),
    };
    let ai_usable = state.offer.ai.is_ok() && fits;
    if !ai_usable && state.choices.method == Method::Ai {
        state.choices.method = Method::Fast;
    }
    changed |= choice(ui, &mut state.choices.method, Method::Ai, Method::Ai.label().into(), &ai_blurb, ai_usable, rec.method == Method::Ai);

    section(ui, "Format");
    let res = state.offer.resolution(state.choices.resolution).cloned();
    for c in [Codec::Av1, Codec::Hevc, Codec::H264] {
        let why_not = match &res {
            Some(r) => state.offer.why_not(c, r),
            None => Some("Pick a size first."),
        };
        let bits = if c.ten_bit() { " · 10-bit" } else { "" };
        changed |= choice(ui, &mut state.choices.codec, c, format!("{}{bits}", c.label()), why_not.unwrap_or(c.blurb()), why_not.is_none(), c == rec.codec);
    }

    section(ui, "Quality");
    ui.horizontal(|ui| {
        for q in [Quality::Balanced, Quality::High, Quality::Maximum] {
            changed |= ui.selectable_value(&mut state.choices.quality, q, RichText::new(q.label()).size(15.0)).changed();
        }
    });
    ui.label(RichText::new(state.choices.quality.blurb()).weak().size(13.0));

    ui.add_space(12.0);
    egui::CollapsingHeader::new("More options").show(ui, |ui| {
        ui.label(RichText::new("Container").strong());
        changed |= choice(ui, &mut state.choices.container, Container::Mkv, "MKV".into(), "Keeps every audio and subtitle track exactly as it is.", true, true);
        let losses = state.offer.mp4_losses();
        let mp4_blurb = if losses.is_empty() { "Plays on the widest range of devices.".to_string() } else { format!("Plays on more devices. {}", losses.join(" ")) };
        changed |= choice(ui, &mut state.choices.container, Container::Mp4, "MP4".into(), &mp4_blurb, true, false);
        if state.offer.media.video.interlaced || state.choices.deinterlace {
            ui.checkbox(&mut state.choices.deinterlace, "Deinterlace (the source is interlaced)");
        }
        ui.add_space(6.0);
        ui.label(RichText::new("Save as").strong());
        ui.horizontal_wrapped(|ui| {
            ui.label(state.output.display().to_string());
            if ui.button("Change…").clicked() {
                let ext = state.choices.container.ext();
                let mut dialog = rfd::FileDialog::new().set_title("Save the upscaled video as").add_filter(ext.to_uppercase(), &[ext]);
                if let Some(dir) = state.output.parent() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(name) = state.output.file_name() {
                    dialog = dialog.set_file_name(name.to_string_lossy());
                }
                if let Some(path) = dialog.save_file() {
                    state.output = path;
                    state.custom_output = true;
                    changed = true;
                }
            }
        });
        if state.offer.engine == Engine::Nvidia && !state.offer.gpu_decode {
            ui.weak("The CPU decodes this file (the card's decoder can't), then the card scales and encodes it.");
        }
        if state.choices.method == Method::Ai {
            let place = job::scratch_dir(&config.work_dir);
            ui.weak(format!("AI frames are kept in {} while it works (set work_dir in upscaler.toml to change).", place.display()));
        }
    });
    if changed {
        refresh_output(state);
    }

    ui.add_space(18.0);
    let same_file = state.output == state.offer.media.path;
    if same_file {
        let err = ui.visuals().error_fg_color;
        ui.label(RichText::new("The output can't replace the original. Choose another name under More options.").color(err));
    } else if state.output.exists() {
        let warn = ui.visuals().warn_fg_color;
        ui.label(RichText::new("A file with this name already exists and will be replaced.").color(warn));
    }
    ui.horizontal(|ui| {
        let start = egui::Button::new(RichText::new("Start upscaling").size(17.0).strong()).min_size(egui::vec2(200.0, 40.0));
        if ui.add_enabled(!same_file, start).clicked() {
            action = Some(Action::Start);
        }
        if ui.button("Choose a different video").clicked() {
            action = Some(Action::Pick);
        }
    });
    ui.add_space(10.0);
    action
}

fn working_screen(ui: &mut egui::Ui, w: &mut WorkState) -> Option<Action> {
    let o = &w.options;
    ui.add_space(30.0);
    card(ui, |ui| {
        ui.label(RichText::new(o.offer.media.file_name()).strong().size(17.0));
        if let Some(r) = o.offer.resolution(o.choices.resolution) {
            let method = if o.choices.method == Method::Ai { "AI" } else { "Fast" };
            ui.weak(format!("To {} · {method} · {} · {} quality", r.label(), o.choices.codec.label(), o.choices.quality.label()));
        }
        ui.add_space(14.0);
        let p = &w.progress;
        ui.label(if w.cancelling {
            "Stopping…"
        } else if p.stage.is_empty() {
            "Starting…"
        } else {
            &p.stage
        });
        let bar = match p.fraction {
            Some(f) => egui::ProgressBar::new(f).show_percentage(),
            None => egui::ProgressBar::new(0.0).animate(true),
        };
        ui.add(bar.desired_height(24.0));
        ui.add_space(6.0);
        let mut facts = vec![format!("{} elapsed", units::duration(w.started.elapsed().as_secs_f64()))];
        if let Some(fps) = p.fps {
            facts.push(format!("{fps:.0} frames/s"));
        }
        if let Some(speed) = p.speed {
            facts.push(format!("{speed:.1}× real time"));
        }
        if let Some(eta) = p.eta {
            facts.push(format!("about {} left", units::duration(eta.as_secs_f64())));
        }
        ui.weak(facts.join(" · "));
        ui.add_space(14.0);
        if ui.add_enabled(!w.cancelling, egui::Button::new("Cancel")).clicked() {
            w.cancel.cancel();
            w.cancelling = true;
        }
    });
    None
}

/// Explorer's `/select,` must be unquoted with only the path in quotes. `Command::arg` would quote
/// the whole argument when the path has spaces, and Explorer then opens Documents instead.
/// Windows paths can't contain `"`, so wrapping the path is enough.
fn explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", path.display())
}

fn reveal(path: &Path) {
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

fn play(path: &Path) {
    #[cfg(windows)]
    let result = tools::command("explorer".as_ref()).arg(path).spawn();
    #[cfg(not(windows))]
    let result = tools::command("xdg-open".as_ref()).arg(path).spawn();
    if let Err(e) = result {
        tracing::warn!("could not open the video: {e}");
    }
}

fn finished_screen(ui: &mut egui::Ui, output: &Path, took: Duration) -> Option<Action> {
    let mut action = None;
    ui.add_space(30.0);
    card(ui, |ui| {
        ui.label(RichText::new("Finished").strong().size(20.0).color(GOOD));
        ui.add_space(6.0);
        ui.label(output.display().to_string());
        let size = std::fs::metadata(output).map(|m| units::bytes(m.len())).unwrap_or_default();
        ui.weak(format!("{size} · took {}", units::duration(took.as_secs_f64())));
        ui.add_space(14.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Play").clicked() {
                play(output);
            }
            if ui.button("Show in folder").clicked() {
                reveal(output);
            }
            if ui.button("Upscale another video").clicked() {
                action = Some(Action::Pick);
            }
            if ui.button("Back to options").clicked() {
                action = Some(Action::Back);
            }
        });
    });
    action
}

fn failed_screen(ui: &mut egui::Ui, message: &str, has_options: bool) -> Option<Action> {
    let mut action = None;
    ui.add_space(30.0);
    card(ui, |ui| {
        let err = ui.visuals().error_fg_color;
        ui.label(RichText::new("Something went wrong").strong().size(18.0).color(err));
        ui.add_space(6.0);
        // Selectable, so the message can be copied into a search or a bug report.
        let mut text = message.to_string();
        ui.add(egui::TextEdit::multiline(&mut text).desired_rows(4).desired_width(f32::INFINITY));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if has_options && ui.button("Back to options").clicked() {
                action = Some(Action::Back);
            }
            if ui.button("Choose another video").clicked() {
                action = Some(Action::Pick);
            }
            if !has_options && ui.button("Start over").clicked() {
                action = Some(Action::Restart);
            }
        });
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_select_quotes_only_the_path() {
        let p = Path::new(r"C:\My Videos\clip (upscaled 3840x2160).mkv");
        assert_eq!(explorer_select_arg(p), r#"/select,"C:\My Videos\clip (upscaled 3840x2160).mkv""#);
    }
}
