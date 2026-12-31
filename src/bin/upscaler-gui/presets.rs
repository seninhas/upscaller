//! Presets in the window: choosing one for the selected files, saving one, and the picker for
//! the watched folder and followed channels. Also which files are selected together.

use std::collections::BTreeSet;

use eframe::egui::{self, Margin, RichText};

use upscaler::config::Config;
use upscaler::options::{self, Codec, Choices, Method, Wish};
use upscaler::picture;
use upscaler::preset::{self, Preset, Presets};

use crate::theme::{self, ACCENT_HI, BAD, WARN, WEAK};
use crate::{Action, App, Item, Status};

#[derive(Debug)]
pub enum Do {
    /// For the selected files, or for all.
    Use(String, bool),
    /// Saves the settings of the file that is shown.
    Save(String),
    Delete(String),
}

#[derive(Default)]
pub struct PresetState {
    pub all: Vec<Preset>,
    /// The name being typed, while one is saved.
    naming: Option<String>,
    /// What couldn't be had (false), or went wrong (true).
    note: Option<(bool, String)>,
    /// More files selected along with the one shown, which is the first.
    more: (u64, BTreeSet<u64>),
}

impl PresetState {
    pub fn load() -> Self {
        let mut s = Self::default();
        s.reload();
        s
    }

    fn reload(&mut self) {
        match Presets::open().map(|p| p.list()) {
            Some(Ok(all)) => self.all = all,
            Some(Err(e)) => self.note = Some((true, format!("The presets can't be read: {e:#}"))),
            None => {}
        }
    }

    pub fn forget_note(&mut self) {
        self.note = None;
    }
}

/// Settings compared as far as they change the result.
fn plain(mut c: Choices) -> Choices {
    c.sharp &= c.method == Method::Ai;
    c.smaller &= c.codec == Codec::Av1;
    if c.method != Method::Ai {
        c.faces = None;
    }
    if c.codec.for_editing() {
        c.quality = options::Quality::High;
        c.container = options::Container::Mkv;
    }
    c
}

fn plain_picture(mut c: picture::Choices) -> picture::Choices {
    c.sharp &= c.method == Method::Ai;
    if !c.sharp {
        c.strength = picture::FULL;
    }
    c
}

fn fits(p: &Preset, item: &Item) -> bool {
    if item.is_picture() { p.picture.is_some() } else { p.video.is_some() }
}

/// Whether `item` is set the way `p` would set it.
fn is_set(p: &Preset, item: &Item) -> bool {
    if let (Some(i), Some(saved)) = (&item.pic, &p.picture) {
        return plain_picture(i.offer.choices_saved(saved)) == plain_picture(i.choices);
    }
    if let (Some(offer), Some(saved)) = (&item.offer, &p.video) {
        return plain(offer.choices_saved(saved).keeping(&item.choices)) == plain(item.choices);
    }
    false
}

impl Item {
    /// Sets what is meant for its kind, and says what of it this file can't have. None if there
    /// is nothing for its kind.
    pub fn apply(&mut self, video: Option<&options::Saved>, picture: Option<&picture::Saved>, config: &Config) -> Option<Vec<&'static str>> {
        let missed = if let Some(p) = &mut self.pic {
            let saved = picture?;
            p.drop_made();
            p.choices = p.offer.choices_saved(saved);
            p.offer.missed(saved, &p.choices)
        } else {
            let (offer, saved) = (self.offer.as_ref()?, video?);
            self.choices = offer.choices_saved(saved).keeping(&self.choices);
            saved.missed(&self.choices)
        };
        self.wish = Wish::default();
        self.refresh(config);
        self.preview.debounce();
        Some(missed)
    }
}

impl App {
    /// The selected files, the one that is shown first.
    pub fn chosen(&self) -> Vec<u64> {
        let Some(first) = self.selected else { return Vec::new() };
        let (of, more) = &self.presets.more;
        let more = more.iter().copied().filter(|id| *of == first && *id != first && self.item(*id).is_some());
        std::iter::once(first).chain(more).collect()
    }

    /// Ctrl and a click: this one too, or not any more. Shift: all visible items from the anchor up to this one.
    pub fn select_more(&mut self, id: u64, range: bool) {
        if range {
            let visible = self.visible_item_ids();
            let Some(b) = visible.iter().position(|&v| v == id) else { return };
            let Some(anchor) = self.selected else {
                self.select_all(vec![id]);
                return;
            };
            let Some(a) = visible.iter().position(|&v| v == anchor) else {
                self.select_all(vec![id]);
                return;
            };
            let slice = &visible[a.min(b)..=a.max(b)];
            let mut ids = Vec::with_capacity(slice.len());
            ids.push(anchor);
            ids.extend(slice.iter().copied().filter(|&v| v != anchor));
            self.select_all(ids);
            return;
        }
        let mut chosen = self.chosen();
        if chosen.contains(&id) {
            if chosen.len() > 1 {
                chosen.retain(|c| *c != id);
            }
        } else {
            chosen.push(id);
        }
        self.select_all(chosen);
    }

