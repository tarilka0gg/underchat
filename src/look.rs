//! `/` in the list: besides the chats whose names have the words, what the
//! networks find with them (people, bots, groups, channels, messages, files)
//! goes under them, in the same list. The helpers' `find` does the looking.

use crate::model::{Chat, History, Message, Net};
use crate::text::{Cols, fit, wrap};
use crate::ui::{ACCENT, DIM, SELECT_BG};
use crate::{App, Focus, msg_from};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::time::{Duration, Instant};

/// The networks are asked when no key came for this long.
const PAUSE: Duration = Duration::from_millis(350);
/// Rows kept of one kind.
const MOST: usize = 60;

/// What was found, in the order the list shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Person,
    Bot,
    Group,
    Channel,
    Message,
    File,
}

impl Kind {
    fn heading(self) -> &'static str {
        match self {
            Kind::Person => "people",
            Kind::Bot => "bots",
            Kind::Group => "groups",
            Kind::Channel => "channels",
            Kind::Message => "messages",
            Kind::File => "files",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub account: String,
    pub net: Net,
    pub kind: Kind,
    /// The chat it opens ("" for a person there is no chat with yet: `user`).
    pub chat: String,
    pub user: String,
    pub title: String,
    pub sub: String,
    pub photo: Option<String>,
    /// The chat is a broadcast channel.
    pub channel: bool,
    pub msg: Option<Message>,
}

impl Hit {
    /// The same thing (a file is found among the messages too).
    fn is(&self, o: &Hit) -> bool {
        let id = |h: &Hit| h.msg.as_ref().map(|m| m.id.clone());
        self.net == o.net && self.chat == o.chat && self.user == o.user && id(self) == id(o)
    }

    fn has(&self, words: &str) -> bool {
        let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
        let words = words.trim_start_matches('@');
        match &self.msg {
            Some(m) => m.text.to_lowercase().contains(words),
            None => {
                self.title.to_lowercase().contains(words)
                    || self.sub.to_lowercase().contains(words)
                    || !words.is_empty() && !words.contains(char::is_alphabetic) && digits(&self.sub).contains(&digits(words))
            }
        }
    }
}

/// A row of the list by what it shows, to find it again when others move it.
#[derive(Clone)]
pub enum Row {
    Chat(String, String),
    Hit(Box<Hit>),
}

#[derive(Default)]
pub struct Look {
    /// Which asking this is: answers of earlier ones are dropped.
    turn: u64,
    words: String,
    /// When to ask, once typing pauses.
    pub due: Option<Instant>,
    /// Accounts still answering.
    waiting: HashSet<String>,
    hits: Vec<Hit>,
    notes: Vec<String>,
    /// ↑↓ moved in the list while typing: enter opens the row.
    pub moved: bool,
    /// The person chosen whose chat is being made.
    pub wanted: Option<Hit>,
    /// For `history` of a part of a chat: which part its answers belong to.
    parts: u64,
}

/// `/`'s words as chats' names are matched.
fn plain(q: &str) -> String {
    q.trim().to_lowercase()
}

impl App {
    /// The words typed after `/` (or kept with enter).
    fn words(&self) -> String {
        plain(self.search.as_deref().unwrap_or(&self.filter))
    }

    /// Looking for something: the list is flat, and what was found follows.
    pub fn looking_for(&self) -> bool {
        self.search.is_some() || !self.filter.is_empty()
    }

    /// The account a search is for: the one the list shows (`A` picks it).
    fn look_accounts(&self) -> Vec<String> {
        self.only_account().map(str::to_string).into_iter().collect()
    }

    /// The words changed (or the tab): what still fits stays until the
    /// networks answer.
    pub fn look_again(&mut self) {
        let words = self.words();
        let l = &mut self.look;
        l.turn += 1;
        l.waiting.clear();
        l.notes.clear();
        l.moved = false;
        l.wanted = None;
        let on = self.look_accounts();
        let l = &mut self.look;
        l.hits.retain(|h| on.contains(&h.account) && h.has(&words));
        l.due = None;
        if words.chars().count() < 2 {
            l.hits.clear();
        } else {
            l.due = Some(Instant::now() + PAUSE);
        }
        l.words = words;
    }

    /// Ask when it is time to.
    pub fn look_now(&mut self) {
        if self.look.due.is_some_and(|t| t <= Instant::now()) {
            self.look.due = None;
            self.look_ask(false);
        }
    }

    /// Enter: also what is not looked for at every pause (messages on
    /// Discord, who has a phone number).
    pub fn look_more(&mut self) {
        if self.look.words.chars().count() < 2 {
            return;
        }
        if self.look.due.take().is_some() {
            self.look_ask(false);
        }
        self.look_ask(true);
    }

    fn look_ask(&mut self, more: bool) {
        // (as typed: names are matched by the networks' own rules)
        let query = self.search.as_deref().unwrap_or(&self.filter).trim().to_string();
        let id = format!("find:{}:{}", self.look.turn, u8::from(more));
        for a in self.look_accounts() {
            let ready = self.accounts.iter().any(|x| x.id == a && x.state == crate::accounts::State::Ready);
            if let Some(h) = self.helpers.get_mut(&a).filter(|_| ready) {
                h.send(json!({ "cmd": "find", "id": id, "query": query, "more": more }));
                self.look.waiting.insert(format!("{a}:{}", u8::from(more)));
            }
        }
    }

