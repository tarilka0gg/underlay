//! Terminal setup for full-screen viewers (Unix): raw mode, size, capability probe, keys.

use crate::kitty::{self, Transfer};
use base64::Engine as _;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::termios::{self, OptionalActions, Termios};
use std::io::{self, Write};
use std::time::{Duration, Instant};

/// Raw mode on the alternate screen with the cursor hidden; restored on drop.
pub struct Screen {
    saved: Termios,
}

pub const ENTER: &[u8] = b"\x1b[?1049h\x1b[?25l\x1b[2J";
pub const LEAVE: &[u8] = b"\x1b[0m\x1b[?25h\x1b[?1049l";

impl Screen {
    pub fn enter() -> io::Result<Screen> {
        let stdin = io::stdin();
        let saved = termios::tcgetattr(&stdin)?;
        let mut raw = saved.clone();
        raw.make_raw();
        termios::tcsetattr(&stdin, OptionalActions::Flush, &raw)?;
        let mut out = io::stdout().lock();
        out.write_all(ENTER)?;
        out.flush()?;
        Ok(Screen { saved })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        restore(&self.saved);
    }
}

/// Undo [`Screen::enter`]; also safe to call from a panic hook with a saved copy.
pub fn restore(saved: &Termios) {
    let mut out = Vec::new();
    kitty::delete_all(&mut out);
    out.extend_from_slice(LEAVE);
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(&out);
    let _ = stdout.flush();
    let _ = termios::tcsetattr(io::stdin(), OptionalActions::Flush, saved);
}

