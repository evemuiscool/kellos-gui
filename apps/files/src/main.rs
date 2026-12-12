//! A file manager.
//!
//!   files [DIR]
//!
//! Double-click or Enter opens: a folder in place, an executable runs, anything else
//! opens in `edit` (beside this program). Backspace or Alt+Up goes up, Ctrl+L edits the
//! path, F2 renames, Delete deletes (after asking), Ctrl+Shift+N makes a folder, Ctrl+C /
//! Ctrl+X / Ctrl+V copy / move files, Ctrl+H shows hidden files, F5 refreshes. Typing
//! letters jumps to names starting with them. Click a column heading to sort by it.
mod fsops;

use client::ui::{self, theme, LineAction, LineEdit, Pointer};
use client::{gfx, proto, rgb, Canvas, Color, Connection, Event, Rect, Window};
use proto::keys::*;
use proto::{MOD_ALT, MOD_CTRL, MOD_SHIFT};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const TOOLBAR_H: i32 = 36;
const HEADER_H: i32 = 22;
const STATUS_H: i32 = 28;
const ROW_PAD: i32 = 6;
const FOLDER: Color = rgb(0xEB, 0xCB, 0x8B);
const FOLDER_DARK: Color = rgb(0xC9, 0xA4, 0x5C);
const EXEC: Color = rgb(0xA3, 0xBE, 0x8C);
const DIM: Color = rgb(0x8F, 0x9B, 0xB0);
const ROW_ALT: Color = rgb(0xF6, 0xF7, 0xFA);
const ERROR: Color = rgb(0xBF, 0x61, 0x6A);

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    dir: bool,
    link: bool,
    exec: bool,
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sort { Name, Size, Modified }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Prompt { Rename, NewFolder, Delete }

/// Files copied or cut, waiting for a paste.
struct Held { paths: Vec<PathBuf>, cut: bool }

fn row_h() -> i32 { gfx::font().height + ROW_PAD }

/// "1.5 MB" and so on.
fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 { v /= 1024.0; i += 1; }
    if i == 0 { format!("{} B", n) } else if v < 10.0 { format!("{:.1} {}", v, U[i]) } else { format!("{:.0} {}", v, U[i]) }
}

/// "YYYY-MM-DD HH:MM" (UTC).
fn date(t: SystemTime) -> String {
    let s = t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (days, rem) = (s.div_euclid(86400), s.rem_euclid(86400));
    // Days to civil date (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, rem / 3600, rem % 3600 / 60)
}

fn read_dir(dir: &Path, hidden: bool) -> std::io::Result<Vec<Entry>> {
    use std::os::unix::fs::PermissionsExt;
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let Ok(e) = e else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        if !hidden && name.starts_with('.') { continue; }
        let link = e.file_type().is_ok_and(|t| t.is_symlink());
        // Follow links for what they point at; a dangling one shows as a plain file.
        let md = std::fs::metadata(e.path()).or_else(|_| e.metadata()).ok();
        let dir = md.as_ref().is_some_and(|m| m.is_dir());
        v.push(Entry {
            name,
            dir,
            link,
            exec: !dir && md.as_ref().is_some_and(|m| m.permissions().mode() & 0o111 != 0),
            size: md.as_ref().map_or(0, |m| m.len()),
            modified: md.and_then(|m| m.modified().ok()),
        });
    }
    Ok(v)
}

/// Draw a small folder or page icon in a `s`-pixel square at (x, y).
fn icon(c: &mut Canvas, x: i32, y: i32, s: i32, e: &Entry) {
    if e.dir {
        c.fill(Rect::new(x, y + 2, s * 2 / 5, 3), FOLDER_DARK);
        c.fill(Rect::new(x, y + 4, s, s - 6), FOLDER);
        c.outline(Rect::new(x, y + 4, s, s - 6), FOLDER_DARK);
    } else {
        let w = s * 3 / 4;
        let r = Rect::new(x + (s - w) / 2, y, w, s);
        c.fill(r, if e.exec { EXEC } else { theme::FIELD });
        c.outline(r, DIM);
        for i in 0..3 { c.fill(Rect::new(r.x + 3, r.y + 4 + i * 3, w - 6, 1), DIM); }
    }
    if e.link { c.fill(Rect::new(x + s - 4, y + s - 4, 4, 4), theme::ACCENT); }
}

