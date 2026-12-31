//! What happens around the window's own queue: the background server's items, choosing from a
//! playlist, followed channels, the watched folder, and what to do when everything is done.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use upscaler::client::{Client, Do, Seen};
use upscaler::fetch::{self, Playlist};
use upscaler::follow::{Follows, Shown};
use upscaler::options::Wish;
use upscaler::power::{self, WhenDone};
use upscaler::queue::{IngestMode, ItemSnapshot, ItemState, QueueEvent};
use upscaler::{comfy, gallery_page, make, server, units};

use crate::theme::{self, ACCENT_HI, BAD, DIVIDER, GOOD, RADIUS, TEXT, WARN, WEAK};
use crate::{Action, App, Msg, Status, presets};

/// How long the user has to stop the PC from going to sleep.
const COUNTDOWN: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });
/// How often to look again whether the user's own ComfyUI is still working.
const LOOK_AGAIN: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum Auto {
    /// One of the background server's items.
    Server(u64, Do),
    ServerStartAll,
    ServerPlay(u64),
    ServerReveal(u64),
    /// Opens a background server item's local file in Officina Studio (removing it from the daemon if Ready).
    ServerTake(u64),
    /// The first open playlist: only the video its link names, the ticked ones, or follow it.
    JustThis,
    AddTicked,
    Follow,
    ClosePlaylist,
    TogglePanel,
    Unfollow(String),
    SetFollowMode(String, IngestMode),
    /// The preset for a channel's new videos, and for the watched folder.
    SetFollowPreset(String, Option<String>),
    SetWatchPreset(Option<String>),
    CheckFollows,
    SetWatch(bool),
    PickWatchFolder,
    PickWatchOutput,
    SetYtdlpUpdates(bool),
    WhenDone(WhenDone),
    CancelCountdown,
    /// Close although something is running, or don't.
    Close(bool),
}

pub enum News {
    /// What the background server has; none: there is no background server.
    Server(Option<Seen>),
    ServerTaken(PathBuf),
    Thumb(u64, Option<egui::ColorImage>),
    ServerFailed(String),
    Playlist(String, Result<Playlist, String>),
    /// Whether a link is a page with pictures to choose from.
    Gallery(String, bool),
    Follows(Result<Vec<Shown>, String>),
    FollowDone(Result<String, String>),
    /// Whether the user's own ComfyUI is working.
    ComfyBusy(bool),
    PowerFailed(String),
}

/// A playlist or channel link waiting for the user's choice.
pub struct Picker {
    pub url: String,
    /// A page with pictures instead.
    pictures: bool,
    asked: bool,
    list: Option<Result<Playlist, String>>,
    ticked: HashSet<usize>,
    mode: IngestMode,
    following: bool,
}

#[derive(Default)]
pub struct AutoState {
    pub server: Option<Seen>,
    thumbs: HashMap<u64, Option<egui::TextureHandle>>,
    server_error: Option<String>,
    pub pickers: VecDeque<Picker>,
    /// Links that may be pages with pictures: being found out.
    pub looking: Vec<String>,
    pub panel: bool,
    follows: Vec<Shown>,
    busy: bool,
    note: Option<Result<String, String>>,
    pub when_done: WhenDone,
    /// Something was running since `when_done` was chosen.
    worked: bool,
    countdown: Option<Instant>,
    looked: Option<Instant>,
    pub closing: bool,
    pub close_anyway: bool,
}

