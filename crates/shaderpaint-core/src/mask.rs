//! Masks (the selection, layer masks): one u16 per pixel (R16_UNORM on the GPU), 0 = out, 65535 = in.
//! Shapes rasterise with 4×4 supersampling (anti-aliased edges); feather is a Gaussian blur of the shape.

use half::f16;

use crate::image_io::LinearImage;

pub const FULL: u16 = u16::MAX;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MaskImage {
    pub width: u32,
    pub height: u32,
    pub values: Vec<u16>,
}

impl MaskImage {
    pub fn filled(width: u32, height: u32, value: u16) -> MaskImage {
        MaskImage { width, height, values: vec![value; (width * height) as usize] }
    }

    pub fn get(&self, x: u32, y: u32) -> u16 {
        self.values[(y * self.width + x) as usize]
    }

    /// 0..1.
    pub fn coverage(&self, x: u32, y: u32) -> f32 {
        self.get(x, y) as f32 / FULL as f32
    }

    pub fn is_empty(&self) -> bool {
        self.values.iter().all(|value: &u16| *value == 0)
    }

    pub fn inverted(&self) -> MaskImage {
        MaskImage {
            width: self.width,
            height: self.height,
            values: self.values.iter().map(|value| FULL - value).collect(),
        }
    }

    /// The smallest rectangle (x, y, width, height) holding every value at least `threshold`, if any.
    pub fn bounds(&self, threshold: u16) -> Option<[u32; 4]> {
        let mut min: [u32; 2] = [u32::MAX, u32::MAX];
        let mut max: [u32; 2] = [0, 0];
        for y in 0..self.height {
            for x in 0..self.width {
                if self.get(x, y) >= threshold.max(1) {
                    min = [min[0].min(x), min[1].min(y)];
                    max = [max[0].max(x), max[1].max(y)];
                }
            }
        }
        (min[0] != u32::MAX).then(|| [min[0], min[1], max[0] - min[0] + 1, max[1] - min[1] + 1])
    }

    pub fn read_region(&self, x: u32, y: u32, width: u32, height: u32) -> Vec<u16> {
        let mut values: Vec<u16> = Vec::with_capacity((width * height) as usize);
        for row in y..y + height {
            let start: usize = (row * self.width + x) as usize;
            values.extend_from_slice(&self.values[start..start + width as usize]);
        }
        values
    }

    pub fn write_region(&mut self, x: u32, y: u32, width: u32, height: u32, values: &[u16]) {
        for row in 0..height {
            let destination: usize = ((y + row) * self.width + x) as usize;
            let source: usize = (row * width) as usize;
            self.values[destination..destination + width as usize]
                .copy_from_slice(&values[source..source + width as usize]);
        }
    }

    /// As an image (value in RGB, alpha 1) for the canvas operations; ~11-bit precision on the way back.
    pub fn to_image(&self) -> LinearImage {
        let pixels: Vec<f16> = self
            .values
            .iter()
            .flat_map(|value: &u16| {
                let coverage: f16 = f16::from_f32(*value as f32 / FULL as f32);
                [coverage, coverage, coverage, f16::ONE]
            })
            .collect();
        LinearImage { width: self.width, height: self.height, pixels }
    }

