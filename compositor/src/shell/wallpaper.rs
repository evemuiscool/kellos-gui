//! Wallpapers: a built-in one (a sky over layered ridges, drawn: dusk, dawn, midnight),
//! or a picture (PNG, JPEG) scaled to cover the screen. The choice is kept in
//! ~/.config/kellos/wallpaper (the picture's path, or "builtin:NAME").
use super::image;
use super::paint::{circle, poly, rgb, rgba, vgrad, Fill, Painter, C};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// What is on the desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice { Builtin(usize), File(PathBuf) }

impl Choice {
    pub const DEFAULT: Choice = Choice::Builtin(0);

    /// What the picker calls it.
    pub fn name(&self) -> String {
        match self {
            Choice::Builtin(n) => format!("Kellos {}", THEMES[*n].name),
            Choice::File(p) => p.file_stem().map(|s| s.to_string_lossy().replace(['_', '-'], " ")).unwrap_or_default(),
        }
    }

    /// "builtin:NAME" (or "default"), else a picture's path: as saved, or `--wallpaper`.
    pub fn parse(s: &str) -> Choice {
        let s = s.trim();
        if s.is_empty() || s == "default" { return Choice::DEFAULT; }
        if let Some(n) = s.strip_prefix("builtin:") {
            return Choice::Builtin(THEMES.iter().position(|t| t.name.eq_ignore_ascii_case(n)).unwrap_or(0));
        }
        Choice::File(PathBuf::from(s))
    }

    fn text(&self) -> String {
        match self {
            Choice::Builtin(n) => format!("builtin:{}", THEMES[*n].name.to_lowercase()),
            Choice::File(f) => f.to_string_lossy().into_owned(),
        }
    }
}

/// Where pictures are looked for (and the user's own: ~/Pictures/Wallpapers,
/// ~/.local/share/backgrounds).
const DIRS: [&str; 3] = ["/usr/share/backgrounds", "/usr/share/wallpapers", "/usr/local/share/backgrounds"];
/// The most the picker offers.
const MAX_LIST: usize = 300;

fn home() -> Option<PathBuf> { std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) }

fn config() -> Option<PathBuf> {
    // Tests choose wallpapers too: not into the real config.
    if cfg!(test) { return Some(std::env::temp_dir().join(format!("kellos-wallpaper-test-{}", std::process::id()))); }
    home().map(|h| h.join(".config/kellos/wallpaper"))
}

/// The saved choice (the built-in one when none, or its picture has gone).
pub fn saved() -> Choice {
    let c = config().and_then(|p| std::fs::read_to_string(p).ok()).map_or(Choice::DEFAULT, |s| Choice::parse(&s));
    match c { Choice::File(ref p) if !p.is_file() => Choice::DEFAULT, c => c }
}

pub fn save(c: &Choice) {
    let Some(p) = config() else { return };
    let text = c.text();
    if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
    if let Err(e) = std::fs::write(&p, text + "\n") { eprintln!("compositor: saving the wallpaper: {}: {}", p.display(), e); }
}

/// The choices: the built-in ones, then the pictures found (by name).
pub fn list() -> Vec<Choice> {
    let mut dirs: Vec<PathBuf> = DIRS.iter().map(PathBuf::from).collect();
    if let Some(h) = home() { dirs.extend([h.join("Pictures/Wallpapers"), h.join(".local/share/backgrounds")]); }
    let mut found = Vec::new();
    for d in &dirs { scan(d, 3, &mut found); }
    found.sort_by_key(|p| (p.file_name().map(|n| n.to_string_lossy().to_lowercase()), p.clone()));
    found.dedup();
    found.truncate(MAX_LIST);
    (0..THEMES.len()).map(Choice::Builtin).chain(found.into_iter().map(Choice::File)).collect()
}

fn scan(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() && depth > 0 && !e.file_name().to_string_lossy().starts_with('.') {
            scan(&p, depth - 1, out);
        } else if (t.is_file() || t.is_symlink()) && is_picture(&p) && out.len() < 4 * MAX_LIST {
            out.push(p);
        }
    }
}

fn is_picture(p: &Path) -> bool {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).is_some_and(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg"))
}

