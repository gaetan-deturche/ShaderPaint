//! Project files: one zip holding `project.json` (the document's structure: layers, blend modes, masks, effects
//! with their whole parameter tables, values, image bindings and pass code, and the undo history's entries) plus
//! an EXR per pixel layer (RGBA half, exact) and mask (one f32 channel, exact for 16-bit values), the history's
//! tile snapshots packed in one blob, its images (shared with the layers: one EXR per image), and every image
//! input file's original bytes, once per content hash. The format id and version are read first, so a newer file
//! is refused with a clear message; version 1 (no history, image inputs by path) still loads. Files are written
//! atomically (temp file, then rename). Recovery files are project files with a `recovery_of` record, written by
//! `Autosaver` off the UI thread.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::effect::Effect;
use crate::history::{Change, ContentState, DocState, EntryData, HistoryData};
use crate::image_io::LinearImage;
use crate::layers::{
    BlendMode, CanvasImages, CpuContent, CpuLayer, CpuStack, DISPATCH_TILE, EffectData, FileImage, ImageSource,
    TileChange, TileTarget,
};
use crate::mask::MaskImage;

pub const EXTENSION: &str = "shaderpaint";
pub const RECOVERY_EXTENSION: &str = "shaderpaint-recovery";
pub const FORMAT_ID: &str = "shaderpaint-project";
/// The version this build writes and the newest it reads. 2: the undo history, embedded image inputs.
pub const FORMAT_VERSION: u32 = 2;
const JSON_ENTRY: &str = "project.json";
const SELECTION_ENTRY: &str = "selection.exr";
const TILES_ENTRY: &str = "history/tiles.bin";

/// `project.json`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ProjectJson {
    pub format: String,
    pub version: u32,
    pub width: u32,
    pub height: u32,
    /// Bottom first.
    pub layers: Vec<LayerJson>,
    /// The selection mask's entry, when something is selected.
    pub selection: Option<String>,
    pub selected_layer: Option<u64>,
    pub edit_mask: bool,
    /// Recovery files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_of: Option<RecoveryInfo>,
    /// Embedded image input files, one per content hash.
    #[serde(default)]
    pub files: Vec<FileJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryJson>,
}

/// An embedded image input: its zip entry holds the original file's bytes.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct FileJson {
    pub hash: String,
    pub entry: String,
    /// Where it was read from (information only).
    pub path: PathBuf,
}

/// The undo history: entries oldest first, `position` applied.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct HistoryJson {
    pub position: usize,
    pub dropped: usize,
    /// The state the applied entries lead to (the document's).
    pub current: DocState,
    pub entries: Vec<EntryJson>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct EntryJson {
    pub label: String,
    /// Its memory cost (the budget).
    pub bytes: usize,
    pub change: ChangeJson,
}

/// A history entry; images are zip entries (shared), tiles are ranges of `history/tiles.bin`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChangeJson {
    State { before: DocState, after: DocState, pixels: Vec<(u64, String)>, masks: Vec<(u64, String)> },
    Tiles { target: TileTarget, tiles: Vec<TileJson> },
    Selection { before: DocState, after: DocState, tiles: Vec<TileJson> },
    Canvas { before: CanvasJson, after: CanvasJson },
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct CanvasJson {
    pub state: DocState,
    pub pixels: Vec<(u64, String)>,
    pub masks: Vec<(u64, String)>,
    pub selection: String,
}

/// A tile's words before and after: (offset, count) in u16 words of `history/tiles.bin` (little-endian).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct TileJson {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub before: (u64, u64),
    pub after: (u64, u64),
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct LayerJson {
    pub id: u64,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    pub blend: BlendMode,
    pub mask: Option<MaskJson>,
    pub content: ContentJson,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct MaskJson {
    pub file: String,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentJson {
    Pixels {
        file: String,
    },
    Effect {
        /// No `Input`: draws over what is below.
        generator: bool,
        /// The parameter table, Common and the pass tabs.
        effect: Effect,
        /// Current values, one per parameter.
        values: Vec<[f32; 4]>,
        /// Image parameter bindings, one per parameter.
        images: Vec<ImageSource>,
        /// "disabled: GPU hang" and why.
        disabled: Option<String>,
    },
}

/// What a recovery file belongs to.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RecoveryInfo {
    /// The document's own file (None: never saved).
    pub document: Option<PathBuf>,
    /// The title it had.
    pub name: String,
    /// The process that wrote it (a running instance's files are not offered).
    pub pid: u32,
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
}

/// Document state saved with the layers.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct DocumentState {
    pub selected_layer: Option<u64>,
    pub edit_mask: bool,
}

