//! The taskbar: a bar along the bottom of the screen with the launcher ("Apps", which
//! opens a menu of programs), a button per window, and a clock.
//!
//! It is drawn here and stacked by `Comp` above the windows (and the menu above it),
//! as layers like any window surface. `Comp` owns the policy (what a click on a window's
//! button does, minimising, focus); this file only lays things out and paints them.
use gfx::{rgb, Canvas, Color, Rect};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PANEL_H: i32 = 32;

const BAR: Color = rgb(0x22, 0x27, 0x30);
const BAR_EDGE: Color = rgb(0x3B, 0x42, 0x52);
const BUTTON: Color = rgb(0x30, 0x36, 0x42);
const BUTTON_HOVER: Color = rgb(0x3B, 0x42, 0x52);
const BUTTON_FOCUSED: Color = rgb(0x4C, 0x56, 0x6A);
const ACCENT: Color = rgb(0xF0, 0x95, 0x5A);
const TEXT: Color = rgb(0xEC, 0xEF, 0xF4);
const TEXT_DIM: Color = rgb(0x9A, 0xA3, 0xB5);
const MENU_BG: Color = rgb(0x2B, 0x31, 0x3C);
const MENU_EDGE: Color = rgb(0x4C, 0x56, 0x6A);
const WARN: Color = rgb(0xFF, 0xB8, 0x6C);

const LAUNCHER: Rect = Rect::new(4, 4, 56, PANEL_H - 8);
const TASK_MAX_W: i32 = 220;
const TASK_GAP: i32 = 4;
const MENU_W: i32 = 240;
const ENTRY_H: i32 = 28;

/// A program the launcher menu offers.
#[derive(Clone, Debug, Default)]
pub struct App {
    pub label: String,
    pub argv: Vec<String>,
    /// Ask first: the first click shows this instead of the label, the second runs it.
    pub confirm: Option<String>,
    /// A line above this entry (the power entries).
    pub sep: bool,
}

/// A window as the taskbar shows it.
pub struct Task { pub key: (usize, u32), pub title: String, pub focused: bool, pub minimized: bool }

/// What a point on the taskbar or the open menu is over.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Item { Bar, Launcher, Task((usize, u32)), Clock, Menu, Entry(usize) }

/// A layer of pixels on screen (the bar, the menu).
pub struct Surface {
    pub layer: u64,
    pub rect: Rect,
    pub px: Vec<u32>,
    /// Changed since the last scene (surface coordinates).
    pub dirty: Vec<Rect>,
}

impl Surface {
    fn new(layer: u64, rect: Rect) -> Surface {
        Surface { layer, rect, px: vec![0; (rect.w * rect.h) as usize], dirty: vec![Rect::new(0, 0, rect.w, rect.h)] }
    }
    fn canvas(&mut self) -> Canvas<'_> { Canvas::new(&mut self.px, self.rect.w, self.rect.h, self.rect.w as usize) }
}

pub struct Panel {
    pub bar: Surface,
    /// The launcher menu, while it is open.
    pub menu: Option<Surface>,
    menu_layer: u64,
    pub apps: Vec<App>,
    /// Each task button's rect on screen, as last drawn.
    buttons: Vec<((usize, u32), Rect)>,
    clock_rect: Rect,
    clock: String,
    pub hover: Option<Item>,
    /// The entry clicked once that wants a second click (`App::confirm`).
    pub armed: Option<usize>,
}

impl Panel {
    pub fn new(screen_w: i32, screen_h: i32, bar_layer: u64, menu_layer: u64) -> Panel {
        Panel {
            bar: Surface::new(bar_layer, Rect::new(0, screen_h - PANEL_H, screen_w, PANEL_H)),
            menu: None, menu_layer, apps: Vec::new(), buttons: Vec::new(), clock_rect: Rect::default(),
            clock: clock_text(SystemTime::now()), hover: None, armed: None,
        }
    }

    pub fn menu_open(&self) -> bool { self.menu.is_some() }

    /// Where window `key`'s button is on screen.
    pub fn button(&self, key: (usize, u32)) -> Option<Rect> {
        self.buttons.iter().find(|(k, _)| *k == key).map(|&(_, r)| r)
    }

