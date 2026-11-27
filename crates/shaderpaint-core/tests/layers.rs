//! The layer stack and effects on WARP: blend modes against a CPU reference, caching, shader/generator layers,
//! multi-pass effects, image inputs, codegen and error mapping.

use std::path::{Path, PathBuf};

use half::f16;
use shaderpaint_core::effect::{self, Diagnostic, Effect, Param, ParamType, Pass, PassSize, ProblemLocation};
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage};
use shaderpaint_core::layers::{BlendMode, FileImage, ImageSource, LayerStack};

const WIDTH: u32 = 13;
const HEIGHT: u32 = 7;

fn image(pixel: impl Fn(u32, u32) -> [f32; 4]) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            pixels.extend(pixel(x, y).map(f16::from_f32));
        }
    }
    LinearImage { width: WIDTH, height: HEIGHT, pixels }
}

fn below_pixel(x: u32, y: u32) -> [f32; 4] {
    [x as f32 / 8.0, y as f32 / 6.0, 0.7 - x as f32 * 0.03, if x < 3 { 0.0 } else { 0.25 + y as f32 * 0.1 }]
}

fn layer_pixel(x: u32, y: u32) -> [f32; 4] {
    [1.2 - y as f32 * 0.2, (x * y % 5) as f32 * 0.2, 0.4, (x as f32 * 0.08).min(1.0)]
}

fn blend_color(mode: BlendMode, below: f32, layer: f32) -> f32 {
    match mode {
        BlendMode::Normal => layer,
        BlendMode::Multiply => below * layer,
        BlendMode::Screen => below + layer - below * layer,
        BlendMode::Overlay => {
            if below <= 0.5 {
                2.0 * below * layer
            } else {
                1.0 - 2.0 * (1.0 - below) * (1.0 - layer)
            }
        }
        BlendMode::Darken => below.min(layer),
        BlendMode::Lighten => below.max(layer),
        BlendMode::Add => below + layer,
        BlendMode::Subtract => below - layer,
        BlendMode::Difference => (below - layer).abs(),
    }
}

/// W3C "over" with a separable blend mode, straight alpha (what pixel and generator layers do).
fn over(mode: BlendMode, below: [f32; 4], layer: [f32; 4], opacity: f32) -> [f32; 4] {
    let layer_alpha: f32 = layer[3].clamp(0.0, 1.0) * opacity;
    let below_alpha: f32 = below[3].clamp(0.0, 1.0);
    let alpha: f32 = layer_alpha + below_alpha * (1.0 - layer_alpha);
    let mut out: [f32; 4] = [0.0, 0.0, 0.0, alpha];
    for channel in 0..3 {
        let mixed: f32 =
            (1.0 - below_alpha) * layer[channel] + below_alpha * blend_color(mode, below[channel], layer[channel]);
        let premultiplied: f32 = layer_alpha * mixed + (1.0 - layer_alpha) * below_alpha * below[channel];
        out[channel] = if alpha > 0.0 { premultiplied / alpha } else { 0.0 };
    }
    out
}

fn half(value: f32) -> f32 {
    f16::from_f32(value).to_f32()
}

fn assert_close(actual: [f32; 4], expected: [f32; 4], tolerance: f32, context: &str) {
    for channel in 0..4 {
        let difference: f32 = (actual[channel] - expected[channel]).abs();
        let allowed: f32 = tolerance * expected[channel].abs().max(1.0);
        assert!(difference <= allowed, "{context}: channel {channel}: {actual:?} vs {expected:?}");
    }
}

fn compile(gpu: &Gpu, stack: &mut LayerStack) {
    stack.compile_now(gpu).expect("compile");
    for layer in &stack.layers {
        if let Some(effect_layer) = layer.effect() {
            assert!(effect_layer.problems.is_empty(), "{}: {:?}", layer.name, effect_layer.problems);
            assert!(effect_layer.diagnostics.is_empty(), "{}: {:?}", layer.name, effect_layer.diagnostics);
        }
    }
}

