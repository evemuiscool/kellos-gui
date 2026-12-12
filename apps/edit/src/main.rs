//! A text editor.
//!
//!   edit [FILE]
//!
//! Keys: Ctrl+N new, Ctrl+O open, Ctrl+S save (Ctrl+Shift+S save as), Ctrl+Z / Ctrl+Y
//! (or Ctrl+Shift+Z) undo / redo, Ctrl+X/C/V cut/copy/paste, Ctrl+A select all, Ctrl+F
//! find (Enter or F3: next), Ctrl+G go to line, Ctrl+W / Ctrl+Q close. Shift extends the
//! selection; Ctrl+arrows move by word. Tab indents (the selected lines, if several),
//! Shift+Tab unindents. Double-click selects a word, triple-click a line.
mod buffer;

use buffer::{Buffer, Pos};
use client::ui::{self, theme, LineAction, LineEdit, Pointer};
use client::{gfx, proto, rgb, Color, Connection, Event, Rect, Window};
use proto::keys::*;
use proto::{MOD_CTRL, MOD_SHIFT};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TAB_W: usize = 4;
const TOOLBAR_H: i32 = 34;
const STATUS_H: i32 = 28;
const PAD: i32 = 4;
const GUTTER_BG: Color = rgb(0xE5, 0xE9, 0xF0);
const GUTTER_FG: Color = rgb(0x8F, 0x9B, 0xB0);
const CURRENT_LINE: Color = rgb(0xF4, 0xF6, 0xFA);
const MATCH: Color = rgb(0xEB, 0xCB, 0x8B);

/// What to do once unsaved changes are dealt with.
#[derive(Clone, Copy, Debug, PartialEq)]
enum After { Close, New, Open }

#[derive(Clone, Copy, Debug, PartialEq)]
enum Prompt { Open, SaveAs, Find, Goto, Unsaved(After) }

impl Prompt {
    fn label(&self) -> &'static str {
        match self {
            Prompt::Open => "Open:",
            Prompt::SaveAs => "Save as:",
            Prompt::Find => "Find:",
            Prompt::Goto => "Go to line:",
            Prompt::Unsaved(_) => "Unsaved changes.",
        }
    }
}

/// Toolbar buttons.
const TOOLS: [(&str, i32); 7] = [("New", 52), ("Open", 60), ("Save", 60), ("Save as", 76), ("Undo", 60), ("Redo", 60), ("Find", 60)];

/// Visual column of `col` in `line` (tabs to the next multiple of TAB_W).
fn vx(line: &[char], col: usize) -> usize {
    line[..col.min(line.len())].iter().fold(0, |x, &c| if c == '\t' { (x / TAB_W + 1) * TAB_W } else { x + 1 })
}

/// The char index nearest visual column `x`.
fn col_at(line: &[char], x: usize) -> usize {
    let mut v = 0;
    for (i, &c) in line.iter().enumerate() {
        let w = if c == '\t' { (v / TAB_W + 1) * TAB_W - v } else { 1 };
        if x < v + (w + 1) / 2 { return i; }
        v += w;
    }
    line.len()
}

fn is_word(c: char) -> bool { c.is_alphanumeric() || c == '_' }

struct Editor {
    win: Window,
    ptr: Pointer,
    buf: Buffer,
    path: Option<PathBuf>,
    cursor: Pos,
    /// The other end of the selection.
    anchor: Option<Pos>,
    /// The visual column up/down try to keep.
    want_x: Option<usize>,
    /// First line and visual column shown.
    top: usize,
    left: usize,
    prompt: Option<(Prompt, LineEdit)>,
    message: String,
    /// The last thing searched for.
    needle: String,
    focused: bool,
    dragging: bool,
    /// For double and triple clicks: when, where and how many.
    clicks: (Instant, Pos, u32),
    title: String,
    dirty: bool,
    /// What to do after a Save as that the unsaved-changes question asked for.
    pending: Option<After>,
}

impl Editor {
    fn text_rect(&self) -> Rect { Rect::new(0, TOOLBAR_H, self.win.width(), self.win.height() - TOOLBAR_H - STATUS_H) }
    fn gutter_w(&self) -> i32 { let d = self.buf.lines.len().to_string().len().max(3); (d as i32 + 2) * gfx::font().width }
    fn rows(&self) -> usize { (self.text_rect().h / gfx::font().height).max(1) as usize }
    fn cols(&self) -> usize { ((self.text_rect().w - self.gutter_w() - 2 * PAD) / gfx::font().width).max(1) as usize }

