//! chat: Telegram, WhatsApp, Discord, Reddit and Viber in one terminal window.
//! Looks like yt/mcli; pictures will come through underlay.

mod accounts;
mod cli;
mod config;
mod devices;
mod emoji;
mod emojipic;
mod helper;
mod hub;
mod input;
mod letters;
mod login;
mod look;
mod model;
mod notify;
mod pics;
mod player;
mod probe;
mod text;
mod tiles;
mod ui;
mod wake;

use crate::text::Cols;
use accounts::{Account, State};
use config::Voice;
use helper::Event;
use input::{Key, Mouse};
use login::{Action, Login, Step};
use model::{Chat, History, Message, Net};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use text::{fit, wrap};
use ui::{ACCENT, DIM, INPUT_BG, SELECT_BG};
use underlay::term;

/// Chats above and below the selected one whose messages are asked ahead.
const PREFETCH_CHATS: usize = 3;
/// Newest messages of a loaded chat whose pictures are fetched ahead.
const PREFETCH_MESSAGES: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Focus {
    /// The chat list (yt's list view).
    List,
    /// An open chat: scrolling, pictures (yt's video view).
    Chat,
    /// Writing a message.
    Input,
}

/// Where things were drawn, for mouse clicks.
#[derive(Default)]
struct Hits {
    /// Tab bar: (first column, past the last) of each tab, on row 1.
    tabs: Vec<(usize, usize)>,
    /// Chat list rows: (row, index into `visible()`), two rows each.
    rows: Vec<(usize, usize)>,
    /// The list's width; the history starts right of it.
    list_w: usize,
    /// Quote lines on screen: (row, the answering message's index).
    quotes: Vec<(usize, usize)>,
    /// Reaction chips on screen: (row, first column, past the last, message
    /// id, emoji); a click puts the same one on (or takes yours back).
    reactions: Vec<(usize, usize, usize, String, String)>,
    /// Poll options on screen: (row, message id, option index).
    polls: Vec<(usize, String, usize)>,
    /// Bot buttons on screen: (row, first column, past the last, message id,
    /// row, column).
    buttons: Vec<(usize, usize, usize, String, usize, usize)>,
    /// The bot's keyboard over the input: (row, first column, past the last, text).
    kb: Vec<(usize, usize, usize, String)>,
}

enum Screen {
    Chats,
    /// Selected row, and whether `d` was pressed once.
    Accounts(usize, bool),
    Login(Login),
}

/// A sticker or GIF in the picker.
#[derive(Clone, Debug)]
struct PickItem {
    /// The file id to send.
    send: String,
    gif: bool,
    w: u32,
    h: u32,
    duration: u32,
    emoji: String,
    media: model::Media,
}

/// One account's stickers and GIFs: sections in order (recent,
/// favourites, GIFs, then the installed sets), each with its items once
/// the helper has sent them.
struct StickerLib {
    sections: Vec<(String, String, Option<Vec<PickItem>>)>,
    asked_sets: HashSet<String>,
    /// Recent and favourite stickers as the helper sent them: shown
    /// together on the first page (recent first).
    recent: Option<Vec<PickItem>>,
    favorite: Option<Vec<PickItem>>,
}

impl Default for StickerLib {
    fn default() -> StickerLib {
        let s = |k: &str, t: &str| (k.to_string(), t.to_string(), None);
        StickerLib {
            sections: vec![s("emoji", "emoji"), s("recent", "recent & favourites"), s("gifs", "GIFs")],
            asked_sets: HashSet::new(),
            recent: None,
            favorite: None,
        }
    }
}

impl StickerLib {
    /// The first page: recent, then the favourites not among them.
    fn merge_recent(&mut self) {
        if self.recent.is_none() && self.favorite.is_none() {
            return;
        }
        let mut all: Vec<PickItem> = self.recent.clone().unwrap_or_default();
        for f in self.favorite.iter().flatten() {
            if !all.iter().any(|a| a.send == f.send) {
                all.push(f.clone());
            }
        }
        if let Some(sec) = self.sections.iter_mut().find(|s| s.0 == "recent") {
            sec.2 = Some(all);
        }
    }
}

/// The sticker and GIF picker over the chat it sends to.
struct Picker {
    account: String,
    chat: String,
    section: usize,
    sel: usize,
    /// Searching GIFs: the words typed after `/` (None: not searching).
    search: Option<String>,
}

/// The video, round video, voice or audio message the viewer plays.
struct Playing {
    account: String,
    msg: String,
    pb: Option<player::Playback>,
    /// What ffprobe found: size, frames a second, sound or not, seconds.
    probe: Option<Probe>,
    /// The newest frame and how many came before it (its version).
    frame: Option<player::Frame>,
    version: u32,
    /// The frame drawn last: its version, the drawing, fine or not.
    drawn: Option<(u32, underlay::Frame, bool)>,
    /// The circle a round video is cut to, for a layer of this size.
    mask: Option<((u32, u32), Vec<u8>)>,
    /// Played to the end (space plays it again); seconds shown then.
    ended: bool,
    error: Option<String>,
    /// Where the clock was when last seen (for the bar after the end).
    at: f64,
}

#[derive(Clone, Copy, Debug)]
struct Probe {
    w: u32,
    h: u32,
    fps: f64,
    sound: bool,
    video: bool,
    duration: f64,
}

/// What ffprobe says about a local media file.
fn probe_media(path: &str) -> Option<Probe> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,width,height,avg_frame_rate:format=duration", "-of", "json"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let streams = v["streams"].as_array()?;
    let pic = streams.iter().find(|s| s["codec_type"] == "video");
    let rate = pic.and_then(|s| s["avg_frame_rate"].as_str()).and_then(|r| {
        let (n, d) = r.split_once('/')?;
        let (n, d) = (n.parse::<f64>().ok()?, d.parse::<f64>().ok()?);
        (n > 0.0 && d > 0.0).then_some(n / d)
    });
    Some(Probe {
        w: pic.and_then(|s| s["width"].as_u64()).unwrap_or(0) as u32,
        h: pic.and_then(|s| s["height"].as_u64()).unwrap_or(0) as u32,
        fps: rate.unwrap_or(30.0).clamp(1.0, 60.0),
        sound: streams.iter().any(|s| s["codec_type"] == "audio"),
        // a cover picture in an audio file is a "video" stream of one frame
        video: pic.is_some() && rate.is_some_and(|r| r < 1000.0),
        duration: v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0),
    })
}

/// The line under a playing video or voice message.
#[derive(Default)]
struct PlayStatus {
    at: f64,
    duration: f64,
    paused: bool,
    ended: bool,
    note: Option<String>,
}

impl PlayStatus {
    /// `▶ 0:05 ━━━━━━──────── 0:12`, `bar` cells of bar.
    fn bar(&self, bar: usize) -> String {
        if let Some(n) = &self.note {
            return format!("{DIM}{n}\x1b[0m");
        }
        let icon = if self.ended {
            "↺"
        } else if self.paused {
            "⏸"
        } else {
            "▶"
        };
        let part = if self.duration > 0.0 { (self.at / self.duration).clamp(0.0, 1.0) } else { 0.0 };
        let done = (part * bar as f64).round() as usize;
        let hint = if self.ended { "  space plays again" } else { "" };
        format!(
            "{ACCENT}{icon}\x1b[0m {} {ACCENT}{}{DIM}{}\x1b[0m {}{DIM}{hint}\x1b[0m",
            clock_text(self.at),
            "━".repeat(done),
            "─".repeat(bar - done),
            clock_text(self.duration)
        )
    }
}

/// Someone doing something in a chat: (user, name, action, since).
type Doing = (String, String, String, Instant);

/// What someone is doing, as a line: "Ann is typing…".
fn action_text(name: &str, action: &str) -> String {
    let doing = match action {
        "typing" => "typing",
        "voice" => "recording a voice message",
        "round" => "recording a video message",
        "video" => "sending a video",
        "photo" => "sending a photo",
        "file" => "sending a file",
        "sticker" => "choosing a sticker",
        "location" => "choosing a location",
        "contact" => "choosing a contact",
        "game" => "playing a game",
        other => other,
    };
    if name.is_empty() { format!("{doing}…") } else { format!("{name} is {doing}…") }
}

/// "online", "last seen 14:05", "last seen recently"…
fn presence_text(state: &str, was: i64) -> String {
    match state {
        "online" => "online".into(),
        "offline" if was > 0 => format!("last seen {}", model::when(was)),
        "recently" => "last seen recently".into(),
        "week" => "last seen within a week".into(),
        "month" => "last seen within a month".into(),
        _ => "last seen a long time ago".into(),
    }
}

const ONLINE: &str = "\x1b[38;2;90;210;120m";

/// Your reaction: highlighted like a picked item.
const REACT_MINE: &str = "\x1b[1;38;2;255;255;255;48;2;120;44;52m";
/// Others' reactions: a quiet box.
const REACT_OTHER: &str = "\x1b[38;2;190;190;200;48;2;44;44;52m";

/// A message's reactions as chips: "👍 3", yours highlighted. A custom
/// emoji leaves `pic_w` blank columns for its picture: (text, width, the
/// custom emoji id).
fn reaction_chips(rs: &[model::Reaction], pic_w: usize) -> Vec<(String, usize, Option<String>)> {
    rs.iter()
        .map(|r| {
            let custom = r.emoji.strip_prefix("custom:").map(str::to_string);
            let e = match r.emoji.as_str() {
                _ if custom.is_some() => " ".repeat(pic_w),
                "custom" => "✱".to_string(),
                "paid" => "⭐".to_string(),
                e => text::as_emoji(e),
            };
            let plain = format!(" {e} {} ", r.count);
            let w = plain.width();
            let shown = if r.mine { format!("{REACT_MINE}{plain}\x1b[0m") } else { format!("{REACT_OTHER}{plain}\x1b[0m") };
            (shown, w, custom)
        })
        .collect()
}

/// Chips across lines of `w` columns, a space between them; and where each
/// custom emoji's picture goes: (line, column, id).
fn wrap_chips(chips: &[(String, usize, Option<String>)], w: usize) -> (Vec<String>, Vec<(usize, usize, String)>) {
    let mut out = vec![String::new()];
    let mut pics = Vec::new();
    let mut used = 0;
    for (s, cw, custom) in chips {
        if used > 0 && used + 1 + cw > w {
            out.push(String::new());
            used = 0;
        }
        let line = out.last_mut().expect("one line at least");
        if used > 0 {
            line.push(' ');
            used += 1;
        }
        line.push_str(s);
        if let Some(id) = custom {
            pics.push((out.len() - 1, used + 1, id.clone()));
        }
        used += cw;
    }
    (out, pics)
}

