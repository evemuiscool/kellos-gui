//! Reading pictures (PNG, JPEG) into straight RGBA, and resizing them well: the average
//! of the source pixels each one covers when shrinking, bilinear when enlarging.
use std::path::Path;

/// Straight-alpha RGBA pixels, row by row.
pub struct Rgba { pub w: u32, pub h: u32, pub px: Vec<[u8; 4]> }

/// The largest picture read (width or height).
const MAX_SIDE: u32 = 16384;

/// Read a PNG or JPEG (by its first bytes, not its name).
pub fn decode(path: &Path) -> Result<Rgba, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let img = if data.starts_with(b"\x89PNG") {
        png(&data)?
    } else if data.starts_with(&[0xFF, 0xD8]) {
        jpeg(&data)?
    } else {
        return Err("not a PNG or JPEG".into());
    };
    if img.w == 0 || img.h == 0 || img.px.len() != (img.w * img.h) as usize { return Err("bad image".into()); }
    Ok(img)
}

fn png(data: &[u8]) -> Result<Rgba, String> {
    let mut d = png::Decoder::new(std::io::Cursor::new(data));
    d.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = d.read_info().map_err(|e| e.to_string())?;
    let (w, h) = (r.info().width, r.info().height);
    if w > MAX_SIDE || h > MAX_SIDE { return Err(format!("too big ({}x{})", w, h)); }
    let mut buf = vec![0; r.output_buffer_size().ok_or("too big")?];
    let info = r.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let px = match info.color_type {
        png::ColorType::Rgba => buf.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect(),
        png::ColorType::Rgb => buf.chunks_exact(3).map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf.chunks_exact(2).map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Grayscale => buf.iter().map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("indexed PNG".into()), // expanded by normalize_to_color8
    };
    let mut px: Vec<[u8; 4]> = px;
    px.truncate((info.width * info.height) as usize);
    Ok(Rgba { w: info.width, h: info.height, px })
}

fn jpeg(data: &[u8]) -> Result<Rgba, String> {
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB)
        .set_max_width(MAX_SIDE as usize).set_max_height(MAX_SIDE as usize);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(zune_core::bytestream::ZCursor::new(data), opts);
    let buf = d.decode().map_err(|e| format!("{:?}", e))?;
    let (w, h) = d.dimensions().ok_or("no size")?;
    let px = match d.output_colorspace() {
        Some(ColorSpace::Luma) => buf.iter().map(|&g| [g, g, g, 255]).collect(),
        _ => buf.chunks_exact(3).map(|c| [c[0], c[1], c[2], 255]).collect(),
    };
    Ok(Rgba { w: w as u32, h: h as u32, px })
}

/// For each output pixel along one axis: the first source pixel and the weights of it
/// and those after (summing to 1). Shrinking: the share of each source pixel the
/// output one covers; enlarging: bilinear between the two nearest centres.
fn axis(n: u32, start: f64, len: f64, out: u32) -> Vec<(usize, Vec<f32>)> {
    let f = len / out as f64;
    let last = n as usize - 1;
    (0..out).map(|o| {
        let (a, b) = (start + o as f64 * f, start + (o + 1) as f64 * f);
        if f > 1.0 {
            let lo = (a.floor().max(0.0) as usize).min(last);
            let hi = (b.ceil().max(0.0) as usize).min(n as usize).max(lo + 1);
            let mut w: Vec<f32> = (lo..hi).map(|i| (b.min(i as f64 + 1.0) - a.max(i as f64)).max(0.0) as f32).collect();
            let sum: f32 = w.iter().sum();
            if sum > 0.0 { for v in &mut w { *v /= sum; } } else { w = vec![1.0]; w.resize(hi - lo, 0.0); }
            (lo, w)
        } else {
            let c = (a + b) / 2.0 - 0.5;
            let i0 = c.floor().clamp(0.0, last as f64);
            let t = (c - i0).clamp(0.0, 1.0) as f32;
            if i0 as usize >= last { (last, vec![1.0]) } else { (i0 as usize, vec![1.0 - t, t]) }
        }
    }).collect()
}

