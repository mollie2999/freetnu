/* The virtio_gpu driver through /dev/dri, without Mesa: what it says about the
 * host, buffers, the screen and its pointer, and with a host that has virgl
 * also commands and memory of the host. Much of it asks for what must be
 * refused. Runs on every virtio-gpu of QEMU, and on the one that
 * tests/qemu/devices simulates.
 *
 *   virgltest           all checks
 *   virgltest limits    one program cannot take all memory
 *   virgltest long      commands that take longer than the driver waits for a
 *                       silent host disturb nobody (the test makes the host slow)
 *   virgltest dead      waits until the display is given up, with buffers: their
 *                       memory comes back, and there are no new ones
 *   virgltest hold N    a picture, a pointer and a context for N seconds;
 *                       says what became of them (a host that is reset);
 *                       `hold N 3d`: the pointer's picture is one the host's
 *                       3D has, as a desktop with OpenGL makes it
 *   virgltest wait      waits for the next change of the screen's size and
 *                       shows a picture of the new one
 *
 * Exit status 0 and "virgltest: all N checks passed" when everything holds. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <drm/drm_fourcc.h>
#include <drm/virtgpu_drm.h>

static int fd, checks, failed, has3d, blobs, visible, inits;
static uint64_t capsets;

static int check(int ok, const char *what) { checks++; if (!ok) { failed++; printf("FAILED: %s (errno %d: %s)\n", what, errno, strerror(errno)); } return ok; }
static int xi(int f, unsigned long r, void *a) { int e; do e = ioctl(f, r, a); while (e < 0 && (errno == EINTR || errno == EAGAIN)); return e; }
static int x(unsigned long r, void *a) { return xi(fd, r, a); }
/* refused, and with this error (0: any) */
static void no(unsigned long r, void *a, int want, const char *what) { errno = 0; int e = x(r, a); check(e < 0 && (want == 0 || errno == want), what); }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
static int param(uint64_t p) { int v = -1; struct drm_virtgpu_getparam g = { .param = p, .value = (uintptr_t)&v }; return x(DRM_IOCTL_VIRTGPU_GETPARAM, &g) ? -1 : v; }
static void drop(uint32_t h) { struct drm_gem_close c = { .handle = h }; x(DRM_IOCTL_GEM_CLOSE, &c); }
static void *map(uint32_t h, size_t n)
{
    struct drm_virtgpu_map m = { .handle = h };
    if (x(DRM_IOCTL_VIRTGPU_MAP, &m)) return NULL;
    void *p = mmap(NULL, n, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m.offset);
    return p == MAP_FAILED ? NULL : p;
}
static int wait_bo(uint32_t h) { struct drm_virtgpu_3d_wait w = { .handle = h }; return x(DRM_IOCTL_VIRTGPU_WAIT, &w); }

/* ---- the screen ---- */
struct pic { uint32_t handle, fb, pitch, w, h; uint64_t size; uint32_t *map; };
static struct pic picture(uint32_t w, uint32_t h)
{
    struct pic p = { .w = w, .h = h };
    struct drm_mode_create_dumb c = { .width = w, .height = h, .bpp = 32 };
    if (!check(x(DRM_IOCTL_MODE_CREATE_DUMB, &c) == 0, "a dumb buffer")) return p;
    p.handle = c.handle; p.pitch = c.pitch; p.size = c.size;
    struct drm_mode_map_dumb m = { .handle = c.handle };
    if (check(x(DRM_IOCTL_MODE_MAP_DUMB, &m) == 0, "its offset")) {
        p.map = mmap(NULL, c.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, m.offset);
        if (!check(p.map != MAP_FAILED, "its mapping")) p.map = NULL;
    }
    struct drm_mode_fb_cmd2 f = { .width = w, .height = h, .pixel_format = w == 64 ? DRM_FORMAT_ARGB8888 : DRM_FORMAT_XRGB8888, .handles = { c.handle }, .pitches = { c.pitch } };
    if (check(x(DRM_IOCTL_MODE_ADDFB2, &f) == 0, "its framebuffer")) p.fb = f.fb_id;
    return p;
}
static void fill(struct pic *p, uint32_t c) { if (p->map) for (uint64_t i = 0; i < p->size / 4; i++) p->map[i] = c; }

