//! The Kellos installer window: pick a disk, make room (free space, or shrink another
//! OS's ext4 partition), confirm, watch it install, reboot. The work is done by
//! Kellos's `kellos-install` (user/scripts/kellos-install in the Kellos tree): this
//! runs `kellos-install list` to see the disks and `kellos-install install ... --yes`,
//! whose "## PERCENT TEXT" lines drive the progress bar.
//!
//! `installer [--command PATH]` (default: kellos-install on PATH).
use client::ui::{self, theme, Pointer};
use client::{rgb, Canvas, Color, Connection, Event, Rect, Window};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};

const W: u32 = 860;
const H: u32 = 600;
const KEY_ENTER: u32 = 28;
const MIN_KELLOS_MIB: u64 = 9 * 1024; // 1 GiB EFI + 8 GiB data, kellos-install's minimum
const RED: Color = rgb(0xBF, 0x61, 0x6A);
const GREEN: Color = rgb(0x6A, 0x9F, 0x5A);
const WHITE: Color = rgb(255, 255, 255);
const GREY: Color = rgb(0x6B, 0x72, 0x80);

#[derive(Clone, Debug, Default)]
struct Part { idx: u32, start: u64, mib: u64, ty: String, fs: String, label: String, used: Option<u64>, min: Option<u64> }

#[derive(Clone, Debug, Default)]
struct Disk { name: String, mib: u64, model: String, parts: Vec<Part>, free: Vec<(u64, u64)> }

impl Disk {
    fn largest_free(&self) -> u64 { self.free.iter().map(|f| f.1).max().unwrap_or(0) }
    fn shrinkable(&self) -> Vec<&Part> {
        self.parts.iter().filter(|p| p.min.is_some() && p.mib > p.min.unwrap() + 1024 + MIN_KELLOS_MIB).collect()
    }
    fn is_logical(&self, p: &Part) -> bool { p.idx > 4 && self.parts.iter().any(|q| q.ty == "5" || q.ty == "f" || q.ty == "85") }
}

fn parse_list(text: &str) -> Vec<Disk> {
    let mut disks: Vec<Disk> = Vec::new();
    let num = |s: &str| s.parse::<u64>().ok();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.first().copied() {
            Some("disk") if f.len() >= 4 => disks.push(Disk { name: f[1].into(), mib: num(f[2]).unwrap_or(0), model: f[3].into(), ..Default::default() }),
            Some("part") if f.len() >= 10 => {
                if let Some(d) = disks.iter_mut().find(|d| d.name == f[1]) {
                    d.parts.push(Part {
                        idx: f[2].parse().unwrap_or(0), start: num(f[3]).unwrap_or(0), mib: num(f[4]).unwrap_or(0),
                        ty: f[5].into(), fs: f[6].into(), label: f[7].into(), used: num(f[8]), min: num(f[9]),
                    });
                }
            }
            Some("free") if f.len() >= 4 => {
                if let Some(d) = disks.iter_mut().find(|d| d.name == f[1]) { d.free.push((num(f[2]).unwrap_or(0), num(f[3]).unwrap_or(0))); }
            }
            _ => {}
        }
    }
    disks
}

