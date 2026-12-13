//! Evdev key codes -> text on a US layout, and modifier tracking.
use proto::{MOD_ALT, MOD_CAPS, MOD_CTRL, MOD_SHIFT, MOD_SUPER};

pub const KEY_ESC: u32 = 1;
pub const KEY_BACKSPACE: u32 = 14;
pub const KEY_TAB: u32 = 15;
pub const KEY_T: u32 = 20;
pub const KEY_ENTER: u32 = 28;
pub const KEY_LEFTCTRL: u32 = 29;
pub const KEY_LEFTSHIFT: u32 = 42;
pub const KEY_RIGHTSHIFT: u32 = 54;
pub const KEY_LEFTALT: u32 = 56;
pub const KEY_CAPSLOCK: u32 = 58;
pub const KEY_F4: u32 = 62;
pub const KEY_F10: u32 = 68;
pub const KEY_F11: u32 = 87;
pub const KEY_KPENTER: u32 = 96;
pub const KEY_RIGHTCTRL: u32 = 97;
pub const KEY_RIGHTALT: u32 = 100;
pub const KEY_LEFTMETA: u32 = 125;
pub const KEY_RIGHTMETA: u32 = 126;

/// (code, unshifted, shifted) for the keys that type a character.
const CHARS: &[(u32, char, char)] = &[
    (2, '1', '!'), (3, '2', '@'), (4, '3', '#'), (5, '4', '$'), (6, '5', '%'), (7, '6', '^'),
    (8, '7', '&'), (9, '8', '*'), (10, '9', '('), (11, '0', ')'), (12, '-', '_'), (13, '=', '+'),
    (16, 'q', 'Q'), (17, 'w', 'W'), (18, 'e', 'E'), (19, 'r', 'R'), (20, 't', 'T'), (21, 'y', 'Y'),
    (22, 'u', 'U'), (23, 'i', 'I'), (24, 'o', 'O'), (25, 'p', 'P'), (26, '[', '{'), (27, ']', '}'),
    (30, 'a', 'A'), (31, 's', 'S'), (32, 'd', 'D'), (33, 'f', 'F'), (34, 'g', 'G'), (35, 'h', 'H'),
    (36, 'j', 'J'), (37, 'k', 'K'), (38, 'l', 'L'), (39, ';', ':'), (40, '\'', '"'), (41, '`', '~'),
    (43, '\\', '|'), (44, 'z', 'Z'), (45, 'x', 'X'), (46, 'c', 'C'), (47, 'v', 'V'), (48, 'b', 'B'),
    (49, 'n', 'N'), (50, 'm', 'M'), (51, ',', '<'), (52, '.', '>'), (53, '/', '?'), (57, ' ', ' '),
];

/// Which modifiers are held, from the key events seen.
#[derive(Default, Debug)]
pub struct Mods { shift: u8, ctrl: u8, alt: u8, meta: u8, caps: bool }

impl Mods {
    /// Track a key event; returns true if it was a modifier.
    pub fn update(&mut self, code: u32, value: u32) -> bool {
        let set = |n: &mut u8, bit: u8| if value == 0 { *n &= !bit } else { *n |= bit };
        match code {
            KEY_LEFTSHIFT => set(&mut self.shift, 1),
            KEY_RIGHTSHIFT => set(&mut self.shift, 2),
            KEY_LEFTCTRL => set(&mut self.ctrl, 1),
            KEY_RIGHTCTRL => set(&mut self.ctrl, 2),
            KEY_LEFTALT => set(&mut self.alt, 1),
            KEY_RIGHTALT => set(&mut self.alt, 2),
            KEY_LEFTMETA => set(&mut self.meta, 1),
            KEY_RIGHTMETA => set(&mut self.meta, 2),
            KEY_CAPSLOCK => { if value == 1 { self.caps = !self.caps; } }
            _ => return false,
        }
        true
    }

    pub fn bits(&self) -> u32 {
        (if self.shift != 0 { MOD_SHIFT } else { 0 }) | (if self.ctrl != 0 { MOD_CTRL } else { 0 })
            | (if self.alt != 0 { MOD_ALT } else { 0 }) | (if self.meta != 0 { MOD_SUPER } else { 0 })
            | (if self.caps { MOD_CAPS } else { 0 })
    }
}

/// The text a key types with these modifiers: a character, Enter "\r", Tab "\t",
/// Backspace "\x7f", Escape "\x1b", Ctrl+letter its control character; else "".
pub fn text(code: u32, mods: u32) -> String {
    match code {
        KEY_ENTER | KEY_KPENTER => return "\r".into(),
        KEY_TAB => return "\t".into(),
        KEY_BACKSPACE => return "\x7f".into(),
        KEY_ESC => return "\x1b".into(),
        _ => {}
    }
    let Some(&(_, lo, hi)) = CHARS.iter().find(|e| e.0 == code) else { return String::new() };
    if mods & MOD_CTRL != 0 {
        return if lo.is_ascii_lowercase() { ((lo as u8 - b'a' + 1) as char).to_string() } else { String::new() };
    }
    let shift = mods & MOD_SHIFT != 0;
    let c = if lo.is_ascii_lowercase() && mods & MOD_CAPS != 0 { if shift { lo } else { hi } } else if shift { hi } else { lo };
    c.to_string()
}

/// The key (and whether Shift is needed) that types `c` (the script's `type`).
pub fn key_for(c: char) -> Option<(u32, bool)> {
    match c {
        '\n' | '\r' => return Some((KEY_ENTER, false)),
        '\t' => return Some((KEY_TAB, false)),
        _ => {}
    }
    CHARS.iter().find_map(|&(code, lo, hi)| if c == lo { Some((code, false)) } else if c == hi { Some((code, true)) } else { None })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn us_layout() {
        assert_eq!(text(30, 0), "a");
        assert_eq!(text(30, MOD_SHIFT), "A");
        assert_eq!(text(30, MOD_CAPS), "A");
        assert_eq!(text(30, MOD_CAPS | MOD_SHIFT), "a");
        assert_eq!(text(2, MOD_CAPS), "1");
        assert_eq!(text(46, MOD_CTRL), "\x03");
        assert_eq!(text(KEY_ENTER, 0), "\r");
        assert_eq!(text(103, 0), ""); // Up
        assert_eq!(key_for('?'), Some((53, true)));
        let mut m = Mods::default();
        m.update(KEY_LEFTSHIFT, 1);
        m.update(KEY_RIGHTSHIFT, 1);
        m.update(KEY_LEFTSHIFT, 0);
        assert_eq!(m.bits(), MOD_SHIFT);
        m.update(KEY_RIGHTSHIFT, 0);
        assert_eq!(m.bits(), 0);
    }
}
