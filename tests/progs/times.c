/* Time and what waits for it: the rest of a sleep that a signal ended, clocks
 * that are set, timers that repeat, slack, and that a wait ends when it should
 * and not at the next clock tick. Ends with TIMES-OK. (How late sleeps are:
 * latency.c.) It sets the wall clock and puts it right again: as root only. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <linux/time_types.h>
#include <mqueue.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/msg.h>
#include <sys/prctl.h>
#include <sys/select.h>
#include <sys/sem.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

typedef long long ns_t;
static int bad;
#define OK(c, ...) do { if (!(c)) { bad++; printf("TIMES-FAILED line %d: " #c "  ", __LINE__); printf(__VA_ARGS__); puts(""); } } while (0)
static ns_t at(clockid_t c) { struct timespec t; clock_gettime(c, &t); return t.tv_sec * 1000000000ll + t.tv_nsec; }
static ns_t now(void) { return at(CLOCK_MONOTONIC); }
static struct timespec ts(ns_t n) { return (struct timespec){ n / 1000000000, n % 1000000000 }; }
#define MS 1000000ll
static volatile int caught; static void on(int s) { caught++; }
static void handler(int s, int flags) { struct sigaction a = { .sa_handler = on, .sa_flags = flags }; sigaction(s, &a, 0); }
/* a child that does `f` after `ms` */
#define AFTER(ms, ...) ({ pid_t _c = fork(); if (!_c) { usleep((ms) * 1000); __VA_ARGS__; _exit(0); } _c; })

static void sleeps(void) {
    for (int restart = 0; restart < 2; restart++) {
        handler(SIGUSR1, restart ? SA_RESTART : 0);
        pid_t me = getpid(), c = AFTER(60, kill(me, SIGUSR1));
        struct timespec q = ts(400 * MS), r = { 77, 77 }; ns_t t = now(); caught = 0;
        long e = syscall(SYS_nanosleep, &q, &r); t = now() - t;
        ns_t left = r.tv_sec * 1000000000ll + r.tv_nsec;
        OK(e == -1 && errno == EINTR && caught == 1, "%ld %d %d", e, errno, caught);
        OK(left > 0 && left < 341 * MS && llabs(left + t - 400 * MS) < 100 * MS, "left %lld after %lld", left, t);
        waitpid(c, 0, 0);
        c = AFTER(60, kill(me, SIGUSR1));
        r = (struct timespec){ 77, 77 }; q = ts(now() + 300 * MS);
        e = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &q, &r);
        OK(e == EINTR && r.tv_sec == 77, "%ld %ld", e, (long)r.tv_sec);
        waitpid(c, 0, 0);
        c = AFTER(60, kill(me, SIGUSR1)); /* a wait for a time never starts anew */
        int w = 0; struct timespec o = ts(300 * MS); e = syscall(SYS_futex, &w, FUTEX_WAIT_PRIVATE, 0, &o, 0, 0);
        OK(e == -1 && errno == EINTR, "%ld %d", e, errno);
        waitpid(c, 0, 0);
    }
    /* stopped and gone on with: that is no reason to end */
    pid_t c = fork(); if (!c) { struct timespec q = ts(200 * MS); ns_t t = now(); long e = syscall(SYS_nanosleep, &q, 0); t = now() - t; _exit(e || t < 200 * MS); }
    usleep(50000); kill(c, SIGSTOP); usleep(20000); kill(c, SIGCONT); int st; waitpid(c, &st, 0); OK(st == 0, "%x", st);
    struct timespec q = { 0, 1000000000 }; OK(syscall(SYS_nanosleep, &q, 0) == -1 && errno == EINVAL, "%d", errno);
    q = (struct timespec){ -1, 0 }; OK(syscall(SYS_nanosleep, &q, 0) == -1 && errno == EINVAL, "%d", errno);
    q = ts(MS); OK(clock_nanosleep(CLOCK_THREAD_CPUTIME_ID, 0, &q, 0) == EINVAL, "-");
    q = ts(now() - 5 * MS); OK(clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &q, 0) == 0, "-");
    q = ts(at(CLOCK_BOOTTIME) + 20 * MS); ns_t t = now(); OK(clock_nanosleep(CLOCK_BOOTTIME, TIMER_ABSTIME, &q, 0) == 0, "-"); t = now() - t; OK(t >= 19 * MS && t < 200 * MS, "%lld", t);
    /* select says what is left */
    int p[2]; pipe(p); c = AFTER(50, write(p[1], "x", 1)); fd_set f; FD_ZERO(&f); FD_SET(p[0], &f); struct timeval v = { 0, 500000 };
    OK(syscall(SYS_select, p[0] + 1, &f, 0, 0, &v) == 1 && v.tv_sec == 0 && v.tv_usec > 100000 && v.tv_usec < 460000, "%ld", (long)v.tv_usec);
    waitpid(c, 0, 0); close(p[0]); close(p[1]);
}