/// A helper's reactions list.
fn reactions_of(v: &Value) -> Vec<model::Reaction> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some(model::Reaction {
                emoji: r["emoji"].as_str()?.to_string(),
                count: r["count"].as_u64().unwrap_or(0) as u32,
                mine: r["mine"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// Reactions to offer before the chat's own list arrives (Telegram's
/// usual ones).
const REACTIONS: [&str; 16] = ["👍", "❤", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "😢", "🎉", "🤩", "🙏", "👌", "💯", "👎"];

/// The reaction bar (`e`) for one message.
struct Reacting {
    msg: String,
    /// None yet: Reddit's own are only known from its helper.
    choices: Vec<String>,
    sel: usize,
    /// The network has reactions of its own, and only those.
    own: bool,
}

/// A helper's media object (messages, picker items).
fn media_of(m: &Value) -> Option<model::Media> {
    m.is_object().then(|| model::Media {
        kind: m["kind"].as_str().unwrap_or("photo").to_string(),
        file: m["file"].as_str().unwrap_or("").to_string(),
        w: m["w"].as_u64().unwrap_or(0) as u32,
        h: m["h"].as_u64().unwrap_or(0) as u32,
        anim: m["anim"]["file"].as_str().map(|f| (f.to_string(), m["anim"]["format"].as_str().unwrap_or("").to_string())),
        play: m["play"]["file"].as_str().map(|f| model::Play {
            file: f.to_string(),
            duration: m["play"]["duration"].as_u64().unwrap_or(0) as u32,
            size: m["play"]["size"].as_u64().unwrap_or(0),
        }),
    })
}

/// 83 s as "1:23".
fn clock_text(s: f64) -> String {
    let s = s.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// A voice call, as the helper reports it.
struct Call {
    account: String,
    id: String,
    chat: String,
    who: String,
    incoming: bool,
    /// ringing | calling | connecting | active
    state: String,
    muted: bool,
    since: Option<Instant>,
    /// Four emoji both sides see: the same ones mean nobody is in between.
    emojis: String,
    /// Sound off: hear nothing (and send nothing).
    deaf: bool,
    /// Who is in it (us too), as the helper last said.
    people: Vec<CallPerson>,
    /// Video: the frame files (theirs, ours), what we send (camera | screen
    /// | test | off) and whether theirs comes (active | paused | inactive).
    video_them: Option<String>,
    video_me: Option<String>,
    my_video: String,
    their_video: String,
    /// Discord: everyone's video in the call (user, frame file, a screen?),
    /// and whose screen we watch.
    videos: Vec<(String, String, bool)>,
    watching: String,
}

/// A call's video frames as the engine leaves them in its frame file, and
/// the newest one read.
#[derive(Default)]
struct Feed {
    seq: u64,
    data: Vec<u8>,
    size: (u32, u32),
    version: u64,
    drawn: Option<(u64, (u16, u16), underlay::Frame, bool)>,
}

impl Feed {
    /// The file's newest frame, when it moved on: true then.
    fn read(&mut self, path: &str) -> bool {
        use std::os::unix::fs::FileExt;
        let Ok(f) = std::fs::File::open(path) else { return false };
        let mut h = [0u8; 32];
        if f.read_exact_at(&mut h, 0).is_err() || &h[..4] != b"UCV1" {
            return false;
        }
        let seq = u64::from_le_bytes(h[8..16].try_into().unwrap_or_default());
        let (w, hh) = (u32::from_le_bytes(h[16..20].try_into().unwrap_or_default()), u32::from_le_bytes(h[20..24].try_into().unwrap_or_default()));
        if seq == self.seq || w == 0 || hh == 0 || w > 4096 || hh > 4096 {
            return false;
        }
        let len = (w as usize) * (hh as usize) * 3 / 2;
        let mut data = vec![0u8; len];
        if f.read_exact_at(&mut data, 32).is_err() {
            return false;
        }
        self.seq = seq;
        self.data = data;
        self.size = (w, hh);
        self.version += 1;
        true
    }
}

/// Someone in a call.
#[derive(Clone)]
struct CallPerson {
    id: String,
    name: String,
    avatar: Option<String>,
    me: bool,
    mic_off: bool,
    sound_off: bool,
    speaking: bool,
    /// Discord: sharing their screen, their camera on.
    streaming: bool,
    camera: bool,
}

/// Someone who can be mentioned with @.
#[derive(Clone)]
struct Suggest {
    id: String,
    name: String,
    username: Option<String>,
}

/// The @ list under the cursor: where the @ is, the letters after it, who
/// matches.
struct MentionPick {
    account: String,
    chat: String,
    at: usize,
    query: String,
    people: Vec<Suggest>,
    sel: usize,
}

/// Three seconds of our voice, for keeping only it in calls.
fn voice_sample() -> std::path::PathBuf {
    accounts::data_dir().join("my-voice")
}

/// Picking the call's microphone or output.
struct DevPick {
    input: bool,
    list: Vec<devices::Device>,
    sel: usize,
}

/// What was being written in a chat, kept while another one is open.
#[derive(Default)]
struct Unsent {
    draft: String,
    reply: Option<String>,
    attach: Option<std::path::PathBuf>,
    editing: Option<String>,
    mentions: Vec<(String, String)>,
    aside: String,
}

/// A search in the open chat (`/`).
struct Find {
    text: text::Draft,
    /// Still being typed.
    typing: bool,
    /// Loads of older messages made for it, while it looks further back.
    looking: Option<u8>,
}

struct App {
    chats: Vec<Chat>,
    /// Chats came or changed since the list was sorted: the chat that was
    /// selected then (account, id). Sorting once for a run of them, not for
    /// each: hundreds come at the start.
    unsorted: Option<Option<look::Row>>,
    /// The network whose chats the list shows (None: all of them).
    tab: Option<Net>,
    /// Index into `visible()`.
    sel: usize,
    focus: Focus,
    draft: text::Draft,
    /// The chat the line belongs to (account, id), and the other chats' lines.
    writing_in: Option<(String, String)>,
    unsent: HashMap<(String, String), Unsent>,
    /// The terminal's window has the keyboard (true where the terminal
    /// doesn't tell): messages are only read then.
    focused: bool,
    /// The line as it was before `E` or `f` took its place.
    aside: String,
    /// Lines scrolled up from the bottom of the history.
    scroll: usize,
    /// Scrolled up: the lowest line on the screen as (chat, message, line in
    /// it) and the scroll it was at, so what is read stays put when messages
    /// come, change or go below it.
    held: Option<(String, String, usize, usize)>,
    quit: bool,
    screen: Screen,
    accounts: Vec<Account>,
    /// Accounts whose helper the hub runs for this window.
    helpers: HashMap<String, hub::Remote>,
    hub: hub::Hub,
    /// Where hub events go (kept to reconnect).
    tx: Sender<Event>,
    /// Login methods each account's helper offered last.
    methods: HashMap<String, Vec<String>>,
    status: Option<(String, Instant)>,
    /// Downloaded files: (account, file id) → path; and the ones asked for.
    files: HashMap<(String, String), String>,
    asked: HashSet<(String, String)>,
    pics: pics::Pics,
    /// Kitty pictures when the terminal shows them, else text drawings.
    tiles: Option<tiles::Tiles>,
    /// Cell size in pixels.
    cell: (u16, u16),
    /// Picture style and ASCII size, kept between runs.
    config: config::Config,
    /// `/` search: the text being typed (Some while typing) and the filter.
    search: Option<String>,
    filter: String,
    /// What the networks found for it.
    look: look::Look,
    /// The chat opened from what was found: it is the current one while it
    /// is open, and the list stays at what was found.
    opened: Option<(String, String)>,
    /// The found message to show when the part of the chat around it comes.
    seek: Option<String>,
    /// `?` help page open, and the line it starts at.
    help: Option<usize>,
    /// The picture viewer: the message (of the open chat) shown over 90 %
    /// of the window.
    viewer: Option<String>,
    /// While drawing what is under the viewer: leave pictures out.
    no_pics: bool,
    /// What the viewer plays (video, round video, voice, audio).
    playing: Option<Playing>,
    picker: Option<Picker>,
    reacting: Option<Reacting>,
    /// Custom emoji (reactions) as stickers, by (account, id).
    custom_emoji: HashMap<(String, String), model::Media>,
    /// Looking for an answered message in older history: (account, chat, id, loads).
    jump: Option<(String, String, String, u8)>,
    /// `/` in an open chat, and the links of a message to pick one from.
    find: Option<Find>,
    /// The first message that was new when the open chat was opened: a line
    /// above it, and `u` goes there.
    new_from: Option<String>,
    links: Option<(Vec<String>, usize)>,
    /// Online state by (account, user id): ("online"|"offline"|"recently"|
    /// "week"|"month"|"long", last seen). A private chat's id is the user's.
    presence: HashMap<(String, String), (String, i64)>,
    /// Who is typing, recording… by (account, chat): (user, name, action, since).
    actions: HashMap<(String, String), Vec<Doing>>,
    /// The message `E` is changing (enter sends the new text).
    editing: Option<String>,
    /// The message `D` asked about: D or y deletes it.
    confirm_delete: Option<String>,
    /// The chat `X` asks about before it is left: account, chat.
    confirm_leave: Option<(String, String)>,
    /// The voice call going on (one at a time).
    call: Option<Call>,
    /// Ring the terminal's bell with the next frame.
    bell: bool,
    notes: notify::Notifier,
    /// What the hub was last told is looked at here: account, chat, keyboard.
    looking: Option<(String, String, bool)>,
    /// The call's video frame files, read: by path.
    feeds: HashMap<String, Feed>,
    /// How far up the open chat's history can scroll (lines), from the last
    /// drawing: the top of what is loaded.
    hist_max: usize,
    /// The call view (people, mic, sound, devices) is open.
    call_view: bool,
    dev_pick: Option<DevPick>,
    /// Sound device descriptions by name (from the last listing).
    dev_desc: HashMap<String, String>,
    /// Emoji whose pictures are being made (or were).
    emoji_asked: HashSet<String>,
    /// `p`: a bot button being picked: (message, index among its buttons).
    button_pick: Option<(String, usize)>,
    /// Tab on an empty line: the bot keyboard's key being picked.
    kb_sel: Option<usize>,
    /// Bots' commands by (account, chat): (command, what it does).
    bot_commands: HashMap<(String, String), Vec<(String, String)>>,
    /// Discord chats whose preview line was asked for (once each).
    asked_preview: HashSet<(String, String)>,
    /// The picker's page last time, by account.
    picker_last: HashMap<String, usize>,
    /// Emoji used lately, newest first: the emoji page starts with them.
    recent_emoji: Vec<String>,
    /// The last chat with messages the history pane showed: it stays there
    /// while the list's cursor is on a group or server row (no messages of
    /// its own), until a topic or chat is opened.
    last_shown: Option<(String, String)>,
    /// The @ list while writing.
    mention: Option<MentionPick>,
    /// The @ dismissed with esc (its place), until the word changes.
    mention_off: Option<usize>,
    /// The people picked with @ in the line: (text put in, their id).
    mentions_used: Vec<(String, String)>,
    /// An inline bot asked (account, chat): its results open the picker.
    inline_wait: Option<(String, String)>,
    /// Inline bots' hints by (account, bot): Some("Search Images"), None =
    /// not an inline bot; missing = asked, no answer yet.
    inline_hints: HashMap<(String, String), Option<String>>,
    /// The inline results in the picker: (account, chat, bot, query, next
    /// page's offset, asked for it already).
    inline_more: Option<(String, String, String, String, String, bool)>,
    /// Who is in a chat's call / voice channel now, and whether a call is
    /// going on there, by (account, chat).
    voice_here: HashMap<(String, String), (bool, Vec<CallPerson>)>,
    stickers: HashMap<String, StickerLib>,
    /// While drawing the picker: animations stand still (only the picked one moves).
    freeze_anim: bool,
    volume: f32,
    muted_from: Option<f32>,
    /// The message picked with ↑↓ in an open chat (its id).
    msel: Option<String>,
    /// Writing an answer to this message (its id).
    reply: Option<String>,
    /// A file to send with the next message (its text is the caption), and
    /// whether the input line is asking for a file's path.
    attach: Option<std::path::PathBuf>,
    picking_file: bool,
    /// An animation was drawn: redraw soon for its next frame. And the clock
    /// animations play by.
    animating: bool,
    clock: Instant,
    /// The shortest frame time of the animations drawn last.
    anim_delay: u64,
    /// Replied-to messages asked for: (account, chat, message).
    asked_ctx: HashSet<(String, String, String)>,
    hits: Hits,
    /// Chats whose topics / threads are shown under them: (account, chat).
    expanded: HashSet<(String, String)>,
}

/// How long a word in the bottom line stays, "typing…" without a new sign of
/// it, and between two givings-back of freed memory.
/// What a call's notification is known by, in place of a chat.
const CALL_NOTE: &str = "call";
const STATUS_TIME: Duration = Duration::from_secs(8);
const ACTION_TIME: Duration = Duration::from_secs(6);
const TRIM_TIME: Duration = Duration::from_secs(30);

impl App {
    fn new(
        accounts: Vec<Account>,
        config: config::Config,
        hub: hub::Hub,
        tx: Sender<Event>,
        transfer: Option<underlay::kitty::Transfer>,
        cell: (u16, u16),
    ) -> App {
        let screen = if accounts.is_empty() { Screen::Accounts(0, false) } else { Screen::Chats };
        let to = tx.clone();
        let notes = notify::Notifier::new(move |(account, chat)| {
            let _ = to.send(Event { account, body: Some(json!({ "ev": "notify_clicked", "chat": chat })) });
            wake::wake();
        });
        App {
            chats: Vec::new(),
            unsorted: None,
            tab: None,
            sel: 0,
            focus: Focus::List,
            draft: text::Draft::default(),
            writing_in: None,
            unsent: HashMap::new(),
            focused: true,
            aside: String::new(),
            scroll: 0,
            held: None,
            quit: false,
            screen,
            accounts,
            helpers: HashMap::new(),
            hub,
            tx,
            methods: HashMap::new(),
            expanded: HashSet::new(),
            status: None,
            files: HashMap::new(),
            asked: HashSet::new(),
            pics: pics::Pics::new(),
            tiles: transfer.map(tiles::Tiles::new),
            cell,
            config,
            search: None,
            filter: String::new(),
            look: look::Look::default(),
            opened: None,
            seek: None,
            help: None,
            viewer: None,
            no_pics: false,
            playing: None,
            picker: None,
            editing: None,
            reacting: None,
            custom_emoji: HashMap::new(),
            jump: None,
            find: None,
            new_from: None,
            links: None,
            presence: HashMap::new(),
            actions: HashMap::new(),
            confirm_delete: None,
            confirm_leave: None,
            call: None,
            bell: false,
            notes,
            looking: None,
            feeds: HashMap::new(),
            hist_max: usize::MAX,
            call_view: false,
            dev_pick: None,
            dev_desc: HashMap::new(),
            voice_here: HashMap::new(),
            last_shown: None,
            recent_emoji: Vec::new(),
            picker_last: HashMap::new(),
            asked_preview: HashSet::new(),
            button_pick: None,
            kb_sel: None,
            bot_commands: HashMap::new(),
            emoji_asked: HashSet::new(),
            mention: None,
            mention_off: None,
            mentions_used: Vec::new(),
            inline_wait: None,
            inline_hints: HashMap::new(),
            inline_more: None,
            stickers: HashMap::new(),
            freeze_anim: false,
            volume: 1.0,
            muted_from: None,
            msel: None,
            animating: false,
            clock: Instant::now(),
            anim_delay: 1000,
            reply: None,
            attach: None,
            picking_file: false,
            asked_ctx: HashSet::new(),
            hits: Hits::default(),
        }
    }

    /// The tabs: all, then the networks; Reddit and Viber have one once
    /// there is an account.
    fn tabs(&self) -> Vec<Option<Net>> {
        let shown = |n: &Net| !matches!(n, Net::Reddit | Net::Viber) || self.accounts.iter().any(|a| a.net == *n);
        std::iter::once(None).chain(Net::ALL.into_iter().filter(shown).map(Some)).collect()
    }

    /// The tab `by` places further.
    fn next_tab(&mut self, by: isize) {
        let tabs = self.tabs();
        let at = tabs.iter().position(|t| *t == self.tab).unwrap_or(0) as isize;
        self.switch_tab((at + by).rem_euclid(tabs.len() as isize) as usize);
    }

    /// The one account whose chats the list shows: the one `A` picked, or
    /// the first of this tab's network.
    fn only_account(&self) -> Option<&str> {
        let on_tab = |a: &&accounts::Account| self.tab.is_none_or(|n| n == a.net);
        let picked = self.config.account.as_deref().and_then(|id| self.accounts.iter().filter(on_tab).find(|a| a.id == id));
        picked.or_else(|| self.accounts.iter().find(on_tab)).map(|a| a.id.as_str())
    }

    /// `A`: the next account of this tab's network.
    fn next_account(&mut self) {
        let ids: Vec<String> = self.accounts.iter().filter(|a| self.tab.is_none_or(|n| n == a.net)).map(|a| a.id.clone()).collect();
        if ids.len() < 2 {
            self.say("only one account here (a adds another)");
            return;
        }
        let i = self.only_account().and_then(|cur| ids.iter().position(|x| x == cur)).map_or(0, |i| (i + 1) % ids.len());
        self.config.account = Some(ids[i].clone());
        self.config.save();
        if self.looking_for() {
            self.look_again();
        }
        if let Some(a) = self.accounts.iter().find(|a| a.id == ids[i]) {
            let msg = format!("{} ({}): A for the next account", a.name, a.net.name());
            self.say(msg);
        }
        self.sel = usize::MAX;
        self.pick(0);
    }

    fn visible(&self) -> Vec<usize> {
        let net = self.tab;
        let only = self.only_account();
        let filter = self.search.as_deref().unwrap_or(&self.filter).to_lowercase();
        let pass = |i: usize| {
            let c = &self.chats[i];
            !c.guest && net.is_none_or(|n| c.net == n) && only.is_none_or(|a| c.account == a) && (filter.is_empty() || c.title.to_lowercase().contains(&filter))
        };
        // a search looks through topics and threads too, flat
        if !filter.is_empty() {
            return (0..self.chats.len()).filter(|&i| pass(i)).collect();
        }
        // topics and threads sit under their chat, shown when it is opened up
        let ids: HashSet<(&str, &str)> = self.chats.iter().map(|c| (c.account.as_str(), c.id.as_str())).collect();
        let mut kids: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
        for (i, c) in self.chats.iter().enumerate() {
            if let Some(p) = c.parent.as_deref()
                && ids.contains(&(c.account.as_str(), p))
            {
                kids.entry((c.account.as_str(), p)).or_default().push(i);
            }
        }
        // a server › channel › thread: each level shown when opened up
        fn walk(i: usize, depth: usize, chats: &[Chat], kids: &HashMap<(&str, &str), Vec<usize>>, open: &HashSet<(String, String)>, out: &mut Vec<usize>) {
            out.push(i);
            let c = &chats[i];
            if depth < 4
                && open.contains(&(c.account.clone(), c.id.clone()))
                && let Some(k) = kids.get(&(c.account.as_str(), c.id.as_str()))
            {
                for &j in k {
                    walk(j, depth + 1, chats, kids, open, out);
                }
            }
        }
        let mut out = Vec::new();
        // two sections: channels and servers, people and groups (C swaps)
        let first = self.config.channels_first;
        for channels in [first, !first] {
            for (i, c) in self.chats.iter().enumerate() {
                if c.channel != channels || c.parent.as_deref().is_some_and(|p| ids.contains(&(c.account.as_str(), p))) || !pass(i) {
                    continue;
                }
                walk(i, 0, &self.chats, &kids, &self.expanded, &mut out);
            }
        }
        out
    }

    /// Where the channels section starts in the list (its header goes
    /// there): the first row whose top chat is a channel.
    fn channels_start(&self, visible: &[usize]) -> Option<usize> {
        if self.looking_for() {
            return None;
        }
        visible.iter().position(|&ci| {
            let mut c = &self.chats[ci];
            for _ in 0..5 {
                match c.parent.as_deref().and_then(|p| self.find_chat(&c.account, p)) {
                    Some(p) => c = &self.chats[p],
                    None => break,
                }
            }
            c.channel != self.config.channels_first
        })
    }

    /// C: channels above or below people and groups.
    fn swap_sections(&mut self) {
        self.config.channels_first = !self.config.channels_first;
        self.config.save();
        self.say(if self.config.channels_first { "channels on top (C swaps)" } else { "chats on top (C swaps)" });
        self.sel = usize::MAX;
        self.pick(0);
    }

    /// How deep a chat sits under others (0 = in the main list).
    fn depth(&self, ci: usize) -> usize {
        let mut d = 0;
        let mut c = &self.chats[ci];
        while d < 4
            && let Some(p) = c.parent.as_deref().and_then(|p| self.find_chat(&c.account, p))
        {
            d += 1;
            c = &self.chats[p];
        }
        d
    }

    /// h/←: close this chat's topics, or the chat this one is under.
    fn fold(&mut self) {
        let Some(ci) = self.current() else { return };
        let c = &self.chats[ci];
        if self.expanded.remove(&(c.account.clone(), c.id.clone())) {
            return;
        }
        if let Some(p) = c.parent.as_deref().and_then(|p| self.find_chat(&c.account, p)) {
            let key = (self.chats[p].account.clone(), self.chats[p].id.clone());
            self.expanded.remove(&key);
            self.sel = self.visible().iter().position(|&v| v == p).unwrap_or(0);
        }
    }

    /// Topics / threads known under a chat.
    fn has_kids(&self, ci: usize) -> bool {
        let c = &self.chats[ci];
        self.chats.iter().any(|k| k.account == c.account && k.parent.as_deref() == Some(c.id.as_str()))
    }

    /// Space (enter on a forum): show or hide a chat's topics / threads; on
    /// a topic, folds its chat back up.
    fn toggle_topics(&mut self) {
        let Some(ci) = self.current() else { return };
        let c = &self.chats[ci];
        // a chat that has topics / threads opens or closes them; one that
        // has none (a topic, a thread) folds the chat it is in
        let own = c.forum || c.threads || self.has_kids(ci);
        let (account, id) = match &c.parent {
            Some(p) if !own && self.find_chat(&c.account, p).is_some() => (c.account.clone(), p.clone()),
            _ => (c.account.clone(), c.id.clone()),
        };
        let key = (account.clone(), id.clone());
        if self.expanded.remove(&key) {
            if let Some(p) = self.find_chat(&account, &id) {
                self.sel = self.visible().iter().position(|&v| v == p).unwrap_or(0);
            }
            return;
        }
        let pi = self.find_chat(&account, &id);
        let can = pi.is_some_and(|p| self.chats[p].forum || self.chats[p].threads || self.has_kids(p));
        if !can {
            self.say("no topics or threads here");
            return;
        }
        self.expanded.insert(key);
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "topics", "chat": id }));
        }
        self.say("loading topics…");
    }

    fn current(&self) -> Option<usize> {
        if self.focus != Focus::List
            && let Some((a, id)) = &self.opened
        {
            return self.find_chat(a, id);
        }
        self.visible().get(self.sel).copied()
    }

    fn key(&mut self, k: Key) {
        if k == Key::CtrlC {
            self.quit = true;
            return;
        }
        if let Key::Focus(on) = k {
            self.focused = on;
            if on && self.focus != Focus::List && self.scroll == 0 {
                self.read_chat();
            }
            return;
        }
        // commands follow the key's place on the keyboard, whatever layout
        // is on (Ukrainian й is q); typing keeps the letters
        let finding = self.find.as_ref().is_some_and(|f| f.typing);
        let typing = self.picker.as_ref().is_some_and(|p| p.search.is_some())
            || matches!(self.screen, Screen::Login(_))
            || (matches!(self.screen, Screen::Chats)
                && self.picker.is_none()
                && self.viewer.is_none()
                && self.help.is_none()
                && (self.focus == Focus::Input || self.search.is_some() || finding));
        let k = if typing { k } else { latin_key(k) };
        if let Some(id) = self.confirm_delete.take() {
            if matches!(k, Key::Char('D' | 'y' | 'Y')) {
                self.delete_message(&id);
            } else {
                self.say("not deleted");
            }
            return;
        }
        if let Some((account, chat)) = self.confirm_leave.take() {
            if matches!(k, Key::Char('X' | 'y' | 'Y')) {
                self.leave(&account, &chat);
            } else {
                self.say("not left");
            }
            return;
        }
        if self.picker.is_some() {
            self.picker_key(k);
            return;
        }
        if self.reacting.is_some() {
            self.react_key(k);
            return;
        }
        if self.links.is_some() {
            self.link_key(k);
            return;
        }
        if let Some((msg, sel)) = self.button_pick.clone() {
            let all: Vec<model::Button> = self
                .current()
                .and_then(|c| self.chats[c].messages.iter().find(|m| m.id == msg))
                .map(|m| m.buttons.iter().flatten().cloned().collect())
                .unwrap_or_default();
            let n = all.len().max(1);
            match k {
                Key::Left | Key::Char('h') | Key::BackTab => self.button_pick = Some((msg, (sel + n - 1) % n)),
                Key::Right | Key::Char('l') | Key::Tab => self.button_pick = Some((msg, (sel + 1) % n)),
                Key::Enter => {
                    self.button_pick = None;
                    if let Some(b) = all.get(sel) {
                        self.press_button(&msg, b);
                    }
                }
                _ => self.button_pick = None,
            }
            return;
        }
        if self.viewer.is_some() {
            self.viewer_key(k);
            return;
        }
        if let Some(at) = self.help {
            // any other key closes it (drawing keeps the line in range)
            self.help = match k {
                Key::Down | Key::Char('j') | Key::Mouse(Mouse::WheelDown, ..) => Some(at + 1),
                Key::Up | Key::Char('k') | Key::Mouse(Mouse::WheelUp, ..) => Some(at.saturating_sub(1)),
                Key::PageDown | Key::CtrlD | Key::Char(' ') => Some(at + self.page_size()),
                Key::PageUp | Key::CtrlU => Some(at.saturating_sub(self.page_size())),
                _ => None,
            };
            return;
        }
        if self.call_view && self.call.is_some() && matches!(self.screen, Screen::Chats) {
            if !matches!(k, Key::Mouse(..)) {
                self.call_view_key(&k);
            }
            return;
        }
        if let Key::Mouse(m, x, y) = k {
            if matches!(self.screen, Screen::Chats) {
                self.mouse(m, usize::from(x), usize::from(y));
            }
            return;
        }
        if finding && matches!(self.screen, Screen::Chats) && self.focus == Focus::Chat {
            self.find_key(k);
            return;
        }
        if k == Key::Char('?') && matches!(self.screen, Screen::Chats) && self.focus != Focus::Input && self.search.is_none() {
            self.help = Some(0);
            return;
        }
        if matches!(self.screen, Screen::Chats) && self.focus != Focus::Input && self.search.is_none() && self.call_key(&k) {
            return;
        }
        match &mut self.screen {
            Screen::Chats if self.search.is_some() => self.search_key(k),
            Screen::Chats => match self.focus {
                Focus::List => self.list_key(k),
                Focus::Chat => self.chat_key(k),
                Focus::Input => self.input_key(k),
            },
            Screen::Accounts(..) => self.accounts_key(k),
            Screen::Login(l) => {
                let action = l.key(k);
                self.login_action(action);
            }
        }
    }

    /// c calls the open (or picked) person, or answers a ringing call;
    /// x hangs up or turns the call down; M mutes the microphone.
    fn call_key(&mut self, k: &Key) -> bool {
        match k {
            Key::Char('c') => {
                if let Some(c) = &self.call {
                    if c.incoming && c.state == "ringing" {
                        let (a, id) = (c.account.clone(), c.id.clone());
                        if let Some(h) = self.helpers.get_mut(&a) {
                            h.send(json!({ "cmd": "answer", "call": id }));
                        }
                    } else {
                        self.say(format!("already in a call with {} (x hangs up)", c.who));
                    }
                    return true;
                }
                let ci = match self.focus {
                    Focus::List => self.visible().get(self.sel).copied(),
                    _ => self.current(),
                };
                let Some(ci) = ci else { return true };
                let ch = &self.chats[ci];
                // Telegram: a person's chat id is their (positive) user id;
                // Discord: DMs and group DMs (no server above them)
                let ok = match ch.net {
                    Net::Telegram => ch.parent.is_none() && !ch.id.starts_with('-') && ch.id.parse::<i64>().is_ok(),
                    Net::Discord => ch.voice || (ch.parent.is_none() && !ch.id.starts_with('g')),
                    Net::WhatsApp => ch.id.ends_with("@s.whatsapp.net") || ch.id.ends_with("@lid"),
                    Net::Reddit | Net::Viber => false,
                };
                if !ok {
                    self.say(match ch.net {
                        Net::Telegram => "calls go to one person: open their chat",
                        Net::Discord => "calls: DMs, group DMs and 🔊 voice channels",
                        Net::WhatsApp => "WhatsApp calls go to one person here: open their chat",
                        Net::Reddit => "Reddit has no calls",
                        Net::Viber => "Viber calls aren't possible here: the phone rings",
                    });
                    return true;
                }
                let (a, chat, who, voice) = (ch.account.clone(), ch.id.clone(), ch.title.clone(), ch.voice);
                if let Some(h) = self.helpers.get_mut(&a) {
                    h.send(json!({ "cmd": "call", "chat": chat }));
                    self.say(if voice { format!("joining {who}…") } else { format!("calling {who}…") });
                }
                true
            }
            Key::Char('x') if self.call.is_some() => {
                let c = self.call.as_ref().unwrap();
                let (a, id) = (c.account.clone(), c.id.clone());
                if let Some(h) = self.helpers.get_mut(&a) {
                    h.send(json!({ "cmd": "hangup", "call": id }));
                }
                true
            }
            Key::Char('V') => {
                if self.call.is_some() {
                    let on = self.call.as_ref().is_some_and(|c| c.my_video == "camera");
                    self.set_video(if on { "off" } else { "camera" });
                    return true;
                }
                // a video call to the picked person (Telegram)
                let ci = match self.focus {
                    Focus::List => self.visible().get(self.sel).copied(),
                    _ => self.current(),
                };
                let Some(ci) = ci else { return true };
                let ch = &self.chats[ci];
                if ch.net != Net::Telegram || ch.parent.is_some() || ch.id.starts_with('-') || ch.id.parse::<i64>().is_err() {
                    self.say("video calls: a Telegram person's chat so far");
                    return true;
                }
                let (a, chat, who) = (ch.account.clone(), ch.id.clone(), ch.title.clone());
                if let Some(h) = self.helpers.get_mut(&a) {
                    h.send(json!({ "cmd": "call", "chat": chat, "video": true }));
                    self.say(format!("video calling {who}…"));
                }
                true
            }
            Key::Char('v') if self.call.is_some() => {
                self.call_view = true;
                true
            }
            Key::Char('M') if self.call.is_some() => {
                let c = self.call.as_mut().unwrap();
                c.muted = !c.muted;
                let (a, on) = (c.account.clone(), c.muted);
                if let Some(h) = self.helpers.get_mut(&a) {
                    h.send(json!({ "cmd": "mute", "on": on }));
                }
                true
            }
            _ => false,
        }
    }

    /// A call is going on in this chat (ours or others'); voice channels
    /// don't count (they keep their place in their server).
    fn call_is_on(&self, c: &Chat) -> bool {
        !c.voice
            && (self.call.as_ref().is_some_and(|k| k.account == c.account && k.chat == c.id)
                || self.voice_here.get(&(c.account.clone(), c.id.clone())).is_some_and(|(going, p)| *going || !p.is_empty()))
    }

    /// A chat's call or voice channel as it is now, when someone is in it
    /// (or a call is going on) and we aren't: "📞 call going on: A, B".
    fn live_call_line(&self, ci: usize) -> Option<String> {
        let c = &self.chats[ci];
        if self.call.as_ref().is_some_and(|k| k.account == c.account && k.chat == c.id) {
            return None;
        }
        let (going, people) = self.voice_here.get(&(c.account.clone(), c.id.clone()))?;
        let names: Vec<String> = people.iter().map(|p| if p.mic_off { format!("{} (mic off)", p.name) } else { p.name.clone() }).collect();
        let who = if names.is_empty() { String::new() } else { format!(": {}", names.join(", ")) };
        Some(if c.voice {
            format!("🔊 in voice{who} — c joins")
        } else if *going {
            format!("📞 call going on{who} — c joins")
        } else {
            format!("📞 in the call{who} — c joins")
        })
    }

    /// w: watch the first person sharing their screen (Discord); again: stop.
    fn watch_screen(&mut self) {
        let Some(c) = &self.call else { return };
        if !c.account.starts_with("discord") {
            self.say("watching screens: Discord calls");
            return;
        }
        let a = c.account.clone();
        let cmd = if !c.watching.is_empty() {
            json!({ "cmd": "unwatch" })
        } else {
            match c.people.iter().find(|p| p.streaming && !p.me).map(|p| (p.id.clone(), p.name.clone())) {
                Some((id, who)) => {
                    self.say(format!("watching {who}'s screen…"));
                    json!({ "cmd": "watch", "user": id })
                }
                None => {
                    self.say("nobody is sharing their screen");
                    return;
                }
            }
        };
        if let Some(h) = self.helpers.get_mut(&a) {
            h.send(cmd);
        }
    }

    /// Our picture in the call: camera | screen | test | off (Telegram).
    fn set_video(&mut self, mode: &str) {
        let Some(c) = &self.call else { return };
        if c.account.starts_with("whatsapp") {
            self.say("video: Telegram and Discord calls");
            return;
        }
        if mode == "screen" && c.account.starts_with("discord") {
            self.say("sharing your screen on Discord isn't done (and your niri has no screen sharing)");
            return;
        }
        let a = c.account.clone();
        if let Some(h) = self.helpers.get_mut(&a) {
            h.send(json!({ "cmd": "video", "mode": mode }));
        }
        self.say(match mode {
            "camera" => "camera on",
            "screen" => "sharing the screen: pick what in the desktop's window",
            _ => "video off",
        });
    }

    /// A call's video frame (`which`: theirs or ours) in the user's style in
    /// `size` cells at 0-based (`col`, `row`); false when there is none.
    fn draw_feed(&mut self, out: &mut Vec<u8>, path: &str, col: u16, row: u16, (cols, rows): (u16, u16)) -> bool {
        let style = self.shown_style();
        let look = pics::Look { cols, rows, cell: self.cell, style, scale: self.config.scale, fill: if self.config.fill { 0.55 } else { 0.0 }, round: false };
        let feed = self.feeds.entry(path.to_string()).or_default();
        feed.read(path);
        if feed.data.is_empty() {
            return false;
        }
        let layout = pics::video_layout(feed.size, style, cols, rows, look.cell, look.scale);
        let (fw, fh) = (layout.fit.2 as u32, layout.fit.3 as u32);
        if feed.drawn.as_ref().is_none_or(|d| d.0 != feed.version || d.1 != (cols, rows)) {
            // the frame at exactly the size its place takes in the samples
            let mut planes = vec![0u8; (fw as usize) * (fh as usize) * 3 / 2];
            underlay::resize_yuv420(&feed.data, feed.size, (fw, fh), &mut planes);
            let frame = pics::render_video(&planes, (fw, fh), &layout, &look);
            feed.drawn = Some((feed.version, (cols, rows), frame, layout.fine));
        }
        let key = format!("callvideo/{path}/{cols}x{rows}/{style:?}");
        let (version, _, frame, fine) = feed.drawn.as_ref().expect("drawn above");
        if let (Some(layer), Some(t)) = (&frame.layer, &mut self.tiles) {
            let (lc, lr) = if *fine { (cols, rows) } else { (frame.cols, frame.layer_rows) };
            t.place(out, &key, *version as u32, Some(layer), col, row, lc, lr, 0, rows);
        }
        if style != underlay::Style::Image && !*fine {
            write_cells(out, frame, col, row, 0, rows);
        }
        true
    }

    /// Keys in the call view: m mic, d sound, n noise removal, N our voice
    /// for it, i / o devices, x hang up,
    /// c answer, esc / v closes it.
    fn call_view_key(&mut self, k: &Key) {
        if let Some(p) = &mut self.dev_pick {
            let n = p.list.len() + 1;
            match k {
                Key::Up | Key::Char('k') => p.sel = (p.sel + n - 1) % n,
                Key::Down | Key::Char('j') => p.sel = (p.sel + 1) % n,
                Key::Enter | Key::Char('l') | Key::Right => {
                    // 0 is "the default"
                    let name = if p.sel == 0 { None } else { Some(p.list[p.sel - 1].name.clone()) };
                    let input = p.input;
                    self.dev_pick = None;
                    if input {
                        self.config.call_input = name;
                    } else {
                        self.config.call_output = name;
                    }
                    self.config.save();
                    let (i, o) = (self.config.call_input.clone().unwrap_or_default(), self.config.call_output.clone().unwrap_or_default());
                    if let Some(c) = &self.call
                        && let Some(h) = self.helpers.get_mut(&c.account)
                    {
                        h.send(json!({ "cmd": "call_devices", "input": i, "output": o }));
                    }
                }
                _ => self.dev_pick = None,
            }
            return;
        }
        match k {
            Key::Char('m' | 'M') => {
                self.call_key(&Key::Char('M'));
            }
            Key::Char('d') => {
                if let Some(c) = &mut self.call {
                    c.deaf = !c.deaf;
                    let (a, on) = (c.account.clone(), c.deaf);
                    if let Some(h) = self.helpers.get_mut(&a) {
                        h.send(json!({ "cmd": "deafen", "on": on }));
                    }
                }
            }
            Key::Char('n') => {
                self.config.call_voice = self.config.call_voice.next();
                self.config.save();
                self.send_voice(false);
                if self.config.call_voice == Voice::Mine && !voice_sample().exists() {
                    self.say("press N, then talk for a few seconds: chat has to know your voice first");
                }
            }
            Key::Char('N') => self.send_voice(true),
            Key::Char(ch @ ('i' | 'o')) => {
                let input = *ch == 'i';
                let list = devices::list(input);
                for d in &list {
                    self.dev_desc.insert(d.name.clone(), d.description.clone());
                }
                let chosen = if input { self.config.call_input.clone() } else { self.config.call_output.clone() };
                let sel = chosen.and_then(|c| list.iter().position(|d| d.name == c)).map_or(0, |i| i + 1);
                self.dev_pick = Some(DevPick { input, list, sel });
            }
            Key::Char('x' | 'c') => {
                self.call_key(k);
            }
            Key::Char('v' | 'V') => self.set_video(if self.call.as_ref().is_some_and(|c| c.my_video == "camera") { "off" } else { "camera" }),
            Key::Char('s') => self.set_video(if self.call.as_ref().is_some_and(|c| c.my_video == "screen") { "off" } else { "screen" }),
            Key::Char('w') => self.watch_screen(),
            Key::Esc | Key::Char('q' | 'h') | Key::Left => self.call_view = false,
            _ => {}
        }
    }

    /// How to clean the microphone, to the call's helper; learn: record our
    /// voice anew.
    fn send_voice(&mut self, learn: bool) {
        let cmd = json!({ "cmd": "call_voice", "mode": self.config.call_voice.name(), "sample": voice_sample(), "learn": learn });
        if let Some(c) = &self.call
            && let Some(h) = self.helpers.get_mut(&c.account)
        {
            h.send(cmd);
        }
    }

    /// The call view: who is in it (pictures, talking, mic, sound), our
    /// mic / sound / devices, over the chat.
    fn draw_call_view(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));
        let (x0, y0, w, h) = draw_overlay(out, cols, rows);
        let Some(c) = &self.call else { return };
        let (account, chat, who, state, since, emojis, muted, deaf, incoming) =
            (c.account.clone(), c.chat.clone(), c.who.clone(), c.state.clone(), c.since, c.emojis.clone(), c.muted, c.deaf, c.incoming);
        let mut people = c.people.clone();
        // Telegram leaves our name and both pictures to us
        let me_name = self.accounts.iter().find(|a| a.id == account).map(|a| a.name.clone()).unwrap_or_default();
        let telegram = self.accounts.iter().any(|a| a.id == account && a.net == Net::Telegram);
        let chat_photo = self.find_chat(&account, &chat).and_then(|ci| self.chats[ci].photo.clone());
        let my_photo = self
            .chats
            .iter()
            .filter(|k| k.account == account)
            .flat_map(|k| k.messages.iter())
            .find(|m| m.mine && m.avatar.is_some())
            .and_then(|m| m.avatar.clone());
        for p in &mut people {
            if p.name.is_empty() {
                p.name = if p.me { me_name.clone() } else { who.clone() };
            }
            if p.avatar.is_none() {
                // the other person's picture is their chat's (Telegram calls are one to one)
                p.avatar = if p.me {
                    my_photo.clone()
                } else if telegram {
                    chat_photo.clone()
                } else {
                    None
                };
            }
        }
        let status = match state.as_str() {
            "ringing" => "is calling you".to_string(),
            "calling" => "ringing…".to_string(),
            "connecting" => "connecting…".to_string(),
            _ => {
                let t = since.map_or(0, |t| t.elapsed().as_secs());
                format!("{}:{:02}", t / 60, t % 60)
            }
        };
        let inner = w - 4;
        let _ = write!(
            out,
            "\x1b[{};{}H{ACCENT}\x1b[1m☎ {}\x1b[22m  {DIM}{}\x1b[0m",
            y0 + 1,
            x0 + 2,
            fit(&who, inner.saturating_sub(status.width() + 4)).trim_end(),
            status
        );
        if !emojis.is_empty() {
            let label = if emojis.chars().all(|ch| ch.is_ascii_digit() || ch == ' ') { "privacy code" } else { "key" };
            let _ = write!(
                out,
                "\x1b[{};{}H{DIM}{}\x1b[0m",
                y0 + 2,
                x0 + 2,
                fit(&format!("{label}: {emojis}  (the same on their screen: nobody in between)"), inner)
            );
        }
        let top = y0 + 4;
        let bottom = y0 + h - 5; // last row for people
        if let Some(p) = &self.dev_pick {
            let title = if p.input { "Microphone for calls" } else { "Output for calls" };
            let _ = write!(out, "\x1b[{top};{}H\x1b[1m{title}\x1b[0m  {DIM}↑↓ enter pick, esc back\x1b[0m", x0 + 2);
            let chosen = if p.input { self.config.call_input.clone() } else { self.config.call_output.clone() };
            let def = devices::default(p.input).and_then(|n| self.dev_desc.get(&n).cloned()).unwrap_or_default();
            let mut items = vec![(None, if def.is_empty() { "the system's default".to_string() } else { format!("the system's default ({def})") })];
            items.extend(p.list.iter().map(|d| (Some(d.name.clone()), d.description.clone())));
            let room = bottom.saturating_sub(top + 1);
            let first = p.sel.saturating_sub(room.saturating_sub(1));
            for (i, (name, desc)) in items.iter().enumerate().skip(first).take(room) {
                let y = top + 2 + i - first;
                let mark = if *name == chosen { "✓ " } else { "  " };
                let text = fit(&format!("{mark}{desc}"), inner - 2);
                if i == p.sel {
                    let _ = write!(out, "\x1b[{y};{}H{ACCENT}▌\x1b[0m\x1b[1m{text}\x1b[0m", x0 + 2);
                } else {
                    let _ = write!(out, "\x1b[{y};{}H {text}", x0 + 2);
                }
            }
        } else if self.call.as_ref().is_some_and(|c| !c.videos.is_empty()) {
            // Discord: everyone's video side by side (a watched screen first)
            let mut vids = self.call.as_ref().map(|c| c.videos.clone()).unwrap_or_default();
            vids.sort_by_key(|v| !v.2);
            let names: HashMap<String, String> = people.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
            let n = vids.len();
            let across = if n <= 1 {
                1
            } else if n <= 4 {
                2
            } else {
                3
            };
            let down = n.div_ceil(across);
            let (cw, chh) = ((inner.saturating_sub(across - 1)) / across, ((bottom - top + 1).saturating_sub(down)) / down);
            for (i, (user, path, screen)) in vids.iter().enumerate() {
                let (cx, cy) = (x0 + 2 + (i % across) * (cw + 1), top + (i / across) * (chh + 1));
                let shown = self.draw_feed(out, path, (cx - 1) as u16, (cy - 1) as u16, (cw as u16, chh.saturating_sub(1).max(1) as u16));
                let who = names.get(user).cloned().unwrap_or_else(|| "someone".into());
                let label = format!("{}{who}", if *screen { "🖥 " } else { "📷 " });
                let _ = write!(out, "\x1b[{};{cx}H{DIM}{}\x1b[0m", cy + chh.saturating_sub(1), fit(&label, cw).trim_end());
                if !shown {
                    let _ = write!(out, "\x1b[{};{cx}H{DIM}video coming…\x1b[0m", cy + chh / 2);
                }
            }
            self.animating = true;
            self.anim_delay = self.anim_delay.min(50);
        } else if self.call.as_ref().is_some_and(|c| (c.their_video == "active" || c.my_video != "off") && c.video_them.is_some()) {
            // video: theirs big, ours small in the corner
            let (them, me, mine, theirs_on) = {
                let c = self.call.as_ref().expect("checked");
                (c.video_them.clone().unwrap_or_default(), c.video_me.clone().unwrap_or_default(), c.my_video.clone(), c.their_video == "active")
            };
            let (vw, vh) = ((inner) as u16, (bottom - top + 1) as u16);
            let shown = theirs_on && self.draw_feed(out, &them, (x0 + 1) as u16, (top - 1) as u16, (vw, vh));
            if !shown {
                let msg = if theirs_on { "their video is coming…" } else { "their camera is off" };
                let _ = write!(out, "\x1b[{};{}H{DIM}{msg}\x1b[0m", top + (bottom - top) / 2, x0 + w / 2 - msg.width() / 2);
            }
            if mine != "off" && !me.is_empty() {
                let (pw, ph) = ((inner / 4).max(12) as u16, ((bottom - top + 1) / 4).max(4) as u16);
                let (px, py) = (x0 + 1 + inner - usize::from(pw), bottom + 1 - usize::from(ph));
                self.draw_feed(out, &me, px as u16, (py - 1) as u16, (pw, ph));
            }
            // frames keep coming: draw again soon
            self.animating = true;
            self.anim_delay = self.anim_delay.min(50);
        } else if people.is_empty() {
            let msg = if state == "ringing" && incoming { "c answers, x turns it down" } else { "nobody else here yet" };
            let _ = write!(out, "\x1b[{};{}H{DIM}{msg}\x1b[0m", top + (bottom - top) / 2, x0 + w / 2 - msg.width() / 2);
        } else {
            // the biggest pictures that let everyone fit
            let avail = bottom.saturating_sub(top) + 1;
            let n = people.len();
            let mut av = 10u16;
            let (mut across, mut tile_w);
            loop {
                tile_w = usize::from(self.avatar_cols(av)).max(14);
                across = (inner / (tile_w + 2)).max(1);
                let down = n.div_ceil(across);
                if down * (usize::from(av) + 3) <= avail || av <= 2 {
                    break;
                }
                av -= 1;
            }
            let used = across.min(n) * (tile_w + 2);
            let left = x0 + 2 + inner.saturating_sub(used) / 2;
            for (i, p) in people.iter().enumerate() {
                let (cx, cy) = (left + (i % across) * (tile_w + 2), top + (i / across) * (usize::from(av) + 3));
                if cy + usize::from(av) + 2 > bottom + 1 {
                    break;
                }
                let pic_w = usize::from(self.avatar_cols(av));
                let px = cx + tile_w.saturating_sub(pic_w) / 2;
                self.draw_avatar(out, &account, p.avatar.as_deref(), &p.name, (px - 1) as u16, (cy - 1) as u16, av, 0, av);
                // talking: a green line under the picture
                if p.speaking {
                    let _ = write!(out, "\x1b[{};{px}H{ONLINE}{}\x1b[0m", cy + usize::from(av), "▀".repeat(pic_w));
                }
                let name = fit(&p.name, tile_w);
                let nx = cx + tile_w.saturating_sub(name.trim_end().width()) / 2;
                let colour = if p.speaking {
                    ONLINE
                } else if p.me {
                    ACCENT
                } else {
                    ""
                };
                let _ = write!(out, "\x1b[{};{nx}H\x1b[1m{colour}{}\x1b[0m", cy + usize::from(av) + 1, name.trim_end());
                let what = match (p.mic_off || (p.me && muted), p.sound_off || (p.me && deaf)) {
                    (_, true) => "🔇 sound off",
                    (true, false) => "🎙 mic off",
                    _ if p.speaking => "talking",
                    _ if p.streaming && !p.me => "🖥 sharing (w)",
                    _ if p.camera && !p.me => "📷 camera",
                    _ => "",
                };
                if !what.is_empty() {
                    let sx = cx + tile_w.saturating_sub(what.width()) / 2;
                    let col = if what == "talking" { ONLINE } else { DIM };
                    let _ = write!(out, "\x1b[{};{sx}H{col}{what}\x1b[0m", cy + usize::from(av) + 2);
                }
            }
        }
        // our controls
        let dev = |name: &Option<String>| name.as_ref().map_or("default".to_string(), |n| self.dev_desc.get(n).cloned().unwrap_or_else(|| n.clone()));
        // two rows: what we send and hear, then the rest
        let (sound, keys) = if state == "ringing" && incoming {
            (String::new(), "c answer  x turn down  esc close")
        } else {
            (
                format!(
                    "m mic {}  d sound {}  n noise removal {}  N record my voice  i mic: {}  o out: {}",
                    if muted { "OFF" } else { "on" },
                    if deaf { "OFF" } else { "on" },
                    match self.config.call_voice {
                        Voice::Off => "OFF",
                        Voice::Noise => "on",
                        Voice::Mine => "ONLY MY VOICE",
                    },
                    fit(&dev(&self.config.call_input), 22).trim_end(),
                    fit(&dev(&self.config.call_output), 22).trim_end()
                ),
                "x hang up  v camera  s screen  w watch a screen  esc close",
            )
        };
        let _ = write!(out, "\x1b[{};{}H{DIM}{}\x1b[0m", y0 + h - 3, x0 + 2, fit(&sound, inner));
        let _ = write!(out, "\x1b[{};{}H{DIM}{}\x1b[0m", y0 + h - 2, x0 + 2, fit(keys, inner));
        // what just happened (the bottom line shows the call itself)
        if let Some((text, at)) = &self.status
            && at.elapsed() < Duration::from_secs(8)
        {
            let _ = write!(out, "\x1b[{};{}H{ACCENT}{}\x1b[0m", y0 + h - 4, x0 + 2, fit(text, inner));
        }
    }

    /// The call on the bottom line: who, how it's going, the keys for it.
    fn call_line(&self) -> Option<String> {
        let c = self.call.as_ref()?;
        let what = match c.state.as_str() {
            "ringing" => "is calling you — c answers, x turns down".to_string(),
            "calling" => "ringing… (x hangs up)".to_string(),
            "connecting" => "connecting…".to_string(),
            _ => {
                let t = c.since.map_or(0, |t| t.elapsed().as_secs());
                format!("{}:{:02}{}", t / 60, t % 60, if c.muted { " · muted (M)" } else { "" })
            }
        };
        let emojis = if c.emojis.is_empty() { String::new() } else { format!(" {}", c.emojis) };
        Some(format!("{ACCENT}\x1b[1m☎ {}\x1b[22m {what}{emojis}\x1b[39m", c.who))
    }

    fn say(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now()));
    }

    fn account(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    /// Start an account's helper and send `start`.
    fn start_helper(&mut self, id: &str) {
        let Some(a) = self.accounts.iter().find(|a| a.id == id) else { return };
        let (net, dir) = (a.net, a.dir());
        let start = accounts::start_command(net);
        // the hub runs it, or catches this window up if it runs already
        self.hub.start(id, net, &dir, start);
        self.helpers.insert(id.to_string(), self.hub.helper(id));
        if let Some(a) = self.account(id) {
            a.state = State::Starting;
        }
    }

    fn login_error(&mut self, id: &str, text: String) {
        match &mut self.screen {
            Screen::Login(l) if l.account == id => l.on_error(text),
            _ => self.say(text),
        }
    }

    fn add_account(&mut self, net: Net) {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let id = format!("{}-{secs}", accounts::net_key(net));
        self.accounts.push(Account { id: id.clone(), net, name: String::new(), user: String::new(), state: State::Starting, saved: false, news: String::new() });
        let mut l = Login::new(&id, net, Step::Method);
        l.step = Step::Waiting("connecting…", Box::new(Step::Method));
        self.screen = Screen::Login(l);
        self.start_helper(&id);
    }

    /// Open the login steps for a saved account that needs to log in again.
    fn relogin(&mut self, id: &str) {
        let Some(a) = self.accounts.iter().find(|a| a.id == id) else { return };
        let net = a.net;
        let mut l = Login::new(id, net, Step::Method);
        l.methods = self.methods.get(id).cloned().unwrap_or_default();
        if l.methods.is_empty() {
            l.step = Step::Waiting("connecting…", Box::new(Step::Method));
            self.screen = Screen::Login(l);
            self.helpers.remove(id);
            self.hub.stop(id);
            self.start_helper(id);
        } else {
            if l.methods == ["token"] {
                l.step = Step::Token;
            }
            self.screen = Screen::Login(l);
        }
    }

    fn login_action(&mut self, action: Action) {
        let Screen::Login(l) = &self.screen else { return };
        let id = l.account.clone();
        match action {
            Action::None => {}
            Action::Cancel => {
                let unsaved = self.accounts.iter().any(|a| a.id == id && !a.saved);
                if unsaved {
                    self.drop_account(&id);
                }
                let sel = self.accounts.iter().position(|a| a.id == id).unwrap_or(0);
                self.screen = Screen::Accounts(sel, false);
            }
            Action::Send(cmd) => match self.helpers.get_mut(&id) {
                Some(h) => h.send(cmd),
                None => self.login_error(&id, "the helper is not running".into()),
            },
        }
    }

    /// Stop the helper and delete an account's local data.
    fn drop_account(&mut self, id: &str) {
        if self.helpers.remove(id).is_some() {
            self.hub.stop(id);
        }
        if let Some(i) = self.accounts.iter().position(|a| a.id == id) {
            let a = self.accounts.remove(i);
            let _ = std::fs::remove_dir_all(a.dir());
            if a.saved {
                let _ = accounts::save(&self.accounts);
            }
        }
        self.methods.remove(id);
        self.chats.retain(|c| c.account != id);
        if !self.tabs().contains(&self.tab) {
            self.tab = None;
        }
        self.sel = 0;
    }

    fn accounts_key(&mut self, k: Key) {
        let Screen::Accounts(sel, confirm) = self.screen else { return };
        let rows = self.accounts.len() + Net::ALL.len();
        let mut confirm_next = false;
        match k {
            Key::Esc | Key::Char('q') if !self.accounts.is_empty() => self.screen = Screen::Chats,
            Key::Up | Key::Char('k') => self.screen = Screen::Accounts(sel.saturating_sub(1), false),
            Key::Down | Key::Char('j') => self.screen = Screen::Accounts((sel + 1).min(rows - 1), false),
            Key::Enter => {
                if sel >= self.accounts.len() {
                    self.add_account(Net::ALL[sel - self.accounts.len()]);
                } else if self.accounts[sel].state != State::Ready {
                    let id = self.accounts[sel].id.clone();
                    self.relogin(&id);
                }
            }
            Key::Char('h') if self.accounts.get(sel).is_some_and(|a| a.net == Net::Viber && a.state == State::Ready) => {
                if let Some(h) = self.helpers.get_mut(&self.accounts[sel].id) {
                    h.cmd("old_chats");
                }
            }
            Key::Char('d') if sel < self.accounts.len() => {
                if confirm {
                    let id = self.accounts[sel].id.clone();
                    match self.helpers.get_mut(&id) {
                        // the helper wipes its session and answers logged_out
                        Some(h) if self.accounts[sel].state == State::Ready => h.cmd("logout"),
                        _ => self.drop_account(&id),
                    }
                } else {
                    confirm_next = true;
                }
            }
            _ => {}
        }
        if let Screen::Accounts(s, _) = self.screen {
            self.screen = Screen::Accounts(s, confirm_next);
        }
    }

    /// A new helper (one account's, or all with a new hub) numbers its files
    /// anew: what this window knows by the old numbers would show the wrong
    /// pictures.
    fn forget_files(&mut self, account: Option<&str>) {
        let gone = |a: &str| account.is_none_or(|x| x == a);
        self.files.retain(|(a, _), _| !gone(a));
        self.asked.retain(|(a, _)| !gone(a));
        self.asked_ctx.retain(|(a, ..)| !gone(a));
        self.custom_emoji.retain(|(a, _), _| !gone(a));
        self.stickers.retain(|a, _| !gone(a));
        for c in self.chats.iter_mut().filter(|c| gone(&c.account)) {
            c.unload();
            c.context.clear();
            c.photo = None;
        }
        if self.looking_for() {
            self.look_forget(account);
        }
    }

    fn on_event(&mut self, ev: Event) {
        if ev.body.as_ref().is_none_or(|b| b["ev"] != "chat") {
            self.settle();
        }
        let id = ev.account;
        if id.is_empty() {
            // the hub went away (replaced after an install): join the new one
            self.helpers.clear();
            match hub::Hub::connect(self.tx.clone()) {
                Ok(h) => {
                    self.hub = h;
                    self.looking = None;
                    self.forget_files(None);
                    let ids: Vec<String> = self.accounts.iter().map(|a| a.id.clone()).collect();
                    for id in ids {
                        self.start_helper(&id);
                    }
                }
                Err(e) => self.say(format!("lost the chat hub: {e}")),
            }
            return;
        }
        // another window may have added an account this one doesn't know
        if !self.accounts.iter().any(|a| a.id == id) {
            return;
        }
        let Some(body) = ev.body else {
            // helper exited
            if self.helpers.remove(&id).is_some()
                && let Some(a) = self.account(&id)
            {
                a.state = State::Down("helper stopped".into());
                let name = a.net.name();
                self.methods.remove(&id);
                self.login_error(&id, format!("the {name} helper stopped; see helper.log in its data dir"));
            }
            return;
        };
        if self.on_answer(&id, &body) {
            return;
        }
        let s = |k: &str| body[k].as_str().map(str::to_string);
        match body["ev"].as_str() {
            Some("error") => self.login_error(&id, s("text").unwrap_or_default()),
            Some("log") => {
                let text = s("text").unwrap_or_default();
                if let Some(a) = self.account(&id) {
                    a.news = text.clone();
                }
                self.say(text);
            }
            // there are older messages now than when the chats were loaded
            Some("history_new") => {
                for c in self.chats.iter_mut().filter(|c| c.account == id) {
                    c.unload();
                }
                if let Some(c) = self.current().filter(|&c| self.chats[c].account == id) {
                    self.scroll = 0;
                    self.load_history(c, false);
                }
                self.prefetch_near();
            }
            Some("restarting") => {
                // it crashed: the hub starts it again, and it says all anew
                let secs = body["seconds"].as_u64().unwrap_or(0);
                self.forget_files(Some(&id));
                self.methods.remove(&id);
                if self.call.as_ref().is_some_and(|c| c.account == id) {
                    self.call = None;
                    self.call_view = false;
                }
                self.voice_here.retain(|(a, _), _| *a != id);
                if let Some(a) = self.account(&id) {
                    a.state = State::Down("helper stopped".into());
                    let name = a.net.name();
                    self.login_error(&id, format!("the {name} helper stopped; starting it again in {secs} s"));
                }
            }
            Some("auth") => self.on_auth(&id, &body),
            Some("chat") => self.on_chat(&id, &body),
            Some("message") => self.on_message(&id, &body),
            Some("notify") => self.on_notify(&id, &body["of"]),
            Some("notify_clicked") => self.open_noted(&id, body["chat"].as_str().unwrap_or("")),
            Some("history_done") => self.on_history_done(&id, &body),
            Some("stickers") => {
                let section = body["section"].as_str().unwrap_or("").to_string();
                let items: Vec<PickItem> = body["items"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|it| {
                                Some(PickItem {
                                    send: it["send"].as_str()?.to_string(),
                                    gif: it["kind"] == "gif",
                                    w: it["w"].as_u64().unwrap_or(0) as u32,
                                    h: it["h"].as_u64().unwrap_or(0) as u32,
                                    duration: it["duration"].as_u64().unwrap_or(0) as u32,
                                    emoji: it["emoji"].as_str().unwrap_or("").to_string(),
                                    media: media_of(&it["media"])?,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let lib = self.stickers.entry(id.clone()).or_default();
                // recent and favourites share the first page
                if section == "recent" || section == "favorite" {
                    if section == "recent" {
                        lib.recent = Some(items);
                    } else {
                        lib.favorite = Some(items);
                    }
                    lib.merge_recent();
                    return;
                }
                match lib.sections.iter_mut().find(|s| s.0 == section) {
                    Some(s) if body["append"].as_bool() == Some(true) => {
                        // more of an inline bot's results
                        s.2.get_or_insert_with(Vec::new).extend(items);
                    }
                    Some(s) => {
                        s.2 = Some(items);
                        // an inline bot's results: titled by what was asked
                        if let Some(t) = body["title"].as_str().filter(|t| !t.is_empty()) {
                            s.1 = t.to_string();
                        }
                    }
                    None => lib.sections.push((section, body["title"].as_str().unwrap_or("").to_string(), Some(items))),
                }
            }
            Some("custom_emoji") => {
                if let (Some(eid), Some(md)) = (body["id"].as_str(), media_of(&body["media"])) {
                    self.custom_emoji.insert((id.clone(), eid.to_string()), md);
                }
            }
            Some("presence") => {
                if let (Some(user), Some(state)) = (body["user"].as_str(), body["state"].as_str()) {
                    let was = body["was"].as_str().and_then(|w| w.parse().ok()).unwrap_or(0);
                    self.presence.insert((id.clone(), user.to_string()), (state.to_string(), was));
                }
            }
            Some("action") => {
                if let (Some(chat), Some(user)) = (body["chat"].as_str(), body["user"].as_str()) {
                    let me = self.accounts.iter().any(|a| a.id == id && a.user == user);
                    let list = self.actions.entry((id.clone(), chat.to_string())).or_default();
                    list.retain(|(u, ..)| u != user);
                    let action = body["action"].as_str().unwrap_or("");
                    if !action.is_empty() && !me {
                        list.push((user.to_string(), body["who"].as_str().unwrap_or("").to_string(), action.to_string(), Instant::now()));
                    }
                    // someone typing is online
                    if !action.is_empty() {
                        self.presence.insert((id.clone(), user.to_string()), ("online".into(), 0));
                    }
                }
            }
            Some("reactions") => {
                for ci in body["chat"].as_str().map(|c| self.chat_and_topics(&id, c)).unwrap_or_default() {
                    let mid = body["message"].as_str().unwrap_or("");
                    let r = reactions_of(&body["reactions"]);
                    let ch = &mut self.chats[ci];
                    if let Some(m) = ch.messages.iter_mut().find(|m| m.id == mid) {
                        m.reactions = r.clone();
                    }
                    if let Some(m) = ch.context.get_mut(mid) {
                        m.reactions = r;
                    }
                }
            }
            Some("reaction_choices") => {
                let emojis: Vec<String> = body["emojis"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_string)).collect();
                let mut seen = HashSet::new();
                let emojis: Vec<String> = emojis.into_iter().filter(|e| seen.insert(e.clone())).collect();
                if let Some(r) = self.reacting.as_mut().filter(|r| body["for"].as_str() == Some(r.msg.as_str())) {
                    if !emojis.is_empty() {
                        let keep = r.choices.get(r.sel).cloned();
                        r.choices = emojis;
                        r.sel = keep.and_then(|k| r.choices.iter().position(|c| *c == k)).unwrap_or(0);
                    } else if r.own {
                        self.reacting = None;
                        self.say("Reddit has its own reactions, and none was seen in your chats yet: once somebody uses one, it is here too");
                    }
                }
            }
            Some("call") => {
                let state = body["state"].as_str().unwrap_or("").to_string();
                if state != "ringing" {
                    self.notes.close(&(id.clone(), CALL_NOTE.into()));
                }
                let who = body["who"].as_str().filter(|w| !w.is_empty()).unwrap_or("someone").to_string();
                if matches!(state.as_str(), "ended" | "failed") {
                    if self.call.as_ref().is_some_and(|c| c.id == body["call"].as_str().unwrap_or("")) || self.call.is_none() {
                        let talked = self.call.as_ref().and_then(|c| c.since).map(|t| t.elapsed().as_secs());
                        self.call = None;
                        self.call_view = false;
                        self.dev_pick = None;
                        self.resort();
                        let why = body["reason"].as_str().filter(|r| !r.is_empty());
                        self.say(match (state.as_str(), why, talked) {
                            ("failed", w, _) => format!("call with {who} failed{}", w.map(|w| format!(": {w}")).unwrap_or_default()),
                            (_, _, Some(t)) => format!("call with {who} ended ({}:{:02})", t / 60, t % 60),
                            (_, Some(w), None) => format!("call with {who}: {w}"),
                            _ => format!("call with {who} ended"),
                        });
                    }
                } else {
                    let ringing = state == "ringing" && self.call.is_none();
                    let fresh = self.call.is_none();
                    if fresh {
                        // a new call: its view opens, with the chosen devices
                        self.call_view = true;
                        let voice = json!({ "cmd": "call_voice", "mode": self.config.call_voice.name(), "sample": voice_sample() });
                        if let Some(h) = self.helpers.get_mut(&id) {
                            h.send(voice);
                        }
                        let (i, o) = (self.config.call_input.clone().unwrap_or_default(), self.config.call_output.clone().unwrap_or_default());
                        if (!i.is_empty() || !o.is_empty())
                            && let Some(h) = self.helpers.get_mut(&id)
                        {
                            h.send(json!({ "cmd": "call_devices", "input": i, "output": o }));
                        }
                        if self.dev_desc.is_empty() {
                            for d in devices::list(true).into_iter().chain(devices::list(false)) {
                                self.dev_desc.insert(d.name, d.description);
                            }
                        }
                    }
                    let c = self.call.get_or_insert_with(|| Call {
                        account: id.clone(),
                        id: String::new(),
                        chat: String::new(),
                        who: String::new(),
                        incoming: false,
                        state: String::new(),
                        muted: false,
                        since: None,
                        emojis: String::new(),
                        deaf: false,
                        people: Vec::new(),
                        video_them: None,
                        video_me: None,
                        my_video: "off".into(),
                        their_video: "inactive".into(),
                        videos: Vec::new(),
                        watching: String::new(),
                    });
                    if let Some(vs) = body["videos"].as_array() {
                        c.videos = vs
                            .iter()
                            .filter_map(|v| Some((v["user"].as_str()?.to_string(), v["path"].as_str()?.to_string(), v["screen"].as_bool().unwrap_or(false))))
                            .collect();
                    }
                    if let Some(w) = body["watching"].as_str() {
                        c.watching = w.to_string();
                    }
                    c.video_them = body["video_them"].as_str().map(str::to_string).or(c.video_them.take());
                    c.video_me = body["video_me"].as_str().map(str::to_string).or(c.video_me.take());
                    if let Some(v) = body["my_video"].as_str() {
                        c.my_video = v.to_string();
                    }
                    if let Some(v) = body["their_video"].as_str() {
                        c.their_video = v.to_string();
                    }
                    c.muted = body["mic_off"].as_bool().unwrap_or(c.muted);
                    c.deaf = body["sound_off"].as_bool().unwrap_or(c.deaf);
                    if let Some(ps) = body["people"].as_array() {
                        let old = std::mem::take(&mut c.people);
                        c.people = ps
                            .iter()
                            .map(|p| {
                                let pid = p["id"].as_str().unwrap_or("").to_string();
                                CallPerson {
                                    speaking: old.iter().any(|o| o.id == pid && o.speaking),
                                    id: pid,
                                    name: p["name"].as_str().unwrap_or("").to_string(),
                                    avatar: p["avatar"].as_str().filter(|a| !a.is_empty()).map(str::to_string),
                                    me: p["me"].as_bool().unwrap_or(false),
                                    mic_off: p["mic_off"].as_bool().unwrap_or(false),
                                    sound_off: p["sound_off"].as_bool().unwrap_or(false),
                                    streaming: p["streaming"].as_bool().unwrap_or(false),
                                    camera: p["camera"].as_bool().unwrap_or(false),
                                }
                            })
                            .collect();
                    }
                    c.account = id.clone();
                    c.id = body["call"].as_str().unwrap_or("").to_string();
                    c.chat = body["chat"].as_str().unwrap_or("").to_string();
                    c.who = who;
                    c.incoming = body["incoming"].as_bool().unwrap_or(false);
                    if state == "active" && c.since.is_none() {
                        c.since = Some(Instant::now());
                    }
                    if let Some(e) = body["emojis"].as_array() {
                        c.emojis = e.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("");
                    }
                    // Discord's privacy code: 30 digits, shown in groups of 5
                    if let Some(code) = body["code"].as_str() {
                        let digits: Vec<char> = code.chars().collect();
                        c.emojis = digits.chunks(5).map(|g| g.iter().collect::<String>()).collect::<Vec<_>>().join(" ");
                    }
                    c.state = state;
                    if fresh {
                        self.resort();
                    }
                    if ringing {
                        // the terminal's bell: an incoming call
                        self.bell = true;
                    }
                }
            }
            Some("voice_here") => {
                let chat = body["chat"].as_str().unwrap_or("").to_string();
                let going = body["call"].as_bool().unwrap_or(false);
                let people: Vec<CallPerson> = body["people"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| CallPerson {
                        id: p["id"].as_str().unwrap_or("").to_string(),
                        name: p["name"].as_str().unwrap_or("").to_string(),
                        avatar: p["avatar"].as_str().filter(|a| !a.is_empty()).map(str::to_string),
                        me: p["me"].as_bool().unwrap_or(false),
                        mic_off: p["mic_off"].as_bool().unwrap_or(false),
                        sound_off: p["sound_off"].as_bool().unwrap_or(false),
                        speaking: false,
                        streaming: p["streaming"].as_bool().unwrap_or(false),
                        camera: p["camera"].as_bool().unwrap_or(false),
                    })
                    .collect();
                if going || !people.is_empty() {
                    self.voice_here.insert((id.clone(), chat), (going, people));
                } else {
                    self.voice_here.remove(&(id.clone(), chat));
                }
                self.resort();
            }
            Some("read_up_to") => {
                // the others read our messages up to this one (Telegram)
                let up: i64 = s("message").and_then(|m| m.parse().ok()).unwrap_or(0);
                for ci in body["chat"].as_str().map(|c| self.chat_and_topics(&id, c)).unwrap_or_default() {
                    for m in self.chats[ci].messages.iter_mut().filter(|m| m.mine) {
                        if m.id.parse::<i64>().is_ok_and(|n| n <= up) && matches!(m.status.as_deref(), Some("sent" | "delivered")) {
                            m.status = Some("read".into());
                        }
                    }
                }
            }
            Some("status") => {
                // delivered / read (WhatsApp receipts)
                let st = s("status").unwrap_or_default();
                let ids: HashSet<&str> = body["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                for ci in body["chat"].as_str().map(|c| self.chat_and_topics(&id, c)).unwrap_or_default() {
                    for m in self.chats[ci].messages.iter_mut().filter(|m| ids.contains(m.id.as_str())) {
                        if status_rank(Some(&st)) > status_rank(m.status.as_deref()) {
                            m.status = Some(st.clone());
                        }
                    }
                }
            }
            Some("bot_answer") => {
                // a bot's word on a pressed button, or a link to open
                if let Some(t) = s("text").filter(|t| !t.is_empty()) {
                    self.say(t);
                }
                if let Some(u) = s("url").filter(|u| !u.is_empty()) {
                    open_link(&u);
                }
            }
            Some("commands") => {
                let chat = s("chat").unwrap_or_default();
                let list: Vec<(String, String)> = body["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| (c["command"].as_str().unwrap_or("").to_string(), c["description"].as_str().unwrap_or("").to_string()))
                    .collect();
                self.bot_commands.insert((id.clone(), chat), list);
                self.mention = None;
                self.update_mention();
            }
            Some("members") => {
                let (chat, query) = (s("chat").unwrap_or_default(), s("query").unwrap_or_default());
                if let Some(m) = &mut self.mention
                    && m.account == id
                    && m.chat == chat
                    && m.query == query
                {
                    let found: Vec<Suggest> = body["people"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|p| Suggest {
                            id: p["id"].as_str().unwrap_or("").to_string(),
                            name: p["name"].as_str().unwrap_or("").to_string(),
                            username: p["username"].as_str().map(str::to_string),
                        })
                        .filter(|p| !p.id.is_empty())
                        .collect();
                    // the helper's answer first (it knows usernames), then
                    // those who wrote here and it didn't name
                    let local: Vec<Suggest> = m.people.drain(..).filter(|l| !found.iter().any(|f| f.id == l.id)).collect();
                    m.people = found;
                    m.people.extend(local);
                    m.people.truncate(20);
                    m.sel = m.sel.min(m.people.len().saturating_sub(1));
                }
            }
            Some("inline_hint") => {
                let bot = s("bot").unwrap_or_default().to_lowercase();
                let hint = (body["inline"].as_bool() == Some(true)).then(|| s("placeholder").filter(|p| !p.is_empty()).unwrap_or_else(|| "search".into()));
                self.inline_hints.insert((id.clone(), bot), hint);
            }
            Some("inline") if body["more"].as_bool() == Some(true) => {
                // the next page arrived (appended to the picker): its next one,
                // straight away while the picker isn't full yet
                if let Some(m) = &mut self.inline_more {
                    m.4 = s("next").unwrap_or_default();
                    m.5 = false;
                }
                self.inline_fill();
            }
            Some("inline") => {
                let chat = s("chat").unwrap_or_default();
                if body["none"].as_bool() != Some(true) {
                    self.inline_more =
                        Some((id.clone(), chat.clone(), s("bot").unwrap_or_default(), s("query").unwrap_or_default(), s("next").unwrap_or_default(), false));
                }
                if self.inline_wait.as_ref().is_some_and(|(a, c)| *a == id && *c == chat) {
                    self.inline_wait = None;
                    if body["none"].as_bool() == Some(true) {
                        // not an inline bot: the line goes as it is
                        if self.current().is_some_and(|ci| self.chats[ci].id == chat) {
                            self.send_draft();
                        }
                    } else if let Some(section) = self.stickers.get(&id).and_then(|l| l.sections.iter().position(|s| s.0 == "inline")) {
                        self.picker = Some(Picker { account: id.clone(), chat, section, sel: 0, search: None });
                        self.say("pick one: ←→↑↓, enter sends");
                        self.inline_fill();
                    }
                }
            }
            Some("call_voice") => {
                let text = match body["what"].as_str().unwrap_or("") {
                    "loading" => "getting ready to keep only your voice…",
                    "on" => "only your voice is heard now",
                    "learning" => "talk normally for a few seconds, with nobody else talking…",
                    "learned" => "your voice is saved, on this computer only",
                    "no sample" => "press N, then talk for a few seconds: chat has to know your voice first",
                    "slow" => "the computer is too busy to keep only your voice: others may be heard for now",
                    other => other,
                };
                self.say(text);
            }
            Some("call_speaking") => {
                if let Some(c) = &mut self.call {
                    let (u, on) = (body["user"].as_str().unwrap_or(""), body["on"].as_bool().unwrap_or(false));
                    for p in &mut c.people {
                        if p.id == u || (u == "me" && p.me) {
                            p.speaking = on;
                        }
                    }
                }
            }
            Some("topics_done") => {
                if let Some(ci) = body["chat"].as_str().and_then(|c| self.find_chat(&id, c)) {
                    let n = self.chats.iter().filter(|k| k.account == id && k.parent.as_deref() == Some(self.chats[ci].id.as_str())).count();
                    self.say(if n == 0 { "no topics or threads here".to_string() } else { format!("{n} topics / threads") });
                }
            }
            Some("deleted") => {
                for ci in body["chat"].as_str().map(|c| self.chat_and_topics(&id, c)).unwrap_or_default() {
                    let gone: HashSet<&str> = body["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    self.chats[ci].messages.retain(|m| !gone.contains(m.id.as_str()));
                    self.chats[ci].context.retain(|k, _| !gone.contains(k.as_str()));
                    if self.msel.as_deref().is_some_and(|m| gone.contains(m)) {
                        self.msel = None;
                    }
                }
            }
            Some("sticker_sets") => {
                let lib = self.stickers.entry(id.clone()).or_default();
                for s in body["sets"].as_array().into_iter().flatten() {
                    let key = format!("set:{}", s["id"].as_str().unwrap_or(""));
                    if !lib.sections.iter().any(|x| x.0 == key) {
                        lib.sections.push((key, s["title"].as_str().unwrap_or("").to_string(), None));
                    }
                }
            }
            Some("info") => {
                if let Some(ci) = body["chat"].as_str().and_then(|c| self.find_chat(&id, c)) {
                    self.chats[ci].info = Some((body["text"].as_str().unwrap_or("").to_string(), body["members"].as_u64()));
                }
            }
            Some("avatar") => {
                // a photo found later (a public one): on that person's
                // messages, and on the private chat with them
                if let (Some(who), Some(f)) = (body["sender"].as_str(), body["file"].as_str()) {
                    for c in self.chats.iter_mut().filter(|c| c.account == id) {
                        if c.id == who && c.photo.is_none() {
                            c.photo = Some(f.to_string());
                        }
                        for m in c.messages.iter_mut().filter(|m| m.sender == who) {
                            m.avatar = Some(f.to_string());
                        }
                    }
                }
            }
            Some("file") => {
                if let (Some(f), Some(p)) = (body["file"].as_str(), body["path"].as_str()) {
                    self.files.insert((id.clone(), f.to_string()), p.to_string());
                }
            }
            _ => {}
        }
    }

    fn on_auth(&mut self, id: &str, body: &Value) {
        let state = body["state"].as_str().unwrap_or("");
        let field = |k: &str| body[k].as_str().map(str::to_string);
        let in_login = matches!(&self.screen, Screen::Login(l) if l.account == id);
        match state {
            "need_login" => {
                let methods: Vec<String> =
                    body["methods"].as_array().map(|m| m.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
                self.methods.insert(id.to_string(), methods.clone());
                let mut name = None;
                if let Some(a) = self.account(id) {
                    a.state = State::NeedLogin;
                    name = Some(a.net.name());
                }
                if let Screen::Login(l) = &mut self.screen
                    && in_login
                {
                    l.methods = methods.clone();
                    l.sel = 0;
                    let keep_error = l.error.take();
                    l.set_step(if methods == ["token"] { Step::Token } else { Step::Method });
                    l.error = keep_error;
                } else if let Some(n) = name {
                    self.say(format!("{n} needs you to log in again (a: accounts)"));
                }
            }
            "qr" | "pairing_code" | "confirm" | "code" | "password" if in_login => {
                if let Screen::Login(l) = &mut self.screen {
                    l.hint = field("hint");
                    l.set_step(match state {
                        "qr" => Step::Qr(field("link").unwrap_or_default()),
                        "pairing_code" => Step::Pairing(field("code").unwrap_or_default()),
                        "confirm" => Step::Confirm(field("name").unwrap_or_default()),
                        "code" => Step::Code,
                        _ => Step::Password,
                    });
                }
            }
            "ready" => {
                let mut said = None;
                if let Some(a) = self.account(id) {
                    a.state = State::Ready;
                    if let Some(n) = field("name").filter(|n| !n.is_empty()) {
                        a.name = n;
                    }
                    if let Some(u) = field("id") {
                        a.user = u;
                    }
                    let first = !a.saved;
                    a.saved = true;
                    if first || in_login {
                        said = Some(format!("{}: logged in as {}", a.net.name(), if a.name.is_empty() { &a.user } else { &a.name }));
                    }
                }
                let _ = accounts::save(&self.accounts);
                if in_login {
                    self.screen = Screen::Chats;
                }
                if let Some(m) = said {
                    self.say(m);
                }
            }
            "logged_out" => {
                self.drop_account(id);
                if let Screen::Accounts(sel, _) = self.screen {
                    self.screen = Screen::Accounts(sel.min(self.accounts.len() + 2), false);
                }
                self.say("logged out");
            }
            _ => {}
        }
    }

    /// The chat list: yt's list keys.
    fn list_key(&mut self, k: Key) {
        let n = self.rows_len();
        let page = self.page_size();
        match k {
            Key::Char('q') => self.quit = true,
            Key::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.look_again();
                self.sel = usize::MAX;
                self.pick(0);
            }
            Key::Enter | Key::Char('l' | 'i') | Key::Right if self.picked_hit().is_some() => {
                self.open_picked();
                if k == Key::Char('i') && self.focus == Focus::Chat {
                    self.focus = Focus::Input;
                }
            }
            Key::Char('a') => self.screen = Screen::Accounts(0, false),
            Key::Char('A') => self.next_account(),
            Key::Char('X') => self.ask_leave(),
            Key::Char('C') => self.swap_sections(),
            Key::Char('n') => {
                self.config.notify = self.config.notify.next();
                self.config.save();
                self.say(match self.config.notify {
                    config::Notify::Text => "notifications: who wrote and what",
                    config::Notify::Name => "notifications: who wrote, not what",
                    config::Notify::Off => "notifications: off",
                });
            }
            Key::Up | Key::Char('k') => self.pick(self.sel.saturating_sub(1)),
            Key::Down | Key::Char('j') => self.pick((self.sel + 1).min(n.saturating_sub(1))),
            Key::Char('g') | Key::Home => self.pick(0),
            Key::Char('G') | Key::End => self.pick(n.saturating_sub(1)),
            Key::CtrlU => self.pick(self.sel.saturating_sub(page / 2)),
            Key::CtrlD => self.pick((self.sel + page / 2).min(n.saturating_sub(1))),
            Key::Char(c @ '1'..='6') => self.switch_tab(c as usize - '1' as usize),
            Key::Tab => self.next_tab(1),
            Key::BackTab => self.next_tab(-1),
            Key::Char('/' | 's') => self.search = Some(self.filter.clone()),
            Key::Char('r') => self.reload(),
            Key::Char('z') => self.next_scale(),
            Key::Char('w') => self.toggle_layout(),
            Key::PageUp => self.scroll_up(10),
            Key::PageDown => self.scroll = self.scroll.saturating_sub(10),
            Key::Char(' ') => self.toggle_topics(),
            Key::Char('h') | Key::Left
                if self.current().is_some_and(|c| {
                    let c = &self.chats[c];
                    c.parent.is_some() || self.expanded.contains(&(c.account.clone(), c.id.clone()))
                }) =>
            {
                self.fold()
            }
            Key::Enter | Key::Char('l') | Key::Right if self.current().is_some_and(|c| self.chats[c].forum) => self.toggle_topics(),
            Key::Enter | Key::Char('l') | Key::Right if self.current().is_some() => self.open_chat(),
            Key::Char('i') if self.current().is_some() => {
                self.open_chat();
                self.focus = Focus::Input;
            }
            _ => {}
        }
    }

    /// An open chat: yt's video-view keys (style, size, back), and ↑↓
    /// pick a message to answer.
    fn chat_key(&mut self, k: Key) {
        let half = self.page_size();
        // p: pick a bot button of the picked message (or the newest with any)
        if k == Key::Char('p')
            && let Some(c) = self.current()
        {
            let target = match &self.msel {
                Some(id) => self.chats[c].messages.iter().find(|m| &m.id == id && !m.buttons.is_empty()),
                None => self.chats[c].messages.iter().rev().find(|m| !m.buttons.is_empty()),
            };
            match target {
                Some(m) => self.button_pick = Some((m.id.clone(), 0)),
                None => self.say("no buttons here"),
            }
            return;
        }
        // 1-9 on a poll (the picked message, or the newest poll): a vote
        if let Key::Char(d @ '1'..='9') = k
            && let Some(c) = self.current()
        {
            let target = match &self.msel {
                Some(id) => self.chats[c].messages.iter().find(|m| &m.id == id && m.poll.is_some()),
                None => self.chats[c].messages.iter().rev().find(|m| m.poll.is_some()),
            }
            .map(|m| m.id.clone());
            if let Some(id) = target {
                self.vote(&id, d as usize - '1' as usize);
                return;
            }
        }
        match k {
            Key::Esc if self.msel.is_some() && self.in_part() => self.focus = Focus::List,
            Key::Esc if self.msel.is_some() => {
                self.msel = None;
                self.find = None;
                self.scroll = 0;
            }
            Key::Char('/') => {
                self.jump = None;
                self.find = Some(Find { text: text::Draft::default(), typing: true, looking: None });
            }
            Key::Char('u') => match self.new_from.clone().filter(|id| self.current().is_some_and(|c| self.chats[c].messages.iter().any(|m| m.id == *id))) {
                Some(id) => self.msel = Some(id),
                None => self.say("nothing new here"),
            },
            Key::Char('n') => self.find_next(true),
            Key::Char('N') => self.find_next(false),
            Key::Char('y') => self.copy_message(),
            Key::Char('L') => self.open_message_link(),
            Key::Esc | Key::Char('q' | 'h') | Key::Left | Key::Backspace => self.focus = Focus::List,
            // enter on a picked picture opens it, else writes
            Key::Enter if self.picked_media() => self.viewer = self.msel.clone(),
            Key::Enter | Key::Char('i' | 'a') => self.focus = Focus::Input,
            Key::Up | Key::Char('k') => self.move_msel(true),
            Key::Down | Key::Char('j') => self.move_msel(false),
            Key::PageUp | Key::CtrlU => {
                self.msel = None;
                self.scroll_up(half);
            }
            Key::PageDown | Key::CtrlD if self.scroll == 0 && self.in_part() => self.load_newer(),
            Key::PageDown | Key::CtrlD => {
                self.msel = None;
                self.scroll = self.scroll.saturating_sub(half);
            }
            Key::Home => {
                self.msel = None;
                self.scroll_up(usize::MAX / 4);
            }
            Key::End if self.in_part() => self.leave_part(),
            Key::Char('J') => self.join(),
            Key::End => {
                self.msel = None;
                self.scroll = 0;
            }
            Key::Char('r') => self.start_reply(),
            Key::Char('E') => self.start_edit(),
            Key::Char('t') => self.jump_to_answered(None),
            Key::Char('A') => self.next_account(),
            Key::Char('e') => self.open_reactions(),
            Key::Char('+') => self.react("👍"),
            Key::Char('D') => self.ask_delete(),
            Key::Char('X') => self.ask_leave(),
            Key::Char('w') => self.toggle_layout(),
            Key::Char('s') | Key::CtrlS => self.open_picker(),
            Key::CtrlV => {
                self.paste_clipboard();
                if self.attach.is_some() {
                    self.focus = Focus::Input;
                }
            }
            Key::Char('f') => {
                self.picking_file = true;
                self.aside = self.draft.take();
                self.focus = Focus::Input;
            }
            Key::Char('g') | Key::Tab => self.step_style(true),
            Key::Char('G') | Key::BackTab => self.step_style(false),
            Key::Char('z') => self.next_scale(),
            Key::Char('b') => self.toggle_fill(),
            Key::Char('o') => self.view_picture(),
            Key::Char('O') => self.open_picture(),
            Key::Char('R') => self.reload(),
            _ => {}
        }
    }

    /// ↑ (older) or ↓ (newer) to the next message; ↓ past the newest ends
    /// picking, ↑ at the oldest loads older ones.
    fn move_msel(&mut self, older: bool) {
        let Some(c) = self.current() else { return };
        let msgs = &self.chats[c].messages;
        if msgs.is_empty() {
            return;
        }
        let at = self.msel.as_ref().and_then(|id| msgs.iter().position(|m| &m.id == id));
        let next = match (at, older) {
            (None, true) => Some(msgs.len() - 1),
            (None, false) => None,
            (Some(0), true) => {
                if self.chats[c].history == History::Loaded {
                    self.load_history(c, true);
                }
                Some(0)
            }
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < msgs.len() => Some(i + 1),
            (Some(i), false) if self.chats[c].part.is_some() => {
                self.load_newer();
                Some(i)
            }
            (Some(_), false) => None,
        };
        self.msel = next.map(|i| self.chats[c].messages[i].id.clone());
        if self.msel.is_none() {
            self.scroll = 0;
        }
    }

    /// Answer the picked message (or the newest one).
    /// What people are doing in a chat right now (Telegram repeats an action
    /// every few seconds while it lasts; 6 s without one ends it).
    fn doing(&self, account: &str, chat: &str) -> Option<String> {
        let list = self.actions.get(&(account.to_string(), chat.to_string()))?;
        let live: Vec<_> = list.iter().filter(|a| a.3.elapsed() < ACTION_TIME).collect();
        let private = self.presence.contains_key(&(account.to_string(), chat.to_string()));
        match live.as_slice() {
            [] => None,
            [(_, name, action, _)] => Some(action_text(if private { "" } else { name }, action)),
            [(_, a, ..), (_, b, ..)] => Some(format!("{a} and {b} are typing…")),
            more => Some(format!("{} people are typing…", more.len())),
        }
    }

    /// Forget finished actions; true when one ended (the screen changes).
    fn prune_actions(&mut self) -> bool {
        let mut gone = false;
        for list in self.actions.values_mut() {
            let n = list.len();
            list.retain(|a| a.3.elapsed() < ACTION_TIME);
            gone |= list.len() != n;
        }
        self.actions.retain(|_, l| !l.is_empty());
        gone
    }

    /// A private chat's person: online or when last seen.
    fn chat_presence(&self, account: &str, chat: &str) -> Option<(String, i64)> {
        if self.accounts.iter().any(|a| a.id == account && a.user == chat) {
            return None;
        }
        self.presence.get(&(account.to_string(), chat.to_string())).cloned()
    }

    /// `t` (or a click on a quote): pick the message that the picked one
    /// (or message `mi`) answers, loading older history until it is there.
    fn jump_to_answered(&mut self, mi: Option<usize>) {
        let Some(c) = self.current() else { return };
        let m = match mi {
            Some(i) => self.chats[c].messages.get(i),
            None => self.picked_message(),
        };
        let Some(m) = m else { return };
        let Some(rid) = m.reply_to.clone() else {
            self.say("this message answers no other (t goes to the one an answer quotes)");
            return;
        };
        self.jump = None;
        if self.chats[c].messages.iter().any(|x| x.id == rid) {
            self.msel = Some(rid);
            return;
        }
        if self.chats[c].history == History::Complete {
            self.say("that message is gone");
            return;
        }
        self.say("looking for it in older messages…");
        self.jump = Some((self.chats[c].account.clone(), self.chats[c].id.clone(), rid, 0));
        if self.chats[c].history != History::Loading {
            self.load_history(c, true);
        }
    }

    /// After older messages came: the message `t` is after, or load more.
    fn continue_jump(&mut self, ci: usize) {
        let Some((account, chat, rid, loads)) = self.jump.clone() else { return };
        let c = ci;
        if self.chats[c].account != account || self.chats[c].id != chat {
            return;
        }
        if self.chats[c].messages.iter().any(|x| x.id == rid) {
            self.jump = None;
            if self.current() == Some(c) {
                self.msel = Some(rid);
                self.status = None;
            }
        } else if self.chats[c].history == History::Complete || loads >= 40 {
            self.jump = None;
            self.say("couldn't find that message (deleted, or very far back)");
        } else {
            self.jump = Some((account, chat, rid, loads + 1));
            self.load_history(c, true);
        }
    }

    /// Typing what to look for: the newest message with it is picked as you
    /// type; enter looks on in older ones when none loaded has it.
    fn find_key(&mut self, k: Key) {
        let Some(f) = &mut self.find else { return };
        match k {
            Key::Esc => {
                self.find = None;
                self.msel = None;
                return;
            }
            Key::Enter => {
                f.typing = false;
                if f.text.trim().is_empty() {
                    self.find = None;
                } else if self.msel.is_none() {
                    self.find_next(true);
                }
                return;
            }
            // the ones before and after, without ending the typing
            Key::Up if !f.text.trim().is_empty() => return self.find_next(true),
            Key::Down if !f.text.trim().is_empty() => return self.find_next(false),
            Key::Char(c) => f.text.insert(c.encode_utf8(&mut [0; 4])),
            Key::Paste(p) => f.text.insert(&p.replace('\n', " ")),
            Key::Backspace => f.text.backspace(),
            Key::Delete => f.text.delete(),
            Key::Left => f.text.left(),
            Key::Right => f.text.right(),
            Key::Home => f.text.home(),
            Key::End => f.text.end(),
            Key::WordLeft => f.text.word_left(),
            Key::WordRight => f.text.word_right(),
            Key::CtrlW => f.text.delete_word(),
            Key::CtrlU => f.text.clear(),
            _ => return,
        }
        f.looking = None;
        self.msel = self.find_from(None, true);
        self.scroll = 0;
    }

    /// The next message with the searched words, older or newer than `at`
    /// (None: from the newest).
    fn find_from(&self, at: Option<usize>, older: bool) -> Option<String> {
        let words = self.find.as_ref()?.text.trim().to_lowercase();
        if words.is_empty() {
            return None;
        }
        let msgs = &self.chats[self.current()?].messages;
        let has = |m: &&Message| m.text.to_lowercase().contains(&words) || m.poll.as_ref().is_some_and(|p| p.question.to_lowercase().contains(&words));
        let found = match (at, older) {
            (Some(i), true) => msgs[..i].iter().rev().find(has),
            (Some(i), false) => msgs[i + 1..].iter().find(has),
            (None, _) => msgs.iter().rev().find(has),
        };
        found.map(|m| m.id.clone())
    }

    /// `n` / `N`: the next match, older or newer; older messages are loaded
    /// until one has it.
    fn find_next(&mut self, older: bool) {
        let (Some(c), Some(f)) = (self.current(), &self.find) else {
            self.say("nothing searched yet (/ looks for words in this chat)");
            return;
        };
        let words = f.text.trim().to_string();
        let msgs = &self.chats[c].messages;
        let at = self.msel.as_ref().and_then(|id| msgs.iter().position(|m| m.id == *id));
        if let Some(id) = self.find_from(at, older) {
            self.msel = Some(id);
            self.looking(None);
            self.status = None;
            return;
        }
        let loads = self.find.as_ref().and_then(|f| f.looking).unwrap_or(0);
        if !older {
            self.say(format!("no newer message with \"{words}\""));
        } else if self.chats[c].history == History::Complete {
            self.looking(None);
            self.say(format!("no older message with \"{words}\""));
        } else if loads >= 40 {
            self.looking(None);
            self.say(format!("not in {} messages back; n looks further", self.chats[c].messages.len()));
        } else {
            self.looking(Some(loads + 1));
            self.say(format!("looking for \"{words}\" in older messages… ({})", self.chats[c].messages.len()));
            if self.chats[c].history != History::Loading {
                self.load_history(c, true);
            }
        }
    }

    fn looking(&mut self, loads: Option<u8>) {
        if let Some(f) = &mut self.find {
            f.looking = loads;
        }
    }

    /// `y`: the picked (or newest) message's words onto the clipboard.
    fn copy_message(&mut self) {
        let Some(m) = self.picked_message() else { return };
        let words = match &m.poll {
            Some(p) => std::iter::once(p.question.as_str()).chain(p.options.iter().map(|o| o.text.as_str())).collect::<Vec<_>>().join("\n"),
            None => m.caption().trim_end().to_string(),
        };
        if words.is_empty() {
            self.say("no words in this message");
            return;
        }
        let ok = copy_text(&words);
        self.say(if ok { "copied" } else { "no clipboard tool (wl-copy)" });
    }

    /// `L`: open the picked (or newest) message's link; several: pick one.
    fn open_message_link(&mut self) {
        let Some(m) = self.picked_message() else { return };
        let links = text::links(&m.text);
        match links.as_slice() {
            [] => self.say("no link in this message"),
            [one] => {
                open_link(one);
                self.say(format!("opening {one}"));
            }
            _ => self.links = Some((links, 0)),
        }
    }

    fn link_key(&mut self, k: Key) {
        let Some((links, sel)) = &mut self.links else { return };
        let n = links.len();
        match k {
            Key::Up | Key::Char('k') | Key::BackTab => *sel = (*sel + n - 1) % n,
            Key::Down | Key::Char('j') | Key::Tab => *sel = (*sel + 1) % n,
            Key::Enter | Key::Char('L') => {
                let one = links[*sel].clone();
                self.links = None;
                open_link(&one);
                self.say(format!("opening {one}"));
            }
            Key::Char('y') => {
                let ok = copy_text(&links[*sel]);
                self.links = None;
                self.say(if ok { "copied" } else { "no clipboard tool (wl-copy)" });
            }
            _ => self.links = None,
        }
    }

    /// The picked message (`↑↓`), or the newest one.
    /// A bot's button pressed: the bot is asked (callback), a link opens, an
    /// inline query is written, words are copied.
    fn press_button(&mut self, msg: &str, b: &model::Button) {
        let Some(c) = self.current() else { return };
        let (account, chat) = (self.chats[c].account.clone(), self.chats[c].id.clone());
        match b.kind.as_str() {
            "callback" => {
                if let Some(h) = self.helpers.get_mut(&account) {
                    let mut cmd = json!({ "cmd": "press", "chat": chat, "message": msg, "data": b.data });
                    if let Some(a) = &b.app {
                        cmd["app"] = json!(a);
                    }
                    h.send(cmd);
                    self.say(format!("{}…", b.text));
                }
            }
            "url" => {
                open_link(&b.data);
                self.say("opening the link");
            }
            "switch" => {
                self.draft.set(b.data.clone());
                self.focus = Focus::Input;
            }
            "copy" => {
                let ok = copy_text(&b.data);
                self.say(if ok { "copied" } else { "no clipboard tool (wl-copy)" });
            }
            _ => self.say("this button works in the phone app only"),
        }
    }

    /// The bot keyboard in chat `ci`: the newest one, unless taken away since.
    fn bot_keyboard(&self, ci: usize) -> Option<Vec<Vec<String>>> {
        for m in self.chats[ci].messages.iter().rev() {
            if m.keyboard_off {
                return None;
            }
            if let Some(k) = &m.keyboard {
                return Some(k.clone());
            }
        }
        None
    }

    /// Vote for option `oi` of poll message `msg` (several allowed: it
    /// toggles; one: picking yours again takes the vote back).
    fn vote(&mut self, msg: &str, oi: usize) {
        let Some(c) = self.current() else { return };
        let (account, chat) = (self.chats[c].account.clone(), self.chats[c].id.clone());
        let Some(m) = self.chats[c].messages.iter_mut().find(|m| m.id == msg) else { return };
        let Some(p) = &mut m.poll else { return };
        if p.readonly {
            self.say("WhatsApp polls are voted on the phone");
            return;
        }
        if p.closed || oi >= p.options.len() {
            return;
        }
        if p.multiple {
            p.options[oi].mine = !p.options[oi].mine;
        } else {
            let again = p.options[oi].mine;
            for o in &mut p.options {
                o.mine = false;
            }
            p.options[oi].mine = !again;
        }
        let ids: Vec<String> = p.options.iter().filter(|o| o.mine).map(|o| o.id.clone()).collect();
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "vote", "chat": chat, "message": msg, "options": ids }));
        }
    }

    fn picked_message(&self) -> Option<&Message> {
        let c = self.current()?;
        let msgs = &self.chats[c].messages;
        match &self.msel {
            Some(id) => msgs.iter().find(|m| &m.id == id),
            None => msgs.last(),
        }
    }

    /// `E`: change one of your messages (the picked one, else your newest).
    fn start_edit(&mut self) {
        let Some(c) = self.current() else { return };
        let msg = match &self.msel {
            Some(id) => self.chats[c].messages.iter().find(|m| &m.id == id),
            None => self.chats[c].messages.iter().rev().find(|m| m.mine),
        };
        let Some(m) = msg else { return };
        if !m.mine {
            self.say("only your own messages can be changed");
            return;
        }
        if m.media.as_ref().is_some_and(|md| md.kind == "sticker") {
            self.say("a sticker can't be changed");
            return;
        }
        let (text, id) = (m.caption().to_string(), m.id.clone());
        if self.editing.is_none() {
            self.aside = self.draft.take();
        }
        self.draft.set(text);
        self.editing = Some(id);
        self.reply = None;
        self.attach = None;
        self.focus = Focus::Input;
    }

    /// `e`: the reaction bar for the picked message (or the newest).
    fn open_reactions(&mut self) {
        let Some(m) = self.picked_message() else { return };
        let msg = m.id.clone();
        let Some(c) = self.current() else { return };
        let (account, chat, own) = (self.chats[c].account.clone(), self.chats[c].id.clone(), self.chats[c].net == Net::Reddit);
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "reaction_choices", "chat": chat, "message": msg }));
        }
        let choices = if own { Vec::new() } else { REACTIONS.iter().map(|s| s.to_string()).collect() };
        self.reacting = Some(Reacting { msg, choices, sel: 0, own });
    }

    fn react_key(&mut self, k: Key) {
        let Some(r) = self.reacting.as_mut() else { return };
        let n = r.choices.len().max(1);
        match k {
            Key::Left | Key::Char('h') | Key::BackTab => r.sel = (r.sel + n - 1) % n,
            Key::Right | Key::Char('l') | Key::Tab => r.sel = (r.sel + 1) % n,
            Key::Home => r.sel = 0,
            Key::End => r.sel = n - 1,
            Key::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < r.choices.len() {
                    r.sel = i;
                    let e = r.choices[i].clone();
                    let msg = r.msg.clone();
                    self.reacting = None;
                    self.react_on(&msg, &e);
                }
            }
            Key::Enter | Key::Char(' ') => {
                let Some(e) = r.choices.get(r.sel).cloned() else { return };
                let msg = r.msg.clone();
                self.reacting = None;
                self.react_on(&msg, &e);
            }
            _ => self.reacting = None,
        }
    }

    /// `+`: 👍 on the picked message (or the newest); again takes it back.
    fn react(&mut self, emoji: &str) {
        let Some(m) = self.picked_message() else { return };
        let msg = m.id.clone();
        if self.current().is_some_and(|c| self.chats[c].net == Net::Reddit) {
            self.say("Reddit has its own reactions: e shows them");
            return;
        }
        self.react_on(&msg, emoji);
    }

    /// Put `emoji` on message `msg`, or take it back when it is yours already.
    /// Shown at once; the network's answer corrects it.
    fn react_on(&mut self, msg: &str, emoji: &str) {
        let Some(c) = self.current() else { return };
        let (account, chat) = (self.chats[c].account.clone(), self.chats[c].id.clone());
        let Some(m) = self.chats[c].messages.iter_mut().find(|m| m.id == msg) else { return };
        let had = m.reactions.iter().any(|r| r.emoji == emoji && r.mine);
        match m.reactions.iter_mut().find(|r| r.emoji == emoji) {
            Some(r) if had => {
                r.mine = false;
                r.count = r.count.saturating_sub(1);
            }
            Some(r) => {
                r.mine = true;
                r.count += 1;
            }
            None => m.reactions.push(model::Reaction { emoji: emoji.to_string(), count: 1, mine: true }),
        }
        m.reactions.retain(|r| r.count > 0);
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "react", "chat": chat, "message": msg, "emoji": emoji, "on": !had }));
        }
    }

    /// `D`: delete the picked message (or the newest), after a yes.
    fn ask_delete(&mut self) {
        let Some(m) = self.picked_message() else { return };
        let (id, mine) = (m.id.clone(), m.mine);
        let text: String = m.text.replace('\n', " ").chars().take(30).collect();
        self.confirm_delete = Some(id);
        let whose = if mine { "" } else { " (not yours)" };
        self.say(format!("delete \"{text}\"{whose} for everyone?  D/y yes  other key no"));
    }

    fn delete_message(&mut self, id: &str) {
        let Some(c) = self.current() else { return };
        let (account, chat) = (self.chats[c].account.clone(), self.chats[c].id.clone());
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "delete", "chat": chat, "message": id, "revoke": true }));
            self.say("deleting…");
        }
        if self.msel.as_deref() == Some(id) {
            self.msel = None;
        }
    }

    /// Your name on this account (what others see), for your own messages.
    fn my_name(&self, account: &str) -> String {
        self.accounts.iter().find(|a| a.id == account).map(|a| a.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| "you".into())
    }

    fn start_reply(&mut self) {
        let Some(c) = self.current() else { return };
        let id = self.msel.clone().or_else(|| self.chats[c].messages.last().map(|m| m.id.clone()));
        if id.is_some() {
            self.reply = id;
            self.focus = Focus::Input;
        }
    }

    /// Typing a `/` search: the list narrows as you type, and what the
    /// networks find follows.
    fn search_key(&mut self, k: Key) {
        let Some(q) = &mut self.search else { return };
        match k {
            Key::Esc => {
                self.search = None;
                self.filter.clear();
            }
            // a row was chosen with ↑↓: that one
            Key::Enter if self.look.moved => {
                self.filter = self.search.take().unwrap_or_default();
                self.open_picked();
                return;
            }
            Key::Enter => {
                self.look_more();
                self.filter = self.search.take().unwrap_or_default();
                self.focus = Focus::List;
                return;
            }
            Key::Backspace => {
                q.pop();
            }
            Key::CtrlU => q.clear(),
            Key::Char(c) => q.push(c),
            Key::Paste(p) => q.push_str(&p.replace('\n', " ")),
            Key::Up | Key::Down => {
                // move in the narrowed list without leaving the search
                let n = self.rows_len();
                self.look.moved = true;
                self.pick(if k == Key::Up { self.sel.saturating_sub(1) } else { (self.sel + 1).min(n.saturating_sub(1)) });
                return;
            }
            Key::Tab => {
                self.next_heading();
                return;
            }
            _ => return,
        }
        self.look_again();
        self.sel = usize::MAX;
        self.pick(0);
    }

    fn mouse(&mut self, m: Mouse, x: usize, y: usize) {
        let on_list = x <= self.hits.list_w;
        match m {
            Mouse::WheelUp | Mouse::WheelDown => {
                let up = m == Mouse::WheelUp;
                if on_list {
                    let n = self.rows_len();
                    self.pick(if up { self.sel.saturating_sub(1) } else { (self.sel + 1).min(n.saturating_sub(1)) });
                } else {
                    // the wheel moves the history itself: a picked message
                    // would hold it in place (as PgUp / PgDn let go too)
                    self.msel = None;
                    if up {
                        self.scroll_up(3);
                    } else if self.scroll == 0 && self.in_part() {
                        self.load_newer();
                    } else {
                        self.scroll = self.scroll.saturating_sub(3);
                    }
                }
            }
            Mouse::Right => self.focus = Focus::List,
            Mouse::Left => {
                if y == 1 {
                    if let Some(i) = self.hits.tabs.iter().position(|&(a, b)| (a..b).contains(&x)) {
                        self.switch_tab(i);
                    }
                } else if on_list {
                    if let Some(&(_, slot)) = self.hits.rows.iter().find(|&&(row, _)| y == row || y == row + 1) {
                        // a click selects; a click on the selected one opens it
                        if slot == self.sel {
                            self.open_picked();
                        } else {
                            self.pick(slot);
                        }
                    }
                } else if let Some((_, _, _, msg, ri, bi)) = self.hits.buttons.iter().find(|b| b.0 == y && (b.1..b.2).contains(&x)).cloned() {
                    // a click on a bot's button
                    let b = self.current().and_then(|c| self.chats[c].messages.iter().find(|m| m.id == msg)).and_then(|m| m.buttons.get(ri)?.get(bi).cloned());
                    if let Some(b) = b {
                        self.press_button(&msg, &b);
                    }
                } else if let Some((_, _, _, text)) = self.hits.kb.iter().find(|k| k.0 == y && (k.1..k.2).contains(&x)).cloned() {
                    // a click on the bot keyboard's key: sent as a message
                    let kept = self.draft.take();
                    self.draft.set(text);
                    self.send_draft();
                    self.draft.set(kept);
                } else if let Some((_, msg, oi)) = self.hits.polls.iter().find(|p| p.0 == y).cloned() {
                    // a click on a poll's option: a vote
                    self.focus = Focus::Chat;
                    self.vote(&msg, oi);
                } else if let Some((_, _, _, msg, emoji)) = self.hits.reactions.iter().find(|r| r.0 == y && (r.1..r.2).contains(&x)).cloned() {
                    // a click on a reaction: the same one from us (again: taken back)
                    self.focus = Focus::Chat;
                    self.react_on(&msg, &emoji);
                } else if let Some(&(_, mi)) = self.hits.quotes.iter().find(|q| q.0 == y) {
                    // a click on a quote goes to the message it quotes
                    self.focus = Focus::Chat;
                    self.jump_to_answered(Some(mi));
                } else if self.current().is_some() {
                    self.focus = Focus::Input;
                    self.read_chat();
                }
            }
        }
    }

    /// What is being written belongs to its chat: when another one is open now,
    /// its line comes back and the old one waits (it could be sent to the
    /// wrong chat otherwise). What was picked in the old chat is let go.
    fn follow_chat(&mut self) {
        self.close_opened();
        let now = self.current().map(|c| (self.chats[c].account.clone(), self.chats[c].id.clone()));
        if now == self.writing_in {
            return;
        }
        if self.picking_file {
            self.picking_file = false;
            self.draft.set(std::mem::take(&mut self.aside));
        }
        let line = Unsent {
            draft: self.draft.take(),
            reply: self.reply.take(),
            attach: self.attach.take(),
            editing: self.editing.take(),
            mentions: std::mem::take(&mut self.mentions_used),
            aside: std::mem::take(&mut self.aside),
        };
        if let Some(k) = self.writing_in.take()
            && (!line.draft.trim().is_empty() || line.reply.is_some() || line.attach.is_some())
        {
            self.unsent.insert(k, line);
        }
        if let Some(u) = now.as_ref().and_then(|k| self.unsent.remove(k)) {
            self.draft.set(u.draft);
            self.reply = u.reply;
            self.attach = u.attach;
            self.editing = u.editing;
            self.mentions_used = u.mentions;
            self.aside = u.aside;
        }
        self.writing_in = now;
        self.msel = None;
        self.find = None;
        self.new_from = None;
        self.links = None;
        self.confirm_delete = None;
        self.confirm_leave = None;
        self.button_pick = None;
        self.reacting = None;
        self.kb_sel = None;
        self.mention = None;
        self.mention_off = None;
    }

    fn switch_tab(&mut self, tab: usize) {
        let Some(&tab) = self.tabs().get(tab) else { return };
        self.tab = tab;
        if self.looking_for() {
            self.look_again();
        }
        self.sel = usize::MAX;
        self.pick(0);
    }

    fn open_chat(&mut self) {
        // a forum has no messages of its own: its topics open up instead
        if self.current().is_some_and(|c| self.chats[c].forum) {
            self.toggle_topics();
            return;
        }
        self.focus = Focus::Chat;
        self.read_chat();
    }

    /// Rows of the chat list (two per chat) or history lines on one page.
    fn page_size(&self) -> usize {
        let rows = term::size().map_or(24, |s| usize::from(s.rows));
        (rows.saturating_sub(4) / if self.focus == Focus::List { 2 } else { 1 }).max(2)
    }

    fn step_style(&mut self, forward: bool) {
        self.config.style = config::step_style(self.config.style, forward);
        self.config.save();
        let (chosen, shown) = (self.config.style, self.shown_style());
        self.say(if chosen == shown {
            format!("style: {}", chosen.name())
        } else {
            format!("style: {} (shown as {}: no picture layer in this terminal)", chosen.name(), shown.name())
        });
    }

    fn next_scale(&mut self) {
        self.config.scale = config::next_scale(self.config.scale);
        self.config.save();
        if self.tiles.is_some() {
            self.say(format!("ASCII size: {}x finer", self.config.scale));
        } else {
            self.say(format!("ASCII size: {}x finer (no picture layer in this terminal: plain text letters, size can't change)", self.config.scale));
        }
    }

    fn toggle_fill(&mut self) {
        self.config.fill = !self.config.fill;
        self.config.save();
        self.say(if self.config.fill { "pictures: filled between the letter rows" } else { "pictures: black between the letter rows" });
    }

    /// Load the selected chat's newest messages again.
    fn reload(&mut self) {
        if let Some(c) = self.current() {
            self.scroll = 0;
            self.load_history(c, false);
            self.say("reloading");
        }
    }

    /// Whether the picked message has a picture.
    fn picked_media(&self) -> bool {
        let (Some(c), Some(id)) = (self.current(), &self.msel) else { return false };
        self.chats[c].messages.iter().any(|m| &m.id == id && m.media.is_some())
    }

    /// `o`: the picked message's picture, else the newest one, in the viewer.
    fn view_picture(&mut self) {
        let Some(c) = self.current() else { return };
        let msgs = &self.chats[c].messages;
        let id = if self.picked_media() { self.msel.clone() } else { msgs.iter().rev().find(|m| m.media.is_some()).map(|m| m.id.clone()) };
        match id {
            Some(id) => self.viewer = Some(id),
            None => self.say("no picture here yet"),
        }
    }

    /// The viewer's keys: ←→ (h l j k, wheel) older/newer picture, O the
    /// desktop's viewer, z g b as in the chat, anything else closes.
    fn viewer_key(&mut self, k: Key) {
        let Some(c) = self.current() else {
            self.close_viewer();
            return;
        };
        if self.viewer_play_key(&k) {
            return;
        }
        let step = |me: &mut Self, older: bool| {
            let msgs = &me.chats[c].messages;
            let Some(at) = msgs.iter().position(|m| Some(&m.id) == me.viewer.as_ref()) else { return };
            let next = if older {
                msgs[..at].iter().rposition(|m| m.media.is_some())
            } else {
                msgs[at + 1..].iter().position(|m| m.media.is_some()).map(|i| at + 1 + i)
            };
            match next {
                Some(i) => {
                    let id = msgs[i].id.clone();
                    // the chat behind follows, so esc lands on it
                    me.msel = Some(id.clone());
                    me.viewer = Some(id);
                }
                None => me.say(if older { "no older picture loaded" } else { "this is the newest picture" }),
            }
        };
        match k {
            Key::Left | Key::Up | Key::Char('h' | 'k' | 'p') | Key::Mouse(input::Mouse::WheelUp, ..) => step(self, true),
            Key::Right | Key::Down | Key::Char('l' | 'j' | 'n') | Key::Mouse(input::Mouse::WheelDown, ..) => step(self, false),
            Key::Char('O') => {
                let keep = self.msel.clone();
                self.msel = self.viewer.clone();
                self.open_picture();
                self.msel = keep;
            }
            Key::Char('z') => self.next_scale(),
            Key::Char('g') | Key::Tab => self.step_style(true),
            Key::Char('G') | Key::BackTab => self.step_style(false),
            Key::Char('b') => self.toggle_fill(),
            Key::Mouse(..) => self.close_viewer(),
            _ => self.close_viewer(),
        }
    }

    /// `s` (ctrl-s while writing): the sticker and GIF picker for the open
    /// chat.
    fn open_picker(&mut self) {
        let Some(c) = self.current() else { return };
        let (account, chat) = (self.chats[c].account.clone(), self.chats[c].id.clone());
        let Some(h) = self.helpers.get_mut(&account) else { return };
        if account.starts_with("telegram") {
            // fresh lists every time (recent ones change as you send)
            h.send(json!({ "cmd": "stickers" }));
            self.stickers.entry(account.clone()).or_default();
        } else if account.starts_with("discord") {
            // emoji, GIFs (Tenor) and the servers' own emoji
            h.send(json!({ "cmd": "stickers" }));
            self.stickers.entry(account.clone()).or_insert_with(|| StickerLib {
                sections: vec![("emoji".into(), "emoji".into(), None), ("gifs".into(), "GIFs".into(), None)],
                ..StickerLib::default()
            });
        } else {
            // emoji only (stickers and GIFs: Telegram so far)
            self.stickers
                .entry(account.clone())
                .or_insert_with(|| StickerLib { sections: vec![("emoji".into(), "emoji".into(), None)], ..StickerLib::default() });
        }
        // back where it was last time (emoji first the very first time)
        let section = self.picker_last.get(&account).copied().unwrap_or(0);
        let n = self.stickers.get(&account).map_or(1, |l| l.sections.len());
        self.picker = Some(Picker { account, chat, section: section.min(n - 1), sel: 0, search: None });
    }

    /// Search GIFs for `query`: Discord's (Tenor) on Discord, the @gif bot on
    /// Telegram; the results become the picker's page.
    fn gif_search(&mut self, query: &str) {
        let Some(p) = self.picker.as_mut() else { return };
        p.search = None;
        let (account, chat) = (p.account.clone(), p.chat.clone());
        if query.trim().is_empty() {
            return;
        }
        let Some(h) = self.helpers.get_mut(&account) else { return };
        if account.starts_with("telegram") {
            h.send(json!({ "cmd": "inline", "chat": chat, "bot": "gif", "query": query }));
            self.inline_wait = Some((account, chat));
        } else {
            h.send(json!({ "cmd": "gif_search", "query": query }));
        }
        self.say(format!("searching GIFs: {query}…"));
    }

    /// The picker is on its emoji page.
    fn on_emoji(&self) -> bool {
        self.picker.as_ref().and_then(|p| self.stickers.get(&p.account).and_then(|l| l.sections.get(p.section))).is_some_and(|s| s.0 == "emoji")
    }

    /// The emoji page: the recent ones, then every emoji.
    fn emoji_list(&self) -> Vec<String> {
        let mut v: Vec<String> = self.recent_emoji.clone();
        for e in emoji::all() {
            if !v.iter().any(|x| x == e) {
                v.push(e.to_string());
            }
        }
        v
    }

    /// The picker's grid: (columns, rows) of items and each item's cells.
    fn picker_grid(&self, size: term::Size) -> (usize, usize, (u16, u16)) {
        let (w, h) = overlay_size(usize::from(size.cols), usize::from(size.rows));
        if self.on_emoji() {
            // emoji as pictures, three letter rows tall, a cell apart
            let rows = 3u16;
            let cols = ((f32::from(rows) * f32::from(self.cell.1.max(1)) / f32::from(self.cell.0.max(1))).round() as u16).max(4);
            return (((w - 4) / (usize::from(cols) + 1)).max(1), (h.saturating_sub(7) / (usize::from(rows) + 1)).max(1), (cols, rows));
        }
        // stickers: small squares, as many as fit; an inline bot's pictures
        // (@pic, @gif, @vid): fewer and bigger, about two rows of 4:3
        let inline = self.picker.as_ref().and_then(|p| self.stickers.get(&p.account).and_then(|l| l.sections.get(p.section))).is_some_and(|s| s.0 == "inline");
        // five across everywhere, as big as that allows: stickers square,
        // GIFs and an inline bot's pictures 4:3; at least two rows in view
        let gifs = self.picker.as_ref().and_then(|p| self.stickers.get(&p.account).and_then(|l| l.sections.get(p.section))).is_some_and(|s| s.0 == "gifs");
        // the boxes take the shape most of the section's pictures have (the
        // median height / width): wide GIFs get wide boxes, tall photos tall
        let mut shapes: Vec<f32> = self
            .picker_items()
            .map(|v| v.iter().filter(|i| i.media.w > 0 && i.media.h > 0).map(|i| i.media.h as f32 / i.media.w as f32).collect())
            .unwrap_or_default();
        shapes.sort_by(f32::total_cmp);
        let aspect = shapes.get(shapes.len() / 2).copied().unwrap_or(1.0).clamp(0.45, 1.5);
        let (cw, ch) = (f32::from(self.cell.0.max(1)), f32::from(self.cell.1.max(1)));
        // stickers four across (they want room), GIFs and pictures five
        let per = if gifs || inline { 5 } else { 4 };
        let cols = ((w.saturating_sub(4) / per).saturating_sub(1)).max(4) as f32;
        let most = (h.saturating_sub(7) / 2).saturating_sub(1).max(2) as f32;
        let rows = (cols * cw / ch * aspect).round().clamp(2.0, most) as u16;
        let cols = ((f32::from(rows) * ch / cw / aspect).round() as u16).min(cols as u16).max(4);
        let across = ((w - 4) / (usize::from(cols) + 1)).max(1);
        let down = (h.saturating_sub(7) / (usize::from(rows) + 1)).max(1);
        (across, down, (cols, rows))
    }

    fn picker_items(&self) -> Option<&Vec<PickItem>> {
        let p = self.picker.as_ref()?;
        self.stickers.get(&p.account)?.sections.get(p.section)?.2.as_ref()
    }

    fn picker_key(&mut self, k: Key) {
        let Some(size) = term::size().ok() else { return };
        let (across, _, _) = self.picker_grid(size);
        let count = if self.on_emoji() { self.emoji_list().len() } else { self.picker_items().map_or(0, Vec::len) };
        let sections = self.picker.as_ref().and_then(|p| self.stickers.get(&p.account)).map_or(1, |l| l.sections.len()).max(1);
        // searching GIFs: the keys are words
        if let Some(q) = self.picker.as_mut().and_then(|p| p.search.as_mut()) {
            match k {
                Key::Char(c) => q.push(c),
                Key::Backspace => {
                    q.pop();
                }
                Key::Enter => {
                    let query = q.clone();
                    self.gif_search(&query);
                }
                Key::Esc => {
                    if let Some(p) = self.picker.as_mut() {
                        p.search = None;
                    }
                }
                _ => {}
            }
            return;
        }
        let on_gifs = self
            .picker
            .as_ref()
            .and_then(|p| self.stickers.get(&p.account).and_then(|l| l.sections.get(p.section)))
            .is_some_and(|s| s.0 == "gifs" || s.0 == "inline");
        let Some(p) = self.picker.as_mut() else { return };
        match k {
            Key::Char('/') if on_gifs => {
                p.search = Some(String::new());
                return;
            }
            Key::Esc | Key::Char('q') => {
                // next time it opens on this page; back to writing when the
                // line has something (emoji put in)
                self.picker_last.insert(p.account.clone(), p.section);
                self.picker = None;
                if !self.draft.is_empty() {
                    self.focus = Focus::Input;
                }
            }
            Key::Tab | Key::Char(']') => {
                p.section = (p.section + 1) % sections;
                p.sel = 0;
            }
            Key::BackTab | Key::Char('[') => {
                p.section = (p.section + sections - 1) % sections;
                p.sel = 0;
            }
            Key::Left | Key::Char('h') => p.sel = p.sel.saturating_sub(1),
            Key::Right | Key::Char('l') => p.sel = (p.sel + 1).min(count.saturating_sub(1)),
            Key::Up | Key::Char('k') => p.sel = p.sel.saturating_sub(across),
            Key::Down | Key::Char('j') => p.sel = (p.sel + across).min(count.saturating_sub(1)),
            Key::Home | Key::Char('g') => p.sel = 0,
            Key::End | Key::Char('G') => p.sel = count.saturating_sub(1),
            Key::Enter => self.send_picked(),
            _ => {}
        }
        let _ = (across, count);
        self.inline_fill();
    }

    /// An inline bot's results in the picker: the next page when the picked
    /// one is near their end, or while they don't fill the picker yet.
    fn inline_fill(&mut self) {
        let Some(size) = term::size().ok() else { return };
        let (across, down, _) = self.picker_grid(size);
        let count = self.picker_items().map_or(0, Vec::len);
        let at = self.picker.as_ref().map_or(0, |p| p.sel);
        let inline = self.picker.as_ref().and_then(|p| self.stickers.get(&p.account).and_then(|l| l.sections.get(p.section))).is_some_and(|s| s.0 == "inline");
        // a screenful and a row more, or near the end of what came
        let want = at + across * 2 >= count || count < across * (down + 2);
        if inline
            && want
            && let Some(m) = &mut self.inline_more
            && !m.5
            && !m.4.is_empty()
        {
            m.5 = true;
            let (account, chat, bot, query, next) = (m.0.clone(), m.1.clone(), m.2.clone(), m.3.clone(), m.4.clone());
            if let Some(h) = self.helpers.get_mut(&account) {
                h.send(json!({ "cmd": "inline_more", "chat": chat, "bot": bot, "query": query, "offset": next }));
            }
        }
    }

    /// Send the picked sticker or GIF to the picker's chat (as an answer
    /// when one is being written).
    fn send_picked(&mut self) {
        if self.on_emoji() {
            // into the line being written; the picker stays for more
            let Some(p) = &self.picker else { return };
            let Some(e) = self.emoji_list().get(p.sel).cloned() else { return };
            self.draft.insert(&e);
            self.recent_emoji.retain(|x| *x != e);
            self.recent_emoji.insert(0, e);
            self.recent_emoji.truncate(24);
            // the picked one moved first among the recent: keep it picked
            if let Some(p) = &mut self.picker {
                p.sel = 0;
            }
            return;
        }
        let Some(p) = &self.picker else { return };
        let Some(item) = self.picker_items().and_then(|v| v.get(p.sel)).cloned() else { return };
        if let Some(t) = item.send.strip_prefix("text:") {
            // a server's emoji: into the line, the picker stays for more
            self.draft.insert(t);
            return;
        }
        let (account, chat) = (p.account.clone(), p.chat.clone());
        if let Some((qid, rid)) = item.send.strip_prefix("inline:").and_then(|r| r.split_once(':')) {
            // an inline bot's result: it sends itself
            let mut cmd = json!({ "cmd": "send_inline", "chat": chat, "query_id": qid, "result_id": rid });
            if let Some(r) = self.reply.take() {
                cmd["reply_to"] = json!(r);
            }
            if let Some(h) = self.helpers.get_mut(&account) {
                h.send(cmd);
            }
            self.draft.clear();
            self.picker = None;
            return;
        }
        let mut cmd = json!({
            "cmd": if item.gif { "send_gif" } else { "send_sticker" },
            "chat": chat,
            "file": item.send,
            "w": item.w,
            "h": item.h,
            "duration": item.duration,
            "emoji": item.emoji,
        });
        if let Some(r) = self.reply.take() {
            cmd["reply_to"] = json!(r);
        }
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(cmd);
            self.say(if item.gif { "sent a GIF" } else { "sent a sticker" });
        }
        self.picker = None;
        self.msel = None;
        self.scroll = 0;
    }

    /// The picker: section names on top, a grid of stickers or GIFs (only
    /// the picked one moves), keys at the bottom.
    fn draw_picker(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));
        let (x0, y0, w, h) = draw_overlay(out, cols, rows);
        let (across, down, (icols, irows)) = self.picker_grid(size);
        let Some(p) = &self.picker else { return };
        let (account, section, sel) = (p.account.clone(), p.section, p.sel);
        let Some(lib) = self.stickers.get(&account) else { return };
        // section names, the current one bright, scrolled to keep it in view
        let names: Vec<String> = lib.sections.iter().map(|s| s.1.clone()).collect();
        let mut line = String::new();
        let mut first = 0;
        let fits = |from: usize| names[from..=section.min(names.len() - 1)].iter().map(|n| n.width() + 3).sum::<usize>() <= w - 6;
        while first < section && !fits(first) {
            first += 1;
        }
        let mut used = 0;
        for (i, n) in names.iter().enumerate().skip(first) {
            // fit pads to 24 columns: count what shows
            let n = fit(n, 24).trim_end().to_string();
            let nw = n.width() + 3;
            if used + nw > w - 6 {
                break;
            }
            used += nw;
            if i == section {
                line.push_str(&format!("\x1b[1m{ACCENT}{}\x1b[0m   ", n.trim_end()));
            } else {
                line.push_str(&format!("{DIM}{}\x1b[0m   ", n.trim_end()));
            }
        }
        let _ = write!(out, "\x1b[{};{}H{line}", y0 + 1, x0 + 2);
        // a set's stickers come when it is first shown
        let key = lib.sections.get(section).map(|s| s.0.clone()).unwrap_or_default();
        let items = lib.sections.get(section).and_then(|s| s.2.clone());
        if items.is_none()
            && let Some(set) = key.strip_prefix("set:")
            && let Some(l) = self.stickers.get_mut(&account)
            && l.asked_sets.insert(key.clone())
            && let Some(hp) = self.helpers.get_mut(&account)
        {
            hp.send(json!({ "cmd": "sticker_set", "set": set }));
        }
        let mid = y0 + h / 2;
        if self.on_emoji() {
            let list = self.emoji_list();
            let row_of = sel / across;
            let top = row_of.saturating_sub(down - 1);
            let (ic, ir) = (usize::from(icols), usize::from(irows));
            let gap = (w - 4 - across * (ic + 1)) / 2;
            let shown: Vec<(usize, String)> = list.iter().cloned().enumerate().skip(top * across).take(across * down).collect();
            // their pictures: made once, in the background (a page and the next)
            let missing: Vec<String> = list
                .iter()
                .skip(top * across)
                .take(across * down * 2)
                .filter(|e| emojipic::ready(e).is_none() && !self.emoji_asked.contains(*e))
                .cloned()
                .collect();
            if !missing.is_empty() && self.tiles.is_some() {
                self.emoji_asked.extend(missing.iter().cloned());
                let tx = self.tx.clone();
                emojipic::make(missing, true, move || {
                    let _ = tx.send(Event { account: "emoji".into(), body: Some(json!({ "ev": "emoji_ready" })) });
                    wake::wake();
                });
            }
            for (i, e) in shown {
                let (gx, gy) = (i % across, i / across - top);
                let (x, y) = (x0 + 2 + gap + gx * (ic + 1) + 1, y0 + 3 + gy * (ir + 1));
                let drawn = emojipic::ready(&e).is_some_and(|p| self.draw_local_pic(out, p, (x - 1) as u16, (y - 1) as u16, (icols, irows)));
                if !drawn {
                    // the letter one until its picture is there
                    let _ = write!(out, "\x1b[{};{}H{e}", y + ir / 2, x + ic / 2 - 1);
                }
                if i == sel {
                    let (l, r, t, b) = (x - 1, x + ic, y.saturating_sub(1).max(y0 + 2), y + ir);
                    let _ = write!(out, "{ACCENT}\x1b[{t};{l}H┌\x1b[{t};{r}H┐\x1b[{b};{l}H└\x1b[{b};{r}H┘\x1b[0m");
                }
            }
            // the line being written, so you see what went in
            let (line, _) = input_view(&self.draft, self.draft.cursor(), w.saturating_sub(8), true);
            let _ = write!(out, "\x1b[{};{}H{ACCENT}›\x1b[39m {line}\x1b[0m", y0 + h - 2, x0 + 2);
            let _ = write!(out, "\x1b[{rows};1H\x1b[2K");
            self.bottom(out, cols, rows, "emoji", "←→↑↓ pick  enter put in the line  tab / shift-tab other pages  esc back to writing");
            return;
        }
        match &items {
            None => {
                let _ = write!(out, "\x1b[{mid};{}H{DIM}loading…\x1b[0m", x0 + w / 2 - 4);
            }
            Some(v) if v.is_empty() => {
                let _ = write!(out, "\x1b[{mid};{}H{DIM}nothing here\x1b[0m", x0 + w / 2 - 6);
            }
            Some(v) => {
                // rows of the grid scrolled to keep the picked one in view
                let row_of = sel / across;
                let top = row_of.saturating_sub(down - 1);
                let gap = (w - 4 - across * (usize::from(icols) + 1)) / 2;
                // one more row under the whole ones, cut at the frame's bottom
                let last_row = y0 + h - 4;
                for (i, item) in v.iter().enumerate().skip(top * across).take(across * (down + 1)) {
                    let (gx, gy) = ((i % across), (i / across) - top);
                    let x = x0 + 2 + gap + gx * (usize::from(icols) + 1) + 1;
                    let y = y0 + 3 + gy * (usize::from(irows) + 1);
                    let md = &item.media;
                    let (pc, pr) = fit_box(md.w.max(1), md.h.max(1), usize::from(icols), usize::from(irows), self.cell);
                    let (px, py) = (x + (usize::from(icols) - usize::from(pc)) / 2, y + (usize::from(irows) - usize::from(pr)) / 2);
                    let anim = md.anim.as_ref().map(|(f, fm)| (f.as_str(), fm.as_str(), (md.w, md.h)));
                    // only the picked one plays; the others show their first frame
                    self.freeze_anim = i != sel;
                    if py > last_row {
                        continue;
                    }
                    if md.kind == "text" {
                        // words only (a bot's text answer): its title in the box
                        for (li, l) in wrap(&item.emoji, usize::from(icols)).into_iter().take(usize::from(irows)).enumerate() {
                            if y + li <= last_row {
                                let _ = write!(out, "\x1b[{};{x}H{}", y + li, l);
                            }
                        }
                        if i == sel {
                            let (l, r, t, b) = (x - 1, x + usize::from(icols), y.saturating_sub(1).max(y0 + 2), y + usize::from(irows));
                            let _ = write!(out, "{ACCENT}\x1b[{t};{l}H┌\x1b[{t};{r}H┐\x1b[{b};{l}H└\x1b[{b};{r}H┘\x1b[0m");
                        }
                        continue;
                    }
                    let vis = pr.min((last_row + 1 - py) as u16);
                    let shown = self.draw_moving(out, &account, &md.file, anim, false, (px - 1) as u16, (py - 1) as u16, (pc, pr), 0, vis);
                    self.freeze_anim = false;
                    if !matches!(shown, Shown::Drawn) && y + usize::from(irows) / 2 <= last_row {
                        let e = if item.emoji.is_empty() { "…".to_string() } else { item.emoji.clone() };
                        let _ = write!(out, "\x1b[{};{}H{DIM}{e}\x1b[0m", y + usize::from(irows) / 2, x + usize::from(icols) / 2 - 1);
                    }
                    if i == sel {
                        // corners around the picked one
                        let (l, r, t, b) = (x - 1, x + usize::from(icols), y.saturating_sub(1).max(y0 + 2), y + usize::from(irows));
                        let _ = write!(out, "{ACCENT}\x1b[{t};{l}H┌\x1b[{t};{r}H┐\x1b[{b};{l}H└\x1b[{b};{r}H┘\x1b[0m");
                    }
                }
                if let Some(q) = self.picker.as_ref().and_then(|p| p.search.as_ref()) {
                    let _ = write!(out, "\x1b[{};{}H{ACCENT}search GIFs ›\x1b[39m {q}▏  {DIM}enter search, esc stop\x1b[0m", y0 + h - 2, x0 + 2);
                } else if let Some(item) = v.get(sel) {
                    let what = if item.gif { "GIF · / searches".to_string() } else { format!("sticker {}", item.emoji) };
                    let _ = write!(out, "\x1b[{};{}H{DIM}{} · {}/{}\x1b[0m", y0 + h - 2, x0 + 2, what, sel + 1, v.len());
                }
            }
        }
        let _ = write!(out, "\x1b[{rows};1H\x1b[2K");
        let to = if self.reply.is_some() { "enter send as the answer" } else { "enter send" };
        self.bottom(out, cols, rows, "stickers", &format!("←→↑↓ pick  tab / shift-tab next / previous set  {to}  esc close"));
    }

    /// `w`: the open chat alone over the whole window, or with the list and
    /// the info pane.
    fn toggle_layout(&mut self) {
        self.config.layout = self.config.layout.next();
        self.config.save();
        self.say(match self.config.layout {
            config::Layout::All => "layout: list, chat and info (w: next)",
            config::Layout::Info => "layout: the chat and its info (w: next)",
            config::Layout::One => "layout: the chat alone (w: next)",
        });
    }

    fn close_viewer(&mut self) {
        self.viewer = None;
        // dropping the player stops its sound and decoders
        self.playing = None;
    }

    /// yt's player keys while the viewer plays something: space, ←→ 5 s,
    /// ↑↓ a minute, + - volume, m mute. True when the key was one of them.
    fn viewer_play_key(&mut self, k: &Key) -> bool {
        let Some(p) = self.playing.as_mut().filter(|p| Some(&p.msg) == self.viewer.as_ref()) else { return false };
        let Some(pb) = p.pb.as_mut() else {
            // ended: space plays it again from the start
            if *k == Key::Char(' ') && p.ended {
                p.ended = false;
                p.at = 0.0;
                p.frame = None;
                return true;
            }
            return false;
        };
        let clock = pb.clock();
        match k {
            Key::Char(' ') => {
                let paused = pb.paused();
                pb.set_paused(!paused);
            }
            Key::Left | Key::Char('h') => pb.seek((clock - 5.0).max(0.0)),
            Key::Right | Key::Char('l') => pb.seek(clock + 5.0),
            Key::Down | Key::Char('j') => pb.seek((clock - 60.0).max(0.0)),
            Key::Up | Key::Char('k') => pb.seek(clock + 60.0),
            Key::Char('+' | '=' | '0') => {
                self.volume = (self.volume + 0.05).min(1.5);
                pb.set_volume(self.volume);
                self.say(format!("volume {:.0} %", self.volume * 100.0));
            }
            Key::Char('-' | '9') => {
                self.volume = (self.volume - 0.05).max(0.0);
                pb.set_volume(self.volume);
                self.say(format!("volume {:.0} %", self.volume * 100.0));
            }
            Key::Char('m') => {
                match self.muted_from.take() {
                    Some(v) => self.volume = v,
                    None => {
                        self.muted_from = Some(self.volume);
                        self.volume = 0.0;
                    }
                }
                pb.set_volume(self.volume);
                self.say(if self.volume == 0.0 { "muted".to_string() } else { format!("volume {:.0} %", self.volume * 100.0) });
            }
            _ => return false,
        }
        true
    }

    /// Open the picked picture (else the newest one) of the open chat in the
    /// desktop's viewer.
    fn open_picture(&mut self) {
        let Some(c) = self.current() else { return };
        let chat = &self.chats[c];
        let picked = chat.messages.iter().filter(|m| Some(&m.id) == self.msel.as_ref());
        let path = picked
            .chain(chat.messages.iter().rev())
            .filter_map(|m| m.media.as_ref())
            .find_map(|md| self.files.get(&(chat.account.clone(), md.file.clone())).cloned());
        match path {
            Some(p) => {
                let ok = std::process::Command::new("xdg-open")
                    .arg(&p)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .is_ok();
                self.say(if ok { "opened the picture outside" } else { "xdg-open is missing" });
            }
            None => self.say("no picture here yet"),
        }
    }

    fn input_key(&mut self, k: Key) {
        if self.picking_file {
            return self.file_key(k);
        }
        // the @ list: ↑↓ choose, tab / enter put the name in, esc hides it
        if let Some(m) = &mut self.mention
            && !m.people.is_empty()
        {
            let n = m.people.len();
            match k {
                Key::Up => {
                    m.sel = (m.sel + n - 1) % n;
                    return;
                }
                Key::Down => {
                    m.sel = (m.sel + 1) % n;
                    return;
                }
                Key::Tab | Key::Enter => {
                    self.put_mention();
                    return;
                }
                Key::Esc => {
                    self.mention_off = Some(m.at);
                    self.mention = None;
                    return;
                }
                _ => {}
            }
        }
        // a bot's keyboard: tab picks its keys on an empty line, enter sends one
        if let Some(ci) = self.current()
            && let Some(kb) = self.bot_keyboard(ci)
            && self.draft.is_empty()
            && self.attach.is_none()
        {
            let keys: Vec<String> = kb.into_iter().flatten().collect();
            let n = keys.len();
            match (&k, self.kb_sel) {
                (Key::Tab, s) if n > 0 => {
                    self.kb_sel = Some(s.map_or(0, |s| (s + 1) % n));
                    return;
                }
                (Key::BackTab, s) if n > 0 => {
                    self.kb_sel = Some(s.map_or(n - 1, |s| (s + n - 1) % n));
                    return;
                }
                (Key::Enter, Some(s)) if s < n => {
                    self.kb_sel = None;
                    self.draft.set(keys[s].clone());
                    self.send_draft();
                    return;
                }
                (Key::Esc, Some(_)) => {
                    self.kb_sel = None;
                    return;
                }
                _ => {}
            }
        }
        if matches!(k, Key::Char(_) | Key::Backspace) {
            self.kb_sel = None;
        }
        // "@bot words" on Telegram: the bot's results to pick from
        if k == Key::Enter && self.attach.is_none() && self.editing.is_none() && self.ask_inline() {
            return;
        }
        self.input_key_plain(k);
        self.update_mention();
        self.ask_inline_hint();
    }

    /// "@bot…" in a Telegram chat: the bot's word for its search
    /// ("Search Images"), asked once per bot.
    fn ask_inline_hint(&mut self) {
        let Some((bot, _)) = self.inline_draft() else { return };
        let Some(ci) = self.current() else { return };
        let (account, chat) = (self.chats[ci].account.clone(), self.chats[ci].id.clone());
        let key = (account.clone(), bot.to_lowercase());
        if self.inline_hints.contains_key(&key) || bot.len() < 3 {
            return;
        }
        // asked: None until the answer says otherwise
        self.inline_hints.insert(key, None);
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "inline_hint", "chat": chat, "bot": bot }));
        }
    }

    /// The line as "@bot query" in a Telegram chat: (bot, query).
    fn inline_draft(&self) -> Option<(String, String)> {
        let ci = self.current()?;
        if self.chats[ci].net != Net::Telegram {
            return None;
        }
        let rest = self.draft.strip_prefix('@')?;
        let (bot, query) = rest.split_once(' ').unwrap_or((rest, ""));
        let ok = !bot.is_empty() && bot.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        ok.then(|| (bot.to_string(), query.to_string()))
    }

    /// The hint of the inline bot being written to, when it is one.
    fn inline_hint_now(&self) -> Option<String> {
        let (bot, _) = self.inline_draft()?;
        let ci = self.current()?;
        self.inline_hints.get(&(self.chats[ci].account.clone(), bot.to_lowercase()))?.clone()
    }

    fn input_key_plain(&mut self, k: Key) {
        match k {
            Key::Esc => {
                // stop writing; an answer, file or change waiting is dropped
                self.reply = None;
                self.attach = None;
                if self.editing.take().is_some() {
                    self.draft.set(std::mem::take(&mut self.aside));
                }
                self.focus = Focus::Chat;
            }
            Key::CtrlU => self.draft.clear(),
            Key::CtrlV => self.paste_clipboard(),
            Key::CtrlS => self.open_picker(),
            Key::Char(c) => self.draft.insert(c.encode_utf8(&mut [0; 4])),
            Key::NewLine => self.draft.insert("\n"),
            Key::Left => self.draft.left(),
            Key::Right => self.draft.right(),
            Key::Home => self.draft.home(),
            Key::End => self.draft.end(),
            Key::WordLeft => self.draft.word_left(),
            Key::WordRight => self.draft.word_right(),
            Key::Delete => self.draft.delete(),
            Key::CtrlW => self.draft.delete_word(),
            Key::CtrlK => self.draft.delete_to_end(),
            // a file dropped on the window arrives as its path
            Key::Paste(p) => match dropped_file(&p) {
                Some(path) if self.draft.is_empty() || self.attach.is_none() => {
                    self.say(format!("will send {}; type a caption or press enter", path.display()));
                    self.attach = Some(path);
                }
                _ => self.draft.insert(&p),
            },
            Key::Backspace if self.draft.is_empty() && self.attach.is_some() => self.attach = None,
            Key::Backspace => self.draft.backspace(),
            Key::PageUp => self.scroll_up(10),
            Key::PageDown => self.scroll = self.scroll.saturating_sub(10),
            Key::Enter if !self.draft.trim().is_empty() || self.attach.is_some() => self.send_draft(),
            _ => {}
        }
    }

    /// The word at the cursor starting with @ (after a space or the line's
    /// start): the @ list for it, asked from the helper as it changes.
    fn update_mention(&mut self) {
        let Some(ci) = self.current() else { return };
        let cur = self.draft.cursor();
        let before = &self.draft[..cur];
        let start = before.rfind(char::is_whitespace).map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
        let word = &before[start..];
        // "/" first on the line: the bot's commands
        if start == 0 && word.starts_with('/') && !word[1..].contains('/') {
            let (account, chat) = (self.chats[ci].account.clone(), self.chats[ci].id.clone());
            let key = (account.clone(), chat.clone());
            match self.bot_commands.get(&key) {
                Some(list) if !list.is_empty() => {
                    let q = word[1..].to_lowercase();
                    let people: Vec<Suggest> = list
                        .iter()
                        .filter(|(c, _)| c.to_lowercase().starts_with(&q))
                        .map(|(c, d)| Suggest { id: "/".into(), name: format!("/{c}"), username: Some(d.clone()) })
                        .collect();
                    let sel = self.mention.as_ref().filter(|m| m.at == 0 && m.chat == chat).map_or(0, |m| m.sel.min(people.len().saturating_sub(1)));
                    self.mention = Some(MentionPick { account, chat, at: 0, query: word.to_string(), people, sel });
                }
                Some(_) => self.mention = None,
                None => {
                    if self.chats[ci].net == Net::Telegram
                        && let Some(h) = self.helpers.get_mut(&account)
                    {
                        h.send(json!({ "cmd": "commands", "chat": chat }));
                    }
                    self.bot_commands.insert(key, Vec::new());
                    self.mention = None;
                }
            }
            return;
        }
        let fits = word.starts_with('@') && !word[1..].contains('@') && word.chars().count() <= 33;
        if !fits || self.mention_off == Some(start) {
            if !fits {
                self.mention_off = None;
            }
            self.mention = None;
            return;
        }
        let query = word[1..].to_string();
        let (account, chat) = (self.chats[ci].account.clone(), self.chats[ci].id.clone());
        if self.mention.as_ref().is_some_and(|m| m.at == start && m.query == query && m.chat == chat) {
            return;
        }
        // who wrote here lately shows at once; the helper's search adds to it
        let people = self.local_people(ci, &query);
        if let Some(h) = self.helpers.get_mut(&account) {
            h.send(json!({ "cmd": "members", "chat": chat, "query": query }));
        }
        self.mention = Some(MentionPick { account, chat, at: start, query, people, sel: 0 });
    }

    /// People who wrote in chat `ci` lately (newest first), matching query:
    /// the @ list at once, before (and besides) the helper's answer.
    fn local_people(&self, ci: usize, query: &str) -> Vec<Suggest> {
        let q = query.to_lowercase();
        let mut seen = HashSet::new();
        self.chats[ci]
            .messages
            .iter()
            .rev()
            .filter(|m| !m.mine && !m.sender.is_empty() && !m.from.is_empty())
            .filter(|m| seen.insert(m.sender.clone()))
            .filter(|m| q.is_empty() || m.from.to_lowercase().contains(&q))
            .take(20)
            .map(|m| Suggest { id: m.sender.clone(), name: m.from.clone(), username: None })
            .collect()
    }

    /// The picked person in place of "@que": "@username " or "@Name ".
    fn put_mention(&mut self) {
        let Some(m) = self.mention.take() else { return };
        let Some(p) = m.people.get(m.sel) else { return };
        if p.id == "/" {
            // a bot command: in place of what was typed
            let cur = self.draft.cursor();
            self.draft.replace(0, cur, &format!("{} ", p.name));
            return;
        }
        let text = match &p.username {
            Some(u) if !u.is_empty() => format!("@{u}"),
            _ => format!("@{}", p.name),
        };
        let cur = self.draft.cursor();
        self.draft.replace(m.at, cur, &format!("{text} "));
        self.mentions_used.push((text, p.id.clone()));
    }

    /// Enter on "@bot words" in a Telegram chat: ask the bot (its answer
    /// opens the picker, or sends the line as it is when it isn't one).
    fn ask_inline(&mut self) -> bool {
        let Some(ci) = self.current() else { return false };
        if self.chats[ci].net != Net::Telegram {
            return false;
        }
        let Some(rest) = self.draft.strip_prefix('@') else { return false };
        let (bot, query) = rest.split_once(' ').unwrap_or((rest, ""));
        let picked = self.mentions_used.iter().any(|(t, _)| t.trim_start_matches('@') == bot);
        if picked || bot.is_empty() || !bot.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        let (account, chat) = (self.chats[ci].account.clone(), self.chats[ci].id.clone());
        let (bot, query) = (bot.to_string(), query.to_string());
        let Some(h) = self.helpers.get_mut(&account) else { return false };
        h.send(json!({ "cmd": "inline", "chat": chat, "bot": bot, "query": query }));
        self.say(format!("asking @{bot}…"));
        self.inline_wait = Some((account, chat));
        true
    }

    /// The input line asks for a file's path: tab completes it.
    fn file_key(&mut self, k: Key) {
        match k {
            Key::Esc => {
                self.picking_file = false;
                self.draft.set(std::mem::take(&mut self.aside));
            }
            Key::Char(c) => self.draft.insert(c.encode_utf8(&mut [0; 4])),
            Key::Paste(p) => self.draft.insert(p.trim()),
            Key::Backspace => self.draft.backspace(),
            Key::Delete => self.draft.delete(),
            Key::Left => self.draft.left(),
            Key::Right => self.draft.right(),
            Key::Home => self.draft.home(),
            Key::End => self.draft.end(),
            Key::CtrlU => self.draft.clear(),
            Key::Tab => {
                let done = complete_path(&self.draft);
                self.draft.set(done);
            }
            Key::Enter => match dropped_file(&self.draft) {
                Some(path) => {
                    self.attach = Some(path);
                    self.picking_file = false;
                    self.draft.set(std::mem::take(&mut self.aside));
                }
                None => self.say("no such file"),
            },
            _ => {}
        }
    }

    /// ctrl-v: a picture (or a copied file) from the clipboard becomes the
    /// file to send; text is pasted into the line.
    fn paste_clipboard(&mut self) {
        match clipboard() {
            Ok(Clip::File(path)) => {
                self.say(format!("will send {}; type a caption or press enter", path.display()));
                self.attach = Some(path);
            }
            Ok(Clip::Text(t)) => self.draft.insert(&t),
            Err(e) => self.say(e),
        }
    }

    /// Send the line (and the file waiting, with the line as its caption),
    /// as an answer when one is being written.
    fn send_draft(&mut self) {
        let Some(c) = self.current() else { return };
        let (account, chat) = (self.chats[c].account.clone(), self.chats[c].id.clone());
        // its helper is being started again: the text stays for then
        let down = self.accounts.iter().any(|a| a.id == account && matches!(a.state, State::Down(_)));
        let Some(h) = self.helpers.get_mut(&account).filter(|_| !down) else {
            self.say("this account is not connected");
            return;
        };
        let text = self.draft.take();
        if let Some(id) = self.editing.take() {
            let caption = self.chats[c].messages.iter().find(|m| m.id == id).is_some_and(|m| m.media.is_some());
            h.send(json!({ "cmd": "edit", "chat": chat, "message": id, "text": text, "caption": caption }));
            self.draft.set(std::mem::take(&mut self.aside));
            self.focus = Focus::Chat;
            return;
        }
        let mut cmd = match self.attach.take() {
            Some(path) => json!({ "cmd": "send_file", "chat": chat, "path": path, "caption": text }),
            None => {
                // the people picked with @ that are still in the text
                let ms: Vec<Value> =
                    self.mentions_used.iter().filter(|(t, _)| text.contains(t.as_str())).map(|(t, id)| json!({ "text": t, "id": id })).collect();
                json!({ "cmd": "send", "chat": chat, "text": text, "mentions": ms })
            }
        };
        self.mentions_used.clear();
        self.mention = None;
        if let Some(r) = self.reply.take() {
            cmd["reply_to"] = json!(r);
        }
        // it shows up when the network echoes it back
        h.send(cmd);
        self.msel = None;
        self.new_from = None;
        self.scroll = 0;
    }

    /// What the window holds, for UC_MEMSTAT (counts and sizes only).
    fn memory_report(&self) -> String {
        let (in_use, held, mapped) = malloc_counts();
        let msgs: usize = self.chats.iter().map(|c| c.messages.len() + c.context.len()).sum();
        let text: usize = self
            .chats
            .iter()
            .flat_map(|c| c.messages.iter().chain(c.context.values()).chain(c.last.iter()))
            .map(|m| m.text.len() + m.from.len() + m.id.len())
            .sum();
        let feeds: usize = self.feeds.values().map(|f| f.data.len()).sum();
        let rss = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse::<usize>().ok()))
            .unwrap_or(0);
        format!(
            "rss {} MB | malloc in use {} MB, free but held {} MB, mmapped {} MB | chats {}, messages {msgs}, their text {} KB | {} | video feeds {} MB | sticker items {}",
            rss >> 10,
            in_use >> 20,
            held >> 20,
            mapped >> 20,
            self.chats.len(),
            text >> 10,
            self.pics.stats(),
            feeds >> 20,
            self.stickers.values().map(|l| l.sections.iter().filter_map(|s| s.2.as_ref().map(Vec::len)).sum::<usize>()).sum::<usize>(),
        )
    }

    /// Select row `i` of the visible list and load its messages if needed.
    fn pick(&mut self, i: usize) {
        if i != self.sel {
            self.scroll = 0;
        }
        self.sel = i;
        self.look.wanted = None;
        if let Some(c) = self.current()
            && self.chats[c].history == History::Unloaded
        {
            self.load_history(c, false);
        }
        self.prefetch_near();
    }

    /// Messages of the chats next to the selected one, asked ahead, so
    /// opening them shows everything at once.
    fn prefetch_near(&mut self) {
        let visible = self.visible();
        let near = self.sel.saturating_sub(PREFETCH_CHATS)..(self.sel + PREFETCH_CHATS + 1).min(visible.len());
        for c in near.map(|i| visible[i]) {
            if self.chats[c].history == History::Unloaded && !self.chats[c].forum {
                self.load_history(c, false);
            }
        }
    }

    /// Ask for the pictures of chat `c`'s newest messages (stills, stickers,
    /// GIFs, avatars; not whole videos), so they are on disk before they
    /// are shown.
    fn prefetch_files(&mut self, c: usize) {
        let account = self.chats[c].account.clone();
        let mut want = Vec::new();
        for m in self.chats[c].messages.iter().rev().take(PREFETCH_MESSAGES) {
            if let Some(md) = &m.media {
                if !md.file.is_empty() {
                    want.push(md.file.clone());
                }
                if let Some((f, _)) = &md.anim {
                    want.push(f.clone());
                }
            }
            want.extend(m.avatar.iter().chain(&m.forwarded_avatar).cloned());
        }
        for f in want {
            let _ = self.file_path(&account, &f);
        }
    }

    fn load_history(&mut self, c: usize, older: bool) {
        // a forum / server row has no messages of its own
        if self.chats[c].forum {
            return;
        }
        if self.chats[c].part.is_some() {
            match self.chats[c].messages.first().map(|m| m.id.clone()) {
                Some(first) if older => return self.ask_part(c, "before", first),
                // the newest again
                _ => self.chats[c].unload(),
            }
        }
        let chat = &mut self.chats[c];
        let before = if older { chat.messages.first().map(|m| m.id.clone()) } else { None };
        if let Some(h) = self.helpers.get_mut(&chat.account) {
            let mut cmd = json!({ "cmd": "history", "chat": chat.id, "limit": 50 });
            if let Some(b) = before {
                cmd["before"] = json!(b);
            }
            h.send(cmd);
            chat.history = History::Loading;
            chat.asked_at = chat.messages.len();
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        // no further than the top: counting past it would make the way back
        // down seem stuck
        self.scroll = self.scroll.saturating_add(lines).min(self.hist_max);
        // near the top of what we have: fetch older messages
        if let Some(c) = self.current()
            && self.scroll + 40 >= self.hist_max
            && self.chats[c].history == History::Loaded
        {
            self.load_history(c, true);
        }
    }

    /// Back at the chat: its messages are read, and where the new ones start
    /// is kept.
    fn read_chat(&mut self) {
        // an older part of it says nothing of the new ones
        if self.in_part() {
            return;
        }
        if let Some(c) = self.current()
            && self.chats[c].unread > 0
        {
            // (your own don't count as unread)
            let theirs = self.chats[c].messages.iter().rev().filter(|m| !m.mine);
            self.new_from = theirs.take(self.chats[c].unread as usize).last().map(|m| m.id.clone());
        }
        self.mark_read();
    }

    /// New messages in the open chat are read as they come, when they are
    /// looked at: the window has the keyboard and isn't scrolled up.
    fn read_open(&mut self) {
        if self.focused && self.focus != Focus::List && self.scroll == 0 && matches!(self.screen, Screen::Chats) && !self.in_part() {
            self.mark_read();
        }
    }

    fn mark_read(&mut self) {
        let Some(c) = self.current() else { return };
        let chat = &mut self.chats[c];
        if chat.unread == 0 {
            return;
        }
        let Some(last) = chat.last().map(|m| m.id.clone()) else { return };
        if let Some(h) = self.helpers.get_mut(&chat.account) {
            h.send(json!({ "cmd": "read", "chat": chat.id, "message": last }));
            chat.unread = 0;
        }
    }

    fn find_chat(&self, account: &str, id: &str) -> Option<usize> {
        self.chats.iter().position(|c| c.account == account && c.id == id)
    }

    /// A chat and its topics (Telegram names the group, not the topic, when
    /// reactions change or messages go).
    fn chat_and_topics(&self, account: &str, id: &str) -> Vec<usize> {
        (0..self.chats.len()).filter(|&i| self.chats[i].account == account && (self.chats[i].id == id || self.chats[i].parent.as_deref() == Some(id))).collect()
    }

    /// "Group › topic" for a topic or thread, else the title.
    fn full_title(&self, ci: usize) -> String {
        let c = &self.chats[ci];
        let mut parts = vec![c.title.clone()];
        let mut at = c;
        while parts.len() < 5
            && let Some(p) = at.parent.as_deref().and_then(|p| self.find_chat(&at.account, p))
        {
            at = &self.chats[p];
            parts.push(at.title.clone());
        }
        parts.reverse();
        parts.join(" › ")
    }

    /// Keep the chat list sorted (highest order first) and the selection on
    /// the same chat.
    fn resort(&mut self) {
        let picked = match self.unsorted.take() {
            Some(before) => before,
            None => self.row(),
        };
        // a chat with a call going on is as new as it gets
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let live: HashSet<(String, String)> = self.chats.iter().filter(|c| self.call_is_on(c)).map(|c| (c.account.clone(), c.id.clone())).collect();
        self.chats.sort_by_key(|c| std::cmp::Reverse(if live.contains(&(c.account.clone(), c.id.clone())) { c.order.max(now) } else { c.order }));
        let was = picked.is_some();
        if !self.back_to(picked) && (was || self.row().is_none()) && self.rows_len() > 0 {
            self.sel = 0;
            if !was {
                self.scroll = 0;
            }
        }
        // load the selected chat's messages if nobody asked yet
        if let Some(c) = self.current()
            && self.chats[c].history == History::Unloaded
        {
            self.load_history(c, false);
        }
    }

    /// Sort the list when chats came, and load what is near the selection.
    fn settle(&mut self) {
        if self.unsorted.is_some() {
            self.resort();
            if matches!(self.screen, Screen::Chats) {
                self.prefetch_near();
            }
        }
    }

    fn on_chat(&mut self, account: &str, body: &Value) {
        let Some(id) = body["id"].as_str() else { return };
        if self.unsorted.is_none() {
            self.unsorted = Some(self.row());
        }
        let Some(net) = self.accounts.iter().find(|a| a.id == account).map(|a| a.net) else { return };
        if body["gone"] == true {
            // left, deleted or archived; one that is being read stays, at the end
            let reading = self.focus != Focus::List && self.current().is_some_and(|c| self.chats[c].account == account && self.chats[c].id == id);
            if !reading {
                self.chats.retain(|c| c.account != account || (c.id != id && c.parent.as_deref() != Some(id)));
                return;
            }
        }
        let last = body.get("last").filter(|l| l.is_object()).map(msg_from);
        let ci = match self.find_chat(account, id) {
            Some(ci) => ci,
            None => {
                self.chats.push(Chat::new(account, id, net));
                self.chats.len() - 1
            }
        };
        let c = &mut self.chats[ci];
        // read here, in another window or on the phone
        if c.unread > 0 && body["unread"].as_u64().unwrap_or(0) == 0 {
            self.notes.close(&(account.to_string(), id.to_string()));
        }
        c.title = body["title"].as_str().unwrap_or("").to_string();
        c.order = body["order"].as_i64().unwrap_or(0);
        c.unread = body["unread"].as_u64().unwrap_or(0) as u32;
        c.photo = body["photo"].as_str().filter(|f| !f.is_empty()).map(str::to_string);
        c.last = last;
        c.parent = body["parent"].as_str().filter(|p| !p.is_empty()).map(str::to_string);
        c.forum = body["forum"].as_bool().unwrap_or(false);
        c.threads = body["threads"].as_bool().unwrap_or(false);
        c.channel = body["channel"].as_bool().unwrap_or(false);
        c.voice = body["voice"].as_bool().unwrap_or(false);
        c.guest = false;
    }

    /// A new message or a call the hub picked this window to tell of.
    fn on_notify(&mut self, account: &str, of: &Value) {
        // (as saved: another window may have changed it)
        let how = config::Config::load().notify;
        if how == config::Notify::Off {
            return;
        }
        let s = |k: &str| of[k].as_str().unwrap_or("");
        let ci = self.find_chat(account, s("chat"));
        let photo = ci.and_then(|c| self.chats[c].photo.clone()).and_then(|f| self.file_path(account, &f));
        if s("ev") == "call" {
            let who = ci.map_or_else(|| s("who").to_string(), |c| self.full_title(c));
            self.notes.call((account.into(), CALL_NOTE.into()), &who, photo);
            return;
        }
        let from = s("from");
        let title = ci.map(|c| self.full_title(c)).filter(|t| !t.is_empty()).unwrap_or_else(|| from.to_string());
        let mut text = if how == config::Notify::Text && s("notify") == "text" { s("text").to_string() } else { "new message".into() };
        if text.trim().is_empty() {
            text = match (&of["poll"]["question"], &of["media"]["kind"]) {
                (Value::String(q), _) => format!("📊 {q}"),
                (_, Value::String(k)) => format!("[{k}]"),
                _ => "new message".into(),
            };
        }
        // (in a chat with one person the title says who)
        let line = if from.is_empty() || from == title { text } else { format!("{from}: {text}") };
        if !self.notes.message((account.into(), s("chat").into()), &title, &line, photo) {
            // no notification service: at least the terminal's bell
            self.bell = true;
        }
    }

    /// A notification was clicked: its chat, in front.
    fn open_noted(&mut self, account: &str, chat: &str) {
        notify::raise();
        if chat == CALL_NOTE {
            self.call_view = self.call.is_some();
            return;
        }
        let Some(c) = self.find_chat(account, chat) else { return };
        if matches!(self.screen, Screen::Login(_)) {
            return;
        }
        self.screen = Screen::Chats;
        (self.viewer, self.picker, self.help, self.find, self.msel) = (None, None, None, None, None);
        self.call_view = false;
        let c = &self.chats[c];
        let hit = look::Hit {
            account: account.into(),
            net: c.net,
            kind: look::Kind::Group,
            chat: chat.into(),
            user: String::new(),
            title: c.title.clone(),
            sub: String::new(),
            photo: c.photo.clone(),
            channel: c.channel,
            msg: None,
        };
        self.open_hit(hit);
    }

    /// Tells the hub what is looked at here, when that changed; what is
    /// looked at needs no notification any more.
    fn tell_looking(&mut self) {
        let open = (self.focus != Focus::List && matches!(self.screen, Screen::Chats) && !self.in_part()).then(|| self.current()).flatten();
        let (account, chat) = open.map_or_else(Default::default, |c| (self.chats[c].account.clone(), self.chats[c].id.clone()));
        let now = (account, chat, self.focused);
        if self.looking.as_ref() == Some(&now) {
            return;
        }
        self.hub.looking(&now.0, &now.1, now.2);
        if now.2 {
            self.notes.close(&(now.0.clone(), now.1.clone()));
        }
        self.looking = Some(now);
    }

    fn on_message(&mut self, account: &str, body: &Value) {
        let Some(ci) = body["chat"].as_str().and_then(|c| self.find_chat(account, c)) else { return };
        let m = msg_from(body);
        self.keep_path(account, body, &m);
        if body["context"].as_bool() == Some(true) {
            self.chats[ci].context.insert(m.id.clone(), m);
            return;
        }
        let c = &mut self.chats[ci];
        if c.part.is_some() && !c.messages.iter().any(|x| x.id == m.id) {
            // a new one doesn't come after an older part of the chat; ours
            // takes us to the end, where it is
            if m.mine && self.current() == Some(ci) {
                self.leave_part();
            }
            return;
        }
        c.put(m, body["replaces"].as_str());
    }

    /// Where a message's picture is, when it is on disk already.
    fn keep_path(&mut self, account: &str, body: &Value, m: &Message) {
        if let (Some(md), Some(path)) = (&m.media, body["media"]["path"].as_str()) {
            self.files.insert((account.to_string(), md.file.clone()), path.to_string());
        }
    }

    fn on_history_done(&mut self, account: &str, body: &Value) {
        if let Some(ci) = body["chat"].as_str().and_then(|c| self.find_chat(account, c))
            && self.chats[ci].history != History::Loading
        {
            self.prefetch_files(ci);
        }
        let Some(ci) = body["chat"].as_str().and_then(|c| self.find_chat(account, c)) else { return };
        let c = &mut self.chats[ci];
        if c.part.is_some() {
            return;
        }
        // another window's request: its messages came here too
        if c.history != History::Loading {
            if c.history == History::Unloaded {
                c.history = History::Loaded;
                c.asked_at = 0;
            }
            return;
        }
        let older = c.asked_at > 0;
        c.history = if older && c.messages.len() == c.asked_at { History::Complete } else { History::Loaded };
        self.after_history(ci);
    }

    /// More of a chat is here: on with what waited for it.
    fn after_history(&mut self, ci: usize) {
        self.continue_jump(ci);
        if self.find.as_ref().is_some_and(|f| f.looking.is_some()) && self.current() == Some(ci) {
            self.find_next(true);
        }
        self.prefetch_files(ci);
    }

    fn draw(&mut self, out: &mut Vec<u8>, size: term::Size) {
        self.pics.next_draw();
        // pictures not placed in this draw are taken off the screen at its end
        if let Some(t) = &mut self.tiles {
            t.begin();
        }
        self.animating = false;
        // a window too small for a box over it shows the chat alone
        let fits = size.cols >= 16 && size.rows >= 8;
        let call_view = fits && self.call_view && self.call.is_some();
        self.no_pics = fits && (self.viewer.is_some() || self.picker.is_some() || call_view);
        self.draw_screen(out, size);
        self.no_pics = false;
        if fits && self.viewer.is_some() {
            self.draw_viewer(out, size);
        }
        if fits && self.picker.is_some() {
            self.draw_picker(out, size);
        }
        if call_view {
            self.draw_call_view(out, size);
        }
        if let Some(t) = &mut self.tiles {
            t.end(out);
        }
    }

    /// The history of chat `ci`, bottom-aligned above `input_row`, with its
    /// pictures.
    fn draw_history(&mut self, out: &mut Vec<u8>, ci: usize, hist_x: usize, hist_w: usize, top_row: usize, input_row: usize) {
        enum Line {
            Text(String),
            /// Message text, right of the avatars, and whose it is.
            Msg(String, Option<usize>),
            /// Row `.1` of the picture of message `.0`, which is `.2` x `.3` cells.
            Pic(usize, u16, u16, u16),
        }
        // the sender's picture, two rows tall, left of each run of messages
        let aw = if hist_w >= 30 { usize::from(self.avatar_cols(2)) } else { 0 };
        let gutter = if aw > 0 { aw + 1 } else { 0 };
        let hist_w = hist_w - gutter;
        let me = self.my_name(&self.chats[ci].account);
        let c = &self.chats[ci];
        let mut lines: Vec<Line> = Vec::new();
        // (line of the header, message) for each avatar
        let mut avatars: Vec<(usize, usize)> = Vec::new();
        match c.history {
            History::Complete => lines.push(Line::Text(format!("{DIM}· start of the chat ·\x1b[0m"))),
            History::Loading => lines.push(Line::Text(format!("{DIM}loading…\x1b[0m"))),
            _ => {}
        }
        let picked = self.msel.as_ref().and_then(|id| c.messages.iter().position(|m| &m.id == id));
        // lines of the picked message, to keep it on screen
        let mut picked_lines: Option<(usize, usize)> = None;
        let mut need_ctx: Vec<String> = Vec::new();
        let mut quote_lines: HashSet<usize> = HashSet::new();
        // custom emoji reactions: (line, column, id), drawn as pictures
        let mut emoji_spots: Vec<(usize, usize, String)> = Vec::new();
        // reaction chips: (line, first column in it, past the last, message id, emoji)
        let mut chip_spots: Vec<(usize, usize, usize, String, String)> = Vec::new();
        // poll options: (line, message id, option)
        let mut poll_spots: Vec<(usize, String, usize)> = Vec::new();
        // bot buttons: (line, first column, past the last, message id, row, column)
        let mut button_spots: Vec<(usize, usize, usize, String, usize, usize)> = Vec::new();
        // pictures of whom messages were forwarded from: (line, file, name)
        let mut fwd_spots: Vec<(usize, Option<String>, String)> = Vec::new();
        let emoji_w = self.avatar_cols(1);
        let mut prev: Option<(&str, bool, i64)> = None;
        // each message's first line
        let mut firsts: Vec<usize> = Vec::with_capacity(c.messages.len());
        for (mi, m) in c.messages.iter().enumerate() {
            let first_line = lines.len();
            firsts.push(first_line);
            // a header only when the sender changes or 5 minutes pass, as messengers do
            let new_here = self.new_from.as_deref() == Some(m.id.as_str());
            if new_here {
                let side = hist_w.saturating_sub(5) / 2;
                lines.push(Line::Text(String::new()));
                lines.push(Line::Text(format!("{}{DIM}{} new {}\x1b[0m", " ".repeat(gutter), "─".repeat(side), "─".repeat(side))));
            }
            let same = !new_here && prev.is_some_and(|(f, mine, t)| f == m.from && mine == m.mine && m.time - t < 300);
            if !same {
                if !lines.is_empty() {
                    lines.push(Line::Text(String::new()));
                }
                let mine_name = if m.mine { me.clone() } else { String::new() };
                let name = if m.mine { mine_name.as_str() } else { m.from.as_str() };
                let who = if m.mine {
                    format!("{ACCENT}{}\x1b[39m", fit(name, hist_w.saturating_sub(12)).trim_end())
                } else {
                    fit(name, hist_w.saturating_sub(12)).trim_end().to_string()
                };
                // ours: the time goes with the ticks after the message (each
                // run of them), not here too
                let t = if m.mine && m.status.is_some() { String::new() } else { model::when(m.time) };
                // the member's tag after the name, dimmed, when there is room
                let room = hist_w.saturating_sub(name.width().min(hist_w.saturating_sub(12)) + t.width() + 4);
                let tag = m.tag.as_deref().filter(|_| room >= 4).map(|g| fit(g, room.min(24)).trim_end().to_string()).unwrap_or_default();
                let tag_w = if tag.is_empty() { 0 } else { tag.width() + 2 };
                // the time ends where everyone's times end, the tick column after it
                let gap = hist_w.saturating_sub(name.width().min(hist_w.saturating_sub(12)) + tag_w + t.width() + TICK_W);
                if aw > 0 {
                    avatars.push((lines.len(), mi));
                }
                let tag = if tag.is_empty() { tag } else { format!("  {DIM}{tag}\x1b[39m") };
                lines.push(Line::Msg(format!("\x1b[1m{who}\x1b[22m{tag}{}{DIM}{t}\x1b[0m", " ".repeat(gap)), Some(mi)));
            }
            // what it answers: the sender and the start of that message
            if let Some(rid) = &m.reply_to {
                let target = c.messages.iter().rev().find(|x| &x.id == rid).or_else(|| c.context.get(rid));
                let said = match target {
                    Some(t) => {
                        let who = if t.mine { me.clone() } else { t.from.clone() };
                        let text = m.quote.clone().unwrap_or_else(|| t.text.replace('\n', " "));
                        format!("{who}: {text}")
                    }
                    None => {
                        need_ctx.push(rid.clone());
                        m.quote.clone().unwrap_or_else(|| "…".into())
                    }
                };
                quote_lines.insert(lines.len());
                lines.push(Line::Msg(format!("{ACCENT}┃\x1b[39m {DIM}{}\x1b[0m", fit(&said, hist_w.saturating_sub(2)).trim_end()), Some(mi)));
            }
            // forwarded: from whom, above what it says
            if let Some(f) = &m.forwarded {
                if f.is_empty() {
                    lines.push(Line::Msg(format!("{DIM}↪ forwarded\x1b[0m"), Some(mi)));
                } else {
                    // their picture (one row tall), then the words
                    let pw = usize::from(emoji_w);
                    fwd_spots.push((lines.len(), m.forwarded_avatar.clone(), f.clone()));
                    let what = format!(
                        "{DIM}↪\x1b[0m {}{DIM}{}\x1b[0m",
                        " ".repeat(pw + 1),
                        fit(&format!("forwarded from {f}"), hist_w.saturating_sub(pw + 3)).trim_end()
                    );
                    lines.push(Line::Msg(what, Some(mi)));
                }
            }
            let reaction_line = (!m.reactions.is_empty()).then(|| reaction_chips(&m.reactions, usize::from(emoji_w)));
            match &m.media {
                Some(md) if md.sound_only() => {
                    let len = md.play.as_ref().map_or(String::new(), |p| format!(" {}", clock_text(f64::from(p.duration))));
                    let what = if md.kind == "voice" { "🎤 voice message" } else { "♪ audio" };
                    lines.push(Line::Msg(format!("{ACCENT}▶\x1b[39m {what}{DIM}{len}  (enter plays)\x1b[0m"), Some(mi)));
                    let caption = m.caption();
                    if !caption.is_empty() && !caption.starts_with('[') {
                        for l in wrap(caption, hist_w) {
                            lines.push(Line::Msg(l, Some(mi)));
                        }
                    }
                }
                Some(md) => {
                    let (cols, rows) = pic_box(md, hist_w, self.cell);
                    lines.extend((0..rows).map(|r| Line::Pic(mi, r, cols, rows)));
                    if matches!(md.kind.as_str(), "video" | "round") {
                        let len = md.play.as_ref().map_or(String::new(), |p| format!(" {}", clock_text(f64::from(p.duration))));
                        let what = if md.kind == "round" { "video message" } else { "video" };
                        lines.push(Line::Msg(format!("{DIM}▶ {what}{len}  (enter plays)\x1b[0m"), Some(mi)));
                    }
                    let caption = m.caption();
                    if !caption.is_empty() {
                        lines.extend(wrap(caption, hist_w).into_iter().map(|l| Line::Msg(l, Some(mi))));
                    }
                }
                None if m.poll.is_some() => {
                    let p = m.poll.as_ref().expect("checked");
                    let kind = if p.quiz { "quiz" } else { "poll" };
                    for l in wrap(&format!("📊 {}", p.question), hist_w) {
                        lines.push(Line::Msg(format!("\x1b[1m{l}\x1b[22m"), Some(mi)));
                    }
                    // results once there are votes (Telegram shows them after yours)
                    let show = p.total > 0 && (p.closed || p.options.iter().any(|o| o.mine) || p.options.iter().any(|o| o.votes > 0));
                    for (oi, o) in p.options.iter().enumerate() {
                        let mark = match (o.mine, p.multiple) {
                            (true, true) => "☑",
                            (false, true) => "☐",
                            (true, false) => "◉",
                            (false, false) => "○",
                        };
                        let num = if oi < 9 { format!("{}", oi + 1) } else { " ".into() };
                        let tail = if show { format!(" {DIM}{}%\x1b[0m", o.percent) } else { String::new() };
                        let text_w = hist_w.saturating_sub(if show { 22 } else { 6 });
                        let colour = if o.mine { ACCENT } else { "" };
                        poll_spots.push((lines.len(), m.id.clone(), oi));
                        lines.push(Line::Msg(format!("{DIM}{num}\x1b[0m {colour}{mark} {}\x1b[0m{tail}", fit(&o.text, text_w).trim_end()), Some(mi)));
                        if show {
                            let w = 14usize;
                            let full = (o.percent as usize * w).div_ceil(100).min(w);
                            lines.push(Line::Msg(format!("    {colour}{}{DIM}{}\x1b[0m", "█".repeat(full), "░".repeat(w - full)), Some(mi)));
                        }
                    }
                    let foot = if p.readonly {
                        format!("{kind} · vote on your phone")
                    } else if p.closed {
                        format!("{kind} closed · {} votes", p.total)
                    } else {
                        format!("{} votes · 1-9 or a click votes{}", p.total, if p.multiple { " (several allowed)" } else { "" })
                    };
                    lines.push(Line::Msg(format!("{DIM}{foot}\x1b[0m"), Some(mi)));
                }
                None => {
                    let mut text = wrap(m.text.trim_end(), hist_w);
                    if m.edited {
                        // "edited" after the last line, or under it when it is full
                        match text.last_mut() {
                            Some(last) if last.width() + 9 <= hist_w => last.push_str(&format!(" {DIM}edited\x1b[0m")),
                            _ => text.push(format!("{DIM}edited\x1b[0m")),
                        }
                    }
                    lines.extend(text.into_iter().map(|l| Line::Msg(l, Some(mi))));
                }
            }
            // ours: its own time and how far it got, at the end of its last
            // line, as phones show it (each message, not only the header's)
            // a run of ours with the same time and the same ticks shows them
            // once, on its last message
            let same_as_next = c
                .messages
                .get(mi + 1)
                .is_some_and(|n| n.mine && n.from == m.from && n.time - m.time < 300 && n.status == m.status && model::when(n.time) == model::when(m.time));
            if m.mine
                && !same_as_next
                && let Some((mark, mw)) = m.status.as_deref().and_then(status_mark).map(|(mk, w)| {
                    let t = model::when(m.time);
                    let not = if m.status.as_deref() == Some("failed") { format!("{ACCENT}not sent\x1b[0m ") } else { String::new() };
                    let nw = if not.is_empty() { 0 } else { 9 };
                    (format!("{not}{DIM}{t}\x1b[0m {mk}"), nw + t.width() + 1 + w)
                })
            {
                let last = lines.iter().rposition(|l| matches!(l, Line::Msg(_, Some(x)) if *x == mi));
                // at the right edge, under the header's time
                match last.filter(|&i| i >= first_line) {
                    Some(i) if matches!(&lines[i], Line::Msg(t, _) if shown_width(t.trim_end()) + mw < hist_w) => {
                        if let Line::Msg(t, _) = &mut lines[i] {
                            // the line may come padded to the width: its words only
                            let kept = t.trim_end().len();
                            t.truncate(kept);
                            let pad = hist_w.saturating_sub(shown_width(t) + mw);
                            t.push_str(&" ".repeat(pad));
                            t.push_str(&mark);
                        }
                    }
                    _ => lines.push(Line::Msg(format!("{}{mark}", " ".repeat(hist_w.saturating_sub(mw))), Some(mi))),
                }
            }
            // a bot's buttons: rows of boxes across the width
            for (ri, row) in m.buttons.iter().enumerate() {
                let n = row.len().max(1);
                let each = (hist_w.saturating_sub(n - 1) / n).max(4);
                let mut line = String::new();
                for (bi, b) in row.iter().enumerate() {
                    let flat: usize = m.buttons[..ri].iter().map(Vec::len).sum::<usize>() + bi;
                    let picked = self.button_pick.as_ref().is_some_and(|(id, sel)| *id == m.id && *sel == flat);
                    let label = fit(&b.text, each.saturating_sub(2)).trim_end().to_string();
                    let lw = label.width();
                    let pad = each.saturating_sub(lw);
                    let x0 = bi * (each + 1);
                    let mark = if b.kind == "url" { "↗" } else { "" };
                    let style = if picked { REACT_MINE } else { REACT_OTHER };
                    let body = format!("{}{label}{mark}{}", " ".repeat(pad / 2), " ".repeat(pad - pad / 2 - mark.width().min(pad - pad / 2)));
                    if bi > 0 {
                        line.push(' ');
                    }
                    line.push_str(&format!("{style}{body}\x1b[0m"));
                    button_spots.push((lines.len(), x0, x0 + each, m.id.clone(), ri, bi));
                }
                lines.push(Line::Msg(line, Some(mi)));
            }
            if let Some(chips) = reaction_line {
                // where each chip lands (as wrap_chips lays them out)
                let (mut l, mut used) = (0, 0);
                for ((_, cw, _), r) in chips.iter().zip(&m.reactions) {
                    if used > 0 && used + 1 + cw > hist_w {
                        l += 1;
                        used = 0;
                    }
                    if used > 0 {
                        used += 1;
                    }
                    chip_spots.push((lines.len() + l, used, used + cw, m.id.clone(), r.emoji.clone()));
                    used += cw;
                }
                let (chip_lines, at) = wrap_chips(&chips, hist_w);
                for (l, x, id) in at {
                    emoji_spots.push((lines.len() + l, x, id));
                }
                lines.extend(chip_lines.into_iter().map(|l| Line::Msg(l, Some(mi))));
            }
            if picked == Some(mi) {
                picked_lines = Some((first_line, lines.len()));
            }
            prev = Some((&m.from, m.mine, m.time));
        }
        let room = input_row.saturating_sub(top_row + 1);
        // keep the picked message in view (its top when it is taller than the pane)
        let mut scroll = self.scroll;
        // the line that was lowest stays lowest, whatever happened below it
        if let Some((chat, msg, line, at)) = &self.held
            && *at == scroll
            && scroll > 0
            && *chat == c.id
            && let Some(i) = c.messages.iter().position(|m| m.id == *msg)
        {
            let next = firsts.get(i + 1).copied().unwrap_or(lines.len());
            scroll = lines.len() - (firsts[i] + line + 1).min(next);
        }
        if let Some((first, last)) = picked_lines {
            let total = lines.len();
            let end = total.saturating_sub(scroll);
            if last > end {
                scroll = total - last;
            }
            let end = total.saturating_sub(scroll);
            if first < end.saturating_sub(room) {
                scroll = total.saturating_sub((first + room).min(total));
            }
        }
        let end = lines.len().saturating_sub(scroll.min(lines.len().saturating_sub(room)));
        let start = end.saturating_sub(room);
        let top = input_row - 1 - (end - start); // bottom-aligned, one blank row above the input
        // text now; pictures after, each from its first visible row
        let mut pics: Vec<(model::Media, u16, u16, usize, u16, u16)> = Vec::new();
        let mut quote_rows = Vec::new();
        for (i, l) in lines[start..end].iter().enumerate() {
            if let (true, Line::Msg(_, Some(mi))) = (quote_lines.contains(&(start + i)), l) {
                quote_rows.push((top + i, *mi));
            }
            match l {
                Line::Text(s) => {
                    let _ = write!(out, "\x1b[{};{hist_x}H{s}", top + i);
                }
                Line::Msg(s, mi) => {
                    if picked.is_some() && *mi == picked {
                        // the picked message: a bar and a background
                        let _ = write!(out, "\x1b[{};{}H{ACCENT}▌\x1b[0m{SELECT_BG}{}", top + i, hist_x + gutter - 1, " ".repeat(hist_w));
                        let _ = write!(out, "\x1b[{};{}H{SELECT_BG}{s}\x1b[0m", top + i, hist_x + gutter);
                    } else {
                        let _ = write!(out, "\x1b[{};{}H{s}", top + i, hist_x + gutter);
                    }
                }
                &Line::Pic(mi, r, cols, rows) => {
                    if picked == Some(mi) {
                        let _ = write!(out, "\x1b[{};{}H{ACCENT}▌\x1b[0m", top + i, hist_x + gutter - 1);
                    }
                    if pics.last().is_some_and(|p| p.3 + usize::from(p.2) == top + i && r > 0) {
                        pics.last_mut().expect("checked").2 += 1;
                    } else if let Some(md) = &c.messages[mi].media {
                        pics.push((md.clone(), r, 1, top + i, cols, rows));
                    }
                }
            }
        }
        let account = c.account.clone();
        // avatars on their header line and the one under it
        let faces: Vec<(Option<String>, String, usize, u16, u16)> = avatars
            .iter()
            .filter(|&&(at, _)| at + 2 > start && at < end)
            .map(|&(at, mi)| {
                let m = &c.messages[mi];
                let first = at.max(start);
                let shown = (at + 2).min(end) - first;
                (m.avatar.clone(), m.from.clone(), top + (first - start), (first - at) as u16, shown as u16)
            })
            .collect();
        let chat_id = c.id.clone();
        // the history's real top: scrolling stops there (older messages load)
        self.hist_max = lines.len().saturating_sub(room);
        self.scroll = scroll.min(self.hist_max);
        self.held = firsts
            .partition_point(|&f| f < end)
            .checked_sub(1)
            .filter(|_| self.scroll > 0)
            .map(|i| (chat_id.clone(), c.messages[i].id.clone(), end - 1 - firsts[i], self.scroll));
        self.hits.quotes = quote_rows;
        self.hits.buttons = button_spots
            .into_iter()
            .filter(|s| (start..end).contains(&s.0))
            .map(|(li, a, b, id, r, c)| (top + (li - start), hist_x + gutter + a, hist_x + gutter + b, id, r, c))
            .collect();
        self.hits.polls = poll_spots.into_iter().filter(|s| (start..end).contains(&s.0)).map(|(li, id, oi)| (top + (li - start), id, oi)).collect();
        self.hits.reactions = chip_spots
            .into_iter()
            .filter(|s| (start..end).contains(&s.0))
            .map(|(li, a, b, msg, e)| (top + (li - start), hist_x + gutter + a, hist_x + gutter + b, msg, e))
            .collect();
        // answers to messages not loaded here: ask for those once
        for rid in need_ctx {
            if self.asked_ctx.insert((account.clone(), chat_id.clone(), rid.clone()))
                && let Some(h) = self.helpers.get_mut(&account)
            {
                h.send(json!({ "cmd": "get", "chat": chat_id, "message": rid }));
            }
        }
        for (li, file, name) in fwd_spots.into_iter().filter(|s| (start..end).contains(&s.0)) {
            let row = top + (li - start);
            self.draw_avatar(out, &account, file.as_deref(), &name, (hist_x - 1 + gutter + 2) as u16, (row - 1) as u16, 1, 0, 1);
        }
        for (file, name, row, skip, shown) in faces {
            self.draw_avatar(out, &account, file.as_deref(), &name, (hist_x - 1) as u16, (row - 1) as u16, 2, skip, shown);
        }
        for (md, skip, shown, row, cols, rows) in pics {
            self.draw_pic(out, &account, &md, (hist_x - 1 + gutter) as u16, (row - 1) as u16, (cols, rows), skip, shown);
        }
        let at = emoji_spots.into_iter().filter(|s| (start..end).contains(&s.0)).map(|(li, x, id)| (top + (li - start), hist_x - 1 + gutter + x, id)).collect();
        self.draw_custom_emoji(out, &account, at);
    }

    /// Custom emoji (reactions) at (1-based row, 0-based column, id): their
    /// stickers, asked for once.
    fn draw_custom_emoji(&mut self, out: &mut Vec<u8>, account: &str, at: Vec<(usize, usize, String)>) {
        let w = self.avatar_cols(1);
        let mut ask: Vec<String> = Vec::new();
        for (row, x, id) in at {
            match self.custom_emoji.get(&(account.to_string(), id.clone())).cloned() {
                Some(md) => {
                    let anim = md.anim.as_ref().map(|(f, fmt)| (f.as_str(), fmt.as_str(), (md.w, md.h)));
                    self.draw_moving(out, account, &md.file, anim, false, x as u16, (row - 1) as u16, (w, 1), 0, 1);
                }
                None => {
                    if self.asked_ctx.insert((account.to_string(), id.clone(), "emoji".into())) {
                        ask.push(id);
                    }
                }
            }
        }
        if !ask.is_empty()
            && let Some(h) = self.helpers.get_mut(account)
        {
            h.send(json!({ "cmd": "custom_emoji", "ids": ask.join(",") }));
        }
    }

    /// Rows `skip..skip+shown` of a message picture at the 0-based cell
    /// (`col`, `row`), or a note while it loads.
    #[allow(clippy::too_many_arguments)]
    fn draw_pic(&mut self, out: &mut Vec<u8>, account: &str, md: &model::Media, col: u16, row: u16, size: (u16, u16), skip: u16, shown: u16) {
        let anim = md.anim.as_ref().map(|(f, fmt)| (f.as_str(), fmt.as_str(), (md.w, md.h)));
        let note = match self.draw_moving(out, account, &md.file, anim, md.kind == "round", col, row, size, skip, shown) {
            Shown::Drawn => return,
            Shown::Waiting => format!("[{}…]", md.kind),
            Shown::Failed => format!("[{}: can't show it]", md.kind),
        };
        let _ = write!(out, "\x1b[{};{}H{DIM}{note}\x1b[0m", row + 1, col + 1);
    }

    /// A profile picture, `rows` tall, at the 0-based cell (`col`, `row`);
    /// rows `skip..skip+shown` of it. Without one (or while it loads): the
    /// name's first letter on a colour of its own, as messengers do.
    #[allow(clippy::too_many_arguments)]
    fn draw_avatar(&mut self, out: &mut Vec<u8>, account: &str, file: Option<&str>, name: &str, col: u16, row: u16, rows: u16, skip: u16, shown: u16) {
        let cols = self.avatar_cols(rows);
        if let Some(f) = file
            && self.draw_file(out, account, f, col, row, (cols, rows), skip, shown) == Shown::Drawn
        {
            return;
        }
        let [r, g, b] = name_colour(name);
        // the initials as a picture, centred to the pixel
        if self.tiles.is_some()
            && let Some(path) = letters::picture(name, [r, g, b])
        {
            let style = self.shown_style();
            let (scale, fill) = (self.config.scale, if self.config.fill { 0.55 } else { 0.0 });
            let key = format!("letters/{}/{cols}x{rows}/{style:?}/{scale}/{fill}", path.display());
            if !self.pics.failed(&key) {
                let job = pics::Job { key: key.clone(), path, cols, rows, cell: self.cell, style, scale, fill, anim: None, round: false };
                if self.pics.get(job).is_some() && self.show(out, &key, 0, col, row, (cols, rows), skip, shown) == Shown::Drawn {
                    return;
                }
            }
        }
        let letter: String = name.chars().find(|c| c.is_alphanumeric()).map_or("?".into(), |c| c.to_uppercase().collect());
        for i in 0..shown {
            let mid = skip + i == (rows - 1) / 2;
            let text = if mid {
                fit(&format!("{}{letter}", " ".repeat(usize::from(cols.saturating_sub(1)) / 2)), usize::from(cols))
            } else {
                " ".repeat(usize::from(cols))
            };
            let _ = write!(out, "\x1b[{};{}H\x1b[48;2;{r};{g};{b}m\x1b[1;38;2;240;240;240m{text}\x1b[0m", row + i + 1, col + 1);
        }
    }

    /// A picture file of ours (an emoji's) in the user's style, `size`
    /// cells at the 0-based cell (`col`, `row`); false until it is drawn.
    fn draw_local_pic(&mut self, out: &mut Vec<u8>, path: std::path::PathBuf, col: u16, row: u16, (cols, rows): (u16, u16)) -> bool {
        if self.tiles.is_none() {
            return false;
        }
        let style = self.shown_style();
        let (scale, fill) = (self.config.scale, if self.config.fill { 0.55 } else { 0.0 });
        let key = format!("local/{}/{cols}x{rows}/{style:?}/{scale}/{fill}", path.display());
        if self.pics.failed(&key) {
            return false;
        }
        let job = pics::Job { key: key.clone(), path, cols, rows, cell: self.cell, style, scale, fill, anim: None, round: false };
        self.pics.get(job).is_some() && self.show(out, &key, 0, col, row, (cols, rows), 0, rows) == Shown::Drawn
    }

    /// How many columns a square picture `rows` tall takes.
    fn avatar_cols(&self, rows: u16) -> u16 {
        let (cw, ch) = (f32::from(self.cell.0.max(1)), f32::from(self.cell.1.max(1)));
        ((f32::from(rows) * ch / cw).round() as u16).max(2)
    }

    /// Where a helper file is on disk; asks the helper for it (once) when
    /// it isn't there yet.
    fn file_path(&mut self, account: &str, file: &str) -> Option<String> {
        let fkey = (account.to_string(), file.to_string());
        if let Some(p) = self.files.get(&fkey) {
            return Some(p.clone());
        }
        if self.asked.insert(fkey)
            && let Some(h) = self.helpers.get_mut(account)
        {
            h.send(json!({ "cmd": "download", "file": file }));
        }
        None
    }

    /// Rows `skip..skip+shown` of the picture in helper file `file`, drawn
    /// into `cols` x `rows` cells at the 0-based cell (`col`, `row`). Asks the
    /// helper for the file and the worker for the drawing when missing.
    #[allow(clippy::too_many_arguments)]
    fn draw_file(&mut self, out: &mut Vec<u8>, account: &str, file: &str, col: u16, row: u16, size: (u16, u16), skip: u16, shown: u16) -> Shown {
        self.draw_moving(out, account, file, None, false, col, row, size, skip, shown)
    }

    /// As `draw_file`, playing `anim` (file id, format, pixel size) once it
    /// is ready; the still picture until then. Lottie (tgs) stays still.
    #[allow(clippy::too_many_arguments)]
    fn draw_moving(
        &mut self,
        out: &mut Vec<u8>,
        account: &str,
        file: &str,
        anim: Option<(&str, &str, (u32, u32))>,
        round: bool,
        col: u16,
        row: u16,
        (cols, rows): (u16, u16),
        skip: u16,
        shown: u16,
    ) -> Shown {
        let style = self.shown_style();
        let scale = self.config.scale;
        let fill = if self.config.fill { 0.55 } else { 0.0 };
        let mut job = None;
        if let Some((af, format, px)) = anim
            && let Some(path) = self.file_path(account, af)
        {
            let key = format!("{path}/anim/{cols}x{rows}/{style:?}/{scale}/{fill}/{round}");
            if !self.pics.failed(&key) {
                job = Some(pics::Job { key, path: path.into(), cols, rows, cell: self.cell, style, scale, fill, anim: Some((format.to_string(), px)), round });
            }
        }
        if let Some(j) = job {
            let key = j.key.clone();
            if let Some(d) = self.pics.get(j).map(|p| p.delay_ms.max(16)) {
                let ms = if self.freeze_anim {
                    0
                } else {
                    self.anim_delay = if self.animating { self.anim_delay.min(d) } else { d };
                    self.animating = true;
                    self.clock.elapsed().as_millis() as u64
                };
                return self.show(out, &key, ms, col, row, (cols, rows), skip, shown);
            }
        }
        if file.is_empty() {
            return Shown::Waiting;
        }
        let Some(path) = self.file_path(account, file) else { return Shown::Waiting };
        // by its place on disk: file ids are the helper's own, and one
        // started again gives them to other pictures
        let key = format!("{path}/{cols}x{rows}/{style:?}/{scale}/{fill}/{round}");
        if self.pics.failed(&key) {
            return Shown::Failed;
        }
        let job = pics::Job { key: key.clone(), path: path.into(), cols, rows, cell: self.cell, style, scale, fill, anim: None, round };
        if self.pics.get(job).is_none() {
            return Shown::Waiting;
        }
        self.show(out, &key, 0, col, row, (cols, rows), skip, shown)
    }

    /// Put a drawn picture (its frame at `ms`) on the screen.
    #[allow(clippy::too_many_arguments)]
    fn show(&mut self, out: &mut Vec<u8>, key: &str, ms: u64, col: u16, row: u16, (cols, rows): (u16, u16), skip: u16, shown: u16) -> Shown {
        if self.no_pics {
            return Shown::Drawn;
        }
        let style = self.shown_style();
        let Some((version, pic)) = self.pics.frame(key, ms) else { return Shown::Waiting };
        let fine = pic.fine;
        let frame = &pic.frame;
        // the layer under the letters (kitty terminals), then the letters
        let mut sent = false;
        if let Some(t) = &mut self.tiles
            && (frame.layer.is_some() || pic.layer_dropped)
        {
            // a fine (smaller letters) layer covers the whole box
            let (lc, lr) = if fine { (cols, rows) } else { (frame.cols, frame.layer_rows) };
            if !t.place(out, key, version, frame.layer.as_ref(), col, row, lc, lr, skip, shown) {
                // its pixels were let go and the terminal lost it: draw again
                self.pics.forget(key);
                return Shown::Waiting;
            }
            sent = version == 0;
        }
        // a still in the terminal: our copy of its pixels isn't needed
        if sent {
            self.pics.drop_layer(key);
        }
        let Some((_, pic)) = self.pics.frame(key, ms) else { return Shown::Waiting };
        let frame = &pic.frame;
        if style != underlay::Style::Image && !fine {
            write_cells(out, frame, col, row, skip, shown);
        }
        Shown::Drawn
    }

    /// The viewer: a box over 90 % of the window with the picture as big as
    /// fits, who sent it and the caption under it.
    fn draw_viewer(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));
        let found = self.current().and_then(|c| {
            let ch = &self.chats[c];
            let all: Vec<usize> = (0..ch.messages.len()).filter(|&i| ch.messages[i].media.is_some()).collect();
            let at = all.iter().position(|&i| Some(&ch.messages[i].id) == self.viewer.as_ref())?;
            let m = &ch.messages[all[at]];
            Some((ch.account.clone(), m.media.clone()?, m.from.clone(), m.caption().to_string(), at + 1, all.len()))
        });
        let Some((account, md, from, caption, n, total)) = found else {
            self.close_viewer();
            return;
        };
        let (x0, y0, w, h) = draw_overlay(out, cols, rows);
        // the picture, centred above two text lines (three when it plays)
        let msg = self.viewer.clone().unwrap_or_default();
        let playable = md.playable();
        let (bw, bh) = (w - 4, h.saturating_sub(if playable { 6 } else { 5 }).max(1));
        let mid = y0 + 1 + bh / 2;
        // a video's own size once known (the still may be smaller or cut)
        let probed = self.playing.as_ref().filter(|p| p.msg == msg).and_then(|p| p.probe).filter(|p| p.video && p.w > 0);
        let (vw, vh) = probed.map_or((md.w, md.h), |p| (p.w, p.h));
        let (pc, pr) = if md.kind == "round" { fit_box(1, 1, bw, bh, self.cell) } else { fit_box(vw, vh, bw, bh, self.cell) };
        let px = x0 + 2 + (bw - usize::from(pc)) / 2;
        let py = y0 + 1 + (bh - usize::from(pr)) / 2;
        let mut shown = Shown::Waiting;
        if playable {
            let status = self.play(&account, &msg, &md);
            if self.draw_playing(out, &md, (px - 1) as u16, (py - 1) as u16, (pc, pr)) {
                shown = Shown::Drawn;
            }
            let bar_w = w.saturating_sub(44).max(10);
            let _ = write!(out, "\x1b[{};{}H{}", y0 + h - 4, x0 + 2, fit(&status.bar(bar_w), w - 4 + 40));
        }
        if md.sound_only() {
            let label = if md.kind == "voice" { "🎤 voice message" } else { "♪ audio" };
            let _ = write!(out, "\x1b[{mid};{}H\x1b[1m{label}\x1b[0m", x0 + w / 2 - label.width() / 2);
            shown = Shown::Drawn;
        }
        if !matches!(shown, Shown::Drawn) {
            let anim = md.anim.as_ref().map(|(f, fm)| (f.as_str(), fm.as_str(), (md.w, md.h)));
            shown = self.draw_moving(out, &account, &md.file, anim, md.kind == "round", (px - 1) as u16, (py - 1) as u16, (pc, pr), 0, pr);
        }
        match shown {
            Shown::Drawn => {}
            Shown::Waiting => {
                let _ = write!(out, "\x1b[{mid};{}H{DIM}loading…\x1b[0m", x0 + w / 2 - 4);
            }
            Shown::Failed => {
                let _ = write!(out, "\x1b[{mid};{}H{DIM}can't draw this one (O opens it outside)\x1b[0m", x0 + 2);
            }
        }
        let text_w = w - 4;
        let head = format!("{from}  {DIM}{n}/{total}\x1b[0m");
        let _ = write!(out, "\x1b[{};{}H\x1b[1m{}\x1b[0m", y0 + h - 3, x0 + 2, fit(&head, text_w + 6));
        if !caption.is_empty() {
            let _ = write!(out, "\x1b[{};{}H{}", y0 + h - 2, x0 + 2, fit(caption.lines().next().unwrap_or(""), text_w));
        }
        let _ = write!(out, "\x1b[{rows};1H\x1b[2K");
        let hints = if playable {
            "space pause  ←→ 5 s  ↑↓ 1 min  +- volume  m mute  n p next/previous  esc close"
        } else {
            "←→ older/newer  O open outside  z scale  g style  esc close"
        };
        self.bottom(out, cols, rows, if playable { "playing" } else { "picture" }, hints);
    }

    /// Keep the viewer's media playing: download it, start the player, take
    /// its frames. What to show in the bar.
    fn play(&mut self, account: &str, msg: &str, md: &model::Media) -> PlayStatus {
        let Some(play) = md.play.clone() else { return PlayStatus::default() };
        if self.playing.as_ref().is_none_or(|p| p.msg != msg || p.account != account) {
            self.playing = Some(Playing {
                account: account.to_string(),
                msg: msg.to_string(),
                pb: None,
                probe: None,
                frame: None,
                version: 0,
                drawn: None,
                mask: None,
                ended: false,
                error: None,
                at: 0.0,
            });
        }
        let duration = f64::from(play.duration);
        let Some(path) = self.file_path(account, &play.file) else {
            self.animating = true;
            self.anim_delay = self.anim_delay.min(250);
            let mb = play.size as f64 / 1e6;
            return PlayStatus {
                note: Some(if mb >= 0.1 { format!("downloading {mb:.1} MB…") } else { "downloading…".into() }),
                duration,
                ..Default::default()
            };
        };
        let volume = self.volume;
        let p = self.playing.as_mut().expect("set above");
        if p.pb.is_none() && !p.ended && p.error.is_none() {
            let probe = probe_media(&path);
            p.probe = probe;
            match probe {
                None => p.error = Some("can't read this file".into()),
                Some(pr) => {
                    let video = pr.video && !md.sound_only();
                    let stream = player::Stream {
                        video: video.then(|| path.clone()),
                        audio: if pr.sound { path.clone() } else { player::SILENT_AUDIO.to_string() },
                        width: pr.w,
                        height: pr.h,
                        vcodec: String::new(),
                        fps: pr.fps,
                        duration: if pr.duration > 0.0 { pr.duration } else { duration },
                        live: false,
                        user_agent: None,
                        title: String::new(),
                        channel: String::new(),
                    };
                    let from = if p.at > 0.0 && p.at < stream.duration - 0.5 { p.at } else { 0.0 };
                    match player::Playback::start(stream, from, volume, video) {
                        Ok(pb) => p.pb = Some(pb),
                        Err(e) => p.error = Some(e),
                    }
                }
            }
        }
        let duration = p.probe.map_or(duration, |pr| if pr.duration > 0.0 { pr.duration } else { duration });
        let mut status = PlayStatus { duration, at: p.at, ..Default::default() };
        if let Some(e) = &p.error {
            status.note = Some(e.clone());
            return status;
        }
        if let Some(pb) = p.pb.as_mut() {
            match pb.tick() {
                player::Tick::Ended => {
                    p.ended = true;
                    p.at = duration;
                    p.pb = None;
                    status.at = duration;
                    status.ended = true;
                    return status;
                }
                player::Tick::Refused => {
                    p.error = Some(format!("can't play it: {}", pb.last_error()));
                    p.pb = None;
                    return status;
                }
                player::Tick::Playing => {}
            }
            p.at = pb.clock();
            status.at = p.at;
            status.paused = pb.paused();
            if let (Some(f), _) = pb.due_frame() {
                if let Some(old) = p.frame.replace(f) {
                    pb.recycle(old.data);
                }
                p.version = p.version.wrapping_add(1).max(1);
            }
            // the next frame on time (sound only: the bar once a second is enough)
            let fps = p.probe.map_or(30.0, |pr| pr.fps);
            let every = if pb.has_video() { (1000.0 / fps / 2.0).clamp(8.0, 40.0) as u64 } else { 200 };
            self.animating = true;
            self.anim_delay = self.anim_delay.min(every);
        } else {
            status.ended = p.ended;
        }
        status
    }

    /// The playing video's newest frame in the viewer's box; false when
    /// there is none yet (the still is shown then).
    fn draw_playing(&mut self, out: &mut Vec<u8>, md: &model::Media, col: u16, row: u16, (cols, rows): (u16, u16)) -> bool {
        let style = self.shown_style();
        let look = pics::Look {
            cols,
            rows,
            cell: self.cell,
            style,
            scale: self.config.scale,
            fill: if self.config.fill { 0.55 } else { 0.0 },
            round: md.kind == "round",
        };
        let Some(p) = self.playing.as_mut() else { return false };
        let video = p.probe.map_or((md.w, md.h), |pr| (pr.w, pr.h));
        let layout = pics::video_layout(video, style, cols, rows, look.cell, look.scale);
        // the decoder makes frames exactly the picture's place in the samples
        if let Some(pb) = p.pb.as_mut() {
            pb.set_frame_size((layout.fit.2 as u32, layout.fit.3 as u32));
        }
        let Some(f) = &p.frame else { return false };
        if p.drawn.as_ref().is_none_or(|d| d.0 != p.version) {
            let mut frame = pics::render_video(&f.data, f.size, &layout, &look);
            let fine = layout.fine;
            // the one-pass layer is cut to the circle afterwards
            if look.round
                && fine
                && let Some(layer) = frame.layer.as_mut()
            {
                let dims = layer.dimensions();
                if p.mask.as_ref().is_none_or(|m| m.0 != dims) {
                    p.mask = Some((dims, pics::circle_mask(dims, &layout)));
                }
                pics::apply_mask(layer, &p.mask.as_ref().expect("made above").1);
            }
            p.drawn = Some((p.version, frame, fine));
        }
        let key = format!("play/{}/{}/{cols}x{rows}/{style:?}", p.account, p.msg);
        let (version, frame, fine) = p.drawn.as_ref().expect("drawn above");
        if let (Some(layer), Some(t)) = (&frame.layer, &mut self.tiles) {
            let (lc, lr) = if *fine { (cols, rows) } else { (frame.cols, frame.layer_rows) };
            t.place(out, &key, *version, Some(layer), col, row, lc, lr, 0, rows);
        }
        if style != underlay::Style::Image && !*fine {
            write_cells(out, frame, col, row, 0, rows);
        }
        true
    }

    fn draw_screen(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));
        out.extend_from_slice(b"\x1b[0m");
        for row in 1..=rows {
            let _ = write!(out, "\x1b[{row};1H\x1b[2K");
        }
        // tab bar
        let mut bar = String::from("\x1b[1;1H ");
        self.hits.tabs.clear();
        let mut x = 2;
        for (i, tab) in self.tabs().into_iter().enumerate() {
            let name = tab.map_or("All", Net::name);
            let w = format!("{} {name}", i + 1).width();
            self.hits.tabs.push((x, x + w));
            x += w + 3;
            if tab == self.tab {
                bar.push_str(&format!("\x1b[1m{ACCENT}{} {name}\x1b[0m   ", i + 1));
            } else {
                bar.push_str(&format!("{DIM}{} {name}\x1b[0m   ", i + 1));
            }
        }
        out.extend_from_slice(bar.as_bytes());
        // top right: a dot per account (green connected, red the one the
        // list shows), then that account's network and name; cut to fit
        // right of the tabs
        let only = self.only_account().map(str::to_string);
        let mut dots = String::new();
        let mut dots_w = 0;
        for a in &self.accounts {
            let (c, d) = match (&only, a.state == State::Ready) {
                (Some(id), _) if *id == a.id => (ACCENT, "●"),
                (_, true) => ("\x1b[38;2;120;200;120m", "●"),
                (_, false) => (DIM, "○"),
            };
            dots.push_str(&format!("{c}{d}"));
            dots_w += 1;
        }
        let tabs_end = self.hits.tabs.last().map_or(0, |t| t.1) + 3;
        let room = cols.saturating_sub(tabs_end + dots_w + 3);
        if let Some(a) = only.as_deref().and_then(|id| self.accounts.iter().find(|a| a.id == id)) {
            let label = if a.name.is_empty() { a.net.name().to_string() } else { format!("{} {}", a.net.name(), a.name) };
            let label = fit(&label, room.min(32)).trim_end().to_string();
            if !label.is_empty() {
                dots_w += label.width() + 1;
                dots.push_str(&format!(" \x1b[1m{ACCENT}{label}"));
            }
        }
        if self.accounts.is_empty() {
            dots = format!("{DIM}○ no accounts");
            dots_w = 13;
        }
        dots_w += 2;
        let _ = write!(out, "\x1b[1;{}H{dots}\x1b[0m", cols.saturating_sub(dots_w).max(tabs_end) + 1);

        // `w`: an open chat alone, the whole width (the list comes back with it)
        let open = self.focus != Focus::List && self.search.is_none();
        let layout = if open { self.config.layout } else { config::Layout::All };
        let solo = layout != config::Layout::All;
        let list_w = if solo { 0 } else { (cols / 4).clamp(24, 40).min(cols) };
        let info_w = match layout {
            config::Layout::All if cols >= 110 => (cols / 5).clamp(24, 36),
            // without the list there is room for it in narrower windows too
            config::Layout::Info if cols >= 70 => (cols / 4).clamp(24, 40),
            _ => 0,
        };
        let hist_x = if solo { 2 } else { list_w + 3 };
        let hist_w = cols.saturating_sub(hist_x + if info_w > 0 { info_w + 3 } else { 1 });
        let body = 3..rows.saturating_sub(1); // rows 3..=rows-2

        match &self.screen {
            Screen::Accounts(sel, confirm) => {
                login::draw_accounts(out, &self.accounts, *sel, *confirm, cols, body.start - 1);
                let esc = if self.accounts.is_empty() { "ctrl-c quit" } else { "esc chats" };
                self.bottom(out, cols, rows, "accounts", &format!("enter select  ↑↓ move  d log out  {esc}"));
                return;
            }
            Screen::Login(l) => {
                l.draw(out, cols, body.start - 1, body.end);
                self.bottom(out, cols, rows, "login", l.hints());
                return;
            }
            Screen::Chats => {}
        }
        if let Some(at) = self.help {
            let (at, more) = draw_help(out, cols, body.start, body.end, at);
            self.help = Some(at);
            self.bottom(out, cols, rows, "keys", if more { "↑↓ the rest  any other key closes" } else { "any key closes" });
            return;
        }
        self.hits.list_w = list_w;
        self.hits.rows.clear();

        // chat list, two lines per chat as in yt's list view, paged so the
        // selected one is always on screen
        let visible = self.visible();
        // a `/` search takes the list's first row
        let list_top = if self.looking_for() {
            let (q, cursor) = match &self.search {
                Some(q) => (q.as_str(), "\x1b[7m \x1b[27m"),
                None => (self.filter.as_str(), ""),
            };
            let _ = write!(out, "\x1b[{};1H{INPUT_BG} {ACCENT}/\x1b[39m {}{cursor}\x1b[0m", body.start, fit(q, list_w.saturating_sub(5)));
            body.start + 2
        } else {
            body.start
        };
        // pages of two-row chats; the "channels" header takes two rows too
        let split = self.channels_start(&visible);
        let headings = self.headings(&visible);
        let total = self.rows_len();
        let room = body.end.saturating_sub(list_top).max(2);
        let first = {
            let target = self.sel.min(total.saturating_sub(1));
            let (mut page, mut used) = (0, 0);
            for slot in 0..=target {
                let cost = 2 + if split == Some(slot) || headings.contains_key(&slot) { 2 } else { 0 };
                if used + cost > room && slot > page {
                    page = slot;
                    used = 0;
                }
                used += cost;
            }
            page
        };
        let mut next_row = list_top;
        if total == 0 && !solo {
            let msg = if self.accounts.is_empty() {
                "no accounts yet — press a"
            } else if self.accounts.iter().any(|a| a.state == State::Ready) {
                "loading chats…"
            } else {
                "connecting…"
            };
            let msg = match (self.chats.is_empty(), self.look_busy()) {
                (true, _) => msg,
                (_, true) => "searching…",
                _ => "nothing found",
            };
            let _ = write!(out, "\x1b[{};3H{DIM}{msg}\x1b[0m", list_top);
        }
        // each chat's picture, two rows tall, after the selection mark
        let aw = usize::from(self.avatar_cols(2));
        let mut faces: Vec<(String, Option<String>, String, usize)> = Vec::new();
        let mut dots: Vec<(usize, &str)> = Vec::new();
        let mut want_previews: HashMap<String, Vec<String>> = HashMap::new();
        for slot in first..if solo { first } else { total } {
            let heading = headings.get(&slot).map(|h| format!(" {h} "));
            if split == Some(slot) || heading.is_some() {
                if next_row + 4 > body.end {
                    break;
                }
                let label = heading.as_deref().unwrap_or(if self.config.channels_first { " chats " } else { " channels " });
                let line = "─".repeat(list_w.saturating_sub(label.len() + 3));
                let _ = write!(out, "\x1b[{next_row};1H{DIM} ─{label}{line}\x1b[0m");
                next_row += 2;
            }
            if next_row + 2 > body.end {
                break;
            }
            let row = next_row;
            next_row += 2;
            self.hits.rows.push((row, slot));
            let Some(&ci) = visible.get(slot) else {
                if let Some((account, photo, title)) = self.draw_hit(out, slot - visible.len(), &visible, row, list_w, aw) {
                    faces.push((account, photo, title, row));
                }
                continue;
            };
            // ▸/▾ a chat with topics or threads, ↳ one of them under it
            let flat = self.looking_for();
            let depth = if flat { 0 } else { self.depth(ci) };
            let mark = if self.chats[ci].forum || self.has_kids(ci) {
                if self.expanded.contains(&(self.chats[ci].account.clone(), self.chats[ci].id.clone())) { "▾ " } else { "▸ " }
            } else if depth > 0 {
                "↳ "
            } else {
                ""
            };
            let fold = format!("{}{mark}", "  ".repeat(depth.saturating_sub(1)));
            // a Discord chat shown with an empty preview: ask for its last message
            {
                let c = &self.chats[ci];
                if c.net == Net::Discord
                    && !c.forum
                    && c.last().is_some_and(|m| m.text.is_empty() && m.media.is_none())
                    && self.asked_preview.insert((c.account.clone(), c.id.clone()))
                {
                    want_previews.entry(c.account.clone()).or_default().push(c.id.clone());
                }
            }
            let live = !self.chats[ci].voice
                && self.voice_here.get(&(self.chats[ci].account.clone(), self.chats[ci].id.clone())).is_some_and(|(going, p)| *going || !p.is_empty());
            let c = &self.chats[ci];
            faces.push((c.account.clone(), c.photo.clone(), c.title.clone(), row));
            let picked = slot == self.sel;
            let bg = if picked { SELECT_BG } else { "" };
            let mark = if picked { format!("{ACCENT}▌\x1b[39m") } else { " ".into() };
            let list_w = list_w.saturating_sub(aw + 1);
            let x = aw + 2;
            // topics and threads under a group: the name gets the room, no time
            let time = if depth > 0 { String::new() } else { c.last().map_or(String::new(), |m| model::when(m.time)) };
            let unread = if c.unread > 0 { format!("{ACCENT}● {}\x1b[39m  ", c.unread) } else { String::new() };
            let uw = if c.unread > 0 { 4 + c.unread.to_string().len() } else { 0 };
            // a narrow list: the name before the time
            let time = if list_w.saturating_sub(3 + time.width() + uw) < 10 { String::new() } else { time };
            let title_w = list_w.saturating_sub(3 + time.width() + uw);
            let _ = write!(
                out,
                "\x1b[{row};1H{bg}{mark}{}\x1b[{row};{x}H \x1b[1m{}\x1b[22m {unread}{DIM}{}\x1b[0m",
                " ".repeat(aw + 1),
                // a column between a long name and the time
                fit(&format!("{fold}{}{}", c.title, if live { " 📞" } else { "" }), title_w.saturating_sub(1)),
                fit(&time, time.width() + 1)
            );
            let last = c.last().map_or(String::new(), |m| {
                let who = if m.mine {
                    format!("{}: ", self.my_name(&c.account))
                } else if !m.from.is_empty() && m.from != c.title {
                    format!("{}: ", m.from)
                } else {
                    String::new()
                };
                format!("{who}{}", m.text.replace('\n', " "))
            });
            // a call going on is the newest thing in the chat
            let call_now = self.call_is_on(c).then(|| {
                let names: Vec<String> = self
                    .voice_here
                    .get(&(c.account.clone(), c.id.clone()))
                    .map(|(_, p)| p.iter().map(|p| if p.me { self.my_name(&c.account) } else { p.name.clone() }).collect())
                    .unwrap_or_default();
                if names.is_empty() { "📞 call going on".to_string() } else { format!("📞 call going on: {}", names.join(", ")) }
            });
            let (colour, last) = match (call_now, self.doing(&c.account, &c.id)) {
                (Some(l), _) => (ONLINE, l),
                (None, Some(d)) => (ACCENT, d),
                // a line begun there and not sent
                (None, None) => match self.unsent.get(&(c.account.clone(), c.id.clone())).filter(|u| !u.draft.trim().is_empty()) {
                    Some(u) if !picked => (ACCENT, format!("✎ {}", u.draft.trim())),
                    _ => (DIM, last),
                },
            };
            let _ = write!(out, "\x1b[{};1H{bg}{}\x1b[{};{x}H {colour}{}\x1b[0m", row + 1, " ".repeat(aw + 1), row + 1, fit(&last, list_w.saturating_sub(2)));
            if self.chat_presence(&c.account, &c.id).is_some_and(|p| p.0 == "online") {
                dots.push((row + 1, bg));
            }
        }
        for (account, photo, title, row) in faces {
            self.draw_avatar(out, &account, photo.as_deref(), &title, 1, (row - 1) as u16, 2, 0, 2);
        }
        // online: a green dot at the picture's corner (over it)
        for (account, ids) in want_previews {
            if let Some(h) = self.helpers.get_mut(&account) {
                h.send(json!({ "cmd": "previews", "chats": ids.join(",") }));
            }
        }
        for (row, bg) in dots {
            let _ = write!(out, "\x1b[{row};{}H{bg}{ONLINE}●\x1b[0m", aw + 1);
        }

        // history, bottom-aligned above the input line; on a group or server
        // row (no messages of its own) the chat shown last stays
        let shown = match self.current() {
            Some(c) if self.chats[c].forum => self.last_shown.as_ref().and_then(|(a, id)| self.find_chat(a, id)).or(Some(c)),
            other => other,
        };
        if shown.is_none() {
            self.draw_found(out, hist_x, cols.saturating_sub(hist_x + 1), body.start, body.end);
        }
        if let Some(c) = shown
            && !self.chats[c].forum
        {
            self.last_shown = Some((self.chats[c].account.clone(), self.chats[c].id.clone()));
        }
        if let Some(ci) = shown {
            let input_row = body.end - 1;
            // what the line will send besides its text: an answer, a file
            let mut extra: Vec<String> = Vec::new();
            if let Some(rid) = &self.reply {
                let c = &self.chats[ci];
                let said = c.messages.iter().find(|m| &m.id == rid).or_else(|| c.context.get(rid)).map_or(String::new(), |m| {
                    let who = if m.mine { self.my_name(&c.account) } else { m.from.clone() };
                    format!("{who}: {}", m.text.replace('\n', " "))
                });
                extra.push(format!("{ACCENT}↳ answer\x1b[39m {DIM}{}\x1b[0m", fit(&said, hist_w.saturating_sub(12)).trim_end()));
            }
            if self.focus != Focus::List && self.chats[ci].part.is_some() {
                extra.push(format!("{DIM}{}\x1b[0m", fit("an older part of the chat: ↓ goes on, end the newest", hist_w).trim_end()));
            }
            if self.chats[ci].guest && self.chats[ci].net == Net::Telegram && self.chats[ci].id.starts_with('-') {
                extra.push(format!("{ACCENT}J joins\x1b[39m {DIM}{}\x1b[0m", fit("(it is not among your chats)", hist_w.saturating_sub(9)).trim_end()));
            }
            if let Some(d) = self.doing(&self.chats[ci].account, &self.chats[ci].id) {
                extra.push(format!("{ACCENT}{d}\x1b[0m"));
            }
            if let Some(m) = &self.mention {
                if m.people.is_empty() {
                    extra.push(format!("{DIM}@{}…\x1b[0m", m.query));
                } else {
                    // a few around the picked one, newest list from the helper
                    let first = m.sel.saturating_sub(4);
                    for (i, p) in m.people.iter().enumerate().skip(first).take(5) {
                        let user = match (&p.username, p.id == "/") {
                            (Some(d), true) => format!("  {DIM}{}\x1b[0m", fit(d, 40).trim_end()),
                            (Some(u), false) => format!("  {DIM}@{u}\x1b[0m"),
                            _ => String::new(),
                        };
                        let line = format!("{}{user}", fit(&p.name, hist_w.saturating_sub(24)).trim_end());
                        if i == m.sel {
                            extra.push(format!("{ACCENT}▌\x1b[0m\x1b[1m{line}\x1b[0m"));
                        } else {
                            extra.push(format!(" {line}"));
                        }
                    }
                    extra.push(format!("{DIM}↑↓ choose  tab / enter put in  esc hide\x1b[0m"));
                }
            }
            if let Some(l) = self.live_call_line(ci) {
                extra.push(format!("{ONLINE}{}\x1b[0m", fit(&l, hist_w.saturating_sub(2)).trim_end()));
            }
            // a bot's keyboard: its keys over the input (tab picks, enter sends)
            let mut kb_lines: Vec<(usize, Vec<KeySpot>)> = Vec::new();
            if let Some(kb) = self.bot_keyboard(ci) {
                let mut flat = 0;
                for row in kb.iter().take(4) {
                    let n = row.len().max(1);
                    let each = (hist_w.saturating_sub(n - 1) / n).max(4);
                    let mut line = String::new();
                    let mut spots = Vec::new();
                    for (bi, key) in row.iter().enumerate() {
                        let label = fit(key, each.saturating_sub(2)).trim_end().to_string();
                        let pad = each.saturating_sub(label.width());
                        let style = if self.kb_sel == Some(flat) { REACT_MINE } else { REACT_OTHER };
                        if bi > 0 {
                            line.push(' ');
                        }
                        line.push_str(&format!("{style}{}{label}{}\x1b[0m", " ".repeat(pad / 2), " ".repeat(pad - pad / 2)));
                        spots.push((bi * (each + 1), bi * (each + 1) + each, key.clone()));
                        flat += 1;
                    }
                    kb_lines.push((extra.len(), spots));
                    extra.push(line);
                }
            }
            // pictures of the network's own reactions in the bar
            let mut bar_pics: Vec<(usize, usize, String)> = Vec::new();
            let pic_w = usize::from(self.avatar_cols(1));
            if let Some(r) = &self.reacting {
                let mut bar = format!("{ACCENT}react ›\x1b[39m ");
                let mut used = 8;
                // the picked one in view: start from where it fits
                let first = r.sel.saturating_sub((hist_w / 5).saturating_sub(2));
                if r.choices.is_empty() {
                    bar.push_str(&format!("{DIM}…\x1b[0m"));
                }
                for (i, e) in r.choices.iter().enumerate().skip(first) {
                    let at = used + 1;
                    let custom = e.strip_prefix("custom:");
                    let e = custom.map_or_else(|| text::as_emoji(e), |_| " ".repeat(pic_w));
                    used += e.width() + 2;
                    if used + 4 > hist_w {
                        bar.push_str(&format!("{DIM}…\x1b[0m"));
                        break;
                    }
                    if let Some(id) = custom {
                        bar_pics.push((extra.len(), at, id.to_string()));
                    }
                    if i == r.sel {
                        bar.push_str(&format!("{REACT_MINE} {e} \x1b[0m"));
                    } else {
                        bar.push_str(&format!(" {e} "));
                    }
                }
                extra.push(bar);
                extra.push(format!("{DIM}←→ pick  enter put / take back  1-9 at once  esc close\x1b[0m"));
            }
            if let Some((links, sel)) = &self.links {
                let first = sel.saturating_sub(4);
                for (i, l) in links.iter().enumerate().skip(first).take(5) {
                    let line = fit(l, hist_w.saturating_sub(2)).trim_end().to_string();
                    extra.push(if i == *sel { format!("{ACCENT}▌\x1b[0m\x1b[1m{line}\x1b[0m") } else { format!(" {line}") });
                }
                extra.push(format!("{DIM}↑↓ choose  enter open  y copy  esc close\x1b[0m"));
            }
            if self.editing.is_some() {
                extra.push(format!("{ACCENT}✎ changing your message\x1b[39m {DIM}(enter saves, esc keeps it as it was)\x1b[0m"));
            }
            if let Some(f) = &self.attach {
                let name = f.file_name().map_or(String::new(), |n| n.to_string_lossy().to_string());
                extra.push(format!(
                    "{ACCENT}+ file\x1b[39m {}  {DIM}(caption: the line){}\x1b[0m",
                    fit(&name, hist_w.saturating_sub(30).max(12)).trim_end(),
                    ""
                ));
            }
            for (i, e) in extra.iter().enumerate() {
                let _ = write!(out, "\x1b[{};{hist_x}H{e}", input_row - extra.len() + i);
            }
            // where the keyboard's keys are, for clicks
            self.hits.kb = kb_lines
                .into_iter()
                .flat_map(|(i, spots)| {
                    let row = input_row - extra.len() + i;
                    spots.into_iter().map(move |(a, b, t)| (row, hist_x + a, hist_x + b, t))
                })
                .collect();
            if !bar_pics.is_empty() {
                let at = bar_pics.into_iter().map(|(i, x, id)| (input_row - extra.len() + i, hist_x - 1 + x, id)).collect();
                self.draw_custom_emoji(out, &self.chats[ci].account.clone(), at);
            }
            self.draw_history(out, ci, hist_x, hist_w, body.start, input_row - extra.len());
            let c = &self.chats[ci];
            // input line
            let finding = self.find.as_ref().filter(|f| f.typing && self.focus == Focus::Chat);
            let typing = self.focus == Focus::Input || finding.is_some();
            let line = finding.map_or(&self.draft, |f| &f.text);
            let prompt = match (typing, self.picking_file) {
                _ if finding.is_some() => format!("{ACCENT}/\x1b[39m "),
                (true, true) => format!("{ACCENT}file path ›\x1b[39m "),
                (true, false) => format!("{ACCENT}›\x1b[39m "),
                _ => format!("{DIM}›\x1b[39m "),
            };
            let room = hist_w.saturating_sub(if self.picking_file { 13 } else { 3 });
            // the part of the draft around the cursor, the cursor a reversed cell
            let (shown, shown_w) = input_view(line, line.cursor(), room, typing);
            // an inline bot with nothing asked yet: its hint where the words go
            let bot_hint = self.inline_hint_now().filter(|_| finding.is_none() && self.inline_draft().is_some_and(|(_, q)| q.is_empty()));
            let hint = if line.is_empty() && !typing {
                format!("{DIM}enter to write\x1b[39m")
            } else if let Some(h) = &bot_hint {
                let gap = if self.draft.ends_with(' ') { "" } else { " " };
                format!("{shown}{DIM}{gap}{}\x1b[39m", fit(h, room.saturating_sub(shown_w + 2)).trim_end())
            } else {
                shown
            };
            let pad = room.saturating_sub(if line.is_empty() && !typing { 14 } else { shown_w });
            let _ = write!(out, "\x1b[{input_row};{hist_x}H{INPUT_BG}{prompt}{hint} {}\x1b[0m", " ".repeat(pad));

            // info pane: the chat's picture, then its name
            if info_w > 0 {
                let x = cols - info_w;
                let mut rows = 10u16.min((body.end.saturating_sub(body.start + 4)) as u16).max(2);
                while usize::from(self.avatar_cols(rows)) > info_w && rows > 2 {
                    rows -= 1;
                }
                let (account, photo, title, net, unread) = (c.account.clone(), c.photo.clone(), c.title.clone(), c.net.name(), c.unread);
                self.draw_avatar(out, &account, photo.as_deref(), &title, (x - 1) as u16, (body.start - 1) as u16, rows, 0, rows);
                let y = body.start + usize::from(rows) + 1;
                let _ = write!(out, "\x1b[{y};{x}H\x1b[1m{}\x1b[0m", fit(&title, info_w));
                let _ = write!(out, "\x1b[{};{x}H{ACCENT}{}\x1b[0m", y + 1, fit(net, info_w));
                let mut y = y + 2;
                if let Some((state, was)) = self.chat_presence(&account, &self.chats[ci].id) {
                    let colour = if state == "online" { ONLINE } else { DIM };
                    let _ = write!(out, "\x1b[{y};{x}H{colour}{}\x1b[0m", fit(&presence_text(&state, was), info_w));
                    y += 1;
                }
                if unread > 0 {
                    let _ = write!(out, "\x1b[{y};{x}H{DIM}{}\x1b[0m", fit(&format!("{unread} unread"), info_w));
                    y += 1;
                }
                // a call or voice channel with people in it: who
                if let Some((going, people)) = self.voice_here.get(&(account.clone(), self.chats[ci].id.clone())).cloned()
                    && (going || !people.is_empty())
                {
                    y += 1;
                    let head = if self.chats[ci].voice { "🔊 in voice now" } else { "📞 call going on" };
                    let _ = write!(out, "\x1b[{y};{x}H{ONLINE}{}\x1b[0m", fit(head, info_w));
                    y += 1;
                    for p in people.iter().take(8) {
                        let state = if p.sound_off {
                            " 🔇"
                        } else if p.mic_off {
                            " 🎙off"
                        } else {
                            ""
                        };
                        let _ = write!(out, "\x1b[{y};{x}H{}{DIM}{state}\x1b[0m", fit(&p.name, info_w.saturating_sub(state.width())).trim_end());
                        y += 1;
                    }
                    if people.len() > 8 {
                        let _ = write!(out, "\x1b[{y};{x}H{DIM}+{} more\x1b[0m", people.len() - 8);
                        y += 1;
                    }
                    let _ = write!(out, "\x1b[{y};{x}H{DIM}c joins\x1b[0m");
                    y += 1;
                }
                // the group's description or the person's bio, asked for once
                match self.chats[ci].info.clone() {
                    Some((text, members)) => {
                        if let Some(n) = members.filter(|&n| n > 0) {
                            let _ = write!(out, "\x1b[{y};{x}H{DIM}{}\x1b[0m", fit(&format!("{n} members"), info_w));
                            y += 1;
                        }
                        y += 1;
                        for para in text.lines() {
                            for line in wrap(para, info_w) {
                                if y >= body.end {
                                    break;
                                }
                                let _ = write!(out, "\x1b[{y};{x}H{line}");
                                y += 1;
                            }
                        }
                    }
                    None => {
                        let chat_id = self.chats[ci].id.clone();
                        if self.asked_ctx.insert((account.clone(), chat_id.clone(), "info".into()))
                            && let Some(h) = self.helpers.get_mut(&account)
                        {
                            h.send(json!({ "cmd": "info", "chat": chat_id }));
                        }
                    }
                }
            }
        }

        // bottom line: state left, keys right
        let search_hints = match (self.look.moved, self.look_offer()) {
            (true, _) => "↑↓ move  tab next kind  enter open  esc clear".to_string(),
            (_, Some(more)) => format!("type to search  ↑↓ move  tab next kind  enter {more}  esc clear"),
            _ => "type to search  ↑↓ move  tab next kind  enter keep  esc clear".into(),
        };
        let hints = match (self.focus, self.search.is_some()) {
            (_, true) => search_hints.as_str(),
            (Focus::List, _) if self.looking_for() => "enter open  ↑↓ move  / change the words  1-4 tabs  esc clear",
            (Focus::List, _) => "enter open  / search  1-4 tabs  r reload  z size  a accounts  ? keys  q quit",
            (Focus::Chat, _) if self.find.as_ref().is_some_and(|f| f.typing) => "type to search this chat  ↑↓ older / newer  enter keep  esc close",
            (Focus::Chat, _) if self.find.is_some() => "n older  N newer  r answer  y copy  L open link  / search again  esc close",
            (Focus::Chat, _) if self.msel.is_some() => "r answer  t to the quoted  e react  E change  D delete  o open  ↑↓  esc  ? keys",
            (Focus::Chat, _) => "i write  ↑↓ pick  r answer  e react  E change  D delete  s stickers  w layout  ? keys",
            (Focus::Input, _) if self.picking_file => "type a path (tab completes)  enter pick it  esc cancel",
            (Focus::Input, _) => "enter send  esc stop writing  ctrl-v paste a picture  ctrl-c quit",
        };
        let left = match self.focus {
            Focus::Input => "writing".to_string(),
            Focus::Chat => self.current().map_or(String::new(), |c| self.full_title(c)),
            Focus::List if self.looking_for() => self.look_state(total),
            Focus::List => format!("{} chats", visible.len()),
        };
        // a question waiting for its answer gets the whole line
        let hints = if self.confirm_delete.is_some() || self.confirm_leave.is_some() { "" } else { hints };
        self.bottom(out, cols, rows, &left, hints);
    }

    /// The picture style in use: text-only styles where the terminal has no
    /// image layer.
    fn shown_style(&self) -> underlay::Style {
        if self.tiles.is_some() { self.config.style } else { self.config.style.fallback() }
    }

    /// Bottom line: a recent status message (or `left`) on the left, keys on the right.
    fn bottom(&self, out: &mut Vec<u8>, cols: usize, rows: usize, left: &str, hints: &str) {
        let mut left = match &self.status {
            Some((m, at)) if at.elapsed() < STATUS_TIME => format!("\x1b[39m{}", fit(m, cols.saturating_sub(hints.width() + 4))),
            _ => left.to_string(),
        };
        // a call stays in view; the keys make room for it
        let mut hints = hints;
        if let Some(call) = self.call_line() {
            left = call;
            hints = "";
        }
        let _ = write!(out, "\x1b[{rows};2H{DIM}{left}\x1b[{rows};{}H{DIM}{hints}\x1b[0m", cols.saturating_sub(hints.width()));
    }
}

