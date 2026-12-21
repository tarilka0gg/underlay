//! `underlay`: show images, GIFs and video in the terminal in two layers.

use image::{AnimationDecoder, ImageFormat, ImageReader, RgbaImage};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use underlay::kitty::{Kitty, Transfer};
use underlay::{Options, Style, render};

const HELP: &str = "underlay - terminal pictures in two layers: letters on top, an image under them

usage: underlay [options] FILE      image, animated GIF, or video (needs ffmpeg)
       underlay [options] --demo    animated test scene
       underlay --bench [N] [--size COLSxROWS] [--cell WxH] [FILE]

options:
  -s, --style NAME      start style (see --list); default over-mini
  -t, --transfer KIND   shm, zlib or direct (default: shm when the terminal can, else zlib)
      --fps N           frame cap for video and the demo (default 60)
      --list            list the styles
  -h, --help

keys: left/right or tab  style    space  pause    f  fps cap    q  quit

Layered styles need kitty graphics (kitty, Ghostty, WezTerm, Konsole); elsewhere
they fall back to the nearest text style.";

struct Args {
    file: Option<PathBuf>,
    demo: bool,
    style: Style,
    transfer: Option<Transfer>,
    fps: u32,
    bench: Option<usize>,
    size: (u16, u16),
    cell: (u16, u16),
}

fn pair(text: &str) -> Option<(u16, u16)> {
    let (a, b) = text.split_once('x')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        file: None,
        demo: false,
        style: Style::OverMini,
        transfer: None,
        fps: 60,
        bench: None,
        size: (100, 50),
        cell: (10, 20),
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            "--list" => {
                for style in Style::ALL {
                    let layer = if style.has_layer() { "layer" } else { "text " };
                    println!("{:16} {layer}  {}", style.name(), style.description());
                }
                std::process::exit(0);
            }
            "--demo" => args.demo = true,
            "-s" | "--style" => {
                let name = value("--style")?;
                args.style =
                    Style::from_name(&name).ok_or(format!("unknown style {name:?}, see --list"))?;
            }
            "-t" | "--transfer" => {
                args.transfer = Some(match value("--transfer")?.as_str() {
                    "shm" => Transfer::Shared,
                    "zlib" => Transfer::Zlib,
                    "direct" => Transfer::Direct,
                    other => return Err(format!("unknown transfer {other:?}")),
                })
            }
            "--fps" => {
                args.fps = value("--fps")?
                    .parse()
                    .map_err(|_| "--fps needs a number")?
            }
            "--bench" => {
                args.bench = Some(match it.peek().and_then(|n| n.parse().ok()) {
                    Some(n) => {
                        it.next();
                        n
                    }
                    None => 30,
                })
            }
            "--size" => args.size = pair(&value("--size")?).ok_or("--size wants COLSxROWS")?,
            "--cell" => args.cell = pair(&value("--cell")?).ok_or("--cell wants WxH")?,
            _ if arg.starts_with('-') && arg != "-" => return Err(format!("unknown option {arg}")),
            _ => args.file = Some(PathBuf::from(arg)),
        }
    }
    if args.file.is_none() && !args.demo && args.bench.is_none() {
        return Err("give a FILE or --demo (see --help)".into());
    }
    args.fps = args.fps.max(1);
    Ok(args)
}

// ---------------------------------------------------------------- sources

/// Moving pictures hand out a counter that changes with every new frame.
enum Source {
    Still(Arc<RgbaImage>),
    Animation {
        frames: Vec<(Arc<RgbaImage>, Duration)>,
        total: Duration,
    },
    Video(Video),
    Demo,
}

