/* Regression test of the input devices that come and go (kernel/src/drivers/
 * evdev.rs, hiddev.rs): a game controller, a pen and a touch screen made with
 * /dev/uhid, whose reports have to arrive as events, and devices made with
 * /dev/uinput. Run it as root. The uinput part passes on Linux too.
 *   usage: inputdev [watch NAME SECONDS]    (watch: what a device says, as text) */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <linux/uhid.h>
#include <linux/uinput.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

static int bad;
#define ok(c, ...) do { if (!(c)) { bad++; printf("FAILED %d: %s: ", __LINE__, #c); printf(__VA_ARGS__); printf(" (errno %d)\n", errno); } } while (0)
#define BIT(a, b) ((a)[(b) / 8] >> ((b) % 8) & 1)

/* the event file of the device with this name, opened */
static int find(const char *name, char *path)
{
	for (int t = 0; t < 40; t++) {
		DIR *d = opendir("/dev/input");
		struct dirent *e;
		while (d && (e = readdir(d))) {
			char n[256] = "", p[300];
			if (strncmp(e->d_name, "event", 5)) continue;
			snprintf(p, sizeof p, "/dev/input/%s", e->d_name);
			int fd = open(p, O_RDWR | O_NONBLOCK);
			if (fd < 0) continue;
			ioctl(fd, EVIOCGNAME(sizeof n), n);
			if (!strcmp(n, name)) { closedir(d); strcpy(path, p); return fd; }
			close(fd);
		}
		if (d) closedir(d);
		usleep(50000);
	}
	return -1;
}

/* the events that are there, as text: "3:0=5 1:304=1 |" (| is SYN_REPORT) */
static char *events(int fd)
{
	static char out[4096];
	struct input_event e[64];
	size_t o = 0;
	ssize_t n;
	struct pollfd p = { fd, POLLIN, 0 };
	poll(&p, 1, 500);
	out[0] = 0;
	while ((n = read(fd, e, sizeof e)) > 0)
		for (size_t i = 0; i < n / sizeof *e; i++)
			o += e[i].type == EV_SYN && !e[i].code ? sprintf(out + o, "|") : sprintf(out + o, "%d:%d=%d ", e[i].type, e[i].code, e[i].value);
	return out;
}
static void want(int line, int fd, const char *w)
{
	char *g = events(fd);
	if (strcmp(g, w)) { bad++; printf("FAILED %d: wanted \"%s\"\n             got \"%s\"\n", line, w, g); }
}
#define WANT(fd, w) want(__LINE__, fd, w)

static int hid(const char *name, const unsigned char *rd, size_t n, int product)
{
	struct uhid_event e = { .type = UHID_CREATE2 };
	int fd = open("/dev/uhid", O_RDWR);
	ok(fd >= 0, "/dev/uhid");
	strcpy((char *)e.u.create2.name, name);
	memcpy(e.u.create2.rd_data, rd, n);
	e.u.create2.rd_size = n; e.u.create2.bus = BUS_BLUETOOTH; e.u.create2.vendor = 0x1209; e.u.create2.product = product; e.u.create2.version = 0x111;
	ok(write(fd, &e, sizeof e) > 0, "create");
	return fd;
}
static void send_(int fd, const unsigned char *r, size_t n)
{
	struct uhid_event e = { .type = UHID_INPUT2 };
	e.u.input2.size = n; memcpy(e.u.input2.data, r, n);
	ok(write(fd, &e, sizeof e) > 0, "report");
}
#define REPORT(fd, ...) do { const unsigned char r_[] = { __VA_ARGS__ }; send_(fd, r_, sizeof r_); } while (0)

/* Two sticks and two triggers (8 bits), a hat, 13 buttons: like Sony's */
static const unsigned char pad_rd[] = {
	0x05, 1, 0x09, 5, 0xA1, 1, 0x85, 1,
	0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35, 0x15, 0, 0x26, 0xFF, 0, 0x75, 8, 0x95, 4, 0x81, 2,
	0x09, 0x39, 0x15, 0, 0x25, 7, 0x35, 0, 0x46, 0x3B, 1, 0x65, 0x14, 0x75, 4, 0x95, 1, 0x81, 0x42, 0x65, 0,
	0x05, 9, 0x19, 1, 0x29, 13, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 13, 0x81, 2, 0x95, 7, 0x81, 1,
	0x05, 1, 0x09, 0x33, 0x09, 0x34, 0x26, 0xFF, 0, 0x75, 8, 0x95, 2, 0x81, 2, 0xC0 };
