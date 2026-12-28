/* testrtl, usb-testrtl: Realtek's Wi-Fi cards as far as the driver rtw88 sees them, on PCI Express and on USB, with two
 * access points behind them.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No firmware runs here: this answers as it
 * would. There are the power switch (what is off reads 0xea and forgets what is written), the efuse, the loader with
 * its checksum, the list of the pages, both kinds of rings, the mailbox and the commands in packets, the keys, the radio
 * with its channel, the calibrations as far as they are waited for, the scan that the newer firmware does by itself.
 *   chip=        8812ae 8821ae 8723be (descriptors with an OWN bit), 8192ee 8821ce 8822ce (buffer descriptors)
 *                usb-testrtl: 8812au 8821au 8723bu 8192eu 8821cu 8822cu, 8192fu, 8188gu (-device qemu-xhci -device usb-testrtl,...):
 *                pipes instead of rings; the sum over each description and the pipe of each queue are looked at
 *   netdev=      where both access points lead (-netdev user,id=n -device testrtl,chip=8821ae,netdev=n)
 *   ssid= pass=  a network with WPA2 ("FreeTNU-RTL", "freetnu-wifi") on channel 36, or 6 where there is no 5 GHz;
 *                the open one is on channel 6, or 11: SSID-Open
 *   wide=1       the one with WPA2 sends on 40 MHz too where there is no 5 GHz
 *   fw=          the file that has to arrive in the card; else anything does
 *   msi=0        no message ever arrives; lose=N: every Nth does not; intx=1: the card has none, but a wire;
 *                intx=2: and now and then the wire is only touched: a request that is gone before the CPU asks whose it was
 *   hang=1       the card hangs in a transfer until that part of it is reset
 *   crash=MS     the firmware fails so long after each association
 *   full=1       8821ce, 8822ce: there is always a frame that has not gone out yet, and the driver waits for it
 *   log=1        what the driver does, on stderr (2: and each register that it writes); what it does wrong is always told, as "rtl: ERROR"
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/main-loop.h"
#include "qemu/bswap.h"
#include "qapi/error.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/msi.h"
#include "hw/pci/pcie.h"
#include "hw/usb/usb.h"
#include "../usb/desc.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "crypto/hash.h"
#include "crypto/hmac.h"
#include "crypto/cipher.h"
#include "crypto/random.h"
#include "qom/object.h"

#define TYPE_TESTRTL "testrtl"
OBJECT_DECLARE_SIMPLE_TYPE(Rtl, TESTRTL)

enum { SIG_JAGUAR, SIG_N, SIG_21C, SIG_22C, SIG_F };        /* how the strength of the signal is told */
#define OLD_N(s) ((s)->c->sig == SIG_N || (s)->c->sig == SIG_F)     /* the registers of 802.11n */
typedef struct {
    const char *name; uint16_t id;
    bool own, big, two;                             /* OWN bits; the later processor; 2.4 GHz only */
    int desc, sig; uint32_t bar, version; int efuse, mac;
} Chip;
static const Chip chips[] = {
    { "8812ae", 0x8812, true, false, false, 40, SIG_JAGUAR, 0x4000, 0x08002000, 512, 0xd0 },
    { "8821ae", 0x8821, true, false, false, 40, SIG_JAGUAR, 0x4000, 0x00001000, 512, 0xd0 },
    { "8723be", 0xb723, true, false, true, 40, SIG_N, 0x4000, 0x00003000, 512, 0xd0 },
    { "8192ee", 0x818b, false, false, true, 40, SIG_N, 0x4000, 0x08002000, 512, 0xd0 },
    { "8821ce", 0xc821, false, true, false, 48, SIG_21C, 0x10000, 0x00001000, 512, 0xd0 },
    { "8822ce", 0xc822, false, true, false, 48, SIG_22C, 0x10000, 0x08003000, 512, 0x120 },
};
static const Chip sticks[] = {
    { "8812au", 0x8812, true, false, false, 40, SIG_JAGUAR, 0, 0x08002000, 512, 0xd7 },
    { "8821au", 0x0811, true, false, false, 40, SIG_JAGUAR, 0, 0x00001000, 512, 0x107 },
    { "8723bu", 0xb720, true, false, true, 40, SIG_N, 0, 0x00003000, 512, 0x107 },
    { "8192eu", 0x818b, true, false, true, 40, SIG_N, 0, 0x08002000, 512, 0xd7 },
    { "8821cu", 0xc811, true, true, false, 48, SIG_21C, 0, 0x00001000, 512, 0x107 },
    { "8822cu", 0xc82c, true, true, false, 48, SIG_22C, 0, 0x08003000, 512, 0x157 },
    { "8192fu", 0xf192, true, false, true, 40, SIG_F, 0, 0x08001000, 512, 0x107 },
    { "8188gu", 0xb711, true, false, true, 40, SIG_F, 0, 0, 512, 0x11a },
};
#define IS_F(s) ((s)->c->id == 0xf192)
#define IS_G(s) ((s)->c->id == 0xb711)
/* the rings: where they are, the bit or the index that says "look", the interrupt when one is done */
enum { BK, BE, VI, VO, BCN, MG, HI, H2C, NQ };
static const char *const qname[NQ] = { "BK", "BE", "VI", "VO", "beacon", "management", "high", "command" };
static const struct { uint16_t base, num, idx; uint8_t kick, done; } own_q[NQ] = {
    [BK] = { 0x338, 0, 0, 0, 5 }, [BE] = { 0x330, 0, 0, 1, 4 }, [VI] = { 0x328, 0, 0, 2, 3 }, [VO] = { 0x320, 0, 0, 3, 2 },
    [BCN] = { 0x308, 0, 0, 4 }, [MG] = { 0x318, 0, 0, 6, 6 }, [HI] = { 0x310, 0, 0, 7, 7 },
}, bd_q[NQ] = {
    [BK] = { 0x330, 0x38a, 0x3ac, 0, 5 }, [BE] = { 0x328, 0x388, 0x3a8, 0, 4 }, [VI] = { 0x320, 0x386, 0x3a4, 0, 3 }, [VO] = { 0x318, 0x384, 0x3a0, 0, 2 },
    [BCN] = { 0x308 }, [MG] = { 0x310, 0x380, 0x3b0, 0, 6 }, [HI] = { 0x340, 0x38c, 0x3b8, 0, 7 }, [H2C] = { 0x1320, 0x1328, 0x132c },
};
#define ROK 1
#define RDU 2

typedef struct { int chan, freq; bool wpa; uint8_t bssid[6]; char ssid[33]; } Ap;
typedef struct { uint8_t *b; int n; } Msg;          /* the 24 bytes that describe it, the signal, the frame */

struct Rtl {
    PCIDevice dev;
    MemoryRegion io, bar;
    void *usb;                                      /* the stick this is, if it is one */
    uint32_t opt, pad;                              /* what it keeps while it is off the bus: 0x74, 0xc4 */
    uint32_t side_reg[64];                          /* 8188gu: what else is at 0x80 to 0xff */
    NICState *nic;
    NICConf conf;
    char *chip, *ssid, *pass, *fw;
    uint32_t wide, msi, lose, intx, hang, crash, full, log;
    const Chip *c;
    uint8_t *reg, *ram, *pages, *file;              /* the registers, the firmware's memory, the memory for frames, fw= */
    gsize file_n;
    uint8_t efuse[1024];
    uint32_t rf[2][256], cam[256];
    uint8_t llt[256];
    bool on, runs, level, checked, dead;
    uint32_t at[NQ], rx_at, tag, fw_n, fw_at, kicks;
    unsigned irqs, errors, tx, rxn, lost;
    QEMUBH *bh;
    QEMUTimer *blip, *cpu, *eapol, *beacon, *fail, *scan;
    uint8_t list[512]; int list_n, list_at, home; uint32_t looks, told[32], told_n, side;     /* the channels that the firmware goes through by itself; where it comes from */
    GQueue rx;
    /* the network */
    Ap ap[2], *ap_on;
    int step;
    bool authed, assoc, keyed;
    int64_t since;
    uint8_t pmk[32], ptk[48], gtk[16], anonce[32];
    uint64_t replay, pn, pn_in;
    uint16_t seq, qseq;
};

#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "rtl: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "rtl: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
static uint32_t L(Rtl *s, uint32_t a) { return ldl_le_p(s->reg + a); }
static uint32_t Wd(Rtl *s, uint32_t a) { return lduw_le_p(s->reg + a); }
static void S(Rtl *s, uint32_t a, uint32_t v) { stl_le_p(s->reg + a, v); }
static int64_t now(void) { return qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL); }

/* ---- interrupts ---- */

static void usb_wake(Rtl *s);
static void irq(Rtl *s)
{
    if (s->usb) { return; }
    bool v = (L(s, 0xb4) & L(s, 0xb0)) || (L(s, 0xbc) & L(s, 0xb8)) || (s->c->big && (L(s, 0x10bc) & L(s, 0x10b8)));
    if (msi_enabled(&s->dev)) {
        if (v && !s->level) {                       /* (a message is only sent when it begins) */
            s->irqs++;
            if (s->msi && !(s->lose && s->irqs % s->lose == 0)) { msi_notify(&s->dev, 0); }
        }
    } else { pci_set_irq(&s->dev, v); }
    if (s->log > 1 && s->level != v) { fprintf(stderr, "rtl: %.2f ms: interrupt %d\n", qemu_clock_get_us(QEMU_CLOCK_VIRTUAL) / 1e3, v); }
    s->level = v;
}
static void touch(void *o)
{
    Rtl *s = o;
    if (!s->level && s->on) { pci_set_irq(&s->dev, 1); pci_set_irq(&s->dev, 0); }
    timer_mod(s->blip, now() + 200);
}
static void raise_irq(Rtl *s, uint32_t a, uint32_t bits) { S(s, a, L(s, a) | bits); irq(s); }

/* ---- to the host ---- */

/* which queues are stopped; bit 15 of the newer cards is no queue: receive descriptors get a running number */
static int stopped(Rtl *s) { return s->reg[0x301] & (s->c->own ? 0xff : 0x7f); }
static bool rx_on(Rtl *s) { if (s->usb) { return s->on && (Wd(s, 0x100) & 0x8a) == 0x8a && !(s->reg[0x286] & 4) && !s->dead; } return s->on && (Wd(s, 0x100) & 0x8a) == 0x8a && !(s->reg[0x286] & 4) && L(s, s->c->own ? 0x340 : 0x338) && !stopped(s) && !s->hang && !s->dead; }

