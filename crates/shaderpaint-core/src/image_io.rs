//! Image files ↔ linear RGBA16F pixels. 8/16-bit files are sRGB-encoded (decoded on open, encoded on export);
//! HDR and EXR files are linear. Alpha is straight and stored as the file has it (EXR alpha is not unpremultiplied).
//! DDS files: `dds` (block-compressed ones need the GPU: `load_on`).

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use half::f16;
use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};

use crate::dds;
use crate::gpu::Gpu;

/// Linear RGBA pixels, row-major, 4 halves per pixel.
#[derive(Clone, PartialEq, Debug)]
pub struct LinearImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<f16>,
}

impl LinearImage {
    pub fn pixel(&self, x: u32, y: u32) -> [f32; 4] {
        let start: usize = ((y * self.width + x) * 4) as usize;
        let texel: &[f16] = &self.pixels[start..start + 4];
        [texel[0].to_f32(), texel[1].to_f32(), texel[2].to_f32(), texel[3].to_f32()]
    }
}

pub struct LoadedImage {
    pub image: LinearImage,
    /// What the file held, e.g. "PNG, 16-bit sRGB".
    pub source: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExportFormat {
    Png8,
    Png16,
    ExrHalf,
    ExrFloat,
    DdsRgba8Srgb,
    DdsHalf,
    DdsFloat,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 7] = [
        ExportFormat::Png8,
        ExportFormat::Png16,
        ExportFormat::ExrHalf,
        ExportFormat::ExrFloat,
        ExportFormat::DdsRgba8Srgb,
        ExportFormat::DdsHalf,
        ExportFormat::DdsFloat,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Png8 => "PNG 8-bit (sRGB)",
            ExportFormat::Png16 => "PNG 16-bit (sRGB)",
            ExportFormat::ExrHalf => "EXR half (linear)",
            ExportFormat::ExrFloat => "EXR float (linear)",
            ExportFormat::DdsRgba8Srgb => "DDS RGBA8 (sRGB)",
            ExportFormat::DdsHalf => "DDS RGBA16F (linear)",
            ExportFormat::DdsFloat => "DDS RGBA32F (linear)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Png8 | ExportFormat::Png16 => "png",
            ExportFormat::ExrHalf | ExportFormat::ExrFloat => "exr",
            ExportFormat::DdsRgba8Srgb | ExportFormat::DdsHalf | ExportFormat::DdsFloat => "dds",
        }
    }
}

/// The file types `load` opens, for file dialogs.
pub const OPEN_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "tga", "hdr", "exr", "pic", "dds"];

pub fn srgb_to_linear(encoded: f32) -> f32 {
    if encoded <= 0.04045 { encoded / 12.92 } else { ((encoded + 0.055) / 1.055).powf(2.4) }
}

pub fn linear_to_srgb(linear: f32) -> f32 {
    if linear <= 0.003_130_8 { linear * 12.92 } else { 1.055 * linear.powf(1.0 / 2.4) - 0.055 }
}

pub fn load(path: &Path) -> Result<LoadedImage> {
    load_with(path, None)
}

/// `load`, block-compressed DDS files included (decoded on `gpu`).
pub fn load_on(gpu: &Gpu, path: &Path) -> Result<LoadedImage> {
    load_with(path, Some(gpu))
}

fn load_with(path: &Path, gpu: Option<&Gpu>) -> Result<LoadedImage> {
    let bytes: Vec<u8> = std::fs::read(path).with_context(|| format!("can't open {}", path.display()))?;
    load_bytes_with(&bytes, path, gpu).with_context(|| format!("can't open {}", path.display()))
}

/// Decodes a file's bytes (`name`'s extension tells EXR apart; other formats are recognised by content).
pub fn load_bytes(bytes: &[u8], name: &Path) -> Result<LoadedImage> {
    load_bytes_with(bytes, name, None)
}

/// `load_bytes`, block-compressed DDS files included (decoded on `gpu`).
pub fn load_bytes_on(gpu: &Gpu, bytes: &[u8], name: &Path) -> Result<LoadedImage> {
    load_bytes_with(bytes, name, Some(gpu))
}

fn load_bytes_with(bytes: &[u8], name: &Path, gpu: Option<&Gpu>) -> Result<LoadedImage> {
    let extension: String =
        name.extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default();
    if dds::is_dds(bytes) {
        return dds::parse(bytes)?.decode(gpu);
    }
    if extension == "dds" {
        bail!("not a DDS file (it doesn't start with \"DDS \")");
    }
    if extension == "exr" || bytes.starts_with(&[0x76, 0x2f, 0x31, 0x01]) {
        return load_exr(bytes);
    }
    load_with_image_crate(bytes, ImageFormat::from_extension(&extension))
}

fn load_with_image_crate(bytes: &[u8], hint: Option<ImageFormat>) -> Result<LoadedImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    // TGA has no signature: the extension tells
    if reader.format().is_none()
        && let Some(format) = hint
    {
        reader.set_format(format);
    }
    reader.no_limits();
    let format: Option<ImageFormat> = reader.format();
    let decoded: DynamicImage = reader.decode()?;
    let (bits, is_float): (u32, bool) = match &decoded {
        DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_) => (32, true),
        DynamicImage::ImageLuma16(_)
        | DynamicImage::ImageLumaA16(_)
        | DynamicImage::ImageRgb16(_)
        | DynamicImage::ImageRgba16(_) => (16, false),
        _ => (8, false),
    };
    let format_name: String = format.map(|format| format!("{format:?}").to_uppercase()).unwrap_or("?".to_string());
    let source: String = if is_float {
        format!("{format_name}, 32-bit float linear")
    } else {
        format!("{format_name}, {bits}-bit sRGB")
    };
    let width: u32 = decoded.width();
    let height: u32 = decoded.height();
    let rgba: Vec<f32> = decoded.into_rgba32f().into_raw();
    let mut pixels: Vec<f16> = Vec::with_capacity(rgba.len());
    for texel in rgba.as_chunks::<4>().0 {
        for &value in &texel[..3] {
            let linear: f32 = if is_float { value } else { srgb_to_linear(value) };
            pixels.push(f16::from_f32(linear));
        }
        pixels.push(f16::from_f32(texel[3]));
    }
    Ok(LoadedImage { image: LinearImage { width, height, pixels }, source })
}

