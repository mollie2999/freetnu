/* deadmem: the memory of a program that has ended is free at once, not when its parent asks how it ended. (A browser asks
 * late: with memory short, one program after the other was ended for want of what the first had already given up.) */
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define MB (1 << 20)
static int bad;
static long mem(void) {
    char l[128]; long k = -1; FILE *f = fopen("/proc/meminfo", "r");
    while (fgets(l, sizeof l, f)) if (sscanf(l, "MemFree: %ld", &k) == 1) break;
    fclose(f); return k / 1024;
}
static void ok(const char *what, int good) { if (!good) bad++; printf("deadmem: %s: %s\n", what, good ? "ok" : "FAILED"); }
static char *fill(long n) { char *p = mmap(0, n, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); for (long i = 0; i < n; i += 4096) p[i] = 7; return p; }

static char *held;
static void *late(void *p) {
    (void)p; usleep(300000); long s = 0; for (long i = 0; i < 50 * MB; i += 4096) s += held[i];
    exit(s == 7L * (50 * MB / 4096) ? 5 : 6);
}

int main(void) {
    int n = 200, st; siginfo_t i; long was = mem();
    pid_t c = fork();
    if (!c) { fill((long)n * MB); if (getppid() == 1) pause(); _exit(3); }
    waitid(P_PID, c, &i, WEXITED | WNOWAIT);
    long now = 0; for (int k = 0; k < 50; k++) { now = mem(); if (now > was - n / 4) break; usleep(20000); }
    printf("deadmem: %ld MB free before, %ld after\n", was, now);
    ok("free before anybody asked", now > was - n / 4);
    char path[64], l[128] = ""; snprintf(path, sizeof path, "/proc/%d/status", c); FILE *f = fopen(path, "r"); int z = 0;
    while (f && fgets(l, sizeof l, f)) if (!strncmp(l, "State:\tZ", 8)) z = 1;
    if (f) fclose(f);
    ok("it is still listed", z);
    ok("how it ended", waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 3);
    /* killed instead */
    int p[2]; char b; pipe(p); c = fork(); if (!c) { fill((long)n * MB); write(p[1], "x", 1); pause(); _exit(0); }
    read(p[0], &b, 1);
    long full = mem(); kill(c, SIGKILL); waitid(P_PID, c, &i, WEXITED | WNOWAIT);
    for (int k = 0; k < 50; k++) { now = mem(); if (now > was - n / 4) break; usleep(20000); }
    printf("deadmem: %ld MB free, %ld after the kill\n", full, now);
    ok("killed", full < was - n / 2 && now > was - n / 4 && waitpid(c, &st, 0) == c && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL);
    /* the first thread ends, the others go on and need the memory */
    c = fork(); if (!c) { pthread_t t; held = fill(50 * MB); pthread_create(&t, 0, late, 0); syscall(SYS_exit, 0); }
    ok("the first thread ended before the others", waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 5);
    return bad != 0;
}
