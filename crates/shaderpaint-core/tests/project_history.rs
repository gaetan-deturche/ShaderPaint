//! Project files, version 2, on WARP: the undo history saved part-way and reloaded undoes and redoes every step
//! bit-identically (pixels and document state); image inputs are embedded once per content and survive their
//! source files; version-1 files still load (empty history, image inputs read from their paths when present);
//! autosave snapshots share the history's data.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use half::f16;
use shaderpaint_core::brush::{BrushMode, BrushSettings, Stroke};
use shaderpaint_core::canvas_ops::CanvasOp;
use shaderpaint_core::effect::{self, Param, ParamType};
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::history::{DocState, History, HistoryData};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage};
use shaderpaint_core::layers::{BlendMode, FileImage, ImageSource, LayerContent, LayerStack, TileTarget};
use shaderpaint_core::mask::{self, FULL, MaskImage, Shape};
use shaderpaint_core::project::{self, Autosaver, DocumentState, Project, RecoveryInfo};

const WIDTH: u32 = 300;
const HEIGHT: u32 = 200;

fn folder(name: &str) -> PathBuf {
    let path: PathBuf =
        std::env::temp_dir().join(format!("shaderpaint-history-tests-{}", std::process::id())).join(name);
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("test folder");
    path
}

fn image(width: u32, height: u32, seed: u32) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let value = |channel: u32| -> f32 { ((x * 3 + y * 5 + channel * 11 + seed) % 37) as f32 / 9.0 - 0.3 };
            pixels.extend([value(0), value(1), value(2), 0.3 + (x % 3) as f32 * 0.35].map(f16::from_f32));
        }
    }
    LinearImage { width, height, pixels }
}

fn same(a: &LinearImage, b: &LinearImage) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.pixels.iter().zip(&b.pixels).all(|(x, y)| x.to_bits() == y.to_bits())
}

struct Session {
    gpu: Gpu,
    stack: LayerStack,
    history: History,
}

impl Session {
    fn render(&mut self) -> LinearImage {
        self.stack.compile_now(&self.gpu).expect("compile");
        self.stack.render_image(&self.gpu).expect("render")
    }

    fn stroke(&mut self, target: TileTarget, color: [f32; 3], points: &[[f32; 2]]) {
        let settings: BrushSettings = BrushSettings { size: 14.0, color, ..Default::default() };
        let mut stroke: Stroke = Stroke::new(&self.stack, target, BrushMode::Paint, settings, None).expect("stroke");
        for point in points {
            stroke.add_point(*point, 1.0);
        }
        let tiles = stroke.finish(&self.gpu, &mut self.stack).expect("finish");
        self.history.push_tiles("Brush", target, tiles);
    }

    /// A document change recorded as its own step.
    fn edit(&mut self, change: impl FnOnce(&Gpu, &mut LayerStack)) {
        change(&self.gpu, &mut self.stack);
        self.history.observe(&mut self.stack);
        self.history.break_merge();
    }
}

