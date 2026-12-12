//! The image layers drawn under the text. Each is transparent wherever it draws
//! nothing, so the terminal background shows through.

use crate::atlas::{self, Atlas};
use crate::sample::{self, Fit, PER_X, PER_Y, Samples, luma};
use crate::text::{BAYER, Cells};
use image::RgbaImage;

struct Canvas<'a> {
    width: usize,
    height: usize,
    buf: &'a mut [u8],
}

impl Canvas<'_> {
    fn new(image: &mut RgbaImage) -> Canvas<'_> {
        let (width, height) = (image.width() as usize, image.height() as usize);
        Canvas {
            width,
            height,
            buf: image.as_mut(),
        }
    }

    #[inline]
    fn set(&mut self, x: usize, y: usize, rgb: [u8; 3], alpha: u8) {
        if x < self.width && y < self.height {
            let i = (y * self.width + x) * 4;
            self.buf[i..i + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
        }
    }
}

fn scale(c: [f32; 3], gain: f32, lift: f32) -> [u8; 3] {
    c.map(|v| (v * gain + lift).clamp(0.0, 255.0) as u8)
}

/// One round dot per lit sample (2x4 per cell), ordered dither, colour times `gain`.
pub fn braille(s: &Samples, image: &mut RgbaImage, cell: (u32, u32), gain: f32) {
    let mut canvas = Canvas::new(image);
    let (slot_w, slot_h) = (cell.0 as f32 / PER_X as f32, cell.1 as f32 / PER_Y as f32);
    let radius = 0.36 * slot_w.min(slot_h);
    let rows = canvas.height.div_ceil(cell.1 as usize) * PER_Y;
    for y in 0..rows.min(s.height) {
        for x in 0..s.width {
            let (c, cov) = s.at(x, y);
            if cov <= 0.0 || s.luma[y * s.width + x] <= BAYER[y % 4][x % 4] {
                continue;
            }
            let col = scale(c, gain, 0.0);
            let (mx, my) = ((x as f32 + 0.5) * slot_w, (y as f32 + 0.5) * slot_h);
            let x0 = (mx - radius - 1.0).max(0.0) as usize;
            let y0 = (my - radius - 1.0).max(0.0) as usize;
            let (x1, y1) = ((mx + radius + 1.0) as usize, (my + radius + 1.0) as usize);
            for py in y0..=y1 {
                for px in x0..=x1 {
                    let d = (px as f32 + 0.5 - mx).hypot(py as f32 + 0.5 - my);
                    let a = (radius - d + 0.5).clamp(0.0, 1.0) * cov;
                    if a > 0.0 {
                        canvas.set(px, py, col, (a * 255.0) as u8);
                    }
                }
            }
        }
    }
}

/// Half-size letters, 2x2 per cell, picked by brightness; colour `gain * c + lift`.
pub fn mini(s: &Samples, image: &mut RgbaImage, cell: (u32, u32), gain: f32, lift: f32) {
    let (gw, gh) = ((cell.0 / 2).max(1), (cell.1 / 2).max(1));
    let glyphs = atlas::glyphs(Atlas::Mini, gw, gh);
    let mut canvas = Canvas::new(image);
    // a small letter covers 1 x 2 samples
    let (across, down) = (
        s.width,
        canvas.height.div_ceil(gh as usize).min(s.height / 2),
    );
    for y in 0..down {
        for x in 0..across {
            let (c, cov) = s.mean(x, y * 2, 1, 2);
            if cov <= 0.0 {
                continue;
            }
            let level = luma(c) * cov;
            let index = ((level * atlas::MINI_CHARS as f32) as usize).min(atlas::MINI_CHARS - 1);
            if index == 0 {
                continue;
            }
            let col = scale(c, gain, lift);
            // glyphs start on whole pixels inside their terminal cell
            let ox = (x / 2) * cell.0 as usize + (x % 2) * gw as usize;
            let oy = (y / 2) * cell.1 as usize + (y % 2) * gh as usize;
            for (gx, gy, a) in glyphs[index].enumerate_pixels() {
                if a[0] > 0 {
                    canvas.set(
                        ox + gx as usize,
                        oy + gy as usize,
                        col,
                        (f32::from(a[0]) * cov) as u8,
                    );
                }
            }
        }
    }
}

/// One big dim letter per cell; colour `gain * c + 20`.
pub fn letters(cells: &Cells, image: &mut RgbaImage, cell: (u32, u32), gain: f32) {
    let glyphs = atlas::glyphs(Atlas::Letters, cell.0, cell.1);
    let n = Atlas::Letters.len();
    let mut canvas = Canvas::new(image);
    let rows = canvas.height.div_ceil(cell.1 as usize).min(cells.rows);
    for r in 0..rows {
        for c in 0..cells.cols {
            let (m, cov) = cells.mean(c, r);
            let index = ((cells.level(c, r) * n as f32) as usize).min(n - 1);
            if cov <= 0.0 || index == 0 {
                continue;
            }
            let col = scale(m, gain, 20.0);
            let (ox, oy) = (c * cell.0 as usize, r * cell.1 as usize);
            for (gx, gy, a) in glyphs[index].enumerate_pixels() {
                if a[0] > 0 {
                    canvas.set(
                        ox + gx as usize,
                        oy + gy as usize,
                        col,
                        (f32::from(a[0]) * cov) as u8,
                    );
                }
            }
        }
    }
}

/// The picture itself, fitted into the full cell area (`full` pixels) and cut to the canvas.
pub fn picture(source: &RgbaImage, image: &mut RgbaImage, full: (u32, u32)) {
    let fit = Fit::contain(source.dimensions(), (full.0 as f32, full.1 as f32));
    let scaled = sample::resize(source, fit.width.round() as u32, fit.height.round() as u32);
    let (ox, oy) = (fit.x.round() as usize, fit.y.round() as usize);
    let mut canvas = Canvas::new(image);
    for (x, y, p) in scaled.enumerate_pixels() {
        if p[3] > 0 {
            canvas.set(ox + x as usize, oy + y as usize, [p[0], p[1], p[2]], p[3]);
        }
    }
}
