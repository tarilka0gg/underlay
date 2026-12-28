//! Placing an RGBA image with the kitty graphics protocol.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::RgbaImage;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};

/// How pixels reach the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    /// POSIX shared memory (`t=s`): no compression and only a name on the tty.
    /// Works when the terminal runs on the same machine; see [`crate::term::probe`].
    Shared,
    /// zlib-compressed RGBA in base64 (`o=z`): works everywhere, over ssh too.
    Zlib,
    /// Raw RGBA in base64: the most bytes, the least CPU per frame.
    Direct,
}

impl Transfer {
    pub fn name(self) -> &'static str {
        match self {
            Transfer::Shared => "shm",
            Transfer::Zlib => "zlib",
            Transfer::Direct => "direct",
        }
    }
}

/// Shared memory objects the terminal may not have taken yet; older ones are
/// unlinked (the terminal unlinks each object it reads). A terminal takes a
/// picture within a frame or two; each kept one can be a full-screen layer
/// (12 MB at 2250x1320), held in RAM if the terminal never reads it.
const KEEP: usize = 3;

/// Where a picture goes: its top-left cell (None: at the cursor), its size in
/// cells, and whether under the text.
type Place = (Option<(u16, u16)>, u16, u16, bool);

/// A picture's pixels: given, or drawn by the caller into the buffer.
enum Source<'a> {
    Bytes(&'a [u8]),
    Fill(&'a mut dyn FnMut(&mut [u8])),
    /// Drawn into a buffer that may hold an old picture.
    Over(&'a mut dyn FnMut(&mut [u8])),
    /// Drawn already, by someone else.
    Ready(&'a Buffer),
}

/// Shared memory for one picture that another program draws (a GPU, say),
/// shown with [`Kitty::place_ready`]. Gone when dropped; a terminal that has
/// taken the picture keeps it.
pub struct Buffer {
    mapped: shm::Mapped,
    width: usize,
    height: usize,
    /// Pixels from one row to the next, and before the first of them.
    stride: usize,
    origin: usize,
    /// Pixels before what comes after the picture.
    area: usize,
}

/// Blank pixels on every side of the picture in a [`Buffer::create_apart`].
const MARGIN: usize = 16;

impl Buffer {
    /// Room for `width` x `height` pixels and `more` words after them (for
    /// what else that program has to say), rounded up to whole pages.
    /// Linux only: elsewhere an error.
    pub fn create(width: u32, height: u32, more: usize) -> io::Result<Buffer> {
        if !cfg!(target_os = "linux") {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let (width, height) = (width as usize, height as usize);
        let area = width * height;
        let name = format!("/underlay-{}-b{}", std::process::id(), serial());
        let mapped = shm::Mapped::create(&name, ((area + more) * 4).next_multiple_of(4096))?;
        Ok(Buffer { mapped, width, height, stride: width, origin: 0, area })
    }

    /// The same in memory a terminal can hand on to the compositor, which
    /// then puts the picture in the window on the GPU: a sealed memfd, the
    /// rows as far apart as GPUs like them, and a blank margin, so that the
    /// picture can be part of a layer that starts on another pixel. Only for
    /// a terminal that answered [`Buffer::query`] with OK.
    pub fn create_apart(width: u32, height: u32, more: usize) -> io::Result<Buffer> {
        let (width, height) = (width as usize, height as usize);
        let stride = (width + 2 * MARGIN).next_multiple_of(64);
        let area = stride * (height + 2 * MARGIN);
        let mapped = shm::Mapped::sealed(((area + more) * 4).next_multiple_of(4096))?;
        Ok(Buffer { mapped, width, height, stride, origin: MARGIN * stride + MARGIN, area })
    }

    /// The escape that asks a terminal whether it takes such a buffer
    /// ([`Buffer::create_apart`]): `ESC _G i=<id>;OK ESC \` if so. This one
    /// has to be there until the answer.
    pub fn query(&self, id: u32) -> String {
        let (w, h, name) = (self.width, self.height, STANDARD.encode(self.payload()));
        format!("\x1b_Gi={id},s={w},v={h},a=q,t=s,f={PREMULTIPLIED};{name}\x1b\\")
    }

    /// Where an apart picture is, as the terminal is told.
    fn payload(&self) -> String {
        format!("{}:{}:{}", self.path(), self.stride, self.origin)
    }

    /// Pixels from one row to the next.
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Pixels before the picture's first.
    pub fn origin(&self) -> usize {
        self.origin
    }

    /// Words before [`Buffer::more`].
    pub fn area(&self) -> usize {
        self.area
    }

    /// What comes after the pixels.
    pub fn more(&self) -> &[u8] {
        &self.mapped.bytes()[self.area * 4..]
    }

    /// The picture's rows as they are now.
    pub fn rows(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.height).map(|y| &self.mapped.bytes()[(self.origin + y * self.stride) * 4..][..self.width * 4])
    }

    /// The file another program opens to draw into it.
    pub fn path(&self) -> String {
        self.mapped.path()
    }
}

/// Buffers [`Kitty::place_over`] draws into in turn. A buffer is drawn again
/// four pictures after it was sent: the terminal has long taken it by then
/// (a caller that waits for answers, as yt does, keeps two on their way).
const RING: usize = 4;

/// [`Kitty::place_over`]'s shared memory objects, kept mapped.
struct Ring {
    len: usize,
    next: usize,
    slots: Vec<shm::Mapped>,
}

/// Format number for premultiplied BGRA pixels (0xAARRGGBB, little-endian):
/// not part of the kitty protocol. st-fast takes these to X as they are; ask
/// with a query (`a=q,f=132`) before sending them anywhere.
pub const PREMULTIPLIED: u32 = 132;

/// A number no other shared memory name of this process has: two slots of one
/// id would take each other's names.
fn serial() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One image slot: each [`Kitty::place`] replaces the previous picture of this id.
pub struct Kitty {
    pub transfer: Transfer,
    /// Layers are sent as [`PREMULTIPLIED`] pixels (drawn with
    /// [`crate::Options::premultiplied`]), not RGBA.
    pub premultiplied: bool,
    id: u32,
    sent: VecDeque<String>,
    replies: bool,
    ring: Option<Ring>,
    /// The picture size (bytes) no ring could be made for: not tried again.
    no_ring: Option<usize>,
}

impl Kitty {
    pub fn new(transfer: Transfer, id: u32) -> Kitty {
        Kitty {
            transfer,
            premultiplied: false,
            id: id.max(1),
            sent: VecDeque::new(),
            replies: false,
            ring: None,
            no_ring: None,
        }
    }

    /// Ask the terminal to answer each picture (`ESC _G i=<id>;OK ESC \`, or
    /// its error). A caller that counts the answers can hold back new
    /// pictures while the terminal is still busy with earlier ones.
    pub fn ask_replies(&mut self, on: bool) {
        self.replies = on;
    }

    /// Append the escapes that show `image` over `cols` x `rows` cells with its
    /// top-left at the 0-based cell (`col`, `row`); `under` puts it below the text.
    /// The cursor is left where it was.
    #[allow(clippy::too_many_arguments)]
    pub fn place(
        &mut self,
        out: &mut Vec<u8>,
        image: &RgbaImage,
        col: u16,
        row: u16,
        cols: u16,
        rows: u16,
        under: bool,
    ) -> io::Result<()> {
        let at = (Some((col, row)), cols, rows, under);
        self.send(out, image.dimensions(), at, Source::Bytes(image.as_raw()))
    }

    /// Like [`Kitty::place`] with the top-left at the cursor, wherever that
    /// is: for a picture between lines of output, which scrolls with them.
    pub fn place_here(&mut self, out: &mut Vec<u8>, image: &RgbaImage, cols: u16, rows: u16, under: bool) -> io::Result<()> {
        self.send(out, image.dimensions(), (None, cols, rows, under), Source::Bytes(image.as_raw()))
    }

    /// Like [`Kitty::place`] for a `size` picture that `fill` draws into a
    /// zeroed RGBA buffer. With shared memory that buffer is the memory the
    /// terminal reads: no picture of our own, no copy (see
    /// [`crate::render_samples_into`]).
    #[allow(clippy::too_many_arguments)]
    pub fn place_with(
        &mut self,
        out: &mut Vec<u8>,
        size: (u32, u32),
        col: u16,
        row: u16,
        cols: u16,
        rows: u16,
        under: bool,
        fill: impl FnOnce(&mut [u8]),
    ) -> io::Result<()> {
        let mut fill = Some(fill);
        let mut once = |buf: &mut [u8]| {
            if let Some(f) = fill.take() {
                f(buf);
            }
        };
        self.send(out, size, (Some((col, row)), cols, rows, under), Source::Fill(&mut once))
    }

    /// Like [`Kitty::place_with`], but `fill` must write every byte: the
    /// buffer may hold an old picture ([`crate::render_samples_over`]).
    /// With shared memory a few objects are made once and drawn in turn,
    /// each picture sent under a new name linked to one of them: no memory
    /// made, mapped, zeroed and freed for every picture.
    #[allow(clippy::too_many_arguments)]
    pub fn place_over(
        &mut self,
        out: &mut Vec<u8>,
        size: (u32, u32),
        col: u16,
        row: u16,
        cols: u16,
        rows: u16,
        under: bool,
        fill: impl FnOnce(&mut [u8]),
    ) -> io::Result<()> {
        let mut fill = Some(fill);
        let mut once = |buf: &mut [u8]| {
            if let Some(f) = fill.take() {
                f(buf);
            }
        };
        self.send(out, size, (Some((col, row)), cols, rows, under), Source::Over(&mut once))
    }

    /// Show the `size` picture in `buffer`, drawn there by another program.
    /// It must stay as it is until the terminal has taken a later one.
    /// Shared memory only.
    #[allow(clippy::too_many_arguments)]
    pub fn place_ready(
        &mut self,
        out: &mut Vec<u8>,
        size: (u32, u32),
        col: u16,
        row: u16,
        cols: u16,
        rows: u16,
        under: bool,
        buffer: &Buffer,
    ) -> io::Result<()> {
        let same = (size.0 as usize, size.1 as usize) == (buffer.width, buffer.height);
        if self.transfer != Transfer::Shared || !same || buffer.mapped.is_sealed() && !self.premultiplied {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.send(out, size, (Some((col, row)), cols, rows, under), Source::Ready(buffer))
    }

    /// The next of [`Ring`]'s buffers drawn by `fill` and linked as `name`.
    fn ring_fill(&mut self, name: &str, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> io::Result<()> {
        if self.ring.as_ref().is_none_or(|r| r.len != len) {
            self.ring = None;
            let base = format!("/underlay-{}-{}-r{}-", std::process::id(), self.id, serial());
            let slots = match self.no_ring {
                Some(failed) if failed == len => None,
                _ => (0..RING).map(|k| shm::Mapped::create(&format!("{base}{k}"), len)).collect::<io::Result<Vec<_>>>().ok(),
            };
            let Some(slots) = slots else {
                // no room for all of them, or no names to link (macOS): an
                // object for each picture, as `place_with` makes
                self.no_ring = Some(len);
                return shm::fill(name, len, fill);
            };
            self.no_ring = None;
            self.ring = Some(Ring { len, next: 0, slots });
        }
        let ring = self.ring.as_mut().expect("made above");
        let slot = &mut ring.slots[ring.next];
        ring.next = (ring.next + 1) % RING;
        fill(slot.buf());
        slot.link(name)
    }

    fn send(&mut self, out: &mut Vec<u8>, size: (u32, u32), at: Place, pixels: Source) -> io::Result<()> {
        // on failure take back the cursor save and move written so far
        let mark = out.len();
        let sent = self.send_at(out, size, at, pixels);
        if sent.is_err() {
            out.truncate(mark);
        }
        sent
    }

    fn send_at(&mut self, out: &mut Vec<u8>, (w, h): (u32, u32), at: Place, pixels: Source) -> io::Result<()> {
        let (corner, cols, rows, under) = at;
        let len = w as usize * h as usize * 4;
        let id = self.id;
        let z = if under { ",z=-1" } else { "" };
        out.extend_from_slice(b"\x1b7");
        if let Some((col, row)) = corner {
            write!(out, "\x1b[{};{}H", row + 1, col + 1)?;
        }
        let q = if self.replies { 0 } else { 2 };
        let f = if self.premultiplied { PREMULTIPLIED } else { 32 };
        let head = format!("a=T,f={f},s={w},v={h},i={id},p={id},c={cols},r={rows},q={q},C=1{z}");
        match self.transfer {
            // (nothing to link or unlink: the object has no name)
            Transfer::Shared if matches!(&pixels, Source::Ready(b) if b.mapped.is_sealed()) => {
                let Source::Ready(buffer) = pixels else { unreachable!() };
                write!(out, "\x1b_G{head},t=s;{}\x1b\\", STANDARD.encode(buffer.payload()))?;
            }
            Transfer::Shared => {
                let name = format!("/underlay-{}-{}-{}", std::process::id(), id, serial());
                match pixels {
                    Source::Bytes(bytes) => shm::write(&name, bytes)?,
                    Source::Fill(fill) => shm::fill(&name, len, fill)?,
                    Source::Over(fill) => self.ring_fill(&name, len, fill)?,
                    Source::Ready(buffer) => buffer.mapped.link(&name)?,
                }
                write!(out, "\x1b_G{head},t=s;{}\x1b\\", STANDARD.encode(&name))?;
                self.sent.push_back(name);
                while self.sent.len() > KEEP {
                    if let Some(old) = self.sent.pop_front() {
                        shm::unlink(&old);
                    }
                }
            }
            Transfer::Zlib | Transfer::Direct => {
                let filled;
                let raw = match pixels {
                    Source::Bytes(bytes) => bytes,
                    // (place_ready asks for shared memory)
                    Source::Ready(_) => return Err(io::ErrorKind::InvalidInput.into()),
                    Source::Fill(fill) | Source::Over(fill) => {
                        let mut buf = vec![0u8; len];
                        fill(&mut buf);
                        filled = buf;
                        &filled[..]
                    }
                };
                if self.transfer == Transfer::Zlib {
                    let packed = miniz_oxide::deflate::compress_to_vec_zlib(raw, 1);
                    chunks(out, &format!("{head},o=z"), &packed)?;
                } else {
                    chunks(out, &head, raw)?;
                }
            }
        }
        out.extend_from_slice(b"\x1b8");
        Ok(())
    }

    /// Remove this slot's picture.
    pub fn delete(&self, out: &mut Vec<u8>) {
        let _ = write!(out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.id);
    }
}

impl Drop for Kitty {
    fn drop(&mut self) {
        for name in self.sent.drain(..) {
            shm::unlink(&name);
        }
    }
}

/// Unlink shared memory pictures left by programs that ended without
/// dropping their [`Kitty`] (killed, or their terminal closed): they stay in
/// RAM until reboot otherwise. Call once at start. Linux only (`/dev/shm`).
pub fn remove_stale() -> usize {
    #[cfg(unix)]
    {
        let Ok(dir) = std::fs::read_dir("/dev/shm") else { return 0 };
        let mut removed = 0;
        for entry in dir.flatten() {
            let name = entry.file_name();
            let Some(rest) = name.to_str().and_then(|n| n.strip_prefix("underlay-")) else { continue };
            // the probe's name has its pid last ("underlay-probe-<pid>")
            let pid = rest.strip_prefix("probe-").or_else(|| rest.split('-').next());
            let Some(pid) = pid.and_then(|p| p.parse::<i32>().ok()) else { continue };
            let alive = rustix::process::Pid::from_raw(pid)
                .is_some_and(|p| !matches!(rustix::process::test_kill_process(p), Err(rustix::io::Errno::SRCH)));
            if !alive {
                shm::unlink(&format!("/underlay-{rest}"));
                removed += 1;
            }
        }
        removed
    }
    #[cfg(not(unix))]
    0
}

/// Remove every image this program placed.
pub fn delete_all(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b_Ga=d,d=A,q=2\x1b\\");
}

/// `data` as base64 in 4096-character chunks, each framed as its own escape:
/// `ESC _G <head> m=1/0; <chunk> ESC \`, the first chunk under `head`. The
/// base64 is written straight into `out`, with no copy of the whole encoded
/// text: a chunk is 3072 bytes (a whole number of 3s), so each chunk's base64
/// is the same 4096 characters the whole buffer's would be.
fn chunks(out: &mut Vec<u8>, head: &str, data: &[u8]) -> io::Result<()> {
    const RAW: usize = 3072; // encodes to exactly 4096 base64 characters
    let b64 = data.len().div_ceil(3) * 4;
    let count = b64.div_ceil(4096).max(1);
    // the escapes: "\x1b_Gm=X;" before each chunk, "\x1b\\" after it
    out.reserve(head.len() + b64 + count * 9 + 2);
    let mut buf = [0u8; 4096];
    for (i, chunk) in data
        .chunks(RAW)
        .chain(data.is_empty().then_some(&[][..]))
        .enumerate()
    {
        let more = u8::from(i + 1 < count);
        if i == 0 {
            write!(out, "\x1b_G{head},m={more};")?;
        } else {
            out.extend_from_slice(if more == 1 { b"\x1b_Gm=1;" } else { b"\x1b_Gm=0;" });
        }
        // cannot fail: a chunk of at most RAW bytes encodes to at most 4096
        let n = STANDARD
            .encode_slice(chunk, &mut buf)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        out.extend_from_slice(&buf[..n]);
        out.extend_from_slice(b"\x1b\\");
    }
    Ok(())
}

pub(crate) mod shm {
    use std::io;

    /// A new, empty object. One of that name already there was left by an
    /// earlier process of the same pid (common in containers): it goes.
    #[cfg(unix)]
    fn create(name: &str) -> io::Result<rustix::fd::OwnedFd> {
        use rustix::{fs, shm};
        unlink(name);
        Ok(shm::open(
            name,
            shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
            fs::Mode::RUSR | fs::Mode::WUSR,
        )?)
    }

    /// Give the new object `fd` its `len` bytes. Where the system can (Linux)
    /// the memory is taken here: with the size alone, a full /dev/shm (64 MB
    /// in most containers) shows only when the mapping is written, as a
    /// SIGBUS that ends the program.
    #[cfg(unix)]
    fn set_len(fd: &rustix::fd::OwnedFd, len: usize) -> io::Result<()> {
        use rustix::fs;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if len > 0 {
            match rustix::io::retry_on_intr(|| fs::fallocate(fd, fs::FallocateFlags::empty(), 0, len as u64)) {
                Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS) => {}
                done => return Ok(done?),
            }
        }
        Ok(fs::ftruncate(fd, len as u64)?)
    }

    /// A shared memory object of our own, mapped until dropped (then
    /// unmapped and unlinked; names linked to it stay valid).
    pub struct Mapped {
        name: String,
        /// Of an object without a name.
        #[cfg(target_os = "linux")]
        fd: Option<rustix::fd::OwnedFd>,
        ptr: *mut u8,
        len: usize,
    }

    // SAFETY: the mapping is ours alone; it is only written through `&mut`.
    unsafe impl Send for Mapped {}
    unsafe impl Sync for Mapped {}

    impl Mapped {
        #[cfg(unix)]
        pub fn create(name: &str, len: usize) -> io::Result<Mapped> {
            use rustix::mm;
            let fd = create(name)?;
            let made = (|| {
                set_len(&fd, len.max(1))?;
                // SAFETY: a fresh shared mapping of our own new object.
                let ptr = unsafe {
                    mm::mmap(std::ptr::null_mut(), len.max(1), mm::ProtFlags::READ | mm::ProtFlags::WRITE, mm::MapFlags::SHARED, &fd, 0)?
                };
                let mapped = Mapped {
                    name: name.to_owned(),
                    #[cfg(target_os = "linux")]
                    fd: None,
                    ptr: ptr.cast(),
                    len,
                };
                // names are linked to it: check that works here at all
                let probe = format!("{name}-probe");
                mapped.link(&probe)?;
                unlink(&probe);
                Ok(mapped)
            })();
            if made.is_err() {
                unlink(name);
            }
            made
        }

        #[cfg(not(unix))]
        pub fn create(_name: &str, _len: usize) -> io::Result<Mapped> {
            Err(io::ErrorKind::Unsupported.into())
        }

        /// A memfd of `len` zero bytes that can never be made smaller: what
        /// the kernel asks of memory it is to show to a GPU.
        #[cfg(target_os = "linux")]
        pub fn sealed(len: usize) -> io::Result<Mapped> {
            use rustix::{fs, mm};
            let fd = fs::memfd_create("underlay", fs::MemfdFlags::CLOEXEC | fs::MemfdFlags::ALLOW_SEALING)?;
            set_len(&fd, len.max(1))?;
            fs::fcntl_add_seals(&fd, fs::SealFlags::SHRINK | fs::SealFlags::GROW)?;
            // SAFETY: a fresh shared mapping of our own new object.
            let ptr = unsafe {
                mm::mmap(std::ptr::null_mut(), len.max(1), mm::ProtFlags::READ | mm::ProtFlags::WRITE, mm::MapFlags::SHARED, &fd, 0)?
            };
            Ok(Mapped { name: String::new(), fd: Some(fd), ptr: ptr.cast(), len })
        }

        #[cfg(not(target_os = "linux"))]
        pub fn sealed(_len: usize) -> io::Result<Mapped> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub fn is_sealed(&self) -> bool {
            self.name.is_empty()
        }

        /// The file it is, for other programs of this user.
        pub fn path(&self) -> String {
            #[cfg(target_os = "linux")]
            if let Some(fd) = &self.fd {
                use rustix::fd::AsRawFd;
                return format!("/proc/{}/fd/{}", std::process::id(), fd.as_raw_fd());
            }
            format!("/dev/shm{}", self.name)
        }

        pub fn bytes(&self) -> &[u8] {
            // SAFETY: `len` bytes mapped by `create`, there until drop.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }

        pub fn buf(&mut self) -> &mut [u8] {
            // SAFETY: `len` bytes mapped by `create`, ours until drop.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }

        /// Make `to` another name of this object (Linux: /dev/shm).
        pub fn link(&self, to: &str) -> io::Result<()> {
            std::fs::hard_link(format!("/dev/shm{}", self.name), format!("/dev/shm{to}"))
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            #[cfg(unix)]
            // SAFETY: mapped by `create` with this length, not used after.
            unsafe {
                let _ = rustix::mm::munmap(self.ptr.cast(), self.len.max(1));
            }
            if !self.is_sealed() {
                unlink(&self.name);
            }
        }
    }

    #[cfg(unix)]
    pub fn write(name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let written = std::fs::File::from(create(name)?).write_all(bytes);
        if written.is_err() {
            unlink(name);
        }
        written
    }

    /// Create `name` with `len` zero bytes and let `fill` draw into it in place.
    #[cfg(unix)]
    pub fn fill(name: &str, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> io::Result<()> {
        use rustix::mm;
        let fd = create(name)?;
        let done = (|| {
            set_len(&fd, len)?;
            if len == 0 {
                return Ok(());
            }
            // SAFETY: a fresh mapping of `len` bytes of our own new object,
            // used only within this call and unmapped before it returns.
            unsafe {
                // all pages at once where the system can (Linux)
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let flags = mm::MapFlags::SHARED | mm::MapFlags::POPULATE;
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                let flags = mm::MapFlags::SHARED;
                let ptr = mm::mmap(std::ptr::null_mut(), len, mm::ProtFlags::READ | mm::ProtFlags::WRITE, flags, &fd, 0)?;
                fill(std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len));
                mm::munmap(ptr, len)?;
            }
            Ok(())
        })();
        if done.is_err() {
            unlink(name);
        }
        done
    }

    #[cfg(not(unix))]
    pub fn fill(_name: &str, _len: usize, _fill: &mut dyn FnMut(&mut [u8])) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(unix)]
    pub fn unlink(name: &str) {
        let _ = rustix::shm::unlink(name);
    }

    #[cfg(not(unix))]
    pub fn write(_name: &str, _bytes: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(not(unix))]
    pub fn unlink(_name: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(out: Vec<u8>) -> String {
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn chunked_base64_matches_one_whole_encoding() {
        // the path that wrote the whole base64 text first
        let old = |head: &str, data: &[u8], out: &mut Vec<u8>| {
            let text = STANDARD.encode(data);
            let bytes = text.as_bytes();
            let count = bytes.len().div_ceil(4096).max(1);
            for (i, chunk) in bytes.chunks(4096).chain(bytes.is_empty().then_some(&[][..])).enumerate() {
                let more = u8::from(i + 1 < count);
                if i == 0 {
                    write!(out, "\x1b_G{head},m={more};").unwrap();
                } else {
                    write!(out, "\x1b_Gm={more};").unwrap();
                }
                out.extend_from_slice(chunk);
                out.extend_from_slice(b"\x1b\\");
            }
        };
        for len in [0, 1, 2, 3, 4, 100, 3071, 3072, 3073, 6144, 6145, 20_000] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let (mut a, mut b) = (Vec::new(), Vec::new());
            chunks(&mut a, "a=T,f=32", &data).unwrap();
            old("a=T,f=32", &data, &mut b);
            assert_eq!(a, b, "len {len}");
        }
    }

    #[test]
    fn zlib_transfer_decodes_back_to_the_picture() {
        let image =
            RgbaImage::from_fn(50, 40, |x, y| image::Rgba([(x * 5) as u8, (y * 7) as u8, 90, 255]));
        let mut out = Vec::new();
        Kitty::new(Transfer::Zlib, 4).place(&mut out, &image, 0, 0, 10, 8, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        let mut payload = String::new();
        for part in text.split("\x1b_G").skip(1) {
            let (head, rest) = part.split_once(';').unwrap();
            assert!(head.contains("o=z"), "{head}");
            payload.push_str(rest.split("\x1b\\").next().unwrap());
        }
        let packed = STANDARD.decode(payload).unwrap();
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&packed).unwrap();
        assert_eq!(raw, image.as_raw().as_slice());
    }

    #[test]
    fn zlib_and_direct_are_chunked_and_framed() {
        let image = RgbaImage::from_fn(64, 64, |x, y| {
            image::Rgba([(x * 3) as u8, (y * 5) as u8, 7, 255])
        });
        let mut out = Vec::new();
        Kitty::new(Transfer::Direct, 3)
            .place(&mut out, &image, 2, 1, 8, 4, true)
            .unwrap();
        let s = text(out);
        assert!(s.starts_with(
            "\x1b7\x1b[2;3H\x1b_Ga=T,f=32,s=64,v=64,i=3,p=3,c=8,r=4,q=2,C=1,z=-1,m=1;"
        ));
        assert!(s.ends_with("\x1b\\\x1b8"));
        let parts: Vec<_> = s.split("\x1b_G").skip(1).collect();
        assert!(parts.len() > 2);
        assert!(parts.last().unwrap().starts_with("m=0;"));
        let mut out = Vec::new();
        Kitty::new(Transfer::Zlib, 3)
            .place(&mut out, &image, 0, 0, 8, 4, false)
            .unwrap();
        let s = text(out);
        assert!(s.contains(",C=1,o=z,m="), "{}", &s[..80]);
        assert!(!s.contains("z=-1"));
    }

    #[test]
    fn a_picture_at_the_cursor_moves_nothing() {
        let mut out = Vec::new();
        Kitty::new(Transfer::Direct, 5).place_here(&mut out, &RgbaImage::new(1, 1), 3, 2, true).unwrap();
        assert_eq!(text(out), "\x1b7\x1b_Ga=T,f=32,s=1,v=1,i=5,p=5,c=3,r=2,q=2,C=1,z=-1,m=0;AAAAAA==\x1b\\\x1b8");
    }

    #[test]
    fn asked_replies_turn_quiet_mode_off() {
        let image = RgbaImage::new(2, 2);
        let mut kitty = Kitty::new(Transfer::Direct, 5);
        kitty.ask_replies(true);
        let mut out = Vec::new();
        kitty.place(&mut out, &image, 0, 0, 1, 1, true).unwrap();
        assert!(text(out).contains(",i=5,p=5,c=1,r=1,q=0,C=1,"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_apart_buffer_has_a_margin_and_no_name() {
        use std::os::unix::fs::FileExt;
        let b = Buffer::create_apart(100, 10, 7).unwrap();
        assert_eq!((b.stride(), b.origin(), b.area()), (192, 16 * 192 + 16, 192 * 42));
        assert!(b.more().len() >= 28);
        // another program draws the second row
        let file = std::fs::OpenOptions::new().write(true).open(b.path()).unwrap();
        file.write_all_at(&[9; 400], (b.origin() + b.stride()) as u64 * 4).unwrap();
        assert!(file.set_len(10).is_err(), "never smaller");
        assert_eq!(b.rows().map(|r| (r.len(), r[0], r[399])).collect::<Vec<_>>()[..3], [(400, 0, 0), (400, 9, 9), (400, 0, 0)]);
        let mut kitty = Kitty::new(Transfer::Shared, 5);
        let mut out = Vec::new();
        assert!(kitty.place_ready(&mut out, (100, 10), 0, 0, 8, 1, true, &b).is_err(), "RGBA is not what is in it");
        kitty.premultiplied = true;
        kitty.place_ready(&mut out, (100, 10), 0, 0, 8, 1, true, &b).unwrap();
        let name = STANDARD.encode(format!("{}:192:3088", b.path()));
        assert!(text(out).contains(&format!(",t=s;{name}\x1b\\")));
        assert_eq!(b.query(7), format!("\x1b_Gi=7,s=100,v=10,a=q,t=s,f=132;{name}\x1b\\"));
        assert!(kitty.sent.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn place_over_draws_a_ring_of_objects_under_new_names() {
        use std::os::unix::fs::MetadataExt;
        let mut kitty = Kitty::new(Transfer::Shared, 13);
        let (mut names, mut inodes) = (Vec::new(), Vec::new());
        for frame in 0..RING as u8 + 2 {
            let mut out = Vec::new();
            kitty.place_over(&mut out, (4, 2), 0, 0, 2, 1, true, |buf| buf.fill(frame + 1)).unwrap();
            let name = kitty.sent.back().unwrap().clone();
            assert!(text(out).contains(&format!("t=s;{}", STANDARD.encode(&name))));
            // what the terminal reads under the new name, before the next picture
            let path = format!("/dev/shm{name}");
            assert_eq!(std::fs::read(&path).unwrap(), vec![frame + 1; 32]);
            inodes.push(std::fs::metadata(&path).unwrap().ino());
            // the terminal unlinks what it read
            shm::unlink(&name);
            names.push(name);
        }
        // the same objects again after RING pictures
        assert_eq!(inodes[RING], inodes[0]);
        assert_ne!(inodes[1], inodes[0]);
        let ours = format!("underlay-{}-13-", std::process::id());
        let left = || std::fs::read_dir("/dev/shm").unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&ours)).count();
        assert_eq!(left(), RING);
        drop(kitty);
        assert_eq!(left(), 0, "the ring goes with the slot");
    }

    #[cfg(unix)]
    #[test]
    fn two_slots_of_one_id_keep_their_own_shared_memory() {
        let image = |v: u8| RgbaImage::from_pixel(2, 2, image::Rgba([v; 4]));
        let read = |k: &Kitty| std::fs::read(format!("/dev/shm{}", k.sent.back().unwrap())).unwrap();
        let (mut a, mut b) = (Kitty::new(Transfer::Shared, 14), Kitty::new(Transfer::Shared, 14));
        let mut out = Vec::new();
        a.place(&mut out, &image(1), 0, 0, 1, 1, true).unwrap();
        b.place(&mut out, &image(2), 0, 0, 1, 1, true).unwrap();
        assert_eq!((read(&a), read(&b)), (vec![1; 16], vec![2; 16]));
        a.place_over(&mut out, (2, 2), 0, 0, 1, 1, true, |buf| buf.fill(3)).unwrap();
        b.place_over(&mut out, (2, 2), 0, 0, 1, 1, true, |buf| buf.fill(4)).unwrap();
        a.place_over(&mut out, (2, 2), 0, 0, 1, 1, true, |buf| buf.fill(5)).unwrap();
        assert_eq!((read(&a), read(&b)), (vec![5; 16], vec![4; 16]));
    }

    #[cfg(unix)]
    #[test]
    fn a_name_left_by_an_earlier_process_is_replaced() {
        let name = format!("/underlay-{}-15-left", std::process::id());
        for _ in 0..2 {
            shm::write(&name, &[1, 2, 3]).unwrap();
            shm::fill(&name, 2, &mut |buf| buf.fill(7)).unwrap();
        }
        assert_eq!(std::fs::read(format!("/dev/shm{name}")).unwrap(), [7, 7]);
        shm::unlink(&name);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_memory_that_does_not_fit_is_an_error_not_a_crash() {
        if rustix::fs::statvfs("/dev/shm").map_or(0, |v| v.f_blocks) == 0 {
            return; // no size limit: asking for it all would take it all
        }
        // more than any /dev/shm holds: refused at once
        let name = format!("/underlay-{}-16-big", std::process::id());
        let made = shm::fill(&name, 1 << 50, &mut |_| panic!("no memory to draw into"));
        assert!(made.is_err());
        assert!(!std::path::Path::new(&format!("/dev/shm{name}")).exists());
        assert!(shm::Mapped::create(&name, 1 << 50).is_err());
        assert!(!std::path::Path::new(&format!("/dev/shm{name}")).exists());
    }

    #[test]
    fn shared_memory_sends_only_a_name_and_unlinks_what_the_terminal_left() {
        let image = RgbaImage::new(16, 16);
        let mut kitty = Kitty::new(Transfer::Shared, 9);
        let mut names = Vec::new();
        for _ in 0..KEEP + 2 {
            let mut out = Vec::new();
            kitty.place(&mut out, &image, 0, 0, 2, 1, true).unwrap();
            assert!(text(out).contains(",z=-1,t=s;"));
            names.push(kitty.sent.back().unwrap().clone());
        }
        let exists = |n: &str| {
            rustix::shm::open(n, rustix::shm::OFlags::RDONLY, rustix::fs::Mode::empty()).is_ok()
        };
        assert!(!exists(&names[0]));
        assert!(exists(names.last().unwrap()));
        drop(kitty);
        assert!(!exists(names.last().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn place_with_draws_straight_into_the_shared_memory() {
        use std::io::Read;
        let mut kitty = Kitty::new(Transfer::Shared, 11);
        let mut out = Vec::new();
        kitty
            .place_with(&mut out, (4, 2), 0, 0, 2, 1, true, |buf| {
                assert_eq!(buf.len(), 4 * 2 * 4);
                assert!(buf.iter().all(|b| *b == 0), "starts transparent");
                buf[5] = 42;
            })
            .unwrap();
        let name = kitty.sent.back().unwrap().clone();
        assert!(text(out).contains(&format!("s=4,v=2,i=11,p=11,c=2,r=1,q=2,C=1,z=-1,t=s;{}", STANDARD.encode(&name))));
        let fd = rustix::shm::open(name.as_str(), rustix::shm::OFlags::RDONLY, rustix::fs::Mode::empty()).unwrap();
        let mut bytes = Vec::new();
        std::fs::File::from(fd).read_to_end(&mut bytes).unwrap();
        assert_eq!((bytes.len(), bytes[5]), (32, 42));
        // without shared memory the same drawing goes inline
        let mut direct = Kitty::new(Transfer::Direct, 12);
        let mut out = Vec::new();
        direct.place_with(&mut out, (1, 1), 0, 0, 1, 1, false, |buf| buf.copy_from_slice(&[1, 2, 3, 4])).unwrap();
        assert!(text(out).contains(&STANDARD.encode([1u8, 2, 3, 4])));
    }
}
