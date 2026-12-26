//! The sides of the window: what to do and the queue on the left, what to ask for on the right.

use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, Margin, RichText, Stroke, Vec2};

use upscaler::animate::{self, Length, Resolution};
use upscaler::comfy::{LORA_STRENGTH, Lora, LoraFile};
use upscaler::create::{self, Shape};
use upscaler::studio::finish::FinishScale;
use upscaler::studio::queue::State;
use upscaler::studio::storyboard::{self, Shot};
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, ACCENT_SOFT, BAD, BORDER, DIVIDER, GOOD, RADIUS, RAISED, SIDEBAR, TEXT, WARN, WEAK, Segment};
use upscaler::video_edit::{self, MAX_CLIP_SECONDS, MIN_CLIP_SECONDS, STRENGTH_RANGE};
use upscaler::{edit, face, units};

use crate::{App, Ask, CreateKind, Field, Mode, Models, Stage, name_of};

pub fn left(ui: &mut egui::Ui, app: &mut App) {
    let frame = egui::Frame::new().fill(SIDEBAR).inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, DIVIDER));
    egui::Panel::left("left").frame(frame).resizable(false).exact_size(236.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(24.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, RADIUS, ACCENT);
            ui.painter().rect_stroke(rect.shrink(6.0), 1, Stroke::new(1.8, Color32::WHITE), egui::StrokeKind::Inside);
            ui.label(theme::strong("CUBICULUM", 14.5));
        });
        ui.add_space(10.0);
        // Private ones are not even counted while they are hidden.
        let works = app.works.iter().filter(|w| app.s.adult || !w.adult).count();
        for m in Mode::ALL {
            let on = app.mode == m;
            let text = match m {
                Mode::Gallery if works > 0 => format!("{} [{works}]", m.label()),
                _ => m.label().to_string(),
            };
            let b = egui::Button::new(theme::mono(text, 12.5, if on { Color32::WHITE } else { TEXT }))
                .fill(if on { ACCENT } else { Color32::TRANSPARENT })
                .stroke(if on { Stroke::new(1.0, ACCENT_HI) } else { Stroke::NONE })
                .corner_radius(RADIUS)
                .min_size(Vec2::new(ui.available_width(), 32.0));
            if ui.add(b).on_hover_text(m.blurb()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                let save_err = if app.mode == Mode::Film { app.room.save() } else { None };
                app.mode = m;
                app.brush.on = false;
                app.problem = save_err;
                app.view = Default::default();
            }
        }
        ui.add_space(12.0);
        ui.separator();
        queue(ui, app);
    });
}

fn queue(ui: &mut egui::Ui, app: &mut App) {
    let is_private_job = |app: &App, req: &upscaler::studio::Request| {
        !app.s.adult && (upscaler::studio::is_adult_request(req, &app.works) || app.request_uses_private_path(req))
    };
    let visible_count = app
        .queue
        .jobs
        .iter()
        .filter(|j| !(matches!(j.state, State::Failed(_)) && is_private_job(app, &j.request)))
        .count();
    let waiting = app.queue.waiting();
    ui.horizontal(|ui| {
        ui.label(theme::mono(format!("QUEUE [{visible_count}]"), 11.5, TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::micro_btn(ui, "SETTINGS").clicked() {
                app.ask = Some(Ask::Settings);
            }
            if app.paused {
                if theme::micro_btn(ui, "GO ON").on_hover_text("Start with what is waiting").clicked() {
                    app.paused = false;
                }
            } else if waiting > 0 && theme::micro_btn(ui, "PAUSE").on_hover_text("Finish what is running, then wait").clicked() {
                app.paused = true;
            }
        });
    });
    if visible_count == 0 {
        ui.label(theme::weak("Nothing to do. You can add as much as you like; it is done one after the other.").size(11.5));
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
                        if theme::micro_btn(ui, text).on_hover_text("Take it out of the queue").clicked() {
                            asked = Some((id, Do::Cancel));
                        }
                        match j.state {
                            State::Waiting => {
                                if Some(id) != last_waiting && theme::micro_btn(ui, "↓").on_hover_text("Later").clicked() {
                                    asked = Some((id, Do::Later));
                                }
                                if Some(id) != first_waiting && theme::micro_btn(ui, "↑").on_hover_text("Sooner").clicked() {
                                    asked = Some((id, Do::Sooner));
                                }
                            }
                            State::Failed(_) => {
                                if theme::micro_btn(ui, "AGAIN").on_hover_text("Try it again").clicked() {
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

/// What the current mode can't do without: `Err` says what is missing.
pub fn ready(app: &App) -> Result<(), String> {
    match &app.tools {
        None => return Err("Looking for FFmpeg…".into()),
        Some(Err(why)) => return Err(why.clone()),
        Some(Ok(_)) => {}
    }
    let Some(m) = &app.models else { return Err("Looking at ComfyUI's models…".into()) };
    if let Err(why) = &m.comfy {
        return Err(why.clone());
    }
    let missing = |ok: bool, list: &[String]| if ok { Ok(()) } else { Err(format!("ComfyUI has no video model for this. Any of these would do:\n• {}", list.join("\n• "))) };
    match (app.mode, app.create_kind) {
        (Mode::Create, CreateKind::Clip) => missing(!m.clip.is_empty(), &m.v2v.missing),
        (Mode::Create, CreateKind::Storyboard) => {
            let starts_from_t2v = app.s.storyboard.prepend_clip.is_none() && app.storyboard_source.is_none();
            let needs_i2v = !starts_from_t2v || app.s.storyboard.shots.len() > 1;
            if starts_from_t2v && m.clip.is_empty() {
                missing(false, &m.v2v.missing)
            } else if needs_i2v && !m.wan.is_ready() {
                missing(false, &m.wan.missing)
            } else {
                Ok(())
            }
        }
        (Mode::Create, CreateKind::Picture) | (Mode::Edit, _) => m.picture.clone(),
        (Mode::Animate, _) => missing(m.wan.is_ready(), &m.wan.missing),
        (Mode::EditVideo, _) => missing(m.v2v.is_ready(), &m.v2v.missing),
        (Mode::Film, _) => m.picture.clone().and_then(|()| missing(m.wan.is_ready(), &m.wan.missing)),
        (Mode::Gallery, _) => Ok(()),
    }
}

pub fn right(ui: &mut egui::Ui, app: &mut App) {
    let frame = egui::Frame::new().fill(SIDEBAR).stroke(Stroke::new(1.0, DIVIDER));
    egui::Panel::right("right").frame(frame).resizable(false).exact_size(336.0).show(ui, |ui| {
        let ready = ready(app);
        egui::Panel::bottom("run").frame(egui::Frame::new().inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, DIVIDER))).show(ui, |ui| run_row(ui, app, &ready));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(theme::mono(app.mode.label(), 10.5, WEAK));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "↻").on_hover_text("Look for FFmpeg, ComfyUI and its models again").clicked() {
                            app.find_programs();
                        }
                        ui.label(if ready.is_ok() { theme::mono("● READY", 10.5, GOOD) } else { theme::mono("● NOT READY", 10.5, WARN) });
                    });
                });
                if matches!(app.tools, Some(Err(_))) {
                    if app.get_ffmpeg.show(ui) {
                        app.find_programs();
                    }
                } else if let Err(why) = &ready {
                    ui.label(RichText::new(why).color(WARN).size(11.5));
                }
                match app.mode {
                    Mode::Create => create_panel(ui, app),
                    Mode::Edit => edit_panel(ui, app),
                    Mode::Animate => animate_panel(ui, app),
                    Mode::EditVideo => edit_video_panel(ui, app),
                    Mode::Gallery | Mode::Film => {}
                }
                if app.mode != Mode::Gallery {
                    finish_section(ui, app);
                }
            });
        });
    });
}

