//! Translate input events into the USB HID boot reports the bridge injects on
//! the peer. Port of `src/openaten/hid.py` (keyboard and mouse; touchpads are
//! an evdev concept and are not ported).
//!
//! Events keep the Linux shape `(type, code, value)` so every platform backend
//! (evdev, Windows hooks) feeds the same [`Translator`].
//!
//! Mouse report: 5 bytes `[1, buttons, wheel, dx, dy]`. Keyboard report:
//! 8 bytes `[2, modifiers, up to 6 key usages]`.

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const SYN_REPORT: u16 = 0;
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

/// One input event in the Linux evdev shape.
pub type Event = (u16, u16, i32);

fn mouse_button_bit(code: u16) -> Option<u8> {
    match code {
        BTN_LEFT => Some(1),
        BTN_RIGHT => Some(2),
        BTN_MIDDLE => Some(4),
        BTN_SIDE => Some(8),
        BTN_EXTRA => Some(16),
        _ => None,
    }
}

fn modifier_bit(code: u16) -> Option<u8> {
    match code {
        29 => Some(0x01),  // left ctrl
        42 => Some(0x02),  // left shift
        56 => Some(0x04),  // left alt
        125 => Some(0x08), // left meta
        97 => Some(0x10),  // right ctrl
        54 => Some(0x20),  // right shift
        100 => Some(0x40), // right alt
        126 => Some(0x80), // right meta
        _ => None,
    }
}

/// Linux key code -> HID keyboard usage.
pub fn key_to_usage(code: u16) -> Option<u8> {
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,
    ];
    const KEYPAD: [u16; 9] = [79, 80, 81, 75, 76, 77, 71, 72, 73];
    if let Some(i) = LETTERS.iter().position(|&c| c == code) {
        return Some(0x04 + i as u8);
    }
    if (2..=10).contains(&code) {
        return Some(0x1E + (code - 2) as u8);
    }
    if (59..=68).contains(&code) {
        return Some(0x3A + (code - 59) as u8);
    }
    if let Some(i) = KEYPAD.iter().position(|&c| c == code) {
        return Some(0x59 + i as u8);
    }
    Some(match code {
        11 => 0x27,
        28 => 0x28,
        1 => 0x29,
        14 => 0x2A,
        15 => 0x2B,
        57 => 0x2C,
        12 => 0x2D,
        13 => 0x2E,
        26 => 0x2F,
        27 => 0x30,
        43 => 0x31,
        39 => 0x33,
        40 => 0x34,
        41 => 0x35,
        51 => 0x36,
        52 => 0x37,
        53 => 0x38,
        58 => 0x39,
        87 => 0x44,
        88 => 0x45,
        99 => 0x46,
        70 => 0x47,
        119 => 0x48,
        110 => 0x49,
        102 => 0x4A,
        104 => 0x4B,
        111 => 0x4C,
        107 => 0x4D,
        109 => 0x4E,
        106 => 0x4F,
        105 => 0x50,
        108 => 0x51,
        103 => 0x52,
        69 => 0x53,
        98 => 0x54,
        55 => 0x55,
        74 => 0x56,
        78 => 0x57,
        96 => 0x58,
        82 => 0x62,
        83 => 0x63,
        86 => 0x64,
        127 => 0x65,
        _ => return None,
    })
}

const ROLLOVER: u8 = 0x01; // usage placed in every slot when more than six keys are held

/// Tracks held keys and produces an 8-byte report after each change.
#[derive(Default)]
pub struct Keyboard {
    mods: u8,
    keys: Vec<u8>, // usages in press order
}

impl Keyboard {
    /// Feed a key event (value 1 press, 0 release, 2 autorepeat). Returns a
    /// report if the state changed.
    pub fn event(&mut self, code: u16, value: i32) -> Option<Vec<u8>> {
        if value == 2 {
            return None;
        }
        let before = (self.mods, self.keys.clone());
        if let Some(bit) = modifier_bit(code) {
            if value != 0 {
                self.mods |= bit;
            } else {
                self.mods &= !bit;
            }
        } else if let Some(usage) = key_to_usage(code) {
            if value != 0 && !self.keys.contains(&usage) {
                self.keys.push(usage);
            } else if value == 0 {
                self.keys.retain(|&u| u != usage);
            }
        } else {
            return None;
        }
        ((self.mods, self.keys.clone()) != before).then(|| self.report())
    }

