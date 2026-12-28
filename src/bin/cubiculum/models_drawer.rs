//! Contextual Models & Updates drawer powered by [`upscaler::models`].
//!
//! Displays curated and locally discovered models grouped by functional [`Slot`], pre-flight RAM
//! eligibility LEDs, license badges, safe resumable downloads with optional `.bak` backups, and
//! on-demand local ComfyUI folder + LoRA compatibility scanning.

use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, Margin, RichText, Stroke};

use upscaler::comfy::Comfy;
use upscaler::face;
use upscaler::job::{Cancel, Cancelled};
use upscaler::models::{self, DownloadProgress, LocalScan, ModelEntry, ModelPrefs, ModelStatus, Registry, Slot, SlotModel};
use upscaler::tools::Tools;
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, ACCENT_SOFT, BAD, BORDER, DIVIDER, GOOD, RADIUS, SURFACE, TEXT, WARN, WEAK};
use upscaler::units;

use crate::{App, Msg};

/// Active model download/update job inside the drawer.
pub struct Downloading {
    pub slot: Slot,
    pub model_id: String,
    pub label: String,
    pub cancel: Cancel,
    pub progress: DownloadProgress,
    pub since: Instant,
}

/// Persistent UI state for the Models & Updates drawer.
pub struct DrawerState {
    pub open: bool,
    pub keep_backup: bool,
    pub slot_filter: Option<Slot>,
    pub registry: Option<Registry>,
    pub local_scan: Option<LocalScan>,
    pub scanning: bool,
    pub downloading: Option<Downloading>,
    pub note: Option<String>,
    pub error: Option<String>,
}

impl Default for DrawerState {
    fn default() -> Self {
        Self {
            open: false,
            keep_backup: true,
            slot_filter: None,
            registry: None,
            local_scan: None,
            scanning: false,
            downloading: None,
            note: None,
            error: None,
        }
    }
}

impl DrawerState {
    /// Recomputes the contextual model inventory from the current ComfyUI and Tools probes.
    pub fn refresh(&mut self, comfy: Option<&Comfy>, tools: Option<&Tools>) {
        self.registry = Some(models::inventory(comfy, tools));
    }

    /// Opens the drawer, optionally focused on a specific contextual [`Slot`].
    pub fn open_for(&mut self, slot: Option<Slot>, comfy: Option<&Comfy>, tools: Option<&Tools>) {
        self.open = true;
        self.slot_filter = slot;
        self.error = None;
        self.refresh(comfy, tools);
    }

    pub fn cancel_download(&self) {
        if let Some(d) = &self.downloading {
            d.cancel.cancel();
        }
    }
}

/// Launches a background scan of ComfyUI's local model and LoRA folders.
pub fn scan_local(app: &mut App) {
    app.models_drawer.error = None;
    app.models_drawer.note = None;
    app.find_programs();
    let Some(comfy) = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).cloned() else {
        app.models_drawer.refresh(None, app.tools.as_ref().and_then(|r| r.as_ref().ok()));
        return;
    };
    let active_file = app
        .models_drawer
        .registry
        .as_ref()
        .and_then(|r| r.active_for(app.active_slot()))
        .map(|m| m.filename.clone());
    app.models_drawer.scanning = true;
    app.spawn(move |tx| {
        let scan = models::scan_local(&comfy, active_file.as_deref());
        let _ = tx.send(Msg::LocalScanned(Box::new(scan)));
    });
}

