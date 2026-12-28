/* shutrd: shutdown() by one thread ends the read, the write, the accept or the connect that another one waits in, on every
 * kind of socket. Firefox stops the helpers of its sandbox that way, servers the thread that accepts: where the thread stays
 * asleep, the program does not end. Expected values are Linux's (but for the writer of datagrams: Linux lets it sleep until
 * something else wakes it). */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static int bad, polls;
static void is(const char *kind, const char *what, long got, long want) {
    if (got != want) { bad++; printf("BAD %s, %s: %ld, expected %ld\n", kind, what, got, want); }
}
#define CALL(x) ({ errno = 0; long r_ = (x); r_ < 0 ? -(long)errno : r_; })
#define ALL (POLLIN | POLLOUT | POLLRDHUP)
static long events(int fd) { struct pollfd q = { fd, ALL, 0 }; poll(&q, 1, 0); return q.revents; }

static volatile long back;
static void *reader(void *p) {
    int fd = *(int *)p; char b[64]; struct iovec v = { b, sizeof b }; struct msghdr m = { .msg_iov = &v, .msg_iovlen = 1 };
    struct pollfd q = { fd, POLLIN, 0 };
    if (polls) { long r = CALL(poll(&q, 1, -1)); back = r == 1 ? q.revents & POLLIN : r; }
    else back = CALL(recvmsg(fd, &m, 0));
    return NULL;
}
static void *all_of_it(void *p) { static char b[4096]; back = CALL(recv(*(int *)p, b, sizeof b, MSG_WAITALL)); return NULL; }
static void *writer(void *p) { static char b[2000]; long r; while ((r = CALL(send(*(int *)p, b, sizeof b, MSG_NOSIGNAL))) > 0) { } back = r; return NULL; }
static void *taker(void *p) { back = CALL(accept(*(int *)p, 0, 0)); return NULL; }
static struct sockaddr_in a = { .sin_family = AF_INET };
static socklen_t l = sizeof a;
static void *caller(void *p) { back = CALL(connect(*(int *)p, (void *)&a, sizeof a)); return NULL; }

/* A thread waits in `f` with `fd`; `other` is shut down. */
static void ends(const char *kind, const char *what, void *(*f)(void *), int fd, int other, int how, long want) {
    pthread_t t; back = -1000; pthread_create(&t, NULL, f, &fd); usleep(100000); is(kind, "asleep", back, -1000);
    is(kind, "shutdown", CALL(shutdown(other, how)), 0);
    for (int i = 0; i < 100 && back == -1000; i++) usleep(10000);
    is(kind, what, back, want);
    if (back != -1000) pthread_join(t, NULL);
}
static int listener(int backlog) {
    int s = socket(AF_INET, SOCK_STREAM, 0); a.sin_port = 0; a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind(s, (void *)&a, sizeof a); listen(s, backlog); getsockname(s, (void *)&a, &l); return s;
}
static void ip(int *s, int tcp) {
    if (tcp) { int g = listener(4); s[1] = socket(AF_INET, SOCK_STREAM, 0); connect(s[1], (void *)&a, sizeof a); s[0] = accept(g, 0, 0); close(g); return; }
    for (int i = 0; i < 2; i++) { s[i] = socket(AF_INET, SOCK_DGRAM, 0); a.sin_port = 0; a.sin_addr.s_addr = htonl(INADDR_LOOPBACK); bind(s[i], (void *)&a, sizeof a); }
    for (int i = 0; i < 2; i++) { getsockname(s[i], (void *)&a, &l); connect(s[!i], (void *)&a, sizeof a); }
}
static const struct { const char *name; int type, tcp; } kinds[] = { { "stream", SOCK_STREAM, 0 }, { "seqpacket", SOCK_SEQPACKET, 0 }, { "datagram", SOCK_DGRAM, 0 }, { "udp", 0, 0 }, { "tcp", 0, 1 } };
static void two(int i, int *s) { if (kinds[i].type) is(kinds[i].name, "pair", CALL(socketpair(AF_UNIX, kinds[i].type, 0, s)), 0); else ip(s, kinds[i].tcp); }

