/* /dev/hidrawN (kernel/src/drivers/hidraw.rs) with tests/qemu/devices/dev-testhid.c, and devices made through /dev/uhid.
 *   hidraw check   everything; hidraw read N SECONDS   print what /dev/hidrawN says, then why it ended
 * Each check prints one line; the last is HIDRAW-OK or HIDRAW-FAILED. */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int bad;
static void check(int ok, const char *what) { printf("%s: %s\n", what, ok ? "ok" : "FAILED"); if (!ok) { printf("  (errno %d %s)\n", errno, strerror(errno)); bad = 1; } }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
#define REQ(dir, type, nr, size) ((unsigned long)(dir) << 30 | (unsigned long)(size) << 16 | (type) << 8 | (nr))
#define DESCSIZE REQ(2, 'H', 1, 4)
#define DESC REQ(2, 'H', 2, 4100)
#define INFO REQ(2, 'H', 3, 8)
#define NAME(n) REQ(2, 'H', 4, n)
#define UNIQ(n) REQ(2, 'H', 8, n)
#define SFEATURE(n) REQ(3, 'H', 6, n)
#define GFEATURE(n) REQ(3, 'H', 7, n)
#define REVOKE REQ(1, 'H', 0xD, 4)

static int slurp(const char *p, char *b, int n) { int f = open(p, O_RDONLY); if (f < 0) return -1; int r = read(f, b, n - 1); close(f); if (r >= 0) b[r] = 0; return r; }
/* the nth device file whose device has this in its description */
static int find(const char *what, int nth, char *path) {
    for (double end = now() + 3; now() < end; usleep(20000)) {
        int seen = 0;
        for (int n = 0; n < 256; n++) {
            char p[96], b[1024]; snprintf(p, sizeof p, "/sys/class/hidraw/hidraw%d/device/uevent", n);
            if (slurp(p, b, sizeof b) > 0 && strstr(b, what) && seen++ == nth) { sprintf(path, "/dev/hidraw%d", n); if (!access(path, F_OK)) return n; }
        }
    }
    return -1;
}
static int ready(int f, int ms) { struct pollfd p = { f, POLLIN, 0 }; return poll(&p, 1, ms) > 0 ? p.revents : 0; }
static int mode(const char *p, int *gid) { struct stat s; if (stat(p, &s)) return -1; *gid = s.st_gid; return s.st_mode & 07777; }
static int echo(int f, int seed) {
    unsigned char out[65] = { 0 }, in[128];
    for (int i = 0; i < 64; i++) out[i + 1] = i * 3 + seed;
    if (write(f, out, 65) != 65 || !(ready(f, 1000) & POLLIN) || read(f, in, sizeof in) != 64) return 0;
    for (int i = 0; i < 64; i++) if (in[i] != (unsigned char)~out[i + 1]) return 0;
    return 1;
}
static long kbytes(void) { char b[4096], *p; return slurp("/proc/meminfo", b, sizeof b) > 0 && (p = strstr(b, "MemFree:")) ? atol(p + 8) : 0; }

/* ------------------------------------------------------------ /dev/uhid */
static int put(int fd, const char *name, const unsigned char *d, int n) {
    static unsigned char e[4376]; memset(e, 0, sizeof e);
    uint32_t ty = 11; memcpy(e, &ty, 4); strcpy((char *)e + 4, name); strcpy((char *)e + 196, "S-77");
    uint16_t v[2] = { (uint16_t)n, 5 }; memcpy(e + 260, v, 4); uint32_t id[2] = { 0x1234, 0x5678 }; memcpy(e + 264, id, 8); memcpy(e + 280, d, n);
    return write(fd, e, sizeof e) == sizeof e;
}
static int event(int fd, uint32_t want, unsigned char *e) { for (double end = now() + 2; now() < end;) { struct pollfd p = { fd, POLLIN, 0 }; poll(&p, 1, 100); uint32_t t; if (read(fd, e, 4380) >= 4 && (memcpy(&t, e, 4), t == want)) return 1; } return 0; }

