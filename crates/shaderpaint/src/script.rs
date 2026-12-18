//! `--script <file>`: drives the app for automated GUI tests. Input goes through egui as events (the same path as
//! real input from egui-winit), one step per frame, and the log (`<file>.log`) records the editor state.
//!
//! Commands, one per line (`#` starts a comment); pointer coordinates are in points from the canvas's top-left:
//! `open <path>`, `export <png8|png16|exr-half|exr-float|dds8|dds-half|dds-float> <path>`, `move <x> <y>`, `wheel <x> <y> <notches>`,
//! `drag <primary|middle> <x0> <y0> <x1> <y1>`, `key [ctrl+]<key>`, `exposure <ev>`, `wait <frames>`, `state`,
//! `capture <png path>` (the back buffer), `quit`, `click <x> <y>` (press, release next frame), `open-recent <n>`,
//! `recent [names…]` (logs File → Open Recent; with names, they must be its file names in order), `clear-recent`, `channels <all|none|any of rgba>` (the view's channel filter),
//! `expect-pixel <image x> <image y> <r> <g> <b> [tolerance]` (the back buffer's 8-bit sRGB colour at that image
//! pixel's centre, as drawn this frame; a mismatch is an error line).
//! Layers and effects (acting on the selected layer): `new <w> <h>`, `add-layer <shader|generator|blur>`,
//! `select <layer name>`, `layer <visible|opacity|blend> <value>`, `param <name> <values…>`,
//! `add-param <name> <float|float2|float3|float4|int|bool|Image>`, `code <tab> <text>` (`\n` = new line),
//! `wait-compile`, `layers [kinds…]` (logs the stack; with kinds, top first, they must match). Code editor: `cursor <line> <column>` (focuses the open tab's
//! editor there), `type <text>` (text input), keys with `key`, `completions` (logs the popup's items).
//! History and canvas: `undo`, `redo`, `history` (logs the steps), `click-history <row>` (0 = Start),
//! `crop <x> <y> <w> <h>`, `crop-tool` (then `drag primary …` on the canvas and `key Enter`),
//! `rotate <cw|ccw|180|degrees>`, `flip <h|v>`, `resize <w> <h> [nearest|bilinear|bicubic|lanczos]`,
//! `canvas-size <w> <h> [anchor]`.
//! Selections and masks: `tool <hand|rectangle|ellipse|lasso|polygon|crop>`, `modifiers <none|shift|alt|shift+alt>`,
//! `select-rect|select-ellipse <x> <y> <w> <h> [replace|add|subtract|intersect] [feather]`,
//! `select-lasso <x y …>`, `select-all`, `deselect`, `invert-selection`, `fill <r> <g> <b> <a>`, `clear`, `copy`,
//! `paste`, `crop-to-selection`, `mask <reveal|hide|selection|toggle|invert|delete|apply>`, `mask-view <on|off>`,
//! `edit-mask <on|off>`.
//! Brushes: `tool <brush|eraser|shader-brush>`, `brush <size|hardness|opacity|flow|spacing> <value>`,
//! `brush color <r> <g> <b>` (linear), `brush <pressure-size|pressure-opacity> <on|off>`,
//! `brush effect <layer name>` (the shader brush's layer), `pen-eraser <on|off>`, and
//! `pen <x0> <y0> <x1> <y1> <pressure0> <pressure1> [frames]`: a pen stroke as egui-winit sends one (Touch events
//! with the force, then the pointer events it emulates), pressure interpolated along the line.
//! GPU faults: `lose-device [layer name]` (removes the device after this frame's submissions, as a hang would,
//! or once the named layer's effect runs on the GPU: the app recovers), `reenable <layer name>` (an effect disabled after a hang).
//! Image inputs: `image-input <param> <path>` (the selected layer's image parameter reads the file, embedded).
//! Project files: `save`, `save-as <path>`, `close`, `answer <save|discard|cancel>` (the unsaved-changes question),
//! `recovery <restore|discard>` (the first recovered file offered), `wait-autosave` (until the current state is
//! autosaved), `document` (logs the title, dirty flag, path and recovery offers), `crash` (exits at once, no
//! cleanup: the recovery file stays).
//! Updates (debug builds read `SHADERPAINT_UPDATE_MANIFEST` / `SHADERPAINT_UPDATE_PUBKEY` and never run the
//! installer): `check-updates`, `wait-update <offered|ready|failed>` (until the offer reaches that state, logged),
//! `update <download|install|later>` (the offer window's buttons), `wait-checks <n>` (until n update checks
//! answered).
//! Condition waits (each fails the script after `WAIT_LIMIT`): `settle` (at least one frame, then until nothing is
//! queued, compiling, compositing, painting, fitting or waiting to lose the device: what most `wait <frames>` were
//! for), `wait-assist` (at least one frame, then until IntelliSense answered and a completion list or signature is
//! shown), `wait-compile`, `wait-autosave`, `wait-update`, `wait-checks`. Keep `wait <frames>` for what nothing
//! observable marks (an egui window's first-frame sizing before a capture, a focus request).

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::canvas;
use crate::new_ui::NewStart;
use anyhow::{Context, Result, anyhow, bail};
use egui::{Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, TouchPhase, Vec2};
use shaderpaint_core::canvas_ops::{Anchor, CanvasOp, Filter};
use shaderpaint_core::effect::{Param, ParamType};
use shaderpaint_core::image_io::ExportFormat;
use shaderpaint_core::layers::{BlendMode, Layer, LayerContent};

use crate::editor::{Action, Editor, UpdateProgress};
use crate::image_ops_ui::CropTool;
use crate::layers_ui::NewLayer;
use crate::selection_ui::{MaskCommand, Tool};
use shaderpaint_core::mask::{SelectionMode, Shape};

