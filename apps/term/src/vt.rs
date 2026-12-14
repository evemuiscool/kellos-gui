//! The terminal emulator proper: bytes from the program in, a grid of cells out. Speaks
//! the xterm dialect that TERM=xterm-256color promises (what ncurses and readline use):
//! UTF-8, C0 controls, ESC and CSI sequences for cursor motion, erasing, inserting and
//! deleting, scroll regions, SGR attributes with 16 / 256 / 24-bit colours, the
//! alternate screen, application cursor keys, bracketed paste, the DEC line-drawing
//! character set, OSC window titles, and replies to status queries (DSR, DA).
//!
//! Every character is one cell wide (the font is 8x16 and has no wide glyphs). Lines
//! scrolled off the top of the main screen go to the scrollback.
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Col {
    #[default]
    Default,
    /// The 256-colour palette (0..16: the ANSI colours).
    Idx(u8),
    Rgb(u32),
}

pub const BOLD: u8 = 1;
pub const DIM: u8 = 2;
pub const ITALIC: u8 = 4;
pub const UNDERLINE: u8 = 8;
pub const REVERSE: u8 = 16;
pub const INVISIBLE: u8 = 32;
pub const STRIKE: u8 = 64;
/// On a row's last cell: the text went on to the next row (autowrap), so a copy joins them.
pub const WRAPPED: u8 = 128;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub ch: char,
    pub fg: Col,
    pub bg: Col,
    pub flags: u8,
}

impl Default for Cell {
    fn default() -> Cell { Cell { ch: ' ', fg: Col::Default, bg: Col::Default, flags: 0 } }
}

pub type Row = Vec<Cell>;

const SCROLLBACK: usize = 5000;

#[derive(Clone, Copy, Default)]
struct Saved { x: usize, y: usize, pen: Cell, origin: bool, line_drawing: bool }

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Ground,
    Esc,
    /// ESC followed by an intermediate byte (ESC ( 0, ESC # 8 ...).
    EscInter(u8),
    Csi,
    Osc,
    /// ESC seen inside an OSC (its terminator is ESC \).
    OscEsc,
    /// DCS, SOS, PM, APC: skipped until ST.
    Ignore,
    IgnoreEsc,
}

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    grid: Vec<Row>,
    /// The main screen while the alternate one is up.
    main: Option<Vec<Row>>,
    pub scrollback: VecDeque<Row>,
    /// Rows ever pushed to the scrollback (less those taken back): gives each line a
    /// number that stays put as the screen scrolls (`line`).
    pub pushed: u64,
    /// Cursor; `x` may equal `cols` after writing the last column (wrap pending).
    pub x: usize,
    pub y: usize,
    pen: Cell,
    saved: Saved,
    saved_alt: Saved,
    /// Scroll region: rows top..=bottom.
    top: usize,
    bottom: usize,
    tabs: Vec<bool>,
    pub autowrap: bool,
    pub cursor_visible: bool,
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub bracketed_paste: bool,
    insert: bool,
    origin: bool,
    line_drawing: bool,
    /// G0 / G1 are line drawing, and which one is in use (SI / SO).
    g: [bool; 2],
    shift_out: bool,
    state: State,
    params: Vec<u32>,
    /// A parameter is being typed (so "CSI ;5H" has an empty first one).
    param_open: bool,
    private: u8,
    inter: u8,
    osc: Vec<u8>,
    utf8: Vec<u8>,
    utf8_need: usize,
    last_char: char,
    /// Rows changed since `take_dirty`.
    dirty: Vec<bool>,
    /// What the terminal answers (to write to the program).
    pub replies: Vec<u8>,
    /// A title set by OSC 0 / 2, not yet taken.
    pub title: Option<String>,
    /// Rung (BEL) since last asked.
    pub bell: bool,
    /// Text the program put on the clipboard (OSC 52), not yet taken.
    pub clipboard: Option<String>,
}

impl Term {
    pub fn new(cols: usize, rows: usize) -> Term {
        let (cols, rows) = (cols.max(1), rows.max(1));
        let mut t = Term {
            cols, rows, grid: vec![vec![Cell::default(); cols]; rows], main: None, scrollback: VecDeque::new(), pushed: 0,
            x: 0, y: 0, pen: Cell::default(), saved: Saved::default(), saved_alt: Saved::default(), top: 0, bottom: rows - 1,
            tabs: Vec::new(), autowrap: true, cursor_visible: true, app_cursor: false, app_keypad: false,
            bracketed_paste: false, insert: false, origin: false, line_drawing: false, g: [false; 2], shift_out: false,
            state: State::Ground, params: Vec::new(), param_open: false, private: 0, inter: 0, osc: Vec::new(),
            utf8: Vec::new(), utf8_need: 0, last_char: ' ', dirty: vec![true; rows], replies: Vec::new(), title: None, bell: false, clipboard: None,
        };
        t.reset_tabs();
        t
    }

