// Who may do what with /dev/dri/card0 when several programs have it open
// (tests/qemu/drmown.txt): buffers, framebuffers and the display belong to one
// open file, a dma-buf is the only way to hand a buffer on, sizes that do not
// fit are refused, and memory ends for the program that takes it.
// Run it as root, with no compositor. With the simple display driver it also
// looks at the screen through /dev/fb0. "drmown hog" is the memory part,
// "drmown show SECONDS" a picture that stands still.
#define _GNU_SOURCE
#include <drm/drm.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_mode.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/dma-buf.h>
#include <poll.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CARD "/dev/dri/card0"
#define VIDEO 27
#define PTR(p) ((uint64_t)(uintptr_t)(p))

static int bad, all, simple;
static const char *who = "A";
#define CHECK(x) do { all++; if (!(x)) { int e_ = errno; bad++; printf("drmown: %s, line %d: %s (errno %d)\n", who, __LINE__, #x, e_); fflush(stdout); } } while (0)
#define FAILS(x, e) do { errno = 0; long r_ = (long)(x); CHECK(r_ == -1 && errno == (e)); } while (0)

struct pic { uint32_t handle, fb, pitch; uint64_t size; uint32_t *px; };
static uint32_t W, H, CRTC, CONN, PLANE;
static struct drm_mode_modeinfo mode;

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

static int create(int fd, uint32_t w, uint32_t h, struct pic *p)
{
    struct drm_mode_create_dumb d = { .width = w, .height = h, .bpp = 32 };
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &d) < 0) return -1;
    *p = (struct pic){ .handle = d.handle, .pitch = d.pitch, .size = d.size };
    return 0;
}
static int map(int fd, struct pic *p)
{
    struct drm_mode_map_dumb o = { .handle = p->handle };
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &o) < 0) return -1;
    p->px = mmap(0, p->size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, o.offset);
    return p->px == MAP_FAILED ? -1 : 0;
}
static int addfb(int fd, uint32_t w, uint32_t h, uint32_t pitch, uint32_t handle, uint32_t *id)
{
    struct drm_mode_fb_cmd f = { .width = w, .height = h, .pitch = pitch, .bpp = 32, .depth = 24, .handle = handle };
    if (ioctl(fd, DRM_IOCTL_MODE_ADDFB, &f) < 0) return -1;
    *id = f.fb_id;
    return 0;
}
static int picture(int fd, struct pic *p, uint32_t color)
{
    if (create(fd, W, H, p) < 0 || map(fd, p) < 0 || addfb(fd, W, H, p->pitch, p->handle, &p->fb) < 0) return -1;
    for (uint64_t i = 0; i < p->size / 4; i++) p->px[i] = color;
    return 0;
}
static int setcrtc(int fd, uint32_t fb)
{
    struct drm_mode_crtc s = { .set_connectors_ptr = PTR(&CONN), .count_connectors = 1, .crtc_id = CRTC, .fb_id = fb, .mode_valid = 1, .mode = mode };
    return ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &s);
}
static int dirty(int fd, uint32_t fb, struct drm_clip_rect *c)
{
    struct drm_mode_fb_dirty_cmd d = { .fb_id = fb, .num_clips = c != NULL, .clips_ptr = PTR(c) };
    return ioctl(fd, DRM_IOCTL_MODE_DIRTYFB, &d);
}
static int flip(int fd, uint32_t fb) { struct drm_mode_crtc_page_flip f = { .crtc_id = CRTC, .fb_id = fb }; return ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &f); }
static int gem_close(int fd, uint32_t h) { struct drm_gem_close c = { .handle = h }; return ioctl(fd, DRM_IOCTL_GEM_CLOSE, &c); }
static int destroy(int fd, uint32_t h) { struct drm_mode_destroy_dumb d = { h }; return ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &d); }
static int export(int fd, uint32_t h) { struct drm_prime_handle p = { .handle = h, .flags = DRM_CLOEXEC | DRM_RDWR, .fd = -1 }; return ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &p) < 0 ? -1 : p.fd; }
static int import(int fd, int dma, uint32_t *h) { struct drm_prime_handle p = { .fd = dma }; if (ioctl(fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &p) < 0) return -1; *h = p.handle; return 0; }
static int blob(int fd, void *p, uint32_t n, uint32_t *id) { struct drm_mode_create_blob b = { .data = PTR(p), .length = n }; if (ioctl(fd, DRM_IOCTL_MODE_CREATEPROPBLOB, &b) < 0) return -1; *id = b.blob_id; return 0; }