fn run_row(ui: &mut egui::Ui, app: &mut App, ready: &Result<(), String>) {
    ui.set_width(ui.available_width());
    theme::spec_header(ui, "Takes", if app.takes == 1 { "" } else { "SIDE BY SIDE" });
    let takes: Vec<Segment<u8>> = (1..=4).map(|n| Segment { value: n, label: n.to_string(), enabled: Ok(()), hover: if n == 1 { "One result".into() } else { format!("{n} versions to choose from") }, recommended: false }).collect();
    theme::segmented(ui, &mut app.takes, &takes);
    ui.horizontal(|ui| {
        ui.label(theme::mono("SEED", 10.5, WEAK));
        let seed = match (app.mode, app.create_kind) {
            (Mode::Create, CreateKind::Clip) => &mut app.s.clip.seed,
            (Mode::Create, CreateKind::Storyboard) => &mut app.s.storyboard.seed,
            (Mode::Create, CreateKind::Picture) => &mut app.s.picture.seed,
            (Mode::Animate, _) => &mut app.s.animate.seed,
            (Mode::EditVideo, _) => &mut app.s.edit_video.seed,
            (Mode::Edit | Mode::Gallery | Mode::Film, _) => &mut app.s.edit.seed,
        };
        ui.add(egui::DragValue::new(seed).speed(1.0)).on_hover_text("The same seed with the same settings gives the same result");
        ui.checkbox(&mut app.keep_seed, RichText::new("keep").size(12.0)).on_hover_text("Otherwise each run uses the next seed, for something new");
    });
    if let Some(why) = &app.problem {
        ui.label(RichText::new(why).color(BAD).size(11.5));
    }
    if ready.is_ok() && app.running.is_none() {
        upscaler::ui::crowded(ui, upscaler::vram::CREATE_NEEDS_MB);
    }
    let label = match (app.running.is_some() || app.queue.waiting() > 0, app.mode, app.create_kind) {
        (true, _, _) => "ADD TO QUEUE",
        (false, Mode::Create, CreateKind::Storyboard) if app.s.storyboard.prepend_clip.is_some() => "EXTEND",
        (false, Mode::Create, _) => "CREATE",
        (false, Mode::Animate, _) => "ANIMATE",
        (false, _, _) => "EDIT",
    };
    let on = ready.is_ok();
    let b = egui::Button::new(theme::mono(label, 12.0, if on { Color32::WHITE } else { WEAK }))
        .fill(if on { ACCENT } else { RAISED })
        .stroke(Stroke::new(1.0, if on { ACCENT_HI } else { BORDER }))
        .corner_radius(RADIUS)
        .min_size(Vec2::new(ui.available_width(), 34.0));
    ui.vertical_centered(|ui| {
        if ui.add_enabled(on, b).on_hover_text("Ctrl+Enter").clicked() {
            app.run_panel();
        }
    });
}

