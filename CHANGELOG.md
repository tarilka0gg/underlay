# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.2.0] - 2026-12-22

### Added
- Video input: `Samples::from_rgba` and `Samples::from_yuv420` take frames as
  they come from a decoder, `resize_yuv420` enlarges I420 frames (AVX2 where
  the CPU has it), and `render_yuv420_layer` goes from I420 straight to the
  mini layer in one pass.
- Layers can be drawn straight into the terminal's shared memory, and kept
  as premultiplied BGRA for terminals that take it (`Options::premultiplied`).
- `Kitty::ask_replies`, for callers that pace pictures by the
  terminal's answers.
- Shared memory works on macOS.

### Changed
- The mini layer is drawn on several threads, kept between frames, with each
  letter blitted from a list of its lit pixels: about 16 % less CPU per frame
  for the same pixels. Small letters keep their full strength, and letters in
  two-pixel cells have even ink and per-row colour.
- Samples take 8 bytes; styles without text (mini, image) skip the per-cell
  means; stale shared memory is cleaned up.

### Fixed
- A picture that cannot be sent leaves no half escape sequence behind.
- The probe for kitty graphics keeps reading after a first short
  device-attributes answer (seen in Ghostty), so graphics are not missed.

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