static uint32_t prop(int fd, uint32_t obj, uint32_t type, const char *name)
{
    uint32_t ids[64]; uint64_t vals[64];
    struct drm_mode_obj_get_properties g = { .props_ptr = PTR(ids), .prop_values_ptr = PTR(vals), .count_props = 64, .obj_id = obj, .obj_type = type };
    if (ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &g) < 0) return 0;
    for (uint32_t i = 0; i < g.count_props && i < 64; i++) {
        struct drm_mode_get_property p = { .prop_id = ids[i] };
        if (ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &p) == 0 && strcmp(p.name, name) == 0) return ids[i];
    }
    return 0;
}
/* the plane shows `fb`, of which `damage` changed (0: not said) */
static int commit(int fd, uint32_t fb, uint32_t damage, uint32_t flags)
{
    static uint32_t p_fb, p_damage;
    if (p_fb == 0) { p_fb = prop(fd, PLANE, DRM_MODE_OBJECT_PLANE, "FB_ID"); p_damage = prop(fd, PLANE, DRM_MODE_OBJECT_PLANE, "FB_DAMAGE_CLIPS"); }
    uint32_t objs[1] = { PLANE }, counts[1] = { 2 }, props[2] = { p_fb, p_damage };
    uint64_t vals[2] = { fb, damage };
    struct drm_mode_atomic a = { .flags = flags, .count_objs = 1, .objs_ptr = PTR(objs), .count_props_ptr = PTR(counts), .props_ptr = PTR(props), .prop_values_ptr = PTR(vals) };
    return ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &a);
}

static void look(int fd)
{
    uint32_t crtc[8], conn[8], plane[32];
    struct drm_mode_card_res r = { .crtc_id_ptr = PTR(crtc), .connector_id_ptr = PTR(conn), .count_crtcs = 8, .count_connectors = 8 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r) == 0);
    struct drm_mode_modeinfo m[64];
    struct drm_mode_get_connector c = { .connector_id = conn[0], .modes_ptr = PTR(m), .count_modes = 64 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c) == 0 && c.count_modes > 0);
    CRTC = crtc[0]; CONN = conn[0]; mode = m[0]; W = mode.hdisplay; H = mode.vdisplay;
    struct drm_set_client_cap cap = { DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1 };
    ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &cap);
    cap.capability = DRM_CLIENT_CAP_ATOMIC;
    ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &cap);
    struct drm_mode_get_plane_res pr = { .plane_id_ptr = PTR(plane), .count_planes = 32 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &pr) == 0 && pr.count_planes > 0);
    PLANE = plane[0];
    char name[32] = "";
    struct drm_version v = { .name_len = sizeof name - 1, .name = name };
    CHECK(ioctl(fd, DRM_IOCTL_VERSION, &v) == 0);
    simple = strcmp(name, "simpledrm") == 0;
    printf("drmown: driver %s, %ux%u\n", name, W, H);
}

/* one message and one descriptor to or from another process */
static void give(int s, int fd, uint32_t v)
{
    char c[CMSG_SPACE(sizeof(int))] = { 0 };
    struct iovec i = { &v, sizeof v };
    struct msghdr m = { .msg_iov = &i, .msg_iovlen = 1 };
    if (fd >= 0) {
        m.msg_control = c; m.msg_controllen = sizeof c;
        struct cmsghdr *h = CMSG_FIRSTHDR(&m);
        h->cmsg_level = SOL_SOCKET; h->cmsg_type = SCM_RIGHTS; h->cmsg_len = CMSG_LEN(sizeof fd);
        memcpy(CMSG_DATA(h), &fd, sizeof fd);
    }
    if (sendmsg(s, &m, 0) != sizeof v) { perror("sendmsg"); exit(1); }
}
static uint32_t take(int s, int *fd)
{
    uint32_t v = 0;
    char c[CMSG_SPACE(sizeof(int))] = { 0 };
    struct iovec i = { &v, sizeof v };
    struct msghdr m = { .msg_iov = &i, .msg_iovlen = 1, .msg_control = c, .msg_controllen = sizeof c };
    if (recvmsg(s, &m, 0) != sizeof v) { printf("drmown: %s: the other one is gone\n", who); exit(1); }
    struct cmsghdr *h = CMSG_FIRSTHDR(&m);
    if (fd) { *fd = -1; if (h) memcpy(fd, CMSG_DATA(h), sizeof *fd); }
    return v;
}
static void become(uid_t uid, gid_t gid) { if (setgroups(0, NULL) || setgid(gid) || setuid(uid)) { perror("setuid"); exit(1); } }

