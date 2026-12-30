//! Accounts screen and the login steps: pick a network,
//! then QR code or phone number (+ code, + 2FA password), a Discord token, or
//! the browser's Reddit login.

use crate::accounts::{Account, State};
use crate::input::Key;
use crate::model::Net;
use crate::text::Cols;
use crate::text::{fit, wrap};
use crate::ui::{ACCENT, DIM, INPUT_BG, SELECT_BG};
use qrcode::{Color, QrCode};
use std::io::Write;

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Waiting for the helper; on error go back to the boxed step.
    Waiting(&'static str, Box<Step>),
    Method,
    Phone,
    Qr(String),
    Pairing(String),
    /// Discord: the QR code was scanned; confirm on the phone.
    Confirm(String),
    Code,
    Password,
    Email,
    /// Discord password, after the e-mail.
    LoginPassword(String),
    Token,
}

pub struct Login {
    pub account: String,
    pub net: Net,
    pub step: Step,
    pub field: String,
    pub hint: Option<String>,
    pub error: Option<String>,
    pub methods: Vec<String>,
    pub sel: usize,
}

/// What the app should do after a key on the login screen.
pub enum Action {
    None,
    /// Leave the login (drop an unfinished account).
    Cancel,
    /// Send this command to the account's helper.
    Send(serde_json::Value),
}

fn method_label(net: Net, m: &str) -> &str {
    match m {
        "token" if net == Net::Reddit => "paste the login cookie",
        "qr" => "QR code — scan it with the phone app",
        "phone" => "phone number",
        "password" => "e-mail and password",
        "token" => "token (advanced)",
        "browser" => "the login of your browser (Firefox, Zen, LibreWolf…)",
        "bot" => "bot token — sign in as a bot from @BotFather",
        _ => m,
    }
}

impl Login {
    pub fn new(account: &str, net: Net, step: Step) -> Login {
        Login { account: account.into(), net, step, field: String::new(), hint: None, error: None, methods: Vec::new(), sel: 0 }
    }

    pub fn set_step(&mut self, step: Step) {
        self.step = step;
        self.field.clear();
        self.error = None;
    }

    /// Wait for the helper, and come back to the current step on error.
    fn wait(&mut self, what: &'static str) {
        let back = Box::new(self.step.clone());
        self.step = Step::Waiting(what, back);
        self.error = None;
    }

    pub fn on_error(&mut self, text: String) {
        if let Step::Waiting(_, back) = &self.step {
            self.step = (**back).clone();
            // never leave a password in a field that is shown in clear
            self.field.clear();
        }
        self.error = Some(text);
    }

    fn typing(&self) -> bool {
        matches!(self.step, Step::Phone | Step::Code | Step::Password | Step::Email | Step::LoginPassword(_) | Step::Token)
    }

