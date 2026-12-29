//! The text layer: one character and colour per cell.

use crate::render::Cell;
use crate::sample::{PER_X, PER_Y, Samples, luma};

pub const RAMP: &[u8] = b" .:-=+*#%@";
/// Big letters sorted by ink; also the glyphs of the big-letter image layer.
pub const LETTERS: &[u8] = b" .:-=icoxzaeuvnsXZ0OQ8%#@";
pub const BAYER: [[f32; 4]; 4] = [
    [0.5 / 16.0, 8.5 / 16.0, 2.5 / 16.0, 10.5 / 16.0],
    [12.5 / 16.0, 4.5 / 16.0, 14.5 / 16.0, 6.5 / 16.0],
    [3.5 / 16.0, 11.5 / 16.0, 1.5 / 16.0, 9.5 / 16.0],
    [15.5 / 16.0, 7.5 / 16.0, 13.5 / 16.0, 5.5 / 16.0],
];
/// Samples in a cell, and the braille bit of each, row by row.
const DOTS: usize = PER_X * PER_Y;
const BIT: [u8; DOTS] = [0x01, 0x08, 0x02, 0x10, 0x04, 0x20, 0x40, 0x80];
/// Edge energy per cell above which a cell is an outline.
pub const EDGE_MIN: f32 = 0.08;

/// The samples of one cell, `[row][column]`.
type Block<T> = [[T; PER_X]; PER_Y];

fn block<T: Copy>(samples: &[T], width: usize, c: usize, r: usize) -> Block<T> {
    let (pairs, _) = samples.as_chunks::<PER_X>();
    std::array::from_fn(|y| pairs[(r * PER_Y + y) * (width / PER_X) + c])
}

/// Alpha-weighted colour and coverage of a cell or half a cell.
fn mean<const ROWS: usize>(samples: &[[[u8; 4]; PER_X]; ROWS]) -> ([f32; 3], f32) {
    let samples = samples.as_flattened();
    let count = samples.len() as f32;
    let mut sum = [0u16; 4];
    for p in samples {
        for k in 0..4 {
            sum[k] += u16::from(p[k]);
        }
    }
    // nearly every cell is solid, and whole numbers add up to the same bits
    if sum[3] == 255 * samples.len() as u16 {
        return ([sum[0], sum[1], sum[2]].map(|v| f32::from(v) / count), 1.0);
    }
    let (mut sum, mut weight) = ([0.0f32; 3], 0.0f32);
    for p in samples {
        let a = f32::from(p[3]) * (1.0 / 255.0);
        for k in 0..3 {
            sum[k] += f32::from(p[k]) * a;
        }
        weight += a;
    }
    if weight <= 0.0 {
        ([0.0; 3], 0.0)
    } else {
        (sum.map(|v| v / weight), weight / count)
    }
}

/// The braille code of the samples `lit` picks, and the summed colour of the
/// others and of those.
fn dots(px: &Block<[u8; 4]>, lit: impl Fn(usize) -> bool) -> (u8, [[u16; 3]; 2]) {
    let (mut code, mut sums) = (0, [[0; 3]; 2]);
    for (i, (p, bit)) in px.as_flattened().iter().zip(BIT).enumerate() {
        let on = lit(i);
        code |= if on { bit } else { 0 };
        let sum = &mut sums[usize::from(on)];
        for k in 0..3 {
            sum[k] += u16::from(p[k]);
        }
    }
    (code, sums)
}

fn braille(code: u8) -> char {
    char::from_u32(0x2800 + u32::from(code)).unwrap_or(' ')
}

/// The mean colour of `count` summed samples; black for none.
fn average(sum: [u16; 3], count: u32) -> [f32; 3] {
    sum.map(|v| f32::from(v) / count.max(1) as f32)
}

fn rgb(c: [f32; 3]) -> [u8; 3] {
    // `as` already stops at 0 and 255
    c.map(|v| v as u8)
}

