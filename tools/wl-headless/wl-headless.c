/* wl-headless: a Wayland compositor with no screen, for one client.
 *
 * It offers exactly what NodeOS's in-process compositor will (docs/HOI4.md,
 * M4): wl_compositor, wl_shm, xdg_wm_base with one maximised toplevel,
 * wl_seat (pointer and keyboard, with an xkb keymap), wl_output, and frame
 * callbacks paced at 60 Hz. What the client commits is copied into a
 * framebuffer, which is written out as PPM screenshots. If SDL2 and Mesa's
 * EGL run against this, they will run against NodeOS's.
 *
 *   wl-headless [-s socket] [-o shot-dir] [-i shot-interval-ms] [-W w] [-H h]
 *
 * Clients connect with WAYLAND_DISPLAY=<socket> (default "wayland-headless",
 * in $XDG_RUNTIME_DIR). SIGUSR1 writes a screenshot now. */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include <wayland-server.h>
#include <xkbcommon/xkbcommon.h>

#include "xdg-shell-server-protocol.h"

static int width = 1920, height = 1080;
static uint32_t *screen;
static const char *shot_dir;
static int shot_interval_ms;
static unsigned shot_count, commit_count;
static struct wl_display *display;
static struct wl_list ready_callbacks; /* frame callbacks due at the next tick */
static uint32_t next_serial = 1;

static uint32_t now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void write_shot(void)
{
	if (!shot_dir)
		return;
	char path[4096];
	snprintf(path, sizeof path, "%s/frame-%04u.ppm", shot_dir, shot_count++);
	FILE *f = fopen(path, "wb");
	if (!f)
		return;
	fprintf(f, "P6\n%d %d\n255\n", width, height);
	for (int i = 0; i < width * height; i++) {
		uint32_t p = screen[i];
		unsigned char rgb[3] = {p >> 16, p >> 8, p};
		fwrite(rgb, 1, 3, f);
	}
	fclose(f);
	fprintf(stderr, "wl-headless: %s (%u commits)\n", path, commit_count);
}

static void destroy_request(struct wl_client *client, struct wl_resource *resource)
{
	(void)client;
	wl_resource_destroy(resource);
}

static void unlink_resource(struct wl_resource *resource)
{
	wl_list_remove(wl_resource_get_link(resource));
}

/* ---- wl_surface --------------------------------------------------------- */

struct surface {
	struct wl_resource *resource;
	struct wl_resource *buffer;     /* attached, not yet committed */
	struct wl_listener buffer_gone;
	int attached;
	struct wl_list frames;          /* frame callbacks for the next commit */
	struct wl_resource *xdg_surface;
	struct wl_resource *toplevel;
	int configured;
};

static void buffer_destroyed(struct wl_listener *listener, void *data)
{
	(void)data;
	struct surface *s = wl_container_of(listener, s, buffer_gone);
	s->buffer = NULL;
	wl_list_remove(&s->buffer_gone.link);
	wl_list_init(&s->buffer_gone.link);
}

static void surface_attach(struct wl_client *c, struct wl_resource *r, struct wl_resource *buffer, int32_t x, int32_t y)
{
	(void)c, (void)x, (void)y;
	struct surface *s = wl_resource_get_user_data(r);
	wl_list_remove(&s->buffer_gone.link);
	wl_list_init(&s->buffer_gone.link);
	s->buffer = buffer;
	s->attached = 1;
	if (buffer)
		wl_resource_add_destroy_listener(buffer, &s->buffer_gone);
}

static void surface_damage(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h)
{
	(void)c, (void)r, (void)x, (void)y, (void)w, (void)h;
}

static void surface_frame(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct surface *s = wl_resource_get_user_data(r);
	struct wl_resource *cb = wl_resource_create(c, &wl_callback_interface, 1, id);
	if (!cb) {
		wl_client_post_no_memory(c);
		return;
	}
	wl_resource_set_implementation(cb, NULL, NULL, unlink_resource);
	wl_list_insert(s->frames.prev, wl_resource_get_link(cb));
}

static void surface_region(struct wl_client *c, struct wl_resource *r, struct wl_resource *region)
{
	(void)c, (void)r, (void)region;
}

