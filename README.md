# underlay

[![CI](https://github.com/tarilka0gg/underlay/actions/workflows/ci.yml/badge.svg)](https://github.com/tarilka0gg/underlay/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Changelog](https://img.shields.io/badge/changelog-keep%20a%20changelog-orange.svg)](CHANGELOG.md)

Terminal pictures in two layers: **letters on top, a finer picture under them.**

ASCII art reads badly because one letter per cell is too coarse for shapes. underlay
keeps the letters on top, where they stay crisp, and draws a second picture **under**
the text with kitty graphics (`z=-1`): Braille-style dots, half-size ASCII (2x2 small
letters per cell) or big dim letters. The layer is drawn at the terminal's own cell
size, so the terminal shows it unscaled.

| over-mini | edge-mini | edge-braille |
|---|---|---|
| ![over-mini](docs/over-mini.png) | ![edge-mini](docs/edge-mini.png) | ![edge-braille](docs/edge-braille.png) |

It is a Rust library and a viewer (`underlay`) for images, animations (GIF, PNG, WebP) and video.
It started in [mcli](https://github.com/tarilka0gg/mcli), whose cover art uses it.

## Styles

| style | top (text) | under (image) |
|---|---|---|
| `over-mini` | letters by brightness | half-size letters |
| `mini` | - | half-size letters |
| `over-braille` | letters by brightness | Braille dots |
| `edge-mini` | `\| / - \ +` on outlines only | half-size letters |
| `edge-braille` | `\| / - \ +` on outlines only | Braille dots |
| `braille-letters` | Braille dots | big dim letters |
| `image` | - | the picture itself |
| `ascii` | letters by brightness | - |
| `edge` | outlines, brightness ramp elsewhere | - |
| `braille` | Braille, 2x4 dots per cell | - |
| `mix` | outlines on edges, Braille elsewhere | - |
| `hybrid` | two colours per cell with a Braille mask | - |
| `half` | half blocks `▀` | - |

Layered styles need a terminal with kitty graphics (kitty, Ghostty, WezTerm, Konsole, [underterm](https://github.com/tarilka0gg/underterm)).
Elsewhere each one falls back to the nearest text style (`Style::fallback`).

## Viewer

For Linux x86_64 there is an archive with the viewer on the [releases page](https://github.com/tarilka0gg/underlay/releases/latest); it needs glibc 2.35 or newer and nothing else:

```sh
tar xf underlay-0.2.0-linux-x86_64.tar.xz
underlay-0.2.0-linux-x86_64/install.sh      # into ~/.local/bin
```

Or build it with Cargo:

```sh
cargo install --git https://github.com/tarilka0gg/underlay
```

Then:

```sh
underlay picture.png
underlay --style edge-braille clip.gif
underlay photos/*.jpg       # several files: up and down step through them
underlay movie.mkv          # video needs ffmpeg and ffprobe
underlay --demo             # animated test scene
underlay --list             # all styles
underlay --print cover.png  # into the shell, between other output, and exit
underlay --print --style braille --size 60x20 cover.png > art.txt
```

Keys: `←` `→` (or Tab) change style, `↑` `↓` the file (when several are given), Space
pauses, `f` changes the frame cap, `q` quits.

`--print` (`-p`) writes the picture as lines, the layer under them, so it scrolls with the
rest of the output. Into a file or a pipe, and in terminals without kitty graphics, it is
the nearest text style. `--size` limits it; otherwise it takes what fits the window.
Animations and videos print their first frame.

At startup the viewer asks the terminal whether it supports kitty graphics, whether it
can read an image from POSIX shared memory, and its cell size. With shared memory
(the terminal runs on the same machine) a frame costs no compression and only a short
name on the tty; over ssh it sends zlib-compressed RGBA instead. `--transfer` overrides
the choice.

`underlay --bench [N] --size 100x50 --cell 20x40 [FILE]` prints the cost per frame of
every style without a terminal. On an i7-14650HX, 100x50 cells of 20x40 px:

| style | render | zlib |
|---|---|---|
| text styles | 0.6-0.8 ms | - |
| layered styles | 3.4-4.5 ms | 5-10 ms |
| `image` | 3.1 ms | 1.3 ms |

Shared memory replaces the zlib column with a copy of the pixels. In Ghostty,
`--demo` in over-mini runs at its 60 fps cap (58-61 measured) at 4.9 ms per frame.

## Library

underlay is not on crates.io; take it from git, at a release tag:

```toml
[dependencies]
underlay = { git = "https://github.com/tarilka0gg/underlay", tag = "v0.2.0" }
```

```rust
use underlay::kitty::{Kitty, Transfer};
use underlay::{Options, Style, render};

let picture = image::open("cover.png")?.to_rgba8();
let frame = render(&picture, Style::OverMini, &Options::new(80, 40, (10, 20)));
let mut out = Vec::new();
if let Some(layer) = &frame.layer {
    let mut kitty = Kitty::new(Transfer::Zlib, 1);
    kitty.place(&mut out, layer, 0, 0, frame.cols, frame.layer_rows, true)?;
}
frame.write_text(&mut out, 0, 0);
std::io::Write::write_all(&mut std::io::stdout(), &out)?;
```

If you place the picture yourself (a spinning cover, a 3D view), sample it with
`Samples::from_fn(cols, rows, |x, y| (srgb, coverage))` at 2x4 points per cell and draw it
with `render_samples`; the layer then lines up exactly with your own text.

`Frame` holds the text as cells (character, foreground, background) if you draw it
with your own TUI library, plus the optional layer image. `Frame::write_lines` and
`Kitty::place_here` put a picture at the cursor instead of a fixed place on the screen.
`underlay::term` (Unix) has raw mode, the capability probe and key decoding used by the
viewer. Build the library
alone with `default-features = false`.

**Ghostty note:** Ghostty drops an image under the text once it reaches the last screen
row and that row holds text. Keep the layer off the bottom row (`Options::layer_rows`);
the viewer puts its status line there.

## Credits

The glyph atlases in `assets/` are rendered from [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono)
Bold, © The JetBrains Mono Project Authors, under the SIL Open Font License 1.1
(`tools/make-atlas.py` remakes them).

## Changelog

See [CHANGELOG.md](CHANGELOG.md).

## License

MIT, see [LICENSE](LICENSE).
