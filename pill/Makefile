BUILD = build
PROTO = $(BUILD)/layer.o $(BUILD)/xdg.o $(BUILD)/fractional.o $(BUILD)/viewporter.o
XML = $(shell pkg-config --variable=pkgdatadir wayland-protocols)
PKGS = wayland-client wayland-egl egl glesv2 fftw3f webrtc-audio-processing-1
CXXFLAGS += -O3 -std=c++20 -Wall -Wextra -I$(BUILD) $(shell pkg-config --cflags $(PKGS))
LDLIBS += $(shell pkg-config --libs $(PKGS))

all: $(BUILD)/shenava-pill
$(BUILD):
	mkdir -p $@
$(BUILD)/layer.h: layer.xml | $(BUILD)
	wayland-scanner client-header $< $@
$(BUILD)/layer.c: layer.xml | $(BUILD)
	wayland-scanner private-code $< $@
$(BUILD)/fractional.h $(BUILD)/fractional.c: $(XML)/staging/fractional-scale/fractional-scale-v1.xml
$(BUILD)/viewporter.h $(BUILD)/viewporter.c: $(XML)/stable/viewporter/viewporter.xml
$(BUILD)/fractional.h $(BUILD)/viewporter.h: | $(BUILD)
	wayland-scanner client-header $< $@
$(BUILD)/xdg.c: $(XML)/stable/xdg-shell/xdg-shell.xml
$(BUILD)/xdg.c $(BUILD)/fractional.c $(BUILD)/viewporter.c: | $(BUILD)
	wayland-scanner private-code $< $@
$(BUILD)/%.o: $(BUILD)/%.c
	$(CC) -O2 -c $< -o $@
$(BUILD)/shader.h: wave.frag | $(BUILD)
	{ echo 'R"GLSL('; cat $<; echo ')GLSL"'; } > $@
$(BUILD)/shenava-pill: main.cpp audio.hpp $(BUILD)/shader.h $(BUILD)/layer.h $(BUILD)/fractional.h $(BUILD)/viewporter.h $(PROTO)
	$(CXX) $(CXXFLAGS) $< $(PROTO) -o $@ $(LDLIBS)

.PHONY: check
check: all
	$(CXX) $(CXXFLAGS) test.cpp -o $(BUILD)/test $(LDLIBS)
	$(BUILD)/test
	$(BUILD)/shenava-pill --render 120 1 </dev/null >/dev/null