static void send_configure(struct surface *s)
{
	struct wl_array states;
	wl_array_init(&states);
	uint32_t *state = wl_array_add(&states, sizeof *state);
	*state = XDG_TOPLEVEL_STATE_MAXIMIZED;
	state = wl_array_add(&states, sizeof *state);
	*state = XDG_TOPLEVEL_STATE_ACTIVATED;
	xdg_toplevel_send_configure(s->toplevel, width, height, &states);
	wl_array_release(&states);
	xdg_surface_send_configure(s->xdg_surface, next_serial++);
	s->configured = 1;
}

static void copy_buffer(struct wl_resource *buffer)
{
	struct wl_shm_buffer *shm = wl_shm_buffer_get(buffer);
	if (!shm)
		return;
	int w = wl_shm_buffer_get_width(shm), h = wl_shm_buffer_get_height(shm);
	int stride = wl_shm_buffer_get_stride(shm);
	wl_shm_buffer_begin_access(shm);
	const char *data = wl_shm_buffer_get_data(shm);
	for (int y = 0; y < h && y < height; y++)
		memcpy(screen + (size_t)y * width, data + (size_t)y * stride, (size_t)(w < width ? w : width) * 4);
	wl_shm_buffer_end_access(shm);
}

static void surface_commit(struct wl_client *c, struct wl_resource *r)
{
	(void)c;
	struct surface *s = wl_resource_get_user_data(r);
	if (s->toplevel && !s->configured) {
		/* xdg-shell: the first commit, with no buffer, asks for a configure. */
		send_configure(s);
	}
	if (s->attached && s->buffer) {
		copy_buffer(s->buffer);
		wl_buffer_send_release(s->buffer);
		commit_count++;
	}
	s->attached = 0;
	wl_list_insert_list(ready_callbacks.prev, &s->frames);
	wl_list_init(&s->frames);
}

static void surface_scale(struct wl_client *c, struct wl_resource *r, int32_t v)
{
	(void)c, (void)r, (void)v;
}

static void surface_offset(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y)
{
	(void)c, (void)r, (void)x, (void)y;
}

static const struct wl_surface_interface surface_impl = {
	.destroy = destroy_request,
	.attach = surface_attach,
	.damage = surface_damage,
	.frame = surface_frame,
	.set_opaque_region = surface_region,
	.set_input_region = surface_region,
	.commit = surface_commit,
	.set_buffer_transform = surface_scale,
	.set_buffer_scale = surface_scale,
	.damage_buffer = surface_damage,
	.offset = surface_offset,
};

static void surface_destroyed(struct wl_resource *r)
{
	struct surface *s = wl_resource_get_user_data(r);
	struct wl_resource *cb, *tmp;
	wl_resource_for_each_safe(cb, tmp, &s->frames) wl_resource_destroy(cb);
	wl_list_remove(&s->buffer_gone.link);
	free(s);
}

/* ---- wl_region, wl_compositor ------------------------------------------ */

static void region_rect(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h)
{
	(void)c, (void)r, (void)x, (void)y, (void)w, (void)h;
}

static const struct wl_region_interface region_impl = {
	.destroy = destroy_request, .add = region_rect, .subtract = region_rect,
};

static void create_surface(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct surface *s = calloc(1, sizeof *s);
	s->resource = wl_resource_create(c, &wl_surface_interface, wl_resource_get_version(r), id);
	wl_list_init(&s->frames);
	wl_list_init(&s->buffer_gone.link);
	s->buffer_gone.notify = buffer_destroyed;
	wl_resource_set_implementation(s->resource, &surface_impl, s, surface_destroyed);
}

static void create_region(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct wl_resource *region = wl_resource_create(c, &wl_region_interface, 1, id);
	(void)r;
	wl_resource_set_implementation(region, &region_impl, NULL, NULL);
}

static const struct wl_compositor_interface compositor_impl = {
	.create_surface = create_surface, .create_region = create_region,
};