static void slack(void) {
    int d = prctl(PR_GET_TIMERSLACK); OK(d == 50000, "%d", d);
    OK(!prctl(PR_SET_TIMERSLACK, 123456) && prctl(PR_GET_TIMERSLACK) == 123456, "-");
    pid_t c = fork(); int st; if (!c) { int a = prctl(PR_GET_TIMERSLACK); prctl(PR_SET_TIMERSLACK, 1); prctl(PR_SET_TIMERSLACK, 0); _exit(a != 123456 || prctl(PR_GET_TIMERSLACK) != 123456); }
    waitpid(c, &st, 0); OK(st == 0, "%x", st);
    OK(!prctl(PR_SET_TIMERSLACK, 0) && prctl(PR_GET_TIMERSLACK) == 50000, "-");
}

static void timers(void) {
    /* one that repeats: as many as fit, none lost, whenever it is asked */
    int f = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK); struct itimerspec i = { ts(2 * MS + 500000), ts(MS) }, o; uint64_t n = 0, k;
    ns_t t = now(); timerfd_settime(f, 0, &i, 0); usleep(53000); while (read(f, &k, 8) == 8) n += k;
    ns_t e = now() - t; OK(n <= 1 + (e - MS) / 2500000 && n >= 1 + (52 * MS) / 2500000, "%llu in %lld", (unsigned long long)n, e);
    timerfd_gettime(f, &o); OK(o.it_interval.tv_nsec == 2500000 && o.it_value.tv_sec == 0 && o.it_value.tv_nsec > 0 && o.it_value.tv_nsec <= 2500000, "%ld", o.it_value.tv_nsec);
    i.it_value = ts(0); timerfd_settime(f, 0, &i, 0); OK(read(f, &k, 8) == -1 && errno == EAGAIN, "%d", errno); close(f);
    /* a timer of the program */
    timer_t id; struct sigevent s = { .sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGUSR2 }; handler(SIGUSR2, 0); caught = 0;
    OK(!timer_create(CLOCK_MONOTONIC, &s, &id), "%d", errno); i = (struct itimerspec){ ts(10 * MS), ts(5 * MS) }; timer_settime(id, 0, &i, 0);
    t = now(); while (now() - t < 58 * MS) usleep(1000); timer_gettime(id, &o); OK(caught >= 4 && caught <= 6, "%d", caught); OK(o.it_value.tv_nsec > 0 && o.it_value.tv_nsec <= 10 * MS, "%ld", o.it_value.tv_nsec); timer_delete(id);
    /* processor time counts for this one, sleep does not */
    caught = 0; OK(!timer_create(CLOCK_PROCESS_CPUTIME_ID, &s, &id), "%d", errno); i = (struct itimerspec){ { 0 }, ts(30 * MS) }; timer_settime(id, 0, &i, 0);
    usleep(80000); OK(!caught, "%d", caught); ns_t c = at(CLOCK_PROCESS_CPUTIME_ID); while (!caught && now() - t < 5000 * MS) {} c = at(CLOCK_PROCESS_CPUTIME_ID) - c; OK(caught && c >= 5 * MS && c < 60 * MS, "%d %lld", caught, c); timer_delete(id);
    struct itimerval v = { { 0 }, { 1, 500000 } }, w; setitimer(ITIMER_REAL, &v, 0); getitimer(ITIMER_REAL, &w); OK(w.it_value.tv_sec == 1 && w.it_value.tv_usec > 300000, "%ld %ld", (long)w.it_value.tv_sec, (long)w.it_value.tv_usec);
    unsigned a = alarm(0); OK(a == 1 || a == 2, "%u", a);
}