    /// Back from `to_image` (operations that fill with transparent black give 0 = masked out).
    pub fn from_image(image: &LinearImage) -> MaskImage {
        let values: Vec<u16> = image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|texel: &[f16; 4]| (texel[0].to_f32().clamp(0.0, 1.0) * FULL as f32).round() as u16)
            .collect();
        MaskImage { width: image.width, height: image.height, values }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Shape {
    /// x, y, width, height in image pixels (fractions allowed).
    Rectangle([f32; 4]),
    /// Bounding box like `Rectangle`.
    Ellipse([f32; 4]),
    /// Closed polygon (lasso), image pixel coordinates; even-odd fill.
    Polygon(Vec<[f32; 2]>),
}

impl Shape {
    fn contains(&self, x: f32, y: f32) -> bool {
        match self {
            Shape::Rectangle([left, top, width, height]) => {
                x >= *left && x < left + width && y >= *top && y < top + height
            }
            Shape::Ellipse([left, top, width, height]) => {
                if *width <= 0.0 || *height <= 0.0 {
                    return false;
                }
                let dx: f32 = (x - (left + width * 0.5)) / (width * 0.5);
                let dy: f32 = (y - (top + height * 0.5)) / (height * 0.5);
                dx * dx + dy * dy <= 1.0
            }
            Shape::Polygon(points) => {
                let mut inside: bool = false;
                let count: usize = points.len();
                if count < 3 {
                    return false;
                }
                let mut previous: [f32; 2] = points[count - 1];
                for point in points {
                    if (point[1] > y) != (previous[1] > y)
                        && x < (previous[0] - point[0]) * (y - point[1]) / (previous[1] - point[1]) + point[0]
                    {
                        inside = !inside;
                    }
                    previous = *point;
                }
                inside
            }
        }
    }

