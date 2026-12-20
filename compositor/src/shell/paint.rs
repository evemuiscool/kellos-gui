//! Drawing for the shell: anti-aliased shapes (tiny-skia) and TrueType text (ab_glyph,
//! Noto Sans), in logical (desktop) units on a pixmap `s` times larger, so the shell
//! is drawn at the monitor's own resolution when the desktop is scaled up.
use ab_glyph::{Font as _, FontRef, PxScale, ScaleFont};
use std::sync::OnceLock;
use tiny_skia::{
    FillRule, GradientStop, LinearGradient, RadialGradient, Paint, Path, PathBuilder, Pixmap, Point, PremultipliedColorU8, Shader,
    SpreadMode, Stroke, Transform,
};

/// A colour, straight (not premultiplied) RGBA.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct C(pub u8, pub u8, pub u8, pub u8);

pub const fn rgb(r: u8, g: u8, b: u8) -> C { C(r, g, b, 255) }
pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> C { C(r, g, b, a) }

impl C {
    fn sk(self) -> tiny_skia::Color { tiny_skia::Color::from_rgba8(self.0, self.1, self.2, self.3) }
    pub fn with_alpha(self, a: u8) -> C { C(self.0, self.1, self.2, a) }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Weight { Regular, Medium }

fn font(w: Weight) -> &'static FontRef<'static> {
    static REG: OnceLock<FontRef<'static>> = OnceLock::new();
    static MED: OnceLock<FontRef<'static>> = OnceLock::new();
    match w {
        Weight::Regular => REG.get_or_init(|| FontRef::try_from_slice(include_bytes!("../../fonts/NotoSans-Regular.ttf")).expect("font")),
        Weight::Medium => MED.get_or_init(|| FontRef::try_from_slice(include_bytes!("../../fonts/NotoSans-Medium.ttf")).expect("font")),
    }
}

/// Width of `s` at `size` (logical pixels).
pub fn text_width(s: &str, size: f32, w: Weight) -> f32 {
    let f = font(w).as_scaled(PxScale::from(size));
    let mut x = 0.0;
    let mut prev = None;
    for ch in s.chars() {
        let g = f.glyph_id(ch);
        if let Some(p) = prev { x += f.kern(p, g); }
        x += f.h_advance(g);
        prev = Some(g);
    }
    x
}

/// Height of a line of text at `size`: ascent to descent.
pub fn line_height(size: f32, w: Weight) -> f32 {
    let f = font(w).as_scaled(PxScale::from(size));
    f.ascent() - f.descent()
}

/// At most `max` wide: cut with "…" at the end if it has to be.
pub fn ellipsize(s: &str, size: f32, w: Weight, max: f32) -> String {
    if text_width(s, size, w) <= max { return s.to_string(); }
    let mut out: String = s.to_string();
    while !out.is_empty() {
        out.pop();
        let t = format!("{}…", out.trim_end());
        if text_width(&t, size, w) <= max { return t; }
    }
    String::new()
}

/// Break `s` into at most `lines` lines no wider than `max` (the last one ellipsized).
pub fn wrap(s: &str, size: f32, w: Weight, max: f32, lines: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let t = if cur.is_empty() { words[i].to_string() } else { format!("{} {}", cur, words[i]) };
        if text_width(&t, size, w) <= max || cur.is_empty() {
            cur = t;
            i += 1;
        } else {
            out.push(std::mem::take(&mut cur));
            if out.len() == lines - 1 { break; }
        }
    }
    let rest = if i < words.len() { let r = words[i..].join(" "); if cur.is_empty() { r } else { format!("{} {}", cur, r) } } else { cur };
    if !rest.is_empty() { out.push(rest); }
    out.truncate(lines);
    out.into_iter().map(|l| ellipsize(&l, size, w, max)).collect()
}

/// A rounded rectangle path.
pub fn rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = 0.5523 * r; // cubic approximation of a quarter circle
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    p.close();
    p.finish().expect("rrect")
}

pub fn circle(cx: f32, cy: f32, r: f32) -> Path { PathBuilder::from_circle(cx, cy, r).expect("circle") }

/// A path from points (closed).
pub fn poly(pts: &[(f32, f32)]) -> Path {
    let mut p = PathBuilder::new();
    p.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] { p.line_to(x, y); }
    p.close();
    p.finish().expect("poly")
}

/// A path that isn't closed (for strokes).
pub fn line(pts: &[(f32, f32)]) -> Path {
    let mut p = PathBuilder::new();
    p.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] { p.line_to(x, y); }
    p.finish().expect("line")
}

