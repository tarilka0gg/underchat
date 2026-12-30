//! Pictures in messages: decoded and drawn on a worker thread, kept in
//! memory up to a budget. A picture's key names its file and the cell box it
//! is drawn for, so a window resize draws it again at the new size.

use image::RgbaImage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use underlay::{Frame, Options, Style};

/// Drawn pictures kept in memory (bytes of their layers).
const BUDGET: usize = 64 << 20;
/// Animations play at their own rate up to this many frames a second, and
/// this much of one is played (it loops). Their frames are kept as YUV
/// 4:2:0 (1.5 bytes a pixel, 2.5 with alpha) and drawn when shown: drawn
/// ahead, a GIF at scale 5 took ~100 MB and a few of them pushed each other
/// out of the budget, so they stopped and started.
const ANIM_MAX_FPS: f64 = 30.0;
/// A moving picture plays whole (GIFs, video stickers), up to two minutes:
/// when that wouldn't fit ANIM_BYTES of frames at its size, it plays at
/// fewer frames a second (down to ANIM_MIN_FPS) rather than being cut.
const ANIM_SECONDS: f64 = 120.0;
const ANIM_BYTES: usize = 48 << 20;
const ANIM_MIN_FPS: f64 = 6.0;

/// How long a moving picture lasts (ffprobe), seconds.
fn duration(path: &std::path::Path) -> Option<f64> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok().filter(|d| *d > 0.0)
}

pub struct Job {
    pub key: String,
    pub path: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub cell: (u16, u16),
    pub style: Style,
    /// Mini styles: this many times finer than the terminal grid.
    pub scale: f32,
    /// Fill the dark gaps between letter rows with the picture, dimmed to
    /// this (0: black gaps, as underlay draws them).
    pub fill: f32,
    /// `path` is a moving picture (format "webm", "mp4") of this size in
    /// pixels: its frames are decoded with ffmpeg.
    pub anim: Option<(String, (u32, u32))>,
    /// A round video: only the circle inside the box is drawn.
    pub round: bool,
}

/// How a picture is drawn: what an animation keeps to draw its frames.
#[derive(Clone, Debug)]
pub struct Look {
    pub cols: u16,
    pub rows: u16,
    pub cell: (u16, u16),
    pub style: Style,
    pub scale: f32,
    pub fill: f32,
    pub round: bool,
}

impl Job {
    fn look(&self) -> Look {
        Look { cols: self.cols, rows: self.rows, cell: self.cell, style: self.style, scale: self.scale, fill: self.fill, round: self.round }
    }
}

/// Picture jobs waiting, each with the draw that asked for it.
type JobQueue = std::sync::Arc<(std::sync::Mutex<Vec<(u64, Job)>>, std::sync::Condvar)>;

pub struct Pics {
    /// Waiting jobs with the draw that asked for them: workers take the
    /// latest draw's first (what is on the screen now before what was
    /// scrolled past), and in one draw in order (top to bottom).
    jobs: JobQueue,
    /// The draw in progress.
    draw: u64,
    /// Moving pictures shown in the last draw and in this one: the others'
    /// drawn frame is let go (made again from their frames when back).
    shown_before: HashSet<String>,
    /// the draw each picture was last shown in (on screen now: kept)
    seen: HashMap<String, u64>,
    /// pictures drawn so far (the memory report: a picture drawn again and
    /// again shows here)
    decoded: u64,
    shown_now: HashSet<String>,
    done: Receiver<(String, Option<Pic>)>,
    ready: HashMap<String, Pic>,
    order: VecDeque<String>,
    bytes: usize,
    pending: HashSet<String>,
    failed: HashSet<String>,
}

/// A drawn picture. `frame`: a still's, or the animation frame drawn last.
/// `fine`: mini letters on a grid finer than the terminal's, a layer only
/// (covering the job's cells); its text cells are not used.
pub struct Pic {
    pub frame: Frame,
    pub delay_ms: u64,
    pub fine: bool,
    /// An animation's frames as YUV 4:2:0 (with an alpha plane when
    /// `alpha`), `clip_size` pixels; empty for a still.
    clips: Clips,
    clip_size: (u32, u32),
    alpha: bool,
    /// Which clip `frame` is.
    at: usize,
    look: Look,
    /// Its layer went to the terminal and was let go (stills only).
    pub layer_dropped: bool,
}

impl Pic {
    pub fn moving(&self) -> bool {
        self.clips.len() > 1
    }

    fn bytes(&self) -> usize {
        let f = &self.frame;
        f.layer.as_ref().map_or(0, |l| l.as_raw().len()) + f.cells.len() * 16 + self.clips.bytes()
    }

    /// Draw clip `i` into `frame`.
    fn draw_clip(&mut self, i: usize) {
        let mut img = yuv_to_rgba(self.clips.get(i), self.clip_size, self.alpha, false);
        if self.look.round {
            round_mask(&mut img);
        }
        self.frame = render(&img, &self.look).0;
        self.at = i;
    }
}

/// By what is in the file: not every helper's files have a name that says.
fn open_picture(path: &std::path::Path) -> Option<RgbaImage> {
    Some(image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?.to_rgba8())
}

