/* What drivers of sound cards, cameras, input and USB devices do with requests
 * and descriptions that make no sense: they refuse them, and go on working.
 *   devcheck sound | hid | usbfs READER MOUSE | gaps SECONDS
 * (usbfs: the files of a smart card reader, which nobody uses, and of a mouse; gaps: the longest time
 * in which a program that wants to run every millisecond could not)
 * Each check prints one line; the last is DEVCHECK-OK or DEVCHECK-FAILED. */
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int bad;
static void check(int ok, const char *what) { printf("%s: %s\n", what, ok ? "ok" : "FAILED"); if (!ok) { printf("  (errno %d %s)\n", errno, strerror(errno)); bad = 1; } fflush(stdout); }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
#define REQ(dir, type, nr, size) ((unsigned long)(dir) << 30 | (unsigned long)(size) << 16 | (type) << 8 | (nr))

/* ------------------------------------------------------------ sound */

/* struct snd_pcm_hw_params: masks from byte 4, intervals (min, max, flags) from 260 */
static void iv(unsigned char *b, int i, uint32_t min, uint32_t max) { uint32_t v[3] = { min, max, 0 }; memcpy(b + 260 + 12 * (i - 8), v, 12); }
static int hw_params(int fd, uint32_t period, uint32_t buffer) {
    static unsigned char b[608];
    memset(b, 0, sizeof b);
    memset(b + 4, 0xFF, 96);
    for (int i = 8; i < 20; i++) iv(b, i, 0, 0xFFFFFFFF);
    iv(b, 13, period, period); iv(b, 17, buffer, buffer);
    uint32_t access = 1 << 3; memset(b + 4, 0, 32); memcpy(b + 4, &access, 4);
    return ioctl(fd, REQ(3, 'A', 0x11, 608), b);
}