/// Follows the background server over `/api/v1/events` SSE when an external daemon is active,
/// with quiet 5-second backoff when no external daemon is listening.
pub fn watch_server(client: Arc<Mutex<Client>>, own_server: Arc<AtomicBool>, tx: Sender<Msg>, ctx: egui::Context) {
    let _ = std::thread::Builder::new().name("upscaler-server-view".into()).spawn(move || {
        let mut was_connected = false;
        loop {
            if own_server.load(Ordering::Acquire) {
                if was_connected {
                    was_connected = false;
                    if tx.send(Msg::Auto(News::Server(None))).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            let Some(c) = client.lock().ok().map(|g| g.clone()) else { return };
            if c.token.is_empty() {
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            let connected = stream_server_events(&c, &own_server, &tx, &ctx, &mut was_connected);
            match connected {
                StreamOutcome::GuiClosed => return,
                StreamOutcome::Disconnected => {
                    if was_connected {
                        was_connected = false;
                        if tx.send(Msg::Auto(News::Server(None))).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        }
    });
}

enum StreamOutcome {
    GuiClosed,
    Disconnected,
}

fn stream_server_events(c: &Client, own_server: &AtomicBool, tx: &Sender<Msg>, ctx: &egui::Context, was_connected: &mut bool) -> StreamOutcome {
    let Ok(mut stream) = TcpStream::connect_timeout(&([127, 0, 0, 1], c.port).into(), Duration::from_millis(400)) else {
        return StreamOutcome::Disconnected;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let req = format!(
        "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n",
        c.port, c.token
    );
    if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
        return StreamOutcome::Disconnected;
    }
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line).is_err() || !status_line.contains(" 200 ") {
        return StreamOutcome::Disconnected;
    }
    // Skip HTTP response headers until blank line.
    loop {
        let mut hdr = String::new();
        match reader.read_line(&mut hdr) {
            Ok(0) | Err(_) => return StreamOutcome::Disconnected,
            Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
            Ok(_) => {}
        }
    }
    let mut items: Vec<ItemSnapshot> = Vec::new();
    // Files on their way from a phone are no items yet, and no event tells of them. The server's
    // comment every 15 quiet seconds is when to ask, well within the countdown to sleep.
    let mut receiving = 0;
    let mut line = String::new();
    while !own_server.load(Ordering::Acquire) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return StreamOutcome::Disconnected,
            Ok(_) => {
                if line.starts_with(':') {
                    let now = c.items().map_or(0, |s| s.receiving);
                    if now != receiving {
                        receiving = now;
                        if tx.send(Msg::Auto(News::Server(Some(Seen { items: items.clone(), receiving })))).is_err() {
                            return StreamOutcome::GuiClosed;
                        }
                        ctx.request_repaint();
                    }
                    continue;
                }
                let Some(payload) = line.trim_end().strip_prefix("data:") else { continue };
                let Ok(ev) = serde_json::from_str::<QueueEvent>(payload.trim()) else { continue };
                match ev {
                    QueueEvent::Snapshot { items: snap } => items = snap,
                    QueueEvent::Updated { item } => {
                        if let Some(slot) = items.iter_mut().find(|i| i.id == item.id) {
                            *slot = *item;
                        } else {
                            items.push(*item);
                        }
                    }
                    QueueEvent::Removed { id } => items.retain(|i| i.id != id),
                    QueueEvent::Outbox { .. } => continue,
                }
                *was_connected = true;
                if tx.send(Msg::Auto(News::Server(Some(Seen { items: items.clone(), receiving })))).is_err() {
                    return StreamOutcome::GuiClosed;
                }
                ctx.request_repaint();
            }
        }
    }
    StreamOutcome::Disconnected
}

fn mode_label(m: IngestMode) -> &'static str {
    match m {
        IngestMode::DownloadOnly => "DL ONLY",
        IngestMode::Queue => "QUEUE",
        IngestMode::Upscale => "UPSCALE",
    }
}

impl App {
    fn auto_spawn(&self, name: &str, work: impl FnOnce() -> Option<News> + Send + 'static) {
        self.spawn(name, move |tx| {
            if let Some(news) = work() {
                let _ = tx.send(Msg::Auto(news));
            }
        });
    }

    fn client(&self) -> Client {
        Client { port: self.companion.port, token: self.companion.token.clone() }
    }

    fn call_server(&self, work: impl FnOnce(&Client) -> anyhow::Result<()> + Send + 'static) {
        let client = self.client();
        self.auto_spawn("upscaler-server-call", move || work(&client).err().map(|e| News::ServerFailed(format!("{e:#}"))));
    }

    /// A link the user gave: a playlist or channel is asked about first.
    pub fn link_given(&mut self, url: String) {
        if fetch::is_collection_link(&url) {
            return self.choose_from(url, false);
        }
        let Some(tools) = self.tools().filter(|t| gallery_page::may_be_one(t, &url)).cloned() else {
            return self.add_link(url, None, Wish::default(), None);
        };
        if !self.auto.looking.contains(&url) {
            self.auto.looking.push(url.clone());
            self.auto_spawn("upscaler-gallery", move || {
                let is = gallery_page::is_one(&tools, &url);
                Some(News::Gallery(url, is))
            });
        }
    }

    fn choose_from(&mut self, url: String, pictures: bool) {
        if !self.auto.pickers.iter().any(|p| p.url == url) {
            self.auto.pickers.push_back(Picker { url, pictures, asked: false, list: None, ticked: HashSet::new(), mode: IngestMode::Queue, following: false });
        }
    }

    pub fn auto_news(&mut self, news: News) {
        match news {
            News::Server(seen) => {
                let was_ext = self.companion.external_daemon;
                self.companion.external_daemon = seen.is_some();
                if seen.is_some() && !was_ext {
                    self.companion.sync_local_telemetry();
                    self.companion.rebuild_qr(&self.ctx);
                }
                let gone = self.auto.server.is_some() && seen.is_none();
                if let Some(s) = &seen {
                    self.auto.thumbs.retain(|id, _| s.items.iter().any(|i| i.id == *id));
                    for i in s.items.iter().filter(|i| i.has_thumbnail) {
                        if self.auto.thumbs.contains_key(&i.id) {
                            continue;
                        }
                        self.auto.thumbs.insert(i.id, None);
                        let (client, id) = (self.client(), i.id);
                        self.auto_spawn("upscaler-server-thumb", move || {
                            let png = client.thumbnail(id).ok()?;
                            let icon = eframe::icon_data::from_png_bytes(&png).ok();
                            Some(News::Thumb(id, icon.map(|i| egui::ColorImage::from_rgba_unmultiplied([i.width as usize, i.height as usize], &i.rgba))))
                        });
                    }
                    // Its job gets the graphics memory this window keeps for the next picture.
                    if s.items.iter().any(|i| i.state == ItemState::Working) && self.working().is_none() {
                        self.auto_spawn("upscaler-release", || {
                            upscaler::onnx::release_kept();
                            None
                        });
                    }
                }
                self.auto.server = seen;
                // The phone still needs somebody to answer.
                if gone && self.prefs.companion_enabled {
                    self.companion.start(&self.config, &self.ctx);
                }
            }
            News::ServerTaken(path) => {
                if let Some(id) = self.add(vec![path.clone()]) {
                    self.selected = Some(id);
                } else if let Some(id) = self.items.iter().rfind(|i| i.path == path).map(|i| i.id) {
                    self.selected = Some(id);
                }
            }
            News::Thumb(id, image) => {
                let tex = image.map(|i| self.ctx.load_texture(format!("server-thumb-{id}"), i, egui::TextureOptions::LINEAR));
                self.auto.thumbs.insert(id, tex);
            }
            News::ServerFailed(e) => self.auto.server_error = Some(e),
            News::Playlist(url, result) => {
                if let Some(p) = self.auto.pickers.iter_mut().find(|p| p.url == url) {
                    p.list = Some(result);
                }
            }
            News::Gallery(url, is) => {
                self.auto.looking.retain(|u| *u != url);
                if is {
                    self.choose_from(url, true);
                } else {
                    self.add_link(url, None, Wish::default(), None);
                }
            }
            News::Follows(result) => match result {
                Ok(f) => self.auto.follows = f,
                Err(e) => self.auto.note = Some(Err(e)),
            },
            News::FollowDone(result) => {
                self.auto.busy = false;
                if let Some(p) = self.auto.pickers.front_mut()
                    && p.following
                {
                    p.following = false;
                    if result.is_ok() {
                        self.auto.pickers.pop_front();
                        self.auto.panel = true;
                    }
                }
                self.auto.note = Some(result);
                self.load_follows();
            }
            News::ComfyBusy(busy) => {
                if !busy && self.auto.when_done != WhenDone::Nothing && self.auto.countdown.is_none() && self.all_done() {
                    self.auto.countdown = Some(Instant::now());
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
                }
            }
            News::PowerFailed(e) => self.auto.server_error = Some(e),
        }
    }

    pub fn load_follows(&self) {
        self.auto_spawn("upscaler-follows", || Some(News::Follows(Follows::open()?.shown().map_err(|e| format!("{e:#}")))));
    }

    pub fn auto_do(&mut self, a: Auto) {
        match a {
            Auto::Server(id, what) => {
                self.auto.server_error = None;
                self.call_server(move |c| c.act(id, what));
            }
            Auto::ServerStartAll => self.call_server(Client::start_all),
            Auto::ServerPlay(id) => self.call_server(move |c| {
                crate::play(&c.output(id)?);
                Ok(())
            }),
            Auto::ServerReveal(id) => self.call_server(move |c| {
                crate::reveal(&c.output(id)?);
                Ok(())
            }),
            Auto::ServerTake(id) => {
                self.auto.server_error = None;
                let remove_from_daemon = self.auto.server.as_ref().is_some_and(|s| s.items.iter().any(|i| i.id == id && i.state == ItemState::Ready));
                let client = self.client();
                self.auto_spawn("upscaler-server-take", move || match client.output(id) {
                    Ok(path) => {
                        if remove_from_daemon {
                            let _ = client.act(id, Do::Remove);
                        }
                        Some(News::ServerTaken(path))
                    }
                    Err(e) => Some(News::ServerFailed(format!("{e:#}"))),
                });
            }
            Auto::JustThis => {
                if let Some(p) = self.auto.pickers.pop_front() {
                    self.add_link(p.url, None, Wish::default(), None);
                }
            }
            Auto::AddTicked => {
                let Some(p) = self.auto.pickers.pop_front() else { return };
                let Some(Ok(list)) = p.list else { return };
                for (_, e) in list.entries.into_iter().enumerate().filter(|(k, _)| p.ticked.contains(k)) {
                    self.add_link(e.url, None, Wish::default(), None);
                }
            }
            Auto::Follow => {
                let Some(p) = self.auto.pickers.front_mut() else { return };
                p.following = true;
                let (url, mode, backend) = (p.url.clone(), p.mode, self.companion.bridge.clone());
                self.auto.note = None;
                self.auto_spawn("upscaler-follow-add", move || {
                    let done = Follows::open()?.add(&*backend, &url, mode, Wish::default());
                    Some(News::FollowDone(done.map(|f| format!("Following {}", f.title)).map_err(|e| format!("{e:#}"))))
                });
            }
            Auto::ClosePlaylist => {
                self.auto.note = None;
                self.auto.pickers.pop_front();
            }
            Auto::TogglePanel => {
                self.auto.panel = !self.auto.panel;
                if self.auto.panel {
                    self.auto.note = None;
                    self.load_follows();
                }
            }
            Auto::Unfollow(id) => {
                self.auto.follows.retain(|f| f.id != id);
                self.auto_spawn("upscaler-follows", move || {
                    let all = Follows::open()?;
                    Some(News::Follows(all.remove(&id).and_then(|_| all.shown()).map_err(|e| format!("{e:#}"))))
                });
            }
            Auto::SetFollowMode(id, mode) => {
                self.auto_spawn("upscaler-follows", move || {
                    let all = Follows::open()?;
                    Some(News::Follows(all.set_mode(&id, mode).and_then(|()| all.shown()).map_err(|e| format!("{e:#}"))))
                });
            }
            Auto::SetFollowPreset(id, preset) => {
                self.auto_spawn("upscaler-follows", move || {
                    let all = Follows::open()?;
                    Some(News::Follows(all.set_preset(&id, preset).and_then(|()| all.shown()).map_err(|e| format!("{e:#}"))))
                });
            }
            Auto::SetWatchPreset(preset) => {
                self.prefs.watch.preset = preset;
                self.prefs.save();
                self._chores.wake();
            }
            Auto::CheckFollows => {
                (self.auto.busy, self.auto.note) = (true, None);
                let backend = self.companion.bridge.clone();
                self.auto_spawn("upscaler-follow-check", move || {
                    let done = Follows::open()?.check(&*backend, true);
                    Some(News::FollowDone(
                        done.map(|n| match n {
                            0 => "Nothing new".into(),
                            1 => "1 new video added to the queue".into(),
                            n => format!("{n} new videos added to the queue"),
                        })
                        .map_err(|e| format!("{e:#}")),
                    ))
                });
            }
            Auto::SetWatch(on) => {
                if on && self.prefs.watch.folder.is_none() {
                    return self.auto_do(Auto::PickWatchFolder);
                }
                self.prefs.watch.on = on;
                self.prefs.save();
                self._chores.wake();
            }
            Auto::PickWatchFolder => {
                if let Some(dir) = pick_folder("Folder to watch for new videos and pictures", self.prefs.watch.folder.as_ref()) {
                    let w = &mut self.prefs.watch;
                    if w.output.as_ref() == Some(&dir) {
                        w.output = None;
                    }
                    (w.folder, w.on) = (Some(dir), true);
                    self.prefs.save();
                    self._chores.wake();
                }
            }
            Auto::PickWatchOutput => {
                if let Some(dir) = pick_folder("Folder for the upscaled files", self.prefs.watch.output_dir().as_ref()) {
                    if self.prefs.watch.folder.as_ref() == Some(&dir) {
                        self.auto.note = Some(Err("The upscaled files can't go into the watched folder itself: they would be upscaled again. Pick another folder.".into()));
                        return;
                    }
                    self.prefs.watch.output = Some(dir);
                    self.prefs.save();
                }
            }
            Auto::SetYtdlpUpdates(on) => {
                self.prefs.no_ytdlp_updates = !on;
                self.prefs.save();
            }
            Auto::WhenDone(what) => {
                self.auto.when_done = what;
                (self.auto.worked, self.auto.countdown, self.auto.looked) = (false, None, None);
            }
            Auto::CancelCountdown => self.auto_do(Auto::WhenDone(WhenDone::Nothing)),
            Auto::Close(yes) => {
                self.auto.closing = false;
                if yes {
                    self.auto.close_anyway = true;
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// Nothing is running or about to, here or in the background server.
    fn all_done(&self) -> bool {
        let here = self.items.iter().any(|i| {
            matches!(i.status, Status::Analysing | Status::Queued | Status::Working(_) | Status::Downloading(_) | Status::DownloadWaiting) || i.copy.as_ref().is_some_and(|c| c.result.is_none())
        });
        let there = self.auto.server.as_ref().is_some_and(|s| s.receiving > 0 || s.items.iter().any(ItemSnapshot::busy));
        self.setup.is_some() && !here && !there && !comfy::working() && !make::busy() && server::receiving() == 0 && self.auto.pickers.is_empty() && self.auto.looking.is_empty() && !self.auto.busy
    }

    /// Something that closing the window would stop.
    fn would_stop(&self) -> bool {
        self.items.iter().any(|i| matches!(i.status, Status::Working(_) | Status::Downloading(_)) || i.copy.as_ref().is_some_and(|c| c.result.is_none())) || comfy::working() || make::busy() || server::receiving() > 0
    }

    /// Called for every frame, before drawing.
    pub fn auto_tick(&mut self, ctx: &egui::Context) {
        // Playlists whose list hasn't been asked for yet.
        if let Some(tools) = self.tools().cloned() {
            let sign_in = self.prefs.sign_in();
            let urls: Vec<String> = self.auto.pickers.iter_mut().filter(|p| !p.asked).map(|p| {
                p.asked = true;
                p.url.clone()
            }).collect();
            for url in urls {
                let (tools, sign_in) = (tools.clone(), sign_in.clone());
                self.auto_spawn("upscaler-playlist", move || {
                    let list = fetch::playlist(&tools, &url, sign_in.as_ref(), server::MAX_LISTED).map_err(|e| format!("{e:#}"));
                    Some(News::Playlist(url, list))
                });
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.auto.close_anyway && self.would_stop() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.auto.closing = true;
        }
        if self.auto.closing && !self.would_stop() {
            self.auto.closing = false;
        }
        if self.auto.when_done == WhenDone::Nothing {
            return;
        }
        if !self.all_done() {
            (self.auto.worked, self.auto.countdown, self.auto.looked) = (true, None, None);
        } else if let Some(since) = self.auto.countdown {
            if since.elapsed() >= COUNTDOWN {
                let what = self.auto.when_done;
                self.auto_do(Auto::WhenDone(WhenDone::Nothing));
                self.save_queue();
                self.auto_spawn("upscaler-power", move || power::now(what).err().map(|e| News::PowerFailed(format!("{e:#}"))));
            }
        } else if self.auto.worked && self.auto.looked.is_none_or(|l| l.elapsed() >= LOOK_AGAIN) {
            self.auto.looked = Some(Instant::now());
            self.auto_spawn("upscaler-comfy-look", || Some(News::ComfyBusy(comfy::users_comfy_busy())));
        }
        ctx.request_repaint_after(Duration::from_millis(if self.auto.countdown.is_some() { 250 } else { 1000 }));
    }

    pub fn auto_modal_open(&self) -> bool {
        self.auto.panel || self.auto.closing || self.auto.countdown.is_some() || !self.auto.pickers.is_empty()
    }
}

fn pick_folder(title: &str, from: Option<&PathBuf>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(dir) = from {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_folder()
}

// ---------------------------------------------------------------------------------------
// Drawing

/// The background server's items, under the window's own.
pub fn server_section(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let Some(seen) = &app.auto.server else { return };
    if seen.items.is_empty() {
        return;
    }
    let mut act = |a| actions.push(Action::Auto(a));
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(theme::mono(format!("BACKGROUND SERVER [{}]", seen.items.len()), 11.0, WEAK)).on_hover_text("Items the background server works on, mostly from your phone");
        if seen.items.iter().filter(|i| i.state == ItemState::Ready).count() > 1 {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, "START ALL").clicked() {
                    act(Auto::ServerStartAll);
                }
            });
        }
    });
    if let Some(e) = &app.auto.server_error {
        ui.add(egui::Label::new(RichText::new(e).size(11.0).color(BAD)).wrap());
    }
    for i in &seen.items {
        egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(7)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.push_id(("server", i.id), |ui| {
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(56.0, 36.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, RADIUS, Color32::BLACK);
                    if let Some(Some(t)) = app.auto.thumbs.get(&i.id) {
                        let size = t.size_vec2();
                        let inner = egui::Rect::from_center_size(rect.center(), size * (rect.width() / size.x).min(rect.height() / size.y));
                        ui.painter().image(t.id(), inner, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE);
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(egui::Label::new(theme::strong(&i.name, 12.0)).truncate());
                        let (line, color) = server_line(i);
                        let l = ui.add(egui::Label::new(theme::mono(line, 10.5, color)).truncate());
                        if let Some(e) = &i.error {
                            l.on_hover_text(e);
                        }
                        if matches!(i.state, ItemState::Working | ItemState::Downloading) {
                            theme::progress(ui, i.fraction, 3.0);
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    match i.state {
                        ItemState::Ready => {
                            if theme::micro_btn(ui, "START").clicked() {
                                act(Auto::Server(i.id, Do::Start));
                            }
                            if theme::micro_btn(ui, "OPEN IN STUDIO").on_hover_text("Open in Officina Studio to inspect, preview, trim, or edit").clicked() {
                                act(Auto::ServerTake(i.id));
                            }
                        }
                        ItemState::Working | ItemState::Downloading | ItemState::Queued => {
                            if theme::micro_btn(ui, "STOP").clicked() {
                                act(Auto::Server(i.id, Do::Cancel));
                            }
                        }
                        ItemState::Failed | ItemState::DownloadFailed => {
                            if theme::micro_btn(ui, "RETRY").clicked() {
                                act(Auto::Server(i.id, Do::Retry));
                            }
                        }
                        ItemState::Done if i.has_output => {
                            if theme::micro_btn(ui, "OPEN IN STUDIO").on_hover_text("Open this file in Officina Studio").clicked() {
                                act(Auto::ServerTake(i.id));
                            }
                            if theme::micro_btn(ui, "PLAY").clicked() {
                                act(Auto::ServerPlay(i.id));
                            }
                            if theme::micro_btn(ui, "FOLDER").clicked() {
                                act(Auto::ServerReveal(i.id));
                            }
                        }
                        _ => {}
                    }
                    if !matches!(i.state, ItemState::Working | ItemState::Downloading) && theme::micro_btn(ui, "REMOVE").on_hover_text("Off the list; files stay").clicked() {
                        act(Auto::Server(i.id, Do::Remove));
                    }
                });
            });
        });
    }
}

fn server_line(i: &ItemSnapshot) -> (String, Color32) {
    let pct = i.fraction.map(|f| format!(" {:.0}%", f * 100.0)).unwrap_or_default();
    match i.state {
        ItemState::DownloadWaiting => ("DL QUEUED".into(), WEAK),
        ItemState::Downloading => (format!("DL{pct}"), ACCENT_HI),
        ItemState::DownloadFailed => ("DL FAILED".into(), BAD),
        ItemState::Analysing => ("PROBING…".into(), WEAK),
        ItemState::Unusable => ("UNUSABLE".into(), BAD),
        ItemState::Ready => ("READY".into(), WEAK),
        ItemState::Queued => ("QUEUED".into(), ACCENT_HI),
        ItemState::Working => (format!("{}{pct}", i.stage.to_uppercase()), ACCENT_HI),
        ItemState::Done => (format!("DONE{}", i.out_bytes.map(|b| format!(" · {}", units::bytes(b))).unwrap_or_default()), GOOD),
        ItemState::Failed => ("FAILED".into(), BAD),
    }
}

/// "When done" in the bottom bar.
pub fn when_done_menu(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let now = app.auto.when_done;
    let mut picked = now;
    egui::ComboBox::from_id_salt("when-done")
        .selected_text(theme::mono(if now == WhenDone::Nothing { "WHEN DONE…".into() } else { format!("THEN {}", now.label().to_uppercase()) }, 11.0, if now == WhenDone::Nothing { WEAK } else { ACCENT_HI }))
        .width(124.0)
        .show_ui(ui, |ui| {
            for w in [WhenDone::Nothing, WhenDone::Sleep, WhenDone::ShutDown] {
                ui.selectable_value(&mut picked, w, w.label());
            }
        })
        .response
        .on_hover_text("What the PC does once everything is finished, this time only. Waits for downloads, your phone's items and ComfyUI, and asks first.");
    if picked != now {
        actions.push(Action::Auto(Auto::WhenDone(picked)));
    }
}

pub fn modals(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    if app.auto.closing {
        closing(ui, actions);
    } else if app.auto.countdown.is_some() {
        countdown(ui, app, actions);
    } else if !app.auto.pickers.is_empty() {
        playlist(ui, app, actions);
    } else if app.auto.panel {
        panel(ui, app, actions);
    }
}

fn closing(ui: &mut egui::Ui, actions: &mut Vec<Action>) {
    egui::Modal::new(egui::Id::unique("closing")).show(ui.ctx(), |ui| {
        ui.set_width(400.0);
        ui.label(theme::mono("STILL WORKING", 13.0, ACCENT_HI));
        ui.add_space(6.0);
        ui.label(theme::weak("Closing stops what is running. It stays in the queue for next time, but an upscale starts again from the beginning."));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if theme::secondary(ui, "Keep working").clicked() {
                actions.push(Action::Auto(Auto::Close(false)));
            }
            if theme::danger(ui, "Stop and close").clicked() {
                actions.push(Action::Auto(Auto::Close(true)));
            }
        });
    });
}

