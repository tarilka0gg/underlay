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
/// Braille bit for the dot at (column, row) inside a cell.
const BIT: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
/// Edge energy per cell above which a cell is an outline.
pub const EDGE_MIN: f32 = 0.08;

fn rgb(c: [f32; 3]) -> [u8; 3] {
    c.map(|v| v.clamp(0.0, 255.0) as u8)
}

/// Scale a colour so its brightest channel is `peak`.
fn bright(c: [f32; 3], peak: f32) -> [f32; 3] {
    let max = c[0].max(c[1]).max(c[2]).max(1.0);
    c.map(|v| v * peak / max)
}

fn pick(ramp: &[u8], level: f32) -> char {
    char::from(ramp[((level * ramp.len() as f32) as usize).min(ramp.len() - 1)])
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
        let mut mean = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            for c in 0..cols {
                mean.push(s.mean(c * PER_X, r * PER_Y, PER_X, PER_Y));
            }
        }
        Cells {
            s,
            cols,
            rows,
            mean,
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

    fn map(&self, mut f: impl FnMut(usize, usize) -> Cell) -> Vec<Cell> {
        let mut out = Vec::with_capacity(self.cols * self.rows);
        for r in 0..self.rows {
            for c in 0..self.cols {
                out.push(if self.mean(c, r).1 <= 0.0 {
                    Cell::BLANK
                } else {
                    f(c, r)
                });
            }
        }
        out
    }

    pub fn ascii(&self) -> Vec<Cell> {
        self.map(|c, r| Cell::fg(pick(RAMP, self.level(c, r)), rgb(self.mean(c, r).0)))
    }

    /// Letters for the layered styles: brighter so they read over the layer.
    pub fn letters(&self) -> Vec<Cell> {
        self.map(|c, r| {
            let m = self.mean(c, r).0;
            Cell::fg(
                pick(LETTERS, self.level(c, r)),
                rgb(m.map(|v| v * 1.5 + 60.0)),
            )
        })
    }

    /// Outline characters; other cells get the ramp (`fill`) or stay empty.
    pub fn edges(&self, fill: bool) -> Vec<Cell> {
        let edges = Edges::new(self.s);
        self.map(|c, r| match edges.at(c, r) {
            Some(ch) => {
                let m = self.mean(c, r).0;
                Cell::fg(ch, rgb(bright(m, 255.0).map(|v| v * 0.6 + 110.0)))
            }
            None if fill => Cell::fg(pick(RAMP, self.level(c, r)), rgb(self.mean(c, r).0)),
            None => Cell::BLANK,
        })
    }

    /// Braille code of a cell and the mean colour of its lit dots.
    fn braille_cell(&self, c: usize, r: usize) -> (u8, [f32; 3]) {
        let (mut code, mut sum, mut lit) = (0u8, [0.0f32; 3], 0.0f32);
        for (dy, bits) in BIT.iter().enumerate() {
            for (dx, bit) in bits.iter().enumerate() {
                let (x, y) = (c * PER_X + dx, r * PER_Y + dy);
                if self.s.luma[y * self.s.width + x] > BAYER[y % 4][x % 4] {
                    code |= bit;
                    let p = self.s.at(x, y).0;
                    for k in 0..3 {
                        sum[k] += p[k];
                    }
                    lit += 1.0;
                }
            }
        }
        let colour = if lit > 0.0 {
            sum.map(|v| v / lit)
        } else {
            self.mean(c, r).0
        };
        (code, colour)
    }

    pub fn braille(&self, peak: f32) -> Vec<Cell> {
        self.map(|c, r| {
            let (code, colour) = self.braille_cell(c, r);
            Cell::fg(braille(code), rgb(bright(colour, peak)))
        })
    }

    pub fn mix(&self) -> Vec<Cell> {
        let edges = Edges::new(self.s);
        self.map(|c, r| match edges.at(c, r) {
            Some(ch) => Cell::fg(
                ch,
                rgb(bright(self.mean(c, r).0, 255.0).map(|v| v * 0.6 + 110.0)),
            ),
            None => {
                let (code, colour) = self.braille_cell(c, r);
                Cell::fg(braille(code), rgb(bright(colour, 200.0)))
            }
        })
    }

    pub fn hybrid(&self) -> Vec<Cell> {
        self.map(|c, r| {
            let mut l = [0.0f32; PER_X * PER_Y];
            for dy in 0..PER_Y {
                for dx in 0..PER_X {
                    let (x, y) = (c * PER_X + dx, r * PER_Y + dy);
                    l[dy * PER_X + dx] = self.s.luma[y * self.s.width + x];
                }
            }
            let (lo, hi) = l
                .iter()
                .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            let mean_colour = rgb(self.mean(c, r).0);
            if hi - lo < 0.07 {
                return Cell {
                    ch: ' ',
                    fg: None,
                    bg: Some(mean_colour),
                };
            }
            let avg = l.iter().sum::<f32>() / l.len() as f32;
            let (mut code, mut on, mut off, mut n_on) = (0u8, [0.0f32; 3], [0.0f32; 3], 0.0f32);
            for dy in 0..PER_Y {
                for dx in 0..PER_X {
                    let p = self.s.at(c * PER_X + dx, r * PER_Y + dy).0;
                    let target = if l[dy * PER_X + dx] > avg {
                        code |= BIT[dy][dx];
                        n_on += 1.0;
                        &mut on
                    } else {
                        &mut off
                    };
                    for k in 0..3 {
                        target[k] += p[k];
                    }
                }
            }
            let n_off = (PER_X * PER_Y) as f32 - n_on;
            Cell {
                ch: braille(code),
                fg: Some(rgb(on.map(|v| v / n_on.max(1.0)))),
                bg: Some(rgb(off.map(|v| v / n_off.max(1.0)))),
            }
        })
    }

    pub fn half(&self) -> Vec<Cell> {
        self.map(|c, r| {
            let (top, _) = self.s.mean(c * PER_X, r * PER_Y, PER_X, PER_Y / 2);
            let (bottom, _) = self
                .s
                .mean(c * PER_X, r * PER_Y + PER_Y / 2, PER_X, PER_Y / 2);
            Cell {
                ch: '▀',
                fg: Some(rgb(top)),
                bg: Some(rgb(bottom)),
            }
        })
    }
}

