//! Edge hand-off: decide from relative mouse motion when the pointer pushes
//! through a border shared with the other computer. Port of `edges.py`.
//!
//! Neither compositor tells us where the pointer is and the other computer runs
//! no software, so each side's pointer is *dead-reckoned* from relative motion in
//! logical pixels. Clamping makes that self-correcting: a pointer pushed into a
//! screen edge ends up exactly on it. Until the first clamp the position is only
//! known to lie in an interval ("calibrating"); hand-off needs a known position.
//!
//! The motion-to-pixel `scale` is only constant with a flat acceleration profile.
//! Everything here is pure logic over screen geometry; [`EdgeSwitch`] is what the
//! [`crate::forward::Forwarder`] talks to.

use crate::hid::{self, Event, Touchpad};
use crate::warp::Warp;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Pixels: positions closer than this count as equal.
pub const EPS: f64 = 0.5;

/// One output in the shared virtual coordinate space (logical pixels; y grows downwards).
#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    pub name: String,
    pub host: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Screen {
    pub fn new(name: &str, host: &str, x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { name: name.into(), host: host.into(), x, y, w, h }
    }
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
}

/// A border segment seen from one side: leaving across it means moving along `axis` (0 = x, 1 = y) in direction `sign`.
#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub axis: usize,
    pub sign: i32,
    pub line: f64,
    pub lo: f64,
    pub hi: f64,
    pub far: String,
}

impl Edge {
    fn mirror(&self, far: &str) -> Edge {
        Edge { axis: self.axis, sign: -self.sign, line: self.line, lo: self.lo, hi: self.hi, far: far.into() }
    }
}

/// Every border between a local and a remote screen, as `(edge seen from local, edge seen from remote)`.
pub fn borders(screens: &[Screen], local_host: &str) -> Vec<(Edge, Edge)> {
    let mut out = Vec::new();
    for a in screens.iter().filter(|s| s.host == local_host) {
        for b in screens.iter().filter(|s| s.host != local_host) {
            let (x_lo, x_hi) = (a.x.max(b.x), a.right().min(b.right()));
            let (y_lo, y_hi) = (a.y.max(b.y), a.bottom().min(b.bottom()));
            let candidates = [
                ((b.x - a.right()).abs() < EPS, Edge { axis: 0, sign: 1, line: a.right(), lo: y_lo, hi: y_hi, far: b.name.clone() }),
                ((b.right() - a.x).abs() < EPS, Edge { axis: 0, sign: -1, line: a.x, lo: y_lo, hi: y_hi, far: b.name.clone() }),
                ((b.y - a.bottom()).abs() < EPS, Edge { axis: 1, sign: 1, line: a.bottom(), lo: x_lo, hi: x_hi, far: b.name.clone() }),
                ((b.bottom() - a.y).abs() < EPS, Edge { axis: 1, sign: -1, line: a.y, lo: x_lo, hi: x_hi, far: b.name.clone() }),
            ];
            for (adjacent, edge) in candidates {
                if adjacent && edge.hi - edge.lo > EPS {
                    let m = edge.mirror(&a.name);
                    out.push((edge, m));
                }
            }
        }
    }
    out
}

/// `p` if it lies on a screen, else the closest point of the closest screen.
fn nearest(screens: &[Screen], p: [f64; 2]) -> [f64; 2] {
    let mut best = p;
    let mut best_d = f64::INFINITY;
    for s in screens {
        let q = [p[0].clamp(s.x, s.right()), p[1].clamp(s.y, s.bottom())];
        let d = (q[0] - p[0]).hypot(q[1] - p[1]);
        if d < best_d {
            best = q;
            best_d = d;
        }
    }
    best
}

/// Dead-reckoned pointer position on one computer's screens, plus push-through detection.
pub struct PointerTracker {
    screens: Vec<Screen>,
    scale: f64,
    edges: Vec<Edge>,
    push_px: f64,
    bounds: [f64; 4], // left, top, right, bottom
    lo: [f64; 2],
    hi: [f64; 2],
    push: Vec<f64>,
}

