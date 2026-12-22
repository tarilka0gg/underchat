//! What scripts and agents may see and do: `~/.config/underchat/agents`.
//! It guards `chat --cli` and `chat --mcp`, not the window. It is a fence for
//! a helpful agent, not a wall: a program running as the user can read the
//! user's files.

use super::{Fail, Res, failed};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Perm {
    Read,
    Send,
    Admin,
    Files,
}

impl Perm {
    const ALL: [Perm; 4] = [Perm::Read, Perm::Send, Perm::Admin, Perm::Files];

    pub fn name(self) -> &'static str {
        match self {
            Perm::Read => "read",
            Perm::Send => "send",
            Perm::Admin => "admin",
            Perm::Files => "files",
        }
    }
}

#[derive(Debug)]
pub struct Policy {
    allow: HashSet<Perm>,
    /// None = all.
    accounts: Option<Vec<String>>,
    chats: Option<Vec<String>>,
    hide_chats: Vec<String>,
    codes: bool,
    phones: bool,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy { allow: [Perm::Read, Perm::Send, Perm::Admin].into(), accounts: None, chats: None, hide_chats: Vec::new(), codes: true, phones: true }
    }
}

/// Telegram's own chat, where login codes come.
const SERVICE: &str = "777000";

impl Policy {
    pub fn load() -> Res<Policy> {
        let path = crate::accounts::config_dir().join("agents");
        match std::fs::read_to_string(&path) {
            // one that can't be understood allows nothing
            Ok(text) => Policy::parse(&text).map_err(|e| Fail::Failed(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Policy::default()),
            Err(e) => failed(format!("can't read {}: {e}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Policy, String> {
        let mut p = Policy::default();
        for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (k, v) = l.split_once('=').ok_or(format!("no = in: {l}"))?;
            let list: Vec<String> = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            let some = |list: Vec<String>| if list == ["all"] { None } else { Some(list) };
            match k.trim() {
                "allow" => {
                    p.allow.clear();
                    for w in list.iter().filter(|w| *w != "none") {
                        p.allow.insert(Perm::ALL.into_iter().find(|x| x.name() == w).ok_or(format!("allow doesn't know {w}"))?);
                    }
                }
                "accounts" => p.accounts = some(list),
                "chats" => p.chats = some(list),
                "hide_chats" => p.hide_chats = list,
                "hide" => {
                    (p.codes, p.phones) = (false, false);
                    for w in &list {
                        match w.as_str() {
                            "codes" => p.codes = true,
                            "phones" => p.phones = true,
                            "none" => {}
                            _ => return Err(format!("hide doesn't know {w}")),
                        }
                    }
                }
                k => return Err(format!("unknown setting {k}")),
            }
        }
        Ok(p)
    }

    pub fn need(&self, perm: Perm) -> Res<()> {
        if self.allow.contains(&perm) {
            return Ok(());
        }
        failed(format!("not allowed: \"{}\" is not in the allow line of ~/.config/underchat/agents (the user decides that)", perm.name()))
    }

    pub fn account_ok(&self, id: &str) -> bool {
        self.accounts.as_ref().is_none_or(|a| a.iter().any(|x| x == id))
    }

    /// A chat, or the one a topic is in.
    pub fn chat_ok(&self, id: &str) -> bool {
        let top = id.split(':').next().unwrap_or(id);
        let within = |l: &[String]| l.iter().any(|x| x == id || x == top);
        !within(&self.hide_chats) && self.chats.as_ref().is_none_or(|c| within(c))
    }

    /// Whether some chats are kept from agents: then what reaches past single
    /// chats is off.
    pub fn limited(&self) -> bool {
        self.chats.is_some() || !self.hide_chats.is_empty()
    }

    /// A WhatsApp id is a phone number: a short name in its place, which
    /// commands take as well.
    pub fn alias(&self, id: &str) -> String {
        match id.strip_suffix("@s.whatsapp.net") {
            Some(n) if self.phones && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                // FNV-1a: the same name every time
                let h = n.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
                format!("w:{:08x}", (h ^ (h >> 32)) as u32)
            }
            _ => id.to_string(),
        }
    }

    /// Takes out what isn't for agents, everywhere in a value.
    pub fn hide(&self, v: &mut Value) {
        self.walk(v, "", false);
    }

    fn walk(&self, v: &mut Value, key: &str, service: bool) {
        match v {
            Value::String(s) => {
                if self.phones {
                    if key == "phone_number" && !s.is_empty() {
                        *s = "hidden".into();
                        return;
                    }
                    *s = self.without_phones(s);
                }
                if self.codes && matches!(key, "text" | "quote" | "caption" | "description") && (service || about_codes(s)) {
                    *s = without_codes(s);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.walk(x, key, service)),
            Value::Object(o) => {
                let from = |k: &str| o.get(k).is_some_and(|x| x == SERVICE || *x == json!(777000));
                let service = service || from("id") || from("chat") || from("chat_id") || from("sender");
                o.iter_mut().for_each(|(k, x)| self.walk(x, k, service));
            }
            _ => {}
        }
    }

    pub fn text(&self, s: &str) -> String {
        let s = if self.phones { self.without_phones(s) } else { s.to_string() };
        if self.codes && about_codes(&s) { without_codes(&s) } else { s }
    }

    fn without_phones(&self, s: &str) -> String {
        let mut s = s.to_string();
        // <number>@s.whatsapp.net, anywhere in a string (file ids have them)
        let mut from = 0;
        while let Some(at) = s[from..].find("@s.whatsapp.net").map(|i| i + from) {
            let start = s[..at].rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + s[i..].chars().next().map_or(1, char::len_utf8));
            let end = at + "@s.whatsapp.net".len();
            let name = self.alias(&s[start..end]);
            s.replace_range(start..end, &name);
            from = if start == at { end } else { start + name.len() };
        }
        // +380 44 555 01 23
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(i) = rest.find('+') {
            out.push_str(&rest[..i]);
            let tail = &rest[i + 1..];
            let mut end = 0;
            let mut digits = 0;
            for (k, c) in tail.char_indices() {
                if c.is_ascii_digit() {
                    digits += 1;
                    end = k + 1;
                } else if !matches!(c, ' ' | '-' | '(' | ')' | '\u{a0}') || digits == 0 {
                    break;
                }
            }
            if (9..=15).contains(&digits) {
                out.push_str("+[phone]");
                rest = &tail[end..];
            } else {
                out.push('+');
                rest = tail;
            }
        }
        out.push_str(rest);
        out
    }
}

fn about_codes(s: &str) -> bool {
    let low = s.to_lowercase();
    ["code", "код", "otp", "2fa", "passw", "парол", "verif", "підтвер", "подтвер"].iter().any(|w| low.contains(w))
}

/// Runs of 4 to 8 digits (12-345 and 123 456 too) become •••.
fn without_codes(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if !c[i].is_ascii_digit() || i > 0 && c[i - 1].is_ascii_alphanumeric() {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let (mut j, mut digits) = (i, 0);
        while j < c.len() && (c[j].is_ascii_digit() || matches!(c[j], '-' | ' ') && digits >= 2 && c.get(j + 1).is_some_and(char::is_ascii_digit)) {
            digits += usize::from(c[j].is_ascii_digit());
            j += 1;
        }
        if (4..=8).contains(&digits) {
            out.push_str("•••");
        } else {
            out.extend(&c[i..j]);
        }
        i = j;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_that_cant_be_read_allows_nothing() {
        for bad in ["allow = read, evrything", "chat = 5", "allow", "hide = names"] {
            assert!(Policy::parse(bad).is_err(), "{bad}");
        }
        let p = Policy::parse("# mine\nallow = read\nchats = -100, 5\nhide_chats = 5:7\n").unwrap();
        assert!(p.need(Perm::Read).is_ok() && p.need(Perm::Send).is_err() && p.limited());
        assert!(p.chat_ok("-100:3") && p.chat_ok("5") && !p.chat_ok("5:7") && !p.chat_ok("6"));
        assert!(Policy::default().need(Perm::Files).is_err());
    }

    #[test]
    fn codes_and_phones_are_hidden() {
        let p = Policy::default();
        let mut v = json!({"chat":"777000","time":1766200000,"text":"Login: 12345. Never share"});
        p.hide(&mut v);
        assert_eq!((v["text"].as_str(), v["time"].as_i64()), (Some("Login: •••. Never share"), Some(1_766_200_000)));
        assert_eq!(p.text("Ваш код: 123-456"), "Ваш код: •••");
        assert_eq!(p.text("meet at 1830, room 4021"), "meet at 1830, room 4021");
        assert_eq!(p.text("call +380 44 555-01-23 now"), "call +[phone] now");
        assert_eq!(p.text("1+1=2, c++, +5"), "1+1=2, c++, +5");
        let a = p.alias("15550100001@s.whatsapp.net");
        assert!(a.starts_with("w:") && a.len() == 10);
        assert_eq!(p.text("p:15550100001@s.whatsapp.net|X é@s.whatsapp.net"), format!("p:{a}|X é@s.whatsapp.net"));
        let open = Policy::parse("hide = none").unwrap();
        assert_eq!(open.text("code 1234 +380445550123"), "code 1234 +380445550123");
    }
}