pub fn gap(ui: &mut egui::Ui) {
    ui.add_space(6.0);
}

fn prompt(ui: &mut egui::Ui, title: &str, hint: &str, text: &mut String) {
    gap(ui);
    theme::spec_header(ui, title, "");
    ui.add(egui::TextEdit::multiline(text).id_salt(title).hint_text(hint).desired_rows(4).desired_width(f32::INFINITY));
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
        Shape::Tall => "Tall, like a phone",
        Shape::Landscape => "Landscape",
        Shape::Wide => "Wide, like a TV",
    };
    choice(ui, "Shape", now, value, Shape::ALL.map(|s| (s, s.label().to_string(), names(s).to_string())), Shape::Square);
}

pub fn picture_quality(ui: &mut egui::Ui, title: &str, value: &mut edit::Quality, from_text: bool, turbo: bool) {
    let blurb = |q: edit::Quality| match q {
        edit::Quality::Fast if turbo => "The Turbo model, 8 steps: about 4 seconds.",
        edit::Quality::Fast if from_text => "25 steps: about 10 seconds.",
        q => q.blurb(),
    };
    choice(ui, title, "", value, [edit::Quality::Fast, edit::Quality::Best].map(|q| (q, q.label().to_uppercase(), blurb(q).to_string())), edit::Quality::Fast);
}

fn picture_side(ui: &mut egui::Ui, value: &mut u32, now: &str) {
    choice(ui, "Size", now, value, edit::SIZES.map(|s| (s, format!("{:.1}MP", f64::from(s) * f64::from(s) / 1e6), format!("About {s} × {s} pixels. Upscaler can make it larger afterwards."))), 1024);
}

pub fn clip_quality(ui: &mut egui::Ui, title: &str, value: &mut animate::Quality, quick: bool) {
    let now = if *value == animate::Quality::Fast && quick { "4 STEPS" } else { "" };
    choice(ui, title, now, value, [animate::Quality::Fast, animate::Quality::Best].map(|q| (q, q.label().to_uppercase(), q.blurb().to_string())), animate::Quality::Fast);
}

pub fn clip_side(ui: &mut egui::Ui, value: &mut Resolution, now: &str) {
    choice(ui, "Size", now, value, Resolution::ALL.map(|r| (r, r.label().to_string(), "Upscaler can make it larger afterwards.".to_string())), Resolution::P480);
}

pub fn clip_length(ui: &mut egui::Ui, value: &mut Length, fps: f32) {
    let now = format!("{} FRAMES", animate::frame_count(value.seconds(), fps));
    choice(ui, "Length", &now, value, Length::ALL.map(|l| (l, l.label().to_string(), format!("{} seconds", l.seconds()))), Length::S3);
}

/// Which of several installed models to use; nothing to choose with one.
fn model(ui: &mut egui::Ui, value: &mut Option<String>, all: &[(&str, &str)]) {
    let Some(&(_, first)) = all.first() else { return };
    let now = all.iter().find(|(id, _)| Some(*id) == value.as_deref()).map_or(first, |(_, label)| label);
    gap(ui);
    theme::spec_header(ui, "Model", "");
    if all.len() == 1 {
        ui.add(egui::Label::new(theme::mono(first, 10.5, TEXT)).truncate());
        return;
    }
    egui::ComboBox::from_id_salt("model").selected_text(now).width(ui.available_width()).truncate().show_ui(ui, |ui| {
        for (id, label) in all {
            if ui.selectable_label(*label == now, *label).clicked() {
                *value = Some((*id).to_string());
            }
        }
    });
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

fn pick_picture(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS).add_filter("All files", &["*"]).pick_file()
}

/// A picture of the user's choice, by dialog or from the gallery's right-click menu.
fn file(ui: &mut egui::Ui, title: &str, hover: &str, value: &mut Option<PathBuf>) {
    ui.horizontal(|ui| {
        if theme::micro_btn(ui, "CHOOSE…").on_hover_text(hover).clicked()
            && let Some(p) = pick_picture(title)
        {
            *value = Some(p);
        }
        let mut clear = false;
        if let Some(p) = value {
            clear = theme::micro_btn(ui, "×").on_hover_text("Leave it out").clicked();
            ui.add(egui::Label::new(theme::mono(name_of(p), 11.0, ACCENT_HI)).truncate()).on_hover_text(p.display().to_string());
        }
        if clear {
            *value = None;
        }
    });
}

pub fn pick_source(app: &mut App) {
    let video = app.mode == Mode::EditVideo;
    let dialog = rfd::FileDialog::new();
    let dialog = if video {
        dialog.set_title("Open a video").add_filter("Videos", upscaler::media::VIDEO_EXTENSIONS).add_filter("All files", &["*"])
    } else {
        dialog.set_title("Open a picture").add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS).add_filter("All files", &["*"])
    };
    if let Some(p) = dialog.pick_file() {
        if !video && !matches!(app.mode, Mode::Edit | Mode::Animate) {
            app.mode = Mode::Edit;
        }
        app.work_on(p);
    }
}