/// Starts a safe resumable download/update for a curated model on a background thread.
pub fn start_download(app: &mut App, slot: Slot, model_id: &str) {
    if app.models_drawer.downloading.is_some() {
        return;
    }
    let Some(entry) = models::find_curated(slot, model_id) else {
        app.models_drawer.error = Some(format!("No curated download source is registered for '{model_id}'."));
        return;
    };
    app.models_drawer.error = None;
    app.models_drawer.note = None;

    let cancel = Cancel::default();
    let keep_backup = app.models_drawer.keep_backup;
    let label = entry.label.to_string();
    app.models_drawer.downloading = Some(Downloading {
        slot,
        model_id: entry.id.to_string(),
        label: label.clone(),
        cancel: cancel.clone(),
        progress: DownloadProgress { bytes_done: 0, bytes_total: Some(entry.size_mb * 1024 * 1024), stage: format!("Starting {label}") },
        since: Instant::now(),
    });

    // Special case: ONNX face restoration models install into Upscaler's `models/` directory.
    if entry.id == "yunet+gfpgan-1.4" {
        let configured = (!app.config.models.as_os_str().is_empty()).then(|| app.config.models.clone());
        let ctx = app.ctx.clone();
        app.spawn(move |tx| {
            let result = (|| -> anyhow::Result<PathBuf> {
                let dir = match configured {
                    Some(p) => face::models_dir_for(&p)?,
                    None => face::default_models_dir()?,
                };
                face::install(&dir, &cancel, &mut |p| {
                    let total = face::INSTALL_BYTES;
                    let done = p.fraction.map_or(0, |f| (f64::from(f) * total as f64) as u64);
                    let _ = tx.send(Msg::ModelDownloadProgress(DownloadProgress {
                        bytes_done: done,
                        bytes_total: Some(total),
                        stage: p.stage,
                    }));
                    ctx.request_repaint();
                })?;
                Ok(dir)
            })();
            let out = match result {
                Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
                r => Some(r.map_err(|e| format!("{e:#}"))),
            };
            let _ = tx.send(Msg::ModelDownloadDone(out));
        });
        return;
    }

    let Some(comfy) = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).cloned() else {
        app.models_drawer.downloading = None;
        app.models_drawer.error = Some("ComfyUI was not found. Configure ComfyUI in Settings first.".into());
        return;
    };

    let ctx = app.ctx.clone();
    app.spawn(move |tx| {
        let result = download_entry_with_companions(&comfy, entry, keep_backup, &cancel, &mut |p| {
            let _ = tx.send(Msg::ModelDownloadProgress(p));
            ctx.request_repaint();
        });
        let out = match result {
            Err(e) if e.is::<Cancelled>() || cancel.is_cancelled() => None,
            r => Some(r.map_err(|e| format!("{e:#}"))),
        };
        let _ = tx.send(Msg::ModelDownloadDone(out));
    });
}

fn download_entry_with_companions(
    comfy: &Comfy,
    entry: &'static ModelEntry,
    keep_backup: bool,
    cancel: &Cancel,
    report: &mut dyn FnMut(DownloadProgress),
) -> anyhow::Result<PathBuf> {
    let dest = models::download(comfy, entry, keep_backup, cancel, report)?;
    for comp in models::companion_files(entry.id) {
        let comp_dest = comfy.models.join(comp.subfolder).join(comp.filename);
        if !comp_dest.is_file() {
            models::download_to(comp.url, &comp_dest, None, keep_backup, cancel, report)?;
        }
    }
    Ok(dest)
}

