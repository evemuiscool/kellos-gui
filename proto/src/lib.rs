//! The wire protocol between the compositor and its clients.
//!
//! Transport: an AF_UNIX SOCK_SEQPACKET socket (`socket_path()`, default /tmp/gui-0).
//! Every packet is exactly one message, so there is no framing: a little-endian u16
//! opcode, then the message's fields (u32/i32 little-endian, strings as u16 length +
//! UTF-8 bytes). File descriptors ride on the same packet as SCM_RIGHTS.
//!
//! Windows: the client picks the ids. A window shows nothing until the client attaches
//! a buffer (`Attach` + one memfd: `height * stride` bytes of 0x00RRGGBB pixels, stride
//! in bytes) and commits it. On `Commit` the compositor copies the damaged rectangle
//! out of the buffer and answers `FrameDone`: from then on the client may draw into it
//! again. The compositor draws the title bar and border itself.
//!
//! Input goes to windows: pointer coordinates are relative to the window's content,
//! buttons are Linux evdev codes (BTN_LEFT ...), keys are evdev key codes plus the text
//! they type on a US layout (so clients need no keymap) and the modifiers held.
//!
//! Window modes: a window is normal, maximised (filling the screen above the taskbar,
//! title bar kept) or fullscreen (the whole screen, no decorations, over the taskbar).
//! The user switches with the title bar's maximise button, a double click on the title
//! bar, Alt+F10 (maximise) and Alt+F11 (fullscreen); a client asks with `SetMode`.
//! Either way the compositor sends `Configure` with the new size and `state` bits.
//!
//! Clipboard: the compositor keeps one text clipboard. `SetClipboard` hands it the text
//! in a memfd (`len` bytes of UTF-8); `GetClipboard` is answered by `Clipboard` with
//! the same serial and a memfd of its own (no fd when the clipboard is empty), so text
//! of any size fits in one message.
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub const VERSION: u32 = 1;
/// Largest message (bytes).
pub const MAX_MSG: usize = 4096;
/// Most file descriptors on one message.
pub const MAX_FDS: usize = 4;

/// Where the compositor listens: $GUI_SOCKET, else /tmp/gui-0.
pub fn socket_path() -> String {
    std::env::var("GUI_SOCKET").unwrap_or_else(|_| "/tmp/gui-0".into())
}

// Modifier bits (`Event::Key::mods`).
pub const MOD_SHIFT: u32 = 1;
pub const MOD_CTRL: u32 = 2;
pub const MOD_ALT: u32 = 4;
pub const MOD_SUPER: u32 = 8;
pub const MOD_CAPS: u32 = 16;

// Window modes (`Request::SetMode`).
pub const MODE_NORMAL: u32 = 0;
pub const MODE_MAXIMIZED: u32 = 1;
pub const MODE_FULLSCREEN: u32 = 2;
pub const MODE_MINIMIZED: u32 = 3;

// Window state bits (`Event::Configure::state`).
pub const STATE_MAXIMIZED: u32 = 1;
pub const STATE_FULLSCREEN: u32 = 2;

// Buttons (evdev codes).
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
/// Back and forward (mouse buttons 4 and 5).
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

/// Evdev key codes clients commonly test for (`Event::Key::code`).
pub mod keys {
    pub const ESC: u32 = 1;
    pub const BACKSPACE: u32 = 14;
    pub const TAB: u32 = 15;
    pub const Q: u32 = 16;
    pub const W: u32 = 17;
    pub const Y: u32 = 21;
    pub const O: u32 = 24;
    pub const ENTER: u32 = 28;
    pub const A: u32 = 30;
    pub const S: u32 = 31;
    pub const D: u32 = 32;
    pub const F: u32 = 33;
    pub const G: u32 = 34;
    pub const H: u32 = 35;
    pub const L: u32 = 38;
    pub const Z: u32 = 44;
    pub const X: u32 = 45;
    pub const C: u32 = 46;
    pub const V: u32 = 47;
    pub const N: u32 = 49;
    pub const F2: u32 = 60;
    pub const F3: u32 = 61;
    pub const F5: u32 = 63;
    pub const KPENTER: u32 = 96;
    pub const HOME: u32 = 102;
    pub const UP: u32 = 103;
    pub const PAGEUP: u32 = 104;
    pub const LEFT: u32 = 105;
    pub const RIGHT: u32 = 106;
    pub const END: u32 = 107;
    pub const DOWN: u32 = 108;
    pub const PAGEDOWN: u32 = 109;
    pub const INSERT: u32 = 110;
    pub const DELETE: u32 = 111;
}

