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

pub(crate) type Glyphs = Arc<Vec<GrayImage>>;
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
    let glyphs: Glyphs = Arc::new(
        (0..atlas.len() as u32)
            .map(|i| {
                let glyph =
                    imageops::crop_imm(&sheet, i * cell, 0, cell, sheet.height()).to_image();
                let mut small = imageops::resize(&glyph, width, height, FilterType::Triangle);
                // shrinking averages the ink: a 2x5 px letter peaks at less
                // than half strength and its colour shows dim. Stretch each
                // letter back to full strength at its strongest pixel.
                let peak = small.pixels().map(|p| p[0]).max().unwrap_or(0);
                if peak > 0 && peak < 255 {
                    for p in small.pixels_mut() {
                        p[0] = (u32::from(p[0]) * 255 / u32::from(peak)) as u8;
                    }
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
}