static void clocks(void) {
    struct timespec was; clock_gettime(CLOCK_REALTIME, &was); ns_t t0 = now();
#define AHEAD(d) do { struct timespec x = ts(was.tv_sec * 1000000000ll + was.tv_nsec + now() - t0 + (d)); if (clock_settime(CLOCK_REALTIME, &x)) { perror("clock_settime"); bad++; return; } } while (0)
    /* one that waits for a time of the wall clock wakes up when it is that time */
    pid_t c = fork(); int st;
    if (!c) { struct timespec q = ts(at(CLOCK_REALTIME) + 30000 * MS); ns_t t = now(); int e = clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &q, 0); _exit(e || now() - t > 5000 * MS); }
    pid_t g = fork(); if (!g) { int w = 0; struct timespec q = ts(at(CLOCK_REALTIME) + 30000 * MS); ns_t t = now(); long e = syscall(SYS_futex, &w, FUTEX_WAIT_BITSET_PRIVATE | FUTEX_CLOCK_REALTIME, 0, &q, 0, -1); _exit(e != -1 || errno != ETIMEDOUT || now() - t > 5000 * MS); }
    pid_t h = fork(); if (!h) { struct timespec q = ts(400 * MS); ns_t t = now(); nanosleep(&q, 0); t = now() - t; _exit(t < 400 * MS || t > 2000 * MS); }
    int f = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK), m = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK); struct itimerspec i = { { 0 }, ts(at(CLOCK_REALTIME) + 30000 * MS) }; uint64_t k;
    timerfd_settime(f, TFD_TIMER_ABSTIME, &i, 0); i.it_value = ts(now() + 30000 * MS); timerfd_settime(m, TFD_TIMER_ABSTIME, &i, 0);
    int g2 = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK); i.it_value = ts(at(CLOCK_REALTIME) + 90000 * MS); OK(!timerfd_settime(g2, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &i, 0), "%d", errno);
    OK(timerfd_settime(g2, 8, &i, 0) == -1 && errno == EINVAL, "%d", errno);
    usleep(100000); AHEAD(31000 * MS);
    struct pollfd p[3] = { { f, POLLIN }, { g2, POLLIN }, { m, POLLIN } };
    OK(poll(p, 1, 1000) == 1 && read(f, &k, 8) == 8 && k == 1, "timer of the wall clock");
    OK(poll(p + 1, 1, 1000) == 1 && read(g2, &k, 8) == -1 && errno == ECANCELED, "%d", errno);
    OK(poll(p + 2, 1, 0) == 0, "a timer of the other clock");
    OK(read(g2, &k, 8) == -1 && errno == EAGAIN, "%d", errno);
    waitpid(c, &st, 0); OK(st == 0, "sleep %x", st); waitpid(g, &st, 0); OK(st == 0, "futex %x", st); waitpid(h, &st, 0); OK(st == 0, "relative %x", st);
    /* back again: it waits longer */
    struct timespec q = ts(at(CLOCK_REALTIME) + 300 * MS); c = AFTER(100, AHEAD(30900 * MS)); ns_t t = now(); clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &q, 0); t = now() - t; OK(t >= 380 * MS && t < 2000 * MS, "%lld", t); waitpid(c, 0, 0);
    AHEAD(0); close(f); close(m); close(g2);
}

