// What a program may do with files, descriptors and mappings, and what it must
// not: every call that takes a descriptor looks at how it was opened, a path
// needs search permission on each directory, a mapping ends where its object
// ends. Run as root:   rights [SECTION...]   (default: all)
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int bad, good;
static int is(int ok, const char *what) {
    int e = errno;
    if (ok) good++; else { bad++; printf("  FAILED %s (%s)\n", what, strerror(e)); }
    fflush(stdout);
    return ok;
}
/// The call is refused with this error.
#define NO(call, err) do { errno = 0; long r_ = (long)(call); is(r_ == -1 && errno == (err), #call " -> " #err); } while (0)
#define YES(call) do { errno = 0; is((long)(call) != -1, #call); } while (0)
#define IS(cond) is(!!(cond), #cond)

static long ms(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }

/// Run `f` as another user; what it counted is added here.
static void as(int uid, void (*f)(void)) {
    int p[2], n[2] = { 0, 0 };
    fflush(stdout);
    if (pipe(p)) exit(1);
    pid_t c = fork();
    if (!c) {
        good = bad = 0;
        if (uid && (setgroups(0, 0) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid))) _exit(1);
        f();
        n[0] = good; n[1] = bad;
        fflush(stdout);
        _exit(write(p[1], n, sizeof n) != sizeof n);
    }
    close(p[1]);
    if (read(p[0], n, sizeof n) != sizeof n) { n[1] = 1; printf("  FAILED the child of uid %d ended early\n", uid); }
    close(p[0]);
    waitpid(c, 0, 0);
    good += n[0]; bad += n[1];
}

static void put(const char *path, const char *text, int mode) {
    unlink(path);
    int f = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (f < 0 || write(f, text, strlen(text)) != (ssize_t)strlen(text) || fchmod(f, mode)) { perror(path); exit(1); }
    close(f);
}
static int holds(const char *path, const char *text) {
    char b[256] = "";
    int f = open(path, O_RDONLY), n = read(f, b, sizeof b - 1);
    close(f);
    return n == (int)strlen(text) && !memcmp(b, text, n);
}

// ------------------------------------------------------------ io_uring, one entry at a time

struct ring { int fd; char *sq; struct { uint8_t op, flags; uint16_t prio; int32_t fd; uint64_t off, addr; uint32_t len, rw; uint64_t data; uint8_t rest[24]; } *e; uint32_t *p; };
static struct ring ring(void) {
    static uint32_t p[30];
    struct ring r = { .p = p };
    memset(p, 0, sizeof p);
    r.fd = syscall(425, 4, p);
    r.sq = mmap(0, 65536 > 4096 ? 4096 : 65536, 3, MAP_SHARED, r.fd, 0);
    r.e = mmap(0, 4096, 3, MAP_SHARED, r.fd, 0x10000000);
    if (r.fd < 0 || r.sq == MAP_FAILED || r.e == MAP_FAILED) { perror("io_uring"); exit(1); }
    return r;
}
static int ring_do(struct ring *r, int op, int fd, void *buf, int len, uint64_t off, int fixed) {
    volatile uint32_t *tail = (void *)(r->sq + r->p[11]), *head = (void *)(r->sq + r->p[20]), *arr = (void *)(r->sq + r->p[16]);
    uint32_t i = *tail & 3;
    memset(&r->e[i], 0, 64);
    r->e[i].op = op; r->e[i].flags = fixed; r->e[i].fd = fd; r->e[i].addr = (uint64_t)buf; r->e[i].len = len; r->e[i].off = off;
    arr[i] = i;
    __sync_synchronize();
    *tail += 1;
    if (syscall(426, r->fd, 1, 1, 1, 0, 0) != 1) return -9999;
    int res = *(int *)(r->sq + r->p[25] + (*head & 7) * 16 + 8);
    *head += 1;
    return res;
}

// ------------------------------------------------------------ aio