#[derive(Clone, Debug)]
enum Step {
    /// Pointer events in canvas points, sent in one frame.
    Pointer(Vec<PointerStep>),
    Key(Key, Modifiers),
    Action(Action),
    Exposure(f32),
    Channels(u32),
    /// File → Open Recent's entry n (1 = newest), as clicking it does.
    OpenRecent(usize),
    /// Logs the recent files list; with names, fails unless they are its file names in order.
    Recent(Vec<String>),
    /// Opens File → New…'s dialog.
    NewDialog,
    ClearRecent,
    ExpectPixel(Probe),
    Wait(u32),
    /// At least one frame, then until the editor is idle (deadline set on the first frame).
    Settle(Option<Instant>),
    /// At least one frame, then until IntelliSense answered.
    WaitAssist(Option<Instant>),
    /// Until this many update checks answered.
    WaitChecks(u32, Option<Instant>),
    State,
    /// Logs the tool strip's and options bar's layout; the selected tool's highlight, as drawn this frame, off
    /// centre between the strip's visible edges by more than 1 px fails (so do rect overlaps).
    CheckLayout,
    Capture(PathBuf),
    Quit,
    /// A document edit made directly on the editor state.
    Edit(Edit),
    /// Repeats until no effect waits for a compile (at most `frames` more frames).
    WaitCompile(Option<Instant>),
    /// Logs the stack; with kinds (top first), fails unless they are its layers' kinds.
    Layers(Vec<String>),
    Text(String),
    Cursor(u32, u32),
    /// Logs the completion popup's visible items.
    Completions,
    Undo,
    Redo,
    /// Logs the history.
    History,
    /// Clicks the History panel's row (0 = Start).
    ClickHistory(usize),
    /// Releases the button a scripted click pressed.
    Release,
    Canvas(CanvasOp),
    CropTool,
    /// Modifiers held from now on (scripted drags with Shift / Alt).
    Modifiers(Modifiers),
    Tool(Tool),
    MaskView(bool),
    EditMask(bool),
    Brush(String, Vec<String>),
    PenEraser(bool),
    /// While the named layer's effect runs (else at once).
    LoseDevice(Option<String>),
    Answer(String),
    Recovery(bool),
    /// Waits (at most this many frames) until the document's current state is autosaved.
    WaitAutosave(Option<Instant>),
    Document,
    Crash,
    /// Waits (at most this many frames) until the update offer reaches a state.
    WaitUpdate(String, Option<Instant>),
    Update(String),
}

#[derive(Clone, Debug)]
enum Edit {
    AddLayer(NewLayer),
    Select(String),
    LayerProperty(String, String),
    Param(String, Vec<f32>),
    AddParam(String, ParamType),
    Code(String, String),
    Reenable(String),
    /// The selected layer's image parameter reads a file.
    ImageInput(String, PathBuf),
}

#[derive(Clone, Copy, Debug)]
enum PointerStep {
    Move(Pos2),
    Wheel(f32),
    Button(PointerButton, bool),
    /// A pen sample: Touch (with its force) then the pointer event egui-winit emulates for it.
    Pen(Pos2, TouchPhase, f32),
}

pub struct Script {
    steps: VecDeque<Step>,
    log: File,
    pointer: Pos2,
    modifiers: Modifiers,
    pub failed: bool,
}

/// What the app should do at the end of this frame.
#[derive(Default)]
pub struct FrameRequests {
    pub capture: Option<PathBuf>,
    pub probe: Option<Probe>,
    /// `check-layout`: measure the tool strip in this frame's pixels.
    pub strip_pixels: bool,
    pub quit: bool,
}

/// `expect-pixel`: what the canvas must show at an image pixel.
#[derive(Clone, Copy, Debug)]
pub struct Probe {
    pub image: Pos2,
    pub rgb: [u8; 3],
    pub tolerance: u8,
}

/// How long a condition wait may take before it fails the script.
const WAIT_LIMIT: Duration = Duration::from_secs(120);

/// Starts the wait's clock on its first frame; true once it has run out.
fn expired(deadline: &mut Option<Instant>) -> bool {
    let limit: Instant = *deadline.get_or_insert_with(|| Instant::now() + WAIT_LIMIT);
    Instant::now() >= limit
}

/// What still keeps the editor busy, None once it is idle.
fn busy_with(editor: &Editor) -> Option<&'static str> {
    if !editor.actions.is_empty() {
        return Some("queued actions");
    }
    if editor.simulate_loss.is_some() {
        return Some("a device loss waiting for its layer");
    }
    if editor.fit_pending {
        return Some("fitting the view");
    }
    if editor.busy {
        return Some("compiles or composite tiles");
    }
    match &editor.document {
        Some(document) if document.stroke.is_some() => Some("a brush stroke"),
        Some(document) if document.stack.compiles_pending() => Some("compiles"),
        _ => None,
    }
}

fn number(words: &[&str], index: usize) -> Result<f32> {
    let word: &str = words.get(index).ok_or_else(|| anyhow!("missing argument {index}"))?;
    word.parse::<f32>().with_context(|| format!("bad number {word}"))
}

fn point(words: &[&str], index: usize) -> Result<Pos2> {
    Ok(Pos2::new(number(words, index)?, number(words, index + 1)?))
}

fn rest(line: &str, command: &str) -> PathBuf {
    PathBuf::from(line[command.len()..].trim())
}

fn parse_key(text: &str) -> Result<(Key, Modifiers)> {
    let (modifiers, name): (Modifiers, &str) = match text.strip_prefix("ctrl+") {
        Some(name) => (Modifiers::COMMAND, name),
        None => (Modifiers::NONE, text),
    };
    let key: Key = Key::from_name(name).ok_or_else(|| anyhow!("unknown key {name}"))?;
    Ok((key, modifiers))
}

/// `\n` → new line, `\t` → tab, `\s` → space, `\h` → '#' (a script line's `#` starts a comment).
fn unescape(text: &str) -> String {
    text.replace("\\n", "\n").replace("\\t", "\t").replace("\\s", " ").replace("\\h", "#")
}

fn selection_mode(word: Option<&str>) -> Result<SelectionMode> {
    Ok(match word.unwrap_or("replace") {
        "replace" => SelectionMode::Replace,
        "add" => SelectionMode::Add,
        "subtract" => SelectionMode::Subtract,
        "intersect" => SelectionMode::Intersect,
        other => bail!("unknown selection mode {other}"),
    })
}

fn brush_setting(editor: &mut Editor, setting: &str, values: &[String]) -> Result<()> {
    let value = |index: usize| -> Result<f32> {
        let word: &String = values.get(index).ok_or_else(|| anyhow!("missing value"))?;
        word.parse::<f32>().with_context(|| format!("bad number {word}"))
    };
    let settings = &mut editor.brush.settings;
    match setting {
        "size" => settings.size = value(0)?,
        "hardness" => settings.hardness = value(0)?,
        "opacity" => settings.opacity = value(0)?,
        "flow" => settings.flow = value(0)?,
        "spacing" => settings.spacing = value(0)?,
        "color" => settings.color = [value(0)?, value(1)?, value(2)?],
        "pressure-size" => settings.pressure_size = values.first().is_some_and(|word| word == "on"),
        "pressure-opacity" => settings.pressure_opacity = values.first().is_some_and(|word| word == "on"),
        "effect" => {
            let name: String = values.join(" ");
            let document = editor.document.as_ref().ok_or_else(|| anyhow!("no document"))?;
            let layer: &Layer = document
                .stack
                .layers
                .iter()
                .find(|layer: &&Layer| layer.name == name)
                .ok_or_else(|| anyhow!("no layer {name}"))?;
            editor.brush.effect_layer = Some(layer.id);
        }
        other => bail!("unknown brush setting {other}"),
    }
    Ok(())
}

