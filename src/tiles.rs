//! Pictures kept in the terminal (taken from ytcli's tiles.rs): each one is
//! sent once under an image id of its own, and after that only placed. A
//! redraw while scrolling then costs a few bytes a picture instead of a
//! picture the terminal decodes and uploads again. Pictures cut by the top
//! or the bottom of the history pane show only their visible rows.

use image::RgbaImage;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use underlay::kitty::{Kitty, Transfer};

/// Image ids from here up (below are the video, the preview and others).
const FIRST_ID: u32 = 1000;
/// Pictures kept in the terminal; the least recently shown go first.
const KEEP_IMAGES: usize = 1500;
/// Uploads kept until the terminal has surely read them (shared memory
/// is unlinked when its sender is dropped): at least this many, and every
/// one younger than KEEP_UPLOAD_SECS however many a screen sends (a page of
/// emoji is more than 64 pictures at once: the first ones were gone before
/// the terminal read them, and stayed missing).
const KEEP_UPLOADS: usize = 64;
const KEEP_UPLOAD_SECS: u64 = 10;

pub struct Tiles {
    transfer: Transfer,
    /// Picture key (video, style, size) → image id, and back.
    ids: HashMap<String, u32>,
    keys: HashMap<u32, String>,
    /// Image ids, least recently placed first.
    lru: VecDeque<u32>,
    next: u32,
    uploads: VecDeque<(std::time::Instant, Kitty)>,
    /// How many copies of each image are on screen now, and in the draw in
    /// progress (the same profile picture shows beside many messages). Copy
    /// 1 has placement id = the image id, copy n > 1 placement id n.
    shown: HashMap<u32, u32>,
    placing: HashMap<u32, u32>,
    /// Which frame each animation's image holds: a new frame is sent under
    /// the same id, replacing the old one (one image per playing animation,
    /// not one per frame).
    versions: HashMap<u32, u32>,
    /// One sender per animation, used for every frame: a new one per frame
    /// would make the same shared memory name again (and fail) while the
    /// last frame's is still there.
    slots: HashMap<u32, Kitty>,
    /// Each picture's height in pixels, for cutting its rows without it.
    heights: HashMap<u32, u32>,
}

/// The placement id of copy `n` (1-based) of image `id`.
fn placement_id(id: u32, n: u32) -> u32 {
    if n <= 1 { id } else { n }
}

impl Tiles {
    pub fn new(transfer: Transfer) -> Tiles {
        Tiles {
            transfer,
            ids: HashMap::new(),
            keys: HashMap::new(),
            lru: VecDeque::new(),
            next: FIRST_ID,
            uploads: VecDeque::new(),
            shown: HashMap::new(),
            placing: HashMap::new(),
            versions: HashMap::new(),
            slots: HashMap::new(),
            heights: HashMap::new(),
        }
    }

    /// Start a grid draw.
    pub fn begin(&mut self) {
        self.placing.clear();
    }

    /// Whether the terminal holds picture `key` at `version` (then `place`
    /// needs no pixels).
    pub fn has(&self, key: &str, version: u32) -> bool {
        self.ids.get(key).is_some_and(|id| self.versions.get(id).copied().unwrap_or(0) == version)
    }

