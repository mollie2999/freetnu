/* What threads leave behind in memory that is not there at that moment: the
 * word of set_tid_address and robust locks of a thread that ends by itself, by
 * a signal, with its process, or by execve; and the frame of a signal handler
 * on such a stack. Every place is mapped twice: one mapping is looked at, the
 * other, which nobody has touched, is what the kernel has to go through.
 * With the boot option gfxtest also in memory of a device whose driver asks
 * the kernel who is running.   prints "LEFT-OK" */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
static int bad, n;
#define CHECK(c, ...) do { n++; if (!(c)) { bad++; printf("FAIL %s: ", where); printf(__VA_ARGS__); printf("\n"); } } while (0)
static const char *where = "";
enum { PG = 4096, PAGES = 24 };

static int from_device;
static int make(void) {
    if (!from_device) { int fd = memfd_create("left", MFD_CLOEXEC); if (fd < 0 || ftruncate(fd, PAGES * PG)) return -1; return fd; }
    int d = open("/dev/gfxtest", O_RDWR | O_CLOEXEC);
    uint32_t a[2] = { PAGES, 8 }; /* its driver asks who is running */
    int fd = d < 0 ? -1 : ioctl(d, 0x4701, a);
    if (d >= 0) close(d);
    return fd;
}
static char *map(int fd) { char *p = mmap(0, PAGES * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0); if (p == MAP_FAILED) { perror("mmap"); exit(1); } return p; }

/* a place, seen from two sides */
struct place { char *look, *far; };
static struct place place(void) { int fd = make(); if (fd < 0) { perror("place"); exit(1); } struct place p = { map(fd), map(fd) }; memset(p.look, 0, PAGES * PG); close(fd); return p; }
static void drop(struct place p) { munmap(p.look, PAGES * PG); munmap(p.far, PAGES * PG); }
static int becomes(volatile uint32_t *w, uint32_t v) {
    for (int i = 0; i < 2000; i++) { if (__atomic_load_n(w, __ATOMIC_SEQ_CST) == v) return 1; usleep(1000); }
    return 0;
}

/* The list of robust locks: its head in page 2, one entry in page 4 whose
 * lock is in page 6, and one that was being taken, in page 8. */
struct head { uint64_t next; int64_t off; uint64_t pending; };
static void hold(struct place p, uint32_t tid) {
    struct head *h = (void *)(p.look + 2 * PG);
    uint64_t *e = (void *)(p.look + 4 * PG);
    h->next = (uint64_t)(p.far + 4 * PG); h->off = 2 * PG; h->pending = (uint64_t)(p.far + 8 * PG);
    *e = (uint64_t)(p.far + 2 * PG);
    *(uint32_t *)(p.look + 6 * PG) = tid | FUTEX_WAITERS;
    *(uint32_t *)(p.look + 10 * PG) = tid;
    *(uint32_t *)(p.look + 12 * PG) = tid;
    if (syscall(SYS_set_robust_list, p.far + 2 * PG, 24)) perror("set_robust_list");
}
static void held(struct place p) {
    volatile uint32_t *a = (void *)(p.look + 6 * PG), *b = (void *)(p.look + 10 * PG);
    CHECK(becomes(a, FUTEX_WAITERS | FUTEX_OWNER_DIED), "the lock of a dead thread says %#x", *a);
    CHECK(becomes(b, FUTEX_OWNER_DIED), "the one it was taking says %#x", *b);
}
/* somebody who waits for that lock hears of it */
static void *waiter(void *a) {
    uint32_t v;
    struct timespec t = { 5, 0 };
    while (!((v = __atomic_load_n((uint32_t *)a, __ATOMIC_SEQ_CST)) & FUTEX_OWNER_DIED)) if (syscall(SYS_futex, a, FUTEX_WAIT, v, &t, 0, 0) && errno == ETIMEDOUT) return (void *)1;
    return 0;
}

static struct place P;
static volatile int ready;
static void *ends(void *how) {
    uint32_t tid = syscall(SYS_gettid);
    hold(P, tid);
    ready = 1;
    usleep(20000);
    if ((long)how == 1) syscall(SYS_exit, 0); /* (nobody can pthread_join it) */
    for (;;) pause();
    return 0;
}

