#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod brush_ui;
mod canvas;
mod code_assist;
mod code_editor;
mod document;
mod editor;
mod effect_ui;
mod history_ui;
mod icons;
mod image_ops_ui;
mod layers_ui;
mod new_ui;
mod script;
mod selection_ui;
mod swapchain;
mod worker;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use egui_dock::DockState;
use shaderpaint_core::egui_renderer::{EguiRenderer, RenderTarget};
use shaderpaint_core::gpu::{AdapterKind, DeviceLost, Gpu};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage};
use shaderpaint_core::layers::{self, Compiler, FileImage, ImageSource};
use shaderpaint_core::project::{self, Autosaver, RecoveryInfo};
use shaderpaint_core::texture::{self, Texture};
use shaderpaint_core::update::{self, Installer, Offer};
use windows::Win32::Foundation::HWND;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Icon, Window, WindowId};

use crate::canvas::CanvasPipeline;
use crate::document::{CpuDocument, Document};
use crate::editor::{Action, Editor, SrvHandles, Tab, UpdateProgress};
use crate::script::{FrameRequests, Probe, Script};
use crate::swapchain::{BACK_BUFFER_FORMAT, FRAME_COUNT, Frame, Swapchain};

/// This build's version: what the update manifest is compared with (the release tag must match it).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Options {
    open: Option<PathBuf>,
    script: Option<PathBuf>,
    adapter: AdapterKind,
    /// With `--script`: only parse it.
    check: bool,
    /// `--ui-scale <pixels per point>`: the same 1280×800-point window at this scale whatever the monitor's DPI
    /// (GUI tests run at 1: a quarter of the pixels of the user's 200%).
    ui_scale: Option<f32>,
    /// `--window <w>x<h>`: the window's size in points (layout tests at small sizes).
    window: [f64; 2],
}

const USAGE: &str =
    "usage: shaderpaint [image] [--warp] [--ui-scale <s>] [--window <w>x<h>] [--script <file> [--check]]";

/// The window's size in points.
const WINDOW_POINTS: [f64; 2] = [1280.0, 800.0];

fn parse_options() -> Result<Options> {
    let mut options: Options = Options {
        open: None,
        script: None,
        adapter: AdapterKind::Hardware,
        check: false,
        ui_scale: None,
        window: WINDOW_POINTS,
    };
    let mut arguments = std::env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--warp") => options.adapter = AdapterKind::Warp,
            Some("--check") => options.check = true,
            Some("--ui-scale") => {
                let value: String = arguments.next().and_then(|value| value.into_string().ok()).unwrap_or_default();
                let scale: f32 = value.parse().map_err(|_| anyhow!("--ui-scale wants a number\n{USAGE}"))?;
                if !(0.5..=4.0).contains(&scale) {
                    bail!("--ui-scale {scale}: between 0.5 and 4");
                }
                options.ui_scale = Some(scale);
            }
            Some("--window") => {
                let value: String = arguments.next().and_then(|value| value.into_string().ok()).unwrap_or_default();
                let size: Option<[f64; 2]> =
                    value.split_once('x').and_then(|(width, height)| Some([width.parse().ok()?, height.parse().ok()?]));
                options.window = size
                    .filter(|size: &[f64; 2]| size.iter().all(|side: &f64| (200.0..=8000.0).contains(side)))
                    .ok_or_else(|| anyhow!("--window wants <width>x<height> in points, 200 to 8000\n{USAGE}"))?;
            }
            Some("--script") => options.script = Some(arguments.next().ok_or_else(|| anyhow!(USAGE))?.into()),
            Some(flag) if flag.starts_with("--") => bail!("unknown option {flag}\n{USAGE}"),
            _ => options.open = Some(argument.into()),
        }
    }
    Ok(options)
}

/// Everything that exists once the window does.
struct Session {
    window: Arc<Window>,
    swapchain: Swapchain,
    renderer: EguiRenderer,
    egui_state: egui_winit::State,
    editor: Editor,
    dock: DockState<Tab>,
}

struct App {
    /// None only while a lost device is replaced.
    gpu: Option<Gpu>,
    autosaver: Autosaver,
    tiles: TileBudget,
    compiler: Compiler,
    options: Options,
    script: Option<Script>,
    session: Option<Session>,
    next_repaint: Option<Instant>,
    error: Option<anyhow::Error>,
    updates: Updates,
    /// The verified installer to run once the app has closed down (Action::InstallUpdate).
    install: Option<(PathBuf, Installer)>,
}

/// Update checks and downloads run on threads of their own; they report here and wake the event loop.
struct Updates {
    sender: Sender<UpdateEvent>,
    receiver: Receiver<UpdateEvent>,
    proxy: EventLoopProxy<()>,
}

enum UpdateEvent {
    /// `asked`: the user's Check for updates (the start-up check stays quiet unless there is something to offer).
    Looked {
        asked: bool,
        result: Result<Option<Offer>, String>,
    },
    Downloaded(Result<(PathBuf, Installer), String>),
}

impl Updates {
    fn in_background(&self, work: impl FnOnce() -> UpdateEvent + Send + 'static) {
        let (sender, proxy): (Sender<UpdateEvent>, EventLoopProxy<()>) = (self.sender.clone(), self.proxy.clone());
        std::thread::spawn(move || {
            let _ = sender.send(work());
            let _ = proxy.send_event(());
        });
    }

    fn look(&self, asked: bool) {
        self.in_background(move || UpdateEvent::Looked { asked, result: update::look(VERSION) });
    }
}

