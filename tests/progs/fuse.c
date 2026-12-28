// Filesystems told by a program (/dev/fuse): a small one in memory, spoken
// with the raw protocol, and everything a program does with files on it.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

struct in { uint32_t len, op; uint64_t uniq, node; uint32_t uid, gid, pid, pad; };
struct out { uint32_t len; int32_t err; uint64_t uniq; };
struct attr { uint64_t ino, size, blocks, atime, mtime, ctime; uint32_t an, mn, cn, mode, nlink, uid, gid, rdev, blksize, pad; };
struct entry { uint64_t node, gen, ev, av; uint32_t evn, avn; struct attr a; };

enum { N = 64 };
static struct file { int used; uint32_t mode, uid, gid, nlink; uint64_t parent, mtime; char name[64], xn[64], xv[64]; char *data; size_t size; } f[N];
static int opens;  // handles given and not yet given back

static void fill(struct attr *a, int i) {
    memset(a, 0, sizeof *a);
    a->ino = i; a->size = f[i].size; a->blocks = (f[i].size + 511) / 512; a->mtime = a->atime = a->ctime = f[i].mtime;
    a->mode = f[i].mode; a->nlink = f[i].nlink; a->uid = f[i].uid; a->gid = f[i].gid; a->blksize = 4096;
}
static int find(uint64_t dir, const char *name) { for (int i = 2; i < N; i++) if (f[i].used && f[i].parent == dir && !strcmp(f[i].name, name)) return i; return 0; }
static int make(uint64_t dir, const char *name, uint32_t mode, struct in *q) {
    for (int i = 2; i < N; i++) if (!f[i].used) {
        memset(&f[i], 0, sizeof f[i]);
        f[i].used = 1; f[i].mode = mode; f[i].uid = q->uid; f[i].gid = q->gid; f[i].nlink = 1; f[i].parent = dir; f[i].mtime = 1000000000 + i;
        snprintf(f[i].name, sizeof f[i].name, "%s", name);
        return i;
    }
    return 0;
}
static void size_to(int i, size_t n) { f[i].data = realloc(f[i].data, n + 1); if (n > f[i].size) memset(f[i].data + f[i].size, 0, n - f[i].size); f[i].size = n; }