    /// The launcher button and menu entry n, on screen (the menu must be open).
    pub fn launcher(&self) -> Rect { LAUNCHER.offset(self.bar.rect.x, self.bar.rect.y) }
    pub fn entry(&self, n: usize) -> Option<Rect> {
        let m = self.menu.as_ref()?;
        Some(Rect::new(m.rect.x + 4, m.rect.y + 4 + n as i32 * ENTRY_H, m.rect.w - 8, ENTRY_H))
    }

    /// What (x, y) (screen) is over, if it is the taskbar or the open menu.
    pub fn hit(&self, x: i32, y: i32) -> Option<Item> {
        if let Some(m) = &self.menu {
            if m.rect.contains(x, y) {
                let i = (y - m.rect.y - 4).div_euclid(ENTRY_H);
                return Some(if (0..self.apps.len() as i32).contains(&i) && x >= m.rect.x + 4 && x < m.rect.right() - 4 {
                    Item::Entry(i as usize)
                } else { Item::Menu });
            }
        }
        let b = self.bar.rect;
        if !b.contains(x, y) { return None; }
        if LAUNCHER.offset(b.x, b.y).contains(x, y) { return Some(Item::Launcher); }
        if let Some(&(key, _)) = self.buttons.iter().find(|(_, r)| r.contains(x, y)) { return Some(Item::Task(key)); }
        if self.clock_rect.offset(b.x, b.y).contains(x, y) { return Some(Item::Clock); }
        Some(Item::Bar)
    }

    /// Repaint the bar for these windows (in taskbar order). Returns the screen rect to
    /// damage.
    pub fn draw(&mut self, tasks: &[Task]) -> Rect {
        let (w, h) = (self.bar.rect.w, self.bar.rect.h);
        let hover = self.hover;
        let menu_open = self.menu.is_some();
        let clock = self.clock.clone();
        let font = gfx::font();
        let clock_w = font.text_width(&clock) + 16;
        self.clock_rect = Rect::new(w - clock_w - 4, 4, clock_w, h - 8);
        let bar_rect = self.bar.rect;

        // Task buttons share what is between the launcher and the clock.
        let x0 = LAUNCHER.right() + 8;
        let avail = self.clock_rect.x - 8 - x0;
        let n = tasks.len() as i32;
        let bw = if n == 0 { 0 } else { ((avail + TASK_GAP) / n - TASK_GAP).min(TASK_MAX_W) };
        self.buttons = tasks.iter().enumerate()
            .map(|(i, t)| (t.key, Rect::new(x0 + i as i32 * (bw + TASK_GAP), 4, bw, h - 8).offset(bar_rect.x, bar_rect.y)))
            .collect();
        let buttons = self.buttons.clone();

        let mut c = self.bar.canvas();
        c.fill(Rect::new(0, 0, w, h), BAR);
        c.fill(Rect::new(0, 0, w, 1), BAR_EDGE);

        // Launcher: "Apps".
        let l = LAUNCHER;
        let lbg = if menu_open { BUTTON_FOCUSED } else if hover == Some(Item::Launcher) { BUTTON_HOVER } else { BAR };
        c.fill(l, lbg);
        c.text(l.x + (l.w - font.text_width("Apps")) / 2, l.y + (l.h - 16) / 2, "Apps", TEXT);

        for (t, (_, r)) in tasks.iter().zip(&buttons) {
            if r.w < 24 { break; }
            let r = r.offset(-bar_rect.x, -bar_rect.y);
            let hovered = hover == Some(Item::Task(t.key));
            let bg = if t.focused { BUTTON_FOCUSED } else if hovered { BUTTON_HOVER } else if t.minimized { BAR } else { BUTTON };
            c.fill(r, bg);
            if t.minimized { c.outline(r, BUTTON); }
            if t.focused { c.fill(Rect::new(r.x, r.bottom() - 2, r.w, 2), ACCENT); }
            let max_chars = ((r.w - 16) / font.width).max(0) as usize;
            let title = ellipsize(&t.title, max_chars);
            c.text(r.x + 8, r.y + (r.h - 16) / 2, &title, if t.minimized { TEXT_DIM } else { TEXT });
        }

        let cr = self.clock_rect;
        c.text(cr.x + 8, cr.y + (cr.h - 16) / 2, &clock, TEXT);
        self.bar.dirty = vec![Rect::new(0, 0, w, h)];
        bar_rect
    }

