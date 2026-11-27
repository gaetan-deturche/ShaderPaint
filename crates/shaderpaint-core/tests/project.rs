//! Project files on WARP: a document with every layer kind, masks, a multi-pass effect with image parameters, odd
//! blend modes, a hidden brush-effect layer, a disabled effect and HDR values round-trips bit-identically (pixels
//! and JSON model); corrupt, foreign and newer files fail cleanly; an interrupted save keeps the previous file;
//! autosave recovery files are found, restored, and skipped when stale or still in use.

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use half::f16;
use shaderpaint_core::effect::{self, Effect, Param, ParamType, Pass, PassSize};
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage};
use shaderpaint_core::layers::{BlendMode, CpuStack, FileImage, ImageSource, LayerStack};
use shaderpaint_core::mask::{self, MaskImage, Shape};
use shaderpaint_core::project::{self, Autosaver, DocumentState, Project, ProjectJson, RecoveryInfo};

const WIDTH: u32 = 70;
const HEIGHT: u32 = 50;

/// A fresh folder for one test.
fn folder(name: &str) -> PathBuf {
    let path: PathBuf =
        std::env::temp_dir().join(format!("shaderpaint-project-tests-{}", std::process::id())).join(name);
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("test folder");
    path
}

/// HDR and negative values, translucent alpha.
fn image(seed: u32) -> LinearImage {
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let value = |channel: u32| -> f32 { ((x * 3 + y * 7 + channel * 11 + seed) % 31) as f32 / 6.0 - 0.5 };
            pixels.extend([value(0), value(1), value(2), 0.25 + (y % 4) as f32 * 0.25].map(f16::from_f32));
        }
    }
    LinearImage { width: WIDTH, height: HEIGHT, pixels }
}

fn same(a: &LinearImage, b: &LinearImage) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.pixels.iter().zip(&b.pixels).all(|(x, y)| x.to_bits() == y.to_bits())
}

struct Built {
    stack: LayerStack,
    document: DocumentState,
}

