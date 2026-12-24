// Native Rust + KenLM shallow-fusion engine for Shenava Rizeh v1.6 (tinyasr).
// Decodes 16kHz mono PCM WAV natively (zero ffmpeg overhead) and any other
// audio/video via ffmpeg. Emits JSON lines with segment + word timestamps.
//
// CLI mode:
//   shenava-engine <model.tzf> <vad.onnx> <lm.bin|-> <alpha> <beta> <hotwords|-> <hw_weight> <beam> <threads> <langs_csv|auto> <file1> [file2 ...]
//
// Daemon mode (keeps model + Silero VAD + KenLM hot in RAM, auto-reloads hotwords,
// supports persistent /dev/uinput paste chords and pause-committed live streaming):
//   shenava-engine --daemon <socket_path> <model.tzf> <vad.onnx> <lm.bin|-> <alpha> <beta> <hotwords|-> <hw_weight> <beam> <threads> <langs_csv|auto>
//   Request lines:
//     PING\n                                        -> PONG\n
//     PASTE\t<chord>\n                              -> OK\n | ERR\n
//     STREAM_START\t<wav_path>[\t<lang>[\t<beam>]]\n -> OK\n
//     STREAM_CANCEL\n                               -> OK\n
//     STREAM_FINISH[\t<wav_path>]\n                 -> <json>\n
//     <filepath>[\t<lang>[\t<beam>]]\n              -> <json>\n

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_char, c_int, c_void};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

unsafe extern "C" {
    fn klm_load(p: *const c_char) -> *mut c_void;
    fn klm_state_size(m: *mut c_void) -> c_int;
    fn klm_begin(m: *mut c_void, st: *mut c_void);
    fn klm_score(
        m: *mut c_void,
        i: *const c_void,
        w: *const c_char,
        len: c_int,
        o: *mut c_void,
    ) -> f32;
    fn klm_end(m: *mut c_void, i: *const c_void, o: *mut c_void) -> f32;
}

const MAX_STACK_SS: usize = 128;
const ROLLING_BYTES: usize = 16; // 2 x u64 (prev2, prev1) rolling word hashes

struct LmPtr(*mut c_void);
unsafe impl Send for LmPtr {}
unsafe impl Sync for LmPtr {}

struct HotwordState {
    hw: HashSet<String>,
    phrase_words: HashSet<String>,
    phrases2: HashSet<(u64, u64)>,
    phrases3: HashSet<(u64, u64, u64)>,
    hp: HashMap<String, (usize, f32)>,
    entry_count: usize,
    mtime: Option<SystemTime>,
}

impl HotwordState {
    fn empty() -> Self {
        Self {
            hw: HashSet::new(),
            phrase_words: HashSet::new(),
            phrases2: HashSet::new(),
            phrases3: HashSet::new(),
            hp: HashMap::new(),
            entry_count: 0,
            mtime: None,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.hw.is_empty() && self.phrases2.is_empty() && self.phrases3.is_empty()
    }
}

struct Fz {
    lm: Option<LmPtr>,
    ss: usize,
    a: f32,
    b: f32,
    hw_path: Option<String>,
    hw_state: RwLock<Arc<HotwordState>>,
    hw_gen: AtomicU64,
    w: f32,
}

thread_local! {
    static HW_CACHE: RefCell<(u64, Option<Arc<HotwordState>>)> = const { RefCell::new((0, None)) };
    static NORM_SCRATCH: RefCell<(String, String)> = const { RefCell::new((String::new(), String::new())) };
}

#[inline]
fn word_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    if h == 0 { 1 } else { h }
}

#[inline]
fn norm_into(s: &str, out: &mut String) {
    out.clear();
    for c in s.chars() {
        match c {
            '\u{200c}' => out.push(' '),
            'ي' => out.push('ی'),
            'ك' => out.push('ک'),
            c if c.is_alphanumeric() => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
            _ => out.push(' '),
        }
    }
}

fn norm_tokens(s: &str) -> Vec<String> {
    let mut t = String::with_capacity(s.len());
    norm_into(s, &mut t);
    t.split_whitespace().map(|x| x.to_string()).collect()
}

#[inline]
fn is_latin_word(s: &str) -> bool {
    let mut has_ascii_alpha = false;
    for c in s.chars() {
        if c.is_ascii_alphabetic() {
            has_ascii_alpha = true;
        } else if ('\u{0600}'..='\u{06FF}').contains(&c) {
            return false;
        }
    }
    has_ascii_alpha
}

fn insert_prefixes(hp: &mut HashMap<String, (usize, f32)>, word: &str, scale: f32) {
    let cs: Vec<char> = word.chars().collect();
    let n = cs.len();
    if n < 2 {
        return;
    }
    for j in 1..=n {
        let p: String = cs[..j].iter().collect();
        match hp.get_mut(&p) {
            Some(entry) => {
                if scale > entry.1 || (scale == entry.1 && n < entry.0) {
                    *entry = (n, scale);
                }
            }
            None => {
                hp.insert(p, (n, scale));
            }
        }
    }
}

fn load_hotwords_from_file(path: &str) -> HotwordState {
    let mut st = HotwordState::empty();
    st.mtime = fs::metadata(path).and_then(|m| m.modified()).ok();
    if let Ok(content) = fs::read_to_string(path) {
        for line in content.lines() {
            let raw = line.split('#').next().unwrap_or("").trim();
            if raw.is_empty() {
                continue;
            }
            let toks = norm_tokens(raw);
            if toks.is_empty() {
                continue;
            }
            let joined = toks.concat();
            if joined.chars().count() < 2 {
                continue;
            }
            st.entry_count += 1;
            if toks.len() == 1 {
                insert_prefixes(&mut st.hp, &joined, 1.0);
                st.hw.insert(joined);
            } else {
                // Multi-word or punctuated hotword (e.g. "T3 Code", "pull request", "Next.js").
                // Register concatenated form in case ASR emits it without spaces.
                if !raw.chars().any(char::is_whitespace) {
                    insert_prefixes(&mut st.hp, &joined, 1.0);
                }
                st.hw.insert(joined);

                let mut hashes = Vec::with_capacity(toks.len());
                for tok in &toks {
                    hashes.push(word_hash(tok));
                    if tok.chars().count() >= 2 {
                        insert_prefixes(&mut st.hp, tok, 0.35);
                        st.phrase_words.insert(tok.clone());
                    }
                }
                if hashes.len() == 2 {
                    st.phrases2.insert((hashes[0], hashes[1]));
                } else if hashes.len() >= 3 {
                    let l = hashes.len();
                    st.phrases3.insert((hashes[l - 3], hashes[l - 2], hashes[l - 1]));
                }
            }
        }
    }
    st.phrase_words.retain(|t| !st.hw.contains(t));
    st
}

impl Fz {
    fn maybe_reload_hotwords(&self) {
        let Some(ref path) = self.hw_path else {
            return;
        };
        let cur_mtime = fs::metadata(path).and_then(|m| m.modified()).ok();
        let needs_reload = {
            let guard = self.hw_state.read().unwrap();
            guard.mtime != cur_mtime
        };
        if needs_reload {
            let fresh = Arc::new(load_hotwords_from_file(path));
            {
                let mut guard = self.hw_state.write().unwrap();
                *guard = fresh;
            }
            self.hw_gen.fetch_add(1, Ordering::Release);
        }
    }