static void rx_flush(Rtl *s)
{
    bool any = false;
    if (s->usb) { usb_wake(s); return; }
    while (!g_queue_is_empty(&s->rx) && rx_on(s)) {
        Msg *m = g_queue_peek_head(&s->rx);
        if (s->c->own) {
            uint8_t d[32]; uint32_t at = L(s, 0x340) + 32 * s->rx_at, w0;
            pci_dma_read(&s->dev, at, d, 32); w0 = ldl_le_p(d);
            if (!(w0 >> 31)) { raise_irq(s, 0xb4, RDU); break; }
            if (!ldl_le_p(d + 24)) { ERR(s, "receive descriptor %u has no buffer", s->rx_at); }
            if ((w0 & 0x3fff) < m->n - 24) { ERR(s, "a frame of %d bytes, and a buffer of %u", m->n - 24, w0 & 0x3fff); }
            else { pci_dma_write(&s->dev, ldl_le_p(d + 24), m->b + 24, m->n - 24); }
            memcpy(d, m->b, 24); stl_le_p(d, (ldl_le_p(d) & ~(3u << 30)) | (w0 & (1u << 30)));
            pci_dma_write(&s->dev, at + 4, d + 4, 20); smp_wmb(); pci_dma_write(&s->dev, at, d, 4);
            s->rx_at = w0 & (1u << 30) ? 0 : s->rx_at + 1;
            if (s->rx_at >= 4096) { ERR(s, "the receive ring has no end"); s->rx_at = 0; }
        } else {
            uint32_t n = Wd(s, 0x382) & 0xfff, hw = Wd(s, 0x3b6) & 0xfff, host = Wd(s, 0x3b4) & 0xfff; uint8_t d[8];
            if (!n) { break; }
            if ((hw + 1) % n == host) { raise_irq(s, 0xb4, RDU); break; }
            pci_dma_read(&s->dev, L(s, 0x338) + 8 * hw, d, 8);
            if (!ldl_le_p(d + 4) || lduw_le_p(d) < m->n) { ERR(s, "receive buffer %u: %u bytes at %x for %d", hw, lduw_le_p(d), ldl_le_p(d + 4), m->n); }
            else { pci_dma_write(&s->dev, ldl_le_p(d + 4), m->b, m->n); }
            stw_le_p(d + 2, s->tag); s->tag = (s->tag + 1) % 8192; pci_dma_write(&s->dev, L(s, 0x338) + 8 * hw, d, 8);
            stw_le_p(s->reg + 0x3b6, (hw + 1) % n);
        }
        g_queue_pop_head(&s->rx); g_free(m->b); g_free(m); s->rxn++; any = true;
    }
    if (any) { raise_irq(s, 0xb4, ROK); }
}
static void rx_put(Rtl *s, Msg *m)
{
    if (g_queue_get_length(&s->rx) > 768) { g_free(m->b); g_free(m); s->lost++; raise_irq(s, 0xbc, 1 << 8); return; }
    g_queue_push_tail(&s->rx, m); qemu_bh_schedule(s->bh);
}
/* The channel it sends on: the radio is tuned to the middle of 20, 40 or 80 MHz, and 0x483 says which part is the first. */
static int channel(Rtl *s)
{
    static const int8_t part[16] = { 0, 2, -2, 6, -6 };
    if (s->looks) { return s->looks & 0xff; }
    return (s->rf[0][0x18] & 0xff) + (Wd(s, 0x668) >> 7 & 3 ? part[s->reg[0x483] & 15] : 0);
}
/* a message of the firmware */
static void c2h(Rtl *s, int id, const uint8_t *p, int n)
{
    Msg *m = g_new(Msg, 1);
    if (!s->runs) { g_free(m); return; }
    m->n = 24 + 2 + n; m->b = g_malloc0(m->n);
    stl_le_p(m->b, 2 + n); stl_le_p(m->b + 8, 1 << 28); m->b[24] = id; m->b[25] = s->seq; memcpy(m->b + 26, p, n);
    rx_put(s, m);
}
/* a frame from the air; enc: 0, or how it was (its IV and room for its MIC are still there) */
static void from_air(Rtl *s, Ap *a, const uint8_t *f, int n, int rate, int enc)
{
    uint32_t rcr = L(s, 0x608); int info = rcr >> 28 & 1 ? 32 : 0; bool mgmt = !(f[0] & 0x0c), bcn = f[0] == 0x80;
    int sub = f[0] >> 4; uint8_t *p; Msg *m;
    if (!rx_on(s) || channel(s) != a->chan || s->reg[0x522] == 0xff) { return; }
    if (!(Wd(s, mgmt ? 0x6a0 : 0x6a4) >> sub & 1)) { if (!mgmt && s->assoc) { ERR(s, "the filter keeps data out (%04x)", Wd(s, 0x6a4)); } return; }
    if (((bcn && rcr >> 7 & 1) || (!mgmt && rcr >> 6 & 1)) && memcmp(s->reg + 0x618, a->bssid, 6)) { if (!mgmt && now() - s->since > 1500) { ERR(s, "data from an access point that the card was not told of"); } return; }
    if (!(f[4] & 1) && memcmp(s->reg + 0x610, f + 4, 6)) { ERR(s, "a frame for us, and the card has another address"); return; }
    if (!(f[4] & 1) && !(rcr & 2)) { ERR(s, "the filter keeps frames for us out (%08x)", rcr); return; }
    m = g_new(Msg, 1); m->n = 24 + info + n + (rcr >> 31 ? 4 : 0); p = m->b = g_malloc0(m->n);
    stl_le_p(p, (n + (rcr >> 31 ? 4 : 0)) | info / 8 << 16 | (enc ? 4 : 0) << 20 | (info ? 1 << 26 : 0));
    stl_le_p(p + 12, rate); stl_le_p(p + 16, (rate >= 0x2c ? 2 : 0) << 4); stl_le_p(p + 20, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL));
    if (info) {
        uint8_t *q = p + 24;                        /* -50 dBm */
        switch (s->c->sig) {
        case SIG_JAGUAR: if (rate < 4) { q[5] = s->c->id == 0x8812 ? 5 << 5 | 14 : 4 << 5 | 10; } else { q[0] = q[1] = 60; stw_le_p(q + 2, a->chan); } break;
        case SIG_N: q[0] = q[1] = 30; q[4] = 120; q[5] = rate < 4 ? 6 << 5 | 5 : 0; break;
        case SIG_F: case SIG_21C: q[0] = rate < 4 ? 0 : 1; q[1] = 60; if (rate < 4) { q[13] = 3 << 5 | 14; } else { q[15] = (Wd(s, 0x668) >> 7 & 3) << 4; } break;
        case SIG_22C: q[0] = rate < 4 ? 0 : 1; q[1] = 60; q[6] = a->chan; if (rate < 4) { q[2] = (s->reg[0x1a98] >> 6 & 3) << 4 | (s->reg[0x1a73] & 15); q[16] = 60; q[19] = q[2]; } else { q[2] = 60; } break;
        }
    }
    memcpy(p + 24 + info, f, n);
    rx_put(s, m);
}

/* ---- the access point (as in dev-testath.c) ---- */

static void hmac(const uint8_t *k, int kn, const struct iovec *v, int nv, uint8_t out[20])
{
    g_autoptr(QCryptoHmac) h = qcrypto_hmac_new(QCRYPTO_HASH_ALGO_SHA1, k, kn, &error_abort);
    uint8_t *r = out; size_t n = 20;
    qcrypto_hmac_bytesv(h, v, nv, &r, &n, &error_abort);
}
static void pbkdf2(const char *pass, const char *ssid, uint8_t out[32])
{
    for (int b = 1; b <= 2; b++) {
        uint8_t c[4] = { 0, 0, 0, b }, u[20], t[20];
        struct iovec v[2] = { { (void *)ssid, strlen(ssid) }, { c, 4 } }, w = { u, 20 };
        hmac((const uint8_t *)pass, strlen(pass), v, 2, u);
        memcpy(t, u, 20);
        for (int i = 1; i < 4096; i++) { hmac((const uint8_t *)pass, strlen(pass), &w, 1, u); for (int j = 0; j < 20; j++) { t[j] ^= u[j]; } }
        memcpy(out + 20 * (b - 1), t, b == 1 ? 20 : 12);
    }
}
static void aes_wrap(const uint8_t kek[16], uint8_t *p /* 8 before it */, int n)
{
    g_autoptr(QCryptoCipher) c = qcrypto_cipher_new(QCRYPTO_CIPHER_ALGO_AES_128, QCRYPTO_CIPHER_MODE_ECB, kek, 16, &error_abort);
    uint8_t a[8]; memset(a, 0xa6, 8);
    for (int j = 0; j < 6; j++) {
        for (int i = 1; i <= n / 8; i++) {
            uint8_t b[16], o[16];
            memcpy(b, a, 8); memcpy(b + 8, p + 8 * i, 8);
            qcrypto_cipher_encrypt(c, b, o, 16, &error_abort);
            memcpy(a, o, 8); a[7] ^= n / 8 * j + i;
            memcpy(p + 8 * i, o + 8, 8);
        }
    }
    memcpy(p, a, 8);
}

static const uint8_t rsn[] = { 48, 20, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 2, 0, 0 };
static int ies(Rtl *s, Ap *a, uint8_t *p, bool ssid)
{
    uint8_t *q = p;
    static const uint8_t ra[] = { 1, 8, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c }, rg[] = { 1, 8, 0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24, 50, 4, 0x30, 0x48, 0x60, 0x6c };
    static const uint8_t wmm[] = { 221, 24, 0, 0x50, 0xf2, 2, 1, 1, 0, 0, 3, 0xa4, 0, 0, 0x27, 0xa4, 0, 0, 0x42, 0x43, 0x5e, 0, 0x62, 0x32, 0x2f, 0 };
    if (ssid) { *q++ = 0; *q++ = strlen(a->ssid); memcpy(q, a->ssid, strlen(a->ssid)); q += strlen(a->ssid); }
    if (a->freq > 5000) { memcpy(q, ra, sizeof(ra)); q += sizeof(ra); } else { memcpy(q, rg, sizeof(rg)); q += sizeof(rg); }
    *q++ = 3; *q++ = 1; *q++ = a->chan;
    if (a->wpa) { memcpy(q, rsn, sizeof(rsn)); q += sizeof(rsn); }
    *q++ = 45; *q++ = 26; memset(q, 0, 26); q[0] = a->freq > 5000 ? 0x6f : a->wpa && s->wide ? 0x2e : 0x2c; q[1] = 0x01; q[2] = 0x17; q[3] = q[4] = 0xff; q += 26;
    *q++ = 61; *q++ = 22; memset(q, 0, 22); q[0] = a->chan; q[1] = a->freq > 5000 || (a->wpa && s->wide) ? 5 : 0; q += 22;
    if (a->freq > 5000) {
        static const uint8_t vht[] = { 191, 12, 0xb2, 0x01, 0x80, 0x33, 0xfa, 0xff, 0, 0, 0xfa, 0xff, 0, 0, 192, 5, 1, 42, 0, 0xfc, 0xff };
        memcpy(q, vht, sizeof(vht)); q += sizeof(vht);
    }
    memcpy(q, wmm, sizeof(wmm)); q += sizeof(wmm);
    return q - p;
}
static void mgmt(Rtl *s, Ap *a, uint8_t fc, const uint8_t *body, int n)
{
    uint8_t f[600] = { fc };
    memcpy(f + 4, s->conf.macaddr.a, 6);
    if (fc == 0x80) { memset(f + 4, 0xff, 6); }
    memcpy(f + 10, a->bssid, 6); memcpy(f + 16, a->bssid, 6);
    stw_le_p(f + 22, (s->seq++ & 0xfff) << 4);
    memcpy(f + 24, body, n);
    from_air(s, a, f, 24 + n, a->freq > 5000 ? 4 : 0, 0);
}
static void beacon(Rtl *s, Ap *a, uint8_t fc)
{
    uint8_t b[400] = { 0 };
    stq_le_p(b, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); stw_le_p(b + 8, 100); stw_le_p(b + 10, a->wpa ? 0x11 : 0x01);
    mgmt(s, a, fc, b, 12 + ies(s, a, b + 12, true));
}
static void beacon_step(void *o)
{
    Rtl *s = o;
    for (int i = 0; i < 2; i++) { beacon(s, &s->ap[i], 0x80); }
    timer_mod(s->beacon, now() + 102);
}

