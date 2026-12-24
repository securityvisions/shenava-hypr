#include <thread>
#include <csignal>
#include <stdexcept>
#include "audio.hpp"
#include "layer.h"
#include "fractional.h"
#include "viewporter.h"
#include <EGL/egl.h>
#include <GLES3/gl3.h>
#include <wayland-egl.h>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/syscall.h>
#include <vector>
#include <string>
#include <memory>

using Clock = std::chrono::steady_clock;
constexpr int W = 232, H = 90;
static void require(bool ok, const char *why) {
    if (!ok)
        throw std::runtime_error(why);
}

struct Output {
    wl_output *handle;
    std::string name;
};
struct Desktop {
    wl_display *display = nullptr;
    wl_compositor *compositor = nullptr;
    zwlr_layer_shell_v1 *shell = nullptr;
    wl_surface *surface = nullptr;
    wl_egl_window *window = nullptr;
    wp_viewporter *viewporter = nullptr;
    wp_fractional_scale_manager_v1 *fractional = nullptr;
    float density = 1;
    bool configured = false, closed = false;
    std::vector<std::unique_ptr<Output>> outputs;

    static void global(void *ctx, wl_registry *reg, uint32_t id, const char *type, uint32_t ver) {
        auto &d = *static_cast<Desktop *>(ctx);
        if (!strcmp(type, "wl_compositor") && ver >= 3)
            d.compositor = (wl_compositor *)wl_registry_bind(reg, id, &wl_compositor_interface, 3);
        if (!strcmp(type, "zwlr_layer_shell_v1"))
            d.shell =
                (zwlr_layer_shell_v1 *)wl_registry_bind(reg, id, &zwlr_layer_shell_v1_interface, 1);
        if (!strcmp(type, "wp_viewporter"))
            d.viewporter = (wp_viewporter *)wl_registry_bind(reg, id, &wp_viewporter_interface, 1);
        if (!strcmp(type, "wp_fractional_scale_manager_v1"))
            d.fractional = (wp_fractional_scale_manager_v1 *)wl_registry_bind(
                reg, id, &wp_fractional_scale_manager_v1_interface, 1);
        if (!strcmp(type, "wl_output") && ver >= 4) {
            static const wl_output_listener listener{
                [](void *, wl_output *, int, int, int, int, int, const char *, const char *, int) {
                },
                [](void *, wl_output *, uint32_t, int, int, int) {},
                [](void *, wl_output *) {},
                [](void *, wl_output *, int) {},
                [](void *o, wl_output *, const char *name) {
                    static_cast<Output *>(o)->name = name;
                },
                [](void *, wl_output *, const char *) {}};
            auto out = std::make_unique<Output>();
            out->handle = (wl_output *)wl_registry_bind(reg, id, &wl_output_interface, 4);
            wl_output_add_listener(out->handle, &listener, out.get());
            d.outputs.push_back(std::move(out));
        }
    }

