//! The desktop shell: a bar across the top (Applications, the clock, the power menu), a
//! dock floating at the bottom (the app library, pinned apps, open windows), and the
//! app library (a searchable grid of every app) over the middle of the screen, and the
//! wallpaper picker (thumbnails of the built-in wallpapers and the pictures found).
//!
//! Each piece is a layer (`Surface`) that `Comp` stacks above the windows. They are
//! drawn here with anti-aliased shapes and TrueType text, `s` device pixels per desktop
//! pixel: on a 4K monitor showing a 1920x1080 desktop they are drawn at 4K, so text
//! stays sharp while windows are scaled up. `Comp` owns the policy (what a click on an
//! app in the dock does to its windows, focus); this module lays out and paints.
pub mod appicon;
pub mod icons;
pub mod image;
pub mod paint;
pub mod wallpaper;

use gfx::Rect;
use icons::Icon;
use paint::{rgb, rgba, rrect, Painter, Weight, C};
use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The top bar's height.
pub const TOP_H: i32 = 32;
const DOCK_ICON: i32 = 44;
const DOCK_PAD: i32 = 8;
const DOCK_CELL: i32 = 56;
const DOCK_H: i32 = DOCK_ICON + 2 * DOCK_PAD + 4;
const DOCK_MARGIN: i32 = 6;
const DOCK_SEP: i32 = 14;
/// What the dock keeps free at the bottom of the screen (windows stay above it).
pub const DOCK_RESERVE: i32 = DOCK_H + 2 * DOCK_MARGIN;
const LIB_CELL: i32 = 136;
const LIB_ICON: i32 = 64;
const POPUP_W: i32 = 220;
const POPUP_ENTRY: i32 = 34;
/// The wallpaper picker's thumbnails, and the cell each sits in.
const THUMB_W: i32 = 208;
const THUMB_H: i32 = 117;
const WALL_CELL_W: i32 = 232;
const WALL_CELL_H: i32 = 164;
/// Above the picker's grid.
const WALL_HEAD: i32 = 72;

const BAR_BG: C = rgb(0x12, 0x12, 0x15);
const TEXT: C = rgb(0xEC, 0xEC, 0xEF);
const TEXT_DIM: C = rgb(0x9C, 0xA0, 0xA8);
const HOVER: C = rgba(255, 255, 255, 28);
const ACTIVE: C = rgba(255, 255, 255, 44);
const ACCENT: C = rgb(0xF0, 0x95, 0x5A);
const PANEL_BG: C = rgb(0x1B, 0x1B, 0x1F);
/// The dock lets a little of the wallpaper through.
const DOCK_BG: C = rgba(0x1B, 0x1B, 0x1F, 235);
const EDGE: C = rgba(255, 255, 255, 22);
const FIELD: C = rgb(0x26, 0x26, 0x2B);
const TIP_BG: C = rgba(0x2A, 0x2A, 0x30, 250);
const WARN: C = rgb(0xFF, 0xB8, 0x6C);

/// A program the shell can start.
#[derive(Clone, Debug, Default)]
pub struct App {
    /// The executable's name ("term"): picks the icon, and the windows that are its.
    pub id: String,
    pub label: String,
    pub argv: Vec<String>,
    /// Ask first: the first click shows this instead of the label, the second runs it.
    pub confirm: Option<String>,
}

/// A window as the shell shows it.
#[derive(Clone, Debug)]
pub struct Task {
    pub key: (usize, u32),
    pub title: String,
    /// The name its client said hello with.
    pub client: String,
    pub focused: bool,
}

/// What a point on the shell is over.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Item { Top, Apps, Power, Dock, DockItem(usize), Library, Search, LibEntry(usize), Popup, PopupEntry(usize), Walls, WallEntry(usize) }

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DockKind { Library, App(usize), Window((usize, u32)) }

pub struct DockItem {
    pub kind: DockKind,
    pub label: String,
    icon: Icon,
    /// Its windows, oldest first.
    pub windows: Vec<(usize, u32)>,
    focused: bool,
    /// On screen.
    pub rect: Rect,
}

/// A layer of pixels on screen: `rect` in desktop pixels, `px` is `s` times larger
/// each way, 0xAARRGGBB with straight alpha.
pub struct Surface {
    pub layer: u64,
    pub rect: Rect,
    pub s: i32,
    pub px: Vec<u32>,
    /// Changed since the last scene (texture pixels).
    pub dirty: Vec<Rect>,
}

impl Surface {
    fn new(layer: u64, rect: Rect, p: &Painter) -> Surface {
        let (w, h) = p.size();
        Surface { layer, rect, s: p.s as i32, px: p.finish(), dirty: vec![Rect::new(0, 0, w, h)] }
    }
    pub fn tex(&self) -> (i32, i32) { (self.rect.w * self.s, self.rect.h * self.s) }
}

/// Layers, bottom to top.
const L_TOP: u64 = 0;
const L_DOCK: u64 = 1;
const L_LIB: u64 = 2;
const L_WALLS: u64 = 3;
const L_POPUP: u64 = 4;
const L_TIP: u64 = 5;
/// How many layer ids the shell uses from its base.
pub const LAYERS: u64 = 6;

