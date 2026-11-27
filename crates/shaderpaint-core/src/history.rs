//! Undo history. The non-pixel document (layers, their properties, effects, values, image bindings) is compared
//! after every UI frame (`observe`): any change becomes an entry, and quick repeats of the same edit (typing in
//! one tab, dragging one slider) merge into one. Pixel edits record the touched 256×256 tiles (`push_tiles`);
//! canvas operations record every pixel layer's image before and after (`apply_canvas_op`). Entries over the
//! memory budget are dropped oldest first.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::canvas_ops::CanvasOp;
use crate::effect::Effect;
use crate::gpu::Gpu;
use crate::image_io::LinearImage;
use crate::layers::{
    BlendMode, CanvasImages, EffectLayer, ImageSource, Layer, LayerContent, LayerStack, TileChange, TileTarget,
};
use crate::mask::MaskImage;

/// Edits of the same kind closer than this merge into one step.
pub const MERGE_GAP: Duration = Duration::from_millis(1000);
pub const DEFAULT_BUDGET: usize = 512 * 1024 * 1024;

#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub enum ContentState {
    Pixel,
    Effect { effect: Effect, generator: bool, values: Vec<[f32; 4]>, images: Vec<ImageSource> },
}

#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct LayerState {
    pub id: u64,
    pub name: String,
    pub visible: bool,
    pub opacity: f32,
    pub blend: BlendMode,
    pub content: ContentState,
    /// Some(enabled) when the layer has a mask.
    pub mask: Option<bool>,
}

/// The document minus pixels.
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct DocState {
    pub width: u32,
    pub height: u32,
    pub layers: Vec<LayerState>,
    pub selection_active: bool,
}

impl DocState {
    pub fn capture(stack: &LayerStack) -> DocState {
        let layers: Vec<LayerState> = stack
            .layers
            .iter()
            .map(|layer: &Layer| LayerState {
                id: layer.id,
                name: layer.name.clone(),
                visible: layer.visible,
                opacity: layer.opacity,
                blend: layer.blend,
                mask: layer.mask.as_ref().map(|mask| mask.enabled),
                content: match &layer.content {
                    LayerContent::Pixel(_) => ContentState::Pixel,
                    LayerContent::Effect(effect_layer) => ContentState::Effect {
                        effect: effect_layer.effect.clone(),
                        generator: effect_layer.generator,
                        values: effect_layer.values.clone(),
                        images: effect_layer.images.clone(),
                    },
                },
            })
            .collect();
        DocState { width: stack.width, height: stack.height, layers, selection_active: stack.selection_active }
    }

    fn bytes(&self) -> usize {
        let mut bytes: usize = std::mem::size_of::<DocState>();
        for layer in &self.layers {
            bytes += std::mem::size_of::<LayerState>() + layer.name.len();
            if let ContentState::Effect { effect, values, .. } = &layer.content {
                bytes += effect.common.len() + values.len() * 16;
                bytes += effect.passes.iter().map(|pass| pass.code.len() + pass.name.len() + 32).sum::<usize>();
                bytes += effect.params.len() * 64;
            }
        }
        bytes
    }
}

/// What a step changes. Immutable once recorded (entries share it: snapshots of the history copy nothing).
#[derive(Clone)]
pub enum Change {
    /// Layers and their properties; `pixels` / `masks` hold the images of pixel layers / masks present on only
    /// one side.
    State {
        before: DocState,
        after: DocState,
        pixels: HashMap<u64, Arc<LinearImage>>,
        masks: HashMap<u64, Arc<MaskImage>>,
    },
    Tiles {
        target: TileTarget,
        tiles: Vec<TileChange>,
    },
    /// Selection pixels plus whether it is active.
    Selection {
        before: DocState,
        after: DocState,
        tiles: Vec<TileChange>,
    },
    /// Canvas size and every pixel layer's, mask's and the selection's image.
    Canvas {
        before: (DocState, CanvasImages),
        after: (DocState, CanvasImages),
    },
}

