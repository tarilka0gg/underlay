//! The image layers drawn under the text. Each is transparent wherever it draws
//! nothing, so the terminal background shows through.

use crate::atlas::{self, Atlas};
use crate::sample::{self, Fit, PER_X, PER_Y, Samples};
use crate::text::{BAYER, Cells};
use image::RgbaImage;

/// Colour of the plain mini style, `gain * c + lift`. The lift is grey added
/// to every channel and the gain pushes bright colours past full: both wash
/// a picture out (at 1.4 / 30 three quarters of a bright frame's pixels had
/// a channel at full). These keep the letters bright with most of the
/// picture's own saturation. The gain must be one the one-pass video path
/// can do in whole numbers (`Fused::new`): a multiple of 1/32768.
pub(crate) const MINI_COLOUR: (f32, f32) = (1.25, 12.0);

/// The mini letters for one quarter of a cell of `cell_w` pixels across. In
/// a cell two pixels wide a letter is one pixel wide: no shape is left of
/// it, only a short column of lit and unlit pixels, the same in every cell,
/// so flat areas showed as horizontal lines, and some brighter letters were
/// fainter than darker ones. There a letter is its ink spread evenly over
/// its pixels, and no letter is fainter than the one before it: the layer
/// is the picture, dimmed smoothly towards the dark.
///
/// The ink is measured on one size of letter (1 x 2) for every letter row:
/// in a cell of odd height the two rows are 2 and 3 px tall, and measured
/// on their own sizes the same letter came out 252 above and 214 below, so
/// flat areas striped every cell (2 x 5 cells, a picture made 5x finer).
pub(crate) fn mini_glyphs(w: u32, h: u32, cell_w: u32) -> atlas::Glyphs {
    let glyphs = atlas::glyphs(Atlas::Mini, w, h);
    if cell_w != 2 {
        return glyphs;
    }
    let reference = atlas::glyphs(Atlas::Mini, 1, 2);
    let mut ink = 0;
    let even = glyphs.iter().zip(reference.iter()).map(|(g, r)| {
        let raw = r.as_raw();
        let mean = raw.iter().map(|&a| u32::from(a)).sum::<u32>() / raw.len().max(1) as u32;
        ink = ink.max(mean);
        image::GrayImage::from_pixel(g.width(), g.height(), image::Luma([ink as u8]))
    });
    std::sync::Arc::new(even.collect())
}

/// The alpha of each pixel of a `cell`, 16 letters each (letter 0 blank):
/// the glyphs [`mini`] draws, side by side. None for a cell whose glyphs do
/// not tile it.
pub(crate) fn mini_ink(cell: (u32, u32)) -> Option<Vec<u8>> {
    let half = (cell.0 / 2, cell.1 / 2);
    if half.0 == 0 || half.1 == 0 {
        return None;
    }
    let mut ink = vec![0u8; (cell.0 * cell.1 * 16) as usize];
    for (left, w) in [(0, half.0), (half.0, cell.0 - half.0)] {
        for (top, h) in [(0, half.1), (half.1, cell.1 - half.1)] {
            for (i, g) in mini_glyphs(w, h, cell.0).iter().enumerate().skip(1) {
                if g.dimensions() != (w, h) {
                    return None;
                }
                for (x, y, p) in g.enumerate_pixels() {
                    ink[((top + y) * cell.0 + left + x) as usize * 16 + i] = p[0];
                }
            }
        }
    }
    Some(ink)
}

/// `gain * c + lift` for the mean of two opaque samples, by their sum.
pub(crate) fn mini_tone(sum: u32, gain: f32, lift: f32) -> u8 {
    ((sum as f32 * 0.5) * gain + lift).clamp(0.0, 255.0) as u8
}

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

#[cfg(test)]
#[path = "mini_reference.rs"]
mod mini_reference;

/// Straight RGB (`r | g << 8 | b << 16`) and alpha as one premultiplied BGRA
/// pixel (0xAARRGGBB): each colour round(c * a / 255), exactly as terminals
/// premultiply RGBA, so either way the picture is the same.
#[inline]
fn premultiplied(rgb: u32, a: u32) -> u32 {
    // red and blue in one multiply, 16 bits each
    let mut rb = (rgb & 0x00FF_00FF) * a + 0x0080_0080;
    rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let mut g = ((rgb >> 8) & 0xFF) * a + 0x80;
    g = (g + (g >> 8)) >> 8;
    a << 24 | (rb & 0xFF) << 16 | g << 8 | rb >> 16
}

