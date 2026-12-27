// The display passes from the login screen to the desktop of the user while
// the login screen still runs (tests/qemu/handover.txt): tnu-logind opens the
// card for both, and takes it back from the first. This program is the D-Bus
// daemon that tnu-logind talks to, and both compositors. As root, with no D-Bus.
#define _GNU_SOURCE
#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define SOCK "/run/dbus/system_bus_socket"
#define SESSION "/org/freedesktop/login1/session/c1"
#define SESSION_IF "org.freedesktop.login1.Session"
#define PTR(p) ((uint64_t)(uintptr_t)(p))
static int bad, all;
#define CHECK(x) do { all++; if (!(x)) { int e_ = errno; bad++; printf("handover: line %d: %s (errno %d)\n", __LINE__, #x, e_); } } while (0)
#define FAILS(x, e) do { errno = 0; long r_ = (long)(x); CHECK(r_ == -1 && errno == (e)); } while (0)

static int bus;
static uint32_t serial;

struct buf { uint8_t b[4096]; uint32_t n; };
static void pad(struct buf *w, uint32_t a) { while (w->n % a) w->b[w->n++] = 0; }
static void u32(struct buf *w, uint32_t v) { pad(w, 4); memcpy(w->b + w->n, &v, 4); w->n += 4; }
static void str(struct buf *w, const char *s) { uint32_t n = strlen(s); u32(w, n); memcpy(w->b + w->n, s, n + 1); w->n += n + 1; }
static void sig(struct buf *w, const char *s) { uint8_t n = strlen(s); w->b[w->n++] = n; memcpy(w->b + w->n, s, n + 1); w->n += n + 1; }
static void field(struct buf *w, uint8_t code, const char *type, const char *s, uint32_t v)
{
    pad(w, 8); w->b[w->n++] = code; sig(w, type);
    if (*type == 'u') u32(w, v); else if (*type == 'g') sig(w, s); else str(w, s);
}
static uint32_t send_msg(uint8_t kind, const char *from, const char *path, const char *iface, const char *member, uint32_t reply_to, const char *types, struct buf *body)
{
    struct buf w = { .n = 0 };
    w.b[0] = 'l'; w.b[1] = kind; w.b[2] = 0; w.b[3] = 1; w.n = 4;
    u32(&w, body ? body->n : 0); u32(&w, ++serial); u32(&w, 0);
    uint32_t start = w.n;
    if (path) field(&w, 1, "o", path, 0);
    if (iface) field(&w, 2, "s", iface, 0);
    if (member) field(&w, 3, "s", member, 0);
    if (reply_to) field(&w, 5, "u", NULL, reply_to);
    field(&w, 7, "s", from, 0);
    if (body) field(&w, 8, "g", types, 0);
    uint32_t n = w.n - start;
    memcpy(w.b + 12, &n, 4);
    pad(&w, 8);
    if (body) { memcpy(w.b + w.n, body->b, body->n); w.n += body->n; }
    if (write(bus, w.b, w.n) != (ssize_t)w.n) { perror("write"); exit(1); }
    return serial;
}