/// The input line's text that fits `room` columns with the cursor in view
/// (shown as a reversed cell; past the end, a reversed space), and its width.
fn input_view(text: &str, cur: usize, room: usize, typing: bool) -> (String, usize) {
    let (before, after) = text.split_at(cur);
    // no more of a long text than can show (each step below looks at it all),
    // and a new line in it as ↵: the line has one row
    let most = room.saturating_mul(4) + 8;
    let from = before.char_indices().rev().nth(most).map_or(0, |(i, _)| i);
    let before = before[from..].replace('\n', "↵");
    let after: String = after.chars().take(most).map(|c| if c == '\n' { '↵' } else { c }).collect();
    let mut chars_after = after.chars();
    let under = chars_after.next();
    let rest: String = chars_after.collect();
    let under_s = under.map_or(" ".to_string(), String::from);
    let under_w = under_s.width().max(1);
    // as much before the cursor as fits with a little after it in view
    let keep_after = rest.width().min(room / 3);
    let mut start = before.as_str();
    while start.width() + under_w + keep_after > room && !start.is_empty() {
        start = &start[start.char_indices().nth(1).map_or(start.len(), |(i, _)| i)..];
    }
    let left = room.saturating_sub(start.width() + under_w);
    let tail = fit(&rest, left).trim_end().to_string();
    let tail = if rest.width() > left { tail } else { rest.clone() };
    let cursor = if typing { format!("\x1b[7m{under_s}\x1b[27m") } else { under_s.clone() };
    let w = start.width() + if under.is_some() || typing { under_w } else { 0 } + tail.width();
    let cursor = if under.is_none() && !typing { String::new() } else { cursor };
    (format!("{start}{cursor}{tail}"), w)
}