static sigjmp_buf out;
static void fault(int s) { siglongjmp(out, 1); }
/* bytes of a descriptor from `off` on that must not be there */
static int refused(int fd, uint64_t off, size_t len)
{
    long p = syscall(SYS_mmap, NULL, len, PROT_READ, MAP_SHARED, fd, off);
    if (p == -1) return 1;
    int r = 1;
    if (sigsetjmp(out, 1) == 0) { (void)*(volatile uint32_t *)(p + len - 4096); r = 0; }
    munmap((void *)p, len);
    return r;
}

/* B: another user of the group video, who has the card open as well */
static void other(int s)
{
    who = "B";
    become(1000, VIDEO);
    int fd = open(CARD, O_RDWR | O_CLOEXEC);
    CHECK(fd >= 0);
    uint32_t handle = take(s, NULL), fb = take(s, NULL), h;
    struct drm_mode_card_res r = { 0 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r) == 0 && r.count_fbs == 0);
    // what A made: not there for us, under no name
    struct pic theirs = { .handle = handle, .size = 4096 };
    CHECK(map(fd, &theirs) < 0);
    uint64_t at = take(s, NULL);
    at |= (uint64_t)take(s, NULL) << 32;
    CHECK(refused(fd, at, 4096));
    CHECK(export(fd, handle) < 0);
    CHECK(gem_close(fd, handle) < 0);
    CHECK(destroy(fd, handle) < 0);
    CHECK(addfb(fd, W, H, W * 4, handle, &h) < 0);
    FAILS(ioctl(fd, DRM_IOCTL_MODE_RMFB, &fb), ENOENT);
    struct drm_mode_fb_cmd g = { .fb_id = fb };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETFB, &g) < 0 || g.handle == 0);
    // the display is A's
    struct pic own;
    CHECK(picture(fd, &own, 0xff0000) == 0);
    FAILS(setcrtc(fd, own.fb), EACCES);
    FAILS(setcrtc(fd, 0), EACCES);
    FAILS(flip(fd, own.fb), EACCES);
    FAILS(dirty(fd, fb, NULL), EACCES);
    FAILS(commit(fd, own.fb, 0, 0), EACCES);
    FAILS(ioctl(fd, DRM_IOCTL_SET_MASTER, 0), EACCES);
    FAILS(ioctl(fd, DRM_IOCTL_DROP_MASTER, 0), EACCES);
    struct drm_auth m = { 1 };
    FAILS(ioctl(fd, DRM_IOCTL_AUTH_MAGIC, &m), EACCES);
    // our own go away without anything of A's
    CHECK(ioctl(fd, DRM_IOCTL_MODE_RMFB, &own.fb) == 0);
    CHECK(destroy(fd, own.handle) == 0);
    CHECK(own.px[7] == 0xff0000);       // the mapping stays

    // a buffer that A hands on
    int dma;
    uint32_t pages = take(s, &dma);
    CHECK(dma >= 0 && import(fd, dma, &h) == 0);
    struct pic p = { .handle = h, .size = pages * 4096ull };
    CHECK(map(fd, &p) == 0 && p.px[0] == 0x1000 && p.px[1024] == 0x1001);
    volatile uint32_t *q = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, dma, 4096);
    CHECK(q != MAP_FAILED && *q == 0x1001);
    if (q != MAP_FAILED) q[1] = 0xb;    // A looks for it
    q = mmap(0, 4096, PROT_READ, MAP_SHARED, dma, (pages - 1) * 4096ull);
    CHECK(q != MAP_FAILED && *q == 0x1000 + pages - 1);
    CHECK(refused(dma, pages * 4096ull, 4096));
    CHECK(refused(dma, 4096, pages * 4096ull));
    CHECK(refused(dma, -4096ull, 4096));
    CHECK(refused(dma, -4096ull, 8192));
    CHECK(addfb(fd, W, H, W * 4, h, &fb) == 0);
    CHECK(gem_close(fd, h) == 0);       // A's own handle stays
    CHECK(import(fd, dma, &h) == 0);
    give(s, -1, 0);
    take(s, NULL);                      // A has closed its file
    CHECK(p.px[0] == 0x1000 && map(fd, &p) == 0 && p.px[1024] == 0x1001);
    // now nobody is the master, but we never were
    FAILS(ioctl(fd, DRM_IOCTL_SET_MASTER, 0), EACCES);
    FAILS(setcrtc(fd, fb), EACCES);
    // the first one to open the card is
    close(fd);
    fd = open(CARD, O_RDWR | O_CLOEXEC);
    CHECK(import(fd, dma, &h) == 0 && addfb(fd, W, H, W * 4, h, &fb) == 0);
    CHECK(setcrtc(fd, fb) == 0);
    CHECK(ioctl(fd, DRM_IOCTL_DROP_MASTER, 0) == 0);
    FAILS(flip(fd, fb), EACCES);
    CHECK(ioctl(fd, DRM_IOCTL_SET_MASTER, 0) == 0);
    CHECK(flip(fd, fb) == 0);
    give(s, -1, all);
    exit(bad != 0);
}

