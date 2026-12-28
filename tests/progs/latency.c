/* How late things happen: sleeps that end, tasks that are woken, pictures, input. Prints for each kind how often it
 * came too early (never allowed), and by how many microseconds it was late: median, 99 of 100, the worst.
 *   latency [-h HOGS] [-b SLEEPERS] [-d FILE] [-n TIMES] [-r PRIO] [-c CPU] [-L] MODE...
 *     sleep     each call that can wait for a time, with 100 us, 500 us, 1 ms, 6.94 ms
 *     clock     1 ms clock_nanosleep to absolute times, as a program does that draws or plays
 *     ping      futex and pipe, back and forth between two threads (us per round trip)
 *     flip      page flips on /dev/dri/card0: from event to event, and from the event's time to the program
 *     input     from a write to /dev/uinput to the event read
 *     calls     getppid a second, one thread and four
 *     quiet     interrupts a second that the processors took while nothing happened (5 s)
 *     early     only the calls of `sleep` that must not return early, short: the test's part (exit status)
 *   -h  that many programs that compute beside it; -b that many threads asleep in epoll; -d reads this file over and over
 *   -r  the measured threads are SCHED_RR with this priority; -c they stay on this processor; -L what the kernel lock was held for
 * Numbers from an emulated machine only compare with others from the same one.   cc -O2 -static latency.c -lpthread */
#define _GNU_SOURCE
#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <linux/input.h>
#include <linux/uinput.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/sem.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

typedef int64_t ns_t;
static ns_t now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000ll + t.tv_nsec; }
static struct timespec ts(ns_t n) { struct timespec t = { n / 1000000000, n % 1000000000 }; return t; }
static int times = 400, prio, on = -1, failed;

/* ---- results */
static ns_t *res; static int nres;
static void add(ns_t v) { res[nres++] = v; }
static int cmp(const void *a, const void *b) { ns_t x = *(ns_t *)a, y = *(ns_t *)b; return x < y ? -1 : x > y; }
static void say(const char *what, int early_counts) {
    int early = 0; if (!nres) { printf("%-34s nothing\n", what); return; }
    qsort(res, nres, sizeof *res, cmp);
    while (early < nres && res[early] < 0) early++;
    printf("%-34s n %5d  ", what, nres);
    if (early_counts) printf("early %4d (%.0f us)  ", early, early ? -res[0] / 1e3 : 0.0);
    printf("p50 %8.1f  p99 %8.1f  max %8.1f us\n", res[nres / 2] / 1e3, res[nres * 99 / 100] / 1e3, res[nres - 1] / 1e3);
    fflush(stdout);
    if (early_counts && early) failed++;
    nres = 0;
}
static void self(void) {
    /* (musl's own function only says ENOSYS) */
    if (prio) { struct sched_param p = { prio }; if (syscall(SYS_sched_setscheduler, 0, SCHED_RR, &p)) perror("SCHED_RR"); }
    if (on >= 0) { cpu_set_t c; CPU_ZERO(&c); CPU_SET(on, &c); if (sched_setaffinity(0, sizeof c, &c)) perror("affinity"); }
}