fn build(gpu: &Gpu, dir: &Path) -> Built {
    let detail_path: PathBuf = dir.join("detail.exr");
    image_io::save(&image(9), &detail_path, ExportFormat::ExrHalf).expect("detail file");
    let mut stack: LayerStack = LayerStack::new(gpu, WIDTH, HEIGHT).expect("stack");
    let base: u64 = stack.add_pixel_layer(gpu, "base", &image(1)).expect("base");
    let top: u64 = stack.add_pixel_layer(gpu, "top", &image(2)).expect("top");
    {
        let layer = stack.layer_mut(top).expect("top");
        layer.blend = BlendMode::Difference;
        layer.opacity = 0.6;
    }
    let ellipse: MaskImage =
        mask::feather(&mask::rasterize(&Shape::Ellipse([5.0, 4.0, 50.0, 30.0]), WIDTH, HEIGHT), 3.0);
    stack.set_mask(gpu, top, Some(Arc::new(ellipse))).expect("mask");

    // Two passes (a half-size one), an image parameter bound to a layer and one to a file, non-default values
    let mut multi: Effect = Effect {
        name: "multi".into(),
        params: vec![
            Param::new("Gain", ParamType::Float),
            Param::new("Under", ParamType::Image),
            Param::new("Detail", ParamType::Image),
            Param::new("Steps", ParamType::Int),
        ],
        common: "float4 Scale(float4 value, float gain) { return value * gain; }".into(),
        passes: vec![
            Pass::new("Half", "return Input.Load(pixel * 2) * 0.5 + Detail.Load(pixel * 2) * 0.25;"),
            Pass::new(
                "Output",
                "return Scale(lerp(Input.Load(pixel), Half.Sample(uv), 0.5) + Under.Load(pixel) * 0.1, Gain) + Steps * 0.01;",
            ),
        ],
    };
    multi.params[0].max = 8.0;
    multi.params[3].max = 10.0;
    multi.passes[0].size = PassSize::Canvas(0.5);
    let multi_id: u64 = stack.add_effect_layer("multi", multi, false);
    {
        let layer = stack.layer_mut(multi_id).expect("multi");
        layer.blend = BlendMode::Overlay;
        let effect_layer = layer.effect_mut().expect("effect");
        effect_layer.values[0] = [2.5, 0.0, 0.0, 0.0];
        effect_layer.values[3] = [3.0, 0.0, 0.0, 0.0];
        effect_layer.images[1] = ImageSource::Layer(base);
        effect_layer.images[2] = ImageSource::File(FileImage::read(&detail_path).expect("embed"));
    }
    let shader_mask: MaskImage = mask::rasterize(&Shape::Rectangle([10.0, 5.0, 40.0, 35.0]), WIDTH, HEIGHT);
    stack.set_mask(gpu, multi_id, Some(Arc::new(shader_mask))).expect("shader mask");
    stack.layer_mut(multi_id).expect("multi").mask.as_mut().expect("mask").enabled = true;

    let generator: u64 = stack.add_effect_layer("gradient", effect::presets::generator(), true);
    {
        let layer = stack.layer_mut(generator).expect("generator");
        layer.blend = BlendMode::Subtract;
        layer.opacity = 0.3;
        let effect_layer = layer.effect_mut().expect("effect");
        effect_layer.values[1] = [3.0, 1.5, -0.5, 0.0];
    }
    // A hidden brush-effect layer and an effect disabled after a GPU hang
    let brush: u64 = stack.add_effect_layer("Brush effect", effect::presets::adjustment(), false);
    stack.layer_mut(brush).expect("brush").visible = false;
    let hung: u64 = stack.add_effect_layer("hung", effect::presets::blur(), false);
    stack.disable_after_hang(hung, "GPU hang in pass 'Output' (test)".into());
    // A disabled mask
    let disabled_mask: MaskImage = mask::rasterize(&Shape::Rectangle([0.0, 0.0, 20.0, 20.0]), WIDTH, HEIGHT);
    stack.set_mask(gpu, generator, Some(Arc::new(disabled_mask))).expect("mask");
    stack.layer_mut(generator).expect("generator").mask.as_mut().expect("mask").enabled = false;

    let selection: MaskImage =
        mask::rasterize(&Shape::Polygon(vec![[3.0, 3.0], [60.0, 10.0], [30.0, 45.0]]), WIDTH, HEIGHT);
    stack.selection = shaderpaint_core::layers::MaskSlot::new(gpu, Arc::new(selection)).expect("selection");
    stack.selection_active = true;
    stack.compile_now(gpu).expect("compile");
    Built { stack, document: DocumentState { selected_layer: Some(multi_id), edit_mask: true } }
}

fn reopen(gpu: &Gpu, path: &Path) -> (LayerStack, Project) {
    let project: Project = project::load(path).expect("load");
    let mut stack: LayerStack = LayerStack::from_cpu(gpu, project.stack.clone()).expect("rebuild");
    stack.compile_now(gpu).expect("compile");
    (stack, project)
}

#[test]
fn a_document_round_trips_bit_identically() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let dir: PathBuf = folder("round_trip");
    let mut built: Built = build(&gpu, &dir);
    let before: LinearImage = built.stack.render_image(&gpu).expect("render");
    let saved: CpuStack = built.stack.snapshot();
    let path: PathBuf = dir.join("document.shaderpaint");
    project::save(&path, &saved, &built.document, None).expect("save");

    let (mut stack, project): (LayerStack, Project) = reopen(&gpu, &path);
    // `describe` is the document part; `write` adds the embedded files (and the history, none here)
    let mut model: ProjectJson = project.json.clone();
    assert_eq!(model.files.len(), 1, "the image input, embedded");
    model.files.clear();
    assert_eq!(model, project::describe(&saved, &built.document, None), "the JSON model");
    assert_eq!(project::describe(&project.stack, &project.document, None), model, "loads into the same model");
    assert_eq!(project.document, built.document);
    assert_eq!(project.json.version, project::FORMAT_VERSION);
    for (original, loaded) in saved.layers.iter().zip(&project.stack.layers) {
        match (&original.mask, &loaded.mask) {
            (Some((a, a_enabled)), Some((b, b_enabled))) => {
                assert!(a == b && a_enabled == b_enabled, "{} mask", original.name)
            }
            (None, None) => {}
            _ => panic!("{} mask presence", original.name),
        }
    }
    assert_eq!(*project.stack.selection, *saved.selection, "the selection");
    assert!(project.stack.selection_active);
    let after: LinearImage = stack.render_image(&gpu).expect("render");
    assert!(same(&before, &after), "re-rendered bit-identically");
    assert!(before.pixels.iter().any(|value| value.to_f32() > 1.0), "HDR values beyond 1 survive");
    assert!(before.pixels.iter().any(|value| value.to_f32() < 0.0));
    let hung = stack.layers.iter().find(|layer| layer.name == "hung").and_then(|layer| layer.effect()).expect("hung");
    assert!(hung.hang.is_some(), "still disabled");

    // Saving the loaded document again gives the same file contents
    let again: PathBuf = dir.join("again.shaderpaint");
    project::save(&again, &stack.snapshot(), &project.document, None).expect("save again");
    assert_eq!(project::load(&again).expect("load").json, project.json);
    gpu.wait_idle().expect("idle");
}

