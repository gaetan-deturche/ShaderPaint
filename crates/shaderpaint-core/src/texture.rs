use anyhow::Result;
use half::f16;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::gpu::{Gpu, transition};
use crate::image_io::LinearImage;

/// The format of document pixels: linear RGBA, straight alpha.
pub const DOCUMENT_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;

/// A 2D texture with an SRV (and a UAV when shaders write it) in the shader-visible heap. Shaders reach both
/// through `ResourceDescriptorHeap[slot]`. Between command lists a texture always rests in
/// `SHADER_RESOURCE_STATE`; a kernel writing it transitions it to UAV and back.
pub struct Texture {
    pub resource: ID3D12Resource,
    pub width: u32,
    pub height: u32,
    pub format: DXGI_FORMAT,
    /// Slot in `Gpu::descriptors`.
    pub srv: u32,
    /// UAV slot in `Gpu::descriptors`, for textures shaders write.
    pub uav: Option<u32>,
    /// The state the texture is left in between command lists.
    pub state: D3D12_RESOURCE_STATES,
}

pub const SHADER_RESOURCE_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATES(
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0,
);

impl Texture {
    /// A texture filled with `pixels` (tightly packed rows), ready for shaders to read.
    pub fn with_pixels(
        gpu: &Gpu,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        flags: D3D12_RESOURCE_FLAGS,
        pixels: &[u8],
    ) -> Result<Texture> {
        let resource: ID3D12Resource =
            gpu.create_texture(width, height, format, flags, D3D12_RESOURCE_STATE_COPY_DEST)?;
        // `immediate` waits for the copy: the upload buffer is dropped when this function returns
        let mut upload: Option<ID3D12Resource> = None;
        gpu.immediate(|list: &ID3D12GraphicsCommandList| {
            upload = Some(gpu.record_upload(list, &resource, format, 0, 0, width, height, pixels)?);
            unsafe {
                list.ResourceBarrier(&[transition(&resource, D3D12_RESOURCE_STATE_COPY_DEST, SHADER_RESOURCE_STATE)])
            };
            Ok(())
        })?;
        Texture::with_views(gpu, resource, width, height, format, flags)
    }

    /// `with_pixels` recorded into an open `list` (the upload buffer is retired with the frame).
    pub fn record_with_pixels(
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        flags: D3D12_RESOURCE_FLAGS,
        pixels: &[u8],
    ) -> Result<Texture> {
        let resource: ID3D12Resource =
            gpu.create_texture(width, height, format, flags, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let upload: ID3D12Resource = gpu.record_upload(list, &resource, format, 0, 0, width, height, pixels)?;
        gpu.retire_resource(upload);
        unsafe {
            list.ResourceBarrier(&[transition(&resource, D3D12_RESOURCE_STATE_COPY_DEST, SHADER_RESOURCE_STATE)])
        };
        Texture::with_views(gpu, resource, width, height, format, flags)
    }

    fn with_views(
        gpu: &Gpu,
        resource: ID3D12Resource,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        flags: D3D12_RESOURCE_FLAGS,
    ) -> Result<Texture> {
        let srv: u32 = gpu.descriptors.allocate()?;
        create_srv(gpu, &resource, format, srv);
        let uav: Option<u32> = if flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
            let slot: u32 = gpu.descriptors.allocate()?;
            create_uav(gpu, &resource, format, slot);
            Some(slot)
        } else {
            None
        };
        Ok(Texture { resource, width, height, format, srv, uav, state: SHADER_RESOURCE_STATE })
    }

    /// A texture kernels write (SRV + UAV), contents undefined until written.
    pub fn storage(gpu: &Gpu, width: u32, height: u32, format: DXGI_FORMAT) -> Result<Texture> {
        let resource: ID3D12Resource = gpu.create_texture(
            width,
            height,
            format,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            SHADER_RESOURCE_STATE,
        )?;
        let srv: u32 = gpu.descriptors.allocate()?;
        create_srv(gpu, &resource, format, srv);
        let uav: u32 = gpu.descriptors.allocate()?;
        create_uav(gpu, &resource, format, uav);
        Ok(Texture { resource, width, height, format, srv, uav: Some(uav), state: SHADER_RESOURCE_STATE })
    }

