//! Undo/redo on WARP: for every kind of change and canvas operation, the composite after undo is bit-identical to
//! the one before the change, and after redo to the one after it. Plus tile snapshots, merging and the budget.

use std::path::{Path, PathBuf};
use std::time::Duration;

use half::f16;
use shaderpaint_core::canvas_ops::{Anchor, CanvasOp, Filter};
use shaderpaint_core::effect::{self, Param, ParamType, PassSize};
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::history::{History, MERGE_GAP};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage};
use shaderpaint_core::layers::{BlendMode, FileImage, ImageSource, Layer, LayerStack, TILE_SIZE, TileTarget};

const WIDTH: u32 = 23;
const HEIGHT: u32 = 17;

fn image(width: u32, height: u32, seed: u32) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let value = |channel: u32| -> f32 { ((x * 7 + y * 13 + channel * 5 + seed * 3) % 29) as f32 / 14.0 };
            pixels.extend([value(0), value(1), value(2), 0.25 + (x % 4) as f32 * 0.25].map(f16::from_f32));
        }
    }
    LinearImage { width, height, pixels }
}

/// Bit-for-bit image comparison that reports a count instead of dumping pixels.
fn same(a: &LinearImage, b: &LinearImage) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.pixels.iter().zip(&b.pixels).all(|(x, y)| x.to_bits() == y.to_bits())
}

#[track_caller]
fn assert_same(actual: &LinearImage, expected: &LinearImage, context: &str) {
    let differing: usize =
        actual.pixels.iter().zip(&expected.pixels).filter(|(x, y)| x.to_bits() != y.to_bits()).count();
    assert!(
        same(actual, expected),
        "{context}: {}x{} vs {}x{}, {differing} values differ",
        actual.width,
        actual.height,
        expected.width,
        expected.height
    );
}

struct Fixture {
    gpu: Gpu,
    stack: LayerStack,
    history: History,
    bottom: u64,
    tint: u64,
    blur: u64,
}

impl Fixture {
    fn new() -> Fixture {
        let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
        let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
        let bottom: u64 = stack.add_pixel_layer(&gpu, "bottom", &image(WIDTH, HEIGHT, 0)).expect("bottom");
        stack.add_pixel_layer(&gpu, "top", &image(WIDTH, HEIGHT, 1)).expect("top");
        let tint: u64 = stack.add_effect_layer("tint", effect::presets::adjustment(), false);
        let blur: u64 = stack.add_effect_layer("blur", effect::presets::blur(), false);
        stack.layer_mut(blur).expect("blur").opacity = 0.5;
        // Not the identity, so hiding or reordering the tint shows
        stack.layer_mut(tint).expect("tint").effect_mut().expect("effect").values[0] = [1.7, 0.0, 0.0, 0.0];
        let history: History = History::new(&stack);
        Fixture { gpu, stack, history, bottom, tint, blur }
    }

    fn render(&mut self) -> LinearImage {
        self.stack.compile_now(&self.gpu).expect("compile");
        for layer in &self.stack.layers {
            if let Some(effect_layer) = layer.effect() {
                assert!(effect_layer.diagnostics.is_empty(), "{}: {:?}", layer.name, effect_layer.diagnostics);
            }
        }
        self.stack.render_image(&self.gpu).expect("render")
    }

    fn layer(&mut self, id: u64) -> &mut Layer {
        self.stack.layer_mut(id).expect("layer")
    }

    /// Makes a change, then checks undo and redo give back the exact composites.
    fn round_trip(&mut self, label: &str, change: impl FnOnce(&mut Fixture)) {
        let before: LinearImage = self.render();
        let steps: usize = self.history.steps().1;
        change(self);
        self.history.observe(&mut self.stack);
        let after: LinearImage = self.render();
        assert!(!same(&before, &after), "{label}: the change shows");
        assert_eq!(self.history.steps().1, steps + 1, "{label}: one step");
        assert!(
            self.history.steps().0.last().expect("step").contains(label),
            "{:?} vs {label}",
            self.history.steps().0
        );
        assert!(self.history.undo(&self.gpu, &mut self.stack).expect("undo"));
        assert_same(&self.render(), &before, &format!("{label}: undo"));
        assert!(self.history.redo(&self.gpu, &mut self.stack).expect("redo"));
        assert_same(&self.render(), &after, &format!("{label}: redo"));
        // Merges must not swallow the next test's change
        std::thread::sleep(MERGE_GAP / 50);
        self.history.observe(&mut self.stack);
        self.separate();
    }

    /// Ends merging with the last step.
    fn separate(&mut self) {
        self.history.break_merge();
    }
}