/// Every kind of history entry: tiles (pixels, a mask, the selection), document states (layers added, removed,
/// effects, values, code, an image input, masks, properties) and a canvas operation.
fn build(dir: &Path) -> Session {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    let base: u64 = stack.add_pixel_layer(&gpu, "base", &image(WIDTH, HEIGHT, 1)).expect("base");
    let history: History = History::new(&stack);
    let mut session: Session = Session { gpu, stack, history };
    session.stroke(TileTarget::Pixels(base), [1.0, 0.2, 0.1], &[[10.0, 10.0], [280.0, 60.0]]);
    let mut blur: u64 = 0;
    session.edit(|_gpu, stack| blur = stack.add_effect_layer("blur", effect::presets::blur(), false));
    session.edit(|_gpu, stack| {
        let layer = stack.layer_mut(blur).expect("blur");
        layer.effect_mut().expect("effect").values[0] = [2.0, 0.0, 0.0, 0.0];
        layer.changed();
    });
    let input_path: PathBuf = dir.join("input.png");
    image_io::save(&image(WIDTH, HEIGHT, 5), &input_path, ExportFormat::Png16).expect("input file");
    let input: FileImage = FileImage::read(&input_path).expect("embed");
    session.edit(|_gpu, stack| {
        let effect_layer = stack.layer_mut(blur).and_then(|layer| layer.effect_mut()).expect("effect");
        effect_layer.effect.params.push(Param::new("Detail", ParamType::Image));
        effect_layer.effect.passes[1].code =
            "return BoxBlur(BlurH, uv, float2(0.0, BlurH.TexelSize.y)) * 0.8 + Detail.Load(pixel) * 0.2;".into();
        effect_layer.edited();
    });
    session.edit(|_gpu, stack| {
        let layer = stack.layer_mut(blur).expect("blur");
        let effect_layer = layer.effect_mut().expect("effect");
        let index: usize = effect_layer.effect.params.len() - 1;
        effect_layer.images[index] = ImageSource::File(input.clone());
        layer.changed();
    });
    let ellipse: MaskImage = mask::rasterize(&Shape::Ellipse([30.0, 20.0, 200.0, 140.0]), WIDTH, HEIGHT);
    session.edit(|gpu, stack| stack.set_mask(gpu, blur, Some(Arc::new(ellipse))).expect("mask"));
    session.stroke(TileTarget::Mask(blur), [0.0; 3], &[[60.0, 100.0], [220.0, 100.0]]);
    let selection: MaskImage = mask::rasterize(&Shape::Rectangle([40.0, 30.0, 150.0, 90.0]), WIDTH, HEIGHT);
    session.history.set_selection(&session.gpu, &mut session.stack, "Select", Some(&selection)).expect("select");
    let mut top: u64 = 0;
    session.edit(|gpu, stack| top = stack.add_pixel_layer(gpu, "top", &image(WIDTH, HEIGHT, 3)).expect("top"));
    session.edit(|_gpu, stack| {
        let layer = stack.layer_mut(top).expect("top");
        layer.blend = BlendMode::Overlay;
        layer.opacity = 0.7;
    });
    session.stroke(TileTarget::Pixels(top), [0.1, 0.9, 0.3], &[[150.0, 10.0], [150.0, 190.0]]);
    let mut gradient: u64 = 0;
    session.edit(|_gpu, stack| gradient = stack.add_effect_layer("gradient", effect::presets::generator(), true));
    session.edit(|gpu, stack| stack.remove(gpu, top));
    session
        .history
        .apply_canvas_op(&session.gpu, &mut session.stack, &CanvasOp::Crop { x: 20, y: 10, width: 250, height: 170 })
        .expect("crop");
    session.edit(|_gpu, stack| stack.layer_mut(gradient).expect("gradient").opacity = 0.4);
    session.stroke(TileTarget::Pixels(base), [0.2, 0.2, 1.0], &[[5.0, 160.0], [240.0, 20.0]]);
    session
}

