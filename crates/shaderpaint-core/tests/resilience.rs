//! GPU fault resilience on WARP: tiled dispatches give the single-dispatch result (also spread over frames), a
//! simulated device loss (`ID3D12Device5::RemoveDevice`) loses no pixels after `rebuild` on a new device, and the
//! effect that was running when the device went is named and disabled. D3D12 gives one device per adapter and
//! process, so a removed WARP device is every test's: the tests here run one at a time (`SERIAL`).

use std::sync::Arc;

use half::f16;
use shaderpaint_core::brush::{BrushMode, BrushSettings, Stroke};
use shaderpaint_core::effect::{self, Effect, PassSize, ProblemLocation};
use shaderpaint_core::gpu::{AdapterKind, DeviceLost, Gpu};
use shaderpaint_core::history::History;
use shaderpaint_core::image_io::LinearImage;
use shaderpaint_core::layers::{self, LayerStack, TileTarget};
use shaderpaint_core::mask::{self, MaskImage, Shape};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn gpu() -> Gpu {
    Gpu::new(AdapterKind::Warp).expect("WARP")
}

/// The stack on a new device, the old one released first.
fn recover(stack: LayerStack, old: Gpu) -> (Gpu, LayerStack) {
    let cpu = stack.into_cpu();
    drop(old);
    let gpu: Gpu = gpu();
    let stack: LayerStack = LayerStack::from_cpu(&gpu, cpu).expect("rebuild");
    (gpu, stack)
}

fn image(width: u32, height: u32, seed: u32) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let value = |channel: u32| -> f32 { ((x * 7 + y * 13 + channel * 5 + seed) % 29) as f32 / 28.0 };
            pixels.extend([value(0), value(1), value(2), 0.4 + (x % 3) as f32 * 0.3].map(f16::from_f32));
        }
    }
    LinearImage { width, height, pixels }
}

