//! Gets FFmpeg for someone who has none: downloads one known build, checks it, and puts
//! `ffmpeg.exe` and `ffprobe.exe` next to the app, where [`crate::tools::Tools::find`] looks.
//!
//! It uses `curl` and `tar`, which are part of Windows, so there is nothing more to build in.
//! The build is fixed, with its checksum: what arrives is exactly what was tried here.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::job::{Cancel, Cancelled, Progress, free_space};
use crate::{tools, units};

pub struct Build {
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    /// How large the two programs are once unpacked.
    pub unpacked: u64,
}

/// The build the README's measurements were made with. A new one needs its size and checksum
/// from the release's page on GitHub.
pub const BUILD: Build = Build {
    url: "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-full_build.zip",
    bytes: 264_268_459,
    sha256: "f9a83be8f97b8989a223a15e4af234accd0842bacf7c126af5a3aae759785e48",
    unpacked: 461_941_248,
};

const PROGRAMS: [&str; 2] = ["ffprobe.exe", "ffmpeg.exe"]; // FFmpeg last: finding it means both are there.
const WORK: &str = "ffmpeg.partial";
const ZIP: &str = "ffmpeg.zip";

/// Where the programs go: the folder this app is in.
pub fn folder() -> Result<PathBuf> {
    let me = std::env::current_exe().context("finding the app's folder")?;
    Ok(me.parent().context("finding the app's folder")?.to_path_buf())
}

/// Leaves both programs in `folder`, or, if it fails or is cancelled, nothing.
pub fn install(build: &Build, folder: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let needed = build.bytes + build.unpacked;
    if let Some(free) = free_space(folder).filter(|&free| free < needed) {
        bail!("Not enough space in {}: this needs {}, and {} is free.", folder.display(), units::bytes(needed), units::bytes(free));
    }
    let work = folder.join(WORK);
    let cannot_write = || format!("The app can't write to {}. Move the app to a folder of your own, such as Documents, and try again.", folder.display());
    std::fs::create_dir_all(&work).with_context(cannot_write)?;
    let lock = std::fs::File::create(work.join("lock")).with_context(cannot_write)?;
    if lock.try_lock().is_err() {
        bail!("Another window is downloading FFmpeg already. Check again when it is done.");
    }
    let result = fetch(build, folder, &work, cancel, report);
    drop(lock);
    remove_dir_when_free(&work);
    result
}

fn fetch(build: &Build, folder: &Path, work: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let zip = work.join(ZIP);
    let started = Instant::now();
    // Names without folders, as the folder's own name may have letters these programs trip over.
    let mut curl = windows_tool("curl.exe", work);
    curl.args(["-q", "--fail", "--silent", "--show-error", "--location", "--proto-redir", "=https", "--ssl-revoke-best-effort"])
        .args(["--retry", "3", "--connect-timeout", "20", "--speed-limit", "1000", "--speed-time", "60", "--output", ZIP, build.url]);
    run(curl, cancel, &mut || {
        let have = std::fs::metadata(&zip).map_or(0, |m| m.len());
        let fraction = (have as f64 / build.bytes as f64).min(1.0);
        let spent = started.elapsed().as_secs_f64();
        let eta = (fraction > 0.01 && spent > 2.0).then(|| Duration::from_secs_f64(spent * (1.0 - fraction) / fraction));
        report(Progress { stage: "Downloading FFmpeg".into(), fraction: Some(fraction as f32), eta, ..Default::default() });
    })
    .context("The download failed")?;

    report(Progress { stage: "Checking the download".into(), ..Default::default() });
    if checksum(&zip, cancel)? != build.sha256 {
        bail!("The download isn't the file it should be, so it was thrown away. Try again.");
    }
    report(Progress { stage: "Unpacking".into(), ..Default::default() });
    let mut tar = windows_tool("tar.exe", work);
    tar.args(["-xf", ZIP, "--strip-components", "2"]).args(PROGRAMS.map(|p| format!("*/bin/{p}")));
    run(tar, cancel, &mut || {}).context("Unpacking FFmpeg failed")?;
    for p in PROGRAMS {
        move_into_place(&work.join(p), &folder.join(p))?;
    }
    Ok(())
}

/// The copy that comes with Windows: another `tar` on `PATH` may not read zip files.
pub(crate) fn windows_tool(name: &str, folder: &Path) -> Command {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut cmd = tools::command(&Path::new(&root).join("System32").join(name));
    cmd.current_dir(folder).stdout(Stdio::null()).stderr(Stdio::piped());
    cmd
}

