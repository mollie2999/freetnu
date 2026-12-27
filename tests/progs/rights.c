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
#include <sys/prctl.h>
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

// ------------------------------------------------------------ mappings

/// The child's end by a signal, 0 if it lived.
static int dies(void (*f)(void *), void *arg) {
    int st;
    fflush(stdout);
    pid_t c = fork();
    if (!c) { f(arg); _exit(0); }
    waitpid(c, &st, 0);
    return WIFSIGNALED(st) ? WTERMSIG(st) : 0;
}
/// Why it is not executed; 0: it is.
static int exec_error(const char *path) {
    int st;
    fflush(stdout);
    pid_t c = fork();
    if (!c) { execl(path, path, (char *)0); _exit(errno); }
    waitpid(c, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}
static void touch(void *p) { (void)*(volatile char *)p; }

#define MAP(len, prot, flags, fd, off) syscall(SYS_mmap, 0L, (long)(len), (long)(prot), (long)(flags), (long)(fd), (long)(off))

static void mappings(void) {
    char *m, *n;
    // the frame buffer: its own pages, however the mapping is made or changed
    int f = open("/dev/fb0", O_RDWR), g;
    if (f >= 0) {
        char fix[256] = { 0 };
        YES(ioctl(f, 0x4602, fix));
        long size = (*(uint32_t *)(fix + 24) + 4095L) & ~4095L;
        IS(size > 4096);
        YES(m = (char *)MAP(size, 1, MAP_SHARED, f, 0));
        if (m != MAP_FAILED) munmap(m, size);
        NO(MAP(size + (2 << 20), 3, MAP_SHARED, f, 0), EINVAL);
        NO(MAP(4096, 3, MAP_SHARED, f, size + (2 << 20)), EINVAL);
        NO(MAP(4096, 3, MAP_SHARED, f, 0x100000000), EINVAL);
        NO(MAP(4096, 3, MAP_SHARED, f, -4096L), EOVERFLOW);
        YES(m = (char *)MAP(8192, 1, MAP_SHARED, f, 0));
        NO(syscall(SYS_mremap, m, 8192, size + (2 << 20), MREMAP_MAYMOVE, 0), EFAULT);
        NO(syscall(SYS_mremap, m, 8192, 12288, 0, 0), EFAULT);
        NO(syscall(SYS_mremap, m + 4096, 4096, 8192, MREMAP_MAYMOVE, 0), EFAULT);
        YES(syscall(SYS_mremap, m, 8192, 4096, 0, 0));
        munmap(m, 8192);
        close(f);
        f = open("/dev/fb0", O_RDONLY);
        NO(MAP(4096, 3, MAP_SHARED, f, 0), EACCES);
        NO(MAP(4096, 3, MAP_PRIVATE, f, 0), EACCES);
        YES(m = (char *)MAP(4096, 1, MAP_SHARED, f, 0));
        NO(mprotect(m, 4096, 3), EACCES);
        munmap(m, 4096);
        YES(m = (char *)MAP(4096, 1, MAP_PRIVATE, f, 0));
        NO(mprotect(m, 4096, 3), EACCES);
        munmap(m, 4096);
        char b[16];
        IS(pread(f, b, 16, 1L << 62) == 0);
        close(f);
    } else printf("  no /dev/fb0 here\n");

    // offsets where the sum goes round, or behind any file
    put("/tmp/rights.m", "0123456789", 0644);
    f = open("/tmp/rights.m", O_RDWR);
    NO(MAP(8192, 1, MAP_PRIVATE, f, 0x7ffffffffffff000), EOVERFLOW);
    NO(MAP(8192, 1, MAP_SHARED, f, -4096L), EOVERFLOW);
    NO(MAP(4096, 1, MAP_SHARED, f, 1L << 63), EOVERFLOW);
    for (int shared = 1; shared < 3; shared++) {
        YES(m = (char *)MAP(4096, 1, shared, f, 0x7fffffffffffe000));
        if (m == MAP_FAILED) continue;
        IS(dies(touch, m) >= 0); // (a signal or zeros, and no more)
        NO(syscall(SYS_mremap, m, 4096, 1 << 20, MREMAP_MAYMOVE, 0), EINVAL);
        munmap(m, 4096);
    }
    // an ordinary mapping still grows, moves and keeps its place in the file
    ftruncate(f, 4 * 4096);
    pwrite(f, "third", 5, 2 * 4096);
    YES(m = (char *)MAP(3 * 4096, 1, MAP_PRIVATE, f, 0));
    YES(n = (char *)syscall(SYS_mremap, m + 4096, 8192, 3 * 4096, MREMAP_MAYMOVE, 0));
    IS(n != MAP_FAILED && !memcmp(n + 4096, "third", 5));
    munmap(n, 3 * 4096); munmap(m, 4096);
    close(f);

    // how the file was opened
    f = open("/tmp/rights.m", O_WRONLY);
    NO(MAP(4096, 1, MAP_SHARED, f, 0), EACCES);
    NO(MAP(4096, 1, MAP_PRIVATE, f, 0), EACCES);
    NO(MAP(4096, 2, MAP_SHARED, f, 0), EACCES);
    close(f);
    f = open("/tmp/rights.m", O_RDONLY);
    NO(MAP(4096, 3, MAP_SHARED, f, 0), EACCES);
    YES(m = (char *)MAP(4096, 3, MAP_PRIVATE, f, 0));
    m[0] = 'x';
    munmap(m, 4096);
    YES(m = (char *)MAP(4096, 1, MAP_SHARED, f, 0));
    NO(mprotect(m, 4096, 3), EACCES);
    munmap(m, 4096);
    close(f);
    unlink("/tmp/rights.m");
    // the memory of io_uring is no object to grow in
    struct ring r = ring();
    NO(syscall(SYS_mremap, r.sq, 4096, 1 << 20, MREMAP_MAYMOVE, 0), EFAULT);
    close(r.fd);

    // a mount where nothing is executed and no device opened, for everybody
    mkdir(D, 0755);
    YES(mount("none", D, "tmpfs", MS_NOEXEC | MS_NODEV, "mode=755"));
    put(D "/prog", "#!/bin/sh\nexit 0\n", 0755);
    symlink(D, "/tmp/rights.l");
    f = open("/tmp/rights.l/prog", O_RDONLY);
    NO(MAP(4096, 5, MAP_PRIVATE, f, 0), EPERM);
    YES(m = (char *)MAP(4096, 1, MAP_PRIVATE, f, 0));
    NO(mprotect(m, 4096, 5), EACCES);
    munmap(m, 4096);
    close(f);
    IS(exec_error("/tmp/rights.l/prog") == EACCES);
    NO(access("/tmp/rights.l/prog", X_OK), EACCES);
    YES(mknod(D "/null", S_IFCHR | 0666, 0x103));
    NO(open(D "/null", O_RDWR), EACCES);
    NO(open("/tmp/rights.l/null", O_RDWR), EACCES);
    YES(g = open("/tmp/rights.l/null", O_PATH));
    close(g);
    YES(umount(D));
    unlink("/tmp/rights.l"); rmdir(D);
}

// ------------------------------------------------------------ paths

static int held, below, inside;       // d/f, d/sub and d, opened by root
static int reach(const char *path, int type) {
    struct sockaddr_un a = { .sun_family = AF_UNIX };
    int s = socket(AF_UNIX, type, 0), r;
    strcpy(a.sun_path, path);
    r = type == SOCK_DGRAM ? (int)sendto(s, "x", 1, 0, (void *)&a, sizeof a) : connect(s, (void *)&a, sizeof a);
    int e = errno; close(s); errno = e;
    return r;
}
static void user_paths(void) {
    struct stat st; struct statfs sf; char b[64]; int f;
    // the directory is root's alone, what is in it is open to all
    NO(open(D "/d/f", O_RDONLY), EACCES);
    NO(open(D "/d/f", O_PATH), EACCES);
    NO(open(D "/d/none", O_RDONLY), EACCES);
    NO(open(D "/d/sub/g", O_RDONLY), EACCES);
    NO(open(D "/l", O_RDONLY), EACCES);
    NO(open(D "/dl/f", O_RDONLY), EACCES);
    NO(open(D "/d/../f", O_RDONLY), EACCES);
    NO(open(D "/d/sub/../../f", O_RDONLY), EACCES);
    NO(stat(D "/d/f", &st), EACCES);
    NO(lstat(D "/d/f", &st), EACCES);
    NO(statfs(D "/d/sub", &sf), EACCES);
    NO(access(D "/d/f", F_OK), EACCES);
    NO(readlink(D "/d/ln", b, sizeof b), EACCES);
    NO(getxattr(D "/d/f", "user.x", b, sizeof b), EACCES);
    IS(exec_error(D "/d/prog") == EACCES);
    NO(chdir(D "/d"), EACCES);
    NO(chdir(D "/d/sub"), EACCES);
    NO(mkdir(D "/d/open/new", 0755), EACCES);
    NO(unlink(D "/d/open/x"), EACCES);
    NO(rename(D "/d/open/x", D "/x"), EACCES);
    NO(link(D "/d/f", D "/open/x"), EACCES);
    NO(truncate(D "/d/open/x", 0), EACCES);
    NO(reach(D "/d/stream", SOCK_STREAM), EACCES);
    NO(reach(D "/d/dgram", SOCK_DGRAM), EACCES);
    YES(stat(D "/d", &st));
    NO(openat(inside, "f", O_RDONLY), EACCES);
    NO(openat(below, "../f", O_RDONLY), EACCES);
    // but who is in it already goes on from there, and has what it was given
    YES(f = openat(below, "g", O_RDONLY)); close(f);
    YES(fstatat(below, "..", &st, 0));
    YES(f = open("g", O_RDONLY)); close(f);
    YES(f = open("./deep/h", O_RDONLY)); close(f);
    YES(f = open("deep/../g", O_RDONLY)); close(f);
    YES(f = open("/proc/self/cwd/g", O_RDONLY)); close(f);
    NO(open("../f", O_RDONLY), EACCES);
    sprintf(b, "/proc/self/fd/%d", held);
    YES(f = open(b, O_RDONLY)); close(f);
    YES(stat(b, &st));
    sprintf(b, "/proc/self/fd/%d/g", below);
    YES(f = open(b, O_RDONLY)); close(f);
    // links of a task are for those who may look at it
    YES(f = open("/proc/self/root/etc/passwd", O_RDONLY)); close(f);
    NO(open("/proc/1/root/etc/passwd", O_RDONLY), EACCES);
    NO(stat("/proc/1/cwd/etc", &st), EACCES);
    // a directory one may go through and not list
    YES(f = open(D "/through/f", O_RDONLY)); close(f);
    NO(open(D "/through", O_RDONLY), EACCES);
    NO(open(D "/through/none", O_RDONLY), ENOENT);
    // an entry of an access list
    YES(f = open(D "/acl/f", O_RDONLY)); close(f);
    // other sockets still answer
    YES(reach(D "/through/stream", SOCK_STREAM));
    NO(reach(D "/through/none", SOCK_STREAM), ENOENT);
    NO(reach(D "/through/none", SOCK_DGRAM), ENOENT);
}
static void other_paths(void) { NO(open(D "/acl/f", O_RDONLY), EACCES); }
static int bound(const char *path, int type) {
    struct sockaddr_un a = { .sun_family = AF_UNIX };
    int s = socket(AF_UNIX, type, 0);
    strcpy(a.sun_path, path);
    if (bind(s, (void *)&a, sizeof a) || chmod(path, 0777) || (type == SOCK_STREAM && listen(s, 5))) { perror(path); exit(1); }
    return s;
}
static void paths(void) {
    char a[64], b[64], cwd[128];
    struct stat st;
    system("rm -rf " D);
    mkdir(D, 0755); chmod(D, 0755);
    mkdir(D "/d", 0755); mkdir(D "/d/sub", 0755); mkdir(D "/d/sub/deep", 0755); mkdir(D "/d/open", 0777); chmod(D "/d/open", 0777); mkdir(D "/open", 0777); chmod(D "/open", 0777);
    mkdir(D "/through", 0711); mkdir(D "/acl", 0700);
    put(D "/f", "out", 0644); put(D "/d/f", "in", 0644); put(D "/d/sub/g", "g", 0644); put(D "/d/sub/deep/h", "h", 0644); put(D "/d/open/x", "x", 0666);
    put(D "/d/prog", "#!/bin/sh\nexit 0\n", 0755); put(D "/through/f", "t", 0644); put(D "/acl/f", "a", 0644);
    symlink("d/f", D "/l"); symlink("d", D "/dl"); symlink("f", D "/d/ln");
    int s[3] = { bound(D "/d/stream", SOCK_STREAM), bound(D "/d/dgram", SOCK_DGRAM), bound(D "/through/stream", SOCK_STREAM) };
    struct { uint32_t v; struct { uint16_t tag, perm; uint32_t id; } e[5]; } acl = { 2, { { 1, 7, -1 }, { 2, 1, 1000 }, { 4, 0, -1 }, { 16, 1, -1 }, { 32, 0, -1 } } };
    YES(setxattr(D "/acl", "system.posix_acl_access", &acl, sizeof acl, 0));
    chmod(D "/d", 0700);
    held = open(D "/d/f", O_RDONLY); below = open(D "/d/sub", O_RDONLY | O_DIRECTORY); inside = open(D "/d", O_RDONLY | O_DIRECTORY);
    YES(chdir(D "/d/sub"));
    as(1000, user_paths);
    as(1001, other_paths);
    // root goes everywhere
    YES(stat(D "/d/sub/../f", &st));
    YES(reach(D "/d/stream", SOCK_STREAM));
    // ".." behind a link is above the directory it leads to
    symlink("d/sub", D "/sl");
    IS(holds(D "/sl/../f", "in"));
    IS(holds(D "/sl/../../f", "out"));
    IS(holds(D "/f", "out"));
    NO(open(D "/none/../f", O_RDONLY), ENOENT);
    NO(open(D "/f/../f", O_RDONLY), ENOTDIR);
    YES(chdir(D "/sl/.."));
    IS(getcwd(cwd, sizeof cwd) && !strcmp(cwd, D "/d"));
    // forty links and no more
    put(D "/n0", "end", 0644);
    for (int i = 1; i <= 41; i++) { sprintf(a, "n%d", i - 1); sprintf(b, D "/n%d", i); symlink(a, b); }
    IS(holds(D "/n40", "end"));
    NO(open(D "/n41", O_RDONLY), ELOOP);
    // links that name others several times: as many steps as links are allowed
    mkdir(D "/t0", 0755);
    for (int i = 1; i <= 10; i++) { sprintf(a, "t%d/../t%d/../t%d", i - 1, i - 1, i - 1); sprintf(b, D "/t%d", i); symlink(a, b); }
    YES(stat(D "/t3", &st));
    long t = ms();
    NO(stat(D "/t10", &st), ELOOP);
    IS(ms() - t < 500);
    chdir("/");
    close(held); close(below); close(inside);
    for (int i = 0; i < 3; i++) close(s[i]);
    system("rm -rf " D);
}

// ------------------------------------------------------------ files and tasks

static char me[128];                  // this program
static const char *BITS = "/tmp/rights.s";
static int mode_of(const char *p) { struct stat st; return stat(p, &st) ? -1 : (int)(st.st_mode & 07777); }
static void user_files(void) {
    char b[4096]; int f, p[2], q[2], fd[3];
    prctl(PR_SET_DUMPABLE, 1);        // (it was root before)
    // a call that changes nothing takes nobody's set-user-id bit away
    chown(BITS, -1, -1); lchown(BITS, -1, -1);
    f = open(BITS, O_RDONLY); syscall(SYS_fchown, f, -1, -1); close(f);
    NO(chown(BITS, 1000, -1), EPERM);
    NO(chown(BITS, -1, 1000), EPERM);
    IS(mode_of(BITS) == 04755);
    // on one's own a change does
    put("/tmp/rights.o", "x", 04755);
    YES(chown("/tmp/rights.o", -1, 1000));
    IS(mode_of("/tmp/rights.o") == 0755);
    unlink("/tmp/rights.o");
    // where things are in a program is not for everybody
    static const char *closed[] = { "maps", "smaps", "smaps_rollup", "environ", "auxv", "io", "mem", "fdinfo/0", "task/1/maps", "task/1/auxv" };
    for (int i = 0; i < 10; i++) {
        sprintf(b, "/proc/1/%s", closed[i]);
        f = open(b, O_RDONLY);
        is(f < 0 && errno == EACCES, b);
        if (f >= 0) close(f);
        if (i == 7 || strstr(b, "task")) continue;
        sprintf(b, "/proc/self/%s", closed[i]);
        YES(f = open(b, O_RDONLY));
        close(f);
    }
    static const char *opened[] = { "stat", "status", "cmdline", "statm", "comm", "limits", "cgroup" };
    for (int i = 0; i < 7; i++) { sprintf(b, "/proc/1/%s", opened[i]); f = open(b, O_RDONLY); is(f >= 0 && read(f, b + 64, 1000) > 0, opened[i]); close(f); }
    // nor does a file opened before show the program that came after
    if (pipe(p) || pipe2(q, O_CLOEXEC)) exit(1);
    pid_t c = fork();
    if (!c) { read(p[0], b, 1); execl(me, me, "pause", (char *)0); _exit(1); }
    close(q[1]);
    static const char *kept[] = { "maps", "auxv", "environ" };
    for (int i = 0; i < 3; i++) { sprintf(b, "/proc/%d/%s", c, kept[i]); fd[i] = open(b, O_RDONLY); IS(read(fd[i], b, 64) > 0 && !lseek(fd[i], 0, SEEK_SET) && read(fd[i], b, 64) > 0); }
    write(p[1], "x", 1);
    read(q[0], b, 1);                 // (closed by the exec)
    for (int i = 0; i < 3; i++) { lseek(fd[i], 0, SEEK_SET); is(read(fd[i], b, 64) == 0, kept[i]); close(fd[i]); }
    sprintf(b, "/proc/%d/maps", c);
    f = open(b, O_RDONLY); IS(f >= 0 && read(f, b, 64) > 0); close(f);
    kill(c, SIGKILL); waitpid(c, 0, 0);
    close(p[0]); close(p[1]); close(q[0]);
    // the list of locks of another task
    void *head; size_t n;
    NO(syscall(SYS_get_robust_list, 1, &head, &n), EPERM);
    YES(syscall(SYS_get_robust_list, 0, &head, &n));
    YES(syscall(SYS_get_robust_list, getpid(), &head, &n));
}
static void files(void) {
    char b[64]; int f, g;
    put(BITS, "x", 04755);
    as(1000, user_files);
    unlink(BITS);
    // an overlay: what is below stays as it is, by whatever way one comes
    system("rm -rf " D);
    static const char *dirs[] = { "", "/low", "/up", "/work", "/m" };
    for (int i = 0; i < 5; i++) { sprintf(b, D "%s", dirs[i]); mkdir(b, 0755); }
    put(D "/low/f", "low", 0644); put(D "/low/g", "low", 0644); put(D "/low/h", "low", 0644); put(D "/low/one", "low", 0644);
    YES(mount("overlay", D "/m", "overlay", 0, "lowerdir=" D "/low,upperdir=" D "/up,workdir=" D "/work"));
    f = open(D "/m/f", O_RDONLY);
    YES(unlink(D "/m/f"));
    sprintf(b, "/proc/self/fd/%d", f);
    g = open(b, O_RDWR);
    if (g >= 0) { write(g, "new", 3); close(g); }
    truncate(b, 1); fchmod(f, 0777); syscall(SYS_fchown, f, 5, 5); fsetxattr(f, "user.x", "1", 1, 0);
    close(f);
    f = open(D "/m/g", O_RDONLY);
    put(D "/up.g", "x", 0600);
    YES(rename(D "/m/h", D "/m/g"));
    fchmod(f, 0777);
    close(f);
    struct stat st;
    // a file mounted by itself
    put(D "/one", "", 0644);
    YES(mount(D "/m/one", D "/one", 0, MS_BIND, 0));
    f = open(D "/one", O_RDWR);
    if (f >= 0) { write(f, "new", 3); close(f); }
    chmod(D "/one", 0777);
    YES(umount(D "/one"));
    IS(holds(D "/low/one", "low") && mode_of(D "/low/one") == 0644);
    IS(holds(D "/low/f", "low") && mode_of(D "/low/f") == 0644 && !stat(D "/low/f", &st) && st.st_uid == 0);
    IS(holds(D "/low/g", "low") && mode_of(D "/low/g") == 0644);
    // a file of one's own under another name or none is
    f = open(D "/m/new", O_CREAT | O_RDWR, 0600);
    YES(rename(D "/m/new", D "/m/new2"));
    YES(syscall(SYS_fchmod, f, 0640));
    IS(mode_of(D "/m/new2") == 0640);
    YES(unlink(D "/m/new2"));
    YES(syscall(SYS_fchmod, f, 0600));
    close(f);
    // and below, by its own name, it can be changed
    YES(chmod(D "/low/one", 0600));
    YES(umount(D "/m"));
    system("rm -rf " D);
}

// ------------------------------------------------------------ sizes and lengths

/// A program of one segment: it ends with the byte at `at`.
static void program(const char *path, uint64_t memsz, uint64_t off, uint64_t at) {
    struct { uint8_t id[16]; uint16_t type, machine; uint32_t version; uint64_t entry, phoff, shoff; uint32_t flags; uint16_t eh, ph, phnum, sh, shnum, str;
        uint32_t ptype, pflags; uint64_t offset, vaddr, paddr, filesz, memsz, align; uint8_t code[24]; } e = {
        .id = { 0x7f, 'E', 'L', 'F', 2, 1, 1 }, .type = 2, .machine = 62, .version = 1, .entry = 0x400078, .phoff = 64, .eh = 64, .ph = 56, .phnum = 1,
        .ptype = 1, .pflags = 7, .offset = off, .vaddr = 0x400000, .filesz = 144 - off, .memsz = memsz, .align = 4096,
        .code = { 0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0x0f, 0xb6, 0x38, 0xb8, 60, 0, 0, 0, 0x0f, 0x05 } };
    memcpy(e.code + 2, &at, 8);
    unlink(path);
    int f = open(path, O_CREAT | O_WRONLY, 0755);
    if (write(f, &e, sizeof e) != sizeof e) { perror(path); exit(1); }
    close(f);
}
static int runs(const char *path) {
    int st;
    fflush(stdout);
    pid_t c = fork();
    if (!c) { execl(path, path, (char *)0); _exit(errno == ENOEXEC ? 101 : 100); }
    waitpid(c, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 1000 + WTERMSIG(st);
}
static long mem_free(void) {
    char b[2048] = ""; int f = open("/proc/meminfo", O_RDONLY);
    read(f, b, sizeof b - 1); close(f);
    return atol(strstr(b, "MemFree:") + 8);
}
/// Far places in a file of a disk: refused or a hole, and the disk is as good
/// as before.
static void far_on(const char *dir) {
    char a[200], b[200], v[4]; struct stat st;
    snprintf(a, sizeof a, "%s/far", dir); snprintf(b, sizeof b, "%s/near", dir);
    static const long at[] = { 1L << 32, 1L << 41, 1L << 44, 1L << 50, 1L << 62, 0x7ffffffffffff000 };
    for (int i = 0; i < 6; i++) {
        int f = open(a, O_CREAT | O_RDWR | O_TRUNC, 0644);
        if (f < 0) { printf("  (%s cannot be written: not tried)\n", dir); return; }
        long w = pwrite(f, "end", 3, at[i]);
        is(w == 3 || (w == -1 && (errno == EFBIG || errno == ENOSPC)), "a far write");
        if (w == 3) is(pread(f, v, 3, at[i]) == 3 && !memcmp(v, "end", 3), "reads back");
        int s = fsync(f);
        is(s == 0 || errno == EFBIG || errno == EIO || errno == ENOSPC, "fsync answers");
        int t = ftruncate(f, at[i]);
        is(t == 0 || errno == EFBIG || errno == ENOSPC, "a far end");
        fsync(f);
        is(ftruncate(f, 0) == 0 && fstat(f, &st) == 0 && st.st_size == 0, "and back");
        close(f); unlink(a);
        put(b, "good", 0644); f = open(b, O_RDONLY); fsync(f); close(f);
        is(holds(b, "good"), "the disk works");
        unlink(b);
    }
}
static void sizes(void) {
    char *m, *big; unsigned char v[16]; int p[2], s[2], f; long t, r;
    // a program with room for much more than there is
    program("/tmp/rights.e", 1L << 40, 0, 0x8000000000);
    t = ms(); IS(runs("/tmp/rights.e") == 0); IS(ms() - t < 1500);
    program("/tmp/rights.e", 0x3000, 0, 0x401234); IS(runs("/tmp/rights.e") == 0);
    program("/tmp/rights.e", 0x1000, 0, 0x400001); IS(runs("/tmp/rights.e") == 'E');
    program("/tmp/rights.e", 0x1000, 8, 0x400001); IS(runs("/tmp/rights.e") == 101);
    unlink("/tmp/rights.e");

    // mincore
    YES(m = mmap(0, 4 * 4096, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    YES(syscall(SYS_mincore, m, 3 * 4096 + 1, v));
    NO(syscall(SYS_mincore, m, 4 * 4096, 8), EFAULT);
    munmap(m + 4096, 4096);
    NO(syscall(SYS_mincore, m, 4 * 4096, v), ENOMEM);
    NO(syscall(SYS_mincore, m, -1L, v), ENOMEM);
    NO(syscall(SYS_mincore, m, -4096L, v), ENOMEM);
    YES(big = mmap(0, 1L << 38, 0, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0));
    t = ms();
    NO(syscall(SYS_mincore, big, 1L << 38, 8), EFAULT);
    IS(ms() - t < 300);
    munmap(big, 1L << 38);

    // populate: all of it, and a signal ends it
    YES(big = mmap(0, 1L << 40, 3, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0));
    YES(madvise(big, 64 << 20, 23));
    IS(syscall(SYS_mincore, big, 4096, v) == 0 && big[(64 << 20) - 1] == 0);
    munmap(big, 1L << 40);
    NO(madvise(m + 4096, 4096, 23), ENOMEM);

    // so many mappings and no more
    YES(big = mmap(0, 1L << 34, 0, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0));
    long k = 0;
    while (k < 1L << 22 && !mprotect(big + k * 4096, 4096, 1)) k += 2;
    IS(errno == ENOMEM && k > 100000 && k < 1L << 21);
    YES(munmap(big, 1L << 34));
    YES(m = mmap(0, 4096, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));

    // places in a file
    put("/tmp/rights.z", "0123456789", 0644);
    f = open("/tmp/rights.z", O_RDWR);
    const long END = 0x7fffffffffffffff;
    NO(pwrite(f, "x", 1, END), EFBIG);
    IS(pwrite(f, "xyz", 3, END - 1) < 2);
    IS(pread(f, v, 4, END) == 0 && pread(f, v, 4, END - 1) == 0);
    lseek(f, 4, SEEK_SET);
    NO(lseek(f, END, SEEK_CUR), EINVAL);
    NO(lseek(f, END, SEEK_END), EINVAL);
    NO(lseek(f, -5, SEEK_CUR), EINVAL);
    IS(lseek(f, 0, SEEK_CUR) == 4 && lseek(f, -1, SEEK_END) == 9);
    NO(lseek(f, 10, SEEK_DATA), ENXIO); NO(lseek(f, 10, SEEK_HOLE), ENXIO); IS(lseek(f, 3, SEEK_HOLE) == 10);
    NO(syscall(SYS_fallocate, f, 0, END, 10), EFBIG);
    off_t o = -1;
    if (pipe2(p, O_NONBLOCK)) exit(1);
    NO(sendfile(p[1], f, &o, 4), EINVAL);
    o = 2; IS(sendfile(p[1], f, &o, 4) == 4 && o == 6 && read(p[0], v, 16) == 4 && !memcmp(v, "2345", 4));
    NO(sendfile(p[1], p[0], &o, 4), ESPIPE);
    o = END; IS(sendfile(p[1], f, &o, 4) == 0);
    struct iovec w[2] = { { v, 4 }, { v, -1L } };
    NO(readv(f, w, 2), EINVAL); NO(writev(f, w, 2), EINVAL);
    close(f); unlink("/tmp/rights.z");
    struct timeval tv = { -1, 0 };
    NO(syscall(SYS_select, 0, 0L, 0L, 0L, &tv), EINVAL);
    tv.tv_sec = END;
    write(p[1], "x", 1);
    fd_set rs; FD_ZERO(&rs); FD_SET(p[0], &rs);
    IS(syscall(SYS_select, p[0] + 1, &rs, 0L, 0L, &tv) == 1);
    read(p[0], v, 1);
    // a directory listed into a buffer that is said to be larger than it is
    f = open("/", O_RDONLY | O_DIRECTORY);
    YES(big = mmap(0, 2 << 20, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    IS(syscall(SYS_getdents64, f, big, 0x7fffffff) > 0);
    close(f);

    // the same memory named a thousand times
    struct iovec *many = calloc(1024, sizeof *many);
    YES(big = mmap(0, 64 << 20, 1, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    for (int i = 0; i < 1024; i++) many[i] = (struct iovec){ big, 64 << 20 };
    long had = mem_free();
    t = ms();
    r = writev(p[1], many, 1024); IS(r > 0 && r <= 1 << 24);
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, s)) exit(1);
    struct msghdr h = { .msg_iov = many, .msg_iovlen = 1024 };
    r = sendmsg(s[0], &h, 0); IS(r > 0 && r <= 1 << 24);
    close(s[0]); close(s[1]);
    if (socketpair(AF_UNIX, SOCK_DGRAM, 0, s)) exit(1);
    NO(sendmsg(s[0], &h, 0), EMSGSIZE);
    close(s[0]); close(s[1]);
    IS(ms() - t < 1500);
    IS(mem_free() > had - (48 << 10));
    f = open("/dev/zero", O_RDONLY);
    YES(m = mmap(0, 1 << 20, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    for (int i = 0; i < 1024; i++) many[i] = (struct iovec){ m, 1 << 20 };
    IS(readv(f, many, 1024) > 0);
    close(f); close(p[0]); close(p[1]);
    free(many);
    far_on("/mnt/p"); far_on("/tmp");
}

static const struct { const char *name; void (*f)(void); } SECTIONS[] = {
    { "descriptors", descriptors }, { "mappings", mappings }, { "paths", paths },
    { "files", files }, { "sizes", sizes },
};

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "nothing")) return 0;
    if (argc == 2 && !strcmp(argv[1], "pause")) { sleep(30); return 0; }
    if (readlink("/proc/self/exe", me, sizeof me - 1) < 0) return 1;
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
