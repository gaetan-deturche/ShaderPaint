//! The layer stack, composited bottom-up in linear RGBA16F. Each layer caches its result and the composite up to
//! it under a key (a hash of everything they depend on): a layer re-runs only when its input, parameters, code or
//! pixels change, and the composite above a changed layer is redone from there.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT,
};

use crate::brush::BrushKernels;
use crate::compute::{KERNEL_ROOT_SIGNATURE, KERNEL_TARGET, Kernel, words_to_bytes};
use crate::dxc;
use crate::effect::{self, Diagnostic, Effect, KERNEL_ENTRY, ParamType, PassFormat, Problem};
use crate::gpu::Gpu;
use crate::image_io::{self, LinearImage};
use crate::mask::MaskImage;
use crate::texture::{self, DOCUMENT_FORMAT, Texture};

const BLEND_SHADER: &str = include_str!("shaders/blend.hlsl");
/// How long an effect must stay unedited before it recompiles.
pub const COMPILE_DEBOUNCE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    Add,
    Subtract,
    Difference,
}

impl BlendMode {
    pub const ALL: [BlendMode; 9] = [
        BlendMode::Normal,
        BlendMode::Multiply,
        BlendMode::Screen,
        BlendMode::Overlay,
        BlendMode::Darken,
        BlendMode::Lighten,
        BlendMode::Add,
        BlendMode::Subtract,
        BlendMode::Difference,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Multiply => "Multiply",
            BlendMode::Screen => "Screen",
            BlendMode::Overlay => "Overlay",
            BlendMode::Darken => "Darken",
            BlendMode::Lighten => "Lighten",
            BlendMode::Add => "Add",
            BlendMode::Subtract => "Subtract",
            BlendMode::Difference => "Difference",
        }
    }

    /// `Mode` in blend.hlsl.
    fn index(self) -> u32 {
        match self {
            BlendMode::Normal => 0,
            BlendMode::Multiply => 1,
            BlendMode::Screen => 2,
            BlendMode::Overlay => 3,
            BlendMode::Darken => 4,
            BlendMode::Lighten => 5,
            BlendMode::Add => 6,
            BlendMode::Subtract => 7,
            BlendMode::Difference => 8,
        }
    }
}

/// What an image parameter reads.
#[derive(Clone, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum ImageSource {
    /// Transparent black.
    None,
    /// Another layer's result (a layer below this one).
    Layer(u64),
    /// An image file embedded in the document.
    File(FileImage),
}

/// An image file embedded in the document: its bytes exactly as on disk (PNG, JPEG, EXR… never re-encoded), their
/// hash, and the path they came from (information: the file isn't read again unless the user reloads it).
/// Project files store `path` and `hash`; the bytes go in the zip once per hash.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(from = "FileImageJson")]
pub struct FileImage {
    pub path: PathBuf,
    /// `content_hash` of the bytes (empty: a version-1 project, not embedded yet).
    pub hash: String,
    /// None: not available (a version-1 project whose file is gone).
    #[serde(skip)]
    pub bytes: Option<Arc<Vec<u8>>>,
}

/// Version-1 projects stored the bare path.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum FileImageJson {
    Path(PathBuf),
    Embedded { path: PathBuf, hash: String },
}

impl From<FileImageJson> for FileImage {
    fn from(json: FileImageJson) -> FileImage {
        match json {
            FileImageJson::Path(path) => FileImage { path, hash: String::new(), bytes: None },
            FileImageJson::Embedded { path, hash } => FileImage { path, hash, bytes: None },
        }
    }
}

impl PartialEq for FileImage {
    fn eq(&self, other: &FileImage) -> bool {
        self.path == other.path && self.hash == other.hash
    }
}

impl Eq for FileImage {}

impl Hash for FileImage {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.path.hash(state);
        self.hash.hash(state);
    }
}

/// A stable content hash (FNV-1a 64 and the length, hex): names embedded files, the same in every build.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}-{:x}", bytes.len())
}

impl FileImage {
    pub fn from_bytes(path: PathBuf, bytes: Vec<u8>) -> FileImage {
        FileImage { path, hash: content_hash(&bytes), bytes: Some(Arc::new(bytes)) }
    }

    /// Reads (or re-reads) the file at `path`.
    pub fn read(path: &Path) -> Result<FileImage> {
        let bytes: Vec<u8> = std::fs::read(path).map_err(|error| anyhow!("can't read {}: {error}", path.display()))?;
        Ok(FileImage::from_bytes(path.to_path_buf(), bytes))
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map_or_else(|| self.path.display().to_string(), |name| name.to_string_lossy().into_owned())
    }
}

pub struct EffectLayer {
    pub effect: Effect,
    /// No `Input`: it draws over what is below like a pixel layer.
    pub generator: bool,
    /// One per param (image params unused), the defaults until edited.
    pub values: Vec<[f32; 4]>,
    /// One per param (non-image params unused).
    pub images: Vec<ImageSource>,
    /// Bumped by every edit of `effect` (call `edited`).
    pub edit_version: u64,
    edited_at: Option<Instant>,
    requested_version: u64,
    /// The newest version a compile (or validation) has answered for.
    last_outcome_version: u64,
    last_result_key: u64,
    /// The effect as last compiled successfully, and its kernels: what renders until a newer version compiles.
    compiled: Option<(u64, Effect, Vec<Kernel>)>,
    /// From the last compile of `edit_version` (DXC's messages) and from validation.
    pub diagnostics: Vec<Diagnostic>,
    pub problems: Vec<Problem>,
    /// Bumped when a compile finishes (successfully or not), for the UI.
    pub compile_count: u64,
    pass_textures: Vec<Option<Texture>>,
    /// Decoded image files by content hash.
    files: HashMap<String, std::result::Result<Texture, String>>,
    /// Set when the effect hung or faulted the GPU: it doesn't run until its code changes (`edited`) or the user
    /// re-enables it.
    pub hang: Option<String>,
    /// A run cut short by the tile budget: (its key, the next job).
    progress: Option<(u64, usize)>,
}

/// What an effect layer is, without its GPU state: what project files and `CpuStack` keep.
#[derive(Clone, PartialEq, Debug)]
pub struct EffectData {
    pub effect: Effect,
    pub generator: bool,
    pub values: Vec<[f32; 4]>,
    pub images: Vec<ImageSource>,
    pub hang: Option<String>,
}

impl EffectLayer {
    pub fn data(&self) -> EffectData {
        EffectData {
            effect: self.effect.clone(),
            generator: self.generator,
            values: self.values.clone(),
            images: self.images.clone(),
            hang: self.hang.clone(),
        }
    }

    /// An effect layer to compile from its data (values and image bindings kept, aligned with the params).
    pub fn from_data(data: EffectData) -> EffectLayer {
        let mut effect_layer: EffectLayer = EffectLayer::new(data.effect, data.generator);
        let count: usize = effect_layer.values.len();
        for (index, value) in data.values.into_iter().take(count).enumerate() {
            effect_layer.values[index] = value;
        }
        for (index, source) in data.images.into_iter().take(count).enumerate() {
            effect_layer.images[index] = source;
        }
        effect_layer.hang = data.hang;
        effect_layer
    }

    pub fn new(effect: Effect, generator: bool) -> EffectLayer {
        let values: Vec<[f32; 4]> = effect.params.iter().map(|param| param.default).collect();
        let images: Vec<ImageSource> = effect.params.iter().map(|_| ImageSource::None).collect();
        let problems: Vec<Problem> = effect::validate(&effect);
        EffectLayer {
            effect,
            generator,
            values,
            images,
            edit_version: 1,
            edited_at: None,
            requested_version: 0,
            last_outcome_version: 0,
            last_result_key: 0,
            compiled: None,
            diagnostics: Vec::new(),
            problems,
            compile_count: 0,
            pass_textures: Vec::new(),
            files: HashMap::new(),
            hang: None,
            progress: None,
        }
    }

    /// Call after changing `effect`: revalidates, keeps values/images aligned with the params, schedules a compile.
    pub fn edited(&mut self) {
        self.edit_version += 1;
        self.hang = None;
        self.edited_at = Some(Instant::now());
        self.problems = effect::validate(&self.effect);
        let count: usize = self.effect.params.len();
        self.values.truncate(count);
        self.images.truncate(count);
        for param in &self.effect.params[self.values.len()..] {
            self.values.push(param.default);
        }
        while self.images.len() < count {
            self.images.push(ImageSource::None);
        }
    }

