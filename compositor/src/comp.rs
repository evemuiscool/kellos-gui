//! The compositor's state: clients, windows in stacking order, the pointer, focus and
//! the frame they are composited into.
//!
//! Every window has a surface: its whole frame (a 1-pixel border, the title bar with
//! the title and a close button, and the content, copied from the client's shared
//! buffer on Commit). Decorations are drawn into it only when they change (focus,
//! title, close-button hover), so a frame is just layers stacked up: the background,
//! the window surfaces bottom to top, the cursor.
//!
//! Two ways to show that. CPU backends (fb, headless, host) get `render`: damage-driven,
//! anything that changes on screen adds a rectangle to `damage` and only those are
//! recomposited into `frame`. GPU backends (vk) get `scene`: the layers, each with the
//! rectangles of its surface that changed since the last scene, so a backend can keep
//! each surface in a texture and update only what changed; moving a window or the
//! cursor then costs no pixel copies at all.
//!
//! Dragging the title bar moves the window; pressing in a window raises and focuses it.
//! While a button is held after a press in a window's content, that window gets all
//! pointer events (an implicit grab, so drags leaving it still work). Alt+left drag
//! moves a window from anywhere in it.
//!
//! Resizing: drag an edge or corner (a grip a few pixels wide on both sides of the
//! border), or Alt+right drag anywhere in the window (the nearest corner follows). The
//! compositor asks the client for the size with `Configure`, one at a time: the next
//! goes out once the client has attached a buffer for the last one, so a slow client
//! sees fewer sizes instead of a backlog. The window takes the new size on the Commit
//! after such an Attach (no blank frame in between); dragging a left or top edge keeps
//! the opposite edge where it was.
//!
//! The shell (shell/) sits above the windows: a bar across the top (Applications, the
//! clock, the power menu), a dock at the bottom (the app library, pinned apps, open
//! windows; clicking an app's item brings its windows up, minimises its only window if
//! that is already the focused one, or starts it if it has none) and the app library
//! (a searchable grid of every app). Windows are placed and maximised between the bar
//! and the dock.
//!
//! Modes: a window can be maximised (the screen between the top bar and the dock, title
//! bar kept) or fullscreen (the whole screen, no decorations, drawn over the bar and the
//! dock while it is the top window). The title bar's maximise button, a double click on the title bar or
//! Alt+F10 toggle maximised; Alt+F11 toggles fullscreen; clients ask with `SetMode`.
//! The window moves at once and the client is sent a `Configure` with the new size and
//! state; until it attaches a buffer that size, its old content shows at the new place.
//! Leaving either mode goes back to the size and place it had before.
//!
//! Shortcuts the compositor keeps for itself: Ctrl+Alt+Backspace quits, Ctrl+Alt+T asks
//! for a new terminal (`new_terminal`), Alt+Tab focuses the next window (bringing back
//! a minimised one), Alt+F4 asks the focused one to close, Super opens the app
//! library (typing searches it, Enter starts the first match) and Esc closes it.
use crate::keymap::{self, Mods};
use crate::shell::{self, DockKind, Item, Shell, Task, DOCK_RESERVE, TOP_H};
use gfx::{rgb, Canvas, Color, Rect};
use proto::{Event, Request, Socket};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

const TITLE: i32 = 24;
const BORDER: i32 = 1;
const MAX_SIZE: u32 = 8192;

const BORDER_COLOR: Color = rgb(0x0E, 0x0E, 0x11);
const TITLE_FOCUSED: Color = rgb(0x2A, 0x2A, 0x30);
const TITLE_UNFOCUSED: Color = rgb(0x1D, 0x1D, 0x21);
const TITLE_TEXT: Color = rgb(0xEC, 0xEC, 0xEF);
const TITLE_TEXT_DIM: Color = rgb(0x8A, 0x8E, 0x96);
const CLOSE_HOVER: Color = rgb(0xD9, 0x5A, 0x4A);
const BUTTON_HOVER: Color = rgb(0x3C, 0x3C, 0x45);
/// Two presses on a title bar within this are a double click.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

/// A window's mode.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode { Normal, Maximized, Fullscreen }

/// Input from a backend (or a script).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    /// Relative pointer motion (mice).
    Motion { dx: i32, dy: i32 },
    /// Absolute pointer position (host window, scripts).
    MoveTo { x: i32, y: i32 },
    Button { code: u32, pressed: bool },
    /// Wheel notches, + up.
    Scroll { delta: i32 },
    /// Evdev key code; value 0 release, 1 press, 2 repeat.
    Key { code: u32, value: u32 },
    Quit,
}

/// A client's pixel buffer, mapped read-only.
struct Buffer { ptr: *const u32, bytes: usize, width: i32, height: i32, stride: usize, _fd: OwnedFd }

impl Buffer {
    fn map(fd: OwnedFd, width: u32, height: u32, stride: u32) -> io::Result<Buffer> {
        let inval = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
        if width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE { return Err(inval("bad buffer size")); }
        if stride % 4 != 0 || stride < width * 4 { return Err(inval("bad stride")); }
        let bytes = stride as usize * height as usize;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 { return Err(io::Error::last_os_error()); }
        if (st.st_size as usize) < bytes { return Err(inval("buffer smaller than height * stride")); }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { return Err(io::Error::last_os_error()); }
        Ok(Buffer { ptr: p as *const u32, bytes, width: width as i32, height: height as i32, stride: stride as usize / 4, _fd: fd })
    }
    fn row(&self, y: i32) -> &[u32] {
        unsafe { std::slice::from_raw_parts(self.ptr.add(y as usize * self.stride), self.width as usize) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) { unsafe { libc::munmap(self.ptr as *mut _, self.bytes) }; }
}

/// Content colour until the client commits.
const BLANK: Color = 0x00ECEFF4;
/// More changed rectangles than this in a surface become one bounding box.
const MAX_DIRTY: usize = 16;

struct Window {
    client: usize,
    id: u32,
    /// Never reused: names the window's layer (texture) for GPU backends.
    layer: u64,
    title: String,
    /// Content position on screen and size.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    /// The whole frame, frame().w x frame().h, decorations included.
    surface: Vec<u32>,
    /// Rectangles of `surface` changed since the last scene.
    dirty: Vec<Rect>,
    buffer: Option<Buffer>,
    mapped: bool,
    /// Hidden from its dock item (still mapped: it keeps its place in the dock).
    minimized: bool,
    /// Size asked for with Configure and not yet attached (one in flight at a time).
    configured: Option<(i32, i32)>,
    /// Size the current resize drag wants (sent when nothing is in flight).
    want: Option<(i32, i32)>,
    /// While resizing from the left / top: the content's right / bottom edge, kept
    /// where it is when the new size arrives.
    anchor_right: Option<i32>,
    anchor_bottom: Option<i32>,
    mode: Mode,
    /// The mode to go back to when fullscreen ends.
    before_full: Mode,
    /// Content rectangle to go back to from maximised / fullscreen.
    normal: Rect,
    /// State bits (STATE_*) the client was last told.
    state_sent: u32,
}

/// Edges of a resize (bits).
const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const TOP: u8 = 4;
const BOTTOM: u8 = 8;
/// The resize grip reaches this far outside the frame.
const GRIP: i32 = 6;
/// Within this of a corner, an edge grip resizes both ways.
const CORNER: i32 = 16;
pub const MIN_W: i32 = 96;
pub const MIN_H: i32 = 32;

/// What the pointer is over.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit { Content, Title, Close, Max, Resize(u8) }

impl Window {
    fn new(client: usize, id: u32, layer: u64, title: String, x: i32, y: i32, w: i32, h: i32) -> Window {
        Window { client, id, layer, title, x, y, w, h, surface: Vec::new(), dirty: Vec::new(), buffer: None, mapped: false,
            minimized: false, configured: None, want: None, anchor_right: None, anchor_bottom: None,
            mode: Mode::Normal, before_full: Mode::Normal, normal: Rect::new(x, y, w, h), state_sent: 0 }
    }

    /// Fullscreen windows have no title bar or border.
    fn decorated(&self) -> bool { self.mode != Mode::Fullscreen }
    fn title_h(&self) -> i32 { if self.decorated() { TITLE } else { 0 } }
    fn border(&self) -> i32 { if self.decorated() { BORDER } else { 0 } }
    fn state(&self) -> u32 {
        match self.mode { Mode::Normal => 0, Mode::Maximized => proto::STATE_MAXIMIZED, Mode::Fullscreen => proto::STATE_FULLSCREEN }
    }

    /// On screen: mapped and not minimised.
    fn shown(&self) -> bool { self.mapped && !self.minimized }

    /// The frame and the resize grip around it.
    fn grip(&self) -> Rect { let f = self.frame(); Rect::new(f.x - GRIP, f.y - GRIP, f.w + 2 * GRIP, f.h + 2 * GRIP) }

    /// What (x, y) is over, if it is within the grip.
    fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        if !self.grip().contains(x, y) { return None; }
        if self.content().contains(x, y) { return Some(Hit::Content); }
        if self.close_button().contains(x, y) { return Some(Hit::Close); }
        if self.max_button().contains(x, y) { return Some(Hit::Max); }
        let f = self.frame();
        // Only a normal window can be resized from its edges.
        if self.mode != Mode::Normal { return f.contains(x, y).then_some(Hit::Title); }
        let mut e = 0;
        if x < f.x + BORDER { e |= LEFT; }
        if x >= f.right() - BORDER { e |= RIGHT; }
        if y < f.y + BORDER { e |= TOP; }
        if y >= f.bottom() - BORDER { e |= BOTTOM; }
        if e == 0 { return Some(Hit::Title); }
        // Near a corner, an edge grip takes the other edge too.
        if e & (LEFT | RIGHT) != 0 && e & (TOP | BOTTOM) == 0 {
            if y < f.y + CORNER { e |= TOP } else if y >= f.bottom() - CORNER { e |= BOTTOM }
        }
        if e & (TOP | BOTTOM) != 0 && e & (LEFT | RIGHT) == 0 {
            if x < f.x + CORNER { e |= LEFT } else if x >= f.right() - CORNER { e |= RIGHT }
        }
        Some(Hit::Resize(e))
    }

    fn content(&self) -> Rect { Rect::new(self.x, self.y, self.w, self.h) }
    fn frame(&self) -> Rect {
        let (t, b) = (self.title_h(), self.border());
        Rect::new(self.x - b, self.y - t - b, self.w + 2 * b, self.h + t + 2 * b)
    }
    fn title_bar(&self) -> Rect { Rect::new(self.x, self.y - self.title_h(), self.w, self.title_h()) }
    fn close_button(&self) -> Rect {
        if !self.decorated() { return Rect::default(); }
        Rect::new(self.x + self.w - TITLE + 3, self.y - TITLE + 3, TITLE - 6, TITLE - 6)
    }
    /// Maximise / restore, left of the close button.
    fn max_button(&self) -> Rect {
        if !self.decorated() { return Rect::default(); }
        Rect::new(self.x + self.w - 2 * TITLE + 3, self.y - TITLE + 3, TITLE - 6, TITLE - 6)
    }
    /// Screen rect -> surface rect.
    fn local(&self, r: Rect) -> Rect { let f = self.frame(); r.offset(-f.x, -f.y) }

    fn mark(&mut self, r: Rect) {
        let f = self.frame();
        let r = r.intersect(&Rect::new(0, 0, f.w, f.h));
        if r.is_empty() { return; }
        self.dirty.push(r);
        if self.dirty.len() > MAX_DIRTY { self.dirty = vec![self.dirty.iter().fold(Rect::default(), |a, r| a.union(r))]; }
    }

