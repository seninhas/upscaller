//! The colour correction in the settings panel, for videos and pictures.

use eframe::egui;

use upscaler::look::{Cube, Grade, Table};

use crate::theme::{self, ACCENT_HI, BAD, WEAK};

/// The sliders and the user's own table, folded away until they are wanted. True when the file's
/// settings changed; while a slider is dragged only the number does.
pub fn control(ui: &mut egui::Ui, item: u64, colours: &mut Grade, can: Result<(), String>) -> bool {
    let mut changed = false;
    if let Err(why) = can {
        ui.add_enabled(false, egui::Label::new(theme::mono("COLOURS · AS THEY ARE", 11.0, WEAK))).on_disabled_hover_text(why);
        return false;
    }
    let state = if colours.is_neutral() { "AS THEY ARE" } else { "CHANGED" };
    let problem = egui::Id::unique(("cube-problem", item));
    let shown = egui::CollapsingHeader::new(theme::mono(format!("COLOURS · {state}"), 11.0, WEAK)).id_salt(("colours", item)).show(ui, |ui| {
        let sliders = [
            ("BRIGHTNESS", &mut colours.brightness, "Lighter or darker. Black and white stay as they are."),
            ("CONTRAST", &mut colours.contrast, "More or less difference between light and dark."),
            ("SATURATION", &mut colours.saturation, "Stronger or weaker colours. -100 is black and white."),
            ("TEMPERATURE", &mut colours.temperature, "Below 0 cooler, against orange indoor light. Above 0 warmer, against blue shade."),
        ];
        for (name, value, hover) in sliders {
            ui.horizontal(|ui| {
                ui.add_sized([80.0, 18.0], egui::Label::new(theme::mono(name, 10.5, WEAK)).halign(egui::Align::Min));
                ui.spacing_mut().slider_width = (ui.available_width() - 60.0).max(60.0);
                let slider = egui::Slider::new(value, -Grade::MOST..=Grade::MOST).custom_formatter(|v, _| if v == 0.0 { "0".into() } else { format!("{v:+.0}") });
                let r = ui.add(slider).on_hover_text(hover);
                changed |= r.drag_stopped() || (r.changed() && !r.dragged());
            });
        }
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 22.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !colours.is_neutral() && theme::micro_btn(ui, "RESET").on_hover_text("The original's colours").clicked() {
                *colours = Grade::default();
                changed = true;
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, ".CUBE…").on_hover_text("A colour table of your own, from another program. It goes before the sliders.").clicked()
                    && let Some(path) = rfd::FileDialog::new().set_title("A colour table").add_filter("Colour tables", &["cube"]).pick_file()
                {
                    let read = Table::read(&path);
                    if read.is_ok() {
                        colours.cube = Some(Cube::at(&path));
                        changed = true;
                    }
                    ui.data_mut(|d| d.insert_temp(problem, read.err().map(|e| format!("{e:#}"))));
                }
                if let Some(cube) = colours.cube {
                    if theme::micro_btn(ui, "×").on_hover_text("Leave the table out").clicked() {
                        colours.cube = None;
                        changed = true;
                    }
                    ui.add(egui::Label::new(theme::mono(cube.name(), 11.0, ACCENT_HI)).truncate()).on_hover_text(cube.path().display().to_string());
                }
            });
        });
        if let Some(Some(why)) = ui.data(|d| d.get_temp::<Option<String>>(problem)) {
            ui.label(theme::mono(why, 10.5, BAD));
        }
    });
    // It opens at the lower end of the panel, where most of it would be out of sight.
    if shown.openness > 0.0 && shown.openness < 1.0
        && let Some(body) = &shown.body_response
    {
        body.scroll_to_me(None);
    }
    changed
}