/// Scale a colour so its brightest channel is `peak`.
fn bright(c: [f32; 3], peak: f32) -> [f32; 3] {
    let max = c[0].max(c[1]).max(c[2]).max(1.0);
    c.map(|v| v * peak / max)
}

fn pick(ramp: &[u8], level: f32) -> char {
    char::from(ramp[((level * ramp.len() as f32) as usize).min(ramp.len() - 1)])
}

fn ramp((m, coverage): ([f32; 3], f32)) -> Cell {
    Cell::fg(pick(RAMP, luma(m) * coverage), rgb(m))
}

fn outline(ch: char, m: [f32; 3]) -> Cell {
    Cell::fg(ch, rgb(bright(m, 255.0).map(|v| v * 0.6 + 110.0)))
}

pub struct Cells<'a> {
    s: &'a Samples,
    pub cols: usize,
    pub rows: usize,
    mean: Vec<([f32; 3], f32)>,
}

impl<'a> Cells<'a> {
    pub fn new(s: &'a Samples) -> Cells<'a> {
        let (cols, rows) = (s.width / PER_X, s.height / PER_Y);
        let mut means = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            for c in 0..cols {
                means.push(mean(&block(&s.px, s.width, c, r)));
            }
        }
        Cells {
            s,
            cols,
            rows,
            mean: means,
        }
    }

    pub fn mean(&self, c: usize, r: usize) -> ([f32; 3], f32) {
        self.mean[r * self.cols + c]
    }

    /// Brightness of a cell, 0..1, transparent counts as dark.
    pub fn level(&self, c: usize, r: usize) -> f32 {
        let (m, a) = self.mean(c, r);
        luma(m) * a
    }

    /// `draw(column, row, mean)` for every cell with something in it.
    fn map(&self, mut draw: impl FnMut(usize, usize, ([f32; 3], f32)) -> Cell) -> Vec<Cell> {
        let mut out = Vec::with_capacity(self.mean.len());
        for (r, row) in self.mean.chunks_exact(self.cols.max(1)).enumerate() {
            for (c, &mean) in row.iter().enumerate() {
                out.push(if mean.1 <= 0.0 {
                    Cell::BLANK
                } else {
                    draw(c, r, mean)
                });
            }
        }
        out
    }

    pub fn ascii(&self) -> Vec<Cell> {
        self.map(|_, _, mean| ramp(mean))
    }

    /// Letters for the layered styles: brighter so they read over the layer.
    pub fn letters(&self) -> Vec<Cell> {
        self.map(|_, _, (m, coverage)| {
            let colour = rgb(m.map(|v| v * 1.5 + 60.0));
            Cell::fg(pick(LETTERS, luma(m) * coverage), colour)
        })
    }

    /// Outline characters; other cells get the ramp (`fill`) or stay empty.
    pub fn edges(&self, fill: bool) -> Vec<Cell> {
        let edges = self.tensors();
        self.map(|c, r, mean| match direction(edges[r * self.cols + c]) {
            Some(ch) => outline(ch, mean.0),
            None if fill => ramp(mean),
            None => Cell::BLANK,
        })
    }

    /// Dithered dots in the mean colour of the lit ones.
    fn braille_cell(&self, c: usize, r: usize, fallback: [f32; 3], peak: f32) -> Cell {
        let shade = block(&self.s.luma, self.s.width, c, r);
        let px = block(&self.s.px, self.s.width, c, r);
        // the dither pattern is two cells wide
        let left = c % 2 * PER_X;
        let shade = shade.as_flattened();
        let (code, [_, on]) = dots(&px, |i| shade[i] > BAYER[i / PER_X][left + i % PER_X]);
        let count = code.count_ones();
        let colour = if count > 0 {
            average(on, count)
        } else {
            fallback
        };
        Cell::fg(braille(code), rgb(bright(colour, peak)))
    }

    pub fn braille(&self, peak: f32) -> Vec<Cell> {
        self.map(|c, r, (m, _)| self.braille_cell(c, r, m, peak))
    }