    /// The pixel rectangle the shape can touch (x0, y0, x1, y1 exclusive), clamped to the canvas.
    fn pixel_bounds(&self, width: u32, height: u32) -> [u32; 4] {
        let (min, max): ([f32; 2], [f32; 2]) = match self {
            Shape::Rectangle([x, y, w, h]) | Shape::Ellipse([x, y, w, h]) => ([*x, *y], [x + w, y + h]),
            Shape::Polygon(points) => points.iter().fold(([f32::MAX; 2], [f32::MIN; 2]), |(min, max), point| {
                ([min[0].min(point[0]), min[1].min(point[1])], [max[0].max(point[0]), max[1].max(point[1])])
            }),
        };
        let clamp = |value: f32, limit: u32| -> u32 { value.clamp(0.0, limit as f32) as u32 };
        [
            clamp(min[0].floor(), width),
            clamp(min[1].floor(), height),
            clamp(max[0].ceil(), width),
            clamp(max[1].ceil(), height),
        ]
    }
}

pub const SAMPLES: u32 = 4;

/// The shape's coverage of each pixel (4×4 samples per pixel).
pub fn rasterize(shape: &Shape, width: u32, height: u32) -> MaskImage {
    let mut mask: MaskImage = MaskImage::filled(width, height, 0);
    let [x0, y0, x1, y1] = shape.pixel_bounds(width, height);
    for y in y0..y1 {
        for x in x0..x1 {
            let mut covered: u32 = 0;
            for sample_y in 0..SAMPLES {
                for sample_x in 0..SAMPLES {
                    let px: f32 = x as f32 + (sample_x as f32 + 0.5) / SAMPLES as f32;
                    let py: f32 = y as f32 + (sample_y as f32 + 0.5) / SAMPLES as f32;
                    covered += shape.contains(px, py) as u32;
                }
            }
            mask.values[(y * width + x) as usize] =
                ((covered as f32 / (SAMPLES * SAMPLES) as f32) * FULL as f32).round() as u16;
        }
    }
    mask
}

/// Separable Gaussian blur (sigma = radius / 2, kernel to ±radius, edges clamped).
pub fn feather(mask: &MaskImage, radius: f32) -> MaskImage {
    if radius < 0.5 {
        return mask.clone();
    }
    let sigma: f32 = radius * 0.5;
    let reach: i64 = radius.ceil() as i64;
    let weights: Vec<f32> =
        (-reach..=reach).map(|offset| (-(offset * offset) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let total: f32 = weights.iter().sum();
    let (width, height): (i64, i64) = (mask.width as i64, mask.height as i64);
    let source: Vec<f32> = mask.values.iter().map(|value: &u16| *value as f32).collect();
    let mut horizontal: Vec<f32> = vec![0.0; source.len()];
    for y in 0..height {
        for x in 0..width {
            let mut sum: f32 = 0.0;
            for (index, weight) in weights.iter().enumerate() {
                let sample_x: i64 = (x + index as i64 - reach).clamp(0, width - 1);
                sum += source[(y * width + sample_x) as usize] * weight;
            }
            horizontal[(y * width + x) as usize] = sum / total;
        }
    }
    let mut values: Vec<u16> = vec![0; source.len()];
    for y in 0..height {
        for x in 0..width {
            let mut sum: f32 = 0.0;
            for (index, weight) in weights.iter().enumerate() {
                let sample_y: i64 = (y + index as i64 - reach).clamp(0, height - 1);
                sum += horizontal[(sample_y * width + x) as usize] * weight;
            }
            values[(y * width + x) as usize] = (sum / total).round().clamp(0.0, FULL as f32) as u16;
        }
    }
    MaskImage { width: mask.width, height: mask.height, values }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SelectionMode {
    Replace,
    /// Shift.
    Add,
    /// Alt.
    Subtract,
    /// Shift+Alt.
    Intersect,
}

impl SelectionMode {
    pub fn from_modifiers(shift: bool, alt: bool) -> SelectionMode {
        match (shift, alt) {
            (true, true) => SelectionMode::Intersect,
            (true, false) => SelectionMode::Add,
            (false, true) => SelectionMode::Subtract,
            (false, false) => SelectionMode::Replace,
        }
    }
}

/// Combines a new shape's mask with the current selection.
pub fn combine(current: &MaskImage, shape: &MaskImage, mode: SelectionMode) -> MaskImage {
    let values: Vec<u16> = current
        .values
        .iter()
        .zip(&shape.values)
        .map(|(old, new): (&u16, &u16)| match mode {
            SelectionMode::Replace => *new,
            SelectionMode::Add => (*old).max(*new),
            SelectionMode::Subtract => ((*old as u32 * (FULL - new) as u32 + FULL as u32 / 2) / FULL as u32) as u16,
            SelectionMode::Intersect => (*old).min(*new),
        })
        .collect();
    MaskImage { width: current.width, height: current.height, values }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_on_pixel_edges_are_hard_and_fractions_are_partial() {
        let mask: MaskImage = rasterize(&Shape::Rectangle([2.0, 1.0, 3.0, 2.0]), 8, 5);
        assert_eq!(mask.get(2, 1), FULL);
        assert_eq!(mask.get(4, 2), FULL);
        assert_eq!(mask.get(5, 2), 0);
        assert_eq!(mask.get(1, 1), 0);
        let half: MaskImage = rasterize(&Shape::Rectangle([2.5, 0.0, 3.0, 5.0]), 8, 5);
        assert_eq!(half.get(2, 0), FULL / 2 + 1, "half a pixel covered");
        assert_eq!(mask.bounds(1), Some([2, 1, 3, 2]));
    }

    #[test]
    fn modes_combine_as_expected() {
        let left: MaskImage = rasterize(&Shape::Rectangle([0.0, 0.0, 4.0, 2.0]), 6, 2);
        let right: MaskImage = rasterize(&Shape::Rectangle([2.0, 0.0, 4.0, 2.0]), 6, 2);
        let row = |mask: &MaskImage| -> Vec<bool> { (0..6).map(|x| mask.get(x, 0) == FULL).collect() };
        assert_eq!(row(&combine(&left, &right, SelectionMode::Add)), [true; 6]);
        assert_eq!(row(&combine(&left, &right, SelectionMode::Subtract)), [true, true, false, false, false, false]);
        assert_eq!(row(&combine(&left, &right, SelectionMode::Intersect)), [false, false, true, true, false, false]);
        assert_eq!(combine(&left, &right, SelectionMode::Replace), right);
    }

    #[test]
    fn mask_images_round_trip_through_canvas_images() {
        let mask: MaskImage = rasterize(&Shape::Ellipse([1.0, 1.0, 6.0, 4.0]), 8, 6);
        let back: MaskImage = MaskImage::from_image(&mask.to_image());
        for (a, b) in mask.values.iter().zip(&back.values) {
            assert!((*a as i32 - *b as i32).abs() <= 32, "{a} vs {b}");
        }
    }
}
