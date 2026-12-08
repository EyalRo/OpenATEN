//! The platform-independent forwarding core. Port of `Forwarder` in
//! `src/openaten/forward.py` (hotkey toggle, deferred grab, trigger swallowing;
//! edge hand-off is not ported yet). Platform runners (evdev, Windows hooks)
//! feed it events and apply its grab/release decisions.

use crate::edges::EdgeSwitch;
use crate::hid::{self, Event, Touchpad, Translator, EV_KEY};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

pub const DEFAULT_HOTKEY: &str = "ctrl+alt+shift+k";

/// Key name -> Linux key code, as the Python `KEY_NAMES` table.
pub fn key_name(name: &str) -> Option<u16> {
    const ROW1: &str = "qwertyuiop";
    const ROW2: &str = "asdfghjkl";
    const ROW3: &str = "zxcvbnm";
    let n = name;
    let fixed = match n {
        "ctrl" | "leftctrl" => 29,
        "rightctrl" => 97,
        "shift" | "leftshift" => 42,
        "rightshift" => 54,
        "alt" | "leftalt" => 56,
        "rightalt" => 100,
        "meta" | "leftmeta" | "super" => 125,
        "rightmeta" => 126,
        "scrolllock" => 70,
        "pause" => 119,
        "sysrq" | "printscreen" => 99,
        "insert" => 110,
        "space" => 57,
        "esc" => 1,
        "tab" => 15,
        "enter" => 28,
        "backspace" => 14,
        "grave" => 41,
        "bracketleft" => 26,
        "bracketright" => 27,
        "f11" => 87,
        "f12" => 88,
        _ => 0,
    };
    if fixed != 0 {
        return Some(fixed);
    }
    if let Some(num) = n.strip_prefix('f').and_then(|s| s.parse::<u16>().ok()) {
        if (1..=10).contains(&num) {
            return Some(58 + num);
        }
    }
    if n.len() == 1 {
        let ch = n.chars().next().unwrap();
        for (row, base) in [(ROW1, 16u16), (ROW2, 30), (ROW3, 44)] {
            if let Some(i) = row.find(ch) {
                return Some(base + i as u16);
            }
        }
    }
    None
}

/// "ctrl+alt+scrolllock" -> (all key codes, trigger code). The trigger is the
/// last key: pressing it completes the chord.
pub fn parse_hotkey(spec: &str) -> Result<(HashSet<u16>, u16), String> {
    let names: Vec<String> = spec.split('+').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
    if names.len() < 2 {
        return Err("a hotkey needs at least one modifier and one key, e.g. ctrl+alt+scrolllock".into());
    }
    let mut codes = Vec::new();
    for n in &names {
        codes.push(key_name(n).ok_or_else(|| format!("unknown key name {n:?}"))?);
    }
    let trigger = *codes.last().unwrap();
    Ok((codes.into_iter().collect(), trigger))
}

/// Feed it events with [`Forwarder::handle`]; HID reports go to `send_report`
/// while forwarding is on. Turning forwarding on or off is deferred until every
/// key and button is physically up, so the local desktop never sees a stuck
/// modifier. `on_state(grabbed)` fires when input should actually be grabbed or
/// released; call [`Forwarder::tick`] periodically. `can_enable` is consulted before forwarding
/// turns on: when it returns false (no bridge connected) the request is refused and local input is left alone.
pub struct Forwarder {
    send_report: Box<dyn FnMut(&[u8])>,
    on_state: Box<dyn FnMut(bool)>,
    keys_down: Box<dyn Fn() -> bool>,
    can_enable: Box<dyn Fn() -> bool>,
    refused: bool,
    chord: HashSet<u16>,
    trigger: u16,
    swallow_trigger: bool,
    pub desired: bool,
    pub active: bool,
    held: HashSet<u16>,
    translator: Translator,
    pads: HashMap<u64, Touchpad>,
    /// Edge hand-off (shared with the daemon, which asks it for entry points).
    pub edges: Option<Rc<RefCell<EdgeSwitch>>>,
}

