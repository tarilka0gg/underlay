//! Bilinear resizing of I420 pictures: for a player that takes frames at the
//! video's own size and enlarges them here, which costs less than the
//! decoder's scaler and moves a quarter of the bytes through its pipe.

/// Bytes of one I420 picture of `w` x `h`.
pub fn i420_len((w, h): (u32, u32)) -> usize {
    let (w, h) = (w as usize, h as usize);
    w * h + 2 * w.div_ceil(2) * h.div_ceil(2)
}

/// Resize the I420 picture `src` (`from` pixels) to `to` pixels into `out`
/// (resized to fit), bilinear with pixel centres aligned. False (and `out`
/// left as it was) when `src` is too short for `from` or a size is zero.
pub fn resize_yuv420(src: &[u8], from: (u32, u32), to: (u32, u32), out: &mut Vec<u8>) -> bool {
    if from.0 == 0 || from.1 == 0 || to.0 == 0 || to.1 == 0 || src.len() < i420_len(from) {
        return false;
    }
    out.resize(i420_len(to), 0);
    let (w, h) = (from.0 as usize, from.1 as usize);
    let (ow, oh) = (to.0 as usize, to.1 as usize);
    let (cw, ch, ocw, och) = (w.div_ceil(2), h.div_ceil(2), ow.div_ceil(2), oh.div_ceil(2));
    let (sy, sc) = src.split_at(w * h);
    let (su, sv) = sc.split_at(cw * ch);
    let (dy, dc) = out.split_at_mut(ow * oh);
    let (du, dv) = dc.split_at_mut(ocw * och);
    plane(sy, (w, h), dy, (ow, oh));
    plane(&su[..cw * ch], (cw, ch), du, (ocw, och));
    plane(&sv[..cw * ch], (cw, ch), dv, (ocw, och));
    true
}

/// Where output position `i` of `n` samples from `len` source samples: the
/// first source sample and the weight (of 256) of the next.
fn taps(i: usize, n: usize, len: usize) -> (usize, u32) {
    let s = ((i as f32 + 0.5) * len as f32 / n as f32 - 0.5).max(0.0);
    let i0 = (s as usize).min(len - 1);
    if i0 + 1 >= len {
        return (i0, 0);
    }
    (i0, ((s - i0 as f32) * 256.0) as u32)
}

/// One plane: each output row is its two source rows mixed (x 128, so a
/// value fits a signed 16-bit lane), then sampled across (weights of 256).
fn plane(src: &[u8], (w, h): (usize, usize), dst: &mut [u8], (ow, oh): (usize, usize)) {
    // the first source sample of each output one and the next's weight; at
    // the right edge the last sample at full weight
    let across: Vec<(u32, u32)> = (0..ow)
        .map(|x| {
            let (x0, f) = taps(x, ow, w);
            if x0 + 1 >= w { (w.saturating_sub(2) as u32, if w >= 2 { 256 } else { 0 }) } else { (x0 as u32, f) }
        })
        .collect();
    // 16 spare lanes: the vector path reads 8 at a time from each group's start
    let mut mixed = vec![0i16; w + 16];
    #[cfg(target_arch = "x86_64")]
    let groups = (is_x86_feature_detected!("avx2")).then(|| Groups::new(&across)).flatten();
    for y in 0..oh {
        let (y0, f) = taps(y, oh, h);
        let y1 = (y0 + 1).min(h - 1);
        let f = (f / 2) as i16;
        let (a, b) = (&src[y0 * w..y0 * w + w], &src[y1 * w..y1 * w + w]);
        for ((m, &p), &q) in mixed.iter_mut().zip(a).zip(b) {
            *m = i16::from(p) * (128 - f) + i16::from(q) * f;
        }
        let row = &mut dst[y * ow..y * ow + ow];
        #[cfg(target_arch = "x86_64")]
        if let Some(g) = &groups {
            // SAFETY: AVX2 is there (checked when the groups were made);
            // `mixed` has the spare lanes the groups read.
            unsafe { g.row(&mixed, row) };
            continue;
        }
        for (d, &(x0, f)) in row.iter_mut().zip(&across) {
            let (p, q) = (i32::from(mixed[x0 as usize]), i32::from(mixed[x0 as usize + 1]));
            *d = ((p * (256 - f as i32) + q * f as i32 + 16384) >> 15) as u8;
        }
    }
}

