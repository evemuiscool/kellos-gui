//! wlbridge: a Wayland display server that shows its clients' windows as windows of the
//! rust-os-gui compositor, the way XWayland shows X clients on a Wayland desktop. GTK
//! apps (Firefox) speak Wayland; the compositor keeps its own protocol.
//!
//! Each xdg_toplevel is one native window. Its content is the toplevel's surface tree
//! (subsurfaces) and its popups (menus, tooltips) drawn together into the native
//! window's buffer: popups are confined to their toplevel, which the xdg_positioner
//! rules allow (the constraint area is the compositor's choice). The compositor draws
//! the title bar and border, so clients are told to use server-side decorations
//! (org_kde_kwin_server_decoration for GTK 3, xdg-decoration for others).
//!
//! Pixels: wl_shm buffers are copied (their damaged rectangles only) into the surface
//! when committed and released at once; changed rectangles are recomposited into the
//! native buffer, but never while the compositor may still be copying the last Commit
//! out of it: a window waits for FrameDone before it is drawn into again (else the
//! compositor could take a half-drawn frame, which flickers). Frame callbacks fire on
//! a 60 Hz tick. Maximise, fullscreen and minimise requests go to the compositor
//! (SetMode); its Configure state comes back as the xdg_toplevel states. Input: native pointer/key
//! events become wl_pointer/wl_keyboard events (a US XKB keymap, evdev key codes as is).
//! Clipboard: text only, through the compositor's clipboard.
//!
//!   wlbridge [--socket NAME] [--exec PROGRAM ARGS...]
//!
//! Listens on $XDG_RUNTIME_DIR/NAME (NAME default wayland-gui-0; with no
//! XDG_RUNTIME_DIR, /tmp/wlbridge-runtime) and starts PROGRAM with WAYLAND_DISPLAY set.
//! WLBRIDGE_DEBUG=1 prints every request.
mod positioner;
mod wire;

use gfx::Rect;
use positioner::Positioner;
use proto::{Event as NEvent, Request as NReq, Socket};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use wire::{proto_err, Args, Conn, Ev, Msg};

const KEYMAP: &str = include_str!("us.xkb");
const MAX_SIZE: i32 = 8192;
const FRAME: Duration = Duration::from_micros(16_667);

const GLOBALS: &[(u32, &str, u32)] = &[
    (1, "wl_compositor", 4),
    (2, "wl_subcompositor", 1),
    (3, "wl_shm", 1),
    (4, "wl_seat", 5),
    (5, "wl_output", 3),
    (6, "xdg_wm_base", 3),
    (7, "wl_data_device_manager", 3),
    (8, "zxdg_decoration_manager_v1", 1),
    (9, "org_kde_kwin_server_decoration_manager", 1),
];

const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Display, Registry, Callback, Compositor, Surface, Region, Subcompositor, Subsurface(u32),
    Shm, Pool, Buffer, Seat, Pointer, Keyboard, Touch, Output, WmBase, Positioner,
    XdgSurface(u32), Toplevel(u32), Popup(u32), DataDeviceManager, DataSource, DataDevice,
    DataOffer, DecoManager, Deco, KdeDecoManager, KdeDeco,
}

#[derive(Clone, Copy)]
struct Obj { kind: Kind, ver: u32 }

type Region = Vec<(bool, Rect)>;

fn region_contains(r: &Region, x: i32, y: i32) -> bool {
    let mut inside = false;
    for (add, rect) in r { if rect.contains(x, y) { inside = *add; } }
    inside
}

/// Double-buffered surface state: what the client set since its last commit.
#[derive(Default)]
struct State {
    buffer: Option<Option<u32>>,
    damage: Vec<Rect>,
    frames: Vec<u32>,
    geometry: Option<Rect>,
    input: Option<Option<Region>>,
}

impl State {
    fn merge(&mut self, n: State) {
        if n.buffer.is_some() { self.buffer = n.buffer; }
        self.damage.extend(n.damage);
        self.frames.extend(n.frames);
        if n.geometry.is_some() { self.geometry = n.geometry; }
        if n.input.is_some() { self.input = n.input; }
    }
}

#[derive(Clone, Copy, PartialEq, Default, Debug)]
enum Role { #[default] None, Toplevel, Popup, Subsurface, Cursor }

#[derive(Default)]
struct Surface {
    pending: State,
    /// A synchronized subsurface's committed state, applied with its parent's commit.
    cached: Option<State>,
    w: i32,
    h: i32,
    px: Vec<u32>,
    alpha: bool,
    mapped: bool,
    input: Option<Region>,
    role: Role,
    /// The xdg_surface and the xdg_toplevel/xdg_popup objects (0: none).
    xdg: u32,
    role_obj: u32,
    configured: bool,
    geometry: Option<Rect>,
    title: String,
    // Subsurface: parent surface, position in it, position from the next parent commit.
    parent: u32,
    sub_pos: (i32, i32),
    sub_next: Option<(i32, i32)>,
    sync: bool,
    /// This surface and its subsurfaces, bottom to top.
    stack: Vec<u32>,
    // Popup: parent surface, rectangle in the parent's geometry coordinates.
    popup_parent: u32,
    popup_rect: Rect,
    positioner: Positioner,
    grab: bool,
    /// A mode asked for before the toplevel had a native window (proto::MODE_*).
    want_mode: Option<u32>,
}

impl Surface {
    fn geom(&self) -> Rect { self.geometry.unwrap_or(Rect::new(0, 0, self.w, self.h)) }
}

struct Pool { ptr: *mut u8, len: usize, fd: OwnedFd }

impl Pool {
    fn map(fd: OwnedFd, len: usize) -> io::Result<Pool> {
        if len == 0 { return Err(proto_err("empty pool")); }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { return Err(io::Error::last_os_error()); }
        Ok(Pool { ptr: p as *mut u8, len, fd })
    }
    fn resize(&mut self, len: usize) -> io::Result<()> {
        if len <= self.len { return Ok(()); }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, self.fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { return Err(io::Error::last_os_error()); }
        unsafe { libc::munmap(self.ptr as *mut _, self.len) };
        self.ptr = p as *mut u8;
        self.len = len;
        Ok(())
    }
}

impl Drop for Pool {
    fn drop(&mut self) { unsafe { libc::munmap(self.ptr as *mut _, self.len) }; }
}

struct Buffer { pool: Rc<RefCell<Pool>>, off: usize, w: i32, h: i32, stride: usize, alpha: bool }

/// A native window's pixels: a memfd shared with the compositor.
struct NativeBuf { fd: OwnedFd, ptr: *mut u32, w: i32, h: i32 }

impl NativeBuf {
    fn new(w: i32, h: i32) -> io::Result<NativeBuf> {
        let len = w as usize * h as usize * 4;
        let fd = unsafe { libc::memfd_create(c"wlbridge".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 { return Err(io::Error::last_os_error()); }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { return Err(io::Error::last_os_error()); }
        Ok(NativeBuf { fd, ptr: p as *mut u32, w, h })
    }
    fn px(&mut self) -> &mut [u32] { unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w as usize * self.h as usize) } }
}

impl Drop for NativeBuf {
    fn drop(&mut self) { unsafe { libc::munmap(self.ptr as *mut _, self.w as usize * self.h as usize * 4) }; }
}

/// A toplevel shown as a native window.
struct Window {
    native: u32,
    buf: NativeBuf,
    damage: Rect,
    /// Mapped popups, bottom to top.
    popups: Vec<u32>,
    /// The size the compositor last asked for (0: none yet).
    size: (i32, i32),
    /// The compositor's state bits from that Configure (proto::STATE_*).
    state: u32,
    focused: bool,
    /// A Commit is out and its FrameDone has not come back: the compositor may be
    /// reading the buffer.
    busy: bool,
}

struct Client {
    conn: Conn,
    objs: HashMap<u32, Obj>,
    surfaces: HashMap<u32, Surface>,
    regions: HashMap<u32, Region>,
    pools: HashMap<u32, Rc<RefCell<Pool>>>,
    buffers: HashMap<u32, Buffer>,
    positioners: HashMap<u32, Positioner>,
    sources: HashMap<u32, Vec<String>>,
    /// Toplevel surface -> its native window.
    windows: HashMap<u32, Window>,
    /// Popups holding a grab, bottom to top.
    grabs: Vec<u32>,
    /// Frame callbacks to fire on the next tick.
    frames: Vec<u32>,
    next_sid: u32,
    free_sids: Vec<u32>,
    dead: bool,
    pid: i32,
}

impl Client {
    fn send(&mut self, e: Ev) { self.conn.queue(e); }
    fn of_kind(&self, f: impl Fn(Kind) -> bool) -> Vec<(u32, u32)> {
        let mut v: Vec<(u32, u32)> = self.objs.iter().filter(|(_, o)| f(o.kind)).map(|(id, o)| (*id, o.ver)).collect();
        v.sort();
        v
    }
    fn delete_id(&mut self, id: u32) {
        self.objs.remove(&id);
        if id < 0xff00_0000 { self.send(Ev::new(1, 1).u(id)); } else { self.free_sids.push(id); }
    }
    /// A new id for an object the server creates: libwayland wants them dense from
    /// 0xff000000, so freed ones are used again first.
    fn server_id(&mut self) -> u32 {
        if let Some(id) = self.free_sids.pop() { return id; }
        self.next_sid += 1;
        self.next_sid - 1
    }