#[test]
fn the_history_survives_save_and_reload() {
    let dir: PathBuf = folder("history");
    let mut original: Session = build(&dir);
    let (labels, count) = original.history.steps();
    let labels: Vec<String> = labels.into_iter().map(str::to_string).collect();
    assert_eq!(count, labels.len());
    assert!(count >= 15, "{labels:?}");

    // Every step's pixels and document state, from the original session
    let mut renders: Vec<LinearImage> = Vec::new();
    let mut states: Vec<DocState> = Vec::new();
    for position in 0..=count {
        original.history.jump_to(&original.gpu, &mut original.stack, position).expect("jump");
        renders.push(original.render());
        states.push(DocState::capture(&original.stack));
    }
    // Saved part-way: some steps to undo, some to redo
    let middle: usize = count / 2;
    original.history.jump_to(&original.gpu, &mut original.stack, middle).expect("jump");
    let path: PathBuf = dir.join("history.shaderpaint");
    project::save(&path, &original.stack.snapshot(), &DocumentState::default(), Some(&original.history.data()))
        .expect("save");
    let size: u64 = std::fs::metadata(&path).expect("size").len();
    eprintln!("{count} steps, {} bytes of history in memory, file {size} bytes", original.history.bytes());

    let loaded: Project = project::load(&path).expect("load");
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let stack: LayerStack = LayerStack::from_cpu(&gpu, loaded.stack).expect("rebuild");
    let history: History = History::from_data(loaded.history.expect("a history"));
    let mut reloaded: Session = Session { gpu, stack, history };
    {
        let (reloaded_labels, position) = reloaded.history.steps();
        assert_eq!(reloaded_labels, labels.iter().map(String::as_str).collect::<Vec<&str>>(), "the steps");
        assert_eq!(position, middle, "the undo cursor");
    }
    reloaded.history.observe(&mut reloaded.stack);
    assert_eq!(reloaded.history.steps().0.len(), count, "loading records no step");
    let check = |session: &mut Session, position: usize| {
        assert_eq!(DocState::capture(&session.stack), states[position], "the document at step {position}");
        assert!(same(&session.render(), &renders[position]), "the pixels at step {position}");
    };
    check(&mut reloaded, middle);
    for position in (0..middle).rev() {
        assert!(reloaded.history.undo(&reloaded.gpu, &mut reloaded.stack).expect("undo"));
        check(&mut reloaded, position);
    }
    for position in 1..=count {
        assert!(reloaded.history.redo(&reloaded.gpu, &mut reloaded.stack).expect("redo"));
        check(&mut reloaded, position);
    }
    assert!(!reloaded.history.can_redo());
    reloaded.gpu.wait_idle().expect("idle");
    original.gpu.wait_idle().expect("idle");
}

fn zip_entries(path: &Path) -> Vec<String> {
    let archive = zip::ZipArchive::new(std::fs::File::open(path).expect("open")).expect("zip");
    archive.file_names().map(str::to_string).collect()
}

#[test]
fn image_inputs_are_embedded_once_and_outlive_their_files() {
    let dir: PathBuf = folder("inputs");
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let detail: LinearImage = image(WIDTH, HEIGHT, 8);
    let first: PathBuf = dir.join("first.exr");
    let copy: PathBuf = dir.join("copy of first.exr");
    let other: PathBuf = dir.join("other.png");
    image_io::save(&detail, &first, ExportFormat::ExrHalf).expect("first");
    std::fs::copy(&first, &copy).expect("copy");
    image_io::save(&image(WIDTH, HEIGHT, 9), &other, ExportFormat::Png8).expect("other");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "base", &image(WIDTH, HEIGHT, 2)).expect("base");
    for (index, path) in [&first, &copy, &other].into_iter().enumerate() {
        let mut effect = effect::presets::adjustment();
        effect.params.push(Param::new("Detail", ParamType::Image));
        effect.passes[0].code =
            format!("return lerp(Input.Load(pixel), Detail.Load(pixel), {});", 0.2 + index as f32 * 0.2);
        let id: u64 = stack.add_effect_layer(&format!("input {index}"), effect, false);
        let effect_layer = stack.layer_mut(id).and_then(|layer| layer.effect_mut()).expect("effect");
        let slot: usize = effect_layer.effect.params.len() - 1;
        effect_layer.images[slot] = ImageSource::File(FileImage::read(path).expect("embed"));
    }
    stack.compile_now(&gpu).expect("compile");
    let before: LinearImage = stack.render_image(&gpu).expect("render");
    let history: History = History::new(&stack);
    let path: PathBuf = dir.join("inputs.shaderpaint");
    project::save(&path, &stack.snapshot(), &DocumentState::default(), Some(&history.data())).expect("save");
    let files: Vec<String> = zip_entries(&path).into_iter().filter(|name| name.starts_with("files/")).collect();
    assert_eq!(files.len(), 2, "two contents, three bindings: {files:?}");
    // The embedded bytes are the original file's, untouched
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&path).expect("open")).expect("zip");
    let png: String = files.iter().find(|name| name.ends_with(".png")).expect("png").clone();
    let mut bytes: Vec<u8> = Vec::new();
    archive.by_name(&png).expect("entry").read_to_end(&mut bytes).expect("read");
    assert_eq!(bytes, std::fs::read(&other).expect("source"), "stored, not re-encoded");

    for source in [&first, &copy, &other] {
        std::fs::remove_file(source).expect("delete the source");
    }
    let loaded: Project = project::load(&path).expect("load without the sources");
    let mut reopened: LayerStack = LayerStack::from_cpu(&gpu, loaded.stack).expect("rebuild");
    reopened.compile_now(&gpu).expect("compile");
    assert!(same(&reopened.render_image(&gpu).expect("render"), &before), "the same image, sources deleted");
    let paths: Vec<PathBuf> = reopened
        .layers
        .iter()
        .filter_map(|layer| match &layer.content {
            LayerContent::Effect(effect_layer) => effect_layer.images.iter().find_map(|source| match source {
                ImageSource::File(file) => {
                    assert!(file.bytes.is_some(), "embedded");
                    Some(file.path.clone())
                }
                _ => None,
            }),
            LayerContent::Pixel(_) => None,
        })
        .collect();
    assert_eq!(paths, [first, copy, other], "the original paths, kept as information");
    gpu.wait_idle().expect("idle");
}