/* what is on the screen, from the simple driver's frame buffer */
static uint32_t pixel(uint32_t x, uint32_t y)
{
    static int fb = -1;
    uint32_t v = 0;
    if (fb < 0) fb = open("/dev/fb0", O_RDONLY);
    if (pread(fb, &v, 4, (y * (uint64_t)W + x) * 4) != 4) return ~0u;
    return v & 0xffffff;
}
static int area(uint32_t color, uint32_t x0, uint32_t y0, uint32_t x1, uint32_t y1)
{
    for (uint32_t y = y0; y < y1; y += 7) for (uint32_t x = x0; x < x1; x += 13) if (pixel(x, y) != color) { printf("drmown: %06x at %u,%u, not %06x\n", pixel(x, y), x, y, color); return 0; }
    return pixel(x1 - 1, y1 - 1) == color && pixel(x0, y1 - 1) == color && pixel(x1 - 1, y0) == color;
}
static void damage(int fd)
{
    struct pic a, b;
    uint32_t id = 0, bad_id = 0;
    CHECK(picture(fd, &a, 0x102030) == 0 && picture(fd, &b, 0x405060) == 0);
    CHECK(prop(fd, PLANE, DRM_MODE_OBJECT_PLANE, "FB_DAMAGE_CLIPS") != 0);
    CHECK(setcrtc(fd, a.fb) == 0 && area(0x102030, 0, 0, W, H));
    struct drm_mode_rect r[2] = { { 100, 50, 233, 151 }, { -5, H - 9, 11, H + 100 } };
    CHECK(blob(fd, r, sizeof r, &id) == 0 && blob(fd, r, 7, &bad_id) == 0);
    FAILS(commit(fd, b.fb, bad_id, 0), EINVAL);
    CHECK(commit(fd, b.fb, id, DRM_MODE_ATOMIC_TEST_ONLY) == 0 && area(0x102030, 0, 0, W, H));
    CHECK(commit(fd, b.fb, id, 0) == 0);
    CHECK(area(0x405060, 100, 50, 233, 151) && area(0x405060, 0, H - 9, 11, H));
    CHECK(area(0x102030, 0, 0, W, 50) && area(0x102030, 233, 50, W, H) && area(0x102030, 0, 50, 100, H - 9) && area(0x102030, 11, H - 9, 100, H));
    CHECK(commit(fd, b.fb, 0, 0) == 0 && area(0x405060, 0, 0, W, H));     // nothing said: all of it
    // nothing was shown before: all of it, whatever is said
    CHECK(setcrtc(fd, 0) == 0 && commit(fd, a.fb, id, 0) == 0 && area(0x102030, 0, 0, W, H));
    for (uint32_t x = 0; x < W; x++) a.px[20 * a.pitch / 4 + x] = a.px[21 * a.pitch / 4 + x] = 0xabcdef;
    CHECK(area(0x102030, 0, 0, W, H));
    struct drm_clip_rect c = { 5, 20, 90, 21 };
    CHECK(dirty(fd, a.fb, &c) == 0 && area(0xabcdef, 5, 20, 90, 21) && area(0x102030, 90, 20, W, 21) && area(0x102030, 0, 21, W, 22));
    CHECK(dirty(fd, a.fb, NULL) == 0 && area(0xabcdef, 0, 20, W, 22));
    // pages that were never written are black
    struct pic e;
    CHECK(create(fd, W, H, &e) == 0 && addfb(fd, W, H, e.pitch, e.handle, &e.fb) == 0 && flip(fd, e.fb) == 0 && area(0, 0, 0, W, H));
    CHECK(setcrtc(fd, a.fb) == 0);
}

