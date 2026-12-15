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
/// Each row of cells is its own band of pixels, so big layers are drawn on
/// several threads.
pub(crate) fn mini(s: &Samples, canvas: Canvas, cell: (u32, u32), gain: f32, lift: f32) {
    if atlas::mini_is_block((cell.0 / 2).max(1), (cell.1 / 2).max(1)) {
        return mini_blocks(s, canvas, cell, gain, lift);
    }
    // two letters across and two down fill the cell exactly: with an odd
    // size the second one takes the extra pixel (a 7 px cell: 3 + 4), else a
    // blank line stripes every cell
    let (gw, gh) = ((cell.0 / 2).max(1), (cell.1 / 2).max(1));
    let (gw2, gh2) = ((cell.0 - gw).max(1), (cell.1 - gh).max(1));
    // the four letter sizes: index (x % 2) + 2 * half
    let sets = [(gw, gh), (gw2, gh), (gw, gh2), (gw2, gh2)].map(|(w, h)| atlas::glyphs(Atlas::Mini, w, h));
    let (width, height) = (canvas.width, canvas.height);
    let band = width * cell.1 as usize * 4;
    if band == 0 {
        return;
    }
    // a small letter covers 1 x 2 samples; two letter rows per cell row
    let cell_rows = (s.height / 4).min(height.div_ceil(cell.1 as usize));
    // each letter's lit pixels: (x, y, alpha), so drawing skips the blanks
    let lit = sets.each_ref().map(|glyphs| {
        glyphs
            .iter()
            .map(|g| {
                let gw = g.width() as usize;
                let raw = g.as_raw();
                (0..raw.len()).filter(|&i| raw[i] > 0).map(|i| (i % gw, i / gw, f32::from(raw[i]))).collect()
            })
            .collect::<Vec<Vec<(usize, usize, f32)>>>()
    });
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
                let mix = |k: usize| (f32::from(p[k]) * a + f32::from(q[k]) * b) / weight;
                let col = scale([mix(0), mix(1), mix(2)], gain, lift);
                let cov = weight * (0.5 / 255.0);
                // glyphs start on whole pixels inside their terminal cell
                let ox = (x / 2) * cell.0 as usize + (x % 2) * gw as usize;
                let oy = half * gh as usize;
                let (cw, ch) = (canvas.width, canvas.height);
                let set = x % 2 + 2 * half;
                let glyph = &sets[set][index];
                if ox + glyph.width() as usize <= cw && oy + glyph.height() as usize <= ch {
                    for &(dx, dy, a) in &lit[set][index] {
                        let i = ((oy + dy) * cw + ox + dx) * 4;
                        canvas.buf[i..i + 4].copy_from_slice(&[col[0], col[1], col[2], (a * cov) as u8]);
                    }
                } else {
                    // a letter cut by the layer's edge
                    for &(dx, dy, a) in &lit[set][index] {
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
    std::thread::scope(|scope| {
        while !bands.is_empty() {
            let rest = bands.split_off(per.min(bands.len()));
            let mine = std::mem::replace(&mut bands, rest);
            let draw_row = &draw_row;
            scope.spawn(move || {
                for (r, buf) in mine {
                    draw_row(r, buf);
                }
            });
        }
    });
}

/// Threads worth using for a layer of `pixels`: one per ~250k pixels, at most 8.
/// The mini layer when its letters are too small to read: one block per
/// sample (2 x 4 per cell, odd pixels to the later blocks, so no gaps), the
/// colour as the letters', the alpha the ink of a letter of that brightness,
/// between letters smoothly (no 12-step banding). Drawn at full size: a
/// terminal scaling a small layer up blurs it.
fn mini_blocks(s: &Samples, canvas: Canvas, cell: (u32, u32), gain: f32, lift: f32) {
    let glyphs = atlas::glyphs(Atlas::Mini, 1, 1);
    // the letters' ink, stretched so the densest is opaque: as blocks the
    // densest letter covers only ~40 %, which left the picture dim and flat
    let ink: Vec<f32> = glyphs.iter().map(|g| f32::from(g.get_pixel(0, 0)[0])).collect();
    let densest = ink.iter().copied().fold(1.0, f32::max);
    let ink: Vec<f32> = ink.iter().map(|v| v * 255.0 / densest).collect();
    let top = (ink.len() - 1) as f32;
    // per frame a million samples: tables instead of float work for each.
    // alpha by brightness (0..=255), between letters smoothly
    let alpha_of: [u16; 256] = std::array::from_fn(|l| {
        let at = (l as f32 / 255.0 * ink.len() as f32 - 0.5).clamp(0.0, top);
        let k = at as usize;
        let f = at - k as f32;
        (ink[k] + (ink[(k + 1).min(ink.len() - 1)] - ink[k]) * f).round() as u16
    });
    // colour channel after gain and lift
    let tone: [u8; 256] = std::array::from_fn(|v| scale([v as f32; 3], gain, lift)[0]);
    let (cw, ch) = (cell.0 as usize, cell.1 as usize);
    let width = canvas.width;
    // pixel span of sample column x and of sample row y
    let col = |x: usize| {
        let (c, sub) = (x / PER_X, x % PER_X);
        (c * cw + sub * cw / PER_X, c * cw + (sub + 1) * cw / PER_X)
    };
    let row = |y: usize| {
        let (r, sub) = (y / PER_Y, y % PER_Y);
        (r * ch + sub * ch / PER_Y, r * ch + (sub + 1) * ch / PER_Y)
    };
    let cols: Vec<(usize, usize)> = (0..s.width).map(col).filter(|&(a, _)| a < width).map(|(a, b)| (a, b.min(width))).collect();
    let rows = (0..s.height).take_while(|&y| row(y).0 < canvas.height).count();
    let draw = |y: usize, line: &mut [u8]| {
        for (x, &(a, b)) in cols.iter().enumerate() {
            let i = y * s.width + x;
            let p = s.px[i];
            let level = (s.luma[i] * 255.0) as usize;
            let alpha = (u32::from(alpha_of[level.min(255)]) * u32::from(p[3]) + 127) / 255;
            if alpha == 0 {
                continue;
            }
            let px = [tone[usize::from(p[0])], tone[usize::from(p[1])], tone[usize::from(p[2])], alpha as u8];
            for out in line[a * 4..b * 4].chunks_exact_mut(4) {
                out.copy_from_slice(&px);
            }
        }
    };
    // one band of pixel rows per sample row: draw its first pixel row, copy
    // that down the rest
    let mut bands: Vec<(usize, &mut [u8])> = Vec::with_capacity(rows);
    let mut rest = &mut canvas.buf[..];
    let mut at = 0;
    for y in 0..rows {
        let (a, b) = row(y);
        let b = b.min(canvas.height);
        let (_, tail) = std::mem::take(&mut rest).split_at_mut((a - at) * width * 4);
        let (band, tail) = tail.split_at_mut((b - a) * width * 4);
        rest = tail;
        at = b;
        bands.push((y, band));
    }
    let fill = |y: usize, band: &mut [u8]| {
        let line = width * 4;
        if band.len() < line {
            return;
        }
        let (first, below) = band.split_at_mut(line);
        draw(y, first);
        for next in below.chunks_exact_mut(line) {
            next.copy_from_slice(first);
        }
    };
    let threads = workers(width * canvas.height);
    if threads <= 1 {
        for (y, band) in bands {
            fill(y, band);
        }
        return;
    }
    let per = bands.len().div_ceil(threads);
    std::thread::scope(|scope| {
        while !bands.is_empty() {
            let rest = bands.split_off(per.min(bands.len()));
            let group = std::mem::replace(&mut bands, rest);
            let fill = &fill;
            scope.spawn(move || {
                for (y, band) in group {
                    fill(y, band);
                }
            });
        }
    });
}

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
