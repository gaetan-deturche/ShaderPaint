//! The Layers panel: the stack top first, the selected layer's name / visibility / opacity / blend mode.

use egui::Ui;
use shaderpaint_core::effect::{self, Effect};
use shaderpaint_core::layers::{BlendMode, Layer, LayerContent};

use std::sync::Arc;

use egui::{Color32, Rect, Sense, Stroke, Vec2};
use shaderpaint_core::layers::LayerMask;

use crate::canvas::{CanvasDraw, CanvasPipeline, CanvasView};
use crate::document::Document;
use crate::editor::{Action, SrvHandles};
use crate::selection_ui::MaskCommand;

/// Layers the "Add" buttons create.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NewLayer {
    Shader,
    Generator,
    Blur,
}

impl NewLayer {
    pub fn parse(text: &str) -> Option<NewLayer> {
        match text {
            "shader" => Some(NewLayer::Shader),
            "generator" => Some(NewLayer::Generator),
            "blur" => Some(NewLayer::Blur),
            _ => None,
        }
    }

    pub fn effect(self) -> (Effect, bool) {
        match self {
            NewLayer::Shader => (effect::presets::adjustment(), false),
            NewLayer::Generator => (effect::presets::generator(), true),
            NewLayer::Blur => (effect::presets::blur(), false),
        }
    }
}

/// Adds a layer of that kind above the selection and selects it.
pub fn add_layer(document: &mut Document, kind: NewLayer) -> u64 {
    let (effect, generator): (Effect, bool) = kind.effect();
    let name: String = effect.name.clone();
    let id: u64 = document.stack.add_effect_layer(&name, effect, generator);
    document.place_above_selection(id);
    id
}

const THUMBNAIL: f32 = 22.0;

/// A layer mask's thumbnail, drawn by the canvas pipeline (the mask read as grey).
fn mask_thumbnail(
    ui: &mut Ui,
    mask: &LayerMask,
    size: [u32; 2],
    canvas_pipeline: &Arc<CanvasPipeline>,
    srv_handles: SrvHandles,
    highlighted: bool,
) -> egui::Response {
    let aspect: f32 = size[0] as f32 / size[1] as f32;
    let thumbnail: Vec2 =
        if aspect >= 1.0 { Vec2::new(THUMBNAIL, THUMBNAIL / aspect) } else { Vec2::new(THUMBNAIL * aspect, THUMBNAIL) };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(THUMBNAIL), Sense::click());
    let image_rect: Rect = Rect::from_center_size(rect.center(), thumbnail);
    let pixels_per_point: f32 = ui.ctx().pixels_per_point();
    let zoom: f32 = image_rect.width() * pixels_per_point / size[0] as f32;
    let offset: Vec2 = (image_rect.min - rect.min) * pixels_per_point;
    let draw: CanvasDraw = CanvasDraw {
        image_srv: srv_handles.handle(mask.slot.preview_srv),
        image_size: size,
        view: CanvasView { zoom, offset },
        exposure: 0.0,
        selection_srv: None,
        mask_view: true,
        time: 0.0,
    };
    ui.painter().with_clip_rect(rect).add(canvas_pipeline.shape(rect, draw));
    let color: Color32 = if highlighted { ui.visuals().selection.stroke.color } else { ui.visuals().weak_text_color() };
    ui.painter().rect_stroke(
        image_rect.expand(1.0),
        0.0,
        Stroke::new(if highlighted { 2.0 } else { 1.0 }, color),
        egui::StrokeKind::Outside,
    );
    if !mask.enabled {
        ui.painter().line_segment([image_rect.left_top(), image_rect.right_bottom()], Stroke::new(2.0, Color32::RED));
    }
    response.on_hover_text("Mask: click to edit it, Alt+click to show it alone")
}

