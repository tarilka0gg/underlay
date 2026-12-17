//! The image layers drawn under the text. Each is transparent wherever it draws
//! nothing, so the terminal background shows through.

use crate::atlas::{self, Atlas};
use crate::sample::{self, Fit, PER_X, PER_Y, Samples};
use crate::text::{BAYER, Cells};
use image::RgbaImage;

/// RGBA pixels to draw a layer into: an image's own, or memory shared with
/// the terminal.
pub(crate) struct Canvas<'a> {
    width: usize,
    height: usize,
    buf: &'a mut [u8],
}

impl Canvas<'_> {
    /// `buf` holds `width` x `height` RGBA pixels, zeroed (transparent).
    pub(crate) fn new(buf: &mut [u8], width: u32, height: u32) -> Canvas<'_> {
        let (width, height) = (width as usize, height as usize);
        assert!(buf.len() >= width * height * 4, "layer buffer too small");
        Canvas { width, height, buf }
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
pub(crate) fn braille(s: &Samples, mut canvas: Canvas, cell: (u32, u32), gain: f32) {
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
/// An odd cell's spare column goes to the right letter and its spare row to
/// the lower one, so the letters cover the whole cell at every cell size.
/// Each row of cells is its own band of pixels, so big layers are drawn on
/// several threads.
pub(crate) fn mini(s: &Samples, canvas: Canvas, cell: (u32, u32), gain: f32, lift: f32) {
    let (gw, gh) = ((cell.0 / 2).max(1), (cell.1 / 2).max(1));
    // [lower][right]: the left/upper letter is the half cell rounded down,
    // the other one takes what is left
    let sizes = |lower: usize, right: usize| {
        let w = if right == 1 { (cell.0 - gw).max(1) } else { gw };
        let h = if lower == 1 { (cell.1 - gh).max(1) } else { gh };
        (w, h)
    };
    let sets: [[atlas::Glyphs; 2]; 2] = [0, 1].map(|lower| [0, 1].map(|right| {
        let (w, h) = sizes(lower, right);
        atlas::glyphs(Atlas::Mini, w, h)
    }));
    let (width, height) = (canvas.width, canvas.height);
    let band = width * cell.1 as usize * 4;
    if band == 0 {
        return;
    }
    // a small letter covers 1 x 2 samples; two letter rows per cell row
    let cell_rows = (s.height / 4).min(height.div_ceil(cell.1 as usize));
    // each letter's lit pixels: (x, y, alpha), so drawing skips the blanks
    type Lit = Vec<Vec<(usize, usize, f32)>>;
    let lit: [[Lit; 2]; 2] = sets.each_ref().map(|row| {
        row.each_ref().map(|glyphs| {
            glyphs
                .iter()
                .map(|g| {
                    let gw = g.width() as usize;
                    let raw = g.as_raw();
                    (0..raw.len()).filter(|&i| raw[i] > 0).map(|i| (i % gw, i / gw, f32::from(raw[i]))).collect::<Vec<_>>()
                })
                .collect()
        })
    });
    // the same as byte offsets in the layer, for letters wholly inside it
    // (byte offset from the letter's corner, alpha), and how many bytes from
    // the corner the letter spans: one bounds check per letter
    type LitAt = Vec<(Vec<(usize, u8)>, usize)>;
    let lit_at: [[LitAt; 2]; 2] = lit.each_ref().map(|row| {
        row.each_ref().map(|set| {
            set.iter()
                .map(|l| {
                    let at: Vec<(usize, u8)> = l.iter().map(|&(dx, dy, a)| ((dy * width + dx) * 4, a as u8)).collect();
                    let span = at.iter().map(|&(o, _)| o + 4).max().unwrap_or(0);
                    (at, span)
                })
                .collect()
        })
    });
    // gain * c + lift for the mean of two opaque samples, by their sum
    let by_sum: [u8; 511] = std::array::from_fn(|sum| ((sum as f32 * 0.5) * gain + lift).clamp(0.0, 255.0) as u8);
    let draw_row = |r: usize, buf: &mut [u8]| {
        let canvas = Canvas { width, height: buf.len() / (width * 4), buf };
        for half in 0..2 {
            let y = r * 2 + half;
            // the letter's two samples, one under the other
            let (top, bottom) = (y * 2 * s.width, (y * 2 + 1) * s.width);
            if bottom + s.width > s.px.len() {
                break;
            }
            for x in 0..s.width {
                // luma(mean colour) x coverage is the mean of the samples'
                // luma x alpha: decide on the letter before any colour work
                let level = (s.luma[top + x] + s.luma[bottom + x]) * 0.5;
                let index = ((level * atlas::MINI_CHARS as f32) as usize).min(atlas::MINI_CHARS - 1);
                if index == 0 {
                    continue;
                }
                let (p, q) = (s.px[top + x], s.px[bottom + x]);
                let (a, b) = (f32::from(p[3]), f32::from(q[3]));
                let weight = a + b;
                if weight <= 0.0 {
                    continue;
                }
                // equal alphas (opaque video): (p a + q a) / 2a is exactly
                // (p + q) / 2 in f32, all terms being small integers
                let col = if p[3] == q[3] {
                    let sum = |k: usize| by_sum[usize::from(p[k]) + usize::from(q[k])];
                    [sum(0), sum(1), sum(2)]
                } else {
                    let mix = |k: usize| (f32::from(p[k]) * a + f32::from(q[k]) * b) / weight;
                    scale([mix(0), mix(1), mix(2)], gain, lift)
                };
                let cov = weight * (0.5 / 255.0);
                let opaque = p[3] == 255 && q[3] == 255;
                // glyphs start on whole pixels inside their terminal cell
                let ox = (x / 2) * cell.0 as usize + (x % 2) * gw as usize;
                let oy = half * gh as usize;
                let (cw, ch) = (canvas.width, canvas.height);
                let right = x % 2;
                let glyph = &sets[half][right][index];
                if ox + glyph.width() as usize <= cw && oy + glyph.height() as usize <= ch {
                    let base = (oy * cw + ox) * 4;
                    let (at, span) = &lit_at[half][right][index];
                    let dst = &mut canvas.buf[base..base + span];
                    if opaque {
                        for &(o, a) in at {
                            dst[o..o + 4].copy_from_slice(&[col[0], col[1], col[2], a]);
                        }
                    } else {
                        for &(o, a) in at {
                            dst[o..o + 4].copy_from_slice(&[col[0], col[1], col[2], (f32::from(a) * cov) as u8]);
                        }
                    }
                } else {
                    // a letter cut by the layer's edge
                    for &(dx, dy, a) in &lit[half][right][index] {
                        let (px, py) = (ox + dx, oy + dy);
                        if px < cw && py < ch {
                            let i = (py * cw + px) * 4;
                            canvas.buf[i..i + 4].copy_from_slice(&[col[0], col[1], col[2], (a * cov) as u8]);
                        }
                    }
                }
            }
        }
    };
    let bands: Vec<&mut [u8]> = canvas.buf[..width * height * 4].chunks_mut(band).take(cell_rows).collect();
    let threads = workers(width * cell.1 as usize * bands.len());
    if threads <= 1 {
        for (r, buf) in bands.into_iter().enumerate() {
            draw_row(r, buf);
        }
        return;
    }
    let per = bands.len().div_ceil(threads);
    let mut bands = bands.into_iter().enumerate().collect::<Vec<_>>();
    let draw_row = &draw_row;
    let mut jobs: Vec<Box<dyn FnOnce() + Send + '_>> = Vec::new();
    while !bands.is_empty() {
        let rest = bands.split_off(per.min(bands.len()));
        let mine = std::mem::replace(&mut bands, rest);
        jobs.push(Box::new(move || {
            for (r, buf) in mine {
                draw_row(r, buf);
            }
        }));
    }
    crate::workers::run(jobs);
}

/// Threads worth using for a layer of `pixels`: one per ~250k pixels, at most 8.
fn workers(pixels: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (pixels / 250_000).clamp(1, cores.min(16))
}

/// One big dim letter per cell; colour `gain * c + 20`.
pub(crate) fn letters(cells: &Cells, mut canvas: Canvas, cell: (u32, u32), gain: f32) {
    let glyphs = atlas::glyphs(Atlas::Letters, cell.0, cell.1);
    let n = Atlas::Letters.len();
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
pub(crate) fn picture(source: &RgbaImage, mut canvas: Canvas, full: (u32, u32)) {
    let fit = Fit::contain(source.dimensions(), (full.0 as f32, full.1 as f32));
    let scaled = sample::resize(source, fit.width.round() as u32, fit.height.round() as u32);
    let (ox, oy) = (fit.x.round() as usize, fit.y.round() as usize);
    for (x, y, p) in scaled.enumerate_pixels() {
        if p[3] > 0 {
            canvas.set(ox + x as usize, oy + y as usize, [p[0], p[1], p[2]], p[3]);
        }
    }
}
