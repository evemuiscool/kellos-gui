//! A small immediate-mode widget kit: the app redraws its widgets from its own state
//! each frame and asks them what the pointer did. The start of the toolkit.
use crate::{rgb, Canvas, Color, Event, Rect};

pub mod theme {
    use super::*;
    pub const BG: Color = rgb(0xEC, 0xEF, 0xF4);
    pub const FG: Color = rgb(0x2E, 0x34, 0x40);
    pub const ACCENT: Color = rgb(0x5E, 0x81, 0xAC);
    pub const BUTTON: Color = rgb(0xD8, 0xDE, 0xE9);
    pub const BUTTON_HOVER: Color = rgb(0xC9, 0xD2, 0xE0);
    pub const BUTTON_DOWN: Color = rgb(0xA9, 0xB6, 0xCC);
    pub const BORDER: Color = rgb(0x8F, 0x9B, 0xB0);
    pub const FIELD: Color = rgb(0xFF, 0xFF, 0xFF);
    pub const SELECTION: Color = rgb(0xB8, 0xCC, 0xE4);
}

/// Pointer state for a window, fed from its events.
#[derive(Default, Clone, Copy, Debug)]
pub struct Pointer {
    pub x: i32,
    pub y: i32,
    pub inside: bool,
    pub down: bool,
    /// Where the left button went down (a click is down and up in the same widget).
    pub down_at: (i32, i32),
    /// Set by a release this frame: where the press began and where it ended.
    pub clicked: Option<((i32, i32), (i32, i32))>,
}

impl Pointer {
    /// Track `e`; returns true if it changed anything (worth a redraw).
    pub fn handle(&mut self, e: &Event) -> bool {
        match *e {
            Event::PointerMotion { x, y, .. } => { self.x = x; self.y = y; self.inside = true; true }
            Event::PointerLeave { .. } => { self.inside = false; true }
            Event::PointerButton { button: proto::BTN_LEFT, pressed, .. } => {
                if pressed {
                    self.down = true;
                    self.down_at = (self.x, self.y);
                } else if self.down {
                    self.down = false;
                    self.clicked = Some((self.down_at, (self.x, self.y)));
                }
                true
            }
            _ => false,
        }
    }
    /// Call after drawing a frame: clicks are only reported once.
    pub fn end_frame(&mut self) { self.clicked = None; }
}

/// A push button; returns true when it was clicked.
pub fn button(c: &mut Canvas, p: &Pointer, r: Rect, label: &str) -> bool {
    let hover = p.inside && r.contains(p.x, p.y);
    let pressing = p.down && r.contains(p.down_at.0, p.down_at.1) && hover;
    c.fill(r, if pressing { theme::BUTTON_DOWN } else if hover { theme::BUTTON_HOVER } else { theme::BUTTON });
    c.outline(r, theme::BORDER);
    c.text_centered(r, label, theme::FG);
    matches!(p.clicked, Some((a, b)) if r.contains(a.0, a.1) && r.contains(b.0, b.1))
}

pub fn label(c: &mut Canvas, x: i32, y: i32, s: &str) { c.text(x, y, s, theme::FG); }

/// A one-line text field showing `text`, with a cursor when `focused`.
pub fn text_field(c: &mut Canvas, r: Rect, text: &str, focused: bool) {
    c.fill(r, theme::FIELD);
    c.outline(r, if focused { theme::ACCENT } else { theme::BORDER });
    let f = gfx::font();
    let room = ((r.w - 8) / f.width).max(0) as usize;
    let n = text.chars().count();
    let shown: String = text.chars().skip(n.saturating_sub(room.saturating_sub(1))).collect();
    let ty = r.y + (r.h - f.height) / 2;
    let w = c.text(r.x + 4, ty, &shown, theme::FG);
    if focused { c.fill(Rect::new(r.x + 4 + w, ty, 2, f.height), theme::ACCENT); }
}

