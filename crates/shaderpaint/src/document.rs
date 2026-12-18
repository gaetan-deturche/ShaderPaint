use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use shaderpaint_core::brush::Stroke;
use shaderpaint_core::gpu::Gpu;
use shaderpaint_core::history::History;
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage, LoadedImage};
use shaderpaint_core::layers::{CpuStack, LayerStack};
use shaderpaint_core::project::{self, DocumentState, Project};

use crate::new_ui::NewStart;

/// An autosave waits this long after the last change…
pub const AUTOSAVE_QUIET: Duration = Duration::from_secs(2);
/// …but no longer than this after the first unsaved one.
pub const AUTOSAVE_MAX: Duration = Duration::from_secs(30);

/// The open document: a layer stack the size of the canvas.
pub struct Document {
    /// The file it came from (title, export folder; a project file is also where Save writes); None for a new
    /// canvas.
    pub path: Option<PathBuf>,
    /// What the opened file held, e.g. "EXR, f16 linear".
    pub source: String,
    pub stack: LayerStack,
    /// The layer the Layers and Effect panels edit.
    pub selected: Option<u64>,
    pub history: History,
    /// Fill / Clear and brushes edit the selected layer's mask rather than its pixels.
    pub edit_mask: bool,
    /// The brush stroke in progress: the app records its dabs each frame and commits it once `stroke_done`.
    pub stroke: Option<Stroke>,
    pub stroke_done: bool,
    /// Recording failed: the stroke is abandoned.
    pub stroke_error: Option<String>,
    /// `history.revision()` when last saved (u64::MAX: never matches, a restored autosave).
    pub saved_revision: u64,
    /// `history.revision()` when last autosaved.
    pub autosaved_revision: u64,
    /// This document's crash-recovery file.
    pub recovery_file: PathBuf,
    /// When the first change not autosaved yet happened, and the last change seen (revision, when).
    unsaved_since: Option<Instant>,
    last_change: (u64, Instant),
}

/// A fresh recovery file name for a document.
fn recovery_file(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let stem: String =
        name.chars().map(|character| if character.is_alphanumeric() { character } else { '_' }).collect();
    let count: u64 = COUNTER.fetch_add(1, Ordering::Relaxed);
    project::recovery_dir().join(format!("{stem}-{}-{count}.{}", std::process::id(), project::RECOVERY_EXTENSION))
}

impl Document {
    fn assemble(
        path: Option<PathBuf>,
        source: String,
        stack: LayerStack,
        selected: Option<u64>,
        history: History,
        edit_mask: bool,
    ) -> Document {
        let name: String = path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map_or("Untitled".into(), |stem| stem.to_string_lossy().into_owned());
        let revision: u64 = history.revision();
        Document {
            path,
            source,
            stack,
            selected,
            history,
            edit_mask,
            stroke: None,
            stroke_done: false,
            stroke_error: None,
            saved_revision: revision,
            autosaved_revision: revision,
            recovery_file: recovery_file(&name),
            unsaved_since: None,
            last_change: (revision, Instant::now()),
        }
    }

    /// A new canvas starting with `start`'s layer, selected (its history starts there).
    pub fn new(gpu: &Gpu, width: u32, height: u32, start: NewStart) -> Result<Document> {
        let mut stack: LayerStack = LayerStack::new(gpu, width, height)?;
        let selected: Option<u64> = match start {
            NewStart::Generator => {
                Some(stack.add_effect_layer("Generator", crate::layers_ui::starter_generator(), true))
            }
            NewStart::Pixel => {
                let transparent: LinearImage =
                    LinearImage { width, height, pixels: vec![half::f16::ZERO; width as usize * height as usize * 4] };
                Some(stack.add_pixel_layer(gpu, "Pixel layer", &transparent)?)
            }
            NewStart::Empty => None,
        };
        let history: History = History::new(&stack);
        Ok(Document::assemble(None, "new canvas".into(), stack, selected, history, false))
    }