fn source_row(ui: &mut egui::Ui, app: &mut App) {
    gap(ui);
    let video = app.mode == Mode::EditVideo;
    let size = app.source().and_then(|s| s.media.as_ref()).map(|m| format!("{}×{}", m.video.width, m.video.height)).unwrap_or_default();
    theme::spec_header(ui, if video { "Video" } else { "Picture" }, &size);
    ui.horizontal(|ui| {
        if theme::micro_btn(ui, "OPEN…").on_hover_text("Ctrl+O, or drop a file on the window. The original is never changed.").clicked() {
            pick_source(app);
        }
        if let Some(s) = app.source() {
            ui.add(egui::Label::new(theme::mono(s.name(), 11.0, TEXT)).truncate()).on_hover_text(s.path.display().to_string());
        }
    });
}

fn create_panel(ui: &mut egui::Ui, app: &mut App) {
    choice(
        ui,
        "Make",
        "",
        &mut app.create_kind,
        [
            (CreateKind::Picture, "PICTURE".to_string(), "A picture, in seconds".to_string()),
            (CreateKind::Clip, "CLIP".to_string(), "A clip of 2 to 5 seconds, in a minute or more".to_string()),
            (CreateKind::Storyboard, "STORYBOARD".to_string(), "Chain up to 8 shots seamlessly, or extend an existing clip".to_string()),
        ],
        CreateKind::Picture,
    );
    let none = Vec::new();
    match app.create_kind {
        CreateKind::Clip => {
            let c = &mut app.s.clip;
            ui.add_enabled_ui(app.writing.is_none(), |ui| prompt(ui, "Describe it", "What is there, what happens, and how the camera moves", &mut c.prompt));
            write_out_row(ui, app);
            let c = &mut app.s.clip;
            negative(ui, &mut c.negative_prompt);
            let models = app.models.as_ref().map(|m| m.clip.as_slice()).unwrap_or_default();
            let picked = create::pick(models, c.model.as_deref());
            shape(ui, &mut c.shape, "");
            clip_length(ui, &mut c.length, picked.map_or(16.0, create::ClipModel::fps));
            let now = picked.map(|m| m.size(c)).map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
            clip_side(ui, &mut c.resolution, &now);
            clip_quality(ui, "Quality", &mut c.quality, picked.is_some_and(create::ClipModel::has_fast_accel));
            model(ui, &mut c.model, &models.iter().map(|m| (m.id(), m.label())).collect::<Vec<_>>());
            lora(ui, &mut c.lora, app.models.as_ref().map_or(&none, |m| &m.clip_loras), "Wan 2.2");
        }
        CreateKind::Picture => {
            let c = &mut app.s.picture;
            prompt(ui, "Describe it", "What is there, in what light, and in what style", &mut c.prompt);
            // From the command line so far, and here when the settings of such a picture are used.
            if !c.refs.is_empty() {
                gap(ui);
                theme::spec_header(ui, "Pictures of what is in it", "");
                pictures(ui, &mut c.refs, 1);
            }
            shape(ui, &mut c.shape, "");
            let now = crate::picture_size(c);
            picture_side(ui, &mut c.side, &now);
            let turbo = app.has_turbo() && app.s.picture.lora.is_none();
            let c = &mut app.s.picture;
            picture_quality(ui, "Quality", &mut c.quality, true, turbo);
            lora(ui, &mut c.lora, app.models.as_ref().map_or(&none, |m| &m.picture_loras), "Qwen-Image-2.1");
        }
        CreateKind::Storyboard => storyboard_panel(ui, app),
    }
}

fn storyboard_panel(ui: &mut egui::Ui, app: &mut App) {
    if app.s.storyboard.shots.is_empty() {
        app.s.storyboard.shots = vec![Shot::default(), Shot::default()];
    }
    let extending = app.s.storyboard.prepend_clip.is_some();

    gap(ui);
    if let Some(clip) = app.s.storyboard.prepend_clip.clone() {
        let mut clear = false;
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
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "×").on_hover_text("Stop extending this clip").clicked() {
                            clear = true;
                        }
                    });
                });
            });
        if clear {
            app.s.storyboard.prepend_clip = None;
        }
    } else {
        theme::spec_header(ui, "Start from", if app.storyboard_source.is_some() { "THIS PICTURE" } else { "OPTIONAL" });
        file(
            ui,
            "Optional starting picture",
            "Leave empty to start Shot 1 from text, or pick a picture to animate first",
            &mut app.storyboard_source,
        );
    }

    let shot_count = app.s.storyboard.shots.len();
    let total_seconds = app.s.storyboard.total_seconds();
    let readout = if extending {
        format!("EXTEND + {shot_count} SHOT{} · +{total_seconds}S", if shot_count == 1 { "" } else { "S" })
    } else {
        format!("{shot_count} SHOT{} · {total_seconds}S", if shot_count == 1 { "" } else { "S" })
    };
    gap(ui);
    theme::spec_header(ui, "Shots", &readout);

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
        if ui
            .add_enabled(can_add, theme::micro_button("+ ADD SHOT"))
            .on_hover_text(format!("Add another chained shot (up to {})", storyboard::MAX_SHOTS))
            .clicked()
        {
            app.s.storyboard.shots.push(Shot::default());
        }
        if theme::micro_btn(ui, "OPEN AS A FILM").on_hover_text("Each shot on its own under FILM: a picture first, any of them redone alone, then cut together").clicked() {
            app.storyboard_to_film();
        }
    });

    let c = &mut app.s.storyboard;
    if c.prepend_clip.is_none() && app.storyboard_source.is_none() {
        shape(ui, &mut c.shape, "");
    }
    let wan = app.models.as_ref().map(|m| &m.wan);
    let picked = wan.and_then(|m| m.pick(c.backend_id.as_deref()));
    clip_side(ui, &mut c.resolution, "");
    clip_quality(ui, "Quality", &mut c.quality, picked.is_some_and(animate::WanBackend::has_fast_accel));
    model(ui, &mut c.backend_id, &wan.map(|m| m.backends.iter().map(|b| (b.id(), b.label())).collect::<Vec<_>>()).unwrap_or_default());
    let none = Vec::new();
    lora(ui, &mut c.lora, app.models.as_ref().map_or(&none, |m| &m.wan_loras), "Wan 2.2");
    negative(ui, &mut c.negative_prompt);
}

