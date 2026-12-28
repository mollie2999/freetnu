/* Who gets how much of the processors: equal tasks the same, nice and
 * SCHED_IDLE as they should, and nobody more because he slept, starts many
 * programs or wakes up often. Ends with FAIR-OK. As root (nice, groups). */
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

typedef long long ns_t;
#define MS 1000000ll
#define MOST 64
static int bad, cpus;
#define OK(c, ...) do { int _c = (c); printf("%s ", _c ? "ok  " : "FAIL"); printf(__VA_ARGS__); puts(""); bad += !_c; } while (0)
static ns_t at(clockid_t c) { struct timespec t; clock_gettime(c, &t); return t.tv_sec * 1000000000ll + t.tv_nsec; }
static ns_t now(void) { return at(CLOCK_MONOTONIC); }
static struct { volatile int go; volatile ns_t from[MOST], had[MOST]; } *S;
static pid_t kid[MOST]; static int kids;

static void pin(int cpu) { cpu_set_t s; CPU_ZERO(&s); CPU_SET(cpu, &s); sched_setaffinity(0, sizeof s, &s); }
static int policy(int p) { int prio = 0; return syscall(SYS_sched_setscheduler, 0, p, &prio); }
/* one that computes, on processor `cpu` (-1: any); `f` first */
#define HOG(cpu, ...) do { int i = kids++; if (!(kid[i] = fork())) { if ((cpu) >= 0) pin(cpu); __VA_ARGS__; while (!S->go) usleep(1000); S->from[i] = at(CLOCK_PROCESS_CPUTIME_ID); \
    for (;;) { for (volatile int k = 0; k < 20000; k++) ; S->had[i] = at(CLOCK_PROCESS_CPUTIME_ID) - S->from[i]; } } } while (0)
static double had[MOST], sum, least, most;
static void run(int ms) {
    usleep(100000); S->go = 1; usleep(ms * 1000); for (int i = 0; i < kids; i++) had[i] = S->had[i] / 1e6;
    for (int i = 0; i < kids; i++) { kill(kid[i], SIGKILL); waitpid(kid[i], 0, 0); }
    sum = 0; least = 1e9; most = 0; for (int i = 0; i < kids; i++) { sum += had[i]; if (had[i] < least) least = had[i]; if (had[i] > most) most = had[i]; }
    kids = 0; S->go = 0; memset((void *)S->had, 0, sizeof S->had);
}
static int cmp(const void *a, const void *b) { ns_t x = *(ns_t *)a, y = *(ns_t *)b; return (x > y) - (x < y); }
static void put(const char *p, const char *t) { FILE *f = fopen(p, "w"); if (f) { fputs(t, f); fclose(f); } else { printf("%s: %s\n", p, strerror(errno)); bad++; } }

