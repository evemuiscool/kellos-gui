//! Icons that apps install themselves: the shell shows an app's own icon (Firefox's
//! logo comes with Firefox), and falls back to a drawn one (icons.rs) when the app has
//! none. Nothing of anyone's branding lives in kellos-gui.
//!
//! Where it looks, for an app id ("firefox"), its first match winning:
//!   <root>/hicolor/<N>x<N>/apps/<name>.png  for N = 256, 192, 128, 96, 64, 48 and the
//!                                           roots /usr/share/icons, /usr/local/share/icons,
//!                                           /opt/firefox/share/icons
//!   Firefox's own: <its dir>/browser/chrome/icons/default/default128.png in
//!                  /usr/lib/firefox-esr, /usr/lib/firefox, /opt/firefox/lib/firefox-esr
//! where <name> is the id or its aliases (firefox: firefox-esr).
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};

const ROOTS: [&str; 3] = ["/usr/share/icons", "/usr/local/share/icons", "/opt/firefox/share/icons"];
const SIZES: [u32; 6] = [256, 192, 128, 96, 64, 48];
const FIREFOX_DIRS: [&str; 3] = ["/usr/lib/firefox-esr", "/usr/lib/firefox", "/opt/firefox/lib/firefox-esr"];

fn names(id: &str) -> Vec<String> {
    let mut v = vec![id.to_string()];
    if id == "firefox" { v.push("firefox-esr".into()); }
    v
}

/// The file of `id`'s own icon, if it has one.
pub fn find(id: &str) -> Option<PathBuf> {
    find_in(id, &ROOTS.map(PathBuf::from), &FIREFOX_DIRS.map(PathBuf::from))
}

fn find_in(id: &str, roots: &[PathBuf], firefox: &[PathBuf]) -> Option<PathBuf> {
    if id.is_empty() || id.contains('/') { return None; }
    for root in roots {
        for n in SIZES {
            for name in names(id) {
                let p = root.join(format!("hicolor/{n}x{n}/apps/{name}.png"));
                if p.is_file() { return Some(p); }
            }
        }
    }
    if id == "firefox" {
        return firefox.iter().map(|d| d.join("browser/chrome/icons/default/default128.png")).find(|p| p.is_file());
    }
    None
}

/// A decoded icon, premultiplied, and copies of it resized for the sizes drawn.
pub struct Image {
    full: Pixmap,
    sized: RefCell<HashMap<u32, Pixmap>>,
}

impl Image {
    /// Read a PNG (any colour type, 8 or 16 bits).
    pub fn load(path: &Path) -> Option<Image> {
        let f = std::io::BufReader::new(std::fs::File::open(path).ok()?);
        let mut d = png::Decoder::new(f);
        d.set_transformations(png::Transformations::normalize_to_color8());
        let mut r = d.read_info().ok()?;
        let mut buf = vec![0; r.output_buffer_size()?];
        let info = r.next_frame(&mut buf).ok()?;
        let (w, h) = (info.width, info.height);
        if w == 0 || h == 0 || w > 4096 || h > 4096 { return None; }
        let rgba: Vec<[u8; 4]> = match info.color_type {
            png::ColorType::Rgba => buf.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect(),
            png::ColorType::Rgb => buf.chunks_exact(3).map(|c| [c[0], c[1], c[2], 255]).collect(),
            png::ColorType::GrayscaleAlpha => buf.chunks_exact(2).map(|c| [c[0], c[0], c[0], c[1]]).collect(),
            png::ColorType::Grayscale => buf.iter().map(|&g| [g, g, g, 255]).collect(),
            png::ColorType::Indexed => return None, // expanded by normalize_to_color8
        };
        let mut full = Pixmap::new(w, h)?;
        for (d, s) in full.pixels_mut().iter_mut().zip(rgba.iter().take((w * h) as usize)) {
            let a = s[3] as u32;
            let pm = |v: u8| ((v as u32 * a + 127) / 255) as u8;
            *d = tiny_skia::PremultipliedColorU8::from_rgba(pm(s[0]), pm(s[1]), pm(s[2]), s[3]).unwrap_or(*d);
        }
        Some(Image { full, sized: RefCell::new(HashMap::new()) })
    }

    pub fn size(&self) -> (u32, u32) { (self.full.width(), self.full.height()) }