#[test]
fn version_1_files_still_load() {
    let dir: PathBuf = folder("version1");
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let present: PathBuf = dir.join("present.exr");
    image_io::save(&image(WIDTH, HEIGHT, 4), &present, ExportFormat::ExrHalf).expect("present");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "base", &image(WIDTH, HEIGHT, 6)).expect("base");
    let mut ids: Vec<u64> = Vec::new();
    for name in ["present", "gone"] {
        let mut effect = effect::presets::adjustment();
        effect.params.push(Param::new("Detail", ParamType::Image));
        effect.passes[0].code = "return Input.Load(pixel) * 0.5 + Detail.Load(pixel) * 0.5;".into();
        ids.push(stack.add_effect_layer(name, effect, false));
    }
    let set = |stack: &mut LayerStack, id: u64, path: &Path| {
        let effect_layer = stack.layer_mut(id).and_then(|layer| layer.effect_mut()).expect("effect");
        let slot: usize = effect_layer.effect.params.len() - 1;
        effect_layer.images[slot] = ImageSource::File(FileImage::from_bytes(path.to_path_buf(), Vec::new()));
    };
    set(&mut stack, ids[0], &present);
    set(&mut stack, ids[1], &dir.join("gone.exr"));
    // A version-1 file: no history, no embedded files, image inputs as bare paths
    let mut bytes: Vec<u8> = Vec::new();
    project::write(&stack.snapshot(), &DocumentState::default(), None, None, Cursor::new(&mut bytes)).expect("write");
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
    let mut json: serde_json::Value = {
        let mut text: String = String::new();
        archive.by_name("project.json").expect("json").read_to_string(&mut text).expect("read");
        serde_json::from_str(&text).expect("parse")
    };
    json["version"] = serde_json::json!(1);
    json.as_object_mut().expect("object").remove("files");
    for layer in json["layers"].as_array_mut().expect("layers") {
        if let Some(images) = layer["content"].get_mut("images") {
            for source in images.as_array_mut().expect("images") {
                if let Some(file) = source.get("File") {
                    let path: serde_json::Value = file["path"].clone();
                    *source = serde_json::json!({ "File": path });
                }
            }
        }
    }
    let mut version1 = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).expect("entry");
        let name: String = entry.name().to_string();
        if name.starts_with("files/") {
            continue;
        }
        let mut data: Vec<u8> = Vec::new();
        entry.read_to_end(&mut data).expect("read");
        if name == "project.json" {
            data = json.to_string().into_bytes();
        }
        version1.start_file(name, zip::write::SimpleFileOptions::default()).expect("entry");
        std::io::Write::write_all(&mut version1, &data).expect("write");
    }
    let version1: Vec<u8> = version1.finish().expect("finish").into_inner();

    let loaded: Project = project::read(Cursor::new(version1)).expect("a version-1 file loads");
    assert!(loaded.history.is_none(), "no history: a new one starts");
    assert_eq!(loaded.json.version, 1);
    let files: Vec<&FileImage> = loaded
        .stack
        .layers
        .iter()
        .filter_map(|layer| match &layer.content {
            shaderpaint_core::layers::CpuContent::Effect(data) => data.images.iter().find_map(|source| match source {
                ImageSource::File(file) => Some(file),
                _ => None,
            }),
            shaderpaint_core::layers::CpuContent::Pixel(_) => None,
        })
        .collect();
    assert_eq!(files.len(), 2);
    assert!(files[0].bytes.is_some() && !files[0].hash.is_empty(), "read from its path and embedded now");
    assert!(files[1].bytes.is_none(), "its file is gone: missing, not an error");
    let mut reopened: LayerStack = LayerStack::from_cpu(&gpu, loaded.stack).expect("rebuild");
    reopened.compile_now(&gpu).expect("compile");
    reopened.render_image(&gpu).expect("renders with a missing input");
    gpu.wait_idle().expect("idle");
}

