//! Archivum's library from the command line.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use upscaler::archive::find::{By, Finder, Query};
use upscaler::archive::scan::{self, News};
use upscaler::archive::{Private, Settings, index_path, sight, speech};
use upscaler::config::Config;
use upscaler::job::Cancel;
use upscaler::tools::Tools;
use upscaler::{face, units};

#[derive(Parser)]
#[command(name = "archivum-cli", version, about = "Find your pictures and videos by what is in them, what is said in them, or their name")]
struct Cli {
    /// Officina's settings file, for where FFmpeg and the models are (default: OFFICINA_CONFIG /
    /// UPSCALER_CONFIG, then officina.toml / upscaler.toml next to the app or here).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Where {
    /// What the picture shows.
    Look,
    /// What is said.
    Speech,
    /// The file's name and folder.
    Name,
}

#[derive(Subcommand)]
enum Cmd {
    /// Add a folder to the library, or list the folders.
    Folders {
        /// Folders to add.
        add: Vec<PathBuf>,
        /// Take a folder out of the library. The files stay where they are.
        #[arg(long)]
        remove: Vec<PathBuf>,
    },
    /// Look through the folders for what is new. Ctrl+C stops it; it goes on from there next time.
    Index {
        /// Also write down what is said, now and from now on. Slow.
        #[arg(long)]
        speech: bool,
    },
    /// Search the library.
    Find {
        words: Vec<String>,
        #[arg(long = "in", value_enum, default_value = "look")]
        by: Where,
        #[arg(long, conflicts_with = "pictures")]
        videos: bool,
        #[arg(long)]
        pictures: bool,
        /// Results at most.
        #[arg(short = 'n', long, default_value_t = 20)]
        most: usize,
        /// One JSON object per result.
        #[arg(long)]
        json: bool,
    },
    /// List files that are there twice. It deletes nothing.
    Duplicates,
    /// How much is in the library, and what couldn't be read.
    Status,
    /// Download the models that search needs.
    SetupModels {
        /// Also the ones for speech.
        #[arg(long)]
        speech: bool,
    },
}

fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_env("OFFICINA_LOG").unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).with_writer(std::io::stderr).init();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn index() -> Result<PathBuf> {
    index_path().context("There is no folder for the index.")
}

fn open(config: &Config) -> Result<Finder> {
    Finder::open(&index()?, &config.models, Private::read)
}

fn place(path: &Path, at: f64) -> String {
    if at > 0.0 { format!("{} at {}", path.display(), units::duration(at)) } else { path.display().to_string() }
}

fn run(cli: Cli) -> Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    match cli.command {
        Cmd::Folders { add, remove } => {
            let full = |p: &PathBuf| std::path::absolute(p).with_context(|| format!("reading {}", p.display()));
            let add: Vec<PathBuf> = add.iter().map(full).collect::<Result<_>>()?;
            let remove: Vec<PathBuf> = remove.iter().map(full).collect::<Result<_>>()?;
            if let Some(p) = add.iter().find(|p| !p.is_dir()) {
                bail!("{} isn't a folder", p.display());
            }
            if let Some(p) = remove.iter().find(|p| !Settings::load().is_ok_and(|s| s.folders.contains(p))) {
                bail!("{} isn't one of the library's folders", p.display());
            }
            let s = if add.is_empty() && remove.is_empty() {
                Settings::load()?
            } else {
                Settings::change(|s| {
                    s.folders.retain(|f| !remove.contains(f));
                    add.iter().for_each(|p| s.add_folder(p));
                })?
            };
            if !remove.is_empty() {
                let private = Private::read()?;
                open(&config)?.index().keep_only(&s.folders, &|p| private.has(p))?;
            }
            s.folders.iter().for_each(|f| println!("{}", f.display()));
        }
        Cmd::Index { speech } => {
            let mut settings = Settings::load()?;
            if speech && !settings.speech {
                settings = Settings::change(|s| s.speech = true)?;
            }
            if settings.folders.is_empty() {
                bail!("the library has no folders yet: archivum-cli folders <FOLDER>");
            }
            let missing = std::sync::atomic::AtomicBool::new(false);
            let tell = |n: News| match n {
                News::Listing => eprintln!("reading folders"),
                News::Looking { done, of } => eprintln!("looking {done} of {of}"),
                News::Listening { done, of } => eprintln!("listening {done} of {of}"),
                News::Comparing => eprintln!("comparing"),
                News::Waiting => eprintln!("waiting for a running job"),
                News::Missing(p) => eprintln!("not there now: {}", p.display()),
                News::NeedsModels => missing.store(true, std::sync::atomic::Ordering::Relaxed),
                News::Problem(e) => eprintln!("{e}"),
                News::Done => {}
            };
            scan::run(&settings, &Private::read()?, &config.models, &index()?, &Tools::find(&config)?, &Cancel::default(), &tell)?;
            if missing.into_inner() {
                bail!("models are missing: archivum-cli setup-models{}", if settings.speech { " --speech" } else { "" });
            }
            println!("done");
        }
        Cmd::Find { words, by, videos, pictures, most, json } => {
            let query = Query {
                text: words.join(" "),
                by: match by {
                    Where::Look => By::Look,
                    Where::Speech => By::Speech,
                    Where::Name => By::Name,
                },
                video: if videos { Some(true) } else if pictures { Some(false) } else { None },
                like: None,
            };
            for h in open(&config)?.find(&query)?.into_iter().take(most) {
                if json {
                    println!("{}", serde_json::json!({ "path": h.entry.path, "at": h.at, "words": h.words, "fits": h.fits, "video": h.entry.video }));
                } else {
                    println!("{}{}", place(&h.entry.path, h.at), h.words.map(|w| format!("  “{w}”")).unwrap_or_default());
                }
            }
        }
        Cmd::Duplicates => {
            for t in open(&config)?.twins()? {
                println!("{}", if t.exact { "exact copies" } else { "look alike" });
                for e in t.files {
                    println!("  {}×{}  {}  {}", e.width, e.height, units::bytes(e.size), e.path.display());
                }
            }
        }
        Cmd::Status => {
            let mut f = open(&config)?;
            let c = f.index().counts()?;
            println!("files: {}\nlooked at: {}\nlistened to: {} of {}\nmodels: search {}, speech {}", c.files, c.looked, c.heard, c.sound, there(sight::installed(&config.models).is_some()), there(speech::installed(&config.models).is_some()));
            for (p, why) in f.index().problems()? {
                println!("can't read {}: {why}", p.display());
            }
        }
        Cmd::SetupModels { speech: ears } => {
            let dir = if config.models.as_os_str().is_empty() { face::default_models_dir()? } else { face::models_dir_for(&config.models)? };
            let mut last = String::new();
            let mut report = |p: upscaler::job::Progress| {
                let line = format!("{} {:.0}%", p.stage, p.fraction.unwrap_or(0.0) * 100.0);
                if line != last {
                    eprintln!("{line}");
                    last = line;
                }
            };
            face::install_files("search models", &sight::FILES, &dir, &Cancel::default(), &mut report)?;
            if ears {
                face::install_files("speech models", &speech::FILES, &dir, &Cancel::default(), &mut report)?;
            }
            println!("ready in {}", dir.display());
        }
    }
    Ok(())
}

fn there(yes: bool) -> &'static str {
    if yes { "ready" } else { "missing" }
}
