//! The Wayland wire format, server side.
//!
//! A message is two words, the object id and `size << 16 | opcode` (size in bytes,
//! header included), then the arguments, each padded to 4 bytes: int/uint/object/new_id
//! one word, fixed a 24.8 fraction, string a length (NUL included, 0 for null) then the
//! bytes, array a length then the bytes. File descriptors travel beside the bytes as
//! SCM_RIGHTS, in argument order, and are taken from a queue as the messages are read.
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};


pub static DEBUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn proto_err(m: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, m.into()) }

/// One client connection: bytes and fds in, messages out.
pub struct Conn {
    pub fd: OwnedFd,
    inbuf: Vec<u8>,
    infds: VecDeque<OwnedFd>,
    /// Messages not yet sent (the socket was full), with their fds.
    out: VecDeque<(Vec<u8>, Vec<OwnedFd>)>,
    /// How much of the front message has gone already.
    out_off: usize,
}

pub struct Msg {
    pub obj: u32,
    pub op: u16,
    pub body: Vec<u8>,
}

impl Conn {
    pub fn new(fd: OwnedFd) -> Conn {
        unsafe {
            let fl = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Conn { fd, inbuf: Vec::new(), infds: VecDeque::new(), out: VecDeque::new(), out_off: 0 }
    }

    pub fn raw(&self) -> RawFd { self.fd.as_raw_fd() }

    /// Read what is there. Ok(false): the client hung up.
    pub fn fill(&mut self) -> io::Result<bool> {
        let mut buf = [0u8; 16384];
        loop {
            let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut _, iov_len: buf.len() };
            let mut cbuf = [0u64; 32];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr() as *mut _;
            msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;
            let n = unsafe { libc::recvmsg(self.raw(), &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT) };
            if n < 0 {
                let e = io::Error::last_os_error();
                return match e.kind() {
                    io::ErrorKind::WouldBlock => Ok(true),
                    io::ErrorKind::Interrupted => continue,
                    _ => Err(e),
                };
            }
            unsafe {
                let mut c = libc::CMSG_FIRSTHDR(&msg);
                while !c.is_null() {
                    if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                        let k = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                        let p = libc::CMSG_DATA(c) as *const RawFd;
                        for i in 0..k { self.infds.push_back(OwnedFd::from_raw_fd(p.add(i).read_unaligned())); }
                    }
                    c = libc::CMSG_NXTHDR(&msg, c);
                }
            }
            if n == 0 { return Ok(false); }
            // Keep reading until EAGAIN: a read stops early where fds were attached.
            self.inbuf.extend_from_slice(&buf[..n as usize]);
        }
    }

    /// The next whole message, if one has arrived.
    pub fn next(&mut self) -> io::Result<Option<Msg>> {
        if self.inbuf.len() < 8 { return Ok(None); }
        let obj = u32::from_ne_bytes(self.inbuf[0..4].try_into().unwrap());
        let w = u32::from_ne_bytes(self.inbuf[4..8].try_into().unwrap());
        let size = (w >> 16) as usize;
        if size < 8 || size % 4 != 0 { return Err(proto_err("bad message size")); }
        if self.inbuf.len() < size { return Ok(None); }
        let body = self.inbuf[8..size].to_vec();
        self.inbuf.drain(..size);
        Ok(Some(Msg { obj, op: (w & 0xffff) as u16, body }))
    }

    pub fn take_fd(&mut self) -> io::Result<OwnedFd> { self.infds.pop_front().ok_or_else(|| proto_err("missing file descriptor")) }

    pub fn queue(&mut self, e: Ev) {
        let Ev { mut b, fds } = e;
        if DEBUG.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("wlbridge: <- {}.{} {:?}", u32::from_ne_bytes(b[0..4].try_into().unwrap()), u32::from_ne_bytes(b[4..8].try_into().unwrap()), &b[8..b.len().min(40)]);
        }
        let size = b.len() as u32;
        let w = u32::from_ne_bytes(b[4..8].try_into().unwrap()) | size << 16;
        b[4..8].copy_from_slice(&w.to_ne_bytes());
        self.out.push_back((b, fds));
    }

    pub fn wants_write(&self) -> bool { !self.out.is_empty() }

    /// Send what is queued, as far as the socket takes it.
    pub fn flush(&mut self) -> io::Result<()> {
        while let Some((data, fds)) = self.out.front() {
            // Batch messages without fds into one send.
            let mut chunk: Vec<u8>;
            let mut count = 1;
            let send_fds: Vec<RawFd> = if self.out_off == 0 { fds.iter().map(|f| f.as_raw_fd()).collect() } else { vec![] };
            let data_ref: &[u8] = if fds.is_empty() && self.out_off == 0 && self.out.len() > 1 {
                chunk = data.clone();
                for (d, f) in self.out.iter().skip(1) {
                    if !f.is_empty() || chunk.len() + d.len() > 32768 { break; }
                    chunk.extend_from_slice(d);
                    count += 1;
                }
                &chunk
            } else {
                &data[self.out_off..]
            };
            let mut iov = libc::iovec { iov_base: data_ref.as_ptr() as *mut _, iov_len: data_ref.len() };
            let mut cbuf = [0u64; 32];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if !send_fds.is_empty() {
                let bytes = (send_fds.len() * 4) as u32;
                msg.msg_control = cbuf.as_mut_ptr() as *mut _;
                msg.msg_controllen = unsafe { libc::CMSG_SPACE(bytes) } as _;
                unsafe {
                    let c = libc::CMSG_FIRSTHDR(&msg);
                    (*c).cmsg_level = libc::SOL_SOCKET;
                    (*c).cmsg_type = libc::SCM_RIGHTS;
                    (*c).cmsg_len = libc::CMSG_LEN(bytes) as _;
                    std::ptr::copy_nonoverlapping(send_fds.as_ptr() as *const u8, libc::CMSG_DATA(c), bytes as usize);
                }
            }
            let n = unsafe { libc::sendmsg(self.raw(), &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
            if n < 0 {
                let e = io::Error::last_os_error();
                return match e.kind() {
                    io::ErrorKind::WouldBlock => Ok(()),
                    io::ErrorKind::Interrupted => continue,
                    _ => Err(e),
                };
            }
            let mut n = n as usize;
            if count > 1 {
                // A batch: drop the whole messages it covered, keep the offset into the next.
                while n > 0 {
                    let len = self.out.front().unwrap().0.len();
                    if n >= len { self.out.pop_front(); n -= len; } else { self.out_off = n; n = 0; }
                }
            } else {
                // The fds went with the first bytes.
                if self.out_off == 0 { self.out.front_mut().unwrap().1.clear(); }
                self.out_off += n;
                if self.out_off >= self.out.front().unwrap().0.len() {
                    self.out.pop_front();
                    self.out_off = 0;
                }
            }
        }
        Ok(())
    }
}

/// Reads a request's arguments.
pub struct Args<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Args<'a> {
    pub fn new(b: &'a [u8]) -> Args<'a> { Args { b, p: 0 } }
    fn word(&mut self) -> io::Result<u32> {
        let s = self.b.get(self.p..self.p + 4).ok_or_else(|| proto_err("request too short"))?;
        self.p += 4;
        Ok(u32::from_ne_bytes(s.try_into().unwrap()))
    }
    pub fn u(&mut self) -> io::Result<u32> { self.word() }
    pub fn i(&mut self) -> io::Result<i32> { self.word().map(|w| w as i32) }
    #[cfg(test)]
    pub fn fixed(&mut self) -> io::Result<f64> { self.i().map(|v| v as f64 / 256.0) }
    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.word()? as usize;
        let s = self.b.get(self.p..self.p + n).ok_or_else(|| proto_err("array too long"))?;
        self.p += (n + 3) & !3;
        Ok(s)
    }
    pub fn s_opt(&mut self) -> io::Result<Option<String>> {
        let b = self.bytes()?;
        if b.is_empty() { return Ok(None); }
        let b = &b[..b.len() - 1]; // the NUL
        Ok(Some(String::from_utf8_lossy(b).into_owned()))
    }
    pub fn s(&mut self) -> io::Result<String> { self.s_opt()?.ok_or_else(|| proto_err("null string")) }
}

