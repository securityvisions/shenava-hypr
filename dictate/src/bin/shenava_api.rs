use std::env;
use std::fs::{self, OpenOptions};
use std::hint::black_box;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use shenava_dictate::{engine, json};

const MODEL_ID: &str = "shenava-rizeh-v1.6";
const MAX_CONCURRENT_CONNS: usize = 16;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const ASR_TIMEOUT: Duration = Duration::from_secs(120);

const CORS_HEADERS: &str = "\
Access-Control-Allow-Origin: *\r\n\
Access-Control-Allow-Headers: Authorization, Content-Type, X-API-Key\r\n\
Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n";

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

struct Config {
    bind_addr: String,
    api_key: String,
    sock: PathBuf,
    replacements_path: PathBuf,
    snippets_path: PathBuf,
    default_lang: String,
    beam: u32,
    max_upload_bytes: usize,
    staging_dir: PathBuf,
}

struct ServerState {
    cfg: Config,
    daemon_lock: Mutex<()>,
    active_conns: AtomicUsize,
}

struct ConnGuard {
    state: Arc<ServerState>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.state.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

struct TempFilesGuard {
    paths: Vec<PathBuf>,
}

impl TempFilesGuard {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn track(&mut self, p: PathBuf) {
        self.paths.push(p);
    }
}

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = fs::remove_file(p);
        }
    }
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name_lower: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name_lower)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct MultipartForm {
    file_bytes: Option<Vec<u8>>,
    file_name: Option<String>,
    model: Option<String>,
    language: Option<String>,
    prompt: Option<String>,
    response_format: Option<String>,
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn load_config() -> Result<Config, String> {
    let home = env_nonempty("HOME").unwrap_or_else(|| "/tmp".to_string());
    let xdg_runtime = env_nonempty("XDG_RUNTIME_DIR");

    let bind_addr =
        env_nonempty("SHENAVA_API_BIND").unwrap_or_else(|| "127.0.0.1:8790".to_string());

    let api_key = if let Some(k) = env_nonempty("SHENAVA_API_KEY") {
        k
    } else {
        let key_file = env_nonempty("SHENAVA_API_KEY_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&home).join(".config/shenava-api/api.key"));
        let raw = fs::read_to_string(&key_file).map_err(|e| {
            format!(
                "refusing to start unauthenticated: SHENAVA_API_KEY not set and failed to read {}: {e}",
                key_file.display()
            )
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "refusing to start unauthenticated: API key file {} is empty",
                key_file.display()
            ));
        }
        trimmed.to_string()
    };

    let sock = env_nonempty("SHENAVA_SOCK").map(PathBuf::from).unwrap_or_else(|| {
        let base = xdg_runtime.as_deref().unwrap_or("/tmp");
        PathBuf::from(base).join("shenava-dictate/engine.sock")
    });

    let data_dir = env_nonempty("SHENAVA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".local/share/shenava-hypr")
        });

    let replacements_path = env_nonempty("SHENAVA_REPLACEMENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("replacements.json"));

    let snippets_path = env_nonempty("SHENAVA_SNIPPETS")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("snippets.json"));

    let default_lang = env_nonempty("SHENAVA_LANG").unwrap_or_else(|| "fa".to_string());
    let beam = env_nonempty("SHENAVA_BEAM")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&b| b > 0)
        .unwrap_or(8);

    let max_upload_mb = env_nonempty("SHENAVA_MAX_UPLOAD_MB")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&m| m > 0)
        .unwrap_or(25);
    let max_upload_bytes = max_upload_mb.saturating_mul(1024 * 1024);

    let staging_dir = match xdg_runtime {
        Some(rt) => PathBuf::from(rt).join("shenava-api"),
        None => PathBuf::from("/tmp/shenava-api"),
    };
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("failed to create staging dir {}: {e}", staging_dir.display()))?;
    let _ = fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700));

    Ok(Config {
        bind_addr,
        api_key,
        sock,
        replacements_path,
        snippets_path,
        default_lang,
        beam,
        max_upload_bytes,
        staging_dir,
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ab = if i < a.len() { a[i] } else { 0 };
        let bb = if i < b.len() { b[i] } else { 0 };
        diff |= ab ^ bb;
    }
    black_box(diff) == 0
}

