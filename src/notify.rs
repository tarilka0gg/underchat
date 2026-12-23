//! Desktop notifications for new messages and calls: spoken straight to the
//! desktop's notification service over D-Bus, so they look and behave as
//! everyone else's. One stands for a chat: more messages are added to it, and
//! it goes away when the chat is read. (`notify-send` would show the texts in
//! the process list, and can't take a notification back.)

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// Messages of a chat kept in its notification.
const LINES: usize = 4;
/// Letters of one message.
const LETTERS: usize = 200;

/// What a notification is about: account, chat.
pub type Key = (String, String);

#[derive(Default)]
struct Shown {
    /// The service's number for it; 0 until it answers.
    id: u32,
    lines: Vec<String>,
    /// The text it should have by now, when more came before the answer.
    again: Option<Note>,
}

#[derive(Clone)]
struct Note {
    title: String,
    body: String,
    icon: Option<String>,
    call: bool,
}

#[derive(Default)]
struct State {
    serial: u32,
    asked: HashMap<u32, Key>,
    shown: HashMap<Key, Shown>,
    /// The connection ended: a new one is made for the next notification.
    gone: bool,
}

struct Bus {
    out: UnixStream,
    state: Arc<Mutex<State>>,
    markup: bool,
}

type Clicked = Arc<dyn Fn(Key) + Send + Sync>;

/// The window's notifications.
pub struct Notifier {
    bus: Option<Bus>,
    clicked: Clicked,
}

impl Notifier {
    pub fn new(clicked: impl Fn(Key) + Send + Sync + 'static) -> Notifier {
        Notifier { bus: None, clicked: Arc::new(clicked) }
    }

    /// Shows a message (`line`) of the chat `key`; false when the desktop has
    /// no notification service.
    pub fn message(&mut self, key: Key, title: &str, line: &str, icon: Option<String>) -> bool {
        self.show(key, title, line, icon, false)
    }

    pub fn call(&mut self, key: Key, who: &str, icon: Option<String>) -> bool {
        self.show(key, who, "is calling you", icon, true)
    }

    fn show(&mut self, key: Key, title: &str, line: &str, icon: Option<String>, call: bool) -> bool {
        if self.bus.as_ref().is_some_and(|b| lock(&b.state).gone) {
            self.bus = None;
        }
        if self.bus.is_none() {
            self.bus = Bus::open(self.clicked.clone());
        }
        let Some(bus) = &mut self.bus else { return false };
        let mut st = lock(&bus.state);
        let old = st.shown.entry(key.clone()).or_default();
        let fresh = old.lines.is_empty();
        if call && !fresh {
            return true; // still ringing
        }
        old.lines.push(short(line));
        if old.lines.len() > LINES {
            old.lines.remove(0);
        }
        let body = old.lines.join("\n");
        let body = if bus.markup { escaped(&body) } else { body };
        let note = Note { title: short(title), body, icon, call };
        if old.id == 0 && !fresh {
            // the first is on its way: its number is needed to change it
            old.again = Some(note);
            return true;
        }
        let id = old.id;
        send_note(&mut bus.out, &mut st, key, id, &note).is_ok()
    }

    /// The chat was read (or the call answered): its notification goes.
    pub fn close(&mut self, key: &Key) {
        let Some(bus) = &mut self.bus else { return };
        let mut st = lock(&bus.state);
        if let Some(s) = st.shown.remove(key)
            && s.id != 0
        {
            let _ = close_note(&mut bus.out, &mut st, s.id);
        }
    }
}

impl Drop for Notifier {
    /// Nobody is left to open the chat when one is clicked.
    fn drop(&mut self) {
        let Some(bus) = &mut self.bus else { return };
        let mut st = lock(&bus.state);
        let ids: Vec<u32> = st.shown.drain().map(|(_, s)| s.id).filter(|id| *id != 0).collect();
        for id in ids {
            let _ = close_note(&mut bus.out, &mut st, id);
        }
    }
}

