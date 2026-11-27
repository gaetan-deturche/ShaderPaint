//! egui on D3D12: paint jobs → indexed triangles with scissor rects; egui-managed textures (font atlas, images)
//! and user textures are SRVs in `Gpu::descriptors`. Paint callbacks (`CallbackFn`) draw custom content, e.g. the
//! canvas.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use egui::epaint::{ImageData, ImageDelta, Primitive, Vertex, ViewportInPixels};
use egui::{ClippedPrimitive, PaintCallbackInfo, Rect, TextureId, TexturesDelta};
use egui::{TextureFilter, TextureOptions};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::s;

use crate::gpu::{Gpu, transition};
use crate::pipeline::{Blend, GraphicsPipeline};
use crate::texture::{SHADER_RESOURCE_STATE, Texture, create_srv};

const SHADER: &str = include_str!("shaders/egui.hlsl");
const TEXTURE_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;

/// What a paint callback gets: the list is set up with the callback's viewport and clip rect as scissor, and
/// `Gpu::descriptors` bound. It may change any state; the renderer restores its own afterwards.
pub struct CallbackContext<'a> {
    pub gpu: &'a Gpu,
    pub list: &'a ID3D12GraphicsCommandList,
    pub info: PaintCallbackInfo,
}

type CallbackFunction = dyn Fn(&CallbackContext) -> Result<()> + Send + Sync;

/// The `callback` to put in an `egui::PaintCallback` for this renderer.
pub struct CallbackFn(Box<CallbackFunction>);

impl CallbackFn {
    pub fn new(paint: impl Fn(&CallbackContext) -> Result<()> + Send + Sync + 'static) -> CallbackFn {
        CallbackFn(Box::new(paint))
    }

    /// A paint shape drawing `paint` in `rect`.
    pub fn shape(rect: Rect, paint: impl Fn(&CallbackContext) -> Result<()> + Send + Sync + 'static) -> egui::Shape {
        egui::Shape::Callback(egui::PaintCallback { rect, callback: Arc::new(CallbackFn::new(paint)) })
    }
}

enum TextureSource {
    /// Owned by the renderer (egui's font atlas and images).
    Managed(Texture),
    /// An SRV slot owned by the caller.
    User(u32),
}

struct EguiTexture {
    source: TextureSource,
    options: TextureOptions,
}

impl EguiTexture {
    fn srv(&self) -> u32 {
        match &self.source {
            TextureSource::Managed(texture) => texture.srv,
            TextureSource::User(slot) => *slot,
        }
    }
}

/// An upload-heap buffer the CPU writes each frame (one per frame in flight).
#[derive(Default)]
struct StreamBuffer {
    buffer: Option<ID3D12Resource>,
    capacity: usize,
}

impl StreamBuffer {
    fn write(&mut self, gpu: &Gpu, bytes: &[u8]) -> Result<u64> {
        if self.buffer.is_none() || self.capacity < bytes.len() {
            if let Some(old) = self.buffer.take() {
                gpu.retire_resource(old);
            }
            self.capacity = bytes.len().next_power_of_two().max(64 * 1024);
            self.buffer = Some(gpu.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                self.capacity as u64,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?);
        }
        let buffer: &ID3D12Resource = self.buffer.as_ref().expect("created above");
        unsafe {
            let mut mapped: *mut c_void = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).context("map stream buffer")?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped as *mut u8, bytes.len());
            buffer.Unmap(0, None);
            Ok(buffer.GetGPUVirtualAddress())
        }
    }
}

#[derive(Default)]
struct FrameBuffers {
    vertices: StreamBuffer,
    indices: StreamBuffer,
}

pub struct EguiRenderer {
    pipeline: GraphicsPipeline,
    textures: HashMap<TextureId, EguiTexture>,
    next_user_texture: u64,
    frames: Vec<FrameBuffers>,
}

