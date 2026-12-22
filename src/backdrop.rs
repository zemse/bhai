//! Detect a light terminal background with OSC 11. The native frontend filters the
//! reply out of its input stream; direct terminals can use the synchronous probe.
#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::{Duration, Instant};

/// Explicit override for the background: `light` or `dark`.
const ENV: &str = "BHAI_BACKGROUND";

/// Long enough for a terminal over ssh; only one that answers neither query waits it out.
const TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) const QUERY: &[u8] = b"\x1b]11;?\x1b\\";
const REPLY_PREFIX: &[u8] = b"\x1b]11;rgb:";

/// The explicit override, or, when `ask`, the direct terminal's answer. A native
/// worker passes `false` and receives the real terminal's answer from the host.
pub fn light(ask: bool) -> Option<bool> {
    match std::env::var(ENV).as_deref() {
        Ok("light") => Some(true),
        Ok("dark") => Some(false),
        _ => ask.then(detect).flatten(),
    }
}

pub(crate) fn can_query() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !std::env::var("TERM").is_ok_and(|term| term == "dumb")
}

fn detect() -> Option<bool> {
    if !can_query() {
        return None;
    }
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/tty")
        .ok()?;
    let reply = ask(&tty)?;
    parse(&reply).map(is_light)
}

/// Filters a single OSC 11 reply, retaining only an incomplete candidate between reads.
#[derive(Default)]
pub(crate) struct Filter {
    pending: Vec<u8>,
}

impl Filter {
    /// Returns the bytes that are not the reply, and the background if found.
    pub(crate) fn push(&mut self, bytes: Vec<u8>) -> (Vec<u8>, Option<bool>) {
        let bytes = if self.pending.is_empty() {
            bytes
        } else {
            let mut pending = self.flush();
            pending.extend(bytes);
            pending
        };
        let mut offset = 0;
        while let Some(i) = bytes[offset..].iter().position(|&b| b == b'\x1b') {
            let at = offset + i;
            match candidate(&bytes[at..]) {
                Candidate::Reply(len, light) => {
                    let mut bytes = bytes;
                    bytes.drain(at..at + len);
                    return (bytes, Some(light));
                }
                Candidate::Incomplete => {
                    let mut bytes = bytes;
                    self.pending = bytes.split_off(at);
                    return (bytes, None);
                }
                Candidate::Other => offset = at + 1,
            }
        }
        (bytes, None)
    }

    /// An Escape key or the start of some other keyboard escape sequence.
    pub(crate) fn has_ambiguous_suffix(&self) -> bool {
        !self.pending.is_empty() && !self.pending.starts_with(REPLY_PREFIX)
    }

    pub(crate) fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

enum Candidate {
    Incomplete,
    Reply(usize, bool),
    Other,
}

fn candidate(bytes: &[u8]) -> Candidate {
    let Some(body) = bytes.strip_prefix(REPLY_PREFIX) else {
        return if REPLY_PREFIX.starts_with(bytes) {
            Candidate::Incomplete
        } else {
            Candidate::Other
        };
    };
    // Three components of at most four hex digits, and two separators.
    let color_len = body
        .iter()
        .take_while(|b| b.is_ascii_hexdigit() || **b == b'/')
        .count();
    if color_len > 14 {
        return Candidate::Other;
    }
    let len = match &body[color_len..] {
        [] | [b'\x1b'] => return Candidate::Incomplete,
        [b'\x07', ..] => 1,
        [b'\x1b', b'\\', ..] => 2,
        _ => return Candidate::Other,
    };
    let len = REPLY_PREFIX.len() + color_len + len;
    match parse(&bytes[..len]) {
        Some(rgb) => Candidate::Reply(len, is_light(rgb)),
        None => Candidate::Other,
    }
}

/// Send the queries with the tty raw, so the reply is neither echoed nor held for a
/// newline, and put the mode back whatever happens.
fn ask(tty: &File) -> Option<Vec<u8>> {
    let fd = tty.as_raw_fd();
    let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr initializes termios on success for this open tty.
    if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: tcgetattr returned 0, so saved is initialized.
    let saved = unsafe { saved.assume_init() };
    let mut raw = saved;
    // SAFETY: raw is a valid termios owned here.
    unsafe { libc::cfmakeraw(&mut raw) };
    // SAFETY: fd is the open tty and raw a valid termios.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
        return None;
    }
    let reply = exchange(tty);
    // SAFETY: as above, with the mode tcgetattr read.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &saved) };
    reply
}