/* ---- calls that wait for a time */
static int ep, tfd, tfdp, sem; static timer_t tm; static sigset_t s_none, s_timer;
static uint32_t word;
static long fut(int op, struct timespec *t, unsigned v3) { return syscall(SYS_futex, &word, op, 0, t, 0, v3); }
static void w_nanosleep(ns_t d) { struct timespec t = ts(d); syscall(SYS_nanosleep, &t, 0); }
static void w_clock_rel(ns_t d) { struct timespec t = ts(d); syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, 0, &t, 0); }
static void w_clock_abs(ns_t d) { struct timespec t = ts(now() + d); syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, TIMER_ABSTIME, &t, 0); }
static void w_clock_wall(ns_t d) { struct timespec t; clock_gettime(CLOCK_REALTIME, &t); t = ts(t.tv_sec * 1000000000ll + t.tv_nsec + d); syscall(SYS_clock_nanosleep, CLOCK_REALTIME, TIMER_ABSTIME, &t, 0); }
static void w_poll(ns_t d) { poll(0, 0, d / 1000000); }
static void w_ppoll(ns_t d) { struct timespec t = ts(d); syscall(SYS_ppoll, 0, 0, &t, 0, 8); }
static void w_select(ns_t d) { struct timeval t = { 0, d / 1000 }; select(0, 0, 0, 0, &t); }
static void w_pselect(ns_t d) { struct timespec t = ts(d); syscall(SYS_pselect6, 0L, 0L, 0L, 0L, &t, 0L); }
static void w_epoll(ns_t d) { struct epoll_event e; epoll_wait(ep, &e, 1, d / 1000000); }
static void w_epoll2(ns_t d) { struct epoll_event e; struct timespec t = ts(d); syscall(441, ep, &e, 1, &t, 0, 8); }
static void w_futex(ns_t d) { struct timespec t = ts(d); fut(FUTEX_WAIT_PRIVATE, &t, 0); }
static void w_futex_abs(ns_t d) { struct timespec t = ts(now() + d); fut(FUTEX_WAIT_BITSET_PRIVATE, &t, ~0u); }
static void w_timerfd(ns_t d) { struct itimerspec i = { { 0, 0 }, ts(d) }; uint64_t n; timerfd_settime(tfd, 0, &i, 0); if (read(tfd, &n, 8) != 8) perror("timerfd"); }
static void w_timerfd_epoll(ns_t d) { struct itimerspec i = { { 0, 0 }, ts(d) }; uint64_t n; struct pollfd p = { tfdp, POLLIN, 0 }; timerfd_settime(tfdp, 0, &i, 0); poll(&p, 1, -1); if (read(tfdp, &n, 8) != 8) perror("timerfd"); }
static void w_timer(ns_t d) { struct itimerspec i = { { 0, 0 }, ts(d) }; timer_settime(tm, 0, &i, 0); struct timespec t = { 5, 0 }; if (sigtimedwait(&s_timer, 0, &t) < 0) perror("timer"); }
static void w_sigtimedwait(ns_t d) { struct timespec t = ts(d); sigtimedwait(&s_none, 0, &t); }
static void w_sem(ns_t d) { struct sembuf b = { 0, -1, 0 }; struct timespec t = ts(d); if (semtimedop(sem, &b, 1, &t) == 0) puts("semtimedop took something"); }
static const struct { const char *name; void (*f)(ns_t); int whole_ms; } calls[] = {
    { "nanosleep", w_nanosleep }, { "clock_nanosleep", w_clock_rel }, { "clock_nanosleep absolute", w_clock_abs }, { "clock_nanosleep wall clock", w_clock_wall },
    { "poll", w_poll, 1 }, { "ppoll", w_ppoll }, { "select", w_select }, { "pselect", w_pselect }, { "epoll_wait", w_epoll, 1 }, { "epoll_pwait2", w_epoll2 },
    { "futex", w_futex }, { "futex absolute", w_futex_abs }, { "timerfd read", w_timerfd }, { "timerfd poll", w_timerfd_epoll }, { "timer_create", w_timer },
    { "sigtimedwait", w_sigtimedwait }, { "semtimedop", w_sem },
};
static void prepare(void) {
    sigemptyset(&s_none); sigaddset(&s_none, SIGUSR2); sigemptyset(&s_timer); sigaddset(&s_timer, SIGRTMIN + 3);
    sigprocmask(SIG_BLOCK, &s_none, 0); sigprocmask(SIG_BLOCK, &s_timer, 0);
    ep = epoll_create1(0); tfd = timerfd_create(CLOCK_MONOTONIC, 0); tfdp = timerfd_create(CLOCK_MONOTONIC, 0); sem = semget(IPC_PRIVATE, 1, 0600);
    struct sigevent e = { .sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGRTMIN + 3 }; if (timer_create(CLOCK_MONOTONIC, &e, &tm)) perror("timer_create");
    if (ep < 0 || tfd < 0 || sem < 0) perror("prepare");
}
static void sleeps(int n, int few) {
    static const ns_t d[] = { 100000, 500000, 1000000, 6940000 };
    prepare();
    for (unsigned c = 0; c < sizeof calls / sizeof *calls; c++) for (int k = 0; k < 4; k++) {
        if (calls[c].whole_ms ? k != 2 : few && k != 1) continue;
        for (int i = 0; i < n; i++) {
            /* begin anywhere in a millisecond */
            for (ns_t e = now() + (i * 7919 % 1000) * 1000; now() < e;) ;
            ns_t t = now(); calls[c].f(d[k]); add(now() - t - d[k]);
        }
        char b[64]; snprintf(b, sizeof b, "%s %.2f ms", calls[c].name, d[k] / 1e6); say(b, 1);
    }
    semctl(sem, 0, IPC_RMID); timer_delete(tm); close(ep); close(tfd); close(tfdp);
}
static void beat(void) {
    ns_t t = now() + 2000000; int gone = 0;
    for (int i = 0; i < times * 5; i++) {
        struct timespec a = ts(t); clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &a, 0);
        ns_t n = now(); add(n - t); t += 1000000; if (n > t) { gone += (n - t) / 1000000 + 1; t += ((n - t) / 1000000 + 1) * 1000000; }
    }
    say("every ms, absolute", 1); if (gone) printf("%34s %d of them were missed\n", "", gone);
}

