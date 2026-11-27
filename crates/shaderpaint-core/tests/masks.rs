//! Selections and layer masks on WARP: rasterisation and feather against CPU references, the selection modes, the
//! GPU copy, mask compositing for every layer kind, and undo/redo of selection and mask edits (bit-identical).

use std::sync::Arc;

use half::f16;
use shaderpaint_core::canvas_ops::CanvasOp;
use shaderpaint_core::effect;
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::history::History;
use shaderpaint_core::image_io::LinearImage;
use shaderpaint_core::layers::{BlendMode, LayerStack, MASK_FORMAT, TileTarget};
use shaderpaint_core::mask::{self, FULL, MaskImage, SelectionMode, Shape};

const WIDTH: u32 = 41;
const HEIGHT: u32 = 29;

fn image(seed: u32) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let value = |channel: u32| -> f32 { ((x * 5 + y * 11 + channel * 7 + seed * 3) % 23) as f32 / 11.0 };
            pixels.extend([value(0), value(1), value(2), 0.3 + (y % 3) as f32 * 0.35].map(f16::from_f32));
        }
    }
    LinearImage { width: WIDTH, height: HEIGHT, pixels }
}

/// A horizontal ramp mask with a hole.
fn ramp_mask() -> MaskImage {
    let mut mask: MaskImage = MaskImage::filled(WIDTH, HEIGHT, 0);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let value: u16 = if (10..14).contains(&x) { 0 } else { (x * FULL as u32 / (WIDTH - 1)) as u16 };
            mask.values[(y * WIDTH + x) as usize] = value;
        }
    }
    mask
}

fn same(a: &LinearImage, b: &LinearImage) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.pixels.iter().zip(&b.pixels).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn render(gpu: &Gpu, stack: &mut LayerStack) -> LinearImage {
    stack.compile_now(gpu).expect("compile");
    stack.render_image(gpu).expect("render")
}

fn over(below: [f32; 4], layer: [f32; 4], opacity: f32) -> [f32; 4] {
    let layer_alpha: f32 = layer[3].clamp(0.0, 1.0) * opacity;
    let below_alpha: f32 = below[3].clamp(0.0, 1.0);
    let alpha: f32 = layer_alpha + below_alpha * (1.0 - layer_alpha);
    let mut out: [f32; 4] = [0.0, 0.0, 0.0, alpha];
    for channel in 0..3 {
        let premultiplied: f32 = layer_alpha * layer[channel] + (1.0 - layer_alpha) * below_alpha * below[channel];
        out[channel] = if alpha > 0.0 { premultiplied / alpha } else { 0.0 };
    }
    out
}

fn close(actual: [f32; 4], expected: [f32; 4], context: &str) {
    for channel in 0..4 {
        let allowed: f32 = 3e-3 * expected[channel].abs().max(1.0);
        assert!((actual[channel] - expected[channel]).abs() <= allowed, "{context}: {actual:?} vs {expected:?}");
    }
}

#[test]
fn shapes_rasterise_to_their_area_with_soft_edges() {
    let size: u32 = 64;
    let area = |mask: &MaskImage| -> f64 { mask.values.iter().map(|value| *value as f64 / FULL as f64).sum() };
    let rectangle: MaskImage = mask::rasterize(&Shape::Rectangle([10.25, 5.5, 30.5, 20.25]), size, size);
    assert!((area(&rectangle) - 30.5 * 20.25).abs() < 0.5, "{}", area(&rectangle));
    let ellipse: MaskImage = mask::rasterize(&Shape::Ellipse([8.0, 12.0, 40.0, 30.0]), size, size);
    let expected: f64 = std::f64::consts::PI * 20.0 * 15.0;
    assert!((area(&ellipse) - expected).abs() / expected < 0.005, "{} vs {expected}", area(&ellipse));
    assert_eq!(ellipse.get(28, 27), FULL, "inside");
    assert_eq!(ellipse.get(2, 2), 0, "outside");
    let soft: usize = ellipse.values.iter().filter(|value| **value != 0 && **value != FULL).count();
    assert!(soft > 50, "anti-aliased edge ({soft} partial pixels)");
    // A right triangle (lasso): half of its bounding box. A 45° edge on the regular 4×4 grid is biased by 2/16 per
    // pixel along the diagonal: within 1%
    let triangle: MaskImage = mask::rasterize(&Shape::Polygon(vec![[4.0, 4.0], [44.0, 4.0], [4.0, 44.0]]), size, size);
    assert!((area(&triangle) - 800.0).abs() < 8.0, "{}", area(&triangle));
}

