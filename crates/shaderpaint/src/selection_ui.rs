//! Selection tools (rectangle, ellipse, lasso, polygonal lasso) on the canvas, and the operations a selection limits:
//! fill, clear, copy/paste, crop to selection, layer masks. Every change goes through the document's history.

use std::sync::Arc;

use anyhow::{Result, anyhow};
use egui::{Color32, Modifiers, PointerButton, Pos2, Stroke, Ui};
use half::f16;
use shaderpaint_core::canvas_ops::CanvasOp;
use shaderpaint_core::gpu::Gpu;
use shaderpaint_core::image_io::LinearImage;
use shaderpaint_core::layers::{Layer, LayerContent, TileChange, TileTarget};
use shaderpaint_core::mask::{self, FULL, MaskImage, SelectionMode, Shape};

use crate::document::Document;
use crate::editor::Action;
use crate::icons::{self, Icon};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Hand,
    Rectangle,
    Ellipse,
    Lasso,
    Polygon,
    Crop,
    Brush,
    Eraser,
    ShaderBrush,
}

impl Tool {
    pub const ALL: [Tool; 9] = [
        Tool::Hand,
        Tool::Rectangle,
        Tool::Ellipse,
        Tool::Lasso,
        Tool::Polygon,
        Tool::Crop,
        Tool::Brush,
        Tool::Eraser,
        Tool::ShaderBrush,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tool::Hand => "Hand",
            Tool::Rectangle => "Rectangle",
            Tool::Ellipse => "Ellipse",
            Tool::Lasso => "Lasso",
            Tool::Polygon => "Polygon",
            Tool::Crop => "Crop",
            Tool::Brush => "Brush",
            Tool::Eraser => "Eraser",
            Tool::ShaderBrush => "Shader brush",
        }
    }

    /// A label, case-insensitive, `-` for spaces.
    pub fn parse(text: &str) -> Option<Tool> {
        let text: String = text.replace('-', " ");
        Tool::ALL.into_iter().find(|tool: &Tool| tool.label().eq_ignore_ascii_case(&text))
    }

    pub fn icon(self) -> Icon {
        match self {
            Tool::Hand => Icon::Hand,
            Tool::Rectangle => Icon::SquareDashed,
            Tool::Ellipse => Icon::CircleDashed,
            Tool::Lasso => Icon::Lasso,
            Tool::Polygon => Icon::Pentagon,
            Tool::Crop => Icon::Crop,
            Tool::Brush => Icon::Brush,
            Tool::Eraser => Icon::Eraser,
            Tool::ShaderBrush => Icon::WandSparkles,
        }
    }

    /// Its name and key, for the tool strip's tooltip.
    pub fn tooltip(self) -> &'static str {
        match self {
            Tool::Hand => "Hand: drag to pan (H)",
            Tool::Rectangle => "Rectangle select (M)",
            Tool::Ellipse => "Ellipse select (M)",
            Tool::Lasso => "Lasso (L)",
            Tool::Polygon => "Polygon lasso: click the corners, double-click or Enter closes (L)",
            Tool::Crop => "Crop (C)",
            Tool::Brush => "Brush (B)",
            Tool::Eraser => "Eraser (E)",
            Tool::ShaderBrush => "Shader brush: paints a shader layer's effect (B)",
        }
    }

    /// The tool a key chooses: H, M, L, C, B, E; a second press of M, L or B switches to the other tool of the pair.
    pub fn for_key(key: egui::Key, current: Tool) -> Option<Tool> {
        let pair = |first: Tool, second: Tool| if current == first { second } else { first };
        match key {
            egui::Key::H => Some(Tool::Hand),
            egui::Key::M => Some(pair(Tool::Rectangle, Tool::Ellipse)),
            egui::Key::L => Some(pair(Tool::Lasso, Tool::Polygon)),
            egui::Key::C => Some(Tool::Crop),
            egui::Key::B => Some(pair(Tool::Brush, Tool::ShaderBrush)),
            egui::Key::E => Some(Tool::Eraser),
            _ => None,
        }
    }

    pub fn selects(self) -> bool {
        matches!(self, Tool::Rectangle | Tool::Ellipse | Tool::Lasso | Tool::Polygon)
    }
}

/// What a mask command does to the selected layer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MaskCommand {
    RevealAll,
    HideAll,
    FromSelection,
    Toggle,
    Invert,
    Delete,
    Apply,
}

