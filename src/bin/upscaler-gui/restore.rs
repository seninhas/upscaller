//! Repairing old videos and better sound, in the settings panel.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText};

use upscaler::job::{self, Cancel, Cancelled};
use upscaler::options::{Choices, Offer};
use upscaler::repair::{self, Found, Noise};
use upscaler::shell;
use upscaler::sound::{self, Sound};

use crate::theme::{self, BAD, WARN, WEAK};
use crate::{Action, App, CANCELLED, Item, Msg};

/// What is known and being made for one video.
#[derive(Default)]
pub struct State {
    /// What looking at it found, once it was looked at.
    pub found: Option<Found>,
    looking: bool,
    /// A sample that is being made.
    pub making: Option<(Sample, Cancel)>,
    /// The last sound sample, and what it was made for.
    pub heard: Option<(Sound, u64, PathBuf, PathBuf)>,
    pub problem: Option<String>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some((_, c)) = &self.making {
            c.cancel();
        }
    }
}

/// Something short to play, before the whole video is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sample {
    /// Five seconds of the repaired picture.
    Picture,
    /// Ten seconds of sound: as it is, or as it will be.
    Sound { after: bool },
}

#[derive(Debug)]
pub enum Do {
    Look,
    Play(Sample),
    StopSample,
}

/// What comes back from the threads.
pub enum News {
    Found(Found),
    /// The files of a sample, and the one to play.
    Made(Sample, Sound, u64, Result<Vec<PathBuf>, String>),
}

/// What samples are made in; what is left over goes at the next start.
pub const FOLDER: &str = "upscaler-sample-";

impl App {
    pub fn restore_do(&mut self, id: u64, what: Do) {
        let Some(tools) = self.tools().cloned() else { return };
        let config = self.config.clone();
        let Some(item) = self.items.iter_mut().find(|i| i.id == id) else { return };
        match what {
            Do::Look => {
                let Some(offer) = item.offer.as_ref().filter(|_| item.restore.found.is_none() && !item.restore.looking) else { return };
                item.restore.looking = true;
                let (media, filters) = (offer.media.clone(), offer.filters.clone());
                self.spawn("upscaler-look", move |tx| {
                    let _ = tx.send(Msg::Restore(id, News::Found(repair::look(&tools, &media, &filters))));
                });
            }
            Do::StopSample => {
                if let Some((_, c)) = item.restore.making.take() {
                    c.cancel();
                }
            }
            Do::Play(sample) => {
                if item.restore.making.is_some() {
                    return;
                }
                let Some(plan) = item.plan() else { return };
                let at_ms = item.preview_key().at_ms;
                let sound = plan.choices.sound;
                if let (Sample::Sound { after }, Some((s, at, b, a))) = (sample, &item.restore.heard)
                    && (*s, *at) == (sound, at_ms)
                    && a.is_file()
                {
                    return open(if after { a } else { b });
                }
                item.restore.problem = None;
                let cancel = Cancel::default();
                item.restore.making = Some((sample, cancel.clone()));
                let folder = job::scratch_dir(&config.work_dir).join(format!("{FOLDER}{}-{id}", std::process::id()));
                self.spawn("upscaler-sample", move |tx| {
                    let at = at_ms as f64 / 1000.0;
                    let made = std::fs::create_dir_all(&folder).map_err(anyhow::Error::from).and_then(|()| match sample {
                        Sample::Picture => repair::sample(&tools, &plan, at, &folder.join("sample.mkv"), &cancel).map(|f| vec![f]),
                        Sample::Sound { .. } => sound::sample(&tools, &plan, at, &folder, &cancel).map(|(b, a)| vec![b, a]),
                    });
                    let made = made.map_err(|e| if e.is::<Cancelled>() { CANCELLED.to_string() } else { format!("{e:#}") });
                    let _ = tx.send(Msg::Restore(id, News::Made(sample, sound, at_ms, made)));
                });
            }
        }
    }