fn lock(m: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn short(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= LETTERS { s } else { s.chars().take(LETTERS - 1).chain(['…']).collect() }
}

fn escaped(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

// -------------------------------------------------------------------- D-Bus

impl Bus {
    /// Joins the session bus and asks the service what it can do.
    fn open(clicked: Clicked) -> Option<Bus> {
        let mut out = connect()?;
        out.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        out.set_write_timeout(Some(Duration::from_secs(1))).ok()?;
        // SAFETY: getuid has no failure and no memory of ours
        let uid = unsafe { libc::getuid() }.to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        out.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes()).ok()?;
        let mut from = BufReader::new(out.try_clone().ok()?);
        let mut line = String::new();
        from.read_line(&mut line).ok()?;
        if !line.starts_with("OK ") {
            return None;
        }
        out.write_all(b"BEGIN\r\n").ok()?;
        let bus = "org.freedesktop.DBus";
        out.write_all(&call(1, bus, "/org/freedesktop/DBus", bus, "Hello", "", &[])).ok()?;
        let rule = Out::default().str(&format!("type='signal',sender='{SERVICE}',path='{PATH}'")).0;
        out.write_all(&call(2, bus, "/org/freedesktop/DBus", bus, "AddMatch", "s", &rule)).ok()?;
        out.write_all(&call(3, SERVICE, PATH, SERVICE, "GetCapabilities", "", &[])).ok()?;
        let able = loop {
            let m = read_message(&mut from)?;
            if m.reply_to == 3 {
                break m;
            }
        };
        if able.kind != METHOD_RETURN {
            return None; // no such service on this desktop
        }
        let markup = able.body.windows(11).any(|w| w == b"body-markup");
        out.set_read_timeout(None).ok()?;
        let state = Arc::new(Mutex::new(State { serial: 3, ..State::default() }));
        let (st, mut back) = (state.clone(), out.try_clone().ok()?);
        std::thread::spawn(move || {
            while let Some(m) = read_message(&mut from) {
                if let Some(key) = heard(&m, &mut lock(&st), &mut back) {
                    clicked(key);
                }
            }
            lock(&st).gone = true;
        });
        Some(Bus { out, state, markup })
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        // ends the reader
        let _ = self.out.shutdown(std::net::Shutdown::Read);
    }
}

fn connect() -> Option<UnixStream> {
    let list = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_else(|_| format!("unix:path={}/bus", std::env::var("XDG_RUNTIME_DIR").unwrap_or_default()));
    list.split(';').find_map(|a| {
        let mut parts = a.strip_prefix("unix:")?.split(',').filter_map(|p| p.split_once('='));
        let (how, at) = parts.find(|(k, _)| *k == "path" || *k == "abstract")?;
        if how == "path" {
            return UnixStream::connect(at).ok();
        }
        use std::os::linux::net::SocketAddrExt;
        UnixStream::connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(at).ok()?).ok()
    })
}

/// An answer or a signal of the service; the chat when it was clicked.
fn heard(m: &Message, st: &mut State, out: &mut UnixStream) -> Option<Key> {
    let first = m.body.get(..4).map(|b| m.number(b));
    if m.reply_to != 0 {
        let key = st.asked.remove(&m.reply_to)?;
        let id = first.filter(|_| m.kind == METHOD_RETURN);
        match (st.shown.get_mut(&key), id) {
            (Some(s), Some(id)) => {
                s.id = id;
                if let Some(n) = s.again.take() {
                    let _ = send_note(out, st, key, id, &n);
                }
            }
            // read before it was even shown
            (None, Some(id)) => {
                let _ = close_note(out, st, id);
            }
            (_, None) => {
                st.shown.remove(&key);
            }
        }
        return None;
    }
    let id = first?;
    let key = st.shown.iter().find(|(_, s)| s.id == id && id != 0)?.0.clone();
    match m.member.as_str() {
        "ActionInvoked" => Some(key),
        "NotificationClosed" => {
            st.shown.remove(&key);
            None
        }
        _ => None,
    }
}

