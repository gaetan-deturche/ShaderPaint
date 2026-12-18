//! DDS opening: legacy (FourCC, bit masks) and DX10 headers, every uncompressed format against hand-made texels,
//! BC1–BC7 decoded on WARP against CPU reference decoders, mips / arrays / cubemaps / volumes, clear failures.

use std::path::Path;

use half::f16;
use shaderpaint_core::gpu::{AdapterKind, Gpu};
use shaderpaint_core::image_io::{self, LinearImage, LoadedImage, linear_to_srgb, srgb_to_linear};

// Header flags
const CAPS_HEIGHT_WIDTH_PIXELFORMAT: u32 = 0x1 | 0x2 | 0x4 | 0x1000;
const MIPMAPCOUNT: u32 = 0x20000;
const DEPTH: u32 = 0x80_0000;
// Pixel format flags
const ALPHAPIXELS: u32 = 0x1;
const ALPHA: u32 = 0x2;
const FOURCC: u32 = 0x4;
const RGB: u32 = 0x40;
const LUMINANCE: u32 = 0x2_0000;
// caps2
const CUBEMAP_ALL_FACES: u32 = 0x200 | 0xFC00;
const VOLUME: u32 = 0x20_0000;

/// Texels' bytes, each with its expected RGBA.
type Texels = Vec<(Vec<u8>, [f32; 4])>;

fn code(text: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*text)
}

/// What a test file's header says.
#[derive(Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    depth: u32,
    mips: u32,
    pf_flags: u32,
    fourcc: u32,
    bits: u32,
    masks: [u32; 4],
    caps2: u32,
    /// DXGI format, resource dimension, misc flag, array size.
    dx10: Option<(u32, u32, u32, u32)>,
}

impl Header {
    fn dxgi(format: u32, width: u32, height: u32) -> Header {
        Header {
            width,
            height,
            depth: 0,
            mips: 1,
            pf_flags: FOURCC,
            fourcc: code(b"DX10"),
            bits: 0,
            masks: [0; 4],
            caps2: 0,
            dx10: Some((format, 3, 0, 1)),
        }
    }

    fn fourcc(fourcc: u32, width: u32, height: u32) -> Header {
        Header { pf_flags: FOURCC, fourcc, dx10: None, ..Header::dxgi(0, width, height) }
    }

    fn masks(pf_flags: u32, bits: u32, masks: [u32; 4], width: u32, height: u32) -> Header {
        Header { pf_flags, fourcc: 0, bits, masks, dx10: None, ..Header::dxgi(0, width, height) }
    }
}

fn dds_file(header: &Header, data: &[u8]) -> Vec<u8> {
    let mut words: Vec<u32> = vec![
        124,
        CAPS_HEIGHT_WIDTH_PIXELFORMAT
            | if header.mips > 1 { MIPMAPCOUNT } else { 0 }
            | if header.depth > 0 { DEPTH } else { 0 },
        header.height,
        header.width,
        0,
        header.depth,
        header.mips,
    ];
    words.extend([0; 11]);
    words.extend([32, header.pf_flags, header.fourcc, header.bits]);
    words.extend(header.masks);
    // caps: texture, + complex + mipmap when there are mips
    words.extend([0x1000 | if header.mips > 1 { 0x40_0008 } else { 0 }, header.caps2, 0, 0, 0]);
    if let Some((format, dimension, misc, array)) = header.dx10 {
        words.extend([format, dimension, misc, array, 0]);
    }
    let mut bytes: Vec<u8> = b"DDS ".to_vec();
    bytes.extend(words.iter().flat_map(|word: &u32| word.to_le_bytes()));
    bytes.extend_from_slice(data);
    bytes
}

fn load(bytes: &[u8]) -> LoadedImage {
    image_io::load_bytes(bytes, Path::new("test.dds")).expect("DDS opens")
}

fn load_error(bytes: &[u8], name: &str) -> String {
    match image_io::load_bytes(bytes, Path::new(name)) {
        Ok(_) => panic!("{name} opened"),
        Err(error) => format!("{error:#}"),
    }
}

fn halves(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|value: &f32| f16::from_f32(*value).to_bits().to_le_bytes()).collect()
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|value: &f32| value.to_le_bytes()).collect()
}

fn words16(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|value: &u16| value.to_le_bytes()).collect()
}

fn assert_close(got: [f32; 4], expected: [f32; 4], tolerance: f32, what: &str) {
    for channel in 0..4 {
        let difference: f32 = (got[channel] - expected[channel]).abs();
        let allowed: f32 = tolerance.max(expected[channel].abs() * 1e-3);
        assert!(difference <= allowed, "{what}: got {got:?}, expected {expected:?}");
    }
}

/// A row of texels, each against its expected RGBA.
fn check_texels(header: Header, texels: &[(Vec<u8>, [f32; 4])], name: &str) {
    let header: Header = Header { width: texels.len() as u32, height: 1, ..header };
    let data: Vec<u8> = texels.iter().flat_map(|(bytes, _)| bytes.clone()).collect();
    let loaded: LoadedImage = load(&dds_file(&header, &data));
    assert_eq!(loaded.source, format!("DDS, {name}"));
    assert_eq!((loaded.image.width, loaded.image.height), (texels.len() as u32, 1));
    for (x, (_, expected)) in texels.iter().enumerate() {
        assert_close(loaded.image.pixel(x as u32, 0), *expected, 1e-4, &format!("{name} texel {x}"));
    }
}

