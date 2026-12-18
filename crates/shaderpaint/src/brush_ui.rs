//! The brush tools on the canvas: options, pen pressure, strokes. A stroke lives in the document while the button is
//! down; the app records its dabs into each frame and commits it (one undo step) when it ends.

use egui::{Color32, Event, PointerButton, Pos2, Stroke as Line, Ui};
use shaderpaint_core::brush::{BrushMode, BrushSettings, Stroke};
use shaderpaint_core::layers::{Layer, TileTarget};

use crate::document::Document;
use crate::icons::{self, Icon};
use crate::selection_ui::Tool;

#[derive(Default)]
pub struct BrushState {
    pub settings: BrushSettings,
    /// The shader layer the shader brush paints.
    pub effect_layer: Option<u64>,
    /// The pen's eraser end is down (pen flags from WM_POINTER).
    pub pen_eraser: bool,
    /// Where and how hard the pen last touched (`Event::Touch`), in points.
    touch: Option<(Pos2, Option<f32>)>,
    stroking: bool,
}

pub fn is_brush(tool: Tool) -> bool {
    matches!(tool, Tool::Brush | Tool::Eraser | Tool::ShaderBrush)
}

/// The history label of a stroke.
pub fn stroke_label(stroke: &Stroke) -> String {
    let tool: &str = match stroke.mode {
        BrushMode::Paint => "Brush",
        BrushMode::Erase => "Eraser",
        BrushMode::Shader => "Shader brush",
    };
    match stroke.target {
        TileTarget::Mask(_) => format!("{tool} (mask)"),
        _ => tool.to_string(),
    }
}

impl BrushState {
    /// The options bar's brush options.
    pub fn options_ui(&mut self, ui: &mut Ui, tool: Tool, document: Option<&mut Document>) {
        let settings: &mut BrushSettings = &mut self.settings;
        for (label, value, range, speed, tooltip) in [
            ("Size", &mut settings.size, 1.0..=1000.0, 0.5, "Diameter in image pixels"),
            ("Hardness", &mut settings.hardness, 0.0..=1.0, 0.01, "1 = hard edge, 0 = soft to the centre"),
            ("Opacity", &mut settings.opacity, 0.0..=1.0, 0.01, "The most one stroke can cover"),
            ("Flow", &mut settings.flow, 0.01..=1.0, 0.01, "How much each dab adds"),
        ] {
            ui.label(label).on_hover_text(tooltip);
            let suffix: &str = if label == "Size" { " px" } else { "" };
            ui.add(egui::DragValue::new(value).range(range).speed(speed).suffix(suffix)).on_hover_text(tooltip);
        }
        if tool == Tool::Brush {
            egui::color_picker::color_edit_button_rgb(ui, &mut settings.color)
                .on_hover_text("Brush colour (linear); masks take its luminance");
        }
        ui.menu_button(icons::text(Icon::PenTool), |ui: &mut Ui| {
            ui.checkbox(&mut settings.pressure_size, "Pressure → size");
            ui.checkbox(&mut settings.pressure_opacity, "Pressure → flow");
        })
        .response
        .on_hover_text("Pen pressure");
        ui.menu_button(icons::text(Icon::Ellipsis), |ui: &mut Ui| {
            ui.horizontal(|ui: &mut Ui| {
                ui.label("Spacing");
                ui.add(egui::DragValue::new(&mut settings.spacing).range(0.01..=2.0).speed(0.01))
                    .on_hover_text("Distance between dabs, as a fraction of the size");
            });
        })
        .response
        .on_hover_text("More brush settings");
        if tool == Tool::ShaderBrush
            && let Some(document) = document
        {
            self.effect_picker(ui, document);
        }
    }

    fn effect_picker(&mut self, ui: &mut Ui, document: &mut Document) {
        let effects: Vec<(u64, String)> = document
            .stack
            .layers
            .iter()
            .filter(|layer: &&Layer| layer.effect().is_some())
            .map(|layer: &Layer| (layer.id, layer.name.clone()))
            .collect();
        if self.effect_layer.is_some_and(|id| !effects.iter().any(|(effect, _)| *effect == id)) {
            self.effect_layer = None;
        }
        let current: String = self
            .effect_layer
            .and_then(|id| effects.iter().find(|(effect, _)| *effect == id))
            .map_or("none".into(), |(_, name)| name.clone());
        ui.separator();
        ui.label("Effect");
        let mut create: bool = false;
        egui::ComboBox::from_id_salt("brush effect")
            .selected_text(current)
            .show_ui(ui, |ui: &mut Ui| {
                for (id, name) in &effects {
                    ui.selectable_value(&mut self.effect_layer, Some(*id), name);
                }
                ui.separator();
                create = ui
                    .button(icons::labelled(Icon::Plus, "New brush effect"))
                    .on_hover_text("A hidden shader layer to edit in the Effect panel")
                    .clicked();
            })
            .response
            .on_hover_text("The shader layer whose effect the brush paints, evaluated on the painted layer's pixels");
        if create {
            let (effect, generator) = crate::layers_ui::NewLayer::Shader.effect().expect("an effect");
            let id: u64 = document.stack.add_effect_layer("Brush effect", effect, generator);
            if let Some(layer) = document.stack.layer_mut(id) {
                layer.visible = false;
            }
            self.effect_layer = Some(id);
        }
    }