    fn selection(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor?;
        (a != self.cursor).then(|| (a.min(self.cursor), a.max(self.cursor)))
    }

    fn name(&self) -> String {
        self.path.as_ref().and_then(|p| p.file_name()).map_or("Untitled".into(), |n| n.to_string_lossy().into_owned())
    }

    fn update_title(&mut self, conn: &Connection) -> std::io::Result<()> {
        let t = format!("{}{} - Edit", if self.buf.modified() { "*" } else { "" }, self.name());
        if t != self.title { self.win.set_title(conn, &t)?; self.title = t; }
        Ok(())
    }

    /// Scroll so the cursor shows.
    fn reveal(&mut self) {
        let (rows, cols) = (self.rows(), self.cols());
        if self.cursor.line < self.top { self.top = self.cursor.line; }
        if self.cursor.line >= self.top + rows { self.top = self.cursor.line + 1 - rows; }
        let x = vx(&self.buf.lines[self.cursor.line], self.cursor.col);
        if x < self.left { self.left = x.saturating_sub(cols / 4); }
        if x >= self.left + cols { self.left = x + 1 - cols + cols / 4; }
    }

    fn scroll(&mut self, lines: isize) {
        let max = self.buf.lines.len().saturating_sub(1) as isize;
        self.top = (self.top as isize + lines).clamp(0, max) as usize;
    }

    /// Move the cursor (extending the selection when `extend`).
    fn move_to(&mut self, p: Pos, extend: bool) {
        if extend { self.anchor.get_or_insert(self.cursor); } else { self.anchor = None; }
        self.cursor = self.buf.clamp(p);
        self.buf.break_merge();
        self.reveal();
    }

    /// Where a click at window pixel (x, y) lands in the text.
    fn pos_at(&self, x: i32, y: i32) -> Pos {
        let f = gfx::font();
        let r = self.text_rect();
        let row = ((y - r.y).max(0) / f.height) as usize;
        let line = (self.top + row).min(self.buf.lines.len() - 1);
        let tx = (x - r.x - self.gutter_w() - PAD + f.width / 2).max(0) / f.width;
        Pos::new(line, col_at(&self.buf.lines[line], self.left + tx as usize))
    }

    fn word_left(&self, p: Pos) -> Pos {
        if p.col == 0 { return if p.line == 0 { p } else { Pos::new(p.line - 1, self.buf.line_len(p.line - 1)) }; }
        let l = &self.buf.lines[p.line];
        let mut i = p.col;
        while i > 0 && !is_word(l[i - 1]) { i -= 1; }
        while i > 0 && is_word(l[i - 1]) { i -= 1; }
        Pos::new(p.line, i)
    }

    fn word_right(&self, p: Pos) -> Pos {
        let l = &self.buf.lines[p.line];
        if p.col >= l.len() { return if p.line + 1 >= self.buf.lines.len() { p } else { Pos::new(p.line + 1, 0) }; }
        let mut i = p.col;
        while i < l.len() && !is_word(l[i]) { i += 1; }
        while i < l.len() && is_word(l[i]) { i += 1; }
        Pos::new(p.line, i)
    }

    fn left_of(&self, p: Pos) -> Pos {
        if p.col > 0 { Pos::new(p.line, p.col - 1) } else if p.line > 0 { Pos::new(p.line - 1, self.buf.line_len(p.line - 1)) } else { p }
    }

    fn right_of(&self, p: Pos) -> Pos {
        if p.col < self.buf.line_len(p.line) { Pos::new(p.line, p.col + 1) } else if p.line + 1 < self.buf.lines.len() { Pos::new(p.line + 1, 0) } else { p }
    }