impl PointerTracker {
    pub fn new(screens: Vec<Screen>, scale: f64, edges: Vec<Edge>, push: f64) -> Self {
        let bounds = [
            screens.iter().map(|s| s.x).fold(f64::INFINITY, f64::min),
            screens.iter().map(|s| s.y).fold(f64::INFINITY, f64::min),
            screens.iter().map(|s| s.right()).fold(f64::NEG_INFINITY, f64::max),
            screens.iter().map(|s| s.bottom()).fold(f64::NEG_INFINITY, f64::max),
        ];
        let n = edges.len();
        Self { screens, scale, edges, push_px: push, bounds, lo: [bounds[0], bounds[1]], hi: [bounds[2], bounds[3]], push: vec![0.0; n] }
    }

    /// Forget the position: it could be anywhere on the screens until something clamps it.
    pub fn reset(&mut self) {
        self.lo = [self.bounds[0], self.bounds[1]];
        self.hi = [self.bounds[2], self.bounds[3]];
        self.clear_push();
    }

    pub fn set(&mut self, point: [f64; 2]) {
        self.lo = point;
        self.hi = point;
        self.clear_push();
    }

    pub fn known(&self) -> bool {
        (0..2).all(|a| self.hi[a] - self.lo[a] <= EPS)
    }

    pub fn clear_push(&mut self) {
        self.push.iter_mut().for_each(|p| *p = 0.0);
    }

    pub fn position(&self) -> [f64; 2] {
        self.lo
    }

    /// Apply a motion in device counts. Returns the index of the edge the pointer was pushed through, if any.
    pub fn motion(&mut self, dx: f64, dy: f64) -> Option<usize> {
        let d = [dx * self.scale, dy * self.scale];
        let was_known = self.known();
        let raw = [self.lo[0] + d[0], self.lo[1] + d[1]];
        for a in 0..2 {
            self.lo[a] = (self.lo[a] + d[a]).clamp(self.bounds[a], self.bounds[a + 2]);
            self.hi[a] = (self.hi[a] + d[a]).clamp(self.bounds[a], self.bounds[a + 2]);
        }
        if self.known() {
            self.lo = nearest(&self.screens, self.lo);
            self.hi = self.lo;
        }
        if !was_known {
            return None;
        }
        for i in 0..self.edges.len() {
            let e = self.edges[i].clone();
            let over = e.sign as f64 * (raw[e.axis] - e.line);
            let along = self.lo[1 - e.axis];
            if over > 0.0 && e.lo - EPS <= along && along <= e.hi + EPS {
                self.push[i] += over.min(e.sign as f64 * d[e.axis]);
                if self.push[i] >= self.push_px {
                    self.clear_push();
                    return Some(i);
                }
            } else if (e.sign as f64) * d[e.axis] < 0.0 {
                self.push[i] = 0.0;
            }
        }
        None
    }
}

fn signed(b: u8) -> i32 {
    if b > 127 {
        b as i32 - 256
    } else {
        b as i32
    }
}

/// Hand-off between this computer's screens and the other's.
pub struct EdgeSwitch {
    source: String,
    pairs: Vec<(Edge, Edge)>,
    keys: Vec<String>,
    pub local: PointerTracker,
    pub remote: PointerTracker,
    touchpad_scale: f64,
    pads: HashMap<u64, Touchpad>,
    exit: Option<(usize, f64)>,
    back: Option<(usize, f64)>,
    /// Puts this computer's pointer where the other one came back (None: it stays put).
    pub warp: Option<Box<dyn Warp>>,
}