pub(crate) fn run(mut cmd: Command, cancel: &Cancel, every_moment: &mut dyn FnMut()) -> Result<()> {
    let name = Path::new(cmd.get_program()).display().to_string();
    let mut child = cmd.spawn().with_context(|| format!("starting {name}"))?;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Cancelled.into());
        }
        every_moment();
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        let mut said = Vec::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_end(&mut said);
        }
        bail!("{}", String::from_utf8_lossy(&said).trim());
    }
    Ok(())
}

pub(crate) fn checksum(file: &Path, cancel: &Cancel) -> Result<String> {
    let mut from = std::fs::File::open(file).context("reading the download")?;
    let (mut hash, mut buffer) = (Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        match from.read(&mut buffer).context("reading the download")? {
            0 => break,
            n => hash.update(&buffer[..n]),
        }
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// A virus scanner may hold on to a new program for a moment.
pub(crate) fn move_into_place(from: &Path, to: &Path) -> Result<()> {
    let mut tries = 0;
    while let Err(e) = std::fs::rename(from, to) {
        tries += 1;
        if tries == 20 {
            return Err(e).with_context(|| format!("putting {} in place", to.display()));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

/// Removes a temporary work folder, retrying briefly in case Windows Defender or a child process
/// still holds a handle open.
pub(crate) fn remove_dir_when_free(dir: &Path) {
    let since = Instant::now();
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if !dir.exists() => {
                let _ = e;
                return;
            }
            Err(e) if since.elapsed() >= Duration::from_secs(5) => {
                tracing::warn!("could not remove {}: {e}", dir.display());
                return;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A stand-in for the real zip: the same layout, with two small files as the programs.
    fn stand_in(dir: &Path) -> Build {
        let bin = dir.join("ffmpeg-1-full_build").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for p in ["ffmpeg.exe", "ffprobe.exe", "ffplay.exe"] {
            std::fs::write(bin.join(p), format!("this is {p}")).unwrap();
        }
        let mut tar = windows_tool("tar.exe", dir);
        tar.args(["-a", "-cf", "made.zip", "ffmpeg-1-full_build"]);
        run(tar, &Cancel::default(), &mut || {}).unwrap();
        let zip = dir.join("made.zip");
        let url = format!("file:///{}", zip.display().to_string().replace('\\', "/"));
        Build { url: url.leak(), bytes: std::fs::metadata(&zip).unwrap().len(), sha256: checksum(&zip, &Cancel::default()).unwrap().leak(), unpacked: 100 }
    }

    fn fresh(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("upscaler-ffmpeg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = dir.join("The app, möve it");
        std::fs::create_dir_all(&app).unwrap();
        (dir, app)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut all: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        all.sort();
        all
    }

    #[test]
    fn puts_both_programs_next_to_the_app_and_nothing_else() {
        let (dir, app) = fresh("good");
        let build = stand_in(&dir);
        std::fs::create_dir_all(app.join(WORK)).unwrap(); // Left by a crash.
        std::fs::write(app.join(WORK).join(ZIP), "half").unwrap();
        let mut stages = Vec::new();
        install(&build, &app, &Cancel::default(), &mut |p| stages.push(p.stage)).unwrap();
        assert_eq!(names(&app), ["ffmpeg.exe", "ffprobe.exe"]);
        assert_eq!(std::fs::read_to_string(app.join("ffprobe.exe")).unwrap(), "this is ffprobe.exe");
        assert_eq!(stages.last().unwrap(), "Unpacking");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_wrong_missing_or_cancelled_download_leaves_nothing() {
        let (dir, app) = fresh("bad");
        let good = stand_in(&dir);
        let wrong = Build { sha256: BUILD.sha256, ..good };
        let e = install(&wrong, &app, &Cancel::default(), &mut |_| {}).unwrap_err();
        assert!(e.to_string().contains("isn't the file it should be"), "{e:#}");
        let missing = Build { url: "file:///C:/no/such/file.zip", ..wrong };
        let e = install(&missing, &app, &Cancel::default(), &mut |_| {}).unwrap_err();
        assert!(e.to_string().contains("The download failed"), "{e:#}");
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(install(&wrong, &app, &cancel, &mut |_| {}).is_err());
        let huge = Build { unpacked: u64::MAX / 2, ..wrong };
        let e = install(&huge, &app, &Cancel::default(), &mut |_| {}).unwrap_err();
        assert!(e.to_string().contains("Not enough space"), "{e:#}");
        assert!(names(&app).is_empty(), "{:?}", names(&app));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn two_windows_do_not_download_at_once() {
        let (dir, app) = fresh("two");
        let build = stand_in(&dir);
        std::fs::create_dir_all(app.join(WORK)).unwrap();
        let other = std::fs::File::create(app.join(WORK).join("lock")).unwrap();
        other.try_lock().unwrap();
        let e = install(&build, &app, &Cancel::default(), &mut |_| {}).unwrap_err();
        assert!(e.to_string().contains("Another window"), "{e:#}");
        drop(other);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