struct screen { uint32_t crtc, conn; struct drm_mode_modeinfo mode; };
static struct screen screen(void)
{
    struct screen s = { 0 };
    uint32_t crtcs[16], conns[16], encs[16];
    struct drm_mode_card_res r = { .crtc_id_ptr = (uintptr_t)crtcs, .connector_id_ptr = (uintptr_t)conns, .encoder_id_ptr = (uintptr_t)encs, .count_crtcs = 16, .count_connectors = 16, .count_encoders = 16 };
    if (x(DRM_IOCTL_MODE_GETRESOURCES, &r) || !r.count_connectors) return s;
    static struct drm_mode_modeinfo modes[128];
    struct drm_mode_get_connector c = { .connector_id = conns[0], .modes_ptr = (uintptr_t)modes, .count_modes = 128 };
    /* (without a first question it does not look again) */
    struct drm_mode_get_connector q = { .connector_id = conns[0] };
    x(DRM_IOCTL_MODE_GETCONNECTOR, &q);
    if (x(DRM_IOCTL_MODE_GETCONNECTOR, &c) || c.connection != 1 || !c.count_modes) return s;
    s.crtc = crtcs[0]; s.conn = conns[0]; s.mode = modes[0];
    return s;
}
static int show(struct screen *s, struct pic *p)
{
    struct drm_mode_crtc c = { .crtc_id = s->crtc, .fb_id = p->fb, .set_connectors_ptr = (uintptr_t)&s->conn, .count_connectors = 1, .mode = s->mode, .mode_valid = 1 };
    return x(DRM_IOCTL_MODE_SETCRTC, &c);
}
static int flip(struct screen *s, struct pic *p)
{
    struct drm_mode_crtc_page_flip f = { .crtc_id = s->crtc, .fb_id = p->fb, .flags = DRM_MODE_PAGE_FLIP_EVENT };
    if (x(DRM_IOCTL_MODE_PAGE_FLIP, &f)) return -1;
    struct pollfd q = { fd, POLLIN, 0 };
    char b[256];
    return poll(&q, 1, 2000) == 1 && read(fd, b, sizeof b) >= (int)sizeof(struct drm_event_vblank) ? 0 : -1;
}

static void kms(void)
{
    struct screen s = screen();
    if (!check(s.crtc != 0, "a screen")) return;
    uint32_t w = s.mode.hdisplay, h = s.mode.vdisplay;
    printf("screen: %ux%u, %u Hz\n", w, h, s.mode.vrefresh);
    struct pic a = picture(w, h), b = picture(w, h), cur = picture(64, 64);
    if (failed) return;
    fill(&a, 0x204060); fill(&b, 0x604020);
    for (int y = 0; y < 64; y++) for (int i = 0; i < 64; i++) cur.map[y * cur.pitch / 4 + i] = i <= y ? 0xffffffff : 0;
    check(show(&s, &a) == 0, "the picture on the screen");
    /* only a part of it changes */
    for (uint32_t y = 100; y < 200; y++) for (uint32_t i = 100; i < 200; i++) a.map[y * a.pitch / 4 + i] = 0xff0000;
    struct drm_clip_rect r = { 100, 100, 200, 200 };
    struct drm_mode_fb_dirty_cmd d = { .fb_id = a.fb, .num_clips = 1, .clips_ptr = (uintptr_t)&r };
    check(x(DRM_IOCTL_MODE_DIRTYFB, &d) == 0, "a part that changed");
    /* the pointer is the host's */
    struct drm_mode_cursor2 c = { .flags = DRM_MODE_CURSOR_BO | DRM_MODE_CURSOR_MOVE, .crtc_id = s.crtc, .x = 50, .y = 60, .width = 64, .height = 64, .handle = cur.handle, .hot_x = 3, .hot_y = 4 };
    check(x(DRM_IOCTL_MODE_CURSOR2, &c) == 0, "a pointer");
    int bad = 0;
    for (int i = 0; i < 200; i++) { struct drm_mode_cursor m = { .flags = DRM_MODE_CURSOR_MOVE, .crtc_id = s.crtc, .x = i * 3 - 20, .y = i * 2 }; bad |= x(DRM_IOCTL_MODE_CURSOR, &m); }
    check(!bad, "moving it");
    double t = now();
    for (int i = 0; i < 60; i++) bad |= flip(&s, i & 1 ? &a : &b);
    t = now() - t;
    printf("60 pictures in %.2f s\n", t);
    check(!bad, "60 pictures, one after the other");
    /* not faster than the screen, or a program would only burn the processor */
    check(t > 30.0 / s.mode.vrefresh, "at the pace of the screen");
    struct drm_mode_cursor2 off = { .flags = DRM_MODE_CURSOR_BO, .crtc_id = s.crtc };
    check(x(DRM_IOCTL_MODE_CURSOR2, &off) == 0, "the pointer away");

    struct drm_mode_create_dumb huge = { .width = 0x10000, .height = 0x10000, .bpp = 32 };
    no(DRM_IOCTL_MODE_CREATE_DUMB, &huge, 0, "16 GiB of picture are refused");
    struct drm_mode_create_dumb wrap = { .width = 0x40000001, .height = 4, .bpp = 32 };
    no(DRM_IOCTL_MODE_CREATE_DUMB, &wrap, 0, "a width that does not fit is refused");
    struct drm_mode_fb_cmd2 f = { .width = w, .height = h * 2, .pixel_format = DRM_FORMAT_XRGB8888, .handles = { a.handle }, .pitches = { a.pitch } };
    no(DRM_IOCTL_MODE_ADDFB2, &f, 0, "a framebuffer larger than its buffer is refused");
    struct drm_mode_crtc cr = { .crtc_id = s.crtc };
    x(DRM_IOCTL_MODE_SETCRTC, &cr);
    for (struct pic *p = &a; p; p = p == &a ? &b : p == &b ? &cur : NULL) { x(DRM_IOCTL_MODE_RMFB, &p->fb); munmap(p->map, p->size); drop(p->handle); }
}

