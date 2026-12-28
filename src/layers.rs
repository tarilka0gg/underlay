//! The image layers drawn under the text. Each is transparent wherever it draws
//! nothing, so the terminal background shows through.

use crate::atlas::{self, Atlas};
use crate::sample::{self, also_avx2, Fit, PER_X, PER_Y, Samples, Yuv420};
use crate::text::{BAYER, Cells};
use image::{GrayImage, Luma, RgbaImage};
use std::sync::Arc;

/// Colour of the plain mini style, `gain * c + lift`. The lift is grey added
/// to every channel and the gain pushes bright colours past full: both wash
/// a picture out (at 1.4 / 30 three quarters of a bright frame's pixels had
/// a channel at full). These keep the letters bright with most of the
/// picture's own saturation. The gain must be one the one-pass video path
/// can do in whole numbers (`Fused::new`): a multiple of 1/32768.
pub(crate) const MINI_COLOUR: (f32, f32) = (1.25, 12.0);

/// The mini letters for one quarter of a cell `cell_w` pixels across. In a
/// cell two pixels wide a letter is one pixel wide: no shape is left of it,
/// only a short column of lit and unlit pixels, the same in every cell, so
/// flat areas showed as horizontal lines, and some brighter letters were
/// fainter than darker ones. There a letter is its ink spread evenly over its
/// pixels, and no letter is fainter than the one before it: the layer is the
/// picture, dimmed smoothly towards the dark.
///
/// The ink is measured on one size of letter (1 x 2) for every letter row: in
/// a cell of odd height the two rows are 2 and 3 px tall, and measured on
/// their own sizes the same letter came out 252 above and 214 below, so flat
/// areas striped every cell (2 x 5 cells, a picture made 5x finer).
pub(crate) fn mini_glyphs(w: u32, h: u32, cell_w: u32) -> atlas::Glyphs {
    let glyphs = atlas::glyphs(Atlas::Mini, w, h);
    if cell_w != 2 {
        return glyphs;
    }
    let mut ink = 0;
    let reference = atlas::glyphs(Atlas::Mini, 1, 2);
    let even = reference.iter().zip(glyphs.iter()).map(|(reference, g)| {
        let mean = reference.iter().map(|&a| u32::from(a)).sum::<u32>() / reference.len() as u32;
        ink = ink.max(mean);
        GrayImage::from_pixel(g.width(), g.height(), Luma([ink as u8]))
    });
    Arc::new(even.collect())
}

/// The four letters' glyphs of a cell, `[lower][right]`. The left and upper
/// ones are half the cell rounded down, the others take what is left.
fn quarters(cell: (u32, u32)) -> [[atlas::Glyphs; 2]; 2] {
    let half = ((cell.0 / 2).max(1), (cell.1 / 2).max(1));
    let rest = (cell.0.saturating_sub(half.0).max(1), cell.1.saturating_sub(half.1).max(1));
    [half.1, rest.1].map(|h| [half.0, rest.0].map(|w| mini_glyphs(w, h, cell.0)))
}