    /// Outlines where there are any, braille elsewhere.
    pub fn mix(&self) -> Vec<Cell> {
        let edges = self.tensors();
        self.map(|c, r, (m, _)| match direction(edges[r * self.cols + c]) {
            Some(ch) => outline(ch, m),
            None => self.braille_cell(c, r, m, 200.0),
        })
    }

    /// Two colours a cell, shaped by braille dots; flat cells are just filled.
    pub fn hybrid(&self) -> Vec<Cell> {
        self.map(|c, r, (m, _)| {
            let shade = block(&self.s.luma, self.s.width, c, r);
            let flat = shade.as_flattened();
            let (lo, hi) = flat
                .iter()
                .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            if hi - lo < 0.07 {
                return Cell {
                    ch: ' ',
                    fg: None,
                    bg: Some(rgb(m)),
                };
            }
            let avg = flat.iter().sum::<f32>() / flat.len() as f32;
            let px = block(&self.s.px, self.s.width, c, r);
            let (code, [off, on]) = dots(&px, |i| flat[i] > avg);
            let lit = code.count_ones();
            Cell {
                ch: braille(code),
                fg: Some(rgb(average(on, lit))),
                bg: Some(rgb(average(off, DOTS as u32 - lit))),
            }
        })
    }

    /// Upper half blocks: two square pixels a cell.
    pub fn half(&self) -> Vec<Cell> {
        self.map(|c, r, _| {
            let [a, b, c, d] = block(&self.s.px, self.s.width, c, r);
            Cell {
                ch: '▀',
                fg: Some(rgb(mean(&[a, b]).0)),
                bg: Some(rgb(mean(&[c, d]).0)),
            }
        })
    }

    /// The structure tensor of every cell: xx, yy and xy of the luma gradient
    /// summed over its samples, which catches lines one sample wide too.
    fn tensors(&self) -> Vec<[f32; 3]> {
        let (width, height) = (self.s.width, self.s.height);
        let mut tensors = vec![[0.0f32; 3]; self.mean.len()];
        if tensors.is_empty() {
            return tensors;
        }
        let row = |y: usize| &self.s.luma[y.min(height - 1) * width..][..width];
        // central differences, one-sided where the picture ends
        let mut across = vec![0.0; width];
        for y in 0..height {
            let line = row(y);
            for (g, near) in across[1..].iter_mut().zip(line.windows(3)) {
                *g = (near[2] - near[0]) * 0.5;
            }
            across[0] = line[1] - line[0];
            across[width - 1] = line[width - 1] - line[width - 2];
            let step = if y == 0 || y == height - 1 {
                1.0
            } else {
                0.5
            };
            let (above, _) = row(y.saturating_sub(1)).as_chunks::<PER_X>();
            let (below, _) = row(y + 1).as_chunks::<PER_X>();
            let (across, _) = across.as_chunks::<PER_X>();
            let cells = &mut tensors[y / PER_Y * self.cols..][..self.cols];
            for (((t, gx), above), below) in cells.iter_mut().zip(across).zip(above).zip(below) {
                for x in 0..PER_X {
                    let gy = (below[x] - above[x]) * step;
                    t[0] += gx[x] * gx[x];
                    t[1] += gy * gy;
                    t[2] += gx[x] * gy;
                }
            }
        }
        tensors
    }
}

