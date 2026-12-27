/* testbrcm: Broadcom's BCM4313 (14e4:4727) and BCM43224 (14e4:4353) as far as the driver brcmsmac sees them, with two
 * access points behind them.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No microcode runs here: this answers as it
 * would. There are the windows on the backplane, the list of its cores, ChipCommon with the SPROM (or the fuses), the
 * PCIe core's transceiver, and the radio core: reset, microcode, shared memory, rings, transmit status, the PHY and
 * the radio as registers and tables that hold what is written, with those bits that a calibration waits for.
 *   netdev=      where both access points lead (-netdev user,id=n -device testbrcm,netdev=n)
 *   chip=        4313 (one antenna, 2.4 GHz, LCN-PHY) or 43224 (both bands, N-PHY)
 *   ssid= pass=  a network with WPA2 ("FreeTNU-BCM", "freetnu-wifi") on channel 11, or 36 with chip=43224; the open one
 *                is on channel 6: SSID-Open
 *   otp=1        the board's data are in the chip's fuses, there is no SPROM
 *   align=1      the rings must lie on 4 or 8 KB
 *   irq=0        no interrupt ever arrives
 *   loss=N       every Nth frame in an aggregate is not heard (one that goes alone the microcode repeats by itself)
 *   air=N        the air carries N Mbit/s (0: a frame takes no time): only then do frames gather into aggregates
 *   runts=1      with every beacon comes what is no frame: 0 to 40 bytes of anything
 *   gone=N       N ms after the first association the card is gone: all that is read is ones
 *   log=1        what the driver does, on stderr; what it does wrong is always told, as "brcm: ERROR"
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/main-loop.h"
#include "qemu/bswap.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/pcie.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "crypto/hash.h"
#include "crypto/hmac.h"
#include "crypto/cipher.h"
#include "crypto/random.h"
#include "qom/object.h"
#include <zlib.h>

#define TYPE_TESTBRCM "testbrcm"
OBJECT_DECLARE_SIMPLE_TYPE(Brcm, TESTBRCM)

#define BUS 0x18000000u
#define WRAP 0x18100000u
#define EROM 0x1810f000u
enum { CC, D11, PCIE, CORES };
#define SROM 220
/* the radio's core */
enum { MACCONTROL = 0x120, MACCOMMAND = 0x124, MACINTSTATUS = 0x128, MACINTMASK = 0x12c, TPLPTR = 0x130, TPLDATA = 0x134, OBJADDR = 0x160, OBJDATA = 0x164,
       TXS = 0x170, TXS2 = 0x174, TSF = 0x180, TSFH = 0x184, CLK = 0x1e0, FIFO = 0x200, RADIOADDR = 0x3d8, RADIODATA = 0x3da, PHYVERSION = 0x3e0,
       PHY4ADDR = 0x3f6, PHY4HI = 0x3f8, PHY4LO = 0x3fa, PHYADDR = 0x3fc, PHYDATA = 0x3fe, RCMCTL = 0x420, RCMDATA = 0x422, SMPLSTOP = 0x554, SMPLCUR = 0x556 };
#define PSM_RUN 2u
#define PSM_JMP_0 4u
#define EN_MAC 1u
#define GMODE 0x80000000u
#define BCN_PROMISC (1u << 20)
#define PROMISC (1u << 24)
#define MI_SUSPENDED 1u
#define MI_TBTT 4u
#define MI_DMA (1u << 15)
#define MI_NOISE (1u << 18)
#define MI_TXS (1u << 29)

typedef struct { int chan; bool wpa; uint8_t bssid[6]; char ssid[33]; } Ap;
typedef struct { int chan, n; bool data; int64_t at; uint8_t *b; } Msg;
typedef struct { uint32_t ctl, ptr, lo, hi, cur; } Ring;    /* cur: which descriptor */

struct Brcm {
    PCIDevice dev;
    MemoryRegion bar, bar2;
    NICState *nic;
    NICConf conf;
    char *ssid, *pass;
    uint32_t chip, otp, align, irq, loss, air, runts, gone, log, top, runt, agreed, ssn[16];
    /* the backplane */
    uint32_t erom[64], cc[0x400], pcie[0x400], ioctl[CORES], reset[CORES];
    uint32_t pmu[3][16], ind[0x400];
    uint16_t srom[256], mdio[0x40][0x20], mdio_block;
    /* the radio's core */
    uint8_t d11[0x1000];
    uint32_t ctl, ints, mask, rxints, rxmask, objaddr, tplptr;
    uint8_t *shm, *scr, *ihr, *tpl, *ucode;
    uint32_t ucode_n;
    bool runs;
    int64_t tsf_base, psm_at, air_until, gone_at;
    uint16_t phy[0x2000], radio[0x10000], rcm[0x20], rcm_at, tblhi;
    uint32_t *tbl;
    Ring tx[6], rx;
    GQueue agg[6], out;
    uint32_t txs[256][2], txs_r, txs_w;
    QEMUBH *bh;
    QEMUTimer *beacons, *psm, *noise, *eapol, *sent_by, *here_by;
    /* the network */
    Ap ap[2], *on;
    int step;
    bool authed, assoc, keyed, wmm, dozes, ba, ba_asked;
    uint8_t pmk[32], ptk[48], gtk[16], anonce[32];
    uint64_t replay, pn, got_pn;
    uint16_t seq, qseq;
    unsigned errors, phys, sent, lost, aggs, in_aggs, resent;
};

#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "brcm: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "brcm: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)

static uint16_t shm(Brcm *s, int at) { return lduw_le_p(s->shm + at); }
static bool gone(Brcm *s) { return s->gone_at && qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) >= s->gone_at; }
static bool mac_on(Brcm *s) { return !gone(s) && s->runs && (s->ctl & EN_MAC); }
static bool lcn(Brcm *s) { return s->chip == 0x4313; }

/* ---- interrupts ---- */

static void irq(Brcm *s)
{
    bool on = (s->ints & s->mask) && s->irq && !s->reset[D11] && (pci_get_long(s->dev.config + 0x94) >> (8 + D11) & 1);
    pci_set_irq(&s->dev, on);
}
static void mi(Brcm *s, uint32_t what) { s->ints |= what; irq(s); }

/* ---- the access point: secrets ---- */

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
static void aes(const uint8_t k[16], const uint8_t *in, uint8_t *out, int n)
{
    g_autoptr(QCryptoCipher) c = qcrypto_cipher_new(QCRYPTO_CIPHER_ALGO_AES_128, QCRYPTO_CIPHER_MODE_ECB, k, 16, &error_abort);
    qcrypto_cipher_encrypt(c, in, out, n, &error_abort);
}
static void aes_wrap(const uint8_t kek[16], uint8_t *p /* 8 before it */, int n)
{
    uint8_t a[8]; memset(a, 0xa6, 8);
    for (int j = 0; j < 6; j++) {
        for (int i = 1; i <= n / 8; i++) {
            uint8_t b[16], o[16];
            memcpy(b, a, 8); memcpy(b + 8, p + 8 * i, 8);
            aes(kek, b, o, 16);
            memcpy(a, o, 8); a[7] ^= n / 8 * j + i;
            memcpy(p + 8 * i, o + 8, 8);
        }
    }
    memcpy(p, a, 8);
}
/* CCMP: the card does it for nobody, brcmsmac leaves it to the system. h: the frame's header of hn bytes, d: n bytes of
 * data, turned over in place; mic: what goes with them. */
