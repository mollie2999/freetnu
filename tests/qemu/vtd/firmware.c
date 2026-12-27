// A firmware that hands the machine over with VT-d still on, for run.sh: an
// empty root table (no device reaches memory) is switched on when the
// bootloader ends the boot services; then the FreeTNU medium is started.
// -DIR: interrupts are turned away too. -DCLR: the USB controllers of bus 0
// lose their addresses.
typedef unsigned long long u64; typedef unsigned int u32; typedef unsigned short u16; typedef unsigned char u8; typedef u64 S; typedef void *H;
#define E __attribute__((ms_abi))
typedef struct { u32 a; u16 b, c; u8 d[8]; } G;
typedef struct { u64 sig; u32 rev, len, crc, res; } Hd;
typedef struct Out { void *r; S (E *put)(struct Out *, u16 *); } Out;
typedef struct { Hd h; void *tpl[2]; S (E *AllocatePages)(int, int, u64, u64 *); void *p1[2]; S (E *AllocatePool)(int, u64, void **); void *p2;
  S (E *CreateEvent)(u32, u64, void (E *)(void *, void *), void *, void **); void *p3[5]; void *p4[3]; S (E *HandleProtocol)(H, G *, void **); void *r; void *p5; S (E *LocateHandle)(int, G *, void *, u64 *, H *);
  void *p6[2]; S (E *LoadImage)(u8, H, void *, void *, u64, H *); S (E *StartImage)(H, u64 *, u16 **); } BS;
typedef struct { G g; void *t; } CT;
typedef struct { Hd h; u16 *v; u32 rev; H ih; void *in; H oh; Out *out; H eh; Out *err; void *rt; BS *bs; u64 n; CT *ct; } ST;
typedef struct File { u64 rev; S (E *Open)(struct File *, struct File **, u16 *, u64, u64); void *c, *d; S (E *Read)(struct File *, u64 *, void *); } File;
typedef struct FS { u64 rev; S (E *Open)(struct FS *, File **); } FS;
static u64 bases[8]; static int nb; static u64 root; static Out *out;
static void wr(u64 a, u32 v) { *(volatile u32 *)a = v; } static u32 rd(u64 a) { return *(volatile u32 *)a; }
static void ol(u16 p, u32 v) { __asm__ volatile("outl %0, %1" :: "a"(v), "Nd"(p)); } static u32 il(u16 p) { u32 v; __asm__ volatile("inl %1, %0" : "=a"(v) : "Nd"(p)); return v; }
static void E leave(void *e, void *c) { for (int i = 0; i < nb; i++) { u64 b = bases[i]; *(volatile u64 *)(b + 0x20) = root; wr(b + 0x18, 1u << 30); while (!(rd(b + 0x1c) & 1u << 30)); wr(b + 0x18, 1u << 31); while (!(rd(b + 0x1c) & 1u << 31));
#ifdef IR
  *(volatile u64 *)(b + 0xb8) = root; wr(b + 0x18, 1u << 31 | 1u << 24); while (!(rd(b + 0x1c) & 1u << 24)); wr(b + 0x18, 1u << 31 | 1u << 25); while (!(rd(b + 0x1c) & 1u << 25));
#endif
  }
#ifdef CLR
  for (int d = 0; d < 32; d++) { u32 a = 0x80000000u | d << 11; ol(0xcf8, a | 8); if (il(0xcfc) >> 8 == 0x0c0330) { ol(0xcf8, a | 4); ol(0xcfc, il(0xcfc) & 0xfff9); ol(0xcf8, a | 0x10); ol(0xcfc, 0); ol(0xcf8, a | 0x14); ol(0xcfc, 0); } }
#endif
}
static int same(G *a, G *b) { for (int i = 0; i < 16; i++) if (((u8 *)a)[i] != ((u8 *)b)[i]) return 0; return 1; }
S E EfiMain(H me, ST *st) {
  BS *bs = st->bs; out = st->out; G acpi = {0x8868e871, 0xe4f1, 0x11d3, {0xbc, 0x22, 0, 0x80, 0xc7, 0x3c, 0x88, 0x81}}, fsg = {0x964e5b22, 0x6459, 0x11d2, {0x8e, 0x39, 0, 0xa0, 0xc9, 0x69, 0x72, 0x3b}}, dpg = {0x09576e91, 0x6d3f, 0x11d2, {0x8e, 0x39, 0, 0xa0, 0xc9, 0x69, 0x72, 0x3b}};
  for (u64 i = 0; i < st->n; i++) if (same(&st->ct[i].g, &acpi)) { u8 *x = *(u8 **)((u8 *)st->ct[i].t + 24); u32 n = (*(u32 *)(x + 4) - 36) / 8; for (u32 k = 0; k < n; k++) { u8 *t = *(u8 **)(x + 36 + 8 * k); if (*(u32 *)t == 0x52414d44) { u32 len = *(u32 *)(t + 4); for (u32 o = 48; o + 16 <= len; o += *(u16 *)(t + o + 2)) if (*(u16 *)(t + o) == 0) bases[nb++] = *(u64 *)(t + o + 8); } } }
  bs->AllocatePages(0, 0, 1, &root); for (int i = 0; i < 512; i++) ((u64 *)root)[i] = 0;
  out->put(out, nb ? u"VT-d stays on\r\n" : u"no VT-d here\r\n");
  void *ev; bs->CreateEvent(0x201, 8, leave, 0, &ev);
  static H hs[64]; u64 sz = sizeof hs; bs->LocateHandle(2, &fsg, 0, &sz, hs);
  for (u64 i = 0; i < sz / 8; i++) { FS *fs; File *r, *f; if (bs->HandleProtocol(hs[i], &fsg, (void **)&fs) || fs->Open(fs, &r)) continue; File *m; if (!r->Open(r, &m, u"\\mine", 1, 0)) continue; if (r->Open(r, &f, u"\\EFI\\BOOT\\BOOTX64.EFI", 1, 0)) continue;
    void *buf; u64 n = 8 << 20; bs->AllocatePool(4, n, &buf); if (f->Read(f, &n, buf)) continue;
    u8 *dp; bs->HandleProtocol(hs[i], &dpg, (void **)&dp); static u8 np[512]; u32 k = 0; while (!(dp[k] == 0x7f)) { u32 l = dp[k + 2] | dp[k + 3] << 8; for (u32 q = 0; q < l; q++) np[k + q] = dp[k + q]; k += l; }
    static u16 nm[] = u"\\EFI\\BOOT\\BOOTX64.EFI"; np[k] = 4; np[k + 1] = 4; np[k + 2] = 4 + sizeof nm; np[k + 3] = 0; for (u32 q = 0; q < sizeof nm; q++) np[k + 4 + q] = ((u8 *)nm)[q]; k += 4 + sizeof nm; np[k] = 0x7f; np[k + 1] = 0xff; np[k + 2] = 4; np[k + 3] = 0;
    H im; S s = bs->LoadImage(0, me, np, buf, n, &im); if (s) { out->put(out, u"cannot load\r\n"); continue; } out->put(out, u"going on\r\n"); bs->StartImage(im, 0, 0); }
  out->put(out, u"nothing to start\r\n"); for (;;); }