    /// Draw it into `dst` (device pixels), fitted into a `d` x `d` square at (x, y).
    pub fn draw(&self, dst: &mut Pixmap, x: i32, y: i32, d: u32) {
        if d == 0 { return; }
        let (w, h) = self.size();
        if d >= w.max(h) {
            // Up: bicubic.
            let s = d as f32 / w.max(h) as f32;
            let (ox, oy) = ((d as f32 - w as f32 * s) / 2.0, (d as f32 - h as f32 * s) / 2.0);
            let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
            dst.draw_pixmap(0, 0, self.full.as_ref(), &paint, Transform::from_row(s, 0.0, 0.0, s, x as f32 + ox, y as f32 + oy), None);
            return;
        }
        // Down: the average of the source pixels each one covers (no aliasing), once
        // per size.
        let mut cache = self.sized.borrow_mut();
        let pm = cache.entry(d).or_insert_with(|| self.area_resize(d));
        let (ox, oy) = ((d - pm.width()) / 2, (d - pm.height()) / 2);
        dst.draw_pixmap(x + ox as i32, y + oy as i32, pm.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }

    fn area_resize(&self, d: u32) -> Pixmap {
        let (w, h) = self.size();
        let s = d as f64 / w.max(h) as f64;
        let (nw, nh) = (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1));
        let mut out = Pixmap::new(nw, nh).expect("pixmap");
        let src = self.full.pixels();
        let (fx, fy) = (w as f64 / nw as f64, h as f64 / nh as f64);
        for oy in 0..nh {
            let (y0, y1) = (oy as f64 * fy, (oy + 1) as f64 * fy);
            for ox in 0..nw {
                let (x0, x1) = (ox as f64 * fx, (ox + 1) as f64 * fx);
                let mut acc = [0f64; 4];
                let mut area = 0.0;
                for sy in y0.floor() as u32..(y1.ceil() as u32).min(h) {
                    let cy = (y1.min(sy as f64 + 1.0) - y0.max(sy as f64)).max(0.0);
                    for sx in x0.floor() as u32..(x1.ceil() as u32).min(w) {
                        let cw = (x1.min(sx as f64 + 1.0) - x0.max(sx as f64)).max(0.0) * cy;
                        let p = src[(sy * w + sx) as usize];
                        acc[0] += p.red() as f64 * cw;
                        acc[1] += p.green() as f64 * cw;
                        acc[2] += p.blue() as f64 * cw;
                        acc[3] += p.alpha() as f64 * cw;
                        area += cw;
                    }
                }
                let v = |i: usize| (acc[i] / area).round().clamp(0.0, 255.0) as u8;
                let a = v(3);
                let c = tiny_skia::PremultipliedColorU8::from_rgba(v(0).min(a), v(1).min(a), v(2).min(a), a).expect("premultiplied");
                out.pixels_mut()[(oy * nw + ox) as usize] = c;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_png(path: &Path, w: u32, h: u32, px: &[u8]) {
        let f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut e = png::Encoder::new(f, w, h);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.write_header().unwrap().write_image_data(px).unwrap();
    }

    #[test]
    fn finds_the_biggest_installed_icon_and_firefox_own() {
        let dir = std::env::temp_dir().join(format!("kellos-appicon-{}", std::process::id()));
        let root = dir.join("icons");
        let ff = dir.join("firefox-esr");
        for p in ["hicolor/48x48/apps", "hicolor/128x128/apps"] { std::fs::create_dir_all(root.join(p)).unwrap(); }
        std::fs::create_dir_all(ff.join("browser/chrome/icons/default")).unwrap();
        let px = vec![255u8; 4 * 4 * 4];
        write_png(&root.join("hicolor/48x48/apps/term.png"), 4, 4, &px);
        write_png(&root.join("hicolor/128x128/apps/term.png"), 4, 4, &px);
        write_png(&ff.join("browser/chrome/icons/default/default128.png"), 4, 4, &px);
        let (roots, ffs) = (vec![root.clone()], vec![ff.clone()]);
        assert_eq!(find_in("term", &roots, &ffs), Some(root.join("hicolor/128x128/apps/term.png")));
        assert_eq!(find_in("firefox", &roots, &ffs), Some(ff.join("browser/chrome/icons/default/default128.png")));
        // A hicolor icon for firefox-esr wins over Firefox's own.
        write_png(&root.join("hicolor/48x48/apps/firefox-esr.png"), 4, 4, &px);
        assert_eq!(find_in("firefox", &roots, &ffs), Some(root.join("hicolor/48x48/apps/firefox-esr.png")));
        assert_eq!(find_in("nothing", &roots, &ffs), None);
        assert_eq!(find_in("../etc", &roots, &ffs), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loads_and_resizes() {
        let dir = std::env::temp_dir().join(format!("kellos-appicon-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 8x8: left half opaque red, right half transparent.
        let px: Vec<u8> = (0..64).flat_map(|i| if i % 8 < 4 { [255, 0, 0, 255] } else { [0, 0, 0, 0] }).collect();
        let p = dir.join("i.png");
        write_png(&p, 8, 8, &px);
        let img = Image::load(&p).unwrap();
        assert_eq!(img.size(), (8, 8));
        let mut dst = Pixmap::new(4, 4).unwrap();
        img.draw(&mut dst, 0, 0, 4);
        let at = |x: u32, y: u32| dst.pixels()[(y * 4 + x) as usize];
        assert_eq!((at(0, 0).red(), at(0, 0).alpha()), (255, 255));
        assert_eq!(at(3, 3).alpha(), 0);
        assert!(Image::load(&dir.join("missing.png")).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
