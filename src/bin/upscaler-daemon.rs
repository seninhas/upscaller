//! `officina-daemon`: low-energy Windows background companion proxy with a native System Tray
//! controller (`M3 · Cold Steel + Signal Red`).
//!
//! Runs with no console window and holds **0 MB VRAM** while idle (no GPU context is created on
//! startup; GPU detection is lazy until an upscale job starts). Listens on the local Wi-Fi LAN
//! for links and photos/videos from the Nuntius Android companion app, updates the tray tooltip/LED live
//! via `Queue::subscribe()`, and lets the user open Officina, show the pairing QR, open
//! downloads, start queued jobs, toggle Windows Startup, or exit cleanly.
//!
//! Uses a single-instance lock file under `%LOCALAPPDATA%\Officina\daemon.lock` so launching it
//! more than once exits quietly.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};

use upscaler::config::Config;
use upscaler::prefs::Prefs;
use upscaler::queue::{CompanionBackend, ItemSnapshot, ItemState, Queue};
use upscaler::server;
use upscaler::tools::Tools;

fn lock_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(upscaler::APP_NAME)
        .join("daemon.lock")
}

/// Compact queue telemetry summary for the tray tooltip, menu header, and status LED.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrayStatus {
    active: bool,
    ready: usize,
    status_line: String,
    queue_line: String,
    tooltip: String,
}

fn summarize_queue(host_ip: &str, port: u16, items: &[ItemSnapshot]) -> TrayStatus {
    let downloading = items.iter().filter(|i| matches!(i.state, ItemState::Downloading | ItemState::DownloadWaiting)).count();
    let working = items.iter().find(|i| i.state == ItemState::Working);
    let queued = items.iter().filter(|i| i.state == ItemState::Queued).count();
    let ready = items.iter().filter(|i| i.state == ItemState::Ready).count();
    let done = items.iter().filter(|i| i.state == ItemState::Done).count();
    let failed = items.iter().filter(|i| matches!(i.state, ItemState::Failed | ItemState::DownloadFailed)).count();

    let active = downloading > 0 || working.is_some();
    let state_tag = if let Some(w) = working {
        let verb = if upscaler::make::Makes::owns(w.id) { "Creating" } else { "Upscaling" };
        match w.fraction {
            Some(f) => format!("{verb} {:.0}%", f * 100.0),
            None => verb.into(),
        }
    } else if downloading > 0 {
        format!("Downloading ({downloading})")
    } else {
        "Idle".into()
    };

    let status_line = format!("LAN {host_ip}:{port} · {state_tag}");

    let mut parts = Vec::new();
    if working.is_some() {
        parts.push("1 GPU".into());
    }
    if downloading > 0 {
        parts.push(format!("{downloading} DL"));
    }
    if queued > 0 {
        parts.push(format!("{queued} queued"));
    }
    if ready > 0 {
        parts.push(format!("{ready} ready"));
    }
    if done > 0 {
        parts.push(format!("{done} done"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    let queue_line = if parts.is_empty() {
        "Queue: Empty".into()
    } else {
        format!("Queue: {}", parts.join(" · "))
    };
    let tooltip = format!("Officina · {host_ip}:{port}\n{state_tag} · {queue_line}");

    TrayStatus { active, ready, status_line, queue_line, tooltip }
}

/// Renders a crisp 32×32 RGBA tray icon matching `M3 · Cold Steel + Signal Red`:
/// `#16181B` square with `#414750` steel border, `#EF4444` upward arrow, and a bottom-right
/// status LED (`#34D399` emerald when idle, `#F59E0B` amber when actively downloading/upscaling).
fn render_tray_icon(active: bool) -> (Vec<u8>, u32, u32) {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let set = |buf: &mut [u8], x: usize, y: usize, col: [u8; 4]| {
        if x < SIZE && y < SIZE {
            let idx = (y * SIZE + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&col);
        }
    };

    let panel = [22, 24, 27, 255]; // #16181B Cold Steel
    let border = [65, 71, 80, 255]; // #414750 Crisp Steel
    let red = [239, 68, 68, 255]; // #EF4444 Signal Red
    let cutout = [15, 16, 18, 255]; // #0F1012 LED ring
    let led = if active { [245, 158, 11, 255] } else { [52, 211, 153, 255] };

    // Rounded 4px Cold Steel square (2..30) with 1px Crisp Steel border.
    for y in 2..30 {
        for x in 2..30 {
            let corner = (x == 2 || x == 29) && (y == 2 || y == 29);
            if corner {
                continue;
            }
            let on_edge = x == 2 || x == 29 || y == 2 || y == 29
                || ((x == 3 || x == 28) && (y == 3 || y == 28));
            set(&mut rgba, x, y, if on_edge { border } else { panel });
        }
    }

    // Signal Red upward arrow centered inside the badge.
    for y in 7..=15 {
        let half = y - 7;
        for x in (15usize.saturating_sub(half))..=(16 + half).min(24) {
            set(&mut rgba, x, y, red);
        }
    }
    for y in 14..=24 {
        for x in 14..=17 {
            set(&mut rgba, x, y, red);
        }
    }

    // Bottom-right hardware status LED with dark ring for contrast.
    let (cx, cy) = (25.5_f32, 25.5_f32);
    for y in 19..SIZE {
        for x in 19..SIZE {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d2 = dx * dx + dy * dy;
            if d2 <= 3.4 * 3.4 {
                set(&mut rgba, x, y, led);
            } else if d2 <= 4.9 * 4.9 {
                set(&mut rgba, x, y, cutout);
            }
        }
    }

    (rgba, SIZE as u32, SIZE as u32)
}

fn main() {
    upscaler::logging::init(upscaler::APP_NAME);
    if let Err(e) = run() {
        tracing::error!("officina-daemon stopped: {e:#}");
    }
}

fn run() -> Result<()> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        upscaler::update::sweep_previous(dir);
    }
    let lp = lock_path();
    if let Some(dir) = lp.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lp).with_context(|| format!("opening {}", lp.display()))?;
    if lock.try_lock().is_err() {
        tracing::info!("another officina-daemon instance is already running; exiting");
        return Ok(());
    }

    let config = Config::load(None).unwrap_or_default();
    let tools = Tools::find(&config)?;
    let token = server::resolve_token(&config.companion)?;

    // Lazy GPU detection (None): keeps daemon VRAM at 0 MB and startup instant when idle.
    let queue = Queue::new(config.clone(), tools, None, Prefs::load);
    let c = &config.companion;
    let srv = server::start_with_tls(
        Arc::new(queue.clone()),
        &c.bind,
        c.port,
        token,
        c.default_mode,
        c.max_upload_bytes,
        c.advertise_mdns,
        c.require_tls,
    )?;
    let tls_active = c.require_tls && !srv.spki_b64url.is_empty();
    let scheme = if tls_active { "https" } else { "http" };
    tracing::info!(lan_url = %format!("{scheme}://{}:{}", srv.host_ip, srv.port), tailscale_ip = ?srv.tailscale_ip, tls_active, "officina-daemon companion ready");

    if let Some(path) = Queue::store_path()
        && let Err(e) = queue.keep_in(&path)
    {
        tracing::warn!("the queue won't be remembered: {e:#}");
    }

    let _chores = upscaler::chores::start(Arc::new(queue.clone()), Prefs::load);
    run_loop(queue.clone(), srv, tls_active)?;
    queue.shutdown();
    Ok(())
}

