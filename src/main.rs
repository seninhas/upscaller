//! `officina`: the command-line front end, for scripts and unattended folders. The window app
//! (`officina-gui`) is the main way in; both use the same engine (`src/lib.rs`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use upscaler::config::Config;
use upscaler::job::{self, Cancel, Settings};
use upscaler::look::{Cube, Grade};
use upscaler::media::Media;
use upscaler::options::{self, Codec, Container, Method, Offer, Preferred, Quality, Saved, UPSCALED_MARK};
use upscaler::outbox::{Outbox, What};
use upscaler::picture;
use upscaler::prefs::Prefs;
use upscaler::preset::{self, Preset, Presets};
use upscaler::queue::{IngestMode, Queue};
use upscaler::repair::{self, Noise, Repair};
use upscaler::sound::Sound;
use upscaler::tools::Tools;
use upscaler::{fetch, gpu, server, share, smooth, units, watch};

#[derive(Parser)]
#[command(name = "officina", version, about = "Officina — GPU video and picture upscaling for Windows 11 (FFmpeg + NVENC, AI models in ONNX Runtime)")]
struct Cli {
    /// Settings file (default: OFFICINA_CONFIG / UPSCALER_CONFIG, then officina.toml / upscaler.toml next to the app or here).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct Picks {
    /// Start from a preset saved in the window (`officina presets` lists them); the options here
    /// go on top.
    #[arg(long, value_name = "NAME")]
    preset: Option<String>,
    /// Short side of the output: 1080, 1440 or 2160 (4K). Default: the recommendation.
    #[arg(long)]
    resolution: Option<u32>,
    #[arg(long, value_enum)]
    method: Option<Method>,
    #[arg(long, value_enum)]
    codec: Option<Codec>,
    #[arg(long, value_enum)]
    quality: Option<Quality>,
    #[arg(long, value_enum)]
    container: Option<Container>,
    /// AV1 only: about 15-20% smaller files at the same quality, about 3x slower to encode
    /// (needs an RTX 50 series card).
    #[arg(long)]
    smaller: bool,
    /// AI method: the Sharp style (Real-ESRGAN x4plus) for soft or blurry video up to 720p,
    /// about ten times slower than the default Natural style. --natural forces Natural.
    #[arg(long, conflicts_with = "natural")]
    sharp: bool,
    #[arg(long)]
    natural: bool,
    /// Pictures: how much of the Sharp style, 0 (Natural) to 100 (Sharp, the default). Between
    /// them both models run and their results are mixed.
    #[arg(long, conflicts_with = "natural", value_parser = clap::value_parser!(u8).range(0..=100))]
    strength: Option<u8>,
    /// Pictures: times the original size, 2 to 4. Default: the recommendation.
    #[arg(long, conflicts_with = "long")]
    scale: Option<u32>,
    /// Pictures: the long side of the output, 3840 (4K) or 7680 (8K).
    #[arg(long)]
    long: Option<u32>,
    /// Video of your own: fill in this area (a date stamp, a scratch) from what is around it,
    /// as x,y,width,height in the original's pixels.
    #[arg(long, value_name = "X,Y,W,H")]
    clean: Option<options::Area>,
    /// Video up to 1080p and 30 fps: twice the frame rate, with frames made in between by your
    /// ComfyUI.
    #[arg(long)]
    smooth: bool,
    /// Pictures: the output format. Default: the original's (PNG for BMP, TIFF and GIF).
    #[arg(long, value_enum)]
    format: Option<picture::Format>,
    /// Restore faces using ONNX face restoration (optional strength 0.1..=1.0, default 0.65; pass as `--faces=0.8`).
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "0.65", value_name = "STRENGTH", value_parser = parse_face_strength)]
    faces: Option<f32>,
    /// Pictures: an old photograph. Takes out grain and brings faded colours back.
    #[arg(long)]
    old_photo: bool,
    /// AI method (video): run a 1× SD de-blocking/pre-cleaning pass before upscaling.
    #[arg(long)]
    preclean: bool,
    /// Video: perceptual quality target (VMAF 80..=99); runs a 3-step secant CQ search before encoding.
    #[arg(long, value_name = "80..99", value_parser = clap::value_parser!(u8).range(80..=99))]
    target_vmaf: Option<u8>,
    #[command(flatten)]
    colours: Colours,
    #[command(flatten)]
    repair: Repairs,
    #[command(flatten)]
    sound: Sounds,
}

/// Better sound, for videos. Without any of these the sound is copied as it is.
#[derive(clap::Args, Debug, Clone, Default)]
struct Sounds {
    /// Take out hiss, and hum from the mains.
    #[arg(long)]
    less_hiss: bool,
    /// Bring voices forward.
    #[arg(long)]
    clear_speech: bool,
    /// Give the video an even loudness of -16 LUFS.
    #[arg(long)]
    even_loudness: bool,
}

impl Sounds {
    fn any_set(&self) -> bool {
        self.less_hiss || self.clear_speech || self.even_loudness
    }

    /// These on top of what a preset set.
    fn over(&self, was: Sound) -> Sound {
        Sound { hiss: was.hiss || self.less_hiss, speech: was.speech || self.clear_speech, loudness: was.loudness || self.even_loudness }
    }
}

/// Repairing old videos. `officina info` says what a video needs.
#[derive(clap::Args, Debug, Clone, Default)]
struct Repairs {
    /// SDR video: take out noise and grain.
    #[arg(long, value_enum)]
    noise: Option<Noise>,
    /// SDR video: cut off black bars. They are found by themselves; or give the picture inside
    /// them as x,y,width,height in the original's pixels, with `--cut-bars=0,140,1920,800`.
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "X,Y,W,H")]
    cut_bars: Option<Option<options::Area>>,
    /// 8-bit video: steady a shaky picture. It is followed through the whole video first, and
    /// enlarged a little to hide the edges.
    #[arg(long)]
    steady: bool,
    /// Film that was converted for American or Japanese TV (29.97 fps): give it its 24 frames a
    /// second back.
    #[arg(long)]
    undo_tv: bool,
}

impl Repairs {
    fn any_set(&self) -> bool {
        self.noise.is_some() || self.cut_bars.is_some() || self.steady || self.undo_tv
    }

    /// These on top of what a preset set.
    fn over(&self, was: Repair, tools: &Tools, offer: &Offer) -> Result<Repair> {
        let bars = match self.cut_bars {
            None => None,
            Some(Some(area)) => Some(area),
            Some(None) => {
                if !offer.filters.iter().any(|f| f == "cropdetect") {
                    bail!("this FFmpeg can't look for black bars; give the picture inside them, as --cut-bars=X,Y,W,H");
                }
                let found = repair::look(tools, &offer.media, &offer.filters).bars;
                match found {
                    Some(a) => eprintln!("black bars: keeping {} × {} at {},{}", a.w, a.h, a.x, a.y),
                    None => eprintln!("no black bars were found"),
                }
                found
            }
        };
        Ok(Repair { noise: self.noise.unwrap_or(was.noise), bars, steady: self.steady, film: self.undo_tv })
    }
}