    /// An event that answers one of this window's own requests; false when
    /// it is none of those.
    pub fn on_answer(&mut self, account: &str, body: &Value) -> bool {
        let Some(to) = body["for"].as_str() else { return false };
        let mut parts = to.split(':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("find"), Some(turn), Some(more)) => {
                if turn == self.look.turn.to_string() {
                    self.on_look(account, more, body);
                }
            }
            (Some("near"), Some(part), Some(side)) => {
                if let Ok(part) = part.parse() {
                    self.on_part(account, part, side, body);
                }
            }
            (Some("open"), Some(user), _) => match body["ev"].as_str() {
                Some("opened") => {
                    if let Some(chat) = body["chat"].as_str() {
                        for h in self.look.hits.iter_mut().filter(|h| h.account == account && h.user == user) {
                            h.chat = chat.to_string();
                        }
                        // unless something else was chosen since
                        if let Some(h) = self.look.wanted.take_if(|h| h.account == account && h.user == user) {
                            self.open_hit(Hit { chat: chat.to_string(), ..h });
                        }
                    }
                }
                _ => self.say(body["text"].as_str().unwrap_or("can't open that chat").to_string()),
            },
            (Some("join"), ..) => match body["ev"].as_str() {
                Some("error") => self.say(format!("not joined: {}", body["text"].as_str().unwrap_or("?"))),
                _ => self.say("joined"),
            },
            (Some("leave"), ..) => match body["ev"].as_str() {
                Some("error") => self.say(format!("not left: {}", body["text"].as_str().unwrap_or("?"))),
                _ => self.say("left"),
            },
            _ => return false,
        }
        true
    }

    fn on_look(&mut self, account: &str, more: &str, body: &Value) {
        let text = |k: &str| body[k].as_str().unwrap_or("").to_string();
        let some = |k: &str| body[k].as_str().filter(|v| !v.is_empty()).map(str::to_string);
        let Some(net) = self.accounts.iter().find(|a| a.id == account).map(|a| a.net) else { return };
        let hit = match body["ev"].as_str() {
            Some("found") => Hit {
                account: account.into(),
                net,
                kind: match body["kind"].as_str() {
                    Some("bot") => Kind::Bot,
                    Some("group") => Kind::Group,
                    Some("channel") => Kind::Channel,
                    _ => Kind::Person,
                },
                chat: text("chat"),
                user: text("user"),
                title: text("title"),
                sub: text("sub"),
                photo: some("photo"),
                channel: body["kind"] == "channel",
                msg: None,
            },
            Some("message") => {
                let m = msg_from(body);
                self.keep_path(account, body, &m);
                Hit {
                    account: account.into(),
                    net,
                    kind: if body["in"] == "files" { Kind::File } else { Kind::Message },
                    chat: text("chat"),
                    user: String::new(),
                    title: text("chat_title"),
                    sub: String::new(),
                    photo: some("chat_photo"),
                    channel: body["channel"] == true,
                    msg: Some(m),
                }
            }
            Some("find_done" | "error") => {
                self.look.waiting.remove(&format!("{account}:{more}"));
                if let Some(n) = some("note").or(some("text")) {
                    self.look.notes.push(n);
                }
                return;
            }
            _ => return,
        };
        let row = self.row();
        let hits = &mut self.look.hits;
        if let Some(old) = hits.iter().position(|h| h.is(&hit)) {
            // a file is found among the messages too: it belongs to the files
            if hits[old].kind >= hit.kind {
                return;
            }
            hits.remove(old);
        }
        // messages newest first, the rest as it came
        let time = |h: &Hit| h.msg.as_ref().map_or(0, |m| -m.time);
        let key = (hit.kind, time(&hit));
        let at = hits.partition_point(|h| (h.kind, time(h)) <= key);
        let kind = hit.kind;
        hits.insert(at, hit);
        if hits.iter().filter(|h| h.kind == kind).count() > MOST {
            let last = hits.iter().rposition(|h| h.kind == kind).expect("just counted");
            hits.remove(last);
        }
        self.back_to(row);
    }

    /// What was found and isn't among the list's own chats already.
    fn hits_shown(&self, visible: &[usize]) -> Vec<usize> {
        if !self.looking_for() {
            return Vec::new();
        }
        let listed: HashSet<(&str, &str)> = visible.iter().map(|&c| (self.chats[c].account.as_str(), self.chats[c].id.as_str())).collect();
        let shown = |h: &Hit| h.msg.is_some() || !listed.contains(&(h.account.as_str(), h.chat.as_str()));
        (0..self.look.hits.len()).filter(|&i| shown(&self.look.hits[i])).collect()
    }

    /// How many rows the list has.
    pub fn rows_len(&self) -> usize {
        let visible = self.visible();
        visible.len() + self.hits_shown(&visible).len()
    }

    /// The found row that is picked in the list.
    pub fn picked_hit(&self) -> Option<&Hit> {
        if !self.looking_for() {
            return None;
        }
        let visible = self.visible();
        let i = self.sel.checked_sub(visible.len())?;
        self.hits_shown(&visible).get(i).map(|&h| &self.look.hits[h])
    }

    /// The picked row, by what it is.
    pub fn row(&self) -> Option<Row> {
        match self.visible().get(self.sel) {
            Some(&c) => Some(Row::Chat(self.chats[c].account.clone(), self.chats[c].id.clone())),
            None => self.picked_hit().map(|h| Row::Hit(Box::new(h.clone()))),
        }
    }