struct msg { uint8_t kind; uint32_t reply_to, serial; char member[64], to[64], body[1024]; uint32_t len; int fd; };
static uint8_t in[65536];
static uint32_t have;
static int passed = -1;
static void next(struct msg *m)
{
    for (;;) {
        uint32_t blen = 0, flen = 0;
        if (have >= 16) { memcpy(&blen, in + 4, 4); memcpy(&flen, in + 12, 4); }
        uint32_t head = (16 + flen + 7) & ~7u, total = head + blen;
        if (have < 16 || have < total) {
            char c[CMSG_SPACE(sizeof(int))];
            struct iovec i = { in + have, sizeof in - have };
            struct msghdr h = { .msg_iov = &i, .msg_iovlen = 1, .msg_control = c, .msg_controllen = sizeof c };
            ssize_t n = recvmsg(bus, &h, 0);
            if (n <= 0) { puts("handover: tnu-logind does not answer"); exit(1); }
            struct cmsghdr *f = CMSG_FIRSTHDR(&h);
            if (f) memcpy(&passed, CMSG_DATA(f), sizeof passed);
            have += n;
            continue;
        }
        memset(m, 0, sizeof *m);
        m->kind = in[1]; memcpy(&m->serial, in + 8, 4);
        for (uint32_t p = 16; p < 16 + flen; ) {
            p = (p + 7) & ~7u;
            uint8_t code = in[p], t = in[p + 2];
            p += 4;
            if (t == 'g') { p += in[p] + 2; continue; }
            uint32_t v;
            p = (p + 3) & ~3u; memcpy(&v, in + p, 4); p += 4;
            if (t == 'u') { if (code == 5) m->reply_to = v; continue; }
            if (code == 3) snprintf(m->member, sizeof m->member, "%s", in + p);
            if (code == 6) snprintf(m->to, sizeof m->to, "%s", in + p);
            p += v + 1;
        }
        m->len = blen < sizeof m->body ? blen : sizeof m->body;
        memcpy(m->body, in + head, m->len);
        m->fd = passed; passed = -1;
        memmove(in, in + total, have - total);
        have -= total;
        return;
    }
}
/* looks around while tnu-logind has asked something and waits */
static void (*meanwhile)(void);
/* a call from the compositor `from`; signals that come before the answer go to `*s` */
static struct msg call(const char *from, const char *member, const char *types, struct buf *body, struct msg *s)
{
    uint32_t id = send_msg(1, from, SESSION, SESSION_IF, member, 0, types, body);
    struct msg m;
    if (s) memset(s, 0, sizeof *s);
    for (;;) {
        next(&m);
        if (m.reply_to == id) return m;
        if (strcmp(m.member, "GetConnectionUnixUser") == 0) {   // ":1.1" is user 1001, ...
            struct buf b = { .n = 0 };
            if (meanwhile) meanwhile();
            u32(&b, 1000 + m.body[7] - '0');
            send_msg(2, "org.freedesktop.DBus", NULL, NULL, NULL, m.serial, "u", &b);
            continue;
        }
        if (m.kind == 4 && s) *s = m;
    }
}
static struct msg control(const char *from, struct msg *s) { struct buf b = { .n = 0 }; u32(&b, 0); return call(from, "TakeControl", "b", &b, s); }
static struct msg device(const char *from, const char *member, uint32_t maj, uint32_t min) { struct buf b = { .n = 0 }; u32(&b, maj); u32(&b, min); return call(from, member, "uu", &b, NULL); }

struct screen { uint32_t crtc, conn, fb, w, h; struct drm_mode_modeinfo mode; };
static int prepare(int fd, struct screen *s)
{
    uint32_t crtc[8], conn[8];
    struct drm_mode_modeinfo m[64];
    struct drm_mode_card_res r = { .crtc_id_ptr = PTR(crtc), .connector_id_ptr = PTR(conn), .count_crtcs = 8, .count_connectors = 8 };
    if (ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r) < 0) return -1;
    struct drm_mode_get_connector c = { .connector_id = conn[0], .modes_ptr = PTR(m), .count_modes = 64 };
    if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c) < 0 || c.count_modes == 0) return -1;
    *s = (struct screen){ .crtc = crtc[0], .conn = conn[0], .mode = m[0], .w = m[0].hdisplay, .h = m[0].vdisplay };
    struct drm_mode_create_dumb d = { .width = s->w, .height = s->h, .bpp = 32 };
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &d) < 0) return -1;
    struct drm_mode_fb_cmd f = { .width = s->w, .height = s->h, .pitch = d.pitch, .bpp = 32, .depth = 24, .handle = d.handle };
    if (ioctl(fd, DRM_IOCTL_MODE_ADDFB, &f) < 0) return -1;
    s->fb = f.fb_id;
    return 0;
}
static int show(int fd, struct screen *s)
{
    struct drm_mode_crtc c = { .set_connectors_ptr = PTR(&s->conn), .count_connectors = 1, .crtc_id = s->crtc, .fb_id = s->fb, .mode_valid = 1, .mode = s->mode };
    return ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &c);
}
static uint32_t shown(int fd, struct screen *s) { struct drm_mode_crtc c = { .crtc_id = s->crtc }; return ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &c) < 0 ? 0 : c.fb_id; }

