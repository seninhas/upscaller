//! `cubiculum-cli`: Cubiculum without its window, for scripts. The same engine, rules and
//! gallery as the window: what is made here shows up there.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use upscaler::comfy::{Comfy, Lora, LoraFile};
use upscaler::config::Config;
use upscaler::fetch;
use upscaler::ingest::{self, IngestSource};
use upscaler::job::{self, Cancel};
use upscaler::models::{self, ModelStatus, Slot};
use upscaler::rewrite::Tier as RewriteTier;
use upscaler::studio::film::{Fit, Start};
use upscaler::studio::finish::{Finish, FinishScale};
use upscaler::studio::storyboard::{self, Shot, StoryboardChoices};
use upscaler::studio::{self, Request, Studio, Task, gallery::Gallery, settings::Settings};
use upscaler::tools::Tools;
use upscaler::{animate, create, edit, options, units, video_edit};

#[derive(Parser)]
#[command(name = "cubiculum-cli", version, about = "Create and edit pictures and short clips with the models in your own ComfyUI")]
struct Cli {
    /// Officina's settings file, for where FFmpeg and ComfyUI are (default: OFFICINA_CONFIG /
    /// UPSCALER_CONFIG, then officina.toml / upscaler.toml next to the app or here).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct Common {
    /// Also copy the result here. It is always in the gallery and in Pictures\Cubiculum.
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Another seed gives another take.
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// How many takes to make, each with the next seed.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=8))]
    takes: u8,
    /// A LoRA from ComfyUI's loras folder, by file name (see `cubiculum-cli loras`).
    #[arg(long)]
    lora: Option<String>,
    /// How strongly the LoRA applies: 1 as trained, 0 to 2.
    #[arg(long, default_value_t = 1.0)]
    lora_strength: f32,
    /// Optional post-generation AI upscale pass: off, hd (2x / 1080p), or 4k.
    #[arg(long, default_value = "off", value_name = "SCALE")]
    finish: String,
    /// Double clip frame rate with ComfyUI RIFE before upscaling.
    #[arg(long)]
    smooth: bool,
    /// Restore faces using ONNX face restoration (use `--faces` or `--faces=0.65`, strength 0.1..=1.0).
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "0.65", value_name = "STRENGTH")]
    faces: Option<f32>,
    /// Override the active model id from the contextual registry (see `cubiculum-cli models list`).
    #[arg(long, value_name = "ID")]
    model: Option<String>,
}

fn parse_finish(scale_str: &str, is_clip: bool, smooth: bool, faces: Option<f32>) -> Result<Finish> {
    let scale = FinishScale::parse(scale_str)
        .with_context(|| format!("invalid --finish {scale_str:?} (expected off, hd, or 4k)"))?;
    if let Some(strength) = faces
        && (!strength.is_finite() || !(0.1..=1.0).contains(&strength))
    {
        bail!("--faces strength must be between 0.1 and 1.0");
    }
    Ok(Finish { scale, smooth: is_clip && smooth, faces })
}

impl Common {
    fn finish(&self, is_clip: bool) -> Result<Finish> {
        parse_finish(&self.finish, is_clip, self.smooth, self.faces)
    }
}

