/* A Wayland client in the style of weston-simple-shm, built on the host
 * against the host's libwayland-client: a full-screen xdg_toplevel drawn
 * from a wl_shm pool in a memfd, redrawn on every frame callback. On
 * NodeOS it talks to liblx's in-process compositor (user/lx/src/wl.rs),
 * which puts the frames on the screen (docs/HOI4.md, M4).
 *
 *   wlshm [frames]          draw that many frames (default 120)
 *   wlshm [frames] input    also take the seat: set a cursor, print every
 *                           key, button and focus change, and stop early
 *                           when Escape is released */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>

#include "xdg-shell-client-protocol.h"

static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct xdg_wm_base *wm_base;
static struct wl_surface *surface;
static int width, height, configured, frames, wanted = 120;
static uint32_t *pixels;
static struct wl_buffer *buffer;
static struct wl_seat *seat;
static struct wl_surface *cursor_surface;
static struct wl_buffer *cursor_buffer;
static int input, quit, pointer_x, pointer_y;

static void global(void *data, struct wl_registry *registry, uint32_t name, const char *interface, uint32_t version)
{
	(void)data, (void)version;
	if (!strcmp(interface, "wl_compositor"))
		compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
	else if (!strcmp(interface, "wl_shm"))
		shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
	else if (!strcmp(interface, "xdg_wm_base"))
		wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
	else if (!strcmp(interface, "wl_seat") && input)
		seat = wl_registry_bind(registry, name, &wl_seat_interface, version < 5 ? version : 5);
}
static void global_remove(void *data, struct wl_registry *registry, uint32_t name) { (void)data, (void)registry, (void)name; }
static const struct wl_registry_listener registry_listener = {global, global_remove};

static void ping(void *data, struct xdg_wm_base *base, uint32_t serial) { (void)data; xdg_wm_base_pong(base, serial); }
static const struct xdg_wm_base_listener wm_base_listener = {ping};

static void toplevel_configure(void *data, struct xdg_toplevel *t, int32_t w, int32_t h, struct wl_array *states)
{
	(void)data, (void)t, (void)states;
	if (w > 0 && h > 0)
		width = w, height = h;
}
static void toplevel_close(void *data, struct xdg_toplevel *t) { (void)data, (void)t; }
static const struct xdg_toplevel_listener toplevel_listener = {toplevel_configure, toplevel_close};

static void surface_configure(void *data, struct xdg_surface *s, uint32_t serial)
{
	(void)data;
	xdg_surface_ack_configure(s, serial);
	configured = 1;
}
static const struct xdg_surface_listener xdg_surface_listener = {surface_configure};

/* The seat. Keys are Linux key codes: 1 is Escape, 30 is A. */
static void kb_keymap(void *d, struct wl_keyboard *k, uint32_t format, int32_t fd, uint32_t size)
{
	(void)d, (void)k;
	printf("wlshm: keymap format %u, %u bytes\n", format, size);
	close(fd);
}
static void kb_enter(void *d, struct wl_keyboard *k, uint32_t serial, struct wl_surface *s, struct wl_array *keys)
{
	(void)d, (void)k, (void)serial, (void)keys;
	printf("wlshm: keyboard enter%s\n", s == surface ? "" : " (another surface)");
}
static void kb_leave(void *d, struct wl_keyboard *k, uint32_t serial, struct wl_surface *s)
{
	(void)d, (void)k, (void)serial, (void)s;
	printf("wlshm: keyboard leave\n");
}
static void kb_key(void *d, struct wl_keyboard *k, uint32_t serial, uint32_t time, uint32_t key, uint32_t state)
{
	(void)d, (void)k, (void)serial, (void)time;
	printf("wlshm: key %u %s\n", key, state ? "pressed" : "released");
	if (key == 1 && !state)
		quit = 1;
}
static void kb_modifiers(void *d, struct wl_keyboard *k, uint32_t serial, uint32_t dep, uint32_t lat, uint32_t lock, uint32_t group)
{
	(void)d, (void)k, (void)serial, (void)lat, (void)lock, (void)group;
	printf("wlshm: modifiers %#x\n", dep);
}
static void kb_repeat(void *d, struct wl_keyboard *k, int32_t rate, int32_t delay) { (void)d, (void)k, (void)rate, (void)delay; }
static const struct wl_keyboard_listener keyboard_listener = {kb_keymap, kb_enter, kb_leave, kb_key, kb_modifiers, kb_repeat};

static void ptr_enter(void *d, struct wl_pointer *p, uint32_t serial, struct wl_surface *s, wl_fixed_t x, wl_fixed_t y)
{
	(void)d, (void)s;
	pointer_x = wl_fixed_to_int(x), pointer_y = wl_fixed_to_int(y);
	printf("wlshm: pointer enter at %d,%d\n", pointer_x, pointer_y);
	wl_pointer_set_cursor(p, serial, cursor_surface, 0, 0);
}
static void ptr_leave(void *d, struct wl_pointer *p, uint32_t serial, struct wl_surface *s) { (void)d, (void)p, (void)serial, (void)s; }
static void ptr_motion(void *d, struct wl_pointer *p, uint32_t time, wl_fixed_t x, wl_fixed_t y)
{
	(void)d, (void)p, (void)time;
	pointer_x = wl_fixed_to_int(x), pointer_y = wl_fixed_to_int(y);
}
static void ptr_button(void *d, struct wl_pointer *p, uint32_t serial, uint32_t time, uint32_t button, uint32_t state)
{
	(void)d, (void)p, (void)serial, (void)time;
	printf("wlshm: button %#x %s at %d,%d\n", button, state ? "pressed" : "released", pointer_x, pointer_y);
}
static void ptr_axis(void *d, struct wl_pointer *p, uint32_t time, uint32_t axis, wl_fixed_t value) { (void)d, (void)p, (void)time, (void)axis, (void)value; }
static void ptr_frame(void *d, struct wl_pointer *p) { (void)d, (void)p; }
static void ptr_axis_source(void *d, struct wl_pointer *p, uint32_t s) { (void)d, (void)p, (void)s; }
static void ptr_axis_stop(void *d, struct wl_pointer *p, uint32_t t, uint32_t a) { (void)d, (void)p, (void)t, (void)a; }
static void ptr_axis_discrete(void *d, struct wl_pointer *p, uint32_t a, int32_t v) { (void)d, (void)p, (void)a, (void)v; }
static const struct wl_pointer_listener pointer_listener = {ptr_enter, ptr_leave, ptr_motion, ptr_button, ptr_axis,
							    ptr_frame, ptr_axis_source, ptr_axis_stop, ptr_axis_discrete};

