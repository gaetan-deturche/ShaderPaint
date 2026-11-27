//! Canvas operations UI: the Image menu, the resize / canvas size / rotate dialogs, and the crop tool.

use egui::{Color32, Pos2, Rect, Stroke, Ui};
use shaderpaint_core::canvas_ops::{Anchor, CanvasOp, Filter};

use crate::canvas::CanvasView;
use crate::editor::Action;

#[derive(Clone, PartialEq, Debug)]
pub enum Dialog {
    Resize { width: u32, height: u32, filter: Filter, keep_aspect: bool },
    CanvasSize { width: u32, height: u32, anchor: Anchor, fill: [f32; 4] },
    Rotate { degrees: f32 },
}

/// The crop rectangle being drawn on the canvas (image pixels: x, y, width, height).
#[derive(Clone, Default, PartialEq, Debug)]
pub struct CropTool {
    pub rect: Option<[u32; 4]>,
    drag_start: Option<Pos2>,
}

impl CropTool {
    /// The whole canvas, to start from.
    pub fn full(width: u32, height: u32) -> CropTool {
        CropTool { rect: Some([0, 0, width, height]), drag_start: None }
    }

    pub fn op(&self) -> Option<CanvasOp> {
        self.rect.filter(|rect| rect[2] > 0 && rect[3] > 0).map(|[x, y, width, height]| CanvasOp::Crop {
            x,
            y,
            width,
            height,
        })
    }

    /// A primary drag on the canvas: `image_position` is the pointer in image pixels.
    pub fn drag(&mut self, started: bool, image_position: Pos2, size: [u32; 2]) {
        let clamp = |position: Pos2| -> Pos2 {
            Pos2::new(position.x.round().clamp(0.0, size[0] as f32), position.y.round().clamp(0.0, size[1] as f32))
        };
        if started || self.drag_start.is_none() {
            self.drag_start = Some(clamp(image_position));
        }
        let start: Pos2 = self.drag_start.expect("set");
        let end: Pos2 = clamp(image_position);
        let min: Pos2 = start.min(end);
        let max: Pos2 = start.max(end);
        self.rect = Some([min.x as u32, min.y as u32, (max.x - min.x) as u32, (max.y - min.y) as u32]);
    }

    pub fn end_drag(&mut self) {
        self.drag_start = None;
    }

    /// Dims what the crop removes and outlines the rectangle. `canvas` is the canvas rect in points.
    pub fn paint(
        &self,
        painter: &egui::Painter,
        canvas: Rect,
        view: &CanvasView,
        pixels_per_point: f32,
        size: [u32; 2],
    ) {
        let to_screen = |x: f32, y: f32| -> Pos2 {
            canvas.min + (view.image_to_canvas(Pos2::new(x, y)).to_vec2() / pixels_per_point)
        };
        let image: Rect = Rect::from_min_max(to_screen(0.0, 0.0), to_screen(size[0] as f32, size[1] as f32));
        let Some([x, y, width, height]) = self.rect else {
            painter.rect_stroke(image, 0.0, Stroke::new(1.0, Color32::YELLOW), egui::StrokeKind::Middle);
            return;
        };
        let crop: Rect =
            Rect::from_min_max(to_screen(x as f32, y as f32), to_screen((x + width) as f32, (y + height) as f32));
        let shade: Color32 = Color32::from_black_alpha(150);
        for part in [
            Rect::from_min_max(image.min, Pos2::new(image.max.x, crop.min.y)),
            Rect::from_min_max(Pos2::new(image.min.x, crop.max.y), image.max),
            Rect::from_min_max(Pos2::new(image.min.x, crop.min.y), Pos2::new(crop.min.x, crop.max.y)),
            Rect::from_min_max(Pos2::new(crop.max.x, crop.min.y), Pos2::new(image.max.x, crop.max.y)),
        ] {
            painter.rect_filled(part, 0.0, shade);
        }
        painter.rect_stroke(crop, 0.0, Stroke::new(1.5, Color32::YELLOW), egui::StrokeKind::Middle);
    }
}