/* the key the card would use: for one address, or the group's */
static const uint32_t *key(Rtl *s, const uint8_t *mac, int group)
{
    for (int i = 0; i < 256; i += 8) {
        const uint32_t *k = s->cam + i; uint8_t a[6];
        stw_le_p(a, k[0] >> 16); stl_le_p(a + 2, k[1]);
        if ((k[0] >> 15 & 1) && (group ? (k[0] >> 6 & 1) && (k[0] & 3) == group : !(k[0] >> 6 & 1) && !memcmp(a, mac, 6))) { return k; }
    }
    return NULL;
}
static bool key_is(Rtl *s, const uint8_t *mac, int group, const uint8_t *want, const char *what)
{
    const uint32_t *k = key(s, mac, group); uint8_t b[16];
    if (!(Wd(s, 0x100) >> 9 & 1) || (L(s, 0x680) & 0xc) != 0xc) { ERR(s, "%s, and the part for the keys is off (%x, %x)", what, Wd(s, 0x100), L(s, 0x680)); return false; }
    if (!k) { ERR(s, "%s, and the card has no key for it", what); return false; }
    for (int i = 0; i < 4; i++) { stl_le_p(b + 4 * i, k[2 + i]); }
    if ((k[0] >> 2 & 7) != 4 || memcmp(b, want, 16)) { ERR(s, "%s, and the card's key is not the one agreed on", what); return false; }
    return true;
}
/* an Ethernet frame for the station */
static void rx_data(Rtl *s, const uint8_t *eth, int n, bool enc)
{
    uint8_t f[2400] = { 0 }; bool mc = eth[0] & 1; int h = mc ? 24 : 26, at;
    if (n > 2000) { return; }
    if (enc && !key_is(s, s->ap_on->bssid, mc ? 1 : 0, mc ? s->gtk : s->ptk + 32, mc ? "a frame for all" : "a frame for us")) { return; }
    SAY(s, "for the station: %d bytes, type %02x%02x%s", n, eth[12], eth[13], enc ? ", encrypted" : "");
    f[0] = mc ? 0x08 : 0x88; f[1] = 0x02 | (enc ? 0x40 : 0);
    memcpy(f + 4, eth, 6); memcpy(f + 10, s->ap_on->bssid, 6); memcpy(f + 16, eth + 6, 6);
    stw_le_p(f + 22, ((mc ? s->seq++ : s->qseq++) & 0xfff) << 4);
    at = h;
    if (enc) { s->pn++; f[at] = s->pn; f[at + 1] = s->pn >> 8; f[at + 3] = 0x20 | (mc ? 0x40 : 0); stl_le_p(f + at + 4, s->pn >> 16); at += 8; }
    memcpy(f + at, "\xaa\xaa\x03\0\0\0", 6); memcpy(f + at + 6, eth + 12, n - 12);
    at += 6 + n - 12 + (enc ? 8 : 0);
    from_air(s, s->ap_on, f, at, mc ? 4 : s->ap_on->freq > 5000 ? 0x35 : 0x13, enc);
}

/* ---- the four messages of WPA2 ---- */

static void eapol(Rtl *s, uint16_t info, const uint8_t *data, int dn)
{
    uint8_t f[400] = { 0 }, *k = f + 14, mic[20];
    memcpy(f, s->conf.macaddr.a, 6); memcpy(f + 6, s->ap_on->bssid, 6); f[12] = 0x88; f[13] = 0x8e;
    k[0] = 2; k[1] = 3; stw_be_p(k + 2, 95 + dn); k[4] = 2; stw_be_p(k + 5, info); stw_be_p(k + 7, 16);
    stq_be_p(k + 9, ++s->replay); memcpy(k + 17, s->anonce, 32); stw_be_p(k + 97, dn);
    if (dn) { memcpy(k + 99, data, dn); }
    if (info & 0x100) { struct iovec v = { k, 99 + dn }; hmac(s->ptk, 16, &v, 1, mic); memcpy(k + 81, mic, 16); }
    rx_data(s, f, 14 + 99 + dn, false);
}
static void eapol_step(void *o)
{
    Rtl *s = o;
    if (!s->assoc || !s->ap_on->wpa || s->step == 0) { return; }
    if (s->step == 1) {
        qcrypto_random_bytes(s->anonce, 32, &error_abort);
        eapol(s, 0x008a, NULL, 0);
    } else if (s->step == 2) {
        uint8_t d[8 + 64] = { 0 }; int n = sizeof(rsn);
        memcpy(d + 8, rsn, n);
        memcpy(d + 8 + n, "\xdd\x16\x00\x0f\xac\x01\x01\x00", 8); memcpy(d + 8 + n + 8, s->gtk, 16); n += 24;
        if (n % 8) { d[8 + n] = 0xdd; n = ROUND_UP(n, 8); }
        aes_wrap(s->ptk + 16, d, n);
        eapol(s, 0x13ca, d, n + 8);
    }
    timer_mod(s->eapol, now() + 1000);
}
static void eapol_came(Rtl *s, const uint8_t *k, int n)
{
    uint16_t info = lduw_be_p(k + 5);
    uint8_t c[200], mic[20], mine[16];
    if (n < 99 || n > sizeof(c) || k[1] != 3) { ERR(s, "EAPOL of %d bytes, type %d", n, k[1]); return; }
    if (s->step == 1 && !(info & 0x200)) {
        uint8_t d[1 + 76 + 1] = { 0 }, t[60]; const uint8_t *me = s->ap_on->bssid, *it = s->conf.macaddr.a;
        const char *l = "Pairwise key expansion";
        bool lo = memcmp(me, it, 6) < 0, no = memcmp(s->anonce, k + 17, 32) < 0;
        memcpy(d + 1, lo ? me : it, 6); memcpy(d + 7, lo ? it : me, 6);
        memcpy(d + 13, no ? s->anonce : k + 17, 32); memcpy(d + 45, no ? k + 17 : s->anonce, 32);
        for (int i = 0; i < 3; i++) { struct iovec v[2] = { { (void *)l, strlen(l) }, { d, 78 } }; d[77] = i; hmac(s->pmk, 32, v, 2, t + 20 * i); }
        memcpy(s->ptk, t, 48);
    }
    memcpy(c, k, n); memcpy(mine, c + 81, 16); memset(c + 81, 0, 16);
    { struct iovec v = { c, n }; hmac(s->ptk, 16, &v, 1, mic); }
    if (memcmp(mic, mine, 16)) { SAY(s, "message %d: wrong passphrase", s->step * 2); return; }
    if (s->step == 1) { SAY(s, "message 2 is right"); s->step = 2; eapol_step(s); }
    else if (s->step == 2) { SAY(s, "message 4 is right: the network is open to it"); s->step = 0; s->keyed = true; s->since = now(); timer_del(s->eapol); }
}

/* ---- what the station sends ---- */