    fn surf(&self, id: u32) -> Option<&Surface> { self.surfaces.get(&id) }

    /// The toplevel surface a surface belongs to (through subsurface parents and popup parents).
    fn root(&self, mut id: u32) -> Option<u32> {
        for _ in 0..64 {
            let s = self.surf(id)?;
            match s.role {
                Role::Subsurface => id = s.parent,
                Role::Popup => id = s.popup_parent,
                Role::Toplevel => return Some(id),
                _ => return None,
            }
        }
        None
    }

    /// The popup or toplevel whose surface tree holds this surface.
    fn shell_surface(&self, mut id: u32) -> Option<u32> {
        for _ in 0..64 {
            let s = self.surf(id)?;
            match s.role {
                Role::Subsurface => id = s.parent,
                Role::Popup | Role::Toplevel => return Some(id),
                _ => return None,
            }
        }
        None
    }

    /// Where a popup's or toplevel's window geometry starts, in window coordinates.
    fn geom_abs(&self, id: u32, depth: u32) -> (i32, i32) {
        let Some(s) = self.surf(id) else { return (0, 0) };
        if s.role != Role::Popup || depth > 32 { return (0, 0); }
        let p = self.geom_abs(s.popup_parent, depth + 1);
        (p.0 + s.popup_rect.x, p.1 + s.popup_rect.y)
    }

    /// Where a surface's top left corner is, in window coordinates.
    fn origin(&self, id: u32) -> (i32, i32) { self.origin_d(id, 0) }
    fn origin_d(&self, id: u32, depth: u32) -> (i32, i32) {
        let Some(s) = self.surf(id) else { return (0, 0) };
        if depth > 32 { return (0, 0); }
        match s.role {
            Role::Subsurface => {
                let p = self.origin_d(s.parent, depth + 1);
                (p.0 + s.sub_pos.0, p.1 + s.sub_pos.1)
            }
            Role::Toplevel => { let g = s.geom(); (-g.x, -g.y) }
            Role::Popup => {
                let a = self.geom_abs(id, 0);
                let g = s.geom();
                (a.0 - g.x, a.1 - g.y)
            }
            _ => (0, 0),
        }
    }

    fn effectively_sync(&self, mut id: u32) -> bool {
        for _ in 0..64 {
            let Some(s) = self.surf(id) else { return false };
            if s.role != Role::Subsurface { return false; }
            if s.sync { return true; }
            id = s.parent;
        }
        false
    }

    fn damage_window_of(&mut self, id: u32, r: Option<Rect>) {
        let Some(root) = self.root(id) else { return };
        let o = self.origin(id);
        if let Some(w) = self.windows.get_mut(&root) {
            let all = Rect::new(0, 0, w.buf.w, w.buf.h);
            let r = r.map(|r| r.offset(o.0, o.1).intersect(&all)).unwrap_or(all);
            w.damage = w.damage.union(&r);
        }
    }

    /// Draw `r` of a window (window coordinates) into its native buffer.
    fn composite(&mut self, root: u32, r: Rect) {
        let Some(mut win) = self.windows.remove(&root) else { return };
        let (w, h) = (win.buf.w, win.buf.h);
        let r = r.intersect(&Rect::new(0, 0, w, h));
        if !r.is_empty() {
            let dst = win.buf.px();
            for y in r.y..r.bottom() {
                dst[(y * w + r.x) as usize..(y * w + r.right()) as usize].fill(0);
            }
            let o = self.origin(root);
            self.draw_tree(root, o, dst, w, r, 0);
            for &p in &win.popups {
                let o = self.origin(p);
                self.draw_tree(p, o, dst, w, r, 0);
            }
        }
        self.windows.insert(root, win);
    }

    fn draw_tree(&self, id: u32, o: (i32, i32), dst: &mut [u32], dw: i32, clip: Rect, depth: u32) {
        let Some(s) = self.surf(id) else { return };
        if depth > 32 { return; }
        for &k in &s.stack {
            if k == id {
                if !s.mapped { continue; }
                let r = Rect::new(o.0, o.1, s.w, s.h).intersect(&clip);
                if r.is_empty() { continue; }
                for y in r.y..r.bottom() {
                    let src = &s.px[((y - o.1) * s.w + (r.x - o.0)) as usize..][..r.w as usize];
                    let d = &mut dst[(y * dw + r.x) as usize..][..r.w as usize];
                    if !s.alpha {
                        d.copy_from_slice(src);
                    } else {
                        for (dp, &sp) in d.iter_mut().zip(src) {
                            let a = sp >> 24;
                            if a == 255 { *dp = sp; } else if a != 0 { *dp = blend(sp, *dp, a); }
                        }
                    }
                }
            } else if let Some(c) = self.surf(k) {
                if c.role == Role::Subsurface { self.draw_tree(k, (o.0 + c.sub_pos.0, o.1 + c.sub_pos.1), dst, dw, clip, depth + 1); }
            }
        }
    }

    /// The surface at window coordinates (x, y), and the point in its coordinates.
    fn hit(&self, root: u32, x: i32, y: i32) -> Option<(u32, i32, i32)> {
        let win = self.windows.get(&root)?;
        for &p in win.popups.iter().rev() {
            if let Some(h) = self.hit_tree(p, self.origin(p), x, y, 0) { return Some(h); }
        }
        self.hit_tree(root, self.origin(root), x, y, 0)
    }

    fn hit_tree(&self, id: u32, o: (i32, i32), x: i32, y: i32, depth: u32) -> Option<(u32, i32, i32)> {
        let s = self.surf(id)?;
        if depth > 32 { return None; }
        for &k in s.stack.iter().rev() {
            if k == id {
                let (lx, ly) = (x - o.0, y - o.1);
                if s.mapped && Rect::new(0, 0, s.w, s.h).contains(lx, ly) && s.input.as_ref().is_none_or(|r| region_contains(r, lx, ly)) {
                    return Some((id, lx, ly));
                }
            } else if let Some(c) = self.surf(k) {
                if c.role == Role::Subsurface && c.mapped {
                    if let Some(h) = self.hit_tree(k, (o.0 + c.sub_pos.0, o.1 + c.sub_pos.1), x, y, depth + 1) { return Some(h); }
                }
            }
        }
        None
    }
}

/// Premultiplied source over destination.
fn blend(s: u32, d: u32, a: u32) -> u32 {
    let ia = 255 - a;
    let ch = |sh: u32| -> u32 {
        let sv = (s >> sh) & 0xff;
        let dv = (d >> sh) & 0xff;
        (sv + (dv * ia + 127) / 255).min(255) << sh
    };
    ch(0) | ch(8) | ch(16)
}

struct Bridge {
    native: Socket,
    screen: (i32, i32),
    listener: OwnedFd,
    clients: Vec<Option<Client>>,
    /// Native window id -> (client, toplevel surface).
    windows: HashMap<u32, (usize, u32)>,
    next_native: u32,
    serial: u32,
    start: Instant,
    /// The surface under the pointer: (client, surface).
    pointer: Option<(usize, u32)>,
    /// The native window the pointer is in, and where (window coordinates).
    pointer_win: Option<(u32, i32, i32)>,
    buttons: u32,
    /// Keyboard focus: the native window, and the surface that has it (toplevel or grabbing popup).
    kb_win: Option<u32>,
    kb: Option<(usize, u32)>,
    /// The client with keyboard focus (stays across its popups taking and giving it back).
    kb_client: Option<usize>,
    mods: u32,
    /// The data source whose text is on the compositor's clipboard: (client, source).
    selection: Option<(usize, u32)>,
    pastes: HashMap<u32, OwnedFd>,
    next_paste: u32,
    wake_r: OwnedFd,
    wake_w: OwnedFd,
    clip_tx: mpsc::Sender<(usize, u32, Vec<u8>)>,
    clip_rx: mpsc::Receiver<(usize, u32, Vec<u8>)>,
    next_tick: Option<Instant>,
    debug: bool,
}

fn now_ms(start: Instant) -> u32 { start.elapsed().as_millis() as u32 }

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 { return Err(io::Error::last_os_error()); }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn set_nonblock(fd: RawFd) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
}

fn listen_stream(path: &str) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let _ = std::fs::remove_file(path);
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if path.len() >= a.sun_path.len() { return Err(proto_err("socket path too long")); }
    for (d, &s) in a.sun_path.iter_mut().zip(path.as_bytes()) { *d = s as libc::c_char; }
    let len = (std::mem::size_of::<libc::sa_family_t>() + path.len() + 1) as libc::socklen_t;
    if unsafe { libc::bind(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) } < 0 { return Err(io::Error::last_os_error()); }
    if unsafe { libc::listen(fd.as_raw_fd(), 32) } < 0 { return Err(io::Error::last_os_error()); }
    Ok(fd)
}

