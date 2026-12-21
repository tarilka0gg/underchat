//! Pictures for people and chats without one: a coloured square with the
//! name's initials in the middle, as messengers draw them. Made once per name
//! (a PNG in the data folder) and then drawn like any photo, so the letters
//! are centred to the pixel, which letters in terminal cells cannot be.
use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use std::path::PathBuf;
use std::sync::OnceLock;

const SIZE: u32 = 256;

/// The bold sans font fontconfig gives (read once); None without one.
fn font() -> Option<&'static FontVec> {
    static FONT: OnceLock<Option<FontVec>> = OnceLock::new();
    FONT.get_or_init(|| {
        let out = std::process::Command::new("fc-match").args(["-f", "%{file}", "sans:bold"]).output().ok()?;
        let path = String::from_utf8(out.stdout).ok()?;
        FontVec::try_from_vec(std::fs::read(path.trim()).ok()?).ok()
    })
    .as_ref()
}

/// "Ann Lee" → "AL", "rust devs" → "RD", "Bob" → "B"; "" when nothing fits.
pub fn initials(name: &str) -> String {
    name.split_whitespace().filter_map(|w| w.chars().find(|c| c.is_alphanumeric())).take(2).flat_map(char::to_uppercase).collect()
}

/// The picture for `name` in `colour` (made now if needed): None when there
/// is no font or no letter to draw.
pub fn picture(name: &str, colour: [u8; 3]) -> Option<PathBuf> {
    let font = font()?;
    let mut text = initials(name);
    if text.is_empty() {
        // no letters ("?", "🙂", ""): its first symbol the font has, else "?"
        let first = name.chars().find(|c| !c.is_whitespace() && font.glyph_id(*c).0 != 0).unwrap_or('?');
        text = first.to_string();
    }
    let dir = crate::accounts::data_dir().join("letters");
    let file = dir.join(format!(
        "{}-{:02x}{:02x}{:02x}.png",
        text.chars().map(|c| format!("{:x}", c as u32)).collect::<Vec<_>>().join("_"),
        colour[0],
        colour[1],
        colour[2]
    ));
    if file.exists() {
        return Some(file);
    }
    let img = draw(font, &text, colour);
    std::fs::create_dir_all(&dir).ok()?;
    // written whole, then moved in place: another window may read it
    let tmp = dir.join(format!(".{}.tmp", std::process::id()));
    img.save_with_format(&tmp, image::ImageFormat::Png).ok()?;
    std::fs::rename(&tmp, &file).ok()?;
    Some(file)
}

/// A square, lighter at the top, the text centred on its ink.
fn draw(font: &FontVec, text: &str, [r, g, b]: [u8; 3]) -> image::RgbaImage {
    let mut img = image::RgbaImage::from_fn(SIZE, SIZE, |_, y| {
        let t = y as f32 / SIZE as f32;
        let k = 1.12 - 0.24 * t;
        let c = |v: u8| (f32::from(v) * k).clamp(0.0, 255.0) as u8;
        image::Rgba([c(r), c(g), c(b), 255])
    });
    let px = if text.chars().count() > 1 { 0.40 } else { 0.48 } * SIZE as f32;
    let scaled = font.as_scaled(PxScale::from(px));
    // lay the glyphs out on a line, then centre the box of their ink
    let mut x = 0.0;
    let mut glyphs = Vec::new();
    let mut prev = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(p) = prev {
            x += scaled.kern(p, id);
        }
        glyphs.push(id.with_scale_and_position(px, ab_glyph::point(x, 0.0)));
        x += scaled.h_advance(id);
        prev = Some(id);
    }
    let outlined: Vec<_> = glyphs.into_iter().filter_map(|g| font.outline_glyph(g)).collect();
    let Some(first) = outlined.first() else { return img };
    let mut bounds = first.px_bounds();
    for o in &outlined[1..] {
        let b = o.px_bounds();
        bounds.min.x = bounds.min.x.min(b.min.x);
        bounds.min.y = bounds.min.y.min(b.min.y);
        bounds.max.x = bounds.max.x.max(b.max.x);
        bounds.max.y = bounds.max.y.max(b.max.y);
    }
    let dx = (SIZE as f32 - bounds.width()) / 2.0 - bounds.min.x;
    let dy = (SIZE as f32 - bounds.height()) / 2.0 - bounds.min.y;
    for o in &outlined {
        let b = o.px_bounds();
        o.draw(|gx, gy, cov| {
            let (x, y) = ((b.min.x + dx) as i64 + i64::from(gx), (b.min.y + dy) as i64 + i64::from(gy));
            if (0..i64::from(SIZE)).contains(&x) && (0..i64::from(SIZE)).contains(&y) {
                let p = img.get_pixel_mut(x as u32, y as u32);
                for i in 0..3 {
                    p[i] = (f32::from(p[i]) * (1.0 - cov) + 245.0 * cov) as u8;
                }
            }
        });
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_of_names() {
        assert_eq!(initials("Ann Lee"), "AL");
        assert_eq!(initials("rust devs club"), "RD");
        assert_eq!(initials("Bob"), "B");
        assert_eq!(initials("Яблуко"), "Я");
        assert_eq!(initials("🙂 ?"), "");
    }

    /// The ink sits in the middle: equal margins left/right and top/bottom.
    #[test]
    fn letters_are_centred() {
        let Some(font) = font() else { return };
        for text in ["B", "AL", "Я", "Q", "?", "#"] {
            let img = draw(font, text, [80, 120, 200]);
            let ink = |x: u32, y: u32| img.get_pixel(x, y)[0] > 200;
            let cols: Vec<u32> = (0..SIZE).filter(|&x| (0..SIZE).any(|y| ink(x, y))).collect();
            let rows: Vec<u32> = (0..SIZE).filter(|&y| (0..SIZE).any(|x| ink(x, y))).collect();
            let (l, r) = (cols[0], SIZE - 1 - cols[cols.len() - 1]);
            let (t, b) = (rows[0], SIZE - 1 - rows[rows.len() - 1]);
            assert!(l.abs_diff(r) <= 2 && t.abs_diff(b) <= 2, "{text}: left {l} right {r} top {t} bottom {b}");
        }
    }
}

/// Saves an initials picture to `UC_LETTER_OUT` (to look at with `look`).
#[cfg(test)]
#[test]
#[ignore]
fn make_sample() {
    if let (Some(f), Ok(out)) = (font(), std::env::var("UC_LETTER_OUT")) {
        draw(f, &std::env::var("UC_LETTER_TEXT").unwrap_or_else(|_| initials("Ann Lee")), [176, 150, 50]).save(out).unwrap();
    }
}