impl EdgeSwitch {
    pub fn new(
        screens: Vec<Screen>,
        local_host: &str,
        local_scale: f64,
        remote_scale: f64,
        push: f64,
        source: &str,
        touchpad_scale: f64,
    ) -> Result<Self, String> {
        if source != "motion" && source != "strip" {
            return Err("source must be 'motion' (dead-reckoned from mouse motion) or 'strip' (reported by `openaten strip`)".into());
        }
        let local: Vec<Screen> = screens.iter().filter(|s| s.host == local_host).cloned().collect();
        let remote: Vec<Screen> = screens.iter().filter(|s| s.host != local_host).cloned().collect();
        if local.is_empty() || remote.is_empty() {
            return Err(format!("need screens on this computer ({local_host:?}) and on the other one"));
        }
        let pairs = borders(&screens, local_host);
        if pairs.is_empty() {
            return Err("no local screen shares a border with a remote screen: check x/y/width/height (edges must touch exactly)".into());
        }
        let host_of: HashMap<&str, &str> = remote.iter().map(|s| (s.name.as_str(), s.host.as_str())).collect();
        // a.far is the remote screen, b.far the local one; sorted so both computers derive the same key
        let keys = pairs
            .iter()
            .map(|(a, b)| {
                let mut v = [format!("{local_host}:{}", b.far), format!("{}:{}", host_of[a.far.as_str()], a.far)];
                v.sort();
                v.join("~")
            })
            .collect();
        let local_t = PointerTracker::new(local, local_scale, pairs.iter().map(|p| p.0.clone()).collect(), push);
        let remote_t = PointerTracker::new(remote, remote_scale, pairs.iter().map(|p| p.1.clone()).collect(), push);
        Ok(Self {
            source: source.into(),
            pairs,
            keys,
            local: local_t,
            remote: remote_t,
            touchpad_scale,
            pads: HashMap::new(),
            exit: None,
            back: None,
            warp: None,
        })
    }

    /// One line per border: how to leave this computer's screens and where you arrive.
    pub fn describe(&self) -> Vec<String> {
        self.pairs
            .iter()
            .map(|(l, r)| {
                let axis = ['x', 'y'][l.axis];
                let other = ['x', 'y'][1 - l.axis];
                format!(
                    "leave via {axis}{} at {axis}={}, {other} {}..{}: into {}; back from {}",
                    if l.sign > 0 { '+' } else { '-' },
                    l.line,
                    l.lo,
                    l.hi,
                    l.far,
                    r.far
                )
            })
            .collect()
    }

    pub fn state(&self) -> &'static str {
        if self.local.known() {
            "ready"
        } else {
            "calibrating"
        }
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// The borders as `(edge seen from here, edge seen from the other computer)`, in the order of [`Self::keys`].
    pub fn pairs(&self) -> &[(Edge, Edge)] {
        &self.pairs
    }

    /// This computer's screens.
    pub fn local_screens(&self) -> &[Screen] {
        &self.local.screens
    }

    /// Bounding box (left, top, right, bottom) of this computer's screens.
    pub fn local_box(&self) -> (f64, f64, f64, f64) {
        let b = self.local.bounds;
        (b[0], b[1], b[2], b[3])
    }

    /// Feed raw events of a mouse while the pointer is on this computer. True when it pushed through a border.
    pub fn local_motion(&mut self, events: &[Event]) -> bool {
        if self.source != "motion" {
            return false;
        }
        for &(etype, code, value) in events {
            if etype == hid::EV_REL && (code == hid::REL_X || code == hid::REL_Y) {
                let (dx, dy) = if code == hid::REL_X { (value as f64, 0.0) } else { (0.0, value as f64) };
                if let Some(i) = self.local.motion(dx, dy) {
                    let edge = &self.pairs[i].0;
                    self.exit = Some((i, self.local.lo[1 - edge.axis]));
                    return true;
                }
            }
        }
        false
    }

    /// Like [`Self::local_motion`] for a touchpad (absolute events).
    pub fn local_touchpad(&mut self, events: &[Event], source: u64) -> bool {
        if self.source != "motion" {
            return false;
        }
        let ratio = self.touchpad_scale / self.local.scale;
        let pad = self.pads.entry(source).or_insert_with(Touchpad::standard);
        for report in pad.feed(events) {
            if report.len() == 5 && report[0] == 1 {
                let (dx, dy) = (signed(report[3]), signed(report[4]));
                if dx != 0 || dy != 0 {
                    if let Some(i) = self.local.motion(dx as f64 * ratio, dy as f64 * ratio) {
                        let edge = &self.pairs[i].0;
                        self.exit = Some((i, self.local.lo[1 - edge.axis]));
                        self.pads.clear();
                        return true;
                    }
                }
            }
        }
        false
    }

    /// An external source (the strip) reports the pointer at `row` on border `key`. False if the key is unknown.
    pub fn border_pushed(&mut self, key: &str, row: f64) -> bool {
        match self.keys.iter().position(|k| k == key) {
            Some(i) => {
                self.exit = Some((i, row));
                true
            }
            None => false,
        }
    }