    /// A project file, or a canvas the size of the image with the image as its first layer.
    pub fn open(gpu: &Gpu, path: &Path) -> Result<Document> {
        if project::is_project(path) {
            let loaded: Project = project::load(path)?;
            return Document::from_project(gpu, loaded, Some(path.to_path_buf()));
        }
        let loaded: LoadedImage = image_io::load_on(gpu, path)?;
        let mut stack: LayerStack = LayerStack::new(gpu, loaded.image.width, loaded.image.height)?;
        let name: String = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or("Image".into());
        let id: u64 = stack.add_pixel_layer(gpu, &name, &loaded.image)?;
        let history: History = History::new(&stack);
        Ok(Document::assemble(Some(path.to_path_buf()), loaded.source, stack, Some(id), history, false))
    }

    /// A loaded project (or recovery file) on the GPU, effects compiled, with its undo history (a version-1 file
    /// starts a new one).
    pub fn from_project(gpu: &Gpu, loaded: Project, path: Option<PathBuf>) -> Result<Document> {
        let mut stack: LayerStack = LayerStack::from_cpu(gpu, loaded.stack)?;
        stack.compile_now(gpu)?;
        let history: History = match loaded.history {
            Some(data) => History::from_data(data),
            None => History::new(&stack),
        };
        let selected: Option<u64> =
            loaded.document.selected_layer.or_else(|| stack.layers.last().map(|layer| layer.id));
        let edit_mask: bool = loaded.document.edit_mask;
        Ok(Document::assemble(path, "ShaderPaint project".into(), stack, selected, history, edit_mask))
    }

    /// A recovery file brought back: it keeps the file (the next autosaves overwrite it) and counts as unsaved.
    pub fn restore(gpu: &Gpu, recovery: &Path) -> Result<Document> {
        let loaded: Project = project::load(recovery)?;
        let original: Option<PathBuf> = loaded.json.recovery_of.as_ref().and_then(|info| info.document.clone());
        let mut document: Document = Document::from_project(gpu, loaded, original)?;
        document.recovery_file = recovery.to_path_buf();
        document.saved_revision = u64::MAX;
        Ok(document)
    }

    pub fn state(&self) -> DocumentState {
        DocumentState { selected_layer: self.selected, edit_mask: self.edit_mask }
    }

    pub fn dirty(&self) -> bool {
        self.history.revision() != self.saved_revision
    }

