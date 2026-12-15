//! The picture fitted into the cell grid and sampled at 2x4 points per cell (the
//! Braille resolution). Every style reads its colours from here.

use image::RgbaImage;
use image::imageops::{self, FilterType};

pub const PER_X: usize = 2;
pub const PER_Y: usize = 4;

/// Where the picture lands inside the cell area, in pixels of that area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Fit {
    /// Largest rectangle with the picture's aspect inside `area`, centred.
    pub fn contain(picture: (u32, u32), area: (f32, f32)) -> Fit {
        let (pw, ph) = (picture.0.max(1) as f32, picture.1.max(1) as f32);
        let scale = (area.0 / pw).min(area.1 / ph);
        let (width, height) = (pw * scale, ph * scale);
        Fit {
            x: (area.0 - width) / 2.0,
            y: (area.1 - height) / 2.0,
            width,
            height,
        }
    }
}

/// The picture at 2x4 points per cell (the Braille resolution). Build one from a
/// picture with [`crate::render`], or from your own sampler with
/// [`Samples::from_fn`] and draw it with [`crate::render_samples`].
pub struct Samples {
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// sRGB, 0..255.
    pub(crate) rgb: Vec<[f32; 3]>,
    /// Coverage: 0 outside the picture, the picture's own alpha inside.
    pub(crate) alpha: Vec<f32>,
    /// Luma times coverage, 0..1.
    pub(crate) luma: Vec<f32>,
}

pub fn luma(rgb: [f32; 3]) -> f32 {
    (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]) / 255.0
}

/// Resize with an area average when shrinking a lot (fast and alias-free), a
/// triangle filter otherwise.
pub fn resize(picture: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let (width, height) = (width.max(1), height.max(1));
    if (width, height) == picture.dimensions() {
        return picture.clone();
    }
    if picture.width() >= width * 2 && picture.height() >= height * 2 {
        imageops::thumbnail(picture, width, height)
    } else {
        imageops::resize(picture, width, height, FilterType::Triangle)
    }
}

impl Samples {
    /// Sample points per cell, across and down.
    pub const PER_CELL: (usize, usize) = (PER_X, PER_Y);

    /// Samples for a `cols` x `rows` grid from `sample(x, y)`, called for every
    /// point (`x < cols * 2`, `y < rows * 4`, row by row). It returns the sRGB
    /// colour (0..255) and coverage (0..1; 0 leaves the point empty). Use this
    /// when you place the picture yourself, for example a rotating cover.
    pub fn from_fn(
        cols: usize,
        rows: usize,
        mut sample: impl FnMut(usize, usize) -> ([f32; 3], f32),
    ) -> Samples {
        let (width, height) = (cols * PER_X, rows * PER_Y);
        let mut samples = Samples {
            width,
            height,
            rgb: Vec::with_capacity(width * height),
            alpha: Vec::with_capacity(width * height),
            luma: Vec::with_capacity(width * height),
        };
        for y in 0..height {
            for x in 0..width {
                let (rgb, alpha) = sample(x, y);
                let alpha = alpha.clamp(0.0, 1.0);
                samples.rgb.push(rgb);
                samples.alpha.push(alpha);
                samples.luma.push(luma(rgb) * alpha);
            }
        }
        samples
    }

    /// Samples for a `cols` x `rows` grid with `picture` placed as it is, one
    /// pixel per sample, its top-left corner at sample (`left`, `top`); the
    /// rest stays empty. For video decoded straight at the grid's size: no
    /// resizing, much faster than [`Samples::from_fn`] for big grids.
    pub fn from_rgba(picture: &RgbaImage, cols: usize, rows: usize, left: usize, top: usize) -> Samples {
        let (width, height) = (cols * PER_X, rows * PER_Y);
        let mut samples = Samples {
            width,
            height,
            rgb: vec![[0.0; 3]; width * height],
            alpha: vec![0.0; width * height],
            luma: vec![0.0; width * height],
        };
        let pw = picture.width() as usize;
        let across = pw.min(width.saturating_sub(left));
        let down = (picture.height() as usize).min(height.saturating_sub(top));
        if across == 0 {
            return samples;
        }
        let raw = picture.as_raw();
        for y in 0..down {
            let src = &raw[y * pw * 4..(y * pw + across) * 4];
            let at = (top + y) * width + left;
            let rgb = &mut samples.rgb[at..at + across];
            let alpha = &mut samples.alpha[at..at + across];
            let lum = &mut samples.luma[at..at + across];
            for (i, p) in src.chunks_exact(4).enumerate() {
                let c = [f32::from(p[0]), f32::from(p[1]), f32::from(p[2])];
                let a = f32::from(p[3]) * (1.0 / 255.0);
                rgb[i] = c;
                alpha[i] = a;
                lum[i] = luma(c) * a;
            }
        }
        samples
    }