static void ccmp(const uint8_t k[16], const uint8_t *h, int hn, uint64_t pn, uint8_t *d, int n, bool open, uint8_t mic[8])
{
    uint8_t nonce[13], m[16 + 32 + 2400] = { 0 }, x[2400 + 32], t[16], iv[16] = { 0 };
    int aad = hn - 2, at = 16, blocks = DIV_ROUND_UP(n, 16) + 1;
    g_autoptr(QCryptoCipher) c = qcrypto_cipher_new(QCRYPTO_CIPHER_ALGO_AES_128, QCRYPTO_CIPHER_MODE_CBC, k, 16, &error_abort);
    nonce[0] = hn == 26 ? h[24] & 15 : 0; memcpy(nonce + 1, h + 10, 6);
    for (int i = 0; i < 6; i++) { nonce[7 + i] = pn >> (40 - 8 * i); }
    for (int i = 0; i < blocks; i++) { uint8_t *b = m + 16 * i; b[0] = 1; memcpy(b + 1, nonce, 13); stw_be_p(b + 14, i); }
    aes(k, m, x, 16 * blocks);
    if (open) { for (int i = 0; i < n; i++) { d[i] ^= x[16 + i]; } }
    memset(m, 0, 48);
    m[0] = 0x59; memcpy(m + 1, nonce, 13); stw_be_p(m + 14, n);
    stw_be_p(m + 16, aad);
    m[18] = h[0] & 0x8f; m[19] = (h[1] & 0xc7) | 0x40; memcpy(m + 20, h + 4, 18); m[38] = h[22] & 0x0f;
    if (hn == 26) { m[40] = h[24] & 0x0f; }
    at += ROUND_UP(2 + aad, 16);
    memcpy(m + at, d, n); memset(m + at + n, 0, 16); at += ROUND_UP(n, 16);
    qcrypto_cipher_setiv(c, iv, 16, &error_abort);
    {
        g_autofree uint8_t *o = g_malloc(at);
        qcrypto_cipher_encrypt(c, m, o, at, &error_abort); memcpy(t, o + at - 16, 16);
    }
    for (int i = 0; i < 8; i++) { mic[i] = t[i] ^ x[i]; }
    if (!open) { for (int i = 0; i < n; i++) { d[i] ^= x[16 + i]; } }
}

/* ---- what is received ---- */

static uint32_t tsf(Brcm *s) { return qemu_clock_get_us(QEMU_CLOCK_VIRTUAL) - s->tsf_base; }

/* Is it for us? The match registers hold our address and that of our network. */
static bool wanted(Brcm *s, const uint8_t *f, int n)
{
    uint8_t me[6], bss[6];
    if (n < 24 || f[3] == 0xee) { return true; }
    for (int i = 0; i < 3; i++) { stw_le_p(me + 2 * i, s->rcm[i]); stw_le_p(bss + 2 * i, s->rcm[3 + i]); }
    if (s->ctl & PROMISC) { return true; }
    if (!(f[4] & 1)) { return !memcmp(f + 4, me, 6); }
    if (f[0] == 0x80 && (s->ctl & BCN_PROMISC)) { return true; }
    return !memcmp(f + (f[1] & 2 ? 10 : 16), bss, 6);
}
/* An engine that takes a ring anywhere counts with the low bits of its address, the other one from the ring's start. */
static uint32_t ring_base(Brcm *s, Ring *r) { return s->align ? 0 : r->lo; }
static int ring_last(Brcm *s, Ring *r) { return ((r->ptr - ring_base(s, r)) & 0x1fff) / 16; }
/* The next descriptor: where, how much, its flags. */
static bool descriptor(Brcm *s, Ring *r, const char *what, uint32_t *at, int *n, uint32_t *flags)
{
    uint8_t d[16];
    if (r->hi != 0x80000000) { ERR(s, "%s: the ring is at %x:%08x, not in the machine's memory", what, r->hi, r->lo); return false; }
    if (s->align && (r->lo & 0xfff)) { ERR(s, "%s: the ring at %08x is not aligned", what, r->lo); return false; }
    pci_dma_read(&s->dev, r->lo + 16 * r->cur, d, 16);
    *flags = ldl_le_p(d); *n = ldl_le_p(d + 4) & 0x7fff; *at = ldl_le_p(d + 8);
    if (ldl_le_p(d + 12) != 0x80000000 || !*at || !*n || (ldl_le_p(d + 4) & 0x30000)) {
        ERR(s, "%s: descriptor %u: %08x %08x %08x %08x", what, r->cur, *flags, ldl_le_p(d + 4), *at, ldl_le_p(d + 12)); return false;
    }
    r->cur = *flags & 1u << 28 ? 0 : r->cur + 1;
    return true;
}
static void rx_flush(Brcm *s)
{
    Msg *g, *later = NULL;
    bool any = false;
    while (mac_on(s) && (s->rx.ctl & 1) && s->rx.cur != ring_last(s, &s->rx) && (g = g_queue_peek_head(&s->out)) && g != later) {
        uint32_t at, fl; int n, off = (s->rx.ctl & 0xfe) >> 1, pad, fn = g->n, hdr = 0;
        uint8_t b[2600] = { 0 }, *f = g->b, *p;
        bool cck = f[0] != 0x88 && g->chan <= 14 && !(s->on && s->on->chan == g->chan && g->data), ht = f[0] == 0x88;
        if (g->at > qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL)) { timer_mod_ns(s->here_by, g->at); break; }    /* (nobody answers in no time) */
        g_queue_pop_head(&s->out);
        if (g->data && s->dozes) { g_queue_push_tail(&s->out, g); if (!later) { later = g; } continue; }
        if ((shm(s, 0xa0) & 0xff) != g->chan || !wanted(s, f, fn)) { if (s->log > 1) { SAY(s, "not received: %02x for channel %d (on %d), address %04x %04x %04x", f[0], g->chan, shm(s, 0xa0) & 0xff, s->rcm[0], s->rcm[1], s->rcm[2]); } g_free(g->b); g_free(g); continue; }
        if (!descriptor(s, &s->rx, "receive ring", &at, &n, &fl)) { s->rx.ctl &= ~1u; g_free(g->b); g_free(g); break; }
        if (off < 24) { ERR(s, "receive offset %d", off); }
        pad = f[0] == 0x88 ? 2 : 0;
        p = b + off + pad; hdr = 6;
        if (cck) { p[0] = 10; p[1] = 4; stw_le_p(p + 2, (fn + 4) * 8); }
        else if (ht) { p[0] = 7; stw_le_p(p + 1, fn + 4); p[3] = 0x87; }
        else { uint32_t sig = 0xb | (fn + 4) << 5; p[0] = sig; p[1] = sig >> 8; p[2] = sig >> 16; }
        memcpy(p + hdr, f, fn); stl_le_p(p + hdr + fn, crc32(0, f, fn));
        stw_le_p(b, pad + hdr + fn + 4);
        stw_le_p(b + 4, (cck ? 0 : ht ? 2 : 1) | (g->chan > 14 ? 0x400 : 0)); stw_le_p(b + 6, 0xcece); stw_le_p(b + 8, 10 << 10 | 0xce);
        stw_le_p(b + 16, pad ? 4 : 0); stw_le_p(b + 18, 0x100); stw_le_p(b + 20, tsf(s)); stw_le_p(b + 22, g->chan << 3 | (g->chan > 14 ? 0x800 : 0) | 4);    /* (LCN is 8, and the field has three bits: what a real 4313 says here is not known) */
        if (off + pad + hdr + fn + 4 > n) { ERR(s, "a buffer of %d bytes for a frame of %d", n, fn); }
        else { pci_dma_write(&s->dev, at, b, off + pad + hdr + fn + 4); }
        if (s->log > 1 && f[0] != 0x80) { SAY(s, "received: %02x of %d bytes", f[0], fn); }
        g_free(g->b); g_free(g);
        any = true;
    }
    if (any) { s->rxints |= 1 << 16; if (s->rxints & s->rxmask) { mi(s, MI_DMA); } }
}
static void air(Brcm *s, Ap *a, const uint8_t *f, int n, bool data)
{
    Msg *g;
    if (g_queue_get_length(&s->out) > 600) { return; }
    g = g_new0(Msg, 1);
    g->chan = a->chan; g->n = n; g->b = g_memdup2(f, MAX(n, 32)); g->data = data;
    g->at = qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) + 200000;
    g_queue_push_tail(&s->out, g);
    qemu_bh_schedule(s->bh);
}

/* ---- the access point ---- */