    /// Selects these, and shows the first.
    pub fn select_all(&mut self, ids: Vec<u64>) {
        let Some(&first) = ids.first() else { return };
        self.selected = Some(first);
        self.presets.more = (first, ids.into_iter().collect());
    }

    /// Updates single/multi selection after removing `id` from `self.items`.
    pub fn selection_after_remove(&mut self, id: u64, removed_at: Option<usize>) {
        let mut remaining: Vec<u64> = self.chosen().into_iter().filter(|&c| c != id && self.item(c).is_some()).collect();
        if remaining.is_empty() {
            let visible = self.visible_item_ids();
            let next = removed_at
                .and_then(|a| self.items.get(a.min(self.items.len().saturating_sub(1))).filter(|i| self.item_visible(i)).map(|i| i.id))
                .or_else(|| visible.first().copied())
                .or_else(|| self.items.first().map(|i| i.id));
            match next {
                Some(n) => self.select_all(vec![n]),
                None => {
                    self.selected = None;
                    self.presets.more = (0, BTreeSet::new());
                }
            }
        } else {
            if self.selected != Some(id) {
                remaining.sort_by_key(|&c| Some(c) != self.selected);
            }
            self.select_all(remaining);
        }
    }

    /// Drops items from the selection that no longer exist or are hidden by the active queue filter.
    pub fn prune_selection(&mut self) {
        let mut remaining: Vec<u64> = self.chosen().into_iter().filter(|&id| self.item(id).is_some_and(|i| self.item_visible(i))).collect();
        if remaining.is_empty() {
            if let Some(first) = self.visible_item_ids().first().copied().or_else(|| self.items.first().map(|i| i.id)) {
                self.select_all(vec![first]);
            } else {
                self.selected = None;
                self.presets.more = (0, BTreeSet::new());
            }
        } else {
            remaining.sort_by_key(|&c| Some(c) != self.selected);
            self.select_all(remaining);
        }
    }

    pub fn preset_do(&mut self, what: Do) {
        self.presets.note = None;
        let Some(file) = Presets::open() else { return };
        let done = match what {
            Do::Use(name, all) => return self.use_preset(&name, all),
            Do::Save(name) => {
                let Some(item) = self.selected.and_then(|id| self.item(id)) else { return };
                let video = item.offer.as_ref().map(|o| o.to_save(&item.choices));
                let picture = item.pic.as_ref().map(|p| p.offer.to_save(&p.choices));
                file.save(Preset { name, video, picture })
            }
            Do::Delete(name) => file.remove(&name),
        };
        match done {
            Ok(()) => {
                self.presets.naming = None;
                self.presets.reload();
            }
            Err(e) => self.presets.note = Some((true, format!("{e:#}"))),
        }
    }

    fn use_preset(&mut self, name: &str, all: bool) {
        let Some(preset) = preset::named(&self.presets.all, name).cloned() else { return };
        let config = self.config.clone();
        let chosen = self.chosen();
        let (mut files, mut short, mut missed) = (0, 0, BTreeSet::new());
        for i in self.items.iter_mut().filter(|i| all || chosen.contains(&i.id)) {
            if i.editable() {
                let Some(m) = i.apply(preset.video.as_ref(), preset.picture.as_ref(), &config) else { continue };
                files += 1;
                short += usize::from(!m.is_empty());
                missed.extend(m);
            } else if matches!(i.status, Status::DownloadWaiting | Status::Downloading(_) | Status::DownloadFailed(_) | Status::Analysing) {
                // Once it has been read.
                i.wish = Wish { preset: Some(preset.name.clone()), ..Wish::default() };
                i.kept = (None, None);
            }
        }
        if short > 0 {
            let who = if files == 1 { "This file".into() } else { format!("{short} of {files} files") };
            self.presets.note = Some((false, format!("{who} can't have everything in it. Left out: {}.", missed.into_iter().collect::<Vec<_>>().join(", "))));
        }
        self.save_queue();
    }
}