static void gone(Rtl *s)
{
    if (s->assoc) { SAY(s, "leaves %s: %u frames sent, %u received, %u lost, %u interrupts", s->ap_on->ssid, s->tx, s->rxn, s->lost, s->irqs); }
    s->authed = s->assoc = s->keyed = false; s->step = 0; timer_del(s->eapol);
}
static void sent_mgmt(Rtl *s, Ap *a, const uint8_t *f, int n)
{
    uint8_t b[400] = { 0 };
    SAY(s, "sends a frame %02x of %d bytes on channel %u", f[0], n, channel(s));
    if (f[0] == 0x40) { for (int i = 0; i < 2; i++) { beacon(s, &s->ap[i], 0x50); } return; }
    if (!a) { return; }
    switch (f[0]) {
    case 0xb0:
        gone(s); s->ap_on = a; s->authed = true;
        stw_le_p(b + 2, 2); mgmt(s, a, 0xb0, b, 6); break;
    case 0x00: case 0x20:
        if (!s->authed || a != s->ap_on) { ERR(s, "association without authentication"); return; }
        if (a->wpa && !memmem(f, n, rsn, 8)) { ERR(s, "association without RSN"); }
        stw_le_p(b, a->wpa ? 0x11 : 1); stw_le_p(b + 4, 0xc001);
        s->assoc = true; s->since = now(); if (s->crash) { timer_mod(s->fail, now() + s->crash); } s->qseq = 0; s->pn = s->pn_in = 0; mgmt(s, a, f[0] + 0x10, b, 6 + ies(s, a, b + 6, false));
        if (a->wpa) { s->step = 1; timer_mod(s->eapol, now() + 20); }
        break;
    case 0xc0: case 0xa0: gone(s); break;
    case 0xd0:
        if (n >= 33 && f[24] == 3 && f[25] == 0) {  /* frames in blocks: agreed, and for our own too */
            uint8_t r[9] = { 3, 1, f[26], 0, 0, f[27], f[28], 0, 0 }, q[9] = { 3, 0, 1, 0x02, 0x10, 0, 0 };
            SAY(s, "blocks for TID %u", f[27] >> 2 & 15); mgmt(s, a, 0xd0, r, 9);
            stw_le_p(q + 7, (s->qseq & 0xfff) << 4); mgmt(s, a, 0xd0, q, 9);
        } else if (n >= 33 && f[24] == 3 && f[25] == 1) { SAY(s, "blocks for the station: %s", lduw_le_p(f + 27) ? "no" : "yes"); }
        break;
    }
}
/* Whether somebody heard it. */
static bool to_air(Rtl *s, const uint8_t *d, const uint8_t *f, int n, int q)
{
    uint8_t b[2400]; int h = f[0] & 0x80 ? 26 : 24, qsel = d[5] & 0x1f; bool data = (f[0] & 0x0c) == 8, to_all = f[4] & 1; uint64_t at;
    Ap *a = NULL; static const uint8_t tid_q[8] = { BE, BK, BK, BE, VI, VI, VO, VO };
    for (int i = 0; i < 2; i++) { if (!memcmp(f + 4, s->ap[i].bssid, 6) && channel(s) == s->ap[i].chan) { a = &s->ap[i]; } }
    s->tx++;
    if (n < 24 && (f[0] & 0x0c) != 4) { ERR(s, "a frame of %d bytes", n); return false; }
    if (q == MG ? qsel != 0x12 : q == HI ? qsel != 0x11 : qsel > 7 || tid_q[qsel] != q) { ERR(s, "a frame for queue %02x in the ring %s", qsel, qname[q]); }
    if (memcmp(f + 10, s->conf.macaddr.a, 6) && (f[0] & 0x0c) != 4) { ERR(s, "a frame from another address (%02x)", f[0]); }
    if (memcmp(s->reg + 0x610, s->conf.macaddr.a, 6)) { ERR(s, "it sends, and the card does not have its address"); }
    if (!(f[0] & 0x0c)) { sent_mgmt(s, a, f, n); return a || to_all; }
    if (!data || !a) { return a != NULL; }
    if (f[0] & 0x40) { return true; }               /* (null data: are you there?) */
    if (!s->assoc || a != s->ap_on) { SAY(s, "data without a network"); return true; }
    if ((f[1] & 0x40) != (d[6] >> 6 ? 0x40 : 0)) { ERR(s, "encrypted by its head (%02x), and by its description (%d) not", f[1], d[6] >> 6); }
    if (f[1] & 0x40) {
        if (d[6] >> 6 != 3) { ERR(s, "the cipher %d", d[6] >> 6); }
        if (!key_is(s, a->bssid, 0, s->ptk + 32, "an encrypted frame")) { return true; }
        if (n < h + 8 || (f[h + 3] & 0xe0) != 0x20) { ERR(s, "an encrypted frame without its number"); return true; }
        at = f[h] | f[h + 1] << 8 | (uint64_t)ldl_le_p(f + h + 4) << 16;    /* (the driver counts, the card only encrypts) */
        if (at <= s->pn_in) { ERR(s, "the number %d after %d: a real one would throw it away", (int)at, (int)s->pn_in); }
        s->pn_in = at; h += 8;
    }
    if ((f[0] & 0x80) && (f[24] & 0x80)) { ERR(s, "two frames in one"); return true; }
    if (n < h + 8 || memcmp(f + h, "\xaa\xaa\x03", 3)) { ERR(s, "data without LLC (%d bytes, %02x %02x)", n, f[h], f[h + 1]); return true; }
    if (n - h - 6 + 12 > sizeof(b)) { return true; }
    memcpy(b, f + 16, 6); memcpy(b + 6, f + 10, 6); memcpy(b + 12, f + h + 6, n - h - 6); n = n - h - 6 + 12;
    SAY(s, "from the station: %d bytes, type %02x%02x%s%s", n, b[12], b[13], f[1] & 0x40 ? "" : ", in the clear", d[9] & 0x10 ? ", in blocks" : "");
    if (b[12] == 0x88 && b[13] == 0x8e) { eapol_came(s, b + 14, n - 14); return true; }
    if (a->wpa && !s->keyed) { ERR(s, "data before the keys"); return true; }
    if (a->wpa && !(f[1] & 0x40)) { ERR(s, "data in the clear"); return true; }
    qemu_send_packet(qemu_get_queue(s->nic), b, n);
    return true;
}
static ssize_t rtl_receive(NetClientState *nc, const uint8_t *b, size_t n)
{
    Rtl *s = qemu_get_nic_opaque(nc);
    if (!s->assoc || (s->ap_on->wpa && !s->keyed) || n > 1514 || n < 14) { return n; }
    if (!(b[0] & 1) && memcmp(b, s->conf.macaddr.a, 6)) { return n; }
    rx_data(s, b, n, s->ap_on->wpa);
    return n;
}
static NetClientInfo rtl_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = rtl_receive };

/* ---- the firmware ---- */

static void command(Rtl *s, const uint8_t *m)
{
    int id = m[0];
    SAY(s, "command %02x: %02x %02x %02x %02x %02x %02x %02x", id, m[1], m[2], m[3], m[4], m[5], m[6], m[7]);
    switch (id) {
    case 0x20:                                      /* sleep between beacons */
        if (m[1] & 0x7f) { s->reg[0x604] |= 0x80; } else { uint8_t r[8] = { 0 }; s->reg[0x604] &= ~0x80; if (s->c->big) { c2h(s, 0x32, r, 8); } }
        break;
    case 0x59: if (!m[1]) { uint8_t r[8] = { 0 }; c2h(s, 0x38, r, 8); } break;     /* (how much is going on) */
    case 0x61: { uint8_t r[8] = { 1 }; c2h(s, 0x09, r, 8); break; }     /* (Bluetooth has nothing to do) */
    case 0x6d: s->reg[0x1e7] |= 1; s->reg[0x49c] |= 1; break;
    }
}
/* The firmware looks for networks by itself: it tells of each channel before and after it goes there, and sends what it was given. */
static void look(void *o)
{
    Rtl *s = o; uint8_t r[8] = { 0x22 }; const uint8_t *c = s->list + s->list_at;
    if (!s->runs || !s->on) { s->looks = 0; return; }
    if (s->list_at >= s->list_n) {
        uint8_t e[8] = { 3 };
        SAY(s, "the firmware has looked, and goes back to channel %d", s->home);
        s->looks = s->told_n = 0; if (s->home) { s->rf[0][0x18] = (s->rf[0][0x18] & ~0xff) | s->home; }
        c2h(s, 0xff, e, 8); return;
    }
    r[2] = c[0]; r[3] = 0; c2h(s, 0xff, r, 8); r[3] = 1; c2h(s, 0xff, r, 8);
    s->looks = 1 << 8 | c[0]; SAY(s, "the firmware looks at channel %d for %d ms, %s", c[0], c[2], (c[3] & 0x7f) == 1 ? "and asks" : "and listens");
    for (int i = c[0] > 14; (c[3] & 0x7f) == 1 && i < s->told_n; i += 2) {
        uint32_t at = (Wd(s, 0x204) & 0xfff) * 128 + s->told[i]; const uint8_t *d = s->pages + at, *f = d + s->c->desc; int len = lduw_le_p(d);
        if (at + 512 > 0x40000 || len < 24 || len > 450 || f[0] != 0x40) { ERR(s, "what it is to send on channel %d is no question (%x: %d bytes, %02x)", c[0], at, len, f[0]); continue; }
        for (int k = 0; k < 2; k++) { if (s->ap[k].chan == c[0]) { sent_mgmt(s, &s->ap[k], f, len); } }
    }
    timer_mod(s->scan, now() + c[2]); s->list_at += c[3] & 0x80 ? 6 + c[5] : 4;
}
static void scan_packet(Rtl *s, const uint8_t *p)
{
    uint32_t w2 = ldl_le_p(p + 8), w3 = ldl_le_p(p + 12), at = ((Wd(s, 0x204) & 0xfff) + (w3 & 0xff)) * 128 + s->c->desc; int n = 0, i;
    if (!(w2 & 1)) { uint8_t e[8] = { 3, 0, 0x10 }; if (s->looks) { s->looks = 0; timer_del(s->scan); c2h(s, 0xff, e, 8); } return; }
    if (s->looks) { ERR(s, "it is to look, and still does"); return; }
    s->list_n = w2 >> 16; s->list_at = 0; s->home = w2 >> 1 & 1 ? w3 >> 8 & 0xff : 0;
    if (s->list_n > sizeof(s->list) || at + s->list_n > 0x40000) { ERR(s, "a list of %d bytes at %x", s->list_n, at); return; }
    memcpy(s->list, s->pages + at, s->list_n);
    for (i = 0; i + 4 <= s->list_n; n++) { i += s->list[i + 3] & 0x80 ? 6 + s->list[i + 5] : 4; }
    if (i != s->list_n || n != (w2 >> 8 & 0xff)) { ERR(s, "a list of %d channels, and it has %d (%d of %d bytes)", w2 >> 8 & 0xff, n, i, s->list_n); return; }
    if (s->told_n != 2 * (ldl_le_p(p + 20) >> 4 & 15)) { ERR(s, "%u frames to ask with, for %u names", s->told_n, ldl_le_p(p + 20) >> 4 & 15); }
    SAY(s, "the firmware is to look at %d channels, and comes from %d", n, s->home);
    s->looks = 1; look(s);
}
static void fail(void *o)
{
    Rtl *s = o;
    if (!s->on || !s->runs) { return; }
    SAY(s, "the firmware fails"); s->dead = true; s->runs = false; s->looks = 0; timer_del(s->scan);
    s->reg[0x84] = 1; raise_irq(s, 0xb4, 1 << 10);
}
static void packet(Rtl *s, const uint8_t *p, int n)
{
    int id = lduw_le_p(p + 2);
    SAY(s, "command packet %02x, %d bytes: %08x %08x %08x", id, lduw_le_p(p + 4), ldl_le_p(p + 8), ldl_le_p(p + 12), ldl_le_p(p + 16));
    if (p[0] != 1 || p[1] != 0xff) { ERR(s, "a command packet that begins with %02x %02x", p[0], p[1]); }
    if (id == 0x0c) {                               /* where a frame is that it may send: for each name one for 2.4 GHz, then one for 5 */
        uint32_t w = ldl_le_p(p + 8);
        SAY(s, "frame %u: %u bytes at %x", w >> 16 & 0xff, w & 0xffff, (w >> 24) * 128);
        if ((w >> 16 & 0xff) == 0) { s->told[s->told_n++ % 32] = (w >> 24) * 128; }
    }
    if (id == 0x19) { scan_packet(s, p); }
    if (id == 0x0e) { s->reg[0x2d9c] = 0xaa; s->rf[0][8] = 0xabcde; }
}
static void cpu_step(void *o)
{
    Rtl *s = o;
    if (!s->on || !(IS_G(s) ? s->reg[0x83] & 1 : s->reg[3] & 4)) { return; }
    s->runs = true; s->reg[s->c->big ? 0x81 : 0x80] |= s->c->big ? 0x80 : 0x40;
    if (s->c->big) { static const uint8_t f[] = { 0x19, 0, 0, 0, 0, 0, 0, 0, 0, 0 }; memcpy(s->reg + 0x1a0, f, sizeof(f)); }
    SAY(s, "the firmware runs");
}
static bool fw_there(Rtl *s)
{
    if (!s->file) { return s->fw_n > 0; }
    return s->fw_n >= s->file_n - 32 && !memcmp(s->ram, s->file + 32, s->file_n - 32);
}
/* the later processor's memory is filled from the memory for frames, piece by piece */
static void ddma(Rtl *s, uint32_t v)
{
    uint32_t from = L(s, 0x1200), to = L(s, 0x1204), n = v & 0x3ffff;
    if (v >> 26 & 1) { S(s, 0x1208, v & ~(1u << 31)); return; }     /* (what has failed is read out) */
    if (from < 0x18780000 || from + n > 0x18780000 + 0x40000) { ERR(s, "a transfer inside the card from %x", from); return; }
    if (!(v >> 24 & 1)) { SAY(s, "firmware: a part for %x", to); }
    if (s->file && (s->fw_at + n > s->file_n || memcmp(s->pages + from - 0x18780000, s->file + s->fw_at, n))) { ERR(s, "the firmware's bytes from %u on are others", s->fw_at); v |= 1u << 27; }
    s->fw_at += n;
    S(s, 0x1208, v & ~(1u << 31));
}

