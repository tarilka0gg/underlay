//! Terminal pictures in two layers.
//!
//! Plain ASCII art reads badly: a letter per cell is too coarse for shapes. `underlay`
//! keeps the letters on top, where they stay crisp and selectable, and draws a finer
//! picture **under** them as a kitty graphics image (`z=-1`): Braille-style dots,
//! half-size ASCII (2x2 small letters per cell) or big dim letters. Text-only styles
//! (ASCII, outlines, Braille, half blocks) are included for terminals without kitty
//! graphics, and every layered style has a text-only fallback.
//!
//! ```no_run
//! use underlay::{Options, Style, render};
//! let picture = image::open("cover.png").unwrap().to_rgba8();
//! let frame = render(&picture, Style::OverMini, &Options::new(80, 40, (10, 20)));
//! let mut out = Vec::new();
//! if let Some(layer) = &frame.layer {
//!     let mut kitty = underlay::kitty::Kitty::new(underlay::kitty::Transfer::Zlib, 1);
//!     kitty.place(&mut out, layer, 0, 0, frame.cols, frame.layer_rows, true).unwrap();
//! }
//! frame.write_text(&mut out, 0, 0);
//! ```

mod atlas;
mod fused;
pub mod kitty;
mod layers;
mod pool;
mod render;
mod resize;
mod sample;
mod style;
#[cfg(unix)]
pub mod term;
mod text;
mod workers;

pub use render::{Cell, Frame, Options, Recipe, render_text, yuv420_recipe, layer_size, layer_size_for, render, render_samples, render_samples_into, render_samples_over, render_yuv420_layer};
pub use resize::{i420_len, resize_yuv420};
pub use sample::Samples;
pub use style::Style;