    /// A new surface for the current size: border, blank content (decorations follow).
    fn alloc(&mut self) {
        let f = self.frame();
        self.surface = vec![BLANK; f.w as usize * f.h as usize];
        if self.decorated() { Canvas::new(&mut self.surface, f.w, f.h, f.w as usize).outline(Rect::new(0, 0, f.w, f.h), BORDER_COLOR); }
        self.dirty = vec![Rect::new(0, 0, f.w, f.h)];
    }

    /// Copy what the current buffer has into the content (after `alloc`, when the
    /// window changes mode before the client has drawn at the new size).
    fn refill(&mut self) {
        let Some(b) = self.buffer.as_ref() else { return };
        let (fw, ox, oy) = (self.frame().w as usize, self.border(), self.border() + self.title_h());
        let (w, h) = (b.width.min(self.w) as usize, b.height.min(self.h));
        for row in 0..h {
            let d = (row + oy) as usize * fw + ox as usize;
            self.surface[d..d + w].copy_from_slice(&b.row(row)[..w]);
        }
    }

    /// Draw the title bar (title, maximise and close buttons) into the surface;
    /// `hover`: the button the pointer is over.
    fn decorate(&mut self, focused: bool, hover: Option<Hit>) {
        if !self.decorated() { return; }
        let (f, tb, cb, mb) = (self.frame(), self.local(self.title_bar()), self.local(self.close_button()), self.local(self.max_button()));
        let maximized = self.mode == Mode::Maximized;
        let mut c = Canvas::new(&mut self.surface, f.w, f.h, f.w as usize);
        c.fill(tb, if focused { TITLE_FOCUSED } else { TITLE_UNFOCUSED });
        if hover == Some(Hit::Close) { c.fill(cb, CLOSE_HOVER); }
        if hover == Some(Hit::Max) { c.fill(mb, BUTTON_HOVER); }
        // The close button's X.
        let col = |h| if focused || hover == Some(h) { TITLE_TEXT } else { TITLE_TEXT_DIM };
        for i in 4..cb.w - 4 {
            c.fill(Rect::new(cb.x + i, cb.y + i, 2, 1), col(Hit::Close));
            c.fill(Rect::new(cb.x + cb.w - 2 - i, cb.y + i, 2, 1), col(Hit::Close));
        }
        // Maximise: a square with a thick top; restore: two overlapping ones.
        let box_ = |c: &mut Canvas, r: Rect, fill_bg: bool| {
            if fill_bg { c.fill(r, if hover == Some(Hit::Max) { BUTTON_HOVER } else if focused { TITLE_FOCUSED } else { TITLE_UNFOCUSED }); }
            c.outline(r, col(Hit::Max));
            c.fill(Rect::new(r.x, r.y + 1, r.w, 1), col(Hit::Max));
        };
        if maximized {
            box_(&mut c, Rect::new(mb.x + 7, mb.y + 4, 8, 8), false);
            box_(&mut c, Rect::new(mb.x + 4, mb.y + 7, 8, 8), true);
        } else {
            box_(&mut c, Rect::new(mb.x + 4, mb.y + 4, mb.w - 8, mb.h - 8), false);
        }
        // The title (Noto Sans), cut short with "…" before the buttons.
        let (size, wt) = (13.0, shell::paint::Weight::Medium);
        let room = (mb.x - tb.x - 20) as f32;
        let title = shell::paint::ellipsize(&self.title, size, wt, room);
        let ty = tb.y as f32 + (TITLE as f32 - shell::paint::line_height(size, wt)) / 2.0;
        let tc = if focused { TITLE_TEXT } else { TITLE_TEXT_DIM };
        let clip = Rect::new(tb.x + 10, tb.y, (mb.x - tb.x - 12).max(0), TITLE);
        shell::paint::text_into(&mut self.surface, f.w as usize, clip, (tb.x + 10) as f32, ty, &title, size, wt,
            shell::paint::rgb((tc >> 16) as u8, (tc >> 8) as u8, tc as u8));
        self.mark(tb);
    }
}

/// One textured rectangle of a scene.
pub struct Layer<'a> {
    /// Stable while the layer exists; never reused.
    pub id: u64,
    /// Where on screen (desktop pixels); the texture is stretched to fit.
    pub rect: Rect,
    pub tex_w: i32,
    pub tex_h: i32,
    /// tex_w x tex_h pixels, 0xAARRGGBB.
    pub pixels: &'a [u32],
    /// Rectangles of `pixels` changed since the last scene (all of it for a new layer).
    pub dirty: Vec<Rect>,
    /// Ignore alpha (client pixels have 0 there); otherwise blend by it.
    pub opaque: bool,
}

/// What is on screen, bottom to top.
pub struct Scene<'a> { pub layers: Vec<Layer<'a>> }

pub const BACKGROUND_LAYER: u64 = 0;
pub const CURSOR_LAYER: u64 = 1;
/// The shell's layers: shell::LAYERS ids from here.
pub const SHELL_LAYER: u64 = 2;
/// Window layers count up from here.
const FIRST_WINDOW_LAYER: u64 = SHELL_LAYER + shell::LAYERS;

struct Client { sock: Socket, name: String, dead: bool }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    /// Moving window (client, id); the pointer's offset from its content origin.
    Move { key: (usize, u32), dx: i32, dy: i32 },
    /// A title bar button (Close, Max) was pressed; it acts if released over it.
    Button { key: (usize, u32), hit: Hit },
    /// Pointer events go to this window until every button is up.
    Grab { key: (usize, u32) },
    /// Resizing by `edges` from where the pointer and the content were at the press.
    Resize { key: (usize, u32), edges: u8, px: i32, py: i32, start: Rect },
}

impl Drag {
    fn key(&self) -> (usize, u32) {
        match *self { Drag::Move { key, .. } | Drag::Button { key, .. } | Drag::Grab { key } | Drag::Resize { key, .. } => key }
    }
}

/// Cursor shapes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum CursorShape { Arrow, Resize(u8) }

pub struct Comp {
    pub width: i32,
    pub height: i32,
    /// The CPU-composited frame (empty until render or screenshot needs it).
    frame: Vec<u32>,
    /// The wallpaper, bg_w x bg_h: the desktop times the shell's scale (sharp on a
    /// scaled-up desktop), and which it is.
    bg: Vec<u32>,
    bg_w: i32,
    bg_h: i32,
    wallpaper: shell::wallpaper::Choice,
    /// A wallpaper being drawn on another thread: what, its size, its pixels.
    bg_rx: Option<std::sync::mpsc::Receiver<(shell::wallpaper::Choice, i32, i32, Result<Vec<u32>, String>)>>,
    /// The cursor image, 0xAARRGGBB, cursor_w x cursor_h, its hot spot at `hot`.
    cursor: Vec<u32>,
    cursor_w: i32,
    cursor_h: i32,
    hot: (i32, i32),
    shape: CursorShape,
    /// Background and cursor textures not yet in a scene.
    statics_dirty: bool,
    next_layer: u64,
    damage: Vec<Rect>,
    clients: Vec<Option<Client>>,
    /// Stacking order: the last is on top.
    windows: Vec<Window>,
    cx: i32,
    cy: i32,
    buttons: u32,
    drag: Option<Drag>,
    /// The window under the pointer that last got a motion event.
    hover: Option<(usize, u32)>,
    focus: Option<(usize, u32)>,
    /// The title bar button the pointer is over.
    btn_hover: Option<((usize, u32), Hit)>,
    /// The last left press on a title bar (for double clicks).
    title_click: Option<((usize, u32), std::time::Instant)>,
    /// Whether the top bar and dock were on screen at the last `sync_bars`.
    bars_were_shown: bool,
    mods: Mods,
    placed: i32,
    /// The clipboard text (`SetClipboard`/`GetClipboard`).
    clipboard: Vec<u8>,
    pub quit: bool,
    /// Ctrl+Alt+T was pressed: main starts a terminal and clears this.
    pub new_terminal: bool,
    pub shell: Shell,
    /// Programs picked in the shell, for main to start.
    pub launch: Vec<Vec<String>>,
}

const CURSOR: [&str; 19] = [
    "X           ", "XX          ", "X.X         ", "X..X        ", "X...X       ", "X....X      ",
    "X.....X     ", "X......X    ", "X.......X   ", "X........X  ", "X.........X ", "X......XXXXX",
    "X...X..X    ", "X..XX..X    ", "X.X  X..X   ", "XX   X..X   ", "X     X..X  ", "      X..X  ",
    "       XX   ",
];

/// A resize cursor's size (square), its hot spot in the middle.
const RCUR: i32 = 17;

/// The image for a cursor shape: (pixels, width, height, hot spot).
fn cursor_image(shape: CursorShape) -> (Vec<u32>, i32, i32, (i32, i32)) {
    let edges = match shape {
        CursorShape::Arrow => {
            let px = CURSOR.iter().flat_map(|row| row.bytes().map(|ch| match ch { b'X' => 0xFF00_0000, b'.' => 0xFFFF_FFFF, _ => 0 })).collect();
            return (px, 12, 19, (0, 0));
        }
        CursorShape::Resize(e) => e,
    };
    // A double arrow along t (0..=16) with the body |d| <= 1 and heads at both ends.
    let arrow = |t: i32, d: i32| (0..=16).contains(&t) && (d.abs() <= 1 || d.abs() <= t.min(16 - t).min(5) && t.min(16 - t) <= 5);
    let horiz = edges & (LEFT | RIGHT) != 0;
    let vert = edges & (TOP | BOTTOM) != 0;
    let falling = edges == LEFT | TOP || edges == RIGHT | BOTTOM; // like a backslash
    let filled = |x: i32, y: i32| -> bool {
        if !(0..RCUR).contains(&x) || !(0..RCUR).contains(&y) { return false; }
        match (horiz, vert) {
            (true, false) => arrow(x, y - 8),
            (false, true) => arrow(y, x - 8),
            // Diagonals: along the diagonal, d across it.
            _ => {
                let (t, d) = if falling { ((x + y) / 2, x - y) } else { ((16 - x + y) / 2, 16 - x - y) };
                (0..=16).contains(&t) && (d.abs() <= 1 || d.abs() <= t.min(16 - t).min(5) && t.min(16 - t) <= 5)
            }
        }
    };
    let mut px = Vec::with_capacity((RCUR * RCUR) as usize);
    for y in 0..RCUR {
        for x in 0..RCUR {
            px.push(if !filled(x, y) { 0 }
                else if filled(x - 1, y) && filled(x + 1, y) && filled(x, y - 1) && filled(x, y + 1) { 0xFFFF_FFFF }
                else { 0xFF00_0000 });
        }
    }
    (px, RCUR, RCUR, (RCUR / 2, RCUR / 2))
}