static void daemon_loop(int fd, int control) {
    static char b[200000], o[200000];
    f[1].used = 1; f[1].mode = S_IFDIR | 0755; f[1].nlink = 2;
    int stuck = 0;
    for (;;) {
        int n = read(fd, b, sizeof b);
        if (n < 0) { if (errno == EINTR) continue; if (errno == EAGAIN) { poll(&(struct pollfd){ fd, POLLIN }, 1, -1); continue; } _exit(errno == ENODEV ? 0 : 9); }
        struct in *q = (void *)b; char *a = b + 40; struct out *h = (void *)o; char *r = o + 16;
        int len = 0, err = 0, i = q->node, k;
        uint32_t *w = (void *)a; uint64_t *d = (void *)a;
        struct entry *e = (void *)r;
#define ENTRY(x) (memset(e, 0, sizeof *e), e->node = (x), fill(&e->a, (x)), len = sizeof *e)
        if ((size_t)n != q->len) _exit(8);
        if (i >= N && q->op != 2) { err = ESTALE; goto say; }
        switch (q->op) {
        case 26: ((uint32_t *)r)[0] = 7; ((uint32_t *)r)[1] = 13; memset(r + 8, 0, 16); ((uint32_t *)r)[5] = 65536; len = 24; break;
        case 1:
            if (!strcmp(a, "stuck")) { stuck++; continue; } // never answered: only INTERRUPT ends it
            if ((k = find(i, a))) ENTRY(k); else err = ENOENT;
            break;
        case 2: if (i < N && f[i].used && !f[i].nlink && i > 1) { free(f[i].data); memset(&f[i], 0, sizeof f[i]); } continue;
        case 36: if (stuck) { stuck = 0; h->len = 16; h->err = -EINTR; h->uniq = d[0]; write(fd, o, 16); } continue;
        case 3: memset(r, 0, 16); fill((void *)(r + 16), i); len = 104; break;
        case 4: {
            uint32_t v = w[0]; uint64_t *s = (void *)a;
            if (v & 8) size_to(i, s[2]);
            if (v & 1) f[i].mode = (f[i].mode & S_IFMT) | (w[17] & 07777);
            if (v & 2) f[i].uid = w[19];
            if (v & 4) f[i].gid = w[20];
            if (v & 0x20) f[i].mtime = s[5];
            memset(r, 0, 16); fill((void *)(r + 16), i); len = 104; break;
        }
        case 5: len = f[i].size; memcpy(r, f[i].data, len); break;
        case 6: k = make(i, a, S_IFLNK | 0777, q); size_to(k, strlen(a + strlen(a) + 1)); memcpy(f[k].data, a + strlen(a) + 1, f[k].size); ENTRY(k); break;
        case 8: k = make(i, a + 16, w[0], q); ENTRY(k); break;
        case 9: k = make(i, a + 8, S_IFDIR | (w[0] & 07777), q); ENTRY(k); break;
        case 10: case 11:
            if (!(k = find(i, a))) { err = ENOENT; break; }
            if (q->op == 11) for (int j = 2; j < N; j++) if (f[j].used && f[j].parent == (uint64_t)k) err = ENOTEMPTY;
            if (!err) { f[k].parent = 0; f[k].nlink--; }
            break;
        case 12: {
            char *from = a + 8, *to = from + strlen(from) + 1; int t = find(d[0], to);
            if (!(k = find(i, from))) { err = ENOENT; break; }
            if (t) { f[t].parent = 0; f[t].nlink--; }
            f[k].parent = d[0]; snprintf(f[k].name, sizeof f[k].name, "%s", to); break;
        }
        case 13: err = EPERM; break;
        case 14: case 27: d = (void *)r; d[0] = 7000 + i; d[1] = 0; len = 16; opens++; break;
        case 15: { uint64_t off = d[1]; uint32_t m = w[4]; if (d[0] != 7000u + i) { err = EBADF; break; } len = off >= f[i].size ? 0 : f[i].size - off < m ? f[i].size - off : m; memcpy(r, f[i].data + off, len); break; }
        case 16: { uint64_t off = d[1]; uint32_t m = w[4]; if (off + m > f[i].size) size_to(i, off + m); memcpy(f[i].data + off, a + 40, m); f[i].mtime++; ((uint32_t *)r)[0] = m; ((uint32_t *)r)[1] = 0; len = 8; break; }
        case 17: { memset(r, 0, 80); uint64_t *s = (void *)r; s[0] = 1000; s[1] = 500; s[2] = 400; s[3] = 64; s[4] = 32; ((uint32_t *)r)[10] = 4096; ((uint32_t *)r)[11] = 255; len = 80; break; }
        case 18: case 29: opens--; if (!q->uniq) _exit(7); break;
        case 20: case 25: break;
        case 21: snprintf(f[i].xn, 64, "%s", a + 8); memset(f[i].xv, 0, 64); memcpy(f[i].xv, a + 8 + strlen(a + 8) + 1, w[0]); break;
        case 22: if (strcmp(f[i].xn, a + 8)) err = ENODATA; else { len = strlen(f[i].xv); memcpy(r, f[i].xv, len); } break;
        case 23: len = f[i].xn[0] ? strlen(f[i].xn) + 1 : 0; memcpy(r, f[i].xn, len); break;
        case 24: if (strcmp(f[i].xn, a + 8)) err = ENODATA; else f[i].xn[0] = 0; break;
        case 28: {
            uint64_t off = d[1], at = 0; uint32_t m = w[4];
            for (int j = 0; j < N; j++) {
                const char *nm = j == 0 ? "." : j == 1 ? ".." : f[j].name;
                if (j > 1 && (!f[j].used || f[j].parent != (uint64_t)i)) continue;
                if (at++ < off) continue;
                int l = strlen(nm), whole = (24 + l + 7) & ~7;
                if (len + whole > (int)m || len > 150) break; // several rounds
                memset(r + len, 0, whole);
                *(uint64_t *)(r + len) = j ? j : 1; *(uint64_t *)(r + len + 8) = at; *(uint32_t *)(r + len + 16) = l;
                *(uint32_t *)(r + len + 20) = (j < 2 ? S_IFDIR : f[j].mode) >> 12; memcpy(r + len + 24, nm, l); len += whole;
            }
            break;
        }
        case 35: k = make(i, a + 16, w[1], q); ENTRY(k); d = (void *)(r + 128); d[0] = 7000 + k; d[1] = 0; len = 144; opens++; break;
        default: err = ENOSYS;
        }
    say:
        h->len = 16 + (err ? 0 : len); h->err = -err; h->uniq = q->uniq;
        if (write(fd, o, h->len) != h->len) { if (errno == ENODEV) _exit(0); _exit(6); }
        if (q->op == 18 || q->op == 14) write(control, &opens, sizeof opens);
    }
}