pub fn finish_section(ui: &mut egui::Ui, app: &mut App) {
    let is_clip = app.current_is_clip();
    let summary = app.active_finish(is_clip).summary(is_clip).to_uppercase();
    gap(ui);
    theme::spec_header(ui, "Finish", &summary);
    let segments: Vec<Segment<FinishScale>> = FinishScale::ALL
        .into_iter()
        .map(|s| {
            let hover = match (s, is_clip) {
                (FinishScale::Off, _) => "Save the generated output as-is".to_string(),
                (FinishScale::Hd, true) => "Upscale to 1080p with SPAN AI after generation".to_string(),
                (FinishScale::Hd, false) => "Upscale 2× with SPAN AI after generation".to_string(),
                (FinishScale::Uhd4k, true) => "Upscale to 4K (2160p) with SPAN AI after generation".to_string(),
                (FinishScale::Uhd4k, false) => "Upscale to 4K long side with SPAN AI after generation".to_string(),
            };
            Segment {
                value: s,
                label: s.label(is_clip).to_uppercase(),
                enabled: Ok(()),
                hover,
                recommended: false,
            }
        })
        .collect();
    theme::segmented(ui, &mut app.finish.scale, &segments);

    if is_clip {
        ui.checkbox(&mut app.finish.smooth, RichText::new("Smooth 2× fps").size(12.0))
            .on_hover_text("Double frame rate with ComfyUI RIFE before upscaling");
    }

    let has_face = app.tools.as_ref().and_then(|r| r.as_ref().ok()).is_some_and(|t| t.face.is_some());
    let mut faces_on = app.finish.faces.is_some();
    let r = ui.add_enabled(has_face || faces_on, egui::Checkbox::new(&mut faces_on, RichText::new("Restore faces").size(12.0)));
    r.on_hover_text("Restore faces with ONNX face models (GFPGAN / CodeFormer) after generation")
        .on_disabled_hover_text("Install face restoration models first (`upscaler install-face-models`)");
    if faces_on && app.finish.faces.is_none() {
        app.finish.faces = Some(face::DEFAULT_STRENGTH);
    } else if !faces_on {
        app.finish.faces = None;
    }
    if let Some(strength) = &mut app.finish.faces {
        ui.add(egui::Slider::new(strength, 0.1..=1.0).step_by(0.05).fixed_decimals(2).text("strength"));
    }
}

fn edit_panel(ui: &mut egui::Ui, app: &mut App) {
    if let Some((_, name)) = app.room.for_shot.clone() {
        gap(ui);
        ui.horizontal(|ui| {
            if theme::micro_btn(ui, "◀ FILM").on_hover_text("Back to the film").clicked() {
                app.mode = Mode::Film;
            }
            ui.add(egui::Label::new(theme::mono(format!("FOR {name}"), 10.5, ACCENT_HI)).truncate()).on_hover_text("What you make here is another take of that shot's picture");
        });
    }
    source_row(ui, app);
    let c = &mut app.s.edit;
    let hint = if c.refs.is_empty() { "What to change (\"make the sky stormy\", \"remove the car\")" } else { "Name the pictures by number (\"put on the hat from picture 2\")" };
    ui.add_enabled_ui(app.writing.is_none(), |ui| prompt(ui, "What to change", hint, &mut c.prompt));
    write_out_row(ui, app);
    where_row(ui, app);
    let c = &mut app.s.edit;

    gap(ui);
    theme::spec_header(ui, "More pictures", &if c.refs.is_empty() { String::new() } else { format!("{} OF {}", c.refs.len(), edit::MAX_REFS) });
    pictures(ui, &mut c.refs, 2);
    if c.refs.len() < edit::MAX_REFS && theme::micro_btn(ui, "ADD…").on_hover_text("To take something from: clothes, an object, a style. The open picture is picture 1. Each one makes the edit slower: about a minute with 4, over 2 minutes with 9.").clicked() {
        let more = rfd::FileDialog::new().set_title("Pictures to take something from").add_filter("Pictures", upscaler::media::IMAGE_EXTENSIONS).pick_files().unwrap_or_default();
        c.refs.extend(more);
        c.refs.truncate(edit::MAX_REFS);
    }
    picture_side(ui, &mut c.side, "");
    picture_quality(ui, "Quality", &mut c.quality, false, false);
    let none = Vec::new();
    lora(ui, &mut c.lora, app.models.as_ref().map_or(&none, |m| &m.picture_loras), "Qwen-Image-2.1");
}

