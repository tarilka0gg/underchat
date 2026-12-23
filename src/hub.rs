//! The hub: one background process (`chat --hub`) that runs the network
//! helpers, so any number of chat windows can use the same accounts. TDLib
//! and the other sessions can only be open once; every window talks to the
//! hub over a unix socket instead of running its own helpers.
//!
//! Window → hub, JSON lines:
//! - `{"op":"start","account","net","dir","start":{…}}`: run the account's
//!   helper (sending it `start`), or if it runs already, send this window what
//!   it needs to catch up: the login state, the chat list, downloaded files.
//!   The end of that is `{"ev":"caught_up","up":<seconds the helper runs>}`.
//! - `{"op":"send","account","cmd":{…}}`: a command for the helper. With an
//!   `"id"` in it, the events that answer it (they carry it as `"for"`) go to
//!   this window alone.
//! - `{"op":"linger","seconds"}`: stay that long after this window (a script,
//!   that may be back soon) before leaving.
//! - `{"op":"looking","account","chat","focused"}`: what is open in this window
//!   ("" = nothing) and whether it has the keyboard, for notifications: only
//!   windows that say so get them.
//! - `{"op":"stop","account"}`: stop the helper (log out, account removed, relogin).
//!
//! Hub → window: `{"account","ev":{…}}` for every helper event, and
//! `{"account","exit":true}` when a helper stops; with `"again":<seconds>`
//! when it is started again after that (it crashed).
//!
//! A message or call the user should hear of goes once more, as `notify`, to
//! one window: the one used last. It shows the notification.
//!
//! The hub leaves a few seconds after its last window, taking the helpers along.

use crate::helper::{Event, Helper, json_lines};
use crate::model::Net;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long the hub waits for a window after the last one left.
const LINGER: Duration = Duration::from_secs(5);
/// A crashed helper is started again after these waits, one after another
/// while it keeps crashing; then it stays down until the user logs in again.
const AGAIN: [u64; 5] = [1, 5, 20, 60, 300];
/// One that ran this long was fine: the waits start over.
const FINE: Duration = Duration::from_secs(120);
/// A window that doesn't read (stopped, stuck) may be this many bytes
/// behind; then it is let go, and starts over when it comes back.
const BEHIND: usize = 64 << 20;

pub fn socket_path() -> PathBuf {
    crate::accounts::data_dir().join("hub.sock")
}

fn net_from(s: &str) -> Option<Net> {
    [Net::Telegram, Net::WhatsApp, Net::Discord].into_iter().find(|n| crate::accounts::net_key(*n) == s)
}

// ---------------------------------------------------------------- window side

/// A window's line to the hub.
#[derive(Clone)]
pub struct Hub {
    out: Arc<Mutex<UnixStream>>,
}