fn braille(code: u8) -> char {
    char::from_u32(0x2800 + u32::from(code)).unwrap_or(' ')
}

/// Per-cell outline direction from the structure tensor of the sample luma,
/// which catches lines one sample wide too.
struct Edges {
    cols: usize,
    chars: Vec<Option<char>>,
}

impl Edges {
    fn new(s: &Samples) -> Edges {
        let (w, h) = (s.width, s.height);
        let (cols, rows) = (w / PER_X, h / PER_Y);
        let l = |x: usize, y: usize| s.luma[y * w + x];
        // central differences, one-sided at the borders
        let grad = |x: usize, y: usize| {
            let gx = match (x, w) {
                (_, 1) => 0.0,
                (0, _) => l(1, y) - l(0, y),
                (x, w) if x == w - 1 => l(x, y) - l(x - 1, y),
                (x, _) => (l(x + 1, y) - l(x - 1, y)) / 2.0,
            };
            let gy = match (y, h) {
                (_, 1) => 0.0,
                (0, _) => l(x, 1) - l(x, 0),
                (y, h) if y == h - 1 => l(x, y) - l(x, y - 1),
                (y, _) => (l(x, y + 1) - l(x, y - 1)) / 2.0,
            };
            (gx, gy)
        };
        let mut chars = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            for c in 0..cols {
                let (mut jxx, mut jyy, mut jxy) = (0.0f32, 0.0f32, 0.0f32);
                for dy in 0..PER_Y {
                    for dx in 0..PER_X {
                        let (gx, gy) = grad(c * PER_X + dx, r * PER_Y + dy);
                        jxx += gx * gx;
                        jyy += gy * gy;
                        jxy += gx * gy;
                    }
                }
                let energy = jxx + jyy;
                chars.push((energy > EDGE_MIN).then(|| {
                    let theta = (0.5 * (2.0 * jxy).atan2(jxx - jyy))
                        .to_degrees()
                        .rem_euclid(180.0);
                    let coherence =
                        ((jxx - jyy).powi(2) + 4.0 * jxy * jxy).sqrt() / (energy + 1e-9);
                    if coherence < 0.3 {
                        '+'
                    } else if !(22.5..157.5).contains(&theta) {
                        '|'
                    } else if theta < 67.5 {
                        '/'
                    } else if theta < 112.5 {
                        '-'
                    } else {
                        '\\'
                    }
                }));
            }
        }
        Edges { cols, chars }
    }

    fn at(&self, c: usize, r: usize) -> Option<char> {
        self.chars[r * self.cols + c]
    }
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
}
