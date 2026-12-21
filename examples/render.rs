// Draws a picture the way chat does (pics.rs) and saves the layer, to look at.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let img = image::open(&a[1]).unwrap().to_rgba8();
    let scale: f32 = a[3].parse().unwrap();
    let style = underlay::Style::from_name(&a[4]).unwrap();
    let (cols, rows, cell) = (44u16, 16u16, (12u16, 27u16));
    let fine_cell = (((12.0 / scale).round() as u16).max(2), ((27.0 / scale).round() as u16).max(4));
    let fit = |n: u16, c: u16, f: u16| ((u32::from(n) * u32::from(c) + u32::from(f) / 2) / u32::from(f)) as u16;
    let (fc, fr) = if scale > 1.01 { (fit(cols, 12, fine_cell.0), fit(rows, 27, fine_cell.1)) } else { (cols, rows) };
    let fcell = if scale > 1.01 { fine_cell } else { cell };
    let mut o = underlay::Options::new(fc, fr, fcell);
    o.max_layer_pixels = 4_000_000;
    let f = underlay::render(&img, if scale > 1.01 { underlay::Style::Mini } else { style }, &o);
    let l = f.layer.as_ref().unwrap();
    println!("grid {fc}x{fr} cell {fcell:?} layer {}x{}", l.width(), l.height());
    let mut out = image::RgbaImage::from_pixel(l.width(), l.height(), image::Rgba([0, 0, 0, 255]));
    let dim: f32 = a.get(5).map_or(0.0, |d| d.parse().unwrap());
    if dim > 0.0 {
        // the picture itself, dimmed, under the letters: the gaps between letter rows
        let bf = underlay::render(&img, underlay::Style::Image, &o);
        let back = bf.layer.as_ref().unwrap();
        for (o, b) in out.pixels_mut().zip(back.pixels()) {
            *o = image::Rgba([(b[0] as f32 * dim) as u8, (b[1] as f32 * dim) as u8, (b[2] as f32 * dim) as u8, 255]);
        }
    }
    image::imageops::overlay(&mut out, l, 0, 0);
    out.save(&a[2]).unwrap();
}