/* `n` rounds of a wait that another process ends; the time from its word to here (median) */
static ns_t *word; static int cmp(const void *a, const void *b) { ns_t x = *(ns_t *)a, y = *(ns_t *)b; return (x > y) - (x < y); }
#define ROUNDS 21
#define TOLD(name, wait, tell) do { ns_t v[ROUNDS]; int r = 0; \
    pid_t c = fork(); if (!c) { for (int k = 0; k < ROUNDS; k++) { usleep(20300); *word = now(); tell; } _exit(0); } \
    for (int k = 0; k < ROUNDS; k++) { long e = (long)(wait); v[k] = now() - *word; if (e < 0) { r = errno; break; } } \
    waitpid(c, 0, 0); OK(!r, "%s: %s", name, strerror(r)); if (!r) { qsort(v, ROUNDS, sizeof *v, cmp); printf("%s: %lld us, at most %lld\n", name, v[ROUNDS / 2] / 1000, v[ROUNDS - 1] / 1000); OK(v[ROUNDS / 2] < 1500000, "%s", name); } } while (0)
static void words(void) {
    word = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pid_t me = getpid(); sigset_t s; sigemptyset(&s); sigaddset(&s, SIGUSR1); sigprocmask(SIG_BLOCK, &s, 0);
    struct timespec q = ts(2000 * MS);
    TOLD("sigtimedwait", sigtimedwait(&s, 0, &q), kill(me, SIGUSR1));
    int sem = semget(IPC_PRIVATE, 1, 0600), msg = msgget(IPC_PRIVATE, 0600); struct sembuf dn = { 0, -1, 0 }, up = { 0, 1, 0 }; struct { long t; char b[8]; } m = { 1, "x" };
    TOLD("semtimedop", syscall(SYS_semtimedop, sem, &dn, 1, &q), semop(sem, &up, 1));
    TOLD("msgrcv", msgrcv(msg, &m, 8, 0, 0), msgsnd(msg, &m, 8, 0));
    semctl(sem, 0, IPC_RMID); msgctl(msg, IPC_RMID, 0);
    struct mq_attr a = { .mq_maxmsg = 4, .mq_msgsize = 8 }; mqd_t d = mq_open("/times", O_CREAT | O_RDWR, 0600, &a); char b[8];
    if (d >= 0) { struct timespec w; clock_gettime(CLOCK_REALTIME, &w); w.tv_sec += 60; TOLD("mq_timedreceive", mq_timedreceive(d, b, 8, 0, &w), mq_send(d, "x", 1, 0)); mq_unlink("/times"); }
    int p[2]; pipe(p); fcntl(p[0], F_SETFL, O_NONBLOCK); struct pollfd l = { p[0], POLLIN };
    TOLD("poll", (poll(&l, 1, 2000), read(p[0], b, 1)), write(p[1], "x", 1));
    /* nobody tells: it ends in time */
    q = ts(30 * MS); ns_t t = now(); OK(sigtimedwait(&s, 0, &q) == -1 && errno == EAGAIN, "%d", errno); t = now() - t; OK(t >= 30 * MS && t < 60 * MS, "%lld", t);
    sem = semget(IPC_PRIVATE, 1, 0600); t = now(); OK(syscall(SYS_semtimedop, sem, &dn, 1, &q) == -1 && errno == EAGAIN, "%d", errno); t = now() - t; OK(t >= 30 * MS && t < 60 * MS, "%lld", t);
    pid_t c = AFTER(30, semctl(sem, 0, IPC_RMID)); OK(semop(sem, &dn, 1) == -1 && errno == EIDRM, "%d", errno); waitpid(c, 0, 0);
}

/* A signal, or the end, for a program that computes on another processor: it
 * does not wait for a clock tick there. */