static const uint8_t rsn[] = { 48, 20, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 2, 0, 0 };
static int ies(Ap *a, uint8_t *p, bool ssid)
{
    uint8_t *q = p;
    static const uint8_t ra[] = { 1, 8, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c }, rg[] = { 1, 8, 0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24, 50, 4, 0x30, 0x48, 0x60, 0x6c };
    static const uint8_t wmm[] = { 221, 24, 0, 0x50, 0xf2, 2, 1, 1, 0, 0, 3, 0xa4, 0, 0, 0x27, 0xa4, 0, 0, 0x42, 0x43, 0x5e, 0, 0x62, 0x32, 0x2f, 0 };
    if (ssid) { *q++ = 0; *q++ = strlen(a->ssid); memcpy(q, a->ssid, strlen(a->ssid)); q += strlen(a->ssid); }
    if (a->chan > 14) { memcpy(q, ra, sizeof(ra)); q += sizeof(ra); } else { memcpy(q, rg, sizeof(rg)); q += sizeof(rg); }
    *q++ = 3; *q++ = 1; *q++ = a->chan;
    if (a->wpa) { memcpy(q, rsn, sizeof(rsn)); q += sizeof(rsn); }
    *q++ = 45; *q++ = 26; memset(q, 0, 26); q[0] = 0x2c; q[1] = 0x01; q[2] = 0x17; q[3] = q[4] = 0xff; q += 26;
    *q++ = 61; *q++ = 22; memset(q, 0, 22); q[0] = a->chan; q += 22;
    memcpy(q, wmm, sizeof(wmm)); q += sizeof(wmm);
    return q - p;
}
static void mgmt(Brcm *s, Ap *a, uint8_t fc, const uint8_t *body, int n)
{
    uint8_t f[600] = { fc };
    memcpy(f + 4, s->conf.macaddr.a, 6);
    if (fc == 0x80) { memset(f + 4, 0xff, 6); }
    memcpy(f + 10, a->bssid, 6); memcpy(f + 16, a->bssid, 6);
    stw_le_p(f + 22, (s->seq++ & 0xfff) << 4);
    memcpy(f + 24, body, n);
    air(s, a, f, 24 + n, false);
}
static void beacon(Brcm *s, Ap *a, uint8_t fc)
{
    uint8_t b[400] = { 0 };
    stq_le_p(b, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); stw_le_p(b + 8, 100); stw_le_p(b + 10, a->wpa ? 0x11 : 0x01);
    mgmt(s, a, fc, b, 12 + ies(a, b + 12, true));
}
static void beacon_step(void *o)
{
    Brcm *s = o;
    timer_mod(s->beacons, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 102);
    if (!mac_on(s)) { return; }
    for (int i = 0; i < 2; i++) { if ((shm(s, 0xa0) & 0xff) == s->ap[i].chan) { beacon(s, &s->ap[i], 0x80); } }
    for (int i = 0; s->runts && i < 8; i++, s->runt++) {
        static const uint8_t kinds[] = { 0x88, 0x08, 0x80, 0x84, 0xb4, 0xd0, 0x98, 0x50 };
        uint8_t b[64]; memset(b, s->runt * 37, sizeof(b)); b[0] = kinds[s->runt / 41 % 8]; b[1] = s->runt / 328 & 0xff; b[3] = 0xee;
        Ap a = { .chan = shm(s, 0xa0) & 0xff }; air(s, &a, b, s->runt % 41, false);
    }
    mi(s, MI_TBTT);
}
/* An Ethernet frame for the station. */
static void to_station(Brcm *s, const uint8_t *eth, int n, bool enc)
{
    uint8_t f[2400] = { 0 }; bool mc = eth[0] & 1, qos = s->wmm && !mc; int h = qos ? 26 : 24, at = h + (enc ? 8 : 0), len = n - 14 + 8;
    f[0] = qos ? 0x88 : 0x08; f[1] = 0x02 | (enc ? 0x40 : 0);
    memcpy(f + 4, eth, 6); memcpy(f + 10, s->on->bssid, 6); memcpy(f + 16, eth + 6, 6);
    stw_le_p(f + 22, ((qos ? s->qseq++ : s->seq++) & 0xfff) << 4);
    memcpy(f + at, "\xaa\xaa\x03\0\0\0", 6); memcpy(f + at + 6, eth + 12, n - 12);
    if (enc) {
        uint8_t *iv = f + h; s->pn++;
        iv[0] = s->pn; iv[1] = s->pn >> 8; iv[3] = 0x20 | (mc ? 0x40 : 0); stl_le_p(iv + 4, s->pn >> 16);
        ccmp(mc ? s->gtk : s->ptk + 32, f, h, s->pn, f + at, len, false, f + at + len); len += 8;
    }
    air(s, s->on, f, at + len, true);
}
static void eapol(Brcm *s, uint16_t info, const uint8_t *data, int dn)
{
    uint8_t f[400] = { 0 }, *k = f + 14, mic[20];
    memcpy(f, s->conf.macaddr.a, 6); memcpy(f + 6, s->on->bssid, 6); f[12] = 0x88; f[13] = 0x8e;
    k[0] = 2; k[1] = 3; stw_be_p(k + 2, 95 + dn); k[4] = 2; stw_be_p(k + 5, info); stw_be_p(k + 7, 16);
    stq_be_p(k + 9, ++s->replay); memcpy(k + 17, s->anonce, 32); stw_be_p(k + 97, dn);
    if (dn) { memcpy(k + 99, data, dn); }
    if (info & 0x100) { struct iovec v = { k, 99 + dn }; hmac(s->ptk, 16, &v, 1, mic); memcpy(k + 81, mic, 16); }
    to_station(s, f, 14 + 99 + dn, false);
}
static void eapol_step(void *o)
{
    Brcm *s = o;
    if (!s->assoc || !s->on->wpa || s->step == 0) { return; }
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
    timer_mod(s->eapol, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1000);
}
/* The access point wants to send aggregates too. */
static void ask_ba(Brcm *s)
{
    uint8_t b[9] = { 3, 0, 1 };
    if (!s->wmm || s->ba_asked) { return; }
    s->ba_asked = true;
    stw_le_p(b + 3, 2 | 64 << 6); stw_le_p(b + 7, (s->qseq & 0xfff) << 4); mgmt(s, s->on, 0xd0, b, 9);
}
static void eapol_came(Brcm *s, const uint8_t *k, int n)
{
    uint16_t info;
    uint8_t c[200], mic[20], mine[16];
    if (n < 99 || n > sizeof(c) || k[1] != 3) { ERR(s, "EAPOL of %d bytes, type %d", n, k[1]); return; }
    info = lduw_be_p(k + 5);
    if (s->step == 1 && !(info & 0x200)) {
        uint8_t d[1 + 76 + 1] = { 0 }, t[60]; const uint8_t *me = s->on->bssid, *it = s->conf.macaddr.a;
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
    else if (s->step == 2) { SAY(s, "message 4 is right: the network is open to it"); s->step = 0; s->keyed = true; s->pn = s->got_pn = 0; timer_del(s->eapol); }
}

/* ---- what the station sends ---- */

static void sent_mgmt(Brcm *s, const uint8_t *f, int n)
{
    uint8_t b[400] = { 0 };
    int chan = shm(s, 0xa0) & 0xff;
    Ap *a = !memcmp(f + 4, s->ap[0].bssid, 6) ? &s->ap[0] : !memcmp(f + 4, s->ap[1].bssid, 6) ? &s->ap[1] : NULL;
    if (f[0] == 0x40) {
        for (int i = 0; i < 2; i++) {
            a = &s->ap[i];
            if (a->chan == chan && n >= 26 && f[24] == 0 && (f[25] == 0 || (f[25] == strlen(a->ssid) && !memcmp(f + 26, a->ssid, f[25])))) { beacon(s, a, 0x50); }
        }
        return;
    }
    SAY(s, "sends a frame %02x of %d bytes to %s", f[0], n, a ? a->ssid : "nobody we know");
    if (!a) { return; }
    switch (f[0]) {
    case 0xb0:
        s->on = a; s->authed = true; s->assoc = s->keyed = s->ba = s->ba_asked = s->dozes = false; s->step = 0;
        stw_le_p(b + 2, 2); mgmt(s, a, 0xb0, b, 6); break;
    case 0x00: case 0x20:
        if (!s->authed || a != s->on) { ERR(s, "association without authentication"); return; }
        if (a->wpa && !memmem(f, n, rsn, 8)) { ERR(s, "association without RSN"); }
        if (s->gone && !s->gone_at) { s->gone_at = qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + s->gone; }
        s->agreed = 0; s->top = 0; s->wmm = memmem(f, n, "\x00\x50\xf2\x02", 4) != NULL;
        { const uint8_t *h = memmem(f + 28, n - 28, "\x2d\x1a", 2); SAY(s, "associates%s%s, aggregates of up to %d bytes", s->wmm ? ", WMM" : "", h ? ", HT" : "", h ? 8192 << (h[4] & 3) : 0); }
        stw_le_p(b, a->wpa ? 0x11 : 1); stw_le_p(b + 4, 0xc001);
        s->assoc = true; mgmt(s, a, f[0] + 0x10, b, 6 + ies(a, b + 6, false));
        if (a->wpa) { s->step = 1; timer_mod(s->eapol, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 50); }
        break;
    case 0xc0: case 0xa0: s->authed = s->assoc = s->keyed = false; s->step = 0; timer_del(s->eapol); break;
    case 0xd0:
        if (f[24] == 3 && f[25] == 0 && n >= 33) {      /* it wants to send aggregates */
            uint8_t r[9] = { 3, 1, f[26] }; memcpy(r + 5, f + 27, 2); memcpy(r + 7, f + 29, 2);
            int tid = lduw_le_p(f + 27) >> 2 & 15; if (s->agreed >> tid & 1) { ERR(s, "asks again for aggregates of TID %d, which it may send", tid); } s->agreed |= 1u << tid; s->ssn[tid] = lduw_le_p(f + 31) >> 4;
            SAY(s, "aggregates from the station: TID %d, window %d", lduw_le_p(f + 27) >> 2 & 15, lduw_le_p(f + 27) >> 6);
            mgmt(s, a, 0xd0, r, 9);
        } else if (f[24] == 3 && f[25] == 2) { s->agreed = 0;
        } else if (f[24] == 3 && f[25] == 1) { s->ba = lduw_le_p(f + 27) == 0; SAY(s, "aggregates to the station: %s", s->ba ? "yes" : "no"); }
        break;
    }
}
static void sent_data(Brcm *s, uint8_t *f, int n)
{
    if (f[0] == 0x88 && s->agreed >> (f[24] & 15) & 1) {        /* (what lies before the window has been had already, for an access point) */
        int tid = f[24] & 15, seq = lduw_le_p(f + 22) >> 4, behind = (s->ssn[tid] - seq) & 0xfff;
        if (behind && behind < 0x800) { ERR(s, "frame %d of TID %d: the window begins with %d", seq, tid, s->ssn[tid]); } else if (((seq - 63 - s->ssn[tid]) & 0xfff) < 0x800) { s->ssn[tid] = (seq - 63) & 0xfff; }
    }
    uint8_t b[2400]; int h = f[0] & 0x80 ? 26 : 24; bool enc = f[1] & 0x40;
    if (f[0] & 0x40) { return; }                /* (null data: are you there?) */
    if (!s->assoc || memcmp(f + 4, s->on->bssid, 6)) { SAY(s, "data without a network"); return; }
    if (enc) {
        uint8_t mic[8], *iv = f + h; uint64_t pn = iv[0] | iv[1] << 8 | (uint64_t)ldl_le_p(iv + 4) << 16; int len = n - h - 16;
        if (!s->keyed || len < 8) { ERR(s, "encrypted data of %d bytes before the keys", n); return; }
        ccmp(s->ptk + 32, f, h, pn, f + h + 8, len, true, mic);
        if (memcmp(mic, f + h + 8 + len, 8)) { ERR(s, "encrypted data that do not open: %d bytes, number %" PRIu64 ", flags %02x %02x", n, pn, f[0], f[1]); return; }
        if (pn <= s->got_pn && !(f[1] & 8) && !s->loss) { ERR(s, "number %" PRIu64 " after %" PRIu64, pn, s->got_pn); }
        s->got_pn = MAX(pn, s->got_pn);
        f += 8; memmove(f, f - 8, h); n -= 16;
    }
    if (n < h + 8 || memcmp(f + h, "\xaa\xaa\x03", 3)) { ERR(s, "data without LLC (%d bytes, %02x %02x)", n, f[h], f[h + 1]); return; }
    memcpy(b, f + 16, 6); memcpy(b + 6, f + 10, 6); memcpy(b + 12, f + h + 6, n - h - 6);
    n = n - h - 6 + 12;
    if (b[12] == 0x88 && b[13] == 0x8e) { eapol_came(s, b + 14, n - 14); return; }
    if (s->on->wpa && !enc) { ERR(s, "data in the clear"); return; }
    ask_ba(s);
    qemu_send_packet(qemu_get_queue(s->nic), b, n);
}
static ssize_t brcm_receive(NetClientState *nc, const uint8_t *b, size_t n)
{
    Brcm *s = qemu_get_nic_opaque(nc);
    if (!s->assoc || (s->on->wpa && !s->keyed) || n > 1514 || n < 14) { return n; }
    if (!(b[0] & 1) && memcmp(b, s->conf.macaddr.a, 6)) { return n; }
    if (g_queue_get_length(&s->out) > 512) { return n; }
    to_station(s, b, n, s->on->wpa);
    return n;
}
static NetClientInfo brcm_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = brcm_receive };