struct Files {
    win: Window,
    ptr: Pointer,
    dir: PathBuf,
    entries: Vec<Entry>,
    /// Index into entries.
    sel: Option<usize>,
    top: usize,
    sort: Sort,
    reverse: bool,
    hidden: bool,
    /// The path bar, and whether it has the keyboard.
    path: LineEdit,
    path_focus: bool,
    prompt: Option<(Prompt, LineEdit)>,
    message: String,
    error: bool,
    held: Option<Held>,
    /// Where we came from, for Back.
    history: Vec<PathBuf>,
    /// Type-ahead: what was typed and when.
    typed: (String, Instant),
    last_click: (Instant, Option<usize>),
    focused: bool,
    dirty: bool,
    title: String,
}

impl Files {
    fn list_rect(&self) -> Rect { Rect::new(0, TOOLBAR_H + HEADER_H, self.win.width(), self.win.height() - TOOLBAR_H - HEADER_H - STATUS_H) }
    fn rows(&self) -> usize { (self.list_rect().h / row_h()).max(1) as usize }

    /// Column x positions: name, size (right edge), modified.
    fn columns(&self) -> (i32, i32, i32) {
        let f = gfx::font();
        let w = self.win.width();
        let date_x = w - 17 * f.width - 8;
        (8, date_x - 2 * f.width, date_x)
    }

    fn info(&mut self, s: String) { self.message = s; self.error = false; }
    fn fail(&mut self, s: String) { self.message = s; self.error = true; }

