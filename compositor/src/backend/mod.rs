//! Where frames go and input comes from.
use crate::comp::{Input, Scene};
use gfx::Rect;
use std::os::fd::RawFd;
use std::time::Duration;

pub mod console;
pub mod evdev;
pub mod fb;
pub mod vk;
pub mod headless;
#[cfg(feature = "host")]
pub mod host;

pub trait Backend {
    /// Screen size in pixels.
    fn size(&self) -> (i32, i32);
    /// Show `frame` (size() pixels, 0x00RRGGBB, no padding); only `damage` changed.
    fn present(&mut self, frame: &[u32], damage: &[Rect]);
    /// The backend composites itself (a GPU): it gets present_scene, not present.
    fn composites(&self) -> bool { false }
    /// Show `scene` (only when composites()).
    fn present_scene(&mut self, _scene: &Scene) {}
    /// Descriptors to poll for input.
    fn fds(&self) -> Vec<RawFd>;
    /// Called after every poll: take whatever input is there.
    fn input(&mut self, out: &mut Vec<Input>);
    /// Wake up after this long even with nothing to read (device rescans and such).
    fn timeout(&self) -> Option<Duration> { None }
}
