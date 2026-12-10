//! Scripted input, for tests and demos (`--script FILE`). One command per line; `#`
//! starts a comment.
//!
//!   sleep MS                wait
//!   wait_windows N          wait (up to 10 s) until N windows are on screen
//!   move X Y                pointer to (X, Y)
//!   rmove DX DY             relative motion
//!   down|up [left|right|middle]   a button (default left)
//!   click [left|right|middle]
//!   scroll N                N notches (+ up)
//!   key CODE                press and release an evdev key code
//!   chord CODE CODE...      press them in order, release in reverse (e.g. 29 56 14)
//!   type TEXT               type the text (US layout)
//!   spawn PROGRAM ARGS...   start a client
//!   screenshot FILE         save the screen as a PPM
//!   echo TEXT               print to stderr
//!   quit
use crate::comp::{Comp, Input};
use crate::keymap;
use std::time::{Duration, Instant};

pub enum Action {
    Input(Input),
    Spawn(Vec<String>),
    Screenshot(String),
}

pub struct Script {
    lines: Vec<String>,
    pos: usize,
    wake: Option<Instant>,
    /// Inputs are paced: nothing more before this.
    next: Option<Instant>,
}

fn button(w: Option<&str>) -> u32 {
    match w { Some("right") => proto::BTN_RIGHT, Some("middle") => proto::BTN_MIDDLE, _ => proto::BTN_LEFT }
}

impl Script {
    pub fn load(path: &str) -> std::io::Result<Script> {
        let text = std::fs::read_to_string(path)?;
        let lines = text.lines().map(|l| l.split('#').next().unwrap().trim().to_string()).filter(|l| !l.is_empty()).collect();
        Ok(Script { lines, pos: 0, wake: None, next: None })
    }

    pub fn done(&self) -> bool { self.pos >= self.lines.len() }

    /// Run commands until one has to wait; returns the actions and how long to wait.
    pub fn step(&mut self, comp: &Comp, out: &mut Vec<Action>) -> Option<Duration> {
        let now = Instant::now();
        if let Some(t) = self.next {
            if now < t { return Some(t - now); }
            self.next = None;
        }
        while let Some(line) = self.lines.get(self.pos) {
            let w: Vec<&str> = line.split_whitespace().collect();
            let num = |i: usize| w.get(i).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
            match w[0] {
                "sleep" | "wait_windows" => {
                    let limit = if w[0] == "sleep" { num(1) as u64 } else { 10_000 };
                    let wake = *self.wake.get_or_insert(now + Duration::from_millis(limit));
                    let ready = if w[0] == "sleep" { now >= wake } else { comp.mapped_windows() >= num(1) as usize };
                    if !ready && now < wake {
                        return Some(if w[0] == "sleep" { wake - now } else { Duration::from_millis(10) });
                    }
                    if !ready { eprintln!("script: timed out: {}", line); }
                    self.wake = None;
                }
                "move" => out.push(Action::Input(Input::MoveTo { x: num(1), y: num(2) })),
                "rmove" => out.push(Action::Input(Input::Motion { dx: num(1), dy: num(2) })),
                "down" | "up" => out.push(Action::Input(Input::Button { code: button(w.get(1).copied()), pressed: w[0] == "down" })),
                "click" => {
                    let code = button(w.get(1).copied());
                    out.push(Action::Input(Input::Button { code, pressed: true }));
                    out.push(Action::Input(Input::Button { code, pressed: false }));
                }
                "scroll" => out.push(Action::Input(Input::Scroll { delta: num(1) })),
                "key" => {
                    out.push(Action::Input(Input::Key { code: num(1) as u32, value: 1 }));
                    out.push(Action::Input(Input::Key { code: num(1) as u32, value: 0 }));
                }
                "chord" => {
                    let codes: Vec<u32> = w[1..].iter().filter_map(|s| s.parse().ok()).collect();
                    for &c in &codes { out.push(Action::Input(Input::Key { code: c, value: 1 })); }
                    for &c in codes.iter().rev() { out.push(Action::Input(Input::Key { code: c, value: 0 })); }
                }
                "type" => {
                    let text = line.splitn(2, ' ').nth(1).unwrap_or("");
                    for ch in text.chars() {
                        let Some((code, shift)) = keymap::key_for(ch) else { continue };
                        if shift { out.push(Action::Input(Input::Key { code: keymap::KEY_LEFTSHIFT, value: 1 })); }
                        out.push(Action::Input(Input::Key { code, value: 1 }));
                        out.push(Action::Input(Input::Key { code, value: 0 }));
                        if shift { out.push(Action::Input(Input::Key { code: keymap::KEY_LEFTSHIFT, value: 0 })); }
                    }
                }
                "spawn" => out.push(Action::Spawn(w[1..].iter().map(|s| s.to_string()).collect())),
                "screenshot" => out.push(Action::Screenshot(w.get(1).unwrap_or(&"screen.ppm").to_string())),
                "echo" => eprintln!("script: {}", line.splitn(2, ' ').nth(1).unwrap_or("")),
                "quit" => out.push(Action::Input(Input::Quit)),
                _ => eprintln!("script: unknown command: {}", line),
            }
            self.pos += 1;
            // Let the clients answer between input commands (motion before a click...).
            if !out.is_empty() {
                self.next = Some(now + Duration::from_millis(20));
                return Some(Duration::from_millis(20));
            }
        }
        None
    }
}