/* ---- there and back */
static _Atomic uint32_t ball; static int pa[2], pb[2];
static void f_wait(uint32_t v) { while (ball != v) syscall(SYS_futex, &ball, FUTEX_WAIT_PRIVATE, !v, 0, 0, 0); }
static void f_set(uint32_t v) { ball = v; syscall(SYS_futex, &ball, FUTEX_WAKE_PRIVATE, 1, 0, 0, 0); }
static void *f_other(void *a) { self(); for (int i = 0; i < times * 5; i++) { f_wait(1); f_set(0); } return a; }
static void *p_other(void *a) { char c; self(); for (int i = 0; i < times * 5; i++) { if (read(pa[0], &c, 1) != 1 || write(pb[1], &c, 1) != 1) break; } return a; }
/* (a pause between the rounds: with none, both would only ever yield to each other) */
static void gap(int i) { if (i % 4 == 0) { struct timespec t = ts(300000); nanosleep(&t, 0); } }
static void ping(void) {
    pthread_t t; char c = 0;
    ball = 0; pthread_create(&t, 0, f_other, 0);
    for (int i = 0; i < times * 5; i++) { gap(i); ns_t a = now(); f_set(1); f_wait(0); add(now() - a); }
    pthread_join(t, 0); say("futex, there and back", 0);
    if (pipe(pa) || pipe(pb)) { perror("pipe"); return; }
    pthread_create(&t, 0, p_other, 0);
    for (int i = 0; i < times * 5; i++) { gap(i); ns_t a = now(); if (write(pa[1], &c, 1) != 1 || read(pb[0], &c, 1) != 1) break; add(now() - a); }
    pthread_join(t, 0); say("pipe, there and back", 0);
    for (int i = 0; i < 2; i++) { close(pa[i]); close(pb[i]); }
}

