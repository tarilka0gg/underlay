//! Byte-exactness of one underlay tree against another, wired up by
//! `tools/bench/verify.sh`: `base` is the baseline, `new` the tree under
//! test. Every style over several pictures and option sets, drawing into
//! own buffers, caller's buffers and shared memory (`_into`/`_over`), the
//! text escapes, the YUV 4:2:0 paths and the recipes for the GPU drawer
//! must come out the same, cell for cell and byte for byte. Exits nonzero
//! on the first difference found.

use image::{Rgba, RgbaImage};

fn pictures() -> Vec<(&'static str, RgbaImage)> {
    let mut v = Vec::new();
    // smooth gradient with disc and transparent region
    v.push((
        "disc",
        RgbaImage::from_fn(120, 90, |x, y| {
            let (dx, dy) = (x as f32 - 60.0, y as f32 - 45.0);
            if dx * dx + dy * dy < 40.0 * 40.0 {
                Rgba([(x * 2) as u8, (y * 2) as u8, 200, 255])
            } else {
                Rgba([20, 20, 30, 255])
            }
        }),
    ));
    // odd picture with partial alpha
    v.push((
        "alpha-odd",
        RgbaImage::from_fn(137, 83, |x, y| {
            let a = if (x / 7 + y / 5) % 11 == 0 { 0 } else { ((x * 13 + y * 7) % 256) as u8 };
            Rgba([(x * 3 % 256) as u8, (y * 5 % 256) as u8, ((x ^ y) % 256) as u8, a])
        }),
    ));
    // video-like noisy frame
    v.push((
        "noise",
        RgbaImage::from_fn(480, 360, |x, y| {
            let s = (x as u32).wrapping_mul(73) ^ (y as u32).wrapping_mul(151);
            Rgba([(s & 255) as u8, ((s >> 8) & 255) as u8, ((x + y) % 256) as u8, 255])
        }),
    ));
    // tiny
    v.push(("tiny", RgbaImage::from_fn(7, 5, |x, y| Rgba([(x * 40) as u8, (y * 50) as u8, 99, 255]))));
    // white
    v.push(("white", RgbaImage::from_pixel(32, 24, Rgba([255, 255, 255, 255]))));
    v
}

fn opts_for(base: bool) -> Vec<(u16, u16, (u16, u16), Option<u16>, u32, bool)> {
    let _ = base;
    vec![
        (100, 50, (20, 40), None, 8_000_000, false),
        (100, 50, (10, 20), None, 8_000_000, true),
        (37, 13, (9, 15), Some(11), 20_000, false),
        (40, 20, (2, 4), None, 8_000_000, true),
        (40, 20, (2, 5), Some(19), 8_000_000, false),
        (80, 24, (10, 20), Some(24), 80_000, false),
    ]
}

fn planes(w: usize, h: usize, seed: u64, kind: u8) -> Vec<u8> {
    let n = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    let mut s = seed | 1;
    (0..n)
        .map(|i| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            match kind {
                0 => [0u8, 255, 16, 235, 240, 128][(s >> 20) as usize % 6],
                1 => ((i % w) * 255 / w.max(1)) as u8 ^ ((s >> 30) as u8 & 7),
                _ => (s >> 24) as u8,
            }
        })
        .collect()
}