impl Rgba {
    /// The part (x, y, w, h; source pixels, may be fractional) resized to dw x dh,
    /// premultiplied by alpha while averaging so edges don't darken. A row at a time:
    /// the source rows it needs blended, then across.
    pub fn resize(&self, sx: f64, sy: f64, sw: f64, sh: f64, dw: u32, dh: u32) -> Vec<[u8; 4]> {
        let (xs, ys) = (axis(self.w, sx, sw, dw), axis(self.h, sy, sh, dh));
        let mut out = Vec::with_capacity((dw * dh) as usize);
        let mut row = vec![[0f32; 4]; self.w as usize];
        for (y0, wy) in &ys {
            for v in row.iter_mut() { *v = [0.0; 4]; }
            for (k, &wv) in wy.iter().enumerate() {
                if wv == 0.0 { continue; }
                let src = &self.px[(y0 + k) * self.w as usize..][..self.w as usize];
                for (acc, p) in row.iter_mut().zip(src) {
                    let a = p[3] as f32 * wv;
                    acc[0] += p[0] as f32 * a;
                    acc[1] += p[1] as f32 * a;
                    acc[2] += p[2] as f32 * a;
                    acc[3] += a;
                }
            }
            for (x0, wx) in &xs {
                let mut c = [0f32; 4];
                for (k, &wv) in wx.iter().enumerate() {
                    let r = row[x0 + k];
                    for i in 0..4 { c[i] += r[i] * wv; }
                }
                // c[0..3] are colour times alpha (0..255*255), c[3] alpha.
                out.push(if c[3] <= 0.0 { [0, 0, 0, 0] } else {
                    let un = |v: f32| (v / c[3]).round().clamp(0.0, 255.0) as u8;
                    [un(c[0]), un(c[1]), un(c[2]), c[3].round().clamp(0.0, 255.0) as u8]
                });
            }
        }
        out
    }

    /// Fill dw x dh, keeping the shape: scaled to cover it, the middle kept.
    pub fn cover(&self, dw: u32, dh: u32) -> Vec<[u8; 4]> {
        let s = (dw as f64 / self.w as f64).max(dh as f64 / self.h as f64);
        let (sw, sh) = (dw as f64 / s, dh as f64 / s);
        self.resize((self.w as f64 - sw) / 2.0, (self.h as f64 - sh) / 2.0, sw, sh, dw, dh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_keeps_the_middle() {
        // 4x2: left quarter red, then green, green, right quarter blue. Into 2x2: the
        // middle two columns (green).
        let px = vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]].repeat(2);
        let img = Rgba { w: 4, h: 2, px };
        assert!(img.cover(2, 2).iter().all(|p| *p == [0, 255, 0, 255]));
        // Shrinking averages; enlarging blends neighbours.
        let img = Rgba { w: 2, h: 1, px: vec![[0, 0, 0, 255], [255, 255, 255, 255]] };
        assert_eq!(img.resize(0.0, 0.0, 2.0, 1.0, 1, 1), vec![[128, 128, 128, 255]]);
        let up = img.resize(0.0, 0.0, 2.0, 1.0, 4, 1);
        assert!(up[0][0] < up[1][0] && up[1][0] < up[2][0] && up[2][0] < up[3][0]);
    }

    #[test]
    fn reads_png_and_jpeg() {
        let dir = std::env::temp_dir().join(format!("kellos-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.png");
        {
            let f = std::io::BufWriter::new(std::fs::File::create(&p).unwrap());
            let mut e = png::Encoder::new(f, 3, 2);
            e.set_color(png::ColorType::Rgb);
            e.write_header().unwrap().write_image_data(&[10u8; 18]).unwrap();
        }
        let i = decode(&p).unwrap();
        assert_eq!((i.w, i.h, i.px[5]), (3, 2, [10, 10, 10, 255]));
        // The host's own JPEGs, when it has any.
        if let Some(j) = ["/usr/share/backgrounds/gnome/adwaita-l.jpg", "/usr/share/backgrounds/gnome/adwaita-d.jpg"].iter().map(Path::new).find(|p| p.is_file()) {
            let i = decode(j).unwrap();
            assert!(i.w > 100 && i.h > 100);
        }
        std::fs::write(dir.join("b.txt"), "hi").unwrap();
        assert!(decode(&dir.join("b.txt")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