/* ---- the microcode's side of sending ---- */

static void status(Brcm *s, uint32_t a, uint32_t b)
{
    if (s->txs_w - s->txs_r == 256) { ERR(s, "nobody reads the transmit status"); return; }
    s->txs[s->txs_w % 256][0] = a | 1; s->txs[s->txs_w++ % 256][1] = b;
}
/* The frame of a descriptor chain: d11txh (112 bytes), PLCP (6), the frame without its FCS. */
static bool sound(Brcm *s, int fifo, Msg *g, bool agg)
{
    uint8_t *t = g->b, *p = t + 112, *f = t + 118; int n = g->n - 118 + 4, ft = lduw_le_p(t + 8) & 3, chan = shm(s, 0xa0) & 0xff;
    if (g->n < 118 + 10) { ERR(s, "fifo %d: a frame of %d bytes", fifo, g->n); return false; }
    if ((lduw_le_p(t + 76) & 7) != fifo) { ERR(s, "fifo %d: a frame with the number %04x", fifo, lduw_le_p(t + 76)); }
    if (memcmp(t + 38, f + 4, 6)) { ERR(s, "the receiver in front of the frame is another"); }
    if (lduw_le_p(t + 4) != lduw_le_p(f)) { ERR(s, "frame control %04x in front, %04x in the frame", lduw_le_p(t + 4), lduw_le_p(f)); }
    if (memcmp(f + 10, s->conf.macaddr.a, 6)) { ERR(s, "a frame from another address"); }
    if (lduw_le_p(t + 20) >> 8 != chan) { SAY(s, "a frame for channel %d on channel %d", lduw_le_p(t + 20) >> 8, chan); return false; }
    if (chan > 14 && ft == 0) { ERR(s, "a CCK rate in the 5 GHz band"); }
    if (agg && ft < 2) { ERR(s, "an aggregate with the %s rate %02x", ft ? "OFDM" : "CCK", p[0]); }
    if (!agg && ft == 1 && ((p[0] | p[1] << 8 | p[2] << 16) >> 5 & 0xfff) != n) { ERR(s, "PLCP (OFDM) says %d bytes, there are %d", (p[0] | p[1] << 8 | p[2] << 16) >> 5 & 0xfff, n); }
    if (!agg && ft >= 2 && (p[1] | p[2] << 8) != n) { ERR(s, "PLCP (HT) says %d bytes, there are %d", p[1] | p[2] << 8, n); }
    return true;
}
static void transmit(Brcm *s, int fifo)
{
    GQueue *q = &s->agg[fifo]; Msg *g; int k = g_queue_get_length(q), bytes = 0, mcs = 0, i = 0, start = 0; uint64_t got = 0; uint16_t id = 0; bool agg = false, ours = true;
    /* (what is sent again may stand behind newer ones: the acknowledgement counts from the oldest) */
    for (GList *l = q->head; l; l = l->next) { int seq = lduw_le_p(((Msg *)l->data)->b + 118 + 22) >> 4; if (l == q->head || ((start - seq) & 0xfff) < 0x800) { start = seq; } }
    while ((g = g_queue_pop_head(q))) {
        uint8_t *t = g->b, *f = t + 118; bool heard, ok; int seq;
        agg = lduw_le_p(t) & 0x600; ok = sound(s, fifo, g, agg);
        if (i == 0) { id = lduw_le_p(t + 76); mcs = t[112]; }
        if (ok) {
            seq = lduw_le_p(f + 22) >> 4;
            ours = !memcmp(f + 4, s->ap[0].bssid, 6) || !memcmp(f + 4, s->ap[1].bssid, 6);
            heard = !s->loss || !ours || !agg || ++s->sent % s->loss;
            if (!heard) { s->lost++; }
            if (agg) { if (((s->top - seq) & 0xfff) < 0x800 && s->top) { s->resent++; } else { s->top = seq; } }
            if (agg && ((seq - start) & 0xfff) >= 64) { ERR(s, "an aggregate from %d to %d", start, seq); heard = false; }
            if (agg && got >> ((seq - start) & 63) & 1) { ERR(s, "frame %d is twice in an aggregate", seq); }
            if (agg && k > 1 && f[0] != 0x88) { ERR(s, "frame %02x in an aggregate", f[0]); }
            if (heard && ours) { got |= 1ull << ((seq - start) & 63); }
            if (heard) {
                if (ours) { s->dozes = f[1] & 0x10; }
                if ((f[0] & 0x0c) == 0x08) { sent_data(s, f, g->n - 118); } else { sent_mgmt(s, f, g->n - 118); }
            }
        }
        i++; bytes += g->n; g_free(g->b); g_free(g);
    }
    if (s->air) { s->air_until = qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) + 60000 + bytes * 8000ll / s->air; timer_mod_ns(s->sent_by, s->air_until); }
    if (agg) {
        s->aggs++; s->in_aggs += k;
        if (!(s->aggs % 1000)) { SAY(s, "%u aggregates with %u frames; %u lost, %u repeated; the last with rate MCS %d%s", s->aggs, s->in_aggs, s->lost, s->resent, mcs & 0x7f, mcs & 0x80 ? ", 40 MHz" : ""); }
        if (got) {
            status(s, (uint32_t)id << 16 | (got & 15) << 12 | 0x62, start << 4);
            status(s, (got >> 8 & 0xffffff) << 8 | 0x20 | (got >> 4 & 15) << 1, got >> 32);
        } else { status(s, (uint32_t)id << 16 | 7 << 12 | 0x20, start << 4); }
    } else { status(s, (uint32_t)id << 16 | (got ? 1 << 12 | 2 : ours ? 7 << 12 : 1 << 12), 0); }
    mi(s, MI_TXS);
}
static void tx_run(Brcm *s)
{
    static const int order[] = { 3, 2, 1, 0, 4, 5 };
    for (int i = 0; i < 6; i++) {
        int fifo = order[i]; Ring *r = &s->tx[fifo];
        while (mac_on(s) && (!s->air || qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) >= s->air_until) && (r->ctl & 1) && !(r->ctl & 2) && r->cur != ring_last(s, r) && s->txs_w - s->txs_r < 200) {
            uint32_t at, fl = 0; int n; Msg *g = g_new0(Msg, 1); uint8_t b[2800]; bool first = true;
            char what[24]; snprintf(what, sizeof(what), "transmit ring %d", fifo);
            while (!(fl & 1u << 30)) {
                if (r->cur == ring_last(s, r)) { ERR(s, "%s: a frame without its end", what); break; }
                if (!descriptor(s, r, what, &at, &n, &fl)) { r->ctl &= ~1u; break; }
                if (first != !!(fl & 1u << 31)) { ERR(s, "%s: flags %08x", what, fl); }
                if (g->n + n > sizeof(b)) { ERR(s, "%s: more than %d bytes", what, g->n); break; }
                pci_dma_read(&s->dev, at, b + g->n, n); g->n += n; first = false;
            }
            g->b = g_memdup2(b, MAX(g->n, 128));
            g_queue_push_tail(&s->agg[fifo], g);
            if ((lduw_le_p(g->b) & 0x600) == 0 || (lduw_le_p(g->b) & 0x600) == 0x600) { transmit(s, fifo); }
        }
    }
}
static void run(void *o) { Brcm *s = o; tx_run(s); rx_flush(s); }