/// The wallpaper at w x h pixels (0x00RRGGBB): a picture covers it, keeping its shape.
pub fn render(c: &Choice, w: i32, h: i32) -> Result<Vec<u32>, String> {
    match c {
        Choice::Builtin(n) => Ok(draw(&THEMES[*n], w, h)),
        Choice::File(p) => {
            let img = image::decode(p).map_err(|e| format!("{}: {}", p.display(), e))?;
            Ok(img.cover(w as u32, h as u32).into_iter().map(|[r, g, b, _]| (r as u32) << 16 | (g as u32) << 8 | b as u32).collect())
        }
    }
}

/// Thumbnails of `choices` (w x h, 0x00RRGGBB), made on another thread: each arrives
/// as (index, pixels), none for a picture that can't be read.
pub fn thumbnails(choices: Vec<Choice>, w: i32, h: i32) -> mpsc::Receiver<(usize, Option<Vec<u32>>)> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("thumbnails".into()).spawn(move || {
        for (i, c) in choices.iter().enumerate() {
            let t = render(c, w, h).map_err(|e| eprintln!("compositor: wallpaper {}", e)).ok();
            if tx.send((i, t)).is_err() { return; }
        }
    }).expect("thumbnail thread");
    rx
}

/// A built-in wallpaper's colours.
pub struct Theme {
    name: &'static str,
    /// Top to horizon.
    sky: [C; 4],
    /// How bright the stars are (0: none).
    stars: f32,
    /// The moon or sun: where (fractions of the screen), its size (of the height),
    /// colour, glow.
    body: (f32, f32, f32, C, C),
    /// Back to front: top and bottom colours.
    ridges: [[C; 2]; 4],
}

pub const THEMES: [Theme; 3] = [
    Theme { name: "Dusk",
        sky: [rgb(0x0B, 0x10, 0x24), rgb(0x24, 0x2A, 0x58), rgb(0x6A, 0x4A, 0x78), rgb(0xE8, 0x8A, 0x5E)], stars: 1.0,
        body: (0.78, 0.30, 0.035, rgb(0xFF, 0xE9, 0xCF), rgb(0xFF, 0xD9, 0xB0)),
        ridges: [[rgb(0x5B, 0x3F, 0x6E), rgb(0x3A, 0x2C, 0x52)], [rgb(0x3D, 0x2D, 0x55), rgb(0x27, 0x21, 0x40)],
                 [rgb(0x25, 0x20, 0x3E), rgb(0x18, 0x16, 0x2C)], [rgb(0x14, 0x13, 0x24), rgb(0x0C, 0x0B, 0x16)]] },
    Theme { name: "Dawn",
        sky: [rgb(0x3A, 0x5A, 0x8C), rgb(0x8C, 0x9C, 0xC4), rgb(0xF2, 0xB8, 0xA8), rgb(0xFF, 0xD8, 0x9A)], stars: 0.0,
        body: (0.30, 0.52, 0.05, rgb(0xFF, 0xF6, 0xE0), rgb(0xFF, 0xE0, 0xA0)),
        ridges: [[rgb(0xC0, 0x8C, 0x9C), rgb(0xA0, 0x78, 0x90)], [rgb(0x8A, 0x64, 0x80), rgb(0x6E, 0x52, 0x6E)],
                 [rgb(0x5A, 0x42, 0x5E), rgb(0x44, 0x32, 0x4C)], [rgb(0x2E, 0x22, 0x36), rgb(0x1E, 0x16, 0x24)]] },
    Theme { name: "Midnight",
        sky: [rgb(0x02, 0x04, 0x0C), rgb(0x06, 0x0E, 0x22), rgb(0x0E, 0x22, 0x3E), rgb(0x1E, 0x4A, 0x66)], stars: 1.4,
        body: (0.20, 0.22, 0.028, rgb(0xE8, 0xF0, 0xFF), rgb(0xB0, 0xD0, 0xFF)),
        ridges: [[rgb(0x12, 0x2C, 0x44), rgb(0x0C, 0x20, 0x34)], [rgb(0x0A, 0x1C, 0x2E), rgb(0x08, 0x14, 0x24)],
                 [rgb(0x06, 0x10, 0x1C), rgb(0x04, 0x0A, 0x14)], [rgb(0x02, 0x06, 0x0C), rgb(0x01, 0x03, 0x06)]] },
];

