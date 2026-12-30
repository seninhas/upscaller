//! Studio chrome: top 3-room header, queue rail, contextual right inspector, ingest status bar,
//! and application modals.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use upscaler::animate::{self, Length, Resolution};
use upscaler::comfy::{LORA_STRENGTH, Lora, LoraFile};
use upscaler::create::{self, Shape};
use upscaler::ingest::IngestSource;
use upscaler::models::{ModelPrefs, ModelStatus, Slot};
use upscaler::rewrite::Tier;
use upscaler::studio::finish::FinishScale;
use upscaler::studio::queue::State;
use upscaler::studio::storyboard::{self, Shot};
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, ACCENT_SOFT, BAD, BORDER, DIVIDER, GOOD, RADIUS, RAISED, SIDEBAR, SURFACE, TEXT, TOP_BAR_HEIGHT, WARN, WARN_SOFT, WEAK, Segment};
use upscaler::video_edit::{self, MAX_CLIP_SECONDS, MIN_CLIP_SECONDS, STRENGTH_RANGE};
use upscaler::{edit, face, studio, units};

use crate::{App, Ask, CAMERA_MOTIONS, Field, IngestDest, Mode, STUDIO_IMAGE_EXTENSIONS, Stage, StudioIntent, TargetKind, name_of, recent_prompts};

const SHORTCUTS_CHEATSHEET: &[(&str, &str)] = &[
    ("Ctrl+1 / 2 / 3", "Switch to Studio, Film Room, or Gallery"),
    ("Ctrl+Enter", "Run or queue active Studio prompt"),
    ("Ctrl+O / Ctrl+V", "Open media file / Paste image or URL"),
    ("Ctrl+C", "Copy active still image to clipboard"),
    ("B", "Toggle Mask Brush on Stage target"),
    ("[ / ]", "Decrease / increase brush size"),
    ("Ctrl+Z / Ctrl+Y", "Undo / redo mask brush stroke"),
    ("F", "Toggle ★ Favorite on active work"),
    ("← / →", "Previous / next visible work"),
    ("Delete", "Move active work to Recycle Bin"),
    ("Space / RMB (hold)", "Flash original image 1:1"),
    ("Esc", "Exit brush / return to Stage target"),
];

fn shortcuts_tooltip_text() -> String {
    let mut out = String::from("KEYBOARD SHORTCUTS\n");
    for (keys, desc) in SHORTCUTS_CHEATSHEET {
        out.push_str(&format!("\n{keys}  —  {desc}"));
    }
    out
}

/// Top-level 3-room header (`STUDIO | FILM ROOM | GALLERY`) + Queue, Models & Settings shortcuts.
pub fn header(ui: &mut egui::Ui, app: &mut App) {
    let mut open_models = false;
    egui::Panel::top("header").frame(theme::top_bar_frame()).exact_size(TOP_BAR_HEIGHT).show(ui, |ui| {
        ui.horizontal_centered(|ui| {
            // Brand mark
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, ACCENT);
            ui.painter().rect_stroke(rect.shrink(5.5), 1, Stroke::new(1.6, Color32::WHITE), egui::StrokeKind::Inside);
            ui.label(theme::strong("CUBICULUM", 14.0));
            ui.add_space(12.0);

            // 3-Room top-level navigation
            let works = app.works.iter().filter(|w| app.s.adult || !w.adult).count();
            for (idx, m) in Mode::ALL.into_iter().enumerate() {
                let on = app.mode == m;
                let text = match m {
                    Mode::Gallery if works > 0 => format!("{} [{works}]", m.label()),
                    _ => m.label().to_string(),
                };
                let b = egui::Button::new(theme::mono(text, 12.0, if on { Color32::WHITE } else { TEXT }))
                    .fill(if on { ACCENT } else { RAISED })
                    .stroke(Stroke::new(1.0, if on { ACCENT_HI } else { BORDER }))
                    .corner_radius(RADIUS)
                    .min_size(Vec2::new(92.0, 28.0));
                let hover = format!("{} (Ctrl+{})", m.blurb(), idx + 1);
                if ui.add(b).on_hover_text(hover).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                    app.switch_mode(m);
                }
            }

            // Right-aligned utilities: Shortcuts + Settings + Models & Updates + Queue toggle
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, "?")
                    .on_hover_text(shortcuts_tooltip_text())
                    .clicked()
                {
                    app.settings_note = None;
                    app.ask = Some(Ask::Settings { force_shortcuts: Some(true) });
                }
                if theme::micro_btn(ui, "SETTINGS").on_hover_text("Output folder, ComfyUI paths, GPU memory, diagnostics, shortcuts, and preferences").clicked() {
                    app.settings_note = None;
                    app.ask = Some(Ask::Settings { force_shortcuts: Some(false) });
                }
                let downloading = app.models_drawer.downloading.is_some();
                let models_lbl = if downloading { "MODELS (DOWNLOADING…)" } else { "MODELS & UPDATES…" };
                if theme::pill_button(ui, models_lbl, if downloading { ACCENT } else { GOOD }, true)
                    .on_hover_text("Inspect installed models, RAM eligibility, LoRA fit, and resumable updates")
                    .clicked()
                {
                    open_models = true;
                }
                let q_count = app.visible_queue_count();
                let q_col = if app.running.is_some() {
                    ACCENT
                } else if q_count > 0 {
                    WARN
                } else {
                    WEAK
                };
                if theme::pill_button(ui, format!("QUEUE [{q_count}]"), q_col, app.queue_rail_open || q_count > 0)
                    .on_hover_text(if app.queue_rail_open { "Collapse the Queue panel to reclaim canvas space" } else { "Show the background job Queue panel" })
                    .clicked()
                {
                    app.queue_rail_open = !app.queue_rail_open;
                }
                if let Some(warn) = upscaler::comfy::version_warning()
                    && theme::pill_button(ui, "COMFYUI < 0.40", WARN, true)
                        .on_hover_text(format!("{warn}\nClick to open Models & Updates"))
                        .clicked()
                {
                    open_models = true;
                }
            });
        });
    });
    if open_models {
        let comfy = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
        let tools = app.tools.as_ref().and_then(|r| r.as_ref().ok());
        let slot = (app.mode == Mode::Studio).then(|| app.active_slot());
        app.models_drawer.open_for(slot, comfy, tools);
    }
}

/// Compact dismissible 1-row industrial banner at the top of Studio when ComfyUI or the active
/// intent's required model slot is not ready.
pub fn readiness_strip(ui: &mut egui::Ui, app: &mut App) {
    if app.readiness_dismissed {
        return;
    }
    let Some((headline, detail)) = app.readiness_issue() else { return };
    let mut open_models = false;
    let mut dismiss = false;
    let frame = egui::Frame::new()
        .fill(WARN_SOFT)
        .inner_margin(Margin::symmetric(12, 5))
        .stroke(Stroke::new(1.0, WARN));
    egui::Panel::top("readiness-strip").frame(frame).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            theme::led(ui, WARN);
            ui.label(theme::mono(headline.to_uppercase(), 10.5, WARN));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if theme::micro_btn(ui, "×").on_hover_text("Dismiss for this session").clicked() {
                    dismiss = true;
                }
                if theme::micro_btn(ui, "MODELS & UPDATES")
                    .on_hover_text("Open Models & Updates to inspect or install required models")
                    .clicked()
                {
                    open_models = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(&detail).color(TEXT).size(11.5)).truncate())
                        .on_hover_text(&detail);
                });
            });
        });
    });
    if open_models {
        let comfy = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
        let tools = app.tools.as_ref().and_then(|r| r.as_ref().ok());
        app.models_drawer.open_for(Some(app.active_slot()), comfy, tools);
    }
    if dismiss {
        app.readiness_dismissed = true;
    }
}

/// Non-blocking global bottom toast bar rendered across all rooms (Studio, Film Room, Gallery)
/// for errors (`app.problem`), universal ingest progress, normalization notes, and URL input.
pub fn ingest_bar(ui: &mut egui::Ui, app: &mut App) {
    let show_problem = app.problem.is_some();
    let show_ingesting = app.ingesting.is_some();
    let show_note = app.ingest_note.is_some();
    let show_url = app.url_input_open;
    if !show_problem && !show_ingesting && !show_note && !show_url {
        return;
    }
    let (stroke_col, fill_col) = if show_problem {
        (BAD, ACCENT_SOFT)
    } else if show_ingesting {
        (ACCENT, ACCENT_SOFT)
    } else {
        (BORDER, SURFACE)
    };
    let frame = egui::Frame::new()
        .fill(fill_col)
        .inner_margin(Margin::symmetric(12, 6))
        .stroke(Stroke::new(1.0, stroke_col));
    egui::Panel::bottom("ingest-toast").frame(frame).show(ui, |ui| {
        if let Some(why) = app.problem.clone() {
            let mut dismiss = false;
            ui.horizontal(|ui| {
                theme::led(ui, BAD);
                ui.label(theme::mono("ERROR", 10.5, BAD));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::micro_btn(ui, "×").on_hover_text("Dismiss error").clicked() {
                        dismiss = true;
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(&why).color(TEXT).size(11.5)).wrap());
                    });
                });
            });
            if dismiss {
                app.problem = None;
            }
        }
        if let Some(ing) = &app.ingesting {
            let mut cancel = false;
            ui.horizontal(|ui| {
                theme::led(ui, ACCENT_HI);
                ui.label(theme::mono("INGEST", 10.5, ACCENT_HI));
                ui.label(theme::mono(format!("{} · {}", ing.stage, units::duration(ing.since.elapsed().as_secs_f64())), 11.0, TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::micro_btn(ui, "CANCEL").clicked() {
                        cancel = true;
                    }
                });
            });
            theme::progress(ui, None, 3.0);
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            if cancel && let Some(ing) = &app.ingesting {
                ing.cancel.cancel();
            }
        }
        if let Some(note) = &app.ingest_note {
            let mut dismiss = false;
            ui.horizontal(|ui| {
                theme::led(ui, GOOD);
                ui.label(theme::mono(&note.text, 11.0, TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::micro_btn(ui, "×").clicked() {
                        dismiss = true;
                    }
                });
            });
            ui.ctx().request_repaint_after(Duration::from_millis(500));
            if dismiss {
                app.ingest_note = None;
            }
        }
        if app.url_input_open {
            let dest = app.url_dest;
            let dest_label = match dest {
                IngestDest::Stage => "LOAD TO STAGE",
                IngestDest::Ref => "ADD TO REFS",
                IngestDest::EndFrame => "SET END FRAME",
                IngestDest::FilmCast(_) => "ADD TO CAST",
            };
            let mut submit_url = false;
            let mut paste_now = false;
            let mut close = false;
            ui.horizontal(|ui| {
                ui.label(theme::mono(dest_label, 10.5, ACCENT_HI));
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut app.url_input)
                        .id_salt("ingest-url-input")
                        .hint_text("Paste an image/video URL (https://…) or local file path")
                        .desired_width((ui.available_width() - 250.0).max(200.0)),
                );
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit_url = true;
                }
                if theme::micro_btn(ui, "LOAD URL").clicked() {
                    submit_url = true;
                }
                if theme::micro_btn(ui, "PASTE CLIPBOARD").on_hover_text("Ingest an image bitmap, URL, or file path from the clipboard (Ctrl+V)").clicked() {
                    paste_now = true;
                }
                if theme::micro_btn(ui, "×").clicked() {
                    close = true;
                }
            });
            if submit_url {
                let raw = app.url_input.trim().to_string();
                if !raw.is_empty() {
                    let src = if upscaler::fetch::is_link(&raw) {
                        IngestSource::Url(raw)
                    } else {
                        IngestSource::File(PathBuf::from(raw.trim_matches('"')))
                    };
                    app.url_input.clear();
                    app.url_input_open = false;
                    app.ingest(src, dest);
                }
            } else if paste_now {
                app.url_input_open = false;
                app.paste_clipboard(dest, false);
            } else if close {
                app.url_input_open = false;
            }
        }
    });
}

