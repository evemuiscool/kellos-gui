//! The text console: switched to graphics mode (KDSETMODE on /dev/tty0) while a
//! backend owns the screen, so it stops drawing over us; switched back on exit and from
//! the panic hook. Best effort: not every system has it.
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::sync::atomic::{AtomicI32, Ordering};

const KDSETMODE: libc::c_ulong = 0x4B3A;
const KD_TEXT: libc::c_ulong = 0;
const KD_GRAPHICS: libc::c_ulong = 1;

static TTY_FD: AtomicI32 = AtomicI32::new(-1);

pub fn graphics() {
    if TTY_FD.load(Ordering::SeqCst) >= 0 { return; }
    if let Ok(tty) = OpenOptions::new().read(true).write(true).open("/dev/tty0") {
        if unsafe { libc::ioctl(tty.as_raw_fd(), KDSETMODE as _, KD_GRAPHICS) } == 0 {
            TTY_FD.store(tty.into_raw_fd(), Ordering::SeqCst);
        }
    }
}

/// Put the console back in text mode.
pub fn restore() {
    let fd = TTY_FD.swap(-1, Ordering::SeqCst);
    if fd >= 0 { unsafe { libc::ioctl(fd, KDSETMODE as _, KD_TEXT); libc::close(fd); } }
}
