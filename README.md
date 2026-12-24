# shenava-hypr

**Ultra-fast, 100% offline Persian + English voice dictation for Hyprland / Wayland — zero Electron, zero Python, native Rust + 60fps OpenGL ES 3 waveform HUD.**

Press a hotkey anywhere on Hyprland, speak in Persian (or mixed Persian + English tech terms), release, and watch the polished text paste straight into your focused window — terminals, browsers, editors, Electron apps, everything.

---

## Highlights

- **Native Rust Warm ASR Daemon (`engine/`)** — Keeps **Shenava Rizeh v1.6** (Zipformer2 via `tinyasr`), **Silero VAD v5**, and **KenLM 4-gram** hot in RAM over a Unix socket (`$XDG_RUNTIME_DIR/shenava-dictate/engine.sock`) with pause-committed live streaming.
- **60fps Animated Wayland Waveform Pill (`pill/`)** — Zero-focus, click-through `wlr-layer-shell` OpenGL ES 3 overlay (`wave.frag` GLSL shader) driven by **WebRTC VAD** (10 ms) + **256-point Hann FFT** (4 ms, `fftw3f`) + 4 natural cubic splines. Renders at native fractional scale, drops to 0 FPS on silence, and morphs into three dots → checkmark on paste.
- **Works in Every App (`/dev/uinput` Paste)** — Uses clipboard + persistent `/dev/uinput` (`Ctrl+V` in GUI apps, `Ctrl+Shift+V` in terminals) so Chromium/Electron apps that ignore `wtype` still work reliably, then restores your previous clipboard.
- **Persian Post-Processing** — Built-in half-space/punctuation polish, customizable `replacements.json`, `snippets.json`, and `hotwords.txt`.
- **Hyprland Lua (`hyprland.lua`) Ready** — Ships ready-to-paste keybinds for **Hyprland 0.57+ Lua**, **Omarchy**, and classic `hyprland.conf`.

---

## Keybinds

| Shortcut | Action |
| :--- | :--- |
| `Super + Alt + D` | Toggle hands-free dictation (press to start, press again to transcribe & paste) |
| `Super + Alt + Space` | Push-to-talk (hold to record, release to transcribe & paste) |
| `Super + Alt + X` | Cancel active recording |
| `Super + Alt + V` | Re-paste last transcript |

---

## Quick Install (Arch / CachyOS / Hyprland)

### 1. Install build & runtime dependencies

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

> Use `./install.sh --lite` if you want the 66 MB 3-gram KenLM instead of the 989 MB 4-gram Wikipedia LM.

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

Log out/in once, then verify everything with:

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
└── install.sh        # One-command build + HuggingFace model download + systemd setup
```

---

## Customization & Preview

- **Waveform HUD**: Tweak colors/strokes in [`pill/wave.frag`](pill/wave.frag), dynamics in [`pill/audio.hpp`](pill/audio.hpp), and anchor position in [`pill/main.cpp`](pill/main.cpp). Disable HUD anytime with `SHENAVA_PILL=0`.
- **Headless HUD render test**:
  ```bash
  make -C pill check
  pill/build/shenava-pill --render 480 2 < audio.s16le > preview.rgba
  ```
- **Replacements / Snippets**: Edit `~/.local/share/shenava-hypr/replacements.json` and `snippets.json` (auto-reloaded, no restart needed).

---

## Credits

- Acoustic & language models: [Reza2kn/Shenava-Rizeh-v1.6](https://huggingface.co/Reza2kn/Shenava-Rizeh-v1.6)
- Lightweight Zipformer runtime: [dkaraush/tinyasr](https://github.com/dkaraush/tinyasr)
- Language model scoring: [kpu/kenlm](https://github.com/kpu/kenlm)