/// Fill: a colour or a vertical/linear gradient.
#[derive(Clone, Debug)]
pub enum Fill {
    Solid(C),
    Linear { from: (f32, f32), to: (f32, f32), stops: Vec<(f32, C)> },
    Radial { center: (f32, f32), radius: f32, stops: Vec<(f32, C)> },
}

impl From<C> for Fill { fn from(c: C) -> Fill { Fill::Solid(c) } }

/// A vertical gradient from y0 to y1.
pub fn vgrad(y0: f32, y1: f32, stops: &[(f32, C)]) -> Fill { Fill::Linear { from: (0.0, y0), to: (0.0, y1), stops: stops.to_vec() } }

pub struct Painter {
    pm: Pixmap,
    /// Device pixels per logical pixel.
    pub s: f32,
}

impl Painter {
    /// `w` x `h` logical pixels, `s` device pixels each.
    pub fn new(w: i32, h: i32, s: i32) -> Painter {
        let pm = Pixmap::new((w * s).max(1) as u32, (h * s).max(1) as u32).expect("pixmap");
        Painter { pm, s: s as f32 }
    }

    /// Opaque 0x00RRGGBB pixels, w x h, as something `picture` draws.
    pub fn pixmap(px: &[u32], w: i32, h: i32) -> Option<Pixmap> {
        let mut pm = Pixmap::new(w.max(1) as u32, h.max(1) as u32)?;
        if px.len() != pm.pixels().len() { return None; }
        for (d, &p) in pm.pixels_mut().iter_mut().zip(px) {
            *d = PremultipliedColorU8::from_rgba((p >> 16) as u8, (p >> 8) as u8, p as u8, 255).unwrap();
        }
        Some(pm)
    }

    fn tf(&self) -> Transform { Transform::from_scale(self.s, self.s) }