impl Hub {
    /// Connect, starting the hub first when none runs. Events arrive on
    /// `events`; one with an empty account and no body means the hub is gone.
    pub fn connect(events: Sender<Event>) -> Result<Hub, String> {
        let path = socket_path();
        let mut found = UnixStream::connect(&path).ok();
        // a hub from before the last install runs the old helpers: replace it
        if let Some(pid) = found.as_ref().and_then(peer_pid)
            && outdated(pid)
        {
            found = None;
            retire(pid);
        }
        let stream = match found {
            Some(s) => s,
            None => {
                start_hub()?;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match UnixStream::connect(&path) {
                        Ok(s) => break s,
                        Err(e) if Instant::now() > deadline => return Err(format!("can't reach the chat hub at {}: {e}", path.display())),
                        Err(_) => std::thread::sleep(Duration::from_millis(30)),
                    }
                }
            }
        };
        let reader = stream.try_clone().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            json_lines(reader, |mut v| {
                let account = v["account"].as_str().unwrap_or("").to_string();
                let body = if v["exit"].as_bool() == Some(true) {
                    v["again"].as_u64().map(|s| json!({ "ev": "restarting", "seconds": s }))
                } else {
                    let mut ev = v["ev"].take();
                    crate::text::clean(&mut ev);
                    Some(ev)
                };
                let ok = events.send(Event { account, body }).is_ok();
                crate::wake::wake();
                ok
            });
            let _ = events.send(Event { account: String::new(), body: None });
            crate::wake::wake();
        });
        Ok(Hub { out: Arc::new(Mutex::new(stream)) })
    }

    /// A line to nobody, and its other end: for tests.
    #[cfg(test)]
    pub fn stand_in() -> (Hub, UnixStream) {
        let (a, b) = UnixStream::pair().expect("a socket pair");
        (Hub { out: Arc::new(Mutex::new(a)) }, b)
    }

    fn write(&self, v: Value) {
        let mut line = v.to_string();
        line.push('\n');
        if let Ok(mut s) = self.out.lock() {
            let _ = s.write_all(line.as_bytes());
        }
    }

    pub fn start(&self, account: &str, net: Net, dir: &std::path::Path, start: Value) {
        self.write(json!({ "op": "start", "account": account, "net": crate::accounts::net_key(net), "dir": dir, "start": start }));
    }

    /// Ask the hub to stay up for a while after this window left.
    pub fn linger(&self, seconds: u64) {
        self.write(json!({ "op": "linger", "seconds": seconds }));
    }

    /// What the user has open here, and whether this window has the keyboard.
    pub fn looking(&self, account: &str, chat: &str, focused: bool) {
        self.write(json!({ "op": "looking", "account": account, "chat": chat, "focused": focused }));
    }

    pub fn stop(&self, account: &str) {
        self.write(json!({ "op": "stop", "account": account }));
    }

    /// A handle that sends commands to one account's helper.
    pub fn helper(&self, account: &str) -> Remote {
        Remote { hub: self.clone(), account: account.to_string() }
    }
}

/// One account's helper, run by the hub.
pub struct Remote {
    hub: Hub,
    account: String,
}

impl Remote {
    pub fn send(&mut self, cmd: Value) {
        self.hub.write(json!({ "op": "send", "account": self.account, "cmd": cmd }));
    }

    pub fn cmd(&mut self, name: &str) {
        self.send(json!({ "cmd": name }));
    }
}

/// Run `chat --hub` in the background, out of the window's process group so
/// closing the terminal doesn't take it along.
fn start_hub() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // this window's program was replaced by an install: start the new one
    let exe = match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(p) => PathBuf::from(p),
        None => exe,
    };
    let dir = crate::accounts::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let log = std::fs::File::create(dir.join("hub.log")).map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg("--hub")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("can't start the chat hub: {e}"))
}

/// The process on the other end of a unix socket.
fn peer_pid(s: &UnixStream) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED fills a ucred of the size given
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (r == 0 && cred.pid > 0).then_some(cred.pid)
}

/// The hub's program was replaced since it started (an install).
fn outdated(pid: i32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

/// Running, not a zombie (an exited hub stays one until its window reaps it).
fn alive(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    // the state follows the ")" that ends the command name
    stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()).is_some_and(|st| st != "Z" && st != "X")
}

/// Stop an old hub and wait until it and its helpers are gone: a new helper
/// can't open a session the old one still holds.
fn retire(pid: i32) {
    let kids: Vec<i32> =
        std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default().split_whitespace().filter_map(|p| p.parse().ok()).collect();
    // SAFETY: plain SIGTERM to a process of ours
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && (alive(pid) || kids.iter().any(|&k| alive(k))) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ------------------------------------------------------------------- hub side

/// The pipe SIGTERM is told through (a handler may only write).
static TERM_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_term(_: libc::c_int) {
    let fd = TERM_PIPE.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: write is allowed in a signal handler; one byte of a static
    unsafe { libc::write(fd, b"t".as_ptr().cast(), 1) };
}

/// SIGTERM comes to `tx` as `Msg::Term`.
fn catch_term(tx: Sender<Msg>) -> std::io::Result<()> {
    let (mut reader, writer) = std::io::pipe()?;
    TERM_PIPE.store(std::os::fd::IntoRawFd::into_raw_fd(writer), std::sync::atomic::Ordering::Relaxed);
    // SAFETY: a handler that only writes to the pipe just stored
    unsafe { libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t) };
    std::thread::spawn(move || {
        let mut b = [0u8];
        while reader.read_exact(&mut b).is_ok() {
            let _ = tx.send(Msg::Term);
        }
    });
    Ok(())
}