fn countdown(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let left = app.auto.countdown.map_or(0, |c| COUNTDOWN.saturating_sub(c.elapsed()).as_secs());
    egui::Modal::new(egui::Id::unique("power-countdown")).show(ui.ctx(), |ui| {
        ui.set_width(400.0);
        ui.label(theme::mono("EVERYTHING IS DONE", 13.0, GOOD));
        ui.add_space(6.0);
        let what = if app.auto.when_done == WhenDone::Sleep { "goes to sleep" } else { "shuts down" };
        ui.label(theme::strong(format!("The PC {what} in {left} s."), 15.0));
        ui.add_space(10.0);
        if theme::primary(ui, "Cancel", true).clicked() {
            actions.push(Action::Auto(Auto::CancelCountdown));
        }
    });
}

fn mode_picker(ui: &mut egui::Ui, mode: &mut IngestMode) -> bool {
    let seg = |value, hover: &str| theme::Segment { value, label: mode_label(value).into(), enabled: Ok(()), hover: hover.into(), recommended: false };
    theme::segmented(
        ui,
        mode,
        &[
            seg(IngestMode::DownloadOnly, "Only download new videos"),
            seg(IngestMode::Queue, "Download them and add them to the queue, ready to start"),
            seg(IngestMode::Upscale, "Download and upscale them"),
        ],
    )
}

