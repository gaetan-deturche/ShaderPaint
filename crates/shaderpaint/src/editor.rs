//! The editor's UI: menu bar, status bar and the docked panels (canvas, layers, effect, history).

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Key, KeyboardShortcut, Modifiers, MouseWheelUnit, PointerButton, Pos2, Rect, Sense, Ui, Vec2};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};
use shaderpaint_core::gpu::Gpu;
use shaderpaint_core::image_io::ExportFormat;
use windows::Win32::Graphics::Direct3D12::D3D12_GPU_DESCRIPTOR_HANDLE;

use crate::brush_ui::{self, BrushState};
use crate::canvas::{self, CanvasDraw, CanvasPipeline, CanvasView};
use crate::document::Document;
use crate::effect_ui::EffectPanel;
use crate::icons::{self, Icon};
use crate::image_ops_ui::{self, CropTool, Dialog};
use crate::layers_ui::NewLayer;
use crate::selection_ui::{MaskCommand, Tool, ToolState};
use shaderpaint_core::canvas_ops::CanvasOp;
use shaderpaint_core::image_io::LinearImage;
use shaderpaint_core::language::LanguageClient;
use shaderpaint_core::mask::{SelectionMode, Shape};
use shaderpaint_core::project::{self, Recovery};
use shaderpaint_core::recent::RecentFiles;
use shaderpaint_core::settings::Settings;

use crate::new_ui::{self, NewDialog, NewStart};
use shaderpaint_core::update::{Installer, Offer};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Tab {
    Canvas,
    Layers,
    Effect,
    History,
}

/// Work done after the UI pass, with the GPU at hand. `None` paths ask with a file dialog.
#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    Open(Option<PathBuf>),
    New(u32, u32, NewStart),
    AddImageLayer(Option<PathBuf>),
    DeleteLayer(u64),
    /// An image parameter reading a file.
    PickImageInput {
        layer: u64,
        param: usize,
        path: Option<PathBuf>,
    },
    Export(ExportFormat, Option<PathBuf>),
    Undo,
    Redo,
    /// Undo or redo until this many steps are applied.
    HistoryJump(usize),
    Canvas(CanvasOp),
    AddLayer(NewLayer),
    Select {
        shape: Shape,
        mode: SelectionMode,
        feather: f32,
    },
    SelectAll,
    Deselect,
    InvertSelection,
    /// Fill the selection with a colour (straight linear RGBA); Clear = transparent / mask 0.
    Fill([f32; 4]),
    Clear,
    Copy,
    Paste,
    CropToSelection,
    Mask(MaskCommand),
    /// Save to the project file (asks for one the first time).
    Save,
    SaveAs(Option<PathBuf>),
    Close,
    Quit,
    /// Run the action without asking about unsaved changes (the user answered).
    Proceed(Box<Action>),
    /// Save, then (if it saved) run the action.
    SaveThen(Box<Action>),
    RestoreRecovery(PathBuf),
    DiscardRecovery(PathBuf),
    CheckForUpdates,
    /// Fetch and verify the offered build (the user accepted it).
    DownloadUpdate,
    /// Close down cleanly, then run the verified installer.
    InstallUpdate(PathBuf, Installer),
}

impl Action {
    /// Whether it replaces or closes the document (unsaved changes are asked about first).
    pub fn leaves_document(&self) -> bool {
        matches!(
            self,
            Action::Open(_)
                | Action::New(..)
                | Action::Close
                | Action::Quit
                | Action::RestoreRecovery(_)
                | Action::InstallUpdate(..)
        )
    }
}

/// GPU descriptor handles of shader-visible slots (the heap's start and stride).
#[derive(Clone, Copy, Debug)]
pub struct SrvHandles {
    pub start: u64,
    pub increment: u64,
}

impl SrvHandles {
    pub fn handle(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.start + slot as u64 * self.increment }
    }
}

/// The tool strip: square buttons with an equal margin on both sides (the panel's width includes its margins and
/// its separator line).
pub const STRIP_BUTTON: f32 = 32.0;
const STRIP_MARGIN: i8 = 4;
const OPTIONS_BAR_HEIGHT: f32 = 30.0;

/// Points per wheel "line" when the wheel reports pixels (touchpads), as egui-winit's line scroll.
const POINTS_PER_NOTCH: f32 = 50.0;
pub const MIN_EXPOSURE: f32 = -10.0;
pub const MAX_EXPOSURE: f32 = 10.0;

const OPEN_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::O);
const NEW_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::N);
const SAVE_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::S);
const SAVE_AS_SHORTCUT: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers { shift: true, ..Modifiers::COMMAND }, Key::S);
const FIT_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Num0);
const ACTUAL_SIZE_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Num1);
/// Ctrl+2 shows every channel; Ctrl+3..6 act like clicking R, G, B, A in the options bar.
const ALL_CHANNELS_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Num2);
const CHANNELS: [(u32, &str, &str, Key); 4] = [
    (0b0001, "R", "red", Key::Num3),
    (0b0010, "G", "green", Key::Num4),
    (0b0100, "B", "blue", Key::Num5),
    (0b1000, "A", "alpha", Key::Num6),
];
const UNDO_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Z);
const REDO_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Y);
const REDO_SHIFT_SHORTCUT: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers { shift: true, ..Modifiers::COMMAND }, Key::Z);

/// The pixel under the pointer.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Hover {
    pub x: u32,
    pub y: u32,
    pub rgba: [f32; 4],
}