fn error_text(bytes: Vec<u8>) -> String {
    match project::read(Cursor::new(bytes)) {
        Ok(_) => panic!("read a broken file"),
        Err(error) => format!("{error:#}"),
    }
}

/// A zip with the given entries.
fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).expect("entry");
        zip.write_all(bytes).expect("write");
    }
    zip.finish().expect("finish").into_inner()
}

#[test]
fn broken_foreign_and_newer_files_fail_cleanly() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let dir: PathBuf = folder("broken");
    let built: Built = build(&gpu, &dir);
    let mut good: Vec<u8> = Vec::new();
    project::write(&built.stack.snapshot(), &built.document, None, None, Cursor::new(&mut good)).expect("write");
    assert!(project::read(Cursor::new(good.clone())).is_ok());

    assert!(error_text(b"definitely not a zip".to_vec()).contains("not a zip"));
    assert!(error_text(good[..good.len() / 2].to_vec()).contains("not a ShaderPaint project"), "truncated");
    assert!(error_text(zip_of(&[("readme.txt", b"hello")])).contains("not a ShaderPaint project"));
    assert!(error_text(zip_of(&[("project.json", b"{ nope")])).contains("not valid JSON"));
    assert!(error_text(zip_of(&[("project.json", br#"{"format": "other", "version": 1}"#)])).contains("format id"));

    // The same project marked as a newer format version
    let json: ProjectJson = project::describe(&built.stack.snapshot(), &built.document, None);
    let mut newer: serde_json::Value = serde_json::to_value(&json).expect("json");
    newer["version"] = serde_json::json!(project::FORMAT_VERSION + 1);
    newer["something_new"] = serde_json::json!(true);
    let text: String = newer.to_string();
    let message: String = error_text(zip_of(&[("project.json", text.as_bytes())]));
    assert!(message.contains("newer ShaderPaint") && message.contains("update ShaderPaint"), "{message}");

    // A layer whose EXR is missing, and one of the wrong size
    let mut missing: serde_json::Value = serde_json::to_value(&json).expect("json");
    missing["selection"] = serde_json::Value::Null;
    let message: String = error_text(zip_of(&[("project.json", missing.to_string().as_bytes())]));
    assert!(message.contains("has no layers/"), "{message}");
    let mut small: Vec<u8> = Vec::new();
    let tiny: LinearImage = LinearImage { width: 3, height: 2, pixels: vec![f16::ONE; 24] };
    let mut tiny_stack: LayerStack = LayerStack::new(&gpu, 3, 2).expect("stack");
    tiny_stack.add_pixel_layer(&gpu, "tiny", &tiny).expect("tiny");
    project::write(&tiny_stack.snapshot(), &DocumentState::default(), None, None, Cursor::new(&mut small))
        .expect("write");
    let mut archive = zip::ZipArchive::new(Cursor::new(small)).expect("zip");
    let mut exr: Vec<u8> = Vec::new();
    std::io::Read::read_to_end(&mut archive.by_name("layers/1.exr").expect("exr"), &mut exr).expect("read");
    let mut resized: serde_json::Value =
        serde_json::to_value(project::describe(&tiny_stack.snapshot(), &DocumentState::default(), None)).expect("json");
    resized["width"] = serde_json::json!(4);
    let message: String =
        error_text(zip_of(&[("project.json", resized.to_string().as_bytes()), ("layers/1.exr", &exr)]));
    assert!(message.contains("not the canvas size"), "{message}");
    gpu.wait_idle().expect("idle");
}

#[test]
fn an_interrupted_save_keeps_the_previous_file() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let dir: PathBuf = folder("atomic");
    let built: Built = build(&gpu, &dir);
    let path: PathBuf = dir.join("document.shaderpaint");
    project::save(&path, &built.stack.snapshot(), &built.document, None).expect("save");
    let previous: Vec<u8> = std::fs::read(&path).expect("read");

    // The writer fails halfway (a full disk, a crash): the old file stays, the temp file goes
    let failed = project::write_atomically(&path, |writer| {
        writer.write_all(&previous[..previous.len() / 3])?;
        anyhow::bail!("simulated failure mid-write")
    });
    assert!(failed.is_err());
    assert_eq!(std::fs::read(&path).expect("read"), previous, "the previous file is untouched");
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .expect("dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    // A crash leaves a temp file behind: it changes nothing
    std::fs::write(dir.join("document.shaderpaint.12345.tmp"), &previous[..100]).expect("stray temp");
    assert!(project::load(&path).is_ok());
    gpu.wait_idle().expect("idle");
}

fn finished_pid() -> u32 {
    let mut child = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().expect("cmd");
    let pid: u32 = child.id();
    child.wait().expect("wait");
    pid
}

#[test]
fn autosaves_are_offered_and_restore_the_document() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let dir: PathBuf = folder("autosave");
    let recovery_dir: PathBuf = dir.join("Recovery");
    let mut built: Built = build(&gpu, &dir);
    let expected: LinearImage = built.stack.render_image(&gpu).expect("render");
    let dead: u32 = finished_pid();
    let info = |document: Option<PathBuf>, pid: u32| RecoveryInfo {
        document,
        name: "doc".into(),
        pid,
        saved_at: project::now_seconds(),
    };

    let mut autosaver: Autosaver = Autosaver::new();
    // Older snapshots first: only the newest matters
    let path: PathBuf = recovery_dir.join("untitled-1.shaderpaint-recovery");
    let mut older: LayerStack = LayerStack::new(&gpu, WIDTH, HEIGHT).expect("stack");
    older.add_pixel_layer(&gpu, "old", &image(5)).expect("old");
    autosaver.save(path.clone(), older.snapshot(), DocumentState::default(), None, info(None, dead));
    autosaver.save(path.clone(), built.stack.snapshot(), built.document.clone(), None, info(None, dead));
    // One for this running process (not offered), one older than its saved document (stale: deleted)
    let mine: PathBuf = recovery_dir.join("mine.shaderpaint-recovery");
    autosaver.save(
        mine.clone(),
        built.stack.snapshot(),
        DocumentState::default(),
        None,
        info(None, std::process::id()),
    );
    let saved_document: PathBuf = dir.join("saved.shaderpaint");
    let stale: PathBuf = recovery_dir.join("stale.shaderpaint-recovery");
    autosaver.save(
        stale.clone(),
        built.stack.snapshot(),
        DocumentState::default(),
        None,
        info(Some(saved_document.clone()), dead),
    );
    autosaver.finish();
    while let Ok((file, outcome)) = autosaver.done.try_recv() {
        outcome.unwrap_or_else(|error| panic!("{}: {error}", file.display()));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    project::save(&saved_document, &built.stack.snapshot(), &built.document, None).expect("the document saved later");

    let found = project::find_recoveries(&recovery_dir);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].path, path);
    assert_eq!(found[0].info.pid, dead);
    assert!(!stale.exists(), "a recovery older than its document is deleted");
    assert!(mine.exists(), "a running instance's file is left alone");

    let (mut restored, project): (LayerStack, Project) = reopen(&gpu, &found[0].path);
    assert_eq!(project.json.recovery_of.as_ref().map(|info| info.pid), Some(dead));
    assert_eq!(project.document, built.document);
    assert!(same(&restored.render_image(&gpu).expect("render"), &expected), "the newest snapshot, bit-identical");

    // Deletes run in order with the saves
    let mut autosaver: Autosaver = Autosaver::new();
    autosaver.save(path.clone(), built.stack.snapshot(), DocumentState::default(), None, info(None, dead));
    autosaver.delete(path.clone());
    autosaver.finish();
    assert!(!path.exists());
    gpu.wait_idle().expect("idle");
}
