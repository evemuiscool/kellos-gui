//! A terminal: a shell on a pseudo-terminal, in a window.
//!
//!   term [-e PROGRAM ARGS...]     (default: $SHELL, else /bin/bash, else /bin/sh)
//!
//! Shift+PgUp / Shift+PgDn and the wheel scroll back, as does the scrollbar on the right
//! (drag its thumb, or click above or below it for a page); typing goes back to the bottom.
//! Resizing the window resizes the terminal (the program gets SIGWINCH). The window
//! closes when the program exits.
mod pty;
mod vt;

use client::{rgb, Color, Connection, Event, Rect, Window};
use client::{gfx, proto};
use proto::{MOD_ALT, MOD_CTRL, MOD_SHIFT};
use vt::{Cell, Col, Term};

const PAD: i32 = 4;
const BG: Color = rgb(0x1E, 0x22, 0x2A);
const FG: Color = rgb(0xD8, 0xDE, 0xE9);
const CURSOR: Color = rgb(0xEB, 0xCB, 0x8B);
/// The scrollbar: its width, track and thumb.
const SB_W: i32 = 10;
const SB_TRACK: Color = rgb(0x24, 0x29, 0x33);
const SB_THUMB: Color = rgb(0x4C, 0x56, 0x6A);
const SB_THUMB_ACTIVE: Color = rgb(0x6C, 0x78, 0x90);

fn cell_size() -> (i32, i32) { let f = gfx::font(); (f.width, f.height) }

/// Grid size for a window content size.
fn grid_for(w: i32, h: i32) -> (usize, usize) {
    let (cw, ch) = cell_size();
    (((w - 2 * PAD - SB_W) / cw).max(2) as usize, ((h - 2 * PAD) / ch).max(1) as usize)
}

fn color(c: Col, default: Color, bold: bool) -> Color {
    match c {
        Col::Default => default,
        // Bold brightens the eight base colours, as most terminals do.
        Col::Idx(i) if bold && i < 8 => vt::palette(i + 8),
        Col::Idx(i) => vt::palette(i),
        Col::Rgb(v) => v,
    }
}

fn dim(c: Color) -> Color {
    let ch = |s: u32| ((c >> s & 0xFF) * 2 / 3) << s;
    ch(16) | ch(8) | ch(0)
}

struct App {
    win: Window,
    term: Term,
    pty: pty::Pty,
    /// Lines scrolled back (0: the live screen).
    back: usize,
    focused: bool,
    /// Rows to redraw (screen rows of the view).
    dirty: Vec<bool>,
    /// Where the cursor was drawn (to erase it).
    drawn_cursor: Option<(usize, usize)>,
    /// What the scrollbar last showed: (scrollback lines, back, thumb grabbed, height).
    drawn_sb: Option<(usize, usize, bool, i32)>,
    /// Dragging the thumb: where in it the pointer grabbed it.
    sb_drag: Option<i32>,
    pointer: (i32, i32),
}

impl App {
    /// Scrollback lines the view can go back through (none on the alternate screen).
    fn sb_len(&self) -> usize { if self.term.alt_screen() { 0 } else { self.term.scrollback.len() } }

    /// The scrollbar's thumb, if there is anything to scroll.
    fn thumb(&self) -> Option<Rect> {
        let n = self.sb_len();
        if n == 0 { return None; }
        let h = self.win.height();
        let rows = self.term.rows;
        let th = ((h as i64 * rows as i64 / (n + rows) as i64) as i32).clamp(24.min(h), h);
        let y = ((h - th) as i64 * (n - self.back.min(n)) as i64 / n as i64) as i32;
        Some(Rect::new(self.win.width() - SB_W + 2, y, SB_W - 4, th))
    }

