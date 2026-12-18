//! Values survive open → composite → export in the float formats (WARP): RGB under zero or negative alpha, alpha
//! outside [0, 1], negative and above-1 colour. The bottom visible layer composites onto nothing as a copy; a
//! shader layer at full opacity, unmasked, is its effect's output as-is.

use std::path::{Path, PathBuf};

use half::f16;
use shaderpaint_core::effect::{Effect, Pass};
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage, LoadedImage};
use shaderpaint_core::layers::{CpuStack, LayerStack};
use shaderpaint_core::project::{self, DocumentState, Project};

const WIDTH: u32 = 11;
const HEIGHT: u32 = 6;

/// Every awkward kind of value, per texel.
fn awkward() -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let red: f32 = x as f32 * 0.37 - 1.1;
            let green: f32 = (y as f32 * 1.7).exp2() / 3.0;
            let blue: f32 = ((x * 7 + y * 3) % 11) as f32 * 0.123;
            let alpha: f32 = match x % 4 {
                0 => 0.0,
                1 => -(y as f32 + 1.0) * 0.25,
                2 => 1.0 + y as f32 * 0.5,
                _ => y as f32 / 7.0,
            };
            pixels.extend([red, green, blue, alpha].map(f16::from_f32));
        }
    }
    LinearImage { width: WIDTH, height: HEIGHT, pixels }
}

fn scratch(name: &str) -> PathBuf {
    let folder: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join("float_values");
    std::fs::create_dir_all(&folder).expect("scratch folder");
    folder.join(name)
}

fn bits(image: &LinearImage) -> Vec<u16> {
    image.pixels.iter().map(|value: &f16| value.to_bits()).collect()
}

/// How many of `image`'s values equal `expected`'s, bit for bit.
fn identical(image: &LinearImage, expected: &LinearImage) -> usize {
    bits(image).iter().zip(bits(expected)).filter(|(a, b)| **a == *b).count()
}

const FLOAT_EXPORTS: [ExportFormat; 4] =
    [ExportFormat::DdsHalf, ExportFormat::DdsFloat, ExportFormat::ExrHalf, ExportFormat::ExrFloat];

fn exports_round_trip(rendered: &LinearImage, expected: &LinearImage, name: &str) {
    for format in FLOAT_EXPORTS {
        let path: PathBuf = scratch(&format!("{name}_{format:?}.{}", format.extension()));
        image_io::save(rendered, &path, format).expect("export");
        let reopened: LoadedImage = image_io::load(&path).expect("reopen");
        assert_eq!(bits(&reopened.image), bits(expected), "{name} through {format:?}");
    }
}

#[test]
fn a_pixel_layer_survives_composite_and_export_exactly() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let original: LinearImage = awkward();
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "awkward", &original).expect("layer");
    let rendered: LinearImage = stack.render_image(&gpu).expect("render");
    let total: usize = original.pixels.len();
    assert_eq!(identical(&rendered, &original), total, "composite of one pixel layer is a copy");
    exports_round_trip(&rendered, &original, "pixel");
    // The CPU copy (device-loss recovery) and a project file keep them too
    let snapshot: CpuStack = stack.snapshot();
    let mut rebuilt: LayerStack = LayerStack::from_cpu(&gpu, snapshot.clone()).expect("from CPU");
    assert_eq!(identical(&rebuilt.render_image(&gpu).expect("render"), &original), total, "rebuilt from the CPU copy");
    let path: PathBuf = scratch("awkward.shaderpaint");
    project::save(&path, &snapshot, &DocumentState::default(), None).expect("save project");
    let loaded: Project = project::load(&path).expect("load project");
    let mut reopened: LayerStack = LayerStack::from_cpu(&gpu, loaded.stack).expect("from project");
    assert_eq!(identical(&reopened.render_image(&gpu).expect("render"), &original), total, "through a project file");
    gpu.wait_idle().expect("idle");
    for done in [stack, rebuilt, reopened] {
        done.release(&gpu);
    }
}

#[test]
fn a_pass_through_shader_layer_keeps_the_values() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let original: LinearImage = awkward();
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "awkward", &original).expect("layer");
    let effect: Effect = Effect {
        name: "Pass-through".into(),
        params: Vec::new(),
        common: String::new(),
        passes: vec![Pass::new("Output", "return Input.Load(pixel);")],
    };
    stack.add_effect_layer("pass-through", effect, false);
    stack.compile_now(&gpu).expect("compile");
    let rendered: LinearImage = stack.render_image(&gpu).expect("render");
    assert_eq!(identical(&rendered, &original), original.pixels.len(), "a pass-through effect is a copy");
    exports_round_trip(&rendered, &original, "pass_through");
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}

/// The user's file (copied into `Claude/gui-test/data/`): open → composite → DDS half, all 16384 values.
#[test]
#[ignore = "needs Claude/gui-test/data/perlin_noise.dds (not in git)"]
fn the_users_noise_survives_open_and_export() {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Claude/gui-test/data/perlin_noise.dds");
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let source: LoadedImage = image_io::load_on(&gpu, &path).expect("opens");
    let mut stack: LayerStack = LayerStack::new(&gpu, source.image.width, source.image.height).expect("stack");
    stack.add_pixel_layer(&gpu, "perlin_noise", &source.image).expect("layer");
    let rendered: LinearImage = stack.render_image(&gpu).expect("render");
    let exported: PathBuf = scratch("perlin_noise_export.dds");
    image_io::save(&rendered, &exported, ExportFormat::DdsHalf).expect("export");
    let reopened: LoadedImage = image_io::load(&exported).expect("reopen");
    let same: usize = identical(&reopened.image, &source.image);
    eprintln!("perlin_noise: {same} of {} values identical after open → export dds-half", source.image.pixels.len());
    assert_eq!(same, source.image.pixels.len());
    gpu.wait_idle().expect("idle");
    stack.release(&gpu);
}