fn native_mods(m: u32) -> u32 {
    // XKB real modifiers: Shift 0, Lock 1, Control 2, Mod1 (Alt) 3, Mod4 (Super) 6.
    let mut x = 0;
    if m & proto::MOD_SHIFT != 0 { x |= 1; }
    if m & proto::MOD_CTRL != 0 { x |= 4; }
    if m & proto::MOD_ALT != 0 { x |= 8; }
    if m & proto::MOD_SUPER != 0 { x |= 64; }
    x
}

impl Bridge {
    fn cl(&mut self, ci: usize) -> &mut Client { self.clients[ci].as_mut().unwrap() }
    fn next_serial(&mut self) -> u32 { self.serial = self.serial.wrapping_add(1); self.serial }
    fn time(&self) -> u32 { now_ms(self.start) }

    fn native_send(&self, r: &NReq, fds: &[RawFd]) {
        if let Err(e) = self.native.send_request(r, fds) { eprintln!("wlbridge: compositor: {}", e); std::process::exit(1); }
    }

    fn accept(&mut self) {
        loop {
            let fd = unsafe { libc::accept4(self.listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) };
            if fd < 0 { return; }
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            unsafe { libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut _, &mut len) };
            let mut objs = HashMap::new();
            objs.insert(1, Obj { kind: Kind::Display, ver: 1 });
            let c = Client {
                conn: Conn::new(fd), objs, surfaces: HashMap::new(), regions: HashMap::new(), pools: HashMap::new(),
                buffers: HashMap::new(), positioners: HashMap::new(), sources: HashMap::new(), windows: HashMap::new(),
                grabs: Vec::new(), frames: Vec::new(), next_sid: 0xff00_0000, free_sids: Vec::new(), dead: false, pid: cred.pid,
            };
            if self.debug { eprintln!("wlbridge: client connected (pid {})", cred.pid); }
            match self.clients.iter().position(|c| c.is_none()) {
                Some(i) => self.clients[i] = Some(c),
                None => self.clients.push(Some(c)),
            }
        }
    }

    fn client_readable(&mut self, ci: usize) {
        let ok = match self.cl(ci).conn.fill() {
            Ok(alive) => alive,
            Err(_) => false,
        };
        loop {
            let m = match self.cl(ci).conn.next() {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => { self.error(ci, 1, 1, &e.to_string()); break; }
            };
            if let Err(e) = self.request(ci, m) {
                self.error(ci, 1, 1, &e.to_string());
                break;
            }
            if self.cl(ci).dead { break; }
        }
        if !ok { self.cl(ci).dead = true; }
    }

    fn error(&mut self, ci: usize, obj: u32, code: u32, msg: &str) {
        eprintln!("wlbridge: client pid {}: protocol error on object {}: {}", self.cl(ci).pid, obj, msg);
        let c = self.cl(ci);
        c.send(Ev::new(1, 0).u(obj).u(code).s(msg));
        let _ = c.conn.flush();
        c.dead = true;
    }

    fn drop_client(&mut self, ci: usize) {
        let roots: Vec<u32> = self.cl(ci).windows.keys().copied().collect();
        for r in roots { self.unmap_window(ci, r); }
        if self.pointer.is_some_and(|p| p.0 == ci) { self.pointer = None; }
        if self.kb.is_some_and(|p| p.0 == ci) { self.kb = None; }
        if self.kb_client == Some(ci) { self.kb_client = None; }
        if self.selection.is_some_and(|p| p.0 == ci) { self.selection = None; }
        if self.debug { eprintln!("wlbridge: client pid {} gone", self.cl(ci).pid); }
        self.clients[ci] = None;
    }

    fn new_obj(&mut self, ci: usize, id: u32, kind: Kind, ver: u32) {
        self.cl(ci).objs.insert(id, Obj { kind, ver });
    }

    fn request(&mut self, ci: usize, m: Msg) -> io::Result<()> {
        let Some(obj) = self.cl(ci).objs.get(&m.obj).copied() else {
            if self.debug { eprintln!("wlbridge: request {} to unknown object {}", m.op, m.obj); }
            return Ok(());
        };
        if self.debug { eprintln!("wlbridge: -> {:?}@{}.{}", obj.kind, m.obj, m.op); }
        let mut a = Args::new(&m.body);
        let id = m.obj;
        let ver = obj.ver;
        use Kind::*;
        match (obj.kind, m.op) {
            (Display, 0) => {
                let cb = a.u()?;
                let s = self.next_serial();
                let c = self.cl(ci);
                c.send(Ev::new(cb, 0).u(s));
                c.send(Ev::new(1, 1).u(cb));
            }
            (Display, 1) => {
                let reg = a.u()?;
                self.new_obj(ci, reg, Registry, 1);
                let c = self.cl(ci);
                for &(name, iface, v) in GLOBALS { c.send(Ev::new(reg, 0).u(name).s(iface).u(v)); }
            }
            (Registry, 0) => {
                let name = a.u()?;
                let iface = a.s()?;
                let v = a.u()?;
                let new = a.u()?;
                self.bind(ci, name, &iface, v, new)?;
            }
            (Compositor, 0) => {
                let sid = a.u()?;
                self.new_obj(ci, sid, Surface, ver);
                let s = self::Surface { stack: vec![sid], ..Default::default() };
                self.cl(ci).surfaces.insert(sid, s);
            }
            (Compositor, 1) => {
                let rid = a.u()?;
                self.new_obj(ci, rid, Region, 1);
                self.cl(ci).regions.insert(rid, Vec::new());
            }
            (Region, 0) => { let c = self.cl(ci); c.regions.remove(&id); c.delete_id(id); }
            (Region, op @ (1 | 2)) => {
                let r = Rect::new(a.i()?, a.i()?, a.i()?, a.i()?);
                if let Some(reg) = self.cl(ci).regions.get_mut(&id) { reg.push((op == 1, r)); }
            }
            (Surface, _) => self.surface_req(ci, id, m.op, &mut a)?,
            (Subcompositor, 0) => self.cl(ci).delete_id(id),
            (Subcompositor, 1) => {
                let new = a.u()?;
                let sid = a.u()?;
                let parent = a.u()?;
                let c = self.cl(ci);
                if !c.surfaces.contains_key(&parent) || sid == parent { return Err(proto_err("bad subsurface parent")); }
                let s = c.surfaces.get_mut(&sid).ok_or_else(|| proto_err("no such surface"))?;
                if s.role != Role::None && s.role != Role::Subsurface { return Err(proto_err("surface already has a role")); }
                s.role = Role::Subsurface;
                s.parent = parent;
                s.sync = true;
                s.sub_pos = (0, 0);
                c.surfaces.get_mut(&parent).unwrap().stack.push(sid);
                self.new_obj(ci, new, Subsurface(sid), 1);
            }
            (Subsurface(sid), _) => self.subsurface_req(ci, id, sid, m.op, &mut a)?,
            (Shm, 0) => {
                let new = a.u()?;
                let fd = self.cl(ci).conn.take_fd()?;
                let size = a.i()?;
                if size <= 0 { return Err(proto_err("bad pool size")); }
                let p = self::Pool::map(fd, size as usize)?;
                self.new_obj(ci, new, Pool, 1);
                self.cl(ci).pools.insert(new, Rc::new(RefCell::new(p)));
            }
            (Pool, 0) => {
                let new = a.u()?;
                let (off, w, h, stride, fmt) = (a.i()?, a.i()?, a.i()?, a.i()?, a.u()?);
                let c = self.cl(ci);
                let pool = c.pools.get(&id).ok_or_else(|| proto_err("no pool"))?.clone();
                if w <= 0 || h <= 0 || w > MAX_SIZE || h > MAX_SIZE || off < 0 || stride < w * 4 { return Err(proto_err("bad buffer")); }
                if off as usize + stride as usize * h as usize > pool.borrow().len { return Err(proto_err("buffer outside the pool")); }
                if fmt > 1 { return Err(proto_err("unsupported format")); }
                c.buffers.insert(new, self::Buffer { pool, off: off as usize, w, h, stride: stride as usize, alpha: fmt == 0 });
                self.new_obj(ci, new, Buffer, 1);
            }
            (Pool, 1) => { let c = self.cl(ci); c.pools.remove(&id); c.delete_id(id); }
            (Pool, 2) => {
                let size = a.i()?;
                if let Some(p) = self.cl(ci).pools.get(&id) { p.borrow_mut().resize(size.max(0) as usize)?; }
            }
            (Buffer, 0) => { let c = self.cl(ci); c.buffers.remove(&id); c.delete_id(id); }
            (Seat, 0) => { let new = a.u()?; self.new_obj(ci, new, Pointer, ver); }
            (Seat, 1) => {
                let new = a.u()?;
                self.new_obj(ci, new, Keyboard, ver);
                let fd = proto::memfd_with(c"keymap", format!("{}\0", KEYMAP).as_bytes())?;
                let c = self.cl(ci);
                c.send(Ev::new(new, 0).u(1).fd(fd).u(KEYMAP.len() as u32 + 1));
                if ver >= 4 { c.send(Ev::new(new, 5).i(30).i(500)); }
            }
            (Seat, 2) => { let new = a.u()?; self.new_obj(ci, new, Touch, ver); }
            (Seat, 3) | (Pointer, 1) | (Keyboard, 0) | (Touch, 0) | (Output, 0) | (DataDevice, 2) | (WmBase, 0)
            | (DecoManager, 0) | (Deco, 0) | (KdeDeco, 0) | (Positioner, 0) | (DataOffer, 2) => {
                let c = self.cl(ci);
                c.positioners.remove(&id);
                c.delete_id(id);
            }
            (Pointer, 0) => {
                let _serial = a.u()?;
                let s = a.u()?;
                if s != 0 {
                    if let Some(surf) = self.cl(ci).surfaces.get_mut(&s) {
                        if surf.role == Role::None { surf.role = Role::Cursor; }
                    }
                }
            }
            (WmBase, 1) => {
                let new = a.u()?;
                self.new_obj(ci, new, Positioner, ver);
                self.cl(ci).positioners.insert(new, Default::default());
            }
            (WmBase, 2) => {
                let new = a.u()?;
                let sid = a.u()?;
                let c = self.cl(ci);
                let s = c.surfaces.get_mut(&sid).ok_or_else(|| proto_err("no such surface"))?;
                if s.xdg != 0 { return Err(proto_err("surface already has an xdg_surface")); }
                s.xdg = new;
                self.new_obj(ci, new, XdgSurface(sid), ver);
            }
            (WmBase, 3) => {}
            (Positioner, _) => {
                let p = self.cl(ci).positioners.entry(id).or_default();
                match m.op {
                    1 => { p.w = a.i()?; p.h = a.i()?; }
                    2 => { p.anchor_rect = Rect::new(a.i()?, a.i()?, a.i()?, a.i()?); }
                    3 => p.anchor = a.u()?,
                    4 => p.gravity = a.u()?,
                    5 => p.adjust = a.u()?,
                    6 => { p.off_x = a.i()?; p.off_y = a.i()?; }
                    _ => {}
                }
            }
            (XdgSurface(sid), _) => self.xdg_surface_req(ci, id, sid, ver, m.op, &mut a)?,
            (Toplevel(sid), _) => self.toplevel_req(ci, id, sid, m.op, &mut a)?,
            (Popup(sid), _) => self.popup_req(ci, id, sid, m.op, &mut a)?,
            (DataDeviceManager, 0) => {
                let new = a.u()?;
                self.new_obj(ci, new, DataSource, ver);
                self.cl(ci).sources.insert(new, Vec::new());
            }
            (DataDeviceManager, 1) => {
                let new = a.u()?;
                self.new_obj(ci, new, DataDevice, ver);
                if self.kb.is_some_and(|k| k.0 == ci) { self.offer_selection(ci, Some(new)); }
            }
            (DataSource, 0) => {
                let mime = a.s()?;
                if let Some(v) = self.cl(ci).sources.get_mut(&id) { v.push(mime); }
            }
            (DataSource, 1) => {
                let c = self.cl(ci);
                c.sources.remove(&id);
                c.delete_id(id);
                if self.selection == Some((ci, id)) { self.selection = None; }
            }
            (DataSource, _) => {}
            (DataDevice, 1) => {
                let src = a.u()?;
                self.set_selection(ci, src);
            }
            (DataDevice, _) => {}
            (DataOffer, 1) => {
                let _mime = a.s()?;
                let fd = self.cl(ci).conn.take_fd()?;
                self.next_paste += 1;
                let serial = self.next_paste;
                self.pastes.insert(serial, fd);
                self.native_send(&NReq::GetClipboard { serial }, &[]);
            }
            (DataOffer, _) => {}
            (DecoManager, 1) => {
                let new = a.u()?;
                let _top = a.u()?;
                self.new_obj(ci, new, Deco, 1);
                self.cl(ci).send(Ev::new(new, 0).u(2));
            }
            (Deco, _) => {
                let c = self.cl(ci);
                c.send(Ev::new(id, 0).u(2));
            }
            (KdeDecoManager, 0) => {
                let new = a.u()?;
                self.new_obj(ci, new, KdeDeco, 1);
                self.cl(ci).send(Ev::new(new, 0).u(2));
            }
            (KdeDeco, 1) => {
                // Whatever the client asks for (GTK wants client-side for header bars and
                // asks again whenever told otherwise). The compositor's frame stays either way.
                let mode = a.u()?;
                if mode == 1 || mode == 2 { self.cl(ci).send(Ev::new(id, 0).u(mode)); }
            }
            _ => {
                if self.debug { eprintln!("wlbridge: ignored {:?}.{}", obj.kind, m.op); }
            }
        }
        Ok(())
    }

    fn bind(&mut self, ci: usize, name: u32, iface: &str, v: u32, new: u32) -> io::Result<()> {
        let &(_, giface, gv) = GLOBALS.iter().find(|g| g.0 == name).ok_or_else(|| proto_err("no such global"))?;
        if giface != iface { return Err(proto_err("wrong interface for global")); }
        let v = v.min(gv).max(1);
        use Kind::*;
        let kind = match name { 1 => Compositor, 2 => Subcompositor, 3 => Shm, 4 => Seat, 5 => Output, 6 => WmBase, 7 => DataDeviceManager, 8 => DecoManager, _ => KdeDecoManager };
        self.new_obj(ci, new, kind, v);
        let (sw, sh) = self.screen;
        let c = self.cl(ci);
        match kind {
            Shm => { c.send(Ev::new(new, 0).u(0)); c.send(Ev::new(new, 0).u(1)); }
            Seat => {
                c.send(Ev::new(new, 0).u(3));
                if v >= 2 { c.send(Ev::new(new, 1).s("seat0")); }
            }
            Output => {
                // ~96 dpi for the physical size.
                c.send(Ev::new(new, 0).i(0).i(0).i(sw * 254 / 960).i(sh * 254 / 960).i(0).s("rust-os").s("display").i(0));
                c.send(Ev::new(new, 1).u(3).i(sw).i(sh).i(60000));
                if v >= 2 { c.send(Ev::new(new, 3).i(1)); c.send(Ev::new(new, 2)); }
            }
            KdeDecoManager => c.send(Ev::new(new, 0).u(2)),
            _ => {}
        }
        Ok(())
    }

    fn surface_req(&mut self, ci: usize, id: u32, op: u16, a: &mut Args) -> io::Result<()> {
        let c = self.cl(ci);
        match op {
            0 => {
                self.destroy_surface(ci, id);
                self.cl(ci).delete_id(id);
            }
            1 => {
                let b = a.u()?;
                c.surfaces.get_mut(&id).unwrap().pending.buffer = Some(if b == 0 { None } else { Some(b) });
            }
            2 | 9 => {
                let r = Rect::new(a.i()?, a.i()?, a.i()?, a.i()?);
                // Scale 1, no transform: buffer and surface coordinates are the same.
                let r = Rect::new(r.x.max(-1), r.y.max(-1), r.w.min(MAX_SIZE * 2), r.h.min(MAX_SIZE * 2));
                c.surfaces.get_mut(&id).unwrap().pending.damage.push(r);
            }
            3 => {
                let cb = a.u()?;
                c.objs.insert(cb, Obj { kind: Kind::Callback, ver: 1 });
                c.surfaces.get_mut(&id).unwrap().pending.frames.push(cb);
            }
            4 => {}
            5 => {
                let r = a.u()?;
                let reg = if r == 0 { None } else { c.regions.get(&r).cloned() };
                c.surfaces.get_mut(&id).unwrap().pending.input = Some(reg);
            }
            6 => self.commit(ci, id),
            _ => {} // transform, scale, offset: scale 1 only
        }
        Ok(())
    }

    fn destroy_surface(&mut self, ci: usize, id: u32) {
        self.forget_surface(ci, id);
        let c = self.cl(ci);
        let Some(s) = c.surfaces.remove(&id) else { return };
        if s.role == Role::Subsurface {
            if let Some(p) = c.surfaces.get_mut(&s.parent) { p.stack.retain(|&k| k != id); }
        }
        // Its subsurfaces lose their parent: they stop showing.
        for k in s.stack { if k != id { if let Some(ch) = c.surfaces.get_mut(&k) { ch.mapped = false; ch.role = Role::None; } } }
    }

    /// The surface stops being shown (destroyed or its role object gone).
    fn forget_surface(&mut self, ci: usize, id: u32) {
        let role = match self.cl(ci).surfaces.get(&id) { Some(s) => s.role, None => return };
        match role {
            Role::Toplevel => self.unmap_window(ci, id),
            Role::Popup => self.unmap_popup(ci, id),
            Role::Subsurface => self.cl(ci).damage_window_of(id, None),
            _ => {}
        }
        if self.pointer == Some((ci, id)) { self.pointer = None; }
        if self.kb == Some((ci, id)) { self.kb = None; }
    }

    fn subsurface_req(&mut self, ci: usize, id: u32, sid: u32, op: u16, a: &mut Args) -> io::Result<()> {
        let c = self.cl(ci);
        match op {
            0 => {
                c.damage_window_of(sid, None);
                if let Some(s) = c.surfaces.get_mut(&sid) {
                    s.role = Role::None;
                    s.mapped = false;
                    let p = s.parent;
                    if let Some(p) = c.surfaces.get_mut(&p) { p.stack.retain(|&k| k != sid); }
                }
                c.delete_id(id);
            }
            1 => {
                let (x, y) = (a.i()?, a.i()?);
                if let Some(s) = c.surfaces.get_mut(&sid) { s.sub_next = Some((x, y)); }
            }
            2 | 3 => {
                let sib = a.u()?;
                let Some(parent) = c.surfaces.get(&sid).map(|s| s.parent) else { return Ok(()) };
                if let Some(p) = c.surfaces.get_mut(&parent) {
                    if !p.stack.contains(&sib) { return Err(proto_err("sibling is not a sibling")); }
                    p.stack.retain(|&k| k != sid);
                    let i = p.stack.iter().position(|&k| k == sib).unwrap();
                    p.stack.insert(if op == 2 { i + 1 } else { i }, sid);
                }
                c.damage_window_of(sid, None);
            }
            4 => { if let Some(s) = c.surfaces.get_mut(&sid) { s.sync = true; } }
            5 => {
                if let Some(s) = c.surfaces.get_mut(&sid) { s.sync = false; }
                if !c.effectively_sync(sid) {
                    if let Some(st) = c.surfaces.get_mut(&sid).and_then(|s| s.cached.take()) { self.apply(ci, sid, st); }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn commit(&mut self, ci: usize, id: u32) {
        let c = self.cl(ci);
        let st = std::mem::take(&mut c.surfaces.get_mut(&id).unwrap().pending);
        if c.effectively_sync(id) {
            let s = c.surfaces.get_mut(&id).unwrap();
            match &mut s.cached { Some(old) => old.merge(st), None => s.cached = Some(st) }
            return;
        }
        self.apply(ci, id, st);
    }

    fn apply(&mut self, ci: usize, id: u32, st: State) {
        let c = self.cl(ci);
        let mut changed: Vec<Rect> = Vec::new();
        let mut all = false;
        {
            let s = c.surfaces.get_mut(&id).unwrap();
            match st.buffer {
                Some(Some(bid)) => {
                    if let Some(b) = c.buffers.get(&bid) {
                        let full = !s.mapped || (b.w, b.h) != (s.w, s.h) || s.alpha != b.alpha;
                        if (b.w, b.h) != (s.w, s.h) {
                            s.px = vec![0; b.w as usize * b.h as usize];
                            s.w = b.w;
                            s.h = b.h;
                        }
                        s.alpha = b.alpha;
                        let bounds = Rect::new(0, 0, b.w, b.h);
                        let rects: Vec<Rect> = if full { vec![bounds] } else { st.damage.iter().map(|r| r.intersect(&bounds)).filter(|r| !r.is_empty()).collect() };
                        let pool = b.pool.borrow();
                        for r in &rects {
                            for y in r.y..r.bottom() {
                                let off = b.off + y as usize * b.stride + r.x as usize * 4;
                                if off + r.w as usize * 4 > pool.len { break; }
                                let d = &mut s.px[(y * b.w + r.x) as usize..][..r.w as usize];
                                unsafe { std::ptr::copy_nonoverlapping(pool.ptr.add(off), d.as_mut_ptr() as *mut u8, r.w as usize * 4) };
                            }
                        }
                        if full { all = true; } else { changed = rects; }
                        if !s.mapped { s.mapped = true; all = true; }
                        c.conn.queue(Ev::new(bid, 0));
                    }
                }
                Some(None) => {
                    if s.mapped { all = true; }
                    s.mapped = false;
                    s.px = Vec::new();
                    s.w = 0;
                    s.h = 0;
                }
                None => {
                    if s.mapped {
                        let b = Rect::new(0, 0, s.w, s.h);
                        changed.extend(st.damage.iter().map(|r| r.intersect(&b)).filter(|r| !r.is_empty()));
                    }
                }
            }
            if let Some(g) = st.geometry {
                if s.geometry != Some(g) { all = true; }
                s.geometry = Some(g);
            }
            if let Some(i) = st.input { s.input = i; }
        }
        c.frames.extend(st.frames);
        if all { c.damage_window_of(id, None); } else { for r in changed { c.damage_window_of(id, Some(r)); } }
        // Subsurface positions and synchronized subsurface states take effect now.
        let stack = c.surfaces[&id].stack.clone();
        for k in stack {
            if k == id { continue; }
            let c = self.cl(ci);
            let Some(ch) = c.surfaces.get_mut(&k) else { continue };
            if let Some(p) = ch.sub_next.take() {
                if p != ch.sub_pos {
                    c.damage_window_of(k, None);
                    c.surfaces.get_mut(&k).unwrap().sub_pos = p;
                    c.damage_window_of(k, None);
                }
            }
            if let Some(cst) = c.surfaces.get_mut(&k).and_then(|s| s.cached.take()) { self.apply(ci, k, cst); }
        }
        let role = self.cl(ci).surfaces[&id].role;
        match role {
            Role::Toplevel => self.toplevel_commit(ci, id),
            Role::Popup => self.popup_commit(ci, id),
            _ => {}
        }
    }

    fn xdg_configure(&mut self, ci: usize, sid: u32) {
        let serial = self.next_serial();
        let c = self.cl(ci);
        let xdg = c.surfaces[&sid].xdg;
        if xdg != 0 { c.send(Ev::new(xdg, 0).u(serial)); }
    }

    fn send_toplevel_configure(&mut self, ci: usize, sid: u32) {
        let c = self.cl(ci);
        let Some(s) = c.surfaces.get(&sid) else { return };
        let top = s.role_obj;
        let (size, state, focused) = c.windows.get(&sid).map(|w| (w.size, w.state, w.focused)).unwrap_or(((0, 0), 0, false));
        let mut states = Vec::new();
        // xdg_toplevel states: 1 maximized, 2 fullscreen, 4 activated.
        if state & proto::STATE_MAXIMIZED != 0 { states.extend_from_slice(&1u32.to_ne_bytes()); }
        if state & proto::STATE_FULLSCREEN != 0 { states.extend_from_slice(&2u32.to_ne_bytes()); }
        if focused { states.extend_from_slice(&4u32.to_ne_bytes()); }
        c.send(Ev::new(top, 0).i(size.0).i(size.1).arr(&states));
        self.xdg_configure(ci, sid);
    }

    fn toplevel_commit(&mut self, ci: usize, sid: u32) {
        let c = self.cl(ci);
        let s = &c.surfaces[&sid];
        if !s.configured {
            c.surfaces.get_mut(&sid).unwrap().configured = true;
            self.send_toplevel_configure(ci, sid);
            return;
        }
        let mapped = s.mapped;
        let g = s.geom();
        let (w, h) = (g.w.clamp(1, MAX_SIZE), g.h.clamp(1, MAX_SIZE));
        let exists = c.windows.contains_key(&sid);
        if mapped && !exists {
            self.next_native += 1;
            let native = self.next_native;
            let title = self.cl(ci).surfaces[&sid].title.clone();
            self.native_send(&NReq::CreateWindow { id: native, width: w as u32, height: h as u32, title }, &[]);
            let buf = match NativeBuf::new(w, h) { Ok(b) => b, Err(e) => { eprintln!("wlbridge: {}", e); return; } };
            self.native_send(&NReq::Attach { id: native, width: w as u32, height: h as u32, stride: w as u32 * 4 }, &[buf.fd.as_raw_fd()]);
            let win = Window { native, buf, damage: Rect::new(0, 0, w, h), popups: Vec::new(), size: (0, 0), state: 0, focused: false, busy: false };
            self.windows.insert(native, (ci, sid));
            if let Some(mode) = self.cl(ci).surfaces.get_mut(&sid).and_then(|s| s.want_mode.take()) {
                self.native_send(&NReq::SetMode { id: native, mode }, &[]);
            }
            let c = self.cl(ci);
            c.windows.insert(sid, win);
            for (o, _) in c.of_kind(|k| k == Kind::Output) { c.send(Ev::new(sid, 0).u(o)); }
        } else if mapped && exists {
            let win = c.windows.get_mut(&sid).unwrap();
            if (win.buf.w, win.buf.h) != (w, h) {
                let buf = match NativeBuf::new(w, h) { Ok(b) => b, Err(e) => { eprintln!("wlbridge: {}", e); return; } };
                let native = win.native;
                let fd = buf.fd.as_raw_fd();
                win.buf = buf;
                win.damage = Rect::new(0, 0, w, h);
                self.native_send(&NReq::Attach { id: native, width: w as u32, height: h as u32, stride: w as u32 * 4 }, &[fd]);
            }
        } else if !mapped && exists {
            self.unmap_window(ci, sid);
            // An unmapped toplevel starts over: the next commit gets a new first configure.
            self.cl(ci).surfaces.get_mut(&sid).unwrap().configured = false;
        }
    }

    fn unmap_window(&mut self, ci: usize, sid: u32) {
        let Some(win) = self.cl(ci).windows.remove(&sid) else { return };
        // Its popups go with it.
        for p in win.popups.iter().rev() { self.dismiss_popup(ci, *p); }
        self.native_send(&NReq::Destroy { id: win.native }, &[]);
        self.windows.remove(&win.native);
        if self.kb_win == Some(win.native) { self.kb_win = None; self.kb = None; self.kb_client = None; }
        if self.pointer_win.is_some_and(|p| p.0 == win.native) { self.pointer_win = None; self.pointer = None; self.buttons = 0; }
    }

    fn xdg_surface_req(&mut self, ci: usize, id: u32, sid: u32, ver: u32, op: u16, a: &mut Args) -> io::Result<()> {
        match op {
            0 => {
                if let Some(s) = self.cl(ci).surfaces.get_mut(&sid) { s.xdg = 0; }
                self.cl(ci).delete_id(id);
            }
            1 => {
                let new = a.u()?;
                let c = self.cl(ci);
                let s = c.surfaces.get_mut(&sid).ok_or_else(|| proto_err("surface gone"))?;
                if s.role != Role::None { return Err(proto_err("surface already has a role")); }
                s.role = Role::Toplevel;
                s.role_obj = new;
                s.configured = false;
                self.new_obj(ci, new, Kind::Toplevel(sid), ver);
            }
            2 => {
                let new = a.u()?;
                let parent_xdg = a.u()?;
                let pos = a.u()?;
                let c = self.cl(ci);
                let p = c.positioners.get(&pos).copied().unwrap_or_default();
                let parent = match c.objs.get(&parent_xdg) { Some(Obj { kind: Kind::XdgSurface(ps), .. }) => *ps, _ => 0 };
                let s = c.surfaces.get_mut(&sid).ok_or_else(|| proto_err("surface gone"))?;
                if s.role != Role::None { return Err(proto_err("surface already has a role")); }
                s.role = Role::Popup;
                s.role_obj = new;
                s.popup_parent = parent;
                s.positioner = p;
                s.configured = false;
                self.new_obj(ci, new, Kind::Popup(sid), ver);
            }
            3 => {
                let g = Rect::new(a.i()?, a.i()?, a.i()?, a.i()?);
                if g.w > 0 && g.h > 0 {
                    if let Some(s) = self.cl(ci).surfaces.get_mut(&sid) { s.pending.geometry = Some(g); }
                }
            }
            _ => {} // ack_configure
        }
        Ok(())
    }

    fn toplevel_req(&mut self, ci: usize, id: u32, sid: u32, op: u16, a: &mut Args) -> io::Result<()> {
        match op {
            0 => {
                self.forget_surface(ci, sid);
                let c = self.cl(ci);
                if let Some(s) = c.surfaces.get_mut(&sid) { s.role = Role::None; s.role_obj = 0; s.configured = false; }
                c.delete_id(id);
            }
            2 => {
                let t = a.s()?;
                let c = self.cl(ci);
                if let Some(s) = c.surfaces.get_mut(&sid) { s.title = t.clone(); }
                if let Some(w) = c.windows.get(&sid) {
                    let native = w.native;
                    self.native_send(&NReq::SetTitle { id: native, title: t }, &[]);
                }
            }
            9..=13 => {
                // set/unset_maximized, set/unset_fullscreen, set_minimized
                let mode = match op {
                    9 => proto::MODE_MAXIMIZED,
                    11 => proto::MODE_FULLSCREEN,
                    13 => proto::MODE_MINIMIZED,
                    _ => proto::MODE_NORMAL,
                };
                let c = self.cl(ci);
                match c.windows.get(&sid) {
                    Some(w) => {
                        let native = w.native;
                        self.native_send(&NReq::SetMode { id: native, mode }, &[]);
                    }
                    None => if mode != proto::MODE_MINIMIZED {
                        if let Some(s) = c.surfaces.get_mut(&sid) { s.want_mode = Some(mode); }
                    }
                }
            }
            _ => {} // parent, app id, move/resize (the compositor's title bar does that)
        }
        Ok(())
    }

    /// Where a popup goes: its positioner against its parent, kept inside the window.
    fn place_popup(&mut self, ci: usize, sid: u32) -> Rect {
        let screen = self.screen;
        let c = self.cl(ci);
        let s = &c.surfaces[&sid];
        let parent = s.popup_parent;
        let p = s.positioner;
        let pa = c.geom_abs(parent, 0);
        let (ww, wh) = c.root(sid).and_then(|r| c.windows.get(&r)).map(|w| (w.buf.w, w.buf.h)).unwrap_or(screen);
        let r = p.place(Rect::new(-pa.0, -pa.1, ww, wh));
        c.surfaces.get_mut(&sid).unwrap().popup_rect = r;
        r
    }

    fn popup_commit(&mut self, ci: usize, sid: u32) {
        let c = self.cl(ci);
        let s = &c.surfaces[&sid];
        if !s.configured {
            c.surfaces.get_mut(&sid).unwrap().configured = true;
            let r = self.place_popup(ci, sid);
            let c = self.cl(ci);
            let po = c.surfaces[&sid].role_obj;
            c.send(Ev::new(po, 0).i(r.x).i(r.y).i(r.w).i(r.h));
            self.xdg_configure(ci, sid);
            return;
        }
        let mapped = s.mapped;
        let Some(root) = c.root(sid) else { return };
        let Some(win) = c.windows.get_mut(&root) else { return };
        let shown = win.popups.contains(&sid);
        if mapped && !shown {
            win.popups.push(sid);
            c.damage_window_of(sid, None);
            if c.surfaces[&sid].grab {
                c.grabs.push(sid);
                self.set_kb_target(ci, sid);
            }
            self.repick_pointer();
        } else if !mapped && shown {
            self.unmap_popup(ci, sid);
        }
    }

    fn unmap_popup(&mut self, ci: usize, sid: u32) {
        let c = self.cl(ci);
        c.damage_window_of(sid, None);
        if let Some(root) = c.root(sid) {
            if let Some(w) = c.windows.get_mut(&root) { w.popups.retain(|&p| p != sid); }
        }
        let had_grab = c.grabs.contains(&sid);
        c.grabs.retain(|&p| p != sid);
        if self.pointer == Some((ci, sid)) || self.pointer.is_some_and(|p| p.0 == ci && self.cl(ci).shell_surface(p.1) == Some(sid)) {
            self.pointer = None;
        }
        if had_grab || self.kb.is_some_and(|k| k.0 == ci && k.1 == sid) {
            // Focus goes back to the next grabbing popup, or the toplevel.
            let c = self.cl(ci);
            let next = c.grabs.last().copied().or_else(|| c.root(sid));
            if let Some(n) = next {
                if self.kb_win.is_some_and(|w| self.windows.get(&w).is_some_and(|&(wc, _)| wc == ci)) { self.set_kb_target(ci, n); }
            }
        }
        self.repick_pointer();
    }

    /// Tell a popup it is gone (a click outside it, or its toplevel went away).
    fn dismiss_popup(&mut self, ci: usize, sid: u32) {
        let c = self.cl(ci);
        let Some(s) = c.surfaces.get(&sid) else { return };
        let po = s.role_obj;
        if po != 0 { c.send(Ev::new(po, 1)); }
        self.unmap_popup(ci, sid);
    }

    fn popup_req(&mut self, ci: usize, id: u32, sid: u32, op: u16, a: &mut Args) -> io::Result<()> {
        match op {
            0 => {
                self.forget_surface(ci, sid);
                let c = self.cl(ci);
                if let Some(s) = c.surfaces.get_mut(&sid) { s.role = Role::None; s.role_obj = 0; s.configured = false; s.grab = false; }
                c.delete_id(id);
            }
            1 => {
                if let Some(s) = self.cl(ci).surfaces.get_mut(&sid) { s.grab = true; }
            }
            2 => {
                let pos = a.u()?;
                let token = a.u()?;
                let c = self.cl(ci);
                let p = c.positioners.get(&pos).copied().unwrap_or_default();
                c.damage_window_of(sid, None);
                c.surfaces.get_mut(&sid).unwrap().positioner = p;
                let r = self.place_popup(ci, sid);
                let c = self.cl(ci);
                c.damage_window_of(sid, None);
                c.send(Ev::new(id, 2).u(token));
                c.send(Ev::new(id, 0).i(r.x).i(r.y).i(r.w).i(r.h));
                self.xdg_configure(ci, sid);
            }
            _ => {}
        }
        Ok(())
    }

    // ---- input ----

    fn pointers(&mut self, ci: usize) -> Vec<(u32, u32)> { self.cl(ci).of_kind(|k| k == Kind::Pointer) }

    fn pointer_frame(&mut self, ci: usize) {
        for (p, v) in self.pointers(ci) { if v >= 5 { self.cl(ci).send(Ev::new(p, 5)); } }
    }

    fn pointer_leave(&mut self) {
        if let Some((ci, s)) = self.pointer.take() {
            let serial = self.next_serial();
            if self.clients.get(ci).is_some_and(|c| c.is_some()) {
                for (p, _) in self.pointers(ci) { self.cl(ci).send(Ev::new(p, 1).u(serial).u(s)); }
                self.pointer_frame(ci);
            }
        }
    }

    /// Send the pointer to whatever is under it now (after a popup came or went, or a release).
    fn repick_pointer(&mut self) {
        if self.buttons != 0 { return; }
        if let Some((native, x, y)) = self.pointer_win { self.motion(native, x, y); }
    }

    fn motion(&mut self, native: u32, x: i32, y: i32) {
        self.pointer_win = Some((native, x, y));
        let Some(&(ci, root)) = self.windows.get(&native) else { return };
        let target = if self.buttons != 0 && self.pointer.is_some_and(|p| p.0 == ci) {
            let s = self.pointer.unwrap().1;
            let o = self.cl(ci).origin(s);
            Some((s, x - o.0, y - o.1))
        } else {
            self.cl(ci).hit(root, x, y)
        };
        let t = self.time();
        match target {
            Some((s, lx, ly)) if self.pointer == Some((ci, s)) => {
                for (p, _) in self.pointers(ci) { self.cl(ci).send(Ev::new(p, 2).u(t).fixed(lx as f64).fixed(ly as f64)); }
                self.pointer_frame(ci);
            }
            Some((s, lx, ly)) => {
                self.pointer_leave();
                let serial = self.next_serial();
                for (p, _) in self.pointers(ci) { self.cl(ci).send(Ev::new(p, 0).u(serial).u(s).fixed(lx as f64).fixed(ly as f64)); }
                self.pointer_frame(ci);
                self.pointer = Some((ci, s));
            }
            None => self.pointer_leave(),
        }
    }

    fn button(&mut self, native: u32, button: u32, pressed: bool) {
        let Some(&(ci, _)) = self.windows.get(&native) else { return };
        if pressed && self.buttons == 0 && !self.cl(ci).grabs.is_empty() {
            // A press outside the grabbing popups closes them all, and goes nowhere else.
            let pointer = self.pointer;
            let c = self.cl(ci);
            let inside = pointer.is_some_and(|(pc, s)| pc == ci && c.shell_surface(s).is_some_and(|sh| c.grabs.contains(&sh)));
            if !inside {
                let grabs: Vec<u32> = c.grabs.clone();
                for p in grabs.iter().rev() { self.dismiss_popup(ci, *p); }
                return;
            }
        }
        if pressed { self.buttons += 1; } else { self.buttons = self.buttons.saturating_sub(1); }
        let Some((pc, _)) = self.pointer else { return };
        if pc != ci { return; }
        let serial = self.next_serial();
        let t = self.time();
        for (p, _) in self.pointers(ci) { self.cl(ci).send(Ev::new(p, 3).u(serial).u(t).u(button).u(pressed as u32)); }
        self.pointer_frame(ci);
        if self.buttons == 0 { self.repick_pointer(); }
    }

    fn scroll(&mut self, native: u32, delta: i32) {
        let Some(&(ci, _)) = self.windows.get(&native) else { return };
        if self.pointer.is_none_or(|p| p.0 != ci) { return; }
        let t = self.time();
        for (p, v) in self.pointers(ci) {
            let c = self.cl(ci);
            if v >= 5 {
                c.send(Ev::new(p, 6).u(0)); // wheel
                c.send(Ev::new(p, 8).u(0).i(-delta));
            }
            c.send(Ev::new(p, 4).u(t).u(0).fixed(-delta as f64 * 15.0));
        }
        self.pointer_frame(ci);
    }

    fn keyboards(&mut self, ci: usize) -> Vec<(u32, u32)> { self.cl(ci).of_kind(|k| k == Kind::Keyboard) }

    /// Move keyboard focus to a surface of client `ci`.
    fn set_kb_target(&mut self, ci: usize, sid: u32) {
        if self.kb == Some((ci, sid)) { return; }
        self.kb_leave();
        let serial = self.next_serial();
        let m = self.mods;
        for (k, _) in self.keyboards(ci) {
            let c = self.cl(ci);
            c.send(Ev::new(k, 1).u(serial).u(sid).arr(&[]));
            c.send(Ev::new(k, 4).u(serial).u(m & !2).u(0).u(m & 2).u(0));
        }
        let first = self.kb_client != Some(ci);
        self.kb = Some((ci, sid));
        self.kb_client = Some(ci);
        if first { self.offer_selection(ci, None); }
    }

    fn kb_leave(&mut self) {
        if let Some((ci, s)) = self.kb.take() {
            if self.clients.get(ci).is_none_or(|c| c.is_none()) { return; }
            let serial = self.next_serial();
            for (k, _) in self.keyboards(ci) { self.cl(ci).send(Ev::new(k, 2).u(serial).u(s)); }
        }
    }

    fn focus(&mut self, native: u32, focused: bool) {
        let Some(&(ci, root)) = self.windows.get(&native) else { return };
        if focused {
            self.kb_win = Some(native);
            let target = self.cl(ci).grabs.last().copied().unwrap_or(root);
            self.set_kb_target(ci, target);
        } else if self.kb_win == Some(native) {
            self.kb_win = None;
            self.kb_client = None;
            self.kb_leave();
        }
        if let Some(w) = self.cl(ci).windows.get_mut(&root) { w.focused = focused; }
        self.send_toplevel_configure(ci, root);
    }

    fn key(&mut self, native: u32, code: u32, value: u32, mods: u32) {
        if value == 2 { return; } // clients repeat keys themselves
        let Some(&(ci, root)) = self.windows.get(&native) else { return };
        if self.kb.is_none_or(|k| k.0 != ci) {
            let target = self.cl(ci).grabs.last().copied().unwrap_or(root);
            self.set_kb_target(ci, target);
        }
        let serial = self.next_serial();
        let t = self.time();
        let mut m = native_mods(mods);
        if mods & proto::MOD_CAPS != 0 { m |= 2; }
        for (k, _) in self.keyboards(ci) { self.cl(ci).send(Ev::new(k, 3).u(serial).u(t).u(code).u(value)); }
        if m != self.mods {
            self.mods = m;
            let serial = self.next_serial();
            for (k, _) in self.keyboards(ci) { self.cl(ci).send(Ev::new(k, 4).u(serial).u(m & !2).u(0).u(m & 2).u(0)); }
        }
    }

    // ---- clipboard ----

    /// Offer the compositor's clipboard to a client's data devices (all, or one).
    fn offer_selection(&mut self, ci: usize, only: Option<u32>) {
        if self.selection.is_some_and(|s| s.0 == ci) { return; } // its own selection
        let devs: Vec<(u32, u32)> = match only { Some(d) => vec![(d, 3)], None => self.cl(ci).of_kind(|k| k == Kind::DataDevice) };
        for (d, _) in devs {
            let c = self.cl(ci);
            let offer = c.server_id();
            c.objs.insert(offer, Obj { kind: Kind::DataOffer, ver: 3 });
            c.send(Ev::new(d, 0).u(offer));
            for t in TEXT_TYPES { c.send(Ev::new(offer, 0).s(t)); }
            c.send(Ev::new(d, 5).u(offer));
        }
    }

    fn set_selection(&mut self, ci: usize, src: u32) {
        if src == 0 { return; }
        let Some(mimes) = self.cl(ci).sources.get(&src).cloned() else { return };
        let Some(mime) = TEXT_TYPES.iter().find(|t| mimes.iter().any(|m| m == *t)) else { return };
        if let Some((oc, os)) = self.selection.take() {
            if (oc, os) != (ci, src) && self.clients.get(oc).is_some_and(|c| c.is_some()) && self.cl(oc).sources.contains_key(&os) {
                self.cl(oc).send(Ev::new(os, 2)); // cancelled
            }
        }
        self.selection = Some((ci, src));
        let Ok((r, w)) = pipe() else { return };
        self.cl(ci).send(Ev::new(src, 1).s(mime).fd(w));
        let tx = self.clip_tx.clone();
        let wake = unsafe { libc::dup(self.wake_w.as_raw_fd()) };
        std::thread::spawn(move || {
            use std::io::Read;
            let mut f = std::fs::File::from(r);
            let mut data = Vec::new();
            let _ = f.by_ref().take(proto::MAX_CLIPBOARD as u64).read_to_end(&mut data);
            let _ = tx.send((ci, src, data));
            unsafe { libc::write(wake, b"x".as_ptr() as *const _, 1); libc::close(wake); }
        });
    }

    fn clipboard_read(&mut self, ci: usize, src: u32, data: Vec<u8>) {
        if self.selection != Some((ci, src)) { return; }
        let text = String::from_utf8_lossy(&data).into_owned();
        if let Ok(fd) = proto::memfd_with(c"clipboard", text.as_bytes()) {
            self.native_send(&NReq::SetClipboard { len: text.len() as u32 }, &[fd.as_raw_fd()]);
        }
        // The text lives in the compositor now. The client stops owning the selection
        // and gets an offer of the compositor's clipboard like everyone else, so what
        // native apps copy later reaches it too.
        self.selection = None;
        if self.cl(ci).sources.contains_key(&src) { self.cl(ci).send(Ev::new(src, 2)); }
        if self.kb.is_some_and(|k| k.0 == ci) { self.offer_selection(ci, None); }
    }

    fn paste(&mut self, serial: u32, len: u32, fds: Vec<OwnedFd>) {
        let Some(out) = self.pastes.remove(&serial) else { return };
        let data = match fds.first() { Some(fd) if len > 0 => proto::read_memfd(fd, len).unwrap_or_default(), _ => Vec::new() };
        std::thread::spawn(move || {
            use std::io::Write;
            let mut f = std::fs::File::from(out);
            let _ = f.write_all(&data);
        });
    }

    // ---- the loop ----

    fn native_event(&mut self) {
        let mut buf = [0u8; proto::MAX_MSG];
        let (n, fds) = match self.native.recv(&mut buf) {
            Ok(x) => x,
            Err(e) => { eprintln!("wlbridge: compositor: {}", e); std::process::exit(1); }
        };
        if n == 0 { eprintln!("wlbridge: the compositor went away"); std::process::exit(0); }
        let Ok(e) = NEvent::decode(&buf[..n]) else { return };
        match e {
            NEvent::Configure { id, width, height, state } => {
                if let Some(&(ci, root)) = self.windows.get(&id) {
                    if let Some(w) = self.cl(ci).windows.get_mut(&root) { w.size = (width as i32, height as i32); w.state = state; }
                    self.send_toplevel_configure(ci, root);
                }
            }
            NEvent::PointerMotion { id, x, y } => self.motion(id, x, y),
            NEvent::PointerButton { id, button, pressed } => self.button(id, button, pressed),
            NEvent::PointerLeave { id } => {
                if self.pointer_win.is_some_and(|p| p.0 == id) { self.pointer_win = None; }
                if self.buttons == 0 { self.pointer_leave(); }
            }
            NEvent::Scroll { id, delta } => self.scroll(id, delta),
            NEvent::Key { id, code, value, mods, .. } => self.key(id, code, value, mods),
            NEvent::Focus { id, focused } => self.focus(id, focused),
            NEvent::CloseRequest { id } => {
                if let Some(&(ci, root)) = self.windows.get(&id) {
                    let c = self.cl(ci);
                    let top = c.surfaces[&root].role_obj;
                    c.send(Ev::new(top, 1));
                }
            }
            NEvent::Clipboard { serial, len } => self.paste(serial, len, fds),
            NEvent::FrameDone { id } => {
                if let Some(&(ci, root)) = self.windows.get(&id) {
                    if let Some(w) = self.cl(ci).windows.get_mut(&root) { w.busy = false; }
                }
            }
            NEvent::Welcome { .. } => {}
        }
    }

    /// Recomposite damaged windows and hand them to the compositor.
    fn present(&mut self) {
        for ci in 0..self.clients.len() {
            let Some(c) = self.clients[ci].as_mut() else { continue };
            let roots: Vec<u32> = c.windows.iter().filter(|(_, w)| !w.damage.is_empty() && !w.busy).map(|(r, _)| *r).collect();
            for root in roots {
                let c = self.clients[ci].as_mut().unwrap();
                let w = c.windows.get_mut(&root).unwrap();
                let r = std::mem::take(&mut w.damage);
                w.busy = true;
                c.composite(root, r);
                let native = c.windows[&root].native;
                self.native_send(&NReq::Commit { id: native, x: r.x, y: r.y, w: r.w, h: r.h }, &[]);
            }
        }
    }

    fn tick(&mut self) {
        let t = self.time();
        for c in self.clients.iter_mut().flatten() {
            for cb in std::mem::take(&mut c.frames) {
                if c.objs.contains_key(&cb) {
                    c.send(Ev::new(cb, 0).u(t));
                    c.delete_id(cb);
                }
            }
        }
    }

    fn run(&mut self) -> io::Result<()> {
        loop {
            self.present();
            for c in self.clients.iter_mut().flatten() {
                if c.conn.flush().is_err() { c.dead = true; }
            }
            for ci in 0..self.clients.len() {
                if self.clients[ci].as_ref().is_some_and(|c| c.dead) { self.drop_client(ci); }
            }
            let any_frames = self.clients.iter().flatten().any(|c| !c.frames.is_empty());
            if any_frames && self.next_tick.is_none() { self.next_tick = Some(Instant::now() + FRAME); }
            let timeout = match self.next_tick {
                Some(t) => t.saturating_duration_since(Instant::now()).as_millis() as i32,
                None => -1,
            };
            let mut pfds = vec![
                libc::pollfd { fd: self.native.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.wake_r.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let mut who = Vec::new();
            for (i, c) in self.clients.iter().enumerate() {
                let Some(c) = c else { continue };
                let ev = libc::POLLIN | if c.conn.wants_write() { libc::POLLOUT } else { 0 };
                pfds.push(libc::pollfd { fd: c.conn.raw(), events: ev, revents: 0 });
                who.push(i);
            }
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, timeout) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted { continue; }
                return Err(e);
            }
            if self.next_tick.is_some_and(|t| Instant::now() >= t) {
                self.next_tick = None;
                self.tick();
            }
            if pfds[0].revents != 0 {
                // Everything the compositor has sent.
                loop {
                    self.native_event();
                    if !proto::wait_readable(self.native.as_raw_fd(), 0)? { break; }
                }
            }
            if pfds[1].revents != 0 { self.accept(); }
            if pfds[2].revents != 0 {
                let mut b = [0u8; 64];
                unsafe { libc::read(self.wake_r.as_raw_fd(), b.as_mut_ptr() as *mut _, b.len()) };
                while let Ok((ci, src, data)) = self.clip_rx.try_recv() {
                    if self.clients.get(ci).is_some_and(|c| c.is_some()) { self.clipboard_read(ci, src, data); }
                }
            }
            for (k, &ci) in who.iter().enumerate() {
                let re = pfds[3 + k].revents;
                if re == 0 || self.clients[ci].is_none() { continue; }
                if re & libc::POLLIN != 0 { self.client_readable(ci); } else if re & (libc::POLLHUP | libc::POLLERR) != 0 { self.cl(ci).dead = true; }
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut name = "wayland-gui-0".to_string();
    let mut exec: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => { name = args[i + 1].clone(); i += 2; }
            "--exec" => { exec = args[i + 1..].to_vec(); break; }
            a => { eprintln!("wlbridge: unknown argument {}\nusage: wlbridge [--socket NAME] [--exec PROGRAM ARGS...]", a); std::process::exit(2); }
        }
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
        let d = "/tmp/wlbridge-runtime".to_string();
        let _ = std::fs::create_dir_all(&d);
        unsafe { libc::chmod(c"/tmp/wlbridge-runtime".as_ptr(), 0o700) };
        std::env::set_var("XDG_RUNTIME_DIR", &d);
        d
    });
    let path = format!("{}/{}", runtime, name);

    let native = match Socket::connect(&proto::socket_path()) {
        Ok(s) => s,
        Err(e) => { eprintln!("wlbridge: can't reach the compositor at {}: {}", proto::socket_path(), e); std::process::exit(1); }
    };
    native.send_request(&NReq::Hello { version: proto::VERSION, name: "wlbridge".into() }, &[]).expect("hello");
    let mut buf = [0u8; proto::MAX_MSG];
    let (n, _) = native.recv(&mut buf).expect("welcome");
    let screen = match NEvent::decode(&buf[..n]) {
        Ok(NEvent::Welcome { screen_width, screen_height, .. }) => (screen_width as i32, screen_height as i32),
        e => { eprintln!("wlbridge: expected Welcome, got {:?}", e); std::process::exit(1); }
    };
    let listener = match listen_stream(&path) {
        Ok(l) => l,
        Err(e) => { eprintln!("wlbridge: can't listen on {}: {}", path, e); std::process::exit(1); }
    };
    let (wake_r, wake_w) = pipe().expect("pipe");
    set_nonblock(wake_r.as_raw_fd());
    let (clip_tx, clip_rx) = mpsc::channel();
    eprintln!("wlbridge: WAYLAND_DISPLAY={} (in {}), screen {}x{}", name, runtime, screen.0, screen.1);
    std::env::set_var("WAYLAND_DISPLAY", &name);
    std::env::remove_var("DISPLAY");
    if !exec.is_empty() {
        match std::process::Command::new(&exec[0]).args(&exec[1..]).spawn() {
            Ok(c) => eprintln!("wlbridge: started {} (pid {})", exec[0], c.id()),
            Err(e) => eprintln!("wlbridge: can't start {}: {}", exec[0], e),
        }
    }
    // Children are reaped automatically.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let mut b = Bridge {
        native, screen, listener, clients: Vec::new(), windows: HashMap::new(), next_native: 0, serial: 0,
        start: Instant::now(), pointer: None, pointer_win: None, buttons: 0, kb_win: None, kb: None, kb_client: None, mods: 0,
        selection: None, pastes: HashMap::new(), next_paste: 0, wake_r, wake_w, clip_tx, clip_rx, next_tick: None,
        debug: std::env::var("WLBRIDGE_DEBUG").is_ok_and(|v| v != "0"),
    };
    wire::DEBUG.store(b.debug, std::sync::atomic::Ordering::Relaxed);
    if let Err(e) = b.run() { eprintln!("wlbridge: {}", e); std::process::exit(1); }
}