/// The user's file: legacy header, FourCC 113 (RGBA half), 64×64, 7 mips; only the top level opens, bit-exact.
#[test]
fn legacy_rgba16f_with_mips_opens_its_top_level_exactly() {
    let size: u32 = 64;
    let mut top: Vec<f32> = Vec::new();
    for y in 0..size {
        for x in 0..size {
            top.extend([x as f32 / 7.0 - 3.0, (y as f32 * 0.3).exp2(), ((x * y) % 13) as f32 * 0.01, 0.5]);
        }
    }
    let mut data: Vec<u8> = halves(&top);
    let mut level: u32 = size / 2;
    while level >= 1 {
        data.extend(halves(&vec![7.0; (level * level * 4) as usize]));
        level /= 2;
    }
    let header: Header = Header { mips: 7, ..Header::fourcc(113, size, size) };
    let loaded: LoadedImage = load(&dds_file(&header, &data));
    assert_eq!(loaded.source, "DDS, RGBA16F, 7 mips (top level opened)");
    let expected: Vec<f16> = top.iter().map(|value: &f32| f16::from_f32(*value)).collect();
    assert_eq!(loaded.image, LinearImage { width: size, height: size, pixels: expected });
}

/// The user's own file, when copied into `Claude/gui-test/data/`: mip 0's halves straight from the file.
#[test]
#[ignore = "needs Claude/gui-test/data/perlin_noise.dds (not in git)"]
fn the_users_perlin_noise_file_opens() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Claude/gui-test/data/perlin_noise.dds");
    let bytes: Vec<u8> = std::fs::read(&path).expect("perlin_noise.dds");
    let loaded: LoadedImage = image_io::load(&path).expect("opens");
    assert_eq!(loaded.source, "DDS, RGBA16F, 7 mips (top level opened)");
    let top: Vec<f16> = bytes[128..128 + 64 * 64 * 8]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair: &[u8; 2]| f16::from_bits(u16::from_le_bytes(*pair)))
        .collect();
    assert_eq!(loaded.image, LinearImage { width: 64, height: 64, pixels: top });
}

#[test]
fn dxgi_uncompressed_formats_decode() {
    let third: f32 = 1.0 / 3.0;
    let cases: Vec<(u32, &str, Texels)> = vec![
        (2, "RGBA32F", vec![(floats(&[1.5, -2.0, 1000.0, 0.25]), [1.5, -2.0, 1000.0, 0.25])]),
        (6, "RGB32F", vec![(floats(&[0.5, 4.0, -1.0]), [0.5, 4.0, -1.0, 1.0])]),
        (10, "RGBA16F", vec![(halves(&[0.5, -3.0, 100.0, 1.0]), [0.5, -3.0, 100.0, 1.0])]),
        (11, "RGBA16", vec![(words16(&[65535, 0, 32768, 13107]), [1.0, 0.0, 32768.0 / 65535.0, 0.2])]),
        (13, "RGBA16 SNORM", vec![(words16(&[32767, 0x8000, 0x8001, 0]), [1.0, -1.0, -1.0, 0.0])]),
        (16, "RG32F", vec![(floats(&[2.0, -0.5]), [2.0, -0.5, 0.0, 1.0])]),
        (
            24,
            "RGB10A2",
            vec![((1023u32 | (512 << 10) | (2 << 30)).to_le_bytes().to_vec(), [1.0, 512.0 / 1023.0, 0.0, 2.0 / 3.0])],
        ),
        (26, "R11G11B10F", vec![((960u32 | (896 << 11) | (512 << 22)).to_le_bytes().to_vec(), [1.0, 0.5, 2.0, 1.0])]),
        (28, "RGBA8", vec![(vec![255, 0, 128, 51], [1.0, 0.0, 128.0 / 255.0, 0.2])]),
        (29, "RGBA8 sRGB", vec![(vec![255, 0, 128, 51], [1.0, 0.0, srgb_to_linear(128.0 / 255.0), 0.2])]),
        (31, "RGBA8 SNORM", vec![(vec![127, 0x81, 0x80, 0], [1.0, -1.0, -1.0, 0.0])]),
        (34, "RG16F", vec![(halves(&[-8.0, 0.125]), [-8.0, 0.125, 0.0, 1.0])]),
        (35, "RG16", vec![(words16(&[0, 65535]), [0.0, 1.0, 0.0, 1.0])]),
        (37, "RG16 SNORM", vec![(words16(&[16384, 0xC000]), [16384.0 / 32767.0, -16384.0 / 32767.0, 0.0, 1.0])]),
        (41, "R32F", vec![(floats(&[-7.5]), [-7.5, 0.0, 0.0, 1.0])]),
        (49, "RG8", vec![(vec![255, 85], [1.0, third, 0.0, 1.0])]),
        (51, "RG8 SNORM", vec![(vec![127, 0xC1], [1.0, -63.0 / 127.0, 0.0, 1.0])]),
        (54, "R16F", vec![(halves(&[3.25]), [3.25, 0.0, 0.0, 1.0])]),
        (56, "R16", vec![(words16(&[21845]), [third, 0.0, 0.0, 1.0])]),
        (58, "R16 SNORM", vec![(words16(&[0x8000]), [-1.0, 0.0, 0.0, 1.0])]),
        (61, "R8", vec![(vec![51], [0.2, 0.0, 0.0, 1.0])]),
        (63, "R8 SNORM", vec![(vec![0x81], [-1.0, 0.0, 0.0, 1.0])]),
        (65, "A8", vec![(vec![102], [0.0, 0.0, 0.0, 0.4])]),
        (
            67,
            "RGB9E5",
            vec![((256u32 | (511 << 9) | (15 << 27)).to_le_bytes().to_vec(), [0.5, 511.0 / 512.0, 0.0, 1.0])],
        ),
        (85, "B5G6R5", vec![(words16(&[(31 << 11) | 16]), [1.0, 0.0, 16.0 / 31.0, 1.0])]),
        (
            86,
            "B5G5R5A1",
            vec![
                (words16(&[(31 << 5) | (1 << 15)]), [0.0, 1.0, 0.0, 1.0]),
                (words16(&[31 << 10]), [1.0, 0.0, 0.0, 0.0]),
            ],
        ),
        (87, "BGRA8", vec![(vec![255, 0, 128, 51], [128.0 / 255.0, 0.0, 1.0, 0.2])]),
        (88, "BGRX8", vec![(vec![255, 0, 128, 51], [128.0 / 255.0, 0.0, 1.0, 1.0])]),
        (91, "BGRA8 sRGB", vec![(vec![255, 0, 128, 51], [srgb_to_linear(128.0 / 255.0), 0.0, 1.0, 0.2])]),
        (93, "BGRX8 sRGB", vec![(vec![0, 64, 0, 0], [0.0, srgb_to_linear(64.0 / 255.0), 0.0, 1.0])]),
        (
            115,
            "B4G4R4A4",
            vec![(words16(&[15 | (10 << 4) | (5 << 8) | (3 << 12)]), [5.0 / 15.0, 10.0 / 15.0, 1.0, 0.2])],
        ),
    ];
    for (format, name, texels) in cases {
        check_texels(Header::dxgi(format, 1, 1), &texels, name);
    }
}

