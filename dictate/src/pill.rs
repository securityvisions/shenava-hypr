// The optional renderer is isolated so that a graphics failure cannot
// interrupt recording, transcription or the recording time limit.
use crate::{hypr, json, Config};
use std::os::unix::net::UnixDatagram;
use std::process::{Child, Command, Stdio};

fn monitor() -> Option<(String, u32)> {
    let raw = hypr::send_cmd("j/monitors")?;
    let monitors = json::parse(&raw).ok()?;
    let active = monitors
        .as_array()?
        .iter()
        .find(|m| m.get("focused").and_then(|b| b.as_bool()) == Some(true))?;
    let name = active.get("name")?.as_str()?.to_string();
    let scale = active.get("scale")?.as_f64()?.ceil() as u32;
    Some((name, scale.clamp(1, 3)))
}

pub fn launch(cfg: &Config, pid: i32) -> Option<Child> {
    if std::env::var("SHENAVA_PILL").as_deref() == Ok("0") {
        return None;
    }
    let (output, scale) = monitor().unwrap_or_else(|| (String::new(), 1));
    Command::new(cfg.asset_dir.join("shenava-pill"))
        .current_dir(&cfg.runtime)
        .arg(pid.to_string())
        .arg(output)
        .arg(scale.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn send(cfg: &Config, pid: i32, msg: &[u8]) -> bool {
    let addr = cfg.runtime.join(format!("pill-{pid}.sock"));
    UnixDatagram::unbound()
        .and_then(|sock| {
            sock.set_nonblocking(true)?;
            sock.send_to(msg, addr)
        })
        .is_ok()
}

pub fn cancel(cfg: &Config, pid: i32) -> bool {
    send(cfg, pid, b"c")
}

// Transfer the overlay lifetime from pw-record to the stop command.
// Early returns (short audio, no speech, paste failure) fold it away.
pub struct Processing<'a> {
    cfg: &'a Config,
    pid: i32,
    complete: bool,
}

impl<'a> Processing<'a> {
    pub fn begin(cfg: &'a Config, pid: i32) -> Option<Self> {
        let msg = format!("w{}", std::process::id());
        send(cfg, pid, msg.as_bytes()).then(|| Self {
            cfg,
            pid,
            complete: false,
        })
    }
    pub fn pasted(&mut self) {
        self.complete = send(self.cfg, self.pid, b"d");
    }
}

impl Drop for Processing<'_> {
    fn drop(&mut self) {
        if !self.complete {
            cancel(self.cfg, self.pid);
        }
    }
}
