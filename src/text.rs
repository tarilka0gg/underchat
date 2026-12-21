//! Column-exact text helpers (same as ytcli's).
use unicode_width::UnicodeWidthChar;

/// Columns as the terminal draws them: one character at a time (emoji
/// joined by U+200D are drawn side by side), and a text-style emoji (❤)
/// two columns when U+FE0F follows it.
pub trait Cols {
    fn width(&self) -> usize;
}

impl Cols for str {
    fn width(&self) -> usize {
        let mut prev: Option<char> = None;
        let mut total = 0;
        for ch in self.chars() {
            total += char_cols(ch, prev);
            prev = Some(ch);
        }
        total
    }
}

impl Cols for String {
    fn width(&self) -> usize {
        self.as_str().width()
    }
}

/// Words from a network without what would steer the terminal (escape codes
/// and other control characters); new lines stay, tabs become spaces.
pub fn clean_str(s: &str) -> Option<String> {
    let bad = |c: char| c.is_control() && c != '\n';
    if !s.contains(bad) {
        return None;
    }
    Some(s.replace("\r\n", "\n").replace('\t', "    ").replace(bad, ""))
}

/// Every text in an event, cleaned; what is not shown but handed back or
/// opened (a button's data, a file's path) stays as it is.
pub fn clean(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::String(s) => {
            if let Some(c) = clean_str(s) {
                *s = c;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(clean),
        Value::Object(o) => o.iter_mut().filter(|(k, _)| *k != "data" && *k != "path").for_each(|(_, v)| clean(v)),
        _ => {}
    }
}

/// The web links in a text, each once, without the punctuation that ends
/// the sentence around them.
pub fn links(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in s.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '«' | '»' | '│')) {
        let low = word.to_ascii_lowercase();
        let Some(at) = ["https://", "http://", "www."].iter().filter_map(|p| low.find(p)).min() else { continue };
        let mut link = &word[at..];
        while let Some(last) = link.chars().next_back() {
            // a closing bracket belongs to the link when it opened there
            let close = |a: char| link.matches(last).count() > link.matches(a).count();
            let cut = matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '…' | '*') || (last == ')' && close('(')) || (last == ']' && close('['));
            if !cut {
                break;
            }
            link = &link[..link.len() - last.len_utf8()];
        }
        let link = if link.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("www.")) { format!("https://{link}") } else { link.to_string() };
        if link.len() > "https://".len() && !out.contains(&link) {
            out.push(link);
        }
    }
    out
}

/// `ch`'s columns after `prev`.
fn char_cols(ch: char, prev: Option<char>) -> usize {
    if ch == '\n' {
        return 1; // `fit` shows it as a space
    }
    if ch == '\u{fe0f}' {
        return usize::from(prev.is_some_and(|p| emoji_base(p) && p.width() == Some(1)));
    }
    ch.width().unwrap_or(0)
}

/// Text-style by default, an emoji with U+FE0F (the terminal's list).
pub fn emoji_base(u: char) -> bool {
    let u = u as u32;
    matches!(u, 0xa9 | 0xae | 0x203c | 0x2049 | 0x2122 | 0x2139 | 0x2194..=0x21aa | 0x231a..=0x23ff | 0x24c2 | 0x25aa..=0x25fe | 0x2600..=0x27bf | 0x2934 | 0x2935 | 0x2b05..=0x2b55 | 0x3030 | 0x303d | 0x3297 | 0x3299 | 0x1f000..=0x1faff)
}

/// An emoji (a reaction) drawn in colour: U+FE0F after each text-style part.
pub fn as_emoji(e: &str) -> String {
    let mut out = String::new();
    let mut it = e.chars().peekable();
    while let Some(ch) = it.next() {
        out.push(ch);
        if emoji_base(ch) && ch.width() == Some(1) && it.peek() != Some(&'\u{fe0f}') {
            out.push('\u{fe0f}');
        }
    }
    out
}

/// `s` cut or padded to exactly `width` columns.
pub fn fit(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let total = s.width();
    let mut prev = None;
    for ch in s.chars() {
        let w = char_cols(ch, prev);
        prev = Some(ch);
        if total > width && used + w + 1 > width {
            if used < width {
                out.push('…');
                used += 1;
            }
            break;
        }
        if used + w > width {
            break;
        }
        out.push(if ch == '\n' { ' ' } else { ch });
        used += w;
    }
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    out
}

