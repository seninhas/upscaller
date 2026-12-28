//! Windows notifications: the queue has finished, or something failed, while nobody looks.

use std::collections::HashMap;

use crate::queue::ItemState;

/// Shows a notification. Never fails the caller: at worst it isn't shown.
#[cfg(windows)]
pub fn show(app: &'static str, title: &str, text: &str) {
    use tauri_winrt_notification::{Duration, Toast};
    register(app);
    if let Err(e) = Toast::new(app).title(title).text1(text).duration(Duration::Short).show() {
        tracing::warn!("notification: {e}");
    }
}

#[cfg(not(windows))]
pub fn show(_app: &'static str, title: &str, text: &str) {
    tracing::info!("{title}: {text}");
}

/// Windows shows notifications only from programs it knows by name.
#[cfg(windows)]
fn register(app: &'static str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{app}");
        let out = crate::tools::command("reg".as_ref()).args(["add", &key, "/v", "DisplayName", "/d", app, "/f"]).output();
        if !out.is_ok_and(|o| o.status.success()) {
            tracing::warn!("could not register for notifications");
        }
    });
}

/// Notices when items finish or fail, and says when there is something to tell: at the first
/// failure, and when nothing is left to do.
#[derive(Default)]
pub struct Watcher {
    seen: Option<HashMap<u64, ItemState>>,
    done: usize,
    failed: usize,
    told: bool,
}

impl Watcher {
    /// To be called with every item's state, often. What was there at the first call isn't news.
    pub fn update(&mut self, items: impl Iterator<Item = (u64, ItemState)>) -> Option<(String, String)> {
        let now: HashMap<u64, ItemState> = items.collect();
        let seen = self.seen.replace(now.clone())?;
        for (id, state) in &now {
            if seen.get(id) == Some(state) {
                continue;
            }
            match state {
                ItemState::Done => self.done += 1,
                ItemState::Failed | ItemState::DownloadFailed => self.failed += 1,
                _ => {}
            }
        }
        if now.values().any(|s| s.is_busy()) {
            if self.failed > 0 && !self.told {
                self.told = true;
                return Some(("Something failed".into(), "One item failed. The others carry on.".into()));
            }
            return None;
        }
        let (done, failed) = (std::mem::take(&mut self.done), std::mem::take(&mut self.failed));
        self.told = false;
        summary(done, failed)
    }
}

/// How a run of the queue went, in one line.
pub fn summary(done: usize, failed: usize) -> Option<(String, String)> {
    let items = |n: usize| if n == 1 { "1 item".to_string() } else { format!("{n} items") };
    match (done, failed) {
        (0, 0) => None,
        (d, 0) => Some(("Finished".into(), format!("{} ready", items(d)))),
        (0, f) => Some(("Something failed".into(), format!("{} failed. Open Officina to see why.", items(f)))),
        (d, f) => Some(("Finished, with problems".into(), format!("{} ready, {} failed", items(d), items(f)))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn news_comes_at_the_first_failure_and_at_the_end() {
        use ItemState::*;
        let mut w = Watcher::default();
        let mut up = |s: &[ItemState]| w.update(s.iter().enumerate().map(|(i, s)| (i as u64, *s))).map(|t| t.1);
        assert_eq!(up(&[Done, Failed]), None, "old news");
        assert_eq!(up(&[Done, Failed, Downloading, Downloading, Queued]), None);
        assert!(up(&[Done, Failed, DownloadFailed, Downloading, Queued]).unwrap().contains("others carry on"));
        assert_eq!(up(&[Done, Failed, DownloadFailed, Done, Working]), None);
        assert_eq!(up(&[Done, Failed, DownloadFailed, Done, Done]).unwrap(), "2 items ready, 1 item failed");
        assert_eq!(up(&[Done, Failed, DownloadFailed, Done, Done]), None);
        assert_eq!(up(&[Done, Failed, DownloadFailed, Done, Done, Ready]), None, "waiting for the user");
    }

    #[test]
    fn a_run_is_summed_up() {
        assert_eq!(summary(0, 0), None);
        assert_eq!(summary(1, 0).unwrap().1, "1 item ready");
        assert_eq!(summary(0, 2).unwrap().1, "2 items failed. Open Officina to see why.");
        assert_eq!(summary(3, 1).unwrap().1, "3 items ready, 1 item failed");
    }
}