pub fn saved_mode() -> io::Result<Termios> {
    Ok(termios::tcgetattr(io::stdin())?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    /// Cell size in pixels when the terminal reports its window size.
    pub cell: Option<(u16, u16)>,
}

pub fn size() -> io::Result<Size> {
    let ws = termios::tcgetwinsize(io::stdout())?;
    let cell = (ws.ws_col > 0 && ws.ws_row > 0 && ws.ws_xpixel > 0 && ws.ws_ypixel > 0)
        .then(|| (ws.ws_xpixel / ws.ws_col, ws.ws_ypixel / ws.ws_row))
        .filter(|(w, h)| *w > 1 && *h > 1);
    Ok(Size {
        cols: ws.ws_col,
        rows: ws.ws_row,
        cell,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    /// The terminal answered a kitty graphics query.
    pub kitty: bool,
    /// It also read an image from POSIX shared memory (so it runs on this machine).
    pub shared_memory: bool,
    /// Cell size from `CSI 16 t`.
    pub cell: Option<(u16, u16)>,
}

impl Caps {
    /// The best transfer for this terminal, if it shows kitty images at all.
    pub fn transfer(self) -> Option<Transfer> {
        match (self.kitty, self.shared_memory) {
            (_, true) => Some(Transfer::Shared),
            (true, false) => Some(Transfer::Zlib),
            _ => None,
        }
    }
}

/// Ask the terminal what it supports. Call in raw mode ([`Screen::enter`]). Waits
/// for the primary device attributes reply (every terminal sends one) or `timeout`.
pub fn probe(timeout: Duration) -> Caps {
    let name = format!("/underlay-probe-{}", std::process::id());
    let shm = kitty::shm::write(&name, &[0, 0, 0]).is_ok();
    let mut query = Vec::new();
    query.extend_from_slice(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    if shm {
        let _ = write!(
            query,
            "\x1b_Gi=32,s=1,v=1,a=q,t=s,f=24;{}\x1b\\",
            base64::engine::general_purpose::STANDARD.encode(&name)
        );
    }
    query.extend_from_slice(b"\x1b[16t\x1b[c");
    let mut stdout = io::stdout().lock();
    let replies = if stdout
        .write_all(&query)
        .and_then(|_| stdout.flush())
        .is_ok()
    {
        let mut replies = read_until(timeout, |bytes| da1_end(bytes).is_some());
        // Some setups answer the device-attributes query twice, a short answer first
        // (seen in Ghostty: "\x1b[?62;c" before the graphics replies). Keep reading
        // briefly so the graphics replies behind it are not lost.
        replies.extend(read_until(Duration::from_millis(60), |_| false));
        replies
    } else {
        Vec::new()
    };
    if shm {
        kitty::shm::unlink(&name);
    }
    parse(&replies)
}

/// Read stdin until `done` says so or the time is up.
fn read_until(timeout: Duration, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if !wait_input(left) {
            break;
        }
        let mut buf = [0u8; 1024];
        match rustix::io::read(io::stdin(), &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
        }
        if done(&bytes) {
            break;
        }
    }
    bytes
}

fn wait_input(timeout: Duration) -> bool {
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// End of a `CSI ? ... c` reply.
fn da1_end(bytes: &[u8]) -> Option<usize> {
    let start = find(bytes, b"\x1b[?")?;
    let rest = &bytes[start + 3..];
    let end = rest
        .iter()
        .position(|b| !(b.is_ascii_digit() || *b == b';'))?;
    (rest[end] == b'c').then_some(start + 3 + end + 1)
}

fn parse(bytes: &[u8]) -> Caps {
    let mut caps = Caps::default();
    let mut rest = bytes;
    while let Some(start) = find(rest, b"\x1b_G") {
        let body = &rest[start + 3..];
        let Some(end) = find(body, b"\x1b\\") else {
            break;
        };
        if let Ok(reply) = std::str::from_utf8(&body[..end])
            && let Some((params, message)) = reply.split_once(';')
        {
            let ok = message == "OK";
            for param in params.split(',') {
                match param {
                    "i=31" => caps.kitty |= ok,
                    "i=32" => caps.shared_memory |= ok,
                    _ => {}
                }
            }
        }
        rest = &body[end + 2..];
    }
    // CSI 6 ; height ; width t
    if let Some(start) = find(bytes, b"\x1b[6;") {
        let body = &bytes[start + 4..];
        if let Some(end) = body.iter().position(|b| *b == b't')
            && let Ok(text) = std::str::from_utf8(&body[..end])
            && let Some((h, w)) = text.split_once(';')
            && let (Ok(h), Ok(w)) = (h.parse::<u16>(), w.parse::<u16>())
            && w > 1
            && h > 1
        {
            caps.cell = Some((w, h));
        }
    }
    caps.shared_memory &= caps.kitty;
    caps
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Left,
    Right,
    Up,
    Down,
    Tab,
    BackTab,
    Esc,
    Enter,
    CtrlC,
}

/// Keys pressed within `timeout` (empty when none).
pub fn keys(timeout: Duration) -> Vec<Key> {
    if !wait_input(timeout) {
        return Vec::new();
    }
    let mut buf = [0u8; 256];
    match rustix::io::read(io::stdin(), &mut buf) {
        Ok(n) => decode(&buf[..n]),
        Err(_) => Vec::new(),
    }
}

fn decode(mut bytes: &[u8]) -> Vec<Key> {
    let mut keys = Vec::new();
    while let Some(&b) = bytes.first() {
        let (key, used) = match bytes {
            [0x1b, b'[', b'A', ..] => (Some(Key::Up), 3),
            [0x1b, b'[', b'B', ..] => (Some(Key::Down), 3),
            [0x1b, b'[', b'C', ..] => (Some(Key::Right), 3),
            [0x1b, b'[', b'D', ..] => (Some(Key::Left), 3),
            [0x1b, b'[', b'Z', ..] => (Some(Key::BackTab), 3),
            [0x1b, b'[', ..] | [0x1b, b'O', ..] => {
                // unknown sequence: skip to its final byte
                let end = bytes[2..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .map_or(bytes.len(), |e| e + 3);
                (None, end)
            }
            [0x1b, ..] => (Some(Key::Esc), 1),
            _ => match b {
                3 => (Some(Key::CtrlC), 1),
                b'\t' => (Some(Key::Tab), 1),
                b'\r' | b'\n' => (Some(Key::Enter), 1),
                _ => {
                    let len = match b {
                        0xc0..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf7 => 4,
                        _ => 1,
                    }
                    .min(bytes.len());
                    (
                        std::str::from_utf8(&bytes[..len])
                            .ok()
                            .and_then(|s| s.chars().next())
                            .map(Key::Char),
                        len,
                    )
                }
            },
        };
        keys.extend(key);
        bytes = &bytes[used.max(1)..];
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_give_kitty_shared_memory_and_cell_size() {
        let caps = parse(b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[6;40;20t\x1b[?62;4c");
        assert_eq!(
            caps,
            Caps {
                kitty: true,
                shared_memory: true,
                cell: Some((20, 40))
            }
        );
        assert_eq!(caps.transfer(), Some(Transfer::Shared));
        let remote = parse(b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;ENOENT:no such file\x1b\\\x1b[?62c");
        assert_eq!(remote.transfer(), Some(Transfer::Zlib));
        let plain = parse(b"\x1b[?1;2c");
        assert_eq!(plain, Caps::default());
        assert_eq!(plain.transfer(), None);
        assert_eq!(da1_end(b"xx\x1b[?62;4c"), Some(10));
        assert_eq!(da1_end(b"\x1b[?62;4"), None);
    }

    #[test]
    fn keys_decode_arrows_tabs_and_text() {
        assert_eq!(
            decode("q\x1b[C\x1b[D\t\x1b[Z\x03\x1b[1;5Hé\x1b".as_bytes()),
            vec![
                Key::Char('q'),
                Key::Right,
                Key::Left,
                Key::Tab,
                Key::BackTab,
                Key::CtrlC,
                Key::Char('é'),
                Key::Esc
            ]
        );
    }
}
