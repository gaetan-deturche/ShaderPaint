//! Stamp brushes. A stroke's points become dabs spaced along the path (a fraction of the brush size apart); the
//! dabs accumulate on the GPU into the stroke's coverage, and the target (a pixel layer or a layer mask) is
//! rewritten from its pre-stroke copy where they land. Finishing reads the touched rectangle back into the CPU copy
//! as one tile edit (one undo step).

use std::rc::Rc;

use anyhow::{Result, anyhow};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_FLOAT;

use crate::compute::{KERNEL_ROOT_SIGNATURE, Kernel, words_to_bytes};
use crate::gpu::{Gpu, transition};
use crate::layers::{LayerStack, TileChange, TileTarget};
use crate::texture::{self, SHADER_RESOURCE_STATE, Texture};

const BRUSH_SHADER: &str = include_str!("shaders/brush.hlsl");
/// The size of the shader's `Dabs` array.
const DABS_PER_DISPATCH: usize = 256;

pub struct BrushKernels {
    clear: Kernel,
    dab: Kernel,
    apply_color: Kernel,
    apply_mask: Kernel,
}

impl BrushKernels {
    pub fn retire(self, gpu: &Gpu) {
        for kernel in [self.clear, self.dab, self.apply_color, self.apply_mask] {
            kernel.retire(gpu);
        }
    }

