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
        // from here on dropping it undoes raw mode, a failed write too
        let screen = Screen { saved };
        let mut out = io::stdout().lock();
        out.write_all(ENTER)?;
        out.flush()?;
        drop(out);
        Ok(screen)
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
/// A reply later than that is no key: [`keys`] skips it.
pub fn probe(timeout: Duration) -> Caps {
    let name = format!("/underlay-probe-{}", std::process::id());
    let shm = kitty::shm::write(&name, &[0, 0, 0]).is_ok();
    let mut query = Vec::new();
    // tmux takes the graphics queries for a new pane title: keep its own
    let tmux = std::env::var_os("TMUX").is_some();
    if tmux {
        query.extend_from_slice(b"\x1b[22;2t");
    }
    query.extend_from_slice(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    if shm {
        let _ = write!(
            query,
            "\x1b_Gi=32,s=1,v=1,a=q,t=s,f=24;{}\x1b\\",
            base64::engine::general_purpose::STANDARD.encode(&name)
        );
    }
    if tmux {
        query.extend_from_slice(b"\x1b[23;2t");
    }
    query.extend_from_slice(b"\x1b[16t\x1b[c");
    let mut stdout = io::stdout().lock();
    let mut replies = Vec::new();
    if stdout
        .write_all(&query)
        .and_then(|_| stdout.flush())
        .is_ok()
    {
        read_until(timeout, &mut replies, has_da1);
        // Some setups answer the device-attributes query twice, a short answer first
        // (seen in Ghostty: "\x1b[?62;c" before the graphics replies). Without those
        // replies keep reading briefly, so any behind it are not lost.
        let answered = |bytes: &[u8]| parse(bytes).1 >= if shm { 2 } else { 1 };
        if !answered(&replies) {
            read_until(Duration::from_millis(60), &mut replies, answered);
        }
    }
    if shm {
        kitty::shm::unlink(&name);
    }
    parse(&replies).0
}

/// [`probe`] for a program that stays in the shell's screen: raw mode only
/// for the time of the questions.
pub fn probe_inline(timeout: Duration) -> io::Result<Caps> {
    let saved = saved_mode()?;
    let mut raw = saved.clone();
    raw.make_raw();
    termios::tcsetattr(io::stdin(), OptionalActions::Drain, &raw)?;
    let caps = probe(timeout);
    termios::tcsetattr(io::stdin(), OptionalActions::Drain, &saved)?;
    Ok(caps)
}

/// Read stdin into `bytes` until `done` says so or the time is up.
fn read_until(timeout: Duration, bytes: &mut Vec<u8>, done: impl Fn(&[u8]) -> bool) {
    let deadline = Instant::now() + timeout;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if !wait_input(left) || !read_input(bytes) || done(bytes) {
            break;
        }
    }
}

/// Append what stdin has. False at its end or on an error.
fn read_input(bytes: &mut Vec<u8>) -> bool {
    let mut buf = [0u8; 1024];
    match rustix::io::retry_on_intr(|| rustix::io::read(io::stdin(), &mut buf)) {
        Ok(0) | Err(_) => false,
        Ok(n) => {
            bytes.extend_from_slice(&buf[..n]);
            true
        }
    }
}

/// Wait for input. A signal (a resize, in a program that handles it) does
/// not end the wait.
fn wait_input(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let left = Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        match poll(&mut fds, Some(&left)) {
            Err(rustix::io::Errno::INTR) => {}
            ready => return matches!(ready, Ok(n) if n > 0),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The complete `CSI <params> <final>` sequences in `bytes`.
fn csi(bytes: &[u8]) -> impl Iterator<Item = (&str, u8)> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        loop {
            let body = &rest[find(rest, b"\x1b[")? + 2..];
            let end = body.iter().position(|b| !(0x20..0x40).contains(b))?;
            rest = &body[end..];
            if (0x40..0x7f).contains(&body[end]) {
                return Some((std::str::from_utf8(&body[..end]).ok()?, body[end]));
            }
        }
    })
}

/// Whether the device attributes reply (`CSI ? ... c`) is there. Other
/// private replies, meant for an earlier program, may stand before it.
fn has_da1(bytes: &[u8]) -> bool {
    csi(bytes).any(|(params, end)| end == b'c' && params.starts_with('?'))
}