#[test]
fn legacy_fourcc_and_mask_formats_decode() {
    for (fourcc, name, texel, expected) in [
        (36, "RGBA16", words16(&[65535, 0, 0, 65535]), [1.0, 0.0, 0.0, 1.0]),
        (110, "RGBA16 SNORM", words16(&[0x8000, 32767, 0, 0]), [-1.0, 1.0, 0.0, 0.0]),
        (111, "R16F", halves(&[-2.5]), [-2.5, 0.0, 0.0, 1.0]),
        (112, "RG16F", halves(&[1.5, 6.0]), [1.5, 6.0, 0.0, 1.0]),
        (113, "RGBA16F", halves(&[0.1, 0.2, 0.3, 0.4]), [0.1, 0.2, 0.3, 0.4]),
        (114, "R32F", floats(&[123.5]), [123.5, 0.0, 0.0, 1.0]),
        (115, "RG32F", floats(&[-1.0, 1e-3]), [-1.0, 1e-3, 0.0, 1.0]),
        (116, "RGBA32F", floats(&[9.0, 8.0, 7.0, 0.5]), [9.0, 8.0, 7.0, 0.5]),
    ] {
        check_texels(Header::fourcc(fourcc, 1, 1), &[(texel, expected)], name);
    }
    let rgba: [u32; 4] = [0xff, 0xff00, 0xff_0000, 0xff00_0000];
    let argb: [u32; 4] = [0xff_0000, 0xff00, 0xff, 0xff00_0000];
    let xrgb: [u32; 4] = [0xff_0000, 0xff00, 0xff, 0];
    for (flags, bits, masks, name, texel, expected) in [
        (RGB | ALPHAPIXELS, 32, rgba, "RGBA8", vec![255, 0, 51, 102], [1.0, 0.0, 0.2, 0.4]),
        (RGB, 32, [0xff, 0xff00, 0xff_0000, 0], "RGBX8", vec![255, 0, 51, 102], [1.0, 0.0, 0.2, 1.0]),
        (RGB | ALPHAPIXELS, 32, argb, "BGRA8", vec![255, 0, 51, 102], [0.2, 0.0, 1.0, 0.4]),
        (RGB, 32, xrgb, "BGRX8", vec![255, 0, 51, 102], [0.2, 0.0, 1.0, 1.0]),
        (RGB, 24, xrgb, "BGR8", vec![255, 0, 51], [0.2, 0.0, 1.0, 1.0]),
        (RGB, 16, [0xf800, 0x7e0, 0x1f, 0], "B5G6R5", words16(&[63 << 5]), [0.0, 1.0, 0.0, 1.0]),
        (
            RGB | ALPHAPIXELS,
            16,
            [0x7c00, 0x3e0, 0x1f, 0x8000],
            "B5G5R5A1",
            words16(&[(31 << 10) | (1 << 15)]),
            [1.0, 0.0, 0.0, 1.0],
        ),
        (RGB, 16, [0x7c00, 0x3e0, 0x1f, 0], "B5G5R5X1", words16(&[31]), [0.0, 0.0, 1.0, 1.0]),
        (
            RGB | ALPHAPIXELS,
            16,
            [0xf00, 0xf0, 0xf, 0xf000],
            "B4G4R4A4",
            words16(&[(15 << 8) | (5 << 12)]),
            [1.0, 0.0, 0.0, 1.0 / 3.0],
        ),
        (
            RGB | ALPHAPIXELS,
            32,
            [0x3ff, 0xffc00, 0x3ff0_0000, 0xc000_0000],
            "RGB10A2",
            (1023u32 << 20 | 3 << 30).to_le_bytes().to_vec(),
            [0.0, 0.0, 1.0, 1.0],
        ),
        (
            RGB | ALPHAPIXELS,
            32,
            [0x3ff0_0000, 0xffc00, 0x3ff, 0xc000_0000],
            "BGR10A2",
            (1023u32 << 20).to_le_bytes().to_vec(),
            [1.0, 0.0, 0.0, 0.0],
        ),
        (ALPHA, 8, [0, 0, 0, 0xff], "A8", vec![51], [0.0, 0.0, 0.0, 0.2]),
        (LUMINANCE, 8, [0xff, 0, 0, 0], "L8", vec![51], [0.2, 0.2, 0.2, 1.0]),
        (LUMINANCE, 16, [0xffff, 0, 0, 0], "L16", words16(&[65535]), [1.0, 1.0, 1.0, 1.0]),
        (LUMINANCE | ALPHAPIXELS, 16, [0xff, 0, 0, 0xff00], "A8L8", vec![51, 102], [0.2, 0.2, 0.2, 0.4]),
    ] {
        check_texels(Header::masks(flags, bits, masks, 1, 1), &[(texel, expected)], name);
    }
}