fn compare(label: &str, a: &new::Frame, b: &base::Frame) -> bool {
    let mut ok = true;
    if (a.cols, a.rows, a.layer_rows) != (b.cols, b.rows, b.layer_rows) {
        eprintln!("{label}: frame dims differ: {:?} vs {:?}", (a.cols, a.rows, a.layer_rows), (b.cols, b.rows, b.layer_rows));
        ok = false;
    }
    if a.cells.len() != b.cells.len() {
        eprintln!("{label}: cells len {} vs {}", a.cells.len(), b.cells.len());
        ok = false;
    } else {
        for (i, (x, y)) in a.cells.iter().zip(&b.cells).enumerate() {
            if (x.ch, x.fg, x.bg) != (y.ch, y.fg, y.bg) {
                eprintln!("{label}: cell {i} differs: {x:?} vs {y:?}");
                ok = false;
                break;
            }
        }
    }
    match (&a.layer, &b.layer) {
        (Some(x), Some(y)) => {
            if x.dimensions() != y.dimensions() || x.as_raw() != y.as_raw() {
                let at = x.as_raw().iter().zip(y.as_raw()).position(|(p, q)| p != q);
                eprintln!(
                    "{label}: layer differs dims {:?} vs {:?}, first byte {:?} (len {} vs {})",
                    x.dimensions(), y.dimensions(), at, x.as_raw().len(), y.as_raw().len()
                );
                ok = false;
            }
        }
        (None, None) => {}
        _ => {
            eprintln!("{label}: layer presence differs");
            ok = false;
        }
    }
    let (mut ta, mut tb) = (Vec::new(), Vec::new());
    a.write_text(&mut ta, 3, 5);
    b.write_text(&mut tb, 3, 5);
    if ta != tb {
        eprintln!("{label}: write_text differs ({} vs {} bytes)", ta.len(), tb.len());
        // find first differing byte
        let at = ta.iter().zip(&tb).position(|(p, q)| p != q).unwrap_or(ta.len().min(tb.len()));
        eprintln!("  at {at}: new={:?} base={:?}", &ta[at.saturating_sub(20)..ta.len().min(at + 40)].escape_ascii().to_string(), &tb[at.saturating_sub(20)..tb.len().min(at + 40)].escape_ascii().to_string());
        ok = false;
    }
    let (mut la, mut lb) = (Vec::new(), Vec::new());
    a.write_lines(&mut la);
    b.write_lines(&mut lb);
    if la != lb {
        eprintln!("{label}: write_lines differs ({} vs {} bytes)", la.len(), lb.len());
        ok = false;
    }
    ok
}

