//! xdg_positioner: where a popup goes, relative to its parent's window geometry.
//!
//! The popup is placed against a point on the anchor rectangle (an edge or corner, or
//! its middle), extends from it in the gravity's direction, is moved by the offset, and
//! is then kept inside the constraint area (here: the toplevel's window, since popups
//! are drawn into it) by flipping, sliding or shrinking as the client allows.
use gfx::Rect;

#[derive(Clone, Copy, Debug, Default)]
pub struct Positioner {
    pub w: i32,
    pub h: i32,
    pub anchor_rect: Rect,
    pub anchor: u32,
    pub gravity: u32,
    pub adjust: u32,
    pub off_x: i32,
    pub off_y: i32,
}

const SLIDE_X: u32 = 1;
const SLIDE_Y: u32 = 2;
const FLIP_X: u32 = 4;
const FLIP_Y: u32 = 8;
const RESIZE_X: u32 = 16;
const RESIZE_Y: u32 = 32;

/// (horizontal, vertical) of an anchor/gravity value: -1 left/top, 0 middle, 1 right/bottom.
fn dir(v: u32) -> (i32, i32) {
    match v {
        1 => (0, -1),  // top
        2 => (0, 1),   // bottom
        3 => (-1, 0),  // left
        4 => (1, 0),   // right
        5 => (-1, -1), // top_left
        6 => (-1, 1),  // bottom_left
        7 => (1, -1),  // top_right
        8 => (1, 1),   // bottom_right
        _ => (0, 0),
    }
}

fn axis_pos(a0: i32, alen: i32, adir: i32, gdir: i32, len: i32, off: i32) -> i32 {
    let p = match adir { -1 => a0, 1 => a0 + alen, _ => a0 + alen / 2 };
    let s = match gdir { -1 => p - len, 1 => p, _ => p - len / 2 };
    s + off
}

impl Positioner {
    fn place_with(&self, anchor: (i32, i32), gravity: (i32, i32), off: (i32, i32)) -> Rect {
        let a = self.anchor_rect;
        Rect::new(
            axis_pos(a.x, a.w, anchor.0, gravity.0, self.w, off.0),
            axis_pos(a.y, a.h, anchor.1, gravity.1, self.h, off.1),
            self.w,
            self.h,
        )
    }

    /// The popup's rectangle in the parent's geometry coordinates, kept inside `bounds`
    /// (same coordinates).
    pub fn place(&self, bounds: Rect) -> Rect {
        let (ad, gd) = (dir(self.anchor), dir(self.gravity));
        let mut r = self.place_with(ad, gd, (self.off_x, self.off_y));
        let out_x = |r: &Rect| r.x < bounds.x || r.right() > bounds.right();
        let out_y = |r: &Rect| r.y < bounds.y || r.bottom() > bounds.bottom();
        if out_x(&r) && self.adjust & FLIP_X != 0 {
            let f = self.place_with((-ad.0, ad.1), (-gd.0, gd.1), (-self.off_x, self.off_y));
            if !out_x(&f) { r.x = f.x; }
        }
        if out_y(&r) && self.adjust & FLIP_Y != 0 {
            let f = self.place_with((ad.0, -ad.1), (gd.0, -gd.1), (self.off_x, -self.off_y));
            if !out_y(&f) { r.y = f.y; }
        }
        if out_x(&r) && self.adjust & SLIDE_X != 0 {
            if r.right() > bounds.right() { r.x = bounds.right() - r.w; }
            if r.x < bounds.x { r.x = bounds.x; }
        }
        if out_y(&r) && self.adjust & SLIDE_Y != 0 {
            if r.bottom() > bounds.bottom() { r.y = bounds.bottom() - r.h; }
            if r.y < bounds.y { r.y = bounds.y; }
        }
        if out_x(&r) && self.adjust & RESIZE_X != 0 {
            let x0 = r.x.max(bounds.x);
            r.w = (r.right().min(bounds.right()) - x0).max(1);
            r.x = x0;
        }
        if out_y(&r) && self.adjust & RESIZE_Y != 0 {
            let y0 = r.y.max(bounds.y);
            r.h = (r.bottom().min(bounds.bottom()) - y0).max(1);
            r.y = y0;
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu() -> Positioner {
        // A menu under a 40x20 button at (100, 0): anchor bottom-left, gravity bottom-right.
        Positioner { w: 200, h: 300, anchor_rect: Rect::new(100, 0, 40, 20), anchor: 6, gravity: 8, ..Default::default() }
    }

    #[test]
    fn plain() {
        assert_eq!(menu().place(Rect::new(0, 0, 1000, 1000)), Rect::new(100, 20, 200, 300));
        let mut p = menu();
        p.anchor = 0;
        p.gravity = 0;
        assert_eq!(p.place(Rect::new(0, 0, 1000, 1000)), Rect::new(20, -140, 200, 300));
    }

    #[test]
    fn flip_and_slide() {
        let mut p = menu();
        p.anchor_rect = Rect::new(100, 700, 40, 20);
        p.adjust = FLIP_Y | SLIDE_X;
        // Does not fit below: flipped above the button.
        assert_eq!(p.place(Rect::new(0, 0, 1000, 800)), Rect::new(100, 400, 200, 300));
        // Too far right: slid left.
        p.anchor_rect = Rect::new(900, 100, 40, 20);
        assert_eq!(p.place(Rect::new(0, 0, 1000, 800)), Rect::new(800, 120, 200, 300));
    }

    #[test]
    fn resize() {
        let mut p = menu();
        p.adjust = RESIZE_Y;
        assert_eq!(p.place(Rect::new(0, 0, 1000, 200)), Rect::new(100, 20, 200, 180));
    }
}
