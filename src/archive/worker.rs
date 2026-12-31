//! The indexer as a program of its own, with low priority, for as long as the window is open.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::scan::{self, News};
use super::{Private, Settings, index_path};
use crate::config::Config;
use crate::job::{Cancel, Cancelled};
use crate::tools::{self, Tools};

/// The argument that makes the window's program the indexer.
pub const FLAG: &str = "--index";

pub struct Worker {
    child: Child,
    /// Closing it asks the indexer to stop.
    leash: Option<ChildStdin>,
    news: Receiver<News>,
}

impl Worker {
    /// Starts `program`. `woken` is called whenever there is something to read.
    pub fn start(program: &Path, woken: impl Fn() + Send + 'static) -> Result<Self> {
        let mut cmd = tools::command(program);
        cmd.arg(FLAG).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            // Only gets what nobody else wants. The FFmpeg it starts takes this over.
            const IDLE_PRIORITY_CLASS: u32 = 0x40;
            cmd.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);
        }
        let mut child = cmd.spawn().with_context(|| format!("starting {}", program.display()))?;
        let leash = child.stdin.take();
        let out = child.stdout.take().context("the indexer's output")?;
        let (tx, news) = channel();
        std::thread::Builder::new().name("archivum-news".into()).spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let Ok(n) = serde_json::from_str(&line) else { continue };
                if tx.send(n).is_err() {
                    return;
                }
                woken();
            }
            drop(tx);
            woken();
        })?;
        Ok(Self { child, leash, news })
    }

    pub fn news(&self) -> Vec<News> {
        self.news.try_iter().collect()
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// It stops within a moment; what it has done so far is kept.
impl Drop for Worker {
    fn drop(&mut self) {
        self.leash.take();
        let since = Instant::now();
        while self.is_running() && since.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What the indexer program does: one round, telling its news on the standard output. It ends
/// early when its input is closed, which also happens when the window is gone.
pub fn work() {
    let cancel = Cancel::default();
    let stop = cancel.clone();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        stop.cancel();
    });
    let tell = |n: News| {
        if let Ok(line) = serde_json::to_string(&n) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}").and_then(|()| out.flush());
        }
    };
    let go = || -> Result<()> {
        let config = Config::load(None)?;
        let tools = Tools::find(&config)?;
        let index = index_path().context("There is no folder for the index.")?;
        scan::run(&Settings::load()?, &Private::read()?, &config.models, &index, &tools, &cancel, &tell)
    };
    if let Err(e) = go()
        && !e.is::<Cancelled>()
    {
        tell(News::Problem(format!("{e:#}")));
    }
}