static void sound(void) {
    int c = open("/dev/snd/controlC0", O_RDWR), c2 = open("/dev/snd/controlC0", O_RDWR);
    check(c >= 0 && c2 >= 0, "controlC0 opens");
    static unsigned char b[4096];
    int nrs[] = { 0x00, 0x01, 0x10, 0x11, 0x12, 0x13, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x30, 0x31 }, refused = 1;
    for (unsigned i = 0; i < sizeof nrs / sizeof *nrs; i++) for (int size = 0; size < 4; size++) {
        memset(b, 0xFF, sizeof b);
        if (ioctl(c, REQ(3, 'U', nrs[i], size), b) >= 0 || errno != EINVAL) { printf("  request %#x with %d bytes: %d\n", nrs[i], size, errno); refused = 0; }
    }
    check(refused, "control requests that are too short");
    /* an element of 512 bytes, read with room for some of them */
    memset(b, 0, sizeof b);
    uint32_t v; v = 2; memcpy(b + 4, &v, 4); strcpy((char *)b + 16, "Devcheck Bytes"); v = 4; memcpy(b + 64, &v, 4); v = 512; memcpy(b + 72, &v, 4);
    check(ioctl(c, REQ(3, 'U', 0x17, 272), b) == 0, "an element is added");
    unsigned char id[64]; memcpy(id, b, 64);
    memset(b, 0, sizeof b); memcpy(b, id, 64);
    check(ioctl(c, REQ(3, 'U', 0x12, 100), b) < 0 && errno == EINVAL, "its value does not go into 100 bytes");
    memset(b, 0, sizeof b); memcpy(b, id, 64);
    check(ioctl(c, REQ(3, 'U', 0x12, 1224), b) == 0, "its value is read");
    check(ioctl(c, REQ(3, 'U', 0x19, 64), id) == 0, "the element is removed");
    /* names of the values of a choice */
    memset(b, 0, sizeof b);
    static const char items[] = "First\0Second\0Third";
    v = 2; memcpy(b + 4, &v, 4); strcpy((char *)b + 16, "Devcheck Choice"); v = 3; memcpy(b + 64, &v, 4); v = 1; memcpy(b + 72, &v, 4); v = 3; memcpy(b + 80, &v, 4);
    uint64_t p = (uintptr_t)items; memcpy(b + 152, &p, 8); v = sizeof items; memcpy(b + 160, &v, 4);
    check(ioctl(c, REQ(3, 'U', 0x17, 272), b) == 0, "a choice of three is added");
    memcpy(id, b, 64); memset(b, 0, sizeof b); memcpy(b, id, 64); v = 1; memcpy(b + 84, &v, 4);
    check(ioctl(c, REQ(3, 'U', 0x11, 272), b) == 0 && !strcmp((char *)b + 88, "Second"), "the name of its second value");
    ioctl(c, REQ(3, 'U', 0x19, 64), id);
    p = 0x7fff00000000; memset(b, 0, sizeof b);
    v = 3; memcpy(b + 64, &v, 4); v = 1; memcpy(b + 72, &v, 4); v = 3; memcpy(b + 80, &v, 4); memcpy(b + 152, &p, 8); v = 4096; memcpy(b + 160, &v, 4);
    check(ioctl(c, REQ(3, 'U', 0x17, 272), b) < 0 && errno == EFAULT, "names that are nowhere");
    close(c2); close(c);
    c = open("/dev/snd/controlC0", O_RDWR); int ver = 0;
    check(c >= 0 && ioctl(c, REQ(2, 'U', 0, 4), &ver) == 0, "the card still answers"); close(c);

    int cap = open("/dev/snd/pcmC0D0c", O_RDWR | O_NONBLOCK);
    if (cap < 0) { printf("no capture here\n"); return; }
    void *m = mmap(0, 4096, PROT_READ, MAP_SHARED, cap, 0);
    check(m == MAP_FAILED, "no recording before it is one's own");
    check(ioctl(cap, REQ(3, 'A', 0x23, 8), b) < 0 && errno == EINVAL, "positions that are too short");
    check(hw_params(cap, 1024, 4096) == 0, "recording is set up");
    m = mmap(0, 4096, PROT_READ, MAP_SHARED, cap, 0);
    check(m != MAP_FAILED, "now the buffer is there"); if (m != MAP_FAILED) munmap(m, 4096);
    int other = open("/dev/snd/pcmC0D0c", O_RDWR | O_NONBLOCK);
    m = mmap(0, 4096, PROT_READ, MAP_SHARED, other, 0);
    check(other >= 0 && m == MAP_FAILED, "but not for somebody else"); close(other);
    uint64_t sw[17] = { 0 };
    sw[2] = 1024; sw[4] = 1; sw[8] = 1ull << 63;
    check(ioctl(cap, REQ(3, 'A', 0x13, 136), sw) < 0 && errno == EINVAL, "a boundary that is too far");
    sw[8] = 4096ull << 40; sw[5] = sw[8];
    check(ioctl(cap, REQ(3, 'A', 0x13, 136), sw) == 0, "a recording that never stops");
    check(ioctl(cap, REQ(0, 'A', 0x40, 0), 0) == 0, "prepare");
    uint64_t sp[17] = { 0 };
    sp[9] = 1; /* the program says it has read what was never recorded */
    ioctl(cap, REQ(3, 'A', 0x23, 136), sp);
    static unsigned char room[4096 * 4 + 4096]; memset(room, 0x5A, sizeof room);
    int64_t x[3] = { 0, (intptr_t)room, 1ll << 40 };
    int r = ioctl(cap, REQ(2, 'A', 0x51, 24), x), beyond = 0;
    for (unsigned i = 4096 * 4; i < sizeof room; i++) if (room[i] != 0x5A) beyond = 1;
    check((r < 0 && (errno == EPIPE || errno == EAGAIN)) || (r == 0 && x[0] <= 4096), "a read of a trillion frames ends");
    check(!beyond, "and gives no more than the buffer holds");
    close(cap);
    cap = open("/dev/snd/pcmC0D0c", O_RDWR | O_NONBLOCK);
    check(cap >= 0 && hw_params(cap, 1024, 4096) == 0 && ioctl(cap, REQ(0, 'A', 0x40, 0), 0) == 0 && ioctl(cap, REQ(0, 'A', 0x42, 0), 0) == 0, "recording starts afterwards");
    double t = now(); int64_t got = 0;
    while (now() - t < 3 && got < 4096) { x[0] = 0; x[1] = (intptr_t)room; x[2] = 256; if (ioctl(cap, REQ(2, 'A', 0x51, 24), x) == 0) got += x[0]; else if (errno != EAGAIN) break; else usleep(5000); }
    check(got >= 4096, "and records"); close(cap);
    /* playing goes the other way */
    int play = open("/dev/snd/pcmC0D0p", O_RDWR);
    if (play < 0) return;
    check(hw_params(play, 1024, 4096) == 0 && ioctl(play, REQ(0, 'A', 0x40, 0), 0) == 0, "playing is set up");
    int64_t sent = 0; memset(room, 0, sizeof room); t = now();
    while (sent < 24000 && now() - t < 5) { x[0] = 0; x[1] = (intptr_t)room; x[2] = 4096; if (ioctl(play, REQ(1, 'A', 0x50, 24), x)) break; sent += x[0]; }
    printf("  %lld frames in %.2f s\n", (long long)sent, now() - t);
    check(sent >= 24000 && now() - t > 0.3 && now() - t < 3, "half a second is played in half a second");
    x[0] = 0; x[1] = 0x7fff00000000; x[2] = 512;
    int e; do { e = ioctl(play, REQ(1, 'A', 0x50, 24), x); } while (e && errno == EINTR);
    check(e < 0 && errno == EFAULT, "sound that is nowhere"); close(play);
}