    /// Where to put this computer's own pointer for a crossing of border `key` at `row`: the last pixel inside the border.
    pub fn entry_point(&self, key: &str, row: f64) -> Option<(f64, f64)> {
        let i = self.keys.iter().position(|k| k == key)?;
        let edge = &self.pairs[i].0;
        let inside = if edge.sign > 0 { edge.line - 1.0 } else { edge.line };
        let along = row.clamp(edge.lo, edge.hi);
        Some(if edge.axis == 0 { (inside, along) } else { (along, inside) })
    }

    /// Called when forwarding starts: reports that put the other computer's pointer at the border we crossed (none after a hotkey).
    pub fn entering(&mut self) -> Vec<Vec<u8>> {
        let crossing = self.exit.take();
        self.pads.clear();
        self.remote.reset();
        self.local.clear_push();
        let Some((i, along)) = crossing else { return Vec::new() };
        let edge = &self.pairs[i].1;
        let mut entry = [0.0, 0.0];
        entry[edge.axis] = edge.line;
        entry[1 - edge.axis] = along.clamp(edge.lo, edge.hi);
        // Slam into the top-left corner (the compositor clamps there whatever the start), then move to the entry point.
        let b = self.remote.bounds;
        let corner = nearest(&self.remote.screens, [b[0], b[1]]);
        let s = self.remote.scale;
        let (w, h) = (b[2] - b[0], b[3] - b[1]);
        let mut out = hid::move_reports(-((w / s).ceil() as i32) - 200, -((h / s).ceil() as i32) - 200);
        out.extend(hid::move_reports(((entry[0] - corner[0]) / s).round() as i32, ((entry[1] - corner[1]) / s).round() as i32));
        let at = nearest(&self.remote.screens, entry);
        self.remote.set(at);
        out
    }

    /// Called when forwarding stops. The local pointer stayed frozen, so its position is still valid; when the
    /// other pointer pushed back and a warp backend is set, this computer's pointer is placed where it came back.
    pub fn leaving(&mut self) {
        let back = self.back.take();
        self.exit = None;
        self.pads.clear();
        self.local.clear_push();
        if let Some((i, along)) = back {
            let key = self.keys[i].clone();
            if let (Some(point), Some(w)) = (self.entry_point(&key, along), self.warp.as_mut()) {
                if w.place(point.0, point.1) {
                    self.local.set([point.0, point.1]);
                }
            }
        }
    }

    /// Feed a mouse report just sent to the other computer. True when its pointer pushed back through the border.
    pub fn remote_report(&mut self, report: &[u8]) -> bool {
        if self.source != "motion" {
            return false; // the other agent reports it: see control::Handoff
        }
        if report.len() == 5 && report[0] == 1 {
            if let Some(i) = self.remote.motion(signed(report[3]) as f64, signed(report[4]) as f64) {
                let edge = &self.pairs[i].1;
                self.back = Some((i, self.remote.lo[1 - edge.axis]));
                return true;
            }
        }
        false
    }
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .unwrap_or_default();
    base.join("openaten").join("screens.toml")
}