/// Collapsible Left Queue Rail.
pub fn left(ui: &mut egui::Ui, app: &mut App) {
    if !app.queue_rail_open {
        return;
    }
    let frame = theme::panel_frame(SIDEBAR).inner_margin(Margin::same(12));
    egui::Panel::left("left").frame(frame).resizable(false).exact_size(236.0).show(ui, |ui| {
        queue(ui, app);
    });
}

fn queue(ui: &mut egui::Ui, app: &mut App) {
    let is_private_job = |app: &App, req: &upscaler::studio::Request| {
        !app.s.adult && (upscaler::studio::is_adult_request(req, &app.works) || app.request_uses_private_path(req))
    };
    let visible_count = app.visible_queue_count();
    let waiting = app.queue.waiting();
    ui.horizontal(|ui| {
        ui.label(theme::mono(format!("QUEUE [{visible_count}]"), 11.5, TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if theme::micro_btn(ui, "◀").on_hover_text("Collapse Queue panel").clicked() {
                app.queue_rail_open = false;
            }
            if app.paused {
                if theme::micro_btn(ui, "GO ON").on_hover_text("Resume queued jobs").clicked() {
                    app.paused = false;
                }
            } else if waiting > 0 && theme::micro_btn(ui, "PAUSE").on_hover_text("Finish the active job, then pause").clicked() {
                app.paused = true;
            }
        });
    });
    ui.add_space(4.0);
    if visible_count == 0 {
        ui.label(theme::weak("Queue is idle. Jobs run one at a time in the background while you keep working.").size(11.5));
        return;
    }
    if app.paused && waiting > 0 {
        ui.label(RichText::new("Paused. Press GO ON to start.").color(WARN).size(11.5));
    }
    enum Do {
        Cancel,
        Again,
        Sooner,
        Later,
    }
    let mut asked = None;
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let last_waiting = app.queue.jobs.iter().rev().find(|j| j.state == State::Waiting).map(|j| j.id);
        let first_waiting = app.queue.jobs.iter().find(|j| j.state == State::Waiting).map(|j| j.id);
        for j in &app.queue.jobs {
            let private_job = is_private_job(app, &j.request);
            if private_job && matches!(j.state, State::Failed(_)) {
                continue;
            }
            let id = j.id;
            let running = app.running.as_ref().filter(|(r, _, _)| *r == id).map(|(_, _, p)| p);
            let edge = match j.state {
                State::Running => ACCENT,
                State::Failed(_) => BAD,
                State::Waiting => BORDER,
            };
            egui::Frame::new().fill(RAISED).stroke(Stroke::new(1.0, edge)).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(theme::mono(j.request.task.label().to_uppercase(), 10.5, WEAK));
                    if j.request.finish.is_active() {
                        let sum = j.request.finish.summary(j.request.task.makes_clip());
                        if !sum.is_empty() {
                            ui.add(egui::Label::new(theme::mono(sum.to_uppercase(), 9.5, ACCENT_HI)).truncate());
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let text = if running.is_some() { "CANCEL" } else { "×" };
                        if theme::micro_btn(ui, text).on_hover_text("Remove from queue").clicked() {
                            asked = Some((id, Do::Cancel));
                        }
                        match j.state {
                            State::Waiting => {
                                if Some(id) != last_waiting && theme::micro_btn(ui, "↓").on_hover_text("Move later").clicked() {
                                    asked = Some((id, Do::Later));
                                }
                                if Some(id) != first_waiting && theme::micro_btn(ui, "↑").on_hover_text("Move sooner").clicked() {
                                    asked = Some((id, Do::Sooner));
                                }
                            }
                            State::Failed(_) => {
                                if theme::micro_btn(ui, "AGAIN").on_hover_text("Retry job").clicked() {
                                    asked = Some((id, Do::Again));
                                }
                            }
                            State::Running => {}
                        }
                    });
                });
                let about = if private_job {
                    "Private".to_string()
                } else {
                    match j.request.task.prompt() {
                        "" => j.request.source.as_deref().map(name_of).unwrap_or_default(),
                        p => p.to_string(),
                    }
                };
                ui.add(egui::Label::new(RichText::new(&about).size(12.0)).truncate()).on_hover_text(about);
                if let Some(p) = running {
                    theme::progress(ui, p.fraction, 4.0);
                    let eta = p.eta.map(|t| format!(" · {}", units::duration(t.as_secs_f64()))).unwrap_or_default();
                    ui.add(egui::Label::new(theme::mono(format!("{}{eta}", p.stage), 10.5, TEXT)).truncate());
                }
                if let State::Failed(why) = &j.state {
                    ui.label(RichText::new(why).color(BAD).size(11.0));
                }
            });
        }
    });
    if let Some((id, what)) = asked {
        match what {
            Do::Cancel => app.cancel(id),
            Do::Again => app.queue.retry(id),
            Do::Sooner => app.queue.shift(id, true),
            Do::Later => app.queue.shift(id, false),
        }
        app.save_queue();
    }
}

/// Checks whether FFmpeg, ComfyUI, and the model required by the active room/intent are ready.
pub fn ready(app: &App) -> Result<(), String> {
    match &app.tools {
        None => return Err("Looking for FFmpeg…".into()),
        Some(Err(why)) => return Err(why.clone()),
        Some(Ok(_)) => {}
    }
    let Some(m) = &app.models else { return Err("Scanning ComfyUI models…".into()) };
    let comfy = match &m.comfy {
        Ok(c) => c,
        Err(why) => return Err(why.clone()),
    };
    let missing = |ok: bool, list: &[String]| {
        if ok {
            Ok(())
        } else {
            Err(format!("ComfyUI has no video model for this. Any of these will work:\n• {}", list.join("\n• ")))
        }
    };
    if app.mode == Mode::Gallery {
        return Ok(());
    }
    if app.mode == Mode::Film {
        return m.picture.clone().and_then(|()| missing(m.wan.is_ready(), &m.wan.missing));
    }
    match app.intent {
        StudioIntent::Image => {
            if let Some(ov) = app.s.picture.model_override.as_deref()
                && edit::is_flux2_override(ov)
                && comfy.find_flux2(ov).is_some()
            {
                return Ok(());
            }
            m.picture.clone()
        }
        StudioIntent::EditImage => {
            if let Some(ov) = app.s.edit.model_override.as_deref()
                && edit::is_flux2_override(ov)
                && comfy.find_flux2(ov).is_some()
            {
                return Ok(());
            }
            m.picture.clone()
        }
        StudioIntent::Video => {
            let wanted = app.s.clip.model_override.as_deref().or(app.s.clip.model.as_deref());
            if wanted.is_some_and(animate::is_ltx_override) && comfy.find_ltx().is_some() {
                return Ok(());
            }
            missing(!m.clip.is_empty(), &m.v2v.missing)
        }
        StudioIntent::Storyboard => {
            let starts_from_t2v = app.storyboard_source.is_none();
            let needs_i2v = !starts_from_t2v || app.s.storyboard.shots.len() > 1;
            if starts_from_t2v && m.clip.is_empty() {
                missing(false, &m.v2v.missing)
            } else if needs_i2v && !m.wan.is_ready() {
                missing(false, &m.wan.missing)
            } else {
                Ok(())
            }
        }
        StudioIntent::Animate => {
            let wanted = app.s.animate.model_override.as_deref().or(app.s.animate.backend_id.as_deref());
            if wanted.is_some_and(animate::is_ltx_override) && comfy.find_ltx().is_some() {
                return Ok(());
            }
            missing(m.wan.is_ready(), &m.wan.missing)
        }
        StudioIntent::EditVideo => missing(m.v2v.is_ready(), &m.v2v.missing),
        StudioIntent::Extend => missing(m.wan.is_ready(), &m.wan.missing),
    }
}

