//! The Layers panel: the selected layer's blend mode and opacity, the stack top first (visibility, kind, name, problems,
//! mask), and a footer to add / mask / move / delete layers.

use anyhow::Result;
use egui::Ui;
use half::f16;
use shaderpaint_core::effect::{self, Effect, Pass};
use shaderpaint_core::gpu::Gpu;
use shaderpaint_core::image_io::LinearImage;
use shaderpaint_core::layers::{BlendMode, Layer, LayerContent};

use std::sync::Arc;

use egui::{Color32, Rect, Sense, Stroke, Vec2};
use shaderpaint_core::layers::LayerMask;

use crate::canvas::{self, CanvasDraw, CanvasPipeline, CanvasView};
use crate::document::Document;
use crate::editor::{Action, SrvHandles};
use crate::icons::{self, Icon};
use crate::selection_ui::MaskCommand;

/// Layers the "Add" buttons create.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NewLayer {
    Shader,
    Generator,
    Blur,
    /// A transparent pixel layer, the canvas size.
    Pixel,
}

impl NewLayer {
    pub fn parse(text: &str) -> Option<NewLayer> {
        match text {
            "shader" => Some(NewLayer::Shader),
            "generator" => Some(NewLayer::Generator),
            "blur" => Some(NewLayer::Blur),
            "pixel" => Some(NewLayer::Pixel),
            _ => None,
        }
    }

    /// The effect and whether it is a generator (None: a pixel layer).
    pub fn effect(self) -> Option<(Effect, bool)> {
        match self {
            NewLayer::Shader => Some((effect::presets::adjustment(), false)),
            NewLayer::Generator => Some((starter_generator(), true)),
            NewLayer::Blur => Some((effect::presets::blur(), false)),
            NewLayer::Pixel => None,
        }
    }
}

/// A generator that shows something at once: the uv gradient, a body to replace.
pub fn starter_generator() -> Effect {
    Effect {
        name: "Generator".into(),
        params: Vec::new(),
        common: String::new(),
        passes: vec![Pass::new(
            "Output",
            "// uv: 0..1 across the canvas, pixel: the pixel's position\nreturn float4(uv, 0.0, 1.0);",
        )],
    }
}

/// Adds a layer of that kind above the selection and selects it.
pub fn add_layer(gpu: &Gpu, document: &mut Document, kind: NewLayer) -> Result<u64> {
    let id: u64 = match kind.effect() {
        Some((effect, generator)) => {
            let name: String = effect.name.clone();
            document.stack.add_effect_layer(&name, effect, generator)
        }
        None => {
            let [width, height]: [u32; 2] = document.size();
            let transparent: LinearImage =
                LinearImage { width, height, pixels: vec![f16::ZERO; width as usize * height as usize * 4] };
            document.stack.add_pixel_layer(gpu, "Pixel layer", &transparent)?
        }
    };
    document.place_above_selection(id);
    Ok(id)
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
        channels: canvas::ALL_CHANNELS,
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
    response.on_hover_text("Mask: click to edit it, Alt+click to view it alone, right-click for more")
}

/// What a list row asked for (applied after the row, when the document is free again).
#[derive(Default)]
struct RowOutcome {
    /// Select the layer; true = its mask is the edit target.
    select: Option<bool>,
    view_mask: bool,
    delete: bool,
}

/// What the mask menu needs to know about a layer.
struct MaskInfo {
    /// None: no mask; Some(enabled).
    mask: Option<bool>,
    pixel: bool,
    selection_active: bool,
    id: u64,
}

