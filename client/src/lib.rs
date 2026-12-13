//! What apps use: connect to the compositor, make windows, draw into them, get events.
//!
//! ```no_run
//! let mut conn = client::Connection::connect("hello")?;
//! let mut win = conn.create_window("Hello", 300, 200)?;
//! let all = win.bounds();
//! win.canvas().fill(all, client::gfx::rgb(40, 40, 60));
//! win.commit(&conn, all)?;
//! loop {
//!     match conn.next_event()? {
//!         client::Event::CloseRequest { .. } => break,
//!         _ => {}
//!     }
//! }
//! # Ok::<(), std::io::Error>(())
//! ```
pub use gfx;
pub use gfx::{rgb, Canvas, Color, Rect};
pub use proto;
pub use proto::Event;
use proto::{Request, Socket};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub mod ui;

pub struct Connection {
    sock: Socket,
    queue: VecDeque<Event>,
    pub screen_width: u32,
    pub screen_height: u32,
    next_id: u32,
    next_serial: u32,
}

impl Connection {
    /// Connect to the compositor at `proto::socket_path()` and say hello.
    pub fn connect(name: &str) -> io::Result<Connection> {
        let sock = Socket::connect(&proto::socket_path())?;
        sock.send_request(&Request::Hello { version: proto::VERSION, name: name.into() }, &[])?;
        let mut c = Connection { sock, queue: VecDeque::new(), screen_width: 0, screen_height: 0, next_id: 1, next_serial: 1 };
        match c.read()? {
            Event::Welcome { screen_width, screen_height, .. } => {
                c.screen_width = screen_width;
                c.screen_height = screen_height;
            }
            e => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("expected Welcome, got {:?}", e))),
        }
        Ok(c)
    }

    /// The socket, for an app's own poll loop.
    pub fn fd(&self) -> RawFd { self.sock.as_raw_fd() }

    fn send(&self, r: &Request, fds: &[RawFd]) -> io::Result<()> { self.sock.send_request(r, fds) }

    fn read(&mut self) -> io::Result<Event> { self.read_fds().map(|(e, _)| e) }

    fn read_fds(&mut self) -> io::Result<(Event, Vec<OwnedFd>)> {
        let mut buf = [0u8; proto::MAX_MSG];
        let (n, fds) = self.sock.recv(&mut buf)?;
        if n == 0 { return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "compositor went away")); }
        Ok((Event::decode(&buf[..n])?, fds))
    }

    /// Put `text` on the clipboard.
    pub fn set_clipboard(&self, text: &str) -> io::Result<()> {
        let fd = proto::memfd_with(c"gui-clipboard", text.as_bytes())?;
        self.send(&Request::SetClipboard { len: text.len() as u32 }, &[fd.as_raw_fd()])
    }

    /// The clipboard text (waits for the answer; other events are kept for later).
    pub fn get_clipboard(&mut self) -> io::Result<String> {
        let serial = self.next_serial;
        self.next_serial += 1;
        self.send(&Request::GetClipboard { serial }, &[])?;
        loop {
            match self.read_fds()? {
                (Event::Clipboard { serial: s, len }, fds) if s == serial => {
                    if len == 0 { return Ok(String::new()); }
                    let fd = fds.first().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "clipboard without its fd"))?;
                    return String::from_utf8(proto::read_memfd(fd, len)?).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "clipboard not UTF-8"));
                }
                (Event::Clipboard { .. }, _) => {} // an older answer nobody waits for
                (e, _) => self.queue.push_back(e),
            }
        }
    }

    /// The next event, waiting for it.
    pub fn next_event(&mut self) -> io::Result<Event> {
        if let Some(e) = self.queue.pop_front() { return Ok(e); }
        self.read()
    }

    /// The next event if one comes within `ms` milliseconds (0: only if one is there).
    pub fn wait_event(&mut self, ms: i32) -> io::Result<Option<Event>> {
        if let Some(e) = self.queue.pop_front() { return Ok(Some(e)); }
        if !proto::wait_readable(self.fd(), ms)? { return Ok(None); }
        self.read().map(Some)
    }

    pub fn create_window(&mut self, title: &str, width: u32, height: u32) -> io::Result<Window> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&Request::CreateWindow { id, width, height, title: title.into() }, &[])?;
        let buf = ShmBuffer::new(width, height)?;
        self.send(&Request::Attach { id, width, height, stride: buf.stride * 4 }, &[buf.fd.as_raw_fd()])?;
        Ok(Window { id, buf, waiting: false })
    }
}