#[test]
fn feather_matches_a_direct_gaussian() {
    let shape: MaskImage = mask::rasterize(&Shape::Rectangle([12.0, 9.0, 15.0, 10.0]), WIDTH, HEIGHT);
    let radius: f32 = 5.0;
    let feathered: MaskImage = mask::feather(&shape, radius);
    // Reference: the 2D kernel applied directly (clamped edges)
    let sigma: f32 = radius * 0.5;
    let reach: i32 = radius.ceil() as i32;
    let mut worst: i32 = 0;
    for y in 0..HEIGHT as i32 {
        for x in 0..WIDTH as i32 {
            let (mut sum, mut total): (f64, f64) = (0.0, 0.0);
            for dy in -reach..=reach {
                for dx in -reach..=reach {
                    let weight: f64 = (-((dx * dx) as f32) / (2.0 * sigma * sigma)).exp() as f64
                        * (-((dy * dy) as f32) / (2.0 * sigma * sigma)).exp() as f64;
                    let sample_x: u32 = (x + dx).clamp(0, WIDTH as i32 - 1) as u32;
                    let sample_y: u32 = (y + dy).clamp(0, HEIGHT as i32 - 1) as u32;
                    sum += shape.get(sample_x, sample_y) as f64 * weight;
                    total += weight;
                }
            }
            let expected: i32 = (sum / total).round() as i32;
            worst = worst.max((feathered.get(x as u32, y as u32) as i32 - expected).abs());
        }
    }
    assert!(worst <= 2, "feather differs from the direct Gaussian by {worst}");
}