    /// Scroll so the thumb's top is at `y`.
    fn drag_thumb(&mut self, y: i32) {
        let (Some(t), n) = (self.thumb(), self.sb_len()) else { return };
        let room = (self.win.height() - t.h).max(1);
        let pos = y.clamp(0, room);
        let back = n as i64 - (pos as i64 * n as i64 + room as i64 / 2) / room as i64;
        self.scroll_view(back as isize - self.back as isize);
    }

    fn draw(&mut self) -> Option<Rect> {
        let (cw, chh) = cell_size();
        let td = self.term.take_dirty();
        for (d, t) in self.dirty.iter_mut().zip(td) { *d |= t; }
        // The cursor's old and new rows.
        let cur = (self.back == 0 && self.term.cursor_visible).then(|| (self.term.x.min(self.term.cols - 1), self.term.y));
        if self.drawn_cursor != cur {
            for (_, y) in [self.drawn_cursor, cur].into_iter().flatten() { if let Some(d) = self.dirty.get_mut(y) { *d = true; } }
        }
        let (w, h) = (self.win.width(), self.win.height());
        let mut damage: Option<Rect> = None;
        let font = gfx::font();
        let rows = self.term.rows;
        let all = self.dirty.iter().all(|&d| d);
        let mut c = self.win.canvas();
        if all {
            // Including the padding and what is left over past the last cell.
            c.fill(Rect::new(0, 0, w, h), BG);
            damage = Some(Rect::new(0, 0, w, h));
        }
        for y in 0..rows {
            if !self.dirty[y] { continue; }
            self.dirty[y] = false;
            let py = PAD + y as i32 * chh;
            let row = self.term.view_row(y, self.back);
            for (x, cell) in row.iter().enumerate() {
                let px = PAD + x as i32 * cw;
                let is_cursor = cur == Some((x, y));
                draw_cell(&mut c, font, px, py, cell, is_cursor, self.focused);
            }
            let r = Rect::new(0, py, w, chh);
            damage = Some(damage.map_or(r, |d| d.union(&r)));
        }
        self.drawn_cursor = cur;
        let sb = (self.sb_len(), self.back, self.sb_drag.is_some(), h);
        if all || self.drawn_sb != Some(sb) {
            let thumb = self.thumb();
            let mut c = self.win.canvas();
            let r = Rect::new(w - SB_W, 0, SB_W, h);
            c.fill(r, SB_TRACK);
            if let Some(t) = thumb { c.fill(t, if sb.2 { SB_THUMB_ACTIVE } else { SB_THUMB }); }
            self.drawn_sb = Some(sb);
            damage = Some(damage.map_or(r, |d| d.union(&r)));
        }
        damage
    }

    fn scroll_view(&mut self, lines: isize) {
        let max = self.term.scrollback.len() as isize;
        let b = (self.back as isize + lines).clamp(0, max) as usize;
        if b != self.back { self.back = b; self.dirty.iter_mut().for_each(|d| *d = true); }
    }

    fn key(&mut self, code: u32, mods: u32, text: &str) -> std::io::Result<()> {
        let shift = mods & MOD_SHIFT != 0;
        let page = self.term.rows as isize / 2;
        match code {
            KEY_PAGEUP if shift => { self.scroll_view(page); return Ok(()); }
            KEY_PAGEDOWN if shift => { self.scroll_view(-page); return Ok(()); }
            _ => {}
        }
        let bytes = key_bytes(code, mods, text, self.term.app_cursor);
        if bytes.is_empty() { return Ok(()); }
        self.scroll_view(-(self.back as isize));
        self.pty.write(&bytes)
    }
}