impl Source {
    fn open(path: &Path) -> Result<Source, String> {
        let reader = ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        match reader.format() {
            Some(ImageFormat::Gif) => {
                let file =
                    io::BufReader::new(std::fs::File::open(path).map_err(|e| e.to_string())?);
                let decoder =
                    image::codecs::gif::GifDecoder::new(file).map_err(|e| e.to_string())?;
                let frames: Vec<_> = decoder
                    .into_frames()
                    .collect_frames()
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|f| {
                        let (n, d) = f.delay().numer_denom_ms();
                        let delay = Duration::from_millis(u64::from(n / d.max(1)).max(20));
                        (Arc::new(f.into_buffer()), delay)
                    })
                    .collect();
                if frames.len() == 1 {
                    return Ok(Source::Still(frames.into_iter().next().unwrap().0));
                }
                let total = frames.iter().map(|f| f.1).sum();
                Ok(Source::Animation { frames, total })
            }
            Some(_) => Ok(Source::Still(Arc::new(
                reader
                    .decode()
                    .map_err(|e| format!("{}: {e}", path.display()))?
                    .to_rgba8(),
            ))),
            None => Video::open(path).map(Source::Video),
        }
    }

    /// The picture to show at `t` and an id that changes when it does.
    fn frame(&mut self, t: Duration, paused: bool) -> (Arc<RgbaImage>, u64) {
        match self {
            Source::Still(image) => (Arc::clone(image), 0),
            Source::Animation { frames, total } => {
                let mut left =
                    Duration::from_nanos((t.as_nanos() % total.as_nanos().max(1)) as u64);
                for (i, (image, delay)) in frames.iter().enumerate() {
                    if left < *delay {
                        return (Arc::clone(image), i as u64);
                    }
                    left -= *delay;
                }
                (Arc::clone(&frames[0].0), 0)
            }
            Source::Video(video) => video.latest(paused),
            Source::Demo => {
                let ms = t.as_millis() as u64;
                (Arc::new(demo_scene(480, 360, t.as_secs_f32())), ms)
            }
        }
    }

    fn is_moving(&self) -> bool {
        !matches!(self, Source::Still(_))
    }
}

/// ffmpeg decodes at the video's own pace (`-re`); the viewer shows the newest frame.
struct Video {
    path: PathBuf,
    size: (u32, u32),
    child: Option<Child>,
    shared: Arc<Mutex<(Arc<RgbaImage>, u64)>>,
    paused: bool,
}