pub struct Shell {
    w: i32,
    h: i32,
    pub s: i32,
    base: u64,
    pub top: Surface,
    pub dock: Surface,
    pub library: Option<Surface>,
    pub query: String,
    pub popup: Option<Surface>,
    pub tooltip: Option<Surface>,
    /// The wallpaper picker, what it offers, their thumbnails (None: still coming;
    /// Some(None): unreadable) and the first row shown.
    pub walls: Option<Surface>,
    pub wall_list: Vec<wallpaper::Choice>,
    wall_thumbs: Vec<Option<Option<tiny_skia::Pixmap>>>,
    wall_rx: Option<Receiver<(usize, Option<Vec<u32>>)>>,
    wall_scroll: i32,
    /// The wallpaper on the desktop (the picker marks it).
    pub wallpaper: wallpaper::Choice,
    /// What the dock and the library offer.
    pub apps: Vec<App>,
    /// The power menu (Restart, Shut Down); no menu when empty.
    pub power: Vec<App>,
    /// App ids kept in the dock, in order.
    pub pinned: Vec<String>,
    pub hover: Option<Item>,
    /// The power entry clicked once that wants a second click (`App::confirm`).
    pub armed: Option<usize>,
    pub dock_items: Vec<DockItem>,
    tasks: Vec<Task>,
    /// Apps' own icons, and which app id has which (None: looked, has none).
    images: Vec<appicon::Image>,
    own_icon: HashMap<String, Option<usize>>,
    clock: String,
    apps_btn: Rect,
    power_btn: Rect,
}

impl Shell {
    pub fn new(w: i32, h: i32, base: u64) -> Shell {
        let empty = Painter::new(1, 1, 1);
        let mut sh = Shell {
            w, h, s: 1, base,
            top: Surface::new(base + L_TOP, Rect::new(0, 0, 1, 1), &empty),
            dock: Surface::new(base + L_DOCK, Rect::new(0, 0, 1, 1), &empty),
            library: None, query: String::new(), popup: None, tooltip: None,
            walls: None, wall_list: Vec::new(), wall_thumbs: Vec::new(), wall_rx: None, wall_scroll: 0, wallpaper: wallpaper::Choice::DEFAULT,
            apps: Vec::new(), power: Vec::new(),
            pinned: ["term", "files", "edit", "firefox"].iter().map(|s| s.to_string()).collect(),
            hover: None, armed: None, dock_items: Vec::new(), tasks: Vec::new(), images: Vec::new(), own_icon: HashMap::new(),
            clock: clock_text(SystemTime::now()), apps_btn: Rect::default(), power_btn: Rect::default(),
        };
        sh.draw_top();
        sh.draw_dock();
        sh
    }

    /// Draw at `s` device pixels per desktop pixel from now on. Returns what to damage.
    pub fn set_scale(&mut self, s: i32) -> Vec<Rect> {
        self.s = s.clamp(1, 8);
        self.redraw_all()
    }

    /// Redraw everything (new apps, scale). Returns what to damage.
    pub fn redraw_all(&mut self) -> Vec<Rect> {
        self.load_icons();
        let mut d = vec![self.top.rect, self.dock.rect];
        self.draw_top();
        self.layout_dock();
        self.draw_dock();
        d.extend([self.top.rect, self.dock.rect]);
        if self.library.is_some() { d.extend(self.draw_library()); }
        if self.walls.is_some() {
            // Thumbnails at the new scale.
            let current = self.wallpaper.clone();
            d.extend(self.open_walls(current));
        }
        if self.popup.is_some() { d.extend(self.draw_popup()); }
        d.extend(self.draw_tooltip());
        d
    }

    pub fn library_open(&self) -> bool { self.library.is_some() }
    pub fn popup_open(&self) -> bool { self.popup.is_some() }
    pub fn walls_open(&self) -> bool { self.walls.is_some() }

    /// The overlays (library, wallpaper picker, power menu) and the tooltip, bottom to top.
    pub fn overlays(&self) -> impl Iterator<Item = &Surface> { self.library.iter().chain(&self.walls).chain(&self.popup).chain(&self.tooltip) }
    pub fn surfaces_mut(&mut self) -> impl Iterator<Item = &mut Surface> {
        std::iter::once(&mut self.top).chain(std::iter::once(&mut self.dock)).chain(self.library.as_mut()).chain(self.walls.as_mut())
            .chain(self.popup.as_mut()).chain(self.tooltip.as_mut())
    }

    // ---------- hit testing ----------

    /// What (x, y) is over; `bars`: the top bar and dock are on screen.
    pub fn hit(&self, x: i32, y: i32, bars: bool) -> Option<Item> {
        if let Some(p) = &self.popup {
            if p.rect.contains(x, y) {
                return Some((0..self.power.len()).find(|&n| self.popup_entry(n).contains(x, y)).map_or(Item::Popup, Item::PopupEntry));
            }
        }
        if let Some(w) = &self.walls {
            if w.rect.contains(x, y) {
                return Some((0..self.wall_list.len()).find(|&n| self.wall_entry(n).is_some_and(|r| r.contains(x, y))).map_or(Item::Walls, Item::WallEntry));
            }
        }
        if let Some(l) = &self.library {
            if l.rect.contains(x, y) {
                if self.search_rect().contains(x, y) { return Some(Item::Search); }
                let n = self.filtered().len();
                return Some((0..n).find(|&i| self.lib_entry(i).is_some_and(|r| r.contains(x, y))).map_or(Item::Library, Item::LibEntry));
            }
        }
        if !bars { return None; }
        if self.top.rect.contains(x, y) {
            if self.apps_btn.contains(x, y) { return Some(Item::Apps); }
            if !self.power.is_empty() && self.power_btn.contains(x, y) { return Some(Item::Power); }
            return Some(Item::Top);
        }
        if self.dock.rect.contains(x, y) {
            return Some(self.dock_items.iter().position(|d| d.rect.contains(x, y)).map_or(Item::Dock, Item::DockItem));
        }
        None
    }

