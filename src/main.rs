//! `underlay`: show images, GIFs and video in the terminal in two layers.

use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use underlay::kitty::{Kitty, Transfer};
use underlay::{Options, Style, render};

const HELP: &str = "underlay - terminal pictures in two layers: letters on top, an image under them

usage: underlay [options] FILE...   images, animations, or video (needs ffmpeg)
       underlay --print FILE...     into the shell, like cat; or as text into a file
       underlay [options] --demo    animated test scene
       underlay --bench [N] [--size COLSxROWS] [--cell WxH] [FILE]

options:
  -s, --style NAME      start style (see --list); default over-mini
  -t, --transfer KIND   shm, zlib or direct (default: shm when the terminal can, else zlib)
  -p, --print           print the picture and exit (--size COLSxROWS: at most this big)
      --fps N           frame cap for video and the demo (default 60)
      --list            list the styles
  -h, --help

keys: left/right or tab  style    up/down  file    space  pause    f  fps cap    q  quit

Layered styles need kitty graphics (kitty, Ghostty, WezTerm, Konsole); elsewhere
they fall back to the nearest text style.";

struct Args {
    files: Vec<PathBuf>,
    demo: bool,
    print: bool,
    style: Style,
    transfer: Option<Transfer>,
    fps: u32,
    bench: Option<usize>,
    size: Option<(u16, u16)>,
    cell: Option<(u16, u16)>,
}

fn pair(text: &str) -> Option<(u16, u16)> {
    let (a, b) = text.split_once('x')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Print to stdout; a reader that stopped early (`| head`) is no error.
fn say(text: &str) {
    let _ = io::stdout().write_all(text.as_bytes());
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        files: Vec::new(),
        demo: false,
        print: false,
        style: Style::OverMini,
        transfer: None,
        fps: 60,
        bench: None,
        size: None,
        cell: None,
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                say(&format!("{HELP}\n"));
                std::process::exit(0);
            }
            "--list" => {
                for style in Style::ALL {
                    let layer = if style.has_layer() { "layer" } else { "text " };
                    say(&format!("{:16} {layer}  {}\n", style.name(), style.description()));
                }
                std::process::exit(0);
            }
            "--demo" => args.demo = true,
            "-p" | "--print" => args.print = true,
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
            "--size" => args.size = Some(pair(&value("--size")?).ok_or("--size wants COLSxROWS")?),
            "--cell" => args.cell = Some(pair(&value("--cell")?).ok_or("--cell wants WxH")?),
            _ if arg.starts_with('-') && arg != "-" => return Err(format!("unknown option {arg}")),
            _ => args.files.push(PathBuf::from(arg)),
        }
    }
    if args.files.is_empty() && !args.demo && args.bench.is_none() {
        return Err("give a FILE or --demo (see --help)".into());
    }
    args.fps = args.fps.max(1);
    Ok(args)
}

// ---------------------------------------------------------------- sources

