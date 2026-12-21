//! Keys for a chat app: unlike underlay::term::keys this keeps full UTF-8
//! text, backspace and pasted text.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::sync::Mutex;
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
    /// Alt-Enter or Shift-Enter: a new line in the text, not sent.
    NewLine,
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
    /// The terminal's window got the keyboard, or lost it.
    Focus(bool),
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

/// Bracketed paste, SGR mouse and window focus reports on / off.
pub const PASTE_ON: &[u8] = b"\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h";
pub const PASTE_OFF: &[u8] = b"\x1b[?1004l\x1b[?1006l\x1b[?1000l\x1b[?2004l";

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

/// What was read but isn't whole yet: a paste still coming, half a letter or
/// key code (the terminal hands over about 4 KB at a time).
static REST: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// How long the rest of a paste may take, and of anything else.
const PASTE_WAIT: Duration = Duration::from_secs(2);
const KEY_WAIT: Duration = Duration::from_millis(30);
/// A paste is handed over at this size even when it goes on.
const PASTE_MAX: usize = 8 << 20;

/// Keys pressed within `timeout` (empty when none).
/// Something for the main loop from another thread ends the wait too.
pub fn keys(timeout: Duration) -> Vec<Key> {
    let stdin = rustix::stdio::stdin();
    let ts = |t: Duration| Timespec { tv_sec: t.as_secs() as i64, tv_nsec: t.subsec_nanos() as i64 };
    let woken = crate::wake::fd();
    let mut fds = vec![PollFd::new(&stdin, PollFlags::IN)];
    fds.extend(woken.as_ref().map(|w| PollFd::new(w, PollFlags::IN)));
    // (a changed window size, SIGWINCH, ends it as well)
    let _ = poll(&mut fds, Some(&ts(timeout)));
    if fds.get(1).is_some_and(|f| !f.revents().is_empty()) {
        crate::wake::clear();
    }
    if fds[0].revents().is_empty() {
        return Vec::new();
    }
    let ready = |t: Duration| matches!(poll(&mut [PollFd::new(&stdin, PollFlags::IN)], Some(&ts(t))), Ok(n) if n > 0);
    let Ok(mut rest) = REST.lock() else { return Vec::new() };
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        match rustix::io::read(stdin, &mut buf) {
            Ok(n) if n > 0 => rest.extend_from_slice(&buf[..n]),
            _ => break,
        }
        let (keys, used) = decode_some(&rest);
        out.extend(keys);
        rest.drain(..used);
        let wait = if rest.starts_with(PASTE_START) || rest.starts_with(GRAPHICS) { PASTE_WAIT } else { KEY_WAIT };
        if rest.is_empty() || rest.len() > PASTE_MAX || !ready(wait) {
            break;
        }
    }
    // nothing more came: taken as it is
    out.extend(decode(&rest));
    rest.clear();
    out
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
/// The terminal's answer about pictures, up to `ESC \`: one that comes after
/// the probe gave up (a slow ssh line) is no typing.
const GRAPHICS: &[u8] = b"\x1b_G";
const GRAPHICS_END: &[u8] = b"\x1b\\";

/// The end of `b` that is only the beginning of something: where it starts.
fn unfinished(b: &[u8]) -> bool {
    match b {
        _ if b.starts_with(PASTE_START) => !b.windows(PASTE_END.len()).any(|w| w == PASTE_END),
        _ if b.starts_with(GRAPHICS) => !b.windows(GRAPHICS_END.len()).any(|w| w == GRAPHICS_END),
        [0x1b, b'[' | b'O' | b'_'] => true,
        [0x1b, b'[', rest @ ..] => !rest.iter().any(|c| (0x40..=0x7e).contains(c)),
        [c @ 0xc0..=0xf7, rest @ ..] => {
            let more = if *c >= 0xf0 { 3 } else { 1 + usize::from(*c >= 0xe0) };
            rest.len() < more && rest.iter().all(|c| (0x80..0xc0).contains(c))
        }
        _ => false,
    }
}

/// The whole keys at the start of `b`, and how many bytes they took.
fn decode_some(b: &[u8]) -> (Vec<Key>, usize) {
    let mut keys = Vec::new();
    let mut at = 0;
    while at < b.len() && !unfinished(&b[at..]) {
        at += decode_one(&b[at..], &mut keys);
    }
    (keys, at)
}

/// Every key in `b`, an unfinished one at its end taken as it is.
pub fn decode(b: &[u8]) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut at = 0;
    while at < b.len() {
        at += decode_one(&b[at..], &mut keys);
    }
    keys
}