    /// Where the Applications button, the power button, dock item n are on screen.
    #[cfg(test)]
    pub fn apps_button(&self) -> Rect { self.apps_btn }
    #[cfg(test)]
    pub fn power_button(&self) -> Rect { self.power_btn }
    #[cfg(test)]
    pub fn dock_item(&self, n: usize) -> Option<Rect> { self.dock_items.get(n).map(|d| d.rect) }

    // ---------- state changes (each returns what to damage) ----------

    /// The windows changed (opened, closed, focus, titles).
    pub fn set_tasks(&mut self, tasks: Vec<Task>) -> Vec<Rect> {
        self.tasks = tasks;
        let old = self.dock.rect;
        self.layout_dock();
        self.draw_dock();
        let mut d = vec![old, self.dock.rect];
        d.extend(self.draw_tooltip());
        d
    }

    pub fn set_hover(&mut self, item: Option<Item>) -> Vec<Rect> {
        if item == self.hover { return Vec::new(); }
        let old = self.hover;
        self.hover = item;
        let mut d = Vec::new();
        let on = |i: Option<Item>, f: fn(&Item) -> bool| i.as_ref().is_some_and(f);
        let top = |i: &Item| matches!(i, Item::Apps | Item::Power | Item::Top);
        let dock = |i: &Item| matches!(i, Item::Dock | Item::DockItem(_));
        let lib = |i: &Item| matches!(i, Item::Library | Item::LibEntry(_) | Item::Search);
        let pop = |i: &Item| matches!(i, Item::Popup | Item::PopupEntry(_));
        let walls = |i: &Item| matches!(i, Item::Walls | Item::WallEntry(_));
        if on(old, top) || on(item, top) { self.draw_top(); d.push(self.top.rect); }
        if on(old, dock) || on(item, dock) { self.draw_dock(); d.push(self.dock.rect); d.extend(self.draw_tooltip()); }
        if self.library.is_some() && (on(old, lib) || on(item, lib)) { d.extend(self.draw_library()); }
        if on(old, pop) || on(item, pop) { d.extend(self.draw_popup()); }
        if on(old, walls) || on(item, walls) { d.extend(self.draw_walls()); }
        d
    }

    pub fn open_library(&mut self) -> Vec<Rect> {
        self.query.clear();
        let mut d = self.draw_library();
        self.draw_top();
        d.push(self.top.rect);
        d.extend(self.redraw_dock());
        d
    }

    pub fn close_library(&mut self) -> Vec<Rect> {
        let Some(l) = self.library.take() else { return Vec::new() };
        self.query.clear();
        self.draw_top();
        let mut d = vec![l.rect, self.top.rect];
        d.extend(self.redraw_dock());
        d
    }

    /// Text typed while the library is open: "\x7f" deletes. Returns what to damage.
    pub fn type_text(&mut self, t: &str) -> Vec<Rect> {
        let before = self.query.clone();
        for ch in t.chars() {
            match ch {
                '\x7f' | '\x08' => { self.query.pop(); }
                c if !c.is_control() && self.query.chars().count() < 40 => self.query.push(c),
                _ => {}
            }
        }
        if self.query == before { return Vec::new(); }
        self.draw_library()
    }

    pub fn open_popup(&mut self) -> Vec<Rect> {
        self.armed = None;
        let mut d = self.draw_popup_new();
        self.draw_top();
        d.push(self.top.rect);
        d
    }

    pub fn close_popup(&mut self) -> Vec<Rect> {
        self.armed = None;
        let Some(p) = self.popup.take() else { return Vec::new() };
        self.draw_top();
        vec![p.rect, self.top.rect]
    }

    /// Ask for the second click on power entry n.
    pub fn arm(&mut self, n: usize) -> Vec<Rect> {
        self.armed = Some(n);
        self.draw_popup()
    }

    /// The clock's text changed (a new minute): returns what to damage.
    pub fn tick(&mut self) -> Vec<Rect> {
        let t = clock_text(SystemTime::now());
        if t == self.clock { return Vec::new(); }
        self.clock = t;
        self.draw_top();
        vec![self.top.rect]
    }

    /// Until the clock next changes.
    pub fn next_tick(&self) -> Duration {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        Duration::from_millis(60_000 - ms % 60_000 + 5)
    }

    /// Open the wallpaper picker (or refresh it): lists the choices again and starts
    /// making their thumbnails. `current` is on the desktop.
    pub fn open_walls(&mut self, current: wallpaper::Choice) -> Vec<Rect> {
        self.wallpaper = current;
        self.wall_list = wallpaper::list();
        self.wall_thumbs = vec![None; self.wall_list.len()];
        self.wall_rx = Some(wallpaper::thumbnails(self.wall_list.clone(), THUMB_W * self.s, THUMB_H * self.s));
        self.wall_scroll = 0;
        if let Some(n) = self.wall_list.iter().position(|c| *c == self.wallpaper) {
            // Scroll the current one into view.
            let (cols, rows) = self.wall_grid();
            self.wall_scroll = (n as i32 / cols - rows + 1).max(0);
        }
        self.draw_walls_new()
    }

    pub fn close_walls(&mut self) -> Vec<Rect> {
        self.wall_rx = None;
        self.wall_thumbs.clear();
        self.walls.take().map(|w| vec![w.rect]).unwrap_or_default()
    }