pub fn layers_ui(
    ui: &mut Ui,
    document: &mut Document,
    actions: &mut Vec<Action>,
    mask_view: &mut Option<u64>,
    canvas_pipeline: &Arc<CanvasPipeline>,
    srv_handles: SrvHandles,
) {
    let selected_index: Option<usize> = document.selected.and_then(|id: u64| document.stack.index_of(id));
    let count: usize = document.stack.layers.len();
    let mut move_to: Option<usize> = None;
    let mut delete: bool = false;
    let selected_mask: Option<MaskInfo> = selected_index.map(|index| mask_info(document, index));
    egui::Panel::bottom("layers footer").resizable(false).show(ui, |ui: &mut Ui| {
        ui.horizontal(|ui: &mut Ui| {
            ui.menu_button(icons::text(Icon::Plus), |ui: &mut Ui| add_menu(ui, actions))
                .response
                .on_hover_text("Add a layer");
            ui.add_enabled_ui(selected_mask.is_some(), |ui: &mut Ui| {
                ui.menu_button(icons::text(Icon::Contrast), |ui: &mut Ui| {
                    if let Some(info) = &selected_mask {
                        mask_menu(ui, info, actions, mask_view);
                    }
                })
                .response
                .on_hover_text("Layer mask")
            });
            let index: usize = selected_index.unwrap_or(0);
            let (up, down): (bool, bool) =
                (selected_index.is_some() && index + 1 < count, selected_index.is_some() && index > 0);
            if icons::button_enabled(ui, up, Icon::ArrowUp, "Move up").clicked() {
                move_to = Some(index + 1);
            }
            if icons::button_enabled(ui, down, Icon::ArrowDown, "Move down").clicked() {
                move_to = Some(index - 1);
            }
            delete = icons::button_enabled(ui, selected_index.is_some(), Icon::Trash2, "Delete the layer").clicked();
        });
    });

    // The selected layer's blend mode and opacity, above the list
    match selected_index {
        Some(index) => {
            let layer: &mut Layer = &mut document.stack.layers[index];
            ui.horizontal(|ui: &mut Ui| {
                egui::ComboBox::from_id_salt("blend mode")
                    .selected_text(layer.blend.label())
                    .show_ui(ui, |ui: &mut Ui| {
                        for mode in BlendMode::ALL {
                            ui.selectable_value(&mut layer.blend, mode, mode.label());
                        }
                    })
                    .response
                    .on_hover_text("Blend mode");
                ui.add(egui::Slider::new(&mut layer.opacity, 0.0..=1.0)).on_hover_text("Opacity");
            });
            hang_notice(ui, document, index);
        }
        None if document.stack.layers.is_empty() => {
            ui.weak("No layers yet. Start with:");
            empty_buttons(ui, actions);
        }
        None => {
            ui.weak("Select a layer");
        }
    }
    ui.separator();

    let renaming_id: egui::Id = egui::Id::unique("renaming layer");
    let mut renaming: Option<u64> = ui.data(|data| data.get_temp::<u64>(renaming_id));
    egui::ScrollArea::vertical().id_salt("layer list").show(ui, |ui: &mut Ui| {
        for index in (0..document.stack.layers.len()).rev() {
            let selected: bool = Some(index) == selected_index;
            let outcome: RowOutcome = layer_row(
                ui,
                document,
                index,
                selected,
                &mut renaming,
                actions,
                mask_view,
                canvas_pipeline,
                srv_handles,
            );
            let id: u64 = document.stack.layers[index].id;
            if let Some(edit_mask) = outcome.select {
                document.selected = Some(id);
                document.edit_mask = edit_mask;
            }
            if outcome.view_mask {
                *mask_view = if *mask_view == Some(id) { None } else { Some(id) };
            }
            if outcome.delete {
                actions.push(Action::DeleteLayer(id));
            }
        }
    });
    ui.data_mut(|data| match renaming {
        Some(id) => {
            data.insert_temp(renaming_id, id);
        }
        None => data.remove::<u64>(renaming_id),
    });

    if let Some(index) = selected_index {
        if let Some(target) = move_to {
            let layer: Layer = document.stack.layers.remove(index);
            document.stack.layers.insert(target, layer);
        } else if delete {
            actions.push(Action::DeleteLayer(document.stack.layers[index].id));
        }
    }
}

fn mask_info(document: &Document, index: usize) -> MaskInfo {
    let layer: &Layer = &document.stack.layers[index];
    MaskInfo {
        mask: layer.mask.as_ref().map(|mask| mask.enabled),
        pixel: matches!(layer.content, LayerContent::Pixel(_)),
        selection_active: document.stack.selection_active,
        id: layer.id,
    }
}