#[cfg(windows)]
fn run_loop(queue: Arc<Queue>, srv: server::RunningServer, tls_active: bool) -> Result<()> {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::window::WindowId;

    enum DaemonEvent {
        QueueChanged,
        PrepareUpdate,
        Tray(TrayIconEvent),
        Menu(MenuEvent),
    }

    let event_loop = EventLoop::<DaemonEvent>::with_user_event().build().context("creating Windows tray message loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let update_proxy = event_loop.create_proxy();
    srv.on_update_shutdown(move || {
        let _ = update_proxy.send_event(DaemonEvent::PrepareUpdate);
    });

    let tray_proxy = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |ev| {
        let _ = tray_proxy.send_event(DaemonEvent::Tray(ev));
    }));
    let menu_proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |ev| {
        let _ = menu_proxy.send_event(DaemonEvent::Menu(ev));
    }));

    // Wake the tray thread whenever the queue or phone AI creation jobs change (zero polling while idle).
    let q_proxy = event_loop.create_proxy();
    let rx = srv.subscribe();
    let _ = std::thread::Builder::new().name("upscaler-tray-watch".into()).spawn(move || {
        while rx.recv().is_ok() {
            if q_proxy.send_event(DaemonEvent::QueueChanged).is_err() {
                break;
            }
        }
    });

    let initial = summarize_queue(&srv.host_ip, srv.port, &srv.items());

    let status_item = MenuItem::new(&initial.status_line, false, None);
    let queue_item = MenuItem::new(&initial.queue_line, false, None);
    let open_gui = MenuItem::new("Open Officina", true, None);
    let show_qr = MenuItem::new("Show Pairing QR…", true, None);
    let open_downloads = MenuItem::new("Open Downloads Folder", true, None);
    let start_queued = MenuItem::new("Start Queued Jobs", initial.ready > 0, None);
    let scheme = if tls_active { "https" } else { "http" };
    let copy_url = MenuItem::new(format!("Copy LAN URL ({scheme}://{}:{})", srv.host_ip, srv.port), true, None);
    let startup_toggle = CheckMenuItem::new("Start with Windows", true, server::is_startup_installed(), None);
    let exit_item = MenuItem::new("Exit Daemon", true, None);

    let menu = Menu::new();
    let _ = menu.append(&status_item);
    let _ = menu.append(&queue_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&open_gui);
    let _ = menu.append(&show_qr);
    let _ = menu.append(&open_downloads);
    let _ = menu.append(&start_queued);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&copy_url);
    let _ = menu.append(&startup_toggle);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&exit_item);

    let (idle_rgba, w, h) = render_tray_icon(false);
    let (active_rgba, aw, ah) = render_tray_icon(true);
    let idle_icon = Icon::from_rgba(idle_rgba, w, h).context("building idle tray icon")?;
    let active_icon = Icon::from_rgba(active_rgba, aw, ah).context("building active tray icon")?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(&initial.tooltip)
        .with_icon(if initial.active { active_icon.clone() } else { idle_icon.clone() })
        .build()
        .context("creating Windows system tray icon")?;

    struct TrayApp {
        tray: Option<TrayIcon>,
        queue: Arc<Queue>,
        srv: server::RunningServer,
        host_ip: String,
        port: u16,
        scheme: &'static str,
        idle_icon: Icon,
        active_icon: Icon,
        was_active: bool,
        watcher: upscaler::notify::Watcher,
        status_item: MenuItem,
        queue_item: MenuItem,
        start_queued: MenuItem,
        startup_toggle: CheckMenuItem,
        id_open_gui: MenuId,
        id_show_qr: MenuId,
        id_open_downloads: MenuId,
        id_start_queued: MenuId,
        id_copy_url: MenuId,
        id_startup: MenuId,
        id_exit: MenuId,
    }

    impl TrayApp {
        fn refresh(&mut self) {
            let items = self.srv.items();
            if let Some((title, text)) = self.watcher.update(items.iter().filter(|i| i.error.as_deref() != Some("Cancelled")).map(|i| (i.id, i.state))) {
                std::thread::spawn(move || upscaler::notify::show(upscaler::APP_NAME, &title, &text));
            }
            let st = summarize_queue(&self.host_ip, self.port, &items);
            self.status_item.set_text(&st.status_line);
            self.queue_item.set_text(&st.queue_line);
            self.start_queued.set_enabled(st.ready > 0);
            self.start_queued.set_text(if st.ready > 0 { format!("Start Queued Jobs ({})", st.ready) } else { "Start Queued Jobs".into() });
            if let Some(tray) = &self.tray {
                let _ = tray.set_tooltip(Some(&st.tooltip));
                if st.active != self.was_active {
                    let _ = tray.set_icon(Some(if st.active { self.active_icon.clone() } else { self.idle_icon.clone() }));
                    self.was_active = st.active;
                }
            }
        }

        fn launch_gui(extra_arg: Option<&str>) {
            let gui = upscaler::sibling_exe("officina-gui.exe", "upscaler-gui.exe")
                .ok()
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("officina-gui.exe"));
            let mut cmd = upscaler::tools::command(&gui);
            if let Some(arg) = extra_arg {
                cmd.arg(arg);
            }
            if let Err(e) = cmd.spawn() {
                tracing::warn!("could not launch {}: {e}", gui.display());
            }
        }
    }

    impl ApplicationHandler<DaemonEvent> for TrayApp {
        fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

        fn window_event(&mut self, _event_loop: &ActiveEventLoop, _id: WindowId, _event: WindowEvent) {}

        fn user_event(&mut self, event_loop: &ActiveEventLoop, event: DaemonEvent) {
            match event {
                DaemonEvent::QueueChanged => self.refresh(),
                DaemonEvent::PrepareUpdate => {
                    tracing::info!("prepare-update drain requested; exiting cleanly for binary swap");
                    self.tray.take();
                    event_loop.exit();
                }
                DaemonEvent::Tray(TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. })
                | DaemonEvent::Tray(TrayIconEvent::DoubleClick { button: MouseButton::Left, .. }) => {
                    Self::launch_gui(None);
                }
                DaemonEvent::Tray(_) => {}
                DaemonEvent::Menu(ev) => {
                    if ev.id == self.id_open_gui {
                        Self::launch_gui(None);
                    } else if ev.id == self.id_show_qr {
                        Self::launch_gui(Some("--pair"));
                    } else if ev.id == self.id_open_downloads {
                        let dir = self.queue.download_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = upscaler::tools::command("explorer".as_ref()).arg(&dir).spawn();
                    } else if ev.id == self.id_start_queued {
                        let _ = self.queue.start_all();
                        self.refresh();
                    } else if ev.id == self.id_copy_url {
                        let url = format!("{}://{}:{}", self.scheme, self.host_ip, self.port);
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            let _ = cb.set_text(url);
                        }
                    } else if ev.id == self.id_startup {
                        let want = self.startup_toggle.is_checked();
                        if want {
                            if let Ok(exe) = std::env::current_exe()
                                && let Err(e) = server::install_startup(&exe)
                            {
                                tracing::warn!("install_startup failed: {e:#}");
                            }
                        } else if let Err(e) = server::uninstall_startup() {
                            tracing::warn!("uninstall_startup failed: {e:#}");
                        }
                        self.startup_toggle.set_checked(server::is_startup_installed());
                    } else if ev.id == self.id_exit {
                        self.tray.take();
                        event_loop.exit();
                    }
                }
            }
        }
    }

    let host_ip = srv.host_ip.clone();
    let port = srv.port;
    let mut app = TrayApp {
        tray: Some(tray),
        queue,
        srv,
        host_ip,
        port,
        scheme,
        idle_icon,
        active_icon,
        was_active: initial.active,
        watcher: Default::default(),
        id_open_gui: open_gui.id().clone(),
        id_show_qr: show_qr.id().clone(),
        id_open_downloads: open_downloads.id().clone(),
        id_start_queued: start_queued.id().clone(),
        id_copy_url: copy_url.id().clone(),
        id_startup: startup_toggle.id().clone(),
        id_exit: exit_item.id().clone(),
        status_item,
        queue_item,
        start_queued,
        startup_toggle,
    };

    let res = event_loop.run_app(&mut app).context("running Windows tray loop");
    app.srv.stop();
    res
}

