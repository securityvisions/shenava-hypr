#pragma once
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <fcntl.h>
#include <fftw3.h>
#include <stdexcept>
#include <unistd.h>

// The distro ships the WebRTC VAD C symbols in libwebrtc-audio-processing-1
// without installing the standalone VAD header.
extern "C" {
struct WebRtcVadInst;
WebRtcVadInst *WebRtcVad_Create();
int WebRtcVad_Init(WebRtcVadInst *);
int WebRtcVad_set_mode(WebRtcVadInst *, int);
int WebRtcVad_Process(WebRtcVadInst *, int, const int16_t *, size_t);
void WebRtcVad_Free(WebRtcVadInst *);
}

// The capture stream is 16 kHz mono s16. Analysis always advances in 4 ms
// steps even if a PipeWire write contains several display frames.
class Audio {
    static constexpr int N = 256, Hop = 64;
    int fd = -1;
    off_t pos = 0;
    float gap = 0, hp = 0, prev = 0, blockPower = 0;
    float priorPower = 0;
    WebRtcVadInst *vad = nullptr;
    int16_t voiceFrame[160]{};
    int filled = 0;
    bool talking = false;
    int pending = 0;
    float pcm[N]{}, window[N]{}, frame[N]{};
    fftwf_complex bins[N / 2 + 1]{};
    fftwf_plan plan;
    // Normalize just the detector's 10 ms scratch buffer. Bound the gain
    // so a quiet room isn't promoted to speech. The FFT uses original PCM.
    bool detectVoice() {
        int peak = 1;
        for (int sample : voiceFrame)
            peak = std::max(peak, std::abs(sample));
        float gain = std::min(16.f, 3900.f / peak);
        for (auto &sample : voiceFrame)
            sample = int16_t(sample * gain);
        return WebRtcVad_Process(vad, 16000, voiceFrame, 160) == 1;
    }
    // Skip extra WAV chunks. Audio data grows before the header is finalized.
    off_t findData() {
        char tag[8];
        if (pread(fd, tag, 4, 0) != 4 || memcmp(tag, "RIFF", 4))
            return 0;
        for (off_t p = 12; p < 65536;) {
            if (pread(fd, tag, 8, p) != 8)
                break;
            if (!memcmp(tag, "data", 4))
                return p + 8;
            uint32_t n;
            memcpy(&n, tag + 4, 4);
            p += 8 + off_t(n) + (n & 1);
        }
        return 0;
    }
    static float smooth(float old, float target, float up, float down) {
        // Fade tiny nonnegative tails to zero before reaching subnormals.
        if (target == 0 && old < 1e-10f)
            return 0;
        return old + (target - old) * (target > old ? up : down);
    }
    float group(int start, int end, float gain) const {
        float power = 0;
        for (int i = start; i < end; ++i)
            power += bands[i] * bands[i];
        return std::min(1.f, gain * std::sqrt(power));
    }
    // Shape depends on spectral balance, independent of microphone gain.
    // Track the four contours on the audio clock so skipped display frames
    // never change their geometry. There is no free-running phase.
    float balance[4]{};
    void trace(bool speaking) {
        float mass[] = {group(0, 2, 1), group(2, 4, 1), group(4, 7, 1), group(7, 12, 1)};
        float sum = .012f + mass[0] + mass[1] + mass[2] + mass[3];
        for (int j = 0; j < 4; ++j) {
            float share = mass[j] / sum;
            float normalized = std::clamp((share - .075f) * 2.75f, 0.f, 1.f);
            if (speaking)
                balance[j] = smooth(balance[j], normalized, .15f, .128f);
            else if (level < .1f)
                balance[j] *= .85f;
        }
        const auto &[fundamental, body, formant, air] = balance;
        // Give the richer side more room. Width follows the spectrum more
        // slowly than height so fast consonants cannot jerk a crest sideways.
        float bias = .64f * (fundamental - air) + .36f * (body - formant);
        breadth += .046f * (level * bias - breadth);
        float attack = std::max(0.f, level - light);
        float bass = fundamental, vowel = body;
        float mid = formant, treble = air;
        // The bright line describes the current syllable. A quieter counterline
        // opens underneath it, voiced by complementary parts of the spectrum.
        const float lead[9] = {0,
                               2.1f * bass - 1.4f * treble,
                               -6.8f * bass + 2.4f * mid,
                               16 * vowel + 6 * bass - 3 * treble,
                               -14 * mid + 3 * bass,
                               15 * treble + 5 * mid - 4 * vowel,
                               -5.1f * treble + 2.7f * vowel,
                               1.4f * treble - 1.2f * mid,
                               0};
        const float answer[9] = {0,
                                 -1.2f * bass,
                                 6 * vowel - 3 * treble,
                                 -12 * bass - 4 * vowel + 3 * mid,
                                 9 * treble + 5 * vowel - 3 * bass,
                                 -11 * mid - 5 * treble + 3 * vowel,
                                 5 * treble - 3 * bass,
                                 -.9f * treble,
                                 0};
        // Keep the drawing open across vowels, including very quiet ones.
        // Blend toward a common span without pinning every crest to the rim.
        float peak = 0;
        for (int i = 1; i < 8; ++i)
            peak = std::max({peak, std::abs(lead[i]), std::abs(answer[i])});
        float stretch = level * std::min(2.f, 22.f / (peak + 7.f));
        for (int i = 1; i < 8; ++i) {
            auto &y = paths[i];
            float a = stretch * lead[i] - (i == 4 ? 4.f * attack : 0.f);
            // The counterline leans into one shoulder of the crest. A
            // small contribution from its neighbour breaks up mirrored loops.
            float counter = stretch * (.91f * answer[i] + .14f * answer[i + 1]);
            // A fine afterstroke catches up to the leading line. Its lag
            // is temporal, never a phase offset or an animated rotation.
            y[0] += .156f * (a - y[0]);
            y[1] += .115f * (counter - y[1]);
            float side = (i - 4) * .25f;
            float first = .80f - .13f * side;
            float second = .70f + .15f * side;
            y[2] += (.078f + .014f * side) * (std::lerp(y[1], y[0], first) - y[2]);
            y[3] += (.069f - .012f * side) * (std::lerp(y[0], y[1], second) - y[3]);
        }
    }
    void analyse() {
        // An overlapping 8 ms RMS estimate calms individual pitch periods.
        float rms = std::sqrt((blockPower + priorPower) / (2 * Hop));
        priorPower = blockPower;
        // WebRTC holds its decision briefly after speech. Drop that tail
        // on silence without mapping RMS to height anywhere above the floor.
        bool speaking = talking && rms > .00056f;
        // The envelope is cheaper than the FFT. Keep feeding the window in
        // silence, ready for the first consonant, but skip the transform.
        float power[12]{}, total = 0;
        if (speaking) {
            for (int i = 0; i < N; ++i)
                frame[i] = pcm[i] * window[i];
            fftwf_execute(plan);
            // 62.5 Hz bins. Narrow spacing near fundamentals, wider near sibilants.
            constexpr int edges[] = {1, 3, 5, 7, 10, 14, 20, 28, 39, 54, 74, 99, 129};
            float concentration = 0;
            for (int k = 0; k < 12; ++k) {
                for (int i = edges[k]; i < edges[k + 1]; ++i) {
                    float p = bins[i][0] * bins[i][0] + bins[i][1] * bins[i][1];
                    power[k] += p;
                    concentration += p * p;
                }
                total += power[k];
            }
            // Suppress broadband hiss during VAD hangover. The effective
            // number of occupied bins is independent of input gain.
            speaking = 39.f * concentration > total * total;
        }
        float target = speaking ? 1.f : 0.f;
        // Track energy without accumulating phase. Stops decay in place.
        level = smooth(level, target, .215f, .082f);
        if (level < .001f)
            level = 0;
        float inv = 1.f / (total + 1e-8f);
        for (int i = 0; i < 12; ++i) {
            float band = target * std::sqrt(power[i] * inv);
            bands[i] = smooth(bands[i], band, .265f, .093f);
            if (bands[i] < .0001f)
                bands[i] = 0;
        }
        // Give consonants and vocal resonances their own vertical controls.
        low = group(0, 3, 1.13f);
        middle = group(3, 7, 1.40f);
        high = group(7, 12, 2.3f);
        light = smooth(light, level, .084f, .069f);
        if (light < .001f)
            light = 0;
        if (quiet()) {
            breadth = 0;
            std::memset(paths, 0, sizeof paths);
            std::memset(balance, 0, sizeof balance);
        } else {
            trace(speaking);
        }
        blockPower = 0;
        pending = 0;
        memmove(pcm, pcm + Hop, (N - Hop) * sizeof(float));
    }

