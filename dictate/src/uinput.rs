use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::sys;

const O_NONBLOCK: i32 = 0x800;

const EV_SYN: u16 = 0;
const SYN_REPORT: u16 = 0;
const EV_KEY: u16 = 1;
const BUS_USB: u16 = 3;

const UI_DEV_CREATE: u64 = 0x5501;
const UI_DEV_DESTROY: u64 = 0x5502;
const UI_DEV_SETUP: u64 = 0x405c_5503;
const UI_SET_EVBIT: u64 = 0x4004_5564;
const UI_SET_KEYBIT: u64 = 0x4004_5565;

const KEY_ESC: u16 = 1;
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_4: u16 = 5;
const KEY_5: u16 = 6;
const KEY_6: u16 = 7;
const KEY_7: u16 = 8;
const KEY_8: u16 = 9;
const KEY_9: u16 = 10;
const KEY_0: u16 = 11;
const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_Q: u16 = 16;
const KEY_W: u16 = 17;
const KEY_E: u16 = 18;
const KEY_R: u16 = 19;
const KEY_T: u16 = 20;
const KEY_Y: u16 = 21;
const KEY_U: u16 = 22;
const KEY_I: u16 = 23;
const KEY_O: u16 = 24;
const KEY_P: u16 = 25;
const KEY_ENTER: u16 = 28;
const KEY_LEFTCTRL: u16 = 29;
const KEY_A: u16 = 30;
const KEY_S: u16 = 31;
const KEY_D: u16 = 32;
const KEY_F: u16 = 33;
const KEY_G: u16 = 34;
const KEY_H: u16 = 35;
const KEY_J: u16 = 36;
const KEY_K: u16 = 37;
const KEY_L: u16 = 38;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_Z: u16 = 44;
const KEY_X: u16 = 45;
const KEY_C: u16 = 46;
const KEY_V: u16 = 47;
const KEY_B: u16 = 48;
const KEY_N: u16 = 49;
const KEY_M: u16 = 50;
const KEY_LEFTALT: u16 = 56;
const KEY_SPACE: u16 = 57;
const KEY_DELETE: u16 = 111;
const KEY_LEFTMETA: u16 = 125;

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
struct InputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

fn key_code(name: &str) -> Option<(u16, bool)> {
    match name {
        "ctrl" | "control" => Some((KEY_LEFTCTRL, true)),
        "shift" => Some((KEY_LEFTSHIFT, true)),
        "alt" => Some((KEY_LEFTALT, true)),
        "super" | "meta" => Some((KEY_LEFTMETA, true)),
        "a" => Some((KEY_A, false)),
        "b" => Some((KEY_B, false)),
        "c" => Some((KEY_C, false)),
        "d" => Some((KEY_D, false)),
        "e" => Some((KEY_E, false)),
        "f" => Some((KEY_F, false)),
        "g" => Some((KEY_G, false)),
        "h" => Some((KEY_H, false)),
        "i" => Some((KEY_I, false)),
        "j" => Some((KEY_J, false)),
        "k" => Some((KEY_K, false)),
        "l" => Some((KEY_L, false)),
        "m" => Some((KEY_M, false)),
        "n" => Some((KEY_N, false)),
        "o" => Some((KEY_O, false)),
        "p" => Some((KEY_P, false)),
        "q" => Some((KEY_Q, false)),
        "r" => Some((KEY_R, false)),
        "s" => Some((KEY_S, false)),
        "t" => Some((KEY_T, false)),
        "u" => Some((KEY_U, false)),
        "v" => Some((KEY_V, false)),
        "w" => Some((KEY_W, false)),
        "x" => Some((KEY_X, false)),
        "y" => Some((KEY_Y, false)),
        "z" => Some((KEY_Z, false)),
        "0" => Some((KEY_0, false)),
        "1" => Some((KEY_1, false)),
        "2" => Some((KEY_2, false)),
        "3" => Some((KEY_3, false)),
        "4" => Some((KEY_4, false)),
        "5" => Some((KEY_5, false)),
        "6" => Some((KEY_6, false)),
        "7" => Some((KEY_7, false)),
        "8" => Some((KEY_8, false)),
        "9" => Some((KEY_9, false)),
        "backspace" => Some((KEY_BACKSPACE, false)),
        "delete" => Some((KEY_DELETE, false)),
        "enter" => Some((KEY_ENTER, false)),
        "tab" => Some((KEY_TAB, false)),
        "esc" | "escape" => Some((KEY_ESC, false)),
        "space" => Some((KEY_SPACE, false)),
        _ => None,
    }
}

