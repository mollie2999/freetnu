/* OpenGL ES through Mesa on the GPU's driver, with the results looked at: a
 * lit cube in a texture, a shader that calculates, and with `-s N` the cube
 * turning on the screen for N seconds, under a red pointer that OpenGL drew,
 * too (tests/qemu/vncsee.py tells what the host has of it). Mesa is loaded when it runs, so nothing
 * of it is needed to build this (tests/progs/build.sh); it runs where Mesa is
 * (the disk of tests/qemu/gldisk.py).
 *
 *   glcube [-s SECONDS] [NAME]     NAME: what the renderer has to be called
 *
 * Exit status 0 and "glcube: all N checks passed" when everything holds. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <drm/drm.h>
#include <drm/drm_mode.h>

static int checks, failed;
static int check(int ok, const char *what) { checks++; if (!ok) { failed++; printf("FAILED: %s\n", what); } return ok; }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

typedef void *P; typedef unsigned E; typedef int I;
static void *egl, *gl, *gbm;
#define F(lib, ret, name, ...) static ret (*name)(__VA_ARGS__);
#define EGLS \
 F(egl, P, eglGetPlatformDisplay, E, P, const intptr_t *) F(egl, E, eglInitialize, P, I *, I *) F(egl, E, eglBindAPI, E) \
 F(egl, E, eglChooseConfig, P, const I *, P *, I, I *) F(egl, P, eglCreateContext, P, P, P, const I *) F(egl, E, eglMakeCurrent, P, P, P, P) \
 F(egl, P, eglCreateWindowSurface, P, P, P, const I *) F(egl, E, eglSwapBuffers, P, P) F(egl, E, eglGetConfigAttrib, P, P, I, I *) F(egl, E, eglTerminate, P) \
 F(gl, const char *, glGetString, E) F(gl, E, glCreateShader, E) F(gl, void, glShaderSource, E, I, const char **, const I *) F(gl, void, glCompileShader, E) \
 F(gl, void, glGetShaderiv, E, E, I *) F(gl, void, glGetShaderInfoLog, E, I, I *, char *) F(gl, E, glCreateProgram, void) F(gl, void, glAttachShader, E, E) \
 F(gl, void, glLinkProgram, E) F(gl, void, glUseProgram, E) F(gl, void, glGenTextures, I, E *) F(gl, void, glBindTexture, E, E) \
 F(gl, void, glTexImage2D, E, I, I, I, I, I, E, E, const void *) F(gl, void, glTexParameteri, E, E, I) F(gl, void, glGenFramebuffers, I, E *) F(gl, void, glBindFramebuffer, E, E) \
 F(gl, void, glFramebufferTexture2D, E, E, E, E, I) F(gl, void, glGenRenderbuffers, I, E *) F(gl, void, glBindRenderbuffer, E, E) F(gl, void, glRenderbufferStorage, E, E, I, I) \
 F(gl, void, glFramebufferRenderbuffer, E, E, E, E) F(gl, E, glCheckFramebufferStatus, E) F(gl, void, glViewport, I, I, I, I) F(gl, void, glClearColor, float, float, float, float) \
 F(gl, void, glClear, E) F(gl, void, glEnable, E) F(gl, void, glDisable, E) F(gl, void, glVertexAttribPointer, E, I, E, E, I, const void *) F(gl, void, glEnableVertexAttribArray, E) \
 F(gl, void, glDrawArrays, E, I, I) F(gl, void, glReadPixels, I, I, I, I, E, E, void *) F(gl, E, glGetError, void) F(gl, I, glGetUniformLocation, E, const char *) \
 F(gl, void, glUniformMatrix4fv, I, I, E, const float *) F(gl, void, glUniform1i, I, I) F(gl, void, glBindAttribLocation, E, E, const char *) F(gl, void, glFinish, void) \
 F(gbm, P, gbm_create_device, I) F(gbm, P, gbm_surface_create, P, uint32_t, uint32_t, uint32_t, uint32_t) F(gbm, P, gbm_surface_lock_front_buffer, P) \
 F(gbm, void, gbm_surface_release_buffer, P, P) F(gbm, uint32_t, gbm_bo_get_stride, P) F(gbm, uint64_t, gbm_bo_get_handle, P)
EGLS
#undef F
static int load(void)
{
    egl = dlopen("libEGL.so.1", RTLD_NOW | RTLD_GLOBAL); gl = dlopen("libGLESv2.so.2", RTLD_NOW | RTLD_GLOBAL); gbm = dlopen("libgbm.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (!egl || !gl || !gbm) { printf("Mesa is not here: %s\n", dlerror()); return -1; }
#define F(lib, ret, name, ...) if (!(*(void **)&name = dlsym(lib, #name))) { printf("%s is missing\n", #name); return -1; }
    EGLS
    return 0;
}

static E shader(const char *vs, const char *fs)
{
    E p = glCreateProgram();
    for (int i = 0; i < 2; i++) {
        E s = glCreateShader(i ? 0x8B30 : 0x8B31); I ok = 0;
        glShaderSource(s, 1, i ? &fs : &vs, NULL); glCompileShader(s); glGetShaderiv(s, 0x8B81, &ok);
        if (!ok) { char log[2048] = ""; glGetShaderInfoLog(s, sizeof log, NULL, log); printf("shader: %s\n", log); }
        glAttachShader(p, s);
    }
    glBindAttribLocation(p, 0, "p"); glBindAttribLocation(p, 1, "n");
    glLinkProgram(p);
    return p;
}
static float cube[36][6];
static void make_cube(void)
{
    int k = 0;
    for (int a = 0; a < 3; a++) for (int s = -1; s < 2; s += 2) {
        static const int q[6][2] = { { -1, -1 }, { 1, -1 }, { 1, 1 }, { -1, -1 }, { 1, 1 }, { -1, 1 } };
        for (int i = 0; i < 6; i++, k++) { float *v = cube[k]; v[a] = s; v[(a + 1) % 3] = q[i][0]; v[(a + 2) % 3] = q[i][1]; v[3 + a] = s; }
    }
}
/* turned by `t`, seen from 5 away */
static void view(float *m, float t, float aspect)
{
    float c = cosf(t), s = sinf(t), f = 2.4f, n = 1, r = 20;
    float a[4][4] = { { c, s * .5f, s * .866f, 0 }, { 0, .866f, -.5f, 0 }, { -s, c * .5f, c * .866f, 0 }, { 0, 0, -5, 1 } }; /* columns */
    for (int k = 0; k < 4; k++) { m[k * 4] = a[k][0] * f / aspect; m[k * 4 + 1] = a[k][1] * f; m[k * 4 + 2] = a[k][2] * -(r + n) / (r - n) - a[k][3] * 2 * r * n / (r - n); m[k * 4 + 3] = -a[k][2]; }
}
static E prog; static I u_m;
static void draw(float t, int w, int h)
{
    float m[16];
    view(m, t, (float)w / h);
    glViewport(0, 0, w, h); glEnable(0x0B71);
    glClearColor(0, 0, .5f, 1); glClear(0x4100);
    glUseProgram(prog); glUniformMatrix4fv(u_m, 1, 0, m);
    glVertexAttribPointer(0, 3, 0x1406, 0, 24, cube); glVertexAttribPointer(1, 3, 0x1406, 0, 24, (float *)cube + 3);
    glEnableVertexAttribArray(0); glEnableVertexAttribArray(1);
    glDrawArrays(4, 0, 36);
}