    #[inline]
    fn with_hw<R>(&self, f: impl FnOnce(&HotwordState) -> R) -> R {
        let generation = self.hw_gen.load(Ordering::Acquire);
        HW_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.0 != generation || cache.1.is_none() {
                let arc = Arc::clone(&self.hw_state.read().unwrap());
                cache.0 = generation;
                cache.1 = Some(arc);
            }
            f(cache.1.as_ref().unwrap().as_ref())
        })
    }

    fn score_word(&self, st: &[u8], w: &str, out: Option<&mut Vec<u8>>) -> f32 {
        let (mut prev2, mut prev1) = if st.len() >= self.ss + ROLLING_BYTES {
            let p2 = u64::from_le_bytes(st[self.ss..self.ss + 8].try_into().unwrap());
            let p1 = u64::from_le_bytes(st[self.ss + 8..self.ss + 16].try_into().unwrap());
            (p2, p1)
        } else {
            (0, 0)
        };

        NORM_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            let (norm, joined) = &mut *scratch;
            norm_into(w, norm);
            joined.clear();
            for t in norm.split_whitespace() {
                joined.push_str(t);
            }

            let mut s = 0.0f32;
            let lm_src = &st[..self.ss.min(st.len())];

            if self.ss <= MAX_STACK_SS {
                let mut b0 = [0u8; MAX_STACK_SS];
                let mut b1 = [0u8; MAX_STACK_SS];
                b0[..lm_src.len()].copy_from_slice(lm_src);
                let mut flip = false;

                if let Some(m) = &self.lm {
                    // Do not penalize English/Latin words with the Persian-only Wikipedia KenLM
                    // (otherwise OOV <unk> forces English tech words into random Persian words).
                    if !is_latin_word(w) {
                        for t in norm.split_whitespace() {
                            let (src_ptr, dst_ptr) = if !flip {
                                (b0.as_ptr(), b1.as_mut_ptr())
                            } else {
                                (b1.as_ptr(), b0.as_mut_ptr())
                            };
                            let l = unsafe {
                                klm_score(
                                    m.0,
                                    src_ptr as *const c_void,
                                    t.as_ptr() as *const c_char,
                                    t.len() as c_int,
                                    dst_ptr as *mut c_void,
                                )
                            };
                            s += self.a * l * std::f32::consts::LN_10 + self.b;
                            flip = !flip;
                        }
                    } else {
                        // Keep mild word insertion bonus for valid Latin words
                        s += self.b * 0.5;
                    }
                }

                s += self.score_hotwords(norm, joined, &mut prev2, &mut prev1);

                if let Some(out_vec) = out {
                    let final_lm = if !flip { &b0[..self.ss] } else { &b1[..self.ss] };
                    out_vec.clear();
                    out_vec.reserve(self.ss + ROLLING_BYTES);
                    out_vec.extend_from_slice(final_lm);
                    out_vec.extend_from_slice(&prev2.to_le_bytes());
                    out_vec.extend_from_slice(&prev1.to_le_bytes());
                }
            } else {
                let mut cur = vec![0u8; self.ss];
                cur[..lm_src.len()].copy_from_slice(lm_src);
                if let Some(m) = &self.lm {
                    if !is_latin_word(w) {
                        let mut nx = vec![0u8; self.ss];
                        for t in norm.split_whitespace() {
                            let l = unsafe {
                                klm_score(
                                    m.0,
                                    cur.as_ptr() as *const c_void,
                                    t.as_ptr() as *const c_char,
                                    t.len() as c_int,
                                    nx.as_mut_ptr() as *mut c_void,
                                )
                            };
                            s += self.a * l * std::f32::consts::LN_10 + self.b;
                            std::mem::swap(&mut cur, &mut nx);
                        }
                    } else {
                        s += self.b * 0.5;
                    }
                }

                s += self.score_hotwords(norm, joined, &mut prev2, &mut prev1);

                if let Some(out_vec) = out {
                    out_vec.clear();
                    out_vec.reserve(self.ss + ROLLING_BYTES);
                    out_vec.extend_from_slice(&cur);
                    out_vec.extend_from_slice(&prev2.to_le_bytes());
                    out_vec.extend_from_slice(&prev1.to_le_bytes());
                }
            }

            s
        })
    }

    #[inline]
    fn score_hotwords(
        &self,
        norm: &str,
        joined: &str,
        prev2: &mut u64,
        prev1: &mut u64,
    ) -> f32 {
        self.with_hw(|hw_st| {
            if hw_st.is_empty() {
                for t in norm.split_whitespace() {
                    let ch = word_hash(t);
                    *prev2 = *prev1;
                    *prev1 = ch;
                }
                return 0.0;
            }
            let mut bonus = 0.0f32;
            let mut matched_phrase = false;
            let mut phrase_word_hit = false;

            for t in norm.split_whitespace() {
                let ch = word_hash(t);
                if !hw_st.phrases3.is_empty()
                    && *prev2 != 0
                    && *prev1 != 0
                    && hw_st.phrases3.contains(&(*prev2, *prev1, ch))
                {
                    bonus += self.w * 3.0;
                    matched_phrase = true;
                } else if !hw_st.phrases2.is_empty()
                    && *prev1 != 0
                    && hw_st.phrases2.contains(&(*prev1, ch))
                {
                    bonus += self.w * 2.0;
                    matched_phrase = true;
                } else if !hw_st.phrase_words.is_empty() && hw_st.phrase_words.contains(t) {
                    phrase_word_hit = true;
                }
                *prev2 = *prev1;
                *prev1 = ch;
            }

            if !matched_phrase {
                if !joined.is_empty() && hw_st.hw.contains(joined) {
                    bonus += self.w;
                } else if phrase_word_hit {
                    bonus += self.w * 0.25;
                }
            }
            bonus
        })
    }
}

impl tinyasr::Fusion for Fz {
    fn begin(&self) -> Vec<u8> {
        let mut v = vec![0u8; self.ss + ROLLING_BYTES];
        if let Some(m) = &self.lm {
            unsafe { klm_begin(m.0, v.as_mut_ptr() as *mut c_void) }
        }
        v
    }

    fn word(&self, st: &[u8], w: &str, out: &mut Vec<u8>) -> f32 {
        self.score_word(st, w, Some(out))
    }

    fn word_score_only(&self, st: &[u8], w: &str) -> f32 {
        self.score_word(st, w, None)
    }

    fn end(&self, st: &[u8]) -> f32 {
        match &self.lm {
            Some(m) => {
                if self.ss <= MAX_STACK_SS {
                    let mut nx = [0u8; MAX_STACK_SS];
                    self.a
                        * unsafe {
                            klm_end(
                                m.0,
                                st.as_ptr() as *const c_void,
                                nx.as_mut_ptr() as *mut c_void,
                            )
                        }
                        * std::f32::consts::LN_10
                } else {
                    let mut nx = vec![0u8; self.ss];
                    self.a
                        * unsafe {
                            klm_end(
                                m.0,
                                st.as_ptr() as *const c_void,
                                nx.as_mut_ptr() as *mut c_void,
                            )
                        }
                        * std::f32::consts::LN_10
                }
            }
            None => 0.0,
        }
    }

    fn prefix(&self, part: &str) -> f32 {
        self.with_hw(|hw_st| {
            if hw_st.hp.is_empty() {
                return 0.0;
            }
            NORM_SCRATCH.with(|cell| {
                let mut scratch = cell.borrow_mut();
                let (norm, joined) = &mut *scratch;
                norm_into(part, norm);
                joined.clear();
                for t in norm.split_whitespace() {
                    joined.push_str(t);
                }
                if joined.is_empty() {
                    return 0.0;
                }
                match hw_st.hp.get(joined.as_str()) {
                    Some(&(ml, scale)) => {
                        self.w * scale * (joined.chars().count() as f32 / ml as f32)
                    }
                    None => 0.0,
                }
            })
        })
    }
}

