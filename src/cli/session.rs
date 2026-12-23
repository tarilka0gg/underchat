//! One account over the hub: what it says, what it is asked.

use super::{Fail, Res, failed, order, str_of, time};
use crate::accounts::{self, Account};
use crate::helper::Event;
use crate::hub::{Hub, Remote};
use crate::model::Net;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// How long the network may take to sign in, and to answer one request.
const SIGN_IN: Duration = Duration::from_secs(45);
const ANSWER: Duration = Duration::from_secs(60);
/// A helper that runs this long has told its whole chat list; one that just
/// started has when nothing came for `QUIET`.
const SETTLED: u64 = 20;
const QUIET: Duration = Duration::from_secs(2);
/// Networks answer at most this many messages at once.
const PAGE: usize = 100;
/// Discord has no search here: this many of the newest messages of a chat are
/// looked through, or one page each of this many direct chats.
const LOOK_BACK: usize = 1000;
const LOOK_CHATS: usize = 10;

/// This many messages that came in are kept for `watch`.
const FRESH: usize = 500;
/// How long the hub stays after a script (seconds): the next one is fast.
const LINGER: u64 = 90;

/// The chats an agent follows here, and what came in them that it wasn't told.
#[derive(Default)]
pub struct Follow {
    pub chats: Vec<String>,
    pub news: Vec<Value>,
    /// Messages known already, by chat and id: one is told again when it gets
    /// votes or a link's preview.
    heard: HashSet<String>,
    /// The time of the newest one, to go on from after the hub was away.
    until: i64,
}

impl Follow {
    pub fn has(&self, chat: &str) -> bool {
        self.chats.iter().any(|c| c == chat || chat.split(':').next() == Some(c))
    }

    fn hear(&mut self, m: &Value) {
        let news = self.has(str_of(m, "chat")) && m["mine"] != true && m["edited"] != true && time(m) >= self.until - 60;
        if news && self.heard.insert(format!("{} {}", str_of(m, "chat"), str_of(m, "id"))) {
            self.until = self.until.max(time(m));
            self.news.push(m.clone());
            if self.news.len() > FRESH {
                self.news.remove(0);
            }
        }
    }

    /// These were given some other way (`watch`).
    pub fn given(&mut self, got: &[Value]) {
        self.news.retain(|n| !got.iter().any(|g| g["id"] == n["id"] && g["chat"] == n["chat"]));
    }
}

/// One account, over the hub.
pub struct Session {
    pub account: Account,
    events: Receiver<Event>,
    helper: Remote,
    pub chats: HashMap<String, Value>,
    /// Files on disk, by the helper's file id.
    files: HashMap<String, String>,
    /// The helper runs long enough to have told every chat.
    settled: bool,
    /// When a chat not heard of before came last, and any chat event.
    new_chat: Option<Instant>,
    any_chat: Option<Instant>,
    /// Our messages seen while sending, by id.
    mine: HashMap<String, Value>,
    asked: usize,
    /// What the reader should know besides the answer.
    pub notes: Vec<String>,
    /// What came in and wasn't asked for, for `watch`: newest last.
    pub fresh: VecDeque<Value>,
    /// People's names, by id.
    pub names: HashMap<i64, String>,
    /// Messages from before this are not new to `watch`.
    pub since: i64,
    pub follow: Follow,
    hub: Hub,
}

impl Session {
    /// Joins the hub and waits until the account is signed in.
    pub fn open(id: &str) -> Res<Session> {
        let Some(account) = accounts::load().into_iter().find(|a| a.id == id) else {
            return failed(format!("no account {id} (chat --cli accounts lists them)"));
        };
        let (tx, events) = channel();
        let hub = Hub::connect(tx).map_err(Fail::Failed)?;
        hub.start(id, account.net, &account.dir(), accounts::start_command(account.net));
        let helper = hub.helper(id);
        let mut s = Session {
            account,
            events,
            helper,
            chats: HashMap::new(),
            files: HashMap::new(),
            settled: false,
            new_chat: None,
            any_chat: None,
            mine: HashMap::new(),
            asked: 0,
            notes: Vec::new(),
            fresh: VecDeque::new(),
            names: HashMap::new(),
            since: super::time::now() - 2,
            follow: Follow::default(),
            hub,
        };
        let end = Instant::now() + SIGN_IN;
        let mut trouble = String::new();
        loop {
            let Some(ev) = s.next(end)? else {
                let why = if trouble.is_empty() { String::new() } else { format!(": {trouble}") };
                return failed(format!("{id} didn't sign in within {} s{why}", SIGN_IN.as_secs()));
            };
            match (str_of(&ev, "ev"), str_of(&ev, "state")) {
                ("auth", "ready") => return Ok(s),
                ("auth", _) => return failed(format!("{id} is not signed in: do that in the chat window (a)")),
                ("error" | "log", _) => trouble = str_of(&ev, "text").to_string(),
                _ => {}
            }
        }
    }