/// What the replies say, and how many of the graphics queries are answered.
fn parse(bytes: &[u8]) -> (Caps, usize) {
    let mut caps = Caps::default();
    let mut answers = [false; 2];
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
                    "i=31" => {
                        caps.kitty |= ok;
                        answers[0] = true;
                    }
                    "i=32" => {
                        caps.shared_memory |= ok;
                        answers[1] = true;
                    }
                    _ => {}
                }
            }
        }
        rest = &body[end + 2..];
    }
    // CSI 6 ; height ; width t
    for (params, end) in csi(bytes) {
        if end == b't'
            && let Some((h, w)) = params.strip_prefix("6;").and_then(|p| p.split_once(';'))
            && let (Ok(h), Ok(w)) = (h.parse::<u16>(), w.parse::<u16>())
            && w > 1
            && h > 1
        {
            caps.cell = Some((w, h));
        }
    }
    caps.shared_memory &= caps.kitty;
    (caps, answers.into_iter().filter(|a| *a).count())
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
    let mut bytes = Vec::new();
    if !wait_input(timeout) || !read_input(&mut bytes) {
        return Vec::new();
    }
    let (mut keys, mut used) = decode(&bytes);
    // a sequence cut short: the rest is on its way, unless it was the Esc key
    while used < bytes.len() && bytes.len() < 1 << 16 && wait_input(Duration::from_millis(25)) && read_input(&mut bytes) {
        (keys, used) = decode(&bytes);
    }
    if bytes[used..].first() == Some(&0x1b) && bytes.len() - used <= 2 {
        // Esc alone, or Alt with a key that also starts a sequence
        keys.push(Key::Esc);
        keys.extend(bytes[used..].get(1).map(|b| Key::Char(char::from(*b))));
    }
    keys
}

/// The keys in `bytes`, and how many bytes they take: less than all when the
/// last one is cut short.
fn decode(bytes: &[u8]) -> (Vec<Key>, usize) {
    let (mut keys, mut used) = (Vec::new(), 0);
    while used < bytes.len() {
        let Some((key, len)) = decode_one(&bytes[used..]) else {
            break;
        };
        keys.extend(key);
        used += len;
    }
    (keys, used)
}

/// The first key (None for a sequence that is no key) and its length; None
/// when the bytes end inside it.
fn decode_one(bytes: &[u8]) -> Option<(Option<Key>, usize)> {
    Some(match bytes {
        [0x1b] | [0x1b, b'_'] => return None,
        // a graphics reply that came after the probe gave up
        [0x1b, b'_', b'G', body @ ..] => (None, find(body, b"\x1b\\")? + 5),
        [0x1b, b'[', b'A', ..] => (Some(Key::Up), 3),
        [0x1b, b'[', b'B', ..] => (Some(Key::Down), 3),
        [0x1b, b'[', b'C', ..] => (Some(Key::Right), 3),
        [0x1b, b'[', b'D', ..] => (Some(Key::Left), 3),
        [0x1b, b'[', b'Z', ..] => (Some(Key::BackTab), 3),
        // unknown sequence: skip to its final byte
        [0x1b, b'[' | b'O', body @ ..] => (None, body.iter().position(|b| (0x40..=0x7e).contains(b))? + 3),
        [0x1b, ..] => (Some(Key::Esc), 1),
        [3, ..] => (Some(Key::CtrlC), 1),
        [b'\t', ..] => (Some(Key::Tab), 1),
        [b'\r' | b'\n', ..] => (Some(Key::Enter), 1),
        [b, ..] => {
            let len = match b {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            let text = std::str::from_utf8(bytes.get(..len)?).ok();
            (text.and_then(|s| s.chars().next()).map(Key::Char), len)
        }
        [] => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_give_kitty_shared_memory_and_cell_size() {
        let parse = |bytes| parse(bytes).0;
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
        // answers to an earlier program's questions stand first
        let late = parse(b"\x1b[6;5R\x1b[?2026;2$y\x1b[6;40;20t\x1b[?62c");
        assert_eq!(late.cell, Some((20, 40)));
        assert!(has_da1(b"xx\x1b[?62;4c"));
        assert!(has_da1(b"\x1b[?2026;2$y\x1b[?62;4c"));
        assert!(has_da1(b"\x1b[\x1b[?62;4c"));
        assert!(!has_da1(b"\x1b[?62;4"));
        assert!(!has_da1(b"\x1b[?2026;2$y\x1b[6;40;20t"));
    }

    #[test]
    fn keys_decode_arrows_tabs_and_text() {
        assert_eq!(
            decode("q\x1b[C\x1b[D\t\x1b[Z\x03\x1b[1;5Hé\x1bx".as_bytes()).0,
            vec![
                Key::Char('q'),
                Key::Right,
                Key::Left,
                Key::Tab,
                Key::BackTab,
                Key::CtrlC,
                Key::Char('é'),
                Key::Esc,
                Key::Char('x')
            ]
        );
    }

    #[test]
    fn late_replies_are_no_keys_and_cut_sequences_wait_for_the_rest() {
        let late = b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;ENOENT:q\x1b\\\x1b[6;40;20t\x1b[?62;4cq";
        assert_eq!(decode(late), (vec![Key::Char('q')], late.len()));
        // cut anywhere, no key comes of the first part
        for cut in 0..late.len() {
            let (keys, used) = decode(&late[..cut]);
            assert!(keys.is_empty() && used <= cut, "{cut}: {keys:?}");
            assert_eq!(decode(&late[used..]).0, vec![Key::Char('q')], "{cut}");
        }
        assert_eq!(decode("aé".as_bytes().split_last().unwrap().1), (vec![Key::Char('a')], 1));
    }
}