/* ---- the microcode itself ---- */

static void psm_step(void *o)
{
    Brcm *s = o;
    if (!(s->ctl & PSM_RUN) || s->runs) { return; }
    SAY(s, "microcode: %u bytes, crc %08x; it starts", s->ucode_n, (unsigned)crc32(0, s->ucode, s->ucode_n));
    if (s->ucode_n < 20000) { ERR(s, "there is hardly any microcode"); return; }
    s->runs = true;
    stw_le_p(s->shm, 0x262); stw_le_p(s->shm + 2, 0x1ff); stw_le_p(s->shm + 0x40, 3);
    for (int i = 0; i < 16; i++) { stw_le_p(s->shm + 0x1c0 + 2 * i, 0x500 + 12 * i); stw_le_p(s->shm + 0x200 + 2 * i, 0x600 + 12 * i); }
    mi(s, MI_SUSPENDED);
}
static void noise_step(void *o)
{
    Brcm *s = o;
    stw_le_p(s->shm + 0x88, 0x4000); stw_le_p(s->shm + 0x8c, shm(s, 0xa0) & 0xff);
    for (int i = 0; i < 4; i++) { stw_le_p(s->shm + 0x308 + 2 * i, i & 1 ? 0 : 0x900); }
    mi(s, MI_NOISE);
}
static void drop_all(Brcm *s)
{
    Msg *m;
    for (int i = 0; i < 6; i++) { while ((m = g_queue_pop_head(&s->agg[i]))) { g_free(m->b); g_free(m); } }
    while ((m = g_queue_pop_head(&s->out))) { g_free(m->b); g_free(m); }
}
/* The reset of the radio's core. Its memories keep what is in them; what the rings know is gone. */
static void d11_reset(Brcm *s)
{
    drop_all(s);
    s->runs = false; s->ctl = 1u << 10 | 1u << 26; s->ints = s->mask = s->rxints = s->rxmask = 0; s->txs_r = s->txs_w = 0;
    memset(s->tx, 0, sizeof(s->tx)); memset(&s->rx, 0, sizeof(s->rx)); memset(s->rcm, 0, sizeof(s->rcm));
    memset(s->d11, 0, sizeof(s->d11));
    timer_del(s->psm); timer_del(s->noise); timer_del(s->sent_by); timer_del(s->here_by); s->air_until = 0;
    irq(s);
}

/* ---- the PHY and the radio ---- */

static uint32_t *entry(Brcm *s) { return &s->tbl[s->phy[lcn(s) ? 0x455 : 0x72]]; }
static uint16_t phy_read(Brcm *s, uint16_t a)
{
    uint16_t v = s->phy[a &= 0x1fff];
    int lo = lcn(s) ? 0x456 : 0x73, hi = lcn(s) ? 0x457 : 0x74;
    if (a == lo) { v = *entry(s); s->tblhi = *entry(s) >> 16; s->phy[lcn(s) ? 0x455 : 0x72]++; return v; }
    if (a == hi) { return s->tblhi; }
    if (lcn(s)) {
        /* how strong the signal is: as strong as the tone that is played, or as noise */
        if (a >= 0x483 && a <= 0x488) {
            uint64_t p = 0; int n = (s->phy[0x642] & 0x7f) + 1, k = s->phy[0x482]; uint32_t w;
            if (s->phy[0x63f] & 1 || s->phy[0x6d6] & 2 || s->phy[0x644]) { for (int i = 0; i < n; i++) { int q = s->tbl[0x15 << 10 | i] & 0x3ff; q -= q > 511 ? 1024 : 0; p += q * q; } p = p * k / n; }
            w = MAX(p, k * 4u);
            if (a < 0x485) { w /= 64; }
            return a & 1 ? w >> 16 : w;
        }
        switch (a) {
        case 0x481: return v & ~0x200;                                  /* the measurement is over */
        case 0x451: return v & ~0xc000;                                 /* so is the calibration */
        case 0x476: return 0x60; case 0x477: return 0x1a0;              /* the temperature */
        case 0x4ab: return 0x8000 | 0x3c; case 0x4a4: return v;
        }
        return v;
    }
    switch (a) {
    case 0x78: case 0xa4: case 0x2be: return 0;                         /* sequences and calibrations are over */
    case 0xc0: return v & ~0xc000;
    case 0x129: return v & ~1;
    case 0x12a: case 0x12c: case 0x12e: case 0x130: case 0x132: case 0x134: return a % 4 ? 0x1200 : 0x40;
    case 0x12b: case 0x12d: case 0x12f: case 0x131: case 0x133: case 0x135: return 4;
    }
    return v;
}
static void phy_write(Brcm *s, uint16_t a, uint16_t v)
{
    int lo = lcn(s) ? 0x456 : 0x73, hi = lcn(s) ? 0x457 : 0x74;
    a &= 0x1fff;
    if (a == lo) { *entry(s) = (uint32_t)s->phy[hi] << 16 | v; s->phy[lcn(s) ? 0x455 : 0x72]++; s->phy[a] = v; return; }
    s->phy[a] = v; s->phys++;
}
static uint16_t radio_read(Brcm *s, uint16_t a)
{
    if (lcn(s)) {
        switch (a) { case 0: return 0x10; case 1: return 0x64; case 2: return 0x20; }     /* a 2064, version 1 */
        a &= ~0x200;
        return a == 0x5c ? s->radio[a] | 0x20 : s->radio[a];             /* (measured) */
    }
    if (a == 1) { return 0x617f; }                                      /* a 2056; the rest is in the other half */
    return s->radio[a & 0x7fff];
}