/* ---- the rings to the card ---- */

/* what the driver has to have set up before the first frame */
static void check(Rtl *s)
{
    int first = s->reg[0x424], i = 0, n = 0;
    s->checked = true;
    if ((Wd(s, 0x100) & 0xff) != 0xff) { ERR(s, "it sends, and not all of the card is on (%02x)", Wd(s, 0x100)); }
    if (!s->runs) { ERR(s, "it sends, and no firmware runs"); }
    if (s->c->big) { return; }
    while (s->llt[i] != 0xff && n < 256) { i = s->llt[i]; n++; }
    if (n + 1 != first) { ERR(s, "the list has %d pages, and those for the firmware begin at %d", n + 1, first); }
    n = s->reg[0x200] + s->reg[0x201] + s->reg[0x202] + s->reg[0x214];
    if (n == 0 || n > first) { ERR(s, "%d of %d pages are given to the queues", n, first); }
    SAY(s, "%d pages, %d for the queues, map %04x, rates %08x", first, n, Wd(s, 0x10c), L(s, 0x440));
}
static void sent(Rtl *s, int q, uint8_t *d, uint8_t *f, int n)
{
    uint32_t w0 = ldl_le_p(d); bool heard;
    if ((w0 >> 16 & 0xff) != s->c->desc && q != H2C) { ERR(s, "ring %s: the frame begins at %u", qname[q], w0 >> 16 & 0xff); }
    if ((w0 & 0xffff) != n) { ERR(s, "ring %s: a frame of %u bytes in a buffer of %d", qname[q], w0 & 0xffff, n); }
    if (q == H2C) { packet(s, f, n); return; }
    if (!(w0 >> 26 & 1) != IS_F(s)) { ERR(s, "ring %s: a frame without an end", qname[q]); }
    if (q == BCN) {                                 /* what the firmware keeps, or the firmware itself */
        uint32_t at = s->c->big ? (Wd(s, 0x204) & 0xfff) * 128 : s->reg[0x209] * (s->c->id == 0x8812 ? 512 : s->usb && (s->c->id == 0xb720 || s->c->id == 0x0811) ? 128 : 256);
        if (!(s->reg[0x101] & 1)) { ERR(s, "pages for the firmware, and that way is closed"); }
        if (at + s->c->desc + n > 0x40000) { ERR(s, "pages for the firmware at %x", at); return; }
        memcpy(s->pages + at, d, s->c->desc); memcpy(s->pages + at + s->c->desc, f, n);
        SAY(s, "%d bytes in the pages at %x", n, at);
        if (s->c->big) { s->reg[0x205] |= 0x80; } else { s->reg[0x20a] |= 1; }
        return;
    }
    if (!s->checked) { check(s); }
    heard = to_air(s, d, f, n, q);
    if (ldl_le_p(d + 8) >> 19 & 1) {
        uint8_t r[12] = { 0 }; int sn = lduw_le_p(d + 24) & 0xfff;
        if (s->c->sig == SIG_22C) { r[0] = 0x0f; r[8] = sn & 0xfc; r[9] = heard ? 0 : 0x40; c2h(s, 0xff, r, 12); }
        else { r[6] = sn & 0xfc; r[0] = heard ? 0 : 0x40; c2h(s, 0x03, r, 8); }
    }
}
static void tx_own(Rtl *s, int q)
{
    uint32_t base = L(s, own_q[q].base); bool any = false;
    if (!s->at[q]) { s->at[q] = base; }
    for (int i = 0; i < 600 && base; i++) {
        uint8_t d[64], f[12000]; uint32_t at = s->at[q], w0; int n;
        pci_dma_read(&s->dev, at, d, 64); w0 = ldl_le_p(d);
        if (!(w0 >> 31)) { if (i == 0) { SAY(s, "ring %s is empty", qname[q]); } break; }
        n = lduw_le_p(d + 28);
        if (!(w0 >> 27 & 1)) { ERR(s, "ring %s: a frame without a beginning", qname[q]); }
        if (!ldl_le_p(d + 40) || n > sizeof(f) || n == 0) { ERR(s, "ring %s: %d bytes at %x", qname[q], n, ldl_le_p(d + 40)); n = 0; }
        if (q != BCN && ldl_le_p(d + 48) != at + 64 && ldl_le_p(d + 48) != base) { ERR(s, "ring %s: after %x comes %x", qname[q], at, ldl_le_p(d + 48)); }
        pci_dma_read(&s->dev, ldl_le_p(d + 40), f, n);
        stl_le_p(d, w0 & ~(1u << 31)); pci_dma_write(&s->dev, at, d, 4);
        s->at[q] = ldl_le_p(d + 48); any = true;
        if (n) { sent(s, q, d, f, n); }
        if (q == BCN) { break; }
    }
    if (any && own_q[q].done) { raise_irq(s, 0xb4, 1 << own_q[q].done); }
}
static void tx_bd(Rtl *s, int q)
{
    uint32_t base = L(s, bd_q[q].base), n = q == BCN ? 1 : Wd(s, bd_q[q].num) & 0xfff, idx = bd_q[q].idx; bool any = false;
    while (base && n && (q == BCN || (Wd(s, idx + 2) & 0xfff) != (Wd(s, idx) & 0xfff))) {
        uint8_t b[16], d[64], f[12000]; uint32_t hw = q == BCN ? 0 : Wd(s, idx + 2) & 0xfff; int dn, fn;
        pci_dma_read(&s->dev, base + 16 * hw, b, 16); dn = lduw_le_p(b); fn = lduw_le_p(b + 8);
        if (dn != s->c->desc || !ldl_le_p(b + 4) || !ldl_le_p(b + 12) || fn > sizeof(f)) { ERR(s, "ring %s: %d bytes at %x and %d at %x", qname[q], dn, ldl_le_p(b + 4), fn, ldl_le_p(b + 12)); dn = fn = 0; }
        if ((lduw_le_p(b + 2) & 0x7fff) != DIV_ROUND_UP(dn + fn, 128)) { ERR(s, "ring %s: %d bytes are not %d pages", qname[q], dn + fn, lduw_le_p(b + 2) & 0x7fff); }
        pci_dma_read(&s->dev, ldl_le_p(b + 4), d, dn); pci_dma_read(&s->dev, ldl_le_p(b + 12), f, fn);
        if (dn) { sent(s, q, d, f, fn); }
        any = true;
        if (q == BCN) { break; }
        stw_le_p(s->reg + idx + 2, (hw + 1) % n);
    }
    if (any && q == H2C) { raise_irq(s, 0x10bc, 1 << 16); } else if (any && q != BCN) { raise_irq(s, 0xb4, 1 << bd_q[q].done); }
}
static void work(void *o)
{
    Rtl *s = o; uint32_t k = s->kicks;
    s->kicks = 0;
    if (s->on && !s->hang && !s->dead) {
        for (int q = 0; q < NQ; q++) { if (k >> q & 1) { if (s->c->own) { tx_own(s, q); } else { tx_bd(s, q); } } }
        rx_flush(s);
    }
}
static void kick(Rtl *s, int q)
{
    if (!s->on) { ERR(s, "ring %s, and the card is off", qname[q]); return; }
    if (stopped(s)) { ERR(s, "ring %s, and the rings are stopped (%02x)", qname[q], stopped(s)); return; }
    if ((s->reg[0x100] & 5) != 5) { ERR(s, "ring %s, and sending is off (%02x)", qname[q], s->reg[0x100]); return; }
    s->kicks |= 1 << q; qemu_bh_schedule(s->bh);
}

/* ---- registers ---- */