    fn sort_entries(&mut self) {
        let keep = self.sel.and_then(|i| self.entries.get(i)).map(|e| e.name.clone());
        let (sort, rev) = (self.sort, self.reverse);
        self.entries.sort_by(|a, b| {
            let o = match sort {
                Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)),
                Sort::Size => a.size.cmp(&b.size).then_with(|| a.name.cmp(&b.name)),
                Sort::Modified => a.modified.cmp(&b.modified).then_with(|| a.name.cmp(&b.name)),
            };
            // Folders first, whichever way.
            b.dir.cmp(&a.dir).then(if rev { o.reverse() } else { o })
        });
        if let Some(n) = keep { self.select_name(&n); }
    }

    fn select_name(&mut self, name: &str) {
        self.sel = self.entries.iter().position(|e| e.name == name);
        self.reveal();
    }

    /// Re-read the folder, keeping the selection by name.
    fn refresh(&mut self) {
        let keep = self.sel.and_then(|i| self.entries.get(i)).map(|e| e.name.clone());
        match read_dir(&self.dir, self.hidden) {
            Ok(v) => self.entries = v,
            Err(e) => { self.entries.clear(); self.fail(format!("Can't read {}: {}", self.dir.display(), e)); }
        }
        self.sel = None;
        self.sort_entries();
        if let Some(n) = keep { self.select_name(&n); }
        self.top = self.top.min(self.entries.len().saturating_sub(1));
    }

    /// Show `dir` (remembering where we were unless going back).
    fn go(&mut self, dir: PathBuf, back: bool) {
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        if let Err(e) = std::fs::read_dir(&dir) { self.fail(format!("Can't open {}: {}", dir.display(), e)); return; }
        let from = std::mem::replace(&mut self.dir, dir);
        if !back && from != self.dir { self.history.push(from.clone()); }
        self.message.clear();
        self.sel = None;
        self.top = 0;
        self.refresh();
        // Coming up out of a folder: select it.
        if from.parent() == Some(self.dir.as_path()) {
            if let Some(n) = from.file_name() { self.select_name(&n.to_string_lossy()); }
        }
        if self.sel.is_none() && !self.entries.is_empty() { self.sel = Some(0); }
        self.path.set(&self.dir.to_string_lossy());
    }

    fn up(&mut self) {
        if let Some(p) = self.dir.parent() { let p = p.to_path_buf(); self.go(p, false); }
    }

    fn back(&mut self) {
        if let Some(p) = self.history.pop() { self.go(p, true); }
    }

    fn reveal(&mut self) {
        let Some(i) = self.sel else { return };
        let rows = self.rows();
        if i < self.top { self.top = i; }
        if i >= self.top + rows { self.top = i + 1 - rows; }
    }

    fn scroll(&mut self, n: isize) {
        let max = self.entries.len().saturating_sub(self.rows()) as isize;
        self.top = (self.top as isize + n).clamp(0, max.max(0)) as usize;
    }

    fn select(&mut self, i: isize) {
        if self.entries.is_empty() { return; }
        self.sel = Some(i.clamp(0, self.entries.len() as isize - 1) as usize);
        self.reveal();
    }

    fn selected_path(&self) -> Option<PathBuf> { self.sel.and_then(|i| self.entries.get(i)).map(|e| self.dir.join(&e.name)) }

    /// Open the selected entry.
    fn open(&mut self) {
        let Some(i) = self.sel else { return };
        let e = self.entries[i].clone();
        let path = self.dir.join(&e.name);
        if e.dir { self.go(path, false); return; }
        let argv = if e.exec { vec![path.to_string_lossy().into_owned()] } else { vec![sibling("edit"), path.to_string_lossy().into_owned()] };
        match spawn(&argv, &self.dir) {
            Ok(()) => self.info(format!("Opened {}", e.name)),
            Err(err) => self.fail(format!("Can't run {}: {}", argv[0], err)),
        }
    }

    fn start_prompt(&mut self, p: Prompt) {
        let name = self.sel.and_then(|i| self.entries.get(i)).map(|e| e.name.clone());
        let mut l = match p {
            Prompt::Rename => { let Some(n) = name else { return }; LineEdit::new(&n) }
            Prompt::NewFolder => LineEdit::new("New folder"),
            Prompt::Delete => { if name.is_none() { return; } LineEdit::default() }
        };
        if p != Prompt::Delete {
            // Select the name without its extension, as most file managers do.
            let stem = l.text.iter().rposition(|&c| c == '.').filter(|&i| i > 0 && p == Prompt::Rename).unwrap_or(l.text.len());
            l.anchor = Some(0);
            l.cursor = stem;
        }
        self.path_focus = false;
        self.prompt = Some((p, l));
    }

    fn submit(&mut self, p: Prompt, l: LineEdit) {
        let name = l.string();
        let bad = name.is_empty() || name.contains('/') || name == "." || name == "..";
        match p {
            Prompt::Rename => {
                let Some(from) = self.selected_path() else { return };
                if bad { self.fail(format!("Not a valid name: {:?}", name)); return; }
                let to = self.dir.join(&name);
                if to.exists() && to != from { self.fail(format!("{} already exists", name)); return; }
                match std::fs::rename(&from, &to) {
                    Ok(()) => { self.refresh(); self.select_name(&name); self.info(format!("Renamed to {}", name)); }
                    Err(e) => self.fail(format!("Can't rename: {}", e)),
                }
            }
            Prompt::NewFolder => {
                if bad { self.fail(format!("Not a valid name: {:?}", name)); return; }
                match std::fs::create_dir(self.dir.join(&name)) {
                    Ok(()) => { self.refresh(); self.select_name(&name); self.info(format!("Made {}", name)); }
                    Err(e) => self.fail(format!("Can't make {}: {}", name, e)),
                }
            }
            Prompt::Delete => {
                let Some(path) = self.selected_path() else { return };
                let i = self.sel.unwrap_or(0);
                match fsops::remove(&path) {
                    Ok(()) => {
                        self.refresh();
                        if !self.entries.is_empty() { self.select(i.min(self.entries.len() - 1) as isize); }
                        self.info(format!("Deleted {}", path.file_name().unwrap_or_default().to_string_lossy()));
                    }
                    Err(e) => { self.refresh(); self.fail(format!("Can't delete: {}", e)); }
                }
            }
        }
    }

    fn hold(&mut self, conn: &Connection, cut: bool) -> std::io::Result<()> {
        let Some(p) = self.selected_path() else { return Ok(()) };
        // The path goes on the text clipboard too, for pasting into a terminal or editor.
        conn.set_clipboard(&p.to_string_lossy())?;
        self.info(format!("{} {}: Ctrl+V in a folder to {} it", if cut { "Cut" } else { "Copied" }, p.file_name().unwrap_or_default().to_string_lossy(), if cut { "move" } else { "copy" }));
        self.held = Some(Held { paths: vec![p], cut });
        Ok(())
    }

    fn paste(&mut self) {
        let Some(h) = self.held.take() else { self.info("Nothing to paste: Ctrl+C or Ctrl+X a file first".into()); return };
        let mut last = None;
        for src in &h.paths {
            let Some(name) = src.file_name() else { continue };
            let dst = if h.cut { self.dir.join(name) } else { fsops::free_name(&self.dir, &name.to_string_lossy()) };
            let r = if h.cut {
                if dst == *src { continue; }
                if dst.exists() { Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} already exists here", name.to_string_lossy()))) }
                else { fsops::move_to(src, &dst) }
            } else if self.dir.starts_with(src) && src.is_dir() {
                Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "can't copy a folder into itself"))
            } else {
                fsops::copy(src, &dst)
            };
            match r {
                Ok(()) => last = dst.file_name().map(|n| n.to_string_lossy().into_owned()),
                Err(e) => { self.refresh(); self.fail(format!("Can't {} {}: {}", if h.cut { "move" } else { "copy" }, name.to_string_lossy(), e)); return; }
            }
        }
        // A copy can be pasted again; a move can't.
        if !h.cut { self.held = Some(h); }
        self.refresh();
        if let Some(n) = last { self.select_name(&n); self.info(format!("Pasted {}", n)); }
    }

    /// Returns true to close.
    fn key(&mut self, conn: &mut Connection, e: &Event) -> std::io::Result<bool> {
        let Event::Key { code, mods, ref text, .. } = *e else { return Ok(false) };
        let (shift, ctrl, alt) = (mods & MOD_SHIFT != 0, mods & MOD_CTRL != 0, mods & MOD_ALT != 0);
        // A prompt in the status bar.
        if let Some((p, mut l)) = self.prompt.take() {
            if p == Prompt::Delete {
                match code {
                    ENTER | KPENTER | Y | D => self.submit(p, l),
                    ESC | N => {}
                    _ => self.prompt = Some((p, l)),
                }
                return Ok(false);
            }
            match code {
                V if ctrl => { let s = conn.get_clipboard()?; l.insert(&s); }
                C if ctrl => { if let Some(s) = l.copy() { conn.set_clipboard(&s)?; } }
                X if ctrl => { if let Some(s) = l.cut() { conn.set_clipboard(&s)?; } }
                _ => match l.key(e) {
                    LineAction::Submit => { self.submit(p, l); return Ok(false); }
                    LineAction::Cancel => return Ok(false),
                    _ => {}
                },
            }
            self.prompt = Some((p, l));
            return Ok(false);
        }
        // The path bar.
        if self.path_focus {
            match code {
                V if ctrl => { let s = conn.get_clipboard()?; self.path.insert(&s); }
                C if ctrl => { if let Some(s) = self.path.copy() { conn.set_clipboard(&s)?; } }
                TAB => self.complete_path(),
                _ => match self.path.key(e) {
                    LineAction::Submit => {
                        self.path_focus = false;
                        let p = PathBuf::from(expand_home(&self.path.string()));
                        let p = if p.is_absolute() { p } else { self.dir.join(p) };
                        if p.is_dir() { self.go(p, false); }
                        else if p.exists() {
                            // A file: go to its folder and select it.
                            if let (Some(d), Some(n)) = (p.parent(), p.file_name()) { self.go(d.to_path_buf(), false); self.select_name(&n.to_string_lossy()); }
                        } else { self.fail(format!("No such folder: {}", p.display())); self.path.set(&self.dir.to_string_lossy()); }
                    }
                    LineAction::Cancel => { self.path_focus = false; self.path.set(&self.dir.to_string_lossy()); }
                    _ => {}
                },
            }
            return Ok(false);
        }
        let n = self.entries.len() as isize;
        let cur = self.sel.map_or(-1, |i| i as isize);
        let page = self.rows() as isize - 1;
        match code {
            UP if alt => self.up(),
            LEFT if alt => self.back(),
            UP => self.select(if cur < 0 { 0 } else { cur - 1 }),
            DOWN => self.select(cur + 1),
            PAGEUP => self.select(cur - page),
            PAGEDOWN => self.select(cur + page),
            HOME => self.select(0),
            END => self.select(n - 1),
            ENTER | KPENTER => self.open(),
            BACKSPACE => self.up(),
            F2 => self.start_prompt(Prompt::Rename),
            F5 => { self.refresh(); self.info("Refreshed".into()); }
            DELETE => self.start_prompt(Prompt::Delete),
            N if ctrl && shift => self.start_prompt(Prompt::NewFolder),
            L if ctrl => { self.path_focus = true; self.path.select_all(); }
            H if ctrl => { self.hidden = !self.hidden; self.refresh(); self.info(if self.hidden { "Showing hidden files" } else { "Hiding hidden files" }.into()); }
            C if ctrl => self.hold(conn, false)?,
            X if ctrl => self.hold(conn, true)?,
            V if ctrl => self.paste(),
            W | Q if ctrl => return Ok(true),
            ESC => { self.held = None; self.message.clear(); }
            _ if ctrl || alt => {}
            _ => {
                // Type-ahead: jump to the next name starting with what was typed.
                let t: String = text.chars().filter(|c| !c.is_control()).collect();
                if t.is_empty() { return Ok(false); }
                if self.typed.1.elapsed() > Duration::from_millis(900) { self.typed.0.clear(); }
                self.typed.0.push_str(&t.to_lowercase());
                self.typed.1 = Instant::now();
                let len = self.entries.len();
                let find = |q: &str| {
                    // A repeated single letter cycles through the names starting with it.
                    let one = q.chars().all(|c| Some(c) == q.chars().next());
                    let start = if one { (cur + 1) as usize } else { cur.max(0) as usize };
                    let probe: String = if one { q.chars().take(1).collect() } else { q.to_string() };
                    (0..len).map(|k| (start + k) % len.max(1)).find(|&k| self.entries[k].name.to_lowercase().starts_with(&probe))
                };
                let mut hit = find(&self.typed.0);
                if hit.is_none() {
                    // No name starts with all of it: start again from what was just typed.
                    self.typed.0 = t.to_lowercase();
                    hit = find(&self.typed.0);
                }
                if let Some(k) = hit { self.select(k as isize); }
            }
        }
        Ok(false)
    }

    /// Tab in the path bar: complete the last component to the folders that match.
    fn complete_path(&mut self) {
        let s = expand_home(&self.path.string());
        let (dir, part) = match s.rfind('/') { Some(i) => (&s[..=i], &s[i + 1..]), None => ("", s.as_str()) };
        let base = if dir.is_empty() { self.dir.clone() } else { PathBuf::from(dir) };
        let Ok(rd) = std::fs::read_dir(&base) else { return };
        let mut m: Vec<String> = rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(part) && (self.hidden || !n.starts_with('.') || part.starts_with('.'))).collect();
        m.sort();
        let Some(first) = m.first() else { return };
        // The longest prefix they share.
        let mut common: String = first.clone();
        for n in &m[1..] { while !n.starts_with(&common) { common.pop(); } }
        let done = if m.len() == 1 { format!("{}{}/", dir, common) } else { format!("{}{}", dir, common) };
        self.path.set(&done);
        if m.len() > 1 { self.info(m.join("  ")); }
    }

    fn draw(&mut self, clicked: &mut Option<Click>) {
        let f = gfx::font();
        let (w, h) = (self.win.width(), self.win.height());
        let lr = self.list_rect();
        let rh = row_h();
        let (nx, size_r, date_x) = self.columns();
        let p = self.ptr;
        let focused = self.focused;
        let mut c = self.win.canvas();
        // Toolbar: back, up, home, path, new folder.
        c.fill(Rect::new(0, 0, w, TOOLBAR_H), theme::BG);
        let mut x = 6;
        for (i, (l, bw)) in [("<", 28), ("Up", 40), ("Home", 52)].iter().enumerate() {
            if ui::button(&mut c, &p, Rect::new(x, 5, *bw, TOOLBAR_H - 10), l) { *clicked = Some(Click::Tool(i)); }
            x += bw + 4;
        }
        let nf = Rect::new(w - 106, 5, 100, TOOLBAR_H - 10);
        let pr = Rect::new(x + 4, 5, nf.x - x - 12, TOOLBAR_H - 10);
        self.path.draw(&mut c, pr, self.path_focus && focused);
        if ui::button(&mut c, &p, nf, "New folder") { *clicked = Some(Click::Tool(3)); }
        // Column headings.
        let hr = Rect::new(0, TOOLBAR_H, w, HEADER_H);
        c.fill(hr, theme::BUTTON);
        c.fill(Rect::new(0, hr.y, w, 1), theme::BORDER);
        c.fill(Rect::new(0, hr.bottom() - 1, w, 1), theme::BORDER);
        let ty = hr.y + (HEADER_H - f.height) / 2;
        let arrow = if self.reverse { " v" } else { " ^" };
        let mark = |s: Sort| if self.sort == s { arrow } else { "" };
        c.text(nx + 22, ty, &format!("Name{}", mark(Sort::Name)), theme::FG);
        let st = format!("Size{}", mark(Sort::Size));
        c.text(size_r - f.text_width(&st), ty, &st, theme::FG);
        c.text(date_x, ty, &format!("Modified{}", mark(Sort::Modified)), theme::FG);
        if let Some((a, b)) = p.clicked {
            if hr.contains(a.0, a.1) && hr.contains(b.0, b.1) {
                *clicked = Some(Click::Sort(if b.0 >= date_x { Sort::Modified } else if b.0 >= size_r - 10 * f.width { Sort::Size } else { Sort::Name }));
            }
        }
        // The list.
        c.fill(lr, theme::FIELD);
        let clip = c.set_clip(lr);
        for (row, i) in (self.top..self.entries.len()).enumerate() {
            let y = lr.y + row as i32 * rh;
            if y >= lr.bottom() { break; }
            let e = &self.entries[i];
            let r = Rect::new(0, y, w, rh);
            let held = self.held.as_ref().is_some_and(|h| h.cut && h.paths.iter().any(|p| p.parent() == Some(&self.dir) && p.file_name().is_some_and(|n| n.to_string_lossy() == e.name)));
            if Some(i) == self.sel { c.fill(r, if focused && !self.path_focus { theme::SELECTION } else { theme::BUTTON }); }
            else if i % 2 == 1 { c.fill(r, ROW_ALT); }
            icon(&mut c, nx, y + (rh - 16) / 2, 16, e);
            let fg = if held { DIM } else { theme::FG };
            let name = if e.link { format!("{} ->", e.name) } else { e.name.clone() };
            let room = ((size_r - 11 * f.width - nx - 22) / f.width).max(4) as usize;
            let shown: String = if name.chars().count() > room { name.chars().take(room - 1).chain(['~']).collect() } else { name };
            c.text(nx + 22, y + ROW_PAD / 2, &shown, fg);
            if !e.dir {
                let s = human(e.size);
                c.text(size_r - f.text_width(&s), y + ROW_PAD / 2, &s, DIM);
            }
            if let Some(m) = e.modified { c.text(date_x, y + ROW_PAD / 2, &date(m), DIM); }
        }
        if self.entries.is_empty() { c.text_centered(lr, if self.error { "" } else { "This folder is empty" }, DIM); }
        c.set_clip(clip);
        // Status bar, or a prompt.
        let sr = Rect::new(0, h - STATUS_H, w, STATUS_H);
        c.fill(sr, theme::BG);
        c.fill(Rect::new(0, sr.y, w, 1), theme::BORDER);
        let ty = sr.y + (STATUS_H - f.height) / 2;
        match &mut self.prompt {
            Some((Prompt::Delete, _)) => {
                let name = self.sel.and_then(|i| self.entries.get(i)).map_or(String::new(), |e| e.name.clone());
                let what = if self.sel.is_some_and(|i| self.entries[i].dir) { format!("Delete {} and everything in it?", name) } else { format!("Delete {}?", name) };
                let n = c.text(8, ty, &what, ERROR);
                if ui::button(&mut c, &p, Rect::new(n + 16, sr.y + 3, 70, STATUS_H - 6), "Delete") { *clicked = Some(Click::Confirm(true)); }
                if ui::button(&mut c, &p, Rect::new(n + 90, sr.y + 3, 70, STATUS_H - 6), "Cancel") { *clicked = Some(Click::Confirm(false)); }
            }
            Some((kind, l)) => {
                let label = if *kind == Prompt::Rename { "Rename to:" } else { "New folder:" };
                let n = c.text(8, ty, label, theme::FG);
                l.draw(&mut c, Rect::new(n + 16, sr.y + 3, w - n - 24, STATUS_H - 6), focused);
            }
            None => {
                let left = if !self.message.is_empty() { self.message.clone() } else {
                    let (d, fl) = self.entries.iter().fold((0, 0), |(d, f), e| if e.dir { (d + 1, f) } else { (d, f + 1) });
                    format!("{} folder{}, {} file{}", d, if d == 1 { "" } else { "s" }, fl, if fl == 1 { "" } else { "s" })
                };
                c.text(8, ty, &left, if self.error { ERROR } else { theme::FG });
                if let Some(e) = self.sel.and_then(|i| self.entries.get(i)) {
                    let s = if e.dir { e.name.clone() } else { format!("{}  {}", e.name, human(e.size)) };
                    let sw = f.text_width(&s);
                    if 8 + f.text_width(&left) + 24 < w - sw - 8 { c.text(w - sw - 8, ty, &s, DIM); }
                }
            }
        }
        self.ptr.end_frame();
    }

    /// A press in the list: select, and open on a double click.
    fn press(&mut self, y: i32) {
        let lr = self.list_rect();
        let i = self.top + ((y - lr.y) / row_h()) as usize;
        let hit = (i < self.entries.len()).then_some(i);
        let double = hit.is_some() && self.last_click.1 == hit && self.last_click.0.elapsed() < Duration::from_millis(400);
        self.sel = hit;
        self.path_focus = false;
        if double { self.last_click.1 = None; self.open(); } else { self.last_click = (Instant::now(), hit); }
    }

    fn update_title(&mut self, conn: &Connection) -> std::io::Result<()> {
        let name = self.dir.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned());
        let t = format!("{} - Files", name);
        if t != self.title { self.win.set_title(conn, &t)?; self.title = t; }
        Ok(())
    }
}