fn draw_cell(c: &mut gfx::Canvas, font: &gfx::Font, px: i32, py: i32, cell: &Cell, cursor: bool, focused: bool) {
    let (cw, ch) = (font.width, font.height);
    let bold = cell.flags & vt::BOLD != 0;
    let mut fg = color(cell.fg, FG, bold);
    let mut bg = color(cell.bg, BG, false);
    if cell.flags & vt::REVERSE != 0 { std::mem::swap(&mut fg, &mut bg); }
    if cell.flags & vt::DIM != 0 { fg = dim(fg); }
    if cursor && focused { fg = bg; bg = CURSOR; }
    let r = Rect::new(px, py, cw, ch);
    c.fill(r, bg);
    if cell.ch != ' ' && cell.flags & vt::INVISIBLE == 0 {
        let g = font.glyph(cell.ch);
        c.bitmap(px, py, g, cw, ch, fg);
        if bold { c.bitmap(px + 1, py, g, cw - 1, ch, fg); }
    }
    if cell.flags & vt::UNDERLINE != 0 { c.fill(Rect::new(px, py + ch - 2, cw, 1), fg); }
    if cell.flags & vt::STRIKE != 0 { c.fill(Rect::new(px, py + ch / 2, cw, 1), fg); }
    if cursor && !focused { c.outline(r, CURSOR); }
}

// Evdev key codes.
const KEY_ESC: u32 = 1;
const KEY_MINUS: u32 = 12;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_LEFTBRACE: u32 = 26;
const KEY_RIGHTBRACE: u32 = 27;
const KEY_ENTER: u32 = 28;
const KEY_BACKSLASH: u32 = 43;
const KEY_SLASH: u32 = 53;
const KEY_SPACE: u32 = 57;
const KEY_2: u32 = 3;
const KEY_6: u32 = 7;
const KEY_F1: u32 = 59;
const KEY_F10: u32 = 68;
const KEY_F11: u32 = 87;
const KEY_F12: u32 = 88;
const KEY_KPENTER: u32 = 96;
const KEY_HOME: u32 = 102;
const KEY_UP: u32 = 103;
const KEY_PAGEUP: u32 = 104;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DOWN: u32 = 108;
const KEY_PAGEDOWN: u32 = 109;
const KEY_INSERT: u32 = 110;
const KEY_DELETE: u32 = 111;

/// What a key sends to the program (xterm's encoding).
fn key_bytes(code: u32, mods: u32, text: &str, app_cursor: bool) -> Vec<u8> {
    let (shift, ctrl, alt) = (mods & MOD_SHIFT != 0, mods & MOD_CTRL != 0, mods & MOD_ALT != 0);
    // xterm's modifier parameter: 1 + shift + 2 alt + 4 ctrl.
    let m = 1 + shift as u32 + 2 * alt as u32 + 4 * ctrl as u32;
    let cursor = |c: char| -> Vec<u8> {
        if m > 1 { format!("\x1b[1;{}{}", m, c).into_bytes() }
        else if app_cursor { format!("\x1bO{}", c).into_bytes() }
        else { format!("\x1b[{}", c).into_bytes() }
    };
    let tilde = |n: u32| -> Vec<u8> { if m > 1 { format!("\x1b[{};{}~", n, m).into_bytes() } else { format!("\x1b[{}~", n).into_bytes() } };
    let ss3 = |c: char| -> Vec<u8> { if m > 1 { format!("\x1b[1;{}{}", m, c).into_bytes() } else { format!("\x1bO{}", c).into_bytes() } };
    let esc = |mut v: Vec<u8>| { if alt { v.insert(0, 0x1b); } v };
    match code {
        KEY_UP => cursor('A'),
        KEY_DOWN => cursor('B'),
        KEY_RIGHT => cursor('C'),
        KEY_LEFT => cursor('D'),
        KEY_HOME => cursor('H'),
        KEY_END => cursor('F'),
        KEY_INSERT => tilde(2),
        KEY_DELETE => tilde(3),
        KEY_PAGEUP => tilde(5),
        KEY_PAGEDOWN => tilde(6),
        c @ KEY_F1..=KEY_F10 => match c - KEY_F1 {
            0 => ss3('P'), 1 => ss3('Q'), 2 => ss3('R'), 3 => ss3('S'),
            n => tilde([15, 17, 18, 19, 20, 21][n as usize - 4]),
        },
        KEY_F11 => tilde(23),
        KEY_F12 => tilde(24),
        KEY_TAB if shift => b"\x1b[Z".to_vec(),
        KEY_BACKSPACE => esc(vec![if ctrl { 0x08 } else { 0x7f }]),
        KEY_ENTER | KEY_KPENTER => esc(vec![b'\r']),
        KEY_ESC => vec![0x1b],
        // Control characters the compositor's text leaves out.
        KEY_SPACE | KEY_2 if ctrl => esc(vec![0]),
        KEY_LEFTBRACE if ctrl => esc(vec![0x1b]),
        KEY_BACKSLASH if ctrl => esc(vec![0x1c]),
        KEY_RIGHTBRACE if ctrl => esc(vec![0x1d]),
        KEY_6 if ctrl => esc(vec![0x1e]),
        KEY_MINUS | KEY_SLASH if ctrl => esc(vec![0x1f]),
        _ if !text.is_empty() => esc(text.as_bytes().to_vec()),
        _ => Vec::new(),
    }
}