/* a program that is no compositor of a session, in the group video: does it get
 * the display by opening the card at the right moment? */
static int grab(void)
{
    struct screen x;
    int f = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    int r = f >= 0 && prepare(f, &x) == 0 && show(f, &x) == 0;
    close(f);
    return r;
}
static struct screen g;
static int greeter;
/* the greeter has the display until its successor is known */
static void still(void) { CHECK(!grab()); CHECK(show(greeter, &g) == 0); }

/* may a user who is in no group open the card itself? KWin does, beside TakeDevice */
static int may_open(uid_t uid)
{
    int st;
    pid_t p = fork();
    if (p == 0) {
        if (setgroups(0, NULL) || setgid(uid) || setuid(uid)) _exit(2);
        int f = open("/dev/dri/card0", O_RDWR);
        _exit(f >= 0 ? 0 : errno == EACCES ? 1 : 2);
    }
    waitpid(p, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) < 2 ? !WEXITSTATUS(st) : -1;
}

static void talk(void)
{
    char l[256], *p = l;
    // the greeting, a line at a time: AUTH, NEGOTIATE_UNIX_FD, BEGIN
    for (;;) {
        if (read(bus, p, 1) != 1) { puts("handover: tnu-logind does not connect"); exit(1); }
        if (*p != '\n') { if (p < l + sizeof l - 2) p++; continue; }
        *p = 0;
        const char *a = strstr(l + (l[0] == 0), "AUTH") ? "OK 0\r\n" : strstr(l, "NEGOTIATE") ? "AGREE_UNIX_FD\r\n" : NULL;
        p = l;
        if (a == NULL) break;
        write(bus, a, strlen(a));
    }
    struct msg m;
    for (;;) {
        next(&m);
        struct buf b = { .n = 0 };
        if (strcmp(m.member, "Hello") == 0) { str(&b, ":1.0"); send_msg(2, "org.freedesktop.DBus", NULL, NULL, NULL, m.serial, "s", &b); }
        else if (strcmp(m.member, "RequestName") == 0) { u32(&b, 1); send_msg(2, "org.freedesktop.DBus", NULL, NULL, NULL, m.serial, "u", &b); }
        else if (strcmp(m.member, "AddMatch") == 0) { send_msg(2, "org.freedesktop.DBus", NULL, NULL, NULL, m.serial, "", NULL); return; }
    }
}