/* ---- the radio core's registers ---- */

static uint8_t *object(Brcm *s, uint32_t at, const char *what)
{
    uint32_t o = (s->objaddr & 0xffff) * 4 + (at - OBJDATA);
    switch (s->objaddr >> 16 & 7) {
    case 0: if (o < 0x10000) { return s->ucode + o; } break;
    case 1: if (o < 0x10000) { return s->shm + o; } break;
    case 2: if (o < 0x1000) { return s->scr + o; } break;
    case 3: case 4: if (o < 0x1000) { return s->ihr + o; } break;
    }
    ERR(s, "%s of object %08x", what, s->objaddr); return s->ihr;
}
static uint32_t ring_status(Brcm *s, Ring *r, bool tx)
{
    uint32_t st = !(r->ctl & 1) ? 0 : r->cur == ring_last(s, r) || (tx && (r->ctl & 2)) ? 2 : 1;
    return st << 28 | ((ring_base(s, r) + 16 * r->cur) & 0x1fff);
}
static bool alive(Brcm *s, uint32_t at, const char *what)
{
    if (!s->reset[D11] && (s->ioctl[D11] & 1)) { return true; }
    ERR(s, "register %x of the radio core is %s while it is switched off", at, what); return false;
}
static uint32_t d11_read(Brcm *s, uint32_t at, unsigned n)
{
    uint32_t v;
    if (!alive(s, at, "read")) { return n == 4 ? 0xffffffff : 0xffff; }
    if (at >= FIFO && at < FIFO + 6 * 0x40) {
        int i = (at - FIFO) / 0x40, r = (at - FIFO) % 0x40; Ring *q = r < 0x20 ? &s->tx[i] : &s->rx;
        if (r >= 0x20 && i) { return 0; }
        switch (r & 0x1f) { case 0: return q->ctl; case 4: return q->ptr; case 8: return s->align ? q->lo & ~0xfffu : q->lo; case 12: return q->hi; case 16: return ring_status(s, q, r < 0x20); case 20: return (ring_base(s, q) + 16 * q->cur) & 0x1fff; }
        return 0;
    }
    switch (at) {
    case 0x20: return s->rxints; case 0x24: return s->rxmask;
    case MACCONTROL: return s->ctl;
    case MACINTSTATUS: if (timer_pending(s->psm) && qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) >= s->psm_at) { timer_del(s->psm); psm_step(s); } return s->ints;    /* (the driver leaves the main loop no time) */
    case MACINTMASK: return s->mask;
    case OBJADDR: return s->objaddr;
    case OBJDATA: case OBJDATA + 2: { uint8_t *o = object(s, at, "read"); v = n == 4 ? ldl_le_p(o) : lduw_le_p(o); if ((s->objaddr & 0x02000000) && n == 4) { s->objaddr++; } return v; }
    case TPLDATA: v = (s->tplptr * 40503u >> 8) & 0x000f000f; s->tplptr += 4; return v;       /* (samples: a little noise) */
    case TXS: return s->txs_r != s->txs_w ? s->txs[s->txs_r % 256][0] : 0;
    case TXS2: v = s->txs_r != s->txs_w ? s->txs[s->txs_r % 256][1] : 0; if (s->txs_r != s->txs_w) { s->txs_r++; } if (s->bh) { qemu_bh_schedule(s->bh); } return v;
    case TSF: return tsf(s); case TSFH: return (qemu_clock_get_us(QEMU_CLOCK_VIRTUAL) - s->tsf_base) >> 32;
    case CLK: v = ldl_le_p(s->d11 + at) & 0xffff; return v | (v & 0x12 ? 0x20000 : 0) | (v & 0x300) << 16 | 0x10000;
    case 0x158: return 0;                                               /* (the button that switches radios off is not pressed) */
    case 0x15c: return 0;
    case PHYVERSION: return lcn(s) ? 0x4801 : 0x5406;
    case PHYDATA: if (!(s->ioctl[D11] & 4) || (s->ioctl[D11] & 8)) { ERR(s, "PHY register %x is read while the PHY has no clock (%x)", lduw_le_p(s->d11 + PHYADDR), s->ioctl[D11]); } return phy_read(s, lduw_le_p(s->d11 + PHYADDR));
    case RADIODATA: return radio_read(s, lduw_le_p(s->d11 + RADIOADDR));
    case PHY4LO: return radio_read(s, lduw_le_p(s->d11 + PHY4ADDR));
    case PHY4HI: return lduw_le_p(s->d11 + PHY4ADDR) == 1 ? 0x6205 : 0;
    case SMPLCUR: return lduw_le_p(s->d11 + SMPLSTOP);
    }
    return n == 4 ? ldl_le_p(s->d11 + at) : lduw_le_p(s->d11 + at);
}
static void d11_write(Brcm *s, uint32_t at, uint32_t v, unsigned n)
{
    if (!alive(s, at, "written")) { return; }
    if (n == 4 && at >= RADIOADDR) { d11_write(s, at, v & 0xffff, 2); d11_write(s, at + 2, v >> 16, 2); return; }
    if (at >= FIFO && at < FIFO + 6 * 0x40) {
        int i = (at - FIFO) / 0x40, r = (at - FIFO) % 0x40; Ring *q = r < 0x20 ? &s->tx[i] : &s->rx;
        if (r >= 0x20 && i) { ERR(s, "receive ring %d", i); return; }
        switch (r & 0x1f) {
        case 0: if (!(v & 1)) { q->cur = 0; } q->ctl = v; break;
        case 4: q->ptr = v; if (!(q->ctl & 1)) { ERR(s, "%s ring %d is told of work while it is off", r < 0x20 ? "transmit" : "receive", i); } break;
        case 8: q->lo = v; q->cur = 0; q->ptr = ring_base(s, q); break;
        case 12: q->hi = v; break;
        default: return;
        }
        qemu_bh_schedule(s->bh); return;
    }
    if (n == 4) { stl_le_p(s->d11 + at, v); } else { stw_le_p(s->d11 + at, v); }
    switch (at) {
    case 0x20: s->rxints &= ~v; break;
    case 0x24: s->rxmask = v; break;
    case MACCONTROL: {
        uint32_t was = s->ctl; s->ctl = v;
        if (s->log > 1 && was != v) { SAY(s, "MAC control %08x -> %08x, interrupts %08x", was, v, s->ints); }
        if ((v & PSM_RUN) && !(was & PSM_RUN)) { if (v & PSM_JMP_0) { ERR(s, "the microcode runs and jumps to 0"); } s->psm_at = qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) + 1000000; timer_mod(s->psm, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1); }
        if (!(v & PSM_RUN)) { s->runs = false; }
        if ((v & EN_MAC) && !s->runs) { ERR(s, "the MAC is switched on, but no microcode runs"); }
        if (s->runs && (was ^ v) & EN_MAC) { stw_le_p(s->shm + 0x40, v & EN_MAC ? 2 : 3); if (!(v & EN_MAC)) { mi(s, MI_SUSPENDED); } else { qemu_bh_schedule(s->bh); } }
        break;
    }
    case MACCOMMAND: if (v & 0x10) { timer_mod(s->noise, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1); } break;
    case MACINTSTATUS: s->ints &= ~v; irq(s); break;
    case MACINTMASK: s->mask = v; irq(s); break;
    case TPLPTR: s->tplptr = v; break;
    case TPLDATA: s->tplptr += 4; break;
    case OBJADDR: s->objaddr = v; break;
    case OBJDATA: case OBJDATA + 2: {
        uint8_t *o = object(s, at, "write");
        if (n == 4) { stl_le_p(o, v); } else { stw_le_p(o, v); }
        if ((s->objaddr & 0x7ffff) == 0x10028) { if (s->log > 1) { SAY(s, "channel %d (PHY: %u registers written)", shm(s, 0xa0) & 0xff, s->phys); } }
        if ((s->objaddr >> 16 & 7) == 0) { if (s->runs) { ERR(s, "microcode is written while it runs"); } s->ucode_n = MAX(s->ucode_n, (s->objaddr & 0xffff) * 4 + (at - OBJDATA) + n); }
        if ((s->objaddr & 0x01000000) && n == 4) { s->objaddr++; }
        break;
    }
    case TSF: s->tsf_base = qemu_clock_get_us(QEMU_CLOCK_VIRTUAL) - v; break;
    case PHYDATA: phy_write(s, lduw_le_p(s->d11 + PHYADDR), v); break;
    case RADIODATA: s->radio[lduw_le_p(s->d11 + RADIOADDR)] = v; break;
    case PHY4LO: s->radio[lduw_le_p(s->d11 + PHY4ADDR) & 0x7fff] = v; break;
    case RCMCTL: s->rcm_at = v; break;
    case RCMDATA: s->rcm[s->rcm_at & 0x1f] = v; if (s->rcm_at & 0x20) { s->rcm_at++; } break;
    }
}

