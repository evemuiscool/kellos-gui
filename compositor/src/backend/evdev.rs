//! Mice and keyboards: every /dev/input/event* device, grabbed (EVIOCGRAB) so keys
//! don't also go to the shell underneath, rescanned every 2 s for devices plugged in
//! later. Shared by the backends that own the real screen (fb, vk).
use crate::comp::Input;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;
const BTN_MISC: u16 = 0x100;
const BTN_JOYSTICK: u16 = 0x120;

struct Device { path: String, file: File, dx: i32, dy: i32, wheel: i32 }

pub struct Inputs { devices: Vec<Device>, last_scan: Instant }

impl Inputs {
    pub fn open() -> Inputs {
        let mut i = Inputs { devices: Vec::new(), last_scan: Instant::now() };
        i.scan();
        i
    }

    /// Open (and grab) input devices not opened yet.
    fn scan(&mut self) {
        self.last_scan = Instant::now();
        let Ok(dir) = std::fs::read_dir("/dev/input") else { return };
        let mut paths: Vec<String> = dir.flatten().map(|e| e.path().to_string_lossy().into_owned())
            .filter(|p| p.rsplit('/').next().is_some_and(|n| n.starts_with("event"))).collect();
        paths.sort();
        for path in paths {
            if self.devices.iter().any(|d| d.path == path) { continue; }
            let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) else { continue };
            unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB as _, 1 as libc::c_ulong) };
            eprintln!("compositor: input {}", path);
            self.devices.push(Device { path, file, dx: 0, dy: 0, wheel: 0 });
        }
    }

    pub fn fds(&self) -> Vec<RawFd> { self.devices.iter().map(|d| d.file.as_raw_fd()).collect() }

    pub fn timeout(&self) -> Option<Duration> { Some(Duration::from_secs(2).saturating_sub(self.last_scan.elapsed())) }

    pub fn input(&mut self, out: &mut Vec<Input>) {
        if self.last_scan.elapsed() >= Duration::from_secs(2) { self.scan(); }
        let mut gone = Vec::new();
        for (i, d) in self.devices.iter_mut().enumerate() {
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
            eprintln!("compositor: input {} gone", self.devices[i].path);
            self.devices.remove(i);
        }
    }
}