/// How many kernel tiles each frame submits: it doubles while the GPU keeps up and halves when it falls behind, so a
/// slow effect fills the canvas over several frames. Nothing new goes in while the last frame's tiles still run.
struct TileBudget {
    tiles: usize,
    waiting: Option<(Instant, u64)>,
}

impl TileBudget {
    const MAX: usize = 4096;

    fn take(&mut self, gpu: &Gpu) -> usize {
        if let Some((since, value)) = self.waiting {
            if gpu.completed_value() < value {
                return 0;
            }
            let elapsed: Duration = since.elapsed();
            if elapsed < Duration::from_millis(12) {
                self.tiles = (self.tiles * 2).min(TileBudget::MAX);
            } else if elapsed > Duration::from_millis(40) {
                self.tiles = (self.tiles / 2).max(1);
            }
            self.waiting = None;
        }
        self.tiles
    }

    fn submitted(&mut self, value: u64) {
        self.waiting = Some((Instant::now(), value));
    }
}

/// What a session draws with on one device.
struct GpuParts {
    swapchain: Swapchain,
    renderer: EguiRenderer,
    canvas_pipeline: Arc<CanvasPipeline>,
    egui_state: egui_winit::State,
    srv_handles: SrvHandles,
}

fn gpu_parts(gpu: &Gpu, window: &Window, ui_scale: Option<f32>) -> Result<GpuParts> {
    let size = window.inner_size();
    let swapchain: Swapchain = Swapchain::new(gpu, window_handle(window)?, [size.width, size.height])?;
    let renderer: EguiRenderer = EguiRenderer::new(gpu, BACK_BUFFER_FORMAT, FRAME_COUNT)?;
    let canvas_pipeline: Arc<CanvasPipeline> = Arc::new(CanvasPipeline::new(gpu, BACK_BUFFER_FORMAT)?);
    // A new egui context sends its font atlas again (the old one lived on the lost device)
    let context: egui::Context = egui::Context::default();
    // Ctrl+0 / Ctrl+1 are the view's shortcuts, not egui's UI zoom
    context.options_mut(|options: &mut egui::Options| options.zoom_with_keyboard = false);
    icons::install(&context);
    if let Some(scale) = ui_scale {
        context.set_zoom_factor(scale / window.scale_factor() as f32);
    }
    let egui_state: egui_winit::State = egui_winit::State::new(
        context,
        egui::ViewportId::ROOT,
        window,
        Some(window.scale_factor() as f32),
        None,
        Some(16384),
    );
    let start: u64 = gpu.descriptors.gpu(0).ptr;
    let srv_handles: SrvHandles = SrvHandles { start, increment: gpu.descriptors.gpu(1).ptr - start };
    Ok(GpuParts { swapchain, renderer, canvas_pipeline, egui_state, srv_handles })
}

fn window_handle(window: &Window) -> Result<HWND> {
    match window.window_handle()?.as_raw() {
        RawWindowHandle::Win32(handle) => Ok(HWND(handle.hwnd.get() as *mut std::ffi::c_void)),
        _ => Err(anyhow!("not a Win32 window")),
    }
}

fn window_title(editor: &Editor) -> String {
    match &editor.document {
        Some(document) => {
            format!("{}{} — ShaderPaint", document.file_name(), if document.dirty() { " *" } else { "" })
        }
        None => "ShaderPaint".to_string(),
    }
}

impl App {
    fn create_session(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let attributes = Window::default_attributes().with_title("ShaderPaint");
        let [width, height]: [f64; 2] = self.options.window;
        let attributes = match self.options.ui_scale {
            Some(scale) => attributes.with_inner_size(PhysicalSize::new(width * scale as f64, height * scale as f64)),
            None => attributes.with_inner_size(LogicalSize::new(width, height)),
        };
        let attributes = attributes.with_window_icon(app_icon(true)).with_taskbar_icon(app_icon(false));
        let window: Arc<Window> = Arc::new(event_loop.create_window(attributes)?);
        let gpu: &Gpu = self.gpu.as_ref().ok_or_else(|| anyhow!("no GPU"))?;
        let parts: GpuParts = gpu_parts(gpu, &window, self.options.ui_scale)?;
        let mut editor: Editor = Editor::new(parts.canvas_pipeline, gpu.adapter_name.clone(), parts.srv_handles);
        if let Some(path) = self.options.open.take() {
            editor.actions.push(Action::Open(Some(path)));
        }
        editor.recoveries = project::find_recoveries(&project::recovery_dir());
        self.session = Some(Session {
            window,
            swapchain: parts.swapchain,
            renderer: parts.renderer,
            egui_state: parts.egui_state,
            editor,
            dock: editor::default_dock(),
        });
        Ok(())
    }