static void bind_compositor(struct wl_client *c, void *data, uint32_t version, uint32_t id)
{
	(void)data;
	struct wl_resource *r = wl_resource_create(c, &wl_compositor_interface, version, id);
	wl_resource_set_implementation(r, &compositor_impl, NULL, NULL);
}

/* ---- xdg_wm_base -------------------------------------------------------- */

static void ignore_s(struct wl_client *c, struct wl_resource *r, const char *s) { (void)c, (void)r, (void)s; }
static void ignore_r(struct wl_client *c, struct wl_resource *r, struct wl_resource *o) { (void)c, (void)r, (void)o; }
static void ignore_ii(struct wl_client *c, struct wl_resource *r, int32_t a, int32_t b) { (void)c, (void)r, (void)a, (void)b; }
static void ignore_u(struct wl_client *c, struct wl_resource *r, uint32_t a) { (void)c, (void)r, (void)a; }
static void ignore_v(struct wl_client *c, struct wl_resource *r) { (void)c, (void)r; }
static void ignore_iiii(struct wl_client *c, struct wl_resource *r, int32_t a, int32_t b, int32_t d, int32_t e)
{
	(void)c, (void)r, (void)a, (void)b, (void)d, (void)e;
}
static void ignore_menu(struct wl_client *c, struct wl_resource *r, struct wl_resource *seat, uint32_t serial, int32_t x, int32_t y)
{
	(void)c, (void)r, (void)seat, (void)serial, (void)x, (void)y;
}
static void ignore_move(struct wl_client *c, struct wl_resource *r, struct wl_resource *seat, uint32_t serial)
{
	(void)c, (void)r, (void)seat, (void)serial;
}
static void ignore_resize(struct wl_client *c, struct wl_resource *r, struct wl_resource *seat, uint32_t serial, uint32_t edges)
{
	(void)c, (void)r, (void)seat, (void)serial, (void)edges;
}
static void ignore_fullscreen(struct wl_client *c, struct wl_resource *r, struct wl_resource *output)
{
	(void)c, (void)r, (void)output;
}

static const struct xdg_toplevel_interface toplevel_impl = {
	.destroy = destroy_request,
	.set_parent = ignore_r,
	.set_title = ignore_s,
	.set_app_id = ignore_s,
	.show_window_menu = ignore_menu,
	.move = ignore_move,
	.resize = ignore_resize,
	.set_max_size = ignore_ii,
	.set_min_size = ignore_ii,
	.set_maximized = ignore_v,
	.unset_maximized = ignore_v,
	.set_fullscreen = ignore_fullscreen,
	.unset_fullscreen = ignore_v,
	.set_minimized = ignore_v,
};

static void toplevel_destroyed(struct wl_resource *r)
{
	struct surface *s = wl_resource_get_user_data(r);
	if (s)
		s->toplevel = NULL;
}

