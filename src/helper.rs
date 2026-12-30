//! Network helper processes (uc-telegram, uc-whatsapp, uc-discord).
//! JSON lines both ways, see docs/PROTOCOL.md.

use crate::model::Net;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Sender, channel};

/// An event from a helper, tagged with the account it belongs to.
pub struct Event {
    pub account: String,
    /// `None` when the helper exited.
    pub body: Option<Value>,
}

pub struct Helper {
    child: Child,
    /// Lines for its stdin, written by a thread: a helper that is busy (or
    /// stuck) and doesn't read doesn't hold up the others.
    lines: Sender<Vec<u8>>,
}

/// Every JSON line of `from`, until it ends or `each` says stop. A line that
/// isn't JSON is skipped, and bytes that aren't UTF-8 (a text cut in the
/// middle of a letter) become `U+FFFD`: neither ends the reading.
pub fn json_lines(from: impl Read, mut each: impl FnMut(Value) -> bool) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    loop {
        line.clear();
        match from.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if let Ok(v) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line))
            && !each(v)
        {
            return;
        }
        // one huge line (a long member list) isn't kept room for
        line.shrink_to(64 * 1024);
    }
}

fn binary(net: Net) -> PathBuf {
    let name = match net {
        Net::Telegram => "uc-telegram",
        Net::WhatsApp => "uc-whatsapp",
        Net::Discord => "uc-discord",
        Net::Reddit => "uc-reddit",
        Net::Viber => "uc-viber",
    };
    // next to `chat`, one level up (target/debug/chat with target/uc-*), then PATH
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(2) {
            let p = dir.join(name);
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from(name)
}

impl Helper {
    pub fn spawn(net: Net, account: &str, dir: &Path, events: Sender<Event>) -> std::io::Result<Helper> {
        std::fs::create_dir_all(dir)?;
        let log = File::create(dir.join("helper.log"))?;
        let mut child = Command::new(binary(net)).arg(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(log).spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let account = account.to_string();
        std::thread::spawn(move || {
            json_lines(stdout, |v| events.send(Event { account: account.clone(), body: Some(v) }).is_ok());
            let _ = events.send(Event { account, body: None });
        });
        let (lines, todo) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for line in todo {
                if stdin.write_all(&line).is_err() {
                    return;
                }
            }
        });
        Ok(Helper { child, lines })
    }

    pub fn send(&mut self, cmd: Value) {
        let mut line = cmd.to_string();
        line.push('\n');
        let _ = self.lines.send(line.into_bytes());
    }

    pub fn cmd(&mut self, name: &str) {
        self.send(json!({ "cmd": name }));
    }
}

impl Helper {
    /// How a helper that closed its output ended (status or signal).
    pub fn ending(&mut self) -> String {
        for _ in 0..20 {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.to_string(),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(5)),
                Err(e) => return e.to_string(),
            }
        }
        "it closed its output but still runs".into()
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.cmd("quit");
        // give it a moment to close its session cleanly, then make sure it is gone
        for _ in 0..30 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_lines_dont_end_the_reading() {
        let mut got = Vec::new();
        let input = b"{\"a\":1}\nnot json\n{\"t\":\"\xd0\"}\n\n{\"a\":2}\n{\"a\":".as_slice();
        json_lines(input, |v| {
            got.push(v);
            true
        });
        assert_eq!(got, vec![json!({"a":1}), json!({"t":"\u{fffd}"}), json!({"a":2})]);
    }
}
