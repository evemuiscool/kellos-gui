//! App and status icons, drawn as vectors (so they are sharp at any scale). Kellos's
//! own designs: a generic globe for the web browser, not anyone's logo.
use super::paint::{circle, line, poly, rgb, rgba, rrect, vgrad, Fill, Painter, C};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Icon { Library, Terminal, Files, Editor, Browser, Installer, Demo, Wallpaper, Generic(char, u32), /** An app's own icon: index into the loaded images. */ Image(usize) }

impl Icon {
    /// The drawn icon for an app id (the executable's name) and label, for apps
    /// without one of their own.
    pub fn for_app(id: &str, label: &str) -> Icon {
        match id {
            "term" => Icon::Terminal,
            "files" => Icon::Files,
            "edit" => Icon::Editor,
            "firefox" => Icon::Browser,
            "installer" => Icon::Installer,
            "demo" => Icon::Demo,
            "wallpaper" => Icon::Wallpaper,
            _ => generic(label),
        }
    }
}

/// A letter on a colour picked from the name.
pub fn generic(label: &str) -> Icon {
    let ch = label.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_ascii_uppercase();
    let h = label.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    Icon::Generic(ch, h)
}

const PALETTE: [C; 6] = [rgb(0xE0, 0x6C, 0x4F), rgb(0x4F, 0x9D, 0xE0), rgb(0x5C, 0xB8, 0x7A), rgb(0xB0, 0x7C, 0xE0), rgb(0xE0, 0xB0, 0x4F), rgb(0x4F, 0xC4, 0xC4)];