/// Built-in wallpaper `t`, w x h pixels, 0x00RRGGBB.
pub fn draw(t: &Theme, w: i32, h: i32) -> Vec<u32> {
    let mut p = Painter::new(w, h, 1);
    let (fw, fh) = (w as f32, h as f32);
    p.rect(0.0, 0.0, fw, fh, vgrad(0.0, fh * 0.78, &[(0.0, t.sky[0]), (0.45, t.sky[1]), (0.78, t.sky[2]), (1.0, t.sky[3])]));
    // Stars: a fixed pseudo-random sky, thinning out towards the horizon.
    let mut seed = 0x2545F491u32;
    let mut rnd = || { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed as f32 / u32::MAX as f32 };
    // The same sky at any resolution: sizes as at 1080 lines.
    let k = (fh / 1080.0).max(0.1);
    let n = if t.stars > 0.0 { (w as f32 * h as f32 / (9000.0 * k * k)) as usize } else { 0 };
    for _ in 0..n {
        let (x, v) = (rnd() * fw, rnd());
        let y = v * v * fh * 0.55;
        let a = ((1.0 - y / (fh * 0.55)) * 220.0 * t.stars * (0.35 + 0.65 * rnd())).min(255.0) as u8;
        let r = (0.5 + rnd() * rnd() * 1.4) * k;
        p.fill(&circle(x, y, r), rgba(0xFF, 0xF4, 0xE0, a));
    }
    // A low moon (or sun) with a soft glow.
    let (bx, by, bs, col, g) = t.body;
    let (mx, my, mr) = (fw * bx, fh * by, fh * bs);
    let glow = mr * 4.5;
    p.fill(&circle(mx, my, glow), Fill::Radial { center: (mx, my), radius: glow, stops: vec![
        (0.0, g.with_alpha(70)), (0.25, g.with_alpha(28)), (1.0, g.with_alpha(0)),
    ] });
    p.fill(&circle(mx, my, mr), col);
    // Ridges, back to front, each darker and lower.
    let ridges: [(f32, f32, [C; 2], u32); 4] = [
        (0.58, 0.07, t.ridges[0], 11), (0.66, 0.06, t.ridges[1], 23), (0.75, 0.05, t.ridges[2], 37), (0.86, 0.04, t.ridges[3], 53),
    ];
    for (base, amp, cols, k) in ridges {
        let k = k as f32;
        let steps = 160;
        let mut pts: Vec<(f32, f32)> = (0..=steps).map(|i| {
            let x = fw * i as f32 / steps as f32;
            let t = x / fw;
            let y = (t * (3.1 + k * 0.01) * std::f32::consts::TAU + k).sin() * 0.55
                + (t * (7.3 + k * 0.03) * std::f32::consts::TAU + k * 1.7).sin() * 0.3
                + (t * (17.0 + k * 0.05) * std::f32::consts::TAU + k * 0.3).sin() * 0.15;
            (x, fh * (base - amp * y))
        }).collect();
        pts.push((fw, fh));
        pts.push((0.0, fh));
        let top = fh * (base - amp);
        p.fill(&poly(&pts), vgrad(top, fh, &[(0.0, cols[0]), (1.0, cols[1])]));
    }
    p.finish().into_iter().map(|px| px & 0xFF_FFFF).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_and_rendering() {
        assert_eq!(Choice::parse("default\n"), Choice::DEFAULT);
        assert_eq!(Choice::parse("builtin:midnight"), Choice::Builtin(2));
        assert_eq!(Choice::parse(&Choice::Builtin(1).text()), Choice::Builtin(1));
        assert_eq!(Choice::parse("/a/b/night_sky-2.png").name(), "night sky 2");
        assert_eq!(list()[..3], [Choice::Builtin(0), Choice::Builtin(1), Choice::Builtin(2)]);
        assert!(list().iter().skip(3).all(|c| matches!(c, Choice::File(p) if is_picture(p))));
        assert_eq!(render(&Choice::DEFAULT, 64, 36).unwrap().len(), 64 * 36);
        assert!(render(&Choice::File("/nonexistent.png".into()), 8, 8).is_err());
        let rx = thumbnails(vec![Choice::DEFAULT, Choice::File("/nonexistent.jpg".into())], 16, 9);
        let mut got: Vec<(usize, bool)> = rx.iter().map(|(i, t)| (i, t.is_some_and(|t| t.len() == 16 * 9))).collect();
        got.sort();
        assert_eq!(got, vec![(0, true), (1, false)]);
    }
}
