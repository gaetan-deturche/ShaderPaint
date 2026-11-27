//! Brushes on WARP: dab coverage and flow/opacity against a CPU reference, selection clipping, one undo step per
//! stroke covering only the touched tiles, mask painting, the eraser and the shader brush.

use std::collections::HashSet;
use std::sync::Arc;

use half::f16;
use shaderpaint_core::brush::{self, BrushMode, BrushSettings, Dab, Spacer, Stroke};
use shaderpaint_core::effect;
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::history::History;
use shaderpaint_core::image_io::LinearImage;
use shaderpaint_core::layers::{LayerContent, LayerStack, TileChange, TileTarget};
use shaderpaint_core::mask::{self, FULL, MaskImage, Shape};
use shaderpaint_core::texture;

fn gpu() -> Gpu {
    Gpu::new(AdapterKind::Warp).expect("WARP")
}

fn image(width: u32, height: u32, alpha: impl Fn(u32, u32) -> f32) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let value = |channel: u32| -> f32 { ((x * 5 + y * 11 + channel * 7) % 23) as f32 / 22.0 };
            pixels.extend([value(0), value(1), value(2), alpha(x, y)].map(f16::from_f32));
        }
    }
    LinearImage { width, height, pixels }
}

fn pixels_of(stack: &LayerStack, id: u64) -> Arc<LinearImage> {
    match &stack.layers[stack.index_of(id).expect("layer")].content {
        LayerContent::Pixel(pixel) => pixel.image.clone(),
        LayerContent::Effect(_) => panic!("not a pixel layer"),
    }
}

fn gpu_pixels(gpu: &Gpu, stack: &LayerStack, id: u64) -> LinearImage {
    texture::download_image(gpu, stack.target_texture(TileTarget::Pixels(id)).expect("texture")).expect("download")
}