fn parse(line: &str) -> Result<Vec<Step>> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let Some(command) = words.first() else {
        return Ok(Vec::new());
    };
    let steps: Vec<Step> = match *command {
        "open" => vec![Step::Action(Action::Open(Some(rest(line, "open"))))],
        "export" => {
            let format: ExportFormat = match words.get(1).copied() {
                Some("png8") => ExportFormat::Png8,
                Some("png16") => ExportFormat::Png16,
                Some("exr-half") => ExportFormat::ExrHalf,
                Some("exr-float") => ExportFormat::ExrFloat,
                Some("dds8") => ExportFormat::DdsRgba8Srgb,
                Some("dds-half") => ExportFormat::DdsHalf,
                Some("dds-float") => ExportFormat::DdsFloat,
                other => bail!("unknown export format {other:?}"),
            };
            let path: PathBuf = PathBuf::from(line.splitn(3, char::is_whitespace).nth(2).unwrap_or("").trim());
            vec![Step::Action(Action::Export(format, Some(path)))]
        }
        "move" => vec![Step::Pointer(vec![PointerStep::Move(point(&words, 1)?)])],
        "wheel" => {
            vec![Step::Pointer(vec![PointerStep::Move(point(&words, 1)?), PointerStep::Wheel(number(&words, 3)?)])]
        }
        "click" => {
            // Press, then release on the next frame: what egui takes as a click (menus, buttons)
            let at: Pos2 = point(&words, 1)?;
            vec![
                Step::Pointer(vec![PointerStep::Move(at), PointerStep::Button(PointerButton::Primary, true)]),
                Step::Pointer(vec![PointerStep::Button(PointerButton::Primary, false)]),
            ]
        }
        "open-recent" => vec![Step::OpenRecent(number(&words, 1)? as usize)],
        "recent" => vec![Step::Recent(words[1..].iter().map(|word: &&str| word.to_string()).collect())],
        "clear-recent" => vec![Step::ClearRecent],
        "drag" => {
            let button: PointerButton = match words.get(1).copied() {
                Some("primary") => PointerButton::Primary,
                Some("middle") => PointerButton::Middle,
                other => bail!("unknown button {other:?}"),
            };
            let start: Pos2 = point(&words, 2)?;
            let end: Pos2 = point(&words, 4)?;
            let mut steps: Vec<Step> =
                vec![Step::Pointer(vec![PointerStep::Move(start), PointerStep::Button(button, true)])];
            for fraction in [0.25, 0.5, 0.75, 1.0] {
                steps.push(Step::Pointer(vec![PointerStep::Move(start.lerp(end, fraction))]));
            }
            steps.push(Step::Pointer(vec![PointerStep::Button(button, false)]));
            steps
        }
        "pen" => {
            let start: Pos2 = point(&words, 1)?;
            let end: Pos2 = point(&words, 3)?;
            let (from, to): (f32, f32) = (number(&words, 5)?, number(&words, 6)?);
            let frames: u32 = if words.len() > 7 { number(&words, 7)? as u32 } else { 8 };
            let mut steps: Vec<Step> = vec![Step::Pointer(vec![PointerStep::Pen(start, TouchPhase::Start, from)])];
            for frame in 1..=frames {
                let fraction: f32 = frame as f32 / frames as f32;
                let force: f32 = from + (to - from) * fraction;
                steps.push(Step::Pointer(vec![PointerStep::Pen(start.lerp(end, fraction), TouchPhase::Move, force)]));
            }
            steps.push(Step::Pointer(vec![PointerStep::Pen(end, TouchPhase::End, to)]));
            steps
        }
        "brush" => {
            let setting: &str = words.get(1).copied().unwrap_or("");
            vec![Step::Brush(
                setting.to_string(),
                words[2.min(words.len())..].iter().map(|word| word.to_string()).collect(),
            )]
        }
        "pen-eraser" => vec![Step::PenEraser(words.get(1) == Some(&"on"))],
        "lose-device" => {
            let name: String = rest(line, "lose-device").to_string_lossy().into_owned();
            vec![Step::LoseDevice((!name.is_empty()).then_some(name))]
        }
        "save" => vec![Step::Action(Action::Save)],
        "save-as" => vec![Step::Action(Action::SaveAs(Some(rest(line, "save-as"))))],
        "close" => vec![Step::Action(Action::Close)],
        "answer" => vec![Step::Answer(words.get(1).copied().unwrap_or("").to_string())],
        "recovery" => vec![Step::Recovery(words.get(1) == Some(&"restore"))],
        "wait-autosave" => vec![Step::WaitAutosave(None)],
        "document" => vec![Step::Document],
        "crash" => vec![Step::Crash],
        "check-updates" => vec![Step::Action(Action::CheckForUpdates)],
        "wait-update" => vec![Step::WaitUpdate(words.get(1).copied().unwrap_or("").to_string(), None)],
        "wait-checks" => vec![Step::WaitChecks(number(&words, 1)? as u32, None)],
        "update" => vec![Step::Update(words.get(1).copied().unwrap_or("").to_string())],
        "reenable" => vec![Step::Edit(Edit::Reenable(rest(line, "reenable").to_string_lossy().into_owned()))],
        "image-input" => {
            let name: String = words.get(1).ok_or_else(|| anyhow!("image-input <param> <path>"))?.to_string();
            let path: PathBuf = PathBuf::from(line.splitn(3, char::is_whitespace).nth(2).unwrap_or("").trim());
            vec![Step::Edit(Edit::ImageInput(name, path))]
        }
        "key" => {
            let (key, modifiers): (Key, Modifiers) = parse_key(words.get(1).ok_or_else(|| anyhow!("key what?"))?)?;
            vec![Step::Key(key, modifiers)]
        }
        "exposure" => vec![Step::Exposure(number(&words, 1)?)],
        "channels" => {
            let spec: &str = words.get(1).copied().unwrap_or("");
            let mut bits: u32 = 0;
            match spec {
                "all" => bits = canvas::ALL_CHANNELS,
                "none" => {}
                _ => {
                    for letter in spec.chars() {
                        bits |= match letter {
                            'r' => 1,
                            'g' => 2,
                            'b' => 4,
                            'a' => 8,
                            _ => bail!("channels <all|none|any of rgba>, not {spec:?}"),
                        };
                    }
                }
            }
            vec![Step::Channels(bits)]
        }
        "expect-pixel" => {
            let image: Pos2 = point(&words, 1)?;
            let rgb: [u8; 3] = [number(&words, 3)? as u8, number(&words, 4)? as u8, number(&words, 5)? as u8];
            let tolerance: u8 = if words.len() > 6 { number(&words, 6)? as u8 } else { 2 };
            vec![Step::ExpectPixel(Probe { image, rgb, tolerance })]
        }
        "wait" => vec![Step::Wait(number(&words, 1)? as u32)],
        "state" => vec![Step::State],
        "check-layout" => vec![Step::CheckLayout],
        "capture" => vec![Step::Capture(rest(line, "capture"))],
        "quit" => vec![Step::Quit],
        "new" => {
            // Without a start word: no layer, as before File → New… had one
            let start: NewStart = match words.get(3) {
                Some(word) => NewStart::parse(word).ok_or_else(|| anyhow!("new <w> <h> [generator|pixel|empty]"))?,
                None => NewStart::Empty,
            };
            vec![Step::Action(Action::New(number(&words, 1)? as u32, number(&words, 2)? as u32, start))]
        }
        "new-dialog" => vec![Step::NewDialog],
        "add-layer" => {
            let kind: &str = words.get(1).copied().unwrap_or("");
            vec![Step::Edit(Edit::AddLayer(NewLayer::parse(kind).ok_or_else(|| anyhow!("unknown layer kind {kind}"))?))]
        }
        "select" => vec![Step::Edit(Edit::Select(rest(line, "select").to_string_lossy().into_owned()))],
        "layer" => {
            let property: String = words.get(1).ok_or_else(|| anyhow!("layer what?"))?.to_string();
            let value: String = words.get(2).ok_or_else(|| anyhow!("layer {property} what?"))?.to_string();
            vec![Step::Edit(Edit::LayerProperty(property, value))]
        }
        "param" => {
            let name: String = words.get(1).ok_or_else(|| anyhow!("param what?"))?.to_string();
            let values: Vec<f32> = (2..words.len()).map(|index: usize| number(&words, index)).collect::<Result<_>>()?;
            vec![Step::Edit(Edit::Param(name, values))]
        }
        "add-param" => {
            let name: String = words.get(1).ok_or_else(|| anyhow!("add-param what?"))?.to_string();
            let type_name: &str = words.get(2).copied().unwrap_or("float");
            let ty: ParamType = ParamType::ALL
                .into_iter()
                .find(|ty: &ParamType| ty.hlsl() == type_name)
                .ok_or_else(|| anyhow!("unknown type {type_name}"))?;
            vec![Step::Edit(Edit::AddParam(name, ty))]
        }
        "code" => {
            let mut parts = line.splitn(3, char::is_whitespace);
            let tab: String = parts.nth(1).ok_or_else(|| anyhow!("code which tab?"))?.to_string();
            let text: String = unescape(parts.next().unwrap_or("").trim());
            vec![Step::Edit(Edit::Code(tab, text))]
        }
        "wait-compile" => vec![Step::WaitCompile(None)],
        "settle" => vec![Step::Settle(None)],
        "wait-assist" => vec![Step::WaitAssist(None)],
        "layers" => vec![Step::Layers(words[1..].iter().map(|word: &&str| word.to_string()).collect())],
        "type" => vec![Step::Text(unescape(line["type".len()..].trim_start()))],
        "completions" => vec![Step::Completions],
        "undo" => vec![Step::Undo],
        "redo" => vec![Step::Redo],
        "history" => vec![Step::History],
        "click-history" => vec![Step::ClickHistory(number(&words, 1)? as usize), Step::Release],
        "crop-tool" => vec![Step::CropTool],
        "modifiers" => {
            let text: &str = words.get(1).copied().unwrap_or("none");
            let modifiers: Modifiers =
                Modifiers { shift: text.contains("shift"), alt: text.contains("alt"), ..Modifiers::NONE };
            vec![Step::Modifiers(modifiers)]
        }
        "tool" => {
            let name: &str = words.get(1).copied().unwrap_or("");
            vec![Step::Tool(Tool::parse(name).ok_or_else(|| anyhow!("unknown tool {name}"))?)]
        }
        "select-rect" | "select-ellipse" => {
            let rect: [f32; 4] = [number(&words, 1)?, number(&words, 2)?, number(&words, 3)?, number(&words, 4)?];
            let shape: Shape = if *command == "select-rect" { Shape::Rectangle(rect) } else { Shape::Ellipse(rect) };
            let mode: SelectionMode = selection_mode(words.get(5).copied())?;
            let feather: f32 = if words.len() > 6 { number(&words, 6)? } else { 0.0 };
            vec![Step::Action(Action::Select { shape, mode, feather })]
        }
        "select-lasso" => {
            let values: Vec<f32> = (1..words.len()).map(|index| number(&words, index)).collect::<Result<_>>()?;
            let points: Vec<[f32; 2]> = values.as_chunks::<2>().0.to_vec();
            vec![Step::Action(Action::Select {
                shape: Shape::Polygon(points),
                mode: SelectionMode::Replace,
                feather: 0.0,
            })]
        }
        "select-all" => vec![Step::Action(Action::SelectAll)],
        "deselect" => vec![Step::Action(Action::Deselect)],
        "invert-selection" => vec![Step::Action(Action::InvertSelection)],
        "fill" => vec![Step::Action(Action::Fill([
            number(&words, 1)?,
            number(&words, 2)?,
            number(&words, 3)?,
            number(&words, 4)?,
        ]))],
        "clear" => vec![Step::Action(Action::Clear)],
        "copy" => vec![Step::Action(Action::Copy)],
        "paste" => vec![Step::Action(Action::Paste)],
        "crop-to-selection" => vec![Step::Action(Action::CropToSelection)],
        "mask" => {
            let name: &str = words.get(1).copied().unwrap_or("");
            vec![Step::Action(Action::Mask(
                MaskCommand::parse(name).ok_or_else(|| anyhow!("unknown mask command {name}"))?,
            ))]
        }
        "mask-view" => vec![Step::MaskView(words.get(1) == Some(&"on"))],
        "edit-mask" => vec![Step::EditMask(words.get(1) == Some(&"on"))],
        "crop" => vec![Step::Canvas(CanvasOp::Crop {
            x: number(&words, 1)? as u32,
            y: number(&words, 2)? as u32,
            width: number(&words, 3)? as u32,
            height: number(&words, 4)? as u32,
        })],
        "rotate" => vec![Step::Canvas(match words.get(1).copied() {
            Some("cw") => CanvasOp::RotateClockwise,
            Some("ccw") => CanvasOp::RotateCounterClockwise,
            Some("180") => CanvasOp::Rotate180,
            _ => CanvasOp::Rotate { degrees: number(&words, 1)?, fill: [0.0; 4] },
        })],
        "flip" => vec![Step::Canvas(match words.get(1).copied() {
            Some("h") => CanvasOp::FlipHorizontal,
            Some("v") => CanvasOp::FlipVertical,
            other => bail!("flip {other:?}?"),
        })],
        "resize" => {
            let name: &str = words.get(3).copied().unwrap_or("bicubic");
            let filter: Filter = Filter::ALL
                .into_iter()
                .find(|filter: &Filter| filter.label().to_lowercase().starts_with(name))
                .ok_or_else(|| anyhow!("unknown filter {name}"))?;
            vec![Step::Canvas(CanvasOp::Resize {
                width: number(&words, 1)? as u32,
                height: number(&words, 2)? as u32,
                filter,
            })]
        }
        "canvas-size" => {
            let anchor: Anchor =
                Anchor::parse(words.get(3).copied().unwrap_or("center")).ok_or_else(|| anyhow!("anchor?"))?;
            vec![Step::Canvas(CanvasOp::CanvasSize {
                width: number(&words, 1)? as u32,
                height: number(&words, 2)? as u32,
                anchor,
                fill: [0.0; 4],
            })]
        }
        "cursor" => vec![Step::Cursor(number(&words, 1)? as u32, number(&words, 2)? as u32)],
        other => bail!("unknown command {other}"),
    };
    Ok(steps)
}

