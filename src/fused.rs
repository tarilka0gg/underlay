//! The mini layer of an I420 picture in one pass, without samples: the same
//! bytes as [`crate::Samples::from_yuv420`] followed by the mini layer, for
//! the common case (one pixel a letter, the picture's rows pairing up with the
//! letters' sample rows), with AVX2. The tables the two steps look up are
//! computed instead (exactly: see the notes by each), so nothing is gathered,
//! and the 11 MB of samples a 4x frame made are never written.

use crate::atlas;
use crate::sample::YuvTables;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// Letter rows of one band are at most this many pixels tall.
const MAX_ROWS: usize = 8;

pub(crate) struct Fused {
    /// [half][dy]: the alpha of each letter's pixel in that row (letter 0 blank)
    ink: [Vec<[u8; 16]>; 2],
    /// `by_sum[s] == min(255, (s * mul >> 16) + lift)` for every sum `s`
    mul: u16,
    lift: u16,
    /// band height, upper letter row height
    cell_h: usize,
    upper: usize,
}

impl Fused {
    /// For layer cells of `cell` pixels and the mini colour `gain` / `lift`;
    /// None when the fast path does not apply (the caller draws as before).
    pub(crate) fn new(cell: (u32, u32), gain: f32, lift: f32) -> Option<Fused> {
        // one pixel a letter: both letters of a cell are 1 px wide, so the
        // left and right letters are the same glyphs
        if cell.0 != 2 || cell.1 < 2 {
            return None;
        }
        let upper = (cell.1 / 2).max(1);
        let heights = [upper, cell.1 - upper];
        if heights.iter().any(|&h| h == 0 || h as usize > MAX_ROWS) {
            return None;
        }
        let ink = [0, 1].map(|half| {
            let glyphs = crate::layers::mini_glyphs(1, heights[half], 2);
            (0..heights[half] as usize)
                .map(|dy| {
                    let mut row = [0u8; 16];
                    for (i, g) in glyphs.iter().enumerate().skip(1) {
                        row[i] = g.as_raw().get(dy).copied().unwrap_or(0);
                    }
                    row
                })
                .collect::<Vec<_>>()
        });
        let glyphs_fit = [0, 1].into_iter().all(|half| {
            crate::layers::mini_glyphs(1, heights[half], 2).iter().all(|g| (g.width(), g.height()) == (1, heights[half]))
        });
        if !glyphs_fit || lift.fract() != 0.0 || !(0.0..=255.0).contains(&lift) {
            return None;
        }
        // the mini colour as integer arithmetic: a multiplier that gives
        // every entry of its table
        let by_sum = |s: u32| ((s as f32 * 0.5) * gain + lift).clamp(0.0, 255.0) as u8;
        let li = lift as u32;
        let guess = (f64::from(gain) * 32768.0).round() as u32;
        let mul = (guess.saturating_sub(16)..guess + 16)
            .find(|&a| a < 65536 && (0..511u32).all(|s| (((s * a) >> 16) + li).min(255) as u8 == by_sum(s)))?;
        Some(Fused { ink, mul: mul as u16, lift: li as u16, cell_h: cell.1 as usize, upper: upper as usize })
    }

    /// What it draws with, for another program to draw the same.
    pub(crate) fn recipe(&self, width: u32, height: u32, bands: u32) -> crate::Recipe {
        let mut ink = [[[0u8; 16]; MAX_ROWS]; 2];
        for (to, from) in ink.iter_mut().zip(&self.ink) {
            to[..from.len()].copy_from_slice(from);
        }
        crate::Recipe {
            width,
            height,
            bands,
            cell_h: self.cell_h as u32,
            upper: self.upper as u32,
            mul: self.mul.into(),
            lift: self.lift.into(),
            ink,
        }
    }