/// Pixels shared with the compositor: a memfd mapped MAP_SHARED.
struct ShmBuffer {
    fd: OwnedFd,
    ptr: *mut u32,
    width: u32,
    height: u32,
    /// Pixels per row.
    stride: u32,
}

impl ShmBuffer {
    fn new(width: u32, height: u32) -> io::Result<ShmBuffer> {
        let (width, height) = (width.max(1), height.max(1));
        let stride = width;
        let len = stride as usize * height as usize * 4;
        let fd = unsafe { libc::memfd_create(c"gui-buffer".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 { return Err(io::Error::last_os_error()); }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { return Err(io::Error::last_os_error()); }
        Ok(ShmBuffer { fd, ptr: p as *mut u32, width, height, stride })
    }
    fn len(&self) -> usize { self.stride as usize * self.height as usize }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) { unsafe { libc::munmap(self.ptr as *mut _, self.len() * 4) }; }
}

pub struct Window {
    pub id: u32,
    buf: ShmBuffer,
    waiting: bool,
}

impl Window {
    pub fn width(&self) -> i32 { self.buf.width as i32 }
    pub fn height(&self) -> i32 { self.buf.height as i32 }
    pub fn bounds(&self) -> Rect { Rect::new(0, 0, self.width(), self.height()) }

    /// Draw into the window's buffer (it shows after `commit`).
    pub fn canvas(&mut self) -> Canvas<'_> {
        let px = unsafe { std::slice::from_raw_parts_mut(self.buf.ptr, self.buf.len()) };
        Canvas::new(px, self.width(), self.height(), self.buf.stride as usize)
    }

    /// Show what changed in `damage`.
    pub fn commit(&mut self, conn: &Connection, damage: Rect) -> io::Result<()> {
        self.waiting = true;
        conn.send(&Request::Commit { id: self.id, x: damage.x, y: damage.y, w: damage.w, h: damage.h }, &[])
    }

    /// A commit is still being taken (no FrameDone yet): drawing now may tear.
    pub fn waiting(&self) -> bool { self.waiting }

    /// Let the window see an event (FrameDone clears `waiting`). Returns whether the
    /// event was for this window.
    pub fn handle(&mut self, e: &Event) -> bool {
        if let Event::FrameDone { id } = e {
            if *id == self.id { self.waiting = false; }
        }
        event_window(e) == Some(self.id)
    }

    /// New size: a new buffer (contents undefined: redraw and commit everything).
    pub fn resize(&mut self, conn: &Connection, width: u32, height: u32) -> io::Result<()> {
        self.buf = ShmBuffer::new(width, height)?;
        conn.send(&Request::Attach { id: self.id, width: self.buf.width, height: self.buf.height, stride: self.buf.stride * 4 }, &[self.buf.fd.as_raw_fd()])
    }

    /// If `e` is the compositor asking this window for a new size, take it (a new
    /// buffer) and return true: the app then redraws everything and commits it.
    pub fn configure(&mut self, conn: &Connection, e: &Event) -> io::Result<bool> {
        match *e {
            Event::Configure { id, width, height, .. } if id == self.id => {
                if (width as i32, height as i32) != (self.width(), self.height()) { self.resize(conn, width, height)?; }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn set_title(&self, conn: &Connection, title: &str) -> io::Result<()> {
        conn.send(&Request::SetTitle { id: self.id, title: title.into() }, &[])
    }

    /// Ask for a window mode (proto::MODE_*).
    pub fn set_mode(&self, conn: &Connection, mode: u32) -> io::Result<()> {
        conn.send(&Request::SetMode { id: self.id, mode }, &[])
    }

    pub fn destroy(self, conn: &Connection) -> io::Result<()> { conn.send(&Request::Destroy { id: self.id }, &[]) }
}

/// The window an event is about (None for Welcome).
pub fn event_window(e: &Event) -> Option<u32> {
    use Event::*;
    match e {
        Welcome { .. } | Clipboard { .. } => None,
        Configure { id, .. } | FrameDone { id } | PointerMotion { id, .. } | PointerButton { id, .. } | PointerLeave { id }
        | Scroll { id, .. } | Key { id, .. } | Focus { id, .. } | CloseRequest { id } => Some(*id),
    }
}
