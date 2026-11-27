//! The egui renderer drawing a frame into an offscreen target on WARP.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use egui::{Color32, Pos2, Rect, Vec2};
use shaderpaint_core::descriptors::DescriptorHeap;
use shaderpaint_core::egui_renderer::{CallbackContext, CallbackFn, EguiRenderer, RenderTarget};
use shaderpaint_core::gpu::{AdapterKind, Gpu, transition};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

const WIDTH: u32 = 256;
const HEIGHT: u32 = 128;

fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let start: usize = ((y * WIDTH + x) * 4) as usize;
    [pixels[start], pixels[start + 1], pixels[start + 2], pixels[start + 3]]
}

#[test]
fn draws_meshes_text_and_callbacks() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let target: ID3D12Resource = gpu
        .create_texture(
            WIDTH,
            HEIGHT,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        )
        .expect("target");
    let rtv_heap: DescriptorHeap =
        DescriptorHeap::new(&gpu.device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, false).expect("rtv heap");
    let rtv_slot: u32 = rtv_heap.allocate().expect("rtv");
    unsafe { gpu.device.CreateRenderTargetView(&target, None, rtv_heap.cpu(rtv_slot)) };
    let render_target: RenderTarget = RenderTarget { rtv: rtv_heap.cpu(rtv_slot), size_px: [WIDTH, HEIGHT] };
    let mut renderer: EguiRenderer = EguiRenderer::new(&gpu, DXGI_FORMAT_R8G8B8A8_UNORM, 1).expect("renderer");

    // The callback's viewport in pixels (left, top, width): -1 until called
    let seen_viewport: Arc<[AtomicI32; 3]> = Arc::new([AtomicI32::new(-1), AtomicI32::new(-1), AtomicI32::new(-1)]);
    let context: egui::Context = egui::Context::default();
    let pixels_per_point: f32 = 2.0;
    let input: egui::RawInput = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(WIDTH as f32 / pixels_per_point, HEIGHT as f32 / pixels_per_point),
        )),
        ..Default::default()
    };
    context.set_pixels_per_point(pixels_per_point);
    let seen: Arc<[AtomicI32; 3]> = seen_viewport.clone();
    let output: egui::FullOutput = context.run_ui(input, |ui: &mut egui::Ui| {
        ui.label("Hello");
        let red: Rect = Rect::from_min_max(Pos2::new(75.0, 30.0), Pos2::new(100.0, 55.0));
        ui.painter().rect_filled(red, 0.0, Color32::from_rgb(255, 0, 0));
        let half_white: Rect = Rect::from_min_max(Pos2::new(40.0, 30.0), Pos2::new(60.0, 55.0));
        ui.painter().rect_filled(half_white, 0.0, Color32::from_white_alpha(128));
        let seen: Arc<[AtomicI32; 3]> = seen.clone();
        let callback_rect: Rect = Rect::from_min_size(Pos2::new(10.0, 40.0), Vec2::new(20.0, 10.0));
        ui.painter().add(CallbackFn::shape(callback_rect, move |context: &CallbackContext| {
            let viewport = context.info.viewport_in_pixels();
            seen[0].store(viewport.left_px, Ordering::Relaxed);
            seen[1].store(viewport.top_px, Ordering::Relaxed);
            seen[2].store(viewport.width_px, Ordering::Relaxed);
            Ok(())
        }));
    });
    let primitives: Vec<egui::ClippedPrimitive> = context.tessellate(output.shapes, output.pixels_per_point);
    let mut textures_delta: Option<egui::TexturesDelta> = Some(output.textures_delta);

    gpu.immediate(|list: &ID3D12GraphicsCommandList| {
        unsafe { list.ClearRenderTargetView(render_target.rtv, &[0.0, 0.0, 0.0, 1.0], None) };
        let delta: egui::TexturesDelta = textures_delta.take().expect("one frame");
        renderer.render(&gpu, list, 0, &render_target, pixels_per_point, &primitives, delta)?;
        unsafe {
            list.ResourceBarrier(&[transition(
                &target,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )])
        };
        Ok(())
    })
    .expect("render");
    gpu.signal_frame().expect("signal");
    let pixels: Vec<u8> = gpu
        .read_texture(&target, DXGI_FORMAT_R8G8B8A8_UNORM, WIDTH, HEIGHT, D3D12_RESOURCE_STATE_COPY_SOURCE)
        .expect("readback");

    assert_eq!(pixel(&pixels, 175, 85), [255, 0, 0, 255], "opaque mesh");
    // Premultiplied white at alpha 128 over black, blended in gamma space
    assert_eq!(pixel(&pixels, 100, 85), [128, 128, 128, 255], "translucent mesh");
    assert_eq!(pixel(&pixels, 250, 120), [0, 0, 0, 255], "untouched background");
    // The label's glyphs come from the font atlas texture
    let brightest: u8 =
        (0..60).flat_map(|x| (0..30).map(move |y| (x, y))).map(|(x, y)| pixel(&pixels, x, y)[0]).max().unwrap();
    assert!(brightest > 128, "no text drawn (brightest {brightest})");
    let viewport: [i32; 3] = [0, 1, 2].map(|index: usize| seen_viewport[index].load(Ordering::Relaxed));
    assert_eq!(viewport, [20, 80, 40], "callback viewport in pixels");

    renderer.destroy(&gpu);
    gpu.wait_idle().expect("idle");
}