pub fn layers_ui(
    ui: &mut Ui,
    document: &mut Document,
    actions: &mut Vec<Action>,
    mask_view: &mut Option<u64>,
    canvas_pipeline: &Arc<CanvasPipeline>,
    srv_handles: SrvHandles,
) {
    ui.horizontal_wrapped(|ui: &mut Ui| {
        if ui.button("+ Shader").on_hover_text("Adjusts the composite below it (limited to the selection)").clicked() {
            actions.push(Action::AddLayer(NewLayer::Shader));
        }
        if ui.button("+ Generator").on_hover_text("Draws an image over what is below").clicked() {
            actions.push(Action::AddLayer(NewLayer::Generator));
        }
        if ui.button("+ Blur").on_hover_text("A two-pass shader layer").clicked() {
            actions.push(Action::AddLayer(NewLayer::Blur));
        }
        if ui.button("+ Image…").on_hover_text("A pixel layer from a file the canvas size").clicked() {
            actions.push(Action::AddImageLayer(None));
        }
    });
    ui.separator();

    let selected_index: Option<usize> = document.selected.and_then(|id: u64| document.stack.index_of(id));
    let size: [u32; 2] = document.size();
    egui::ScrollArea::vertical().id_salt("layer list").max_height(ui.available_height() * 0.6).show(
        ui,
        |ui: &mut Ui| {
            for index in (0..document.stack.layers.len()).rev() {
                let layer: &mut Layer = &mut document.stack.layers[index];
                ui.horizontal(|ui: &mut Ui| {
                    if ui.checkbox(&mut layer.visible, "").on_hover_text("Visible").changed() {
                        ui.ctx().request_repaint();
                    }
                    let status: &str = match &layer.content {
                        LayerContent::Effect(effect_layer) if effect_layer.hang.is_some() => " (disabled: GPU hang)",
                        LayerContent::Effect(effect_layer)
                            if !effect_layer.diagnostics.is_empty() || !effect_layer.problems.is_empty() =>
                        {
                            " (errors)"
                        }
                        _ => "",
                    };
                    let label: String = format!("{}  ·  {}{status}", layer.name, layer.kind_label());
                    let selected: bool = Some(index) == selected_index;
                    if ui.selectable_label(selected && !document.edit_mask, label).clicked() {
                        document.selected = Some(layer.id);
                        document.edit_mask = false;
                    }
                    if let Some(mask) = &layer.mask {
                        let highlighted: bool = selected && document.edit_mask;
                        let response = mask_thumbnail(ui, mask, size, canvas_pipeline, srv_handles, highlighted);
                        if response.clicked() {
                            document.selected = Some(layer.id);
                            document.edit_mask = true;
                            if ui.input(|input| input.modifiers.alt) {
                                *mask_view = if *mask_view == Some(layer.id) { None } else { Some(layer.id) };
                            }
                        }
                    }
                });
            }
        },
    );
    ui.separator();

    let Some(index) = selected_index else {
        ui.weak("Select a layer");
        return;
    };
    let count: usize = document.stack.layers.len();
    let mut move_to: Option<usize> = None;
    let mut delete: bool = false;
    {
        let layer: &mut Layer = &mut document.stack.layers[index];
        egui::Grid::new("layer properties").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui: &mut Ui| {
            ui.label("Name");
            ui.text_edit_singleline(&mut layer.name);
            ui.end_row();
            ui.label("Opacity");
            ui.add(egui::Slider::new(&mut layer.opacity, 0.0..=1.0));
            ui.end_row();
            ui.label("Blend");
            egui::ComboBox::from_id_salt("blend mode").selected_text(layer.blend.label()).show_ui(ui, |ui: &mut Ui| {
                for mode in BlendMode::ALL {
                    ui.selectable_value(&mut layer.blend, mode, mode.label());
                }
            });
            ui.end_row();
        });
    }
    ui.horizontal(|ui: &mut Ui| {
        if ui.add_enabled(index + 1 < count, egui::Button::new("Up")).clicked() {
            move_to = Some(index + 1);
        }
        if ui.add_enabled(index > 0, egui::Button::new("Down")).clicked() {
            move_to = Some(index - 1);
        }
        if ui.button("Delete").clicked() {
            delete = true;
        }
    });
    let id: u64 = document.stack.layers[index].id;
    let hang: Option<String> = document.stack.layers[index].effect().and_then(|effect_layer| effect_layer.hang.clone());
    if let Some(hang) = hang {
        ui.separator();
        ui.colored_label(ui.visuals().error_fg_color, format!("Disabled: {hang}"));
        ui.horizontal(|ui: &mut Ui| {
            if ui.button("Re-enable").on_hover_text("Run it again (it may hang the GPU again)").clicked() {
                document.stack.reenable(id);
            }
            ui.weak("or change its code");
        });
    }
    mask_controls(ui, document, index, actions, mask_view);
    if let Some(target) = move_to {
        let layer: Layer = document.stack.layers.remove(index);
        document.stack.layers.insert(target, layer);
    }
    if delete {
        let id: u64 = document.stack.layers[index].id;
        actions.push(Action::DeleteLayer(id));
    }
}

/// The selected layer's mask: add one, or toggle / invert / view / delete / apply it.
fn mask_controls(
    ui: &mut Ui,
    document: &Document,
    index: usize,
    actions: &mut Vec<Action>,
    mask_view: &mut Option<u64>,
) {
    let layer: &Layer = &document.stack.layers[index];
    ui.separator();
    match &layer.mask {
        None => {
            ui.horizontal_wrapped(|ui: &mut Ui| {
                ui.label("Add mask");
                if ui.button("Reveal all").clicked() {
                    actions.push(Action::Mask(MaskCommand::RevealAll));
                }
                if ui.button("Hide all").clicked() {
                    actions.push(Action::Mask(MaskCommand::HideAll));
                }
                if ui.add_enabled(document.stack.selection_active, egui::Button::new("From selection")).clicked() {
                    actions.push(Action::Mask(MaskCommand::FromSelection));
                }
            });
        }
        Some(mask) => {
            ui.horizontal_wrapped(|ui: &mut Ui| {
                ui.label(if document.edit_mask { "Mask (editing)" } else { "Mask" });
                if ui.selectable_label(mask.enabled, "Enabled").clicked() {
                    actions.push(Action::Mask(MaskCommand::Toggle));
                }
                if ui.button("Invert").clicked() {
                    actions.push(Action::Mask(MaskCommand::Invert));
                }
                let viewing: bool = *mask_view == Some(layer.id);
                if ui.selectable_label(viewing, "View alone").clicked() {
                    *mask_view = if viewing { None } else { Some(layer.id) };
                }
                if ui.button("Delete").clicked() {
                    actions.push(Action::Mask(MaskCommand::Delete));
                }
                let pixel: bool = matches!(layer.content, LayerContent::Pixel(_));
                if ui
                    .add_enabled(pixel, egui::Button::new("Apply"))
                    .on_hover_text("Bake into the pixels' alpha")
                    .clicked()
                {
                    actions.push(Action::Mask(MaskCommand::Apply));
                }
            });
        }
    }
}
