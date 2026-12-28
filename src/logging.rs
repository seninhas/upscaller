//! Persistent rolling file logging and crash/panic capture for Windows GUI and daemon binaries.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Maximum bytes written to a single active log file before rotating to `.log.1` (`2 MB`).
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// Tail window read from each log file when extracting recent warnings/errors for diagnostics.
const TAIL_READ_BYTES: u64 = 64 * 1024;

/// Maximum characters kept per line in diagnostics output.
const MAX_DIAG_LINE_CHARS: usize = 240;

static INIT: Once = Once::new();

/// Initializes tracing (stderr + rolling `%LOCALAPPDATA%\<app_name>\logs\` file) and installs a crash panic hook.
pub fn init(app_name: &str) {
    let app_name = app_name.to_string();
    INIT.call_once(move || {
        let filter = EnvFilter::try_from_env("OFFICINA_LOG")
            .or_else(|_| EnvFilter::try_from_env("UPSCALER_LOG"))
            .unwrap_or_else(|_| "info".into());

        let dir = log_dir(&app_name);
        let file_path = dir.as_ref().map(|d| d.join(format!("{}.log", app_name.to_ascii_lowercase())));
        let sink = Arc::new(Mutex::new(RollingSink {
            file: file_path.map(|p| RollingFile::new(p, MAX_LOG_BYTES)),
            mirror_stderr: true,
        }));
        let writer = SharedMakeWriter(sink);

        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .with_writer(writer)
            .try_init();

        let prev = std::panic::take_hook();
        let crash_path = dir.map(|d| d.join("crash.log"));
        std::panic::set_hook(Box::new(move |info| {
            if let Some(ref path) = crash_path {
                let thread = std::thread::current();
                let thread_name = thread.name().unwrap_or("<unnamed>");
                let payload = panic_payload(info);
                let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
                let bt = std::backtrace::Backtrace::force_capture().to_string();
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let report = format_panic_report(thread_name, &payload, location.as_deref(), &bt, now);
                let mut file = RollingFile::new(path.clone(), MAX_LOG_BYTES);
                let _ = file.write_all(report.as_bytes());
                let _ = file.flush();
            }
            prev(info);
        }));
    });
}

/// Directory where `<app_name>` stores rolling logs and crash reports.
pub fn log_dir(app_name: &str) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|a| PathBuf::from(a).join(app_name).join("logs"))
}

/// Returns up to `max_lines` recent `WARN`/`ERROR`/`PANIC` log lines with user profile paths scrubbed.
pub fn recent_error_lines(app_name: &str, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Some(dir) = log_dir(app_name) else { return Vec::new() };
    recent_error_lines_in(&dir, &app_name.to_ascii_lowercase(), max_lines)
}

fn recent_error_lines_in(dir: &Path, app_lower: &str, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for path in [dir.join(format!("{app_lower}.log")), dir.join("crash.log")] {
        if let Ok(tail) = read_tail(&path, TAIL_READ_BYTES) {
            for raw in tail.lines() {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.contains("WARN") || trimmed.contains("ERROR") || trimmed.contains("PANIC") {
                    lines.push(scrub_log_line(trimmed));
                }
            }
        }
    }
    if lines.len() > max_lines {
        let drop_n = lines.len() - max_lines;
        lines.drain(..drop_n);
    }
    lines
}