/// The outline character for a cell's structure tensor, if it has an edge.
fn direction([jxx, jyy, jxy]: [f32; 3]) -> Option<char> {
    let energy = jxx + jyy;
    if energy.is_nan() || energy <= EDGE_MIN {
        return None;
    }
    let coherence = ((jxx - jyy).powi(2) + 4.0 * jxy * jxy).sqrt() / (energy + 1e-9);
    if coherence < 0.3 {
        return Some('+');
    }
    // -90..=90 degrees, so this is rem_euclid(180) without the division
    let mut angle = (0.5 * (2.0 * jxy).atan2(jxx - jyy)).to_degrees();
    if angle < 0.0 {
        angle += 180.0;
    }
    Some(match angle {
        a if !(22.5..157.5).contains(&a) => '|',
        a if a < 67.5 => '/',
        a if a < 112.5 => '-',
        _ => '\\',
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn samples(picture: &RgbaImage, cols: usize, rows: usize) -> Samples {
        Samples::new(picture, cols, rows, (8, 16))
    }

    #[test]
    fn a_vertical_and_a_horizontal_edge_get_their_characters() {
        // left half black, right half white: a vertical line
        let vertical = RgbaImage::from_fn(64, 64, |x, _| {
            if x < 32 {
                Rgba([0, 0, 0, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let s = samples(&vertical, 16, 8);
        let row: String = Cells::new(&s).edges(false)[4 * 16..5 * 16]
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(row.contains('|'), "{row:?}");
        assert!(!row.contains('-'), "{row:?}");
        let horizontal = RgbaImage::from_fn(64, 64, |_, y| {
            if y < 32 {
                Rgba([0, 0, 0, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let s = samples(&horizontal, 16, 8);
        let cells = Cells::new(&s).edges(false);
        let column: String = (0..8).map(|r| cells[r * 16 + 8].ch).collect();
        assert!(column.contains('-'), "{column:?}");
    }

    #[test]
    fn white_fills_every_braille_dot_and_black_none() {
        let white = RgbaImage::from_pixel(32, 32, Rgba([255, 255, 255, 255]));
        let s = samples(&white, 8, 4);
        let middle = Cells::new(&s).braille(255.0)[2 * 8 + 4].ch;
        assert_eq!(middle, '⣿');
        let black = RgbaImage::from_pixel(32, 32, Rgba([0, 0, 0, 255]));
        let s = samples(&black, 8, 4);
        assert_eq!(Cells::new(&s).braille(255.0)[2 * 8 + 4].ch, '⠀');
    }

    #[test]
    fn transparent_cells_stay_blank_in_every_text_style() {
        let clear = RgbaImage::from_pixel(16, 16, Rgba([255, 0, 0, 0]));
        let s = samples(&clear, 4, 2);
        let cells = Cells::new(&s);
        for out in [
            cells.ascii(),
            cells.letters(),
            cells.edges(true),
            cells.braille(255.0),
            cells.mix(),
            cells.hybrid(),
            cells.half(),
        ] {
            assert!(out.iter().all(|c| *c == Cell::BLANK));
        }
    }

    /// Random colours and coverage, with smooth runs so there are outlines.
    fn noise(cols: usize, rows: usize, alpha: u32) -> Samples {
        let mut state = 7u32;
        let mut byte = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        Samples::from_fn(cols, rows, |x, y| {
            let random = [byte(), byte(), byte()].map(f32::from);
            let ramp = [x * 7 + y * 3, x * 2 + y * 11, x + y].map(|v| (v % 256) as f32);
            let cover = match alpha {
                0 => 1.0,
                1 => f32::from(byte()) / 255.0,
                _ => f32::from(u8::from((x / 3 + y / 5) % 3 > 0)),
            };
            (if byte() < 128 { ramp } else { random }, cover)
        })
    }

    #[test]
    fn every_style_still_draws_the_same_cells() {
        // FNV-1a of the output of the first, one sample at a time version
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for (cols, rows, alpha) in [(17, 9, 0), (17, 9, 1), (17, 9, 2), (1, 1, 0)] {
            let s = noise(cols, rows, alpha);
            let cells = Cells::new(&s);
            let means: Vec<_> = (0..cols * rows)
                .map(|i| cells.mean(i % cols, i / cols))
                .collect();
            let drawn = [
                cells.ascii(),
                cells.letters(),
                cells.edges(false),
                cells.edges(true),
                cells.braille(255.0),
                cells.mix(),
                cells.hybrid(),
                cells.half(),
            ];
            for b in format!("{means:?}{drawn:?}").bytes() {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
        }
        assert_eq!(hash, 0x2cf5_5122_1f44_4a35, "{hash:#x}");
    }
}