fn same(a: &LinearImage, b: &LinearImage) -> bool {
    a.pixels.iter().zip(&b.pixels).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// Paints a stroke through `points` (pressure 1) and returns its tiles.
fn paint(
    gpu: &Gpu,
    stack: &mut LayerStack,
    target: TileTarget,
    mode: BrushMode,
    settings: BrushSettings,
    effect_layer: Option<u64>,
    points: &[[f32; 2]],
) -> Vec<TileChange> {
    let mut stroke: Stroke = Stroke::new(stack, target, mode, settings, effect_layer).expect("stroke");
    // Half the points recorded mid-stroke (as frames do), the rest by `finish`
    let (first, rest) = points.split_at(points.len() / 2);
    for point in first {
        stroke.add_point(*point, 1.0);
    }
    stroke.record(gpu, stack).expect("record");
    for point in rest {
        stroke.add_point(*point, 1.0);
    }
    stroke.finish(gpu, stack).expect("finish")
}

/// The stroke's weight per pixel: (1 - prod(1 - falloff * flow)) * opacity.
fn reference_weight(settings: &BrushSettings, points: &[[f32; 2]], x: u32, y: u32) -> f32 {
    let mut spacer: Spacer = Spacer::default();
    let mut dabs: Vec<Dab> = Vec::new();
    for point in points {
        spacer.add(settings, *point, 1.0, &mut dabs);
    }
    let center: [f32; 2] = [x as f32 + 0.5, y as f32 + 0.5];
    let remaining: f32 = dabs
        .iter()
        .map(|dab| {
            1.0 - brush::falloff((center[0] - dab.x).hypot(center[1] - dab.y), dab.radius, settings.hardness) * dab.flow
        })
        .product();
    (1.0 - remaining) * settings.opacity
}

/// Straight-alpha `before` painted toward `source` (premultiplied) by `weight`.
fn reference_paint(before: [f32; 4], source: [f32; 4], weight: f32) -> [f32; 4] {
    let alpha: f32 = before[3].clamp(0.0, 1.0);
    let premultiplied: [f32; 4] = [before[0] * alpha, before[1] * alpha, before[2] * alpha, alpha];
    let after: [f32; 4] =
        std::array::from_fn(|channel| premultiplied[channel] + (source[channel] - premultiplied[channel]) * weight);
    if after[3] > 0.0 { [after[0] / after[3], after[1] / after[3], after[2] / after[3], after[3]] } else { [0.0; 4] }
}

fn close(actual: [f32; 4], expected: [f32; 4], context: &str) {
    for channel in 0..4 {
        let allowed: f32 = 4e-3 * expected[channel].abs().max(1.0);
        assert!((actual[channel] - expected[channel]).abs() <= allowed, "{context}: {actual:?} vs {expected:?}");
    }
}

#[test]
fn strokes_match_the_cpu_reference() {
    let gpu: Gpu = gpu();
    let (width, height): (u32, u32) = (72, 52);
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    // Transparent on the left, translucent to opaque on the right
    let before: LinearImage = image(width, height, |x, _| (x as f32 - 20.0).clamp(0.0, 40.0) / 40.0);
    let id: u64 = stack.add_pixel_layer(&gpu, "paint", &before).expect("layer");
    let settings: BrushSettings = BrushSettings {
        size: 18.0,
        hardness: 0.3,
        opacity: 0.7,
        flow: 0.35,
        spacing: 0.15,
        color: [1.0, 0.5, 0.25],
        ..Default::default()
    };
    let points: Vec<[f32; 2]> = vec![[6.3, 10.7], [30.0, 26.0], [64.5, 30.2], [40.0, 44.0]];
    let tiles: Vec<TileChange> =
        paint(&gpu, &mut stack, TileTarget::Pixels(id), BrushMode::Paint, settings, None, &points);
    assert!(!tiles.is_empty());
    let after: Arc<LinearImage> = pixels_of(&stack, id);
    assert!(same(&after, &gpu_pixels(&gpu, &stack, id)), "the CPU copy holds what the GPU painted");
    let mut painted: usize = 0;
    for y in 0..height {
        for x in 0..width {
            let weight: f32 = reference_weight(&settings, &points, x, y);
            let expected: [f32; 4] = if weight > 0.0 {
                painted += 1;
                reference_paint(before.pixel(x, y), [1.0, 0.5, 0.25, 1.0], weight)
            } else {
                before.pixel(x, y)
            };
            close(after.pixel(x, y), expected, &format!("{x},{y} weight {weight}"));
        }
    }
    assert!(painted > 500, "{painted} pixels painted");
    gpu.wait_idle().expect("idle");
}

#[test]
fn the_selection_limits_the_stroke() {
    let gpu: Gpu = gpu();
    let (width, height): (u32, u32) = (64, 40);
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    let before: LinearImage = image(width, height, |_, _| 1.0);
    let id: u64 = stack.add_pixel_layer(&gpu, "paint", &before).expect("layer");
    let mut history: History = History::new(&stack);
    let selection: MaskImage =
        mask::feather(&mask::rasterize(&Shape::Ellipse([4.0, 4.0, 30.0, 30.0]), width, height), 2.0);
    history.set_selection(&gpu, &mut stack, "select", Some(&selection)).expect("select");
    let settings: BrushSettings =
        BrushSettings { size: 14.0, hardness: 0.8, color: [0.0, 1.0, 0.0], ..Default::default() };
    let points: Vec<[f32; 2]> = vec![[2.0, 19.0], [62.0, 21.0]];
    paint(&gpu, &mut stack, TileTarget::Pixels(id), BrushMode::Paint, settings, None, &points);
    let after: Arc<LinearImage> = pixels_of(&stack, id);
    for y in 0..height {
        for x in 0..width {
            let weight: f32 = reference_weight(&settings, &points, x, y) * selection.coverage(x, y);
            if weight == 0.0 {
                let (a, b) = (after.pixel(x, y), before.pixel(x, y));
                assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "{x},{y} is outside the selection or the stroke");
            } else {
                close(
                    after.pixel(x, y),
                    reference_paint(before.pixel(x, y), [0.0, 1.0, 0.0, 1.0], weight),
                    &format!("{x},{y}"),
                );
            }
        }
    }
    assert_eq!(after.pixel(50, 20), before.pixel(50, 20), "stroked but not selected");
    assert!((after.pixel(18, 20)[1] - 1.0).abs() < 1e-3, "stroked and selected");
    gpu.wait_idle().expect("idle");
}

#[test]
fn one_stroke_is_one_undo_step_of_the_touched_tiles() {
    let gpu: Gpu = gpu();
    let (width, height): (u32, u32) = (600, 300);
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    let id: u64 = stack.add_pixel_layer(&gpu, "paint", &image(width, height, |_, _| 1.0)).expect("layer");
    let mut history: History = History::new(&stack);
    let before: Arc<LinearImage> = pixels_of(&stack, id);
    let settings: BrushSettings = BrushSettings { size: 16.0, color: [0.2, 0.3, 0.9], ..Default::default() };
    let points: Vec<[f32; 2]> = (0..=40).map(|step| [20.0 + step as f32 * 7.0, 20.0 + step as f32 * 0.5]).collect();
    let tiles: Vec<TileChange> =
        paint(&gpu, &mut stack, TileTarget::Pixels(id), BrushMode::Paint, settings, None, &points);
    let touched: HashSet<(u32, u32)> = tiles.iter().map(|tile| (tile.x, tile.y)).collect();
    assert_eq!(touched, HashSet::from([(0, 0), (256, 0)]), "only the tiles under the stroke");
    history.push_tiles("Brush", TileTarget::Pixels(id), tiles);
    assert_eq!(history.steps().0, ["Brush"], "one step");
    let after: Arc<LinearImage> = pixels_of(&stack, id);
    assert!(!same(&before, &after));

    history.undo(&gpu, &mut stack).expect("undo");
    assert!(same(&pixels_of(&stack, id), &before), "undo restores the CPU copy");
    assert!(same(&gpu_pixels(&gpu, &stack, id), &before), "and the GPU copy");
    history.redo(&gpu, &mut stack).expect("redo");
    assert!(same(&pixels_of(&stack, id), &after));
    assert!(same(&gpu_pixels(&gpu, &stack, id), &after));
    gpu.wait_idle().expect("idle");
}

