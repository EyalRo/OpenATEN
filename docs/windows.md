# Windows

The Rust core cross-compiles to Windows from Linux: `nix build .#rust-core-windows` produces `openaten.exe` and `libusb-1.0.dll`.

| Concern | Linux | Windows |
|---|---|---|
| Bridge USB | libusb | libusb (bind the bridge to the **WinUSB** driver, e.g. with Zadig) |
| Keyboard/mouse capture | evdev grab | `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hooks swallow input while forwarding; Raw Input supplies relative motion (`rust/src/win.rs`) |
| Pointer warp | uinput | `SetCursorPos` |
| Clipboard | wl-clipboard / xclip | Win32 clipboard, text only (CRLF <-> LF converted) |
| Hotplug | uevent netlink | 1 s USB poll (`hotplug::PollSource`) |
| Control socket | `$XDG_RUNTIME_DIR/openaten/ctl.sock` | `%LOCALAPPDATA%\openaten\ctl.sock` (AF_UNIX, Windows 10 1803+) |

Not yet on Windows: edge hand-off (not ported to Rust on any platform yet), tray panel, image clipboard, file-transfer wiring.
Untested on real hardware: hooks and the AF_UNIX socket need a real Windows session (Wine lacks AF_UNIX).