    fn paint(&self, f: &Fill) -> Paint<'static> {
        let mut p = Paint { anti_alias: true, ..Default::default() };
        match f {
            Fill::Solid(c) => p.set_color(c.sk()),
            Fill::Linear { from, to, stops } => {
                let st = stops.iter().map(|&(t, c)| GradientStop::new(t, c.sk())).collect();
                p.shader = LinearGradient::new(Point::from_xy(from.0, from.1), Point::from_xy(to.0, to.1), st, SpreadMode::Pad, Transform::identity())
                    .unwrap_or_else(|| Shader::SolidColor(stops[0].1.sk()));
            }
            Fill::Radial { center, radius, stops } => {
                let st = stops.iter().map(|&(t, c)| GradientStop::new(t, c.sk())).collect();
                let c = Point::from_xy(center.0, center.1);
                p.shader = RadialGradient::new(c, c, *radius, st, SpreadMode::Pad, Transform::identity())
                    .unwrap_or_else(|| Shader::SolidColor(stops[0].1.sk()));
            }
        }
        p
    }

    pub fn clear(&mut self, c: C) { self.pm.fill(c.sk()); }

    pub fn fill(&mut self, path: &Path, f: impl Into<Fill>) {
        let p = self.paint(&f.into());
        let tf = self.tf();
        self.pm.fill_path(path, &p, FillRule::Winding, tf, None);
    }

    pub fn stroke(&mut self, path: &Path, f: impl Into<Fill>, width: f32) {
        let p = self.paint(&f.into());
        let st = Stroke { width, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Default::default() };
        let tf = self.tf();
        self.pm.stroke_path(path, &p, &st, tf, None);
    }

    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, f: impl Into<Fill>) {
        if let Some(r) = tiny_skia::Rect::from_xywh(x, y, w, h) {
            let p = self.paint(&f.into());
            let tf = self.tf();
            self.pm.fill_rect(r, &p, tf, None);
        }
    }

    /// Text with its top at `y` (the line's ascent starts there); returns its width.
    pub fn text(&mut self, x: f32, y: f32, s: &str, size: f32, w: Weight, c: C) -> f32 {
        let f = font(w).as_scaled(PxScale::from(size * self.s));
        let base = (y * self.s + f.ascent()).round();
        let mut pen = x * self.s;
        let mut prev = None;
        let (pw, ph) = (self.pm.width() as i32, self.pm.height() as i32);
        let px = self.pm.pixels_mut();
        for ch in s.chars() {
            let id = f.glyph_id(ch);
            if let Some(p) = prev { pen += f.kern(p, id); }
            let g = id.with_scale_and_position(f.scale(), ab_glyph::point(pen, base));
            pen += f.h_advance(id);
            prev = Some(id);
            let Some(o) = f.outline_glyph(g) else { continue };
            let b = o.px_bounds();
            o.draw(|gx, gy, cov| {
                let (x, y) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if x < 0 || y < 0 || x >= pw || y >= ph { return; }
                let a = (cov.clamp(0.0, 1.0) * c.3 as f32 / 255.0 * 255.0).round() as u32;
                if a == 0 { return; }
                let d = &mut px[(y * pw + x) as usize];
                let inv = 255 - a;
                let mix = |s: u8, d: u8| ((s as u32 * a + d as u32 * inv + 127) / 255) as u8;
                // Premultiplied: source is c*a, destination scaled by (1-a).
                let (r, g, bl, al) = (mix(c.0, 0) as u32, mix(c.1, 0) as u32, mix(c.2, 0) as u32, a);
                let dr = (d.red() as u32 * inv + 127) / 255 + r;
                let dg = (d.green() as u32 * inv + 127) / 255 + g;
                let db = (d.blue() as u32 * inv + 127) / 255 + bl;
                let da = (d.alpha() as u32 * inv + 127) / 255 + al;
                let da = da.min(255);
                *d = PremultipliedColorU8::from_rgba(dr.min(da) as u8, dg.min(da) as u8, db.min(da) as u8, da as u8).unwrap_or(*d);
            });
        }
        pen / self.s - x
    }

    /// Text centred in a box.
    pub fn text_centered(&mut self, x: f32, y: f32, w: f32, h: f32, s: &str, size: f32, wt: Weight, c: C) {
        let tw = text_width(s, size, wt);
        let lh = line_height(size, wt);
        self.text(x + (w - tw) / 2.0, y + (h - lh) / 2.0, s, size, wt, c);
    }

    /// The pixels as 0xAARRGGBB, straight alpha (what the compositor's layers hold).
    pub fn finish(&self) -> Vec<u32> {
        self.pm.pixels().iter().map(|p| {
            let a = p.alpha() as u32;
            if a == 0 { return 0; }
            let un = |v: u8| ((v as u32 * 255 + a / 2) / a).min(255);
            a << 24 | un(p.red()) << 16 | un(p.green()) << 8 | un(p.blue())
        }).collect()
    }

    /// An app's own icon, fitted into the `size` square at (x, y).
    pub fn image(&mut self, img: &super::appicon::Image, x: f32, y: f32, size: f32) {
        let (dx, dy, d) = ((x * self.s).round() as i32, (y * self.s).round() as i32, (size * self.s).round() as u32);
        img.draw(&mut self.pm, dx, dy, d);
    }

    /// A picture (`pm`, device pixels) filling the rounded rectangle (x, y, w, h), its
    /// pixels 1:1 when `pm` is the rectangle's device size.
    pub fn picture(&mut self, pm: &Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32) {
        let (sx, sy) = (w * self.s / pm.width() as f32, h * self.s / pm.height() as f32);
        let shader = tiny_skia::Pattern::new(pm.as_ref(), SpreadMode::Pad, tiny_skia::FilterQuality::Bilinear, 1.0,
            Transform::from_row(sx / self.s, 0.0, 0.0, sy / self.s, x, y));
        let p = Paint { shader, anti_alias: true, ..Default::default() };
        let tf = self.tf();
        self.pm.fill_path(&rrect(x, y, w, h, r), &p, FillRule::Winding, tf, None);
    }

    /// Device size.
    pub fn size(&self) -> (i32, i32) { (self.pm.width() as i32, self.pm.height() as i32) }
}

/// Draw text into an opaque 0x00RRGGBB buffer (window title bars), blending by coverage;
/// `clip` in buffer pixels. Returns the width drawn.
#[allow(clippy::too_many_arguments)]
pub fn text_into(px: &mut [u32], stride: usize, clip: gfx::Rect, x: f32, y: f32, s: &str, size: f32, w: Weight, c: C) -> f32 {
    let f = font(w).as_scaled(PxScale::from(size));
    let base = (y + f.ascent()).round();
    let mut pen = x;
    let mut prev = None;
    for ch in s.chars() {
        let id = f.glyph_id(ch);
        if let Some(p) = prev { pen += f.kern(p, id); }
        let g = id.with_scale_and_position(f.scale(), ab_glyph::point(pen, base));
        pen += f.h_advance(id);
        prev = Some(id);
        let Some(o) = f.outline_glyph(g) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, cov| {
            let (x, y) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
            if !clip.contains(x, y) { return; }
            let a = (cov.clamp(0.0, 1.0) * c.3 as f32).round() as u32;
            if a == 0 { return; }
            let d = &mut px[y as usize * stride + x as usize];
            let mix = |s: u8, sh: u32| (s as u32 * a + ((*d >> sh) & 0xFF) * (255 - a) + 127) / 255;
            *d = mix(c.0, 16) << 16 | mix(c.1, 8) << 8 | mix(c.2, 0);
        });
    }
    pen - x
}