    /// Show the picture `key` (`layer`, needed when it is not in the
    /// terminal yet), `cols` x `rows` cells big, under the text: its rows
    /// `skip..skip+shown` at the 0-based cell (`col`, `row`). `version` is
    /// the frame of an animation (0 for a still): another one replaces the
    /// picture. False when it needs `layer` and has none.
    #[allow(clippy::too_many_arguments)]
    pub fn place(
        &mut self,
        out: &mut Vec<u8>,
        key: &str,
        version: u32,
        layer: Option<&RgbaImage>,
        col: u16,
        row: u16,
        cols: u16,
        rows: u16,
        skip: u16,
        shown: u16,
    ) -> bool {
        let skip = skip.min(rows);
        let shown = shown.min(rows - skip);
        if shown == 0 {
            return true;
        }
        if !self.has(key, version) && layer.is_none() {
            return false;
        }
        let height = match layer {
            Some(l) => l.height(),
            None => self.ids.get(key).and_then(|id| self.heights.get(id)).copied().unwrap_or(1),
        };
        let per_row = |n: u16| u32::from(n) * height / u32::from(rows.max(1));
        let crop = if skip > 0 || shown < rows { format!(",y={},h={}", per_row(skip), per_row(shown)) } else { String::new() };
        let placement = |out: &mut Vec<u8>, id: u32, p: u32| {
            let _ = write!(out, "\x1b7\x1b[{};{}H\x1b_Ga=p,i={id},p={p},c={cols},r={shown}{crop},q=2,C=1,z=-1\x1b\\\x1b8", row + 1, col + 1);
        };
        let stale = self.ids.get(key).filter(|id| self.versions.get(id).copied().unwrap_or(0) != version).copied();
        if let Some(id) = stale {
            // a new frame: sent again under the same id, which the terminal
            // takes as a replacement (its old placements go with the old one)
            let Some(layer) = layer else { return false };
            let transfer = self.transfer;
            let k = self.slots.entry(id).or_insert_with(|| Kitty::new(transfer, id));
            if k.place(out, layer, col, row, cols, rows, true).is_err() {
                return false;
            }
            self.heights.insert(id, layer.height());
            if !crop.is_empty() {
                placement(out, id, id);
            }
            self.versions.insert(id, version);
            self.placing.insert(id, 1);
            if let Some(i) = self.lru.iter().position(|&x| x == id) {
                self.lru.remove(i);
            }
            self.lru.push_back(id);
            return true;
        }
        let id = match self.ids.get(key) {
            Some(&id) => {
                // the terminal has it: a placement (it moves the old one of
                // the same number); a second copy in this draw gets its own
                let n = self.placing.get(&id).copied().unwrap_or(0) + 1;
                placement(out, id, placement_id(id, n));
                self.placing.insert(id, n);
                id
            }
            None => {
                let Some(layer) = layer else { return false };
                let id = self.next;
                self.next += 1;
                let mut k = Kitty::new(self.transfer, id);
                if k.place(out, layer, col, row, cols, rows, true).is_err() {
                    return false;
                }
                self.heights.insert(id, layer.height());
                if !crop.is_empty() {
                    placement(out, id, id);
                }
                self.placing.insert(id, 1);
                if version != 0 {
                    // an animation's first frame: its sender sends the rest
                    self.slots.insert(id, k);
                } else {
                    self.uploads.push_back((std::time::Instant::now(), k));
                    while self.uploads.len() > KEEP_UPLOADS && self.uploads.front().is_some_and(|(at, _)| at.elapsed().as_secs() >= KEEP_UPLOAD_SECS) {
                        self.uploads.pop_front();
                    }
                }
                self.ids.insert(key.to_string(), id);
                self.keys.insert(id, key.to_string());
                if version != 0 {
                    self.versions.insert(id, version);
                }
                id
            }
        };
        if let Some(i) = self.lru.iter().position(|&x| x == id) {
            self.lru.remove(i);
        }
        self.lru.push_back(id);
        true
    }

    /// End a grid draw: take away what it did not place, and forget the
    /// oldest pictures past the limit.
    pub fn end(&mut self, out: &mut Vec<u8>) {
        for (&id, &had) in &self.shown {
            match self.placing.get(&id) {
                None => hide(out, id),
                // fewer copies than before: take away the extra ones
                Some(&now) => {
                    for n in now + 1..=had {
                        let _ = write!(out, "\x1b_Ga=d,d=i,i={id},p={},q=2\x1b\\", placement_id(id, n));
                    }
                }
            }
        }
        self.shown = std::mem::take(&mut self.placing);
        while self.ids.len() > KEEP_IMAGES {
            let Some(i) = self.lru.iter().position(|id| !self.shown.contains_key(id)) else { break };
            let id = self.lru.remove(i).expect("found above");
            let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            if let Some(key) = self.keys.remove(&id) {
                self.ids.remove(&key);
            }
            self.versions.remove(&id);
            self.slots.remove(&id);
            self.heights.remove(&id);
        }
    }

    /// Take every grid picture off the screen (they stay in the terminal).
    #[allow(dead_code)] // tests; kept for a full-screen view (calls) later
    pub fn clear(&mut self, out: &mut Vec<u8>) {
        for &id in self.shown.keys() {
            hide(out, id);
        }
        self.shown.clear();
    }
}

impl Tiles {
    /// Delete every grid picture from the terminal and forget them: before
    /// a screen clear (`ESC[2J` deletes images in some terminals), so
    /// they are sent again next time instead of placed as missing.
    #[allow(dead_code)] // tests; kept for a full-screen view (calls) later
    pub fn forget(&mut self, out: &mut Vec<u8>) {
        for &id in self.keys.keys() {
            let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
        }
        self.ids.clear();
        self.keys.clear();
        self.versions.clear();
        self.slots.clear();
        self.heights.clear();
        self.lru.clear();
        self.shown.clear();
        self.placing.clear();
    }
}