fn playlist(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    let note = app.auto.note.clone();
    let Some(p) = app.auto.pickers.front_mut() else { return };
    let mut act = |a| actions.push(Action::Auto(a));
    let modal = egui::Modal::new(egui::Id::unique("playlist")).show(ui.ctx(), |ui| {
        ui.set_width(520.0);
        let channel = fetch::is_channel_link(&p.url);
        ui.label(theme::mono(if p.pictures { "PICTURES" } else if channel { "CHANNEL" } else { "PLAYLIST" }, 13.0, TEXT));
        match &p.list {
            Some(Ok(l)) if !l.title.is_empty() => ui.add(egui::Label::new(theme::strong(&l.title, 15.0)).truncate()),
            _ => ui.add(egui::Label::new(theme::mono(&p.url, 11.0, WEAK)).truncate()),
        };
        ui.add_space(6.0);
        if !p.pictures && fetch::names_one_video(&p.url) {
            if theme::primary(ui, "Just this video", true).clicked() {
                act(Auto::JustThis);
            }
            ui.add_space(6.0);
            ui.label(theme::weak("Or choose from the list:"));
        }
        match &p.list {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(theme::weak(if p.pictures { "Looking for pictures on the page…" } else { "Reading the list…" }));
                });
            }
            Some(Err(e)) => {
                ui.add(egui::Label::new(RichText::new(e).color(BAD).size(12.0)).wrap());
            }
            Some(Ok(list)) if list.entries.is_empty() => {
                ui.label(theme::weak(if p.pictures { "There are no pictures on this page." } else { "There are no videos in it." }));
            }
            Some(Ok(list)) => {
                let can: Vec<usize> = list.entries.iter().enumerate().filter(|(_, e)| !e.live).map(|(k, _)| k).collect();
                ui.horizontal(|ui| {
                    if theme::micro_btn(ui, "ALL").clicked() {
                        p.ticked = can.iter().copied().collect();
                    }
                    if theme::micro_btn(ui, "NONE").clicked() {
                        p.ticked.clear();
                    }
                    let more = if list.entries.len() >= server::MAX_LISTED { format!(" · FIRST {} SHOWN", server::MAX_LISTED) } else { String::new() };
                    ui.label(theme::mono(format!("{} OF {} CHOSEN{more}", p.ticked.len(), list.entries.len()), 11.0, WEAK));
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical().max_height(300.0).auto_shrink([false, true]).show(ui, |ui| {
                    for (k, e) in list.entries.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let mut on = p.ticked.contains(&k);
                            if ui.add_enabled(!e.live, egui::Checkbox::without_text(&mut on)).changed() {
                                if on {
                                    p.ticked.insert(k);
                                } else {
                                    p.ticked.remove(&k);
                                }
                            }
                            let time = if e.live { "LIVE".into() } else { e.seconds.map(units::duration).unwrap_or_default() };
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(10.0);
                                ui.label(theme::mono(time, 10.5, WEAK));
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    let label = egui::Label::new(RichText::new(&e.title).size(12.5).color(if e.live { WEAK } else { TEXT })).truncate().sense(egui::Sense::click());
                                    if ui.add(label).clicked() && !e.live && !p.ticked.remove(&k) {
                                        p.ticked.insert(k);
                                    }
                                });
                            });
                        });
                    }
                });
            }
        }
        if !p.pictures {
            ui.add_space(8.0);
            ui.separator();
            ui.label(theme::weak("Follow it: new videos are looked for every 6 hours and then"));
            ui.horizontal(|ui| {
                ui.allocate_ui(Vec2::new(300.0, 32.0), |ui| mode_picker(ui, &mut p.mode));
                if p.following {
                    ui.spinner();
                } else if theme::micro_btn(ui, "FOLLOW").clicked() {
                    act(Auto::Follow);
                }
            });
        }
        if let Some(Err(e)) = &note {
            ui.add(egui::Label::new(RichText::new(e).color(BAD).size(12.0)).wrap());
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let label = match p.ticked.len() {
                0 => "Add to queue".to_string(),
                n => format!("Add {n} to queue"),
            };
            if theme::primary(ui, &label, !p.ticked.is_empty()).clicked() {
                act(Auto::AddTicked);
            }
            if theme::secondary(ui, "Cancel").clicked() {
                act(Auto::ClosePlaylist);
            }
        });
    });
    if modal.should_close() {
        act(Auto::ClosePlaylist);
    }
}