fn send_note(out: &mut UnixStream, st: &mut State, key: Key, replaces: u32, n: &Note) -> std::io::Result<()> {
    st.serial += 1;
    st.asked.insert(st.serial, key);
    let icon = n.icon.as_deref().unwrap_or("");
    let head = Out::default().str("chat").u32(replaces).str(icon).str(&n.title).str(&n.body);
    // a click anywhere on it is the action "default"
    let body = head.list(4, |o| o.str("default").str("Open")).list(8, |o| {
        let o = o.pad(8).str("category").sig("s").str(if n.call { "call.incoming" } else { "im.received" });
        let o = if icon.is_empty() { o } else { o.pad(8).str("image-path").sig("s").str(icon) };
        // (2 = critical: shown over "do not disturb" and until it is over)
        if n.call { o.pad(8).str("urgency").sig("y").byte(2) } else { o }
    });
    // how long: until it is taken back, or as the desktop likes
    let body = body.u32(if n.call { 0 } else { u32::MAX }).0;
    out.write_all(&call(st.serial, SERVICE, PATH, SERVICE, "Notify", "susssasa{sv}i", &body))
}

fn close_note(out: &mut UnixStream, st: &mut State, id: u32) -> std::io::Result<()> {
    st.serial += 1;
    out.write_all(&call(st.serial, SERVICE, PATH, SERVICE, "CloseNotification", "u", &Out::default().u32(id).0))
}

const METHOD_RETURN: u8 = 2;

/// Values as D-Bus writes them, each at a multiple of its size.
#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn pad(mut self, to: usize) -> Out {
        self.0.resize(self.0.len().next_multiple_of(to), 0);
        self
    }

    fn byte(mut self, b: u8) -> Out {
        self.0.push(b);
        self
    }

    fn u32(self, n: u32) -> Out {
        let mut o = self.pad(4);
        o.0.extend(n.to_le_bytes());
        o
    }

    fn str(self, s: &str) -> Out {
        // (a zero byte would end the connection)
        let s = s.replace('\0', "");
        let mut o = self.u32(s.len() as u32);
        o.0.extend(s.as_bytes());
        o.byte(0)
    }

    fn sig(self, s: &str) -> Out {
        let mut o = self.byte(s.len() as u8);
        o.0.extend(s.as_bytes());
        o.byte(0)
    }

    /// An array: its size in bytes, without the padding before the first.
    fn list(self, align: usize, put: impl FnOnce(Out) -> Out) -> Out {
        let o = self.u32(0);
        let at = o.0.len() - 4;
        let o = o.pad(align);
        let start = o.0.len();
        let mut o = put(o);
        let size = (o.0.len() - start) as u32;
        o.0[at..at + 4].copy_from_slice(&size.to_le_bytes());
        o
    }
}

fn call(serial: u32, to: &str, path: &str, interface: &str, member: &str, sig: &str, body: &[u8]) -> Vec<u8> {
    let o = Out::default().byte(b'l').byte(1).byte(0).byte(1).u32(body.len() as u32).u32(serial);
    let mut o = o
        .list(8, |o| {
            let o = o.pad(8).byte(1).sig("o").str(path).pad(8).byte(2).sig("s").str(interface);
            let o = o.pad(8).byte(3).sig("s").str(member).pad(8).byte(6).sig("s").str(to);
            if sig.is_empty() { o } else { o.pad(8).byte(8).sig("g").sig(sig) }
        })
        .pad(8);
    o.0.extend(body);
    o.0
}

struct Message {
    kind: u8,
    little: bool,
    /// The call it answers; 0 = none.
    reply_to: u32,
    member: String,
    body: Vec<u8>,
}

impl Message {
    fn number(&self, b: &[u8]) -> u32 {
        number(self.little, b)
    }
}

fn number(little: bool, b: &[u8]) -> u32 {
    let b = b.get(..4).and_then(|b| b.try_into().ok()).unwrap_or([0; 4]);
    if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) }
}