fn main() {
    let mut failures = 0usize;
    let mut checks = 0usize;
    let pics = pictures();
    for (name, pic) in &pics {
        for (i, &(cols, rows, cell, lrows, max_px, premul)) in opts_for(false).iter().enumerate() {
            for style in new::Style::ALL {
                let new_style = map_style(style.name());
                let base_style = map_base_style(style.name());
                let mut bo = base::Options::new(cols, rows, cell);
                bo.layer_rows = lrows;
                bo.max_layer_pixels = max_px;
                bo.premultiplied = premul;
                let mut no = new::Options::new(cols, rows, cell);
                no.layer_rows = lrows;
                no.max_layer_pixels = max_px;
                no.premultiplied = premul;
                let a = new::render(pic, new_style, &no);
                let b = base::render(pic, base_style, &bo);
                checks += 1;
                if !compare(&format!("render picture={name} opts={i} style={}", style.name()), &a, &b) {
                    failures += 1;
                }
            }
        }
    }
    // Samples/render_samples and into/over, layer_size
    for (name, pic) in &pics {
        for (i, &(cols, rows, cell, lrows, max_px, premul)) in opts_for(false).iter().enumerate() {
            let mut bo = base::Options::new(cols, rows, cell);
            bo.layer_rows = lrows;
            bo.max_layer_pixels = max_px;
            bo.premultiplied = premul;
            let mut no = new::Options::new(cols, rows, cell);
            no.layer_rows = lrows;
            no.max_layer_pixels = max_px;
            no.premultiplied = premul;
            let bn = base::Samples::new(pic, cols as usize, rows as usize, cell);
            let nn = new::Samples::new(pic, cols as usize, rows as usize, cell);
            let br = base::Samples::from_rgba(pic, cols as usize, rows as usize, 3, 5);
            let nr = new::Samples::from_rgba(pic, cols as usize, rows as usize, 3, 5);
            for style in new::Style::ALL {
                let new_style = map_style(style.name());
                let base_style = map_base_style(style.name());
                checks += 1;
                if let (Some(bd), Some(nd)) = (base::layer_size(&bn, base_style, &bo), new::layer_size(&nn, new_style, &no)) {
                    if bd != nd { eprintln!("layer_size differs {name} {i} {:?}", style.name()); failures += 1; }
                } else if base::layer_size(&bn, base_style, &bo).is_some() != new::layer_size(&nn, new_style, &no).is_some() {
                    eprintln!("layer_size presence differs {name} {i} {:?}", style.name()); failures += 1; }
                let a = new::render_samples(&nn, new_style, &no);
                let b = base::render_samples(&bn, base_style, &bo);
                if !compare(&format!("render_samples picture={name} opts={i} style={}", style.name()), &a, &b) { failures += 1; }
                let a2 = new::render_samples(&nr, new_style, &no);
                let b2 = base::render_samples(&br, base_style, &bo);
                if !compare(&format!("render_samples(from_rgba) picture={name} opts={i} style={}", style.name()), &a2, &b2) { failures += 1; }
                // into/over
                if let Some((w, h)) = new::layer_size(&nn, new_style, &no) {
                    let n = w as usize * h as usize * 4;
                    let mut ba = vec![0u8; n];
                    let mut na = vec![0u8; n];
                    let bf = base::render_samples_into(&bn, base_style, &bo, &mut ba);
                    let nf = new::render_samples_into(&nn, new_style, &no, &mut na);
                    if ba != na {
                        eprintln!("render_samples_into differs {name} {i} {:?}", style.name());
                        failures += 1;
                    }
                    checks += 1;
                    let _ = (bf, nf);
                    let mut ba2 = vec![0xC3u8; n];
                    let mut na2 = vec![0xC3u8; n];
                    let _ = base::render_samples_over(&bn, base_style, &bo, &mut ba2);
                    let _ = new::render_samples_over(&nn, new_style, &no, &mut na2);
                    if ba2 != na2 {
                        eprintln!("render_samples_over differs {name} {i} {:?}", style.name());
                        failures += 1;
                    }
                    checks += 1;
                }
            }
        }
    }
    // from_fn / recipes / yuv420 / resize
    let s_bf = base::Samples::from_fn(30, 15, |x, y| {
        let (dx, dy) = (x as f32 - 30.0, (y as f32 - 30.0) / 2.0);
        let inside = dx * dx + dy * dy < 20.0 * 20.0;
        ([200.0, 120.0, 40.0], if inside { 1.0 } else { 0.0 })
    });
    let s_nf = new::Samples::from_fn(30, 15, |x, y| {
        let (dx, dy) = (x as f32 - 30.0, (y as f32 - 30.0) / 2.0);
        let inside = dx * dx + dy * dy < 20.0 * 20.0;
        ([200.0, 120.0, 40.0], if inside { 1.0 } else { 0.0 })
    });
    for style in new::Style::ALL {
        let mut bo = base::Options::new(1, 1, (8, 16));
        bo.layer_rows = Some(14);
        let mut no = new::Options::new(1, 1, (8, 16));
        no.layer_rows = Some(14);
        let a = new::render_samples(&s_nf, map_style(style.name()), &no);
        let b = base::render_samples(&s_bf, map_base_style(style.name()), &bo);
        checks += 1;
        if !compare(&format!("render_samples(from_fn) {}", style.name()), &a, &b) { failures += 1; }
    }
    let cases = [
        (848u16, 208u16, 208u16, (2u16, 5u16), 1645usize, 832usize, 0usize, 0usize),
        (100, 30, 30, (2, 5), 137, 64, 31, 28),
        (100, 30, 22, (2, 5), 300, 200, 7, 4),
        (100, 30, 30, (2, 4), 201, 118, 0, 2),
        (40, 12, 12, (2, 9), 80, 48, 0, 0),
        (60, 20, 20, (9, 20), 120, 80, 0, 0),
    ];
    for (i, &(cols, rows, lrows, cell, w, h, left, top)) in cases.iter().enumerate() {
        for kind in 0..3u8 {
            for premul in [false, true] {
                let p = planes(w, h, i as u64 * 7 + u64::from(kind) + 1, kind);
                let mut bo = base::Options::new(cols, rows, cell);
                bo.layer_rows = Some(lrows);
                bo.premultiplied = premul;
                let mut no = new::Options::new(cols, rows, cell);
                no.layer_rows = Some(lrows);
                no.premultiplied = premul;
                let bs = base::Samples::from_yuv420(&p, w as u32, h as u32, cols as usize, rows as usize, left, top);
                let ns = new::Samples::from_yuv420(&p, w as u32, h as u32, cols as usize, rows as usize, left, top);
                let a = new::render_samples(&ns, new::Style::Mini, &no);
                let b = base::render_samples(&bs, base::Style::Mini, &bo);
                checks += 1;
                if !compare(&format!("from_yuv420 case {i} kind {kind} premul {premul}"), &a, &b) { failures += 1; }
                if let (Some((lw, lh)), Some((blw, blh))) = (new::layer_size(&ns, new::Style::Mini, &no), base::layer_size(&bs, base::Style::Mini, &bo)) {
                    let n = lw as usize * lh as usize * 4;
                    let mut got = vec![0xC3u8; n];
                    let mut want = vec![0u8; n];
                    assert!(blw == lw && blh == lh);
                    let _ = base::render_samples_over(&bs, base::Style::Mini, &bo, &mut want);
                    assert!(new::render_yuv420_layer(&p, (w as u32, h as u32), (left, top), new::Style::Mini, &no, &mut got));
                    if want != got {
                        eprintln!("render_yuv420_layer differs case {i} kind {kind} premul {premul}");
                        failures += 1;
                    }
                    checks += 1;
                }
                let mut outs = Vec::new();
                let mut outb = Vec::new();
                let (okn, okb) = (new::resize_yuv420(&p, (w as u32, h as u32), (cols as u32, rows as u32), &mut outs), base::resize_yuv420(&p, (w as u32, h as u32), (cols as u32, rows as u32), &mut outb));
                if okn != okb || outs != outb {
                    eprintln!("resize_yuv420 differs case {i} kind {kind}");
                    failures += 1;
                }
                checks += 1;
                assert_eq!(new::i420_len((w as u32, h as u32)), base::i420_len((w as u32, h as u32)));
            }
        }
    }
    // recipes
    for style in [new::Style::Mini, new::Style::OverMini, new::Style::EdgeMini, new::Style::OverBraille] {
        let bo = base::Options::new(100, 30, (2, 5));
        let no = new::Options::new(100, 30, (2, 5));
        let br = base::yuv420_recipe((200, 120), (0, 0), map_base_style(style.name()), &bo);
        let nr = new::yuv420_recipe((200, 120), (0, 0), map_style(style.name()), &no);
        checks += 1;
        match (br, nr) {
            (Some(a), Some(b)) if a.width == b.width && a.height == b.height && a.bands == b.bands && a.cell == b.cell && a.tone == b.tone && a.ink == b.ink => {}
            (None, None) => {}
            (a, b) => { eprintln!("recipe differs {:?}: {:?} vs {:?}", style.name(), a.map(|r| (r.width, r.height, r.bands, r.cell, r.tone.len(), r.ink.len())), b.map(|r| (r.width, r.height, r.bands, r.cell, r.tone.len(), r.ink.len()))); failures += 1; }
        }
    }
    println!("checks={checks} failures={failures}");
    if failures > 0 { std::process::exit(1); }
}

