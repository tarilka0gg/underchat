//! Settings kept between runs, in `~/.config/underchat/config`, written the
//! same way as yt's: `key = value` lines.

use underlay::Style;

/// The picture styles `g`/`G` step through, as in yt.
/// The picture styles g / G go through: the art ones, then plain pictures
/// (chosen only by the user: the art styles stay the default).
pub const STYLES: [Style; 4] = [Style::OverMini, Style::EdgeMini, Style::Mini, Style::Image];
/// How many times finer than the terminal grid mini ASCII is drawn (`z`).
pub const SCALES: [f32; 5] = [1.0, 2.0, 3.0, 4.0, 5.0];

/// What is taken out of our microphone in calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Voice {
    Off,
    /// fans, keys, the room
    Noise,
    /// other people too: only the recorded voice stays
    Mine,
}

impl Voice {
    /// as the helpers call it
    pub fn name(self) -> &'static str {
        match self {
            Voice::Off => "off",
            Voice::Noise => "noise",
            Voice::Mine => "mine",
        }
    }

    pub fn next(self) -> Voice {
        match self {
            Voice::Off => Voice::Noise,
            Voice::Noise => Voice::Mine,
            Voice::Mine => Voice::Off,
        }
    }
}

/// What a desktop notification of a new message says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notify {
    Off,
    /// who wrote, not what
    Name,
    Text,
}