/// Right-hand Studio Inspector & Prompt Deck.
pub fn right(ui: &mut egui::Ui, app: &mut App) {
    let frame = theme::panel_frame(SIDEBAR);
    egui::Panel::right("right").frame(frame).resizable(false).exact_size(348.0).show(ui, |ui| {
        let ready = ready(app);
        egui::Panel::bottom("run")
            .frame(egui::Frame::new().inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, DIVIDER)))
            .show(ui, |ui| run_row(ui, app, &ready));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let stage_badge = match app.target_kind() {
                    None => "FROM SCRATCH",
                    Some(TargetKind::Image) => "IMAGE TARGET",
                    Some(TargetKind::Video) => "VIDEO TARGET",
                };
                ui.horizontal(|ui| {
                    ui.label(theme::mono(stage_badge, 10.5, WEAK));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "↻").on_hover_text("Rescan FFmpeg, ComfyUI, and installed models").clicked() {
                            app.find_programs();
                        }
                        if ready.is_ok() {
                            ui.label(theme::mono("READY", 10.5, GOOD));
                            theme::led(ui, GOOD);
                        } else {
                            ui.label(theme::mono("NOT READY", 10.5, WARN));
                            theme::led(ui, WARN);
                        }
                    });
                });

                if matches!(app.tools, Some(Err(_))) {
                    if app.get_ffmpeg.show(ui) {
                        app.find_programs();
                    }
                } else if let Err(why) = &ready {
                    ui.label(RichText::new(why).color(WARN).size(11.5));
                }

                // Target-driven Intent selector
                intent_selector(ui, app);

                // Per-intent prompt & parameters
                match app.intent {
                    StudioIntent::Image => image_create_panel(ui, app),
                    StudioIntent::Video => video_create_panel(ui, app),
                    StudioIntent::Storyboard => storyboard_panel(ui, app, false),
                    StudioIntent::EditImage => edit_image_panel(ui, app),
                    StudioIntent::Animate => animate_panel(ui, app),
                    StudioIntent::EditVideo => edit_video_panel(ui, app),
                    StudioIntent::Extend => storyboard_panel(ui, app, true),
                }

                // Inline FINISH strip
                finish_section(ui, app);
            });
        });
    });
}

fn intent_selector(ui: &mut egui::Ui, app: &mut App) {
    gap(ui);
    let mut intent = app.intent;
    match app.target_kind() {
        None => {
            theme::spec_header(ui, "Create", "EMPTY STAGE");
            let segs = [
                Segment { value: StudioIntent::Image, label: "IMAGE".into(), enabled: Ok(()), hover: "Create an image from text (optionally citing @1..@9 refs)".into(), recommended: true },
                Segment { value: StudioIntent::Video, label: "VIDEO".into(), enabled: Ok(()), hover: "Create a 2–5 s video clip from text".into(), recommended: false },
                Segment { value: StudioIntent::Storyboard, label: "STORYBOARD".into(), enabled: Ok(()), hover: "Chain up to 8 shots seamlessly on Wan 2.2".into(), recommended: false },
            ];
            if theme::segmented(ui, &mut intent, &segs) {
                app.set_intent(intent);
            }
        }
        Some(TargetKind::Image) => {
            theme::spec_header(ui, "Intent", "IMAGE ON STAGE");
            let segs = [
                Segment { value: StudioIntent::EditImage, label: "EDIT IMAGE".into(), enabled: Ok(()), hover: "Instruction edit, masked inpaint, or box fill".into(), recommended: true },
                Segment { value: StudioIntent::Animate, label: "ANIMATE".into(), enabled: Ok(()), hover: "Animate this image into a 2–5 s video clip".into(), recommended: false },
            ];
            if theme::segmented(ui, &mut intent, &segs) {
                app.set_intent(intent);
            }
        }
        Some(TargetKind::Video) => {
            theme::spec_header(ui, "Intent", "VIDEO ON STAGE");
            let segs = [
                Segment { value: StudioIntent::EditVideo, label: "EDIT VIDEO".into(), enabled: Ok(()), hover: "Edit a 1–5 s window with VACE / Lucy Edit + SAM 3.1".into(), recommended: true },
                Segment { value: StudioIntent::Extend, label: "EXTEND".into(), enabled: Ok(()), hover: "Extend this clip seamlessly with chained shots".into(), recommended: false },
            ];
            if theme::segmented(ui, &mut intent, &segs) {
                app.set_intent(intent);
            }
        }
    }
}

fn run_row(ui: &mut egui::Ui, app: &mut App, ready: &Result<(), String>) {
    ui.set_width(ui.available_width());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(theme::mono("TAKES", 10.0, WEAK));
        for n in 1..=4u8 {
            let on = app.takes == n;
            let btn = egui::Button::new(theme::mono(n.to_string(), 10.5, if on { Color32::WHITE } else { TEXT }))
                .fill(if on { ACCENT } else { RAISED })
                .stroke(Stroke::new(1.0, if on { ACCENT_HI } else { BORDER }))
                .corner_radius(RADIUS)
                .min_size(Vec2::new(22.0, 22.0));
            let tip = if n == 1 { "One result".to_string() } else { format!("{n} takes to compare side by side") };
            if ui.add(btn).on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                app.takes = n;
            }
        }
        ui.add_space(4.0);
        ui.label(theme::mono("SEED", 10.0, WEAK));
        let seed = match app.intent {
            StudioIntent::Image => &mut app.s.picture.seed,
            StudioIntent::Video => &mut app.s.clip.seed,
            StudioIntent::Storyboard | StudioIntent::Extend => &mut app.s.storyboard.seed,
            StudioIntent::EditImage => &mut app.s.edit.seed,
            StudioIntent::Animate => &mut app.s.animate.seed,
            StudioIntent::EditVideo => &mut app.s.edit_video.seed,
        };
        ui.add(egui::DragValue::new(seed).speed(1.0)).on_hover_text("Same seed + settings reproduces the same output");
        if theme::chip(ui, if app.keep_seed { "LOCKED" } else { "LOCK" }, app.keep_seed, ACCENT)
            .on_hover_text("Keep the same seed across runs (otherwise each run advances the seed)")
            .clicked()
        {
            app.keep_seed = !app.keep_seed;
        }
    });
    if ready.is_ok() && app.running.is_none() {
        upscaler::ui::crowded(ui, upscaler::vram::CREATE_NEEDS_MB);
    }
    ui.add_space(4.0);
    let label = match (app.running.is_some() || app.queue.waiting() > 0, app.intent) {
        (true, _) => "ADD TO QUEUE",
        (false, StudioIntent::Image | StudioIntent::Video | StudioIntent::Storyboard) => "CREATE",
        (false, StudioIntent::Animate) => "ANIMATE",
        (false, StudioIntent::Extend) => "EXTEND",
        (false, StudioIntent::EditImage | StudioIntent::EditVideo) => "EDIT",
    };
    let mut r = theme::primary_wide(ui, label, ready.is_ok()).on_hover_text("Ctrl+Enter");
    if let Err(why) = ready {
        r = r.on_disabled_hover_text(why);
    }
    if r.clicked() {
        app.run_panel();
    }
}

pub fn gap(ui: &mut egui::Ui) {
    ui.add_space(6.0);
}

const RECENT_PROMPT_LIMIT: usize = 15;

fn recent_prompts_menu(ui: &mut egui::Ui, recent: &[String]) -> Option<String> {
    let mut picked = None;
    let enabled = !recent.is_empty();
    let btn = ui
        .add_enabled(enabled, theme::micro_button("RECENT ▾"))
        .on_hover_text("Reuse a recent non-private prompt from your Gallery")
        .on_disabled_hover_text("Recent prompts from your Gallery will appear here");
    if enabled {
        egui::Popup::menu(&btn).show(|ui| {
            ui.set_max_width(300.0);
            for p in recent {
                let single = p.replace(['\r', '\n'], " ");
                let preview: String = if single.chars().count() > 54 {
                    single.chars().take(53).chain(['…']).collect()
                } else {
                    single
                };
                if ui.button(RichText::new(preview).size(11.5)).on_hover_text(p).clicked() {
                    picked = Some(p.clone());
                    ui.close();
                }
            }
        });
    }
    picked
}

fn prompt_with_recent(ui: &mut egui::Ui, title: &str, hint: &str, text: &mut String, recent: &[String]) -> bool {
    gap(ui);
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.label(theme::mono(title.to_uppercase(), 10.5, WEAK));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            picked = recent_prompts_menu(ui, recent);
        });
    });
    let mut applied = false;
    if let Some(chosen) = picked {
        *text = chosen;
        applied = true;
    }
    ui.add(egui::TextEdit::multiline(text).id_salt(title).hint_text(hint).desired_rows(4).desired_width(f32::INFINITY));
    applied
}

pub fn negative(ui: &mut egui::Ui, text: &mut String) {
    egui::CollapsingHeader::new(theme::mono("WHAT TO AVOID", 10.5, WEAK)).id_salt("negative").show(ui, |ui| {
        ui.add(egui::TextEdit::multiline(text).desired_rows(2).desired_width(f32::INFINITY));
    });
}

fn choice<T: PartialEq + Copy>(ui: &mut egui::Ui, title: &str, now: &str, value: &mut T, options: impl IntoIterator<Item = (T, String, String)>, best: T) {
    gap(ui);
    theme::spec_header(ui, title, now);
    let segments: Vec<Segment<T>> = options.into_iter().map(|(value, label, hover)| Segment { value, label, enabled: Ok(()), hover, recommended: value == best }).collect();
    theme::segmented(ui, value, &segments);
}

pub fn shape(ui: &mut egui::Ui, value: &mut Shape, now: &str) {
    let names = |s: Shape| match s {
        Shape::Square => "Square",
        Shape::Portrait => "Portrait",
        Shape::Tall => "Tall, phone aspect",
        Shape::Landscape => "Landscape",
        Shape::Wide => "Wide, widescreen",
    };
    choice(ui, "Shape", now, value, Shape::ALL.map(|s| (s, s.label().to_string(), names(s).to_string())), Shape::Square);
}

pub fn picture_quality(ui: &mut egui::Ui, title: &str, value: &mut edit::Quality, from_text: bool, turbo: bool) {
    let blurb = |q: edit::Quality| match q {
        edit::Quality::Fast if turbo => "Turbo model, 8 steps: ~4 seconds.",
        edit::Quality::Fast if from_text => "25 steps: ~10 seconds.",
        q => q.blurb(),
    };
    choice(ui, title, "", value, [edit::Quality::Fast, edit::Quality::Best].map(|q| (q, q.label().to_uppercase(), blurb(q).to_string())), edit::Quality::Fast);
}