/// The across step four outputs at a time: the four take their (first,
/// next) source samples from within 8 of the group's first, so one byte
/// shuffle of those 8 lines the pairs up and one multiply-add weighs them.
/// Only for enlarging (or near it); None otherwise.
#[cfg(target_arch = "x86_64")]
struct Groups {
    /// per group: first source sample, shuffle, weights
    start: Vec<u32>,
    shuffle: Vec<[i8; 16]>,
    weights: Vec<[i16; 8]>,
    /// outputs in whole groups; the rest the plain way
    whole: usize,
    across: Vec<(u32, u32)>,
}

#[cfg(target_arch = "x86_64")]
impl Groups {
    fn new(across: &[(u32, u32)]) -> Option<Groups> {
        let whole = across.len() / 4 * 4;
        let (mut start, mut shuffle, mut weights) = (Vec::new(), Vec::new(), Vec::new());
        for g in across[..whole].chunks_exact(4) {
            let base = g[0].0;
            let mut sh = [0i8; 16];
            let mut wt = [0i16; 8];
            for (k, &(x0, f)) in g.iter().enumerate() {
                let at = x0.checked_sub(base)? as usize;
                if at + 1 >= 8 {
                    return None;
                }
                for (j, lane) in [at, at + 1].into_iter().enumerate() {
                    sh[4 * k + 2 * j] = (2 * lane) as i8;
                    sh[4 * k + 2 * j + 1] = (2 * lane + 1) as i8;
                }
                wt[2 * k] = (256 - f) as i16;
                wt[2 * k + 1] = f as i16;
            }
            start.push(base);
            shuffle.push(sh);
            weights.push(wt);
        }
        Some(Groups { start, shuffle, weights, whole, across: across.to_vec() })
    }

