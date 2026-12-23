//! `chat --cli` and `chat --mcp`: reading, writing and running chats from
//! scripts and AI agents. It joins the hub as one more window does, so it uses
//! the sessions an open chat window uses (or has the hub start them).
//!
//! `COMMANDS` is the one list of what there is: the parser, the help, the
//! permissions and the MCP tools all come from it.

mod mcp;
mod policy;
mod session;
mod telegram;
mod time;

use crate::accounts::{self, net_key};
use crate::model::Net;
use policy::{Perm, Policy};
use serde_json::{Value, json};
use session::Session;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

pub use mcp::serve as mcp;

#[derive(Debug)]
pub enum Fail {
    Usage(String),
    Failed(String),
}

type Res<T> = Result<T, Fail>;

fn failed<T>(why: impl Into<String>) -> Res<T> {
    Err(Fail::Failed(why.into()))
}

fn usage<T>(why: impl Into<String>) -> Res<T> {
    Err(Fail::Usage(why.into()))
}

/// One command. `args`: the words after its name as the help shows them;
/// optional ones in [brackets], … for any number.
struct Cmd {
    name: &'static str,
    perm: Perm,
    args: &'static str,
    /// Options it takes besides the ones for output.
    flags: &'static str,
    help: &'static str,
}

const fn cmd(name: &'static str, perm: Perm, args: &'static str, flags: &'static str, help: &'static str) -> Cmd {
    Cmd { name, perm, args, flags, help }
}

use Perm::{Admin, Read as Look, Send};