fn is_authorized(headers: &[(String, String)], expected_key: &str) -> bool {
    let expected = expected_key.as_bytes();
    for (k, v) in headers {
        if k == "authorization" {
            let trimmed = v.trim();
            if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                let token = trimmed[7..].trim();
                if constant_time_eq(token.as_bytes(), expected) {
                    return true;
                }
            }
        } else if k == "x-api-key" {
            let token = v.trim();
            if constant_time_eq(token.as_bytes(), expected) {
                return true;
            }
        }
    }
    false
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let head = if status == 204 {
        format!(
            "HTTP/1.1 204 No Content\r\n\
             {CORS_HEADERS}\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 {status} {}\r\n\
             {CORS_HEADERS}\
             Content-Type: {content_type}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            status_reason(status),
            body.len()
        )
    };
    let _ = stream.write_all(head.as_bytes());
    if status != 204 && !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn openai_error_json(message: &str, err_type: &str, code: &str) -> String {
    format!(
        "{{\"error\":{{\"message\":{},\"type\":{},\"param\":null,\"code\":{}}}}}",
        json::escape_string(message),
        json::escape_string(err_type),
        json::escape_string(code),
    )
}

fn write_error(stream: &mut TcpStream, status: u16, message: &str, err_type: &str, code: &str) {
    let body = openai_error_json(message, err_type, code);
    write_response(
        stream,
        status,
        "application/json; charset=utf-8",
        body.as_bytes(),
    );
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_headers(stream: &mut TcpStream) -> Result<(String, String, Vec<(String, String)>, Vec<u8>), (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((400, "HTTP headers too large".to_string()));
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| (400, format!("read error: {e}")))?;
        if n == 0 {
            return Err((400, "unexpected EOF reading headers".to_string()));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| (400, "invalid UTF-8 in HTTP headers".to_string()))?;
    let mut lines = header_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| (400, "missing request line".to_string()))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP method".to_string()))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or_else(|| (400, "missing request target".to_string()))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }

    let leftover = buf[header_end + 4..].to_vec();
    Ok((method, path, headers, leftover))
}

fn read_chunked_body(
    stream: &mut TcpStream,
    initial: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, (u16, String)> {
    let mut raw = initial;
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];

    let read_more = |stream: &mut TcpStream, raw: &mut Vec<u8>, pos: usize, tmp: &mut [u8]| -> Result<(), (u16, String)> {
        if raw.len().saturating_sub(pos) > max_bytes.saturating_add(65536) {
            return Err((413, "Payload too large".to_string()));
        }
        let n = stream
            .read(tmp)
            .map_err(|e| (400, format!("chunked read error: {e}")))?;
        if n == 0 {
            return Err((400, "unexpected EOF in chunked body".to_string()));
        }
        raw.extend_from_slice(&tmp[..n]);
        Ok(())
    };

    loop {
        // Find CRLF terminating chunk size line
        let line_end = loop {
            if let Some(rel) = find_subslice(&raw[pos..], b"\r\n") {
                break pos + rel;
            }
            if raw.len() - pos > 1024 {
                return Err((400, "malformed chunk size line".to_string()));
            }
            read_more(stream, &mut raw, pos, &mut tmp)?;
        };

        let size_str = std::str::from_utf8(&raw[pos..line_end])
            .map_err(|_| (400, "invalid chunk size encoding".to_string()))?;
        let hex_part = size_str.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| (400, format!("invalid chunk size '{hex_part}'")))?;
        pos = line_end + 2;

        if chunk_size == 0 {
            break;
        }
        if out.len().saturating_add(chunk_size) > max_bytes {
            return Err((413, "Payload too large".to_string()));
        }

        let needed = pos.saturating_add(chunk_size).saturating_add(2);
        while raw.len() < needed {
            read_more(stream, &mut raw, pos, &mut tmp)?;
        }

        out.extend_from_slice(&raw[pos..pos + chunk_size]);
        pos += chunk_size;
        if &raw[pos..pos + 2] != b"\r\n" {
            return Err((400, "missing CRLF after chunk data".to_string()));
        }
        pos += 2;

        // Compact consumed bytes to keep memory bounded
        if pos > 65536 {
            raw.drain(..pos);
            pos = 0;
        }
    }

    Ok(out)
}

fn read_fixed_body(
    stream: &mut TcpStream,
    initial: Vec<u8>,
    content_length: usize,
) -> Result<Vec<u8>, (u16, String)> {
    if content_length == 0 {
        return Ok(Vec::new());
    }
    let mut body = Vec::with_capacity(content_length);
    let take = initial.len().min(content_length);
    body.extend_from_slice(&initial[..take]);
    if body.len() < content_length {
        let remaining = content_length - body.len();
        let start = body.len();
        body.resize(content_length, 0);
        stream
            .read_exact(&mut body[start..start + remaining])
            .map_err(|e| (400, format!("failed reading request body: {e}")))?;
    }
    Ok(body)
}

fn extract_boundary(content_type: &str) -> Option<String> {
    let mut parts = content_type.split(';');
    let mime = parts.next()?.trim();
    if !mime.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    for param in parts {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let val = v.trim();
                let unquoted = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    &val[1..val.len() - 1]
                } else {
                    val
                };
                if !unquoted.is_empty() {
                    return Some(unquoted.to_string());
                }
            }
        }
    }
    None
}

