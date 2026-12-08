//! Clipboard sharing over the link. Ported from `src/openaten/clipboard.py`.

use crate::appmsg;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const TEXT: &str = "text/plain";
pub const PNG: &str = "image/png";
pub const MAX_BYTES: usize = 8 << 20;
pub const MAX_BACKOFF: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub mime: String,
    pub data: Vec<u8>,
}

impl Clip {
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.mime.as_bytes());
        h.update(b"\0");
        h.update(&self.data);
        let out = h.finalize();
        out.iter().map(|b| format!("{:02x}", b)).collect()
    }
}

/// The shared MIME type to read, given what the clipboard offers: text wins
/// over an image.
pub fn pick(types: &[String]) -> Option<&'static str> {
    let lowered: Vec<String> = types.iter().map(|t| t.to_lowercase()).collect();
    if lowered.iter().any(|t| t.starts_with("text/plain") || t == "utf8_string" || t == "string") {
        return Some(TEXT);
    }
    if lowered.iter().any(|t| t == PNG) {
        return Some(PNG);
    }
    None
}

const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Clipboard through command-line tools: `wl-clipboard` on Wayland, `xclip` on X11.
pub struct CommandBackend {
    wayland: bool,
}

impl CommandBackend {
    /// The backend for this session, or `None` (with a warning) when no supported clipboard tool is available.
    pub fn detect() -> Option<Self> {
        let have = |tool: &str| {
            std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
        };
        if std::env::var_os("WAYLAND_DISPLAY").is_some() && have("wl-paste") && have("wl-copy") {
            return Some(Self { wayland: true });
        }
        if std::env::var_os("DISPLAY").is_some() && have("xclip") {
            return Some(Self { wayland: false });
        }
        eprintln!("openaten: warning: clipboard sharing is on but no clipboard tool was found (install wl-clipboard for Wayland or xclip for X11)");
        None
    }

    /// Tool output, or `None` when it exits non-zero (e.g. an empty clipboard). A missing tool or a hang is an error.
    fn run(&self, argv: &[&str]) -> Result<Option<Vec<u8>>, String> {
        use std::process::{Command, Stdio};
        let mut child = Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{}: {e}", argv[0]))?;
        let mut out = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut out, &mut buf);
            buf
        });
        let deadline = std::time::Instant::now() + TOOL_TIMEOUT;
        let status = loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(s) => break s,
                None if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{} did not answer within {}s", argv[0], TOOL_TIMEOUT.as_secs()));
                }
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        };
        let data = reader.join().unwrap_or_default();
        Ok(status.success().then_some(data))
    }

    fn types(&self) -> Result<Vec<String>, String> {
        let argv: &[&str] = if self.wayland { &["wl-paste", "--list-types"] } else { &["xclip", "-selection", "clipboard", "-o", "-t", "TARGETS"] };
        Ok(self.run(argv)?.map(|o| String::from_utf8_lossy(&o).split_whitespace().map(String::from).collect()).unwrap_or_default())
    }

    pub fn read(&self) -> Result<Option<Clip>, String> {
        let Some(mime) = pick(&self.types()?) else { return Ok(None) };
        let data = if self.wayland {
            self.run(&["wl-paste", "--no-newline", "--type", mime])?
        } else {
            self.run(&["xclip", "-selection", "clipboard", "-o", "-t", if mime == TEXT { "UTF8_STRING" } else { mime }])?
        };
        Ok(data.filter(|d| !d.is_empty()).map(|d| Clip { mime: mime.to_string(), data: d }))
    }

    pub fn write(&self, clip: &Clip) -> Result<(), String> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        // Both tools stay alive to serve the selection (xclip) or fork to the background (wl-copy): do not wait for them.
        let argv: Vec<&str> = if self.wayland {
            vec!["wl-copy", "--type", &clip.mime]
        } else {
            vec!["xclip", "-selection", "clipboard", "-i", "-t", if clip.mime == TEXT { "UTF8_STRING" } else { &clip.mime }]
        };
        let mut child = Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{}: {e}", argv[0]))?;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&clip.data).map_err(|e| e.to_string())?;
        drop(stdin);
        std::thread::spawn(move || {
            let _ = child.wait(); // reap it without blocking the daemon
        });
        Ok(())
    }
}