static volatile ns_t *came;
static void on_usr1(int s) { (void)s; *came = now(); }
static int less(const void *a, const void *b) { ns_t x = *(ns_t *)a, y = *(ns_t *)b; return (x > y) - (x < y); }
static void *waits(void *a) { sigset_t s; sigemptyset(&s); sigaddset(&s, SIGUSR2); struct timespec q = ts(2000 * MS); *(int *)a = sigtimedwait(&s, 0, &q); return 0; }
static void signals(void) {
    came = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    int many = sysconf(_SC_NPROCESSORS_ONLN) > 1;
    ns_t l[41];
    signal(SIGUSR1, on_usr1);
    sigset_t s, o; sigemptyset(&s); sigaddset(&s, SIGUSR1); sigprocmask(SIG_UNBLOCK, &s, 0);
    pid_t c = fork(); if (!c) for (;;) ;
    usleep(20000);
    for (int i = 0; i < 41; i++) {
        *came = 0;
        ns_t t = now(); kill(c, SIGUSR1);
        for (int k = 0; k < 500 && !*came; k++) usleep(1000);
        l[i] = *came ? *came - t : 500 * MS;
        usleep(700 + i * 90);
    }
    qsort(l, 41, sizeof *l, less);
    printf("a signal for a program that computes: p50 %.0f us, max %.0f us\n", l[20] / 1e3, l[40] / 1e3);
    OK(!many || l[20] < MS / 2, "a signal comes after %lld ns", l[20]);
    kill(c, SIGKILL); waitpid(c, 0, 0);
    for (int i = 0; i < 21; i++) {
        c = fork(); if (!c) for (;;) ;
        usleep(5000 + i * 90);
        ns_t t = now(); kill(c, SIGKILL); waitpid(c, 0, 0); l[i] = now() - t;
    }
    qsort(l, 21, sizeof *l, less);
    printf("the end of a program that computes: p50 %.0f us, max %.0f us\n", l[10] / 1e3, l[20] / 1e3);
    OK(!many || l[10] < 2 * MS, "gone after %lld ns", l[10]);
    /* a signal that every thread has blocked is for the one that waits for it */
    sigemptyset(&s); sigaddset(&s, SIGUSR2); sigprocmask(SIG_BLOCK, &s, &o);
    int got = 0; pthread_t th; pthread_create(&th, 0, waits, &got);
    usleep(20000);
    ns_t t = now(); kill(getpid(), SIGUSR2); pthread_join(th, 0); t = now() - t;
    OK(got == SIGUSR2 && t < 300 * MS, "sigtimedwait in a thread: %d after %lld ns", got, t);
    sigprocmask(SIG_SETMASK, &o, 0);
}

/* How long a processor may take to wake up: the smallest wish of those who
 * have the file open counts. */
static int wish(int f) { int v = -1; return pread(f, &v, 4, 0) == 4 || read(f, &v, 4) == 4 ? v : -1; }
static void rests(void) {
    int a = open("/dev/cpu_dma_latency", O_RDWR), b = open("/dev/cpu_dma_latency", O_RDWR), v = 50;
    OK(a >= 0 && b >= 0, "%d", errno); OK(wish(a) == 2000000000, "%d", wish(a));
    OK(write(a, &v, 4) == 4 && wish(b) == 50, "%d", wish(b));
    OK(write(b, "0x00000014", 10) == 10 && wish(a) == 20, "%d", wish(a));
    OK(write(b, "what", 5) == -1 && errno == EINVAL && wish(a) == 20, "%d", wish(a));
    ns_t t = now(); usleep(5000); t = now() - t; OK(t >= 5 * MS, "%lld", t);
    close(b); OK(wish(a) == 50, "%d", wish(a));
    pid_t c = fork(); if (!c) { setgid(1000); setuid(1000); _exit(open("/dev/cpu_dma_latency", O_RDWR) >= 0); }
    int st; waitpid(c, &st, 0); OK(st == 0, "anybody may open it");
    close(a); a = open("/dev/cpu_dma_latency", O_RDWR); OK(wish(a) == 2000000000, "%d", wish(a)); close(a);
}

int main(int n, char **v) {
    setvbuf(stdout, 0, _IOLBF, 0);
    sleeps(); slack(); timers(); words(); signals(); if (!getuid()) { clocks(); rests(); }
    puts(bad ? "TIMES-BAD" : "TIMES-OK"); return bad != 0;
}