struct iocb { uint64_t data; uint32_t key, rw; uint16_t op; int16_t prio; uint32_t fd; uint64_t buf, n; int64_t off; uint64_t r2; uint32_t flags, resfd; };
static long aio(int op, int fd, void *buf, size_t n, long off, int flags, int resfd) {
    unsigned long ctx = 0;
    struct iocb c = { .op = op, .fd = fd, .buf = (uint64_t)buf, .n = n, .off = off, .flags = flags, .resfd = resfd }, *l = &c;
    uint64_t ev[4] = { 0 };
    if (syscall(SYS_io_setup, 4, &ctx)) return -9999;
    long r = syscall(SYS_io_submit, ctx, 1, &l);
    int e = errno;
    if (r == 1) r = syscall(SYS_io_getevents, ctx, 1, 1, ev, 0) == 1 ? (long)ev[2] : -9998; else r = -e;
    syscall(SYS_io_destroy, ctx);
    return r;
}

// ------------------------------------------------------------ descriptors

#define F "/tmp/rights.file"
#define D "/tmp/rights.dir"

static void user_fds(void) {
    char b[64];
    int f = open("/etc/shadow", O_PATH);
    IS(f >= 0);
    NO(read(f, b, 8), EBADF);
    NO(pread(f, b, 8, 0), EBADF);
    NO(mmap(0, 4096, PROT_READ, MAP_PRIVATE, f, 0), EBADF);
    sprintf(b, "/proc/self/fd/%d", f);
    NO(open(b, O_RDONLY), EACCES);
    close(f);
    f = open("/etc/shadow", O_PATH | O_RDWR | O_TRUNC);
    IS(f >= 0);
    NO(pwrite(f, "x", 1, 0), EBADF);
    NO(ftruncate(f, 0), EBADF);
    close(f);
    f = open("/etc/passwd", O_RDONLY);
    IS(f >= 0);
    NO(pwrite(f, "x", 1, 0), EBADF);
    NO(pwritev(f, &(struct iovec){ "x", 1 }, 1, 0), EBADF);
    NO(writev(f, &(struct iovec){ "x", 1 }, 1), EBADF);
    NO(mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0), EACCES);
    close(f);
    // the memory of init
    f = open("/proc/1/mem", O_PATH);
    if (f >= 0) { NO(pread(f, b, 8, 0x400000), EBADF); NO(pwrite(f, b, 8, 0x400000), EBADF); close(f); }
}

static int given[2];
static void user_pipe(void) {
    char b[32];
    // root's pipe, the reading end inherited: that is no right to write
    sprintf(b, "/proc/self/fd/%d", given[0]);
    NO(open(b, O_WRONLY), EACCES);
    int p[2];
    YES(pipe(p));
    sprintf(b, "/proc/self/fd/%d", p[0]);
    int w = open(b, O_WRONLY);
    IS(w >= 0 && write(w, "own", 3) == 3);
    IS(read(p[0], b, 3) == 3);
}