    /// Up or down `n` lines, keeping the visual column.
    fn vertical(&mut self, n: isize, extend: bool) {
        let want = self.want_x.unwrap_or_else(|| vx(&self.buf.lines[self.cursor.line], self.cursor.col));
        let last = self.buf.lines.len() as isize - 1;
        let line = (self.cursor.line as isize + n).clamp(0, last) as usize;
        let p = if self.cursor.line as isize + n < 0 { Pos::new(0, 0) }
            else if self.cursor.line as isize + n > last { self.buf.end() }
            else { Pos::new(line, col_at(&self.buf.lines[line], want)) };
        self.move_to(p, extend);
        self.want_x = Some(want);
    }

    /// Type `s` over the selection.
    fn type_text(&mut self, s: &str, typing: bool) {
        self.cursor = match self.selection() {
            Some((a, b)) => self.buf.replace(a, b, s),
            None => self.buf.insert(self.cursor, s, typing),
        };
        self.anchor = None;
        self.reveal();
    }

    fn delete_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection() else { return false };
        self.cursor = self.buf.delete(a, b);
        self.anchor = None;
        true
    }

    /// Indent (or with `out`, unindent) the lines the selection touches.
    fn indent(&mut self, out: bool) {
        let (a, b) = self.selection().unwrap_or((self.cursor, self.cursor));
        let last = if b.col == 0 && b.line > a.line { b.line - 1 } else { b.line };
        let before = self.cursor;
        let mut shift = Vec::new();
        self.buf.group(before, |buf| {
            for l in a.line..=last {
                if out {
                    let n = buf.lines[l].iter().take(TAB_W).take_while(|&&c| c == ' ').count().max((buf.lines[l].first() == Some(&'\t')) as usize);
                    buf.delete(Pos::new(l, 0), Pos::new(l, n));
                    shift.push(-(n as isize));
                } else if !buf.lines[l].is_empty() || a.line == last {
                    buf.insert(Pos::new(l, 0), &" ".repeat(TAB_W), false);
                    shift.push(TAB_W as isize);
                } else {
                    shift.push(0);
                }
            }
        });
        let adj = |p: Pos| if p.line >= a.line && p.line <= last { Pos::new(p.line, (p.col as isize + shift[p.line - a.line]).max(0) as usize) } else { p };
        self.cursor = self.buf.clamp(adj(self.cursor));
        self.anchor = self.anchor.map(|p| self.buf.clamp(adj(p)));
        self.reveal();
    }

    fn find_next(&mut self, from: Pos) -> bool {
        match self.buf.find(&self.needle.clone(), from) {
            Some((a, b)) => {
                self.anchor = Some(a);
                self.cursor = b;
                self.buf.break_merge();
                self.reveal();
                self.message.clear();
                true
            }
            None => { self.message = format!("\"{}\" not found", self.needle); false }
        }
    }

    fn open_prompt(&mut self, p: Prompt) {
        let initial = match p {
            Prompt::Open | Prompt::SaveAs => {
                let dir = self.path.as_deref().and_then(Path::parent).map(Path::to_path_buf)
                    .or_else(|| std::env::current_dir().ok()).unwrap_or_else(|| PathBuf::from("/"));
                let mut s = dir.to_string_lossy().into_owned();
                if !s.ends_with('/') { s.push('/'); }
                if p == Prompt::SaveAs { if let Some(n) = self.path.as_ref().and_then(|p| p.file_name()) { s.push_str(&n.to_string_lossy()); } }
                s
            }
            Prompt::Find => self.needle.clone(),
            _ => String::new(),
        };
        let mut e = LineEdit::new(&initial);
        if p == Prompt::Find { e.select_all(); }
        self.prompt = Some((p, e));
    }

    fn load(&mut self, path: PathBuf) {
        match std::fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                self.message = if matches!(text, std::borrow::Cow::Owned(_)) { "Not UTF-8: bad bytes shown as \u{FFFD}".into() } else { format!("{} lines", text.split('\n').count()) };
                self.buf = Buffer::new(&text);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => { self.buf = Buffer::new(""); self.message = "New file".into(); }
            Err(e) => { self.message = format!("Can't open {}: {}", path.display(), e); return; }
        }
        self.path = Some(path);
        self.cursor = Pos::default();
        self.anchor = None;
        (self.top, self.left) = (0, 0);
    }

    /// Save; false if it didn't (no path yet: asks for one).
    fn save(&mut self) -> bool {
        let Some(path) = self.path.clone() else { self.open_prompt(Prompt::SaveAs); return false };
        match std::fs::write(&path, self.buf.text()) {
            Ok(()) => { self.buf.mark_saved(); self.message = format!("Saved {}", path.display()); true }
            Err(e) => { self.message = format!("Can't save {}: {}", path.display(), e); false }
        }
    }

    /// Do `a` now if nothing is unsaved, else ask first. Returns true to close.
    fn guard(&mut self, a: After) -> bool {
        if self.buf.modified() { self.prompt = Some((Prompt::Unsaved(a), LineEdit::default())); return false; }
        self.then(a)
    }

    fn then(&mut self, a: After) -> bool {
        match a {
            After::Close => return true,
            After::New => {
                self.buf = Buffer::new("");
                self.path = None;
                self.cursor = Pos::default();
                self.anchor = None;
                (self.top, self.left) = (0, 0);
                self.message.clear();
            }
            After::Open => self.open_prompt(Prompt::Open),
        }
        false
    }

    /// An answer to the unsaved-changes question: save, discard or cancel.
    fn unsaved(&mut self, a: After, choice: char) -> bool {
        self.prompt = None;
        match choice {
            's' => {
                if self.save() { return self.then(a); }
                // Saving needs a name first: carry on once it has one.
                if let Some((Prompt::SaveAs, _)) = self.prompt { self.pending = Some(a); }
                false
            }
            'd' => self.then(a),
            _ => false,
        }
    }

    /// A key while a prompt is up. Returns true to close the window.
    fn prompt_key(&mut self, conn: &mut Connection, e: &Event) -> std::io::Result<bool> {
        let Event::Key { code, mods, .. } = *e else { return Ok(false) };
        let Some((kind, mut line)) = self.prompt.take() else { return Ok(false) };
        if let Prompt::Unsaved(a) = kind {
            return Ok(match code {
                S | Y | ENTER => self.unsaved(a, 's'),
                D | N => self.unsaved(a, 'd'),
                ESC => self.unsaved(a, 'c'),
                _ => { self.prompt = Some((kind, line)); false }
            });
        }
        let ctrl = mods & MOD_CTRL != 0;
        match code {
            C if ctrl => { if let Some(s) = line.copy() { conn.set_clipboard(&s)?; } }
            X if ctrl => { if let Some(s) = line.cut() { conn.set_clipboard(&s)?; } }
            V if ctrl => { let s = conn.get_clipboard()?; line.insert(&s); }
            F3 if kind == Prompt::Find => { self.needle = line.string(); let p = self.cursor; self.find_next(p); }
            _ => match line.key(e) {
                LineAction::Cancel => { self.pending = None; return Ok(false); }
                LineAction::Changed if kind == Prompt::Find => {
                    // Search as you type, from where the current match starts.
                    self.needle = line.string();
                    let from = self.selection().map_or(self.cursor, |s| s.0);
                    if !self.needle.is_empty() { self.find_next(from); }
                }
                LineAction::Submit => return Ok(self.submit(kind, line)),
                _ => {}
            },
        }
        self.prompt = Some((kind, line));
        Ok(false)
    }

    fn submit(&mut self, kind: Prompt, line: LineEdit) -> bool {
        let s = line.string();
        match kind {
            Prompt::Open => if !s.is_empty() { self.load(PathBuf::from(s)); },
            Prompt::SaveAs => {
                if s.is_empty() || s.ends_with('/') { self.prompt = Some((kind, line)); return false; }
                let old = self.path.replace(PathBuf::from(&s));
                if self.save() {
                    if let Some(a) = self.pending.take() { return self.then(a); }
                } else {
                    self.path = old;
                    self.prompt = Some((kind, line));
                }
            }
            Prompt::Find => {
                self.needle = s;
                let p = self.cursor;
                self.find_next(p);
                self.prompt = Some((kind, line));
            }
            Prompt::Goto => match s.trim().parse::<usize>() {
                Ok(n) if n > 0 => { let p = Pos::new(n - 1, 0); self.move_to(p, false); self.top = self.cursor.line.saturating_sub(self.rows() / 2); }
                _ => { self.message = format!("Not a line number: {}", s); }
            },
            Prompt::Unsaved(_) => {}
        }
        false
    }

    /// A key in the text. Returns true to close the window.
    fn key(&mut self, conn: &mut Connection, e: &Event) -> std::io::Result<bool> {
        let Event::Key { code, mods, ref text, .. } = *e else { return Ok(false) };
        let (shift, ctrl) = (mods & MOD_SHIFT != 0, mods & MOD_CTRL != 0);
        if !matches!(code, UP | DOWN | PAGEUP | PAGEDOWN) { self.want_x = None; }
        let page = self.rows().saturating_sub(1).max(1) as isize;
        let c = self.cursor;
        match code {
            LEFT if ctrl => { let p = self.word_left(c); self.move_to(p, shift); }
            RIGHT if ctrl => { let p = self.word_right(c); self.move_to(p, shift); }
            LEFT => { let p = match self.selection() { Some((a, _)) if !shift => a, _ => self.left_of(c) }; self.move_to(p, shift); }
            RIGHT => { let p = match self.selection() { Some((_, b)) if !shift => b, _ => self.right_of(c) }; self.move_to(p, shift); }
            UP if ctrl => self.scroll(-1),
            DOWN if ctrl => self.scroll(1),
            UP => self.vertical(-1, shift),
            DOWN => self.vertical(1, shift),
            PAGEUP => { self.scroll(-page); self.vertical(-page, shift); }
            PAGEDOWN => { self.scroll(page); self.vertical(page, shift); }
            HOME if ctrl => self.move_to(Pos::default(), shift),
            END if ctrl => { let p = self.buf.end(); self.move_to(p, shift); }
            HOME => {
                // To the first non-blank, then to the start of the line.
                let ind = self.buf.lines[c.line].iter().take_while(|c| c.is_whitespace()).count();
                self.move_to(Pos::new(c.line, if c.col == ind { 0 } else { ind }), shift);
            }
            END => self.move_to(Pos::new(c.line, self.buf.line_len(c.line)), shift),
            ENTER | KPENTER => {
                let ind: String = self.buf.lines[c.line].iter().take(c.col).take_while(|c| **c == ' ' || **c == '\t').collect();
                self.type_text(&format!("\n{}", ind), false);
            }
            TAB if shift => self.indent(true),
            TAB if self.selection().is_some_and(|(a, b)| a.line != b.line) => self.indent(false),
            TAB => { let x = vx(&self.buf.lines[c.line], c.col); self.type_text(&" ".repeat(TAB_W - x % TAB_W), true); }
            BACKSPACE => {
                if !self.delete_selection() {
                    let from = if ctrl { self.word_left(c) } else { self.left_of(c) };
                    self.cursor = self.buf.delete(from, c);
                }
                self.reveal();
            }
            DELETE => {
                if !self.delete_selection() {
                    let to = if ctrl { self.word_right(c) } else { self.right_of(c) };
                    self.cursor = self.buf.delete(c, to);
                }
                self.reveal();
            }
            F3 => { if !self.needle.is_empty() { let p = self.cursor; self.find_next(p); } else { self.open_prompt(Prompt::Find); } }
            A if ctrl => { self.anchor = Some(Pos::default()); self.cursor = self.buf.end(); self.reveal(); }
            C if ctrl => { if let Some((a, b)) = self.selection() { conn.set_clipboard(&self.buf.slice(a, b))?; } }
            X if ctrl => {
                if let Some((a, b)) = self.selection() {
                    conn.set_clipboard(&self.buf.slice(a, b))?;
                    self.delete_selection();
                    self.reveal();
                }
            }
            V if ctrl => { let s = conn.get_clipboard()?; if !s.is_empty() { self.type_text(&s, false); } }
            Z if ctrl && shift => self.redo(),
            Z if ctrl => self.undo(),
            Y if ctrl => self.redo(),
            S if ctrl && shift => self.open_prompt(Prompt::SaveAs),
            S if ctrl => { self.save(); }
            O if ctrl => return Ok(self.guard(After::Open)),
            N if ctrl => return Ok(self.guard(After::New)),
            F if ctrl => self.open_prompt(Prompt::Find),
            G if ctrl => self.open_prompt(Prompt::Goto),
            W | Q if ctrl => return Ok(self.guard(After::Close)),
            _ if ctrl => {}
            _ => {
                let t: String = text.chars().filter(|c| !c.is_control()).collect();
                if !t.is_empty() { self.type_text(&t, true); }
            }
        }
        Ok(false)
    }

    fn undo(&mut self) {
        match self.buf.undo() { Some(p) => { self.cursor = p; self.anchor = None; self.reveal(); } None => self.message = "Nothing to undo".into() }
    }
    fn redo(&mut self) {
        match self.buf.redo() { Some(p) => { self.cursor = p; self.anchor = None; self.reveal(); } None => self.message = "Nothing to redo".into() }
    }

    /// A left-button press in the text.
    fn press(&mut self, x: i32, y: i32, shift: bool) {
        let p = self.pos_at(x, y);
        let (t, at, n) = self.clicks;
        let n = if at == p && t.elapsed() < Duration::from_millis(400) { n % 3 + 1 } else { 1 };
        self.clicks = (Instant::now(), p, n);
        self.want_x = None;
        match n {
            2 => {
                let l = &self.buf.lines[p.line];
                let w = |i: usize| l.get(i).is_some_and(|&c| is_word(c));
                let (mut a, mut b) = (p.col, p.col);
                if w(p.col) || (p.col > 0 && w(p.col - 1)) {
                    while a > 0 && w(a - 1) { a -= 1; }
                    while w(b) { b += 1; }
                } else if p.col < l.len() { b += 1; }
                self.anchor = Some(Pos::new(p.line, a));
                self.cursor = Pos::new(p.line, b);
            }
            3 => {
                self.anchor = Some(Pos::new(p.line, 0));
                self.cursor = if p.line + 1 < self.buf.lines.len() { Pos::new(p.line + 1, 0) } else { Pos::new(p.line, self.buf.line_len(p.line)) };
            }
            _ => self.move_to(p, shift),
        }
        self.buf.break_merge();
        self.dragging = true;
    }

    fn drag(&mut self, x: i32, y: i32) {
        let r = self.text_rect();
        // Past the top or bottom edge: scroll a line.
        if y < r.y { self.scroll(-1); } else if y >= r.bottom() { self.scroll(1); }
        let p = self.pos_at(x, y.clamp(r.y, r.bottom() - 1));
        if self.clicks.2 == 1 { self.move_to(p, true); }
    }

    fn draw(&mut self, pending_tool: &mut Option<usize>) {
        let f = gfx::font();
        let (w, h) = (self.win.width(), self.win.height());
        let tr = self.text_rect();
        let gw = self.gutter_w();
        let (rows, cols) = (self.rows(), self.cols());
        let sel = self.selection();
        let p = self.ptr;
        let (cursor, top, left, focused) = (self.cursor, self.top, self.left, self.focused && self.prompt.is_none());
        let status = self.status();
        let mut c = self.win.canvas();
        // Toolbar.
        c.fill(Rect::new(0, 0, w, TOOLBAR_H), theme::BG);
        c.fill(Rect::new(0, TOOLBAR_H - 1, w, 1), theme::BORDER);
        let mut x = 6;
        for (i, (name, bw)) in TOOLS.iter().enumerate() {
            if ui::button(&mut c, &p, Rect::new(x, 4, *bw, TOOLBAR_H - 9), name) { *pending_tool = Some(i); }
            x += bw + 4;
        }
        // Text and gutter.
        c.fill(tr, theme::FIELD);
        c.fill(Rect::new(0, tr.y, gw, tr.h), GUTTER_BG);
        let clip = c.set_clip(tr);
        for row in 0..rows + 1 {
            let li = top + row;
            if li >= self.buf.lines.len() { break; }
            let y = tr.y + row as i32 * f.height;
            let line = &self.buf.lines[li];
            let num = (li + 1).to_string();
            c.text(gw - f.width - f.text_width(&num), y, &num, if li == cursor.line { theme::FG } else { GUTTER_FG });
            let tx = gw + PAD;
            let tclip = c.set_clip(Rect::new(gw, tr.y, tr.w - gw, tr.h).intersect(&tr));
            if sel.is_none() && li == cursor.line && focused { c.fill(Rect::new(gw, y, tr.w - gw, f.height), CURRENT_LINE); }
            if let Some((a, b)) = sel {
                if li >= a.line && li <= b.line {
                    let s = if li == a.line { vx(line, a.col) } else { 0 };
                    // A selected line break shows as one more cell.
                    let e = if li == b.line { vx(line, b.col) } else { vx(line, line.len()) + 1 };
                    let (s, e) = (s.max(left) - left, e.max(left) - left);
                    if e > s { c.fill(Rect::new(tx + s as i32 * f.width, y, (e - s) as i32 * f.width, f.height), if matches!(self.prompt, Some((Prompt::Find, _))) { MATCH } else { theme::SELECTION }); }
                }
            }
            let mut v = 0;
            for &ch in line.iter() {
                if v >= left + cols + 1 { break; }
                let wch = if ch == '\t' { (v / TAB_W + 1) * TAB_W - v } else { 1 };
                if ch != '\t' && v >= left { c.bitmap(tx + (v - left) as i32 * f.width, y, f.glyph(ch), f.width, f.height, theme::FG); }
                v += wch;
            }
            if li == cursor.line {
                let cx = vx(line, cursor.col);
                if cx >= left {
                    let px = tx + (cx - left) as i32 * f.width;
                    if focused { c.fill(Rect::new(px, y, 2, f.height), theme::ACCENT); } else { c.fill(Rect::new(px, y, 1, f.height), GUTTER_FG); }
                }
            }
            c.set_clip(tclip);
        }
        c.set_clip(clip);
        // Status bar, or the prompt.
        let sr = Rect::new(0, h - STATUS_H, w, STATUS_H);
        c.fill(sr, theme::BG);
        c.fill(Rect::new(0, sr.y, w, 1), theme::BORDER);
        let ty = sr.y + (STATUS_H - f.height) / 2;
        match &mut self.prompt {
            Some((Prompt::Unsaved(_), _)) => {
                let n = c.text(8, ty, "Unsaved changes:", theme::FG);
                let mut x = 16 + n;
                for (i, l) in ["Save", "Discard", "Cancel"].iter().enumerate() {
                    if ui::button(&mut c, &p, Rect::new(x, sr.y + 3, 76, STATUS_H - 6), l) { *pending_tool = Some(100 + i); }
                    x += 80;
                }
                c.text(x + 8, ty, "(S / D / Esc)", GUTTER_FG);
            }
            Some((kind, line)) => {
                let n = c.text(8, ty, kind.label(), theme::FG);
                let right = if self.message.is_empty() { 0 } else { f.text_width(&self.message) + 16 };
                line.draw(&mut c, Rect::new(16 + n, sr.y + 3, w - 24 - n - right, STATUS_H - 6), self.focused);
                if right > 0 { c.text(w - right + 8, ty, &self.message, GUTTER_FG); }
            }
            None => {
                c.text(8, ty, &status.0, theme::FG);
                let rw = f.text_width(&status.1);
                c.text(w - rw - 8, ty, &status.1, GUTTER_FG);
            }
        }
        self.ptr.end_frame();
    }

    fn status(&self) -> (String, String) {
        let left = if self.message.is_empty() {
            self.path.as_ref().map_or("Untitled".into(), |p| p.display().to_string()) + if self.buf.modified() { " (modified)" } else { "" }
        } else { self.message.clone() };
        let sel = self.selection().map(|(a, b)| format!("{} selected   ", self.buf.slice(a, b).chars().count())).unwrap_or_default();
        let col = vx(&self.buf.lines[self.cursor.line], self.cursor.col) + 1;
        (left, format!("{}Ln {}, Col {}   {}", sel, self.cursor.line + 1, col, if self.buf.crlf { "CRLF" } else { "LF" }))
    }

    /// A toolbar or status-bar button. Returns true to close.
    fn tool(&mut self, conn: &mut Connection, i: usize) -> std::io::Result<bool> {
        Ok(match i {
            0 => self.guard(After::New),
            1 => self.guard(After::Open),
            2 => { self.save(); false }
            3 => { self.open_prompt(Prompt::SaveAs); false }
            4 => { self.undo(); false }
            5 => { self.redo(); false }
            6 => { self.open_prompt(Prompt::Find); false }
            100..=102 => match self.prompt {
                Some((Prompt::Unsaved(a), _)) => self.unsaved(a, ['s', 'd', 'c'][i - 100]),
                _ => false,
            },
            _ => { let _ = conn; false }
        })
    }
}

