//! What underlay costs: CPU time over all threads, wall time and peak memory.
//!
//!   cargo run --release --example bench [-- PART_OF_A_CASE_NAME]
//!
//! Every case runs in a process of its own, so its peak memory is its own.
//! The hash covers all that was drawn: same hash, same picture. Linux only.

use image::{Rgba, RgbaImage};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};
use underlay::kitty::{Kitty, Transfer};
use underlay::{Options, Samples, Style};

type Case = (String, Box<dyn FnMut(Option<&mut DefaultHasher>)>);

fn picture(w: u32, h: u32, see_through: bool) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| {
        let noise = (x.wrapping_mul(73) ^ y.wrapping_mul(151)) % 32;
        let alpha = if see_through && (x / 40 + y / 40) % 3 == 0 { 0 } else { 255 };
        Rgba([(x * 200 / w + noise) as u8, (y * 200 / h + noise) as u8, ((x / 9) ^ (y / 7)) as u8, alpha])
    })
}

fn video(w: u32, h: u32) -> Vec<u8> {
    (0..underlay::i420_len((w, h)) as u32).map(|i| (16 + (i % w) * 180 / w + i.wrapping_mul(2_654_435_761) % 40) as u8).collect()
}

/// Everything there is to time; nothing is made before its case runs.
fn cases() -> Vec<Case> {
    let mut all: Vec<Case> = Vec::new();
    let sizes = [("small", (80, 24), (10, 20)), ("large", (250, 55), (10, 25))];
    for (size, (cols, rows), cell) in sizes {
        let opts = Options::new(cols, rows, cell);
        let (across, down) = (usize::from(cols), usize::from(rows));
        for style in Style::ALL {
            // a video frame: planes, samples, layer, text
            let (mut planes, mut layer, mut out) = (Vec::new(), Vec::new(), Vec::new());
            all.push((format!("video {size} {}", style.name()), Box::new(move |hash| {
                let (w, h) = (u32::from(cols) * 2, u32::from(rows) * 4);
                if planes.is_empty() {
                    planes = video(w, h);
                }
                let samples = Samples::from_yuv420(&planes, w, h, across, down, 0, 0);
                if let Some((w, h)) = underlay::layer_size(&samples, style, &opts) {
                    layer.resize((w * h * 4) as usize, 0);
                }
                out.clear();
                underlay::render_samples_over(&samples, style, &opts, &mut layer).write_text(&mut out, 0, 0);
                note(hash, (&layer, &out));
            })));
        }
    }
    for (name, w, h, see_through) in [("up", 160, 120, false), ("down", 1920, 1080, false), ("down see-through", 1280, 720, true)] {
        for style in [Style::Ascii, Style::OverMini, Style::Image] {
            let mut source = None;
            all.push((format!("picture {name} {}", style.name()), Box::new(move |hash| {
                let source = source.get_or_insert_with(|| picture(w, h, see_through));
                let frame = underlay::render(source, style, &Options::new(100, 50, (10, 20)));
                let mut out = Vec::new();
                frame.write_text(&mut out, 0, 0);
                note(hash, (frame.layer.as_ref().map(|l| l.as_raw()), &out));
            })));
        }
    }
    // ytcli's finer letters: only the layer, straight from the planes
    let finer = [("2x", 500, 106, (5, 13), 0), ("2x margins", 500, 106, (5, 13), 80), ("3x", 833, 172, (3, 8), 0), ("4x", 848, 208, (2, 5), 0),
        // on 6x13 px terminal cells: 2x, and 3x and finer
        ("3x7", 565, 148, (3, 7), 0), ("2x4", 848, 260, (2, 4), 0)];
    for (scale, cols, rows, cell, margin) in finer {
        let (mut planes, mut layer) = (Vec::new(), Vec::new());
        all.push((format!("video {scale} letters"), Box::new(move |hash| {
            let opts = Options { premultiplied: true, ..Options::new(cols, rows, cell) };
            let size = (u32::from(cols) * 2 - margin * 2, u32::from(rows) * 4);
            if planes.is_empty() {
                planes = video(size.0, size.1);
            }
            let (w, h) = underlay::layer_size_for(Style::Mini, &opts).unwrap();
            layer.resize((w * h * 4) as usize, 0);
            assert!(underlay::render_yuv420_layer(&planes, size, (margin as usize, 0), Style::Mini, &opts, &mut layer));
            note(hash, &layer);
        })));
    }
    let (mut small, mut large) = (Vec::new(), Vec::new());
    all.push(("video enlarged".into(), Box::new(move |hash| {
        if small.is_empty() {
            small = video(854, 480);
        }
        underlay::resize_yuv420(&small, (854, 480), (1666, 688), &mut large);
        note(hash, &large);
    })));
    for transfer in [Transfer::Direct, Transfer::Zlib, Transfer::Shared] {
        let mut source = None;
        all.push((format!("send {}", transfer.name()), Box::new(move |hash| {
            let source = source.get_or_insert_with(|| picture(1000, 1000, false));
            let mut out = Vec::new();
            Kitty::new(transfer, 1).place(&mut out, source, 0, 0, 100, 50, true).unwrap();
            if transfer == Transfer::Shared {
                underlay::kitty::delete_all(&mut out);
            } else {
                note(hash, &out);
            }
        })));
    }
    all
}

/// Hashing costs more than drawing: not done while timing.
fn note(hash: Option<&mut DefaultHasher>, drawn: impl Hash) {
    let drawn = std::hint::black_box(drawn);
    if let Some(hash) = hash {
        drawn.hash(hash);
    }
}

/// CPU seconds of the whole process so far, ended threads included.
fn cpu() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let ticks: Vec<f64> = stat.rsplit(") ").next().unwrap().split(' ').skip(11).take(2).map(|n| n.parse().unwrap()).collect();
    (ticks[0] + ticks[1]) / 100.0
}

fn peak_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<f64>().unwrap() / 1024.0
}

fn run(name: &str) {
    let (_, mut draw) = cases().into_iter().find(|(n, _)| n == name).unwrap();
    let mut hash = DefaultHasher::new();
    draw(Some(&mut hash));
    let (start, cpu_start, mut frames) = (Instant::now(), cpu(), 0);
    while start.elapsed() < Duration::from_millis(600) {
        draw(None);
        frames += 1;
    }
    let per = |seconds: f64| seconds * 1e3 / f64::from(frames);
    let (wall, cpu) = (per(start.elapsed().as_secs_f64()), per(cpu() - cpu_start));
    println!("{name:34} {cpu:8.3} {wall:8.3} {:7.1}  {:016x}", peak_mb(), hash.finish());
}

fn main() {
    let wanted = std::env::args().nth(1).unwrap_or_default();
    if let Some(name) = std::env::var_os("BENCH_CASE") {
        return run(&name.into_string().unwrap());
    }
    println!("{:34} {:>8} {:>8} {:>7}  hash", "case", "cpu ms", "wall ms", "peak MB");
    for (name, _) in cases().iter().filter(|(n, _)| n.contains(&wanted)) {
        std::process::Command::new(std::env::current_exe().unwrap()).env("BENCH_CASE", name).status().unwrap();
    }
}
