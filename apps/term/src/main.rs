//! A terminal: a shell on a pseudo-terminal, in a window.
//!
//!   term [-e PROGRAM ARGS...]     (default: $SHELL, else /bin/bash, else /bin/sh)
//!
//! Shift+PgUp / Shift+PgDn and the wheel scroll back, as does the scrollbar on the right
//! (drag its thumb, or click above or below it for a page); typing goes back to the bottom.
//! Resizing the window resizes the terminal (the program gets SIGWINCH). The window
//! closes when the program exits.
//!
//! Copy and paste: drag to select (double click: a word or URL, triple click: a line;
//! Shift+click extends). Ctrl+Shift+C copies, as does Ctrl+C while there is a selection;
//! Ctrl+Shift+V, Shift+Insert or the middle button pastes. The right button copies the
//! selection, or pastes if there is none. Lines the terminal wrapped are joined when
//! copied, so a long URL comes out whole. Programs can set the clipboard with OSC 52.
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
/// Selected text's background.
const SEL_BG: Color = rgb(0x43, 0x4C, 0x5E);
/// Clicks closer together than this make a double / triple click.
const MULTI_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

/// A cell: (line as `Term::line` numbers it, column).
type Pos = (u64, usize);

#[derive(Clone, Copy, PartialEq)]
enum Unit { Char, Word, Line }

/// The selection: from `anchor` to `head`, both cells included, whole words or lines
/// as `unit` says.
#[derive(Clone, Copy, PartialEq)]
struct Sel { anchor: Pos, head: Pos, unit: Unit }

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
    /// Where the left button went down (a drag from there selects).
    drag_anchor: Pos,
    sel: Option<Sel>,
    /// The left button is down, selecting.
    selecting: bool,
    /// The last left click: when, where, and how many in a row (1..=3).
    last_click: Option<(std::time::Instant, Pos, u32)>,
    shift: bool,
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
        let span = self.sel_span();
        let (pushed, back) = (self.term.pushed, self.back as u64);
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
            let line = (pushed + y as u64).saturating_sub(back);
            for (x, cell) in row.iter().enumerate() {
                let px = PAD + x as i32 * cw;
                let is_cursor = cur == Some((x, y));
                let selected = span.is_some_and(|(a, b)| a <= (line, x) && (line, x) <= b);
                draw_cell(&mut c, font, px, py, cell, is_cursor, self.focused, selected);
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

    fn key(&mut self, conn: &mut Connection, code: u32, mods: u32, text: &str) -> std::io::Result<()> {
        let shift = mods & MOD_SHIFT != 0;
        let ctrl = mods & MOD_CTRL != 0 && mods & MOD_ALT == 0;
        let page = self.term.rows as isize / 2;
        match code {
            KEY_PAGEUP if shift => { self.scroll_view(page); return Ok(()); }
            KEY_PAGEDOWN if shift => { self.scroll_view(-page); return Ok(()); }
            KEY_C if ctrl && shift => { self.copy(conn)?; return Ok(()); }
            // Ctrl+C copies while there is a selection, else interrupts as ever.
            KEY_C if ctrl && self.sel.is_some() => { self.copy(conn)?; self.set_sel(None); return Ok(()); }
            KEY_V if ctrl && shift => return self.paste(conn),
            KEY_INSERT if shift && !ctrl => return self.paste(conn),
            _ => {}
        }
        let bytes = key_bytes(code, mods, text, self.term.app_cursor);
        if bytes.is_empty() { return Ok(()); }
        self.set_sel(None);
        self.scroll_view(-(self.back as isize));
        self.pty.write(&bytes)
    }

    // ---------- selection ----------

    /// The line shown on view row `y`.
    fn line_of(&self, y: usize) -> u64 { (self.term.pushed + y as u64).saturating_sub(self.back as u64) }

    /// The cell under a point of the window (clamped to the grid).
    fn cell_at(&self, (x, y): (i32, i32)) -> Pos {
        let (cw, ch) = cell_size();
        let col = ((x - PAD).max(0) / cw).min(self.term.cols as i32 - 1) as usize;
        let row = ((y - PAD).max(0) / ch).min(self.term.rows as i32 - 1) as usize;
        (self.line_of(row), col)
    }

    fn wraps(&self, l: u64) -> bool { wraps(&self.term, l) }

    fn word_at(&self, p: Pos) -> (Pos, Pos) { word_at(&self.term, p) }

    /// The selected cells, as (first, last), both included.
    fn sel_span(&self) -> Option<(Pos, Pos)> {
        let s = self.sel?;
        let (a, b) = if s.anchor <= s.head { (s.anchor, s.head) } else { (s.head, s.anchor) };
        let cols = self.term.cols;
        Some(match s.unit {
            Unit::Char => (a, b),
            Unit::Word => (self.word_at(a).0, self.word_at(b).1),
            Unit::Line => {
                // Whole lines, with the rows they wrapped over.
                let mut a = a.0;
                while a > 0 && self.wraps(a - 1) { a -= 1; }
                let mut b = b.0;
                while self.wraps(b) && self.term.line(b + 1).is_some() { b += 1; }
                ((a, 0), (b, cols - 1))
            }
        })
    }

    /// Change the selection, redrawing the rows it covered and covers.
    fn set_sel(&mut self, sel: Option<Sel>) {
        if sel == self.sel { return; }
        let old = self.sel_span();
        self.sel = sel;
        let new = self.sel_span();
        for (a, b) in [old, new].into_iter().flatten() {
            for y in 0..self.term.rows {
                let l = self.line_of(y);
                if a.0 <= l && l <= b.0 { self.dirty[y] = true; }
            }
        }
    }

    fn sel_text(&self) -> String { self.sel_span().map_or_else(String::new, |(a, b)| text_between(&self.term, a, b)) }

    fn copy(&self, conn: &Connection) -> std::io::Result<()> {
        let t = self.sel_text();
        if t.is_empty() { return Ok(()); }
        conn.set_clipboard(&t)
    }

    fn paste(&mut self, conn: &mut Connection) -> std::io::Result<()> {
        let t = conn.get_clipboard()?;
        let bytes = paste_bytes(&t, self.term.bracketed_paste);
        if bytes.is_empty() { return Ok(()); }
        self.set_sel(None);
        self.scroll_view(-(self.back as isize));
        self.pty.write(&bytes)
    }

    /// The left button went down at the pointer.
    fn press(&mut self) {
        let p = self.cell_at(self.pointer);
        let now = std::time::Instant::now();
        let n = match self.last_click {
            Some((t, q, n)) if now - t < MULTI_CLICK && q == p => n % 3 + 1,
            _ => 1,
        };
        self.last_click = Some((now, p, n));
        self.selecting = true;
        let sel = match n {
            // Shift+click: stretch the selection there.
            1 if self.shift => self.sel.map(|s| Sel { head: p, ..s }),
            1 => None,
            2 => Some(Sel { anchor: p, head: p, unit: Unit::Word }),
            _ => Some(Sel { anchor: p, head: p, unit: Unit::Line }),
        };
        self.set_sel(sel);
        self.drag_anchor = p;
    }

    /// The pointer moved with the left button down.
    fn drag(&mut self) {
        // Past the top or bottom: scroll that way.
        let h = self.win.height();
        if self.pointer.1 < 0 { self.scroll_view(1); } else if self.pointer.1 >= h { self.scroll_view(-1); }
        let p = self.cell_at(self.pointer);
        let sel = match self.sel {
            Some(s) => Sel { head: p, ..s },
            None if p != self.drag_anchor => Sel { anchor: self.drag_anchor, head: p, unit: Unit::Char },
            None => return,
        };
        self.set_sel(Some(sel));
    }

}