/// Groups of commands: a title, and whether they are for Telegram only.
const COMMANDS: &[(&str, bool, &[Cmd])] = &[
    (
        "chats",
        false,
        &[
            cmd("accounts", Look, "", "", "id, network, name"),
            cmd("chats", Look, "ACCOUNT", "limit", "id, unread, last time, title, last text; newest first (20)"),
            cmd("unread", Look, "ACCOUNT", "limit", "the chats with unread messages"),
            cmd("find", Look, "ACCOUNT TEXT", "", "chats whose title contains TEXT"),
            cmd("history", Look, "ACCOUNT CHAT", "limit since before", "messages, oldest first (the newest 30, or all since TIME)"),
            cmd("search", Look, "ACCOUNT [CHAT] TEXT", "limit", "messages containing TEXT (the newest 30)"),
            cmd(
                "watch",
                Look,
                "ACCOUNT [CHAT]",
                "seconds after",
                "wait for new messages (60 s, at most 3600), and give them; --after MSG: also those since MSG",
            ),
            cmd("follow", Look, "ACCOUNT CHAT", "", "be told of new messages in CHAT: they come with the answers to later calls"),
            cmd("unfollow", Look, "ACCOUNT [CHAT]", "", "stop that (all chats of ACCOUNT without CHAT)"),
            cmd(
                "send",
                Send,
                "ACCOUNT CHAT TEXT",
                "reply file at silent buttons",
                "send a message (TEXT from stdin when it is -); --file sends a file, TEXT is its caption",
            ),
            cmd("read", Send, "ACCOUNT CHAT MSG", "", "mark a chat read up to a message"),
        ],
    ),
    (
        "messages",
        true,
        &[
            cmd("edit", Send, "ACCOUNT CHAT MSG TEXT", "buttons", "change a message's text or caption"),
            cmd("delete", Send, "ACCOUNT CHAT MSG…", "", "delete messages for everyone"),
            cmd("forward", Send, "ACCOUNT CHAT TO MSG…", "silent copy", "forward messages of CHAT to TO"),
            cmd("react", Send, "ACCOUNT CHAT MSG EMOJI", "", "react (EMOJI none: take it back)"),
            cmd("pin", Admin, "ACCOUNT CHAT MSG", "silent", "pin a message"),
            cmd("unpin", Admin, "ACCOUNT CHAT MSG", "", "unpin a message (MSG all: every one)"),
            cmd("link", Look, "ACCOUNT CHAT MSG", "", "a message's t.me link"),
        ],
    ),
    (
        "polls",
        true,
        &[
            cmd(
                "poll",
                Send,
                "ACCOUNT CHAT QUESTION OPTION OPTION…",
                "multi public quiz explain for silent",
                "ask a poll; --quiz N: option N is right; --for: closes after that",
            ),
            cmd("votes", Look, "ACCOUNT CHAT MSG", "voters limit", "a poll's results; --voters: who voted (public polls)"),
            cmd("vote", Send, "ACCOUNT CHAT MSG N…", "", "vote for options by number (N none: take the vote back)"),
            cmd("close-poll", Send, "ACCOUNT CHAT MSG", "", "end your poll"),
        ],
    ),
    (
        "people",
        true,
        &[
            cmd("members", Look, "ACCOUNT CHAT [NAME]", "role limit", "who is there; --role admins, bots, banned or restricted"),
            cmd("kick", Admin, "ACCOUNT CHAT USER", "", "remove; they can come back"),
            cmd("ban", Admin, "ACCOUNT CHAT USER", "for purge", "remove for good (or --for); --purge deletes all they wrote"),
            cmd("unban", Admin, "ACCOUNT CHAT USER", "", "let someone banned come back"),
            cmd("mute", Admin, "ACCOUNT CHAT USER", "for", "stop someone from writing"),
            cmd("unmute", Admin, "ACCOUNT CHAT USER", "", "let them write again"),
            cmd("promote", Admin, "ACCOUNT CHAT USER", "rights tag", "make an admin; --rights a,b (else the usual ones)"),
            cmd("demote", Admin, "ACCOUNT CHAT USER", "", "take admin rights away"),
            cmd("add", Admin, "ACCOUNT CHAT USER…", "", "add people"),
            cmd("purge", Admin, "ACCOUNT CHAT USER", "", "delete everything someone wrote there"),
            cmd("requests", Admin, "ACCOUNT CHAT [approve|decline] [USER]", "limit", "who asks to join; let in or turn down (USER all: everyone)"),
        ],
    ),
    (
        "groups and channels",
        true,
        &[
            cmd("info", Look, "ACCOUNT CHAT", "", "what is known of a chat or a person"),
            cmd(
                "set",
                Admin,
                "ACCOUNT CHAT title|about|username|slowmode|autodelete|signatures VALUE",
                "",
                "change a setting (slowmode, autodelete: a length of time or off)",
            ),
            cmd("permissions", Admin, "ACCOUNT CHAT [+NAME|-NAME|all|none]…", "", "what members may do; none locks the group"),
            cmd("invite", Admin, "ACCOUNT CHAT [list|revoke LINK]", "name for uses approve", "make an invite link, list them, or revoke one"),
            cmd("log", Admin, "ACCOUNT CHAT [TEXT]", "limit", "what admins and members did lately"),
            cmd("stats", Admin, "ACCOUNT CHAT [MSG]", "", "numbers of a channel or group (or of a post)"),
            cmd("topic", Admin, "ACCOUNT CHAT new|close|open NAME|TOPIC", "", "forum topics"),
            cmd("create", Admin, "ACCOUNT group|channel|forum TITLE", "about", "a new group or channel"),
            cmd("join", Send, "ACCOUNT @NAME|LINK", "", "join a public chat or by invite link"),
            cmd("leave", Send, "ACCOUNT CHAT", "", "leave a chat"),
        ],
    ),
    (
        "telegram",
        true,
        &[
            cmd("lookup", Look, "ACCOUNT TEXT", "limit", "public chats, channels, bots and people by name"),
            cmd("contacts", Look, "ACCOUNT [NAME]", "limit", "your contacts"),
            cmd("open", Look, "ACCOUNT LINK", "", "the message behind a t.me link"),
            cmd("td", Look, "ACCOUNT METHOD [JSON]", "", "any TDLib request that reads (get…, search…)"),
            cmd("td-do", Admin, "ACCOUNT METHOD [JSON]", "", "any other TDLib request (not accounts, passwords, money or calls)"),
        ],
    ),
    (
        "bots",
        true,
        &[
            cmd("start", Send, "ACCOUNT @BOT [PARAMETER]", "", "start a bot"),
            cmd("buttons", Look, "ACCOUNT CHAT MSG", "", "a message's buttons, numbered"),
            cmd("press", Send, "ACCOUNT CHAT MSG BUTTON", "", "press a button by number or text"),
            cmd("commands", Look, "ACCOUNT @BOT", "", "a bot's commands"),
            cmd("inline", Send, "ACCOUNT CHAT @BOT TEXT", "pick limit", "an inline bot's results; --pick N sends one"),
            cmd("answer", Send, "ACCOUNT QUERY [TEXT]", "alert", "as a bot: answer a pressed button (watch shows QUERY)"),
            cmd("bot-commands", Admin, "ACCOUNT NAME=WHAT…", "", "as a bot: set your commands"),
        ],
    ),
];

/// Options with a value, and without.
const VALUES: &[&str] = &[
    "limit", "since", "before", "after", "brief", "fields", "seconds", "reply", "file", "at", "buttons", "quiz", "explain", "for", "role", "rights", "tag",
    "name", "uses", "about", "pick",
];
const SWITCHES: &[&str] = &["json", "compact", "silent", "copy", "multi", "public", "voters", "purge", "approve", "alert"];
/// How the answer looks: for every command.
const OUTPUT: &str = "json compact brief fields";

const NOTES: &str = "\
Every command:
  --compact         short lines: the day once, message numbers, no repeated names
  --brief N         cut each text after N letters
  --json            one JSON object a line, with the fields of docs/PROTOCOL.md
  --fields a,b      only these fields of it

