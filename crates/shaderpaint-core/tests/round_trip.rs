//! Open → GPU (RGBA16F on WARP) → read back → export → open again, per file format.

use std::path::{Path, PathBuf};

use half::f16;
use image::{ImageBuffer, ImageFormat, Rgb, Rgba};
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::image_io::{self, ExportFormat, LinearImage, LoadedImage};
use shaderpaint_core::texture::{self, Texture};

fn scratch(name: &str) -> PathBuf {
    let folder: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join("round_trip");
    std::fs::create_dir_all(&folder).expect("scratch folder");
    folder.join(name)
}

/// Through the GPU and back, as the app's export does.
fn through_gpu(gpu: &Gpu, image: &LinearImage) -> LinearImage {
    let texture: Texture = texture::upload_image(gpu, image).expect("upload");
    let downloaded: LinearImage = texture::download_image(gpu, &texture).expect("download");
    texture.retire(gpu);
    gpu.wait_idle().expect("idle");
    downloaded
}

/// Odd size (row pitch padding), HDR values, negatives, varying alpha.
fn hdr_pattern() -> LinearImage {
    let width: u32 = 37;
    let height: u32 = 23;
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let red: f32 = x as f32 / 4.0 - 1.5;
            let green: f32 = (y as f32 * 0.37).exp2() / 100.0;
            let blue: f32 = ((x * 31 + y * 17) % 97) as f32 * 0.013;
            let alpha: f32 = (x + y) as f32 / (width + height) as f32;
            pixels.extend([red, green, blue, alpha].map(f16::from_f32));
        }
    }
    LinearImage { width, height, pixels }
}

#[test]
fn exr_round_trips_exactly() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let original: LinearImage = hdr_pattern();
    let on_gpu: LinearImage = through_gpu(&gpu, &original);
    assert_eq!(on_gpu, original, "GPU upload/readback changed pixels");
    for format in [ExportFormat::ExrHalf, ExportFormat::ExrFloat] {
        let path: PathBuf = scratch(&format!("pattern_{format:?}.exr"));
        image_io::save(&on_gpu, &path, format).expect("save");
        let loaded: LoadedImage = image_io::load(&path).expect("load");
        let expected_source: &str = if format == ExportFormat::ExrHalf { "EXR, f16 linear" } else { "EXR, f32 linear" };
        assert_eq!(loaded.source, expected_source);
        assert_eq!(loaded.image, original, "{format:?} round trip");
    }
}

#[test]
fn png8_round_trips_exactly() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    // Every 8-bit level in each channel
    let width: u32 = 256;
    let height: u32 = 3;
    let mut bytes: Vec<u8> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let level: u8 = x as u8;
            let shifted: u8 = level.wrapping_add(85 * y as u8);
            bytes.extend([level, shifted, 255 - level, shifted]);
        }
    }
    let source_path: PathBuf = scratch("levels8.png");
    ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, bytes.clone())
        .expect("buffer")
        .save_with_format(&source_path, ImageFormat::Png)
        .expect("write source");
    let loaded: LoadedImage = image_io::load(&source_path).expect("load");
    assert_eq!(loaded.source, "PNG, 8-bit sRGB");
    let on_gpu: LinearImage = through_gpu(&gpu, &loaded.image);
    let exported_path: PathBuf = scratch("levels8_exported.png");
    image_io::save(&on_gpu, &exported_path, ExportFormat::Png8).expect("save");
    let exported: Vec<u8> = image::open(&exported_path).expect("reopen").into_rgba8().into_raw();
    assert_eq!(exported, bytes);
}

#[test]
fn png16_round_trips_within_half_precision() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    let width: u32 = 1024;
    let height: u32 = 2;
    let mut words: Vec<u16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let level: u16 = (x * 64 + y * 17) as u16;
            words.extend([level, 65535 - level, level / 3, 65535 - level / 2]);
        }
    }
    let source_path: PathBuf = scratch("levels16.png");
    ImageBuffer::<Rgba<u16>, Vec<u16>>::from_raw(width, height, words.clone())
        .expect("buffer")
        .save_with_format(&source_path, ImageFormat::Png)
        .expect("write source");
    let loaded: LoadedImage = image_io::load(&source_path).expect("load");
    assert_eq!(loaded.source, "PNG, 16-bit sRGB");
    let on_gpu: LinearImage = through_gpu(&gpu, &loaded.image);
    let exported_path: PathBuf = scratch("levels16_exported.png");
    image_io::save(&on_gpu, &exported_path, ExportFormat::Png16).expect("save");
    let exported: Vec<u16> = image::open(&exported_path).expect("reopen").into_rgba16().into_raw();
    let worst: i32 = words.iter().zip(&exported).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap_or(0);
    // RGBA16F rounds linear values by up to 2^-11 relative, ~13 sRGB 16-bit codes near white
    assert!(worst <= 13, "16-bit codes differ by up to {worst}");
}

#[test]
fn opens_jpeg_tga_and_hdr() {
    let rgb: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_fn(16, 8, |x: u32, y: u32| Rgb([(x * 16) as u8, (y * 32) as u8, 128]));
    let tga_path: PathBuf = scratch("small.tga");
    rgb.save_with_format(&tga_path, ImageFormat::Tga).expect("tga");
    let tga: LoadedImage = image_io::load(&tga_path).expect("load tga");
    assert_eq!(tga.source, "TGA, 8-bit sRGB");
    let expected: f32 = image_io::srgb_to_linear(80.0 / 255.0);
    assert_eq!(tga.image.pixel(5, 0), [f16::from_f32(expected).to_f32(), 0.0, tga.image.pixel(5, 0)[2], 1.0]);

    let jpeg_path: PathBuf = scratch("small.jpg");
    rgb.save_with_format(&jpeg_path, ImageFormat::Jpeg).expect("jpeg");
    let jpeg: LoadedImage = image_io::load(&jpeg_path).expect("load jpeg");
    assert_eq!((jpeg.image.width, jpeg.image.height), (16, 8));
    assert_eq!(jpeg.source, "JPEG, 8-bit sRGB");

    let hdr: ImageBuffer<Rgb<f32>, Vec<f32>> =
        ImageBuffer::from_fn(8, 4, |x: u32, _y: u32| Rgb([x as f32 * 2.0, 0.5, 0.0]));
    let hdr_path: PathBuf = scratch("small.hdr");
    hdr.save_with_format(&hdr_path, ImageFormat::Hdr).expect("hdr");
    let loaded: LoadedImage = image_io::load(&hdr_path).expect("load hdr");
    assert_eq!(loaded.source, "HDR, 32-bit float linear");
    // Radiance RGBE keeps 8 mantissa bits; values above 1 stay linear (not clamped)
    let texel: [f32; 4] = loaded.image.pixel(7, 2);
    assert!((texel[0] - 14.0).abs() < 0.1 && (texel[1] - 0.5).abs() < 0.01 && texel[3] == 1.0, "{texel:?}");
}