/* ---- buffers ---- */
static struct drm_virtgpu_resource_create plain(uint32_t w, uint32_t h, uint32_t size)
{
    return (struct drm_virtgpu_resource_create){ .target = 2, .format = 1 /* B8G8R8A8 */, .bind = has3d ? 1 << 1 | 1 << 3 : 0, .width = w, .height = h, .depth = 1, .array_size = 1, .size = size };
}
/* memory of the host, seen through the window of the card */
static uint32_t host_blob(uint32_t size)
{
    static uint64_t id;
    /* VIRGL_CCMD_PIPE_RESOURCE_CREATE: a buffer (R8_UNORM, for vertices) that stays mapped and coherent */
    uint32_t cmd[12] = { 48 | 11 << 16, 0, 64, 1 << 4, size, 1, 1, 1, 0, 0, 6, ++id };
    struct drm_virtgpu_resource_create_blob b = { .blob_mem = VIRTGPU_BLOB_MEM_HOST3D, .blob_flags = VIRTGPU_BLOB_FLAG_USE_MAPPABLE, .size = size, .blob_id = id, .cmd = (uintptr_t)cmd, .cmd_size = sizeof cmd };
    return x(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &b) ? 0 : b.bo_handle;
}
static void window(void)
{
    uint32_t a = host_blob(1 << 20), b = host_blob(1 << 20);
    if (!check(a && b, "two blobs of the host")) return;
    uint32_t *p = map(a, 1 << 20), *q = map(b, 1 << 20);
    if (!check(p && q, "their mappings")) return;
    for (int i = 0; i < 1 << 18; i++) { p[i] = i; q[i] = ~i; }
    int same = 1; for (int i = 0; i < 1 << 18; i++) same &= p[i] == i && q[i] == ~i;
    check(same, "they hold");
    drop(a); p[5] = 77; check(p[5] == 77 && q[5] == ~5, "the mapping of a closed one");
    munmap(p, 1 << 20); munmap(q, 1 << 20); drop(b);
    /* (more than fits at once, one after the other: the places are used again) */
    int bad = 0;
    for (int i = 0; i < 600; i++) { a = host_blob(1 << 20); p = a ? map(a, 1 << 20) : NULL; if (!p) { bad++; continue; } p[i] = i; bad += p[i] != i; munmap(p, 1 << 20); drop(a); }
    check(!bad, "600 of them, one after the other");
}

