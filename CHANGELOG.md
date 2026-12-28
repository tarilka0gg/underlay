# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Pictures cost much less CPU, with the same bytes: Braille layers about 80 %
  less than 0.3.0, half-size letters about two thirds (partly transparent
  pictures less), the text styles and the `image` style about half, a photo
  shrunk for the `image` style 80 %.
- Video in finer letters is drawn a row of cells at a time, without samples of
  the whole frame: about a quarter of the CPU, and 3 to 9 MB less memory.
- Plain loops that the compiler vectorizes, in place of most code written for
  AVX2 by hand. That stays only where it is several times faster: letters one
  pixel wide (4x video) and enlarging video.
- Direct transfer encodes base64 straight into the output: a third of the
  time, and no second copy of the picture in memory.

### Added
- `cargo run --release --example bench`: CPU, wall time and peak memory of
  every style, and a hash of what was drawn. It replaces `bench_mini`.

### Fixed
- `underlay --bench` measures every style over the same picture.

## [0.3.0] - 2026-12-23

### Added
- Pictures drawn by another program, a GPU for one: `Buffer`, `place_ready` and
  `yuv420_recipe`, which says how the mini styles are drawn so that the bytes are
  the same; `render_text` draws only the text over such a layer.
- `Buffer::create_apart`: memory the compositor can show itself, for terminals
  that answer `Buffer::query` (underterm).
- `underlay --print`: a picture between the lines of a shell, or as text into a
  file. In the library: `Kitty::place_here`, `Frame::write_lines` and
  `term::probe_inline`.
- The viewer takes several files (up and down), and plays animated PNG and WebP.

### Changed
- `mini` is drawn sixteen columns at a time: a 1696x832 picture takes 1.07 ms
  instead of 1.40, the same bytes.
- The viewer sends a still picture once, not every second, and follows a change
  of the font size.
- Drawing into shared memory costs less (12 MB picture: 0.7 ms), and after a
  window grows the drawing buffers are reused again.
- The probe returns as soon as everything is answered, 60 ms sooner.

### Fixed
- A full `/dev/shm` (64 MB in most containers) ended the program with SIGBUS;
  now it is an error, and the viewer goes on with zlib.
- Two `Kitty` slots of one id took each other's shared memory, and a name left by
  a dead process of the same pid made every picture fail.
- Late graphics replies were read as keys (Esc quit the viewer), other late
  replies cost the probe its whole timeout, and tmux's pane title was replaced.
- Transparent pixels darkened the edges of pictures.
- Photos follow their EXIF turn. Videos with a turn did not open; ones without
  square pixels were squeezed. Videos loop without a gap, and a file with one
  frame, or none that decodes, no longer starts ffmpeg over and over.
- A panic in a drawing job waits for the other threads before it unwinds.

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