#[test]
fn blend_modes_match_the_reference() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    let below: LinearImage = image(below_pixel);
    let top: LinearImage = image(layer_pixel);
    stack.add_pixel_layer(&gpu, "below", &below).expect("below");
    let top_id: u64 = stack.add_pixel_layer(&gpu, "top", &top).expect("top");
    for mode in BlendMode::ALL {
        for opacity in [1.0, 0.6] {
            let layer = stack.layer_mut(top_id).expect("top");
            layer.blend = mode;
            layer.opacity = opacity;
            let result: LinearImage = stack.render_image(&gpu).expect("render");
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let expected: [f32; 4] = over(mode, below.pixel(x, y), top.pixel(x, y), opacity);
                    assert_close(result.pixel(x, y), expected, 2e-3, &format!("{mode:?} {opacity} at {x},{y}"));
                }
            }
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn unchanged_layers_are_not_rerun() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "below", &image(below_pixel)).expect("below");
    let shader: u64 = stack.add_effect_layer("tint", effect::presets::adjustment(), false);
    let top: u64 = stack.add_pixel_layer(&gpu, "top", &image(layer_pixel)).expect("top");
    compile(&gpu, &mut stack);
    stack.render_image(&gpu).expect("first");
    // below composite, shader pass, shader composite, top composite
    assert_eq!(stack.dispatches, 4);
    stack.render_image(&gpu).expect("again");
    assert_eq!(stack.dispatches, 4, "nothing changed: nothing re-runs");
    stack.layer_mut(top).expect("top").opacity = 0.5;
    stack.render_image(&gpu).expect("opacity");
    assert_eq!(stack.dispatches, 5, "only the top composite re-runs");
    let layer = stack.layer_mut(shader).expect("shader");
    layer.effect_mut().expect("effect").values[0] = [2.0, 0.0, 0.0, 0.0];
    layer.changed();
    stack.render_image(&gpu).expect("param");
    assert_eq!(stack.dispatches, 8, "the shader pass and the two composites above it re-run");
    stack.layer_mut(top).expect("top").visible = false;
    stack.render_image(&gpu).expect("hidden");
    assert_eq!(stack.dispatches, 8, "hiding the top layer only changes which composite is shown");
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn shader_layers_adjust_what_is_below() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    let below: LinearImage = image(below_pixel);
    stack.add_pixel_layer(&gpu, "below", &below).expect("below");
    let shader: u64 = stack.add_effect_layer("tint", effect::presets::adjustment(), false);
    compile(&gpu, &mut stack);
    {
        let layer = stack.layer_mut(shader).expect("shader");
        let effect_layer = layer.effect_mut().expect("effect");
        effect_layer.values[0] = [3.0, 0.0, 0.0, 0.0]; // Gain
        effect_layer.values[1] = [1.0, 0.5, 0.25, 0.0]; // Tint
        layer.opacity = 0.75;
        layer.changed();
    }
    let result: LinearImage = stack.render_image(&gpu).expect("render");
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            // The composite below: a pixel layer over nothing (no colour where alpha is 0)
            let source: [f32; 4] = over(BlendMode::Normal, [0.0; 4], below.pixel(x, y), 1.0);
            let adjusted: [f32; 4] = [half(source[0] * 3.0), half(source[1] * 1.5), half(source[2] * 0.75), source[3]];
            let expected: [f32; 4] =
                std::array::from_fn(|channel: usize| source[channel] + (adjusted[channel] - source[channel]) * 0.75);
            assert_close(result.pixel(x, y), expected, 2e-3, &format!("at {x},{y}"));
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn generators_draw_over_like_pixel_layers() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    let mut gradient: Effect = effect::presets::generator();
    gradient.passes[0].code = "return float4(lerp(Low, High, uv.x), uv.y);".into();
    stack.add_pixel_layer(&gpu, "below", &image(below_pixel)).expect("below");
    let id: u64 = stack.add_effect_layer("gradient", gradient, true);
    stack.layer_mut(id).expect("gradient").blend = BlendMode::Multiply;
    compile(&gpu, &mut stack);
    let result: LinearImage = stack.render_image(&gpu).expect("render");
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let u: f32 = (x as f32 + 0.5) / WIDTH as f32;
            let v: f32 = (y as f32 + 0.5) / HEIGHT as f32;
            let generated: [f32; 4] = [half(u), half(u), half(u), half(v)];
            let expected: [f32; 4] = over(BlendMode::Multiply, below_pixel(x, y).map(half), generated, 1.0);
            assert_close(result.pixel(x, y), expected, 2e-3, &format!("at {x},{y}"));
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn multi_pass_blur_matches_the_reference() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    let source: LinearImage =
        image(|x: u32, y: u32| [((x * 7 + y * 3) % 11) as f32 / 4.0, (x % 2) as f32, y as f32, 1.0]);
    stack.add_pixel_layer(&gpu, "source", &source).expect("source");
    let blur: u64 = stack.add_effect_layer("blur", effect::presets::blur(), false);
    compile(&gpu, &mut stack);
    let radius: i32 = 2;
    {
        let layer = stack.layer_mut(blur).expect("blur");
        layer.effect_mut().expect("effect").values[0] = [radius as f32, 0.0, 0.0, 0.0];
        layer.changed();
    }
    let result: LinearImage = stack.render_image(&gpu).expect("render");
    let clamp = |value: i32, size: u32| -> u32 { value.clamp(0, size as i32 - 1) as u32 };
    let taps: f32 = (2 * radius + 1) as f32;
    // Horizontal pass into an RGBA16F intermediate, then vertical
    let horizontal = |x: u32, y: u32| -> [f32; 4] {
        let mut sum: [f32; 4] = [0.0; 4];
        for offset in -radius..=radius {
            let texel: [f32; 4] = source.pixel(clamp(x as i32 + offset, WIDTH), y);
            for channel in 0..4 {
                sum[channel] += texel[channel];
            }
        }
        sum.map(|value: f32| half(value / taps))
    };
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let mut sum: [f32; 4] = [0.0; 4];
            for offset in -radius..=radius {
                let texel: [f32; 4] = horizontal(x, clamp(y as i32 + offset, HEIGHT));
                for channel in 0..4 {
                    sum[channel] += texel[channel];
                }
            }
            let expected: [f32; 4] = sum.map(|value: f32| value / taps);
            assert_close(result.pixel(x, y), expected, 3e-3, &format!("at {x},{y}"));
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn half_size_intermediate_and_image_inputs() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    let bottom: LinearImage = image(below_pixel);
    let bottom_id: u64 = stack.add_pixel_layer(&gpu, "bottom", &bottom).expect("bottom");
    let file: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join("layers_detail.exr");
    let detail: LinearImage = image(layer_pixel);
    image_io::save(&detail, &file, ExportFormat::ExrHalf).expect("detail file");
    let mut small: Pass = Pass::new("Small", "return float4(OutputSize, 0.0, 1.0);");
    small.size = PassSize::Canvas(0.5);
    let effect: Effect = Effect {
        name: "inputs".into(),
        params: vec![Param::new("Under", ParamType::Image), Param::new("Detail", ParamType::Image)],
        common: String::new(),
        passes: vec![
            small,
            Pass::new(
                "Output",
                "float4 size = Small.Load(int2(0, 0));\nreturn float4(Under.Load(pixel).r, Detail.Load(pixel).g, size.x * 100.0 + size.y, Small.Size.x);",
            ),
        ],
    };
    let id: u64 = stack.add_effect_layer("inputs", effect, true);
    {
        let effect_layer = stack.layer_mut(id).expect("inputs").effect_mut().expect("effect");
        effect_layer.images[0] = ImageSource::Layer(bottom_id);
        effect_layer.images[1] = ImageSource::File(FileImage::read(&file).expect("embed"));
    }
    compile(&gpu, &mut stack);
    stack.layer_mut(bottom_id).expect("bottom").visible = false;
    let result: LinearImage = stack.render_image(&gpu).expect("render");
    // Small is 7×4 (13×7 × 0.5, rounded); the generator is opaque only where its alpha (Small.Size.x = 7) clamps
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let expected: [f32; 4] = [bottom.pixel(x, y)[0], detail.pixel(x, y)[1], 704.0, 1.0];
            assert_close(result.pixel(x, y), expected, 2e-3, &format!("at {x},{y}"));
        }
    }
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn errors_map_to_tabs_and_the_last_good_version_keeps_rendering() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "below", &image(below_pixel)).expect("below");
    let id: u64 = stack.add_effect_layer("tint", effect::presets::adjustment(), false);
    compile(&gpu, &mut stack);
    let good: LinearImage = stack.render_image(&gpu).expect("good");
    let good_version: u64 = stack.layer_mut(id).unwrap().effect().unwrap().compiled_version();
    {
        let effect_layer = stack.layer_mut(id).unwrap().effect_mut().unwrap();
        effect_layer.effect.passes[0].code = "float4 color = Input.Load(pixel);\nreturn colour * Gain;".into();
        effect_layer.effect.common = "float Twice(float value) { return value * 2.0 }".into();
        effect_layer.edited();
    }
    stack.compile_now(&gpu).expect("compile");
    let effect_layer = stack.layer_mut(id).unwrap().effect().unwrap();
    assert_eq!(effect_layer.compiled_version(), good_version, "the failed edit doesn't replace the kernels");
    let tabs: Vec<(&str, u32)> = effect_layer
        .diagnostics
        .iter()
        .map(|diagnostic: &Diagnostic| (diagnostic.tab.as_str(), diagnostic.line))
        .collect();
    assert!(tabs.contains(&("Common", 1)), "{:?}", effect_layer.diagnostics);
    assert!(tabs.contains(&("Output", 2)), "{:?}", effect_layer.diagnostics);
    let output_error: &Diagnostic =
        effect_layer.diagnostics.iter().find(|diagnostic| diagnostic.tab == "Output").unwrap();
    assert!(output_error.message.contains("colour"), "{output_error:?}");
    assert_eq!(output_error.column, 8);
    assert_eq!(stack.render_image(&gpu).expect("still renders"), good);
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