    /// The device is gone: release everything on it, then rebuild on a new device from the CPU copies (pixel
    /// layers, masks, selection, history); the effect that was running is disabled.
    fn recover(&mut self, lost: DeviceLost) -> Result<()> {
        let session: Session = self.session.take().ok_or_else(|| anyhow!("no session"))?;
        let Session { window, swapchain, renderer, egui_state, mut editor, dock } = session;
        drop((swapchain, renderer, egui_state));
        editor.release_gpu();
        let mut notes: Vec<String> = Vec::new();
        let document: Option<CpuDocument> = editor.document.take().map(|mut document: Document| {
            if document.stroke.take().is_some() {
                notes.push("The brush stroke in progress is lost.".into());
            }
            if let Some((id, pass)) = lost.culprit.as_deref().and_then(layers::culprit_effect) {
                let pass_name: String = document
                    .stack
                    .layers
                    .iter()
                    .find(|layer| layer.id == id)
                    .and_then(|layer| layer.effect())
                    .and_then(|effect_layer| pass.and_then(|pass| effect_layer.effect.passes.get(pass)))
                    .map_or("?".into(), |pass| pass.name.clone());
                let message: String = format!("GPU hang in pass '{pass_name}' ({})", lost.reason);
                if let Some(name) = document.stack.disable_after_hang(id, message) {
                    notes.push(format!(
                        "'{name}' was running pass '{pass_name}': it is disabled until its code changes (or \
                         re-enable it in the Layers panel)."
                    ));
                }
            }
            document.into_cpu()
        });
        // The last references to the old device: D3D12 creates a new one only once it is gone
        drop(self.gpu.take());
        let gpu: Gpu = Gpu::new(self.options.adapter)?;
        let parts: GpuParts = gpu_parts(&gpu, &window, self.options.ui_scale)?;
        editor.set_gpu(parts.canvas_pipeline, parts.srv_handles, gpu.adapter_name.clone());
        if let Some(document) = document {
            editor.document = Some(Document::from_cpu(&gpu, document)?);
        }
        let mut text: String = format!("{lost}.\nRecovered on a new device: no paint was lost.");
        for note in &notes {
            text.push_str(&format!("\n{note}"));
        }
        if !lost.details.is_empty() {
            text.push_str(&format!("\n\nDRED:\n{}", lost.details));
        }
        if let Some(script) = &mut self.script {
            script.log(&format!("recovered {}", text.replace('\n', " | ")));
        }
        editor.status = Some(("GPU device lost: recovered on a new device".into(), true));
        editor.alert = Some(("GPU device lost".into(), text));
        self.tiles.waiting = None;
        self.next_repaint = Some(Instant::now());
        window.request_redraw();
        self.gpu = Some(gpu);
        self.session = Some(Session {
            window,
            swapchain: parts.swapchain,
            renderer: parts.renderer,
            egui_state: parts.egui_state,
            editor,
            dock,
        });
        Ok(())
    }

    fn frame(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        let gpu: &Gpu = self.gpu.as_ref().ok_or_else(|| anyhow!("no GPU"))?;
        let size = session.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        session.swapchain.resize(gpu, [size.width, size.height])?;
        let frame: Frame = session.swapchain.begin(gpu)?;
        while let Ok(event) = self.updates.receiver.try_recv() {
            updated(&mut session.editor, self.script.as_mut(), event);
        }

        // Effects: finished compiles, then the composite of whatever changed (shown by this frame's UI)
        let mut compiling: bool = false;
        session.editor.canvas_image = None;
        if let Some(document) = &mut session.editor.document {
            document.stack.request_compiles(&self.compiler, false);
            document.stack.apply_compiles(gpu, &self.compiler)?;
            compiling = document.stack.compiles_pending();
            // The brush stroke's new dabs, before the composite that shows them
            if document.stroke_error.is_none()
                && let Some(stroke) = &mut document.stroke
                && let Err(error) = stroke.record(gpu, &mut document.stack)
            {
                document.stroke_error = Some(format!("{error:#}"));
            }
            let budget: usize = self.tiles.take(gpu);
            let submitted: u64 = document.stack.last_submission;
            match document.stack.composite(gpu, budget) {
                Ok(Some(output)) => session.editor.canvas_image = Some(gpu.descriptors.gpu(output.srv)),
                Ok(None) => {}
                Err(error) => {
                    gpu.check_removed()?;
                    session.editor.status = Some((format!("compositing failed: {error:#}"), true));
                }
            }
            if document.stack.last_submission != submitted {
                self.tiles.submitted(document.stack.last_submission);
            }
            compiling |= document.stack.pending || self.tiles.waiting.is_some();
        }

        let mut input: egui::RawInput = session.egui_state.take_egui_input(&session.window);
        session.editor.busy = compiling;
        let requests: FrameRequests = match &mut self.script {
            Some(script) => script.next_frame(&mut input, &mut session.editor),
            None => FrameRequests::default(),
        };
        let lose: bool = match session.editor.simulate_loss {
            Some(None) => true,
            // Once its tile is the one running (the oldest unfinished), as a hang in it would be
            Some(Some(id)) => gpu
                .unfinished()
                .first()
                .is_some_and(|label| layers::culprit_effect(label).map(|(layer, _)| layer) == Some(id)),
            None => false,
        };
        if lose {
            session.editor.simulate_loss = None;
            gpu.simulate_loss()?;
        }
        let context: egui::Context = session.egui_state.egui_ctx().clone();
        let editor: &mut Editor = &mut session.editor;
        let dock: &mut DockState<Tab> = &mut session.dock;
        let output: egui::FullOutput = context.run_ui(input, |ui: &mut egui::Ui| editor.ui(ui, dock));
        session.egui_state.handle_platform_output(&session.window, output.platform_output);
        if let Some(document) = &mut session.editor.document {
            document.history.observe(&mut document.stack);
        }
        let primitives: Vec<egui::ClippedPrimitive> = context.tessellate(output.shapes, output.pixels_per_point);

        let target: RenderTarget = RenderTarget { rtv: frame.rtv, size_px: session.swapchain.size };
        session.renderer.render(
            gpu,
            session.swapchain.list(),
            frame.slot,
            &target,
            output.pixels_per_point,
            &primitives,
            output.textures_delta,
        )?;
        let captured: Option<Vec<u8>> = session.swapchain.end(
            gpu,
            frame,
            requests.capture.is_some() || requests.probe.is_some() || requests.strip_pixels,
        )?;
        if let (Some(probe), Some(pixels), Some(script)) = (&requests.probe, &captured, &mut self.script) {
            check_probe(script, &session.editor, probe, output.pixels_per_point, session.swapchain.size, pixels);
        }
        if requests.strip_pixels
            && let (Some(pixels), Some(script)) = (&captured, &mut self.script)
        {
            let selected: Option<(egui::Rect, egui::Rect)> =
                session.editor.strip_layout.as_ref().and_then(|(panel, buttons)| {
                    selection_ui::Tool::ALL
                        .iter()
                        .position(|tool| *tool == session.editor.tools.tool)
                        .map(|index| (*panel, buttons[index]))
                });
            match selected {
                Some((_, button))
                    if session.editor.canvas_rect.is_some_and(|canvas| button.center().y > canvas.max.y) =>
                {
                    script.fail("check-layout: the selected tool's button is below the strip's bottom (clipped)")
                }
                Some((panel, button)) => {
                    let row: u32 = (button.center().y * output.pixels_per_point) as u32;
                    // Within the strip, not the options bar's own highlights
                    let span: u32 = ((panel.max.x + 2.0) * output.pixels_per_point) as u32;
                    let highlight: [u8; 3] = context.global_style().visuals.selection.bg_fill.to_array()[..3]
                        .try_into()
                        .expect("three channels");
                    script.check_strip_pixels(row, span, highlight, session.swapchain.size, pixels);
                }
                None => script.fail("check-layout: no tool strip yet"),
            }
        }
        if let (Some(path), Some(pixels)) = (&requests.capture, captured) {
            save_capture(path, session.swapchain.size, pixels)?;
        }

        self.next_repaint = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .and_then(|viewport| Instant::now().checked_add(viewport.repaint_delay));
        if compiling {
            let soon: Instant = Instant::now() + Duration::from_millis(50);
            self.next_repaint = Some(self.next_repaint.map_or(soon, |when: Instant| when.min(soon)));
        }
        self.read_hovered_pixel();
        self.run_actions(event_loop);
        if self.script.is_some() {
            self.next_repaint = Some(Instant::now());
            if requests.quit {
                event_loop.exit();
            }
        }
        Ok(())
    }

