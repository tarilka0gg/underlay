//! Time one video frame through the fine mini layer at a full-screen size:
//! `cargo run --release --example bench_mini [picture_w picture_h]`.
use image::{Rgba, RgbaImage};
use std::time::Instant;
use underlay::{Options, Samples, Style, render, render_samples};

fn time(name: &str, mut f: impl FnMut() -> underlay::Frame) {
    let (mut best, mut total, n) = (f64::MAX, 0.0, 30);
    let mut hash = 0u64;
    for _ in 0..n {
        let t = Instant::now();
        let frame = f();
        let ms = t.elapsed().as_secs_f64() * 1e3;
        hash = frame.layer.as_ref().map_or(0, |l| l.as_raw().iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3)));
        best = best.min(ms);
        total += ms;
    }
    println!("{name}: best {best:.1} ms, mean {:.1} ms, layer hash {hash:016x}", total / n as f64);
}

fn main() {
    let a: Vec<u32> = std::env::args().skip(1).filter_map(|s| s.parse().ok()).collect();
    let (pw, ph) = (a.first().copied().unwrap_or(1500), a.get(1).copied().unwrap_or(660));
    // 250x55 terminal cells of 10x25 px, drawn 3x finer (as ytcli's scale = 3)
    let (cols, rows, cell) = (750u16, 165u16, (3u16, 8u16));
    let picture = RgbaImage::from_fn(pw, ph, |x, y| Rgba([(x * 7 % 256) as u8, (y * 3 % 256) as u8, ((x ^ y) % 256) as u8, 255]));
    let mut opts = Options::new(cols, rows, cell);
    opts.max_layer_pixels = 4_000_000;
    time(&format!("render {pw}x{ph}"), || render(&picture, Style::Mini, &opts));
    // the picture already at the sample grid, as a video decoder can deliver it
    let (gw, gh) = (usize::from(cols) * 2, usize::from(rows) * 4);
    let s0 = Samples::from_fn(usize::from(cols), usize::from(rows), |x, y| {
        let p = picture.get_pixel((x * pw as usize / gw) as u32, (y * ph as usize / gh) as u32);
        ([f32::from(p[0]), f32::from(p[1]), f32::from(p[2])], 1.0)
    });
    time("render_samples only", || render_samples(&s0, Style::Mini, &opts));
    // the same grid from an I420 frame, as ytcli gets it from ffmpeg
    let (fw, fh) = (1467u32, 660u32);
    let planes = vec![128u8; (fw * fh) as usize + 2 * (fw.div_ceil(2) * fh.div_ceil(2)) as usize];
    let t = Instant::now();
    for _ in 0..30 { std::hint::black_box(Samples::from_yuv420(&planes, fw, fh, usize::from(cols), usize::from(rows), 16, 0)); }
    println!("from_yuv420 {fw}x{fh}: {:.1} ms", t.elapsed().as_secs_f64() * 1e3 / 30.0);
    let rgba = RgbaImage::new(fw, fh);
    let t = Instant::now();
    for _ in 0..30 { std::hint::black_box(Samples::from_rgba(&rgba, usize::from(cols), usize::from(rows), 16, 0)); }
    println!("from_rgba {fw}x{fh}: {:.1} ms", t.elapsed().as_secs_f64() * 1e3 / 30.0);
    let t = Instant::now();
    for _ in 0..30 { std::hint::black_box(RgbaImage::new(2250, 1320)); }
    println!("12 MB zeroed image: {:.1} ms", t.elapsed().as_secs_f64() * 1e3 / 30.0);
    time("render_samples (no resize)", || {
        let s = Samples::from_fn(usize::from(cols), usize::from(rows), |x, y| {
            let p = picture.get_pixel((x * pw as usize / gw) as u32, (y * ph as usize / gh) as u32);
            ([f32::from(p[0]), f32::from(p[1]), f32::from(p[2])], 1.0)
        });
        render_samples(&s, Style::Mini, &opts)
    });
}