    void init(const char *name, int scale) {
        display = wl_display_connect(nullptr);
        require(display, "no Wayland display");
        auto reg = wl_display_get_registry(display);
        static const wl_registry_listener globals{global, [](void *, wl_registry *, uint32_t) {}};
        wl_registry_add_listener(reg, &globals, this);
        wl_display_roundtrip(display);
        wl_display_roundtrip(display);
        require(shell && compositor, "layer shell unavailable");
        wl_output *monitor = nullptr;
        for (auto &out : outputs)
            if (out->name == name)
                monitor = out->handle;
        surface = wl_compositor_create_surface(compositor);
        auto layer = zwlr_layer_shell_v1_get_layer_surface(
            shell, surface, monitor, ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY, "shenava-pill");
        static const zwlr_layer_surface_v1_listener listener{
            [](void *ctx, zwlr_layer_surface_v1 *layer, uint32_t serial, uint32_t, uint32_t) {
                zwlr_layer_surface_v1_ack_configure(layer, serial);
                static_cast<Desktop *>(ctx)->configured = true;
            },
            [](void *ctx, zwlr_layer_surface_v1 *) { static_cast<Desktop *>(ctx)->closed = true; }};
        zwlr_layer_surface_v1_add_listener(layer, &listener, this);
        zwlr_layer_surface_v1_set_size(layer, W, H);
        zwlr_layer_surface_v1_set_anchor(layer, ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP);
        zwlr_layer_surface_v1_set_exclusive_zone(layer, 0);
        zwlr_layer_surface_v1_set_keyboard_interactivity(layer, 0);
        auto empty = wl_compositor_create_region(compositor);
        wl_surface_set_input_region(surface, empty);
        wl_region_destroy(empty);
        density = scale;
        if (fractional && viewporter) {
            // Request physical pixels, even on a fractional desktop. Filtering an
            // oversized integer buffer would blur the spaces between the lines.
            auto viewport = wp_viewporter_get_viewport(viewporter, surface);
            wp_viewport_set_destination(viewport, W, H);
            auto preferred =
                wp_fractional_scale_manager_v1_get_fractional_scale(fractional, surface);
            static const wp_fractional_scale_v1_listener scales{
                [](void *ctx, wp_fractional_scale_v1 *, uint32_t units) {
                    static_cast<Desktop *>(ctx)->density = std::clamp(units / 120.f, .5f, 4.f);
                }};
            wp_fractional_scale_v1_add_listener(preferred, &scales, this);
        } else {
            wl_surface_set_buffer_scale(surface, scale);
        }
        wl_surface_commit(surface);
        while (!closed && !configured)
            require(wl_display_dispatch(display) >= 0, "configure failed");
        require(configured, "output closed");
        window = wl_egl_window_create(surface, std::lround(W * density), std::lround(H * density));
        require(window, "Wayland EGL window failed");
    }
    bool pump() {
        // EGL shares this connection. A readable socket may contain only EGL
        // events. Never wait for another event on the application queue.
        while (wl_display_prepare_read(display) != 0) {
            if (wl_display_dispatch_pending(display) < 0 || closed)
                return false;
        }
        wl_display_flush(display);
        pollfd p{wl_display_get_fd(display), POLLIN, 0};
        if (poll(&p, 1, 0) > 0 && (p.revents & POLLIN)) {
            if (wl_display_read_events(display) < 0 || wl_display_dispatch_pending(display) < 0)
                return false;
        } else {
            wl_display_cancel_read(display);
            if (p.revents & (POLLERR | POLLHUP | POLLNVAL))
                return false;
        }
        return !closed;
    }
};

static GLuint shader(GLenum type, const char *src) {
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, nullptr);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[2048]{};
        glGetShaderInfoLog(s, sizeof log, nullptr, log);
        require(false, log);
    }
    return s;
}