#[test]
fn masks_and_the_eraser() {
    let gpu: Gpu = gpu();
    let (width, height): (u32, u32) = (48, 32);
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    let red: LinearImage = LinearImage {
        width,
        height,
        pixels: (0..width * height).flat_map(|_| [1.0, 0.0, 0.0, 1.0].map(f16::from_f32)).collect(),
    };
    let id: u64 = stack.add_pixel_layer(&gpu, "red", &red).expect("layer");
    stack.set_mask(&gpu, id, Some(Arc::new(MaskImage::filled(width, height, 0)))).expect("hide all");
    let hard: BrushSettings = BrushSettings { size: 10.0, hardness: 1.0, color: [1.0; 3], ..Default::default() };

    // White on a hide-all mask reveals the layer under the dab
    paint(&gpu, &mut stack, TileTarget::Mask(id), BrushMode::Paint, hard, None, &[[12.0, 16.0]]);
    let mask_image: Arc<MaskImage> = stack.mask_images()[&id].clone();
    assert_eq!(mask_image.get(12, 16), FULL);
    assert_eq!(mask_image.get(30, 16), 0);
    let composite: LinearImage = stack.render_image(&gpu).expect("render");
    assert_eq!(composite.pixel(12, 16), [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(composite.pixel(30, 16)[3], 0.0);
    // The mask eraser takes it back to 0
    paint(&gpu, &mut stack, TileTarget::Mask(id), BrushMode::Erase, hard, None, &[[12.0, 16.0]]);
    assert_eq!(stack.mask_images()[&id].get(12, 16), 0);

    // The pixel eraser lowers alpha and keeps the colour of what is left
    paint(
        &gpu,
        &mut stack,
        TileTarget::Pixels(id),
        BrushMode::Erase,
        BrushSettings { hardness: 0.5, ..hard },
        None,
        &[[30.0, 16.0]],
    );
    let erased: Arc<LinearImage> = pixels_of(&stack, id);
    assert_eq!(erased.pixel(30, 16)[3], 0.0, "centre fully erased");
    let edge: [f32; 4] = erased.pixel(34, 16);
    assert!(edge[3] > 0.05 && edge[3] < 0.95, "soft edge partly erased: {edge:?}");
    close(edge, [1.0, 0.0, 0.0, edge[3]], "edge colour");
    assert_eq!(erased.pixel(5, 5), [1.0, 0.0, 0.0, 1.0], "untouched");
    gpu.wait_idle().expect("idle");
}

#[test]
fn the_shader_brush_paints_its_effect_of_the_layer() {
    let gpu: Gpu = gpu();
    let (width, height): (u32, u32) = (40, 30);
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    let before: LinearImage = image(width, height, |_, _| 1.0);
    let id: u64 = stack.add_pixel_layer(&gpu, "paint", &before).expect("layer");
    let mut invert = effect::presets::adjustment();
    invert.passes[0].code = "float4 color = Input.Load(pixel);\nreturn float4(1.0 - color.rgb, color.a);".into();
    let shader: u64 = stack.add_effect_layer("invert", invert, false);
    stack.layer_mut(shader).expect("shader").visible = false;
    stack.compile_now(&gpu).expect("compile");
    let hard: BrushSettings = BrushSettings { size: 12.0, hardness: 1.0, ..Default::default() };
    // Over the same spot twice in one stroke: the effect reads the pre-stroke pixels, so it doesn't invert back
    let points: Vec<[f32; 2]> = vec![[10.0, 15.0], [20.0, 15.0], [10.0, 15.0]];
    paint(&gpu, &mut stack, TileTarget::Pixels(id), BrushMode::Shader, hard, Some(shader), &points);
    let after: Arc<LinearImage> = pixels_of(&stack, id);
    for (x, y) in [(10, 15), (15, 14), (20, 16)] {
        let source: [f32; 4] = before.pixel(x, y);
        close(after.pixel(x, y), [1.0 - source[0], 1.0 - source[1], 1.0 - source[2], 1.0], &format!("{x},{y}"));
    }
    assert_eq!(after.pixel(35, 3), before.pixel(35, 3), "outside the stroke");
    let composite: LinearImage = stack.render_image(&gpu).expect("render");
    assert_eq!(composite.pixel(10, 15), after.pixel(10, 15), "the hidden effect layer doesn't apply");
    gpu.wait_idle().expect("idle");
}
