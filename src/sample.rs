//! The picture fitted into the cell grid and sampled at 2x4 points per cell (the
//! Braille resolution). Every style reads its colours from here.

use image::RgbaImage;
use std::ops::Range;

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

/// A function of plain loops, compiled a second time for AVX2 and run that way
/// where the CPU has it. Not FMA: it would round differently.
macro_rules! also_avx2 {
    ($(#[$doc:meta])* $see:vis fn $name:ident($($arg:ident: $type:ty),*) $body:block) => {
        $(#[$doc])*
        $see fn $name($($arg: $type),*) {
            #[inline(always)]
            fn plain($($arg: $type),*) $body
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                #[target_feature(enable = "avx2")]
                fn wide($($arg: $type),*) {
                    plain($($arg),*)
                }
                // SAFETY: the CPU has AVX2.
                return unsafe { wide($($arg),*) };
            }
            plain($($arg),*)
        }
    };
}
pub(crate) use also_avx2;

/// BT.709 TV-range YUV to sRGB in 16.16 fixed point: the chroma terms as
/// 256-entry tables, for code that goes a pixel at a time.
pub(crate) struct YuvTables {
    rv: [i32; 256],
    gu: [i32; 256],
    gv: [i32; 256],
    bu: [i32; 256],
}

/// `v * 65536`, to the nearest whole number, halves away from zero.
/// (`f32::round` and a checked `as` do not vectorize.)
#[inline(always)]
fn fixed(v: f32) -> i32 {
    let v = v * 65536.0;
    // SAFETY: callers pass a byte scaled by less than 4: finite, far inside i32.
    unsafe { (v + 0.499_999_97_f32.copysign(v)).to_int_unchecked() }
}

/// The luma term, with the half that makes the final shift round.
#[inline(always)]
fn luma_term(y: u8) -> i32 {
    fixed((f32::from(y) - 16.0) * (255.0 / 219.0)) + 32768
}

/// What (u, v) adds to red, green and blue.
#[inline(always)]
fn chroma_terms(u: u8, v: u8) -> [i32; 3] {
    let centred = |c: u8| (f32::from(c) - 128.0) * (255.0 / 224.0);
    let (u, v) = (centred(u), centred(v));
    [fixed(1.5748 * v), fixed(-0.1873 * u) + fixed(-0.4681 * v), fixed(1.8556 * u)]
}

impl YuvTables {
    pub(crate) fn new() -> YuvTables {
        YuvTables {
            rv: std::array::from_fn(|i| chroma_terms(128, i as u8)[0]),
            gu: std::array::from_fn(|i| chroma_terms(i as u8, 128)[1]),
            gv: std::array::from_fn(|i| chroma_terms(128, i as u8)[1]),
            bu: std::array::from_fn(|i| chroma_terms(i as u8, 128)[2]),
        }
    }

    /// The chroma terms of (u, v) for red, green and blue: shared by the two
    /// pixels of a 4:2:0 pair.
    #[inline]
    pub(crate) fn chroma(&self, u: u8, v: u8) -> [i32; 3] {
        let (u, v) = (usize::from(u), usize::from(v));
        [self.rv[v], self.gu[u] + self.gv[v], self.bu[u]]
    }
}

/// An I420 picture (BT.709, TV range) read a row at a time.
pub(crate) struct Yuv420<'a> {
    y: &'a [u8],
    u: &'a [u8],
    v: &'a [u8],
    width: usize,
}

