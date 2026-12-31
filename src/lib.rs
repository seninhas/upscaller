//! The engine behind both front ends: the window app (`officina-gui`) and the command line
//! (`officina`), as well as `cubiculum` and `officina-daemon`.
//!
//! The flow is the same everywhere:
//! 1. [`tools::Tools::find`] finds FFmpeg, and what runs the AI method on this PC.
//! 2. [`gpu::detect`] names the graphics card and tests which NVENC encoders really work.
//! 3. [`media::Media::probe`] reads the chosen file.
//! 4. [`options::Offer::new`] works out what makes sense for that file on this card.
//! 5. [`job::run`] does the work, reporting [`job::Progress`] and stopping on cancel.

use std::path::{Path, PathBuf};

/// The app's name, in the window title and its folders under `%APPDATA%` and `%LOCALAPPDATA%`.
/// Formerly "Upscaler" (and "Video Upscaler" before images); existing data migrates automatically.
pub const APP_NAME: &str = "Officina";
/// Previous app name, checked for zero-data-loss migration on first run.
pub const LEGACY_APP_NAME: &str = "Upscaler";
/// Android companion app name.
pub const COMPANION_NAME: &str = "Nuntius";

/// Resolves `<base>\<APP_NAME>\<name>`. If that file does not exist yet, checks each folder in
/// `legacy_folders` in order and atomically copies the first existing file into place, leaving
/// the legacy file untouched as a backup.
pub(crate) fn resolve_migrated_file(base: &Path, name: &str, legacy_folders: &[&str]) -> PathBuf {
    let target = base.join(APP_NAME).join(name);
    if target.exists() {
        return target;
    }
    for folder in legacy_folders {
        let legacy = base.join(folder).join(name);
        if legacy.is_file() {
            match std::fs::read(&legacy).and_then(|bytes| prefs::atomic_write(&target, bytes)) {
                Ok(()) => tracing::info!(from = %legacy.display(), to = %target.display(), "migrated legacy data file"),
                Err(e) => tracing::warn!(from = %legacy.display(), to = %target.display(), "could not migrate legacy data file: {e}"),
            }
            break;
        }
    }
    target
}

/// Resolves `%APPDATA%\Officina\<name>`, atomically copying from `%APPDATA%\Upscaler\<name>` if
/// the new file does not exist yet (leaving the legacy file untouched as a backup).
pub fn app_data_file(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA").map(PathBuf::from)?;
    Some(resolve_migrated_file(&base, name, &[LEGACY_APP_NAME]))
}

/// Resolves `%APPDATA%\Officina\<sub>` (for subdirectories such as `phone-reports`).
pub fn app_data_dir_path(sub: &str) -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(APP_NAME).join(sub))
}

/// Resolves `%LOCALAPPDATA%\Officina\<sub>`, reusing `%LOCALAPPDATA%\Upscaler\<sub>` directly
/// when the new folder does not exist yet and the legacy folder already exists (so large caches
/// like `tensorrt-cache` are not duplicated or rebuilt).
pub fn local_cache_dir(sub: &str) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    resolve_local_cache_dir(&base, sub)
}

pub(crate) fn resolve_local_cache_dir(base: &Path, sub: &str) -> PathBuf {
    let target = base.join(APP_NAME).join(sub);
    if !target.exists() {
        let legacy = base.join(LEGACY_APP_NAME).join(sub);
        if legacy.is_dir() {
            return legacy;
        }
    }
    target
}

/// Resolves a sibling executable in the current binary's directory, preferring `primary` and
/// falling back to `legacy` if `primary` is absent and `legacy` exists.
pub fn sibling_exe(primary: &str, legacy: &str) -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(resolve_sibling_exe(&exe, primary, legacy))
}

pub(crate) fn resolve_sibling_exe(current_exe: &Path, primary: &str, legacy: &str) -> PathBuf {
    let first = current_exe.with_file_name(primary);
    if first.is_file() {
        return first;
    }
    let fallback = current_exe.with_file_name(legacy);
    if fallback.is_file() {
        return fallback;
    }
    first
}

