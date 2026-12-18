//! DDS files: legacy (FourCC or bit-mask) and DX10 headers, parsed with `ddsfile`. The top level of the first
//! slice / face / layer opens; the rest is named in the source string. Uncompressed formats decode on the CPU
//! (sRGB decoding only for `*_SRGB` formats); BC1–BC7 decode on the GPU (`decode_blocks`). `write`: uncompressed
//! exports with a DX10 header, top level only.

use anyhow::{Result, anyhow, bail};
use ddsfile::{Caps2, D3D10ResourceDimension, D3DFormat, Dds, FourCC, MiscFlag, PixelFormatFlags};
use half::f16;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::compute::{KERNEL_ROOT_SIGNATURE, Kernel, words_to_bytes};
use crate::gpu::{Gpu, block_bytes};
use crate::image_io::{LinearImage, LoadedImage, srgb_to_linear};
use crate::texture::{self, DOCUMENT_FORMAT, Texture};

const DECODE_SHADER: &str = include_str!("shaders/bc_decode.hlsl");

pub fn is_dds(bytes: &[u8]) -> bool {
    bytes.starts_with(b"DDS ")
}

/// A parsed file's top level: pixels, or BC blocks for `decode_blocks`.
pub enum Content {
    Pixels(LinearImage),
    Blocks(Blocks),
}

/// Block-compressed pixels: rows of 4×4 blocks covering `width`×`height` (rounded up to whole blocks).
pub struct Blocks {
    pub format: DXGI_FORMAT,
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}

pub struct DdsImage {
    pub content: Content,
    /// What the file held and what was skipped, e.g. "DDS, RGBA16F, 7 mips (top level opened)".
    pub source: String,
}

impl DdsImage {
    /// The image, decoding BC blocks on `gpu` (without one, block-compressed files fail).
    pub fn decode(self, gpu: Option<&Gpu>) -> Result<LoadedImage> {
        let image: LinearImage = match self.content {
            Content::Pixels(image) => image,
            Content::Blocks(blocks) => match gpu {
                Some(gpu) => decode_blocks(gpu, &blocks)?,
                None => bail!("{} DDS files are decoded on the GPU", blocks.name),
            },
        };
        Ok(LoadedImage { image, source: self.source })
    }
}

#[derive(Clone, Copy)]
enum Number {
    Unorm,
    Snorm,
    Float,
    Srgb,
}

#[derive(Clone, Copy)]
enum Packed {
    R10G10B10A2,
    B10G10R10A2,
    R11G11B10F,
    R9G9B9E5,
    B5G6R5,
    B5G5R5A1 { alpha: bool },
    B4G4R4A4 { alpha: bool },
}

#[derive(Clone, Copy)]
enum Layout {
    /// `count` channels of `size` bytes; `map` = the source channel of R, G, B, A (missing: 0, alpha 1).
    Channels {
        size: u8,
        count: u8,
        number: Number,
        map: [Option<u8>; 4],
    },
    Packed(Packed),
    Blocks(DXGI_FORMAT),
}

impl Layout {
    fn bytes_per_pixel(self) -> usize {
        match self {
            Layout::Channels { size, count, .. } => size as usize * count as usize,
            Layout::Packed(Packed::R10G10B10A2 | Packed::B10G10R10A2 | Packed::R11G11B10F | Packed::R9G9B9E5) => 4,
            Layout::Packed(_) => 2,
            Layout::Blocks(_) => 0,
        }
    }
}

const RGBA: [Option<u8>; 4] = [Some(0), Some(1), Some(2), Some(3)];
const RGB: [Option<u8>; 4] = [Some(0), Some(1), Some(2), None];
const BGRA: [Option<u8>; 4] = [Some(2), Some(1), Some(0), Some(3)];
const BGR: [Option<u8>; 4] = [Some(2), Some(1), Some(0), None];
const RG: [Option<u8>; 4] = [Some(0), Some(1), None, None];
const R: [Option<u8>; 4] = [Some(0), None, None, None];
const A: [Option<u8>; 4] = [None, None, None, Some(0)];
const L: [Option<u8>; 4] = [Some(0), Some(0), Some(0), None];
const LA: [Option<u8>; 4] = [Some(0), Some(0), Some(0), Some(1)];