static void usb_empty(Rtl *s);
static void drop(Rtl *s)
{
    Msg *m;
    usb_empty(s);
    while ((m = g_queue_pop_head(&s->rx))) { g_free(m->b); g_free(m); }
    s->kicks = 0; s->runs = s->checked = false; s->looks = s->told_n = 0; timer_del(s->cpu); timer_del(s->scan); timer_del(s->fail);
    if (!s->dead) { gone(s); }                      /* (nobody has told the network of a failure) */
    s->dead = false;
}
static void power(Rtl *s, bool on)
{
    SAY(s, "%s", on ? "on" : "off");
    drop(s); s->on = on; s->rx_at = 0; memset(s->at, 0, sizeof(s->at));
    /* (the bus part of the newer cards has power all the time, and their driver counts on it) */
    memset(s->reg + 0x100, 0, 0x200); memset(s->reg + (s->c->big ? 0x400 : 0x300), 0, s->c->big ? 0xc00 : 0xd00); memset(s->reg + 0x1100, 0, 0xef00);
    memset(s->cam, 0, sizeof(s->cam)); memset(s->rf, 0, sizeof(s->rf)); memset(s->llt, 0, 256);
    S(s, 0xb0, 0); S(s, 0xb4, 0); S(s, 0xb8, 0); S(s, 0xbc, 0); S(s, 0x80, 0); irq(s);
}
static bool off(Rtl *s, uint32_t a) { return !s->on && a >= 0x100 && !(a >= 0x300 && a < 0x400) && !(a >= 0x1000 && a < 0x1100); }
static uint32_t *radio(Rtl *s, uint32_t a)
{
    if (s->c->sig == SIG_21C) { return a >= 0x2800 && a < 0x3000 ? &s->rf[a >= 0x2c00][(a & 0x3ff) / 4] : NULL; }
    if (s->c->sig == SIG_22C) { return a >= 0x3c00 && a < 0x4000 ? &s->rf[0][(a & 0x3ff) / 4] : a >= 0x4c00 && a < 0x5000 ? &s->rf[1][(a & 0x3ff) / 4] : NULL; }
    return NULL;
}
static uint32_t rd(Rtl *s, uint32_t a)
{
    uint32_t v = L(s, a), *r;
    if (off(s, a)) { return 0xeaeaeaea; }
    if ((r = radio(s, a))) { return *r; }
    switch (a) {
    case 0x04: return IS_G(s) ? v : v | 1 << 17;    /* the power is good */
    case 0x80: if (!s->c->big && (v & 1) && fw_there(s)) { v |= 4; S(s, a, v); } return v;
    case 0xf0: return IS_G(s) ? v : s->c->version;
    case 0x350: return s->hang && (v >> 26 & 1) ? v | 3 << 24 : v;
    case 0x418: return v | 0xffff << 16;            /* no frame waits */
    case 0x204: return s->c->big ? v : (v & 0xffff0000) | Wd(s, 0x200);     /* all pages are free */
    case 0x214: return s->c->big ? v : (v & 0xff00ff) * 0x101;
    case 0x230: case 0x234: case 0x238: case 0x23c: case 0x240: return s->c->big ? (v & 0xffff) * 0x10001 - (s->full ? 0x10000 : 0) : v;
    case 0x560: return qemu_clock_get_us(QEMU_CLOCK_VIRTUAL);
    case 0x564: return qemu_clock_get_us(QEMU_CLOCK_VIRTUAL) >> 32;
    case 0x7c0: case 0x1700: return v | 1 << 29;
    case 0x8000: return s->dead ? 64 : v;           /* (what the firmware leaves behind: its length) */
    }
    if (s->c->sig == SIG_JAGUAR) {
        int p = a >= 0xd40;
        switch (a) {
        case 0xd00: case 0xd40: { uint32_t w = L(s, p ? 0xeb8 : 0xcb8) >> 24; return 1 << 10 | (w == 2 || w == 6 ? 0x200 << 16 : 0); }     /* calibrated: 1, 0 */
        case 0xd04: case 0xd08: case 0xd44: case 0xd48: return s->rf[p][s->reg[0x8b0]] & 0xfffff;
        }
    }
    if (OLD_N(s)) {
        switch (a) {
        case 0xe98: case 0xea8: case 0xeb8: case 0xec8: return s->c->sig == SIG_F ? 0x1ff : v;     /* (that shot is over) */
        case 0x8a0: case 0x8b8: return s->rf[0][L(s, 0x824) >> 23 & 0xff] & 0xfffff;
        case 0x8a4: case 0x8bc: return s->rf[1][L(s, 0x82c) >> 23 & 0xff] & 0xfffff;
        case 0xe94: case 0xea4: case 0xeb4: case 0xec4: return 0x100 << 16;
        case 0xeac: return 1 << 26;
        }
    }
    if (s->c->sig == SIG_22C) {
        int p = a >= 0x4500 ? 0x4100 : 0x1800;
        switch (a) {
        case 0x2808: case 0x2834: case 0x4508: case 0x4534: return 0x7fff80;
        case 0x2824: case 0x4524: return (L(s, p + 0xbc) >> 28 | (L(s, p + 0xc0) & 15) << 4) << 19;
        case 0x2850: case 0x4550: return (L(s, p + 0xd8) >> 28 | (L(s, p + 0xdc) & 15) << 4) << 19;
        case 0x1bfc: return 1u << 31;
        case 0x2dbc: v = L(s, s->side + 0x68); return (v & 0x3ff) << 12 | (v >> 10 & 0x3ff);     /* (a radio without an offset of its own shows what is added to it) */
        }
    }
    return v;
}
static uint64_t rtl_read(void *o, hwaddr at, unsigned size)
{
    Rtl *s = o; uint32_t v = rd(s, at & ~3) >> (at & 3) * 8;
    if ((at & 3) + size > 4) { ERR(s, "%u bytes are read at %x", size, (int)at); }
    return size == 4 ? v : v & ((1u << size * 8) - 1);
}
static void rf_write(Rtl *s, int p, int a, uint32_t v)
{
    if (a == 0x18) {
        if (p == 0 && (v & 0xff) != (s->rf[0][a] & 0xff)) { SAY(s, "channel %u", v & 0xff); }
        v &= ~(1 << 15);                            /* (that calibration is done at once) */
    }
    if (a == 0x42) { v = (v & ~0xfc7e) | 0x1a << 10 | 0x1a << 1; }
    s->rf[p][a] = v & 0xfffff;
}
#define FW_AT(s) (IS_F(s) ? 0x4000 : 0x1000)
static void rtl_write(void *o, hwaddr at, uint64_t val, unsigned size)
{
    Rtl *s = o; uint32_t a = at & ~3, sh = (at & 3) * 8, m = (size == 4 ? ~0u : (1u << size * 8) - 1) << sh, old = L(s, a), v = (old & ~m) | ((uint32_t)val << sh & m), w = v & m, *r;
    if ((at & 3) + size > 4) { ERR(s, "%u bytes are written at %x", size, (int)at); }
    if (s->log > 1) { fprintf(stderr, "rtl: %.2f ms: %x = %x (%u)\n", qemu_clock_get_us(QEMU_CLOCK_VIRTUAL) / 1e3, (int)at, (uint32_t)val, size); }
    if (off(s, a)) { return; }
    if ((r = radio(s, a))) { rf_write(s, (r - s->rf[0]) / 256, (r - s->rf[0]) % 256, (*r & ~m) | w); return; }
    if (!s->c->big && (s->reg[0x80] & 1) && a >= FW_AT(s) && a < FW_AT(s) + 0x1000) {
        uint32_t p = (s->reg[0x82] & 7) * 4096 + a - FW_AT(s);
        stl_le_p(s->ram + p, v); s->fw_n = MAX(s->fw_n, p + 4); s->reg[0x80] |= 0x80; return;
    }
    /* (the radio's own wires and the antenna's: Linux's drivers write them early) */
    if (a >= 0x800 && a < 0x1000 && (IS_G(s) ? (L(s, 4) & 0x07030000) != 0x07030000 : (s->reg[2] & 3) != 3) && a != 0xc00 && a != 0xe00 && a != 0x974) { ERR(s, "register %x of the radio is written while that part is off", a); }
    switch (a) {
    case 0x00:
        if ((v & ~old) >> 26 & 1) {
            bool ok = s->c->big ? (Wd(s, 0x80) & 0x4078) == 0x4078 : (s->reg[0x80] & 2) && fw_there(s);
            if (ok && s->c->big && s->file && s->fw_at != s->file_n) { ERR(s, "%u bytes of the firmware are there, of %u", s->fw_at, (int)s->file_n); }
            if (ok) { timer_mod(s->cpu, now() + 3); }
        } else if ((old & ~v) >> 26 & 1) { s->runs = false; timer_del(s->cpu); }
        if (((old & ~v) >> 24 & 1) && s->hang) { SAY(s, "the bus part is reset: it hangs no more"); s->hang = 0; }
        break;
    case 0x04:
        if (IS_G(s)) { break; }
        if (w >> 9 & 1) { if (s->on) { power(s, false); } v &= ~(1 << 9); }
        if (w >> 8 & 1) { power(s, true); v &= ~(1 << 8); }
        break;
    case 0x30:
        if (m == ~0u && !(v >> 31)) { v = (v & ~0xff) | s->efuse[(v >> 8) & 0x3ff] | 1u << 31; } break;
    case 0x80:
        if ((v & 5) == 5 && !(old & 4) && !s->c->big) { s->fw_n = 0; memset(s->ram, 0, 0x8000); v &= ~4; }
        if (s->c->big && (v & 1) && !(old & 1)) { s->fw_at = 64; }
        break;
    case 0xb4: case 0xbc: case 0x10b4: case 0x10bc: S(s, a, old & ~w); irq(s); return;
    case 0xb0: case 0xb8: case 0x10b0: case 0x10b8: S(s, a, v); irq(s); return;
    case 0x1cc: v = old & ~w; break;
    case 0x1d0: case 0x1d4: case 0x1d8: case 0x1dc: {
        uint8_t c[8]; stl_le_p(c, v); memcpy(c + 4, s->reg + a + 0x20, 4);
        if (m != ~0u) { break; }
        if (!s->runs) { ERR(s, "command %02x, and no firmware runs", c[0]); } else { command(s, c); }
        break;
    }
    case 0x1e0: if (v >> 30 == 1) { s->llt[v >> 8 & 0xff] = v; v &= ~(3u << 30); } break;
    case 0x204: if (s->c->big && (w >> 15 & 1)) { v &= ~(1 << 15); } break;
    case 0x208:
        if (s->c->big) { v &= ~1; } else { v = (v & ~(1 << 16)) | (old & ~w & (1 << 16)); } break;
    case 0x224: if (w >> 16 & 1) { int n = s->reg[0x424]; for (int i = 0; i < 256; i++) { s->llt[i] = i + 1; } if (n) { s->llt[n - 1] = 0xff; } v &= ~(1 << 16); } break;
    case 0x244: if (s->c->big) { S(s, 0x10d0, v); S(s, 0x10d4, v); } break;
    case 0x300:
        if (s->c->own) {
            if (m & 0xff) { S(s, a, v & ~0xff); for (int q = 0; q < H2C; q++) { if (w >> own_q[q].kick & 1) { kick(s, q); } } v &= ~0xff; }
            if (((old >> 8) & 0xff) && !((v >> 8) & 0xff)) { qemu_bh_schedule(s->bh); }
        } else if (w >> 20 & 1) { s->tag = 0; v &= ~(1 << 20); }
        break;
    case 0x380: if (!s->c->own && (w >> 28 & 1)) { S(s, a, v & ~(1 << 28)); kick(s, BCN); return; } break;
    case 0x39c: if (!s->c->own) { static const uint16_t i[] = { 0x3a0, 0x3a4, 0x3a8, 0x3ac, 0x3b0, 0x3b4, 0x3b8 }; for (int k = 0; k < 7; k++) { S(s, i[k], 0); } } break;
    case 0x3d8: if (m >> 8 & 0xff) { v = (v & ~(0xff << 16)) | (~old & (1 << 23)); } break;
    case 0x3f0: v &= ~(3 << 16); break;
    case 0x3f8: v &= ~(1 << 5); break;
    case 0x670:
        if (w >> 31) {
            if (w >> 30 & 1) { memset(s->cam, 0, sizeof(s->cam)); }
            if (w >> 16 & 1) { s->cam[w & 0xff] = L(s, 0x674); if (!(w & 7)) { SAY(s, "key %u: %04x", (w & 0xff) / 8, L(s, 0x674) & 0xffff); } }
            v &= ~(1u << 31);
        }
        break;
    case 0x1208: S(s, a, v); if (w >> 31) { ddma(s, v & ~(w >> 25 & 1 ? 1u << 27 : 0)); return; } if (w >> 25 & 1) { v &= ~(5u << 25); } break;
    case 0x1330: if (w >> 16 & 1) { S(s, 0x132c, 0); } v &= ~0x10100; break;
    case 0x1b00: s->reg[0x2d9c] = 0x55; break;
    case 0x1868: case 0x4168: s->side = a - 0x68; break;
    }
    S(s, a, v);
    if (s->c->own) {
        for (int q = 0; q < H2C; q++) { if (a == own_q[q].base) { s->at[q] = v; } }
        if (a == 0x340) { s->rx_at = 0; }
        if (a == 0x284) { qemu_bh_schedule(s->bh); }
    } else {
        for (int q = 0; q < NQ; q++) { if (bd_q[q].idx && a == bd_q[q].idx && (m & 0xffff)) { stw_le_p(s->reg + a + 2, old >> 16); kick(s, q); } }
        if (a == 0x3b4) { stw_le_p(s->reg + a + 2, old >> 16); qemu_bh_schedule(s->bh); }
    }
    /* (the radio is reached the same way on every bus) */
    if (OLD_N(s) && (a == 0x840 || a == 0x844)) { rf_write(s, a == 0x844, v >> 20 & 0xff, v); }
    if ((s->c->sig == SIG_JAGUAR || s->c->sig == SIG_21C) && (a == 0xc90 || a == 0xe90)) { rf_write(s, a == 0xe90, v >> 20 & 0xff, v); }
    if (s->c->sig == SIG_22C && (a == 0x1808 || a == 0x4108)) { rf_write(s, a == 0x4108, v >> 20 & 0xff, v); }
}
static const MemoryRegionOps rtl_ops = { .read = rtl_read, .write = rtl_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 1, .max_access_size = 4, .unaligned = true }, .impl = { .min_access_size = 1, .max_access_size = 4, .unaligned = true } };