impl Video {
    fn open(path: &Path) -> Result<Video, String> {
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .map_err(|e| {
                format!(
                    "{}: not an image, and ffprobe is unavailable ({e})",
                    path.display()
                )
            })?;
        let text = String::from_utf8_lossy(&probe.stdout);
        let (w, h) = text
            .lines()
            .next()
            .and_then(|l| l.split_once(','))
            .and_then(|(w, h)| Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?)))
            .ok_or(format!(
                "{}: no picture or video stream found",
                path.display()
            ))?;
        // decode no larger than needed; even sizes for the scaler
        let scale = (960.0 / w.max(1) as f32).min(1.0);
        let size = (
            ((w as f32 * scale) as u32 / 2 * 2).max(2),
            ((h as f32 * scale) as u32 / 2 * 2).max(2),
        );
        let mut video = Video {
            path: path.to_owned(),
            size,
            child: None,
            shared: Arc::new(Mutex::new((Arc::new(RgbaImage::new(size.0, size.1)), 0))),
            paused: false,
        };
        video.start()?;
        Ok(video)
    }

    fn start(&mut self) -> Result<(), String> {
        let (w, h) = self.size;
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-re", "-i"])
            .arg(&self.path)
            .args([
                "-an",
                "-vf",
                &format!("scale={w}:{h}"),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            while stdout.read_exact(&mut buf).is_ok() {
                let image = RgbaImage::from_raw(w, h, buf.clone()).expect("frame size");
                let mut slot = shared.lock().unwrap_or_else(|e| e.into_inner());
                slot.1 += 1;
                slot.0 = Arc::new(image);
            }
        });
        self.child = Some(child);
        Ok(())
    }

    fn signal(&self, stop: bool) {
        if let Some(child) = &self.child
            && let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32)
        {
            let sig = if stop {
                rustix::process::Signal::STOP
            } else {
                rustix::process::Signal::CONT
            };
            let _ = rustix::process::kill_process(pid, sig);
        }
    }

    fn latest(&mut self, paused: bool) -> (Arc<RgbaImage>, u64) {
        if paused != self.paused {
            self.paused = paused;
            self.signal(paused);
        }
        // loop at the end
        if let Some(child) = &mut self.child
            && let Ok(Some(_)) = child.try_wait()
        {
            let _ = self.start();
        }
        let slot = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        (Arc::clone(&slot.0), slot.1)
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Animated test picture: a lit sphere, orbiting rings and a gradient sky.
fn demo_scene(w: u32, h: u32, t: f32) -> RgbaImage {
    let (cx, cy, radius) = (w as f32 * 0.5, h as f32 * 0.52, h as f32 * 0.3);
    let light = [(t * 0.7).cos() * 0.6, -0.5, (t * 0.7).sin() * 0.6 + 0.6];
    let norm = (light[0] * light[0] + light[1] * light[1] + light[2] * light[2]).sqrt();
    let light = light.map(|v| v / norm);
    RgbaImage::from_fn(w, h, |x, y| {
        let (fx, fy) = (x as f32, y as f32);
        let (dx, dy) = ((fx - cx) / radius, (fy - cy) / radius);
        let d2 = dx * dx + dy * dy;
        // tilted ring around the sphere
        let ring_y = (fy - cy) / radius - (fx - cx) / radius * 0.25 * (t * 0.5).sin();
        let ring = ((dx * dx / 2.9 + ring_y * ring_y * 9.0).sqrt() - 1.0).abs() < 0.05;
        let in_front = ring_y > 0.0 || d2 > 1.0;
        if ring && in_front {
            let k = 0.5 + 0.5 * (dx * 3.0 - t * 2.0).sin();
            return image::Rgba([255, (150.0 + 100.0 * k) as u8, (60.0 * k) as u8, 255]);
        }
        if d2 < 1.0 {
            let dz = (1.0 - d2).sqrt();
            let lambert = (dx * light[0] + dy * light[1] + dz * light[2]).max(0.0);
            let spec = lambert.powi(24);
            let stripes = 0.85 + 0.15 * ((dy * 7.0 + t).sin());
            let c = [70.0, 150.0, 255.0]
                .map(|v: f32| (v * (0.12 + 0.88 * lambert) * stripes + 255.0 * spec).min(255.0));
            return image::Rgba([c[0] as u8, c[1] as u8, c[2] as u8, 255]);
        }
        let sky = fy / h as f32;
        let stars = ((x.wrapping_mul(73) ^ y.wrapping_mul(151)) % 211 == 0) as u8 * 160;
        image::Rgba([
            (20.0 + 50.0 * sky) as u8 | stars,
            (12.0 + 20.0 * sky) as u8 | stars,
            (40.0 + 30.0 * (1.0 - sky)) as u8 | stars,
            255,
        ])
    })
}

// ---------------------------------------------------------------- bench

fn bench(args: &Args, n: usize) -> Result<(), String> {
    let picture = match &args.file {
        Some(path) => Source::open(path)?.frame(Duration::ZERO, false).0,
        None => Arc::new(demo_scene(480, 360, 1.0)),
    };
    let (cols, rows) = args.size;
    println!(
        "{cols}x{rows} cells of {}x{} px, {n} frames per style (ms per frame)",
        args.cell.0, args.cell.1
    );
    println!(
        "{:16} {:>7} {:>7} {:>7} {:>9}",
        "style", "render", "zlib", "direct", "zlib KB"
    );
    let options = Options::new(cols, rows, args.cell);
    for style in Style::ALL {
        let (mut t_render, mut t_zlib, mut t_direct, mut bytes) = (0.0, 0.0, 0.0, 0);
        for _ in 0..n {
            let start = Instant::now();
            let frame = render(&picture, style, &options);
            let mut out = Vec::new();
            frame.write_text(&mut out, 0, 0);
            t_render += start.elapsed().as_secs_f64();
            if let Some(layer) = &frame.layer {
                let mut out = Vec::new();
                let start = Instant::now();
                Kitty::new(Transfer::Zlib, 1)
                    .place(&mut out, layer, 0, 0, cols, rows, true)
                    .map_err(|e| e.to_string())?;
                t_zlib += start.elapsed().as_secs_f64();
                bytes += out.len();
                let start = Instant::now();
                Kitty::new(Transfer::Direct, 1)
                    .place(&mut Vec::new(), layer, 0, 0, cols, rows, true)
                    .map_err(|e| e.to_string())?;
                t_direct += start.elapsed().as_secs_f64();
            }
        }
        let ms = |t: f64| t * 1000.0 / n as f64;
        let layer = style.has_layer();
        let cell = |t: f64| {
            if layer {
                format!("{:7.2}", ms(t))
            } else {
                format!("{:>7}", "-")
            }
        };
        println!(
            "{:16} {:7.2} {} {} {:>9}",
            style.name(),
            ms(t_render),
            cell(t_zlib),
            cell(t_direct),
            if layer {
                (bytes / n / 1024).to_string()
            } else {
                "-".into()
            }
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- viewer

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("underlay: {message}");
            std::process::exit(2);
        }
    };
    if let Some(n) = args.bench {
        if let Err(message) = bench(&args, n.max(1)) {
            eprintln!("underlay: {message}");
            std::process::exit(1);
        }
        return;
    }
    let source = if args.demo {
        Ok(Source::Demo)
    } else {
        Source::open(args.file.as_deref().unwrap())
    };
    let source = match source {
        Ok(source) => source,
        Err(message) => {
            eprintln!("underlay: {message}");
            std::process::exit(1);
        }
    };
    if let Err(error) = view(&args, source) {
        eprintln!("underlay: {error}");
        std::process::exit(1);
    }
}

fn view(args: &Args, mut source: Source) -> io::Result<()> {
    use underlay::term::{self, Key};
    if !rustix::termios::isatty(io::stdin()) || !rustix::termios::isatty(io::stdout()) {
        return Err(io::Error::other("needs a terminal"));
    }
    let saved = term::saved_mode()?;
    std::panic::set_hook(Box::new(move |info| {
        term::restore(&saved);
        eprintln!("{info}");
    }));
    // pictures of viewers that were killed
    underlay::kitty::remove_stale();
    let _screen = term::Screen::enter()?;
    let caps = term::probe(Duration::from_secs(1));
    let transfer = match (args.transfer, caps.transfer()) {
        (Some(Transfer::Shared), _) if !caps.shared_memory => caps.transfer(),
        (Some(wanted), Some(_)) => Some(wanted),
        (_, best) => best,
    };
    let mut kitty = transfer.map(|t| Kitty::new(t, 1));

    let mut style = args.style;
    let mut fps_cap = args.fps;
    let mut paused = false;
    let (start, mut paused_at, mut paused_for) = (Instant::now(), None::<Instant>, Duration::ZERO);
    let mut last: Option<(u64, term::Size, Style)> = None;
    let (mut cost, mut last_status) = (Duration::ZERO, String::new());
    // the terminal's own answer is the best cell size until the font changes
    let first_cell = term::size()?.cell;
    let mut had_layer = false;
    let (mut shown, mut fps, mut second) = (0u32, 0u32, Instant::now());
    let mut stdout = io::stdout().lock();
    loop {
        let tick = Instant::now();
        let size = term::size()?;
        let effective = if kitty.is_some() {
            style
        } else {
            style.fallback()
        };
        let t = paused_at.unwrap_or(tick).duration_since(start) - paused_for;
        let (picture, id) = source.frame(t, paused);
        let state = (id, size, effective);
        let mut out = Vec::new();
        let visible = size.cols > 0 && size.rows > 1;
        if last != Some(state) && visible {
            last = Some(state);
            last_status.clear();
            let asked = caps.cell.filter(|_| size.cell == first_cell);
            let cell = asked.or(size.cell).or(caps.cell).unwrap_or((8, 16));
            // art on all rows but the last, which holds the status line (and keeps
            // the image off the bottom row, where Ghostty drops images under text)
            let options = Options::new(size.cols, size.rows - 1, cell);
            let began = Instant::now();
            let frame = render(&picture, effective, &options);
            out.reserve(256 * 1024);
            out.extend_from_slice(b"\x1b[?2026h");
            match (&frame.layer, &mut kitty) {
                (Some(layer), Some(kitty)) => {
                    let (cols, rows) = (frame.cols, frame.layer_rows);
                    let mut placed = kitty.place(&mut out, layer, 0, 0, cols, rows, true);
                    if placed.is_err() && kitty.transfer == Transfer::Shared {
                        // shared memory is full or gone: through the terminal then
                        kitty.transfer = Transfer::Zlib;
                        placed = kitty.place(&mut out, layer, 0, 0, cols, rows, true);
                    }
                    placed?;
                    had_layer = true;
                }
                (_, Some(kitty)) if had_layer => {
                    kitty.delete(&mut out);
                    had_layer = false;
                }
                _ => {}
            }
            frame.write_text(&mut out, 0, 0);
            cost = began.elapsed();
            shown += 1;
        }
        if visible {
            let transfer = kitty
                .as_ref()
                .map_or("no kitty graphics", |k| k.transfer.name());
            let mut status = format!(
                " {} · {} │ {:.1} ms · {} fps · {} │ ←/→ style  space pause  f fps cap ({})  q quit",
                effective.name(),
                if effective != style {
                    "fallback, needs kitty graphics"
                } else {
                    effective.description()
                },
                cost.as_secs_f64() * 1000.0,
                fps,
                transfer,
                fps_cap,
            );
            let width = usize::from(size.cols);
            if status.chars().count() > width {
                status = status.chars().take(width).collect();
            }
            // a still picture costs nothing once shown: only news are written
            if status != last_status {
                let _ = write!(out, "\x1b[{};1H\x1b[0;7m{status}\x1b[0m\x1b[K", size.rows);
                last_status = status;
            }
            if out.starts_with(b"\x1b[?2026h") {
                out.extend_from_slice(b"\x1b[?2026l");
            }
        }
        if !out.is_empty() {
            stdout.write_all(&out)?;
            stdout.flush()?;
        }
        if second.elapsed() >= Duration::from_secs(1) {
            fps = shown;
            shown = 0;
            second = Instant::now();
        }
        let wait = if source.is_moving() && !paused {
            (Duration::from_secs(1) / fps_cap).saturating_sub(tick.elapsed())
        } else {
            Duration::from_millis(500)
        };
        for key in term::keys(wait) {
            match key {
                Key::Char('q') | Key::Esc | Key::CtrlC => return Ok(()),
                Key::Right | Key::Tab | Key::Char('n') | Key::Char('l') => style = style.next(),
                Key::Left | Key::BackTab | Key::Char('p') | Key::Char('h') => {
                    style = style.previous()
                }
                Key::Char(' ') => {
                    paused = !paused;
                    match paused_at.take() {
                        Some(at) => paused_for += at.elapsed(),
                        None => paused_at = Some(Instant::now()),
                    }
                }
                Key::Char('f') => fps_cap = if fps_cap >= 120 { 15 } else { fps_cap * 2 },
                _ => {}
            }
            last = None;
        }
    }
}