impl MaskCommand {
    pub fn parse(text: &str) -> Option<MaskCommand> {
        match text {
            "reveal" => Some(MaskCommand::RevealAll),
            "hide" => Some(MaskCommand::HideAll),
            "selection" => Some(MaskCommand::FromSelection),
            "toggle" => Some(MaskCommand::Toggle),
            "invert" => Some(MaskCommand::Invert),
            "delete" => Some(MaskCommand::Delete),
            "apply" => Some(MaskCommand::Apply),
            _ => None,
        }
    }
}

struct Drag {
    mode: SelectionMode,
    start: Pos2,
    end: Pos2,
    /// Lasso points (image pixels).
    points: Vec<[f32; 2]>,
}

pub struct ToolState {
    pub tool: Tool,
    /// Feather radius in image pixels for new selections.
    pub feather: f32,
    /// The mode chosen in the options bar; Shift / Alt override it while held.
    pub mode: SelectionMode,
    drag: Option<Drag>,
    /// Polygonal lasso points so far, and the mode of the first click.
    polygon: Vec<[f32; 2]>,
    polygon_mode: SelectionMode,
}

impl Default for ToolState {
    fn default() -> ToolState {
        ToolState {
            tool: Tool::Hand,
            feather: 0.0,
            mode: SelectionMode::Replace,
            drag: None,
            polygon: Vec::new(),
            polygon_mode: SelectionMode::Replace,
        }
    }
}

fn rect_shape(start: Pos2, end: Pos2) -> [f32; 4] {
    let min: Pos2 = start.min(end);
    let max: Pos2 = start.max(end);
    [min.x, min.y, max.x - min.x, max.y - min.y]
}

impl ToolState {
    /// The mode a new selection combines with: Shift adds, Alt subtracts, both intersect, else the chosen one.
    fn mode(&self, modifiers: Modifiers) -> SelectionMode {
        if modifiers.shift || modifiers.alt {
            SelectionMode::from_modifiers(modifiers.shift, modifiers.alt)
        } else {
            self.mode
        }
    }

    pub fn choose(&mut self, tool: Tool) {
        self.tool = tool;
        self.polygon.clear();
    }

    /// The vertical tool strip.
    /// The tool buttons, square and centred; returns their rects.
    pub fn strip(&mut self, ui: &mut Ui) -> Vec<egui::Rect> {
        ui.vertical_centered(|ui: &mut Ui| {
            let mut rects: Vec<egui::Rect> = Vec::new();
            for tool in Tool::ALL {
                if tool == Tool::Brush {
                    ui.separator();
                }
                let button = egui::Button::selectable(self.tool == tool, icons::text(tool.icon()))
                    .min_size(egui::Vec2::splat(crate::editor::STRIP_BUTTON));
                let response: egui::Response = ui.add(button).on_hover_text(tool.tooltip());
                if response.clicked() {
                    self.choose(tool);
                }
                rects.push(response.rect);
            }
            rects
        })
        .inner
    }

    /// The selection tools' options: the combine mode and the feather radius.
    pub fn selection_options(&mut self, ui: &mut Ui) {
        let held: SelectionMode = self.mode(ui.input(|input| input.modifiers));
        for (mode, icon, tooltip) in [
            (SelectionMode::Replace, Icon::Square, "New selection"),
            (SelectionMode::Add, Icon::SquaresUnite, "Add to the selection (hold Shift)"),
            (SelectionMode::Subtract, Icon::SquaresSubtract, "Subtract from the selection (hold Alt)"),
            (SelectionMode::Intersect, Icon::SquaresIntersect, "Intersect with the selection (hold Shift+Alt)"),
        ] {
            if icons::toggle(ui, held == mode, icon, tooltip).clicked() {
                self.mode = mode;
            }
        }
        ui.separator();
        ui.label(icons::text(Icon::Feather)).on_hover_text("Feather: softens the edge of new selections");
        ui.add(egui::DragValue::new(&mut self.feather).range(0.0..=200.0).speed(0.1).suffix(" px"));
    }