static void buffers(void)
{
    struct drm_virtgpu_resource_create c = plain(256, 256, 256 * 1024);
    if (!check(x(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &c) == 0 && c.bo_handle, "a texture")) return;
    struct drm_virtgpu_resource_info i = { .bo_handle = c.bo_handle };
    check(x(DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &i) == 0 && i.size == 256 * 1024 && i.res_handle == c.res_handle, "what it is");
    uint32_t *p = map(c.bo_handle, 256 * 1024);
    if (!check(p != NULL, "its mapping")) return;
    int zero = 1; for (int k = 0; k < 65536; k++) zero &= p[k] == 0;
    check(zero, "it is empty at first");
    for (int k = 0; k < 65536; k++) p[k] = k * 2654435761u;
    struct drm_virtgpu_3d_transfer_to_host to = { .bo_handle = c.bo_handle, .box = { 0, 0, 0, 256, 256, 1 } };
    check(x(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &to) == 0, "to the host");
    check(wait_bo(c.bo_handle) == 0, "it has arrived");
    struct drm_virtgpu_3d_transfer_from_host from = { .bo_handle = c.bo_handle, .box = { 0, 0, 0, 256, 256, 1 } };
    if (has3d) {
        memset(p, 0, 256 * 1024);
        check(x(DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST, &from) == 0 && wait_bo(c.bo_handle) == 0, "and back");
        int same = 1; for (int k = 0; k < 65536; k++) same &= p[k] == k * 2654435761u;
        check(same, "it is the same");
    } else no(DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST, &from, ENOSYS, "without 3D nothing comes back");

    /* what the host would refuse, or worse, believe */
    to.stride = 1 << 30;
    if (has3d) no(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &to, EINVAL, "a stride of a buffer that has one");
    to = (struct drm_virtgpu_3d_transfer_to_host){ .bo_handle = c.bo_handle, .box = { 0xffffff00, 0xffffff00, 0, 0xffff, 0xffff, 1 }, .offset = 0xfffffff0 };
    x(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &to); /* (the host says no, later) */
    to = (struct drm_virtgpu_3d_transfer_to_host){ .bo_handle = 0x7777 };
    no(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &to, ENOENT, "a buffer that is not there");
    struct drm_virtgpu_3d_wait w = { .handle = 0x7777 };
    no(DRM_IOCTL_VIRTGPU_WAIT, &w, ENOENT, "waiting for one");
    struct drm_virtgpu_map m = { .handle = 0x7777 };
    no(DRM_IOCTL_VIRTGPU_MAP, &m, ENOENT, "mapping one");
    struct drm_virtgpu_resource_create big = plain(16, 16, 0xfffff000);
    no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &big, 0, "a buffer of 4 GiB is refused");
    big = plain(16, 16, 0xffffffff);
    no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &big, 0, "one whose size wraps is refused");
    if (!has3d) { struct drm_virtgpu_resource_create d3 = plain(16, 16, 4096); d3.depth = 7; no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &d3, EINVAL, "a deep one without 3D is refused"); }
    /* in and out many times: nothing stays behind */
    int bad = 0;
    for (int k = 0; k < 2000; k++) { struct drm_virtgpu_resource_create t = plain(64, 64, 16384); if (x(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &t)) bad++; else drop(t.bo_handle); }
    check(!bad, "2000 buffers made and given back");
    /* a mapping outlives its buffer */
    drop(c.bo_handle);
    p[0] = 5; check(p[0] == 5, "the mapping of a closed buffer");
    munmap(p, 256 * 1024);

    if (blobs) {
        struct drm_virtgpu_resource_create_blob b = { .blob_mem = VIRTGPU_BLOB_MEM_GUEST, .blob_flags = VIRTGPU_BLOB_FLAG_USE_MAPPABLE, .size = 1 << 20 };
        if (check(x(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &b) == 0, "a blob in our memory")) {
            uint32_t *q = map(b.bo_handle, 1 << 20);
            if (check(q != NULL, "its mapping")) { q[1000] = 7; check(q[1000] == 7, "it holds"); munmap(q, 1 << 20); }
            drop(b.bo_handle);
        }
        struct drm_virtgpu_resource_create_blob z = { .blob_mem = 9, .size = 4096 };
        no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &z, EINVAL, "a kind of blob that does not exist");
        z = (struct drm_virtgpu_resource_create_blob){ .blob_mem = VIRTGPU_BLOB_MEM_GUEST, .size = 0 };
        no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &z, EINVAL, "an empty blob");
        z.size = ~0ull;
        no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &z, EINVAL, "a blob of 16 EiB");
        z.size = 4096; z.blob_flags = 0xff;
        no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &z, EINVAL, "unknown flags of a blob");
        z.blob_flags = 0; z.cmd = 8; z.cmd_size = 64;
        no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &z, EINVAL, "commands with a blob of ours");
        if (!has3d) { z = (struct drm_virtgpu_resource_create_blob){ .blob_mem = VIRTGPU_BLOB_MEM_HOST3D, .size = 4096 }; no(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, &z, EINVAL, "a blob of the host without 3D"); }
    }
}

/* ---- commands ---- */
static int submit(int f, void *cmd, uint32_t size, uint32_t *bos, uint32_t n, uint32_t flags, int *fence)
{
    struct drm_virtgpu_execbuffer e = { .flags = flags, .size = size, .command = (uintptr_t)cmd, .bo_handles = (uintptr_t)bos, .num_bo_handles = n, .fence_fd = fence ? *fence : -1 };
    int r = xi(f, DRM_IOCTL_VIRTGPU_EXECBUFFER, &e);
    if (fence) *fence = e.fence_fd;
    return r;
}
static int ready(int f, int ms) { struct pollfd q = { f, POLLIN, 0 }; return poll(&q, 1, ms) == 1 && (q.revents & POLLIN); }