fn parse_disposition_param(header_val: &str, key: &str) -> Option<String> {
    for param in header_val.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                let val = v.trim();
                let unquoted = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    &val[1..val.len() - 1]
                } else {
                    val
                };
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn parse_multipart(body: &[u8], boundary: &str) -> Result<MultipartForm, String> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut form = MultipartForm::default();

    let first = find_subslice(body, delim_bytes)
        .ok_or_else(|| "multipart boundary not found in body".to_string())?;
    let mut pos = first + delim_bytes.len();

    loop {
        if pos + 2 <= body.len() && &body[pos..pos + 2] == b"--" {
            break;
        }
        // Skip CRLF or LF after boundary
        if pos + 2 <= body.len() && &body[pos..pos + 2] == b"\r\n" {
            pos += 2;
        } else if pos < body.len() && body[pos] == b'\n' {
            pos += 1;
        } else if pos >= body.len() {
            break;
        }

        // Split part headers from part body (\r\n\r\n or \n\n)
        let (header_end, body_start) = match (
            find_subslice(&body[pos..], b"\r\n\r\n"),
            find_subslice(&body[pos..], b"\n\n"),
        ) {
            (Some(a), Some(b)) => {
                if a <= b {
                    (pos + a, pos + a + 4)
                } else {
                    (pos + b, pos + b + 2)
                }
            }
            (Some(a), None) => (pos + a, pos + a + 4),
            (None, Some(b)) => (pos + b, pos + b + 2),
            (None, None) => return Err("malformed multipart part headers".to_string()),
        };

        let part_headers_str = std::str::from_utf8(&body[pos..header_end])
            .map_err(|_| "invalid UTF-8 in multipart part headers".to_string())?;

        let mut field_name: Option<String> = None;
        let mut file_name: Option<String> = None;
        for line in part_headers_str.lines() {
            let line = line.trim_end_matches('\r');
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    field_name = parse_disposition_param(v.trim(), "name");
                    file_name = parse_disposition_param(v.trim(), "filename");
                }
            }
        }

        // Locate next boundary
        let next_rel = find_subslice(&body[body_start..], delim_bytes)
            .ok_or_else(|| "unterminated multipart part".to_string())?;
        let next_delim_pos = body_start + next_rel;

        // Strip single trailing CRLF or LF immediately preceding the boundary
        let mut part_end = next_delim_pos;
        if part_end >= body_start + 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= body_start + 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }

        let part_data = &body[body_start..part_end];
        if let Some(name) = field_name {
            match name.as_str() {
                "file" => {
                    form.file_bytes = Some(part_data.to_vec());
                    form.file_name = file_name;
                }
                "model" => {
                    form.model = Some(String::from_utf8_lossy(part_data).trim().to_string());
                }
                "language" => {
                    form.language = Some(String::from_utf8_lossy(part_data).trim().to_string());
                }
                "prompt" => {
                    form.prompt = Some(String::from_utf8_lossy(part_data).trim().to_string());
                }
                "response_format" => {
                    form.response_format =
                        Some(String::from_utf8_lossy(part_data).trim().to_string());
                }
                _ => {}
            }
        }

        pos = next_delim_pos + delim_bytes.len();
    }

    Ok(form)
}

/// Fast-path sniffer: returns true iff `bytes` is a valid RIFF/WAVE file with
/// PCM format (1), mono (1 ch), 16000 Hz sample rate, 16 bits/sample, and non-empty `data` chunk.
fn is_pcm16_16khz_mono_wav(bytes: &[u8]) -> bool {
    if bytes.len() < 44 {
        return false;
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return false;
    }

    let mut offset = 12usize;
    let mut fmt_ok = false;
    let mut has_data = false;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let data_start = offset + 8;

        if chunk_id == b"fmt " {
            if chunk_size < 16 || data_start + 16 > bytes.len() {
                return false;
            }
            let audio_format = u16::from_le_bytes([bytes[data_start], bytes[data_start + 1]]);
            let channels = u16::from_le_bytes([bytes[data_start + 2], bytes[data_start + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[data_start + 4],
                bytes[data_start + 5],
                bytes[data_start + 6],
                bytes[data_start + 7],
            ]);
            let bits_per_sample =
                u16::from_le_bytes([bytes[data_start + 14], bytes[data_start + 15]]);

            fmt_ok = audio_format == 1
                && channels == 1
                && sample_rate == 16_000
                && bits_per_sample == 16;
            if !fmt_ok {
                return false;
            }
        } else if chunk_id == b"data" {
            let available = bytes.len().saturating_sub(data_start);
            if chunk_size > 0 && available > 0 {
                has_data = true;
            }
        }

        if fmt_ok && has_data {
            return true;
        }

        let padded = chunk_size.saturating_add(chunk_size & 1);
        let Some(next) = data_start.checked_add(padded) else {
            break;
        };
        if next <= offset {
            break;
        }
        offset = next;
    }

    fmt_ok && has_data
}