/// What kind of edit an entry is, for merging.
#[derive(Clone, PartialEq, Eq, Debug)]
enum MergeKey {
    Property(u64, &'static str),
    Value(u64, usize),
    Code(u64, String),
    Table(u64),
}

#[derive(Clone)]
pub struct Entry {
    pub label: String,
    change: Arc<Change>,
    merge: Option<MergeKey>,
    touched: Instant,
    pub bytes: usize,
}

#[derive(Clone)]
pub struct History {
    entries: Vec<Entry>,
    /// entries[..position] are applied.
    position: usize,
    current: DocState,
    pub budget: usize,
    /// Entries dropped for the budget since the start.
    pub dropped: usize,
    /// Bumped by every recorded, merged, undone or redone change (a document's dirty flag compares it).
    revision: u64,
}

fn image_bytes(images: &HashMap<u64, Arc<LinearImage>>) -> usize {
    images.values().map(|image: &Arc<LinearImage>| image.pixels.len() * 2).sum()
}

/// A label and merge key for a change between two states of the same layers in the same order.
fn describe(before: &DocState, after: &DocState) -> (String, Option<MergeKey>) {
    let before_ids: Vec<u64> = before.layers.iter().map(|layer| layer.id).collect();
    let after_ids: Vec<u64> = after.layers.iter().map(|layer| layer.id).collect();
    let name_of = |id: u64| -> String {
        after
            .layers
            .iter()
            .chain(&before.layers)
            .find(|layer| layer.id == id)
            .map(|layer| layer.name.clone())
            .unwrap_or_default()
    };
    if after_ids.len() > before_ids.len() {
        let added: Vec<String> =
            after_ids.iter().filter(|id| !before_ids.contains(id)).map(|id: &u64| name_of(*id)).collect();
        return (format!("Add layer {}", added.join(", ")), None);
    }
    if after_ids.len() < before_ids.len() {
        let removed: Vec<String> =
            before_ids.iter().filter(|id| !after_ids.contains(id)).map(|id: &u64| name_of(*id)).collect();
        return (format!("Delete layer {}", removed.join(", ")), None);
    }
    if before_ids != after_ids {
        let mut sorted_before: Vec<u64> = before_ids.clone();
        let mut sorted_after: Vec<u64> = after_ids.clone();
        sorted_before.sort();
        sorted_after.sort();
        if sorted_before == sorted_after {
            return ("Reorder layers".into(), None);
        }
        return ("Replace layers".into(), None);
    }
    if before.selection_active != after.selection_active {
        return ((if after.selection_active { "Select" } else { "Deselect" }).into(), None);
    }
    let changed: Vec<(&LayerState, &LayerState)> =
        before.layers.iter().zip(&after.layers).filter(|(old, new)| old != new).collect();
    let [(old, new)] = changed.as_slice() else {
        return ("Edit layers".into(), None);
    };
    let id: u64 = new.id;
    let name: &str = &new.name;
    if old.name != new.name {
        return (format!("Rename layer to {name}"), Some(MergeKey::Property(id, "name")));
    }
    if old.visible != new.visible {
        return (format!("{name}: {}", if new.visible { "show" } else { "hide" }), None);
    }
    if old.opacity != new.opacity {
        return (format!("{name}: opacity {:.0}%", new.opacity * 100.0), Some(MergeKey::Property(id, "opacity")));
    }
    if old.blend != new.blend {
        return (format!("{name}: blend {}", new.blend.label()), None);
    }
    if old.mask != new.mask {
        let what: &str = match (old.mask, new.mask) {
            (None, Some(_)) => "add mask",
            (Some(_), None) => "delete mask",
            (_, Some(true)) => "enable mask",
            _ => "disable mask",
        };
        return (format!("{name}: {what}"), None);
    }
    if let (
        ContentState::Effect { effect: old_effect, values: old_values, images: old_images, .. },
        ContentState::Effect { effect: new_effect, values: new_values, images: new_images, .. },
    ) = (&old.content, &new.content)
    {
        if old_effect == new_effect {
            if old_images != new_images {
                return (format!("{name}: image input"), None);
            }
            if let Some(index) = (0..new_values.len()).find(|index| old_values.get(*index) != Some(&new_values[*index]))
            {
                let param: String = new_effect.params.get(index).map(|param| param.name.clone()).unwrap_or_default();
                return (format!("{name}: {param}"), Some(MergeKey::Value(id, index)));
            }
        }
        if old_effect.common != new_effect.common
            && old_effect.passes == new_effect.passes
            && old_effect.params == new_effect.params
        {
            return (format!("{name}: edit Common"), Some(MergeKey::Code(id, "Common".into())));
        }
        if old_effect.passes.len() == new_effect.passes.len() && old_effect.params == new_effect.params {
            let code_only: Option<usize> = (0..new_effect.passes.len())
                .find(|index| old_effect.passes[*index].code != new_effect.passes[*index].code);
            let others_equal: bool = old_effect
                .passes
                .iter()
                .zip(&new_effect.passes)
                .all(|(a, b)| a.name == b.name && a.size == b.size && a.format == b.format);
            if let Some(index) = code_only
                && others_equal
                && old_effect.common == new_effect.common
            {
                let pass: String = new_effect.passes[index].name.clone();
                return (format!("{name}: edit {pass}"), Some(MergeKey::Code(id, pass)));
            }
        }
        if old_effect.passes.len() != new_effect.passes.len() {
            return (format!("{name}: passes"), None);
        }
        return (format!("{name}: effect"), Some(MergeKey::Table(id)));
    }
    ("Edit".into(), None)
}

/// A history as data (project files): entries oldest first, the applied count, the state they lead to.
#[derive(Clone)]
pub struct HistoryData {
    pub entries: Vec<EntryData>,
    /// entries[..position] are applied (the rest can be redone).
    pub position: usize,
    /// Entries dropped for the budget since the start.
    pub dropped: usize,
    pub current: DocState,
}

#[derive(Clone)]
pub struct EntryData {
    pub label: String,
    pub bytes: usize,
    pub change: Arc<Change>,
}

impl History {
    /// The history as data, sharing every entry (cheap).
    pub fn data(&self) -> HistoryData {
        HistoryData {
            entries: self
                .entries
                .iter()
                .map(|entry: &Entry| EntryData {
                    label: entry.label.clone(),
                    bytes: entry.bytes,
                    change: entry.change.clone(),
                })
                .collect(),
            position: self.position,
            dropped: self.dropped,
            current: self.current.clone(),
        }
    }