impl<'a> Yuv420<'a> {
    /// None when `planes` is too short.
    pub(crate) fn new(planes: &'a [u8], width: usize, height: usize) -> Option<Yuv420<'a>> {
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        let planes = planes.get(..width * height + 2 * chroma)?;
        let (y, rest) = planes.split_at(width * height);
        let (u, v) = rest.split_at(chroma);
        Some(Yuv420 { y, u, v, width })
    }

    /// Row `y` of the picture from its left edge: colours and luma of its first `px.len()` pixels.
    pub(crate) fn row(&self, y: usize, px: &mut [[u8; 4]], luma: &mut [f32]) {
        yuv_row(self, y, px, luma);
    }
}

also_avx2! {
    fn yuv_row(picture: &Yuv420<'_>, y: usize, px: &mut [[u8; 4]], luma: &mut [f32]) {
        // a stretch at a time, so that each step below is a plain loop over
        // a small buffer on the stack
        const STRETCH: usize = 64;
        let chroma = (y / 2) * picture.width.div_ceil(2);
        let ys = picture.y[y * picture.width..][..px.len()].chunks(STRETCH);
        let us = picture.u[chroma..][..px.len().div_ceil(2)].chunks(STRETCH / 2);
        let vs = picture.v[chroma..][..px.len().div_ceil(2)].chunks(STRETCH / 2);
        let out = px.chunks_mut(STRETCH).zip(luma.chunks_mut(STRETCH));
        for ((((px, luma), ys), us), vs) in out.zip(ys).zip(us).zip(vs) {
            let (mut r, mut g, mut b) = ([0; STRETCH], [0; STRETCH], [0; STRETCH]);
            // two pixels share a chroma sample
            let twos = r.as_chunks_mut::<2>().0.iter_mut().zip(g.as_chunks_mut::<2>().0).zip(b.as_chunks_mut::<2>().0);
            for (((r, g), b), (&u, &v)) in twos.zip(us.iter().zip(vs)) {
                let c = chroma_terms(u, v);
                (*r, *g, *b) = ([c[0]; 2], [c[1]; 2], [c[2]; 2]);
            }
            let mut light = [0; STRETCH];
            for (l, &y) in light.iter_mut().zip(ys) {
                *l = luma_term(y);
            }
            for channel in [&mut r, &mut g, &mut b] {
                for (c, &l) in channel.iter_mut().zip(&light) {
                    *c = ((*c + l) >> 16).clamp(0, 255);
                }
            }
            for (((px, &r), &g), &b) in px.iter_mut().zip(&r).zip(&g).zip(&b) {
                *px = (r as u32 | (g as u32) << 8 | (b as u32) << 16 | 0xFF00_0000).to_le_bytes();
            }
            // `luma` with whole-number weights: one multiply in float
            for (((luma, &r), &g), &b) in luma.iter_mut().zip(&r).zip(&g).zip(&b) {
                *luma = (2126 * r + 7152 * g + 722 * b) as f32 * (1.0 / (10_000.0 * 255.0));
            }
        }
    }
}

/// Resize with an area average when shrinking a lot (fast and alias-free), a
/// triangle filter otherwise. The same bytes as `image::imageops` gives, in a
/// fraction of its time and memory.
pub fn resize(picture: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let (width, height) = (width.max(1), height.max(1));
    if (width, height) == picture.dimensions() {
        return picture.clone();
    }
    // the colour under a transparent pixel (black, mostly) is not part of the
    // picture: averaged in as it is, it draws a dark line around a logo.
    // (Stretches of pixels are ANDed together to find one: that vectorizes.)
    let pixels = picture.as_raw().as_chunks::<4>().0;
    let see_through = pixels.chunks(256).any(|c| c.iter().fold(!0, |all, &p| all & u32::from_le_bytes(p)) >> 24 != 255);
    if !see_through {
        return scale(picture.as_raw(), picture.dimensions(), (width, height));
    }
    let colours = |pixels: &mut [u8], change: fn(u32, u32) -> u32| {
        for p in pixels.as_chunks_mut::<4>().0.iter_mut().filter(|p| p[3] > 0) {
            let a = u32::from(p[3]);
            for c in &mut p[..3] {
                *c = change(u32::from(*c), a).min(255) as u8;
            }
        }
    };
    let mut weighed = picture.as_raw().clone();
    // a clear pixel has no colour left
    weighed.as_chunks_mut::<4>().0.iter_mut().filter(|p| p[3] == 0).for_each(|p| *p = [0; 4]);
    colours(&mut weighed, |c, a| (c * a + 127) / 255);
    let mut small = scale(&weighed, picture.dimensions(), (width, height));
    colours(&mut small, |c, a| (c * 255 + a / 2) / a);
    small
}

fn scale(raw: &[u8], (w, h): (u32, u32), (width, height): (u32, u32)) -> RgbaImage {
    let mut out = RgbaImage::new(width, height);
    if w == 0 || h == 0 {
        return out;
    }
    let (from, to) = ((w as usize, h as usize), (width as usize, height as usize));
    if w >= width.saturating_mul(2) && h >= height.saturating_mul(2) {
        thumbnail(raw, from, to, &mut out);
    } else {
        triangle(raw, from, to, &mut out);
    }
    out
}

/// The source pixels `imageops::thumbnail` averages for each output one along
/// an axis, when shrinking at least 2x.
fn blocks(to: usize, from: usize) -> impl Iterator<Item = Range<usize>> {
    let ratio = from as f32 / to as f32;
    (0..to).map(move |i| {
        let start = i as f32 * ratio;
        let first = (start.ceil() as usize).min(from - 1);
        first..((start + ratio).ceil() as usize).clamp(first, from)
    })
}

also_avx2! {
    /// Each column of `rows` summed into `sums`. In 16 bits, twice as fast,
    /// as long as they hold: 257 rows.
    fn add_columns(rows: &[u8], narrow: &mut [u16], sums: &mut [u32]) {
        sums.fill(0);
        for rows in rows.chunks(sums.len() * 257) {
            narrow.fill(0);
            for row in rows.chunks_exact(sums.len()) {
                for (sum, &byte) in narrow.iter_mut().zip(row) {
                    *sum += u16::from(byte);
                }
            }
            for (sum, &part) in sums.iter_mut().zip(narrow.iter()) {
                *sum += u32::from(part);
            }
        }
    }
}

/// `imageops::thumbnail`: the rounded mean of each output pixel's block.
fn thumbnail(raw: &[u8], (w, h): (usize, usize), (nw, nh): (usize, usize), out: &mut [u8]) {
    let across: Vec<_> = blocks(nw, w).collect();
    // each source column summed over the rows of the block
    let (mut narrow, mut columns) = (vec![0u16; w * 4], vec![0u32; w * 4]);
    for (out, rows) in out.chunks_exact_mut(nw * 4).zip(blocks(nh, h)) {
        add_columns(&raw[rows.start * w * 4..rows.end * w * 4], &mut narrow, &mut columns);
        for (pixel, block) in out.as_chunks_mut::<4>().0.iter_mut().zip(&across) {
            let mut sum = [0u32; 4];
            for column in &columns.as_chunks::<4>().0[block.clone()] {
                for (sum, v) in sum.iter_mut().zip(column) {
                    *sum += v;
                }
            }
            let n = (block.len() * rows.len()).max(1) as u32;
            for (c, sum) in pixel.iter_mut().zip(sum) {
                *c = ((sum + n / 2) / n) as u8;
            }
        }
    }
}

/// For each output pixel along an axis: its first source pixel and the weights
/// of that one and those after it, computed exactly as the image crate does.
type Taps = Vec<(usize, Vec<f32>)>;

fn taps(to: usize, from: usize) -> Taps {
    let ratio = from as f32 / to as f32;
    let reach = ratio.max(1.0);
    (0..to)
        .map(|i| {
            let centre = (i as f32 + 0.5) * ratio;
            let first = ((centre - reach).floor() as i64).clamp(0, from as i64 - 1);
            let end = ((centre + reach).ceil() as i64).clamp(first + 1, from as i64);
            let mut weights: Vec<f32> =
                (first..end).map(|j| (1.0 - ((j as f32 - (centre - 0.5)) / reach).abs()).max(0.0)).collect();
            let sum = weights.iter().fold(0.0, |sum, w| sum + w);
            weights.iter_mut().for_each(|w| *w /= sum);
            (first as usize, weights)
        })
        .collect()
}

/// To the nearest whole number in 0..=255, halves up, in steps that vectorize
/// (`f32::round` does not).
#[inline(always)]
fn round(v: f32) -> u8 {
    // adding 2^23 leaves the nearest whole number (halves to even) in the low bits
    const SHIFT: f32 = 8_388_608.0;
    let v = v.clamp(0.0, 255.0);
    let even = v + SHIFT;
    (even.to_bits() + u32::from(v - (even - SHIFT) == 0.5)) as u8
}

also_avx2! {
    /// One output row: the source rows mixed into `mixed`, then that across.
    fn triangle_row(rows: &[u8], weights: &[f32], across: &Taps, mixed: &mut [f32], out: &mut [u8]) {
        mixed.fill(0.0);
        for (row, &weight) in rows.chunks_exact(mixed.len()).zip(weights) {
            for (m, &byte) in mixed.iter_mut().zip(row) {
                *m += f32::from(byte) * weight;
            }
        }
        let mixed = mixed.as_chunks::<4>().0;
        for (pixel, (first, weights)) in out.as_chunks_mut::<4>().0.iter_mut().zip(across) {
            let mut sum = [0.0f32; 4];
            for (source, &weight) in mixed[*first..].iter().zip(weights) {
                for (sum, &v) in sum.iter_mut().zip(source) {
                    *sum += v * weight;
                }
            }
            for (c, sum) in pixel.iter_mut().zip(sum) {
                *c = round(sum);
            }
        }
    }
}

/// `imageops::resize` with the triangle filter.
fn triangle(raw: &[u8], (w, h): (usize, usize), (nw, nh): (usize, usize), out: &mut [u8]) {
    let across = taps(nw, w);
    let mut mixed = vec![0.0; w * 4];
    for (out, (first, weights)) in out.chunks_exact_mut(nw * 4).zip(taps(nh, h)) {
        triangle_row(&raw[first * w * 4..], &weights, &across, &mut mixed, out);
    }
}

also_avx2! {
    /// A row of RGBA pixels as samples. [`Samples::new`] divides by 255 where
    /// [`Samples::from_rgba`] multiplies by 1/255, which rounds differently.
    fn rgba_row(rgba: &[u8], px: &mut [[u8; 4]], lum: &mut [f32], divide: bool) {
        for (px, rgba) in px.iter_mut().zip(rgba.as_chunks::<4>().0) {
            *px = *rgba;
        }
        for (lum, p) in lum.iter_mut().zip(px.iter()) {
            let v = luma([f32::from(p[0]), f32::from(p[1]), f32::from(p[2])]) * f32::from(p[3]);
            *lum = if divide { v / 255.0 } else { v * (1.0 / 255.0) };
        }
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
                let byte = |v: f32| v.clamp(0.0, 255.0).round() as u8;
                samples.px.push([byte(rgb[0]), byte(rgb[1]), byte(rgb[2]), byte(alpha * 255.0)]);
                samples.luma.push(luma(rgb) * alpha);
            }
        }
        samples
    }

    /// A `cols` x `rows` grid with a picture of `size` samples at `at` (left,
    /// top), cut at the grid's edges and blank around. `draw` fills one row of
    /// the picture's part, given the row's number in the picture.
    fn placed(
        cols: usize,
        rows: usize,
        at: (usize, usize),
        size: (usize, usize),
        mut draw: impl FnMut(usize, &mut [[u8; 4]], &mut [f32]),
    ) -> Samples {
        let (width, height) = (cols * PER_X, rows * PER_Y);
        // not zeroed: every sample is written below
        let mut samples = Samples {
            width,
            height,
            px: crate::pool::take_dirty(&crate::pool::PIXELS, width * height),
            luma: crate::pool::take_dirty(&crate::pool::FLOATS, width * height),
        };
        let (left, top) = (at.0.min(width), at.1.min(height));
        let end = left + size.0.min(width - left);
        let grid = samples.px.chunks_exact_mut(width.max(1)).zip(samples.luma.chunks_exact_mut(width.max(1)));
        for (y, (px, lum)) in grid.enumerate() {
            let inside = y >= top && y - top < size.1;
            let (from, to) = if inside { (left, end) } else { (0, 0) };
            px[..from].fill([0; 4]);
            px[to..].fill([0; 4]);
            lum[..from].fill(0.0);
            lum[to..].fill(0.0);
            if inside {
                draw(y - top, &mut px[from..to], &mut lum[from..to]);
            }
        }
        samples
    }

    /// Samples for a `cols` x `rows` grid with `picture` placed as it is, one
    /// pixel per sample, its top-left corner at sample (`left`, `top`); the
    /// rest stays empty. For video decoded straight at the grid's size: no
    /// resizing, much faster than [`Samples::from_fn`] for big grids.
    pub fn from_rgba(picture: &RgbaImage, cols: usize, rows: usize, left: usize, top: usize) -> Samples {
        let (w, h) = (picture.width() as usize, picture.height() as usize);
        Samples::placed(cols, rows, (left, top), (w, h), |y, px, lum| {
            rgba_row(&picture.as_raw()[y * w * 4..], px, lum, false);
        })
    }

    /// Like [`Samples::from_rgba`] for a planar YUV 4:2:0 picture (I420: the
    /// `width` x `height` luma plane, then the two chroma planes at half size,
    /// rounded up), BT.709 with TV range (16-235), as video decoders give it.
    /// A third of the bytes of RGBA to decode, pipe and keep.
    pub fn from_yuv420(planes: &[u8], width: u32, height: u32, cols: usize, rows: usize, left: usize, top: usize) -> Samples {
        let (w, h) = (width as usize, height as usize);
        let picture = Yuv420::new(planes, w, h);
        let size = if picture.is_some() { (w, h) } else { (0, 0) };
        Samples::placed(cols, rows, (left, top), size, |y, px, lum| {
            if let Some(picture) = &picture {
                picture.row(y, px, lum);
            }
        })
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
        let (cw, ch) = (f32::from(cell.0), f32::from(cell.1));
        let fit = Fit::contain(picture.dimensions(), (cols as f32 * cw, rows as f32 * ch));
        // one sample covers half a cell across and a quarter down
        let fw = ((fit.width / (cw / PER_X as f32)).round() as usize).max(1).min(width);
        let fh = ((fit.height / (ch / PER_Y as f32)).round() as usize).max(1).min(height);
        let small = resize(picture, fw as u32, fh as u32);
        let at = ((width - fw) / 2, (height - fh) / 2);
        Samples::placed(cols, rows, at, (fw, fh), |y, px, lum| {
            rgba_row(&small.as_raw()[y * small.width() as usize * 4..], px, lum, true);
        })
    }

    #[inline]
    pub fn at(&self, x: usize, y: usize) -> ([f32; 3], f32) {
        let i = y * self.width + x;
        let p = self.px[i];
        ([f32::from(p[0]), f32::from(p[1]), f32::from(p[2])], f32::from(p[3]) * (1.0 / 255.0))
    }

    /// Alpha-weighted mean colour and mean coverage of a block of samples.
    #[inline]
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

    fn noise(mut seed: u32) -> impl FnMut() -> u8 {
        move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        }
    }

    /// `resize` written with the image crate alone.
    fn with_the_image_crate(picture: &RgbaImage, width: u32, height: u32) -> RgbaImage {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == picture.dimensions() {
            return picture.clone();
        }
        let see_through = picture.pixels().any(|p| p[3] != 255);
        let mut weighed = picture.clone();
        for p in weighed.pixels_mut() {
            let a = u32::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
        let mut small = if picture.width() >= width * 2 && picture.height() >= height * 2 {
            image::imageops::thumbnail(&weighed, width, height)
        } else {
            image::imageops::resize(&weighed, width, height, image::imageops::FilterType::Triangle)
        };
        for p in small.pixels_mut().filter(|p| see_through && p[3] > 0) {
            let a = u32::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
        small
    }

    #[test]
    fn resize_matches_the_image_crate_byte_for_byte() {
        let mut next = noise(1);
        let mut cases = Vec::new();
        for (i, (w, h)) in [(1, 1), (5, 4), (9, 7), (16, 9), (23, 15), (32, 24), (48, 32), (63, 39)].into_iter().enumerate() {
            let targets = [(0, 0), (1, 1), (2, 2), (3, 5), (5, 7), (8, 8), (10, 12), (16, 9), (20, 15), (31, 17), (48, 32), (64, 48)];
            for to in targets.into_iter().chain([(w, h / 2), (w / 2, h), (w * 2, h * 2)]) {
                cases.push(((w, h), to, i % 2 != 0));
            }
        }
        // blocks of more rows than a narrow sum would hold
        cases.extend([((64, 600), (8, 1), false), ((300, 260), (1, 1), false)]);
        for ((w, h), (tw, th), see_through) in cases {
            let picture = RgbaImage::from_fn(w, h, |_, _| {
                let a = if see_through { next() } else { 255 };
                image::Rgba([next(), next(), next(), a])
            });
            let (got, want) = (resize(&picture, tw, th), with_the_image_crate(&picture, tw, th));
            assert!(got == want, "{w}x{h} -> {tw}x{th}, see-through {see_through}");
        }
    }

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
            assert!(small.pixels().any(|p| p[3] > 0 && p[3] < 255));
            for p in small.pixels().filter(|p| p[3] > 0) {
                assert_eq!([p[0], p[1], p[2]], [255; 3], "{from} -> {to}: alpha {}", p[3]);
            }
        }
    }

    #[test]
    fn from_yuv420_converts_bt709_tv_range() {
        // 3x2 picture (odd width: chroma planes 2x1), at (1, 0) in a 4x4 grid
        let mut planes = vec![235u8; 3 * 2]; // white luma
        planes[0] = 16; // black at (0, 0)
        planes.extend([128u8, 128]); // U: neutral
        planes.extend([128u8, 240]); // V: neutral left, full red right
        let s = Samples::from_yuv420(&planes, 3, 2, 2, 1, 1, 0);
        assert_eq!(s.at(0, 0).1, 0.0);
        assert_eq!(s.at(1, 0), ([0.0; 3], 1.0));
        assert_eq!(s.at(2, 1), ([255.0; 3], 1.0));
        // white luma with full V chroma: G = 255 - 0.4681 * 127.5, R and B clip
        assert_eq!(s.at(3, 0).0, [255.0, 195.0, 255.0]);
        assert_eq!(s.at(1, 2).1, 0.0, "below the picture");
    }

    /// One pixel, the way the tables give it.
    fn rgb(t: &YuvTables, y: u8, u: u8, v: u8) -> [u8; 3] {
        let l = luma_term(y);
        t.chroma(u, v).map(|c| ((l + c) >> 16).clamp(0, 255) as u8)
    }

    #[test]
    fn the_vector_friendly_roundings_are_round() {
        for i in -40_000..80_000 {
            let v = i as f32 / 256.0;
            assert_eq!(round(v), v.clamp(0.0, 255.0).round() as u8, "{v}");
        }
        let t = YuvTables::new();
        for i in 0..=255u8 {
            let fixed = |v: f32| (v * 65536.0).round() as i32;
            let c = (f32::from(i) - 128.0) * (255.0 / 224.0);
            assert_eq!(luma_term(i), fixed((f32::from(i) - 16.0) * (255.0 / 219.0)) + 32768);
            let want = [fixed(1.5748 * c), fixed(-0.1873 * c), fixed(-0.4681 * c), fixed(1.8556 * c)];
            let i = usize::from(i);
            assert_eq!([t.rv[i], t.gu[i], t.gv[i], t.bu[i]], want);
        }
    }

    #[test]
    fn from_yuv420_is_the_table_arithmetic() {
        let t = YuvTables::new();
        let mut next = noise(2);
        // odd sizes and ones past a stretch; at the corner, with margins, cut
        for (w, h) in [(7, 5), (17, 3), (64, 4), (133, 7)] {
            let (cw, ch) = (usize::div_ceil(w, 2), usize::div_ceil(h, 2));
            let planes: Vec<u8> = (0..w * h + 2 * cw * ch).map(|_| next()).collect();
            let (yp, rest) = planes.split_at(w * h);
            let (up, vp) = rest.split_at(cw * ch);
            let (cols, rows) = (w.div_ceil(2), h.div_ceil(4));
            for (cols, rows, left, top) in [(cols, rows, 0, 0), (cols + 2, rows + 2, 3, 2), (cols - 1, rows, 1, 1)] {
                let s = Samples::from_yuv420(&planes, w as u32, h as u32, cols, rows, left, top);
                for (i, (&px, &lum)) in s.px.iter().zip(&s.luma).enumerate() {
                    let (x, y) = ((i % s.width).wrapping_sub(left), (i / s.width).wrapping_sub(top));
                    if x >= w || y >= h {
                        assert_eq!((px, lum), ([0; 4], 0.0), "blank at {i}");
                        continue;
                    }
                    let chroma = (y / 2) * cw + x / 2;
                    let p = rgb(&t, yp[y * w + x], up[chroma], vp[chroma]);
                    let l = 2126 * u32::from(p[0]) + 7152 * u32::from(p[1]) + 722 * u32::from(p[2]);
                    assert_eq!(px, [p[0], p[1], p[2], 255], "pixel {x},{y} in {w}x{h}");
                    assert_eq!(lum.to_bits(), (l as f32 * (1.0 / (10_000.0 * 255.0))).to_bits(), "luma {x},{y}");
                }
            }
        }
        let short = Samples::from_yuv420(&[0; 5], 2, 2, 1, 1, 0, 0);
        assert!(short.px.iter().all(|p| *p == [0; 4]));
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
        let picture = RgbaImage::from_pixel(50, 50, image::Rgba([255; 4]));
        // 40x10 cells of 10x20 px: area 400x200, the square fits 200x200 in the middle.
        let s = Samples::new(&picture, 40, 10, (10, 20));
        assert_eq!((s.width, s.height), (80, 40));
        assert_eq!(s.at(0, 20).1, 0.0);
        assert_eq!(s.at(79, 20).1, 0.0);
        assert_eq!(s.at(40, 20).1, 1.0);
        // 200 px / 5 px per sample = 40 samples across
        assert_eq!(s.px.iter().filter(|p| p[3] > 0).count(), 40 * 40);
        assert!((s.luma[20 * 80 + 40] - 1.0).abs() < 1e-3);
        assert!(Samples::new(&picture, 0, 3, (10, 20)).px.is_empty());
    }

    #[test]
    fn a_reused_buffer_leaves_nothing_of_the_last_frame() {
        // big enough for the buffer pool (1 MiB+)
        let (cols, rows) = (256, 128);
        let full = RgbaImage::from_pixel(512, 512, image::Rgba([200; 4]));
        let small = RgbaImage::from_pixel(101, 57, image::Rgba([200; 4]));
        let planes = vec![128; 101 * 57 + 2 * 51 * 29];
        for frame in [
            &|| Samples::from_rgba(&small, cols, rows, 30, 40),
            &|| Samples::from_yuv420(&planes, 101, 57, cols, rows, 30, 40),
            &|| Samples::new(&small, cols, rows, (2, 4)),
        ] as [&dyn Fn() -> Samples; 3]
        {
            // a frame over the whole grid, then given back to the pool
            drop(Samples::from_rgba(&full, cols, rows, 0, 0));
            let s = frame();
            assert!(s.px.iter().any(|p| p[3] > 0));
            assert!(s.px.iter().any(|p| p[3] == 0));
            assert!(s.px.iter().zip(&s.luma).all(|(p, &l)| p[3] > 0 || (*p, l) == ([0; 4], 0.0)));
        }
    }
}
