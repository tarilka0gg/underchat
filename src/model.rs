//! What the UI shows, filled from the helpers' `chat` and `message` events.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Net {
    Telegram,
    WhatsApp,
    Discord,
    Reddit,
    Viber,
}

impl Net {
    /// In the order the window lists them.
    pub const ALL: [Net; 5] = [Net::Telegram, Net::WhatsApp, Net::Discord, Net::Reddit, Net::Viber];

    pub fn name(self) -> &'static str {
        match self {
            Net::Telegram => "Telegram",
            Net::WhatsApp => "WhatsApp",
            Net::Discord => "Discord",
            Net::Reddit => "Reddit",
            Net::Viber => "Viber",
        }
    }
}

/// A picture in a message: a photo, a sticker, or the still of a GIF/video.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    /// "photo", "sticker", "gif", "video".
    pub kind: String,
    /// The helper's file id (ask for it with `download`).
    pub file: String,
    pub w: u32,
    pub h: u32,
    /// The moving version (animated stickers, GIFs): file id and format
    /// ("webm", "mp4", "tgs").
    pub anim: Option<(String, String)>,
    /// The whole video, round video, voice or audio file, played in the
    /// viewer.
    pub play: Option<Play>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Play {
    pub file: String,
    /// Seconds.
    pub duration: u32,
    /// Bytes (0 when unknown).
    pub size: u64,
}

impl Media {
    /// Played with sound in the viewer (a GIF only loops in place).
    pub fn playable(&self) -> bool {
        self.play.is_some()
    }

    /// Nothing to draw: a voice or audio message.
    pub fn sound_only(&self) -> bool {
        matches!(self.kind.as_str(), "voice" | "audio")
    }
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: String,
    pub from: String,
    pub mine: bool,
    pub text: String,
    /// Unix seconds.
    pub time: i64,
    pub media: Option<Media>,
    /// The sender's profile picture (helper file id).
    pub avatar: Option<String>,
    /// Who sent it (the network's id), to give it a picture found later.
    pub sender: String,
    /// The message this one answers, and the part of it quoted.
    pub reply_to: Option<String>,
    pub quote: Option<String>,
    /// The sender's member tag in the group.
    pub tag: Option<String>,
    pub edited: bool,
    pub reactions: Vec<Reaction>,
    /// A poll: its question, options and votes.
    pub poll: Option<Poll>,
    /// Ours: sending, sent, delivered, read or failed (None: not ours or
    /// not told).
    pub status: Option<String>,
    /// Forwarded: from whom ("" when the network doesn't say).
    pub forwarded: Option<String>,
    /// The picture of whom it was forwarded from.
    pub forwarded_avatar: Option<String>,
    /// A bot's buttons under it, in rows.
    pub buttons: Vec<Vec<Button>>,
    /// A bot's keyboard in place of ours (rows of texts), or that it went.
    pub keyboard: Option<Vec<Vec<String>>>,
    pub keyboard_off: bool,
}