    pub fn is_compiled(&self) -> bool {
        self.compiled.is_some()
    }

    /// The version of the effect that renders (0 = none yet).
    pub fn compiled_version(&self) -> u64 {
        self.compiled.as_ref().map(|(version, _, _)| *version).unwrap_or(0)
    }

    /// The HLSL of one pass, as generated from the current effect.
    pub fn generated(&self, pass_index: usize) -> Option<String> {
        (pass_index < self.effect.passes.len()).then(|| effect::generate(&self.effect, pass_index))
    }

    fn release(&mut self, gpu: &Gpu) {
        if let Some((_, _, kernels)) = self.compiled.take() {
            kernels.into_iter().for_each(|kernel: Kernel| kernel.retire(gpu));
        }
        for texture in self.pass_textures.drain(..).flatten() {
            texture.retire(gpu);
        }
        for (_, texture) in self.files.drain() {
            if let Ok(texture) = texture {
                texture.retire(gpu);
            }
        }
    }
}

/// A pixel layer: its pixels on the CPU (shared with undo history entries) and on the GPU.
pub struct PixelLayer {
    pub image: Arc<LinearImage>,
    pub texture: Texture,
}

pub enum LayerContent {
    Pixel(PixelLayer),
    Effect(Box<EffectLayer>),
}

/// Pixel edits are recorded per tile of this size (undo stores only the touched tiles).
pub const TILE_SIZE: u32 = 256;

/// What a tile edit changes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum TileTarget {
    Pixels(u64),
    Mask(u64),
    Selection,
}

/// One tile's data before and after an edit: f16 bits ×4 per pixel (pixels) or one u16 per pixel (masks).
#[derive(Clone, PartialEq, Debug)]
pub struct TileChange {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub before: Vec<u16>,
    pub after: Vec<u16>,
}

/// The 256×256 tiles (x, y, width, height) a rectangle touches.
fn tiles_touching(x: u32, y: u32, width: u32, height: u32, canvas: [u32; 2]) -> Vec<[u32; 4]> {
    let mut tiles: Vec<[u32; 4]> = Vec::new();
    if width == 0 || height == 0 {
        return tiles;
    }
    for tile_y in (y / TILE_SIZE)..(y + height).div_ceil(TILE_SIZE) {
        for tile_x in (x / TILE_SIZE)..(x + width).div_ceil(TILE_SIZE) {
            let left: u32 = tile_x * TILE_SIZE;
            let top: u32 = tile_y * TILE_SIZE;
            tiles.push([left, top, TILE_SIZE.min(canvas[0] - left), TILE_SIZE.min(canvas[1] - top)]);
        }
    }
    tiles
}

fn read_words(data: &[u16], image_width: u32, channels: u32, x: u32, y: u32, width: u32, height: u32) -> Vec<u16> {
    let mut words: Vec<u16> = Vec::with_capacity((width * height * channels) as usize);
    for row in y..y + height {
        let start: usize = ((row * image_width + x) * channels) as usize;
        words.extend_from_slice(&data[start..start + (width * channels) as usize]);
    }
    words
}

#[allow(clippy::too_many_arguments)]
fn write_words(
    data: &mut [u16],
    image_width: u32,
    channels: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    words: &[u16],
) {
    let row_words: usize = (width * channels) as usize;
    for row in 0..height {
        let destination: usize = (((y + row) * image_width + x) * channels) as usize;
        data[destination..destination + row_words].copy_from_slice(&words[row as usize * row_words..][..row_words]);
    }
}

/// A mask on the GPU: R16_UNORM, plus a second SRV that reads it as grey (R in RGB, alpha 1) for previews.
pub struct MaskSlot {
    pub image: Arc<MaskImage>,
    pub texture: Texture,
    pub preview_srv: u32,
}

pub const MASK_FORMAT: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT =
    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16_UNORM;

impl MaskSlot {
    pub fn new(gpu: &Gpu, image: Arc<MaskImage>) -> Result<MaskSlot> {
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(image.values.as_ptr() as *const u8, image.values.len() * 2) };
        let texture: Texture = Texture::with_pixels(
            gpu,
            image.width,
            image.height,
            MASK_FORMAT,
            windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            bytes,
        )?;
        let preview_srv: u32 = gpu.descriptors.allocate()?;
        texture::create_srv_swizzled(gpu, &texture.resource, MASK_FORMAT, preview_srv, [0, 0, 0, 5]);
        Ok(MaskSlot { image, texture, preview_srv })
    }

    pub fn retire(self, gpu: &Gpu) {
        gpu.retire_descriptor(self.preview_srv);
        self.texture.retire(gpu);
    }
}

pub struct LayerMask {
    pub slot: MaskSlot,
    /// Off: composited as if there were no mask.
    pub enabled: bool,
}

/// Every image a canvas operation transforms.
#[derive(Clone)]
pub struct CanvasImages {
    pub pixels: HashMap<u64, Arc<LinearImage>>,
    pub masks: HashMap<u64, Arc<MaskImage>>,
    pub selection: Arc<MaskImage>,
}

impl CanvasImages {
    pub fn bytes(&self) -> usize {
        self.pixels.values().map(|image| image.pixels.len() * 2).sum::<usize>()
            + self.masks.values().map(|mask| mask.values.len() * 2).sum::<usize>()
            + self.selection.values.len() * 2
    }
}

/// Copies the `width`×`height` rectangle at (`x`, `y`) out of an image.
pub fn read_region(image: &LinearImage, x: u32, y: u32, width: u32, height: u32) -> Vec<half::f16> {
    let mut pixels: Vec<half::f16> = Vec::with_capacity((width * height * 4) as usize);
    for row in y..y + height {
        let start: usize = ((row * image.width + x) * 4) as usize;
        pixels.extend_from_slice(&image.pixels[start..start + (width * 4) as usize]);
    }
    pixels
}

/// Writes a rectangle of RGBA f16 pixels into an image.
pub fn write_region(image: &mut LinearImage, x: u32, y: u32, width: u32, height: u32, pixels: &[half::f16]) {
    for row in 0..height {
        let destination: usize = (((y + row) * image.width + x) * 4) as usize;
        let source: usize = (row * width * 4) as usize;
        image.pixels[destination..destination + (width * 4) as usize]
            .copy_from_slice(&pixels[source..source + (width * 4) as usize]);
    }
}

pub struct Layer {
    pub id: u64,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    pub blend: BlendMode,
    pub content: LayerContent,
    /// Bumped when pixels or parameter values change (call `changed`).
    pub version: u64,
    pub mask: Option<LayerMask>,
    /// Bumped when the mask's pixels or presence change (only the composite depends on it).
    pub mask_version: u64,
    result_key: u64,
    composite_key: u64,
    composite: Option<Texture>,
    /// A blend cut short by the tile budget: (its key, the next tile).
    composite_progress: Option<(u64, usize)>,
}

impl Layer {
    pub fn changed(&mut self) {
        self.version += 1;
    }

    pub fn kind_label(&self) -> &'static str {
        match &self.content {
            LayerContent::Pixel(_) => "Pixel",
            LayerContent::Effect(effect) if effect.generator => "Generator",
            LayerContent::Effect(_) => "Shader",
        }
    }

    pub fn effect(&self) -> Option<&EffectLayer> {
        match &self.content {
            LayerContent::Effect(effect) => Some(effect),
            LayerContent::Pixel(_) => None,
        }
    }

    pub fn effect_mut(&mut self) -> Option<&mut EffectLayer> {
        match &mut self.content {
            LayerContent::Effect(effect) => Some(effect),
            LayerContent::Pixel(_) => None,
        }
    }

    fn release(&mut self, gpu: &Gpu) {
        if let Some(texture) = self.composite.take() {
            texture.retire(gpu);
        }
        match &mut self.content {
            LayerContent::Pixel(pixel) => {
                let texture: Texture = std::mem::replace(&mut pixel.texture, gpu.placeholder_texture());
                texture.retire(gpu);
            }
            LayerContent::Effect(effect) => effect.release(gpu),
        }
        if let Some(mask) = self.mask.take() {
            mask.slot.retire(gpu);
        }
    }
}

/// A pass compile for the background compiler: (layer id, effect version, one HLSL per pass).
pub struct CompileJob {
    pub layer: u64,
    pub version: u64,
    pub sources: Vec<String>,
}