static int bad;
static void ck(int ok, const char *what) { if (!ok) { printf("fuse: FAILED %s (%s)\n", what, strerror(errno)); bad++; } }
static void tick(int s) { (void)s; }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "ran")) return 42;
    const char *m = "/tmp/fusetest";
    mkdir(m, 0755);
    int fd = open("/dev/fuse", O_RDWR), ctl[2];
    ck(fd >= 0, "open /dev/fuse");
    char c[256], opt[128];
    ck(read(fd, c, 1) < 0 && errno == EPERM, "read before mount");
    snprintf(opt, sizeof opt, "fd=%d,rootmode=40000,user_id=0,group_id=0", fd);
    if (mount("test", m, "fuse.test", MS_NOSUID | MS_NODEV, opt)) { perror("fuse: mount"); return 1; }
    pipe2(ctl, O_NONBLOCK);
    pid_t d = fork();
    if (!d) { close(ctl[0]); daemon_loop(fd, ctl[1]); }
    close(fd); close(ctl[1]);
    chdir(m);

    struct stat st; struct statfs sf;
    ck(!stat(".", &st) && S_ISDIR(st.st_mode), "stat of the root");
    ck(!statfs(".", &sf) && sf.f_type == 0x65735546 && sf.f_blocks == 1000 && sf.f_bavail == 400, "statfs");
    ck(stat("nothing", &st) < 0 && errno == ENOENT, "a name that is not there");
    // write, read, append, seek
    int a = open("a", O_CREAT | O_EXCL | O_RDWR, 0640);
    ck(a >= 0, "create");
    ck(write(a, "hello world", 11) == 11 && lseek(a, 0, SEEK_CUR) == 11, "write");
    ck(pread(a, c, 100, 6) == 5 && !memcmp(c, "world", 5), "pread");
    ck(lseek(a, 0, SEEK_SET) == 0 && read(a, c, 5) == 5 && read(a, c, 100) == 6 && read(a, c, 1) == 0, "read to the end");
    ck(!fstat(a, &st) && st.st_size == 11 && (st.st_mode & 07777) == 0640, "fstat");
    ck(!fsync(a) && !close(a), "fsync, close");
    a = open("a", O_WRONLY | O_APPEND); ck(write(a, "!!", 2) == 2, "append"); close(a);
    ck(!stat("a", &st) && st.st_size == 13, "size after append");
    ck(open("a", O_CREAT | O_EXCL | O_RDWR, 0600) < 0 && errno == EEXIST, "O_EXCL");
    // large, over several questions
    size_t big = 700000; char *p = malloc(big), *g = malloc(big);
    for (size_t i = 0; i < big; i++) p[i] = i * 7 + i / 251;
    a = open("big", O_CREAT | O_RDWR, 0644);
    size_t k = 0; while (k < big) { ssize_t n = write(a, p + k, big - k); if (n <= 0) break; k += n; }
    ck(k == big, "write 700000 bytes");
    k = 0; lseek(a, 0, SEEK_SET); while (k < big) { ssize_t n = read(a, g + k, big - k); if (n <= 0) break; k += n; }
    ck(k == big && !memcmp(p, g, big), "read them back");
    char *x = mmap(0, big, PROT_READ, MAP_PRIVATE, a, 0);
    ck(x != MAP_FAILED && !memcmp(x, p, big), "mapped privately");
    if (x != MAP_FAILED) munmap(x, big);
    x = mmap(0, big, PROT_READ, MAP_SHARED, a, 0);
    ck(x != MAP_FAILED && !memcmp(x, p, big), "mapped shared, to read");
    if (x != MAP_FAILED) munmap(x, big);
    ck(mmap(0, big, PROT_READ | PROT_WRITE, MAP_SHARED, a, 0) == MAP_FAILED && errno == ENODEV, "mapped shared, to write");
    pwrite(a, "CHANGED", 7, 0);
    ck(!fsync(a) && pread(a, c, 7, 0) == 7 && !memcmp(c, "CHANGED", 7), "changed after a mapping");
    x = mmap(0, big, PROT_READ, MAP_PRIVATE, a, 0);
    ck(x != MAP_FAILED && !memcmp(x, "CHANGED", 7), "a new mapping sees it");
    ck(!ftruncate(a, 10) && !fstat(a, &st) && st.st_size == 10, "ftruncate");
    close(a);
    a = open("big", O_WRONLY | O_TRUNC); close(a);
    ck(!stat("big", &st) && st.st_size == 0, "O_TRUNC");
    // names
    ck(!mkdir("dir", 0750) && !mkdir("dir/sub", 0755), "mkdir");
    ck(mkdir("dir", 0750) < 0 && errno == EEXIST, "mkdir again");
    ck(!symlink("a", "link") && readlink("link", c, 100) == 1 && c[0] == 'a', "symlink");
    a = open("link", O_RDONLY); ck(a >= 0 && read(a, c, 5) == 5 && !memcmp(c, "hello", 5), "through the symlink"); close(a);
    ck(!rename("a", "dir/b") && stat("a", &st) < 0 && !stat("dir/b", &st) && st.st_size == 13, "rename into a directory");
    ck(rmdir("dir") < 0 && errno == ENOTEMPTY, "rmdir of a full one");
    ck(link("dir/b", "c") < 0 && errno == EPERM, "the program's error arrives");
    for (int i = 0; i < 20; i++) { snprintf(c, sizeof c, "f%02d", i); close(open(c, O_CREAT | O_WRONLY, 0644)); }
    DIR *dd = opendir("."); int cnt = 0, dirs = 0, files = 0; struct dirent *de;
    while (dd && (de = readdir(dd))) { cnt++; dirs += de->d_type == DT_DIR; files += de->d_type == DT_REG; }
    if (dd) closedir(dd);
    ck(cnt == 2 + 20 + 3 && dirs == 3 && files == 21, "readdir");
    ck(!unlink("f00") && stat("f00", &st) < 0 && errno == ENOENT, "unlink");
    // attributes
    ck(!chmod("f01", 0600) && !stat("f01", &st) && (st.st_mode & 07777) == 0600, "chmod");
    ck(!chown("f01", 1000, 1001) && !stat("f01", &st) && st.st_uid == 1000 && st.st_gid == 1001, "chown");
    struct timespec ts[2] = { { 1234567890, 0 }, { 1234567890, 0 } };
    ck(!utimensat(AT_FDCWD, "f01", ts, 0) && !stat("f01", &st) && st.st_mtime == 1234567890, "utimensat");
    ck(!setxattr("f02", "user.x", "value", 5, 0) && getxattr("f02", "user.x", c, 64) == 5 && !memcmp(c, "value", 5), "xattr");
    ck(listxattr("f02", c, 64) == 7 && !strcmp(c, "user.x"), "listxattr");
    ck(!removexattr("f02", "user.x") && getxattr("f02", "user.x", c, 64) < 0 && errno == ENODATA, "removexattr");
    // run a program from there
    int s = open("/proc/self/exe", O_RDONLY); a = open("prog", O_CREAT | O_WRONLY, 0755);
    static char buf[65536]; ssize_t n; while ((n = read(s, buf, sizeof buf)) > 0) if (write(a, buf, n) != n) { ck(0, "copy the program"); break; }
    close(s); close(a);
    int w; pid_t e = fork(); if (!e) { execl("./prog", "prog", "ran", (char *)0); _exit(1); }
    waitpid(e, &w, 0); ck(WIFEXITED(w) && WEXITSTATUS(w) == 42, "run a program");
    // a file that is gone but open
    a = open("f03", O_RDWR); write(a, "still", 5); unlink("f03"); ck(pread(a, c, 5, 0) == 5 && !memcmp(c, "still", 5), "read what was unlinked"); close(a);
    // a task that ends with files open, in a directory of it, one of them already gone
    for (int i = 0; i < 20; i++) {
        e = fork();
        if (!e) { chdir("dir/sub"); int z = open("tmp", O_CREAT | O_RDWR, 0644); write(z, "x", 1); unlink("tmp"); open("../b", O_RDONLY); opendir("."); if (i & 1) _exit(0); execl("/proc/self/exe", "fuse", "ran", (char *)0); }
        waitpid(e, &w, 0);
    }
    ck(WIFEXITED(w), "tasks end with files open");
    // saving as editors do: a new file takes the name of the old one
    for (int i = 0; i < 20; i++) {
        a = open("doc.tmp", O_CREAT | O_WRONLY | O_TRUNC, 0644); snprintf(c, sizeof c, "text %02d", i); write(a, c, 7); close(a);
        int o = i & 1 ? open("doc", O_RDONLY) : -1;
        if (rename("doc.tmp", "doc")) { ck(0, "rename over a file"); break; }
        if (o >= 0) close(o);
        memset(c, 0, 8); a = open("doc", O_RDONLY); read(a, c, 7); close(a);
        if (atoi(c + 5) != i) { ck(0, "the new text under the old name"); break; }
    }
    // the calls that copy inside the kernel
    {
        const char *how[] = { "sendfile", "copy_file_range", "splice" };
        int src = open("/tmp/fusesrc", O_CREAT | O_RDWR | O_TRUNC, 0600); write(src, p, 300000);
        for (int h = 0; h < 3; h++) for (int back = 0; back < 2; back++) {
            int from = back ? open("copy", O_RDONLY) : src, to = back ? open("/tmp/fusedst", O_CREAT | O_RDWR | O_TRUNC, 0600) : open("copy", O_CREAT | O_WRONLY | O_TRUNC, 0644);
            int pp[2]; pipe(pp); lseek(from, 0, SEEK_SET); size_t all = 0; ssize_t r = 0;
            while (all < 300000) {
                if (h == 0) r = sendfile(to, from, 0, 300000 - all);
                else if (h == 1) r = copy_file_range(from, 0, to, 0, 300000 - all, 0);
                else { r = splice(from, 0, pp[1], 0, 60000, 0); if (r > 0) r = splice(pp[0], 0, to, 0, r, 0); }
                if (r <= 0) break;
                all += r;
            }
            close(to); close(pp[0]); close(pp[1]); if (back) close(from);
            memset(g, 0, 300000); a = open(back ? "/tmp/fusedst" : "copy", O_RDONLY); k = 0; while (k < 300000 && (r = read(a, g + k, 300000 - k)) > 0) k += r; close(a);
            if (all != 300000 || k != 300000 || memcmp(g, p, 300000)) { printf("fuse: %s %s: %zu copied, %zu read\n", how[h], back ? "from it" : "to it", all, k); ck(0, "copied inside the kernel"); }
        }
        close(src); unlink("/tmp/fusesrc"); unlink("/tmp/fusedst"); unlink("copy");
    }
    // another user may not look in (no allow_other)
    e = fork(); if (!e) { setgid(1000); setuid(1000); struct stat q; _exit(stat("/tmp/fusetest/f04", &q) < 0 && errno == EACCES ? 0 : 1); }
    waitpid(e, &w, 0); ck(w == 0, "not for other users");
    // every handle was given back
    usleep(200000); int op = -1, last = -1; while (read(ctl[0], &op, sizeof op) == sizeof op) last = op;
    ck(last == 0, "all handles given back"); if (last) printf("fuse: %d open\n", last);
    // a signal ends the wait for an answer that does not come
    struct sigaction sa = { .sa_handler = tick }; sigaction(SIGALRM, &sa, 0);
    double t = now(); alarm(1); ck(stat("stuck", &st) < 0 && now() - t < 3, "a signal ends the wait");
    // SIGKILL too
    e = fork(); if (!e) { signal(SIGALRM, SIG_DFL); stat("stuck", &st); _exit(0); }
    usleep(300000); t = now(); kill(e, SIGKILL); waitpid(e, &w, 0); ck(now() - t < 3, "SIGKILL ends the wait");
    // the program ends: whoever waits is told so, and nobody waits any longer
    e = fork(); if (!e) { struct stat q; _exit(stat("stuck", &q) < 0 ? errno == ENOTCONN ? 0 : errno : 200); }
    usleep(300000); kill(d, SIGKILL); waitpid(d, &w, 0);
    t = now(); waitpid(e, &w, 0); t = now() - t; ck(w == 0 && t < 3, "the program's end ends the wait"); if (w || t >= 3) printf("fuse: status %#x after %.1f s\n", w, t);
    ck(open("f05", O_RDONLY) < 0, "nothing opens afterwards");
    ck(statfs(".", &sf) < 0 && errno == ENOTCONN, "ENOTCONN");
    if (x != MAP_FAILED) ck(!memcmp(x, "CHANGED", 7), "a mapping stays");
    chdir("/"); ck(!umount(m), "umount"); ck(!rmdir(m), "the directory under it");
    printf(bad ? "fuse: %d failed\n" : "fuse: ok\n", bad);
    return !!bad;
}
