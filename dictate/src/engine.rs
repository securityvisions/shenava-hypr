use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::json;

fn is_ok_reply(trimmed: &str) -> bool {
    trimmed == "OK" || trimmed.starts_with("OK\t") || trimmed.starts_with("OK ")
}

fn parse_transcribe_response(raw: &str) -> Result<(String, f64), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty daemon response".to_string());
    }

    let val = json::parse(trimmed)?;
    if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    let text = val
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let elapsed = val
        .get("elapsed_s")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    Ok((text, elapsed))
}

pub fn ping_daemon(sock: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(1500));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    if stream.write_all(b"PING\n").is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    line.trim() == "PONG"
}

pub fn stream_start(sock: &Path, wav_path: &Path, lang: &str, beam: u32) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(250));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    let payload = format!("STREAM_START\t{}\t{}\t{}\n", wav_path.display(), lang, beam);
    if stream.write_all(payload.as_bytes()).is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    is_ok_reply(line.trim())
}

pub fn stream_finish(
    sock: &Path,
    wav_path: &Path,
    timeout: Duration,
) -> Result<(String, f64), String> {
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let payload = format!("STREAM_FINISH\t{}\n", wav_path.display());
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("write: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut raw = String::new();
    reader
        .read_line(&mut raw)
        .map_err(|e| format!("read: {e}"))?;

    parse_transcribe_response(&raw)
}

pub fn stream_cancel(sock: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(200));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    if stream.write_all(b"STREAM_CANCEL\n").is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    is_ok_reply(line.trim())
}

pub fn paste_daemon(sock: &Path, chord: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(900));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    let payload = format!("PASTE\t{chord}\n");
    if stream.write_all(payload.as_bytes()).is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    is_ok_reply(line.trim())
}

pub fn transcribe_daemon(
    sock: &Path,
    audio_path: &Path,
    lang: &str,
    beam: u32,
    timeout: Duration,
) -> Result<(String, f64), String> {
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let payload = format!("{}\t{}\t{}\n", audio_path.display(), lang, beam);
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("write: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut raw = String::new();
    reader
        .read_line(&mut raw)
        .map_err(|e| format!("read: {e}"))?;

    parse_transcribe_response(&raw)
}

pub fn transcribe_cli(
    bin: &Path,
    audio_path: &Path,
    lang: &str,
    beam: u32,
    fast: bool,
    hotwords: Option<&Path>,
    timeout: Duration,
) -> Result<(String, f64), String> {
    let mut cmd = Command::new(bin);
    cmd.arg(audio_path)
        .arg("-q")
        .arg("--lang")
        .arg(lang)
        .arg("--beam")
        .arg(beam.to_string());
    if fast {
        cmd.arg("--fast");
    }
    if let Some(hw) = hotwords {
        if count_hotwords(hw) > 0 {
            cmd.arg("--hotwords").arg(hw);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let t0 = Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("spawn shenava: {e}"))?;

    let mut stdout_pipe = child.stdout.take();
    let reader_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut out) = stdout_pipe {
            let _ = Read::read_to_end(out, &mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("cli timeout".to_string());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("wait shenava: {e}")),
        }
    }

    let raw_bytes = reader_handle.join().unwrap_or_default();
    let text = String::from_utf8_lossy(&raw_bytes).into_owned();
    let elapsed = t0.elapsed().as_secs_f64();
    Ok((text, elapsed))
}

pub fn count_hotwords(path: &Path) -> usize {
    let Ok(content) = fs::read_to_string(path) else {
        return 0;
    };
    content
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .count()
}

pub fn count_replacements(path: &Path) -> usize {
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    let Ok(val) = json::parse(&raw) else {
        return 0;
    };
    val.as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    item.get("from")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.is_empty())
                })
                .count()
        })
        .unwrap_or(0)
}

fn is_closing_punct(c: char) -> bool {
    matches!(c, '،' | '؛' | '؟' | '!' | '.' | ':' | ')' | ',' | ']')
}

fn is_open_punct(c: char) -> bool {
    matches!(c, '(' | '[')
}

fn is_arabic_combining(c: char) -> bool {
    matches!(c as u32, 0x064B..=0x065F | 0x0670)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || is_arabic_combining(c) || c == '\u{200C}'
}

fn normalize_persian_chars(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\r' | '\n' => ' ',
            '\u{064a}' => '\u{06cc}',
            '\u{0643}' => '\u{06a9}',
            other => other,
        })
        .collect()
}