pub struct CompileOutcome {
    pub layer: u64,
    pub version: u64,
    /// Signed DXIL per pass, or the messages of every failing pass.
    pub result: std::result::Result<Vec<Vec<u8>>, String>,
}

fn compile_sources(sources: &[String]) -> std::result::Result<Vec<Vec<u8>>, String> {
    let mut objects: Vec<Vec<u8>> = Vec::new();
    let mut messages: String = String::new();
    for source in sources {
        match dxc::compile_messages(source, KERNEL_ENTRY, KERNEL_TARGET) {
            Ok(Ok(object)) => objects.push(object),
            Ok(Err(errors)) => {
                messages.push_str(&errors);
                messages.push('\n');
            }
            Err(error) => return Err(format!("{GENERATED}:1:1: error: {error:#}", GENERATED = effect::GENERATED_FILE)),
        }
    }
    if messages.is_empty() { Ok(objects) } else { Err(messages) }
}

/// DXC on a background thread: the UI keeps running while effects compile. Jobs for the same layer coalesce.
pub struct Compiler {
    jobs: Sender<CompileJob>,
    outcomes: Receiver<CompileOutcome>,
}

impl Default for Compiler {
    fn default() -> Compiler {
        Compiler::new()
    }
}

impl Compiler {
    pub fn new() -> Compiler {
        let (jobs, job_receiver): (Sender<CompileJob>, Receiver<CompileJob>) = channel();
        let (outcome_sender, outcomes): (Sender<CompileOutcome>, Receiver<CompileOutcome>) = channel();
        std::thread::Builder::new()
            .name("effect compiler".into())
            .spawn(move || {
                while let Ok(first) = job_receiver.recv() {
                    // Only the newest job of each layer matters
                    let mut pending: Vec<CompileJob> = vec![first];
                    while let Ok(job) = job_receiver.try_recv() {
                        pending.retain(|queued: &CompileJob| queued.layer != job.layer);
                        pending.push(job);
                    }
                    for job in pending {
                        let result = compile_sources(&job.sources);
                        if outcome_sender
                            .send(CompileOutcome { layer: job.layer, version: job.version, result })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            })
            .expect("compiler thread");
        Compiler { jobs, outcomes }
    }
}

/// The images and output of one dispatch, as slots and sizes.
#[derive(Clone, Copy, Hash)]
struct ImageBinding {
    slot: u32,
    size: [u32; 2],
}

pub struct LayerStack {
    pub width: u32,
    pub height: u32,
    /// Bottom first.
    pub layers: Vec<Layer>,
    next_id: u64,
    blend_kernel: Kernel,
    /// 1×1 transparent black: Input of generators, unbound image params.
    empty: Texture,
    /// The key of the composite last returned by `composite`.
    pub output_key: u64,
    /// The layer whose composite is the final image, per the last `composite`.
    output_layer: Option<u64>,
    /// Kernel dispatches recorded so far (cache checks in tests, stats in the UI).
    pub dispatches: u64,
    /// The pixels of pixel layers removed since the history last looked (it keeps them for undo).
    pub removed_pixels: HashMap<u64, Arc<LinearImage>>,
    /// Likewise for layer masks.
    pub removed_masks: HashMap<u64, Arc<MaskImage>>,
    /// The selection mask (full size); `selection_active` false = nothing selected (everything applies).
    pub selection: MaskSlot,
    pub selection_active: bool,
    brush_kernels: Option<Rc<BrushKernels>>,
    /// Kernels run in tiles this size, one submission each, so no submission holds the GPU near the 2 s TDR.
    pub tile_size: u32,
    /// The last `composite` ran out of tile budget: call it again (the output so far is partly updated).
    pub pending: bool,
    /// The fence value of the last submission `composite` made.
    pub last_submission: u64,
}

/// A layer stack without its GPU objects (`LayerStack::into_cpu`).
#[derive(Clone)]
pub struct CpuStack {
    pub width: u32,
    pub height: u32,
    /// Bottom first.
    pub layers: Vec<CpuLayer>,
    pub next_id: u64,
    pub dispatches: u64,
    /// Pending for the undo history (not saved in project files).
    pub removed_pixels: HashMap<u64, Arc<LinearImage>>,
    pub removed_masks: HashMap<u64, Arc<MaskImage>>,
    pub selection: Arc<MaskImage>,
    pub selection_active: bool,
    pub tile_size: u32,
}

#[derive(Clone)]
pub struct CpuLayer {
    pub id: u64,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    pub blend: BlendMode,
    pub version: u64,
    /// The mask and whether it is enabled.
    pub mask: Option<(Arc<MaskImage>, bool)>,
    pub mask_version: u64,
    pub content: CpuContent,
}

#[derive(Clone)]
pub enum CpuContent {
    Pixel(Arc<LinearImage>),
    Effect(Box<EffectData>),
}

/// Default `LayerStack::tile_size`.
pub const DISPATCH_TILE: u32 = 512;

/// The tiles (x, y, width, height) covering `size`, row by row.
fn dispatch_tiles(size: [u32; 2], tile: u32) -> Vec<[u32; 4]> {
    let mut tiles: Vec<[u32; 4]> = Vec::new();
    for y in (0..size[1]).step_by(tile as usize) {
        for x in (0..size[0]).step_by(tile as usize) {
            tiles.push([x, y, tile.min(size[0] - x), tile.min(size[1] - y)]);
        }
    }
    tiles
}

/// The layer and pass a submission label names (`effect <id> … pass <index> …`), for disabling a culprit.
pub fn culprit_effect(label: &str) -> Option<(u64, Option<usize>)> {
    let words: Vec<&str> = label.split_whitespace().collect();
    let id: u64 = match words.as_slice() {
        ["effect", id, ..] => id.parse().ok()?,
        _ => return None,
    };
    let pass: Option<usize> = words.windows(2).find(|pair| pair[0] == "pass").and_then(|pair| pair[1].parse().ok());
    Some((id, pass))
}

/// Submissions and dispatches made by one `composite` call, within its tile budget.
struct Work<'a> {
    gpu: &'a Gpu,
    tile: u32,
    budget: usize,
    dispatches: u64,
    last_submission: u64,
}

impl Work<'_> {
    fn submit(&mut self, label: &str, record: impl FnOnce(&ID3D12GraphicsCommandList) -> Result<()>) -> Result<()> {
        self.last_submission = self.gpu.submit(label, record)?;
        self.budget = self.budget.saturating_sub(1);
        self.dispatches += 1;
        Ok(())
    }
}

/// What an effect layer's run gave.
enum EffectRun {
    /// Not compiled, or disabled after a hang: the layer is skipped.
    Skipped,
    Ready((ImageBinding, u64)),
    /// Out of tile budget.
    Pending,
}

