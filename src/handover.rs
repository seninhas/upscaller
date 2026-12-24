//! One window per app, and passing files to it: from a second start, or from the other app.
//!
//! The open window holds a lock in the app's settings folder. Whoever wants it to open files
//! leaves their paths in the `inbox` folder there, and the window picks them up.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

/// The one window of an app. Closing it, however that happens, frees the place.
pub struct Window {
    dir: PathBuf,
    _lock: File,
}

fn lock_file(dir: &Path) -> Result<File> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("window.lock");
    File::options().create(true).truncate(false).write(true).open(&path).with_context(|| format!("opening {}", path.display()))
}

impl Window {
    /// None when the app has a window already.
    pub fn claim(dir: &Path) -> Result<Option<Self>> {
        let lock = lock_file(dir)?;
        Ok(lock.try_lock().is_ok().then(|| Self { dir: dir.to_path_buf(), _lock: lock }))
    }

    /// What was sent since the last look. An empty list only asks for the window.
    pub fn take(&self) -> Option<Vec<PathBuf>> {
        let mut letters: Vec<PathBuf> = std::fs::read_dir(self.dir.join("inbox")).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
        letters.sort();
        let mut all = None;
        for letter in letters {
            let text = std::fs::read_to_string(&letter);
            let _ = std::fs::remove_file(&letter);
            if let Some(files) = text.ok().and_then(|t| serde_json::from_str::<Vec<PathBuf>>(&t).ok()) {
                all.get_or_insert_with(Vec::new).extend(files);
            }
        }
        all
    }
}

/// Leaves `files` for the app whose settings folder is `dir`, open now or later.
pub fn send(dir: &Path, files: &[PathBuf]) -> Result<()> {
    let inbox = dir.join("inbox");
    std::fs::create_dir_all(&inbox).with_context(|| format!("creating {}", inbox.display()))?;
    let name = format!("{:020}-{}", crate::library::now_unix_ms(), std::process::id());
    let part = inbox.join(format!("{name}.partial"));
    std::fs::write(&part, serde_json::to_string(files)?).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, inbox.join(format!("{name}.json"))).context("putting the message in place")
}

/// Sends `files` to an app and starts it if it has no window yet.
pub fn open_in(dir: &Path, program: &Path, files: &[PathBuf]) -> Result<()> {
    if Window::claim(dir)?.is_none() {
        return send(dir, files);
    }
    if !program.is_file() {
        anyhow::bail!("{} isn't there. Unpack it next to this app.", program.display());
    }
    send(dir, files)?;
    crate::tools::command(program).spawn().with_context(|| format!("starting {}", program.display()))?;
    Ok(())
}

/// How often a window looks.
pub const LOOK: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_window_gets_everything_in_order() {
        let dir = std::env::temp_dir().join(format!("handover-{}", std::process::id()));
        let w = Window::claim(&dir).unwrap().expect("the first window");
        assert!(Window::claim(&dir).unwrap().is_none());
        assert_eq!(w.take(), None);
        send(&dir, &["a b.png".into()]).unwrap();
        std::thread::sleep(Duration::from_millis(3));
        send(&dir, &[]).unwrap();
        std::thread::sleep(Duration::from_millis(3));
        send(&dir, &["ü.mp4".into()]).unwrap();
        assert_eq!(w.take(), Some(vec!["a b.png".into(), "ü.mp4".into()]));
        assert_eq!(w.take(), None);
        // Asking for the window without a file is a message too.
        send(&dir, &[]).unwrap();
        assert_eq!(w.take(), Some(vec![]));
        drop(w);
        assert!(Window::claim(&dir).unwrap().is_some());
        // Nothing is left waiting for a program that isn't there.
        assert!(open_in(&dir, &dir.join("gone.exe"), &["a.png".into()]).is_err());
        assert!(!std::fs::read_dir(dir.join("inbox")).unwrap().flatten().any(|_| true));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
