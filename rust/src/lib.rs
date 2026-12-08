//! OpenATEN core library: the wire protocol, reliable link, application
//! protocols and the daemon logic, ported from the Python reference
//! (`src/openaten/`). Hardware-bound modules (USB, evdev, GTK) are left out;
//! they plug in through the traits in this crate.

pub mod appmsg;
pub mod cli;
pub mod clipboard;
pub mod config;
pub mod control;
pub mod daemon;
pub mod edges;
pub mod errors;
pub mod forward;
pub mod hid;
pub mod hotplug;
pub mod link;
pub mod log;
pub mod outputs;
pub mod protocol;
pub mod selftest;
pub mod signals;
pub mod transfer;
pub mod usb;
pub mod warp;
pub mod wincompat;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod fake_transport;