static void descriptors(void) {
    char b[4096], c[16];
    struct iovec v = { "XXXX", 4 }, in = { c, 4 };
    struct stat st; struct statfs sf;
    int p[2];
    long o;
    put(F, "original", 0644);
    mkdir(D, 0755);
    int src = open("/etc/passwd", O_RDONLY);
    if (pipe(p)) exit(1);
    struct ring r = ring();

    // for reading only
    int f = open(F, O_RDONLY);
    NO(write(f, "XXXX", 4), EBADF);
    NO(pwrite(f, "XXXX", 4, 0), EBADF);
    NO(writev(f, &v, 1), EBADF);
    NO(pwritev(f, &v, 1, 0), EBADF);
    NO(syscall(SYS_pwritev2, f, &v, 1, 0, 0, 0), EBADF);
    NO(syscall(SYS_pwritev2, f, &v, 1, -1L, -1L, 0), EBADF);
    lseek(src, 0, SEEK_SET);
    NO(sendfile(f, src, 0, 4), EBADF);
    IS(lseek(src, 0, SEEK_CUR) == 0);
    o = 0; NO(syscall(SYS_copy_file_range, src, &o, f, 0L, 4L, 0), EBADF);
    IS(write(p[1], "pipe", 4) == 4);
    NO(splice(p[0], 0, f, 0, 4, 0), EBADF);
    IS(read(p[0], c, 4) == 4);
    NO(ftruncate(f, 0), EINVAL);
    NO(fallocate(f, 0, 0, 100), EBADF);
    NO(mmap(0, 4096, PROT_WRITE, MAP_SHARED, f, 0), EACCES);
    void *m = mmap(0, 4096, PROT_READ, MAP_SHARED, f, 0);
    IS(m != MAP_FAILED);
    NO(mprotect(m, 4096, PROT_READ | PROT_WRITE), EACCES);
    munmap(m, 4096);
    IS(aio(1, f, "XXXX", 4, 0, 0, 0) == -EBADF);
    IS(aio(8, f, &v, 1, 0, 0, 0) == -EBADF);
    IS(ring_do(&r, 23, f, "XXXX", 4, 0, 0) == -EBADF);
    IS(ring_do(&r, 2, f, &v, 1, 0, 0) == -EBADF);
    YES(syscall(427, r.fd, 2, &f, 1));
    IS(ring_do(&r, 23, 0, "XXXX", 4, 0, 1) == -EBADF);
    IS(ring_do(&r, 22, 0, c, 4, 0, 1) == 4 && !memcmp(c, "orig", 4));
    YES(syscall(427, r.fd, 3, 0, 0));
    IS(holds(F, "original"));
    IS(pread(f, c, 4, 0) == 4 && !memcmp(c, "orig", 4));
    IS(aio(0, f, c, 4, 4, 0, 0) == 4 && !memcmp(c, "inal", 4));
    close(f);

    // for writing only
    f = open(F, O_WRONLY);
    NO(read(f, c, 4), EBADF);
    NO(pread(f, c, 4, 0), EBADF);
    NO(readv(f, &in, 1), EBADF);
    NO(preadv(f, &in, 1, 0), EBADF);
    NO(syscall(SYS_preadv2, f, &in, 1, 0, 0, 0), EBADF);
    o = 0; NO(sendfile(p[1], f, &o, 4), EBADF);
    NO(splice(f, 0, p[1], 0, 4, 0), EBADF);
    int g = open(F ".2", O_CREAT | O_RDWR | O_TRUNC, 0600);
    NO(syscall(SYS_copy_file_range, f, 0L, g, 0L, 4L, 0), EBADF);
    NO(mmap(0, 4096, PROT_READ, MAP_PRIVATE, f, 0), EACCES);
    IS(aio(0, f, c, 4, 0, 0, 0) == -EBADF);
    IS(ring_do(&r, 22, f, c, 4, 0, 0) == -EBADF);
    IS(pwrite(f, "ORIG", 4, 0) == 4);
    IS(aio(1, f, "inal", 4, 4, 0, 0) == 4);
    IS(ring_do(&r, 23, f, "orig", 4, 0, 0) == 4);
    IS(holds(F, "original"));
    close(f);
    // (both bits: neither, only for ioctl)
    f = open(F, 3);
    if (f >= 0) { NO(read(f, c, 4), EBADF); NO(pwrite(f, "X", 1, 0), EBADF); close(f); }

    // only a name
    f = open(F, O_PATH | O_RDWR | O_TRUNC | O_CREAT);
    IS(f >= 0 && holds(F, "original"));
    IS((fcntl(f, F_GETFL) & 3) == 0 && fcntl(f, F_GETFL) & O_PATH);
    NO(read(f, c, 4), EBADF);
    NO(pread(f, c, 4, 0), EBADF);
    NO(readv(f, &in, 1), EBADF);
    NO(preadv(f, &in, 1, 0), EBADF);
    NO(write(f, "X", 1), EBADF);
    NO(pwrite(f, "X", 1, 0), EBADF);
    NO(writev(f, &v, 1), EBADF);
    NO(pwritev(f, &v, 1, 0), EBADF);
    NO(sendfile(p[1], f, 0, 4), EBADF);
    NO(sendfile(f, src, 0, 4), EBADF);
    NO(mmap(0, 4096, PROT_READ, MAP_PRIVATE, f, 0), EBADF);
    NO(mmap(0, 4096, PROT_WRITE, MAP_SHARED, f, 0), EBADF);
    NO(ftruncate(f, 0), EBADF);
    NO(fallocate(f, 0, 0, 100), EBADF);
    NO(lseek(f, 0, SEEK_SET), EBADF);
    NO(fsync(f), EBADF);
    NO(flock(f, LOCK_SH), EBADF);
    NO(ioctl(f, FIONREAD, c), EBADF);
    // (the library goes by the name when these are refused)
    NO(syscall(SYS_fchmod, f, 0600), EBADF);
    NO(syscall(SYS_fchown, f, 0, 0), EBADF);
    NO(fsetxattr(f, "user.x", "1", 1, 0), EBADF);
    NO(fgetxattr(f, "user.x", c, 1), EBADF);
    NO(fcntl(f, F_SETFL, 0), EBADF);
    struct pollfd pf = { f, POLLIN, 0 };
    IS(poll(&pf, 1, 0) == 1 && pf.revents == POLLNVAL);
    int ep = epoll_create1(0);
    NO(epoll_ctl(ep, EPOLL_CTL_ADD, f, &(struct epoll_event){ EPOLLIN, { 0 } }), EBADF);
    IS(aio(0, f, c, 4, 0, 0, 0) == -EBADF);
    IS(ring_do(&r, 22, f, c, 4, 0, 0) == -EBADF);
    NO(syscall(427, r.fd, 2, &f, 1), EBADF);
    NO(open(F ".none", O_PATH | O_CREAT, 0600), ENOENT);
    // what a name is good for
    IS(!fstat(f, &st) && st.st_size == 8);
    YES(fstatat(f, "", &st, AT_EMPTY_PATH));
    YES(fstatfs(f, &sf));
    YES(fchownat(f, "", 0, 0, AT_EMPTY_PATH));
    g = dup(f); IS(g >= 0); NO(read(g, c, 1), EBADF); close(g);
    g = fcntl(f, F_DUPFD_CLOEXEC, 50); IS(g >= 50); IS(fcntl(g, F_GETFD) == FD_CLOEXEC); YES(fcntl(g, F_SETFD, 0));
    IS(dup2(f, g) == g && !fstat(g, &st)); close(g);
    sprintf(b, "/proc/self/fd/%d", f);
    g = open(b, O_RDWR); IS(g >= 0 && read(g, c, 4) == 4 && !memcmp(c, "orig", 4)); close(g);
    // handed to another program
    int s[2]; union { char b[CMSG_SPACE(4)]; struct cmsghdr h; } u = { 0 };
    struct iovec one = { c, 1 };
    struct msghdr h = { .msg_iov = &one, .msg_iovlen = 1, .msg_control = u.b, .msg_controllen = sizeof u.b };
    YES(socketpair(AF_UNIX, SOCK_STREAM, 0, s));
    u.h = (struct cmsghdr){ .cmsg_len = CMSG_LEN(4), .cmsg_level = SOL_SOCKET, .cmsg_type = SCM_RIGHTS };
    memcpy(CMSG_DATA(&u.h), &f, 4);
    YES(sendmsg(s[0], &h, 0));
    memset(&u, 0, sizeof u); h.msg_controllen = sizeof u.b;
    YES(recvmsg(s[1], &h, 0));
    memcpy(&g, CMSG_DATA(&u.h), 4);
    IS(!fstat(g, &st) && st.st_size == 8); NO(pread(g, c, 1, 0), EBADF); close(g);
    close(f);
    f = open(D, O_PATH | O_DIRECTORY);
    NO(syscall(SYS_getdents64, f, b, sizeof b), EBADF);
    g = openat(f, "in", O_CREAT | O_RDWR, 0600); IS(g >= 0); close(g);
    YES(unlinkat(f, "in", 0));
    int cwd = open(".", O_RDONLY);
    YES(fchdir(f)); IS(getcwd(b, sizeof b) && !strcmp(b, D)); YES(fchdir(cwd)); close(cwd);
    close(f);
    unlink(F ".link"); YES(symlink("where", F ".link"));
    f = open(F ".link", O_PATH | O_NOFOLLOW);
    IS(f >= 0 && readlinkat(f, "", b, sizeof b) == 5);
    close(f); unlink(F ".link");
    f = open("/proc/self/exe", O_PATH | O_CLOEXEC);
    pid_t k = fork(); int w;
    if (!k) { char *a[] = { "rights", "nothing", 0 }; syscall(SYS_execveat, f, "", a, environ, AT_EMPTY_PATH); _exit(9); }
    waitpid(k, &w, 0); IS(w == 0);
    close(f);

    // a terminal that is named and forgotten is not hung up
    int t = open("/dev/ptmx", O_RDWR | O_NOCTTY), n = 0;
    ioctl(t, TIOCSPTLCK, &n); ioctl(t, TIOCGPTN, &n);
    sprintf(b, "/dev/pts/%d", n);
    int sl = open(b, O_RDWR | O_NOCTTY);
    IS(sl >= 0);
    for (int i = 0; i < 3; i++) { g = open(b, O_PATH); IS(g >= 0); close(g); }
    IS(write(sl, "alive", 5) == 5 && read(t, b, 5) == 5);
    pf = (struct pollfd){ t, POLLIN, 0 };
    IS(poll(&pf, 1, 0) == 0);
    close(sl); close(t);
    // so is a pipe
    sprintf(b, "/proc/self/fd/%d", p[1]);
    g = open(b, O_PATH); IS(g >= 0 && !fstat(g, &st) && S_ISFIFO(st.st_mode)); NO(write(g, "x", 1), EBADF); close(g);
    IS(write(p[1], "pipe", 4) == 4 && read(p[0], c, 4) == 4);

    // both ways by themselves
    uint64_t one8 = 1;
    int e = eventfd(0, 0);
    IS(writev(e, &(struct iovec){ &one8, 8 }, 1) == 8 && read(e, b, 8) == 8);
    IS(writev(s[0], &v, 1) == 4 && readv(s[1], &in, 1) == 4);
    IS(writev(p[1], &v, 1) == 4 && readv(p[0], &in, 1) == 4);
    NO(write(p[0], "x", 1), EBADF); NO(read(p[1], c, 1), EBADF);
    NO(writev(p[0], &v, 1), EBADF); NO(readv(p[1], &in, 1), EBADF);
    // aio tells an event counter, and nothing else
    IS(aio(0, src, c, 4, 0, 1, e) == 4 && read(e, b, 8) == 8);
    IS(aio(0, src, c, 4, 0, 1, src) == -EINVAL);
    IS(aio(0, src, c, 4, 0, 1, 900) == -EBADF);

    as(1000, user_fds);
    if (pipe(given)) exit(1);
    as(1000, user_pipe);
    unlink(F); unlink(F ".2"); rmdir(D);
}

// ------------------------------------------------------------

static const struct { const char *name; void (*f)(void); } SECTIONS[] = {
    { "descriptors", descriptors },
};

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "nothing")) return 0;
    signal(SIGPIPE, SIG_IGN);
    for (unsigned i = 0; i < sizeof SECTIONS / sizeof *SECTIONS; i++) {
        int want = argc < 2;
        for (int k = 1; k < argc; k++) want |= !strcmp(argv[k], SECTIONS[i].name);
        if (!want) continue;
        int g = good, b = bad;
        SECTIONS[i].f();
        printf("%s: %d right, %d wrong\n", SECTIONS[i].name, good - g, bad - b);
        fflush(stdout);
    }
    printf("RIGHTS %s\n", bad ? "BAD" : "GOOD");
    return bad != 0;
}