#[test]
fn selection_modes_and_the_gpu_copy() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "base", &image(0)).expect("layer");
    let mut history: History = History::new(&stack);
    let left: MaskImage = mask::rasterize(&Shape::Rectangle([0.0, 0.0, 25.0, 29.0]), WIDTH, HEIGHT);
    let right: MaskImage = mask::rasterize(&Shape::Ellipse([15.0, 3.0, 26.0, 22.0]), WIDTH, HEIGHT);
    let mut expected: MaskImage = MaskImage::filled(WIDTH, HEIGHT, 0);
    for (mode, shape) in [
        (SelectionMode::Replace, &left),
        (SelectionMode::Subtract, &right),
        (SelectionMode::Add, &right),
        (SelectionMode::Intersect, &left),
    ] {
        expected = mask::combine(&expected, shape, mode);
        let combined: MaskImage = mask::combine(&stack.selection.image, shape, mode);
        history.set_selection(&gpu, &mut stack, &format!("{mode:?}"), Some(&combined)).expect("select");
        assert!(*stack.selection.image == expected, "{mode:?}");
        let bytes: Vec<u8> = stack.selection.texture.read(&gpu).expect("readback");
        let gpu_values: Vec<u16> =
            bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        assert!(gpu_values == expected.values, "{mode:?}: GPU copy");
    }
    assert_eq!(stack.selection.texture.format, MASK_FORMAT);
    assert!(stack.selection_active);
    history.set_selection(&gpu, &mut stack, "Deselect", None).expect("deselect");
    assert!(!stack.selection_active);
    history.undo(&gpu, &mut stack).expect("undo");
    assert!(stack.selection_active);
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn masks_composite_for_every_layer_kind() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let below: LinearImage = image(0);
    let top: LinearImage = image(1);
    let mask: Arc<MaskImage> = Arc::new(ramp_mask());
    let coverage = |x: u32, y: u32| -> f32 { f16::from_f32(mask.coverage(x, y)).to_f32() * 0.0 + mask.coverage(x, y) };

    // Pixel layer over a pixel layer
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "below", &below).expect("below");
    let id: u64 = stack.add_pixel_layer(&gpu, "top", &top).expect("top");
    stack.layer_mut(id).expect("top").opacity = 0.8;
    stack.set_mask(&gpu, id, Some(mask.clone())).expect("mask");
    let result: LinearImage = render(&gpu, &mut stack);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let expected: [f32; 4] =
                over(over([0.0; 4], below.pixel(x, y), 1.0), top.pixel(x, y), 0.8 * coverage(x, y));
            close(result.pixel(x, y), expected, &format!("pixel layer at {x},{y}"));
        }
    }
    // Disabled: as if there were no mask
    stack.layer_mut(id).expect("top").mask.as_mut().expect("mask").enabled = false;
    stack.layer_mut(id).expect("top").mask_version += 1;
    let unmasked: LinearImage = render(&gpu, &mut stack);
    close(unmasked.pixel(12, 5), over(over([0.0; 4], below.pixel(12, 5), 1.0), top.pixel(12, 5), 0.8), "disabled");
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);

    // Shader layer: the mask scales how much the effect replaces the image below
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "below", &below).expect("below");
    let mut invert = effect::presets::adjustment();
    invert.passes[0].code = "float4 color = Input.Load(pixel);\nreturn float4(1.0 - color.rgb, color.a);".into();
    let shader: u64 = stack.add_effect_layer("invert", invert, false);
    stack.set_mask(&gpu, shader, Some(mask.clone())).expect("mask");
    let result: LinearImage = render(&gpu, &mut stack);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let source: [f32; 4] = over([0.0; 4], below.pixel(x, y), 1.0).map(|value| f16::from_f32(value).to_f32());
            let inverted: [f32; 4] = [1.0 - source[0], 1.0 - source[1], 1.0 - source[2], source[3]];
            let amount: f32 = coverage(x, y);
            let expected: [f32; 4] =
                std::array::from_fn(|channel| source[channel] + (inverted[channel] - source[channel]) * amount);
            close(result.pixel(x, y), expected, &format!("shader layer at {x},{y}"));
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);

    // Generator over a pixel layer (Multiply)
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "below", &below).expect("below");
    let mut flat = effect::presets::generator();
    flat.passes[0].code = "return float4(0.25, 0.5, 1.0, 1.0);".into();
    let generator: u64 = stack.add_effect_layer("flat", flat, true);
    stack.layer_mut(generator).expect("generator").blend = BlendMode::Normal;
    stack.set_mask(&gpu, generator, Some(mask.clone())).expect("mask");
    let result: LinearImage = render(&gpu, &mut stack);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let expected: [f32; 4] =
                over(over([0.0; 4], below.pixel(x, y), 1.0), [0.25, 0.5, 1.0, 1.0], coverage(x, y));
            close(result.pixel(x, y), expected, &format!("generator at {x},{y}"));
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn selection_and_mask_edits_undo_and_redo_exactly() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "below", &image(0)).expect("below");
    let top: u64 = stack.add_pixel_layer(&gpu, "top", &image(1)).expect("top");
    let mut history: History = History::new(&stack);

    let check = |stack: &mut LayerStack,
                 history: &mut History,
                 label: &str,
                 change: &mut dyn FnMut(&mut LayerStack, &mut History)| {
        let before: LinearImage = render(&gpu, stack);
        let selection_before: MaskImage = MaskImage::clone(&stack.selection.image);
        let steps: usize = history.steps().1;
        change(stack, history);
        history.observe(stack);
        assert_eq!(history.steps().1, steps + 1, "{label}: one step");
        let after: LinearImage = render(&gpu, stack);
        let selection_after: MaskImage = MaskImage::clone(&stack.selection.image);
        history.undo(&gpu, stack).expect("undo");
        assert!(same(&render(&gpu, stack), &before), "{label}: undo");
        assert!(*stack.selection.image == selection_before, "{label}: selection undo");
        history.redo(&gpu, stack).expect("redo");
        assert!(same(&render(&gpu, stack), &after), "{label}: redo");
        assert!(*stack.selection.image == selection_after, "{label}: selection redo");
        history.break_merge();
    };
    check(&mut stack, &mut history, "select", &mut |stack, history| {
        let shape: MaskImage =
            mask::feather(&mask::rasterize(&Shape::Ellipse([5.0, 5.0, 20.0, 15.0]), WIDTH, HEIGHT), 3.0);
        history.set_selection(&gpu, stack, "Select ellipse", Some(&shape)).expect("select");
    });
    check(&mut stack, &mut history, "add mask from selection", &mut |stack, _| {
        let selection: Arc<MaskImage> = stack.selection.image.clone();
        stack.set_mask(&gpu, top, Some(selection)).expect("mask");
    });
    check(&mut stack, &mut history, "invert mask (tiles)", &mut |stack, history| {
        let inverted: MaskImage = stack.mask_images()[&top].inverted();
        let tiles = stack.replace_mask(&gpu, TileTarget::Mask(top), &inverted).expect("invert");
        history.push_tiles("Invert mask", TileTarget::Mask(top), tiles);
    });
    check(&mut stack, &mut history, "fill pixels in the selection", &mut |stack, history| {
        let selection: MaskImage = MaskImage::clone(&stack.selection.image);
        let [x, y, width, height] = selection.bounds(1).expect("selected");
        let mut pixels: Vec<f16> = Vec::new();
        for row in y..y + height {
            for column in x..x + width {
                let amount: f32 = selection.coverage(column, row);
                pixels.extend([amount, 0.0, 0.0, 1.0].map(f16::from_f32));
            }
        }
        let tiles = stack.write_pixels(&gpu, top, x, y, width, height, &pixels).expect("fill");
        history.push_tiles("Fill", TileTarget::Pixels(top), tiles);
    });
    check(&mut stack, &mut history, "disable mask", &mut |stack, _| {
        let layer = stack.layer_mut(top).expect("top");
        layer.mask.as_mut().expect("mask").enabled = false;
        layer.mask_version += 1;
    });
    check(&mut stack, &mut history, "delete mask", &mut |stack, _| stack.set_mask(&gpu, top, None).expect("delete"));
    check(&mut stack, &mut history, "canvas op with a selection", &mut |stack, history| {
        history.apply_canvas_op(&gpu, stack, &CanvasOp::RotateClockwise).expect("rotate");
    });
    // Back to the start, then forward again
    let end: LinearImage = render(&gpu, &mut stack);
    history.jump_to(&gpu, &mut stack, 0).expect("start");
    assert!(stack.selection.image.is_empty() && !stack.selection_active);
    history.jump_to(&gpu, &mut stack, usize::MAX).expect("end");
    assert!(same(&render(&gpu, &mut stack), &end));
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}
