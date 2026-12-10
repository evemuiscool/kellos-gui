//! The Linux way without a GPU driver: /dev/fb0 for the screen, /dev/input/event* for
//! mice and keyboards. Works on rust-os (its boot framebuffer, in QEMU and on bare
//! metal) and on Linux from a text console.
//!
//! The console is switched to graphics mode (KDSETMODE on /dev/tty0) so it stops
//! drawing over us, and every input device is grabbed (EVIOCGRAB) so keys don't also
//! go to the shell underneath. Both are undone on exit, and by the panic hook.
//! /dev/input is rescanned every 2 s for devices plugged in later.
use super::Backend;
use crate::comp::Input;
use gfx::Rect;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;
const KDSETMODE: libc::c_ulong = 0x4B3A;
const KD_TEXT: libc::c_ulong = 0;
const KD_GRAPHICS: libc::c_ulong = 1;
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;
const BTN_MISC: u16 = 0x100;
const BTN_JOYSTICK: u16 = 0x120;

fn u32_at(b: &[u8], off: usize) -> u32 { u32::from_le_bytes(b[off..off + 4].try_into().unwrap()) }

struct Evdev { path: String, file: File, dx: i32, dy: i32, wheel: i32 }

pub struct Fb {
    _file: File,
    map: *mut u8,
    map_len: usize,
    width: i32,
    height: i32,
    line: usize,
    bpp: u32,
    /// Bit offsets of red, green, blue.
    rgb: (u32, u32, u32),
    inputs: Vec<Evdev>,
    last_scan: Instant,
}

static TTY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Put the console back in text mode (on exit and from the panic hook).
pub fn restore_console() {
    let fd = TTY_FD.swap(-1, std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 { unsafe { libc::ioctl(fd, KDSETMODE as _, KD_TEXT) }; }
}

impl Fb {
    pub fn open(dev: &str) -> io::Result<Fb> {
        let file = OpenOptions::new().read(true).write(true).open(dev)?;
        let (mut var, mut fix) = ([0u8; 160], [0u8; 80]);
        if unsafe { libc::ioctl(file.as_raw_fd(), FBIOGET_VSCREENINFO as _, var.as_mut_ptr()) } < 0
            || unsafe { libc::ioctl(file.as_raw_fd(), FBIOGET_FSCREENINFO as _, fix.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // fb_var_screeninfo: xres 0, yres 4, bits_per_pixel 24, red/green/blue offsets
        // 32/44/56. fb_fix_screeninfo: smem_len 24, line_length 48.
        let (width, height, bpp) = (u32_at(&var, 0) as i32, u32_at(&var, 4) as i32, u32_at(&var, 24));
        let rgb = (u32_at(&var, 32), u32_at(&var, 44), u32_at(&var, 56));
        let (smem_len, line) = (u32_at(&fix, 24) as usize, u32_at(&fix, 48) as usize);
        if ![16, 24, 32].contains(&bpp) { return Err(io::Error::other(format!("{} bits per pixel not supported", bpp))); }
        let map_len = if smem_len > 0 { smem_len } else { line * height as usize };
        let map = unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        if map == libc::MAP_FAILED { return Err(io::Error::last_os_error()); }
        // Graphics mode: the console stops drawing (best effort: not every system has it).
        if let Ok(tty) = OpenOptions::new().read(true).write(true).open("/dev/tty0") {
            if unsafe { libc::ioctl(tty.as_raw_fd(), KDSETMODE as _, KD_GRAPHICS) } == 0 {
                use std::os::fd::IntoRawFd;
                TTY_FD.store(tty.into_raw_fd(), std::sync::atomic::Ordering::SeqCst);
            }
        }
        eprintln!("compositor: {} {}x{} {} bpp, rgb offsets {:?}", dev, width, height, bpp, rgb);
        let mut fb = Fb { _file: file, map: map as *mut u8, map_len, width, height, line, bpp, rgb, inputs: Vec::new(), last_scan: Instant::now() };
        fb.scan();
        Ok(fb)
    }

    /// Open (and grab) input devices not opened yet.
    fn scan(&mut self) {
        self.last_scan = Instant::now();
        let Ok(dir) = std::fs::read_dir("/dev/input") else { return };
        let mut paths: Vec<String> = dir.flatten().map(|e| e.path().to_string_lossy().into_owned())
            .filter(|p| p.rsplit('/').next().is_some_and(|n| n.starts_with("event"))).collect();
        paths.sort();
        for path in paths {
            if self.inputs.iter().any(|d| d.path == path) { continue; }
            let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) else { continue };
            unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB as _, 1 as libc::c_ulong) };
            eprintln!("compositor: input {}", path);
            self.inputs.push(Evdev { path, file, dx: 0, dy: 0, wheel: 0 });
        }
    }

    fn put(&self, frame: &[u32], r: Rect) {
        let w = self.width as usize;
        for y in r.y..r.bottom() {
            let src = &frame[y as usize * w + r.x as usize..y as usize * w + r.right() as usize];
            let row = unsafe { self.map.add(y as usize * self.line) };
            match self.bpp {
                32 if self.rgb == (16, 8, 0) => unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), (row as *mut u32).add(r.x as usize), src.len());
                },
                32 => {
                    let (ro, go, bo) = self.rgb;
                    let d = unsafe { (row as *mut u32).add(r.x as usize) };
                    for (i, &p) in src.iter().enumerate() {
                        let v = (p >> 16 & 0xFF) << ro | (p >> 8 & 0xFF) << go | (p & 0xFF) << bo;
                        unsafe { d.add(i).write_volatile(v) };
                    }
                }
                24 => {
                    let d = unsafe { row.add(r.x as usize * 3) };
                    for (i, &p) in src.iter().enumerate() {
                        let (ro, go, bo) = self.rgb;
                        let v = (p >> 16 & 0xFF) << ro | (p >> 8 & 0xFF) << go | (p & 0xFF) << bo;
                        unsafe { for k in 0..3 { d.add(i * 3 + k).write_volatile((v >> (8 * k)) as u8) } }
                    }
                }
                _ => {
                    let d = unsafe { (row as *mut u16).add(r.x as usize) };
                    for (i, &p) in src.iter().enumerate() {
                        let v = ((p >> 19 & 0x1F) << 11 | (p >> 10 & 0x3F) << 5 | (p >> 3 & 0x1F)) as u16;
                        unsafe { d.add(i).write_volatile(v) };
                    }
                }
            }
        }
    }
}