/// One pixel's bytes: RGBA, or premultiplied BGRA.
#[inline]
fn pixel_bytes(c: [u8; 3], a: u8, premul: bool) -> [u8; 4] {
    if premul {
        let rgb = u32::from(c[0]) | u32::from(c[1]) << 8 | u32::from(c[2]) << 16;
        premultiplied(rgb, u32::from(a)).to_le_bytes()
    } else {
        [c[0], c[1], c[2], a]
    }
}

/// An RGBA layer made premultiplied BGRA in place. A pass of its own over
/// the finished layer: plain arithmetic on every pixel vectorizes (~0.35 ms
/// for a 4x screen), where doing it while drawing cost 2 ms more.
pub(crate) fn premultiply(buf: &mut [u8]) {
    // SAFETY: any bit pattern is a valid u32; align_to_mut only splits
    let (pre, words, _) = unsafe { buf.align_to_mut::<u32>() };
    if pre.is_empty() {
        // whole pixels as words: plain arithmetic on every lane, so it
        // vectorizes (a pixel left over at the end is not a word: none, as
        // the layer is whole pixels)
        for w in words.iter_mut() {
            let v = u32::from_le(*w);
            *w = premultiplied(v & 0x00FF_FFFF, v >> 24).to_le();
        }
        return;
    }
    // not aligned to 4 bytes: the words would cut pixels
    for p in buf.chunks_exact_mut(4) {
        let rgb = u32::from(p[0]) | u32::from(p[1]) << 8 | u32::from(p[2]) << 16;
        p.copy_from_slice(&premultiplied(rgb, u32::from(p[3])).to_le_bytes());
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
/// Writes every pixel of the layer, blanks too, so `canvas` may hold an old
/// picture. With `premul` the pixels are premultiplied BGRA ([`premultiplied`]).
pub(crate) fn mini(s: &Samples, canvas: Canvas, cell: (u32, u32), gain: f32, lift: f32, premul: bool) {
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
        mini_glyphs(w, h, cell.0)
    }));
    let (width, height) = (canvas.width, canvas.height);
    // both letters of a cell two pixels high, as their two samples are
    let split = cell.1 == 4;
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
    let by_sum: [u8; 511] = std::array::from_fn(|sum| mini_tone(sum as u32, gain, lift));
    // the fast path, for opaque letters whose whole box lies in the layer, as
    // video almost all is: first each letter and colour of a row of letters
    // (plain arithmetic, no lookups by shape), then the layer one pixel row
    // at a time, every pixel of every box in order (32-bit stores, no
    // branches on the letter). Boxes must tile the cell exactly and every
    // glyph of a set fill its box: a box's unlit pixels are then written as
    // the zeros they already are, and no box covers another's pixels.
    let box_size = |lower: usize, right: usize| {
        let (w, h) = sizes(lower, right);
        (w as usize, h as usize)
    };
    let tiles = gw + sizes(0, 1).0 == cell.0 && gh + sizes(1, 0).1 == cell.1;
    let uniform = (0..2).all(|h| (0..2).all(|r| sets[h][r].iter().all(|g| (g.width() as usize, g.height() as usize) == box_size(h, r))));
    let fast = tiles && uniform;
    // ink[lower][dy][right]: for each letter, its box row dy as alpha << 24
    // (letter 0 blank, as the slow path skips it)
    let ink: [Vec<[Vec<u32>; 2]>; 2] = [0, 1].map(|lower| {
        (0..box_size(lower, 0).1)
            .map(|dy| {
                [0, 1].map(|right| {
                    let bw = box_size(lower, right).0;
                    let mut words = vec![0u32; atlas::MINI_CHARS * bw];
                    for (i, l) in lit[lower][right].iter().enumerate().skip(1) {
                        for &(dx, ly, a) in l {
                            if ly == dy && dx < bw {
                                words[i * bw + dx] = u32::from(a as u8) << 24;
                            }
                        }
                    }
                    words
                })
            })
            .collect()
    });
    // one thread's working rows, kept from band to band (allocating them for
    // every band made musl's malloc lock the threads' hot spot)
    #[derive(Default)]
    struct Scratch {
        letter: Vec<u8>,
        colour: Vec<u32>,
        // by half, by letter: drawn by the fast path
        done: [Vec<bool>; 2],
        // one pixel row's alpha (one pixel a letter)
        alpha: Vec<u32>,
        // with `split`: each letter's colour for its upper and lower row
        rows: [Vec<u32>; 2],
    }
    // whether the fast path draws both letter rows of a band of `ch` pixel
    // rows: it then writes every pixel of the band (zeros for the letters it
    // leaves to the slow path, which draws them over that)
    let fast_band = |r: usize, ch: usize, buf: &[u8]| {
        let bottom = (r * 2 + 1) * 2 + 1;
        fast && (bottom + 1) * s.width <= s.px.len() && gh as usize + box_size(1, 0).1 <= ch && buf.as_ptr().align_offset(4) == 0
    };
    // draws letter row `half` of band `r` (see `fast_band`), marking the
    // letters drawn in `scratch.done[half]`
    let fast_half = |r: usize, half: usize, buf: &mut [u8], scratch: &mut Scratch| {
        let y = r * 2 + half;
        let (top, bottom) = (y * 2 * s.width, (y * 2 + 1) * s.width);
        let (wl, wr) = (box_size(half, 0).0, box_size(half, 1).0);
        let (oy, bh) = (half * gh as usize, box_size(half, 0).1);
        // SAFETY: any bit pattern is a valid u32; align_to_mut only splits
        let (_, words, _) = unsafe { buf.align_to_mut::<u32>() };
        // letters whose box ends inside the layer's width (pairs: left, right)
        let pairs = (width / cell.0 as usize).min(s.width / 2);
        let n = pairs * 2;
        let (ltop, lbottom) = (&s.luma[top..top + n], &s.luma[bottom..bottom + n]);
        let (ptop, pbottom) = (&s.px[top..top + n], &s.px[bottom..bottom + n]);
        let Scratch { letter, colour, done, alpha, rows } = scratch;
        let done = &mut done[half];
        letter.resize(n, 0);
        colour.resize(n, 0);
        alpha.resize(n, 0);
        done.clear();
        done.resize(s.width, false);
        // simple loops the compiler can vectorize; the same values as the
        // slow path (`as i32` and `as usize` agree on these: NaN and
        // negatives give 0, the top is clamped)
        for ((l, &t), &b) in letter.iter_mut().zip(ltop).zip(lbottom) {
            let level = (t + b) * 0.5;
            *l = ((level * atlas::MINI_CHARS as f32) as i32).clamp(0, atlas::MINI_CHARS as i32 - 1) as u8;
        }
        for ((d, p), q) in done.iter_mut().zip(ptop).zip(pbottom) {
            *d = p[3] == 255 && q[3] == 255;
        }
        for ((c, p), q) in colour.iter_mut().zip(ptop).zip(pbottom) {
            let sum = |k: usize| u32::from(by_sum[usize::from(p[k]) + usize::from(q[k])]);
            *c = sum(0) | sum(1) << 8 | sum(2) << 16;
        }
        if split {
            for (row, src) in rows.iter_mut().zip([ptop, pbottom]) {
                row.resize(n, 0);
                for (c, p) in row.iter_mut().zip(src) {
                    let own = |k: usize| u32::from(by_sum[2 * usize::from(p[k])]);
                    *c = own(0) | own(1) << 8 | own(2) << 16;
                }
            }
        }
        // the colours of pixel row `dy` of the letters
        let colours = |dy: usize| -> &[u32] { if split { &rows[dy.min(1)] } else { colour } };
        if wl == 1 && wr == 1 {
            // one pixel a letter (cells two pixels wide, 4x video): pixel x
            // of a row is letter x; tables padded to 16 so `& 15` needs no
            // bounds check (letters are below MINI_CHARS)
            // In stages: each pixel's alpha (0 for letters left to the slow
            // path), then one plain loop over the row that vectorizes.
            for dy in 0..bh {
                let row = &mut words[(oy + dy) * width..(oy + dy) * width + width];
                let (row, tail) = row.split_at_mut(n);
                tail.fill(0);
                let [left, right] = &ink[half][dy];
                let mut tl = [0u32; 16];
                let mut tr = [0u32; 16];
                tl[..atlas::MINI_CHARS].copy_from_slice(left);
                tr[..atlas::MINI_CHARS].copy_from_slice(right);
                let it = alpha.chunks_exact_mut(2).zip(letter.chunks_exact(2)).zip(done.chunks_exact(2));
                for ((a, l), d) in it {
                    a[0] = (tl[usize::from(l[0] & 15)] >> 24) & u32::from(d[0]).wrapping_neg();
                    a[1] = (tr[usize::from(l[1] & 15)] >> 24) & u32::from(d[1]).wrapping_neg();
                }
                if premul {
                    // premultiplied(c, 0) is 0: no mask needed
                    for ((dst, &a), &c) in row.iter_mut().zip(alpha.iter()).zip(colours(dy).iter()) {
                        *dst = premultiplied(c, a).to_le();
                    }
                } else {
                    for ((dst, &a), &c) in row.iter_mut().zip(alpha.iter()).zip(colours(dy).iter()) {
                        *dst = ((c | a << 24) & u32::from(a != 0).wrapping_neg()).to_le();
                    }
                }
            }
            return;
        }
        for dy in 0..bh {
            let row = &mut words[(oy + dy) * width..(oy + dy) * width + width];
            let (row, tail) = row.split_at_mut(pairs * cell.0 as usize);
            tail.fill(0);
            let [left, right] = &ink[half][dy];
            let colour = colours(dy);
            for (c, cell_px) in row.chunks_exact_mut(cell.0 as usize).enumerate() {
                let (l, rt) = cell_px.split_at_mut(wl);
                for (x, table, w, out) in [(2 * c, left, wl, l), (2 * c + 1, right, wr, rt)] {
                    if !done[x] {
                        out.fill(0);
                        continue;
                    }
                    let at = usize::from(letter[x]) * w;
                    for (dst, &a) in out.iter_mut().zip(&table[at..at + w]) {
                        let keep = u32::from(a != 0).wrapping_neg();
                        let p = if premul { premultiplied(colour[x], a >> 24) } else { colour[x] | a };
                        *dst = (p & keep).to_le();
                    }
                }
            }
        }
    };
    let draw_row = |r: usize, buf: &mut [u8], scratch: &mut Scratch| {
        let ch = buf.len() / (width * 4);
        if fast_band(r, ch, buf) {
            for half in 0..2 {
                fast_half(r, half, &mut *buf, scratch);
            }
        } else {
            // the slow path draws on blank
            buf.fill(0);
            scratch.done.iter_mut().for_each(Vec::clear);
        }
        let done = &scratch.done;
        let canvas = Canvas { width, height: ch, buf };
        for half in 0..2 {
            let y = r * 2 + half;
            // the letter's two samples, one under the other
            let (top, bottom) = (y * 2 * s.width, (y * 2 + 1) * s.width);
            if bottom + s.width > s.px.len() {
                break;
            }
            for x in 0..s.width {
                if done[half].get(x).is_some_and(|&d| d) {
                    continue;
                }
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
                // letters two pixels high: a pixel row is a sample, so each
                // row takes its own sample's colour and the picture keeps
                // every row it has
                let cols = if split {
                    [scale([p[0], p[1], p[2]].map(f32::from), gain, lift), scale([q[0], q[1], q[2]].map(f32::from), gain, lift)]
                } else {
                    [col, col]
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
                            let col = cols[(o / (cw * 4)).min(1)];
                            dst[o..o + 4].copy_from_slice(&pixel_bytes(col, a, premul));
                        }
                    } else {
                        for &(o, a) in at {
                            let col = cols[(o / (cw * 4)).min(1)];
                            dst[o..o + 4].copy_from_slice(&pixel_bytes(col, (f32::from(a) * cov) as u8, premul));
                        }
                    }
                } else {
                    // a letter cut by the layer's edge
                    for &(dx, dy, a) in &lit[half][right][index] {
                        let (px, py) = (ox + dx, oy + dy);
                        if px < cw && py < ch {
                            let i = (py * cw + px) * 4;
                            canvas.buf[i..i + 4].copy_from_slice(&pixel_bytes(cols[dy.min(1)], (a * cov) as u8, premul));
                        }
                    }
                }
            }
        }
    };
    let (drawn, below) = canvas.buf[..width * height * 4].split_at_mut((cell_rows * band).min(width * height * 4));
    // rows below the picture's letters
    below.fill(0);
    let bands: Vec<&mut [u8]> = drawn.chunks_mut(band).collect();
    let threads = workers(width * cell.1 as usize * bands.len());
    if threads <= 1 {
        let mut scratch = Scratch::default();
        for (r, buf) in bands.into_iter().enumerate() {
            draw_row(r, buf, &mut scratch);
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
            let mut scratch = Scratch::default();
            for (r, buf) in mine {
                draw_row(r, buf, &mut scratch);
            }
        }));
    }
    crate::workers::run(jobs);
}

/// Tests: run `f` with mini drawing on one thread.
#[cfg(test)]
pub(crate) fn mini_threads_one<T>(f: impl FnOnce() -> T) -> T {
    FORCE_THREADS.with(|t| t.set(Some(1)));
    let r = f();
    FORCE_THREADS.with(|t| t.set(None));
    r
}

#[cfg(test)]
thread_local! {
    /// Tests: draw on this many threads.
    static FORCE_THREADS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Threads worth using for a layer of `pixels`: one per ~750k pixels, at
/// most 4. Each thread costs CPU of its own (8 threads took a quarter more
/// in all than one); a full 4x screen, ~1.8M pixels, gets two.
fn workers(pixels: usize) -> usize {
    #[cfg(test)]
    if let Some(n) = FORCE_THREADS.with(|t| t.get()) {
        return n;
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (pixels / 750_000).clamp(1, cores.min(4))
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