    /// The next event of this account; None when `end` passes first.
    pub fn next(&mut self, end: Instant) -> Res<Option<Value>> {
        loop {
            let Ok(ev) = self.events.recv_timeout(end.saturating_duration_since(Instant::now())) else { return Ok(None) };
            if ev.account.is_empty() {
                return failed("the chat hub went away; try again");
            }
            if ev.account != self.account.id {
                continue;
            }
            let Some(body) = ev.body else {
                return failed(format!("the {} helper stopped; see {}", self.account.net.name(), self.account.dir().join("helper.log").display()));
            };
            self.keep(&body);
            return Ok(Some(body));
        }
    }

    pub fn keep(&mut self, ev: &Value) {
        match str_of(ev, "ev") {
            "chat" if ev["gone"] == true => {
                self.chats.remove(str_of(ev, "id"));
            }
            "chat" => {
                let id = str_of(ev, "id").to_string();
                self.any_chat = Some(Instant::now());
                if !self.chats.contains_key(&id) {
                    self.new_chat = self.any_chat;
                }
                let c = self.chats.entry(id).or_insert_with(|| json!({}));
                if let (Some(old), Some(new)) = (c.as_object_mut(), ev.as_object()) {
                    old.extend(new.clone());
                }
            }
            "file" => {
                self.files.insert(str_of(ev, "file").into(), str_of(ev, "path").into());
            }
            "caught_up" => self.settled = ev["up"].as_u64().unwrap_or(0) >= SETTLED,
            "restarting" => {
                self.chats.clear();
                self.files.clear();
            }
            "message" | "bot_update" if ev["for"].is_null() && ev["context"] != true && ev["mine"] != true && ev["edited"] != true => {
                if ev["ev"] == "message" && time(ev) >= self.since {
                    self.follow.hear(ev);
                }
                self.fresh.push_back(ev.clone());
                if self.fresh.len() > FRESH {
                    self.fresh.pop_front();
                }
            }
            "message" if ev["mine"] == true && ev["for"].is_null() => {
                if self.mine.len() > FRESH {
                    self.mine.clear();
                }
                self.mine.insert(str_of(ev, "id").into(), ev.clone());
            }
            _ => {}
        }
    }

    /// Waits for the chat list, until `enough` or all of it is there.
    /// `full`: also until each has its last message (Discord's come one by one).
    fn wait_chats(&mut self, full: bool, enough: impl Fn(&Session) -> bool) -> Res<()> {
        // what the hub had ready ends with `caught_up`, which is quick
        let first = Instant::now();
        loop {
            if self.settled || enough(self) {
                return Ok(());
            }
            // the first chat may take the network a while
            let end = if full { self.any_chat } else { self.new_chat }.map_or(first + SIGN_IN / 3, |t| t + QUIET);
            if Instant::now() >= end {
                // all there is; a session that is kept needn't wait again
                self.settled = full || self.settled;
                return Ok(());
            }
            self.next(end)?;
        }
    }

    pub fn all_chats(&mut self, full: bool) -> Res<()> {
        self.wait_chats(full, |_| false)
    }

    /// Waits until `chat` is known. One that never shows up may still be right
    /// (a topic, a new number): the network has the last word.
    pub fn know(&mut self, chat: &str) -> Res<()> {
        self.wait_chats(false, |s| s.chats.contains_key(chat))
    }

    pub fn sorted(&self) -> Vec<&Value> {
        let mut v: Vec<&Value> = self.chats.values().collect();
        v.sort_by(|a, b| order(b).cmp(&order(a)).then_with(|| str_of(a, "id").cmp(str_of(b, "id"))));
        v
    }

