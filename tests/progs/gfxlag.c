// How long graphics keep the others waiting (tests/qemu/gfxlag.txt): a thread
// sleeps 1 ms again and again while this program shows pictures, then while it
// makes, fills and gives back large buffers. Prints how late the sleeper was;
// it judges nothing, compare two kernels on the same machine. As root, with no
// compositor.
#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#define PTR(p) ((uint64_t)(uintptr_t)(p))
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

static volatile int run;
static float late[200000];
static int n;
static void *sleeper(void *a)
{
    while (run) {
        double t = now();
        nanosleep(&(struct timespec){ 0, 1000000 }, NULL);
        if (n < 200000) late[n++] = (now() - t - 0.001) * 1e3;
    }
    return a;
}
static int cmp(const void *a, const void *b) { float x = *(float *)a, y = *(float *)b; return (x > y) - (x < y); }
static pthread_t th;
static void start(void) { n = 0; run = 1; pthread_create(&th, NULL, sleeper, NULL); }
static void stop(const char *what, int count, double t)
{
    run = 0; pthread_join(th, NULL);
    qsort(late, n, sizeof *late, cmp);
    printf("gfxlag: %-9s %4d in %.1f s; 1 ms sleeps end late by: half %.2f, 99%% %.2f, worst %.2f ms\n", what, count, t, late[n / 2], late[n * 99 / 100], late[n - 1]);
}

struct pic { struct drm_mode_create_dumb d; uint32_t *px; uint32_t fb; };
static int make(int fd, uint32_t w, uint32_t h, struct pic *p)
{
    p->d = (struct drm_mode_create_dumb){ .width = w, .height = h, .bpp = 32 };
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &p->d)) return -1;
    struct drm_mode_map_dumb m = { .handle = p->d.handle };
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &m)) return -1;
    p->px = mmap(0, p->d.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m.offset);
    if (p->px == MAP_FAILED) return -1;
    for (uint64_t i = 0; i < p->d.size / 4; i += 1024) p->px[i] = i;
    return 0;
}

int main(void)
{
    int fd = open("/dev/dri/card0", O_RDWR);
    uint32_t crtc[8], conn[8];
    struct drm_mode_modeinfo mode[64];
    struct drm_mode_card_res r = { .crtc_id_ptr = PTR(crtc), .connector_id_ptr = PTR(conn), .count_crtcs = 8, .count_connectors = 8 };
    struct drm_mode_get_connector c = { .modes_ptr = PTR(mode), .count_modes = 64 };
    if (fd < 0 || ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r)) { perror("card0"); return 1; }
    c.connector_id = conn[0];
    if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c)) { perror("connector"); return 1; }
    int best = 0;
    for (uint32_t i = 0; i < c.count_modes && i < 64; i++) if (mode[i].hdisplay * mode[i].vdisplay > mode[best].hdisplay * mode[best].vdisplay) best = i;
    uint32_t w = mode[best].hdisplay, h = mode[best].vdisplay;
    struct pic p[2];
    for (int i = 0; i < 2; i++) {
        if (make(fd, w, h, &p[i])) { perror("buffer"); return 1; }
        struct drm_mode_fb_cmd f = { .width = w, .height = h, .pitch = p[i].d.pitch, .bpp = 32, .depth = 24, .handle = p[i].d.handle };
        if (ioctl(fd, DRM_IOCTL_MODE_ADDFB, &f)) { perror("framebuffer"); return 1; }
        p[i].fb = f.fb_id;
    }
    struct drm_mode_crtc s = { .set_connectors_ptr = PTR(conn), .count_connectors = 1, .crtc_id = crtc[0], .fb_id = p[0].fb, .mode_valid = 1, .mode = mode[best] };
    if (ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &s)) { perror("mode"); return 1; }
    printf("gfxlag: %ux%u\n", w, h);
    double t = now();
    int k = 0;
    start(); sleep(3); stop("nothing", 0, now() - t);
    t = now(); start();
    for (; now() - t < 5; k++) {
        struct drm_mode_crtc_page_flip f = { .crtc_id = crtc[0], .fb_id = p[k & 1].fb, .flags = DRM_MODE_PAGE_FLIP_EVENT };
        char e[256];
        if (ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &f)) { perror("flip"); break; }
        if (read(fd, e, sizeof e) <= 0) break;
    }
    stop("pictures", k, now() - t);
    t = now(); start();
    for (k = 0; now() - t < 5; k++) {
        struct pic b;
        if (make(fd, 4096, 4096, &b)) { perror("64 MiB"); break; }
        munmap(b.px, b.d.size);
        ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &(struct drm_mode_destroy_dumb){ b.d.handle });
    }
    stop("buffers", k, now() - t);
    return 0;
}