fn map_base_style(name: &str) -> base::Style {
    match name {
        "over-mini" => base::Style::OverMini,
        "mini" => base::Style::Mini,
        "over-braille" => base::Style::OverBraille,
        "edge-mini" => base::Style::EdgeMini,
        "edge-braille" => base::Style::EdgeBraille,
        "braille-letters" => base::Style::BrailleLetters,
        "image" => base::Style::Image,
        "ascii" => base::Style::Ascii,
        "edge" => base::Style::Edge,
        "braille" => base::Style::Braille,
        "mix" => base::Style::Mix,
        "hybrid" => base::Style::Hybrid,
        "half" => base::Style::Half,
        other => panic!("{other}"),
    }
}

fn map_style(name: &str) -> new::Style {
    match name {
        "over-mini" => new::Style::OverMini,
        "mini" => new::Style::Mini,
        "over-braille" => new::Style::OverBraille,
        "edge-mini" => new::Style::EdgeMini,
        "edge-braille" => new::Style::EdgeBraille,
        "braille-letters" => new::Style::BrailleLetters,
        "image" => new::Style::Image,
        "ascii" => new::Style::Ascii,
        "edge" => new::Style::Edge,
        "braille" => new::Style::Braille,
        "mix" => new::Style::Mix,
        "hybrid" => new::Style::Hybrid,
        "half" => new::Style::Half,
        other => panic!("{other}"),
    }
}