static uint8_t caps[65536];
static struct drm_virtgpu_get_caps best(void) { return (struct drm_virtgpu_get_caps){ .cap_set_id = capsets & 4 ? 2 : 1, .cap_set_ver = capsets & 4 ? 2 : 1, .addr = (uintptr_t)caps, .size = sizeof caps }; }
static void commands(void)
{
    struct drm_virtgpu_get_caps g = best();
    check(x(DRM_IOCTL_VIRTGPU_GET_CAPS, &g) == 0, "what the host's 3D can do");
    int any = 0; for (unsigned i = 0; i < sizeof caps; i++) any |= caps[i];
    check(any, "it can do something");
    g.cap_set_id = 63; no(DRM_IOCTL_VIRTGPU_GET_CAPS, &g, EINVAL, "a set of capabilities that is not there");
    g.cap_set_id = 0xffffffff; no(DRM_IOCTL_VIRTGPU_GET_CAPS, &g, EINVAL, "one with a wild number");
    g.cap_set_id = 1; g.cap_set_ver = 1; g.addr = 8; no(DRM_IOCTL_VIRTGPU_GET_CAPS, &g, EFAULT, "a bad address for them");

    /* VIRGL_CCMD_NOP: header, no data */
    uint32_t nop[64] = { 0 };
    struct drm_virtgpu_resource_create c = plain(64, 64, 16384);
    check(x(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &c) == 0, "a buffer for the commands");
    check(submit(fd, nop, sizeof nop, &c.bo_handle, 1, 0, NULL) == 0 && wait_bo(c.bo_handle) == 0, "commands, and they are done");
    int f = -1;
    if (check(submit(fd, nop, sizeof nop, NULL, 0, VIRTGPU_EXECBUF_FENCE_FD_OUT, &f) == 0 && f >= 0, "a fence for commands")) {
        check(ready(f, 5000), "it is signalled");
        int in = f; check(submit(fd, nop, sizeof nop, NULL, 0, VIRTGPU_EXECBUF_FENCE_FD_IN, &in) == 0, "commands after a fence");
        close(f);
    }
    struct drm_syncobj_create so = { 0 };
    x(DRM_IOCTL_SYNCOBJ_CREATE, &so);
    struct drm_virtgpu_execbuffer_syncobj s = { .handle = so.handle };
    struct drm_virtgpu_execbuffer e = { .size = sizeof nop, .command = (uintptr_t)nop, .fence_fd = -1, .out_syncobjs = (uintptr_t)&s, .num_out_syncobjs = 1, .syncobj_stride = sizeof s };
    if (check(x(DRM_IOCTL_VIRTGPU_EXECBUFFER, &e) == 0, "a syncobj for commands")) {
        struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t);
        struct drm_syncobj_wait w = { .handles = (uintptr_t)&so.handle, .count_handles = 1, .timeout_nsec = (t.tv_sec + 5) * 1000000000ll };
        check(x(DRM_IOCTL_SYNCOBJ_WAIT, &w) == 0, "it is signalled, too");
    }
    e.syncobj_stride = sizeof s; e.num_out_syncobjs = 0xffffffff; no(DRM_IOCTL_VIRTGPU_EXECBUFFER, &e, 0, "4 billion syncobjs");
    e.num_out_syncobjs = 0; e.num_in_syncobjs = 1 << 28; no(DRM_IOCTL_VIRTGPU_EXECBUFFER, &e, 0, "many to wait for");

    errno = 0; check(submit(fd, nop, 0xffffffff, NULL, 0, 0, NULL) < 0, "4 GiB of commands are refused");
    errno = 0; check(submit(fd, (void *)8, 4096, NULL, 0, 0, NULL) < 0 && errno == EFAULT, "commands at a bad address");
    errno = 0; check(submit(fd, nop, sizeof nop, (uint32_t[]){ 0x7777 }, 1, 0, NULL) < 0 && errno == ENOENT, "a buffer that is not there");
    errno = 0; check(submit(fd, nop, sizeof nop, (uint32_t *)8, 0x40000001, 0, NULL) < 0, "a billion buffers");
    errno = 0; check(submit(fd, nop, sizeof nop, NULL, 0, 0x80, NULL) < 0 && errno == EINVAL, "unknown flags");
    int badfd = 9999; errno = 0; check(submit(fd, nop, sizeof nop, NULL, 0, VIRTGPU_EXECBUF_FENCE_FD_IN, &badfd) < 0, "a fence that is none");
    e = (struct drm_virtgpu_execbuffer){ .flags = VIRTGPU_EXECBUF_RING_IDX, .size = sizeof nop, .command = (uintptr_t)nop, .ring_idx = 40, .fence_fd = -1 };
    no(DRM_IOCTL_VIRTGPU_EXECBUFFER, &e, EINVAL, "a ring that is not there");

    /* a large one: more than a page, in pieces */
    uint32_t *many = calloc(1, 512 << 10);
    check(submit(fd, many, 512 << 10, &c.bo_handle, 1, 0, NULL) == 0 && wait_bo(c.bo_handle) == 0, "512 KiB of commands");
    free(many);
    int bad = 0; double t = now();
    for (int i = 0; i < 3000; i++) bad |= submit(fd, nop, sizeof nop, &c.bo_handle, 1, 0, NULL);
    check(!bad && wait_bo(c.bo_handle) == 0, "3000 at a stretch");
    printf("3000 submissions in %.2f s\n", now() - t);

    /* nonsense in one context is that context's trouble */
    int other = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    uint32_t junk[256]; for (int i = 0; i < 256; i++) junk[i] = 0xffff0000u | (i * 73 & 0xffff);
    submit(other, junk, sizeof junk, NULL, 0, 0, NULL);
    f = -1; submit(other, junk, sizeof junk, NULL, 0, VIRTGPU_EXECBUF_FENCE_FD_OUT, &f);
    if (f >= 0) { check(ready(f, 5000), "nonsense ends, too"); close(f); }
    close(other);
    check(submit(fd, nop, sizeof nop, &c.bo_handle, 1, 0, NULL) == 0 && wait_bo(c.bo_handle) == 0, "this context goes on");
    /* a buffer of another context: its number is worth nothing here */
    other = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    struct drm_virtgpu_resource_info ri = { .bo_handle = c.bo_handle };
    errno = 0; check(xi(other, DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &ri) < 0 && errno == ENOENT, "a buffer belongs to who made it");

    if (inits) {
        struct drm_virtgpu_context_set_param p[4] = { { VIRTGPU_CONTEXT_PARAM_CAPSET_ID, 60 } };
        struct drm_virtgpu_context_init ci = { .num_params = 1, .ctx_set_params = (uintptr_t)p };
        errno = 0; check(xi(other, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &ci) < 0 && errno == EINVAL, "a context of a kind that is not there");
        p[0].value = 1ull << 40;
        errno = 0; check(xi(other, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &ci) < 0 && errno == EINVAL, "one with a wild number");
        p[0] = (struct drm_virtgpu_context_set_param){ VIRTGPU_CONTEXT_PARAM_NUM_RINGS, 65 };
        errno = 0; check(xi(other, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &ci) < 0 && errno == EINVAL, "65 rings");
        ci.num_params = 0x10000000;
        errno = 0; check(xi(other, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &ci) < 0 && errno == EINVAL, "many parameters");
        ci.num_params = 2;
        p[0] = (struct drm_virtgpu_context_set_param){ VIRTGPU_CONTEXT_PARAM_CAPSET_ID, capsets & 4 ? 2 : 1 };
        p[1] = (struct drm_virtgpu_context_set_param){ VIRTGPU_CONTEXT_PARAM_DEBUG_NAME, (uintptr_t)"virgltest" };
        check(xi(other, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &ci) == 0, "a context made by hand");
        errno = 0; check(xi(other, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &ci) < 0 && errno == EEXIST, "only once");
        check(submit(other, nop, sizeof nop, NULL, 0, 0, NULL) == 0, "it takes commands");
    }
    close(other);
    drop(c.bo_handle);
    /* contexts come and go */
    bad = 0;
    for (int i = 0; i < 200; i++) { other = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC); if (other < 0 || submit(other, nop, sizeof nop, NULL, 0, 0, NULL)) bad++; close(other); }
    check(!bad, "200 contexts");
}