fn clean_whitespace_and_punct(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut cleaned = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ' ' || c == '\t' {
            while i < chars.len()
                && (chars[i] == ' ' || chars[i] == '\t' || chars[i] == '\u{200C}')
            {
                i += 1;
            }
            // Strip any trailing ZWNJ right before whitespace
            while cleaned.ends_with('\u{200C}') {
                cleaned.pop();
            }
            // Drop space before closing punctuation
            if i < chars.len() && is_closing_punct(chars[i]) {
                continue;
            }
            // Drop space after opening punctuation
            if cleaned.chars().last().is_some_and(is_open_punct) {
                continue;
            }
            if !cleaned.is_empty() && i < chars.len() {
                cleaned.push(' ');
            }
        } else if c == '\u{200C}' {
            // Collapse duplicate ZWNJ and drop stray ZWNJ next to punctuation or edges
            while i < chars.len() && chars[i] == '\u{200C}' {
                i += 1;
            }
            let prev_ok = cleaned
                .chars()
                .last()
                .is_some_and(|p| p.is_alphanumeric() || is_arabic_combining(p));
            let next_ok = i < chars.len()
                && (chars[i].is_alphanumeric() || is_arabic_combining(chars[i]));
            if prev_ok && next_ok {
                cleaned.push('\u{200C}');
            }
        } else {
            cleaned.push(c);
            i += 1;
        }
    }
    cleaned.trim().to_string()
}

// Persian plural/comparative/enclitic suffixes allowed after ZWNJ (longest-first).
const ZWNJ_SUFFIXES: &[&str] = &[
    "هایشان", "هایتان", "هایمان", "هایش", "هایت", "هایم", "هایی", "های",
    "هاشان", "هاتان", "هامان", "هاش", "هات", "هام", "ها",
    "ترین", "تری", "تر",
    "شان", "تان", "مان",
    "اش", "ات", "ام", "ای",
    "ش", "ت", "م", "ی",
];

// Persian suffixes allowed directly attached without ZWNJ (longest-first).
const DIRECT_SUFFIXES: &[&str] = &[
    "هایشان", "هایتان", "هایمان", "هایش", "هایت", "هایم", "هایی", "های",
    "هاشان", "هاتان", "هامان", "هاش", "هات", "هام", "ها",
    "شان", "تان", "مان",
    "ش", "ت", "م", "ی",
];

fn has_valid_persian_suffix(rest: &str) -> bool {
    if let Some(after_zwnj) = rest.strip_prefix('\u{200C}') {
        for suf in ZWNJ_SUFFIXES {
            if let Some(tail) = after_zwnj.strip_prefix(suf) {
                if tail.chars().next().is_none_or(|c| !is_word_char(c)) {
                    return true;
                }
            }
        }
        return false;
    }
    for suf in DIRECT_SUFFIXES {
        if let Some(tail) = rest.strip_prefix(suf) {
            if tail.chars().next().is_none_or(|c| !is_word_char(c)) {
                return true;
            }
        }
    }
    false
}