static void vblank(int fd)
{
    union drm_wait_vblank v = { .request = { .type = _DRM_VBLANK_RELATIVE } };
    if (ioctl(fd, DRM_IOCTL_WAIT_VBLANK, &v) < 0 && !simple) { puts("drmown: this driver has no vblank counter"); return; }
    uint32_t first = v.reply.sequence;
    double t = now();
    for (int i = 0; i < 60; i++) { v.request.type = _DRM_VBLANK_RELATIVE; v.request.sequence = 1; v.request.signal = 0; CHECK(ioctl(fd, DRM_IOCTL_WAIT_VBLANK, &v) == 0); }
    t = now() - t;
    printf("drmown: 60 pictures in %.2f s, %u counted\n", t, v.reply.sequence - first);
    CHECK(t > 0.95 && v.reply.sequence - first >= 60);
    v.request.type = _DRM_VBLANK_ABSOLUTE | _DRM_VBLANK_EVENT; v.request.sequence = v.reply.sequence + 3; v.request.signal = 0x77;
    CHECK(ioctl(fd, DRM_IOCTL_WAIT_VBLANK, &v) == 0);
    struct pollfd p = { fd, POLLIN, 0 };
    CHECK(poll(&p, 1, 1000) == 1);
    struct drm_event_vblank e = { 0 };
    CHECK(read(fd, &e, sizeof e) == sizeof e && e.base.type == DRM_EVENT_VBLANK && e.user_data == 0x77);
    CHECK(poll(&p, 1, 0) == 0);
}

static void sizes(int fd)
{
    struct pic p;
    uint32_t id;
    CHECK(create(fd, 0xffffffff, 0xffffffff, &p) < 0);
    CHECK(create(fd, 0x10000, 0x10000, &p) < 0);
    CHECK(create(fd, 0x40000001, 1, &p) < 0);
    CHECK(create(fd, 0, 16, &p) < 0);
    CHECK(create(fd, 256, 16, &p) == 0);
    CHECK(addfb(fd, 0x40000001, 1, 4, p.handle, &id) < 0);
    CHECK(addfb(fd, 256, 17, 1024, p.handle, &id) < 0);
    CHECK(addfb(fd, 256, 0x400001, 1024, p.handle, &id) < 0);
    CHECK(addfb(fd, 256, 2, 0xfffffc00, p.handle, &id) < 0);
    struct drm_mode_fb_cmd2 f = { .width = 256, .height = 1, .pixel_format = DRM_FORMAT_XRGB8888, .handles = { p.handle }, .pitches = { 1024 }, .offsets = { 0xfffffc00 } };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &f) < 0);
    CHECK(addfb(fd, 256, 16, 1024, p.handle, &id) == 0 && destroy(fd, p.handle) == 0);
    // buffers nobody writes to are limited, too
    static struct pic many[4096];
    int n = 0;
    while (n < 4096 && create(fd, 8192, 8192, &many[n]) == 0) n++;
    printf("drmown: %d buffers of 256 MiB\n", n);
    CHECK(n < 4096);
    for (int i = 0; i < n; i++) destroy(fd, many[i].handle);
    CHECK(n == 0 || create(fd, 8192, 8192, &p) == 0);
    destroy(fd, p.handle);
    static char d[65536];
    static uint32_t ids[65536];
    long room = sysconf(_SC_PHYS_PAGES) * 4096 / sizeof d;
    for (n = 0; n < 65536 && blob(fd, d, sizeof d, &ids[n]) == 0; n++) ;
    printf("drmown: %d blobs of 64 KiB\n", n);
    CHECK(n < 65536 && n < room);
    for (int i = 0; i < n; i++) { struct drm_mode_destroy_blob b = { ids[i] }; ioctl(fd, DRM_IOCTL_MODE_DESTROYPROPBLOB, &b); }
    CHECK(blob(fd, d, 16, &id) == 0);
}

/* a shared buffer keeps its size and is only written by mapping it: one that
 * could grow would take memory that counts for nobody */