static volatile sig_atomic_t came;
static void on(int s) { char here[256]; memset(here, s, sizeof here); came += here[17] == s; }
static void *handler(void *a) {
    (void)a;
    stack_t s = { .ss_sp = P.far, .ss_size = PAGES * PG };
    CHECK(!sigaltstack(&s, 0), "sigaltstack: %s", strerror(errno));
    raise(SIGUSR1);
    s.ss_flags = SS_DISABLE;
    sigaltstack(&s, 0);
    return 0;
}
static int ended(pid_t c) { int st = -1; waitpid(c, &st, 0); return st; }

static void round_(void) {
    pthread_t t, w;
    void *r;
    /* a thread that ends by itself */
    P = place(); ready = 0;
    pthread_create(&t, 0, ends, (void *)1);
    while (!ready) usleep(100);
    pthread_create(&w, 0, waiter, P.look + 6 * PG);
    held(P);
    pthread_join(w, &r);
    CHECK(!r || from_device, "nobody woke the one that waited for the lock"); /* (two addresses of a device are two locks) */
    drop(P);
    /* the word of set_tid_address */
    P = place();
    *(uint32_t *)(P.look + 14 * PG) = 77;
    pid_t c = fork();
    if (!c) { syscall(SYS_set_tid_address, P.far + 14 * PG); syscall(SYS_exit, 0); }
    CHECK(becomes((void *)(P.look + 14 * PG), 0), "the word of set_tid_address says %u", *(uint32_t *)(P.look + 14 * PG));
    ended(c);
    drop(P);
    /* ended by another process, in the middle of a sleep, with threads */
    for (int threads = 0; threads < 2; threads++) {
        P = place(); ready = 0;
        int up[2]; if (pipe(up)) exit(1);
        c = fork();
        if (!c) {
            if (threads) { pthread_create(&t, 0, ends, 0); while (!ready) usleep(100); } else hold(P, getpid());
            if (write(up[1], "x", 1) != 1) _exit(1);
            for (;;) pause();
        }
        char b; if (read(up[0], &b, 1) != 1) exit(1);
        kill(c, SIGKILL);
        CHECK(WIFSIGNALED(ended(c)), "SIGKILL did not end it");
        held(P);
        close(up[0]); close(up[1]);
        drop(P);
    }
    /* ends by a signal of its own */
    P = place();
    c = fork();
    if (!c) { signal(SIGTERM, SIG_DFL); hold(P, getpid()); raise(SIGTERM); _exit(0); }
    CHECK(WTERMSIG(ended(c)) == SIGTERM, "SIGTERM");
    held(P);
    drop(P);
    /* becomes another program */
    P = place();
    c = fork();
    if (!c) { hold(P, getpid()); execl("/proc/self/exe", "left", "nothing", (char *)0); _exit(1); }
    held(P);
    CHECK(ended(c) == 0, "execve");
    drop(P);
    /* a handler whose stack nobody has touched */
    struct sigaction a = { .sa_handler = on, .sa_flags = SA_ONSTACK };
    sigaction(SIGUSR1, &a, 0);
    came = 0;
    for (int i = 0; i < 3; i++) { P = place(); pthread_create(&t, 0, handler, 0); pthread_join(t, 0); drop(P); }
    CHECK(came == 3, "the handler ran %d times of 3", came);
    /* one that has no stack at all: the end of that program only */
    c = fork();
    if (!c) {
        char *none = mmap(0, 16 * PG, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        stack_t s = { .ss_sp = none, .ss_size = 16 * PG };
        sigaltstack(&s, 0);
        raise(SIGUSR1);
        _exit(0);
    }
    CHECK(WTERMSIG(ended(c)) == SIGSEGV, "a handler without a stack");
}

int main(int c, char **v) {
    if (c > 1 && !strcmp(v[1], "nothing")) return 0;
    setvbuf(stdout, 0, _IOLBF, 0);
    where = "memory"; round_();
    if (access("/dev/gfxtest", F_OK) == 0) { from_device = 1; where = "device"; round_(); }
    else if (c > 1 && !strcmp(v[1], "device")) CHECK(0, "no /dev/gfxtest: start with the option gfxtest");
    if (bad) printf("LEFT-BAD %d of %d\n", bad, n); else printf("LEFT-OK %d\n", n);
    return bad != 0;
}
