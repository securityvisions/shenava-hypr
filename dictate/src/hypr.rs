use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use crate::json;

fn socket_path() -> Option<PathBuf> {
    let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    if sig.is_empty() {
        return None;
    }
    let runtime = env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let p = PathBuf::from(runtime)
        .join("hypr")
        .join(&sig)
        .join(".socket.sock");
    if p.exists() {
        return Some(p);
    }
    let fallback = PathBuf::from("/tmp")
        .join("hypr")
        .join(&sig)
        .join(".socket.sock");
    if fallback.exists() {
        Some(fallback)
    } else {
        None
    }
}

pub fn send_cmd(cmd: &str) -> Option<String> {
    let path = socket_path()?;
    let mut stream = UnixStream::connect(&path).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream.write_all(cmd.as_bytes()).ok()?;
    let mut buf = Vec::with_capacity(1024);
    let _ = stream.read_to_end(&mut buf);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn notify(msg: &str, ms: u32, color: &str) {
    let clean: String = msg
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let cmd = format!("/notify -1 {ms} {color} {clean}");
    let _ = send_cmd(&cmd);
}

pub fn dismiss_notify() {
    let _ = send_cmd("/dismissnotify -1");
}

pub fn active_window_class() -> String {
    let Some(raw) = send_cmd("j/activewindow") else {
        return String::new();
    };
    let Ok(val) = json::parse(&raw) else {
        return String::new();
    };
    let cls = val
        .get("class")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| val.get("initialClass").and_then(|v| v.as_str()))
        .unwrap_or("");
    cls.to_ascii_lowercase()
}

pub fn is_terminal_class(class: &str) -> bool {
    const TERMS: &[&str] = &["kitty", "alacritty", "foot", "wezterm", "ghostty", "term"];
    TERMS.iter().any(|t| class.contains(t))
}

pub fn has_dictate_binding() -> bool {
    let Some(raw) = send_cmd("j/binds") else {
        return false;
    };
    raw.to_ascii_lowercase().contains("dictate with shenava")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_class_detection() {
        assert!(is_terminal_class("kitty"));
        assert!(is_terminal_class("com.mitchellh.ghostty"));
        assert!(is_terminal_class("alacritty"));
        assert!(is_terminal_class("org.wezfurlong.wezterm"));
        assert!(is_terminal_class("foot"));
        assert!(is_terminal_class("xterm"));
        assert!(!is_terminal_class("chromium"));
        assert!(!is_terminal_class("firefox"));
        assert!(!is_terminal_class(""));
    }
}