    /// Draws the layer (`width` = 2 x cols pixels, `bands` bands of
    /// `cell_h` rows, then `below` blank rows) of a `w` x `h` I420 picture at
    /// (`left`, `top`) in a grid of `grid` samples. Writes every pixel.
    /// False when it cannot (no AVX2, or rows that do not pair up).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &self,
        planes: &[u8],
        (w, h): (usize, usize),
        (left, top): (usize, usize),
        grid: (usize, usize),
        layer: &mut [u8],
        bands: usize,
        premul: bool,
    ) -> bool {
        let width = grid.0;
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let across = w.min(grid.0.saturating_sub(left));
        let down = h.min(grid.1.saturating_sub(top));
        // a letter's two samples are one picture row pair (one chroma row)
        if top % 2 != 0 || down % 2 != 0 || planes.len() < w * h + 2 * cw * ch || bands * 4 > grid.1 {
            return false;
        }
        if layer.len() < width * bands * self.cell_h * 4 {
            return false;
        }
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 is there; the sizes are checked above and in draw_avx2.
            unsafe { self.draw_avx2(planes, (w, h), (left, top, across, down), width, layer, bands, premul) };
            return true;
        }
        let _ = (premul, left, across);
        false
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_avx2(
        &self,
        planes: &[u8],
        (w, h): (usize, usize),
        (left, top, across, down): (usize, usize, usize, usize),
        width: usize,
        layer: &mut [u8],
        bands: usize,
        premul: bool,
    ) {
        let cw = w.div_ceil(2);
        let (y_plane, chroma) = planes.split_at(w * h);
        let (u_plane, v_plane) = chroma.split_at(cw * h.div_ceil(2));
        let t = YuvTables::new();
        // one chroma row's red, green and blue terms per picture column (two
        // columns share each), padded to whole vectors
        let padded = across.div_ceil(16) * 16 + 16;
        let (mut cr, mut cg, mut cb) = (vec![0i32; padded], vec![0i32; padded], vec![0i32; padded]);
        // SAFETY (whole function): every pointer below is into a slice, at an
        // offset checked against its length where it is made.
        unsafe {
            // The tables' entries, computed: table = round_away(c * k) with k
            // = (coefficient * 65536) (x 65536 is exact in f32, so it is the
            // same product as the table's), luma's +32768 moved to chroma.
            let kc = _mm256_set1_ps(255.0f32 / 224.0);
            let c128 = _mm256_set1_ps(128.0);
            let ky = _mm256_set1_ps((255.0f32 / 219.0) * 65536.0);
            let c16 = _mm256_set1_ps(16.0);
            let (krv, kgu, kgv, kbu) = (
                _mm256_set1_ps(1.5748 * 65536.0),
                _mm256_set1_ps(-0.1873 * 65536.0),
                _mm256_set1_ps(-0.4681 * 65536.0),
                _mm256_set1_ps(1.8556 * 65536.0),
            );
            let sign = _mm256_set1_ps(-0.0);
            let half = _mm256_set1_ps(0.499_999_97);
            // f32::round (half away from zero), then to i32
            let rnd = |v: __m256| _mm256_cvttps_epi32(_mm256_add_ps(v, _mm256_or_ps(_mm256_and_ps(v, sign), half)));
            let bias = _mm256_set1_epi32(32768);
            let dup_lo = _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3);
            let dup_hi = _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7);
            let w_x = _mm256_set1_epi32(722 | 2126 << 16);
            let w_g = _mm256_set1_epi32(7152);
            let kl = _mm256_set1_ps(1.0 / (10_000.0 * 255.0));
            let half_letters = _mm256_set1_ps(0.5 * atlas::MINI_CHARS as f32);
            let top_letter = _mm256_set1_epi16(atlas::MINI_CHARS as i16 - 1);
            let hi80 = _mm256_set1_epi16(0x8000u16 as i16);
            let mul = _mm256_set1_epi16(self.mul as i16);
            let lift = _mm256_set1_epi16(self.lift as i16);
            let c255 = _mm256_set1_epi16(255);
            let c257 = _mm256_set1_epi16(257);
            let r128 = _mm256_set1_epi16(128);
            let zero = _mm256_setzero_si256();
            let tables: [Vec<__m256i>; 2] =
                [0, 1].map(|hf| self.ink[hf].iter().map(|r| _mm256_broadcastsi128_si256(_mm_loadu_si128(r.as_ptr().cast()))).collect());
            let stride = width * 4;
            let out = layer.as_mut_ptr();
            // letters two pixels high show each row's own sample
            let split = self.cell_h == 4;
            for ly in 0..bands * 2 {
                let (r, hf) = (ly / 2, ly % 2);
                let (oy, rows) = (r * self.cell_h + hf * self.upper, self.ink[hf].len());
                let line = |dy: usize| std::slice::from_raw_parts_mut(out.add((oy + dy) * stride), stride);
                // the letter's sample rows in the picture
                let py = (2 * ly).wrapping_sub(top);
                if 2 * ly < top || py >= down {
                    for dy in 0..rows {
                        line(dy).fill(0);
                    }
                    continue;
                }
                if across == 0 {
                    for dy in 0..rows {
                        line(dy).fill(0);
                    }
                    continue;
                }
                for dy in 0..rows {
                    line(dy)[..left * 4].fill(0);
                    line(dy)[(left + across) * 4..].fill(0);
                }
                // the chroma row: vectors while 8 whole chroma samples are
                // there, the tables for the rest
                let (us, vs) = (&u_plane[(py / 2) * cw..(py / 2) * cw + cw], &v_plane[(py / 2) * cw..(py / 2) * cw + cw]);
                let pairs = across.div_ceil(2);
                let mut x = 0;
                while x + 8 <= pairs {
                    let cvt = |p: *const u8| {
                        let v = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(p.cast())));
                        _mm256_mul_ps(_mm256_sub_ps(v, c128), kc)
                    };
                    let (u, v) = (cvt(us.as_ptr().add(x)), cvt(vs.as_ptr().add(x)));
                    let rr = _mm256_add_epi32(rnd(_mm256_mul_ps(v, krv)), bias);
                    let gg = _mm256_add_epi32(_mm256_add_epi32(rnd(_mm256_mul_ps(u, kgu)), rnd(_mm256_mul_ps(v, kgv))), bias);
                    let bb = _mm256_add_epi32(rnd(_mm256_mul_ps(u, kbu)), bias);
                    for (d, s) in [(cr.as_mut_ptr(), rr), (cg.as_mut_ptr(), gg), (cb.as_mut_ptr(), bb)] {
                        _mm256_storeu_si256(d.add(2 * x).cast(), _mm256_permutevar8x32_epi32(s, dup_lo));
                        _mm256_storeu_si256(d.add(2 * x + 8).cast(), _mm256_permutevar8x32_epi32(s, dup_hi));
                    }
                    x += 8;
                }
                for x in x..pairs {
                    let c = t.chroma(us[x], vs[x]);
                    for k in [2 * x, 2 * x + 1] {
                        (cr[k], cg[k], cb[k]) = (c[0] + 32768, c[1] + 32768, c[2] + 32768);
                    }
                }
                let (y0, y1) = (&y_plane[py * w..py * w + across], &y_plane[(py + 1) * w..(py + 1) * w + across]);
                let tabs = &tables[hf];
                // Sixteen columns at a time, each colour in 16-bit lanes of
                // its own. Packing two vectors leaves the columns in the
                // order 0-3 8-11 | 4-7 12-15, and unpacking a pair of such
                // vectors gives 0-7 and 8-15 back: nothing is permuted.
                let mut px = 0;
                while px < across {
                    let n = (across - px).min(16);
                    let mut pad0 = [0u8; 16];
                    let mut pad1 = [0u8; 16];
                    let (p0, p1) = if n == 16 {
                        (y0.as_ptr().add(px), y1.as_ptr().add(px))
                    } else {
                        pad0[..n].copy_from_slice(&y0[px..]);
                        pad1[..n].copy_from_slice(&y1[px..]);
                        (pad0.as_ptr(), pad1.as_ptr())
                    };
                    let term = |v: &[i32], at: usize| _mm256_loadu_si256(v.as_ptr().add(px + at).cast());
                    // one sample row: blue, green, red, and its luma
                    let row = |p: *const u8| {
                        let luma = |p: *const u8| {
                            let y = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(p.cast())));
                            rnd(_mm256_mul_ps(_mm256_sub_ps(y, c16), ky))
                        };
                        let (l0, l1) = (luma(p), luma(p.add(8)));
                        // clamped to 0..255, as the samples are
                        let channel = |v: &[i32]| {
                            let a = _mm256_srai_epi32(_mm256_add_epi32(l0, term(v, 0)), 16);
                            let b = _mm256_srai_epi32(_mm256_add_epi32(l1, term(v, 8)), 16);
                            _mm256_min_epi16(_mm256_packus_epi32(a, b), c255)
                        };
                        let (b, g, r) = (channel(&cb), channel(&cg), channel(&cr));
                        let sum = |br: __m256i, g: __m256i| {
                            _mm256_mul_ps(_mm256_cvtepi32_ps(_mm256_add_epi32(_mm256_madd_epi16(br, w_x), _mm256_madd_epi16(g, w_g))), kl)
                        };
                        let s0 = sum(_mm256_unpacklo_epi16(b, r), _mm256_unpacklo_epi16(g, zero));
                        let s1 = sum(_mm256_unpackhi_epi16(b, r), _mm256_unpackhi_epi16(g, zero));
                        ([b, g, r], [s0, s1])
                    };
                    let (ct, lt) = row(p0);
                    let (cb, lb) = row(p1);
                    // (twice the level times half the letters: both exact)
                    let letter = |k: usize| _mm256_cvttps_epi32(_mm256_mul_ps(_mm256_add_ps(lt[k], lb[k]), half_letters));
                    let letter = _mm256_min_epi16(_mm256_packs_epi32(letter(0), letter(1)), top_letter);
                    // pshufb index: the letter in the low byte, the high one zero
                    let idx = _mm256_or_si256(letter, hi80);
                    let colour = |a: __m256i, b: __m256i| _mm256_min_epi16(_mm256_add_epi16(_mm256_mulhi_epu16(_mm256_add_epi16(a, b), mul), lift), c255);
                    // the letter's colour, or with letters two pixels high
                    // each row's own sample (layers::mini's `split`)
                    let colours = |a: &[__m256i; 3], b: &[__m256i; 3]| [colour(a[0], b[0]), colour(a[1], b[1]), colour(a[2], b[2])];
                    let c0 = if split { colours(&ct, &ct) } else { colours(&ct, &cb) };
                    let c1 = if split { colours(&cb, &cb) } else { c0 };
                    for (dy, &tab) in tabs.iter().enumerate() {
                        let [b, g, r] = if dy == 0 { c0 } else { c1 };
                        let a = _mm256_shuffle_epi8(tab, idx);
                        let (lo, hi) = if premul {
                            // (c * a + 128) * 257 >> 16 is c * a / 255, rounded
                            let times = |c: __m256i| _mm256_mulhi_epu16(_mm256_add_epi16(_mm256_mullo_epi16(c, a), r128), c257);
                            let bg = _mm256_or_si256(times(b), _mm256_slli_epi16(times(g), 8));
                            let ra = _mm256_or_si256(times(r), _mm256_slli_epi16(a, 8));
                            (bg, ra)
                        } else {
                            // nothing where the letter has no ink
                            let ink = _mm256_cmpgt_epi16(a, zero);
                            let rg = _mm256_or_si256(r, _mm256_slli_epi16(g, 8));
                            let ba = _mm256_or_si256(b, _mm256_slli_epi16(a, 8));
                            (_mm256_and_si256(rg, ink), _mm256_and_si256(ba, ink))
                        };
                        let (p0, p1) = (_mm256_unpacklo_epi16(lo, hi), _mm256_unpackhi_epi16(lo, hi));
                        let at = out.add((oy + dy) * stride + (left + px) * 4);
                        if n == 16 {
                            _mm256_storeu_si256(at.cast(), p0);
                            _mm256_storeu_si256(at.add(32).cast(), p1);
                        } else {
                            let mut tail = [0u32; 16];
                            _mm256_storeu_si256(tail.as_mut_ptr().cast(), p0);
                            _mm256_storeu_si256(tail.as_mut_ptr().add(8).cast(), p1);
                            std::ptr::copy_nonoverlapping(tail.as_ptr().cast::<u8>(), at, n * 4);
                        }
                    }
                    px += 16;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Options, Samples, Style, layer_size, render_samples_over, render_yuv420_layer};

    fn planes(w: usize, h: usize, seed: u64, kind: u8) -> Vec<u8> {
        let n = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
        let mut s = seed | 1;
        (0..n)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                match kind {
                    // the extremes, mixed
                    0 => [0u8, 255, 16, 235, 240, 128][(s >> 20) as usize % 6],
                    // smooth, like video
                    1 => ((i % w) * 255 / w.max(1)) as u8 ^ ((s >> 30) as u8 & 7),
                    _ => (s >> 24) as u8,
                }
            })
            .collect()
    }

    #[test]
    fn one_pass_draws_the_same_bytes() {
        // (cols, rows, layer rows, cell, picture w, h, left, top)
        type Case = (u16, u16, u16, (u16, u16), usize, usize, usize, usize);
        let cases: &[Case] = &[
            (848, 208, 208, (2, 5), 1645, 832, 25, 0), // the T480, 480p 16:9
            (100, 30, 30, (2, 5), 200, 120, 0, 0),
            (100, 30, 30, (2, 5), 137, 64, 31, 28),   // odd width and left, letterboxed
            (100, 30, 30, (2, 5), 137, 64, 31, 27),   // odd top: the old path
            (100, 30, 30, (2, 5), 137, 63, 30, 28),   // odd height: the old path
            (100, 30, 22, (2, 5), 300, 200, 7, 4),    // cut on the right and below
            (100, 30, 30, (2, 4), 201, 118, 0, 2),
            (100, 30, 30, (2, 6), 9, 120, 95, 0),
            (100, 30, 30, (2, 3), 3, 2, 198, 118),    // tiny, in the corner
            (40, 12, 12, (2, 9), 80, 48, 0, 0),
            (60, 20, 20, (9, 20), 120, 80, 0, 0),     // two pixels a letter: the old path
            (50, 10, 10, (2, 5), 100, 40, 120, 0),    // wholly outside
        ];
        for (i, &(cols, rows, lrows, cell, w, h, left, top)) in cases.iter().enumerate() {
            for kind in 0..3 {
                for premul in [false, true] {
                    let mut o = Options::new(cols, rows, cell);
                    o.layer_rows = Some(lrows);
                    o.premultiplied = premul;
                    let p = planes(w, h, i as u64 * 7 + u64::from(kind) + 1, kind);
                    let s = Samples::from_yuv420(&p, w as u32, h as u32, usize::from(cols), usize::from(rows), left, top);
                    let (lw, lh) = layer_size(&s, Style::Mini, &o).unwrap();
                    let n = lw as usize * lh as usize * 4;
                    let mut want = vec![0u8; n];
                    render_samples_over(&s, Style::Mini, &o, &mut want);
                    let mut got = vec![0xC3u8; n];
                    assert!(render_yuv420_layer(&p, (w as u32, h as u32), (left, top), Style::Mini, &o, &mut got));
                    if let Some(at) = want.iter().zip(&got).position(|(a, b)| a != b) {
                        panic!("case {i} kind {kind} premul {premul}: byte {at} (pixel {}, row {}) {} vs {}", at / 4 % lw as usize, at / 4 / lw as usize, want[at], got[at]);
                    }
                }
            }
        }
    }

    /// Every luma with every pair of chroma values: sums that lie on the edge
    /// between two colours are too rare for random pictures to meet.
    #[test]
    fn one_pass_draws_every_colour_the_same() {
        let (w, h) = (512usize, 512usize);
        // a chroma sample's four pixels have the same luma: 256 pictures
        for luma in 0..=255u8 {
            let mut p = vec![luma; w * h + 2 * 256 * 256];
            for v in 0..256 {
                for u in 0..256 {
                    p[w * h + v * 256 + u] = u as u8;
                    p[w * h + 256 * 256 + v * 256 + u] = v as u8;
                }
            }
            let mut o = Options::new(256, 128, (2, 4));
            o.premultiplied = luma % 2 == 0;
            let s = Samples::from_yuv420(&p, w as u32, h as u32, 256, 128, 0, 0);
            let (lw, lh) = layer_size(&s, Style::Mini, &o).unwrap();
            let mut want = vec![0u8; lw as usize * lh as usize * 4];
            render_samples_over(&s, Style::Mini, &o, &mut want);
            let mut got = vec![0xC3u8; want.len()];
            assert!(render_yuv420_layer(&p, (w as u32, h as u32), (0, 0), Style::Mini, &o, &mut got));
            assert!(want == got, "luma {luma}");
        }
    }

    #[test]
    fn the_common_case_takes_the_one_pass() {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            let f = super::Fused::new((2, 5), crate::layers::MINI_COLOUR.0, crate::layers::MINI_COLOUR.1).expect("4x cells");
            let (w, h) = (1645, 832);
            let p = planes(w, h, 3, 1);
            let mut layer = vec![0u8; 1696 * 1040 * 4];
            assert!(f.draw(&p, (w, h), (25, 0), (1696, 832), &mut layer, 208, true));
        }
    }
}