    pub fn restore_news(&mut self, id: u64, news: News) {
        let Some(item) = self.items.iter_mut().find(|i| i.id == id) else { return };
        match news {
            News::Found(found) => {
                item.restore.looking = false;
                item.restore.found = Some(found);
            }
            News::Made(sample, sound, at, made) => {
                // One that was stopped has no one waiting for it, or another is on its way.
                if item.restore.making.as_ref().is_none_or(|(s, _)| *s != sample) || made.as_ref().is_err_and(|e| e == CANCELLED) {
                    return;
                }
                item.restore.making = None;
                match (sample, made) {
                    (Sample::Picture, Ok(files)) => files.iter().for_each(|f| open(f)),
                    (Sample::Sound { after }, Ok(files)) => {
                        if let [b, a] = &files[..] {
                            open(if after { a } else { b });
                            item.restore.heard = Some((sound, at, b.clone(), a.clone()));
                        }
                    }
                    (_, Err(e)) => item.restore.problem = Some(e),
                }
            }
        }
    }
}

fn open(file: &Path) {
    // Tests make the samples, and leave the player closed.
    if !cfg!(test) {
        shell::play(file);
    }
}

/// Tags for the queue's line about a video.
pub fn tags(item: &Item) -> String {
    let c = &item.choices;
    let repair = if c.repair.is_none() { "" } else { " · REPAIR" };
    let sound = if c.sound.is_none() || item.media().is_none_or(|m| m.audio.is_empty()) { "" } else { " · SOUND" };
    format!("{repair}{sound}")
}

fn switch(ui: &mut egui::Ui, on: &mut bool, text: &str, can: Result<(), String>, hover: &str) -> bool {
    let r = ui.add_enabled(can.is_ok() || *on, egui::Checkbox::new(on, text)).on_hover_text(hover);
    if let Err(why) = can {
        return r.on_disabled_hover_text(why).changed();
    }
    r.changed()
}

/// A button that plays a sample, or says that it is being made.
fn play(ui: &mut egui::Ui, id: u64, state: &State, sample: Sample, text: &str, hover: &str, actions: &mut Vec<Action>) {
    if state.making.as_ref().is_some_and(|(s, _)| *s == sample) {
        if theme::micro_btn(ui, "MAKING… ×").on_hover_text("Stop").clicked() {
            actions.push(Action::Restore(id, Do::StopSample));
        }
    } else if ui.add_enabled_ui(state.making.is_none(), |ui| theme::micro_btn(ui, text).on_hover_text(hover).clicked()).inner {
        actions.push(Action::Restore(id, Do::Play(sample)));
    }
}

/// What opens at the lower end of a panel, where most of it would be out of sight, moves up.
pub fn into_view<R>(shown: egui::CollapsingResponse<R>) {
    if shown.openness > 0.0 && shown.openness < 1.0
        && let Some(body) = &shown.body_response
    {
        body.scroll_to_me(None);
    }
}

/// Both sections. True when the video's settings changed.
pub fn controls(ui: &mut egui::Ui, id: u64, offer: &Offer, choices: &mut Choices, state: &State, actions: &mut Vec<Action>) -> bool {
    if state.found.is_none() && !state.looking {
        actions.push(Action::Restore(id, Do::Look));
    }
    let mut changed = repairs(ui, id, offer, choices, state, actions);
    if !offer.media.audio.is_empty() {
        ui.add_space(6.0);
        changed |= better_sound(ui, id, offer, choices, state, actions);
    }
    if let Some(why) = &state.problem {
        ui.label(theme::mono(why.clone(), 10.5, BAD));
    }
    changed
}

