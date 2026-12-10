//! The compositor's state: clients, windows in stacking order, the pointer, focus and
//! the frame they are composited into.
//!
//! Drawing is damage-driven: anything that changes on screen adds a rectangle to
//! `damage`, and `render` recomposites only those (background, then the windows bottom
//! to top, then the cursor). Windows are drawn from the compositor's own copy of their
//! pixels, taken from the client's shared buffer on Commit.
//!
//! Decorations are drawn here: a 1-pixel border and a title bar with the title and a
//! close button. Dragging the title bar moves the window; pressing in a window raises
//! and focuses it. While a button is held after a press in a window's content, that
//! window gets all pointer events (an implicit grab, so drags leaving it still work).
//!
//! Shortcuts the compositor keeps for itself: Ctrl+Alt+Backspace quits, Alt+Tab focuses
//! the next window, Alt+F4 asks the focused one to close.
use crate::keymap::{self, Mods};
use gfx::{rgb, Canvas, Color, Rect};
use proto::{Event, Request, Socket};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

const TITLE: i32 = 24;
const BORDER: i32 = 1;
const MAX_SIZE: u32 = 8192;

const BORDER_COLOR: Color = rgb(0x1C, 0x20, 0x28);
const TITLE_FOCUSED: Color = rgb(0x4C, 0x56, 0x6A);
const TITLE_UNFOCUSED: Color = rgb(0x3B, 0x42, 0x52);
const TITLE_TEXT: Color = rgb(0xEC, 0xEF, 0xF4);
const TITLE_TEXT_DIM: Color = rgb(0x9A, 0xA3, 0xB5);
const CLOSE_HOVER: Color = rgb(0xBF, 0x61, 0x6A);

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

struct Window {
    client: usize,
    id: u32,
    title: String,
    /// Content position on screen and size.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    pixels: Vec<u32>,
    buffer: Option<Buffer>,
    mapped: bool,
}

impl Window {
    fn content(&self) -> Rect { Rect::new(self.x, self.y, self.w, self.h) }
    fn frame(&self) -> Rect { Rect::new(self.x - BORDER, self.y - TITLE - BORDER, self.w + 2 * BORDER, self.h + TITLE + 2 * BORDER) }
    fn title_bar(&self) -> Rect { Rect::new(self.x, self.y - TITLE, self.w, TITLE) }
    fn close_button(&self) -> Rect { Rect::new(self.x + self.w - TITLE + 3, self.y - TITLE + 3, TITLE - 6, TITLE - 6) }
}

struct Client { sock: Socket, name: String, dead: bool }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    /// Moving window (client, id); the pointer's offset from its content origin.
    Move { key: (usize, u32), dx: i32, dy: i32 },
    /// The close button was pressed; it closes if released over it.
    Close { key: (usize, u32) },
    /// Pointer events go to this window until every button is up.
    Grab { key: (usize, u32) },
}

pub struct Comp {
    pub width: i32,
    pub height: i32,
    frame: Vec<u32>,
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
    close_hover: Option<(usize, u32)>,
    mods: Mods,
    placed: i32,
    pub quit: bool,
}

const CURSOR: [&str; 19] = [
    "X           ", "XX          ", "X.X         ", "X..X        ", "X...X       ", "X....X      ",
    "X.....X     ", "X......X    ", "X.......X   ", "X........X  ", "X.........X ", "X......XXXXX",
    "X...X..X    ", "X..XX..X    ", "X.X  X..X   ", "XX   X..X   ", "X     X..X  ", "      X..X  ",
    "       XX   ",
];

impl Comp {
    pub fn new(width: i32, height: i32) -> Comp {
        let mut c = Comp {
            width, height, frame: vec![0; width as usize * height as usize], damage: Vec::new(), clients: Vec::new(),
            windows: Vec::new(), cx: width / 2, cy: height / 2, buttons: 0, drag: None, hover: None, focus: None,
            close_hover: None, mods: Mods::default(), placed: 0, quit: false,
        };
        c.damage(c.screen());
        c
    }

    fn screen(&self) -> Rect { Rect::new(0, 0, self.width, self.height) }
    fn damage(&mut self, r: Rect) {
        let r = r.intersect(&self.screen());
        if !r.is_empty() { self.damage.push(r); }
    }
    fn cursor_rect(&self) -> Rect { Rect::new(self.cx, self.cy, 12, 19) }