/// A loaded project.
pub struct Project {
    pub stack: CpuStack,
    pub document: DocumentState,
    /// None: a version-1 file (start a new history).
    pub history: Option<HistoryData>,
    pub json: ProjectJson,
}

fn pixels_entry(id: u64) -> String {
    format!("layers/{id}.exr")
}

fn mask_entry(id: u64) -> String {
    format!("masks/{id}.exr")
}

/// `project.json` for a document.
pub fn describe(cpu: &CpuStack, document: &DocumentState, recovery: Option<&RecoveryInfo>) -> ProjectJson {
    let layers: Vec<LayerJson> = cpu
        .layers
        .iter()
        .map(|layer: &CpuLayer| LayerJson {
            id: layer.id,
            name: layer.name.clone(),
            visible: layer.visible,
            opacity: layer.opacity,
            blend: layer.blend,
            mask: layer.mask.as_ref().map(|(_, enabled)| MaskJson { file: mask_entry(layer.id), enabled: *enabled }),
            content: match &layer.content {
                CpuContent::Pixel(_) => ContentJson::Pixels { file: pixels_entry(layer.id) },
                CpuContent::Effect(data) => ContentJson::Effect {
                    generator: data.generator,
                    effect: data.effect.clone(),
                    values: data.values.clone(),
                    images: data.images.clone(),
                    disabled: data.hang.clone(),
                },
            },
        })
        .collect();
    ProjectJson {
        format: FORMAT_ID.into(),
        version: FORMAT_VERSION,
        width: cpu.width,
        height: cpu.height,
        layers,
        selection: cpu.selection_active.then(|| SELECTION_ENTRY.to_string()),
        selected_layer: document.selected_layer,
        edit_mask: document.edit_mask,
        recovery_of: recovery.cloned(),
        files: Vec::new(),
        history: None,
    }
}

/// Every embedded image input of the document and its history, by content hash.
fn embedded_files(cpu: &CpuStack, history: Option<&HistoryData>) -> BTreeMap<String, FileImage> {
    let mut files: BTreeMap<String, FileImage> = BTreeMap::new();
    let mut add = |source: &ImageSource| {
        if let ImageSource::File(file) = source
            && file.bytes.is_some()
        {
            files.entry(file.hash.clone()).or_insert_with(|| file.clone());
        }
    };
    for layer in &cpu.layers {
        if let CpuContent::Effect(data) = &layer.content {
            data.images.iter().for_each(&mut add);
        }
    }
    if let Some(history) = history {
        let mut states: Vec<&DocState> = vec![&history.current];
        for entry in &history.entries {
            match &*entry.change {
                Change::State { before, after, .. } | Change::Selection { before, after, .. } => {
                    states.extend([before, after]);
                }
                Change::Canvas { before, after } => states.extend([&before.0, &after.0]),
                Change::Tiles { .. } => {}
            }
        }
        for state in states {
            for layer in &state.layers {
                if let ContentState::Effect { images, .. } = &layer.content {
                    images.iter().for_each(&mut add);
                }
            }
        }
    }
    files
}

fn file_entry(file: &FileImage) -> String {
    let extension: String = file
        .path
        .extension()
        .map_or("bin".into(), |extension| extension.to_string_lossy().to_lowercase())
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    format!("files/{}.{extension}", file.hash)
}

fn encode_pixels(image: &LinearImage) -> Result<Vec<u8>> {
    use exr::prelude::*;
    let width: usize = image.width as usize;
    let channels = SpecificChannels::rgba(|position: Vec2<usize>| {
        let start: usize = (position.y() * width + position.x()) * 4;
        let texel: &[f16] = &image.pixels[start..start + 4];
        (texel[0], texel[1], texel[2], texel[3])
    });
    let encoded =
        Image::from_encoded_channels((image.width as usize, image.height as usize), Encoding::SMALL_LOSSLESS, channels);
    let mut bytes: Cursor<Vec<u8>> = Cursor::new(Vec::new());
    encoded.write().to_buffered(&mut bytes).map_err(|error| anyhow!("EXR: {error}"))?;
    Ok(bytes.into_inner())
}