fn hash_of(value: impl Hash) -> u64 {
    let mut hasher: DefaultHasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn pass_format(format: PassFormat) -> DXGI_FORMAT {
    match format {
        PassFormat::Rgba16F => DXGI_FORMAT_R16G16B16A16_FLOAT,
        PassFormat::Rgba32F => DXGI_FORMAT_R32G32B32A32_FLOAT,
    }
}

/// A canvas-sized RGBA16F texture to write, reused when the size still fits.
fn ensure_texture(gpu: &Gpu, slot: &mut Option<Texture>, size: [u32; 2], format: DXGI_FORMAT) -> Result<()> {
    let fits: bool = slot.as_ref().is_some_and(|texture: &Texture| {
        texture.width == size[0] && texture.height == size[1] && texture.format == format
    });
    if !fits {
        if let Some(old) = slot.take() {
            old.retire(gpu);
        }
        *slot = Some(Texture::storage(gpu, size[0], size[1], format)?);
    }
    Ok(())
}

impl LayerStack {
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Result<LayerStack> {
        let hlsl: String = format!("#define KERNEL_ROOT_SIGNATURE \"{KERNEL_ROOT_SIGNATURE}\"\n{BLEND_SHADER}");
        let blend_kernel: Kernel = Kernel::compile(gpu, &hlsl, "BlendMain")?;
        let empty: Texture =
            texture::upload_image(gpu, &LinearImage { width: 1, height: 1, pixels: vec![half::f16::ZERO; 4] })?;
        Ok(LayerStack {
            width,
            height,
            layers: Vec::new(),
            next_id: 1,
            blend_kernel,
            empty,
            output_key: 0,
            output_layer: None,
            dispatches: 0,
            removed_pixels: HashMap::new(),
            removed_masks: HashMap::new(),
            selection: MaskSlot::new(gpu, Arc::new(MaskImage::filled(width, height, 0)))?,
            selection_active: false,
            brush_kernels: None,
            tile_size: DISPATCH_TILE,
            pending: false,
            last_submission: 0,
        })
    }

    fn push(&mut self, name: &str, content: LayerContent) -> u64 {
        let id: u64 = self.next_id;
        self.insert_with_id(self.layers.len(), id, name, content);
        id
    }

    /// Inserts a layer with a given id (undo restoring a deleted layer).
    pub fn insert_with_id(&mut self, index: usize, id: u64, name: &str, content: LayerContent) {
        self.next_id = self.next_id.max(id + 1);
        self.layers.insert(
            index.min(self.layers.len()),
            Layer {
                id,
                name: name.to_string(),
                visible: true,
                opacity: 1.0,
                blend: BlendMode::Normal,
                content,
                version: 1,
                mask: None,
                mask_version: 1,
                result_key: 0,
                composite_key: 0,
                composite: None,
                composite_progress: None,
            },
        );
    }

    /// Pixel layer content from an image the canvas size.
    pub fn pixel_content(&self, gpu: &Gpu, image: Arc<LinearImage>) -> Result<LayerContent> {
        if image.width != self.width || image.height != self.height {
            return Err(anyhow!(
                "a {}×{} image doesn't fit the {}×{} canvas",
                image.width,
                image.height,
                self.width,
                self.height
            ));
        }
        let texture: Texture = texture::upload_image(gpu, &image)?;
        Ok(LayerContent::Pixel(PixelLayer { image, texture }))
    }

    /// The CPU words and GPU texture a tile target edits: (words, words per pixel, texture). Bumps the version
    /// the edit invalidates.
    fn target_storage(&mut self, target: TileTarget) -> Result<(&mut [u16], u32, &Texture)> {
        match target {
            TileTarget::Selection => {
                let slot: &mut MaskSlot = &mut self.selection;
                let image: &mut MaskImage = Arc::make_mut(&mut slot.image);
                Ok((&mut image.values, 1, &slot.texture))
            }
            TileTarget::Pixels(id) => {
                let layer: &mut Layer =
                    self.layers.iter_mut().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer {id}"))?;
                layer.version += 1;
                let LayerContent::Pixel(pixel) = &mut layer.content else {
                    return Err(anyhow!("{} is not a pixel layer", layer.name));
                };
                let image: &mut LinearImage = Arc::make_mut(&mut pixel.image);
                // f16 is a transparent u16
                let words: &mut [u16] = unsafe {
                    std::slice::from_raw_parts_mut(image.pixels.as_mut_ptr() as *mut u16, image.pixels.len())
                };
                Ok((words, 4, &pixel.texture))
            }
            TileTarget::Mask(id) => {
                let layer: &mut Layer =
                    self.layers.iter_mut().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer {id}"))?;
                layer.mask_version += 1;
                let name: String = layer.name.clone();
                let mask: &mut LayerMask = layer.mask.as_mut().ok_or_else(|| anyhow!("{name} has no mask"))?;
                let image: &mut MaskImage = Arc::make_mut(&mut mask.slot.image);
                Ok((&mut image.values, 1, &mask.slot.texture))
            }
        }
    }

    /// Writes a rectangle into a target (CPU and GPU) and returns the touched 256×256 tiles' before/after, for
    /// undo. `words`: f16 bits ×4 per pixel for pixel layers, one u16 per pixel for masks and the selection.
    #[allow(clippy::too_many_arguments)]
    pub fn write_region(
        &mut self,
        gpu: &Gpu,
        target: TileTarget,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        words: &[u16],
    ) -> Result<Vec<TileChange>> {
        self.write_words_and_tiles(gpu, target, [x, y, width, height], words, true)
    }

    /// Takes a rectangle the GPU copy already holds (a brush stroke read back) into the CPU copy; returns the
    /// tiles that changed, for undo. See `write_region`.
    pub fn commit_region(
        &mut self,
        gpu: &Gpu,
        target: TileTarget,
        rect: [u32; 4],
        words: &[u16],
    ) -> Result<Vec<TileChange>> {
        let mut tiles: Vec<TileChange> = self.write_words_and_tiles(gpu, target, rect, words, false)?;
        tiles.retain(|tile: &TileChange| tile.before != tile.after);
        Ok(tiles)
    }

    fn write_words_and_tiles(
        &mut self,
        gpu: &Gpu,
        target: TileTarget,
        [x, y, width, height]: [u32; 4],
        words: &[u16],
        upload: bool,
    ) -> Result<Vec<TileChange>> {
        let canvas: [u32; 2] = [self.width, self.height];
        anyhow::ensure!(x + width <= canvas[0] && y + height <= canvas[1], "write outside the canvas");
        let (data, channels, texture) = self.target_storage(target)?;
        anyhow::ensure!(words.len() == (width * height * channels) as usize, "write of the wrong size");
        let mut tiles: Vec<TileChange> = Vec::new();
        let mut befores: Vec<Vec<u16>> = Vec::new();
        let tile_rects: Vec<[u32; 4]> = tiles_touching(x, y, width, height, canvas);
        for [left, top, tile_width, tile_height] in &tile_rects {
            befores.push(read_words(data, canvas[0], channels, *left, *top, *tile_width, *tile_height));
        }
        write_words(data, canvas[0], channels, x, y, width, height, words);
        for ([left, top, tile_width, tile_height], before) in tile_rects.into_iter().zip(befores) {
            let after: Vec<u16> = read_words(data, canvas[0], channels, left, top, tile_width, tile_height);
            tiles.push(TileChange { x: left, y: top, width: tile_width, height: tile_height, before, after });
        }
        if upload {
            upload_words(gpu, texture, x, y, width, height, words)?;
        }
        Ok(tiles)
    }

    /// The GPU texture a tile target edits.
    pub fn target_texture(&self, target: TileTarget) -> Result<&Texture> {
        let id: u64 = match target {
            TileTarget::Selection => return Ok(&self.selection.texture),
            TileTarget::Pixels(id) | TileTarget::Mask(id) => id,
        };
        let layer: &Layer = self.layers.iter().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer {id}"))?;
        match (target, &layer.content, &layer.mask) {
            (TileTarget::Pixels(_), LayerContent::Pixel(pixel), _) => Ok(&pixel.texture),
            (TileTarget::Mask(_), _, Some(mask)) => Ok(&mask.slot.texture),
            (TileTarget::Pixels(_), _, _) => Err(anyhow!("{} is not a pixel layer", layer.name)),
            _ => Err(anyhow!("{} has no mask", layer.name)),
        }
    }

    /// Invalidates what reads a target after its GPU copy was written directly (brush strokes).
    pub fn mark_edited(&mut self, target: TileTarget) {
        let (id, mask): (u64, bool) = match target {
            TileTarget::Pixels(id) => (id, false),
            TileTarget::Mask(id) => (id, true),
            TileTarget::Selection => return,
        };
        if let Some(layer) = self.layer_mut(id) {
            if mask {
                layer.mask_version += 1;
            } else {
                layer.version += 1;
            }
        }
    }

    /// The brush kernels, compiled on first use.
    pub fn brush_kernels(&mut self, gpu: &Gpu) -> Result<Rc<BrushKernels>> {
        if self.brush_kernels.is_none() {
            self.brush_kernels = Some(Rc::new(BrushKernels::new(gpu)?));
        }
        Ok(self.brush_kernels.clone().expect("compiled"))
    }

    /// Puts the CPU copy of a rectangle back on the GPU (an abandoned brush stroke).
    pub fn restore_region(&mut self, gpu: &Gpu, target: TileTarget, [x, y, width, height]: [u32; 4]) -> Result<()> {
        let canvas_width: u32 = self.width;
        let (data, channels, texture) = self.target_storage(target)?;
        let words: Vec<u16> = read_words(data, canvas_width, channels, x, y, width, height);
        upload_words(gpu, texture, x, y, width, height, &words)
    }

    /// Runs an effect layer's compiled passes on another input (the shader brush: a layer's pre-stroke pixels)
    /// into `outputs`, in tiles; returns the result's SRV slot. Image parameters reading layers see nothing.
    pub fn run_effect_on(
        &mut self,
        gpu: &Gpu,
        effect_id: u64,
        input: &Texture,
        outputs: &mut Vec<Option<Texture>>,
    ) -> Result<u32> {
        let canvas: [u32; 2] = [self.width, self.height];
        let empty: ImageBinding = ImageBinding { slot: self.empty.srv, size: [1, 1] };
        let mut work: Work = Work { gpu, tile: self.tile_size, budget: usize::MAX, dispatches: 0, last_submission: 0 };
        let layer: &mut Layer = self
            .layers
            .iter_mut()
            .find(|layer| layer.id == effect_id)
            .ok_or_else(|| anyhow!("the brush effect's layer is gone"))?;
        let name: String = layer.name.clone();
        let effect_layer: &mut EffectLayer =
            layer.effect_mut().ok_or_else(|| anyhow!("{name} is not a shader layer"))?;
        if let Some(hang) = &effect_layer.hang {
            return Err(anyhow!("{name} is disabled: {hang}"));
        }
        let Some((_, compiled_effect, kernels)) = &effect_layer.compiled else {
            return Err(anyhow!("{name} has no compiled effect (fix its errors)"));
        };
        let (value_bits, param_images) = effect_inputs(
            gpu,
            compiled_effect,
            &effect_layer.values,
            &effect_layer.images,
            &mut effect_layer.files,
            empty,
            &HashMap::new(),
        );
        let mut images: Vec<ImageBinding> = vec![ImageBinding { slot: input.srv, size: [input.width, input.height] }];
        images.extend(param_images.iter().map(|(binding, _)| *binding));
        let passes = PassRun { kernels, effect: compiled_effect, value_bits: &value_bits, images: &images, canvas };
        passes.run(&mut work, outputs, &format!("effect {effect_id} '{name}' (brush)"), 0)?;
        self.dispatches += work.dispatches;
        Ok(outputs[compiled_effect.passes.len() - 1].as_ref().expect("ran").srv)
    }

    /// Stops an effect layer after it hung or faulted the GPU; returns its name.
    pub fn disable_after_hang(&mut self, id: u64, message: String) -> Option<String> {
        let layer: &mut Layer = self.layer_mut(id)?;
        let name: String = layer.name.clone();
        layer.effect_mut()?.hang = Some(message);
        Some(name)
    }

    /// Lets an effect disabled by `disable_after_hang` run again.
    pub fn reenable(&mut self, id: u64) {
        if let Some(effect_layer) = self.layer_mut(id).and_then(Layer::effect_mut) {
            effect_layer.hang = None;
            effect_layer.last_result_key = 0;
        }
    }

    /// Drops every GPU object and keeps the document: a lost device must be fully released before a new one can be
    /// created (D3D12 hands out one device per adapter and process). Effects lose their kernels and recompile.
    pub fn into_cpu(self) -> CpuStack {
        self.snapshot()
    }

    /// The document's CPU state, sharing the images (cheap): project saves and autosaves, off the UI thread.
    pub fn snapshot(&self) -> CpuStack {
        let layers: Vec<CpuLayer> = self
            .layers
            .iter()
            .map(|layer: &Layer| CpuLayer {
                id: layer.id,
                name: layer.name.clone(),
                visible: layer.visible,
                opacity: layer.opacity,
                blend: layer.blend,
                version: layer.version,
                mask: layer.mask.as_ref().map(|mask: &LayerMask| (mask.slot.image.clone(), mask.enabled)),
                mask_version: layer.mask_version,
                content: match &layer.content {
                    LayerContent::Pixel(pixel) => CpuContent::Pixel(pixel.image.clone()),
                    LayerContent::Effect(effect_layer) => CpuContent::Effect(Box::new(effect_layer.data())),
                },
            })
            .collect();
        CpuStack {
            width: self.width,
            height: self.height,
            layers,
            next_id: self.next_id,
            dispatches: self.dispatches,
            removed_pixels: self.removed_pixels.clone(),
            removed_masks: self.removed_masks.clone(),
            selection: self.selection.image.clone(),
            selection_active: self.selection_active,
            tile_size: self.tile_size,
        }
    }

    /// `into_cpu` back on a (new) device: pixel layers, masks and the selection upload, effects are left to
    /// compile (`compile_now`, or the compiler).
    pub fn from_cpu(gpu: &Gpu, cpu: CpuStack) -> Result<LayerStack> {
        let mut stack: LayerStack = LayerStack::new(gpu, cpu.width, cpu.height)?;
        stack.selection = MaskSlot::new(gpu, cpu.selection)?;
        stack.selection_active = cpu.selection_active;
        stack.tile_size = cpu.tile_size;
        stack.dispatches = cpu.dispatches;
        stack.removed_pixels = cpu.removed_pixels;
        stack.removed_masks = cpu.removed_masks;
        for (index, layer) in cpu.layers.into_iter().enumerate() {
            let content: LayerContent = match layer.content {
                CpuContent::Pixel(image) => stack.pixel_content(gpu, image)?,
                CpuContent::Effect(data) => LayerContent::Effect(Box::new(EffectLayer::from_data(*data))),
            };
            stack.insert_with_id(index, layer.id, &layer.name, content);
            let mask: Option<LayerMask> = layer
                .mask
                .map(|(image, enabled)| MaskSlot::new(gpu, image).map(|slot| LayerMask { slot, enabled }))
                .transpose()?;
            let restored: &mut Layer = &mut stack.layers[index];
            restored.visible = layer.visible;
            restored.opacity = layer.opacity;
            restored.blend = layer.blend;
            restored.version = layer.version;
            restored.mask = mask;
            restored.mask_version = layer.mask_version;
        }
        stack.next_id = stack.next_id.max(cpu.next_id);
        Ok(stack)
    }

    /// Writes pixels into a pixel layer; see `write_region`.
    #[allow(clippy::too_many_arguments)]
    pub fn write_pixels(
        &mut self,
        gpu: &Gpu,
        id: u64,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        pixels: &[half::f16],
    ) -> Result<Vec<TileChange>> {
        let words: Vec<u16> = pixels.iter().map(|value: &half::f16| value.to_bits()).collect();
        self.write_region(gpu, TileTarget::Pixels(id), x, y, width, height, &words)
    }

    /// Replaces a mask target with `mask`, recording only the tiles that change.
    pub fn replace_mask(&mut self, gpu: &Gpu, target: TileTarget, mask: &MaskImage) -> Result<Vec<TileChange>> {
        let current: &MaskImage = match target {
            TileTarget::Selection => &self.selection.image,
            TileTarget::Mask(id) => {
                let layer: &Layer =
                    self.layers.iter().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer {id}"))?;
                &layer.mask.as_ref().ok_or_else(|| anyhow!("{} has no mask", layer.name))?.slot.image
            }
            TileTarget::Pixels(_) => return Err(anyhow!("replace_mask on pixels")),
        };
        anyhow::ensure!(current.width == mask.width && current.height == mask.height, "mask of the wrong size");
        // The changed rectangle
        let mut min: [u32; 2] = [u32::MAX; 2];
        let mut max: [u32; 2] = [0; 2];
        for (index, (old, new)) in current.values.iter().zip(&mask.values).enumerate() {
            if old != new {
                let (x, y): (u32, u32) = (index as u32 % mask.width, index as u32 / mask.width);
                min = [min[0].min(x), min[1].min(y)];
                max = [max[0].max(x), max[1].max(y)];
            }
        }
        if min[0] == u32::MAX {
            return Ok(Vec::new());
        }
        let (width, height): (u32, u32) = (max[0] - min[0] + 1, max[1] - min[1] + 1);
        let words: Vec<u16> = mask.read_region(min[0], min[1], width, height);
        self.write_region(gpu, target, min[0], min[1], width, height, &words)
    }

    /// Puts tiles back (undo: `before`, redo: `after`).
    pub fn apply_tiles(&mut self, gpu: &Gpu, target: TileTarget, tiles: &[TileChange], use_after: bool) -> Result<()> {
        let canvas_width: u32 = self.width;
        let (data, channels, texture) = self.target_storage(target)?;
        for tile in tiles {
            let words: &[u16] = if use_after { &tile.after } else { &tile.before };
            write_words(data, canvas_width, channels, tile.x, tile.y, tile.width, tile.height, words);
            upload_words(gpu, texture, tile.x, tile.y, tile.width, tile.height, words)?;
        }
        Ok(())
    }

    /// The pixel layers' images (shared, no copy).
    pub fn pixel_images(&self) -> HashMap<u64, Arc<LinearImage>> {
        self.layers
            .iter()
            .filter_map(|layer: &Layer| match &layer.content {
                LayerContent::Pixel(pixel) => Some((layer.id, pixel.image.clone())),
                LayerContent::Effect(_) => None,
            })
            .collect()
    }

    /// The layer masks' images (shared, no copy).
    pub fn mask_images(&self) -> HashMap<u64, Arc<MaskImage>> {
        self.layers
            .iter()
            .filter_map(|layer: &Layer| layer.mask.as_ref().map(|mask: &LayerMask| (layer.id, mask.slot.image.clone())))
            .collect()
    }

    /// Changes the canvas size and replaces the pixel layers', masks' and selection's images (canvas operations
    /// and their undo). Every pixel layer and mask must get an image of the new size.
    pub fn set_canvas(&mut self, gpu: &Gpu, width: u32, height: u32, images: &CanvasImages) -> Result<()> {
        self.width = width;
        self.height = height;
        for layer in &mut self.layers {
            if let LayerContent::Pixel(pixel) = &mut layer.content {
                let image: &Arc<LinearImage> =
                    images.pixels.get(&layer.id).ok_or_else(|| anyhow!("no image for layer {}", layer.name))?;
                anyhow::ensure!(image.width == width && image.height == height, "image of the wrong size");
                if !Arc::ptr_eq(image, &pixel.image) {
                    let texture: Texture = texture::upload_image(gpu, image)?;
                    std::mem::replace(&mut pixel.texture, texture).retire(gpu);
                    pixel.image = image.clone();
                }
                layer.version += 1;
            }
            if let Some(mask) = &mut layer.mask {
                let image: &Arc<MaskImage> =
                    images.masks.get(&layer.id).ok_or_else(|| anyhow!("no mask for layer {}", layer.name))?;
                if !Arc::ptr_eq(image, &mask.slot.image) {
                    let slot: MaskSlot = MaskSlot::new(gpu, image.clone())?;
                    std::mem::replace(&mut mask.slot, slot).retire(gpu);
                }
                layer.mask_version += 1;
            }
        }
        if !Arc::ptr_eq(&images.selection, &self.selection.image) {
            let slot: MaskSlot = MaskSlot::new(gpu, images.selection.clone())?;
            std::mem::replace(&mut self.selection, slot).retire(gpu);
        }
        Ok(())
    }

    /// Every image a canvas operation changes (shared, no copy).
    pub fn canvas_images(&self) -> CanvasImages {
        CanvasImages { pixels: self.pixel_images(), masks: self.mask_images(), selection: self.selection.image.clone() }
    }

    /// Adds (or replaces) a layer's mask; removing one keeps its image in `removed_masks` for undo.
    pub fn set_mask(&mut self, gpu: &Gpu, id: u64, mask: Option<Arc<MaskImage>>) -> Result<()> {
        let slot: Option<MaskSlot> = mask.map(|image| MaskSlot::new(gpu, image)).transpose()?;
        let layer: &mut Layer = self.layer_mut(id).ok_or_else(|| anyhow!("no layer {id}"))?;
        layer.mask_version += 1;
        let previous: Option<LayerMask> = match slot {
            Some(slot) => layer.mask.replace(LayerMask { slot, enabled: true }),
            None => layer.mask.take(),
        };
        if let Some(previous) = previous {
            self.removed_masks.insert(id, previous.slot.image.clone());
            previous.slot.retire(gpu);
        }
        Ok(())
    }

    /// A pixel layer from an image the canvas size.
    pub fn add_pixel_layer(&mut self, gpu: &Gpu, name: &str, image: &LinearImage) -> Result<u64> {
        if image.width != self.width || image.height != self.height {
            return Err(anyhow!(
                "a {}×{} image doesn't fit the {}×{} canvas",
                image.width,
                image.height,
                self.width,
                self.height
            ));
        }
        let content: LayerContent = self.pixel_content(gpu, Arc::new(image.clone()))?;
        Ok(self.push(name, content))
    }

    pub fn add_effect_layer(&mut self, name: &str, effect: Effect, generator: bool) -> u64 {
        self.push(name, LayerContent::Effect(Box::new(EffectLayer::new(effect, generator))))
    }

    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.layers.iter().position(|layer: &Layer| layer.id == id)
    }

    pub fn layer_mut(&mut self, id: u64) -> Option<&mut Layer> {
        self.layers.iter_mut().find(|layer: &&mut Layer| layer.id == id)
    }

    pub fn remove(&mut self, gpu: &Gpu, id: u64) {
        if let Some(index) = self.index_of(id) {
            let mut layer: Layer = self.layers.remove(index);
            if let LayerContent::Pixel(pixel) = &layer.content {
                self.removed_pixels.insert(id, pixel.image.clone());
            }
            if let Some(mask) = &layer.mask {
                self.removed_masks.insert(id, mask.slot.image.clone());
            }
            layer.release(gpu);
        }
    }

    /// Releases everything on the GPU once the frames that may use it have run (closing a document while a frame
    /// that draws it is in flight).
    pub fn release(mut self, gpu: &Gpu) {
        for layer in &mut self.layers {
            layer.release(gpu);
        }
        self.selection.retire(gpu);
        self.empty.retire(gpu);
        self.blend_kernel.retire(gpu);
        if let Some(kernels) = self.brush_kernels.take().and_then(|kernels| Rc::try_unwrap(kernels).ok()) {
            kernels.retire(gpu);
        }
    }

    /// Sends effects edited at least `COMPILE_DEBOUNCE` ago (or all with `immediately`) to the compiler.
    pub fn request_compiles(&mut self, compiler: &Compiler, immediately: bool) {
        let now: Instant = Instant::now();
        for layer in &mut self.layers {
            let id: u64 = layer.id;
            let Some(effect_layer) = layer.effect_mut() else {
                continue;
            };
            if effect_layer.requested_version == effect_layer.edit_version {
                continue;
            }
            let settled: bool =
                immediately || effect_layer.edited_at.is_none_or(|edited: Instant| now - edited >= COMPILE_DEBOUNCE);
            if !settled {
                continue;
            }
            effect_layer.requested_version = effect_layer.edit_version;
            if !effect_layer.problems.is_empty() {
                // Invalid tables don't compile: the problems are the diagnostics
                effect_layer.diagnostics.clear();
                effect_layer.compile_count += 1;
                effect_layer.last_outcome_version = effect_layer.edit_version;
                continue;
            }
            let sources: Vec<String> = (0..effect_layer.effect.passes.len())
                .map(|pass| effect::generate(&effect_layer.effect, pass))
                .collect();
            let _ = compiler.jobs.send(CompileJob { layer: id, version: effect_layer.edit_version, sources });
        }
    }

    /// Whether some effect is edited but not compiled yet (the app keeps polling while true).
    pub fn compiles_pending(&self) -> bool {
        self.layers.iter().filter_map(Layer::effect).any(|effect_layer: &EffectLayer| {
            effect_layer.problems.is_empty() && effect_layer.last_outcome_version != effect_layer.edit_version
        })
    }

    /// Takes finished compiles: a success replaces the rendering kernels, a failure keeps the last good ones.
    pub fn apply_compiles(&mut self, gpu: &Gpu, compiler: &Compiler) -> Result<bool> {
        let mut any: bool = false;
        while let Ok(outcome) = compiler.outcomes.try_recv() {
            any = true;
            self.apply_outcome(gpu, outcome)?;
        }
        Ok(any)
    }

    /// Compiles every edited effect on this thread (tests, scripts).
    pub fn compile_now(&mut self, gpu: &Gpu) -> Result<()> {
        for index in 0..self.layers.len() {
            let id: u64 = self.layers[index].id;
            let Some(effect_layer) = self.layers[index].effect_mut() else {
                continue;
            };
            if effect_layer.last_outcome_version == effect_layer.edit_version {
                continue;
            }
            effect_layer.requested_version = effect_layer.edit_version;
            if !effect_layer.problems.is_empty() {
                effect_layer.diagnostics.clear();
                effect_layer.compile_count += 1;
                effect_layer.last_outcome_version = effect_layer.edit_version;
                continue;
            }
            let version: u64 = effect_layer.edit_version;
            let sources: Vec<String> = (0..effect_layer.effect.passes.len())
                .map(|pass| effect::generate(&effect_layer.effect, pass))
                .collect();
            let result = compile_sources(&sources);
            self.apply_outcome(gpu, CompileOutcome { layer: id, version, result })?;
        }
        Ok(())
    }

    fn apply_outcome(&mut self, gpu: &Gpu, outcome: CompileOutcome) -> Result<()> {
        let Some(layer) = self.layer_mut(outcome.layer) else {
            return Ok(());
        };
        let Some(effect_layer) = layer.effect_mut() else {
            return Ok(());
        };
        effect_layer.compile_count += 1;
        effect_layer.last_outcome_version = effect_layer.last_outcome_version.max(outcome.version);
        if outcome.version < effect_layer.compiled_version() {
            return Ok(());
        }
        match outcome.result {
            Ok(objects) => {
                let kernels: Vec<Kernel> =
                    objects.iter().map(|object: &Vec<u8>| Kernel::from_dxil(gpu, object)).collect::<Result<_>>()?;
                // Only meaningful if the effect hasn't changed shape since: the snapshot is the edit compiled
                if outcome.version == effect_layer.edit_version {
                    effect_layer.diagnostics.clear();
                    let previous =
                        effect_layer.compiled.replace((outcome.version, effect_layer.effect.clone(), kernels));
                    // Frames still running may use the kernels it replaces
                    if let Some((_, _, old)) = previous {
                        old.into_iter().for_each(|kernel: Kernel| kernel.retire(gpu));
                    }
                } else {
                    // A newer edit is coming; keep rendering what we have
                }
            }
            Err(messages) => {
                if outcome.version == effect_layer.edit_version {
                    effect_layer.diagnostics = effect::parse_diagnostics(&messages);
                }
            }
        }
        Ok(())
    }

    /// Runs whatever changed since the last call, in tiles (one submission each), at most `budget` of them; returns
    /// the final composite (None: nothing visible). Out of budget, `pending` is set and the next call carries on.
    pub fn composite(&mut self, gpu: &Gpu, budget: usize) -> Result<Option<&Texture>> {
        let canvas: [u32; 2] = [self.width, self.height];
        let mut work: Work = Work { gpu, tile: self.tile_size, budget, dispatches: 0, last_submission: 0 };
        let outcome: Result<bool> = self.composite_layers(&mut work, canvas);
        self.dispatches += work.dispatches;
        if work.last_submission != 0 {
            self.last_submission = work.last_submission;
        }
        self.pending = !outcome?;
        Ok(self.output())
    }

    /// `composite`'s work; false when it ran out of budget.
    fn composite_layers(&mut self, work: &mut Work, canvas: [u32; 2]) -> Result<bool> {
        // id → (slot, size, key) of the results computed so far (layers below the current one)
        let mut results: HashMap<u64, (ImageBinding, u64)> = HashMap::new();
        let mut below: Option<(ImageBinding, u64)> = None;
        let mut final_index: Option<usize> = None;
        let empty: ImageBinding = ImageBinding { slot: self.empty.srv, size: [1, 1] };
        for index in 0..self.layers.len() {
            let layer: &mut Layer = &mut self.layers[index];
            let input: (ImageBinding, u64) = below.unwrap_or((empty, 0));
            let run: EffectRun = match &mut layer.content {
                LayerContent::Pixel(PixelLayer { texture, .. }) => {
                    let binding: ImageBinding =
                        ImageBinding { slot: texture.srv, size: [texture.width, texture.height] };
                    EffectRun::Ready((binding, hash_of(("pixel", layer.id, layer.version))))
                }
                LayerContent::Effect(effect_layer) => run_effect(
                    work,
                    effect_layer,
                    layer.id,
                    &layer.name,
                    layer.version,
                    canvas,
                    input,
                    empty,
                    &results,
                )?,
            };
            let (result_binding, result_key) = match run {
                EffectRun::Ready(result) => result,
                EffectRun::Skipped => {
                    layer.result_key = 0;
                    continue;
                }
                EffectRun::Pending => return Ok(false),
            };
            layer.result_key = result_key;
            results.insert(layer.id, (result_binding, result_key));
            if !layer.visible {
                continue;
            }
            let replace: bool = matches!(&layer.content, LayerContent::Effect(effect) if !effect.generator);
            let mask_slot: Option<u32> =
                layer.mask.as_ref().filter(|mask| mask.enabled).map(|mask| mask.slot.texture.srv);
            let mask_key: u64 = if mask_slot.is_some() { layer.mask_version } else { 0 };
            let key: u64 =
                hash_of((input.1, result_key, layer.opacity.to_bits(), layer.blend, replace, canvas, mask_key));
            if key != layer.composite_key || layer.composite.is_none() {
                let mut next: usize = match layer.composite_progress {
                    Some((progress_key, next)) if progress_key == key => next,
                    _ => 0,
                };
                if next == 0 {
                    ensure_texture(work.gpu, &mut layer.composite, canvas, DOCUMENT_FORMAT)?;
                }
                let output: &Texture = layer.composite.as_ref().expect("ensured");
                let tiles: Vec<[u32; 4]> = dispatch_tiles(canvas, work.tile);
                while next < tiles.len() {
                    if work.budget == 0 {
                        layer.composite_progress = Some((key, next));
                        return Ok(false);
                    }
                    let [x, y, width, height] = tiles[next];
                    let constants: Vec<u32> = vec![
                        input.0.slot,
                        result_binding.slot,
                        output.uav.expect("storage texture"),
                        layer.blend.index(),
                        layer.opacity.clamp(0.0, 1.0).to_bits(),
                        replace as u32,
                        below.is_some() as u32,
                        mask_slot.is_some() as u32,
                        canvas[0],
                        canvas[1],
                        mask_slot.unwrap_or(0),
                        x,
                        y,
                        width,
                        height,
                    ];
                    let kernel: &Kernel = &self.blend_kernel;
                    let label: String = format!("blend {} '{}' tile {x},{y}", layer.id, layer.name);
                    let gpu: &Gpu = work.gpu;
                    work.submit(&label, |list| {
                        kernel.record_size(gpu, list, output, [width, height], &words_to_bytes(&constants), &[0; 16])
                    })?;
                    next += 1;
                }
                layer.composite_progress = None;
                layer.composite_key = key;
            }
            let output: &Texture = layer.composite.as_ref().expect("composited");
            below = Some((ImageBinding { slot: output.srv, size: canvas }, key));
            final_index = Some(index);
        }
        self.output_key = below.map(|(_, key)| key).unwrap_or(0);
        self.output_layer = final_index.map(|index: usize| self.layers[index].id);
        Ok(true)
    }

    /// The final composite as recorded by the last complete `composite` call.
    /// A transparent 1×1 texture (reads past it are 0 too): what shows with no visible layer.
    pub fn empty_srv(&self) -> u32 {
        self.empty.srv
    }

    pub fn output(&self) -> Option<&Texture> {
        let id: u64 = self.output_layer?;
        self.layers.iter().find(|layer: &&Layer| layer.id == id).and_then(|layer: &Layer| layer.composite.as_ref())
    }

    /// Composites everything now and reads the result back.
    pub fn render_image(&mut self, gpu: &Gpu) -> Result<LinearImage> {
        self.composite(gpu, usize::MAX)?;
        gpu.wait_idle()?;
        match self.output() {
            Some(texture) => texture::download_image(gpu, texture),
            _ => Ok(LinearImage {
                width: self.width,
                height: self.height,
                pixels: vec![half::f16::ZERO; (self.width * self.height * 4) as usize],
            }),
        }
    }
}