int main(void)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    mkdir("/run/dbus", 0755);
    unlink(SOCK);
    struct sockaddr_un a = { .sun_family = AF_UNIX, .sun_path = SOCK };
    int l = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (bind(l, (void *)&a, sizeof a) || listen(l, 1)) { perror(SOCK); return 1; }
    pid_t p = fork();
    if (p == 0) { execl("/usr/libexec/tnu-logind", "tnu-logind", NULL); _exit(127); }
    bus = accept4(l, NULL, NULL, SOCK_CLOEXEC);
    talk();

    // the greeter
    struct screen u = { 0 }, v = { 0 };
    CHECK(may_open(1001) == 0);
    struct msg s, m = control(":1.1", &s);
    CHECK(m.kind == 2);
    CHECK(may_open(1001) == 1 && may_open(1002) == 0);
    m = device(":1.1", "TakeDevice", 226, 0);
    greeter = m.fd;
    CHECK(m.kind == 2 && greeter >= 0);
    CHECK(prepare(greeter, &g) == 0 && show(greeter, &g) == 0 && shown(greeter, &g) == g.fb);
    m = device(":1.2", "TakeDevice", 226, 0);
    CHECK(m.kind == 3 && m.fd < 0);                 // it has no control

    // the user's compositor, while the greeter still has its picture up
    meanwhile = still;
    m = control(":1.2", &s);
    meanwhile = NULL;
    CHECK(m.kind == 2);
    CHECK(may_open(1001) == 0 && may_open(1002) == 1);
    CHECK(!grab());                                 // it waits for the one in control
    uint32_t dev[2]; memcpy(dev, s.body, sizeof dev);
    CHECK(strcmp(s.member, "PauseDevice") == 0 && strcmp(s.to, ":1.1") == 0 && dev[0] == 226 && dev[1] == 0 && strcmp(s.body + 12, "gone") == 0);
    FAILS(show(greeter, &g), EACCES);
    m = device(":1.2", "TakeDevice", 226, 0);
    int user = m.fd;
    CHECK(m.kind == 2 && user >= 0 && user != greeter && !grab());
    CHECK(prepare(user, &u) == 0 && show(user, &u) == 0 && shown(user, &u) == u.fb);
    FAILS(show(greeter, &g), EACCES);
    close(greeter);
    CHECK(shown(user, &u) == u.fb && show(user, &u) == 0);

    // asked for once more: the display goes to the new descriptor
    m = device(":1.2", "TakeDevice", 226, 0);
    CHECK(m.kind == 2 && m.fd >= 0 && prepare(m.fd, &v) == 0 && show(m.fd, &v) == 0);
    FAILS(show(user, &u), EACCES);
    close(user); user = m.fd; u = v;

    // given back and taken once more, as after a restart of the compositor
    m = device(":1.1", "ReleaseDevice", 226, 0);
    CHECK(m.kind == 2 && show(user, &u) == 0);      // not that one's to give back
    m = device(":1.2", "ReleaseDevice", 226, 0);
    CHECK(m.kind == 2);
    FAILS(show(user, &u), EACCES);
    m = device(":1.2", "TakeDevice", 226, 0);
    CHECK(m.kind == 2 && m.fd >= 0 && prepare(m.fd, &v) == 0 && show(m.fd, &v) == 0);
    int again = m.fd;
    // it leaves the bus without a word, and the next greeter comes
    struct buf b = { .n = 0 };
    str(&b, ":1.2"); str(&b, ":1.2"); str(&b, "");
    send_msg(4, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged", 0, "sss", &b);
    m = control(":1.3", &s);
    CHECK(m.kind == 2 && s.member[0] == 0);
    CHECK(may_open(1002) == 0 && may_open(1003) == 1);
    FAILS(show(again, &v), EACCES);
    m = device(":1.3", "TakeDevice", 226, 0);
    CHECK(m.kind == 2 && m.fd >= 0 && prepare(m.fd, &g) == 0 && show(m.fd, &g) == 0);
    // one that takes control and goes without asking for the card leaves it free
    m = control(":1.4", &s);
    CHECK(m.kind == 2 && strcmp(s.to, ":1.3") == 0 && !grab());
    m = control(":1.5", &s);
    CHECK(m.kind == 2 && s.member[0] == 0 && !grab());
    m = call(":1.5", "ReleaseControl", "", NULL, NULL);
    CHECK(m.kind == 2 && grab());
    m = control(":1.3", &s);
    CHECK(m.kind == 2 && may_open(1003) == 1);
    m = call(":1.3", "ReleaseControl", "", NULL, NULL);
    CHECK(m.kind == 2 && may_open(1003) == 0);
    struct stat t;
    CHECK(stat("/dev/dri/card0", &t) == 0 && (t.st_mode & 07777) == 0660 && t.st_uid == 0 && t.st_gid == 27);

    kill(p, SIGKILL); waitpid(p, NULL, 0);
    unlink(SOCK);
    if (bad) printf("handover: %d of %d checks FAILED\n", bad, all); else printf("handover: all %d checks passed\n", all);
    return bad != 0;
}