/// One layer: visibility, kind, name (double-click renames), problems, mask thumbnail.
#[allow(clippy::too_many_arguments)]
fn layer_row(
    ui: &mut Ui,
    document: &mut Document,
    index: usize,
    selected: bool,
    renaming: &mut Option<u64>,
    actions: &mut Vec<Action>,
    mask_view: &mut Option<u64>,
    canvas_pipeline: &Arc<CanvasPipeline>,
    srv_handles: SrvHandles,
) -> RowOutcome {
    let mut outcome: RowOutcome = RowOutcome::default();
    let size: [u32; 2] = document.size();
    let editing_mask: bool = selected && document.edit_mask;
    let info: MaskInfo = mask_info(document, index);
    let layer: &mut Layer = &mut document.stack.layers[index];
    let id: u64 = layer.id;
    ui.horizontal(|ui: &mut Ui| {
        let (eye, tooltip): (Icon, &str) = if layer.visible { (Icon::Eye, "Hide") } else { (Icon::EyeOff, "Show") };
        if icons::button(ui, eye, tooltip).clicked() {
            layer.visible = !layer.visible;
        }
        let kind: Icon = match &layer.content {
            LayerContent::Pixel(_) => Icon::Image,
            LayerContent::Effect(effect_layer) if effect_layer.generator => Icon::Sparkles,
            LayerContent::Effect(_) => Icon::Blend,
        };
        ui.label(icons::text(kind).color(ui.visuals().weak_text_color()))
            .on_hover_text(format!("{} layer", layer.kind_label()));
        if *renaming == Some(id) {
            let response: egui::Response = ui.add(egui::TextEdit::singleline(&mut layer.name).desired_width(140.0));
            if response.lost_focus() {
                *renaming = None;
            } else if !response.has_focus() {
                response.request_focus();
            }
            // One name: the effect's follows the layer's
            let name: String = layer.name.clone();
            if let Some(effect_layer) = layer.effect_mut() {
                effect_layer.effect.name = name;
            }
        } else {
            let response: egui::Response =
                ui.add(egui::Button::selectable(selected && !editing_mask, layer.name.as_str()));
            if response.clicked() {
                outcome.select = Some(false);
            }
            if response.double_clicked() {
                *renaming = Some(id);
            }
            response.on_hover_text("Double-click to rename, right-click for more").context_menu(|ui: &mut Ui| {
                outcome.select = Some(false);
                if ui.button("Rename").clicked() {
                    *renaming = Some(id);
                }
                if ui.button(icons::labelled(Icon::Trash2, "Delete")).clicked() {
                    outcome.delete = true;
                }
                ui.separator();
                mask_menu(ui, &info, actions, mask_view);
            });
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui: &mut Ui| {
            if let Some(mask) = &layer.mask {
                let response: egui::Response =
                    mask_thumbnail(ui, mask, size, canvas_pipeline, srv_handles, editing_mask);
                if response.clicked() {
                    outcome.select = Some(true);
                    outcome.view_mask = ui.input(|input| input.modifiers.alt);
                }
                response.context_menu(|ui: &mut Ui| {
                    outcome.select = Some(true);
                    mask_menu(ui, &info, actions, mask_view);
                });
            }
            let problem: Option<&str> = match &layer.content {
                LayerContent::Effect(effect_layer) if effect_layer.hang.is_some() => Some("Disabled after a GPU hang"),
                LayerContent::Effect(effect_layer)
                    if !effect_layer.diagnostics.is_empty() || !effect_layer.problems.is_empty() =>
                {
                    Some("Errors: see the Effect panel (the last good version still renders)")
                }
                _ => None,
            };
            if let Some(problem) = problem {
                ui.label(icons::text(Icon::TriangleAlert).color(ui.visuals().error_fg_color)).on_hover_text(problem);
            }
        });
    });
    outcome
}