/// Runs an effect layer's passes (in tiles, within the budget) if anything they read changed.
#[allow(clippy::too_many_arguments)]
fn run_effect(
    work: &mut Work,
    effect_layer: &mut EffectLayer,
    layer_id: u64,
    layer_name: &str,
    layer_version: u64,
    canvas: [u32; 2],
    input: (ImageBinding, u64),
    empty: ImageBinding,
    results: &HashMap<u64, (ImageBinding, u64)>,
) -> Result<EffectRun> {
    if effect_layer.hang.is_some() {
        return Ok(EffectRun::Skipped);
    }
    let Some((compiled_version, compiled_effect, kernels)) = &effect_layer.compiled else {
        return Ok(EffectRun::Skipped);
    };
    let input: (ImageBinding, u64) = if effect_layer.generator { (empty, 0) } else { input };
    let (value_bits, param_images) = effect_inputs(
        work.gpu,
        compiled_effect,
        &effect_layer.values,
        &effect_layer.images,
        &mut effect_layer.files,
        empty,
        results,
    );
    let image_keys: Vec<u64> = param_images.iter().map(|(_, key)| *key).collect();
    let key: u64 =
        hash_of(("effect", layer_id, compiled_version, layer_version, &value_bits, input.1, &image_keys, canvas));
    let pass_count: usize = compiled_effect.passes.len();
    let output_ready: bool = effect_layer.pass_textures.get(pass_count - 1).is_some_and(Option::is_some);
    if key != effect_layer.last_result_key || !output_ready {
        let start: usize = match effect_layer.progress {
            Some((progress_key, next)) if progress_key == key => next,
            _ => 0,
        };
        let mut images: Vec<ImageBinding> = vec![input.0];
        images.extend(param_images.iter().map(|(binding, _)| *binding));
        let passes = PassRun { kernels, effect: compiled_effect, value_bits: &value_bits, images: &images, canvas };
        let prefix: String = format!("effect {layer_id} '{layer_name}'");
        match passes.run(work, &mut effect_layer.pass_textures, &prefix, start)? {
            Some(next) => {
                effect_layer.progress = Some((key, next));
                return Ok(EffectRun::Pending);
            }
            None => {
                effect_layer.progress = None;
                effect_layer.last_result_key = key;
            }
        }
    }
    let output: &Texture = effect_layer.pass_textures[pass_count - 1].as_ref().expect("ran");
    Ok(EffectRun::Ready((ImageBinding { slot: output.srv, size: canvas }, key)))
}

