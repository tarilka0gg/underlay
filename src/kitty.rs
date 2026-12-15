//! Placing an RGBA image with the kitty graphics protocol.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::RgbaImage;
use std::collections::VecDeque;
use std::io::{self, Write};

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

/// One image slot: each [`Kitty::place`] replaces the previous picture of this id.
pub struct Kitty {
    pub transfer: Transfer,
    id: u32,
    sent: VecDeque<String>,
    counter: u32,
}

impl Kitty {
    pub fn new(transfer: Transfer, id: u32) -> Kitty {
        Kitty {
            transfer,
            id: id.max(1),
            sent: VecDeque::new(),
            counter: 0,
        }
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
        let (w, h) = image.dimensions();
        let id = self.id;
        let z = if under { ",z=-1" } else { "" };
        write!(out, "\x1b7\x1b[{};{}H", row + 1, col + 1)?;
        let head = format!("a=T,f=32,s={w},v={h},i={id},p={id},c={cols},r={rows},q=2,C=1{z}");
        match self.transfer {
            Transfer::Shared => {
                let name = format!("/underlay-{}-{}-{}", std::process::id(), id, self.counter);
                self.counter = self.counter.wrapping_add(1);
                shm::write(&name, image.as_raw())?;
                write!(out, "\x1b_G{head},t=s;{}\x1b\\", STANDARD.encode(&name))?;
                self.sent.push_back(name);
                while self.sent.len() > KEEP {
                    if let Some(old) = self.sent.pop_front() {
                        shm::unlink(&old);
                    }
                }
            }
            Transfer::Zlib => {
                let packed = miniz_oxide::deflate::compress_to_vec_zlib(image.as_raw(), 1);
                chunks(out, &format!("{head},o=z"), &STANDARD.encode(packed))?;
            }
            Transfer::Direct => chunks(out, &head, &STANDARD.encode(image.as_raw()))?,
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
            let Some(pid) = rest.split('-').next().and_then(|p| p.parse::<i32>().ok()) else { continue };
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

fn chunks(out: &mut Vec<u8>, head: &str, data: &str) -> io::Result<()> {
    let bytes = data.as_bytes();
    let count = bytes.len().div_ceil(4096).max(1);
    for (i, chunk) in bytes
        .chunks(4096)
        .chain(bytes.is_empty().then_some(&[][..]))
        .enumerate()
    {
        let more = u8::from(i + 1 < count);
        if i == 0 {
            write!(out, "\x1b_G{head},m={more};")?;
        } else {
            write!(out, "\x1b_Gm={more};")?;
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    Ok(())
}

pub(crate) mod shm {
    use std::io;

    #[cfg(unix)]
    pub fn write(name: &str, bytes: &[u8]) -> io::Result<()> {
        use rustix::{fs, shm};
        use std::io::Write;
        let fd = shm::open(
            name,
            shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
            fs::Mode::RUSR | fs::Mode::WUSR,
        )?;
        fs::ftruncate(&fd, bytes.len() as u64)?;
        let written = std::fs::File::from(fd).write_all(bytes);
        if written.is_err() {
            unlink(name);
        }
        written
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

    #[cfg(unix)]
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
}