/// The alpha of each pixel of a `cell`, 16 letters each (letter 0 blank):
/// the glyphs [`mini`] draws, side by side. None for a cell too small to
/// hold four of them.
pub(crate) fn mini_ink(cell: (u32, u32)) -> Option<Vec<u8>> {
    let half = (cell.0 / 2, cell.1 / 2);
    if half.0 == 0 || half.1 == 0 {
        return None;
    }
    let mut ink = vec![0u8; (cell.0 * cell.1 * 16) as usize];
    for (lower, row) in quarters(cell).iter().enumerate() {
        for (right, glyphs) in row.iter().enumerate() {
            for (i, g) in glyphs.iter().enumerate().skip(1) {
                for (x, y, p) in g.enumerate_pixels() {
                    let (x, y) = (right as u32 * half.0 + x, lower as u32 * half.1 + y);
                    ink[(y * cell.0 + x) as usize * 16 + i] = p[0];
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

/// [`mini_tone`] in whole numbers, which vectorizes: a multiplier, an addend
/// and a lift for [`whole_tone`] that give every sum's tone. None where there
/// are none. (The addend is for 1.3 / 30, which no multiplier alone gives.)
pub(crate) fn whole_tones(gain: f32, lift: f32) -> Option<(u32, u32, u32)> {
    if lift.fract() != 0.0 || !(0.0..=255.0).contains(&lift) {
        return None;
    }
    let guess = (f64::from(gain) * 32768.0).round() as u32;
    let near = guess.saturating_sub(16)..guess.saturating_add(16).min(65536);
    let mut all = [0, 128].into_iter().flat_map(|add| near.clone().map(move |mul| (mul, add, lift as u32)));
    all.find(|&whole| (0..511).all(|sum| whole_tone(sum, whole) == mini_tone(sum, gain, lift)))
}

#[inline(always)]
fn whole_tone(sum: u32, (mul, add, lift): (u32, u32, u32)) -> u8 {
    (((sum * mul + add) >> 16) + lift).min(255) as u8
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
        Canvas { width, height, buf: &mut buf[..width * height * 4] }
    }

    #[cfg(test)]
    fn set(&mut self, x: usize, y: usize, rgb: [u8; 3], alpha: u8) {
        if x < self.width && y < self.height {
            self.buf.as_chunks_mut().0[y * self.width + x] = [rgb[0], rgb[1], rgb[2], alpha];
        }
    }

    /// Lit pixels (dx, dy, alpha) of one colour from the corner (x, y), cut at
    /// the layer's edges. They lie in a box of `size` from that corner.
    #[inline(always)]
    fn stamp(&mut self, (x, y): (usize, usize), size: (u32, u32), rgb: [u8; 3], lit: impl Iterator<Item = (u32, u32, u8)>) {
        let (width, height, pixels) = (self.width, self.height, self.buf.as_chunks_mut().0);
        let pixel = |alpha| [rgb[0], rgb[1], rgb[2], alpha];
        let (w, h) = (size.0 as usize, size.1 as usize);
        if w > 0 && h > 0 && x.saturating_add(w) <= width && y.saturating_add(h) <= height {
            // one check for the box, none a pixel: a letters layer draws
            // about a sixth faster
            let base = y * width + x;
            lit.for_each(|(dx, dy, alpha)| {
                let at = base + (dy as usize).min(h - 1) * width + (dx as usize).min(w - 1);
                // SAFETY: at most the box's last pixel, which is in the layer
                unsafe { *pixels.get_unchecked_mut(at) = pixel(alpha) };
            });
        } else {
            lit.for_each(|(dx, dy, alpha)| {
                let (x, y) = (x + dx as usize, y + dy as usize);
                if x < width && y < height {
                    pixels[y * width + x] = pixel(alpha);
                }
            });
        }
    }
}

#[cfg(test)]
#[path = "mini_reference.rs"]
mod mini_reference;

/// Straight RGB (`r | g << 8 | b << 16`) and alpha as one premultiplied BGRA
/// pixel (0xAARRGGBB): each colour round(c * a / 255), exactly as terminals
/// premultiply RGBA, so either way the picture is the same.
#[inline(always)]
fn premultiplied(rgb: u32, a: u32) -> u32 {
    // red and blue in one multiply, 16 bits each
    let mut rb = (rgb & 0x00FF_00FF) * a + 0x0080_0080;
    rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let mut g = ((rgb >> 8) & 0xFF) * a + 0x80;
    g = (g + (g >> 8)) >> 8;
    a << 24 | (rb & 0xFF) << 16 | g << 8 | rb >> 16
}

also_avx2! {
    /// An RGBA layer made premultiplied BGRA in place. A pass of its own over
    /// finished pixels: plain arithmetic on every one vectorizes, where doing it
    /// while drawing cost much more.
    pub(crate) fn premultiply(buf: &mut [u8]) {
        for pixel in buf.as_chunks_mut().0 {
            let v = u32::from_le_bytes(*pixel);
            *pixel = premultiplied(v & 0x00FF_FFFF, v >> 24).to_le_bytes();
        }
    }
}

fn scale(c: [f32; 3], gain: f32, lift: f32) -> [u8; 3] {
    c.map(|v| (v * gain + lift).clamp(0.0, 255.0) as u8)
}

/// A letter's lit pixels of one row into `out`, which starts at its left
/// edge. See-through samples dim them.
fn paint(out: &mut [u8], ink: &[u8], colour: u32, weight: u16) {
    let cover = f32::from(weight) * (0.5 / 255.0);
    for (pixel, &a) in out.as_chunks_mut().0.iter_mut().zip(ink) {
        if a != 0 {
            let alpha = if weight == 510 { a } else { (f32::from(a) * cover) as u8 };
            *pixel = (colour | u32::from(alpha) << 24).to_le_bytes();
        }
    }
}

also_avx2! {
    /// A row of pixels from each one's letter colour and glyph alpha, nothing where
    /// there is no ink, premultiplied ([`premultiplied`]) or not. One plain loop
    /// over the row, which vectorizes.
    fn compose(out: &mut [u8], colour: &[u32], ink: &[u8], premul: bool) {
        let pixels = out.as_chunks_mut().0.iter_mut().zip(colour.iter().zip(ink));
        if premul {
            pixels.for_each(|(pixel, (&colour, &a))| *pixel = premultiplied(colour, u32::from(a)).to_le_bytes());
        } else {
            pixels.for_each(|(pixel, (&colour, &a))| *pixel = ((colour | u32::from(a) << 24) & u32::from(a != 0).wrapping_neg()).to_le_bytes());
        }
    }
}

also_avx2! {
    /// Each letter's glyph by brightness (0 blank) and weight, its two samples'
    /// alphas added: 510 when opaque, 0 when there is nothing.
    fn pick_glyphs(glyph: &mut [u8], weight: &mut [u16], above: &[[u8; 4]], below: &[[u8; 4]], luma: &[f32], luma_below: &[f32]) {
        for (w, (p, q)) in weight.iter_mut().zip(above.iter().zip(below)) {
            *w = u16::from(p[3]) + u16::from(q[3]);
        }
        let levels = luma.iter().zip(luma_below);
        for (glyph, (&weight, (&a, &b))) in glyph.iter_mut().zip(weight.iter().zip(levels)) {
            // luma(mean colour) x coverage is the mean of the samples' luma x
            // alpha
            let level = (a + b) * 0.5 * atlas::MINI_CHARS as f32;
            // (this order of `max` and `min` also makes a NaN 0)
            let level = level.max(0.0).min(atlas::MINI_CHARS as f32 - 1.0);
            // SAFETY: 0..=11 by now. A checked `as` does not vectorize.
            let index = unsafe { level.to_int_unchecked::<i32>() } as u8;
            *glyph = if weight == 0 { 0 } else { index };
        }
    }
}

also_avx2! {
    /// [`whole_tone`] of each channel of two rows of samples, byte by byte.
    /// (The fourth byte is no channel; [`Mini::spread`] and `paint` leave it
    /// out.)
    fn whole_tone_rows(colour: &mut [[u8; 4]], above: &[[u8; 4]], below: &[[u8; 4]], whole: (u32, u32, u32)) {
        let sums = above.as_flattened().iter().zip(below.as_flattened());
        for (colour, (&p, &q)) in colour.as_flattened_mut().iter_mut().zip(sums) {
            *colour = whole_tone(u32::from(p) + u32::from(q), whole);
        }
    }
}

/// One thread's working memory, kept from band to band.
#[derive(Default)]
struct Scratch {
    /// The letters of one letter row: place in the atlas, weight
    /// ([`pick_glyphs`]), and colour for the first pixel row and the others.
    glyph: Vec<u8>,
    weight: Vec<u16>,
    shade: [Vec<[u8; 4]>; 2],
    /// Each cell's two glyphs as one number, `left << 4 | right`.
    pairs: Vec<u8>,
    /// Each pixel's letter colour, and its glyph alpha in one pixel row.
    colour: Vec<u32>,
    ink: Vec<u8>,
}

/// Cells up to this wide are drawn two letters at a time.
const NARROW: usize = 16;

/// What every band of a mini layer is drawn with.
struct Mini {
    /// `[lower][right]`.
    glyphs: [[atlas::Glyphs; 2]; 2],
    /// `[lower][pixel row][left << 4 | right]`: that row of two letters side by
    /// side. Empty for cells wider than [`NARROW`] or too narrow for two.
    rows: [Vec<[[u8; NARROW]; 256]>; 2],
    cell: (usize, usize),
    gain: f32,
    lift: f32,
    /// [`whole_tones`] of the two.
    whole: Option<(u32, u32, u32)>,
}

/// Pixel row `dy` of a glyph.
fn glyph_row(glyph: &GrayImage, dy: usize) -> &[u8] {
    let width = glyph.width() as usize;
    &glyph.as_raw()[dy * width..][..width]
}

impl Mini {
    fn new(cell: (u32, u32), gain: f32, lift: f32) -> Mini {
        let glyphs = quarters(cell);
        let rows = [0, 1].map(|lower| {
            let [left, right] = &glyphs[lower];
            let height = if (2..=NARROW as u32).contains(&cell.0) { left[0].height() } else { 0 };
            let row = |dy| {
                let mut two = [[0; NARROW]; 256];
                for (l, left) in left.iter().enumerate() {
                    for (r, right) in right.iter().enumerate() {
                        let (left, right) = (glyph_row(left, dy), glyph_row(right, dy));
                        two[l << 4 | r][..left.len()].copy_from_slice(left);
                        two[l << 4 | r][left.len()..][..right.len()].copy_from_slice(right);
                    }
                }
                two
            };
            (0..height as usize).map(row).collect()
        });
        Mini { glyphs, rows, cell: (cell.0 as usize, cell.1 as usize), gain, lift, whole: whole_tones(gain, lift) }
    }

    /// [`mini_tone`] of each channel of two rows of samples.
    fn tones(&self, colour: &mut [[u8; 4]], above: &[[u8; 4]], below: &[[u8; 4]]) {
        if let Some(whole) = self.whole {
            return whole_tone_rows(colour, above, below, whole);
        }
        for (colour, (p, q)) in colour.iter_mut().zip(above.iter().zip(below)) {
            *colour = std::array::from_fn(|k| mini_tone(u32::from(p[k]) + u32::from(q[k]), self.gain, self.lift));
        }
    }

    /// The letters of one letter row from their samples: the upper ones or the
    /// `lower` ones. A letter covers two samples, one under the other.
    fn pick(&self, lower: usize, px: &[[u8; 4]], luma: &[f32], s: &mut Scratch) {
        let across = px.len() / PER_Y;
        let (top, bottom) = (lower * 2 * across..(lower * 2 + 1) * across, (lower * 2 + 1) * across..(lower * 2 + 2) * across);
        let (above, below) = (&px[top.clone()], &px[bottom.clone()]);
        s.glyph.resize(across, 0);
        s.weight.resize(across, 0);
        s.shade.iter_mut().for_each(|shade| shade.resize(across, [0; 4]));
        pick_glyphs(&mut s.glyph, &mut s.weight, above, below, &luma[top], &luma[bottom]);
        let [first, second] = &mut s.shade;
        // a cell four pixels high has a pixel row for every sample: each row
        // takes its own sample's colour, and the picture keeps every row
        if self.cell.1 == 4 {
            self.tones(first, above, above);
            self.tones(second, below, below);
            return;
        }
        self.tones(first, above, below);
        // where the two differ in alpha, their colours count by it
        for (colour, (p, q)) in first.iter_mut().zip(above.iter().zip(below)) {
            if p[3] != q[3] {
                let (a, b) = (f32::from(p[3]), f32::from(q[3]));
                let mix = |k: usize| (f32::from(p[k]) * a + f32::from(q[k]) * b) / (a + b);
                let [r, g, b] = scale([mix(0), mix(1), mix(2)], self.gain, self.lift);
                *colour = [r, g, b, 0];
            }
        }
        second.copy_from_slice(first);
    }

    /// Each pixel's letter colour into `colour`, for `cells` cells.
    fn spread(&self, shade: &[[u8; 4]], cells: usize, colour: &mut [u32]) {
        let (cell_w, half) = (self.cell.0, self.cell.0 / 2);
        let rgb = |c: [u8; 4]| u32::from_le_bytes(c) & 0x00FF_FFFF;
        let cells = shade.as_chunks::<2>().0[..cells].iter().map(|two| two.map(rgb)).enumerate();
        if cell_w <= 8 {
            // whole stores, what is too much is overwritten by the next cell
            for (i, [left, right]) in cells {
                let two = &mut colour[i * cell_w..][..8];
                two[..4].fill(left);
                two[half..][..4].fill(right);
            }
        } else {
            for (i, [left, right]) in cells {
                let two = &mut colour[i * cell_w..][..cell_w];
                two[..half].fill(left);
                two[half..].fill(right);
            }
        }
    }

    /// Pixel row `dy` of the letters, `lower` or not, of `cells` cells into `ink`.
    fn gather(&self, lower: usize, dy: usize, s: &mut Scratch, cells: usize) {
        let (cell_w, half) = (self.cell.0, self.cell.0 / 2);
        if let Some(two) = self.rows[lower].get(dy) {
            for (i, &pair) in s.pairs[..cells].iter().enumerate() {
                if let Some(to) = s.ink[i * cell_w..].first_chunk_mut() {
                    *to = two[usize::from(pair)];
                }
            }
        } else {
            for (i, pair) in s.glyph.as_chunks::<2>().0[..cells].iter().enumerate() {
                for (right, &glyph) in pair.iter().enumerate() {
                    let row = glyph_row(&self.glyphs[lower][right][usize::from(glyph)], dy);
                    s.ink[i * cell_w + right * half..][..row.len()].copy_from_slice(row);
                }
            }
        }
    }

    /// Dims the ink of see-through letters in `cells` cells, as `paint` does.
    fn dim(&self, s: &mut Scratch, cells: usize) {
        let half = self.cell.0 / 2;
        for (i, &weight) in s.weight[..cells * 2].iter().enumerate() {
            if weight % 510 != 0 {
                let (at, wide) = (i / 2 * self.cell.0 + i % 2 * half, if i % 2 == 0 { half } else { self.cell.0 - half });
                let cover = f32::from(weight) * (0.5 / 255.0);
                for a in &mut s.ink[at..at + wide] {
                    *a = (f32::from(*a) * cover) as u8;
                }
            }
        }
    }

    /// The letters that start in a row of `width` pixels and, if `dim_only`,
    /// have see-through samples: paints pixel row `dy` of each over `out`.
    fn paint_over(&self, lower: usize, dy: usize, s: &Scratch, width: usize, dim_only: bool, out: &mut [u8]) {
        let (cell_w, half) = (self.cell.0, (self.cell.0 / 2).max(1));
        let shade = &s.shade[dy.min(1)];
        for (i, (&glyph, &weight)) in s.glyph.iter().zip(&s.weight).enumerate() {
            let at = i / 2 * cell_w + i % 2 * half;
            if at >= width {
                break;
            }
            if !dim_only || weight % 510 != 0 {
                let row = glyph_row(&self.glyphs[lower][i % 2][usize::from(glyph)], dy);
                paint(&mut out[at * 4..], row, u32::from_le_bytes(shade[i]) & 0x00FF_FFFF, weight);
            }
        }
    }

    /// One row of cells into `out` (`width` pixels across, at most a cell
    /// high) from its four rows of samples.
    fn band(&self, px: &[[u8; 4]], luma: &[f32], width: usize, out: &mut [u8], s: &mut Scratch, premul: bool) {
        // where the letters end; right of that stays blank
        let end = (px.len() / PER_Y / PER_X * self.cell.0).min(width);
        let cells = end.div_ceil(self.cell.0);
        // in a cell one pixel wide letters overlap: there each is painted on
        // its own, over the ones before
        let overlap = self.cell.0 < 2;
        // room for the last cell's whole stores
        s.colour.resize(width + self.cell.0 + NARROW, 0);
        s.ink.resize(width + self.cell.0 + NARROW, 0);
        let mut rows = out.chunks_exact_mut(width * 4);
        for lower in 0..2 {
            self.pick(lower, px, luma, s);
            s.pairs.clear();
            s.pairs.extend(s.glyph.as_chunks::<2>().0.iter().map(|&[left, right]| left << 4 | right));
            let see_through = s.weight.iter().fold(false, |any, &w| any | (w % 510 != 0));
            let height = if lower == 0 { (self.cell.1 / 2).max(1) } else { usize::MAX };
            for (dy, out) in rows.by_ref().take(height).enumerate() {
                if overlap {
                    out.fill(0);
                    self.paint_over(lower, dy, s, width, false, out);
                } else {
                    // the colours stay the same down the letters, but for the
                    // second row of a cell four high
                    if dy == 0 || (dy == 1 && self.cell.1 == 4) {
                        self.spread(&s.shade[dy], cells, &mut s.colour);
                    }
                    self.gather(lower, dy, s, cells);
                    // see-through letters: dimmed beforehand if premultiplied,
                    // else painted again, which keeps the colour of a pixel
                    // dimmed to nothing
                    if see_through && premul {
                        self.dim(s, cells);
                    }
                    compose(&mut out[..end * 4], &s.colour, &s.ink, premul);
                    out[end * 4..].fill(0);
                    if see_through && !premul {
                        self.paint_over(lower, dy, s, width, true, out);
                    }
                }
                if premul && overlap {
                    premultiply(out);
                }
            }
        }
    }
}

/// Where a mini layer's samples come from.
enum Source<'a> {
    Samples(&'a Samples),
    /// A `size` I420 picture at `at` in a `grid` of samples, converted a band
    /// at a time: samples of a whole frame are megabytes. No `picture` (planes
    /// too short) is all blank.
    Video { picture: Option<&'a Yuv420<'a>>, size: (usize, usize), at: (usize, usize), grid: (usize, usize) },
}

/// The samples of one band, converted from video.
#[derive(Default)]
struct Strip {
    px: Vec<[u8; 4]>,
    luma: Vec<f32>,
}

impl Source<'_> {
    /// Cell rows.
    fn rows(&self) -> usize {
        match self {
            Source::Samples(s) => s.rows(),
            Source::Video { grid, .. } => grid.1 / PER_Y,
        }
    }

    /// The four sample rows of cell row `r`, their pixels and luma.
    fn band<'a>(&'a self, r: usize, strip: &'a mut Strip) -> (&'a [[u8; 4]], &'a [f32]) {
        match *self {
            Source::Samples(s) => {
                let rows = r * PER_Y * s.width..(r + 1) * PER_Y * s.width;
                (&s.px[rows.clone()], &s.luma[rows])
            }
            Source::Video { ref picture, size: (w, h), at: (left, top), grid: (width, _) } => {
                strip.px.resize(width * PER_Y, [0; 4]);
                strip.luma.resize(width * PER_Y, 0.0);
                let from = left.min(width);
                let rows = strip.px.chunks_exact_mut(width).zip(strip.luma.chunks_exact_mut(width));
                for (i, (px, luma)) in rows.enumerate() {
                    let y = (r * PER_Y + i).checked_sub(top).unwrap_or(usize::MAX);
                    let picture = picture.filter(|_| y < h);
                    let to = if picture.is_some() { from + w.min(width - from) } else { from };
                    // blank outside the picture
                    for blank in [0..from, to..width] {
                        px[blank.clone()].fill([0; 4]);
                        luma[blank].fill(0.0);
                    }
                    if let Some(picture) = picture
                        && to > from
                    {
                        picture.row(y, &mut px[from..to], &mut luma[from..to]);
                    }
                }
                (&strip.px, &strip.luma)
            }
        }
    }
}

/// Half-size letters, 2x2 per cell, picked by brightness; colour `gain * c + lift`.
/// An odd cell's spare column goes to the right letter and its spare row to
/// the lower one, so the letters cover the whole cell at every cell size.
/// Writes every pixel of the layer, blanks too, so `canvas` may hold an old
/// picture. With `premul` the pixels are premultiplied BGRA ([`premultiplied`]).
pub(crate) fn mini(s: &Samples, canvas: Canvas, cell: (u32, u32), gain: f32, lift: f32, premul: bool) {
    draw_mini(Source::Samples(s), canvas, cell, (gain, lift), premul);
}

/// [`mini`] in the plain mini style straight from a `size` I420 picture at
/// `at` in a `grid` of samples.
pub(crate) fn mini_yuv420(planes: &[u8], size: (usize, usize), at: (usize, usize), grid: (usize, usize), canvas: Canvas, cell: (u32, u32), premul: bool) {
    let picture = Yuv420::new(planes, size.0, size.1);
    draw_mini(Source::Video { picture: picture.as_ref(), size, at, grid }, canvas, cell, MINI_COLOUR, premul);
}

/// Each row of cells is a band of pixels of its own, so big layers are drawn
/// on several threads.
fn draw_mini(source: Source, canvas: Canvas, cell: (u32, u32), (gain, lift): (f32, f32), premul: bool) {
    let width = canvas.width;
    let band = width * cell.1 as usize * 4;
    if band == 0 {
        return;
    }
    let mini = Mini::new(cell, gain, lift);
    let bands = source.rows().min(canvas.height.div_ceil(cell.1 as usize));
    let drawn = (bands * band).min(canvas.buf.len());
    let (drawn, below) = canvas.buf.split_at_mut(drawn);
    // rows below the picture's letters
    below.fill(0);
    let draw = |first: usize, part: &mut [u8]| {
        let (mut strip, mut scratch) = (Strip::default(), Scratch::default());
        for (r, out) in (first..).zip(part.chunks_mut(band)) {
            let (px, luma) = source.band(r, &mut strip);
            mini.band(px, luma, width, out, &mut scratch, premul);
        }
    };
    let each = bands.div_ceil(workers(drawn.len() / 4, mini.cell.0 * mini.cell.1)).max(1);
    let jobs = drawn.chunks_mut(each * band).enumerate().map(|(i, part)| {
        let draw = &draw;
        Box::new(move || draw(i * each, part)) as Box<dyn FnOnce() + Send + '_>
    });
    crate::workers::run(jobs.collect());
}

/// Threads worth using for a layer of `pixels` in cells of `area` pixels: one
/// per ~4M of work, at most 4, where a cell weighs 32 pixels on top of its own.
/// Each thread costs CPU of its own, a third more for a large window's layer.
/// A full screen of 3x8 cells gets two, one of 5x13 cells or larger one.
fn workers(pixels: usize, area: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    ((pixels + pixels / area * 32) / 4_000_000).clamp(1, cores.min(4))
}

/// One round dot per lit sample (2x4 per cell), ordered dither, colour times `gain`.
pub(crate) fn braille(s: &Samples, mut canvas: Canvas, cell: (u32, u32), gain: f32) {
    let (slot_w, slot_h) = (cell.0 as f32 / PER_X as f32, cell.1 as f32 / PER_Y as f32);
    let radius = 0.36 * slot_w.min(slot_h);
    // the pixels a dot centred at (mx, my) covers, and how much of each
    let dot = move |mx: f32, my: f32| {
        // (nothing left of or above the layer is ever covered)
        let span = move |m: f32| (m - radius - 1.0).max(0.0) as u32..=(m + radius + 1.0) as u32;
        let cover = move |x: u32, y: u32| (radius - (x as f32 + 0.5 - mx).hypot(y as f32 + 0.5 - my) + 0.5).clamp(0.0, 1.0);
        span(my).flat_map(move |y| span(mx).map(move |x| (x, y, cover(x, y)))).filter(|&(.., f)| f > 0.0)
    };
    // Every cell's dots are alike, so eight are worked out once, from the
    // cell's corner. Not for absurd sizes: there the lists would be big, and
    // f32 loses the fractions of a far-off centre, so relative would differ.
    let small = |cell: u32, samples: usize| u64::from(cell).saturating_mul(samples as u64) <= 1 << 20;
    let alike: Option<[Vec<_>; PER_X * PER_Y]> = (small(cell.0, s.width) && small(cell.1, s.height) && radius <= 48.0)
        .then(|| std::array::from_fn(|i| dot(((i % PER_X) as f32 + 0.5) * slot_w, ((i / PER_X) as f32 + 0.5) * slot_h).collect()));
    // no dot reaches further than this from its cell's corner
    let reach = (cell.0 + radius as u32 + 2, cell.1 + radius as u32 + 2);
    let rows = canvas.height.div_ceil(cell.1 as usize) * PER_Y;
    for y in 0..rows.min(s.height) {
        for x in 0..s.width {
            let i = y * s.width + x;
            let p = s.px[i];
            if p[3] == 0 || s.luma[i] <= BAYER[y % PER_Y][x % 4] {
                continue;
            }
            let rgb = scale([p[0], p[1], p[2]].map(f32::from), gain, 0.0);
            let cov = f32::from(p[3]) * (1.0 / 255.0);
            let alpha = move |(dx, dy, f): (u32, u32, f32)| (dx, dy, (f * cov * 255.0) as u8);
            match &alike {
                Some(dots) => {
                    let corner = (x / PER_X * cell.0 as usize, y / PER_Y * cell.1 as usize);
                    canvas.stamp(corner, reach, rgb, dots[y % PER_Y * PER_X + x % PER_X].iter().copied().map(alpha));
                }
                // absolute pixels, so no box: each is checked
                None => canvas.stamp((0, 0), (u32::MAX, u32::MAX), rgb, dot((x as f32 + 0.5) * slot_w, (y as f32 + 0.5) * slot_h).map(alpha)),
            }
        }
    }
}

/// One big dim letter per cell; colour `gain * c + 20`.
pub(crate) fn letters(cells: &Cells, mut canvas: Canvas, cell: (u32, u32), gain: f32) {
    let glyphs = atlas::glyphs(Atlas::Letters, cell.0, cell.1);
    let n = glyphs.len();
    // each glyph's lit pixels, listed when first used: most of a glyph is blank
    let mut lit: Vec<Option<Vec<(u32, u32, u8)>>> = vec![None; n];
    for r in 0..canvas.height.div_ceil(cell.1 as usize).min(cells.rows) {
        for c in 0..cells.cols {
            let (mean, cov) = cells.mean(c, r);
            let index = ((cells.level(c, r) * n as f32) as usize).min(n - 1);
            if cov <= 0.0 || index == 0 {
                continue;
            }
            let lit = lit[index].get_or_insert_with(|| {
                let lit = glyphs[index].enumerate_pixels().filter(|p| p.2[0] > 0);
                lit.map(|(x, y, p)| (x, y, p[0])).collect()
            });
            let corner = (c * cell.0 as usize, r * cell.1 as usize);
            let size = glyphs[index].dimensions();
            let rgb = scale(mean, gain, 20.0);
            // most cells are fully covered, and a float a pixel costs
            if cov == 1.0 {
                canvas.stamp(corner, size, rgb, lit.iter().copied());
            } else {
                canvas.stamp(corner, size, rgb, lit.iter().map(|&(x, y, a)| (x, y, (f32::from(a) * cov) as u8)));
            }
        }
    }
}

/// The picture itself, fitted into the full cell area (`full` pixels) and cut to the canvas.
pub(crate) fn picture(source: &RgbaImage, canvas: Canvas, full: (u32, u32)) {
    let fit = Fit::contain(source.dimensions(), (full.0 as f32, full.1 as f32));
    let size = (fit.width.round() as u32, fit.height.round() as u32);
    let (ox, oy) = (fit.x.round() as usize, fit.y.round() as usize);
    // when the fit is the picture's own size, resize would only clone it
    let scaled;
    let source = if size == source.dimensions() && size.0 > 0 && size.1 > 0 {
        source
    } else {
        scaled = sample::resize(source, size.0, size.1);
        &scaled
    };
    let across = source.width() as usize * 4;
    if across == 0 || ox >= canvas.width {
        return;
    }
    let rows = canvas.buf.chunks_exact_mut(canvas.width * 4).skip(oy);
    for (to, from) in rows.zip(source.as_raw().chunks_exact(across)) {
        for (to, from) in to[ox * 4..].as_chunks_mut::<4>().0.iter_mut().zip(from.as_chunks().0) {
            if from[3] != 0 {
                *to = *from;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, Style, layer_size, render_samples_over, render_yuv420_layer};
    use image::Rgba;

    /// Noise over gradients, with every kind of alpha.
    fn test_samples(cols: usize, rows: usize, seed: u32) -> Samples {
        let (w, h) = (cols * PER_X, rows * PER_Y);
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        let picture = RgbaImage::from_fn(w as u32, h as u32, |i, j| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let a = match (i * 3 + j * 5) % 13 {
                0 => 0,
                1 => 24,
                2 => 128,
                3 => (x % 255) as u8,
                _ => 255,
            };
            let mix = |a: u32, b: u32, noise: u32| ((i * a + j * b + noise % 48) % 256) as u8;
            Rgba([mix(17, 5, x), mix(3, 29, x >> 8), mix(11, 7, x >> 16), a])
        });
        Samples::from_rgba(&picture, cols, rows, 0, 0)
    }

    /// `draw` and `reference` leave the same bytes on a layer full of junk.
    fn same(what: &str, (w, h): (u32, u32), reference: impl FnOnce(Canvas), draw: impl FnOnce(Canvas)) {
        let mut want = vec![0xA5u8; w as usize * h as usize * 4];
        let mut got = want.clone();
        reference(Canvas::new(&mut want, w, h));
        draw(Canvas::new(&mut got, w, h));
        assert!(want.iter().any(|&v| v != 0xA5), "{what} draws something");
        if let Some(at) = want.iter().zip(&got).position(|(a, b)| a != b) {
            panic!("{what}: first difference at byte {at} ({} vs {})", want[at], got[at]);
        }
    }

    /// (grid cells, cell, layer cells, gain)
    type Case = ((usize, usize), (u32, u32), (u32, u32), f32);

    #[test]
    fn braille_matches_the_elementwise_loop() {
        // odd and even cells, a one-pixel cell, clipped and oversized layers
        let cases: &[Case] = &[
            ((14, 8), (9, 20), (14, 8), 0.6),
            ((14, 8), (9, 20), (10, 5), 0.9),
            ((12, 7), (5, 11), (15, 9), 1.0),
            ((10, 6), (3, 4), (10, 6), 0.6),
            ((8, 5), (2, 3), (8, 5), 0.6),
            ((8, 5), (1, 1), (8, 5), 0.6),
            ((7, 4), (17, 23), (6, 4), 0.6),
            ((5, 3), (20, 40), (5, 3), 0.9),
            // too big to keep a dot's pixels
            ((2, 4), (400, 800), (1, 1), 0.6),
        ];
        for (i, &((cols, rows), cell, (lc, lr), gain)) in cases.iter().enumerate() {
            let s = test_samples(cols, rows, i as u32 + 11);
            let reference = |mut canvas: Canvas| {
                let (slot_w, slot_h) = (cell.0 as f32 / PER_X as f32, cell.1 as f32 / PER_Y as f32);
                let radius = 0.36 * slot_w.min(slot_h);
                for y in 0..s.height.min(canvas.height.div_ceil(cell.1 as usize) * PER_Y) {
                    for x in 0..s.width {
                        let (c, cov) = s.at(x, y);
                        if cov <= 0.0 || s.luma[y * s.width + x] <= BAYER[y % 4][x % 4] {
                            continue;
                        }
                        let (mx, my) = ((x as f32 + 0.5) * slot_w, (y as f32 + 0.5) * slot_h);
                        let span = |m: f32| (m - radius - 1.0).max(0.0) as usize..=(m + radius + 1.0) as usize;
                        for py in span(my) {
                            for px in span(mx) {
                                let d = (px as f32 + 0.5 - mx).hypot(py as f32 + 0.5 - my);
                                let a = (radius - d + 0.5).clamp(0.0, 1.0) * cov;
                                if a > 0.0 {
                                    canvas.set(px, py, scale(c, gain, 0.0), (a * 255.0) as u8);
                                }
                            }
                        }
                    }
                }
            };
            same(&format!("braille case {i}"), (lc * cell.0, lr * cell.1), reference, |canvas| braille(&s, canvas, cell, gain));
        }
    }

    #[test]
    fn letters_match_the_glyph_loop() {
        let cases: &[Case] = &[
            ((12, 6), (10, 20), (12, 6), 0.55),
            ((12, 6), (10, 20), (8, 4), 0.55),
            ((11, 5), (9, 15), (13, 7), 1.0),
            ((9, 4), (5, 11), (9, 4), 0.55),
            ((6, 4), (3, 4), (7, 5), 0.8),
            ((5, 3), (1, 1), (5, 3), 0.55),
            ((8, 5), (21, 43), (8, 4), 0.55),
        ];
        for (i, &((cols, rows), cell, (lc, lr), gain)) in cases.iter().enumerate() {
            let s = test_samples(cols, rows, i as u32 + 31);
            let cells = Cells::new(&s);
            let reference = |mut canvas: Canvas| {
                let glyphs = atlas::glyphs(Atlas::Letters, cell.0, cell.1);
                let n = Atlas::Letters.len();
                for r in 0..canvas.height.div_ceil(cell.1 as usize).min(cells.rows) {
                    for c in 0..cells.cols {
                        let (m, cov) = cells.mean(c, r);
                        let index = ((cells.level(c, r) * n as f32) as usize).min(n - 1);
                        if cov <= 0.0 || index == 0 {
                            continue;
                        }
                        for (x, y, a) in glyphs[index].enumerate_pixels().filter(|p| p.2[0] > 0) {
                            let (x, y) = (c * cell.0 as usize + x as usize, r * cell.1 as usize + y as usize);
                            canvas.set(x, y, scale(m, gain, 20.0), (f32::from(a[0]) * cov) as u8);
                        }
                    }
                }
            };
            same(&format!("letters case {i}"), (lc * cell.0, lr * cell.1), reference, |canvas| letters(&cells, canvas, cell, gain));
        }
    }

    #[test]
    fn picture_matches_the_pixel_loop() {
        let source = RgbaImage::from_fn(31, 19, |x, y| {
            let a = match (x * 5 + y * 3) % 9 {
                0 => 0,
                1 => 17,
                2 => 128,
                _ => 255,
            };
            Rgba([(x * 8) as u8, (y * 13) as u8, ((x + y) * 5) as u8, a])
        });
        // (full area, layer): own size, scaled down and up, cut, tiny
        let cases = [((40, 30), (40, 30)), ((20, 15), (45, 35)), ((60, 40), (50, 30)), ((7, 5), (7, 5)), ((1, 1), (1, 1)), ((31, 19), (31, 19)), ((31, 19), (20, 15)), ((80, 80), (60, 40))];
        for (i, &(full, size)) in cases.iter().enumerate() {
            let reference = |mut canvas: Canvas| {
                let fit = Fit::contain(source.dimensions(), (full.0 as f32, full.1 as f32));
                let scaled = sample::resize(&source, fit.width.round() as u32, fit.height.round() as u32);
                let (ox, oy) = (fit.x.round() as usize, fit.y.round() as usize);
                for (x, y, p) in scaled.enumerate_pixels().filter(|p| p.2[3] > 0) {
                    canvas.set(ox + x as usize, oy + y as usize, [p[0], p[1], p[2]], p[3]);
                }
            };
            same(&format!("picture case {i}"), size, reference, |canvas| picture(&source, canvas, full));
        }
    }

    /// The library's colours go in whole numbers, others may not; both ways
    /// give [`mini_tone`].
    #[test]
    fn whole_tones_are_the_tones() {
        for (gain, lift) in [MINI_COLOUR, (1.3, 30.0), (1.2, 20.0)] {
            assert!(whole_tones(gain, lift).is_some(), "{gain} {lift}");
        }
        for (gain, lift) in [MINI_COLOUR, (1.3, 30.0), (1.2, 20.0), (1.4, 30.0), (0.0, 0.0), (2.5, 3.0), (1.0, 0.5), (-1.0, 9.0)] {
            if let Some(whole) = whole_tones(gain, lift) {
                for sum in 0..511 {
                    assert_eq!(whole_tone(sum, whole), mini_tone(sum, gain, lift), "{gain} {lift} {sum}");
                }
            }
        }
        assert_eq!(whole_tones(2.5, 3.0), None);
        assert_eq!(whole_tones(1.0, 0.5), None);
    }

    /// Video drawn band by band is what its samples draw.
    #[test]
    fn a_video_layer_equals_the_samples_layer() {
        let (cols, rows) = (23u16, 9u16);
        // picture size and place: whole grid, odd, offset, larger than the
        // grid, outside it, absurdly far
        let pictures = [(46, 36, 0, 0), (37, 23, 5, 7), (31, 20, 20, 30), (61, 50, 0, 0), (53, 41, 3, 1), (10, 10, 60, 0), (10, 10, 0, 50), (10, 10, 0, usize::MAX)];
        for cell in [(2, 4), (2, 5), (3, 8), (5, 13), (1, 4), (10, 20)] {
            for (i, &(w, h, left, top)) in pictures.iter().enumerate() {
                let len = crate::i420_len((w, h));
                let planes: Vec<u8> = (0..len as u32).map(|n| (n.wrapping_mul(2_654_435_761) >> (13 + n % 7)) as u8).collect();
                // too-short planes draw nothing
                for planes in [&planes[..], &planes[..len - 1]] {
                    for (layer_rows, premultiplied) in [(None, false), (Some(rows - 2), true)] {
                        let o = Options { layer_rows, premultiplied, ..Options::new(cols, rows, cell) };
                        let s = Samples::from_yuv420(planes, w, h, cols.into(), rows.into(), left, top);
                        let (lw, lh) = layer_size(&s, Style::Mini, &o).unwrap();
                        let mut want = vec![0u8; lw as usize * lh as usize * 4];
                        render_samples_over(&s, Style::Mini, &o, &mut want);
                        let mut got = vec![0xC3u8; want.len()];
                        assert!(render_yuv420_layer(planes, (w, h), (left, top), Style::Mini, &o, &mut got));
                        assert!(want == got, "cell {cell:?} picture {i} premultiplied {premultiplied}");
                    }
                }
            }
        }
    }
}