fn main() -> std::io::Result<()> {
    let arg = std::env::args().nth(1);
    if matches!(arg.as_deref(), Some("-h" | "--help")) {
        eprintln!("usage: edit [FILE]");
        return Ok(());
    }
    let mut conn = Connection::connect("edit")?;
    let f = gfx::font();
    let (w, h) = ((84 * f.width + 60) as u32, (32 * f.height + TOOLBAR_H + STATUS_H) as u32);
    let w = w.min(conn.screen_width.saturating_sub(40).max(320));
    let h = h.min(conn.screen_height.saturating_sub(80).max(200));
    let win = conn.create_window("Edit", w, h)?;
    let mut ed = Editor {
        win, ptr: Pointer::default(), buf: Buffer::new(""), path: None, cursor: Pos::default(), anchor: None, want_x: None,
        top: 0, left: 0, prompt: None, message: String::new(), needle: String::new(), focused: false, dragging: false,
        clicks: (Instant::now(), Pos::default(), 0), title: String::new(), dirty: true, pending: None,
    };
    if let Some(a) = arg {
        let p = PathBuf::from(&a);
        let p = if p.is_absolute() { p } else { std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p) };
        ed.load(p);
    }
    let mut mods = 0;
    loop {
        if ed.dirty && !ed.win.waiting() {
            let mut tool = None;
            ed.draw(&mut tool);
            ed.dirty = false;
            if let Some(i) = tool {
                if ed.tool(&mut conn, i)? { break; }
                // The click changed what that frame showed.
                ed.draw(&mut None);
            }
            ed.update_title(&conn)?;
            let b = ed.win.bounds();
            ed.win.commit(&conn, b)?;
        }
        let e = match conn.next_event() {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => return Ok(()),
            Err(e) => return Err(e),
        };
        if !ed.win.handle(&e) { continue; }
        if ed.win.configure(&conn, &e)? { ed.reveal(); ed.dirty = true; continue; }
        // Messages last until the next key or click.
        if matches!(e, Event::Key { value: 1, .. } | Event::PointerButton { pressed: true, .. }) && !matches!(ed.prompt, Some((Prompt::Find, _))) { ed.message.clear(); }
        let tr = ed.text_rect();
        ed.dirty |= ed.ptr.handle(&e);
        let close = match e {
            Event::CloseRequest { .. } => ed.guard(After::Close),
            Event::Focus { focused, .. } => { ed.focused = focused; ed.dragging = false; ed.dirty = true; false }
            Event::Key { value, mods: m, .. } => {
                mods = m;
                if value == 0 { continue; }
                ed.dirty = true;
                if ed.prompt.is_some() { ed.prompt_key(&mut conn, &e)? } else { ed.key(&mut conn, &e)? }
            }
            Event::PointerButton { button: proto::BTN_LEFT, pressed, .. } => {
                if pressed && tr.contains(ed.ptr.x, ed.ptr.y) {
                    // A click in the text closes the prompt (except the unsaved question).
                    if !matches!(ed.prompt, Some((Prompt::Unsaved(_), _))) { ed.prompt = None; }
                    let (x, y) = (ed.ptr.x, ed.ptr.y);
                    ed.press(x, y, mods & MOD_SHIFT != 0);
                } else if pressed {
                    let sr = Rect::new(0, ed.win.height() - STATUS_H, ed.win.width(), STATUS_H);
                    let x = ed.ptr.x;
                    if let (true, Some((kind, line))) = (sr.contains(x, ed.ptr.y), ed.prompt.as_mut()) {
                        // Put the prompt's cursor where it was clicked (the field starts after its label).
                        let n = gfx::font().text_width(kind.label());
                        line.click(Rect::new(16 + n, sr.y + 3, 0, 0), x);
                    }
                } else {
                    ed.dragging = false;
                }
                false
            }
            Event::PointerMotion { x, y, .. } if ed.dragging => { ed.drag(x, y); false }
            Event::Scroll { delta, .. } => { ed.scroll(-(delta as isize) * 3); ed.dirty = true; false }
            _ => false,
        };
        if close { break; }
    }
    let _ = ed.win.destroy(&conn);
    Ok(())
}