fn repairs(ui: &mut egui::Ui, id: u64, offer: &Offer, choices: &mut Choices, state: &State, actions: &mut Vec<Action>) -> bool {
    let mut changed = false;
    let found = state.found.unwrap_or_default();
    let r = &mut choices.repair;
    let title = if !r.is_none() {
        "ON"
    } else if found.bars.is_some() {
        "BLACK BARS FOUND"
    } else if found.film {
        "TV FILM FOUND"
    } else {
        "OFF"
    };
    into_view(egui::CollapsingHeader::new(theme::mono(format!("REPAIR · {title}"), 11.0, WEAK)).id_salt(("repair", id)).show(ui, |ui| {
        theme::spec_header(ui, "Noise and grain", "");
        let segments = Noise::ALL.map(|n| theme::Segment {
            value: n,
            label: n.label().to_uppercase(),
            enabled: if n == Noise::Off { Ok(()) } else { offer.can_noise() },
            hover: match n {
                Noise::Off => "Leaves noise and grain as they are.",
                Noise::Light => "For fine film grain and good recordings.",
                Noise::Medium => "For old tapes and dark phone videos.",
                Noise::Strong => "For very noisy video. Fine detail goes too.",
            }
            .into(),
            recommended: n == Noise::Off,
        });
        changed |= theme::segmented(ui, &mut r.noise, &segments);
        ui.add_space(4.0);

        let mut cut = r.bars.is_some();
        let bars = r.bars.or(found.bars);
        let text = match bars {
            Some(a) => format!("Cut off black bars (leaves {} × {})", a.w, a.h),
            None => "Cut off black bars".into(),
        };
        let can = match (bars, state.looking || state.found.is_none()) {
            (Some(_), _) => Ok(()),
            (None, true) => Err("Looking for them…".into()),
            (None, false) => Err("None were found in this video.".into()),
        };
        if switch(ui, &mut cut, &text, can, "The picture itself keeps its size.") {
            r.bars = if cut { bars } else { None };
            changed = true;
        }
        changed |= switch(ui, &mut r.steady, "Steady a shaky picture", offer.can_steady(), "Follows the camera through the whole video first, so it takes longer. The picture is enlarged a little to hide the edges.");
        if offer.can_film().is_ok() || r.film {
            let hint = if found.film { "This looks like film that was converted for TV. It gets its own 24 frames a second back, which takes out the stutter." } else { "For film that was converted for American or Japanese TV. This video doesn't look like it." };
            changed |= switch(ui, &mut r.film, "Undo the conversion for TV", offer.can_film(), hint);
        }
        if r.first() {
            play(ui, id, state, Sample::Picture, "PLAY 5 SECONDS", "Makes and plays a short piece from where the preview is.", actions);
        }
    }));
    changed
}

fn better_sound(ui: &mut egui::Ui, id: u64, offer: &Offer, choices: &mut Choices, state: &State, actions: &mut Vec<Action>) -> bool {
    let mut changed = false;
    let s = &mut choices.sound;
    let title = if s.is_none() { "AS IT IS" } else { "CHANGED" };
    into_view(egui::CollapsingHeader::new(theme::mono(format!("SOUND · {title}"), 11.0, WEAK)).id_salt(("sound", id)).show(ui, |ui| {
        changed |= switch(ui, &mut s.loudness, "Even loudness", Ok(()), "As loud as your other videos, with less between the quiet and the loud parts.");
        changed |= switch(ui, &mut s.hiss, "Less hiss and hum", Ok(()), "Listens for the noise in each track, and takes that out.");
        changed |= switch(ui, &mut s.speech, "Clearer speech", Ok(()), "Brings voices forward.");
        if !s.is_none() {
            ui.horizontal(|ui| {
                play(ui, id, state, Sample::Sound { after: false }, "HEAR BEFORE", "Plays 10 seconds from where the preview is, as they are now.", actions);
                play(ui, id, state, Sample::Sound { after: true }, "HEAR AFTER", "Plays the same 10 seconds as they will be.", actions);
            });
            for loss in sound::losses(s, &offer.media.audio) {
                ui.label(RichText::new(loss).color(WARN).size(11.0));
            }
        }
    }));
    changed
}