    pub fn report(&self) -> Vec<u8> {
        let mut r = vec![2, self.mods];
        if self.keys.len() <= 6 {
            r.extend(&self.keys);
        } else {
            r.extend([ROLLOVER; 6]);
        }
        r.resize(8, 0);
        r
    }

    pub fn release_all(&mut self) -> Option<Vec<u8>> {
        if self.mods == 0 && self.keys.is_empty() {
            return None;
        }
        self.mods = 0;
        self.keys.clear();
        Some(self.report())
    }
}

/// Accumulates relative motion and button state; `flush` produces reports at
/// the end of an input frame.
#[derive(Default)]
pub struct Mouse {
    buttons: u8,
    dx: i32,
    dy: i32,
    wheel: i32,
    pan: i32,
    dirty: bool,
}

impl Mouse {
    pub fn key_event(&mut self, code: u16, value: i32) -> bool {
        let Some(bit) = mouse_button_bit(code) else { return false };
        if value == 2 {
            return false;
        }
        let new = if value != 0 { self.buttons | bit } else { self.buttons & !bit };
        if new != self.buttons {
            self.buttons = new;
            self.dirty = true;
        }
        true
    }

    pub fn rel_event(&mut self, code: u16, value: i32) -> bool {
        match code {
            REL_X => self.dx += value,
            REL_Y => self.dy += value,
            REL_WHEEL => self.wheel += value,
            REL_HWHEEL => self.pan += value,
            _ => return false,
        }
        self.dirty = true;
        true
    }

    /// Reports for everything accumulated since the last flush (deltas beyond
    /// +-127 are split).
    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        if !self.dirty {
            return Vec::new();
        }
        let (mut dx, mut dy, mut wheel, mut pan) = (self.dx, self.dy, self.wheel, self.pan);
        self.dx = 0;
        self.dy = 0;
        self.wheel = 0;
        self.pan = 0;
        self.dirty = false;
        let mut out = Vec::new();
        loop {
            let c = |v: i32| v.clamp(-127, 127);
            let (sx, sy, sw, sp) = (c(dx), c(dy), c(wheel), c(pan));
            out.push(vec![1, self.buttons, sw as u8, sx as u8, sy as u8]);
            dx -= sx;
            dy -= sy;
            wheel -= sw;
            pan -= sp;
            if dx == 0 && dy == 0 && wheel == 0 && pan == 0 {
                return out;
            }
        }
    }

    pub fn release_all(&mut self) -> Option<Vec<u8>> {
        if self.buttons == 0 {
            return None;
        }
        self.buttons = 0;
        Some(vec![1, 0, 0, 0, 0])
    }
}

/// Mouse reports for a pure relative move (no buttons).
pub fn move_reports(dx: i32, dy: i32) -> Vec<Vec<u8>> {
    let mut m = Mouse::default();
    m.rel_event(REL_X, dx);
    m.rel_event(REL_Y, dy);
    m.flush()
}

/// A keyboard and a mouse; call [`Translator::feed`] with events.
#[derive(Default)]
pub struct Translator {
    pub keyboard: Keyboard,
    pub mouse: Mouse,
}

impl Translator {
    pub fn feed(&mut self, events: &[Event]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &(etype, code, value) in events {
            match etype {
                EV_KEY => {
                    if !self.mouse.key_event(code, value) {
                        if let Some(r) = self.keyboard.event(code, value) {
                            out.push(r);
                        }
                    }
                }
                EV_REL => {
                    self.mouse.rel_event(code, value);
                }
                EV_SYN if code == SYN_REPORT => out.extend(self.mouse.flush()),
                _ => {}
            }
        }
        out
    }

    /// Reports that release every held key and button.
    pub fn release_all(&mut self) -> Vec<Vec<u8>> {
        [self.keyboard.release_all(), self.mouse.release_all()].into_iter().flatten().collect()
    }
}

// --- touchpads (absolute devices) --------------------------------------------------------------------------------------------------
pub const EV_ABS: u16 = 3;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const BTN_TOUCH: u16 = 0x14A;
pub const BTN_TOOL_DOUBLETAP: u16 = 0x14D;

/// Turn a touchpad's absolute finger positions into relative mouse motion, clicks and scrolling.
///
/// One finger moves the pointer; a short touch without movement is a left click (tap-to-click); two fingers
/// scroll (vertical -> wheel, horizontal -> pan); the pad's own button maps to the left button.
pub struct Touchpad {
    speed: f64,
    now: Box<dyn Fn() -> f64>,
    x: i32,
    y: i32,
    last: Option<(i32, i32)>,
    touching: bool,
    fingers: u8,
    down_at: f64,
    travel: i32,
    frac_x: f64,
    frac_y: f64,
    scroll_x: i32,
    scroll_y: i32,
    mouse: Mouse,
    tap_pending: bool,
}