    pub fn key(&mut self, k: Key) -> Action {
        use serde_json::json;
        if k == Key::Esc {
            return Action::Cancel;
        }
        if self.step == Step::Method {
            match k {
                Key::Up => self.sel = self.sel.saturating_sub(1),
                Key::Down => self.sel = (self.sel + 1).min(self.methods.len().saturating_sub(1)),
                Key::Enter => match self.methods.get(self.sel).map(String::as_str) {
                    Some("qr") => {
                        self.wait("asking for a QR code…");
                        return Action::Send(json!({ "cmd": "login", "method": "qr" }));
                    }
                    Some("browser") => {
                        self.wait("looking for your browser's login…");
                        return Action::Send(json!({ "cmd": "login", "method": "browser" }));
                    }
                    Some("phone") => self.set_step(Step::Phone),
                    Some("password") => self.set_step(Step::Email),
                    Some("token" | "bot") => self.set_step(Step::Token),
                    _ => {}
                },
                _ => {}
            }
            return Action::None;
        }
        if !self.typing() {
            return Action::None;
        }
        match k {
            Key::Char(c) => self.field.push(c),
            Key::Paste(s) => self.field.push_str(s.trim()),
            Key::Backspace => {
                self.field.pop();
            }
            Key::Enter => {
                let v = self.field.trim().to_string();
                if v.is_empty() {
                    return Action::None;
                }
                match self.step.clone() {
                    Step::Email => self.set_step(Step::LoginPassword(v)),
                    Step::LoginPassword(email) => {
                        let password = self.field.clone();
                        self.wait("logging in…");
                        // on error, start again from the e-mail
                        self.step = Step::Waiting("logging in…", Box::new(Step::Email));
                        return Action::Send(json!({ "cmd": "login", "method": "password", "login": email, "password": password }));
                    }
                    Step::Phone => {
                        let digits: String = v.chars().filter(char::is_ascii_digit).collect();
                        if digits.len() < 7 {
                            self.error = Some("write the full number with the country code, e.g. +380…".into());
                            return Action::None;
                        }
                        self.wait("sending…");
                        return Action::Send(json!({ "cmd": "login", "method": "phone", "phone": format!("+{digits}") }));
                    }
                    Step::Code => {
                        self.wait("checking the code…");
                        return Action::Send(json!({ "cmd": "code", "value": v }));
                    }
                    Step::Password => {
                        self.wait("checking the password…");
                        return Action::Send(json!({ "cmd": "password", "value": self.field.clone() }));
                    }
                    Step::Token => {
                        self.wait(if self.net == Net::Reddit { "checking the cookie…" } else { "checking the token…" });
                        return Action::Send(match self.net {
                            Net::Telegram => json!({ "cmd": "login", "method": "bot", "token": v }),
                            _ => json!({ "cmd": "token", "value": v }),
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Action::None
    }

    pub fn hints(&self) -> &'static str {
        match self.step {
            Step::Method => "↑↓ pick  enter choose  esc back",
            Step::Qr(_) | Step::Pairing(_) | Step::Confirm(_) | Step::Waiting(..) => "esc back",
            _ => "enter next  esc back",
        }
    }

    /// Body text for this step: instructions, then what is asked.
    fn texts(&self) -> (Vec<String>, &'static str) {
        let net = self.net;
        let mut t: Vec<String> = Vec::new();
        let ask = match &self.step {
            Step::Email => "E-mail or phone number",
            Step::LoginPassword(email) => {
                t.push(format!("Logging in as {email}."));
                "Password"
            }
            Step::Confirm(who) => {
                let by = if who.is_empty() { String::new() } else { format!(" by {who}") };
                t.push(match &self.hint {
                    Some(h) => format!("Scanned{by}. {h}"),
                    None => format!("Scanned{by}. Confirm the login on your phone."),
                });
                ""
            }
            Step::Waiting(what, _) => {
                t.push((*what).into());
                ""
            }
            Step::Method => {
                if net == Net::Reddit {
                    t.push("This is Reddit's chat (direct messages, group chats and chat channels), not its posts. underchat uses the login of a browser where you are signed in to reddit.com: it reads that one cookie, keeps it on this computer and sends it to Reddit only.".into());
                }
                "How do you want to log in?"
            }
            Step::Phone => {
                t.push(format!("Your {} phone number, with the country code.", net.name()));
                "Phone number"
            }
            Step::Qr(_) => {
                t.push(match net {
                    Net::Telegram => "Open Telegram on your phone, go to Settings → Devices → Link Desktop Device, and scan this code.".into(),
                    Net::WhatsApp => "Open WhatsApp on your phone, go to Settings → Linked devices → Link a device, and scan this code.".into(),
                    Net::Discord => "Open Discord on your phone, go to the You tab → Settings (gear) → Scan QR Code, and scan this code.".into(),
                    Net::Viber => "Open Viber on your phone, go to More → the QR icon at the top, and scan this code. The phone stays signed in; keep Viber open there until you are in here.".into(),
                    Net::Reddit => String::new(), // it has no codes
                });
                ""
            }
            Step::Pairing(_) => {
                t.push("On your phone open WhatsApp → Settings → Linked devices → Link a device → Link with phone number instead, and enter this code:".into());
                ""
            }
            Step::Code => {
                t.push(match net {
                    Net::Discord => format!("Two-factor code{}.", self.hint.as_ref().map_or(String::new(), |h| format!(": {h}"))),
                    _ => format!("Telegram sent you a login code{}.", self.hint.as_ref().map_or(String::new(), |h| format!(" ({h})"))),
                });
                "Code"
            }
            Step::Password => {
                t.push("This account has two-step verification.".into());
                if let Some(h) = &self.hint {
                    t.push(format!("Password hint: {h}"));
                }
                "Password"
            }
            Step::Token => {
                if net == Net::Reddit {
                    t.push("Paste Reddit's login cookie. To get it: log in at reddit.com in the browser, press F12, open Storage (in Chrome: Application) → Cookies → https://www.reddit.com and copy the value of reddit_session.".into());
                    "Cookie"
                } else {
                    t.push("Paste your Discord token. To get it: log in at discord.com in the browser, press F12, open Network, reload, click a request to discord.com/api and copy its Authorization header.".into());
                    "Token"
                }
            }
        };
        if net == Net::Discord && matches!(self.step, Step::Method | Step::Qr(_) | Step::Email | Step::Token) {
            t.push("Using your own account in a third-party client breaks Discord's terms; the account can be banned.".into());
        }
        if net == Net::Reddit && matches!(self.step, Step::Method | Step::Token) {
            t.push("Reddit has no chat interface for other apps: this one does what its website does, which Reddit may not like. The account can be limited or banned.".into());
        }
        if net == Net::Viber && matches!(self.step, Step::Method | Step::Qr(_)) {
            t.push("Viber allows no other apps: this one links as Viber for Linux does. The account can be limited or banned.".into());
        }
        (t, ask)
    }

    pub fn draw(&self, out: &mut Vec<u8>, cols: usize, top: usize, bottom: usize) {
        let w = cols.saturating_sub(8).min(84);
        let x = (cols.saturating_sub(w)) / 2 + 1;
        let mut row = top + 1;
        let _ = write!(out, "\x1b[{row};{x}H\x1b[1mLog in to {ACCENT}{}\x1b[0m", self.net.name());
        row += 2;
        let (texts, ask) = self.texts();
        for t in &texts {
            for l in wrap(t, w) {
                let _ = write!(out, "\x1b[{row};{x}H{DIM}{l}\x1b[0m");
                row += 1;
            }
            row += 1;
        }
        match &self.step {
            Step::Method => {
                let _ = write!(out, "\x1b[{row};{x}H{ask}");
                row += 2;
                for (i, m) in self.methods.iter().enumerate() {
                    let picked = i == self.sel;
                    let (bg, mark) = if picked { (SELECT_BG, format!("{ACCENT}▌\x1b[39m")) } else { ("", " ".into()) };
                    let _ = write!(out, "\x1b[{row};{x}H{bg}{mark} {}\x1b[0m", fit(method_label(self.net, m), w.saturating_sub(2)));
                    row += 1;
                }
            }
            Step::Qr(link) => row = draw_qr(out, link, cols, row, bottom),
            Step::Pairing(code) => {
                let _ = write!(out, "\x1b[{row};{x}H\x1b[1m{ACCENT}{code}\x1b[0m");
                row += 1;
            }
            _ if self.typing() => {
                let _ = write!(out, "\x1b[{row};{x}H{ask}");
                row += 1;
                let secret = matches!(self.step, Step::Password | Step::LoginPassword(_) | Step::Token);
                let shown = if secret { "•".repeat(self.field.chars().count()) } else { self.field.clone() };
                let room = w.saturating_sub(3);
                let mut s = shown.as_str();
                while s.width() > room {
                    s = &s[s.char_indices().nth(1).map_or(s.len(), |(i, _)| i)..];
                }
                let _ = write!(out, "\x1b[{row};{x}H{INPUT_BG}{ACCENT}›\x1b[39m {s}\x1b[7m \x1b[27m{}\x1b[0m", " ".repeat(room.saturating_sub(s.width())));
                row += 1;
            }
            _ => {}
        }
        if let Some(e) = &self.error {
            row += 1;
            for l in wrap(e, w) {
                if row < bottom {
                    let _ = write!(out, "\x1b[{row};{x}H{ACCENT}{l}\x1b[0m");
                }
                row += 1;
            }
        }
    }
}

/// A QR code in half blocks (two modules per cell), black on white with a
/// quiet zone. Returns the next free row.
fn draw_qr(out: &mut Vec<u8>, link: &str, cols: usize, row: usize, bottom: usize) -> usize {
    let Ok(code) = QrCode::new(link.as_bytes()) else {
        let _ = write!(out, "\x1b[{row};3H{ACCENT}could not make a QR code\x1b[0m");
        return row + 1;
    };
    let n = code.width();
    let colors = code.to_colors();
    let quiet = 2;
    let side = n + 2 * quiet;
    let dark =
        |x: usize, y: usize| -> bool { x >= quiet && y >= quiet && x < n + quiet && y < n + quiet && colors[(y - quiet) * n + (x - quiet)] == Color::Dark };
    let height = side.div_ceil(2);
    if row + height > bottom || side > cols {
        let _ = write!(out, "\x1b[{row};3H{ACCENT}make the window bigger to show the QR code ({side}×{height} cells)\x1b[0m");
        return row + 1;
    }
    let x0 = (cols - side) / 2 + 1;
    for cy in 0..height {
        let _ = write!(out, "\x1b[{};{x0}H", row + cy);
        for x in 0..side {
            let (t, b) = (dark(x, 2 * cy), dark(x, 2 * cy + 1));
            let fg = if t { "0;0;0" } else { "255;255;255" };
            let bg = if b { "0;0;0" } else { "255;255;255" };
            let _ = write!(out, "\x1b[38;2;{fg}m\x1b[48;2;{bg}m▀");
        }
        out.extend_from_slice(b"\x1b[0m");
    }
    row + height
}

/// The accounts screen: saved accounts, then "+ add" rows.
pub fn draw_accounts(out: &mut Vec<u8>, accounts: &[Account], sel: usize, confirm: bool, cols: usize, top: usize) {
    let w = cols.saturating_sub(8).min(84);
    let x = (cols.saturating_sub(w)) / 2 + 1;
    let _ = write!(out, "\x1b[{};{x}H\x1b[1mAccounts\x1b[0m", top + 1);
    let mut row = top + 3;
    if accounts.is_empty() {
        let _ = write!(out, "\x1b[{row};{x}H{DIM}No accounts yet. Add one:\x1b[0m");
        row += 2;
    }
    let adds = Net::ALL;
    for i in 0..accounts.len() + adds.len() {
        let picked = i == sel;
        let (bg, mark) = if picked { (SELECT_BG, format!("{ACCENT}▌\x1b[39m")) } else { ("", " ".into()) };
        let line = if let Some(a) = accounts.get(i) {
            let (color, state) = match &a.state {
                State::Starting => (DIM, "○ connecting".to_string()),
                State::NeedLogin => (ACCENT, "○ needs login — enter".to_string()),
                State::Ready => ("\x1b[38;2;120;200;120m", "● online".to_string()),
                State::Down(e) => (ACCENT, format!("○ {e}")),
            };
            let left_w = w.saturating_sub(state.width() + 4);
            let name_w = left_w.saturating_sub(10).min(a.name.width().max(1)).max(1);
            let user_w = left_w.saturating_sub(10 + name_w + 2);
            format!("{}{}  {DIM}{}\x1b[39m  {color}{state}\x1b[0m", fit(a.net.name(), 10), fit(&a.name, name_w), fit(&a.user, user_w))
        } else {
            format!("{DIM}+ add\x1b[39m {}", adds[i - accounts.len()].name())
        };
        let _ = write!(out, "\x1b[{row};{x}H{bg}{mark} {line}\x1b[0m");
        row += 1;
    }
    if let Some(a) = accounts.get(sel).filter(|a| a.state == State::Ready && !confirm) {
        if a.net == Net::Viber {
            row += 1;
            let _ = write!(out, "\x1b[{row};{x}H{DIM}{}\x1b[0m", fit("h: get the older chats from the phone (it asks you there)", w));
            row += 1;
        }
        for line in wrap(&a.news, w) {
            let _ = write!(out, "\x1b[{row};{x}H{line}\x1b[0m");
            row += 1;
        }
    }
    if confirm {
        row += 1;
        let _ = write!(out, "\x1b[{row};{x}H{ACCENT}press d again to log out and delete this account's data here\x1b[0m");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(l: &Login) -> String {
        let mut out = Vec::new();
        l.draw(&mut out, 100, 1, 60);
        String::from_utf8_lossy(&out).to_string()
    }

    #[test]
    fn reddit_signs_in_with_the_browser_or_its_cookie() {
        let mut l = Login::new("rd", Net::Reddit, Step::Method);
        l.methods = vec!["browser".into(), "token".into()];
        let page = shown(&l);
        assert!(page.contains("the login of your browser") && page.contains("paste the login cookie") && page.contains("banned"), "{page}");
        let Action::Send(v) = l.key(Key::Enter) else { panic!("nothing sent") };
        assert_eq!(v, serde_json::json!({ "cmd": "login", "method": "browser" }));
        l.on_error("No Reddit login found".into());
        assert!(l.step == Step::Method && shown(&l).contains("No Reddit login found"));
        l.key(Key::Down);
        l.key(Key::Enter);
        l.key(Key::Paste(" abc \n".into()));
        let page = shown(&l);
        assert!(page.contains("reddit_session") && !page.contains("Discord") && !page.contains("abc"), "{page}");
        let Action::Send(v) = l.key(Key::Enter) else { panic!("nothing sent") };
        assert_eq!(v, serde_json::json!({ "cmd": "token", "value": "abc" }));
    }

    #[test]
    fn viber_shows_its_code_and_the_risk() {
        let link = format!("viber://auth?u={}&k={}.&r=1&v=2", "a".repeat(40), "k".repeat(43));
        let page = shown(&Login::new("vb", Net::Viber, Step::Qr(link)));
        assert!(page.contains("Open Viber on your phone") && page.contains("banned") && page.contains('▀'), "{page}");
    }
}