/// A bot's button: what it says and does (callback, url, switch, copy, other).
#[derive(Clone, Debug, PartialEq)]
pub struct Button {
    pub text: String,
    pub kind: String,
    pub data: String,
    pub app: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Poll {
    pub question: String,
    pub options: Vec<PollOption>,
    pub total: u32,
    pub multiple: bool,
    pub quiz: bool,
    pub closed: bool,
    /// Votes can't be cast from here (WhatsApp).
    pub readonly: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PollOption {
    pub id: String,
    pub text: String,
    pub votes: u32,
    pub percent: u32,
    pub mine: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reaction {
    /// The emoji, "custom" (a custom emoji) or "paid" (stars).
    pub emoji: String,
    pub count: u32,
    /// One of them is yours.
    pub mine: bool,
}

impl Message {
    /// The text to show under a picture: the caption, without the
    /// "[photo]"-style label the picture replaces.
    pub fn caption(&self) -> &str {
        let Some(m) = &self.media else { return &self.text };
        if m.kind == "sticker" {
            return "";
        }
        match self.text.strip_prefix('[').and_then(|t| t.split_once(']')) {
            Some((_, rest)) => rest.trim_start(),
            None => &self.text,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum History {
    /// Nothing asked yet.
    Unloaded,
    Loading,
    Loaded,
    /// Asked for older messages and got none: this is the start of the chat.
    Complete,
}

pub struct Chat {
    pub account: String,
    pub id: String,
    pub net: Net,
    pub title: String,
    pub unread: u32,
    /// Sort key from the network (higher = higher in the list).
    pub order: i64,
    pub last: Option<Message>,
    /// The chat's picture (helper file id).
    pub photo: Option<String>,
    /// Messages fetched only because others answer them (not in the
    /// loaded history), by id.
    pub context: std::collections::HashMap<String, Message>,
    /// For the right pane: the group's description or the person's bio,
    /// and how many members (None until the helper answers).
    pub info: Option<(String, Option<u64>)>,
    /// Oldest first.
    pub messages: Vec<Message>,
    pub history: History,
    /// Message count when the last history request went out.
    pub asked_at: usize,
    /// A topic (Telegram) or thread (Discord): the chat it belongs to.
    pub parent: Option<String>,
    /// Made of topics (a Telegram forum, a Discord forum): opening it lists
    /// them instead of messages.
    pub forum: bool,
    /// Can have threads (a Discord text channel): space lists them.
    pub threads: bool,
    /// A broadcast channel / Discord server: the list's lower section.
    pub channel: bool,
    /// A Discord server's voice channel: c joins it.
    pub voice: bool,
    /// Not in the list: found with `/` and here while it is open.
    pub guest: bool,
    /// `messages` are an older part of the chat (around a found message),
    /// not up to the newest: which part, for the answers about it.
    pub part: Option<u64>,
}

impl Chat {
    pub fn new(account: &str, id: &str, net: Net) -> Chat {
        Chat {
            account: account.into(),
            id: id.into(),
            net,
            title: String::new(),
            unread: 0,
            order: 0,
            last: None,
            photo: None,
            context: Default::default(),
            info: None,
            messages: Vec::new(),
            history: History::Unloaded,
            asked_at: 0,
            parent: None,
            forum: false,
            threads: false,
            channel: false,
            voice: false,
            guest: false,
            part: None,
        }
    }

    /// Let go of the messages: asked for again when it is looked at.
    pub fn unload(&mut self) {
        self.messages.clear();
        self.history = History::Unloaded;
        self.asked_at = 0;
        self.part = None;
    }

    pub fn last(&self) -> Option<&Message> {
        self.messages.last().filter(|m| self.last.as_ref().is_none_or(|l| m.time >= l.time)).or(self.last.as_ref())
    }

    /// Add or replace a message, keeping time order.
    pub fn put(&mut self, m: Message, replaces: Option<&str>) {
        if let Some(old) = replaces
            && let Some(i) = self.messages.iter().position(|x| x.id == old)
        {
            self.messages.remove(i);
        }
        if let Some(x) = self.messages.iter_mut().find(|x| x.id == m.id) {
            *x = m;
            return;
        }
        let key = |x: &Message| (x.time, x.id.parse::<i64>().unwrap_or(0));
        let at = self.messages.partition_point(|x| key(x) <= key(&m));
        self.messages.insert(at, m);
    }
}

/// Short local time: "14:05" today, "12 Dec" this year, else "12.12.25".
pub fn when(t: i64) -> String {
    let local = |t: i64| {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        #[allow(deprecated)] // musl's libc crate deprecates the alias; the size is right
        let tt = t as libc::time_t;
        unsafe { libc::localtime_r(&tt, &mut tm) };
        tm
    };
    if t <= 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (a, b) = (local(t), local(now));
    if (a.tm_year, a.tm_yday) == (b.tm_year, b.tm_yday) {
        format!("{:02}:{:02}", a.tm_hour, a.tm_min)
    } else if a.tm_year == b.tm_year {
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        format!("{} {}", a.tm_mday, MONTHS[a.tm_mon as usize % 12])
    } else {
        format!("{:02}.{:02}.{:02}", a.tm_mday, a.tm_mon + 1, (a.tm_year + 1900) % 100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn m(id: &str, t: i64) -> Message {
        Message {
            id: id.into(),
            from: "a".into(),
            mine: false,
            text: id.into(),
            time: t,
            media: None,
            avatar: None,
            sender: String::new(),
            reply_to: None,
            quote: None,
            tag: None,
            edited: false,
            reactions: Vec::new(),
            poll: None,
            status: None,
            forwarded: None,
            forwarded_avatar: None,
            buttons: Vec::new(),
            keyboard: None,
            keyboard_off: false,
        }
    }
    #[test]
    fn put_orders_and_replaces() {
        let mut c = Chat::new("x", "1", Net::Telegram);
        c.put(m("5", 50), None);
        c.put(m("3", 30), None);
        c.put(m("9", 50), None);
        c.put(m("tmp", 60), None);
        c.put(m("10", 60), Some("tmp"));
        let ids: Vec<_> = c.messages.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["3", "5", "9", "10"]);
    }

    #[test]
    fn caption_drops_the_label() {
        let mut x = m("1", 0);
        x.text = "[photo] at the sea".into();
        assert_eq!(x.caption(), "[photo] at the sea");
        x.media = Some(Media { kind: "photo".into(), file: "7".into(), w: 800, h: 600, anim: None, play: None });
        assert_eq!(x.caption(), "at the sea");
        x.text = "[photo]".into();
        assert_eq!(x.caption(), "");
    }
}
