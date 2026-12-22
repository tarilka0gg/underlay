use crate::layers;
use crate::sample::Samples;
use crate::style::Style;
use crate::text::Cells;
use image::RgbaImage;
use std::io::Write;

/// One terminal cell of the text layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
}

impl Cell {
    /// Empty and uncoloured: the layer under it (or the terminal background) shows.
    pub const BLANK: Cell = Cell {
        ch: ' ',
        fg: None,
        bg: None,
    };

    pub fn fg(ch: char, fg: [u8; 3]) -> Cell {
        Cell {
            ch,
            fg: Some(fg),
            bg: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub cols: u16,
    pub rows: u16,
    /// Terminal cell size in pixels: the layer is drawn at this size, so the
    /// terminal shows it unscaled.
    pub cell: (u16, u16),
    /// Rows of the layer to draw from the top (default: all). Ghostty drops an image
    /// under text once it reaches the last screen row and that row holds text, so a
    /// picture that runs to the bottom of the screen should stop one row short.
    pub layer_rows: Option<u16>,
    /// Upper bound for the layer in pixels; above it the layer is drawn with smaller
    /// cells and the terminal scales it up.
    pub max_layer_pixels: u32,
    /// Draw the layer as premultiplied BGRA (0xAARRGGBB, little-endian), the
    /// pixels X composites, instead of RGBA: for a terminal that takes it as is
    /// ([`crate::kitty::PREMULTIPLIED`]), so it converts nothing.
    pub premultiplied: bool,
}

impl Options {
    pub fn new(cols: u16, rows: u16, cell: (u16, u16)) -> Options {
        Options {
            cols,
            rows,
            cell,
            layer_rows: None,
            max_layer_pixels: 8_000_000,
            premultiplied: false,
        }
    }
}

pub struct Frame {
    pub cols: u16,
    pub rows: u16,
    /// Row-major, `cols * rows`.
    pub cells: Vec<Cell>,
    /// The image to place under the text over `cols` x `layer_rows` cells.
    pub layer: Option<RgbaImage>,
    pub layer_rows: u16,
}

/// Draw `picture` in `style` over a `cols` x `rows` cell area. The picture keeps
/// its aspect and is centred; cells outside it stay blank.
pub fn render(picture: &RgbaImage, style: Style, options: &Options) -> Frame {
    let cell = (options.cell.0.max(1), options.cell.1.max(1));
    let samples = Samples::new(
        picture,
        usize::from(options.cols),
        usize::from(options.rows),
        cell,
    );
    draw(&samples, Some(picture), style, options, None)
}

/// Draw samples you made yourself ([`Samples::from_fn`]) in `style`. The grid size
/// comes from the samples; `options.cols` and `options.rows` are ignored. The
/// `image` style shows the samples themselves, scaled up by the terminal.
pub fn render_samples(samples: &Samples, style: Style, options: &Options) -> Frame {
    let options = Options {
        cols: samples.cols() as u16,
        rows: samples.rows() as u16,
        ..*options
    };
    if style == Style::Image {
        let picture = samples.to_image();
        return draw(samples, Some(&picture), style, &options, None);
    }
    draw(samples, None, style, &options, None)
}

fn draw(samples: &Samples, picture: Option<&RgbaImage>, style: Style, options: &Options, mut into: Option<&mut [u8]>) -> Frame {
    let (cols, rows) = (usize::from(options.cols), usize::from(options.rows));
    // per-cell means: only styles with text (or the letters layer) read them
    let cells = (!matches!(style, Style::Mini | Style::Image)).then(|| Cells::new(samples));
    let cells = || cells.as_ref().expect("styles with text have cells");
    let text = match style {
        Style::Mini | Style::Image => vec![Cell::BLANK; cols * rows],
        _ => style_text(cells(), style),
    };
    let layer_rows = options.layer_rows.unwrap_or(options.rows).min(options.rows);
    let picture_size = picture.map(RgbaImage::dimensions);
    let layer = layer_cell(style, picture_size, options).map(|c| {
        let (iw, ih) = (cols as u32 * c.0, u32::from(layer_rows) * c.1);
        // the caller's buffer, or one of our own that becomes the frame's layer
        let mut own = into.is_none().then(|| crate::pool::take(&crate::pool::BYTES, iw as usize * ih as usize * 4));
        let target = match (&mut into, &mut own) {
            (Some(given), _) => &mut **given,
            (None, Some(own)) => &mut own[..],
            (None, None) => unreachable!("one of the two is there"),
        };
        let canvas = layers::Canvas::new(target, iw, ih);
        let full = (cols as u32 * c.0, rows as u32 * c.1);
        match style {
            Style::OverBraille => layers::braille(samples, canvas, c, 0.6),
            Style::EdgeBraille => layers::braille(samples, canvas, c, 0.9),
            Style::OverMini | Style::EdgeMini | Style::Mini => {
                let (gain, lift) = mini_colour(style).expect("a mini style");
                layers::mini(samples, canvas, c, gain, lift, options.premultiplied);
            }
            Style::BrailleLetters => layers::letters(cells(), canvas, c, 0.55),
            Style::Image => {
                let picture = picture.expect("the image style always has a picture");
                layers::picture(picture, canvas, full)
            }
            _ => unreachable!("text-only style"),
        }
        // the mini styles draw premultiplied pixels themselves
        if options.premultiplied && !draws_every_pixel(style) {
            layers::premultiply(&mut target[..iw as usize * ih as usize * 4]);
        }
        own.map(|own| RgbaImage::from_raw(iw, ih, own).expect("buffer of the image's size"))
    });
    Frame {
        cols: options.cols,
        rows: options.rows,
        cells: text,
        layer: layer.flatten(),
        layer_rows,
    }
}

/// Pixels of one layer cell for `style`, or None when it has no layer.
fn layer_cell(style: Style, picture: Option<(u32, u32)>, options: &Options) -> Option<(u32, u32)> {
    let (cols, rows) = (usize::from(options.cols), usize::from(options.rows));
    let layer_rows = options.layer_rows.unwrap_or(options.rows).min(options.rows);
    if !style.has_layer() || cols == 0 || layer_rows == 0 {
        return None;
    }
    let cell = (options.cell.0.max(1), options.cell.1.max(1));
    // shrink the layer's cells when the whole layer would be too big
    let (mut cw, mut ch) = (u32::from(cell.0), u32::from(cell.1));
    let area = |cw: u32, ch: u32| cols as u64 * u64::from(cw) * u64::from(layer_rows) * u64::from(ch);
    while area(cw, ch) > u64::from(options.max_layer_pixels) && cw > 2 && ch > 4 {
        cw = cw * 3 / 4;
        ch = ch * 3 / 4;
    }
    if let (Style::Image, Some(picture)) = (style, picture) {
        // no finer than the picture itself: the terminal scales it up for free
        let fit = crate::sample::Fit::contain(picture, (cols as f32 * cw as f32, rows as f32 * ch as f32));
        let shrink = (picture.0 as f32 / fit.width.max(1.0)).min(1.0);
        if shrink < 1.0 {
            cw = ((cw as f32 * shrink).round() as u32).max(1);
            ch = ((ch as f32 * shrink).round() as u32).max(1);
        }
    }
    Some((cw, ch))
}

/// The layer [`render_samples`] would draw: width and height in pixels, or
/// None for styles without one. Give [`render_samples_into`] that many RGBA
/// pixels.
pub fn layer_size(samples: &Samples, style: Style, options: &Options) -> Option<(u32, u32)> {
    let options = Options { cols: samples.cols() as u16, rows: samples.rows() as u16, ..*options };
    let picture = (style == Style::Image).then_some((samples.width as u32, samples.height as u32));
    let (cw, ch) = layer_cell(style, picture, &options)?;
    let layer_rows = options.layer_rows.unwrap_or(options.rows).min(options.rows);
    Some((u32::from(options.cols) * cw, u32::from(layer_rows) * ch))
}

/// [`layer_size`] for the grid of `options.cols` x `options.rows` cells,
/// without samples (for [`render_yuv420_layer`]). Not for the image style,
/// whose layer depends on the picture.
pub fn layer_size_for(style: Style, options: &Options) -> Option<(u32, u32)> {
    if style == Style::Image {
        return None;
    }
    let (cw, ch) = layer_cell(style, None, options)?;
    let layer_rows = options.layer_rows.unwrap_or(options.rows).min(options.rows);
    Some((u32::from(options.cols) * cw, u32::from(layer_rows) * ch))
}

/// Like [`render_samples`], drawing the layer into `layer` (zeroed RGBA, at
/// least [`layer_size`]'s pixels) instead of a new image: memory shared
/// with the terminal, say ([`crate::kitty::Kitty::place_with`]), so a frame
/// is neither allocated nor copied. The returned frame has no `layer`.
pub fn render_samples_into(samples: &Samples, style: Style, options: &Options, layer: &mut [u8]) -> Frame {
    let options = Options { cols: samples.cols() as u16, rows: samples.rows() as u16, ..*options };
    let picture = (style == Style::Image).then(|| samples.to_image());
    draw(samples, picture.as_ref(), style, &options, Some(layer))
}

/// Like [`render_samples_into`] for a `layer` that may hold anything (an
/// old picture: [`crate::kitty::Kitty::place_over`]). The mini styles write
/// every pixel anyway; for the others the layer is cleared first.
pub fn render_samples_over(samples: &Samples, style: Style, options: &Options, layer: &mut [u8]) -> Frame {
    if !draws_every_pixel(style) {
        layer.fill(0);
    }
    render_samples_into(samples, style, options, layer)
}

/// Only the layer of an I420 picture (BT.709 TV range, `size` pixels, at
/// `at` in the sample grid of `options.cols` x `options.rows` cells) in a
/// style without text: the same bytes as [`Samples::from_yuv420`] and
/// [`render_samples_over`], drawn into `layer` (which may hold an old
/// picture; [`layer_size`]'s pixels). The mini style at one pixel a letter
/// (4x video) goes in one pass, without samples or text cells. False for a
/// style with text: draw those with [`render_samples_over`].
pub fn render_yuv420_layer(planes: &[u8], size: (u32, u32), at: (usize, usize), style: Style, options: &Options, layer: &mut [u8]) -> bool {
    if style != Style::Mini {
        return false;
    }
    let Some(c) = layer_cell(style, None, options) else { return true };
    let (cols, rows) = (usize::from(options.cols), usize::from(options.rows));
    let layer_rows = usize::from(options.layer_rows.unwrap_or(options.rows).min(options.rows));
    let (width, height) = (cols * c.0 as usize, layer_rows * c.1 as usize);
    let layer = &mut layer[..width * height * 4];
    let grid = (cols * crate::sample::PER_X, rows * crate::sample::PER_Y);
    let (w, h) = (size.0 as usize, size.1 as usize);
    // the mini style's colour (see `draw`)
    if let Some(fused) = crate::fused::Fused::new(c, layers::MINI_COLOUR.0, layers::MINI_COLOUR.1) {
        let bands = layer_rows.min(rows);
        let (drawn, below) = layer.split_at_mut(width * bands * c.1 as usize * 4);
        if fused.draw(planes, (w, h), at, grid, drawn, bands, options.premultiplied) {
            below.fill(0);
            return true;
        }
    }
    let samples = Samples::from_yuv420(planes, size.0, size.1, cols, rows, at.0, at.1);
    layers::mini(&samples, layers::Canvas::new(layer, width as u32, height as u32), c, layers::MINI_COLOUR.0, layers::MINI_COLOUR.1, options.premultiplied);
    true
}

/// How the mini styles' layer is drawn from an I420 picture, for a program
/// that draws the same bytes elsewhere (on a GPU). A small cell has two
/// letters across and two down, the left and upper ones half its size rounded
/// down; a letter covers two samples, one under the other, and is picked by
/// their mean brightness. See `mini` in `src/layers.rs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
    /// The layer in pixels: `bands` rows of cells, the whole height.
    pub width: u32,
    pub height: u32,
    pub bands: u32,
    pub cell: (u32, u32),
    /// A colour of the letter, by the sum of its two samples' (0 to 510).
    pub tone: Vec<u8>,
    /// Alpha by pixel of the cell (rows of `cell.0`), 16 letters each. A cell
    /// four pixels high colours each pixel row by its own sample, doubled.
    pub ink: Vec<u8>,
}

/// The [`Recipe`] of a `size` picture at `at`, as [`render_yuv420_layer`]
/// takes them, in one of the mini styles; None where it does not apply.
pub fn yuv420_recipe(size: (u32, u32), at: (usize, usize), style: Style, options: &Options) -> Option<Recipe> {
    let (gain, lift) = mini_colour(style)?;
    let c = layer_cell(style, None, options)?;
    let (cols, rows) = (usize::from(options.cols), usize::from(options.rows));
    let layer_rows = options.layer_rows.unwrap_or(options.rows).min(options.rows);
    let grid = (cols * crate::sample::PER_X, rows * crate::sample::PER_Y);
    let inside = at.0 + size.0 as usize <= grid.0 && at.1 + size.1 as usize <= grid.1;
    if !inside || !at.1.is_multiple_of(2) || !size.1.is_multiple_of(2) || layer_rows != options.rows {
        return None;
    }
    let ink = layers::mini_ink(c)?;
    let tone = (0..511u32).map(|sum| layers::mini_tone(sum, gain, lift)).collect();
    Some(Recipe { width: cols as u32 * c.0, height: u32::from(layer_rows) * c.1, bands: layer_rows.into(), cell: c, tone, ink })
}

/// Gain and lift of the letters' colour in the mini styles.
fn mini_colour(style: Style) -> Option<(f32, f32)> {
    match style {
        Style::OverMini => Some((1.3, 30.0)),
        Style::EdgeMini => Some((1.2, 20.0)),
        Style::Mini => Some(layers::MINI_COLOUR),
        _ => None,
    }
}

/// Only the text of `style`: for a layer drawn elsewhere ([`yuv420_recipe`]).
pub fn render_text(samples: &Samples, style: Style) -> Frame {
    let (cols, rows) = (samples.cols(), samples.rows());
    Frame { cols: cols as u16, rows: rows as u16, cells: text_cells(samples, style), layer: None, layer_rows: rows as u16 }
}

fn text_cells(samples: &Samples, style: Style) -> Vec<Cell> {
    if matches!(style, Style::Mini | Style::Image) {
        return vec![Cell::BLANK; samples.cols() * samples.rows()];
    }
    style_text(&Cells::new(samples), style)
}

fn style_text(cells: &Cells, style: Style) -> Vec<Cell> {
    match style {
        Style::Ascii => cells.ascii(),
        Style::Edge => cells.edges(true),
        Style::Braille => cells.braille(255.0),
        Style::Hybrid => cells.hybrid(),
        Style::Half => cells.half(),
        Style::Mix => cells.mix(),
        Style::OverBraille | Style::OverMini => cells.letters(),
        Style::EdgeBraille | Style::EdgeMini => cells.edges(false),
        Style::BrailleLetters => cells.braille(255.0),
        Style::Mini | Style::Image => Vec::new(),
    }
}

/// Styles whose layer drawing writes every pixel, blanks too.
fn draws_every_pixel(style: Style) -> bool {
    matches!(style, Style::Mini | Style::OverMini | Style::EdgeMini)
}

impl Drop for Frame {
    fn drop(&mut self) {
        if let Some(layer) = self.layer.take() {
            crate::pool::give(&crate::pool::BYTES, layer.into_raw());
        }
    }
}

impl Frame {
    pub fn cell(&self, col: u16, row: u16) -> Cell {
        self.cells[usize::from(row) * usize::from(self.cols) + usize::from(col)]
    }