int main(void) {
    setvbuf(stdout, 0, _IOLBF, 0); cpus = sysconf(_SC_NPROCESSORS_ONLN); if (cpus > MOST / 3) cpus = MOST / 3;
    S = mmap(0, sizeof *S, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    for (int i = 0; i < cpus * 3; i++) HOG(-1); run(4000);
    OK(least > 0.6 * most, "%d equal ones: %.0f to %.0f ms", cpus * 3, least, most);
    if (cpus > 1) { for (int i = 0; i < cpus + 1; i++) HOG(-1); run(5000); OK(least > 0.6 * most, "one more than processors: %.0f to %.0f ms", least, most); }
    HOG(0); HOG(0, nice(5)); run(3000); double r = had[0] / had[1];
    OK(r > 2.2 && r < 4.2, "nice 0 and 5: %.2f times as much (3.05)", r);
    HOG(0, nice(-5)); HOG(0); HOG(0); run(3000); r = had[0] / ((had[1] + had[2]) / 2);
    OK(r > 2.2 && r < 4.2, "nice -5 beside two: %.2f times as much (3.05)", r);
    HOG(0); HOG(0, policy(SCHED_IDLE)); run(2000); OK(had[1] < 0.05 * had[0] && had[1] > 0, "SCHED_IDLE: %.1f of %.0f ms", had[1], sum);
    HOG(0); HOG(0); HOG(0, nice(19)); run(3000); OK(had[2] > 0 && had[2] < 0.06 * sum, "nice 19: %.1f of %.0f ms", had[2], sum);
    /* a long sleep gives no right to more than a moment */
    HOG(0); HOG(0, while (!S->go) usleep(1000); usleep(1500000)); run(1900);
    OK(had[1] < 0.62 * 400 && had[1] > 0.3 * 400, "after a long sleep: %.0f of 400 ms", had[1]);
    /* nor many short ones: it computes for 3 ms, sleeps for a moment, and so on */
    HOG(0); { int i = kids++; if (!(kid[i] = fork())) { pin(0); while (!S->go) usleep(1000); ns_t c0 = at(CLOCK_PROCESS_CPUTIME_ID); for (;;) { ns_t c = at(CLOCK_PROCESS_CPUTIME_ID); while (at(CLOCK_PROCESS_CPUTIME_ID) - c < 3 * MS) {} S->had[i] = at(CLOCK_PROCESS_CPUTIME_ID) - c0; usleep(100); } } }
    run(3000); OK(had[0] > 0.38 * sum, "beside one that wakes up all the time: %.0f of %.0f ms", had[0], sum);
    /* nor many children */
    HOG(0); { int i = kids++; if (!(kid[i] = fork())) { pin(0); setpgid(0, 0); while (!S->go) usleep(1000); for (;;) { if (!fork()) { ns_t c = now(); while (now() - c < 2 * MS) {} _exit(0); } while (waitpid(-1, 0, WNOHANG) > 0) {} } } }
    usleep(1000); pid_t g = kid[kids - 1]; usleep(100000); S->go = 1; usleep(1500000); double h = S->had[0] / 1e6; kill(-g, SIGKILL); kill(g, SIGKILL); run(1);
    OK(h > 60, "beside one that starts programs without end: %.0f of 1500 ms", h);
    /* one that gives way gets little beside one that does not */
    HOG(0); { int i = kids++; if (!(kid[i] = fork())) { pin(0); while (!S->go) usleep(1000); S->from[i] = at(CLOCK_PROCESS_CPUTIME_ID); for (;;) { sched_yield(); S->had[i] = at(CLOCK_PROCESS_CPUTIME_ID) - S->from[i]; } } }
    run(1500); OK(had[0] > 0.8 * sum, "beside one that yields: %.0f of %.0f ms", had[0], sum);
    /* who sleeps is let in at once, on a processor that is busy, too */
    for (int i = 0; i < 2; i++) HOG(0); { cpu_set_t all; sched_getaffinity(0, sizeof all, &all); pin(0); S->go = 1; usleep(50000); static ns_t v[200];
        for (int i = 0; i < 200; i++) { ns_t e = now() + 5 * MS; struct timespec t = { e / 1000000000, e % 1000000000 }; clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, 0); v[i] = now() - e; }
        qsort(v, 200, sizeof *v, cmp); sched_setaffinity(0, sizeof all, &all); run(1); OK(v[100] < 2 * MS && v[180] < 8 * MS, "a sleeper beside two that compute: %.2f ms late, nine of ten times less than %.2f", v[100] / 1e6, v[180] / 1e6); }
    /* control groups */
    if (!mkdir("/sys/fs/cgroup/fair1", 0755) && !mkdir("/sys/fs/cgroup/fair2", 0755)) {
        put("/sys/fs/cgroup/fair2/cpu.weight", "300"); char n[16];
        HOG(0, snprintf(n, sizeof n, "%d", getpid()); put("/sys/fs/cgroup/fair1/cgroup.procs", n)); HOG(0, snprintf(n, sizeof n, "%d", getpid()); put("/sys/fs/cgroup/fair2/cgroup.procs", n));
        run(3000); r = had[1] / had[0]; OK(r > 2.2 && r < 4, "groups of weight 100 and 300: %.2f times as much", r); rmdir("/sys/fs/cgroup/fair1"); rmdir("/sys/fs/cgroup/fair2");
    } else printf("ok   no control groups here (%s)\n", strerror(errno));
    puts(bad ? "FAIR-BAD" : "FAIR-OK"); return bad != 0;
}