fn decode_pixels(bytes: &[u8]) -> Result<LinearImage> {
    use exr::prelude::*;
    let image = read()
        .no_deep_data()
        .largest_resolution_level()
        .rgba_channels(
            |resolution: Vec2<usize>, _: &RgbaChannels| {
                (resolution, vec![f16::ZERO; resolution.width() * resolution.height() * 4])
            },
            |(resolution, pixels): &mut (Vec2<usize>, Vec<f16>),
             position: Vec2<usize>,
             (r, g, b, a): (f16, f16, f16, f16)| {
                let start: usize = (position.y() * resolution.width() + position.x()) * 4;
                pixels[start..start + 4].copy_from_slice(&[r, g, b, a]);
            },
        )
        .first_valid_layer()
        .all_attributes()
        .from_buffered(Cursor::new(bytes))
        .map_err(|error| anyhow!("EXR: {error}"))?;
    let (size, pixels) = image.layer_data.channel_data.pixels;
    Ok(LinearImage { width: size.width() as u32, height: size.height() as u32, pixels })
}

fn encode_mask(mask: &MaskImage) -> Result<Vec<u8>> {
    use exr::prelude::*;
    let width: usize = mask.width as usize;
    let channels = SpecificChannels::build().with_channel("Y").with_pixel_fn(|position: Vec2<usize>| {
        (mask.values[position.y() * width + position.x()] as f32 / crate::mask::FULL as f32,)
    });
    let encoded =
        Image::from_encoded_channels((mask.width as usize, mask.height as usize), Encoding::SMALL_LOSSLESS, channels);
    let mut bytes: Cursor<Vec<u8>> = Cursor::new(Vec::new());
    encoded.write().to_buffered(&mut bytes).map_err(|error| anyhow!("EXR: {error}"))?;
    Ok(bytes.into_inner())
}

fn decode_mask(bytes: &[u8]) -> Result<MaskImage> {
    use exr::prelude::*;
    let image = read()
        .no_deep_data()
        .largest_resolution_level()
        .specific_channels()
        .required("Y")
        .collect_pixels(
            |resolution: Vec2<usize>, _| (resolution, vec![0_u16; resolution.width() * resolution.height()]),
            |(resolution, values): &mut (Vec2<usize>, Vec<u16>), position: Vec2<usize>, (value,): (f32,)| {
                values[position.y() * resolution.width() + position.x()] =
                    (value.clamp(0.0, 1.0) * crate::mask::FULL as f32).round() as u16;
            },
        )
        .first_valid_layer()
        .all_attributes()
        .from_buffered(Cursor::new(bytes))
        .map_err(|error| anyhow!("EXR: {error}"))?;
    let (size, values) = image.layer_data.channel_data.pixels;
    Ok(MaskImage { width: size.width() as u32, height: size.height() as u32, values })
}

/// Writes zip entries, each image once (by `Arc` identity: the layers and the history entries share them).
struct ProjectWriter<W: Write + Seek> {
    zip: zip::ZipWriter<W>,
    stored: zip::write::SimpleFileOptions,
    pixels: HashMap<usize, String>,
    masks: HashMap<usize, String>,
    count: usize,
}

impl<W: Write + Seek> ProjectWriter<W> {
    fn entry(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        self.zip.start_file(name, self.stored)?;
        self.zip.write_all(bytes)?;
        Ok(())
    }

    fn pixels(&mut self, image: &Arc<LinearImage>, name: Option<String>) -> Result<String> {
        let key: usize = Arc::as_ptr(image) as usize;
        if let Some(existing) = self.pixels.get(&key) {
            return Ok(existing.clone());
        }
        self.count += 1;
        let name: String = name.unwrap_or_else(|| format!("history/images/{}.exr", self.count));
        self.entry(&name, &encode_pixels(image)?)?;
        self.pixels.insert(key, name.clone());
        Ok(name)
    }

    fn mask(&mut self, mask: &Arc<MaskImage>, name: Option<String>) -> Result<String> {
        let key: usize = Arc::as_ptr(mask) as usize;
        if let Some(existing) = self.masks.get(&key) {
            return Ok(existing.clone());
        }
        self.count += 1;
        let name: String = name.unwrap_or_else(|| format!("history/masks/{}.exr", self.count));
        self.entry(&name, &encode_mask(mask)?)?;
        self.masks.insert(key, name.clone());
        Ok(name)
    }