/// Largest clipboard text the compositor keeps (bytes).
pub const MAX_CLIPBOARD: u32 = 16 << 20;

/// Client -> compositor.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Hello { version: u32, name: String },
    CreateWindow { id: u32, width: u32, height: u32, title: String },
    SetTitle { id: u32, title: String },
    /// With one fd: the pixel buffer (memfd), `height * stride` bytes.
    Attach { id: u32, width: u32, height: u32, stride: u32 },
    /// The rectangle (content coordinates) that changed.
    Commit { id: u32, x: i32, y: i32, w: i32, h: i32 },
    Destroy { id: u32 },
    /// With one fd: a memfd holding `len` bytes of UTF-8, the new clipboard text.
    SetClipboard { len: u32 },
    /// Ask for the clipboard text: answered by `Event::Clipboard` with this serial.
    GetClipboard { serial: u32 },
    /// Ask for a window mode (MODE_*): maximised, fullscreen, back to normal, minimised.
    SetMode { id: u32, mode: u32 },
}

/// Compositor -> client.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Welcome { version: u32, screen_width: u32, screen_height: u32 },
    /// The compositor would like the window to be this size (attach a new buffer);
    /// `state`: STATE_* bits (maximised, fullscreen).
    Configure { id: u32, width: u32, height: u32, state: u32 },
    /// The last commit was taken: the buffer may be drawn into again.
    FrameDone { id: u32 },
    PointerMotion { id: u32, x: i32, y: i32 },
    PointerButton { id: u32, button: u32, pressed: bool },
    PointerLeave { id: u32 },
    /// Wheel notches: + away from the user (up).
    Scroll { id: u32, delta: i32 },
    /// value: 0 release, 1 press, 2 autorepeat. `text`: what it types (may be empty).
    Key { id: u32, code: u32, value: u32, mods: u32, text: String },
    Focus { id: u32, focused: bool },
    /// The user asked to close it (close button, Alt+F4).
    CloseRequest { id: u32 },
    /// Answer to `GetClipboard`: `len` bytes of UTF-8 in the fd that comes with it
    /// (no fd when `len` is 0).
    Clipboard { serial: u32, len: u32 },
}

mod op {
    pub const HELLO: u16 = 1;
    pub const CREATE_WINDOW: u16 = 2;
    pub const SET_TITLE: u16 = 3;
    pub const ATTACH: u16 = 4;
    pub const COMMIT: u16 = 5;
    pub const DESTROY: u16 = 6;
    pub const SET_CLIPBOARD: u16 = 7;
    pub const GET_CLIPBOARD: u16 = 8;
    pub const SET_MODE: u16 = 9;
    pub const WELCOME: u16 = 101;
    pub const CONFIGURE: u16 = 102;
    pub const FRAME_DONE: u16 = 103;
    pub const POINTER_MOTION: u16 = 104;
    pub const POINTER_BUTTON: u16 = 105;
    pub const POINTER_LEAVE: u16 = 106;
    pub const SCROLL: u16 = 107;
    pub const KEY: u16 = 108;
    pub const CLIPBOARD: u16 = 112;
    pub const FOCUS: u16 = 109;
    pub const CLOSE_REQUEST: u16 = 110;
}

struct W(Vec<u8>);
impl W {
    fn new(op: u16) -> W { W(op.to_le_bytes().to_vec()) }
    fn u32(mut self, v: u32) -> W { self.0.extend_from_slice(&v.to_le_bytes()); self }
    fn i32(mut self, v: i32) -> W { self.0.extend_from_slice(&v.to_le_bytes()); self }
    fn str(mut self, s: &str) -> W {
        // Cut long strings at a char boundary so the message stays under MAX_MSG.
        let mut n = s.len().min(1024);
        while !s.is_char_boundary(n) { n -= 1; }
        self.0.extend_from_slice(&(n as u16).to_le_bytes());
        self.0.extend_from_slice(&s.as_bytes()[..n]);
        self
    }
}