pub struct Editor {
    pub document: Option<Document>,
    /// The composite to draw (its SRV), set by the app after compositing.
    pub canvas_image: Option<D3D12_GPU_DESCRIPTOR_HANDLE>,
    pub effect_panel: EffectPanel,
    /// The crop tool, while cropping.
    pub crop: Option<CropTool>,
    pub tools: ToolState,
    pub brush: BrushState,
    last_tool: Tool,
    crop_was_open: bool,
    /// What Copy put aside, for Paste.
    pub clipboard: Option<LinearImage>,
    /// Show this layer's mask alone on the canvas.
    pub mask_view: Option<u64>,
    pub srv_handles: SrvHandles,
    started: std::time::Instant,
    pub dialog: Option<Dialog>,
    /// The History panel's rows (Start first), from the last frame.
    pub history_rows: Vec<Rect>,
    /// IntelliSense for the code editor (None: the worker can't be started).
    pub language: Option<LanguageClient>,
    pub view: CanvasView,
    /// View exposure in EV: display only, the pixels are never changed or clamped.
    pub exposure: f32,
    /// Channels the canvas shows (`canvas::ALL_CHANNELS` bits), display only; kept across documents.
    pub channels: u32,
    /// Fit the view once the canvas size is known (after opening).
    pub fit_pending: bool,
    /// The canvas panel's rect in points, from the last frame.
    pub canvas_rect: Option<Rect>,
    /// The options bar's tool options and display controls rects, from the last frame (layout checks).
    pub options_layout: Option<(Rect, Rect)>,
    /// The tool strip's panel rect and its buttons' rects, from the last frame (layout checks).
    pub strip_layout: Option<(Rect, Vec<Rect>)>,
    pub hover: Option<Hover>,
    /// (x, y, composite key) of the last pixel read back for `hover`.
    pub hover_read: Option<(u32, u32, u64)>,
    /// The last result or error shown in the status bar.
    pub status: Option<(String, bool)>,
    pub actions: Vec<Action>,
    pub adapter_name: String,
    /// None while the GPU is being replaced (a lost device).
    canvas_pipeline: Option<Arc<CanvasPipeline>>,
    pub canvas_size_px: Vec2,
    /// A message shown in a window until dismissed (a lost and recovered GPU).
    pub alert: Option<(String, String)>,
    /// `--script`'s `lose-device`: the app removes the device after this frame's submissions.
    /// Some(None): now; Some(Some(id)): once that layer's effect runs on the GPU.
    pub simulate_loss: Option<Option<u64>>,
    /// An action waiting for the user's answer about unsaved changes.
    pub confirm: Option<Action>,
    /// Recovery files from a session that didn't close cleanly, offered at startup.
    pub recoveries: Vec<Recovery>,
    /// File → Open Recent (newest first).
    pub recent: RecentFiles,
    /// The per-user settings (the New dialog's last values).
    pub settings: Settings,
    /// File → New…'s dialog, while open.
    pub new_dialog: Option<NewDialog>,
    /// Autosaves requested and written so far (scripts wait on them).
    pub autosaves_requested: u64,
    pub autosaves_written: u64,
    pub update: UpdateState,
    /// Help → About is open.
    about: bool,
    /// Compiles, composite tiles or GPU work still running this frame (set by the app; scripts settle on it).
    pub busy: bool,
}

/// A newer build on offer and how far taking it got.
#[derive(Default)]
pub struct UpdateState {
    pub offer: Option<Offer>,
    /// Update checks answered so far (scripts wait on them).
    pub checks: u32,
    pub progress: UpdateProgress,
    /// "Later": not shown again this session.
    pub hidden: bool,
}

#[derive(Default, Clone, PartialEq, Debug)]
pub enum UpdateProgress {
    #[default]
    Idle,
    Downloading,
    /// Verified and written: waiting for the unsaved-changes answer.
    Ready(PathBuf, Installer),
    Failed(String),
}

pub fn default_dock() -> DockState<Tab> {
    let mut dock: DockState<Tab> = DockState::new(vec![Tab::Canvas]);
    let surface = dock.main_surface_mut();
    let [canvas, layers] = surface.split_right(NodeIndex::root(), 0.74, vec![Tab::Layers]);
    surface.split_below(canvas, 0.55, vec![Tab::Effect]);
    surface.split_below(layers, 0.6, vec![Tab::History]);
    dock
}

/// The document's file, size and layers, for the status bar's tooltip.
fn document_info(document: &Document) -> String {
    let path: String = document.path.as_ref().map_or("not saved yet".into(), |path| path.display().to_string());
    format!(
        "{path}\n{} × {}, {}\n{} layer(s), {} GPU dispatches so far",
        document.stack.width,
        document.stack.height,
        document.source,
        document.stack.layers.len(),
        document.stack.dispatches
    )
}

fn format_rgba(rgba: [f32; 4]) -> String {
    format!("{:.4}  {:.4}  {:.4}  {:.4}", rgba[0], rgba[1], rgba[2], rgba[3])
}

impl Editor {
    pub fn new(canvas_pipeline: Arc<CanvasPipeline>, adapter_name: String, srv_handles: SrvHandles) -> Editor {
        Editor {
            document: None,
            canvas_image: None,
            effect_panel: EffectPanel::default(),
            crop: None,
            tools: ToolState::default(),
            brush: BrushState::default(),
            last_tool: Tool::Hand,
            crop_was_open: false,
            clipboard: None,
            mask_view: None,
            srv_handles,
            started: std::time::Instant::now(),
            dialog: None,
            history_rows: Vec::new(),
            language: LanguageClient::for_this_exe().ok(),
            view: CanvasView::default(),
            exposure: 0.0,
            channels: canvas::ALL_CHANNELS,
            fit_pending: false,
            canvas_rect: None,
            options_layout: None,
            strip_layout: None,
            hover: None,
            hover_read: None,
            status: None,
            actions: Vec::new(),
            adapter_name,
            canvas_pipeline: Some(canvas_pipeline),
            canvas_size_px: Vec2::ZERO,
            alert: None,
            simulate_loss: None,
            confirm: None,
            recoveries: Vec::new(),
            recent: RecentFiles::load_default(),
            settings: Settings::load_default(),
            new_dialog: None,
            autosaves_requested: 0,
            autosaves_written: 0,
            update: UpdateState::default(),
            about: false,
            busy: false,
        }
    }