/// The Image menu's entries.
pub fn image_menu(
    ui: &mut Ui,
    size: Option<[u32; 2]>,
    crop: &mut Option<CropTool>,
    dialog: &mut Option<Dialog>,
    actions: &mut Vec<Action>,
) {
    let Some([width, height]) = size else {
        ui.weak("No document");
        return;
    };
    if ui.button("Crop…").clicked() {
        *crop = Some(CropTool { rect: Some([0, 0, width, height]), drag_start: None });
    }
    if ui.button("Resize image…").clicked() {
        *dialog = Some(Dialog::Resize { width, height, filter: Filter::Bicubic, keep_aspect: true });
    }
    if ui.button("Canvas size…").clicked() {
        *dialog = Some(Dialog::CanvasSize { width, height, anchor: Anchor::Center, fill: [0.0; 4] });
    }
    ui.separator();
    for (label, op) in [
        ("Rotate 90° clockwise", CanvasOp::RotateClockwise),
        ("Rotate 90° counter-clockwise", CanvasOp::RotateCounterClockwise),
        ("Rotate 180°", CanvasOp::Rotate180),
    ] {
        if ui.button(label).clicked() {
            actions.push(Action::Canvas(op));
        }
    }
    if ui.button("Rotate by angle…").clicked() {
        *dialog = Some(Dialog::Rotate { degrees: 15.0 });
    }
    ui.separator();
    if ui.button("Flip horizontal").clicked() {
        actions.push(Action::Canvas(CanvasOp::FlipHorizontal));
    }
    if ui.button("Flip vertical").clicked() {
        actions.push(Action::Canvas(CanvasOp::FlipVertical));
    }
}