static void get_toplevel(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct surface *s = wl_resource_get_user_data(r);
	s->toplevel = wl_resource_create(c, &xdg_toplevel_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(s->toplevel, &toplevel_impl, s, toplevel_destroyed);
}

static void get_popup(struct wl_client *c, struct wl_resource *r, uint32_t id, struct wl_resource *parent, struct wl_resource *positioner)
{
	(void)parent, (void)positioner;
	/* No popups: a full-screen game does not need them. Dismiss at once. */
	struct wl_resource *popup = wl_resource_create(c, &xdg_popup_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(popup, NULL, NULL, NULL);
	xdg_popup_send_popup_done(popup);
}

static void xdg_surface_destroyed(struct wl_resource *r)
{
	struct surface *s = wl_resource_get_user_data(r);
	if (s)
		s->xdg_surface = NULL;
}

static const struct xdg_surface_interface xdg_surface_impl = {
	.destroy = destroy_request,
	.get_toplevel = get_toplevel,
	.get_popup = get_popup,
	.set_window_geometry = ignore_iiii,
	.ack_configure = ignore_u,
};

static void get_xdg_surface(struct wl_client *c, struct wl_resource *r, uint32_t id, struct wl_resource *surface)
{
	struct surface *s = wl_resource_get_user_data(surface);
	s->xdg_surface = wl_resource_create(c, &xdg_surface_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(s->xdg_surface, &xdg_surface_impl, s, xdg_surface_destroyed);
}

static const struct xdg_positioner_interface positioner_impl = {
	.destroy = destroy_request,
	.set_size = ignore_ii,
	.set_anchor_rect = ignore_iiii,
	.set_anchor = ignore_u,
	.set_gravity = ignore_u,
	.set_constraint_adjustment = ignore_u,
	.set_offset = ignore_ii,
	.set_reactive = ignore_v,
	.set_parent_size = ignore_ii,
	.set_parent_configure = ignore_u,
};

static void create_positioner(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct wl_resource *p = wl_resource_create(c, &xdg_positioner_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(p, &positioner_impl, NULL, NULL);
}

static const struct xdg_wm_base_interface wm_base_impl = {
	.destroy = destroy_request,
	.create_positioner = create_positioner,
	.get_xdg_surface = get_xdg_surface,
	.pong = ignore_u,
};

static void bind_wm_base(struct wl_client *c, void *data, uint32_t version, uint32_t id)
{
	(void)data;
	struct wl_resource *r = wl_resource_create(c, &xdg_wm_base_interface, version, id);
	wl_resource_set_implementation(r, &wm_base_impl, NULL, NULL);
}

/* ---- wl_output ---------------------------------------------------------- */

static const struct wl_output_interface output_impl = {.release = destroy_request};

static void bind_output(struct wl_client *c, void *data, uint32_t version, uint32_t id)
{
	(void)data;
	struct wl_resource *r = wl_resource_create(c, &wl_output_interface, version, id);
	wl_resource_set_implementation(r, &output_impl, NULL, NULL);
	wl_output_send_geometry(r, 0, 0, 520, 290, WL_OUTPUT_SUBPIXEL_UNKNOWN, "NodeOS", "headless", WL_OUTPUT_TRANSFORM_NORMAL);
	wl_output_send_mode(r, WL_OUTPUT_MODE_CURRENT | WL_OUTPUT_MODE_PREFERRED, width, height, 60000);
	if (version >= 2)
		wl_output_send_scale(r, 1);
	if (version >= 4) {
		wl_output_send_name(r, "HEADLESS-1");
		wl_output_send_description(r, "wl-headless");
	}
	if (version >= 2)
		wl_output_send_done(r);
}

/* ---- wl_seat ------------------------------------------------------------ */

static char *keymap_text;

static void pointer_set_cursor(struct wl_client *c, struct wl_resource *r, uint32_t serial, struct wl_resource *surface, int32_t x, int32_t y)
{
	(void)c, (void)r, (void)serial, (void)surface, (void)x, (void)y;
}

static const struct wl_pointer_interface pointer_impl = {.set_cursor = pointer_set_cursor, .release = destroy_request};
static const struct wl_keyboard_interface keyboard_impl = {.release = destroy_request};
static const struct wl_touch_interface touch_impl = {.release = destroy_request};

static void get_pointer(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct wl_resource *p = wl_resource_create(c, &wl_pointer_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(p, &pointer_impl, NULL, NULL);
}

static void get_keyboard(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct wl_resource *k = wl_resource_create(c, &wl_keyboard_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(k, &keyboard_impl, NULL, NULL);
	size_t size = strlen(keymap_text) + 1;
	int fd = memfd_create("keymap", MFD_CLOEXEC);
	if (fd >= 0 && write(fd, keymap_text, size) == (ssize_t)size) {
		wl_keyboard_send_keymap(k, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd, size);
	}
	if (fd >= 0)
		close(fd);
	if (wl_resource_get_version(k) >= 4)
		wl_keyboard_send_repeat_info(k, 25, 600);
}

static void get_touch(struct wl_client *c, struct wl_resource *r, uint32_t id)
{
	struct wl_resource *t = wl_resource_create(c, &wl_touch_interface, wl_resource_get_version(r), id);
	wl_resource_set_implementation(t, &touch_impl, NULL, NULL);
}

static const struct wl_seat_interface seat_impl = {
	.get_pointer = get_pointer, .get_keyboard = get_keyboard, .get_touch = get_touch, .release = destroy_request,
};

static void bind_seat(struct wl_client *c, void *data, uint32_t version, uint32_t id)
{
	(void)data;
	struct wl_resource *r = wl_resource_create(c, &wl_seat_interface, version, id);
	wl_resource_set_implementation(r, &seat_impl, NULL, NULL);
	wl_seat_send_capabilities(r, WL_SEAT_CAPABILITY_POINTER | WL_SEAT_CAPABILITY_KEYBOARD);
	if (version >= 2)
		wl_seat_send_name(r, "seat0");
}

/* ---- timers ------------------------------------------------------------- */

static struct wl_event_source *frame_timer, *shot_timer;

static int frame_tick(void *data)
{
	(void)data;
	struct wl_resource *cb, *tmp;
	uint32_t t = now_ms();
	wl_resource_for_each_safe(cb, tmp, &ready_callbacks) {
		wl_callback_send_done(cb, t);
		wl_resource_destroy(cb);
	}
	wl_event_source_timer_update(frame_timer, 16);
	return 0;
}

static int shot_tick(void *data)
{
	(void)data;
	write_shot();
	wl_event_source_timer_update(shot_timer, shot_interval_ms);
	return 0;
}

static int on_usr1(int sig, void *data)
{
	(void)sig, (void)data;
	write_shot();
	return 0;
}

static int on_term(int sig, void *data)
{
	(void)sig, (void)data;
	wl_display_terminate(display);
	return 0;
}

int main(int argc, char **argv)
{
	const char *socket = "wayland-headless";
	int opt;
	while ((opt = getopt(argc, argv, "s:o:i:W:H:")) != -1) {
		switch (opt) {
		case 's': socket = optarg; break;
		case 'o': shot_dir = optarg; break;
		case 'i': shot_interval_ms = atoi(optarg); break;
		case 'W': width = atoi(optarg); break;
		case 'H': height = atoi(optarg); break;
		default:
			fprintf(stderr, "usage: %s [-s socket] [-o shot-dir] [-i ms] [-W w] [-H h]\n", argv[0]);
			return 2;
		}
	}
	screen = calloc((size_t)width * height, 4);

	struct xkb_context *xkb = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
	struct xkb_keymap *keymap = xkb ? xkb_keymap_new_from_names(xkb, NULL, XKB_KEYMAP_COMPILE_NO_FLAGS) : NULL;
	if (!keymap) {
		fprintf(stderr, "wl-headless: no xkb keymap\n");
		return 1;
	}
	keymap_text = xkb_keymap_get_as_string(keymap, XKB_KEYMAP_FORMAT_TEXT_V1);

	display = wl_display_create();
	if (wl_display_add_socket(display, socket) != 0) {
		fprintf(stderr, "wl-headless: cannot create socket %s: %s\n", socket, strerror(errno));
		return 1;
	}
	wl_display_init_shm(display);
	wl_global_create(display, &wl_compositor_interface, 5, NULL, bind_compositor);
	wl_global_create(display, &xdg_wm_base_interface, 5, NULL, bind_wm_base);
	wl_global_create(display, &wl_output_interface, 4, NULL, bind_output);
	wl_global_create(display, &wl_seat_interface, 7, NULL, bind_seat);
	wl_list_init(&ready_callbacks);

	struct wl_event_loop *loop = wl_display_get_event_loop(display);
	frame_timer = wl_event_loop_add_timer(loop, frame_tick, NULL);
	wl_event_source_timer_update(frame_timer, 16);
	if (shot_dir && shot_interval_ms > 0) {
		shot_timer = wl_event_loop_add_timer(loop, shot_tick, NULL);
		wl_event_source_timer_update(shot_timer, shot_interval_ms);
	}
	wl_event_loop_add_signal(loop, SIGUSR1, on_usr1, NULL);
	wl_event_loop_add_signal(loop, SIGTERM, on_term, NULL);
	wl_event_loop_add_signal(loop, SIGINT, on_term, NULL);

	fprintf(stderr, "wl-headless: %dx%d on %s\n", width, height, socket);
	wl_display_run(display);
	write_shot();
	wl_display_destroy(display);
	return 0;
}
