//! Canvas operations on whole images (every pixel layer gets the same one). Exact for crop, canvas size, flips and
//! quarter turns; resize and free rotation resample in premultiplied alpha (no dark fringes around transparency).

use half::f16;

use crate::image_io::LinearImage;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Filter {
    Nearest,
    Bilinear,
    Bicubic,
    Lanczos3,
}

impl Filter {
    pub const ALL: [Filter; 4] = [Filter::Nearest, Filter::Bilinear, Filter::Bicubic, Filter::Lanczos3];

    pub fn label(self) -> &'static str {
        match self {
            Filter::Nearest => "Nearest",
            Filter::Bilinear => "Bilinear",
            Filter::Bicubic => "Bicubic (Catmull-Rom)",
            Filter::Lanczos3 => "Lanczos 3",
        }
    }

    /// Kernel radius in source pixels at scale 1.
    fn radius(self) -> f32 {
        match self {
            Filter::Nearest => 0.5,
            Filter::Bilinear => 1.0,
            Filter::Bicubic => 2.0,
            Filter::Lanczos3 => 3.0,
        }
    }

    fn weight(self, distance: f32) -> f32 {
        let x: f32 = distance.abs();
        match self {
            Filter::Nearest => {
                if x <= 0.5 {
                    1.0
                } else {
                    0.0
                }
            }
            Filter::Bilinear => (1.0 - x).max(0.0),
            Filter::Bicubic => {
                // Catmull-Rom (B = 0, C = 0.5)
                if x < 1.0 {
                    1.5 * x * x * x - 2.5 * x * x + 1.0
                } else if x < 2.0 {
                    -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
                } else {
                    0.0
                }
            }
            Filter::Lanczos3 => {
                if x < 1e-6 {
                    1.0
                } else if x < 3.0 {
                    let pi_x: f32 = std::f32::consts::PI * x;
                    3.0 * pi_x.sin() * (pi_x / 3.0).sin() / (pi_x * pi_x)
                } else {
                    0.0
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Anchor {
    TopLeft,
    Top,
    TopRight,
    Left,
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl Anchor {
    pub const ALL: [Anchor; 9] = [
        Anchor::TopLeft,
        Anchor::Top,
        Anchor::TopRight,
        Anchor::Left,
        Anchor::Center,
        Anchor::Right,
        Anchor::BottomLeft,
        Anchor::Bottom,
        Anchor::BottomRight,
    ];

    /// 0, 0.5 or 1 per axis: where the old image sits in the new canvas.
    fn fractions(self) -> (f32, f32) {
        let index: usize = Anchor::ALL.iter().position(|anchor: &Anchor| *anchor == self).expect("listed");
        ((index % 3) as f32 * 0.5, (index / 3) as f32 * 0.5)
    }

    pub fn parse(text: &str) -> Option<Anchor> {
        let names: [&str; 9] =
            ["top-left", "top", "top-right", "left", "center", "right", "bottom-left", "bottom", "bottom-right"];
        names.iter().position(|name: &&str| *name == text).map(|index: usize| Anchor::ALL[index])
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum CanvasOp {
    Crop {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    Resize {
        width: u32,
        height: u32,
        filter: Filter,
    },
    /// The image stays at its size, placed by `anchor` in a canvas filled with `fill` (straight RGBA).
    CanvasSize {
        width: u32,
        height: u32,
        anchor: Anchor,
        fill: [f32; 4],
    },
    RotateClockwise,
    RotateCounterClockwise,
    Rotate180,
    FlipHorizontal,
    FlipVertical,
    /// Clockwise degrees; the canvas grows to hold the rotated image, `fill` around it.
    Rotate {
        degrees: f32,
        fill: [f32; 4],
    },
}

impl CanvasOp {
    pub fn label(&self) -> String {
        match self {
            CanvasOp::Crop { width, height, .. } => format!("Crop to {width} × {height}"),
            CanvasOp::Resize { width, height, filter } => {
                format!("Resize image to {width} × {height} ({})", filter.label())
            }
            CanvasOp::CanvasSize { width, height, .. } => format!("Canvas size {width} × {height}"),
            CanvasOp::RotateClockwise => "Rotate 90° clockwise".into(),
            CanvasOp::RotateCounterClockwise => "Rotate 90° counter-clockwise".into(),
            CanvasOp::Rotate180 => "Rotate 180°".into(),
            CanvasOp::FlipHorizontal => "Flip horizontal".into(),
            CanvasOp::FlipVertical => "Flip vertical".into(),
            CanvasOp::Rotate { degrees, .. } => format!("Rotate {degrees}°"),
        }
    }

    /// Checks the op against the current canvas size.
    pub fn validate(&self, size: [u32; 2]) -> Result<(), String> {
        let check = |width: u32, height: u32| -> Result<(), String> {
            if width == 0 || height == 0 || width > 16384 || height > 16384 {
                Err(format!("{width} × {height}: sizes must be 1..16384"))
            } else {
                Ok(())
            }
        };
        match *self {
            CanvasOp::Crop { x, y, width, height } => {
                check(width, height)?;
                if x + width > size[0] || y + height > size[1] {
                    return Err(format!("the crop {x},{y} {width}×{height} leaves the {}×{} canvas", size[0], size[1]));
                }
                Ok(())
            }
            CanvasOp::Resize { width, height, .. } | CanvasOp::CanvasSize { width, height, .. } => check(width, height),
            CanvasOp::Rotate { degrees, .. } if !degrees.is_finite() => Err("the angle must be a number".into()),
            _ => {
                let [width, height] = self.new_size(size);
                check(width, height)
            }
        }
    }

    pub fn new_size(&self, size: [u32; 2]) -> [u32; 2] {
        match *self {
            CanvasOp::Crop { width, height, .. }
            | CanvasOp::Resize { width, height, .. }
            | CanvasOp::CanvasSize { width, height, .. } => [width, height],
            CanvasOp::RotateClockwise | CanvasOp::RotateCounterClockwise => [size[1], size[0]],
            CanvasOp::Rotate180 | CanvasOp::FlipHorizontal | CanvasOp::FlipVertical => size,
            CanvasOp::Rotate { degrees, .. } => {
                let (sin, cos): (f32, f32) = degrees.to_radians().sin_cos();
                let width: f32 = size[0] as f32 * cos.abs() + size[1] as f32 * sin.abs();
                let height: f32 = size[0] as f32 * sin.abs() + size[1] as f32 * cos.abs();
                // Snap away float noise (90° gives 1e-5 extra) before rounding up
                [((width - 1e-3).ceil() as u32).max(1), ((height - 1e-3).ceil() as u32).max(1)]
            }
        }
    }

    pub fn apply(&self, image: &LinearImage) -> LinearImage {
        let size: [u32; 2] = [image.width, image.height];
        let [width, height] = self.new_size(size);
        match *self {
            CanvasOp::Crop { x, y, .. } => {
                remap(image, width, height, |out_x, out_y| Some((out_x + x, out_y + y)), [0.0; 4])
            }
            CanvasOp::CanvasSize { anchor, fill, .. } => {
                let (fraction_x, fraction_y): (f32, f32) = anchor.fractions();
                let offset_x: i64 = ((width as i64 - size[0] as i64) as f32 * fraction_x).round() as i64;
                let offset_y: i64 = ((height as i64 - size[1] as i64) as f32 * fraction_y).round() as i64;
                remap(
                    image,
                    width,
                    height,
                    |out_x, out_y| {
                        let source_x: i64 = out_x as i64 - offset_x;
                        let source_y: i64 = out_y as i64 - offset_y;
                        (source_x >= 0 && source_y >= 0 && source_x < size[0] as i64 && source_y < size[1] as i64)
                            .then_some((source_x as u32, source_y as u32))
                    },
                    fill,
                )
            }
            CanvasOp::RotateClockwise => {
                remap(image, width, height, |out_x, out_y| Some((out_y, size[1] - 1 - out_x)), [0.0; 4])
            }
            CanvasOp::RotateCounterClockwise => {
                remap(image, width, height, |out_x, out_y| Some((size[0] - 1 - out_y, out_x)), [0.0; 4])
            }
            CanvasOp::Rotate180 => {
                remap(image, width, height, |out_x, out_y| Some((size[0] - 1 - out_x, size[1] - 1 - out_y)), [0.0; 4])
            }
            CanvasOp::FlipHorizontal => {
                remap(image, width, height, |out_x, out_y| Some((size[0] - 1 - out_x, out_y)), [0.0; 4])
            }
            CanvasOp::FlipVertical => {
                remap(image, width, height, |out_x, out_y| Some((out_x, size[1] - 1 - out_y)), [0.0; 4])
            }
            CanvasOp::Resize { filter, .. } => resize(image, width, height, filter),
            CanvasOp::Rotate { degrees, fill } => rotate(image, width, height, degrees, fill),
        }
    }
}

/// Each output pixel copies a source pixel (or `fill` where `source` is None). Exact.
fn remap(
    image: &LinearImage,
    width: u32,
    height: u32,
    source: impl Fn(u32, u32) -> Option<(u32, u32)>,
    fill: [f32; 4],
) -> LinearImage {
    let fill: [f16; 4] = fill.map(f16::from_f32);
    let mut pixels: Vec<f16> = Vec::with_capacity((width * height * 4) as usize);
    for out_y in 0..height {
        for out_x in 0..width {
            match source(out_x, out_y) {
                Some((x, y)) => {
                    let start: usize = ((y * image.width + x) * 4) as usize;
                    pixels.extend_from_slice(&image.pixels[start..start + 4]);
                }
                None => pixels.extend_from_slice(&fill),
            }
        }
    }
    LinearImage { width, height, pixels }
}

fn premultiplied(image: &LinearImage) -> Vec<[f32; 4]> {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|texel: &[f16; 4]| {
            let alpha: f32 = texel[3].to_f32();
            [texel[0].to_f32() * alpha, texel[1].to_f32() * alpha, texel[2].to_f32() * alpha, alpha]
        })
        .collect()
}

fn unpremultiply(value: [f32; 4]) -> [f16; 4] {
    let alpha: f32 = value[3];
    if alpha.abs() < 1e-8 {
        return [f16::ZERO; 4];
    }
    [value[0] / alpha, value[1] / alpha, value[2] / alpha, alpha].map(f16::from_f32)
}

/// Weights (source index, weight) per output index along one axis; widened when downscaling.
fn axis_weights(source: u32, target: u32, filter: Filter) -> Vec<Vec<(u32, f32)>> {
    let scale: f32 = source as f32 / target as f32;
    let stretch: f32 = scale.max(1.0);
    let support: f32 = filter.radius() * stretch;
    (0..target)
        .map(|out: u32| {
            let center: f32 = (out as f32 + 0.5) * scale;
            if filter == Filter::Nearest {
                return vec![((center.floor() as u32).min(source - 1), 1.0)];
            }
            let first: i64 = (center - support).floor() as i64;
            let last: i64 = (center + support).ceil() as i64;
            let mut weights: Vec<(u32, f32)> = Vec::new();
            for index in first..=last {
                let weight: f32 = filter.weight((index as f32 + 0.5 - center) / stretch);
                if weight != 0.0 {
                    weights.push((index.clamp(0, source as i64 - 1) as u32, weight));
                }
            }
            let total: f32 = weights.iter().map(|(_, weight)| weight).sum();
            weights.iter_mut().for_each(|(_, weight)| *weight /= total);
            weights
        })
        .collect()
}

fn resize(image: &LinearImage, width: u32, height: u32, filter: Filter) -> LinearImage {
    let source: Vec<[f32; 4]> = premultiplied(image);
    let horizontal: Vec<Vec<(u32, f32)>> = axis_weights(image.width, width, filter);
    let vertical: Vec<Vec<(u32, f32)>> = axis_weights(image.height, height, filter);
    // Horizontal pass: image.height rows of `width`
    let mut rows: Vec<[f32; 4]> = vec![[0.0; 4]; (width * image.height) as usize];
    for y in 0..image.height {
        for (out_x, weights) in horizontal.iter().enumerate() {
            let mut sum: [f32; 4] = [0.0; 4];
            for (x, weight) in weights {
                let texel: [f32; 4] = source[(y * image.width + x) as usize];
                for channel in 0..4 {
                    sum[channel] += texel[channel] * weight;
                }
            }
            rows[(y * width) as usize + out_x] = sum;
        }
    }
    let mut pixels: Vec<f16> = Vec::with_capacity((width * height * 4) as usize);
    for weights in &vertical {
        for out_x in 0..width {
            let mut sum: [f32; 4] = [0.0; 4];
            for (y, weight) in weights {
                let texel: [f32; 4] = rows[(y * width + out_x) as usize];
                for channel in 0..4 {
                    sum[channel] += texel[channel] * weight;
                }
            }
            pixels.extend_from_slice(&unpremultiply(sum));
        }
    }
    LinearImage { width, height, pixels }
}

fn rotate(image: &LinearImage, width: u32, height: u32, degrees: f32, fill: [f32; 4]) -> LinearImage {
    let source: Vec<[f32; 4]> = premultiplied(image);
    let fill_premultiplied: [f32; 4] = [fill[0] * fill[3], fill[1] * fill[3], fill[2] * fill[3], fill[3]];
    let (sin, cos): (f32, f32) = degrees.to_radians().sin_cos();
    let source_center: (f32, f32) = (image.width as f32 * 0.5, image.height as f32 * 0.5);
    let target_center: (f32, f32) = (width as f32 * 0.5, height as f32 * 0.5);
    let fetch = |x: i64, y: i64| -> [f32; 4] {
        if x < 0 || y < 0 || x >= image.width as i64 || y >= image.height as i64 {
            fill_premultiplied
        } else {
            source[(y as u32 * image.width + x as u32) as usize]
        }
    };
    let mut pixels: Vec<f16> = Vec::with_capacity((width * height * 4) as usize);
    for out_y in 0..height {
        for out_x in 0..width {
            // Inverse rotation (clockwise on screen, y down) of the pixel centre into the source
            let dx: f32 = out_x as f32 + 0.5 - target_center.0;
            let dy: f32 = out_y as f32 + 0.5 - target_center.1;
            let source_x: f32 = cos * dx + sin * dy + source_center.0 - 0.5;
            let source_y: f32 = -sin * dx + cos * dy + source_center.1 - 0.5;
            let x0: i64 = source_x.floor() as i64;
            let y0: i64 = source_y.floor() as i64;
            let fx: f32 = source_x - x0 as f32;
            let fy: f32 = source_y - y0 as f32;
            let mut sum: [f32; 4] = [0.0; 4];
            for (x, y, weight) in [
                (x0, y0, (1.0 - fx) * (1.0 - fy)),
                (x0 + 1, y0, fx * (1.0 - fy)),
                (x0, y0 + 1, (1.0 - fx) * fy),
                (x0 + 1, y0 + 1, fx * fy),
            ] {
                let texel: [f32; 4] = fetch(x, y);
                for channel in 0..4 {
                    sum[channel] += texel[channel] * weight;
                }
            }
            pixels.extend_from_slice(&unpremultiply(sum));
        }
    }
    LinearImage { width, height, pixels }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(width: u32, height: u32) -> LinearImage {
        let pixels: Vec<f16> = (0..width * height)
            .flat_map(|index: u32| {
                [index as f32, (index % width) as f32, (index / width) as f32, 1.0].map(f16::from_f32)
            })
            .collect();
        LinearImage { width, height, pixels }
    }

    #[test]
    fn quarter_turns_and_flips_are_exact() {
        let image: LinearImage = numbered(5, 3);
        let clockwise: LinearImage = CanvasOp::RotateClockwise.apply(&image);
        assert_eq!((clockwise.width, clockwise.height), (3, 5));
        // The bottom-left pixel ends up top-left
        assert_eq!(clockwise.pixel(0, 0), image.pixel(0, 2));
        assert_eq!(CanvasOp::RotateCounterClockwise.apply(&clockwise), image);
        let half_turn: LinearImage = CanvasOp::Rotate180.apply(&image);
        assert_eq!(CanvasOp::Rotate180.apply(&half_turn), image);
        assert_eq!(CanvasOp::RotateClockwise.apply(&clockwise), half_turn);
        assert_eq!(CanvasOp::FlipHorizontal.apply(&CanvasOp::FlipHorizontal.apply(&image)), image);
        assert_eq!(CanvasOp::FlipVertical.apply(&image).pixel(1, 0), image.pixel(1, 2));
    }

    #[test]
    fn crop_and_canvas_size() {
        let image: LinearImage = numbered(6, 4);
        let crop: LinearImage = CanvasOp::Crop { x: 2, y: 1, width: 3, height: 2 }.apply(&image);
        assert_eq!(crop.pixel(0, 0), image.pixel(2, 1));
        assert_eq!(crop.pixel(2, 1), image.pixel(4, 2));
        let grown: LinearImage =
            CanvasOp::CanvasSize { width: 10, height: 6, anchor: Anchor::Center, fill: [1.0, 0.0, 0.0, 1.0] }
                .apply(&image);
        assert_eq!(grown.pixel(2, 1), image.pixel(0, 0));
        assert_eq!(grown.pixel(0, 0), [1.0, 0.0, 0.0, 1.0]);
        let corner: LinearImage =
            CanvasOp::CanvasSize { width: 4, height: 4, anchor: Anchor::BottomRight, fill: [0.0; 4] }.apply(&image);
        assert_eq!(corner.pixel(3, 3), image.pixel(5, 3));
    }

    #[test]
    fn resizing_keeps_constants_and_identity() {
        let flat: LinearImage = LinearImage {
            width: 7,
            height: 5,
            pixels: [0.25, 2.0, 0.5, 0.8]
                .iter()
                .cycle()
                .take(7 * 5 * 4)
                .map(|value: &f32| f16::from_f32(*value))
                .collect(),
        };
        for filter in Filter::ALL {
            for (width, height) in [(3, 2), (7, 5), (16, 11)] {
                let resized: LinearImage = CanvasOp::Resize { width, height, filter }.apply(&flat);
                for y in 0..height {
                    for x in 0..width {
                        let texel: [f32; 4] = resized.pixel(x, y);
                        assert!((texel[1] - 2.0).abs() < 2e-3 && (texel[3] - 0.8).abs() < 1e-3, "{filter:?} {texel:?}");
                    }
                }
            }
        }
        let image: LinearImage = numbered(6, 4);
        assert_eq!(CanvasOp::Resize { width: 6, height: 4, filter: Filter::Nearest }.apply(&image), image);
        assert_eq!(CanvasOp::Resize { width: 6, height: 4, filter: Filter::Bilinear }.apply(&image), image);
    }

    #[test]
    fn free_rotation_grows_the_canvas() {
        assert_eq!(CanvasOp::Rotate { degrees: 90.0, fill: [0.0; 4] }.new_size([10, 4]), [4, 10]);
        assert_eq!(CanvasOp::Rotate { degrees: 45.0, fill: [0.0; 4] }.new_size([10, 10]), [15, 15]);
        let image: LinearImage = numbered(8, 8);
        let rotated: LinearImage = CanvasOp::Rotate { degrees: 0.0, fill: [0.0; 4] }.apply(&image);
        assert_eq!(rotated, image, "0° is the identity");
        let tilted: LinearImage = CanvasOp::Rotate { degrees: 30.0, fill: [0.0; 4] }.apply(&image);
        assert_eq!(tilted.pixel(0, 0)[3], 0.0, "corners are filled");
        assert!((tilted.pixel(tilted.width / 2, tilted.height / 2)[3] - 1.0).abs() < 1e-3);
    }
}