/// Bytes of decoded animation frames to hold; longer ones go to ffmpeg.
const MAX_ANIMATION: usize = 256 << 20;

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
        let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        let reader = ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .map_err(|e| failed(&e))?;
        let file = || std::fs::File::open(path).map(io::BufReader::new).map_err(|e| failed(&e));
        let frames = match reader.format() {
            None => return Video::open(path).map(Source::Video),
            Some(ImageFormat::Gif) => Some(GifDecoder::new(file()?).map_err(|e| failed(&e))?.into_frames()),
            Some(ImageFormat::WebP) => {
                let decoder = WebPDecoder::new(file()?).map_err(|e| failed(&e))?;
                decoder.has_animation().then(|| decoder.into_frames())
            }
            Some(ImageFormat::Png) => {
                let decoder = PngDecoder::new(file()?).map_err(|e| failed(&e))?;
                match decoder.is_apng() {
                    Ok(true) => Some(decoder.apng().map_err(|e| failed(&e))?.into_frames()),
                    _ => None,
                }
            }
            Some(_) => None,
        };
        let Some(frames) = frames else {
            // photos say in their EXIF data which way is up
            let mut decoder = reader.into_decoder().map_err(|e| failed(&e))?;
            let turn = decoder.orientation().unwrap_or(Orientation::NoTransforms);
            let mut image = DynamicImage::from_decoder(decoder).map_err(|e| failed(&e))?;
            image.apply_orientation(turn);
            return Ok(Source::Still(Arc::new(image.to_rgba8())));
        };
        let (mut kept, mut bytes) = (Vec::new(), 0);
        for frame in frames {
            let frame = match frame {
                Ok(frame) => frame,
                // cut short: what is there
                Err(_) if !kept.is_empty() => break,
                Err(e) => return Err(failed(&e)),
            };
            let (n, d) = frame.delay().numer_denom_ms();
            // as browsers do: next to no delay means none was given
            let delay = match n / d.max(1) {
                0..=10 => 100,
                ms => u64::from(ms.max(20)),
            };
            let image = frame.into_buffer();
            bytes += image.as_raw().len();
            kept.push((Arc::new(image), Duration::from_millis(delay)));
            // too long to hold in memory: ffmpeg plays it, where there is one
            if bytes > MAX_ANIMATION
                && let Ok(video) = Video::open(path)
            {
                return Ok(Source::Video(video));
            }
        }
        match kept.len() {
            0 => Err(failed(&"no picture in it")),
            1 => Ok(Source::Still(kept.remove(0).0)),
            _ => Ok(Source::Animation {
                total: kept.iter().map(|f| f.1).sum(),
                frames: kept,
            }),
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

/// ffmpeg gives the frames at the video's own pace and starts over at its end;
/// the viewer shows the newest one. (The `realtime` filter paces them: with
/// `-re` the last frames of every round came at once, then none for 0.7 s.)
struct Video {
    path: std::ffi::OsString,
    size: (u32, u32),
    loops: bool,
    child: Option<Child>,
    shared: Arc<Mutex<(Arc<RgbaImage>, u64)>>,
    /// Frames shown when the running ffmpeg was started.
    before: u64,
    paused: bool,
}

/// Size to decode a video at, and its length in seconds, from ffprobe's
/// `key=value` lines: no larger than needed, as it is meant to be seen
/// (phones store the turn beside the picture, and pixels may not be square),
/// even for the scaler.
fn video_size(probe: &str) -> Option<((u32, u32), f32)> {
    let value = |key: &str| probe.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
    let mut w: f32 = value("width")?.parse().ok().filter(|w| *w > 0.0)?;
    let mut h: f32 = value("height")?.parse().ok().filter(|h| *h > 0.0)?;
    if let Some((a, b)) = value("sample_aspect_ratio").and_then(|v| v.split_once(':'))
        && let (Ok(a), Ok(b)) = (a.parse::<f32>(), b.parse::<f32>())
        && a > 0.0
        && b > 0.0
    {
        w *= a / b;
    }
    let turn: f32 = value("rotation").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    if (turn / 90.0).round() as i32 % 2 != 0 {
        (w, h) = (h, w);
    }
    let scale = (960.0 / w).min(1.0);
    let even = |v: f32| ((v * scale) as u32 / 2 * 2).max(2);
    let seconds = value("duration").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    Some(((even(w), even(h)), seconds))
}

impl Video {
    fn open(path: &Path) -> Result<Video, String> {
        // "file:" so a colon in the name is no protocol
        let mut name = std::ffi::OsString::from("file:");
        name.push(path);
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .arg("stream=width,height,sample_aspect_ratio:stream_side_data=rotation:format=duration")
            .args(["-of", "default=noprint_wrappers=1"])
            .arg(&name)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                format!(
                    "{}: not an image, and ffprobe is unavailable ({e})",
                    path.display()
                )
            })?;
        let (size, seconds) = video_size(&String::from_utf8_lossy(&probe.stdout))
            .ok_or(format!("{}: no picture or video stream found", path.display()))?;
        let mut video = Video {
            path: name,
            size,
            // (a cover in a music file is one frame: nothing to loop)
            loops: seconds > 0.2,
            child: None,
            shared: Arc::new(Mutex::new((Arc::new(RgbaImage::new(size.0, size.1)), 0))),
            before: 0,
            paused: false,
        };
        video.start()?;
        video.wait_first().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(video)
    }

    fn start(&mut self) -> Result<(), String> {
        let (w, h) = self.size;
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin"])
            .args(["-stream_loop", if self.loops { "-1" } else { "0" }, "-i"])
            .arg(&self.path)
            .args(["-map", "0:v:0", "-vf", &format!("scale={w}:{h},realtime")])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let shared = Arc::clone(&self.shared);
        self.before = shared.lock().unwrap_or_else(|e| e.into_inner()).1;
        std::thread::spawn(move || {
            loop {
                let mut image = RgbaImage::new(w, h);
                if stdout.read_exact(&mut image).is_err() {
                    break;
                }
                let mut slot = shared.lock().unwrap_or_else(|e| e.into_inner());
                slot.1 += 1;
                slot.0 = Arc::new(image);
            }
        });
        self.child = Some(child);
        Ok(())
    }

    /// Wait for the first frame: an error once ffmpeg ends or time runs out
    /// without any.
    fn wait_first(&mut self) -> Result<(), String> {
        let began = Instant::now();
        loop {
            let ended = self.child.as_mut().is_none_or(|c| matches!(c.try_wait(), Ok(Some(_))));
            std::thread::sleep(Duration::from_millis(5));
            if self.shared.lock().unwrap_or_else(|e| e.into_inner()).1 > 0 {
                return Ok(());
            }
            if ended || began.elapsed() > Duration::from_secs(10) {
                return Err("ffmpeg could not decode this video".into());
            }
        }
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
        let ended = self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
        let (image, frames) = self.shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // a file ffmpeg cannot loop itself; but one that gave a single frame,
        // or none, would only start ffmpeg over and over
        if ended && frames > self.before + 1 {
            let _ = self.start();
        }
        (image, frames)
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
    let picture = match args.files.first() {
        Some(path) => Source::open(path)?.frame(Duration::ZERO, false).0,
        None => Arc::new(demo_scene(480, 360, 1.0)),
    };
    let (cols, rows) = args.size.unwrap_or((100, 50));
    let cell = args.cell.unwrap_or((10, 20));
    println!(
        "{cols}x{rows} cells of {}x{} px, {n} frames per style (ms per frame)",
        cell.0, cell.1
    );
    println!(
        "{:16} {:>7} {:>7} {:>7} {:>9}",
        "style", "render", "zlib", "direct", "zlib KB"
    );
    let options = Options::new(cols, rows, cell);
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
    let shown = if args.print {
        print(&args)
    } else {
        let source = match args.files.first() {
            Some(path) if !args.demo => Source::open(path),
            _ => Ok(Source::Demo),
        };
        source.and_then(|source| view(&args, source).map_err(|e| e.to_string()))
    };
    if let Err(message) = shown {
        eprintln!("underlay: {message}");
        std::process::exit(1);
    }
}