static void pictures(void)
{
    enum { N = 256 };
    static uint8_t px[N][N][4];
    E tex, fb, depth;
    glGenTextures(1, &tex); glBindTexture(0xDE1, tex); glTexImage2D(0xDE1, 0, 0x1908, N, N, 0, 0x1908, 0x1401, NULL);
    glTexParameteri(0xDE1, 0x2801, 0x2600); glTexParameteri(0xDE1, 0x2800, 0x2600); glTexParameteri(0xDE1, 0x2802, 0x812F); glTexParameteri(0xDE1, 0x2803, 0x812F);
    glGenRenderbuffers(1, &depth); glBindRenderbuffer(0x8D41, depth); glRenderbufferStorage(0x8D41, 0x81A5, N, N);
    glGenFramebuffers(1, &fb); glBindFramebuffer(0x8D40, fb);
    glFramebufferTexture2D(0x8D40, 0x8CE0, 0xDE1, tex, 0); glFramebufferRenderbuffer(0x8D40, 0x8D00, 0x8D41, depth);
    check(glCheckFramebufferStatus(0x8D40) == 0x8CD5, "a framebuffer");
    int sum[2] = { 0 };
    for (int k = 0; k < 2; k++) {
        draw(.6f + k, N, N); glReadPixels(0, 0, N, N, 0x1908, 0x1401, px);
        for (int y = 0; y < N; y++) for (int x = 0; x < N; x++) sum[k] += px[y][x][0] > 20;
        check(px[2][2][0] == 0 && abs(px[2][2][2] - 128) <= 1 && px[N / 2][N / 2][0] > 20, "the cube in the middle, nothing in the corner");
    }
    printf("the cube has %d and %d of %d points\n", sum[0], sum[1], N * N);
    check(sum[0] > N * N / 12 && sum[0] < N * N * 2 / 3 && sum[0] != sum[1], "its size, and it turns");
    /* every point calculated, from a picture of ours */
    static uint8_t in[N][N][4];
    for (int y = 0; y < N; y++) for (int x = 0; x < N; x++) { in[y][x][0] = x * 7 + y; in[y][x][1] = x ^ y; in[y][x][2] = y * 3; in[y][x][3] = 255; }
    E src, p2 = shader("attribute vec2 p; varying vec2 u; void main() { u = p * .5 + .5; gl_Position = vec4(p, 0, 1); }",
        "precision highp float; varying vec2 u; uniform sampler2D s; void main() { vec4 c = texture2D(s, u); gl_FragColor = vec4(c.g, 1.0 - c.r, c.b * .5, 1); }");
    glGenTextures(1, &src); glBindTexture(0xDE1, src); glTexImage2D(0xDE1, 0, 0x1908, N, N, 0, 0x1908, 0x1401, in);
    glTexParameteri(0xDE1, 0x2801, 0x2600); glTexParameteri(0xDE1, 0x2800, 0x2600); glTexParameteri(0xDE1, 0x2802, 0x812F); glTexParameteri(0xDE1, 0x2803, 0x812F);
    glDisable(0x0B71); glUseProgram(p2); glUniform1i(glGetUniformLocation(p2, "s"), 0);
    static const float q[8] = { -1, -1, 1, -1, -1, 1, 1, 1 };
    glVertexAttribPointer(0, 2, 0x1406, 0, 0, q); glDrawArrays(5, 0, 4);
    glReadPixels(0, 0, N, N, 0x1908, 0x1401, px);
    int wrong = 0;
    for (int y = 0; y < N; y++) for (int x = 0; x < N; x++) wrong += abs(px[y][x][0] - in[y][x][1]) > 1 || abs(px[y][x][1] - (255 - in[y][x][0])) > 1 || abs(px[y][x][2] - in[y][x][2] / 2) > 1;
    check(wrong == 0, "65536 points calculated from a texture");
    check(glGetError() == 0, "no error of OpenGL");
    glBindFramebuffer(0x8D40, 0);
}

