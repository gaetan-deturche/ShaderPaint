//! The canvas view: zoom/pan state in render-target pixels, and the paint callback drawing the document.

use std::ffi::c_void;
use std::sync::Arc;

use anyhow::Result;
use egui::{Pos2, Rect, Vec2};
use shaderpaint_core::egui_renderer::{CallbackContext, CallbackFn};
use shaderpaint_core::gpu::Gpu;
use shaderpaint_core::pipeline::{Blend, GraphicsPipeline};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::D3D12_GPU_DESCRIPTOR_HANDLE;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

const SHADER: &str = include_str!("shaders/canvas.hlsl");

pub const MIN_ZOOM: f32 = 1.0 / 64.0;
pub const MAX_ZOOM: f32 = 256.0;
/// Zoom factor per mouse-wheel notch (4 notches double it).
const NOTCH_ZOOM: f32 = 1.189_207_1;

/// Where the image sits in the canvas. Both values are in render-target pixels, so 100% is one image pixel per
/// screen pixel whatever the DPI scale.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct CanvasView {
    /// Screen pixels per image pixel.
    pub zoom: f32,
    /// The image's top-left corner relative to the canvas's top-left corner.
    pub offset: Vec2,
}

impl Default for CanvasView {
    fn default() -> CanvasView {
        CanvasView { zoom: 1.0, offset: Vec2::ZERO }
    }
}

impl CanvasView {
    /// The whole image centred in a canvas of `canvas_size` pixels, never magnified beyond `max_zoom`.
    pub fn fit(image_size: [u32; 2], canvas_size: Vec2, max_zoom: f32) -> CanvasView {
        let image: Vec2 = Vec2::new(image_size[0] as f32, image_size[1] as f32);
        let zoom: f32 = (canvas_size.x / image.x).min(canvas_size.y / image.y).min(max_zoom).clamp(MIN_ZOOM, MAX_ZOOM);
        CanvasView { zoom, offset: (canvas_size - image * zoom) * 0.5 }
    }

    /// The image at `zoom`, centred.
    pub fn centred(image_size: [u32; 2], canvas_size: Vec2, zoom: f32) -> CanvasView {
        let image: Vec2 = Vec2::new(image_size[0] as f32, image_size[1] as f32);
        CanvasView { zoom, offset: (canvas_size - image * zoom) * 0.5 }
    }

    pub fn canvas_to_image(&self, canvas: Pos2) -> Pos2 {
        ((canvas.to_vec2() - self.offset) / self.zoom).to_pos2()
    }

    pub fn image_to_canvas(&self, image: Pos2) -> Pos2 {
        (image.to_vec2() * self.zoom + self.offset).to_pos2()
    }

    /// Scales the zoom by `factor` keeping the image point under `anchor` (canvas pixels) in place.
    pub fn zoom_around(&mut self, anchor: Pos2, factor: f32) {
        let fixed: Pos2 = self.canvas_to_image(anchor);
        self.zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.offset = anchor.to_vec2() - fixed.to_vec2() * self.zoom;
    }

    /// `zoom_around` for wheel notches (positive = zoom in).
    pub fn zoom_notches(&mut self, anchor: Pos2, notches: f32) {
        self.zoom_around(anchor, NOTCH_ZOOM.powf(notches));
    }

    pub fn pan(&mut self, delta: Vec2) {
        self.offset += delta;
    }

    /// The image's top-left in render-target pixels, given the canvas's top-left there. Rounded when zoomed in so
    /// image pixels map to whole blocks of screen pixels.
    pub fn origin_in_target(&self, canvas_min: Vec2) -> Vec2 {
        let origin: Vec2 = canvas_min + self.offset;
        if self.zoom >= 1.0 { origin.round() } else { origin }
    }
}

pub struct CanvasPipeline {
    pipeline: GraphicsPipeline,
}

/// Every channel shown (`CanvasDraw::channels` bits: R, G, B, A).
pub const ALL_CHANNELS: u32 = 0b1111;

/// The channels shown after clicking `channel` (one bit): from all, only it; when it is the only one, all again;
/// otherwise it toggles (none left = all).
pub fn click_channel(shown: u32, channel: u32) -> u32 {
    if shown == ALL_CHANNELS {
        channel
    } else if shown == channel {
        ALL_CHANNELS
    } else {
        match shown ^ channel {
            0 => ALL_CHANNELS,
            next => next,
        }
    }
}

/// What one canvas draw needs; plain data so it can live in an egui paint callback.
#[derive(Clone, Copy, Debug)]
pub struct CanvasDraw {
    pub image_srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    pub image_size: [u32; 2],
    pub view: CanvasView,
    pub exposure: f32,
    /// The selection mask, when there is one (marching ants on its edge).
    pub selection_srv: Option<D3D12_GPU_DESCRIPTOR_HANDLE>,
    /// The image is a mask read as grey: no exposure, no checkerboard.
    pub mask_view: bool,
    pub time: f32,
    /// Channels shown, view only (bits R, G, B, A; 0 = all).
    pub channels: u32,
}

