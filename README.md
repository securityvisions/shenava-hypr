<div align="center">

<h1>shenava-hypr</h1>

<p><strong>Ultra-fast, 100% offline Persian + English voice dictation for Hyprland &amp; Wayland.</strong></p>

<p>
  <code>Rust</code> &middot;
  <code>Shenava Rizeh v1.6</code> &middot;
  <code>KenLM 4-gram</code> &middot;
  <code>OpenGL ES 3 GLSL</code> &middot;
  <code>Wayland Layer-Shell</code> &middot;
  <code>Zero Electron</code> &middot;
  <code>MIT</code>
</p>

<br />

<img src="docs/assets/hero.png" alt="shenava-hypr — Offline Persian + English Voice Dictation for Hyprland" width="100%" />

</div>

<br />

Press a hotkey anywhere on Hyprland, speak in Persian (or mixed Persian + English tech terms), release, and watch polished text paste straight into your focused window — terminals, browsers, editors, Electron apps, everything.

---

## Live 60fps OpenGL ES 3 Waveform HUD

<p align="center">
  <img src="docs/assets/pill-demo.webp" alt="shenava-pill 60fps GLSL waveform animation" width="480" />
</p>

The floating pill (`pill/`) is a native C++20 `wlr-layer-shell` surface that accepts neither focus nor clicks, renders at native fractional scale, drops to **0 FPS** when silent, and drives four natural cubic splines from **WebRTC VAD (10 ms)** + **256-point Hann FFT (4 ms, `fftw3f`)**.

| Listening (Idle) | Speaking (4-Band FFT Splines) | Transcribing (Warm Daemon) | Pasted (Done) |
| :---: | :---: | :---: | :---: |
| ![Idle](docs/assets/state-idle.webp) | ![Speaking](docs/assets/state-speaking.webp) | ![Processing](docs/assets/state-processing.webp) | ![Done](docs/assets/state-done.webp) |

---

## Why `shenava-hypr`

- **Zero Electron, Zero Python Runtime** — Native Rust dictation client + native Rust warm ASR daemon + tiny C++20 OpenGL ES 3 HUD (`~79 KB`).
- **Warm ASR Daemon (`engine/`)** — Keeps **Shenava Rizeh v1.6** (Zipformer2 via `tinyasr`), **Silero VAD v5**, and **KenLM 4-gram** hot in RAM over a Unix socket (`$XDG_RUNTIME_DIR/shenava-dictate/engine.sock`) with pause-committed live streaming.
- **Works in Every App (`/dev/uinput` Paste)** — Copies transcript to clipboard and injects `Ctrl+V` (or `Ctrl+Shift+V` in terminals) via persistent `/dev/uinput` so Chromium/Electron apps that ignore `wtype` still work reliably, then restores your previous clipboard.
- **Persian Post-Processing** — Built-in ZWNJ/half-space and punctuation polish, plus live-reloaded `replacements.json`, `snippets.json`, and `hotwords.txt`.
- **Hyprland Lua Ready** — Ships ready-to-paste keybinds for **Hyprland 0.57+ (`hyprland.lua`)**, **Omarchy (`bindings.lua`)**, and classic `hyprland.conf`.

---

## Keybinds

| Shortcut | Action |
| :--- | :--- |
| `Super + Alt + D` | Toggle hands-free dictation (press to record, press again to transcribe & paste) |
| `Super + Alt + Space` | Push-to-talk (hold to record, release to transcribe & paste) |
| `Super + Alt + X` | Cancel active recording |
| `Super + Alt + V` | Re-paste last transcript |

---

## Quick Install (Arch / CachyOS / Hyprland)

### 1. Install dependencies

```bash
sudo pacman -S --needed rust base-devel git curl pipewire wl-clipboard \
  wayland wayland-protocols mesa fftw webrtc-audio-processing-1
```

### 2. Clone & run installer

```bash
git clone https://github.com/securityvisions/shenava-hypr.git
cd shenava-hypr
chmod +x install.sh engine/build-engine.sh
./install.sh
```

> Pass `--lite` (`./install.sh --lite`) to download the 66 MB 3-gram KenLM instead of the 989 MB 4-gram Wikipedia LM.

### 3. Add Hyprland keybinds

For **Hyprland 0.57+ Lua** (`~/.config/hypr/hyprland.lua`), paste from [`config/hyprland.lua`](config/hyprland.lua):

```lua
local dictate = os.getenv("HOME") .. "/.local/bin/shenava-dictate"

hl.bind(mainMod .. " + ALT + D",     hl.dsp.exec_cmd(dictate))
hl.bind(mainMod .. " + ALT + SPACE", hl.dsp.exec_cmd(dictate .. " start"))
hl.bind(mainMod .. " + ALT + SPACE", hl.dsp.exec_cmd(dictate .. " stop"), { release = true })
hl.bind(mainMod .. " + ALT + X",     hl.dsp.exec_cmd(dictate .. " cancel"))
hl.bind(mainMod .. " + ALT + V",     hl.dsp.exec_cmd(dictate .. " last"))
```

Also included:
- [`config/hyprland-omarchy.lua`](config/hyprland-omarchy.lua) for Omarchy `bindings.lua`
- [`config/hyprland.conf`](config/hyprland.conf) for classic `hyprland.conf`

### 4. Grant `/dev/uinput` access (for auto-paste)

```bash
echo 'KERNEL=="uinput", MODE="0660", GROUP="input", OPTIONS+="static_node=uinput"' | \
  sudo tee /etc/udev/rules.d/99-shenava-uinput.rules
sudo usermod -aG input "$USER"
sudo udevadm control --reload-rules && sudo udevadm trigger /dev/uinput
```

Log out/in once, then verify everything:

```bash
shenava-dictate doctor
```

---

## Architecture

```text
shenava-hypr/
├── dictate/          # Rust CLI (shenava-dictate): PipeWire capture, daemon IPC, uinput paste, history
├── pill/             # C++20 Wayland layer-shell OpenGL ES 3 waveform HUD (wave.frag + WebRTC VAD + FFTW3)
├── engine/           # Rust warm ASR daemon (tinyasr + KenLM shallow fusion + Silero VAD)
├── config/           # Hyprland Lua/conf keybinds, systemd user unit, replacements, hotwords, snippets
├── sounds/           # Subtle audio chimes (start, stop, done, err)
├── docs/assets/      # Rendered hero banner, animated pill demo, and 4 HUD state frames
└── install.sh        # One-command build + HuggingFace model download + systemd setup
```

---

## Customization & Headless Preview

- **Shader & motion**: Tweak colors and spline strokes in [`pill/wave.frag`](pill/wave.frag), dynamics in [`pill/audio.hpp`](pill/audio.hpp), and anchor position in [`pill/main.cpp`](pill/main.cpp). Disable HUD anytime with `SHENAVA_PILL=0`.
- **Headless render check**:
  ```bash
  make -C pill check
  pill/build/shenava-pill --render 270 2 < audio.s16le > preview.rgba
  ```
- **Replacements & snippets**: Edit `~/.local/share/shenava-hypr/replacements.json` and `snippets.json` (auto-reloaded, no daemon restart needed).

---

## Credits

- Acoustic & language models: [Reza2kn/Shenava-Rizeh-v1.6](https://huggingface.co/Reza2kn/Shenava-Rizeh-v1.6)
- Lightweight Zipformer runtime: [dkaraush/tinyasr](https://github.com/dkaraush/tinyasr)
- Language model scoring: [kpu/kenlm](https://github.com/kpu/kenlm)