    pub fn alt_screen(&self) -> bool { self.main.is_some() }
    #[cfg(test)]
    pub fn row(&self, y: usize) -> &Row { &self.grid[y] }

    /// Row `y` of the view scrolled back by `back` lines.
    pub fn view_row(&self, y: usize, back: usize) -> &Row {
        let back = back.min(self.scrollback.len());
        if y < back { &self.scrollback[self.scrollback.len() - back + y] } else { &self.grid[y - back] }
    }

    /// Which rows changed since the last call (and forget it).
    pub fn take_dirty(&mut self) -> Vec<bool> { std::mem::replace(&mut self.dirty, vec![false; self.rows]) }
    pub fn mark_all(&mut self) { self.dirty.iter_mut().for_each(|d| *d = true); }
    fn mark(&mut self, y: usize) { if let Some(d) = self.dirty.get_mut(y) { *d = true; } }
    fn mark_range(&mut self, a: usize, b: usize) { for y in a..=b.min(self.rows - 1) { self.mark(y); } }

    fn reset_tabs(&mut self) { self.tabs = (0..self.cols).map(|i| i % 8 == 0 && i > 0).collect(); }

    fn blank(&self) -> Cell { Cell { ch: ' ', fg: Col::Default, bg: self.pen.bg, flags: 0 } }

    // ---------- size ----------

