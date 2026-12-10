//! No screen, no input devices: for scripts and screenshots.
use super::Backend;
use crate::comp::Input;
use gfx::Rect;
use std::os::fd::RawFd;

pub struct Headless { pub width: i32, pub height: i32 }

impl Backend for Headless {
    fn size(&self) -> (i32, i32) { (self.width, self.height) }
    fn present(&mut self, _frame: &[u32], _damage: &[Rect]) {}
    fn fds(&self) -> Vec<RawFd> { Vec::new() }
    fn input(&mut self, _out: &mut Vec<Input>) {}
}
