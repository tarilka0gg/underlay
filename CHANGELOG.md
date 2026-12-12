# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.1.1] - 2026-12-12

### Added
- `Samples::from_fn` and `render_samples`: draw samples from your own sampler
  (for example a rotating cover) so the layers line up with text you draw yourself.

## [0.1.0] - 2026-12-12

### Added
- Library: `render` turns an RGBA picture into a text layer and an optional image
  layer for a cell grid; 13 styles (7 layered, 6 text-only), each layered style
  with a text-only fallback.
- Kitty graphics output with three transfers: POSIX shared memory, zlib, direct.
- Terminal helpers (Unix): raw mode, size, a probe for kitty graphics, shared
  memory and cell size, key decoding.
- `underlay` viewer for images, animated GIFs and video (through ffmpeg), a
  `--demo` scene and `--bench`.
