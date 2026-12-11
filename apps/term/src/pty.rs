//! A pseudo-terminal with a program on it.
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

const TIOCGPTN: libc::c_ulong = 0x8004_5430;
const TIOCSPTLCK: libc::c_ulong = 0x4004_5431;

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> { if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) } }

pub struct Pty {
    pub master: OwnedFd,
    pub child: Child,
}

impl Pty {
    /// Open a pty pair (straight ioctls: glibc's ptsname wants devpts details) and
    /// start `argv` on the slave as a session leader with it as controlling terminal.
    pub fn spawn(argv: &[String], cols: u16, rows: u16) -> io::Result<Pty> {
        let m = cvt(unsafe { libc::open(c"/dev/ptmx".as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) })?;
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        let mut n: libc::c_uint = 0;
        cvt(unsafe { libc::ioctl(m, TIOCGPTN as _, &mut n) })?;
        let unlock: libc::c_int = 0;
        cvt(unsafe { libc::ioctl(m, TIOCSPTLCK as _, &unlock) })?;
        let name = std::ffi::CString::new(format!("/dev/pts/{}", n)).unwrap();
        let s = cvt(unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) })?;
        let slave = unsafe { OwnedFd::from_raw_fd(s) };
        let pty_size = |fd: RawFd| set_size(fd, cols, rows);
        pty_size(m)?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // In the child, after stdio is on the slave: a new session, the slave its
        // controlling terminal.
        unsafe {
            cmd.pre_exec(|| {
                cvt(libc::setsid())?;
                cvt(libc::ioctl(0, libc::TIOCSCTTY as _, 0))?;
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        // Non-blocking: the event loop reads what is there.
        unsafe {
            let fl = libc::fcntl(m, libc::F_GETFL);
            libc::fcntl(m, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Ok(Pty { master, child })
    }

    pub fn fd(&self) -> RawFd { self.master.as_raw_fd() }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> { set_size(self.fd(), cols, rows) }

    /// Read what is there: Ok(0) none now, Err when the program has gone (EIO).
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.fd(), buf.as_mut_ptr() as *mut _, buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return match e.kind() { io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(0), _ => Err(e) };
        }
        if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pty closed")); }
        Ok(n as usize)
    }

    /// Write all of `data` (the keyboard), waiting for room if the program is slow.
    pub fn write(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = unsafe { libc::write(self.fd(), data.as_ptr() as *const _, data.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => {
                        let mut p = libc::pollfd { fd: self.fd(), events: libc::POLLOUT, revents: 0 };
                        unsafe { libc::poll(&mut p, 1, 100) };
                        continue;
                    }
                    _ => return Err(e),
                }
            }
            data = &data[n as usize..];
        }
        Ok(())
    }
}

fn set_size(fd: RawFd, cols: u16, rows: u16) -> io::Result<()> {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    cvt(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) }).map(|_| ())
}