#[test]
fn autosave_snapshots_share_the_history() {
    let dir: PathBuf = folder("autosave");
    let mut session: Session = build(&dir);
    let first: HistoryData = session.history.data();
    let second: HistoryData = session.history.data();
    for (a, b) in first.entries.iter().zip(&second.entries) {
        assert!(Arc::ptr_eq(&a.change, &b.change), "snapshots share the entries");
    }
    let expected: LinearImage = session.render();
    let path: PathBuf = dir.join("Recovery").join("doc.shaderpaint-recovery");
    let mut autosaver: Autosaver = Autosaver::new();
    let info: RecoveryInfo =
        RecoveryInfo { document: None, name: "doc".into(), pid: 0, saved_at: project::now_seconds() };
    autosaver.save(path.clone(), session.stack.snapshot(), DocumentState::default(), Some(first), info);
    autosaver.finish();
    while let Ok((_, outcome)) = autosaver.done.try_recv() {
        outcome.expect("autosaved");
    }
    let loaded: Project = project::load(&path).expect("restore");
    let history: HistoryData = loaded.history.expect("the history");
    assert_eq!(history.entries.len(), session.history.steps().0.len());
    assert_eq!(history.position, session.history.steps().1);
    let mut restored: LayerStack = LayerStack::from_cpu(&session.gpu, loaded.stack).expect("rebuild");
    restored.compile_now(&session.gpu).expect("compile");
    assert!(same(&restored.render_image(&session.gpu).expect("render"), &expected));
    let mut history: History = History::from_data(history);
    history.undo(&session.gpu, &mut restored).expect("undo after a restore");
    session.gpu.wait_idle().expect("idle");
}