/* The efuse: blocks of eight bytes, each with a head that says which of its words are there. */
static void burn(Rtl *s)
{
    uint8_t map[1024]; int n = 0;
    memset(map, 0xff, sizeof(map)); memset(s->efuse, 0xff, sizeof(s->efuse));
    map[0] = IS_G(s) ? 0x95 : 0x29; map[1] = 0x81;
    memset(map + 0x10, 0x2a, 0xa8);                 /* how strongly it sends */
    for (int p = 0; p < 4; p++) { map[0x10 + 42 * p + 11] = 0x02; }
    map[0xb8] = 0x7f; map[0xb9] = 0x20; map[0xba] = 0x1a; map[0xbb] = 0; map[0xbc] = map[0xbd] = map[0xbe] = map[0xbf] = map[0xc0] = 0;
    map[0xc1] = s->c->id == 0xb723 || s->c->id == 0xc821 ? 0x20 : 0; map[0xc2] = 0; map[0xc3] = 1; map[0xc4] = 1; map[0xc5] = 0; map[0xc6] = map[0xc7] = 0; map[0xc8] = 0; map[0xc9] = 0; map[0xca] = 0;
    if (IS_G(s)) { memset(map + 0x20, 0x2a, 11); map[0x2b] = 2; map[0xc8] = 0x7f; map[0xc9] = 0x20; map[0xca] = 0x1a; map[0x131] = 0; map[0x13b] = 0xff; }
    if (s->c->id == 0xc822 || s->c->id == 0xc82c) { map[0xd0] = map[0xd1] = 0x1a; }
    memcpy(map + s->c->mac, s->conf.macaddr.a, 6); stw_le_p(map + s->c->mac + 6, 0x10ec); stw_le_p(map + s->c->mac + 8, s->c->id);
    for (int b = 0; b < 128; b++) {
        int off = 0;
        for (int w = 0; w < 4; w++) { if (map[8 * b + 2 * w] == 0xff && map[8 * b + 2 * w + 1] == 0xff) { off |= 1 << w; } }
        if (off == 15) { continue; }
        if (b < 16) { s->efuse[n++] = b << 4 | off; } else { s->efuse[n++] = (b & 7) << 5 | 15; s->efuse[n++] = (b >> 3) << 4 | off; }
        for (int w = 0; w < 4; w++) { if (!(off >> w & 1)) { s->efuse[n++] = map[8 * b + 2 * w]; s->efuse[n++] = map[8 * b + 2 * w + 1]; } }
    }
    SAY(s, "%d bytes in the efuse", n);
}
/* What both kinds have. */
static bool common(Rtl *s, DeviceState *dev, Error **errp)
{
    if (s->fw && !g_file_get_contents(s->fw, (char **)&s->file, &s->file_n, NULL)) { error_setg(errp, "testrtl: no file %s", s->fw); return false; }
    if (s->file_n > 0x40000 || (s->file && s->file_n < 64)) { error_setg(errp, "testrtl: %s is no firmware", s->fw); return false; }
    s->reg = g_malloc0(0x10000); s->ram = g_malloc0(0x40000); s->pages = g_malloc0(0x40000);
    s->bh = qemu_bh_new(work, s);
    s->blip = timer_new_ms(QEMU_CLOCK_VIRTUAL, touch, s);
    s->cpu = timer_new_ms(QEMU_CLOCK_VIRTUAL, cpu_step, s); s->eapol = timer_new_ms(QEMU_CLOCK_VIRTUAL, eapol_step, s);
    s->fail = timer_new_ms(QEMU_CLOCK_VIRTUAL, fail, s); s->scan = timer_new_ms(QEMU_CLOCK_VIRTUAL, look, s);
    s->beacon = timer_new_ms(QEMU_CLOCK_VIRTUAL, beacon_step, s); timer_mod(s->beacon, now() + 100);
    g_queue_init(&s->rx);
    if (!s->ssid) { s->ssid = g_strdup("FreeTNU-RTL"); }
    if (!s->pass) { s->pass = g_strdup("freetnu-wifi"); }
    s->ap[0] = s->c->two ? (Ap){ .chan = 6, .freq = 2437, .wpa = true, .bssid = { 2, 0x10, 0xec, 0, 0, 0x36 } } : (Ap){ .chan = 36, .freq = 5180, .wpa = true, .bssid = { 2, 0x10, 0xec, 0, 0, 0x36 } };
    s->ap[1] = s->c->two ? (Ap){ .chan = 11, .freq = 2462, .bssid = { 2, 0x10, 0xec, 0, 0, 0x06 } } : (Ap){ .chan = 6, .freq = 2437, .bssid = { 2, 0x10, 0xec, 0, 0, 0x06 } };
    s->ap_on = &s->ap[0];
    snprintf(s->ap[0].ssid, 33, "%s", s->ssid); snprintf(s->ap[1].ssid, 33, "%.27s-Open", s->ssid);
    pbkdf2(s->pass, s->ap[0].ssid, s->pmk);
    memcpy(s->gtk, "the group's key!", 16);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    burn(s);
    s->nic = qemu_new_nic(&rtl_net, &s->conf, object_get_typename(OBJECT(dev)), dev->id, &dev->mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
    return true;
}
static void rtl_realize(PCIDevice *dev, Error **errp)
{
    Rtl *s = TESTRTL(dev);
    for (int i = 0; i < ARRAY_SIZE(chips); i++) { if (!s->chip || !strcmp(s->chip, chips[i].name)) { s->c = &chips[i]; break; } }
    if (!s->c) { error_setg(errp, "testrtl: no chip %s", s->chip); return; }
    pci_config_set_device_id(dev->config, s->c->id); pci_set_word(dev->config + PCI_SUBSYSTEM_ID, s->c->id);
    if (!common(s, DEVICE(dev), errp)) { return; }
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init(&s->io, OBJECT(s), "testrtl-io", 256);
    memory_region_init_io(&s->bar, OBJECT(s), &rtl_ops, s, "testrtl", s->c->bar);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_SPACE_IO, &s->io);
    pci_register_bar(dev, 2, PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar);
    if (!s->intx && msi_init(dev, 0x50, 1, true, false, errp)) { return; }
    pcie_endpoint_cap_init(dev, 0x70);
    if (s->intx > 1) { timer_mod(s->blip, now() + 200); }
}
#define PROPS(T, m) \
    DEFINE_NIC_PROPERTIES(T, m conf), \
    DEFINE_PROP_STRING("chip", T, m chip), DEFINE_PROP_STRING("fw", T, m fw), \
    DEFINE_PROP_STRING("ssid", T, m ssid), DEFINE_PROP_STRING("pass", T, m pass), \
    DEFINE_PROP_UINT32("wide", T, m wide, 0), DEFINE_PROP_UINT32("msi", T, m msi, 1), DEFINE_PROP_UINT32("lose", T, m lose, 0), \
    DEFINE_PROP_UINT32("intx", T, m intx, 0), DEFINE_PROP_UINT32("hang", T, m hang, 0), DEFINE_PROP_UINT32("crash", T, m crash, 0), DEFINE_PROP_UINT32("full", T, m full, 0), DEFINE_PROP_UINT32("log", T, m log, 0),

static const Property rtl_props[] = { PROPS(Rtl, ) };
static void rtl_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = rtl_realize; k->vendor_id = 0x10ec; k->device_id = 0x8812; k->revision = 0;
    k->subsystem_vendor_id = 0x10ec; k->subsystem_id = 0x8812; k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_props(DEVICE_CLASS(c), rtl_props);
}
/* ---- on USB ---- */

#define TYPE_USBRTL "usb-testrtl"
typedef struct { USBDevice dev; Rtl r; uint8_t out[4][32768]; int n[4], sent_n; USBEndpoint *in; uint8_t gift[32768]; int gift_n, gift_at; QEMUTimer *again; } Stick;
DECLARE_INSTANCE_CHECKER(Stick, USBRTL, TYPE_USBRTL)

#define EP(a) { .bEndpointAddress = (a), .bmAttributes = 2, .wMaxPacketSize = 512 }
static const USBDescIface iface = { .bInterfaceNumber = 0, .bNumEndpoints = 4, .bInterfaceClass = 0xff, .bInterfaceSubClass = 0xff, .bInterfaceProtocol = 0xff,
    .eps = (USBDescEndpoint[]) { EP(USB_DIR_IN | 4), EP(5), EP(6), EP(8) } };
static const USBDescStrings strings = { [1] = "Realtek", [2] = "802.11 WLAN Adapter", [3] = "00e04c000001" };
static const USBDescDevice device = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0x80, .bMaxPower = 250, .nif = 1, .ifs = &iface } } };
static USBDesc descs[ARRAY_SIZE(sticks)];

static void usb_wake(Rtl *s) { Stick *u = s->usb; if (!g_queue_is_empty(&s->rx) && rx_on(s)) { usb_wakeup(u->in, 0); } }
static void usb_empty(Rtl *s) { Stick *u = s->usb; if (u) { u->gift_n = u->gift_at = 0; memset(u->n, 0, sizeof(u->n)); } }