/* ---- pictures */
static void flip(void) {
#define CHECK(x) do { if ((x) < 0) { printf("flip: %s: %s\n", #x, strerror(errno)); return; } } while (0)
    int fd = open("/dev/dri/card0", O_RDWR); CHECK(fd);
    uint32_t crtc[8], conn[8], fb[2];
    struct drm_mode_card_res r = { .crtc_id_ptr = (uintptr_t)crtc, .connector_id_ptr = (uintptr_t)conn, .count_crtcs = 8, .count_connectors = 8 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &r));
    struct drm_mode_modeinfo m[64];
    struct drm_mode_get_connector c = { .connector_id = conn[0], .modes_ptr = (uintptr_t)m, .count_modes = 64 };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c));
    for (int i = 0; i < 2; i++) {
        struct drm_mode_create_dumb d = { .width = m[0].hdisplay, .height = m[0].vdisplay, .bpp = 32 };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &d));
        struct drm_mode_fb_cmd f = { .width = m[0].hdisplay, .height = m[0].vdisplay, .pitch = d.pitch, .bpp = 32, .depth = 24, .handle = d.handle };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_ADDFB, &f)); fb[i] = f.fb_id;
    }
    struct drm_mode_crtc s = { .set_connectors_ptr = (uintptr_t)conn, .count_connectors = 1, .crtc_id = crtc[0], .fb_id = fb[0], .mode_valid = 1, .mode = m[0] };
    CHECK(ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &s));
    int n = times; ns_t *late = malloc(n * sizeof *late), last = 0, t0 = now(); int k = 0;
    for (int i = 0; i < n; i++) {
        struct drm_mode_crtc_page_flip f = { .crtc_id = crtc[0], .fb_id = fb[i + 1 & 1], .flags = DRM_MODE_PAGE_FLIP_EVENT };
        CHECK(ioctl(fd, DRM_IOCTL_MODE_PAGE_FLIP, &f));
        struct pollfd p = { fd, POLLIN, 0 };
        if (poll(&p, 1, 2000) != 1) { puts("flip: no event"); break; }
        struct drm_event_vblank e; CHECK(read(fd, &e, sizeof e));
        ns_t t = now(); if (last) add(t - last); last = t;
        late[k++] = t - (e.tv_sec * 1000000000ll + e.tv_usec * 1000ll);
    }
    printf("%.1f pictures a second (%ux%u)\n", k / ((now() - t0) / 1e9), m[0].hdisplay, m[0].vdisplay);
    say("from picture to picture", 0);
    for (int i = 0; i < k; i++) add(late[i]);
    say("from its time to the program", 0); free(late); close(fd);
}

/* ---- a mouse that is a program */
static void input(void) {
    int u = open("/dev/uinput", O_WRONLY | O_NONBLOCK), f = -1; if (u < 0) { perror("/dev/uinput"); return; }
    struct uinput_setup s = { .id = { BUS_USB, 1, 1, 1 } }; char me[32]; snprintf(me, sizeof me, "latency %d", getpid()); strcpy(s.name, me);
    ioctl(u, UI_SET_EVBIT, EV_REL); ioctl(u, UI_SET_RELBIT, REL_X); ioctl(u, UI_SET_RELBIT, REL_Y); ioctl(u, UI_SET_EVBIT, EV_KEY); ioctl(u, UI_SET_KEYBIT, BTN_LEFT);
    if (ioctl(u, UI_DEV_SETUP, &s) || ioctl(u, UI_DEV_CREATE)) { perror("uinput"); return; }
    for (int t = 0; f < 0 && t < 60; t++) {
        usleep(50000);
        for (int i = 0; f < 0 && i < 40; i++) {
            char p[40], n[64] = ""; snprintf(p, sizeof p, "/dev/input/event%d", i);
            int g = open(p, O_RDONLY | O_NONBLOCK); if (g < 0) continue;
            ioctl(g, EVIOCGNAME(sizeof n), n); if (!strcmp(n, me)) f = g; else close(g);
        }
    }
    if (f < 0) { puts("input: no event file"); close(u); return; }
    int go[2], back[2]; if (pipe(go) || pipe(back)) return;
    pid_t w = fork();
    if (!w) {
        char c; close(go[1]);
        while (read(go[0], &c, 1) == 1) {
            struct timespec d = ts(700000); nanosleep(&d, 0);
            struct input_event e[2] = { { .type = EV_REL, .code = REL_X, .value = 1 }, { .type = EV_SYN } }; ns_t t = now();
            if (write(u, e, sizeof e) != sizeof e || write(back[1], &t, 8) != 8) _exit(1);
        }
        _exit(0);
    }
    close(go[0]);
    for (int i = 0; i < times; i++) {
        struct input_event e[8]; ns_t sent; struct pollfd p = { f, POLLIN, 0 };
        if (write(go[1], "x", 1) != 1 || poll(&p, 1, 2000) != 1) { puts("input: nothing came"); break; }
        while (read(f, e, sizeof e) > 0) ;
        ns_t t = now(); if (read(back[0], &sent, 8) != 8) break;
        add(t - sent);
    }
    close(go[1]); waitpid(w, 0, 0); close(back[0]); close(back[1]); close(f); close(u); say("from the device to the program", 0);
}

