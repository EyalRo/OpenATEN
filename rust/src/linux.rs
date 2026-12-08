//! Linux backends: evdev capture with exclusive grabs, the uinput pointer warp,
//! and uevent-netlink hotplug. Ports of `EvdevRunner` (forward.py), `UinputWarp`
//! (warp.py) and `HotplugMonitor` (hotplug.py).

use crate::daemon::{HotplugSource, Runner, RunnerStatus};
use crate::edges::EdgeSwitch;
use crate::forward::Forwarder;
use crate::hid::Event;
use crate::warp::{abs_position, Warp, ABS_MAX};
use evdev::uinput::VirtualDevice;
use evdev::{AbsInfo, AbsoluteAxisCode, AttributeSet, Device, EventType, InputEvent, KeyCode, RelativeAxisCode, UinputAbsSetup};
use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Vendors whose devices are never read: the bridge itself and the ATEN hub (reading them would loop in loopback setups).
const EXCLUDE_VENDORS: [u16; 2] = [0x05E3, 0x0557];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyboard,
    Mouse,
    Touchpad,
}

/// 'keyboard', 'mouse', 'touchpad' or None (ignore).
pub fn classify(dev: &Device, exclude: &[u16]) -> Option<Kind> {
    if exclude.contains(&dev.input_id().vendor()) {
        return None;
    }
    let keys = dev.supported_keys();
    let has = |k: KeyCode| keys.is_some_and(|s| s.contains(k));
    if has(KeyCode::KEY_A) && has(KeyCode::KEY_SPACE) {
        return Some(Kind::Keyboard);
    }
    if dev.supported_relative_axes().is_some_and(|r| r.contains(RelativeAxisCode::REL_X)) && has(KeyCode::BTN_LEFT) {
        return Some(Kind::Mouse);
    }
    if dev.supported_absolute_axes().is_some_and(|a| a.contains(AbsoluteAxisCode::ABS_X) && a.contains(AbsoluteAxisCode::ABS_Y)) && has(KeyCode::BTN_TOUCH) {
        return Some(Kind::Touchpad);
    }
    None
}

struct Dev {
    dev: Device,
    name: String,
    kind: Kind,
    grabbed: bool,
}

type Devs = Rc<RefCell<Vec<Dev>>>;

/// Reads the local keyboards, mice and touchpads with evdev and drives a [`Forwarder`]. Step-based so the daemon runs it from its own loop.
pub struct EvdevRunner {
    devs: Devs,
    fwd: Forwarder,
    hotkey: String,
    max_active: Option<f64>,
    active_since: Rc<Cell<Option<Instant>>>,
    error: Rc<RefCell<Option<String>>>,
    abort: Rc<Cell<bool>>,
    edges: Option<Rc<RefCell<EdgeSwitch>>>,
}

impl EvdevRunner {
    pub fn new(
        send: Box<dyn FnMut(&[u8]) -> bool>,
        hotkey: &str,
        max_active: Option<f64>,
        edges: Option<Rc<RefCell<EdgeSwitch>>>,
    ) -> Result<Self, String> {
        let devs: Devs = Rc::new(RefCell::new(Vec::new()));
        let error = Rc::new(RefCell::new(None));
        let abort = Rc::new(Cell::new(false));
        let active_since = Rc::new(Cell::new(None));
        let send = Rc::new(RefCell::new(send));

        let (e2, a2, s2) = (error.clone(), abort.clone(), send);
        let report: Box<dyn FnMut(&[u8])> = Box::new(move |r| {
            if a2.get() {
                return;
            }
            if !(s2.borrow_mut())(r) {
                // bridge unplugged, firmware refusing...: give control back instead of dying
                *e2.borrow_mut() = Some("injection failed: no bridge end connected".to_string());
                a2.set(true);
            }
        });

        let (d3, e3, a3, t3) = (devs.clone(), error.clone(), abort.clone(), active_since.clone());
        let on_state: Box<dyn FnMut(bool)> = Box::new(move |grabbed| {
            let mut devs = d3.borrow_mut();
            if grabbed {
                for d in devs.iter_mut() {
                    match d.dev.grab() {
                        Ok(()) => d.grabbed = true,
                        Err(e) => {
                            *e3.borrow_mut() = Some(format!("could not grab {}: {e} (is another openaten instance running?)", d.name));
                            a3.set(true); // step() returns control: never forward while the desktop still sees the input
                            return;
                        }
                    }
                }
                *e3.borrow_mut() = None; // a stale failure from an earlier session
                t3.set(Some(Instant::now()));
            } else {
                for d in devs.iter_mut().filter(|d| d.grabbed) {
                    let _ = d.dev.ungrab();
                    d.grabbed = false;
                }
            }
        });

        let d4 = devs.clone();
        let keys_down: Box<dyn Fn() -> bool> = Box::new(move || {
            d4.borrow().iter().any(|d| d.dev.get_key_state().map(|s| s.iter().next().is_some()).unwrap_or(false))
        });

        let mut fwd = Forwarder::new(report, hotkey, on_state, keys_down, Box::new(|| true))?;
        fwd.edges = edges.clone();
        Ok(Self { devs, fwd, hotkey: hotkey.to_string(), max_active, active_since, error, abort, edges })
    }