/// The open dialog, if any; OK queues its canvas operation.
pub fn dialog_window(ctx: &egui::Context, dialog: &mut Option<Dialog>, size: [u32; 2], actions: &mut Vec<Action>) {
    let Some(current) = dialog.as_mut() else {
        return;
    };
    let title: &str = match current {
        Dialog::Resize { .. } => "Resize image",
        Dialog::CanvasSize { .. } => "Canvas size",
        Dialog::Rotate { .. } => "Rotate",
    };
    let mut close: bool = false;
    let mut op: Option<CanvasOp> = None;
    egui::Window::new(title).collapsible(false).resizable(false).show(ctx, |ui: &mut Ui| {
        match current {
            Dialog::Resize { width, height, filter, keep_aspect } => {
                let aspect: f32 = size[0] as f32 / size[1] as f32;
                ui.horizontal(|ui: &mut Ui| {
                    ui.label("Width");
                    if ui.add(egui::DragValue::new(width).range(1..=16384)).changed() && *keep_aspect {
                        *height = ((*width as f32 / aspect).round() as u32).max(1);
                    }
                    ui.label("Height");
                    if ui.add(egui::DragValue::new(height).range(1..=16384)).changed() && *keep_aspect {
                        *width = ((*height as f32 * aspect).round() as u32).max(1);
                    }
                });
                ui.checkbox(keep_aspect, "Keep aspect ratio");
                egui::ComboBox::from_label("Filter").selected_text(filter.label()).show_ui(ui, |ui: &mut Ui| {
                    for option in Filter::ALL {
                        ui.selectable_value(filter, option, option.label());
                    }
                });
                op = Some(CanvasOp::Resize { width: *width, height: *height, filter: *filter });
            }
            Dialog::CanvasSize { width, height, anchor, fill } => {
                ui.horizontal(|ui: &mut Ui| {
                    ui.label("Width");
                    ui.add(egui::DragValue::new(width).range(1..=16384));
                    ui.label("Height");
                    ui.add(egui::DragValue::new(height).range(1..=16384));
                });
                ui.label("Anchor");
                egui::Grid::new("anchor grid").show(ui, |ui: &mut Ui| {
                    for (index, option) in Anchor::ALL.iter().enumerate() {
                        let label: &str = if *anchor == *option { "●" } else { "○" };
                        if ui.selectable_label(*anchor == *option, label).clicked() {
                            *anchor = *option;
                        }
                        if index % 3 == 2 {
                            ui.end_row();
                        }
                    }
                });
                ui.horizontal(|ui: &mut Ui| {
                    ui.label("Fill");
                    let mut rgba: egui::Rgba = egui::Rgba::from_rgba_unmultiplied(fill[0], fill[1], fill[2], fill[3]);
                    if egui::color_picker::color_edit_button_rgba(ui, &mut rgba, egui::color_picker::Alpha::OnlyBlend)
                        .changed()
                    {
                        *fill = rgba.to_rgba_unmultiplied();
                    }
                });
                op = Some(CanvasOp::CanvasSize { width: *width, height: *height, anchor: *anchor, fill: *fill });
            }
            Dialog::Rotate { degrees } => {
                ui.horizontal(|ui: &mut Ui| {
                    ui.label("Angle (clockwise)");
                    ui.add(egui::DragValue::new(degrees).speed(0.5).range(-360.0..=360.0).suffix("°"));
                });
                op = Some(CanvasOp::Rotate { degrees: *degrees, fill: [0.0; 4] });
            }
        }
        if let Some(op) = &op {
            let [width, height] = op.new_size(size);
            match op.validate(size) {
                Ok(()) => ui.weak(format!("Result: {width} × {height}")),
                Err(message) => ui.colored_label(ui.visuals().error_fg_color, message),
            };
        }
        ui.horizontal(|ui: &mut Ui| {
            let valid: bool = op.as_ref().is_some_and(|op: &CanvasOp| op.validate(size).is_ok());
            if ui.add_enabled(valid, egui::Button::new("OK")).clicked() {
                actions.push(Action::Canvas(op.expect("valid")));
                close = true;
            }
            if ui.button("Cancel").clicked() {
                close = true;
            }
        });
    });
    if close {
        *dialog = None;
    }
}

/// The crop tool's numeric fields (in the Image panel while cropping).
pub fn crop_panel(ui: &mut Ui, crop: &mut Option<CropTool>, size: [u32; 2], actions: &mut Vec<Action>) {
    let Some(tool) = crop.as_mut() else {
        return;
    };
    ui.separator();
    ui.strong("Crop");
    ui.weak("Drag on the canvas, or type the rectangle; Enter applies");
    let [mut x, mut y, mut width, mut height] = tool.rect.unwrap_or([0, 0, size[0], size[1]]);
    ui.horizontal(|ui: &mut Ui| {
        ui.label("x");
        ui.add(egui::DragValue::new(&mut x).range(0..=size[0] - 1));
        ui.label("y");
        ui.add(egui::DragValue::new(&mut y).range(0..=size[1] - 1));
    });
    let (max_width, max_height): (u32, u32) = (size[0] - x, size[1] - y);
    ui.horizontal(|ui: &mut Ui| {
        ui.label("w");
        ui.add(egui::DragValue::new(&mut width).range(1..=max_width));
        ui.label("h");
        ui.add(egui::DragValue::new(&mut height).range(1..=max_height));
    });
    tool.rect = Some([x, y, width.min(max_width), height.min(max_height)]);
    let op: Option<CanvasOp> = tool.op();
    let (mut apply, mut cancel): (bool, bool) = (false, false);
    ui.horizontal(|ui: &mut Ui| {
        apply = ui.add_enabled(op.is_some(), egui::Button::new("Apply")).clicked();
        cancel = ui.button("Cancel").clicked();
    });
    if apply && let Some(op) = op {
        actions.push(Action::Canvas(op));
    }
    if apply || cancel {
        *crop = None;
    }
}