    pub fn read(&self, gpu: &Gpu) -> Result<Vec<u8>> {
        gpu.read_texture(&self.resource, self.format, self.width, self.height, self.state)
    }

    /// Releases the texture once the frames that may use it have run.
    pub fn retire(self, gpu: &Gpu) {
        gpu.retire_resource(self.resource);
        gpu.retire_descriptor(self.srv);
        if let Some(uav) = self.uav {
            gpu.retire_descriptor(uav);
        }
    }
}

pub fn create_srv(gpu: &Gpu, resource: &ID3D12Resource, format: DXGI_FORMAT, slot: u32) {
    let description: D3D12_SHADER_RESOURCE_VIEW_DESC = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
        },
    };
    unsafe { gpu.device.CreateShaderResourceView(resource, Some(&description), gpu.descriptors.cpu(slot)) };
}

pub fn create_uav(gpu: &Gpu, resource: &ID3D12Resource, format: DXGI_FORMAT, slot: u32) {
    let description: D3D12_UNORDERED_ACCESS_VIEW_DESC = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
    };
    unsafe { gpu.device.CreateUnorderedAccessView(resource, None, Some(&description), gpu.descriptors.cpu(slot)) };
}

/// An SRV reading the texture through a component swizzle (D3D12 4-component mapping: 0-3 = R-A, 4 = 0, 5 = 1).
pub fn create_srv_swizzled(gpu: &Gpu, resource: &ID3D12Resource, format: DXGI_FORMAT, slot: u32, mapping: [u32; 4]) {
    let encoded: u32 = mapping[0] | (mapping[1] << 3) | (mapping[2] << 6) | (mapping[3] << 9) | (1 << 12);
    let description: D3D12_SHADER_RESOURCE_VIEW_DESC = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: encoded,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
        },
    };
    unsafe { gpu.device.CreateShaderResourceView(resource, Some(&description), gpu.descriptors.cpu(slot)) };
}

pub fn halves_as_bytes(halves: &[f16]) -> &[u8] {
    // f16 is a transparent u16
    unsafe { std::slice::from_raw_parts(halves.as_ptr() as *const u8, std::mem::size_of_val(halves)) }
}

/// Uploads a document image as RGBA16F (shader readable and writable).
pub fn upload_image(gpu: &Gpu, image: &LinearImage) -> Result<Texture> {
    Texture::with_pixels(
        gpu,
        image.width,
        image.height,
        DOCUMENT_FORMAT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        halves_as_bytes(&image.pixels),
    )
}

/// `upload_image` recorded into an open `list`.
pub fn record_upload_image(gpu: &Gpu, list: &ID3D12GraphicsCommandList, image: &LinearImage) -> Result<Texture> {
    Texture::record_with_pixels(
        gpu,
        list,
        image.width,
        image.height,
        DOCUMENT_FORMAT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        halves_as_bytes(&image.pixels),
    )
}

/// Reads one pixel of an RGBA16F texture (pixel readouts).
pub fn read_pixel(gpu: &Gpu, texture: &Texture, x: u32, y: u32) -> Result<[f32; 4]> {
    anyhow::ensure!(texture.format == DOCUMENT_FORMAT, "read_pixel needs an RGBA16F texture");
    let bytes: Vec<u8> = gpu.read_texture_region(&texture.resource, texture.format, x, y, 1, 1, texture.state)?;
    let channel =
        |index: usize| -> f32 { f16::from_bits(u16::from_le_bytes([bytes[index * 2], bytes[index * 2 + 1]])).to_f32() };
    Ok([channel(0), channel(1), channel(2), channel(3)])
}

/// Reads an RGBA16F texture back into an image.
pub fn download_image(gpu: &Gpu, texture: &Texture) -> Result<LinearImage> {
    anyhow::ensure!(texture.format == DOCUMENT_FORMAT, "download_image needs an RGBA16F texture");
    let bytes: Vec<u8> = texture.read(gpu)?;
    let pixels: Vec<f16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair: &[u8; 2]| f16::from_bits(u16::from_le_bytes([pair[0], pair[1]])))
        .collect();
    Ok(LinearImage { width: texture.width, height: texture.height, pixels })
}