    /// Cells across.
    pub fn cols(&self) -> usize {
        self.width / PER_X
    }

    /// Cells down.
    pub fn rows(&self) -> usize {
        self.height / PER_Y
    }

    /// The samples as a `cols * 2` x `rows * 4` picture.
    pub fn to_image(&self) -> RgbaImage {
        RgbaImage::from_fn(self.width as u32, self.height as u32, |x, y| {
            let (c, a) = self.at(x as usize, y as usize);
            image::Rgba([c[0] as u8, c[1] as u8, c[2] as u8, (a * 255.0) as u8])
        })
    }

    /// Samples for a `cols` x `rows` grid of `cell`-pixel cells.
    pub fn new(picture: &RgbaImage, cols: usize, rows: usize, cell: (u16, u16)) -> Samples {
        let (width, height) = (cols * PER_X, rows * PER_Y);
        let mut samples = Samples {
            width,
            height,
            rgb: vec![[0.0; 3]; width * height],
            alpha: vec![0.0; width * height],
            luma: vec![0.0; width * height],
        };
        if width == 0 || height == 0 {
            return samples;
        }
        // One sample covers half a cell across and a quarter down.
        let (sx, sy) = (
            f32::from(cell.0) / PER_X as f32,
            f32::from(cell.1) / PER_Y as f32,
        );
        let area = (
            cols as f32 * f32::from(cell.0),
            rows as f32 * f32::from(cell.1),
        );
        let fit = Fit::contain(picture.dimensions(), area);
        let fw = ((fit.width / sx).round() as usize).clamp(1, width);
        let fh = ((fit.height / sy).round() as usize).clamp(1, height);
        let (ox, oy) = ((width - fw) / 2, (height - fh) / 2);
        let small = resize(picture, fw as u32, fh as u32);
        for (x, y, p) in small.enumerate_pixels() {
            let i = (oy + y as usize) * width + ox + x as usize;
            let rgb = [f32::from(p[0]), f32::from(p[1]), f32::from(p[2])];
            let a = f32::from(p[3]) / 255.0;
            samples.rgb[i] = rgb;
            samples.alpha[i] = a;
            samples.luma[i] = luma(rgb) * a;
        }
        samples
    }

    pub fn at(&self, x: usize, y: usize) -> ([f32; 3], f32) {
        let i = y * self.width + x;
        (self.rgb[i], self.alpha[i])
    }

    /// Alpha-weighted mean colour and mean coverage of a block of samples.
    pub fn mean(&self, x0: usize, y0: usize, w: usize, h: usize) -> ([f32; 3], f32) {
        let (mut sum, mut weight) = ([0.0f32; 3], 0.0f32);
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let (c, a) = self.at(x, y);
                for k in 0..3 {
                    sum[k] += c[k] * a;
                }
                weight += a;
            }
        }
        if weight <= 0.0 {
            return ([0.0; 3], 0.0);
        }
        (sum.map(|v| v / weight), weight / (w * h) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_rgba_places_the_picture_as_it_is() {
        let picture = RgbaImage::from_pixel(6, 4, image::Rgba([255, 0, 0, 255]));
        // 5x2 cells: a 10x8 grid, the 6x4 picture at (2, 5): its last row is cut
        let s = Samples::from_rgba(&picture, 5, 2, 2, 5);
        assert_eq!((s.width, s.height), (10, 8));
        assert_eq!(s.at(2, 4).1, 0.0);
        assert_eq!(s.at(1, 5).1, 0.0);
        assert_eq!(s.at(2, 5), ([255.0, 0.0, 0.0], 1.0));
        assert_eq!(s.at(7, 7), ([255.0, 0.0, 0.0], 1.0));
        assert_eq!(s.at(8, 7).1, 0.0);
        assert_eq!(s.alpha.iter().filter(|a| **a > 0.0).count(), 6 * 3);
    }

    #[test]
    fn a_square_picture_is_centred_with_transparent_margins() {
        let picture = RgbaImage::from_pixel(50, 50, image::Rgba([255, 255, 255, 255]));
        // 40x10 cells of 10x20 px: area 400x200, the square fits 200x200 in the middle.
        let s = Samples::new(&picture, 40, 10, (10, 20));
        assert_eq!((s.width, s.height), (80, 40));
        assert_eq!(s.at(0, 20).1, 0.0);
        assert_eq!(s.at(79, 20).1, 0.0);
        assert_eq!(s.at(40, 20).1, 1.0);
        let covered = s.alpha.iter().filter(|a| **a > 0.0).count();
        assert_eq!(
            covered,
            40 * 40,
            "200 px / 5 px per sample = 40 samples across"
        );
        assert!((s.luma[20 * 80 + 40] - 1.0).abs() < 1e-3);
    }
}