/// Where a frame is drawn.
pub struct RenderTarget {
    pub rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
    pub size_px: [u32; 2],
}

fn as_bytes<T>(items: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(items.as_ptr() as *const u8, std::mem::size_of_val(items)) }
}

fn sampler_index(options: &TextureOptions) -> u32 {
    let mut index: u32 = 0;
    if options.magnification == TextureFilter::Nearest {
        index |= 1;
    }
    if options.minification == TextureFilter::Nearest {
        index |= 2;
    }
    index
}

fn scissor(rect: &ViewportInPixels, size_px: [u32; 2]) -> RECT {
    let left: i32 = rect.left_px.clamp(0, size_px[0] as i32);
    let top: i32 = rect.top_px.clamp(0, size_px[1] as i32);
    let right: i32 = (rect.left_px + rect.width_px).clamp(left, size_px[0] as i32);
    let bottom: i32 = (rect.top_px + rect.height_px).clamp(top, size_px[1] as i32);
    RECT { left, top, right, bottom }
}

impl EguiRenderer {
    /// `frames_in_flight`: how many frames the caller records before waiting for the oldest one; `render` takes
    /// the slot of the current one.
    pub fn new(gpu: &Gpu, target_format: DXGI_FORMAT, frames_in_flight: usize) -> Result<EguiRenderer> {
        let input_layout: [D3D12_INPUT_ELEMENT_DESC; 3] = [
            D3D12_INPUT_ELEMENT_DESC {
                SemanticName: s!("POSITION"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: std::mem::offset_of!(Vertex, pos) as u32,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D12_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: std::mem::offset_of!(Vertex, uv) as u32,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D12_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                InputSlot: 0,
                AlignedByteOffset: std::mem::offset_of!(Vertex, color) as u32,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
        ];
        let pipeline: GraphicsPipeline = GraphicsPipeline::new(
            gpu,
            SHADER,
            "VSMain",
            "PSMain",
            &input_layout,
            target_format,
            Blend::PremultipliedAlpha,
        )
        .context("egui pipeline")?;
        let frames: Vec<FrameBuffers> = (0..frames_in_flight.max(1)).map(|_| FrameBuffers::default()).collect();
        Ok(EguiRenderer { pipeline, textures: HashMap::new(), next_user_texture: 0, frames })
    }

    /// Makes an SRV the caller owns usable in egui images. Free it with `free_user_texture` before the slot goes.
    pub fn register_user_texture(&mut self, srv: u32, options: TextureOptions) -> TextureId {
        let id: TextureId = TextureId::User(self.next_user_texture);
        self.next_user_texture += 1;
        self.textures.insert(id, EguiTexture { source: TextureSource::User(srv), options });
        id
    }

    pub fn free_user_texture(&mut self, id: TextureId) {
        self.textures.remove(&id);
    }

    fn apply_delta(
        &mut self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        id: TextureId,
        delta: &ImageDelta,
    ) -> Result<()> {
        let ImageData::Color(image) = &delta.image;
        let width: u32 = image.size[0] as u32;
        let height: u32 = image.size[1] as u32;
        let pixels: Vec<u8> = image.pixels.iter().flat_map(|color: &egui::Color32| color.to_array()).collect();
        match delta.pos {
            None => {
                let resource: ID3D12Resource = gpu.create_texture(
                    width,
                    height,
                    TEXTURE_FORMAT,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )?;
                let upload: ID3D12Resource =
                    gpu.record_upload(list, &resource, TEXTURE_FORMAT, 0, 0, width, height, &pixels)?;
                gpu.retire_resource(upload);
                unsafe {
                    list.ResourceBarrier(&[transition(
                        &resource,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        SHADER_RESOURCE_STATE,
                    )])
                };
                let srv: u32 = gpu.descriptors.allocate()?;
                create_srv(gpu, &resource, TEXTURE_FORMAT, srv);
                let texture: Texture = Texture {
                    resource,
                    width,
                    height,
                    format: TEXTURE_FORMAT,
                    srv,
                    uav: None,
                    state: SHADER_RESOURCE_STATE,
                };
                let previous: Option<EguiTexture> = self
                    .textures
                    .insert(id, EguiTexture { source: TextureSource::Managed(texture), options: delta.options });
                if let Some(EguiTexture { source: TextureSource::Managed(old), .. }) = previous {
                    old.retire(gpu);
                }
            }
            Some([x, y]) => {
                let entry: &mut EguiTexture =
                    self.textures.get_mut(&id).ok_or_else(|| anyhow!("egui updated unknown texture {id:?}"))?;
                let TextureSource::Managed(texture) = &entry.source else {
                    return Err(anyhow!("egui updated user texture {id:?}"));
                };
                entry.options = delta.options;
                unsafe {
                    list.ResourceBarrier(&[transition(
                        &texture.resource,
                        SHADER_RESOURCE_STATE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )])
                };
                let upload: ID3D12Resource = gpu.record_upload(
                    list,
                    &texture.resource,
                    TEXTURE_FORMAT,
                    x as u32,
                    y as u32,
                    width,
                    height,
                    &pixels,
                )?;
                gpu.retire_resource(upload);
                unsafe {
                    list.ResourceBarrier(&[transition(
                        &texture.resource,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        SHADER_RESOURCE_STATE,
                    )])
                };
            }
        }
        Ok(())
    }

    fn bind_state(
        &self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        target: &RenderTarget,
        vertex_view: &D3D12_VERTEX_BUFFER_VIEW,
        index_view: &D3D12_INDEX_BUFFER_VIEW,
    ) {
        unsafe {
            let viewport: D3D12_VIEWPORT = D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target.size_px[0] as f32,
                Height: target.size_px[1] as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            list.RSSetViewports(&[viewport]);
            list.OMSetRenderTargets(1, Some(&target.rtv), false, None);
            list.SetDescriptorHeaps(&[Some(gpu.descriptors.heap().clone())]);
            list.SetGraphicsRootSignature(&self.pipeline.root_signature);
            list.SetPipelineState(&self.pipeline.state);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.IASetVertexBuffers(0, Some(&[*vertex_view]));
            list.IASetIndexBuffer(Some(index_view));
        }
    }

    /// Records the frame into `list` (open, with `target` in RENDER_TARGET state): texture updates, then the
    /// primitives, then the texture frees. `frame_slot` < `frames_in_flight`, and its previous use must have run.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        frame_slot: usize,
        target: &RenderTarget,
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        mut textures_delta: TexturesDelta,
    ) -> Result<()> {
        let result: Result<()> =
            self.render_frame(gpu, list, frame_slot, target, pixels_per_point, primitives, &textures_delta);
        // Applied (or abandoned with the frame): egui asserts that deltas are handled
        textures_delta.clear();
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn render_frame(
        &mut self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        frame_slot: usize,
        target: &RenderTarget,
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        textures_delta: &TexturesDelta,
    ) -> Result<()> {
        for (id, deltas) in &textures_delta.set {
            for delta in deltas {
                self.apply_delta(gpu, list, *id, delta)?;
            }
        }

        // One vertex and one index buffer for every mesh
        let mut vertices: Vec<Vertex> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        // (first index, index count, first vertex) per primitive; None for callbacks
        let mut ranges: Vec<Option<(u32, u32, i32)>> = Vec::with_capacity(primitives.len());
        for primitive in primitives {
            match &primitive.primitive {
                Primitive::Mesh(mesh) => {
                    ranges.push(Some((indices.len() as u32, mesh.indices.len() as u32, vertices.len() as i32)));
                    vertices.extend_from_slice(&mesh.vertices);
                    indices.extend_from_slice(&mesh.indices);
                }
                Primitive::Callback(_) => ranges.push(None),
            }
        }
        let frame: &mut FrameBuffers = &mut self.frames[frame_slot];
        let vertex_address: u64 = frame.vertices.write(gpu, as_bytes(&vertices))?;
        let index_address: u64 = frame.indices.write(gpu, as_bytes(&indices))?;
        let vertex_view: D3D12_VERTEX_BUFFER_VIEW = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: vertex_address,
            SizeInBytes: std::mem::size_of_val(vertices.as_slice()) as u32,
            StrideInBytes: std::mem::size_of::<Vertex>() as u32,
        };
        let index_view: D3D12_INDEX_BUFFER_VIEW = D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: index_address,
            SizeInBytes: std::mem::size_of_val(indices.as_slice()) as u32,
            Format: DXGI_FORMAT_R32_UINT,
        };
        self.bind_state(gpu, list, target, &vertex_view, &index_view);

        let screen_size_points: [f32; 2] =
            [target.size_px[0] as f32 / pixels_per_point, target.size_px[1] as f32 / pixels_per_point];
        for (primitive, range) in primitives.iter().zip(&ranges) {
            let clip: ViewportInPixels =
                ViewportInPixels::from_points(&primitive.clip_rect, pixels_per_point, target.size_px);
            let scissor_rect: RECT = scissor(&clip, target.size_px);
            if scissor_rect.right <= scissor_rect.left || scissor_rect.bottom <= scissor_rect.top {
                continue;
            }
            match (&primitive.primitive, range) {
                (Primitive::Mesh(mesh), Some((first_index, index_count, first_vertex))) => {
                    if *index_count == 0 {
                        continue;
                    }
                    let Some(texture) = self.textures.get(&mesh.texture_id) else {
                        continue;
                    };
                    let constants: [u32; 3] = [
                        screen_size_points[0].to_bits(),
                        screen_size_points[1].to_bits(),
                        sampler_index(&texture.options),
                    ];
                    unsafe {
                        list.RSSetScissorRects(&[scissor_rect]);
                        list.SetGraphicsRoot32BitConstants(0, 3, constants.as_ptr() as *const c_void, 0);
                        list.SetGraphicsRootDescriptorTable(1, gpu.descriptors.gpu(texture.srv()));
                        list.DrawIndexedInstanced(*index_count, 1, *first_index, *first_vertex, 0);
                    }
                }
                (Primitive::Callback(callback), _) => {
                    let Some(paint) = callback.callback.downcast_ref::<CallbackFn>() else {
                        continue;
                    };
                    let info: PaintCallbackInfo = PaintCallbackInfo {
                        viewport: callback.rect,
                        clip_rect: primitive.clip_rect,
                        pixels_per_point,
                        screen_size_px: target.size_px,
                    };
                    let viewport: ViewportInPixels = info.viewport_in_pixels();
                    unsafe {
                        list.RSSetViewports(&[D3D12_VIEWPORT {
                            TopLeftX: viewport.left_px as f32,
                            TopLeftY: viewport.top_px as f32,
                            Width: viewport.width_px as f32,
                            Height: viewport.height_px as f32,
                            MinDepth: 0.0,
                            MaxDepth: 1.0,
                        }]);
                        list.RSSetScissorRects(&[scissor_rect]);
                    }
                    (paint.0)(&CallbackContext { gpu, list, info })?;
                    self.bind_state(gpu, list, target, &vertex_view, &index_view);
                }
                _ => {}
            }
        }

        for id in &textures_delta.free {
            if let Some(EguiTexture { source: TextureSource::Managed(texture), .. }) = self.textures.remove(id) {
                texture.retire(gpu);
            }
        }
        Ok(())
    }

    /// Releases every managed texture (call before dropping the renderer).
    pub fn destroy(&mut self, gpu: &Gpu) {
        for (_, texture) in self.textures.drain() {
            if let TextureSource::Managed(texture) = texture.source {
                texture.retire(gpu);
            }
        }
    }
}