/// Mips, arrays, cubemaps and volumes open the top level of their first image, and say so.
#[test]
fn only_the_first_image_opens() {
    let texel = |value: f32| -> Vec<u8> { halves(&[value, value, value, 1.0]) };
    let cases: [(Header, u32, &str); 4] = [
        (
            Header { mips: 2, dx10: Some((10, 3, 0, 3)), ..Header::dxgi(10, 2, 2) },
            3 * 5,
            "DDS, RGBA16F, 3 layers, 2 mips (layer 0, top level opened)",
        ),
        (
            Header { caps2: CUBEMAP_ALL_FACES, ..Header::fourcc(113, 2, 2) },
            6 * 4,
            "DDS, RGBA16F, cubemap (face +X opened)",
        ),
        (
            Header { dx10: Some((10, 3, 0x4, 2)), ..Header::dxgi(10, 2, 2) },
            12 * 4,
            "DDS, RGBA16F, 2 cubemaps (cubemap 0, face +X opened)",
        ),
        (
            Header { depth: 3, caps2: VOLUME, dx10: Some((10, 4, 0, 1)), ..Header::dxgi(10, 2, 2) },
            3 * 4,
            "DDS, RGBA16F, depth 3 (slice 0 opened)",
        ),
    ];
    for (header, texels, source) in cases {
        // The first image's 4 top-level texels are 0.25, every other texel 9
        let mut data: Vec<u8> = Vec::new();
        for index in 0..texels {
            data.extend(texel(if index < 4 { 0.25 } else { 9.0 }));
        }
        let loaded: LoadedImage = load(&dds_file(&header, &data));
        assert_eq!(loaded.source, source);
        assert_eq!((loaded.image.width, loaded.image.height), (2, 2));
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(loaded.image.pixel(x, y), [0.25, 0.25, 0.25, 1.0], "{source}");
            }
        }
    }
}

#[test]
fn bad_and_unsupported_files_fail_clearly() {
    // DXGI R32G32B32A32_UINT
    let error: String = load_error(&dds_file(&Header::dxgi(3, 1, 1), &[0; 16]), "uint.dds");
    assert!(error.contains("DDS format") && error.contains("not supported"), "{error}");
    let error: String = load_error(&dds_file(&Header::fourcc(code(b"UYVY"), 2, 1), &[0; 4]), "yuv.dds");
    assert!(error.contains("FourCC 'UYVY' is not supported"), "{error}");
    let error: String = load_error(&dds_file(&Header::fourcc(code(b"DXT2"), 4, 4), &[0; 16]), "dxt2.dds");
    assert!(error.contains("premultiplied"), "{error}");
    let error: String = load_error(&dds_file(&Header::fourcc(113, 4, 4), &[0; 100]), "short.dds");
    assert!(error.contains("truncated"), "{error}");
    let error: String = load_error(&dds_file(&Header::dxgi(98, 4, 4), &[0; 16]), "bc7.dds");
    assert!(error.contains("BC7 DDS files are decoded on the GPU"), "{error}");
    let error: String = load_error(b"not a dds at all", "fake.dds");
    assert!(error.contains("not a DDS file"), "{error}");
    // Recognised by its magic whatever the extension
    let renamed: Vec<u8> = dds_file(&Header::fourcc(113, 1, 1), &halves(&[1.0, 2.0, 3.0, 4.0]));
    let loaded: LoadedImage = image_io::load_bytes(&renamed, Path::new("noise.png")).expect("opens by magic");
    assert_eq!(loaded.image.pixel(0, 0), [1.0, 2.0, 3.0, 4.0]);
}