fn boundaries_ok(
    text: &str,
    match_start: usize,
    match_end: usize,
    word_boundary: bool,
    allow_suffix: bool,
) -> bool {
    if !word_boundary {
        return true;
    }
    let left_ok = match_start == 0
        || text[..match_start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
    if !left_ok {
        return false;
    }
    let rest = &text[match_end..];
    let right_hard = rest.chars().next().is_none_or(|c| !is_word_char(c));
    if right_hard {
        return true;
    }
    allow_suffix && has_valid_persian_suffix(rest)
}

fn find_match_end_ignore_case(haystack: &str, start: usize, needle_lower: &[char]) -> Option<usize> {
    let mut hi = haystack[start..].char_indices();
    let mut end = start;
    for &nc in needle_lower {
        let (rel, hc) = hi.next()?;
        let mut hl = hc.to_lowercase();
        let first = hl.next()?;
        if first != nc || hl.next().is_some() {
            return None;
        }
        end = start + rel + hc.len_utf8();
    }
    Some(end)
}

pub fn apply_replacement(
    text: &str,
    from: &str,
    to: &str,
    word_boundary: bool,
    allow_suffix: bool,
    ignore_case: bool,
) -> String {
    if from.is_empty() || text.is_empty() {
        return text.to_string();
    }
    if !word_boundary && !ignore_case {
        return text.replace(from, to);
    }

    let mut out = String::with_capacity(text.len());
    let mut last_copied = 0;

    if !ignore_case {
        let mut pos = 0;
        while pos < text.len() {
            let Some(rel) = text[pos..].find(from) else {
                break;
            };
            let match_start = pos + rel;
            let match_end = match_start + from.len();
            if boundaries_ok(text, match_start, match_end, word_boundary, allow_suffix) {
                out.push_str(&text[last_copied..match_start]);
                out.push_str(to);
                last_copied = match_end;
                pos = match_end;
            } else {
                // Advance past the first UTF-8 char at match_start to avoid infinite loop
                let step = text[match_start..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(1);
                pos = match_start + step;
            }
        }
    } else {
        let needle_lower: Vec<char> = from.chars().flat_map(|c| c.to_lowercase()).collect();
        if needle_lower.is_empty() {
            return text.to_string();
        }
        let mut pos = 0;
        while pos < text.len() {
            if let Some(match_end) = find_match_end_ignore_case(text, pos, &needle_lower) {
                if boundaries_ok(text, pos, match_end, word_boundary, allow_suffix) {
                    out.push_str(&text[last_copied..pos]);
                    out.push_str(to);
                    last_copied = match_end;
                    pos = match_end;
                    continue;
                }
            }
            let step = text[pos..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            pos += step;
        }
    }

    if last_copied == 0 {
        return text.to_string();
    }
    out.push_str(&text[last_copied..]);
    out
}

pub fn polish_text(
    text: &str,
    replacements_path: Option<&Path>,
    snippets_path: Option<&Path>,
) -> String {
    // 1. Replace \r, \n with space; normalize Arabic Yeh/Kaf to Persian
    let normalized = normalize_persian_chars(text);

    // 2. Clean ZWNJ edge cases, spaces/tabs, and punctuation spacing
    let mut t = clean_whitespace_and_punct(&normalized);

    // 3. Apply safe, boundary-aware ASR replacements from replacements.json
    if let Some(rp) = replacements_path {
        if rp.is_file() {
            if let Ok(raw) = fs::read_to_string(rp) {
                if let Ok(val) = json::parse(&raw) {
                    if let Some(items) = val.as_array() {
                        for item in items {
                            let from_raw = item
                                .get("from")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let to = item
                                .get("to")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if from_raw.is_empty() {
                                continue;
                            }
                            let from = normalize_persian_chars(from_raw);
                            let word_boundary = item
                                .get("word_boundary")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true);
                            let allow_suffix = item
                                .get("allow_suffix")
                                .and_then(|v| v.as_bool())
                                .or_else(|| {
                                    item.get("prefix_boundary").and_then(|v| v.as_bool())
                                })
                                .unwrap_or(false);
                            let ignore_case = item
                                .get("ignore_case")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            t = apply_replacement(
                                &t,
                                &from,
                                to,
                                word_boundary,
                                allow_suffix,
                                ignore_case,
                            );
                        }
                    }
                }
            }
        }
    }

    // 4. Apply snippet expansions
    if let Some(sp) = snippets_path {
        if sp.is_file() {
            if let Ok(raw) = fs::read_to_string(sp) {
                if let Ok(val) = json::parse(&raw) {
                    if let Some(items) = val.as_array() {
                        for item in items {
                            let trig = item
                                .get("trigger")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let repl = item
                                .get("text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let exact = item
                                .get("exact")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if trig.is_empty() {
                                continue;
                            }
                            if exact {
                                if t == trig {
                                    t = repl.to_string();
                                }
                            } else {
                                t = t.replace(trig, repl);
                            }
                        }
                    }
                }
            }
        }
    }

    t.trim().to_string()
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "only http:// URLs supported".to_string())?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if host_port.is_empty() {
        return Err("missing host".to_string());
    }
    let (host, port) = if let Some(bracket_end) = host_port.find(']') {
        let h = host_port[..=bracket_end].to_string();
        let p = host_port[bracket_end + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(80);
        (h, p)
    } else if let Some(colon) = host_port.rfind(':') {
        let h = host_port[..colon].to_string();
        let p = host_port[colon + 1..]
            .parse::<u16>()
            .map_err(|_| "invalid port".to_string())?;
        (h, p)
    } else {
        (host_port.to_string(), 80)
    };
    Ok((host, port, path.to_string()))
}

fn decode_chunked(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0;
    while pos < raw.len() {
        let line_end = raw[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked header".to_string())?;
        let size_line = std::str::from_utf8(&raw[pos..pos + line_end])
            .map_err(|e| e.to_string())?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid chunk size '{hex_part}'"))?;
        pos += line_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > raw.len() {
            return Err("truncated chunk".to_string());
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        if pos + 2 <= raw.len() && &raw[pos..pos + 2] == b"\r\n" {
            pos += 2;
        }
    }
    Ok(out)
}

const SMART_SYSTEM_PROMPT: &str = "\
You clean up Persian+English voice dictation transcripts. \
Fix obvious speech-recognition errors, Persian ZWNJ, and punctuation while keeping the speaker's exact colloquial Tehrani tone and meaning. \
Output ONLY the cleaned transcript text with no commentary, quotes, or explanation.";

/// Optional Smart Mode post-processor using a zero-dependency HTTP/1.1 client
/// against a local OpenAI-compatible `/v1/chat/completions` endpoint.
pub fn smart_polish(
    text: &str,
    url: &str,
    model: &str,
    timeout: Duration,
) -> Result<String, String> {
    if text.trim().is_empty() {
        return Ok(text.to_string());
    }
    let deadline = Instant::now() + timeout;
    let (host, port, path) = parse_http_url(url)?;
    let connect_host = host.trim_start_matches('[').trim_end_matches(']');
    let addr = (connect_host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address for {host}:{port}"))?;

    let conn_timeout = timeout.min(Duration::from_millis(400));
    let mut stream =
        TcpStream::connect_timeout(&addr, conn_timeout).map_err(|e| format!("connect: {e}"))?;

    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| "smart timeout".to_string())?;
    let _ = stream.set_write_timeout(Some(remaining));
    let _ = stream.set_read_timeout(Some(remaining));

    let max_tokens = (text.chars().count() * 2).clamp(128, 1024);
    let body = format!(
        "{{\"model\":{},\"temperature\":0.1,\"max_tokens\":{},\"messages\":[\
         {{\"role\":\"system\",\"content\":{}}},\
         {{\"role\":\"user\",\"content\":{}}}]}}",
        json::escape_string(model),
        max_tokens,
        json::escape_string(SMART_SYSTEM_PROMPT),
        json::escape_string(text),
    );
    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;

    let mut resp = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    const MAX_RESP: usize = 256 * 1024;
    loop {
        if Instant::now() >= deadline {
            return Err("smart read timeout".to_string());
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if resp.len() + n > MAX_RESP {
                    return Err("smart response too large".to_string());
                }
                resp.extend_from_slice(&chunk[..n]);
            }
            Err(e) => return Err(format!("read: {e}")),
        }
    }

    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "invalid HTTP response".to_string())?;
    let headers = String::from_utf8_lossy(&resp[..sep]);
    let status_line = headers.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") {
        return Err(format!("HTTP error: {status_line}"));
    }

    let is_chunked = headers
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let raw_body = &resp[sep + 4..];
    let decoded = if is_chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };
    let body_str = String::from_utf8(decoded).map_err(|e| format!("utf8: {e}"))?;

    let val = json::parse(&body_str)?;
    let content = val
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim();

    if content.is_empty() {
        return Err("empty smart response".to_string());
    }
    // Sanity guard against runaway LLM chatter
    let max_len = (text.len() * 3).max(text.len() + 200);
    if content.len() > max_len {
        return Err("smart response too verbose".to_string());
    }

    Ok(content.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn polish_matches_client_py() {
        assert_eq!(
            polish_text("  سلام   دنيا ، چطوري ؟ \n ( تست )  كود ! ", None, None),
            "سلام دنیا، چطوری؟ (تست) کود!"
        );
        assert_eq!(
            polish_text("hello [ world ] , test : ok .", None, None),
            "hello [world], test: ok."
        );
    }

    #[test]
    fn polish_cleans_zwnj_edges() {
        assert_eq!(
            polish_text("می\u{200C}\u{200C}خوام \u{200C} تست\u{200C} ، خوبه\u{200C}", None, None),
            "می\u{200C}خوام تست، خوبه"
        );
    }

    #[test]
    fn polish_applies_snippets() {
        let dir = std::env::temp_dir().join(format!("shenava_snip_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let sp = dir.join("snippets.json");
        fs::write(
            &sp,
            r#"[{"trigger": "آدرس گیت‌هاب", "text": "https://github.com/", "exact": false},
                {"trigger": "امضا", "text": "پارسا", "exact": true}]"#,
        )
        .unwrap();

        assert_eq!(
            polish_text("این آدرس گیت‌هاب من هست", None, Some(&sp)),
            "این https://github.com/ من هست"
        );
        assert_eq!(polish_text("امضا", None, Some(&sp)), "پارسا");
        assert_eq!(polish_text("امضا کن", None, Some(&sp)), "امضا کن");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacements_respect_word_boundaries_and_persian_suffixes() {
        // Basic exact word boundary + suffix preservation
        assert_eq!(
            apply_replacement("با سابریجنت‌های مختلف", "سابریجنت", "ساب‌ایجنت", true, true, false),
            "با ساب‌ایجنت‌های مختلف"
        );
        assert_eq!(
            apply_replacement("با ساب انجنت‌های مختلف", "ساب انجنت", "ساب‌ایجنت", true, true, false),
            "با ساب‌ایجنت‌های مختلف"
        );
        assert_eq!(
            apply_replacement("با صاحب اینجنت‌های مختلف", "صاحب اینجنت", "ساب‌ایجنت", true, true, false),
            "با ساب‌ایجنت‌های مختلف"
        );
        assert_eq!(
            apply_replacement("با صاحب ایجنت‌های مختلف", "صاحب ایجنت", "ساب‌ایجنت", true, true, false),
            "با ساب‌ایجنت‌های مختلف"
        );
        assert_eq!(
            apply_replacement("با ساورجنت کل سیترم رو", "ساورجنت", "ساب‌ایجنت", true, true, false),
            "با ساب‌ایجنت کل سیترم رو"
        );
        assert_eq!(
            apply_replacement("سیترمش خیلی سریع شد", "سیترم", "سیستم", true, true, false),
            "سیستمش خیلی سریع شد"
        );
        assert_eq!(
            apply_replacement("این ستاب رو بچینیم.", "ستاب", "ستاپ", true, true, false),
            "این ستاپ رو بچینیم."
        );
        assert_eq!(
            apply_replacement("ترجیحن، لطفن و کاملن.", "ترجیحن", "ترجیحاً", true, false, false),
            "ترجیحاً، لطفن و کاملن."
        );
    }

    #[test]
    fn replacements_zero_false_positives_inside_other_words() {
        // Must NEVER match substrings inside longer words
        assert_eq!(
            apply_replacement("دستاب و کتاب و شتاب", "ستاب", "ستاپ", true, true, false),
            "دستاب و کتاب و شتاب"
        );
        assert_eq!(
            apply_replacement("بی‌ستاب و ستابنده", "ستاب", "ستاپ", true, true, false),
            "بی‌ستاب و ستابنده"
        );
        assert_eq!(
            apply_replacement("عمرچین نباید عوض بشه", "عمرچی", "اومارچی", true, true, false),
            "عمرچین نباید عوض بشه"
        );
        assert_eq!(
            apply_replacement("سیترمکده نباید عوض بشه", "سیترم", "سیستم", true, true, false),
            "سیترمکده نباید عوض بشه"
        );
        // allow_suffix=false rejects suffixed forms too
        assert_eq!(
            apply_replacement("ترجیحن‌ها", "ترجیحن", "ترجیحاً", true, false, false),
            "ترجیحن‌ها"
        );
        // Valid occurrence AFTER an invalid substring occurrence must still match!
        assert_eq!(
            apply_replacement("دستاب ولی ستاب خوبه", "ستاب", "ستاپ", true, true, false),
            "دستاب ولی ستاپ خوبه"
        );
    }

    #[test]
    fn polish_real_replacements_file_on_history_samples() {
        let rp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/replacements.json");
        if !rp.is_file() {
            return;
        }
        assert!(count_replacements(&rp) >= 30);

        assert_eq!(
            polish_text("یه چیزی مثل ستینگ نداریم برای عمرچی که فونتو عوض کنیم", Some(&rp), None),
            "یه چیزی مثل ستینگ نداریم برای اومارچی که فونتو عوض کنیم"
        );
        assert_eq!(
            polish_text("می‌تونی یه بررسی کنی با ساورجنت کل سیترم رو؟", Some(&rp), None),
            "می‌تونی یه بررسی کنی با ساب‌ایجنت کل سیستم رو؟"
        );
        assert_eq!(
            polish_text("همه رو با سابریجنت پیاده‌سازی کن. اصلا ناین روتر هم حذفش کن. با صاحب ایجنت‌های مختلف", Some(&rp), None),
            "همه رو با ساب‌ایجنت پیاده‌سازی کن. اصلا ناین‌روتر هم حذفش کن. با ساب‌ایجنت‌های مختلف"
        );
        assert_eq!(
            polish_text("بهترین ستاب جهان رو می‌چینیم با ساب انجنت‌های مختلف", Some(&rp), None),
            "بهترین ستاپ جهان رو می‌چینیم با ساب‌ایجنت‌های مختلف"
        );
        assert_eq!(
            polish_text("هیچ سینگل پوینت‌ها فیدر نباید داشته باشه سیستم", Some(&rp), None),
            "هیچ سینگل پوینت آو فیلیر نباید داشته باشه سیستم"
        );
        assert_eq!(
            polish_text("می‌خوام خیلی‌تر تمیزتر و سیلیکون ولی لول‌تر باشه، پایینش ترجیحن.", Some(&rp), None),
            "می‌خوام خیلی ترتمیزتر و سیلیکون‌ولی لول‌تر باشه، پایینش ترجیحاً."
        );
        assert_eq!(
            polish_text("دیتا ویس و اتوپایلیت و اوور فلو و صاحب اینجنت‌های مختلف", Some(&rp), None),
            "دیتابیس و اتوپایلوت و اوورفلو و ساب‌ایجنت‌های مختلف"
        );
        // Colloquial Persian words that must remain untouched
        assert_eq!(
            polish_text("اصلا مهم نیست، هم‌فکر کن، کامنت رو به هم ریپورت بدی", Some(&rp), None),
            "اصلا مهم نیست، هم‌فکر کن، کامنت رو به هم ریپورت بدی"
        );
    }

    #[test]
    fn smart_polish_http_roundtrip_and_chunked() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = r#"{"choices":[{"message":{"content":"سلام اومارچی، همه‌چیز عالیه!"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let url = format!("http://{}/v1/chat/completions", addr);
        let out = smart_polish("سلام عمرچی همه چیز عالیه", &url, "local", Duration::from_secs(2))
            .unwrap();
        assert_eq!(out, "سلام اومارچی، همه‌چیز عالیه!");
        handle.join().unwrap();

        let chunked = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(chunked).unwrap(), b"hello world");
    }

    #[test]
    fn daemon_streaming_and_paste_protocol() {
        use std::os::unix::net::UnixListener;

        let sock_path = std::env::temp_dir().join(format!(
            "shenava_proto_test_{}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            for _ in 0..5 {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut writer = stream;
                let trimmed = line.trim();
                let reply = if trimmed == "PING" {
                    "PONG\n".to_string()
                } else if trimmed == "STREAM_START\t/tmp/rec.wav\tfa\t12" {
                    "OK\n".to_string()
                } else if trimmed == "STREAM_FINISH\t/tmp/rec.wav" {
                    "{\"text\": \"سلام اومارچی\", \"elapsed_s\": 0.09}\n".to_string()
                } else if trimmed == "STREAM_CANCEL" {
                    "OK\n".to_string()
                } else if trimmed == "PASTE\tctrl+v" {
                    "OK\n".to_string()
                } else {
                    format!("{{\"error\": \"unexpected: {trimmed}\"}}\n")
                };
                writer.write_all(reply.as_bytes()).unwrap();
            }
        });

        assert!(ping_daemon(&sock_path));
        assert!(stream_start(&sock_path, Path::new("/tmp/rec.wav"), "fa", 12));
        let (text, el) =
            stream_finish(&sock_path, Path::new("/tmp/rec.wav"), Duration::from_secs(2)).unwrap();
        assert_eq!(text, "سلام اومارچی");
        assert!((el - 0.09).abs() < 1e-6);
        assert!(stream_cancel(&sock_path));
        assert!(paste_daemon(&sock_path, "ctrl+v"));

        server.join().unwrap();
        let _ = fs::remove_file(&sock_path);
    }

    #[test]
    fn ignore_case_and_prefix_boundary_alias() {
        let dir = std::env::temp_dir().join(format!("shenava_repl_alias_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rp = dir.join("replacements.json");
        fs::write(
            &rp,
            r#"[
              {"from": "hyprland", "to": "Hyprland", "word_boundary": true, "ignore_case": true},
              {"from": "ستاب", "to": "ستاپ", "word_boundary": true, "prefix_boundary": true}
            ]"#,
        )
        .unwrap();

        assert_eq!(
            polish_text("run HYPRLAND with myhyprland and ستابش", Some(&rp), None),
            "run Hyprland with myhyprland and ستاپش"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