/* ------------------------------------------------------------ input */

static int make(int fd, const unsigned char *rd, int n) {
    static unsigned char e[4376];
    memset(e, 0, sizeof e);
    uint32_t t = 11; memcpy(e, &t, 4); strcpy((char *)e + 4, "Devcheck device");
    uint16_t v = n; memcpy(e + 260, &v, 2); v = 3; memcpy(e + 262, &v, 2);
    memcpy(e + 280, rd, n);
    return write(fd, e, sizeof e) == sizeof e ? 0 : -1;
}
static int report(int fd, const unsigned char *r, int n) {
    unsigned char e[4102] = { 12 };
    uint16_t v = n; memcpy(e + 4, &v, 2); memcpy(e + 6, r, n);
    return write(fd, e, sizeof e) == sizeof e ? 0 : -1;
}
static void one(const char *what, const unsigned char *rd, int n) {
    double t = now();
    int fd = open("/dev/uhid", O_RDWR | O_NONBLOCK);
    if (fd < 0) { check(0, "uhid opens"); return; }
    int r = make(fd, rd, n);
    unsigned char m[4096];
    for (int k = 0; k < 8 && !r; k++) { memset(m, k * 37, sizeof m); report(fd, m, k * k * 9); }
    uint32_t end = 1; if (write(fd, &end, 4) < 0) {}
    close(fd);
    printf("  %.0f ms\n", (now() - t) * 1000);
    check(now() - t < 1, what);
}
#define PAD 0x05, 0x01, 0x09, 0x05, 0xA1, 0x01
#define BUTTONS 0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02
static void hid(void) {
    static const unsigned char minmax[] = { PAD, BUTTONS, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0xFF, 0x7F, 0x26, 0x01, 0x80, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0xC0 };
    one("an axis whose lowest value is above its highest", minmax, sizeof minmax);
    static const unsigned char wide[] = { PAD, BUTTONS, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x17, 0, 0, 0, 0x80, 0x27, 0xFF, 0xFF, 0xFF, 0x7F, 0x75, 0x20, 0x95, 0x02, 0x81, 0x02,
        0x09, 0x39, 0x17, 0, 0, 0, 0x80, 0x27, 0xFF, 0xFF, 0xFF, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0xC0 };
    one("axes as wide as there are numbers", wide, sizeof wide);
    static const unsigned char none[] = { PAD, 0x05, 0x01, 0x09, 0x30, 0x15, 0x00, 0x25, 0x7F, 0x75, 0x00, 0x97, 0xFF, 0xFF, 0xFF, 0xFF, 0x81, 0x02, 0xC0 };
    one("four billion fields of no bits", none, sizeof none);
    /* thousands of one-bit fields in every report, for each of the report numbers */
    static unsigned char many[4096]; int n = 0;
    static const unsigned char head[] = { PAD, 0x05, 0x09, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x96, 0x00, 0x7F };
    memcpy(many, head, sizeof head); n = sizeof head;
    for (int id = 1; id < 256 && n + 8 < 4096; id++) { unsigned char k[] = { 0x85, (unsigned char)id, 0x09, 0x01, 0x81, 0x02 }; memcpy(many + n, k, sizeof k); n += sizeof k; }
    many[n++] = 0xC0;
    one("eight million fields", many, n);
    static unsigned char push[4096]; memset(push, 0xA4, sizeof push);
    one("nothing but what is to be remembered", push, sizeof push);
    static const unsigned char range[] = { PAD, 0x1B, 0xFF, 0xFF, 0xFF, 0xFF, 0x2B, 0xFF, 0xFF, 0xFF, 0xFF, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0 };
    one("usages at the end of the numbers", range, sizeof range);
    /* one that is right still works */
    static const unsigned char good[] = { PAD, BUTTONS, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, 0xC0 };
    int fd = open("/dev/uhid", O_RDWR | O_NONBLOCK);
    check(make(fd, good, sizeof good) == 0, "a game controller comes");
    char path[64]; int ev = -1;
    for (int k = 8; k < 200 && ev < 0; k++) { char name[64] = ""; snprintf(path, sizeof path, "/dev/input/event%d", k); int f = open(path, O_RDONLY | O_NONBLOCK); if (f < 0) continue; ioctl(f, REQ(2, 'E', 6, 64), name); if (!strcmp(name, "Devcheck device")) ev = f; else close(f); }
    check(ev >= 0, "and has a device file");
    unsigned char r[] = { 1, 100, 0x9C };
    report(fd, r, 3);
    struct { int64_t s, us; uint16_t type, code; int32_t v; } e; int x = 0, y = 0, key = 0;
    while (ev >= 0 && read(ev, &e, sizeof e) == sizeof e) { if (e.type == 3 && e.code == 0) x = e.v; if (e.type == 3 && e.code == 1) y = e.v; if (e.type == 1) key = e.code; }
    check(x == 100 && y == -100 && key == 0x130, "what it reports is right");
    /* nobody reads what a device file has to tell its maker */
    uint32_t end = 1; int k = 0;
    for (; k < 100; k++) if (write(fd, &end, 4) != 4 || make(fd, good, sizeof good)) break;
    check(k == 100, "it comes and goes a hundred times");
    int waits = 0; unsigned char m[4380]; while (read(fd, m, sizeof m) > 0) waits++;
    check(waits > 0 && waits <= 32, "no more than 32 messages wait");
    close(fd); close(ev);
}