    /// The wallpaper on the desktop changed.
    pub fn set_wallpaper(&mut self, c: wallpaper::Choice) -> Vec<Rect> {
        self.wallpaper = c;
        self.draw_walls()
    }

    /// Thumbnails being made.
    pub fn walls_loading(&self) -> bool { self.wall_rx.is_some() }

    /// Take the thumbnails made since last time; returns what to damage.
    pub fn poll_walls(&mut self) -> Vec<Rect> {
        let Some(rx) = &self.wall_rx else { return Vec::new() };
        let (tw, th) = (THUMB_W * self.s, THUMB_H * self.s);
        let mut got = false;
        loop {
            match rx.try_recv() {
                Ok((i, px)) => {
                    if let Some(t) = self.wall_thumbs.get_mut(i) { *t = Some(px.and_then(|px| Painter::pixmap(&px, tw, th))); }
                    got = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.wall_rx = None; break; }
            }
        }
        if got { self.draw_walls() } else { Vec::new() }
    }

    /// Wheel notches over the picker (+ up): scroll its rows.
    pub fn scroll_walls(&mut self, delta: i32) -> Vec<Rect> {
        let (cols, rows) = self.wall_grid();
        let total = (self.wall_list.len() as i32 + cols - 1) / cols;
        let s = (self.wall_scroll - delta).clamp(0, (total - rows).max(0));
        if s == self.wall_scroll { return Vec::new(); }
        self.wall_scroll = s;
        self.draw_walls()
    }

    /// The apps the library shows for the query (indices into `apps`).
    pub fn filtered(&self) -> Vec<usize> {
        let q = self.query.to_lowercase();
        (0..self.apps.len()).filter(|&i| q.is_empty() || self.apps[i].label.to_lowercase().contains(&q) || self.apps[i].id.contains(&q)).collect()
    }

    // ---------- the top bar ----------

    fn draw_top(&mut self) {
        let (w, s) = (self.w, self.s);
        let mut p = Painter::new(w, TOP_H, s);
        p.clear(BAR_BG);
        p.rect(0.0, TOP_H as f32 - 1.0, w as f32, 1.0, rgba(255, 255, 255, 10));
        let size = 13.5;
        let label = "Applications";
        let bw = paint::text_width(label, size, Weight::Medium).ceil() as i32 + 24;
        self.apps_btn = Rect::new(6, 4, bw, TOP_H - 8);
        let b = self.apps_btn;
        let bg = if self.library.is_some() { Some(ACTIVE) } else if self.hover == Some(Item::Apps) { Some(HOVER) } else { None };
        if let Some(c) = bg { p.fill(&rrect(b.x as f32, b.y as f32, b.w as f32, b.h as f32, 6.0), c); }
        p.text_centered(b.x as f32, b.y as f32, b.w as f32, b.h as f32, label, size, Weight::Medium, TEXT);
        p.text_centered(0.0, 0.0, w as f32, TOP_H as f32, &self.clock, size, Weight::Medium, TEXT);
        if !self.power.is_empty() {
            self.power_btn = Rect::new(w - 6 - 32, 4, 32, TOP_H - 8);
            let b = self.power_btn;
            let bg = if self.popup.is_some() { Some(ACTIVE) } else if self.hover == Some(Item::Power) { Some(HOVER) } else { None };
            if let Some(c) = bg { p.fill(&rrect(b.x as f32, b.y as f32, b.w as f32, b.h as f32, 6.0), c); }
            icons::power(&mut p, b.x as f32 + 8.0, b.y as f32 + 4.0, 16.0, TEXT);
        } else {
            self.power_btn = Rect::default();
        }
        self.top = Surface::new(self.base + L_TOP, Rect::new(0, 0, w, TOP_H), &p);
    }

    // ---------- icons ----------

    /// Find and load the apps' own icons (once per app).
    fn load_icons(&mut self) {
        for a in &self.apps {
            if self.own_icon.contains_key(&a.id) { continue; }
            let img = appicon::find(&a.id).and_then(|p| {
                let i = appicon::Image::load(&p);
                if i.is_none() { eprintln!("compositor: can't read the icon {}", p.display()); }
                i
            });
            let idx = img.map(|i| { self.images.push(i); self.images.len() - 1 });
            self.own_icon.insert(a.id.clone(), idx);
        }
    }

    /// An app's icon: its own if it has one, else a drawn one.
    fn icon(&self, a: &App) -> Icon {
        match self.own_icon.get(&a.id) { Some(Some(i)) => Icon::Image(*i), _ => Icon::for_app(&a.id, &a.label) }
    }

    // ---------- the dock ----------

    /// Which app a window belongs to: its client's name, else (programs behind wlbridge)
    /// an app whose label is in its title.
    fn app_of(&self, t: &Task) -> Option<usize> {
        self.apps.iter().position(|a| a.id == t.client).or_else(|| {
            let title = t.title.to_lowercase();
            (t.client == "wlbridge").then(|| self.apps.iter().position(|a| title.contains(&a.label.to_lowercase()))).flatten()
        })
    }

