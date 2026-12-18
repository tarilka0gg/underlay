//! The mini layer as it was drawn before it was sped up: the tests check the
//! fast version against it byte for byte.

use super::*;

/// Half-size letters, 2x2 per cell, picked by brightness; colour `gain * c + lift`.
/// An odd cell's spare column goes to the right letter and its spare row to
/// the lower one, so the letters cover the whole cell at every cell size.
/// Each row of cells is its own band of pixels, so big layers are drawn on
/// several threads.
pub(crate) fn mini_ref(s: &Samples, canvas: Canvas, cell: (u32, u32), gain: f32, lift: f32) {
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
        crate::layers::mini_glyphs(w, h, cell.0)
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
                            dst[o..o + 4].copy_from_slice(&[col[0], col[1], col[2], a]);
                        }
                    } else {
                        for &(o, a) in at {
                            let col = cols[(o / (cw * 4)).min(1)];
                            dst[o..o + 4].copy_from_slice(&[col[0], col[1], col[2], (f32::from(a) * cov) as u8]);
                        }
                    }
                } else {
                    // a letter cut by the layer's edge
                    for &(dx, dy, a) in &lit[half][right][index] {
                        let (px, py) = (ox + dx, oy + dy);
                        if px < cw && py < ch {
                            let i = (py * cw + px) * 4;
                            let col = cols[dy.min(1)];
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

/// Samples with smooth gradients, hard edges, dark areas, and (with `alpha`)
/// see-through and blank ones, as a picture's edges and margins make them.
fn test_samples(cols: usize, rows: usize, seed: u32, alpha: bool) -> Samples {
    let (w, h) = (cols * PER_X, rows * PER_Y);
    let mut x = seed.wrapping_mul(2_654_435_761) | 1;
    let mut noise = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    let picture = RgbaImage::from_fn(w as u32, h as u32, |i, j| {
        let (i, j) = (i as usize, j as usize);
        let n = noise();
        let ramp = (i * 255 / w.max(1)) as u8;
        let edge = (i / 5 + j / 3) % 4 == 0;
        let a = if !alpha { 255 } else if j < 3 || i < 2 { 0 } else if (i + j) % 7 == 0 { (n % 256) as u8 } else { 255 };
        let base = if edge { 0 } else { ramp };
        image::Rgba([base.saturating_add((n % 60) as u8), (n >> 8) as u8, ((j * 255) / h.max(1)) as u8, a])
    });
    Samples::from_rgba(&picture, cols, rows, 0, 0)
}

fn draw_both(s: &Samples, size: (u32, u32), cell: (u32, u32), gain: f32, lift: f32) -> (Vec<u8>, Vec<u8>) {
    let n = size.0 as usize * size.1 as usize * 4;
    let mut old = vec![0u8; n];
    mini_ref(s, Canvas::new(&mut old, size.0, size.1), cell, gain, lift);
    // drawn over an old picture (junk): mini writes every pixel
    let mut new = vec![0xA5u8; n];
    mini(s, Canvas::new(&mut new, size.0, size.1), cell, gain, lift, false);
    // premultiplied as it draws: the same as the RGBA layer premultiplied
    let mut premul = vec![0x5Au8; n];
    mini(s, Canvas::new(&mut premul, size.0, size.1), cell, gain, lift, true);
    let mut want = old.clone();
    premultiply(&mut want);
    if let Some(at) = want.iter().zip(&premul).position(|(a, b)| a != b) {
        panic!("premultiplied {size:?} {cell:?}: first difference at byte {at} ({} vs {})", want[at], premul[at]);
    }
    (old, new)
}

#[test]
fn premultiplied_is_the_reference_premultiplied() {
    // every colour and alpha: round(c * a / 255) and the BGRA byte order
    for a in 0..=255u32 {
        for c in 0..=255u32 {
            let rgb = c | (255 - c) << 8 | (c / 2) << 16;
            let want = |v: u32| (v * a + 127) / 255;
            let p = premultiplied(rgb, a).to_le_bytes();
            assert_eq!(p, [want(c / 2) as u8, want(255 - c) as u8, want(c) as u8, a as u8], "c {c} a {a}");
        }
    }
    // a whole layer: each pixel as above, in any alignment of the buffer
    let s = test_samples(60, 20, 41, true);
    let size = (60 * 9, 20 * 20);
    let mut layer = vec![0u8; size.0 * size.1 * 4 + 4];
    mini(&s, Canvas::new(&mut layer[1..], size.0 as u32, size.1 as u32), (9, 20), 1.4, 30.0, false);
    let want: Vec<u8> = layer[1..size.0 * size.1 * 4 + 1]
        .chunks_exact(4)
        .flat_map(|p| premultiplied(u32::from(p[0]) | u32::from(p[1]) << 8 | u32::from(p[2]) << 16, u32::from(p[3])).to_le_bytes())
        .collect();
    assert!(want.iter().any(|&v| v != 0));
    premultiply(&mut layer[1..size.0 * size.1 * 4 + 1]);
    assert!(layer[1..size.0 * size.1 * 4 + 1] == want[..]);
}

#[test]
fn fast_mini_draws_the_same_bytes() {
    // (cols, rows, cell, layer cols, layer rows, alpha): layers cut short,
    // odd cells, the 4x video grid, see-through samples
    type Case = (usize, usize, (u32, u32), u32, u32, bool);
    let cases: &[Case] = &[
        (848, 212, (2, 5), 848, 212, false),
        (848, 212, (2, 5), 848, 212, true),
        (60, 20, (9, 20), 60, 20, false),
        (60, 20, (9, 20), 60, 20, true),
        (61, 21, (7, 15), 61, 19, true),
        (40, 12, (3, 4), 39, 12, true),
        (33, 9, (1, 1), 33, 9, false),
        (33, 9, (2, 2), 30, 7, true),
        (17, 5, (11, 23), 17, 5, true),
        (424, 106, (4, 10), 424, 106, false),
        (100, 30, (5, 11), 100, 30, true),
        // a layer taller than the picture: blank rows below
        (40, 6, (2, 5), 40, 9, false),
    ];
    for (i, &(cols, rows, cell, lc, lr, alpha)) in cases.iter().enumerate() {
        let s = test_samples(cols, rows, i as u32 + 1, alpha);
        for (gain, lift) in [(1.4, 30.0), (1.3, 30.0), (1.2, 20.0), (3.0, 200.0)] {
            let (old, new) = draw_both(&s, (lc * cell.0, lr * cell.1), cell, gain, lift);
            assert!(old.iter().any(|&v| v != 0), "case {i} draws something");
            if let Some(at) = old.iter().zip(&new).position(|(a, b)| a != b) {
                panic!("case {i} gain {gain}: first difference at byte {at} (pixel {}, {} vs {})", at / 4, old[at], new[at]);
            }
        }
    }
}

/// `cargo test --release mini_time -- --ignored --nocapture`
#[test]
#[ignore]
fn mini_time() {
    let s = test_samples(848, 212, 7, false);
    let picture = s.to_image();
    let (cell, size) = ((2, 5), (848 * 2, 212 * 5));
    let mut buf = vec![0u8; size.0 as usize * size.1 as usize * 4];
    // process CPU time, so the threads' overhead counts
    let cpu = || {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let f: Vec<u64> = stat.rsplit(')').next().unwrap().split_whitespace().skip(11).take(2).map(|v| v.parse().unwrap()).collect();
        std::time::Duration::from_millis((f[0] + f[1]) * 10)
    };
    let threads: Option<usize> = std::env::var("MINI_THREADS").ok().map(|v| v.parse().unwrap());
    FORCE_THREADS.with(|t| t.set(threads));
    for round in 0..3 {
        let (c, n) = (cpu(), 200);
        for _ in 0..n {
            buf.fill(0);
            mini_ref(&s, Canvas::new(&mut buf, size.0, size.1), cell, 1.4, 30.0);
        }
        let old = (cpu() - c) / n;
        let c = cpu();
        for _ in 0..n {
            buf.fill(0);
            mini(&s, Canvas::new(&mut buf, size.0, size.1), cell, 1.4, 30.0, std::env::var("PREMUL").is_ok());
        }
        let now = (cpu() - c) / n;
        let c = cpu();
        for _ in 0..n {
            buf.fill(0);
            std::hint::black_box(&mut buf);
        }
        let zero = (cpu() - c) / n;
        let c = cpu();
        for _ in 0..n {
            std::hint::black_box(Samples::from_rgba(&picture, 848, 212, 0, 0));
        }
        eprintln!("round {round}: cpu a frame before {old:?}  now {now:?}  (zeroing alone {zero:?}; making the samples {:?})", (cpu() - c) / n);
    }
}