/// An effect's value parameters (constant words) and image parameter bindings with their keys.
fn effect_inputs(
    gpu: &Gpu,
    compiled_effect: &Effect,
    values: &[[f32; 4]],
    sources: &[ImageSource],
    files: &mut HashMap<String, std::result::Result<Texture, String>>,
    empty: ImageBinding,
    results: &HashMap<u64, (ImageBinding, u64)>,
) -> (Vec<[u32; 4]>, Vec<(ImageBinding, u64)>) {
    let mut param_images: Vec<(ImageBinding, u64)> = Vec::new();
    for (index, param) in compiled_effect.params.iter().enumerate() {
        if param.ty != ParamType::Image {
            continue;
        }
        let source: ImageSource = sources.get(index).cloned().unwrap_or(ImageSource::None);
        let bound: (ImageBinding, u64) = match &source {
            ImageSource::None => (empty, 0),
            ImageSource::Layer(id) => results.get(id).copied().unwrap_or((empty, 0)),
            ImageSource::File(file) => {
                let loaded = files.entry(file.hash.clone()).or_insert_with(|| load_file_texture(gpu, file));
                match loaded {
                    Ok(texture) => {
                        (ImageBinding { slot: texture.srv, size: [texture.width, texture.height] }, hash_of(&file.hash))
                    }
                    Err(_) => (empty, 0),
                }
            }
        };
        param_images.push(bound);
    }
    let value_bits: Vec<[u32; 4]> = effect::value_params(compiled_effect)
        .map(|(index, _)| {
            let value: [f32; 4] = values.get(index).copied().unwrap_or([0.0; 4]);
            match compiled_effect.params[index].ty {
                ParamType::Int => [value[0] as i32 as u32, 0, 0, 0],
                ParamType::Bool => [(value[0] != 0.0) as u32, 0, 0, 0],
                _ => value.map(f32::to_bits),
            }
        })
        .collect();
    (value_bits, param_images)
}