/// A key typed with another keyboard layout on (Ukrainian or Russian) as
/// the key in the same place on a US keyboard, so commands work either way.
fn latin_key(k: Key) -> Key {
    match k {
        Key::Char(c) => Key::Char(latin(c)),
        k => k,
    }
}

fn latin(c: char) -> char {
    const FROM: &str = "йцукенгшщзхїъфівапролджєэячсмитьбюё.ЙЦУКЕНГШЩЗХЇЪФІВАПРОЛДЖЄЭЯЧСМИТЬБЮЁ,№ыЫґҐ";
    const TO: &str = "qwertyuiop[]]asdfghjkl;''zxcvbnm,.`/QWERTYUIOP{}}ASDFGHJKL:\"\"ZXCVBNM<>~?#sS\\|";
    FROM.chars().position(|x| x == c).and_then(|i| TO.chars().nth(i)).unwrap_or(c)
}

/// The viewer's and the picker's box: 90 % of the window.
fn overlay_size(cols: usize, rows: usize) -> (usize, usize) {
    ((cols * 9 / 10).max(10).min(cols), (rows * 9 / 10).max(6).min(rows))
}

/// Clear and frame the overlay box: its 1-based left, top, width, height.
fn draw_overlay(out: &mut Vec<u8>, cols: usize, rows: usize) -> (usize, usize, usize, usize) {
    let (w, h) = overlay_size(cols, rows);
    let (x0, y0) = ((cols - w) / 2 + 1, (rows - h) / 2 + 1);
    // the frame, and nothing of the chat inside it
    let inner = " ".repeat(w - 2);
    let _ = write!(out, "\x1b[0m\x1b[{y0};{x0}H{DIM}╭{}╮", "─".repeat(w - 2));
    for y in y0 + 1..y0 + h - 1 {
        let _ = write!(out, "\x1b[{y};{x0}H│{inner}│");
    }
    let _ = write!(out, "\x1b[{};{x0}H╰{}╯\x1b[0m", y0 + h - 1, "─".repeat(w - 2));
    (x0, y0, w, h)
}