/// Word-wrapped lines no wider than `width`; a word longer than a line (a
/// link, Chinese without spaces) goes on in the next ones.
pub fn wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    for para in s.split('\n') {
        // a line that fits stays as written (its spaces line up tables)
        if para.width() <= width {
            lines.push(para.to_string());
            continue;
        }
        // a table's line is cut, not wrapped: its columns stay in line
        if para.trim_start().starts_with(['┌', '│', '├', '└']) {
            lines.push(para.to_string());
            continue;
        }
        let mut line = String::new();
        for word in para.split_whitespace() {
            if !line.is_empty() && line.width() + 1 + word.width() > width {
                lines.push(std::mem::take(&mut line));
            }
            if word.width() > width {
                let (mut used, mut prev) = (0, None);
                for ch in word.chars() {
                    let w = char_cols(ch, prev);
                    if used + w > width && !line.is_empty() {
                        lines.push(std::mem::take(&mut line));
                        used = 0;
                    }
                    line.push(ch);
                    used += w;
                    prev = Some(ch);
                }
                continue;
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(line);
    }
    lines.into_iter().map(|l| fit(&l, width).trim_end().to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrap_keeps_spaces_and_tables() {
        assert_eq!(wrap("a   b", 10), ["a   b"]);
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        let row = "│ Математика      │   11   │";
        assert_eq!(wrap(row, 40), [row]);
        assert_eq!(wrap(row, 10), ["│ Математ…"]);
    }

    #[test]
    fn a_long_word_goes_on_in_the_next_lines() {
        assert_eq!(wrap("see https://a.bc/defghij ok", 10), ["see", "https://a.", "bc/defghij", "ok"]);
        assert_eq!(wrap("你好世界你好", 5), ["你好", "世界", "你好"]);
        assert_eq!(wrap("abcdefg hi", 5), ["abcde", "fg hi"]);
        // a mark on the letter before it stays with it
        assert_eq!(wrap("aaae\u{301}b", 4), ["aaae\u{301}", "b"]);
        assert_eq!(wrap("你好", 1).len(), 2);
    }

    #[test]
    fn links_in_a_text() {
        assert_eq!(
            links("see https://a.bc/x, (http://d.e/w_(f)) or www.g.hi. і ще https://a.bc/x"),
            ["https://a.bc/x", "http://d.e/w_(f)", "https://www.g.hi"]
        );
        assert_eq!(links("[docs](https://a.bc/ї?q=1)!"), ["https://a.bc/ї?q=1"]);
        assert!(links("no link: https:// www. ftp://x").is_empty());
    }

    #[test]
    fn nothing_from_a_network_steers_the_terminal() {
        let mut v = serde_json::json!({"text":"a\u{1b}]0;x\u{7}b\r\nc\td\u{9b}7m","n":1,"rows":[{"text":"\u{8}ok","data":"\u{1}"}],"path":"/a\u{1b}"});
        clean(&mut v);
        assert_eq!(v, serde_json::json!({"text":"a]0;xb\nc    d7m","n":1,"rows":[{"text":"ok","data":"\u{1}"}],"path":"/a\u{1b}"}));
        assert_eq!(fit("a\nb", 4), "a b ");
    }

    #[test]
    fn fit_pads_and_cuts() {
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("привіт", 6), "привіт");
    }
    #[test]
    fn emoji_columns_as_the_terminal_draws_them() {
        assert_eq!("❤".width(), 1);
        assert_eq!("❤\u{fe0f}".width(), 2);
        assert_eq!("🔥".width(), 2);
        // joined emoji are drawn one by one
        assert_eq!("👨\u{200d}💻".width(), 4);
        assert_eq!(as_emoji("❤"), "❤\u{fe0f}");
        assert_eq!(as_emoji("❤\u{200d}🔥"), "❤\u{fe0f}\u{200d}🔥");
        assert_eq!(as_emoji("❤\u{fe0f}"), "❤\u{fe0f}");
        assert_eq!(as_emoji("👍"), "👍");
        assert_eq!(fit("a❤\u{fe0f}b", 4), "a❤\u{fe0f}b");
    }
    #[test]
    fn wrap_words() {
        assert_eq!(wrap("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap("a\nb", 5), vec!["a", "b"]);
    }
}

/// The input line: text and a cursor (a byte offset; None = at the end, so
/// text changed from outside keeps the cursor at its end).
#[derive(Default, Debug)]
pub struct Draft {
    text: String,
    cur: Option<usize>,
}

impl std::ops::Deref for Draft {
    type Target = String;
    fn deref(&self) -> &String {
        &self.text
    }
}

impl std::ops::DerefMut for Draft {
    /// Changed as a whole: the cursor goes to the end.
    fn deref_mut(&mut self) -> &mut String {
        self.cur = None;
        &mut self.text
    }
}

impl Draft {
    pub fn set(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cur = None;
    }

    pub fn take(&mut self) -> String {
        self.cur = None;
        std::mem::take(&mut self.text)
    }

    /// The cursor's byte offset (on a character boundary).
    pub fn cursor(&self) -> usize {
        let mut c = self.cur.unwrap_or(self.text.len()).min(self.text.len());
        while !self.text.is_char_boundary(c) {
            c -= 1;
        }
        c
    }

    fn at(&mut self, c: usize) {
        self.cur = (c < self.text.len()).then_some(c);
    }

    /// Put `s` in place of bytes `start..end` (character boundaries), the
    /// cursor after it.
    pub fn replace(&mut self, start: usize, end: usize, s: &str) {
        let (start, end) = (start.min(self.text.len()), end.min(self.text.len()));
        self.text.replace_range(start..end, s);
        self.at(start + s.len());
    }

    pub fn insert(&mut self, s: &str) {
        let c = self.cursor();
        self.text.insert_str(c, s);
        self.at(c + s.len());
    }

    fn prev(&self, c: usize) -> usize {
        self.text[..c].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next(&self, c: usize) -> usize {
        self.text[c..].chars().next().map_or(c, |ch| c + ch.len_utf8())
    }

    pub fn left(&mut self) {
        let c = self.cursor();
        self.at(self.prev(c));
    }

    pub fn right(&mut self) {
        let c = self.cursor();
        self.at(self.next(c));
    }

    pub fn home(&mut self) {
        self.at(0);
    }

    pub fn end(&mut self) {
        self.cur = None;
    }

    /// The start of the word before the cursor (spaces skipped first).
    fn word_start(&self) -> usize {
        let c = self.cursor();
        let before = &self.text[..c];
        let trimmed = before.trim_end();
        trimmed.rfind(char::is_whitespace).map_or(0, |i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8))
    }

    /// Past the end of the word after the cursor.
    fn word_end(&self) -> usize {
        let c = self.cursor();
        let after = &self.text[c..];
        let lead = after.len() - after.trim_start().len();
        let rest = &after[lead..];
        c + lead + rest.find(char::is_whitespace).unwrap_or(rest.len())
    }

    pub fn word_left(&mut self) {
        let w = self.word_start();
        self.at(w);
    }

    pub fn word_right(&mut self) {
        let w = self.word_end();
        self.at(w);
    }

    /// Backspace: the character before the cursor.
    pub fn backspace(&mut self) {
        let c = self.cursor();
        if c > 0 {
            let p = self.prev(c);
            self.text.replace_range(p..c, "");
            self.at(p);
        }
    }

    /// Delete: the character under the cursor.
    pub fn delete(&mut self) {
        let c = self.cursor();
        let n = self.next(c);
        self.text.replace_range(c..n, "");
        self.at(c);
    }

    /// Ctrl-w: the word before the cursor.
    pub fn delete_word(&mut self) {
        let (w, c) = (self.word_start(), self.cursor());
        self.text.replace_range(w..c, "");
        self.at(w);
    }

    /// Ctrl-k: from the cursor to the end.
    pub fn delete_to_end(&mut self) {
        let c = self.cursor();
        self.text.truncate(c);
        self.cur = None;
    }
}

#[cfg(test)]
mod draft_tests {
    use super::*;

    fn typed(s: &str) -> Draft {
        let mut d = Draft::default();
        d.insert(s);
        d
    }

    #[test]
    fn moves_and_edits_at_the_cursor() {
        let mut d = typed("helo");
        d.left();
        d.insert("l");
        assert_eq!(d.as_str(), "hello");
        assert_eq!(d.cursor(), 4);
        d.home();
        d.delete();
        d.insert("H");
        assert_eq!(d.as_str(), "Hello");
        d.end();
        d.insert("!");
        assert_eq!(d.as_str(), "Hello!");
    }

    #[test]
    fn letters_of_any_size() {
        let mut d = typed("привіт👍");
        d.left();
        d.backspace();
        assert_eq!(d.as_str(), "приві👍");
        d.right();
        d.right();
        assert_eq!(d.cursor(), d.len());
    }

    #[test]
    fn words() {
        let mut d = typed("one two  three");
        d.word_left();
        assert_eq!(&d[d.cursor()..], "three");
        d.word_left();
        assert_eq!(&d[d.cursor()..], "two  three");
        d.word_right();
        assert_eq!(&d[d.cursor()..], "  three");
        d.end();
        d.delete_word();
        assert_eq!(d.as_str(), "one two  ");
        d.home();
        d.word_right();
        d.delete_to_end();
        assert_eq!(d.as_str(), "one");
    }

    #[test]
    fn changed_from_outside_the_cursor_is_at_the_end() {
        let mut d = typed("abc");
        d.home();
        d.clear();
        d.push_str("xy");
        assert_eq!(d.cursor(), 2);
        d.set("long text");
        assert_eq!(d.cursor(), 9);
    }
}