/* ------------------------------------------------------------ usbfs */

/* as in linux/usbdevice_fs.h: the sizes are another program's with 32 bits */
struct ctrl { uint8_t type, req; uint16_t value, index, len; uint32_t ms; void *data; };
struct bulk { uint32_t ep, len, ms; void *data; };
struct urb { uint8_t type, ep; int status; unsigned flags; void *buf; int len, actual, start, packets, errors; unsigned sig; void *ctx; struct { unsigned len, actual, status; } iso[]; };
#define CONTROL REQ(3, 'U', 0, sizeof(struct ctrl))
#define BULK REQ(3, 'U', 2, sizeof(struct bulk))
#define SETIF REQ(2, 'U', 4, 8)
#define SUBMIT REQ(2, 'U', 10, sizeof(struct urb))
#define DISCARD REQ(0, 'U', 11, 0)
#define REAP REQ(1, 'U', 12, sizeof(void *))
#define REAPNOW REQ(1, 'U', 13, sizeof(void *))
#define CLAIM REQ(2, 'U', 15, 4)
#define RELEASE REQ(2, 'U', 16, 4)

/* the longest time in which this program did not run, in milliseconds */
static double gap(double seconds) {
    double end = now() + seconds, last = now(), most = 0;
    while (last < end) { usleep(1000); double t = now(); if (t - last > most) most = t - last; last = t; }
    return most * 1000;
}
static int fails(int r, int e) { if (r < 0 && errno == e) return 1; printf("  %d, errno %d instead of %d\n", r, errno, e); return 0; }
static int control(int fd, int type, int req, int value, int index, void *data, int len) {
    struct ctrl c = { type, req, value, index, len, 2000, data };
    return ioctl(fd, CONTROL, &c);
}
static int bulk(int fd, int ep, void *data, int len, int ms) { struct bulk b = { ep, len, ms, data }; return ioctl(fd, BULK, &b); }
static int answers(int fd) { unsigned char d[18] = { 0 }; return control(fd, 0x80, 6, 0x100, 0, d, 18) == 18 && d[0] == 18 && d[1] == 1; }
static struct urb *reap(int fd) { struct urb *u = 0; return ioctl(fd, REAP, &u) ? 0 : u; }