    /// The composite's value under the pointer, for the readout (read after the frame, shown by the next).
    fn read_hovered_pixel(&mut self) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let editor: &mut Editor = &mut session.editor;
        let (Some(hover), Some(document)) = (editor.hover.as_mut(), editor.document.as_ref()) else {
            return;
        };
        let key: (u32, u32, u64) = (hover.x, hover.y, document.stack.output_key);
        if editor.hover_read == Some(key) && !hover.rgba[0].is_nan() {
            return;
        }
        let output: Option<&Texture> = document.stack.output();
        hover.rgba = match output {
            Some(texture) => texture::read_pixel(gpu, texture, hover.x, hover.y).unwrap_or([f32::NAN; 4]),
            None => [0.0; 4],
        };
        editor.hover_read = Some(key);
        session.window.request_redraw();
    }

    /// An action's outcome to the status bar (and the script log).
    fn report(&mut self, outcome: Result<Option<String>>, description: &str) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        match outcome {
            Ok(Some(message)) => {
                if let Some(script) = &mut self.script {
                    script.log(&format!("done {message}"));
                }
                session.editor.status = Some((message, false));
            }
            Ok(None) => {}
            Err(error) => {
                let message: String = format!("{error:#}");
                if let Some(script) = &mut self.script {
                    script.fail(&format!("{description}: {message}"));
                }
                session.editor.status = Some((message, true));
            }
        }
    }

    fn run_actions(&mut self, event_loop: &ActiveEventLoop) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let mut actions: VecDeque<Action> = std::mem::take(&mut session.editor.actions).into();
        let recovery_before: Option<PathBuf> =
            session.editor.document.as_ref().map(|document| document.recovery_file.clone());
        // A finished stroke becomes a history step; any other action ends the stroke in progress first
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let outcome: Result<Option<String>> = match &mut session.editor.document {
            Some(document) => document.settle_stroke(gpu, !actions.is_empty()),
            None => Ok(None),
        };
        self.report(outcome, "stroke");
        while let Some(action) = actions.pop_front() {
            let (Some(session), Some(gpu)) = (self.session.as_mut(), self.gpu.as_ref()) else {
                return;
            };
            let (action, answered): (Action, bool) = match action {
                Action::Proceed(action) => (*action, true),
                action => (action, false),
            };
            // Unsaved changes: ask first
            if !answered && action.leaves_document() && session.editor.document.as_ref().is_some_and(Document::dirty) {
                session.editor.confirm = Some(action);
                continue;
            }
            let description: String = format!("{action:?}");
            let outcome: Result<Option<String>> = match action {
                Action::Save => save_document(session, None, false),
                Action::SaveAs(path) => save_document(session, path, true),
                Action::SaveThen(then) => {
                    let saved: Result<Option<String>> = save_document(session, None, false);
                    if matches!(saved, Ok(Some(_))) {
                        actions.push_front(Action::Proceed(then));
                    }
                    saved
                }
                Action::Close => {
                    if let Some(document) = session.editor.document.take() {
                        document.close(gpu);
                    }
                    session.editor.mask_view = None;
                    Ok(Some("Closed".into()))
                }
                Action::RestoreRecovery(path) => {
                    session.editor.recoveries.retain(|recovery| recovery.path != path);
                    Document::restore(gpu, &path).map(|document: Document| {
                        let name: String = document.file_name();
                        session.editor.set_document(gpu, document);
                        Some(format!("Restored {name} from {}", file_name(&path)))
                    })
                }
                Action::DiscardRecovery(path) => {
                    session.editor.recoveries.retain(|recovery| recovery.path != path);
                    self.autosaver.delete(path.clone());
                    Ok(Some(format!("Discarded {}", file_name(&path))))
                }
                Action::Proceed(_) => Ok(None),
                Action::Open(path) => open_document(gpu, session, path),
                Action::New(width, height, start) => {
                    Document::new(gpu, width, height, start).map(|document: Document| {
                        session.editor.set_document(gpu, document);
                        Some(format!("New {width} × {height} canvas"))
                    })
                }
                Action::AddImageLayer(path) => add_image_layer(gpu, session, path),
                Action::DeleteLayer(id) => {
                    if let Some(document) = &mut session.editor.document {
                        document.stack.remove(gpu, id);
                        if document.selected == Some(id) {
                            document.selected = document.stack.layers.last().map(|layer| layer.id);
                        }
                    }
                    Ok(None)
                }
                Action::PickImageInput { layer, param, path } => pick_image_input(session, layer, param, path),
                Action::Undo | Action::Redo | Action::HistoryJump(_) | Action::Canvas(_) => {
                    edit_history(gpu, &mut session.editor, &action)
                }
                Action::AddLayer(_)
                | Action::Select { .. }
                | Action::SelectAll
                | Action::Deselect
                | Action::InvertSelection
                | Action::Fill(_)
                | Action::Clear
                | Action::Copy
                | Action::Paste
                | Action::CropToSelection
                | Action::Mask(_) => selection_action(gpu, &mut session.editor, &action),
                Action::Export(format, path) => export_document(gpu, session, format, path),
                Action::Quit => {
                    event_loop.exit();
                    Ok(None)
                }
                Action::CheckForUpdates => {
                    self.updates.look(true);
                    Ok(Some("Checking for updates…".into()))
                }
                Action::DownloadUpdate => match session.editor.update.offer.clone() {
                    Some(offer) => {
                        session.editor.update.progress = UpdateProgress::Downloading;
                        let message: String = format!("Downloading ShaderPaint {}", offer.version);
                        self.updates.in_background(move || UpdateEvent::Downloaded(update::download(&offer)));
                        Ok(Some(message))
                    }
                    None => Err(anyhow!("no update is offered")),
                },
                Action::InstallUpdate(path, kind) => {
                    // Run after the clean exit: recovery file deleted, IntelliSense worker (this exe) stopped
                    self.install = Some((path, kind));
                    event_loop.exit();
                    Ok(Some("Installing the update".into()))
                }
            };
            self.report(outcome, &description);
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        // A document that went away (closed, replaced) takes its recovery file with it
        let recovery_after: Option<PathBuf> =
            session.editor.document.as_ref().map(|document| document.recovery_file.clone());
        if let Some(previous) = recovery_before
            && recovery_after.as_ref() != Some(&previous)
        {
            self.autosaver.delete(previous);
        }
        if let Some(document) = &mut session.editor.document {
            document.history.observe(&mut document.stack);
            if !document.dirty() {
                // Saved: the recovery file has nothing more to offer
                if document.autosaved_revision != u64::MAX {
                    self.autosaver.delete(document.recovery_file.clone());
                    document.autosaved_revision = u64::MAX;
                }
            } else {
                match document.autosave_due(Instant::now()) {
                    Ok(()) => {
                        let info: RecoveryInfo = RecoveryInfo {
                            document: document.path.clone(),
                            name: document.file_name(),
                            pid: std::process::id(),
                            saved_at: project::now_seconds(),
                        };
                        let snapshot = document.stack.snapshot();
                        let history = Some(document.history.data());
                        self.autosaver.save(document.recovery_file.clone(), snapshot, document.state(), history, info);
                        document.autosaved();
                        session.editor.autosaves_requested += 1;
                    }
                    Err(Some(due)) => {
                        self.next_repaint = Some(self.next_repaint.map_or(due, |when: Instant| when.min(due)));
                    }
                    Err(None) => {}
                }
            }
        }
        while let Ok((path, outcome)) = self.autosaver.done.try_recv() {
            match outcome {
                Ok(()) => session.editor.autosaves_written += 1,
                Err(error) => {
                    session.editor.status = Some((format!("autosave to {} failed: {error}", path.display()), true))
                }
            }
        }
        session.window.set_title(&window_title(&session.editor));
        session.window.request_redraw();
    }
}