/* A pen on a screen: tip, barrel, eraser, in range; X, Y, pressure, tilt */
static const unsigned char pen_rd[] = {
	0x05, 0x0D, 0x09, 2, 0xA1, 1, 0x85, 7, 0x09, 0x20, 0xA1, 0,
	0x09, 0x42, 0x09, 0x44, 0x09, 0x45, 0x09, 0x3C, 0x09, 0x32, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 5, 0x81, 2, 0x95, 3, 0x81, 3,
	0x05, 1, 0x09, 0x30, 0x26, 0x10, 0x27, 0x35, 0, 0x46, 0xE8, 3, 0x55, 0x0E, 0x65, 0x11, 0x75, 16, 0x95, 1, 0x81, 2,
	0x09, 0x31, 0x26, 0x88, 0x13, 0x46, 0xF4, 1, 0x81, 2,
	0x05, 0x0D, 0x09, 0x30, 0x26, 0xFF, 0x0F, 0x45, 0, 0x65, 0, 0x55, 0, 0x81, 2,
	0x09, 0x3D, 0x09, 0x3E, 0x15, 0xA6, 0x25, 0x5A, 0x75, 8, 0x95, 2, 0x81, 2, 0xC0, 0xC0 };
/* A touch screen: two fingers in a report, and how many there are */
#define FINGER 0x05, 0x0D, 0x09, 0x22, 0xA1, 2, 0x09, 0x42, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 1, 0x81, 2, 0x95, 7, 0x81, 3, \
	0x09, 0x51, 0x25, 0x7F, 0x75, 8, 0x95, 1, 0x81, 2, 0x05, 1, 0x09, 0x30, 0x26, 0xFF, 0x0F, 0x75, 16, 0x81, 2, 0x09, 0x31, 0x81, 2, 0xC0
static const unsigned char touch_rd[] = { 0x05, 0x0D, 0x09, 4, 0xA1, 1, 0x85, 3, FINGER, FINGER,
	0x05, 0x0D, 0x09, 0x54, 0x25, 0x0A, 0x75, 8, 0x95, 1, 0x81, 2, 0xC0 };

static void controllers(void)
{
	char p[300]; unsigned char b[96] = { 0 }; struct input_id id; struct input_absinfo a; struct stat st;
	int u = hid("Test Pad", pad_rd, sizeof pad_rd, 1), f = find("Test Pad", p);
	ok(f >= 0, "no event file for the controller"); if (f < 0) return;
	ok(!ioctl(f, EVIOCGID, &id) && id.bustype == 5 && id.vendor == 0x1209 && id.product == 1 && id.version == 0x111, "id");
	ok(ioctl(f, EVIOCGBIT(EV_KEY, sizeof b), b) > 0 && BIT(b, BTN_SOUTH) && BIT(b, BTN_THUMBL - 1) && !BIT(b, BTN_THUMBL) && !BIT(b, BTN_TRIGGER), "buttons");
	memset(b, 0, sizeof b);
	ok(ioctl(f, EVIOCGBIT(EV_ABS, 8), b) == 8 && b[0] == 0x3F && b[2] == 3 && !b[1], "axes %02x %02x %02x", b[0], b[1], b[2]);
	ok(!ioctl(f, EVIOCGABS(ABS_X), &a) && a.minimum == 0 && a.maximum == 255 && a.value == 128 && a.flat == 15, "X: %d..%d at %d flat %d", a.minimum, a.maximum, a.value, a.flat);
	ok(!ioctl(f, EVIOCGABS(ABS_HAT0X), &a) && a.minimum == -1 && a.maximum == 1, "hat");
	ok(!fstat(f, &st) && S_ISCHR(st.st_mode) && major(st.st_rdev) == 13 && minor(st.st_rdev) == 64 + atoi(p + 16), "rdev %d:%d of %s", major(st.st_rdev), minor(st.st_rdev), p);
	events(f);
	/* rest; then X, the hat up and right, the first button; then all back */
	REPORT(u, 1, 128, 128, 128, 128, 8, 0, 0, 0, 0);
	WANT(f, "3:2=128 3:5=128 |");
	REPORT(u, 1, 255, 128, 128, 128, 0x11, 0, 0, 0, 200);
	WANT(f, "3:0=255 3:16=1 3:17=-1 1:304=1 3:4=200 |");
	REPORT(u, 1, 128, 128, 128, 128, 0x06, 0, 1, 0, 0);
	WANT(f, "3:0=128 3:16=-1 3:17=0 1:304=0 1:316=1 3:4=0 |");
	/* two who read: each gets everything; one alone after EVIOCGRAB */
	int g = open(p, O_RDONLY | O_NONBLOCK);
	REPORT(u, 1, 128, 128, 128, 128, 8, 0, 0, 0, 0);
	WANT(f, "3:16=0 1:316=0 |"); WANT(g, "3:16=0 1:316=0 |");
	ok(!ioctl(g, EVIOCGRAB, 1) && ioctl(f, EVIOCGRAB, 1) < 0 && errno == EBUSY, "grab");
	REPORT(u, 1, 0, 128, 128, 128, 8, 0, 0, 0, 0);
	WANT(f, ""); WANT(g, "3:0=0 |");
	close(g);
	REPORT(u, 1, 128, 128, 128, 128, 8, 0, 0, 0, 0);
	WANT(f, "3:0=128 |");
	/* unplugged */
	close(u);
	struct pollfd q = { f, POLLIN, 0 }; char c[24];
	ok(poll(&q, 1, 1000) == 1 && q.revents & POLLHUP, "poll %x", q.revents);
	ok(read(f, c, 24) < 0 && errno == ENODEV, "read after it has gone");
	ok(access(p, F_OK) && errno == ENOENT, "%s is still there", p);
	close(f);
}

