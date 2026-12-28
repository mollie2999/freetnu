/* FUTEX_WAKE_OP changes the second word in one step, as threads that never
 * enter the kernel do; a semaphore built like Qt's loses neither a token nor
 * a wake-up; who came first is woken first, also with the calls 454 to 456.   prints "FUTEX-OK" */
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
static int bad, n;
#define CHECK(c, ...) do { n++; if (!(c)) { bad++; printf("FAIL "); printf(__VA_ARGS__); printf("\n"); } } while (0)
static long fx(void *a, int op, unsigned v, void *t, void *b, unsigned v3) { return syscall(SYS_futex, a, op | FUTEX_PRIVATE_FLAG, v, t, b, v3); }

static _Atomic uint32_t word, other, go;
enum { ADDS = 400000, THREADS = 3 };
static void *adder(void *a) { while (!go) ; for (int i = 0; i < ADDS; i++) word++; return a; }

/* tokens in the low bits; WAIT set while somebody sleeps for several */
#define WAIT 0x80000000u
static _Atomic uint32_t sem, low;
static _Atomic int round_no, stop;
static void release(void) {
    uint32_t old = atomic_fetch_add(&sem, 1);
    if (old & WAIT) fx((void *)&low, FUTEX_WAKE_OP, 1, (void *)(uintptr_t)INT32_MAX, (void *)&sem, FUTEX_OP(FUTEX_OP_ANDN | FUTEX_OP_OPARG_SHIFT, 31, FUTEX_OP_CMP_NE, 0));
}
static void *helper(void *a) {
    for (int r = 1;; r++) {
        while (round_no < r) { if (stop) return a; sched_yield(); }
        release();
    }
}
/* 0, or -1 when no token arrived for two seconds */
static int acquire(uint32_t want) {
    for (;;) {
        uint32_t v = sem;
        if ((v & ~WAIT) >= want) { if (atomic_compare_exchange_weak(&sem, &v, v - want)) return 0; continue; }
        if (!(v & WAIT) && !atomic_compare_exchange_weak(&sem, &v, v | WAIT)) continue;
        struct timespec t = { 2, 0 };
        if (fx((void *)&sem, FUTEX_WAIT, v | WAIT, &t, 0, 0) == -1 && errno == ETIMEDOUT) return -1;
    }
}

/* Who is woken: the one that came first, but before all others the one of real
 * time. The threads come in the opposite order of their numbers. */