static void fixed(int fd)
{
    struct pic p;
    CHECK(create(fd, 64, 64, &p) == 0);
    int dma = export(fd, p.handle);
    CHECK(dma >= 0 && lseek(dma, 0, SEEK_END) == (off_t)p.size);
    FAILS(ftruncate(dma, 1l << 40), EINVAL);
    FAILS(ftruncate(dma, 0), EINVAL);
    CHECK(fallocate(dma, 0, 0, 1 << 20) < 0);
    CHECK(pwrite(dma, "x", 1, 1 << 20) < 0 && write(dma, "x", 1) < 0);
    struct stat st;
    CHECK(fstat(dma, &st) == 0 && lseek(dma, 0, SEEK_END) == (off_t)p.size);
    struct dma_buf_sync s = { DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE };
    CHECK(ioctl(dma, DMA_BUF_IOCTL_SYNC, &s) == 0);
    s.flags = 0x40;
    FAILS(ioctl(dma, DMA_BUF_IOCTL_SYNC, &s), EINVAL);
    struct pollfd w = { dma, POLLIN | POLLOUT, 0 };
    CHECK(poll(&w, 1, 0) == 1 && w.revents == (POLLIN | POLLOUT));      // nobody draws in it
    close(dma);
    double t = now();
    CHECK(destroy(fd, p.handle) == 0 && now() - t < 0.2);
}

/* files are no buffers: neither one of the disk nor a memfd */
static void files(int fd)
{
    uint32_t h;
    int f = open("/proc/self/exe", O_RDONLY);
    char *p = mmap(0, 4096, PROT_READ, MAP_SHARED, f, 0);
    CHECK(p != MAP_FAILED && p[1] == 'E');
    CHECK(import(fd, f, &h) < 0);
    int m = memfd_create("x", 0);
    CHECK(ftruncate(m, 65536) == 0 && import(fd, m, &h) < 0);
    close(f); close(m);
}

static long free_mb(void)
{
    char l[128]; long v = 0;
    FILE *f = fopen("/proc/meminfo", "r");
    while (f && fgets(l, sizeof l, f)) if (sscanf(l, "MemAvailable: %ld", &v) == 1) break;
    if (f) fclose(f);
    return v / 1024;
}
/* one that takes all memory in buffers it does not keep mapped, beside one
 * that has more memory of its own than what is mapped there */