fn read_tail(path: &Path, max_bytes: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let truncated = len > max_bytes;
    if truncated {
        file.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated
        && let Some(pos) = text.find('\n')
    {
        text.drain(..=pos);
    }
    Ok(text)
}

/// Scrubs Windows user profile paths (`C:\Users\<username>` -> `C:\Users\<USER>`) and strips
/// anything after sensitive user-content or credential path fragments.
pub fn scrub_log_line(line: &str) -> String {
    let mut out = scrub_user_segments(line);

    // Strip everything after sensitive path/query fragments so diagnostics stay 100% privacy-safe.
    const SENSITIVE_FRAGMENTS: &[&str] = &[
        "\\pictures\\",
        "/pictures/",
        "\\videos\\",
        "/videos/",
        "\\documents\\",
        "/documents/",
        "\\desktop\\",
        "/desktop/",
        "\\downloads\\",
        "/downloads/",
        "\\private\\",
        "/private/",
        "\\onedrive",
        "/onedrive",
        "?token=",
        "&token=",
        "?key=",
        "&key=",
        "?sig=",
        "&sig=",
        "?auth=",
        "&auth=",
        "bearer ",
    ];

    let lower = out.to_ascii_lowercase();
    let mut earliest: Option<usize> = None;
    for frag in SENSITIVE_FRAGMENTS {
        if let Some(pos) = lower.find(frag) {
            let cut = pos + frag.len();
            earliest = Some(earliest.map_or(cut, |cur| cur.min(cut)));
        }
    }
    if let Some(cut) = earliest {
        out.truncate(cut);
        out.push_str("<REDACTED>");
    }

    if out.chars().count() > MAX_DIAG_LINE_CHARS {
        let mut clipped: String = out.chars().take(MAX_DIAG_LINE_CHARS - 1).collect();
        clipped.push('…');
        out = clipped;
    }
    out
}

fn scrub_user_segments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let next_bs = lower.find("\\users\\");
        let next_fs = lower.find("/users/");
        let found = match (next_bs, next_fs) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(pos) = found else {
            out.push_str(rest);
            break;
        };
        let prefix_end = pos + 7; // len("\\users\\") == len("/users/") == 7
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        let seg_end = after
            .find(['\\', '/', ' ', '\t', '"', '\'', ')', ']', ',', ';', ':'])
            .unwrap_or(after.len());
        if seg_end > 0 {
            out.push_str("<USER>");
        }
        rest = &after[seg_end..];
    }
    out
}