    /// Drain pending events of one device into a batch (non-blocking).
    fn read(dev: &mut Dev) -> Result<Vec<Event>, std::io::Error> {
        let mut out = Vec::new();
        match dev.dev.fetch_events() {
            Ok(it) => {
                for e in it {
                    out.push((e.event_type().0, e.code(), e.value()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        Ok(out)
    }

    /// Wait up to `timeout` for events, handle them. Returns false when there are no devices.
    fn pump(&mut self, timeout: Duration) {
        let fds: Vec<i32> = self.devs.borrow().iter().map(|d| d.dev.as_raw_fd()).collect();
        if fds.is_empty() {
            std::thread::sleep(timeout);
            return;
        }
        let mut pfds: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout.as_millis() as i32) };
        if n <= 0 {
            return;
        }
        for (i, p) in pfds.iter().enumerate() {
            if p.revents == 0 {
                continue;
            }
            // read under the borrow, handle after releasing it (handling may grab devices)
            let (events, touchpad, gone) = {
                let mut devs = self.devs.borrow_mut();
                let Some(d) = devs.iter_mut().find(|d| d.dev.as_raw_fd() == fds[i]) else { continue };
                match Self::read(d) {
                    Ok(ev) => (ev, d.kind == Kind::Touchpad, false),
                    Err(_) => (Vec::new(), false, true), // device unplugged
                }
            };
            if gone {
                self.devs.borrow_mut().retain(|d| d.dev.as_raw_fd() != fds[i]);
                continue;
            }
            self.fwd.handle_from(&events, fds[i] as u64, touchpad);
        }
    }
}

impl Runner for EvdevRunner {
    fn open(&mut self) -> bool {
        let mut found = Vec::new();
        for (_path, dev) in evdev::enumerate() {
            let Some(kind) = classify(&dev, &EXCLUDE_VENDORS) else { continue };
            if dev.set_nonblocking(true).is_err() {
                continue;
            }
            let name = dev.name().unwrap_or("?").to_string();
            found.push(Dev { dev, name, kind, grabbed: false });
        }
        if found.is_empty() {
            eprintln!("openaten: warning: no readable keyboard/mouse devices found (are you in the 'input' group?)");
        }
        let ok = !found.is_empty();
        *self.devs.borrow_mut() = found;
        ok
    }

    fn request(&mut self, on: Option<bool>) {
        let on = on.unwrap_or(!self.fwd.desired);
        if on {
            *self.error.borrow_mut() = None;
        }
        self.fwd.request(on);
    }

    fn border_pushed(&mut self, border: &str, row: f64) {
        let pushed = self.edges.as_ref().is_some_and(|e| e.borrow_mut().border_pushed(border, row));
        if pushed {
            self.fwd.request(true);
        }
    }

    fn status(&self) -> RunnerStatus {
        RunnerStatus {
            forwarding: self.fwd.forwarding(),
            pending: self.fwd.desired != self.fwd.active,
            devices: self.devs.borrow().iter().map(|d| d.name.clone()).collect(),
            hotkey: self.hotkey.clone(),
            edges: self.edges.as_ref().map(|e| e.borrow().state().to_string()).unwrap_or_else(|| "off".into()),
            error: self.error.borrow().clone(),
        }
    }

    fn step(&mut self, timeout: f64) {
        self.pump(Duration::from_secs_f64(timeout));
        self.fwd.tick();
        if self.abort.get() {
            // a report could not be delivered, or a grab failed: return control
            self.abort.set(false);
            self.fwd.request(false);
            self.abort.set(false);
        }
        if let (true, Some(limit), Some(since)) = (self.fwd.forwarding(), self.max_active, self.active_since.get()) {
            if limit > 0.0 && since.elapsed().as_secs_f64() > limit {
                eprintln!("openaten: warning: safety timeout ({limit:.0}s): returning control");
                self.fwd.request(false);
            }
        }
    }

    /// Hand the devices back cleanly: keep the grab until every key is physically up (max 3 s), then release everything.
    fn close(&mut self) {
        self.fwd.request(false);
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.fwd.active && Instant::now() < deadline {
            self.pump(Duration::from_millis(20));
            self.fwd.handle(&[]);
        }
        self.fwd.stop();
    }
}

/// A virtual absolute pointer (like a tablet): writing a position moves the compositor's pointer there.
pub struct UinputWarp {
    bounds: (f64, f64, f64, f64),
    dev: VirtualDevice,
}

impl UinputWarp {
    /// Created now, not on first use: the compositor needs a moment to notice a new device.
    pub fn new(bounds: (f64, f64, f64, f64)) -> std::io::Result<Self> {
        let abs = |code| UinputAbsSetup::new(code, AbsInfo::new(0, 0, ABS_MAX as i32, 0, 0, 0));
        let dev = VirtualDevice::builder()?
            .name("openaten-warp")
            // a button makes libinput treat it as a pointer rather than an unknown device
            .with_keys(&AttributeSet::from_iter([KeyCode::BTN_LEFT]))?
            .with_absolute_axis(&abs(AbsoluteAxisCode::ABS_X))?
            .with_absolute_axis(&abs(AbsoluteAxisCode::ABS_Y))?
            .build()?;
        Ok(Self { bounds, dev })
    }
}

impl Warp for UinputWarp {
    fn name(&self) -> &str {
        "uinput"
    }
    fn place(&mut self, x: f64, y: f64) -> bool {
        let (ax, ay) = abs_position(x, y, self.bounds, ABS_MAX);
        let ev = [
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, ax as i32),
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, ay as i32),
        ];
        match self.dev.emit(&ev) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("openaten: warning: pointer placement failed: {e}");
                false
            }
        }
    }
}