enum { LINE = 8 };
struct one { _Atomic int here, how; pthread_t t; int at, prio; uint32_t mask; };
static struct one line[LINE];
static _Atomic uint32_t door, hall;
static _Atomic int turn, next_out, out[LINE];
static long f2wait(void *a, unsigned long v, unsigned long mask, unsigned flags, void *t) { return syscall(455, a, v, mask, flags, t, CLOCK_MONOTONIC); }
static long f2wake(void *a, unsigned long mask, int k, unsigned flags) { return syscall(454, a, mask, k, flags); }
static int asleep(pid_t tid) { char p[64], b[256] = ""; snprintf(p, sizeof p, "/proc/self/task/%d/stat", tid); FILE *f = fopen(p, "r"); if (!f) return 0; if (!fgets(b, sizeof b, f)) b[0] = 0; fclose(f); char *c = strrchr(b, ')'); return c && c[2] == 'S'; }
static void *stands(void *a) {
    struct one *o = a;
    while (turn != o->at) usleep(200);
    if (o->prio) { struct sched_param p = { o->prio }; if (syscall(SYS_sched_setscheduler, 0, SCHED_RR, &p)) perror("sched_setscheduler"); }
    o->here = syscall(SYS_gettid);
    long r = o->how ? f2wait((void *)&door, 0, o->mask, 2 | FUTEX_PRIVATE_FLAG, 0) : fx((void *)&door, FUTEX_WAIT, 0, 0, 0, 0);
    if (r) printf("the wait says %ld, %d\n", r, errno);
    out[next_out++] = o->at;
    return 0;
}
static void stand(int how, int fast) {
    turn = -1; next_out = 0;
    for (int i = 0; i < LINE; i++) { line[i] = (struct one){ .how = how, .at = LINE - 1 - i, .mask = 1u << i }; line[i].prio = line[i].at == fast ? 5 : 0; pthread_create(&line[i].t, 0, stands, &line[i]); }
    for (int k = 0; k < LINE; k++) { struct one *o = &line[LINE - 1 - k]; turn = k; while (!o->here || !asleep(o->here)) usleep(200); }
}
static void leaves(int k) { for (int i = 0; next_out < k && i < 3000; i++) usleep(1000); }
static void order(void) {
    for (int how = 0; how < 2; how++) {
        int fast = getuid() ? -1 : 5;
        stand(how, fast);
        for (int k = 0; k < LINE; k++) { long r = how ? f2wake((void *)&door, ~0u, 1, 2 | FUTEX_PRIVATE_FLAG) : fx((void *)&door, FUTEX_WAKE, 1, 0, 0, 0); CHECK(r == 1, "wake says %ld", r); leaves(k + 1); }
        for (int i = 0; i < LINE; i++) pthread_join(line[i].t, 0);
        int want = 0, good = 1;
        for (int k = 0; k < LINE; k++) { int w = fast >= 0 && k == 0 ? fast : (want == fast ? ++want : want, want++); good &= out[k] == w; }
        CHECK(good, "they came out as %d %d %d %d %d %d %d %d", out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7]);
        CHECK(fx((void *)&door, FUTEX_WAKE, 9, 0, 0, 0) == 0, "somebody is there still");
    }
    /* sent on to another word they keep their order */
    stand(0, -1);
    long r = fx((void *)&door, FUTEX_CMP_REQUEUE, 2, (void *)4, (void *)&hall, 0); CHECK(r == 6, "requeue says %ld", r); leaves(2);
    r = fx((void *)&hall, FUTEX_WAKE, 1, 0, 0, 0); leaves(3); CHECK(r == 1 && out[2] == 2, "the first of those sent on: %ld, %d", r, out[2]);
    r = fx((void *)&hall, FUTEX_WAKE, 100, 0, 0, 0); CHECK(r == 3, "the others that were sent on: %ld", r);
    r = fx((void *)&door, FUTEX_WAKE, 100, 0, 0, 0); CHECK(r == 2, "those that stayed: %ld", r);
    for (int i = 0; i < LINE; i++) pthread_join(line[i].t, 0);
    /* futex2: masks, both words of a requeue, what is refused */
    stand(1, -1);
    r = f2wake((void *)&door, 1 << 3, 5, 2 | FUTEX_PRIVATE_FLAG); leaves(1); CHECK(r == 1 && out[0] == LINE - 1 - 3, "by its mask: %ld, %d", r, out[0]);
    struct { uint64_t val, addr; uint32_t flags, none; } two[2] = { { 0, (uintptr_t)&door, 2 | FUTEX_PRIVATE_FLAG, 0 }, { 0, (uintptr_t)&hall, 2 | FUTEX_PRIVATE_FLAG, 0 } };
    r = syscall(456, two, 0, 1, 100); CHECK(r == 7, "futex_requeue says %ld, %d", r, errno);
    r = f2wake((void *)&hall, ~0u, 100, 2 | FUTEX_PRIVATE_FLAG); CHECK(r == 6, "after futex_requeue: %ld", r);
    for (int i = 0; i < LINE; i++) pthread_join(line[i].t, 0);
    two[0].val = 1; CHECK(syscall(456, two, 0, 1, 1) == -1 && errno == EAGAIN, "futex_requeue with another value: %d", errno);
    CHECK(f2wait((void *)&door, 1, ~0u, 2, 0) == -1 && errno == EAGAIN, "futex_wait with another value: %d", errno);
    CHECK(f2wait((void *)&door, 0, 0, 2, 0) == -1 && errno == EINVAL, "futex_wait without a mask: %d", errno);
    CHECK(f2wait((void *)&door, 0, ~0u, 3, 0) == -1 && errno == EINVAL, "futex_wait with 64 bits: %d", errno);
    CHECK(f2wake((void *)8, ~0u, 1, 2) == -1 && errno == EFAULT, "futex_wake of nothing: %d", errno);
    struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); t.tv_nsec += 20000000; if (t.tv_nsec >= 1000000000) { t.tv_sec++; t.tv_nsec -= 1000000000; }
    CHECK(f2wait((void *)&door, 0, ~0u, 2, &t) == -1 && errno == ETIMEDOUT, "futex_wait with a time: %d", errno);
    /* whoever went away by itself is not counted */
    CHECK(fx((void *)&door, FUTEX_WAKE, 100, 0, 0, 0) == 0, "somebody is counted who went away");
}