/* The 8188gu has its first registers at 0x8000, and some of them somewhere else; and a window. */
static uint32_t *g_side(Rtl *s, uint32_t a)
{
    a &= ~3;
    return a >= 0x8080 && a < 0x8100 && a != 0x8090 && a != 0x80f0 ? &s->side_reg[(a & 0xff) / 4] : NULL;
}
static void g_window(Rtl *s, uint32_t v)
{
    uint32_t at = s->side_reg[0xf8 / 4], *data = &s->side_reg[0x9c / 4];
    switch (v) {
    case 0x83000000: *data = at == 0x400001f0 ? 0x00000001 : 0; break;      /* made by SMIC, the second cut */
    case 0x84000000: SAY(s, "behind the window: %x = %x", at, *data); break;
    case 0x85000000: *data = at < 512 ? s->efuse[at] : 0xff; if (at == 0xf8) { *data = 0xff; } break;
    default: ERR(s, "the window is told %x", v);
    }
}
static uint32_t stick_read(Rtl *s, uint32_t a, int n)
{
    uint32_t *side;
    if (!IS_G(s)) { return rtl_read(s, a, n); }
    if (a < 0x100) { ERR(s, "register %x is somewhere else here", a); return 0; }
    if (a < 0x8000 || a >= 0x8100) { return rtl_read(s, a, n); }
    if ((side = g_side(s, a))) { return *side >> (a & 3) * 8; }
    a &= 0xff;
    return a < 0x80 || a >= 0xf0 ? rtl_read(s, a, n) : rtl_read(s, a - 0x10, n);
}
static void leave(Rtl *s);
static void stick_write(Rtl *s, uint32_t a, uint32_t v, int n)
{
    uint32_t *side;
    if (s->c->sig == SIG_JAGUAR && a == 5 && v == 0x80) { leave(s); return; }
    if (s->c->big && a == 4 && (v & 0x200) && (L(s, 0xc4) >> 18 & 3) == 2) { rtl_write(s, a, v, n); leave(s); return; }
    if (!IS_G(s)) { rtl_write(s, a, v, n); return; }
    if (a < 0x100) { ERR(s, "register %x is somewhere else here", a); return; }
    if (a < 0x8000 || a >= 0x8100) { rtl_write(s, a, v, n); return; }
    if ((side = g_side(s, a))) { *side = v; return; }
    a &= 0xff;
    if (a == 0x6c) { g_window(s, v); return; }
    if (a == 0x20) {
        if (v & 1) { power(s, true); }
        if (v & 2) { power(s, false); }
        s->reg[0x20] = v & ~3; return;
    }
    if (a >= 0x90 && a < 0x94) {
        bool was = s->reg[0x83] & 1;
        rtl_write(s, a - 0x10, v, n);
        if (!was && (s->reg[0x83] & 1)) { if ((s->reg[0x80] & 2) && fw_there(s)) { timer_mod(s->cpu, now() + 3); } }
        else if (was && !(s->reg[0x83] & 1)) { s->runs = false; timer_del(s->cpu); }
        return;
    }
    rtl_write(s, a, v, n);
}
/*
 * Told to try USB 3, it leaves the bus and comes back. This port has only USB 2, so it comes back as it was, and what
 * the driver has written says that it has been tried.
 */
static void leave(Rtl *s) { Stick *u = s->usb; SAY(s, "leaves the bus, to try USB 3"); s->opt = L(s, 0x74); s->pad = L(s, 0xc4); timer_mod(u->again, now() + 5); }
static void again(void *o)
{
    Stick *u = o; Rtl *s = &u->r;
    if (u->dev.attached) { usb_device_detach(&u->dev); power(s, false); memset(s->reg, 0, 0x100); S(s, 0x74, s->opt); S(s, 0xc4, s->pad); timer_mod(u->again, now() + 300); return; }
    SAY(s, "is back"); usb_device_attach(&u->dev, &error_abort);
}
static void stick_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *b)
{
    Stick *u = USBRTL(dev); Rtl *s = &u->r;
    if (usb_desc_handle_control(dev, p, request, value, index, length, b) >= 0) { return; }
    if ((request >> 8 & 0x7f) != 0x40 || (request & 0xff) != 5 || length < 1) { ERR(s, "is told %04x", request); p->status = USB_RET_STALL; return; }
    if (request >> 8 & 0x80) {
        if (length > 4) { ERR(s, "%d bytes are read at %x", length, value); p->status = USB_RET_STALL; return; }
        uint32_t v = stick_read(s, value, length); for (int i = 0; i < length; i++) { b[i] = v >> 8 * i; }
        p->actual_length = length; return;
    }
    if (!s->c->big && s->on && (s->reg[0x80] & 1) && value >= FW_AT(s) && value < FW_AT(s) + 0x1000) {     /* a piece of the firmware */
        uint32_t at = (s->reg[0x82] & 7) * 4096 + value - FW_AT(s);
        if (IS_G(s) && length > 4) { ERR(s, "%d bytes of the firmware at once", length); }
        memcpy(s->ram + at, b, length); s->fw_n = MAX(s->fw_n, at + length); s->reg[0x80] |= 0x80; return;
    }
    if (length > 4) { ERR(s, "%d bytes are written at %x", length, value); p->status = USB_RET_STALL; return; }
    { uint32_t v = 0; for (int i = 0; i < length; i++) { v |= (uint32_t)b[i] << 8 * i; } stick_write(s, value, v, length); }
}
/* Which pipe a queue has: 0 high, 1 normal, 2 low. */
static int pipe_of(Rtl *s, int q)
{
    static const uint8_t two[] = { [VO] = 4, [VI] = 6, [BE] = 8, [BK] = 10, [MG] = 12, [HI] = 14 }, three[] = { [VO] = 4, [VI] = 7, [BE] = 10, [BK] = 13, [MG] = 16, [HI] = 19 };
    int k = q == BCN || q == H2C ? HI : q, v = IS_F(s) ? L(s, 0x10c) >> three[k] & 7 : Wd(s, 0x10c) >> two[k] & 3;
    return q == BCN || q == H2C ? 0 : 3 - v;
}
static void stick_out(Stick *u, int e)
{
    Rtl *s = &u->r; uint8_t *b = u->out[e]; int n = u->n[e], at = 0, k = 0, many;
    static const uint8_t tid_q[8] = { BE, BK, BK, BE, VI, VI, VO, VO };
    u->n[e] = 0;
    if (!s->on || s->dead) { return; }
    if (n < s->c->desc) { ERR(s, "pipe %d: %d bytes", e, n); return; }
    many = b[31] ? b[31] : 1;
    while (k < many) {
        uint8_t *d = b + at; int len, off, qsel, q, words; uint16_t sum = 0;
        if (at + s->c->desc > n) { ERR(s, "pipe %d: %d frames in one, and the %d. is not there", e, many, k + 1); return; }
        len = lduw_le_p(d); off = d[2]; qsel = d[5] & 0x1f;
        words = s->c->id == 0xc82c ? s->c->desc >> 1 : 16;
        for (int i = 0; i < words; i++) { sum ^= lduw_le_p(d + 2 * i); }
        if (sum != (s->c->sig == SIG_F ? 0xffff : 0)) { ERR(s, "pipe %d: the sum over the description is %04x", e, sum); }
        q = qsel < 8 ? tid_q[qsel] : qsel == 0x10 ? BCN : qsel == 0x11 ? HI : qsel == 0x12 ? MG : qsel == 0x13 ? H2C : -1;
        if (q < 0) { ERR(s, "pipe %d: a frame for the queue %02x", e, qsel); return; }
        if (q != H2C && off != s->c->desc) { ERR(s, "pipe %d: the frame begins at %d", e, off); }
        if (at + s->c->desc + len > n) { ERR(s, "pipe %d: %d bytes at %d, of %d", e, len, at, n); return; }
        if (pipe_of(s, q) != e && !(s->c->big && !s->runs)) { ERR(s, "a frame for %s in the pipe %d, and that one has %d", qname[q], e, pipe_of(s, q)); }
        sent(s, q, d, d + s->c->desc, len);
        at += ROUND_UP(s->c->desc + len, 8); k++;
    }
    if (at < ROUND_UP(n, 8)) { ERR(s, "pipe %d: %d bytes too many", e, n - at); }
}
static void stick_data(USBDevice *dev, USBPacket *p)
{
    Stick *u = USBRTL(dev); Rtl *s = &u->r;
    if (p->pid == USB_TOKEN_OUT) {
        int k = p->ep->nr == 5 ? 0 : p->ep->nr == 6 ? 1 : 2, n = p->iov.size;
        if (u->n[k] + n > sizeof(u->out[k])) { ERR(s, "pipe %d: too much", k); u->n[k] = 0; p->status = USB_RET_STALL; return; }
        usb_packet_copy(p, u->out[k] + u->n[k], n); u->n[k] += n;
        if (n % 512 || n == 0) { stick_out(u, k); }
        return;
    }
    if (!u->gift_n) {
        /* as many as may go in one, each at a multiple of eight */
        int most = Wd(s, 0x10c) >> 2 & 1 ? 8 : 1;
        for (int k = 0; k < most && !g_queue_is_empty(&s->rx) && rx_on(s); k++) {
            Msg *m = g_queue_peek_head(&s->rx); int at = ROUND_UP(u->gift_n, 8);
            if (k && at + m->n > 15000) { break; }
            memset(u->gift + u->gift_n, 0, at - u->gift_n); memcpy(u->gift + at, m->b, m->n); u->gift_n = at + m->n;
            g_queue_pop_head(&s->rx); g_free(m->b); g_free(m); s->rxn++;
        }
        if (!u->gift_n) { p->status = USB_RET_NAK; return; }
    }
    {
        int l = MIN(u->gift_n - u->gift_at, p->iov.size); usb_packet_copy(p, u->gift + u->gift_at, l); u->gift_at += l;
        if (u->gift_at == u->gift_n && (l < p->iov.size || l % 512)) { u->gift_at = u->gift_n = 0; }
    }
}
static void stick_reset(USBDevice *dev) { usb_empty(&USBRTL(dev)->r); }
static void stick_realize(USBDevice *dev, Error **errp)
{
    Stick *u = USBRTL(dev); Rtl *s = &u->r; int i;
    for (i = 0; i < ARRAY_SIZE(sticks); i++) { if (!s->chip || !strcmp(s->chip, sticks[i].name)) { s->c = &sticks[i]; break; } }
    if (!s->c) { error_setg(errp, "usb-testrtl: no chip %s", s->chip); return; }
    if (!common(s, DEVICE(dev), errp)) { return; }
    s->usb = u;
    if (s->c->id == 0xc82c) { S(s, 0xc4, 1 << 20); }        /* it can do USB 3 */
    descs[i] = (USBDesc){ .id = { .idVendor = 0x0bda, .idProduct = s->c->id, .bcdDevice = 0x200, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &device, .high = &device, .str = strings };
    dev->usb_desc = &descs[i];
    usb_desc_create_serial(dev); usb_desc_init(dev);
    u->in = usb_ep_get(dev, USB_TOKEN_IN, 4); u->again = timer_new_ms(QEMU_CLOCK_VIRTUAL, again, u);
}
static const Property stick_props[] = { PROPS(Stick, r.) };
static void stick_class(ObjectClass *c, const void *d)
{
    USBDeviceClass *k = USB_DEVICE_CLASS(c); DeviceClass *dc = DEVICE_CLASS(c);
    k->realize = stick_realize; k->product_desc = "Realtek 802.11 WLAN Adapter"; k->handle_control = stick_control; k->handle_data = stick_data;
    k->handle_reset = stick_reset; k->handle_attach = usb_desc_attach;
    device_class_set_props(dc, stick_props); set_bit(DEVICE_CATEGORY_NETWORK, dc->categories);
}
static const TypeInfo stick_info = { .name = TYPE_USBRTL, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(Stick), .class_init = stick_class };
static const TypeInfo rtl_info = { .name = TYPE_TESTRTL, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Rtl), .class_init = rtl_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void rtl_register(void) { type_register_static(&rtl_info); type_register_static(&stick_info); }
type_init(rtl_register)
