//! The History panel: every step, the current one highlighted; a click jumps there.

use egui::{Rect, RichText, Ui};
use shaderpaint_core::history::History;

use crate::editor::Action;

/// `rows` receives each row's rect (Start first), for scripted clicks.
pub fn history_ui(ui: &mut Ui, history: &History, actions: &mut Vec<Action>, rows: &mut Vec<Rect>) {
    rows.clear();
    let (labels, position) = history.steps();
    ui.horizontal(|ui: &mut Ui| {
        if ui.add_enabled(history.can_undo(), egui::Button::new("Undo")).clicked() {
            actions.push(Action::Undo);
        }
        if ui.add_enabled(history.can_redo(), egui::Button::new("Redo")).clicked() {
            actions.push(Action::Redo);
        }
    });
    ui.weak(format!(
        "{} step(s), {:.1} of {} MB{}",
        labels.len(),
        history.bytes() as f64 / (1024.0 * 1024.0),
        history.budget / (1024 * 1024),
        if history.dropped > 0 { format!(", {} oldest dropped", history.dropped) } else { String::new() }
    ));
    ui.separator();
    egui::ScrollArea::vertical().id_salt("history list").stick_to_bottom(true).show(ui, |ui: &mut Ui| {
        let start: RichText = RichText::new(if history.dropped > 0 { "(oldest kept)" } else { "Start" });
        let response = ui.selectable_label(position == 0, start);
        rows.push(response.rect);
        if response.clicked() {
            actions.push(Action::HistoryJump(0));
        }
        for (index, label) in labels.iter().enumerate() {
            let applied: bool = index < position;
            let text: RichText = if applied { RichText::new(*label) } else { RichText::new(*label).weak().italics() };
            let response = ui.selectable_label(index + 1 == position, text);
            rows.push(response.rect);
            if response.clicked() {
                actions.push(Action::HistoryJump(index + 1));
            }
        }
    });
}