    /// The update offer, until accepted or put off.
    fn update_window(&mut self, ctx: &egui::Context) {
        let Some(offer) = &self.update.offer else {
            return;
        };
        if self.update.hidden {
            return;
        }
        let mut chosen: Option<Action> = None;
        let mut later: bool = false;
        egui::Window::new("Update available")
            .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -36.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui: &mut Ui| {
                ui.label(format!("ShaderPaint {} is available (this is {}).", offer.version, crate::VERSION));
                if !offer.notes.trim().is_empty() {
                    egui::CollapsingHeader::new("What's new").show(ui, |ui: &mut Ui| {
                        egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui: &mut Ui| {
                            ui.label(offer.notes.trim());
                        });
                    });
                }
                if let UpdateProgress::Failed(why) = &self.update.progress {
                    ui.colored_label(ui.visuals().error_fg_color, format!("The update failed: {why}"));
                }
                ui.horizontal(|ui: &mut Ui| match &self.update.progress {
                    UpdateProgress::Downloading => {
                        ui.spinner();
                        ui.label("Downloading…");
                    }
                    UpdateProgress::Ready(path, kind) => {
                        if ui.button("Install and restart").clicked() {
                            chosen = Some(Action::InstallUpdate(path.clone(), *kind));
                        }
                        later = ui.button("Later").clicked();
                    }
                    UpdateProgress::Idle | UpdateProgress::Failed(_) => {
                        if ui.button("Update and restart").clicked() {
                            chosen = Some(Action::DownloadUpdate);
                        }
                        later = ui.button("Later").clicked();
                    }
                });
            });
        self.update.hidden = later;
        if let Some(action) = chosen {
            self.actions.push(action);
        }
    }

    /// The unsaved-changes question and the recovery offer.
    fn file_windows(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.confirm {
            let name: String = self.document.as_ref().map_or_else(String::new, Document::file_name);
            let mut answer: Option<Option<Action>> = None;
            egui::Window::new("Unsaved changes").collapsible(false).resizable(false).show(ctx, |ui: &mut Ui| {
                ui.label(format!("Save the changes to {name}?"));
                ui.horizontal(|ui: &mut Ui| {
                    if ui.button("Save").clicked() {
                        answer = Some(Some(Action::SaveThen(Box::new(pending.clone()))));
                    }
                    if ui.button("Don't save").clicked() {
                        answer = Some(Some(Action::Proceed(Box::new(pending.clone()))));
                    }
                    if ui.button("Cancel").clicked() {
                        answer = Some(None);
                    }
                });
            });
            if let Some(answer) = answer {
                self.answer_confirm(
                    answer.is_some(),
                    answer.is_some_and(|action| matches!(action, Action::SaveThen(_))),
                );
            }
        }
        if !self.recoveries.is_empty() {
            let mut chosen: Option<Action> = None;
            egui::Window::new("Recovered work").collapsible(false).show(ctx, |ui: &mut Ui| {
                ui.label("ShaderPaint didn't close cleanly. Autosaved work:");
                for recovery in &self.recoveries {
                    let document: String =
                        recovery.info.document.as_ref().map_or("never saved".into(), |path| path.display().to_string());
                    let age: u64 = project::now_seconds().saturating_sub(recovery.info.saved_at);
                    ui.horizontal(|ui: &mut Ui| {
                        ui.label(format!("{} ({document}), autosaved {} min ago", recovery.info.name, age / 60));
                        if ui.button("Restore").clicked() {
                            chosen = Some(Action::RestoreRecovery(recovery.path.clone()));
                        }
                        if ui.button("Discard").clicked() {
                            chosen = Some(Action::DiscardRecovery(recovery.path.clone()));
                        }
                    });
                }
            });
            if let Some(action) = chosen {
                self.actions.push(action);
            }
        }
    }

    /// Answers the unsaved-changes question: go on (saving first or not) or cancel.
    pub fn answer_confirm(&mut self, proceed: bool, save: bool) {
        if let Some(pending) = self.confirm.take()
            && proceed
        {
            self.actions.push(if save {
                Action::SaveThen(Box::new(pending))
            } else {
                Action::Proceed(Box::new(pending))
            });
        }
    }

    /// Lets go of everything on the GPU (the device is lost and must be released).
    pub fn release_gpu(&mut self) {
        self.canvas_pipeline = None;
        self.canvas_image = None;
        self.hover_read = None;
    }

    /// The GPU objects of a new device.
    pub fn set_gpu(&mut self, canvas_pipeline: Arc<CanvasPipeline>, srv_handles: SrvHandles, adapter_name: String) {
        self.canvas_pipeline = Some(canvas_pipeline);
        self.srv_handles = srv_handles;
        self.adapter_name = adapter_name;
    }

    pub fn set_document(&mut self, gpu: &Gpu, document: Document) {
        if let Some(previous) = self.document.replace(document) {
            previous.close(gpu);
        }
        self.fit_pending = true;
        self.hover = None;
    }

    pub fn fit(&mut self) {
        if let Some(document) = &self.document {
            self.view = CanvasView::fit(document.size(), self.canvas_size_px, f32::INFINITY);
        }
    }

    pub fn actual_size(&mut self) {
        if let Some(document) = &self.document {
            self.view = CanvasView::centred(document.size(), self.canvas_size_px, 1.0);
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, dock: &mut DockState<Tab>) {
        if ui.input_mut(|input| input.consume_shortcut(&OPEN_SHORTCUT)) {
            self.actions.push(Action::Open(None));
        }
        if self.document.is_some() && ui.input_mut(|input| input.consume_shortcut(&SAVE_AS_SHORTCUT)) {
            self.actions.push(Action::SaveAs(None));
        }
        if self.document.is_some() && ui.input_mut(|input| input.consume_shortcut(&SAVE_SHORTCUT)) {
            self.actions.push(Action::Save);
        }
        self.file_windows(ui.ctx());
        self.update_window(ui.ctx());
        if ui.input_mut(|input| input.consume_shortcut(&NEW_SHORTCUT)) {
            self.open_new_dialog();
        }
        if let Some(chosen) = new_ui::new_dialog_window(ui.ctx(), &mut self.new_dialog, &mut self.actions) {
            self.settings.new_width = chosen.width;
            self.settings.new_height = chosen.height;
            self.settings.new_start = chosen.start.key().into();
            if let Err(error) = self.settings.save_default() {
                self.status = Some((format!("Can't save the settings: {error:#}"), true));
            }
        }
        if ui.input_mut(|input| input.consume_shortcut(&FIT_SHORTCUT)) {
            self.fit();
        }
        if ui.input_mut(|input| input.consume_shortcut(&ACTUAL_SIZE_SHORTCUT)) {
            self.actual_size();
        }
        if ui.input_mut(|input| input.consume_shortcut(&ALL_CHANNELS_SHORTCUT)) {
            self.channels = canvas::ALL_CHANNELS;
        }
        for (bit, _, _, key) in CHANNELS {
            if ui.input_mut(|input| input.consume_key(Modifiers::COMMAND, key)) {
                self.channels = canvas::click_channel(self.channels, bit);
            }
        }
        // A focused text field keeps Ctrl+Z for its own undo
        if !ui.ctx().egui_wants_keyboard_input() {
            if ui.input_mut(|input| {
                input.consume_shortcut(&REDO_SHIFT_SHORTCUT) || input.consume_shortcut(&REDO_SHORTCUT)
            }) {
                self.actions.push(Action::Redo);
            }
            if ui.input_mut(|input| input.consume_shortcut(&UNDO_SHORTCUT)) {
                self.actions.push(Action::Undo);
            }
            if self.crop.is_some() && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                if let Some(op) = self.crop.as_ref().and_then(CropTool::op) {
                    self.actions.push(Action::Canvas(op));
                }
                self.crop = None;
            }
            if self.crop.is_some() && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.crop = None;
                self.tools.tool = Tool::Hand;
            }
            if self.tools.polygon_open() && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                self.tools.close_polygon(&mut self.actions);
            }
            for key in [Key::H, Key::M, Key::L, Key::C, Key::B, Key::E] {
                if let Some(tool) = Tool::for_key(key, self.tools.tool)
                    && ui.input_mut(|input| input.consume_key(Modifiers::NONE, key))
                {
                    self.tools.choose(tool);
                }
            }
            let shortcuts: [(KeyboardShortcut, Action); 7] = [
                (
                    KeyboardShortcut::new(Modifiers { shift: true, ..Modifiers::COMMAND }, Key::I),
                    Action::InvertSelection,
                ),
                (KeyboardShortcut::new(Modifiers::COMMAND, Key::A), Action::SelectAll),
                (KeyboardShortcut::new(Modifiers::COMMAND, Key::D), Action::Deselect),
                (KeyboardShortcut::new(Modifiers::COMMAND, Key::C), Action::Copy),
                (KeyboardShortcut::new(Modifiers::COMMAND, Key::V), Action::Paste),
                (KeyboardShortcut::new(Modifiers::NONE, Key::Delete), Action::Clear),
                (KeyboardShortcut::new(Modifiers::NONE, Key::Backspace), Action::Clear),
            ];
            for (shortcut, action) in shortcuts {
                if self.document.is_some() && ui.input_mut(|input| input.consume_shortcut(&shortcut)) {
                    self.actions.push(action);
                }
            }
        }
        // The crop tool lives while the Crop tool is chosen (the toolbar, the Image menu, Enter and Esc all switch)
        if self.tools.tool != self.last_tool {
            if self.last_tool == Tool::Crop {
                self.crop = None;
            }
            if self.tools.tool == Tool::Crop {
                let size: Option<[u32; 2]> = self.document.as_ref().map(Document::size);
                self.crop = size.map(|[width, height]| CropTool::full(width, height));
            }
        } else if self.crop.is_some() && !self.crop_was_open {
            self.tools.tool = Tool::Crop;
        } else if self.crop.is_none() && self.tools.tool == Tool::Crop {
            self.tools.tool = Tool::Hand;
        }
        self.last_tool = self.tools.tool;
        self.crop_was_open = self.crop.is_some();
        if let Some(document) = &self.document {
            image_ops_ui::dialog_window(ui.ctx(), &mut self.dialog, document.size(), &mut self.actions);
        }
        if let Some((title, text)) = &self.alert {
            let mut open: bool = true;
            let mut dismissed: bool = false;
            egui::Window::new(title.as_str()).collapsible(false).open(&mut open).show(ui.ctx(), |ui: &mut Ui| {
                ui.label(text.as_str());
                dismissed = ui.button("OK").clicked();
            });
            if !open || dismissed {
                self.alert = None;
            }
        }
        self.about_window(ui.ctx());
        egui::Panel::top("menu").show(ui, |ui: &mut Ui| {
            egui::MenuBar::new().ui(ui, |ui: &mut Ui| self.menus(ui));
        });
        egui::Panel::bottom("status").show(ui, |ui: &mut Ui| self.status_bar(ui));
        egui::CentralPanel::no_frame().show(ui, |ui: &mut Ui| {
            DockArea::new(dock)
                .show_close_buttons(false)
                .show_leaf_close_all_buttons(false)
                .show_leaf_collapse_buttons(false)
                .show_inside(ui, self);
        });
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        let mut open: bool = self.about;
        egui::Window::new("About ShaderPaint").collapsible(false).resizable(false).open(&mut open).show(
            ctx,
            |ui: &mut Ui| {
                ui.strong(format!("ShaderPaint {}", crate::VERSION));
                ui.label("An image editor whose operations are HLSL shaders.");
                ui.label(format!("GPU: {}", self.adapter_name));
                ui.separator();
                ui.label(
                    "Icons: Lucide (lucide.dev), ISC licence, with an MIT notice for the icons derived from \
                     Feather: LUCIDE-LICENSE.txt, next to shaderpaint.exe.",
                );
                ui.label(
                    "Shader compiler: Microsoft DirectX Shader Compiler (DXC): DXC-LICENSE-MS.txt, next to \
                     shaderpaint.exe.",
                );
            },
        );
        self.about = open;
    }

    /// File → New…: the dialog with the last values used.
    pub fn open_new_dialog(&mut self) {
        self.new_dialog = Some(NewDialog::from_settings(&self.settings));
    }

    /// Files newest first (a missing one disabled), Clear Recent. Opening one is File → Open with that path.
    fn recent_menu(&mut self, ui: &mut Ui) {
        if self.recent.files.is_empty() {
            ui.add_enabled(false, egui::Button::new("No recent files"));
            return;
        }
        for (index, path) in self.recent.files.iter().enumerate() {
            let name: String =
                path.file_name().map_or(path.display().to_string(), |name| name.to_string_lossy().into());
            let exists: bool = path.exists();
            let label: String = format!("{}  {name}{}", index + 1, if exists { "" } else { " (missing)" });
            let tip: String = path.display().to_string();
            let response: egui::Response =
                ui.add_enabled(exists, egui::Button::new(label)).on_hover_text(&tip).on_disabled_hover_text(&tip);
            if response.clicked() {
                self.actions.push(Action::Open(Some(path.clone())));
            }
        }
        ui.separator();
        if ui.button("Clear Recent").clicked()
            && let Err(error) = self.recent.clear()
        {
            self.status = Some((format!("Can't save the recent files list: {error:#}"), true));
        }
    }

    fn menus(&mut self, ui: &mut Ui) {
        let has_document: bool = self.document.is_some();
        ui.menu_button("File", |ui: &mut Ui| {
            if ui.add(egui::Button::new("Open…").shortcut_text(ui.ctx().format_shortcut(&OPEN_SHORTCUT))).clicked() {
                self.actions.push(Action::Open(None));
            }
            ui.menu_button("Open Recent", |ui: &mut Ui| self.recent_menu(ui));
            if ui.add(egui::Button::new("New…").shortcut_text(ui.ctx().format_shortcut(&NEW_SHORTCUT))).clicked() {
                self.open_new_dialog();
            }
            let save = egui::Button::new("Save").shortcut_text(ui.ctx().format_shortcut(&SAVE_SHORTCUT));
            if ui.add_enabled(has_document, save).clicked() {
                self.actions.push(Action::Save);
            }
            let save_as = egui::Button::new("Save as…").shortcut_text(ui.ctx().format_shortcut(&SAVE_AS_SHORTCUT));
            if ui.add_enabled(has_document, save_as).clicked() {
                self.actions.push(Action::SaveAs(None));
            }
            if ui.add_enabled(has_document, egui::Button::new("Close")).clicked() {
                self.actions.push(Action::Close);
            }
            ui.separator();
            if ui.add_enabled(has_document, egui::Button::new("Add image as layer…")).clicked() {
                self.actions.push(Action::AddImageLayer(None));
            }
            ui.add_enabled_ui(has_document, |ui: &mut Ui| {
                ui.menu_button("Export", |ui: &mut Ui| {
                    for format in ExportFormat::ALL {
                        if ui.button(format.label()).clicked() {
                            self.actions.push(Action::Export(format, None));
                        }
                    }
                });
            });
            ui.separator();
            if ui.button("Quit").clicked() {
                self.actions.push(Action::Quit);
            }
        });
        ui.menu_button("Edit", |ui: &mut Ui| {
            let (undo, redo): (Option<String>, Option<String>) = match &self.document {
                Some(document) => {
                    let (labels, position) = document.history.steps();
                    (
                        position.checked_sub(1).map(|index: usize| labels[index].to_string()),
                        labels.get(position).map(|label: &&str| label.to_string()),
                    )
                }
                None => (None, None),
            };
            let undo_text: String = undo.as_ref().map_or("Undo".into(), |label: &String| format!("Undo {label}"));
            let undo_button = egui::Button::new(undo_text).shortcut_text(ui.ctx().format_shortcut(&UNDO_SHORTCUT));
            if ui.add_enabled(undo.is_some(), undo_button).clicked() {
                self.actions.push(Action::Undo);
            }
            let redo_text: String = redo.as_ref().map_or("Redo".into(), |label: &String| format!("Redo {label}"));
            let redo_button = egui::Button::new(redo_text).shortcut_text(ui.ctx().format_shortcut(&REDO_SHORTCUT));
            if ui.add_enabled(redo.is_some(), redo_button).clicked() {
                self.actions.push(Action::Redo);
            }
        });
        ui.menu_button("Select", |ui: &mut Ui| {
            let has_selection: bool = self.document.as_ref().is_some_and(|document| document.stack.selection_active);
            for (label, shortcut, action, enabled) in [
                ("Select all", "Ctrl+A", Action::SelectAll, has_document),
                ("Deselect", "Ctrl+D", Action::Deselect, has_selection),
                ("Invert selection", "Ctrl+Shift+I", Action::InvertSelection, has_document),
                ("Crop to selection", "", Action::CropToSelection, has_selection),
            ] {
                if ui.add_enabled(enabled, egui::Button::new(label).shortcut_text(shortcut)).clicked() {
                    self.actions.push(action);
                }
            }
            ui.separator();
            let [red, green, blue] = self.brush.settings.color;
            for (label, shortcut, action) in [
                ("Fill with the brush colour", "", Action::Fill([red, green, blue, 1.0])),
                ("Fill with white", "", Action::Fill([1.0; 4])),
                ("Fill with black", "", Action::Fill([0.0, 0.0, 0.0, 1.0])),
                ("Clear", "Delete", Action::Clear),
                ("Copy", "Ctrl+C", Action::Copy),
                ("Paste as layer", "Ctrl+V", Action::Paste),
            ] {
                if ui.add_enabled(has_document, egui::Button::new(label).shortcut_text(shortcut)).clicked() {
                    self.actions.push(action);
                }
            }
        });
        ui.menu_button("Image", |ui: &mut Ui| {
            let size: Option<[u32; 2]> = self.document.as_ref().map(Document::size);
            image_ops_ui::image_menu(ui, size, &mut self.crop, &mut self.dialog, &mut self.actions);
        });
        ui.menu_button("View", |ui: &mut Ui| {
            let fit = egui::Button::new("Fit to window").shortcut_text(ui.ctx().format_shortcut(&FIT_SHORTCUT));
            if ui.add_enabled(has_document, fit).clicked() {
                self.fit();
            }
            let actual = egui::Button::new("Actual pixels (100%)")
                .shortcut_text(ui.ctx().format_shortcut(&ACTUAL_SIZE_SHORTCUT));
            if ui.add_enabled(has_document, actual).clicked() {
                self.actual_size();
            }
            if ui.button("Reset exposure").clicked() {
                self.exposure = 0.0;
            }
            let all =
                egui::Button::new("Show all channels").shortcut_text(ui.ctx().format_shortcut(&ALL_CHANNELS_SHORTCUT));
            if ui.add(all).clicked() {
                self.channels = canvas::ALL_CHANNELS;
            }
        });
        ui.menu_button("Help", |ui: &mut Ui| {
            if ui.button("Check for updates").clicked() {
                self.actions.push(Action::CheckForUpdates);
            }
            if ui.button("About ShaderPaint").clicked() {
                self.about = true;
            }
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui: &mut Ui| {
            if let Some(hover) = &self.hover {
                ui.monospace(format!("{:>5}, {:<5} {}", hover.x, hover.y, format_rgba(hover.rgba)))
                    .on_hover_text("x, y · the composite's linear R G B A");
            }
            if let Some((message, is_error)) = &self.status {
                let color: egui::Color32 =
                    if *is_error { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                let response: egui::Response = ui.colored_label(color, message);
                if let Some(document) = &self.document {
                    response.on_hover_text(document_info(document));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui: &mut Ui| {
                ui.label(icons::text(Icon::Cpu).color(ui.visuals().weak_text_color()))
                    .on_hover_text(format!("GPU: {}", self.adapter_name));
            });
        });
    }

    /// R G B A toggles: display only, the readout keeps all four values. Laid out right to left.
    fn channel_toggles(&mut self, ui: &mut Ui) {
        let mut spacing: egui::Vec2 = ui.spacing().item_spacing;
        spacing.x = 1.0;
        ui.scope(|ui: &mut Ui| {
            ui.spacing_mut().item_spacing = spacing;
            self.channel_buttons(ui);
        });
    }

    fn channel_buttons(&mut self, ui: &mut Ui) {
        for (bit, letter, name, key) in CHANNELS.iter().rev() {
            let shown: bool = self.channels & bit != 0;
            let tip: String = format!(
                "Show the {name} channel ({}). From all channels: only {name}; \
                 again: all channels; otherwise adds or removes it. One channel shows as grey. Display only.",
                ui.ctx().format_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, *key))
            );
            let text: egui::RichText = egui::RichText::new(*letter).monospace();
            if ui
                .add(egui::Button::selectable(shown && self.channels != canvas::ALL_CHANNELS, text))
                .on_hover_text(tip)
                .clicked()
            {
                self.channels = canvas::click_channel(self.channels, *bit);
            }
        }
    }

    /// The canvas's display controls (view only, any tool): exposure, channels, zoom. Laid out right to left.
    fn display_controls(&mut self, ui: &mut Ui) {
        let has_document: bool = self.document.is_some();
        let actual = format!("Actual pixels, 100% ({})", ui.ctx().format_shortcut(&ACTUAL_SIZE_SHORTCUT));
        if ui.add_enabled(has_document, egui::Button::new("1:1")).on_hover_text(actual).clicked() {
            self.actual_size();
        }
        let fit = format!("Fit to window ({})", ui.ctx().format_shortcut(&FIT_SHORTCUT));
        if ui.add_enabled(has_document, egui::Button::new("Fit")).on_hover_text(fit).clicked() {
            self.fit();
        }
        let zoom: String = if has_document { format!("{:.0}%", self.view.zoom * 100.0) } else { "–".into() };
        ui.add_sized([44.0, ui.available_height()], egui::Label::new(zoom))
            .on_hover_text("Zoom: the wheel zooms at the pointer");
        ui.separator();
        self.channel_toggles(ui);
        ui.separator();
        let exposure: &str = "View exposure in stops: display only, the pixels never change. Right-click resets it.";
        let field: egui::Response = ui
            .add(
                egui::DragValue::new(&mut self.exposure)
                    .range(MIN_EXPOSURE..=MAX_EXPOSURE)
                    .speed(0.05)
                    .fixed_decimals(1),
            )
            .on_hover_text(exposure);
        if field.secondary_clicked() {
            self.exposure = 0.0;
        }
        ui.label(icons::labelled(Icon::Sun, "EV")).on_hover_text(exposure);
    }

    /// The options of the chosen tool on the left, the display controls on the right, in a row of fixed height (the
    /// canvas below never moves). The tool options are clipped to what the display controls leave.
    fn options_bar(&mut self, ui: &mut Ui) {
        let bar: Rect = ui.max_rect();
        let display: Rect = ui
            .scope_builder(
                egui::UiBuilder::new().max_rect(bar).layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui: &mut Ui| {
                    ui.set_clip_rect(bar.intersect(ui.clip_rect()));
                    self.display_controls(ui);
                },
            )
            .response
            .rect;
        let gap: f32 = ui.spacing().item_spacing.x * 2.0;
        let options: Rect = Rect::from_min_max(bar.min, egui::pos2((display.min.x - gap).max(bar.min.x), bar.max.y));
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(options).layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui: &mut Ui| {
                ui.set_clip_rect(options.intersect(ui.clip_rect()));
                self.tool_options(ui);
            },
        );
        self.options_layout = Some((options, display));
    }

    /// The options of the chosen tool.
    fn tool_options(&mut self, ui: &mut Ui) {
        let tool: Tool = self.tools.tool;
        if tool.selects() {
            self.tools.selection_options(ui);
        } else if brush_ui::is_brush(tool) {
            self.brush.options_ui(ui, tool, self.document.as_mut());
        } else if tool == Tool::Crop
            && let Some(size) = self.document.as_ref().map(Document::size)
        {
            image_ops_ui::crop_options(ui, &mut self.crop, size, &mut self.actions);
        }
    }

    fn canvas_ui(&mut self, ui: &mut Ui) {
        let separator: f32 = ui.visuals().widgets.noninteractive.bg_stroke.width.round();
        let strip = egui::Panel::left("tool strip")
            .resizable(false)
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(STRIP_MARGIN, 4)))
            .exact_size(STRIP_BUTTON + 2.0 * STRIP_MARGIN as f32 + separator)
            .show(ui, |ui: &mut Ui| self.tools.strip(ui));
        self.strip_layout = Some((strip.response.rect, strip.inner));
        egui::Panel::top("tool options").resizable(false).exact_size(OPTIONS_BAR_HEIGHT).show(ui, |ui: &mut Ui| {
            self.options_bar(ui);
        });
        let tool: Tool = self.tools.tool;
        let rect: Rect = ui.available_rect_before_wrap();
        let response: egui::Response = ui.allocate_rect(rect, Sense::click_and_drag());
        let pixels_per_point: f32 = ui.ctx().pixels_per_point();
        self.canvas_rect = Some(rect);
        self.canvas_size_px = rect.size() * pixels_per_point;
        let Some(document) = &self.document else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "File > New (Ctrl+N) or Open (Ctrl+O), or drop an image or project here",
                egui::FontId::proportional(16.0),
                ui.visuals().weak_text_color(),
            );
            self.hover = None;
            return;
        };
        let image_size: [u32; 2] = document.size();
        // The pixel value comes from the app's readback of the composite (one frame late)
        let previous_hover: Option<Hover> = self.hover;
        if self.fit_pending && rect.width() > 0.0 && rect.height() > 0.0 {
            self.view = CanvasView::fit(image_size, self.canvas_size_px, 1.0);
            self.fit_pending = false;
        }

        let to_canvas_px = |position: Pos2| -> Pos2 { ((position - rect.min) * pixels_per_point).to_pos2() };
        if response.contains_pointer()
            && let Some(pointer) = ui.input(|input| input.pointer.latest_pos())
        {
            let notches: f32 = ui.input(|input| {
                input
                    .events
                    .iter()
                    .map(|event: &egui::Event| match event {
                        egui::Event::MouseWheel { unit: MouseWheelUnit::Line, delta, .. } => delta.y,
                        egui::Event::MouseWheel { unit: MouseWheelUnit::Point, delta, .. } => {
                            delta.y / POINTS_PER_NOTCH
                        }
                        egui::Event::MouseWheel { unit: MouseWheelUnit::Page, delta, .. } => delta.y * 4.0,
                        _ => 0.0,
                    })
                    .sum()
            });
            if notches != 0.0 {
                self.view.zoom_notches(to_canvas_px(pointer), notches);
            }
        }
        let hand: bool = self.tools.tool == Tool::Hand;
        if response.dragged_by(PointerButton::Middle) || (hand && response.dragged_by(PointerButton::Primary)) {
            self.view.pan(response.drag_delta() * pixels_per_point);
        }
        let view: CanvasView = self.view;
        let to_image = move |position: Pos2| -> Pos2 {
            view.canvas_to_image(((position - rect.min) * pixels_per_point).to_pos2())
        };
        let to_screen =
            move |image: Pos2| -> Pos2 { rect.min + view.image_to_canvas(image).to_vec2() / pixels_per_point };
        self.tools.canvas_input(ui, &response, &to_image, &mut self.actions);
        if let Some(document) = self.document.as_mut()
            && let Some(message) = self.brush.canvas_input(ui, &response, &to_image, tool, document)
        {
            self.status = Some((message, true));
        }
        let Some(document) = &self.document else {
            return;
        };
        if let Some(crop) = &mut self.crop {
            if response.dragged_by(PointerButton::Primary)
                && let Some(position) = response.interact_pointer_pos()
            {
                let image: Pos2 = self.view.canvas_to_image(to_canvas_px(position));
                crop.drag(response.drag_started_by(PointerButton::Primary), image, image_size);
            }
            if response.drag_stopped() {
                crop.end_drag();
            }
        }
        self.hover = response.hover_pos().and_then(|position: Pos2| {
            let image: Pos2 = self.view.canvas_to_image(to_canvas_px(position));
            let inside: bool =
                image.x >= 0.0 && image.y >= 0.0 && image.x < image_size[0] as f32 && image.y < image_size[1] as f32;
            inside.then(|| {
                let (x, y): (u32, u32) = (image.x as u32, image.y as u32);
                let rgba: [f32; 4] = previous_hover
                    .filter(|previous: &Hover| previous.x == x && previous.y == y)
                    .map(|previous: Hover| previous.rgba)
                    .unwrap_or([f32::NAN; 4]);
                Hover { x, y, rgba }
            })
        });

        // The mask view shows the chosen layer's mask; otherwise the composite
        let mask_srv: Option<u32> = self.mask_view.and_then(|id| {
            document
                .stack
                .layers
                .iter()
                .find(|layer| layer.id == id)
                .and_then(|layer| layer.mask.as_ref())
                .map(|mask| mask.slot.preview_srv)
        });
        // No composite (no visible layer): the document's area, transparent over the checkerboard
        let image_srv: Option<D3D12_GPU_DESCRIPTOR_HANDLE> = match mask_srv {
            Some(slot) => Some(self.srv_handles.handle(slot)),
            None => self.canvas_image.or_else(|| Some(self.srv_handles.handle(document.stack.empty_srv()))),
        };
        let selection_srv: Option<D3D12_GPU_DESCRIPTOR_HANDLE> =
            document.stack.selection_active.then(|| self.srv_handles.handle(document.stack.selection.texture.srv));
        if let Some(image_srv) = image_srv {
            let draw: CanvasDraw = CanvasDraw {
                image_srv,
                image_size,
                view: self.view,
                exposure: self.exposure,
                channels: self.channels,
                selection_srv,
                mask_view: mask_srv.is_some(),
                time: self.started.elapsed().as_secs_f32(),
            };
            if let Some(pipeline) = &self.canvas_pipeline {
                ui.painter().with_clip_rect(rect).add(pipeline.shape(rect, draw));
            }
            // The document's edge, so a transparent or empty canvas still shows its area
            let corner =
                |image: Pos2| -> Pos2 { rect.min + self.view.image_to_canvas(image).to_vec2() / pixels_per_point };
            let area: Rect =
                Rect::from_min_max(corner(Pos2::ZERO), corner(Pos2::new(image_size[0] as f32, image_size[1] as f32)));
            let edge: egui::Stroke = egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color);
            ui.painter().with_clip_rect(rect).rect_stroke(area, 0.0, edge, egui::StrokeKind::Outside);
        }
        if selection_srv.is_some() {
            // The ants march
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(60));
        }
        self.tools.paint_preview(&ui.painter().with_clip_rect(rect), &to_screen);
        if brush_ui::is_brush(tool)
            && let Some(position) = response.hover_pos()
        {
            self.brush.paint_cursor(&ui.painter().with_clip_rect(rect), position, self.view.zoom / pixels_per_point);
        }
        if let Some(crop) = &self.crop {
            crop.paint(&ui.painter().with_clip_rect(rect), rect, &self.view, pixels_per_point, image_size);
        }
    }
}