fn picture_side(ui: &mut egui::Ui, value: &mut u32, now: &str) {
    choice(
        ui,
        "Size",
        now,
        value,
        edit::SIZES.map(|s| (s, format!("{:.1}MP", f64::from(s) * f64::from(s) / 1e6), format!("About {s} × {s} pixels. Upscale higher with FINISH or Officina."))),
        1024,
    );
}

pub fn clip_quality(ui: &mut egui::Ui, title: &str, value: &mut animate::Quality, quick: bool) {
    let now = if *value == animate::Quality::Fast && quick { "4 STEPS" } else { "" };
    choice(ui, title, now, value, [animate::Quality::Fast, animate::Quality::Best].map(|q| (q, q.label().to_uppercase(), q.blurb().to_string())), animate::Quality::Fast);
}

pub fn clip_side(ui: &mut egui::Ui, value: &mut Resolution, now: &str) {
    choice(ui, "Size", now, value, Resolution::ALL.map(|r| (r, r.label().to_string(), "Use FINISH or Officina to reach 1080p/4K.".to_string())), Resolution::P480);
}

pub fn clip_length(ui: &mut egui::Ui, value: &mut Length, fps: f32) {
    let now = format!("{} FRAMES", animate::frame_count(value.seconds(), fps));
    choice(ui, "Length", &now, value, Length::ALL.map(|l| (l, l.label().to_string(), format!("{} seconds", l.seconds()))), Length::S3);
}

/// Resolves the active model display label for `slot` (falling back to `fallback` when the registry hasn't loaded yet).
pub fn active_model_label(app: &App, slot: Slot, current_override: Option<&str>, fallback: &str) -> String {
    app.models_drawer
        .registry
        .as_ref()
        .and_then(|reg| {
            let candidates = reg.for_slot(slot);
            current_override
                .and_then(|id| candidates.iter().copied().find(|m| m.id == id))
                .or_else(|| reg.active_for(slot))
                .or_else(|| candidates.first().copied())
                .map(|m| m.label.clone())
        })
        .unwrap_or_else(|| fallback.to_string())
}

/// Contextual Model Pill: switches installed RAM-eligible models for `slot` and opens the Model Drawer.
fn contextual_model_pill(ui: &mut egui::Ui, app: &mut App, slot: Slot, current_override: Option<&str>) {
    gap(ui);
    let mut open_drawer = false;
    let mut picked_id: Option<String> = None;

    ui.horizontal(|ui| {
        ui.label(theme::mono("MODEL", 10.5, WEAK));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::micro_btn(ui, "MODELS & UPDATES…").on_hover_text("Open the contextual model manager & updater").clicked() {
                open_drawer = true;
            }
        });
    });

    if let Some(reg) = app.models_drawer.registry.clone() {
        let candidates = reg.for_slot(slot);
        let active = current_override
            .and_then(|id| candidates.iter().copied().find(|m| m.id == id))
            .or_else(|| reg.active_for(slot))
            .or_else(|| candidates.first().copied());

        let selected_label = active.map_or_else(|| "Default".to_string(), |m| m.label.clone());
        let led_col = match active.map(|m| m.status) {
            Some(ModelStatus::Installed) => GOOD,
            Some(ModelStatus::RamInsufficient { .. }) => WARN,
            _ => WEAK,
        };

        ui.horizontal(|ui| {
            theme::led(ui, led_col);
            egui::ComboBox::from_id_salt(("ctx-model", slot))
                .selected_text(theme::mono(&selected_label, 11.0, TEXT))
                .width((ui.available_width() - 18.0).max(120.0))
                .truncate()
                .show_ui(ui, |ui| {
                    for m in candidates {
                        let is_selected = active.is_some_and(|a| a.id == m.id);
                        match m.status {
                            ModelStatus::Installed => {
                                if ui.selectable_label(is_selected, RichText::new(&m.label).color(TEXT)).on_hover_text(&m.blurb).clicked() {
                                    picked_id = Some(m.id.clone());
                                }
                            }
                            ModelStatus::Available => {
                                let label = format!("{} (not installed)", m.label);
                                ui.add_enabled(false, egui::Button::selectable(false, RichText::new(label).color(WEAK)))
                                    .on_disabled_hover_text("Download in Models & Updates…");
                            }
                            ModelStatus::RamInsufficient { need_mb, have_mb } => {
                                let label = format!("{} (needs {:.0} GB free RAM)", m.label, need_mb as f64 / 1024.0);
                                ui.add_enabled(false, egui::Button::selectable(false, RichText::new(label).color(WARN)))
                                    .on_disabled_hover_text(format!("Requires {:.1} GB free RAM; {:.1} GB currently available", need_mb as f64 / 1024.0, have_mb as f64 / 1024.0));
                            }
                        }
                    }
                });
        });
    }

    if let Some(id) = picked_id {
        let _ = ModelPrefs::pin(slot, &id);
        app.apply_slot_model_selection(slot, &id);
        let comfy = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
        let tools = app.tools.as_ref().and_then(|r| r.as_ref().ok());
        app.models_drawer.refresh(comfy, tools);
    }
    if open_drawer {
        let comfy = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok());
        let tools = app.tools.as_ref().and_then(|r| r.as_ref().ok());
        app.models_drawer.open_for(Some(slot), comfy, tools);
    }
}

pub fn lora(ui: &mut egui::Ui, value: &mut Option<Lora>, all: &[LoraFile], model: &str) {
    gap(ui);
    theme::spec_header(ui, "LoRA", "");
    if all.is_empty() && value.is_none() {
        ui.label(theme::weak("None in ComfyUI's loras folder.").size(11.5));
        return;
    }
    let shown = value.as_ref().map_or_else(|| "None".to_string(), |l| all.iter().find(|f| f.name == l.name).map_or_else(|| l.name.clone(), LoraFile::label));
    egui::ComboBox::from_id_salt("lora").selected_text(shown).width(ui.available_width()).truncate().show_ui(ui, |ui| {
        if ui.selectable_label(value.is_none(), "None").clicked() {
            *value = None;
        }
        for f in all {
            let picked = value.as_ref().is_some_and(|l| l.name == f.name);
            let note = f.fit.note_for(model);
            let mut text = RichText::new(f.label());
            if note.is_some() && f.fit.usable() {
                text = text.color(WARN);
            }
            let r = ui.add_enabled(f.fit.usable(), egui::Button::selectable(picked, text));
            let r = match note {
                Some(n) => r.on_hover_text(&n).on_disabled_hover_text(n),
                None => r.on_hover_text(&f.name),
            };
            if r.clicked() {
                *value = Some(Lora { name: f.name.clone(), strength: value.as_ref().map_or(1.0, |l| l.strength) });
            }
        }
    });
    if let Some(l) = value {
        ui.add(egui::Slider::new(&mut l.strength, LORA_STRENGTH).step_by(0.05).text("strength"));
    }
}

pub fn pick_picture(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Images (incl. HEIC/JXR)", STUDIO_IMAGE_EXTENSIONS)
        .add_filter("All files", &["*"])
        .pick_file()
}

pub fn pick_source(app: &mut App) {
    let mut all_exts: Vec<&str> = STUDIO_IMAGE_EXTENSIONS.to_vec();
    all_exts.extend_from_slice(upscaler::media::VIDEO_EXTENSIONS);
    let dialog = rfd::FileDialog::new()
        .set_title("Open image or video")
        .add_filter("Media (images, videos, HEIC, JXR)", &all_exts)
        .add_filter("Images", STUDIO_IMAGE_EXTENSIONS)
        .add_filter("Videos", upscaler::media::VIDEO_EXTENSIONS)
        .add_filter("All files", &["*"]);
    if let Some(p) = dialog.pick_file() {
        app.ingest(IngestSource::File(p), IngestDest::Stage);
    }
}

fn file(ui: &mut egui::Ui, title: &str, hover: &str, value: &mut Option<PathBuf>) {
    ui.horizontal(|ui| {
        if theme::micro_btn(ui, "CHOOSE…").on_hover_text(hover).clicked()
            && let Some(p) = pick_picture(title)
        {
            *value = Some(p);
        }
        let mut clear = false;
        if let Some(p) = value {
            clear = theme::micro_btn(ui, "×").on_hover_text("Remove").clicked();
            ui.add(egui::Label::new(theme::mono(name_of(p), 11.0, ACCENT_HI)).truncate()).on_hover_text(p.display().to_string());
        }
        if clear {
            *value = None;
        }
    });
}

/// 2D Camera Motion preset selector stored in `app.s.camera_motion`.
fn camera_motion_row(ui: &mut egui::Ui, app: &mut App) {
    gap(ui);
    let current = app.s.camera_motion.as_deref().unwrap_or("NONE");
    theme::spec_header(ui, "Camera Motion", &current.to_uppercase());
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        for &(label, glyph, cue) in CAMERA_MOTIONS {
            let on = app.s.camera_motion.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(label));
            let text = format!("{glyph} {}", label.to_uppercase());
            let btn = egui::Button::new(theme::mono(text, 10.0, if on { Color32::WHITE } else { TEXT }))
                .fill(if on { ACCENT } else { RAISED })
                .stroke(Stroke::new(1.0, if on { ACCENT_HI } else { BORDER }))
                .corner_radius(RADIUS)
                .min_size(Vec2::new(0.0, 22.0));
            if ui.add(btn).on_hover_text(format!("Appends \"{cue}\" to clip prompt")).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                if on {
                    app.s.camera_motion = None;
                } else {
                    app.s.camera_motion = Some(label.to_string());
                }
            }
        }
    });
}