// --- Block compression: random blocks, CPU reference decoders -------------------------------------------------

struct Random(u64);

impl Random {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn bytes(&mut self, count: usize) -> Vec<u8> {
        (0..count).map(|_| self.next() as u8).collect()
    }
}

/// Bits written least significant first, as BC6H and BC7 blocks read them.
struct BitWriter {
    block: u128,
    position: u32,
}

impl BitWriter {
    fn new() -> BitWriter {
        BitWriter { block: 0, position: 0 }
    }

    fn put(&mut self, value: u32, bits: u32) {
        self.block |= ((value as u128) & ((1u128 << bits) - 1)) << self.position;
        self.position += bits;
    }

    fn finish(self) -> [u8; 16] {
        assert_eq!(self.position, 128);
        self.block.to_le_bytes()
    }
}

const WEIGHTS4: [u32; 16] = [0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64];

fn rgb565(color: u16) -> [f32; 3] {
    let red: u32 = (color >> 11) as u32;
    let green: u32 = ((color >> 5) & 63) as u32;
    let blue: u32 = (color & 31) as u32;
    [
        ((red << 3) | (red >> 2)) as f32 / 255.0,
        ((green << 2) | (green >> 4)) as f32 / 255.0,
        ((blue << 3) | (blue >> 2)) as f32 / 255.0,
    ]
}

/// A BC1 colour block's 16 texels (`four_colors`: BC2/BC3 always interpolate four).
fn bc1_colors(block: &[u8], four_colors: bool) -> [[f32; 4]; 16] {
    let color0: u16 = u16::from_le_bytes([block[0], block[1]]);
    let color1: u16 = u16::from_le_bytes([block[2], block[3]]);
    let indices: u32 = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    let [c0, c1] = [rgb565(color0), rgb565(color1)];
    let mix = |a: f32, b: f32, numerator: f32, denominator: f32| -> f32 {
        (a * (denominator - numerator) + b * numerator) / denominator
    };
    let palette: [[f32; 4]; 4] = if four_colors || color0 > color1 {
        [
            [c0[0], c0[1], c0[2], 1.0],
            [c1[0], c1[1], c1[2], 1.0],
            [mix(c0[0], c1[0], 1.0, 3.0), mix(c0[1], c1[1], 1.0, 3.0), mix(c0[2], c1[2], 1.0, 3.0), 1.0],
            [mix(c0[0], c1[0], 2.0, 3.0), mix(c0[1], c1[1], 2.0, 3.0), mix(c0[2], c1[2], 2.0, 3.0), 1.0],
        ]
    } else {
        [
            [c0[0], c0[1], c0[2], 1.0],
            [c1[0], c1[1], c1[2], 1.0],
            [mix(c0[0], c1[0], 1.0, 2.0), mix(c0[1], c1[1], 1.0, 2.0), mix(c0[2], c1[2], 1.0, 2.0), 1.0],
            [0.0; 4],
        ]
    };
    std::array::from_fn(|texel: usize| palette[((indices >> (texel * 2)) & 3) as usize])
}