    /// Open the launcher menu above the launcher. Returns the screen rect to damage.
    pub fn open_menu(&mut self) -> Rect {
        let h = self.apps.len().max(1) as i32 * ENTRY_H + 8;
        let r = Rect::new(LAUNCHER.x, self.bar.rect.y - h - 4, MENU_W, h);
        self.menu = Some(Surface::new(self.menu_layer, r));
        self.draw_menu();
        r
    }

    /// Close the menu; returns the rect it covered.
    pub fn close_menu(&mut self) -> Option<Rect> {
        self.armed = None;
        self.menu.take().map(|m| m.rect)
    }

    /// Repaint the open menu (after a hover change). Returns its rect.
    pub fn draw_menu(&mut self) -> Option<Rect> {
        let hover = self.hover;
        let armed = self.armed;
        let apps = self.apps.clone();
        let m = self.menu.as_mut()?;
        let (w, h) = (m.rect.w, m.rect.h);
        let mut c = m.canvas();
        c.fill(Rect::new(0, 0, w, h), MENU_BG);
        c.outline(Rect::new(0, 0, w, h), MENU_EDGE);
        if apps.is_empty() {
            c.text(12, 4 + (ENTRY_H - 16) / 2, "(no programs)", TEXT_DIM);
        }
        for (i, a) in apps.iter().enumerate() {
            let r = Rect::new(4, 4 + i as i32 * ENTRY_H, w - 8, ENTRY_H);
            if hover == Some(Item::Entry(i)) {
                c.fill(r, BUTTON_FOCUSED);
                c.fill(Rect::new(r.x, r.y + 4, 2, r.h - 8), ACCENT);
            }
            if a.sep { c.fill(Rect::new(r.x + 4, r.y, r.w - 8, 1), MENU_EDGE); }
            match (&a.confirm, armed == Some(i)) {
                (Some(q), true) => c.text(r.x + 12, r.y + (ENTRY_H - 16) / 2, q, WARN),
                _ => c.text(r.x + 12, r.y + (ENTRY_H - 16) / 2, &a.label, TEXT),
            };
        }
        m.dirty = vec![Rect::new(0, 0, w, h)];
        Some(m.rect)
    }

    /// The clock's text changed (a new minute): returns true, and the bar needs a redraw.
    pub fn tick(&mut self) -> bool {
        let t = clock_text(SystemTime::now());
        if t == self.clock { return false; }
        self.clock = t;
        true
    }

    /// Until the clock next changes.
    pub fn next_tick(&self) -> Duration {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        Duration::from_millis(60_000 - ms % 60_000 + 5)
    }
}

/// "Fri 11 Dec  21:30", UTC (rust-os has no time zones yet).
pub fn clock_text(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (hh, mm) = (secs % 86_400 / 3600, secs % 3600 / 60);
    const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]; // 1970-01-01 was a Thursday
    const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (_, m, d) = civil(days);
    format!("{} {} {}  {:02}:{:02}", WD[days.rem_euclid(7) as usize], d, MON[m as usize - 1], hh, mm)
}

/// Days since 1970-01-01 -> (year, month 1-12, day 1-31) (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// At most `max` characters, "..." at the end if cut.
fn ellipsize(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max { return s.to_string(); }
    if max <= 3 { return s.chars().take(max).collect(); }
    s.chars().take(max - 3).chain("...".chars()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_text_is_utc_date_and_time() {
        // 2026-12-11 21:30:15 UTC, a Friday.
        let t = UNIX_EPOCH + Duration::from_secs(1_797_024_615);
        assert_eq!(clock_text(t), "Fri 11 Dec  21:30");
        assert_eq!(clock_text(UNIX_EPOCH), "Thu 1 Jan  00:00");
        // A leap day.
        assert_eq!(clock_text(UNIX_EPOCH + Duration::from_secs(1_709_164_800)), "Thu 29 Feb  00:00");
    }

    #[test]
    fn ellipsize_cuts_long_titles() {
        assert_eq!(ellipsize("bash", 10), "bash");
        assert_eq!(ellipsize("root@rust-os: /home", 10), "root@ru...");
    }
}