/// One run of a compiled effect's passes.
struct PassRun<'a> {
    kernels: &'a [Kernel],
    effect: &'a Effect,
    value_bits: &'a [[u32; 4]],
    /// `Input` then the image parameters.
    images: &'a [ImageBinding],
    canvas: [u32; 2],
}

impl PassRun<'_> {
    fn pass_size(&self, pass_index: usize) -> [u32; 2] {
        if pass_index + 1 == self.effect.passes.len() {
            self.canvas
        } else {
            self.effect.passes[pass_index].resolve_size(self.canvas)
        }
    }

    /// Every (pass, tile) in order.
    fn jobs(&self, tile: u32) -> Vec<(usize, [u32; 4])> {
        (0..self.effect.passes.len())
            .flat_map(|pass_index: usize| {
                dispatch_tiles(self.pass_size(pass_index), tile).into_iter().map(move |rect| (pass_index, rect))
            })
            .collect()
    }

    /// Submits the jobs from `start` (one tile each) into `pass_textures` (the last pass is canvas-sized); returns
    /// the next job when the budget ran out.
    fn run(
        &self,
        work: &mut Work,
        pass_textures: &mut Vec<Option<Texture>>,
        prefix: &str,
        start: usize,
    ) -> Result<Option<usize>> {
        let pass_count: usize = self.effect.passes.len();
        pass_textures.resize_with(pass_count.max(pass_textures.len()), || None);
        let b0: Vec<u8> = self.value_bits.iter().flatten().flat_map(|word: &u32| word.to_le_bytes()).collect();
        let b0: Vec<u8> = if b0.is_empty() { vec![0; 16] } else { b0 };
        let jobs: Vec<(usize, [u32; 4])> = self.jobs(work.tile);
        for (job, (pass_index, [x, y, width, height])) in jobs.iter().copied().enumerate().skip(start) {
            if work.budget == 0 {
                return Ok(Some(job));
            }
            let size: [u32; 2] = self.pass_size(pass_index);
            let pass = &self.effect.passes[pass_index];
            if x == 0 && y == 0 {
                ensure_texture(work.gpu, &mut pass_textures[pass_index], size, pass_format(pass.format))?;
            }
            let mut images: Vec<ImageBinding> = self.images.to_vec();
            for earlier in &pass_textures[..pass_index] {
                let texture: &Texture = earlier.as_ref().expect("earlier passes ran");
                images.push(ImageBinding { slot: texture.srv, size: [texture.width, texture.height] });
            }
            let output: &Texture = pass_textures[pass_index].as_ref().expect("ensured");
            let mut system: Vec<u32> =
                vec![output.uav.expect("storage texture"), size[0], size[1], 0, x, y, width, height];
            for image in &images {
                system.extend([image.slot, image.size[0], image.size[1], 0]);
            }
            let kernel: &Kernel = &self.kernels[pass_index];
            let label: String = format!("{prefix} pass {pass_index} '{}' tile {x},{y}", pass.name);
            let gpu: &Gpu = work.gpu;
            work.submit(&label, |list| {
                kernel.record_size(gpu, list, output, [width, height], &b0, &words_to_bytes(&system))
            })?;
        }
        Ok(None)
    }
}

