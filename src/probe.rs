//! What the terminal can show, asked the way yt asks (ytcli termio.rs):
//! unlike underlay::term::probe this waits a moment after the DA1 reply,
//! since graphics answers can come after it (underterm, terminals behind a
//! pty relay), and trusts known kitty terminals that stay quiet.

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::io::{self, Write};
use std::time::{Duration, Instant};
use underlay::kitty::Transfer;

pub struct Graphics {
    pub transfer: Option<Transfer>,
    /// Cell size in pixels, (width, height).
    pub cell: Option<(u16, u16)>,
}

fn wait_input(timeout: Duration) -> bool {
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let end = Instant::now() + timeout;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let left = Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ };
        match poll(&mut fds, Some(&left)) {
            // (a changed window size, SIGWINCH, doesn't end the wait)
            Err(rustix::io::Errno::INTR) => {}
            ready => return matches!(ready, Ok(n) if n > 0),
        }
    }
}

fn read_some(buf: &mut Vec<u8>) {
    let mut chunk = [0u8; 1024];
    if let Ok(n) = rustix::io::read(io::stdin(), &mut chunk) {
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn shm_probe_object(name: &str) -> bool {
    use rustix::{fs, shm};
    let Ok(fd) = shm::open(name, shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR, fs::Mode::RUSR | fs::Mode::WUSR) else {
        return false;
    };
    fs::ftruncate(&fd, 3).is_ok()
}

/// Ask for kitty graphics (direct and shared memory) and the cell size. Call
/// in raw mode.
pub fn probe() -> Graphics {
    let name = format!("/underchat-probe-{}", std::process::id());
    let shm = shm_probe_object(&name);
    let mut query = Vec::new();
    // tmux takes the questions about pictures for a new pane title: keep its own
    let tmux = std::env::var_os("TMUX").is_some();
    if tmux {
        query.extend_from_slice(b"\x1b[22;2t");
    }
    query.extend_from_slice(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    if shm {
        use base64::Engine;
        let _ = write!(query, "\x1b_Gi=32,s=1,v=1,a=q,t=s,f=24;{}\x1b\\", base64::engine::general_purpose::STANDARD.encode(&name));
    }
    if tmux {
        query.extend_from_slice(b"\x1b[23;2t");
    }
    query.extend_from_slice(b"\x1b[16t\x1b[c");
    let mut replies = Vec::new();
    let mut out = io::stdout().lock();
    if out.write_all(&query).and_then(|_| out.flush()).is_ok() {
        let start = Instant::now();
        let mut da1_at: Option<Instant> = None;
        let answered = |r: &[u8]| find(r, b"_Gi=31;") && (!shm || find(r, b"_Gi=32;"));
        loop {
            // graphics answers can trail the DA1 reply; give them a moment
            let limit = match da1_at {
                Some(at) => at + Duration::from_millis(300),
                None => start + Duration::from_millis(1500),
            };
            let Some(left) = limit.checked_duration_since(Instant::now()) else { break };
            if !wait_input(left) {
                break;
            }
            read_some(&mut replies);
            if da1_at.is_none() && da1_seen(&replies) {
                da1_at = Some(Instant::now());
            }
            if da1_at.is_some() && answered(&replies) {
                break;
            }
        }
    }
    if shm {
        let _ = rustix::shm::unlink(name.as_str());
    }
    let mut g = parse(&replies);
    if g.transfer.is_none() && known_kitty_terminal() {
        g.transfer = Some(Transfer::Zlib);
    }
    g
}

fn da1_seen(bytes: &[u8]) -> bool {
    let mut from = 0;
    while let Some(p) = bytes[from..].windows(3).position(|w| w == b"\x1b[?") {
        let start = from + p + 3;
        let digits = bytes[start..].iter().take_while(|c| c.is_ascii_digit() || **c == b';').count();
        if bytes.get(start + digits) == Some(&b'c') {
            return true;
        }
        from = start;
    }
    false
}

fn known_kitty_terminal() -> bool {
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default().to_lowercase();
    let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
    ["ghostty", "kitty", "wezterm", "underterm"].iter().any(|t| program.contains(t) || term.contains(t)) && std::env::var_os("TMUX").is_none()
}

fn parse(r: &[u8]) -> Graphics {
    let kitty = find(r, b"_Gi=31;OK");
    let shm = kitty && find(r, b"_Gi=32;OK");
    let transfer = match (kitty, shm) {
        (true, true) => Some(Transfer::Shared),
        (true, false) => Some(Transfer::Zlib),
        _ => None,
    };
    // CSI 6 ; height ; width t (an answer to an earlier program, a cursor
    // place in line 6, may stand before it)
    let mut cell = None;
    let text = String::from_utf8_lossy(r);
    for rest in text.split("\x1b[6;").skip(1) {
        let end = rest.find(|c: char| !c.is_ascii_digit() && c != ';').unwrap_or(rest.len());
        if rest[end..].starts_with('t')
            && let Some((h, w)) = rest[..end].split_once(';')
            && let (Ok(h), Ok(w)) = (h.parse::<u16>(), w.parse::<u16>())
            && w > 1
            && h > 1
        {
            cell = Some((w, h));
        }
    }
    Graphics { transfer, cell }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_reply_after_da1_counts() {
        let g = parse(b"\x1b[?62;22c\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[6;20;10t");
        assert!(matches!(g.transfer, Some(Transfer::Shared)));
        assert_eq!(g.cell, Some((10, 20)));
        assert!(da1_seen(b"\x1b[?62;22c"));
        assert_eq!(parse(b"\x1b[6;5R\x1b[6;40;20t\x1b[?62c").cell, Some((20, 40)));
    }
}