/// The preset of the file that is shown, above its settings.
pub fn row(ui: &mut egui::Ui, app: &mut App, actions: &mut Vec<Action>) {
    let chosen = app.chosen();
    let Some(item) = chosen.first().and_then(|id| app.item(*id)) else { return };
    let editable = item.editable();
    let now = app.presets.all.iter().find(|p| is_set(p, item)).map(|p| p.name.clone());
    let any: Vec<Preset> = app.presets.all.iter().filter(|p| chosen.iter().filter_map(|id| app.item(*id)).any(|i| fits(p, i))).cloned().collect();
    let now_preset = now.as_deref().and_then(|n| preset::named(&app.presets.all, n));
    let others = now_preset.is_some_and(|p| {
        app.items.iter().any(|i| {
            !chosen.contains(&i.id)
                && ((i.editable() && fits(p, i))
                    || matches!(i.status, Status::DownloadWaiting | Status::Downloading(_) | Status::DownloadFailed(_) | Status::Analysing))
        })
    });
    let s = &mut app.presets;
    let mut act = |a| actions.push(Action::Preset(a));
    egui::Frame::new().inner_margin(Margin { left: 12, right: 12, top: 10, bottom: 0 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        theme::spec_header(ui, "Preset", &if chosen.len() > 1 { format!("{} FILES SELECTED", chosen.len()) } else { String::new() });
        // The buttons first, from the right: the list or the name gets what is left.
        let (line, from_right) = (egui::vec2(ui.available_width(), 24.0), egui::Layout::right_to_left(egui::Align::Center));
        if let Some(name) = &mut s.naming {
            let there = preset::named(&s.all, name).map(|p| p.name.clone());
            let mut save = false;
            let mut close = false;
            ui.allocate_ui_with_layout(line, from_right, |ui| {
                close = theme::micro_btn(ui, "×").on_hover_text("Don't save").clicked();
                if let Some(there) = &there
                    && theme::micro_btn(ui, "DELETE").on_hover_text(format!("Deletes the preset {there:?}. Files keep their settings.")).clicked()
                {
                    act(Do::Delete(there.clone()));
                }
                save = ui.add_enabled(!name.trim().is_empty(), theme::micro_button(if there.is_some() { "REPLACE" } else { "SAVE" })).clicked();
                let edit = ui.add(egui::TextEdit::singleline(name).hint_text("Name").char_limit(preset::MAX_NAME).desired_width(ui.available_width()));
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    save = true;
                } else if ui.memory(|m| m.focused().is_none()) {
                    edit.request_focus();
                }
            });
            ui.label(theme::weak("Everything set below, but not the trim or a marked area.").size(11.0));
            if save && !name.trim().is_empty() {
                act(Do::Save(name.clone()));
            }
            if close {
                s.naming = None;
            }
        } else {
            ui.allocate_ui_with_layout(line, from_right, |ui| {
                if theme::micro_btn(ui, "SAVE…").on_hover_text("Save these settings under a name").clicked() {
                    s.naming = Some(now.clone().unwrap_or_default());
                }
                if others && let Some(name) = &now
                    && theme::micro_btn(ui, "FOR ALL").on_hover_text("Use it for every file in the queue. Each takes what fits it.").clicked()
                {
                    act(Do::Use(name.clone(), true));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if any.is_empty() {
                        ui.label(theme::weak("Save these settings to use again.").size(11.5));
                        return;
                    }
                    ui.add_enabled_ui(editable, |ui| {
                        let shown = now.clone().unwrap_or_else(|| "Choose…".into());
                        egui::ComboBox::from_id_salt("preset").selected_text(shown).width(ui.available_width()).truncate().show_ui(ui, |ui| {
                            for p in &any {
                                let about = [p.video.map(|v| format!("Videos: {}", v.describe())), p.picture.map(|v| format!("Pictures: {}", v.describe()))];
                                let about = about.into_iter().flatten().collect::<Vec<_>>().join("\n");
                                if ui.selectable_label(now.as_ref() == Some(&p.name), &p.name).on_hover_text(about).clicked() {
                                    act(Do::Use(p.name.clone(), false));
                                }
                            }
                        });
                    });
                });
            });
        }
        if let Some((bad, note)) = &s.note {
            ui.add(egui::Label::new(RichText::new(note).size(11.5).color(if *bad { BAD } else { WARN })).wrap());
        }
    });
}

/// Chooses a preset for files that come by themselves. Some if another one was chosen.
pub fn picker(ui: &mut egui::Ui, salt: &str, all: &[Preset], wish: &Wish) -> Option<Option<String>> {
    if all.is_empty() && wish.is_none() {
        return None;
    }
    let mut new = None;
    ui.horizontal(|ui| {
        ui.label(theme::mono("WITH", 10.5, WEAK));
        let gone = wish.preset.as_deref().is_some_and(|n| preset::named(all, n).is_none());
        let shown = match &wish.preset {
            Some(name) => name.clone(),
            None if wish.is_none() => "Your usual settings".into(),
            None => "What the phone asked for".into(),
        };
        egui::ComboBox::from_id_salt(("preset", salt)).selected_text(shown).width(220.0).truncate().show_ui(ui, |ui| {
            if ui.selectable_label(wish.is_none(), "Your usual settings").clicked() {
                new = Some(None);
            }
            for p in all {
                if ui.selectable_label(wish.preset.as_ref() == Some(&p.name), RichText::new(&p.name).color(ACCENT_HI)).clicked() {
                    new = Some(Some(p.name.clone()));
                }
            }
        });
        if gone {
            ui.label(RichText::new("Deleted: your usual settings are used.").size(11.5).color(WARN));
        }
    });
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_normalizes_quality_and_container_for_editing_codecs() {
        let a = Choices {
            resolution: 2160,
            method: Method::Fast,
            codec: Codec::ProRes,
            quality: options::Quality::Balanced,
            container: options::Container::Mp4,
            deinterlace: false,
            smaller: false,
            sharp: false,
            trim_start: None,
            trim_end: None,
            clean: None,
            smooth: false,
            faces: None,
            colours: Default::default(),
            repair: Default::default(),
            sound: Default::default(),
        };
        let b = Choices { quality: options::Quality::Maximum, container: options::Container::Mkv, ..a };
        assert_eq!(plain(a), plain(b));
    }
}