/// Followed channels, the watched folder and yt-dlp's updates.
fn panel(ui: &mut egui::Ui, app: &App, actions: &mut Vec<Action>) {
    let mut act = |a| actions.push(Action::Auto(a));
    let modal = egui::Modal::new(egui::Id::unique("auto-panel")).show(ui.ctx(), |ui| {
        ui.set_width(520.0);
        ui.horizontal(|ui| {
            ui.label(theme::mono("FOLLOWED CHANNELS", 13.0, TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if app.auto.busy {
                    ui.spinner();
                } else if !app.auto.follows.is_empty() && theme::micro_btn(ui, "LOOK NOW").clicked() {
                    act(Auto::CheckFollows);
                }
            });
        });
        ui.label(theme::weak("Paste a channel or playlist link to follow it. Only videos that come out afterwards are downloaded."));
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(240.0).auto_shrink([false, true]).show(ui, |ui| {
            for f in &app.auto.follows {
                egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(theme::strong(&f.title, 13.0)).truncate()).on_hover_text(&f.url);
                    ui.horizontal(|ui| {
                        let mut mode = f.mode;
                        ui.allocate_ui(Vec2::new(270.0, 30.0), |ui| {
                            if mode_picker(ui, &mut mode) {
                                act(Auto::SetFollowMode(f.id.clone(), mode));
                            }
                        });
                        if theme::micro_btn(ui, "STOP FOLLOWING").clicked() {
                            act(Auto::Unfollow(f.id.clone()));
                        }
                    });
                    if f.mode != IngestMode::DownloadOnly
                        && let Some(preset) = presets::picker(ui, &f.id, &app.presets.all, &f.wish)
                    {
                        act(Auto::SetFollowPreset(f.id.clone(), preset));
                    }
                    let added = if f.added > 0 { format!(" · {} new so far", f.added) } else { String::new() };
                    ui.label(theme::mono(format!("LOOKED {}{added}", upscaler::ui::ago(f.checked)), 10.5, WEAK));
                    if let Some(e) = &f.error {
                        ui.add(egui::Label::new(RichText::new(e).size(11.0).color(WARN)).wrap());
                    }
                });
            }
        });
        match &app.auto.note {
            Some(Ok(m)) => {
                ui.label(RichText::new(m).size(12.0).color(GOOD));
            }
            Some(Err(e)) => {
                ui.add(egui::Label::new(RichText::new(e).size(12.0).color(BAD)).wrap());
            }
            None => {}
        }
        ui.add_space(8.0);
        ui.separator();
        ui.label(theme::mono("WATCHED FOLDER", 13.0, TEXT));
        let w = &app.prefs.watch;
        let mut on = w.on;
        if ui.checkbox(&mut on, "Upscale new files that land in a folder").changed() {
            act(Auto::SetWatch(on));
        }
        if let Some(preset) = presets::picker(ui, "watch", &app.presets.all, &Wish { preset: w.preset.clone(), ..Wish::default() }) {
            act(Auto::SetWatchPreset(preset));
        }
        for (label, dir, pick) in [("FROM", w.folder.clone(), 0), ("TO", w.output_dir(), 1)] {
            let Some(dir) = dir else { continue };
            ui.horizontal(|ui| {
                ui.allocate_ui(Vec2::new(36.0, 20.0), |ui| {
                    ui.set_min_width(36.0);
                    ui.label(theme::mono(label, 10.5, WEAK));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::micro_btn(ui, "CHANGE").clicked() {
                        act(if pick == 0 { Auto::PickWatchFolder } else { Auto::PickWatchOutput });
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(theme::mono(dir.display().to_string(), 11.0, TEXT)).truncate());
                    });
                });
            });
        }
        if w.on && w.folder.as_ref().is_some_and(|f| !f.is_dir()) {
            ui.label(RichText::new("That folder isn't there at the moment.").size(11.5).color(WARN));
        }
        ui.label(theme::weak("Files already in the folder are left alone. Works while this window or the background server is open."));
        ui.add_space(8.0);
        ui.separator();
        let mut updates = !app.prefs.no_ytdlp_updates;
        if ui.checkbox(&mut updates, "Keep yt-dlp up to date (once a day, and when a download fails)").changed() {
            act(Auto::SetYtdlpUpdates(updates));
        }
        app.news.switch(ui);
        ui.add_space(8.0);
        if theme::secondary(ui, "Close").clicked() {
            act(Auto::TogglePanel);
        }
    });
    if modal.should_close() {
        act(Auto::TogglePanel);
    }
}

/// Whether anything here is set up, for the light on its button.
pub fn anything_on(app: &App) -> bool {
    app.prefs.watch.on || !app.auto.follows.is_empty()
}


#[cfg(test)]
mod tests {
    use super::*;
    use upscaler::ui::test_harness::Screen as SharedScreen;

    fn screen() -> SharedScreen<App> {
        screen_of(860.0)
    }

    fn screen_of(height: f32) -> SharedScreen<App> {
        SharedScreen::new(Vec2::new(1280.0, height), |ctx| {
            App::new(ctx, upscaler::handover::Window::claim(&upscaler::prefs::data_dir().unwrap()).unwrap())
        })
    }

    /// The texts in the settings panel stay inside it, and off each other.
    fn settings_fit(s: &mut SharedScreen<App>) {
        for _ in 0..4 {
            s.frame(Vec::new(), false);
        }
        let inside: Vec<_> = s.texts.iter().filter(|(t, r)| r.left() > 944.0 && r.top() > 60.0 && !t.trim().is_empty()).collect();
        for (k, (t, r)) in inside.iter().enumerate() {
            assert!(r.right() <= 1280.0 - 8.0, "{t:?} reaches past the edge: {r:?}");
            for (u, q) in &inside[k + 1..] {
                assert!(!r.shrink(1.0).intersects(q.shrink(1.0)), "{t:?} {r:?} lies on {u:?} {q:?}");
            }
        }
    }