    fn layout_dock(&mut self) {
        let mut items = vec![DockItem { kind: DockKind::Library, label: "Applications".into(), icon: Icon::Library, windows: Vec::new(), focused: false, rect: Rect::default() }];
        for id in &self.pinned {
            if let Some(i) = self.apps.iter().position(|a| &a.id == id) {
                let a = &self.apps[i];
                items.push(DockItem { kind: DockKind::App(i), label: a.label.clone(), icon: self.icon(a), windows: Vec::new(), focused: false, rect: Rect::default() });
            }
        }
        let pinned_n = items.len();
        for t in self.tasks.clone() {
            let app = self.app_of(&t);
            if let Some(d) = items.iter_mut().find(|d| matches!((d.kind, app), (DockKind::App(i), Some(j)) if i == j)) {
                d.windows.push(t.key);
                d.focused |= t.focused;
                continue;
            }
            // Not pinned: the window gets its own item (grouped with its app's others).
            if let Some(j) = app {
                if let Some(d) = items[pinned_n..].iter_mut().find(|d| d.label == self.apps[j].label) {
                    d.windows.push(t.key);
                    d.focused |= t.focused;
                    continue;
                }
            }
            let (label, icon) = match app {
                Some(j) => (self.apps[j].label.clone(), self.icon(&self.apps[j])),
                None => (t.title.clone(), icons::generic(if t.client.is_empty() { &t.title } else { &t.client })),
            };
            items.push(DockItem { kind: DockKind::Window(t.key), label, icon, windows: vec![t.key], focused: t.focused, rect: Rect::default() });
        }
        let sep = if items.len() > pinned_n { DOCK_SEP } else { 0 };
        let width = 2 * DOCK_PAD + items.len() as i32 * DOCK_CELL + sep;
        let r = Rect::new((self.w - width) / 2, self.h - DOCK_MARGIN - DOCK_H, width, DOCK_H);
        for (i, d) in items.iter_mut().enumerate() {
            let x = r.x + DOCK_PAD + i as i32 * DOCK_CELL + if i >= pinned_n { sep } else { 0 };
            d.rect = Rect::new(x, r.y, DOCK_CELL, DOCK_H);
        }
        self.dock_items = items;
        self.dock.rect = r;
    }

    fn redraw_dock(&mut self) -> Vec<Rect> {
        self.draw_dock();
        let mut d = vec![self.dock.rect];
        d.extend(self.draw_tooltip());
        d
    }

    fn draw_dock(&mut self) {
        if self.dock_items.is_empty() { self.layout_dock(); }
        let r = self.dock.rect;
        let mut p = Painter::new(r.w, r.h, self.s);
        let (fw, fh) = (r.w as f32, r.h as f32);
        p.fill(&rrect(0.0, 0.0, fw, fh, 18.0), DOCK_BG);
        p.stroke(&rrect(0.5, 0.5, fw - 1.0, fh - 1.0, 17.5), EDGE, 1.0);
        let pinned_n = self.dock_items.iter().take_while(|d| !matches!(d.kind, DockKind::Window(_))).count();
        if pinned_n < self.dock_items.len() {
            let x = self.dock_items[pinned_n].rect.x - r.x - DOCK_SEP / 2;
            p.rect(x as f32, 14.0, 1.0, fh - 28.0, rgba(255, 255, 255, 40));
        }
        for (i, d) in self.dock_items.iter().enumerate() {
            let c = d.rect.offset(-r.x, -r.y);
            let lib_open = d.kind == DockKind::Library && self.library.is_some();
            let bg = if lib_open { Some(ACTIVE) } else if self.hover == Some(Item::DockItem(i)) { Some(HOVER) } else { None };
            if let Some(col) = bg { p.fill(&rrect(c.x as f32 + 3.0, 5.0, c.w as f32 - 6.0, fh - 10.0, 12.0), col); }
            let ix = c.x as f32 + (c.w - DOCK_ICON) as f32 / 2.0;
            icons::draw(&mut p, &self.images, d.icon, ix, (DOCK_PAD - 1) as f32, DOCK_ICON as f32);
            // Running: a dot per window (up to 3); focused: an accent bar.
            let cx = c.x as f32 + c.w as f32 / 2.0;
            let y = fh - 5.5;
            if d.focused {
                p.fill(&rrect(cx - 8.0, y - 1.5, 16.0, 3.0, 1.5), ACCENT);
            } else if !d.windows.is_empty() {
                let n = d.windows.len().min(3) as f32;
                for k in 0..n as i32 {
                    p.fill(&paint::circle(cx + (k as f32 - (n - 1.0) / 2.0) * 6.0, y, 1.8), TEXT_DIM);
                }
            }
        }
        self.dock = Surface::new(self.base + L_DOCK, r, &p);
    }

    /// The tooltip for the dock item under the pointer (none while a menu is open).
    fn draw_tooltip(&mut self) -> Vec<Rect> {
        let mut d: Vec<Rect> = self.tooltip.take().map(|t| t.rect).into_iter().collect();
        let Some(Item::DockItem(i)) = self.hover else { return d };
        if self.library.is_some() || self.popup.is_some() { return d; }
        let Some(item) = self.dock_items.get(i) else { return d };
        let size = 13.0;
        let label = paint::ellipsize(&item.label, size, Weight::Medium, 360.0);
        let w = paint::text_width(&label, size, Weight::Medium).ceil() as i32 + 20;
        let h = 26;
        let x = (item.rect.x + item.rect.w / 2 - w / 2).clamp(4, self.w - w - 4);
        let r = Rect::new(x, self.dock.rect.y - h - 8, w, h);
        let mut p = Painter::new(w, h, self.s);
        p.fill(&rrect(0.0, 0.0, w as f32, h as f32, 7.0), TIP_BG);
        p.stroke(&rrect(0.5, 0.5, w as f32 - 1.0, h as f32 - 1.0, 6.5), EDGE, 1.0);
        p.text_centered(0.0, 0.0, w as f32, h as f32, &label, size, Weight::Medium, TEXT);
        self.tooltip = Some(Surface::new(self.base + L_TIP, r, &p));
        d.push(r);
        d
    }