    /// (layer id, entry) pairs, by id (JSON object keys would be strings).
    fn pixel_map(&mut self, images: &HashMap<u64, Arc<LinearImage>>) -> Result<Vec<(u64, String)>> {
        let mut ids: Vec<u64> = images.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter().map(|id| Ok((id, self.pixels(&images[&id], None)?))).collect()
    }

    fn mask_map(&mut self, masks: &HashMap<u64, Arc<MaskImage>>) -> Result<Vec<(u64, String)>> {
        let mut ids: Vec<u64> = masks.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter().map(|id| Ok((id, self.mask(&masks[&id], None)?))).collect()
    }

    fn canvas(&mut self, state: &DocState, images: &CanvasImages) -> Result<CanvasJson> {
        Ok(CanvasJson {
            state: state.clone(),
            pixels: self.pixel_map(&images.pixels)?,
            masks: self.mask_map(&images.masks)?,
            selection: self.mask(&images.selection, None)?,
        })
    }
}

fn pack_tiles(tiles: &[TileChange], blob: &mut Vec<u8>) -> Vec<TileJson> {
    let mut push = |words: &[u16]| -> (u64, u64) {
        let offset: u64 = (blob.len() / 2) as u64;
        blob.extend(words.iter().flat_map(|word: &u16| word.to_le_bytes()));
        (offset, words.len() as u64)
    };
    tiles
        .iter()
        .map(|tile: &TileChange| TileJson {
            x: tile.x,
            y: tile.y,
            width: tile.width,
            height: tile.height,
            before: push(&tile.before),
            after: push(&tile.after),
        })
        .collect()
}

/// Writes a document (and its undo history) as a project or recovery file into `writer`.
pub fn write(
    cpu: &CpuStack,
    document: &DocumentState,
    history: Option<&HistoryData>,
    recovery: Option<&RecoveryInfo>,
    writer: impl Write + Seek,
) -> Result<()> {
    use zip::write::SimpleFileOptions;
    let mut json: ProjectJson = describe(cpu, document, recovery);
    let mut out: ProjectWriter<_> = ProjectWriter {
        zip: zip::ZipWriter::new(writer),
        // EXR entries and image files are compressed already
        stored: SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).large_file(true),
        pixels: HashMap::new(),
        masks: HashMap::new(),
        count: 0,
    };
    // An image shared with another (a mask made from the selection) is written once: the JSON names that entry
    for (layer, described) in cpu.layers.iter().zip(&mut json.layers) {
        if let (CpuContent::Pixel(image), ContentJson::Pixels { file }) = (&layer.content, &mut described.content) {
            *file = out.pixels(image, Some(pixels_entry(layer.id)))?;
        }
        if let (Some((mask, _)), Some(described)) = (&layer.mask, &mut described.mask) {
            described.file = out.mask(mask, Some(mask_entry(layer.id)))?;
        }
    }
    if cpu.selection_active {
        json.selection = Some(out.mask(&cpu.selection, Some(SELECTION_ENTRY.to_string()))?);
    }
    for file in embedded_files(cpu, history).values() {
        let entry: String = file_entry(file);
        out.entry(&entry, file.bytes.as_ref().expect("embedded"))?;
        json.files.push(FileJson { hash: file.hash.clone(), entry, path: file.path.clone() });
    }
    if let Some(history) = history {
        let mut blob: Vec<u8> = Vec::new();
        let mut entries: Vec<EntryJson> = Vec::with_capacity(history.entries.len());
        for entry in &history.entries {
            let change: ChangeJson = match &*entry.change {
                Change::State { before, after, pixels, masks } => ChangeJson::State {
                    before: before.clone(),
                    after: after.clone(),
                    pixels: out.pixel_map(pixels)?,
                    masks: out.mask_map(masks)?,
                },
                Change::Tiles { target, tiles } => {
                    ChangeJson::Tiles { target: *target, tiles: pack_tiles(tiles, &mut blob) }
                }
                Change::Selection { before, after, tiles } => ChangeJson::Selection {
                    before: before.clone(),
                    after: after.clone(),
                    tiles: pack_tiles(tiles, &mut blob),
                },
                Change::Canvas { before, after } => ChangeJson::Canvas {
                    before: out.canvas(&before.0, &before.1)?,
                    after: out.canvas(&after.0, &after.1)?,
                },
            };
            entries.push(EntryJson { label: entry.label.clone(), bytes: entry.bytes, change });
        }
        // The tile words: one entry, lightly compressed (f16 and mask words shrink some)
        let deflated: SimpleFileOptions = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(1))
            .large_file(true);
        out.zip.start_file(TILES_ENTRY, deflated)?;
        out.zip.write_all(&blob)?;
        json.history = Some(HistoryJson {
            position: history.position,
            dropped: history.dropped,
            current: history.current.clone(),
            entries,
        });
    }
    let deflated: SimpleFileOptions =
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).large_file(true);
    out.zip.start_file(JSON_ENTRY, deflated)?;
    out.zip.write_all(serde_json::to_string_pretty(&json)?.as_bytes())?;
    out.zip.finish()?.flush()?;
    Ok(())
}

