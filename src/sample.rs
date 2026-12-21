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
    /// sRGB and coverage (0 outside the picture, the picture's own alpha
    /// inside), 0..255: 4 bytes a sample, where f32s took 16.
    pub(crate) px: Vec<[u8; 4]>,
    /// Luma times coverage, 0..1.
    pub(crate) luma: Vec<f32>,
}

pub fn luma(rgb: [f32; 3]) -> f32 {
    (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]) / 255.0
}

/// A sample's colour (0..255) and coverage (0..1) in 4 bytes.
#[inline]
fn pack(rgb: [f32; 3], alpha: f32) -> [u8; 4] {
    let q = |v: f32| v.clamp(0.0, 255.0).round() as u8;
    [q(rgb[0]), q(rgb[1]), q(rgb[2]), q(alpha * 255.0)]
}

/// BT.709 TV-range YUV to sRGB in 16.16 fixed point: five 256-entry tables,
/// so a pixel costs adds and shifts (the float version took 8 ms a frame).
pub(crate) struct YuvTables {
    y: [i32; 256],
    rv: [i32; 256],
    gu: [i32; 256],
    gv: [i32; 256],
    bu: [i32; 256],
}

impl YuvTables {
    pub(crate) fn new() -> YuvTables {
        let fix = |v: f32| (v * 65536.0).round() as i32;
        let luma = |i: usize| (i as f32 - 16.0) * (255.0 / 219.0);
        let chroma = |i: usize| (i as f32 - 128.0) * (255.0 / 224.0);
        YuvTables {
            y: std::array::from_fn(|i| fix(luma(i)) + 32768),
            rv: std::array::from_fn(|i| fix(1.5748 * chroma(i))),
            gu: std::array::from_fn(|i| fix(-0.1873 * chroma(i))),
            gv: std::array::from_fn(|i| fix(-0.4681 * chroma(i))),
            bu: std::array::from_fn(|i| fix(1.8556 * chroma(i))),
        }
    }

    /// The chroma terms of (u, v) for red, green and blue: shared by the two
    /// pixels of a 4:2:0 pair.
    #[inline]
    pub(crate) fn chroma(&self, u: u8, v: u8) -> [i32; 3] {
        let (u, v) = (usize::from(u), usize::from(v));
        [self.rv[v], self.gu[u] + self.gv[v], self.bu[u]]
    }

    #[cfg(test)]
    #[inline]
    fn rgb(&self, y: u8, u: u8, v: u8) -> [u8; 3] {
        let l = self.y[usize::from(y)];
        let c = |v: i32| (v >> 16).clamp(0, 255) as u8;
        [
            c(l + self.rv[usize::from(v)]),
            c(l + self.gu[usize::from(u)] + self.gv[usize::from(v)]),
            c(l + self.bu[usize::from(u)]),
        ]
    }
}