/// `FRAME=<1696x832 I420 file> cargo test --release one_pass_time -- --ignored --nocapture`
#[cfg(test)]
#[test]
#[ignore]
fn one_pass_time() {
    use crate::{Options, Samples, Style, render_samples_over, render_yuv420_layer};
    let Ok(path) = std::env::var("FRAME") else { return };
    let p = std::fs::read(path).unwrap();
    let mut o = Options::new(848, 208, (2, 5));
    o.premultiplied = true;
    let mut layer = vec![0u8; 1696 * 1040 * 4];
    let cpu = || {
        let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
        let f: Vec<u64> = stat.rsplit(')').next().unwrap().split_whitespace().skip(11).take(2).map(|v| v.parse().unwrap()).collect();
        (f[0] + f[1]) as f64 * 10.0
    };
    for _ in 0..2 {
        let (t, c) = (std::time::Instant::now(), cpu());
        for _ in 0..100 {
            let s = Samples::from_yuv420(&p, 1696, 832, 848, 208, 0, 0);
            crate::layers::mini_threads_one(|| render_samples_over(&s, Style::Mini, &o, &mut layer));
        }
        let two = (t.elapsed().as_secs_f64() * 10.0, (cpu() - c) / 100.0);
        let (t, c) = (std::time::Instant::now(), cpu());
        for _ in 0..100 {
            render_yuv420_layer(&p, (1696, 832), (0, 0), Style::Mini, &o, &mut layer);
        }
        let one = (t.elapsed().as_secs_f64() * 10.0, (cpu() - c) / 100.0);
        eprintln!("two steps {:.2} ms (cpu {:.2} ms)   one pass {:.2} ms (cpu {:.2} ms)", two.0, two.1, one.0, one.1);
    }
}