fn is_space(t: &Term, (l, x): Pos) -> bool { t.line(l).and_then(|r| r.get(x)).is_none_or(|c| c.ch == ' ') }

/// Line `l` goes on into the next (the terminal wrapped it).
fn wraps(t: &Term, l: u64) -> bool { t.line(l).and_then(|r| r.last()).is_some_and(|c| c.flags & vt::WRAPPED != 0) }

/// The word (anything but blanks: a URL too, over wrapped lines) at `p`, as (start, end);
/// on a blank, the run of blanks.
fn word_at(t: &Term, p: Pos) -> (Pos, Pos) {
    let cols = t.cols;
    let space = is_space(t, p);
    let same = |q: Pos| is_space(t, q) == space;
    let (mut a, mut b) = (p, p);
    loop {
        let prev = if a.1 > 0 { (a.0, a.1 - 1) } else if a.0 > 0 && wraps(t, a.0 - 1) { (a.0 - 1, cols - 1) } else { break };
        if !same(prev) { break; }
        a = prev;
    }
    loop {
        let next = if b.1 + 1 < cols { (b.0, b.1 + 1) } else if wraps(t, b.0) { (b.0 + 1, 0) } else { break };
        if t.line(next.0).is_none() || !same(next) { break; }
        b = next;
    }
    (a, b)
}