// -----------------------------------------------------------------------------
// Persistent /dev/uinput keyboard for ultra-low-latency PASTE chords (~16ms)
// -----------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod uinput {
    use std::ffi::{c_int, c_ulong};
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    use std::thread;
    use std::time::Duration;

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    const UI_DEV_CREATE: c_ulong = 0x5501;
    const UI_DEV_DESTROY: c_ulong = 0x5502;
    const UI_DEV_SETUP: c_ulong = 0x405c_5503;
    const UI_SET_EVBIT: c_ulong = 0x4004_5564;
    const UI_SET_KEYBIT: c_ulong = 0x4004_5565;
    // EVIOCGKEY(96) = _IOC(_IOC_READ, 'E', 0x18, 96)
    const EVIOCGKEY_96: c_ulong = (2 << 30) | (96 << 16) | (0x45 << 8) | 0x18;
    // EVIOCGNAME(128) = _IOC(_IOC_READ, 'E', 0x06, 128)
    const EVIOCGNAME_128: c_ulong = (2 << 30) | (128 << 16) | (0x45 << 8) | 0x06;
    const O_NONBLOCK: c_int = 0x800;

    const EV_SYN: u16 = 0x00;
    const EV_KEY: u16 = 0x01;
    const SYN_REPORT: u16 = 0;
    const BUS_USB: u16 = 0x03;

    const KEY_ESC: u16 = 1;
    const KEY_BACKSPACE: u16 = 14;
    const KEY_ENTER: u16 = 28;
    const KEY_LEFTCTRL: u16 = 29;
    const KEY_A: u16 = 30;
    const KEY_D: u16 = 32;
    const KEY_LEFTSHIFT: u16 = 42;
    const KEY_C: u16 = 46;
    const KEY_V: u16 = 47;
    const KEY_RIGHTSHIFT: u16 = 54;
    const KEY_LEFTALT: u16 = 56;
    const KEY_SPACE: u16 = 57;
    const KEY_RIGHTCTRL: u16 = 97;
    const KEY_RIGHTALT: u16 = 100;
    const KEY_INSERT: u16 = 110;
    const KEY_LEFTMETA: u16 = 125;
    const KEY_RIGHTMETA: u16 = 126;

    const BLOCKING_KEYS: &[u16] = &[
        KEY_LEFTMETA,
        KEY_RIGHTMETA,
        KEY_LEFTALT,
        KEY_RIGHTALT,
        KEY_LEFTCTRL,
        KEY_RIGHTCTRL,
        KEY_LEFTSHIFT,
        KEY_RIGHTSHIFT,
        KEY_D,
        KEY_SPACE,
    ];

    /// Wait until the user's fingers have released Super/Alt/Ctrl/Shift/D/Space on physical
    /// keyboards (via EVIOCGKEY on /dev/input/event*). Prevents fast (<100ms) streaming finishes
    /// from injecting Ctrl+V while Super+Alt are still physically held (which would become
    /// Super+Alt+Ctrl+V and be ignored by Hyprland/Electron).
    fn wait_for_physical_mods_released(max_wait: Duration) {
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(entries) = std::fs::read_dir("/dev/input") else {
            return;
        };
        let mut fds: Vec<File> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(ns) = name.to_str() else { continue };
            if !ns.starts_with("event") {
                continue;
            }
            let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(entry.path())
            else {
                continue;
            };
            let mut dev_name = [0u8; 128];
            let rc = unsafe { ioctl(file.as_raw_fd(), EVIOCGNAME_128, dev_name.as_mut_ptr()) };
            if rc >= 0 {
                let nul = dev_name.iter().position(|&b| b == 0).unwrap_or(dev_name.len());
                if &dev_name[..nul] == b"shenava-uinput" || &dev_name[..nul] == b"shenava-dictate" {
                    continue;
                }
            }
            fds.push(file);
        }
        if fds.is_empty() {
            return;
        }
        let start = std::time::Instant::now();
        let mut waited = false;
        let mut key_bits = [0u8; 96];
        loop {
            let mut any_held = false;
            for f in &fds {
                key_bits.fill(0);
                let rc = unsafe { ioctl(f.as_raw_fd(), EVIOCGKEY_96, key_bits.as_mut_ptr()) };
                if rc < 0 {
                    continue;
                }
                for &k in BLOCKING_KEYS {
                    let idx = (k / 8) as usize;
                    let bit = 1u8 << (k % 8);
                    if idx < key_bits.len() && (key_bits[idx] & bit) != 0 {
                        any_held = true;
                        break;
                    }
                }
                if any_held {
                    break;
                }
            }
            if !any_held {
                if waited {
                    // Let Hyprland process the physical key-up before injecting Ctrl+V
                    thread::sleep(Duration::from_millis(12));
                }
                return;
            }
            if start.elapsed() >= max_wait {
                return;
            }
            waited = true;
            thread::sleep(Duration::from_millis(5));
        }
    }

    const ALL_KEYS: &[u16] = &[
        KEY_LEFTCTRL,
        KEY_LEFTSHIFT,
        KEY_LEFTALT,
        KEY_LEFTMETA,
        KEY_V,
        KEY_C,
        KEY_A,
        KEY_ENTER,
        KEY_BACKSPACE,
        KEY_ESC,
        KEY_SPACE,
        KEY_INSERT,
    ];

    #[repr(C)]
    struct InputId {
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
    }

    #[repr(C)]
    struct UinputSetup {
        id: InputId,
        name: [u8; 80],
        ff_effects_max: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InputEvent {
        tv_sec: i64,
        tv_usec: i64,
        type_: u16,
        code: u16,
        value: i32,
    }

    pub struct PersistentUinput {
        file: File,
    }

    impl PersistentUinput {
        pub fn open() -> Option<Self> {
            let file = OpenOptions::new().write(true).open("/dev/uinput").ok()?;
            let fd = file.as_raw_fd();
            unsafe {
                if ioctl(fd, UI_SET_EVBIT, EV_KEY as c_int) < 0 {
                    return None;
                }
                if ioctl(fd, UI_SET_EVBIT, EV_SYN as c_int) < 0 {
                    return None;
                }
                for &k in ALL_KEYS {
                    if ioctl(fd, UI_SET_KEYBIT, k as c_int) < 0 {
                        return None;
                    }
                }
                let mut name = [0u8; 80];
                let label = b"shenava-uinput";
                name[..label.len()].copy_from_slice(label);
                let setup = UinputSetup {
                    id: InputId {
                        bustype: BUS_USB,
                        vendor: 0x1234,
                        product: 0x5678,
                        version: 1,
                    },
                    name,
                    ff_effects_max: 0,
                };
                if ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0 {
                    return None;
                }
                if ioctl(fd, UI_DEV_CREATE) < 0 {
                    return None;
                }
            }
            Some(Self { file })
        }

        fn emit(&mut self, type_: u16, code: u16, value: i32) -> Result<(), String> {
            let ev = InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_,
                code,
                value,
            };
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&ev as *const InputEvent) as *const u8,
                    std::mem::size_of::<InputEvent>(),
                )
            };
            self.file
                .write_all(bytes)
                .map_err(|e| format!("uinput write failed: {e}"))
        }

        fn syn(&mut self) -> Result<(), String> {
            self.emit(EV_SYN, SYN_REPORT, 0)
        }

        pub fn send_chord(&mut self, chord: &str) -> Result<(), String> {
            let mut keys = Vec::new();
            for part in chord.split('+') {
                let p = part.trim().to_ascii_lowercase();
                if p.is_empty() {
                    continue;
                }
                let code = match p.as_str() {
                    "ctrl" | "control" | "leftctrl" | "lctrl" => KEY_LEFTCTRL,
                    "shift" | "leftshift" | "lshift" => KEY_LEFTSHIFT,
                    "alt" | "leftalt" | "lalt" => KEY_LEFTALT,
                    "meta" | "super" | "win" | "leftmeta" | "lmeta" => KEY_LEFTMETA,
                    "v" => KEY_V,
                    "c" => KEY_C,
                    "a" => KEY_A,
                    "enter" | "return" => KEY_ENTER,
                    "backspace" | "bs" => KEY_BACKSPACE,
                    "esc" | "escape" => KEY_ESC,
                    "space" => KEY_SPACE,
                    "insert" | "ins" => KEY_INSERT,
                    _ => return Err(format!("unknown key in chord: {p}")),
                };
                keys.push(code);
            }
            if keys.is_empty() {
                return Err("empty chord".to_string());
            }

            wait_for_physical_mods_released(Duration::from_millis(450));

            if keys.len() == 1 {
                self.emit(EV_KEY, keys[0], 1)?;
                self.syn()?;
                thread::sleep(Duration::from_millis(15));
                self.emit(EV_KEY, keys[0], 0)?;
                self.syn()?;
                return Ok(());
            }

            let (mods, main_key) = (&keys[..keys.len() - 1], keys[keys.len() - 1]);
            for &m in mods {
                self.emit(EV_KEY, m, 1)?;
                self.syn()?;
                thread::sleep(Duration::from_millis(8));
            }

            self.emit(EV_KEY, main_key, 1)?;
            self.syn()?;
            thread::sleep(Duration::from_millis(15));

            self.emit(EV_KEY, main_key, 0)?;
            self.syn()?;

            for &m in mods.iter().rev() {
                thread::sleep(Duration::from_millis(8));
                self.emit(EV_KEY, m, 0)?;
                self.syn()?;
            }
            Ok(())
        }
    }

    impl Drop for PersistentUinput {
        fn drop(&mut self) {
            unsafe {
                let _ = ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Audio decoding & conditioning
// -----------------------------------------------------------------------------

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

enum WavHeaderStatus {
    Ready(usize),
    NeedMore,
    Invalid,
}

fn find_wav_16k_mono_s16_data_offset(bytes: &[u8]) -> WavHeaderStatus {
    if bytes.len() < 12 {
        return WavHeaderStatus::NeedMore;
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return WavHeaderStatus::Invalid;
    }
    let mut pos = 12usize;
    let mut fmt_ok = false;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if id == b"fmt " {
            if size < 16 {
                return WavHeaderStatus::Invalid;
            }
            if pos + size > bytes.len() {
                return WavHeaderStatus::NeedMore;
            }
            let audio_fmt = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            let channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]);
            let bits = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
            if audio_fmt == 1 && channels == 1 && sample_rate == 16000 && bits == 16 {
                fmt_ok = true;
            } else {
                return WavHeaderStatus::Invalid;
            }
        } else if id == b"data" {
            return if fmt_ok {
                WavHeaderStatus::Ready(pos)
            } else {
                WavHeaderStatus::Invalid
            };
        }
        pos = pos.saturating_add(size + (size & 1));
    }
    WavHeaderStatus::NeedMore
}