    /// Selection tool input on the canvas. `to_image` maps a screen position (points) to image pixels.
    pub fn canvas_input(
        &mut self,
        ui: &Ui,
        response: &egui::Response,
        to_image: &dyn Fn(Pos2) -> Pos2,
        actions: &mut Vec<Action>,
    ) {
        if !self.tool.selects() {
            return;
        }
        let modifiers: Modifiers = ui.input(|input| input.modifiers);
        if self.tool == Tool::Polygon {
            if response.clicked_by(PointerButton::Primary)
                && let Some(position) = response.interact_pointer_pos()
            {
                if self.polygon.is_empty() {
                    self.polygon_mode = self.mode(modifiers);
                }
                let point: Pos2 = to_image(position);
                self.polygon.push([point.x, point.y]);
            }
            if response.double_clicked() {
                self.close_polygon(actions);
            }
            return;
        }
        if response.drag_started_by(PointerButton::Primary)
            && let Some(position) = response.interact_pointer_pos()
        {
            let start: Pos2 = to_image(position);
            let mode: SelectionMode = self.mode(modifiers);
            self.drag = Some(Drag { mode, start, end: start, points: vec![[start.x, start.y]] });
        }
        if let Some(drag) = &mut self.drag
            && response.dragged_by(PointerButton::Primary)
            && let Some(position) = response.interact_pointer_pos()
        {
            drag.end = to_image(position);
            if drag.points.last().is_none_or(|last| (last[0] - drag.end.x).hypot(last[1] - drag.end.y) >= 0.5) {
                drag.points.push([drag.end.x, drag.end.y]);
            }
        }
        if response.drag_stopped()
            && let Some(drag) = self.drag.take()
        {
            let shape: Shape = match self.tool {
                Tool::Rectangle => Shape::Rectangle(rect_shape(drag.start, drag.end)),
                Tool::Ellipse => Shape::Ellipse(rect_shape(drag.start, drag.end)),
                _ => Shape::Polygon(drag.points),
            };
            actions.push(Action::Select { shape, mode: drag.mode, feather: self.feather });
        } else if response.clicked_by(PointerButton::Primary) && self.mode(modifiers) == SelectionMode::Replace {
            // A click without a drag drops the selection
            actions.push(Action::Deselect);
        }
    }

    /// Ends the polygonal lasso (double-click or Enter).
    pub fn close_polygon(&mut self, actions: &mut Vec<Action>) {
        let points: Vec<[f32; 2]> = std::mem::take(&mut self.polygon);
        if points.len() >= 3 {
            actions.push(Action::Select {
                shape: Shape::Polygon(points),
                mode: self.polygon_mode,
                feather: self.feather,
            });
        }
    }

    pub fn polygon_open(&self) -> bool {
        !self.polygon.is_empty()
    }

    /// The shape being drawn, outlined. `to_screen` maps image pixels to screen points.
    pub fn paint_preview(&self, painter: &egui::Painter, to_screen: &dyn Fn(Pos2) -> Pos2) {
        let stroke: Stroke = Stroke::new(1.0, Color32::from_rgb(120, 200, 255));
        if let Some(drag) = &self.drag {
            let [x, y, width, height] = rect_shape(drag.start, drag.end);
            let rect: egui::Rect =
                egui::Rect::from_min_max(to_screen(Pos2::new(x, y)), to_screen(Pos2::new(x + width, y + height)));
            match self.tool {
                Tool::Rectangle => {
                    painter.rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Middle);
                }
                Tool::Ellipse => {
                    painter.add(egui::Shape::ellipse_stroke(rect.center(), rect.size() * 0.5, stroke));
                }
                _ => {
                    let points: Vec<Pos2> =
                        drag.points.iter().map(|point| to_screen(Pos2::new(point[0], point[1]))).collect();
                    painter.add(egui::Shape::line(points, stroke));
                }
            }
        }
        if !self.polygon.is_empty() {
            let points: Vec<Pos2> = self.polygon.iter().map(|point| to_screen(Pos2::new(point[0], point[1]))).collect();
            painter.add(egui::Shape::line(points, stroke));
        }
    }
}

/// Selection coverage at (x, y): the selection if one is active, else everything.
fn selected(document: &Document, x: u32, y: u32) -> f32 {
    if document.stack.selection_active { document.stack.selection.image.coverage(x, y) } else { 1.0 }
}

/// The rectangle a selection-limited edit touches (all of the canvas without a selection).
fn edit_bounds(document: &Document) -> Option<[u32; 4]> {
    if document.stack.selection_active {
        document.stack.selection.image.bounds(1)
    } else {
        Some([0, 0, document.stack.width, document.stack.height])
    }
}

