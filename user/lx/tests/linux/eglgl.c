/* OpenGL through EGL on Wayland, the way SDL sets it up for the game:
 * a full-screen xdg_toplevel, a wl_egl_window, a desktop OpenGL context
 * from glvnd and Mesa (llvmpipe, in software), frames swapped with
 * eglSwapBuffers. Built on the host; on NodeOS it runs against the Linux
 * root's Mesa and liblx's compositor (docs/HOI4.md, M5).
 *
 *   eglgl [frames]     (default 120)
 *
 * Prints the renderer, the frame rate, and the colour of the middle pixel
 * of the last frame, which is the triangle's (pure red). */
#define _GNU_SOURCE
#include <EGL/egl.h>
#include <GL/gl.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <wayland-client.h>
#include <wayland-egl.h>

#include "xdg-shell-client-protocol.h"

static struct wl_compositor *compositor;
static struct xdg_wm_base *wm_base;
static int width, height, configured;

static void global(void *data, struct wl_registry *registry, uint32_t name, const char *interface, uint32_t version)
{
	(void)data, (void)version;
	if (!strcmp(interface, "wl_compositor"))
		compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 4);
	else if (!strcmp(interface, "xdg_wm_base"))
		wm_base = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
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

static double now(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec + ts.tv_nsec / 1e9;
}

int main(int argc, char **argv)
{
	int wanted = argc > 1 ? atoi(argv[1]) : 120;
	setvbuf(stdout, NULL, _IOLBF, 0);
	struct wl_display *display = wl_display_connect(NULL);
	if (!display) {
		printf("eglgl: no Wayland display\n");
		return 1;
	}
	struct wl_registry *registry = wl_display_get_registry(display);
	wl_registry_add_listener(registry, &registry_listener, NULL);
	wl_display_roundtrip(display);
	if (!compositor || !wm_base) {
		printf("eglgl: missing globals\n");
		return 1;
	}
	xdg_wm_base_add_listener(wm_base, &wm_base_listener, NULL);
	struct wl_surface *surface = wl_compositor_create_surface(compositor);
	struct xdg_surface *xdg_surface = xdg_wm_base_get_xdg_surface(wm_base, surface);
	xdg_surface_add_listener(xdg_surface, &xdg_surface_listener, NULL);
	struct xdg_toplevel *toplevel = xdg_surface_get_toplevel(xdg_surface);
	xdg_toplevel_add_listener(toplevel, &toplevel_listener, NULL);
	xdg_toplevel_set_title(toplevel, "eglgl");
	wl_surface_commit(surface);
	while (!configured && wl_display_dispatch(display) != -1)
		;
	if (!width)
		width = 640, height = 480;

	EGLDisplay egl = eglGetDisplay((EGLNativeDisplayType)display);
	EGLint major, minor;
	if (!eglInitialize(egl, &major, &minor)) {
		printf("eglgl: eglInitialize failed: %#x\n", eglGetError());
		return 1;
	}
	printf("eglgl: EGL %d.%d, %s\n", major, minor, eglQueryString(egl, EGL_VENDOR));
	eglBindAPI(EGL_OPENGL_API);
	const EGLint config_attribs[] = {EGL_SURFACE_TYPE, EGL_WINDOW_BIT, EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8,
					 EGL_RENDERABLE_TYPE, EGL_OPENGL_BIT, EGL_NONE};
	EGLConfig config;
	EGLint count = 0;
	if (!eglChooseConfig(egl, config_attribs, &config, 1, &count) || count < 1) {
		printf("eglgl: no EGL config: %#x\n", eglGetError());
		return 1;
	}
	EGLContext context = eglCreateContext(egl, config, EGL_NO_CONTEXT, NULL);
	if (context == EGL_NO_CONTEXT) {
		printf("eglgl: eglCreateContext failed: %#x\n", eglGetError());
		return 1;
	}
	struct wl_egl_window *window = wl_egl_window_create(surface, width, height);
	EGLSurface egl_surface = eglCreateWindowSurface(egl, config, (EGLNativeWindowType)window, NULL);
	if (egl_surface == EGL_NO_SURFACE || !eglMakeCurrent(egl, egl_surface, egl_surface, context)) {
		printf("eglgl: no window surface: %#x\n", eglGetError());
		return 1;
	}
	printf("eglgl: GL_RENDERER %s\n", (const char *)glGetString(GL_RENDERER));
	printf("eglgl: GL_VERSION %s\n", (const char *)glGetString(GL_VERSION));

	double start = now();
	unsigned char middle[4] = {0};
	for (int frame = 0; frame < wanted; frame++) {
		glViewport(0, 0, width, height);
		glClearColor(0.1f, 0.2f, 0.4f + 0.3f * (float)sin(frame * 0.05), 1.0f);
		glClear(GL_COLOR_BUFFER_BIT);
		glMatrixMode(GL_MODELVIEW);
		glLoadIdentity();
		glRotatef(frame * 2.0f, 0, 0, 1);
		glBegin(GL_TRIANGLES);
		glColor3f(1, 0, 0);
		glVertex2f(-0.5f, -0.4f);
		glVertex2f(0.5f, -0.4f);
		glVertex2f(0.0f, 0.6f);
		glEnd();
		if (frame == wanted - 1)
			glReadPixels(width / 2, height / 2, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, middle);
		if (!eglSwapBuffers(egl, egl_surface)) {
			printf("eglgl: eglSwapBuffers failed: %#x\n", eglGetError());
			return 1;
		}
	}
	double seconds = now() - start;
	printf("eglgl: %d frames at %dx%d in %.1f s, %.1f fps\n", wanted, width, height, seconds, wanted / seconds);
	printf("eglgl: middle pixel %d,%d,%d\n", middle[0], middle[1], middle[2]);
	eglMakeCurrent(egl, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
	eglTerminate(egl);
	wl_display_disconnect(display);
	return 0;
}
