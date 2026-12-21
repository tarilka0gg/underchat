//! Keys for a chat app: unlike underlay::term::keys this keeps full UTF-8
//! text, backspace and pasted text.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Enter,
    Backspace,
    Esc,
    CtrlC,
    CtrlD,
    CtrlU,
    CtrlV,
    CtrlS,
    Home,
    End,
    Delete,
    /// Ctrl or Alt with ← / →: a word at a time.
    WordLeft,
    WordRight,
    /// Delete the word before the cursor.
    CtrlW,
    /// Delete from the cursor to the end.
    CtrlK,
    /// SGR mouse: what happened, at the 1-based cell (column, row).
    Mouse(Mouse, u16, u16),
    /// Bracketed paste, sent as one piece.
    Paste(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mouse {
    Left,
    Right,
    WheelUp,
    WheelDown,
}

/// Bracketed paste and SGR mouse reports on / off.
pub const PASTE_ON: &[u8] = b"\x1b[?2004h\x1b[?1000h\x1b[?1006h";
pub const PASTE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1000l\x1b[?2004l";

/// `\x1b[<b;x;yM` (press) or `m` (release): the key and the bytes used.
fn mouse(b: &[u8]) -> (Option<Key>, usize) {
    let Some(end) = b.iter().position(|&c| c == b'M' || c == b'm') else { return (None, b.len()) };
    let body = std::str::from_utf8(&b[3..end]).unwrap_or("");
    let mut n = body.split(';').map(|p| p.parse::<u16>().unwrap_or(0));
    let (btn, x, y) = (n.next().unwrap_or(0), n.next().unwrap_or(0), n.next().unwrap_or(0));
    let press = b[end] == b'M';
    let what = match btn & !(4 | 8 | 16) {
        0 if press => Some(Mouse::Left),
        2 if press => Some(Mouse::Right),
        64 => Some(Mouse::WheelUp),
        65 => Some(Mouse::WheelDown),
        _ => None,
    };
    (what.map(|m| Key::Mouse(m, x, y)), end + 1)
}

/// Keys pressed within `timeout` (empty when none).
pub fn keys(timeout: Duration) -> Vec<Key> {
    let stdin = rustix::stdio::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let ts = Timespec { tv_sec: timeout.as_secs() as i64, tv_nsec: timeout.subsec_nanos() as i64 };
    if !matches!(poll(&mut fds, Some(&ts)), Ok(n) if n > 0) {
        return Vec::new();
    }
    let mut buf = vec![0u8; 64 * 1024];
    match rustix::io::read(stdin, &mut buf) {
        Ok(n) => decode(&buf[..n]),
        Err(_) => Vec::new(),
    }
}

pub fn decode(mut b: &[u8]) -> Vec<Key> {
    let mut keys = Vec::new();
    while !b.is_empty() {
        if let Some(rest) = b.strip_prefix(b"\x1b[200~") {
            let end = rest.windows(6).position(|w| w == b"\x1b[201~").unwrap_or(rest.len());
            keys.push(Key::Paste(String::from_utf8_lossy(&rest[..end]).replace('\r', "\n")));
            b = &rest[(end + 6).min(rest.len())..];
            continue;
        }
        let (key, used) = match b {
            [0x1b, b'[', b'A', ..] => (Some(Key::Up), 3),
            [0x1b, b'[', b'B', ..] => (Some(Key::Down), 3),
            [0x1b, b'[', b'C', ..] => (Some(Key::Right), 3),
            [0x1b, b'[', b'D', ..] => (Some(Key::Left), 3),
            [0x1b, b'[', b'Z', ..] => (Some(Key::BackTab), 3),
            [0x1b, b'[', b'5', b'~', ..] => (Some(Key::PageUp), 4),
            [0x1b, b'[', b'6', b'~', ..] => (Some(Key::PageDown), 4),
            [0x1b, b'[', b'H', ..] | [0x1b, b'O', b'H', ..] => (Some(Key::Home), 3),
            [0x1b, b'[', b'F', ..] | [0x1b, b'O', b'F', ..] => (Some(Key::End), 3),
            [0x1b, b'[', b'1', b';', b'3' | b'5', b'D', ..] => (Some(Key::WordLeft), 6),
            [0x1b, b'[', b'1', b';', b'3' | b'5', b'C', ..] => (Some(Key::WordRight), 6),
            [0x1b, b'b', ..] => (Some(Key::WordLeft), 2),
            [0x1b, b'f', ..] => (Some(Key::WordRight), 2),
            [0x1b, b'[', b'3', b'~', ..] => (Some(Key::Delete), 4),
            [0x1b, b'[', b'1' | b'7', b'~', ..] => (Some(Key::Home), 4),
            [0x1b, b'[', b'4' | b'8', b'~', ..] => (Some(Key::End), 4),
            [0x1b, b'[', b'<', ..] => mouse(b),
            [0x1b, b'[', ..] | [0x1b, b'O', ..] => {
                let end = b[2..].iter().position(|c| (0x40..=0x7e).contains(c)).map_or(b.len(), |e| e + 3);
                (None, end)
            }
            [0x1b, ..] => (Some(Key::Esc), 1),
            [3, ..] => (Some(Key::CtrlC), 1),
            [4, ..] => (Some(Key::CtrlD), 1),
            [0x15, ..] => (Some(Key::CtrlU), 1),
            [1, ..] => (Some(Key::Home), 1),
            [5, ..] => (Some(Key::End), 1),
            [0x17, ..] => (Some(Key::CtrlW), 1),
            [0x0b, ..] => (Some(Key::CtrlK), 1),
            [0x16, ..] => (Some(Key::CtrlV), 1),
            [0x13, ..] => (Some(Key::CtrlS), 1),
            [b'\t', ..] => (Some(Key::Tab), 1),
            [b'\r' | b'\n', ..] => (Some(Key::Enter), 1),
            [0x7f | 8, ..] => (Some(Key::Backspace), 1),
            [c, ..] if *c < 0x20 => (None, 1),
            _ => {
                let len = match b[0] {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                }
                .min(b.len());
                match std::str::from_utf8(&b[..len]).ok().and_then(|s| s.chars().next()) {
                    Some(ch) => (Some(Key::Char(ch)), len),
                    None => (None, 1),
                }
            }
        };
        keys.extend(key);
        b = &b[used.max(1)..];
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf8_and_specials() {
        assert_eq!(decode("ї\x7f\r".as_bytes()), vec![Key::Char('ї'), Key::Backspace, Key::Enter]);
        assert_eq!(decode(b"\x1b[A\x1b"), vec![Key::Up, Key::Esc]);
        assert_eq!(
            decode(b"\x1b[1;5D\x1b[1;3C\x1b[3~\x01\x05\x17\x0b"),
            vec![Key::WordLeft, Key::WordRight, Key::Delete, Key::Home, Key::End, Key::CtrlW, Key::CtrlK]
        );
        assert_eq!(decode(b"\x1b[200~a\rb\x1b[201~x"), vec![Key::Paste("a\nb".into()), Key::Char('x')]);
        assert_eq!(
            decode(b"\x1b[<0;12;3M\x1b[<0;12;3m\x1b[<65;1;2M\x04\x15"),
            vec![Key::Mouse(Mouse::Left, 12, 3), Key::Mouse(Mouse::WheelDown, 1, 2), Key::CtrlD, Key::CtrlU,]
        );
    }
}