impl Touchpad {
    pub const TAP_MAX_SECONDS: f64 = 0.25;
    pub const TAP_MAX_TRAVEL: i32 = 40; // pad units
    pub const SCROLL_UNITS_PER_STEP: i32 = 70;

    pub fn new(speed: f64, now: Box<dyn Fn() -> f64>) -> Self {
        Self {
            speed,
            now,
            x: 0,
            y: 0,
            last: None,
            touching: false,
            fingers: 1,
            down_at: 0.0,
            travel: 0,
            frac_x: 0.0,
            frac_y: 0.0,
            scroll_x: 0,
            scroll_y: 0,
            mouse: Mouse::default(),
            tap_pending: false,
        }
    }

    /// A touchpad with the default speed (0.6) and the system clock.
    pub fn standard() -> Self {
        let start = std::time::Instant::now();
        Self::new(0.6, Box::new(move || start.elapsed().as_secs_f64()))
    }

    pub fn feed(&mut self, events: &[Event]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &(etype, code, value) in events {
            match etype {
                EV_ABS => match code {
                    ABS_X => self.x = value,
                    ABS_Y => self.y = value,
                    _ => {}
                },
                EV_KEY => match code {
                    BTN_TOUCH => self.touch(value != 0),
                    BTN_TOOL_DOUBLETAP => {
                        self.fingers = if value != 0 { 2 } else { 1 };
                        self.last = None; // re-anchor so switching finger count does not jump
                    }
                    BTN_LEFT => {
                        self.mouse.key_event(BTN_LEFT, value);
                    }
                    _ => {}
                },
                EV_SYN if code == SYN_REPORT => {
                    self.motion();
                    out.extend(self.mouse.flush());
                    if self.tap_pending {
                        self.tap_pending = false;
                        out.push(vec![1, 1, 0, 0, 0]); // tap: left down...
                        out.push(vec![1, 0, 0, 0, 0]); // ...and up
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn touch(&mut self, down: bool) {
        if down {
            self.touching = true;
            self.down_at = (self.now)();
            self.travel = 0;
            self.last = None;
            self.frac_x = 0.0;
            self.frac_y = 0.0;
        } else {
            if self.touching && self.fingers == 1 && self.travel < Self::TAP_MAX_TRAVEL && (self.now)() - self.down_at < Self::TAP_MAX_SECONDS {
                self.tap_pending = true;
            }
            self.touching = false;
            self.last = None;
            self.scroll_x = 0;
            self.scroll_y = 0;
        }
    }

    fn motion(&mut self) {
        if !self.touching {
            return;
        }
        let Some((lx, ly)) = self.last else {
            self.last = Some((self.x, self.y));
            return;
        };
        let (dx, dy) = (self.x - lx, self.y - ly);
        self.last = Some((self.x, self.y));
        self.travel += dx.abs() + dy.abs();
        if self.fingers >= 2 {
            self.scroll_x += dx;
            self.scroll_y += dy;
            let steps_y = self.scroll_y / Self::SCROLL_UNITS_PER_STEP; // truncates toward zero
            let steps_x = self.scroll_x / Self::SCROLL_UNITS_PER_STEP;
            self.scroll_y -= steps_y * Self::SCROLL_UNITS_PER_STEP;
            self.scroll_x -= steps_x * Self::SCROLL_UNITS_PER_STEP;
            if steps_y != 0 {
                self.mouse.rel_event(REL_WHEEL, -steps_y); // fingers down -> content up
            }
            if steps_x != 0 {
                self.mouse.rel_event(REL_HWHEEL, steps_x);
            }
            return;
        }
        self.frac_x += dx as f64 * self.speed;
        self.frac_y += dy as f64 * self.speed;
        let (ix, iy) = (self.frac_x.trunc() as i32, self.frac_y.trunc() as i32);
        self.frac_x -= ix as f64;
        self.frac_y -= iy as f64;
        if ix != 0 {
            self.mouse.rel_event(REL_X, ix);
        }
        if iy != 0 {
            self.mouse.rel_event(REL_Y, iy);
        }
    }

    pub fn release_all(&mut self) -> Vec<Vec<u8>> {
        self.mouse.release_all().into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_press_release_reports() {
        let mut k = Keyboard::default();
        assert_eq!(k.event(30, 1).unwrap(), vec![2, 0, 0x04, 0, 0, 0, 0, 0]); // 'a'
        assert_eq!(k.event(30, 2), None); // autorepeat
        assert_eq!(k.event(42, 1).unwrap(), vec![2, 0x02, 0x04, 0, 0, 0, 0, 0]);
        assert_eq!(k.event(30, 0).unwrap(), vec![2, 0x02, 0, 0, 0, 0, 0, 0]);
        assert_eq!(k.event(9999, 1), None);
    }

    #[test]
    fn seven_keys_roll_over() {
        let mut k = Keyboard::default();
        let mut last = None;
        for c in [30u16, 48, 46, 32, 18, 33, 34] {
            last = k.event(c, 1);
        }
        assert_eq!(last.unwrap(), vec![2, 0, 1, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn mouse_splits_large_deltas_and_keeps_buttons() {
        let mut t = Translator::default();
        let out = t.feed(&[(EV_KEY, BTN_LEFT, 1), (EV_REL, REL_X, 200), (EV_REL, REL_Y, -5), (EV_SYN, SYN_REPORT, 0)]);
        assert_eq!(out, vec![vec![1, 1, 0, 127, 0xFB], vec![1, 1, 0, 73, 0]]);
    }

    #[test]
    fn release_all_clears_everything() {
        let mut t = Translator::default();
        t.feed(&[(EV_KEY, 30, 1), (EV_KEY, BTN_RIGHT, 1), (EV_SYN, SYN_REPORT, 0)]);
        let out = t.release_all();
        assert_eq!(out, vec![vec![2, 0, 0, 0, 0, 0, 0, 0], vec![1, 0, 0, 0, 0]]);
        assert!(t.release_all().is_empty());
    }

    #[test]
    fn move_reports_matches_python() {
        assert_eq!(move_reports(3, -4), vec![vec![1, 0, 0, 3, 0xFC]]);
    }

    fn pad_at(t: std::rc::Rc<std::cell::Cell<f64>>) -> Touchpad {
        Touchpad::new(1.0, Box::new(move || t.get()))
    }

    fn frame(x: i32, y: i32) -> Vec<Event> {
        vec![(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y), (EV_SYN, SYN_REPORT, 0)]
    }

    #[test]
    fn touchpad_one_finger_moves_the_pointer() {
        let t = std::rc::Rc::new(std::cell::Cell::new(0.0));
        let mut p = pad_at(t.clone());
        p.feed(&[(EV_KEY, BTN_TOUCH, 1)]);
        assert!(p.feed(&frame(100, 100)).is_empty()); // first sample anchors
        let out = p.feed(&frame(110, 95));
        assert_eq!(out, vec![vec![1, 0, 0, 10, 0xFB]]);
    }

    #[test]
    fn touchpad_short_still_touch_is_a_tap() {
        let t = std::rc::Rc::new(std::cell::Cell::new(0.0));
        let mut p = pad_at(t.clone());
        p.feed(&[(EV_KEY, BTN_TOUCH, 1)]);
        p.feed(&frame(50, 50));
        t.set(0.1);
        let out = p.feed(&[(EV_KEY, BTN_TOUCH, 0), (EV_SYN, SYN_REPORT, 0)]);
        assert_eq!(out, vec![vec![1, 1, 0, 0, 0], vec![1, 0, 0, 0, 0]]);
    }

    #[test]
    fn touchpad_slow_touch_is_not_a_tap() {
        let t = std::rc::Rc::new(std::cell::Cell::new(0.0));
        let mut p = pad_at(t.clone());
        p.feed(&[(EV_KEY, BTN_TOUCH, 1)]);
        t.set(1.0);
        assert!(p.feed(&[(EV_KEY, BTN_TOUCH, 0), (EV_SYN, SYN_REPORT, 0)]).is_empty());
    }

    #[test]
    fn touchpad_two_fingers_scroll() {
        let t = std::rc::Rc::new(std::cell::Cell::new(0.0));
        let mut p = pad_at(t);
        p.feed(&[(EV_KEY, BTN_TOUCH, 1), (EV_KEY, BTN_TOOL_DOUBLETAP, 1)]);
        p.feed(&frame(0, 0));
        let out = p.feed(&frame(0, 140)); // two steps down -> wheel -2
        assert_eq!(out, vec![vec![1, 0, 0xFE, 0, 0]]);
    }
}