#[test]
fn the_parameter_table_is_validated() {
    let mut effect: Effect = effect::presets::adjustment();
    assert!(effect::validate(&effect).is_empty());
    effect.params[0].name = "2fast".into();
    effect.params[1].name = "uv".into();
    effect.params.push(Param::new("Tint", ParamType::Float));
    effect.params.push(Param::new("Tint", ParamType::Float));
    effect.params[3].min = 5.0;
    effect.params[3].max = 1.0;
    effect.passes.push(Pass::new("Tint", "return 0;"));
    let mut small: Pass = Pass::new("Last", "return 0;");
    small.size = PassSize::Canvas(0.5);
    effect.passes.push(small);
    let locations: Vec<ProblemLocation> =
        effect::validate(&effect).into_iter().map(|problem| problem.location).collect();
    assert_eq!(
        locations,
        vec![
            ProblemLocation::ParamName(0),
            ProblemLocation::ParamName(1),
            ProblemLocation::ParamName(3),
            ProblemLocation::ParamRange(3),
            ProblemLocation::PassName(1),
            ProblemLocation::PassSize(2),
        ]
    );
}

#[test]
fn generated_code_has_the_prelude_and_line_directives() {
    let effect: Effect = effect::presets::blur();
    let hlsl: String = effect::generate(&effect, 1);
    for expected in [
        "static Image Input;",
        "static Image BlurH;",
        "static int Radius;",
        "Radius = asint(__Values[0].x);",
        "#line 1 \"Common\"",
        "#line 1 \"Output\"",
        "[numthreads(8, 8, 1)]",
        "uint2 pixel = __Tile.xy + __id.xy;",
        "if (any(__id.xy >= __Tile.zw) || any(pixel >= __Output.yz)) return;",
        "if (__Slot >= __DescriptorCount) return 0.0;",
    ] {
        assert!(hlsl.contains(expected), "missing {expected}:\n{hlsl}");
    }
    assert!(!effect::generate(&effect, 0).contains("static Image BlurH;"), "a pass doesn't see itself");
}