struct Renderer {
    EGLDisplay display;
    EGLSurface surface;
    GLint audio, curves, curvature, breadth, clocking, processing, resolution, scaleUniform;
    float currentScale = 0;
    void resize(Desktop &d, float density) {
        currentScale = density;
        int w = std::lround(W * density), h = std::lround(H * density);
        if (d.window)
            wl_egl_window_resize(d.window, w, h, 0, 0);
        glUniform2f(resolution, w, h);
        glUniform1f(scaleUniform, density);
        glViewport(0, 0, w, h);
    }
    float workAge = 0;
    void init(Desktop &d, int scale) {
        bool offline = !d.window;
        display = offline ? eglGetPlatformDisplay(0x31DD /* EGL_PLATFORM_SURFACELESS_MESA */,
                                                  nullptr, nullptr)
                          : eglGetDisplay((EGLNativeDisplayType)d.display);
        require(eglInitialize(display, nullptr, nullptr), "EGL unavailable");
        EGLint attrs[] = {EGL_SURFACE_TYPE,
                          offline ? EGL_PBUFFER_BIT : EGL_WINDOW_BIT,
                          EGL_RED_SIZE,
                          8,
                          EGL_GREEN_SIZE,
                          8,
                          EGL_BLUE_SIZE,
                          8,
                          EGL_ALPHA_SIZE,
                          8,
                          EGL_RENDERABLE_TYPE,
                          EGL_OPENGL_ES3_BIT,
                          EGL_NONE};
        EGLint n = 0;
        EGLConfig config;
        require(eglChooseConfig(display, attrs, &config, 1, &n) && n, "no RGBA GLES3 config");
        EGLint contextAttrs[] = {EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE};
        auto context = eglCreateContext(display, config, EGL_NO_CONTEXT, contextAttrs);
        EGLint size[] = {EGL_WIDTH, W * scale, EGL_HEIGHT, H * scale, EGL_NONE};
        surface = offline ? eglCreatePbufferSurface(display, config, size)
                          : eglCreateWindowSurface(display, config, (EGLNativeWindowType)d.window,
                                                   nullptr);
        require(eglMakeCurrent(display, surface, surface, context), "EGL context failed");
        eglSwapInterval(display, 0);
        const char *vert =
            "#version 300 es\nvoid main(){ vec2 "
            "p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.-1.,0.,1.);}";
        const char *frag =
#include "shader.h"
            ;
        auto program = glCreateProgram();
        glAttachShader(program, shader(GL_VERTEX_SHADER, vert));
        glAttachShader(program, shader(GL_FRAGMENT_SHADER, frag));
        glLinkProgram(program);
        GLint ok;
        glGetProgramiv(program, GL_LINK_STATUS, &ok);
        require(ok, "program link failed");
        glUseProgram(program);
        resolution = glGetUniformLocation(program, "resolution");
        scaleUniform = glGetUniformLocation(program, "scale");
        breadth = glGetUniformLocation(program, "breadth");
        curvature = glGetUniformLocation(program, "bends[0]");
        curves = glGetUniformLocation(program, "paths[0]");
        audio = glGetUniformLocation(program, "energy");
        processing = glGetUniformLocation(program, "workAge");
        clocking = glGetUniformLocation(program, "clocking");
        resize(d, offline ? scale : d.density);
    }
    void draw(const Audio &a, float elapsed, float dt, int mode, float age) {
        // Keep a continuous animation clock even when the daemon is faster
        // than the shrink transition. Cancelling never starts the dots.
        if (mode == 1 || mode == 2)
            workAge += dt;
        glUniform1f(processing, workAge);
        // Solve the four natural cubic splines once per draw. The endpoints
        // have zero curvature. Store one sixth of each second derivative.
        float bends[9][4]{}, inverse[9]{};
        for (int i = 1; i < 8; ++i) {
            inverse[i] = 1.f / (4.f - inverse[i - 1]);
            for (int k = 0; k < 4; ++k) {
                float diff = a.paths[i + 1][k] - 2 * a.paths[i][k] + a.paths[i - 1][k];
                bends[i][k] = (diff - bends[i - 1][k]) * inverse[i];
            }
        }
        for (int i = 7; i > 0; --i)
            for (int k = 0; k < 4; ++k)
                bends[i][k] -= inverse[i] * bends[i + 1][k];
        glUniform1f(breadth, a.breadth);
        glUniform4fv(curvature, 9, bends[0]);
        glUniform4fv(curves, 9, a.paths[0]);
        glUniform4f(audio, a.level, a.low, a.middle, a.high);
        glUniform4f(clocking, elapsed, a.light, age, mode);
        glDrawArrays(GL_TRIANGLES, 0, 3);
    }
};

// Preview uses the very same shader, with s16le 16k mono on stdin.
int render(int frames, int scale) {
    Desktop d;
    Renderer r;
    r.init(d, scale);
    Audio a;
    std::vector<uint8_t> pixels(W * H * scale * scale * 4);
    for (int i = 0; i < frames; i++) {
        int16_t samples[267]{};
        int count = (i + 1) * 16000 / 60 - i * 16000 / 60;
        if (fread(samples, 2, count, stdin) < size_t(count) && ferror(stdin))
            return 1;
        int mode = i >= frames - 32 ? 2 : i >= frames - 105 ? 1 : 0;
        a.feed(mode ? nullptr : samples, count);
        r.draw(a, i / 60.f, 1.f / 60, mode, (i - frames + (mode == 2 ? 32 : 105)) / 60.f);
        glReadPixels(0, 0, W * scale, H * scale, GL_RGBA, GL_UNSIGNED_BYTE, pixels.data());
        fwrite(pixels.data(), 1, pixels.size(), stdout);
    }
    return 0;
}