    /// Drags over the middle of the preview, from 40% to 60% of it each way.
    fn drag_over_preview(s: &mut SharedScreen<App>) {
        let on = s.app.items[0].preview.view.drawn;
        let at = |f: f32| on.min + on.size() * f;
        s.press(at(0.4), at(0.6));
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, yt-dlp and gallery-dl, the network,
    /// and in UPSCALER_TEST_GALLERY a page with at least three freely licensed pictures.
    #[test]
    #[ignore]
    fn whole_window_gallery_page() {
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let mut s = screen();
        s.frame(Vec::new(), false);
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        s.app.items.clear();
        s.app.selected = None;

        s.frame(vec![egui::Event::Paste(var("UPSCALER_TEST_GALLERY"))], false);
        s.frame(Vec::new(), false);
        assert!(s.shows("Looking at the link…"));
        s.wait("PICTURES");
        s.wait("0 OF ");
        assert!(!s.shows("FOLLOW") && !s.shows("JUST THIS VIDEO") && s.app.items.is_empty());
        let names: Vec<String> = match &s.app.auto.pickers[0].list {
            Some(Ok(l)) => l.entries.iter().take(2).map(|e| e.title.clone()).collect(),
            other => panic!("{other:?}"),
        };
        // The list unfolds for a moment first.
        s.click("ALL");
        s.click("NONE");
        for (k, n) in names.iter().enumerate() {
            s.click(n);
            s.wait(&format!("{} OF ", k + 1));
        }
        s.click("ADD 2 TO QUEUE");
        s.wait("2 READY");
        assert!(s.app.auto.pickers.is_empty() && s.app.items.iter().all(|i| names.iter().any(|n| i.name().starts_with(n.as_str()))), "{names:?}");

        // A page that has none goes on like any other link.
        s.frame(vec![egui::Event::Paste("https://example.com/page".into())], false);
        s.wait("QUEUE [3]");
        assert!(s.app.auto.pickers.is_empty() && s.app.auto.looking.is_empty());
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, ComfyUI, and a video and a
    /// picture, both 640 × 480, in UPSCALER_TEST_CLIP and UPSCALER_TEST_PICTURE.
    #[test]
    #[ignore]
    fn whole_window_marks_a_place_and_hands_over() {
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let near = |a: Option<upscaler::options::Area>| {
            let a = a.expect("a marked place");
            let off = |got: u32, want: u32| got.abs_diff(want) <= 12;
            assert!(off(a.x, 256) && off(a.y, 192) && off(a.w, 128) && off(a.h, 96), "{a:?}");
        };
        let estimate_of = |i: &crate::Item| upscaler::estimate::estimate(&i.plan().unwrap()).unwrap().time;
        let mut s = screen_of(1500.0);
        s.frame(Vec::new(), false);
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        // Without AI the previews stay off the graphics card.
        if let Some(Ok((tools, _))) = &mut s.app.setup {
            tools.ai = None;
        }
        s.app.items.clear();
        s.app.selected = None;

        s.app.add(vec![var("UPSCALER_TEST_CLIP").into()]);
        s.wait("1 READY");
        s.wait("2×");
        s.click("DRAW A BOX");
        s.wait("DRAW A BOX · ESC TO STOP");
        drag_over_preview(&mut s);
        near(s.app.items[0].choices.clean);
        assert!(s.shows("DRAW AGAIN") && !s.app.items[0].preview.view.marking);
        let since = Instant::now();
        while s.app.items[0].preview.shown.as_ref().is_none_or(|(k, _, _)| k.clean.is_none()) {
            assert!(since.elapsed() < Duration::from_secs(20) && s.app.items[0].preview.error.is_none(), "{:?}", s.app.items[0].preview.error);
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        assert!(!s.app.items[0].plan().unwrap().gpu_decode);

        // Twice the frame rate, done first, together with the box. Only a PC with a card has it.
        let before = estimate_of(&s.app.items[0]);
        if s.app.items[0].offer.as_ref().is_some_and(|o| o.smoother.is_ok()) {
            s.click("SMOOTHER");
            assert!(s.app.items[0].choices.smooth && s.app.items[0].plan().unwrap().smoother.is_some());
            assert!(estimate_of(&s.app.items[0]) > before);
            s.click("AS IT IS");
            assert!(!s.app.items[0].choices.smooth);
        } else {
            println!("no card here: smoother motion was left out");
        }

        // Not for what came from a link or a phone.
        s.app.items[0].link = Some("https://example.com/v".into());
        s.frame(Vec::new(), false);
        assert!(!s.shows("CLEAN UP AN AREA"));

        s.app.items.clear();
        s.app.selected = None;
        s.app.add(vec![var("UPSCALER_TEST_PICTURE").into()]);
        s.frame(Vec::new(), false);
        s.wait("1 READY");
        assert!(!s.shows("CLEAN UP AN AREA") && !s.shows("AI EDIT") && !s.shows("ANIMATE"));

        // To Cubiculum, which has a window already, and back from it.
        let picture = s.app.items[0].path.clone();
        let cubiculum = upscaler::handover::Window::claim(&upscaler::studio::data_dir().unwrap()).unwrap().expect("no Cubiculum open");
        s.click("EDIT IN CUBICULUM");
        assert_eq!(s.app.items[0].hand_error, None);
        assert_eq!(cubiculum.take(), Some(vec![picture.clone()]));
        s.app.items.clear();
        s.app.selected = None;
        s.frame(Vec::new(), false);
        assert!(!s.shows("1 READY"));
        upscaler::handover::send(&upscaler::prefs::data_dir().unwrap(), &[picture]).unwrap();
        s.wait("1 READY");
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and an SDR clip and a picture in
    /// UPSCALER_TEST_CLIP and UPSCALER_TEST_PICTURE.
    #[test]
    #[ignore]
    fn whole_window_keeps_what_was_set_for_each_file() {
        use upscaler::options::{Codec, Container, Quality};
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let ready = || {
            let mut s = screen();
            while s.app.setup.is_none() {
                std::thread::sleep(Duration::from_millis(30));
                s.frame(Vec::new(), false);
            }
            // Without AI the previews stay off the graphics card.
            if let Some(Ok((tools, _))) = &mut s.app.setup {
                tools.ai = None;
            }
            s
        };
        let mut s = ready();
        s.app.items.clear();
        s.app.add(vec![var("UPSCALER_TEST_CLIP").into(), var("UPSCALER_TEST_PICTURE").into()]);
        s.wait("2 READY");
        let named = std::path::PathBuf::from(var("APPDATA")).join("my name.mp4");
        let v = &mut s.app.items[0];
        (v.choices.codec, v.choices.quality, v.choices.container) = (Codec::H264, Quality::Maximum, Container::Mp4);
        (v.choices.trim_start, v.choices.trim_end) = (Some(0.5), Some(1.0));
        (v.output, v.custom_output) = (named.clone(), true);
        let p = s.app.items[1].pic.as_mut().unwrap();
        (p.choices.size, p.choices.format) = (upscaler::picture::Size::Times(3), upscaler::picture::Format::Webp);
        let (video, picture) = (s.app.items[0].choices, s.app.items[1].pic.as_ref().unwrap().choices);
        s.app.save_queue();

        // Closed before it had read the files, it still knows. The next time it has read them.
        drop(s);
        let mut s = screen();
        s.app.save_queue();
        drop(s);
        s = ready();
        s.wait("2 READY");
        assert_eq!((s.app.items[0].choices, s.app.items[1].pic.as_ref().unwrap().choices), (video, picture));
        assert_eq!((&s.app.items[0].output, s.app.items[0].custom_output, s.app.items[1].custom_output), (&named, true, false));
        s.app.items.clear();
        s.app.save_queue();
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and in UPSCALER_TEST_OLD_PHOTO a
    /// faded photo of up to a few megapixels.
    #[test]
    #[ignore]
    fn whole_window_repairs_an_old_photo() {
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let mut s = screen();
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        // Without AI it stays off the graphics card.
        if let Some(Ok((tools, _))) = &mut s.app.setup {
            tools.ai = None;
        }
        s.app.items.clear();
        s.app.add(vec![var("UPSCALER_TEST_OLD_PHOTO").into()]);
        s.wait("1 READY");
        let shown = |s: &mut SharedScreen<App>, old: bool| {
            s.until("the preview", 120, move |s| s.app.items[0].preview.shown.as_ref().is_some_and(|(k, ..)| k.old_photo == old) && s.app.items[0].preview.pending.is_none(), |s| format!("{:?}", s.app.items[0].preview.error));
        };
        shown(&mut s, false);
        assert!(!s.shows("OLD PHOTO"));
        s.click("Old photo");
        assert!(s.app.items[0].pic.as_ref().unwrap().choices.old_photo);
        shown(&mut s, true);
        s.wait("OLD PHOTO");
        s.click("START");
        s.wait("DONE · ");
        let output = s.app.items[0].output.clone();
        assert!(output.is_file());
        // Nothing is left beside it, and the original is still there.
        let beside = std::fs::read_dir(output.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("repaired")).count();
        assert!(beside == 0 && std::path::Path::new(&var("UPSCALER_TEST_OLD_PHOTO")).is_file());
        std::fs::remove_file(output).unwrap();
        s.app.items.clear();
        s.app.save_queue();
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and an SDR clip in UPSCALER_TEST_CLIP.
    #[test]
    #[ignore]
    fn whole_window_offers_formats_for_editing() {
        use upscaler::options::{Codec, Container};
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let ready = || {
            let mut s = screen();
            while s.app.setup.is_none() {
                std::thread::sleep(Duration::from_millis(30));
                s.frame(Vec::new(), false);
            }
            // Without AI the previews stay off the graphics card.
            if let Some(Ok((tools, _))) = &mut s.app.setup {
                tools.ai = None;
            }
            s
        };
        let mut s = ready();
        s.app.items.clear();
        let clip = std::path::PathBuf::from(var("UPSCALER_TEST_CLIP"));
        s.app.add(vec![clip.clone()]);
        s.wait("1 READY");
        let usual = s.app.items[0].choices.codec;
        for (label, codec) in [("PRORES", Codec::ProRes), ("DNXHR", Codec::DnxHr)] {
            s.click(label);
            settings_fit(&mut s);
            s.wait("ALWAYS FULL");
            let i = &s.app.items[0];
            assert_eq!((i.choices.codec, i.choices.container(), i.output.extension().unwrap().to_str()), (codec, Container::Mov, Some("mov")));
            assert!(!s.shows("BAL"), "it has one quality");
        }
        // The next file starts as usual.
        let other = std::path::PathBuf::from(var("APPDATA")).join("other.mp4");
        std::fs::copy(&clip, &other).unwrap();
        s.app.add(vec![other]);
        s.wait("2 READY");
        assert_eq!(s.app.items[1].choices.codec, usual);
        s.app.save_queue();
        let output = s.app.items[0].output.clone();
        drop(s);
        let mut s = ready();
        s.wait("2 READY");
        assert_eq!((s.app.items[0].choices.codec, &s.app.items[0].output), (Codec::DnxHr, &output));
        // Back to one to watch.
        let first = s.app.items[0].id;
        s.app.handle(Action::Select(first));
        s.click("H.264");
        s.wait("BAL");
        assert_eq!(s.app.items[0].output.extension().unwrap().to_str(), Some("mkv"));
        s.app.items.clear();
        s.app.save_queue();
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and an SDR clip and a picture in
    /// UPSCALER_TEST_CLIP and UPSCALER_TEST_PICTURE.
    #[test]
    #[ignore]
    fn whole_window_saves_and_uses_presets() {
        use upscaler::options::{Codec, Quality};
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let file = upscaler::preset::Presets::open().unwrap();
        for p in file.list().unwrap() {
            file.remove(&p.name).unwrap();
        }
        let mut s = screen_of(1500.0);
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        // Without AI the previews stay off the graphics card.
        if let Some(Ok((tools, _))) = &mut s.app.setup {
            tools.ai = None;
        }
        s.app.items.clear();
        // Three clips and a picture.
        let clip = std::path::PathBuf::from(var("UPSCALER_TEST_CLIP"));
        let copy = |n: &str| {
            let to = std::path::PathBuf::from(var("APPDATA")).join(n);
            std::fs::copy(&clip, &to).unwrap();
            to
        };
        s.app.add(vec![copy("one.mp4"), copy("two.mp4"), copy("three.mp4"), var("UPSCALER_TEST_PICTURE").into()]);
        s.wait("4 READY");
        let ids: Vec<u64> = s.app.items.iter().map(|i| i.id).collect();
        s.app.handle(Action::Select(ids[0]));
        s.wait("Save these settings to use again.");
        let usual = s.app.items[1].choices;
        s.app.items[0].choices.codec = Codec::Hevc;
        s.app.items[0].choices.quality = Quality::Maximum;
        s.app.items[0].choices.trim_start = Some(0.2);
        let usual_prefs = s.app.prefs.clone();

        // Saved under a name that is typed.
        settings_fit(&mut s);
        s.click("SAVE…");
        s.frame(vec![egui::Event::Text("TV".into())], false);
        settings_fit(&mut s);
        s.click("SAVE");
        s.wait("TV");
        settings_fit(&mut s);
        assert_eq!(file.list().unwrap()[0].video.unwrap().preferred.codec, Some(Codec::Hevc));
        assert!(!s.shows("Choose…"), "it is set that way");

        // For two of the others at once: the trim stays with the first, and the last is left alone.
        s.app.handle(Action::Select(ids[1]));
        s.app.handle(Action::SelectMore(ids[2], false));
        s.wait("2 FILES SELECTED");
        s.click("Choose…");
        s.click("TV");
        let codec = |s: &SharedScreen<App>, k: usize| s.app.items[k].choices.codec;
        assert_eq!((codec(&s, 1), codec(&s, 2)), (Codec::Hevc, Codec::Hevc));
        assert_eq!((s.app.items[1].choices.trim_start, s.app.items[0].choices.trim_start), (None, Some(0.2)));
        assert_eq!(s.app.prefs, usual_prefs, "the usual settings stay as they were");

        // For all, from the file that has it.
        s.app.items[2].choices = usual;
        let long = "W".repeat(upscaler::preset::MAX_NAME);
        let all = s.app.presets.all.clone();
        s.app.presets.all[0].name = long;
        settings_fit(&mut s);
        s.app.presets.all = all;
        s.app.handle(Action::Select(ids[0]));
        s.click("FOR ALL");
        assert_eq!(codec(&s, 2), Codec::Hevc);

        // Colours: the panel opens, the preview shows them, a preset has them, and they go again.
        use upscaler::look::Grade;
        s.click("COLOURS · AS THEY ARE");
        s.wait("TEMPERATURE");
        settings_fit(&mut s);
        let grade = Grade { brightness: -100, saturation: -100, temperature: 100, cube: Some(upscaler::look::Cube::at(std::path::Path::new(&var("UPSCALER_TEST_CUBE")))), ..Default::default() };
        s.app.items[0].choices.colours = grade;
        let config = s.app.config.clone();
        s.app.items[0].refresh(&config);
        s.app.items[0].preview.debounce();
        while s.app.items[0].preview.shown.as_ref().is_none_or(|(k, _, _)| k.colours != grade) {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
            assert_eq!(s.app.items[0].preview.error, None);
        }
        settings_fit(&mut s);
        s.click("SAVE…");
        s.frame(vec![egui::Event::Text("Dark".into())], false);
        s.click("SAVE");
        s.click("FOR ALL");
        assert!(s.app.items[..3].iter().all(|i| i.choices.colours == grade));
        s.click("RESET");
        s.wait("COLOURS · AS THEY ARE");
        assert_eq!((s.app.items[0].choices.colours, s.app.items[1].choices.colours), (Grade::default(), grade));
        s.app.preset_do(crate::presets::Do::Delete("Dark".into()));

        // SYNC does the same without a preset, for files of the same kind.
        let picture = s.app.items[3].pic.as_ref().unwrap().choices;
        s.app.items[1].choices.quality = Quality::Balanced;
        s.app.handle(Action::ApplyToAll(ids[1]));
        assert!(s.app.items[..3].iter().all(|i| (i.choices.quality, i.choices.codec) == (Quality::Balanced, Codec::Hevc)));
        assert_eq!((s.app.items[0].choices.trim_start, s.app.items[3].pic.as_ref().unwrap().choices), (Some(0.2), picture));

        // The same name for a picture adds to it. Then it goes with both.
        s.app.handle(Action::Select(ids[3]));
        s.click("SAVE…");
        s.frame(vec![egui::Event::Text("tv".into())], false);
        s.wait("REPLACE");
        settings_fit(&mut s);
        s.click("REPLACE");
        s.wait("tv");
        let both = &file.list().unwrap()[0];
        assert!(both.video.is_some() && both.picture.is_some());

        // One that comes by itself gets it once it has been read; the watched folder keeps its name.
        let watched = copy("four.mp4");
        s.app.items.clear();
        s.app.handle_remote(crate::companion::RemoteCmd::IngestWatched(watched, std::path::PathBuf::from(var("APPDATA")).join("out"), Wish { preset: Some("TV".into()), ..Wish::default() }));
        s.until("the file was read", 25, |s| s.app.items.first().is_some_and(|i| i.offer.is_some()), |_| String::new());
        assert_eq!((codec(&s, 0), s.app.items[0].choices.quality), (Codec::Hevc, Quality::Maximum));
        s.app.handle(Action::StopAll);
        s.until("it stopped", 25, |s| s.app.working().is_none(), |_| String::new());
        s.app.items.clear();
        s.app.auto_do(Auto::TogglePanel);
        s.click("Your usual settings");
        s.click("tv");
        assert_eq!(upscaler::prefs::Prefs::load().watch.preset.as_deref(), Some("tv"));

        // Deleted while it is in use: the window says so.
        file.remove("tv").unwrap();
        s.app.preset_do(crate::presets::Do::Delete("tv".into()));
        s.wait("Deleted: your usual settings are used.");
        s.app.auto_do(Auto::SetWatchPreset(None));
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and a picture of up to a megapixel
    /// in UPSCALER_TEST_PICTURE.
    #[test]
    #[ignore]
    fn whole_window_sends_to_a_phone() {
        use upscaler::outbox::{Outbox, What};
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let outbox = Outbox::open().unwrap();
        outbox.clear().unwrap();
        // As small as the window can be.
        let mut s = SharedScreen::new(Vec2::new(1040.0, 660.0), |ctx| {
            App::new(ctx, upscaler::handover::Window::claim(&upscaler::prefs::data_dir().unwrap()).unwrap())
        });
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        if let Some(Ok((tools, _))) = &mut s.app.setup {
            tools.ai = None;
        }
        s.app.items.clear();
        // Everything in the phone window can be reached, and nothing lies on anything else.
        let fits = |s: &mut SharedScreen<App>| {
            for _ in 0..4 {
                s.frame(Vec::new(), false);
            }
            let close = s.texts.iter().rfind(|(t, _)| t == "CLOSE").expect("a way out").1;
            assert!(close.bottom() < 660.0, "{close:?}");
        };
        // Before there is a phone it is about pairing.
        s.app.handle(Action::ToggleCompanionModal);
        s.wait("NUNTIUS COMPANION · PAIRING");
        assert!(s.shows("COPY URL") && !s.shows("SEND TO"));
        fits(&mut s);
        outbox.seen("0123456789abcdef-one", Some("Pixel 8")).unwrap();
        s.wait("SEND TO");
        assert!(s.shows("Pixel 8") && s.shows("PAIR ANOTHER PHONE") && !s.shows("COPY URL"));
        s.click("Link or text");
        s.frame(vec![egui::Event::Text("https://example.com/v".into())], false);
        s.click("SEND");
        s.wait("WAITING");
        assert_eq!(outbox.waiting().unwrap()[0].what, What::Link("https://example.com/v".into()));

        // In Explorer's menu, and out again. The test's own APPDATA has the menu.
        let entries = || std::fs::read_dir(std::path::PathBuf::from(var("APPDATA")).join(r"Microsoft\Windows\SendTo")).unwrap().count();
        s.click("In Explorer's \"Send to\" menu");
        s.until("the entry is there", 25, |s| entries() == 1 && !s.app.changing_menu(), |s| format!("{:?}", s.app.post_problem()));
        s.frame(Vec::new(), false);
        s.click("In Explorer's \"Send to\" menu");
        s.until("the entry is gone", 25, |_| entries() == 0, |s| format!("{:?}", s.app.post_problem()));

        // Dropped on this window, files are for the phone; a folder isn't, and the rest still goes.
        let picture = std::path::PathBuf::from(var("UPSCALER_TEST_PICTURE"));
        s.app.handle(Action::Post(crate::post::Do::Dropped(vec![std::env::temp_dir(), picture.clone()])));
        s.wait("Only files can be sent");
        assert_eq!(outbox.waiting().unwrap().len(), 2);
        assert!(s.app.items.is_empty());
        for n in 0..8 {
            outbox.send(&outbox.find(None).unwrap(), What::Text(format!("note {n} {}", "long ".repeat(30)))).unwrap();
        }
        s.wait("AND 4 MORE");
        fits(&mut s);
        s.click("PAIR ANOTHER PHONE");
        s.wait("WAKE-ON-LAN");
        fits(&mut s);
        s.app.handle(Action::ToggleCompanionModal);

        // A finished file has a button for it, and says when it is there.
        s.app.add(vec![picture]);
        s.wait("1 READY");
        s.click("START");
        s.wait("DONE · ");
        s.click("TO PHONE");
        s.wait("ON ITS WAY TO PIXEL 8");
        let sent = outbox.all().unwrap().remove(0);
        assert_eq!(sent.what, What::File(s.app.items[0].output.clone()));
        outbox.arrived(&sent.phone, &sent.key).unwrap();
        s.wait("ARRIVED ON PIXEL 8");
        // With two phones it asks which.
        outbox.seen("0123456789abcdef-two", Some("Tablet")).unwrap();
        s.until("both phones", 25, |s| s.app.post.phones.len() == 2, |_| String::new());
        s.click("TO PHONE");
        s.click("Tablet");
        s.wait("ON ITS WAY TO TABLET");
        std::fs::remove_file(&s.app.items[0].output).unwrap();
        s.app.items.clear();
        outbox.clear().unwrap();
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and in UPSCALER_TEST_TV a noisy clip
    /// with sound, black bars above and below, and film converted for TV.
    #[test]
    #[ignore]
    fn whole_window_repairs_and_improves_the_sound() {
        use upscaler::repair::{Noise, Repair};
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        let mut s = screen_of(1500.0);
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        // Without AI the previews stay off the graphics card.
        if let Some(Ok((tools, _))) = &mut s.app.setup {
            tools.ai = None;
        }
        s.app.items.clear();
        s.app.add(vec![var("UPSCALER_TEST_TV").into()]);
        s.wait("1 READY");
        // Found by itself, and nothing is done about it unasked.
        s.wait("REPAIR · BLACK BARS FOUND");
        let found = s.app.items[0].restore.found.unwrap();
        assert!(found.film && s.app.items[0].choices.repair.is_none());
        settings_fit(&mut s);
        s.click("REPAIR · BLACK BARS FOUND");
        s.wait("Steady a shaky picture");
        settings_fit(&mut s);
        s.click("MEDIUM");
        let bars = found.bars.unwrap();
        s.click(&format!("Cut off black bars (leaves {} × {})", bars.w, bars.h));
        assert_eq!(s.app.items[0].choices.repair, Repair { noise: Noise::Medium, bars: Some(bars), ..Default::default() });
        let shown = |s: &SharedScreen<App>| s.app.items[0].preview.shown.as_ref().map(|(k, b, a)| (k.repair, b.size(), a.size()));
        let preview = |s: &mut SharedScreen<App>| {
            let want = s.app.items[0].choices.repair;
            s.until("the preview follows", 25, |s| shown(s).is_some_and(|(r, ..)| r == want), |s| format!("{:?}", s.app.items[0].preview.error));
            shown(s).unwrap()
        };
        let (_, before, after) = preview(&mut s);
        let plan = s.app.items[0].plan().unwrap();
        assert_eq!((before, after), ([bars.w as usize, bars.h as usize], [plan.width as usize, plan.height as usize]));
        assert!(s.app.items[0].output.to_string_lossy().contains(&format!("{}x{}", plan.width, plan.height)));

        // What takes the whole video has a sample.
        assert!(!s.shows("PLAY 5 SECONDS"));
        s.click("Undo the conversion for TV");
        s.click("Steady a shaky picture");
        s.wait("PLAY 5 SECONDS");
        settings_fit(&mut s);
        s.click("PLAY 5 SECONDS");
        s.wait("MAKING… ×");
        s.until("the sample was made", 25, |s| s.app.items[0].restore.making.is_none(), |_| String::new());
        assert_eq!(s.app.items[0].restore.problem, None);
        s.click("REPAIR · ON");

        s.click("SOUND · AS IT IS");
        s.wait("Clearer speech");
        assert!(!s.shows("HEAR AFTER"));
        s.click("Even loudness");
        s.click("Less hiss and hum");
        s.wait("HEAR AFTER");
        settings_fit(&mut s);
        s.click("HEAR AFTER");
        s.until("the sound was made", 25, |s| s.app.items[0].restore.heard.is_some(), |s| format!("{:?}", s.app.items[0].restore.problem));
        assert!(s.app.items[0].choices.sound.loudness && s.app.items[0].choices.sound.hiss && !s.app.items[0].choices.sound.speech);
        assert!(s.shows("SOUND · CHANGED"));
        // It is there again after a restart, as everything set for a file is.
        s.app.save_queue();
        let was = s.app.items[0].choices;
        s.app.items.clear();
        let mut s = screen_of(1500.0);
        s.until("the queue is back", 25, |s| s.app.items.first().is_some_and(|i| i.offer.is_some()), |_| String::new());
        assert_eq!(s.app.items[0].choices, was);
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg, and a picture of up to a
    /// megapixel in UPSCALER_TEST_PICTURE.
    #[test]
    #[ignore]
    fn whole_window_sharp_strength_and_new_version() {
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own settings");
        let mut s = screen();
        s.app.news = upscaler::ui::news::Notice::of(serde_json::from_str(r#"{"latest":[99,0,0]}"#).unwrap());
        s.wait("Version 99.0.0 is out.");
        s.click("SEE WHAT'S NEW");
        s.click("×");
        assert!(!s.shows("Version 99.0.0 is out."));
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        s.app.items.clear();
        s.app.selected = None;
        s.app.add(vec![var("UPSCALER_TEST_PICTURE").into()]);
        s.wait("1 READY");
        s.click("AI NAT");
        assert!(!s.shows("STRENGTH"));
        s.click("AI SHARP");
        s.wait("STRENGTH");

        // The first mix runs what isn't there yet, the next ones only mix.
        let mut took = Vec::new();
        for strength in [100, 40, 41, 80] {
            let since = Instant::now();
            s.app.items[0].pic.as_mut().unwrap().choices.strength = strength;
            while s.app.items[0].preview.shown.as_ref().is_none_or(|(k, _, _)| !k.sharp || k.strength != strength) {
                assert!(since.elapsed() < Duration::from_secs(30) && s.app.items[0].preview.error.is_none(), "{:?}", s.app.items[0].preview.error);
                std::thread::sleep(Duration::from_millis(5));
                s.frame(Vec::new(), false);
            }
            took.push(since.elapsed());
        }
        println!("previews at 100, 40, 41 and 80 took {took:.2?}");
        s.wait("AI SHARP 80");
        assert_eq!(s.app.items[0].pic.as_ref().unwrap().made.as_ref().map(|(c, _)| c.strength), Some(80), "Start saves what is shown");
        for i in &mut s.app.items {
            i.pic.as_mut().unwrap().drop_made();
        }
    }

    /// Needs a throwaway APPDATA, UPSCALER_CONFIG with FFmpeg and yt-dlp, UPSCALER_POWER_DRY_RUN,
    /// a short clip in UPSCALER_TEST_CLIP and a playlist's address in UPSCALER_TEST_LIST:
    /// `cargo test --bin upscaler-gui whole_window -- --ignored`.
    #[test]
    #[ignore]
    fn whole_window_playlist_follow_countdown_and_close() {
        let var = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} isn't set"));
        assert!(var("APPDATA").contains("scratchpad"), "this would use your own queue");
        var("UPSCALER_POWER_DRY_RUN");
        let (clip, list) = (var("UPSCALER_TEST_CLIP"), var("UPSCALER_TEST_LIST"));
        let mut s = screen();
        s.frame(Vec::new(), false);
        while s.app.setup.is_none() {
            std::thread::sleep(Duration::from_millis(30));
            s.frame(Vec::new(), false);
        }
        s.app.items.clear();
        s.app.selected = None;

        // Two of a playlist's videos.
        s.frame(vec![egui::Event::Paste(list.clone())], false);
        s.wait("CHOSEN");
        assert!(!s.shows("JUST THIS VIDEO"));
        s.click("ALL");
        s.wait("4 OF 4 CHOSEN");
        s.click("NONE");
        for n in ["Clip 4", "Clip 2"] {
            s.click(n);
        }
        s.wait("2 OF 4 CHOSEN");
        s.click("ADD 2 TO QUEUE");
        s.wait("QUEUE [2]");

        // Follow it, change the mode, look, stop.
        s.frame(vec![egui::Event::Paste(list)], false);
        s.click("FOLLOW");
        s.wait("Following Test feed");
        s.click("LOOK NOW");
        s.wait("Nothing new");
        s.click("UPSCALE");
        let mode = || Follows::open().unwrap().list().unwrap().first().map(|f| f.mode);
        let since = Instant::now();
        while mode() != Some(IngestMode::Upscale) && since.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(mode(), Some(IngestMode::Upscale));
        s.click("STOP FOLLOWING");
        while mode().is_some() && since.elapsed() < Duration::from_secs(9) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(mode(), None);
        s.click("CLOSE");
        assert!(!s.shows("WATCHED FOLDER"));

        // Sleep when done, first cancelled and then not. Closing meanwhile asks first.
        s.app.items.clear();
        s.app.add(vec![clip.into()]);
        s.wait("1 READY");
        for cancelled in [true, false] {
            s.click("WHEN DONE…");
            s.click("Sleep");
            s.wait("THEN SLEEP");
            std::thread::sleep(Duration::from_millis(500));
            s.frame(Vec::new(), false);
            assert!(!s.shows("EVERYTHING IS DONE"), "nothing was done yet");
            s.click("FAST");
            s.click("START");
            if cancelled {
                s.frame(Vec::new(), true);
                assert!(s.commands.contains(&egui::ViewportCommand::CancelClose), "{:?}", s.commands);
                s.click("KEEP WORKING");
                assert!(!s.shows("STILL WORKING"));
            }
            s.wait("EVERYTHING IS DONE");
            if cancelled {
                s.click("CANCEL");
                assert!(!s.shows("EVERYTHING IS DONE"));
                s.wait("WHEN DONE…");
                let clip = s.app.items[0].path.clone();
                s.app.items.clear();
                s.app.add(vec![clip]);
                s.wait("1 READY");
            } else {
                s.wait("WHEN DONE…");
                assert!(!s.shows("EVERYTHING IS DONE") && !s.shows("Windows refused"));
            }
        }
        // Nothing runs now: closing doesn't ask.
        s.frame(Vec::new(), true);
        assert!(!s.commands.contains(&egui::ViewportCommand::CancelClose));
    }
}
