/* What drivers of sound cards, cameras, input and USB devices do with requests
 * and descriptions that make no sense: they refuse them, and go on working.
 *   devcheck sound | hid | camera | usbfs BUS DEV | block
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

int main(int c, char **v) {
    setvbuf(stdout, 0, _IOLBF, 0);
    alarm(60);
    const char *w = c > 1 ? v[1] : "";
    if (!strcmp(w, "sound")) sound();
    else if (!strcmp(w, "hid")) hid();
    else { fprintf(stderr, "usage: devcheck sound | hid\n"); return 2; }
    printf("DEVCHECK-%s %s\n", bad ? "FAILED" : "OK", w);
    return bad;
}