fn sanitize_ext(filename: Option<&str>) -> String {
    let Some(name) = filename else {
        return "bin".to_string();
    };
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return "bin".to_string();
    };
    let clean: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.is_empty() {
        "bin".to_string()
    } else {
        clean
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    Ok(())
}

fn map_language(param: Option<&str>, default_lang: &str) -> String {
    let Some(raw) = param else {
        return "fa".to_string();
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" | "fa" | "fas" | "per" | "persian" => "fa".to_string(),
        "en" | "eng" | "english" => "en".to_string(),
        _ => default_lang.to_string(),
    }
}

fn format_timestamp(seconds: f64, sep: char) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    format!("{h:02}:{m:02}:{s:02}{sep}{ms:03}")
}

fn format_transcription_response(
    response_format: Option<&str>,
    text: &str,
    lang: &str,
    elapsed_s: f64,
) -> (&'static str, String) {
    let fmt = response_format
        .unwrap_or("json")
        .trim()
        .to_ascii_lowercase();
    match fmt.as_str() {
        "text" => ("text/plain; charset=utf-8", text.to_string()),
        "verbose_json" => {
            let body = format!(
                "{{\"task\":\"transcribe\",\"language\":{},\"duration\":{:.3},\"text\":{}}}",
                json::escape_string(lang),
                elapsed_s,
                json::escape_string(text),
            );
            ("application/json; charset=utf-8", body)
        }
        "srt" => {
            let end = format_timestamp(elapsed_s.max(1.0), ',');
            let body = format!("1\n00:00:00,000 --> {end}\n{text}\n");
            ("text/plain; charset=utf-8", body)
        }
        "vtt" => {
            let end = format_timestamp(elapsed_s.max(1.0), '.');
            let body = format!("WEBVTT\n\n00:00:00.000 --> {end}\n{text}\n");
            ("text/vtt; charset=utf-8", body)
        }
        _ => {
            let body = format!("{{\"text\":{}}}", json::escape_string(text));
            ("application/json; charset=utf-8", body)
        }
    }
}

fn handle_health(stream: &mut TcpStream, state: &ServerState) -> u16 {
    if engine::ping_daemon(&state.cfg.sock) {
        let body = format!(
            "{{\"ok\":true,\"daemon\":\"ok\",\"model\":{}}}",
            json::escape_string(MODEL_ID)
        );
        write_response(stream, 200, "application/json; charset=utf-8", body.as_bytes());
        200
    } else {
        let body = format!(
            "{{\"ok\":false,\"daemon\":\"down\",\"model\":{}}}",
            json::escape_string(MODEL_ID)
        );
        write_response(stream, 503, "application/json; charset=utf-8", body.as_bytes());
        503
    }
}

fn handle_models(stream: &mut TcpStream) -> u16 {
    let body = format!(
        "{{\"object\":\"list\",\"data\":[\
         {{\"id\":\"whisper-1\",\"object\":\"model\",\"created\":1700000000,\"owned_by\":\"shenava\"}},\
         {{\"id\":\"gpt-4o-transcribe\",\"object\":\"model\",\"created\":1700000000,\"owned_by\":\"shenava\"}},\
         {{\"id\":\"gpt-4o-mini-transcribe\",\"object\":\"model\",\"created\":1700000000,\"owned_by\":\"shenava\"}},\
         {{\"id\":{},\"object\":\"model\",\"created\":1700000000,\"owned_by\":\"shenava\"}}\
         ]}}",
        json::escape_string(MODEL_ID)
    );
    write_response(stream, 200, "application/json; charset=utf-8", body.as_bytes());
    200
}