CHAT: an id, @name, me (your saved messages), or a chat's exact title. USER: an id or @name.
MSG: an id, or #N as --compact shows it. TIME: 2h, 3d, HH:MM, MM-DD, 'MM-DD HH:MM', YYYY-MM-DD,
'YYYY-MM-DD HH:MM' or unix seconds; --at: +2h or a time. --for: 30m, 2h, 7d.
--buttons 'Yes=yes,No=no;Site=https://…': as a bot, rows of buttons.
-- ends the options (for a TEXT that starts with --).
~/.config/underchat/agents says what is allowed and what is hidden.
Exit status: 0 done, 1 it failed (why is on stderr), 2 wrong usage.
";

fn lookup(name: &str) -> Option<(&'static Cmd, bool)> {
    COMMANDS.iter().find_map(|(_, tg, l)| l.iter().find(|c| c.name == name).map(|c| (c, *tg)))
}

fn usage_line(c: &Cmd) -> String {
    let mut l = format!("{} {}", c.name, c.args);
    for f in c.flags.split_whitespace() {
        l += &if SWITCHES.contains(&f) { format!(" [--{f}]") } else { format!(" [--{f} …]") };
    }
    l.trim_end().replace("  ", " ")
}

/// All of the help, one group of it, or one command.
fn help(of: Option<&str>) -> Res<String> {
    let mut out = String::new();
    if let Some((c, _)) = of.and_then(lookup) {
        return Ok(format!("{}\n    {}\n", usage_line(c), c.help));
    }
    let known = |t: &str| of.is_none_or(|o| t.contains(o));
    if !COMMANDS.iter().any(|(t, ..)| known(t)) {
        return usage(format!("no help on {}: groups are {}", of.unwrap_or(""), COMMANDS.iter().map(|(t, ..)| *t).collect::<Vec<_>>().join(", ")));
    }
    if of.is_none() {
        out += "usage: chat --cli COMMAND …   (chat --mcp: the same for AI agents, over MCP)\n\n";
    }
    for (title, tg, list) in COMMANDS.iter().filter(|(t, ..)| known(t)) {
        out += &format!("{title}{}\n", if *tg { " (Telegram)" } else { "" });
        for c in *list {
            out += &format!("  {}\n      {}\n", usage_line(c), c.help);
        }
        out.push('\n');
    }
    if of.is_none() {
        out += NOTES;
    }
    Ok(out)
}

pub fn run(args: Vec<String>) -> i32 {
    let done = Policy::load().and_then(|p| {
        let mut ctx = Ctx::new(p, false);
        let r = ctx.command(&args);
        for note in ctx.take_notes() {
            eprintln!("chat: {note}");
        }
        ctx.sessions.values().for_each(Session::leave);
        r
    });
    match done {
        Ok(out) => {
            // a reader that has enough (head) is no failure
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(out.as_bytes()).and_then(|()| stdout.flush());
            0
        }
        Err(Fail::Failed(why)) => {
            eprintln!("chat: {why}");
            1
        }
        Err(Fail::Usage(why)) => {
            eprintln!("chat: {why}\n(chat --cli help shows how)");
            2
        }
    }
}

// ---------------------------------------------------------------- arguments

#[derive(Default, Debug)]
struct Args {
    name: String,
    /// The words after the command's name.
    words: Vec<String>,
    values: HashMap<&'static str, String>,
    switches: Vec<&'static str>,
}

impl Args {
    fn on(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    fn number(&self, name: &str) -> Res<Option<usize>> {
        match self.get(name).map(str::parse) {
            None => Ok(None),
            Some(Ok(n)) if n > 0 => Ok(Some(n)),
            Some(_) => usage(format!("--{name} needs a number above 0")),
        }
    }

    fn word(&self, i: usize) -> &str {
        self.words.get(i).map_or("", String::as_str)
    }
}

/// How many words a command takes, from its `args` line.
fn arity(c: &Cmd) -> (usize, usize) {
    // [a|b c] is two words, both optional
    let (mut min, mut max, mut depth) = (0, 0, 0);
    for w in c.args.split_whitespace() {
        depth += w.matches('[').count();
        min += usize::from(depth == 0);
        max += 1;
        depth -= w.matches(']').count();
        if w.ends_with('…') {
            max = 1000;
        }
    }
    (min, max)
}

fn parse(args: &[String]) -> Res<(&'static Cmd, bool, Args)> {
    let Some(name) = args.first() else { return usage("no command") };
    let Some((c, tg)) = lookup(name) else { return usage(format!("unknown command {name}")) };
    let mut a = Args { name: name.clone(), ..Args::default() };
    let mut it = args[1..].iter();
    while let Some(w) = it.next() {
        if w == "--" {
            a.words.extend(it.by_ref().cloned());
            break;
        }
        let Some(flag) = w.strip_prefix("--") else {
            a.words.push(w.clone());
            continue;
        };
        if !c.flags.split_whitespace().chain(OUTPUT.split_whitespace()).any(|f| f == flag) {
            return usage(format!("{name} has no option {w}: {}", usage_line(c)));
        }
        if let Some(s) = SWITCHES.iter().find(|s| **s == flag) {
            a.switches.push(s);
        } else if let Some(v) = VALUES.iter().find(|v| **v == flag) {
            a.values.insert(v, it.next().cloned().ok_or_else(|| Fail::Usage(format!("{w} needs a value")))?);
        }
    }
    let (min, max) = arity(c);
    if a.words.len() < min {
        return usage(format!("{name} needs more: {}", usage_line(c)));
    }
    if a.words.len() > max {
        return usage(format!("{name} got too much (put a text in quotes): {}", usage_line(c)));
    }
    Ok((c, tg, a))
}

// ----------------------------------------------------------------- commands

/// What commands run in: the policy, and the sessions opened so far.
pub struct Ctx {
    policy: Policy,
    sessions: HashMap<String, Session>,
    notes: Vec<String>,
    /// For an agent: compact and brief unless asked otherwise, and no stdin.
    agent: bool,
    /// What accounts followed whose session broke, until it is there again,
    /// and when that was tried last.
    left: HashMap<String, (session::Follow, Instant)>,
}

/// So long after it failed, a session that follows chats is tried again.
const AGAIN: Duration = Duration::from_secs(30);

/// How the lines of an answer look.
struct Page<'a> {
    policy: &'a Policy,
    json: bool,
    compact: bool,
    brief: usize,
    fields: Option<Vec<String>>,
    out: String,
    /// The day, minute and sender of the line before (compact).
    last: (String, String, String),
}