fn entry_bytes<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Result<Vec<u8>> {
    let mut entry = zip.by_name(name).with_context(|| format!("the project has no {name}"))?;
    let mut bytes: Vec<u8> = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes).with_context(|| format!("can't read {name}"))?;
    Ok(bytes)
}

/// `project.json`, after checking the format id and version.
fn read_json<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Result<ProjectJson> {
    let bytes: Vec<u8> = entry_bytes(zip, JSON_ENTRY).context("not a ShaderPaint project")?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).context("project.json is not valid JSON")?;
    if value.get("format").and_then(serde_json::Value::as_str) != Some(FORMAT_ID) {
        bail!("not a ShaderPaint project (format id missing)");
    }
    let version: u64 = value.get("version").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if version > FORMAT_VERSION as u64 {
        bail!(
            "this project was made by a newer ShaderPaint (file format {version}; this version reads up to \
             {FORMAT_VERSION}): update ShaderPaint to open it"
        );
    }
    // From the bytes: integer map keys (layer ids) are strings in JSON, which only the text parser converts
    serde_json::from_slice(&bytes).context("project.json doesn't match the project format")
}

/// Reads zip entries, each image once (shared `Arc`s, as when saved).
struct ProjectReader<'a, R: Read + Seek> {
    zip: &'a mut zip::ZipArchive<R>,
    pixels: HashMap<String, Arc<LinearImage>>,
    masks: HashMap<String, Arc<MaskImage>>,
    size: (u32, u32),
}

impl<R: Read + Seek> ProjectReader<'_, R> {
    fn pixels(&mut self, name: &str, size: Option<(u32, u32)>) -> Result<Arc<LinearImage>> {
        if let Some(image) = self.pixels.get(name) {
            return Ok(image.clone());
        }
        let image: Arc<LinearImage> = Arc::new(decode_pixels(&entry_bytes(self.zip, name)?).context(name.to_string())?);
        if let Some((width, height)) = size {
            anyhow::ensure!(image.width == width && image.height == height, "{name} is not the canvas size");
        }
        self.pixels.insert(name.to_string(), image.clone());
        Ok(image)
    }

    fn mask(&mut self, name: &str, size: Option<(u32, u32)>) -> Result<Arc<MaskImage>> {
        if let Some(mask) = self.masks.get(name) {
            return Ok(mask.clone());
        }
        let mask: Arc<MaskImage> = Arc::new(decode_mask(&entry_bytes(self.zip, name)?).context(name.to_string())?);
        if let Some((width, height)) = size {
            anyhow::ensure!(mask.width == width && mask.height == height, "{name} is not the canvas size");
        }
        self.masks.insert(name.to_string(), mask.clone());
        Ok(mask)
    }

    fn pixel_map(&mut self, names: &[(u64, String)]) -> Result<HashMap<u64, Arc<LinearImage>>> {
        names.iter().map(|(id, name)| Ok((*id, self.pixels(name, None)?))).collect()
    }

    fn mask_map(&mut self, names: &[(u64, String)]) -> Result<HashMap<u64, Arc<MaskImage>>> {
        names.iter().map(|(id, name)| Ok((*id, self.mask(name, None)?))).collect()
    }

    fn canvas(&mut self, canvas: &CanvasJson) -> Result<(DocState, CanvasImages)> {
        let images: CanvasImages = CanvasImages {
            pixels: self.pixel_map(&canvas.pixels)?,
            masks: self.mask_map(&canvas.masks)?,
            selection: self.mask(&canvas.selection, None)?,
        };
        Ok((canvas.state.clone(), images))
    }
}