/// An update check's or download's outcome, into the editor (and the script log).
fn updated(editor: &mut Editor, script: Option<&mut Script>, event: UpdateEvent) {
    if matches!(event, UpdateEvent::Looked { .. }) {
        editor.update.checks += 1;
    }
    let said: String = match event {
        UpdateEvent::Looked { result: Ok(Some(offer)), .. } => {
            let said: String =
                format!("update offered {} ({} line(s) of notes)", offer.version, offer.notes.lines().count());
            editor.update.offer = Some(offer);
            editor.update.progress = UpdateProgress::Idle;
            editor.update.hidden = false;
            said
        }
        UpdateEvent::Looked { asked, result: Ok(None) } => {
            if asked {
                editor.status = Some((format!("ShaderPaint {VERSION} is the newest version"), false));
            }
            "update none: this build is the newest".into()
        }
        UpdateEvent::Looked { asked, result: Err(why) } => {
            // A failed start-up check bothers nobody: the build they have works
            if asked {
                editor.status = Some((format!("Could not check for updates: {why}"), true));
            }
            format!("update check failed: {why}")
        }
        UpdateEvent::Downloaded(Ok((path, kind))) => {
            editor.update.progress = UpdateProgress::Ready(path.clone(), kind);
            editor.status = Some(("The update is downloaded and its signature checked".into(), false));
            // Accepted already: on to the unsaved-changes question and the exit
            editor.actions.push(Action::InstallUpdate(path.clone(), kind));
            format!("update ready {}", path.display())
        }
        UpdateEvent::Downloaded(Err(why)) => {
            editor.status = Some((format!("The update failed: {why}"), true));
            editor.update.progress = UpdateProgress::Failed(why.clone());
            format!("update failed: {why}")
        }
    };
    match script {
        Some(script) => script.log(&said),
        None => eprintln!("{said}"),
    }
}