    /// Brush input on the canvas: starts a stroke on a press, adds the pointer's path with its pressure, ends it on
    /// release. Returns an error message for the status bar.
    pub fn canvas_input(
        &mut self,
        ui: &Ui,
        response: &egui::Response,
        to_image: &dyn Fn(Pos2) -> Pos2,
        tool: Tool,
        document: &mut Document,
    ) -> Option<String> {
        if document.stroke.is_none() {
            self.stroking = false;
        }
        if !is_brush(tool) {
            return None;
        }
        let events: Vec<Event> = ui.input(|input| input.events.clone());
        let mut error: Option<String> = None;
        // egui-winit follows a pen's Touch event with pointer events at the same position; other pointer events are
        // the mouse (pressure 1)
        let pressure_at = |touch: Option<(Pos2, Option<f32>)>, position: Pos2| -> f32 {
            match touch {
                Some((at, force)) if at.distance(position) < 0.01 => force.unwrap_or(1.0),
                _ => 1.0,
            }
        };
        for event in events {
            match event {
                Event::Touch { pos, force, .. } => self.touch = Some((pos, force)),
                Event::PointerMoved(position) => {
                    if self.stroking
                        && let Some(stroke) = &mut document.stroke
                    {
                        let pressure: f32 = pressure_at(self.touch, position);
                        let point: Pos2 = to_image(position);
                        stroke.add_point([point.x, point.y], pressure);
                    }
                }
                Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, .. } => {
                    if document.stroke.is_none() && response.hovered() && response.rect.contains(pos) {
                        let pressure: f32 = pressure_at(self.touch, pos);
                        match self.begin(tool, document) {
                            Ok(mut stroke) => {
                                let point: Pos2 = to_image(pos);
                                stroke.add_point([point.x, point.y], pressure);
                                document.stroke = Some(stroke);
                                document.stroke_done = false;
                                self.stroking = true;
                            }
                            Err(message) => error = Some(message),
                        }
                    }
                }
                Event::PointerButton { button: PointerButton::Primary, pressed: false, .. } | Event::PointerGone
                    if self.stroking =>
                {
                    document.stroke_done = true;
                    self.stroking = false;
                }
                _ => {}
            }
        }
        if self.stroking && !ui.input(|input| input.pointer.primary_down()) {
            document.stroke_done = true;
            self.stroking = false;
        }
        error
    }

    fn begin(&self, tool: Tool, document: &Document) -> Result<Stroke, String> {
        let id: u64 = document.selected.ok_or("select a layer to paint on")?;
        let layer: &Layer = document.stack.layers.iter().find(|layer| layer.id == id).ok_or("no such layer")?;
        let target: TileTarget =
            if document.edit_mask && layer.mask.is_some() { TileTarget::Mask(id) } else { TileTarget::Pixels(id) };
        let mode: BrushMode = match tool {
            _ if self.pen_eraser => BrushMode::Erase,
            Tool::Eraser => BrushMode::Erase,
            Tool::ShaderBrush => BrushMode::Shader,
            _ => BrushMode::Paint,
        };
        Stroke::new(&document.stack, target, mode, self.settings, self.effect_layer).map_err(|error| {
            if target == TileTarget::Pixels(id) && layer.effect().is_some() {
                format!("{}: paint on a pixel layer or a layer mask", layer.name)
            } else {
                format!("{error:#}")
            }
        })
    }

    /// The brush outline under the pointer. `scale` = screen points per image pixel.
    pub fn paint_cursor(&self, painter: &egui::Painter, position: Pos2, scale: f32) {
        let radius: f32 = (self.settings.size * 0.5 * scale).max(1.5);
        painter.circle_stroke(position, radius + 0.5, Line::new(1.0, Color32::BLACK));
        painter.circle_stroke(position, radius, Line::new(1.0, Color32::WHITE));
    }
}