/// The biggest cell box at most `w` x `h` with the picture's aspect.
fn fit_box(pw: u32, ph: u32, w: usize, h: usize, cell: (u16, u16)) -> (u16, u16) {
    let (cw, ch) = (f32::from(cell.0.max(1)), f32::from(cell.1.max(1)));
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    if pw == 0 || ph == 0 {
        return (w as u16, h as u16);
    }
    let aspect = ph as f32 / pw as f32;
    let rows = (w * cw * aspect / ch).round();
    if rows <= h { (w as u16, rows.max(1.0) as u16) } else { ((h * ch / aspect / cw).round().clamp(1.0, w) as u16, h as u16) }
}

/// The cell box for a message picture: as wide as fits (stickers smaller),
/// at its aspect, at most 16 rows (stickers 8).
fn pic_box(md: &model::Media, width: usize, cell: (u16, u16)) -> (u16, u16) {
    if md.kind == "round" {
        // round video messages: a circle about as big as a sticker
        let rows = 9.0_f32;
        let cols = (rows * f32::from(cell.1.max(1)) / f32::from(cell.0.max(1))).round().min(width.max(4) as f32);
        return (cols as u16, rows as u16);
    }
    let sticker = md.kind == "sticker";
    let max_cols = width.min(if sticker { 18 } else { 44 }).max(4) as f32;
    let max_rows = if sticker { 8.0 } else { 16.0 };
    let (cw, ch) = (f32::from(cell.0.max(1)), f32::from(cell.1.max(1)));
    if md.w == 0 || md.h == 0 {
        return (max_cols.min(20.0) as u16, 6);
    }
    let aspect = md.h as f32 / md.w as f32;
    let mut cols = max_cols;
    let mut rows = (cols * cw * aspect / ch).ceil();
    if rows > max_rows {
        rows = max_rows;
        cols = (rows * ch / aspect / cw).round().max(1.0);
    }
    (cols as u16, rows.max(1.0) as u16)
}