/// An event being built.
pub struct Ev {
    b: Vec<u8>,
    fds: Vec<OwnedFd>,
}

impl Ev {
    pub fn new(obj: u32, op: u16) -> Ev {
        let mut b = Vec::with_capacity(32);
        b.extend_from_slice(&obj.to_ne_bytes());
        b.extend_from_slice(&(op as u32).to_ne_bytes());
        Ev { b, fds: Vec::new() }
    }
    pub fn u(mut self, v: u32) -> Ev { self.b.extend_from_slice(&v.to_ne_bytes()); self }
    pub fn i(self, v: i32) -> Ev { self.u(v as u32) }
    pub fn fixed(self, v: f64) -> Ev { self.i((v * 256.0).round() as i32) }
    pub fn arr(mut self, d: &[u8]) -> Ev {
        self.b.extend_from_slice(&(d.len() as u32).to_ne_bytes());
        self.b.extend_from_slice(d);
        while self.b.len() % 4 != 0 { self.b.push(0); }
        self
    }
    pub fn s(mut self, s: &str) -> Ev {
        self.b.extend_from_slice(&(s.len() as u32 + 1).to_ne_bytes());
        self.b.extend_from_slice(s.as_bytes());
        self.b.push(0);
        while self.b.len() % 4 != 0 { self.b.push(0); }
        self
    }
    pub fn fd(mut self, f: OwnedFd) -> Ev { self.fds.push(f); self }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let (a, b) = {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) }, 0);
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        };
        let mut tx = Conn::new(a);
        let mut rx = Conn::new(b);
        let memfd = proto::memfd_with(c"t", b"hi").unwrap();
        tx.queue(Ev::new(5, 3).u(7).s("hello").arr(&[1, 2, 3]).fd(memfd));
        tx.queue(Ev::new(6, 1).i(-2).fixed(1.5));
        tx.flush().unwrap();
        assert!(rx.fill().unwrap());
        let m = rx.next().unwrap().unwrap();
        assert_eq!((m.obj, m.op), (5, 3));
        let mut a = Args::new(&m.body);
        assert_eq!(a.u().unwrap(), 7);
        assert_eq!(a.s().unwrap(), "hello");
        assert_eq!(a.bytes().unwrap(), &[1, 2, 3]);
        rx.take_fd().unwrap();
        let m = rx.next().unwrap().unwrap();
        let mut a = Args::new(&m.body);
        assert_eq!(a.i().unwrap(), -2);
        assert_eq!(a.fixed().unwrap(), 1.5);
        assert!(rx.next().unwrap().is_none());
    }
}