/// A BC3-alpha / BC4 / BC5 channel block's 16 values.
fn bc4_values(block: &[u8], signed: bool) -> [f32; 16] {
    let endpoint =
        |byte: u8| -> f32 { if signed { (byte as i8 as f32 / 127.0).max(-1.0) } else { byte as f32 / 255.0 } };
    let ordered: bool = if signed { (block[0] as i8) > (block[1] as i8) } else { block[0] > block[1] };
    let (a0, a1): (f32, f32) = (endpoint(block[0]), endpoint(block[1]));
    let mut palette: [f32; 8] = [a0, a1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    if ordered {
        for index in 1..7 {
            palette[index + 1] = (a0 * (7 - index) as f32 + a1 * index as f32) / 7.0;
        }
    } else {
        for index in 1..5 {
            palette[index + 1] = (a0 * (5 - index) as f32 + a1 * index as f32) / 5.0;
        }
        palette[6] = if signed { -1.0 } else { 0.0 };
        palette[7] = 1.0;
    }
    let mut indices: u64 = 0;
    for (byte, value) in block[2..8].iter().enumerate() {
        indices |= (*value as u64) << (byte * 8);
    }
    std::array::from_fn(|texel: usize| palette[((indices >> (texel * 3)) & 7) as usize])
}

fn bc_reference(format: u32, block: &[u8]) -> [[f32; 4]; 16] {
    match format {
        71 | 72 => bc1_colors(block, false),
        74 | 75 => {
            let mut texels: [[f32; 4]; 16] = bc1_colors(&block[8..], true);
            for (texel, rgba) in texels.iter_mut().enumerate() {
                rgba[3] = ((block[texel / 2] >> ((texel % 2) * 4)) & 15) as f32 / 15.0;
            }
            texels
        }
        77 | 78 => {
            let mut texels: [[f32; 4]; 16] = bc1_colors(&block[8..], true);
            let alpha: [f32; 16] = bc4_values(&block[..8], false);
            for (texel, rgba) in texels.iter_mut().enumerate() {
                rgba[3] = alpha[texel];
            }
            texels
        }
        80 | 81 => {
            let red: [f32; 16] = bc4_values(block, format == 81);
            std::array::from_fn(|texel: usize| [red[texel], 0.0, 0.0, 1.0])
        }
        83 | 84 => {
            let red: [f32; 16] = bc4_values(&block[..8], format == 84);
            let green: [f32; 16] = bc4_values(&block[8..], format == 84);
            std::array::from_fn(|texel: usize| [red[texel], green[texel], 0.0, 1.0])
        }
        _ => unreachable!(),
    }
}

/// A random BC7 mode 6 block (one subset, RGBA 7-bit endpoints + p-bits, 4-bit indices) and its texels in 8 bits.
fn bc7_mode6(random: &mut Random) -> ([u8; 16], [[u32; 4]; 16]) {
    let mut writer: BitWriter = BitWriter::new();
    writer.put(1 << 6, 7);
    let mut endpoints: [[u32; 4]; 2] = [[0; 4]; 2];
    for channel in 0..4 {
        for endpoint in &mut endpoints {
            endpoint[channel] = random.next() & 127;
            writer.put(endpoint[channel], 7);
        }
    }
    let p_bits: [u32; 2] = [random.next() & 1, random.next() & 1];
    writer.put(p_bits[0], 1);
    writer.put(p_bits[1], 1);
    let mut texels: [[u32; 4]; 16] = [[0; 4]; 16];
    for (texel, rgba) in texels.iter_mut().enumerate() {
        // The anchor texel's index has an implicit 0 top bit
        let index: u32 = random.next() & if texel == 0 { 7 } else { 15 };
        writer.put(index, if texel == 0 { 3 } else { 4 });
        let weight: u32 = WEIGHTS4[index as usize];
        for channel in 0..4 {
            let e0: u32 = (endpoints[0][channel] << 1) | p_bits[0];
            let e1: u32 = (endpoints[1][channel] << 1) | p_bits[1];
            rgba[channel] = ((64 - weight) * e0 + weight * e1 + 32) >> 6;
        }
    }
    (writer.finish(), texels)
}

/// A random BC6H mode 11 block (one region, 10-bit endpoints, no deltas) and its texels as half-float bits.
fn bc6h_mode11(random: &mut Random, signed: bool) -> ([u8; 16], [[u16; 3]; 16]) {
    let mut writer: BitWriter = BitWriter::new();
    writer.put(0b00011, 5);
    let mut endpoints: [[i32; 3]; 2] = [[0; 3]; 2];
    for endpoint in &mut endpoints {
        for channel in endpoint.iter_mut() {
            let bits: u32 = random.next() & 0x3ff;
            writer.put(bits, 10);
            *channel = if signed && bits & 0x200 != 0 { bits as i32 - 0x400 } else { bits as i32 };
        }
    }
    let unquantize = |value: i32| -> i32 {
        if signed {
            let magnitude: i32 = value.abs();
            let unquantized: i32 = if magnitude == 0 {
                0
            } else if magnitude >= 0x1ff {
                0x7fff
            } else {
                ((magnitude << 15) + 0x4000) >> 9
            };
            if value < 0 { -unquantized } else { unquantized }
        } else if value == 0 {
            0
        } else if value == 0x3ff {
            0xffff
        } else {
            ((value << 16) + 0x8000) >> 10
        }
    };
    let finish = |value: i32| -> u16 {
        if signed {
            if value < 0 { 0x8000 | (((-value) * 31) >> 5) as u16 } else { ((value * 31) >> 5) as u16 }
        } else {
            ((value * 31) >> 6) as u16
        }
    };
    let mut texels: [[u16; 3]; 16] = [[0; 3]; 16];
    for (texel, rgb) in texels.iter_mut().enumerate() {
        let index: u32 = random.next() & if texel == 0 { 7 } else { 15 };
        writer.put(index, if texel == 0 { 3 } else { 4 });
        let weight: i32 = WEIGHTS4[index as usize] as i32;
        for channel in 0..3 {
            let e0: i32 = unquantize(endpoints[0][channel]);
            let e1: i32 = unquantize(endpoints[1][channel]);
            rgb[channel] = finish(((64 - weight) * e0 + weight * e1 + 32) >> 6);
        }
    }
    (writer.finish(), texels)
}

/// Random blocks for `format` covering width×height, with each texel's expected RGBA (`exact`: BC6H's halves).
fn bc_image(format: u32, width: u32, height: u32, seed: u64) -> (Vec<u8>, Vec<[f32; 4]>, bool) {
    let mut random: Random = Random(seed);
    let (blocks_x, blocks_y): (u32, u32) = (width.div_ceil(4), height.div_ceil(4));
    let mut data: Vec<u8> = Vec::new();
    let mut expected: Vec<[f32; 4]> = vec![[0.0; 4]; (width * height) as usize];
    let mut exact: bool = false;
    for block_y in 0..blocks_y {
        for block_x in 0..blocks_x {
            let texels: [[f32; 4]; 16] = match format {
                95 | 96 => {
                    exact = true;
                    let (block, halves) = bc6h_mode11(&mut random, format == 96);
                    data.extend(block);
                    halves.map(|rgb: [u16; 3]| {
                        let [red, green, blue] = rgb.map(|bits: u16| f16::from_bits(bits).to_f32());
                        [red, green, blue, 1.0]
                    })
                }
                98 | 99 => {
                    let (block, bytes) = bc7_mode6(&mut random);
                    data.extend(block);
                    bytes.map(|rgba: [u32; 4]| rgba.map(|value: u32| value as f32 / 255.0))
                }
                _ => {
                    let size: usize = if matches!(format, 71 | 72 | 80 | 81) { 8 } else { 16 };
                    let block: Vec<u8> = random.bytes(size);
                    data.extend(&block);
                    bc_reference(format, &block)
                }
            };
            for (texel, rgba) in texels.iter().enumerate() {
                let x: u32 = block_x * 4 + texel as u32 % 4;
                let y: u32 = block_y * 4 + texel as u32 / 4;
                if x < width && y < height {
                    expected[(y * width + x) as usize] = *rgba;
                }
            }
        }
    }
    (data, expected, exact)
}

fn check_bc(gpu: &Gpu, header: Header, format: u32, name: &str) {
    let srgb: bool = matches!(format, 72 | 75 | 78 | 99);
    // A partial block row and column
    let (width, height): (u32, u32) = (10, 7);
    let (data, expected, exact) = bc_image(format, width, height, format as u64 * 77 + header.fourcc as u64);
    let header: Header = Header { width, height, ..header };
    let loaded: LoadedImage =
        image_io::load_bytes_on(gpu, &dds_file(&header, &data), Path::new("bc.dds")).expect("BC opens");
    assert_eq!(loaded.source, format!("DDS, {name}"));
    assert_eq!((loaded.image.width, loaded.image.height), (width, height));
    for y in 0..height {
        for x in 0..width {
            let mut got: [f32; 4] = loaded.image.pixel(x, y);
            let wanted: [f32; 4] = expected[(y * width + x) as usize];
            let what: String = format!("{name} at {x},{y}");
            if exact {
                let wanted: [f32; 4] = wanted.map(|value: f32| f16::from_f32(value).to_f32());
                assert_eq!(got, wanted, "{what}");
                continue;
            }
            if srgb {
                // sRGB formats come out linear: compare encoded
                for value in &mut got[..3] {
                    *value = linear_to_srgb(*value);
                }
            }
            // BC1–BC5 interpolate within D3D's tolerance; BC7 is exact in 8 bits (half a code covers the f16 rounding)
            let tolerance: f32 = match (srgb, format) {
                (true, _) => 2.5 / 255.0,
                (false, 98) => 0.5 / 255.0,
                _ => 1.5 / 255.0,
            };
            assert_close(got, wanted, tolerance, &what);
        }
    }
}

#[test]
fn block_compressed_formats_decode_on_warp() {
    let gpu: Gpu = Gpu::new(AdapterKind::Warp).expect("WARP");
    for (format, name) in [
        (71, "BC1"),
        (72, "BC1 sRGB"),
        (74, "BC2"),
        (75, "BC2 sRGB"),
        (77, "BC3"),
        (78, "BC3 sRGB"),
        (80, "BC4"),
        (81, "BC4 SNORM"),
        (83, "BC5"),
        (84, "BC5 SNORM"),
        (95, "BC6H UF16"),
        (96, "BC6H SF16"),
        (98, "BC7"),
        (99, "BC7 sRGB"),
    ] {
        check_bc(&gpu, Header::dxgi(format, 0, 0), format, name);
    }
    for (fourcc, format, name) in [
        (b"DXT1", 71, "BC1 (DXT1)"),
        (b"DXT3", 74, "BC2 (DXT3)"),
        (b"DXT5", 77, "BC3 (DXT5)"),
        (b"ATI1", 80, "BC4"),
        (b"BC4U", 80, "BC4"),
        (b"BC4S", 81, "BC4 SNORM"),
        (b"ATI2", 83, "BC5"),
        (b"BC5U", 83, "BC5"),
        (b"BC5S", 84, "BC5 SNORM"),
    ] {
        check_bc(&gpu, Header::fourcc(code(fourcc), 0, 0), format, name);
    }
    gpu.wait_idle().expect("idle");
}

// --- Export ---------------------------------------------------------------------------------------------------

/// Odd size, HDR and negative values, varying alpha.
fn export_pattern() -> LinearImage {
    let (width, height): (u32, u32) = (37, 23);
    let mut pixels: Vec<f16> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let red: f32 = x as f32 / 9.0 - 1.0;
            let green: f32 = (y as f32 * 0.4).exp2() / 50.0;
            let blue: f32 = ((x * 31 + y * 17) % 97) as f32 / 96.0;
            let alpha: f32 = (x + y) as f32 / (width + height - 2) as f32;
            pixels.extend([red, green, blue, alpha].map(f16::from_f32));
        }
    }
    LinearImage { width, height, pixels }
}