struct R<'a> { b: &'a [u8], p: usize }
fn bad(what: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, what.to_string()) }
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let s = self.b.get(self.p..self.p + n).ok_or_else(|| bad("message too short"))?;
        self.p += n;
        Ok(s)
    }
    fn u16(&mut self) -> io::Result<u16> { Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap())) }
    fn u32(&mut self) -> io::Result<u32> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn i32(&mut self) -> io::Result<i32> { Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn str(&mut self) -> io::Result<String> {
        let n = self.u16()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| bad("string is not UTF-8"))
    }
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        use Request::*;
        match self {
            Hello { version, name } => W::new(op::HELLO).u32(*version).str(name),
            CreateWindow { id, width, height, title } => W::new(op::CREATE_WINDOW).u32(*id).u32(*width).u32(*height).str(title),
            SetTitle { id, title } => W::new(op::SET_TITLE).u32(*id).str(title),
            Attach { id, width, height, stride } => W::new(op::ATTACH).u32(*id).u32(*width).u32(*height).u32(*stride),
            Commit { id, x, y, w, h } => W::new(op::COMMIT).u32(*id).i32(*x).i32(*y).i32(*w).i32(*h),
            Destroy { id } => W::new(op::DESTROY).u32(*id),
            SetClipboard { len } => W::new(op::SET_CLIPBOARD).u32(*len),
            GetClipboard { serial } => W::new(op::GET_CLIPBOARD).u32(*serial),
            SetMode { id, mode } => W::new(op::SET_MODE).u32(*id).u32(*mode),
        }.0
    }

    pub fn decode(b: &[u8]) -> io::Result<Request> {
        let mut r = R { b, p: 0 };
        Ok(match r.u16()? {
            op::HELLO => Request::Hello { version: r.u32()?, name: r.str()? },
            op::CREATE_WINDOW => Request::CreateWindow { id: r.u32()?, width: r.u32()?, height: r.u32()?, title: r.str()? },
            op::SET_TITLE => Request::SetTitle { id: r.u32()?, title: r.str()? },
            op::ATTACH => Request::Attach { id: r.u32()?, width: r.u32()?, height: r.u32()?, stride: r.u32()? },
            op::COMMIT => Request::Commit { id: r.u32()?, x: r.i32()?, y: r.i32()?, w: r.i32()?, h: r.i32()? },
            op::DESTROY => Request::Destroy { id: r.u32()? },
            op::SET_CLIPBOARD => Request::SetClipboard { len: r.u32()? },
            op::GET_CLIPBOARD => Request::GetClipboard { serial: r.u32()? },
            op::SET_MODE => Request::SetMode { id: r.u32()?, mode: r.u32()? },
            o => return Err(bad(&format!("unknown request {}", o))),
        })
    }
}

impl Event {
    pub fn encode(&self) -> Vec<u8> {
        use Event::*;
        match self {
            Welcome { version, screen_width, screen_height } => W::new(op::WELCOME).u32(*version).u32(*screen_width).u32(*screen_height),
            Configure { id, width, height, state } => W::new(op::CONFIGURE).u32(*id).u32(*width).u32(*height).u32(*state),
            FrameDone { id } => W::new(op::FRAME_DONE).u32(*id),
            PointerMotion { id, x, y } => W::new(op::POINTER_MOTION).u32(*id).i32(*x).i32(*y),
            PointerButton { id, button, pressed } => W::new(op::POINTER_BUTTON).u32(*id).u32(*button).u32(*pressed as u32),
            PointerLeave { id } => W::new(op::POINTER_LEAVE).u32(*id),
            Scroll { id, delta } => W::new(op::SCROLL).u32(*id).i32(*delta),
            Key { id, code, value, mods, text } => W::new(op::KEY).u32(*id).u32(*code).u32(*value).u32(*mods).str(text),
            Focus { id, focused } => W::new(op::FOCUS).u32(*id).u32(*focused as u32),
            CloseRequest { id } => W::new(op::CLOSE_REQUEST).u32(*id),
            Clipboard { serial, len } => W::new(op::CLIPBOARD).u32(*serial).u32(*len),
        }.0
    }