/* ---- memory ---- */
static void limits(void)
{
    enum { CARDS = 4 };
    long pages = sysconf(_SC_PHYS_PAGES), mib = pages / 256, got = 0;
    uint32_t h[8192]; int n = 0, full = 0, card[CARDS] = { fd };
    /* (what it may have is no more for one that opens the card often) */
    for (int i = 1; i < CARDS; i++) check((card[i] = open("/dev/dri/card0", O_RDWR | O_CLOEXEC)) >= 0, "the card once more");
    while (n < 8192 && full < CARDS) { struct drm_mode_create_dumb c = { .width = 1024, .height = 1024, .bpp = 32 }; if (xi(card[full], DRM_IOCTL_MODE_CREATE_DUMB, &c)) { full++; continue; } h[n++] = full << 24 | c.handle; got += 4; }
    printf("%ld MiB of %ld as pictures through %d descriptors, then: %s\n", got, mib, CARDS, strerror(errno));
    check(errno == ENOMEM || errno == ENOSPC, "then it is refused");
    check(got >= mib / 4 && got <= mib * 5 / 8, "at most about half of the memory");
    /* the machine still has some for others */
    pid_t p = fork();
    if (!p) { char *m = malloc(64 << 20); if (m) memset(m, 1, 64 << 20); _exit(m ? 0 : 1); }
    int st = -1; waitpid(p, &st, 0);
    check(st == 0, "another program gets 64 MiB");
    p = fork();
    if (!p) { fd = open("/dev/dri/card0", O_RDWR); int k = 0; struct drm_mode_create_dumb c = { .width = 1024, .height = 1024, .bpp = 32 }; while (k < 8 && !x(DRM_IOCTL_MODE_CREATE_DUMB, &c)) k++; _exit(k == 8 ? 0 : 1); }
    st = -1; waitpid(p, &st, 0);
    check(st == 0, "and 32 MiB of pictures");
    for (int i = 0; i < n; i++) { struct drm_gem_close c = { .handle = h[i] & 0xffffff }; xi(card[h[i] >> 24], DRM_IOCTL_GEM_CLOSE, &c); }
    for (int i = 1; i < CARDS; i++) close(card[i]);
    struct drm_mode_create_dumb c = { .width = 1024, .height = 1024, .bpp = 32 };
    int again = 0; while (again < 10 && x(DRM_IOCTL_MODE_CREATE_DUMB, &c)) { usleep(100000); again++; }
    check(again < 10, "given back, there is room again");
    /* a program that ends without giving back */
    p = fork();
    if (!p) { fd = open("/dev/dri/card0", O_RDWR); int k = 0; while (!x(DRM_IOCTL_MODE_CREATE_DUMB, &c)) k++; _exit(k > 10 ? 0 : 1); }
    waitpid(p, &st, 0); check(st == 0, "another one takes much and ends");
    sleep(1);
    for (n = 0; n < 32; n++) if (x(DRM_IOCTL_MODE_CREATE_DUMB, &c)) break;
    check(n == 32, "what it had is free");
}