static void made(void) {
    static const unsigned char pad[] = { 0x05, 1, 0x09, 5, 0xA1, 1, 0x05, 9, 0x19, 1, 0x29, 8, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8, 0x81, 2, 0x05, 1, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7F, 0x75, 8, 0x95, 2, 0x81, 2, 0xC0 };
    static const unsigned char kbd[] = { 0x05, 1, 0x09, 6, 0xA1, 1, 0x05, 7, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8, 0x81, 2, 0x19, 0, 0x29, 0x65, 0x25, 0x65, 0x75, 8, 0x95, 6, 0x81, 0, 0xC0 };
    /* a security key that is a keyboard too */
    static unsigned char both[sizeof kbd + 24]; memcpy(both, kbd, sizeof kbd);
    static const unsigned char key[] = { 0x06, 0xD0, 0xF1, 0x09, 1, 0xA1, 1, 0x85, 9, 0x09, 0x20, 0x75, 8, 0x95, 8, 0x81, 2, 0xC0 }; memcpy(both + sizeof kbd, key, sizeof key);
    static unsigned char e[4380];
    char p[64], q[64], r[64]; int g = -1;
    int u = open("/dev/uhid", O_RDWR | O_NONBLOCK), v = open("/dev/uhid", O_RDWR | O_NONBLOCK), w = open("/dev/uhid", O_RDWR | O_NONBLOCK);
    check(put(u, "A pad", pad, sizeof pad) && find("HID_NAME=A pad\n", 0, p) >= 0 && mode(p, &g) == 0660 && g == 120, "a game controller is for whoever sits there");
    check(put(v, "A board", kbd, sizeof kbd) && find("HID_NAME=A board\n", 0, q) >= 0 && mode(q, &g) == 0600 && g == 0, "a keyboard is not");
    check(put(w, "A key", both, sizeof both) && find("HID_NAME=A key\n", 0, r) >= 0 && mode(r, &g) == 0600, "nor what is both");
    close(v); close(w); usleep(200000);
    check(access(q, F_OK) && access(r, F_OK), "their files go with them");
    int f = open(p, O_RDWR | O_NONBLOCK);
    char t[64]; check(ioctl(f, NAME(64), t) == 6 && !strcmp(t, "A pad") && ioctl(f, UNIQ(3), t) == 3 && !memcmp(t, "S-7", 3), "name, and a serial number cut to the room there is");
    unsigned char in[9] = { 12, 0, 0, 0, 3, 0, 1, 5, 6 }; write(u, in, 9);
    unsigned char b[64]; check(ready(f, 1000) == POLLIN && read(f, b, 2) == 2 && b[0] == 1 && b[1] == 5 && read(f, b, 64) == -1 && errno == EAGAIN, "a report, cut to the room there is");
    unsigned char o[3] = { 7, 8, 9 };
    check(write(f, o, 3) == 3 && event(u, 6, e) && !memcmp(e + 4, o, 3) && e[4100] == 3 && e[4102] == 1, "what is written reaches the program behind the device");
    pid_t c = fork();
    if (!c) { /* it answers one question for a report, and one that says it arrived */
        if (event(u, 9, e) && e[8] == 5 && e[9] == 0) { unsigned char a[16] = { 10 }; memcpy(a + 4, e + 4, 4); a[10] = 4; memcpy(a + 12, "\5abc", 4); write(u, a, 16); }
        if (event(u, 13, e) && e[8] == 5 && e[9] == 0 && e[10] == 3 && e[13] == 'x') { unsigned char a[12] = { 14 }; memcpy(a + 4, e + 4, 4); write(u, a, 10); }
        _exit(0);
    }
    b[0] = 5; int n = ioctl(f, GFEATURE(64), b);
    check(n == 4 && !memcmp(b, "\5abc", 4), "a question for a report is answered");
    check(ioctl(f, SFEATURE(3), "\5xy") == 3, "a report that has to arrive does");
    waitpid(c, 0, 0);
    /* nobody answers, and then there is nobody */
    c = fork();
    if (!c) { usleep(300000); uint32_t d = 1; write(u, &d, 4); _exit(0); }
    double t0 = now(); b[0] = 5;
    check(ioctl(f, GFEATURE(64), b) == -1 && now() - t0 < 2, "a device that goes ends the question");
    waitpid(c, 0, 0);
    check(ready(f, 1000) & POLLHUP && read(f, b, 64) == -1 && errno == EIO && write(f, o, 3) == -1 && errno == ENODEV, "and whoever has it open is told");
    close(f); close(u);
}