static void pens(void)
{
	char p[300]; struct input_absinfo a; unsigned char b[8] = { 0 };
	int u = hid("Test Screen", pen_rd, sizeof pen_rd, 2), f = find("Test Screen Pen", p);
	ok(f >= 0, "no event file for the pen"); if (f < 0) return;
	ok(!ioctl(f, EVIOCGABS(ABS_X), &a) && a.maximum == 10000 && a.resolution == 100, "X to %d, %d per mm", a.maximum, a.resolution);
	ok(!ioctl(f, EVIOCGABS(ABS_TILT_X), &a) && a.minimum == -90 && a.maximum == 90, "tilt %d..%d", a.minimum, a.maximum);
	ok(ioctl(f, EVIOCGPROP(8), b) > 0 && BIT(b, INPUT_PROP_DIRECT), "properties");
	REPORT(u, 7, 0x10, 0xE8, 3, 0xD0, 7, 0, 0, 10, 0xF6);
	WANT(f, "3:0=1000 3:1=2000 3:26=10 3:27=-10 1:320=1 |");
	REPORT(u, 7, 0x13, 0xE8, 3, 0xD0, 7, 0, 1, 10, 0xF6);
	WANT(f, "3:24=256 1:330=1 1:331=1 |");
	REPORT(u, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0);
	WANT(f, "1:330=0 1:331=0 1:320=0 |");
	REPORT(u, 7, 0x1C, 0xE8, 3, 0xD0, 7, 5, 0, 10, 0xF6); /* turned round, on the screen */
	WANT(f, "3:24=5 1:330=1 1:321=1 |");
	close(u); close(f);
}

static void screens(void)
{
	char p[300]; int s[11] = { ABS_MT_TRACKING_ID };
	int u = hid("Test Touch", touch_rd, sizeof touch_rd, 3), f = find("Test Touch", p);
	ok(f >= 0, "no event file for the touch screen"); if (f < 0) return;
	REPORT(u, 3, 1, 5, 100, 0, 200, 0, 0, 0, 0, 0, 0, 0, 1);
	WANT(f, "3:57=1 3:53=100 3:54=200 3:0=100 3:1=200 1:330=1 |");
	REPORT(u, 3, 1, 5, 101, 0, 200, 0, 1, 6, 0, 1, 0, 2, 2);
	WANT(f, "3:53=101 3:47=1 3:57=2 3:53=256 3:54=512 3:0=101 |");
	ok(!ioctl(f, EVIOCGMTSLOTS(sizeof s), s) && s[1] == 1 && s[2] == 2 && s[3] == -1, "slots %d %d %d", s[1], s[2], s[3]);
	/* the first finger goes; a frame of three fingers in two reports */
	REPORT(u, 3, 0, 5, 101, 0, 200, 0, 1, 6, 0, 1, 0, 2, 2);
	WANT(f, "3:47=0 3:57=-1 3:0=256 3:1=512 |");
	REPORT(u, 3, 1, 6, 0, 1, 0, 2, 1, 7, 9, 0, 9, 0, 3);
	WANT(f, "");
	REPORT(u, 3, 1, 8, 10, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0);
	WANT(f, "3:57=3 3:53=9 3:54=9 3:47=2 3:57=4 3:53=10 3:54=10 3:0=9 3:1=9 |");
	REPORT(u, 3, 0, 6, 0, 1, 0, 2, 0, 7, 9, 0, 9, 0, 2);
	WANT(f, "3:47=0 3:57=-1 3:47=1 3:57=-1 3:47=2 3:57=-1 1:330=0 |");
	close(u); close(f);
}