/* a command and its fence, the seconds it took to be sent in `t` */
static int fenced(int f, double *t)
{
    uint32_t nop[16] = { 0 };
    int out = -1; double from = now();
    int r = submit(f, nop, sizeof nop, NULL, 0, VIRTGPU_EXECBUF_FENCE_FD_OUT, &out);
    if (t && now() - from > *t) *t = now() - from;
    return r ? -1 : out;
}

static void long_work(void)
{
    struct screen s = screen();
    struct pic a = picture(s.mode.hdisplay, s.mode.vdisplay);
    if (failed || !check(has3d, "a host with 3D")) return;
    check(show(&s, &a) == 0, "the picture on the screen");
    int r = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC), f = -1;
    printf("holding\n"); fflush(stdout);
    for (double end = now() + 30; now() < end; usleep(100000)) { f = fenced(r, NULL); if (f < 0 || !ready(f, 500)) break; close(f); f = -1; }
    if (!check(f >= 0, "a command that takes long")) return;
    /* nothing else is asked of the host meanwhile */
    sleep(5);
    uint32_t nop[16] = { 0 };
    check(submit(r, nop, sizeof nop, NULL, 0, 0, NULL) == 0, "nobody lost a context for it");
    check(ready(f, 10000), "it is done in the end");
    close(f);
    /* one that sends more of them than the host has room for */
    pid_t p = fork();
    if (!p) {
        int o = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC), last = -1;
        for (int i = 0; i < 300; i++) { if (last >= 0) close(last); if ((last = fenced(o, NULL)) < 0) _exit(1); }
        _exit(ready(last, 20000) ? 0 : 2);
    }
    sleep(1);
    double worst = 0; int bad = 0, n = 0;
    for (double end = now() + 5; now() < end; n++, usleep(20000)) {
        double t = now();
        bad += flip(&s, &a) != 0 || submit(r, nop, sizeof nop, NULL, 0, 0, NULL) != 0;
        if (now() - t > worst) worst = now() - t;
    }
    printf("%d pictures beside it, the longest took %.2f s\n", n, worst);
    check(!bad && worst < 1, "the screen and other programs go on");
    worst = 0; f = fenced(r, &worst);
    check(f >= 0 && worst < 1, "there is room for the long work of others");
    int st = -1; waitpid(p, &st, 0);
    check(st == 0, "all 300 are done in the end");
    check(f >= 0 && ready(f, 20000), "and the other one");
    close(f); close(r);
}

static long mem_free(void)
{
    char l[128]; long kib = 0; FILE *f = fopen("/proc/meminfo", "r");
    while (f && fgets(l, sizeof l, f)) if (sscanf(l, "MemFree: %ld", &kib) == 1) break;
    if (f) fclose(f);
    return kib / 1024;
}
static void dead(void)
{
    struct drm_mode_create_dumb c;
    uint32_t h[64]; int n = 0, r = 0;
    for (; n < 64; n++) { c = (struct drm_mode_create_dumb){ .width = 1024, .height = 1024, .bpp = 32 }; if (!check(x(DRM_IOCTL_MODE_CREATE_DUMB, &c) == 0, "a buffer")) return; h[n] = c.handle; }
    printf("holding\n"); fflush(stdout);
    for (double end = now() + 90; now() < end; usleep(300000)) {
        c = (struct drm_mode_create_dumb){ .width = 64, .height = 64, .bpp = 32 };
        if ((r = x(DRM_IOCTL_MODE_CREATE_DUMB, &c))) break;
        drop(c.handle);
    }
    check(r && errno == EIO, "a display that was given up has no new buffers");
    long before = mem_free();
    for (int i = 0; i < n; i++) drop(h[i]);
    sleep(2);
    long after = mem_free();
    printf("%ld MiB free, then %ld\n", before, after);
    /* (of 256; the kernel keeps 32 for the next that needs large pieces) */
    check(after - before > 200, "the memory of closed ones comes back");
}

/* 64x64 of one colour in a buffer of the 3D */
static uint32_t pointer3d(uint32_t colour)
{
    struct drm_virtgpu_resource_create c = plain(64, 64, 16384);
    c.bind |= 1 << 16; /* VIRGL_BIND_CURSOR */
    if (!check(x(DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &c) == 0, "a pointer in the 3D")) return 0;
    uint32_t *p = map(c.bo_handle, 16384);
    if (check(p != NULL, "its mapping")) { for (int i = 0; i < 4096; i++) p[i] = colour; munmap(p, 16384); }
    struct drm_virtgpu_3d_transfer_to_host to = { .bo_handle = c.bo_handle, .box = { 0, 0, 0, 64, 64, 1 } };
    check(x(DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &to) == 0, "it goes to the host");
    return c.bo_handle;
}