/// Draw `icon` filling the square at (x, y), `size` wide (`images`: apps' own icons).
pub fn draw(p: &mut Painter, images: &[super::appicon::Image], icon: Icon, x: f32, y: f32, size: f32) {
    let u = size / 48.0; // designed on a 48-unit grid
    let at = |a: f32, b: f32| (x + a * u, y + b * u);
    match icon {
        Icon::Image(i) => {
            // A little inset: own icons fill their whole square, the drawn ones don't.
            if let Some(img) = images.get(i) { p.image(img, x + 2.0 * u, y + 2.0 * u, size - 4.0 * u); }
        }
        Icon::Library => {
            let cols = [rgb(0xF0, 0x95, 0x5A), rgb(0x5C, 0xB8, 0x7A), rgb(0x4F, 0x9D, 0xE0), rgb(0xE0, 0xB0, 0x4F), rgb(0xB0, 0x7C, 0xE0),
                rgb(0xE0, 0x6C, 0x4F), rgb(0x4F, 0xC4, 0xC4), rgb(0xEC, 0xEF, 0xF4), rgb(0x8F, 0xB0, 0xE8)];
            for (i, c) in cols.iter().enumerate() {
                let (cx, cy) = at(6.0 + (i % 3) as f32 * 13.0, 6.0 + (i / 3) as f32 * 13.0);
                p.fill(&rrect(cx, cy, 10.0 * u, 10.0 * u, 3.0 * u), *c);
            }
        }
        Icon::Wallpaper => {
            // A framed landscape: sky, sun, two hills.
            let (bx, by) = at(4.0, 8.0);
            p.fill(&rrect(bx, by, 40.0 * u, 32.0 * u, 5.0 * u), rgb(0xEC, 0xEF, 0xF4));
            let (ix, iy) = at(7.0, 11.0);
            p.fill(&rrect(ix, iy, 34.0 * u, 26.0 * u, 3.0 * u), vgrad(iy, iy + 26.0 * u, &[(0.0, rgb(0x3A, 0x5A, 0x9C)), (1.0, rgb(0xE8, 0x9A, 0x70))]));
            let (sx, sy) = at(31.0, 18.0);
            p.fill(&circle(sx, sy, 3.5 * u), rgb(0xFF, 0xE9, 0xB0));
            p.fill(&poly(&[at(7.0, 37.0), at(7.0, 30.0), at(17.0, 21.0), at(28.0, 37.0)]), rgb(0x5B, 0x3F, 0x6E));
            p.fill(&poly(&[at(18.0, 37.0), at(29.0, 26.0), at(41.0, 33.0), at(41.0, 37.0)]), rgb(0x2E, 0x22, 0x46));
        }
        Icon::Terminal => {
            let (bx, by) = at(3.0, 6.0);
            p.fill(&rrect(bx, by, 42.0 * u, 36.0 * u, 6.0 * u), vgrad(by, by + 36.0 * u, &[(0.0, rgb(0x3A, 0x41, 0x50)), (1.0, rgb(0x23, 0x28, 0x31))]));
            p.fill(&rrect(bx + 2.0 * u, by + 2.0 * u, 38.0 * u, 32.0 * u, 4.5 * u), rgb(0x16, 0x19, 0x1F));
            p.stroke(&line(&[at(11.0, 17.0), at(18.0, 23.0), at(11.0, 29.0)]), rgb(0xF0, 0x95, 0x5A), 3.2 * u);
            p.stroke(&line(&[at(22.0, 31.0), at(33.0, 31.0)]), rgb(0xEC, 0xEF, 0xF4), 3.2 * u);
        }
        Icon::Files => {
            let (_, y0) = at(0.0, 8.0);
            p.fill(&poly(&[at(4.0, 10.0), at(17.0, 10.0), at(21.0, 14.0), at(44.0, 14.0), at(44.0, 40.0), at(4.0, 40.0)]), rgb(0xC9, 0x6E, 0x34));
            p.fill(&rrect(x + 4.0 * u, y + 10.0 * u, 13.0 * u, 6.0 * u, 2.0 * u), rgb(0xC9, 0x6E, 0x34));
            let (fx, fy) = at(4.0, 17.0);
            p.fill(&rrect(fx, fy, 40.0 * u, 24.0 * u, 3.5 * u), vgrad(fy, fy + 24.0 * u, &[(0.0, rgb(0xF6, 0xAE, 0x72)), (1.0, rgb(0xE8, 0x86, 0x4A))]));
            p.fill(&rrect(fx, fy, 40.0 * u, 2.0 * u, 1.0 * u), rgba(255, 255, 255, 70));
            let _ = y0;
        }
        Icon::Editor => {
            let (sx, sy) = at(9.0, 4.0);
            p.fill(&poly(&[at(9.0, 4.0), at(31.0, 4.0), at(39.0, 12.0), at(39.0, 44.0), at(9.0, 44.0)]), rgb(0xEE, 0xF1, 0xF5));
            p.fill(&poly(&[at(31.0, 4.0), at(39.0, 12.0), at(31.0, 12.0)]), rgb(0xC5, 0xCB, 0xD6));
            for (i, w) in [18.0, 22.0, 16.0, 20.0].iter().enumerate() {
                p.fill(&rrect(sx + 5.0 * u, sy + (14.0 + i as f32 * 6.0) * u, w * u, 2.4 * u, 1.2 * u), rgb(0x9A, 0xA3, 0xB5));
            }
            // A pencil across the corner.
            p.stroke(&line(&[at(25.0, 39.0), at(42.0, 22.0)]), rgb(0xF0, 0x95, 0x5A), 5.0 * u);
            p.fill(&poly(&[at(23.2, 37.2), at(26.8, 40.8), at(21.5, 42.5)]), rgb(0x3A, 0x41, 0x50));
        }
        Icon::Browser => {
            let (cx, cy) = at(24.0, 24.0);
            let r = 20.0 * u;
            p.fill(&circle(cx, cy, r), Fill::Linear { from: at(10.0, 6.0), to: at(38.0, 44.0), stops: vec![(0.0, rgb(0x6F, 0xB6, 0xF5)), (1.0, rgb(0x1F, 0x5B, 0xC4))] });
            let lc = rgba(255, 255, 255, 150);
            p.stroke(&circle(cx, cy, r - 0.8 * u), lc, 1.6 * u);
            p.stroke(&line(&[(cx - r, cy), (cx + r, cy)]), lc, 1.6 * u);
            p.stroke(&line(&[(cx, cy - r), (cx, cy + r)]), lc, 1.6 * u);
            for dy in [-10.5f32, 10.5] {
                let half = (r * r - (dy * u) * (dy * u)).sqrt();
                p.stroke(&line(&[(cx - half, cy + dy * u), (cx + half, cy + dy * u)]), lc, 1.4 * u);
            }
            // The meridian ellipse, as a polyline.
            let pts: Vec<(f32, f32)> = (0..=40).map(|i| {
                let t = i as f32 / 40.0 * std::f32::consts::TAU;
                (cx + 9.0 * u * t.cos(), cy + (r - 0.8 * u) * t.sin())
            }).collect();
            p.stroke(&line(&pts), lc, 1.6 * u);
        }
        Icon::Installer => {
            let (bx, by) = at(4.0, 4.0);
            p.fill(&rrect(bx, by, 40.0 * u, 40.0 * u, 9.0 * u), vgrad(by, by + 40.0 * u, &[(0.0, rgb(0x8E, 0x74, 0xF0)), (1.0, rgb(0x5B, 0x3F, 0xC9))]));
            let w = rgb(0xFF, 0xFF, 0xFF);
            p.stroke(&line(&[at(24.0, 11.0), at(24.0, 28.0)]), w, 3.6 * u);
            p.stroke(&line(&[at(16.5, 21.0), at(24.0, 28.5), at(31.5, 21.0)]), w, 3.6 * u);
            p.stroke(&line(&[at(13.0, 30.0), at(13.0, 36.0), at(35.0, 36.0), at(35.0, 30.0)]), w, 3.2 * u);
        }
        Icon::Demo => {
            let (bx, by) = at(4.0, 4.0);
            p.fill(&rrect(bx, by, 40.0 * u, 40.0 * u, 9.0 * u), rgb(0x2B, 0x31, 0x3C));
            let (cx, cy) = at(18.0, 19.0);
            p.fill(&circle(cx, cy, 8.0 * u), rgba(0xE0, 0x6C, 0x4F, 230));
            p.fill(&rrect(x + 21.0 * u, y + 13.0 * u, 15.0 * u, 15.0 * u, 2.5 * u), rgba(0x4F, 0x9D, 0xE0, 210));
            p.fill(&poly(&[at(14.0, 38.0), at(24.0, 22.0), at(34.0, 38.0)]), rgba(0x5C, 0xB8, 0x7A, 220));
        }
        Icon::Generic(ch, h) => {
            let (bx, by) = at(4.0, 4.0);
            let c = PALETTE[h as usize % PALETTE.len()];
            p.fill(&rrect(bx, by, 40.0 * u, 40.0 * u, 9.0 * u), c);
            let s = ch.to_string();
            p.text_centered(bx, by, 40.0 * u, 40.0 * u, &s, 22.0 * u, super::paint::Weight::Medium, rgb(255, 255, 255));
        }
    }
}

/// The power symbol, `size` wide, in `c`.
pub fn power(p: &mut Painter, x: f32, y: f32, size: f32, c: C) {
    let (cx, cy, r) = (x + size / 2.0, y + size / 2.0 + size * 0.04, size * 0.36);
    // An arc open at the top (-90° is up on screen): from -55° round to 235°.
    let pts: Vec<(f32, f32)> = (0..=36).map(|i| {
        let a = (-55.0f32 + i as f32 * 290.0 / 36.0).to_radians();
        (cx + r * a.cos(), cy + r * a.sin())
    }).collect();
    let w = size * 0.11;
    p.stroke(&line(&pts), c, w);
    p.stroke(&line(&[(cx, y + size * 0.08), (cx, cy - r * 0.15)]), c, w);
}

/// A magnifying glass (the search field).
pub fn search(p: &mut Painter, x: f32, y: f32, size: f32, c: C) {
    let r = size * 0.3;
    let (cx, cy) = (x + size * 0.42, y + size * 0.42);
    p.stroke(&circle(cx, cy, r), c, size * 0.12);
    p.stroke(&line(&[(cx + r * 0.75, cy + r * 0.75), (x + size * 0.88, y + size * 0.88)]), c, size * 0.14);
}