fn decode(job: &Job) -> Option<Pic> {
    let look = job.look();
    if let Some((format, size)) = &job.anim {
        let (clips, clip_size, alpha, fps) = anim_frames(&job.path, format, *size, job)?;
        let clips = Clips::new(clips)?;
        let mut first = yuv_to_rgba(clips.get(0), clip_size, alpha, false);
        if look.round {
            round_mask(&mut first);
        }
        let (frame, fine) = render(&first, &look);
        return Some(Pic { frame, delay_ms: (1000.0 / fps).round() as u64, fine, clips, clip_size, alpha, at: 0, look, layer_dropped: false });
    }
    let mut img = open_picture(std::path::Path::new(&job.path))?;
    if job.round {
        round_mask(&mut img);
    }
    let (frame, fine) = render(&img, &look);
    Some(Pic { frame, delay_ms: 0, fine, clips: Clips::default(), clip_size: (0, 0), alpha: false, at: 0, look, layer_dropped: false })
}

/// The size a moving picture's frames are made at: exactly as many pixels
/// as the style samples in its box (the video player's layout), so drawing
/// a frame resizes nothing and converts few pixels.
fn anim_size(job: &Job, (w, h): (u32, u32)) -> (u32, u32) {
    let (fw, fh) = if job.style == Style::Image {
        // the plain picture is drawn at the terminal's own pixels: fit those
        let (aw, ah) = (f32::from(job.cols) * f32::from(job.cell.0.max(1)), f32::from(job.rows) * f32::from(job.cell.1.max(1)));
        let k = (aw / w.max(1) as f32).min(ah / h.max(1) as f32);
        ((w.max(1) as f32 * k).round() as u32, (h.max(1) as f32 * k).round() as u32)
    } else {
        let layout = video_layout((w.max(1), h.max(1)), job.style, job.cols, job.rows, job.cell, job.scale);
        (layout.fit.2 as u32, layout.fit.3 as u32)
    };
    // never larger than the picture itself (small stickers stay crisp)
    let (fw, fh) = if fw > w.max(2) || fh > h.max(2) { (w.max(2), h.max(2)) } else { (fw, fh) };
    (fw.max(2) & !1, fh.max(2) & !1)
}

/// A moving picture's frames, one after another in one buffer: one
/// allocation, given back to the system whole when the picture is forgotten
/// (a buffer a frame left the heap full of holes).
#[derive(Default)]
struct Clips {
    data: Vec<u8>,
    each: usize,
}

impl Clips {
    /// None when there are no frames or they differ in size.
    fn new(frames: Vec<Vec<u8>>) -> Option<Clips> {
        let each = frames.first()?.len();
        if each == 0 || frames.iter().any(|f| f.len() != each) {
            return None;
        }
        let mut data = Vec::with_capacity(each * frames.len());
        for f in frames {
            data.extend_from_slice(&f);
        }
        Some(Clips { data, each })
    }

    fn len(&self) -> usize {
        self.data.len().checked_div(self.each).unwrap_or(0)
    }

    fn get(&self, i: usize) -> &[u8] {
        &self.data[i * self.each..(i + 1) * self.each]
    }

    fn bytes(&self) -> usize {
        self.data.len()
    }
}

/// Bytes of one YUV 4:2:0 picture (and its alpha plane).
pub fn yuv_len((w, h): (u32, u32), alpha: bool) -> usize {
    let (w, h) = (w as usize, h as usize);
    w * h * if alpha { 2 } else { 1 } + 2 * w.div_ceil(2) * h.div_ceil(2)
}

/// YUV 4:2:0 (TV range; BT.709 when `bt709`, else BT.601), planes Y, U,
/// V and then alpha when `alpha`, as RGBA.
pub fn yuv_to_rgba(data: &[u8], (w, h): (u32, u32), alpha: bool, bt709: bool) -> RgbaImage {
    let (wu, hu) = (w as usize, h as usize);
    let (cw, ch) = (wu.div_ceil(2), hu.div_ceil(2));
    let mut out = RgbaImage::new(w, h);
    if data.len() < yuv_len((w, h), alpha) {
        // short (odd sizes given as w*h*3/2, a cut file): the slow way,
        // what is missing black and grey
        return yuv_to_rgba_short(data, (w, h), alpha, bt709);
    }
    let (y, rest) = data.split_at(wu * hu);
    let (u, rest) = rest.split_at(cw * ch);
    let (v, a) = rest.split_at(cw * ch);
    // fixed point, 16 fraction bits: TV range (Y 16..235, C 16..240) to
    // full range folded into the factors
    let k = |f: f64| (f * 65536.0).round() as i32;
    let ys = k(255.0 / 219.0);
    let c = 255.0 / 224.0;
    let (rv, gu, gv, bu) = if bt709 { (1.5748, 0.187_324, 0.468_124, 1.8556) } else { (1.402, 0.344_136, 0.714_136, 1.772) };
    let (rv, gu, gv, bu) = (k(rv * c), k(gu * c), k(gv * c), k(bu * c));
    let clamp = |x: i32| ((x + 32768) >> 16).clamp(0, 255) as u8;
    let px = out.as_mut();
    for row in 0..hu {
        let yr = &y[row * wu..][..wu];
        let (ur, vr) = (&u[(row / 2) * cw..][..cw], &v[(row / 2) * cw..][..cw]);
        let ar = alpha.then(|| &a[row * wu..][..wu]);
        let o = &mut px[row * wu * 4..][..wu * 4];
        // two pixels share one chroma sample: its part once per pair
        for ((dst, ys2), (&cb, &cr)) in o.chunks_mut(8).zip(yr.chunks(2)).zip(ur.iter().zip(vr)) {
            let (cb, cr) = (i32::from(cb) - 128, i32::from(cr) - 128);
            let (r, g, b) = (rv * cr, -gu * cb - gv * cr, bu * cb);
            for (d, &yy) in dst.chunks_exact_mut(4).zip(ys2) {
                let l = (i32::from(yy) - 16) * ys;
                d[0] = clamp(l + r);
                d[1] = clamp(l + g);
                d[2] = clamp(l + b);
                d[3] = 255;
            }
        }
        if let Some(ar) = ar {
            for (d, &a) in o.chunks_exact_mut(4).zip(ar) {
                d[3] = a;
            }
        }
    }
    out
}