static void hold(int seconds, int in3d)
{
    struct screen s = screen();
    struct pic a = picture(s.mode.hdisplay, s.mode.vdisplay), cur = picture(64, 64);
    if (failed) return;
    fill(&a, 0x008000); fill(&cur, 0xffff00ff);
    if (in3d && has3d) cur.handle = pointer3d(0xffffff00);
    check(show(&s, &a) == 0, "the picture on the screen");
    struct drm_mode_cursor2 c = { .flags = DRM_MODE_CURSOR_BO | DRM_MODE_CURSOR_MOVE, .crtc_id = s.crtc, .x = 200, .y = 200, .width = 64, .height = 64, .handle = cur.handle };
    check(x(DRM_IOCTL_MODE_CURSOR2, &c) == 0, "a pointer");
    uint32_t nop[16] = { 0 };
    int r = has3d ? open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC) : -1, lost = 0;
    if (has3d) check(submit(r, nop, sizeof nop, NULL, 0, 0, NULL) == 0, "a context");
    printf("holding\n"); fflush(stdout);
    int flips = 0, bad = 0, asked = 0;
    for (double end = now() + seconds; now() < end;) {
        /* (a host that fails now is asked again by the next program) */
        if (has3d && !asked && now() > end - seconds / 2.0) { struct drm_virtgpu_get_caps g = best(); x(DRM_IOCTL_VIRTGPU_GET_CAPS, &g); asked = 1; }
        if (flip(&s, &a)) bad++; else flips++;
        if (has3d && !lost && submit(r, nop, sizeof nop, NULL, 0, 0, NULL)) { lost = errno; printf("the context is gone: %s\n", strerror(lost)); fflush(stdout); }
        usleep(50000);
    }
    printf("held: %d pictures shown, %d not%s\n", flips, bad, lost ? ", the context was lost" : "");
    check(flips > 0 && flip(&s, &a) == 0, "it still shows pictures");
    if (has3d) { close(r); r = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC); check(submit(r, nop, sizeof nop, NULL, 0, 0, NULL) == 0, "a new context"); }
}

static void wait_size(void)
{
    struct screen s = screen();
    int w = s.mode.hdisplay, h = s.mode.vdisplay;
    printf("screen: %dx%d, waiting\n", w, h); fflush(stdout);
    for (double end = now() + 30; now() < end; usleep(100000)) {
        s = screen();
        if (s.crtc && (s.mode.hdisplay != w || s.mode.vdisplay != h)) {
            printf("screen: %dx%d now\n", s.mode.hdisplay, s.mode.vdisplay); fflush(stdout);
            struct pic a = picture(s.mode.hdisplay, s.mode.vdisplay);
            fill(&a, 0x008080);
            check(show(&s, &a) == 0, "a picture of that size");
            sleep(3);
            return;
        }
    }
    check(0, "the size of the screen changes");
}

int main(int argc, char **argv)
{
    const char *what = argc > 1 ? argv[1] : "";
    fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (fd < 0) { perror("/dev/dri/card0"); return 2; }
    char name[32] = "";
    struct drm_version v = { .name_len = sizeof name - 1, .name = name };
    if (!check(x(DRM_IOCTL_VERSION, &v) == 0 && !strcmp(name, "virtio_gpu") && v.version_major == 0 && v.version_minor == 1, "the driver is virtio_gpu 0.1")) return 1;
    has3d = param(VIRTGPU_PARAM_3D_FEATURES); blobs = param(VIRTGPU_PARAM_RESOURCE_BLOB); visible = param(VIRTGPU_PARAM_HOST_VISIBLE);
    inits = param(VIRTGPU_PARAM_CONTEXT_INIT); capsets = (uint32_t)param(VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs);
    printf("3D %d, blobs %d, window of the host %d, kinds of context %d, capability sets %#llx\n", has3d, blobs, visible, inits, (unsigned long long)capsets);
    check(has3d >= 0 && blobs >= 0 && visible >= 0 && inits >= 0, "the parameters");
    check(param(77) < 0 && errno == EINVAL, "one that is not there");
    struct drm_virtgpu_getparam g = { .param = 1, .value = 8 };
    no(DRM_IOCTL_VIRTGPU_GETPARAM, &g, EFAULT, "a bad address for one");
    check((access("/dev/dri/renderD128", F_OK) == 0) == (has3d == 1), "a render node exists only with 3D");
    if (!strcmp(what, "limits")) limits();
    else if (!strcmp(what, "long")) long_work();
    else if (!strcmp(what, "dead")) dead();
    else if (!strcmp(what, "hold")) hold(argc > 2 ? atoi(argv[2]) : 10, argc > 3);
    else if (!strcmp(what, "wait")) wait_size();
    /* (`buffers` asks for things after which a host takes nothing more from this context) */
    else { kms(); if (has3d && visible) window(); buffers(); if (has3d) commands(); }
    if (failed) printf("virgltest: %d of %d checks FAILED\n", failed, checks);
    else printf("virgltest: all %d checks passed\n", checks);
    return failed != 0;
}