pub fn select(
    gpu: &Gpu,
    document: &mut Document,
    shape: &Shape,
    mode: SelectionMode,
    feather: f32,
) -> Result<Option<String>> {
    let (width, height): (u32, u32) = (document.stack.width, document.stack.height);
    let new: MaskImage = mask::feather(&mask::rasterize(shape, width, height), feather);
    let current: MaskImage = if document.stack.selection_active {
        MaskImage::clone(&document.stack.selection.image)
    } else {
        MaskImage::filled(width, height, 0)
    };
    let combined: MaskImage = mask::combine(&current, &new, mode);
    let kind: &str = match shape {
        Shape::Rectangle(_) => "rectangle",
        Shape::Ellipse(_) => "ellipse",
        Shape::Polygon(_) => "lasso",
    };
    let label: String = match mode {
        SelectionMode::Replace => format!("Select {kind}"),
        SelectionMode::Add => format!("Add {kind} to selection"),
        SelectionMode::Subtract => format!("Subtract {kind} from selection"),
        SelectionMode::Intersect => format!("Intersect selection with {kind}"),
    };
    document.history.set_selection(gpu, &mut document.stack, &label, Some(&combined))?;
    Ok(Some(label))
}

pub fn select_all(gpu: &Gpu, document: &mut Document) -> Result<Option<String>> {
    let all: MaskImage = MaskImage::filled(document.stack.width, document.stack.height, FULL);
    document.history.set_selection(gpu, &mut document.stack, "Select all", Some(&all))?;
    Ok(Some("Select all".into()))
}

pub fn deselect(gpu: &Gpu, document: &mut Document) -> Result<Option<String>> {
    document.history.set_selection(gpu, &mut document.stack, "Deselect", None)?;
    Ok(None)
}

pub fn invert_selection(gpu: &Gpu, document: &mut Document) -> Result<Option<String>> {
    let inverted: MaskImage = if document.stack.selection_active {
        document.stack.selection.image.inverted()
    } else {
        MaskImage::filled(document.stack.width, document.stack.height, FULL)
    };
    document.history.set_selection(gpu, &mut document.stack, "Invert selection", Some(&inverted))?;
    Ok(Some("Invert selection".into()))
}

/// Fills (or clears, with `None`) the selected layer's pixels, or its mask when the mask is the edit target, inside
/// the selection (soft edges blend).
pub fn fill(gpu: &Gpu, document: &mut Document, color: Option<[f32; 4]>) -> Result<Option<String>> {
    let id: u64 = document.selected.ok_or_else(|| anyhow!("select a layer to fill"))?;
    let Some([x, y, width, height]) = edit_bounds(document) else {
        return Ok(None);
    };
    let label: &str = if color.is_some() { "Fill" } else { "Clear" };
    let layer: &Layer = document.stack.layers.iter().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer"))?;
    let edited_mask: Option<Arc<MaskImage>> =
        layer.mask.as_ref().filter(|_| document.edit_mask).map(|mask| mask.slot.image.clone());
    let (target, tiles): (TileTarget, Vec<TileChange>) = if let Some(current) = edited_mask {
        let value: f32 = if color.is_some() { 1.0 } else { 0.0 };
        let mut values: Vec<u16> = Vec::with_capacity((width * height) as usize);
        for row in y..y + height {
            for column in x..x + width {
                let amount: f32 = selected(document, column, row);
                let old: f32 = current.coverage(column, row);
                values.push(((old + (value - old) * amount) * FULL as f32).round() as u16);
            }
        }
        let target: TileTarget = TileTarget::Mask(id);
        (target, document.stack.write_region(gpu, target, x, y, width, height, &values)?)
    } else {
        let LayerContent::Pixel(pixel) = &layer.content else {
            return Err(anyhow!("{} is not a pixel layer: fill its mask, or select a pixel layer", layer.name));
        };
        let image: Arc<LinearImage> = pixel.image.clone();
        let fill: [f32; 4] = color.unwrap_or([0.0; 4]);
        let mut pixels: Vec<f16> = Vec::with_capacity((width * height * 4) as usize);
        for row in y..y + height {
            for column in x..x + width {
                let amount: f32 = selected(document, column, row);
                let old: [f32; 4] = image.pixel(column, row);
                pixels.extend(
                    (0..4).map(|channel| f16::from_f32(old[channel] + (fill[channel] - old[channel]) * amount)),
                );
            }
        }
        (TileTarget::Pixels(id), document.stack.write_pixels(gpu, id, x, y, width, height, &pixels)?)
    };
    document.history.push_tiles(label, target, tiles);
    Ok(Some(label.into()))
}

/// The selected pixels (of the selected pixel layer, else of the composite), transparent elsewhere.
pub fn copy(gpu: &Gpu, document: &mut Document) -> Result<(LinearImage, String)> {
    let source: LinearImage = match document
        .selected
        .and_then(|id| document.stack.layers.iter().find(|layer| layer.id == id))
        .map(|layer: &Layer| &layer.content)
    {
        Some(LayerContent::Pixel(pixel)) => LinearImage::clone(&pixel.image),
        _ => {
            document.stack.compile_now(gpu)?;
            document.stack.render_image(gpu)?
        }
    };
    let mut copied: LinearImage = source;
    for y in 0..copied.height {
        for x in 0..copied.width {
            let amount: f32 = selected(document, x, y);
            let index: usize = ((y * copied.width + x) * 4 + 3) as usize;
            copied.pixels[index] = f16::from_f32(copied.pixels[index].to_f32() * amount);
        }
    }
    Ok((copied, "Copied the selection".into()))
}