fn panic_payload(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Formats a timestamped crash report written to `crash.log`.
pub fn format_panic_report(thread_name: &str, payload: &str, location: Option<&str>, backtrace: &str, unix_secs: u64) -> String {
    let ts = format_utc(unix_secs);
    let loc = location.unwrap_or("<unknown>");
    let mut out = format!("{ts} PANIC [thread={thread_name}] at {loc}: {payload}\n");
    if !backtrace.trim().is_empty() {
        out.push_str(backtrace);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Formats Unix epoch seconds as an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
fn format_utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Append-only file writer that rotates `<path>` -> `<path>.1` once `max_bytes` is exceeded.
struct RollingFile {
    path: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    written: u64,
}

impl RollingFile {
    fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self { path, max_bytes: max_bytes.max(1), file: None, written: 0 }
    }

    fn backup_path(&self) -> PathBuf {
        let mut os = self.path.as_os_str().to_os_string();
        os.push(".1");
        PathBuf::from(os)
    }

    fn ensure_open(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.written = file.metadata().map_or(0, |m| m.len());
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        let backup = self.backup_path();
        if backup.exists() {
            let _ = fs::remove_file(&backup);
        }
        if self.path.exists() {
            fs::rename(&self.path, &backup)?;
        }
        let file = OpenOptions::new().create(true).write(true).truncate(true).open(&self.path)?;
        self.written = 0;
        self.file = Some(file);
        Ok(())
    }
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.ensure_open()?;
        if self.written > 0 && self.written.saturating_add(buf.len() as u64) > self.max_bytes {
            self.rotate()?;
        }
        let n = self.file.as_mut().expect("log file open").write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

struct RollingSink {
    file: Option<RollingFile>,
    mirror_stderr: bool,
}

impl Write for RollingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(f) = self.file.as_mut() {
            let _ = f.write_all(buf);
        }
        if self.mirror_stderr {
            let _ = io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
        if self.mirror_stderr {
            let _ = io::stderr().flush();
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SharedMakeWriter(Arc<Mutex<RollingSink>>);

struct SharedWriter(Arc<Mutex<RollingSink>>);

impl<'a> MakeWriter<'a> for SharedMakeWriter {
    type Writer = SharedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedWriter(self.0.clone())
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut sink) = self.0.lock() {
            sink.write(buf)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut sink) = self.0.lock() {
            sink.flush()
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("upscaler-logging-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rolling_file_rotates_at_byte_limit_and_overwrites_backup() {
        let dir = temp_dir("rotate");
        let log_path = dir.join("cubiculum.log");
        let bak_path = dir.join("cubiculum.log.1");
        let mut rf = RollingFile::new(log_path.clone(), 40);

        rf.write_all(b"first-line-01234567890123456789\n").unwrap(); // 32 bytes
        rf.flush().unwrap();
        assert!(log_path.is_file());
        assert!(!bak_path.exists());

        // Second write pushes past 40 bytes -> rotates first line into `.log.1`.
        rf.write_all(b"second-line-0123456789\n").unwrap(); // 23 bytes
        rf.flush().unwrap();
        assert_eq!(fs::read_to_string(&bak_path).unwrap(), "first-line-01234567890123456789\n");
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "second-line-0123456789\n");

        // Third write pushes past 40 bytes again -> overwrites `.log.1` with second line.
        rf.write_all(b"third-line-01234567890123456789\n").unwrap(); // 32 bytes
        rf.flush().unwrap();
        assert_eq!(fs::read_to_string(&bak_path).unwrap(), "second-line-0123456789\n");
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "third-line-01234567890123456789\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_panic_report_includes_timestamp_thread_location_and_backtrace() {
        let report = format_panic_report("cubiculum-work", "index out of bounds", Some("src/main.rs:42:5"), "  0: backtrace_frame\n", 1_700_000_000);
        assert!(report.starts_with("2023-11-14T22:13:20Z PANIC [thread=cubiculum-work] at src/main.rs:42:5: index out of bounds\n"), "{report}");
        assert!(report.contains("0: backtrace_frame"), "{report}");
    }

    #[test]
    fn scrub_log_line_redacts_windows_usernames_and_sensitive_fragments() {
        let line1 = r"2026-01-01T00:00:00Z WARN could not open c:\users\AliceSmith\AppData\Local\Cubiculum\settings.json";
        let s1 = scrub_log_line(line1);
        assert!(s1.contains(r"c:\users\<USER>\AppData\Local\Cubiculum\settings.json"), "{s1}");
        assert!(!s1.contains("AliceSmith"), "{s1}");

        let line2 = r"2026-01-01T00:00:00Z ERROR missing file C:\Users\SecretPersonName\Pictures\SecretVault\my photo.png";
        let s2 = scrub_log_line(line2);
        assert!(s2.contains(r"C:\Users\<USER>\Pictures\<REDACTED>"), "{s2}");
        assert!(!s2.contains("SecretPersonName"), "{s2}");
        assert!(!s2.contains("SecretVault"), "{s2}");
        assert!(!s2.contains("my photo"), "{s2}");

        let line3 = "2026-01-01T00:00:00Z WARN fetch failed https://example.com/a.png?token=SECRET_TOKEN_XYZ";
        let s3 = scrub_log_line(line3);
        assert!(s3.contains("?token=<REDACTED>"), "{s3}");
        assert!(!s3.contains("SECRET_TOKEN_XYZ"), "{s3}");

        let line4 = "2026-01-01T00:00:00Z WARN private path C:/Users/Bob/Private/secret_img.png";
        let s4 = scrub_log_line(line4);
        assert!(s4.contains("C:/Users/<USER>/Private/<REDACTED>"), "{s4}");
        assert!(!s4.contains("Bob") && !s4.contains("secret_img"), "{s4}");
    }

    #[test]
    fn recent_error_lines_filters_levels_includes_crash_log_and_respects_limit() {
        let dir = temp_dir("recent");
        fs::write(
            dir.join("cubiculum.log"),
            concat!(
                "2026-01-01T00:00:01Z INFO startup ok\n",
                "2026-01-01T00:00:02Z DEBUG verbose details\n",
                "2026-01-01T00:00:03Z WARN slow disk C:\\Users\\JaneDoe\\AppData\\Local\\Cubiculum\n",
                "2026-01-01T00:00:04Z ERROR failed C:\\Users\\JaneDoe\\Pictures\\Vault\\a.png\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.join("crash.log"),
            "2026-01-01T00:00:05Z PANIC [thread=main] at src/main.rs:10:1: boom\n  0: frame\n",
        )
        .unwrap();

        let all = recent_error_lines_in(&dir, "cubiculum", 10);
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(all[0].contains("WARN") && all[0].contains(r"C:\Users\<USER>\AppData"), "{all:?}");
        assert!(all[1].contains("ERROR") && !all[1].contains("Vault") && !all[1].contains("JaneDoe"), "{all:?}");
        assert!(all[2].contains("PANIC") && all[2].contains("boom"), "{all:?}");

        let capped = recent_error_lines_in(&dir, "cubiculum", 2);
        assert_eq!(capped.len(), 2);
        assert!(capped[0].contains("ERROR"));
        assert!(capped[1].contains("PANIC"));

        let _ = fs::remove_dir_all(&dir);
    }
}