/// Renders the Models & Updates modal drawer when `app.models_drawer.open` is `true`.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    if !app.models_drawer.open {
        return;
    }
    if app.models_drawer.registry.is_none() {
        let comfy = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
        let tools = app.tools.as_ref().and_then(|r| r.as_ref().ok());
        app.models_drawer.refresh(comfy, tools);
    }

    let mut close = false;
    let mut trigger_scan = false;
    let mut trigger_free_gpu = false;
    let mut trigger_copy_diag = false;
    let mut trigger_open_logs = false;
    let mut trigger_download: Option<(Slot, String)> = None;
    let mut trigger_pin: Option<(Slot, String)> = None;
    let mut trigger_cancel = false;
    let is_busy_working = app.is_busy_working();

    let modal = egui::Modal::new(egui::Id::unique("models-drawer")).show(ui.ctx(), |ui| {
        ui.set_width(720.0);
        let max_h = (ui.ctx().content_rect().height() * 0.80).clamp(380.0, 740.0);

        // Header bar
        ui.horizontal(|ui| {
            ui.label(theme::strong("MODELS & UPDATES", 15.0));
            if let Some(reg) = &app.models_drawer.registry {
                let free_gb = reg.available_ram_mb as f64 / 1024.0;
                let total_gb = reg.total_ram_mb as f64 / 1024.0;
                let ram_col = if reg.available_ram_mb >= upscaler::vram::HIGH_RAM_MODEL_MIN_MB { GOOD } else { WARN };
                theme::pill(ui, format!("RAM {free_gb:.1} / {total_gb:.0} GB FREE"), ram_col);
                if let Some(ver) = &reg.comfyui_version {
                    let ver_col = if reg.comfyui_warning.is_some() { WARN } else { GOOD };
                    theme::pill(ui, format!("COMFYUI {ver}"), ver_col);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, "×").on_hover_text("Close (Esc)").clicked() {
                    close = true;
                }
            });
        });

        // ComfyUI version warning banner
        if let Some(warn) = app
            .models_drawer
            .registry
            .as_ref()
            .and_then(|r| r.comfyui_warning.clone())
            .or_else(upscaler::comfy::version_warning)
        {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(Color32::from_rgb(46, 34, 14))
                .stroke(Stroke::new(1.0, WARN))
                .corner_radius(RADIUS)
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(warn).color(WARN).size(11.5));
                });
        }

        ui.add_space(6.0);

        // Controls toolbar: backup toggle + GPU memory / diagnostics + Scan button
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut app.models_drawer.keep_backup, RichText::new("Keep previous version (.bak)").size(12.0))
                .on_hover_text("Renames an existing weight file to .bak before atomically moving an updated download into place.");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let scanning = app.models_drawer.scanning;
                let btn_lbl = if scanning { "SCANNING…" } else { "SCAN LOCAL MODELS" };
                if ui.add_enabled(!scanning, theme::micro_button(btn_lbl)).on_hover_text("Rescan ComfyUI model folders and check LoRA layer compatibility").clicked() {
                    trigger_scan = true;
                }
                if theme::micro_btn(ui, "OPEN LOGS")
                    .on_hover_text("Open Cubiculum's rolling logs folder in Explorer")
                    .clicked()
                {
                    trigger_open_logs = true;
                }
                if theme::micro_btn(ui, "COPY DIAGNOSTICS")
                    .on_hover_text("Copy a privacy-safe system health summary (no prompts, file names, or paths) to the clipboard")
                    .clicked()
                {
                    trigger_copy_diag = true;
                }
                if ui
                    .add_enabled(!is_busy_working, theme::micro_button("FREE GPU MEMORY"))
                    .on_hover_text("Unload cached ONNX sessions and ComfyUI models from VRAM")
                    .on_disabled_hover_text("Wait until active work finishes before unloading GPU memory")
                    .clicked()
                {
                    trigger_free_gpu = true;
                }
            });
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if theme::pill_button(ui, "ALL SLOTS", ACCENT, app.models_drawer.slot_filter.is_none()).clicked() {
                app.models_drawer.slot_filter = None;
            }
            for slot in Slot::ALL {
                let on = app.models_drawer.slot_filter == Some(slot);
                if theme::pill_button(ui, slot.label().to_uppercase(), ACCENT, on).clicked() {
                    app.models_drawer.slot_filter = Some(slot);
                }
            }
        });

        // Active download banner
        if let Some(dl) = &app.models_drawer.downloading {
            ui.add_space(6.0);
            egui::Frame::new()
                .fill(ACCENT_SOFT)
                .stroke(Stroke::new(1.0, ACCENT))
                .corner_radius(RADIUS)
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let done_txt = units::bytes(dl.progress.bytes_done);
                        let total_txt = dl.progress.bytes_total.map(|t| format!(" / {}", units::bytes(t))).unwrap_or_default();
                        let stage = if dl.cancel.is_cancelled() { "Stopping download…".to_string() } else { format!("{} · {done_txt}{total_txt}", dl.progress.stage) };
                        ui.label(theme::mono(stage, 11.0, TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::micro_btn(ui, "CANCEL").clicked() {
                                trigger_cancel = true;
                            }
                        });
                    });
                    let frac = dl.progress.bytes_total.filter(|&t| t > 0).map(|t| (dl.progress.bytes_done as f32 / t as f32).clamp(0.0, 1.0));
                    theme::progress(ui, frac, 4.0);
                });
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        }

        if let Some(note) = &app.models_drawer.note {
            ui.add_space(4.0);
            ui.label(RichText::new(note).color(GOOD).size(11.5));
        }
        if let Some(err) = &app.models_drawer.error {
            ui.add_space(4.0);
            ui.label(RichText::new(err).color(BAD).size(11.5));
        }

        ui.add_space(6.0);
        ui.separator();

        // Scrollable catalog grouped by Slot
        let scroll_h = (max_h - 150.0).max(220.0);
        egui::ScrollArea::vertical().max_height(scroll_h).auto_shrink([false, false]).show(ui, |ui| {
            if let Some(reg) = app.models_drawer.registry.clone() {
                let slots: Vec<Slot> = match app.models_drawer.slot_filter {
                    Some(s) => vec![s],
                    None => Slot::ALL.to_vec(),
                };
                for slot in slots {
                    let entries = reg.for_slot(slot);
                    if entries.is_empty() {
                        continue;
                    }
                    ui.add_space(6.0);
                    let installed_count = entries.iter().filter(|m| m.status == ModelStatus::Installed).count();
                    theme::spec_header(ui, slot.label(), &format!("{installed_count} / {} INSTALLED", entries.len()));
                    ui.add_space(3.0);
                    for m in entries {
                        let busy = app.models_drawer.downloading.is_some();
                        model_card(ui, m, busy, &mut trigger_pin, &mut trigger_download);
                        ui.add_space(4.0);
                    }
                }
            }

            // Local scan summary
            if let Some(scan) = &app.models_drawer.local_scan {
                ui.add_space(8.0);
                egui::CollapsingHeader::new(theme::mono(
                    format!(
                        "LOCAL SCAN  ({} DIFFUSION · {} CKPT · {} ENCODERS · {} LORAS)",
                        scan.diffusion_models.len(),
                        scan.checkpoints.len(),
                        scan.text_encoders.len(),
                        scan.loras.len()
                    ),
                    10.5,
                    TEXT,
                ))
                .default_open(true)
                .show(ui, |ui| {
                    let usable_loras = scan.loras.iter().filter(|l| l.usable).count();
                    ui.label(theme::weak(format!("LoRAs compatible with active model: {usable_loras} of {}", scan.loras.len())).size(11.5));
                    for l in scan.loras.iter().take(20) {
                        let col = if l.usable { GOOD } else { WEAK };
                        ui.horizontal(|ui| {
                            ui.label(theme::mono(if l.usable { "●" } else { "○" }, 10.0, col));
                            ui.label(theme::mono(&l.name, 10.5, TEXT));
                            ui.label(theme::mono(format!("{}/{} layers", l.fits, l.layers), 10.0, col));
                        });
                    }
                });
            }
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(theme::weak("Downloads resume automatically and verify SHA-256 or safetensors headers before replacing weights.").size(11.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::secondary(ui, "Close").clicked() {
                    close = true;
                }
            });
        });
    });

    if trigger_cancel {
        app.models_drawer.cancel_download();
    }
    if trigger_free_gpu {
        app.free_gpu_memory();
    }
    if trigger_copy_diag {
        app.copy_diagnostics(ui.ctx());
    }
    if trigger_open_logs {
        app.open_logs();
    }
    if trigger_scan {
        scan_local(app);
    }
    if let Some((slot, id)) = trigger_pin {
        if let Err(e) = ModelPrefs::pin(slot, &id) {
            app.models_drawer.error = Some(format!("Could not save model preference: {e:#}"));
        } else {
            app.apply_slot_model_selection(slot, &id);
            let comfy = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
            let tools = app.tools.as_ref().and_then(|r| r.as_ref().ok());
            app.models_drawer.refresh(comfy, tools);
        }
    }
    if let Some((slot, id)) = trigger_download {
        start_download(app, slot, &id);
    }
    if close || modal.should_close() {
        app.models_drawer.open = false;
    }
}

