/* shutrd: shutdown(SHUT_RD) ends a read that another thread waits in, on every kind of socket. Firefox stops the helpers
 * of its sandbox that way: where the thread stays asleep, the browser does not end. Expected values are Linux's. */
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

static int bad, polls;
static void is(const char *kind, const char *what, long got, long want) {
    if (got != want) { bad++; printf("BAD %s, %s: %ld, expected %ld\n", kind, what, got, want); }
}
#define CALL(x) ({ errno = 0; long r_ = (x); r_ < 0 ? -(long)errno : r_; })

static volatile long back;
static void *reader(void *p) {
    int fd = *(int *)p; char b[64]; struct iovec v = { b, sizeof b }; struct msghdr m = { .msg_iov = &v, .msg_iovlen = 1 };
    struct pollfd q = { fd, POLLIN, 0 };
    if (polls) { long r = CALL(poll(&q, 1, -1)); back = r == 1 ? q.revents & POLLIN : r; }
    else back = CALL(recvmsg(fd, &m, 0));
    return NULL;
}
static void woken(const char *kind, int fd, int how, long want) {
    pthread_t t; back = -1000; pthread_create(&t, NULL, reader, &fd); usleep(100000); is(kind, "asleep", back, -1000);
    long r = CALL(shutdown(fd, how)); if (r != -ENOTCONN) is(kind, "shutdown", r, 0);
    for (int i = 0; i < 100 && back == -1000; i++) usleep(10000);
    is(kind, polls ? "poll" : "the read", back, want);
    if (back != -1000) pthread_join(t, NULL);
}
static void udp(int *s) {
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) }; socklen_t l = sizeof a;
    for (int i = 0; i < 2; i++) { s[i] = socket(AF_INET, SOCK_DGRAM, 0); a.sin_port = 0; bind(s[i], (void *)&a, sizeof a); }
    for (int i = 0; i < 2; i++) { getsockname(s[i], (void *)&a, &l); connect(s[!i], (void *)&a, sizeof a); }
}

int main(void) {
    static const struct { const char *name; int type; } kinds[] = { { "stream", SOCK_STREAM }, { "seqpacket", SOCK_SEQPACKET }, { "datagram", SOCK_DGRAM }, { "udp", 0 } };
    for (int i = 0; i < 4; i++) {
        const char *k = kinds[i].name; int s[2], t = kinds[i].type; char b[8];
        for (polls = 0; polls < 2; polls++) for (int how = SHUT_RD; how <= SHUT_RDWR; how += SHUT_RDWR) {
            if (t) is(k, "pair", CALL(socketpair(AF_UNIX, t, 0, s)), 0); else udp(s);
            woken(k, s[0], how, polls ? POLLIN : 0); close(s[0]); close(s[1]);
        }
        if (t) socketpair(AF_UNIX, t, 0, s); else udp(s);
        is(k, "write", CALL(write(s[1], "abc", 3)), 3); if (!t) usleep(20000); shutdown(s[0], SHUT_RD);
        is(k, "what was there", CALL(recv(s[0], b, sizeof b, MSG_DONTWAIT)), 3);
        // (datagrams have no end: who does not wait is told that there is nothing)
        is(k, "then", CALL(recv(s[0], b, sizeof b, MSG_DONTWAIT)), t == SOCK_DGRAM || !t ? -EAGAIN : 0);
        if (t) is(k, "the other side writes", CALL(send(s[1], "x", 1, MSG_NOSIGNAL)), -EPIPE);
        struct pollfd q = { s[0], POLLIN | POLLOUT | POLLRDHUP, 0 }; poll(&q, 1, 0); is(k, "its events", q.revents, POLLIN | POLLOUT | POLLRDHUP);
        shutdown(s[0], SHUT_WR); q.revents = 0; poll(&q, 1, 0); is(k, "both ways", q.revents & (POLLIN | POLLRDHUP | POLLHUP), POLLIN | POLLRDHUP | POLLHUP);
        int e = epoll_create1(0); struct epoll_event ev = { EPOLLIN | EPOLLET, { 0 } }; int u[2]; if (t) socketpair(AF_UNIX, t, 0, u); else udp(u);
        epoll_ctl(e, EPOLL_CTL_ADD, u[0], &ev); is(k, "epoll before", CALL(epoll_wait(e, &ev, 1, 0)), 0); shutdown(u[0], SHUT_RD);
        is(k, "epoll after", CALL(epoll_wait(e, &ev, 1, 1000)), 1); is(k, "epoll once", CALL(epoll_wait(e, &ev, 1, 50)), 0);
        close(e); close(u[0]); close(u[1]); close(s[0]); close(s[1]);
    }
    puts(bad ? "shutrd: FAILED" : "shutrd: ok");
    return bad != 0;
}