    /// Pick that row again, wherever it is now; false when it is gone.
    pub fn back_to(&mut self, row: Option<Row>) -> bool {
        let visible = self.visible();
        let listed = |a: &str, id: &str| visible.iter().position(|&c| self.chats[c].account == a && self.chats[c].id == id);
        let hits = self.hits_shown(&visible);
        let found = |same: &dyn Fn(&Hit) -> bool| hits.iter().position(|&i| same(&self.look.hits[i])).map(|i| visible.len() + i);
        // (something found may have come into the list meanwhile, or left it)
        let at = match row {
            None => None,
            Some(Row::Chat(a, id)) => listed(&a, &id).or_else(|| found(&|h| h.msg.is_none() && h.account == a && h.chat == id)),
            Some(Row::Hit(h)) => found(&|x| x.is(&h)).or_else(|| listed(&h.account, &h.chat).filter(|_| h.msg.is_none())),
        };
        if let Some(i) = at {
            self.sel = i;
        }
        at.is_some()
    }

    /// Where each kind starts among the rows, for its heading.
    pub fn headings(&self, visible: &[usize]) -> HashMap<usize, &'static str> {
        let mut out = HashMap::new();
        let mut before = None;
        for (i, h) in self.hits_shown(visible).into_iter().enumerate() {
            let kind = self.look.hits[h].kind;
            if before != Some(kind) {
                out.insert(visible.len() + i, kind.heading());
                before = Some(kind);
            }
        }
        out
    }

    /// Tab while searching: the next heading (from the last: the top).
    pub fn next_heading(&mut self) {
        let visible = self.visible();
        let next = self.headings(&visible).into_keys().filter(|&i| i > self.sel).min().unwrap_or(0);
        self.look.moved = true;
        self.pick(next);
    }

    /// Enter on a row: a chat opens as ever, what was found in its chat.
    pub fn open_picked(&mut self) {
        let Some(h) = self.picked_hit().cloned() else {
            if self.current().is_some() {
                self.open_chat();
            }
            return;
        };
        self.open_hit(h);
    }

    pub fn open_hit(&mut self, h: Hit) {
        if h.chat.is_empty() {
            if let Some(r) = self.helpers.get_mut(&h.account) {
                r.send(json!({ "cmd": "open_person", "user": h.user, "id": format!("open:{}", h.user) }));
                self.say(format!("opening the chat with {}…", h.title));
                self.look.wanted = Some(h);
            }
            return;
        }
        if let Some(q) = self.search.take() {
            self.filter = q;
        }
        if self.find_chat(&h.account, &h.chat).is_none() {
            // not in the list (not joined, archived, never written to): here
            // only while it is open
            self.chats.push(Chat { guest: true, title: h.title.clone(), photo: h.photo.clone(), channel: h.channel, ..Chat::new(&h.account, &h.chat, h.net) });
        }
        self.opened = Some((h.account.clone(), h.chat.clone()));
        self.focus = Focus::Chat;
        self.scroll = 0;
        // (what was being written elsewhere is put away first: it lets go of
        // the picked message)
        self.follow_chat();
        let Some(c) = self.find_chat(&h.account, &h.chat) else { return };
        match h.msg {
            Some(m) => self.go_to(c, m.id),
            None => {
                if self.chats[c].history == History::Unloaded {
                    self.load_history(c, false);
                }
                self.read_chat();
            }
        }
    }

    /// Back in the list: the chat opened from what was found is let go.
    pub fn close_opened(&mut self) {
        if self.focus != Focus::List {
            return;
        }
        let Some((a, id)) = self.opened.take() else { return };
        let row = self.row();
        if let Some(c) = self.find_chat(&a, &id) {
            if self.chats[c].guest {
                self.chats.remove(c);
            } else if self.chats[c].part.is_some() {
                self.chats[c].unload();
            }
        }
        self.back_to(row);
    }

    /// Show message `id` of the open chat: when it isn't loaded, the part of
    /// the chat around it takes the place of the newest messages.
    fn go_to(&mut self, c: usize, id: String) {
        if self.chats[c].messages.iter().any(|m| m.id == id) {
            self.msel = Some(id);
            return;
        }
        self.look.parts += 1;
        self.chats[c].unload();
        self.chats[c].part = Some(self.look.parts);
        self.seek = Some(id.clone());
        self.ask_part(c, "around", id);
    }

    /// `history` for a chat that shows a part: with an id, so that other
    /// windows don't get its messages without those between.
    pub fn ask_part(&mut self, c: usize, side: &str, message: String) {
        let ch = &mut self.chats[c];
        let Some(part) = ch.part else { return };
        if let Some(h) = self.helpers.get_mut(&ch.account) {
            let mut cmd = json!({ "cmd": "history", "chat": ch.id, "limit": 50, "id": format!("near:{part}:{side}") });
            cmd[side] = json!(message);
            h.send(cmd);
            ch.history = History::Loading;
            ch.asked_at = ch.messages.len();
        }
    }

    /// Down past the last message of a part: the ones after it.
    pub fn load_newer(&mut self) {
        let Some(c) = self.current().filter(|&c| self.chats[c].part.is_some() && self.chats[c].history != History::Loading) else { return };
        let Some(last) = self.chats[c].messages.last().map(|m| m.id.clone()) else { return };
        // the view stays at what was the end
        self.msel.get_or_insert(last.clone());
        self.ask_part(c, "after", last);
    }

    /// The open chat shows a part of itself, not its newest messages.
    pub fn in_part(&self) -> bool {
        self.current().is_some_and(|c| self.chats[c].part.is_some())
    }

    /// From a part to the newest messages.
    pub fn leave_part(&mut self) {
        let Some(c) = self.current().filter(|&c| self.chats[c].part.is_some()) else { return };
        self.chats[c].unload();
        self.msel = None;
        self.seek = None;
        self.jump = None;
        self.scroll = 0;
        self.load_history(c, false);
    }

    fn on_part(&mut self, account: &str, part: u64, side: &str, body: &Value) {
        let Some(c) = self.chats.iter().position(|c| c.account == account && c.part == Some(part)) else { return };
        match body["ev"].as_str() {
            Some("message") => {
                let m = msg_from(body);
                self.keep_path(account, body, &m);
                self.chats[c].put(m, None);
            }
            Some("history_done") => {
                let ch = &mut self.chats[c];
                let more = ch.messages.len() > ch.asked_at;
                ch.history = if side == "before" && !more { History::Complete } else { History::Loaded };
                let newest = ch.last.as_ref().is_some_and(|l| ch.messages.iter().any(|m| m.id == l.id));
                if newest && side != "before" {
                    // it reaches the newest now: a chat like any other
                    ch.part = None;
                } else if side == "after" && !more && self.current() == Some(c) {
                    self.leave_part();
                    return;
                }
                if self.current() != Some(c) {
                    return;
                }
                if let Some(id) = self.seek.take() {
                    if self.chats[c].messages.iter().any(|m| m.id == id) {
                        self.msel = Some(id);
                    } else {
                        self.leave_part();
                        self.say("that message is not there any more");
                        return;
                    }
                }
                self.after_history(c);
            }
            Some("error") => {
                self.chats[c].history = History::Loaded;
                self.seek = None;
                self.say(body["text"].as_str().unwrap_or("can't read that chat").to_string());
            }
            _ => {}
        }
    }

    /// J in a chat that isn't yours yet: join it.
    pub fn join(&mut self) {
        let Some(c) = self.current() else { return };
        let ch = &self.chats[c];
        let id = ch.id.parse::<i64>().ok().filter(|_| ch.guest && ch.net == Net::Telegram);
        // (people have ids above 0: nothing to join)
        let Some(id) = id.filter(|&id| id < 0) else {
            self.say("nothing to join here (J joins a Telegram group or channel you found with /)");
            return;
        };
        let (account, title) = (ch.account.clone(), ch.title.clone());
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "td", "id": "join:", "request": { "@type": "joinChat", "chat_id": id } }));
            self.say(format!("joining {title}…"));
        }
    }

    /// `X`: leave the group or channel that is open or picked, after a yes.
    pub fn ask_leave(&mut self) {
        let Some(c) = self.current() else { return };
        // (a topic is left with the group it is in)
        let c = self.chats[c].parent.as_deref().and_then(|p| self.find_chat(&self.chats[c].account, p)).unwrap_or(c);
        let ch = &self.chats[c];
        if ch.net != Net::Telegram {
            self.say(format!("leaving works for Telegram only so far, not {}", ch.net.name()));
        } else if ch.guest {
            self.say("you are not in it (J joins)");
        } else if !ch.id.parse::<i64>().is_ok_and(|id| id < 0) {
            self.say("only groups and channels can be left");
        } else {
            let of = self.account_name(&ch.account).map_or(String::new(), |n| format!(" with the account {n}"));
            let ask = format!("leave {}{of}?  X/y yes  other key no", ch.title);
            self.confirm_leave = Some((ch.account.clone(), ch.id.clone()));
            self.say(ask);
        }
    }

    pub fn leave(&mut self, account: &str, chat: &str) {
        let Some(id) = self.find_chat(account, chat).and_then(|_| chat.parse::<i64>().ok()) else { return };
        // back to the list: a chat being read would stay in it
        self.focus = crate::Focus::List;
        if let Some(h) = self.helpers.get_mut(account) {
            h.send(json!({ "cmd": "td", "id": "leave:", "request": { "@type": "leaveChat", "chat_id": id } }));
            self.say("leaving…");
        }
    }

    /// An account's name where its network has more than one here.
    pub fn account_name(&self, account: &str) -> Option<&str> {
        let a = self.accounts.iter().find(|a| a.id == account)?;
        (self.accounts.iter().filter(|x| x.net == a.net).count() > 1).then_some(a.name.as_str())
    }

    /// Left of the bottom line while searching.
    pub fn look_state(&self, rows: usize) -> String {
        let l = &self.look;
        if l.words.is_empty() {
            return "search".into();
        }
        let busy = l.due.is_some() || !l.waiting.is_empty();
        match (rows, busy) {
            (n, true) => format!("{n} found, searching…"),
            (0, false) => "nothing found".into(),
            (n, false) => format!("{n} found"),
        }
    }

    /// An account's helper starts anew: what it found is asked again (its
    /// pictures' numbers are no longer good).
    pub fn look_forget(&mut self, account: Option<&str>) {
        self.look.hits.retain(|h| account.is_some_and(|a| a != h.account));
        self.look_again();
        self.look.due = self.look.due.map(|t| t + Duration::from_secs(3));
    }

    pub fn look_busy(&self) -> bool {
        self.look.due.is_some() || !self.look.waiting.is_empty()
    }

    /// What enter would add, for the line of hints.
    pub fn look_offer(&self) -> Option<&'static str> {
        let nets: Vec<Net> = self.look_accounts().iter().filter_map(|a| self.accounts.iter().find(|x| x.id == *a)).map(|a| a.net).collect();
        let w = &self.look.words;
        let number = w.chars().filter(char::is_ascii_digit).count() >= 7 && w.chars().all(|c| c.is_ascii_digit() || "+-() .".contains(c));
        if number && nets.iter().any(|n| !matches!(n, Net::Discord | Net::Reddit)) {
            Some("who has this number")
        } else if nets.contains(&Net::Discord) {
            Some("Discord messages too")
        } else if nets.contains(&Net::Reddit) && !w.contains(' ') {
            Some("who has this name on Reddit")
        } else {
            None
        }
    }

    /// One found row (two lines, as a chat's), beside its picture.
    pub fn draw_hit(&self, out: &mut Vec<u8>, i: usize, visible: &[usize], row: usize, list_w: usize, aw: usize) -> Option<(String, Option<String>, String)> {
        let h = &self.look.hits[*self.hits_shown(visible).get(i)?];
        let picked = self.sel == visible.len() + i;
        let bg = if picked { SELECT_BG } else { "" };
        let mark = if picked { format!("{ACCENT}▌\x1b[39m") } else { " ".into() };
        let w = list_w.saturating_sub(aw + 1);
        let x = aw + 2;
        let time = h.msg.as_ref().map_or(String::new(), |m| crate::model::when(m.time));
        let right = time;
        let title = self.hit_title(h);
        let below = match &h.msg {
            Some(m) => {
                let who = match (m.mine, m.from.is_empty() || m.from == h.title) {
                    (true, _) => "you: ".to_string(),
                    (_, true) => String::new(),
                    _ => format!("{}: ", m.from),
                };
                around(&format!("{who}{}", m.text.replace('\n', " ")), &self.look.words, w.saturating_sub(2))
            }
            None => h.sub.clone(),
        };
        let _ = write!(
            out,
            "\x1b[{row};1H{bg}{mark}{}\x1b[{row};{x}H \x1b[1m{}\x1b[22m {DIM}{}\x1b[0m\x1b[{};1H{bg}{}\x1b[{};{x}H {DIM}{}\x1b[0m",
            " ".repeat(aw + 1),
            fit(&title, w.saturating_sub(4 + right.width())),
            fit(&right, right.width() + 1),
            row + 1,
            " ".repeat(aw + 1),
            row + 1,
            fit(&below, w.saturating_sub(2))
        );
        Some((h.account.clone(), h.photo.clone(), title))
    }

    fn hit_title(&self, h: &Hit) -> String {
        match h.msg.as_ref().and_then(|_| self.find_chat(&h.account, &h.chat)) {
            Some(c) if !self.chats[c].title.is_empty() => self.full_title(c),
            _ if h.title.is_empty() => "a chat".into(),
            _ => h.title.clone(),
        }
    }

    /// The picked found row, large, where a chat's messages would be.
    pub fn draw_found(&mut self, out: &mut Vec<u8>, x: usize, w: usize, top: usize, end: usize) {
        let Some(h) = self.picked_hit().cloned() else { return };
        let title = self.hit_title(&h);
        let tall = 4.min(end.saturating_sub(top)) as u16;
        if w < 12 || tall < 2 {
            return;
        }
        self.draw_avatar(out, &h.account, h.photo.as_deref(), &title, (x - 1) as u16, (top - 1) as u16, tall, 0, tall);
        let (tx, tw) = (x + usize::from(self.avatar_cols(tall)) + 2, w.saturating_sub(usize::from(self.avatar_cols(tall)) + 2));
        let what = match h.kind {
            Kind::Person => "person",
            Kind::Bot => "bot",
            Kind::Group => "group",
            Kind::Channel => "channel",
            Kind::Message => "message",
            Kind::File => "file",
        };
        let _ = write!(out, "\x1b[{top};{tx}H\x1b[1m{}\x1b[0m", fit(&title, tw));
        let _ = write!(out, "\x1b[{};{tx}H{ACCENT}{}\x1b[0m", top + 1, fit(&format!("{} {what}", h.net.name()), tw));
        let mut y = top + usize::from(tall) + 1;
        let mut lines = Vec::new();
        if let Some(m) = &h.msg {
            let who = if m.mine { "you" } else { m.from.as_str() };
            let _ = write!(out, "\x1b[{};{tx}H{DIM}{}\x1b[0m", top + 2, fit(&format!("{who} · {}", crate::model::when(m.time)), tw));
            for para in m.text.lines() {
                lines.extend(wrap(para, w));
            }
        } else {
            let _ = write!(out, "\x1b[{};{tx}H{DIM}{}\x1b[0m", top + 2, fit(&h.sub, tw));
        }
        for l in lines {
            if y + 2 > end {
                break;
            }
            let _ = write!(out, "\x1b[{y};{x}H{l}");
            y += 1;
        }
        if y + 1 < end {
            let hint = if h.msg.is_some() { "enter shows it in its chat" } else { "enter opens the chat" };
            let _ = write!(out, "\x1b[{};{x}H{DIM}{}\x1b[0m", y + 1, fit(hint, w));
        }
    }
}