fn abs(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// Resolves a local file path (normalizing HEIC, JXR HDR, or HDR video as needed) or an `http(s)://`
/// web URL through the universal ingest pipeline.
fn resolve_input(tools: &Tools, raw: &str, cancel: &Cancel) -> Result<PathBuf> {
    let source = if fetch::is_link(raw) {
        IngestSource::Url(raw.trim().to_string())
    } else {
        IngestSource::File(abs(PathBuf::from(raw)))
    };
    let mut last = String::new();
    let prepared = ingest::prepare(tools, None, source, cancel, &mut |stage| {
        if stage != last {
            eprintln!("{stage}");
            last = stage;
        }
    })?;
    if let Some(note) = prepared.origin_note {
        eprintln!("ingested: {note}");
    }
    Ok(prepared.path)
}

#[derive(Subcommand)]
enum Cmd {
    /// Make a picture from a description, e.g. `cubiculum-cli create "a lighthouse at dusk"`.
    Create {
        prompt: String,
        #[arg(long, value_enum, default_value_t = create::Shape::Square)]
        shape: create::Shape,
        /// About this many pixels square: 1024, 1536 or 2048.
        #[arg(long, default_value_t = 1024)]
        size: u32,
        #[arg(long, value_enum, default_value_t = edit::Quality::Fast)]
        quality: edit::Quality,
        /// A picture (file path or URL) of who or what is in it ("the woman from picture 1 rows a boat").
        /// Repeat it for more.
        #[arg(long = "ref", value_name = "PATH_OR_URL")]
        refs: Vec<String>,
        /// First expand the prompt in detail using the prompt rewriter.
        #[arg(long)]
        write_out: bool,
        /// Use the fast Tier-1 (`Qwen3 4B`) text-only prompt rewriter (< 2.5 s).
        #[arg(long)]
        rewrite_fast: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Make a short clip from a description.
    CreateClip {
        prompt: String,
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        #[arg(long, value_enum, default_value_t = create::Shape::Wide)]
        shape: create::Shape,
        #[arg(long, value_enum, default_value_t = animate::Length::S3)]
        duration: animate::Length,
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        /// First have it written out in detail: what moves and how the camera does. Takes up to a
        /// minute and a half.
        #[arg(long)]
        write_out: bool,
        /// Use the fast Tier-1 (`Qwen3 4B`) text-only prompt rewriter (< 2.5 s).
        #[arg(long)]
        rewrite_fast: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Change a picture by saying what to change.
    Edit {
        /// Source picture (local path or web URL).
        #[arg(value_name = "INPUT_OR_URL")]
        input: String,
        prompt: String,
        #[arg(long, value_enum, default_value_t = edit::Quality::Fast)]
        quality: edit::Quality,
        #[arg(long, default_value_t = 1024)]
        size: u32,
        /// Only change what is white in this picture.
        #[arg(long, value_name = "FILE")]
        mask: Option<PathBuf>,
        /// Fill in this area from what is around it, as x,y,width,height in pixels. The prompt may
        /// then be empty ("").
        #[arg(long, value_name = "X,Y,W,H", conflicts_with = "mask")]
        area: Option<options::Area>,
        /// Another picture (file path or URL) to take something from ("the hat from the second picture").
        /// Repeat it for more.
        #[arg(long = "ref", value_name = "PATH_OR_URL")]
        refs: Vec<String>,
        /// First have the prompt written out in detail, by Qwen-Image-2.1's prompt rewriter. Helps
        /// with text in a picture, "only one of these" and new colors. Takes up to a minute.
        #[arg(long, conflicts_with_all = ["mask", "area"])]
        write_out: bool,
        /// Use the fast Tier-1 (`Qwen3 4B`) text-only prompt rewriter (< 2.5 s).
        #[arg(long, conflicts_with_all = ["mask", "area"])]
        rewrite_fast: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Turn a picture into a clip.
    Animate {
        /// Source picture or video (local path or web URL).
        #[arg(value_name = "INPUT_OR_URL")]
        input: String,
        /// What should move, and how.
        prompt: String,
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        #[arg(long, value_enum, default_value_t = animate::Length::S3)]
        duration: animate::Length,
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        /// The picture to end on (local path or web URL).
        #[arg(long, value_name = "PATH_OR_URL")]
        end_frame: Option<String>,
        /// First have it written out in detail: what moves and how the camera does. Takes up to a
        /// minute and a half.
        #[arg(long)]
        write_out: bool,
        /// Use the fast Tier-1 (`Qwen3 4B`) text-only prompt rewriter (< 2.5 s).
        #[arg(long)]
        rewrite_fast: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Change 1 to 5 seconds of a video by saying what to change.
    EditVideo {
        /// Source video (local path or web URL).
        #[arg(value_name = "INPUT_OR_URL")]
        input: String,
        prompt: String,
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        /// Where to start (SS, MM:SS or HH:MM:SS).
        #[arg(long, default_value = "0")]
        start: String,
        /// Seconds to change, 1 to 5.
        #[arg(long, default_value_t = 3.0)]
        duration: f64,
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        /// How closely to follow the original movement, 0.2 to 1.
        #[arg(long, default_value_t = 1.0)]
        strength: f32,
        /// A picture (local path or web URL) of what things should look like.
        #[arg(long = "ref", visible_alias = "ref-image", value_name = "PATH_OR_URL")]
        ref_image: Option<String>,
        /// Only change what is white in this picture.
        #[arg(long, value_name = "FILE")]
        mask: Option<PathBuf>,
        /// The mask is for the first frame, and follows the person, animal or thing under it.
        #[arg(long, requires = "mask")]
        follow: bool,
        /// Also put the result back into the whole video.
        #[arg(long)]
        splice: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Chain 1 to 8 shots into one seamless multi-shot clip on Wan 2.2.
    Storyboard {
        /// Prompt for one shot. Repeat `-s`/`--shot` for each shot (1 to 8 shots).
        #[arg(short = 's', long = "shot", value_name = "PROMPT", required = true)]
        shots: Vec<String>,
        #[arg(long, value_enum, default_value_t = animate::Length::S3)]
        duration: animate::Length,
        /// Optional starting picture for Shot 1 (local path or web URL).
        #[arg(long, value_name = "PATH_OR_URL")]
        start_image: Option<String>,
        #[arg(long, value_enum, default_value_t = create::Shape::Landscape)]
        shape: create::Shape,
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        /// First expand Shot 1's prompt in detail using the prompt rewriter.
        #[arg(long)]
        write_out: bool,
        /// Use the fast Tier-1 (`Qwen3 4B`) text-only prompt rewriter (< 2.5 s).
        #[arg(long)]
        rewrite_fast: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Seamlessly continue an existing clip with Wan 2.2 and join the result.
    Extend {
        /// Existing video clip to extend (local path or web URL).
        #[arg(value_name = "INPUT_OR_URL")]
        input: String,
        /// What happens next after the clip.
        prompt: String,
        #[arg(long, value_enum, default_value_t = animate::Length::S3)]
        duration: animate::Length,
        #[arg(long, value_enum, default_value_t = animate::Resolution::P480)]
        size: animate::Resolution,
        #[arg(long, value_enum, default_value_t = animate::Quality::Fast)]
        quality: animate::Quality,
        #[arg(long, default_value = animate::DEFAULT_NEGATIVE)]
        negative: String,
        #[command(flatten)]
        common: Common,
    },
    /// The films planned in Cubiculum's FILM tab: list them, make what is missing, export them.
    Film {
        #[command(subcommand)]
        command: FilmCmd,
    },
    /// Inspect, scan, or download curated models across all contextual slots.
    Models {
        #[command(subcommand)]
        action: ModelsCmd,
    },
    /// Show what was found: ComfyUI and its models.
    Check,
    /// Download and verify the ONNX face restoration models (YuNet + GFPGAN 1.4).
    InstallFaceModels,
    /// List the LoRAs in ComfyUI's loras folder, and whether each fits the picture model.
    Loras,
}

#[derive(Subcommand)]
enum ModelsCmd {
    /// Show contextual slots, installed status, RAM eligibility, license badge, and active default.
    List,
    /// Scan ComfyUI's local models folder for checkpoints, diffusion models, text encoders, and LoRAs.
    Scan,
    /// Download or update a curated model by id into ComfyUI's models folder.
    Pull {
        /// Curated model id (see `cubiculum-cli models list`).
        id: String,
        /// Keep a `.bak` copy of any existing file before replacing it.
        #[arg(long)]
        keep_backup: bool,
    },
}

#[derive(Subcommand)]
enum FilmCmd {
    /// List the films, and how far each shot is.
    List,
    /// Make the pictures that are missing, then the clips of approved pictures and of shots that
    /// carry on. Nothing that is there is made again, unless asked for with --shot or --again.
    Make {
        /// Its name or id.
        film: String,
        /// Say yes to all pictures as they are.
        #[arg(long)]
        approve: bool,
        /// Only the pictures.
        #[arg(long, conflicts_with = "approve")]
        pictures: bool,
        /// Also remake clips that no longer fit the shot before them.
        #[arg(long)]
        again: bool,
        /// Another take of this shot (1 is the first): of its clip, or with --pictures of its picture.
        #[arg(long, value_name = "N", conflicts_with = "again")]
        shot: Option<usize>,
    },
    /// Cut the film together. It goes into the gallery, like everything made.
    Export {
        /// Its name or id.
        film: String,
        /// Also copy it here.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Upscale it: off, hd (1080p), or 4k.
        #[arg(long, default_value = "off", value_name = "SCALE")]
        finish: String,
        /// Double its frame rate.
        #[arg(long)]
        smooth: bool,
        /// Restore faces using ONNX face restoration (use `--faces` or `--faces=0.65`, strength 0.1..=1.0).
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "0.65", value_name = "STRENGTH")]
        faces: Option<f32>,
        /// mp4, or for editing programs prores or dnxhr, which make a .mov. Otherwise what is set
        /// for the film.
        #[arg(long, value_name = "FORMAT", value_parser = ["mp4", "prores", "dnxhr"])]
        format: Option<String>,
        /// Only a small, quick version at --output, to look at the cut. Pictures stand in for clips
        /// that aren't made yet.
        #[arg(long, requires = "output", conflicts_with_all = ["finish", "smooth", "faces", "format"])]
        draft: bool,
    },
}

fn film(s: &Studio, command: FilmCmd) -> Result<()> {
    let films = s.films();
    match command {
        FilmCmd::List => {
            let works = s.gallery.all()?;
            let (all, broken) = films.all();
            for f in &all {
                // Turned off, there is no trace of private ones.
                if !s.adult && f.is_adult(&works) {
                    continue;
                }
                let seconds: f64 = (0..f.shots.len()).map(|n| f.seconds(n, &works)).sum();
                println!("{}  ({} shots, {})  {}", f.name, f.shots.len(), units::duration(seconds), f.id);
                for (n, shot) in f.shots.iter().enumerate() {
                    let state = match (f.clip_fit(n, &works), f.start(n)) {
                        (Fit::Good, _) => "clip ready",
                        (Fit::Changed, _) => "clip made with other words or settings",
                        (Fit::OutOfDate, _) => "clip no longer fits the shot before or its picture",
                        (Fit::Missing, Start::Own) => "your clip is missing",
                        (Fit::Missing, Start::Picture) if f.is_approved(n, &works) => "picture approved, no clip yet",
                        (Fit::Missing, Start::Picture) if f.still(n, &works).is_some() => "picture ready to approve",
                        (Fit::Missing, _) => "nothing yet",
                    };
                    let own = shot.own.as_deref().filter(|_| f.start(n) == Start::Own).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
                    let what = own.unwrap_or_else(|| if shot.motion.is_empty() { &shot.picture } else { &shot.motion }.clone());
                    println!("  {}. {what} - {state}", n + 1);
                }
            }
            if all.is_empty() {
                println!("No films yet. Plan one under FILM in Cubiculum.");
            }
            for why in broken {
                eprintln!("warning: {why}");
            }
        }
        FilmCmd::Make { film, approve, pictures, again, shot } => {
            let mut f = films.find(&film)?;
            let works = s.gallery.all()?;
            if let Some(n) = shot {
                let n = n.checked_sub(1).filter(|n| *n < f.shots.len()).with_context(|| format!("{} has {} shots", f.name, f.shots.len()))?;
                one(s, &if pictures { f.ask_still(n, &works)? } else { f.ask_clip(n, &works)? })?;
                return Ok(());
            }
            for n in f.stills_to_make(&works) {
                one(s, &f.ask_still(n, &works)?)?;
            }
            if pictures {
                return Ok(());
            }
            let works = s.gallery.all()?;
            if approve {
                // The pictures took a while, and the film may have been changed in the window.
                films.change(&f.id, |f| {
                    for n in 0..f.shots.len() {
                        f.shots[n].approved = f.still(n, &works).map(|w| w.id.clone());
                    }
                })?;
            }
            f = films.load(&f.id)?;
            for n in f.clips_to_make(&works, again) {
                let works = s.gallery.all()?;
                one(s, &f.ask_clip(n, &works)?)?;
            }
            let works = s.gallery.all()?;
            let waiting = (0..f.shots.len()).filter(|&n| f.start(n) == Start::Picture && f.still(n, &works).is_some() && !f.is_approved(n, &works)).count();
            if waiting > 0 {
                eprintln!("{waiting} pictures wait for your yes: look at them in Cubiculum, or run this again with --approve");
            }
        }
        FilmCmd::Export { film, output, finish, smooth, faces, format, draft } => {
            let mut f = films.find(&film)?;
            let works = s.gallery.all()?;
            if let Some(to) = output.as_ref().filter(|_| draft) {
                let made = studio::draft(s, &f.cut(&works, true)?, &Cancel::default(), &mut |_| {})?;
                let copied = std::fs::copy(&made.path, to).with_context(|| format!("copying to {}", to.display()));
                let _ = std::fs::remove_file(&made.path);
                copied?;
                println!("{}", to.display());
                return Ok(());
            }
            if let Some(format) = format {
                f.format = options::Codec::from_str(&format, true).ok().filter(|c| c.for_editing());
            }
            if let (Some(c), Some(to)) = (f.format, &output)
                && !to.extension().is_some_and(|e| e.eq_ignore_ascii_case("mov"))
            {
                bail!("{} goes in a .mov file; give the output that ending", c.label());
            }
            let finish = parse_finish(&finish, true, smooth, faces)?;
            let made = one(s, &f.ask_film(&works, finish)?)?;
            if let Some(to) = output {
                std::fs::copy(&made.file, &to).with_context(|| format!("copying to {}", to.display()))?;
            }
        }
    }
    Ok(())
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
    let settings = Settings::load().unwrap_or_default();
    studio::effective_comfy_paths(config, &settings)
}

fn pick_lora(all: impl FnOnce() -> Vec<LoraFile>, common: &Common, picture_model: bool) -> Result<Option<Lora>> {
    if !edit::LORA_STRENGTH.contains(&common.lora_strength) {
        bail!("--lora-strength must be from {} to {}", edit::LORA_STRENGTH.start(), edit::LORA_STRENGTH.end());
    }
    let Some(wanted) = &common.lora else { return Ok(None) };
    let all = all();
    let found = all.iter().find(|f| f.name.eq_ignore_ascii_case(wanted) || f.label().eq_ignore_ascii_case(wanted));
    let found = found.with_context(|| format!("no LoRA called {wanted} in ComfyUI's loras folder"))?;
    if picture_model && !found.fit.usable() {
        bail!("{}: {}", found.name, found.fit.note().unwrap_or_default());
    }
    Ok(Some(Lora { name: found.name.clone(), strength: common.lora_strength }))
}

fn format_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * MB;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.1} MB", b / MB)
    }
}

fn run_models(config: &Config, action: ModelsCmd) -> Result<()> {
    let (comfy_root, comfy_models) = effective_comfy(config);
    match action {
        ModelsCmd::List => {
            let comfy = Comfy::find(&comfy_root, &comfy_models).ok();
            let tools = Tools::find(config).ok();
            let reg = models::inventory(comfy.as_ref(), tools.as_ref());
            println!(
                "System RAM: {} free / {} total",
                format_mb(reg.available_ram_mb),
                format_mb(reg.total_ram_mb)
            );
            if let Some(ver) = &reg.comfyui_version {
                println!("ComfyUI:    {ver}");
            }
            if let Some(warn) = &reg.comfyui_warning {
                eprintln!("warning: {warn}");
            }
            for slot in Slot::ALL {
                let items = reg.for_slot(slot);
                if items.is_empty() {
                    continue;
                }
                println!("\n[{}]", slot.label());
                for m in items {
                    let active = if m.is_active { "*" } else { " " };
                    let default_tag = if m.is_default { " (default)" } else { "" };
                    let status = match m.status {
                        ModelStatus::Installed => "Installed".to_string(),
                        ModelStatus::Available => "Available".to_string(),
                        ModelStatus::RamInsufficient { need_mb, have_mb } => {
                            format!("RAM needed (>= {}, have {})", format_mb(need_mb), format_mb(have_mb))
                        }
                    };
                    let size = m.size_mb.map(|s| format!(" · {}", format_mb(s))).unwrap_or_default();
                    println!(" {active} {:<22} {:<32} [{}] · {}{size}{default_tag}", m.id, m.label, m.license, status);
                }
            }
            Ok(())
        }
        ModelsCmd::Scan => {
            let comfy = Comfy::find(&comfy_root, &comfy_models)?;
            let active_diff = models::inventory(Some(&comfy), None)
                .active_for(Slot::ImageEdit)
                .map(|m| m.filename.clone());
            let scan = models::scan_local(&comfy, active_diff.as_deref());
            println!("ComfyUI models folder: {}", comfy.models.display());
            let print_section = |title: &str, files: &[models::ScannedFile]| {
                println!("\n{title} ({}):", files.len());
                if files.is_empty() {
                    println!("  (none)");
                    return;
                }
                for f in files {
                    let tag = f.recognized_id.as_deref().map(|id| format!(" [{id}]")).unwrap_or_default();
                    println!("  {} ({}){tag}", f.relative_path, format_bytes(f.size_bytes));
                }
            };
            print_section("Diffusion models", &scan.diffusion_models);
            print_section("Checkpoints", &scan.checkpoints);
            print_section("Text encoders", &scan.text_encoders);
            println!("\nLoRAs ({}):", scan.loras.len());
            if scan.loras.is_empty() {
                println!("  (none)");
            } else {
                for l in &scan.loras {
                    let fit = if l.layers == 0 {
                        "not checked".to_string()
                    } else if l.usable {
                        format!("fits ({}/{} layers)", l.fits, l.layers)
                    } else {
                        format!("incompatible ({}/{} layers)", l.fits, l.layers)
                    };
                    println!("  {} ({}) — {fit}", l.name, format_bytes(l.size_bytes));
                }
            }
            Ok(())
        }
        ModelsCmd::Pull { id, keep_backup } => {
            let entry = models::CURATED
                .iter()
                .find(|e| e.id.eq_ignore_ascii_case(id.trim()))
                .with_context(|| format!("unknown curated model id {id:?} (run `cubiculum-cli models list` to see available ids)"))?;
            let cancel = Cancel::default();
            if entry.id == "yunet+gfpgan-1.4" {
                let dir = upscaler::face::models_dir_for(&config.models)?;
                eprintln!("Installing {} into {}...", entry.label, dir.display());
                let mut last = (String::new(), -1i32);
                upscaler::face::install(&dir, &cancel, &mut |p| {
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
                println!("{} ready in {}", entry.label, dir.display());
                return Ok(());
            }
            if entry.url.is_empty() {
                bail!("{} ({}) is bundled or manually installed and has no download URL.", entry.label, entry.id);
            }
            let comfy = Comfy::find(&comfy_root, &comfy_models)?;
            let mut last_stage = String::new();
            let mut last_bucket = 0u64;
            let mut report_dl = |p: models::DownloadProgress| {
                const STEP: u64 = 16 * 1024 * 1024;
                let bucket = p.bytes_done / STEP;
                if p.stage != last_stage || bucket != last_bucket {
                    if let Some(total) = p.bytes_total.filter(|&t| t > 0) {
                        let pct = ((p.bytes_done as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                        eprintln!("{} ({pct:.0}% · {})", p.stage, format_bytes(p.bytes_done));
                    } else if p.bytes_done > 0 {
                        eprintln!("{} ({})", p.stage, format_bytes(p.bytes_done));
                    } else {
                        eprintln!("{}", p.stage);
                    }
                    last_stage = p.stage;
                    last_bucket = bucket;
                }
            };
            let installed = models::download(&comfy, entry, keep_backup, &cancel, &mut report_dl)?;
            println!("{}", installed.display());
            for comp in models::companion_files(entry.id) {
                let comp_dest = comfy.models.join(comp.subfolder).join(comp.filename);
                if !comp_dest.is_file() {
                    let comp_path = models::download_to(comp.url, &comp_dest, Some(comp.sha256), keep_backup, &cancel, &mut report_dl)?;
                    println!("{}", comp_path.display());
                }
            }
            Ok(())
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    match cli.command {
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
            return Ok(());
        }
        Cmd::Models { action } => return run_models(&config, action),
        _ => {}
    }
    let (comfy_root, comfy_models) = effective_comfy(&config);
    let comfy = Comfy::find(&comfy_root, &comfy_models)?;
    match cli.command {
        Cmd::InstallFaceModels | Cmd::Models { .. } => unreachable!("handled before Comfy::find"),
        Cmd::Film { command } => {
            let (settings, tools) = (Settings::load()?, Tools::find(&config)?);
            let gallery = Gallery::open().context("APPDATA isn't set")?;
            let (scratch, folder) = (job::scratch_dir(&config.work_dir), settings.folder());
            film(&Studio { tools: &tools, comfy: Ok(&comfy), scratch: &scratch, gallery: &gallery, folder: &folder, adult: settings.adult }, command)
        }
        Cmd::Check => {
            println!("Pictures:   {}", comfy.describe());
            println!("Clips:      {}", comfy.describe_wan());
            println!("Edit video: {}", comfy.describe_v2v());
            println!("From text:  {}", comfy.clip_models().first().map_or("needs one of the video models".into(), |m| format!("pictures and clips ({})", m.label())));
            if let Ok(tools) = Tools::find(&config) {
                let ai = tools.ai.map_or("not available".into(), |e| e.label());
                let face = tools.face.as_ref().map_or("not installed".into(), |f| f.kind.label().to_string());
                let smooth = upscaler::smooth::find_preferred(&tools, &comfy.root, &comfy.models)
                    .map_or_else(|e| e, |s| s.availability_label().to_string());
                println!("Finish AI:  {ai} · faces: {face} · smooth: {smooth}");
            }
            Ok(())
        }
        Cmd::Loras => {
            for f in comfy.loras() {
                let how = match f.fit.note() {
                    None => "fits".to_string(),
                    Some(_) if f.fit.usable() => format!("{} of {} layers fit", f.fit.fits, f.fit.layers),
                    Some(_) => "made for another model".to_string(),
                };
                println!("{}  ({how})", f.name);
            }
            Ok(())
        }
        other => run_generation(&config, &comfy, other),
    }
}

fn run_generation(config: &Config, comfy: &Comfy, command: Cmd) -> Result<()> {
    let settings = Settings::load()?;
    let tools = Tools::find(config)?;
    let gallery = Gallery::open().context("APPDATA isn't set")?;
    let (scratch, folder) = (job::scratch_dir(&config.work_dir), settings.folder());
    let cancel = Cancel::default();
    let side = |s: u32| if edit::SIZES.contains(&s) { Ok(s) } else { Err(anyhow::anyhow!("--size must be one of {:?}", edit::SIZES)) };
    let mut splice = false;
    let mut rewrite_mode: Option<Option<RewriteTier>> = None;
    let pick_rewrite = |write_out: bool, rewrite_fast: bool| -> Option<Option<RewriteTier>> {
        if rewrite_fast {
            Some(Some(RewriteTier::Fast))
        } else if write_out {
            Some(None)
        } else {
            None
        }
    };

    let (mut task, source, is_clip, common) = match command {
        Cmd::InstallFaceModels | Cmd::Models { .. } | Cmd::Film { .. } | Cmd::Check | Cmd::Loras => {
            unreachable!("handled before run_generation")
        }
        Cmd::Create { prompt, shape, size, quality, refs, write_out, rewrite_fast, common } => {
            rewrite_mode = pick_rewrite(write_out, rewrite_fast);
            if refs.len() > edit::MAX_REFS {
                bail!("at most {} --ref pictures", edit::MAX_REFS);
            }
            let refs = refs
                .iter()
                .map(|r| resolve_input(&tools, r, &cancel))
                .collect::<Result<Vec<_>>>()?;
            let lora = pick_lora(|| comfy.loras(), &common, true)?;
            (
                Task::Picture(create::PictureChoices {
                    prompt,
                    shape,
                    side: side(size)?,
                    quality,
                    seed: common.seed,
                    lora,
                    refs,
                    model_override: common.model.clone(),
                }),
                None,
                false,
                common,
            )
        }
        Cmd::CreateClip { prompt, negative, shape, duration, size, quality, write_out, rewrite_fast, common } => {
            rewrite_mode = pick_rewrite(write_out, rewrite_fast);
            let models = comfy.clip_models();
            let lora = pick_lora(|| models.first().map(|m| comfy.loras_for(m.diffusion_model())).unwrap_or_default(), &common, false)?;
            let c = create::ClipChoices {
                prompt,
                negative_prompt: negative,
                shape,
                length: duration,
                resolution: size,
                quality,
                seed: common.seed,
                lora,
                model: None,
                model_override: common.model.clone(),
            };
            (Task::Clip(c), None, true, common)
        }
        Cmd::Edit { input, prompt, quality, size, mask, area, refs, write_out, rewrite_fast, common } => {
            rewrite_mode = pick_rewrite(write_out, rewrite_fast);
            if refs.len() > edit::MAX_REFS {
                bail!("at most {} --ref pictures", edit::MAX_REFS);
            }
            let input = resolve_input(&tools, &input, &cancel)?;
            let mask = mask.map(abs);
            let refs = refs
                .iter()
                .map(|r| resolve_input(&tools, r, &cancel))
                .collect::<Result<Vec<_>>>()?;
            let lora = pick_lora(|| comfy.loras(), &common, true)?;
            (
                Task::Edit(edit::Choices {
                    prompt,
                    quality,
                    side: side(size)?,
                    seed: common.seed,
                    lora,
                    mask,
                    area,
                    refs,
                    model_override: common.model.clone(),
                }),
                Some(input),
                false,
                common,
            )
        }
        Cmd::Animate { input, prompt, negative, duration, size, quality, end_frame, write_out, rewrite_fast, common } => {
            rewrite_mode = pick_rewrite(write_out, rewrite_fast);
            let input = resolve_input(&tools, &input, &cancel)?;
            let end_frame = end_frame.as_deref().map(|f| resolve_input(&tools, f, &cancel)).transpose()?;
            let inv = comfy.wan_inventory();
            let lora = pick_lora(|| inv.backends.first().map(|b| comfy.wan_loras(b)).unwrap_or_default(), &common, false)?;
            let c = animate::Choices {
                prompt,
                negative_prompt: negative,
                length: duration,
                resolution: size,
                quality,
                seed: common.seed,
                end_frame,
                lora,
                backend_id: None,
                from: None,
                model_override: common.model.clone(),
            };
            (Task::Animate(c), Some(input), true, common)
        }
        Cmd::EditVideo { input, prompt, negative, start, duration, size, quality, strength, ref_image, mask, follow, splice: back, common } => {
            splice = back;
            let start = units::parse_timestamp(&start).map_err(|e| anyhow::anyhow!("invalid --start {start}: {e}"))?;
            let input = resolve_input(&tools, &input, &cancel)?;
            let ref_image = ref_image.as_deref().map(|r| resolve_input(&tools, r, &cancel)).transpose()?;
            let mask = mask.map(abs);
            let inv = comfy.v2v_inventory();
            let lora = pick_lora(|| inv.backends.first().map(|b| comfy.v2v_loras(b)).unwrap_or_default(), &common, false)?;
            let c = video_edit::Choices {
                prompt,
                negative_prompt: negative,
                start,
                duration,
                resolution: size,
                quality,
                strength,
                ref_image,
                mask,
                follow,
                lora,
                seed: common.seed,
                backend_id: None,
                model_override: common.model.clone(),
            };
            (Task::EditVideo(c), Some(input), true, common)
        }
        Cmd::Storyboard { shots, duration, start_image, shape, size, quality, negative, write_out, rewrite_fast, common } => {
            rewrite_mode = pick_rewrite(write_out, rewrite_fast);
            if shots.is_empty() || shots.len() > storyboard::MAX_SHOTS {
                bail!("storyboard requires between 1 and {} --shot prompts", storyboard::MAX_SHOTS);
            }
            let start_image = start_image.as_deref().map(|s| resolve_input(&tools, s, &cancel)).transpose()?;
            let inv = comfy.wan_inventory();
            let lora = pick_lora(|| inv.backends.first().map(|b| comfy.wan_loras(b)).unwrap_or_default(), &common, false)?;
            let c = StoryboardChoices {
                shots: shots.into_iter().map(|prompt| Shot { prompt, length: duration, end_frame: None }).collect(),
                negative_prompt: negative,
                shape,
                resolution: size,
                quality,
                seed: common.seed,
                lora,
                backend_id: None,
                prepend_clip: None,
            };
            c.validate()?;
            (Task::Storyboard(c), start_image, true, common)
        }
        Cmd::Extend { input, prompt, duration, size, quality, negative, common } => {
            let input = resolve_input(&tools, &input, &cancel)?;
            let inv = comfy.wan_inventory();
            let lora = pick_lora(|| inv.backends.first().map(|b| comfy.wan_loras(b)).unwrap_or_default(), &common, false)?;
            let c = StoryboardChoices {
                shots: vec![Shot { prompt, length: duration, end_frame: None }],
                negative_prompt: negative,
                resolution: size,
                quality,
                seed: common.seed,
                lora,
                backend_id: None,
                prepend_clip: Some(input),
                ..Default::default()
            };
            c.validate()?;
            (Task::Storyboard(c), None, true, common)
        }
    };
    let finish = common.finish(is_clip)?;
    let s = Studio { tools: &tools, comfy: Ok(comfy), scratch: &scratch, gallery: &gallery, folder: &folder, adult: settings.adult };

    if let Some(explicit_tier) = rewrite_mode {
        let mut last = String::new();
        let request = Request { task: task.clone(), source: source.clone(), group: None, finish: Default::default(), film: None };
        let mut report_rw = |p: job::Progress| {
            if p.stage != last {
                eprintln!("{}", p.stage);
                last = p.stage;
            }
        };
        let text = match explicit_tier {
            Some(tier) => studio::write_out_tier(&s, &request, tier, &cancel, &mut report_rw)?,
            None => studio::write_out(&s, &request, &cancel, &mut report_rw)?,
        };
        eprintln!("written out: {text}");
        task.set_prompt(text);
    }
    let group = (common.takes > 1).then(upscaler::library::new_key);
    for take in 0..common.takes {
        let mut task = task.clone();
        task.set_seed(common.seed.wrapping_add(take.into()));
        let first_finish = if splice { Default::default() } else { finish };
        let mut made = one(&s, &Request { task, source: source.clone(), group: group.clone(), finish: first_finish, film: None })?;
        if let (true, Some((start, duration))) = (splice, made.span) {
            let mask = made.changed_in().map(PathBuf::from);
            made = one(&s, &Request { task: Task::Splice { clip: made.file, start, duration, mask }, source: source.clone(), group: None, finish, film: None })?;
        }
        if let Some(to) = &common.output {
            let to = if take == 0 { to.clone() } else { numbered(to, take + 1) };
            std::fs::copy(&made.file, &to).with_context(|| format!("copying to {}", to.display()))?;
        }
    }
    Ok(())
}

fn numbered(path: &Path, n: u8) -> PathBuf {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    path.with_file_name(match path.extension() {
        Some(e) => format!("{name} {n}.{}", e.to_string_lossy()),
        None => format!("{name} {n}"),
    })
}

fn one(s: &Studio, request: &Request) -> Result<studio::gallery::Work> {
    if !matches!(request.task, Task::Frame { .. } | Task::Splice { .. } | Task::Film(_))
        && let Some(text) = upscaler::vram::crowd().and_then(|c| c.warning(upscaler::vram::CREATE_NEEDS_MB))
    {
        eprintln!("{text}");
    }
    let mut last = String::new();
    let made = studio::run(s, request, &Cancel::default(), &mut |p| {
        if p.stage != last {
            eprintln!("{}", p.stage);
            last = p.stage;
        }
    })?;
    if let Some(w) = &made.warning {
        eprintln!("warning: {w}");
    }
    println!("{}", made.file.display());
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_storyboard_extend_and_finish_flags() {
        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "storyboard",
            "-s",
            "waves crash",
            "--shot",
            "camera rises into clouds",
            "--duration",
            "5",
            "--shape",
            "wide",
            "--size",
            "720",
            "--quality",
            "best",
            "--finish",
            "4k",
            "--smooth",
            "--faces",
        ])
        .unwrap();
        match cli.command {
            Cmd::Storyboard { shots, duration, shape, size, quality, common, .. } => {
                assert_eq!(shots, vec!["waves crash", "camera rises into clouds"]);
                assert_eq!(duration, animate::Length::S5);
                assert_eq!(shape, create::Shape::Wide);
                assert_eq!(size, animate::Resolution::P720);
                assert_eq!(quality, animate::Quality::Best);
                assert_eq!(
                    common.finish(true).unwrap(),
                    Finish { scale: FinishScale::Uhd4k, smooth: true, faces: Some(0.65) }
                );
                assert_eq!(
                    common.finish(false).unwrap(),
                    Finish { scale: FinishScale::Uhd4k, smooth: false, faces: Some(0.65) }
                );
            }
            _ => panic!("expected Storyboard"),
        }

        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "extend",
            "clip.mp4",
            "the door opens slowly",
            "--finish",
            "hd",
            "--faces=0.8",
        ])
        .unwrap();
        match cli.command {
            Cmd::Extend { input, prompt, common, .. } => {
                assert_eq!(input, "clip.mp4");
                assert_eq!(prompt, "the door opens slowly");
                assert_eq!(common.finish(true).unwrap(), Finish { scale: FinishScale::Hd, smooth: false, faces: Some(0.8) });
            }
            _ => panic!("expected Extend"),
        }

        // `--faces` before positional arguments must NOT greedily eat the filename as a float.
        let cli = Cli::try_parse_from(["cubiculum-cli", "extend", "--faces", "clip.mp4", "next"]).unwrap();
        match cli.command {
            Cmd::Extend { input, prompt, common, .. } => {
                assert_eq!(input, "clip.mp4");
                assert_eq!(prompt, "next");
                assert_eq!(common.finish(true).unwrap().faces, Some(0.65));
            }
            _ => panic!("expected Extend"),
        }

        // `install-face-models` and `film export --faces` parse cleanly.
        assert!(matches!(Cli::try_parse_from(["cubiculum-cli", "install-face-models"]).unwrap().command, Cmd::InstallFaceModels));
        let cli = Cli::try_parse_from(["cubiculum-cli", "film", "export", "Harbour", "--faces=0.75"]).unwrap();
        match cli.command {
            Cmd::Film { command: FilmCmd::Export { film, faces, .. } } => {
                assert_eq!(film, "Harbour");
                assert_eq!(faces, Some(0.75));
            }
            _ => panic!("expected Film Export"),
        }

        // Invalid finish scale and out-of-range face strength fail cleanly.
        let bad_scale = Cli::try_parse_from(["cubiculum-cli", "create", "sky", "--finish", "8k"]).unwrap();
        if let Cmd::Create { common, .. } = bad_scale.command {
            assert!(common.finish(false).is_err());
        }
        let bad_faces = Cli::try_parse_from(["cubiculum-cli", "create", "sky", "--faces=1.5"]).unwrap();
        if let Cmd::Create { common, .. } = bad_faces.command {
            assert!(common.finish(false).is_err());
        }
    }

    #[test]
    fn parses_url_sources_model_override_rewrite_fast_and_models_subcommands() {
        // create --ref URL + --model + --rewrite-fast
        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "create",
            "Elena by the pier",
            "--ref",
            "https://example.com/elena.heic",
            "--model",
            "flux2-klein-4b",
            "--rewrite-fast",
        ])
        .unwrap();
        match cli.command {
            Cmd::Create { refs, write_out, rewrite_fast, common, .. } => {
                assert_eq!(refs, vec!["https://example.com/elena.heic"]);
                assert!(!write_out && rewrite_fast);
                assert_eq!(common.model.as_deref(), Some("flux2-klein-4b"));
            }
            _ => panic!("expected Create"),
        }

        // edit URL + --ref URL + --write-out --rewrite-fast + --model
        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "edit",
            "https://example.com/photo.jxr",
            "make it dusk",
            "--ref",
            "https://example.com/style.png",
            "--write-out",
            "--rewrite-fast",
            "--model",
            "flux2-klein-9b",
        ])
        .unwrap();
        match cli.command {
            Cmd::Edit { input, refs, write_out, rewrite_fast, common, .. } => {
                assert_eq!(input, "https://example.com/photo.jxr");
                assert_eq!(refs, vec!["https://example.com/style.png"]);
                assert!(write_out && rewrite_fast);
                assert_eq!(common.model.as_deref(), Some("flux2-klein-9b"));
            }
            _ => panic!("expected Edit"),
        }

        // animate URL + --end-frame URL + --model ltx-2.3
        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "animate",
            "https://example.com/start.png",
            "camera pushes in",
            "--end-frame",
            "https://example.com/end.png",
            "--model",
            "ltx-2.3",
            "--rewrite-fast",
        ])
        .unwrap();
        match cli.command {
            Cmd::Animate { input, end_frame, rewrite_fast, common, .. } => {
                assert_eq!(input, "https://example.com/start.png");
                assert_eq!(end_frame.as_deref(), Some("https://example.com/end.png"));
                assert!(rewrite_fast);
                assert_eq!(common.model.as_deref(), Some("ltx-2.3"));
            }
            _ => panic!("expected Animate"),
        }

        // storyboard --start-image URL + --write-out
        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "storyboard",
            "-s",
            "clouds drift",
            "--start-image",
            "https://example.com/first.heic",
            "--write-out",
        ])
        .unwrap();
        match cli.command {
            Cmd::Storyboard { start_image, write_out, .. } => {
                assert_eq!(start_image.as_deref(), Some("https://example.com/first.heic"));
                assert!(write_out);
            }
            _ => panic!("expected Storyboard"),
        }

        // extend URL
        let cli = Cli::try_parse_from(["cubiculum-cli", "extend", "https://example.com/clip.mp4", "waves subside"]).unwrap();
        match cli.command {
            Cmd::Extend { input, prompt, .. } => {
                assert_eq!(input, "https://example.com/clip.mp4");
                assert_eq!(prompt, "waves subside");
            }
            _ => panic!("expected Extend"),
        }

        // edit-video URL + --ref-image URL (alias of --ref)
        let cli = Cli::try_parse_from([
            "cubiculum-cli",
            "edit-video",
            "https://example.com/hdr.mkv",
            "cyberpunk neon",
            "--ref-image",
            "https://example.com/ref.png",
            "--model",
            "wan2.2-fun-vace-14b",
        ])
        .unwrap();
        match cli.command {
            Cmd::EditVideo { input, ref_image, common, .. } => {
                assert_eq!(input, "https://example.com/hdr.mkv");
                assert_eq!(ref_image.as_deref(), Some("https://example.com/ref.png"));
                assert_eq!(common.model.as_deref(), Some("wan2.2-fun-vace-14b"));
            }
            _ => panic!("expected EditVideo"),
        }

        // models list / scan / pull
        assert!(matches!(
            Cli::try_parse_from(["cubiculum-cli", "models", "list"]).unwrap().command,
            Cmd::Models { action: ModelsCmd::List }
        ));
        assert!(matches!(
            Cli::try_parse_from(["cubiculum-cli", "models", "scan"]).unwrap().command,
            Cmd::Models { action: ModelsCmd::Scan }
        ));
        let pull = Cli::try_parse_from(["cubiculum-cli", "models", "pull", "flux2-klein-4b", "--keep-backup"]).unwrap();
        match pull.command {
            Cmd::Models { action: ModelsCmd::Pull { id, keep_backup } } => {
                assert_eq!(id, "flux2-klein-4b");
                assert!(keep_backup);
            }
            _ => panic!("expected Models Pull"),
        }
    }
}