    /// Asks the helper, and collects the messages of the answer until `done`.
    pub fn ask(&mut self, mut cmd: Value, done: &str) -> Res<(Vec<Value>, Value)> {
        self.asked += 1;
        let id = format!("cli{}", self.asked);
        cmd["id"] = json!(id);
        self.helper.send(cmd);
        let mut got = Vec::new();
        let mut end = Instant::now() + ANSWER;
        loop {
            let Some(mut ev) = self.next(end)? else {
                return failed(format!("{} didn't answer within {} s", self.account.net.name(), ANSWER.as_secs()));
            };
            if ev["for"].is_null() && ev["ev"] == "error" && str_of(&ev, "text").starts_with("unknown command") {
                return failed("the chat that is running is an older version than this one: close its windows and try again");
            }
            if ev["for"] != id.as_str() {
                continue;
            }
            end = Instant::now() + ANSWER;
            if let Some(o) = ev.as_object_mut() {
                o.remove("for");
            }
            match str_of(&ev, "ev") {
                "message" => got.push(ev),
                "error" => return failed(str_of(&ev, "text")),
                // (a request may turn out to be a message that goes out)
                e if e == done || done == "td" && e == "sent" => {
                    if let Some(note) = ev["note"].as_str() {
                        self.notes.push(note.to_string());
                    }
                    return Ok((got, ev));
                }
                _ => {}
            }
        }
    }

    /// The newest `limit` messages (before one, since a time), oldest first.
    pub fn history(&mut self, chat: &str, limit: usize, since: Option<i64>, mut before: Option<String>) -> Res<Vec<Value>> {
        let mut all: Vec<Value> = Vec::new();
        let mut seen = HashSet::new();
        while all.len() < limit {
            let want = (limit - all.len()).min(PAGE);
            let mut cmd = json!({ "cmd": "history", "chat": chat, "limit": want });
            if let Some(b) = &before {
                cmd["before"] = json!(b);
            }
            let (mut page, _) = self.ask(cmd, "history_done")?;
            page.retain(|m| seen.insert(str_of(m, "id").to_string()));
            in_order(&mut page);
            let Some(oldest) = page.first() else { break };
            before = Some(str_of(oldest, "id").to_string());
            let past = since.is_some_and(|t| time(oldest) < t);
            page.append(&mut all);
            all = page;
            if past {
                break;
            }
        }
        if let Some(t) = since {
            all.retain(|m| time(m) >= t);
        }
        // a helper may give a few more than it was asked for
        all.drain(..all.len().saturating_sub(limit));
        Ok(all)
    }

    pub fn search(&mut self, chat: Option<&str>, text: &str, limit: usize) -> Res<Vec<Value>> {
        let mut found = if self.account.net == Net::Discord {
            self.look_through(chat, text)?
        } else {
            let mut cmd = json!({ "cmd": "search", "query": text, "limit": limit });
            if let Some(c) = chat {
                cmd["chat"] = json!(c);
            }
            self.ask(cmd, "search_done")?.0
        };
        found.sort_by_key(time);
        found.drain(..found.len().saturating_sub(limit));
        Ok(found)
    }

    /// The helper keeps no messages and doesn't search: the newest ones, read
    /// and looked through here.
    fn look_through(&mut self, chat: Option<&str>, text: &str) -> Res<Vec<Value>> {
        let (chats, each) = match chat {
            Some(c) => (vec![c.to_string()], LOOK_BACK),
            None => {
                // servers and their channels are left out: too many to read
                let direct = |c: &&Value| order(c) > 0 && c["parent"].is_null() && c["channel"] != true && c["forum"] != true;
                (self.sorted().into_iter().filter(direct).take(LOOK_CHATS).map(|c| str_of(c, "id").to_string()).collect(), PAGE)
            }
        };
        let text = text.to_lowercase();
        let mut found = Vec::new();
        for c in &chats {
            let read = self.history(c, each, None, None)?;
            found.extend(read.into_iter().filter(|m| str_of(m, "text").to_lowercase().contains(&text)));
        }
        self.notes.push(match chat {
            Some(_) => format!("looked through the newest {each} messages of the chat"),
            None => format!("looked through the newest {each} messages of the {} newest direct chats", chats.len()),
        });
        Ok(found)
    }