static int hog(void)
{
    long before = free_mb(), total = sysconf(_SC_PHYS_PAGES) / 256;
    int s[2];
    if (pipe(s)) return 1;
    pid_t good = fork();
    if (good == 0) {
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        size_t n = (size_t)total / 8 << 20;
        char *p = mmap(0, n, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        memset(p, 1, n);
        write(s[1], "x", 1);
        for (;;) { for (size_t i = 0; i < n; i += 4096) p[i]++; usleep(20000); }
    }
    char c; read(s[0], &c, 1);
    pid_t p = fork();
    if (p == 0) {
        become(1000, VIDEO);
        signal(SIGBUS, SIG_DFL);
        int fd = open(CARD, O_RDWR), n = 0;
        struct pic b;
        while (n < 4096 && create(fd, 4096, 1024, &b) == 0 && map(fd, &b) == 0) { memset(b.px, n, b.size); munmap(b.px, b.size); n++; }
        printf("drmown: %d buffers of 16 MiB, then errno %d\n", n, errno); fflush(stdout);
        CHECK(n > 4 && n * 16l < total);
        _exit(bad != 0);
    }
    int st;
    waitpid(p, &st, 0);
    printf("drmown: the one with the buffers %s %d\n", WIFSIGNALED(st) ? "was ended by signal" : "gave up,", WIFSIGNALED(st) ? WTERMSIG(st) : WEXITSTATUS(st));
    CHECK(WIFSIGNALED(st) ? WTERMSIG(st) == SIGKILL || WTERMSIG(st) == SIGBUS : WEXITSTATUS(st) == 0);
    CHECK(waitpid(good, &st, WNOHANG) == 0);        // it goes on
    kill(good, SIGKILL); waitpid(good, &st, 0);
    usleep(500000);
    long after = free_mb();
    printf("drmown: %ld MiB available before, %ld after\n", before, after);
    CHECK(after > before - 32);
    if (bad) printf("drmown: %d of %d checks FAILED\n", bad, all); else printf("drmown: all %d checks passed\n", all);
    return bad != 0;
}

/* a picture that stands still, for `seconds` (tests/qemu/drmvt.txt) */
static int show(int seconds)
{
    int fd = open(CARD, O_RDWR);
    struct pic p;
    if (fd < 0) { perror(CARD); return 1; }
    look(fd);
    if (picture(fd, &p, 0x2080c0) || setcrtc(fd, p.fb)) { perror("picture"); return 1; }
    puts("drmown: shown"); sleep(seconds);
    return 0;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    signal(SIGSEGV, fault); signal(SIGBUS, fault);
    if (argc > 1 && strcmp(argv[1], "hog") == 0) return hog();
    if (argc > 2 && strcmp(argv[1], "show") == 0) return show(atoi(argv[2]));
    int s[2], st;
    socketpair(AF_UNIX, SOCK_STREAM, 0, s);

    // C: not in the group video. The render node, if there is one, is for all.
    pid_t c = fork();
    if (c == 0) {
        become(1001, 1001);
        int f = open(CARD, O_RDWR);
        int e = errno, r = open("/dev/dri/renderD128", O_RDWR), er = errno;
        _exit((f >= 0 || e != EACCES) | (r < 0 && er != ENOENT) << 1);
    }
    waitpid(c, &st, 0);
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0);

    int fd = open(CARD, O_RDWR | O_CLOEXEC);
    if (fd < 0) { perror(CARD); return 1; }
    look(fd);
    struct pic a;
    CHECK(ioctl(fd, DRM_IOCTL_SET_MASTER, 0) == 0);     // it is already
    CHECK(picture(fd, &a, 0x00ff00) == 0 && setcrtc(fd, a.fb) == 0);
    for (uint64_t i = 0; i < a.size; i += 4096) a.px[i / 4] = 0x1000 + i / 4096;

    pid_t b = fork();
    if (b == 0) { close(s[0]); close(fd); other(s[1]); }
    close(s[1]);
    struct drm_mode_map_dumb o = { .handle = a.handle };
    ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &o);
    give(s[0], -1, a.handle); give(s[0], -1, a.fb);
    give(s[0], -1, (uint32_t)o.offset); give(s[0], -1, o.offset >> 32);
    int dma = export(fd, a.handle);
    CHECK(dma >= 0);
    give(s[0], dma, a.size / 4096);
    take(s[0], NULL);
    CHECK(a.px[1025] == 0xb);                           // B wrote it
    struct pic again = a;
    CHECK(map(fd, &again) == 0 && again.px[1024] == 0x1001);
    struct drm_mode_crtc g = { .crtc_id = CRTC };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &g) == 0 && g.fb_id == a.fb);

    // the display goes from one open file to another only when it is let go
    int two = open(CARD, O_RDWR | O_CLOEXEC);
    struct pic d;
    FAILS(ioctl(two, DRM_IOCTL_SET_MASTER, 0), EBUSY);
    FAILS(ioctl(two, DRM_IOCTL_DROP_MASTER, 0), EINVAL);
    CHECK(picture(two, &d, 0x0000ff) == 0);
    FAILS(setcrtc(two, d.fb), EACCES);
    CHECK(ioctl(fd, DRM_IOCTL_DROP_MASTER, 0) == 0);
    FAILS(flip(fd, a.fb), EACCES);
    CHECK(ioctl(two, DRM_IOCTL_SET_MASTER, 0) == 0);
    CHECK(setcrtc(two, d.fb) == 0);
    FAILS(ioctl(fd, DRM_IOCTL_SET_MASTER, 0), EBUSY);
    CHECK(ioctl(two, DRM_IOCTL_DROP_MASTER, 0) == 0);
    CHECK(ioctl(fd, DRM_IOCTL_SET_MASTER, 0) == 0);
    CHECK(setcrtc(fd, a.fb) == 0);
    close(two);
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &g) == 0 && g.fb_id == a.fb);

    sizes(fd);
    files(fd);
    fixed(fd);
    vblank(fd);
    if (simple) damage(fd);
    close(fd);
    give(s[0], -1, 0);
    uint32_t allb = 0;
    if (recv(s[0], &allb, sizeof allb, 0) == sizeof allb) all += allb;
    waitpid(b, &st, 0);
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (bad) printf("drmown: %d of %d checks FAILED\n", bad, all); else printf("drmown: all %d checks passed\n", all);
    return bad != 0;
}