static int fd;
static uint32_t frame(P bo, int w, int h)
{
    struct drm_mode_fb_cmd f = { .width = w, .height = h, .pitch = gbm_bo_get_stride(bo), .bpp = 32, .depth = 24, .handle = (uint32_t)gbm_bo_get_handle(bo) };
    return ioctl(fd, DRM_IOCTL_MODE_ADDFB, &f) ? 0 : f.fb_id;
}
/* a pointer drawn with OpenGL, as compositors do it */
static void pointer(P d, P dev, P conf, const I *ca, uint32_t crtc)
{
    P surf = gbm_surface_create(dev, 64, 64, 0x34325241, 5), win = surf ? eglCreateWindowSurface(d, conf, surf, NULL) : NULL, ctx = eglCreateContext(d, conf, NULL, ca);
    if (!check(win && ctx && eglMakeCurrent(d, win, win, ctx), "a surface for the pointer")) return;
    glClearColor(1, 0, 0, 1); glClear(0x4000);
    eglSwapBuffers(d, win);
    P bo = gbm_surface_lock_front_buffer(surf);
    struct drm_mode_cursor2 c = { .flags = DRM_MODE_CURSOR_BO | DRM_MODE_CURSOR_MOVE, .crtc_id = crtc, .x = 100, .y = 100, .width = 64, .height = 64, .handle = bo ? (uint32_t)gbm_bo_get_handle(bo) : 0, .hot_x = 5, .hot_y = 6 };
    check(bo && ioctl(fd, DRM_IOCTL_MODE_CURSOR2, &c) == 0, "the pointer on the screen");
}
int main(int argc, char **argv)
{
    int seconds = 0; const char *want = NULL;
    for (int i = 1; i < argc; i++) if (!strcmp(argv[i], "-s") && i + 1 < argc) seconds = atoi(argv[++i]); else want = argv[i];
    if (load()) return 2;
    fd = open(seconds ? "/dev/dri/card0" : "/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) { perror("/dev/dri"); return 2; }
    P dev = gbm_create_device(fd);
    if (!check(dev != NULL, "a GBM device")) return 1;
    P d = eglGetPlatformDisplay(0x31D7, dev, NULL); I a, b;
    if (!check(eglInitialize(d, &a, &b), "EGL")) return 1;
    eglBindAPI(0x30A0);
    static const I attr[] = { 0x3033, 4, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3025, 16, 0x3040, 4, 0x3038 }, ca[] = { 0x3098, 2, 0x3038 };
    P cfg[256], conf = NULL, confp = NULL; I n = 0;
    eglChooseConfig(d, attr, cfg, 256, &n);
    for (int i = 0; i < n; i++) { I v = 0; eglGetConfigAttrib(d, cfg[i], 0x302E, &v); if (v == 0x34325258 && !conf) conf = cfg[i]; if (v == 0x34325241 && !confp) confp = cfg[i]; }
    if (!check(conf != NULL, "a configuration for the screen")) return 1;
    P ctx = eglCreateContext(d, conf, NULL, ca);
    if (!check(ctx != NULL, "a context")) return 1;

    struct drm_mode_modeinfo mode = { 0 }; uint32_t crtc = 0, conn = 0; P surf = NULL, win = NULL;
    if (seconds) {
        uint32_t cr[8], co[8], en[8]; static struct drm_mode_modeinfo modes[128];
        struct drm_mode_card_res r = { .crtc_id_ptr = (uintptr_t)cr, .connector_id_ptr = (uintptr_t)co, .encoder_id_ptr = (uintptr_t)en, .count_crtcs = 8, .count_connectors = 8, .count_encoders = 8 };
        ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r);
        struct drm_mode_get_connector q = { .connector_id = co[0] }, c = { .connector_id = co[0], .modes_ptr = (uintptr_t)modes, .count_modes = 128 };
        ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &q);
        if (!check(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c) == 0 && c.count_modes, "a screen")) return 1;
        mode = modes[0]; crtc = cr[0]; conn = co[0];
        surf = gbm_surface_create(dev, mode.hdisplay, mode.vdisplay, 0x34325258, 5 /* scanout, rendering */);
        win = surf ? eglCreateWindowSurface(d, conf, surf, NULL) : NULL;
        if (!check(win != NULL, "a surface for the screen")) return 1;
    }
    if (!check(eglMakeCurrent(d, win, win, ctx), "the context is current")) return 1;
    const char *name = glGetString(0x1F01);
    printf("%s, %s\n", name, glGetString(0x1F02));
    if (want) check(strstr(name, want) != NULL, "the renderer that was expected");
    make_cube();
    prog = shader("uniform mat4 m; attribute vec3 p, n; varying vec3 c; void main() { gl_Position = m * vec4(p, 1); c = abs(n) * .6 + .3 + n * .1; }",
        "precision mediump float; varying vec3 c; void main() { gl_FragColor = vec4(c, 1); }");
    u_m = glGetUniformLocation(prog, "m");
    pictures();

    if (seconds) {
        P old = NULL; int frames = 0, bad = 0; double t0 = now();
        while (now() - t0 < seconds && !bad) {
            draw(now() - t0, mode.hdisplay, mode.vdisplay);
            eglSwapBuffers(d, win);
            P bo = gbm_surface_lock_front_buffer(surf);
            uint32_t f = bo ? frame(bo, mode.hdisplay, mode.vdisplay) : 0;
            if (!f) { bad++; break; }
            if (!old) {
                struct drm_mode_crtc c = { .crtc_id = crtc, .fb_id = f, .set_connectors_ptr = (uintptr_t)&conn, .count_connectors = 1, .mode = mode, .mode_valid = 1 };
                bad |= ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &c) != 0;
            } else {
                struct drm_mode_crtc_page_flip p = { .crtc_id = crtc, .fb_id = f, .flags = DRM_MODE_PAGE_FLIP_EVENT };
                struct pollfd q = { fd, POLLIN, 0 }; char ev[256];
                bad |= ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &p) != 0 || poll(&q, 1, 5000) != 1 || read(fd, ev, sizeof ev) <= 0;
                gbm_surface_release_buffer(surf, old);
            }
            old = bo;
            if (!frames++) { pointer(d, dev, confp, ca, crtc); eglMakeCurrent(d, win, win, ctx); printf("on the screen\n"); fflush(stdout); }
        }
        printf("%d pictures of %dx%d in %.1f s\n", frames, mode.hdisplay, mode.vdisplay, now() - t0);
        check(!bad && frames > 2, "the cube on the screen");
        check(glGetError() == 0, "no error of OpenGL at the end");
    }
    eglTerminate(d);
    if (failed) printf("glcube: %d of %d checks FAILED\n", failed, checks);
    else printf("glcube: all %d checks passed\n", checks);
    return failed != 0;
}