/// The part of a line with the words in it, when they would be cut off.
fn around(line: &str, words: &str, width: usize) -> String {
    if words.is_empty() || line.width() <= width {
        return line.to_string();
    }
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let (chars, find): (Vec<char>, Vec<char>) = (line.chars().collect(), words.chars().map(lower).collect());
    let at = chars.windows(find.len()).position(|w| w.iter().zip(&find).all(|(a, b)| lower(*a) == *b));
    match at {
        Some(i) if i + find.len() + 2 > width => {
            let from = i.saturating_sub(width / 3);
            format!("…{}", chars[from..].iter().collect::<String>())
        }
        _ => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Key;
    use crate::tests::{account, window};
    use std::io::BufRead as _;
    use std::os::unix::net::UnixStream;

    struct Rig {
        app: App,
        hub: std::io::BufReader<UnixStream>,
    }

    impl Rig {
        fn new() -> Rig {
            let (app, hub) = window(vec![account("tg", Net::Telegram), account("wa", Net::WhatsApp), account("dc", Net::Discord)]);
            hub.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            let mut r = Rig { app, hub: std::io::BufReader::new(hub) };
            r.say("tg", json!({ "ev": "chat", "id": "5", "title": "Ann", "order": 9, "last": { "id": "900", "text": "hi", "time": 900 } }));
            r.say("tg", json!({ "ev": "chat", "id": "6", "title": "Work", "order": 8, "last": { "id": "800", "text": "hi", "time": 800 } }));
            r.say("dc", json!({ "ev": "chat", "id": "g1", "title": "Annex", "order": 7, "forum": true, "channel": true }));
            r.app.settle();
            r.asked();
            r
        }

        fn say(&mut self, account: &str, body: Value) {
            self.app.on_event(crate::Event { account: account.into(), body: Some(body) });
            self.app.settle();
            self.app.follow_chat();
        }

        fn keys(&mut self, text: &str) {
            for c in text.chars() {
                self.key(Key::Char(c));
            }
        }

        fn key(&mut self, k: Key) {
            self.app.key(k);
            self.app.follow_chat();
        }

        /// What went to the helpers since the last time: (account, command).
        fn asked(&mut self) -> Vec<(String, Value)> {
            let mut out = Vec::new();
            let mut line = String::new();
            while self.hub.read_line(&mut line).is_ok_and(|n| n > 0) {
                let mut v: Value = serde_json::from_str(&line).unwrap();
                out.push((v["account"].as_str().unwrap().to_string(), v["cmd"].take()));
                line.clear();
            }
            out
        }

        /// The pause after typing is over: the id the networks were asked with.
        fn pause(&mut self) -> String {
            self.app.look.due = self.app.look.due.map(|_| Instant::now());
            self.app.look_now();
            let asked = self.asked();
            asked.iter().find(|(_, c)| c["cmd"] == "find").map_or(String::new(), |(_, c)| c["id"].as_str().unwrap().to_string())
        }

        fn rows(&self) -> Vec<String> {
            let visible = self.app.visible();
            let own = visible.iter().map(|&c| self.app.chats[c].title.clone());
            own.chain(self.app.hits_shown(&visible).iter().map(|&i| {
                let h = &self.app.look.hits[i];
                format!("{:?} {}", h.kind, h.msg.as_ref().map_or(&h.title, |m| &m.text))
            }))
            .collect()
        }

        fn screen(&mut self) -> String {
            let mut out = Vec::new();
            self.app.draw(&mut out, underlay::term::Size { cols: 120, rows: 40, cell: None });
            String::from_utf8_lossy(&out).to_string()
        }
    }

    fn message(id: &str, chat: &str, text: &str, time: i64, more: Value) -> Value {
        let mut m = json!({ "ev": "message", "chat": chat, "id": id, "from": "Ann", "text": text, "time": time });
        m.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        m
    }

    #[test]
    fn found_things_go_under_the_chats() {
        let mut r = Rig::new();
        r.keys("/a");
        assert!(r.app.look.due.is_none(), "one letter is not worth asking for");
        r.keys("nn");
        assert_eq!(r.rows(), ["Ann"], "the All tab: only the shown account's");
        let id = r.pause();
        assert_eq!(id, format!("find:{}:0", r.app.look.turn));
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "person", "chat": "1@s", "title": "Anna", "sub": "+4412" }));
        r.say("tg", message("3", "6", "ann.pdf", 50, json!({ "for": id, "in": "messages", "chat_title": "Work" })));
        r.say("tg", message("3", "6", "ann.pdf", 50, json!({ "for": id, "in": "files", "chat_title": "Work" })));
        r.say("tg", message("4", "6", "old ann", 40, json!({ "for": id, "in": "messages", "chat_title": "Work" })));
        r.say("tg", message("4", "1@s", "new ann", 60, json!({ "for": id, "in": "messages", "chat_title": "Anna" })));
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "channel", "chat": "-9", "title": "Ann News", "sub": "@annnews" }));
        // in the list already, and found again: once
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "person", "chat": "5", "title": "Ann" }));
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "channel", "chat": "-9", "title": "Ann News" }));
        // the answer to earlier words
        r.say("tg", json!({ "ev": "found", "for": "find:0:0", "kind": "bot", "chat": "8", "title": "late" }));
        let want = ["Ann", "Person Anna", "Channel Ann News", "Message new ann", "Message old ann", "File ann.pdf"];
        assert_eq!(r.rows(), want);
        assert!(r.app.look_busy());
        r.say("tg", json!({ "ev": "find_done", "for": id }));
        assert!(!r.app.look_busy());
        assert!(r.app.chats.iter().all(|c| c.messages.is_empty()), "what was found is not taken for new messages");
        let s = r.screen();
        for w in ["people", "channels", "messages", "files", "Ann News", "6 found"] {
            assert!(s.contains(w), "{w}: {s}");
        }
        // more letters: what doesn't fit goes at once, the rest is kept
        r.keys("a");
        assert_eq!(r.rows(), ["Person Anna"]);
        r.key(Key::Esc);
        assert_eq!(r.rows(), ["Ann", "Work"].map(String::from), "the shown account's own list again");
    }

    #[test]
    fn the_picked_row_stays_picked_while_others_come() {
        let mut r = Rig::new();
        r.keys("/ann");
        let id = r.pause();
        r.say("tg", message("4", "6", "ann", 40, json!({ "for": id, "in": "messages" })));
        r.key(Key::Tab);
        assert_eq!(r.app.picked_hit().unwrap().msg.as_ref().unwrap().id, "4");
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "bot", "chat": "8", "title": "annbot" }));
        r.say("wa", json!({ "ev": "chat", "id": "2@s", "title": "Joann", "order": 99 }));
        assert_eq!(r.app.picked_hit().unwrap().msg.as_ref().unwrap().id, "4");
        // a chat that is new in the list, and gone from it
        r.say("tg", json!({ "ev": "chat", "id": "5", "title": "Ann", "order": 0, "gone": true }));
        assert_eq!(r.app.picked_hit().unwrap().msg.as_ref().unwrap().id, "4");
    }

    #[test]
    fn a_found_message_opens_in_its_place_and_esc_goes_back() {
        let mut r = Rig::new();
        r.keys("/word");
        let id = r.pause();
        r.say("tg", message("40", "6", "the word", 40, json!({ "for": id, "in": "messages", "chat_title": "Work" })));
        r.key(Key::Down);
        r.key(Key::Enter);
        assert_eq!(r.app.focus, Focus::Chat);
        let ask = r.asked().pop().unwrap().1;
        assert_eq!((ask["cmd"].as_str(), ask["around"].as_str(), ask["chat"].as_str()), (Some("history"), Some("40"), Some("6")));
        let part = ask["id"].as_str().unwrap().to_string();
        for i in [39, 40, 41] {
            r.say("tg", message(&i.to_string(), "6", &format!("m{i}"), i, json!({ "for": part })));
        }
        // a new one meanwhile doesn't follow the 41st as if nothing was between
        r.say("tg", message("801", "6", "news", 801, json!({})));
        r.say("tg", json!({ "ev": "history_done", "chat": "6" }));
        r.say("tg", json!({ "ev": "history_done", "chat": "6", "for": part }));
        let c = r.app.current().unwrap();
        assert_eq!(r.app.chats[c].messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["39", "40", "41"]);
        assert_eq!(r.app.msel.as_deref(), Some("40"));
        assert!(!r.asked().iter().any(|(_, a)| a["cmd"] == "read"), "an old message seen is not all of them read");
        assert!(r.screen().contains("older part"));
        // down past the end: the next ones, and at the newest it is whole
        r.key(Key::Down);
        r.key(Key::Down);
        let ask = r.asked().pop().unwrap().1;
        assert_eq!(ask["after"], "41");
        r.say("tg", message("800", "6", "hi", 800, json!({ "for": ask["id"] })));
        r.say("tg", json!({ "ev": "chat", "id": "6", "title": "Work", "order": 8, "last": { "id": "800", "text": "hi", "time": 800 } }));
        r.say("tg", json!({ "ev": "history_done", "chat": "6", "for": ask["id"] }));
        assert!(!r.app.in_part());
        assert_eq!(r.app.msel.as_deref(), Some("41"), "the view stays where it was");
        r.key(Key::Esc);
        r.key(Key::Esc);
        assert_eq!((r.app.focus == Focus::List, r.rows()), (true, vec!["Message the word".to_string()]), "back at what was found");
        assert!(r.app.picked_hit().is_some());
    }

    #[test]
    fn whatsapp_calls_go_to_one_person() {
        let (app, hub) = window(vec![account("wa", Net::WhatsApp)]);
        hub.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut r = Rig { app, hub: std::io::BufReader::new(hub) };
        r.say("wa", json!({ "ev": "chat", "id": "1203@g.us", "title": "Family", "order": 9 }));
        r.say("wa", json!({ "ev": "chat", "id": "1555@s.whatsapp.net", "title": "Ann", "order": 8 }));
        let calls = |r: &mut Rig| r.asked().into_iter().map(|(_, c)| c).filter(|c| matches!(c["cmd"].as_str(), Some("call" | "answer" | "hangup" | "mute"))).collect::<Vec<_>>();
        r.keys("c");
        assert!(calls(&mut r).is_empty(), "no group calls");
        r.keys("jc");
        assert_eq!(calls(&mut r), [json!({ "cmd": "call", "chat": "1555@s.whatsapp.net" })]);
        let call = |state: &str, incoming: bool| {
            json!({ "ev": "call", "call": "C1", "chat": "1555@s.whatsapp.net", "who": "Ann", "incoming": incoming, "state": state,
                "people": [{ "id": "me", "me": true }, { "id": "1555@s.whatsapp.net", "name": "Ann", "me": false }] })
        };
        r.say("wa", call("active", false));
        assert!(r.screen().contains("Ann") && r.screen().contains("0:00"), "{}", r.screen());
        r.keys("Mx");
        assert_eq!(calls(&mut r), [json!({ "cmd": "mute", "on": true }), json!({ "cmd": "hangup", "call": "C1" })]);
        r.say("wa", call("ended", false));
        assert!(r.app.call.is_none());
        r.say("wa", call("ringing", true));
        r.keys("c");
        assert_eq!(calls(&mut r), [json!({ "cmd": "answer", "call": "C1" })]);
    }

    #[test]
    fn a_search_is_for_the_account_picked_with_a() {
        let (app, hub) = window(vec![account("t1", Net::Telegram), account("t2", Net::Telegram)]);
        hub.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut r = Rig { app, hub: std::io::BufReader::new(hub) };
        r.say("t1", json!({ "ev": "chat", "id": "5", "title": "News one", "order": 9 }));
        r.say("t2", json!({ "ev": "chat", "id": "6", "title": "News two", "order": 8 }));
        for (a, own) in [("t1", "News one"), ("t2", "News two")] {
            assert_eq!(r.app.tab, None, "the All tab");
            r.keys("/news");
            r.app.look.due = Some(Instant::now());
            r.asked();
            r.app.look_now();
            let asked = r.asked();
            assert_eq!(asked.iter().filter(|(_, c)| c["cmd"] == "find").map(|(a, _)| a.as_str()).collect::<Vec<_>>(), [a]);
            let id = asked[0].1["id"].as_str().unwrap().to_string();
            // the same thing twice, and a file that is among the messages too
            for _ in 0..2 {
                r.say(a, json!({ "ev": "found", "for": id, "kind": "channel", "chat": "-9", "title": "News" }));
                r.say(a, message("7", "-5", "news", 9, json!({ "for": id, "in": "messages" })));
            }
            assert_eq!(r.rows(), [own, "Channel News", "Message news"]);
            r.key(Key::Enter);
            r.key(Key::Char('A'));
            assert_eq!(r.app.look.hits.len(), 0, "what the other account found is gone");
            r.key(Key::Esc);
        }
    }

    #[test]
    fn a_channel_is_left_after_a_yes_only() {
        let mut r = Rig::new();
        r.say("tg", json!({ "ev": "chat", "id": "-9", "title": "News", "order": 99, "channel": true }));
        assert!(r.screen().contains("News"));
        r.key(Key::Char('G'));
        r.key(Key::Char('g'));
        let at = r.rows().iter().position(|t| t == "News").unwrap();
        (0..at).for_each(|_| r.key(Key::Down));
        r.asked();
        r.key(Key::Char('X'));
        r.key(Key::Char('n'));
        assert!(!r.asked().iter().any(|(_, c)| c["cmd"] == "td"), "no is no");
        r.key(Key::Char('X'));
        assert!(r.screen().contains("leave News?"));
        r.key(Key::Char('y'));
        let (a, c) = r.asked().into_iter().find(|(_, c)| c["cmd"] == "td").unwrap();
        assert_eq!((a.as_str(), &c["request"]), ("tg", &json!({ "@type": "leaveChat", "chat_id": -9 })));
        r.say("tg", json!({ "ev": "error", "for": "leave:", "text": "no" }));
        assert!(r.screen().contains("not left: no"));
        r.say("tg", json!({ "ev": "chat", "id": "-9", "title": "News", "order": 0, "gone": true }));
        assert!(!r.rows().contains(&"News".to_string()));
        // a person is not left
        r.key(Key::Char('g'));
        r.asked();
        r.key(Key::Char('X'));
        r.key(Key::Char('y'));
        assert!(!r.asked().iter().any(|(_, c)| c["cmd"] == "td"));
    }

    #[test]
    fn someone_found_opens_only_for_now() {
        let mut r = Rig::new();
        r.keys("/news");
        let id = r.pause();
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "channel", "chat": "-9", "title": "News" }));
        r.key(Key::Enter);
        r.asked();
        r.key(Key::Enter);
        assert_eq!(r.app.current().map(|c| r.app.chats[c].title.clone()).as_deref(), Some("News"));
        assert!(r.asked().iter().any(|(a, c)| a == "tg" && c["cmd"] == "history" && c["chat"] == "-9"));
        r.key(Key::Char('J'));
        assert_eq!(r.asked().pop().unwrap().1["request"]["chat_id"], -9);
        r.key(Key::Esc);
        r.key(Key::Esc);
        assert_eq!(r.rows(), ["Ann", "Work"], "it is not in the list");
        // joined: it is
        r.keys("/news");
        let id = r.pause();
        r.say("tg", json!({ "ev": "found", "for": id, "kind": "channel", "chat": "-9", "title": "News" }));
        r.key(Key::Down);
        r.key(Key::Enter);
        r.say("tg", json!({ "ev": "chat", "id": "-9", "title": "News", "order": 99, "channel": true }));
        r.key(Key::Esc);
        r.key(Key::Esc);
        assert_eq!(r.rows(), ["News", "Ann", "Work"]);
    }

    #[test]
    fn enter_asks_for_more_and_a_new_chat_is_made() {
        let mut r = Rig::new();
        r.app.switch_tab(3);
        r.keys("/bob");
        r.pause();
        assert_eq!(r.app.look_offer(), Some("Discord messages too"));
        r.key(Key::Enter);
        let asked = r.asked();
        assert_eq!(asked.iter().map(|(a, c)| (a.as_str(), c["more"].as_bool())).collect::<Vec<_>>(), [("dc", Some(true))]);
        let id = asked[0].1["id"].as_str().unwrap().to_string();
        r.say("dc", json!({ "ev": "found", "for": id, "kind": "person", "user": "3", "title": "Bob", "sub": "@bob · friend" }));
        r.key(Key::Enter);
        let (_, open) = r.asked().pop().unwrap();
        assert_eq!((open["cmd"].as_str(), open["user"].as_str()), (Some("open_person"), Some("3")));
        r.say("dc", json!({ "ev": "chat", "id": "60", "title": "Bob", "order": 1 }));
        r.say("dc", json!({ "ev": "opened", "for": open["id"], "chat": "60" }));
        assert_eq!(r.app.current().map(|c| r.app.chats[c].id.clone()).as_deref(), Some("60"));
        assert!(r.app.focus == Focus::Chat);
    }

    #[test]
    fn the_words_are_in_view() {
        assert_eq!(around("short ann", "ann", 20), "short ann");
        let long = format!("{}ПОШУК here", "слово ".repeat(20));
        let s = around(&long, "пошук", 30);
        assert!(s.starts_with('…') && fit(&s, 30).contains("ПОШУК"), "{s}");
        assert_eq!(around(&long, "absent", 30), long);
    }
}