/// The cells a `picture` takes when made as big as fits in `most` cells.
fn grid(picture: (u32, u32), most: (u16, u16), cell: (u16, u16)) -> (u16, u16) {
    let (pw, ph) = (picture.0.max(1) as f32, picture.1.max(1) as f32);
    let (cw, ch) = (f32::from(cell.0.max(1)), f32::from(cell.1.max(1)));
    let scale = (f32::from(most.0) * cw / pw).min(f32::from(most.1) * ch / ph);
    let cells = |pixels: f32, most: u16| ((pixels - 0.01).ceil() as u16).clamp(1, most.max(1));
    (cells(pw * scale / cw, most.0), cells(ph * scale / ch, most.1))
}

/// `--print`: each picture as lines of output, its layer placed under them.
fn print(args: &Args) -> Result<(), String> {
    use underlay::term;
    let tty = rustix::termios::isatty(io::stdout());
    let size = if tty { term::size().ok() } else { None };
    let caps = if tty && rustix::termios::isatty(io::stdin()) {
        term::probe_inline(Duration::from_secs(1)).unwrap_or_default()
    } else {
        term::Caps::default()
    };
    // not through shared memory: this program is gone, and its memory with
    // it, before the terminal has read the picture
    let transfer = match args.transfer {
        Some(wanted) if wanted != Transfer::Shared => caps.kitty.then_some(wanted),
        _ => caps.kitty.then_some(Transfer::Zlib),
    };
    let style = if transfer.is_some() { args.style } else { args.style.fallback() };
    let cell = args.cell.or(caps.cell).or(size.and_then(|s| s.cell)).unwrap_or((10, 20));
    // two lines left for the prompt
    let most = args.size.or(size.filter(|s| s.cols > 0).map(|s| (s.cols, s.rows.saturating_sub(2)))).unwrap_or((80, 24));
    // a picture of an id already on the screen would take its place; 24 bits,
    // as underterm keeps no more of a placement's id
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let id = (now.as_micros() as u32 & 0x7fff) << 8 | 0x80_0000;
    let mut failed = None;
    let demo = args.demo.then(|| Ok(Source::Demo));
    for (i, source) in demo.into_iter().chain(args.files.iter().map(|f| Source::open(f))).enumerate() {
        let picture = match source {
            Ok(mut source) => source.frame(Duration::ZERO, false).0,
            Err(message) => {
                // the others still, as cat does
                if let Some(earlier) = failed.replace(message) {
                    eprintln!("underlay: {earlier}");
                }
                continue;
            }
        };
        let (cols, rows) = grid(picture.dimensions(), most, cell);
        let frame = render(&picture, style, &Options::new(cols, rows, cell));
        let mut out = Vec::new();
        frame.write_lines(&mut out);
        if let (Some(layer), Some(transfer)) = (&frame.layer, transfer) {
            // the lines are there and have scrolled: back up to the first
            let _ = write!(out, "\x1b[{rows}A");
            Kitty::new(transfer, id + i as u32)
                .place_here(&mut out, layer, cols, frame.layer_rows, true)
                .map_err(|e| e.to_string())?;
            let _ = write!(out, "\x1b[{rows}B");
        }
        let mut stdout = io::stdout().lock();
        match stdout.write_all(&out).and_then(|_| stdout.flush()) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            done => done.map_err(|e| e.to_string())?,
        }
    }
    failed.map_or(Ok(()), Err)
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
    let (mut start, mut paused_at, mut paused_for) = (Instant::now(), None::<Instant>, Duration::ZERO);
    let mut last: Option<(u64, term::Size, Style)> = None;
    // which of several files is shown, and why the last one asked for is not
    let (mut file, mut problem) = (0, None::<String>);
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
            if args.files.len() > 1 && !args.demo {
                let name = args.files[file].file_name().unwrap_or_default().to_string_lossy();
                status = format!(" ↑/↓ {}/{} {name} │{status}", file + 1, args.files.len());
            }
            if let Some(problem) = &problem {
                status = format!(" {problem} │{status}");
            }
            // (a file name may hold anything, escape codes too)
            let mut status = status.replace(char::is_control, "?");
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
                Key::Up | Key::Down if args.files.len() > 1 && !args.demo => {
                    let n = args.files.len();
                    file = (file + if key == Key::Down { 1 } else { n - 1 }) % n;
                    match Source::open(&args.files[file]) {
                        Ok(next) => (source, problem) = (next, None),
                        Err(message) => problem = Some(message),
                    }
                    (start, paused, paused_at, paused_for) = (Instant::now(), false, None, Duration::ZERO);
                }
                Key::Char('f') => fps_cap = if fps_cap >= 120 { 15 } else { fps_cap * 2 },
                _ => {}
            }
            last = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_printed_picture_takes_the_cells_it_covers() {
        assert_eq!(grid((640, 360), (100, 38), (10, 20)), (100, 29));
        assert_eq!(grid((360, 640), (100, 38), (10, 20)), (43, 38));
        assert_eq!(grid((200, 200), (80, 24), (10, 20)), (48, 24));
        assert_eq!(grid((5000, 1), (80, 24), (10, 20)), (80, 1));
        assert_eq!(grid((0, 0), (0, 0), (0, 0)), (1, 1));
    }

    #[test]
    fn videos_are_sized_as_they_are_meant_to_be_seen() {
        let size = |probe: &str| video_size(probe).map(|v| v.0);
        assert_eq!(video_size("width=640\nheight=360\nsample_aspect_ratio=1:1\nduration=2.5\n"), Some(((640, 360), 2.5)));
        assert_eq!(video_size("width=1921\nheight=1081\nsample_aspect_ratio=N/A\nduration=N/A\n"), Some(((960, 540), 0.0)));
        // a phone's portrait video, stored lying
        assert_eq!(size("width=640\nheight=360\nrotation=-90\n"), Some((360, 640)));
        assert_eq!(size("width=640\nheight=360\nrotation=180\n"), Some((640, 360)));
        // PAL widescreen
        assert_eq!(size("width=720\nheight=576\nsample_aspect_ratio=64:45\n"), Some((960, 540)));
        assert_eq!(size(""), None);
        assert_eq!(size("width=0\nheight=0\n"), None);
    }
}