/// The key at the start of `b` (not empty): the bytes it took.
fn decode_one(b: &[u8], keys: &mut Vec<Key>) -> usize {
    if let Some(rest) = b.strip_prefix(PASTE_START) {
        let end = rest.windows(PASTE_END.len()).position(|w| w == PASTE_END).unwrap_or(rest.len());
        keys.push(Key::Paste(String::from_utf8_lossy(&rest[..end]).replace("\r\n", "\n").replace('\r', "\n")));
        return (PASTE_START.len() + end + PASTE_END.len()).min(b.len());
    }
    if b.starts_with(GRAPHICS) {
        return b.windows(GRAPHICS_END.len()).position(|w| w == GRAPHICS_END).map_or(b.len(), |e| e + GRAPHICS_END.len());
    }
    let (key, used) = match b {
        [0x1b, b'[', b'A', ..] => (Some(Key::Up), 3),
        [0x1b, b'[', b'B', ..] => (Some(Key::Down), 3),
        [0x1b, b'[', b'C', ..] => (Some(Key::Right), 3),
        [0x1b, b'[', b'D', ..] => (Some(Key::Left), 3),
        [0x1b, b'[', b'Z', ..] => (Some(Key::BackTab), 3),
        [0x1b, b'[', b'I', ..] => (Some(Key::Focus(true)), 3),
        [0x1b, b'[', b'O', ..] => (Some(Key::Focus(false)), 3),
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
        _ if b.starts_with(b"\x1b[13;2u") || b.starts_with(b"\x1b[13;3u") => (Some(Key::NewLine), 7),
        _ if b.starts_with(b"\x1b[27;2;13~") || b.starts_with(b"\x1b[27;3;13~") => (Some(Key::NewLine), 10),
        [0x1b, b'[', ..] | [0x1b, b'O', ..] => {
            let end = b[2..].iter().position(|c| (0x40..=0x7e).contains(c)).map_or(b.len(), |e| e + 3);
            (None, end)
        }
        // Alt-Enter, and how terminals with longer key codes send it and Shift-Enter
        [0x1b, b'\r' | b'\n', ..] => (Some(Key::NewLine), 2),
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
    used.clamp(1, b.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf8_and_specials() {
        assert_eq!(decode("ї\x7f\r".as_bytes()), vec![Key::Char('ї'), Key::Backspace, Key::Enter]);
        assert_eq!(decode(b"\x1b[A\x1b[O\x1b[I\x1b"), vec![Key::Up, Key::Focus(false), Key::Focus(true), Key::Esc]);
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

    /// A long paste comes in pieces: none of it may be taken as typed keys
    /// (its Enter would send half a text).
    #[test]
    fn a_paste_in_pieces_stays_one() {
        let text = "рядок один\r\nрядок два\r".repeat(400);
        let all = [PASTE_START, text.as_bytes(), PASTE_END, b"x"].concat();
        let (mut rest, mut got) = (Vec::new(), Vec::new());
        for piece in all.chunks(4095) {
            rest.extend_from_slice(piece);
            let (keys, used) = decode_some(&rest);
            got.extend(keys);
            rest.drain(..used);
        }
        assert!(rest.is_empty());
        assert_eq!(got, vec![Key::Paste("рядок один\nрядок два\n".repeat(400)), Key::Char('x')]);
    }

    #[test]
    fn half_a_letter_or_key_code_waits() {
        for (whole, key) in [
            ("ї".as_bytes(), Key::Char('ї')),
            ("👍".as_bytes(), Key::Char('👍')),
            (b"\x1b[<65;1;2M", Key::Mouse(Mouse::WheelDown, 1, 2)),
            (b"\x1b[6~", Key::PageDown),
        ] {
            for cut in 1..whole.len() {
                if whole[..cut] == [0x1b] {
                    continue; // Esc itself
                }
                assert_eq!(decode_some(&whole[..cut]), (vec![], 0), "{cut}");
            }
            assert_eq!(decode_some(whole), (vec![key], whole.len()));
        }
        // bytes that never become a letter don't hold up what follows
        assert_eq!(decode_some(b"\xc3a"), (vec![Key::Char('a')], 2));
    }

    #[test]
    fn late_answers_of_the_terminal_are_no_typing() {
        let late = b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;ENOENT:q\x1b\\\x1b[6;40;20t\x1b[?62;4cq";
        assert_eq!(decode(late), vec![Key::Char('q')]);
        for cut in 0..late.len() {
            if late[..cut].ends_with(b"\x1b") && !late[..cut - 1].ends_with(b"q") && late[cut] != b'\\' {
                continue; // Esc itself
            }
            let (keys, used) = decode_some(&late[..cut]);
            assert_eq!(keys, vec![], "{cut}");
            assert_eq!(decode(&late[used..]), vec![Key::Char('q')], "{cut}");
        }
    }

    #[test]
    fn new_line_without_sending() {
        assert_eq!(decode(b"\x1b\r\x1b[13;2u\x1b[27;2;13~\r"), vec![Key::NewLine, Key::NewLine, Key::NewLine, Key::Enter]);
    }
}