/// Delete the placements of image `id`, keeping its data.
fn hide(out: &mut Vec<u8>, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(out: &[u8], what: &str) -> usize {
        String::from_utf8_lossy(out).matches(what).count()
    }

    #[test]
    fn a_picture_in_the_terminal_is_placed_without_its_pixels() {
        let mut t = Tiles::new(Transfer::Zlib);
        let img = RgbaImage::new(4, 8);
        let mut out = Vec::new();
        assert!(!t.place(&mut out, "p", 0, None, 0, 0, 2, 2, 0, 2), "not sent yet: needs its pixels");
        assert!(t.place(&mut out, "p", 0, Some(&img), 0, 0, 2, 2, 0, 2));
        out.clear();
        // its pixels let go: placed, cut by the stored height
        assert!(t.place(&mut out, "p", 0, None, 0, 3, 2, 2, 1, 1));
        assert_eq!(count(&out, "a=T"), 0);
        assert!(String::from_utf8_lossy(&out).contains("y=4,h=4"));
    }

    #[test]
    fn a_picture_is_sent_once_then_only_placed() {
        let mut t = Tiles::new(Transfer::Direct);
        let img = RgbaImage::new(4, 2);
        let mut out = Vec::new();
        t.begin();
        t.place(&mut out, "a", 0, Some(&img), 0, 0, 2, 1, 0, 1);
        t.place(&mut out, "b", 0, Some(&img), 3, 0, 2, 1, 0, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=T"), 2);
        out.clear();
        // scrolled: a moved, b gone, c new
        t.begin();
        t.place(&mut out, "a", 0, Some(&img), 0, 5, 2, 1, 0, 1);
        t.place(&mut out, "c", 0, Some(&img), 3, 5, 2, 1, 0, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=T"), 1, "only c is sent");
        assert_eq!(count(&out, "a=p,i=1000"), 1, "a is placed again");
        assert_eq!(count(&out, "a=d,d=i,i=1001"), 1, "b is taken off the screen");
        out.clear();
        t.clear(&mut out);
        assert_eq!(count(&out, "a=d,d=i,"), 2);
        // after a screen clear everything is sent again
        out.clear();
        t.forget(&mut out);
        assert_eq!(count(&out, "a=d,d=I,"), 3);
        t.begin();
        t.place(&mut out, "a", 0, Some(&img), 0, 0, 2, 1, 0, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=T"), 1);
    }

    #[test]
    fn one_picture_in_several_places_stays_in_each() {
        let mut t = Tiles::new(Transfer::Direct);
        let img = RgbaImage::new(4, 2);
        let mut out = Vec::new();
        t.begin();
        for row in [0, 5, 10] {
            t.place(&mut out, "face", 0, Some(&img), 0, row, 2, 1, 0, 1);
        }
        t.end(&mut out);
        let s = String::from_utf8_lossy(&out).to_string();
        assert_eq!(count(&out, "a=T"), 1, "sent once");
        assert!(s.contains("a=p,i=1000,p=2,") && s.contains("a=p,i=1000,p=3,"), "copies 2 and 3 have their own placements: {s}");
        out.clear();
        // scrolled: two copies left, the third goes, the first two stay
        t.begin();
        t.place(&mut out, "face", 0, Some(&img), 0, 2, 2, 1, 0, 1);
        t.place(&mut out, "face", 0, Some(&img), 0, 7, 2, 1, 0, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=d,d=i,i=1000,p=3"), 1);
        assert_eq!(count(&out, "a=d,d=i,i=1000,q"), 0, "the others are not hidden");
    }

    #[test]
    fn old_pictures_leave_the_terminal_past_the_limit() {
        let mut t = Tiles::new(Transfer::Direct);
        let img = RgbaImage::new(1, 1);
        let mut out = Vec::new();
        for n in 0..KEEP_IMAGES + 5 {
            t.begin();
            t.place(&mut out, &n.to_string(), 0, Some(&img), 0, 0, 1, 1, 0, 1);
            t.end(&mut out);
        }
        assert_eq!(t.ids.len(), KEEP_IMAGES);
        assert_eq!(count(&out, "a=d,d=I,"), 5);
        assert!(!t.ids.contains_key("0") && t.ids.contains_key(&(KEEP_IMAGES + 4).to_string()));
    }

    #[test]
    fn an_animation_is_one_image_replaced_per_frame() {
        // shared memory: every frame must get a name of its own
        let mut t = Tiles::new(Transfer::Shared);
        let img = RgbaImage::new(4, 4);
        let mut uploads = 0;
        for frame in [1, 1, 2, 3, 3, 1] {
            let mut out = Vec::new();
            t.begin();
            t.place(&mut out, "gif", frame, Some(&img), 0, 0, 2, 1, 0, 1);
            t.end(&mut out);
            uploads += count(&out, "a=T");
            // never a second image, never a delete of the one shown
            assert_eq!(count(&out, "i=1001"), 0);
            assert_eq!(count(&out, "a=d"), 0);
        }
        // 1, 2, 3, 1: a new frame is sent, the same one only placed
        assert_eq!(uploads, 4);
    }
}