fn image_create_panel(ui: &mut egui::Ui, app: &mut App) {
    let hint = if app.refs.is_empty() {
        "Describe what you want, lighting, and style"
    } else {
        "Cite refs as @1, @2… (\"portrait of @1 wearing the coat from @2\")"
    };
    let recent = recent_prompts(&app.works, RECENT_PROMPT_LIMIT);
    let picked = ui
        .add_enabled_ui(app.writing.is_none(), |ui| prompt_with_recent(ui, "Describe it", hint, &mut app.s.picture.prompt, &recent))
        .inner;
    if picked {
        app.settings_dirty_since.get_or_insert_with(Instant::now);
    }
    write_out_row(ui, app);

    shape(ui, &mut app.s.picture.shape, "");
    let now = crate::picture_size(&app.s.picture);
    picture_side(ui, &mut app.s.picture.side, &now);
    let turbo = app.has_turbo() && app.s.picture.lora.is_none();
    picture_quality(ui, "Quality", &mut app.s.picture.quality, true, turbo);

    let ov = app.s.picture.model_override.clone();
    contextual_model_pill(ui, app, Slot::ImageCreate, ov.as_deref());

    let model_label = active_model_label(app, Slot::ImageCreate, ov.as_deref(), "Qwen-Image-2.1");
    let none = Vec::new();
    let loras = app.models.as_ref().map_or(&none, |m| &m.picture_loras).clone();
    lora(ui, &mut app.s.picture.lora, &loras, &model_label);
}

fn video_create_panel(ui: &mut egui::Ui, app: &mut App) {
    let recent = recent_prompts(&app.works, RECENT_PROMPT_LIMIT);
    let picked = ui
        .add_enabled_ui(app.writing.is_none(), |ui| {
            prompt_with_recent(ui, "Describe it", "What is in the scene, what happens, and how the camera moves", &mut app.s.clip.prompt, &recent)
        })
        .inner;
    if picked {
        app.settings_dirty_since.get_or_insert_with(Instant::now);
    }
    write_out_row(ui, app);
    camera_motion_row(ui, app);
    negative(ui, &mut app.s.clip.negative_prompt);

    let models = app.models.as_ref().map(|m| m.clip.as_slice()).unwrap_or_default();
    let wanted = app.s.clip.model_override.as_deref().or(app.s.clip.model.as_deref());
    let picked = create::pick(models, wanted);
    let fps = picked.map_or(16.0, create::ClipModel::fps);
    let now = picked.map(|m| m.size(&app.s.clip)).map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
    let quick = picked.is_some_and(create::ClipModel::has_fast_accel);

    shape(ui, &mut app.s.clip.shape, "");
    clip_length(ui, &mut app.s.clip.length, fps);
    clip_side(ui, &mut app.s.clip.resolution, &now);
    clip_quality(ui, "Quality", &mut app.s.clip.quality, quick);

    let ov = app.s.clip.model_override.clone().or_else(|| app.s.clip.model.clone());
    contextual_model_pill(ui, app, Slot::VideoCreate, ov.as_deref());

    let model_label = active_model_label(app, Slot::VideoCreate, ov.as_deref(), "Wan 2.2");
    let none = Vec::new();
    let loras = app.models.as_ref().map_or(&none, |m| &m.clip_loras).clone();
    lora(ui, &mut app.s.clip.lora, &loras, &model_label);
}

fn storyboard_panel(ui: &mut egui::Ui, app: &mut App, extending: bool) {
    if app.s.storyboard.shots.is_empty() {
        app.s.storyboard.shots = if extending { vec![Shot::default()] } else { vec![Shot::default(), Shot::default()] };
    }
    gap(ui);
    if extending {
        if let Some(clip) = app.s.storyboard.prepend_clip.clone().or_else(|| app.source().map(|s| s.path.clone())) {
            app.s.storyboard.prepend_clip = Some(clip.clone());
            egui::Frame::new()
                .fill(ACCENT_SOFT)
                .stroke(Stroke::new(1.0, ACCENT))
                .corner_radius(RADIUS)
                .inner_margin(Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(theme::mono(format!("EXTENDING: {}", name_of(&clip)), 10.5, ACCENT_HI)).truncate())
                            .on_hover_text(clip.display().to_string());
                    });
                });
        }
    } else {
        theme::spec_header(ui, "Start from", if app.storyboard_source.is_some() { "THIS IMAGE" } else { "OPTIONAL" });
        file(ui, "Optional starting image", "Leave empty to start Shot 1 from text, or pick an image to animate first", &mut app.storyboard_source);
    }

    let shot_count = app.s.storyboard.shots.len();
    let total_seconds = app.s.storyboard.total_seconds();
    let readout = if extending {
        format!("EXTEND + {shot_count} SHOT{} · +{total_seconds}S", if shot_count == 1 { "" } else { "S" })
    } else {
        format!("{shot_count} SHOT{} · {total_seconds}S", if shot_count == 1 { "" } else { "S" })
    };
    gap(ui);
    let recent = recent_prompts(&app.works, RECENT_PROMPT_LIMIT);
    let mut picked_recent = None;
    ui.horizontal(|ui| {
        ui.label(theme::mono("SHOTS", 10.5, WEAK));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            picked_recent = recent_prompts_menu(ui, &recent);
            ui.label(theme::mono(&readout, 10.5, TEXT));
        });
    });
    if let Some(chosen) = picked_recent
        && let Some(first) = app.s.storyboard.shots.first_mut()
    {
        first.prompt = chosen;
        app.settings_dirty_since.get_or_insert_with(Instant::now);
    }

    let mut move_up = None;
    let mut move_down = None;
    let mut remove_idx = None;
    let focus_target = app.focus_shot_prompt.take();

    for (idx, shot) in app.s.storyboard.shots.iter_mut().enumerate() {
        egui::Frame::new()
            .fill(RAISED)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(RADIUS)
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(theme::mono(format!("SHOT {}", idx + 1), 10.5, ACCENT_HI));
                    for len in Length::ALL {
                        let on = shot.length == len;
                        let btn = egui::Button::new(theme::mono(format!("{}S", len.seconds()), 10.0, if on { Color32::WHITE } else { WEAK }))
                            .fill(if on { ACCENT } else { theme::BG })
                            .stroke(Stroke::new(1.0, if on { ACCENT_HI } else { BORDER }))
                            .corner_radius(RADIUS)
                            .min_size(Vec2::new(26.0, 20.0));
                        if ui.add(btn).on_hover_text(format!("{} seconds", len.seconds())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            shot.length = len;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        if ui.add_enabled(shot_count > 1, theme::micro_button("×")).on_hover_text("Remove shot").clicked() {
                            remove_idx = Some(idx);
                        }
                        if ui.add_enabled(idx + 1 < shot_count, theme::micro_button("↓")).on_hover_text("Move shot later").clicked() {
                            move_down = Some(idx);
                        }
                        if ui.add_enabled(idx > 0, theme::micro_button("↑")).on_hover_text("Move shot earlier").clicked() {
                            move_up = Some(idx);
                        }
                    });
                });
                ui.add_space(4.0);
                let hint = if extending && idx == 0 {
                    "What happens next after the clip…"
                } else {
                    "What happens in this shot, and how the camera moves"
                };
                let resp = ui.add(
                    egui::TextEdit::multiline(&mut shot.prompt)
                        .id_salt(("sb_shot_prompt", idx))
                        .hint_text(hint)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                );
                if focus_target == Some(idx) {
                    resp.request_focus();
                }
            });
    }

    if let Some(i) = move_up.filter(|&i| i > 0) {
        app.s.storyboard.shots.swap(i - 1, i);
    } else if let Some(i) = move_down.filter(|&i| i + 1 < app.s.storyboard.shots.len()) {
        app.s.storyboard.shots.swap(i, i + 1);
    } else if let Some(i) = remove_idx.filter(|_| app.s.storyboard.shots.len() > 1) {
        app.s.storyboard.shots.remove(i);
    }

    ui.horizontal(|ui| {
        let can_add = app.s.storyboard.shots.len() < storyboard::MAX_SHOTS;
        if ui.add_enabled(can_add, theme::micro_button("+ ADD SHOT")).on_hover_text(format!("Add another chained shot (up to {})", storyboard::MAX_SHOTS)).clicked() {
            app.s.storyboard.shots.push(Shot::default());
        }
        if theme::micro_btn(ui, "OPEN IN FILM ROOM").on_hover_text("Promote these shots into Film Room for per-shot stills, Cast & Locations, and grading").clicked() {
            app.storyboard_to_film();
        }
    });

    if !extending && app.storyboard_source.is_none() {
        shape(ui, &mut app.s.storyboard.shape, "");
    }
    let wan = app.models.as_ref().map(|m| &m.wan);
    let picked = wan.and_then(|m| m.pick(app.s.storyboard.backend_id.as_deref()));
    let quick = picked.is_some_and(animate::WanBackend::has_fast_accel);
    clip_side(ui, &mut app.s.storyboard.resolution, "");
    clip_quality(ui, "Quality", &mut app.s.storyboard.quality, quick);

    let ov = app.s.storyboard.backend_id.clone();
    contextual_model_pill(ui, app, Slot::VideoAnimate, ov.as_deref());

    let model_label = active_model_label(app, Slot::VideoAnimate, ov.as_deref(), "Wan 2.2");
    let none = Vec::new();
    let loras = app.models.as_ref().map_or(&none, |m| &m.wan_loras).clone();
    lora(ui, &mut app.s.storyboard.lora, &loras, &model_label);
    negative(ui, &mut app.s.storyboard.negative_prompt);
}

fn edit_image_panel(ui: &mut egui::Ui, app: &mut App) {
    if let Some((_, name)) = app.room.for_shot.clone() {
        gap(ui);
        ui.horizontal(|ui| {
            if theme::micro_btn(ui, "◀ FILM").on_hover_text("Return to Film Room").clicked() {
                app.mode = Mode::Film;
            }
            ui.add(egui::Label::new(theme::mono(format!("FOR {name}"), 10.5, ACCENT_HI)).truncate())
                .on_hover_text("Results saved here become another take of that shot's picture");
        });
    }
    let hint = if app.refs.is_empty() {
        "What to change (\"make the sky stormy\", \"remove the car\")"
    } else {
        "Cite reference tray images as @1, @2… (\"put on the hat from @1\")"
    };
    let recent = recent_prompts(&app.works, RECENT_PROMPT_LIMIT);
    let picked = ui
        .add_enabled_ui(app.writing.is_none(), |ui| prompt_with_recent(ui, "What to change", hint, &mut app.s.edit.prompt, &recent))
        .inner;
    if picked {
        app.settings_dirty_since.get_or_insert_with(Instant::now);
    }
    write_out_row(ui, app);
    where_row(ui, app);

    picture_side(ui, &mut app.s.edit.side, "");
    picture_quality(ui, "Quality", &mut app.s.edit.quality, false, false);

    let ov = app.s.edit.model_override.clone();
    contextual_model_pill(ui, app, Slot::ImageEdit, ov.as_deref());

    let model_label = active_model_label(app, Slot::ImageEdit, ov.as_deref(), "Qwen-Image-2.1");
    let none = Vec::new();
    let loras = app.models.as_ref().map_or(&none, |m| &m.picture_loras).clone();
    lora(ui, &mut app.s.edit.lora, &loras, &model_label);
}