fn parse_face_strength(s: &str) -> Result<f32, String> {
    let v: f32 = s.parse().map_err(|_| format!("invalid face strength {s:?}; expected a number from 0.1 to 1.0"))?;
    if !v.is_finite() || !(0.1..=1.0).contains(&v) {
        return Err("face strength must be between 0.1 and 1.0".into());
    }
    Ok(v)
}

/// Colour correction, for SDR videos and pictures.
#[derive(clap::Args, Debug, Clone, Default)]
struct Colours {
    /// Lighter (up to 100) or darker (down to -100); black and white stay.
    #[arg(long, value_name = "-100..100", allow_hyphen_values = true, value_parser = clap::value_parser!(i8).range(-100..=100))]
    brightness: Option<i8>,
    /// More or less difference between light and dark.
    #[arg(long, value_name = "-100..100", allow_hyphen_values = true, value_parser = clap::value_parser!(i8).range(-100..=100))]
    contrast: Option<i8>,
    /// Stronger or weaker colours; -100 is black and white.
    #[arg(long, value_name = "-100..100", allow_hyphen_values = true, value_parser = clap::value_parser!(i8).range(-100..=100))]
    saturation: Option<i8>,
    /// Warmer (up to 100) or cooler (down to -100).
    #[arg(long, value_name = "-100..100", allow_hyphen_values = true, value_parser = clap::value_parser!(i8).range(-100..=100))]
    temperature: Option<i8>,
    /// A colour table of your own (.cube). It goes before the others.
    #[arg(long, value_name = "FILE")]
    cube: Option<PathBuf>,
}

impl Colours {
    fn any_set(&self) -> bool {
        self.brightness.is_some() || self.contrast.is_some() || self.saturation.is_some() || self.temperature.is_some() || self.cube.is_some()
    }

