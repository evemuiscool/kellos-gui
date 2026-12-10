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