    // ---------- the app library ----------

    fn lib_rect(&self) -> Rect {
        let w = (self.w - 80).min(1040);
        let h = (self.h - TOP_H - DOCK_RESERVE - 24).min(620);
        Rect::new((self.w - w) / 2, TOP_H + 12, w, h)
    }

    fn search_rect(&self) -> Rect {
        let l = self.lib_rect();
        let w = (l.w - 48).min(420);
        Rect::new(l.x + (l.w - w) / 2, l.y + 24, w, 36)
    }

    /// Library entry n (of `filtered`) on screen; none if it doesn't fit.
    pub fn lib_entry(&self, n: usize) -> Option<Rect> {
        let l = self.lib_rect();
        let cols = ((l.w - 64) / LIB_CELL).max(1);
        let gx = l.x + (l.w - cols * LIB_CELL) / 2;
        let gy = self.search_rect().bottom() + 28;
        let r = Rect::new(gx + (n as i32 % cols) * LIB_CELL, gy + (n as i32 / cols) * LIB_CELL, LIB_CELL, LIB_CELL);
        (r.bottom() <= l.bottom() - 16).then_some(r)
    }

    fn draw_library(&mut self) -> Vec<Rect> {
        let l = self.lib_rect();
        let mut p = Painter::new(l.w, l.h, self.s);
        let (fw, fh) = (l.w as f32, l.h as f32);
        p.fill(&rrect(0.0, 0.0, fw, fh, 16.0), PANEL_BG);
        p.stroke(&rrect(0.5, 0.5, fw - 1.0, fh - 1.0, 15.5), EDGE, 1.0);
        // The search field.
        let s = self.search_rect().offset(-l.x, -l.y);
        let (sx, sy, sw, sh) = (s.x as f32, s.y as f32, s.w as f32, s.h as f32);
        p.fill(&rrect(sx, sy, sw, sh, sh / 2.0), FIELD);
        p.stroke(&rrect(sx + 0.75, sy + 0.75, sw - 1.5, sh - 1.5, sh / 2.0 - 0.75), ACCENT, 1.5);
        icons::search(&mut p, sx + 14.0, sy + (sh - 16.0) / 2.0, 16.0, TEXT_DIM);
        let size = 14.0;
        let ty = sy + (sh - paint::line_height(size, Weight::Regular)) / 2.0;
        let tw = if self.query.is_empty() {
            p.text(sx + 40.0, ty, "Type to search apps…", size, Weight::Regular, TEXT_DIM);
            0.0
        } else {
            p.text(sx + 40.0, ty, &self.query, size, Weight::Regular, TEXT)
        };
        p.rect(sx + 40.0 + tw + 1.0, sy + 9.0, 1.5, sh - 18.0, ACCENT);
        // The grid.
        let shown = self.filtered();
        if shown.is_empty() {
            let msg = format!("No apps match “{}”", self.query);
            p.text_centered(0.0, sy + sh + 40.0, fw, 30.0, &msg, 15.0, Weight::Regular, TEXT_DIM);
        }
        for (n, &i) in shown.iter().enumerate() {
            let Some(c) = self.lib_entry(n) else { break };
            let c = c.offset(-l.x, -l.y);
            let (cx, cy, cw) = (c.x as f32, c.y as f32, c.w as f32);
            if self.hover == Some(Item::LibEntry(n)) {
                p.fill(&rrect(cx + 4.0, cy + 2.0, cw - 8.0, c.h as f32 - 4.0, 12.0), HOVER);
            } else if n == 0 && !self.query.is_empty() {
                // Enter starts this one.
                p.stroke(&rrect(cx + 4.75, cy + 2.75, cw - 9.5, c.h as f32 - 5.5, 11.5), ACCENT.with_alpha(140), 1.5);
            }
            let a = &self.apps[i];
            icons::draw(&mut p, &self.images, self.icon(a), cx + (cw - LIB_ICON as f32) / 2.0, cy + 14.0, LIB_ICON as f32);
            let lines = paint::wrap(&a.label, 13.5, Weight::Regular, cw - 16.0, 2);
            for (k, line) in lines.iter().enumerate() {
                p.text_centered(cx, cy + 86.0 + k as f32 * 18.0, cw, 18.0, line, 13.5, Weight::Regular, TEXT);
            }
        }
        let old = self.library.replace(Surface::new(self.base + L_LIB, l, &p)).map(|o| o.rect);
        old.into_iter().chain([l]).collect()
    }

    // ---------- the wallpaper picker ----------

    /// Columns and whole rows of thumbnails that fit.
    fn wall_grid(&self) -> (i32, i32) {
        let l = self.lib_rect();
        (((l.w - 48) / WALL_CELL_W).max(1), ((l.h - WALL_HEAD - 16) / WALL_CELL_H).max(1))
    }

    /// Picker entry n (of `wall_list`) on screen; none when scrolled out of view.
    pub fn wall_entry(&self, n: usize) -> Option<Rect> {
        let l = self.lib_rect();
        let (cols, rows) = self.wall_grid();
        let row = n as i32 / cols - self.wall_scroll;
        if !(0..rows).contains(&row) { return None; }
        let gx = l.x + (l.w - cols * WALL_CELL_W) / 2;
        Some(Rect::new(gx + (n as i32 % cols) * WALL_CELL_W, l.y + WALL_HEAD + row * WALL_CELL_H, WALL_CELL_W, WALL_CELL_H))
    }