impl Forwarder {
    pub fn new(
        send_report: Box<dyn FnMut(&[u8])>,
        hotkey: &str,
        on_state: Box<dyn FnMut(bool)>,
        keys_down: Box<dyn Fn() -> bool>,
        can_enable: Box<dyn Fn() -> bool>,
    ) -> Result<Self, String> {
        let (chord, trigger) = parse_hotkey(hotkey)?;
        Ok(Self {
            send_report,
            on_state,
            keys_down,
            can_enable,
            refused: false,
            chord,
            trigger,
            swallow_trigger: false,
            desired: false,
            active: false,
            held: HashSet::new(),
            translator: Translator::default(),
            pads: HashMap::new(),
            edges: None,
        })
    }

    /// True (once) if a request to turn forwarding on was refused by the `can_enable` guard.
    pub fn take_refused(&mut self) -> bool {
        std::mem::take(&mut self.refused)
    }

    pub fn forwarding(&self) -> bool {
        self.desired && self.active
    }

    pub fn request(&mut self, on: bool) {
        if on == self.desired {
            return;
        }
        // Never grab the local input when there is nowhere to send it: the user would be locked out.
        if on && !(self.can_enable)() {
            self.refused = true;
            return;
        }
        self.desired = on;
        if !on && self.active {
            self.release_peer();
        }
        self.tick();
    }

    /// The other computer must never be left with keys or buttons held.
    fn release_peer(&mut self) {
        for r in self.translator.release_all() {
            (self.send_report)(&r);
        }
        for pad in self.pads.values_mut() {
            for r in pad.release_all() {
                (self.send_report)(&r);
            }
        }
    }

    /// Apply a pending on/off request once nothing is physically held.
    pub fn tick(&mut self) {
        if self.desired == self.active || !self.held.is_empty() || (self.keys_down)() {
            return;
        }
        if self.desired {
            self.translator = Translator::default();
            self.pads.clear();
        }
        self.active = self.desired;
        (self.on_state)(self.active);
        if let Some(edges) = self.edges.clone() {
            if self.active {
                // put the other pointer at the border we crossed
                let reports = edges.borrow_mut().entering();
                for r in reports {
                    (self.send_report)(&r);
                }
            } else {
                edges.borrow_mut().leaving();
            }
        }
    }

    /// Process one batch of events from the local devices (a mouse or keyboard).
    pub fn handle(&mut self, events: &[Event]) {
        self.handle_from(events, 0, false);
    }

    /// Like [`Self::handle`] with the device identity; `touchpad` marks absolute pointing devices, which keep per-device state.
    pub fn handle_from(&mut self, events: &[Event], source: u64, touchpad: bool) {
        let mut events: Vec<Event> = events.to_vec();
        if let Some(edges) = self.edges.clone() {
            if !self.desired && !self.active {
                let mut e = edges.borrow_mut();
                if !touchpad && e.local_motion(&events) {
                    drop(e);
                    self.request(true); // the pointer pushed through the border
                    events.retain(|ev| ev.0 != hid::EV_REL); // the push itself must not move the other pointer
                } else if touchpad && e.local_touchpad(&events, source) {
                    drop(e);
                    self.request(true);
                    events.clear(); // forwarding starts with the next touch
                }
            }
        }
        let mut forward: Vec<Event> = Vec::new();
        for &(etype, code, value) in &events {
            if etype == EV_KEY && code == self.trigger && self.swallow_trigger {
                // Only the press that toggled is swallowed (with its repeats and
                // release): the trigger is often a typing key.
                if value == 0 {
                    self.swallow_trigger = false;
                    self.held.remove(&code);
                }
                continue;
            }
            if etype == EV_KEY && (value == 0 || value == 1) {
                if value == 1 {
                    self.held.insert(code);
                } else {
                    self.held.remove(&code);
                }
                if value == 1 && code == self.trigger && self.chord.is_subset(&self.held) {
                    self.swallow_trigger = true;
                    let want = !self.desired;
                    self.request(want);
                    continue;
                }
            }
            if self.forwarding() {
                forward.push((etype, code, value));
            }
        }
        if !forward.is_empty() {
            let reports = if touchpad {
                self.pads.entry(source).or_insert_with(Touchpad::standard).feed(&forward)
            } else {
                self.translator.feed(&forward)
            };
            for r in reports {
                if !self.forwarding() {
                    break;
                }
                (self.send_report)(&r);
                let pushed_back = self.edges.as_ref().is_some_and(|e| e.borrow_mut().remote_report(&r));
                if pushed_back {
                    self.request(false); // the other pointer pushed back through the border
                }
            }
        }
        self.tick();
    }