fn shell() -> Vec<String> {
    let mut a = std::env::args().skip(1);
    if a.next().as_deref() == Some("-e") {
        let v: Vec<String> = a.collect();
        if !v.is_empty() { return v; }
    }
    if let Ok(s) = std::env::var("SHELL") {
        // rust-os sets SHELL=/bin/sh even when there is bash: prefer it.
        if s != "/bin/sh" && std::path::Path::new(&s).exists() { return vec![s]; }
    }
    for s in ["/bin/bash", "/bin/sh"] {
        if std::path::Path::new(s).exists() { return vec![s.into()]; }
    }
    vec!["/bin/sh".into()]
}

fn main() -> std::io::Result<()> {
    let argv = shell();
    let mut conn = Connection::connect("term")?;
    let (cw, ch) = cell_size();
    let (cols, rows) = (80, 25);
    let (w, h) = (cols * cw + 2 * PAD + SB_W, rows * ch + 2 * PAD);
    let title = argv[0].rsplit('/').next().unwrap_or("term").to_string();
    let win = conn.create_window(&title, w as u32, h as u32)?;
    let pty = match pty::Pty::spawn(&argv, cols as u16, rows as u16) {
        Ok(p) => p,
        Err(e) => { eprintln!("term: can't start {}: {}", argv[0], e); return Err(e); }
    };
    let mut app = App { win, term: Term::new(cols as usize, rows as usize), pty, back: 0, focused: false,
        dirty: vec![true; rows as usize], drawn_cursor: None, drawn_sb: None, sb_drag: None, pointer: (0, 0) };
    let mut buf = vec![0u8; 64 * 1024];
    let mut alive = true;
    loop {
        // Show what changed, unless the last frame is still being taken.
        if !app.win.waiting() {
            if let Some(t) = app.term.title.take() { app.win.set_title(&conn, if t.is_empty() { &title } else { &t })?; }
            if let Some(r) = app.draw() { app.win.commit(&conn, r)?; }
        }
        if !alive { break; }
        let mut p = [
            libc::pollfd { fd: conn.fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: app.pty.fd(), events: libc::POLLIN, revents: 0 },
        ];
        let r = unsafe { libc::poll(p.as_mut_ptr(), 2, -1) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(e);
        }
        if p[1].revents != 0 {
            // A bounded amount per turn, so input and frames keep flowing under a flood.
            for _ in 0..16 {
                match app.pty.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => app.term.feed(&buf[..n]),
                    Err(_) => { alive = false; break; }
                }
            }
            if !app.term.replies.is_empty() {
                let r = std::mem::take(&mut app.term.replies);
                let _ = app.pty.write(&r);
            }
            if app.back > 0 && !app.term.alt_screen() {
                // Keep the scrolled-back view still while output arrives: redraw it all.
                app.dirty.iter_mut().for_each(|d| *d = true);
            }
        }
        if p[0].revents != 0 {
            while let Some(e) = match conn.wait_event(0) {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => return Ok(()),
                Err(e) => return Err(e),
            } {
                if !app.win.handle(&e) { continue; }
                if app.win.configure(&conn, &e)? {
                    let (c, r) = grid_for(app.win.width(), app.win.height());
                    app.term.resize(c, r);
                    app.back = app.back.min(app.term.scrollback.len());
                    app.dirty = vec![true; r];
                    app.drawn_cursor = None;
                    app.drawn_sb = None;
                    let _ = app.pty.resize(c as u16, r as u16);
                    continue;
                }
                match e {
                    Event::CloseRequest { .. } => {
                        // Hang up on the program (closing the master sends SIGHUP).
                        let _ = app.pty.child.kill();
                        return Ok(());
                    }
                    Event::Focus { focused, .. } => {
                        app.focused = focused;
                        if let Some((_, y)) = app.drawn_cursor { app.dirty[y] = true; }
                        app.drawn_cursor = None;
                    }
                    Event::Key { code, value, mods, ref text, .. } if value != 0 => app.key(code, mods, text)?,
                    Event::PointerMotion { x, y, .. } => {
                        app.pointer = (x, y);
                        if let Some(off) = app.sb_drag { app.drag_thumb(y - off); }
                    }
                    Event::PointerButton { button: proto::BTN_LEFT, pressed: false, .. } => {
                        if app.sb_drag.take().is_some() { app.drawn_sb = None; }
                    }
                    Event::PointerButton { button: proto::BTN_LEFT, pressed: true, .. } if app.pointer.0 >= app.win.width() - SB_W => {
                        let y = app.pointer.1;
                        if let Some(t) = app.thumb() {
                            let page = app.term.rows as isize - 1;
                            if y < t.y { app.scroll_view(page); }
                            else if y >= t.bottom() { app.scroll_view(-page); }
                            else { app.sb_drag = Some(y - t.y); app.drawn_sb = None; }
                        }
                    }
                    Event::Scroll { delta, .. } => {
                        if app.term.alt_screen() {
                            // Full-screen programs get arrow keys (xterm's alternateScroll).
                            let k = if delta > 0 { KEY_UP } else { KEY_DOWN };
                            for _ in 0..delta.unsigned_abs() * 3 { app.pty.write(&key_bytes(k, 0, "", app.term.app_cursor))?; }
                        } else {
                            app.scroll_view(delta as isize * 3);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let _ = app.win.destroy(&conn);
    let _ = app.pty.child.wait();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key_bytes(KEY_UP, 0, "", false), b"\x1b[A");
        assert_eq!(key_bytes(KEY_UP, 0, "", true), b"\x1bOA");
        assert_eq!(key_bytes(KEY_LEFT, MOD_CTRL, "", true), b"\x1b[1;5D");
        assert_eq!(key_bytes(KEY_DELETE, 0, "", false), b"\x1b[3~");
        assert_eq!(key_bytes(KEY_F1, 0, "", false), b"\x1bOP");
        assert_eq!(key_bytes(KEY_F1 + 4, 0, "", false), b"\x1b[15~");
        assert_eq!(key_bytes(30, MOD_ALT, "a", false), b"\x1ba");
        assert_eq!(key_bytes(46, MOD_CTRL, "\x03", false), b"\x03");
        assert_eq!(key_bytes(KEY_LEFTBRACE, MOD_CTRL, "", false), b"\x1b");
        assert_eq!(key_bytes(KEY_TAB, MOD_SHIFT, "\t", false), b"\x1b[Z");
        assert_eq!(key_bytes(KEY_ENTER, 0, "\r", false), b"\r");
        assert_eq!(key_bytes(42, MOD_SHIFT, "", false), b"", "a modifier alone sends nothing");
    }
}