/* ------------------------------------------------------------ with programs that drive it themselves */
struct ctl { uint8_t type, req; uint16_t value, index, len; uint32_t ms; void *data; };
struct bulk { unsigned ep, len, ms; void *data; };
struct sub { int ifno, code; void *data; };
static int sub(int f, int i, int code) { struct sub s = { i, code, 0 }; return ioctl(f, REQ(3, 'U', 18, sizeof s), &s); }
static int driver(int f, int i, char *name) { struct { unsigned i; char n[256]; } d = { .i = i }; int r = ioctl(f, REQ(1, 'U', 8, sizeof d), &d); strcpy(name, d.n); return r; }
static void usbfs(void) {
    char p[96] = "", b[64], q[64]; int bus = 0, num = 0;
    DIR *d = opendir("/sys/bus/usb/devices");
    for (struct dirent *e; (e = readdir(d));) {
        snprintf(p, sizeof p, "/sys/bus/usb/devices/%.40s/idVendor", e->d_name);
        if (slurp(p, b, sizeof b) < 0 || strcmp(b, "1209\n")) continue;
        snprintf(p, sizeof p, "/sys/bus/usb/devices/%.40s/busnum", e->d_name); slurp(p, b, sizeof b); bus = atoi(b);
        snprintf(p, sizeof p, "/sys/bus/usb/devices/%.40s/devnum", e->d_name); slurp(p, b, sizeof b); num = atoi(b);
    }
    closedir(d);
    snprintf(p, sizeof p, "/dev/bus/usb/%03d/%03d", bus, num);
    int f = open(p, O_RDWR), zero = 0; char n[256];
    check(f >= 0 && driver(f, 0, n) == 0 && !strcmp(n, "usbhid"), "whose the interface is");
    check(ioctl(f, REQ(2, 'U', 15, 4), &zero) == -1 && errno == EBUSY, "it is taken");
    find("HID_ID=0003:00001209:00000001", 0, q);
    int h = open(q, O_RDWR);
    check(sub(f, 0, 22) == 0 && ready(h, 1000) & POLLHUP && driver(f, 0, n) == -1 && errno == ENODATA, "it is given away");
    close(h); usleep(100000);
    check(access(q, F_OK) == -1, "its file is gone");
    static unsigned char out[64], in[64]; memset(out, 0x5A, 64);
    struct bulk o = { 1, 64, 1000, out }, i = { 0x81, 64, 1000, in };
    check(ioctl(f, REQ(2, 'U', 15, 4), &zero) == 0 && ioctl(f, REQ(3, 'U', 2, sizeof o), &o) == 64 && ioctl(f, REQ(3, 'U', 2, sizeof i), &i) == 64 && in[5] == 0xA5, "the program drives it");
    check(sub(f, 0, 23) == -1 && errno == EBUSY, "it is not taken away from the program");
    check(ioctl(f, REQ(2, 'U', 16, 4), &zero) == 0 && sub(f, 0, 23) == 1, "it is given back");
    find("HID_ID=0003:00001209:00000001", 1, q); /* (the second now: the other interface has the lower number) */
    h = open(q, O_RDWR); check(h >= 0 && echo(h, 77), "and works as before"); close(h);
    struct { unsigned i, flags; char n[256]; } dc = { 0, 2, "usbhid" };
    int no = ioctl(f, REQ(2, 'U', 27, sizeof dc), &dc) == -1 && errno == EBUSY; strcpy(dc.n, "usbfs");
    check(no && ioctl(f, REQ(2, 'U', 27, sizeof dc), &dc) == 0 && ioctl(f, REQ(2, 'U', 16, 4), &zero) == 0 && sub(f, 0, 23) == 1, "both in one request, if it is not this driver");
    check(sub(f, 7, 23) == -1 && sub(f, 7, 22) == -1, "interfaces that are not there");
    long before = 0; int good = 1;
    for (int k = 0; k < 220; k++) { if (k == 20) { usleep(300000); before = kbytes(); } good &= sub(f, 0, 22) == 0 && sub(f, 0, 23) == 1; }
    usleep(300000); long lost = before - kbytes();
    printf("  %ld KiB less\n", lost);
    check(good && lost < 1024, "two hundred times, and no memory is lost");
    close(f);
}

