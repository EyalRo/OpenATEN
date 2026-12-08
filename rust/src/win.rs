//! Windows backends: input capture (low-level hooks plus Raw Input), the
//! pointer warp (`SetCursorPos`), and the clipboard (text).
//!
//! Capture works like evdev's grab. A dedicated thread installs
//! `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hooks and a message-only window that receives
//! Raw Input. While forwarding is on the hooks swallow local input (return 1), so
//! the desktop sees nothing; Raw Input still delivers relative mouse motion
//! (the cursor is frozen, so the hook's absolute position would be useless).
//! Events are translated to the Linux `(type, code, value)` shape and sent over a
//! channel to [`WinRunner::step`], which drives the shared [`Forwarder`].

use crate::daemon::{Runner, RunnerStatus};
use crate::forward::Forwarder;
use crate::hid::{self, Event};
use crate::warp::Warp;
use crate::wincompat::{abs_delta, crlf_to_lf, lf_to_crlf, scan_to_linux};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::Foundation::{GetLastError, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::Input::{GetRawInputData, RegisterRawInputDevices, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics,
    PostThreadMessageW, RegisterClassW, SetCursorPos, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    KBDLLHOOKSTRUCT, MSG, WNDCLASSW,
};

const WH_KEYBOARD_LL: i32 = 13;
const WH_MOUSE_LL: i32 = 14;
const HC_ACTION: i32 = 0;
const LLKHF_EXTENDED: u32 = 0x01;
const LLKHF_INJECTED: u32 = 0x10;
const LLMHF_INJECTED: u32 = 0x01;
const WM_INPUT: u32 = 0x00FF;
const WM_QUIT: u32 = 0x0012;
const WM_KEYUP: usize = 0x0101;
const WM_SYSKEYUP: usize = 0x0105;
const RID_INPUT: u32 = 0x1000_0003;
const RIDEV_INPUTSINK: u32 = 0x0000_0100;
const RIM_TYPEMOUSE: u32 = 0;
const MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;
const HWND_MESSAGE: isize = -3;
const CF_UNICODETEXT: u32 = 13;

// Raw mouse button flags (usButtonFlags) -> evdev button codes.
const RI_BUTTONS: [(u16, u16, i32); 10] = [
    (0x0001, hid::BTN_LEFT, 1),
    (0x0002, hid::BTN_LEFT, 0),
    (0x0004, hid::BTN_RIGHT, 1),
    (0x0008, hid::BTN_RIGHT, 0),
    (0x0010, hid::BTN_MIDDLE, 1),
    (0x0020, hid::BTN_MIDDLE, 0),
    (0x0040, hid::BTN_SIDE, 1),
    (0x0080, hid::BTN_SIDE, 0),
    (0x0100, hid::BTN_EXTRA, 1),
    (0x0200, hid::BTN_EXTRA, 0),
];
const RI_MOUSE_WHEEL: u16 = 0x0400;
const RI_MOUSE_HWHEEL: u16 = 0x0800;

/// While true the hooks swallow local input.
static GRAB: AtomicBool = AtomicBool::new(false);
static TX: Mutex<Option<Sender<Event>>> = Mutex::new(None);
static LAST_ABS: Mutex<Option<(i32, i32)>> = Mutex::new(None);

thread_local! {
    static DOWN: RefCell<HashSet<u16>> = RefCell::new(HashSet::new());
}

fn emit(e: Event) {
    if let Some(tx) = TX.lock().unwrap().as_ref() {
        let _ = tx.send(e);
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION {
        let k = &*(lparam as *const KBDLLHOOKSTRUCT);
        if k.flags & LLKHF_INJECTED == 0 {
            if let Some(lin) = scan_to_linux(k.scanCode, k.flags & LLKHF_EXTENDED != 0, k.vkCode) {
                let up = wparam == WM_KEYUP || wparam == WM_SYSKEYUP;
                let value = if up {
                    DOWN.with(|d| d.borrow_mut().remove(&lin));
                    0
                } else if DOWN.with(|d| d.borrow_mut().insert(lin)) {
                    1
                } else {
                    2 // autorepeat
                };
                emit((hid::EV_KEY, lin, value));
            }
            if GRAB.load(Ordering::Relaxed) {
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION && GRAB.load(Ordering::Relaxed) {
        let m = &*(lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::MSLLHOOKSTRUCT);
        if m.flags & LLMHF_INJECTED == 0 {
            return 1; // buttons, wheel and motion arrive via Raw Input instead
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn input_wndproc(hwnd: windows_sys::Win32::Foundation::HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_INPUT {
        raw_input(lparam);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn raw_input(lparam: LPARAM) {
    let mut buf = [0u64; 64]; // RAWINPUT is small; u64 keeps it aligned
    let mut size = std::mem::size_of_val(&buf) as u32;
    let got = GetRawInputData(
        lparam as _,
        RID_INPUT,
        buf.as_mut_ptr() as *mut _,
        &mut size,
        std::mem::size_of::<RAWINPUTHEADER>() as u32,
    );
    if got == u32::MAX {
        return;
    }
    let raw = &*(buf.as_ptr() as *const RAWINPUT);
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    let m = raw.data.mouse;
    let (mut dx, mut dy) = (m.lLastX, m.lLastY);
    if m.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
        // tablets / VMs / remote sessions: derive a delta from successive samples
        let mut last = LAST_ABS.lock().unwrap();
        let (px, py) = last.unwrap_or((m.lLastX, m.lLastY));
        dx = abs_delta(px, m.lLastX, GetSystemMetrics(0));
        dy = abs_delta(py, m.lLastY, GetSystemMetrics(1));
        *last = Some((m.lLastX, m.lLastY));
    }
    if dx != 0 {
        emit((hid::EV_REL, hid::REL_X, dx));
    }
    if dy != 0 {
        emit((hid::EV_REL, hid::REL_Y, dy));
    }
    let flags = m.Anonymous.Anonymous.usButtonFlags;
    let data = m.Anonymous.Anonymous.usButtonData as i16;
    for (bit, code, value) in RI_BUTTONS {
        if flags & bit != 0 {
            emit((hid::EV_KEY, code, value));
        }
    }
    // WHEEL_DELTA is 120 per notch; positive is away from the user, like REL_WHEEL.
    if flags & RI_MOUSE_WHEEL != 0 {
        emit((hid::EV_REL, hid::REL_WHEEL, (data as i32 / 120).signum() * (data as i32 / 120).abs().max(1)));
    }
    if flags & RI_MOUSE_HWHEEL != 0 {
        emit((hid::EV_REL, hid::REL_HWHEEL, (data as i32 / 120).signum() * (data as i32 / 120).abs().max(1)));
    }
    emit((hid::EV_SYN, hid::SYN_REPORT, 0));
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The hook thread: installs the hooks and raw-input window, then pumps
/// messages until `WM_QUIT`. Reports its thread id (or an error) on `ready`.
fn hook_thread(ready: Sender<Result<u32, String>>) {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let class = wide("OpenATENInput");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(input_wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE as _,
            null_mut(),
            hinst,
            null(),
        );
        if hwnd.is_null() {
            let _ = ready.send(Err(format!("CreateWindowExW failed ({})", GetLastError())));
            return;
        }
        let rid = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
        if RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) == 0 {
            let _ = ready.send(Err(format!("RegisterRawInputDevices failed ({})", GetLastError())));
            return;
        }
        let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hinst, 0);
        let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinst, 0);
        if kb.is_null() || ms.is_null() {
            let _ = ready.send(Err(format!("SetWindowsHookExW failed ({})", GetLastError())));
            return;
        }
        let _ = ready.send(Ok(GetCurrentThreadId()));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        UnhookWindowsHookEx(kb);
        UnhookWindowsHookEx(ms);
        DestroyWindow(hwnd);
    }
}

/// True while any keyboard key or mouse button is physically down.
fn keys_down() -> bool {
    const MOUSE: [i32; 5] = [0x01, 0x02, 0x04, 0x05, 0x06];
    let down = |vk: i32| unsafe { (GetAsyncKeyState(vk) as u16) & 0x8000 != 0 };
    MOUSE.iter().any(|&v| down(v)) || (0x08..=0xFE).any(|v| !MOUSE.contains(&v) && down(v))
}

/// The Windows [`Runner`]: keyboard and mouse capture driving a [`Forwarder`].
pub struct WinRunner {
    fwd: Forwarder,
    rx: Option<Receiver<Event>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    hotkey: String,
    error: Rc<RefCell<Option<String>>>,
    abort: Rc<Cell<bool>>,
    edges: Option<Rc<RefCell<crate::edges::EdgeSwitch>>>,
}

impl WinRunner {
    pub fn new(
        send: Box<dyn FnMut(&[u8]) -> bool>,
        hotkey: &str,
        bridge_present: Box<dyn Fn() -> bool>,
        edges: Option<Rc<RefCell<crate::edges::EdgeSwitch>>>,
    ) -> Result<Self, String> {
        let error = Rc::new(RefCell::new(None));
        let abort = Rc::new(Cell::new(false));
        let send = Rc::new(RefCell::new(send));
        let (e2, a2, s2) = (error.clone(), abort.clone(), send);
        let report: Box<dyn FnMut(&[u8])> = Box::new(move |r| {
            if a2.get() {
                return;
            }
            if !(s2.borrow_mut())(r) {
                *e2.borrow_mut() = Some("injection failed".to_string());
                a2.set(true); // bridge gone: step() gives control back
            }
        });
        let on_state: Box<dyn FnMut(bool)> = Box::new(|grabbed| GRAB.store(grabbed, Ordering::SeqCst));
        let mut fwd = Forwarder::new(report, hotkey, on_state, Box::new(keys_down), bridge_present)?;
        fwd.edges = edges.clone();
        Ok(Self { edges, fwd, rx: None, thread_id: 0, thread: None, hotkey: hotkey.to_string(), error, abort })
    }
}

impl WinRunner {
    /// Surface a refused "turn on" (no bridge connected) in the status instead of failing silently.
    fn note_refusal(&mut self) {
        if self.fwd.take_refused() {
            *self.error.borrow_mut() = Some("no bridge connected: forwarding not started".to_string());
        }
    }
}

impl Runner for WinRunner {
    fn open(&mut self) -> bool {
        if self.rx.is_some() {
            return true;
        }
        let (tx, rx) = mpsc::channel();
        *TX.lock().unwrap() = Some(tx);
        let (rtx, rrx) = mpsc::channel();
        let handle = std::thread::spawn(move || hook_thread(rtx));
        match rrx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(id)) => {
                self.thread_id = id;
                self.thread = Some(handle);
                self.rx = Some(rx);
                true
            }
            Ok(Err(e)) => {
                *self.error.borrow_mut() = Some(e);
                false
            }
            Err(_) => {
                *self.error.borrow_mut() = Some("input hook thread did not start".to_string());
                false
            }
        }
    }

    fn request(&mut self, on: Option<bool>) {
        let on = on.unwrap_or(!self.fwd.desired);
        if on {
            *self.error.borrow_mut() = None;
        }
        self.fwd.request(on);
        self.note_refusal();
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
            devices: if self.rx.is_some() { vec!["keyboard".into(), "mouse".into()] } else { Vec::new() },
            hotkey: self.hotkey.clone(),
            edges: self.edges.as_ref().map(|e| e.borrow().state().to_string()).unwrap_or_else(|| "off".into()),
            error: self.error.borrow().clone(),
        }
    }

    fn step(&mut self, timeout: f64) {
        let Some(rx) = &self.rx else {
            std::thread::sleep(Duration::from_secs_f64(timeout));
            return;
        };
        let mut batch: Vec<Event> = Vec::new();
        if let Ok(first) = rx.recv_timeout(Duration::from_secs_f64(timeout)) {
            batch.push(first);
            while let Ok(e) = rx.try_recv() {
                batch.push(e);
            }
        }
        if !batch.is_empty() {
            if std::env::var_os("OPENATEN_TRACE").is_some() {
                eprintln!("batch {batch:?} desired={} active={}", self.fwd.desired, self.fwd.active);
            }
            self.fwd.handle(&batch);
        }
        self.fwd.tick();
        self.note_refusal();
        if self.abort.get() {
            self.abort.set(false);
            self.fwd.request(false);
            self.abort.set(false);
        }
    }

    fn close(&mut self) {
        self.fwd.stop();
        GRAB.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
            let _ = t.join();
        }
        *TX.lock().unwrap() = None;
        self.rx = None;
    }
}

impl Drop for WinRunner {
    fn drop(&mut self) {
        self.close();
    }
}

/// Places the local pointer with `SetCursorPos` (virtual-desktop pixels).
pub struct WinWarp;

impl Warp for WinWarp {
    fn name(&self) -> &str {
        "windows"
    }
    fn place(&mut self, x: f64, y: f64) -> bool {
        unsafe { SetCursorPos(x.round() as i32, y.round() as i32) != 0 }
    }
}

/// Read the clipboard as text (LF newlines). `Ok(None)` when it holds no text.
pub fn clipboard_read() -> Result<Option<crate::clipboard::Clip>, String> {
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return Err("clipboard busy".into());
        }
        let result = (|| {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return Ok(None);
            }
            let h = GetClipboardData(CF_UNICODETEXT);
            if h.is_null() {
                return Ok(None);
            }
            let p = GlobalLock(h) as *const u16;
            if p.is_null() {
                return Err("GlobalLock failed".to_string());
            }
            let mut len = 0;
            while *p.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            GlobalUnlock(h);
            Ok(Some(crate::clipboard::Clip { mime: crate::clipboard::TEXT.into(), data: crlf_to_lf(&text).into_bytes() }))
        })();
        CloseClipboard();
        result
    }
}

/// Replace the clipboard with `clip` (text only; images are ignored).
pub fn clipboard_write(clip: &crate::clipboard::Clip) -> Result<(), String> {
    if clip.mime != crate::clipboard::TEXT {
        return Err("only text is supported on Windows".into());
    }
    let text = lf_to_crlf(&String::from_utf8_lossy(&clip.data));
    let units = wide(&text);
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2);
        if h.is_null() {
            return Err("GlobalAlloc failed".into());
        }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            return Err("GlobalLock failed".into());
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
        GlobalUnlock(h);
        if OpenClipboard(null_mut()) == 0 {
            return Err("clipboard busy".into());
        }
        EmptyClipboard();
        let ok = !SetClipboardData(CF_UNICODETEXT, h).is_null(); // the system owns h after success
        CloseClipboard();
        if ok {
            Ok(())
        } else {
            Err("SetClipboardData failed".into())
        }
    }
}