#[test]
fn every_document_change_undoes_and_redoes_exactly() {
    let mut fixture: Fixture = Fixture::new();
    let (bottom, tint, blur) = (fixture.bottom, fixture.tint, fixture.blur);
    fixture.round_trip("Add layer", |fixture| {
        let id: u64 = fixture.stack.add_effect_layer("gradient", effect::presets::generator(), true);
        fixture.layer(id).opacity = 0.3;
    });
    fixture.round_trip("Delete layer", |fixture| fixture.stack.remove(&fixture.gpu, bottom));
    fixture.round_trip("opacity", |fixture| fixture.layer(blur).opacity = 0.9);
    fixture.round_trip("blend", |fixture| fixture.layer(blur).blend = BlendMode::Difference);
    fixture.round_trip("Gain", |fixture| {
        let layer: &mut Layer = fixture.layer(tint);
        layer.effect_mut().expect("effect").values[0] = [2.5, 0.0, 0.0, 0.0];
        layer.changed();
    });
    fixture.round_trip("effect", |fixture| {
        let effect_layer = fixture.layer(tint).effect_mut().expect("effect");
        let mut offset: Param = Param::new("Offset", ParamType::Float);
        offset.default[0] = 0.5;
        effect_layer.effect.params.push(offset);
        effect_layer.effect.passes[0].code =
            "float4 color = Input.Load(pixel);\nreturn float4(color.rgb * Tint * Gain + Offset, color.a);".into();
        effect_layer.edited();
    });
    fixture.round_trip("edit Output", |fixture| {
        let effect_layer = fixture.layer(tint).effect_mut().expect("effect");
        effect_layer.effect.passes[0].code =
            "float4 color = Input.Load(pixel);\nreturn float4(color.bgr, color.a);".into();
        effect_layer.edited();
    });
    fixture.round_trip("Radius", |fixture| {
        let layer: &mut Layer = fixture.layer(blur);
        layer.effect_mut().expect("effect").values[0] = [1.0, 0.0, 0.0, 0.0];
        layer.changed();
    });
    fixture.round_trip("effect", |fixture| {
        let effect_layer = fixture.layer(blur).effect_mut().expect("effect");
        effect_layer.effect.passes[0].size = PassSize::Canvas(0.5);
        effect_layer.edited();
    });
    fixture.round_trip("passes", |fixture| {
        let effect_layer = fixture.layer(blur).effect_mut().expect("effect");
        effect_layer.effect.passes.remove(0);
        effect_layer.effect.passes[0].code = "return BoxBlur(Input, uv, float2(0.0, Input.TexelSize.y));".into();
        effect_layer.edited();
    });
    // An image input: bind the tint layer's own copy of the bottom layer
    let file: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join("history_input.exr");
    image_io::save(&image(WIDTH, HEIGHT, 7), &file, ExportFormat::ExrHalf).expect("input file");
    let file: FileImage = FileImage::read(&file).expect("embed");
    fixture.round_trip("effect", |fixture| {
        let effect_layer = fixture.layer(tint).effect_mut().expect("effect");
        effect_layer.effect.params.push(Param::new("Detail", ParamType::Image));
        effect_layer.effect.passes[0].code = "return Input.Load(pixel) + Detail.Load(pixel) * 0.5;".into();
        effect_layer.edited();
    });
    fixture.round_trip("image input", |fixture| {
        let layer: &mut Layer = fixture.layer(tint);
        let effect_layer = layer.effect_mut().expect("effect");
        let index: usize = effect_layer.effect.params.len() - 1;
        effect_layer.images[index] = ImageSource::File(file.clone());
        layer.changed();
    });
    fixture.round_trip("Add layer", |fixture| {
        fixture.stack.add_pixel_layer(&fixture.gpu, "pasted", &image(WIDTH, HEIGHT, 9)).expect("pixel layer");
    });
    fixture.round_trip("Rename", |fixture| {
        fixture.layer(blur).name = "soft".into();
        // Renaming alone doesn't change pixels: pair it with a visible change for the check
        fixture.layer(blur).opacity = 0.2;
    });
    fixture.round_trip("hide", |fixture| fixture.layer(tint).visible = false);
    fixture.round_trip("Reorder layers", |fixture| fixture.stack.layers.swap(0, 2));
}

#[test]
fn canvas_operations_undo_and_redo_exactly() {
    let mut fixture: Fixture = Fixture::new();
    let operations: [CanvasOp; 9] = [
        CanvasOp::Crop { x: 3, y: 2, width: 15, height: 11 },
        CanvasOp::Resize { width: 31, height: 9, filter: Filter::Lanczos3 },
        CanvasOp::Resize { width: 12, height: 20, filter: Filter::Bicubic },
        CanvasOp::CanvasSize { width: 30, height: 12, anchor: Anchor::BottomLeft, fill: [0.2, 0.4, 0.8, 1.0] },
        CanvasOp::RotateClockwise,
        CanvasOp::Rotate180,
        CanvasOp::FlipHorizontal,
        CanvasOp::FlipVertical,
        CanvasOp::Rotate { degrees: 33.0, fill: [0.0; 4] },
    ];
    for op in operations {
        let before: LinearImage = fixture.render();
        let size: [u32; 2] = [fixture.stack.width, fixture.stack.height];
        fixture.history.apply_canvas_op(&fixture.gpu, &mut fixture.stack, &op).expect("op");
        let after: LinearImage = fixture.render();
        assert_eq!([after.width, after.height], op.new_size(size), "{op:?}");
        assert!(!same(&before, &after), "{op:?} shows");
        fixture.history.undo(&fixture.gpu, &mut fixture.stack).expect("undo");
        assert_same(&fixture.render(), &before, &format!("{op:?}: undo"));
        fixture.history.redo(&fixture.gpu, &mut fixture.stack).expect("redo");
        assert_same(&fixture.render(), &after, &format!("{op:?}: redo"));
    }
    // All the way back, then all the way forward
    let last: LinearImage = fixture.render();
    fixture.history.jump_to(&fixture.gpu, &mut fixture.stack, 0).expect("jump back");
    assert_eq!([fixture.stack.width, fixture.stack.height], [WIDTH, HEIGHT]);
    fixture.history.jump_to(&fixture.gpu, &mut fixture.stack, usize::MAX).expect("jump forward");
    assert_same(&fixture.render(), &last, "jump forward");
}