impl Ctx {
    pub fn new(policy: Policy, agent: bool) -> Ctx {
        Ctx { policy, sessions: HashMap::new(), notes: Vec::new(), agent, left: HashMap::new() }
    }

    pub fn take_notes(&mut self) -> Vec<String> {
        let mut n = std::mem::take(&mut self.notes);
        self.sessions.values_mut().for_each(|s| n.append(&mut s.notes));
        n.iter().map(|n| self.policy.text(n)).collect()
    }

    pub fn command(&mut self, args: &[String]) -> Res<String> {
        if let Some("help" | "--help" | "-h") = args.first().map(String::as_str) {
            return help(args.get(1).map(String::as_str));
        }
        let (c, tg, a) = parse(args)?;
        self.policy.need(c.perm)?;
        if a.name == "accounts" {
            return self.accounts(&a);
        }
        let id = a.word(0).to_string();
        if !self.policy.account_ok(&id) {
            return failed(format!("no account {id} (accounts lists them)"));
        }
        // taken out while it works; one that failed on the way is opened anew
        self.drain();
        let mut s = match self.sessions.remove(&id) {
            Some(s) => s,
            None => self.open(&id)?,
        };
        if tg && s.account.net != Net::Telegram {
            self.sessions.insert(id, s);
            return failed(format!("{} is for Telegram accounts", a.name));
        }
        let r = self.on(&mut s, &a);
        self.sessions.insert(id, s);
        r
    }

    /// Between commands of a session that is kept.
    pub fn idle(&mut self) {
        self.drain();
        let due: Vec<String> = self.left.iter().filter(|(_, (_, at))| at.elapsed() > AGAIN).map(|(id, _)| id.clone()).collect();
        for id in due {
            if let Ok(s) = self.open(&id) {
                self.sessions.insert(id, s);
            }
        }
    }

    /// Takes in what came; sessions that broke are dropped, but not what they
    /// followed.
    fn drain(&mut self) {
        let broken: Vec<String> = self.sessions.iter_mut().filter_map(|(id, s)| s.drain().is_err().then(|| id.clone())).collect();
        for id in broken {
            if let Some(s) = self.sessions.remove(&id)
                && !s.follow.chats.is_empty()
            {
                // (tried again at the next look: an install replaces the hub)
                let at = Instant::now().checked_sub(AGAIN).unwrap_or_else(Instant::now);
                self.left.insert(id, (s.follow, at));
            }
        }
    }

    fn open(&mut self, id: &str) -> Res<Session> {
        match Session::open(id) {
            Ok(mut s) => {
                if let Some((f, _)) = self.left.remove(id) {
                    s.go_on(f)?;
                }
                Ok(s)
            }
            Err(e) => {
                if let Some(l) = self.left.get_mut(id) {
                    l.1 = Instant::now();
                }
                Err(e)
            }
        }
    }

    pub fn follows(&self) -> bool {
        !self.left.is_empty() || self.sessions.values().any(|s| !s.follow.chats.is_empty())
    }

    /// New messages of the followed chats, once: the lines, and how many.
    pub fn news(&mut self) -> Option<(String, usize)> {
        let mut sessions = std::mem::take(&mut self.sessions);
        let mut l = Page { policy: &self.policy, json: false, compact: true, brief: 400, fields: None, out: String::new(), last: Default::default() };
        let mut count = 0;
        for s in sessions.values_mut() {
            let mut news = std::mem::take(&mut s.follow.news);
            // (the user may have hidden the chat since)
            news.retain(|m| self.policy.need(Look).is_ok() && self.policy.account_ok(&s.account.id) && self.policy.chat_ok(str_of(m, "chat")));
            count += news.len();
            if news.len() > NEWS {
                l.line(&format!("({} older ones: history has them)", news.len() - NEWS));
                news.drain(..news.len() - NEWS);
            }
            for m in news {
                l.message(s, telegram::readable(m), true);
            }
        }
        let out = l.out;
        self.sessions = sessions;
        (count > 0).then_some((out, count))
    }

