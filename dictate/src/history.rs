use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::{json, sys};

const MAX_HISTORY: usize = 50;

pub fn save_history(path: &Path, text: &str) {
    let mut lines: Vec<String> = match fs::read_to_string(path) {
        Ok(content) => content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect(),
        Err(_) => Vec::new(),
    };

    let ts = sys::local_datetime();
    let entry = format!(
        "{{\"ts\": {}, \"text\": {}}}",
        json::escape_string(&ts),
        json::escape_string(text)
    );
    lines.push(entry);

    if lines.len() > MAX_HISTORY {
        let drain_count = lines.len() - MAX_HISTORY;
        lines.drain(0..drain_count);
    }

    let tmp_name = format!(
        "{}.tmp.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("history.jsonl"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);

    let payload = format!("{}\n", lines.join("\n"));
    let write_ok = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)
        .and_then(|mut f| {
            f.write_all(payload.as_bytes())?;
            f.sync_all()
        })
        .is_ok();

    if write_ok {
        sys::chmod_path(&tmp_path, 0o600);
        let _ = fs::rename(&tmp_path, path);
    } else {
        let _ = fs::remove_file(&tmp_path);
    }
}

pub fn read_last(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let last_line = content.lines().rev().find(|l| !l.trim().is_empty())?;
    let val = json::parse(last_line).ok()?;
    let text = val.get("text")?.as_str()?;
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

pub fn read_recent(path: &Path, n: usize) -> Vec<(String, String)> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(n);
    let mut out = Vec::with_capacity(lines.len() - start);
    for line in &lines[start..] {
        if let Ok(val) = json::parse(line) {
            let ts = val
                .get("ts")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = val
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            out.push((ts, text));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn atomic_save_and_read() {
        let dir = std::env::temp_dir().join(format!("shenava_hist_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("history.jsonl");
        let _ = fs::remove_file(&p);

        save_history(&p, "سلام دنیا");
        save_history(&p, "test \"quotes\" & \\backslash");

        let meta = fs::metadata(&p).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        assert_eq!(
            read_last(&p).as_deref(),
            Some("test \"quotes\" & \\backslash")
        );
        let recent = read_recent(&p, 10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].1, "سلام دنیا");
        assert_eq!(recent[1].1, "test \"quotes\" & \\backslash");

        let _ = fs::remove_dir_all(&dir);
    }
}