impl TabViewer for Editor {
    type Tab = Tab;

    fn id(&mut self, tab: &mut Tab) -> egui::Id {
        egui::Id::unique(("shaderpaint tab", *tab))
    }

    fn title(&mut self, tab: &mut Tab) -> egui::WidgetText {
        match tab {
            Tab::Canvas => match &self.document {
                Some(document) => document.file_name().into(),
                None => "Canvas".into(),
            },
            Tab::Layers => "Layers".into(),
            Tab::Effect => "Effect".into(),
            Tab::History => "History".into(),
        }
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut Tab) {
        match tab {
            Tab::Canvas => self.canvas_ui(ui),
            Tab::Layers => match (&mut self.document, &self.canvas_pipeline) {
                (Some(document), Some(pipeline)) => crate::layers_ui::layers_ui(
                    ui,
                    document,
                    &mut self.actions,
                    &mut self.mask_view,
                    pipeline,
                    self.srv_handles,
                ),
                _ => {
                    ui.weak("No document");
                }
            },
            Tab::Effect => match &mut self.document {
                Some(document) => self.effect_panel.ui(ui, document, &mut self.actions, self.language.as_mut()),
                None => {
                    ui.weak("No document");
                }
            },
            Tab::History => match &self.document {
                Some(document) => {
                    crate::history_ui::history_ui(ui, &document.history, &mut self.actions, &mut self.history_rows)
                }
                None => {
                    ui.weak("No document");
                }
            },
        }
    }

    fn is_closeable(&self, _tab: &Tab) -> bool {
        false
    }

    /// The Canvas tab's left body margin is only the room for the dock frame's line: the tool strip starts right
    /// after it, so the strip's own margins are the only ones around the buttons (centred between the frame line and
    /// the strip's separator as drawn).
    fn tab_style_override(&self, tab: &Tab, global: &egui_dock::TabStyle) -> Option<egui_dock::TabStyle> {
        if *tab != Tab::Canvas {
            return None;
        }
        let mut style: egui_dock::TabStyle = global.clone();
        style.tab_body.inner_margin.left = global.tab_body.stroke.width.ceil() as i8 + 1;
        Some(style)
    }

    fn scroll_bars(&self, tab: &Tab) -> [bool; 2] {
        match tab {
            Tab::Canvas | Tab::Effect => [false, false],
            Tab::Layers | Tab::History => [false, true],
        }
    }
}