/* ---- the price of a system call */
static _Atomic int run; static _Atomic long done;
static void *caller(void *a) { long n = 0; while (!run) sched_yield(); while (run == 1) { for (int i = 0; i < 100; i++) syscall(SYS_getppid); n += 100; } done += n; return a; }
static void callsrate(void) {
    for (int n = 1; n <= 4; n += 3) {
        pthread_t t[4]; run = 0; done = 0; for (int i = 0; i < n; i++) pthread_create(t + i, 0, caller, 0);
        ns_t a = now(); run = 1; sleep(2); run = 2; for (int i = 0; i < n; i++) pthread_join(t[i], 0);
        printf("getppid, %d thread%s %32.0f a second\n", n, n > 1 ? "s" : " ", done / ((now() - a) / 1e9)); fflush(stdout);
    }
}

/* ---- what the machine does by itself */
static void irqs(uint64_t *v) {
    static char b[65536]; int f = open("/proc/interrupts", O_RDONLY), n = f < 0 ? 0 : read(f, b, sizeof b - 1); if (f >= 0) close(f); b[n > 0 ? n : 0] = 0;
    v[0] = v[1] = v[2] = 0;
    for (char *l = strtok(b, "\n"); l; l = strtok(0, "\n")) {
        char *c = strchr(l, ':'); if (!c) continue;
        while (*l == ' ') l++;
        int k = !strncmp(l, "LOC", 3) || !strncmp(l, "0:", 2) ? 0 : !strncmp(l, "RES", 3) ? 1 : 2; char *e;
        for (c++;; c = e) { uint64_t x = strtoull(c, &e, 10); if (e == c) break; v[k] += x; }
    }
}
static void quiet(void) {
    uint64_t a[3], b[3]; irqs(a); ns_t t = now(); sleep(5); irqs(b); double s = (now() - t) / 1e9;
    printf("quiet: a second %.0f of the timers, %.0f calls between processors, %.0f others\n", (b[0] - a[0]) / s, (b[1] - a[1]) / s, (b[2] - a[2]) / s); fflush(stdout);
}

/* ---- the kernel's own books */
struct held { char what[24]; uint64_t n, us, longest; };
static int held(struct held *h, int max, uint64_t *waited) {
    static char b[131072]; int f = open("/proc/lock_stat", O_RDONLY), n = 0, k = 0; if (f < 0) return 0;
    for (int r; (r = read(f, b + n, sizeof b - 1 - n)) > 0;) n += r;
    close(f); b[n] = 0;
    for (char *l = strtok(b, "\n"); l; l = strtok(0, "\n")) {
        char w[2][12]; uint64_t v; if (sscanf(l, "waited_us %lu", &v) == 1) *waited = v;
        if (k < max && sscanf(l, "%11s %11s %lu %lu %lu", w[0], w[1], &h[k].n, &h[k].us, &h[k].longest) == 5 && (!strcmp(w[0], "call") || !strcmp(w[0], "trap"))) { snprintf(h[k].what, sizeof h[k].what, "%s %s", w[0], w[1]); k++; }
    }
    return k;
}
static uint64_t debug(const char *what) {
    static char b[65536]; int f = open("/proc/sched_debug", O_RDONLY), n = f < 0 ? 0 : read(f, b, sizeof b - 1); if (f >= 0) close(f); if (n <= 0) return 0; b[n] = 0;
    char *p = strstr(b, what); return p ? strtoull(p + strlen(what), 0, 10) : 0;
}
static struct held h0[1280], h1[1280];
static int by_us(const void *a, const void *b) { const struct held *x = a, *y = b; return x->us < y->us ? 1 : x->us > y->us ? -1 : 0; }
static void books(int n0, uint64_t w0, const uint64_t *d0) {
    static const char *const names[] = { "events ", "looks_event ", "looks_tick ", "looks_object ", "looks_ready ", "\nlate " };
    uint64_t w1 = 0, longest = 0; int n1 = held(h1, 1280, &w1), who = 0;
    for (int i = 0; i < n1; i++) {
        for (int k = 0; k < n0; k++) if (!strcmp(h0[k].what, h1[i].what)) { h1[i].n -= h0[k].n; h1[i].us -= h0[k].us; break; }
        if (h1[i].longest > longest) { longest = h1[i].longest; who = i; }
    }
    printf("  lock: waited %lu us; held longest %lu us (%s); most:", w1 - w0, longest, n1 ? h1[who].what : "-");
    qsort(h1, n1, sizeof *h1, by_us);
    for (int i = 0; i < n1 && i < 5; i++) printf(" %s %lu times %lu us (%lu)%s", h1[i].what, h1[i].n, h1[i].us, h1[i].longest, i < 4 ? "," : "\n ");
    for (int i = 0; i < 6; i++) printf(" %s%lu", names[i] + (names[i][0] == '\n'), debug(names[i]) - d0[i]);
    puts(""); fflush(stdout);
}
static void marks(uint64_t *d) { static const char *const names[] = { "events ", "looks_event ", "looks_tick ", "looks_object ", "looks_ready ", "\nlate " }; for (int i = 0; i < 6; i++) d[i] = debug(names[i]); }

