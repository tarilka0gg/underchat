//! Emoji as pictures, for the picker's big emoji: the colour emoji font
//! drawn by pango-view (fonts with colour bitmaps are beyond ab_glyph), once
//! per emoji, into the data folder: all of them in the background from the
//! start, the picker's page first when it is open.

use std::path::PathBuf;

/// Where the picture of `e` lives (whether made or not).
pub fn path(e: &str) -> PathBuf {
    let name: Vec<String> = e.chars().map(|c| format!("{:x}", u32::from(c))).collect();
    crate::accounts::data_dir().join("emoji").join(format!("{}.png", name.join("-")))
}

/// The picture of `e`, when it is made.
pub fn ready(e: &str) -> Option<PathBuf> {
    let p = path(e);
    p.exists().then_some(p)
}

/// Emoji waiting to be made (the next one first), what tells the window,
/// and whether the workers run.
struct Queue {
    todo: std::collections::VecDeque<String>,
    notify: Option<Box<dyn Fn() + Send>>,
    started: bool,
}

static QUEUE: std::sync::Mutex<Queue> = std::sync::Mutex::new(Queue { todo: std::collections::VecDeque::new(), notify: None, started: false });
static WAKE: std::sync::Condvar = std::sync::Condvar::new();
/// Workers: each runs pango-view (~20 ms an emoji).
const WORKERS: usize = 4;
/// The window hears at most this often while emoji keep coming.
const NOTIFY_MS: u64 = 80;

/// Make the pictures of `list` in the background; `first` puts them before
/// everything waiting (the picker's page). `notify` is called as they
/// appear (now and then, and when the queue runs dry).
pub fn make(list: Vec<String>, first: bool, notify: impl Fn() + Send + 'static) {
    let Ok(mut q) = QUEUE.lock() else { return };
    q.notify = Some(Box::new(notify));
    if first {
        for e in list.into_iter().rev() {
            q.todo.push_front(e);
        }
    } else {
        q.todo.extend(list);
    }
    if !q.started {
        q.started = true;
        let _ = std::fs::create_dir_all(crate::accounts::data_dir().join("emoji"));
        for _ in 0..WORKERS {
            std::thread::spawn(work);
        }
    }
    WAKE.notify_all();
}

fn work() {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    loop {
        let e = {
            let Ok(mut q) = QUEUE.lock() else { return };
            loop {
                if let Some(e) = q.todo.pop_front() {
                    break e;
                }
                q = match WAKE.wait(q) {
                    Ok(q) => q,
                    Err(_) => return,
                };
            }
        };
        let p = path(&e);
        if p.exists() {
            continue;
        }
        // to a temporary name of its own first: a half-written file is
        // never shown, and two workers never share one
        let tmp = p.with_extension(format!("{:?}.tmp.png", std::thread::current().id()).replace(['(', ')'], ""));
        let ok = std::process::Command::new("pango-view")
            // the emoji is UTF-8 whatever the person's locale
            .env("LC_ALL", "C.UTF-8")
            .args(["--no-display", "-q", "--font=Noto Color Emoji 100", "--background=transparent", "--margin=0", "--text"])
            .arg(&e)
            .arg("-o")
            .arg(&tmp)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            let _ = std::fs::rename(&tmp, &p);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
        let Ok(q) = QUEUE.lock() else { return };
        let now = now_ms();
        if q.todo.is_empty() || now.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= NOTIFY_MS {
            LAST.store(now, std::sync::atomic::Ordering::Relaxed);
            if let Some(n) = &q.notify {
                n();
            }
        }
    }
}