    fn look(&self, a: &Args) -> Res<Page<'_>> {
        let fields = a.get("fields").map(|f| f.split(',').map(|s| s.trim().to_string()).collect::<Vec<_>>());
        let json = a.on("json") || fields.is_some();
        let brief = a.number("brief")?.unwrap_or(if self.agent && !json { 400 } else { usize::MAX });
        Ok(Page { policy: &self.policy, json, compact: a.on("compact") || self.agent, brief, fields, out: String::new(), last: Default::default() })
    }

    fn accounts(&self, a: &Args) -> Res<String> {
        let mut l = self.look(a)?;
        for acc in accounts::load().into_iter().filter(|x| self.policy.account_ok(&x.id)) {
            let net = net_key(acc.net);
            l.add(
                json!({ "id": acc.id, "net": net, "name": acc.name, "user": if self.policy.text(&acc.user) == acc.user { acc.user.as_str() } else { "" } }),
                |v| format!("{}\t{net}\t{}", str_of(v, "id"), one_line(str_of(v, "name").trim())),
            );
        }
        Ok(l.out)
    }

    fn on(&mut self, s: &mut Session, a: &Args) -> Res<String> {
        let shown = |p: &Policy, c: &Value| p.chat_ok(str_of(c, "id"));
        match a.name.as_str() {
            "chats" | "unread" | "find" => {
                // (previews don't matter for finding one)
                s.all_chats(a.name != "find")?;
                let mut l = self.look(a)?;
                let text = a.word(1).to_lowercase();
                let limit = a.number("limit")?.unwrap_or(if a.name == "find" { usize::MAX } else { 20 });
                let want = |c: &&Value| match a.name.as_str() {
                    "chats" => order(c) > 0,
                    "unread" => order(c) > 0 && c["unread"].as_i64().unwrap_or(0) > 0,
                    _ => str_of(c, "title").to_lowercase().contains(&text),
                };
                for c in s.sorted().into_iter().filter(want).filter(|c| shown(&self.policy, c)).take(limit) {
                    l.chat(c);
                }
                Ok(l.out)
            }
            "history" => {
                let since = a.get("since").map(time::since_time).transpose()?;
                let limit = a.number("limit")?.unwrap_or(if since.is_some() { usize::MAX } else { 30 });
                let chat = self.chat(s, a.word(1))?;
                let before = a.get("before").map(|b| msg_id(s, b)).transpose()?;
                let read = s.history(&chat, limit, since, before)?;
                if read.is_empty() && !s.chats.contains_key(&chat) {
                    // (WhatsApp's own store just has nothing of it)
                    return failed(format!("no messages, and no chat {} in the list of {}", a.word(1), a.word(0)));
                }
                let mut l = self.look(a)?;
                read.into_iter().for_each(|m| l.message(s, m, false));
                Ok(l.out)
            }
            "search" => {
                let (chat, text) = if a.words.len() == 3 { (Some(self.chat(s, a.word(1))?), a.word(2)) } else { (None, a.word(1)) };
                if text.trim().is_empty() {
                    return usage("nothing to search for");
                }
                if chat.is_none() {
                    s.all_chats(false)?;
                }
                let found = s.search(chat.as_deref(), text, a.number("limit")?.unwrap_or(30))?;
                let mut l = self.look(a)?;
                for m in found.into_iter().filter(|m| self.policy.chat_ok(str_of(m, "chat"))) {
                    l.message(s, m, chat.is_none());
                }
                Ok(l.out)
            }
            "follow" => {
                if !self.agent {
                    return usage("follow is for chat --mcp, which stays; here: watch ACCOUNT CHAT --after MSG --seconds 3600 ends when a message comes");
                }
                let chat = self.chat(s, a.word(1))?;
                s.follow(&chat);
                Ok(format!(
                    "following {chat}: new messages come with later answers. To be woken by one while you wait, run in the background: chat --cli watch {} {chat} --seconds 3600\n",
                    a.word(0)
                ))
            }
            "unfollow" => {
                let chat = (a.words.len() == 2).then(|| self.chat(s, a.word(1))).transpose()?;
                s.follow.chats.retain(|c| chat.as_ref().is_some_and(|x| x != c));
                let mut news = std::mem::take(&mut s.follow.news);
                news.retain(|m| s.follow.has(str_of(m, "chat")));
                s.follow.news = news;
                Ok("ok\n".into())
            }
            "watch" => {
                let chat = (a.words.len() == 2).then(|| self.chat(s, a.word(1))).transpose()?;
                if let Some(after) = a.get("after") {
                    let (Some(chat), after) = (&chat, msg_id(s, after)?) else { return usage("--after needs a CHAT") };
                    let mut have = s.history(chat, 100, None, None)?;
                    // (one deleted since, or too old: all there is may be new)
                    if let Some(i) = have.iter().position(|m| str_of(m, "id") == after) {
                        have.drain(..=i);
                    } else if !have.is_empty() {
                        return failed(format!("{} is not among the newest 100 messages: history --since gives them", a.get("after").unwrap_or("")));
                    }
                    have.retain(|m| m["mine"] != true);
                    if !have.is_empty() {
                        s.follow.given(&have);
                        s.fresh.retain(|f| !have.iter().any(|m| m["id"] == f["id"]));
                        let mut l = self.look(a)?;
                        have.into_iter().for_each(|m| l.message(s, m, false));
                        return Ok(l.out);
                    }
                }
                let seconds = a.number("seconds")?.unwrap_or(60).min(3600);
                let got = watch(s, |id| self.policy.chat_ok(id) && chat.as_deref().is_none_or(|c| c == id || id.split(':').next() == Some(c)), seconds as u64)?;
                s.follow.given(&got);
                let mut l = self.look(a)?;
                for m in got.into_iter().map(telegram::readable) {
                    if m["ev"] == "bot_update" { l.add(m, telegram::update_line) } else { l.message(s, m, chat.is_none()) }
                }
                if l.out.is_empty() {
                    self.notes.push(format!("nothing new in {seconds} s"));
                    return Ok(String::new());
                }
                Ok(l.out)
            }
            "send" => {
                let mut text = a.word(2).to_string();
                if text == "-" && !self.agent {
                    text.clear();
                    std::io::stdin().read_to_string(&mut text).map_err(|e| Fail::Failed(format!("can't read the text: {e}")))?;
                    text.truncate(text.trim_end().len());
                }
                let file = a.get("file").map(|f| std::path::absolute(f).map_err(|e| Fail::Failed(format!("{f}: {e}")))).transpose()?;
                if text.trim().is_empty() && file.is_none() {
                    return failed("nothing to send: the text is empty");
                }
                let chat = self.chat(s, a.word(1))?;
                let special = a.get("at").is_some() || a.on("silent") || a.get("buttons").is_some();
                let m = if let Some(f) = file {
                    self.policy.need(Perm::Files)?;
                    if special {
                        return usage("--file goes with --reply only");
                    }
                    if !f.is_file() {
                        return failed(format!("no file {}", f.display()));
                    }
                    s.send(with_reply(s, a, json!({ "cmd": "send_file", "chat": chat, "path": f, "caption": text }))?)?
                } else if special {
                    if s.account.net != Net::Telegram {
                        return failed("--at, --silent and --buttons are for Telegram");
                    }
                    telegram::send(s, &chat, &text, a)?
                } else {
                    s.send(with_reply(s, a, json!({ "cmd": "send", "chat": chat, "text": text }))?)?
                };
                self.sent(a, m)
            }
            "read" => {
                let chat = self.chat(s, a.word(1))?;
                let m = msg_id(s, a.word(2))?;
                s.tell(json!({ "cmd": "read", "chat": chat, "message": m }));
                Ok("ok\n".into())
            }
            _ => telegram::on(self, s, a),
        }
    }

    fn sent(&self, a: &Args, m: Value) -> Res<String> {
        let mut l = self.look(a)?;
        l.add(m, |m| format!("sent {}", short_id(m)));
        Ok(l.out)
    }

    /// The id of the chat someone means: an id, @name, me, an exact title, or
    /// the short name of a WhatsApp chat.
    fn chat(&self, s: &mut Session, which: &str) -> Res<String> {
        let id = self.chat_of(s, which)?;
        if self.policy.chat_ok(&id) { Ok(id) } else { failed(format!("not allowed: the user keeps {which} from agents")) }
    }

    fn chat_of(&self, s: &mut Session, which: &str) -> Res<String> {
        let telegram = s.account.net == Net::Telegram;
        if telegram && let Some(name) = which.strip_prefix('@') {
            return Ok(telegram::public_chat(s, name)?.to_string());
        }
        if telegram && which == "me" {
            let me = s.td("getMe", json!({}))?["id"].take();
            return Ok(s.td("createPrivateChat", json!({ "user_id": me }))?["id"].to_string());
        }
        let numeric = which.trim_start_matches('-').starts_with(|c: char| c.is_ascii_digit());
        if !which.starts_with("w:") && (numeric || which.contains('@')) {
            // one that never shows up may still be right (a topic, a new
            // number): the network has the last word
            let top = which.split(':').next().unwrap_or(which).parse();
            if !s.chats.contains_key(which) && !(telegram && top.is_ok_and(|c| telegram::exists(s, c))) {
                s.know(which)?;
            }
            return Ok(which.to_string());
        }
        s.all_chats(false)?;
        if s.chats.contains_key(which) {
            return Ok(which.to_string());
        }
        let low = which.to_lowercase();
        let fits: Vec<&String> =
            s.chats.iter().filter(|(id, c)| self.policy.alias(id) == which || str_of(c, "title").to_lowercase() == low).map(|(id, _)| id).collect();
        match fits[..] {
            [id] => Ok(id.clone()),
            [] => failed(format!("no chat {which} (find looks for a part of a title)")),
            _ => failed(format!("{} chats are called {which}: use the id (find lists them)", fits.len())),
        }
    }
}