/// The pictures that go into another, the first of them called picture `from`.
fn pictures(ui: &mut egui::Ui, all: &mut Vec<PathBuf>, from: usize) {
    let mut n = from;
    all.retain(|p| {
        let gone = ui.horizontal(|ui| {
            let gone = theme::micro_btn(ui, "×").on_hover_text("Leave it out").clicked();
            ui.add(egui::Label::new(theme::mono(format!("PICTURE {n}  {}", name_of(p)), 11.0, ACCENT_HI)).truncate()).on_hover_text(p.display().to_string());
            gone
        });
        n += 1;
        !gone.inner
    });
}

/// The prompt rewriter, for who has its model.
fn write_out_row(ui: &mut egui::Ui, app: &mut App) {
    let Some(field) = app.field() else { return };
    if !app.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).is_some_and(upscaler::rewrite::available) {
        return;
    }
    ui.horizontal(|ui| {
        if let Some(w) = &app.writing {
            if theme::micro_btn(ui, "STOP").clicked() {
                w.cancel.cancel();
            }
            let stage = if w.cancel.is_cancelled() { "Stopping" } else { &w.stage };
            ui.label(theme::mono(format!("{stage} · {}", units::duration(w.since.elapsed().as_secs_f64())), 10.5, TEXT));
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
            return;
        }
        let part = field == Field::Edit && (app.s.edit.area.is_some() || app.s.edit.mask.is_some() || app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| !p.mask.is_empty()));
        let empty = app.text(field).trim().is_empty();
        let why_not = if app.running.is_some() || (app.queue.waiting() > 0 && !app.paused) {
            Some("After the queue is done")
        } else if part {
            Some("Only for edits of the whole picture: it can't see what you marked")
        } else if app.source().is_none() && field != Field::Clip {
            Some("Open a picture first")
        } else if empty {
            Some(if field == Field::Edit { "Say in a few words what to change first" } else { "Say in a few words what happens first" })
        } else {
            None
        };
        let r = ui.add_enabled(why_not.is_none(), theme::micro_button("WRITE IT OUT"));
        let r = r.on_hover_text(if field == Field::Edit {
            "Looks at the picture and turns your few words into a detailed request, which you can change before you edit. Helps most with text in a picture, \"only one of these\" and new colours. Takes up to a minute."
        } else {
            "Turns your few words into a description of what moves and how the camera does, which you can change before you start. Takes up to a minute and a half."
        });
        if r.on_disabled_hover_text(why_not.unwrap_or_default()).clicked() {
            app.write_out();
        }
        if let Some((before, after)) = &app.written
            && let (before, same) = (before.clone(), *after == *match field { Field::Edit => &app.s.edit.prompt, Field::Clip => &app.s.clip.prompt, Field::Animate => &app.s.animate.prompt })
            && same
            && theme::micro_btn(ui, "UNDO").on_hover_text(&before).clicked()
        {
            *app.text(field) = before;
            app.written = None;
        }
    });
}

/// Limits a change to a part: painted, boxed, or from a file.
fn where_row(ui: &mut egui::Ui, app: &mut App) {
    gap(ui);
    let picture = app.mode == Mode::Edit;
    let painted = app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| !p.mask.is_empty());
    let mask_file = if picture { app.s.edit.mask.clone() } else { app.s.edit_video.mask.clone() };
    let area = app.s.edit.area.filter(|_| picture);
    let now = if painted { "WHERE PAINTED" } else if area.is_some() { "IN THE BOX" } else if mask_file.is_some() { "BY MASK" } else { "ANYWHERE" };
    theme::spec_header(ui, "Where", now);
    let open = app.source().is_some_and(|s| s.media.is_some());
    let mut picked_file = None;
    let mut clear = false;
    ui.horizontal(|ui| {
        let r = ui.add_enabled(open, theme::micro_button(if app.brush.on { "DONE PAINTING" } else { "PAINT" }));
        if r.on_hover_text("Paint over what may change; the rest stays").clicked() {
            app.brush.on = !app.brush.on;
            app.view.marking = false;
            app.stage_source();
            app.s.edit.area = None;
        }
        if picture {
            let r = ui.add_enabled(open, theme::micro_button(if app.view.marking { "DRAW IT…" } else { "FILL A BOX" }));
            if r.on_hover_text("Fills in a place from what is around it, such as a date stamp. The text can stay empty.").clicked() {
                app.stage_source();
                app.view.marking = true;
                app.brush.on = false;
                if let Some(s) = app.source_mut() {
                    s.mask = None;
                }
                app.s.edit.mask = None;
            }
        }
        if theme::micro_btn(ui, "MASK…").on_hover_text("A picture that is white where things may change and black where not").clicked() {
            picked_file = pick_picture("Mask: white may change, black stays");
        }
        if now != "ANYWHERE" && theme::micro_btn(ui, "×").on_hover_text("Anywhere again").clicked() {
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
        egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).inner_margin(Margin::same(8)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Slider::new(&mut app.brush.radius, 0.005..=0.25).logarithmic(true).show_value(false).text("size"));
            ui.add(egui::Slider::new(&mut app.brush.soft, 0.0..=1.0).show_value(false).text("soft edge"));
            ui.horizontal(|ui| {
                ui.checkbox(&mut app.brush.erase, RichText::new("erase").size(12.0));
                let can = app.source().and_then(|s| s.mask.as_ref()).is_some_and(|p| p.mask.can_undo());
                let undo = ui.add_enabled(can, theme::micro_button("UNDO")).on_hover_text("Ctrl+Z").clicked() || (can && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Z)));
                let clear = ui.add_enabled(can, theme::micro_button("CLEAR")).clicked();
                if let Some(p) = app.source_mut().and_then(|s| s.mask.as_mut()).filter(|_| undo || clear) {
                    if undo { p.mask.undo() } else { p.mask.clear() }
                    p.shown = None;
                }
            });
        });
        ui.label(theme::weak("Drag to paint. Scroll to zoom, drag with the right button to move around.").size(11.0));
    }
    if !picture && now != "ANYWHERE" {
        follow_row(ui, app);
    }
}