pub fn paste(gpu: &Gpu, document: &mut Document, image: &LinearImage) -> Result<Option<String>> {
    let id: u64 = document.stack.add_pixel_layer(gpu, "Pasted", image)?;
    document.place_above_selection(id);
    Ok(Some("Pasted as a new layer".into()))
}

pub fn crop_to_selection(gpu: &Gpu, document: &mut Document) -> Result<Option<String>> {
    anyhow::ensure!(document.stack.selection_active, "nothing is selected");
    let [x, y, width, height] =
        document.stack.selection.image.bounds(1).ok_or_else(|| anyhow!("the selection is empty"))?;
    let op: CanvasOp = CanvasOp::Crop { x, y, width, height };
    document.history.apply_canvas_op(gpu, &mut document.stack, &op)?;
    Ok(Some(op.label()))
}

/// The selection as a new layer mask (everything without a selection).
pub fn selection_mask(document: &Document) -> Arc<MaskImage> {
    if document.stack.selection_active {
        document.stack.selection.image.clone()
    } else {
        Arc::new(MaskImage::filled(document.stack.width, document.stack.height, FULL))
    }
}

pub fn mask_command(gpu: &Gpu, document: &mut Document, command: MaskCommand) -> Result<Option<String>> {
    let id: u64 = document.selected.ok_or_else(|| anyhow!("select a layer"))?;
    let (width, height): (u32, u32) = (document.stack.width, document.stack.height);
    let has_mask: bool = document.stack.layers.iter().any(|layer| layer.id == id && layer.mask.is_some());
    match command {
        MaskCommand::RevealAll | MaskCommand::HideAll | MaskCommand::FromSelection => {
            let image: Arc<MaskImage> = match command {
                MaskCommand::RevealAll => Arc::new(MaskImage::filled(width, height, FULL)),
                MaskCommand::HideAll => Arc::new(MaskImage::filled(width, height, 0)),
                _ => selection_mask(document),
            };
            document.stack.set_mask(gpu, id, Some(image))?;
            document.edit_mask = true;
        }
        MaskCommand::Toggle => {
            let layer: &mut Layer = document.stack.layer_mut(id).ok_or_else(|| anyhow!("no layer"))?;
            let mask = layer.mask.as_mut().ok_or_else(|| anyhow!("no mask"))?;
            mask.enabled = !mask.enabled;
            layer.mask_version += 1;
        }
        MaskCommand::Invert => {
            anyhow::ensure!(has_mask, "no mask");
            let inverted: MaskImage = document.stack.mask_images()[&id].inverted();
            let tiles: Vec<TileChange> = document.stack.replace_mask(gpu, TileTarget::Mask(id), &inverted)?;
            document.history.push_tiles("Invert mask", TileTarget::Mask(id), tiles);
            return Ok(Some("Invert mask".into()));
        }
        MaskCommand::Delete => {
            document.stack.set_mask(gpu, id, None)?;
            document.edit_mask = false;
        }
        MaskCommand::Apply => {
            let layer: &Layer =
                document.stack.layers.iter().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer"))?;
            let LayerContent::Pixel(pixel) = &layer.content else {
                return Err(anyhow!("only pixel layers can apply their mask"));
            };
            let mask: Arc<MaskImage> = layer.mask.as_ref().ok_or_else(|| anyhow!("no mask"))?.slot.image.clone();
            let mut pixels: Vec<f16> = pixel.image.pixels.clone();
            for (index, value) in mask.values.iter().enumerate() {
                let alpha: &mut f16 = &mut pixels[index * 4 + 3];
                *alpha = f16::from_f32(alpha.to_f32() * *value as f32 / FULL as f32);
            }
            let tiles: Vec<TileChange> = document.stack.write_pixels(gpu, id, 0, 0, width, height, &pixels)?;
            document.history.push_tiles("Apply mask", TileTarget::Pixels(id), tiles);
            document.stack.set_mask(gpu, id, None)?;
            document.edit_mask = false;
        }
    }
    // Presence and enabled are document state: the history's observe records them
    document.history.observe(&mut document.stack);
    Ok(None)
}