fn parse_chord(chord: &str) -> Result<(Vec<u16>, Vec<u16>), String> {
    let mut mods = Vec::new();
    let mut rest = Vec::new();
    for raw in chord.split('+') {
        let part = raw.trim().to_ascii_lowercase();
        if part.is_empty() {
            continue;
        }
        let (code, is_mod) = key_code(&part).ok_or_else(|| format!("unknown key '{part}'"))?;
        if is_mod {
            mods.push(code);
        } else {
            rest.push(code);
        }
    }
    if mods.is_empty() && rest.is_empty() {
        return Err("empty chord".to_string());
    }
    Ok((mods, rest))
}

struct UinputDevice {
    file: std::fs::File,
    created: bool,
}

impl UinputDevice {
    fn open(codes: &[u16]) -> Result<Self, String> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open("/dev/uinput")
            .map_err(|e| format!("open /dev/uinput: {e}"))?;
        let fd = file.as_raw_fd();

        unsafe {
            if sys::ioctl(fd, UI_SET_EVBIT, EV_KEY as i32) < 0 {
                return Err("UI_SET_EVBIT failed".to_string());
            }
            for &code in codes {
                if sys::ioctl(fd, UI_SET_KEYBIT, code as i32) < 0 {
                    return Err(format!("UI_SET_KEYBIT({code}) failed"));
                }
            }

            let mut setup = UinputSetup {
                id: InputId {
                    bustype: BUS_USB,
                    vendor: 0x0001,
                    product: 0x0001,
                    version: 0x0001,
                },
                name: [0u8; 80],
                ff_effects_max: 0,
            };
            let label = b"shenava-dictate";
            setup.name[..label.len()].copy_from_slice(label);

            if sys::ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0 {
                return Err("UI_DEV_SETUP failed".to_string());
            }
            if sys::ioctl(fd, UI_DEV_CREATE) < 0 {
                return Err("UI_DEV_CREATE failed".to_string());
            }
        }

        Ok(Self {
            file,
            created: true,
        })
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
            .map_err(|e| format!("uinput write: {e}"))
    }

    fn syn(&mut self) -> Result<(), String> {
        self.emit(EV_SYN, SYN_REPORT, 0)
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        if self.created {
            unsafe {
                let _ = sys::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }
}

fn send_uinput_chord(chord: &str) -> Result<(), String> {
    let (mods, rest) = parse_chord(chord)?;
    let mut all = Vec::with_capacity(mods.len() + rest.len());
    all.extend_from_slice(&mods);
    all.extend_from_slice(&rest);

    let mut dev = UinputDevice::open(&all)?;
    thread::sleep(Duration::from_millis(45));

    for &m in &mods {
        dev.emit(EV_KEY, m, 1)?;
        dev.syn()?;
        thread::sleep(Duration::from_millis(5));
    }
    for &k in &rest {
        dev.emit(EV_KEY, k, 1)?;
        dev.syn()?;
        thread::sleep(Duration::from_millis(10));
        dev.emit(EV_KEY, k, 0)?;
        dev.syn()?;
    }
    for &m in mods.iter().rev() {
        thread::sleep(Duration::from_millis(5));
        dev.emit(EV_KEY, m, 0)?;
        dev.syn()?;
    }
    thread::sleep(Duration::from_millis(10));
    Ok(())
}

pub fn send_keys(chord: &str) -> bool {
    if send_uinput_chord(chord).is_ok() {
        return true;
    }
    // Fallback to wtype if /dev/uinput is unavailable
    let args: &[&str] = if chord.contains("shift") {
        &["-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl"]
    } else {
        &["-M", "ctrl", "-k", "v", "-m", "ctrl"]
    };
    Command::new("wtype")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn uinput_writable() -> bool {
    OpenOptions::new().write(true).open("/dev/uinput").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_linux_x86_64() {
        assert_eq!(std::mem::size_of::<InputId>(), 8);
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<InputEvent>(), 24);
    }

    #[test]
    fn chord_parsing() {
        let (m, r) = parse_chord("ctrl+shift+v").unwrap();
        assert_eq!(m, vec![KEY_LEFTCTRL, KEY_LEFTSHIFT]);
        assert_eq!(r, vec![KEY_V]);

        let (m2, r2) = parse_chord("ctrl+v").unwrap();
        assert_eq!(m2, vec![KEY_LEFTCTRL]);
        assert_eq!(r2, vec![KEY_V]);
    }
}