fn yuv_to_rgba_short(data: &[u8], (w, h): (u32, u32), alpha: bool, bt709: bool) -> RgbaImage {
    let (wu, hu) = (w as usize, h as usize);
    let (cw, ch) = (wu.div_ceil(2), hu.div_ceil(2));
    let (y, rest) = data.split_at((wu * hu).min(data.len()));
    let (u, rest) = rest.split_at((cw * ch).min(rest.len()));
    let (v, a) = rest.split_at((cw * ch).min(rest.len()));
    let (rv, gu, gv, bu) = if bt709 { (1.5748, 0.187_324, 0.468_124, 1.8556) } else { (1.402, 0.344_136, 0.714_136, 1.772) };
    let mut out = RgbaImage::new(w, h);
    let px = out.as_mut();
    for row in 0..hu {
        for col in 0..wu {
            let i = row * wu + col;
            let c = (row / 2) * cw + col / 2;
            let yy = (f32::from(*y.get(i).unwrap_or(&16)) - 16.0) * (255.0 / 219.0);
            let cb = (f32::from(*u.get(c).unwrap_or(&128)) - 128.0) * (255.0 / 224.0);
            let cr = (f32::from(*v.get(c).unwrap_or(&128)) - 128.0) * (255.0 / 224.0);
            let o = i * 4;
            px[o] = (yy + rv * cr).round().clamp(0.0, 255.0) as u8;
            px[o + 1] = (yy - gu * cb - gv * cr).round().clamp(0.0, 255.0) as u8;
            px[o + 2] = (yy + bu * cb).round().clamp(0.0, 255.0) as u8;
            px[o + 3] = if alpha { *a.get(i).unwrap_or(&255) } else { 255 };
        }
    }
    out
}

/// Only the circle inside the picture is left (round video messages), with
/// a soft edge one pixel wide.
pub fn round_mask(img: &mut RgbaImage) {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let (cx, cy, r) = (w / 2.0, h / 2.0, w.min(h) / 2.0);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
        let keep = (r - d + 0.5).clamp(0.0, 1.0);
        p[3] = (f32::from(p[3]) * keep).round() as u8;
    }
}

/// The frames of a moving picture, scaled to fit the job's box, from ffmpeg.
/// The frame rate of a video file, from ffprobe.
fn frame_rate(path: &std::path::Path) -> Option<f64> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=avg_frame_rate,r_frame_rate", "-of", "csv=p=0"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split([',', '\n'])
        .filter_map(|r| {
            let (n, d) = r.trim().split_once('/')?;
            let (n, d) = (n.parse::<f64>().ok()?, d.parse::<f64>().ok()?);
            (n > 0.0 && d > 0.0).then_some(n / d)
        })
        .next()
}

/// The frames of a moving picture as YUV 4:2:0 (BT.601, TV range; with
/// alpha for webm stickers), scaled to fit the job's box, from ffmpeg.
type Decoded = (Vec<Vec<u8>>, (u32, u32), bool, f64);
fn anim_frames(path: &std::path::Path, format: &str, (w, h): (u32, u32), job: &Job) -> Option<Decoded> {
    if format == "tgs" {
        return tgs_frames(path, (w, h), job);
    }
    let mut fps = frame_rate(path).unwrap_or(25.0).clamp(1.0, ANIM_MAX_FPS);
    let (ow, oh) = anim_size(job, (w, h));
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin"]);
    // VP9 with an alpha channel (video stickers) needs libvpx to keep it
    if format == "webm" {
        cmd.args(["-c:v", "libvpx-vp9"]);
    }
    cmd.arg("-i").arg(path);
    let alpha = format == "webm";
    let pix = if alpha { "yuva420p" } else { "yuv420p" };
    let size = yuv_len((ow, oh), alpha);
    // the whole of it: fewer frames a second when all of them wouldn't fit
    let length = duration(path).unwrap_or(ANIM_SECONDS).min(ANIM_SECONDS);
    let frames_fit = ANIM_BYTES as f64 / size.max(1) as f64;
    if length * fps > frames_fit {
        fps = (frames_fit / length).max(ANIM_MIN_FPS);
    }
    let secs = (frames_fit / fps).min(length + 0.5).max(1.0);
    // the ffmpeg filter takes the new rate
    let filter = format!("fps={fps:.3},scale={ow}:{oh}:flags=lanczos:out_color_matrix=bt601:out_range=tv");
    cmd.args(["-t", &format!("{secs:.2}"), "-vf", &filter, "-pix_fmt", pix, "-f", "rawvideo", "pipe:1"]);
    let out = cmd.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
    let frames: Vec<Vec<u8>> = out.stdout.chunks_exact(size).map(<[u8]>::to_vec).collect();
    (!frames.is_empty()).then_some((frames, (ow, oh), alpha, fps))
}