    fn draw_walls_new(&mut self) -> Vec<Rect> {
        let old = self.walls.replace(Surface::new(self.base + L_WALLS, Rect::new(0, 0, 1, 1), &Painter::new(1, 1, 1)));
        let mut d = self.draw_walls();
        d.retain(|r| r.w > 1);
        d.extend(old.map(|o| o.rect));
        d
    }

    fn draw_walls(&mut self) -> Vec<Rect> {
        if self.walls.is_none() { return Vec::new(); }
        let l = self.lib_rect();
        let mut p = Painter::new(l.w, l.h, self.s);
        let (fw, fh) = (l.w as f32, l.h as f32);
        p.fill(&rrect(0.0, 0.0, fw, fh, 16.0), PANEL_BG);
        p.stroke(&rrect(0.5, 0.5, fw - 1.0, fh - 1.0, 15.5), EDGE, 1.0);
        p.text(28.0, 20.0, "Wallpaper", 18.0, Weight::Medium, TEXT);
        let hint = "Add your own pictures (PNG, JPEG) to ~/Pictures/Wallpapers";
        let hw = paint::text_width(hint, 12.5, Weight::Regular);
        p.text(fw - 28.0 - hw, 25.0, hint, 12.5, Weight::Regular, TEXT_DIM);
        let (tw, th) = (THUMB_W as f32, THUMB_H as f32);
        for n in 0..self.wall_list.len() {
            let Some(c) = self.wall_entry(n) else { continue };
            let c = c.offset(-l.x, -l.y);
            let (cx, cy, cw) = (c.x as f32, c.y as f32, c.w as f32);
            if self.hover == Some(Item::WallEntry(n)) {
                p.fill(&rrect(cx + 2.0, cy, cw - 4.0, c.h as f32 - 4.0, 12.0), HOVER);
            }
            let (x, y) = (cx + (cw - tw) / 2.0, cy + 10.0);
            match self.wall_thumbs.get(n) {
                Some(Some(Some(pm))) => p.picture(pm, x, y, tw, th, 8.0),
                Some(Some(None)) => {
                    p.fill(&rrect(x, y, tw, th, 8.0), FIELD);
                    p.text_centered(x, y, tw, th, "Can't read this picture", 12.5, Weight::Regular, TEXT_DIM);
                }
                _ => p.fill(&rrect(x, y, tw, th, 8.0), FIELD),
            }
            let current = self.wall_list[n] == self.wallpaper;
            if current {
                p.stroke(&rrect(x - 3.0, y - 3.0, tw + 6.0, th + 6.0, 10.5), ACCENT, 2.5);
            } else {
                p.stroke(&rrect(x + 0.5, y + 0.5, tw - 1.0, th - 1.0, 7.5), EDGE, 1.0);
            }
            let name = paint::ellipsize(&self.wall_list[n].name(), 13.0, Weight::Regular, cw - 20.0);
            p.text_centered(cx, y + th + 8.0, cw, 20.0, &name, 13.0, Weight::Regular, if current { TEXT } else { TEXT_DIM });
        }
        // Where the rows shown are among them all.
        let (cols, rows) = self.wall_grid();
        let total = (self.wall_list.len() as i32 + cols - 1) / cols;
        if total > rows {
            let (top, h) = (WALL_HEAD as f32, fh - WALL_HEAD as f32 - 16.0);
            let bh = (h * rows as f32 / total as f32).max(24.0);
            let by = top + (h - bh) * self.wall_scroll as f32 / (total - rows) as f32;
            p.fill(&rrect(fw - 12.0, by, 4.0, bh, 2.0), rgba(255, 255, 255, 60));
        }
        let old = self.walls.replace(Surface::new(self.base + L_WALLS, l, &p)).map(|o| o.rect);
        old.into_iter().chain([l]).collect()
    }

    // ---------- the power menu ----------

    fn popup_rect(&self) -> Rect {
        let h = self.power.len().max(1) as i32 * POPUP_ENTRY + 12;
        Rect::new(self.w - POPUP_W - 6, TOP_H + 4, POPUP_W, h)
    }

    pub fn popup_entry(&self, n: usize) -> Rect {
        let r = self.popup_rect();
        Rect::new(r.x + 6, r.y + 6 + n as i32 * POPUP_ENTRY, r.w - 12, POPUP_ENTRY)
    }

    fn draw_popup_new(&mut self) -> Vec<Rect> {
        self.popup = Some(Surface::new(self.base + L_POPUP, Rect::new(0, 0, 1, 1), &Painter::new(1, 1, 1)));
        let mut d = self.draw_popup();
        d.retain(|r| r.w > 1);
        d.extend(self.draw_tooltip());
        d
    }

    fn draw_popup(&mut self) -> Vec<Rect> {
        if self.popup.is_none() { return Vec::new(); }
        let r = self.popup_rect();
        let mut p = Painter::new(r.w, r.h, self.s);
        p.fill(&rrect(0.0, 0.0, r.w as f32, r.h as f32, 12.0), PANEL_BG);
        p.stroke(&rrect(0.5, 0.5, r.w as f32 - 1.0, r.h as f32 - 1.0, 11.5), EDGE, 1.0);
        for (n, a) in self.power.iter().enumerate() {
            let e = self.popup_entry(n).offset(-r.x, -r.y);
            if self.hover == Some(Item::PopupEntry(n)) {
                p.fill(&rrect(e.x as f32, e.y as f32, e.w as f32, e.h as f32, 8.0), HOVER);
            }
            let (text, col) = match (&a.confirm, self.armed == Some(n)) {
                (Some(q), true) => (q.as_str(), WARN),
                _ => (a.label.as_str(), TEXT),
            };
            let ty = e.y as f32 + (e.h as f32 - paint::line_height(13.5, Weight::Regular)) / 2.0;
            p.text(e.x as f32 + 12.0, ty, text, 13.5, Weight::Regular, col);
        }
        let old = self.popup.replace(Surface::new(self.base + L_POPUP, r, &p)).map(|o| o.rect);
        old.into_iter().chain([r]).collect()
    }
}