fn read_message(from: &mut impl Read) -> Option<Message> {
    let mut head = [0u8; 16];
    from.read_exact(&mut head).ok()?;
    let little = head[0] == b'l';
    let (body, fields) = (number(little, &head[4..]) as usize, number(little, &head[12..]) as usize);
    // (the bus itself allows 128 MB; nothing for us is near this)
    if body > 1 << 20 || fields > 1 << 16 {
        return None;
    }
    let mut f = vec![0; fields.next_multiple_of(8)];
    from.read_exact(&mut f).ok()?;
    let mut m = Message { kind: head[1], little, reply_to: 0, member: String::new(), body: vec![0; body] };
    from.read_exact(&mut m.body).ok()?;
    // (the fields start at 16, a multiple of 8: places in `f` pad the same)
    let mut at = 0;
    while at < fields {
        at = at.next_multiple_of(8);
        // code, then a signature of one letter: 1, letter, 0
        let (Some(&code), Some(&kind)) = (f.get(at), f.get(at + 2)) else { break };
        at += 4;
        match kind {
            b'u' => {
                if code == 5 {
                    m.reply_to = number(little, f.get(at..)?);
                }
                at += 4;
            }
            b's' | b'o' => {
                let n = number(little, f.get(at..)?) as usize;
                if code == 3 {
                    m.member = String::from_utf8_lossy(f.get(at + 4..at + 4 + n)?).into();
                }
                at += 4 + n + 1;
            }
            b'g' => at += usize::from(*f.get(at)?) + 2,
            _ => break,
        }
    }
    Some(m)
}

// ------------------------------------------------------- the window in front

/// Brings the terminal this window runs in to the front. A terminal program
/// has no window of its own to raise, so the desktop is asked for the one of
/// the process it was started from: niri, for now.
pub fn raise() {
    let Some(path) = std::env::var_os("NIRI_SOCKET") else { return };
    let ask = |what: Value| -> Option<Value> {
        let mut s = UnixStream::connect(&path).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        s.write_all(format!("{what}\n").as_bytes()).ok()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).ok()?;
        serde_json::from_str(&line).ok()
    };
    let Some(all) = ask(json!("Windows")) else { return };
    let windows = all["Ok"]["Windows"].as_array().cloned().unwrap_or_default();
    let mut pid = std::process::id();
    while pid > 1 {
        let own: Vec<&Value> = windows.iter().filter(|w| w["pid"].as_u64() == Some(u64::from(pid))).collect();
        if !own.is_empty() {
            // (a terminal with several windows doesn't say which is ours)
            if let [w] = own[..] {
                ask(json!({ "Action": { "FocusWindow": { "id": w["id"] } } }));
            }
            return;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        pid = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)).and_then(|p| p.parse().ok()).unwrap_or(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_read_as_it_was_written() {
        let body = Out::default().u32(7).str("default").0;
        let m = read_message(&mut &call(9, "a.b", "/p", "i.f", "ActionInvoked", "us", &body)[..]).unwrap();
        assert_eq!((m.kind, m.reply_to, m.member.as_str(), m.number(&m.body)), (1, 0, "ActionInvoked", 7));
        assert_eq!(m.body, body);
        // one cut short is the end, not a crash
        let whole = call(9, "a.b", "/p", "i.f", "X", "us", &body);
        for n in 0..whole.len() {
            assert!(read_message(&mut &whole[..n]).is_none());
        }
    }

    #[test]
    fn arrays_say_their_size_without_the_padding() {
        let o = Out::default().list(8, |o| o.pad(8).str("a"));
        assert_eq!(o.0, [6, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'a', 0]);
        assert_eq!(Out::default().list(4, |o| o).0, [0; 4]);
    }

    #[test]
    fn texts_are_one_short_line_without_markup() {
        assert_eq!(short(" a\n b "), "a b");
        assert_eq!(short(&"ж".repeat(500)).chars().count(), LETTERS);
        assert_eq!(escaped("<b> & co"), "&lt;b&gt; &amp; co");
    }
}
