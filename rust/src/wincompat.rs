//! Pure helpers for the Windows backends (`win.rs`). They have no Windows
//! dependency so they are unit-tested on every platform.

/// Windows scan code (set 1, as reported by the low-level keyboard hook) ->
/// Linux key code, so Windows input feeds the same HID translator as evdev.
///
/// For the main block Linux key codes equal the set-1 scan codes; the
/// extended (E0) keys differ. Fake shifts that Windows injects around
/// extended keys (E0 2A / E0 36) return `None`. Pause has no scan code, so it
/// is matched by `vk` (0x13).
pub fn scan_to_linux(scan: u32, extended: bool, vk: u32) -> Option<u16> {
    if vk == 0x13 {
        return Some(119); // Pause
    }
    if extended {
        return Some(match scan {
            0x1C => 96,  // keypad enter
            0x1D => 97,  // right ctrl
            0x35 => 98,  // keypad /
            0x37 => 99,  // print screen
            0x38 => 100, // right alt (AltGr)
            0x47 => 102, // home
            0x48 => 103, // up
            0x49 => 104, // page up
            0x4B => 105, // left
            0x4D => 106, // right
            0x4F => 107, // end
            0x50 => 108, // down
            0x51 => 109, // page down
            0x52 => 110, // insert
            0x53 => 111, // delete
            0x5B => 125, // left windows
            0x5C => 126, // right windows
            0x5D => 127, // menu
            _ => return None, // fake shifts, media keys, ...
        });
    }
    match scan {
        0x01..=0x58 => Some(scan as u16),
        _ => None,
    }
}

/// Windows clipboard text uses CRLF; the peers use LF.
pub fn crlf_to_lf(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Inverse of [`crlf_to_lf`]; existing CRLF pairs are not doubled.
pub fn lf_to_crlf(s: &str) -> String {
    crlf_to_lf(s).replace('\n', "\r\n")
}

/// Raw-input absolute pointers (virtual machines, remote sessions, tablets)
/// report 0..=65535 across the screen; turn two samples into a pixel delta.
pub fn abs_delta(prev: i32, cur: i32, span_px: i32) -> i32 {
    (((cur - prev) as i64 * span_px as i64) / 65535) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_block_keys_keep_their_scan_code() {
        assert_eq!(scan_to_linux(0x1E, false, 0x41), Some(30)); // a
        assert_eq!(scan_to_linux(0x01, false, 0x1B), Some(1)); // esc
        assert_eq!(scan_to_linux(0x58, false, 0x7B), Some(88)); // f12
        assert_eq!(scan_to_linux(0x1D, false, 0x11), Some(29)); // left ctrl
        assert_eq!(scan_to_linux(0x2A, false, 0x10), Some(42)); // left shift
    }

    #[test]
    fn extended_keys_map_to_the_nav_cluster() {
        assert_eq!(scan_to_linux(0x1D, true, 0xA3), Some(97)); // right ctrl
        assert_eq!(scan_to_linux(0x38, true, 0xA5), Some(100)); // right alt
        assert_eq!(scan_to_linux(0x48, true, 0x26), Some(103)); // up
        assert_eq!(scan_to_linux(0x53, true, 0x2E), Some(111)); // delete
        assert_eq!(scan_to_linux(0x5B, true, 0x5B), Some(125)); // left win
    }

    #[test]
    fn fake_shifts_and_unknown_keys_are_dropped() {
        assert_eq!(scan_to_linux(0x2A, true, 0x10), None);
        assert_eq!(scan_to_linux(0x36, true, 0x10), None);
        assert_eq!(scan_to_linux(0x70, false, 0), None);
    }

    #[test]
    fn pause_is_matched_by_virtual_key() {
        assert_eq!(scan_to_linux(0, false, 0x13), Some(119));
    }

    #[test]
    fn newline_conversion_round_trips_without_doubling() {
        assert_eq!(crlf_to_lf("a\r\nb\nc"), "a\nb\nc");
        assert_eq!(lf_to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(crlf_to_lf(&lf_to_crlf("x\ny")), "x\ny");
    }

    #[test]
    fn absolute_samples_scale_to_pixels() {
        assert_eq!(abs_delta(0, 65535, 1920), 1920);
        assert_eq!(abs_delta(100, 100, 1920), 0);
        assert_eq!(abs_delta(65535, 0, 1000), -1000);
    }
}