fn with_reply(s: &Session, a: &Args, mut cmd: Value) -> Res<Value> {
    if let Some(r) = a.get("reply") {
        cmd["reply_to"] = json!(msg_id(s, r)?);
    }
    Ok(cmd)
}

/// As many followed messages are given with one answer.
const NEWS: usize = 20;

/// New messages: the ones that came since the last look, else waits for one
/// (and a moment more for those right behind it).
fn watch(s: &mut Session, wanted: impl Fn(&str) -> bool, seconds: u64) -> Res<Vec<Value>> {
    let mut end = Instant::now() + Duration::from_secs(seconds);
    let mut got: Vec<Value> = Vec::new();
    loop {
        while let Some(m) = s.fresh.pop_front() {
            let bot = m["ev"] == "bot_update";
            let chat = if bot { m["update"]["chat_id"].as_i64().map_or(String::new(), |c| c.to_string()) } else { str_of(&m, "chat").to_string() };
            // (a message told again, with new votes or a link's preview, is
            // not new)
            let old = !bot && (time(&m) < s.since || got.iter().any(|g| g["id"] == m["id"] && g["chat"] == m["chat"]));
            if !old && wanted(&chat) {
                if got.is_empty() {
                    end = end.min(Instant::now() + Duration::from_millis(700));
                }
                got.push(m);
            }
        }
        if Instant::now() >= end {
            s.since = got.iter().map(time).max().map_or(s.since, |t| t.max(s.since));
            return Ok(got);
        }
        s.next(end)?;
    }
}