    /// Sends, and gives the message as the network has it.
    pub fn send(&mut self, cmd: Value) -> Res<Value> {
        let sent = match self.ask(cmd, "sent") {
            Ok((_, ev)) => ev,
            Err(Fail::Failed(why)) if why.contains("didn't answer") => return failed(format!("{why}: the message may still go out")),
            Err(e) => return Err(e),
        };
        Ok(self.taken(&sent))
    }

    /// Our message as it came just before `sent`.
    fn taken(&mut self, sent: &Value) -> Value {
        match self.mine.remove(str_of(sent, "message")) {
            Some(m) => m,
            // one for later is in no history yet
            None => json!({ "chat": sent["chat"], "id": sent["message"], "scheduled": sent["scheduled"] == "1" }),
        }
    }

    /// A TDLib request and its answer.
    pub fn td(&mut self, method: &str, mut params: Value) -> Res<Value> {
        params["@type"] = json!(method);
        let (_, mut ev) = self.ask(json!({ "cmd": "td", "request": params }), "td")?;
        Ok(if ev["ev"] == "sent" { self.taken(&ev) } else { ev["result"].take() })
    }

    /// A TDLib request that puts a message out.
    pub fn td_send(&mut self, method: &str, mut params: Value) -> Res<Value> {
        params["@type"] = json!(method);
        self.send(json!({ "cmd": "td", "request": params }))
    }

    /// Takes in what came meanwhile, without waiting.
    pub fn drain(&mut self) -> Res<()> {
        while self.next(Instant::now())?.is_some() {}
        Ok(())
    }

    /// Follows a chat from now on.
    pub fn follow(&mut self, chat: &str) {
        if self.follow.chats.is_empty() {
            self.follow.until = super::time::now();
        }
        if !self.follow.chats.iter().any(|c| c == chat) {
            self.follow.chats.push(chat.to_string());
        }
    }

    /// Goes on with what an earlier session followed: first what came since.
    pub fn go_on(&mut self, old: Follow) -> Res<()> {
        let since = old.until;
        self.follow = old;
        for c in self.follow.chats.clone() {
            // (one that can't be read now is still followed)
            for m in self.history(&c, PAGE, Some(since), None).unwrap_or_default() {
                self.follow.hear(&m);
            }
        }
        Ok(())
    }

    /// Lets the hub stay a while: another command may follow soon.
    pub fn leave(&self) {
        let seconds = std::env::var("UC_LINGER").ok().and_then(|s| s.parse().ok()).unwrap_or(LINGER);
        self.hub.linger(seconds);
    }

    /// A command nobody answers.
    pub fn tell(&mut self, cmd: Value) {
        self.helper.send(cmd);
    }

    /// Where the media is on disk: the whole file, never a video's preview.
    pub fn file_of(&self, md: &Value) -> Option<String> {
        let whole = ["play", "anim"].iter().map(|k| &md[*k]).find(|v| v.is_object()).unwrap_or(md);
        let path = whole["path"].as_str().or_else(|| self.files.get(whole["file"].as_str()?).map(String::as_str))?;
        Some(path.to_string()).filter(|p| !p.is_empty())
    }
}

/// Oldest first. Telegram and Discord number their messages in order and give
/// the newest first; WhatsApp's ids are random and come in order already.
fn in_order(page: &mut [Value]) {
    let number = |m: &Value| str_of(m, "id").parse::<u64>().ok();
    if page.iter().all(|m| number(m).is_some()) {
        page.sort_by_key(number);
    } else {
        page.sort_by_key(time);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_put_oldest_first() {
        let m = |id: &str, t: i64| json!({ "id": id, "time": t });
        let ids = |v: &[Value]| v.iter().map(|m| str_of(m, "id").to_string()).collect::<String>();
        let mut numbered = [m("10", 5), m("9", 5), m("8", 4)];
        in_order(&mut numbered);
        assert_eq!(ids(&numbered), "8910");
        let mut random = [m("c", 4), m("b", 5), m("a", 5)];
        in_order(&mut random);
        assert_eq!(ids(&random), "cba");
    }
}
