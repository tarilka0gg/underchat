//! Saved accounts and where their data lives.
//! ~/.config/underchat/accounts.json lists them; each has a private data dir
//! ~/.local/share/underchat/<net>/<id>/ that its helper owns.

use crate::model::Net;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    NeedLogin,
    Ready,
    Down(String),
}

pub struct Account {
    pub id: String,
    pub net: Net,
    pub name: String,
    pub user: String,
    pub state: State,
    /// Saved in accounts.json (set once a login has finished).
    pub saved: bool,
    /// What its helper said last, for the accounts page.
    pub news: String,
}

#[cfg(not(test))]
fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

#[cfg(not(test))]
fn base_dir(var: &str, in_home: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| home().join(in_home), PathBuf::from)
}

/// The tests change settings and accounts: never the real ones.
#[cfg(test)]
fn base_dir(_: &str, in_home: &str) -> PathBuf {
    std::env::temp_dir().join(format!("underchat-tests-{}", std::process::id())).join(in_home)
}

pub fn config_dir() -> PathBuf {
    base_dir("XDG_CONFIG_HOME", ".config").join("underchat")
}

pub fn data_dir() -> PathBuf {
    base_dir("XDG_DATA_HOME", ".local/share").join("underchat")
}

pub fn net_key(n: Net) -> &'static str {
    match n {
        Net::Telegram => "telegram",
        Net::WhatsApp => "whatsapp",
        Net::Discord => "discord",
        Net::Reddit => "reddit",
        Net::Viber => "viber",
    }
}

pub fn net_from(s: &str) -> Option<Net> {
    Net::ALL.into_iter().find(|&n| net_key(n) == s)
}

impl Account {
    pub fn dir(&self) -> PathBuf {
        data_dir().join(net_key(self.net)).join(&self.id)
    }
}

pub fn load() -> Vec<Account> {
    let Ok(text) = std::fs::read_to_string(config_dir().join("accounts.json")) else { return Vec::new() };
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    list.iter()
        .filter_map(|a| {
            Some(Account {
                id: a["id"].as_str()?.to_string(),
                net: net_from(a["net"].as_str()?)?,
                name: a["name"].as_str().unwrap_or("").to_string(),
                user: a["user"].as_str().unwrap_or("").to_string(),
                state: State::Starting,
                saved: true,
                news: String::new(),
            })
        })
        .collect()
}

pub fn save(accounts: &[Account]) -> std::io::Result<()> {
    let list: Vec<Value> = accounts.iter().filter(|a| a.saved).map(|a| json!({ "id": a.id, "net": net_key(a.net), "name": a.name, "user": a.user })).collect();
    write_private(&config_dir().join("accounts.json"), &serde_json::to_string_pretty(&list).unwrap_or_default())
}

/// Optional override of the Telegram helper's built-in app id:
/// env UC_TG_API_ID / UC_TG_API_HASH, else ~/.config/underchat/telegram.json.
pub fn telegram_app() -> Option<(i64, String)> {
    if let (Ok(id), Ok(hash)) = (std::env::var("UC_TG_API_ID"), std::env::var("UC_TG_API_HASH")) {
        return Some((id.trim().parse().ok()?, hash));
    }
    let text = std::fs::read_to_string(config_dir().join("telegram.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some((v["api_id"].as_i64()?, v["api_hash"].as_str()?.to_string()))
}

/// A helper's first command. The Telegram helper finds its app id itself;
/// telegram.json overrides it.
pub fn start_command(net: Net) -> Value {
    match (net, telegram_app()) {
        (Net::Telegram, Some((api_id, api_hash))) => json!({ "cmd": "start", "api_id": api_id, "api_hash": api_hash }),
        _ => json!({ "cmd": "start" }),
    }
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    std::io::Write::write_all(&mut f, text.as_bytes())?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tests_stay_out_of_the_real_folders() {
        for dir in [config_dir(), data_dir()] {
            assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        }
    }
}