/// Resize with an area average when shrinking a lot (fast and alias-free), a
/// triangle filter otherwise.
pub fn resize(picture: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let (width, height) = (width.max(1), height.max(1));
    if (width, height) == picture.dimensions() {
        return picture.clone();
    }
    // the colour under a transparent pixel (black, mostly) is not part of the
    // picture: averaged in as it is, it draws a dark line around a logo
    if picture.pixels().any(|p| p[3] != 255) {
        let mut weighed = picture.clone();
        for p in weighed.pixels_mut() {
            let a = u32::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
        let mut small = scale(&weighed, width, height);
        for p in small.pixels_mut().filter(|p| p[3] > 0) {
            let a = u32::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
        return small;
    }
    scale(picture, width, height)
}

fn scale(picture: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    if picture.width() >= width * 2 && picture.height() >= height * 2 {
        imageops::thumbnail(picture, width, height)
    } else {
        imageops::resize(picture, width, height, FilterType::Triangle)
    }
}

impl Drop for Samples {
    fn drop(&mut self) {
        crate::pool::give(&crate::pool::PIXELS, std::mem::take(&mut self.px));
        crate::pool::give(&crate::pool::FLOATS, std::mem::take(&mut self.luma));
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
            px: Vec::with_capacity(width * height),
            luma: Vec::with_capacity(width * height),
        };
        for y in 0..height {
            for x in 0..width {
                let (rgb, alpha) = sample(x, y);
                let alpha = alpha.clamp(0.0, 1.0);
                samples.px.push(pack(rgb, alpha));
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
            px: crate::pool::take(&crate::pool::PIXELS, width * height),
            luma: crate::pool::take(&crate::pool::FLOATS, width * height),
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
            let px = &mut samples.px[at..at + across];
            let lum = &mut samples.luma[at..at + across];
            for (i, p) in src.chunks_exact(4).enumerate() {
                let c = [f32::from(p[0]), f32::from(p[1]), f32::from(p[2])];
                px[i] = [p[0], p[1], p[2], p[3]];
                lum[i] = luma(c) * f32::from(p[3]) * (1.0 / 255.0);
            }
        }
        samples
    }

    /// Like [`Samples::from_rgba`] for a planar YUV 4:2:0 picture (I420: the
    /// `width` x `height` luma plane, then the two chroma planes at half size,
    /// rounded up), BT.709 with TV range (16-235), as video decoders give it.
    /// A third of the bytes of RGBA to decode, pipe and keep.
    pub fn from_yuv420(planes: &[u8], width: u32, height: u32, cols: usize, rows: usize, left: usize, top: usize) -> Samples {
        let (gw, gh) = (cols * PER_X, rows * PER_Y);
        let mut samples = Samples {
            width: gw,
            height: gh,
            // every sample is written below (the picture or a blank margin)
            px: crate::pool::take_dirty(&crate::pool::PIXELS, gw * gh),
            luma: crate::pool::take_dirty(&crate::pool::FLOATS, gw * gh),
        };
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if planes.len() < w * h + 2 * cw * ch {
            samples.px.fill([0; 4]);
            samples.luma.fill(0.0);
            return samples;
        }
        let (y_plane, chroma) = planes.split_at(w * h);
        let (u_plane, v_plane) = chroma.split_at(cw * ch);
        let across = w.min(gw.saturating_sub(left));
        let down = h.min(gh.saturating_sub(top));
        let t = YuvTables::new();
        // blank (transparent) outside the picture
        let blank = |samples: &mut Samples, from: usize, to: usize| {
            samples.px[from..to].fill([0; 4]);
            samples.luma[from..to].fill(0.0);
        };
        blank(&mut samples, 0, top.min(gh) * gw);
        blank(&mut samples, (top + down).min(gh) * gw, gh * gw);
        for y in 0..down {
            let row = (top + y) * gw;
            blank(&mut samples, row, row + left.min(gw));
            blank(&mut samples, (row + left + across).min(row + gw), row + gw);
        }
        // In stages, so the arithmetic runs over plain rows the compiler
        // vectorizes: the chroma terms once per chroma row (two luma rows share
        // it), then per row the luma lookups, then clamp, pack and luma.
        let (mut cr, mut cg, mut cb, mut l) = (vec![0i32; across], vec![0i32; across], vec![0i32; across], vec![0i32; across]);
        // nothing of the picture in the grid (placed beyond its edge)
        let down = if across == 0 { 0 } else { down };
        for y in 0..down {
            if y % 2 == 0 {
                let us = &u_plane[(y / 2) * cw..];
                let vs = &v_plane[(y / 2) * cw..];
                for x in 0..across {
                    let c = t.chroma(us[x / 2], vs[x / 2]);
                    (cr[x], cg[x], cb[x]) = (c[0], c[1], c[2]);
                }
            }
            for (d, &s) in l.iter_mut().zip(&y_plane[y * w..y * w + across]) {
                *d = t.y[usize::from(s)];
            }
            let at = (top + y) * gw + left;
            let px = &mut samples.px[at..at + across];
            let lum = &mut samples.luma[at..at + across];
            let rows = px.iter_mut().zip(lum.iter_mut()).zip(&l).zip(&cr).zip(&cg).zip(&cb);
            for (((((p, lm), &l), &r), &g), &b) in rows {
                let clamp = |v: i32| (v >> 16).clamp(0, 255) as u32;
                let (r, g, b) = (clamp(l + r), clamp(l + g), clamp(l + b));
                *p = (r | g << 8 | b << 16 | 0xFF00_0000).to_le_bytes();
                // `luma` with integer weights: one multiply in float
                *lm = (2126 * r + 7152 * g + 722 * b) as f32 * (1.0 / (10_000.0 * 255.0));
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
            px: crate::pool::take(&crate::pool::PIXELS, width * height),
            luma: crate::pool::take(&crate::pool::FLOATS, width * height),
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
            samples.px[i] = [p[0], p[1], p[2], p[3]];
            samples.luma[i] = luma(rgb) * f32::from(p[3]) / 255.0;
        }
        samples
    }

    pub fn at(&self, x: usize, y: usize) -> ([f32; 3], f32) {
        let i = y * self.width + x;
        let p = self.px[i];
        ([f32::from(p[0]), f32::from(p[1]), f32::from(p[2])], f32::from(p[3]) * (1.0 / 255.0))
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
    fn transparent_pixels_do_not_darken_the_edge() {
        // a white disc on nothing (black, alpha 0), as most logos are stored
        for (from, to) in [(400, 40), (60, 40), (20, 40)] {
            let logo = RgbaImage::from_fn(from, from, |x, y| {
                let (r, m) = (from as f32 * 0.4, from as f32 / 2.0);
                let inside = (x as f32 - m).hypot(y as f32 - m) < r;
                image::Rgba(if inside { [255; 4] } else { [0; 4] })
            });
            let small = resize(&logo, to, to);
            let edge = small.pixels().filter(|p| p[3] > 0 && p[3] < 255).count();
            assert!(edge > 0);
            for p in small.pixels().filter(|p| p[3] > 0) {
                assert_eq!([p[0], p[1], p[2]], [255; 3], "{from} -> {to}: alpha {}", p[3]);
            }
        }
    }

    #[test]
    fn from_yuv420_converts_bt709_tv_range() {
        // 3x2 picture (odd width: chroma planes 2x1), at (1, 0) in a 4x4 grid
        let (w, h) = (3usize, 2usize);
        let mut planes = vec![235u8; w * h]; // white luma
        planes[0] = 16; // black at (0, 0)
        planes.extend([128u8, 128]); // U: neutral
        planes.extend([128u8, 240]); // V: neutral left, full red right
        let s = Samples::from_yuv420(&planes, 3, 2, 2, 1, 1, 0);
        assert_eq!(s.at(0, 0).1, 0.0);
        assert_eq!(s.at(1, 0), ([0.0, 0.0, 0.0], 1.0));
        let (white, a) = s.at(2, 1);
        assert_eq!((white, a), ([255.0; 3], 1.0));
        let (pink, _) = s.at(3, 0); // white luma with full V chroma
        // G = 255 - 0.4681 * 127.5 = 195.3; R and B clip at 255
        assert_eq!(pink, [255.0, 195.0, 255.0]);
        assert_eq!(s.at(1, 2).1, 0.0, "below the picture");
    }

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
        assert_eq!(s.px.iter().filter(|p| p[3] > 0).count(), 6 * 3);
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
        let covered = s.px.iter().filter(|p| p[3] > 0).count();
        assert_eq!(
            covered,
            40 * 40,
            "200 px / 5 px per sample = 40 samples across"
        );
        assert!((s.luma[20 * 80 + 40] - 1.0).abs() < 1e-3);
    }

    #[test]
    fn from_yuv420_in_pairs_matches_pixel_by_pixel() {
        let (w, h) = (7usize, 5usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut seed = 12345u32;
        let planes: Vec<u8> = (0..w * h + 2 * cw * ch)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        let t = YuvTables::new();
        let (yp, rest) = planes.split_at(w * h);
        let (up, vp) = rest.split_at(cw * ch);
        // at the corner, and inside a bigger grid with margins on all sides
        for (cols, rows, left, top) in [(4, 2, 0, 0), (6, 3, 3, 1)] {
            let s = Samples::from_yuv420(&planes, w as u32, h as u32, cols, rows, left, top);
            for y in 0..h {
                for x in 0..w {
                    let p = t.rgb(yp[y * w + x], up[(y / 2) * cw + x / 2], vp[(y / 2) * cw + x / 2]);
                    let i = (top + y) * s.width + left + x;
                    assert_eq!(s.px[i], [p[0], p[1], p[2], 255], "pixel {x},{y}");
                    let l = 2126 * u32::from(p[0]) + 7152 * u32::from(p[1]) + 722 * u32::from(p[2]);
                    assert_eq!(s.luma[i].to_bits(), (l as f32 * (1.0 / (10_000.0 * 255.0))).to_bits(), "luma {x},{y}");
                }
            }
        }
    }

    #[test]
    fn a_reused_buffer_leaves_nothing_of_the_last_frame() {
        // big enough for the buffer pool (1 MiB+)
        let (cols, rows) = (256, 128);
        let (gw, gh) = (cols * PER_X, rows * PER_Y);
        let frame = |w: usize, h: usize, value: u8| vec![value; w * h + 2 * w.div_ceil(2) * h.div_ceil(2)];
        // a bright frame over the whole grid, then given back to the pool
        drop(Samples::from_yuv420(&frame(gw, gh, 200), gw as u32, gh as u32, cols, rows, 0, 0));
        // a small letterboxed one may get that buffer
        let (w, h, left, top) = (101, 57, 30, 40);
        let s = Samples::from_yuv420(&frame(w, h, 128), w as u32, h as u32, cols, rows, left, top);
        for y in 0..gh {
            for x in 0..gw {
                let inside = (left..left + w).contains(&x) && (top..top + h).contains(&y);
                let i = y * gw + x;
                if inside {
                    assert_eq!(s.px[i][3], 255, "picture at {x},{y}");
                } else {
                    assert_eq!((s.px[i], s.luma[i]), ([0; 4], 0.0), "blank at {x},{y}");
                }
            }
        }
    }
}