fn export_path(name: &str) -> std::path::PathBuf {
    let folder: std::path::PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dds_export");
    std::fs::create_dir_all(&folder).expect("scratch folder");
    folder.join(name)
}

fn word(bytes: &[u8], index: usize) -> u32 {
    let start: usize = 4 + index * 4;
    u32::from_le_bytes([bytes[start], bytes[start + 1], bytes[start + 2], bytes[start + 3]])
}

/// The header says what a reader needs and agrees with itself and the file's length.
fn check_header(bytes: &[u8], width: u32, height: u32, dxgi: u32, texel_bytes: u32) {
    assert_eq!(&bytes[..4], b"DDS ");
    assert_eq!(word(bytes, 0), 124, "header size");
    let flags: u32 = word(bytes, 1);
    assert_eq!(flags & 0x1007, 0x1007, "CAPS | HEIGHT | WIDTH | PIXELFORMAT");
    assert_eq!(flags & 0x8, 0x8, "PITCH");
    assert_eq!(flags & 0x80000, 0, "no LINEARSIZE with PITCH");
    assert_eq!((word(bytes, 2), word(bytes, 3)), (height, width));
    assert_eq!(word(bytes, 4), width * texel_bytes, "pitch");
    assert!(word(bytes, 6) <= 1, "one mip level");
    assert_eq!(word(bytes, 18), 32, "pixel format size");
    assert_eq!(word(bytes, 19), 0x4, "FOURCC only");
    assert_eq!(word(bytes, 20), code(b"DX10"));
    assert_eq!(word(bytes, 26) & 0x1000, 0x1000, "caps TEXTURE");
    assert_eq!(word(bytes, 27), 0, "not a cubemap or volume");
    assert_eq!([word(bytes, 31), word(bytes, 32), word(bytes, 33), word(bytes, 34)], [dxgi, 3, 0, 1]);
    assert_eq!(word(bytes, 35), 1, "straight alpha");
    assert_eq!(bytes.len() as u32, 4 + 124 + 20 + width * height * texel_bytes, "file length");
    // An independent reader agrees
    let parsed: ddsfile::Dds = ddsfile::Dds::read(bytes).expect("ddsfile reads it");
    assert_eq!(parsed.get_dxgi_format().map(|format| format as u32), Some(dxgi));
    assert_eq!(parsed.get_pitch(), Some(width * texel_bytes));
    assert_eq!(parsed.get_num_array_layers(), 1);
    assert_eq!(parsed.get_data(0).expect("layer 0").len() as u32, width * height * texel_bytes);
}