struct Session {
    sockaddr_un addr{};
    int sock = -1, owner = -1, mode = 0;
    float changed = 0;
    void watch(int pid) {
        if (owner >= 0)
            close(owner);
        owner = syscall(SYS_pidfd_open, pid, 0);
    }
    void init(int pid) {
        watch(pid);
        require(owner >= 0, "recorder exited");
        sock = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        addr.sun_family = AF_UNIX;
        snprintf(addr.sun_path, sizeof addr.sun_path, "pill-%d.sock", pid);
        unlink(addr.sun_path);
        require(bind(sock, (sockaddr *)&addr, sizeof addr) == 0, "control socket failed");
    }
    bool update(float now) {
        char buf[64];
        ssize_t n;
        while ((n = recv(sock, buf, sizeof buf - 1, 0)) > 0) {
            buf[n] = 0;
            if (buf[0] == 'w') {
                mode = 1;
                watch(atoi(buf + 1));
            } else
                mode = buf[0] == 'd' ? 2 : 3;
            changed = now;
        }
        if (mode >= 2)
            return now - changed < (mode == 2 ? .52f : .19f);
        pollfd p{owner, POLLIN, 0};
        if (owner < 0 || poll(&p, 1, 0) > 0) {
            // The producer sends its final message before exiting.
            if (pollfd q{sock, POLLIN, 0}; poll(&q, 1, 0) > 0)
                return true;
            mode = 3;
            changed = now;
        }
        return true;
    }
    ~Session() {
        if (sock >= 0)
            unlink(addr.sun_path);
    }
};

// Bound a stalled compositor round-trip or GPU buffer swap independently
// of the event loop. This signal belongs only to the renderer. The name
// is immutable while armed and both calls in the handler are signal-safe.
static char controlPath[sizeof(sockaddr_un::sun_path)];
static void stalled(int) {
    unlink(controlPath);
    _exit(1);
}

int main(int argc, char **argv) try {
    if (argc == 4 && !strcmp(argv[1], "--render"))
        return render(atoi(argv[2]), std::clamp(atoi(argv[3]), 1, 5));
    require(argc == 4, "expected recorder PID, monitor, scale");
    int scale = std::clamp(atoi(argv[3]), 1, 3);
    Session s;
    s.init(atoi(argv[1]));
    memcpy(controlPath, s.addr.sun_path, sizeof controlPath);
    std::signal(SIGALRM, stalled);
    alarm(4);
    Desktop d;
    d.init(argv[2], scale);
    Renderer r;
    r.init(d, scale);
    Audio audio;
    auto start = Clock::now(), last = start, next = start;
    auto heartbeat = start;
    bool resting = false;
    while (d.pump()) {
        auto now = Clock::now();
        if (now >= heartbeat) {
            alarm(3);
            heartbeat = now + std::chrono::seconds(1);
        }
        float t = std::chrono::duration<float>(now - start).count();
        float dt = std::clamp(std::chrono::duration<float>(now - last).count(), .001f, .1f);
        last = now;
        if (!s.update(t))
            break;
        const bool fresh = s.mode == 0 && audio.tick("rec.wav", dt);
        if (s.mode != 0 && r.workAge <= .19f)
            audio.feed(nullptr, int(dt * 16000));
        // Continue polling the WAV at 60 Hz in silence but stop presenting
        // identical frames. Newly arriving speech does not wait for an idle timer.
        bool quiet = s.mode == 0 && t > .35f && audio.quiet();
        bool changed = d.density != r.currentScale;
        if (changed)
            r.resize(d, d.density);
        if (changed || s.mode != 0 || t <= .35f || (fresh && !(resting && quiet))) {
            r.draw(audio, t, dt, s.mode, t - s.changed);
            if (!eglSwapBuffers(r.display, r.surface))
                return 1;
        }
        resting = quiet;
        constexpr int fps = 60;
        next = std::max(next + std::chrono::nanoseconds(1000000000 / fps), Clock::now());
        std::this_thread::sleep_until(next);
    }
} catch (const std::exception &error) {
    fprintf(stderr, "shenava-pill: %s\n", error.what());
    return 1;
}