impl Script {
    pub fn load(path: &Path) -> Result<Script> {
        let text: String = std::fs::read_to_string(path).with_context(|| format!("can't read {}", path.display()))?;
        let mut steps: VecDeque<Step> = VecDeque::new();
        for (number, line) in text.lines().enumerate() {
            let line: &str = line.split('#').next().unwrap_or("").trim();
            steps.extend(parse(line).with_context(|| format!("{}:{}", path.display(), number + 1))?);
        }
        let log_path: PathBuf = path.with_extension("log");
        let log: File = File::create(&log_path).with_context(|| format!("can't write {}", log_path.display()))?;
        Ok(Script { steps, log, pointer: Pos2::ZERO, modifiers: Modifiers::NONE, failed: false })
    }

    pub fn log(&mut self, line: &str) {
        let _ = writeln!(self.log, "{line}");
        let _ = self.log.flush();
    }

    pub fn fail(&mut self, line: &str) {
        self.failed = true;
        self.log(&format!("error {line}"));
    }

    fn check_layout(&mut self, editor: &Editor) {
        let pixels_per_point: f32 = match editor.canvas_rect {
            Some(rect) if rect.width() > 0.0 => editor.canvas_size_px.x / rect.width(),
            _ => return self.fail("check-layout: no canvas yet"),
        };
        let Some((panel, buttons)) = &editor.strip_layout else {
            return self.fail("check-layout: no tool strip yet");
        };
        // The strip's inside ends at its separator line, in the panel's rect
        let inside_right: f32 = panel.max.x - 1.0;
        let gaps: Vec<(f32, f32)> = buttons
            .iter()
            .map(|button| {
                ((button.min.x - panel.min.x) * pixels_per_point, (inside_right - button.max.x) * pixels_per_point)
            })
            .collect();
        let line: String = format!(
            "layout ppp={pixels_per_point} strip=({:.1}..{:.1}) gaps px left/right {:?}",
            panel.min.x,
            panel.max.x,
            gaps.iter().map(|(left, right)| format!("{left:.1}/{right:.1}")).collect::<Vec<String>>()
        );
        if gaps.iter().any(|(left, right)| (left - right).abs() > 1.0 || *left < 0.0 || *right < 0.0) {
            self.fail(&line);
        } else {
            self.log(&line);
        }
        if let Some((options, display)) = editor.options_layout {
            let line: String = format!(
                "layout options=({:.1}..{:.1}) display=({:.1}..{:.1})",
                options.min.x, options.max.x, display.min.x, display.max.x
            );
            if options.max.x > display.min.x {
                self.fail(&format!("{line}: overlap"));
            } else {
                self.log(&line);
            }
        }
    }