static void all(void) {
    char p[64], q[64], b[4200]; int g = -1;
    int n = find("HID_ID=0003:00001209:00000001", 0, p), m = find("HID_ID=0003:00001209:00000001", 1, q);
    check(n >= 0 && m >= 0, "each interface has a file");
    check(mode(p, &g) == 0660 && g == 120, "a security key is for whoever sits there");
    check(mode(q, &g) == 0600 && g == 0, "what nobody knows is root's");
    int f = open(p, O_RDWR), o = open(q, O_RDWR);
    struct { uint32_t n; unsigned char v[4096]; } d = { 0 };
    uint32_t size = 0; char s[96]; snprintf(s, sizeof s, "/sys/class/hidraw/hidraw%d/device/report_descriptor", n);
    int len = slurp(s, b, sizeof b);
    check(ioctl(f, DESCSIZE, &size) == 0 && size == 34 && (d.n = size, ioctl(f, DESC, &d) == 0) && len == 34 && !memcmp(b, d.v, 34) && d.v[1] == 0xD0 && d.v[2] == 0xF1, "its description");
    d.n = 5000; check(ioctl(f, DESC, &d) == -1 && errno == EINVAL && ioctl(f, REQ(2, 'H', 2, 8), &d) == -1 && ioctl(f, REQ(2, 'X', 2, 4100), &d) == -1, "requests of a wrong size");
    struct { uint32_t bus; uint16_t v, p; } info; check(ioctl(f, INFO, &info) == 0 && info.bus == 3 && info.v == 0x1209 && info.p == 1, "bus, maker and number");
    check(ioctl(f, NAME(256), b) == 17 && !strcmp(b, "FreeTNU Test Key") && ioctl(f, UNIQ(64), b) > 6 && !strncmp(b, "K-0001", 6), "name and serial number");
    int ok = 1; for (int i = 0; i < 100; i++) ok &= echo(f, i);
    check(ok, "a hundred questions and answers");
    fcntl(f, F_SETFL, O_NONBLOCK);
    check(read(f, b, 64) == -1 && errno == EAGAIN && ready(f, 0) == 0, "nothing more to read");
    check(write(f, b, 1) == -1 && errno == EINVAL && write(f, b, 0) <= 0, "a report without anything in it");
    /* two who read, and one who reads nothing */
    int f2 = open(p, O_RDONLY | O_NONBLOCK), f3 = open(p, O_RDONLY | O_NONBLOCK);
    ok = 1; for (int i = 0; i < 80; i++) ok &= echo(f, i) && read(f2, b, 64) == 64;
    int kept = 0; while (read(f3, b, 64) == 64) kept++;
    check(ok && kept == 64, "every reader gets every report, one that sleeps the first 64");
    check(ioctl(f2, REVOKE, 0) == 0 && ready(f2, 100) & POLLHUP && read(f2, b, 64) == -1 && errno == ENODEV && echo(f, 3), "one is shut out, the others are not");
    close(f2); close(f3);
    /* the other interface: numbers, and no endpoint for what goes out */
    unsigned char w[9] = { 3, 1, 2, 3, 4, 5, 6, 7, 8 };
    check(write(o, w, 9) == 9 && ready(o, 1000) & POLLIN && read(o, b, 64) == 9 && b[0] == 2 && !memcmp(b + 1, w + 1, 8), "a numbered report, by a request");
    unsigned char ft[17] = { 4 }, fg[17] = { 4 }; for (int i = 1; i < 17; i++) ft[i] = i * 7;
    check(ioctl(o, SFEATURE(17), ft) == 17 && ioctl(o, GFEATURE(17), fg) == 17 && !memcmp(ft, fg, 17), "a feature keeps what it is given");
    fg[0] = 99; check(ioctl(o, GFEATURE(17), fg) == -1 && errno == EPIPE && ioctl(o, SFEATURE(1), fg) == -1 && ioctl(o, GFEATURE(0), fg) == -1, "reports it does not have");
    check(ioctl(o, GFEATURE(17), 0) == -1 && errno == EFAULT && ioctl(o, SFEATURE(17), (void *)0xffff800000000000) == -1 && ioctl(f, DESC, 1) == -1, "addresses that are not ours");
    close(o); close(f);
}

int main(int c, char **v) {
    setvbuf(stdout, 0, _IOLBF, 0);
    alarm(60);
    if (c > 3 && !strcmp(v[1], "read")) {
        char p[64]; snprintf(p, sizeof p, "/dev/hidraw%s", v[2]); unsigned char b[64];
        int f = open(p, O_RDONLY); if (f < 0) { perror(p); return 1; }
        printf("open\n");
        for (double end = now() + atof(v[3]); now() < end;) {
            int r = ready(f, 100); if (!r) continue;
            int n = read(f, b, sizeof b); if (n < 0) { printf("ended: %s\n", strerror(errno)); return 0; }
            printf("report"); for (int i = 0; i < n; i++) printf(" %02x", b[i]); printf("\n");
        }
        printf("time is over\n");
        return 0;
    }
    all(); usbfs(); made();
    printf("HIDRAW-%s\n", bad ? "FAILED" : "OK");
    return bad;
}