    /// Turn everything off immediately (shutdown path).
    pub fn stop(&mut self) {
        if self.active {
            self.release_peer();
        }
        self.desired = false;
        if self.active {
            self.active = false;
            (self.on_state)(false);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn fwd() -> (Forwarder, Rc<RefCell<Vec<Vec<u8>>>>, Rc<RefCell<Vec<bool>>>) {
        fwd_with(Box::new(|| true))
    }

    fn fwd_with(can_enable: Box<dyn Fn() -> bool>) -> (Forwarder, Rc<RefCell<Vec<Vec<u8>>>>, Rc<RefCell<Vec<bool>>>) {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let states = Rc::new(RefCell::new(Vec::new()));
        let (r, s) = (reports.clone(), states.clone());
        let f = Forwarder::new(
            Box::new(move |d| r.borrow_mut().push(d.to_vec())),
            "ctrl+alt+shift+k",
            Box::new(move |g| s.borrow_mut().push(g)),
            Box::new(|| false),
            can_enable,
        )
        .unwrap();
        (f, reports, states)
    }

    const CHORD: [u16; 4] = [29, 56, 42, 37]; // ctrl alt shift k

    fn press_chord(f: &mut Forwarder) {
        for c in CHORD {
            f.handle(&[(EV_KEY, c, 1)]);
        }
    }

    fn release_chord(f: &mut Forwarder) {
        for c in CHORD.iter().rev() {
            f.handle(&[(EV_KEY, *c, 0)]);
        }
    }

    #[test]
    fn parses_hotkeys() {
        let (codes, trig) = parse_hotkey("ctrl+alt+scrolllock").unwrap();
        assert_eq!(trig, 70);
        assert!(codes.contains(&29) && codes.contains(&56));
        assert!(parse_hotkey("k").is_err());
        assert!(parse_hotkey("ctrl+nonsense").is_err());
        assert_eq!(key_name("k"), Some(37));
        assert_eq!(key_name("f5"), Some(63));
    }

    #[test]
    fn grab_is_deferred_until_keys_are_up() {
        let (mut f, _r, states) = fwd();
        press_chord(&mut f);
        assert!(f.desired && !f.active);
        assert!(states.borrow().is_empty());
        release_chord(&mut f);
        assert!(f.active && f.forwarding());
        assert_eq!(*states.borrow(), vec![true]);
    }

    #[test]
    fn forwards_only_while_active_and_never_the_toggle() {
        let (mut f, reports, _s) = fwd();
        f.handle(&[(EV_KEY, 30, 1), (EV_KEY, 30, 0)]);
        assert!(reports.borrow().is_empty());
        press_chord(&mut f);
        release_chord(&mut f);
        assert!(reports.borrow().is_empty(), "the toggle chord must not reach the peer");
        f.handle(&[(EV_KEY, 30, 1)]);
        assert_eq!(reports.borrow().last().unwrap(), &vec![2, 0, 0x04, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn turning_off_releases_the_peer() {
        let (mut f, reports, states) = fwd();
        press_chord(&mut f);
        release_chord(&mut f);
        f.handle(&[(EV_KEY, 30, 1)]);
        f.stop();
        assert_eq!(reports.borrow().last().unwrap(), &vec![2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(*states.borrow(), vec![true, false]);
        assert!(!f.active && !f.desired);
    }

    #[test]
    fn refuses_to_grab_input_without_a_bridge() {
        let (mut f, reports, states) = fwd_with(Box::new(|| false));
        press_chord(&mut f);
        release_chord(&mut f);
        assert!(!f.desired && !f.active, "forwarding must stay off");
        assert!(states.borrow().is_empty(), "the local input must never be grabbed");
        assert!(reports.borrow().is_empty());
        assert!(f.take_refused());
        assert!(!f.take_refused(), "the refusal is reported once");
        f.request(true);
        assert!(f.take_refused(), "ctl on is refused too");
    }

    #[test]
    fn turning_off_is_never_refused() {
        let flag = Rc::new(std::cell::Cell::new(true));
        let f2 = flag.clone();
        let (mut f, _r, states) = fwd_with(Box::new(move || f2.get()));
        press_chord(&mut f);
        release_chord(&mut f);
        assert!(f.active);
        flag.set(false); // bridge unplugged
        f.request(false);
        assert!(!f.active && !f.desired);
        assert_eq!(*states.borrow(), vec![true, false]);
    }
}