enum Msg {
    Join(usize, UnixStream),
    Line(usize, Value),
    Left(usize),
    Helper(Event),
    Term,
}

/// A window as the hub sees it: lines for it go through a thread of its own,
/// so one that doesn't read holds up neither the hub nor the other windows.
struct Window {
    lines: Sender<Arc<Vec<u8>>>,
    behind: Arc<AtomicUsize>,
    stream: UnixStream,
}

impl Window {
    fn new(stream: UnixStream) -> Option<Window> {
        let (lines, todo) = channel::<Arc<Vec<u8>>>();
        let behind = Arc::new(AtomicUsize::new(0));
        let (mut to, left) = (stream.try_clone().ok()?, behind.clone());
        std::thread::spawn(move || {
            for line in todo {
                if to.write_all(&line).is_err() {
                    let _ = to.shutdown(std::net::Shutdown::Both);
                    return;
                }
                left.fetch_sub(line.len(), Ordering::Relaxed);
            }
        });
        Some(Window { lines, behind, stream })
    }

    fn send(&self, line: &Arc<Vec<u8>>) {
        if self.behind.fetch_add(line.len(), Ordering::Relaxed) > BEHIND {
            // its reader ends with this, and `Left` follows
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
            return;
        }
        let _ = self.lines.send(line.clone());
    }
}

/// What a window said it shows (`looking`).
struct Looking {
    account: String,
    chat: String,
    focused: bool,
    /// Higher = had the keyboard later.
    turn: u64,
}

/// Messages that came while the computer slept or was offline are not news
/// any more after this long (seconds): the phone told of them.
const NEWS: u64 = 300;

/// The window that shows a notification for this event: the one used last,
/// none when the event isn't for one or the user is looking at it already.
fn told(ev: &Value, account: &str, looking: &HashMap<usize, Looking>, now: u64) -> Option<usize> {
    match ev["ev"].as_str()? {
        "message" => {
            let old = ev["time"].as_u64().unwrap_or(0) + NEWS < now;
            let seen = |l: &Looking| l.focused && l.account == account && Some(l.chat.as_str()) == ev["chat"].as_str();
            if !ev["notify"].is_string() || old || looking.values().any(seen) {
                return None;
            }
        }
        // (a window with the keyboard shows the call itself)
        "call" if ev["state"] == "ringing" && ev["incoming"] == true && !looking.values().any(|l| l.focused) => {}
        _ => return None,
    }
    looking.iter().max_by_key(|(_, l)| (l.focused, l.turn)).map(|(n, _)| *n)
}

/// A command's `id` goes to the helper with the window's number before it, so
/// that ids of two windows never mix.
fn tag_command(cmd: &mut Value, window: usize) {
    if let Some(id) = cmd["id"].as_str() {
        cmd["id"] = json!(format!("{window}:{id}"));
    }
}

/// An event that answers one window's command: that window, and `for` as the
/// window gave it.
fn answers(ev: &mut Value) -> Option<usize> {
    let (window, id) = ev["for"].as_str()?.split_once(':')?;
    let (window, id) = (window.parse().ok()?, id.to_string());
    ev["for"] = json!(id);
    Some(window)
}

fn line_of(v: &Value) -> Arc<Vec<u8>> {
    let mut line = v.to_string();
    line.push('\n');
    Arc::new(line.into_bytes())
}