    #[target_feature(enable = "avx2")]
    unsafe fn row(&self, mixed: &[i16], out: &mut [u8]) {
        use std::arch::x86_64::*;
        // SAFETY: each group reads 8 lanes from its start, inside `mixed`
        // (its spare lanes); writes stay inside `out` (whole groups).
        unsafe {
            let round = _mm_set1_epi32(16384);
            let round8 = _mm256_set1_epi32(16384);
            // groups g and g + 1 in one register (one per 128-bit half), the
            // pairs' shuffles and weights next to each other in memory
            let pair = |g: usize| {
                let lo = _mm_loadu_si128(mixed.as_ptr().add(self.start[g] as usize).cast());
                let hi = _mm_loadu_si128(mixed.as_ptr().add(self.start[g + 1] as usize).cast());
                let v = _mm256_inserti128_si256(_mm256_castsi128_si256(lo), hi, 1);
                let pairs = _mm256_shuffle_epi8(v, _mm256_loadu_si256(self.shuffle.as_ptr().add(g).cast()));
                let sum = _mm256_madd_epi16(pairs, _mm256_loadu_si256(self.weights.as_ptr().add(g).cast()));
                _mm256_srai_epi32(_mm256_add_epi32(sum, round8), 15)
            };
            // in dwords after the packs: [g, g+2, -, - | g+1, g+3, -, -]
            let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
            let mut g = 0;
            while g + 4 <= self.start.len() {
                let (a, b) = (pair(g), pair(g + 2));
                let bytes = _mm256_packus_epi16(_mm256_packs_epi32(a, b), _mm256_setzero_si256());
                let bytes = _mm256_permutevar8x32_epi32(bytes, order);
                _mm_storeu_si128(out.as_mut_ptr().add(4 * g).cast(), _mm256_castsi256_si128(bytes));
                g += 4;
            }
            while g + 2 <= self.start.len() {
                let two = [g, g + 1].map(|g| {
                    let v = _mm_loadu_si128(mixed.as_ptr().add(self.start[g] as usize).cast());
                    let pairs = _mm_shuffle_epi8(v, _mm_loadu_si128(self.shuffle[g].as_ptr().cast()));
                    let sum = _mm_madd_epi16(pairs, _mm_loadu_si128(self.weights[g].as_ptr().cast()));
                    _mm_srai_epi32(_mm_add_epi32(sum, round), 15)
                });
                let bytes = _mm_packus_epi16(_mm_packs_epi32(two[0], two[1]), _mm_setzero_si128());
                _mm_storel_epi64(out.as_mut_ptr().add(4 * g).cast(), bytes);
                g += 2;
            }
            for g in g..self.start.len() {
                for k in 0..4 {
                    let (x0, f) = self.across[4 * g + k];
                    let (p, q) = (i32::from(mixed[x0 as usize]), i32::from(mixed[x0 as usize + 1]));
                    out[4 * g + k] = ((p * (256 - f as i32) + q * f as i32 + 16384) >> 15) as u8;
                }
            }
        }
        for (x, &(x0, f)) in self.across.iter().enumerate().skip(self.whole) {
            let (p, q) = (i32::from(mixed[x0 as usize]), i32::from(mixed[x0 as usize + 1]));
            out[x] = ((p * (256 - f as i32) + q * f as i32 + 16384) >> 15) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_stays_flat_and_sizes_fit() {
        for (from, to) in [((854, 480), (1645, 832)), ((7, 5), (13, 9)), ((3, 3), (3, 3)), ((10, 10), (4, 3))] {
            let src = vec![77u8; i420_len(from)];
            let mut out = Vec::new();
            assert!(resize_yuv420(&src, from, to, &mut out));
            assert_eq!(out.len(), i420_len(to));
            assert!(out.iter().all(|&v| v == 77), "{from:?} -> {to:?}");
        }
        assert!(!resize_yuv420(&[0u8; 10], (854, 480), (10, 10), &mut Vec::new()));
    }

    #[test]
    fn vectors_and_plain_loop_agree() {
        // the plain loop as written in `plane`, against whatever `plane` uses
        let mut sizes = vec![(97usize, 13usize, 190usize, 25usize)];
        for w in [2, 3, 7, 8, 9, 31] {
            for ow in [1, 2, 3, 4, 5, 8, 11, 15, 16, 17, 33, 100] {
                sizes.push((w, 3, ow, 4));
            }
        }
        for (w, h, ow, oh) in sizes {
            let src: Vec<u8> = (0..w * h).map(|i| (i * 7919 % 256) as u8).collect();
            let mut got = vec![0u8; ow * oh];
            plane(&src, (w, h), &mut got, (ow, oh));
            for y in 0..oh {
                let (y0, f) = taps(y, oh, h);
                let y1 = (y0 + 1).min(h - 1);
                let f = (f / 2) as i32;
                for x in 0..ow {
                    let (x0, fx) = taps(x, ow, w);
                    let (x0, fx) = if x0 + 1 >= w { (w - 2, 256) } else { (x0, fx as i32) };
                    let m = |x: usize| i32::from(src[y0 * w + x]) * (128 - f) + i32::from(src[y1 * w + x]) * f;
                    let want = ((m(x0) * (256 - fx) + m(x0 + 1) * fx + 16384) >> 15) as u8;
                    assert_eq!(got[y * ow + x], want, "{w}x{h} -> {ow}x{oh}: {x},{y}");
                }
            }
        }
    }

    #[test]
    fn same_size_is_a_copy_and_a_ramp_stays_a_ramp() {
        let from = (9, 4);
        let src: Vec<u8> = (0..i420_len(from)).map(|i| (i * 37 % 256) as u8).collect();
        let mut out = Vec::new();
        assert!(resize_yuv420(&src, from, from, &mut out));
        assert_eq!(out, src);
        // a ramp across: still rising, between its ends
        let (w, h) = (16usize, 2usize);
        let mut ramp = vec![128u8; i420_len((w as u32, h as u32))];
        for y in 0..h {
            for x in 0..w {
                ramp[y * w + x] = (x * 16) as u8;
            }
        }
        assert!(resize_yuv420(&ramp, (16, 2), (31, 2), &mut out));
        let row = &out[..31];
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "{row:?}");
        assert_eq!((row[0], row[30]), (0, 240));
    }
}

/// `cargo test --release resize_time -- --ignored --nocapture`
#[cfg(test)]
#[test]
#[ignore]
fn resize_time() {
    let from = (854, 480);
    let src: Vec<u8> = (0..i420_len(from)).map(|i| (i * 7 % 251) as u8).collect();
    let mut out = Vec::new();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        for _ in 0..100 {
            resize_yuv420(&src, from, (1645, 832), &mut out);
        }
        eprintln!("854x480 -> 1645x832: {:.3} ms", t.elapsed().as_secs_f64() * 10.0);
    }
}