fn animate_panel(ui: &mut egui::Ui, app: &mut App) {
    let src = app.source().and_then(|s| s.media.as_ref()).map(|m| (m.video.width, m.video.height));
    let recent = recent_prompts(&app.works, RECENT_PROMPT_LIMIT);
    let picked = ui
        .add_enabled_ui(app.writing.is_none(), |ui| {
            prompt_with_recent(ui, "What happens", "What moves and how the camera moves (\"leaves sway in the breeze\")", &mut app.s.animate.prompt, &recent)
        })
        .inner;
    if picked {
        app.settings_dirty_since.get_or_insert_with(Instant::now);
    }
    write_out_row(ui, app);
    camera_motion_row(ui, app);
    negative(ui, &mut app.s.animate.negative_prompt);

    let wan = app.models.as_ref().map(|m| &m.wan);
    let wanted = app.s.animate.model_override.as_deref().or(app.s.animate.backend_id.as_deref());
    let picked = wan.and_then(|m| m.pick(wanted));
    let fps = picked.map_or(16.0, animate::WanBackend::fps);
    let step = picked.map_or(16, animate::WanBackend::spatial_step);
    let quick = picked.is_some_and(animate::WanBackend::has_fast_accel);
    let supports_end = picked.is_none_or(animate::WanBackend::supports_end_frame);

    clip_length(ui, &mut app.s.animate.length, fps);
    let now = src.map(|(w, h)| animate::target_size(w, h, app.s.animate.resolution.short_side(), step)).map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
    clip_side(ui, &mut app.s.animate.resolution, &now);
    clip_quality(ui, "Quality", &mut app.s.animate.quality, quick);
    if supports_end {
        gap(ui);
        theme::spec_header(ui, "End Frame", if app.s.animate.end_frame.is_some() { "ATTACHED" } else { "OPTIONAL" });
        file(ui, "End-frame image", "Transition smoothly from the Stage image to this end frame", &mut app.s.animate.end_frame);
    }

    let ov = app.s.animate.model_override.clone().or_else(|| app.s.animate.backend_id.clone());
    contextual_model_pill(ui, app, Slot::VideoAnimate, ov.as_deref());

    let model_label = active_model_label(app, Slot::VideoAnimate, ov.as_deref(), "Wan 2.2");
    let none = Vec::new();
    let loras = app.models.as_ref().map_or(&none, |m| &m.wan_loras).clone();
    lora(ui, &mut app.s.animate.lora, &loras, &model_label);
}

fn edit_video_panel(ui: &mut egui::Ui, app: &mut App) {
    let media = app.source().and_then(|s| s.media.clone());
    let at = app.source().map_or(0.0, |s| s.at);
    let total = media.as_ref().and_then(|m| m.duration);
    let recent = recent_prompts(&app.works, RECENT_PROMPT_LIMIT);
    if prompt_with_recent(ui, "What to change", "What it should look like (\"rain at night\", \"a red leather jacket\")", &mut app.s.edit_video.prompt, &recent) {
        app.settings_dirty_since.get_or_insert_with(Instant::now);
    }
    negative(ui, &mut app.s.edit_video.negative_prompt);

    let v2v = app.models.as_ref().map(|m| &m.v2v);
    let wanted = app.s.edit_video.model_override.as_deref().or(app.s.edit_video.backend_id.as_deref());
    let picked = v2v.and_then(|m| m.pick(wanted)).cloned();
    let (start, length) = video_edit::clip_window(app.s.edit_video.start, app.s.edit_video.duration, total);
    gap(ui);
    theme::spec_header(ui, "Clip Window (<= 5s)", &format!("{} – {}", units::duration(start), units::duration(start + length)));
    ui.horizontal(|ui| {
        ui.label(theme::mono("FROM", 10.0, WEAK));
        let last = total.map_or(3600.0, |t| (t - MIN_CLIP_SECONDS).max(0.0));
        ui.add(egui::DragValue::new(&mut app.s.edit_video.start).range(0.0..=last).speed(0.1).fixed_decimals(1).suffix(" s"));
        ui.label(theme::mono("FOR", 10.0, WEAK));
        ui.add(egui::DragValue::new(&mut app.s.edit_video.duration).range(MIN_CLIP_SECONDS..=MAX_CLIP_SECONDS).speed(0.1).fixed_decimals(1).suffix(" s"));
        if theme::micro_btn(ui, "FROM HERE").on_hover_text("Start edit window at the current scrubbed frame").clicked() {
            app.s.edit_video.start = at.min(last);
        }
    });

    if picked.as_ref().is_none_or(video_edit::V2vBackend::supports_vace_controls) {
        where_row(ui, app);
        gap(ui);
        theme::spec_header(ui, "Follow Original", &format!("{:.0} %", app.s.edit_video.strength * 100.0));
        ui.add(egui::Slider::new(&mut app.s.edit_video.strength, STRENGTH_RANGE).step_by(0.05).show_value(false))
            .on_hover_text("How closely original motion and structure are preserved");
        gap(ui);
        let ref_note = if app.s.edit_video.ref_image.is_some() {
            "ATTACHED"
        } else if !app.refs.is_empty() {
            "USING @1"
        } else {
            "OPTIONAL"
        };
        theme::spec_header(ui, "Look Like", ref_note);
        file(ui, "Reference image for video edit", "Anchor subject, outfit, or style. If empty, @1 from the Reference Tray is used.", &mut app.s.edit_video.ref_image);
    }

    gap(ui);
    ui.checkbox(&mut app.splice_back, RichText::new("Splice back into full video").size(12.0))
        .on_hover_text("Automatically splices the edited clip window back into the full source video when done");

    let step = picked.as_ref().map_or(16, video_edit::V2vBackend::spatial_step);
    let now = media.map(|m| animate::target_size(m.video.width, m.video.height, app.s.edit_video.resolution.short_side(), step)).map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
    clip_side(ui, &mut app.s.edit_video.resolution, &now);
    clip_quality(ui, "Quality", &mut app.s.edit_video.quality, picked.as_ref().is_some_and(video_edit::V2vBackend::has_fast_accel));

    let ov = app.s.edit_video.model_override.clone().or_else(|| app.s.edit_video.backend_id.clone());
    contextual_model_pill(ui, app, Slot::VideoEdit, ov.as_deref());

    let model_label = active_model_label(app, Slot::VideoEdit, ov.as_deref(), "Wan 2.2");
    let none = Vec::new();
    let loras = app.models.as_ref().map_or(&none, |m| &m.v2v_loras).clone();
    lora(ui, &mut app.s.edit_video.lora, &loras, &model_label);
}

/// Inline FINISH strip (Upscale + Smooth 2x fps + Restore faces / 1-click Face Models installer).
pub fn finish_section(ui: &mut egui::Ui, app: &mut App) {
    let is_clip = app.current_is_clip();
    let summary = app.active_finish(is_clip).summary(is_clip).to_uppercase();
    gap(ui);
    theme::spec_header(ui, "Finish", &summary);
    let segments: Vec<Segment<FinishScale>> = FinishScale::ALL
        .into_iter()
        .map(|s| {
            let hover = match (s, is_clip) {
                (FinishScale::Off, _) => "Keep generated output raw (no post-upscale)".to_string(),
                (FinishScale::Hd, true) => "Upscale to 1080p with SPAN AI after generation".to_string(),
                (FinishScale::Hd, false) => "Upscale 2× with SPAN AI after generation".to_string(),
                (FinishScale::Uhd4k, true) => "Upscale to 4K (2160p) with SPAN AI after generation".to_string(),
                (FinishScale::Uhd4k, false) => "Upscale to 4K long side with SPAN AI after generation".to_string(),
            };
            let label = match s {
                FinishScale::Off => "RAW".to_string(),
                _ => s.label(is_clip).to_uppercase(),
            };
            Segment { value: s, label, enabled: Ok(()), hover, recommended: false }
        })
        .collect();
    theme::segmented(ui, &mut app.finish.scale, &segments);

    if is_clip {
        ui.checkbox(&mut app.finish.smooth, RichText::new("Smooth 2× fps").size(12.0))
            .on_hover_text("Double frame rate with ComfyUI RIFE v4.26 before upscaling");
    }

    let has_face = app.tools.as_ref().and_then(|r| r.as_ref().ok()).is_some_and(|t| t.face.is_some());
    if has_face || app.finish.faces.is_some() {
        let mut faces_on = app.finish.faces.is_some();
        let r = ui.add_enabled(has_face || faces_on, egui::Checkbox::new(&mut faces_on, RichText::new("Restore faces").size(12.0)));
        r.on_hover_text("Restore faces with verified ONNX face models (GFPGAN 1.4 / CodeFormer) after generation");
        if faces_on && app.finish.faces.is_none() {
            app.finish.faces = Some(face::DEFAULT_STRENGTH);
        } else if !faces_on {
            app.finish.faces = None;
        }
        if let Some(strength) = &mut app.finish.faces {
            ui.add(egui::Slider::new(strength, 0.1..=1.0).step_by(0.05).fixed_decimals(2).text("strength"));
        }
    } else if matches!(app.tools, Some(Ok(_))) {
        ui.add_space(2.0);
        if app.get_face_models.show_for(ui, &app.config.models) {
            app.find_programs();
        }
    }
}