static void made(void)
{
	struct uinput_setup s = { .id = { BUS_USB, 0x45e, 0x28e, 0x110 }, .name = "Made Pad" };
	struct uinput_abs_setup a = { .code = ABS_X, .absinfo = { .minimum = -32768, .maximum = 32767, .flat = 128 } };
	char p[300], n[64] = "", q[400]; struct input_absinfo g;
	int u = open("/dev/uinput", O_RDWR | O_NONBLOCK);
	ok(u >= 0, "/dev/uinput"); if (u < 0) return;
	ok(!ioctl(u, UI_SET_EVBIT, EV_KEY) && !ioctl(u, UI_SET_KEYBIT, BTN_SOUTH) && !ioctl(u, UI_SET_KEYBIT, BTN_MODE) && !ioctl(u, UI_SET_EVBIT, EV_ABS), "bits");
	ok(!ioctl(u, UI_ABS_SETUP, &a) && !ioctl(u, UI_DEV_SETUP, &s) && !ioctl(u, UI_DEV_CREATE), "create");
	ok(ioctl(u, UI_GET_SYSNAME(sizeof n), n) > 0 && !strncmp(n, "input", 5), "name %s", n);
	int f = find("Made Pad", p);
	ok(f >= 0, "no event file"); if (f < 0) return;
	snprintf(q, sizeof q, "/sys/devices/virtual/input/%s/capabilities/abs", n);
	int c = open(q, O_RDONLY); char t[8] = ""; ok(c >= 0 && read(c, t, 7) > 0 && atoi(t) == 1, "%s: %s", q, t); close(c);
	ok(!ioctl(f, EVIOCGABS(ABS_X), &g) && g.minimum == -32768 && g.maximum == 32767 && g.flat == 128, "axis");
	struct input_event e[] = { { .type = EV_KEY, .code = BTN_SOUTH, .value = 1 }, { .type = EV_ABS, .code = ABS_X, .value = -5 }, { .type = EV_KEY, .code = BTN_NORTH, .value = 1 }, { .type = EV_SYN } };
	ok(write(u, e, sizeof e) == sizeof e, "events");
	WANT(f, "1:304=1 3:0=-5 |");
	unsigned char k[96] = { 0 };
	ok(ioctl(f, EVIOCGKEY(sizeof k), k) > 0 && BIT(k, BTN_SOUTH) && !BIT(k, BTN_MODE), "keys down");
	ok(!ioctl(u, UI_DEV_DESTROY), "destroy");
	char x[24]; ok(read(f, x, 24) < 0 && errno == ENODEV, "after it");
	close(f); close(u);
	/* the older way, a keyboard with a lamp */
	struct uinput_user_dev o = { .name = "Made Keys", .id = { BUS_USB, 1, 2, 3 } };
	u = open("/dev/uinput", O_RDWR | O_NONBLOCK);
	ioctl(u, UI_SET_EVBIT, EV_KEY); ioctl(u, UI_SET_EVBIT, EV_LED); ioctl(u, UI_SET_LEDBIT, LED_CAPSL);
	for (int i = 1; i < 100; i++) ioctl(u, UI_SET_KEYBIT, i);
	ok(write(u, &o, sizeof o) == sizeof o && !ioctl(u, UI_DEV_CREATE), "the older way");
	f = find("Made Keys", p); ok(f >= 0, "no event file"); if (f < 0) return;
	struct input_event l[] = { { .type = EV_LED, .code = LED_CAPSL, .value = 1 }, { .type = EV_SYN } };
	ok(write(f, l, sizeof l) == sizeof l && read(u, e, sizeof *e) == sizeof *e && e[0].type == EV_LED && e[0].value == 1, "the lamp");
	close(u); close(f);
}

static int watch(const char *name, int seconds)
{
	char p[300]; int f = -1;
	for (int i = 0; i < seconds * 2; i++) {
		if (f < 0) { f = find(name, p); if (f >= 0) printf("%s is %s\n", name, p); }
		if (f < 0) continue;
		char *e = events(f);
		if (*e) printf("%s\n", e);
		struct pollfd q = { f, POLLIN, 0 };
		if (poll(&q, 1, 0) == 1 && q.revents & POLLHUP) { printf("%s has gone\n", p); close(f); f = -1; }
	}
	return 0;
}

int main(int argc, char **argv)
{
	if (argc == 4 && !strcmp(argv[1], "watch")) return watch(argv[2], atoi(argv[3]));
	controllers(); pens(); screens(); made();
	printf("inputdev: %s\n", bad ? "FAILED" : "all ok");
	return !!bad;
}