  public:
    float level = 0, low = 0, middle = 0, high = 0, light = 0;
    float bands[12]{};
    float paths[9][4]{};
    float breadth = 0;
    bool quiet() const { return level == 0 && light == 0 && low + middle + high < .002f; }
    Audio() {
        vad = WebRtcVad_Create();
        if (!vad || WebRtcVad_Init(vad) != 0 || WebRtcVad_set_mode(vad, 2) != 0) {
            if (vad)
                WebRtcVad_Free(vad);
            throw std::runtime_error("Voice detection initialization failed");
        }
        for (int i = 0; i < N; ++i)
            window[i] = .5f - .5f * std::cos(6.283185307f * i / N);
        plan = fftwf_plan_dft_r2c_1d(N, frame, bins, FFTW_ESTIMATE);
        if (!plan) {
            WebRtcVad_Free(vad);
            throw std::runtime_error("FFT initialization failed");
        }
    }
    Audio(const Audio &) = delete;
    Audio &operator=(const Audio &) = delete;
    ~Audio() {
        WebRtcVad_Free(vad);
        fftwf_destroy_plan(plan);
        if (fd >= 0)
            close(fd);
    }

    void feed(const int16_t *samples, int count) {
        for (int i = 0; i < count; ++i) {
            int16_t sample = samples ? samples[i] : 0;
            voiceFrame[filled++] = sample;
            if (filled == 160) {
                talking = detectVoice();
                filled = 0;
            }
            float x = sample / 32768.f;
            hp = .977f * hp + x - prev;
            if (std::abs(hp) < 1e-12f)
                hp = 0;
            prev = x;
            pcm[N - Hop + pending++] = hp;
            blockPower += hp * hp;
            if (pending == Hop)
                analyse();
        }
    }
    bool tick(const char *path, float dt) {
        if (fd < 0)
            fd = open(path, O_RDONLY | O_CLOEXEC);
        if (fd >= 0 && !pos)
            pos = findData();
        int16_t samples[3200];
        if (pos) {
            off_t end = lseek(fd, 0, SEEK_END);
            // A source that truncates its existing WAV can restart at byte zero.
            if (end >= 0 && end < pos) {
                pos = findData();
                return false;
            }
            pos = std::max(pos, end - off_t(sizeof samples));
            ssize_t bytes = pread(fd, samples, sizeof samples, pos);
            if (bytes >= 2) {
                pos += bytes & ~ssize_t(1);
                feed(samples, bytes / 2);
                gap = 0;
                return true;
            }
        }
        // Don't invent silence between normal device writes.
        gap += dt;
        if (gap > .05f && !quiet()) {
            feed(nullptr, int(dt * 16000));
            return true;
        }
        return false;
    }
};
