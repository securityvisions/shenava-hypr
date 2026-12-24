mod history;
mod hypr;
mod pill;
mod sys;
mod uinput;

use shenava_dictate::{engine, json};

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HELP_TEXT: &str = "\
shenava-dictate — ultra-fast offline Persian+English dictation (Shenava Rizeh v1.6)

Usage:
  shenava-dictate              toggle recording / transcribe + paste
  shenava-dictate toggle       toggle recording / transcribe + paste
  shenava-dictate smart-toggle toggle recording with Smart Mode LLM polish
  shenava-dictate start        start recording (Push-to-Talk key press)
  shenava-dictate stop         stop and transcribe (Push-to-Talk key release)
  shenava-dictate smart-stop   stop and transcribe with Smart Mode LLM polish
  shenava-dictate cancel       drop the active recording
  shenava-dictate status       print recording state (recording / idle)
  shenava-dictate last         re-paste the last dictation transcript
  shenava-dictate history [N]  show last N dictation transcripts (default 10)
  shenava-dictate doctor       check daemon, v1.6 model, mic_clean, uinput, bindings
  shenava-dictate file <path> [lang]
                               transcribe an existing audio/video file and paste it
  shenava-dictate --smart ...  enable optional local LLM Smart Mode for this run
  shenava-dictate --help       show this help message

