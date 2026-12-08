//! Graceful shutdown on SIGINT/SIGTERM (Ctrl-C on Windows): the handler only sets a
//! flag, and the daemon / forward loops poll [`requested`] so the runner can
//! release the grab and the other computer's held keys on the way out.

use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Install the handlers (idempotent).
pub fn install() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
}

pub fn requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[cfg(test)]
pub fn request_for_test() {
    STOP.store(true, Ordering::SeqCst);
}
