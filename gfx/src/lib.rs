//! Pixels: rectangles, a canvas over a 0x00RRGGBB buffer, and the Terminus 8x16 font
//! (font/ter-u16.psf, SIL Open Font License: font/OFL-Terminus.txt).
use std::sync::OnceLock;

pub type Color = u32;

pub const fn rgb(r: u8, g: u8, b: u8) -> Color { (r as u32) << 16 | (g as u32) << 8 | b as u32 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect { Rect { x, y, w, h } }
    pub fn is_empty(&self) -> bool { self.w <= 0 || self.h <= 0 }
    pub fn right(&self) -> i32 { self.x + self.w }
    pub fn bottom(&self) -> i32 { self.y + self.h }
    pub fn contains(&self, x: i32, y: i32) -> bool { x >= self.x && y >= self.y && x < self.right() && y < self.bottom() }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let r = Rect { x, y, w: self.right().min(o.right()) - x, h: self.bottom().min(o.bottom()) - y };
        if r.is_empty() { Rect::default() } else { r }
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() { return *o; }
        if o.is_empty() { return *self; }
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect { x, y, w: self.right().max(o.right()) - x, h: self.bottom().max(o.bottom()) - y }
    }
    pub fn offset(&self, dx: i32, dy: i32) -> Rect { Rect { x: self.x + dx, y: self.y + dy, ..*self } }
    pub fn inset(&self, d: i32) -> Rect { Rect { x: self.x + d, y: self.y + d, w: self.w - 2 * d, h: self.h - 2 * d } }
}

/// A view of a pixel buffer, with a clip rectangle every drawing call respects.
pub struct Canvas<'a> {
    px: &'a mut [u32],
    w: i32,
    h: i32,
    /// Pixels per row.
    stride: usize,
    clip: Rect,
}

impl<'a> Canvas<'a> {
    pub fn new(px: &'a mut [u32], w: i32, h: i32, stride: usize) -> Canvas<'a> {
        assert!(w >= 0 && h >= 0 && stride >= w as usize && px.len() >= stride * h as usize);
        Canvas { px, w, h, stride, clip: Rect::new(0, 0, w, h) }
    }
    pub fn width(&self) -> i32 { self.w }
    pub fn height(&self) -> i32 { self.h }
    pub fn bounds(&self) -> Rect { Rect::new(0, 0, self.w, self.h) }
    /// Clip to `r` (within the canvas); returns the old clip.
    pub fn set_clip(&mut self, r: Rect) -> Rect { let r = r.intersect(&self.bounds()); std::mem::replace(&mut self.clip, r) }

    pub fn fill(&mut self, r: Rect, c: Color) {
        let r = r.intersect(&self.clip);
        for y in r.y..r.bottom() {
            let row = y as usize * self.stride;
            self.px[row + r.x as usize..row + r.right() as usize].fill(c);
        }
    }

    /// A 1-pixel outline.
    pub fn outline(&mut self, r: Rect, c: Color) {
        self.fill(Rect::new(r.x, r.y, r.w, 1), c);
        self.fill(Rect::new(r.x, r.bottom() - 1, r.w, 1), c);
        self.fill(Rect::new(r.x, r.y, 1, r.h), c);
        self.fill(Rect::new(r.right() - 1, r.y, 1, r.h), c);
    }

    /// Copy `src` (w x h pixels, `sstride` pixels per row) to (x, y).
    pub fn blit(&mut self, x: i32, y: i32, src: &[u32], w: i32, h: i32, sstride: usize) {
        let r = Rect::new(x, y, w, h).intersect(&self.clip);
        for dy in r.y..r.bottom() {
            let s = (dy - y) as usize * sstride + (r.x - x) as usize;
            let d = dy as usize * self.stride + r.x as usize;
            self.px[d..d + r.w as usize].copy_from_slice(&src[s..s + r.w as usize]);
        }
    }

    /// Copy a `tw` x `th` texture over `dst`, stretched to fit (the texel under each
    /// pixel's centre), alpha ignored.
    pub fn copy_scaled(&mut self, dst: Rect, src: &[u32], tw: i32, th: i32) {
        if (tw, th) == (dst.w, dst.h) { return self.blit(dst.x, dst.y, src, tw, th, tw as usize); }
        let r = dst.intersect(&self.clip);
        if r.is_empty() || tw <= 0 || th <= 0 { return; }
        for y in r.y..r.bottom() {
            let ty = ((2 * (y - dst.y) + 1) as i64 * th as i64 / (2 * dst.h as i64)) as usize;
            let (row, srow) = (y as usize * self.stride, ty * tw as usize);
            for x in r.x..r.right() {
                let tx = ((2 * (x - dst.x) + 1) as i64 * tw as i64 / (2 * dst.w as i64)) as usize;
                self.px[row + x as usize] = src[srow + tx] & 0xFF_FFFF;
            }
        }
    }

    /// Draw a `tw` x `th` texture of 0xAARRGGBB pixels (straight alpha) over `dst`,
    /// stretched to fit by taking the texel under each pixel's centre (as the GPU
    /// compositor does) and blending by its alpha.
    pub fn blend_scaled(&mut self, dst: Rect, src: &[u32], tw: i32, th: i32) {
        let r = dst.intersect(&self.clip);
        if r.is_empty() || tw <= 0 || th <= 0 { return; }
        let same = (tw, th) == (dst.w, dst.h);
        for y in r.y..r.bottom() {
            let ty = if same { (y - dst.y) as usize } else { ((2 * (y - dst.y) + 1) as i64 * th as i64 / (2 * dst.h as i64)) as usize };
            let row = y as usize * self.stride;
            for x in r.x..r.right() {
                let tx = if same { (x - dst.x) as usize } else { ((2 * (x - dst.x) + 1) as i64 * tw as i64 / (2 * dst.w as i64)) as usize };
                let s = src[ty * tw as usize + tx];
                let a = s >> 24;
                if a == 0 { continue; }
                let d = &mut self.px[row + x as usize];
                if a == 255 { *d = s & 0xFF_FFFF; continue; }
                let mix = |sh: u32| (((s >> sh) & 0xFF) * a + ((*d >> sh) & 0xFF) * (255 - a) + 127) / 255;
                *d = mix(16) << 16 | mix(8) << 8 | mix(0);
            }
        }
    }

    /// A 1-bit-per-pixel bitmap (rows of `bytes_per_row`, MSB first): set bits get `c`.
    pub fn bitmap(&mut self, x: i32, y: i32, bits: &[u8], w: i32, h: i32, c: Color) {
        let bpr = (w as usize).div_ceil(8);
        let r = Rect::new(x, y, w, h).intersect(&self.clip);
        for py in r.y..r.bottom() {
            let row = &bits[(py - y) as usize * bpr..];
            for px in r.x..r.right() {
                let i = (px - x) as usize;
                if row[i / 8] & 0x80 >> (i % 8) != 0 { self.px[py as usize * self.stride + px as usize] = c; }
            }
        }
    }

    /// Draw `s` with the font, top-left at (x, y); returns the width drawn.
    pub fn text(&mut self, x: i32, y: i32, s: &str, c: Color) -> i32 {
        let f = font();
        let mut cx = x;
        for ch in s.chars() {
            self.bitmap(cx, y, f.glyph(ch), f.width, f.height, c);
            cx += f.width;
        }
        cx - x
    }

    /// Text centred in `r`.
    pub fn text_centered(&mut self, r: Rect, s: &str, c: Color) {
        let f = font();
        let w = f.text_width(s);
        self.text(r.x + (r.w - w) / 2, r.y + (r.h - f.height) / 2, s, c);
    }
}

/// A PSF1 bitmap font with its Unicode table.
pub struct Font {
    pub width: i32,
    pub height: i32,
    glyphs: &'static [u8],
    /// Unicode code point (BMP) -> glyph index; 0xFFFF: none.
    map: Vec<u16>,
    fallback: u16,
}

impl Font {
    fn parse(d: &'static [u8]) -> Font {
        assert!(d[0] == 0x36 && d[1] == 0x04, "not a PSF1 font");
        let (mode, h) = (d[2], d[3] as usize);
        let count = if mode & 1 != 0 { 512 } else { 256 };
        let glyphs = &d[4..4 + count * h];
        let mut map = vec![0xFFFFu16; 0x10000];
        if mode & 2 != 0 {
            // Per glyph: u16 code points up to 0xFFFF; 0xFFFE starts sequences (skipped).
            let mut p = 4 + count * h;
            for g in 0..count {
                let mut seq = false;
                while p + 1 < d.len() {
                    let u = u16::from_le_bytes([d[p], d[p + 1]]);
                    p += 2;
                    match u {
                        0xFFFF => break,
                        0xFFFE => seq = true,
                        u if !seq && map[u as usize] == 0xFFFF => map[u as usize] = g as u16,
                        _ => {}
                    }
                }
            }
        } else {
            for i in 0..count.min(256) { map[i] = i as u16; }
        }
        let fallback = if map['?' as usize] != 0xFFFF { map['?' as usize] } else { 0 };
        Font { width: 8, height: h as i32, glyphs, map, fallback }
    }

