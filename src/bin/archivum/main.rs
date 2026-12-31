//! Archivum: finds your pictures and videos by what is in them, what is said in them, or their
//! name, and shows which ones you have twice. The work is done in [`upscaler::archive`].

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod duplicates;
mod folders;
mod pictures;
mod search;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Margin, RichText};

use upscaler::archive::find::{Finder, Hit, Query, Sorted};
use upscaler::archive::index::Counts;
#[cfg(test)]
use upscaler::archive::index::Entry;
use upscaler::archive::scan::News;
use upscaler::archive::twins::Twins;
use upscaler::archive::worker::{self, Worker};
use upscaler::archive::{self, Settings, sight, speech};
use upscaler::config::Config;
use upscaler::handover::{self, Window};
use upscaler::outbox::{Outbox, What};
use upscaler::shell;
use upscaler::tools::Tools;
use upscaler::ui::face::GetModels;
use upscaler::ui::theme::{self, BAD, GOOD, TEXT, WARN, WEAK};

use pictures::Pictures;

const WINDOW: [f32; 2] = [1280.0, 820.0];
const SMALLEST: [f32; 2] = [860.0, 560.0];
/// How often the folders are looked through again while the window is open.
const AGAIN: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Search,
    Duplicates,
    Folders,
}

/// Questions for the thread that has the index open.
enum Ask {
    Find(u64, Query),
    Twins,
    About,
    Remove(Vec<Sorted>),
    TryAgain,
}

enum Reply {
    Found(u64, Result<Vec<Hit>, String>),
    Twins(Result<Vec<Twins>, String>),
    About(Counts, Vec<(PathBuf, String)>),
    Removed(Vec<i64>, Vec<String>),
    /// Every file with a problem may be looked at again.
    Again,
    Problem(String),
}