    /// Append the text as ANSI escapes, its top-left corner at the 0-based cell
    /// (`col`, `row`). Colours are only sent when they change; blank cells clear
    /// their colour so the layer shows through.
    pub fn write_text(&self, out: &mut Vec<u8>, col: u16, row: u16) {
        for r in 0..self.rows {
            let _ = write!(out, "\x1b[{};{}H\x1b[0m", row + r + 1, col + 1);
            self.write_row(out, r, self.cols);
        }
        out.extend_from_slice(b"\x1b[0m");
    }

    /// Append the text as lines of output, each ended by a newline: from the
    /// start of the cursor's line, or into a file. Blank cells at the end of a
    /// line are left out.
    pub fn write_lines(&self, out: &mut Vec<u8>) {
        for r in 0..self.rows {
            let end = (0..self.cols).rev().find(|&c| self.cell(c, r) != Cell::BLANK).map_or(0, |c| c + 1);
            self.write_row(out, r, end);
            out.extend_from_slice(if end > 0 { b"\x1b[0m\n" } else { b"\n" });
        }
    }

    /// The first `cols` cells of row `r`, from uncoloured text on.
    fn write_row(&self, out: &mut Vec<u8>, r: u16, cols: u16) {
        let (mut fg, mut bg) = (None, None);
        for c in 0..cols {
            let cell = self.cell(c, r);
            if cell.fg.is_none() && fg.is_some() || cell.bg.is_none() && bg.is_some() {
                out.extend_from_slice(b"\x1b[0m");
                (fg, bg) = (None, None);
            }
            if cell.fg != fg
                && let Some([r, g, b]) = cell.fg
            {
                let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
            }
            if cell.bg != bg
                && let Some([r, g, b]) = cell.bg
            {
                let _ = write!(out, "\x1b[48;2;{r};{g};{b}m");
            }
            (fg, bg) = (cell.fg, cell.bg);
            let mut utf8 = [0; 4];
            out.extend_from_slice(cell.ch.encode_utf8(&mut utf8).as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn picture() -> RgbaImage {
        RgbaImage::from_fn(120, 90, |x, y| {
            let (dx, dy) = (x as f32 - 60.0, y as f32 - 45.0);
            if dx * dx + dy * dy < 40.0 * 40.0 {
                Rgba([(x * 2) as u8, (y * 2) as u8, 200, 255])
            } else {
                Rgba([20, 20, 30, 255])
            }
        })
    }

    #[test]
    fn every_style_fills_its_grid_and_layered_styles_draw_a_layer() {
        let options = Options::new(40, 20, (10, 20));
        for style in Style::ALL {
            let frame = render(&picture(), style, &options);
            assert_eq!(frame.cells.len(), 40 * 20, "{style:?}");
            match &frame.layer {
                Some(layer) => {
                    assert!(style.has_layer());
                    let (w, h) = layer.dimensions();
                    if style == Style::Image {
                        // drawn at the picture's resolution, still a whole cell grid
                        assert!(
                            w <= 400 && h <= 400 && w % 40 == 0 && h % 20 == 0,
                            "{w}x{h}"
                        );
                    } else {
                        assert_eq!((w, h), (400, 400), "{style:?}");
                    }
                    let drawn = layer.pixels().filter(|p| p[3] > 0).count();
                    assert!(drawn > (w * h) as usize / 50, "{style:?} drew {drawn}");
                }
                None => assert!(!style.has_layer(), "{style:?}"),
            }
            if !matches!(style, Style::Mini | Style::Image) {
                assert!(
                    frame.cells.iter().any(|c| c.ch != ' '),
                    "{style:?} has text"
                );
            }
        }
    }

    #[test]
    fn the_layer_can_stop_short_and_shrinks_when_too_big() {
        let mut options = Options::new(40, 20, (10, 20));
        options.layer_rows = Some(19);
        let frame = render(&picture(), Style::OverMini, &options);
        assert_eq!(frame.layer.as_ref().unwrap().dimensions(), (400, 380));
        assert_eq!(frame.layer_rows, 19);
        options.max_layer_pixels = 100_000;
        let frame = render(&picture(), Style::OverBraille, &options);
        let (w, h) = frame.layer.as_ref().unwrap().dimensions();
        assert!(w * h <= 100_000 && w % 40 == 0 && h % 19 == 0, "{w}x{h}");
    }

    #[test]
    fn text_output_positions_rows_and_skips_repeated_colours() {
        let frame = Frame {
            cols: 3,
            rows: 2,
            cells: vec![
                Cell::fg('a', [1, 2, 3]),
                Cell::fg('b', [1, 2, 3]),
                Cell::BLANK,
                Cell {
                    ch: '▀',
                    fg: Some([9, 9, 9]),
                    bg: Some([0, 0, 0]),
                },
                Cell::BLANK,
                Cell::fg('c', [4, 5, 6]),
            ],
            layer: None,
            layer_rows: 0,
        };
        let mut out = Vec::new();
        frame.write_text(&mut out, 4, 2);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "\x1b[3;5H\x1b[0m\x1b[38;2;1;2;3mab\x1b[0m \
             \x1b[4;5H\x1b[0m\x1b[38;2;9;9;9m\x1b[48;2;0;0;0m▀\x1b[0m \x1b[38;2;4;5;6mc\x1b[0m"
        );
        let mut out = Vec::new();
        frame.write_lines(&mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[38;2;1;2;3mab\x1b[0m\n\
             \x1b[38;2;9;9;9m\x1b[48;2;0;0;0m▀\x1b[0m \x1b[38;2;4;5;6mc\x1b[0m\n"
        );
    }

    #[test]
    fn own_samples_draw_like_a_picture_of_them() {
        // a disc of colour, sampled by the caller
        let samples = Samples::from_fn(30, 15, |x, y| {
            let (dx, dy) = (x as f32 - 30.0, (y as f32 - 30.0) / 2.0);
            let inside = dx * dx + dy * dy < 20.0 * 20.0;
            ([200.0, 120.0, 40.0], if inside { 1.0 } else { 0.0 })
        });
        assert_eq!((samples.cols(), samples.rows()), (30, 15));
        let mut options = Options::new(1, 1, (8, 16));
        options.layer_rows = Some(14);
        for style in Style::ALL {
            let frame = render_samples(&samples, style, &options);
            assert_eq!(
                (frame.cols, frame.rows, frame.cells.len()),
                (30, 15, 450),
                "{style:?}"
            );
            assert_eq!(frame.cell(0, 0), Cell::BLANK, "{style:?} corner is outside");
            if let Some(layer) = &frame.layer {
                assert_eq!(frame.layer_rows, 14);
                if style != Style::Image {
                    assert_eq!(layer.dimensions(), (240, 224), "{style:?}");
                }
                assert!(layer.pixels().any(|p| p[3] > 0), "{style:?}");
            }
        }
    }

    #[test]
    fn drawing_into_a_given_buffer_matches_the_own_layer() {
        let samples = Samples::new(&picture(), 40, 10, (10, 20));
        let options = Options::new(40, 10, (10, 20));
        for style in [Style::Mini, Style::EdgeMini, Style::OverBraille, Style::BrailleLetters] {
            let own = render_samples(&samples, style, &options);
            let (w, h) = layer_size(&samples, style, &options).expect("a layer style");
            let mut buf = vec![0u8; w as usize * h as usize * 4];
            let into = render_samples_into(&samples, style, &options, &mut buf);
            let layer = own.layer.as_ref().expect("a layer");
            assert_eq!(layer.dimensions(), (w, h), "{style:?}");
            assert_eq!(layer.as_raw(), &buf, "{style:?}");
            assert!(into.layer.is_none());
            assert_eq!((into.cells.len(), into.layer_rows), (own.cells.len(), own.layer_rows));
        }
        assert_eq!(layer_size(&samples, Style::Ascii, &options), None);
    }
}