Environment:
  SHENAVA_BIN            shenava CLI fallback path
  SHENAVA_LANG           transcription language (default: fa)
  SHENAVA_BEAM           beam width (default: 16)
  SHENAVA_FAST           set to 1 to skip KenLM in CLI fallback mode
  SHENAVA_SOURCE         PipeWire source (auto-prefers mic_clean if present)
  SHENAVA_TAIL           tail buffer in seconds before stopping (default: 0.07)
  SHENAVA_MIN_SECONDS    minimum recording duration in seconds (default: 0.35)
  SHENAVA_MAX_SECONDS    auto-stop safety limit in seconds (default: 300)
  SHENAVA_TIMEOUT        transcription timeout in seconds (default: 180)
  SHENAVA_CLIP_DELAY_MS  post wl-copy settle delay in ms (default: 20)
  SHENAVA_PILL           live Wayland waveform (default: 1, set 0 for notifications)
  SHENAVA_SOUND          audio cues enabled (default: 1, set 0 to mute)
  SHENAVA_HOTWORDS       hotwords file path
  SHENAVA_REPLACEMENTS   replacements JSON file path
  SHENAVA_SNIPPETS       snippets JSON file path
  SHENAVA_SMART          set to 1 for local OpenAI-compatible LLM polish (default: 0)
  SHENAVA_LLM_URL        Smart Mode endpoint (default: http://127.0.0.1:8787/v1/chat/completions)
  SHENAVA_LLM_MODEL      Smart Mode model name (default: default)
  SHENAVA_LLM_TIMEOUT_MS Smart Mode timeout in ms (default: 2500)
  SHENAVA_LOG            log file path (empty to disable)";

struct Config {
    self_exe: PathBuf,
    asset_dir: PathBuf,
    runtime: PathBuf,
    sock: PathBuf,
    wav: PathBuf,
    pidfile: PathBuf,
    watchdog_pidfile: PathBuf,
    startfile: PathBuf,
    lockfile: PathBuf,
    prevclip: PathBuf,
    prevclip_mime: PathBuf,
    pasted_file: PathBuf,
    history: PathBuf,
    log_path: Option<PathBuf>,
    lang_code: String,
    beam: u32,
    min_seconds: f64,
    tail_seconds: f64,
    max_seconds: u64,
    timeout_secs: u64,
    clip_delay_ms: u64,
    sound_enabled: bool,
    replacements_path: PathBuf,
    snippets_path: PathBuf,
    hotwords_path: PathBuf,
    fast: bool,
    smart: bool,
    llm_url: String,
    llm_model: String,
    llm_timeout_ms: u64,
    source_override: String,
}

impl Config {
    fn load() -> Self {
        let raw_exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("shenava-dictate"));
        let self_exe = fs::canonicalize(&raw_exe).unwrap_or(raw_exe);
        let asset_dir = find_asset_dir(&self_exe);

        let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let xdg_runtime = env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/tmp".to_string());
        let xdg_state = env::var("XDG_STATE_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{home}/.local/state"));

        let runtime = PathBuf::from(xdg_runtime).join("shenava-dictate");
        let state = PathBuf::from(xdg_state).join("shenava-dictate");
        let _ = fs::create_dir_all(&runtime);
        let _ = fs::create_dir_all(&state);
        sys::chmod_path(&state, 0o700);

        let log_path = match env::var("SHENAVA_LOG") {
            Ok(v) if v.is_empty() => None,
            Ok(v) => Some(PathBuf::from(v)),
            Err(_) => Some(runtime.join("dict.log")),
        };

        let lang_code = env_nonempty("SHENAVA_LANG").unwrap_or_else(|| "fa".to_string());
        let beam = env_nonempty("SHENAVA_BEAM")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(16);
        let min_seconds = env_nonempty("SHENAVA_MIN_SECONDS")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.35);
        let tail_seconds = env_nonempty("SHENAVA_TAIL")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.07);
        let max_seconds = env_nonempty("SHENAVA_MAX_SECONDS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(300);
        let timeout_secs = env_nonempty("SHENAVA_TIMEOUT")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(180);
        let clip_delay_ms = env_nonempty("SHENAVA_CLIP_DELAY_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(20);
        let sound_enabled = env_nonempty("SHENAVA_SOUND").unwrap_or_else(|| "1".to_string()) == "1";
        let fast = env_nonempty("SHENAVA_FAST").unwrap_or_else(|| "0".to_string()) == "1";
        let smart = env_nonempty("SHENAVA_SMART").unwrap_or_else(|| "0".to_string()) == "1";
        let llm_url = env_nonempty("SHENAVA_LLM_URL")
            .unwrap_or_else(|| "http://127.0.0.1:8787/v1/chat/completions".to_string());
        let llm_model =
            env_nonempty("SHENAVA_LLM_MODEL").unwrap_or_else(|| "default".to_string());
        let llm_timeout_ms = env_nonempty("SHENAVA_LLM_TIMEOUT_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2500);
        let source_override = env_nonempty("SHENAVA_SOURCE").unwrap_or_default();

        let replacements_path = env_nonempty("SHENAVA_REPLACEMENTS")
            .map(PathBuf::from)
            .unwrap_or_else(|| asset_dir.join("replacements.json"));
        let snippets_path = env_nonempty("SHENAVA_SNIPPETS")
            .map(PathBuf::from)
            .unwrap_or_else(|| asset_dir.join("snippets.json"));
        let hotwords_path = env_nonempty("SHENAVA_HOTWORDS")
            .map(PathBuf::from)
            .unwrap_or_else(|| asset_dir.join("hotwords.txt"));

        Self {
            self_exe,
            asset_dir,
            sock: runtime.join("engine.sock"),
            wav: runtime.join("rec.wav"),
            pidfile: runtime.join("rec.pid"),
            watchdog_pidfile: runtime.join("watchdog.pid"),
            startfile: runtime.join("start.epoch"),
            lockfile: runtime.join("state.lock"),
            prevclip: runtime.join("prev.clip"),
            prevclip_mime: runtime.join("prev.mime"),
            pasted_file: runtime.join("pasted.txt"),
            history: state.join("history.jsonl"),
            runtime,
            log_path,
            lang_code,
            beam,
            min_seconds,
            tail_seconds,
            max_seconds,
            timeout_secs,
            clip_delay_ms,
            sound_enabled,
            replacements_path,
            snippets_path,
            hotwords_path,
            fast,
            smart,
            llm_url,
            llm_model,
            llm_timeout_ms,
            source_override,
        }
    }

    fn log(&self, msg: &str) {
        let Some(ref path) = self.log_path else {
            return;
        };
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() > 200_000 {
                if let Ok(content) = fs::read_to_string(path) {
                    let lines: Vec<&str> = content.lines().collect();
                    let start = lines.len().saturating_sub(400);
                    let trimmed = format!("{}\n", lines[start..].join("\n"));
                    let tmp = path.with_extension("log.tmp");
                    if OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .mode(0o600)
                        .open(&tmp)
                        .and_then(|mut f| f.write_all(trimmed.as_bytes()))
                        .is_ok()
                    {
                        let _ = fs::rename(&tmp, path);
                    }
                }
            }
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
        {
            let _ = writeln!(f, "{} {msg}", sys::local_hms());
        }
    }

    fn play_cue(&self, name: &str) {
        if !self.sound_enabled {
            return;
        }
        let path = self.asset_dir.join("sounds").join(format!("{name}.wav"));
        if !path.is_file() {
            return;
        }
        let mut cmd = Command::new("pw-play");
        cmd.arg("--volume")
            .arg("0.35")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                sys::detach_session();
                Ok(())
            });
        }
        let _ = cmd.spawn();
    }

    fn pick_source(&self) -> String {
        if !self.source_override.is_empty() {
            return self.source_override.clone();
        }
        let Ok(out) = Command::new("pactl")
            .args(["list", "sources", "short"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return String::new();
        };
        if !out.status.success() {
            return String::new();
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut has_clean = false;
        for line in stdout.lines() {
            let mut cols = line.split_whitespace();
            let _idx = cols.next();
            match cols.next() {
                Some("mic_asr") => return "mic_asr".to_string(),
                Some("mic_clean") => has_clean = true,
                _ => {}
            }
        }
        if has_clean {
            return "mic_clean".to_string();
        }
        String::new()
    }

    fn running_pid(&self) -> Option<i32> {
        let raw = fs::read_to_string(&self.pidfile).ok()?;
        let pid: i32 = raw.trim().parse().ok()?;
        if pid <= 1 || !sys::pid_alive(pid) {
            return None;
        }
        if !sys::proc_cmdline_contains(pid, "pw-record") {
            return None;
        }
        Some(pid)
    }

    fn stop_watchdog(&self) {
        if let Ok(raw) = fs::read_to_string(&self.watchdog_pidfile) {
            if let Ok(wpid) = raw.trim().parse::<i32>() {
                if wpid > 1
                    && sys::pid_alive(wpid)
                    && sys::proc_cmdline_contains(wpid, "__watchdog")
                {
                    sys::send_signal(wpid, sys::SIGTERM);
                }
            }
        }
        let _ = fs::remove_file(&self.watchdog_pidfile);
    }

    fn shenava_bin(&self) -> Option<PathBuf> {
        if let Some(p) = env_nonempty("SHENAVA_BIN") {
            let pb = PathBuf::from(p);
            if is_executable(&pb) {
                return Some(pb);
            }
        }
        if let Some(pb) = find_in_path("shenava") {
            return Some(pb);
        }
        let home = env::var("HOME").unwrap_or_default();
        for cand in [
            PathBuf::from(format!("{home}/.local/bin/shenava")),
            PathBuf::from("/usr/local/bin/shenava"),
        ] {
            if is_executable(&cand) {
                return Some(cand);
            }
        }
        None
    }

    fn backup_clipboard(&self) {
        backup_clipboard_to(&self.prevclip, &self.prevclip_mime);
    }

    fn restore_clipboard_async(&self, pasted_text: &str) {
        let has_prev = fs::metadata(&self.prevclip).map(|m| m.len() > 0).unwrap_or(false)
            && fs::metadata(&self.prevclip_mime)
                .map(|m| m.len() > 0)
                .unwrap_or(false);
        if !has_prev {
            let _ = fs::remove_file(&self.prevclip);
            let _ = fs::remove_file(&self.prevclip_mime);
            return;
        }
        if write_private(&self.pasted_file, pasted_text.as_bytes()).is_err() {
            let _ = fs::remove_file(&self.prevclip);
            let _ = fs::remove_file(&self.prevclip_mime);
            return;
        }
        let mut cmd = Command::new(&self.self_exe);
        cmd.arg("__restore-clip")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                sys::detach_session();
                Ok(())
            });
        }
        let _ = cmd.spawn();
    }

    fn start_recording(&self) -> i32 {
        self.log("start");
        self.stop_watchdog();
        let _ = fs::remove_file(&self.wav);
        let _ = fs::remove_file(&self.pidfile);
        let _ = fs::remove_file(&self.prevclip);
        let _ = fs::remove_file(&self.prevclip_mime);

        let src = self.pick_source();
        let mut cmd = Command::new("pw-record");
        cmd.args(["--rate", "16000", "--channels", "1", "--format", "s16"]);
        // Request fresh PCM at least once per 60 Hz visual frame.
        if env::var("SHENAVA_PILL").as_deref() != Ok("0") {
            cmd.arg("--latency=16ms");
        }
        if !src.is_empty() {
            cmd.arg("--target").arg(&src);
        }
        cmd.arg(&self.wav)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                sys::detach_session();
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                self.play_cue("err");
                hypr::notify("mic unavailable (pw-record failed)", 4000, "rgb(235,87,87)");
                return 1;
            }
        };
        let pid = child.id() as i32;
        let _ = write_private(&self.pidfile, format!("{pid}\n").as_bytes());
        let _ = write_private(&self.startfile, format!("{:.9}\n", now_epoch()).as_bytes());

        // Verify pw-record didn't exit immediately (fast 5ms x 4 loop until rec.wav appears)
        let mut died = false;
        for _ in 0..4 {
            if matches!(child.try_wait(), Ok(Some(_))) || !sys::pid_alive(pid) {
                died = true;
                break;
            }
            if self.wav.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if !died && (matches!(child.try_wait(), Ok(Some(_))) || !sys::pid_alive(pid)) {
            died = true;
        }
        if died {
            let _ = fs::remove_file(&self.pidfile);
            let _ = fs::remove_file(&self.startfile);
            self.play_cue("err");
            hypr::notify("mic unavailable (pw-record failed)", 4000, "rgb(235,87,87)");
            return 1;
        }

        self.play_cue("start");
        let src_disp = if src.is_empty() { "default" } else { &src };

        // The watchdog launches and supervises the optional Wayland renderer.
        let mut wd = Command::new(&self.self_exe);
        wd.arg("__watchdog")
            .arg(pid.to_string())
            .arg(self.max_seconds.to_string())
            .arg(src_disp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            wd.pre_exec(|| {
                sys::detach_session();
                Ok(())
            });
        }
        if let Ok(wd_child) = wd.spawn() {
            let _ = write_private(
                &self.watchdog_pidfile,
                format!("{}\n", wd_child.id()).as_bytes(),
            );
        } else {
            hypr::notify(
                "● recording — Win+Alt+D stop · Win+Alt+X cancel",
                6000,
                "rgb(245,165,36)",
            );
        }

        // Notify warm daemon to begin live streaming ASR (non-fatal, 250ms cap).
        if self.sock.exists()
            && engine::stream_start(&self.sock, &self.wav, &self.lang_code, self.beam)
        {
            self.log("stream_start ok");
        }

        0
    }

    fn stop_recording(&self) -> i32 {
        self.log("stop");
        self.stop_watchdog();

        let Some(pid) = self.running_pid() else {
            let _ = fs::remove_file(&self.pidfile);
            let _ = fs::remove_file(&self.startfile);
            return 1;
        };
        let start_ts: f64 = fs::read_to_string(&self.startfile)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0.0);

        if self.tail_seconds > 0.0 {
            thread::sleep(Duration::from_secs_f64(self.tail_seconds));
        }

        let mut visual = pill::Processing::begin(self, pid);
        sys::send_signal(pid, sys::SIGINT);
        for _ in 0..200 {
            if !sys::pid_alive(pid) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if sys::pid_alive(pid) {
            sys::send_signal(pid, sys::SIGKILL);
        }

        let _ = fs::remove_file(&self.pidfile);
        let _ = fs::remove_file(&self.startfile);
        if visual.is_none() {
            hypr::dismiss_notify();
        }

        let elapsed = (now_epoch() - start_ts).max(0.0);
        if elapsed < self.min_seconds {
            if self.sock.exists() {
                let _ = engine::stream_cancel(&self.sock);
            }
            let _ = fs::remove_file(&self.wav);
            self.play_cue("err");
            hypr::notify(
                &format!("too short ({elapsed:.2}s)"),
                2000,
                "rgb(235,87,87)",
            );
            return 1;
        }
        if !fs::metadata(&self.wav)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            if self.sock.exists() {
                let _ = engine::stream_cancel(&self.sock);
            }
            self.play_cue("err");
            hypr::notify("empty recording", 2000, "rgb(235,87,87)");
            return 1;
        }

        self.play_cue("stop");
        self.transcribe_and_paste(&self.wav, &self.lang_code, visual.as_mut())
    }

    fn transcribe_and_paste(
        &self,
        audio_path: &Path,
        lang: &str,
        visual: Option<&mut pill::Processing>,
    ) -> i32 {
        self.log(&format!("transcribe {}", audio_path.display()));
        if visual.is_none() {
            hypr::notify("⚡ transcribing…", 15000, "rgb(136,192,208)");
        }

        let timeout = Duration::from_secs(self.timeout_secs);
        let replacements = Some(self.replacements_path.as_path());
        let snippets = Some(self.snippets_path.as_path());
        let is_temp_wav = audio_path == self.wav;

        // Overlap clipboard backup with ASR transcription when dictating live.
        let clip_handle = if is_temp_wav {
            let prev = self.prevclip.clone();
            let mime = self.prevclip_mime.clone();
            Some(thread::spawn(move || backup_clipboard_to(&prev, &mime)))
        } else {
            None
        };

        let daemon_res = if self.sock.exists() {
            if is_temp_wav {
                match engine::stream_finish(&self.sock, audio_path, timeout) {
                    Ok(ok) => {
                        self.log(&format!("stream ok ({:.2}s)", ok.1));
                        Ok((ok.0, ok.1, true))
                    }
                    Err(_) => engine::transcribe_daemon(
                        &self.sock,
                        audio_path,
                        lang,
                        self.beam,
                        timeout,
                    )
                    .map(|(t, el)| (t, el, false)),
                }
            } else {
                engine::transcribe_daemon(&self.sock, audio_path, lang, self.beam, timeout)
                    .map(|(t, el)| (t, el, false))
            }
        } else {
            Err("socket missing".to_string())
        };

        let (mut text, elapsed_s) = match daemon_res {
            Ok((raw, el, streamed)) => {
                let polished = engine::polish_text(&raw, replacements, snippets);
                if !streamed {
                    self.log(&format!("daemon ok ({el:.2}s)"));
                }
                (polished, el)
            }
            Err(_) => {
                let Some(bin) = self.shenava_bin() else {
                    if let Some(h) = clip_handle {
                        let _ = h.join();
                    }
                    if is_temp_wav {
                        let _ = fs::remove_file(&self.wav);
                    }
                    if visual.is_none() {
                        hypr::dismiss_notify();
                    }
                    self.play_cue("err");
                    hypr::notify("shenava not found", 4000, "rgb(235,87,87)");
                    return 1;
                };
                match engine::transcribe_cli(
                    &bin,
                    audio_path,
                    lang,
                    self.beam,
                    self.fast,
                    Some(&self.hotwords_path),
                    timeout,
                ) {
                    Ok((raw, el)) => {
                        let polished = engine::polish_text(&raw, replacements, snippets);
                        self.log(&format!("cli fallback ok ({el:.2}s)"));
                        (polished, el)
                    }
                    Err(_) => (String::new(), 0.0),
                }
            }
        };

        if is_temp_wav {
            let _ = fs::remove_file(&self.wav);
        }

        if self.smart && !text.trim().is_empty() {
            match engine::smart_polish(
                &text,
                &self.llm_url,
                &self.llm_model,
                Duration::from_millis(self.llm_timeout_ms),
            ) {
                Ok(smart_text) => {
                    self.log("smart polish ok");
                    text = smart_text;
                }
                Err(e) => {
                    self.log(&format!("smart fallback ({e})"));
                }
            }
        }

        let already_backed_up = if let Some(h) = clip_handle {
            let _ = h.join();
            true
        } else {
            false
        };

        if text.trim().is_empty() {
            if visual.is_none() {
                hypr::dismiss_notify();
            }
            self.play_cue("err");
            hypr::notify("no speech heard", 2500, "rgb(235,87,87)");
            return 1;
        }

        let char_count = text.chars().count();
        self.log(&format!("text={char_count} chars ({elapsed_s:.2}s)"));
        history::save_history(&self.history, &text);
        self.insert_text(&text, Some(elapsed_s), visual, already_backed_up)
    }

    fn insert_text(
        &self,
        text: &str,
        elapsed_s: Option<f64>,
        visual: Option<&mut pill::Processing>,
        already_backed_up: bool,
    ) -> i32 {
        if !already_backed_up {
            self.backup_clipboard();
        }

        let copied = Command::new("wl-copy")
            .arg("--")
            .arg(text)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        if !copied {
            if visual.is_none() {
                hypr::dismiss_notify();
            }
            self.play_cue("err");
            hypr::notify("clipboard failed", 2500, "rgb(235,87,87)");
            return 1;
        }

        if self.clip_delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.clip_delay_ms));
        }

        let win = hypr::active_window_class();
        let chord = if hypr::is_terminal_class(&win) {
            "ctrl+shift+v"
        } else {
            "ctrl+v"
        };

        if visual.is_none() {
            hypr::dismiss_notify();
        }
        let daemon_pasted = self.sock.exists() && engine::paste_daemon(&self.sock, chord);
        let pasted = if daemon_pasted {
            self.log(&format!("paste daemon ok ({chord})"));
            true
        } else {
            let local_ok = uinput::send_keys(chord);
            self.log(&format!("paste local {local_ok} ({chord})"));
            local_ok
        };
        if !pasted {
            self.play_cue("done");
            hypr::notify("copied — press Ctrl+V", 3000, "rgb(245,165,36)");
            let _ = fs::remove_file(&self.prevclip);
            let _ = fs::remove_file(&self.prevclip_mime);
            return 0;
        }

        self.play_cue("done");
        let char_count = text.chars().count();
        if let Some(visual) = visual {
            visual.pasted();
        } else {
            match elapsed_s {
                Some(el) => hypr::notify(
                    &format!("✓ pasted {char_count} chars ({el:.2}s)"),
                    1800,
                    "rgb(163,190,140)",
                ),
                None => hypr::notify(
                    &format!("✓ pasted {char_count} chars"),
                    1800,
                    "rgb(163,190,140)",
                ),
            }
        }

        self.restore_clipboard_async(text);
        0
    }

    fn cmd_cancel(&self) -> i32 {
        if self.sock.exists() {
            let _ = engine::stream_cancel(&self.sock);
        }
        self.stop_watchdog();
        let mut shown = false;
        if let Some(pid) = self.running_pid() {
            shown = pill::cancel(self, pid);
            sys::send_signal(pid, sys::SIGINT);
            for _ in 0..30 {
                if !sys::pid_alive(pid) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            if sys::pid_alive(pid) {
                sys::send_signal(pid, sys::SIGKILL);
            }
        }
        let _ = fs::remove_file(&self.pidfile);
        let _ = fs::remove_file(&self.wav);
        let _ = fs::remove_file(&self.startfile);
        self.play_cue("err");
        if !shown {
            hypr::dismiss_notify();
            hypr::notify("cancelled", 1500, "rgb(235,87,87)");
        }
        0
    }

    fn cmd_last(&self) -> i32 {
        match history::read_last(&self.history) {
            Some(text) => self.insert_text(&text, None, None, false),
            None => {
                hypr::notify("no dictation history", 2000, "rgb(235,87,87)");
                1
            }
        }
    }

    fn cmd_history(&self, n: usize) -> i32 {
        let entries = history::read_recent(&self.history, n);
        if entries.is_empty() {
            println!("No dictation history yet.");
            return 0;
        }
        for (ts, text) in entries {
            println!("[{ts}] {text}");
        }
        0
    }

    fn cmd_doctor(&self) -> i32 {
        let mut ok = true;
        let mut check = |label: &str, pass: bool| {
            if pass {
                println!("  ok    {label}");
            } else {
                println!("  FAIL  {label}");
                ok = false;
            }
        };

        let home = env::var("HOME").unwrap_or_default();
        println!("shenava-dictate doctor (v1.6 turbo — native Rust)");

        let daemon_ok = self.sock.exists() && engine::ping_daemon(&self.sock);
        check("warm daemon (PING)", daemon_ok);
        if daemon_ok {
            if self.running_pid().is_some() {
                println!("        streaming+paste: skipped probe (recording active)");
            } else if engine::stream_cancel(&self.sock) {
                println!("  ok    daemon streaming+paste protocol");
            } else {
                println!("  info  daemon streaming+paste (legacy batch-only; fallback active)");
            }
        }

        let bin = self.shenava_bin();
        check("shenava binary", bin.is_some());
        println!(
            "        {}",
            bin.as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "missing".to_string())
        );

        let model_dir = env::var("SHENAVA_MODEL_DIR")
            .unwrap_or_else(|_| format!("{home}/.local/share/shenava-hypr/models"));
        let model_ok = Path::new(&format!("{model_dir}/shenava-rizeh-v1.6.tzf")).is_file();
        check("shenava v1.6 model", model_ok);

        let lm_ok = Path::new(&format!("{model_dir}/lm/shenava-fa-wiki-4gram.bin")).is_file()
            || Path::new(&format!("{model_dir}/lm/shenava-fa-lit-3gram-66mb.bin")).is_file();
        check("KenLM language model", lm_ok);

        let hw_count = engine::count_hotwords(&self.hotwords_path);
        if hw_count == 0 {
            println!("  ok    hotwords disabled (repo default)");
        } else {
            println!("  ok    hotwords loaded ({hw_count} terms)");
        }

        let repl_count = engine::count_replacements(&self.replacements_path);
        check(
            &format!("replacements loaded ({repl_count} rules)"),
            repl_count > 0,
        );

        println!(
            "  info  settings: lang={} beam={} tail={:.0}ms clip_delay={}ms smart={}",
            self.lang_code,
            self.beam,
            self.tail_seconds * 1000.0,
            self.clip_delay_ms,
            if self.smart { "on" } else { "off" }
        );

        let src = self.pick_source();
        let src_disp = if src.is_empty() { "default" } else { &src };
        let pactl_ok = Command::new("pactl")
            .arg("info")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| {
                o.status.success()
                    && String::from_utf8_lossy(&o.stdout).contains("Default Source")
            })
            .unwrap_or(false);
        check(&format!("microphone source ({src_disp})"), pactl_ok);

        check("uinput access (native ioctl)", uinput::uinput_writable());

        let pw_ok = find_in_path("pw-record").is_some() && find_in_path("pw-play").is_some();
        check("pw-record & pw-play", pw_ok);

        check("hyprland IPC & bindings", hypr::has_dictate_binding());

        let clip_ok = find_in_path("wl-copy").is_some() && find_in_path("wl-paste").is_some();
        check("clipboard tools", clip_ok);

        let runtime_ok = self.runtime.is_dir()
            && OpenOptions::new()
                .create(true)
                .write(true)
                .open(self.runtime.join(".probe"))
                .map(|_| {
                    let _ = fs::remove_file(self.runtime.join(".probe"));
                    true
                })
                .unwrap_or(false);
        check("runtime dir", runtime_ok);

        if ok {
            println!("all good");
            0
        } else {
            println!("problems above");
            1
        }
    }

    fn cmd_watchdog(&self, pid: i32, max_s: u64, src_disp: &str) -> i32 {
        let mut renderer = pill::launch(self, pid);
        let start = std::time::Instant::now();
        let limit = Duration::from_secs(max_s);
        let mut fallback = false;
        loop {
            let elapsed = start.elapsed();
            let current = fs::read_to_string(&self.pidfile)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok());
            if current != Some(pid) || !sys::proc_cmdline_contains(pid, "pw-record") {
                return 0;
            }
            if elapsed >= limit {
                break;
            }
            if let Some(child) = renderer.as_mut() {
                if !matches!(child.try_wait(), Ok(None)) {
                    self.log("pill unavailable, falling back to notifications");
                    renderer = None;
                }
            }
            let mut step = Duration::from_secs(5);
            if renderer.is_none() {
                let sec = elapsed.as_secs();
                let (m, s) = (sec / 60, sec % 60);
                if fallback {
                    hypr::dismiss_notify();
                }
                fallback = true;
                hypr::notify(
                    &format!(
                        "● recording {m}:{s:02} ({src_disp}) — Win+Alt+D stop · Win+Alt+X cancel"
                    ),
                    6000,
                    "rgb(245,165,36)",
                );
            } else if elapsed < Duration::from_millis(400) {
                // Catch startup errors promptly, then sleep between liveness checks.
                step = Duration::from_millis(400);
            }
            thread::sleep(step.min(limit - elapsed));
        }
        // Max duration reached -> auto-stop
        let _ = Command::new(&self.self_exe)
            .arg("stop")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        0
    }

    fn cmd_restore_clip(&self) -> i32 {
        thread::sleep(Duration::from_millis(450));
        let pasted = fs::read(&self.pasted_file).ok();
        let mime = fs::read_to_string(&self.prevclip_mime).ok();

        if let (Some(pasted_bytes), Some(mime_str)) = (pasted, mime) {
            if let Ok(cur) = Command::new("wl-paste")
                .arg("--no-newline")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                if cur.status.success() && cur.stdout == pasted_bytes {
                    if let Ok(prev_file) = File::open(&self.prevclip) {
                        let _ = Command::new("wl-copy")
                            .args(["--type", mime_str.trim()])
                            .stdin(Stdio::from(prev_file))
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }

        let _ = fs::remove_file(&self.prevclip);
        let _ = fs::remove_file(&self.prevclip_mime);
        let _ = fs::remove_file(&self.pasted_file);
        0
    }
}

fn backup_clipboard_to(prevclip: &Path, prevclip_mime: &Path) {
    let _ = fs::remove_file(prevclip);
    let _ = fs::remove_file(prevclip_mime);

    let Ok(out) = Command::new("wl-paste")
        .arg("--list-types")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let types_str = String::from_utf8_lossy(&out.stdout);
    let candidates = [
        "image/png",
        "image/jpeg",
        "image/webp",
        "text/plain;charset=utf-8",
        "text/plain",
    ];
    let mut chosen = None;
    for cand in candidates {
        if types_str.lines().any(|l| l == cand) {
            chosen = Some(cand);
            break;
        }
    }
    let Some(mime) = chosen else {
        return;
    };

    let Ok(data) = Command::new("wl-paste")
        .args(["--type", mime, "--no-newline"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    if !data.status.success() || data.stdout.is_empty() {
        return;
    }
    if write_private(prevclip, &data.stdout).is_ok()
        && write_private(prevclip_mime, mime.as_bytes()).is_ok()
    {
        return;
    }
    let _ = fs::remove_file(prevclip);
    let _ = fs::remove_file(prevclip_mime);
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn find_asset_dir(exe: &Path) -> PathBuf {
    let mut dir = exe.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    for _ in 0..4 {
        if dir.join("sounds").is_dir() || dir.join("snippets.json").is_file() {
            return dir;
        }
        if let Some(parent) = dir.parent() {
            dir = parent.to_path_buf();
        } else {
            break;
        }
    }
    exe.parent().unwrap_or_else(|| Path::new(".")).to_path_buf()
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn main() {
    let mut raw_args: Vec<String> = env::args().skip(1).collect();
    let mut force_smart = false;
    raw_args.retain(|a| {
        if a == "--smart" {
            force_smart = true;
            false
        } else {
            true
        }
    });
    let cmd = raw_args.first().map(|s| s.as_str()).unwrap_or("toggle");

    if matches!(cmd, "-h" | "--help" | "help") {
        println!("{HELP_TEXT}");
        std::process::exit(0);
    }

    let mut cfg = Config::load();
    if force_smart || matches!(cmd, "smart-toggle" | "smart-stop") {
        cfg.smart = true;
    }

    let code = match cmd {
        "toggle" | "smart-toggle" => match sys::FileLock::try_lock(&cfg.lockfile) {
            Ok(Some(_lock)) => {
                if cfg.running_pid().is_some() {
                    cfg.stop_recording()
                } else {
                    cfg.start_recording()
                }
            }
            _ => {
                hypr::notify("still working…", 1500, "rgb(235,87,87)");
                0
            }
        },
        "start" => match sys::FileLock::try_lock(&cfg.lockfile) {
            Ok(Some(_lock)) => {
                if cfg.running_pid().is_none() {
                    cfg.start_recording()
                } else {
                    0
                }
            }
            _ => 0,
        },
        "stop" | "smart-stop" => match sys::FileLock::try_lock(&cfg.lockfile) {
            Ok(Some(_lock)) => cfg.stop_recording(),
            _ => 0,
        },
        "cancel" => cfg.cmd_cancel(),
        "doctor" => cfg.cmd_doctor(),
        "status" => {
            if let Some(pid) = cfg.running_pid() {
                println!("recording (pid {pid})");
            } else {
                println!("idle");
            }
            0
        }
        "last" => match sys::FileLock::lock_timeout(&cfg.lockfile, Duration::from_secs(5)) {
            Ok(Some(_lock)) => cfg.cmd_last(),
            _ => 1,
        },
        "history" => {
            let n = raw_args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(10);
            cfg.cmd_history(n)
        }
        "file" => {
            let Some(path_str) = raw_args.get(1) else {
                eprintln!("usage: shenava-dictate file <audio>");
                std::process::exit(2);
            };
            let audio_path = Path::new(path_str);
            if !audio_path.is_file() || File::open(audio_path).is_err() {
                eprintln!("usage: shenava-dictate file <audio>");
                std::process::exit(2);
            }
            let lang = raw_args
                .get(2)
                .map(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&cfg.lang_code);
            match sys::FileLock::lock_timeout(&cfg.lockfile, Duration::from_secs(5)) {
                Ok(Some(_lock)) => cfg.transcribe_and_paste(audio_path, lang, None),
                _ => {
                    hypr::notify("busy — try again", 2000, "rgb(235,87,87)");
                    1
                }
            }
        }
        "__watchdog" => {
            let pid = raw_args
                .get(1)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            let max_s = raw_args
                .get(2)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(300);
            let src_disp = raw_args.get(3).map(|s| s.as_str()).unwrap_or("default");
            cfg.cmd_watchdog(pid, max_s, src_disp)
        }
        "__restore-clip" => cfg.cmd_restore_clip(),
        _ => {
            eprintln!(
                "usage: shenava-dictate [--smart] [toggle|smart-toggle|start|stop|smart-stop|cancel|status|last|history|doctor|file <audio>]"
            );
            2
        }
    };

    std::process::exit(code);
}