/// The Add menu: the layer kinds.
fn add_menu(ui: &mut Ui, actions: &mut Vec<Action>) {
    for (icon, label, tooltip, action) in [
        (
            Icon::Blend,
            "Shader",
            "Adjusts the composite below it (limited to the selection)",
            Action::AddLayer(NewLayer::Shader),
        ),
        (Icon::Sparkles, "Generator", "Draws an image over what is below", Action::AddLayer(NewLayer::Generator)),
        (Icon::Layers, "Blur", "A two-pass shader layer", Action::AddLayer(NewLayer::Blur)),
        (Icon::Image, "Pixel layer", "A transparent layer to paint on", Action::AddLayer(NewLayer::Pixel)),
        (Icon::ImagePlus, "Image…", "A pixel layer from a file the canvas size", Action::AddImageLayer(None)),
    ] {
        if ui.button(icons::labelled(icon, label)).on_hover_text(tooltip).clicked() {
            actions.push(action);
        }
    }
}

/// The empty stack's starting points.
fn empty_buttons(ui: &mut Ui, actions: &mut Vec<Action>) {
    ui.horizontal_wrapped(|ui: &mut Ui| {
        for (icon, label, tooltip, action) in [
            (
                Icon::Sparkles,
                "Generator",
                "A shader that draws an image from nothing",
                Action::AddLayer(NewLayer::Generator),
            ),
            (Icon::Blend, "Shader", "A shader that adjusts what is below it", Action::AddLayer(NewLayer::Shader)),
            (Icon::Image, "Pixel layer", "A transparent layer to paint on", Action::AddLayer(NewLayer::Pixel)),
            (Icon::ImagePlus, "Image…", "A pixel layer from a file", Action::AddImageLayer(None)),
        ] {
            if ui.button(icons::labelled(icon, label)).on_hover_text(tooltip).clicked() {
                actions.push(action);
            }
        }
    });
}

/// A layer's mask: add one, or toggle / invert / view / delete / apply it.
fn mask_menu(ui: &mut Ui, info: &MaskInfo, actions: &mut Vec<Action>, mask_view: &mut Option<u64>) {
    match info.mask {
        None => {
            for (label, command, enabled) in [
                ("Add mask: reveal all", MaskCommand::RevealAll, true),
                ("Add mask: hide all", MaskCommand::HideAll, true),
                ("Add mask from the selection", MaskCommand::FromSelection, info.selection_active),
            ] {
                if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                    actions.push(Action::Mask(command));
                }
            }
        }
        Some(enabled) => {
            if ui.add(egui::Button::selectable(enabled, "Mask enabled")).clicked() {
                actions.push(Action::Mask(MaskCommand::Toggle));
            }
            if ui.button("Invert mask").clicked() {
                actions.push(Action::Mask(MaskCommand::Invert));
            }
            let viewing: bool = *mask_view == Some(info.id);
            if ui.add(egui::Button::selectable(viewing, "View the mask alone (Alt+click)")).clicked() {
                *mask_view = if viewing { None } else { Some(info.id) };
            }
            if ui.button("Delete mask").clicked() {
                actions.push(Action::Mask(MaskCommand::Delete));
            }
            if ui
                .add_enabled(info.pixel, egui::Button::new("Apply mask"))
                .on_hover_text("Bake into the pixels' alpha")
                .on_disabled_hover_text("Only a pixel layer's mask can be baked into its pixels")
                .clicked()
            {
                actions.push(Action::Mask(MaskCommand::Apply));
            }
        }
    }
}

/// An effect disabled after a GPU hang: say so, offer to run it again.
fn hang_notice(ui: &mut Ui, document: &mut Document, index: usize) {
    let id: u64 = document.stack.layers[index].id;
    let hang: Option<String> = document.stack.layers[index].effect().and_then(|effect_layer| effect_layer.hang.clone());
    if let Some(hang) = hang {
        ui.horizontal_wrapped(|ui: &mut Ui| {
            ui.label(icons::text(Icon::TriangleAlert).color(ui.visuals().error_fg_color));
            ui.colored_label(ui.visuals().error_fg_color, format!("Disabled: {hang}"));
            if ui.button("Re-enable").on_hover_text("Run it again (it may hang the GPU again)").clicked() {
                document.stack.reenable(id);
            }
            ui.weak("or change its code");
        });
    }
}