/* ---- the other cores ---- */

static uint32_t cc_read(Brcm *s, uint32_t at, unsigned n)
{
    uint32_t v = s->cc[at / 4];
    if (at >= 0x800 && at < 0x800 + 2 * 256) { uint16_t *w = s->srom; int i = (at - 0x800) / 2; return n == 4 ? w[i] | (uint32_t)w[i | 1] << 16 : w[i]; }
    switch (at) {
    case 0x0: return lcn(s) ? 0x10000000 | 8 << 20 | 1 << 16 | 0x4313 : 0x10000000 | 10 << 20 | 1 << 16 | 43224;
    case 0x4: return s->otp ? 5 << 19 | 0x10000000 : 0x40000000 | 0x10000000;            /* the PMU; fuses for 384 words, or an SPROM */
    case 0x10: return s->otp ? 0x100 : 0;
    case 0x18: return v & 0x7fffffff;
    case 0x1c: return 24 * 16;
    case 0x2c: return s->otp ? 2 : 1;
    case 0x190: return s->otp ? 0 : 1;
    case 0xfc: return EROM;
    case 0x604: return 0x0c000000 | (lcn(s) ? 10 : 5);
    case 0x608: return 0x00000008;
    case 0x650: case 0x658: case 0x660: return v;
    case 0x654: return s->pmu[0][s->cc[0x650 / 4] & 15]; case 0x65c: return s->pmu[1][s->cc[0x658 / 4] & 15]; case 0x664: return s->pmu[2][s->cc[0x660 / 4] & 15];
    case 0x1e0: return (v & 0xffff) | 0x30000;
    }
    return v;
}
static void cc_write(Brcm *s, uint32_t at, uint32_t v, unsigned n)
{
    if (at >= 0x800) { ERR(s, "the SPROM is written (%x)", at); return; }
    if (n != 4) { ERR(s, "ChipCommon %x: %u bytes", at, n); return; }
    s->cc[at / 4] = v;
    switch (at) { case 0x654: s->pmu[0][s->cc[0x650 / 4] & 15] = v; break; case 0x65c: s->pmu[1][s->cc[0x658 / 4] & 15] = v; break; case 0x664: s->pmu[2][s->cc[0x660 / 4] & 15] = v; break; }
}
static uint32_t pcie_read(Brcm *s, uint32_t at, unsigned n)
{
    uint32_t v = s->pcie[at / 4];
    if (at == 0x128) { return v | 0x100; }
    if (at == 0x134) { return s->ind[s->pcie[0x130 / 4] & 0x3ff]; }
    return n == 4 ? v : v >> (at & 2) * 8 & 0xffff;
}
static void pcie_write(Brcm *s, uint32_t at, uint32_t v, unsigned n)
{
    if (n == 2) { uint32_t o = s->pcie[at / 4]; v = at & 2 ? (o & 0xffff) | v << 16 : (o & 0xffff0000) | v; at &= ~3u; }
    s->pcie[at / 4] = v;
    if (at == 0x134) { s->ind[s->pcie[0x130 / 4] & 0x3ff] = v; }
    if (at == 0x12c) {
        int reg = v >> 18 & 0x1f, dev;
        if (!(s->pcie[0x128 / 4] & 0x7f)) { ERR(s, "the transceiver's wires have no clock"); }
        if (reg == 0x1f) { s->mdio_block = v & 0xffff; return; }
        dev = s->mdio_block >> 4 & 0x3f;
        if (v & 0x10000000) { s->mdio[dev][reg] = v; SAY(s, "transceiver: %x, register %x = %04x", s->mdio_block >> 4, reg, v & 0xffff); }
        else { s->pcie[0x12c / 4] = s->mdio[dev][reg]; }
    }
}
static uint32_t bus_read(Brcm *s, uint32_t a, unsigned n)
{
    uint32_t at = a & 0xfff; int c = a >> 12 & 0xf;
    if (a >= EROM && a < EROM + 0xe00) { return at / 4 < 64 ? s->erom[at / 4] : 0; }
    if ((a & ~0xffffu) == WRAP && c < CORES) {
        switch (at) { case 0x408: return s->ioctl[c]; case 0x800: return s->reset[c]; case 0x500: return c == D11 ? 0x1000 | (lcn(s) ? 1 : 1 | 2 | 8) | (s->ioctl[c] & 1 ? 4 : 0) : 0; }
        return 0;
    }
    if ((a & ~0xffffu) == BUS) { switch (c) { case CC: return cc_read(s, at, n); case D11: return d11_read(s, at, n); case PCIE: return pcie_read(s, at, n); } }
    ERR(s, "address %08x of the backplane is read: nobody is there", a); return 0xffffffff;
}
static void bus_write(Brcm *s, uint32_t a, uint32_t v, unsigned n)
{
    uint32_t at = a & 0xfff; int c = a >> 12 & 0xf;
    if ((a & ~0xffffu) == WRAP && c < CORES) {
        if (at == 0x408) { if (c == D11 && (s->ioctl[c] ^ v) & 0x2003) { SAY(s, "radio core: %x", v); } s->ioctl[c] = v; return; }
        if (at == 0x800) { if (c == D11 && (v & 1) && !s->reset[c]) { SAY(s, "radio core: reset"); } s->reset[c] = v & 1; if (c == D11) { d11_reset(s); if (!(v & 1) && (s->ioctl[c] & 0x2000)) { s->ctl |= GMODE; } } return; }
        ERR(s, "register %x of a wrapper is written", at); return;
    }
    if ((a & ~0xffffu) == BUS) { switch (c) { case CC: cc_write(s, at, v, n); return; case D11: d11_write(s, at, v, n); return; case PCIE: pcie_write(s, at, v, n); return; } }
    ERR(s, "address %08x of the backplane is written (%x): nobody is there", a, v);
}

/* ---- the windows ---- */

static uint32_t behind(Brcm *s, hwaddr at)
{
    switch (at >> 12) {
    case 0: return (pci_get_long(s->dev.config + 0x80) & ~0xfffu) + (at & 0xfff);
    case 1: return (pci_get_long(s->dev.config + 0xac) & ~0xfffu) + (at & 0xfff);
    case 2: return BUS + 0x2000 + (at & 0xfff);
    default: return BUS + (at & 0xfff);
    }
}
/* (no register is a byte: such a read brings nothing that is meant) */
static uint64_t brcm_read(void *o, hwaddr at, unsigned n) { Brcm *s = o; if (gone(s)) { return ~0ull; } if (n == 1) { ERR(s, "one byte is read at %x (%08x)", (int)at, behind(s, at)); return 0; } return bus_read(s, behind(s, at), n); }
static void brcm_write(void *o, hwaddr at, uint64_t v, unsigned n) { Brcm *s = o; if (gone(s)) { return; } if (n == 1) { ERR(s, "one byte is written at %x (%08x)", (int)at, behind(s, at)); return; } bus_write(s, behind(s, at), v, n); }
static const MemoryRegionOps brcm_ops = { .read = brcm_read, .write = brcm_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 1, .max_access_size = 4 }, .impl = { .min_access_size = 1, .max_access_size = 4 } };
static void brcm_config(PCIDevice *dev, uint32_t at, uint32_t v, int n) { pci_default_write_config(dev, at, v, n); irq(TESTBRCM(dev)); }

/* ---- what the maker wrote into the card ---- */