/// Prompt rewriter row with `WRITE IT OUT` button and `FAST | DEEP` tier toggle.
fn write_out_row(ui: &mut egui::Ui, app: &mut App) {
    let Some(field) = app.field() else { return };
    let tiers = app
        .models
        .as_ref()
        .and_then(|m| m.comfy.as_ref().ok())
        .map(upscaler::rewrite::available_tiers)
        .unwrap_or_default();
    if tiers.is_empty() {
        return;
    }
    let has_fast = tiers.contains(&Tier::Fast);
    let has_deep = tiers.contains(&Tier::Deep);

    ui.horizontal_wrapped(|ui| {
        if let Some(w) = &app.writing {
            if theme::micro_btn(ui, "STOP").clicked() {
                w.cancel.cancel();
            }
            let stage = if w.cancel.is_cancelled() { "Stopping" } else { &w.stage };
            ui.label(theme::mono(format!("{stage} · {}", units::duration(w.since.elapsed().as_secs_f64())), 10.5, TEXT));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            return;
        }
        let part = field == Field::Edit
            && (app.s.edit.area.is_some()
                || app.s.edit.mask.is_some()
                || app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| !p.mask.is_empty()));
        let empty = app.text(field).trim().is_empty();
        let needs_source = matches!(field, Field::Edit | Field::Animate);
        let why_not = if app.running.is_some() || (app.queue.waiting() > 0 && !app.paused) {
            Some("Wait until the active queue finishes")
        } else if part {
            Some("Only for full-image edits: the rewriter cannot see painted masks")
        } else if needs_source && app.source().is_none() {
            Some("Open an image first")
        } else if empty {
            Some("Enter a short prompt first")
        } else {
            None
        };
        let r = ui.add_enabled(why_not.is_none(), theme::micro_button("WRITE IT OUT"));
        let tip = if app.s.rewrite_fast && has_fast {
            "Tier-1 Fast (< 2.5 s): expands your prompt with Qwen3 4B (text-only)."
        } else {
            "Tier-2 Deep VL: inspects Stage & reference images and writes a detailed prompt."
        };
        if r.on_hover_text(tip).on_disabled_hover_text(why_not.unwrap_or_default()).clicked() {
            app.write_out();
        }

        // Compact FAST | DEEP toggle
        let fast_active = app.s.rewrite_fast && has_fast || !has_deep;
        let fast_btn = egui::Button::new(theme::mono("FAST", 10.0, if fast_active { Color32::WHITE } else { WEAK }))
            .fill(if fast_active { ACCENT } else { RAISED })
            .stroke(Stroke::new(1.0, if fast_active { ACCENT_HI } else { BORDER }))
            .corner_radius(RADIUS)
            .min_size(Vec2::new(38.0, 22.0));
        if ui
            .add_enabled(has_fast, fast_btn)
            .on_hover_text("Fast text-only expansion (< 2.5 s, Qwen3 4B)")
            .on_disabled_hover_text("Install Qwen3 4B in Models & Updates…")
            .clicked()
        {
            app.s.rewrite_fast = true;
            app.save_settings();
        }
        let deep_active = !fast_active && has_deep;
        let deep_btn = egui::Button::new(theme::mono("DEEP", 10.0, if deep_active { Color32::WHITE } else { WEAK }))
            .fill(if deep_active { ACCENT } else { RAISED })
            .stroke(Stroke::new(1.0, if deep_active { ACCENT_HI } else { BORDER }))
            .corner_radius(RADIUS)
            .min_size(Vec2::new(38.0, 22.0));
        if ui
            .add_enabled(has_deep, deep_btn)
            .on_hover_text("Deep vision-and-thinking rewrite (Qwen3.5 9B VL)")
            .on_disabled_hover_text("Install Qwen3.5 9B VL in Models & Updates…")
            .clicked()
        {
            app.s.rewrite_fast = false;
            app.save_settings();
        }

        if let Some((before, after)) = app.written.clone() {
            let cur = app.text(field).clone();
            if after == cur && theme::micro_btn(ui, "UNDO").on_hover_text(&before).clicked() {
                *app.text(field) = before;
                app.written = None;
            }
        }
    });
}

/// Limits an edit to a region: painted mask, box fill, or mask file.
fn where_row(ui: &mut egui::Ui, app: &mut App) {
    gap(ui);
    let picture = app.intent == StudioIntent::EditImage;
    let painted = app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| !p.mask.is_empty());
    let mask_file = if picture { app.s.edit.mask.clone() } else { app.s.edit_video.mask.clone() };
    let area = app.s.edit.area.filter(|_| picture);
    let now = if painted {
        "WHERE PAINTED"
    } else if area.is_some() {
        "IN THE BOX"
    } else if mask_file.is_some() {
        "BY MASK"
    } else {
        "ANYWHERE"
    };
    theme::spec_header(ui, "Where", now);
    let open = app.source().is_some_and(|s| s.media.is_some());
    let mut picked_file = None;
    let mut clear = false;
    ui.horizontal_wrapped(|ui| {
        let r = ui.add_enabled(open, theme::micro_button(if app.brush.on { "DONE BRUSH" } else { "MASK BRUSH" }));
        if r.on_hover_text("Paint over what may change; everything else stays locked (B)").clicked() {
            app.brush.on = !app.brush.on;
            app.view.marking = false;
            app.stage_source();
            app.s.edit.area = None;
        }
        if picture {
            let r = ui.add_enabled(open, theme::micro_button(if app.view.marking { "DRAWING BOX…" } else { "BOX FILL" }));
            if r.on_hover_text("Fill a boxed region from its surroundings (prompt can stay empty)").clicked() {
                app.stage_source();
                app.view.marking = !app.view.marking;
                app.brush.on = false;
                if let Some(s) = app.source_mut() {
                    s.mask = None;
                }
                app.s.edit.mask = None;
            }
        }
        if theme::micro_btn(ui, "MASK…").on_hover_text("Load a grayscale mask (white = edit, black = preserve)").clicked() {
            picked_file = pick_picture("Mask: white may change, black stays");
        }
        if now != "ANYWHERE" && theme::micro_btn(ui, "×").on_hover_text("Reset mask to whole image").clicked() {
            clear = true;
        }
    });
    if clear || picked_file.is_some() {
        if let Some(s) = app.source_mut() {
            s.mask = None;
        }
        app.s.edit.area = None;
        app.brush.on = false;
        *(if picture { &mut app.s.edit.mask } else { &mut app.s.edit_video.mask }) = picked_file;
    }
    if app.brush.on {
        ui.label(theme::weak("Brush controls are docked above the Stage · [ / ] size · Ctrl+Z/Y undo/redo.").size(11.0));
    }
    if !picture && now != "ANYWHERE" {
        follow_row(ui, app);
    }
}

/// SAM 3.1 frame-0 mask tracking (`follow it` + `TRY IT` live preview).
fn follow_row(ui: &mut egui::Ui, app: &mut App) {
    let can = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).is_some_and(upscaler::track::available);
    let busy = app.running.is_some() || app.writing.is_some() || (app.queue.waiting() > 0 && !app.paused);
    let (at, total) = (app.source().map_or(0.0, |s| s.at), app.source().and_then(|s| s.media.as_ref()).and_then(|m| m.duration));
    ui.horizontal(|ui| {
        let was = app.s.edit_video.follow;
        let r = ui.add_enabled(can || was, egui::Checkbox::new(&mut app.s.edit_video.follow, RichText::new("follow it").size(12.0)));
        r.on_hover_text("Track the painted subject across every frame using SAM 3.1. Paint on the first frame of the clip window.")
            .on_disabled_hover_text(format!("Install {} in Models & Updates…", upscaler::track::MODEL));
        if app.s.edit_video.follow && !was {
            app.s.edit_video.start = at.min(total.map_or(3600.0, |t| (t - MIN_CLIP_SECONDS).max(0.0)));
        }
        if !app.s.edit_video.follow {
            return;
        }
        if let Some(f) = &app.following {
            if theme::micro_btn(ui, "STOP").clicked() {
                f.cancel.cancel();
            }
            let stage = if f.cancel.is_cancelled() { "Stopping" } else { &f.stage };
            ui.label(theme::mono(format!("{stage} · {}", units::duration(f.since.elapsed().as_secs_f64())), 10.5, TEXT));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else {
            let known = app.found_now().is_some();
            let r = ui.add_enabled(!busy && !known, theme::micro_button("TRY IT"));
            if r.on_hover_text("Preview SAM 3.1 mask tracking across the clip window before editing")
                .on_disabled_hover_text(if known { "Scrub the timeline below to inspect the tracked mask" } else { "Wait until the active queue finishes" })
                .clicked()
            {
                app.follow();
            }
        }
    });
    if !app.s.edit_video.follow || app.following.is_some() {
        return;
    }
    let length = app.s.edit_video.duration;
    match app.found_now().map(|f| f.place.lost()) {
        Some(Some(at)) => ui.label(RichText::new(upscaler::track::lost_text(at)).color(BAD).size(11.5)),
        Some(None) => ui.label(theme::weak(format!("Followed for all {length:.1} s. Scrub below to preview.")).size(11.0)),
        None => ui.label(theme::weak("Paint on the first frame of the clip window.").size(11.0)),
    };
}

impl App {
    /// Returns to the active target source on Stage to paint or box-mark.
    pub fn stage_source(&mut self) {
        if self.stage() != Stage::Source {
            self.set_stage(Stage::Source);
        }
    }
}