/// Whether the painted place stays put or goes with what is under it, and a look at that first.
fn follow_row(ui: &mut egui::Ui, app: &mut App) {
    let can = app.models.as_ref().and_then(|m| m.comfy.as_ref().ok()).is_some_and(upscaler::track::available);
    let busy = app.running.is_some() || app.writing.is_some() || (app.queue.waiting() > 0 && !app.paused);
    let (at, total) = (app.source().map_or(0.0, |s| s.at), app.source().and_then(|s| s.media.as_ref()).and_then(|m| m.duration));
    ui.horizontal(|ui| {
        let was = app.s.edit_video.follow;
        let r = ui.add_enabled(can || was, egui::Checkbox::new(&mut app.s.edit_video.follow, RichText::new("follow it").size(12.0)));
        r.on_hover_text("The place goes with the person, animal or thing you painted. Paint all of it, on the first frame of the piece.")
            .on_disabled_hover_text(format!("Needs {} in ComfyUI's checkpoints folder", upscaler::track::MODEL));
        if app.s.edit_video.follow && !was {
            // What is painted is on the frame on show, so the piece starts there.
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
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
        } else {
            let known = app.found_now().is_some();
            let r = ui.add_enabled(!busy && !known, theme::micro_button("TRY IT"));
            if r.on_hover_text("Shows where the place goes, before you start. Takes under a minute.").on_disabled_hover_text(if known { "Drag the bar under the video to see where it goes" } else { "After the queue is done" }).clicked() {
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
        Some(None) => ui.label(theme::weak(format!("Followed for all {length:.1} s. Drag the bar under the video to see where it goes.")).size(11.0)),
        None => ui.label(theme::weak("Paint it on the first frame of the piece.").size(11.0)),
    };
}

fn animate_panel(ui: &mut egui::Ui, app: &mut App) {
    source_row(ui, app);
    let src = app.source().and_then(|s| s.media.as_ref()).map(|m| (m.video.width, m.video.height));
    let c = &mut app.s.animate;
    ui.add_enabled_ui(app.writing.is_none(), |ui| prompt(ui, "What happens", "What moves, and how the camera does (\"slow push in, leaves in the wind\")", &mut c.prompt));
    write_out_row(ui, app);
    let c = &mut app.s.animate;
    negative(ui, &mut c.negative_prompt);
    let models = app.models.as_ref().map(|m| &m.wan);
    let picked = models.and_then(|m| m.pick(c.backend_id.as_deref()));
    clip_length(ui, &mut c.length, picked.map_or(16.0, animate::WanBackend::fps));
    let step = picked.map_or(16, animate::WanBackend::spatial_step);
    let now = src.map(|(w, h)| animate::target_size(w, h, c.resolution.short_side(), step)).map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
    clip_side(ui, &mut c.resolution, &now);
    clip_quality(ui, "Quality", &mut c.quality, picked.is_some_and(animate::WanBackend::has_fast_accel));
    if picked.is_none_or(animate::WanBackend::supports_end_frame) {
        gap(ui);
        theme::spec_header(ui, "End on", if c.end_frame.is_some() { "THIS PICTURE" } else { "" });
        file(ui, "The picture to end on", "The clip goes from the open picture to this one", &mut c.end_frame);
    }
    model(ui, &mut c.backend_id, &models.map(|m| m.backends.iter().map(|b| (b.id(), b.label())).collect::<Vec<_>>()).unwrap_or_default());
    let none = Vec::new();
    lora(ui, &mut c.lora, app.models.as_ref().map_or(&none, |m| &m.wan_loras), "Wan 2.2");
}

fn edit_video_panel(ui: &mut egui::Ui, app: &mut App) {
    source_row(ui, app);
    let media = app.source().and_then(|s| s.media.clone());
    let at = app.source().map_or(0.0, |s| s.at);
    let total = media.as_ref().and_then(|m| m.duration);
    prompt(ui, "What to change", "What it should look like (\"rain at night\", \"a red leather jacket\")", &mut app.s.edit_video.prompt);
    negative(ui, &mut app.s.edit_video.negative_prompt);

    let models = app.models.as_ref().map(|m| &m.v2v);
    let c = &mut app.s.edit_video;
    let picked = models.and_then(|m| m.pick(c.backend_id.as_deref())).cloned();
    let (start, length) = video_edit::clip_window(c.start, c.duration, total);
    gap(ui);
    theme::spec_header(ui, "Which part", &format!("{} – {}", units::duration(start), units::duration(start + length)));
    ui.horizontal(|ui| {
        ui.label(theme::mono("FROM", 10.0, WEAK));
        let last = total.map_or(3600.0, |t| (t - MIN_CLIP_SECONDS).max(0.0));
        ui.add(egui::DragValue::new(&mut c.start).range(0.0..=last).speed(0.1).fixed_decimals(1).suffix(" s"));
        ui.label(theme::mono("FOR", 10.0, WEAK));
        ui.add(egui::DragValue::new(&mut c.duration).range(MIN_CLIP_SECONDS..=MAX_CLIP_SECONDS).speed(0.1).fixed_decimals(1).suffix(" s"));
        if theme::micro_btn(ui, "FROM HERE").on_hover_text("Start at the frame on show").clicked() {
            c.start = at.min(last);
        }
    });
    if picked.as_ref().is_none_or(video_edit::V2vBackend::supports_vace_controls) {
        where_row(ui, app);
        let c = &mut app.s.edit_video;
        gap(ui);
        theme::spec_header(ui, "Follow the original", &format!("{:.0} %", c.strength * 100.0));
        ui.add(egui::Slider::new(&mut c.strength, STRENGTH_RANGE).step_by(0.05).show_value(false)).on_hover_text("How closely the movement is kept");
        gap(ui);
        theme::spec_header(ui, "Look like", if c.ref_image.is_some() { "THIS PICTURE" } else { "" });
        file(ui, "A picture of what it should look like", "A person, clothes or a style to use. An edited frame of the video works well.", &mut c.ref_image);
    }
    let c = &mut app.s.edit_video;
    let step = picked.as_ref().map_or(16, video_edit::V2vBackend::spatial_step);
    let now = media.map(|m| animate::target_size(m.video.width, m.video.height, c.resolution.short_side(), step)).map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
    clip_side(ui, &mut c.resolution, &now);
    clip_quality(ui, "Quality", &mut c.quality, picked.as_ref().is_some_and(video_edit::V2vBackend::has_fast_accel));
    let models: Option<&Models> = app.models.as_ref();
    model(ui, &mut c.backend_id, &models.map(|m| m.v2v.backends.iter().map(|b| (b.id(), b.label())).collect::<Vec<_>>()).unwrap_or_default());
    let none = Vec::new();
    lora(ui, &mut c.lora, models.map_or(&none, |m| &m.v2v_loras), "Wan 2.2");
}

impl App {
    /// Back to what is worked on, to paint or mark there.
    fn stage_source(&mut self) {
        if self.stage() != Stage::Source {
            self.set_stage(Stage::Source);
        }
    }
}

pub fn modals(ui: &mut egui::Ui, app: &mut App) {
    let Some(ask) = app.ask.take() else { return };
    let mut next = None;
    let modal = egui::Modal::new(egui::Id::unique("ask")).show(ui.ctx(), |ui| {
        ui.set_width(440.0);
        match &ask {
            Ask::Settings => settings(ui, app, &mut next),
            Ask::Adult => {
                ui.label(theme::mono("ADULT CONTENT", 13.0, ACCENT_HI));
                gap(ui);
                ui.label("This lets you create sexual content with people who don't exist.");
                ui.label(theme::weak("• Only from text, and from what you created that way here.\n• Never with imported photos or videos: a file doesn't say whether the person in it agreed.\n• Never anything with minors.\n• It goes in a private part of the gallery, covered until you click it."));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, "I'm 18 or older, turn it on", true).clicked() {
                        app.s.adult = true;
                        app.room.look_again();
                        app.save_settings();
                        next = Some(Some(Ask::Settings));
                    }
                    if theme::secondary(ui, "Cancel").clicked() {
                        next = Some(Some(Ask::Settings));
                    }
                });
            }
            Ask::Delete(ids) => {
                ui.label(theme::mono("DELETE", 13.0, ACCENT_HI));
                gap(ui);
                let what = match ids.as_slice() {
                    [one] => app.work(one).filter(|w| !app.hidden(w)).map_or_else(|| "this one".into(), |w| format!("\"{}\"", name_of(&w.file))),
                    many => format!("these {}", many.len()),
                };
                ui.label(format!("Move {what} to the Recycle Bin? You can get files back from there, but not their settings."));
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
                ui.label(format!("Move the plan and the cut of \"{name}\" to the Recycle Bin? The pictures and clips made for it stay in the gallery."));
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
        }
    });
    app.ask = match next {
        Some(n) => n,
        None if modal.should_close() => None,
        None => Some(ask),
    };
}

fn settings(ui: &mut egui::Ui, app: &mut App, next: &mut Option<Option<Ask>>) {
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
    theme::spec_header(ui, "ComfyUI", "");
    match app.models.as_ref().map(|m| &m.comfy) {
        None => ui.label(theme::weak("Looking…")),
        Some(Ok(c)) => ui.label(theme::weak(format!("Found in {}. Models in {}.", shorten(&c.root), shorten(&c.models)))),
        Some(Err(why)) => ui.label(RichText::new(why).color(WARN).size(11.5)),
    };
    ui.add_space(10.0);
    theme::spec_header(ui, "Adult content", if app.s.adult { "ON" } else { "OFF" });
    ui.label(theme::weak("When off, sexual requests are refused. When on, they are allowed for people who don't exist, never with imported photos or videos.").size(11.5));
    if app.s.adult {
        if theme::micro_btn(ui, "TURN OFF").clicked() {
            app.turn_off_adult();
            app.save_settings();
        }
    } else if theme::micro_btn(ui, "TURN ON…").clicked() {
        *next = Some(Some(Ask::Adult));
    }
    ui.add_space(10.0);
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