static void usbfs(const char *reader, const char *mouse) {
    int r = open(reader, O_RDONLY), a = open(reader, O_RDWR), b = open(reader, O_RDWR), m = open(mouse, O_RDWR);
    check(r >= 0 && a >= 0 && b >= 0 && m >= 0, "the devices open");
    unsigned zero = 0, one = 1; unsigned char d[8192];
    check(fails(ioctl(r, CLAIM, &zero), EPERM) && fails(control(r, 0x80, 6, 0x100, 0, d, 18), EPERM), "no request without the right to write");
    int n1 = read(r, d, 18), far1 = lseek(r, 1 << 30, SEEK_SET) >= 0, n2 = read(r, d, 18);
    if (n1 != 18 || !far1 || n2) printf("  %d bytes, seek %d, %d bytes\n", n1, far1, n2);
    check(n1 == 18 && d[0] == 18 && far1 && n2 == 0, "but its description can be read");

    /* arguments that are too short lie at the end of the memory there is */
    unsigned char *p = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); mprotect(p + 4096, 4096, PROT_NONE);
    static const int sizes[] = { 0, 1, 2, 3, 5, 7, 9, 11, 15, 17, 23, 25, 43, 45, 55, 57, 259, 263, 4000 };
    int good = 1;
    for (int nr = 0; nr < 40; nr++) for (unsigned i = 0; i < sizeof sizes / sizeof *sizes; i++) {
        int n = sizes[i];
        if (nr == 32 || (n == 0 && (nr == 11 || nr == 20 || nr == 31))) continue;
        memset(p, 0xFF, 4096);
        if (ioctl(a, REQ(3, 'U', nr, n), p + 4096 - n) >= 0 || errno != ENOTTY) { printf("  request %d with %d bytes: %d\n", nr, n, errno); good = 0; }
    }
    check(good, "requests of a wrong size");
    check(answers(a), "the device answers");
    check(fails(control(a, 0x80, 6, 0x100, 0, (void *)16, 18), EFAULT) && fails(control(a, 0x80, 6, 0x100, 0, d, 8000), EINVAL), "an answer without a place, or one that is too long");
    check(fails(control(a, 0, 5, 77, 0, 0, 0), EINVAL) && answers(a), "nobody gives it another address");
    check(fails(control(a, 0x80, 6, 0x7F00, 0, d, 18), EPIPE) && answers(a), "what it does not know it refuses, and goes on");

    /* who has what */
    check(fails(ioctl(m, CLAIM, &zero), EBUSY) && fails(control(m, 0x81, 6, 0x2200, 0, d, 64), EBUSY) && fails(control(m, 0x02, 1, 0, 0x81, 0, 0), EBUSY)
        && fails(bulk(m, 0x81, d, 8, 50), EBUSY) && fails(control(m, 0, 9, 0, 0, 0, 0), EBUSY), "the mouse belongs to its driver");
    unsigned far = 257;
    check(ioctl(a, CLAIM, &zero) == 0 && fails(ioctl(b, CLAIM, &zero), EBUSY) && fails(ioctl(b, RELEASE, &zero), EINVAL) && fails(ioctl(a, CLAIM, &far), EINVAL) && ioctl(a, CLAIM, &one) < 0, "an interface has one owner");
    check(fails(bulk(b, 0x82, d, 64, 50), EBUSY) && fails(control(b, 0x02, 1, 0, 0x82, 0, 0), EBUSY) && fails(control(b, 0, 9, 1, 0, 0, 0), EBUSY), "and nobody else uses it");
    check(fails(bulk(a, 0x8F, d, 64, 50), ENOENT) && fails(bulk(a, 0x00, d, 64, 50), ENOENT), "endpoints that are not there");
    unsigned alt[2] = { 0, 9 };
    check(ioctl(a, SETIF, alt) < 0 && answers(a), "a setting that is not there");

    /* one transfer after the other, and nobody else waits */
    unsigned char ask[10] = { 0x65, 0, 0, 0, 0, 0, 7 };
    memset(d, 0, 64);
    check(bulk(a, 0x03, ask, 10, 1000) == 10 && bulk(a, 0x82, d, 64, 1000) == 10 && d[0] == 0x81 && d[6] == 7, "a question to the reader and its answer");
    fflush(stdout);
    pid_t c = fork();
    if (!c) { double g = gap(1.2); printf("  the longest pause of another program: %.1f ms\n", g); fflush(stdout); _exit(g > 150); }
    double t = now(); int st = 0;
    int late = fails(bulk(a, 0x82, d, 64, 1500), ETIMEDOUT); t = now() - t;
    waitpid(c, &st, 0);
    check(late && t > 1.4 && t < 2.5, "an answer that does not come is waited for as long as asked");
    check(st == 0, "and the others go on meanwhile");
    c = fork();
    if (!c) { bulk(a, 0x82, d, 64, 0); _exit(0); }
    usleep(300000); t = now(); kill(c, SIGKILL); waitpid(c, &st, 0);
    check(WIFSIGNALED(st) && now() - t < 1, "a program that waits for ever can be ended");

    /* requests on their way */
    static struct urb u[64]; static unsigned char buf[64][4096]; struct urb *got;
    u[0] = (struct urb){ .type = 3, .ep = 0x82, .buf = buf[0], .len = 64 };
    check(ioctl(a, SUBMIT, &u[0]) == 0 && ({ got = 0; ioctl(a, REAPNOW, &got); }) < 0 && errno == EAGAIN, "a request waits");
    check(bulk(a, 0x03, ask, 10, 1000) == 10 && reap(a) == &u[0] && u[0].status == 0 && u[0].actual == 10 && buf[0][0] == 0x81, "and is answered");
    check(ioctl(a, SUBMIT, &u[0]) == 0 && ioctl(a, DISCARD, &u[0]) == 0 && fails(ioctl(a, DISCARD, &u[0]), EINVAL) && reap(a) == &u[0] && u[0].status == -ENOENT, "one is taken back");
    check(fails(ioctl(a, DISCARD, 0), EINVAL), "one that never was is not");
    good = 1;
    for (int i = 0; i < 24; i++) {
        unsigned char s[8] = { 0x80, 6, 0, i % 5 == 3 ? 0x7F : 1, 0, 0, 18, 0 };
        memset(buf[i], 0, 64); memcpy(buf[i], s, 8);
        u[i] = (struct urb){ .type = 2, .buf = buf[i], .len = 26 };
        if (ioctl(a, SUBMIT, &u[i])) { printf("  %d: errno %d\n", i, errno); good = 0; }
    }
    for (int i = 0; i < 24; i++) {
        got = reap(a);
        if (got != &u[i] || got->status != (i % 5 == 3 ? -EPIPE : 0) || (i % 5 != 3 && (got->actual != 18 || buf[i][8] != 18 || buf[i][9] != 1))) { printf("  %d: %ld, status %d, %d bytes\n", i, got ? (long)(got - u) : -1L, got ? got->status : 0, got ? got->actual : 0); good = 0; }
    }
    check(good, "24 control requests at once, some refused by the device");
    unsigned char s[8] = { 0x80, 6, 0, 1, 0, 0, 64, 0 }; memcpy(buf[0], s, 8);
    u[0] = (struct urb){ .type = 2, .buf = buf[0], .len = 26 }; check(fails(ioctl(a, SUBMIT, &u[0]), EINVAL), "a control request longer than its memory");
    u[0].len = 4; check(fails(ioctl(a, SUBMIT, &u[0]), EINVAL), "and one without a request");
    u[0] = (struct urb){ .type = 3, .ep = 0x82, .buf = buf[0], .len = -1 }; check(fails(ioctl(a, SUBMIT, &u[0]), EINVAL), "four billion bytes");
    static unsigned char room[sizeof(struct urb) + 130 * 12]; struct urb *iso = (void *)room;
    *iso = (struct urb){ .type = 0, .ep = 0x82, .buf = buf[0], .len = 64 };
    static const int counts[] = { 1, 0, 129, -1 }; good = 1;
    for (int i = 0; i < 4; i++) { iso->packets = counts[i]; good &= fails(ioctl(a, SUBMIT, iso), EINVAL); }
    check(good, "packets where there are none");

    /* memory has an end */
    struct urb *many = calloc(6000, sizeof *many); int n = 0;
    for (; n < 6000; n++) { many[n] = (struct urb){ .type = 3, .ep = 0x82, .buf = buf[0], .len = 4096 }; if (ioctl(a, SUBMIT, &many[n])) break; }
    printf("  %d requests\n", n);
    check(n > 100 && n < 6000 && errno == ENOMEM, "not more requests than there may be");
    close(a);
    check(ioctl(b, CLAIM, &zero) == 0 && bulk(b, 0x03, ask, 10, 1000) == 10 && bulk(b, 0x82, d, 64, 1000) == 10 && d[0] == 0x81, "what was closed is free again, and the reader works");
    check(ioctl(b, RELEASE, &zero) == 0 && answers(b) && answers(m), "both still answer");
    close(b); close(r); close(m);
}

int main(int c, char **v) {
    setvbuf(stdout, 0, _IOLBF, 0);
    alarm(60);
    const char *w = c > 1 ? v[1] : "";
    if (!strcmp(w, "sound")) sound();
    else if (!strcmp(w, "hid")) hid();
    else if (!strcmp(w, "usbfs") && c > 3) usbfs(v[2], v[3]);
    else if (!strcmp(w, "gaps") && c > 2) { double g = gap(atof(v[2])); printf("longest pause: %.1f ms\n", g); return 0; }
    else { fprintf(stderr, "usage: devcheck sound | hid | usbfs READER MOUSE | gaps SECONDS\n"); return 2; }
    printf("DEVCHECK-%s %s\n", bad ? "FAILED" : "OK", w);
    return bad;
}