/// Edit `text` with a key event's text (Backspace deletes). Returns true if it changed.
pub fn edit(text: &mut String, e: &Event) -> bool {
    let Event::Key { value, text: t, code, .. } = e else { return false };
    if *value == 0 { return false; }
    if *code == 14 { return text.pop().is_some(); } // KEY_BACKSPACE
    let printable: String = t.chars().filter(|c| !c.is_control()).collect();
    text.push_str(&printable);
    !printable.is_empty()
}

/// What a key did to a `LineEdit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAction { None, Changed, Moved, Submit, Cancel }

/// A one-line text input with a cursor and a selection (Shift+arrows, Ctrl+A), for
/// prompts and fields. Clipboard keys (Ctrl+C/X/V) are the app's: see `copy`, `cut`
/// and `insert`.
#[derive(Default, Clone, Debug)]
pub struct LineEdit {
    pub text: Vec<char>,
    pub cursor: usize,
    /// The other end of the selection, if there is one.
    pub anchor: Option<usize>,
    /// First char shown (scrolls to keep the cursor in view).
    scroll: usize,
}

impl LineEdit {
    pub fn new(s: &str) -> LineEdit {
        let text: Vec<char> = s.chars().collect();
        LineEdit { cursor: text.len(), text, anchor: None, scroll: 0 }
    }
    pub fn string(&self) -> String { self.text.iter().collect() }
    pub fn set(&mut self, s: &str) { *self = LineEdit::new(s); }
    pub fn select_all(&mut self) { self.anchor = Some(0); self.cursor = self.text.len(); }
    /// The selected range, if not empty.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.cursor).then(|| (a.min(self.cursor), a.max(self.cursor)))
    }
    pub fn selected(&self) -> Option<String> { self.selection().map(|(a, b)| self.text[a..b].iter().collect()) }
    fn delete_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection() else { self.anchor = None; return false };
        self.text.drain(a..b);
        self.cursor = a;
        self.anchor = None;
        true
    }
    /// Type `s` over the selection (newlines become spaces).
    pub fn insert(&mut self, s: &str) {
        self.delete_selection();
        for ch in s.chars().map(|c| if c == '\n' || c == '\t' { ' ' } else { c }).filter(|c| !c.is_control()) {
            self.text.insert(self.cursor, ch);
            self.cursor += 1;
        }
    }
    pub fn copy(&self) -> Option<String> { self.selected() }
    pub fn cut(&mut self) -> Option<String> { let s = self.selected(); self.delete_selection(); s }

    /// Apply a key event (presses and repeats only).
    pub fn key(&mut self, e: &Event) -> LineAction {
        use proto::keys::*;
        let Event::Key { code, value, mods, text, .. } = e else { return LineAction::None };
        if *value == 0 { return LineAction::None; }
        let (shift, ctrl) = (mods & proto::MOD_SHIFT != 0, mods & proto::MOD_CTRL != 0);
        let mv = |s: &mut LineEdit, to: usize| {
            if shift { s.anchor.get_or_insert(s.cursor); } else { s.anchor = None; }
            s.cursor = to;
            LineAction::Moved
        };
        let word_left = |t: &[char], mut i: usize| { while i > 0 && !t[i - 1].is_alphanumeric() { i -= 1; } while i > 0 && t[i - 1].is_alphanumeric() { i -= 1; } i };
        let word_right = |t: &[char], mut i: usize| { while i < t.len() && !t[i].is_alphanumeric() { i += 1; } while i < t.len() && t[i].is_alphanumeric() { i += 1; } i };
        match *code {
            ENTER | KPENTER => LineAction::Submit,
            ESC => LineAction::Cancel,
            LEFT if ctrl => { let to = word_left(&self.text, self.cursor); mv(self, to) }
            RIGHT if ctrl => { let to = word_right(&self.text, self.cursor); mv(self, to) }
            LEFT => { let to = match self.selection() { Some((a, _)) if !shift => a, _ => self.cursor.saturating_sub(1) }; mv(self, to) }
            RIGHT => { let to = match self.selection() { Some((_, b)) if !shift => b, _ => (self.cursor + 1).min(self.text.len()) }; mv(self, to) }
            HOME => mv(self, 0),
            END => { let n = self.text.len(); mv(self, n) }
            A if ctrl => { self.select_all(); LineAction::Moved }
            BACKSPACE => {
                if self.delete_selection() { return LineAction::Changed; }
                if self.cursor == 0 { return LineAction::None; }
                let from = if ctrl { word_left(&self.text, self.cursor) } else { self.cursor - 1 };
                self.text.drain(from..self.cursor);
                self.cursor = from;
                LineAction::Changed
            }
            DELETE => {
                if self.delete_selection() { return LineAction::Changed; }
                if self.cursor >= self.text.len() { return LineAction::None; }
                let to = if ctrl { word_right(&self.text, self.cursor) } else { self.cursor + 1 };
                self.text.drain(self.cursor..to);
                LineAction::Changed
            }
            _ if ctrl => LineAction::None,
            _ => {
                let t: String = text.chars().filter(|c| !c.is_control()).collect();
                if t.is_empty() { return LineAction::None; }
                self.insert(&t);
                LineAction::Changed
            }
        }
    }

    /// Draw it in `r`, with the cursor and selection when `focused`.
    pub fn draw(&mut self, c: &mut Canvas, r: Rect, focused: bool) {
        c.fill(r, theme::FIELD);
        c.outline(r, if focused { theme::ACCENT } else { theme::BORDER });
        let f = gfx::font();
        let room = ((r.w - 8) / f.width).max(1) as usize;
        if self.cursor < self.scroll { self.scroll = self.cursor; }
        if self.cursor >= self.scroll + room { self.scroll = self.cursor + 1 - room; }
        let ty = r.y + (r.h - f.height) / 2;
        let clip = c.set_clip(r.inset(1));
        if let (Some((a, b)), true) = (self.selection(), focused) {
            let (a, b) = (a.max(self.scroll) - self.scroll, b.max(self.scroll) - self.scroll);
            if b > a { c.fill(Rect::new(r.x + 4 + a as i32 * f.width, ty, (b - a) as i32 * f.width, f.height), theme::SELECTION); }
        }
        let shown: String = self.text.iter().skip(self.scroll).take(room).collect();
        c.text(r.x + 4, ty, &shown, theme::FG);
        if focused { c.fill(Rect::new(r.x + 4 + (self.cursor - self.scroll) as i32 * f.width, ty, 2, f.height), theme::ACCENT); }
        c.set_clip(clip);
    }

    /// Put the cursor at pixel `x` of a field drawn in `r` (a click).
    pub fn click(&mut self, r: Rect, x: i32) {
        let f = gfx::font();
        let i = self.scroll + ((x - r.x - 4 + f.width / 2).max(0) / f.width) as usize;
        self.cursor = i.min(self.text.len());
        self.anchor = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::keys::*;

    fn key(code: u32, mods: u32, text: &str) -> Event { Event::Key { id: 1, code, value: 1, mods, text: text.into() } }

    #[test]
    fn line_edit() {
        let mut l = LineEdit::new("hello world");
        assert_eq!(l.key(&key(BACKSPACE, proto::MOD_CTRL, "")), LineAction::Changed);
        assert_eq!(l.string(), "hello ");
        l.key(&key(HOME, 0, ""));
        l.key(&key(RIGHT, proto::MOD_SHIFT, ""));
        l.key(&key(RIGHT, proto::MOD_SHIFT, ""));
        assert_eq!(l.selected().as_deref(), Some("he"));
        l.key(&key(30, proto::MOD_SHIFT, "A"));
        assert_eq!(l.string(), "Allo ");
        assert_eq!(l.cursor, 1);
        l.key(&key(A, proto::MOD_CTRL, "\x01"));
        assert_eq!(l.cut().as_deref(), Some("Allo "));
        l.insert("a\nb");
        assert_eq!(l.string(), "a b");
        assert_eq!(l.key(&key(ENTER, 0, "\r")), LineAction::Submit);
        assert_eq!(l.key(&key(ESC, 0, "\x1b")), LineAction::Cancel);
        l.key(&key(LEFT, proto::MOD_CTRL, ""));
        assert_eq!(l.cursor, 2);
        l.key(&key(DELETE, 0, ""));
        assert_eq!(l.string(), "a ");
    }
}
