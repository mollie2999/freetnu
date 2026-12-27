/* A USB serial adapter with somebody at the other end who sends everything back (tests/qemu/serial/run.sh).
 *   usage: serial /dev/ttyUSB0        checks it
 *          serial /dev/ttyUSB0 gone   waits until it is pulled out */
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int bad;
#define CHECK(c, ...) do { if (!(c)) { bad = 1; printf("FAILED %d: ", __LINE__); printf(__VA_ARGS__); printf(" (errno %d)\n", errno); } } while (0)
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
static void file(const char *p) { char b[200] = ""; int f = open(p, O_RDONLY); if (f >= 0) { int n = read(f, b, 199); if (n > 0) b[n] = 0; close(f); } printf("%s: %s", p, *b ? b : "missing\n"); }

int main(int c, char **v)
{
	char p[300], q[300]; struct termios t, u; struct stat st; int w; double a;
	int f = open(v[1], O_RDWR | O_NOCTTY); if (f < 0) { perror(v[1]); return 1; }
	if (c > 2) {
		struct pollfd k = { f, POLLIN, 0 }; char b[64];
		printf("waiting\n"); fflush(stdout); tcgetattr(f, &t); cfmakeraw(&t); tcsetattr(f, TCSANOW, &t);
		int r = poll(&k, 1, 60000); printf("poll %d %x, read %zd, write %zd %s, open again %d\n", r, k.revents, read(f, b, 64), write(f, "x", 1), strerror(errno), open(v[1], O_RDWR));
		close(f); sleep(1); printf("node %s\n", stat(v[1], &st) ? "gone" : "still there"); return 0;
	}
	fstat(f, &st); CHECK(S_ISCHR(st.st_mode) && major(st.st_rdev) == 188, "device %u:%u", major(st.st_rdev), minor(st.st_rdev));
	CHECK(isatty(f) && ttyname(f) && !strcmp(ttyname(f), v[1]), "ttyname %s", ttyname(f));
	tcgetattr(f, &t); CHECK(cfgetospeed(&t) == B9600 && (t.c_cflag & CSIZE) == CS8, "starts with %x", t.c_cflag);
	cfmakeraw(&t); cfsetspeed(&t, B115200); t.c_cc[VMIN] = 0; t.c_cc[VTIME] = 5;
	CHECK(!tcsetattr(f, TCSANOW, &t), "tcsetattr"); tcgetattr(f, &u); CHECK(cfgetospeed(&u) == B115200, "speed %x", u.c_cflag);
	a = now(); w = read(f, p, 10); a = now() - a; CHECK(w == 0 && a > 0.4 && a < 0.8, "VTIME: %d after %.2f s", w, a);
	CHECK(!ioctl(f, TIOCMGET, &w) && (w & (TIOCM_DTR | TIOCM_RTS)) == (TIOCM_DTR | TIOCM_RTS), "wires %x", w); printf("wires %x\n", w);
	w = TIOCM_DTR; ioctl(f, TIOCMBIC, &w); ioctl(f, TIOCMGET, &w); CHECK(!(w & TIOCM_DTR) && w & TIOCM_RTS, "wires without DTR %x", w); w = TIOCM_DTR; ioctl(f, TIOCMBIS, &w);
	CHECK(write(f, "hello\n", 6) == 6, "write"); CHECK(!tcdrain(f), "tcdrain");
	for (w = 0, a = now(); w < 6 && now() - a < 3;) { int n = read(f, p + w, 100); if (n > 0) w += n; } CHECK(w == 6 && !memcmp(p, "hello\n", 6), "came back: %d", w);
	/* a lot, both ways at once */
	enum { N = 400000 }; unsigned char *out = malloc(N), *in = malloc(N); unsigned x = 1; for (int i = 0; i < N; i++) { x = x * 1103515245 + 12345; out[i] = x >> 16; }
	t.c_cc[VTIME] = 0; tcsetattr(f, TCSANOW, &t); fcntl(f, F_SETFL, O_NONBLOCK); int s = 0, g = 0; a = now();
	while (g < N && now() - a < 60) {
		struct pollfd k = { f, POLLIN | (s < N ? POLLOUT : 0), 0 }; if (poll(&k, 1, 5000) <= 0) { CHECK(0, "nothing for 5 s: sent %d, got %d", s, g); break; }
		if (k.revents & POLLOUT) { int n = write(f, out + s, N - s); if (n > 0) s += n; }
		if (k.revents & POLLIN) { int n = read(f, in + g, N - g); if (n > 0) g += n; }
	}
	CHECK(s == N && g == N && !memcmp(in, out, N), "sent %d, got %d", s, g); for (int i = 0; i < g; i++) if (in[i] != out[i]) { printf("differs at %d\n", i); break; }
	printf("%d bytes there and back in %.1f s\n", g, now() - a);
	/* nobody reads for a while: nothing may be lost */
	fcntl(f, F_SETFL, 0); s = 0; while (s < 200000) { int n = write(f, out + s, 200000 - s); if (n <= 0) break; s += n; } sleep(2); t.c_cc[VTIME] = 20; tcsetattr(f, TCSANOW, &t);
	for (g = 0; g < s;) { int n = read(f, in + g, 1000); if (n <= 0) break; g += n; } CHECK(g == 200000 && !memcmp(in, out, g), "after a pause %d of %d", g, s);
	/* lines, as the shell has them */
	tcgetattr(f, &t); t.c_iflag |= ICRNL; t.c_lflag |= ICANON; t.c_oflag = 0; tcsetattr(f, TCSANOW, &t); (void)!write(f, "one\rtwo", 7); a = now(); w = read(f, p, 100); CHECK(w == 4 && !memcmp(p, "one\n", 4), "line of %d", w);
	CHECK(!ioctl(f, TIOCEXCL), "TIOCEXCL"); CHECK(!tcsendbreak(f, 0), "break"); struct { int v[20]; } ic; CHECK(!ioctl(f, 0x545D, &ic) && ic.v[4] > 600000, "received %d", ic.v[4]);
	snprintf(q, 300, "/sys/class/tty/%s/device/../../idVendor", v[1] + 5); file(q); snprintf(q, 300, "/sys/class/tty/%s/uevent", v[1] + 5); file(q);
	close(f); sleep(1); f = open(v[1], O_RDWR); CHECK(f >= 0, "opens again"); tcgetattr(f, &t); CHECK(cfgetospeed(&t) == B115200 && t.c_lflag & ICANON && !(t.c_oflag & OPOST), "the settings stay");
	printf("serial: %s\n", bad ? "FAILED" : "all ok"); return bad;
}