/* A 16x16 arrow-ish cursor: an opaque white triangle with a black edge. */
static void make_cursor(void)
{
	int size = 16 * 16 * 4;
	int fd = memfd_create("wlshm-cursor", MFD_CLOEXEC);
	if (fd < 0 || ftruncate(fd, size) != 0)
		return;
	uint32_t *p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	for (int y = 0; y < 16; y++)
		for (int x = 0; x < 16; x++)
			p[y * 16 + x] = x > y ? 0 : (x == 0 || x == y || y == 15) ? 0xff000000 : 0xffffffff;
	struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, size);
	cursor_buffer = wl_shm_pool_create_buffer(pool, 0, 16, 16, 64, WL_SHM_FORMAT_ARGB8888);
	wl_shm_pool_destroy(pool);
	close(fd);
	cursor_surface = wl_compositor_create_surface(compositor);
	wl_surface_attach(cursor_surface, cursor_buffer, 0, 0);
	wl_surface_commit(cursor_surface);
}

static void draw(int frame)
{
	/* A blue-to-green gradient with a white bar that moves each frame. */
	for (int y = 0; y < height; y++)
		for (int x = 0; x < width; x++) {
			uint32_t g = (uint32_t)(255 * x / width), b = (uint32_t)(255 * y / height);
			int bar = x >= (frame * 8) % width && x < (frame * 8) % width + 40;
			pixels[y * width + x] = bar ? 0xffffffff : 0xff000000 | (g << 8) | b;
		}
}

static const struct wl_callback_listener frame_listener;

static void redraw(void *data, struct wl_callback *callback, uint32_t time)
{
	(void)data, (void)time;
	if (callback)
		wl_callback_destroy(callback);
	frames++;
	draw(frames);
	wl_surface_attach(surface, buffer, 0, 0);
	wl_surface_damage(surface, 0, 0, width, height);
	if (frames < wanted) {
		struct wl_callback *next = wl_surface_frame(surface);
		wl_callback_add_listener(next, &frame_listener, NULL);
	}
	wl_surface_commit(surface);
}
static const struct wl_callback_listener frame_listener = {redraw};

int main(int argc, char **argv)
{
	if (argc > 1)
		wanted = atoi(argv[1]);
	input = argc > 2 && !strcmp(argv[2], "input");
	struct wl_display *display = wl_display_connect(NULL);
	if (!display) {
		printf("wlshm: no Wayland display\n");
		return 1;
	}
	struct wl_registry *registry = wl_display_get_registry(display);
	wl_registry_add_listener(registry, &registry_listener, NULL);
	wl_display_roundtrip(display);
	if (!compositor || !shm || !wm_base) {
		printf("wlshm: missing globals\n");
		return 1;
	}
	xdg_wm_base_add_listener(wm_base, &wm_base_listener, NULL);
	if (input) {
		if (!seat) {
			printf("wlshm: no seat\n");
			return 1;
		}
		make_cursor();
		wl_keyboard_add_listener(wl_seat_get_keyboard(seat), &keyboard_listener, NULL);
		wl_pointer_add_listener(wl_seat_get_pointer(seat), &pointer_listener, NULL);
	}
	surface = wl_compositor_create_surface(compositor);
	struct xdg_surface *xdg_surface = xdg_wm_base_get_xdg_surface(wm_base, surface);
	xdg_surface_add_listener(xdg_surface, &xdg_surface_listener, NULL);
	struct xdg_toplevel *toplevel = xdg_surface_get_toplevel(xdg_surface);
	xdg_toplevel_add_listener(toplevel, &toplevel_listener, NULL);
	xdg_toplevel_set_title(toplevel, "wlshm");
	wl_surface_commit(surface);
	while (!configured && wl_display_dispatch(display) != -1)
		;
	if (!width)
		width = 640, height = 480;

	int stride = width * 4, size = stride * height;
	int fd = memfd_create("wlshm", MFD_CLOEXEC);
	if (fd < 0 || ftruncate(fd, size) != 0) {
		printf("wlshm: memfd failed\n");
		return 1;
	}
	pixels = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, size);
	buffer = wl_shm_pool_create_buffer(pool, 0, width, height, stride, WL_SHM_FORMAT_XRGB8888);
	wl_shm_pool_destroy(pool);
	close(fd);

	redraw(NULL, NULL, 0);
	while (frames < wanted && !quit && wl_display_dispatch(display) != -1)
		;
	wl_display_roundtrip(display);
	printf("wlshm: %d frames at %dx%d\n", frames, width, height);
	wl_display_disconnect(display);
	return 0;
}