fn load_exr(bytes: &[u8]) -> Result<LoadedImage> {
    use exr::prelude::*;
    let image = read()
        .no_deep_data()
        .largest_resolution_level()
        .rgba_channels(
            |resolution: Vec2<usize>, _channels: &RgbaChannels| {
                (resolution.width(), vec![f16::ZERO; resolution.width() * resolution.height() * 4])
            },
            |(width, pixels): &mut (usize, Vec<f16>),
             position: Vec2<usize>,
             (red, green, blue, alpha): (f16, f16, f16, f16)| {
                let start: usize = (position.y() * *width + position.x()) * 4;
                pixels[start..start + 4].copy_from_slice(&[red, green, blue, alpha]);
            },
        )
        .first_valid_layer()
        .all_attributes()
        .from_buffered(std::io::Cursor::new(bytes))
        .map_err(|error| anyhow!("{error}"))?;
    let channels: &RgbaChannels = &image.layer_data.channel_data.channels;
    let sample_type: String = format!("{:?}", channels.0.sample_type);
    let has_alpha: bool = channels.3.is_some();
    let size: Vec2<usize> = image.layer_data.size;
    let (_, pixels) = image.layer_data.channel_data.pixels;
    Ok(LoadedImage {
        image: LinearImage { width: size.width() as u32, height: size.height() as u32, pixels },
        source: format!("EXR, {} linear{}", sample_type.to_lowercase(), if has_alpha { "" } else { ", no alpha" }),
    })
}

fn quantize(value: f32, maximum: f32) -> f32 {
    (value.clamp(0.0, 1.0) * maximum).round()
}

pub fn save(image: &LinearImage, path: &Path, format: ExportFormat) -> Result<()> {
    let width: u32 = image.width;
    let height: u32 = image.height;
    let channel = |index: usize, maximum: f32| -> f32 {
        let value: f32 = image.pixels[index].to_f32();
        if index % 4 == 3 { quantize(value, maximum) } else { quantize(linear_to_srgb(value.max(0.0)), maximum) }
    };
    let result: Result<()> = match format {
        ExportFormat::Png8 => {
            let bytes: Vec<u8> = (0..image.pixels.len()).map(|index: usize| channel(index, 255.0) as u8).collect();
            let buffer: ImageBuffer<Rgba<u8>, Vec<u8>> =
                ImageBuffer::from_raw(width, height, bytes).ok_or_else(|| anyhow!("bad image size"))?;
            buffer.save_with_format(path, ImageFormat::Png).map_err(Into::into)
        }
        ExportFormat::Png16 => {
            let words: Vec<u16> = (0..image.pixels.len()).map(|index: usize| channel(index, 65535.0) as u16).collect();
            let buffer: ImageBuffer<Rgba<u16>, Vec<u16>> =
                ImageBuffer::from_raw(width, height, words).ok_or_else(|| anyhow!("bad image size"))?;
            buffer.save_with_format(path, ImageFormat::Png).map_err(Into::into)
        }
        ExportFormat::ExrHalf => exr::prelude::write_rgba_file(path, width as usize, height as usize, |x, y| {
            let start: usize = (y * width as usize + x) * 4;
            let texel: &[f16] = &image.pixels[start..start + 4];
            (texel[0], texel[1], texel[2], texel[3])
        })
        .map_err(|error| anyhow!("{error}")),
        ExportFormat::ExrFloat => exr::prelude::write_rgba_file(path, width as usize, height as usize, |x, y| {
            let start: usize = (y * width as usize + x) * 4;
            let texel: &[f16] = &image.pixels[start..start + 4];
            (texel[0].to_f32(), texel[1].to_f32(), texel[2].to_f32(), texel[3].to_f32())
        })
        .map_err(|error| anyhow!("{error}")),
        ExportFormat::DdsRgba8Srgb => {
            let bytes: Vec<u8> = (0..image.pixels.len()).map(|index: usize| channel(index, 255.0) as u8).collect();
            std::fs::write(path, dds::write(width, height, dds::ExportPixels::Rgba8Srgb(&bytes))).map_err(Into::into)
        }
        ExportFormat::DdsHalf => {
            std::fs::write(path, dds::write(width, height, dds::ExportPixels::Half(&image.pixels))).map_err(Into::into)
        }
        ExportFormat::DdsFloat => {
            let floats: Vec<f32> = image.pixels.iter().map(|value: &f16| value.to_f32()).collect();
            std::fs::write(path, dds::write(width, height, dds::ExportPixels::Float(&floats))).map_err(Into::into)
        }
    };
    result.with_context(|| format!("can't write {}", path.display()))
}

/// Checks that `path`'s extension fits `format` (export dialogs can return anything).
pub fn check_extension(path: &Path, format: ExportFormat) -> Result<()> {
    let extension: String =
        path.extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default();
    if extension != format.extension() {
        bail!("{} files need the .{} extension", format.label(), format.extension());
    }
    Ok(())
}
