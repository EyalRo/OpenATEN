//! This computer's screens from the compositor, so `screens.toml` only needs the
//! other computer's screens (`local_outputs = "niri"`). Port of `outputs.py`.
//!
//! niri prints its outputs as JSON (`niri msg --json outputs`): an object keyed by
//! connector name whose `logical` member has the position and size in logical
//! pixels (`null` for a disabled output). A plain list of such objects is accepted too.

use crate::edges::Screen;
use serde_json::Value;

/// Screens on `host` from niri's JSON; an error if the text is not the expected shape. Disabled outputs are skipped.
pub fn parse_niri(text: &str, host: &str) -> Result<Vec<Screen>, String> {
    let data: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let items: Vec<&Value> = match &data {
        Value::Object(m) => m.values().collect(),
        Value::Array(a) => a.iter().collect(),
        _ => return Err("expected an object or a list of outputs".into()),
    };
    let mut screens = Vec::new();
    for out in items {
        let name = out.get("name").and_then(|n| n.as_str()).ok_or("an output has no name")?;
        let logical = match out.get("logical") {
            None | Some(Value::Null) => continue, // disabled output
            Some(l) => l,
        };
        let g = |k: &str| logical.get(k).and_then(|v| v.as_f64());
        let (Some(x), Some(y), Some(w), Some(h)) = (g("x"), g("y"), g("width"), g("height")) else {
            return Err(format!("output {name:?} has no usable logical geometry"));
        };
        if w <= 0.0 || h <= 0.0 {
            return Err(format!("output {name:?} has an empty logical size"));
        }
        screens.push(Screen::new(name, host, x, y, w, h));
    }
    Ok(screens)
}

/// The enabled outputs of the running niri, or `None` (with a warning) when niri cannot be queried, so the caller falls back to the file.
pub fn niri_outputs(host: &str) -> Option<Vec<Screen>> {
    let done = match std::process::Command::new("niri").args(["msg", "--json", "outputs"]).output() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("openaten: warning: cannot query niri for the screen layout ({e}); using the screens in the layout file");
            return None;
        }
    };
    if !done.status.success() {
        let err = String::from_utf8_lossy(&done.stderr);
        eprintln!("openaten: warning: `niri msg outputs` failed ({}); using the screens in the layout file", err.trim());
        return None;
    }
    match parse_niri(&String::from_utf8_lossy(&done.stdout), host) {
        Ok(s) if !s.is_empty() => Some(s),
        Ok(_) => {
            eprintln!("openaten: warning: niri reports no enabled outputs; using the screens in the layout file");
            None
        }
        Err(e) => {
            eprintln!("openaten: warning: unexpected output from `niri msg --json outputs` ({e}); using the screens in the layout file");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_object_keyed_by_connector() {
        let json = r#"{"eDP-1":{"name":"eDP-1","logical":{"x":0,"y":0,"width":1920,"height":1080,"scale":1.0}},
                       "DP-2":{"name":"DP-2","logical":null}}"#;
        let s = parse_niri(json, "lap").unwrap();
        assert_eq!(s, vec![Screen::new("eDP-1", "lap", 0.0, 0.0, 1920.0, 1080.0)]);
    }

    #[test]
    fn parses_a_plain_list() {
        let s = parse_niri(r#"[{"name":"A","logical":{"x":10,"y":20,"width":100,"height":50}}]"#, "h").unwrap();
        assert_eq!((s[0].x, s[0].y, s[0].w, s[0].h), (10.0, 20.0, 100.0, 50.0));
    }

    #[test]
    fn rejects_malformed_output() {
        assert!(parse_niri("not json", "h").is_err());
        assert!(parse_niri("3", "h").is_err());
        assert!(parse_niri(r#"[{"logical":{}}]"#, "h").is_err());
        assert!(parse_niri(r#"[{"name":"A","logical":{"x":0,"y":0,"width":0,"height":5}}]"#, "h").is_err());
        assert!(parse_niri(r#"[{"name":"A","logical":{"x":0}}]"#, "h").is_err());
    }
}