pub mod animate;
pub mod archive;
pub mod backup;
pub mod chores;
pub mod client;
pub mod comfy;
pub mod config;
pub mod create;
pub mod edit;
pub mod estimate;
pub mod face;
pub mod fetch;
pub mod gallery_page;
pub mod ffmpeg;
pub mod follow;
pub mod gpu;
pub mod handover;
pub mod hdr;
pub mod image;
pub mod ingest;
pub mod job;
pub mod library;
pub mod logging;
pub mod look;
pub mod make;
pub mod media;
pub mod mkv;
pub mod models;
pub mod news;
pub mod notify;
pub mod old_photo;
pub mod onnx;
pub mod options;
pub mod outbox;
pub mod picture;
pub mod power;
pub mod prefs;
pub mod preset;
pub mod preview;
pub mod queue;
pub mod repair;
pub mod report;
pub mod rewrite;
pub mod server;
pub mod share;
pub mod shell;
pub mod smooth;
pub mod sound;
pub mod studio;
pub mod tools;
pub mod track;
pub mod ui;
pub mod units;
pub mod update;
pub mod upload;
pub mod video_edit;
pub mod vram;
pub mod wake;
pub mod watch;

#[cfg(test)]
mod migration_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("officina-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn migrates_legacy_file_without_touching_backup_or_overwriting_existing() {
        let root = temp_root("migrate");
        let legacy = root.join(LEGACY_APP_NAME).join("companion.toml");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "token = \"0123456789abcdef0123456789abcdef\"\n").unwrap();

        // First call copies legacy -> Officina and keeps legacy intact.
        let resolved = resolve_migrated_file(&root, "companion.toml", &[LEGACY_APP_NAME]);
        assert_eq!(resolved, root.join(APP_NAME).join("companion.toml"));
        assert_eq!(std::fs::read_to_string(&resolved).unwrap(), "token = \"0123456789abcdef0123456789abcdef\"\n");
        assert!(legacy.is_file(), "legacy backup must stay untouched");

        // Modifying Officina's file is never overwritten by legacy on subsequent calls.
        std::fs::write(&resolved, "token = \"newtoken\"\n").unwrap();
        let again = resolve_migrated_file(&root, "companion.toml", &[LEGACY_APP_NAME]);
        assert_eq!(again, resolved);
        assert_eq!(std::fs::read_to_string(&again).unwrap(), "token = \"newtoken\"\n");
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "token = \"0123456789abcdef0123456789abcdef\"\n");

        // Multi-tier fallback: Video Upscaler is used when neither Officina nor Upscaler exists.
        let oldest = root.join("Video Upscaler").join("settings.toml");
        std::fs::create_dir_all(oldest.parent().unwrap()).unwrap();
        std::fs::write(&oldest, "companion_enabled = true\n").unwrap();
        let settings = resolve_migrated_file(&root, "settings.toml", &[LEGACY_APP_NAME, "Video Upscaler"]);
        assert_eq!(settings, root.join(APP_NAME).join("settings.toml"));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "companion_enabled = true\n");
        assert!(oldest.is_file());

        // When neither new nor legacy exists, returns the new target path without creating it.
        let missing = resolve_migrated_file(&root, "fresh.toml", &[LEGACY_APP_NAME]);
        assert_eq!(missing, root.join(APP_NAME).join("fresh.toml"));
        assert!(!missing.exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn local_cache_dir_reuses_existing_legacy_tensorrt_cache() {
        let root = temp_root("cache");
        let fresh = resolve_local_cache_dir(&root, "tensorrt-cache");
        assert_eq!(fresh, root.join(APP_NAME).join("tensorrt-cache"));

        let legacy = root.join(LEGACY_APP_NAME).join("tensorrt-cache");
        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(resolve_local_cache_dir(&root, "tensorrt-cache"), legacy);

        let new_dir = root.join(APP_NAME).join("tensorrt-cache");
        std::fs::create_dir_all(&new_dir).unwrap();
        assert_eq!(resolve_local_cache_dir(&root, "tensorrt-cache"), new_dir);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sibling_exe_prefers_officina_and_falls_back_to_legacy() {
        let root = temp_root("sibling");
        let me = root.join("officina.exe");
        let legacy = root.join("upscaler-daemon.exe");
        let primary = root.join("officina-daemon.exe");

        // Neither exists: returns primary path.
        assert_eq!(resolve_sibling_exe(&me, "officina-daemon.exe", "upscaler-daemon.exe"), primary);
        // Only legacy exists: falls back to legacy.
        std::fs::write(&legacy, b"").unwrap();
        assert_eq!(resolve_sibling_exe(&me, "officina-daemon.exe", "upscaler-daemon.exe"), legacy);
        // Primary exists: prefers primary.
        std::fs::write(&primary, b"").unwrap();
        assert_eq!(resolve_sibling_exe(&me, "officina-daemon.exe", "upscaler-daemon.exe"), primary);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
