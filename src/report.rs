//! Self-check reports the Android companion app sends when a phone can't be connected for
//! debugging. Kept as files in `%APPDATA%\Upscaler\phone-reports`, so one that arrived through
//! the background daemon shows in the window app too.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// More than any real report, so a broken phone app can't fill the disk.
pub const MAX_BYTES: u64 = 256 * 1024;
const KEEP: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Fail,
    Warn,
    Ok,
    Info,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fail => "FAIL",
            Self::Warn => "WARN",
            Self::Ok => "OK",
            Self::Info => "INFO",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub title: String,
    pub status: CheckStatus,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneReport {
    pub device: String,
    pub android: String,
    pub app_version: String,
    /// The phone's local time, as text.
    pub made_at: String,
    pub checks: Vec<Check>,
    /// What the bubble did lately, oldest first.
    #[serde(default)]
    pub log: Vec<String>,
}

impl PhoneReport {
    pub fn parse(json: &str) -> Result<Self> {
        let report: Self = serde_json::from_str(json).context("not a phone report")?;
        ensure!(!report.checks.is_empty(), "the report has no checks");
        Ok(report)
    }

    pub fn count(&self, status: CheckStatus) -> usize {
        self.checks.iter().filter(|c| c.status == status).count()
    }

    /// "2 problems, 1 warning", or that all is well.
    pub fn summary(&self) -> String {
        let some = |n: usize, one: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {one}s")),
        };
        let parts: Vec<String> = [some(self.count(CheckStatus::Fail), "problem"), some(self.count(CheckStatus::Warn), "warning")].into_iter().flatten().collect();
        if parts.is_empty() { "No problems found".into() } else { parts.join(", ") }
    }

    /// The whole report as text, to copy.
    pub fn to_text(&self) -> String {
        let mut out = format!("Upscaler phone check: {}\n{} | {} | app {} | {}\n\n", self.summary(), self.device, self.android, self.app_version, self.made_at);
        for c in &self.checks {
            out += &format!("[{}] {}: {}\n", c.status.label(), c.title, c.detail.replace('\n', "\n       "));
        }
        if !self.log.is_empty() {
            out += "\nRecent events\n";
            for line in &self.log {
                out += line;
                out.push('\n');
            }
        }
        out
    }
}

pub fn dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join("phone-reports"))
}

/// The report files in `dir`, oldest first.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("phone-report-") && n.ends_with(".json")))
        .collect();
    found.sort();
    found
}

/// Saves a report, keeping only the latest few.
pub fn save(dir: &Path, report: &PhoneReport) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let path = dir.join(format!("phone-report-{stamp:015}.json"));
    std::fs::write(&path, serde_json::to_vec_pretty(report)?).with_context(|| format!("writing {}", path.display()))?;
    let all = files(dir);
    for old in &all[..all.len().saturating_sub(KEEP)] {
        let _ = std::fs::remove_file(old);
    }
    Ok(path)
}

pub fn latest(dir: &Path) -> Option<PhoneReport> {
    files(dir).iter().rev().find_map(|p| PhoneReport::parse(&std::fs::read_to_string(p).ok()?).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(made_at: &str) -> PhoneReport {
        PhoneReport::parse(&format!(
            r#"{{"device":"Test Phone","android":"16","app_version":"0.1.0","made_at":"{made_at}","future_field":1,
            "checks":[{{"title":"Wi-Fi","status":"ok","detail":"on"}},{{"title":"Battery","status":"warn","detail":"limited"}},{{"title":"Panel","status":"fail"}},{{"title":"Queue","status":"info"}}]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn reports_are_summed_up_and_readable_as_text() {
        let r = report("now");
        assert_eq!(r.summary(), "1 problem, 1 warning");
        assert!(r.to_text().contains("[WARN] Battery: limited"));
        assert!(PhoneReport::parse("{}").is_err());
        assert!(PhoneReport::parse(r#"{"device":"a","android":"b","app_version":"c","made_at":"d","checks":[]}"#).is_err());
    }

    #[test]
    fn only_the_latest_reports_are_kept() {
        let dir = std::env::temp_dir().join(format!("upscaler-reports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(latest(&dir), None);
        for i in 0..KEEP + 3 {
            save(&dir, &report(&i.to_string())).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::fs::write(dir.join("other.json"), "keep me").unwrap();
        assert_eq!(files(&dir).len(), KEEP);
        assert_eq!(latest(&dir).unwrap().made_at, (KEEP + 2).to_string());
        assert!(dir.join("other.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
