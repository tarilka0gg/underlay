//! Bilinear resizing of I420 pictures: for a player that takes frames at the
//! video's own size and enlarges them here, which costs less than the
//! decoder's scaler and moves a quarter of the bytes through its pipe.

use crate::sample::also_avx2;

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
    // 8 spare: the shuffles read 8 values from each group's first
    let mut mixed = vec![0i16; w + 8];
    #[cfg(target_arch = "x86_64")]
    let groups = is_x86_feature_detected!("avx2").then(|| Groups::new(&across)).flatten();
    for (y, out) in dst.chunks_exact_mut(ow).take(oh).enumerate() {
        let (y0, f) = taps(y, oh, h);
        let y1 = (y0 + 1).min(h - 1);
        mix(&src[y0 * w..][..w], &src[y1 * w..][..w], (f / 2) as i16, &mut mixed);
        #[cfg(target_arch = "x86_64")]
        // SAFETY: groups are made only where the CPU has AVX2.
        let done = groups.as_ref().map_or(0, |g| unsafe { g.row(&mixed, out) });
        #[cfg(not(target_arch = "x86_64"))]
        let done = 0;
        for (d, &tap) in out[done..].iter_mut().zip(&across[done..]) {
            *d = between(&mixed, tap);
        }
    }
}

also_avx2! {
    /// Two rows mixed: `f` of 128 from the second.
    fn mix(a: &[u8], b: &[u8], f: i16, mixed: &mut [i16]) {
        for ((m, &p), &q) in mixed.iter_mut().zip(a).zip(b) {
            *m = i16::from(p) * (128 - f) + i16::from(q) * f;
        }
    }
}

/// One output sample: two neighbours of a mixed row, weighed.
#[inline]
fn between(mixed: &[i16], (x0, f): (u32, u32)) -> u8 {
    // SAFETY: `plane` makes every `x0` less than `w - 1`, or 0, and `mixed` is
    // `w + 8` long
    let (p, q) = unsafe { (*mixed.get_unchecked(x0 as usize), *mixed.get_unchecked(x0 as usize + 1)) };
    let (p, q) = (i32::from(p), i32::from(q));
    ((p * (256 - f as i32) + q * f as i32 + 16384) >> 15) as u8
}

/// The same across step 16 outputs at a time, four times as fast. When
/// enlarging, four outputs take their pairs from within 8 source values, so one
/// byte shuffle lines the pairs up and one multiply-add weighs them.
#[cfg(target_arch = "x86_64")]
struct Groups(Vec<Sixteen>);

/// For 16 outputs, four fours: first source value, shuffle, weights.
#[cfg(target_arch = "x86_64")]
struct Sixteen {
    start: [u32; 4],
    shuffle: [[u8; 16]; 4],
    weights: [[i16; 8]; 4],
}

#[cfg(target_arch = "x86_64")]
impl Groups {
    /// None when some four reach further than 8 values: shrinking.
    fn new(across: &[(u32, u32)]) -> Option<Groups> {
        let sixteen = |outputs: &[(u32, u32); 16]| {
            let mut s = Sixteen { start: [0; 4], shuffle: [[0; 16]; 4], weights: [[0; 8]; 4] };
            for (i, &(x0, f)) in outputs.iter().enumerate() {
                let (four, k) = (i / 4, i % 4);
                s.start[four] = outputs[4 * four].0;
                let at = x0.checked_sub(s.start[four]).filter(|&at| at < 7)? as u8;
                // the two bytes of value `at`, then of the next
                s.shuffle[four][4 * k..][..4].copy_from_slice(&[2 * at, 2 * at + 1, 2 * at + 2, 2 * at + 3]);
                s.weights[four][2 * k..][..2].copy_from_slice(&[(256 - f) as i16, f as i16]);
            }
            Some(s)
        };
        across.as_chunks::<16>().0.iter().map(sixteen).collect::<Option<_>>().map(Groups)
    }

    /// Writes 16 outputs at a time and returns how many it wrote.
    #[target_feature(enable = "avx2")]
    fn row(&self, mixed: &[i16], out: &mut [u8]) -> usize {
        use std::arch::x86_64::*;
        for (s, out) in self.0.iter().zip(out.as_chunks_mut::<16>().0) {
            // two fours a register, one in each half
            let two = |i: usize| {
                let eight = |i: usize| mixed[s.start[i] as usize..][..8].as_ptr().cast();
                // SAFETY: `eight` checks its 8 values; i + 1 < 4.
                unsafe {
                    let v = _mm256_loadu2_m128i(eight(i + 1), eight(i));
                    let pairs = _mm256_shuffle_epi8(v, _mm256_loadu_si256(s.shuffle[i..i + 2].as_ptr().cast()));
                    let sum = _mm256_madd_epi16(pairs, _mm256_loadu_si256(s.weights[i..i + 2].as_ptr().cast()));
                    _mm256_srai_epi32(_mm256_add_epi32(sum, _mm256_set1_epi32(16384)), 15)
                }
            };
            let bytes = _mm256_packus_epi16(_mm256_packs_epi32(two(0), two(2)), _mm256_setzero_si256());
            // packing works within halves: put the four fours back in order
            let bytes = _mm256_permutevar8x32_epi32(bytes, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7));
            // SAFETY: `out` is 16 bytes.
            unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), _mm256_castsi256_si128(bytes)) };
        }
        16 * self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_stays_flat_and_sizes_fit() {
        for (from, to) in [((854, 480), (1645, 832)), ((7, 5), (13, 9)), ((1, 1), (5, 3)), ((3, 3), (3, 3)), ((10, 10), (4, 3))] {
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
