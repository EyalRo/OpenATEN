//! Border strips: 1-pixel invisible layer-shell windows along each shared screen
//! border that report the exact pointer position. Port of `strip.py`.
//!
//! niri cannot tell clients where the pointer is, but a surface can tell when the
//! pointer *enters* it, with exact coordinates. A strip hugs the screen edge over
//! the part that borders the other computer's screen; the compositor clamps the
//! pointer at the edge, so pushing through the border always lands in the strip.
//! Each enter/leave is sent to the running daemon (`openaten daemon`), which
//! decides what it means: start forwarding, or, while receiving, give control back.
//!
//! Needs a Wayland compositor with layer-shell. gtk4-layer-shell must be loaded
//! before libwayland-client; the Nix package wraps this binary with LD_PRELOAD.

use gtk::prelude::*;
use gtk4_layer_shell::{Edge as LsEdge, KeyboardMode, Layer, LayerShell};
use openaten_core::{daemon, edges};
use serde_json::json;

fn report(key: &str, row: f64, enter: bool) {
    let fields = [("border", json!(key)), ("row", json!(row)), ("enter", json!(enter))];
    if let Err(e) = daemon::request("edge", &fields, 1.0) {
        eprintln!("openaten-strip: warning: daemon not reachable: {e}");
    }
}

fn main() -> std::process::ExitCode {
    let mut screens: Option<std::path::PathBuf> = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--screens" => screens = it.next().map(Into::into),
            other => {
                eprintln!("openaten-strip: unknown option {other}");
                return std::process::ExitCode::from(2);
            }
        }
    }
    let path = screens.unwrap_or_else(edges::default_path);
    let sw = match edges::load(&path, None, None) {
        Ok(s) => s,
        Err(e) => {
            println!("{}: {e}", path.display());
            return std::process::ExitCode::from(1);
        }
    };
    if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
        eprintln!("openaten-strip: no Wayland display: run this inside the compositor session");
        return std::process::ExitCode::from(1);
    }
    let app = gtk::Application::builder().application_id("com.openaten.Strip").build();
    app.connect_activate(move |app| {
        let display = gtk::gdk::Display::default().expect("display");
        // Not fully transparent: GTK never resizes a window it considers invisible, and the surface would stay 200x200.
        let css = gtk::CssProvider::new();
        css.load_from_string("window.openaten-strip { background: rgba(0,0,0,0.01); }");
        gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        let monitors = display.monitors();
        let find_monitor = |name: &str| {
            (0..monitors.n_items())
                .filter_map(|i| monitors.item(i).and_downcast::<gtk::gdk::Monitor>())
                .find(|m| m.connector().as_deref() == Some(name))
        };
        for (key, (edge, back)) in sw.keys().iter().zip(sw.pairs()) {
            // back.far is this computer's screen at the border
            let Some(screen) = sw.local_screens().iter().find(|s| s.name == back.far) else { continue };
            let Some(monitor) = find_monitor(&screen.name) else {
                eprintln!("openaten-strip: warning: no output named {} for border {key}; skipping", screen.name);
                continue;
            };
            let win = gtk::Window::builder().application(app).build();
            win.add_css_class("openaten-strip");
            win.init_layer_shell();
            win.set_layer(Layer::Overlay);
            win.set_monitor(Some(&monitor));
            win.set_namespace(Some("openaten-strip"));
            win.set_exclusive_zone(-1);
            win.set_keyboard_mode(KeyboardMode::None);
            let along_origin = if edge.axis == 0 { screen.y } else { screen.x };
            let length = (edge.hi - edge.lo) as i32;
            let margin = (edge.lo - along_origin) as i32;
            if edge.axis == 0 {
                // vertical strip on the left/right edge
                win.set_anchor(if edge.sign > 0 { LsEdge::Right } else { LsEdge::Left }, true);
                win.set_anchor(LsEdge::Top, true);
                win.set_margin(LsEdge::Top, margin);
                win.set_size_request(1, length);
                win.set_default_size(1, length);
            } else {
                // horizontal strip on the top/bottom edge
                win.set_anchor(if edge.sign > 0 { LsEdge::Bottom } else { LsEdge::Top }, true);
                win.set_anchor(LsEdge::Left, true);
                win.set_margin(LsEdge::Left, margin);
                win.set_size_request(length, 1);
                win.set_default_size(length, 1);
            }
            let motion = gtk::EventControllerMotion::new();
            let (k1, lo, axis) = (key.clone(), edge.lo, edge.axis);
            motion.connect_enter(move |_, x, y| report(&k1, lo + if axis == 0 { y } else { x }, true));
            let (k2, lo2) = (key.clone(), edge.lo);
            motion.connect_leave(move |_| report(&k2, lo2, false));
            win.add_controller(motion);
            win.present();
        }
    });
    let code = app.run_with_args::<&str>(&[]);
    std::process::ExitCode::from(code.get())
}