fn channels(size: u8, count: u8, number: Number, map: [Option<u8>; 4]) -> Layout {
    Layout::Channels { size, count, number, map }
}

/// The formats a DX10 header can name that open.
fn dxgi_layout(format: DXGI_FORMAT) -> Option<(&'static str, Layout)> {
    use Number::*;
    let found: (&'static str, Layout) = match format {
        DXGI_FORMAT_R32G32B32A32_FLOAT => ("RGBA32F", channels(4, 4, Float, RGBA)),
        DXGI_FORMAT_R32G32B32_FLOAT => ("RGB32F", channels(4, 3, Float, RGB)),
        DXGI_FORMAT_R16G16B16A16_FLOAT => ("RGBA16F", channels(2, 4, Float, RGBA)),
        DXGI_FORMAT_R16G16B16A16_UNORM => ("RGBA16", channels(2, 4, Unorm, RGBA)),
        DXGI_FORMAT_R16G16B16A16_SNORM => ("RGBA16 SNORM", channels(2, 4, Snorm, RGBA)),
        DXGI_FORMAT_R32G32_FLOAT => ("RG32F", channels(4, 2, Float, RG)),
        DXGI_FORMAT_R10G10B10A2_UNORM => ("RGB10A2", Layout::Packed(Packed::R10G10B10A2)),
        DXGI_FORMAT_R11G11B10_FLOAT => ("R11G11B10F", Layout::Packed(Packed::R11G11B10F)),
        DXGI_FORMAT_R8G8B8A8_UNORM => ("RGBA8", channels(1, 4, Unorm, RGBA)),
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => ("RGBA8 sRGB", channels(1, 4, Srgb, RGBA)),
        DXGI_FORMAT_R8G8B8A8_SNORM => ("RGBA8 SNORM", channels(1, 4, Snorm, RGBA)),
        DXGI_FORMAT_R16G16_FLOAT => ("RG16F", channels(2, 2, Float, RG)),
        DXGI_FORMAT_R16G16_UNORM => ("RG16", channels(2, 2, Unorm, RG)),
        DXGI_FORMAT_R16G16_SNORM => ("RG16 SNORM", channels(2, 2, Snorm, RG)),
        DXGI_FORMAT_R32_FLOAT => ("R32F", channels(4, 1, Float, R)),
        DXGI_FORMAT_R8G8_UNORM => ("RG8", channels(1, 2, Unorm, RG)),
        DXGI_FORMAT_R8G8_SNORM => ("RG8 SNORM", channels(1, 2, Snorm, RG)),
        DXGI_FORMAT_R16_FLOAT => ("R16F", channels(2, 1, Float, R)),
        DXGI_FORMAT_R16_UNORM => ("R16", channels(2, 1, Unorm, R)),
        DXGI_FORMAT_R16_SNORM => ("R16 SNORM", channels(2, 1, Snorm, R)),
        DXGI_FORMAT_R8_UNORM => ("R8", channels(1, 1, Unorm, R)),
        DXGI_FORMAT_R8_SNORM => ("R8 SNORM", channels(1, 1, Snorm, R)),
        DXGI_FORMAT_A8_UNORM => ("A8", channels(1, 1, Unorm, A)),
        DXGI_FORMAT_R9G9B9E5_SHAREDEXP => ("RGB9E5", Layout::Packed(Packed::R9G9B9E5)),
        DXGI_FORMAT_B5G6R5_UNORM => ("B5G6R5", Layout::Packed(Packed::B5G6R5)),
        DXGI_FORMAT_B5G5R5A1_UNORM => ("B5G5R5A1", Layout::Packed(Packed::B5G5R5A1 { alpha: true })),
        DXGI_FORMAT_B4G4R4A4_UNORM => ("B4G4R4A4", Layout::Packed(Packed::B4G4R4A4 { alpha: true })),
        DXGI_FORMAT_B8G8R8A8_UNORM => ("BGRA8", channels(1, 4, Unorm, BGRA)),
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => ("BGRA8 sRGB", channels(1, 4, Srgb, BGRA)),
        DXGI_FORMAT_B8G8R8X8_UNORM => ("BGRX8", channels(1, 4, Unorm, BGR)),
        DXGI_FORMAT_B8G8R8X8_UNORM_SRGB => ("BGRX8 sRGB", channels(1, 4, Srgb, BGR)),
        DXGI_FORMAT_BC1_UNORM => ("BC1", Layout::Blocks(format)),
        DXGI_FORMAT_BC1_UNORM_SRGB => ("BC1 sRGB", Layout::Blocks(format)),
        DXGI_FORMAT_BC2_UNORM => ("BC2", Layout::Blocks(format)),
        DXGI_FORMAT_BC2_UNORM_SRGB => ("BC2 sRGB", Layout::Blocks(format)),
        DXGI_FORMAT_BC3_UNORM => ("BC3", Layout::Blocks(format)),
        DXGI_FORMAT_BC3_UNORM_SRGB => ("BC3 sRGB", Layout::Blocks(format)),
        DXGI_FORMAT_BC4_UNORM => ("BC4", Layout::Blocks(format)),
        DXGI_FORMAT_BC4_SNORM => ("BC4 SNORM", Layout::Blocks(format)),
        DXGI_FORMAT_BC5_UNORM => ("BC5", Layout::Blocks(format)),
        DXGI_FORMAT_BC5_SNORM => ("BC5 SNORM", Layout::Blocks(format)),
        DXGI_FORMAT_BC6H_UF16 => ("BC6H UF16", Layout::Blocks(format)),
        DXGI_FORMAT_BC6H_SF16 => ("BC6H SF16", Layout::Blocks(format)),
        DXGI_FORMAT_BC7_UNORM => ("BC7", Layout::Blocks(format)),
        DXGI_FORMAT_BC7_UNORM_SRGB => ("BC7 sRGB", Layout::Blocks(format)),
        _ => return None,
    };
    Some(found)
}