impl Drop for Fb {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.map as *mut _, self.map_len) };
        restore_console();
    }
}

impl Backend for Fb {
    fn size(&self) -> (i32, i32) { (self.width, self.height) }

    fn present(&mut self, frame: &[u32], damage: &[Rect]) {
        for r in damage { self.put(frame, *r); }
    }

    fn fds(&self) -> Vec<RawFd> { self.inputs.iter().map(|d| d.file.as_raw_fd()).collect() }

    fn input(&mut self, out: &mut Vec<Input>) {
        if self.last_scan.elapsed() >= Duration::from_secs(2) { self.scan(); }
        let mut gone = Vec::new();
        for (i, d) in self.inputs.iter_mut().enumerate() {
            let mut buf = [0u8; 24 * 64];
            loop {
                match d.file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for e in buf[..n].chunks_exact(24) {
                            let ty = u16::from_le_bytes([e[16], e[17]]);
                            let code = u16::from_le_bytes([e[18], e[19]]);
                            let value = i32::from_le_bytes([e[20], e[21], e[22], e[23]]);
                            match (ty, code) {
                                (EV_REL, REL_X) => d.dx += value,
                                (EV_REL, REL_Y) => d.dy += value,
                                (EV_REL, REL_WHEEL) => d.wheel += value,
                                (EV_KEY, c) if (BTN_MISC..BTN_JOYSTICK).contains(&c) => out.push(Input::Button { code: c as u32, pressed: value != 0 }),
                                (EV_KEY, c) => out.push(Input::Key { code: c as u32, value: value as u32 }),
                                (EV_SYN, _) => {
                                    if d.dx != 0 || d.dy != 0 { out.push(Input::Motion { dx: d.dx, dy: d.dy }); }
                                    if d.wheel != 0 { out.push(Input::Scroll { delta: d.wheel }); }
                                    (d.dx, d.dy, d.wheel) = (0, 0, 0);
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => break,
                    Err(_) => { gone.push(i); break; } // unplugged (ENODEV)
                }
            }
        }
        for i in gone.into_iter().rev() {
            eprintln!("compositor: input {} gone", self.inputs[i].path);
            self.inputs.remove(i);
        }
    }

    fn timeout(&self) -> Option<Duration> { Some(Duration::from_secs(2).saturating_sub(self.last_scan.elapsed())) }
}
