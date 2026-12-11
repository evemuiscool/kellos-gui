//! The first app: buttons, a text field, the pointer position. `demo [N]` opens N
//! windows (default 1).
use client::ui::{self, theme, Pointer};
use client::{rgb, Connection, Event, Rect, Window};

struct App {
    win: Window,
    ptr: Pointer,
    clicks: u32,
    accent: client::Color,
    text: String,
    focused: bool,
    last_key: String,
}

impl App {
    fn draw(&mut self) {
        let (w, h) = (self.win.width(), self.win.height());
        let mut clicked = [false; 3];
        let clear;
        {
            let p = self.ptr;
            let mut c = self.win.canvas();
            c.fill(Rect::new(0, 0, w, h), theme::BG);
            c.fill(Rect::new(0, 0, w, 40), self.accent);
            c.text(12, 12, "Hello from the rust-os GUI", rgb(255, 255, 255));
            let names = ["Red", "Green", "Blue"];
            for (i, name) in names.iter().enumerate() {
                clicked[i] = ui::button(&mut c, &p, Rect::new(12 + i as i32 * 96, 56, 88, 28), name);
            }
            ui::label(&mut c, 12, 100, &format!("clicks: {}", self.clicks));
            let pos = if p.inside { format!("pointer: {}, {}", p.x, p.y) } else { "pointer: outside".into() };
            ui::label(&mut c, 12, 122, &pos);
            ui::label(&mut c, 12, 144, &format!("last key: {}", self.last_key));
            ui::label(&mut c, 12, 166, &format!("size: {} x {}", w, h));
            ui::text_field(&mut c, Rect::new(12, 190, w - 24, 26), &self.text, self.focused);
            clear = ui::button(&mut c, &p, Rect::new(12, 226, 88, 28), "Clear");
        }
        let colors = [rgb(0xBF, 0x61, 0x6A), rgb(0x6A, 0x9F, 0x5A), self::BLUE];
        for i in 0..3 {
            if clicked[i] { self.accent = colors[i]; self.clicks += 1; }
        }
        if clear { self.text.clear(); self.clicks += 1; }
        self.ptr.end_frame();
        if clicked.iter().any(|&c| c) || clear {
            // The click changed state the frame already drew: draw again.
            self.draw();
        }
    }
}

const BLUE: client::Color = rgb(0x5E, 0x81, 0xAC);

fn main() -> std::io::Result<()> {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let mut conn = Connection::connect("demo")?;
    let mut apps = Vec::new();
    for i in 0..n {
        let win = conn.create_window(&format!("Demo {}", i + 1), 420, 270)?;
        apps.push(App { win, ptr: Pointer::default(), clicks: 0, accent: BLUE, text: String::new(), focused: false, last_key: "-".into() });
    }
    for a in apps.iter_mut() {
        a.draw();
        a.win.commit(&conn, a.win.bounds())?;
    }
    while !apps.is_empty() {
        let e = match conn.next_event() {
            Ok(e) => e,
            // The compositor quit: so do we.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => return Ok(()),
            Err(e) => return Err(e),
        };
        let Some(i) = apps.iter_mut().position(|a| a.win.handle(&e)) else { continue };
        let a = &mut apps[i];
        let mut redraw = a.ptr.handle(&e) | a.win.configure(&conn, &e)?;
        match &e {
            Event::CloseRequest { .. } => {
                let a = apps.remove(i);
                a.win.destroy(&conn)?;
                continue;
            }
            Event::Focus { focused, .. } => { a.focused = *focused; redraw = true; }
            Event::Key { code, value, text, .. } if *value != 0 => {
                a.last_key = format!("code {} {:?}", code, text);
                ui::edit(&mut a.text, &e);
                redraw = true;
            }
            _ => {}
        }
        if redraw {
            a.draw();
            let b = a.win.bounds();
            a.win.commit(&conn, b)?;
        }
    }
    Ok(())
}