#[test]
fn pixel_edits_store_only_touched_tiles() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let (width, height): (u32, u32) = (1200, 800);
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    let id: u64 = stack.add_pixel_layer(&gpu, "canvas", &image(width, height, 0)).expect("layer");
    let mut history: History = History::new(&stack);
    let before: LinearImage = stack.render_image(&gpu).expect("before");
    // A 20×10 stroke across the tile corner at (256, 256)
    let stroke: Vec<f16> = vec![f16::from_f32(3.0); 20 * 10 * 4];
    let tiles = stack.write_pixels(&gpu, id, 250, 251, 20, 10, &stroke).expect("write");
    let corners: Vec<(u32, u32, u32, u32)> =
        tiles.iter().map(|tile| (tile.x, tile.y, tile.width, tile.height)).collect();
    let size: u32 = TILE_SIZE;
    assert_eq!(
        corners,
        vec![(0, 0, size, size), (size, 0, size, size), (0, size, size, size), (size, size, size, size)]
    );
    let tile_bytes: usize = tiles.iter().map(|tile| tile.before.len() * 2 * 2).sum();
    history.push_tiles("Stroke", TileTarget::Pixels(id), tiles);
    assert_eq!(history.bytes(), tile_bytes);
    assert!(history.bytes() < (width * height * 8) as usize * 2, "less than full before/after images");
    let after: LinearImage = stack.render_image(&gpu).expect("after");
    // A single layer's composite is a copy: alpha 3 stays 3, colour stays HDR
    assert_eq!(after.pixel(255, 255), [3.0, 3.0, 3.0, 3.0]);
    history.undo(&gpu, &mut stack).expect("undo");
    assert_same(&stack.render_image(&gpu).expect("undone"), &before, "tiles undo");
    history.redo(&gpu, &mut stack).expect("redo");
    assert_same(&stack.render_image(&gpu).expect("redone"), &after, "tiles redo");
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn typing_merges_into_one_step_until_a_pause() {
    let mut fixture: Fixture = Fixture::new();
    let tint: u64 = fixture.tint;
    for text in ["r", "re", "ret", "retu"] {
        let effect_layer = fixture.layer(tint).effect_mut().expect("effect");
        effect_layer.effect.passes[0].code = text.into();
        effect_layer.edited();
        fixture.history.observe(&mut fixture.stack);
    }
    assert_eq!(fixture.history.steps().0, vec!["tint: edit Output"]);
    std::thread::sleep(MERGE_GAP + Duration::from_millis(100));
    let effect_layer = fixture.layer(tint).effect_mut().expect("effect");
    effect_layer.effect.passes[0].code = "return".into();
    effect_layer.edited();
    fixture.history.observe(&mut fixture.stack);
    assert_eq!(fixture.history.steps().0.len(), 2, "a pause starts a new step");
    // A different edit never merges
    fixture.layer(tint).opacity = 0.4;
    fixture.history.observe(&mut fixture.stack);
    assert_eq!(fixture.history.steps().0.len(), 3);
    fixture.history.undo(&fixture.gpu, &mut fixture.stack).expect("undo");
    fixture.history.undo(&fixture.gpu, &mut fixture.stack).expect("undo");
    assert_eq!(fixture.layer(tint).effect().expect("effect").effect.passes[0].code, "retu");
}

#[test]
fn the_budget_drops_the_oldest_steps() {
    let mut fixture: Fixture = Fixture::new();
    fixture.history.budget = 3 * WIDTH as usize * HEIGHT as usize * 8 * 2;
    for op in [CanvasOp::FlipHorizontal, CanvasOp::FlipVertical, CanvasOp::Rotate180, CanvasOp::FlipHorizontal] {
        fixture.history.apply_canvas_op(&fixture.gpu, &mut fixture.stack, &op).expect("op");
    }
    assert!(fixture.history.bytes() <= fixture.history.budget);
    assert!(fixture.history.dropped >= 1, "oldest dropped");
    assert_eq!(fixture.history.steps().0.last().copied(), Some("Flip horizontal"));
}