#[cfg(not(windows))]
fn run_loop(_queue: Arc<Queue>, mut srv: server::RunningServer, _tls_active: bool) -> Result<()> {
    let flag = srv.update_shutdown_flag();
    while !flag.load(std::sync::atomic::Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    srv.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use upscaler::queue::IngestMode;

    fn snap(id: u64, state: ItemState, fraction: Option<f32>) -> ItemSnapshot {
        ItemSnapshot {
            id,
            name: format!("item-{id}.mp4"),
            kind: None,
            link: None,
            mode: IngestMode::Queue,
            state,
            stage: String::new(),
            fraction,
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
            key: None,
            phone: None,
            path: None,
            created_unix_ms: 0,
        }
    }

    #[test]
    fn tray_icon_renders_valid_32x32_rgba_with_distinct_leds() {
        let (idle, w, h) = render_tray_icon(false);
        let (active, aw, ah) = render_tray_icon(true);
        assert_eq!((w, h), (32, 32));
        assert_eq!((aw, ah), (32, 32));
        assert_eq!(idle.len(), 32 * 32 * 4);
        assert_eq!(active.len(), 32 * 32 * 4);
        // LED center pixel (25, 25) is emerald when idle and amber when active.
        let idx = (25 * 32 + 25) * 4;
        assert_eq!(&idle[idx..idx + 4], &[52, 211, 153, 255]);
        assert_eq!(&active[idx..idx + 4], &[245, 158, 11, 255]);
        // Center arrow shaft pixel (15, 18) is Signal Red.
        let arrow = (18 * 32 + 15) * 4;
        assert_eq!(&idle[arrow..arrow + 4], &[239, 68, 68, 255]);
    }

    #[test]
    fn queue_summary_reflects_idle_and_active_states() {
        let empty = summarize_queue("192.168.0.16", 7865, &[]);
        assert!(!empty.active);
        assert_eq!(empty.ready, 0);
        assert!(empty.status_line.contains("Idle"));
        assert_eq!(empty.queue_line, "Queue: Empty");

        let busy = summarize_queue(
            "192.168.0.16",
            7865,
            &[
                snap(1, ItemState::Working, Some(0.64)),
                snap(2, ItemState::Downloading, Some(0.2)),
                snap(3, ItemState::Ready, None),
                snap(4, ItemState::Done, Some(1.0)),
            ],
        );
        assert!(busy.active);
        assert_eq!(busy.ready, 1);
        assert!(busy.status_line.contains("Upscaling 64%"));
        assert!(busy.queue_line.contains("1 GPU"));
        assert!(busy.queue_line.contains("1 DL"));
        assert!(busy.queue_line.contains("1 ready"));
        assert!(busy.queue_line.contains("1 done"));
    }
}