/// MANUAL: prints file sizes and save times for a realistic document
/// (`cargo test -p shaderpaint-core --test project_history -- --ignored --nocapture`).
#[test]
#[ignore = "a measurement, run by hand"]
fn report_sizes() {
    let dir: PathBuf = folder("sizes");
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let (width, height): (u32, u32) = (2048, 1536);
    let mut pixels: Vec<f16> = Vec::with_capacity((width * height * 4) as usize);
    let mut seed: u32 = 1;
    for y in 0..height {
        for x in 0..width {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise: f32 = (seed >> 16) as f32 / 65536.0 * 0.05;
            let base = [x as f32 / width as f32, y as f32 / height as f32, 0.5];
            pixels.extend([base[0] + noise, base[1] + noise, base[2] + noise, 1.0].map(f16::from_f32));
        }
    }
    let photo: LinearImage = LinearImage { width, height, pixels };
    let mut stack: LayerStack = LayerStack::new(&gpu, width, height).expect("stack");
    let base: u64 = stack.add_pixel_layer(&gpu, "photo", &photo).expect("photo");
    let history: History = History::new(&stack);
    let mut session: Session = Session { gpu, stack, history };
    for stroke in 0..30u32 {
        let y: f32 = 50.0 + stroke as f32 * 45.0;
        session.stroke(TileTarget::Pixels(base), [1.0, 0.5, 0.2], &[[100.0, y], [1900.0, y + 200.0]]);
    }
    session.edit(|_gpu, stack| {
        stack.add_effect_layer("blur", effect::presets::blur(), false);
    });
    session.edit(|gpu, stack| {
        let id: u64 = stack.layers[1].id;
        stack.set_mask(gpu, id, Some(Arc::new(MaskImage::filled(width, height, FULL)))).expect("mask");
    });
    let blur: u64 = session.stack.layers[1].id;
    for stroke in 0..5u32 {
        let x: f32 = 200.0 + stroke as f32 * 300.0;
        session.stroke(TileTarget::Mask(blur), [0.0; 3], &[[x, 100.0], [x + 100.0, 1400.0]]);
    }
    session
        .history
        .apply_canvas_op(&session.gpu, &mut session.stack, &CanvasOp::Crop { x: 24, y: 24, width: 2000, height: 1488 })
        .expect("crop");
    for (label, history) in [("without history", None), ("with history", Some(session.history.data()))] {
        let path: PathBuf = dir.join(format!("{}.shaderpaint", label.replace(' ', "_")));
        let started = std::time::Instant::now();
        project::save(&path, &session.stack.snapshot(), &DocumentState::default(), history.as_ref()).expect("save");
        let elapsed = started.elapsed();
        let size: u64 = std::fs::metadata(&path).expect("size").len();
        let started = std::time::Instant::now();
        project::load(&path).expect("load");
        eprintln!(
            "{label}: {:.1} MB, saved in {:.2} s, loaded in {:.2} s",
            size as f64 / 1e6,
            elapsed.as_secs_f64(),
            started.elapsed().as_secs_f64()
        );
    }
    let started = std::time::Instant::now();
    let snapshot = (session.stack.snapshot(), session.history.data());
    eprintln!(
        "{} steps, {:.1} MB of history in memory; snapshot for autosave in {:.3} ms",
        session.history.steps().0.len(),
        session.history.bytes() as f64 / 1e6,
        started.elapsed().as_secs_f64() * 1e3
    );
    drop(snapshot);
}

#[test]
fn an_image_shared_by_a_mask_and_the_selection_is_written_once() {
    let dir: PathBuf = folder("shared");
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let mut stack: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    stack.add_pixel_layer(&gpu, "base", &image(WIDTH, HEIGHT, 1)).expect("base");
    let shader: u64 = stack.add_effect_layer("tint", effect::presets::adjustment(), false);
    let selection: MaskImage = mask::rasterize(&Shape::Ellipse([20.0, 20.0, 200.0, 120.0]), WIDTH, HEIGHT);
    stack.selection = shaderpaint_core::layers::MaskSlot::new(&gpu, Arc::new(selection)).expect("selection");
    stack.selection_active = true;
    // A new shader layer limited to the selection: its mask is the selection's image
    stack.set_mask(&gpu, shader, Some(stack.selection.image.clone())).expect("mask");
    stack.compile_now(&gpu).expect("compile");
    let before: LinearImage = stack.render_image(&gpu).expect("render");
    let path: PathBuf = dir.join("shared.shaderpaint");
    project::save(&path, &stack.snapshot(), &DocumentState::default(), None).expect("save");
    let masks: Vec<String> =
        zip_entries(&path).into_iter().filter(|name| name.starts_with("masks/") || name == "selection.exr").collect();
    assert_eq!(masks.len(), 1, "{masks:?}");

    let loaded: Project = project::load(&path).expect("load");
    let mask: &Arc<MaskImage> = &loaded.stack.layers[1].mask.as_ref().expect("mask").0;
    assert!(Arc::ptr_eq(mask, &loaded.stack.selection), "still one image");
    assert!(loaded.stack.selection_active);
    let mut reopened: LayerStack = LayerStack::from_cpu(&gpu, loaded.stack).expect("rebuild");
    reopened.compile_now(&gpu).expect("compile");
    assert!(same(&reopened.render_image(&gpu).expect("render"), &before));
    gpu.wait_idle().expect("idle");
}