impl CanvasPipeline {
    pub fn new(gpu: &Gpu, target_format: DXGI_FORMAT) -> Result<CanvasPipeline> {
        let pipeline: GraphicsPipeline =
            GraphicsPipeline::new(gpu, SHADER, "VSMain", "PSMain", &[], target_format, Blend::Opaque)?;
        Ok(CanvasPipeline { pipeline })
    }

    fn draw(&self, context: &CallbackContext, draw: &CanvasDraw) {
        let viewport = context.info.viewport_in_pixels();
        let origin: Vec2 = draw.view.origin_in_target(Vec2::new(viewport.left_px as f32, viewport.top_px as f32));
        let flags: u32 = draw.selection_srv.is_some() as u32 | ((draw.mask_view as u32) << 1);
        let constants: [u32; 9] = [
            origin.x.to_bits(),
            origin.y.to_bits(),
            draw.view.zoom.to_bits(),
            draw.exposure.exp2().to_bits(),
            draw.image_size[0],
            draw.image_size[1],
            flags,
            draw.time.to_bits(),
            draw.channels,
        ];
        let list = context.list;
        unsafe {
            list.SetGraphicsRootSignature(&self.pipeline.root_signature);
            list.SetPipelineState(&self.pipeline.state);
            list.SetGraphicsRoot32BitConstants(0, constants.len() as u32, constants.as_ptr() as *const c_void, 0);
            list.SetGraphicsRootDescriptorTable(1, draw.image_srv);
            // Without a selection t1 is never read: any valid descriptor will do
            list.SetGraphicsRootDescriptorTable(2, draw.selection_srv.unwrap_or(draw.image_srv));
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.DrawInstanced(3, 1, 0, 0);
        }
    }

    /// An egui shape drawing the document in `rect` (the canvas area, in points).
    pub fn shape(self: &Arc<CanvasPipeline>, rect: Rect, draw: CanvasDraw) -> egui::Shape {
        let pipeline: Arc<CanvasPipeline> = self.clone();
        CallbackFn::shape(rect, move |context: &CallbackContext| {
            pipeline.draw(context, &draw);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_keeps_the_point_under_the_cursor() {
        let mut view: CanvasView = CanvasView { zoom: 1.5, offset: Vec2::new(-37.0, 12.5) };
        let cursor: Pos2 = Pos2::new(410.0, 233.0);
        let before: Pos2 = view.canvas_to_image(cursor);
        for notches in [1.0, 3.0, -2.0, -7.5, 12.0] {
            view.zoom_notches(cursor, notches);
            let after: Pos2 = view.canvas_to_image(cursor);
            assert!((after - before).length() < 1e-3, "{before:?} moved to {after:?} at zoom {}", view.zoom);
        }
    }

    #[test]
    fn four_notches_double_the_zoom() {
        let mut view: CanvasView = CanvasView::default();
        view.zoom_notches(Pos2::ZERO, 4.0);
        assert!((view.zoom - 2.0).abs() < 1e-5);
    }

    #[test]
    fn zoom_is_clamped() {
        let mut view: CanvasView = CanvasView::default();
        view.zoom_notches(Pos2::new(5.0, 5.0), 1000.0);
        assert_eq!(view.zoom, MAX_ZOOM);
        view.zoom_notches(Pos2::new(5.0, 5.0), -1000.0);
        assert_eq!(view.zoom, MIN_ZOOM);
    }

    #[test]
    fn fit_centres_and_caps() {
        let view: CanvasView = CanvasView::fit([200, 100], Vec2::new(1000.0, 1000.0), 1.0);
        assert_eq!(view, CanvasView { zoom: 1.0, offset: Vec2::new(400.0, 450.0) });
        let view: CanvasView = CanvasView::fit([4000, 1000], Vec2::new(1000.0, 1000.0), 1.0);
        assert_eq!(view.zoom, 0.25);
        assert_eq!(view.image_to_canvas(Pos2::new(2000.0, 500.0)), Pos2::new(500.0, 500.0));
    }

    #[test]
    fn pan_and_origin_rounding() {
        let mut view: CanvasView = CanvasView { zoom: 4.0, offset: Vec2::new(10.3, 20.6) };
        view.pan(Vec2::new(1.0, -2.0));
        assert_eq!(view.origin_in_target(Vec2::new(100.0, 50.0)), Vec2::new(111.0, 69.0));
        view.zoom = 0.5;
        assert_eq!(view.origin_in_target(Vec2::new(100.0, 50.0)), Vec2::new(111.3, 68.6));
    }
}