    /// Whether Save can write `path` (a project file) or has to ask (a new canvas, an opened image).
    pub fn project_path(&self) -> Option<&Path> {
        self.path
            .as_deref()
            .filter(|path| path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case(project::EXTENSION)))
    }

    /// Saves as a project file; the document then belongs to that file.
    pub fn save(&mut self, path: &Path) -> Result<()> {
        self.history.observe(&mut self.stack);
        project::save(path, &self.stack.snapshot(), &self.state(), Some(&self.history.data()))?;
        self.path = Some(path.to_path_buf());
        self.source = "ShaderPaint project".into();
        self.saved_revision = self.history.revision();
        self.autosaved_revision = self.saved_revision;
        self.unsaved_since = None;
        Ok(())
    }

    /// Whether an autosave is due (`now`: this frame): changes not autosaved yet, quiet for `AUTOSAVE_QUIET` or
    /// waiting since `AUTOSAVE_MAX`. Returns the time it will be due otherwise.
    pub fn autosave_due(&mut self, now: Instant) -> std::result::Result<(), Option<Instant>> {
        let revision: u64 = self.history.revision();
        if revision != self.last_change.0 {
            self.last_change = (revision, now);
        }
        if !self.dirty() || revision == self.autosaved_revision {
            self.unsaved_since = None;
            return Err(None);
        }
        let since: Instant = *self.unsaved_since.get_or_insert(now);
        let due: Instant = (self.last_change.1 + AUTOSAVE_QUIET).min(since + AUTOSAVE_MAX);
        if now >= due { Ok(()) } else { Err(Some(due)) }
    }

    /// Marks the current revision autosaved.
    pub fn autosaved(&mut self) {
        self.autosaved_revision = self.history.revision();
        self.unsaved_since = None;
    }

    /// Adds an image file as a pixel layer above the selection (it must be the canvas size).
    pub fn add_image_layer(&mut self, gpu: &Gpu, path: &Path) -> Result<u64> {
        let loaded: LoadedImage = image_io::load_on(gpu, path)?;
        let name: String = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or("Image".into());
        let id: u64 = self.stack.add_pixel_layer(gpu, &name, &loaded.image)?;
        self.place_above_selection(id);
        Ok(id)
    }

    /// Moves a just-added (top) layer right above the selected one and selects it.
    pub fn place_above_selection(&mut self, id: u64) {
        if let Some(selected) = self.selected.and_then(|selected: u64| self.stack.index_of(selected)) {
            let layer = self.stack.layers.pop().expect("just added");
            self.stack.layers.insert(selected + 1, layer);
        }
        self.selected = Some(id);
    }

    pub fn size(&self) -> [u32; 2] {
        [self.stack.width, self.stack.height]
    }

    pub fn file_name(&self) -> String {
        match &self.path {
            Some(path) => path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            None => "Untitled".into(),
        }
    }

    /// Writes the flattened composite to `path`.
    pub fn export(&mut self, gpu: &Gpu, path: &Path, format: ExportFormat) -> Result<()> {
        image_io::check_extension(path, format)?;
        // Effects still waiting for their compile (e.g. just restored by undo) must render too
        self.stack.compile_now(gpu)?;
        let pixels: LinearImage = self.stack.render_image(gpu)?;
        image_io::save(&pixels, path, format)
    }

    /// Commits the brush stroke once it ended (or now, with `force`): one history step. Returns its label.
    pub fn settle_stroke(&mut self, gpu: &Gpu, force: bool) -> Result<Option<String>> {
        let ended: bool = force || self.stroke_done || self.stroke_error.is_some();
        if !ended || self.stroke.is_none() {
            return Ok(None);
        }
        let stroke: Stroke = self.stroke.take().expect("checked");
        self.stroke_done = false;
        if let Some(error) = self.stroke_error.take() {
            stroke.cancel(gpu, &mut self.stack)?;
            return Err(anyhow::anyhow!("the stroke failed: {error}"));
        }
        let label: String = crate::brush_ui::stroke_label(&stroke);
        let target = stroke.target;
        let tiles = stroke.finish(gpu, &mut self.stack)?;
        let painted: bool = !tiles.is_empty();
        self.history.push_tiles(&label, target, tiles);
        Ok(painted.then_some(label))
    }

    /// The document without its GPU objects (a lost device); the stroke in progress, if any, is dropped.
    pub fn into_cpu(self) -> CpuDocument {
        CpuDocument {
            path: self.path,
            source: self.source,
            stack: self.stack.into_cpu(),
            selected: self.selected,
            history: self.history,
            edit_mask: self.edit_mask,
            saved_revision: self.saved_revision,
            autosaved_revision: self.autosaved_revision,
            recovery_file: self.recovery_file,
        }
    }

    /// `into_cpu` back on a (new) device, effects compiled.
    pub fn from_cpu(gpu: &Gpu, cpu: CpuDocument) -> Result<Document> {
        let mut stack: LayerStack = LayerStack::from_cpu(gpu, cpu.stack)?;
        stack.compile_now(gpu)?;
        let mut document: Document =
            Document::assemble(cpu.path, cpu.source, stack, cpu.selected, cpu.history, cpu.edit_mask);
        document.saved_revision = cpu.saved_revision;
        document.autosaved_revision = cpu.autosaved_revision;
        document.recovery_file = cpu.recovery_file;
        Ok(document)
    }

    pub fn close(mut self, gpu: &Gpu) {
        if let Some(stroke) = self.stroke.take() {
            let _ = stroke.cancel(gpu, &mut self.stack);
        }
        self.stack.release(gpu);
    }
}

/// A document with no GPU objects (`Document::into_cpu`).
pub struct CpuDocument {
    path: Option<PathBuf>,
    source: String,
    stack: CpuStack,
    selected: Option<u64>,
    history: History,
    edit_mask: bool,
    saved_revision: u64,
    autosaved_revision: u64,
    recovery_file: PathBuf,
}