/// "Sat 19 December, 17:30", UTC (kellos has no time zones yet).
pub fn clock_text(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (hh, mm) = (secs % 86_400 / 3600, secs % 3600 / 60);
    const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]; // 1970-01-01 was a Thursday
    const MON: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let (_, m, d) = civil(days);
    format!("{} {} {}, {:02}:{:02}", WD[days.rem_euclid(7) as usize], d, MON[m as usize - 1], hh, mm)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_text_is_utc_date_and_time() {
        // 2026-12-11 21:30:15 UTC, a Friday.
        let t = UNIX_EPOCH + Duration::from_secs(1_797_024_615);
        assert_eq!(clock_text(t), "Fri 11 December, 21:30");
        assert_eq!(clock_text(UNIX_EPOCH), "Thu 1 January, 00:00");
        // A leap day.
        assert_eq!(clock_text(UNIX_EPOCH + Duration::from_secs(1_709_164_800)), "Thu 29 February, 00:00");
    }

    #[test]
    fn text_fits() {
        assert_eq!(paint::ellipsize("bash", 14.0, Weight::Regular, 200.0), "bash");
        let cut = paint::ellipsize("root@kellos: /home/someone/a/long/path", 14.0, Weight::Regular, 80.0);
        assert!(cut.ends_with('…') && paint::text_width(&cut, 14.0, Weight::Regular) <= 80.0);
        let lines = paint::wrap("A Very Long Media Player Name", 13.5, Weight::Regular, 120.0, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| paint::text_width(l, 13.5, Weight::Regular) <= 120.0));
    }

    fn apps() -> Vec<App> {
        ["term:Terminal", "files:Files", "edit:Text Editor", "firefox:Firefox", "demo:Demo"].iter().map(|s| {
            let (id, label) = s.split_once(':').unwrap();
            App { id: id.into(), label: label.into(), argv: vec![format!("/gui/{}", id)], confirm: None }
        }).collect()
    }

    #[test]
    fn dock_groups_windows_by_app() {
        let mut sh = Shell::new(1280, 800, 10);
        sh.apps = apps();
        sh.redraw_all();
        // Library + the four pinned apps.
        assert_eq!(sh.dock_items.len(), 5);
        let t = |k: u32, client: &str, title: &str, focused| Task { key: (k as usize, k), title: title.into(), client: client.into(), focused };
        sh.set_tasks(vec![t(1, "term", "bash", false), t(2, "term", "top", true), t(3, "wlbridge", "Kellos — Mozilla Firefox", false), t(4, "demo", "Demo", false), t(5, "other", "Thing", false)]);
        let items: Vec<_> = sh.dock_items.iter().map(|d| (d.label.as_str(), d.windows.len())).collect();
        assert_eq!(items, [("Applications", 0), ("Terminal", 2), ("Files", 0), ("Text Editor", 0), ("Firefox", 1), ("Demo", 1), ("Thing", 1)]);
        assert!(sh.dock_items[1].focused);
        // Centred, above the bottom edge, items inside it.
        let r = sh.dock.rect;
        assert!(((r.x + r.w / 2) - 640).abs() <= 1 && r.bottom() == 800 - DOCK_MARGIN);
        assert!(sh.dock_items.iter().all(|d| r.intersect(&d.rect) == d.rect));
        assert_eq!(sh.hit(sh.dock_items[2].rect.x + 5, r.y + 10, true), Some(Item::DockItem(2)));
        assert_eq!(sh.hit(sh.dock_items[2].rect.x + 5, r.y + 10, false), None);
    }

    #[test]
    fn library_filters_as_you_type() {
        let mut sh = Shell::new(1280, 800, 10);
        sh.apps = apps();
        sh.open_library();
        assert!(sh.library_open());
        assert_eq!(sh.filtered().len(), 5);
        sh.type_text("te");
        assert_eq!(sh.filtered(), vec![0, 2]); // Terminal, Text Editor
        sh.type_text("x");
        assert_eq!(sh.filtered(), vec![2]);
        sh.type_text("\x7f\x7f\x7f");
        assert_eq!(sh.filtered().len(), 5);
        let e = sh.lib_entry(1).unwrap();
        assert_eq!(sh.hit(e.x + 10, e.y + 10, true), Some(Item::LibEntry(1)));
        sh.close_library();
        assert!(!sh.library_open() && sh.query.is_empty());
    }

    #[test]
    fn surfaces_are_drawn_at_the_scale() {
        let mut sh = Shell::new(1280, 800, 10);
        sh.set_scale(2);
        assert_eq!(sh.top.tex(), (2560, 2 * TOP_H));
        assert_eq!(sh.top.px.len(), 2560 * 2 * TOP_H as usize);
        // The bar is opaque; the dock's rounded corners are not.
        assert!(sh.top.px.iter().all(|p| p >> 24 == 0xFF));
        assert_eq!(sh.dock.px[0] >> 24, 0);
    }
}