fn handle_transcription(
    stream: &mut TcpStream,
    req: &HttpRequest,
    state: &ServerState,
    t_req: Instant,
) {
    let input_bytes = req.body.len();
    let Some(ct) = req.header("content-type") else {
        write_error(
            stream,
            400,
            "Missing Content-Type header (expected multipart/form-data)",
            "invalid_request_error",
            "missing_content_type",
        );
        log_transcription(&req.method, &req.path, 400, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
        return;
    };
    let Some(boundary) = extract_boundary(ct) else {
        write_error(
            stream,
            400,
            "Content-Type must be multipart/form-data with a boundary parameter",
            "invalid_request_error",
            "invalid_content_type",
        );
        log_transcription(&req.method, &req.path, 400, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
        return;
    };

    let form = match parse_multipart(&req.body, &boundary) {
        Ok(f) => f,
        Err(e) => {
            write_error(
                stream,
                400,
                &format!("Failed to parse multipart form: {e}"),
                "invalid_request_error",
                "invalid_multipart",
            );
            log_transcription(&req.method, &req.path, 400, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
            return;
        }
    };

    let Some(file_bytes) = form.file_bytes else {
        write_error(
            stream,
            400,
            "Missing required 'file' field in multipart form",
            "invalid_request_error",
            "missing_file",
        );
        log_transcription(&req.method, &req.path, 400, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
        return;
    };
    if file_bytes.is_empty() {
        write_error(
            stream,
            400,
            "Uploaded audio file is empty",
            "invalid_request_error",
            "empty_file",
        );
        log_transcription(&req.method, &req.path, 400, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
        return;
    }

    let pid = std::process::id();
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut temp_guard = TempFilesGuard::new();

    let wav_path = state
        .cfg
        .staging_dir
        .join(format!("req_{pid}_{seq}.wav"));
    temp_guard.track(wav_path.clone());

    let transcode_ms: u128;
    if is_pcm16_16khz_mono_wav(&file_bytes) {
        if let Err(e) = write_private_file(&wav_path, &file_bytes) {
            write_error(
                stream,
                500,
                &format!("Failed to stage audio: {e}"),
                "server_error",
                "staging_failed",
            );
            log_transcription(&req.method, &req.path, 500, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
            return;
        }
        transcode_ms = 0;
    } else {
        let ext = sanitize_ext(form.file_name.as_deref());
        let raw_ext = if ext == "wav" { "in.wav".to_string() } else { ext };
        let in_path = state
            .cfg
            .staging_dir
            .join(format!("req_{pid}_{seq}.{raw_ext}"));
        temp_guard.track(in_path.clone());

        if let Err(e) = write_private_file(&in_path, &file_bytes) {
            write_error(
                stream,
                500,
                &format!("Failed to stage audio: {e}"),
                "server_error",
                "staging_failed",
            );
            log_transcription(&req.method, &req.path, 500, input_bytes, 0, 0, t_req.elapsed().as_millis(), 0);
            return;
        }

        let t_tc = Instant::now();
        let status = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
            .arg(&in_path)
            .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", "-f", "wav"])
            .arg(&wav_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        transcode_ms = t_tc.elapsed().as_millis();

        match status {
            Ok(s) if s.success() => {}
            Ok(_) => {
                write_error(
                    stream,
                    400,
                    "Unsupported or corrupted audio file (ffmpeg transcode failed)",
                    "invalid_request_error",
                    "audio_decode_failed",
                );
                log_transcription(&req.method, &req.path, 400, input_bytes, transcode_ms, 0, t_req.elapsed().as_millis(), 0);
                return;
            }
            Err(e) => {
                write_error(
                    stream,
                    500,
                    &format!("Failed to invoke ffmpeg: {e}"),
                    "server_error",
                    "ffmpeg_unavailable",
                );
                log_transcription(&req.method, &req.path, 500, input_bytes, transcode_ms, 0, t_req.elapsed().as_millis(), 0);
                return;
            }
        }
    }

    let lang = map_language(form.language.as_deref(), &state.cfg.default_lang);

    // Acquire global daemon mutex ONLY for the daemon ASR call.
    let t_asr = Instant::now();
    let asr_res = {
        let _guard = match state.daemon_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        engine::transcribe_daemon(&state.cfg.sock, &wav_path, &lang, state.cfg.beam, ASR_TIMEOUT)
    };
    let asr_ms = t_asr.elapsed().as_millis();

    // Release staged files promptly before formatting/sending
    drop(temp_guard);

    let (raw_text, elapsed_s) = match asr_res {
        Ok(res) => res,
        Err(e) => {
            write_error(
                stream,
                503,
                &format!("ASR engine unavailable or failed: {e}"),
                "server_error",
                "engine_error",
            );
            log_transcription(&req.method, &req.path, 503, input_bytes, transcode_ms, asr_ms, t_req.elapsed().as_millis(), 0);
            return;
        }
    };

    let polished = engine::polish_text(
        &raw_text,
        Some(&state.cfg.replacements_path),
        Some(&state.cfg.snippets_path),
    );
    let char_count = polished.chars().count();

    let (content_type, body) = format_transcription_response(
        form.response_format.as_deref(),
        &polished,
        &lang,
        elapsed_s,
    );
    write_response(stream, 200, content_type, body.as_bytes());
    log_transcription(
        &req.method,
        &req.path,
        200,
        input_bytes,
        transcode_ms,
        asr_ms,
        t_req.elapsed().as_millis(),
        char_count,
    );
}

fn log_transcription(
    method: &str,
    path: &str,
    status: u16,
    input_bytes: usize,
    transcode_ms: u128,
    asr_ms: u128,
    total_ms: u128,
    char_count: usize,
) {
    eprintln!(
        "method={method} path={path} status={status} bytes={input_bytes} transcode_ms={transcode_ms} asr_ms={asr_ms} total_ms={total_ms} chars={char_count}"
    );
}

fn log_simple(method: &str, path: &str, status: u16, total_ms: u128) {
    eprintln!("method={method} path={path} status={status} total_ms={total_ms}");
}

fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>, _guard: ConnGuard) {
    let t_req = Instant::now();
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let (method, path, headers, leftover) = match read_headers(&mut stream) {
        Ok(parsed) => parsed,
        Err((status, msg)) => {
            write_error(&mut stream, status, &msg, "invalid_request_error", "bad_request");
            log_simple("UNKNOWN", "/", status, t_req.elapsed().as_millis());
            return;
        }
    };

    // CORS preflight (no auth required)
    if method == "OPTIONS" {
        write_response(&mut stream, 204, "text/plain", b"");
        log_simple(&method, &path, 204, t_req.elapsed().as_millis());
        return;
    }

    // Health check (no auth required)
    if method == "GET" && path == "/health" {
        let status = handle_health(&mut stream, &state);
        log_simple(&method, &path, status, t_req.elapsed().as_millis());
        return;
    }

    // Constant-time auth check on all other endpoints
    if !is_authorized(&headers, &state.cfg.api_key) {
        write_error(
            &mut stream,
            401,
            "Invalid or missing API key",
            "authentication_error",
            "invalid_api_key",
        );
        log_simple(&method, &path, 401, t_req.elapsed().as_millis());
        return;
    }

    // Pre-check Content-Length before 100-continue
    let content_length: Option<usize> = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());

    if let Some(cl) = content_length {
        if cl > state.cfg.max_upload_bytes {
            write_error(
                &mut stream,
                413,
                "Upload exceeds SHENAVA_MAX_UPLOAD_MB limit",
                "invalid_request_error",
                "payload_too_large",
            );
            log_simple(&method, &path, 413, t_req.elapsed().as_millis());
            return;
        }
    }

    // Handle Expect: 100-continue IMMEDIATELY before reading body
    let expects_continue = headers
        .iter()
        .any(|(k, v)| k == "expect" && v.to_ascii_lowercase().contains("100-continue"));
    if expects_continue && leftover.is_empty() {
        if stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() || stream.flush().is_err() {
            return;
        }
    }

    let is_chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        match read_chunked_body(&mut stream, leftover, state.cfg.max_upload_bytes) {
            Ok(b) => b,
            Err((status, msg)) => {
                let code = if status == 413 { "payload_too_large" } else { "invalid_body" };
                write_error(&mut stream, status, &msg, "invalid_request_error", code);
                log_simple(&method, &path, status, t_req.elapsed().as_millis());
                return;
            }
        }
    } else if let Some(cl) = content_length {
        match read_fixed_body(&mut stream, leftover, cl) {
            Ok(b) => b,
            Err((status, msg)) => {
                write_error(&mut stream, status, &msg, "invalid_request_error", "invalid_body");
                log_simple(&method, &path, status, t_req.elapsed().as_millis());
                return;
            }
        }
    } else {
        Vec::new()
    };

    let req = HttpRequest {
        method,
        path,
        headers,
        body,
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/models") | ("GET", "/models") => {
            let status = handle_models(&mut stream);
            log_simple(&req.method, &req.path, status, t_req.elapsed().as_millis());
        }
        ("POST", "/v1/audio/transcriptions")
        | ("POST", "/audio/transcriptions")
        | ("POST", "/v1/audio/translations") => {
            handle_transcription(&mut stream, &req, &state, t_req);
        }
        (_, "/health")
        | (_, "/v1/models")
        | (_, "/models")
        | (_, "/v1/audio/transcriptions")
        | (_, "/audio/transcriptions")
        | (_, "/v1/audio/translations") => {
            write_error(
                &mut stream,
                405,
                "Method not allowed for this endpoint",
                "invalid_request_error",
                "method_not_allowed",
            );
            log_simple(&req.method, &req.path, 405, t_req.elapsed().as_millis());
        }
        _ => {
            write_error(
                &mut stream,
                404,
                "Unknown endpoint",
                "invalid_request_error",
                "not_found",
            );
            log_simple(&req.method, &req.path, 404, t_req.elapsed().as_millis());
        }
    }
}

fn main() {
    let cfg = match load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("shenava-api startup error: {e}");
            std::process::exit(1);
        }
    };

    let listener = match TcpListener::bind(&cfg.bind_addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("shenava-api failed to bind {}: {e}", cfg.bind_addr);
            std::process::exit(1);
        }
    };

    eprintln!(
        "shenava-api listening on {} (sock={}, lang={}, beam={}, max_upload_mb={})",
        cfg.bind_addr,
        cfg.sock.display(),
        cfg.default_lang,
        cfg.beam,
        cfg.max_upload_bytes / (1024 * 1024)
    );

    let state = Arc::new(ServerState {
        cfg,
        daemon_lock: Mutex::new(()),
        active_conns: AtomicUsize::new(0),
    });

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                eprintln!("shenava-api accept error: {e}");
                continue;
            }
        };

        // Atomically acquire a concurrency slot (max MAX_CONCURRENT_CONNS)
        let mut acquired = false;
        loop {
            let cur = state.active_conns.load(Ordering::Acquire);
            if cur >= MAX_CONCURRENT_CONNS {
                break;
            }
            if state
                .active_conns
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                acquired = true;
                break;
            }
        }

        if !acquired {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            write_error(
                &mut stream,
                503,
                "Server busy (max concurrent connections reached)",
                "server_error",
                "overloaded",
            );
            continue;
        }

        let st = Arc::clone(&state);
        let guard = ConnGuard {
            state: Arc::clone(&state),
        };
        if thread::Builder::new()
            .name("shenava-api-worker".to_string())
            .spawn(move || handle_connection(stream, st, guard))
            .is_err()
        {
            eprintln!("shenava-api failed to spawn worker thread");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_wav(
        audio_format: u16,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
        data: &[u8],
        extra_chunk: Option<(&[u8; 4], &[u8])>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0u32.to_le_bytes()); // placeholder
        out.extend_from_slice(b"WAVE");

        if let Some((id, payload)) = extra_chunk {
            out.extend_from_slice(id);
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                out.push(0);
            }
        }

        let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
        let block_align = channels * (bits_per_sample / 8);
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&audio_format.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());

        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);

        let riff_size = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff_size.to_le_bytes());
        out
    }

    #[test]
    fn test_constant_time_auth() {
        assert!(constant_time_eq(b"secret-key-123", b"secret-key-123"));
        assert!(!constant_time_eq(b"secret-key-123", b"secret-key-124"));
        assert!(!constant_time_eq(b"secret-key-123", b"secret-key-12"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));

        let h_bearer = vec![("authorization".to_string(), "BeArEr  my-secret-token ".to_string())];
        assert!(is_authorized(&h_bearer, "my-secret-token"));
        assert!(!is_authorized(&h_bearer, "wrong-token"));

        let h_xkey = vec![("x-api-key".to_string(), "my-secret-token".to_string())];
        assert!(is_authorized(&h_xkey, "my-secret-token"));
        assert!(!is_authorized(&h_xkey, "other"));

        let h_none: Vec<(String, String)> = vec![];
        assert!(!is_authorized(&h_none, "my-secret-token"));
    }

    #[test]
    fn test_wav_sniffer_positive_and_negative() {
        let pcm = vec![0u8; 640];
        let valid = make_wav(1, 1, 16_000, 16, &pcm, None);
        assert!(is_pcm16_16khz_mono_wav(&valid));

        // Valid WAV with odd-length JUNK chunk before fmt
        let valid_with_junk = make_wav(1, 1, 16_000, 16, &pcm, Some((b"JUNK", b"abc")));
        assert!(is_pcm16_16khz_mono_wav(&valid_with_junk));

        // Wrong sample rate (44100 Hz)
        let bad_rate = make_wav(1, 1, 44_100, 16, &pcm, None);
        assert!(!is_pcm16_16khz_mono_wav(&bad_rate));

        // Stereo (2 channels)
        let stereo = make_wav(1, 2, 16_000, 16, &pcm, None);
        assert!(!is_pcm16_16khz_mono_wav(&stereo));

        // IEEE float (format 3)
        let float_wav = make_wav(3, 1, 16_000, 32, &pcm, None);
        assert!(!is_pcm16_16khz_mono_wav(&float_wav));

        // 24-bit PCM
        let pcm24 = make_wav(1, 1, 16_000, 24, &pcm, None);
        assert!(!is_pcm16_16khz_mono_wav(&pcm24));

        // Empty data chunk
        let empty_data = make_wav(1, 1, 16_000, 16, &[], None);
        assert!(!is_pcm16_16khz_mono_wav(&empty_data));

        // Garbage / non-WAV
        assert!(!is_pcm16_16khz_mono_wav(b"OggS\x00\x02not a wav file"));
        assert!(!is_pcm16_16khz_mono_wav(&[]));
    }

    #[test]
    fn test_multipart_parser() {
        // Quoted boundary + charset
        let ct = "multipart/form-data; boundary=\"----WebKitFormBoundary7MA4YWxkTrZu0gW\"; charset=utf-8";
        let boundary = extract_boundary(ct).unwrap();
        assert_eq!(boundary, "----WebKitFormBoundary7MA4YWxkTrZu0gW");

        // Unquoted boundary
        let ct2 = "multipart/form-data; boundary=abc123";
        assert_eq!(extract_boundary(ct2).as_deref(), Some("abc123"));

        // Binary payload containing NULs and CRLFs
        let binary_audio: Vec<u8> = vec![0x52, 0x49, 0x46, 0x46, 0x00, 0x0d, 0x0a, 0xff, 0x01];
        let mut body = Vec::new();
        body.extend_from_slice(b"------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n");
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
        body.extend_from_slice(b"whisper-1\r\n");
        body.extend_from_slice(b"------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n");
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(b"fa\r\n");
        body.extend_from_slice(b"------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n");
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"response_format\"\r\n\r\n");
        body.extend_from_slice(b"verbose_json\r\n");
        body.extend_from_slice(b"------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n");
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"voice.m4a\"\r\n\
              Content-Type: audio/mp4\r\n\r\n",
        );
        body.extend_from_slice(&binary_audio);
        body.extend_from_slice(b"\r\n------WebKitFormBoundary7MA4YWxkTrZu0gW--\r\n");

        let form = parse_multipart(&body, &boundary).unwrap();
        assert_eq!(form.model.as_deref(), Some("whisper-1"));
        assert_eq!(form.language.as_deref(), Some("fa"));
        assert_eq!(form.response_format.as_deref(), Some("verbose_json"));
        assert_eq!(form.file_name.as_deref(), Some("voice.m4a"));
        assert_eq!(form.file_bytes.as_deref(), Some(binary_audio.as_slice()));

        // LF-only multipart
        let lf_body = b"--b1\nContent-Disposition: form-data; name=\"file\"; filename=\"a.ogg\"\n\nhello\n--b1--\n";
        let lf_form = parse_multipart(lf_body, "b1").unwrap();
        assert_eq!(lf_form.file_name.as_deref(), Some("a.ogg"));
        assert_eq!(lf_form.file_bytes.as_deref(), Some(b"hello".as_slice()));
    }

    #[test]
    fn test_language_mapping_and_response_formatting() {
        assert_eq!(map_language(None, "fa"), "fa");
        assert_eq!(map_language(Some(""), "fa"), "fa");
        assert_eq!(map_language(Some("auto"), "fa"), "fa");
        assert_eq!(map_language(Some("fa"), "en"), "fa");
        assert_eq!(map_language(Some("FAS"), "en"), "fa");
        assert_eq!(map_language(Some("per"), "en"), "fa");
        assert_eq!(map_language(Some("Persian"), "en"), "fa");
        assert_eq!(map_language(Some("en"), "fa"), "en");
        assert_eq!(map_language(Some("ENG"), "fa"), "en");
        assert_eq!(map_language(Some("English"), "fa"), "en");
        assert_eq!(map_language(Some("de"), "fa"), "fa");

        // json (default)
        let (ct, body) = format_transcription_response(None, "سلام \"دنیا\"", "fa", 0.42);
        assert_eq!(ct, "application/json; charset=utf-8");
        let parsed = json::parse(&body).unwrap();
        assert_eq!(parsed.get("text").and_then(|v| v.as_str()), Some("سلام \"دنیا\""));

        // text
        let (ct, body) = format_transcription_response(Some("text"), "سلام دنیا", "fa", 0.42);
        assert_eq!(ct, "text/plain; charset=utf-8");
        assert_eq!(body, "سلام دنیا");

        // verbose_json
        let (ct, body) = format_transcription_response(Some("verbose_json"), "سلام", "fa", 1.25);
        assert_eq!(ct, "application/json; charset=utf-8");
        let parsed = json::parse(&body).unwrap();
        assert_eq!(parsed.get("task").and_then(|v| v.as_str()), Some("transcribe"));
        assert_eq!(parsed.get("language").and_then(|v| v.as_str()), Some("fa"));
        assert_eq!(parsed.get("duration").and_then(|v| v.as_f64()), Some(1.25));
        assert_eq!(parsed.get("text").and_then(|v| v.as_str()), Some("سلام"));

        // srt & vtt
        let (ct_srt, srt) = format_transcription_response(Some("srt"), "سلام", "fa", 2.5);
        assert_eq!(ct_srt, "text/plain; charset=utf-8");
        assert!(srt.starts_with("1\n00:00:00,000 --> 00:00:02,500\nسلام\n"));

        let (ct_vtt, vtt) = format_transcription_response(Some("vtt"), "سلام", "fa", 2.5);
        assert_eq!(ct_vtt, "text/vtt; charset=utf-8");
        assert!(vtt.starts_with("WEBVTT\n\n00:00:00.000 --> 00:00:02.500\nسلام\n"));
    }
}
