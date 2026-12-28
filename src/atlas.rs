//! Glyph atlases (JetBrains Mono Bold, SIL OFL 1.1), scaled once per glyph size.

use image::GrayImage;
use image::imageops::{self, FilterType};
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

// Decode each embedded sheet once instead of on every new glyph size.
static MINI_SHEET: LazyLock<GrayImage> = LazyLock::new(|| load_sheet(Atlas::Mini));
static LETTERS_SHEET: LazyLock<GrayImage> = LazyLock::new(|| load_sheet(Atlas::Letters));

fn load_sheet(atlas: Atlas) -> GrayImage {
    image::load_from_memory(atlas.png())
        .expect("embedded glyph atlas")
        .to_luma8()
}

fn sheet(atlas: Atlas) -> &'static GrayImage {
    match atlas {
        Atlas::Mini => &MINI_SHEET,
        Atlas::Letters => &LETTERS_SHEET,
    }
}

type Key = (Atlas, u32, u32);
/// Least-recently-used order: oldest first, at most [`CACHE_LIMIT`] sizes.
/// Window resizes ask for new sizes, so evict one old size rather than
/// dropping all of them (the previous size is often asked for again).
const CACHE_LIMIT: usize = 16;
static SCALED: LazyLock<Mutex<Vec<(Key, Glyphs)>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// The glyphs of `atlas` at `width` x `height` pixels, in ink order.
pub fn glyphs(atlas: Atlas, width: u32, height: u32) -> Glyphs {
    let (width, height) = (width.max(1), height.max(1));
    let key = (atlas, width, height);
    let mut cache = SCALED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = cache.iter().position(|(k, _)| *k == key) {
        let glyphs = Arc::clone(&cache[i].1);
        if i + 1 != cache.len() {
            let entry = cache.remove(i);
            cache.push(entry);
        }
        return glyphs;
    }
    let sheet = sheet(atlas);
    let cell = sheet.width() / atlas.len() as u32;
    let glyphs: Glyphs = Arc::new(
        (0..atlas.len() as u32)
            .map(|i| {
                let glyph =
                    imageops::crop_imm(sheet, i * cell, 0, cell, sheet.height()).to_image();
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
    if cache.len() >= CACHE_LIMIT {
        cache.remove(0);
    }
    cache.push((key, Arc::clone(&glyphs)));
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