/// What a window that connects later needs: the newest login state, every
/// chat (newest version), downloaded files.
#[derive(Default)]
struct Cache {
    auth: Option<Value>,
    chats: Vec<Value>,
    chat_at: HashMap<String, usize>,
    files: HashMap<String, Value>,
    /// Photos found later for people (`avatar` events), by sender.
    avatars: HashMap<String, Value>,
    /// Who is online / when last seen (`presence` events), newest by user:
    /// sent once at the start and then only when it changes.
    presence: HashMap<String, Value>,
    /// The call going on or ringing (newest `call` event), for windows
    /// opened during it; dropped when it ends.
    call: Option<Value>,
    /// Who is in each chat's call / voice channel now (`voice_here`), by chat.
    voice_here: HashMap<String, Value>,
}

impl Cache {
    fn keep(&mut self, ev: &Value) {
        match ev["ev"].as_str() {
            Some("auth") => {
                if ev["state"] == "logged_out" {
                    *self = Cache::default();
                }
                self.auth = Some(ev.clone());
            }
            Some("chat") => {
                let Some(id) = ev["id"].as_str() else { return };
                match self.chat_at.get(id) {
                    Some(&i) => {
                        // chat events may leave fields out: merge
                        if let (Some(old), Some(new)) = (self.chats[i].as_object_mut(), ev.as_object()) {
                            for (k, v) in new {
                                old.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    None => {
                        self.chat_at.insert(id.to_string(), self.chats.len());
                        self.chats.push(ev.clone());
                    }
                }
            }
            Some("message") => {
                // the list's preview line follows the newest message
                let Some(&i) = ev["chat"].as_str().and_then(|c| self.chat_at.get(c)) else { return };
                let old = self.chats[i]["last"]["time"].as_i64().unwrap_or(0);
                if ev["time"].as_i64().unwrap_or(0) >= old {
                    let mut last = ev.clone();
                    if let Some(o) = last.as_object_mut() {
                        o.remove("ev");
                        o.remove("chat");
                    }
                    self.chats[i]["last"] = last;
                }
            }
            Some("avatar") => {
                if let Some(who) = ev["sender"].as_str() {
                    self.avatars.insert(who.to_string(), ev.clone());
                }
            }
            Some("file") => {
                if let Some(f) = ev["file"].as_str() {
                    self.files.insert(f.to_string(), ev.clone());
                }
            }
            Some("presence") => {
                if let Some(u) = ev["user"].as_str() {
                    self.presence.insert(u.to_string(), ev.clone());
                }
            }
            Some("call") => {
                let over = matches!(ev["state"].as_str(), Some("ended" | "failed"));
                self.call = if over { None } else { Some(ev.clone()) };
            }
            Some("voice_here") => {
                if let Some(c) = ev["chat"].as_str() {
                    let empty = ev["people"].as_array().is_none_or(|p| p.is_empty()) && ev["call"] != true;
                    if empty {
                        self.voice_here.remove(c);
                    } else {
                        self.voice_here.insert(c.to_string(), ev.clone());
                    }
                }
            }
            _ => {}
        }
    }

    fn replay(&self) -> Vec<&Value> {
        self.auth
            .iter()
            .chain(self.chats.iter())
            .chain(self.avatars.values())
            .chain(self.files.values())
            .chain(self.presence.values())
            .chain(self.voice_here.values())
            .chain(self.call.iter())
            .collect()
    }
}

struct Running {
    /// None while it waits to be started again.
    helper: Option<Helper>,
    cache: Cache,
    /// Which run of the account's helper this is: events of an earlier one
    /// (stopped for a relogin) are dropped.
    run: u64,
    /// How it was started, to do it again.
    net: Net,
    dir: PathBuf,
    start: Value,
    since: Instant,
    /// Crashes in a row, and when to start it again after the last.
    crashes: usize,
    again: Option<Instant>,
}

impl Running {
    /// The helper is gone: when to start it again (seconds), None when it
    /// isn't to be (logged out, or it crashed too many times).
    fn crashed(&mut self) -> Option<u64> {
        if self.cache.auth.as_ref().is_some_and(|a| a["state"] == "logged_out") {
            return None;
        }
        if self.since.elapsed() > FINE {
            self.crashes = 0;
        }
        let wait = *AGAIN.get(self.crashes)?;
        self.crashes += 1;
        self.helper = None;
        // file ids and the rest are the old helper's: the new one says all anew
        self.cache = Cache::default();
        self.again = Some(Instant::now() + Duration::from_secs(wait));
        Some(wait)
    }
}

/// Helper events carry `account` + this + the run number.
const RUN_SEP: char = '\u{1}';

/// `chat --hub`: serve windows until none is left for a while.
pub fn serve() -> std::io::Result<()> {
    // only one hub: the lock decides, and the winner may remove an old socket
    let _lock = match crate::one_instance("hub.lock") {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };
    // SAFETY: setting a signal to ignored; the terminal's hangup is not ours
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = channel();
    // a newer window retires this hub: close the helpers cleanly
    catch_term(tx.clone())?;
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let Ok(stream) = stream else { continue };
                let Ok(reader) = stream.try_clone() else { continue };
                if tx.send(Msg::Join(n, stream)).is_err() {
                    return;
                }
                let tx = tx.clone();
                std::thread::spawn(move || {
                    json_lines(reader, |v| tx.send(Msg::Line(n, v)).is_ok());
                    let _ = tx.send(Msg::Left(n));
                });
            }
        });
    }
    let (htx, hrx) = channel::<Event>();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for ev in hrx {
                if tx.send(Msg::Helper(ev)).is_err() {
                    return;
                }
            }
        });
    }
    let mut windows: HashMap<usize, Window> = HashMap::new();
    let mut running: HashMap<String, Running> = HashMap::new();
    let mut alone_since = Some(Instant::now());
    let mut runs = 0u64;
    let mut looking: HashMap<usize, Looking> = HashMap::new();
    let mut turns = 0u64;
    let mut retired = false;
    let mut linger = LINGER;
    let spawn = |account: &str, run: u64, net: Net, dir: &std::path::Path, start: &Value| {
        let mut h = Helper::spawn(net, &format!("{account}{RUN_SEP}{run}"), dir, htx.clone())?;
        h.send(start.clone());
        std::io::Result::Ok(h)
    };
    loop {
        let now = Instant::now();
        if alone_since.is_some_and(|t| now > t + linger) {
            break;
        }
        for (account, r) in running.iter_mut().filter(|(_, r)| r.again.is_some_and(|t| t <= now)) {
            runs += 1;
            r.again = None;
            r.run = runs;
            r.since = now;
            match spawn(account, runs, r.net, &r.dir, &r.start) {
                Ok(h) => r.helper = Some(h),
                Err(_) => {
                    let _ = tx.send(Msg::Helper(Event { account: format!("{account}{RUN_SEP}{runs}"), body: None }));
                }
            }
        }
        // sleep until something comes, or something is due
        let due = running.values().filter_map(|r| r.again).chain(alone_since.map(|t| t + linger + Duration::from_millis(1))).min();
        let msg = match due {
            Some(t) => match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            },
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            },
        };
        match msg {
            Msg::Term => {
                retired = true;
                break;
            }
            Msg::Join(n, s) => {
                if let Some(w) = Window::new(s) {
                    windows.insert(n, w);
                    alone_since = None;
                    linger = LINGER;
                }
            }
            Msg::Left(n) => {
                windows.remove(&n);
                looking.remove(&n);
                if windows.is_empty() {
                    alone_since = Some(Instant::now());
                }
            }
            Msg::Line(n, v) => {
                let account = v["account"].as_str().unwrap_or("").to_string();
                match v["op"].as_str() {
                    Some("start") => {
                        if let Some(r) = running.get(&account) {
                            if let Some(w) = windows.get(&n) {
                                for ev in r.cache.replay() {
                                    w.send(&line_of(&json!({ "account": account, "ev": ev })));
                                }
                                let up = if r.helper.is_some() { r.since.elapsed().as_secs() } else { 0 };
                                w.send(&line_of(&json!({ "account": account, "ev": { "ev": "caught_up", "up": up } })));
                            }
                            continue;
                        }
                        let (Some(net), Some(dir)) = (v["net"].as_str().and_then(net_from), v["dir"].as_str().map(PathBuf::from)) else { continue };
                        runs += 1;
                        let start = v["start"].clone();
                        match spawn(&account, runs, net, &dir, &start) {
                            Ok(h) => {
                                let r = Running { helper: Some(h), cache: Cache::default(), run: runs, net, dir, start, since: now, crashes: 0, again: None };
                                running.insert(account, r);
                            }
                            Err(e) => {
                                let ev = json!({ "ev": "error", "text": format!("can't start the {} helper: {e}", net.name()) });
                                if let Some(w) = windows.get(&n) {
                                    w.send(&line_of(&json!({ "account": account, "ev": ev })));
                                    w.send(&line_of(&json!({ "account": account, "exit": true })));
                                }
                            }
                        }
                    }
                    Some("send") => {
                        if let Some(h) = running.get_mut(&account).and_then(|r| r.helper.as_mut()) {
                            let mut cmd = v["cmd"].clone();
                            tag_command(&mut cmd, n);
                            h.send(cmd);
                        }
                    }
                    Some("linger") => linger = Duration::from_secs(v["seconds"].as_u64().unwrap_or(0).clamp(LINGER.as_secs(), 600)),
                    Some("looking") => {
                        let focused = v["focused"] == true;
                        turns += 1;
                        let turn = if focused { turns } else { looking.get(&n).map_or(0, |l| l.turn) };
                        looking.insert(n, Looking { account, chat: v["chat"].as_str().unwrap_or("").into(), focused, turn });
                    }
                    Some("stop") => {
                        // dropping the helper closes it
                        running.remove(&account);
                    }
                    _ => {}
                }
            }
            Msg::Helper(mut ev) => {
                let (account, run) = ev.account.split_once(RUN_SEP).unwrap_or((&ev.account, ""));
                let account = account.to_string();
                let Some(r) = running.get_mut(&account).filter(|r| r.run.to_string() == run) else { continue };
                if let Some(n) = ev.body.as_mut().and_then(answers) {
                    if let Some(w) = windows.get(&n) {
                        w.send(&line_of(&json!({ "account": account, "ev": ev.body })));
                    }
                    continue;
                }
                let line = match &ev.body {
                    Some(body) => {
                        r.cache.keep(body);
                        json!({ "account": account, "ev": body })
                    }
                    None => {
                        // in hub.log: the only trace a killed helper leaves
                        let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                        let how = r.helper.as_mut().map_or_else(String::new, |h| h.ending());
                        eprintln!("{at} {account}: the helper stopped after {} s: {how}", r.since.elapsed().as_secs());
                        match r.crashed() {
                            Some(wait) => json!({ "account": account, "exit": true, "again": wait }),
                            None => {
                                running.remove(&account);
                                json!({ "account": account, "exit": true })
                            }
                        }
                    }
                };
                let line = line_of(&line);
                windows.values().for_each(|w| w.send(&line));
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                if let Some(body) = &ev.body
                    && let Some(w) = told(body, &account, &looking, now).and_then(|n| windows.get(&n))
                {
                    w.send(&line_of(&json!({ "account": account, "ev": { "ev": "notify", "of": body } })));
                }
            }
        }
    }
    // a newer hub may own the socket path already
    if !retired {
        let _ = std::fs::remove_file(&path);
    }
    // the helpers close as `running` drops
    drop(running);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keeps_what_a_new_window_needs() {
        let mut c = Cache::default();
        c.keep(&json!({"ev":"auth","state":"ready","name":"Me"}));
        c.keep(&json!({"ev":"chat","id":"1","title":"A","order":5,"last":{"id":"m1","time":10,"text":"old"}}));
        c.keep(&json!({"ev":"chat","id":"1","unread":2}));
        c.keep(&json!({"ev":"message","chat":"1","id":"m2","time":20,"text":"new"}));
        c.keep(&json!({"ev":"file","file":"f","path":"/p"}));
        c.keep(&json!({"ev":"log","text":"x"}));
        let r = c.replay();
        assert_eq!(r.len(), 3);
        assert_eq!(r[1]["title"], "A");
        assert_eq!(r[1]["unread"], 2);
        assert_eq!(r[1]["last"]["text"], "new");
        assert!(r[1]["last"].get("chat").is_none());
    }

    #[test]
    fn one_window_tells_of_a_message() {
        let see = |account: &str, chat: &str, focused, turn| Looking { account: account.into(), chat: chat.into(), focused, turn };
        let m = json!({"ev":"message","chat":"5","time":1000,"notify":"text"});
        // no window (only agents): nobody
        assert_eq!(told(&m, "a", &HashMap::new(), 1000), None);
        let mut l = HashMap::from([(1, see("a", "4", false, 7)), (2, see("a", "5", false, 3))]);
        assert_eq!(told(&m, "a", &l, 1000), Some(1));
        assert_eq!(told(&m, "a", &l, 1000 + NEWS + 1), None);
        assert_eq!(told(&json!({"ev":"message","chat":"5","time":1000}), "a", &l, 1000), None);
        // open in the window with the keyboard: seen; the same number in another account isn't
        l.insert(2, see("a", "5", true, 8));
        assert_eq!(told(&m, "a", &l, 1000), None);
        assert_eq!(told(&m, "b", &l, 1000), Some(2));
        let ring = json!({"ev":"call","state":"ringing","incoming":true});
        assert_eq!(told(&ring, "a", &l, 1000), None);
        l.insert(2, see("a", "5", false, 8));
        assert_eq!(told(&ring, "a", &l, 1000), Some(2));
        assert_eq!(told(&json!({"ev":"call","state":"active","incoming":true}), "a", &l, 1000), None);
    }

    #[test]
    fn answers_find_their_window() {
        let mut cmd = json!({"cmd":"history","chat":"5","id":"h:1"});
        tag_command(&mut cmd, 12);
        let mut ev = json!({"ev":"history_done","for":cmd["id"]});
        assert_eq!(answers(&mut ev), Some(12));
        assert_eq!(ev["for"], "h:1");
        // a window's own commands have no id, and other events no asker
        let mut plain = json!({"cmd":"history","chat":"5"});
        tag_command(&mut plain, 12);
        assert_eq!(plain, json!({"cmd":"history","chat":"5"}));
        assert_eq!(answers(&mut json!({"ev":"message","for":"x"})), None);
    }

    /// Online state is sent once at the start, then only changes: a window
    /// that connects later gets the newest per person.
    #[test]
    fn cache_keeps_a_live_call_and_who_is_in_voice() {
        let mut c = Cache::default();
        c.keep(&json!({"ev":"call","call":"5","state":"ringing"}));
        c.keep(&json!({"ev":"voice_here","chat":"9","call":true,"people":[{"id":"1"}]}));
        assert_eq!(c.replay().iter().filter(|e| e["ev"] == "call" || e["ev"] == "voice_here").count(), 2);
        c.keep(&json!({"ev":"call","call":"5","state":"ended"}));
        c.keep(&json!({"ev":"voice_here","chat":"9","call":false,"people":[]}));
        assert!(c.replay().iter().all(|e| e["ev"] != "call" && e["ev"] != "voice_here"));
    }

    #[test]
    fn cache_keeps_the_newest_presence() {
        let mut c = Cache::default();
        c.keep(&json!({"ev":"presence","user":"7","state":"online","was":"0"}));
        c.keep(&json!({"ev":"presence","user":"8","state":"recently","was":"0"}));
        c.keep(&json!({"ev":"presence","user":"7","state":"offline","was":"1766200000"}));
        let r: Vec<_> = c.replay().into_iter().filter(|e| e["ev"] == "presence").collect();
        assert_eq!(r.len(), 2);
        assert!(r.iter().any(|e| e["user"] == "7" && e["state"] == "offline"));
    }
}