    pub fn frame(&self) -> &[u32] { &self.frame }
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
    }

    /// Clients whose sends failed are dropped here (not in the middle of input routing).
    pub fn reap_dead(&mut self) {
        let dead: Vec<usize> = self.clients.iter().enumerate().filter(|(_, c)| c.as_ref().is_some_and(|c| c.dead)).map(|(i, _)| i).collect();
        for k in dead { self.remove_client(k); }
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
                let y = (48 + TITLE + n * 32).min((self.height - height as i32 - BORDER).max(TITLE + BORDER));
                self.windows.push(Window {
                    client, id, title, x, y, w: width as i32, h: height as i32,
                    pixels: vec![0x00ECEFF4; width as usize * height as usize], buffer: None, mapped: false,
                });
            }
            Request::SetTitle { id, title } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                self.windows[i].title = title;
                let r = self.windows[i].title_bar();
                self.damage(r);
            }
            Request::Attach { id, width, height, stride } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                if fds.len() != 1 { return Err(inval("Attach needs exactly one fd")); }
                let b = Buffer::map(fds.pop().unwrap(), width, height, stride)?;
                let w = &mut self.windows[i];
                let old = w.frame();
                if (b.width, b.height) != (w.w, w.h) {
                    w.w = b.width;
                    w.h = b.height;
                    w.pixels = vec![0x00ECEFF4; b.width as usize * b.height as usize];
                }
                w.buffer = Some(b);
                let new = w.frame();
                if w.mapped { self.damage(old); self.damage(new); }
            }
            Request::Commit { id, x, y, w: dw, h: dh } => {
                let i = self.win((client, id)).ok_or_else(|| inval("no such window"))?;
                let win = &mut self.windows[i];
                let b = win.buffer.as_ref().ok_or_else(|| inval("Commit before Attach"))?;
                let r = Rect::new(x, y, dw, dh).intersect(&Rect::new(0, 0, b.width, b.height));
                for row in r.y..r.bottom() {
                    let src = &b.row(row)[r.x as usize..r.right() as usize];
                    let d = row as usize * win.w as usize + r.x as usize;
                    win.pixels[d..d + r.w as usize].copy_from_slice(src);
                }
                let first = !win.mapped;
                win.mapped = true;
                let screen_r = if first { win.frame() } else { r.offset(win.x, win.y) };
                self.damage(screen_r);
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
        }
        Ok(())
    }

    fn remove_window(&mut self, key: (usize, u32)) {
        let Some(i) = self.win(key) else { return };
        let w = self.windows.remove(i);
        if w.mapped { self.damage(w.frame()); }
        if self.hover == Some(key) { self.hover = None; }
        if self.close_hover == Some(key) { self.close_hover = None; }
        if matches!(self.drag, Some(Drag::Move { key: k, .. } | Drag::Close { key: k } | Drag::Grab { key: k }) if k == key) { self.drag = None; }
        if self.focus == Some(key) {
            self.focus = None;
            let top = self.windows.iter().rev().find(|w| w.mapped).map(|w| (w.client, w.id));
            self.set_focus(top);
        }
        self.update_hover();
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
                let r = self.windows[i].title_bar();
                self.damage(r);
                self.send(old.0, Event::Focus { id: old.1, focused: false });
            }
        }
        if let Some(new) = key {
            if let Some(i) = self.win(new) {
                let r = self.windows[i].title_bar();
                self.damage(r);
                self.send(new.0, Event::Focus { id: new.1, focused: true });
                self.focus = Some(new);
            }
        }
    }

    /// The topmost mapped window whose frame is under (x, y).
    fn window_at(&self, x: i32, y: i32) -> Option<usize> {
        self.windows.iter().rposition(|w| w.mapped && w.frame().contains(x, y))
    }

    // ---------- input ----------

    pub fn input(&mut self, ev: Input) {
        match ev {
            Input::Motion { dx, dy } => self.move_cursor(self.cx + dx, self.cy + dy),
            Input::MoveTo { x, y } => self.move_cursor(x, y),
            Input::Button { code, pressed } => self.button(code, pressed),
            Input::Scroll { delta } => {
                let target = match self.drag { Some(Drag::Grab { key }) => Some(key), _ => self.hover };
                if let Some((c, id)) = target { self.send(c, Event::Scroll { id, delta }); }
            }
            Input::Key { code, value } => self.key(code, value),
            Input::Quit => self.quit = true,
        }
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
        if let Some(Drag::Move { key, dx, dy }) = self.drag {
            if let Some(i) = self.win(key) {
                let old = self.windows[i].frame();
                // Keep the title bar reachable.
                self.windows[i].x = (x - dx).clamp(-self.windows[i].w + 40, self.width - 40);
                self.windows[i].y = (y - dy).clamp(TITLE + BORDER, self.height - 8);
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
        let close = self.window_at(x, y).filter(|&i| self.windows[i].close_button().contains(x, y)).map(|i| (self.windows[i].client, self.windows[i].id));
        if close != self.close_hover {
            for k in [self.close_hover, close].into_iter().flatten() {
                if let Some(i) = self.win(k) { let r = self.windows[i].close_button(); self.damage(r); }
            }
            self.close_hover = close;
        }
        let target = match self.drag {
            Some(Drag::Grab { key }) => self.win(key),
            Some(_) => None,
            None => self.window_at(x, y).filter(|&i| self.windows[i].content().contains(x, y)),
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
                let Some(i) = self.window_at(self.cx, self.cy) else {
                    return;
                };
                let key = (self.windows[i].client, self.windows[i].id);
                self.raise(i);
                let i = self.windows.len() - 1;
                self.set_focus(Some(key));
                let w = &self.windows[i];
                if w.close_button().contains(self.cx, self.cy) {
                    self.drag = Some(Drag::Close { key });
                } else if !w.content().contains(self.cx, self.cy) {
                    self.drag = Some(Drag::Move { key, dx: self.cx - w.x, dy: self.cy - w.y });
                } else {
                    self.drag = Some(Drag::Grab { key });
                    self.update_hover();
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
            Some(Drag::Close { key }) if self.buttons == 0 => {
                self.drag = None;
                if self.win(key).is_some_and(|i| self.windows[i].close_button().contains(self.cx, self.cy)) {
                    self.send(key.0, Event::CloseRequest { id: key.1 });
                }
            }
            Some(Drag::Move { .. }) if self.buttons == 0 => { self.drag = None; self.update_hover(); }
            _ => {}
        }
    }

    fn key(&mut self, code: u32, value: u32) {
        self.mods.update(code, value);
        let m = self.mods.bits();
        if value != 0 {
            let (ctrl, alt) = (m & proto::MOD_CTRL != 0, m & proto::MOD_ALT != 0);
            if ctrl && alt && code == keymap::KEY_BACKSPACE { self.quit = true; return; }
            if alt && code == keymap::KEY_TAB && value == 1 {
                // Focus the bottom window and raise it (cycles through all of them).
                if let Some(i) = self.windows.iter().position(|w| w.mapped) {
                    let key = (self.windows[i].client, self.windows[i].id);
                    self.raise(i);
                    self.set_focus(Some(key));
                }
                return;
            }
            if alt && code == keymap::KEY_F4 && value == 1 {
                if let Some((c, id)) = self.focus { self.send(c, Event::CloseRequest { id }); }
                return;
            }
        }
        if let Some((c, id)) = self.focus {
            let text = if value == 0 { String::new() } else { keymap::text(code, m) };
            self.send(c, Event::Key { id, code, value, mods: m, text });
        }
    }

    // ---------- drawing ----------

    /// Recomposite what is damaged; returns those rectangles (for the backend).
    pub fn render(&mut self) -> Vec<Rect> {
        let mut damage = std::mem::take(&mut self.damage);
        if damage.is_empty() { return damage; }
        // Many small rectangles cost more than their bounding box.
        if damage.len() > 32 { damage = vec![damage.iter().fold(Rect::default(), |a, r| a.union(r))]; }
        let (w, h) = (self.width, self.height);
        let mut frame = std::mem::take(&mut self.frame);
        {
            let mut c = Canvas::new(&mut frame, w, h, w as usize);
            for r in &damage {
                c.set_clip(*r);
                self.draw_background(&mut c, *r);
                for win in &self.windows {
                    if win.mapped && !win.frame().intersect(r).is_empty() { self.draw_window(&mut c, win, *r); }
                }
                self.draw_cursor(&mut c);
            }
        }
        self.frame = frame;
        damage
    }

    fn draw_background(&self, c: &mut Canvas, r: Rect) {
        // A vertical gradient, one fill per row.
        for y in r.y..r.bottom() {
            let t = y * 255 / self.height.max(1);
            let col = rgb((0x2E + t * 0x10 / 255) as u8, (0x34 + t * 0x08 / 255) as u8, (0x40 + t * 0x18 / 255) as u8);
            c.fill(Rect::new(r.x, y, r.w, 1), col);
        }
    }

    fn draw_window(&self, c: &mut Canvas, w: &Window, clip: Rect) {
        let key = (w.client, w.id);
        let focused = self.focus == Some(key);
        c.outline(w.frame(), BORDER_COLOR);
        let tb = w.title_bar();
        c.fill(tb, if focused { TITLE_FOCUSED } else { TITLE_UNFOCUSED });
        let cb = w.close_button();
        if self.close_hover == Some(key) { c.fill(cb, CLOSE_HOVER); }
        // The title, clipped so it can't run under the close button.
        let old = c.set_clip(clip.intersect(&Rect::new(tb.x + 8, tb.y, cb.x - tb.x - 12, TITLE)));
        c.text(tb.x + 8, tb.y + (TITLE - 16) / 2, &w.title, if focused { TITLE_TEXT } else { TITLE_TEXT_DIM });
        c.set_clip(old);
        // The close button's X.
        let col = if focused || self.close_hover == Some(key) { TITLE_TEXT } else { TITLE_TEXT_DIM };
        for i in 4..cb.w - 4 {
            c.fill(Rect::new(cb.x + i, cb.y + i, 2, 1), col);
            c.fill(Rect::new(cb.x + cb.w - 2 - i, cb.y + i, 2, 1), col);
        }
        c.blit(w.x, w.y, &w.pixels, w.w, w.h, w.w as usize);
    }

    fn draw_cursor(&self, c: &mut Canvas) {
        for (dy, row) in CURSOR.iter().enumerate() {
            for (dx, ch) in row.bytes().enumerate() {
                let col = match ch { b'X' => 0x000000, b'.' => 0xFFFFFF, _ => continue };
                c.fill(Rect::new(self.cx + dx as i32, self.cy + dy as i32, 1, 1), col);
            }
        }
    }

    /// Write the frame as a binary PPM.
    pub fn screenshot(&self, path: &str) -> io::Result<()> {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        out.reserve(self.frame.len() * 3);
        for &p in &self.frame { out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]); }
        std::fs::write(path, out)
    }
}