/// The text from cell `a` to cell `b` (both included). Rows the terminal wrapped are
/// joined; others end in a newline, without their trailing blanks.
fn text_between(t: &Term, a: Pos, b: Pos) -> String {
    let mut out = String::new();
    for l in a.0..=b.0 {
        let Some(row) = t.line(l) else { continue };
        let from = if l == a.0 { a.1 } else { 0 };
        let to = if l == b.0 { b.1 + 1 } else { row.len() };
        let text: String = row[from.min(row.len())..to.min(row.len())].iter().map(|c| c.ch).collect();
        if l < b.0 && wraps(t, l) {
            out.push_str(&text);
        } else {
            out.push_str(text.trim_end());
            if l < b.0 { out.push('\n'); }
        }
    }
    out
}

/// What a paste sends: newlines as Enter, and between the bracketed-paste marks if the
/// program asked for them (with any end mark inside taken out, so the text can't end
/// the paste early).
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let t = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed { return t.into_bytes(); }
    let t = t.replace("\x1b[201~", "");
    if t.is_empty() { return Vec::new(); }
    format!("\x1b[200~{}\x1b[201~", t).into_bytes()
}

#[allow(clippy::too_many_arguments)]
fn draw_cell(c: &mut gfx::Canvas, font: &gfx::Font, px: i32, py: i32, cell: &Cell, cursor: bool, focused: bool, selected: bool) {
    let (cw, ch) = (font.width, font.height);
    let bold = cell.flags & vt::BOLD != 0;
    let mut fg = color(cell.fg, FG, bold);
    let mut bg = color(cell.bg, BG, false);
    if cell.flags & vt::REVERSE != 0 { std::mem::swap(&mut fg, &mut bg); }
    if cell.flags & vt::DIM != 0 { fg = dim(fg); }
    if selected { bg = SEL_BG; if fg == SEL_BG { fg = FG; } }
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
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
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
        // kellos sets SHELL=/bin/sh even when there is bash: prefer it.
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
        dirty: vec![true; rows as usize], drawn_cursor: None, drawn_sb: None, sb_drag: None, pointer: (0, 0),
        drag_anchor: (0, 0), sel: None, selecting: false, last_click: None, shift: false };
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
            if let Some(t) = app.term.clipboard.take() { conn.set_clipboard(&t)?; }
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
                    app.sel = None;
                    app.selecting = false;
                    let _ = app.pty.resize(c as u16, r as u16);
                    continue;
                }
                if let Event::Key { mods, .. } = e { app.shift = mods & MOD_SHIFT != 0; }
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
                    Event::Key { code, value, mods, ref text, .. } if value != 0 => app.key(&mut conn, code, mods, text)?,
                    Event::PointerMotion { x, y, .. } => {
                        app.pointer = (x, y);
                        if let Some(off) = app.sb_drag { app.drag_thumb(y - off); }
                        else if app.selecting { app.drag(); }
                    }
                    Event::PointerButton { button: proto::BTN_LEFT, pressed: false, .. } => {
                        if app.sb_drag.take().is_some() { app.drawn_sb = None; }
                        app.selecting = false;
                    }
                    Event::PointerButton { button: proto::BTN_MIDDLE, pressed: true, .. } => app.paste(&mut conn)?,
                    Event::PointerButton { button: proto::BTN_RIGHT, pressed: true, .. } => {
                        if app.sel.is_some() { app.copy(&conn)?; app.set_sel(None); } else { app.paste(&mut conn)?; }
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
                    Event::PointerButton { button: proto::BTN_LEFT, pressed: true, .. } => app.press(),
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

    #[test]
    fn copy_joins_wrapped_lines() {
        let mut t = Term::new(10, 3);
        let url = "https://claude.ai/oauth?code=abc";
        t.feed(format!("$ x\r\n{}\r\nok  \r\n", url).as_bytes());
        // The URL took lines 1..=4; four lines went to the scrollback.
        assert_eq!(t.pushed, 4);
        let n = 1u64;
        assert!(wraps(&t, n) && wraps(&t, n + 2) && !wraps(&t, n + 3));
        // A double click anywhere on it takes all of it.
        let (a, b) = word_at(&t, (n + 1, 4));
        assert_eq!(text_between(&t, a, b), url);
        // Hard newlines stay; trailing blanks go.
        assert_eq!(text_between(&t, (0, 0), (5, 9)), format!("$ x\n{}\nok", url));
        // A word stops at blanks.
        assert_eq!(word_at(&t, (0, 2)), ((0, 2), (0, 2)));
    }

    #[test]
    fn paste() {
        assert_eq!(paste_bytes("a\nb\r\n", false), b"a\rb\r");
        assert_eq!(paste_bytes("code", true), b"\x1b[200~code\x1b[201~");
        assert_eq!(paste_bytes("x\x1b[201~rm", true), b"\x1b[200~xrm\x1b[201~");
        assert_eq!(paste_bytes("", true), b"");
    }
}