/// Gives an image input its embedded bytes; a version-1 binding (a bare path) reads the file if it is still there.
fn attach(source: &mut ImageSource, files: &HashMap<String, Arc<Vec<u8>>>) {
    let ImageSource::File(file) = source else {
        return;
    };
    if file.hash.is_empty() {
        if let Ok(read) = FileImage::read(&file.path) {
            *file = read;
        }
        return;
    }
    file.bytes = files.get(&file.hash).cloned();
}

fn attach_state(state: &mut DocState, files: &HashMap<String, Arc<Vec<u8>>>) {
    for layer in &mut state.layers {
        if let ContentState::Effect { images, .. } = &mut layer.content {
            images.iter_mut().for_each(|source| attach(source, files));
        }
    }
}

fn unpack_tiles(tiles: &[TileJson], words: &[u16]) -> Result<Vec<TileChange>> {
    let range = |(offset, count): (u64, u64)| -> Result<Vec<u16>> {
        let (start, end): (usize, usize) = (offset as usize, (offset + count) as usize);
        anyhow::ensure!(end <= words.len(), "a history tile points past the tile data");
        Ok(words[start..end].to_vec())
    };
    tiles
        .iter()
        .map(|tile: &TileJson| {
            Ok(TileChange {
                x: tile.x,
                y: tile.y,
                width: tile.width,
                height: tile.height,
                before: range(tile.before)?,
                after: range(tile.after)?,
            })
        })
        .collect()
}

/// Reads a project (or recovery) file.
pub fn read(reader: impl Read + Seek) -> Result<Project> {
    let mut zip = zip::ZipArchive::new(reader).context("not a ShaderPaint project (not a zip file)")?;
    let mut json: ProjectJson = read_json(&mut zip)?;
    let (width, height): (u32, u32) = (json.width, json.height);
    anyhow::ensure!(width > 0 && height > 0 && width <= 65536 && height <= 65536, "bad canvas size {width}×{height}");
    let mut files: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
    for file in &json.files {
        files.insert(file.hash.clone(), Arc::new(entry_bytes(&mut zip, &file.entry)?));
    }
    let mut input =
        ProjectReader { zip: &mut zip, pixels: HashMap::new(), masks: HashMap::new(), size: (width, height) };
    let canvas: Option<(u32, u32)> = Some(input.size);
    let mut ids: HashSet<u64> = HashSet::new();
    let mut layers: Vec<CpuLayer> = Vec::new();
    for layer in &json.layers {
        anyhow::ensure!(ids.insert(layer.id), "layer id {} appears twice", layer.id);
        let content: CpuContent = match &layer.content {
            ContentJson::Pixels { file } => {
                CpuContent::Pixel(input.pixels(file, canvas).with_context(|| format!("layer '{}'", layer.name))?)
            }
            ContentJson::Effect { generator, effect, values, images, disabled } => {
                let mut images: Vec<ImageSource> = images.clone();
                images.iter_mut().for_each(|source| attach(source, &files));
                CpuContent::Effect(Box::new(EffectData {
                    effect: effect.clone(),
                    generator: *generator,
                    values: values.clone(),
                    images,
                    hang: disabled.clone(),
                }))
            }
        };
        let mask: Option<(Arc<MaskImage>, bool)> = match &layer.mask {
            Some(mask) => Some((
                input.mask(&mask.file, canvas).with_context(|| format!("layer '{}' mask", layer.name))?,
                mask.enabled,
            )),
            None => None,
        };
        layers.push(CpuLayer {
            id: layer.id,
            name: layer.name.clone(),
            visible: layer.visible,
            opacity: layer.opacity,
            blend: layer.blend,
            version: 1,
            mask,
            mask_version: 1,
            content,
        });
    }
    let selection: Arc<MaskImage> = match &json.selection {
        Some(file) => input.mask(file, canvas).context("the selection")?,
        None => Arc::new(MaskImage::filled(width, height, 0)),
    };
    let history: Option<HistoryData> = match json.history.take() {
        Some(mut saved) => {
            let words: Vec<u16> = match input.zip.index_for_name(TILES_ENTRY) {
                Some(_) => entry_bytes(input.zip, TILES_ENTRY)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair: &[u8; 2]| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect(),
                None => Vec::new(),
            };
            attach_state(&mut saved.current, &files);
            let mut entries: Vec<EntryData> = Vec::with_capacity(saved.entries.len());
            for entry in &mut saved.entries {
                let change: Change = match &mut entry.change {
                    ChangeJson::State { before, after, pixels, masks } => {
                        attach_state(before, &files);
                        attach_state(after, &files);
                        Change::State {
                            before: before.clone(),
                            after: after.clone(),
                            pixels: input.pixel_map(pixels)?,
                            masks: input.mask_map(masks)?,
                        }
                    }
                    ChangeJson::Tiles { target, tiles } => {
                        Change::Tiles { target: *target, tiles: unpack_tiles(tiles, &words)? }
                    }
                    ChangeJson::Selection { before, after, tiles } => {
                        attach_state(before, &files);
                        attach_state(after, &files);
                        Change::Selection {
                            before: before.clone(),
                            after: after.clone(),
                            tiles: unpack_tiles(tiles, &words)?,
                        }
                    }
                    ChangeJson::Canvas { before, after } => {
                        attach_state(&mut before.state, &files);
                        attach_state(&mut after.state, &files);
                        Change::Canvas { before: input.canvas(before)?, after: input.canvas(after)? }
                    }
                };
                entries.push(EntryData { label: entry.label.clone(), bytes: entry.bytes, change: Arc::new(change) });
            }
            let history: HistoryData = HistoryData {
                entries,
                position: saved.position,
                dropped: saved.dropped,
                current: saved.current.clone(),
            };
            json.history = Some(saved);
            Some(history)
        }
        None => None,
    };
    let stack: CpuStack = CpuStack {
        width,
        height,
        next_id: ids.iter().max().map_or(1, |id: &u64| id + 1),
        layers,
        dispatches: 0,
        removed_pixels: Default::default(),
        removed_masks: Default::default(),
        selection,
        selection_active: json.selection.is_some(),
        tile_size: DISPATCH_TILE,
    };
    let document: DocumentState =
        DocumentState { selected_layer: json.selected_layer.filter(|id| ids.contains(id)), edit_mask: json.edit_mask };
    Ok(Project { stack, document, history, json })
}