static void board(Brcm *s)
{
    uint16_t w[SROM] = { 0 }; const uint8_t *m = s->conf.macaddr.a; uint8_t crc = 0xff; int first = s->otp ? 24 : 0;
    w[0] = 0x2801; w[2] = lcn(s) ? 0x0510 : 0x0093; w[3] = 0x14e4; w[5] = 0x7fff; w[6] = 0x8000;
    w[65] = 0x1307; w[66] = 0x0200; w[67] = 0x0001;
    for (int i = 0; i < 3; i++) { w[70 + i] = lduw_be_p(m + 2 * i); }
    w[73] = 0; w[78] = lcn(s) ? 0x0001 : 0x0303; w[79] = 0x0202; w[81] = lcn(s) ? 0xff11 : 0xff33;
    w[82] = 0x0177; w[87] = w[88] = 0x0002 | 2 << 3; w[89] = 0x7dff; w[91] = 0x01ff; w[92] = lcn(s) ? 0x20 : 0;
    for (int c = 0; c < 2; c++) {
        uint16_t *p = w + 96 + 16 * c; static const uint16_t pa[3] = { 0xfe9e, 0x15f0, 0xfa9c };
        p[0] = 0x2048; p[4] = 0x1e40; p[5] = 0x4040;
        for (int k = 0; k < 3; k++) { p[1 + k] = p[6 + k] = p[9 + k] = p[12 + k] = pa[k]; }
        if (lcn(s)) { p[1] = 5447; p[2] = (uint16_t)-658; p[3] = (uint16_t)-175; }
    }
    w[161] = 0x2222; w[162] = 0x4422;
    for (int i = 0; i < 32; i++) { w[169 + i] = i & 1 ? 0x6422 : 0x2222; }
    w[SROM - 1] = 8;
    for (int i = 0; i < SROM * 2; i++) {
        if (i == SROM * 2 - 1) { w[SROM - 1] |= (uint8_t)~crc << 8; break; }
        crc ^= i & 1 ? w[i / 2] >> 8 : w[i / 2] & 0xff;
        for (int k = 0; k < 8; k++) { crc = crc & 1 ? crc >> 1 ^ 0xab : crc >> 1; }
    }
    if (s->otp) { s->srom[23] = 0x1000; }
    memcpy(s->srom + first, w, sizeof(w));
}
static void cores(Brcm *s)
{
    uint32_t *e = s->erom; int rev[] = { lcn(s) ? 36 : 34, lcn(s) ? 24 : 23, lcn(s) ? 17 : 15 }, id[] = { 0x800, 0x812, 0x820 };
    for (int c = 0; c < CORES; c++) {
        *e++ = 0x4bfu << 20 | id[c] << 8 | 1; *e++ = rev[c] << 24 | 1 << 14 | 1 << 9 | 1 << 4 | 1;
        *e++ = 0x3; *e++ = (BUS + 0x1000 * c) | 5;
        if (c == PCIE) { *e++ = 0x08000000 | 3 << 4 | 5; *e++ = 0x08000000; }   /* 128 MB of the machine */
        if (c == D11) { *e++ = 0; }                                             /* (a hole) */
        *e++ = (WRAP + 0x1000 * c) | 0xc0 | 5;
    }
    *e++ = 0x43bu << 20 | 0x367 << 8 | 1; *e++ = 1 << 9 | 1; *e++ = 0x18130000 | 5;                 /* a router of interrupts: not a core */
    *e++ = 0x43bu << 20 | 0xfff << 8 | 1; *e++ = 1 << 19 | 1 << 9 | 1; *e++ = (BUS + 0x3000) | 0x3 << 4 | 5; *e++ = 0x000fd000; *e++ = 0x18103000 | 0x80 | 5;     /* whoever answers for the rest */
    *e = 0xf;
}
static void brcm_reset(DeviceState *d)
{
    Brcm *s = TESTBRCM(d);
    for (int i = 0; i < CORES; i++) { s->ioctl[i] = i != D11; s->reset[i] = i == D11; }
    s->authed = s->assoc = s->keyed = false; s->step = 0; s->on = NULL;
    memset(s->cc, 0, sizeof(s->cc)); memset(s->pcie, 0, sizeof(s->pcie));
    s->mdio[0x1d][1] = 0x4000; s->ind[0x204] = 0x10; s->pcie[0x800 / 4] = 0x2801;
    pci_set_long(s->dev.config + 0x80, BUS); pci_set_long(s->dev.config + 0xac, WRAP); pci_set_long(s->dev.config + 0x94, 0);
    d11_reset(s);
    timer_mod(s->beacons, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 102);
}

static void brcm_realize(PCIDevice *dev, Error **errp)
{
    Brcm *s = TESTBRCM(dev);
    if (s->chip != 4313 && s->chip != 43224) { error_setg(errp, "chip=4313 or 43224"); return; }
    if (s->chip == 4313) { s->chip = 0x4313; }
    if (!lcn(s)) { pci_config_set_device_id(dev->config, 0x4353); pci_set_word(dev->config + PCI_SUBSYSTEM_ID, 0x0093); }
    s->shm = g_malloc0(0x10004); s->scr = g_malloc0(0x1004); s->ihr = g_malloc0(0x1004); s->ucode = g_malloc0(0x10004); s->tbl = g_new0(uint32_t, 0x10000);
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memset(dev->wmask + 0x80, 0xff, 4); memset(dev->wmask + 0xac, 0xff, 4); memset(dev->wmask + 0x94, 0xff, 4);
    dev->config[0x41] = 0x80; dev->wmask[0x41] = 0xff;
    memory_region_init_io(&s->bar, OBJECT(s), &brcm_ops, s, "testbrcm", 0x4000);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar);
    pcie_endpoint_cap_v1_init(dev, 0xd0);
    s->bh = qemu_bh_new(run, s);
    s->beacons = timer_new_ms(QEMU_CLOCK_VIRTUAL, beacon_step, s); s->psm = timer_new_ms(QEMU_CLOCK_VIRTUAL, psm_step, s);
    s->sent_by = timer_new_ns(QEMU_CLOCK_VIRTUAL, run, s); s->here_by = timer_new_ns(QEMU_CLOCK_VIRTUAL, run, s);
    s->noise = timer_new_ms(QEMU_CLOCK_VIRTUAL, noise_step, s); s->eapol = timer_new_ms(QEMU_CLOCK_VIRTUAL, eapol_step, s);
    for (int i = 0; i < 6; i++) { g_queue_init(&s->agg[i]); }
    g_queue_init(&s->out);
    if (!s->ssid) { s->ssid = g_strdup("FreeTNU-BCM"); }
    if (!s->pass) { s->pass = g_strdup("freetnu-wifi"); }
    s->ap[0] = (Ap){ .chan = lcn(s) ? 11 : 36, .wpa = true, .bssid = { 2, 0x14, 0xe4, 0, 0, 0x11 } };
    s->ap[1] = (Ap){ .chan = 6, .bssid = { 2, 0x14, 0xe4, 0, 0, 0x06 } };
    snprintf(s->ap[0].ssid, 33, "%s", s->ssid); snprintf(s->ap[1].ssid, 33, "%.27s-Open", s->ssid);
    pbkdf2(s->pass, s->ap[0].ssid, s->pmk);
    memcpy(s->gtk, "the group's key!", 16);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    cores(s); board(s);
    s->nic = qemu_new_nic(&brcm_net, &s->conf, object_get_typename(OBJECT(dev)), dev->qdev.id, &dev->qdev.mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
}
static const Property brcm_props[] = {
    DEFINE_NIC_PROPERTIES(Brcm, conf),
    DEFINE_PROP_STRING("ssid", Brcm, ssid), DEFINE_PROP_STRING("pass", Brcm, pass),
    DEFINE_PROP_UINT32("chip", Brcm, chip, 4313), DEFINE_PROP_UINT32("otp", Brcm, otp, 0), DEFINE_PROP_UINT32("align", Brcm, align, 0),
    DEFINE_PROP_UINT32("irq", Brcm, irq, 1), DEFINE_PROP_UINT32("loss", Brcm, loss, 0), DEFINE_PROP_UINT32("air", Brcm, air, 0), DEFINE_PROP_UINT32("runts", Brcm, runts, 0), DEFINE_PROP_UINT32("gone", Brcm, gone, 0), DEFINE_PROP_UINT32("log", Brcm, log, 0),
};
static void brcm_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = brcm_realize; k->config_write = brcm_config; k->vendor_id = 0x14e4; k->device_id = 0x4727; k->revision = 1;
    k->subsystem_vendor_id = 0x14e4; k->subsystem_id = 0x0510; k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_legacy_reset(DEVICE_CLASS(c), brcm_reset);
    device_class_set_props(DEVICE_CLASS(c), brcm_props);
}
static const TypeInfo brcm_info = { .name = TYPE_TESTBRCM, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Brcm), .class_init = brcm_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void brcm_register(void) { type_register_static(&brcm_info); }
type_init(brcm_register)