    /// These on top of what a preset set.
    fn over(&self, was: Grade) -> Result<Grade> {
        let cube = match &self.cube {
            Some(p) => Some(Cube::at(&std::path::absolute(p).with_context(|| format!("finding {}", p.display()))?)),
            None => was.cube,
        };
        let grade = Grade {
            brightness: self.brightness.unwrap_or(was.brightness),
            contrast: self.contrast.unwrap_or(was.contrast),
            saturation: self.saturation.unwrap_or(was.saturation),
            temperature: self.temperature.unwrap_or(was.temperature),
            cube,
        };
        // A table that can't be used is told now, not after a download or a wait.
        grade.table()?;
        Ok(grade)
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the graphics card and which encoders work.
    Check,
    /// Describe a video or picture and what the app would offer for it.
    Info { input: PathBuf },
    /// Upscale one video or picture (the recommended settings unless told otherwise). A web
    /// link is downloaded first (see `download`).
    Run {
        input: PathBuf,
        /// Output file (default: next to the input).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Video: trim start time (SS, MM:SS, or HH:MM:SS, with optional fractional seconds).
        #[arg(long, value_name = "TIME")]
        start: Option<String>,
        /// Video: trim end time (SS, MM:SS, or HH:MM:SS, with optional fractional seconds).
        #[arg(long, value_name = "TIME")]
        end: Option<String>,
        /// Everything in a playlist, or on a page with many pictures (the first 50), instead of
        /// just one video.
        #[arg(long)]
        playlist: bool,
        #[command(flatten)]
        picks: Picks,
    },
    /// Download a video or picture from a web link into the download folder: direct links to
    /// video files, streams and pictures with FFmpeg, web pages (YouTube, Vimeo, ...) with yt-dlp.
    Download {
        url: String,
        /// Everything in a playlist, or on a page with many pictures (the first 50), instead of
        /// just one video.
        #[arg(long)]
        playlist: bool,
    },
    /// Update yt-dlp to its latest release; sites change often, and an old yt-dlp stops working.
    UpdateYtdlp,
    /// Download and verify the ONNX face restoration models (YuNet + GFPGAN 1.4).
    InstallFaceModels,
    /// Install the TensorRT-RTX runtime and report the v1.0 ONNX model inventory.
    SetupAi {
        /// Skip downloading TensorRT-RTX and only inspect the ONNX model inventory.
        #[arg(long)]
        models_only: bool,
    },
    /// Check for or apply a signed Ed25519 + Zstandard atomic self-update.
    Update {
        /// Optional manifest URL or local file path (default: official GitHub release manifest).
        #[arg(long, value_name = "URL_OR_PATH")]
        manifest: Option<String>,
        /// Trusted Ed25519 release verification public key (64-char hex or base64).
        #[arg(long, value_name = "HEX")]
        public_key: Option<String>,
        /// Verify signature and report availability without modifying installed binaries.
        #[arg(long)]
        check_only: bool,
        /// Internal CI hook: sign a manifest.json file with ED25519_UPDATE_KEY to manifest.json.sig.
        #[arg(long, hide = true, value_name = "PATH")]
        sign_manifest: Option<PathBuf>,
        /// For whoever publishes releases: make a new signing key. The private half goes into this
        /// file, the public half is printed. See docs/releasing.md.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["manifest", "public_key", "check_only", "sign_manifest"])]
        new_key: Option<PathBuf>,
    },
    /// Make a small copy of a video or picture for a phone, or under a size limit, e.g.
    /// `officina copy movie.mkv --for 25mb`. Saves "name (under 25 MB).mp4".
    Copy {
        input: PathBuf,
        /// phone: plays anywhere, up to 1080p. 25mb, 10mb: fits under that size.
        #[arg(long = "for", value_enum, default_value_t = share::Preset::Phone)]
        preset: share::Preset,
    },
    /// Upscale every video and picture that settles in a folder, until stopped (settings from
    /// [watch]; pictures get the recommended size and keep their format).
    Watch {
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        /// A preset saved in the window, instead of the settings from [watch].
        #[arg(long, value_name = "NAME")]
        preset: Option<String>,
    },
    /// Send files, links or a text to a phone with Nuntius. Without anything to send: list the
    /// phones, and what is on its way.
    Send {
        /// Files and web links.
        what: Vec<String>,
        /// A text to send.
        #[arg(long)]
        text: Option<String>,
        /// Which phone, by name, when there is more than one.
        #[arg(long, value_name = "PHONE")]
        to: Option<String>,
    },
    /// List the presets saved in the window, for `--preset`.
    Presets,
    /// Write officina.toml with every setting at its default.
    InitConfig {
        #[arg(default_value = "officina.toml")]
        path: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Run the low-energy Wi-Fi LAN companion server for the Nuntius Android companion app.
    Serve {
        /// Port to listen on (default: 7865 or [companion].port).
        #[arg(long)]
        port: Option<u16>,
        /// Bind address (default: 0.0.0.0 or [companion].bind).
        #[arg(long)]
        bind: Option<String>,
        /// Default action for ingested links and uploads: download-only, queue, or upscale.
        #[arg(long, value_enum)]
        mode: Option<IngestMode>,
        /// Print the pairing QR code and exit without running the server.
        #[arg(long)]
        pair_only: bool,
        /// Generate a fresh pairing token before starting (invalidates previous phone pairings).
        #[arg(long)]
        rotate_token: bool,
        /// Register the windowless background daemon (`officina-daemon.exe`) to start on Windows login.
        #[arg(long)]
        install_startup: bool,
        /// Remove the Windows login startup entry for the background daemon.
        #[arg(long)]
        uninstall_startup: bool,
    },
}

fn main() -> ExitCode {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        upscaler::update::sweep_previous(dir);
    }
    let filter = tracing_subscriber::EnvFilter::try_from_env("OFFICINA_LOG")
        .or_else(|_| tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG"))
        .unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    let result = run(Cli::parse());
    // A ComfyUI started on the way would outlive this program.
    upscaler::comfy::stop_server();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn effective_comfy(config: &Config) -> (PathBuf, PathBuf) {
    let settings = upscaler::studio::settings::Settings::load().unwrap_or_default();
    upscaler::studio::effective_comfy_paths(config, &settings)
}

fn run(cli: Cli) -> Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    match cli.command {
        Cmd::InitConfig { path, force } => {
            if path.exists() && !force {
                bail!("{} exists; pass --force to overwrite it", path.display());
            }
            std::fs::write(&path, Config::default().to_toml()?).with_context(|| format!("writing {}", path.display()))?;
            println!("wrote {}", path.display());
            Ok(())
        }
        Cmd::Serve { port, bind, mode, pair_only, rotate_token, install_startup, uninstall_startup } => {
            if uninstall_startup {
                if server::uninstall_startup()? {
                    println!("removed Officina Companion from Windows Startup");
                } else {
                    println!("Officina Companion was not registered in Windows Startup");
                }
                return Ok(());
            }
            if install_startup {
                let (primary, legacy) = if cfg!(windows) { ("officina-daemon.exe", "upscaler-daemon.exe") } else { ("officina-daemon", "upscaler-daemon") };
                let exe = upscaler::sibling_exe(primary, legacy)?;
                let link = server::install_startup(&exe)?;
                println!("registered {} in Windows Startup ({})", exe.display(), link.display());
                return Ok(());
            }
            let token = if rotate_token { server::rotate_token()? } else { server::resolve_token(&config.companion)? };
            let bind = bind.unwrap_or_else(|| config.companion.bind.clone());
            let port = port.unwrap_or(config.companion.port);
            let mode = mode.unwrap_or(config.companion.default_mode);
            let require_tls = config.companion.require_tls;
            let scheme = if require_tls { "https" } else { "http" };
            if pair_only {
                let lan_ip = server::local_lan_ip();
                let ts_ip = server::tailscale_ip();
                let host = upscaler::queue::host_name();
                let tls_id = server::tls::load_or_create()?;
                let uri = server::pairing_uri_v2(&host, &lan_ip, ts_ip.as_deref(), port, &token, &tls_id.spki_b64url);
                println!("Officina Companion Server (Nuntius)");
                println!("  LAN URL:   {scheme}://{lan_ip}:{port}");
                if let Some(ts) = &ts_ip {
                    println!("  Tailscale: {scheme}://{ts}:{port}");
                }
                println!("  Mode:      {}", mode.as_str());
                println!("  Pair URI:  {uri}\n");
                if let Ok(qr) = server::qr_terminal(&uri) {
                    println!("{qr}");
                }
                return Ok(());
            }
            let tools = Tools::find(&config)?;
            fetch::SignIn::parse(&config.sign_in_browser)?;
            let queue = Queue::new(config.clone(), tools, None, Prefs::load);
            let mut srv = server::start_with_tls(
                std::sync::Arc::new(queue.clone()),
                &bind,
                port,
                token,
                mode,
                config.companion.max_upload_bytes,
                config.companion.advertise_mdns,
                require_tls,
            )?;
            let uri = srv.pairing_uri();
            println!("Officina Companion Server (Nuntius)");
            println!("  LAN URL:   {scheme}://{}:{}", srv.host_ip, srv.port);
            if let Some(ts) = &srv.tailscale_ip {
                println!("  Tailscale: {scheme}://{ts}:{}", srv.port);
            }
            println!("  Mode:      {}", mode.as_str());
            println!("  Pair URI:  {uri}\n");
            if let Ok(qr) = server::qr_terminal(&uri) {
                println!("{qr}");
            }
            if let Some(path) = Queue::store_path()
                    && let Err(e) = queue.keep_in(&path)
            {
                    eprintln!("the queue won't be remembered: {e:#}");
            }
            let _chores = upscaler::chores::start(std::sync::Arc::new(queue.clone()), Prefs::load);
            let shutdown_signal = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
            let sig_cb = std::sync::Arc::clone(&shutdown_signal);
            srv.on_update_shutdown(move || {
                let (lock, cvar) = &*sig_cb;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cvar.notify_all();
            });
            println!("Listening on {scheme}://{bind}:{} (Ctrl+C to stop)...", srv.port);
            let flag = srv.update_shutdown_flag();
            let (lock, cvar) = &*shutdown_signal;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*guard && !flag.load(std::sync::atomic::Ordering::Acquire) {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            drop(guard);
            eprintln!("Prepare-update drain requested; stopping companion server cleanly...");
            srv.stop();
            queue.shutdown();
            Ok(())
        }
        Cmd::Check => {
            let tools = Tools::find(&config)?;
            println!("FFmpeg:      {}", tools.ffmpeg_version());
            println!("TensorRT:    {}", tools.tensorrt_rtx.as_ref().map_or("not found (the AI method uses DirectML)".into(), |p| p.display().to_string()));
            println!("AI method:   {}", tools.ai.map_or("unavailable".into(), |a| a.label()));
            println!(
                "Face models: {}",
                tools.face.as_ref().map_or_else(
                    || "not installed (run officina install-face-models)".to_string(),
                    |fm| format!("ready ({})", fm.kind.label()),
                )
            );
            println!(
                "yt-dlp:      {}",
                fetch::ytdlp_version(&tools).map_or_else(|| "not installed (only direct links to video files can be downloaded)".to_string(), |v| format!("{v}, Deno {}", if tools.deno.is_some() { "found" } else { "not found (needed for YouTube)" }))
            );
            println!("gallery-dl:  {}", tools.gallery_dl.as_ref().map_or("not installed (needed for pages with many pictures)".into(), |p| p.display().to_string()));
            let (comfy_root, comfy_models) = effective_comfy(&config);
            println!(
                "Smoother:    {}",
                smooth::find_preferred(&tools, &comfy_root, &comfy_models)
                    .map_or_else(|e| format!("unavailable ({e})"), |s| s.availability_label().into())
            );
            let model_tag = |p: &Option<PathBuf>| if p.is_some() { "ready" } else { "not installed" };
            println!(
                "v1.0 ONNX:   PLKSR-tiny: {} · RealPLKSR: {} · SRVGG: {} · 1x preclean: {} · RIFE v4.25: {}",
                model_tag(&tools.plksr_tiny),
                model_tag(&tools.realplksr_photo),
                model_tag(&tools.srvgg_balanced),
                model_tag(&tools.preclean_sd),
                model_tag(&tools.rife_onnx),
            );
            let g = gpu::detect(&tools);
            println!("Card:        {}", g.summary());
            if g.has_nvenc() {
                println!("NVENC:       {}", g.nvenc.iter().map(|c| c.label()).collect::<Vec<_>>().join(", "));
                let split: Vec<_> = g.split_encode.iter().map(|c| c.label()).collect();
                println!("Split frames: {}", if split.is_empty() { "no (one encoder at a time)".to_string() } else { format!("{} across both encoders", split.join(", ")) });
            } else {
                println!("NVENC:       not working ({})", g.nvenc_error.as_deref().unwrap_or("unknown"));
                println!("CPU encoders: {}", g.software.iter().map(|c| c.label()).collect::<Vec<_>>().join(", "));
            }
            Ok(())
        }
        Cmd::Info { input } => {
            let tools = Tools::find(&config)?;
            let link = input.to_string_lossy().trim().to_string();
            if fetch::is_link(&link) && !fetch::is_direct(&link) {
                if let Some(why) = fetch::why_not(&tools, &link) {
                    bail!("{why}");
                }
                let sign_in = fetch::SignIn::parse(&config.sign_in_browser)?;
                describe_link(&fetch::link_info(&tools, &link, sign_in.as_ref())?);
                return Ok(());
            }
            // FFmpeg reads direct links to files itself.
            let media = Media::probe(&tools, &input)?;
            if media.is_image() {
                describe_picture(&tools.picture_offer(&media)?);
                return Ok(());
            }
            let (comfy_root, comfy_models) = effective_comfy(&config);
            let offer = tools.video_offer(&media, &gpu::detect(&tools), smooth::find_preferred(&tools, &comfy_root, &comfy_models))?;
            describe(&offer);
            let found = repair::look(&tools, &media, &offer.filters);
            if let Some(a) = found.bars {
                println!("Black bars: --cut-bars leaves {} × {} at {},{}", a.w, a.h, a.x, a.y);
            }
            if found.film {
                println!("Film converted for TV: --undo-tv gives it its 24 frames a second back");
            }
            Ok(())
        }
        Cmd::Send { what, text, to } => {
            let outbox = Outbox::open().context("there is no settings folder")?;
            if what.is_empty() && text.is_none() {
                let phones = outbox.phones()?;
                if phones.is_empty() {
                    println!("No phone has asked for its post yet. Open Nuntius 1.1 or newer on the phone once.");
                }
                let all = outbox.all()?;
                for p in &phones {
                    println!("{} ({}), last seen {}", p.name, p.tag(), upscaler::ui::ago(p.seen_unix_ms / 1000));
                    for x in all.iter().filter(|x| x.phone == p.id) {
                        println!("  {:<24} {}", x.state(), x.what.label());
                    }
                }
                return Ok(());
            }
            let phone = outbox.find(to.as_deref())?;
            let (mut sent, mut failed) = (0, 0);
            let things = what.into_iter().map(|w| if fetch::is_link(&w) { What::Link(w) } else { What::File(w.into()) }).chain(text.map(What::Text));
            for w in things {
                match outbox.send(&phone, w) {
                    Ok(p) => {
                        sent += 1;
                        println!("on its way to {}: {}", phone.name, p.what.label());
                    }
                    Err(e) => {
                        failed += 1;
                        eprintln!("not sent: {e:#}");
                    }
                }
            }
            if sent > 0 {
                println!("Nuntius gets it at once while it is open, otherwise within about 15 minutes. Keep files where they are until then.");
            }
            if failed > 0 {
                bail!("{failed} could not be sent");
            }
            Ok(())
        }
        Cmd::Presets => {
            let all = Presets::open().context("there is no settings folder")?.list()?;
            if all.is_empty() {
                println!("There are none yet. Save one in the window: PRESET, at the top of a file's settings.");
            }
            for p in all {
                println!("{}", p.name);
                if let Some(v) = &p.video {
                    println!("  videos:   {}", v.describe());
                }
                if let Some(v) = &p.picture {
                    println!("  pictures: {}", v.describe());
                }
            }
            Ok(())
        }
        Cmd::Download { url, playlist } => {
            let tools = Tools::find(&config)?;
            if playlist {
                let sign_in = fetch::SignIn::parse(&config.sign_in_browser)?;
                let urls = fetch::expand_playlist(&tools, &url, sign_in.as_ref(), fetch::MAX_PLAYLIST_ENTRIES)?;
                if urls.is_empty() {
                    bail!("nothing was found on that page");
                }
                eprintln!("list: {} item(s)", urls.len());
                let mut failures = 0usize;
                for (i, entry_url) in urls.iter().enumerate() {
                    eprintln!("[{}/{}] {}", i + 1, urls.len(), fetch::link_label(entry_url));
                    match download(&config, &tools, entry_url) {
                        Ok(file) => println!("{}", file.display()),
                        Err(e) => {
                            eprintln!("error ({}/{}): {e:#}", i + 1, urls.len());
                            failures += 1;
                        }
                    }
                }
                if failures > 0 {
                    bail!("{failures} of {} playlist downloads failed", urls.len());
                }
                return Ok(());
            }
            let file = download(&config, &tools, &url)?;
            println!("{}", file.display());
            Ok(())
        }
        Cmd::Copy { input, preset } => {
            let tools = Tools::find(&config)?;
            let out = share::make(&tools, &input, preset, &Cancel::default(), &mut |p| {
                if let Some(f) = p.fraction {
                    eprint!("\r{} {:3.0}%", p.stage, f * 100.0);
                }
            });
            eprintln!();
            println!("{}", out?.display());
            Ok(())
        }
        Cmd::UpdateYtdlp => {
            let tools = Tools::find(&config)?;
            println!("{}", fetch::update_ytdlp(&tools)?);
            Ok(())
        }
        Cmd::InstallFaceModels => {
            let dir = upscaler::face::models_dir_for(&config.models)?;
            eprintln!("Installing face models into {}...", dir.display());
            let mut last = (String::new(), -1i32);
            upscaler::face::install(&dir, &Cancel::default(), &mut |p| {
                let pct = p.fraction.map_or(-1, |f| (f * 100.0) as i32);
                if p.stage != last.0 || pct / 5 != last.1 / 5 {
                    if pct >= 0 {
                        eprintln!("{}: {pct}%", p.stage);
                    } else {
                        eprintln!("{}", p.stage);
                    }
                    last = (p.stage.clone(), pct);
                }
            })?;
            println!("Face models ready in {}", dir.display());
            Ok(())
        }
        Cmd::SetupAi { models_only } => {
            let mut last = (String::new(), -1i32);
            let report = upscaler::tools::setup_ai(models_only, &Cancel::default(), &mut |p| {
                let pct = p.fraction.map_or(-1, |f| (f * 100.0) as i32);
                if p.stage != last.0 || pct / 5 != last.1 / 5 {
                    if pct >= 0 {
                        eprintln!("{}: {pct}%", p.stage);
                    } else {
                        eprintln!("{}", p.stage);
                    }
                    last = (p.stage.clone(), pct);
                }
            })?;
            match (&report.tensorrt_rtx_dir, &report.tensorrt_rtx_version) {
                (Some(dir), Some(ver)) => println!("TensorRT-RTX: {ver} installed in {}", dir.display()),
                (Some(dir), None) => println!("TensorRT-RTX: ready in {}", dir.display()),
                (None, _) => println!("TensorRT-RTX: not installed (DirectML fallback active)"),
            }
            println!("Models dir:   {}", report.models_dir.display());
            for m in &report.models {
                match &m.installed {
                    Some(path) => println!("  [ready]   {:<30} ({})", m.name, path.display()),
                    None => println!("  [missing] {:<30} ({}) — build: {}", m.name, m.file, m.build_hint),
                }
            }
            Ok(())
        }
        Cmd::Update { manifest, public_key, check_only, sign_manifest, new_key } => {
            if let Some(path) = new_key {
                println!("{}", upscaler::update::new_key_file(&path)?);
                return Ok(());
            }
            if let Some(path) = sign_manifest {
                let key = std::env::var("ED25519_UPDATE_KEY").context("ED25519_UPDATE_KEY environment variable is not set")?;
                let sig_path = upscaler::update::sign_manifest_file(&path, &key)?;
                println!("{}", sig_path.display());
                return Ok(());
            }
            let mut last = (String::new(), -1i32);
            let msg = upscaler::update::run_cli_update(manifest.as_deref(), public_key.as_deref(), check_only, &Cancel::default(), &mut |p| {
                let pct = p.fraction.map_or(-1, |f| (f * 100.0) as i32);
                if p.stage != last.0 || pct / 10 != last.1 / 10 {
                    if pct >= 0 {
                        eprintln!("{}: {pct}%", p.stage);
                    } else {
                        eprintln!("{}", p.stage);
                    }
                    last = (p.stage.clone(), pct);
                }
            })?;
            println!("{msg}");
            Ok(())
        }
        Cmd::Run { input, output, start, end, playlist, picks } => {
            let trim_start = start.as_deref().map(units::parse_timestamp).transpose().context("invalid --start time")?;
            let trim_end = end.as_deref().map(units::parse_timestamp).transpose().context("invalid --end time")?;
            let preset = picks.preset.as_deref().map(find_preset).transpose()?;
            let tools = Tools::find(&config)?;
            let raw = input.to_string_lossy().into_owned();
            if picks.clean.is_some() && fetch::is_link(&raw) {
                bail!("--clean is for your own files, not for links");
            }
            if playlist {
                if !fetch::is_link(&raw) {
                    bail!("--playlist requires a web link");
                }
                if output.is_some() {
                    bail!("--output can't be used with --playlist");
                }
                let sign_in = fetch::SignIn::parse(&config.sign_in_browser)?;
                let urls = fetch::expand_playlist(&tools, &raw, sign_in.as_ref(), fetch::MAX_PLAYLIST_ENTRIES)?;
                if urls.is_empty() {
                    bail!("nothing was found on that page");
                }
                eprintln!("list: {} item(s)", urls.len());
                let g = gpu::detect(&tools);
                let mut failures = 0usize;
                for (i, entry_url) in urls.iter().enumerate() {
                    eprintln!("[{}/{}] {}", i + 1, urls.len(), fetch::link_label(entry_url));
                    let step = download(&config, &tools, entry_url)
                        .and_then(|file| kept_if_largest(&file, run_one_file(&config, &tools, &g, file.clone(), None, trim_start, trim_end, &picks, preset.as_ref())));
                    if let Err(e) = step {
                        eprintln!("error ({}/{}): {e:#}", i + 1, urls.len());
                        failures += 1;
                    }
                }
                if failures > 0 {
                    bail!("{failures} of {} playlist items failed", urls.len());
                }
                return Ok(());
            }
            let input = if fetch::is_link(&raw) { download(&config, &tools, &raw)? } else { input };
            let g = gpu::detect(&tools);
            let done = run_one_file(&config, &tools, &g, input.clone(), output, trim_start, trim_end, &picks, preset.as_ref());
            if fetch::is_link(&raw) { kept_if_largest(&input, done) } else { done }
        }
        Cmd::Watch { input, output, preset } => {
            let preset = preset.as_deref().map(find_preset).transpose()?;
            let input = input.unwrap_or_else(|| config.watch.input.clone());
            let output = output.unwrap_or_else(|| config.watch.output.clone());
            if input.as_os_str().is_empty() || output.as_os_str().is_empty() {
                bail!("watch needs an input and an output folder (--input/--output or [watch] in officina.toml / upscaler.toml)");
            }
            std::fs::create_dir_all(&output).with_context(|| format!("creating {}", output.display()))?;
            if input.canonicalize().ok() == output.canonicalize().ok() {
                bail!("the watched folder and the output folder must differ");
            }
            watch_loop(&config, &input, &output, preset.as_ref())
        }
    }
}

fn find_preset(name: &str) -> Result<Preset> {
    let all = Presets::open().context("there is no settings folder")?.list()?;
    preset::named(&all, name).cloned().with_context(|| format!("there is no preset called {name:?}; see `officina presets`"))
}

/// Says what of a preset a file can't have.
fn tell_missed(missed: &[&str]) {
    if !missed.is_empty() {
        eprintln!("note: this file can't have everything in the preset; left out: {}", missed.join(", "));
    }
}

fn filter_video_missed<'a>(missed: Vec<&'a str>, picks: &Picks) -> Vec<&'a str> {
    missed
        .into_iter()
        .filter(|&what| match what {
            "the size" => picks.resolution.is_none(),
            "the format" => picks.codec.is_none(),
            "AI detail" => picks.method.is_none(),
            "the Sharp style" => !(picks.sharp || picks.natural || picks.method == Some(Method::Fast)),
            "smoother motion" => !picks.smooth,
            "restored faces" => picks.faces.is_none(),
            "the colours" => !picks.colours.any_set(),
            "less noise" => picks.repair.noise.is_none(),
            _ => true,
        })
        .collect()
}

fn filter_picture_missed<'a>(missed: Vec<&'a str>, picks: &Picks) -> Vec<&'a str> {
    missed
        .into_iter()
        .filter(|&what| match what {
            "the size" => picks.scale.is_none() && picks.long.is_none(),
            "the format" => picks.format.is_none(),
            "AI detail" => picks.method.is_none(),
            "the Sharp style" => !(picks.sharp || picks.natural || picks.strength.is_some() || picks.method == Some(Method::Fast)),
            "restored faces" => picks.faces.is_none(),
            "the colours" => !picks.colours.any_set(),
            "less noise" => picks.repair.noise.is_none(),
            _ => true,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn run_one_file(
    config: &Config,
    tools: &Tools,
    g: &gpu::Gpu,
    input: PathBuf,
    output: Option<PathBuf>,
    trim_start: Option<f64>,
    trim_end: Option<f64>,
    picks: &Picks,
    preset: Option<&Preset>,
) -> Result<()> {
    let media = Media::probe(tools, &input)?;
    if media.is_image() {
        if trim_start.is_some() || trim_end.is_some() {
            bail!("--start and --end are for videos; this is a picture");
        }
        if picks.clean.is_some() {
            bail!("--clean is for videos; for a picture use `cubiculum-cli edit --area`");
        }
        if picks.repair.any_set() {
            bail!("--noise, --cut-bars, --steady and --undo-tv are for videos");
        }
        if picks.sound.any_set() {
            bail!("--less-hiss, --clear-speech and --even-loudness are for videos");
        }
        return run_picture(config, tools, &media, output, picks, preset);
    }
    if picks.scale.is_some() || picks.long.is_some() || picks.format.is_some() || picks.old_photo {
        bail!("--scale, --long, --format and --old-photo are for pictures; this is a video");
    }
    if let Some(p) = preset
        && p.video.is_none()
    {
        eprintln!("warning: preset {:?} has no video settings; using recommended settings", p.name);
    }
    let saved = preset.and_then(|p| p.video);
    let (comfy_root, comfy_models) = effective_comfy(config);
    let smoother = if picks.smooth || saved.is_some_and(|s| s.smooth) { smooth::find_preferred(tools, &comfy_root, &comfy_models) } else { Err(String::new()) };
    let offer = tools.video_offer(&media, g, smoother)?;
    let mut c = offer.recommended;
    let mut missed = Vec::new();
    if let Some(saved) = &saved {
        c = offer.choices_saved(saved);
        missed = filter_video_missed(saved.missed(&c), picks);
    }
    c.resolution = picks.resolution.unwrap_or(c.resolution);
    c.method = picks.method.unwrap_or(c.method);
    c.codec = picks.codec.unwrap_or(c.codec);
    c.quality = picks.quality.unwrap_or(c.quality);
    c.container = picks.container.unwrap_or(c.container);
    if c.codec.for_editing() {
        if picks.quality.is_some() || picks.container.is_some() {
            bail!("{} has one quality and always goes in a .mov file; leave out --quality and --container", c.codec.label());
        }
        if output.as_ref().is_some_and(|o| !o.extension().is_some_and(|e| e.eq_ignore_ascii_case("mov"))) {
            bail!("{} goes in a .mov file; give the output that ending", c.codec.label());
        }
    }
    if picks.smaller && (!offer.smaller_ok || c.codec != options::Codec::Av1) {
        bail!("--smaller needs AV1 on an RTX 50 series card (av1_nvenc with -tune uhq)");
    }
    c.smaller |= picks.smaller;
    c.clean = picks.clean;
    c.colours = picks.colours.over(c.colours)?;
    c.repair = picks.repair.over(c.repair, tools, &offer)?;
    c.sound = picks.sound.over(c.sound);
    for loss in upscaler::sound::losses(&c.sound, &media.audio) {
        eprintln!("{loss}");
    }
    c.smooth |= picks.smooth;
    // Faces need the AI method: the preset's go if that was turned off here.
    c.faces = picks.faces.or(c.faces.filter(|_| c.method == Method::Ai));
    if c.faces.is_some() && picks.method.is_none() && c.method == Method::Fast && offer.ai.is_ok() {
        c.method = Method::Ai;
    }
    if picks.strength.is_some() {
        bail!("--strength is for pictures; a video is all --sharp or all --natural");
    }
    if picks.sharp && !offer.sharp_ok {
        bail!("--sharp needs an AI runtime and a video of at most 720p");
    }
    if picks.sharp
        && let Err(why) = &offer.sharp_model
    {
        bail!("{why}");
    }
    if picks.sharp || picks.natural {
        c.sharp = picks.sharp;
    }
    if picks.preclean && picks.method.is_none() && c.method == Method::Fast && offer.ai.is_ok() {
        c.method = Method::Ai;
    }
    c.trim_start = trim_start;
    c.trim_end = trim_end;
    let (width, height) = offer.output_size(&c).context("that resolution is not on offer for this video; see `officina info`")?;
    let output = output.unwrap_or_else(|| options::default_output(&input, width, height, c.container()));
    let target_vmaf = picks.target_vmaf.map(options::TargetVmaf::new).transpose()?;
    let overrides = options::PlanOverrides {
        preclean: picks.preclean,
        target_vmaf,
        ..Default::default()
    };
    let mut plan = offer.plan_with(&c, overrides, output)?;
    tell_missed(&missed);
    if let Some(tv) = plan.target_vmaf {
        let mut last_stage = String::new();
        let search = upscaler::estimate::search_target_vmaf_cq(tools, g, &plan, tv.score, &Cancel::default(), &mut |p| {
            if p.stage != last_stage {
                eprintln!("{}", p.stage);
                last_stage = p.stage;
            }
        })?;
        eprintln!(
            "target VMAF {} ({}): selected CQ {} (measured {:.2})",
            search.target_vmaf,
            search.backend.label(),
            search.cq,
            search.achieved_score
        );
        plan.cq_override = Some(search.cq);
    }
    upscale(config, tools, &plan)
}

fn describe_link(i: &fetch::LinkInfo) {
    println!("{}  ({})", i.title, if i.site.is_empty() { "web page" } else { &i.site });
    if let Some(s) = i.seconds {
        println!("Length:      {}", units::duration(s));
    }
    if let (Some(w), Some(h)) = (i.width, i.height) {
        let fps = i.fps.map_or(String::new(), |f| format!(", {} fps", format!("{f:.3}").trim_end_matches('0').trim_end_matches('.')));
        println!("Best copy:   {w}×{h}{fps}, {}{}", i.video_codec.as_deref().unwrap_or("unknown codec"), i.audio_codec.as_deref().map_or(String::new(), |a| format!(" + {a} audio")));
    }
    if let Some(b) = i.size {
        println!("Download:    about {}", units::bytes(b));
    }
    println!("Download it with `officina download <link>` (or `officina run <link>`) for the upscaling choices.");
}

fn describe_picture(o: &picture::Offer) {
    let m = &o.media;
    let v = &m.video;
    println!("{}", m.path.display());
    println!("  picture, {} × {}, {} {}-bit {}{}, {}", v.width, v.height, v.codec, v.bit_depth, v.pix_fmt, if v.alpha { " with transparency" } else { "" }, units::bytes(m.file_size));
    for n in &o.notes {
        println!("  note: {n}");
    }
    println!("Sizes on offer:");
    for s in &o.sizes {
        let (w, h) = s.of(v.width, v.height);
        let star = if *s == o.recommended.size { "  (recommended)" } else { "" };
        println!("  {} · {w} × {h}{star}", s.label());
    }
    let r = &o.recommended;
    let style = if !o.styles { "" } else if r.sharp { " (Sharp style)" } else { " (Natural style)" };
    let method = if r.method == Method::Ai { format!("{}{style}", r.method.label()) } else { r.method.label().to_string() };
    println!("Recommended: {method}, {}", r.format.label());
    if let Err(why) = &o.ai {
        println!("AI method: {why}");
    }
}

fn run_picture(config: &Config, tools: &Tools, media: &Media, output: Option<PathBuf>, picks: &Picks, preset: Option<&Preset>) -> Result<()> {
    if picks.resolution.is_some()
        || picks.codec.is_some()
        || picks.quality.is_some()
        || picks.container.is_some()
        || picks.smaller
        || picks.smooth
        || picks.preclean
        || picks.target_vmaf.is_some()
    {
        bail!("--resolution, --codec, --quality, --container, --smaller, --smooth, --preclean and --target-vmaf are for videos; pictures take --scale or --long, and --format");
    }
    if let Some(p) = preset
        && p.picture.is_none()
    {
        eprintln!("warning: preset {:?} has no picture settings; using recommended settings", p.name);
    }
    let offer = tools.picture_offer(media)?;
    let mut c = offer.recommended;
    let mut missed = Vec::new();
    if let Some(saved) = preset.and_then(|p| p.picture) {
        c = offer.choices_saved(&saved);
        missed = filter_picture_missed(offer.missed(&saved, &c), picks);
    }
    if let Some(k) = picks.scale {
        c.size = picture::Size::Times(k);
    }
    if let Some(l) = picks.long {
        c.size = picture::Size::Long(l);
    }
    c.method = picks.method.unwrap_or(c.method);
    c.format = picks.format.unwrap_or(c.format);
    c.faces = picks.faces.or(c.faces);
    c.colours = picks.colours.over(c.colours)?;
    c.old_photo |= picks.old_photo;
    if (picks.sharp || picks.strength.is_some()) && !offer.styles {
        bail!("--sharp and --strength need an AI runtime and a picture AI can take");
    }
    if picks.sharp || picks.natural {
        c.sharp = picks.sharp;
    }
    if let Some(strength) = picks.strength {
        (c.method, c.sharp, c.strength) = (Method::Ai, strength > 0, strength);
    }
    if !offer.sizes.contains(&c.size) {
        bail!("that size is not on offer for this picture; see `officina info`");
    }
    let (w, h) = c.size.of(media.video.width, media.video.height);
    let output = output.unwrap_or_else(|| picture::default_output(&media.path, w, h, c.format));
    let plan = offer.plan(&c, output)?;
    tell_missed(&missed);
    upscale_picture(config, tools, &plan)
}

fn upscale_picture(config: &Config, tools: &Tools, plan: &picture::Plan) -> Result<()> {
    let settings = Settings { tools, work_dir: &config.work_dir };
    let how = if let Some(s) = plan.mixed() { &format!("AI, Sharp at {s}%") } else if plan.sharp() { "AI, Sharp" } else if plan.ai() { "AI" } else { "Fast" };
    eprintln!("{} -> {} ({} × {}, {how})", plan.input.display(), plan.output.display(), plan.width, plan.height);
    let mut last = String::new();
    let out = job::run_picture(&settings, plan, &Cancel::default(), &mut |p| {
        let line = match p.fraction {
            Some(f) => format!("{}: {}%", p.stage, (f * 10.0) as i32 * 10),
            None => p.stage.clone(),
        };
        if line != last {
            eprintln!("{line}");
            last = line;
        }
    })?;
    eprintln!("done: {}", out.display());
    Ok(())
}

fn describe(o: &Offer) {
    let m = &o.media;
    let v = &m.video;
    println!("{}", m.path.display());
    println!("  {} × {}, {} fps, {} ({}), {}-bit {}", v.width, v.height, units::fps(v.fps), v.codec, v.profile, v.bit_depth, v.pix_fmt);
    if let Some(d) = m.duration {
        println!("  {} long, {}, {}", units::duration(d), units::bytes(m.file_size), m.container);
    }
    for a in &m.audio {
        println!("  audio: {} {} {}", a.codec, units::channels(a.channels), a.language.as_deref().unwrap_or(""));
    }
    for s in &m.subtitles {
        println!("  subtitles: {} {}", s.codec, s.language.as_deref().unwrap_or(""));
    }
    for n in &o.notes {
        println!("  note: {n}");
    }
    println!("Sizes on offer:");
    for r in &o.resolutions {
        let star = if r.short == o.recommended.resolution { "  (recommended)" } else { "" };
        println!("  {}{star}", r.label());
    }
    let r = &o.recommended;
    let style = if !o.sharp_ok { "" } else if r.sharp { " (Sharp style)" } else { " (Natural style; --sharp for soft video)" };
    let method = if r.method == Method::Ai { format!("{}{style}", r.method.label()) } else { r.method.label().to_string() };
    println!("Recommended: {method}, {}, {} quality, {}", r.codec.label(), r.quality.label(), r.container.ext());
    if let Err(why) = &o.ai {
        println!("AI method: {why}");
    }
    match o.can_smooth() {
        Ok(()) => println!("Smoother motion: --smooth makes it {} fps", units::fps(v.fps * if r.deinterlace { 4.0 } else { 2.0 })),
        Err(why) => println!("Smoother motion: {why}"),
    }
}

/// A downloaded video that is 4K already has nothing to upscale: the original is the result.
fn kept_if_largest(file: &Path, done: Result<()>) -> Result<()> {
    match done {
        Err(e) if options::is_largest_already(&e.to_string()) => {
            eprintln!("{e}, so the original was kept");
            println!("{}", file.display());
            Ok(())
        }
        other => other,
    }
}

/// Downloads `url` into the download folder, printing progress, and returns the file.
fn download(config: &Config, tools: &Tools, url: &str) -> Result<PathBuf> {
    let dir = fetch::download_dir(config);
    let sign_in = fetch::SignIn::parse(&config.sign_in_browser)?;
    let mut last = (String::new(), -1i32);
    let file = fetch::download(tools, url, &dir, sign_in.as_ref(), &Cancel::default(), &mut |p| {
        let pct = p.fraction.map_or(-1, |f| (f * 100.0) as i32);
        let what = p.stage.split(" · ").next().unwrap_or("").to_string();
        if what != last.0 || pct / 10 != last.1 / 10 {
            let eta = p.eta.map(|e| format!(", {} left", units::duration(e.as_secs_f64()))).unwrap_or_default();
            let pct_text = if pct >= 0 { format!(": {pct}%") } else { String::new() };
            eprintln!("{}{pct_text}{eta}", p.stage);
            last = (what, pct);
        }
    })?;
    eprintln!("downloaded: {}", file.display());
    Ok(file)
}

fn upscale(config: &Config, tools: &Tools, plan: &options::Plan) -> Result<()> {
    if plan.choices.method == Method::Ai
        && let Some(text) = upscaler::vram::crowd().and_then(|c| c.warning(upscaler::vram::video_needs_mb(plan.sharp())))
    {
        eprintln!("{text}");
    }
    let settings = Settings { tools, work_dir: &config.work_dir };
    eprintln!("{} -> {} ({} × {}, {})", plan.input.display(), plan.output.display(), plan.width, plan.height, plan.encoder_name());
    let mut last = -1i32;
    let out = job::run(&settings, plan, &Cancel::default(), &mut |p| {
        if p.stage == upscaler::vram::WAITING {
            eprintln!("{}", p.stage);
            return;
        }
        let pct = p.fraction.map_or(0, |f| (f * 100.0) as i32);
        if pct / 5 != last / 5 {
            last = pct;
            let fps = p.fps.map(|f| format!(", {f:.0} fps")).unwrap_or_default();
            let eta = p.eta.map(|e| format!(", {} left", units::duration(e.as_secs_f64()))).unwrap_or_default();
            eprintln!("{}: {pct}%{fps}{eta}", p.stage);
        }
    })?;
    eprintln!("done: {}", out.display());
    Ok(())
}

fn already_done(input: &Path, dir: &Path) -> bool {
    let Some(stem) = input.file_stem().map(|s| s.to_string_lossy().into_owned()) else { return false };
    let prefix = format!("{stem}{UPSCALED_MARK}");
    std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.starts_with(&prefix) && !name.contains(".partial.")
    })
}

