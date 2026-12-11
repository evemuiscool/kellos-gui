//! The Linux way without a GPU driver: /dev/fb0 for the screen (rust-os's boot
//! framebuffer, in QEMU and on bare metal, or Linux from a text console), evdev for
//! input (evdev.rs). The console goes to graphics mode while we run (console.rs).
use super::{console, evdev::Inputs, Backend};
use crate::comp::Input;
use gfx::Rect;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;

fn u32_at(b: &[u8], off: usize) -> u32 { u32::from_le_bytes(b[off..off + 4].try_into().unwrap()) }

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
    inputs: Inputs,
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
        console::graphics();
        eprintln!("compositor: {} {}x{} {} bpp, rgb offsets {:?}", dev, width, height, bpp, rgb);
        let fb = Fb { _file: file, map: map as *mut u8, map_len, width, height, line, bpp, rgb, inputs: Inputs::open() };
        Ok(fb)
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
        console::restore();
    }
}

impl Backend for Fb {
    fn size(&self) -> (i32, i32) { (self.width, self.height) }

    fn present(&mut self, frame: &[u32], damage: &[Rect]) {
        for r in damage { self.put(frame, *r); }
    }

    fn fds(&self) -> Vec<RawFd> { self.inputs.fds() }
    fn input(&mut self, out: &mut Vec<Input>) { self.inputs.input(out) }
    fn timeout(&self) -> Option<Duration> { self.inputs.timeout() }
}