/// Build an [`EdgeSwitch`] from a TOML file (see docs/setup.md). `local` overrides the file's `local` key and the
/// hostname. With `local_outputs = "niri"`, this computer's screens come from `outputs(host)` instead of the file's.
pub fn load(path: &Path, local: Option<&str>, outputs: Option<&dyn Fn(&str) -> Option<Vec<Screen>>>) -> Result<EdgeSwitch, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cfg: toml::Value = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let host = local
        .map(String::from)
        .or_else(|| cfg.get("local").and_then(|v| v.as_str()).map(String::from))
        .unwrap_or_else(hostname);
    let num = |t: &toml::Value, k: &str| -> Option<f64> { t.get(k).and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64))) };
    let mut screens = Vec::new();
    if let Some(list) = cfg.get("screen").and_then(|v| v.as_array()) {
        for s in list {
            let missing = |k: &str| format!("{}: every [[screen]] needs name, host, x, y, width and height (missing {k})", path.display());
            let name = s.get("name").and_then(|v| v.as_str()).ok_or_else(|| missing("name"))?;
            let shost = s.get("host").and_then(|v| v.as_str()).ok_or_else(|| missing("host"))?;
            let g = |k: &str| num(s, k).ok_or_else(|| missing(k));
            screens.push(Screen::new(name, shost, g("x")?, g("y")?, g("width")?, g("height")?));
        }
    }
    if let Some(src) = cfg.get("local_outputs") {
        if src.as_str() != Some("niri") {
            return Err(format!("{}: local_outputs must be \"niri\" (got {src})", path.display()));
        }
        let found = match outputs {
            Some(read) => read(&host),
            None => crate::outputs::niri_outputs(&host),
        };
        if let Some(found) = found.filter(|f| !f.is_empty()) {
            screens.retain(|s| s.host != host);
            screens.extend(found);
        }
    }
    EdgeSwitch::new(
        screens,
        &host,
        num(&cfg, "local_scale").unwrap_or(1.0),
        num(&cfg, "remote_scale").unwrap_or(1.0),
        num(&cfg, "push").unwrap_or(40.0),
        cfg.get("source").and_then(|v| v.as_str()).unwrap_or("motion"),
        num(&cfg, "touchpad_scale").unwrap_or(1.0),
    )
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "localhost".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    // laptop 1920x1080 at the left, desktop 2560x1440 to its right, top-aligned
    fn layout() -> Vec<Screen> {
        vec![Screen::new("eDP-1", "lap", 0.0, 0.0, 1920.0, 1080.0), Screen::new("DP-1", "desk", 1920.0, 0.0, 2560.0, 1440.0)]
    }

    fn switch() -> EdgeSwitch {
        EdgeSwitch::new(layout(), "lap", 1.0, 1.0, 40.0, "motion", 1.0).unwrap()
    }

    #[test]
    fn finds_the_shared_border_from_both_sides() {
        let pairs = borders(&layout(), "lap");
        assert_eq!(pairs.len(), 1);
        let (l, r) = &pairs[0];
        assert_eq!((l.axis, l.sign, l.line, l.lo, l.hi), (0, 1, 1920.0, 0.0, 1080.0));
        assert_eq!((r.axis, r.sign, r.far.as_str()), (0, -1, "eDP-1"));
    }

    #[test]
    fn describes_the_borders() {
        assert_eq!(switch().describe(), vec!["leave via x+ at x=1920, y 0..1080: into DP-1; back from eDP-1"]);
    }

    #[test]
    fn rejects_layouts_without_a_shared_border() {
        let mut s = layout();
        s[1].x = 2000.0;
        assert!(EdgeSwitch::new(s, "lap", 1.0, 1.0, 40.0, "motion", 1.0).is_err());
        assert!(EdgeSwitch::new(layout(), "nobody", 1.0, 1.0, 40.0, "motion", 1.0).is_err());
        assert!(EdgeSwitch::new(layout(), "lap", 1.0, 1.0, 40.0, "weird", 1.0).is_err());
    }

    #[test]
    fn border_keys_are_the_same_on_both_computers() {
        let a = switch();
        let b = EdgeSwitch::new(layout(), "desk", 1.0, 1.0, 40.0, "motion", 1.0).unwrap();
        assert_eq!(a.keys(), b.keys());
        assert_eq!(a.keys()[0], "desk:DP-1~lap:eDP-1");
    }

    #[test]
    fn position_is_unknown_until_a_screen_edge_clamps_it() {
        let mut e = switch();
        assert_eq!(e.state(), "calibrating");
        assert!(!e.local_motion(&[(hid::EV_REL, hid::REL_X, 50)])); // still unknown: no hand-off
        // slam into the top-left corner
        e.local_motion(&[(hid::EV_REL, hid::REL_X, -5000), (hid::EV_REL, hid::REL_Y, -5000)]);
        assert_eq!(e.state(), "ready");
        assert_eq!(e.local.position(), [0.0, 0.0]);
    }

    #[test]
    fn pushing_through_the_border_hands_off() {
        let mut e = switch();
        e.local_motion(&[(hid::EV_REL, hid::REL_X, -5000), (hid::EV_REL, hid::REL_Y, -5000)]);
        e.local_motion(&[(hid::EV_REL, hid::REL_Y, 500)]); // down to y=500
        e.local_motion(&[(hid::EV_REL, hid::REL_X, 1900)]); // to x=1900, short of the border
        assert!(!e.local_motion(&[(hid::EV_REL, hid::REL_X, 10)]));
        // now push against the right edge until 40 px of over-travel have accumulated
        let mut crossed = false;
        for _ in 0..10 {
            if e.local_motion(&[(hid::EV_REL, hid::REL_X, 10)]) {
                crossed = true;
                break;
            }
        }
        assert!(crossed, "pushing 40 px past the border must hand off");
        let reports = e.entering();
        assert!(!reports.is_empty(), "entering puts the other pointer at the border");
        // the other pointer is now at the left border of the remote screen at the same row
        let p = e.remote.position();
        assert_eq!(p[0], 1920.0);
        assert!((p[1] - 500.0).abs() < 1.5, "row carried over, got {}", p[1]);
    }

    #[test]
    fn a_hotkey_start_has_no_crossing() {
        let mut e = switch();
        assert!(e.entering().is_empty());
    }

    #[test]
    fn the_other_pointer_pushing_back_returns_control_and_warps() {
        struct W(std::rc::Rc<std::cell::RefCell<Vec<(f64, f64)>>>);
        impl Warp for W {
            fn name(&self) -> &str {
                "test"
            }
            fn place(&mut self, x: f64, y: f64) -> bool {
                self.0.borrow_mut().push((x, y));
                true
            }
        }
        let placed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut e = switch();
        e.warp = Some(Box::new(W(placed.clone())));
        e.local_motion(&[(hid::EV_REL, hid::REL_X, -5000), (hid::EV_REL, hid::REL_Y, -5000)]);
        e.local_motion(&[(hid::EV_REL, hid::REL_Y, 300), (hid::EV_REL, hid::REL_X, 1950)]);
        for _ in 0..10 {
            if e.local_motion(&[(hid::EV_REL, hid::REL_X, 10)]) {
                break;
            }
        }
        e.entering();
        // push left on the remote screen until it crosses back
        let mut back = false;
        for _ in 0..30 {
            if e.remote_report(&[1, 0, 0, 0xF6, 0]) {
                back = true; // dx = -10
                break;
            }
        }
        assert!(back);
        e.leaving();
        let p = placed.borrow();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].0, 1919.0, "placed on the last pixel inside the border");
        assert!((p[0].1 - 300.0).abs() < 1.5);
        assert!(e.local.known());
    }

    #[test]
    fn strip_source_ignores_motion_but_takes_reports() {
        let mut e = EdgeSwitch::new(layout(), "lap", 1.0, 1.0, 40.0, "strip", 1.0).unwrap();
        assert!(!e.local_motion(&[(hid::EV_REL, hid::REL_X, 99999)]));
        assert!(!e.border_pushed("nonsense", 1.0));
        assert!(e.border_pushed("desk:DP-1~lap:eDP-1", 640.0));
        assert!(!e.entering().is_empty());
    }

    #[test]
    fn entry_point_clamps_to_the_shared_segment() {
        let e = switch();
        assert_eq!(e.entry_point("desk:DP-1~lap:eDP-1", 5000.0), Some((1919.0, 1080.0)));
        assert_eq!(e.entry_point("nope", 1.0), None);
    }

    #[test]
    fn loads_screens_from_toml() {
        let dir = std::env::temp_dir().join(format!("oa-edges-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("screens.toml");
        std::fs::write(
            &p,
            "local = \"lap\"\npush = 25\n[[screen]]\nname=\"eDP-1\"\nhost=\"lap\"\nx=0\ny=0\nwidth=1920\nheight=1080\n[[screen]]\nname=\"DP-1\"\nhost=\"desk\"\nx=1920\ny=0\nwidth=2560\nheight=1440\n",
        )
        .unwrap();
        let e = load(&p, None, None).unwrap();
        assert_eq!(e.keys().len(), 1);
        std::fs::write(&p, "[[screen]]\nname=\"x\"\n").unwrap();
        match load(&p, Some("lap"), None) {
            Err(e) => assert!(e.contains("missing"), "{e}"),
            Ok(_) => panic!("a screen without geometry must be rejected"),
        }
    }
}