fn model_card(
    ui: &mut egui::Ui,
    m: &SlotModel,
    busy: bool,
    trigger_pin: &mut Option<(Slot, String)>,
    trigger_download: &mut Option<(Slot, String)>,
) {
    let border = if m.is_active { ACCENT } else { BORDER };
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // Status LED + label
                let (led_col, status_txt, status_hover) = match m.status {
                    ModelStatus::Installed => (GOOD, "INSTALLED".to_string(), "Installed and ready on this PC".to_string()),
                    ModelStatus::Available => (WEAK, "AVAILABLE".to_string(), "Not installed yet".to_string()),
                    ModelStatus::RamInsufficient { need_mb, have_mb } => (
                        WARN,
                        format!("NEEDS {:.0} GB FREE RAM", need_mb as f64 / 1024.0),
                        format!("Requires {:.1} GB free system RAM; {:.1} GB currently free", need_mb as f64 / 1024.0, have_mb as f64 / 1024.0),
                    ),
                };
                ui.label(theme::mono("●", 11.0, led_col)).on_hover_text(&status_hover);
                ui.label(theme::strong(&m.label, 13.0));
                if m.is_active {
                    theme::pill(ui, "ACTIVE", ACCENT_HI);
                }
                theme::pill(ui, &status_txt, led_col).on_hover_text(status_hover);

                if let Some(mb) = m.size_mb {
                    let size_txt = if mb >= 1024 { format!("{:.1} GB", mb as f64 / 1024.0) } else { format!("{mb} MB") };
                    theme::pill(ui, size_txt, WEAK);
                }
                if !m.license.is_empty() {
                    let lic_col = if m.license.contains("MIT") || m.license.contains("Apache") || m.license.contains("BSD") {
                        GOOD
                    } else if m.license.contains("Non-Commercial") || m.license.contains("Research") {
                        WARN
                    } else {
                        WEAK
                    };
                    theme::pill(ui, &m.license, lic_col);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let can_download = m.url.as_deref().is_some_and(|u| !u.is_empty());
                    if can_download {
                        let ram_ok = !matches!(m.status, ModelStatus::RamInsufficient { .. });
                        let btn_label = if m.status == ModelStatus::Installed { "UPDATE" } else { "DOWNLOAD" };
                        let r = ui.add_enabled(!busy && ram_ok, theme::micro_button(btn_label));
                        let r = if !ram_ok {
                            r.on_disabled_hover_text("Not enough free system RAM for this model")
                        } else if busy {
                            r.on_disabled_hover_text("Another model download is in progress")
                        } else {
                            r.on_hover_text(format!("Download/update {} into {}/", m.filename, m.subfolder))
                        };
                        if r.clicked() {
                            *trigger_download = Some((m.slot, m.id.clone()));
                        }
                    }
                    if m.status == ModelStatus::Installed
                        && !m.is_active
                        && !matches!(m.slot, Slot::Tracker | Slot::Finishing)
                        && theme::micro_btn(ui, "USE").on_hover_text("Pin this model as active for this slot").clicked()
                    {
                        *trigger_pin = Some((m.slot, m.id.clone()));
                    }
                });
            });
            if !m.blurb.is_empty() {
                ui.add_space(2.0);
                ui.label(theme::weak(&m.blurb).size(11.5));
            }
            ui.label(theme::mono(format!("{}/{}", m.subfolder, m.filename), 10.0, DIVIDER.gamma_multiply(2.0)));
        });
}
