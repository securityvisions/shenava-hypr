#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="${SHENAVA_HOME:-$HOME/.local/share/shenava-hypr}"
BIN_DIR="$HOME/.local/bin"
SYSTEMD_DIR="$HOME/.config/systemd/user"
MODEL_DIR="$INSTALL_DIR/models"

LITE_LM=0
SKIP_MODELS=0
for arg in "$@"; do
  case "$arg" in
    --lite)        LITE_LM=1 ;;
    --skip-models) SKIP_MODELS=1 ;;
    -h|--help)
      cat <<EOF
Usage: ./install.sh [--lite] [--skip-models]

  --lite         Download 66 MB 3-gram KenLM instead of 989 MB 4-gram wiki LM
  --skip-models  Skip downloading HuggingFace models (if already placed in $MODEL_DIR)
EOF
      exit 0
      ;;
  esac
done

echo "==> Checking dependencies..."
MISSING=()
for cmd in cargo g++ make pkg-config wayland-scanner pw-record wl-copy curl git; do
  command -v "$cmd" >/dev/null 2>&1 || MISSING+=("$cmd")
done
for pkg in wayland-client wayland-egl egl glesv2 fftw3f webrtc-audio-processing-1 wayland-protocols; do
  pkg-config --exists "$pkg" 2>/dev/null || MISSING+=("pkg:$pkg")
done

if (( ${#MISSING[@]} > 0 )); then
  echo "Missing dependencies: ${MISSING[*]}"
  echo ""
  echo "On Arch / CachyOS, install with:"
  echo "  sudo pacman -S --needed rust base-devel git curl pipewire wl-clipboard \\"
  echo "    wayland wayland-protocols mesa fftw webrtc-audio-processing-1"
  exit 1
fi

echo "==> Building shenava-dictate (Rust)..."
cargo build --release --manifest-path "$ROOT/dictate/Cargo.toml"

echo "==> Building shenava-pill (Wayland layer-shell OpenGL ES 3 waveform HUD)..."
make -C "$ROOT/pill"

echo "==> Building shenava-engine (Rust + tinyasr + KenLM)..."
bash "$ROOT/engine/build-engine.sh"

echo "==> Installing binaries and assets to $INSTALL_DIR..."
mkdir -p "$INSTALL_DIR/sounds" "$MODEL_DIR/lm" "$BIN_DIR" "$SYSTEMD_DIR"

install -m 755 "$ROOT/dictate/target/release/shenava-dictate" "$INSTALL_DIR/shenava-dictate"
install -m 755 "$ROOT/pill/build/shenava-pill" "$INSTALL_DIR/shenava-pill"
install -m 755 "$ROOT/engine/target/release/shenava-engine" "$INSTALL_DIR/shenava-engine"
cp -f "$ROOT/sounds/"*.wav "$INSTALL_DIR/sounds/"

for cfg in replacements.json hotwords.txt snippets.json; do
  if [[ ! -f "$INSTALL_DIR/$cfg" ]]; then
    cp "$ROOT/config/$cfg" "$INSTALL_DIR/$cfg"
  fi
done

ln -sfn "$INSTALL_DIR/shenava-dictate" "$BIN_DIR/shenava-dictate"

# Download models from HuggingFace (Reza2kn/Shenava-Rizeh-v1.6)
HF_BASE="https://huggingface.co/Reza2kn/Shenava-Rizeh-v1.6/resolve/main"
LM_FILE="shenava-fa-wiki-4gram.bin"
if (( LITE_LM == 1 )); then
  LM_FILE="shenava-fa-lit-3gram-66mb.bin"
fi

if (( SKIP_MODELS == 0 )); then
  echo "==> Downloading Shenava Rizeh v1.6 models into $MODEL_DIR..."
  [[ -f "$MODEL_DIR/shenava-rizeh-v1.6.tzf" ]] || \
    curl -fL --progress-bar "$HF_BASE/shenava-rizeh-v1.6.tzf" -o "$MODEL_DIR/shenava-rizeh-v1.6.tzf"
  [[ -f "$MODEL_DIR/silero_vad.onnx" ]] || \
    curl -fL --progress-bar "$HF_BASE/silero_vad.onnx" -o "$MODEL_DIR/silero_vad.onnx"
  [[ -f "$MODEL_DIR/lm/$LM_FILE" ]] || \
    curl -fL --progress-bar "$HF_BASE/lm/$LM_FILE" -o "$MODEL_DIR/lm/$LM_FILE"
fi

echo "==> Installing systemd user service..."
sed "s|shenava-fa-wiki-4gram.bin|$LM_FILE|g" \
  "$ROOT/config/shenava-daemon.service" > "$SYSTEMD_DIR/shenava-daemon.service"

systemctl --user daemon-reload
systemctl --user enable --now shenava-daemon.service || true

echo ""
echo "================================================================"
echo "  shenava-hypr installed!"
echo "================================================================"
echo "  Binary:   $BIN_DIR/shenava-dictate"
echo "  HUD pill: $INSTALL_DIR/shenava-pill"
echo "  Engine:   $INSTALL_DIR/shenava-engine"
echo "  Service:  systemctl --user status shenava-daemon"
echo ""
echo "  Next: add keybinds to your Hyprland config:"
echo "    - Hyprland 0.57+ Lua:  see config/hyprland.lua"
echo "    - Omarchy Lua:         see config/hyprland-omarchy.lua"
echo "    - Classic .conf:       see config/hyprland.conf"
echo ""
echo "  Note: /dev/uinput paste requires your user to be in the 'input' group"
echo "  (or a udev rule granting uaccess to /dev/uinput)."
echo "  Verify everything with:  shenava-dictate doctor"
echo "================================================================"