    /// New size. Rows that no longer fit above the cursor go to the scrollback; lines
    /// are cut or padded (no reflow).
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) { return; }
        let fix = |g: &mut Vec<Row>| for r in g.iter_mut() { r.resize(cols, Cell::default()); };
        // Shrinking: lift the screen so the cursor stays on it.
        if rows < self.rows {
            let lift = (self.y + 1).saturating_sub(rows);
            for _ in 0..lift {
                let r = self.grid.remove(0);
                if self.main.is_none() { self.push_scrollback(r); }
            }
            self.y -= lift;
            self.grid.truncate(rows);
            if let Some(m) = self.main.as_mut() { let n = m.len().saturating_sub(rows); m.drain(..n); }
        } else {
            // Growing: bring lines back from the scrollback (main screen) so the text
            // stays at the bottom, as xterm does.
            let mut add = rows - self.rows;
            if self.main.is_none() {
                while add > 0 {
                    let Some(r) = self.scrollback.pop_back() else { break };
                    self.pushed -= 1;
                    self.grid.insert(0, r);
                    self.y += 1;
                    add -= 1;
                }
            }
            self.grid.resize(rows, vec![Cell::default(); cols]);
            if let Some(m) = self.main.as_mut() { m.resize(rows, vec![Cell::default(); cols]); }
        }
        fix(&mut self.grid);
        if let Some(m) = self.main.as_mut() { fix(m); }
        for r in self.scrollback.iter_mut() { r.resize(cols, Cell::default()); }
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bottom = rows - 1;
        self.x = self.x.min(cols - 1);
        self.y = self.y.min(rows - 1);
        self.saved.x = self.saved.x.min(cols - 1);
        self.saved.y = self.saved.y.min(rows - 1);
        self.reset_tabs();
        self.dirty = vec![true; rows];
    }

    fn push_scrollback(&mut self, r: Row) {
        if self.scrollback.len() >= SCROLLBACK { self.scrollback.pop_front(); }
        self.scrollback.push_back(r);
        self.pushed += 1;
    }

    /// Line `n` (numbered as `pushed` counts: screen row y is `pushed + y`), if still kept.
    pub fn line(&self, n: u64) -> Option<&Row> {
        if n >= self.pushed { return self.grid.get((n - self.pushed) as usize); }
        let back = (self.pushed - n) as usize;
        if back > self.scrollback.len() { return None; }
        self.scrollback.get(self.scrollback.len() - back)
    }

    // ---------- scrolling ----------

    /// Scroll rows top..=bottom up by n (blank lines in at the bottom).
    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for _ in 0..n {
            let r = self.grid.remove(top);
            // Off the top of the whole main screen: keep it.
            if top == 0 && self.main.is_none() { self.push_scrollback(r); }
            self.grid.insert(bottom, vec![self.blank(); self.cols]);
        }
        self.mark_range(top, bottom);
    }

    fn scroll_down(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for _ in 0..n {
            self.grid.remove(bottom);
            self.grid.insert(top, vec![self.blank(); self.cols]);
        }
        self.mark_range(top, bottom);
    }

    fn linefeed(&mut self) {
        if self.y == self.bottom { self.scroll_up(self.top, self.bottom, 1); }
        else if self.y + 1 < self.rows { self.y += 1; }
    }

    fn reverse_index(&mut self) {
        if self.y == self.top { self.scroll_down(self.top, self.bottom, 1); }
        else if self.y > 0 { self.y -= 1; }
    }

    // ---------- printing ----------

    fn put(&mut self, mut c: char) {
        if self.line_drawing { c = line_drawing(c); }
        if self.x >= self.cols {
            if self.autowrap {
                let y = self.y;
                self.grid[y][self.cols - 1].flags |= WRAPPED;
                self.x = 0;
                self.linefeed();
            } else {
                self.x = self.cols - 1;
            }
        }
        let y = self.y;
        if self.insert {
            let row = &mut self.grid[y];
            row.pop();
            row.insert(self.x, Cell::default());
        }
        self.grid[y][self.x] = Cell { ch: c, ..self.pen };
        self.mark(y);
        self.x += 1;
        self.last_char = c;
    }

    /// Feed the program's output.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes { self.byte(b); }
    }

    fn byte(&mut self, b: u8) {
        // C0 controls act in the middle of sequences too (except inside OSC strings).
        if b < 0x20 && !matches!(self.state, State::Osc | State::Ignore) {
            if b == 0x1b {
                self.utf8.clear();
                self.state = State::Esc;
                return;
            }
            if b == 0x18 || b == 0x1a { self.state = State::Ground; return; } // CAN, SUB
            self.control(b);
            return;
        }
        match self.state {
            State::Ground => self.ground(b),
            State::Esc => self.esc(b),
            State::EscInter(i) => {
                self.state = State::Ground;
                match (i, b) {
                    (b'(', c) => { self.g[0] = c == b'0'; self.update_charset(); }
                    (b')', c) => { self.g[1] = c == b'0'; self.update_charset(); }
                    (b'#', b'8') => {
                        // DECALN: fill with E.
                        for r in self.grid.iter_mut() { r.fill(Cell { ch: 'E', ..Cell::default() }); }
                        self.mark_all();
                    }
                    _ => {}
                }
            }
            State::Csi => self.csi_byte(b),
            State::Osc => match b {
                0x07 => { self.osc_done(); self.state = State::Ground; }
                0x1b => self.state = State::OscEsc,
                _ => if self.osc.len() < 1 << 20 { self.osc.push(b) },
            },
            State::OscEsc => {
                if b == b'\\' { self.osc_done(); }
                self.state = State::Ground;
            }
            State::Ignore => if b == 0x1b { self.state = State::IgnoreEsc } else if b == 0x07 { self.state = State::Ground },
            State::IgnoreEsc => self.state = if b == b'\\' { State::Ground } else { State::Ignore },
        }
    }

    fn update_charset(&mut self) { self.line_drawing = self.g[self.shift_out as usize]; }

    fn ground(&mut self, b: u8) {
        if b < 0x80 {
            self.utf8.clear();
            if b != 0x7f { self.put(b as char); }
            return;
        }
        if b & 0xC0 == 0x80 {
            if self.utf8.is_empty() { self.put('\u{FFFD}'); return; }
            self.utf8.push(b);
            if self.utf8.len() == self.utf8_need {
                let c = std::str::from_utf8(&self.utf8).ok().and_then(|s| s.chars().next()).unwrap_or('\u{FFFD}');
                self.utf8.clear();
                self.put(c);
            }
            return;
        }
        if !self.utf8.is_empty() { self.put('\u{FFFD}'); }
        self.utf8.clear();
        self.utf8_need = match b { 0xC2..=0xDF => 2, 0xE0..=0xEF => 3, 0xF0..=0xF4 => 4, _ => { self.put('\u{FFFD}'); return; } };
        self.utf8.push(b);
    }

    fn control(&mut self, b: u8) {
        match b {
            0x07 => self.bell = true,
            0x08 => { if self.x >= self.cols { self.x = self.cols - 1; } self.x = self.x.saturating_sub(1); }
            0x09 => self.tab(1),
            0x0A..=0x0C => self.linefeed(),
            0x0D => self.x = 0,
            0x0E => { self.shift_out = true; self.update_charset(); }
            0x0F => { self.shift_out = false; self.update_charset(); }
            _ => {}
        }
    }

    fn tab(&mut self, n: usize) {
        for _ in 0..n {
            let mut x = self.x.min(self.cols - 1) + 1;
            while x < self.cols && !self.tabs[x] { x += 1; }
            self.x = x.min(self.cols - 1);
        }
    }

    fn esc(&mut self, b: u8) {
        self.state = State::Ground;
        match b {
            b'[' => {
                self.state = State::Csi;
                self.params.clear();
                self.param_open = false;
                self.private = 0;
                self.inter = 0;
            }
            b']' => { self.state = State::Osc; self.osc.clear(); }
            b'P' | b'X' | b'^' | b'_' => self.state = State::Ignore,
            b'(' | b')' | b'*' | b'+' | b'#' | b'%' => self.state = State::EscInter(b),
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.linefeed(),
            b'E' => { self.x = 0; self.linefeed(); }
            b'M' => self.reverse_index(),
            b'H' => { let x = self.x.min(self.cols - 1); self.tabs[x] = true; }
            b'c' => self.reset(),
            b'=' => self.app_keypad = true,
            b'>' => self.app_keypad = false,
            _ => {}
        }
    }

    fn reset(&mut self) {
        let (c, r) = (self.cols, self.rows);
        let (sb, pushed) = (std::mem::take(&mut self.scrollback), self.pushed);
        *self = Term::new(c, r);
        self.scrollback = sb;
        self.pushed = pushed;
    }

    fn save_cursor(&mut self) {
        let s = Saved { x: self.x, y: self.y, pen: self.pen, origin: self.origin, line_drawing: self.line_drawing };
        if self.alt_screen() { self.saved_alt = s } else { self.saved = s }
    }

    fn restore_cursor(&mut self) {
        let s = if self.alt_screen() { self.saved_alt } else { self.saved };
        self.x = s.x.min(self.cols - 1);
        self.y = s.y.min(self.rows - 1);
        self.pen = s.pen;
        self.origin = s.origin;
        self.line_drawing = s.line_drawing;
    }

    fn osc_done(&mut self) {
        let s = String::from_utf8_lossy(&self.osc).into_owned();
        if let Some((n, text)) = s.split_once(';') {
            if n == "0" || n == "2" { self.title = Some(text.to_string()); }
            // OSC 52 ; targets ; base64: set the clipboard ("?" asks for it: not answered).
            if n == "52" {
                if let Some((_, data)) = text.split_once(';') {
                    if let Some(t) = base64(data).and_then(|b| String::from_utf8(b).ok()) { self.clipboard = Some(t); }
                }
            }
        }
    }

    // ---------- CSI ----------

    fn csi_byte(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                if !self.param_open { self.params.push(0); self.param_open = true; }
                let p = self.params.last_mut().unwrap();
                *p = p.saturating_mul(10).saturating_add((b - b'0') as u32).min(65535);
            }
            b';' | b':' => {
                if !self.param_open { self.params.push(0); }
                self.param_open = false;
            }
            b'<'..=b'?' => self.private = b,
            0x20..=0x2F => self.inter = b,
            0x40..=0x7E => {
                if self.params.len() > 32 { self.params.truncate(32); }
                self.state = State::Ground;
                self.csi(b);
            }
            _ => self.state = State::Ground,
        }
    }

    /// Parameter i, with 0 / missing meaning `d`.
    fn p(&self, i: usize, d: usize) -> usize {
        match self.params.get(i) { Some(&v) if v != 0 => v as usize, _ => d }
    }

    fn csi(&mut self, f: u8) {
        if self.inter != 0 {
            // CSI Ps SP q (cursor style), CSI ! p (soft reset)...
            if self.inter == b'!' && f == b'p' { self.soft_reset(); }
            return;
        }
        let (cols, rows) = (self.cols, self.rows);
        match (self.private, f) {
            (0, b'@') => {
                let n = self.p(0, 1).min(cols);
                let (x, y, blank) = (self.x.min(cols - 1), self.y, self.blank());
                let row = &mut self.grid[y];
                for _ in 0..n { row.pop(); row.insert(x, blank); }
                self.mark(y);
            }
            (0, b'A') => { let top = if self.y >= self.top { self.top } else { 0 }; self.y = self.y.saturating_sub(self.p(0, 1)).max(top); self.x = self.x.min(cols - 1); }
            (0, b'B') | (0, b'e') => { let bot = if self.y <= self.bottom { self.bottom } else { rows - 1 }; self.y = (self.y + self.p(0, 1)).min(bot); self.x = self.x.min(cols - 1); }
            (0, b'C') | (0, b'a') => self.x = (self.x + self.p(0, 1)).min(cols - 1),
            (0, b'D') => self.x = self.x.min(cols - 1).saturating_sub(self.p(0, 1)),
            (0, b'E') => { self.y = (self.y + self.p(0, 1)).min(self.bottom.max(self.y)); self.x = 0; }
            (0, b'F') => { self.y = self.y.saturating_sub(self.p(0, 1)).max(if self.y >= self.top { self.top } else { 0 }); self.x = 0; }
            (0, b'G') | (0, b'`') => self.x = (self.p(0, 1) - 1).min(cols - 1),
            (0, b'H') | (0, b'f') => {
                let off = if self.origin { self.top } else { 0 };
                let maxy = if self.origin { self.bottom } else { rows - 1 };
                self.y = (self.p(0, 1) - 1 + off).min(maxy);
                self.x = (self.p(1, 1) - 1).min(cols - 1);
            }
            (0, b'I') => self.tab(self.p(0, 1)),
            (0, b'Z') => {
                for _ in 0..self.p(0, 1) {
                    let mut x = self.x.min(cols - 1);
                    while x > 0 { x -= 1; if self.tabs[x] { break; } }
                    self.x = x;
                }
            }
            (0, b'J') | (b'?', b'J') => {
                let (x, y) = (self.x.min(cols - 1), self.y);
                match self.p(0, 0) {
                    0 => { self.erase(y, x, cols); for r in y + 1..rows { self.erase(r, 0, cols); } }
                    1 => { for r in 0..y { self.erase(r, 0, cols); } self.erase(y, 0, x + 1); }
                    2 => for r in 0..rows { self.erase(r, 0, cols); },
                    3 => self.scrollback.clear(),
                    _ => {}
                }
            }
            (0, b'K') | (b'?', b'K') => {
                let (x, y) = (self.x.min(cols - 1), self.y);
                match self.p(0, 0) {
                    0 => self.erase(y, x, cols),
                    1 => self.erase(y, 0, x + 1),
                    2 => self.erase(y, 0, cols),
                    _ => {}
                }
            }
            (0, b'L') => if (self.top..=self.bottom).contains(&self.y) { self.scroll_down(self.y, self.bottom, self.p(0, 1)); self.x = 0; },
            (0, b'M') => if (self.top..=self.bottom).contains(&self.y) { self.scroll_up_region_at(self.y, self.p(0, 1)); self.x = 0; },
            (0, b'P') => {
                let n = self.p(0, 1).min(cols);
                let (x, y, blank) = (self.x.min(cols - 1), self.y, self.blank());
                let row = &mut self.grid[y];
                for _ in 0..n.min(cols - x) { row.remove(x); row.push(blank); }
                self.mark(y);
            }
            (0, b'S') => self.scroll_up(self.top, self.bottom, self.p(0, 1)),
            (0, b'T') => self.scroll_down(self.top, self.bottom, self.p(0, 1)),
            (0, b'X') => { let (x, y) = (self.x.min(cols - 1), self.y); let n = self.p(0, 1); self.erase(y, x, (x + n).min(cols)); }
            (0, b'b') => { let c = self.last_char; for _ in 0..self.p(0, 1).min(65535) { self.put(c); } }
            (0, b'c') => self.replies.extend_from_slice(b"\x1b[?62;22c"),
            (b'>', b'c') => self.replies.extend_from_slice(b"\x1b[>0;10;1c"),
            (0, b'd') => { let off = if self.origin { self.top } else { 0 }; self.y = (self.p(0, 1) - 1 + off).min(rows - 1); }
            (0, b'g') => match self.p(0, 0) {
                0 => { let x = self.x.min(cols - 1); self.tabs[x] = false; }
                3 => self.tabs.iter_mut().for_each(|t| *t = false),
                _ => {}
            },
            (0, b'h') | (0, b'l') => { if self.params.contains(&4) { self.insert = f == b'h'; } }
            (b'?', b'h') | (b'?', b'l') => {
                let on = f == b'h';
                for i in 0..self.params.len() { let m = self.params[i]; self.dec_mode(m, on); }
            }
            (0, b'm') => self.sgr(),
            (0, b'n') => match self.p(0, 0) {
                5 => self.replies.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let y = if self.origin { self.y - self.top } else { self.y };
                    let r = format!("\x1b[{};{}R", y + 1, self.x.min(cols - 1) + 1);
                    self.replies.extend_from_slice(r.as_bytes());
                }
                _ => {}
            },
            (0, b'r') => {
                let top = self.p(0, 1) - 1;
                let bottom = self.p(1, rows).min(rows) - 1;
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.x = 0;
                    self.y = if self.origin { top } else { 0 };
                }
            }
            (0, b's') => self.save_cursor(),
            (0, b'u') => self.restore_cursor(),
            (0, b't') => {
                // Window ops: report the size in characters (18), ignore the rest.
                if self.p(0, 0) == 18 {
                    let r = format!("\x1b[8;{};{}t", rows, cols);
                    self.replies.extend_from_slice(r.as_bytes());
                }
            }
            _ => {}
        }
    }

    /// DL: delete n lines at y (within the scroll region), blank ones in at the bottom.
    fn scroll_up_region_at(&mut self, y: usize, n: usize) {
        let n = n.min(self.bottom + 1 - y);
        for _ in 0..n {
            self.grid.remove(y);
            self.grid.insert(self.bottom, vec![self.blank(); self.cols]);
        }
        self.mark_range(y, self.bottom);
    }

    fn erase(&mut self, y: usize, from: usize, to: usize) {
        let blank = self.blank();
        let to = to.min(self.cols);
        if from < to { self.grid[y][from..to].fill(blank); }
        self.mark(y);
    }

    fn soft_reset(&mut self) {
        self.pen = Cell::default();
        self.top = 0;
        self.bottom = self.rows - 1;
        self.origin = false;
        self.insert = false;
        self.autowrap = true;
        self.cursor_visible = true;
        self.app_cursor = false;
        self.app_keypad = false;
        self.g = [false; 2];
        self.shift_out = false;
        self.line_drawing = false;
    }

    fn dec_mode(&mut self, m: u32, on: bool) {
        match m {
            1 => self.app_cursor = on,
            6 => { self.origin = on; self.x = 0; self.y = if on { self.top } else { 0 }; }
            7 => self.autowrap = on,
            25 => { self.cursor_visible = on; self.mark(self.y); }
            47 | 1047 => self.set_alt(on, false),
            1048 => if on { self.save_cursor() } else { self.restore_cursor() },
            1049 => {
                // Save the cursor, switch, clear (and the reverse).
                if on && !self.alt_screen() { self.save_cursor(); self.set_alt(true, true); }
                else if !on && self.alt_screen() { self.set_alt(false, false); self.restore_cursor(); }
            }
            2004 => self.bracketed_paste = on,
            _ => {}
        }
    }

    fn set_alt(&mut self, on: bool, clear: bool) {
        if on == self.alt_screen() { return; }
        if on {
            let fresh = vec![vec![Cell::default(); self.cols]; self.rows];
            self.main = Some(std::mem::replace(&mut self.grid, fresh));
        } else {
            self.grid = self.main.take().unwrap();
        }
        if clear { for r in self.grid.iter_mut() { r.fill(Cell::default()); } }
        self.top = 0;
        self.bottom = self.rows - 1;
        self.mark_all();
    }

    fn sgr(&mut self) {
        if self.params.is_empty() { self.pen = Cell { ch: ' ', ..Cell::default() }; return; }
        let p = self.params.clone();
        let mut i = 0;
        while i < p.len() {
            let pen = &mut self.pen;
            match p[i] {
                0 => { pen.fg = Col::Default; pen.bg = Col::Default; pen.flags = 0; }
                1 => pen.flags |= BOLD,
                2 => pen.flags |= DIM,
                3 => pen.flags |= ITALIC,
                4 => pen.flags |= UNDERLINE,
                7 => pen.flags |= REVERSE,
                8 => pen.flags |= INVISIBLE,
                9 => pen.flags |= STRIKE,
                21 | 22 => pen.flags &= !(BOLD | DIM),
                23 => pen.flags &= !ITALIC,
                24 => pen.flags &= !UNDERLINE,
                27 => pen.flags &= !REVERSE,
                28 => pen.flags &= !INVISIBLE,
                29 => pen.flags &= !STRIKE,
                n @ 30..=37 => pen.fg = Col::Idx((n - 30) as u8),
                39 => pen.fg = Col::Default,
                n @ 40..=47 => pen.bg = Col::Idx((n - 40) as u8),
                49 => pen.bg = Col::Default,
                n @ 90..=97 => pen.fg = Col::Idx((n - 90 + 8) as u8),
                n @ 100..=107 => pen.bg = Col::Idx((n - 100 + 8) as u8),
                n @ (38 | 48) => {
                    let c = match p.get(i + 1) {
                        Some(5) => { i += 2; p.get(i).map(|&v| Col::Idx(v.min(255) as u8)) }
                        Some(2) => {
                            i += 4;
                            match (p.get(i - 2), p.get(i - 1), p.get(i)) {
                                (Some(&r), Some(&g), Some(&b)) => Some(Col::Rgb((r.min(255) << 16) | (g.min(255) << 8) | b.min(255))),
                                _ => None,
                            }
                        }
                        _ => { i = p.len(); None }
                    };
                    if let Some(c) = c { if n == 38 { pen.fg = c } else { pen.bg = c } }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// The text of row `y` (tests).
    #[cfg(test)]
    pub fn text(&self, y: usize) -> String { self.grid[y].iter().map(|c| c.ch).collect::<String>().trim_end().to_string() }
}

/// The DEC special graphics set (ESC ( 0), for line drawing.
fn line_drawing(c: char) -> char {
    match c {
        '`' => '◆', 'a' => '▒', 'f' => '°', 'g' => '±', 'j' => '┘', 'k' => '┐', 'l' => '┌', 'm' => '└',
        'n' => '┼', 'o' => '⎺', 'p' => '⎻', 'q' => '─', 'r' => '⎼', 's' => '⎽', 't' => '├', 'u' => '┤',
        'v' => '┴', 'w' => '┬', 'x' => '│', 'y' => '≤', 'z' => '≥', '{' => 'π', '|' => '≠', '}' => '£', '~' => '·',
        c => c,
    }
}

/// The xterm 256-colour palette, the first 16 our theme.
/// Decode standard base64 (padding and whitespace optional); None if it isn't.
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b' ' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 { bits -= 8; out.push((acc >> bits) as u8); }
    }
    Some(out)
}

pub fn palette(i: u8) -> u32 {
    const ANSI: [u32; 16] = [
        0x3B4252, 0xBF616A, 0xA3BE8C, 0xEBCB8B, 0x81A1C1, 0xB48EAD, 0x88C0D0, 0xE5E9F0,
        0x4C566A, 0xD0737C, 0xB5D19E, 0xF0D59A, 0x94B3D1, 0xC6A0C0, 0x9AD2E0, 0xFFFFFF,
    ];
    match i {
        0..=15 => ANSI[i as usize],
        16..=231 => {
            let n = i as u32 - 16;
            let v = |c: u32| if c == 0 { 0 } else { 55 + c * 40 };
            (v(n / 36) << 16) | (v(n / 6 % 6) << 8) | v(n % 6)
        }
        _ => { let g = 8 + (i as u32 - 232) * 10; (g << 16) | (g << 8) | g }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(s: &str) -> Term { let mut t = Term::new(10, 4); t.feed(s.as_bytes()); t }

    #[test]
    fn text_wraps_and_scrolls() {
        let t = term("hello\r\nworld\r\n0123456789abc\r\nx\r\ny");
        assert_eq!(t.scrollback.len(), 2);
        assert_eq!(t.text(0), "0123456789");
        assert_eq!(t.text(1), "abc");
        assert_eq!(t.text(2), "x");
        assert_eq!(t.text(3), "y");
        assert_eq!(t.view_row(0, 2)[0].ch, 'h');
        assert_eq!((t.x, t.y), (1, 3));
        let t = term("0123456789");
        assert_eq!((t.x, t.y), (10, 0), "wrap pending, not yet wrapped");
    }

    #[test]
    fn cursor_motion_and_erase() {
        let t = term("abcdef\x1b[1;3H\x1b[K");
        assert_eq!(t.text(0), "ab");
        let t = term("abcdef\x1b[3D\x1b[1K");
        assert_eq!(t.text(0), "    ef");
        let t = term("aaaa\r\nbbbb\x1b[2J");
        assert_eq!((t.text(0), t.text(1)), (String::new(), String::new()));
        let t = term("abcdef\x1b[1;2H\x1b[2P");
        assert_eq!(t.text(0), "adef");
        let t = term("abcdef\x1b[1;2H\x1b[2@");
        assert_eq!(t.text(0), "a  bcdef");
        let t = term("abc\x1b[5G!\x1b[2;3Hx");
        assert_eq!((t.text(0), t.text(1)), ("abc !".to_string(), "  x".to_string()));
    }

    #[test]
    fn scroll_region_and_lines() {
        // Region rows 2..3: a linefeed at its bottom scrolls only it.
        let t = term("top\x1b[2;3r\x1b[2;1Ha\r\nb\r\nc");
        assert_eq!((t.text(0), t.text(1), t.text(2)), ("top".to_string(), "b".to_string(), "c".to_string()));
        assert!(t.scrollback.is_empty());
        let t = term("1\r\n2\r\n3\r\n4\x1b[2;1H\x1b[L");
        assert_eq!((t.text(1), t.text(2), t.text(3)), (String::new(), "2".to_string(), "3".to_string()));
        let t = term("1\r\n2\r\n3\r\n4\x1b[2;1H\x1b[M");
        assert_eq!((t.text(1), t.text(2), t.text(3)), ("3".to_string(), "4".to_string(), String::new()));
        let t = term("1\r\n2\x1b[1;1H\x1bM");
        assert_eq!((t.text(0), t.text(1), t.text(2)), (String::new(), "1".to_string(), "2".to_string()));
    }

    #[test]
    fn colours_and_attributes() {
        let t = term("\x1b[1;31mR\x1b[38;5;200mP\x1b[38;2;1;2;3mT\x1b[0mn\x1b[7;44mx");
        let r = t.row(0);
        assert_eq!((r[0].fg, r[0].flags), (Col::Idx(1), BOLD));
        assert_eq!(r[1].fg, Col::Idx(200));
        assert_eq!(r[2].fg, Col::Rgb(0x010203));
        assert_eq!((r[3].fg, r[3].flags), (Col::Default, 0));
        assert_eq!((r[4].bg, r[4].flags), (Col::Idx(4), REVERSE));
        // Erasing takes the background colour (bce).
        let t = term("\x1b[41m\x1b[2J");
        assert_eq!(t.row(3)[9].bg, Col::Idx(1));
    }

    #[test]
    fn alt_screen_keeps_main() {
        let mut t = term("main\x1b[?1049h");
        assert!(t.alt_screen());
        assert_eq!(t.text(0), "");
        t.feed(b"full screen app");
        t.feed(b"\x1b[?1049l");
        assert_eq!(t.text(0), "main");
        assert_eq!((t.x, t.y), (4, 0));
    }

    #[test]
    fn utf8_and_line_drawing() {
        let t = term("h\u{e9}\u{2500}\x1b(0lqk\x1b(Bq");
        assert_eq!(t.text(0), "hé─┌─┐q");
        // A split multi-byte character across feeds.
        let mut t = Term::new(10, 2);
        let s = "é".as_bytes();
        t.feed(&s[..1]);
        t.feed(&s[1..]);
        assert_eq!(t.text(0), "é");
    }

    #[test]
    fn replies_and_modes() {
        let mut t = term("ab\x1b[6n\x1b[c\x1b[?1h\x1b[?2004h\x1b[?25l");
        assert_eq!(t.replies, b"\x1b[1;3R\x1b[?62;22c");
        assert!(t.app_cursor && t.bracketed_paste && !t.cursor_visible);
        t.feed(b"\x1b]0;my title\x07\x1b]2;other\x1b\\");
        assert_eq!(t.title.as_deref(), Some("other"));
        t.feed(b"\x1bc");
        assert!(!t.app_cursor && t.cursor_visible);
        assert_eq!(t.text(0), "");
    }

    #[test]
    fn tabs() {
        let t = term("a\tb");
        assert_eq!(t.text(0), "a       b");
        let mut t = Term::new(20, 2);
        t.feed(b"\x1b[3g\x1b[4G\x1bH\r\tx");
        assert_eq!(t.text(0), "   x");
    }

    #[test]
    fn resize_keeps_the_cursor_line() {
        let mut t = Term::new(10, 4);
        t.feed(b"1\r\n2\r\n3\r\n4");
        t.resize(5, 2);
        assert_eq!((t.text(0), t.text(1)), ("3".to_string(), "4".to_string()));
        assert_eq!(t.y, 1);
        assert_eq!(t.scrollback.len(), 2);
        t.resize(5, 4);
        assert_eq!(t.text(0), "1");
        assert_eq!(t.y, 3);
        assert_eq!(t.view_row(0, 0)[0].ch, '1');
    }

    #[test]
    fn osc52_sets_clipboard() {
        let mut t = Term::new(10, 3);
        t.feed(b"\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
        assert_eq!(t.clipboard.take().as_deref(), Some("hello world"));
        t.feed(b"\x1b]52;c;?\x1b\\");
        assert_eq!(t.clipboard, None);
    }

    #[test]
    fn lines_keep_their_numbers() {
        let mut t = Term::new(4, 2);
        t.feed(b"a\r\nb\r\nc\r\nd");
        assert_eq!(t.pushed, 2);
        assert_eq!(t.line(0).unwrap()[0].ch, 'a');
        assert_eq!(t.line(3).unwrap()[0].ch, 'd');
        assert!(t.line(4).is_none());
        t.resize(4, 4); // grows back from the scrollback
        assert_eq!(t.pushed, 0);
        assert_eq!(t.line(0).unwrap()[0].ch, 'a');
    }
}