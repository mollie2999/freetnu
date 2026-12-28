/* An EFI program that says where it is: what an installer finds where Windows
   has its loader (tests/qemu/partitions.py). */
typedef unsigned short c16;
struct out { void *reset; unsigned long long (*text)(struct out *, const c16 *); };
struct table { char head[24]; c16 *vendor; unsigned rev; void *in, *con, *inh; struct out *out; };
unsigned long long EfiMain(void *me, struct table *t) {
    static const c16 s[] = u"\r\nWINDOWSISHERE\r\n";
    (void)me;
    for (;;) { t->out->text(t->out, s); for (volatile long i = 0; i < 200000000; i++); }
}