/// Undo, redo, history jumps and canvas operations.
fn edit_history(gpu: &Gpu, editor: &mut Editor, action: &Action) -> Result<Option<String>> {
    let document: &mut Document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
    let size: [u32; 2] = document.size();
    let message: Option<String> = match action {
        Action::Undo => {
            let label: Option<String> = undo_label(document);
            document.history.undo(gpu, &mut document.stack)?;
            label.map(|label: String| format!("Undid {label}"))
        }
        Action::Redo => {
            document.history.redo(gpu, &mut document.stack)?;
            undo_label(document).map(|label: String| format!("Redid {label}"))
        }
        Action::HistoryJump(position) => {
            document.history.jump_to(gpu, &mut document.stack, *position)?;
            Some(format!("History step {position}"))
        }
        Action::Canvas(op) => {
            document.history.apply_canvas_op(gpu, &mut document.stack, op)?;
            Some(op.label())
        }
        _ => None,
    };
    if document.size() != size {
        editor.fit_pending = true;
    }
    if document.selected.is_some_and(|id: u64| document.stack.index_of(id).is_none()) {
        document.selected = document.stack.layers.last().map(|layer| layer.id);
    }
    Ok(message)
}

/// Selection, mask and layer actions (they need the GPU).
fn selection_action(gpu: &Gpu, editor: &mut Editor, action: &Action) -> Result<Option<String>> {
    let document: &mut Document = editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
    let size: [u32; 2] = document.size();
    let message: Option<String> = match action {
        Action::AddLayer(kind) => {
            let id: u64 = crate::layers_ui::add_layer(gpu, document, *kind)?;
            // A new shader layer is limited to the active selection
            if document.stack.selection_active
                && matches!(kind, crate::layers_ui::NewLayer::Shader | crate::layers_ui::NewLayer::Blur)
            {
                let mask = selection_ui::selection_mask(document);
                document.stack.set_mask(gpu, id, Some(mask))?;
            }
            None
        }
        Action::Select { shape, mode, feather } => selection_ui::select(gpu, document, shape, *mode, *feather)?,
        Action::SelectAll => selection_ui::select_all(gpu, document)?,
        Action::Deselect => selection_ui::deselect(gpu, document)?,
        Action::InvertSelection => selection_ui::invert_selection(gpu, document)?,
        Action::Fill(color) => selection_ui::fill(gpu, document, Some(*color))?,
        Action::Clear => selection_ui::fill(gpu, document, None)?,
        Action::Copy => {
            let (image, message) = selection_ui::copy(gpu, document)?;
            editor.clipboard = Some(image);
            Some(message)
        }
        Action::Paste => {
            let image: &LinearImage = editor.clipboard.as_ref().ok_or_else(|| anyhow!("nothing copied"))?;
            selection_ui::paste(gpu, document, image)?
        }
        Action::CropToSelection => selection_ui::crop_to_selection(gpu, document)?,
        Action::Mask(command) => {
            if matches!(command, selection_ui::MaskCommand::Delete | selection_ui::MaskCommand::Apply) {
                editor.mask_view = None;
            }
            selection_ui::mask_command(gpu, document, *command)?
        }
        _ => None,
    };
    if document.size() != size {
        editor.fit_pending = true;
    }
    Ok(message)
}

/// The label of the step Undo would undo.
fn undo_label(document: &Document) -> Option<String> {
    let (labels, position) = document.history.steps();
    position.checked_sub(1).map(|index: usize| labels[index].to_string())
}

fn pick_image(session: &Session, title: &str, path: Option<PathBuf>) -> Option<PathBuf> {
    path.or_else(|| {
        rfd::FileDialog::new()
            .set_title(title)
            .add_filter("Images", &image_io::OPEN_EXTENSIONS)
            .set_parent(session.window.as_ref())
            .pick_file()
    })
}

fn add_image_layer(gpu: &Gpu, session: &mut Session, path: Option<PathBuf>) -> Result<Option<String>> {
    let Some(path) = pick_image(session, "Add image as layer", path) else {
        return Ok(None);
    };
    let document: &mut Document = session.editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
    document.add_image_layer(gpu, &path)?;
    Ok(Some(format!("Added {} as a layer", file_name(&path))))
}

fn pick_image_input(session: &mut Session, layer: u64, param: usize, path: Option<PathBuf>) -> Result<Option<String>> {
    let Some(path) = pick_image(session, "Image input", path) else {
        return Ok(None);
    };
    let document: &mut Document = session.editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
    let target = document.stack.layer_mut(layer).ok_or_else(|| anyhow!("no layer {layer}"))?;
    let effect_layer = target.effect_mut().ok_or_else(|| anyhow!("not an effect layer"))?;
    // Embedded: the project keeps the file's bytes
    *effect_layer.images.get_mut(param).ok_or_else(|| anyhow!("no parameter {param}"))? =
        ImageSource::File(FileImage::read(&path)?);
    target.changed();
    Ok(Some(format!("Image input {}", file_name(&path))))
}