    pub fn decode(b: &[u8]) -> io::Result<Event> {
        let mut r = R { b, p: 0 };
        Ok(match r.u16()? {
            op::WELCOME => Event::Welcome { version: r.u32()?, screen_width: r.u32()?, screen_height: r.u32()? },
            op::CONFIGURE => Event::Configure { id: r.u32()?, width: r.u32()?, height: r.u32()?, state: r.u32()? },
            op::FRAME_DONE => Event::FrameDone { id: r.u32()? },
            op::POINTER_MOTION => Event::PointerMotion { id: r.u32()?, x: r.i32()?, y: r.i32()? },
            op::POINTER_BUTTON => Event::PointerButton { id: r.u32()?, button: r.u32()?, pressed: r.u32()? != 0 },
            op::POINTER_LEAVE => Event::PointerLeave { id: r.u32()? },
            op::SCROLL => Event::Scroll { id: r.u32()?, delta: r.i32()? },
            op::KEY => Event::Key { id: r.u32()?, code: r.u32()?, value: r.u32()?, mods: r.u32()?, text: r.str()? },
            op::FOCUS => Event::Focus { id: r.u32()?, focused: r.u32()? != 0 },
            op::CLOSE_REQUEST => Event::CloseRequest { id: r.u32()? },
            op::CLIPBOARD => Event::Clipboard { serial: r.u32()?, len: r.u32()? },
            o => return Err(bad(&format!("unknown event {}", o))),
        })
    }
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn sockaddr(path: &str) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let b = path.as_bytes();
    if b.len() >= a.sun_path.len() { return Err(bad("socket path too long")); }
    for (d, &s) in a.sun_path.iter_mut().zip(b) { *d = s as libc::c_char; }
    let len = std::mem::size_of::<libc::sa_family_t>() + b.len() + 1;
    Ok((a, len as libc::socklen_t))
}

/// A SOCK_SEQPACKET AF_UNIX socket.
pub struct Socket(OwnedFd);

