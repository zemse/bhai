//! Whether the terminal's background is light, asked of the terminal with OSC 11.
//! The query is followed by a primary device attributes request (DA1), which every
//! terminal answers, so one that ignores OSC 11 ends the wait at once instead of at the
//! timeout, and no late reply is left to be read as typed input.
#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::{Duration, Instant};

/// Carries the answer from the frontend, which owns the real terminal, to the session it
/// starts on a pty of its own: `light` or `dark`.
pub const ENV: &str = "BHAI_BACKGROUND";

/// Long enough for a terminal over ssh; only one that answers neither query waits it out.
const TIMEOUT: Duration = Duration::from_millis(250);

const QUERY: &[u8] = b"\x1b]11;?\x1b\\\x1b[c";

/// The background as the frontend passed it down, else, when `ask`, as the terminal
/// answers. `None` when nothing could be learned. A native session's child does not
/// ask: its pty may have nothing attached, so the query would wait out the timeout and
/// be left in the output the frontend replays.
pub fn light(ask: bool) -> Option<bool> {
    match std::env::var(ENV).as_deref() {
        Ok("light") => return Some(true),
        Ok("dark") => return Some(false),
        _ => {}
    }
    ask.then(detect).flatten()
}

/// Ask the terminal, when there is one to ask.
pub fn detect() -> Option<bool> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return None;
    }
    if std::env::var("TERM").is_ok_and(|term| term == "dumb") {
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

/// `light` or `dark`, the value of `ENV`.
pub fn value(light: bool) -> &'static str {
    if light { "light" } else { "dark" }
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
    tty.flush().ok()?;
    let deadline = Instant::now() + TIMEOUT;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 256];
    while !answered(&reply) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut fds = [libc::pollfd {
            fd: tty.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: poll reads and writes exactly this one live descriptor.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, left.as_millis() as _) };
        if ready <= 0 || fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        // Darwin can report a tty readable with nothing to read, so the read must not block.
        match tty.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => reply.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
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