// ----------------------------------------------------------------- printing

impl Page<'_> {
    /// One thing of the answer: as JSON, or the line `plain` makes of it.
    fn add(&mut self, mut v: Value, plain: impl Fn(&Value) -> String) {
        self.policy.hide(&mut v);
        if self.json {
            if self.brief != usize::MAX {
                cut_texts(&mut v, self.brief);
            }
            if let (Some(f), Some(o)) = (&self.fields, v.as_object_mut()) {
                o.retain(|k, _| f.contains(k));
            }
            self.line(&v.to_string());
        } else {
            let l = plain(&v);
            self.line(&l);
        }
    }

    fn line(&mut self, l: &str) {
        self.out.push_str(l);
        self.out.push('\n');
    }

    fn chat(&mut self, c: &Value) {
        let brief = self.brief.min(if self.compact { 50 } else { 70 });
        self.add(c.clone(), |c| {
            let last = &c["last"];
            let text = cut(&one_line(str_of(last, "text")), brief);
            format!("{}\t{}\t{}\t{}\t{text}", str_of(c, "id"), c["unread"].as_i64().unwrap_or(0), time::when(time(last)), one_line(str_of(c, "title")))
        });
    }

    fn message(&mut self, s: &Session, m: Value, with_chat: bool) {
        let place = if with_chat {
            let id = str_of(&m, "chat");
            format!("{} ({}) ", one_line(s.chats.get(id).map_or("", |c| str_of(c, "title"))), self.policy.alias(id))
        } else {
            String::new()
        };
        if self.json {
            return self.add(m, |_| String::new());
        }
        let file = s.file_of(&m["media"]);
        let mut m = m;
        self.policy.hide(&mut m);
        let who = if m["mine"] == true { "me" } else { Some(str_of(&m, "from")).filter(|f| !f.is_empty()).unwrap_or("?") };
        let words = cut(&one_line(&words(&m, file)), self.brief);
        let (t, who) = (time(&m), one_line(who));
        if !self.compact {
            return self.line(&format!("[{}] {place}{who}: {words}", time::when(t)));
        }
        let (day, clock, who) = (time::day(t), time::clock(t), format!("{place}{who}"));
        if self.last.0 != day {
            self.line(&day);
            self.last = (day.clone(), String::new(), String::new());
        }
        let mut l = if self.last.1 == clock { String::new() } else { format!("{clock} ") };
        if self.last.2 != who {
            l += &format!("{who} ");
        }
        self.last = (day, clock, who);
        let answers = Some(str_of(&m, "reply_to")).filter(|r| !r.is_empty()).map_or(String::new(), |r| format!(" ↩{}", short(r)));
        let marks: Vec<String> =
            m["reactions"].as_array().into_iter().flatten().map(|r| format!("{}{}", str_of(r, "emoji").split(':').next().unwrap_or(""), r["count"])).collect();
        let marks = if marks.is_empty() { String::new() } else { format!(" {{{}}}", marks.join(" ")) };
        self.line(&format!("{l}{}{answers}: {words}{marks}", short_id(&m)));
    }
}