/* ---- the others */
static pid_t others[512]; static int nothers;
static void *asleep(void *a) { struct epoll_event e, x = { .events = EPOLLIN }; int p[2], q = epoll_create1(0); if (pipe(p) == 0) epoll_ctl(q, EPOLL_CTL_ADD, p[0], &x); for (;;) epoll_wait(q, &e, 1, -1); return a; }
static void start(int hogs, int sleepers, const char *file) {
    for (int i = 0; i < hogs; i++) { pid_t p = fork(); if (!p) for (;;) for (volatile int k = 0; k < 100000; k++) ; others[nothers++] = p; }
    if (sleepers) { pid_t p = fork(); if (!p) { pthread_attr_t a; pthread_attr_init(&a); pthread_attr_setstacksize(&a, 65536); for (int i = 0; i < sleepers; i++) { pthread_t t; if (pthread_create(&t, &a, asleep, 0)) perror("thread"); } for (;;) pause(); } others[nothers++] = p; }
    if (file) { pid_t p = fork(); if (!p) { static char b[65536]; int f = open(file, O_RDONLY); if (f < 0) { perror(file); _exit(1); } for (off_t o = 0;; o += sizeof b) { ssize_t n = pread(f, b, sizeof b, o); if (n <= 0) o = -(off_t)sizeof b; posix_fadvise(f, 0, 0, POSIX_FADV_DONTNEED); } } others[nothers++] = p; }
    if (nothers) usleep(300000);
}
int main(int c, char **v) {
    int hogs = 0, sleepers = 0, books_too = 0, o; const char *file = 0;
    while ((o = getopt(c, v, "+h:b:d:n:r:c:L")) != -1) switch (o) {
        case 'h': hogs = atoi(optarg); break; case 'b': sleepers = atoi(optarg); break; case 'd': file = optarg; break; case 'n': times = atoi(optarg); break;
        case 'r': prio = atoi(optarg); break; case 'c': on = atoi(optarg); break; case 'L': books_too = 1; break;
        default: return 2;
    }
    if (hogs > 500) hogs = 500;
    if (times < 1) times = 1;
    res = malloc((times * 5 + 8) * sizeof *res); if (!res) return 2;
    start(hogs, sleepers, file); self();
    for (; optind < c; optind++) {
        const char *m = v[optind]; uint64_t w = 0, d[6]; int n = 0;
        printf("-- %s, %d hogs, %d sleepers%s%s\n", m, hogs, sleepers, file ? ", reading " : "", file ? file : ""); fflush(stdout);
        if (books_too) { marks(d); n = held(h0, 1280, &w); }
        if (!strcmp(m, "sleep")) sleeps(times, 0); else if (!strcmp(m, "early")) sleeps(times, 1); else if (!strcmp(m, "clock")) beat(); else if (!strcmp(m, "ping")) ping();
        else if (!strcmp(m, "flip")) flip(); else if (!strcmp(m, "input")) input(); else if (!strcmp(m, "calls")) callsrate(); else if (!strcmp(m, "quiet")) quiet();
        else { fprintf(stderr, "latency: what is %s?\n", m); failed++; }
        if (books_too) books(n, w, d);
    }
    for (int i = 0; i < nothers; i++) kill(others[i], SIGKILL);
    while (nothers--) wait(0);
    puts(failed ? "LATENCY-FAILED: something came too early" : "LATENCY-OK");
    return failed != 0;
}