fn watch_loop(config: &Config, input: &Path, output: &Path, preset: Option<&Preset>) -> Result<()> {
    let tools = Tools::find(config)?;
    let g = gpu::detect(&tools);
    let w = &config.watch;
    let mut watcher = watch::Watcher::default();
    eprintln!("watching {} -> {} (Ctrl+C to stop)", input.display(), output.display());
    loop {
        let ready = watcher.settled(input, &w.extensions).unwrap_or_else(|e| {
            eprintln!("warning: {e:#}");
            Vec::new()
        });
        for file in ready.into_iter().filter(|f| !already_done(f, output)) {
            let result = (|| -> Result<()> {
                let media = Media::probe(&tools, &file)?;
                if media.is_image() {
                    let offer = tools.picture_offer(&media)?;
                    let usual = picture::Saved { method: Some(w.method), ..Default::default() };
                    let c = offer.choices_saved(&preset.and_then(|p| p.picture).unwrap_or(usual));
                    let (pw, ph) = c.size.of(media.video.width, media.video.height);
                    let name = picture::default_output(&file, pw, ph, c.format);
                    let target = output.join(name.file_name().context("output name")?);
                    return upscale_picture(config, &tools, &offer.plan(&c, target)?);
                }
                // The configured size and codec when this file allows them, else the recommendation.
                let preferred = Preferred { resolution: Some(w.resolution), codec: Some(w.codec), quality: Some(w.quality), container: Some(w.container), smaller: None };
                let saved = preset.and_then(|p| p.video).unwrap_or(Saved { method: Some(w.method), ..preferred.into() });
                let (comfy_root, comfy_models) = effective_comfy(config);
                let smoother = if saved.smooth { smooth::find_preferred(&tools, &comfy_root, &comfy_models) } else { Err(String::new()) };
                let offer = tools.video_offer(&media, &g, smoother)?;
                let c = offer.choices_saved(&saved);
                let res = offer.resolution(c.resolution).context("no size on offer")?.clone();
                let name = options::default_output(&file, res.width, res.height, c.container());
                let target = output.join(name.file_name().context("output name")?);
                upscale(config, &tools, &offer.plan(&c, target)?)
            })();
            if let Err(e) = result {
                eprintln!("error: {}: {e:#}; not retried unless the file changes", file.display());
                watcher.mark_failed(&file);
            }
        }
        watch::sleep(w.poll_seconds);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faces_flag_is_not_greedy_and_validates_range() {
        let parsed = Cli::try_parse_from(["upscaler", "run", "--faces", "input.mp4"]).expect("--faces before positional input");
        match parsed.command {
            Cmd::Run { input, picks, .. } => {
                assert_eq!(input, PathBuf::from("input.mp4"));
                assert_eq!(picks.faces, Some(0.65));
            }
            _ => panic!("expected Run"),
        }

        let explicit = Cli::try_parse_from(["upscaler", "run", "--faces=0.8", "input.mp4"]).expect("--faces=0.8");
        match explicit.command {
            Cmd::Run { input, picks, .. } => {
                assert_eq!(input, PathBuf::from("input.mp4"));
                assert_eq!(picks.faces, Some(0.8));
            }
            _ => panic!("expected Run"),
        }

        assert!(Cli::try_parse_from(["upscaler", "run", "--faces=0.0", "input.mp4"]).is_err());
        assert!(Cli::try_parse_from(["upscaler", "run", "--faces=1.5", "input.mp4"]).is_err());
        assert!(Cli::try_parse_from(["upscaler", "run", "--faces=NaN", "input.mp4"]).is_err());
    }

    #[test]
    fn tell_missed_filters_cli_overridden_fields() {
        let parsed = Cli::try_parse_from(["upscaler", "run", "clip.mp4", "--resolution", "2160", "--brightness", "10", "--natural"]).unwrap();
        let Cmd::Run { picks, .. } = parsed.command else { panic!("expected Run") };
        let missed = filter_video_missed(vec!["the size", "the Sharp style", "the colours", "smoother motion"], &picks);
        assert_eq!(missed, vec!["smoother motion"]);

        let parsed = Cli::try_parse_from(["upscaler", "run", "photo.jpg", "--scale", "2", "--strength", "0"]).unwrap();
        let Cmd::Run { picks, .. } = parsed.command else { panic!("expected Run") };
        let missed = filter_picture_missed(vec!["the size", "the Sharp style", "restored faces"], &picks);
        assert_eq!(missed, vec!["restored faces"]);
    }

    #[test]
    fn parses_setup_ai_and_update_subcommands() {
        let setup = Cli::try_parse_from(["officina", "setup-ai", "--models-only"]).unwrap();
        assert!(matches!(setup.command, Cmd::SetupAi { models_only: true }));
        let setup_full = Cli::try_parse_from(["officina", "setup-ai"]).unwrap();
        assert!(matches!(setup_full.command, Cmd::SetupAi { models_only: false }));

        let upd = Cli::try_parse_from([
            "officina",
            "update",
            "--manifest",
            "manifest.json",
            "--public-key",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--check-only",
        ])
        .unwrap();
        match upd.command {
            Cmd::Update { manifest, public_key, check_only, sign_manifest, new_key } => {
                assert_eq!(manifest.as_deref(), Some("manifest.json"));
                assert_eq!(public_key.as_deref(), Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"));
                assert!(check_only);
                assert!(sign_manifest.is_none() && new_key.is_none());
            }
            _ => panic!("expected Update"),
        }

        let run_v1 = Cli::try_parse_from(["officina", "run", "clip.mp4", "--preclean", "--target-vmaf", "95"]).unwrap();
        match run_v1.command {
            Cmd::Run { input, picks, .. } => {
                assert_eq!(input, PathBuf::from("clip.mp4"));
                assert!(picks.preclean);
                assert_eq!(picks.target_vmaf, Some(95));
            }
            _ => panic!("expected Run"),
        }
        assert!(Cli::try_parse_from(["officina", "run", "clip.mp4", "--target-vmaf", "79"]).is_err());
        assert!(Cli::try_parse_from(["officina", "run", "clip.mp4", "--target-vmaf", "100"]).is_err());
    }
}
