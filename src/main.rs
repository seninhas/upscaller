//! `upscaler`: the command-line front end, for scripts and unattended folders. The window app
//! (`upscaler-gui`) is the main way in; both use the same engine (`src/lib.rs`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use upscaler::config::Config;
use upscaler::job::{self, Cancel, Settings};
use upscaler::media::Media;
use upscaler::options::{self, Codec, Container, Method, Offer, Preferred, Quality, UPSCALED_MARK};
use upscaler::picture;
use upscaler::prefs::Prefs;
use upscaler::queue::{IngestMode, Queue};
use upscaler::tools::Tools;
use upscaler::{animate, edit, fetch, gpu, server, share, smooth, units, video_edit, watch};

#[derive(Parser)]
#[command(version, about = "GPU video and picture upscaling for the RTX 5070 Ti (FFmpeg + NVENC, AI models in ONNX Runtime)")]
struct Cli {
    /// Settings file (default: UPSCALER_CONFIG, then upscaler.toml next to the app or here).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct Picks {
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
        /// Expand a playlist link (up to 50 videos) instead of downloading just one video.
        #[arg(long)]
        playlist: bool,
        #[command(flatten)]
        picks: Picks,
    },
    /// Download a video or picture from a web link into the download folder: direct links to
    /// video files, streams and pictures with FFmpeg, web pages (YouTube, Vimeo, ...) with yt-dlp.
    Download {
        url: String,
        /// Expand a playlist link (up to 50 videos) instead of downloading just one video.
        #[arg(long)]
        playlist: bool,
    },
    /// Update yt-dlp to its latest release; sites change often, and an old yt-dlp stops working.
    UpdateYtdlp,
    /// Make a small copy of a video or picture for a phone, or under a size limit, e.g.
    /// `upscaler copy movie.mkv --for 25mb`. Saves "name (under 25 MB).mp4".
    Copy {
        input: PathBuf,
        /// phone: plays anywhere, up to 1080p. 25mb, 10mb: fits under that size.
        #[arg(long = "for", value_enum, default_value_t = share::Preset::Phone)]
        preset: share::Preset,
    },
    /// Edit a picture by text prompt with Qwen-Image-2.1 in your ComfyUI, e.g.
    /// `upscaler edit photo.jpg "make the sky stormy"`. Saves "name (edited).png".
    Edit {
        input: PathBuf,
        /// What to change, in plain words.
        prompt: String,
        /// Output file (default: "name (edited).png" next to the input).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Fast (8 steps, a few seconds) or best (40 steps, about 40 s).
        #[arg(long, value_enum, default_value_t = edit::Quality::Fast)]
        quality: edit::Quality,
        /// The size the edit is made at: about this many pixels square (1024, 1536 or 2048).
        #[arg(long, default_value_t = 1024)]
        size: u32,
        /// Another seed gives another take on the same edit.
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// A LoRA from ComfyUI's loras folder, by file name (see `upscaler loras`).
        #[arg(long)]
        lora: Option<String>,
        /// How strongly the LoRA applies: 1 as trained, 0 to 2.
        #[arg(long, default_value_t = 1.0)]
        lora_strength: f32,
        /// Optional grayscale mask image (white = edited area, black = keep original pixels).
        #[arg(long, value_name = "FILE")]
        mask: Option<PathBuf>,
        /// Picture of your own: fill in this area (a date stamp, a scratch) from what is around
        /// it, as x,y,width,height in pixels. The prompt may then be empty ("").
        #[arg(long, value_name = "X,Y,W,H", conflicts_with = "mask")]
        area: Option<options::Area>,
    },
    /// Convert a picture into a video clip with Wan 2.2 in your ComfyUI, e.g.
    /// `upscaler animate photo.jpg "slow camera push-in, wind blowing hair"`.
    Animate {
        input: PathBuf,
        /// Motion / scene prompt, passed verbatim to ComfyUI.
        prompt: String,
        /// Optional negative prompt.
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        /// Output MP4 file (default: "name (animated).mp4" next to the input).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Clip length in seconds: 2, 3, or 5.
        #[arg(long, value_enum, default_value_t = animate::Length::S3)]
        duration: animate::Length,
        /// Generation short side: 480 or 720 (upscale to 4K afterwards).
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        /// Fast (4-step Lightning/Rapid if installed) or best (full steps).
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        /// Another seed gives another take on the same motion prompt.
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// Optional end-frame picture for start-to-end transitions (14B backends).
        #[arg(long, value_name = "FILE")]
        end_frame: Option<PathBuf>,
        /// Optional LoRA from ComfyUI's loras folder.
        #[arg(long)]
        lora: Option<String>,
        /// How strongly the LoRA applies (0 to 2).
        #[arg(long, default_value_t = 1.0)]
        lora_strength: f32,
    },
    /// Edit a short video clip (1–5 s) by text prompt with Wan 2.2 Fun VACE or Lucy Edit in ComfyUI.
    EditVideo {
        input: PathBuf,
        /// What to change in the video, passed verbatim to ComfyUI.
        prompt: String,
        /// Optional negative prompt.
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        /// Output MP4 file (default: "name (edited).mp4" or "name (spliced).mp4").
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Start timestamp in the source video (SS, MM:SS, or HH:MM:SS; default 0).
        #[arg(long, default_value = "0")]
        start: String,
        /// Length of clip to edit in seconds (1 to 5; default 3).
        #[arg(long, default_value_t = 3.0)]
        duration: f64,
        /// Generation short side: 480 or 720 (upscale to 4K afterwards).
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        /// Fast (4-step LightX2V if installed) or best (full steps).
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        /// VACE control strength (0.2 to 1.0): higher preserves source motion/structure more strictly.
        #[arg(long, default_value_t = 1.0)]
        strength: f32,
        /// Optional reference image for VACE subject/outfit/style anchoring.
        #[arg(long, value_name = "FILE")]
        ref_image: Option<PathBuf>,
        /// Optional static grayscale mask image (white = edit, black = preserve original).
        #[arg(long, value_name = "FILE")]
        mask: Option<PathBuf>,
        /// Optional LoRA from ComfyUI's loras folder.
        #[arg(long)]
        lora: Option<String>,
        /// How strongly the LoRA applies (0 to 2).
        #[arg(long, default_value_t = 1.0)]
        lora_strength: f32,
        /// Another seed gives another take on the edit.
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// Splice the edited 1–5 s segment back into the full original video instead of saving just the clip.
        #[arg(long)]
        splice: bool,
    },
    /// List the LoRAs in ComfyUI's loras folder, and whether each fits Qwen-Image-2.1.
    Loras,
    /// Upscale every video and picture that settles in a folder, until stopped (settings from
    /// [watch]; pictures get the recommended size and keep their format).
    Watch {
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Write upscaler.toml with every setting at its default.
    InitConfig {
        #[arg(default_value = "upscaler.toml")]
        path: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Run the low-energy Wi-Fi LAN companion server for the Android companion app.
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
        /// Register the windowless background daemon (`upscaler-daemon.exe`) to start on Windows login.
        #[arg(long)]
        install_startup: bool,
        /// Remove the Windows login startup entry for the background daemon.
        #[arg(long)]
        uninstall_startup: bool,
    },
}

fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG").unwrap_or_else(|_| "warn".into());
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
                    println!("removed Upscaler Companion from Windows Startup");
                } else {
                    println!("Upscaler Companion was not registered in Windows Startup");
                }
                return Ok(());
            }
            if install_startup {
                let exe = std::env::current_exe()?.with_file_name(if cfg!(windows) { "upscaler-daemon.exe" } else { "upscaler-daemon" });
                let link = server::install_startup(&exe)?;
                println!("registered {} in Windows Startup ({})", exe.display(), link.display());
                return Ok(());
            }
            let token = if rotate_token { server::rotate_token()? } else { server::resolve_token(&config.companion)? };
            let bind = bind.unwrap_or_else(|| config.companion.bind.clone());
            let port = port.unwrap_or(config.companion.port);
            let mode = mode.unwrap_or(config.companion.default_mode);
            let lan_ip = server::local_lan_ip();
            let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "Upscaler PC".into());
            let uri = server::pairing_uri(&host, &lan_ip, port, &token);
            println!("Upscaler Companion Server");
            println!("  LAN URL:   http://{lan_ip}:{port}");
            println!("  Mode:      {}", mode.as_str());
            println!("  Pair URI:  {uri}\n");
            if let Ok(qr) = server::qr_terminal(&uri) {
                println!("{qr}");
            }
            if pair_only {
                return Ok(());
            }
            let tools = Tools::find(&config)?;
            fetch::SignIn::parse(&config.sign_in_browser)?;
            let queue = Queue::new(config.clone(), tools, None, Prefs::load);
            let _srv = server::start(std::sync::Arc::new(queue.clone()), &bind, port, token, mode, config.companion.max_upload_bytes, config.companion.advertise_mdns)?;
            if let Some(path) = Queue::store_path()
                    && let Err(e) = queue.keep_in(&path)
            {
                    eprintln!("the queue won't be remembered: {e:#}");
            }
            let _chores = upscaler::chores::start(std::sync::Arc::new(queue.clone()), Prefs::load);
            println!("Listening on http://{bind}:{port} (Ctrl+C to stop)...");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        Cmd::Check => {
            let tools = Tools::find(&config)?;
            println!("FFmpeg:      {}", tools.ffmpeg_version());
            println!("Real-ESRGAN: {}", tools.realesrgan.as_ref().map_or("not installed".into(), |p| p.display().to_string()));
            println!("TensorRT:    {}", tools.tensorrt_rtx.as_ref().map_or("not found (the AI method uses DirectML)".into(), |p| p.display().to_string()));
            println!("AI method:   {}", tools.ai.map_or("unavailable".into(), |a| a.label()));
            println!(
                "yt-dlp:      {}",
                fetch::ytdlp_version(&tools).map_or_else(|| "not installed (only direct links to video files can be downloaded)".to_string(), |v| format!("{v}, Deno {}", if tools.deno.is_some() { "found" } else { "not found (needed for YouTube)" }))
            );
            let comfy = edit::Comfy::find(&config.comfyui, &config.comfyui_models);
            println!("AI editing:  {}", comfy.as_ref().map_or_else(|e| format!("unavailable ({e:#})"), edit::Comfy::describe));
            println!("AI video:    {}", comfy.as_ref().map_or_else(|e| format!("unavailable ({e:#})"), edit::Comfy::describe_wan));
            println!("AI vid edit: {}", comfy.as_ref().map_or_else(|e| format!("unavailable ({e:#})"), edit::Comfy::describe_v2v));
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
                describe_picture(&picture::Offer::new(&media, tools.ai)?.with_sharp_model(tools.x4plus.is_some()));
                return Ok(());
            }
            let offer = Offer::new(&media, &gpu::detect(&tools), tools.ai)?
                .with_sharp_model(tools.x4plus.is_some())
                .with_span2x_model(tools.span2x.is_some())
                .with_smoother(smooth::find(&config.comfyui, &config.comfyui_models));
            describe(&offer);
            Ok(())
        }
        Cmd::Download { url, playlist } => {
            let tools = Tools::find(&config)?;
            if playlist {
                let sign_in = fetch::SignIn::parse(&config.sign_in_browser)?;
                let urls = fetch::expand_playlist(&tools, &url, sign_in.as_ref(), fetch::MAX_PLAYLIST_ENTRIES)?;
                if urls.is_empty() {
                    bail!("no videos were found in that playlist");
                }
                eprintln!("playlist: {} video(s)", urls.len());
                let mut failures = 0usize;
                for (i, entry_url) in urls.iter().enumerate() {
                    eprintln!("[{}/{}] {entry_url}", i + 1, urls.len());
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
        Cmd::Edit { input, prompt, output, quality, size, seed, lora, lora_strength, mask, area } => {
            if !edit::SIZES.contains(&size) {
                bail!("--size must be one of {:?}", edit::SIZES);
            }
            if !edit::LORA_STRENGTH.contains(&lora_strength) {
                bail!("--lora-strength must be from {} to {}", edit::LORA_STRENGTH.start(), edit::LORA_STRENGTH.end());
            }
            let tools = Tools::find(&config)?;
            let comfy = edit::Comfy::find(&config.comfyui, &config.comfyui_models)?;
            let lora = match lora {
                Some(wanted) => {
                    let all = comfy.loras();
                    let found = all.iter().find(|f| f.name.eq_ignore_ascii_case(&wanted) || f.label().eq_ignore_ascii_case(&wanted));
                    let Some(found) = found else {
                        bail!("no LoRA called {wanted} in {}; `upscaler loras` lists them", comfy.models.join("loras").display());
                    };
                    if !found.fit.usable() {
                        bail!("{}: {}", found.name, found.fit.note().unwrap_or_default());
                    }
                    Some(edit::Lora { name: found.name.clone(), strength: lora_strength })
                }
                None => None,
            };
            let output = output.unwrap_or_else(|| edit::default_output(&input, Path::exists));
            let with = lora.as_ref().map(|l| format!(", LoRA {} at {}", l.name, l.strength)).unwrap_or_default();
            let with_mask = mask.as_ref().map(|m| format!(", mask {}", m.display())).unwrap_or_default();
            let choices = edit::Choices { prompt, quality, side: size, seed, lora, mask, area, refs: Vec::new() };
            eprintln!("{} -> {} ({}{with}{with_mask})", input.display(), output.display(), quality.label());
            let mut last = String::new();
            let made = edit::run(&tools, &comfy, &job::scratch_dir(&config.work_dir), &input, &choices, &Cancel::default(), &mut |p| {
                if p.stage != last {
                    eprintln!("{}", p.stage);
                    last = p.stage;
                }
            });
            let saved = made.and_then(|m| {
                if let Some(w) = &m.warning {
                    eprintln!("warning: {w}");
                }
                edit::save(&m.path, &output)
            });
            edit::stop_server();
            saved?;
            eprintln!("done: {}", output.display());
            Ok(())
        }
        Cmd::Animate { input, prompt, negative, output, duration, size, quality, seed, end_frame, lora, lora_strength } => {
            if !edit::LORA_STRENGTH.contains(&lora_strength) {
                bail!("--lora-strength must be from {} to {}", edit::LORA_STRENGTH.start(), edit::LORA_STRENGTH.end());
            }
            let tools = Tools::find(&config)?;
            let comfy = edit::Comfy::find(&config.comfyui, &config.comfyui_models)?;
            let inv = comfy.wan_inventory();
            let Some(backend) = inv.backends.first() else {
                bail!("Wan 2.2 I2V models missing in {}: {}", comfy.models.display(), inv.missing.join("; "));
            };
            let lora = match lora {
                Some(wanted) => {
                    let all = comfy.wan_loras(backend);
                    let found = all.iter().find(|f| f.name.eq_ignore_ascii_case(&wanted) || f.label().eq_ignore_ascii_case(&wanted));
                    let Some(found) = found else {
                        bail!("no LoRA called {wanted} in {}", comfy.models.join("loras").display());
                    };
                    Some(edit::Lora { name: found.name.clone(), strength: lora_strength })
                }
                None => None,
            };
            let output = output.unwrap_or_else(|| animate::default_output(&input, Path::exists));
            let choices = animate::Choices {
                prompt,
                negative_prompt: negative,
                length: duration,
                resolution: size,
                quality,
                seed,
                end_frame,
                lora,
                backend_id: Some(backend.id().to_string()),
            };
            eprintln!("{} -> {} ({}, {}, {}, {})", input.display(), output.display(), backend.label(), duration.label(), size.label(), quality.label());
            let mut last = String::new();
            let made = animate::run(&tools, &comfy, &job::scratch_dir(&config.work_dir), &input, &choices, &Cancel::default(), &mut |p| {
                if p.stage != last {
                    eprintln!("{}", p.stage);
                    last = p.stage;
                }
            });
            let saved = made.and_then(|m| {
                if let Some(w) = &m.warning {
                    eprintln!("warning: {w}");
                }
                animate::save(&m.path, &output)
            });
            edit::stop_server();
            saved?;
            eprintln!("done: {}", output.display());
            Ok(())
        }
        Cmd::EditVideo { input, prompt, negative, output, start, duration, size, quality, strength, ref_image, mask, lora, lora_strength, seed, splice } => {
            if !edit::LORA_STRENGTH.contains(&lora_strength) {
                bail!("--lora-strength must be from {} to {}", edit::LORA_STRENGTH.start(), edit::LORA_STRENGTH.end());
            }
            let start_s = units::parse_timestamp(&start).map_err(|e| anyhow::anyhow!("invalid --start {start}: {e}"))?;
            let tools = Tools::find(&config)?;
            let comfy = edit::Comfy::find(&config.comfyui, &config.comfyui_models)?;
            let inv = comfy.v2v_inventory();
            let Some(backend) = inv.backends.first() else {
                bail!("AI video editing models missing in {}: {}", comfy.models.display(), inv.missing.join("; "));
            };
            let lora = match lora {
                Some(wanted) => {
                    let all = comfy.v2v_loras(backend);
                    let found = all.iter().find(|f| f.name.eq_ignore_ascii_case(&wanted) || f.label().eq_ignore_ascii_case(&wanted));
                    let Some(found) = found else {
                        bail!("no LoRA called {wanted} in {}", comfy.models.join("loras").display());
                    };
                    Some(edit::Lora { name: found.name.clone(), strength: lora_strength })
                }
                None => None,
            };
            let output = output.unwrap_or_else(|| {
                if splice { video_edit::default_spliced_output(&input, Path::exists) } else { video_edit::default_output(&input, Path::exists) }
            });
            let choices = video_edit::Choices {
                prompt,
                negative_prompt: negative,
                start: start_s,
                duration,
                resolution: size,
                quality,
                strength,
                ref_image,
                mask,
                lora,
                seed,
                backend_id: Some(backend.id().to_string()),
            };
            eprintln!("{} -> {} ({}, {}, {}, str={:.2})", input.display(), output.display(), backend.label(), size.label(), quality.label(), strength);
            let mut last = String::new();
            let made = video_edit::run(&tools, &comfy, &job::scratch_dir(&config.work_dir), &input, &choices, &Cancel::default(), &mut |p| {
                if p.stage != last {
                    eprintln!("{}", p.stage);
                    last = p.stage;
                }
            });
            let saved = made.and_then(|m| {
                if let Some(w) = &m.warning {
                    eprintln!("warning: {w}");
                }
                if splice {
                    eprintln!("Splicing edited segment back into original video...");
                    let r = video_edit::splice(&tools, &input, &m.path, m.start, m.duration, &output);
                    let _ = std::fs::remove_file(&m.path);
                    r
                } else {
                    video_edit::save(&m.path, &output)
                }
            });
            edit::stop_server();
            saved?;
            eprintln!("done: {}", output.display());
            Ok(())
        }
        Cmd::Loras => {
            let comfy = edit::Comfy::find(&config.comfyui, &config.comfyui_models)?;
            let all = comfy.loras();
            if all.is_empty() {
                println!("no LoRAs in {}", comfy.models.join("loras").display());
            }
            for f in all {
                let how = match f.fit.note() {
                    None => "fits".to_string(),
                    Some(_) if f.fit.usable() => format!("{} of {} layers fit", f.fit.fits, f.fit.layers),
                    Some(_) => "made for another model".to_string(),
                };
                println!("{}  ({how})", f.name);
            }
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
        Cmd::Run { input, output, start, end, playlist, picks } => {
            let trim_start = start.as_deref().map(units::parse_timestamp).transpose().context("invalid --start time")?;
            let trim_end = end.as_deref().map(units::parse_timestamp).transpose().context("invalid --end time")?;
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
                    bail!("no videos were found in that playlist");
                }
                eprintln!("playlist: {} video(s)", urls.len());
                let g = gpu::detect(&tools);
                let mut failures = 0usize;
                for (i, entry_url) in urls.iter().enumerate() {
                    eprintln!("[{}/{}] {entry_url}", i + 1, urls.len());
                    let step = download(&config, &tools, entry_url)
                        .and_then(|file| kept_if_largest(&file, run_one_file(&config, &tools, &g, file.clone(), None, trim_start, trim_end, &picks)));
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
            let done = run_one_file(&config, &tools, &g, input.clone(), output, trim_start, trim_end, &picks);
            if fetch::is_link(&raw) { kept_if_largest(&input, done) } else { done }
        }
        Cmd::Watch { input, output } => {
            let input = input.unwrap_or_else(|| config.watch.input.clone());
            let output = output.unwrap_or_else(|| config.watch.output.clone());
            if input.as_os_str().is_empty() || output.as_os_str().is_empty() {
                bail!("watch needs an input and an output folder (--input/--output or [watch] in upscaler.toml)");
            }
            std::fs::create_dir_all(&output).with_context(|| format!("creating {}", output.display()))?;
            if input.canonicalize().ok() == output.canonicalize().ok() {
                bail!("the watched folder and the output folder must differ");
            }
            watch_loop(&config, &input, &output)
        }
    }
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
) -> Result<()> {
    let media = Media::probe(tools, &input)?;
    if media.is_image() {
        if trim_start.is_some() || trim_end.is_some() {
            bail!("--start and --end are for videos; this is a picture");
        }
        if picks.clean.is_some() {
            bail!("--clean is for videos; for a picture use `upscaler edit --area`");
        }
        return run_picture(config, tools, &media, output, picks);
    }
    if picks.scale.is_some() || picks.long.is_some() || picks.format.is_some() {
        bail!("--scale, --long and --format are for pictures; this is a video");
    }
    let offer = Offer::new(&media, g, tools.ai)?
        .with_sharp_model(tools.x4plus.is_some())
        .with_span2x_model(tools.span2x.is_some())
        .with_smoother(if picks.smooth { smooth::find(&config.comfyui, &config.comfyui_models) } else { Err(String::new()) });
    let mut c = offer.recommended;
    c.resolution = picks.resolution.unwrap_or(c.resolution);
    c.method = picks.method.unwrap_or(c.method);
    c.codec = picks.codec.unwrap_or(c.codec);
    c.quality = picks.quality.unwrap_or(c.quality);
    c.container = picks.container.unwrap_or(c.container);
    if picks.smaller && (!offer.smaller_ok || c.codec != options::Codec::Av1) {
        bail!("--smaller needs AV1 on an RTX 50 series card (av1_nvenc with -tune uhq)");
    }
    c.smaller = picks.smaller;
    c.clean = picks.clean;
    c.smooth = picks.smooth;
    if picks.sharp && !offer.sharp_ok {
        bail!("--sharp needs the built-in AI engine (SPAN, not ai_engine = \"realesrgan\") and a video of at most 720p");
    }
    if picks.sharp
        && let Err(why) = &offer.sharp_model
    {
        bail!("{why}");
    }
    if picks.sharp || picks.natural {
        c.sharp = picks.sharp;
    }
    c.trim_start = trim_start;
    c.trim_end = trim_end;
    let res = offer.resolution(c.resolution).context("that resolution is not on offer for this video; see `upscaler info`")?;
    let output = output.unwrap_or_else(|| options::default_output(&input, res.width, res.height, c.container));
    let plan = offer.plan(&c, output, &config.realesrgan_model)?;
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
    println!("Download it with `upscaler download <link>` (or `upscaler run <link>`) for the upscaling choices.");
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

fn run_picture(config: &Config, tools: &Tools, media: &Media, output: Option<PathBuf>, picks: &Picks) -> Result<()> {
    if picks.resolution.is_some() || picks.codec.is_some() || picks.quality.is_some() || picks.container.is_some() || picks.smaller || picks.smooth {
        bail!("--resolution, --codec, --quality, --container, --smaller and --smooth are for videos; pictures take --scale or --long, and --format");
    }
    let offer = picture::Offer::new(media, tools.ai)?.with_sharp_model(tools.x4plus.is_some());
    let mut c = offer.recommended;
    if let Some(k) = picks.scale {
        c.size = picture::Size::Times(k);
    }
    if let Some(l) = picks.long {
        c.size = picture::Size::Long(l);
    }
    c.method = picks.method.unwrap_or(c.method);
    c.format = picks.format.unwrap_or(c.format);
    if picks.sharp && !offer.styles {
        bail!("--sharp needs the built-in AI engine (not ai_engine = \"realesrgan\") and a picture AI can take");
    }
    if picks.sharp || picks.natural {
        c.sharp = picks.sharp;
    }
    if !offer.sizes.contains(&c.size) {
        bail!("that size is not on offer for this picture; see `upscaler info`");
    }
    let (w, h) = c.size.of(media.video.width, media.video.height);
    let output = output.unwrap_or_else(|| picture::default_output(&media.path, w, h, c.format));
    upscale_picture(config, tools, &offer.plan(&c, output)?)
}

fn upscale_picture(config: &Config, tools: &Tools, plan: &picture::Plan) -> Result<()> {
    let settings = Settings { tools, realesrgan_model: &config.realesrgan_model, work_dir: &config.work_dir };
    let how = if plan.sharp() { "AI, Sharp" } else if plan.ai() { "AI" } else { "Fast" };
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
    let settings = Settings { tools, realesrgan_model: &config.realesrgan_model, work_dir: &config.work_dir };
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

fn watch_loop(config: &Config, input: &Path, output: &Path) -> Result<()> {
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
                    let offer = picture::Offer::new(&media, tools.ai)?.with_sharp_model(tools.x4plus.is_some());
                    let mut c = offer.recommended;
                    if offer.ai.is_ok() {
                        c.method = w.method;
                    }
                    let (pw, ph) = c.size.of(media.video.width, media.video.height);
                    let name = picture::default_output(&file, pw, ph, c.format);
                    let target = output.join(name.file_name().context("output name")?);
                    return upscale_picture(config, &tools, &offer.plan(&c, target)?);
                }
                let offer = Offer::new(&media, &g, tools.ai)?
                    .with_sharp_model(tools.x4plus.is_some())
                    .with_span2x_model(tools.span2x.is_some());
                // The configured size and codec when this file allows them, else the recommendation.
                let preferred = Preferred { resolution: Some(w.resolution), codec: Some(w.codec), quality: Some(w.quality), container: Some(w.container), smaller: None };
                let mut c = offer.choices_for(&preferred);
                c.method = w.method;
                let res = offer.resolution(c.resolution).context("no size on offer")?.clone();
                let name = options::default_output(&file, res.width, res.height, c.container);
                let target = output.join(name.file_name().context("output name")?);
                upscale(config, &tools, &offer.plan(&c, target, &config.realesrgan_model)?)
            })();
            if let Err(e) = result {
                eprintln!("error: {}: {e:#}; not retried unless the file changes", file.display());
                watcher.mark_failed(&file);
            }
        }
        watch::sleep(w.poll_seconds);
    }
}