/// Loads an image input (an upload of its own).
/// Uploads a rectangle into a texture resting in `SHADER_RESOURCE_STATE` (waits for the copy).
/// `upload_region` for raw words (f16 bits or u16 mask values).
fn upload_words(gpu: &Gpu, texture: &Texture, x: u32, y: u32, width: u32, height: u32, words: &[u16]) -> Result<()> {
    let halves: &[half::f16] = unsafe { std::slice::from_raw_parts(words.as_ptr() as *const half::f16, words.len()) };
    upload_region(gpu, texture, x, y, width, height, halves)
}

fn upload_region(
    gpu: &Gpu,
    texture: &Texture,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    pixels: &[half::f16],
) -> Result<()> {
    use crate::gpu::transition;
    use crate::texture::SHADER_RESOURCE_STATE;
    use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_STATE_COPY_DEST, ID3D12Resource};
    let mut upload: Option<ID3D12Resource> = None;
    gpu.immediate(|list: &ID3D12GraphicsCommandList| {
        unsafe {
            list.ResourceBarrier(&[transition(
                &texture.resource,
                SHADER_RESOURCE_STATE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )])
        };
        upload = Some(gpu.record_upload(
            list,
            &texture.resource,
            texture.format,
            x,
            y,
            width,
            height,
            texture::halves_as_bytes(pixels),
        )?);
        unsafe {
            list.ResourceBarrier(&[transition(
                &texture.resource,
                D3D12_RESOURCE_STATE_COPY_DEST,
                SHADER_RESOURCE_STATE,
            )])
        };
        Ok(())
    })
}

fn load_file_texture(gpu: &Gpu, file: &FileImage) -> std::result::Result<Texture, String> {
    let bytes: &Arc<Vec<u8>> = file.bytes.as_ref().ok_or_else(|| format!("{} is missing", file.path.display()))?;
    let loaded = image_io::load_bytes_on(gpu, bytes, &file.path).map_err(|error| format!("{error:#}"))?;
    texture::upload_image(gpu, &loaded.image).map_err(|error| format!("{error:#}"))
}