/// The backend for `--warp`: 'none', or 'uinput' (falls back to the null warp with a warning when it cannot be used).
pub fn make_warp(kind: &str, bounds: Option<(f64, f64, f64, f64)>) -> Box<dyn Warp> {
    if kind != "uinput" {
        return Box::new(crate::warp::NullWarp);
    }
    let state = crate::warp::uinput_state(crate::warp::UINPUT);
    if state != "ok" {
        eprintln!("openaten: warning: --warp uinput: {} is {state}; pointer placement stays approximate (see docs/setup.md, Pointer warp)", crate::warp::UINPUT);
        return Box::new(crate::warp::NullWarp);
    }
    let Some(b) = bounds else {
        eprintln!("openaten: warning: --warp uinput needs a screen layout (screens.toml) to know the local screens; pointer placement stays approximate");
        return Box::new(crate::warp::NullWarp);
    };
    match UinputWarp::new(b) {
        Ok(w) => Box::new(w),
        Err(e) => {
            eprintln!("openaten: warning: --warp uinput: cannot create the virtual pointer ({e}); pointer placement stays approximate");
            Box::new(crate::warp::NullWarp)
        }
    }
}

/// Bridge hotplug from the kernel's uevent netlink socket, on a background thread.
pub struct NetlinkSource {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

const NETLINK_KOBJECT_UEVENT: i32 = 15;
const KERNEL_GROUP: u32 = 1; // uevents as emitted by the kernel (group 2 is udev's re-broadcast)

impl NetlinkSource {
    /// `None` (with a warning) where netlink uevents are unavailable, so the daemon falls back to polling.
    pub fn start(mut cb: Box<dyn FnMut(&str) + Send>) -> Option<Self> {
        let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT) };
        if fd < 0 {
            eprintln!("openaten: warning: hotplug events unavailable, falling back to polling: {}", std::io::Error::last_os_error());
            return None;
        }
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = KERNEL_GROUP;
        let rc = unsafe { libc::bind(fd, &addr as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_nl>() as u32) };
        if rc < 0 {
            eprintln!("openaten: warning: hotplug events unavailable, falling back to polling: {}", std::io::Error::last_os_error());
            unsafe { libc::close(fd) };
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !flag.load(Ordering::Relaxed) {
                let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut p, 1, 500) } <= 0 {
                    continue;
                }
                let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut _, buf.len(), 0) };
                if n < 0 {
                    break;
                }
                if let Some(action) = crate::hotplug::parse(&buf[..n as usize]) {
                    cb(action);
                }
            }
            unsafe { libc::close(fd) };
        });
        Some(Self { stop, thread: Some(thread) })
    }
}

impl HotplugSource for NetlinkSource {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_warp_without_a_layout_is_the_null_backend() {
        assert_eq!(make_warp("none", None).name(), "none");
        assert_eq!(make_warp("uinput", None).name(), "none");
    }
}