/// Saves the document as a project: to its project file, or (`ask`, or none yet) where the user picks.
fn save_document(session: &mut Session, path: Option<PathBuf>, ask: bool) -> Result<Option<String>> {
    let window: Arc<Window> = session.window.clone();
    let document: &mut Document = session.editor.document.as_mut().ok_or_else(|| anyhow!("no document"))?;
    let path: PathBuf = match path.or_else(|| (!ask).then(|| document.project_path().map(Path::to_path_buf)).flatten())
    {
        Some(path) => path,
        None => {
            let stem: String = document
                .path
                .as_ref()
                .and_then(|path| path.file_stem())
                .map_or("untitled".into(), |stem| stem.to_string_lossy().into_owned());
            let mut dialog = rfd::FileDialog::new()
                .set_title("Save project")
                .add_filter("ShaderPaint project", &[project::EXTENSION])
                .set_file_name(format!("{stem}.{}", project::EXTENSION))
                .set_parent(window.as_ref());
            if let Some(folder) = document.path.as_ref().and_then(|path| path.parent()) {
                dialog = dialog.set_directory(folder);
            }
            match dialog.save_file() {
                Some(path) => path,
                None => return Ok(None),
            }
        }
    };
    let path: PathBuf = if project::is_project(&path) { path } else { path.with_extension(project::EXTENSION) };
    document.save(&path)?;
    remember(&mut session.editor, &path);
    Ok(Some(format!("Saved {}", file_name(&path))))
}

/// Puts a file opened or saved on top of File → Open Recent (the list is a convenience: a write error only shows).
fn remember(editor: &mut Editor, path: &Path) {
    if let Err(error) = editor.recent.add(path) {
        editor.status = Some((format!("Can't save the recent files list: {error:#}"), true));
    }
}

fn open_document(gpu: &Gpu, session: &mut Session, path: Option<PathBuf>) -> Result<Option<String>> {
    let path: Option<PathBuf> = path.or_else(|| {
        let mut extensions: Vec<&str> = image_io::OPEN_EXTENSIONS.to_vec();
        extensions.push(project::EXTENSION);
        rfd::FileDialog::new()
            .set_title("Open")
            .add_filter("Projects and images", &extensions)
            .set_parent(session.window.as_ref())
            .pick_file()
    });
    let Some(path) = path else {
        return Ok(None);
    };
    let document: Document = Document::open(gpu, &path)?;
    let message: String = format!("Opened {} ({})", file_name(&path), document.source);
    session.editor.set_document(gpu, document);
    remember(&mut session.editor, &path);
    Ok(Some(message))
}

fn export_document(
    gpu: &Gpu,
    session: &mut Session,
    format: ExportFormat,
    path: Option<PathBuf>,
) -> Result<Option<String>> {
    let window: Arc<Window> = session.window.clone();
    let document: &mut Document = session.editor.document.as_mut().ok_or_else(|| anyhow!("no image to export"))?;
    let path: PathBuf = match path {
        Some(path) => path,
        None => {
            let stem: String = document
                .path
                .as_ref()
                .and_then(|path| path.file_stem())
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or("untitled".into());
            let mut dialog = rfd::FileDialog::new()
                .set_title(format!("Export {}", format.label()))
                .add_filter(format.label(), &[format.extension()])
                .set_file_name(format!("{stem}.{}", format.extension()))
                .set_parent(window.as_ref());
            if let Some(folder) = document.path.as_ref().and_then(|path| path.parent()) {
                dialog = dialog.set_directory(folder);
            }
            match dialog.save_file() {
                Some(path) => path,
                None => return Ok(None),
            }
        }
    };
    document.export(gpu, &path, format)?;
    Ok(Some(format!("Exported {} as {}", file_name(&path), format.label())))
}

/// A path's file name, for the status bar (the document's full path is in its tooltip).
fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// The back buffer as an 8-bit PNG (its bytes are already sRGB-encoded).
/// `expect-pixel`: the drawn colour at the centre of an image pixel against the expected one.
fn check_probe(
    script: &mut Script,
    editor: &Editor,
    probe: &Probe,
    pixels_per_point: f32,
    size: [u32; 2],
    pixels: &[u8],
) {
    let canvas_min: egui::Vec2 =
        editor.canvas_rect.map_or(egui::Vec2::ZERO, |rect| rect.min.to_vec2()) * pixels_per_point;
    let target: egui::Pos2 = editor.view.image_to_canvas(probe.image + egui::Vec2::splat(0.5)) + canvas_min;
    let (x, y): (u32, u32) = (target.x as u32, target.y as u32);
    if x >= size[0] || y >= size[1] {
        script.fail(&format!("expect-pixel {:?}: off screen at ({x}, {y})", probe.image));
        return;
    }
    let start: usize = ((y * size[0] + x) * 4) as usize;
    let got: [u8; 3] = [pixels[start], pixels[start + 1], pixels[start + 2]];
    let close: bool = got.iter().zip(probe.rgb).all(|(got, wanted)| got.abs_diff(wanted) <= probe.tolerance);
    let line: String = format!("expect-pixel {:?} at ({x}, {y}): {got:?}, expected {:?}", probe.image, probe.rgb);
    if close { script.log(&format!("{line} ok")) } else { script.fail(&line) }
}

fn save_capture(path: &Path, size: [u32; 2], pixels: Vec<u8>) -> Result<()> {
    let image: image_rgba::Buffer =
        image_rgba::Buffer::from_raw(size[0], size[1], pixels).ok_or_else(|| anyhow!("capture size mismatch"))?;
    image.save(path).with_context(|| format!("can't write {}", path.display()))
}

/// The exe's icon resource (`build.rs`, group 1): the title bar's small size, or the taskbar's and Alt+Tab's.
fn app_icon(small: bool) -> Option<Icon> {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXICON, SM_CXSMICON};
    let size: i32 = unsafe { GetSystemMetrics(if small { SM_CXSMICON } else { SM_CXICON }) };
    Icon::from_resource(1, Some(PhysicalSize::new(size as u32, size as u32))).ok()
}