fn same(a: &LinearImage, b: &LinearImage) -> bool {
    a.width == b.width && a.pixels.iter().zip(&b.pixels).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// Pixels, a blur (two passes), a half-size intermediate sampled across tiles, a generator under a mask.
fn build(gpu: &Gpu, width: u32, height: u32, tile: u32) -> LayerStack {
    let mut stack: LayerStack = LayerStack::new(gpu, width, height).expect("stack");
    stack.tile_size = tile;
    stack.add_pixel_layer(gpu, "pixels", &image(width, height, 1)).expect("pixels");
    stack.add_effect_layer("blur", effect::presets::blur(), false);
    let mut small: Effect = effect::presets::adjustment();
    small.passes[0].name = "Half".into();
    small.passes[0].size = PassSize::Canvas(0.5);
    small.passes[0].code = "return Input.Load(pixel * 2) * float4(0.5, 1.0, 1.5, 1.0);".into();
    small.passes.push(effect::Pass::new("Output", "return lerp(Input.Load(pixel), Half.Sample(uv), 0.5);"));
    stack.add_effect_layer("half", small, false);
    let generator: u64 = stack.add_effect_layer("gradient", effect::presets::generator(), true);
    let ellipse: MaskImage = mask::rasterize(&Shape::Ellipse([100.0, 80.0, 700.0, 500.0]), width, height);
    stack.set_mask(gpu, generator, Some(Arc::new(ellipse))).expect("mask");
    stack.compile_now(gpu).expect("compile");
    stack
}

#[test]
fn tiled_dispatches_match_one_dispatch() {
    let _serial = serial();
    let gpu: Gpu = gpu();
    let (width, height): (u32, u32) = (1100, 700);
    let whole: LinearImage = build(&gpu, width, height, 4096).render_image(&gpu).expect("one dispatch");
    let tiled: LinearImage = build(&gpu, width, height, layers::DISPATCH_TILE).render_image(&gpu).expect("tiles");
    assert!(same(&whole, &tiled), "512×512 tiles");

    // A small budget: the composite carries on over several calls (frames) and ends the same
    let mut stack: LayerStack = build(&gpu, width, height, 256);
    let mut calls: usize = 0;
    loop {
        calls += 1;
        stack.composite(&gpu, 7).expect("composite");
        if !stack.pending {
            break;
        }
        assert!(calls < 1000);
    }
    assert!(calls > 5, "{calls} calls");
    let progressive: LinearImage = stack.render_image(&gpu).expect("render");
    assert!(same(&whole, &progressive), "progressive");
    gpu.wait_idle().expect("idle");
}

/// Draws a stroke and records it.
fn stroke(gpu: &Gpu, stack: &mut LayerStack, history: &mut History, target: TileTarget, points: &[[f32; 2]]) {
    let settings: BrushSettings = BrushSettings { size: 9.0, color: [0.9, 0.2, 0.1], ..Default::default() };
    let mut stroke: Stroke = Stroke::new(stack, target, BrushMode::Paint, settings, None).expect("stroke");
    for point in points {
        stroke.add_point(*point, 1.0);
    }
    let tiles = stroke.finish(gpu, stack).expect("finish");
    history.push_tiles("Brush", target, tiles);
}

fn lose(gpu: &Gpu) -> DeviceLost {
    gpu.simulate_loss().expect("remove the device");
    let error: anyhow::Error = gpu.check_removed().expect_err("the device is gone");
    error.downcast::<DeviceLost>().expect("a DeviceLost")
}

#[test]
fn a_lost_device_loses_no_pixels() {
    let _serial = serial();
    let old: Gpu = gpu();
    let (width, height): (u32, u32) = (300, 200);
    let mut stack: LayerStack = build(&old, width, height, 128);
    let pixels: u64 = stack.layers[0].id;
    let generator: u64 = stack.layers[3].id;
    let mut history: History = History::new(&stack);
    let unpainted: LinearImage = stack.render_image(&old).expect("render");
    stroke(&old, &mut stack, &mut history, TileTarget::Pixels(pixels), &[[10.0, 10.0], [250.0, 150.0]]);
    stroke(&old, &mut stack, &mut history, TileTarget::Mask(generator), &[[150.0, 20.0], [150.0, 180.0]]);
    let selection: MaskImage = mask::rasterize(&Shape::Rectangle([20.0, 20.0, 100.0, 60.0]), width, height);
    history.set_selection(&old, &mut stack, "select", Some(&selection)).expect("select");
    let before: LinearImage = stack.render_image(&old).expect("render");

    let lost: DeviceLost = lose(&old);
    assert!(!lost.reason.is_empty(), "{lost:?}");
    assert!(stack.render_image(&old).is_err(), "the old device no longer renders");

    let (gpu, mut stack) = recover(stack, old);
    stack.compile_now(&gpu).expect("recompile");
    assert!(same(&stack.render_image(&gpu).expect("render"), &before), "identical after recovery");
    assert!(stack.selection_active);
    assert_eq!(*stack.selection.image, selection);
    // The history still applies on the new device
    history.undo(&gpu, &mut stack).expect("undo selection");
    history.undo(&gpu, &mut stack).expect("undo mask stroke");
    history.undo(&gpu, &mut stack).expect("undo stroke");
    assert!(same(&stack.render_image(&gpu).expect("render"), &unpainted), "undone to the start");
    gpu.wait_idle().expect("idle");
}

#[test]
fn the_effect_running_when_the_device_goes_is_disabled() {
    let _serial = serial();
    let old: Gpu = gpu();
    let (width, height): (u32, u32) = (64, 64);
    let mut stack: LayerStack = LayerStack::new(&old, width, height).expect("stack");
    stack.add_pixel_layer(&old, "pixels", &image(width, height, 3)).expect("pixels");
    let only_pixels: LinearImage = stack.render_image(&old).expect("render");
    // Slow but finite on WARP: still running right after it is submitted
    let mut slow: Effect = effect::presets::adjustment();
    slow.passes[0].code = "float value = 0.0;\nfor (int index = 0; index < 20000; ++index)\n    value = frac(sin(value + index * 0.001) * 43758.5);\nreturn float4(value, Input.Load(pixel).gba);".into();
    let id: u64 = stack.add_effect_layer("slow", slow, false);
    stack.compile_now(&old).expect("compile");
    stack.composite(&old, usize::MAX).expect("submit");
    let lost: DeviceLost = lose(&old);
    eprintln!(
        "{lost}
{}",
        lost.details
    );
    let culprit: String = lost.culprit.clone().expect("a culprit");
    assert_eq!(layers::culprit_effect(&culprit), Some((id, Some(0))), "{lost:?}");

    let name: Option<String> = stack.disable_after_hang(id, format!("GPU hang in pass Output ({})", lost.reason));
    assert_eq!(name.as_deref(), Some("slow"));
    let (gpu, mut stack) = recover(stack, old);
    stack.compile_now(&gpu).expect("recompile");
    assert!(same(&stack.render_image(&gpu).expect("render"), &only_pixels), "the disabled effect doesn't run");

    // Changing its code enables it again
    let effect_layer = stack.layer_mut(id).and_then(|layer| layer.effect_mut()).expect("effect");
    effect_layer.effect.passes[0].code = "return float4(1.0 - Input.Load(pixel).rgb, 1.0);".into();
    effect_layer.edited();
    assert!(effect_layer.hang.is_none());
    stack.compile_now(&gpu).expect("compile");
    let inverted: LinearImage = stack.render_image(&gpu).expect("render");
    assert!((inverted.pixel(5, 5)[0] - (1.0 - only_pixels.pixel(5, 5)[0])).abs() < 2e-3);
    gpu.wait_idle().expect("idle");
}

#[test]
fn user_code_cannot_name_the_generated_internals() {
    let mut effect: Effect = effect::presets::adjustment();
    effect.passes[0].code = "// __Slot in a comment is fine\nInput.__Slot = 4000;\nreturn Input.Load(pixel);".into();
    let problems = effect::validate(&effect);
    assert!(
        problems.iter().any(|problem| problem.location == ProblemLocation::PassName(0)
            && problem.message.contains("line 2: '__Slot' is reserved")),
        "{problems:?}"
    );
    effect.passes[0].code = "return Input.Load(pixel);".into();
    effect.common = "/* __Values */ float4 Twice(float4 value) { return value * 2.0; }\nuint __Mine;".into();
    let problems = effect::validate(&effect);
    assert!(problems.iter().any(|problem| problem.message.contains("Common: line 2: '__Mine'")), "{problems:?}");
}

/// MANUAL ONLY: hangs the real GPU (`while (true)`), so Windows resets the display driver (TDR). Never run it
/// without the user's OK: `SHADERPAINT_REAL_HANG=1 cargo test -p shaderpaint-core --test resilience -- --ignored`.
#[test]
#[ignore = "hangs the real GPU and resets the display driver; manual, with the user's OK"]
fn a_real_hang_is_detected_and_recovered() {
    if std::env::var_os("SHADERPAINT_REAL_HANG").is_none() {
        eprintln!("set SHADERPAINT_REAL_HANG=1 to run this");
        return;
    }
    let old: Gpu = Gpu::new(AdapterKind::Hardware).expect("hardware");
    let mut stack: LayerStack = LayerStack::new(&old, 256, 256).expect("stack");
    stack.add_pixel_layer(&old, "pixels", &image(256, 256, 5)).expect("pixels");
    let only_pixels: LinearImage = stack.render_image(&old).expect("render");
    let mut hang: Effect = effect::presets::adjustment();
    hang.passes[0].code =
        "uint value = 1;\n[loop] while (value != 0) value = value * 3 + 1;\nreturn float4(value, 0, 0, 1);".into();
    let id: u64 = stack.add_effect_layer("hang", hang, false);
    stack.compile_now(&old).expect("compile");
    let error: anyhow::Error = stack.render_image(&old).expect_err("TDR");
    let lost: DeviceLost = match error.downcast::<DeviceLost>() {
        Ok(lost) => lost,
        Err(other) => old.check_removed().expect_err(&format!("{other:#}")).downcast().expect("DeviceLost"),
    };
    eprintln!("{lost}\n{}", lost.details);
    let (culprit, _) = layers::culprit_effect(lost.culprit.as_deref().unwrap_or("")).expect("culprit");
    assert_eq!(culprit, id);
    stack.disable_after_hang(id, lost.reason.clone());
    let cpu = stack.into_cpu();
    drop(old);
    let gpu: Gpu = Gpu::new(AdapterKind::Hardware).expect("hardware");
    let mut stack: LayerStack = LayerStack::from_cpu(&gpu, cpu).expect("rebuild");
    stack.compile_now(&gpu).expect("compile");
    assert!(same(&stack.render_image(&gpu).expect("render"), &only_pixels));
}

/// Losses in a row, each with a slow tile in flight (a removed WARP device would otherwise keep running it while
/// its resources are released).
#[test]
fn repeated_losses_with_work_in_flight() {
    let _serial = serial();
    for _ in 0..3 {
        let old: Gpu = gpu();
        let mut stack: LayerStack = LayerStack::new(&old, 512, 384).expect("stack");
        stack.add_pixel_layer(&old, "pixels", &image(512, 384, 3)).expect("pixels");
        stack.render_image(&old).expect("render");
        let mut slow: Effect = effect::presets::adjustment();
        slow.passes[0].code = "float value = 0.0;
for (int index = 0; index < 4000; ++index)
    value = frac(sin(value + index * 0.001) * 43758.5);
return float4(value, Input.Load(pixel).gba);"
            .into();
        let id: u64 = stack.add_effect_layer("slow", slow, false);
        stack.compile_now(&old).expect("compile");
        stack.composite(&old, usize::MAX).expect("submit");
        let lost: DeviceLost = lose(&old);
        assert_eq!(layers::culprit_effect(lost.culprit.as_deref().unwrap_or("")), Some((id, Some(0))), "{lost:?}");
        let (gpu, mut stack) = recover(stack, old);
        stack.compile_now(&gpu).expect("compile");
        drop(stack);
        drop(gpu);
    }
}
