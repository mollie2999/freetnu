// A picture through /dev/dri/card0 (dumb buffers, page flips with events) and
// one through a mapped /dev/fb0. kms [SECONDS]: bars that move, then a frame
// in the corners through fb0; look at both with a screendump.
#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x) do { if ((x) < 0) { perror(#x); return 1; } } while (0)
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

int main(int argc, char **argv) {
    double secs = argc > 1 ? atof(argv[1]) : 3;
    int fd = open("/dev/dri/card0", O_RDWR); CHECK(fd);
    uint32_t crtc[4], conn[4];
    struct drm_mode_card_res r = { .crtc_id_ptr = (uintptr_t)crtc, .connector_id_ptr = (uintptr_t)conn, .count_crtcs = 4, .count_connectors = 4 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r));
    struct drm_mode_modeinfo m[128];
    struct drm_mode_get_connector c = { .connector_id = conn[0], .modes_ptr = (uintptr_t)m, .count_modes = 128 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c));
    printf("mode %ux%u@%u\n", m[0].hdisplay, m[0].vdisplay, m[0].vrefresh);
    uint32_t w = m[0].hdisplay, h = m[0].vdisplay, fb[2], *px[2], pitch = 0;
    for (int i = 0; i < 2; i++) {
        struct drm_mode_create_dumb d = { .width = w, .height = h, .bpp = 32 };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &d));
        struct drm_mode_fb_cmd f = { .width = w, .height = h, .pitch = d.pitch, .bpp = 32, .depth = 24, .handle = d.handle };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_ADDFB, &f));
        struct drm_mode_map_dumb o = { .handle = d.handle };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &o));
        px[i] = mmap(0, d.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, o.offset);
        if (px[i] == MAP_FAILED) { perror("mmap"); return 1; }
        fb[i] = f.fb_id; pitch = d.pitch / 4;
    }
    static const uint32_t bar[8] = { 0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x202020 };
    struct drm_mode_crtc s = { .set_connectors_ptr = (uintptr_t)conn, .count_connectors = 1, .crtc_id = crtc[0], .fb_id = fb[0], .mode_valid = 1, .mode = m[0] };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &s));
    double t0 = now(); int n = 0;
    while (now() - t0 < secs) {
        uint32_t *p = px[n + 1 & 1];
        for (uint32_t y = 0; y < h; y++) for (uint32_t x = 0; x < w; x++) p[y * pitch + x] = bar[((x + n * 4) * 8 / w) & 7];
        struct drm_mode_crtc_page_flip f = { .crtc_id = crtc[0], .fb_id = fb[n + 1 & 1], .flags = DRM_MODE_PAGE_FLIP_EVENT };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &f));
        struct pollfd pf = { fd, POLLIN, 0 };
        if (poll(&pf, 1, 1000) != 1) { puts("no event for the page flip"); return 1; }
        char e[256]; CHECK(read(fd, e, sizeof e));
        n++;
    }
    printf("KMS-OK %d pictures, %.0f a second\n", n, n / (now() - t0)); fflush(stdout);
    close(fd);
    usleep(500000); /* (tests/qemu/virtgpu.sh counts what came to the host until here) */
    int f = open("/dev/fb0", O_RDWR); CHECK(f);
    struct fb_var_screeninfo v; struct fb_fix_screeninfo x;
    CHECK(ioctl(f, FBIOGET_VSCREENINFO, &v)); CHECK(ioctl(f, FBIOGET_FSCREENINFO, &x));
    uint32_t *q = mmap(0, x.line_length * v.yres, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0);
    if (q == MAP_FAILED) { perror("mmap fb0"); return 1; }
    for (uint32_t y = 0; y < v.yres; y++) for (uint32_t i = 0; i < v.xres; i++) {
        int edge = (i < 40 || i >= v.xres - 40) && (y < 40 || y >= v.yres - 40);
        q[y * x.line_length / 4 + i] = edge ? 0xff8000 : 0x104060;
    }
    printf("FB-OK %ux%u\n", v.xres, v.yres); fflush(stdout);
    sleep(secs);
    return 0;
}