    /// The selected tool's highlight against the strip as drawn: along the row through its centre, the highlight's
    /// ends (its `highlight` colour), then outwards through the strip's background up to the lines that bound it
    /// (the dock frame on the left, the strip's separator on the right).
    pub fn check_strip_pixels(&mut self, row_y: u32, span: u32, highlight: [u8; 3], size: [u32; 2], pixels: &[u8]) {
        let pixel = |x: u32| -> [u8; 3] {
            let start: usize = ((row_y * size[0] + x) * 4) as usize;
            [pixels[start], pixels[start + 1], pixels[start + 2]]
        };
        let near = |a: [u8; 3], b: [u8; 3]| -> bool { a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 3) };
        // Within the strip (`span` pixels from the window's left), not the options bar's highlights
        let span: u32 = span.min(size[0]);
        let lit: Vec<u32> = (0..span).filter(|x: &u32| near(pixel(*x), highlight)).collect();
        let (Some(&start), Some(&end)) = (lit.first(), lit.last()) else {
            return self.fail(&format!("check-layout: no highlight on row {row_y}"));
        };
        let background: [u8; 3] = pixel(end + 1);
        let mut left: u32 = start;
        while left > 0 && near(pixel(left - 1), background) {
            left -= 1;
        }
        let mut right: u32 = end + 1;
        while right + 1 < span && near(pixel(right + 1), background) {
            right += 1;
        }
        let (gap_left, gap_right): (u32, u32) = (start - left, right - end);
        let line: String = format!(
            "layout pixels row {row_y}: strip {left}..{right}, highlight {start}..{end}, gaps {gap_left}/{gap_right} px"
        );
        if gap_left.abs_diff(gap_right) > 1 { self.fail(&line) } else { self.log(&line) }
    }

    fn state_line(editor: &Editor) -> String {
        let mut line: String = format!(
            "state zoom={:.4} offset=({:.2}, {:.2}) exposure={:.2} channels={:04b}",
            editor.view.zoom, editor.view.offset.x, editor.view.offset.y, editor.exposure, editor.channels
        );
        if let Some(rect) = editor.canvas_rect {
            line += &format!(" canvas=({:.1}, {:.1})-({:.1}, {:.1})", rect.min.x, rect.min.y, rect.max.x, rect.max.y);
        }
        if let Some(document) = &editor.document {
            line += &format!(
                " image={}x{} layers={} source=\"{}\"",
                document.stack.width,
                document.stack.height,
                document.stack.layers.len(),
                document.source
            );
        }
        match &editor.hover {
            Some(hover) => {
                line += &format!(
                    " hover=({}, {}) rgba=({:.4}, {:.4}, {:.4}, {:.4})",
                    hover.x, hover.y, hover.rgba[0], hover.rgba[1], hover.rgba[2], hover.rgba[3]
                );
            }
            None => line += " hover=none",
        }
        if let Some((message, is_error)) = &editor.status {
            line += &format!(" status{}=\"{message}\"", if *is_error { "_error" } else { "" });
        }
        line
    }

    /// Runs steps until one needs a frame: adds its events to `input` or its actions to `editor`.
    pub fn next_frame(&mut self, input: &mut egui::RawInput, editor: &mut Editor) -> FrameRequests {
        let mut requests: FrameRequests = FrameRequests::default();
        let canvas_origin: Vec2 = editor.canvas_rect.map(|rect| rect.min.to_vec2()).unwrap_or(Vec2::ZERO);

        while let Some(step) = self.steps.pop_front() {
            match step {
                Step::State => {
                    let line: String = Script::state_line(editor);
                    self.log(&line);
                    continue;
                }
                Step::Exposure(exposure) => {
                    editor.exposure = exposure;
                    continue;
                }
                Step::CheckLayout => {
                    self.check_layout(editor);
                    requests.strip_pixels = true;
                }
                Step::OpenRecent(number) => {
                    match number.checked_sub(1).and_then(|index: usize| editor.recent.files.get(index)) {
                        Some(path) => editor.actions.push(Action::Open(Some(path.clone()))),
                        None => self.fail(&format!("open-recent {number}: {} recent files", editor.recent.files.len())),
                    }
                    continue;
                }
                Step::Recent(expected) => {
                    let names: Vec<String> = editor
                        .recent
                        .files
                        .iter()
                        .map(|path| path.file_name().map_or(String::new(), |name| name.to_string_lossy().into_owned()))
                        .collect();
                    if !expected.is_empty() && names != expected {
                        self.fail(&format!("recent {names:?}, expected {expected:?}"));
                    } else {
                        self.log(&format!("recent {names:?}"));
                    }
                    continue;
                }
                Step::NewDialog => {
                    editor.open_new_dialog();
                    continue;
                }
                Step::ClearRecent => {
                    if let Err(error) = editor.recent.clear() {
                        self.fail(&format!("clear-recent: {error:#}"));
                    }
                    continue;
                }
                Step::Channels(bits) => {
                    editor.channels = bits;
                    continue;
                }
                Step::ExpectPixel(probe) => {
                    requests.probe = Some(probe);
                }
                Step::Capture(path) => {
                    requests.capture = Some(path);
                }
                Step::Quit => {
                    requests.quit = true;
                }
                Step::Wait(frames) => {
                    if frames > 1 {
                        self.steps.push_front(Step::Wait(frames - 1));
                    }
                }
                Step::Settle(mut deadline) => {
                    let first: bool = deadline.is_none();
                    let busy: Option<&str> = busy_with(editor);
                    if !first && busy.is_none() {
                        continue;
                    } else if expired(&mut deadline) {
                        self.fail(&format!("settle: still busy ({}) after {WAIT_LIMIT:?}", busy.unwrap_or("?")));
                    } else {
                        self.steps.push_front(Step::Settle(deadline));
                    }
                }
                Step::WaitAssist(mut deadline) => {
                    let first: bool = deadline.is_none();
                    if !first && editor.effect_panel.editor.assist.answered() {
                        continue;
                    } else if expired(&mut deadline) {
                        self.fail(&format!("wait-assist: no IntelliSense answer after {WAIT_LIMIT:?}"));
                    } else {
                        self.steps.push_front(Step::WaitAssist(deadline));
                    }
                }
                Step::WaitChecks(count, mut deadline) => {
                    if editor.update.checks >= count {
                        self.log(&format!("update checks answered: {}", editor.update.checks));
                        continue;
                    } else if expired(&mut deadline) {
                        self.fail(&format!(
                            "wait-checks: {} of {count} update checks after {WAIT_LIMIT:?}",
                            editor.update.checks
                        ));
                    } else {
                        self.steps.push_front(Step::WaitChecks(count, deadline));
                    }
                }
                Step::Action(action) => editor.actions.push(action),
                Step::Edit(edit) => {
                    if let Err(error) = apply_edit(editor, &edit) {
                        self.fail(&format!("{edit:?}: {error:#}"));
                    }
                }
                Step::WaitCompile(mut deadline) => {
                    let pending: bool =
                        editor.document.as_ref().is_some_and(|document| document.stack.compiles_pending());
                    if !pending {
                        continue;
                    } else if expired(&mut deadline) {
                        self.fail(&format!("wait-compile: still compiling after {WAIT_LIMIT:?}"));
                    } else {
                        self.steps.push_front(Step::WaitCompile(deadline));
                    }
                }
                Step::Layers(expected) => {
                    for line in layers_lines(editor) {
                        self.log(&line);
                    }
                    if !expected.is_empty() {
                        let kinds: Vec<String> = editor.document.as_ref().map_or(Vec::new(), |document| {
                            document.stack.layers.iter().rev().map(|layer| layer.kind_label().to_string()).collect()
                        });
                        if kinds != expected {
                            self.fail(&format!("layers {kinds:?}, expected {expected:?}"));
                        }
                    }
                    continue;
                }
                Step::Text(text) => input.events.push(Event::Text(text)),
                Step::Modifiers(modifiers) => {
                    self.modifiers = modifiers;
                    input.events.push(Event::ModifiersChanged(modifiers));
                }
                Step::Tool(tool) => editor.tools.tool = tool,
                Step::Brush(setting, values) => {
                    if let Err(error) = brush_setting(editor, &setting, &values) {
                        self.fail(&format!("brush {setting}: {error:#}"));
                    }
                    continue;
                }
                Step::PenEraser(on) => {
                    editor.brush.pen_eraser = on;
                    continue;
                }
                Step::Answer(answer) => match answer.as_str() {
                    "save" => editor.answer_confirm(true, true),
                    "discard" => editor.answer_confirm(true, false),
                    "cancel" => editor.answer_confirm(false, false),
                    other => self.fail(&format!("answer: {other}? (save, discard or cancel)")),
                },
                Step::Recovery(restore) => match editor.recoveries.first() {
                    Some(recovery) => {
                        let path = recovery.path.clone();
                        editor.actions.push(if restore {
                            Action::RestoreRecovery(path)
                        } else {
                            Action::DiscardRecovery(path)
                        });
                    }
                    None => self.fail("recovery: nothing is offered"),
                },
                Step::WaitAutosave(mut deadline) => {
                    let saved: bool = editor.document.as_ref().is_some_and(|document| {
                        document.dirty() && document.autosaved_revision == document.history.revision()
                    }) && editor.autosaves_requested > 0
                        && editor.autosaves_written == editor.autosaves_requested;
                    if saved {
                        self.log(&format!("autosaved ({} so far)", editor.autosaves_written));
                        continue;
                    } else if expired(&mut deadline) {
                        self.fail(&format!("wait-autosave: no autosave within {WAIT_LIMIT:?}"));
                    } else {
                        self.steps.push_front(Step::WaitAutosave(deadline));
                    }
                }
                Step::Document => {
                    let line: String = match &editor.document {
                        Some(document) => format!(
                            "document {:?} dirty={} path={:?} recoveries={}",
                            document.file_name(),
                            document.dirty(),
                            document.path,
                            editor.recoveries.len()
                        ),
                        None => format!("document none recoveries={}", editor.recoveries.len()),
                    };
                    self.log(&line);
                    continue;
                }
                Step::Crash => {
                    self.log("crashing on purpose");
                    std::process::exit(3);
                }
                Step::WaitUpdate(state, mut deadline) => {
                    let reached: bool = editor.update.offer.is_some()
                        && match state.as_str() {
                            "offered" => editor.update.progress == UpdateProgress::Idle,
                            "ready" => matches!(editor.update.progress, UpdateProgress::Ready(..)),
                            "failed" => matches!(editor.update.progress, UpdateProgress::Failed(_)),
                            other => {
                                self.fail(&format!("wait-update: {other}? (offered, ready or failed)"));
                                continue;
                            }
                        };
                    if reached {
                        let offer: String = editor.update.offer.as_ref().map_or(String::new(), |offer| {
                            format!("{} notes {:?}", offer.version, offer.notes.lines().next().unwrap_or(""))
                        });
                        self.log(&format!("update {state}: {offer} {:?}", editor.update.progress));
                        continue;
                    } else if expired(&mut deadline) {
                        self.fail(&format!("wait-update: not {state} within {WAIT_LIMIT:?}"));
                    } else {
                        self.steps.push_front(Step::WaitUpdate(state, deadline));
                    }
                }
                Step::Update(button) => match (button.as_str(), &editor.update.progress) {
                    ("download", _) => editor.actions.push(Action::DownloadUpdate),
                    ("install", UpdateProgress::Ready(path, kind)) => {
                        editor.actions.push(Action::InstallUpdate(path.clone(), *kind))
                    }
                    ("later", _) => editor.update.hidden = true,
                    (other, progress) => self.fail(&format!("update {other}? ({progress:?})")),
                },
                Step::LoseDevice(name) => {
                    let layer: Option<u64> = name.as_ref().and_then(|name| {
                        editor
                            .document
                            .as_ref()?
                            .stack
                            .layers
                            .iter()
                            .find(|layer| &layer.name == name)
                            .map(|layer| layer.id)
                    });
                    if name.is_some() && layer.is_none() {
                        self.fail(&format!("lose-device: no layer {name:?}"));
                    }
                    self.log("losing the device");
                    editor.simulate_loss = Some(layer);
                }
                Step::MaskView(on) => {
                    editor.mask_view =
                        if on { editor.document.as_ref().and_then(|document| document.selected) } else { None };
                }
                Step::EditMask(on) => {
                    if let Some(document) = &mut editor.document {
                        document.edit_mask = on;
                    }
                }
                Step::Undo => editor.actions.push(Action::Undo),
                Step::Redo => editor.actions.push(Action::Redo),
                Step::Canvas(op) => editor.actions.push(Action::Canvas(op)),
                Step::CropTool => {
                    let size: Option<[u32; 2]> = editor.document.as_ref().map(|document| document.size());
                    editor.crop = size.map(|_| CropTool::default());
                }
                Step::History => {
                    if let Some(document) = &editor.document {
                        let (labels, position) = document.history.steps();
                        self.log(&format!("history {position}/{} {:?}", labels.len(), labels));
                    }
                    continue;
                }
                Step::ClickHistory(row) => match editor.history_rows.get(row) {
                    Some(rect) => {
                        self.pointer = rect.center();
                        input.events.push(Event::PointerMoved(self.pointer));
                        input.events.push(Event::PointerButton {
                            pos: self.pointer,
                            button: PointerButton::Primary,
                            pressed: true,
                            modifiers: Modifiers::NONE,
                        });
                    }
                    None => self.fail(&format!("no history row {row} ({} rows)", editor.history_rows.len())),
                },
                Step::Release => input.events.push(Event::PointerButton {
                    pos: self.pointer,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }),
                Step::Completions => {
                    let items: Vec<String> = editor.effect_panel.editor.assist.last_items.clone();
                    self.log(&format!("completions {}: {}", items.len(), items.join(" ")));
                    continue;
                }
                Step::Cursor(line, column) => editor.effect_panel.editor.request_cursor(line, column),
                Step::Key(key, modifiers) => {
                    for pressed in [true, false] {
                        input.events.push(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers });
                    }
                }
                Step::Pointer(pointer_steps) => {
                    for pointer_step in pointer_steps {
                        match pointer_step {
                            PointerStep::Move(position) => {
                                self.pointer = position + canvas_origin;
                                input.events.push(Event::PointerMoved(self.pointer));
                            }
                            PointerStep::Wheel(notches) => input.events.push(Event::MouseWheel {
                                unit: MouseWheelUnit::Line,
                                delta: Vec2::new(0.0, notches),
                                phase: TouchPhase::Move,
                                source: MouseWheelSource::Unknown,
                                modifiers: Modifiers::NONE,
                            }),
                            PointerStep::Button(button, pressed) => input.events.push(Event::PointerButton {
                                pos: self.pointer,
                                button,
                                pressed,
                                modifiers: self.modifiers,
                            }),
                            PointerStep::Pen(position, phase, force) => {
                                self.pointer = position + canvas_origin;
                                input.events.push(Event::Touch {
                                    device_id: egui::TouchDeviceId(1),
                                    id: egui::TouchId(1),
                                    phase,
                                    pos: self.pointer,
                                    force: Some(force),
                                });
                                match phase {
                                    TouchPhase::Start => {
                                        input.events.push(Event::PointerMoved(self.pointer));
                                        input.events.push(Event::PointerButton {
                                            pos: self.pointer,
                                            button: PointerButton::Primary,
                                            pressed: true,
                                            modifiers: self.modifiers,
                                        });
                                    }
                                    TouchPhase::Move => input.events.push(Event::PointerMoved(self.pointer)),
                                    TouchPhase::End | TouchPhase::Cancel => {
                                        input.events.push(Event::PointerButton {
                                            pos: self.pointer,
                                            button: PointerButton::Primary,
                                            pressed: false,
                                            modifiers: self.modifiers,
                                        });
                                        input.events.push(Event::PointerGone);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            break;
        }
        if self.steps.is_empty() && requests.capture.is_none() {
            requests.quit = true;
        }
        requests
    }
}

fn selected_layer(editor: &mut Editor) -> Result<&mut Layer> {
    let document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
    let id: u64 = document.selected.ok_or_else(|| anyhow!("no layer selected"))?;
    document.stack.layer_mut(id).ok_or_else(|| anyhow!("the selected layer is gone"))
}

fn apply_edit(editor: &mut Editor, edit: &Edit) -> Result<()> {
    match edit {
        Edit::ImageInput(name, path) => {
            let document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
            let id: u64 = document.selected.ok_or_else(|| anyhow!("no layer selected"))?;
            let layer: &Layer =
                document.stack.layers.iter().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer"))?;
            let LayerContent::Effect(effect_layer) = &layer.content else {
                bail!("{} is not an effect layer", layer.name);
            };
            let param: usize = effect_layer
                .effect
                .params
                .iter()
                .position(|param: &Param| &param.name == name)
                .ok_or_else(|| anyhow!("no parameter {name}"))?;
            editor.actions.push(Action::PickImageInput { layer: id, param, path: Some(path.clone()) });
        }
        Edit::Reenable(name) => {
            let document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
            let id: u64 = document
                .stack
                .layers
                .iter()
                .find(|layer: &&Layer| &layer.name == name)
                .map(|layer: &Layer| layer.id)
                .ok_or_else(|| anyhow!("no layer {name}"))?;
            document.stack.reenable(id);
        }
        Edit::AddLayer(kind) => {
            let document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
            let _ = document;
            editor.actions.push(Action::AddLayer(*kind));
        }
        Edit::Select(name) => {
            let document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
            let layer: &Layer = document
                .stack
                .layers
                .iter()
                .find(|layer: &&Layer| &layer.name == name)
                .ok_or_else(|| anyhow!("no layer named {name}"))?;
            document.selected = Some(layer.id);
        }
        Edit::LayerProperty(property, value) => {
            let layer: &mut Layer = selected_layer(editor)?;
            match property.as_str() {
                "visible" => layer.visible = value == "true" || value == "1",
                "opacity" => layer.opacity = value.parse()?,
                "blend" => {
                    layer.blend = BlendMode::ALL
                        .into_iter()
                        .find(|mode: &BlendMode| mode.label().eq_ignore_ascii_case(value))
                        .ok_or_else(|| anyhow!("unknown blend mode {value}"))?
                }
                "name" => layer.name = value.clone(),
                other => bail!("unknown layer property {other}"),
            }
        }
        Edit::Param(name, values) => {
            let layer: &mut Layer = selected_layer(editor)?;
            let effect_layer = layer.effect_mut().ok_or_else(|| anyhow!("not an effect layer"))?;
            let index: usize = effect_layer
                .effect
                .params
                .iter()
                .position(|param: &Param| &param.name == name)
                .ok_or_else(|| anyhow!("no parameter {name}"))?;
            for (component, value) in values.iter().enumerate().take(4) {
                effect_layer.values[index][component] = *value;
            }
            layer.changed();
        }
        Edit::AddParam(name, ty) => {
            let effect_layer = selected_layer(editor)?.effect_mut().ok_or_else(|| anyhow!("not an effect layer"))?;
            let mut param: Param = Param::new(name, *ty);
            if *ty == ParamType::Float {
                param.max = 10.0;
            }
            effect_layer.effect.params.push(param);
            effect_layer.edited();
        }
        Edit::Code(tab, text) => {
            let effect_layer = selected_layer(editor)?.effect_mut().ok_or_else(|| anyhow!("not an effect layer"))?;
            let code: &mut String = if tab == shaderpaint_core::effect::COMMON_TAB {
                &mut effect_layer.effect.common
            } else {
                &mut effect_layer
                    .effect
                    .passes
                    .iter_mut()
                    .find(|pass| &pass.name == tab)
                    .ok_or_else(|| anyhow!("no pass {tab}"))?
                    .code
            };
            *code = text.clone();
            effect_layer.edited();
        }
    }
    Ok(())
}

/// One line per layer (top first), with each effect's compile state and messages.
fn layers_lines(editor: &Editor) -> Vec<String> {
    let Some(document) = &editor.document else {
        return vec!["layers none".into()];
    };
    let mut lines: Vec<String> = Vec::new();
    for layer in document.stack.layers.iter().rev() {
        let mut line: String = format!(
            "layer {:?} kind={} visible={} opacity={:.2} blend={}{}",
            layer.name,
            layer.kind_label(),
            layer.visible,
            layer.opacity,
            layer.blend.label(),
            if document.selected == Some(layer.id) { " selected" } else { "" }
        );
        if let LayerContent::Effect(effect_layer) = &layer.content {
            line += &format!(
                " compiled={}/{} problems={} diagnostics={}",
                effect_layer.compiled_version(),
                effect_layer.edit_version,
                effect_layer.problems.len(),
                effect_layer.diagnostics.len()
            );
            if let Some(hang) = &effect_layer.hang {
                line += &format!(" disabled={hang:?}");
            }
            lines.push(line);
            for problem in &effect_layer.problems {
                lines.push(format!("  problem {:?}: {}", problem.location, problem.message));
            }
            for diagnostic in &effect_layer.diagnostics {
                lines.push(format!(
                    "  diagnostic {}:{}:{}: {}",
                    diagnostic.tab, diagnostic.line, diagnostic.column, diagnostic.message
                ));
            }
        } else {
            lines.push(line);
        }
    }
    lines.push(format!("dispatches {}", document.stack.dispatches));
    lines
}