#[test]
fn exports_round_trip_with_valid_headers() {
    use image_io::ExportFormat;
    let original: LinearImage = export_pattern();
    let (width, height): (u32, u32) = (original.width, original.height);
    for (format, source, dxgi, texel_bytes) in [
        (ExportFormat::DdsHalf, "DDS, RGBA16F", 10, 8),
        (ExportFormat::DdsFloat, "DDS, RGBA32F", 2, 16),
        (ExportFormat::DdsRgba8Srgb, "DDS, RGBA8 sRGB", 29, 4),
    ] {
        let path = export_path(&format!("pattern_{format:?}.dds"));
        image_io::save(&original, &path, format).expect("export");
        image_io::check_extension(&path, format).expect(".dds");
        let bytes: Vec<u8> = std::fs::read(&path).expect("exported file");
        check_header(&bytes, width, height, dxgi, texel_bytes);
        let loaded: LoadedImage = image_io::load(&path).expect("reopens");
        assert_eq!(loaded.source, source);
        if format != ExportFormat::DdsRgba8Srgb {
            assert_eq!(loaded.image, original, "{source} is exact");
            continue;
        }
        // 8-bit: the same pixels as a PNG 8-bit export, and within half a code of the source in sRGB
        let png = export_path("pattern_png8.png");
        image_io::save(&original, &png, ExportFormat::Png8).expect("png");
        assert_eq!(loaded.image, image_io::load(&png).expect("png reopens").image, "DDS RGBA8 == PNG 8-bit");
        for y in 0..height {
            for x in 0..width {
                let source: [f32; 4] = original.pixel(x, y);
                let got: [f32; 4] = loaded.image.pixel(x, y);
                for channel in 0..4 {
                    let clamped: f32 = source[channel].clamp(0.0, 1.0);
                    let (wanted, value): (f32, f32) = if channel < 3 {
                        (linear_to_srgb(clamped), linear_to_srgb(got[channel].max(0.0)))
                    } else {
                        (clamped, got[channel])
                    };
                    assert!(
                        (wanted - value).abs() <= 0.5 / 255.0 + 2e-3,
                        "RGBA8 at {x},{y} channel {channel}: {value} vs {wanted}"
                    );
                }
            }
        }
    }
}