fn exchange(mut tty: &File) -> Option<Vec<u8>> {
    tty.write_all(QUERY).ok()?;
    // DA1 ends the synchronous probe early if this terminal ignores OSC 11.
    tty.write_all(b"\x1b[c").ok()?;
    tty.flush().ok()?;
    let deadline = Instant::now() + TIMEOUT;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 256];
    // Read without blocking and nap between reads, not poll: Darwin's poll on /dev/tty
    // answers POLLNVAL at once, and a blocking read then waits forever on a terminal that
    // never replies.
    while !answered(&reply) && Instant::now() < deadline {
        match tty.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => reply.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(reply)
}

/// Whether the DA1 reply, `ESC [ ? ... c`, has come in. It is sent after OSC 11, so
/// everything the terminal had to say is in by then.
fn answered(reply: &[u8]) -> bool {
    reply
        .windows(3)
        .position(|w| w == b"\x1b[?")
        .is_some_and(|at| reply[at + 3..].contains(&b'c'))
}

/// The colour in an OSC 11 reply, `ESC ] 11 ; rgb:RRRR/GGGG/BBBB` ended by BEL or ST,
/// with one to four hex digits a component, scaled to eight bits.
fn parse(reply: &[u8]) -> Option<[u8; 3]> {
    let text = String::from_utf8_lossy(reply);
    let start = text.find("\x1b]11;")? + 5;
    let body = &text[start..];
    let end = body.find(['\x07', '\x1b'])?;
    let spec = body[..end].strip_prefix("rgb:")?;
    let mut parts = spec.split('/');
    let mut rgb = [0u8; 3];
    for slot in &mut rgb {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 4 {
            return None;
        }
        let value = u32::from_str_radix(part, 16).ok()?;
        let max = (1u32 << (4 * part.len())) - 1;
        *slot = (value * 255 / max) as u8;
    }
    parts.next().is_none().then_some(rgb)
}

/// Light when its luma, Rec. 709 weights, is above the midpoint.
fn is_light([r, g, b]: [u8; 3]) -> bool {
    0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b) > 127.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_ended_by_st_or_bel_gives_its_colour() {
        assert_eq!(
            parse(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;22c"),
            Some([255, 255, 255])
        );
        assert_eq!(parse(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07"), Some([30, 30, 46]));
    }

    #[test]
    fn components_of_any_width_scale_to_eight_bits() {
        assert_eq!(parse(b"\x1b]11;rgb:f/0/8\x07"), Some([255, 0, 136]));
        assert_eq!(parse(b"\x1b]11;rgb:fd/f6/e3\x07"), Some([253, 246, 227]));
        assert_eq!(parse(b"\x1b]11;rgb:800/000/fff\x07"), Some([127, 0, 255]));
    }

    #[test]
    fn a_reply_without_a_colour_gives_nothing() {
        let replies: [&[u8]; 8] = [
            b"",
            b"\x1b[?62;22c",
            b"\x1b]11;rgb:ffff/ffff\x07",
            b"\x1b]11;rgb:ffff/ffff/ffff/ffff\x07",
            b"\x1b]11;rgb:fffff/0/0\x07",
            b"\x1b]11;rgb:gg/00/00\x07",
            b"\x1b]11;rgb:ffff/ffff/ffff",
            b"\x1b]10;rgb:ffff/ffff/ffff\x07",
        ];
        for reply in replies {
            assert_eq!(parse(reply), None, "{reply:?}");
        }
    }

    #[test]
    fn a_light_background_is_told_from_a_dark_one() {
        assert!(is_light([255, 255, 255]));
        assert!(is_light([253, 246, 227]));
        assert!(!is_light([0, 0, 0]));
        assert!(!is_light([30, 30, 46]));
        assert!(!is_light([0, 43, 54]));
    }

    #[test]
    fn the_wait_ends_on_the_device_attributes_reply() {
        assert!(!answered(b""));
        assert!(!answered(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"));
        assert!(!answered(b"\x1b]11;rgb:0/0/0\x07\x1b[?62;22"));
        assert!(answered(b"\x1b]11;rgb:0/0/0\x07\x1b[?62;22c"));
        assert!(answered(b"\x1b[?1;2c"));
    }
}