/// Whether a pointer is a pen's eraser end (or a flipped pen). winit reports pens as touches without these flags.
fn pen_eraser(pointer_id: u64) -> bool {
    use windows::Win32::UI::Input::Pointer::{GetPointerPenInfo, POINTER_PEN_INFO};
    use windows::Win32::UI::WindowsAndMessaging::{PEN_FLAG_ERASER, PEN_FLAG_INVERTED};
    let mut info: POINTER_PEN_INFO = POINTER_PEN_INFO::default();
    // Fails for touch and mouse pointers: not an eraser
    unsafe { GetPointerPenInfo(pointer_id as u32, &mut info) }.is_ok()
        && info.penFlags & (PEN_FLAG_ERASER | PEN_FLAG_INVERTED) != 0
}

mod image_rgba {
    pub type Buffer = image::ImageBuffer<image::Rgba<u8>, Vec<u8>>;
}

impl ApplicationHandler for App {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause
            && let Some(session) = &self.session
        {
            session.window.request_redraw();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.session.is_none()
            && let Err(error) = self.create_session(event_loop)
        {
            self.error = Some(error);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _window_id: WindowId, event: WindowEvent) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        match &event {
            WindowEvent::CloseRequested => {
                // Through the unsaved-changes question
                session.editor.actions.push(Action::Quit);
                session.window.request_redraw();
                return;
            }
            WindowEvent::DroppedFile(path) => session.editor.actions.push(Action::Open(Some(path.clone()))),
            WindowEvent::Touch(touch) if touch.phase == winit::event::TouchPhase::Started => {
                session.editor.brush.pen_eraser = pen_eraser(touch.id);
            }
            WindowEvent::RedrawRequested => {
                if let Err(error) = self.frame(event_loop) {
                    let lost: Option<DeviceLost> = error.downcast_ref::<DeviceLost>().cloned().or_else(|| {
                        let gpu: &Gpu = self.gpu.as_ref()?;
                        gpu.check_removed().err().and_then(|removed| removed.downcast::<DeviceLost>().ok())
                    });
                    let outcome: Result<()> = match lost {
                        Some(lost) => self.recover(lost),
                        None => Err(error),
                    };
                    if let Err(error) = outcome {
                        self.error = Some(error);
                        event_loop.exit();
                    }
                }
                return;
            }
            _ => {}
        }
        let response: egui_winit::EventResponse = session.egui_state.on_window_event(&session.window, &event);
        if response.repaint || !session.editor.actions.is_empty() {
            session.window.request_redraw();
        }
    }

    /// An update thread reported: the next frame picks it up.
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        if let Some(session) = &self.session {
            session.window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.next_repaint {
            Some(when) if when <= Instant::now() => {
                if let Some(session) = &self.session {
                    session.window.request_redraw();
                }
                self.next_repaint = None;
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(when) => event_loop
                .set_control_flow(ControlFlow::WaitUntil(when.min(Instant::now() + Duration::from_secs(3600)))),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

fn run() -> Result<bool> {
    // The IntelliSense worker: no window, no GPU
    if std::env::args().nth(1).as_deref() == Some(shaderpaint_core::language::WORKER_FLAG) {
        worker::run_worker()?;
        return Ok(false);
    }
    let mut options: Options = parse_options()?;
    let script: Option<Script> = options.script.take().map(|path: PathBuf| Script::load(&path)).transpose()?;
    // `--script <file> --check`: the script parses (no window, no GPU)
    if options.check {
        return Ok(false);
    }
    let gpu: Gpu = Gpu::new(options.adapter)?;
    let event_loop: EventLoop<()> = EventLoop::new()?;
    let (sender, receiver): (Sender<UpdateEvent>, Receiver<UpdateEvent>) = std::sync::mpsc::channel();
    let updates: Updates = Updates { sender, receiver, proxy: event_loop.create_proxy() };
    // A scripted run looks only when given a test manifest: tests never ask the real endpoint
    if update::asks() && (script.is_none() || update::test_manifest().is_some()) {
        updates.look(false);
    }
    let mut app: App = App {
        gpu: Some(gpu),
        autosaver: Autosaver::new(),
        tiles: TileBudget { tiles: 64, waiting: None },
        compiler: Compiler::new(),
        options,
        script,
        session: None,
        next_repaint: None,
        error: None,
        updates,
        install: None,
    };
    event_loop.run_app(&mut app)?;
    if let (Some(mut session), Some(gpu)) = (app.session.take(), app.gpu.as_ref()) {
        gpu.wait_idle()?;
        session.renderer.destroy(gpu);
        if let Some(document) = session.editor.document.take() {
            // A clean exit: nothing to recover
            app.autosaver.delete(document.recovery_file.clone());
            document.close(gpu);
        }
        gpu.wait_idle()?;
    }
    app.autosaver.finish();
    if app.error.is_none()
        && let Some((path, kind)) = app.install.take()
    {
        let said: String = update::run_installer(&path, kind).map_err(|why| anyhow!(why))?;
        match &mut app.script {
            Some(script) => script.log(&format!("update {said}")),
            None => eprintln!("{said}"),
        }
    }
    if let Some(error) = app.error {
        if let Some(script) = &mut app.script {
            script.fail(&format!("{error:#}"));
        }
        return Err(error);
    }
    Ok(app.script.is_some_and(|script: Script| script.failed))
}

fn main() {
    match run() {
        Ok(false) => {}
        Ok(true) => std::process::exit(1),
        Err(error) => {
            eprintln!("ShaderPaint: {error:#}");
            std::process::exit(2);
        }
    }
}