impl Comp {
    pub fn new(width: i32, height: i32) -> Comp {
        let mut c = Comp {
            width, height, frame: Vec::new(), bg: Vec::new(), bg_w: width, bg_h: height, wallpaper: shell::wallpaper::Choice::DEFAULT, bg_rx: None, cursor: Vec::new(), cursor_w: 0, cursor_h: 0, hot: (0, 0),
            shape: CursorShape::Arrow, statics_dirty: true, next_layer: FIRST_WINDOW_LAYER,
            damage: Vec::new(), clients: Vec::new(), windows: Vec::new(), cx: width / 2, cy: height / 2, buttons: 0, drag: None, hover: None, focus: None,
            btn_hover: None, title_click: None, bars_were_shown: true, mods: Mods::default(), placed: 0, clipboard: Vec::new(), quit: false, new_terminal: false,
            shell: Shell::new(width, height, SHELL_LAYER), launch: Vec::new(),
        };
        c.refresh_shell();
        c.bg = shell::wallpaper::draw(&shell::wallpaper::THEMES[0], width, height);
        (c.cursor, c.cursor_w, c.cursor_h, c.hot) = cursor_image(CursorShape::Arrow);
        c.damage(c.screen());
        c
    }

    fn screen(&self) -> Rect { Rect::new(0, 0, self.width, self.height) }
    /// Where windows go: between the top bar and the dock.
    fn work(&self) -> Rect { Rect::new(0, TOP_H, self.width, self.height - TOP_H - DOCK_RESERVE) }
    fn damage(&mut self, r: Rect) {
        let r = r.intersect(&self.screen());
        if !r.is_empty() { self.damage.push(r); }
    }
    fn cursor_rect(&self) -> Rect { Rect::new(self.cx - self.hot.0, self.cy - self.hot.1, self.cursor_w, self.cursor_h) }

    fn set_cursor(&mut self, shape: CursorShape) {
        if shape == self.shape { return; }
        let old = self.cursor_rect();
        self.shape = shape;
        (self.cursor, self.cursor_w, self.cursor_h, self.hot) = cursor_image(shape);
        self.statics_dirty = true;
        self.damage(old);
        let new = self.cursor_rect();
        self.damage(new);
    }

    pub fn frame(&self) -> &[u32] { &self.frame }
    /// Something changed on screen since the last render or scene.
    pub fn has_damage(&self) -> bool { !self.damage.is_empty() }
    pub fn mapped_windows(&self) -> usize { self.windows.iter().filter(|w| w.mapped).count() }

    // ---------- clients ----------

    pub fn add_client(&mut self, sock: Socket) -> usize {
        let c = Some(Client { sock, name: String::new(), dead: false });
        match self.clients.iter().position(|c| c.is_none()) {
            Some(i) => { self.clients[i] = c; i }
            None => { self.clients.push(c); self.clients.len() - 1 }
        }
    }

    /// (key, fd) of every live client, for poll.
    pub fn client_fds(&self) -> Vec<(usize, i32)> {
        self.clients.iter().enumerate().filter_map(|(i, c)| c.as_ref().map(|c| (i, c.sock.as_raw_fd()))).collect()
    }

    fn send(&mut self, client: usize, e: Event) {
        if let Some(c) = self.clients.get_mut(client).and_then(|c| c.as_mut()) {
            if !c.dead && c.sock.send_event(&e).is_err() { c.dead = true; }
        }
    }