fn gib(mib: u64) -> String {
    if mib >= 1024 { format!("{:.1} GiB", mib as f64 / 1024.0) } else { format!("{} MiB", mib) }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Screen { Welcome, Disk, Space, Confirm, Progress, Done }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Room { Free, Shrink(usize) }

struct App {
    win: Window,
    ptr: Pointer,
    cmd: String,
    screen: Screen,
    disks: Vec<Disk>,
    list_error: String,
    disk: usize,
    room: Room,
    /// MiB given to Kellos when shrinking.
    kellos_mib: u64,
    agreed: bool,
    plan: String,
    log: Vec<String>,
    percent: u32,
    status: String,
    rx: Option<Receiver<Option<String>>>,
    ok: Option<bool>,
}

impl App {
    fn refresh(&mut self) {
        match Command::new(&self.cmd).arg("list").output() {
            Ok(o) => {
                self.disks = parse_list(&String::from_utf8_lossy(&o.stdout));
                self.list_error = if o.status.success() { String::new() } else { String::from_utf8_lossy(&o.stderr).trim().to_string() };
            }
            Err(e) => { self.disks.clear(); self.list_error = format!("can't run {}: {}", self.cmd, e); }
        }
        self.disk = self.disk.min(self.disks.len().saturating_sub(1));
    }

    fn cur(&self) -> Option<&Disk> { self.disks.get(self.disk) }

    /// The arguments for kellos-install plan/install.
    fn args(&self) -> Vec<String> {
        let d = self.cur().unwrap();
        let mut a = vec![d.name.clone()];
        if let Room::Shrink(i) = self.room {
            let p = d.shrinkable()[i];
            a.push("--shrink".into());
            a.push(format!("{}:{}", p.idx, p.mib - self.kellos_mib));
        }
        a
    }

    fn shrink_bounds(&self, i: usize) -> (u64, u64) { shrink_bounds(self.cur().unwrap(), i) }

    fn start_install(&mut self) {
        let mut c = Command::new(&self.cmd);
        c.arg("install").args(self.args()).arg("--yes").stdout(Stdio::piped()).stderr(Stdio::piped());
        let (tx, rx) = channel();
        match c.spawn() {
            Ok(mut child) => {
                let out = child.stdout.take().unwrap();
                let err = child.stderr.take().unwrap();
                let tx2 = tx.clone();
                std::thread::spawn(move || for l in BufReader::new(err).lines().map_while(Result::ok) { let _ = tx2.send(Some(l)); });
                std::thread::spawn(move || {
                    for l in BufReader::new(out).lines().map_while(Result::ok) { let _ = tx.send(Some(l)); }
                    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
                    let _ = tx.send(Some(if ok { "#OK".into() } else { "#FAILED".into() }));
                    let _ = tx.send(None);
                });
                self.rx = Some(rx);
                self.status = "Starting".into();
            }
            Err(e) => { self.log.push(format!("can't run {}: {}", self.cmd, e)); self.ok = Some(false); self.screen = Screen::Done; }
        }
    }

    /// Lines from the running install; true if anything changed.
    fn poll(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        let mut changed = false;
        while let Ok(m) = rx.try_recv() {
            changed = true;
            match m {
                None => { self.rx = None; break; }
                Some(l) if l == "#OK" => { self.ok = Some(true); self.screen = Screen::Done; }
                Some(l) if l == "#FAILED" => { self.ok = Some(false); self.screen = Screen::Done; }
                Some(l) => {
                    if let Some(rest) = l.strip_prefix("## ") {
                        let (pct, text) = rest.split_once(' ').unwrap_or((rest, ""));
                        self.percent = pct.parse().unwrap_or(self.percent);
                        self.status = text.to_string();
                    }
                    self.log.push(l);
                    if self.log.len() > 400 { self.log.drain(..100); }
                }
            }
        }
        changed
    }

    fn draw(&mut self) -> bool {
        let (w, h) = (self.win.width(), self.win.height());
        let p = self.ptr;
        let mut next: Option<Screen> = None;
        let mut action: Option<&'static str> = None;
        let cur = self.cur().cloned();
        {
            let mut c = self.win.canvas();
            c.fill(Rect::new(0, 0, w, h), theme::BG);
            c.fill(Rect::new(0, 0, w, 48), theme::ACCENT);
            c.text(20, 16, "Install Kellos", WHITE);
            let steps = ["Welcome", "Disk", "Space", "Confirm", "Install"];
            let at = match self.screen { Screen::Welcome => 0, Screen::Disk => 1, Screen::Space => 2, Screen::Confirm => 3, _ => 4 };
            let mut x = w - 20;
            for (i, s) in steps.iter().enumerate().rev() {
                x -= gfx::font().text_width(s) + 18;
                c.text(x, 16, s, if i == at { WHITE } else { rgb(0xC9, 0xD2, 0xE0) });
            }
            let body = Rect::new(24, 68, w - 48, h - 68 - 64);
            let back_r = Rect::new(24, h - 48, 100, 30);
            let next_r = Rect::new(w - 24 - 140, h - 48, 140, 30);
            match self.screen {
                Screen::Welcome => {
                    let lines = [
                        "This installs Kellos onto a disk of this computer, next to what is on it.",
                        "",
                        "Kellos gets two partitions: an EFI partition (bootloader, kernel) and a data",
                        "partition (your files, and the Rust toolchain, Firefox, git and Claude Code).",
                        "If the disk has no free space, the installer can shrink another system's",
                        "ext4 partition (e.g. Debian's) to make room. Nothing else on the disk changes,",
                        "and the other system keeps booting as before.",
                        "",
                        "Afterwards, choose Kellos in the firmware's boot menu (often F8, F11 or F12).",
                        "",
                        "Shrinking a partition is safe when the filesystem is healthy, but back up",
                        "anything you can't lose first.",
                    ];
                    for (i, l) in lines.iter().enumerate() { ui::label(&mut c, body.x, body.y + i as i32 * 22, l); }
                    if ui::button(&mut c, &p, next_r, "Next") { next = Some(Screen::Disk); }
                }
                Screen::Disk => {
                    ui::label(&mut c, body.x, body.y, "Install Kellos on which disk?");
                    if !self.list_error.is_empty() { c.text(body.x, body.y + 24, &self.list_error, RED); }
                    if self.disks.is_empty() {
                        ui::label(&mut c, body.x, body.y + 48, "No disk found. (The installer stick itself isn't offered.)");
                    }
                    let mut y = body.y + 32;
                    for (i, d) in self.disks.iter().enumerate() {
                        let r = Rect::new(body.x, y, body.w, 92);
                        let sel = i == self.disk;
                        c.fill(r, if sel { theme::SELECTION } else { theme::FIELD });
                        c.outline(r, if sel { theme::ACCENT } else { theme::BORDER });
                        c.text(r.x + 12, r.y + 10, &format!("{}   {}   {}", d.name, gib(d.mib), d.model), theme::FG);
                        draw_bar(&mut c, Rect::new(r.x + 12, r.y + 36, r.w - 24, 28), d, None);
                        let room = if d.largest_free() >= MIN_KELLOS_MIB { format!("{} free", gib(d.largest_free())) }
                            else if !d.shrinkable().is_empty() { "room by shrinking a partition".into() }
                            else { "not enough room".into() };
                        c.text(r.x + 12, r.y + 70, &room, GREY);
                        if matches!(p.clicked, Some((a, b)) if r.contains(a.0, a.1) && r.contains(b.0, b.1)) { action = Some("pick"); self.disk = i; }
                        y += 104;
                    }
                    if ui::button(&mut c, &p, back_r, "Back") { next = Some(Screen::Welcome); }
                    if ui::button(&mut c, &p, Rect::new(back_r.right() + 12, back_r.y, 100, 30), "Refresh") { action = Some("refresh"); }
                    let usable = cur.as_ref().is_some_and(|d| d.largest_free() >= MIN_KELLOS_MIB || !d.shrinkable().is_empty());
                    if usable && ui::button(&mut c, &p, next_r, "Next") { next = Some(Screen::Space); }
                }
                Screen::Space => {
                    let d = cur.clone().unwrap();
                    ui::label(&mut c, body.x, body.y, &format!("Where on {} ({})?", d.name, gib(d.mib)));
                    let mut y = body.y + 34;
                    let free = d.largest_free();
                    if free >= MIN_KELLOS_MIB {
                        if radio(&mut c, &p, body.x, y, &format!("Use the free space: {}", gib(free)), self.room == Room::Free) { self.room = Room::Free; action = Some("x"); }
                        y += 30;
                    }
                    let sh = d.shrinkable();
                    for (i, part) in sh.iter().enumerate() {
                        let name = if part.label == "-" { part.fs.clone() } else { format!("{} \"{}\"", part.fs, part.label) };
                        let text = format!("Shrink partition {} ({}, {}, {} used)", part.idx, name, gib(part.mib), gib(part.used.unwrap_or(0)));
                        if radio(&mut c, &p, body.x, y, &text, self.room == Room::Shrink(i)) {
                            self.room = Room::Shrink(i);
                            let (lo, hi) = shrink_bounds(&d, i);
                            self.kellos_mib = (100 * 1024).clamp(lo, hi);
                            action = Some("x");
                        }
                        y += 30;
                    }
                    let mut preview: Option<(u32, u64)> = None;
                    if let Room::Shrink(i) = self.room {
                        if i < sh.len() {
                            let (lo, hi) = shrink_bounds(&d, i);
                            y += 10;
                            ui::label(&mut c, body.x, y + 6, &format!("Kellos gets: {}", gib(self.kellos_mib)));
                            let mut bx = body.x + 220;
                            for (lab, delta) in [("-10G", -10240i64), ("-1G", -1024), ("+1G", 1024), ("+10G", 10240)] {
                                if ui::button(&mut c, &p, Rect::new(bx, y, 60, 28), lab) {
                                    self.kellos_mib = (self.kellos_mib as i64 + delta).clamp(lo as i64, hi as i64) as u64;
                                    action = Some("x");
                                }
                                bx += 68;
                            }
                            if ui::button(&mut c, &p, Rect::new(bx, y, 60, 28), "Max") { self.kellos_mib = hi; action = Some("x"); }
                            y += 36;
                            let part = sh[i];
                            c.text(body.x, y, &format!("Partition {} keeps {} ({} of its files, the rest free).  Kellos: {} to {}.",
                                part.idx, gib(part.mib - self.kellos_mib), gib(part.used.unwrap_or(0)), gib(lo), gib(hi)), GREY);
                            y += 28;
                            preview = Some((part.idx, part.mib - self.kellos_mib));
                        }
                    }
                    y += 12;
                    ui::label(&mut c, body.x, y, "Now:");
                    draw_bar(&mut c, Rect::new(body.x + 80, y - 6, body.w - 80, 28), &d, None);
                    y += 40;
                    ui::label(&mut c, body.x, y, "After:");
                    draw_bar(&mut c, Rect::new(body.x + 80, y - 6, body.w - 80, 28), &d, Some(After { shrink: preview, kellos: true }));
                    if ui::button(&mut c, &p, back_r, "Back") { next = Some(Screen::Disk); }
                    if ui::button(&mut c, &p, next_r, "Next") { action = Some("plan"); }
                }
                Screen::Confirm => {
                    ui::label(&mut c, body.x, body.y, "Ready to install. This is what will happen:");
                    for (i, l) in self.plan.lines().enumerate() { c.text(body.x + 16, body.y + 30 + i as i32 * 20, l, theme::FG); }
                    let y = body.y + 40 + self.plan.lines().count() as i32 * 20 + 16;
                    c.text(body.x, y, "Nothing else on the disk changes. This can't be undone from here.", RED);
                    let cb = Rect::new(body.x, y + 34, 18, 18);
                    c.fill(cb, theme::FIELD);
                    c.outline(cb, theme::BORDER);
                    if self.agreed { c.fill(cb.inset(4), theme::ACCENT); }
                    ui::label(&mut c, cb.right() + 10, cb.y + 1, "I have backed up what I can't lose, install now");
                    let cr = Rect::new(cb.x, cb.y - 4, 460, 26);
                    if matches!(p.clicked, Some((a, b)) if cr.contains(a.0, a.1) && cr.contains(b.0, b.1)) { self.agreed = !self.agreed; action = Some("x"); }
                    if ui::button(&mut c, &p, back_r, "Back") { next = Some(Screen::Space); }
                    if self.agreed {
                        c.fill(next_r, RED);
                        c.text_centered(next_r, "Install", WHITE);
                        if matches!(p.clicked, Some((a, b)) if next_r.contains(a.0, a.1) && next_r.contains(b.0, b.1)) { action = Some("install"); }
                    }
                }
                Screen::Progress | Screen::Done => {
                    let title = match self.ok { Some(true) => "Kellos is installed.".to_string(), Some(false) => "The installation stopped.".to_string(), None => self.status.clone() };
                    c.text(body.x, body.y, &title, match self.ok { Some(true) => GREEN, Some(false) => RED, None => theme::FG });
                    let bar = Rect::new(body.x, body.y + 28, body.w, 22);
                    c.fill(bar, theme::FIELD);
                    c.outline(bar, theme::BORDER);
                    let pct = if self.ok == Some(true) { 100 } else { self.percent.min(100) };
                    c.fill(Rect::new(bar.x + 1, bar.y + 1, (bar.w - 2) * pct as i32 / 100, bar.h - 2), if self.ok == Some(false) { RED } else { theme::ACCENT });
                    c.text_centered(bar, &format!("{}%", pct), theme::FG);
                    let log = Rect::new(body.x, bar.bottom() + 14, body.w, body.bottom() - bar.bottom() - 14);
                    c.fill(log, rgb(0x2E, 0x34, 0x40));
                    let rows = ((log.h - 12) / 18).max(0) as usize;
                    let start = self.log.len().saturating_sub(rows);
                    for (i, l) in self.log[start..].iter().enumerate() {
                        let col = if l.starts_with("## ") { rgb(0x88, 0xC0, 0xD0) } else if l.contains("kellos-install:") { rgb(0xE0, 0x8F, 0x96) } else { rgb(0xD8, 0xDE, 0xE9) };
                        let max = ((log.w - 20) / 8) as usize;
                        let s: String = l.chars().take(max).collect();
                        c.text(log.x + 10, log.y + 6 + i as i32 * 18, &s, col);
                    }
                    if self.screen == Screen::Done {
                        if self.ok == Some(true) {
                            c.text(body.x, h - 44, "Restart and pick the disk's UEFI entry in the boot menu.", theme::FG);
                            if ui::button(&mut c, &p, next_r, "Restart") { action = Some("reboot"); }
                        } else {
                            if ui::button(&mut c, &p, back_r, "Back") { action = Some("again"); }
                        }
                    }
                }
            }
        }
        self.ptr.end_frame();
        let mut redraw = action.is_some();
        if let Some(s) = next {
            if s == Screen::Space {
                let d = self.cur().unwrap();
                self.room = if d.largest_free() >= MIN_KELLOS_MIB { Room::Free } else { Room::Shrink(0) };
                if let Room::Shrink(i) = self.room { let (lo, hi) = self.shrink_bounds(i); self.kellos_mib = (100 * 1024).clamp(lo, hi); }
            }
            self.screen = s;
            redraw = true;
        }
        match action {
            Some("refresh") => self.refresh(),
            Some("plan") => {
                let o = Command::new(&self.cmd).arg("plan").args(self.args()).output();
                match o {
                    Ok(o) if o.status.success() => { self.plan = String::from_utf8_lossy(&o.stdout).into(); self.agreed = false; self.screen = Screen::Confirm; }
                    Ok(o) => { self.plan = String::from_utf8_lossy(&o.stderr).into(); self.log = vec![self.plan.clone()]; }
                    Err(e) => self.plan = e.to_string(),
                }
            }
            Some("install") => { self.screen = Screen::Progress; self.log.clear(); self.percent = 0; self.ok = None; self.start_install(); }
            Some("reboot") => { let _ = Command::new("reboot").status(); }
            Some("again") => { self.refresh(); self.screen = Screen::Disk; self.ok = None; }
            _ => {}
        }
        redraw
    }
}

/// The layout after the install, for the preview bar: the partition shrunk and its new
/// size (else the free space is used).
struct After { shrink: Option<(u32, u64)>, kellos: bool }

/// Bounds of the Kellos size when shrinking `d`'s shrinkable partition `i`: (min, max) MiB.
fn shrink_bounds(d: &Disk, i: usize) -> (u64, u64) {
    let p = d.shrinkable()[i];
    (MIN_KELLOS_MIB, p.mib - p.min.unwrap() - 1024)
}

fn radio(c: &mut Canvas, p: &Pointer, x: i32, y: i32, text: &str, on: bool) -> bool {
    let r = Rect::new(x, y, 16, 16);
    c.fill(r, theme::FIELD);
    c.outline(r, theme::BORDER);
    if on { c.fill(r.inset(4), theme::ACCENT); }
    c.text(x + 26, y, text, theme::FG);
    let hit = Rect::new(x, y - 4, 26 + gfx::font().text_width(text), 24);
    matches!(p.clicked, Some((a, b)) if hit.contains(a.0, a.1) && hit.contains(b.0, b.1))
}

fn part_color(p: &Part) -> Color {
    match (p.fs.as_str(), p.ty.as_str()) {
        (_, "5" | "f" | "85") => rgb(0xE5, 0xE9, 0xF0),
        ("swap", _) | (_, "82") => rgb(0xB4, 0x8E, 0xAD),
        ("vfat", _) => rgb(0xEB, 0xCB, 0x8B),
        ("ext4" | "ext3" | "ext2", _) => rgb(0x88, 0xC0, 0xD0),
        _ => rgb(0xA3, 0xBE, 0x8C),
    }
}

/// The disk as a bar: partitions to scale, free space white; with `after`, the shrunk
/// partition and Kellos's new ones in the space.
fn draw_bar(c: &mut Canvas, r: Rect, d: &Disk, after: Option<After>) {
    c.fill(r, theme::FIELD);
    let total = (d.mib.max(1) * 2048) as f64;
    let xs = |sector: u64| r.x + ((sector as f64 / total) * r.w as f64) as i32;
    let mut parts: Vec<Part> = d.parts.clone();
    // Extended partitions first, so their logicals draw over them.
    parts.sort_by_key(|p| !matches!(p.ty.as_str(), "5" | "f" | "85"));
    let mut kellos_at: Option<u64> = None;
    for p in &parts {
        let mut mib = p.mib;
        if let Some(After { shrink: Some((idx, new)), .. }) = after {
            if idx == p.idx { mib = new; kellos_at = Some(p.start + new * 2048); }
        }
        let seg = Rect::new(xs(p.start), r.y, (xs(p.start + mib * 2048) - xs(p.start)).max(2), r.h);
        c.fill(seg, part_color(p));
        c.outline(seg, theme::BORDER);
        let name = if p.label != "-" { p.label.clone() } else if p.fs != "-" { p.fs.clone() } else { format!("#{}", p.idx) };
        if !d.is_logical(p) || seg.w > 40 {
            let t = format!("{} {}", name, gib(mib));
            if gfx::font().text_width(&t) + 8 < seg.w { c.text(seg.x + 4, seg.y + (seg.h - 16) / 2, &t, theme::FG); }
        }
    }
    if let Some(a) = after {
        if a.kellos {
            let (start, mib) = match kellos_at {
                Some(s) => {
                    // From the shrunk partition's new end to the next partition.
                    let next = d.parts.iter().filter(|p| p.idx <= 4 && p.start >= s).map(|p| p.start).min().unwrap_or(d.mib * 2048);
                    (s, (next - s) / 2048)
                }
                None => d.free.iter().max_by_key(|f| f.1).map(|f| (f.0, f.1)).unwrap_or((0, 0)),
            };
            let seg = Rect::new(xs(start), r.y, (xs(start + mib * 2048) - xs(start)).max(2), r.h);
            c.fill(seg, rgb(0x5E, 0x81, 0xAC));
            let t = format!("Kellos {}", gib(mib));
            if gfx::font().text_width(&t) + 8 < seg.w { c.text(seg.x + 4, seg.y + (seg.h - 16) / 2, &t, WHITE); }
        }
    }
    c.outline(r, theme::BORDER);
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut cmd = "kellos-install".to_string();
    while let Some(a) = args.next() {
        if a == "--command" { cmd = args.next().unwrap_or(cmd); }
    }
    let mut conn = Connection::connect("installer")?;
    let win = conn.create_window("Install Kellos", W, H)?;
    let mut app = App {
        win, ptr: Pointer::default(), cmd, screen: Screen::Welcome, disks: Vec::new(), list_error: String::new(), disk: 0,
        room: Room::Free, kellos_mib: MIN_KELLOS_MIB, agreed: false, plan: String::new(), log: Vec::new(), percent: 0,
        status: String::new(), rx: None, ok: None,
    };
    app.refresh();
    app.draw();
    app.win.commit(&conn, app.win.bounds())?;
    loop {
        let e = match conn.wait_event(100) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut redraw = app.poll();
        if let Some(e) = e {
            if !app.win.handle(&e) { continue; }
            redraw |= app.ptr.handle(&e) | app.win.configure(&conn, &e)?;
            match &e {
                // Closing mid-install would leave it running unseen: refuse then.
                Event::CloseRequest { .. } if app.rx.is_none() => { return app.win.destroy(&conn); }
                Event::Key { code: KEY_ENTER, value: 1, .. } => redraw = true,
                _ => {}
            }
        }
        if redraw {
            // A click may change state the frame already drew: draw until it settles.
            for _ in 0..3 { if !app.draw() { break; } }
            let b = app.win.bounds();
            app.win.commit(&conn, b)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "disk\tnvme0n1\t488386\tSamsung SSD 980\n\
part\tnvme0n1\t1\t2048\t472064\t83\text4\t-\t350000\t340000\n\
part\tnvme0n1\t2\t966799360\t16271\t5\t-\t-\t-\t-\n\
part\tnvme0n1\t5\t966801408\t16270\t82\tswap\t-\t-\t-\n\
free\tnvme0n1\t966797312\t1\n";

    #[test]
    fn parses_the_list() {
        let d = parse_list(LIST);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "nvme0n1");
        assert_eq!(d[0].parts.len(), 3);
        assert_eq!(d[0].parts[0].min, Some(340000));
        assert_eq!(d[0].parts[1].used, None);
        assert_eq!(d[0].largest_free(), 1);
        assert_eq!(d[0].shrinkable().len(), 1, "Debian's ext4 can give room");
        assert!(d[0].is_logical(&d[0].parts[2]));
    }

    #[test]
    fn too_full_to_shrink() {
        let d = parse_list("disk\ta\t20000\tx\npart\ta\t1\t2048\t19000\t83\text4\t-\t15000\t14000\n");
        assert!(d[0].shrinkable().is_empty());
    }
}