fn main() -> eframe::Result {
    if std::env::args_os().nth(1).is_some_and(|a| a == worker::FLAG) {
        worker::work();
        return Ok(());
    }
    upscaler::logging::init(archive::APP_NAME);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        upscaler::update::sweep_previous(dir);
    }
    let window = match archive::data_dir().map(|d| Window::claim(&d).map(|w| (d, w))) {
        Some(Ok((dir, None))) => {
            if let Err(e) = handover::send(&dir, &[]) {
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
    let size = saved.window.map_or(WINDOW, |[w, h]| [w.clamp(SMALLEST[0], 8000.0), h.clamp(SMALLEST[1], 5000.0)]);
    let viewport = egui::ViewportBuilder::default()
        .with_title(archive::APP_NAME)
        .with_icon(upscaler::ui::icon(include_bytes!("../../../assets/icons/archivum.png")))
        .with_inner_size(size)
        .with_min_inner_size(SMALLEST)
        .with_maximized(saved.maximized)
        .with_drag_and_drop(true);
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        archive::APP_NAME,
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            let app = App::new(&cc.egui_ctx, window, std::env::current_exe().ok());
            app.newer.watch(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

pub struct App {
    ctx: egui::Context,
    window: Option<Window>,
    /// The program that is started as the indexer; none in tests.
    program: Option<PathBuf>,
    settings: Settings,
    config: Config,
    tools: Result<Arc<Tools>, String>,
    get_tools: upscaler::ui::ffmpeg::Getter,
    get_eyes: GetModels,
    get_ears: GetModels,
    eyes: bool,
    ears: bool,
    page: Page,

    asks: Sender<Ask>,
    replies: Receiver<Reply>,
    query: Query,
    /// Text that was typed and not searched for yet.
    typed: Option<Instant>,
    asked: u64,
    finding: bool,
    hits: Vec<Hit>,
    find_error: Option<String>,
    open: Option<Hit>,
    playing: bool,
    player: Option<shell::Player>,

    counts: Counts,
    problems: Vec<(PathBuf, String)>,
    twins: Option<Vec<Twins>>,
    comparing: bool,
    /// Files that are to go.
    ticked: HashSet<i64>,
    sure: bool,
    removing: bool,

    worker: Option<Worker>,
    news: Option<News>,
    missing: Vec<PathBuf>,
    next_round: Instant,
    refreshed: Instant,

    pictures: Pictures,
    looked_for_mail: Instant,
    /// What went wrong, and what went well.
    problem: Option<String>,
    note: Option<(String, Instant)>,
    newer: upscaler::ui::news::Notice,
}

/// Has the index open, and answers one question after the other.
fn answer(models: PathBuf, asks: Receiver<Ask>, tx: Sender<Reply>, ctx: egui::Context) {
    let mut finder: Option<Finder> = None;
    let mut next = None;
    loop {
        let ask = match next.take() {
            Some(a) => a,
            None => match asks.recv_timeout(Duration::from_secs(60)) {
                Ok(a) => a,
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(f) = &mut finder {
                        f.rest();
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            },
        };
        // Of several searches only the last one matters.
        if let Ask::Find(..) = ask
            && let Ok(a) = asks.try_recv()
        {
            let newer = matches!(a, Ask::Find(..));
            next = Some(a);
            if newer {
                continue;
            }
        }
        if finder.is_none() {
            match archive::index_path().ok_or_else(|| anyhow::anyhow!("There is no folder for the index.")).and_then(|p| Finder::open(&p, &models, archive::Private::read)) {
                Ok(f) => finder = Some(f),
                Err(e) => {
                    let _ = tx.send(Reply::Problem(format!("The index can't be opened: {e:#}")));
                    ctx.request_repaint();
                    continue;
                }
            }
        }
        let Some(f) = &mut finder else { continue };
        let text = |e: anyhow::Error| format!("{e:#}");
        let reply = match ask {
            Ask::Find(n, q) => Reply::Found(n, f.find(&q).map_err(text)),
            Ask::Twins => Reply::Twins(f.twins().map_err(text)),
            Ask::About => match f.index().counts().and_then(|c| Ok((c, f.index().problems()?))) {
                Ok((c, p)) => Reply::About(c, p),
                Err(e) => Reply::Problem(text(e)),
            },
            Ask::Remove(groups) => {
                let (gone, wrong) = f.remove(&groups, &|p| shell::recycle_many(p));
                Reply::Removed(gone, wrong)
            }
            Ask::TryAgain => match f.index().try_again() {
                Ok(()) => Reply::Again,
                Err(e) => Reply::Problem(text(e)),
            },
        };
        if tx.send(reply).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn find_tools(config: &Config) -> Result<Arc<Tools>, String> {
    Tools::find(config).map(Arc::new).map_err(|e| format!("{e:#}"))
}

impl App {
    pub fn new(ctx: &egui::Context, window: Option<Window>, program: Option<PathBuf>) -> Self {
        let (config, mut problem) = match Config::load(None) {
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some(format!("{e:#}"))),
        };
        let settings = Settings::load().unwrap_or_else(|e| {
            problem = Some(format!("The settings can't be read: {e:#}"));
            Settings::default()
        });
        let tools = find_tools(&config);
        let (asks, asked) = channel();
        let (tx, replies) = channel();
        let (models, repaint) = (config.models.clone(), ctx.clone());
        std::thread::spawn(move || answer(models, asked, tx, repaint));
        let mut app = Self {
            ctx: ctx.clone(),
            window,
            program,
            page: if settings.folders.is_empty() { Page::Folders } else { Page::Search },
            eyes: sight::installed(&config.models).is_some(),
            ears: speech::installed(&config.models).is_some(),
            settings,
            pictures: Pictures::new(ctx, tools.clone().ok()),
            tools,
            get_tools: Default::default(),
            get_eyes: GetModels::new("search models", &sight::FILES, "SigLIP 2 by Google (Apache 2.0). It runs on your PC only. Checked after the download."),
            get_ears: GetModels::new("speech models", &speech::FILES, "Whisper by OpenAI (MIT). It runs on your PC only. Checked after the download."),
            config,
            asks,
            replies,
            query: Query::default(),
            typed: None,
            asked: 0,
            finding: false,
            hits: Vec::new(),
            find_error: None,
            open: None,
            playing: false,
            player: shell::player(),
            counts: Counts::default(),
            problems: Vec::new(),
            twins: None,
            comparing: false,
            ticked: HashSet::new(),
            sure: false,
            removing: false,
            worker: None,
            news: None,
            missing: Vec::new(),
            next_round: Instant::now(),
            refreshed: Instant::now(),
            looked_for_mail: Instant::now(),
            problem,
            note: None,
            newer: Default::default(),
        };
        app.search();
        app.ask(Ask::About);
        app
    }

    fn ask(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }

    fn search(&mut self) {
        self.typed = None;
        self.asked += 1;
        self.finding = true;
        self.ask(Ask::Find(self.asked, self.query.clone()));
    }

    /// Changes the settings on disk and here, and looks through the folders again.
    fn change(&mut self, f: impl FnOnce(&mut Settings)) {
        match Settings::change(f) {
            Ok(s) => self.settings = s,
            Err(e) => self.problem = Some(format!("The settings can't be saved: {e:#}")),
        }
        self.start_over();
    }

    /// Stops the indexer; the next one starts at once and reads the settings anew.
    fn start_over(&mut self) {
        if let Some(w) = self.worker.take() {
            // Stopping may take a moment.
            std::thread::spawn(move || drop(w));
        }
        self.next_round = Instant::now();
    }

    fn add_folder(&mut self, dir: &Path) {
        self.change(|s| s.add_folder(dir));
    }

    fn is_working(&self) -> bool {
        self.worker.is_some()
    }

    fn receive(&mut self) {
        while let Ok(r) = self.replies.try_recv() {
            match r {
                Reply::Found(n, result) => {
                    if n != self.asked {
                        continue;
                    }
                    self.finding = false;
                    match result {
                        Ok(h) => (self.hits, self.find_error) = (h, None),
                        Err(e) => (self.hits, self.find_error) = (Vec::new(), Some(e)),
                    }
                }
                Reply::Twins(result) => {
                    self.comparing = false;
                    match result {
                        Ok(t) => {
                            let there: HashSet<i64> = t.iter().flat_map(|t| t.files.iter().map(|e| e.id)).collect();
                            self.ticked.retain(|id| there.contains(id));
                            self.twins = Some(t);
                        }
                        Err(e) => self.problem = Some(e),
                    }
                }
                Reply::About(c, p) => (self.counts, self.problems) = (c, p),
                Reply::Removed(gone, wrong) => {
                    self.removing = false;
                    self.ticked.retain(|id| !gone.contains(id));
                    self.hits.retain(|h| !gone.contains(&h.entry.id));
                    if self.open.as_ref().is_some_and(|h| gone.contains(&h.entry.id)) {
                        self.open = None;
                    }
                    if !gone.is_empty() {
                        self.note = Some((format!("{} in the Recycle Bin now.", files(gone.len())), Instant::now()));
                    }
                    if !wrong.is_empty() {
                        self.problem = Some(wrong.join("\n"));
                    }
                    self.comparing = true;
                    self.ask(Ask::Twins);
                    self.ask(Ask::About);
                }
                Reply::Again => self.start_over(),
                Reply::Problem(e) => {
                    self.finding = false;
                    self.problem = Some(e);
                }
            }
        }
    }

    /// Hears from the indexer, and starts it when it is time.
    fn look_after_worker(&mut self) {
        let mut done = false;
        if let Some(w) = &mut self.worker {
            // Asked first, so that no last words are missed.
            let running = w.is_running();
            for n in w.news() {
                match n {
                    News::Missing(p) => self.missing.push(p),
                    News::Problem(e) => self.problem = Some(e),
                    n => self.news = Some(n),
                }
            }
            if !running {
                self.worker = None;
                self.next_round = Instant::now() + AGAIN;
                done = true;
            }
        }
        // New things show up while the work goes on, but not so often that the window is restless.
        if done || (self.is_working() && self.refreshed.elapsed() > Duration::from_secs(5)) {
            self.refreshed = Instant::now();
            self.ask(Ask::About);
            if done || self.hits.len() < 20 {
                self.search();
            }
            if done && self.twins.is_some() {
                self.comparing = true;
                self.ask(Ask::Twins);
            }
        }
        if self.worker.is_none() && self.tools.is_ok() && Instant::now() >= self.next_round && let Some(program) = &self.program {
            // With no folders left, a round clears the index.
            if self.settings.folders.is_empty() && self.counts.files == 0 {
                return;
            }
            self.missing.clear();
            let ctx = self.ctx.clone();
            match Worker::start(program, move || ctx.request_repaint()) {
                Ok(w) => (self.worker, self.news) = (Some(w), Some(News::Listing)),
                Err(e) => {
                    self.problem = Some(format!("{e:#}"));
                    self.next_round = Instant::now() + AGAIN;
                }
            }
        }
    }

    fn look_for_mail(&mut self) {
        self.ctx.request_repaint_after(handover::LOOK);
        if self.looked_for_mail.elapsed() < handover::LOOK {
            return;
        }
        self.looked_for_mail = Instant::now();
        if self.window.as_ref().and_then(Window::take).is_some() {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    /// Sends a file to another app of the ecosystem, starting it if need be.
    fn open_in(&mut self, app: &str, program: &str, dir: Option<PathBuf>, file: &Path) {
        let program = std::env::current_exe().map(|p| p.with_file_name(program)).unwrap_or_default();
        let sent = dir.ok_or_else(|| anyhow::anyhow!("There is no settings folder.")).and_then(|d| handover::open_in(&d, &program, &[file.to_path_buf()]));
        match sent {
            Ok(()) => self.note = Some((format!("Sent to {app}."), Instant::now())),
            Err(e) => self.problem = Some(format!("{app} didn't open: {e:#}")),
        }
    }

    fn send_to_phone(&mut self, phone: &upscaler::outbox::Phone, file: &Path) {
        let sent = Outbox::open().ok_or_else(|| anyhow::anyhow!("There is no settings folder.")).and_then(|o| o.send(phone, What::File(file.to_path_buf())));
        match sent {
            Ok(_) => self.note = Some((format!("On its way to {}. Officina hands it over.", phone.name), Instant::now())),
            Err(e) => self.problem = Some(format!("{e:#}")),
        }
    }

    /// What the indexer is doing, with a colour for its lamp.
    fn status(&self) -> (String, egui::Color32) {
        if self.tools.is_err() {
            return ("FFMPEG IS MISSING".into(), BAD);
        }
        if self.is_working() {
            let text = match &self.news {
                Some(News::Looking { done, of }) => format!("LOOKING {done} / {of}"),
                Some(News::Listening { done, of }) => format!("LISTENING {done} / {of}"),
                Some(News::Comparing) => "COMPARING".into(),
                Some(News::Waiting) => return ("WAITS FOR A RUNNING JOB".into(), WARN),
                _ => "READING FOLDERS".into(),
            };
            return (text, WARN);
        }
        if !self.eyes && !self.settings.folders.is_empty() {
            return ("SEARCH MODELS ARE MISSING".into(), WARN);
        }
        (files(self.counts.files as usize).to_uppercase(), GOOD)
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top").exact_size(theme::TOP_BAR_HEIGHT).frame(theme::top_bar_frame()).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(theme::strong("ARCHIVUM", 15.0));
                ui.add_space(14.0);
                for (page, name) in [(Page::Search, "SEARCH"), (Page::Duplicates, "DUPLICATES"), (Page::Folders, "FOLDERS")] {
                    if theme::pill_button(ui, name, theme::ACCENT, self.page == page).clicked() {
                        self.page = page;
                        self.sure = false;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, color) = self.status();
                    theme::pill_dot(ui, text, color).on_hover_text("The index is made on your processor, at the lowest priority. Nothing leaves this PC.");
                    if let Some((note, since)) = &self.note {
                        if since.elapsed() < Duration::from_secs(8) {
                            ui.label(theme::mono(note, 11.0, GOOD));
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                        } else {
                            self.note = None;
                        }
                    }
                });
            });
        });
    }

    fn problem_bar(&mut self, ui: &mut egui::Ui) {
        let Some(problem) = self.problem.clone() else { return };
        egui::Panel::top("problem").frame(theme::panel_frame(theme::ACCENT_SOFT).inner_margin(Margin::symmetric(14, 6))).show(ui, |ui| {
            ui.horizontal_top(|ui| {
                if theme::micro_btn(ui, "OK").clicked() {
                    self.problem = None;
                }
                egui::ScrollArea::vertical().max_height(90.0).show(ui, |ui| ui.add(egui::Label::new(RichText::new(problem).size(12.0).color(TEXT)).wrap()));
            });
        });
    }
}

/// "1 file", "2 files".
fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// A text the size of a remark.
fn small(text: impl Into<String>) -> RichText {
    RichText::new(text).size(11.5).color(WEAK)
}

fn name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn shorten(text: &str, most: usize) -> String {
    if text.chars().count() <= most { text.into() } else { text.chars().take(most.saturating_sub(1)).chain(['…']).collect() }
}

impl eframe::App for App {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive();
        self.look_after_worker();
        self.look_for_mail();
        match self.typed {
            Some(t) if t.elapsed() >= Duration::from_millis(300) => self.search(),
            Some(_) => self.ctx.request_repaint_after(Duration::from_millis(100)),
            None => {}
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        for d in dropped.iter().filter(|d| d.is_dir()) {
            self.page = Page::Folders;
            self.add_folder(d);
        }
        self.newer.show(ui);
        self.top_bar(ui);
        self.problem_bar(ui);
        match self.page {
            Page::Search => self.search_page(ui),
            Page::Duplicates => self.duplicates_page(ui),
            Page::Folders => self.folders_page(ui),
        }
        upscaler::ui::drop_overlay(ui, "DROP A FOLDER TO ADD IT TO THE LIBRARY");
        self.pictures.turn();
        ui.ctx().input(|i| {
            let v = i.viewport();
            self.settings.maximized = v.maximized.unwrap_or(false);
            if !self.settings.maximized && v.minimized != Some(true) && let Some(r) = v.inner_rect {
                self.settings.window = Some([r.width(), r.height()]);
            }
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let (window, maximized) = (self.settings.window, self.settings.maximized);
        if let Err(e) = Settings::change(|s| (s.window, s.maximized) = (window, maximized)) {
            tracing::warn!("the window's size wasn't saved: {e:#}");
        }
        self.worker = None;
    }
}
