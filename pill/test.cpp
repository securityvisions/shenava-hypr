#include "audio.hpp"
#include <cassert>
#include <cstdio>
#include <vector>

static std::vector<int16_t> tone(float hz, float amplitude, int count) {
    std::vector<int16_t> data(count);
    for (int i = 0; i < count; ++i)
        data[i] = int16_t(amplitude * std::sin(i * hz * 6.283185307f / 16000.f));
    return data;
}
static int dominant(const Audio &a) {
    int index = 0;
    for (int i = 1; i < 12; ++i)
        if (a.bands[i] > a.bands[index])
            index = i;
    return index;
}
int main() {
    Audio a;
    a.feed(nullptr, 16000);
    assert(a.quiet());
    auto bass = tone(225, 5000, 8000);
    auto high = tone(3750, 5000, 8000);
    a.feed(bass.data(), 192);
    assert(a.level > 0);
    a.feed(bass.data() + 192, 448);
    assert(a.paths[3][0] > 2.f && a.paths[3][0] > a.paths[3][2]);
    assert(a.light > 0 && a.light < a.level);
    a.feed(bass.data() + 640, bass.size() - 640);
    assert(a.level > .8f && a.level <= 1);
    assert(dominant(a) == 1);
    assert(a.low > a.high && a.breadth > .25f);
    // Equal-amplitude tones must redraw the contour, even when the meter
    // barely changes. A held note must not rotate or drift.
    float bassLevel = a.level;
    assert(a.paths[3][0] > 10 && a.paths[5][0] < 0);
    auto mid = tone(1000, 5000, 8000);
    a.feed(mid.data(), mid.size());
    assert(a.paths[4][0] < -10 && std::abs(a.paths[3][0]) < 1);
    a.feed(high.data(), high.size());
    assert(a.paths[5][0] > 10 && a.paths[3][0] < 0);
    assert(std::abs(a.level - bassLevel) < .04f);
    assert(a.breadth < -.25f);
    float heldWidth = a.breadth;
    float held[9][4];
    memcpy(held, a.paths, sizeof held);
    a.feed(high.data(), high.size());
    for (int i = 0; i < 9; ++i)
        for (int k = 0; k < 4; ++k)
            assert(std::abs(held[i][k] - a.paths[i][k]) < .1f);
    assert(std::abs(heldWidth - a.breadth) < .01f);
    assert(dominant(a) == 9);
    assert(a.low < a.high);
    a.feed(nullptr, 1600);
    assert(a.level < .16f);
    a.feed(nullptr, 6400);
    assert(a.quiet());
    assert(a.breadth == 0);
    for (auto &point : a.paths)
        for (float v : point)
            assert(v == 0.f);
    // Identical PCM delivered as one buffer or irregular writes must produce the same wave.
    Audio whole, fragments;
    whole.feed(high.data(), high.size());
    for (int offset = 0; offset < 8000; offset += 173)
        fragments.feed(high.data() + offset, std::min(173, 8000 - offset));
    assert(whole.level == fragments.level && whole.light == fragments.light);
    assert(!memcmp(whole.bands, fragments.bands, sizeof whole.bands));
    assert(whole.breadth == fragments.breadth);
    assert(!memcmp(whole.paths, fragments.paths, sizeof whole.paths));

    // A quiet voiced sound and its 30 dB louder copy should have the
    // same span, with a smooth attack and a release that settles in place.
    float referenceSpan = 0;
    for (float amplitude : {120.f, 1200.f, 3795.f}) {
        Audio voice;
        std::vector<int16_t> sound(8000);
        for (int i = 0; i < 8000; ++i) {
            float t = i / 16000.f;
            float phase = 6.283185307f * (160 * t + 13 * t * t);
            sound[i] =
                int16_t(amplitude *
                        (std::sin(phase) + .59f * std::sin(2 * phase) + .46f * std::sin(4 * phase) +
                         .38f * std::sin(7 * phase) + .23f * std::sin(9 * phase)));
        }
        voice.feed(sound.data(), sound.size());
        float top = 0, bottom = 0;
        for (auto &point : voice.paths) {
            top = std::max(top, std::max(point[0], point[1]));
            bottom = std::min(bottom, std::min(point[0], point[1]));
        }
        float span = top - bottom;
        assert(voice.level > .98f && span > 20);
        assert(!referenceSpan || std::abs(span - referenceSpan) < 1);
        referenceSpan = span;
        voice.feed(nullptr, 640);
        assert(voice.level > .2f && voice.level < .7f);
        voice.feed(nullptr, 1600);
        assert(voice.level < .1f && voice.light > voice.level);
        voice.feed(nullptr, 8000);
        assert(voice.quiet());
    }
    Audio quiet;
    auto room = tone(125, 22, 16000);
    quiet.feed(room.data(), room.size());
    assert(quiet.level == 0);
    // Broadband microphone hiss should not reopen the drawing in a pause.
    Audio background;
    uint32_t seed = 123;
    auto speech = tone(225, 4000, 8000);
    background.feed(speech.data(), speech.size());
    assert(background.level > .95f);
    for (int i = 0; i < 16000; ++i) {
        seed = seed * 1664525u + 1013904223u;
        room[i] = int16_t(int(seed >> 24) - 128);
    }
    background.feed(room.data(), room.size());
    assert(background.quiet());
    puts("Passed: silence, 12 ms onset, spectral separation, release, chunk invariance, gain "
         "invariance, edge decay, noise gate, contour separation and stability");
}
