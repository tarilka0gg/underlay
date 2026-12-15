//! Glyph atlases (JetBrains Mono Bold, SIL OFL 1.1), scaled once per glyph size.

use image::GrayImage;
use image::imageops::{self, FilterType};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Atlas {
    /// `" .:ilcxoa08@"`, for the half-size layer.
    Mini,
    /// The big letters of [`crate::text::LETTERS`].
    Letters,
}

pub const MINI_CHARS: usize = 12;

impl Atlas {
    fn png(self) -> &'static [u8] {
        match self {
            Atlas::Mini => include_bytes!("../assets/mini.png"),
            Atlas::Letters => include_bytes!("../assets/letters.png"),
        }
    }

    pub fn len(self) -> usize {
        match self {
            Atlas::Mini => MINI_CHARS,
            Atlas::Letters => crate::text::LETTERS.len(),
        }
    }
}

type Glyphs = Arc<Vec<GrayImage>>;
type Cache = HashMap<(Atlas, u32, u32), Glyphs>;
static SCALED: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The glyphs of `atlas` at `width` x `height` pixels, in ink order.
pub fn glyphs(atlas: Atlas, width: u32, height: u32) -> Glyphs {
    let (width, height) = (width.max(1), height.max(1));
    let mut cache = SCALED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(glyphs) = cache.get(&(atlas, width, height)) {
        return Arc::clone(glyphs);
    }
    let sheet = image::load_from_memory(atlas.png())
        .expect("embedded glyph atlas")
        .to_luma8();
    let cell = sheet.width() / atlas.len() as u32;
    // the small letters lose the font's empty rows above and below their ink:
    // a few pixels tall, those rows would stripe the picture
    let (top, rows) = match atlas {
        Atlas::Mini => ink_rows(&sheet),
        Atlas::Letters => (0, sheet.height()),
    };
    let glyphs: Glyphs = Arc::new(
        (0..atlas.len() as u32)
            .map(|i| {
                let glyph = imageops::crop_imm(&sheet, i * cell, top, cell, rows).to_image();
                let small = imageops::resize(&glyph, width, height, FilterType::Triangle);
                if atlas == Atlas::Mini && mini_is_block(width, height) {
                    // too small to read as a letter: an even block of the
                    // same ink, which keeps the brightness without stripes
                    let mean = small.pixels().map(|p| u32::from(p[0])).sum::<u32>() / (width * height);
                    return GrayImage::from_pixel(width, height, image::Luma([mean as u8]));
                }
                small
            })
            .collect(),
    );
    // window resizes ask for new sizes; keep the cache small
    if cache.len() > 16 {
        cache.clear();
    }
    cache.insert((atlas, width, height), Arc::clone(&glyphs));
    glyphs
}

/// Small letters this size are drawn as even blocks: too small to read.
pub fn mini_is_block(width: u32, height: u32) -> bool {
    width < 3 || height < 6
}

/// First row and number of rows that hold any ink.
fn ink_rows(sheet: &GrayImage) -> (u32, u32) {
    let inked = |y: u32| (0..sheet.width()).any(|x| sheet.get_pixel(x, y)[0] > 0);
    let Some(top) = (0..sheet.height()).find(|&y| inked(y)) else { return (0, sheet.height()) };
    let bottom = (0..sheet.height()).rev().find(|&y| inked(y)).unwrap_or(top);
    (top, bottom + 1 - top)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlases_split_into_their_glyphs_with_a_blank_first() {
        for atlas in [Atlas::Mini, Atlas::Letters] {
            let glyphs = glyphs(atlas, 10, 20);
            assert_eq!(glyphs.len(), atlas.len());
            assert!(glyphs[0].pixels().all(|p| p[0] == 0), "space is empty");
            let ink = |g: &GrayImage| g.pixels().map(|p| u32::from(p[0])).sum::<u32>();
            assert!(
                ink(&glyphs[atlas.len() - 1]) > ink(&glyphs[1]),
                "sorted by ink"
            );
        }
    }

    #[test]
    fn small_letters_fill_their_box_top_to_bottom() {
        let glyphs = glyphs(Atlas::Mini, 6, 12);
        let full = &glyphs[MINI_CHARS - 1];
        let row_ink = |y: u32| (0..full.width()).map(|x| u32::from(full.get_pixel(x, y)[0])).sum::<u32>();
        assert!(row_ink(0) > 0, "ink in the first row");
        assert!(row_ink(full.height() - 1) > 0, "ink in the last row");
    }

    #[test]
    fn tiny_letters_become_even_blocks_in_ink_order() {
        let glyphs = glyphs(Atlas::Mini, 2, 4);
        for g in glyphs.iter() {
            let first = g.get_pixel(0, 0)[0];
            assert!(g.pixels().all(|p| p[0] == first), "even");
        }
        assert_eq!(glyphs[0].get_pixel(0, 0)[0], 0, "space stays empty");
        assert!(glyphs[MINI_CHARS - 1].get_pixel(0, 0)[0] > glyphs[1].get_pixel(0, 0)[0]);
    }
}
