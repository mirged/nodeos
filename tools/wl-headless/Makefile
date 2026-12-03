# wl-headless: the smallest Wayland compositor that SDL2 and Mesa's EGL will
# run against, without a screen. A host tool: it rehearses on Linux the
# protocol subset NodeOS's in-process compositor implements (docs/HOI4.md,
# M0 and M4), and saves what the client draws as PPM screenshots.
XDG_SHELL := $(shell pkg-config --variable=pkgdatadir wayland-protocols)/stable/xdg-shell/xdg-shell.xml
OUT ?= ../../build/wl-headless
CFLAGS ?= -O2 -g -Wall -Wextra
LIBS := $(shell pkg-config --cflags --libs wayland-server xkbcommon)

$(OUT)/wl-headless: wl-headless.c $(OUT)/xdg-shell-protocol.c $(OUT)/xdg-shell-server-protocol.h
	$(CC) $(CFLAGS) -I$(OUT) -o $@ wl-headless.c $(OUT)/xdg-shell-protocol.c $(LIBS)

$(OUT)/xdg-shell-protocol.c: | $(OUT)
	wayland-scanner private-code $(XDG_SHELL) $@

$(OUT)/xdg-shell-server-protocol.h: | $(OUT)
	wayland-scanner server-header $(XDG_SHELL) $@

$(OUT):
	mkdir -p $@