enum Clip {
    File(std::path::PathBuf),
    Text(String),
}

/// What the clipboard holds (Wayland's wl-paste, else X11's xclip): a
/// picture is saved to a file to send.
fn clipboard() -> Result<Clip, String> {
    use std::process::{Command, Stdio};
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let run = |args: &[&str]| -> Option<Vec<u8>> {
        let (cmd, rest) = if wayland { ("wl-paste", args.to_vec()) } else { ("xclip", [&["-selection", "clipboard", "-o"][..], args].concat()) };
        let out = Command::new(cmd).args(rest).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        out.status.success().then_some(out.stdout)
    };
    let types = if wayland { run(&["--list-types"]) } else { run(&["-t", "TARGETS"]) }.ok_or("can't read the clipboard (wl-paste / xclip)")?;
    let types = String::from_utf8_lossy(&types).to_string();
    let types: Vec<&str> = types.lines().map(str::trim).collect();
    // a picture: png first, else any image type it offers
    let image = types.iter().find(|t| **t == "image/png").or_else(|| types.iter().find(|t| t.starts_with("image/")));
    if let Some(&ty) = image {
        let data = if wayland { run(&["--type", ty]) } else { run(&["-t", ty]) }.ok_or("can't read the picture in the clipboard")?;
        let ext = ty.strip_prefix("image/").unwrap_or("png").replace("jpeg", "jpg");
        let dir = accounts::data_dir().join("outgoing");
        let _ = std::fs::create_dir_all(&dir);
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let path = dir.join(format!("clipboard-{secs}.{ext}"));
        std::fs::write(&path, data).map_err(|e| format!("can't save the picture: {e}"))?;
        return Ok(Clip::File(path));
    }
    // a file copied in a file manager
    if types.contains(&"text/uri-list") {
        let list = if wayland { run(&["--type", "text/uri-list"]) } else { run(&["-t", "text/uri-list"]) }.unwrap_or_default();
        if let Some(p) = String::from_utf8_lossy(&list).lines().find_map(dropped_file) {
            return Ok(Clip::File(p));
        }
    }
    let text = if wayland { run(&["--no-newline"]) } else { run(&[]) }.ok_or("the clipboard is empty")?;
    let text = String::from_utf8_lossy(&text).to_string();
    match dropped_file(&text) {
        Some(p) => Ok(Clip::File(p)),
        None => Ok(Clip::Text(text)),
    }
}