/// Writes `path` through a temp file in the same folder, renamed over it once complete: a failure or a crash
/// mid-write leaves the previous file untouched.
pub fn write_atomically(path: &Path, write: impl FnOnce(&mut BufWriter<File>) -> Result<()>) -> Result<()> {
    let name: String = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let temp: PathBuf = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let written: Result<()> = (|| {
        let file: File = File::create(&temp).with_context(|| format!("can't create {}", temp.display()))?;
        let mut writer: BufWriter<File> = BufWriter::new(file);
        write(&mut writer)?;
        let file: File = writer.into_inner().map_err(|error| anyhow!("{}", error.error()))?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error.context(format!("can't write {}", path.display())));
    }
    std::fs::rename(&temp, path).with_context(|| format!("can't replace {}", path.display()))
}

/// Saves a project file (atomically), with the undo history when given.
pub fn save(path: &Path, cpu: &CpuStack, document: &DocumentState, history: Option<&HistoryData>) -> Result<()> {
    write_atomically(path, |writer: &mut BufWriter<File>| write(cpu, document, history, None, writer))
}

pub fn load(path: &Path) -> Result<Project> {
    let file: File = File::open(path).with_context(|| format!("can't open {}", path.display()))?;
    read(std::io::BufReader::new(file)).with_context(|| format!("can't open {}", path.display()))
}

pub fn is_project(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case(EXTENSION) || extension.eq_ignore_ascii_case(RECOVERY_EXTENSION)
    })
}

/// Where recovery files go: `SHADERPAINT_RECOVERY_DIR`, else `%LOCALAPPDATA%\ShaderPaint\Recovery`.
pub fn recovery_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SHADERPAINT_RECOVERY_DIR") {
        return PathBuf::from(dir);
    }
    let base: PathBuf = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("ShaderPaint").join("Recovery")
}

pub fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// A recovery file left by an instance that didn't close cleanly.
#[derive(Clone, PartialEq, Debug)]
pub struct Recovery {
    pub path: PathBuf,
    pub info: RecoveryInfo,
}

fn process_running(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code: u32 = 0;
        let alive: bool = GetExitCodeProcess(process, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(process);
        alive
    }
}