    /// The client's socket is readable: take one message.
    pub fn client_readable(&mut self, key: usize) {
        let mut buf = [0u8; proto::MAX_MSG];
        let Some(c) = self.clients.get(key).and_then(|c| c.as_ref()) else { return };
        match c.sock.recv(&mut buf) {
            Ok((0, _)) => self.remove_client(key),
            Ok((n, fds)) => {
                let r = Request::decode(&buf[..n]).and_then(|r| self.request(key, r, fds));
                if let Err(e) = r {
                    let name = self.clients[key].as_ref().map(|c| c.name.clone()).unwrap_or_default();
                    eprintln!("compositor: client {} ({}): {}; disconnecting it", key, name, e);
                    self.remove_client(key);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => self.remove_client(key),
        }
        self.sync_bars();
    }

    /// Clients whose sends failed are dropped here (not in the middle of input routing).
    pub fn reap_dead(&mut self) {
        let dead: Vec<usize> = self.clients.iter().enumerate().filter(|(_, c)| c.as_ref().is_some_and(|c| c.dead)).map(|(i, _)| i).collect();
        for k in dead { self.remove_client(k); }
        self.sync_bars();
    }

    fn remove_client(&mut self, key: usize) {
        let ids: Vec<u32> = self.windows.iter().filter(|w| w.client == key).map(|w| w.id).collect();
        for id in ids { self.remove_window((key, id)); }
        if let Some(c) = self.clients.get_mut(key) { *c = None; }
    }

    fn win(&self, key: (usize, u32)) -> Option<usize> { self.windows.iter().position(|w| (w.client, w.id) == key) }

    fn request(&mut self, client: usize, r: Request, mut fds: Vec<OwnedFd>) -> io::Result<()> {
        let inval = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
        match r {
            Request::Hello { name, .. } => {
                if let Some(c) = self.clients[client].as_mut() { c.name = name; }
                self.send(client, Event::Welcome { version: proto::VERSION, screen_width: self.width as u32, screen_height: self.height as u32 });
            }
            Request::CreateWindow { id, width, height, title } => {
                if self.win((client, id)).is_some() { return Err(inval("window id in use")); }
                if width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE { return Err(inval("bad window size")); }
                // Cascade new windows from the top left, keeping them on screen.
                let n = self.placed % 10;
                self.placed += 1;
                let x = (48 + n * 32).min((self.width - width as i32 - BORDER).max(BORDER));
                let work = self.work();
                let y = (work.y + 16 + TITLE + n * 32).min((work.bottom() - height as i32 - BORDER).max(work.y + TITLE + BORDER));
                let layer = self.next_layer;
                self.next_layer += 1;
                let mut w = Window::new(client, id, layer, title, x, y, width as i32, height as i32);
                w.alloc();
                w.decorate(false, None);
                self.windows.push(w);
            }
            Request::SetTitle { id, title } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                self.windows[i].title = title;
                self.redecorate(i);
                if self.windows[i].mapped { self.refresh_shell(); }
            }
            Request::Attach { id, width, height, stride } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                if fds.len() != 1 { return Err(inval("Attach needs exactly one fd")); }
                let b = Buffer::map(fds.pop().unwrap(), width, height, stride)?;
                // The size changes on the next Commit, so the old content stays up until
                // there is new content for the new size.
                self.windows[i].buffer = Some(b);
                self.windows[i].configured = None;
                self.send_configure(i);
            }
            Request::Commit { id, x, y, w: dw, h: dh } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                let win = &self.windows[i];
                let b = win.buffer.as_ref().ok_or_else(|| inval("Commit before Attach"))?;
                let mut r = Rect::new(x, y, dw, dh).intersect(&Rect::new(0, 0, b.width, b.height));
                if (b.width, b.height) != (win.w, win.h) {
                    r = Rect::new(0, 0, b.width, b.height); // a new size: take all of it
                    self.resize_to(i, b.width, b.height);
                }
                let win = &mut self.windows[i];
                let b = win.buffer.as_ref().unwrap();
                let (fw, ox, oy) = (win.frame().w as usize, win.border(), win.border() + win.title_h());
                for row in r.y..r.bottom() {
                    let src = &b.row(row)[r.x as usize..r.right() as usize];
                    let d = (row + oy) as usize * fw + (r.x + ox) as usize;
                    win.surface[d..d + r.w as usize].copy_from_slice(src);
                }
                win.mark(r.offset(ox, oy));
                let first = !win.mapped;
                win.mapped = true;
                let screen_r = if first { win.frame() } else { r.offset(win.x, win.y) };
                if !win.minimized { self.damage(screen_r); }
                self.send(client, Event::FrameDone { id });
                if first {
                    self.raise(i);
                    self.set_focus(Some((client, id)));
                    self.update_hover();
                }
            }
            Request::Destroy { id } => {
                self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                self.remove_window((client, id));
            }
            Request::SetClipboard { len } => {
                if fds.len() != 1 { return Err(inval("SetClipboard needs exactly one fd")); }
                let text = proto::read_memfd(&fds[0], len)?;
                std::str::from_utf8(&text).map_err(|_| inval("clipboard text is not UTF-8"))?;
                self.clipboard = text;
            }
            Request::GetClipboard { serial } => {
                let e = Event::Clipboard { serial, len: self.clipboard.len() as u32 };
                let fd = if self.clipboard.is_empty() { None } else { Some(proto::memfd_with(c"gui-clipboard", &self.clipboard)?) };
                if let Some(c) = self.clients.get_mut(client).and_then(|c| c.as_mut()) {
                    let fds: Vec<i32> = fd.iter().map(|f| f.as_raw_fd()).collect();
                    if !c.dead && c.sock.send_event_fds(&e, &fds).is_err() { c.dead = true; }
                }
            }
            Request::SetMode { id, mode } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                match mode {
                    proto::MODE_NORMAL => {
                        // Out of fullscreen goes back to what it was before (maximised, say).
                        let m = if self.windows[i].mode == Mode::Fullscreen { self.windows[i].before_full } else { Mode::Normal };
                        self.set_mode(i, m);
                    }
                    proto::MODE_MAXIMIZED => self.set_mode(i, Mode::Maximized),
                    proto::MODE_FULLSCREEN => self.set_mode(i, Mode::Fullscreen),
                    proto::MODE_MINIMIZED => if self.windows[i].mapped { self.minimize(i) },
                    _ => return Err(inval("unknown window mode")),
                }
            }
        }
        Ok(())
    }

    fn remove_window(&mut self, key: (usize, u32)) {
        let Some(i) = self.win(key) else { return };
        let w = self.windows.remove(i);
        if w.shown() { self.damage(w.frame()); }
        if self.hover == Some(key) { self.hover = None; }
        if self.btn_hover.is_some_and(|(k, _)| k == key) { self.btn_hover = None; }
        if self.drag.is_some_and(|d| d.key() == key) { self.drag = None; self.update_cursor(); }
        if self.focus == Some(key) {
            self.focus = None;
            let top = self.windows.iter().rev().find(|w| w.shown()).map(|w| (w.client, w.id));
            self.set_focus(top);
        }
        if w.mapped { self.refresh_shell(); }
        self.update_hover();
    }

    // ---------- resizing ----------

    /// Window i takes content size w x h (its new buffer's): a new surface, the old
    /// content kept where it overlaps until the commit overwrites it.
    fn resize_to(&mut self, i: usize, w: i32, h: i32) {
        let win = &mut self.windows[i];
        let old_frame = win.frame();
        if let Some(r) = win.anchor_right { win.x = r - w; }
        if let Some(b) = win.anchor_bottom { win.y = (b - h).max(TITLE + BORDER); }
        (win.w, win.h) = (w, h);
        win.alloc();
        self.redecorate(i);
        let new_frame = self.windows[i].frame();
        if self.windows[i].shown() { self.damage(old_frame); self.damage(new_frame); }
        // The pointer may now be over something else.
        self.update_hover();
    }

    /// Ask the client of window i for the size the resize wants, unless a Configure is
    /// still unanswered or it already has that size.
    /// A new state (mode) goes out even with the size unchanged; nothing waits for a
    /// buffer then.
    fn send_configure(&mut self, i: usize) {
        let w = &mut self.windows[i];
        if w.configured.is_some() { return; }
        let current = w.buffer.as_ref().map(|b| (b.width, b.height)).unwrap_or((w.w, w.h));
        let want = w.want.unwrap_or(current);
        let state = w.state();
        if want == current {
            w.want = None;
            if state == w.state_sent { return; }
        } else {
            w.configured = Some(want);
        }
        w.state_sent = state;
        let (c, id) = (w.client, w.id);
        self.send(c, Event::Configure { id, width: want.0 as u32, height: want.1 as u32, state });
    }

    /// Put window i in `mode`: it moves (and loses or gets its decorations) now, and
    /// the client is asked for the size that goes with it.
    fn set_mode(&mut self, i: usize, mode: Mode) {
        let old = self.windows[i].mode;
        if old == mode { return; }
        let key = (self.windows[i].client, self.windows[i].id);
        if old == Mode::Normal { self.windows[i].normal = self.windows[i].content(); }
        if mode == Mode::Fullscreen { self.windows[i].before_full = old; }
        let target = match mode {
            Mode::Normal => self.windows[i].normal,
            Mode::Maximized => { let a = self.work(); Rect::new(BORDER, a.y + TITLE + BORDER, self.width - 2 * BORDER, a.h - TITLE - 2 * BORDER) }
            Mode::Fullscreen => self.screen(),
        };
        if self.drag.is_some_and(|d| d.key() == key) { self.drag = None; }
        let old_frame = self.windows[i].frame();
        let w = &mut self.windows[i];
        w.mode = mode;
        (w.x, w.y) = (target.x, target.y);
        (w.anchor_right, w.anchor_bottom) = (None, None);
        w.alloc();
        w.refill();
        w.want = Some((target.w.clamp(MIN_W, MAX_SIZE as i32), target.h.clamp(MIN_H, MAX_SIZE as i32)));
        self.redecorate(i);
        if self.windows[i].shown() {
            self.damage(old_frame);
            let f = self.windows[i].frame();
            self.damage(f);
        }
        self.send_configure(i);
        if self.windows[i].mapped {
            self.restore(i); // on top, focused
        }
        self.update_hover();
    }

    fn toggle_mode(&mut self, i: usize, mode: Mode) {
        let m = match (self.windows[i].mode, mode) {
            (Mode::Fullscreen, Mode::Fullscreen) => self.windows[i].before_full,
            (a, b) if a == b => Mode::Normal,
            _ => mode,
        };
        self.set_mode(i, m);
    }

    fn start_resize(&mut self, i: usize, edges: u8) {
        if self.windows[i].mode != Mode::Normal { return; }
        let w = &mut self.windows[i];
        let key = (w.client, w.id);
        w.anchor_right = (edges & LEFT != 0).then(|| w.x + w.w);
        w.anchor_bottom = (edges & TOP != 0).then(|| w.y + w.h);
        self.drag = Some(Drag::Resize { key, edges, px: self.cx, py: self.cy, start: w.content() });
        self.set_cursor(CursorShape::Resize(edges));
    }

    fn drag_resize(&mut self, key: (usize, u32), edges: u8, px: i32, py: i32, start: Rect) {
        let Some(i) = self.win(key) else { return };
        let (dx, dy) = (self.cx - px, self.cy - py);
        let mut w = start.w;
        let mut h = start.h;
        if edges & RIGHT != 0 { w += dx; }
        if edges & LEFT != 0 { w -= dx; }
        if edges & BOTTOM != 0 { h += dy; }
        if edges & TOP != 0 { h -= dy; }
        let w = w.clamp(MIN_W, MAX_SIZE as i32);
        let h = h.clamp(MIN_H, MAX_SIZE as i32);
        self.windows[i].want = Some((w, h));
        self.send_configure(i);
    }

    fn end_resize(&mut self, key: (usize, u32)) {
        if let Some(i) = self.win(key) {
            // The last size goes out when the client answers the one in flight; then
            // nothing more is wanted.
            self.send_configure(i);
            if self.windows[i].configured.is_none() { self.windows[i].want = None; }
        }
    }

    // ---------- stacking, focus ----------

    fn raise(&mut self, i: usize) {
        if i + 1 == self.windows.len() { return; }
        let w = self.windows.remove(i);
        let f = w.frame();
        self.windows.push(w);
        self.damage(f);
    }

    fn set_focus(&mut self, key: Option<(usize, u32)>) {
        if self.focus == key { return; }
        if let Some(old) = self.focus.take() {
            if let Some(i) = self.win(old) {
                self.redecorate(i);
                self.send(old.0, Event::Focus { id: old.1, focused: false });
            }
        }
        if let Some(new) = key {
            if let Some(i) = self.win(new) {
                self.focus = Some(new);
                self.redecorate(i);
                self.send(new.0, Event::Focus { id: new.1, focused: true });
            }
        }
        self.refresh_shell();
    }

    /// Hide window i (it stays in the dock); focus goes to the top window left.
    fn minimize(&mut self, i: usize) {
        let w = &mut self.windows[i];
        if w.minimized { return; }
        w.minimized = true;
        let (key, f) = ((w.client, w.id), w.frame());
        self.damage(f);
        if self.focus == Some(key) {
            let top = self.windows.iter().rev().find(|w| w.shown()).map(|w| (w.client, w.id));
            self.set_focus(top); // None: nothing has the keyboard
        }
        self.refresh_shell();
        self.update_hover();
    }

    /// Show window i again (if minimised), on top and focused.
    fn restore(&mut self, i: usize) {
        self.windows[i].minimized = false;
        let key = (self.windows[i].client, self.windows[i].id);
        self.damage(self.windows[i].frame());
        self.raise(i);
        self.set_focus(Some(key));
        self.refresh_shell();
        self.update_hover();
    }

    // ---------- the shell ----------

    /// The top bar and the dock are on screen unless a fullscreen window is on top (an
    /// open library or power menu brings them back).
    fn bars_shown(&self) -> bool {
        self.shell.library_open() || self.shell.popup_open() || self.shell.walls_open()
            || !self.windows.iter().rev().find(|w| w.shown()).is_some_and(|w| w.mode == Mode::Fullscreen)
    }

    /// What of the shell is at (x, y), if it is on screen.
    fn shell_hit(&self, x: i32, y: i32) -> Option<Item> { self.shell.hit(x, y, self.bars_shown()) }

    /// The shell's layers on screen, bottom to top.
    fn shell_surfaces(&self) -> Vec<&shell::Surface> {
        let mut v = Vec::new();
        if self.bars_shown() { v.extend([&self.shell.top, &self.shell.dock]); }
        v.extend(self.shell.overlays());
        v
    }

    fn damage_all(&mut self, rs: Vec<Rect>) { for r in rs { self.damage(r); } }

    /// The bars came or went: damage where they are.
    fn sync_bars(&mut self) {
        let shown = self.bars_shown();
        if shown != self.bars_were_shown {
            self.bars_were_shown = shown;
            let (t, d) = (self.shell.top.rect, self.shell.dock.rect);
            self.damage(t);
            self.damage(d);
            self.update_hover();
        }
    }

    /// Tell the shell about the windows (in the order they were made) and focus.
    fn refresh_shell(&mut self) {
        let mut ws: Vec<&Window> = self.windows.iter().filter(|w| w.mapped).collect();
        ws.sort_by_key(|w| w.layer);
        let tasks: Vec<Task> = ws.iter().map(|w| Task {
            key: (w.client, w.id), title: w.title.clone(),
            client: self.clients.get(w.client).and_then(|c| c.as_ref()).map(|c| c.name.clone()).unwrap_or_default(),
            focused: self.focus == Some((w.client, w.id)),
        }).collect();
        let d = self.shell.set_tasks(tasks);
        self.damage_all(d);
    }

    /// Draw the shell and the wallpaper at `s` device pixels per desktop pixel (the
    /// backend's scale).
    pub fn set_ui_scale(&mut self, s: i32) {
        let d = self.shell.set_scale(s);
        self.damage_all(d);
        self.set_wallpaper(self.wallpaper.clone(), false, true);
    }

    /// The wallpaper to draw at the next set_ui_scale (start-up: drawn once, at the
    /// screen's resolution).
    pub fn choose_wallpaper(&mut self, c: shell::wallpaper::Choice) { self.wallpaper = c; }

    /// Put wallpaper `c` up (and keep it as the choice, when `save`): now when `wait`,
    /// else drawn on another thread and put up by `tick`.
    pub fn set_wallpaper(&mut self, c: shell::wallpaper::Choice, save: bool, wait: bool) {
        use shell::wallpaper;
        let (w, h) = (self.width * self.shell.s, self.height * self.shell.s);
        if save { wallpaper::save(&c); }
        if wait {
            self.bg_rx = None;
            let r = wallpaper::render(&c, w, h);
            self.put_wallpaper(c, w, h, r);
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let c2 = c.clone();
        std::thread::Builder::new().name("wallpaper".into())
            .spawn(move || { let r = wallpaper::render(&c2, w, h); let _ = tx.send((c2, w, h, r)); })
            .expect("wallpaper thread");
        self.bg_rx = Some(rx);
        // The picker shows it chosen straight away.
        let d = self.shell.set_wallpaper(c);
        self.damage_all(d);
    }

    fn put_wallpaper(&mut self, c: shell::wallpaper::Choice, w: i32, h: i32, r: Result<Vec<u32>, String>) {
        let r = r.or_else(|e| {
            // Unreadable (gone, not a picture): the built-in one, when nothing is up yet.
            eprintln!("compositor: wallpaper {}", e);
            if (self.bg_w, self.bg_h) == (w, h) { return Err(()); }
            Ok(shell::wallpaper::draw(&shell::wallpaper::THEMES[0], w, h))
        });
        let ok = r.is_ok();
        if let Ok(px) = r {
            (self.bg, self.bg_w, self.bg_h) = (px, w, h);
            self.wallpaper = if ok { c } else { shell::wallpaper::Choice::DEFAULT };
            self.statics_dirty = true;
            self.damage(self.screen());
        }
        let d = self.shell.set_wallpaper(self.wallpaper.clone());
        self.damage_all(d);
    }

    /// The wallpaper picker, over everything else.
    fn open_walls(&mut self) {
        let mut d = self.shell.close_library();
        d.extend(self.shell.close_popup());
        d.extend(self.shell.open_walls(self.wallpaper.clone()));
        self.damage_all(d);
        self.update_hover();
    }

    /// The programs the shell offers, and its power menu.
    pub fn set_apps(&mut self, apps: Vec<shell::App>, power: Vec<shell::App>) {
        self.shell.apps = apps;
        self.shell.power = power;
        let d = self.shell.redraw_all();
        self.damage_all(d);
        self.refresh_shell();
    }

    fn toggle_library(&mut self) {
        let d = if self.shell.library_open() {
            self.shell.close_library()
        } else {
            let mut d = self.shell.close_popup();
            d.extend(self.shell.close_walls());
            d.extend(self.shell.open_library());
            d
        };
        self.damage_all(d);
        self.update_hover();
    }

    fn close_menus(&mut self) {
        let mut d = self.shell.close_library();
        d.extend(self.shell.close_popup());
        d.extend(self.shell.close_walls());
        self.damage_all(d);
    }

    fn launch_app(&mut self, i: usize) {
        let Some(a) = self.shell.apps.get(i) else { return };
        if a.id == "wallpaper" && a.argv.is_empty() {
            self.open_walls();
        } else {
            self.launch.push(a.argv.clone());
        }
    }

    /// A left press on the shell.
    fn shell_click(&mut self, item: Item) {
        match item {
            Item::Apps => self.toggle_library(),
            Item::Power => {
                let d = if self.shell.popup_open() {
                    self.shell.close_popup()
                } else {
                    let mut d = self.shell.close_library();
                    d.extend(self.shell.close_walls());
                    d.extend(self.shell.open_popup());
                    d
                };
                self.damage_all(d);
                self.update_hover();
            }
            Item::PopupEntry(n) => {
                let Some(app) = self.shell.power.get(n) else { return };
                if app.confirm.is_some() && self.shell.armed != Some(n) {
                    // First click on Shut Down / Restart: ask for a second one.
                    let d = self.shell.arm(n);
                    self.damage_all(d);
                    return;
                }
                self.launch.push(app.argv.clone());
                self.close_menus();
                self.update_hover();
            }
            Item::LibEntry(n) => {
                let i = self.shell.filtered().get(n).copied();
                self.close_menus();
                if let Some(i) = i { self.launch_app(i); }
                self.update_hover();
            }
            Item::WallEntry(n) => {
                // Stays open, to try another.
                if let Some(c) = self.shell.wall_list.get(n).cloned() {
                    if c != self.wallpaper { self.set_wallpaper(c, true, false); }
                }
            }
            Item::DockItem(n) => {
                let Some(d) = self.shell.dock_items.get(n) else { return };
                let (kind, windows) = (d.kind, d.windows.clone());
                match kind {
                    DockKind::Library => self.toggle_library(),
                    DockKind::App(i) if windows.is_empty() => self.launch_app(i),
                    _ => self.activate(&windows),
                }
            }
            Item::Top | Item::Dock | Item::Library | Item::Search | Item::Popup | Item::Walls => {}
        }
    }

    /// A dock item's windows were clicked: bring them up. If one of them is already the
    /// focused top window, go on to the next (or minimise it, when it is the only one).
    fn activate(&mut self, keys: &[(usize, u32)]) {
        let top = self.windows.iter().rposition(|w| w.shown()).map(|i| (self.windows[i].client, self.windows[i].id));
        if let Some(f) = self.focus.filter(|f| top == Some(*f)) {
            if let Some(pos) = keys.iter().position(|k| *k == f) {
                if keys.len() == 1 {
                    if let Some(i) = self.win(f) { self.minimize(i); }
                } else if let Some(i) = self.win(keys[(pos + 1) % keys.len()]) {
                    self.restore(i);
                }
                return;
            }
        }
        // The highest of them on screen, else the first (minimised) one.
        let pick = self.windows.iter().rposition(|w| w.shown() && keys.contains(&(w.client, w.id)))
            .or_else(|| keys.first().and_then(|&k| self.win(k)));
        if let Some(i) = pick { self.restore(i); }
    }

    /// The clock changed minute: redraw it. Thumbnails and a wallpaper drawn on
    /// other threads: put them up.
    pub fn tick(&mut self) {
        let mut d = self.shell.tick();
        d.extend(self.shell.poll_walls());
        self.damage_all(d);
        if let Some(rx) = &self.bg_rx {
            match rx.try_recv() {
                Ok((c, w, h, r)) => {
                    self.bg_rx = None;
                    // Drawn for an older scale: again, at this one.
                    if (w, h) == (self.width * self.shell.s, self.height * self.shell.s) { self.put_wallpaper(c, w, h, r) } else { self.set_wallpaper(c, false, false) }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.bg_rx = None,
            }
        }
    }

    /// When `tick` next has something to do.
    pub fn next_tick(&self) -> std::time::Duration {
        if self.shell.walls_loading() || self.bg_rx.is_some() { return std::time::Duration::from_millis(30); }
        self.shell.next_tick()
    }

    /// Redraw window i's title bar for the current focus and hover.
    fn redecorate(&mut self, i: usize) {
        let key = (self.windows[i].client, self.windows[i].id);
        let focused = self.focus == Some(key);
        let hover = self.btn_hover.filter(|(k, _)| *k == key).map(|(_, h)| h);
        self.windows[i].decorate(focused, hover);
        let r = self.windows[i].title_bar();
        if self.windows[i].shown() { self.damage(r); }
    }

    /// The topmost window on screen whose frame (or resize grip) is under (x, y), and
    /// what of it; none where the shell is.
    fn window_at(&self, x: i32, y: i32) -> Option<(usize, Hit)> {
        if self.shell_hit(x, y).is_some() { return None; }
        self.windows.iter().enumerate().rev().filter(|(_, w)| w.shown()).find_map(|(i, w)| w.hit(x, y).map(|h| (i, h)))
    }

    /// The cursor for the drag or what the pointer is over.
    fn update_cursor(&mut self) {
        let shape = match self.drag {
            Some(Drag::Resize { edges, .. }) => CursorShape::Resize(edges),
            Some(_) => CursorShape::Arrow,
            None => match self.window_at(self.cx, self.cy) {
                Some((_, Hit::Resize(e))) => CursorShape::Resize(e),
                _ => CursorShape::Arrow,
            },
        };
        self.set_cursor(shape);
    }

    // ---------- input ----------

    pub fn input(&mut self, ev: Input) {
        match ev {
            Input::Motion { dx, dy } => self.move_cursor(self.cx + dx, self.cy + dy),
            Input::MoveTo { x, y } => self.move_cursor(x, y),
            Input::Button { code, pressed } => self.button(code, pressed),
            Input::Scroll { delta } if self.drag.is_none() && matches!(self.shell_hit(self.cx, self.cy), Some(Item::Walls | Item::WallEntry(_))) => {
                let d = self.shell.scroll_walls(delta);
                self.damage_all(d);
                self.update_hover();
            }
            Input::Scroll { delta } => {
                let target = match self.drag { Some(Drag::Grab { key }) => Some(key), _ => self.hover };
                if let Some((c, id)) = target { self.send(c, Event::Scroll { id, delta }); }
            }
            Input::Key { code, value } => self.key(code, value),
            Input::Quit => self.quit = true,
        }
        self.sync_bars();
    }

    fn move_cursor(&mut self, x: i32, y: i32) {
        let (x, y) = (x.clamp(0, self.width - 1), y.clamp(0, self.height - 1));
        if (x, y) == (self.cx, self.cy) { return; }
        let old = self.cursor_rect();
        self.damage(old);
        self.cx = x;
        self.cy = y;
        let new = self.cursor_rect();
        self.damage(new);
        if let Some(Drag::Resize { key, edges, px, py, start }) = self.drag {
            self.drag_resize(key, edges, px, py, start);
            return;
        }
        if let Some(Drag::Move { key, dx, dy }) = self.drag {
            if let Some(i) = self.win(key) {
                let old = self.windows[i].frame();
                // Keep the title bar reachable.
                self.windows[i].x = (x - dx).clamp(-self.windows[i].w + 40, self.width - 40);
                let work = self.work();
                self.windows[i].y = (y - dy).clamp(work.y + TITLE + BORDER, work.bottom() - 8);
                let new = self.windows[i].frame();
                self.damage(old);
                self.damage(new);
            }
            return;
        }
        self.update_hover();
    }

    /// Send motion (or leave) for the pointer's position.
    fn update_hover(&mut self) {
        let (x, y) = (self.cx, self.cy);
        self.update_cursor();
        let item = if self.drag.is_none() { self.shell_hit(x, y) } else { None };
        let d = self.shell.set_hover(item);
        self.damage_all(d);
        let under = self.window_at(x, y);
        let btn = under.filter(|&(_, h)| matches!(h, Hit::Close | Hit::Max)).map(|(i, h)| ((self.windows[i].client, self.windows[i].id), h));
        if btn != self.btn_hover {
            let old = std::mem::replace(&mut self.btn_hover, btn);
            for (k, _) in [old, btn].into_iter().flatten() {
                if let Some(i) = self.win(k) { self.redecorate(i); }
            }
        }
        let target = match self.drag {
            Some(Drag::Grab { key }) => self.win(key),
            Some(_) => None,
            None => under.filter(|&(_, h)| h == Hit::Content).map(|(i, _)| i),
        };
        let key = target.map(|i| (self.windows[i].client, self.windows[i].id));
        if self.hover != key {
            if let Some((c, id)) = self.hover { self.send(c, Event::PointerLeave { id }); }
            self.hover = key;
        }
        if let Some(i) = target {
            let w = &self.windows[i];
            let (c, id, lx, ly) = (w.client, w.id, x - w.x, y - w.y);
            self.send(c, Event::PointerMotion { id, x: lx, y: ly });
        }
    }

    fn button(&mut self, code: u32, pressed: bool) {
        let bit = 1u32 << (code & 7);
        if pressed { self.buttons |= bit } else { self.buttons &= !bit }
        if pressed {
            if self.drag.is_none() {
                let item = self.shell_hit(self.cx, self.cy);
                // A press anywhere but the menus and what opens them closes them.
                let keep = match item {
                    Some(Item::Library | Item::LibEntry(_) | Item::Search | Item::Apps | Item::Popup | Item::PopupEntry(_) | Item::Power
                        | Item::Walls | Item::WallEntry(_)) => true,
                    Some(Item::DockItem(n)) => self.shell.dock_items.get(n).is_some_and(|d| d.kind == DockKind::Library),
                    _ => false,
                };
                if !keep { self.close_menus(); }
                if let Some(item) = item {
                    if code == proto::BTN_LEFT { self.shell_click(item); }
                    return;
                }
                let Some((i, hit)) = self.window_at(self.cx, self.cy) else {
                    // The desktop: a right click there picks the wallpaper.
                    if code == proto::BTN_RIGHT { self.open_walls(); }
                    return;
                };
                let key = (self.windows[i].client, self.windows[i].id);
                self.raise(i);
                let i = self.windows.len() - 1;
                self.set_focus(Some(key));
                let w = &self.windows[i];
                let alt = self.mods.bits() & proto::MOD_ALT != 0;
                let normal = w.mode == Mode::Normal;
                if alt && code == proto::BTN_LEFT {
                    if normal { self.drag = Some(Drag::Move { key, dx: self.cx - w.x, dy: self.cy - w.y }); }
                } else if alt && code == proto::BTN_RIGHT {
                    // The nearest corner follows the pointer.
                    let c = w.content();
                    let edges = (if self.cx < c.x + c.w / 2 { LEFT } else { RIGHT }) | (if self.cy < c.y + c.h / 2 { TOP } else { BOTTOM });
                    self.start_resize(i, edges);
                } else {
                    match hit {
                        Hit::Close | Hit::Max => self.drag = Some(Drag::Button { key, hit }),
                        Hit::Title if code == proto::BTN_LEFT => {
                            let now = std::time::Instant::now();
                            let double = self.title_click.is_some_and(|(k, t)| k == key && now.duration_since(t) < DOUBLE_CLICK);
                            if double {
                                self.title_click = None;
                                self.toggle_mode(i, Mode::Maximized);
                            } else {
                                self.title_click = Some((key, now));
                                if normal { self.drag = Some(Drag::Move { key, dx: self.cx - w.x, dy: self.cy - w.y }); }
                            }
                        }
                        Hit::Title => {}
                        Hit::Resize(edges) => self.start_resize(i, edges),
                        Hit::Content => {
                            self.drag = Some(Drag::Grab { key });
                            self.update_hover();
                        }
                    }
                }
            }
            if let Some(Drag::Grab { key }) = self.drag { self.send(key.0, Event::PointerButton { id: key.1, button: code, pressed: true }); }
            return;
        }
        match self.drag {
            Some(Drag::Grab { key }) => {
                self.send(key.0, Event::PointerButton { id: key.1, button: code, pressed: false });
                if self.buttons == 0 { self.drag = None; self.update_hover(); }
            }
            Some(Drag::Button { key, hit }) if self.buttons == 0 => {
                self.drag = None;
                let Some(i) = self.win(key) else { return };
                if self.windows[i].hit(self.cx, self.cy) == Some(hit) {
                    match hit {
                        Hit::Close => self.send(key.0, Event::CloseRequest { id: key.1 }),
                        _ => self.toggle_mode(i, Mode::Maximized),
                    }
                }
                self.update_hover();
            }
            Some(Drag::Move { .. }) if self.buttons == 0 => { self.drag = None; self.update_hover(); }
            Some(Drag::Resize { key, .. }) if self.buttons == 0 => {
                self.drag = None;
                self.end_resize(key);
                self.update_hover();
            }
            _ => {}
        }
    }

    fn key(&mut self, code: u32, value: u32) {
        self.mods.update(code, value);
        let m = self.mods.bits();
        if value != 0 {
            let (ctrl, alt) = (m & proto::MOD_CTRL != 0, m & proto::MOD_ALT != 0);
            if ctrl && alt && code == keymap::KEY_BACKSPACE { self.quit = true; return; }
            if ctrl && alt && code == keymap::KEY_T {
                if value == 1 { self.new_terminal = true; }
                return;
            }
            if alt && code == keymap::KEY_TAB && value == 1 {
                // Focus the bottom window and raise it (cycles through all of them).
                if let Some(i) = self.windows.iter().position(|w| w.mapped) { self.restore(i); }
                return;
            }
            if code == keymap::KEY_LEFTMETA || code == keymap::KEY_RIGHTMETA {
                if value == 1 { self.toggle_library(); }
                return;
            }
            if code == keymap::KEY_ESC && (self.shell.library_open() || self.shell.popup_open() || self.shell.walls_open()) {
                if value == 1 { self.close_menus(); self.update_hover(); }
                return;
            }
            if alt && (code == keymap::KEY_F10 || code == keymap::KEY_F11) {
                if value == 1 {
                    let mode = if code == keymap::KEY_F10 { Mode::Maximized } else { Mode::Fullscreen };
                    if let Some(i) = self.focus.and_then(|k| self.win(k)) { self.toggle_mode(i, mode); }
                }
                return;
            }
            if alt && code == keymap::KEY_F4 && value == 1 {
                if let Some((c, id)) = self.focus { self.send(c, Event::CloseRequest { id }); }
                return;
            }
        }
        // The open library takes the keyboard: typing searches, Enter starts the first match.
        if self.shell.library_open() {
            if value == 0 || m & (proto::MOD_CTRL | proto::MOD_ALT | proto::MOD_SUPER) != 0 { return; }
            if code == keymap::KEY_ENTER || code == keymap::KEY_KPENTER {
                if let Some(&i) = self.shell.filtered().first() { self.launch_app(i); }
                self.close_menus();
                self.update_hover();
                return;
            }
            let d = self.shell.type_text(&keymap::text(code, m));
            self.damage_all(d);
            return;
        }
        if let Some((c, id)) = self.focus {
            let text = if value == 0 { String::new() } else { keymap::text(code, m) };
            self.send(c, Event::Key { id, code, value, mods: m, text });
        }
    }

    // ---------- drawing ----------

    /// The CPU frame's size: the desktop times the shell's scale (a CPU backend with
    /// a scale shows windows enlarged and the shell at the screen's own resolution).
    pub fn frame_size(&self) -> (i32, i32) { (self.width * self.shell.s, self.height * self.shell.s) }

    /// Recomposite what is damaged into `frame` (CPU backends); returns those
    /// rectangles, in frame pixels (for the backend).
    pub fn render(&mut self) -> Vec<Rect> {
        let mut damage = std::mem::take(&mut self.damage);
        let (fw, fh) = self.frame_size();
        if self.frame.len() != (fw * fh) as usize {
            self.frame = vec![0; (fw * fh) as usize];
            damage = vec![self.screen()];
        }
        if damage.is_empty() { return damage; }
        // Many small rectangles cost more than their bounding box.
        if damage.len() > 32 { damage = vec![damage.iter().fold(Rect::default(), |a, r| a.union(r))]; }
        let s = self.shell.s;
        let up = |r: Rect| Rect::new(r.x * s, r.y * s, r.w * s, r.h * s);
        let mut frame = std::mem::take(&mut self.frame);
        {
            let mut c = Canvas::new(&mut frame, fw, fh, fw as usize);
            for r in &damage {
                c.set_clip(up(*r));
                c.copy_scaled(up(self.screen()), &self.bg, self.bg_w, self.bg_h);
                for win in &self.windows {
                    let f = win.frame();
                    if win.shown() && !f.intersect(r).is_empty() { c.copy_scaled(up(f), &win.surface, f.w, f.h); }
                }
                for sf in self.shell_surfaces() {
                    if !sf.rect.intersect(r).is_empty() { let (tw, th) = sf.tex(); c.blend_scaled(up(sf.rect), &sf.px, tw, th); }
                }
                c.blend_scaled(up(self.cursor_rect()), &self.cursor, self.cursor_w, self.cursor_h);
            }
        }
        let damage: Vec<Rect> = damage.into_iter().map(up).collect();
        self.frame = frame;
        // Nobody wants the surfaces' changes here.
        for win in &mut self.windows { win.dirty.clear(); }
        for s in self.shell.surfaces_mut() { s.dirty.clear(); }
        self.statics_dirty = false;
        damage
    }

    /// The layers to show (GPU backends). Call `scene_done` once they are taken.
    pub fn scene(&self) -> Scene<'_> {
        let all = |w: i32, h: i32| if self.statics_dirty { vec![Rect::new(0, 0, w, h)] } else { Vec::new() };
        let mut layers = vec![Layer { id: BACKGROUND_LAYER, rect: self.screen(), tex_w: self.bg_w, tex_h: self.bg_h,
            pixels: &self.bg, dirty: all(self.bg_w, self.bg_h), opaque: true }];
        for w in self.windows.iter().filter(|w| w.shown()) {
            let f = w.frame();
            layers.push(Layer { id: w.layer, rect: f, tex_w: f.w, tex_h: f.h, pixels: &w.surface, dirty: w.dirty.clone(), opaque: true });
        }
        for s in self.shell_surfaces() {
            let (tw, th) = s.tex();
            layers.push(Layer { id: s.layer, rect: s.rect, tex_w: tw, tex_h: th, pixels: &s.px, dirty: s.dirty.clone(), opaque: false });
        }
        layers.push(Layer { id: CURSOR_LAYER, rect: self.cursor_rect(), tex_w: self.cursor_w, tex_h: self.cursor_h, pixels: &self.cursor,
            dirty: all(self.cursor_w, self.cursor_h), opaque: false });
        Scene { layers }
    }

    /// The scene was shown: forget damage and the surfaces' changes.
    pub fn scene_done(&mut self) {
        self.damage.clear();
        // Windows not on screen keep theirs: they are not in a scene yet.
        for win in self.windows.iter_mut().filter(|w| w.shown()) { win.dirty.clear(); }
        for s in self.shell.surfaces_mut() { s.dirty.clear(); }
        self.statics_dirty = false;
    }

    /// The whole frame composited on the CPU, whatever the backend, leaving damage
    /// and the surfaces' changes for the backend.
    pub fn cpu_frame(&mut self) -> &[u32] {
        let pending = self.damage.clone();
        let dirty: Vec<Vec<Rect>> = self.windows.iter().map(|w| w.dirty.clone()).collect();
        let shell_dirty: Vec<Vec<Rect>> = self.shell.surfaces_mut().map(|s| s.dirty.clone()).collect();
        let statics = self.statics_dirty;
        self.frame.clear();
        self.render();
        self.damage = pending;
        for (w, d) in self.windows.iter_mut().zip(dirty) { w.dirty = d; }
        for (s, d) in self.shell.surfaces_mut().zip(shell_dirty) { s.dirty = d; }
        self.statics_dirty = statics;
        &self.frame
    }

    /// Write the frame as a binary PPM.
    pub fn screenshot(&mut self, path: &str) -> io::Result<()> {
        self.cpu_frame();
        let (fw, fh) = self.frame_size();
        let mut out = format!("P6\n{} {}\n255\n", fw, fh).into_bytes();
        out.reserve(self.frame.len() * 3);
        for &p in &self.frame { out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]); }
        std::fs::write(path, out)
    }

    /// A window with no client behind it (tests): content from `f(x, y)`, mapped,
    /// raised and focused.
    #[cfg(test)]
    pub fn test_window(&mut self, id: u32, title: &str, x: i32, y: i32, w: i32, h: i32, f: impl Fn(i32, i32) -> u32) {
        let layer = self.next_layer;
        self.next_layer += 1;
        let mut win = Window::new(usize::MAX, id, layer, title.into(), x, y, w, h);
        win.mapped = true;
        win.alloc();
        self.windows.push(win);
        self.test_paint(id, Rect::new(0, 0, w, h), f);
        let i = self.windows.len() - 1;
        self.redecorate(i);
        self.set_focus(Some((usize::MAX, id)));
        self.damage(self.windows[i].frame());
    }

    /// Change part of a test window's content, as a Commit would.
    #[cfg(test)]
    pub fn test_paint(&mut self, id: u32, r: Rect, f: impl Fn(i32, i32) -> u32) {
        let i = self.win((usize::MAX, id)).unwrap();
        let win = &mut self.windows[i];
        let (fw, ox, oy) = (win.frame().w, win.border(), win.border() + win.title_h());
        for y in r.y..r.bottom() {
            for x in r.x..r.right() { win.surface[((y + oy) * fw + x + ox) as usize] = f(x, y); }
        }
        win.mark(r.offset(ox, oy));
        let sr = r.offset(win.x, win.y);
        self.damage(sr);
    }

    #[cfg(test)]
    pub fn test_destroy(&mut self, id: u32) { self.remove_window((usize::MAX, id)); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, RawFd};

    /// A client on a socket pair with a memfd buffer.
    struct Fake { sock: Socket, key: usize }

    fn memfd(w: u32, h: u32, color: u32) -> OwnedFd {
        let fd = unsafe { libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let px: Vec<u8> = (0..w * h).flat_map(|_| color.to_le_bytes()).collect();
        assert_eq!(unsafe { libc::write(fd, px.as_ptr() as *const _, px.len()) }, px.len() as isize);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    impl Fake {
        fn new(c: &mut Comp) -> Fake {
            let (srv, cli) = Socket::pair().unwrap();
            let key = c.add_client(srv);
            let f = Fake { sock: cli, key };
            f.req(c, Request::Hello { version: proto::VERSION, name: "t".into() }, &[]);
            f
        }
        fn req(&self, c: &mut Comp, r: Request, fds: &[RawFd]) {
            self.sock.send_request(&r, fds).unwrap();
            c.client_readable(self.key);
        }
        fn attach_commit(&self, c: &mut Comp, id: u32, w: u32, h: u32) {
            let fd = memfd(w, h, 0x123456);
            self.req(c, Request::Attach { id, width: w, height: h, stride: w * 4 }, &[fd.as_raw_fd()]);
            self.req(c, Request::Commit { id, x: 0, y: 0, w: w as i32, h: h as i32 }, &[]);
        }
        fn events(&self) -> Vec<Event> {
            let mut out = Vec::new();
            let mut buf = [0u8; proto::MAX_MSG];
            while proto::wait_readable(self.sock.as_raw_fd(), 0).unwrap() {
                let (n, _) = self.sock.recv(&mut buf).unwrap();
                out.push(Event::decode(&buf[..n]).unwrap());
            }
            out
        }
        fn configures(&self) -> Vec<(u32, u32)> {
            self.events().into_iter().filter_map(|e| match e { Event::Configure { width, height, .. } => Some((width, height)), _ => None }).collect()
        }
    }

    fn content(c: &Comp, id: u32) -> Rect { c.windows[c.win((0, id)).unwrap()].content() }

    fn click(c: &mut Comp, r: Rect) {
        c.input(Input::MoveTo { x: r.x + r.w / 2, y: r.y + r.h / 2 });
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: true });
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: false });
    }

    fn top_shown(c: &Comp) -> Option<u32> { c.windows.iter().rev().find(|w| w.shown()).map(|w| w.id) }

    #[test]
    fn clipboard_round_trip() {
        let mut c = Comp::new(800, 600);
        let f = Fake::new(&mut c);
        f.events(); // Welcome
        f.req(&mut c, Request::GetClipboard { serial: 1 }, &[]);
        assert_eq!(f.events(), vec![Event::Clipboard { serial: 1, len: 0 }]);
        let text = "héllo\nworld";
        let fd = proto::memfd_with(c"t", text.as_bytes()).unwrap();
        f.req(&mut c, Request::SetClipboard { len: text.len() as u32 }, &[fd.as_raw_fd()]);
        f.req(&mut c, Request::GetClipboard { serial: 2 }, &[]);
        let mut buf = [0u8; proto::MAX_MSG];
        let (n, fds) = f.sock.recv(&mut buf).unwrap();
        assert_eq!(Event::decode(&buf[..n]).unwrap(), Event::Clipboard { serial: 2, len: text.len() as u32 });
        assert_eq!(proto::read_memfd(&fds[0], text.len() as u32).unwrap(), text.as_bytes());
        // Not UTF-8: the client is disconnected, the clipboard kept.
        let bad = proto::memfd_with(c"t", &[0xff, 0xfe]).unwrap();
        assert!(c.request(f.key, Request::SetClipboard { len: 2 }, vec![bad]).is_err());
        assert_eq!(c.clipboard, text.as_bytes());
    }

    fn apps() -> Vec<shell::App> {
        ["term:Terminal", "demo:Demo"].iter().map(|s| {
            let (id, label) = s.split_once(':').unwrap();
            shell::App { id: id.into(), label: label.into(), argv: vec![format!("/gui/{}", id)], confirm: None }
        }).collect()
    }

    #[test]
    fn dock_items_focus_minimise_and_restore() {
        let mut c = Comp::new(800, 600);
        c.test_window(1, "one", 50, 60, 200, 100, |_, _| 0x111111);
        c.test_window(2, "two", 100, 120, 200, 100, |_, _| 0x222222);
        let (k1, k2) = ((usize::MAX, 1), (usize::MAX, 2));
        // The library, then a window of no known app each, in the order they came.
        assert_eq!(c.shell.dock_items.len(), 3);
        assert_eq!(c.shell.dock_items[1].windows, vec![k1]);
        let (b1, b2) = (c.shell.dock_item(1).unwrap(), c.shell.dock_item(2).unwrap());
        assert!(b1.x < b2.x);
        assert!(b1.bottom() <= 600 && b1.y >= 600 - DOCK_RESERVE);
        assert_eq!(c.focus, Some(k2));

        // The focused window's item minimises it; focus goes to the other.
        click(&mut c, b2);
        assert!(c.windows[c.win(k2).unwrap()].minimized);
        assert_eq!(c.focus, Some(k1));
        assert_eq!(top_shown(&c), Some(1));
        // Nothing of it is hit any more.
        assert!(c.window_at(75, 100).is_some_and(|(i, _)| c.windows[i].id == 1));
        assert_eq!(c.window_at(280, 200), None);
        // Again: back, on top, focused.
        click(&mut c, b2);
        assert!(!c.windows[c.win(k2).unwrap()].minimized);
        assert_eq!((c.focus, top_shown(&c)), (Some(k2), Some(2)));
        // Another window's item raises and focuses it.
        click(&mut c, b1);
        assert_eq!((c.focus, top_shown(&c)), (Some(k1), Some(1)));
        // Both minimised: nothing has focus; Alt+Tab brings one back.
        click(&mut c, b1);
        click(&mut c, b2);
        assert_eq!((c.focus, top_shown(&c)), (None, None));
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 1 });
        c.input(Input::Key { code: keymap::KEY_TAB, value: 1 });
        c.input(Input::Key { code: keymap::KEY_TAB, value: 0 });
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 0 });
        assert!(c.focus.is_some() && top_shown(&c).is_some());
        // A closed window's item goes.
        c.test_destroy(1);
        assert_eq!(c.shell.dock_items.len(), 2);
        assert_eq!(c.shell.dock_items[1].windows, vec![k2]);
    }

    #[test]
    fn dock_app_starts_it_then_cycles_its_windows() {
        let mut c = Comp::new(800, 600);
        c.set_apps(apps(), Vec::new());
        // Library, Terminal (pinned); Demo is only in the library.
        let labels: Vec<_> = c.shell.dock_items.iter().map(|d| d.label.clone()).collect();
        assert_eq!(labels, ["Applications", "Terminal"]);
        let term = c.shell.dock_item(1).unwrap();
        click(&mut c, term);
        assert_eq!(c.launch, vec![vec!["/gui/term".to_string()]]);
        // Two terminal windows: both on the Terminal item.
        let f = Fake::new(&mut c);
        f.req(&mut c, Request::Hello { version: proto::VERSION, name: "term".into() }, &[]);
        for id in [1, 2] {
            f.req(&mut c, Request::CreateWindow { id, width: 200, height: 100, title: "bash".into() }, &[]);
            f.attach_commit(&mut c, id, 200, 100);
        }
        assert_eq!(c.shell.dock_items.len(), 2);
        assert_eq!(c.shell.dock_items[1].windows.len(), 2);
        let k = |id| (f.key, id);
        assert_eq!(c.focus, Some(k(2)));
        // A click goes on to the next of them, round and round; nothing more starts.
        click(&mut c, term);
        assert_eq!(c.focus, Some(k(1)));
        click(&mut c, term);
        assert_eq!(c.focus, Some(k(2)));
        assert_eq!(c.launch.len(), 1);
    }

    #[test]
    fn app_library() {
        let mut c = Comp::new(800, 600);
        c.set_apps(apps(), Vec::new());
        let b = c.shell.apps_button();
        click(&mut c, b);
        assert!(c.shell.library_open());
        let e = c.shell.lib_entry(1).unwrap();
        // Hovering an entry; the library is over the desktop, not a window.
        c.input(Input::MoveTo { x: e.x + 5, y: e.y + 5 });
        assert_eq!(c.shell.hover, Some(Item::LibEntry(1)));
        click(&mut c, e);
        assert_eq!(c.launch, vec![vec!["/gui/demo".to_string()]]);
        assert!(!c.shell.library_open());
        // A click elsewhere closes it; so do Esc and Super again.
        click(&mut c, b);
        click(&mut c, Rect::new(5, 300, 1, 1));
        assert!(!c.shell.library_open());
        let key = |c: &mut Comp, code| { c.input(Input::Key { code, value: 1 }); c.input(Input::Key { code, value: 0 }); };
        key(&mut c, keymap::KEY_LEFTMETA);
        assert!(c.shell.library_open());
        key(&mut c, keymap::KEY_ESC);
        assert!(!c.shell.library_open());
        // Typing searches; Enter starts the first match.
        key(&mut c, keymap::KEY_LEFTMETA);
        for ch in "ter".chars() { key(&mut c, keymap::key_for(ch).unwrap().0); }
        assert_eq!(c.shell.query, "ter");
        key(&mut c, keymap::KEY_ENTER);
        assert!(!c.shell.library_open());
        assert_eq!(c.launch.last().unwrap(), &vec!["/gui/term".to_string()]);
        assert_eq!(c.launch.len(), 2);
    }

    #[test]
    fn wallpaper_picker() {
        use shell::wallpaper::Choice;
        let mut c = Comp::new(800, 600);
        let mut list = apps();
        list.push(shell::App { id: "wallpaper".into(), label: "Wallpaper".into(), argv: Vec::new(), confirm: None });
        c.set_apps(list, Vec::new());
        c.set_ui_scale(2);
        assert_eq!((c.bg_w, c.bg_h), (1600, 1200), "the wallpaper is drawn at the screen's resolution");
        let before = c.bg.clone();
        // A right click on the desktop opens the picker; it starts with the built-in ones.
        c.input(Input::MoveTo { x: 700, y: 300 });
        c.input(Input::Button { code: proto::BTN_RIGHT, pressed: true });
        c.input(Input::Button { code: proto::BTN_RIGHT, pressed: false });
        assert!(c.shell.walls_open());
        assert_eq!(c.shell.wall_list[1], Choice::Builtin(1));
        // Thumbnails arrive from their thread.
        let t0 = std::time::Instant::now();
        while c.shell.walls_loading() && t0.elapsed().as_secs() < 60 { c.tick(); std::thread::sleep(std::time::Duration::from_millis(5)); }
        assert!(!c.shell.walls_loading());
        // Clicking one puts it up (drawn on another thread) and keeps the picker open.
        let e = c.shell.wall_entry(1).unwrap();
        click(&mut c, e);
        assert!(c.shell.walls_open());
        assert_eq!(c.shell.wallpaper, Choice::Builtin(1));
        while c.bg_rx.is_some() && t0.elapsed().as_secs() < 60 { c.tick(); std::thread::sleep(std::time::Duration::from_millis(5)); }
        assert_eq!(c.wallpaper, Choice::Builtin(1));
        assert_ne!(c.bg, before);
        assert_eq!(shell::wallpaper::saved(), Choice::Builtin(1));
        // Esc closes it; so does the Wallpaper entry in the library open it.
        c.input(Input::Key { code: keymap::KEY_ESC, value: 1 });
        c.input(Input::Key { code: keymap::KEY_ESC, value: 0 });
        assert!(!c.shell.walls_open());
        let i = c.shell.apps.iter().position(|a| a.id == "wallpaper").unwrap();
        c.launch_app(i);
        assert!(c.shell.walls_open());
        assert!(c.launch.is_empty());
        // A picture that can't be read leaves the wallpaper as it was.
        c.set_wallpaper(Choice::File("/nonexistent.png".into()), false, true);
        assert_eq!(c.wallpaper, Choice::Builtin(1));
        assert_eq!(c.shell.wallpaper, Choice::Builtin(1));
    }

    #[test]
    fn shut_down_needs_a_second_click() {
        let mut c = Comp::new(800, 600);
        c.set_apps(apps(), vec![shell::App { id: "poweroff".into(), label: "Shut Down".into(), argv: vec!["/bin/poweroff".into()],
            confirm: Some("Click again to shut down".into()) }]);
        let pb = c.shell.power_button();
        assert!(!pb.is_empty());
        click(&mut c, pb);
        assert!(c.shell.popup_open());
        let e = c.shell.popup_entry(0);
        click(&mut c, e);
        // Asked, not run; the menu stays open.
        assert!(c.launch.is_empty() && c.shell.popup_open());
        assert_eq!(c.shell.armed, Some(0));
        click(&mut c, e);
        assert_eq!(c.launch, vec![vec!["/bin/poweroff".to_string()]]);
        assert!(!c.shell.popup_open());
        // Closing the menu forgets the first click.
        click(&mut c, pb);
        click(&mut c, e);
        c.input(Input::Key { code: keymap::KEY_ESC, value: 1 });
        c.input(Input::Key { code: keymap::KEY_ESC, value: 0 });
        click(&mut c, pb);
        assert_eq!(c.shell.armed, None);
        click(&mut c, e);
        assert_eq!(c.launch.len(), 1);
    }

    #[test]
    fn new_windows_and_moves_stay_between_the_bars() {
        let mut c = Comp::new(800, 600);
        let f = Fake::new(&mut c);
        f.req(&mut c, Request::CreateWindow { id: 1, width: 300, height: 560, title: "tall".into() }, &[]);
        f.attach_commit(&mut c, 1, 300, 560);
        let r = content(&c, 1);
        assert!(r.y - TITLE >= TOP_H);
        // Dragging the title bar down stops with it above the dock.
        c.input(Input::MoveTo { x: r.x + 20, y: r.y - 10 });
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: true });
        c.input(Input::MoveTo { x: r.x + 20, y: 599 });
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: false });
        assert!(content(&c, 1).y <= 600 - DOCK_RESERVE);
    }

    #[test]
    fn resize_by_edges() {
        let mut c = Comp::new(800, 600);
        let f = Fake::new(&mut c);
        f.req(&mut c, Request::CreateWindow { id: 1, width: 200, height: 100, title: "t".into() }, &[]);
        f.attach_commit(&mut c, 1, 200, 100);
        f.events();
        let r0 = content(&c, 1);
        assert_eq!((r0.w, r0.h), (200, 100));

        // Grab the right edge just outside the border.
        let (ex, ey) = (r0.right() + BORDER + 2, r0.y + 50);
        c.input(Input::MoveTo { x: ex, y: ey });
        assert_eq!(c.shape, CursorShape::Resize(RIGHT));
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: true });
        c.input(Input::MoveTo { x: ex + 50, y: ey });
        assert_eq!(f.configures(), vec![(250, 100)]);
        // One Configure at a time.
        c.input(Input::MoveTo { x: ex + 100, y: ey });
        assert_eq!(f.configures(), vec![]);
        // Attaching takes the size only at Commit; then the next size goes out.
        let fd = memfd(250, 100, 0x00FF00);
        f.req(&mut c, Request::Attach { id: 1, width: 250, height: 100, stride: 1000 }, &[fd.as_raw_fd()]);
        assert_eq!(content(&c, 1).w, 200);
        assert_eq!(f.configures(), vec![(300, 100)]);
        f.req(&mut c, Request::Commit { id: 1, x: 0, y: 0, w: 250, h: 100 }, &[]);
        assert_eq!(content(&c, 1), Rect::new(r0.x, r0.y, 250, 100));
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: false });
        f.attach_commit(&mut c, 1, 300, 100);
        assert_eq!(content(&c, 1), Rect::new(r0.x, r0.y, 300, 100));
        assert_eq!(f.configures(), vec![]);

        // The top left corner: the bottom right stays put; the minimum size holds.
        let r1 = content(&c, 1);
        let fr = c.windows[0].frame();
        c.input(Input::MoveTo { x: fr.x - 3, y: fr.y - 3 });
        assert_eq!(c.shape, CursorShape::Resize(LEFT | TOP));
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: true });
        c.input(Input::MoveTo { x: fr.x + 400, y: fr.y - 23 });
        assert_eq!(f.configures(), vec![(MIN_W as u32, 120)]);
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: false });
        f.attach_commit(&mut c, 1, MIN_W as u32, 120);
        let r2 = content(&c, 1);
        assert_eq!((r2.right(), r2.bottom()), (r1.right(), r1.bottom()));
        assert_eq!((r2.w, r2.h), (MIN_W, 120));
        // Off the window: the arrow again.
        c.input(Input::MoveTo { x: 700, y: 500 });
        assert_eq!(c.shape, CursorShape::Arrow);
    }

    #[test]
    fn alt_right_drag_resizes() {
        let mut c = Comp::new(800, 600);
        let f = Fake::new(&mut c);
        f.req(&mut c, Request::CreateWindow { id: 1, width: 200, height: 100, title: "t".into() }, &[]);
        f.attach_commit(&mut c, 1, 200, 100);
        f.events();
        let r = content(&c, 1);
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 1 });
        c.input(Input::MoveTo { x: r.x + 150, y: r.y + 80 });
        c.input(Input::Button { code: proto::BTN_RIGHT, pressed: true });
        c.input(Input::MoveTo { x: r.x + 190, y: r.y + 100 });
        c.input(Input::Button { code: proto::BTN_RIGHT, pressed: false });
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 0 });
        let ev = f.events();
        assert!(ev.contains(&Event::Configure { id: 1, width: 240, height: 120, state: 0 }), "{:?}", ev);
        // The client never saw the button: it was the compositor's.
        assert!(!ev.iter().any(|e| matches!(e, Event::PointerButton { .. })), "{:?}", ev);
    }

    fn states(f: &Fake) -> Vec<(u32, u32, u32)> {
        f.events().into_iter().filter_map(|e| match e { Event::Configure { width, height, state, .. } => Some((width, height, state)), _ => None }).collect()
    }

    #[test]
    fn fullscreen_and_maximise() {
        let mut c = Comp::new(800, 600);
        let f = Fake::new(&mut c);
        f.req(&mut c, Request::CreateWindow { id: 1, width: 200, height: 100, title: "t".into() }, &[]);
        f.attach_commit(&mut c, 1, 200, 100);
        f.events();
        let r0 = content(&c, 1);
        let shot = |c: &mut Comp| c.cpu_frame().to_vec();

        // Fullscreen: moved to the corner, undecorated, at once; the client is asked
        // for the screen; the top bar and dock go.
        f.req(&mut c, Request::SetMode { id: 1, mode: proto::MODE_FULLSCREEN }, &[]);
        assert_eq!(states(&f), vec![(800, 600, proto::STATE_FULLSCREEN)]);
        assert_eq!(c.windows[0].frame(), Rect::new(0, 0, 200, 100));
        f.attach_commit(&mut c, 1, 800, 600);
        assert_eq!(c.windows[0].frame(), c.screen());
        assert!(!c.bars_shown());
        assert!(!c.scene().layers.iter().any(|l| l.id == SHELL_LAYER));
        assert!(shot(&mut c)[599 * 800 + 400] == 0x123456, "the window covers the dock");
        // A click where the dock was goes to the window.
        assert_eq!(c.window_at(400, 590).map(|(_, h)| h), Some(Hit::Content));

        // Back to normal: the old place and size, the bars back.
        f.req(&mut c, Request::SetMode { id: 1, mode: proto::MODE_NORMAL }, &[]);
        assert_eq!(states(&f), vec![(200, 100, 0)]);
        f.attach_commit(&mut c, 1, 200, 100);
        assert_eq!(content(&c, 1), r0);
        assert!(c.bars_shown());
        assert!(c.scene().layers.iter().any(|l| l.id == SHELL_LAYER));

        // The maximise button: the screen between the bars, title bar kept.
        let mb = c.windows[0].max_button();
        click(&mut c, mb);
        let max = Rect::new(BORDER, TOP_H + TITLE + BORDER, 800 - 2 * BORDER, 600 - TOP_H - DOCK_RESERVE - TITLE - 2 * BORDER);
        assert_eq!(states(&f), vec![(max.w as u32, max.h as u32, proto::STATE_MAXIMIZED)]);
        f.attach_commit(&mut c, 1, max.w as u32, max.h as u32);
        assert_eq!(content(&c, 1), max);
        assert_eq!(c.windows[0].frame().y, TOP_H);
        // Its edges don't resize, its title bar doesn't move it.
        let fr = c.windows[0].frame();
        c.input(Input::MoveTo { x: fr.right() - 1, y: 300 });
        assert_eq!(c.shape, CursorShape::Arrow);
        c.input(Input::MoveTo { x: 100, y: 10 });
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: true });
        c.input(Input::MoveTo { x: 300, y: 200 });
        c.input(Input::Button { code: proto::BTN_LEFT, pressed: false });
        assert_eq!(content(&c, 1), max);
        // Fullscreen from maximised and out again: maximised.
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 1 });
        c.input(Input::Key { code: keymap::KEY_F11, value: 1 });
        c.input(Input::Key { code: keymap::KEY_F11, value: 0 });
        assert_eq!(states(&f), vec![(800, 600, proto::STATE_FULLSCREEN)]);
        f.attach_commit(&mut c, 1, 800, 600);
        c.input(Input::Key { code: keymap::KEY_F11, value: 1 });
        c.input(Input::Key { code: keymap::KEY_F11, value: 0 });
        assert_eq!(states(&f), vec![(max.w as u32, max.h as u32, proto::STATE_MAXIMIZED)]);
        f.attach_commit(&mut c, 1, max.w as u32, max.h as u32);
        // Alt+F10: back to normal, where it was.
        c.input(Input::Key { code: keymap::KEY_F10, value: 1 });
        c.input(Input::Key { code: keymap::KEY_F10, value: 0 });
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 0 });
        assert_eq!(states(&f), vec![(200, 100, 0)]);
        f.attach_commit(&mut c, 1, 200, 100);
        assert_eq!(content(&c, 1), r0);

        // A double click on the title bar maximises.
        let tb = c.windows[0].title_bar();
        click(&mut c, Rect::new(tb.x + 10, tb.y + 5, 1, 1));
        click(&mut c, Rect::new(tb.x + 10, tb.y + 5, 1, 1));
        assert_eq!(states(&f), vec![(max.w as u32, max.h as u32, proto::STATE_MAXIMIZED)]);
    }

    #[test]
    fn fullscreen_window_under_another_keeps_the_bars() {
        let mut c = Comp::new(800, 600);
        let f = Fake::new(&mut c);
        for id in [1, 2] {
            f.req(&mut c, Request::CreateWindow { id, width: 200, height: 100, title: "t".into() }, &[]);
            f.attach_commit(&mut c, id, 200, 100);
        }
        f.req(&mut c, Request::SetMode { id: 1, mode: proto::MODE_FULLSCREEN }, &[]);
        f.attach_commit(&mut c, 1, 800, 600);
        assert!(!c.bars_shown());
        // Alt+Tab to the other window: the bars are back.
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 1 });
        c.input(Input::Key { code: keymap::KEY_TAB, value: 1 });
        c.input(Input::Key { code: keymap::KEY_LEFTALT, value: 0 });
        assert_eq!(top_shown(&c), Some(2));
        assert!(c.bars_shown());
        // The app library shows over a fullscreen window.
        f.req(&mut c, Request::SetMode { id: 2, mode: proto::MODE_MINIMIZED }, &[]);
        assert!(!c.bars_shown());
        c.input(Input::Key { code: keymap::KEY_LEFTMETA, value: 1 });
        assert!(c.shell.library_open() && c.bars_shown());
    }

    #[test]
    fn resize_cursors_are_double_arrows() {
        for e in [LEFT, TOP, LEFT | TOP, RIGHT | TOP] {
            let (px, w, h, hot) = cursor_image(CursorShape::Resize(e));
            assert_eq!((w, h, hot), (RCUR, RCUR, (8, 8)));
            // Opaque at the hot spot, white inside with a black outline.
            assert_eq!(px[(8 * RCUR + 8) as usize], 0xFFFF_FFFF, "{}", e);
            assert!(px.iter().filter(|&&p| p == 0xFF00_0000).count() > 20);
        }
    }
}