/// A path pasted or dropped on the window, when it names a file: drops
/// come quoted ('…') or as file:// links.
fn dropped_file(text: &str) -> Option<std::path::PathBuf> {
    let t = text.trim().trim_matches(|c| c == '\'' || c == '"');
    let t = t.strip_prefix("file://").unwrap_or(t);
    let t = t.replace("%20", " ").replace("\\ ", " ");
    let t = match t.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map_or(t.clone(), |h| format!("{}/{rest}", h.to_string_lossy())),
        None => t,
    };
    let p = std::path::PathBuf::from(t);
    (!text.trim().contains('\n') && p.is_file()).then_some(p)
}

/// Tab completion for a path: as far as the names that fit agree.
fn complete_path(typed: &str) -> String {
    let full = match typed.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
        None => typed.to_string(),
    };
    let (dir, start) = match full.rfind('/') {
        Some(i) => (&full[..=i], &full[i + 1..]),
        None => ("./", full.as_str()),
    };
    let Ok(entries) = std::fs::read_dir(if dir.is_empty() { "/" } else { dir }) else { return typed.to_string() };
    let names: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            (n.starts_with(start) && (start.starts_with('.') || !n.starts_with('.'))).then(|| (n, e.path().is_dir()))
        })
        .collect();
    let Some((first, _)) = names.first() else { return typed.to_string() };
    let mut common = first.clone();
    for (n, _) in &names[1..] {
        while !n.starts_with(&common) {
            common.pop();
        }
    }
    let slash = if names.len() == 1 && names[0].1 { "/" } else { "" };
    let prefix = if full.contains('/') { dir } else { "" };
    format!("{prefix}{common}{slash}")
}