/// The recovery files in `dir` worth offering: not another running instance's (nor this one's), and newer than
/// the document they belong to (older ones are deleted: that document was saved since).
pub fn find_recoveries(dir: &Path) -> Vec<Recovery> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<Recovery> = Vec::new();
    for entry in entries.flatten() {
        let path: PathBuf = entry.path();
        if !path.extension().is_some_and(|extension| extension == RECOVERY_EXTENSION) {
            continue;
        }
        let info: Option<RecoveryInfo> = File::open(&path)
            .ok()
            .and_then(|file| zip::ZipArchive::new(std::io::BufReader::new(file)).ok())
            .and_then(|mut zip| read_json(&mut zip).ok())
            .and_then(|json| json.recovery_of);
        let Some(info) = info else {
            continue;
        };
        if info.pid == std::process::id() || process_running(info.pid) {
            continue;
        }
        let modified = |path: &Path| std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok();
        let stale: bool = match (&info.document, modified(&path)) {
            (Some(document), Some(recovered)) => modified(document).is_some_and(|saved| saved >= recovered),
            _ => false,
        };
        if stale {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        found.push(Recovery { path, info });
    }
    found.sort_by_key(|recovery: &Recovery| std::cmp::Reverse(recovery.info.saved_at));
    found
}

enum AutosaveJob {
    Save {
        path: PathBuf,
        stack: Box<CpuStack>,
        document: DocumentState,
        history: Option<Box<HistoryData>>,
        info: RecoveryInfo,
    },
    Delete(PathBuf),
}

/// Writes recovery files on a thread of its own, from CPU snapshots (painting doesn't wait for the EXR encoding).
/// Only the newest pending snapshot is written; deletes run in order with the saves.
pub struct Autosaver {
    jobs: Option<Sender<AutosaveJob>>,
    /// Finished saves: the file and the error, if any.
    pub done: Receiver<(PathBuf, std::result::Result<(), String>)>,
    thread: Option<JoinHandle<()>>,
}

impl Default for Autosaver {
    fn default() -> Autosaver {
        Autosaver::new()
    }
}

impl Autosaver {
    pub fn new() -> Autosaver {
        let (jobs, inbox): (Sender<AutosaveJob>, Receiver<AutosaveJob>) = channel();
        let (outbox, done) = channel();
        let thread: JoinHandle<()> = std::thread::Builder::new()
            .name("autosave".into())
            .spawn(move || {
                while let Ok(mut job) = inbox.recv() {
                    // A newer snapshot of the same file replaces an older one still waiting
                    while let Ok(next) = inbox.try_recv() {
                        match (&job, &next) {
                            (AutosaveJob::Save { path, .. }, AutosaveJob::Save { path: next_path, .. })
                                if path == next_path =>
                            {
                                job = next
                            }
                            _ => {
                                run_job(job, &outbox);
                                job = next;
                            }
                        }
                    }
                    run_job(job, &outbox);
                }
            })
            .expect("autosave thread");
        Autosaver { jobs: Some(jobs), done, thread: Some(thread) }
    }

    /// Queues a recovery file from a snapshot (`LayerStack::snapshot`, `History::data`: both share their data).
    pub fn save(
        &self,
        path: PathBuf,
        stack: CpuStack,
        document: DocumentState,
        history: Option<HistoryData>,
        info: RecoveryInfo,
    ) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(AutosaveJob::Save {
                path,
                stack: Box::new(stack),
                document,
                history: history.map(Box::new),
                info,
            });
        }
    }

    pub fn delete(&self, path: PathBuf) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(AutosaveJob::Delete(path));
        }
    }

    /// Finishes the queued work.
    pub fn finish(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Autosaver {
    fn drop(&mut self) {
        self.finish();
    }
}

fn run_job(job: AutosaveJob, outbox: &Sender<(PathBuf, std::result::Result<(), String>)>) {
    match job {
        AutosaveJob::Save { path, stack, document, history, info } => {
            let written: Result<()> =
                path.parent().map_or(Ok(()), |dir| std::fs::create_dir_all(dir).map_err(Into::into)).and_then(|_| {
                    write_atomically(&path, |writer: &mut BufWriter<File>| {
                        write(&stack, &document, history.as_deref(), Some(&info), writer)
                    })
                });
            let _ = outbox.send((path, written.map_err(|error| format!("{error:#}"))));
        }
        AutosaveJob::Delete(path) => {
            let _ = std::fs::remove_file(path);
        }
    }
}
