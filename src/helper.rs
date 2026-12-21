//! Network helper processes (uc-telegram, uc-whatsapp, uc-discord).
//! JSON lines both ways, see docs/PROTOCOL.md.

use crate::model::Net;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Sender;

/// An event from a helper, tagged with the account it belongs to.
pub struct Event {
    pub account: String,
    /// `None` when the helper exited.
    pub body: Option<Value>,
}

pub struct Helper {
    child: Child,
    stdin: ChildStdin,
}

fn binary(net: Net) -> PathBuf {
    let name = match net {
        Net::Telegram => "uc-telegram",
        Net::WhatsApp => "uc-whatsapp",
        Net::Discord => "uc-discord",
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
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let account = account.to_string();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = events.send(Event { account: account.clone(), body: Some(v) });
                }
            }
            let _ = events.send(Event { account, body: None });
        });
        Ok(Helper { child, stdin })
    }

    pub fn send(&mut self, cmd: Value) {
        let mut line = cmd.to_string();
        line.push('\n');
        let _ = self.stdin.write_all(line.as_bytes());
        let _ = self.stdin.flush();
    }

    pub fn cmd(&mut self, name: &str) {
        self.send(json!({ "cmd": name }));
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