/// Hold `~/.local/share/underchat/<name>` for the run; an error when another
/// process holds it.
fn one_instance(name: &str) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    let dir = accounts::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(name))
        .map_err(|e| format!("chat: can't open {}: {e}", dir.join(name).display()))?;
    // SAFETY: flock on a descriptor this function owns
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!("{name} is held by another process"));
    }
    Ok(f)
}

#[derive(PartialEq)]
enum Shown {
    Drawn,
    Waiting,
    Failed,
}

/// A steady colour for a name (letter avatars).
fn name_colour(name: &str) -> [u8; 3] {
    const COLOURS: [[u8; 3]; 8] =
        [[196, 84, 84], [214, 134, 60], [176, 150, 50], [86, 160, 90], [60, 150, 160], [80, 120, 200], [140, 100, 200], [190, 90, 150]];
    let h = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b));
    COLOURS[h as usize % COLOURS.len()]
}

/// Every key, as mcli's `?` page.
const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "List",
        &[
            ("enter, l, →", "open the chat"),
            ("i", "open and write"),
            ("↑↓, j k", "move"),
            ("g / G", "first / last chat"),
            ("ctrl-u / ctrl-d", "half a page up / down"),
            ("/", "search: your chats at once, then people, @names, numbers, bots, groups, channels, messages and files on the networks"),
            ("tab, enter", "in a search: the next kind; enter also looks through Discord's messages, for who has a number and for a Reddit name"),
            ("1-6, tab", "tabs: All, Telegram, WhatsApp, Discord; Reddit and Viber once there is an account"),
            ("r", "reload the chat's messages"),
            ("a", "accounts: add, log in, log out"),
            ("A", "the next account (the list shows one account at a time)"),
            ("C", "channels and servers above or below people and groups"),
            ("n", "desktop notifications: who wrote and what / only who / off (chats muted on their network stay quiet)"),
            ("space", "show or hide a group's topics / a channel's threads (enter on a ▸ forum too)"),
            ("c", "voice call the picked person (Telegram) or DM (Discord), join a 🔊 voice channel; answers a ringing call"),
            ("x / M", "hang up or turn a call down / microphone off and on"),
            (
                "v",
                "the call view: who is in it, talking, mic and sound; m mic, d sound, n noise removal (also of other people: only your voice), N record your voice for that, i / o devices",
            ),
            ("q", "quit"),
        ],
    ),
    (
        "Open chat",
        &[
            ("i, enter", "write a message (esc stops); alt-enter or shift-enter: a new line in it"),
            ("↑↓, j k", "pick a message (esc stops picking)"),
            ("r", "answer the picked message (or the newest)"),
            ("f", "send a file: type its path, or drop it on the window"),
            ("ctrl-v", "send the picture (or file) in the clipboard"),
            ("o / enter", "show the picked (or newest) picture big; ←→ the next ones"),
            ("O", "open the picture in the desktop's viewer"),
            ("s / ctrl-s", "stickers and GIFs to send (tab: next set)"),
            ("w", "layout: list+chat+info → chat+info → chat alone"),
            ("e", "react to the picked message (or the newest): ←→ enter, 1-9"),
            ("+", "👍 on the picked message; again takes it back"),
            ("/", "search this chat: ↑↓ or n / N older and newer (older messages load)"),
            ("J", "join the Telegram group or channel found with /"),
            ("u", "go to the first of the messages that were new"),
            ("y", "copy the picked message (or the newest)"),
            ("L", "open the message's link; several: pick one"),
            ("t", "go to the message the picked answer quotes (or click the quote)"),
            ("E", "change your message (the picked one, else your newest)"),
            ("D", "delete the picked message (asks first)"),
            ("X", "leave the Telegram group or channel, here or in the list (asks first)"),
            ("R", "reload the messages"),
            ("c / x / M", "call (Telegram person, Discord DM), answer / hang up / microphone off"),
            ("pgup/pgdn, ctrl-u/d", "scroll a page (older messages load)"),
            ("home / end", "oldest / newest"),
            ("g / G", "picture style: over-mini / edge-mini / mini / image (plain pictures)"),
            ("z", "ASCII size: 1x-5x finer than the terminal grid"),
            ("b", "picture between the letter rows / black rows"),
            ("esc, h, ←, q", "back to the list"),
        ],
    ),
    (
        "Mouse",
        &[
            ("click a tab", "switch to it"),
            ("click a chat", "select it; click it again to open"),
            ("wheel", "move in the list / scroll the messages"),
            ("right click", "back to the list"),
        ],
    ),
];

/// The help sections top to bottom, going on in the next column where the
/// window is wide enough; from line `at`, as far as there is more than fits.
/// Gives the line it started at, and whether not all of it fits.
fn draw_help(out: &mut Vec<u8>, cols: usize, top: usize, end: usize, at: usize) -> (usize, bool) {
    let room = end.saturating_sub(top).max(1);
    let lines: Vec<(&str, &str)> = HELP.iter().flat_map(|(title, keys)| std::iter::once((*title, "")).chain(keys.iter().copied()).chain([("", "")])).collect();
    let lines = &lines[..lines.len() - 1];
    let per_row = (cols.saturating_sub(3) / 64).clamp(1, lines.len().div_ceil(room));
    let width = cols.saturating_sub(3) / per_row;
    let at = at.min(lines.len().saturating_sub(room * per_row));
    for (i, (k, what)) in lines.iter().skip(at).take(room * per_row).enumerate() {
        let (row, x) = (top + i % room, 3 + i / room * width);
        if what.is_empty() {
            let _ = write!(out, "\x1b[{row};{x}H\x1b[1m{ACCENT}{k}\x1b[0m");
        } else {
            let _ = write!(out, "\x1b[{row};{}H{}{DIM}{}\x1b[0m", x + 2, fit(k, 22), fit(what, width.saturating_sub(26)));
        }
    }
    (at, lines.len() > room * per_row)
}

/// Rows `skip..skip+shown` of a text-drawn picture at the 0-based cell (`col`, `row`).
fn write_cells(out: &mut Vec<u8>, frame: &underlay::Frame, col: u16, row: u16, skip: u16, shown: u16) {
    for r in skip..(skip + shown).min(frame.rows) {
        let _ = write!(out, "\x1b[{};{}H\x1b[0m", row + (r - skip) + 1, col + 1);
        for c in 0..frame.cols {
            let cell = frame.cell(c, r);
            match cell.fg {
                Some([r, g, b]) => {
                    let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
                }
                None => out.extend_from_slice(b"\x1b[39m"),
            }
            match cell.bg {
                Some([r, g, b]) => {
                    let _ = write!(out, "\x1b[48;2;{r};{g};{b}m");
                }
                None => out.extend_from_slice(b"\x1b[49m"),
            }
            let mut utf8 = [0; 4];
            out.extend_from_slice(cell.ch.encode_utf8(&mut utf8).as_bytes());
        }
        out.extend_from_slice(b"\x1b[0m");
    }
}

/// A message from a `message` event or a chat's `last` object.
fn msg_from(v: &Value) -> Message {
    Message {
        id: v["id"].as_str().unwrap_or("").to_string(),
        from: v["from"].as_str().unwrap_or("").to_string(),
        mine: v["mine"].as_bool().unwrap_or(false),
        text: v["text"].as_str().unwrap_or("").to_string(),
        time: v["time"].as_i64().unwrap_or(0),
        media: media_of(&v["media"]),
        avatar: v["avatar"].as_str().filter(|f| !f.is_empty()).map(str::to_string),
        sender: v["sender"].as_str().unwrap_or("").to_string(),
        reply_to: v["reply_to"].as_str().map(str::to_string),
        quote: v["quote"].as_str().filter(|q| !q.is_empty()).map(str::to_string),
        tag: v["tag"].as_str().filter(|t| !t.is_empty()).map(str::to_string),
        edited: v["edited"].as_bool().unwrap_or(false),
        reactions: reactions_of(&v["reactions"]),
        poll: poll_of(&v["poll"]),
        status: v["status"].as_str().map(str::to_string),
        forwarded: v["forwarded"].as_str().map(str::to_string),
        forwarded_avatar: v["forwarded_avatar"].as_str().filter(|f| !f.is_empty()).map(str::to_string),
        buttons: v["buttons"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                row.as_array()
                    .into_iter()
                    .flatten()
                    .map(|b| model::Button {
                        text: b["text"].as_str().unwrap_or("").to_string(),
                        kind: b["kind"].as_str().unwrap_or("other").to_string(),
                        data: b["data"].as_str().unwrap_or("").to_string(),
                        app: b["app"].as_str().map(str::to_string),
                    })
                    .collect()
            })
            .collect(),
        keyboard: v["keyboard"]
            .as_array()
            .map(|rows| rows.iter().map(|r| r.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()).collect()),
        keyboard_off: v["keyboard_off"].as_bool().unwrap_or(false),
    }
}

/// A message's delivery as a mark after it: ⏱ on its way, ✓ sent, ✓✓
/// delivered, ✓✓ in the accent colour read, ⚠ not sent.
fn status_mark(status: &str) -> Option<(String, usize)> {
    // always TICK_W columns, so the times before them line up
    Some(match status {
        "sending" => (format!("{DIM}⏱\x1b[0m"), 2),
        "sent" => (format!("{DIM}✓\x1b[0m "), 2),
        "delivered" => (format!("{DIM}✓✓\x1b[0m"), 2),
        "read" => (format!("{ACCENT}✓✓\x1b[0m"), 2),
        "failed" => (format!("{ACCENT}⚠\x1b[0m "), 2),
        _ => return None,
    })
}

/// The columns kept at the right of every message for its ticks (a space
/// and two), so all times end in one column.
const TICK_W: usize = 3;

/// The columns a line takes on screen, its colour codes left out.
fn shown_width(s: &str) -> usize {
    let mut plain = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            // CSI: ESC [ … final byte (@ to ~)
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            continue;
        }
        plain.push(c);
    }
    plain.width()
}

/// A bot keyboard key on its line: (first column, past the last, its text).
type KeySpot = (usize, usize, String);

/// A link in the desktop's browser.
fn open_link(url: &str) {
    if let Ok(mut c) = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || c.wait());
    }
}

/// Words onto the desktop's clipboard (Wayland, then X).
fn copy_text(text: &str) -> bool {
    for (cmd, args) in [("wl-copy", &[][..]), ("xclip", &["-selection", "clipboard"][..])] {
        if let Ok(mut c) = std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut i) = c.stdin.take() {
                let _ = i.write_all(text.as_bytes());
            }
            return c.wait().is_ok_and(|s| s.success());
        }
    }
    false
}

/// How far a delivery has got (only ever moves on).
fn status_rank(s: Option<&str>) -> u8 {
    match s {
        Some("sending") => 1,
        Some("sent") => 2,
        Some("delivered") => 3,
        Some("read") => 4,
        _ => 0,
    }
}

/// A helper's poll.
fn poll_of(v: &Value) -> Option<model::Poll> {
    let opts = v["options"].as_array()?;
    Some(model::Poll {
        question: v["question"].as_str().unwrap_or("").to_string(),
        options: opts
            .iter()
            .map(|o| model::PollOption {
                id: o["id"].as_str().unwrap_or("").to_string(),
                text: o["text"].as_str().unwrap_or("").to_string(),
                votes: o["votes"].as_u64().unwrap_or(0) as u32,
                percent: o["percent"].as_u64().unwrap_or(0) as u32,
                mine: o["mine"].as_bool().unwrap_or(false),
            })
            .collect(),
        total: v["total"].as_u64().unwrap_or(0) as u32,
        multiple: v["multiple"].as_bool().unwrap_or(false),
        quiz: v["quiz"].as_bool().unwrap_or(false),
        closed: v["closed"].as_bool().unwrap_or(false),
        readonly: v["readonly"].as_bool().unwrap_or(false),
    })
}

/// glibc's allocator: two arenas, not one per picture worker (each keeps
/// what its thread freed, and eight of them held tens of MB doing nothing),
/// and big buffers (pictures, a GIF's frames) straight from the system and
/// back to it when freed (glibc would otherwise move the line up after the
/// first such free and put them in the heap, which then can't shrink).
/// musl's allocator gives memory back by itself.
#[cfg(target_env = "gnu")]
fn tune_malloc() {
    // SAFETY: mallopt only sets glibc tunables, before any thread starts
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 2 << 20);
    }
}
#[cfg(not(target_env = "gnu"))]
fn tune_malloc() {}

/// Memory freed (pictures let go, chats closed) back to the system.
#[cfg(target_env = "gnu")]
fn trim_malloc() {
    // SAFETY: malloc_trim only returns free heap pages to the kernel
    unsafe {
        libc::malloc_trim(0);
    }
}
#[cfg(not(target_env = "gnu"))]
fn trim_malloc() {}

/// The allocator's bytes in use, free but held, and mapped (glibc only).
#[cfg(target_env = "gnu")]
fn malloc_counts() -> (usize, usize, usize) {
    // SAFETY: mallinfo2 only reads the allocator's counters
    let m = unsafe { libc::mallinfo2() };
    (m.uordblks, m.fordblks, m.hblkhd)
}
#[cfg(not(target_env = "gnu"))]
fn malloc_counts() -> (usize, usize, usize) {
    (0, 0, 0)
}

/// A release keeps the programs chat runs (ffmpeg, ffprobe, pango-view) in
/// `tools/` beside it, and an emoji font with a fontconfig file there: they
/// come first, for chat and its helpers.
fn use_bundled_tools() {
    let Some(tools) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("tools"))) else { return };
    if !tools.is_dir() {
        return;
    }
    let mut dirs = vec![tools.clone()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    let fonts = tools.join("fonts.conf");
    // SAFETY: at the start of main, before any thread
    unsafe {
        if let Ok(path) = std::env::join_paths(dirs) {
            std::env::set_var("PATH", path);
        }
        if fonts.is_file() && std::env::var_os("FONTCONFIG_FILE").is_none() {
            std::env::set_var("FONTCONFIG_FILE", fonts);
        }
    }
}

fn main() -> io::Result<()> {
    use_bundled_tools();
    // the background process that runs the helpers for every window
    if std::env::args().nth(1).as_deref() == Some("--hub") {
        return hub::serve();
    }
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        std::process::exit(cli::mcp(std::env::args().any(|a| a == "--push")));
    }
    // reading and sending from scripts, without the window
    if matches!(std::env::args().nth(1).as_deref(), Some("--cli" | "cli")) {
        std::process::exit(cli::run(std::env::args().skip(2).collect()));
    }
    tune_malloc();
    let (tx, rx): (Sender<Event>, Receiver<Event>) = channel();
    let tx_keep = tx.clone();
    let hub = match hub::Hub::connect(tx) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("chat: {e}");
            std::process::exit(1);
        }
    };
    let saved = term::saved_mode()?;
    std::panic::set_hook(Box::new(move |info| {
        term::restore(&saved);
        eprintln!("{info}");
    }));
    let _screen = term::Screen::enter()?;
    wake::on_new_size();
    let mut stdout = io::stdout();
    stdout.write_all(input::PASTE_ON)?;
    // what the terminal can show; UC_GRAPHICS=none|direct|zlib|shm overrides it
    let caps = probe::probe();
    let transfer = match std::env::var("UC_GRAPHICS").ok().as_deref() {
        Some("none") => None,
        Some("direct") => Some(underlay::kitty::Transfer::Direct),
        Some("zlib") => Some(underlay::kitty::Transfer::Zlib),
        Some("shm") => Some(underlay::kitty::Transfer::Shared),
        _ => caps.transfer,
    };
    let cell = caps.cell.or(term::size()?.cell).unwrap_or((8, 16));
    // what was found, for "why do pictures look like this" questions
    let _ = std::fs::write(
        accounts::data_dir().join("terminal.log"),
        format!(
            "TERM={} TERM_PROGRAM={}\nprobe: graphics {:?}, cell {:?}\nwindow cell {:?}\nused: graphics {:?}, cell {:?}\n",
            std::env::var("TERM").unwrap_or_default(),
            std::env::var("TERM_PROGRAM").unwrap_or_default(),
            caps.transfer,
            caps.cell,
            term::size().ok().and_then(|s| s.cell),
            transfer,
            cell
        ),
    );
    let accounts = accounts::load();
    let mut app = App::new(accounts, config::Config::load(), hub, tx_keep, transfer, cell);
    let ids: Vec<String> = app.accounts.iter().map(|a| a.id.clone()).collect();
    for id in ids {
        app.start_helper(&id);
    }
    // every emoji picture made once, in the background (about 20 ms each),
    // so the picker opens full
    if app.tiles.is_some() {
        let missing: Vec<String> = emoji::all().into_iter().filter(|e| emojipic::ready(e).is_none()).map(str::to_string).collect();
        if !missing.is_empty() {
            // (not marked asked: the picker still puts its page first)
            let tx = app.tx.clone();
            emojipic::make(missing, false, move || {
                let _ = tx.send(Event { account: "emoji".into(), body: Some(json!({ "ev": "emoji_ready" })) });
                wake::wake();
            });
        }
    }
    let mut last_size = None;
    let mut dirty = true;
    let mut last_frame = Instant::now();
    let mut status_shown = false;
    let mut last_trim = Instant::now();
    // UC_MEMSTAT=<file>: what the window holds, every 5 s (counts only)
    let memstat = std::env::var_os("UC_MEMSTAT");
    let mut last_memstat = Instant::now() - Duration::from_secs(10);
    while !app.quit {
        if let Some(path) = &memstat
            && last_memstat.elapsed() >= Duration::from_secs(5)
        {
            last_memstat = Instant::now();
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| {
                use std::io::Write as _;
                writeln!(f, "{}", app.memory_report())
            });
        }
        // memory freed (pictures let go, chats closed) back to the system
        if last_frame > last_trim && last_trim.elapsed() >= TRIM_TIME {
            last_trim = Instant::now();
            trim_malloc();
        }
        let size = term::size()?;
        // redraw once more when a status message runs out
        let status_now = app.status.as_ref().is_some_and(|(_, at)| at.elapsed() < STATUS_TIME);
        // a font made larger or smaller changes the cells, not only how many
        // there are (as yt): the window's own figures win over the probe
        if last_size.is_some_and(|l| l != (size.cols, size.rows))
            && let Some(c) = size.cell
        {
            app.cell = c;
        }
        if dirty || status_now != status_shown || last_size != Some((size.cols, size.rows)) {
            let mut out = Vec::with_capacity(16 * 1024);
            // one update for the terminal to show at once (no flicker)
            out.extend_from_slice(b"\x1b[?2026h");
            app.draw(&mut out, size);
            out.extend_from_slice(b"\x1b[?2026l");
            last_frame = Instant::now();
            stdout.write_all(&out)?;
            stdout.flush()?;
            last_size = Some((size.cols, size.rows));
            status_shown = status_now;
        }
        // a playing animation wants its next frame on time
        let frame = Duration::from_millis(app.anim_delay);
        // asleep until a key, an event (they wake it), or the next thing due
        let left = |since: Instant, after: Duration| after.saturating_sub(since.elapsed());
        let due = [
            app.animating.then(|| left(last_frame, frame)),
            app.look.due.map(|t| t.saturating_duration_since(Instant::now())),
            app.status.as_ref().filter(|_| status_shown).map(|s| left(s.1, STATUS_TIME)),
            app.actions.values().flatten().map(|a| left(a.3, ACTION_TIME)).min(),
            app.call.as_ref().filter(|c| c.since.is_some()).map(|_| left(last_frame, Duration::from_secs(1))),
            (last_frame > last_trim).then(|| left(last_trim, TRIM_TIME)),
            memstat.is_some().then(|| left(last_memstat, Duration::from_secs(5))),
        ];
        let wait = due.into_iter().flatten().min().map_or(Duration::from_secs(3600), |d| d + Duration::from_millis(1));
        let keys = input::keys(wait);
        dirty = !keys.is_empty() || (app.animating && last_frame.elapsed() >= frame);
        for k in keys {
            app.key(k);
            app.follow_chat();
        }
        while let Ok(ev) = rx.try_recv() {
            app.on_event(ev);
            dirty = true;
        }
        app.settle();
        app.look_now();
        if dirty {
            app.follow_chat();
            app.read_open();
            app.tell_looking();
        }
        if app.pics.collect() {
            dirty = true;
        }
        if app.prune_actions() {
            dirty = true;
        }
        // the call's clock ticks on; the bell rings once
        if app.call.as_ref().is_some_and(|c| c.since.is_some()) && last_frame.elapsed() >= Duration::from_secs(1) {
            dirty = true;
        }
        if std::mem::take(&mut app.bell) {
            stdout.write_all(b"\x07")?;
        }
    }
    // the hub keeps the helpers for other windows, and closes them a few
    // seconds after the last window
    stdout.write_all(input::PASTE_OFF)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_of_several_lines_shows_in_one_row() {
        let (shown, w) = input_view("a\nb\nc", 3, 20, true);
        assert_eq!((shown.as_str(), w), ("a↵b\x1b[7m↵\x1b[27mc", 5));
        // a long one doesn't take long (it was seconds a draw)
        let long = "рядок ".repeat(50_000);
        let t = Instant::now();
        assert_eq!(input_view(&long, long.len(), 30, true).1, 30);
        assert!(t.elapsed() < Duration::from_millis(200), "{:?}", t.elapsed());
    }

    #[test]
    fn keys_work_in_ukrainian_and_russian_layouts() {
        for (ua, us) in [
            ('й', 'q'),
            ('Й', 'Q'),
            ('х', '['),
            ('ж', ';'),
            ('є', '\''),
            ('ю', '.'),
            ('б', ','),
            ('ґ', '\\'),
            ('Ґ', '|'),
            ('ы', 's'),
            ('э', '\''),
            ('.', '/'),
            (',', '?'),
            ('Е', 'T'),
            ('В', 'D'),
            ('У', 'E'),
            ('ц', 'w'),
        ] {
            assert_eq!(latin(ua), us, "{ua}");
        }
        // letters of other alphabets and US keys stay as they are
        assert_eq!(latin('q'), 'q');
        assert_eq!(latin('ä'), 'ä');
    }

    pub fn account(id: &str, net: Net) -> Account {
        Account { id: id.into(), net, name: "Me".into(), user: "1".into(), saved: true, state: State::Ready, news: String::new() }
    }

    /// A window with these accounts, no terminal, and the hub's end of its line.
    pub fn window(accounts: Vec<Account>) -> (App, std::os::unix::net::UnixStream) {
        let (hub, other) = hub::Hub::stand_in();
        let (tx, _) = channel();
        let mut app = App::new(accounts, config::Config::default(), hub, tx, None, (8, 16));
        for id in app.accounts.iter().map(|a| a.id.clone()).collect::<Vec<_>>() {
            app.helpers.insert(id.clone(), app.hub.helper(&id));
        }
        (app, other)
    }

    #[test]
    fn a_helper_started_again_mixes_up_no_faces() {
        let dir = std::env::temp_dir().join(format!("uc-faces-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut app, _hub) = window(vec![account("tg", Net::Telegram)]);
        let say = |app: &mut App, body: Value| app.on_event(Event { account: "tg".into(), body: Some(body) });
        let draw = |app: &mut App| {
            let mut out = Vec::new();
            app.draw_file(&mut out, "tg", "7", 0, 0, (4, 2), 0, 2)
        };
        let face = |name: &str, red: u8| {
            let p = dir.join(name);
            image::RgbImage::from_pixel(8, 8, image::Rgb([red, 0, 0])).save(&p).unwrap();
            json!({ "ev": "file", "file": "7", "path": p })
        };
        say(&mut app, face("ann.png", 250));
        let end = Instant::now() + Duration::from_secs(20);
        while !matches!(draw(&mut app), Shown::Drawn) {
            assert!(Instant::now() < end, "never drawn");
            std::thread::sleep(Duration::from_millis(5));
            app.pics.collect();
        }
        // file 7 is another person's from now on
        say(&mut app, json!({ "ev": "restarting", "seconds": 0 }));
        say(&mut app, face("bob.png", 10));
        assert!(!matches!(draw(&mut app), Shown::Drawn), "Ann's face shown for Bob");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn older_chats_of_viber_show_when_they_come() {
        let (mut app, _hub) = window(vec![account("vb", Net::Viber)]);
        let say = |app: &mut App, body: Value| app.on_event(Event { account: "vb".into(), body: Some(body) });
        say(&mut app, json!({ "ev": "chat", "id": "1", "title": "Ann", "order": 5, "unread": 0 }));
        say(&mut app, json!({ "ev": "message", "chat": "1", "id": "2", "time": 9, "from": "Ann", "sender": "1", "text": "new" }));
        app.chats[0].history = History::Complete;
        say(&mut app, json!({ "ev": "log", "text": "agree on the phone" }));
        assert_eq!(app.accounts[0].news, "agree on the phone");
        let mut page = Vec::new();
        login::draw_accounts(&mut page, &app.accounts, 0, false, 80, 1);
        let page = String::from_utf8(page).unwrap();
        assert!(page.contains("agree on the phone") && page.contains("older chats"), "{page}");
        say(&mut app, json!({ "ev": "history_new" }));
        assert!(app.chats[0].history != History::Complete && app.chats[0].messages.is_empty());
    }

    #[test]
    fn reddit_and_viber_have_a_tab_once_there_is_an_account() {
        let (mut app, _hub) = window(vec![account("tg", Net::Telegram)]);
        assert_eq!(app.tabs(), [None, Some(Net::Telegram), Some(Net::WhatsApp), Some(Net::Discord)]);
        app.accounts.push(account("vb", Net::Viber));
        assert_eq!(app.tabs().len(), 5);
        app.next_tab(-1);
        assert_eq!(app.tab, Some(Net::Viber));
        // one more before it: still the same tab
        app.accounts.push(account("rd", Net::Reddit));
        assert_eq!((app.tab, app.tabs()[5]), (Some(Net::Viber), Some(Net::Viber)));
        app.switch_tab(6);
        assert_eq!(app.tab, Some(Net::Viber), "there is no seventh");
        app.next_tab(1);
        assert_eq!(app.tab, None);
        app.switch_tab(5);
        app.accounts.retain(|a| a.id != "vb");
        app.drop_account("none");
        assert_eq!(app.tab, None, "its account is gone");
    }

    #[test]
    fn reddit_offers_only_its_own_reactions() {
        let (mut app, hub) = window(vec![account("rd", Net::Reddit)]);
        let mut hub = std::io::BufReader::new(hub);
        let mut asked = |cmd: &str| loop {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut hub, &mut line).unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["cmd"]["cmd"] == cmd {
                return v["cmd"].clone();
            }
        };
        let say = |app: &mut App, body: Value| app.on_event(Event { account: "rd".into(), body: Some(body) });
        say(&mut app, json!({ "ev": "chat", "id": "!a", "title": "Anna", "order": 9 }));
        app.pick(0);
        app.open_chat();
        say(&mut app, json!({ "ev": "message", "chat": "!a", "id": "$1", "from": "Anna", "text": "hi", "time": 5 }));
        let draw = |app: &mut App| {
            let mut out = Vec::new();
            app.draw_screen(&mut out, term::Size { cols: 120, rows: 40, cell: Some((8, 16)) });
            String::from_utf8_lossy(&out).to_string()
        };
        app.react("👍");
        assert!(app.chats[0].messages[0].reactions.is_empty(), "👍 is none of Reddit's");
        app.open_reactions();
        assert!(!draw(&mut app).contains("🥰"));
        app.react_key(Key::Enter);
        assert!(app.reacting.is_some(), "nothing to put yet");
        assert_eq!(asked("reaction_choices")["message"], "$1");
        say(&mut app, json!({ "ev": "reaction_choices", "for": "$1", "emojis": ["custom:mxc://r/1", "custom:mxc://r/2"] }));
        let shown = draw(&mut app);
        assert!(!shown.contains("custom:"), "a name in place of a picture");
        assert_eq!(asked("custom_emoji")["ids"], "mxc://r/1,mxc://r/2");
        app.react_key(Key::Right);
        app.react_key(Key::Enter);
        assert_eq!(asked("react")["emoji"], "custom:mxc://r/2");
        // none known: said, not an empty bar
        app.open_reactions();
        say(&mut app, json!({ "ev": "reaction_choices", "for": "$1", "emojis": [] }));
        assert!(app.reacting.is_none());
    }

    /// Needs a display with a picture in its clipboard, e.g. Xvfb + xclip:
    /// `DISPLAY=:99 WAYLAND_DISPLAY= cargo test -- --ignored clipboard`.
    #[test]
    #[ignore]
    fn clipboard_picture_becomes_a_file() {
        match clipboard() {
            Ok(Clip::File(p)) => {
                assert!(p.is_file());
                println!("saved {}", p.display());
                let _ = std::fs::remove_file(p);
            }
            Ok(Clip::Text(t)) => panic!("got text: {t}"),
            Err(e) => panic!("{e}"),
        }
    }
}