/// The clipboard state machine. `send` queues a link message; `poll` is called
/// regularly from the daemon's main loop.
pub struct ClipboardSync<SendFn>
where
    SendFn: FnMut(&[u8]) -> bool,
{
    pub send: SendFn,
    pub max_bytes: usize,
    interval: f64,
    now: Box<dyn Fn() -> f64>,
    _next: f64,
    _delay: f64,
    _last: Option<String>,
    _primed: bool,
    // reads/writes delegate to a backend closure supplied by the platform layer
    read_clip: Box<dyn Fn() -> Result<Option<Clip>, String>>,
    write_clip: Box<dyn Fn(&Clip) -> Result<(), String>>,
}

impl<SendFn> ClipboardSync<SendFn>
where
    SendFn: FnMut(&[u8]) -> bool,
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        send: SendFn,
        read: Box<dyn Fn() -> Result<Option<Clip>, String>>,
        write: Box<dyn Fn(&Clip) -> Result<(), String>>,
        max_bytes: usize,
        interval: f64,
        now: Box<dyn Fn() -> f64>,
    ) -> Self {
        Self { send, max_bytes, interval, now, _next: 0.0, _delay: interval, _last: None, _primed: false, read_clip: read, write_clip: write }
    }

    pub fn poll(&mut self) {
        let t = (self.now)();
        if t < self._next {
            return;
        }
        let clip = match (self.read_clip)() {
            Ok(c) => c,
            Err(_) => {
                self._delay = (self._delay * 2.0).min(MAX_BACKOFF);
                self._next = t + self._delay;
                return;
            }
        };
        self._delay = self.interval;
        self._next = t + self.interval;
        if !self._primed {
            self._primed = true;
            self._last = clip.as_ref().map(|c| c.digest());
            return;
        }
        let clip = match clip {
            Some(c) => c,
            None => return,
        };
        if clip.digest() == self._last.as_deref().unwrap_or("") {
            return;
        }
        if clip.data.len() > self.max_bytes {
            self._last = Some(clip.digest());
            return;
        }
        let digest = clip.digest();
        let fields = vec![
            ("mime", Value::String(clip.mime.clone())),
            ("sha", Value::String(digest.clone())),
        ];
        let msg = appmsg::pack("clip", &clip.data, &fields);
        if (self.send)(&msg) {
            self._last = Some(digest);
        }
    }

    /// Handle an incoming clipboard message from the peer.
    pub fn on_message(&mut self, header: &Value, payload: &[u8]) {
        if header.get("kind").and_then(|k| k.as_str()) != Some("clip") {
            return;
        }
        let mime = header.get("mime").and_then(|m| m.as_str()).unwrap_or("");
        if (mime != TEXT && mime != PNG) || payload.len() > self.max_bytes || payload.is_empty() {
            return;
        }
        let clip = Clip { mime: mime.to_string(), data: payload.to_vec() };
        if header.get("sha").and_then(|s| s.as_str()) != Some(&clip.digest()) {
            return;
        }
        self._last = Some(clip.digest());
        if (self.write_clip)(&clip).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_selection_prefers_text() {
        assert_eq!(pick(&["text/plain;charset=utf-8".into(), "image/png".into()]), Some(TEXT));
        assert_eq!(pick(&["UTF8_STRING".into()]), Some(TEXT));
        assert_eq!(pick(&["image/png".into()]), Some(PNG));
        assert_eq!(pick(&["image/jpeg".into()]), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn clip_digest() {
        let c1 = Clip { mime: TEXT.into(), data: b"hi".to_vec() };
        let c2 = Clip { mime: PNG.into(), data: b"hi".to_vec() };
        assert_ne!(c1.digest(), c2.digest());
        assert_eq!(c1.digest(), c1.digest());
    }
}