/// Fast native reader for 16 kHz mono 16-bit PCM WAV (what pw-record writes).
/// Returns Some(samples) on direct match, or None to fall back to ffmpeg.
fn try_decode_wav_16k_mono_s16(path: &str) -> Option<Vec<f32>> {
    let bytes = fs::read(path).ok()?;
    let data_pos = match find_wav_16k_mono_s16_data_offset(&bytes) {
        WavHeaderStatus::Ready(p) => p,
        _ => return None,
    };
    let size = u32::from_le_bytes([
        bytes[data_pos - 4],
        bytes[data_pos - 3],
        bytes[data_pos - 2],
        bytes[data_pos - 1],
    ]) as usize;
    // Note: pw-record interrupted with SIGINT may leave data chunk size
    // as 0 or 0xffffffff; clamp to actual remaining file bytes.
    let avail = bytes.len() - data_pos;
    let data_len = if size == 0 || size > avail { avail } else { size };
    let data = &bytes[data_pos..data_pos + data_len];
    let mut samples = Vec::with_capacity(data.len() / 2);
    for c in data.chunks_exact(2) {
        let v = i16::from_le_bytes([c[0], c[1]]);
        samples.push(v as f32 / 32768.0);
    }
    Some(samples)
}

fn decode_media_ffmpeg(path: &str) -> Result<Vec<f32>, String> {
    let output = Command::new("ffmpeg")
        .args([
            "-nostdin", "-v", "error", "-i", path, "-vn", "-ac", "1", "-ar", "16000", "-f",
            "f32le", "pipe:1",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to launch ffmpeg: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg failed on {path}: {}", err.trim()));
    }

    let bytes = output.stdout;
    if bytes.is_empty() {
        return Err(format!("no audio track or empty audio in {path}"));
    }

    let n = bytes.len() / 4;
    let mut samples = Vec::with_capacity(n);
    for chunk in bytes.chunks_exact(4) {
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok(samples)
}

/// Remove DC offset and apply robust p99.5 peak + RMS AGC with a smooth tanh soft-limiter
/// above 0.90 so transient clicks never suppress quiet speech and never cause harsh clipping.
fn condition_audio(samples: &mut [f32]) {
    if samples.is_empty() {
        return;
    }
    let mut sum = 0.0f64;
    for &x in samples.iter() {
        sum += x as f64;
    }
    let mean = (sum / samples.len() as f64) as f32;

    const BINS: usize = 512;
    let mut hist = [0u32; BINS];
    let mut sq_sum = 0.0f64;
    for x in samples.iter_mut() {
        *x -= mean;
        let a = x.abs();
        sq_sum += (*x as f64) * (*x as f64);
        let bin = ((a * (BINS - 1) as f32).min((BINS - 1) as f32)) as usize;
        hist[bin] += 1;
    }

    let rms = (sq_sum / samples.len() as f64).sqrt() as f32;
    let target = ((samples.len() as f64) * 0.995).ceil() as usize;
    let mut acc = 0usize;
    let mut p995 = 0.0f32;
    for (i, &c) in hist.iter().enumerate() {
        acc += c as usize;
        if acc >= target {
            p995 = (i as f32 + 0.5) / BINS as f32;
            break;
        }
    }

    if rms > 0.003 && p995 > 0.008 && p995 < 0.35 {
        let gain = (0.65 / p995).min(6.0);
        for x in samples.iter_mut() {
            let v = *x * gain;
            let av = v.abs();
            *x = if av > 0.90 {
                v.signum() * (0.90 + 0.10 * ((av - 0.90) / 0.10).tanh())
            } else {
                v
            };
        }
    }
}

fn decode_audio(path: &str) -> Result<Vec<f32>, String> {
    let mut samples = if let Some(wav) = try_decode_wav_16k_mono_s16(path) {
        wav
    } else {
        decode_media_ffmpeg(path)?
    };
    if samples.is_empty() {
        return Err(format!("empty audio in {path}"));
    }
    condition_audio(&mut samples);
    Ok(samples)
}

fn join_words(words: &[tinyasr::Word]) -> String {
    let mut s = String::new();
    for w in words {
        if !s.is_empty() && !w.join {
            s.push(' ');
        }
        s.push_str(&w.text);
    }
    s
}

fn parse_langs(langs_arg: &str) -> Vec<String> {
    if langs_arg.eq_ignore_ascii_case("auto") || langs_arg.is_empty() {
        Vec::new()
    } else {
        langs_arg
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

type SegmentEntry = (f32, f32, String, Vec<tinyasr::Word>);

fn format_transcript_json(
    fpath: &str,
    duration_s: f64,
    elapsed_s: f64,
    all_text: &str,
    segments: &[SegmentEntry],
) -> String {
    let mut json = String::with_capacity(256 + all_text.len() * 2);
    use std::fmt::Write as _;
    let _ = write!(
        json,
        "{{\"file\":{},\"duration_s\":{:.2},\"elapsed_s\":{:.3},\"realtime_factor\":{:.4},\"text\":{},\"segments\":[",
        json_escape(fpath),
        duration_s,
        elapsed_s,
        if duration_s > 0.0 {
            elapsed_s / duration_s
        } else {
            0.0
        },
        json_escape(all_text),
    );

    for (si, (start, end, seg_text, ws)) in segments.iter().enumerate() {
        if si > 0 {
            json.push(',');
        }
        let _ = write!(
            json,
            "{{\"start\":{:.3},\"end\":{:.3},\"text\":{},\"words\":[",
            start,
            end,
            json_escape(seg_text)
        );
        for (wi, w) in ws.iter().enumerate() {
            if wi > 0 {
                json.push(',');
            }
            let _ = write!(
                json,
                "{{\"text\":{},\"start\":{:.3},\"end\":{:.3},\"join\":{}}}",
                json_escape(&w.text),
                w.start,
                w.end,
                if w.join { "true" } else { "false" }
            );
        }
        json.push_str("]}");
    }
    json.push_str("]}");
    json
}

fn transcribe_to_json(
    models: &tinyasr::Models,
    fpath: &str,
    langs_arg: &str,
    beam: usize,
    quiet: bool,
) -> Result<String, String> {
    let t0 = Instant::now();
    let audio = decode_audio(fpath)?;
    let duration_s = audio.len() as f64 / 16000.0;

    let lang_owned = parse_langs(langs_arg);
    let lang_refs: Vec<&str> = lang_owned.iter().map(|s| s.as_str()).collect();

    let mut segments: Vec<SegmentEntry> = Vec::new();
    let mut all_text = String::new();

    for ws in tinyasr::Transcription::new(models, &audio, &lang_refs, beam) {
        if ws.is_empty() {
            continue;
        }
        let start = ws.first().unwrap().start;
        let end = ws.last().unwrap().end;
        let seg_text = join_words(&ws);
        if seg_text.trim().is_empty() {
            continue;
        }
        if !all_text.is_empty() {
            all_text.push(' ');
        }
        all_text.push_str(&seg_text);
        segments.push((start, end, seg_text, ws));
    }

    let elapsed_s = t0.elapsed().as_secs_f64();
    let speed = if elapsed_s > 0.0 {
        duration_s / elapsed_s
    } else {
        0.0
    };
    if !quiet {
        let fname = Path::new(fpath)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(fpath);
        eprintln!(
            "Done {fname}: {duration_s:.1}s audio in {elapsed_s:.2}s ({speed:.1}x realtime, {} segments).",
            segments.len()
        );
    }

    Ok(format_transcript_json(
        fpath,
        duration_s,
        elapsed_s,
        &all_text,
        &segments,
    ))
}

// -----------------------------------------------------------------------------
// Pause-Committed Live Streaming Worker
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamFlag {
    Running,
    Finish,
    Cancel,
}

struct StreamControl {
    state: Mutex<StreamFlag>,
    cvar: Condvar,
}

impl StreamControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(StreamFlag::Running),
            cvar: Condvar::new(),
        }
    }

    fn set(&self, flag: StreamFlag) {
        let mut g = self.state.lock().unwrap();
        *g = flag;
        self.cvar.notify_all();
    }

    fn get(&self) -> StreamFlag {
        *self.state.lock().unwrap()
    }

    fn wait_poll(&self, dur: Duration) -> StreamFlag {
        let g = self.state.lock().unwrap();
        if *g != StreamFlag::Running {
            return *g;
        }
        let (g, _) = self.cvar.wait_timeout(g, dur).unwrap();
        *g
    }
}

struct StreamOutput {
    duration_s: f64,
    all_text: String,
    segments: Vec<SegmentEntry>,
}

struct ActiveStream {
    wav_path: String,
    ctrl: Arc<StreamControl>,
    handle: JoinHandle<Result<StreamOutput, String>>,
}

impl ActiveStream {
    fn start(
        models: Arc<tinyasr::Models>,
        vad: Arc<tinyasr::Vad>,
        wav_path: String,
        langs_arg: String,
        beam: usize,
    ) -> Self {
        let ctrl = Arc::new(StreamControl::new());
        let ctrl_w = Arc::clone(&ctrl);
        let path_w = wav_path.clone();
        let handle = thread::spawn(move || {
            run_stream_worker(models, vad, &path_w, &langs_arg, beam, &ctrl_w)
        });
        Self {
            wav_path,
            ctrl,
            handle,
        }
    }

    fn cancel(self) {
        self.ctrl.set(StreamFlag::Cancel);
        let _ = self.handle.join();
    }

    fn finish(self) -> Result<StreamOutput, String> {
        self.ctrl.set(StreamFlag::Finish);
        match self.handle.join() {
            Ok(res) => res,
            Err(_) => Err("stream worker panicked".to_string()),
        }
    }
}

fn read_new_pcm(file: &mut fs::File, read_pos: &mut u64, out: &mut Vec<f32>) -> usize {
    if file.seek(SeekFrom::Start(*read_pos)).is_err() {
        return 0;
    }
    let mut buf = [0u8; 32768];
    let mut total_samples = 0usize;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let even = n & !1;
                if even == 0 {
                    break;
                }
                out.reserve(even / 2);
                for c in buf[..even].chunks_exact(2) {
                    let v = i16::from_le_bytes([c[0], c[1]]);
                    out.push(v as f32 / 32768.0);
                }
                *read_pos += even as u64;
                total_samples += even / 2;
                if n < buf.len() || (n & 1) == 1 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    total_samples
}

fn append_transcription_chunk(
    models: &tinyasr::Models,
    chunk: &mut Vec<f32>,
    offset_s: f64,
    lang_refs: &[&str],
    beam: usize,
    ctrl: &StreamControl,
    all_text: &mut String,
    segments: &mut Vec<SegmentEntry>,
) -> bool {
    if chunk.is_empty() {
        return true;
    }
    condition_audio(chunk);
    for mut ws in tinyasr::Transcription::new(models, chunk, lang_refs, beam) {
        if ctrl.get() == StreamFlag::Cancel {
            return false;
        }
        if ws.is_empty() {
            continue;
        }
        let off = offset_s as f32;
        for w in &mut ws {
            w.start += off;
            w.end += off;
        }
        let start = ws.first().unwrap().start;
        let end = ws.last().unwrap().end;
        let seg_text = join_words(&ws);
        if seg_text.trim().is_empty() {
            continue;
        }
        if !all_text.is_empty() {
            all_text.push(' ');
        }
        all_text.push_str(&seg_text);
        segments.push((start, end, seg_text, ws));
    }
    true
}

fn rescan_vf(vf: &[bool]) -> (Option<usize>, usize, usize) {
    let mut first_speech = None;
    let mut speech_frames = 0usize;
    let mut quiet_run = 0usize;
    for (idx, &v) in vf.iter().enumerate() {
        if v {
            if first_speech.is_none() {
                first_speech = Some(idx);
            }
            speech_frames += 1;
            quiet_run = 0;
        } else if first_speech.is_some() {
            quiet_run += 1;
        }
    }
    (first_speech, speech_frames, quiet_run)
}

fn find_longest_quiet_mid(vf: &[bool], from: usize, to: usize) -> Option<usize> {
    let mut best_len = 0usize;
    let mut best_start = 0usize;
    let mut cur_len = 0usize;
    let mut cur_start = 0usize;
    for i in from..to {
        if !vf[i] {
            if cur_len == 0 {
                cur_start = i;
            }
            cur_len += 1;
            if cur_len > best_len {
                best_len = cur_len;
                best_start = cur_start;
            }
        } else {
            cur_len = 0;
        }
    }
    if best_len >= 2 {
        Some(best_start + best_len / 2)
    } else {
        None
    }
}

fn run_stream_worker(
    models: Arc<tinyasr::Models>,
    vad: Arc<tinyasr::Vad>,
    wav_path: &str,
    langs_arg: &str,
    beam: usize,
    ctrl: &StreamControl,
) -> Result<StreamOutput, String> {
    const FR: usize = 640; // 40ms at 16 kHz (matches tinyasr)
    const VAD_CHUNK: usize = 512;
    const VAD_ON: f32 = 0.5;
    const VAD_OFF: f32 = 0.35;
    const POLL_MS: Duration = Duration::from_millis(30);

    let lang_owned = parse_langs(langs_arg);
    let lang_refs: Vec<&str> = lang_owned.iter().map(|s| s.as_str()).collect();

    // Phase 1: Wait for WAV file & header (>= 44 bytes with valid 16kHz mono s16 PCM).
    let mut file_opt: Option<fs::File> = None;
    let mut data_offset: Option<usize> = None;
    let mut hdr_buf = vec![0u8; 4096];

    loop {
        let flag = ctrl.get();
        if flag == StreamFlag::Cancel {
            return Err("cancelled".to_string());
        }
        if file_opt.is_none() {
            if let Ok(f) = fs::File::open(wav_path) {
                file_opt = Some(f);
            }
        }
        if let Some(ref mut f) = file_opt {
            if f.seek(SeekFrom::Start(0)).is_ok() {
                if let Ok(n) = f.read(&mut hdr_buf) {
                    match find_wav_16k_mono_s16_data_offset(&hdr_buf[..n]) {
                        WavHeaderStatus::Ready(off) => {
                            data_offset = Some(off);
                            break;
                        }
                        WavHeaderStatus::Invalid => {
                            if flag == StreamFlag::Finish {
                                break;
                            }
                        }
                        WavHeaderStatus::NeedMore => {}
                    }
                }
            }
        }
        if flag == StreamFlag::Finish {
            break;
        }
        if ctrl.wait_poll(POLL_MS) == StreamFlag::Cancel {
            return Err("cancelled".to_string());
        }
    }

    // Fallback: if STREAM_FINISH arrived before a valid 16k WAV header appeared, decode whole file.
    let (mut file, mut read_pos) = match (file_opt, data_offset) {
        (Some(f), Some(off)) => (f, off as u64),
        _ => {
            let mut audio = decode_audio(wav_path)?;
            let duration_s = audio.len() as f64 / 16000.0;
            let mut all_text = String::new();
            let mut segments = Vec::new();
            append_transcription_chunk(
                &models,
                &mut audio,
                0.0,
                &lang_refs,
                beam,
                ctrl,
                &mut all_text,
                &mut segments,
            );
            return Ok(StreamOutput {
                duration_s,
                all_text,
                segments,
            });
        }
    };

    // Phase 2: Incremental WAV tailing + Silero VAD + pause-committed decoding.
    let mut raw_buf: Vec<f32> = Vec::with_capacity(16000 * 20);
    let mut vf: Vec<bool> = Vec::with_capacity(512);
    let mut vad_st = tinyasr::VadState::new();
    let mut vad_on_state = false;
    let mut vad_sample_done = 0usize; // relative to raw_buf[0]
    let mut buf_origin_frame = 0usize; // global 40ms frame index of raw_buf[0]
    let mut total_samples = 0usize;

    let mut first_speech: Option<usize> = None;
    let mut speech_frames = 0usize;
    let mut quiet_run = 0usize;

    let mut all_text = String::new();
    let mut segments: Vec<SegmentEntry> = Vec::new();

    loop {
        let flag = ctrl.get();
        if flag == StreamFlag::Cancel {
            return Err("cancelled".to_string());
        }
        let is_finishing = flag == StreamFlag::Finish;

        let got = read_new_pcm(&mut file, &mut read_pos, &mut raw_buf);
        total_samples += got;

        // Run incremental Silero VAD on newly completed 40ms frames.
        while (vf.len() + 1) * FR <= raw_buf.len() {
            let frame_end = (vf.len() + 1) * FR;
            while vad_sample_done + VAD_CHUNK <= frame_end {
                let p = vad.chunk(&mut vad_st, &raw_buf[vad_sample_done..vad_sample_done + VAD_CHUNK]);
                vad_on_state = p > VAD_ON || (vad_on_state && p > VAD_OFF);
                vad_sample_done += VAD_CHUNK;
            }
            let idx = vf.len();
            vf.push(vad_on_state);
            if vad_on_state {
                if first_speech.is_none() {
                    first_speech = Some(idx);
                }
                speech_frames += 1;
                quiet_run = 0;
            } else if first_speech.is_some() {
                quiet_run += 1;
            }
        }

        // Trim excessive leading silence before any speech starts (keep 10 frames = 0.4s padding).
        if !is_finishing && first_speech.is_none() && vf.len() > 20 {
            let drop_f = (vf.len() - 10).min(vad_sample_done / FR);
            if drop_f > 0 {
                let drop_s = drop_f * FR;
                raw_buf.drain(..drop_s);
                vf.drain(..drop_f);
                vad_sample_done -= drop_s;
                buf_origin_frame += drop_f;
            }
        }

        // Check mid-stream pause-commit triggers while recording is still active.
        let mut committed_now = false;
        if !is_finishing {
            if let Some(fs_idx) = first_speech {
                let seg_len = vf.len() - fs_idx;
                let max_drain = (vad_sample_done / FR).min(vf.len().saturating_sub(1));
                let cut_opt = if speech_frames >= 10 && quiet_run >= 14 {
                    // Natural pause: >= 0.56s silence after >= 0.40s speech.
                    // Keep 4 quiet frames (0.16s) as leading pad for next segment.
                    Some(vf.len().saturating_sub(4).min(max_drain))
                } else if seg_len >= 400 && quiet_run >= 4 {
                    // 16.0s soft cap on a brief pause (>= 0.16s).
                    Some(max_drain)
                } else if seg_len >= 450 {
                    // 18.0s hard cap: cut at longest quiet run in second half, else at end.
                    let search_from = (fs_idx + 200).min(max_drain);
                    Some(find_longest_quiet_mid(&vf, search_from, max_drain).unwrap_or(max_drain))
                } else {
                    None
                };

                if let Some(cut_f) = cut_opt {
                    if cut_f > fs_idx && cut_f * FR <= raw_buf.len() {
                        let start_f = fs_idx.saturating_sub(8); // 0.32s leading pad
                        let offset_s = ((buf_origin_frame + start_f) * FR) as f64 / 16000.0;
                        let mut chunk = raw_buf[start_f * FR..cut_f * FR].to_vec();
                        // Ensure at least ~0.32s trailing silence so the transducer flushes cleanly.
                        let trail_quiet = vf[..cut_f].iter().rev().take_while(|&&v| !v).count();
                        if trail_quiet < 8 {
                            chunk.resize(chunk.len() + (8 - trail_quiet) * FR, 0.0);
                        }

                        if !append_transcription_chunk(
                            &models,
                            &mut chunk,
                            offset_s,
                            &lang_refs,
                            beam,
                            ctrl,
                            &mut all_text,
                            &mut segments,
                        ) {
                            return Err("cancelled".to_string());
                        }

                        let drain_s = cut_f * FR;
                        raw_buf.drain(..drain_s);
                        vf.drain(..cut_f);
                        vad_sample_done -= drain_s;
                        buf_origin_frame += cut_f;
                        (first_speech, speech_frames, quiet_run) = rescan_vf(&vf);
                        committed_now = true;
                    }
                }
            }
        }

        if is_finishing {
            // Drain any last bytes that arrived right before EOF.
            let more = read_new_pcm(&mut file, &mut read_pos, &mut raw_buf);
            total_samples += more;

            // Transcribe only the remaining unfinished tail buffer.
            let start_f = first_speech.map(|f| f.saturating_sub(8)).unwrap_or(0);
            let start_s = (start_f * FR).min(raw_buf.len());
            if raw_buf.len() > start_s {
                let offset_s = ((buf_origin_frame + start_f) * FR) as f64 / 16000.0;
                let mut tail = raw_buf[start_s..].to_vec();
                append_transcription_chunk(
                    &models,
                    &mut tail,
                    offset_s,
                    &lang_refs,
                    beam,
                    ctrl,
                    &mut all_text,
                    &mut segments,
                );
            }

            let duration_s = total_samples as f64 / 16000.0;
            return Ok(StreamOutput {
                duration_s,
                all_text,
                segments,
            });
        }

        if got == 0 && !committed_now {
            if ctrl.wait_poll(POLL_MS) == StreamFlag::Cancel {
                return Err("cancelled".to_string());
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Main entry point (CLI & Daemon)
// -----------------------------------------------------------------------------

fn main() {
    let raw_args: Vec<String> = std::env::args().collect();
    let (daemon_sock, args): (Option<String>, Vec<String>) =
        if raw_args.len() >= 3 && raw_args[1] == "--daemon" {
            let mut rest = vec![raw_args[0].clone()];
            rest.extend_from_slice(&raw_args[3..]);
            (Some(raw_args[2].clone()), rest)
        } else {
            (None, raw_args)
        };

    let min_args = if daemon_sock.is_some() { 11 } else { 12 };
    if args.len() < min_args {
        eprintln!(
            "usage:\n  {} <model.tzf> <vad.onnx> <lm.bin|-> <alpha> <beta> <hotwords|-> <hw_weight> <beam> <threads> <langs_csv|auto> <file1> [file2 ...]\n  {} --daemon <sock> <model.tzf> <vad.onnx> <lm.bin|-> <alpha> <beta> <hotwords|-> <hw_weight> <beam> <threads> <langs_csv|auto>",
            args[0], args[0]
        );
        std::process::exit(2);
    }

    let quiet = std::env::var("SHENAVA_QUIET").ok().as_deref() == Some("1");
    let t_load = Instant::now();

    let model_path = &args[1];
    let vad_path = &args[2];
    let lm_path = &args[3];
    let alpha: f32 = args[4].parse().expect("invalid alpha");
    let beta: f32 = args[5].parse().expect("invalid beta");
    let hw_path = &args[6];
    let hww: f32 = args[7].parse().expect("invalid hw_weight");
    let default_beam: usize = args[8].parse().expect("invalid beam");
    let threads: usize = args[9].parse().expect("invalid threads");
    let default_langs = &args[10];

    let (lm, ss) = if lm_path != "-" {
        let c = CString::new(lm_path.as_str()).expect("invalid lm path");
        let p = unsafe { klm_load(c.as_ptr()) };
        if p.is_null() {
            eprintln!("Error: failed to load KenLM file: {lm_path}");
            std::process::exit(1);
        }
        let sz = unsafe { klm_state_size(p) } as usize;
        (Some(LmPtr(p)), sz)
    } else {
        (None, 0)
    };

    let hw_path_opt = if hw_path != "-" {
        Some(hw_path.clone())
    } else {
        None
    };
    let initial_hw = match &hw_path_opt {
        Some(p) => load_hotwords_from_file(p),
        None => HotwordState::empty(),
    };
    let hw_count = initial_hw.entry_count;

    // Always install Fz if LM or hotwords path is configured so hotwords can hot-reload.
    let fz_ref: Option<&'static Fz> = if lm.is_some() || hw_path_opt.is_some() {
        let boxed = Box::new(Fz {
            lm,
            ss,
            a: alpha,
            b: beta,
            hw_path: hw_path_opt,
            hw_state: RwLock::new(Arc::new(initial_hw)),
            hw_gen: AtomicU64::new(1),
            w: hww,
        });
        let ptr: &'static Fz = Box::leak(boxed);
        struct FzRef(&'static Fz);
        impl tinyasr::Fusion for FzRef {
            fn begin(&self) -> Vec<u8> {
                self.0.begin()
            }
            fn word(&self, st: &[u8], w: &str, out: &mut Vec<u8>) -> f32 {
                self.0.word(st, w, out)
            }
            fn word_score_only(&self, st: &[u8], w: &str) -> f32 {
                self.0.word_score_only(st, w)
            }
            fn end(&self, st: &[u8]) -> f32 {
                self.0.end(st)
            }
            fn prefix(&self, part: &str) -> f32 {
                self.0.prefix(part)
            }
        }
        let _ = tinyasr::FUSION.set(Box::new(FzRef(ptr)));
        Some(ptr)
    } else {
        None
    };

    let asr_bytes = fs::read(model_path).expect("failed to read model.tzf");
    let vad_bytes = fs::read(vad_path).expect("failed to read silero_vad.onnx");
    let mut models = tinyasr::Models::load(tinyasr::Files {
        asr: &asr_bytes,
        vad: &vad_bytes,
    })
    .expect("failed to load tinyasr models");
    models.set_threads(threads);
    let models = Arc::new(models);
    let stream_vad = Arc::new(
        tinyasr::Vad::from_onnx(&vad_bytes).expect("failed to load Silero VAD for streaming"),
    );

    if !quiet {
        eprintln!(
            "Loaded Shenava ({}, lm={}, hw={}, beam={}, threads={}, lang={}) in {:.2}s.",
            Path::new(model_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(model_path),
            lm_path != "-",
            hw_count,
            default_beam,
            threads,
            default_langs,
            t_load.elapsed().as_secs_f32()
        );
    }

    if let Some(sock_path) = daemon_sock {
        if let Some(parent) = Path::new(&sock_path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)
            .unwrap_or_else(|e| panic!("failed to bind unix socket {sock_path}: {e}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        }

        #[cfg(target_os = "linux")]
        let mut uinput_dev = uinput::PersistentUinput::open();
        #[cfg(target_os = "linux")]
        if !quiet {
            eprintln!(
                "Shenava daemon listening on {sock_path} (uinput={})",
                uinput_dev.is_some()
            );
        }
        #[cfg(not(target_os = "linux"))]
        if !quiet {
            eprintln!("Shenava daemon listening on {sock_path}");
        }

        let mut active_stream: Option<ActiveStream> = None;

        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(s) => s,
                Err(_) => continue,
            });
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let req = line.trim();
            if req.is_empty() {
                continue;
            }

            if req == "PING" {
                let _ = stream.write_all(b"PONG\n");
                let _ = stream.flush();
                continue;
            }

            if let Some(chord) = req.strip_prefix("PASTE\t") {
                #[cfg(target_os = "linux")]
                let ok = match uinput_dev.as_mut() {
                    Some(dev) => dev.send_chord(chord).is_ok(),
                    None => false,
                };
                #[cfg(not(target_os = "linux"))]
                let ok = {
                    let _ = chord;
                    false
                };
                let _ = stream.write_all(if ok { b"OK\n" } else { b"ERR\n" });
                let _ = stream.flush();
                continue;
            }

            if let Some(rest) = req.strip_prefix("STREAM_START\t") {
                if let Some(old) = active_stream.take() {
                    old.cancel();
                }
                if let Some(fz) = fz_ref {
                    fz.maybe_reload_hotwords();
                }
                let mut parts = rest.split('\t');
                let wav_path = parts.next().unwrap_or("").trim().to_string();
                let lang = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_langs)
                    .to_string();
                let beam = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(default_beam);

                if wav_path.is_empty() {
                    let _ = stream.write_all(b"ERR\n");
                } else {
                    active_stream = Some(ActiveStream::start(
                        Arc::clone(&models),
                        Arc::clone(&stream_vad),
                        wav_path,
                        lang,
                        beam,
                    ));
                    let _ = stream.write_all(b"OK\n");
                }
                let _ = stream.flush();
                continue;
            }

            if req == "STREAM_CANCEL" {
                if let Some(old) = active_stream.take() {
                    old.cancel();
                }
                let _ = stream.write_all(b"OK\n");
                let _ = stream.flush();
                continue;
            }

            if req == "STREAM_FINISH" || req.starts_with("STREAM_FINISH\t") {
                let t_finish = Instant::now();
                let req_path = req
                    .strip_prefix("STREAM_FINISH\t")
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let reply = match active_stream.take() {
                    Some(sess) => {
                        let same_path = req_path.is_none_or(|p| p == sess.wav_path);
                        if same_path {
                            let fpath = sess.wav_path.clone();
                            match sess.finish() {
                                Ok(out) => {
                                    let elapsed_s = t_finish.elapsed().as_secs_f64();
                                    if !quiet {
                                        let fname = Path::new(&fpath)
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or(&fpath);
                                        eprintln!(
                                            "Stream finish {fname}: {:.1}s audio, post-stop {:.3}s ({} segments).",
                                            out.duration_s,
                                            elapsed_s,
                                            out.segments.len()
                                        );
                                    }
                                    format_transcript_json(
                                        &fpath,
                                        out.duration_s,
                                        elapsed_s,
                                        &out.all_text,
                                        &out.segments,
                                    )
                                }
                                Err(e) => format!("{{\"error\":{}}}", json_escape(&e)),
                            }
                        } else {
                            sess.cancel();
                            let p = req_path.unwrap();
                            match transcribe_to_json(&models, p, default_langs, default_beam, quiet)
                            {
                                Ok(j) => j,
                                Err(e) => format!("{{\"error\":{}}}", json_escape(&e)),
                            }
                        }
                    }
                    None => {
                        if let Some(p) = req_path {
                            match transcribe_to_json(&models, p, default_langs, default_beam, quiet)
                            {
                                Ok(j) => j,
                                Err(e) => format!("{{\"error\":{}}}", json_escape(&e)),
                            }
                        } else {
                            "{\"error\":\"no active stream\"}".to_string()
                        }
                    }
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(b"\n");
                let _ = stream.flush();
                continue;
            }

            // Legacy batch request: <filepath>[\t<lang>[\t<beam>]]
            if let Some(old) = active_stream.take() {
                old.cancel();
            }
            if let Some(fz) = fz_ref {
                fz.maybe_reload_hotwords();
            }
            let mut parts = req.split('\t');
            let fpath = parts.next().unwrap_or("");
            let lang = parts.next().filter(|s| !s.is_empty()).unwrap_or(default_langs);
            let beam = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(default_beam);

            let reply = match transcribe_to_json(&models, fpath, lang, beam, quiet) {
                Ok(j) => j,
                Err(e) => format!("{{\"error\":{}}}", json_escape(&e)),
            };
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.write_all(b"\n");
            let _ = stream.flush();
        }
        return;
    }

    let files = &args[11..];
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for fpath in files {
        match transcribe_to_json(&models, fpath, default_langs, default_beam, quiet) {
            Ok(json) => {
                writeln!(out, "{json}").unwrap();
                out.flush().unwrap();
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tinyasr::Fusion;

    #[test]
    fn condition_audio_boosts_quiet_speech_even_with_click_and_soft_limits() {
        // Quiet sine speech (amp 0.05) + 1 loud keyboard click (amp 0.95) + DC offset 0.02
        let mut samples: Vec<f32> = (0..16000)
            .map(|i| 0.02 + 0.05 * ((i as f32) * 0.1).sin())
            .collect();
        samples[500] = 0.95; // single transient click

        condition_audio(&mut samples);

        // DC offset removed & speech boosted substantially despite the single click
        let speech_peak = samples[1000..2000]
            .iter()
            .map(|x| x.abs())
            .fold(0.0f32, f32::max);
        assert!(
            speech_peak > 0.25 && speech_peak < 0.80,
            "expected boosted speech peak in (0.25, 0.80), got {speech_peak}"
        );
        // Transient click soft-limited smoothly below 1.0
        assert!(
            samples[500].abs() <= 1.0 && samples[500].abs() > 0.90,
            "expected soft-limited click in (0.90, 1.0], got {}",
            samples[500]
        );
    }

    #[test]
    fn condition_audio_leaves_silence_and_loud_audio_untouched() {
        let mut silence = vec![0.0005f32; 4000];
        condition_audio(&mut silence);
        let max_s = silence.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        assert!(max_s < 1e-4, "silence should only have DC removed, got {max_s}");

        let mut loud: Vec<f32> = (0..4000)
            .map(|i| 0.6 * ((i as f32) * 0.1).sin())
            .collect();
        let orig_peak = loud.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        condition_audio(&mut loud);
        let new_peak = loud.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        assert!((orig_peak - new_peak).abs() < 0.01);
    }

    #[test]
    fn multiword_hotwords_and_word_score_only_parity() {
        let tmp = std::env::temp_dir().join(format!("shenava_hw_test_{}.txt", std::process::id()));
        fs::write(
            &tmp,
            "# comment\nGitHub\nT3 Code\nNext.js\nVisual Studio Code\n",
        )
        .unwrap();
        let hw_st = load_hotwords_from_file(tmp.to_str().unwrap());
        let _ = fs::remove_file(&tmp);

        let fz = Fz {
            lm: None,
            ss: 0,
            a: 0.14,
            b: 1.5,
            hw_path: None,
            hw_state: RwLock::new(Arc::new(hw_st)),
            hw_gen: AtomicU64::new(100),
            w: 2.0,
        };

        // Single-word hotword
        let st0 = fz.begin();
        assert_eq!(st0.len(), ROLLING_BYTES);
        let mut st1 = Vec::new();
        let s_gh = fz.word(&st0, "GitHub", &mut st1);
        assert!((s_gh - 2.0).abs() < 1e-5, "GitHub score={s_gh}");
        assert!((fz.word_score_only(&st0, "GitHub") - s_gh).abs() < 1e-6);

        // Two-word hotword: "T3" then "Code"
        let mut st_t3 = Vec::new();
        let s_t3 = fz.word(&st0, "T3", &mut st_t3);
        assert!((s_t3 - 0.5).abs() < 1e-5, "T3 mild score={s_t3}");
        let mut st_code = Vec::new();
        let s_code = fz.word(&st_t3, "Code", &mut st_code);
        assert!((s_code - 4.0).abs() < 1e-5, "T3 Code phrase score={s_code}");
        assert!((fz.word_score_only(&st_t3, "Code") - s_code).abs() < 1e-6);

        // Three-word hotword: "Visual" -> "Studio" -> "Code"
        let mut st_v = Vec::new();
        let mut st_s = Vec::new();
        let mut st_c = Vec::new();
        let _ = fz.word(&st0, "Visual", &mut st_v);
        let _ = fz.word(&st_v, "Studio", &mut st_s);
        let s_vsc = fz.word(&st_s, "Code", &mut st_c);
        assert!((s_vsc - 6.0).abs() < 1e-5, "Visual Studio Code score={s_vsc}");

        // Punctuated multi-token hotword emitted as one word ("Next.js") OR two words ("Next", "js")
        let mut st_njs = Vec::new();
        let s_njs = fz.word(&st0, "Next.js", &mut st_njs);
        assert!((s_njs - 4.0).abs() < 1e-5, "Next.js single-word score={s_njs}");

        let mut st_n = Vec::new();
        let mut st_js = Vec::new();
        let _ = fz.word(&st0, "Next", &mut st_n);
        let s_js = fz.word(&st_n, "js", &mut st_js);
        assert!((s_js - 4.0).abs() < 1e-5, "Next + js score={s_js}");

        // Prefix bonuses for both single-word and multi-word constituent words
        assert!(fz.prefix("Git") > 0.0);
        assert!(fz.prefix("Co") > 0.0);
        assert_eq!(fz.prefix("zzz"), 0.0);
    }

    #[test]
    fn wav_header_parser_handles_list_and_streaming_sizes() {
        // Minimal 44-byte WAV with 0xFFFFFFFF sizes (pw-record style)
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        assert!(matches!(
            find_wav_16k_mono_s16_data_offset(&wav),
            WavHeaderStatus::Ready(44)
        ));
        assert!(matches!(
            find_wav_16k_mono_s16_data_offset(&wav[..20]),
            WavHeaderStatus::NeedMore
        ));
        assert!(matches!(
            find_wav_16k_mono_s16_data_offset(b"OggS123456789012"),
            WavHeaderStatus::Invalid
        ));
    }
}