int main(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    order();
    /* what each operation does, and its signed arguments */
    struct { int op, arg, cmp, cmparg; uint32_t from, to; } t[] = {
        { FUTEX_OP_SET, 5, FUTEX_OP_CMP_EQ, 1, 1, 5 }, { FUTEX_OP_ADD, 7, FUTEX_OP_CMP_EQ, 1, 1, 8 }, { FUTEX_OP_ADD, -1, FUTEX_OP_CMP_LT, 0, 9, 8 },
        { FUTEX_OP_OR, 6, FUTEX_OP_CMP_EQ, 1, 1, 7 }, { FUTEX_OP_ANDN, 3, FUTEX_OP_CMP_EQ, 7, 7, 4 }, { FUTEX_OP_XOR, 3, FUTEX_OP_CMP_EQ, 1, 1, 2 },
        { FUTEX_OP_OR | FUTEX_OP_OPARG_SHIFT, 31, FUTEX_OP_CMP_EQ, 1, 1, 0x80000001u },
    };
    for (unsigned i = 0; i < sizeof t / sizeof *t; i++) {
        word = t[i].from;
        long r = fx((void *)&other, FUTEX_WAKE_OP, 1, (void *)1, (void *)&word, FUTEX_OP(t[i].op, (t[i].arg & 0xfff), t[i].cmp, (t[i].cmparg & 0xfff)));
        CHECK(r == 0 && word == t[i].to, "operation %d: %ld, %#x instead of %#x", i, r, word, t[i].to);
    }
    /* threads add while the kernel sets and clears the top bit */
    pthread_t th[THREADS + 1];
    word = 0;
    for (int i = 0; i < THREADS; i++) pthread_create(&th[i], 0, adder, 0);
    go = 1;
    long ops = 0;
    while ((word & 0x7fffffff) < ADDS * THREADS / 10 * 9 && ops < 3000000) {
        fx((void *)&other, FUTEX_WAKE_OP, 1, (void *)1, (void *)&word, FUTEX_OP(ops & 1 ? FUTEX_OP_ANDN | FUTEX_OP_OPARG_SHIFT : FUTEX_OP_OR | FUTEX_OP_OPARG_SHIFT, 31, FUTEX_OP_CMP_EQ, 0));
        ops++;
    }
    for (int i = 0; i < THREADS; i++) pthread_join(th[i], 0);
    CHECK((word & 0x7fffffff) == ADDS * THREADS, "%u of %u additions left after %ld kernel operations", word & 0x7fffffff, ADDS * THREADS, ops);
    /* a main thread waits for all its helpers, over and over */
    for (int i = 0; i < THREADS; i++) pthread_create(&th[i], 0, helper, 0);
    int r = 0;
    for (; r < 20000; r++) { round_no = r + 1; if (acquire(THREADS)) break; }
    CHECK(r == 20000, "semaphore stuck in round %d with %#x", r, sem);
    stop = 1;
    if (bad) printf("FUTEX-BAD %d of %d\n", bad, n); else printf("FUTEX-OK %d/%d, %ld kernel operations\n", n, n, ops);
    return bad != 0;
}