    /// A history from `data` (its `current` must be the stack's state); nothing merges into the loaded entries.
    pub fn from_data(data: HistoryData) -> History {
        let now: Instant = Instant::now();
        let mut history: History = History {
            entries: data
                .entries
                .into_iter()
                .map(|entry: EntryData| Entry {
                    label: entry.label,
                    change: entry.change,
                    merge: None,
                    touched: now,
                    bytes: entry.bytes,
                })
                .collect(),
            position: data.position,
            current: data.current,
            budget: DEFAULT_BUDGET,
            dropped: data.dropped,
            revision: 0,
        };
        history.position = history.position.min(history.entries.len());
        history
    }

    pub fn new(stack: &LayerStack) -> History {
        History {
            entries: Vec::new(),
            position: 0,
            current: DocState::capture(stack),
            budget: DEFAULT_BUDGET,
            dropped: 0,
            revision: 0,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The next change starts a new step even if it would merge with the last one.
    pub fn break_merge(&mut self) {
        if let Some(last) = self.entries.last_mut() {
            last.merge = None;
        }
    }

    pub fn can_undo(&self) -> bool {
        self.position > 0
    }

    pub fn can_redo(&self) -> bool {
        self.position < self.entries.len()
    }

    /// The steps' labels, oldest first, and how many are applied.
    pub fn steps(&self) -> (Vec<&str>, usize) {
        (self.entries.iter().map(|entry: &Entry| entry.label.as_str()).collect(), self.position)
    }

    pub fn bytes(&self) -> usize {
        self.entries.iter().map(|entry: &Entry| entry.bytes).sum()
    }

    fn push(&mut self, entry: Entry) {
        self.revision += 1;
        // A new step forgets the undone ones
        self.entries.truncate(self.position);
        self.entries.push(entry);
        self.position = self.entries.len();
        while self.entries.len() > 1 && self.bytes() > self.budget {
            self.entries.remove(0);
            self.position -= 1;
            self.dropped += 1;
        }
    }

    /// Records whatever changed in the document since the last call (once per UI frame).
    pub fn observe(&mut self, stack: &mut LayerStack) {
        let state: DocState = DocState::capture(stack);
        let removed: HashMap<u64, Arc<LinearImage>> = std::mem::take(&mut stack.removed_pixels);
        let removed_masks: HashMap<u64, Arc<MaskImage>> = std::mem::take(&mut stack.removed_masks);
        if state == self.current {
            return;
        }
        if state.width != self.current.width || state.height != self.current.height {
            // Size changes come with their pixels through apply_canvas_op; anything else resets the baseline
            self.current = state;
            return;
        }
        let (label, merge): (String, Option<MergeKey>) = describe(&self.current, &state);
        let now: Instant = Instant::now();
        if let Some(key) = &merge
            && self.position == self.entries.len()
            && let Some(last) = self.entries.last_mut()
            && last.merge.as_ref() == Some(key)
            && now - last.touched < MERGE_GAP
            && let Change::State { after, .. } = Arc::make_mut(&mut last.change)
        {
            *after = state.clone();
            self.revision += 1;
            last.touched = now;
            last.label = label;
            self.current = state;
            return;
        }
        // Pixels of layers that exist on one side only: added ones from the stack, removed ones from `removed`
        let mut pixels: HashMap<u64, Arc<LinearImage>> = removed;
        let images: HashMap<u64, Arc<LinearImage>> = stack.pixel_images();
        for layer in &state.layers {
            if layer.content == ContentState::Pixel
                && !self.current.layers.iter().any(|old| old.id == layer.id)
                && let Some(image) = images.get(&layer.id)
            {
                pixels.insert(layer.id, image.clone());
            }
        }
        pixels.retain(|id: &u64, _| {
            let before: bool = self.current.layers.iter().any(|layer| layer.id == *id);
            let after: bool = state.layers.iter().any(|layer| layer.id == *id);
            before != after
        });
        // Masks likewise: added ones from the stack, removed ones from `removed_masks`
        let mut masks: HashMap<u64, Arc<MaskImage>> = removed_masks;
        let mask_images: HashMap<u64, Arc<MaskImage>> = stack.mask_images();
        for layer in &state.layers {
            let had_mask: bool = self.current.layers.iter().any(|old| old.id == layer.id && old.mask.is_some());
            if layer.mask.is_some()
                && !had_mask
                && let Some(mask) = mask_images.get(&layer.id)
            {
                masks.insert(layer.id, mask.clone());
            }
        }
        masks.retain(|id: &u64, _| {
            let before: bool = self.current.layers.iter().any(|layer| layer.id == *id && layer.mask.is_some());
            let after: bool = state.layers.iter().any(|layer| layer.id == *id && layer.mask.is_some());
            before != after
        });
        let mask_bytes: usize = masks.values().map(|mask| mask.values.len() * 2).sum();
        let bytes: usize = self.current.bytes() + state.bytes() + image_bytes(&pixels) + mask_bytes;
        let before: DocState = std::mem::replace(&mut self.current, state.clone());
        self.push(Entry {
            label,
            change: Arc::new(Change::State { before, after: state, pixels, masks }),
            merge,
            touched: now,
            bytes,
        });
    }

    /// Records an edit made with `LayerStack::write_region` / `write_pixels` / `replace_mask` (no step when no
    /// tile changed).
    pub fn push_tiles(&mut self, label: &str, target: TileTarget, tiles: Vec<TileChange>) {
        if tiles.is_empty() {
            return;
        }
        let bytes: usize = tiles.iter().map(|tile| (tile.before.len() + tile.after.len()) * 2).sum();
        self.push(Entry {
            label: label.to_string(),
            change: Arc::new(Change::Tiles { target, tiles }),
            merge: None,
            touched: Instant::now(),
            bytes,
        });
    }

    /// Records a selection change: its pixels as tiles and whether it is active, as one step.
    pub fn set_selection(
        &mut self,
        gpu: &Gpu,
        stack: &mut LayerStack,
        label: &str,
        mask: Option<&MaskImage>,
    ) -> Result<()> {
        self.observe(stack);
        let before: DocState = DocState::capture(stack);
        let tiles: Vec<TileChange> = match mask {
            Some(mask) => stack.replace_mask(gpu, TileTarget::Selection, mask)?,
            None => Vec::new(),
        };
        stack.selection_active = mask.is_some_and(|mask: &MaskImage| !mask.is_empty());
        let after: DocState = DocState::capture(stack);
        if tiles.is_empty() && before == after {
            return Ok(());
        }
        self.current = after.clone();
        let bytes: usize = tiles.iter().map(|tile| (tile.before.len() + tile.after.len()) * 2).sum();
        self.push(Entry {
            label: label.to_string(),
            change: Arc::new(Change::Selection { before, after, tiles }),
            merge: None,
            touched: Instant::now(),
            bytes,
        });
        Ok(())
    }

    /// Applies a canvas operation to every pixel layer and records it.
    pub fn apply_canvas_op(&mut self, gpu: &Gpu, stack: &mut LayerStack, op: &CanvasOp) -> Result<()> {
        op.validate([stack.width, stack.height]).map_err(|message: String| anyhow!(message))?;
        self.observe(stack);
        let before_images: CanvasImages = stack.canvas_images();
        let before: DocState = DocState::capture(stack);
        let [width, height] = op.new_size([stack.width, stack.height]);
        let transform_mask =
            |mask: &MaskImage| -> Arc<MaskImage> { Arc::new(MaskImage::from_image(&op.apply(&mask.to_image()))) };
        let after_images: CanvasImages = CanvasImages {
            pixels: before_images.pixels.iter().map(|(id, image)| (*id, Arc::new(op.apply(image)))).collect(),
            masks: before_images.masks.iter().map(|(id, mask)| (*id, transform_mask(mask))).collect(),
            selection: transform_mask(&before_images.selection),
        };
        stack.set_canvas(gpu, width, height, &after_images)?;
        let after: DocState = DocState::capture(stack);
        let bytes: usize = before_images.bytes() + after_images.bytes() + before.bytes() + after.bytes();
        self.current = after.clone();
        self.push(Entry {
            label: op.label(),
            change: Arc::new(Change::Canvas { before: (before, before_images), after: (after, after_images) }),
            merge: None,
            touched: Instant::now(),
            bytes,
        });
        Ok(())
    }

    pub fn undo(&mut self, gpu: &Gpu, stack: &mut LayerStack) -> Result<bool> {
        self.observe(stack);
        if self.position == 0 {
            return Ok(false);
        }
        self.position -= 1;
        self.apply(gpu, stack, self.position, false)?;
        Ok(true)
    }

    pub fn redo(&mut self, gpu: &Gpu, stack: &mut LayerStack) -> Result<bool> {
        self.observe(stack);
        if self.position == self.entries.len() {
            return Ok(false);
        }
        self.apply(gpu, stack, self.position, true)?;
        self.position += 1;
        Ok(true)
    }

    /// Undoes or redoes until `position` steps are applied (the History panel's click).
    pub fn jump_to(&mut self, gpu: &Gpu, stack: &mut LayerStack, position: usize) -> Result<()> {
        let position: usize = position.min(self.entries.len());
        while self.position > position {
            self.undo(gpu, stack)?;
        }
        while self.position < position {
            self.redo(gpu, stack)?;
        }
        Ok(())
    }

    fn apply(&mut self, gpu: &Gpu, stack: &mut LayerStack, index: usize, forward: bool) -> Result<()> {
        self.revision += 1;
        match &*self.entries[index].change {
            Change::State { before, after, pixels, masks } => {
                restore_state(gpu, stack, if forward { after } else { before }, pixels, masks)?;
            }
            Change::Tiles { target, tiles } => stack.apply_tiles(gpu, *target, tiles, forward)?,
            Change::Selection { before, after, tiles } => {
                stack.apply_tiles(gpu, TileTarget::Selection, tiles, forward)?;
                stack.selection_active = if forward { after.selection_active } else { before.selection_active };
            }
            Change::Canvas { before, after } => {
                let (state, images) = if forward { after } else { before };
                stack.set_canvas(gpu, state.width, state.height, images)?;
                restore_state(gpu, stack, state, &images.pixels, &images.masks)?;
            }
        }
        stack.removed_pixels.clear();
        stack.removed_masks.clear();
        self.current = DocState::capture(stack);
        Ok(())
    }
}

/// Makes the stack match `target`: removes, recreates (same ids), updates and reorders layers.
fn restore_state(
    gpu: &Gpu,
    stack: &mut LayerStack,
    target: &DocState,
    pixels: &HashMap<u64, Arc<LinearImage>>,
    masks: &HashMap<u64, Arc<MaskImage>>,
) -> Result<()> {
    stack.selection_active = target.selection_active;
    let target_ids: Vec<u64> = target.layers.iter().map(|layer| layer.id).collect();
    let stale: Vec<u64> = stack.layers.iter().map(|layer| layer.id).filter(|id| !target_ids.contains(id)).collect();
    for id in stale {
        stack.remove(gpu, id);
    }
    for (index, state) in target.layers.iter().enumerate() {
        if stack.index_of(state.id).is_none() {
            let content: LayerContent = match &state.content {
                ContentState::Pixel => {
                    let image: Arc<LinearImage> = pixels
                        .get(&state.id)
                        .cloned()
                        .ok_or_else(|| anyhow!("undo has no pixels for layer {}", state.name))?;
                    stack.pixel_content(gpu, image)?
                }
                ContentState::Effect { effect, generator, .. } => {
                    LayerContent::Effect(Box::new(EffectLayer::new(effect.clone(), *generator)))
                }
            };
            stack.insert_with_id(index, state.id, &state.name, content);
        }
        let has_mask: bool = stack.layer_mut(state.id).expect("present").mask.is_some();
        match (has_mask, state.mask) {
            (false, Some(_)) => {
                let mask: Arc<MaskImage> = masks
                    .get(&state.id)
                    .cloned()
                    .ok_or_else(|| anyhow!("undo has no mask for layer {}", state.name))?;
                stack.set_mask(gpu, state.id, Some(mask))?;
            }
            (true, None) => stack.set_mask(gpu, state.id, None)?,
            _ => {}
        }
        let layer: &mut Layer = stack.layer_mut(state.id).expect("present");
        if let (Some(mask), Some(enabled)) = (&mut layer.mask, state.mask)
            && mask.enabled != enabled
        {
            mask.enabled = enabled;
            layer.mask_version += 1;
        }
        layer.name = state.name.clone();
        layer.visible = state.visible;
        layer.opacity = state.opacity;
        layer.blend = state.blend;
        if let (LayerContent::Effect(effect_layer), ContentState::Effect { effect, values, images, .. }) =
            (&mut layer.content, &state.content)
        {
            if effect_layer.effect != *effect {
                effect_layer.effect = effect.clone();
                effect_layer.edited();
            }
            if effect_layer.values != *values || effect_layer.images != *images {
                effect_layer.values = values.clone();
                effect_layer.images = images.clone();
                layer.changed();
            }
        }
    }
    // Order as in the target
    stack.layers.sort_by_key(|layer: &Layer| target_ids.iter().position(|id| *id == layer.id).unwrap_or(usize::MAX));
    Ok(())
}
