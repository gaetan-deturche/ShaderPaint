//! File → New… (Ctrl+N): size and what the document starts with; the last values are kept in the settings file.

use egui::{Key, Ui};
use shaderpaint_core::settings::Settings;

use crate::editor::Action;

/// What a new document starts with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NewStart {
    /// A generator layer, selected, its code open in the Effect panel.
    Generator,
    /// A transparent pixel layer to paint on.
    Pixel,
    /// No layer.
    Empty,
}

impl NewStart {
    pub const ALL: [NewStart; 3] = [NewStart::Generator, NewStart::Pixel, NewStart::Empty];

    /// The settings file's and the `new` script command's word.
    pub fn key(self) -> &'static str {
        match self {
            NewStart::Generator => "generator",
            NewStart::Pixel => "pixel",
            NewStart::Empty => "empty",
        }
    }

    pub fn parse(text: &str) -> Option<NewStart> {
        NewStart::ALL.into_iter().find(|start: &NewStart| start.key() == text)
    }

    fn label(self) -> &'static str {
        match self {
            NewStart::Generator => "Generator",
            NewStart::Pixel => "Empty pixel layer",
            NewStart::Empty => "Nothing",
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            NewStart::Generator => {
                "A shader layer that draws the image from nothing: its code opens in the Effect panel"
            }
            NewStart::Pixel => "A transparent layer to paint on",
            NewStart::Empty => "No layer yet",
        }
    }
}

/// The New dialog's fields.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct NewDialog {
    pub width: u32,
    pub height: u32,
    pub start: NewStart,
}

impl NewDialog {
    pub fn from_settings(settings: &Settings) -> NewDialog {
        NewDialog {
            width: settings.new_width.clamp(1, MAX_SIZE),
            height: settings.new_height.clamp(1, MAX_SIZE),
            start: NewStart::parse(&settings.new_start).unwrap_or(NewStart::Generator),
        }
    }
}

const MAX_SIZE: u32 = 16384;

/// The dialog, while open. OK (or Enter) queues `Action::New` and returns the values to remember.
pub fn new_dialog_window(
    ctx: &egui::Context,
    dialog: &mut Option<NewDialog>,
    actions: &mut Vec<Action>,
) -> Option<NewDialog> {
    let current: &mut NewDialog = dialog.as_mut()?;
    let mut accepted: bool = false;
    let mut close: bool = false;
    let centre: egui::Pos2 = ctx.content_rect().center();
    egui::Window::new("New document")
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(centre)
        .show(ctx, |ui: &mut Ui| {
            ui.horizontal(|ui: &mut Ui| {
                ui.label("Width");
                ui.add(egui::DragValue::new(&mut current.width).range(1..=MAX_SIZE).suffix(" px"));
                ui.label("Height");
                ui.add(egui::DragValue::new(&mut current.height).range(1..=MAX_SIZE).suffix(" px"));
            });
            ui.label("Start with");
            for start in NewStart::ALL {
                ui.radio_value(&mut current.start, start, start.label()).on_hover_text(start.tooltip());
            }
            ui.horizontal(|ui: &mut Ui| {
                accepted |= ui.button("OK").clicked();
                close |= ui.button("Cancel").clicked();
            });
        });
    accepted |= ctx.input(|input| input.key_pressed(Key::Enter));
    close |= ctx.input(|input| input.key_pressed(Key::Escape));
    let chosen: NewDialog = *current;
    if accepted {
        actions.push(Action::New(chosen.width, chosen.height, chosen.start));
    }
    if accepted || close {
        *dialog = None;
    }
    accepted.then_some(chosen)
}