pub fn modals(ui: &mut egui::Ui, app: &mut App) {
    let Some(mut ask) = app.ask.take() else { return };
    let mut next = None;
    let modal = egui::Modal::new(egui::Id::unique("ask")).show(ui.ctx(), |ui| {
        ui.set_width(460.0);
        match &mut ask {
            Ask::Settings { force_shortcuts } => {
                let open_shortcuts = force_shortcuts.take();
                settings(ui, app, open_shortcuts, &mut next);
            }
            Ask::Adult => {
                ui.label(theme::mono("ADULT CONTENT", 13.0, ACCENT_HI));
                gap(ui);
                ui.label("This lets you create adult content with fictional subjects.");
                ui.label(theme::weak(
                    "• Only from text, and from synthetic works created here.\n• Never with imported photos or videos.\n• Never anything involving minors.\n• Stored in a private section of the Gallery, blurred until clicked.",
                ));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, "I'm 18 or older, turn it on", true).clicked() {
                        app.s.adult = true;
                        app.room.look_again();
                        app.save_settings();
                        next = Some(Some(Ask::Settings { force_shortcuts: None }));
                    }
                    if theme::secondary(ui, "Cancel").clicked() {
                        next = Some(Some(Ask::Settings { force_shortcuts: None }));
                    }
                });
            }
            Ask::Delete(ids) => {
                ui.label(theme::mono("DELETE", 13.0, ACCENT_HI));
                gap(ui);
                let what = match ids.as_slice() {
                    [one] => app.work(one).filter(|w| !app.hidden(w)).map_or_else(|| "this work".into(), |w| format!("\"{}\"", name_of(&w.file))),
                    many => format!("these {}", many.len()),
                };
                ui.label(format!("Move {what} to the Recycle Bin? Files can be restored from there, but not their gallery metadata."));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, "Delete").clicked() {
                        app.delete(ids.clone());
                        next = Some(None);
                    }
                    if theme::secondary(ui, "Cancel").clicked() {
                        next = Some(None);
                    }
                });
            }
            Ask::DeleteFilm(id, name) => {
                ui.label(theme::mono("DELETE", 13.0, ACCENT_HI));
                gap(ui);
                ui.label(format!("Move the plan and the cut of \"{name}\" to the Recycle Bin? Pictures and clips made for it stay in the gallery."));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, "Delete").clicked() {
                        app.problem = app.room.forget(id).err();
                        next = Some(None);
                    }
                    if theme::secondary(ui, "Cancel").clicked() {
                        next = Some(None);
                    }
                });
            }
            Ask::DeleteShot { index, label } => {
                ui.label(theme::mono("REMOVE SHOT", 13.0, ACCENT_HI));
                gap(ui);
                ui.label(format!("Remove {label} from this film? Pictures and clips already generated for it stay in your Gallery."));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, "Remove").clicked() {
                        if let Some(f) = &mut app.room.open
                            && f.shots.len() > 1
                            && *index < f.shots.len()
                        {
                            f.shots.remove(*index);
                            app.room.shot = app.room.shot.min(f.shots.len().saturating_sub(1));
                        }
                        next = Some(None);
                    }
                    if theme::secondary(ui, "Cancel").clicked() {
                        next = Some(None);
                    }
                });
            }
            Ask::DeleteCast { id, name } => {
                ui.label(theme::mono("REMOVE CAST MEMBER", 13.0, ACCENT_HI));
                gap(ui);
                ui.label(format!("Remove \"{name}\" from Cast & Locations and unbind it from this film's shots? Your reference files on disk are not deleted."));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, "Remove").clicked() {
                        if let Some(f) = &mut app.room.open {
                            f.remove_cast(id);
                        }
                        next = Some(None);
                    }
                    if theme::secondary(ui, "Cancel").clicked() {
                        next = Some(None);
                    }
                });
            }
            Ask::CloseWhileWorking => {
                ui.label(theme::mono("STILL WORKING", 13.0, ACCENT_HI));
                gap(ui);
                ui.label(app.busy_summary());
                ui.add_space(4.0);
                ui.label(theme::weak("Queued jobs are saved automatically for your next launch, but closing now will stop the active task in progress.").size(12.0));
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if theme::secondary(ui, "Keep working").on_hover_text("Continue running in the background (Esc)").clicked() {
                        next = Some(None);
                    }
                    if theme::danger(ui, "Stop & close").on_hover_text("Abort active work and exit Cubiculum").clicked() {
                        app.confirm_exit = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        next = Some(None);
                    }
                });
            }
        }
    });
    app.ask = match next {
        Some(n) => n,
        None if modal.should_close() => None,
        None => Some(ask),
    };
}

fn settings(ui: &mut egui::Ui, app: &mut App, force_shortcuts: Option<bool>, next: &mut Option<Option<Ask>>) {
    ui.label(theme::mono("SETTINGS", 13.0, TEXT));
    gap(ui);
    theme::spec_header(ui, "Save to", "");
    let folder: PathBuf = app.s.folder();
    ui.add(egui::Label::new(folder.display().to_string()).truncate());
    ui.horizontal(|ui| {
        if theme::micro_btn(ui, "CHANGE…").clicked()
            && let Some(p) = rfd::FileDialog::new().set_title("Where to save").set_directory(&folder).pick_folder()
        {
            app.s.folder = Some(p);
            app.save_settings();
        }
        if theme::micro_btn(ui, "OPEN").clicked() {
            let _ = std::fs::create_dir_all(&folder);
            upscaler::shell::reveal(&folder);
        }
    });
    ui.add_space(10.0);
    theme::spec_header(ui, "ComfyUI & GPU", "");
    match app.models.as_ref().map(|m| &m.comfy) {
        None => {
            ui.label(theme::weak("Scanning…"));
        }
        Some(Ok(c)) => {
            ui.label(theme::weak(format!("Found in {}. Models in {}.", shorten(&c.root), shorten(&c.models))).size(11.5));
        }
        Some(Err(why)) => {
            ui.label(RichText::new(why).color(WARN).size(11.5));
        }
    }
    let (eff_root, eff_models) = studio::effective_comfy_paths(&app.config, &app.s);
    if !app.config.comfyui.as_os_str().is_empty() || !app.config.comfyui_models.as_os_str().is_empty() {
        ui.label(theme::weak("Paths explicitly set in officina.toml take priority over Cubiculum overrides.").size(10.5));
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        if theme::micro_btn(ui, "CHANGE COMFYUI…")
            .on_hover_text("Select your ComfyUI root folder (saved in Cubiculum settings.json)")
            .clicked()
        {
            let mut dlg = rfd::FileDialog::new().set_title("Select ComfyUI folder");
            if eff_root.is_dir() {
                dlg = dlg.set_directory(&eff_root);
            }
            if let Some(p) = dlg.pick_folder() {
                app.s.comfyui_dir = Some(p);
                app.save_settings();
                app.models = None;
                app.find_programs();
                app.settings_note = Some("Updated ComfyUI folder; rescanning…".into());
            }
        }
        if theme::micro_btn(ui, "CHANGE MODELS…")
            .on_hover_text("Select your ComfyUI models folder (saved in Cubiculum settings.json)")
            .clicked()
        {
            let mut dlg = rfd::FileDialog::new().set_title("Select ComfyUI models folder");
            if eff_models.is_dir() {
                dlg = dlg.set_directory(&eff_models);
            }
            if let Some(p) = dlg.pick_folder() {
                app.s.comfyui_models_dir = Some(p);
                app.save_settings();
                app.models = None;
                app.find_programs();
                app.settings_note = Some("Updated ComfyUI models folder; rescanning…".into());
            }
        }
        let has_override = app.s.comfyui_dir.is_some() || app.s.comfyui_models_dir.is_some();
        if ui
            .add_enabled(has_override, theme::micro_button("RESET"))
            .on_hover_text("Clear saved ComfyUI folder overrides and auto-detect")
            .on_disabled_hover_text("No custom ComfyUI folder override set")
            .clicked()
        {
            app.s.comfyui_dir = None;
            app.s.comfyui_models_dir = None;
            app.save_settings();
            app.models = None;
            app.find_programs();
            app.settings_note = Some("Reset ComfyUI paths to auto-detect; rescanning…".into());
        }
        if theme::micro_btn(ui, "RESCAN")
            .on_hover_text("Rescan FFmpeg, ComfyUI, and installed models")
            .clicked()
        {
            app.models = None;
            app.find_programs();
            app.settings_note = Some("Rescanning ComfyUI and models…".into());
        }
    });
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        let busy = app.is_busy_working();
        if ui
            .add_enabled(!busy, theme::micro_button("FREE GPU MEMORY"))
            .on_hover_text("Unload cached ONNX sessions and ComfyUI models from VRAM")
            .on_disabled_hover_text("Wait until active work finishes before unloading GPU memory")
            .clicked()
        {
            app.free_gpu_memory();
        }
        if theme::micro_btn(ui, "COPY DIAGNOSTICS")
            .on_hover_text("Copy a privacy-safe system health report (no prompts, file names, or paths) to the clipboard")
            .clicked()
        {
            app.copy_diagnostics(ui.ctx());
        }
        if theme::micro_btn(ui, "OPEN LOGS")
            .on_hover_text("Open Cubiculum's rolling logs folder in Explorer")
            .clicked()
        {
            app.open_logs();
        }
    });
    if let Some(note) = &app.settings_note {
        ui.label(RichText::new(note).color(GOOD).size(11.5));
    }
    ui.add_space(10.0);
    theme::spec_header(ui, "Adult content", if app.s.adult { "ON" } else { "OFF" });
    ui.label(theme::weak("When off, adult requests are refused. When on, they are allowed for synthetic subjects only — never with imported photos or videos.").size(11.5));
    if app.s.adult {
        if theme::micro_btn(ui, "TURN OFF").clicked() {
            app.turn_off_adult();
            app.save_settings();
        }
    } else if theme::micro_btn(ui, "TURN ON…").clicked() {
        *next = Some(Some(Ask::Adult));
    }
    ui.add_space(10.0);
    egui::CollapsingHeader::new(theme::mono("KEYBOARD SHORTCUTS", 10.5, WEAK))
        .id_salt("settings-shortcuts")
        .default_open(false)
        .open(force_shortcuts)
        .show(ui, |ui| {
            egui::Grid::new("shortcuts-grid").num_columns(2).spacing(Vec2::new(12.0, 3.0)).show(ui, |ui| {
                for (keys, desc) in SHORTCUTS_CHEATSHEET {
                    ui.label(theme::mono(*keys, 10.5, ACCENT_HI));
                    ui.label(theme::weak(*desc).size(11.5));
                    ui.end_row();
                }
            });
        });
    ui.add_space(8.0);
    theme::spec_header(ui, "New versions", "");
    app.news.switch(ui);
    ui.add_space(12.0);
    if theme::secondary(ui, "Close").clicked() {
        *next = Some(None);
    }
}

fn shorten(p: &Path) -> String {
    let parts: Vec<_> = p.components().rev().take(2).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    format!("…\\{}", parts.into_iter().rev().collect::<Vec<_>>().join("\\"))
}