fn fourcc_text(code: u32) -> String {
    let bytes: [u8; 4] = code.to_le_bytes();
    if bytes.iter().all(|byte: &u8| byte.is_ascii_graphic() || *byte == b' ') {
        format!("FourCC '{}'", String::from_utf8_lossy(&bytes))
    } else {
        format!("FourCC {code}")
    }
}

/// A legacy header's format: FourCC codes (BC and the D3DFMT numbers), else ddsfile's bit-mask match.
fn legacy_layout(dds: &Dds) -> Result<(&'static str, Layout)> {
    use Number::*;
    let format = |format: DXGI_FORMAT| -> (&'static str, Layout) { dxgi_layout(format).expect("listed") };
    if let Some(FourCC(code)) = dds.header.spf.fourcc {
        let found: (&'static str, Layout) = match code {
            FourCC::DXT1 => ("BC1 (DXT1)", Layout::Blocks(DXGI_FORMAT_BC1_UNORM)),
            FourCC::DXT3 => ("BC2 (DXT3)", Layout::Blocks(DXGI_FORMAT_BC2_UNORM)),
            FourCC::DXT5 => ("BC3 (DXT5)", Layout::Blocks(DXGI_FORMAT_BC3_UNORM)),
            FourCC::ATI1 | FourCC::BC4_UNORM => format(DXGI_FORMAT_BC4_UNORM),
            FourCC::BC4_SNORM => format(DXGI_FORMAT_BC4_SNORM),
            FourCC::ATI2 => format(DXGI_FORMAT_BC5_UNORM),
            FourCC::BC5_SNORM => format(DXGI_FORMAT_BC5_SNORM),
            FourCC::A16B16G16R16 => format(DXGI_FORMAT_R16G16B16A16_UNORM),
            FourCC::Q16W16V16U16 => format(DXGI_FORMAT_R16G16B16A16_SNORM),
            FourCC::R16F => format(DXGI_FORMAT_R16_FLOAT),
            FourCC::G16R16F => format(DXGI_FORMAT_R16G16_FLOAT),
            FourCC::A16B16G16R16F => format(DXGI_FORMAT_R16G16B16A16_FLOAT),
            FourCC::R32F => format(DXGI_FORMAT_R32_FLOAT),
            FourCC::G32R32F => format(DXGI_FORMAT_R32G32_FLOAT),
            FourCC::A32B32G32R32F => format(DXGI_FORMAT_R32G32B32A32_FLOAT),
            FourCC::DXT2 | FourCC::DXT4 => bail!("premultiplied-alpha DDS ({}) is not supported", fourcc_text(code)),
            // "BC5U" is ATI2's other spelling
            0x5535_4342 => format(DXGI_FORMAT_BC5_UNORM),
            _ => bail!("DDS format {} is not supported", fourcc_text(code)),
        };
        return Ok(found);
    }
    let spf = &dds.header.spf;
    // ddsfile expects no alpha mask for A2B10G10R10, writers set it
    if spf.rgb_bit_count == Some(32)
        && (spf.r_bit_mask, spf.g_bit_mask, spf.b_bit_mask, spf.a_bit_mask)
            == (Some(0x3ff), Some(0xffc00), Some(0x3ff0_0000), Some(0xc000_0000))
    {
        return Ok(format(DXGI_FORMAT_R10G10B10A2_UNORM));
    }
    // ddsfile drops luminance masks (they're only kept with the RGB flag): tell them by size
    if spf.flags.contains(PixelFormatFlags::LUMINANCE) {
        let alpha: bool = spf.a_bit_mask.is_some_and(|mask: u32| mask != 0);
        return match (spf.rgb_bit_count, alpha) {
            (Some(8), false) => Ok(("L8", channels(1, 1, Unorm, L))),
            (Some(16), false) => Ok(("L16", channels(2, 1, Unorm, L))),
            (Some(16), true) => Ok(("A8L8", channels(1, 2, Unorm, LA))),
            (bits, _) => bail!("DDS luminance format of {} bits is not supported", bits.unwrap_or(0)),
        };
    }
    let found: (&'static str, Layout) = match D3DFormat::try_from_pixel_format(spf) {
        Some(D3DFormat::A8B8G8R8) => format(DXGI_FORMAT_R8G8B8A8_UNORM),
        Some(D3DFormat::X8B8G8R8) => ("RGBX8", channels(1, 4, Unorm, RGB)),
        Some(D3DFormat::A8R8G8B8) => format(DXGI_FORMAT_B8G8R8A8_UNORM),
        Some(D3DFormat::X8R8G8B8) => format(DXGI_FORMAT_B8G8R8X8_UNORM),
        Some(D3DFormat::R8G8B8) => ("BGR8", channels(1, 3, Unorm, BGR)),
        Some(D3DFormat::G16R16) => format(DXGI_FORMAT_R16G16_UNORM),
        Some(D3DFormat::A2B10G10R10) => format(DXGI_FORMAT_R10G10B10A2_UNORM),
        Some(D3DFormat::A2R10G10B10) => ("BGR10A2", Layout::Packed(Packed::B10G10R10A2)),
        Some(D3DFormat::R5G6B5) => format(DXGI_FORMAT_B5G6R5_UNORM),
        Some(D3DFormat::A1R5G5B5) => format(DXGI_FORMAT_B5G5R5A1_UNORM),
        Some(D3DFormat::X1R5G5B5) => ("B5G5R5X1", Layout::Packed(Packed::B5G5R5A1 { alpha: false })),
        Some(D3DFormat::A4R4G4B4) => format(DXGI_FORMAT_B4G4R4A4_UNORM),
        Some(D3DFormat::X4R4G4B4) => ("B4G4R4X4", Layout::Packed(Packed::B4G4R4A4 { alpha: false })),
        Some(D3DFormat::A8) => format(DXGI_FORMAT_A8_UNORM),
        Some(other) => bail!("DDS format {other:?} is not supported"),
        None => {
            bail!(
                "DDS pixel format not recognised ({} bits, masks R {:#x} G {:#x} B {:#x} A {:#x})",
                spf.rgb_bit_count.unwrap_or(0),
                spf.r_bit_mask.unwrap_or(0),
                spf.g_bit_mask.unwrap_or(0),
                spf.b_bit_mask.unwrap_or(0),
                spf.a_bit_mask.unwrap_or(0)
            )
        }
    };
    Ok(found)
}

/// An 11- or 10-bit float of R11G11B10 (5-bit exponent, no sign).
fn small_float(bits: u32, mantissa_bits: u32) -> f32 {
    let exponent: u32 = bits >> mantissa_bits;
    let mantissa: f32 = (bits & ((1 << mantissa_bits) - 1)) as f32 / (1 << mantissa_bits) as f32;
    match exponent {
        0 => mantissa * 2f32.powi(-14),
        31 if mantissa == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => 2f32.powi(exponent as i32 - 15) * (1.0 + mantissa),
    }
}

fn decode_packed(packed: Packed, texel: &[u8]) -> [f32; 4] {
    let word: u32 = if texel.len() == 4 {
        u32::from_le_bytes([texel[0], texel[1], texel[2], texel[3]])
    } else {
        u16::from_le_bytes([texel[0], texel[1]]) as u32
    };
    let field =
        |shift: u32, bits: u32| -> f32 { ((word >> shift) & ((1 << bits) - 1)) as f32 / ((1 << bits) - 1) as f32 };
    match packed {
        Packed::R10G10B10A2 => [field(0, 10), field(10, 10), field(20, 10), field(30, 2)],
        Packed::B10G10R10A2 => [field(20, 10), field(10, 10), field(0, 10), field(30, 2)],
        Packed::R11G11B10F => {
            [small_float(word & 0x7ff, 6), small_float((word >> 11) & 0x7ff, 6), small_float(word >> 22, 5), 1.0]
        }
        Packed::R9G9B9E5 => {
            let scale: f32 = 2f32.powi((word >> 27) as i32 - 24);
            [
                (word & 0x1ff) as f32 * scale,
                ((word >> 9) & 0x1ff) as f32 * scale,
                ((word >> 18) & 0x1ff) as f32 * scale,
                1.0,
            ]
        }
        Packed::B5G6R5 => [field(11, 5), field(5, 6), field(0, 5), 1.0],
        Packed::B5G5R5A1 { alpha } => [field(10, 5), field(5, 5), field(0, 5), if alpha { field(15, 1) } else { 1.0 }],
        Packed::B4G4R4A4 { alpha } => [field(8, 4), field(4, 4), field(0, 4), if alpha { field(12, 4) } else { 1.0 }],
    }
}

fn decode_channel(bytes: &[u8], number: Number) -> f32 {
    match (bytes.len(), number) {
        (1, Number::Snorm) => (bytes[0] as i8 as f32 / 127.0).max(-1.0),
        (1, _) => bytes[0] as f32 / 255.0,
        (2, Number::Float) => f16::from_bits(u16::from_le_bytes([bytes[0], bytes[1]])).to_f32(),
        (2, Number::Snorm) => (i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32767.0).max(-1.0),
        (2, _) => u16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 65535.0,
        _ => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
    }
}

fn decode_pixels(layout: Layout, width: u32, height: u32, data: &[u8]) -> LinearImage {
    let stride: usize = layout.bytes_per_pixel();
    let mut pixels: Vec<f16> = Vec::with_capacity(width as usize * height as usize * 4);
    for texel in data.chunks_exact(stride).take(width as usize * height as usize) {
        let rgba: [f32; 4] = match layout {
            Layout::Channels { size, number, map, .. } => {
                let mut rgba: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
                for (channel, source) in map.iter().enumerate() {
                    if let Some(source) = source {
                        let start: usize = *source as usize * size as usize;
                        let value: f32 = decode_channel(&texel[start..start + size as usize], number);
                        rgba[channel] =
                            if matches!(number, Number::Srgb) && channel < 3 { srgb_to_linear(value) } else { value };
                    }
                }
                rgba
            }
            Layout::Packed(packed) => decode_packed(packed, texel),
            Layout::Blocks(_) => unreachable!("blocks decode on the GPU"),
        };
        pixels.extend(rgba.map(f16::from_f32));
    }
    LinearImage { width, height, pixels }
}

/// Parses a DDS file and decodes its top level, except BC blocks (`DdsImage::decode`).
pub fn parse(bytes: &[u8]) -> Result<DdsImage> {
    let dds: Dds = Dds::read(bytes).map_err(|error| anyhow!("not a readable DDS file: {error}"))?;
    let (name, layout): (&'static str, Layout) = match &dds.header10 {
        Some(header10) => {
            let format: DXGI_FORMAT = DXGI_FORMAT(header10.dxgi_format as i32);
            dxgi_layout(format).ok_or_else(|| anyhow!("DDS format {:?} is not supported", header10.dxgi_format))?
        }
        None => legacy_layout(&dds)?,
    };
    let width: u32 = dds.get_width();
    let height: u32 = dds.get_height();
    if width == 0 || height == 0 {
        bail!("DDS image is {width}x{height}");
    }
    // What the file holds besides the top level of its first image
    let mips: u32 = dds.get_num_mipmap_levels();
    let (cubes, layers): (u32, u32) = match &dds.header10 {
        Some(header10) if header10.misc_flag.contains(MiscFlag::TEXTURECUBE) => (header10.array_size, 0),
        Some(header10) => (0, header10.array_size),
        None if dds.header.caps2.contains(Caps2::CUBEMAP) => (1, 0),
        None => (0, 1),
    };
    let volume: bool = dds.header.caps2.contains(Caps2::VOLUME)
        || dds
            .header10
            .as_ref()
            .is_some_and(|header10| header10.resource_dimension == D3D10ResourceDimension::Texture3D);
    let depth: u32 = if volume { dds.get_depth() } else { 1 };
    let mut held: Vec<String> = vec![name.to_string()];
    let mut skipped: Vec<&str> = Vec::new();
    if cubes == 1 {
        held.push("cubemap".into());
        skipped.push("face +X");
    } else if cubes > 1 {
        held.push(format!("{cubes} cubemaps"));
        skipped.push("cubemap 0, face +X");
    } else if layers > 1 {
        held.push(format!("{layers} layers"));
        skipped.push("layer 0");
    }
    if depth > 1 {
        held.push(format!("depth {depth}"));
        skipped.push("slice 0");
    }
    if mips > 1 {
        held.push(format!("{mips} mips"));
        skipped.push("top level");
    }
    let mut source: String = format!("DDS, {}", held.join(", "));
    if !skipped.is_empty() {
        source.push_str(&format!(" ({} opened)", skipped.join(", ")));
    }
    // The first slice of the first image's top level starts the data
    let size: usize = match layout {
        Layout::Blocks(format) => {
            let bytes: u32 = block_bytes(format).expect("BC format");
            (width.div_ceil(4) * height.div_ceil(4) * bytes) as usize
        }
        _ => width as usize * height as usize * layout.bytes_per_pixel(),
    };
    if dds.data.len() < size {
        bail!("DDS file is truncated: {} bytes of pixels, {size} needed for {width}x{height} {name}", dds.data.len());
    }
    let data: &[u8] = &dds.data[..size];
    let content: Content = match layout {
        Layout::Blocks(format) => Content::Blocks(Blocks { format, name, width, height, bytes: data.to_vec() }),
        _ => Content::Pixels(decode_pixels(layout, width, height, data)),
    };
    Ok(DdsImage { content, source })
}

/// Decodes BC blocks on the GPU: a texture in the BC format (size rounded up to whole blocks), loaded texel by
/// texel into RGBA16F (exact for BC6H's half floats; sRGB formats come out linear), read back.
pub fn decode_blocks(gpu: &Gpu, blocks: &Blocks) -> Result<LinearImage> {
    let source: Texture = Texture::with_pixels(
        gpu,
        blocks.width.div_ceil(4) * 4,
        blocks.height.div_ceil(4) * 4,
        blocks.format,
        D3D12_RESOURCE_FLAG_NONE,
        &blocks.bytes,
    )?;
    let target: Texture = Texture::storage(gpu, blocks.width, blocks.height, DOCUMENT_FORMAT)?;
    let hlsl: String = format!("#define KERNEL_ROOT_SIGNATURE \"{KERNEL_ROOT_SIGNATURE}\"\n{DECODE_SHADER}");
    let kernel: Kernel = Kernel::compile(gpu, &hlsl, "DecodeMain")?;
    let slots: Vec<u8> =
        words_to_bytes(&[source.srv, target.uav.expect("storage has a UAV"), blocks.width, blocks.height]);
    let result: Result<LinearImage> = gpu
        .immediate(|list: &ID3D12GraphicsCommandList| kernel.record(gpu, list, &target, &slots, &[]))
        .and_then(|()| texture::download_image(gpu, &target));
    source.retire(gpu);
    target.retire(gpu);
    kernel.retire(gpu);
    result
}

/// An export's pixels, row-major RGBA.
pub enum ExportPixels<'a> {
    /// sRGB-encoded 8-bit colour, linear alpha (DXGI R8G8B8A8_UNORM_SRGB).
    Rgba8Srgb(&'a [u8]),
    Half(&'a [f16]),
    Float(&'a [f32]),
}

/// A DDS file: DX10 header (2D, one level, one layer, straight alpha) + the pixels.
pub fn write(width: u32, height: u32, pixels: ExportPixels) -> Vec<u8> {
    let (format, texel_bytes, data): (DXGI_FORMAT, u32, Vec<u8>) = match pixels {
        ExportPixels::Rgba8Srgb(bytes) => (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 4, bytes.to_vec()),
        ExportPixels::Half(halves) => (DXGI_FORMAT_R16G16B16A16_FLOAT, 8, texture::halves_as_bytes(halves).to_vec()),
        ExportPixels::Float(floats) => {
            (DXGI_FORMAT_R32G32B32A32_FLOAT, 16, floats.iter().flat_map(|value: &f32| value.to_le_bytes()).collect())
        }
    };
    // CAPS | HEIGHT | WIDTH | PITCH | PIXELFORMAT
    let flags: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x1000;
    let mut words: Vec<u32> = vec![124, flags, height, width, width * texel_bytes, 0, 1];
    words.extend([0; 11]);
    // Pixel format: FOURCC "DX10", no masks
    words.extend([32, 0x4, u32::from_le_bytes(*b"DX10"), 0, 0, 0, 0, 0]);
    // caps TEXTURE, caps2..4, reserved
    words.extend([0x1000, 0, 0, 0, 0]);
    // DX10: format, TEXTURE2D, no misc flags, one layer, DDS_ALPHA_MODE_STRAIGHT
    words.extend([format.0 as u32, 3, 0, 1, 1]);
    let mut bytes: Vec<u8> = Vec::with_capacity(4 + words.len() * 4 + data.len());
    bytes.extend_from_slice(b"DDS ");
    bytes.extend(words.iter().flat_map(|word: &u32| word.to_le_bytes()));
    bytes.extend(data);
    bytes
}