/// What a click in the last frame hit.
enum Click { Tool(usize), Sort(Sort), Confirm(bool) }

fn home() -> PathBuf { std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| PathBuf::from("/")) }

fn expand_home(s: &str) -> String {
    if s == "~" { return home().to_string_lossy().into_owned(); }
    match s.strip_prefix("~/") { Some(r) => home().join(r).to_string_lossy().into_owned(), None => s.to_string() }
}

/// A program beside this one (or just its name, for $PATH).
fn sibling(name: &str) -> String {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(name))).filter(|p| p.exists())
        .map_or(name.to_string(), |p| p.to_string_lossy().into_owned())
}

/// Start a program in `dir`; a thread reaps it.
fn spawn(argv: &[String], dir: &Path) -> std::io::Result<()> {
    let mut child = std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(dir).spawn()?;
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(())
}

fn main() -> std::io::Result<()> {
    let arg = std::env::args().nth(1);
    if matches!(arg.as_deref(), Some("-h" | "--help")) { eprintln!("usage: files [DIR]"); return Ok(()); }
    let start = arg.map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().ok().filter(|d| d != Path::new("/")).unwrap_or_else(home));
    let mut conn = Connection::connect("files")?;
    let f = gfx::font();
    let (w, h) = ((76 * f.width) as u32, (24 * row_h() + TOOLBAR_H + HEADER_H + STATUS_H) as u32);
    let w = w.min(conn.screen_width.saturating_sub(40).max(320));
    let h = h.min(conn.screen_height.saturating_sub(80).max(200));
    let win = conn.create_window("Files", w, h)?;
    let mut fm = Files {
        win, ptr: Pointer::default(), dir: PathBuf::from("/"), entries: Vec::new(), sel: None, top: 0, sort: Sort::Name,
        reverse: false, hidden: false, path: LineEdit::default(), path_focus: false, prompt: None, message: String::new(),
        error: false, held: None, history: Vec::new(), typed: (String::new(), Instant::now()), last_click: (Instant::now(), None),
        focused: false, dirty: true, title: String::new(),
    };
    fm.go(start, true);
    let path_rect = |fm: &Files| Rect::new(6 + 28 + 40 + 52 + 12 + 4, 5, fm.win.width() - 106 - (6 + 28 + 40 + 52 + 12) - 12, TOOLBAR_H - 10);
    loop {
        if fm.dirty && !fm.win.waiting() {
            let mut click = None;
            fm.draw(&mut click);
            fm.dirty = false;
            if let Some(k) = click {
                match k {
                    Click::Tool(0) => fm.back(),
                    Click::Tool(1) => fm.up(),
                    Click::Tool(2) => fm.go(home(), false),
                    Click::Tool(_) => fm.start_prompt(Prompt::NewFolder),
                    Click::Sort(s) => { if fm.sort == s { fm.reverse = !fm.reverse; } else { fm.sort = s; fm.reverse = s != Sort::Name; } fm.sort_entries(); }
                    Click::Confirm(yes) => { if let Some((p, l)) = fm.prompt.take() { if yes { fm.submit(p, l); } } }
                }
                fm.draw(&mut None);
            }
            fm.update_title(&conn)?;
            let b = fm.win.bounds();
            fm.win.commit(&conn, b)?;
        }
        let e = match conn.next_event() {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => return Ok(()),
            Err(e) => return Err(e),
        };
        if !fm.win.handle(&e) { continue; }
        if fm.win.configure(&conn, &e)? { fm.reveal(); fm.dirty = true; continue; }
        fm.dirty |= fm.ptr.handle(&e);
        let close = match e {
            Event::CloseRequest { .. } => true,
            Event::Focus { focused, .. } => { fm.focused = focused; fm.dirty = true; false }
            Event::Key { value: 0, .. } => false,
            Event::Key { code, .. } => {
                fm.dirty = true;
                if fm.prompt.is_none() && !fm.path_focus && !matches!(code, ESC) { fm.message.clear(); }
                fm.key(&mut conn, &e)?
            }
            Event::PointerButton { button: proto::BTN_LEFT, pressed: true, .. } => {
                let (x, y) = (fm.ptr.x, fm.ptr.y);
                let pr = path_rect(&fm);
                if fm.list_rect().contains(x, y) {
                    if !matches!(fm.prompt, Some((Prompt::Delete, _))) { fm.prompt = None; }
                    fm.message.clear();
                    fm.press(y);
                } else if pr.contains(x, y) {
                    if !fm.path_focus { fm.path_focus = true; fm.prompt = None; }
                    fm.path.click(pr, x);
                }
                false
            }
            Event::Scroll { delta, .. } => { fm.scroll(-(delta as isize) * 3); fm.dirty = true; false }
            _ => false,
        };
        if close { break; }
    }
    let _ = fm.win.destroy(&conn);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(50 << 20), "50 MB");
        assert_eq!(date(SystemTime::UNIX_EPOCH), "1970-01-01 00:00");
        assert_eq!(date(SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_555_500)), "2025-12-12 16:05");
        assert_eq!(date(SystemTime::UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29 00:00");
    }
}