impl Socket {
    fn new() -> io::Result<Socket> {
        let fd = cvt(unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) })?;
        Ok(Socket(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn connect(path: &str) -> io::Result<Socket> {
        let s = Socket::new()?;
        let (a, len) = sockaddr(path)?;
        cvt(unsafe { libc::connect(s.0.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) })?;
        Ok(s)
    }

    /// Listen at `path` (a stale socket file there is removed first).
    pub fn listen(path: &str) -> io::Result<Socket> {
        let s = Socket::new()?;
        let _ = std::fs::remove_file(path);
        let (a, len) = sockaddr(path)?;
        cvt(unsafe { libc::bind(s.0.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) })?;
        cvt(unsafe { libc::listen(s.0.as_raw_fd(), 16) })?;
        Ok(s)
    }

    /// A connected pair (tests, in-process clients).
    pub fn pair() -> io::Result<(Socket, Socket)> {
        let mut fds = [0; 2];
        cvt(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) })?;
        Ok(unsafe { (Socket(OwnedFd::from_raw_fd(fds[0])), Socket(OwnedFd::from_raw_fd(fds[1]))) })
    }

    pub fn accept(&self) -> io::Result<Socket> {
        let fd = cvt(unsafe { libc::accept4(self.0.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) })?;
        Ok(Socket(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Send one message, with `fds` as SCM_RIGHTS.
    pub fn send(&self, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
        assert!(fds.len() <= MAX_FDS);
        let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut _, iov_len: data.len() };
        let mut cbuf = [0u64; 8]; // aligned room for CMSG_SPACE(MAX_FDS * 4)
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let bytes = std::mem::size_of_val(fds) as u32;
            msg.msg_control = cbuf.as_mut_ptr() as *mut _;
            msg.msg_controllen = unsafe { libc::CMSG_SPACE(bytes) } as _;
            unsafe {
                let c = libc::CMSG_FIRSTHDR(&msg);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(bytes) as _;
                std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(c), bytes as usize);
            }
        }
        let n = unsafe { libc::sendmsg(self.0.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
        if n < 0 { return Err(io::Error::last_os_error()); }
        if n as usize != data.len() { return Err(bad("short send")); }
        Ok(())
    }

    /// Receive one message: (its length, the fds that came with it). Length 0: the
    /// other end closed.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut _, iov_len: buf.len() };
        let mut cbuf = [0u64; 8];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;
        let n = unsafe { libc::recvmsg(self.0.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 { return Err(io::Error::last_os_error()); }
        let mut fds = Vec::new();
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let n = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                    let p = libc::CMSG_DATA(c) as *const RawFd;
                    for i in 0..n { fds.push(OwnedFd::from_raw_fd(p.add(i).read_unaligned())); }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        if msg.msg_flags & libc::MSG_TRUNC != 0 { return Err(bad("message too long")); }
        Ok((n as usize, fds))
    }

    pub fn send_request(&self, r: &Request, fds: &[RawFd]) -> io::Result<()> { self.send(&r.encode(), fds) }
    pub fn send_event(&self, e: &Event) -> io::Result<()> { self.send(&e.encode(), &[]) }
    pub fn send_event_fds(&self, e: &Event, fds: &[RawFd]) -> io::Result<()> { self.send(&e.encode(), fds) }
}

/// A sealed-size memfd holding `data` (for clipboard text), rewound to the start.
pub fn memfd_with(name: &std::ffi::CStr, data: &[u8]) -> io::Result<OwnedFd> {
    use std::io::{Seek, Write};
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    f.write_all(data)?;
    f.seek(io::SeekFrom::Start(0))?;
    Ok(f.into())
}

/// Read `len` bytes from the start of a memfd (pread: its offset is shared with the
/// sender, so don't rely on it). At most `MAX_CLIPBOARD`.
pub fn read_memfd(fd: &OwnedFd, len: u32) -> io::Result<Vec<u8>> {
    if len > MAX_CLIPBOARD { return Err(bad("clipboard text too large")); }
    let mut v = vec![0u8; len as usize];
    let mut got = 0;
    while got < v.len() {
        let n = unsafe { libc::pread(fd.as_raw_fd(), v[got..].as_mut_ptr() as *mut _, v.len() - got, got as libc::off_t) };
        if n < 0 { return Err(io::Error::last_os_error()); }
        if n == 0 { return Err(bad("clipboard memfd shorter than its length")); }
        got += n as usize;
    }
    Ok(v)
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd { self.0.as_raw_fd() }
}

/// Wait until `fd` is readable, at most `ms` milliseconds (-1: forever).
pub fn wait_readable(fd: RawFd, ms: i32) -> io::Result<bool> {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        let r = unsafe { libc::poll(&mut p, 1, ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted { continue; }
            return Err(e);
        }
        return Ok(r > 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        let reqs = [
            Request::Hello { version: VERSION, name: "demo".into() },
            Request::CreateWindow { id: 7, width: 320, height: 200, title: "héllo".into() },
            Request::Attach { id: 7, width: 320, height: 200, stride: 1280 },
            Request::Commit { id: 7, x: -1, y: 2, w: 30, h: 40 },
            Request::Destroy { id: 7 },
            Request::SetClipboard { len: 12 },
            Request::GetClipboard { serial: 3 },
            Request::SetMode { id: 7, mode: MODE_FULLSCREEN },
        ];
        for r in reqs { assert_eq!(Request::decode(&r.encode()).unwrap(), r); }
        let evs = [
            Event::Welcome { version: 1, screen_width: 1920, screen_height: 1080 },
            Event::PointerMotion { id: 1, x: -5, y: 9 },
            Event::PointerButton { id: 1, button: BTN_LEFT, pressed: true },
            Event::Key { id: 1, code: 30, value: 1, mods: MOD_SHIFT, text: "A".into() },
            Event::Scroll { id: 1, delta: -2 },
            Event::Clipboard { serial: 3, len: 99 },
            Event::Configure { id: 1, width: 1920, height: 1080, state: STATE_FULLSCREEN },
        ];
        for e in evs { assert_eq!(Event::decode(&e.encode()).unwrap(), e); }
        assert!(Request::decode(&[1]).is_err());
        assert!(Event::decode(&[0xff, 0xff]).is_err());
    }

    #[test]
    fn socket_carries_messages_and_fds() {
        let path = format!("/tmp/gui-proto-test-{}", std::process::id());
        let l = Socket::listen(&path).unwrap();
        let c = Socket::connect(&path).unwrap();
        let s = l.accept().unwrap();
        let f = std::fs::File::open("/dev/null").unwrap();
        c.send_request(&Request::Destroy { id: 3 }, &[f.as_raw_fd()]).unwrap();
        c.send_request(&Request::Destroy { id: 4 }, &[]).unwrap();
        let mut buf = [0u8; MAX_MSG];
        let (n, fds) = s.recv(&mut buf).unwrap();
        assert_eq!(Request::decode(&buf[..n]).unwrap(), Request::Destroy { id: 3 });
        assert_eq!(fds.len(), 1);
        let (n, fds) = s.recv(&mut buf).unwrap();
        assert_eq!(Request::decode(&buf[..n]).unwrap(), Request::Destroy { id: 4 });
        assert!(fds.is_empty());
        drop(c);
        assert_eq!(s.recv(&mut buf).unwrap().0, 0);
        let _ = std::fs::remove_file(&path);
    }
}
