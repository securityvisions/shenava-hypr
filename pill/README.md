# Shenava waveform

The Rust watchdog starts one short-lived Wayland layer-shell client on the
focused output. Its transparent surface accepts neither focus nor clicks.
The renderer reads new samples from the existing 16 kHz mono PCM recording.
It opens no microphone, keeps no copy and stops when the recorder or
transcription process exits. A per-recording Unix datagram socket conveys
processing, paste success and cancellation. The graphics helper is optional.
Set SHENAVA_PILL=0 on the dictation command for the text notification path.

The 232 × 90 logical surface includes the shadow and transparent margins.
The renderer checks for new data at 60 Hz. It skips the FFT below the
noise gate and stops submitting frames when silence settles. On Wayland
compositors with fractional-scale-v1 and viewporter it draws at the native
pixel density. Other desktops use the integer density supplied by Rust. The capture command requests a 16 ms PipeWire
latency while the waveform is enabled. Actual cadence depends on the device.

WebRTC classifies speech every 10 ms. A bounded gain is applied only to
the detector's scratch buffer. Above a quiet floor the height depends on
speech activity, not microphone volume. A 256-point Hann-windowed FFT
uses the original samples every 4 ms. It suppresses broadband hiss and
groups 12 bands into four spectral ranges that shape the two main curves.
Their relative energy makes syllables look different even at constant
volume. The spectral balance gradually widens one side of the curve while
narrowing the other. Both tips remain anchored. The two finer strokes
follow with slightly different delays along the curve. The renderer solves
four natural cubic splines once per draw so the bends stay smooth across
all nine knots. A sustained vowel settles in place. Grain is anchored to
pixels. A slower envelope controls the lower blue to violet gradient.
Three cool dots mark transcription and form a check on paste.

Adjust the strokes and gradients in wave.frag, the envelopes in audio.hpp
and the desktop anchor in main.cpp. layer.xml is the wlr layer shell v1
protocol with the namespace argument renamed for C++ compatibility.

## Build

From the Rust project directory, use a C++20 compiler, make, pkg-config,
Wayland scanner, wayland-protocols, wayland-egl, EGL, OpenGL ES 3,
single-precision FFTW (fftw3f) and webrtc-audio-processing-1 with the
WebRtcVad C interface.

    make -C pill check
    cargo test --offline
    cargo build --release --offline

The check target includes a headless Mesa render. To deploy while dictation
is idle, place target/pill/shenava-pill and target/release/shenava-dictate
beside the sounds directory. Use temporary files and rename into place.

## Preview

For an eight-second render, feed 16 kHz mono signed 16-bit PCM on stdin.
The last 105 frames show processing and success. The output is 60 fps,
bottom-up premultiplied RGBA. The second number is the scale factor.

    target/pill/shenava-pill --render 480 2 < audio.s16le > preview.rgba

A scale of 2 produces 464 × 180 pixels. Flip vertically and composite over
a background with premultiplied alpha when encoding the result.
