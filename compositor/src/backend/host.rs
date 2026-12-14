//! Development backend: the compositor's screen is a window on the host's desktop
//! (winit + softbuffer). The compositor loop runs on its own thread; winit owns the
//! main thread. Input crosses over a channel plus a pipe (so the loop's poll wakes up);
//! frames cross in a shared buffer, with a winit user event asking for a redraw.
use super::Backend;
use crate::comp::Input;
use gfx::Rect;
use std::num::NonZeroU32;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{Window, WindowId};

pub struct Host {
    width: i32,
    height: i32,
    rx: Receiver<Input>,
    wake_r: RawFd,
    frame: Arc<Mutex<Vec<u32>>>,
    proxy: EventLoopProxy<()>,
}

impl Backend for Host {
    fn size(&self) -> (i32, i32) { (self.width, self.height) }
    fn present(&mut self, frame: &[u32], _damage: &[Rect]) {
        self.frame.lock().unwrap().copy_from_slice(frame);
        let _ = self.proxy.send_event(());
    }
    fn fds(&self) -> Vec<RawFd> { vec![self.wake_r] }
    fn input(&mut self, out: &mut Vec<Input>) {
        let mut b = [0u8; 256];
        while unsafe { libc::read(self.wake_r, b.as_mut_ptr() as *mut _, b.len()) } > 0 {}
        out.extend(self.rx.try_iter());
    }
}

struct App {
    width: u32,
    height: u32,
    tx: Sender<Input>,
    wake_w: RawFd,
    frame: Arc<Mutex<Vec<u32>>>,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
}

impl App {
    fn send(&self, i: Input) {
        let _ = self.tx.send(i);
        unsafe { libc::write(self.wake_w, b"x".as_ptr() as *const _, 1) };
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() { return; }
        let attrs = Window::default_attributes()
            .with_title("kellos-gui compositor")
            .with_inner_size(winit::dpi::PhysicalSize::new(self.width, self.height))
            .with_resizable(false);
        let w = Rc::new(el.create_window(attrs).expect("create window"));
        w.set_cursor_visible(false);
        let ctx = softbuffer::Context::new(w.clone()).expect("softbuffer context");
        let mut s = softbuffer::Surface::new(&ctx, w.clone()).expect("softbuffer surface");
        s.resize(NonZeroU32::new(self.width).unwrap(), NonZeroU32::new(self.height).unwrap()).unwrap();
        self.window = Some(w);
        self.surface = Some(s);
    }

    fn user_event(&mut self, _el: &ActiveEventLoop, _e: ()) {
        if let Some(w) = &self.window { w.request_redraw(); }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, e: WindowEvent) {
        match e {
            WindowEvent::CloseRequested => { self.send(Input::Quit); el.exit(); }
            WindowEvent::RedrawRequested => {
                let Some(s) = self.surface.as_mut() else { return };
                let mut b = s.buffer_mut().unwrap();
                let f = self.frame.lock().unwrap();
                let n = b.len().min(f.len());
                b[..n].copy_from_slice(&f[..n]);
                drop(f);
                let _ = b.present();
            }
            WindowEvent::CursorMoved { position, .. } => self.send(Input::MoveTo { x: position.x as i32, y: position.y as i32 }),
            WindowEvent::MouseInput { state, button, .. } => {
                let code = match button { MouseButton::Left => proto::BTN_LEFT, MouseButton::Right => proto::BTN_RIGHT, MouseButton::Middle => proto::BTN_MIDDLE,
                    MouseButton::Back => proto::BTN_SIDE, MouseButton::Forward => proto::BTN_EXTRA, _ => return };
                self.send(Input::Button { code, pressed: state == ElementState::Pressed });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let d = match delta { MouseScrollDelta::LineDelta(_, y) => y.round() as i32, MouseScrollDelta::PixelDelta(p) => (p.y / 40.0).round() as i32 };
                if d != 0 { self.send(Input::Scroll { delta: d }); }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // On Linux, winit's scancode is the evdev key code.
                if let PhysicalKey::Code(_) = event.physical_key {
                    if let Some(code) = event.physical_key.to_scancode() {
                        let value = if event.state == ElementState::Released { 0 } else if event.repeat { 2 } else { 1 };
                        self.send(Input::Key { code, value });
                    }
                }
            }
            _ => {}
        }
    }
}

/// Run the compositor with a host window: `run` gets the backend on another thread.
pub fn main(width: i32, height: i32, run: impl FnOnce(Box<dyn Backend + Send>) + Send + 'static) {
    let el = EventLoop::<()>::with_user_event().build().expect("winit event loop");
    let (tx, rx) = channel();
    let mut p = [0i32; 2];
    unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    let frame = Arc::new(Mutex::new(vec![0u32; width as usize * height as usize]));
    let host = Host { width, height, rx, wake_r: p[0], frame: frame.clone(), proxy: el.create_proxy() };
    let proxy = el.create_proxy();
    std::thread::spawn(move || {
        run(Box::new(host));
        // The compositor quit: close the window too.
        let _ = proxy.send_event(());
        std::process::exit(0);
    });
    let mut app = App { width: width as u32, height: height as u32, tx, wake_w: p[1], frame, window: None, surface: None };
    el.run_app(&mut app).expect("winit");
}