    pub fn glyph(&self, c: char) -> &[u8] {
        let g = self.map.get(c as usize).copied().filter(|&g| g != 0xFFFF).unwrap_or(self.fallback) as usize;
        let h = self.height as usize;
        &self.glyphs[g * h..(g + 1) * h]
    }

    pub fn text_width(&self, s: &str) -> i32 { s.chars().count() as i32 * self.width }
}

pub fn font() -> &'static Font {
    static F: OnceLock<Font> = OnceLock::new();
    F.get_or_init(|| Font::parse(include_bytes!("../font/ter-u16.psf")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects() {
        let a = Rect::new(0, 0, 10, 10);
        assert_eq!(a.intersect(&Rect::new(5, 5, 10, 10)), Rect::new(5, 5, 5, 5));
        assert!(a.intersect(&Rect::new(10, 0, 5, 5)).is_empty());
        assert_eq!(a.union(&Rect::new(20, 20, 1, 1)), Rect::new(0, 0, 21, 21));
        assert_eq!(Rect::default().union(&a), a);
    }

    #[test]
    fn canvas_clips_and_draws_text() {
        let mut px = vec![0u32; 20 * 20];
        let mut c = Canvas::new(&mut px, 20, 20, 20);
        c.fill(Rect::new(-5, -5, 10, 10), 1);
        c.set_clip(Rect::new(10, 10, 10, 10));
        c.fill(Rect::new(0, 0, 20, 20), 2);
        assert_eq!(px[0], 1);
        assert_eq!(px[4 * 20 + 4], 1);
        assert_eq!(px[5 * 20 + 5], 0);
        assert_eq!(px[19 * 20 + 19], 2);
        assert_eq!(px[9 * 20 + 9], 0);
        let mut px = vec![0u32; 16 * 16];
        let mut c = Canvas::new(&mut px, 16, 16, 16);
        assert_eq!(c.text(0, 0, "Hé", 7), 16);
        assert!(px.iter().filter(|&&p| p == 7).count() > 20);
        assert_eq!(font().height, 16);
        assert_ne!(font().glyph('A'), font().glyph('B'));
    }
}
