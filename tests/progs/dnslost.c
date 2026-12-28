/* The first question for a name gets lost: how long until the second? With the `options` line of the system's own
 * /etc/resolv.conf and a name server of ours (127.0.0.77) that leaves the first question of each kind without an answer.
 * As root:  dnslost   (says how many ms; fails above 1500)
 *           dnslost dead   (no question is ever answered: given up after five seconds) */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netdb.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <time.h>
#include <unistd.h>
static int s, dead;
static void *serve(void *a) {
    int seen[2] = { 0, 0 };
    for (;;) {
        unsigned char q[600]; struct sockaddr_in f; socklen_t l = sizeof f; int n = recvfrom(s, q, 512, 0, (void *)&f, &l), i = 12; if (n < 17) continue;
        while (i < n && q[i]) i += q[i] + 1; int v6 = q[i + 2] == 28; if (!seen[v6]++ || dead) continue;
        q[2] = 0x81; q[3] = 0x80; q[7] = !v6; q[11] = 0; n = i + 5; if (!v6) { memcpy(q + n, "\xc0\x0c\0\1\0\1\0\0\0\5\0\4\x0a\1\2\3", 16); n += 16; } sendto(s, q, n, 0, (void *)&f, l);
    }
    return a;
}
int main(int c, char **v) {
    (void)v; dead = c > 1;
    char line[256], all[600] = "nameserver 127.0.0.77\n"; FILE *f = fopen("/etc/resolv.conf", "r"); while (f && fgets(line, sizeof line, f)) if (!strncmp(line, "options", 7) && strlen(all) < 300) strcat(all, line);
    if (f) fclose(f); if (unshare(CLONE_NEWNS) || mount(0, "/", 0, MS_REC | MS_PRIVATE, 0)) { perror("unshare"); return 2; }
    if (!(f = fopen("/tmp/dnslost.conf", "w"))) return 2; fputs(all, f); fclose(f); if (mount("/tmp/dnslost.conf", "/etc/resolv.conf", 0, MS_BIND, 0)) { perror("mount"); return 2; } unlink("/tmp/dnslost.conf");
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(53) }; inet_aton("127.0.0.77", &a.sin_addr); s = socket(AF_INET, SOCK_DGRAM, 0); if (bind(s, (void *)&a, sizeof a)) { perror("bind"); return 2; }
    pthread_t t; pthread_create(&t, 0, serve, 0); struct addrinfo *r = 0, h = { .ai_socktype = SOCK_STREAM }; struct timespec x, y; clock_gettime(CLOCK_MONOTONIC, &x);
    int e = getaddrinfo("lost.example", "80", &h, &r); clock_gettime(CLOCK_MONOTONIC, &y); long ms = (y.tv_sec - x.tv_sec) * 1000 + (y.tv_nsec - x.tv_nsec) / 1000000; int ok = dead ? e && ms > 4500 && ms < 6500 : !e && r && ((struct sockaddr_in *)r->ai_addr)->sin_addr.s_addr == htonl(0x0a010203) && ms < 1500;
    printf("dnslost: %s after %ld ms: %s\n", e ? gai_strerror(e) : "an address", ms, ok ? "ok" : "FAILED"); return !ok;
}