    pub fn new(gpu: &Gpu) -> Result<BrushKernels> {
        let hlsl: String = format!("#define KERNEL_ROOT_SIGNATURE \"{KERNEL_ROOT_SIGNATURE}\"\n{BRUSH_SHADER}");
        Ok(BrushKernels {
            clear: Kernel::compile(gpu, &hlsl, "ClearMain")?,
            dab: Kernel::compile(gpu, &hlsl, "DabMain")?,
            apply_color: Kernel::compile(gpu, &hlsl, "ApplyColorMain")?,
            apply_mask: Kernel::compile(gpu, &hlsl, "ApplyMaskMain")?,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BrushMode {
    Paint,
    /// Pixels toward transparent, masks toward 0.
    Erase,
    /// An effect's result, evaluated on the target's pre-stroke content.
    Shader,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct BrushSettings {
    /// Diameter in image pixels (at full pressure).
    pub size: f32,
    /// 0 = falls off from the centre, 1 = a hard edge (one anti-aliased pixel).
    pub hardness: f32,
    /// The most one stroke covers.
    pub opacity: f32,
    /// How much each dab adds.
    pub flow: f32,
    /// Distance between dabs, as a fraction of the diameter.
    pub spacing: f32,
    /// Linear RGB; masks take its luminance.
    pub color: [f32; 3],
    pub pressure_size: bool,
    /// Pressure scales each dab's flow.
    pub pressure_opacity: bool,
}

impl Default for BrushSettings {
    fn default() -> BrushSettings {
        BrushSettings {
            size: 24.0,
            hardness: 0.7,
            opacity: 1.0,
            flow: 1.0,
            spacing: 0.1,
            color: [0.0; 3],
            pressure_size: true,
            pressure_opacity: false,
        }
    }
}

/// One stamp: centre in image pixels.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Dab {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub flow: f32,
}

/// A dab's coverage `distance` pixels from its centre (the shader's `Falloff`).
pub fn falloff(distance: f32, radius: f32, hardness: f32) -> f32 {
    let width: f32 = (radius * (1.0 - hardness)).max(1.0);
    let t: f32 = ((radius - distance) / width).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl BrushSettings {
    pub fn dab(&self, point: [f32; 2], pressure: f32) -> Dab {
        let pressure: f32 = pressure.clamp(0.0, 1.0);
        let scale: f32 = if self.pressure_size { pressure } else { 1.0 };
        let flow: f32 = self.flow.clamp(0.0, 1.0) * if self.pressure_opacity { pressure } else { 1.0 };
        Dab { x: point[0], y: point[1], radius: (self.size * 0.5 * scale).max(0.25), flow }
    }

    fn step(&self, pressure: f32) -> f32 {
        (self.spacing * 2.0 * self.dab([0.0; 2], pressure).radius).max(0.25)
    }
}

/// Places dabs along a stroke's path, carrying the distance to the next dab across points.
#[derive(Clone, Default, Debug)]
pub struct Spacer {
    last: Option<([f32; 2], f32)>,
    to_next: f32,
}

impl Spacer {
    pub fn add(&mut self, settings: &BrushSettings, point: [f32; 2], pressure: f32, dabs: &mut Vec<Dab>) {
        let Some((from, from_pressure)) = self.last else {
            dabs.push(settings.dab(point, pressure));
            self.to_next = settings.step(pressure);
            self.last = Some((point, pressure));
            return;
        };
        let length: f32 = (point[0] - from[0]).hypot(point[1] - from[1]);
        let mut along: f32 = 0.0;
        while self.to_next <= length - along {
            along += self.to_next;
            let t: f32 = along / length;
            let position: [f32; 2] = [from[0] + (point[0] - from[0]) * t, from[1] + (point[1] - from[1]) * t];
            let at_pressure: f32 = from_pressure + (pressure - from_pressure) * t;
            dabs.push(settings.dab(position, at_pressure));
            self.to_next = settings.step(at_pressure);
        }
        self.to_next -= length - along;
        self.last = Some((point, pressure));
    }
}

struct StrokeTextures {
    kernels: Rc<BrushKernels>,
    /// The target before the stroke.
    original: Texture,
    /// R32F, how much the stroke covers so far.
    coverage: Texture,
    /// The shader brush's pass outputs, and the result's slot.
    effect: Vec<Option<Texture>>,
    source: Option<u32>,
    selection: Option<u32>,
}

/// A brush stroke in progress on one target.
pub struct Stroke {
    pub target: TileTarget,
    pub mode: BrushMode,
    pub settings: BrushSettings,
    /// The shader layer whose effect the shader brush paints.
    pub effect_layer: Option<u64>,
    spacer: Spacer,
    pending: Vec<Dab>,
    /// Dabs recorded so far.
    pub dab_count: usize,
    /// Touched pixels: x0, y0, x1, y1 (exclusive).
    dirty: Option<[u32; 4]>,
    textures: Option<StrokeTextures>,
}

/// The brush shader's `Brush` constants, in order.
struct Constants {
    output: u32,
    rect: [u32; 4],
    dab_count: u32,
    hardness: f32,
    original: u32,
    coverage: u32,
    selection: Option<u32>,
    source: u32,
    source_slot: u32,
    opacity: f32,
    color: [f32; 3],
}

impl Constants {
    fn bytes(&self) -> Vec<u8> {
        words_to_bytes(&[
            self.output,
            self.rect[0],
            self.rect[1],
            self.rect[2],
            self.rect[3],
            self.dab_count,
            self.hardness.to_bits(),
            self.original,
            self.coverage,
            self.selection.unwrap_or(0),
            self.selection.is_some() as u32,
            self.source,
            self.source_slot,
            self.opacity.to_bits(),
            self.color[0].to_bits(),
            self.color[1].to_bits(),
            self.color[2].to_bits(),
        ])
    }
}

impl Stroke {
    pub fn new(
        stack: &LayerStack,
        target: TileTarget,
        mode: BrushMode,
        settings: BrushSettings,
        effect_layer: Option<u64>,
    ) -> Result<Stroke> {
        anyhow::ensure!(target != TileTarget::Selection, "brushes paint layers and masks");
        stack.target_texture(target)?;
        if mode == BrushMode::Shader {
            let id: u64 = effect_layer.ok_or_else(|| anyhow!("pick the shader layer the brush paints"))?;
            let layer = stack.layers.iter().find(|layer| layer.id == id).ok_or_else(|| anyhow!("no layer {id}"))?;
            anyhow::ensure!(layer.effect().is_some(), "{} is not a shader layer", layer.name);
        }
        Ok(Stroke {
            target,
            mode,
            settings,
            effect_layer,
            spacer: Spacer::default(),
            pending: Vec::new(),
            dab_count: 0,
            dirty: None,
            textures: None,
        })
    }

    /// Adds a point of the path (image pixels); its dabs are recorded by the next `record`.
    pub fn add_point(&mut self, point: [f32; 2], pressure: f32) {
        self.spacer.add(&self.settings, point, pressure, &mut self.pending);
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Submits the dabs added since the last call (the first call also copies the target and, for the shader
    /// brush, runs the effect).
    pub fn record(&mut self, gpu: &Gpu, stack: &mut LayerStack) -> Result<()> {
        if self.textures.is_none() {
            self.textures = Some(self.setup(gpu, stack)?);
        }
        while !self.pending.is_empty() {
            let count: usize = self.pending.len().min(DABS_PER_DISPATCH);
            let dabs: Vec<Dab> = self.pending.drain(..count).collect();
            gpu.submit("brush dabs", |list: &ID3D12GraphicsCommandList| self.record_dabs(gpu, list, stack, &dabs))?;
        }
        Ok(())
    }

    fn setup(&self, gpu: &Gpu, stack: &mut LayerStack) -> Result<StrokeTextures> {
        let kernels: Rc<BrushKernels> = stack.brush_kernels(gpu)?;
        let target: &Texture = stack.target_texture(self.target)?;
        let (width, height, format) = (target.width, target.height, target.format);
        let target_resource: ID3D12Resource = target.resource.clone();
        let resource: ID3D12Resource =
            gpu.create_texture(width, height, format, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let srv: u32 = gpu.descriptors.allocate()?;
        texture::create_srv(gpu, &resource, format, srv);
        let original: Texture =
            Texture { resource, width, height, format, srv, uav: None, state: SHADER_RESOURCE_STATE };
        let coverage: Texture = Texture::storage(gpu, width, height, DXGI_FORMAT_R32_FLOAT)?;
        let clear: Constants = Constants {
            output: coverage.uav.expect("storage"),
            rect: [0, 0, width, height],
            dab_count: 0,
            hardness: 0.0,
            original: 0,
            coverage: 0,
            selection: None,
            source: 0,
            source_slot: 0,
            opacity: 0.0,
            color: [0.0; 3],
        };
        gpu.submit("brush setup", |list: &ID3D12GraphicsCommandList| {
            unsafe {
                list.ResourceBarrier(&[transition(
                    &target_resource,
                    SHADER_RESOURCE_STATE,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.CopyResource(&original.resource, &target_resource);
                list.ResourceBarrier(&[
                    transition(&target_resource, D3D12_RESOURCE_STATE_COPY_SOURCE, SHADER_RESOURCE_STATE),
                    transition(&original.resource, D3D12_RESOURCE_STATE_COPY_DEST, SHADER_RESOURCE_STATE),
                ]);
            }
            kernels.clear.record(gpu, list, &coverage, &clear.bytes(), &[0; 16])
        })?;
        let mut effect: Vec<Option<Texture>> = Vec::new();
        let source: Option<u32> = match (self.mode, self.effect_layer) {
            (BrushMode::Shader, Some(id)) => Some(stack.run_effect_on(gpu, id, &original, &mut effect)?),
            _ => None,
        };
        let selection: Option<u32> = stack.selection_active.then_some(stack.selection.texture.srv);
        Ok(StrokeTextures { kernels, original, coverage, effect, source, selection })
    }

    fn record_dabs(
        &mut self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        stack: &mut LayerStack,
        dabs: &[Dab],
    ) -> Result<()> {
        let textures: &StrokeTextures = self.textures.as_ref().expect("set up");
        let canvas: [u32; 2] = [stack.width, stack.height];
        let clamp = |value: f32, limit: u32| -> u32 { value.clamp(0.0, limit as f32) as u32 };
        let mut rect: [u32; 4] = [u32::MAX, u32::MAX, 0, 0];
        for dab in dabs {
            let reach: f32 = dab.radius + 1.0;
            rect[0] = rect[0].min(clamp((dab.x - reach).floor(), canvas[0]));
            rect[1] = rect[1].min(clamp((dab.y - reach).floor(), canvas[1]));
            rect[2] = rect[2].max(clamp((dab.x + reach).ceil(), canvas[0]));
            rect[3] = rect[3].max(clamp((dab.y + reach).ceil(), canvas[1]));
        }
        self.dab_count += dabs.len();
        if rect[2] <= rect[0] || rect[3] <= rect[1] {
            return Ok(());
        }
        let size: [u32; 2] = [rect[2] - rect[0], rect[3] - rect[1]];
        let mut constants: Constants = Constants {
            output: textures.coverage.uav.expect("storage"),
            rect: [rect[0], rect[1], size[0], size[1]],
            dab_count: dabs.len() as u32,
            hardness: self.settings.hardness.clamp(0.0, 1.0),
            original: textures.original.srv,
            coverage: textures.coverage.srv,
            selection: textures.selection,
            source: match self.mode {
                BrushMode::Paint => 0,
                BrushMode::Erase => 1,
                BrushMode::Shader => 2,
            },
            source_slot: textures.source.unwrap_or(0),
            opacity: self.settings.opacity.clamp(0.0, 1.0),
            color: self.settings.color,
        };
        let mut dab_words: Vec<u32> = vec![0; DABS_PER_DISPATCH * 4];
        for (index, dab) in dabs.iter().enumerate() {
            dab_words[index * 4..index * 4 + 4].copy_from_slice(&[
                dab.x.to_bits(),
                dab.y.to_bits(),
                dab.radius.to_bits(),
                dab.flow.to_bits(),
            ]);
        }
        textures.kernels.dab.record_size(
            gpu,
            list,
            &textures.coverage,
            size,
            &constants.bytes(),
            &words_to_bytes(&dab_words),
        )?;
        let target: &Texture = stack.target_texture(self.target)?;
        constants.output = target.uav.ok_or_else(|| anyhow!("the brush target has no UAV"))?;
        let apply: &Kernel = match self.target {
            TileTarget::Mask(_) => &textures.kernels.apply_mask,
            _ => &textures.kernels.apply_color,
        };
        apply.record_size(gpu, list, target, size, &constants.bytes(), &[0; 16])?;
        stack.mark_edited(self.target);
        self.dirty = Some(match self.dirty {
            Some(dirty) => [dirty[0].min(rect[0]), dirty[1].min(rect[1]), dirty[2].max(rect[2]), dirty[3].max(rect[3])],
            None => rect,
        });
        Ok(())
    }

    /// Records what is left, reads the touched rectangle back into the CPU copy and returns the changed tiles (for
    /// `History::push_tiles`).
    pub fn finish(mut self, gpu: &Gpu, stack: &mut LayerStack) -> Result<Vec<TileChange>> {
        if self.textures.is_none() || self.has_pending() {
            self.record(gpu, stack)?;
        }
        let tiles: Vec<TileChange> = match self.dirty {
            Some([x0, y0, x1, y1]) => {
                let target: &Texture = stack.target_texture(self.target)?;
                let bytes: Vec<u8> =
                    gpu.read_texture_region(&target.resource, target.format, x0, y0, x1 - x0, y1 - y0, target.state)?;
                let words: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair: &[u8; 2]| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                stack.commit_region(gpu, self.target, [x0, y0, x1 - x0, y1 - y0], &words)?
            }
            None => Vec::new(),
        };
        self.release(gpu);
        Ok(tiles)
    }

    /// Abandons the stroke: the target's GPU copy goes back to its CPU copy.
    pub fn cancel(self, gpu: &Gpu, stack: &mut LayerStack) -> Result<()> {
        if let Some([x0, y0, x1, y1]) = self.dirty {
            stack.restore_region(gpu, self.target, [x0, y0, x1 - x0, y1 - y0])?;
        }
        self.release(gpu);
        Ok(())
    }

    fn release(self, gpu: &Gpu) {
        if let Some(textures) = self.textures {
            textures.original.retire(gpu);
            textures.coverage.retire(gpu);
            for texture in textures.effect.into_iter().flatten() {
                texture.retire(gpu);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dabs_along(points: &[[f32; 2]], settings: &BrushSettings) -> Vec<Dab> {
        let mut spacer: Spacer = Spacer::default();
        let mut dabs: Vec<Dab> = Vec::new();
        for point in points {
            spacer.add(settings, *point, 1.0, &mut dabs);
        }
        dabs
    }

    #[test]
    fn spacing_follows_the_path_however_it_is_split() {
        let settings: BrushSettings = BrushSettings { size: 10.0, spacing: 0.25, ..Default::default() };
        let whole: Vec<Dab> = dabs_along(&[[0.0, 5.0], [101.0, 5.0]], &settings);
        assert_eq!(whole.len(), 41, "a dab every 2.5 px from 0 to 100");
        let pieces: Vec<[f32; 2]> = (0..=101).map(|x| [x as f32, 5.0]).collect();
        let split: Vec<Dab> = dabs_along(&pieces, &settings);
        assert_eq!(split.len(), whole.len());
        for (a, b) in whole.iter().zip(&split) {
            assert!((a.x - b.x).abs() < 1e-3, "{a:?} vs {b:?}");
        }
        assert!((whole[40].x - 100.0).abs() < 1e-3);
    }

    #[test]
    fn pressure_scales_size_and_flow() {
        let settings: BrushSettings =
            BrushSettings { size: 20.0, flow: 0.8, pressure_size: true, pressure_opacity: true, ..Default::default() };
        let dab: Dab = settings.dab([0.0; 2], 0.5);
        assert_eq!((dab.radius, dab.flow), (5.0, 0.4));
        let plain: BrushSettings = BrushSettings { pressure_size: false, pressure_opacity: false, ..settings };
        let dab: Dab = plain.dab([0.0; 2], 0.5);
        assert_eq!((dab.radius, dab.flow), (10.0, 0.8));
    }

    #[test]
    fn falloff_is_one_inside_the_hard_core_and_zero_outside() {
        assert_eq!(falloff(0.0, 10.0, 0.5), 1.0);
        assert_eq!(falloff(5.0, 10.0, 0.5), 1.0);
        assert_eq!(falloff(10.0, 10.0, 0.5), 0.0);
        assert!((falloff(7.5, 10.0, 0.5) - 0.5).abs() < 1e-6);
        assert!((falloff(9.5, 10.0, 1.0) - 0.5).abs() < 1e-6, "hard: one anti-aliased pixel");
    }
}