/// An animated Telegram sticker (Lottie): uc-tgs (next to chat) draws its
/// frames with rlottie, ffmpeg makes them the frames everything else plays.
fn tgs_frames(path: &std::path::Path, (w, h): (u32, u32), job: &Job) -> Option<Decoded> {
    use std::process::{Command, Stdio};
    let tool = std::env::current_exe().ok()?.with_file_name("uc-tgs");
    let info = Command::new(&tool).arg(path).arg("--info").stderr(Stdio::null()).output().ok()?;
    let info = String::from_utf8_lossy(&info.stdout).to_string();
    let mut it = info.split_whitespace();
    let (frames, src_fps): (f64, f64) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    let length = (frames / src_fps.max(1.0)).min(ANIM_SECONDS);
    let (ow, oh) = anim_size(job, (w, h));
    let size = yuv_len((ow, oh), true);
    let frames_fit = ANIM_BYTES as f64 / size.max(1) as f64;
    let mut fps = src_fps.clamp(1.0, ANIM_MAX_FPS);
    if length * fps > frames_fit {
        fps = (frames_fit / length).max(ANIM_MIN_FPS);
    }
    let mut draw = Command::new(&tool)
        .arg(path)
        .args([ow.to_string(), oh.to_string(), format!("{fps:.3}")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let frames_in = draw.stdout.take()?;
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{ow}x{oh}"), "-r", &format!("{fps:.3}"), "-i", "-"])
        .args(["-vf", "out_color_matrix=bt601:out_range=tv,format=yuva420p", "-pix_fmt", "yuva420p", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::from(frames_in))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let _ = draw.wait();
    let frames: Vec<Vec<u8>> = out.stdout.chunks_exact(size).map(<[u8]>::to_vec).collect();
    (!frames.is_empty()).then_some((frames, (ow, oh), true, fps))
}

/// One picture drawn as `job` says: the frame, and whether it is fine.
pub fn render(img: &RgbaImage, job: &Look) -> (Frame, bool) {
    let mini = matches!(job.style, Style::OverMini | Style::EdgeMini | Style::Mini);
    if mini && job.scale > 1.01 {
        let (fc, fr, fcell) = fine_grid(job.cols, job.rows, job.cell, job.scale);
        let mut opts = Options::new(fc, fr, fcell);
        opts.max_layer_pixels = 4_000_000;
        let mut frame = underlay::render(img, Style::Mini, &opts);
        fill_gaps(&mut frame, img, &opts, job.fill);
        return (frame, true);
    }
    let mut opts = Options::new(job.cols, job.rows, job.cell);
    opts.max_layer_pixels = 2_000_000;
    let mut frame = underlay::render(img, job.style, &opts);
    if mini {
        fill_gaps(&mut frame, img, &opts, job.fill);
    }
    (frame, false)
}

/// Mini letters leave empty pixel rows between them, black on a dark
/// terminal: put the picture itself, dimmed, under the letters instead.
/// underlay's image style places it exactly where the letters are.
fn fill_gaps(frame: &mut Frame, img: &RgbaImage, opts: &Options, dim: f32) {
    if dim <= 0.0 {
        return;
    }
    let Some(layer) = frame.layer.as_mut() else { return };
    let back = underlay::render(img, Style::Image, opts);
    let Some(under) = back.layer.as_ref().filter(|u| u.dimensions() == layer.dimensions()) else { return };
    for (top, bottom) in layer.pixels_mut().zip(under.pixels()) {
        // `top` over the dimmed `bottom` (straight alpha)
        let ta = f32::from(top[3]) / 255.0;
        let ba = f32::from(bottom[3]) / 255.0;
        let a = ta + ba * (1.0 - ta);
        if a <= 0.0 {
            continue;
        }
        for i in 0..3 {
            let t = f32::from(top[i]) * ta;
            let b = f32::from(bottom[i]) * dim * ba * (1.0 - ta);
            top[i] = ((t + b) / a).round().min(255.0) as u8;
        }
        top[3] = (a * 255.0).round() as u8;
    }
}

/// The grid of small cells for `scale` times finer letters over `cols` x
/// `rows` cells (from yt): whole-pixel small cells, as many as fit, so the
/// layer is shown pixel for pixel.
fn fine_grid(cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> (u16, u16, (u16, u16)) {
    let fine_cell = (((f32::from(cell.0) / scale).round() as u16).max(2), ((f32::from(cell.1) / scale).round() as u16).max(4));
    let fit = |n: u16, cell: u16, fine: u16| {
        let room = (u32::from(n) * u32::from(cell.max(1)) + u32::from(fine) / 2) / u32::from(fine);
        room.clamp(1, u32::from(u16::MAX)) as u16
    };
    (fit(cols, cell.0, fine_cell.0), fit(rows, cell.1, fine_cell.1), fine_cell)
}

/// Where a playing video goes (from yt's video_layout): the grid it is
/// drawn on and the picture's place in its samples, which is the size the
/// decoder is asked for, so a frame goes in as it is.
pub struct VideoLayout {
    pub style: Style,
    pub opts: Options,
    /// On a grid finer than the terminal's: a layer only, no text.
    pub fine: bool,
    /// Left, top, width, height, in samples.
    pub fit: (usize, usize, usize, usize),
}

pub fn video_layout(video: (u32, u32), style: Style, cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> VideoLayout {
    let mini = matches!(style, Style::OverMini | Style::EdgeMini | Style::Mini);
    let (style, gcols, grows, gcell, max, fine) = if scale > 1.01 && mini {
        let (fine_cols, fine_rows, fine_cell) = fine_grid(cols, rows, cell, scale);
        (Style::Mini, fine_cols, fine_rows, fine_cell, 4_000_000, true)
    } else {
        (style, cols, rows, cell, 2_000_000, false)
    };
    let mut opts = Options::new(gcols, grows, gcell);
    opts.max_layer_pixels = max;
    let (sw, sh) = (usize::from(gcols) * 2, usize::from(grows) * 4);
    let area = (f32::from(cols) * f32::from(cell.0.max(1)), f32::from(rows) * f32::from(cell.1.max(1)));
    let (vw, vh) = (video.0.max(1) as f32, video.1.max(1) as f32);
    let k = (area.0 / vw).min(area.1 / vh);
    let fw = ((vw * k * sw as f32 / area.0).round() as usize).clamp(1, sw);
    let fh = ((vh * k * sh as f32 / area.1).round() as usize).clamp(1, sh);
    // an even height on an even row: underlay's one-pass video path needs it
    let fh = if fh > 2 { fh & !1 } else { fh };
    VideoLayout { style, opts, fine, fit: ((sw - fw) / 2, ((sh - fh) / 2) & !1, fw, fh) }
}

/// A playing video's frame (I420, BT.709 TV range) drawn as `layout` says:
/// the layer, and the text cells when not fine. Mini on a fine grid goes
/// in one pass straight from the planes (as in yt); the rest through RGBA.
pub fn render_video(planes: &[u8], size: (u32, u32), layout: &VideoLayout, look: &Look) -> Frame {
    if layout.fine
        && layout.style == Style::Mini
        && let Some((w, h)) = underlay::layer_size_for(layout.style, &layout.opts)
    {
        let mut layer = RgbaImage::new(w, h);
        let (ox, oy, _, _) = layout.fit;
        if underlay::render_yuv420_layer(planes, size, (ox, oy), layout.style, &layout.opts, layer.as_mut()) {
            return Frame { cols: layout.opts.cols, rows: layout.opts.rows, cells: Vec::new(), layer: Some(layer), layer_rows: layout.opts.rows };
        }
    }
    let mut img = yuv_to_rgba(planes, size, false, true);
    if look.round {
        round_mask(&mut img);
    }
    render(&img, look).0
}

/// A circle over the picture's place in a layer (`fit` in samples of
/// `opts`' grid): the alpha each layer pixel keeps, made once per size.
pub fn circle_mask(layer: (u32, u32), layout: &VideoLayout) -> Vec<u8> {
    let (cw, ch) = (f32::from(layout.opts.cell.0) / 2.0, f32::from(layout.opts.cell.1) / 4.0);
    let (ox, oy, fw, fh) = layout.fit;
    let (x0, y0, w, h) = (ox as f32 * cw, oy as f32 * ch, fw as f32 * cw, fh as f32 * ch);
    let (cx, cy, r) = (x0 + w / 2.0, y0 + h / 2.0, w.min(h) / 2.0);
    let mut m = Vec::with_capacity((layer.0 * layer.1) as usize);
    for y in 0..layer.1 {
        for x in 0..layer.0 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            m.push(((r - d + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    m
}

/// Cut a layer to a mask from `circle_mask`.
pub fn apply_mask(layer: &mut RgbaImage, mask: &[u8]) {
    for (p, &m) in layer.pixels_mut().zip(mask) {
        p[3] = ((u16::from(p[3]) * u16::from(m) + 127) / 255) as u8;
    }
}

impl Pics {
    pub fn new() -> Pics {
        let (tx, done) = channel();
        let jobs: JobQueue = Default::default();
        // several workers: a chat full of stickers is ready at once, and a
        // big photo doesn't hold back the rest
        let n = std::thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(2)).clamp(2, 8);
        for _ in 0..n {
            let (jobs, tx) = (jobs.clone(), tx.clone());
            std::thread::spawn(move || {
                loop {
                    let job = {
                        let (queue, ready) = &*jobs;
                        let Ok(mut q) = queue.lock() else { return };
                        loop {
                            // the latest draw's first job
                            if let Some(newest) = q.iter().map(|j| j.0).max() {
                                let i = q.iter().position(|j| j.0 == newest).expect("there is one");
                                break q.remove(i).1;
                            }
                            q = match ready.wait(q) {
                                Ok(q) => q,
                                Err(_) => return,
                            };
                        }
                    };
                    let frame = decode(&job);
                    if tx.send((job.key, frame)).is_err() {
                        return;
                    }
                    crate::wake::wake();
                }
            });
        }
        Pics {
            jobs,
            draw: 0,
            shown_before: HashSet::new(),
            seen: HashMap::new(),
            decoded: 0,
            shown_now: HashSet::new(),
            done,
            ready: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            pending: HashSet::new(),
            failed: HashSet::new(),
        }
    }

    /// A new draw starts: what it asks for comes before older requests.
    pub fn next_draw(&mut self) {
        self.draw += 1;
        // moving pictures off the screen since the last draw: their drawn
        // frame goes (as big as the picture at the terminal's pixels)
        let gone: Vec<String> = self.shown_before.difference(&self.shown_now).cloned().collect();
        for key in gone {
            if let Some(pic) = self.ready.get_mut(&key)
                && let Some(layer) = pic.frame.layer.take()
            {
                self.bytes = self.bytes.saturating_sub(layer.as_raw().len());
                pic.at = usize::MAX;
            }
        }
        self.shown_before = std::mem::take(&mut self.shown_now);
    }

    /// The drawn picture, or `None` (asked for in the background).
    pub fn get(&mut self, job: Job) -> Option<&Pic> {
        if self.ready.contains_key(&job.key) {
            // the least recently shown go first when memory runs short
            if let Some(i) = self.order.iter().rposition(|k| *k == job.key)
                && i + 1 != self.order.len()
            {
                let k = self.order.remove(i).expect("found");
                self.order.push_back(k);
            }
            return self.ready.get(&job.key);
        }
        if !self.pending.contains(&job.key) && !self.failed.contains(&job.key) {
            self.pending.insert(job.key.clone());
            let (queue, ready) = &*self.jobs;
            if let Ok(mut q) = queue.lock() {
                q.push((self.draw, job));
                ready.notify_one();
            }
        }
        None
    }

    /// A picture already drawn, with an animation's frame due `ms` into it
    /// (it loops) drawn, and which frame that is (1-based; 0 for a still).
    pub fn frame(&mut self, key: &str, ms: u64) -> Option<(u32, &Pic)> {
        let pic = self.ready.get_mut(key)?;
        match self.seen.get_mut(key) {
            Some(d) => *d = self.draw,
            None => {
                self.seen.insert(key.to_string(), self.draw);
            }
        }
        if !pic.moving() {
            return Some((0, pic));
        }
        let i = (ms / pic.delay_ms.max(1)) as usize % pic.clips.len();
        self.shown_now.insert(key.to_string());
        if i != pic.at {
            let before = pic.bytes();
            pic.draw_clip(i);
            self.bytes = self.bytes.saturating_sub(before) + pic.bytes();
        }
        Some((i as u32 + 1, pic))
    }

    /// Let go of a still picture's layer once the terminal has it (most of
    /// a picture's memory: its pixels at the terminal's size).
    pub fn drop_layer(&mut self, key: &str) {
        let Some(pic) = self.ready.get_mut(key) else { return };
        if pic.moving() {
            return;
        }
        if let Some(layer) = pic.frame.layer.take() {
            self.bytes = self.bytes.saturating_sub(layer.as_raw().len());
            pic.layer_dropped = true;
        }
    }

    /// Forget a drawn picture (asked for again on its next showing).
    pub fn forget(&mut self, key: &str) {
        self.seen.remove(key);
        if let Some(pic) = self.ready.remove(key) {
            self.bytes = self.bytes.saturating_sub(pic.bytes());
            if let Some(i) = self.order.iter().position(|k| k == key) {
                self.order.remove(i);
            }
        }
    }

    /// For the memory report: pictures, moving ones, bytes the cache counts,
    /// bytes of layers, of frames (clips), and the cells' share.
    pub fn stats(&self) -> String {
        let (mut moving, mut layers, mut clips, mut cells, mut kept) = (0, 0usize, 0usize, 0usize, 0);
        for p in self.ready.values() {
            if p.moving() {
                moving += 1;
            }
            if let Some(l) = &p.frame.layer {
                layers += l.as_raw().len();
                kept += 1;
            }
            clips += p.clips.bytes();
            cells += p.frame.cells.len() * 16;
        }
        format!(
            "pictures {} (moving {moving}, with a layer {kept}, drawn so far {}), counted {} MB: layers {} MB, frames {} MB, cells {} MB",
            self.ready.len(),
            self.decoded,
            self.bytes >> 20,
            layers >> 20,
            clips >> 20,
            cells >> 20
        )
    }

    pub fn failed(&self, key: &str) -> bool {
        self.failed.contains(key)
    }

    /// Take finished pictures; true when any arrived (redraw).
    pub fn collect(&mut self) -> bool {
        let mut any = false;
        while let Ok((key, frame)) = self.done.try_recv() {
            self.pending.remove(&key);
            any = true;
            let Some(frame) = frame else {
                self.failed.insert(key);
                continue;
            };
            self.decoded += 1;
            let size = frame.bytes();
            self.bytes += size;
            self.ready.insert(key.clone(), frame);
            self.order.push_back(key);
            // over the budget: the longest unseen go, never one on the screen
            // (it would be drawn again at once, and blink)
            let mut i = 0;
            while self.bytes > BUDGET && i + 1 < self.order.len() {
                let on_screen = self.seen.get(&self.order[i]).is_some_and(|&d| d + 1 >= self.draw);
                if on_screen {
                    i += 1;
                    continue;
                }
                let old = self.order.remove(i).expect("in range");
                self.seen.remove(&old);
                if let Some(f) = self.ready.remove(&old) {
                    self.bytes -= f.bytes();
                }
            }
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_needs_no_name_that_says_what_it_is() {
        let dir = std::env::temp_dir().join(format!("uc-noext-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, f) in [image::ImageFormat::Png, image::ImageFormat::Jpeg, image::ImageFormat::Gif, image::ImageFormat::WebP].into_iter().enumerate() {
            // no ending, and a wrong one
            for path in [dir.join(format!("ccd95bb{i}")), dir.join(format!("{i}.bin")), dir.join(format!("{i}w.png"))] {
                image::DynamicImage::new_rgb8(6, 4).save_with_format(&path, f).unwrap();
                assert_eq!(open_picture(&path).map(|p| p.dimensions()), Some((6, 4)), "{f:?} {}", path.display());
            }
        }
        std::fs::write(dir.join("page"), "<html>").unwrap();
        assert!(open_picture(&dir.join("page")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mini_is_drawn_finer_over_the_whole_box() {
        let dir = std::env::temp_dir().join(format!("uc-pics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.png");
        RgbaImage::from_fn(200, 100, |x, y| image::Rgba([x as u8, y as u8, 128, 255])).save(&path).unwrap();
        let job = Job { key: String::new(), path, cols: 20, rows: 5, cell: (10, 20), style: Style::OverMini, scale: 2.0, fill: 0.55, anim: None, round: false };
        let pic = decode(&job).unwrap();
        assert!(pic.fine);
        let layer = pic.frame.layer.as_ref().unwrap();
        // pixel for pixel over 20 x 5 cells of 10 x 20
        assert_eq!((layer.width(), layer.height()), (200, 100));
        assert_eq!((pic.frame.cols, pic.frame.rows), (40, 10));
        // filled: no see-through rows left between the letters
        let clear = |p: &Pic| p.frame.layer.as_ref().unwrap().pixels().filter(|px| px[3] == 0).count();
        let black = decode(&Job { fill: 0.0, ..job_again(&job) }).unwrap();
        assert!(clear(&black) > 1000, "underlay leaves gaps: {}", clear(&black));
        assert_eq!(clear(&pic), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn yuv_colours_and_round_pictures() {
        // white, black and a strong red (BT.601, TV range), one 2x2 block each
        let px = |y: u8, u: u8, v: u8| yuv_to_rgba(&[y, y, y, y, u, v], (2, 2), false, false).get_pixel(0, 0).0;
        assert_eq!(px(235, 128, 128), [255, 255, 255, 255]);
        assert_eq!(px(16, 128, 128), [0, 0, 0, 255]);
        let red = px(81, 90, 240);
        assert!(red[0] > 240 && red[1] < 10 && red[2] < 10, "{red:?}");
        let mut img = RgbaImage::from_pixel(20, 20, image::Rgba([9, 9, 9, 255]));
        round_mask(&mut img);
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(19, 19)[3], 0);
        assert_eq!(img.get_pixel(10, 10)[3], 255);
        assert!(img.get_pixel(0, 10)[3] > 200, "the edge is soft but there");
    }

    /// The fast integer conversion stays within 1 of the exact formula.
    #[test]
    fn yuv_integer_maths_matches_the_formula() {
        for bt709 in [false, true] {
            let (rv, gu, gv, bu) = if bt709 { (1.5748, 0.187_324, 0.468_124, 1.8556) } else { (1.402, 0.344_136, 0.714_136, 1.772) };
            for yy in (0..=255u8).step_by(5) {
                for cb in (0..=255u8).step_by(15) {
                    for cr in (0..=255u8).step_by(15) {
                        let got = yuv_to_rgba(&[yy, yy, yy, yy, cb, cr], (2, 2), false, bt709).get_pixel(1, 1).0;
                        let l = (f64::from(yy) - 16.0) * (255.0 / 219.0);
                        let (b, r) = ((f64::from(cb) - 128.0) * (255.0 / 224.0), (f64::from(cr) - 128.0) * (255.0 / 224.0));
                        let want = [l + rv * r, l - gu * b - gv * r, l + bu * b].map(|x| x.round().clamp(0.0, 255.0) as i32);
                        for i in 0..3 {
                            assert!((i32::from(got[i]) - want[i]).abs() <= 1, "{yy} {cb} {cr}: {got:?} vs {want:?}");
                        }
                    }
                }
            }
        }
        // odd sizes and an alpha plane
        let img = yuv_to_rgba(&[235; 3 * 3 * 2 + 2 * 2 * 2], (3, 3), true, false);
        assert_eq!(img.get_pixel(2, 2).0[3], 235);
        // a short buffer: what is there, the rest black, never a panic
        let short = yuv_to_rgba(&[235, 235], (4, 4), false, false);
        assert_eq!(short.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(short.get_pixel(3, 3).0, [0, 0, 0, 255]);
    }

    /// A moving picture keeps its frames small and draws the one due.
    #[test]
    fn an_animation_draws_the_frame_due() {
        let dir = std::env::temp_dir().join(format!("uc-anim-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("a.mp4");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=160x120:d=1:r=20", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return; // no ffmpeg here
        }
        let job = Job {
            key: "k".into(),
            path: path.clone(),
            cols: 16,
            rows: 6,
            cell: (10, 20),
            style: Style::OverMini,
            scale: 2.0,
            fill: 0.55,
            anim: Some(("mp4".into(), (160, 120))),
            round: false,
        };
        let mut pics = Pics::new();
        assert!(pics.get(job_again(&job)).is_none());
        for _ in 0..200 {
            pics.collect();
            if pics.get(job_again(&job)).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pic = pics.get(job_again(&job)).expect("drawn");
        assert!(pic.moving());
        assert_eq!(pic.delay_ms, 50);
        // 20 frames of 160x120 YUV, not 20 drawn layers
        assert!(pic.bytes() < 20 * 160 * 120 * 2 + 400 * 120 * 4 * 2, "{}", pic.bytes());
        let first = pics.frame("k", 0).unwrap().1.frame.layer.clone().unwrap();
        let (v, later) = pics.frame("k", 525).unwrap();
        assert_eq!(v, 11);
        assert_ne!(later.frame.layer.as_ref().unwrap().as_raw(), first.as_raw());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn job_again(j: &Job) -> Job {
        Job {
            key: j.key.clone(),
            path: j.path.clone(),
            cols: j.cols,
            rows: j.rows,
            cell: j.cell,
            style: j.style,
            scale: j.scale,
            fill: j.fill,
            anim: j.anim.clone(),
            round: j.round,
        }
    }
}

#[cfg(test)]
mod look {
    use super::*;

    /// Draws `UC_LOOK_IN` as the viewer does and saves what the terminal shows
    /// (the layer over the window's background) to `UC_LOOK_OUT`.
    /// `UC_LOOK_IN=a.jpg UC_LOOK_OUT=b.png cargo test --release look -- --ignored`
    #[test]
    #[ignore]
    fn look() {
        let (Ok(i), Ok(o)) = (std::env::var("UC_LOOK_IN"), std::env::var("UC_LOOK_OUT")) else { return };
        let num = |k: &str, d: f32| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let img = image::open(&i).unwrap().to_rgba8();
        let style = std::env::var("UC_LOOK_STYLE").ok().and_then(|s| Style::from_name(&s)).unwrap_or(Style::OverMini);
        let job = Job {
            key: String::new(),
            path: i.into(),
            cols: num("UC_LOOK_COLS", 40.0) as u16,
            rows: num("UC_LOOK_ROWS", 40.0) as u16,
            cell: (12, 27),
            style,
            scale: num("UC_LOOK_SCALE", 5.0),
            fill: num("UC_LOOK_FILL", 0.55),
            anim: None,
            round: false,
        };
        let (frame, _) = render(&img, &job.look());
        let l = frame.layer.as_ref().unwrap();
        let mut out = image::RgbaImage::from_pixel(l.width(), l.height(), image::Rgba([0x22, 0x20, 0x1c, 255]));
        image::imageops::overlay(&mut out, l, 0, 0);
        out.save(o).unwrap();
    }
}

#[cfg(test)]
mod speed {
    use super::*;

    /// `cargo test --release speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn frame_cost() {
        let (w, h) = (840u32, 840u32);
        let data: Vec<u8> = (0..yuv_len((w, h), false)).map(|i| (i * 7 % 251) as u8).collect();
        let look = Look { cols: 70, rows: 31, cell: (12, 27), style: Style::OverMini, scale: 5.0, fill: 0.55, round: true };
        let t = std::time::Instant::now();
        let mut img = yuv_to_rgba(&data, (w, h), false, true);
        let a = t.elapsed();
        round_mask(&mut img);
        let b = t.elapsed();
        let (f, _) = render(&img, &Look { fill: 0.0, ..look.clone() });
        let c = t.elapsed();
        let _ = render(&img, &look);
        let d = t.elapsed();
        println!("yuv {a:?} mask {:?} render {:?} render+fill {:?} layer {:?}", b - a, c - b, d - c, f.layer.as_ref().map(|l| l.dimensions()));
        let layout = video_layout((w, h), Style::OverMini, 70, 31, (12, 27), 5.0);
        let (fw, fh) = (layout.fit.2 as u32, layout.fit.3 as u32);
        let planes: Vec<u8> = (0..yuv_len((fw, fh), false)).map(|i| (i * 7 % 251) as u8).collect();
        let t = std::time::Instant::now();
        let mut f = render_video(&planes, (fw, fh), &layout, &look);
        let one = t.elapsed();
        let layer = f.layer.as_mut().unwrap();
        let mask = circle_mask(layer.dimensions(), &layout);
        let t = std::time::Instant::now();
        apply_mask(layer, &mask);
        println!("one pass: frame {fw}x{fh} -> layer {:?} in {one:?}, circle {:?}", layer.dimensions(), t.elapsed());
    }
}