impl Notify {
    pub fn name(self) -> &'static str {
        match self {
            Notify::Off => "off",
            Notify::Name => "name",
            Notify::Text => "on",
        }
    }

    pub fn next(self) -> Notify {
        match self {
            Notify::Text => Notify::Name,
            Notify::Name => Notify::Off,
            Notify::Off => Notify::Text,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub style: Style,
    pub scale: f32,
    /// The dimmed picture under the letters (no black rows between them).
    pub fill: bool,
    /// How an open chat is laid out (`w` steps through them).
    pub layout: Layout,
    /// The account whose chats the list shows (`A`); None = the first.
    pub account: Option<String>,
    /// Channels and servers above people and groups in the list (`C`).
    pub channels_first: bool,
    /// Call microphone and output (PulseAudio names); None = the default.
    pub call_input: Option<String>,
    pub call_output: Option<String>,
    /// What is taken out of the microphone in calls.
    pub call_voice: Voice,
    /// Desktop notifications (`n` in the list).
    pub notify: Notify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// The chat list, the chat and the info pane.
    All,
    /// The chat and the info pane on the right.
    Info,
    /// The chat alone.
    One,
}

impl Layout {
    pub fn next(self) -> Layout {
        match self {
            Layout::All => Layout::Info,
            Layout::Info => Layout::One,
            Layout::One => Layout::All,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Layout::All => "all",
            Layout::Info => "info",
            Layout::One => "one",
        }
    }
}

impl Default for Config {
    fn default() -> Config {
        Config {
            style: Style::OverMini,
            scale: 2.0,
            fill: true,
            layout: Layout::All,
            account: None,
            channels_first: true,
            call_input: None,
            call_output: None,
            call_voice: Voice::Noise,
            notify: Notify::Text,
        }
    }
}

pub fn step_style(style: Style, forward: bool) -> Style {
    let n = STYLES.len();
    let i = STYLES.iter().position(|s| *s == style).unwrap_or(0);
    STYLES[if forward { (i + 1) % n } else { (i + n - 1) % n }]
}

pub fn next_scale(scale: f32) -> f32 {
    let i = SCALES.iter().position(|s| (*s - scale).abs() < 0.01).map_or(0, |i| (i + 1) % SCALES.len());
    SCALES[i]
}

impl Config {
    fn path() -> std::path::PathBuf {
        crate::accounts::config_dir().join("config")
    }

    pub fn load() -> Config {
        let text = std::fs::read_to_string(Self::path()).unwrap_or_default();
        Self::parse(&text)
    }

    fn parse(text: &str) -> Config {
        let mut c = Config::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match (k.trim(), v.trim()) {
                ("style", v) => c.style = Style::from_name(v).filter(|s| STYLES.contains(s)).unwrap_or(c.style),
                ("scale", v) => {
                    if let Ok(x) = v.parse::<f32>() {
                        c.scale = SCALES.into_iter().min_by(|a, b| (a - x).abs().total_cmp(&(b - x).abs())).unwrap_or(2.0);
                    }
                }
                ("fill", v) => c.fill = v != "off",
                ("channels", v) => c.channels_first = v != "below",
                ("call_microphone", v) => c.call_input = (!v.is_empty() && v != "default").then(|| v.to_string()),
                ("call_output", v) => c.call_output = (!v.is_empty() && v != "default").then(|| v.to_string()),
                ("call_noise_removal", "off") => c.call_voice = Voice::Off,
                ("call_noise_removal", "mine") => c.call_voice = Voice::Mine,
                ("notifications", v) => c.notify = [Notify::Off, Notify::Name].into_iter().find(|n| n.name() == v).unwrap_or(Notify::Text),
                ("account", v) => c.account = (!v.is_empty() && v != "all").then(|| v.to_string()),
                ("layout", v) => c.layout = [Layout::All, Layout::Info, Layout::One].into_iter().find(|l| l.name() == v).unwrap_or(c.layout),
                _ => {}
            }
        }
        c
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(crate::accounts::config_dir());
        let _ = std::fs::write(Self::path(), self.save_to_string());
    }

    fn save_to_string(&self) -> String {
        format!(
            "# underchat settings\n# pictures: over-mini, edge-mini, mini or image (g/G)\nstyle = {}\n# mini ASCII this many times finer than the terminal grid (z)\nscale = {}\n# the picture, dimmed, between the letter rows instead of black: on or off (b)\nfill = {}\n# an open chat: all (list, chat, info), info (chat and info) or one (the chat alone) (w)\nlayout = {}\n# the account the chat list shows (A)\naccount = {}\n# channels and servers: above or below people and groups (C)\nchannels = {}\n# calls: the microphone and the output (default, or a device from the call view's i / o)\ncall_microphone = {}\ncall_output = {}\n# take the noise out of the microphone: on, off, or mine (other people too) (n in the call view)\ncall_noise_removal = {}\n# desktop notifications: on, name (who wrote, not what) or off (n in the list)\nnotifications = {}\n",
            self.style.name(),
            self.scale,
            if self.fill { "on" } else { "off" },
            self.layout.name(),
            self.account.as_deref().unwrap_or("all"),
            if self.channels_first { "above" } else { "below" },
            self.call_input.as_deref().unwrap_or("default"),
            self.call_output.as_deref().unwrap_or("default"),
            match self.call_voice {
                Voice::Off => "off",
                Voice::Noise => "on",
                Voice::Mine => "mine",
            },
            self.notify.name()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_step() {
        let c = Config::parse("style = edge-mini\nscale = 3.2\n");
        assert_eq!(
            c,
            Config {
                style: Style::EdgeMini,
                scale: 3.0,
                fill: true,
                layout: Layout::All,
                account: None,
                channels_first: true,
                call_input: None,
                call_output: None,
                call_voice: Voice::Noise,
                notify: Notify::Text
            }
        );
        assert!(!Config::parse("channels = below").channels_first);
        for v in [Voice::Off, Voice::Noise, Voice::Mine] {
            let c = Config { call_voice: v, ..Config::default() };
            assert_eq!(Config::parse(&c.save_to_string()).call_voice, v);
        }
        for n in [Notify::Off, Notify::Name, Notify::Text] {
            let c = Config { notify: n, ..Config::default() };
            assert_eq!(Config::parse(&c.save_to_string()).notify, n);
        }
        assert_eq!(Config::parse("account = telegram-17").account.as_deref(), Some("telegram-17"));
        assert_eq!(Config::parse("account = all").account, None);
        assert!(!Config::parse("fill = off").fill);
        assert_eq!(Config::parse("layout = one").layout, Layout::One);
        assert_eq!(Layout::One.next(), Layout::All);
        let c = Config { layout: Layout::Info, ..Config::default() };
        assert_eq!(Config::parse(&c.save_to_string()), c);
        assert_eq!(Config::parse("style = braille"), Config::default());
        // the art styles, then plain pictures, round again
        assert_eq!(step_style(Style::OverMini, false), Style::Image);
        assert_eq!(step_style(Style::Mini, true), Style::Image);
        assert_eq!(step_style(Style::Image, true), Style::OverMini);
        assert_eq!(Config::parse("style = image").style, Style::Image);
        assert_eq!(next_scale(5.0), 1.0);
        assert_eq!(next_scale(2.0), 3.0);
    }
}