/// The text (or caption), what kind of media, and its file when it is here.
fn words(m: &Value, file: Option<String>) -> String {
    let mut parts = Vec::new();
    let (md, text) = (&m["media"], str_of(m, "text"));
    // a helper's own label may say the kind already
    if md.is_object() && !text.starts_with("[view once") {
        parts.push(format!("[{}]", md["kind"].as_str().unwrap_or("media")));
    }
    if !text.is_empty() {
        parts.push(text.to_string());
    }
    if m["poll"].is_object() {
        let options: Vec<String> = m["poll"]["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| format!("{} {}", str_of(o, "text"), o["votes"]).trim_end_matches(" 0").to_string())
            .collect();
        parts.push(format!("[poll] {} ({})", str_of(&m["poll"], "question"), options.join(" / ")));
    }
    let buttons: Vec<&str> =
        m["buttons"].as_array().into_iter().flatten().flat_map(|r| r.as_array().into_iter().flatten()).map(|b| str_of(b, "text")).collect();
    if !buttons.is_empty() {
        parts.push(format!("[buttons: {}]", buttons.join(" | ")));
    }
    if let Some(p) = file {
        parts.push(format!("<{p}>"));
    }
    parts.join(" ")
}

fn cut(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…(+{})", &s[..i], s[i..].chars().count()),
        None => s.to_string(),
    }
}

fn cut_texts(v: &mut Value, n: usize) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                match x {
                    Value::String(s) if matches!(k.as_str(), "text" | "quote") => *s = cut(s, n),
                    _ => cut_texts(x, n),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| cut_texts(x, n)),
        _ => {}
    }
}

/// Telegram numbers its messages in steps of 2^20: #N is the N-th.
const STEP: i64 = 1 << 20;

fn short(id: &str) -> String {
    match id.parse::<i64>() {
        Ok(n) if n > 0 && n % STEP == 0 => format!("#{}", n / STEP),
        _ => id.to_string(),
    }
}

fn short_id(m: &Value) -> String {
    short(str_of(m, "id"))
}

fn msg_id(s: &Session, w: &str) -> Res<String> {
    match w.strip_prefix('#') {
        None if w.is_empty() => usage("no message id"),
        None => Ok(w.to_string()),
        Some(n) if s.account.net == Net::Telegram => match n.parse::<i64>() {
            Ok(n) if n > 0 && n < i64::MAX / STEP => Ok((n * STEP).to_string()),
            _ => usage(format!("{w} is no message number")),
        },
        Some(n) => Ok(n.to_string()),
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn order(c: &Value) -> i64 {
    // (Telegram's are beyond what a float holds: integers or text)
    c["order"].as_i64().or_else(|| c["order"].as_str()?.parse().ok()).unwrap_or(0)
}

fn time(m: &Value) -> i64 {
    m["time"].as_i64().unwrap_or(0)
}

fn one_line(s: &str) -> String {
    s.replace('\n', " ↵ ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn what_is_sent_is_never_taken_for_an_option() {
        let words = |s: &[&str]| parse(&args(s)).ok().map(|(_, _, a)| (a.words[2].clone(), a.on("json")));
        assert_eq!(words(&["send", "a", "-100", "-", "--json"]), Some(("-".into(), true)));
        assert_eq!(words(&["send", "a", "c", "--", "--json"]), Some(("--json".into(), false)));
        for bad in [
            &["send", "a", "c", "two", "words"][..],
            &["send", "a", "c", "hi", "--limit", "3"],
            &["find", "a", "x", "--limit", "3"],
            &["history", "a", "c", "--nope"],
            &["history", "a", "c", "--limit"],
            &["dance"],
            &[],
        ] {
            assert!(matches!(parse(&args(bad)), Err(Fail::Usage(_))), "{bad:?}");
        }
    }

    #[test]
    fn the_list_of_commands_holds_together() {
        let all: Vec<&Cmd> = COMMANDS.iter().flat_map(|(_, _, l)| l.iter()).collect();
        for (i, c) in all.iter().enumerate() {
            assert!(all[..i].iter().all(|x| x.name != c.name), "{} is there twice", c.name);
            for f in c.flags.split_whitespace().chain(OUTPUT.split_whitespace()) {
                assert!(VALUES.contains(&f) != SWITCHES.contains(&f), "{}: --{f}", c.name);
            }
        }
        let n = |name: &str| arity(lookup(name).unwrap().0);
        assert_eq!((n("accounts"), n("search"), n("send")), ((0, 0), (2, 3), (3, 3)));
        assert_eq!((n("poll"), n("invite"), n("set"), n("requests")), ((5, 1000), (2, 4), (4, 4), (2, 4)));
        assert!(help(None).is_ok() && help(Some("polls")).is_ok() && help(Some("ban")).is_ok() && help(Some("nothing")).is_err());
    }

    #[test]
    fn message_numbers_are_short() {
        assert_eq!((short("260046848").as_str(), short("250").as_str(), short("3EB0").as_str()), ("#248", "250", "3EB0"));
        assert_eq!(cut("Привіт усім", 6), "Привіт…(+5)");
    }
}