static void readers(int i) {
    const char *k = kinds[i].name; int s[2], u[2], t = kinds[i].type, tcp = kinds[i].tcp, end = tcp || t == SOCK_STREAM || t == SOCK_SEQPACKET; char b[8];
    for (polls = 0; polls < 2; polls++) for (int how = SHUT_RD; how <= SHUT_RDWR; how += SHUT_RDWR) {
        two(i, s); ends(k, polls ? "poll" : "the read", reader, s[0], s[0], how, polls ? POLLIN : 0); close(s[0]); close(s[1]);
    }
    two(i, s); is(k, "write", CALL(write(s[1], "abc", 3)), 3); if (!t) usleep(20000); shutdown(s[0], SHUT_RD);
    is(k, "what was there", CALL(recv(s[0], b, sizeof b, MSG_DONTWAIT)), 3);
    /* (datagrams have no end: who does not wait is told that there is nothing) */
    is(k, "then", CALL(recv(s[0], b, sizeof b, MSG_DONTWAIT)), end ? 0 : -EAGAIN);
    if (t) is(k, "the other side writes", CALL(send(s[1], "x", 1, MSG_NOSIGNAL)), -EPIPE);
    is(k, "its events", events(s[0]), ALL);
    shutdown(s[0], SHUT_WR); is(k, "both ways", events(s[0]) & ~POLLOUT, POLLIN | POLLRDHUP | POLLHUP);
    if (t) is(k, "the other side", events(s[1]), t == SOCK_DGRAM ? POLLOUT : ALL | POLLHUP);
    int e = epoll_create1(0); struct epoll_event ev = { EPOLLIN | EPOLLET, { 0 } }; two(i, u);
    epoll_ctl(e, EPOLL_CTL_ADD, u[0], &ev); is(k, "epoll before", CALL(epoll_wait(e, &ev, 1, 0)), 0); shutdown(u[0], SHUT_RD);
    is(k, "epoll after", CALL(epoll_wait(e, &ev, 1, 1000)), 1); is(k, "epoll once", CALL(epoll_wait(e, &ev, 1, 50)), 0);
    close(e); close(u[0]); close(u[1]); close(s[0]); close(s[1]);
    if (tcp || t == SOCK_STREAM) { two(i, s); write(s[1], "abc", 3); usleep(20000); ends(k, "MSG_WAITALL", all_of_it, s[0], s[0], SHUT_RD, 3); close(s[0]); close(s[1]); }
}
static void writers(int i) {
    const char *k = kinds[i].name; int s[2];
    two(i, s); ends(k, "a write, its own side", writer, s[0], s[0], SHUT_WR, -EPIPE); is(k, "events of a writer", events(s[0]) & POLLOUT, POLLOUT); close(s[0]); close(s[1]);
    if (kinds[i].type) { two(i, s); ends(k, "a write, the other side", writer, s[0], s[1], SHUT_RD, -EPIPE); is(k, "events of a writer", events(s[0]) & POLLOUT, POLLOUT); close(s[0]); close(s[1]); }
}
static int client(void) { int c = socket(AF_INET, SOCK_STREAM, 0); is("tcp", "connect", CALL(connect(c, (void *)&a, sizeof a)), 0); return c; }
static void servers(void) {
    char b[8]; int c, g;
    for (int how = SHUT_RD; how <= SHUT_RDWR; how += SHUT_RDWR) {
        g = listener(4); ends("tcp", "accept", taker, g, g, how, -EINVAL); is("tcp", "accept again", CALL(accept(g, 0, 0)), -EINVAL); is("tcp", "a server that was", events(g) & (POLLIN | POLLHUP), POLLHUP);
        c = socket(AF_INET, SOCK_STREAM, 0); is("tcp", "nobody listens", CALL(connect(c, (void *)&a, sizeof a)), -ECONNREFUSED); close(c);
        is("tcp", "listen again", CALL(listen(g, 4)), 0); c = client(); int x = accept(g, 0, 0); is("tcp", "and accept", x >= 0, 1); close(x); close(c); close(g);
    }
    g = listener(4); c = client(); is("tcp", "SHUT_RD, one waits", CALL(shutdown(g, SHUT_RD)), 0); is("tcp", "that one", CALL(read(c, b, 1)), -ECONNRESET); close(c); close(g);
    g = listener(4); is("tcp", "SHUT_WR", CALL(shutdown(g, SHUT_WR)), 0); c = client(); int x = accept(g, 0, 0); is("tcp", "listens still", x >= 0, 1); close(x); close(c); close(g);
    /* the server is behind: the second handshake does not end */
    g = listener(0); c = client(); usleep(20000); x = socket(AF_INET, SOCK_STREAM, 0); ends("tcp", "connect", caller, x, x, SHUT_RDWR, -ECONNRESET); close(x); close(c); close(g);
    x = socket(AF_INET, SOCK_STREAM, 0); is("tcp", "without a connection", CALL(shutdown(x, SHUT_RDWR)), -ENOTCONN); is("tcp", "no such way", CALL(shutdown(x, 3)), -EINVAL); close(x);
    x = socket(AF_INET, SOCK_DGRAM, 0); is("udp", "without a connection", CALL(shutdown(x, SHUT_RDWR)), -ENOTCONN); close(x);
    for (int i = 0; i < 2; i++) {
        struct sockaddr_un n = { .sun_family = AF_UNIX }; strcpy(n.sun_path + 1, "shutrd"); int t = kinds[i].type; const char *k = kinds[i].name;
        g = socket(AF_UNIX, t, 0); is(k, "bind", CALL(bind(g, (void *)&n, sizeof n)), 0); listen(g, 4); ends(k, "accept", taker, g, g, i ? SHUT_RD : SHUT_RDWR, -EINVAL);
        is(k, "events of a server", events(g) & ~POLLOUT, POLLIN | POLLRDHUP | (i ? 0 : POLLHUP)); c = socket(AF_UNIX, t, 0); is(k, "nobody accepts", CALL(connect(c, (void *)&n, sizeof n)), -ECONNREFUSED);
        fcntl(g, F_SETFL, O_NONBLOCK); is(k, "accept without waiting", CALL(accept(g, 0, 0)), -EAGAIN); close(g);
        g = socket(AF_UNIX, t, 0); bind(g, (void *)&n, sizeof n); listen(g, 4); is(k, "connect", CALL(connect(c, (void *)&n, sizeof n)), 0); shutdown(g, SHUT_RD);
        x = accept(g, 0, 0); is(k, "one that waited", x >= 0, 1); is(k, "then", CALL(accept(g, 0, 0)), -EINVAL); close(x); close(c); close(g);
    }
}

int main(void) {
    for (int i = 0; i < 5; i++) { readers(i); if (kinds[i].type || kinds[i].tcp) writers(i); }
    servers();
    puts(bad ? "shutrd: FAILED" : "shutrd: ok");
    return bad != 0;
}
