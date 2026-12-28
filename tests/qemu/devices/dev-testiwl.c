/* testiwl: Intel's BE200 (8086:272b) as far as the driver iwlwifi sees it, with two access points behind it.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No firmware runs here: this answers as it
 * would. There are the registers and the window on the card's own memory, the context information with which the card
 * fetches its firmware, the rings of descriptors (256 bytes, up to 25 pieces), the rings of receive buffers, MSI-X with
 * its causes (or MSI with the table of causes, or INTx), and the commands of the firmware's interface 101.
 *   netdev=      where both access points lead (-netdev user,id=n -device testiwl,netdev=n)
 *   ssid= pass=  a network on channel 36, WPA2 ("FreeTNU-BE", "freetnu-wifi"); the open one is on channel 6: SSID-Open
 *   irq=0        no interrupt ever arrives
 *   vectors=N    so many MSI-X vectors (0: MSI only)
 *   crash=MS     the firmware fails so long after each association; crashes=N: so many times at most
 *   away=MS      the access point is silent for 12 s, so long after the first association; then it has forgotten the card
 *   mute=N       the firmware never answers its Nth command, once
 *   rfkill=1     the switch for the radio is off
 *   swap=N       every Nth frame of a block arrives after the one that follows it
 *   amsdu=N      every Nth frame of a block travels with the one that follows it, in one A-MSDU, sent twice
 *   wide=1       the network on channel 36 is 160 MHz wide
 *   log=1        what the driver says, on stderr; what it does wrong is always told, as "iwl: ERROR"
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/main-loop.h"
#include "qemu/bswap.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/msi.h"
#include "hw/pci/msix.h"
#include "hw/pci/pcie.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "net/checksum.h"
#include "crypto/hash.h"
#include "crypto/hmac.h"
#include "crypto/cipher.h"
#include "crypto/random.h"
#include "qom/object.h"

#define TYPE_TESTIWL "testiwl"
OBJECT_DECLARE_SIMPLE_TYPE(Iwl, TESTIWL)
#define BAR 0x4000
enum { INT = 0x08, INT_MASK = 0x0c, FH_INT = 0x10, RESET = 0x20, GP = 0x24, HW_REV = 0x28, RF_ID = 0x9c, ICT = 0xa0, CTXT = 0x118, IML = 0x120, IML_N = 0x128,
       DOORBELL = 0x130, MEM_RA = 0x40c, MEM_WA = 0x410, MEM_WD = 0x418, MEM_RD = 0x41c, PRPH_WA = 0x444, PRPH_RA = 0x448, PRPH_WD = 0x44c, PRPH_RD = 0x450, WRPTR = 0x460,
       X_FH = 0x2800, X_FH_MASK = 0x2804, X_HW = 0x2808, X_HW_MASK = 0x280c, X_AUTO = 0x2810, X_RX_IVAR = 0x2880, X_IVAR = 0x2890 };
enum { HW_ALIVE = 1 << 0, HW_IML = 1 << 1, HW_RESET_DONE = 1 << 2, HW_SW_ERR = 1 << 5, HW_RF_KILL = 1 << 7 };
#define UMAC 0x300000           /* the second processor's registers begin here */
#define LMAC_ERR 0x2f6ca0       /* where the firmware leaves its last words */
#define UMAC_ERR 0x254ef8
#define NQ 64
#define NSTA 16
#define NRX 16

typedef struct { const char *what; int chan, freq; bool wpa, wide; uint8_t bssid[6]; char ssid[33]; } Ap;
typedef struct { uint8_t *b; int n; } Msg;
typedef struct { bool on; uint64_t tfd, bc; int size; uint16_t rd, wr; uint32_t sta; int tid; unsigned sent; } Txq;
typedef struct { bool on; uint64_t free, used, stts; int size; uint16_t rd, wr, at; GQueue q; } Rxq;
typedef struct { bool on; int chan, band, width; } Phy;
typedef struct { bool on, active; int mac, phy; } Link;
typedef struct { bool on; uint32_t link; uint8_t addr[6]; int type; bool key, tlc; } Sta;

struct Iwl {
    PCIDevice dev;
    MemoryRegion bar;
    NICState *nic;
    NICConf conf;
    char *ssid, *pass;
    uint32_t irq, vectors, crash, crashes, away, mute, rfkill, swap, amsdu, wide, log;
    uint8_t reg[BAR];
    GHashTable *prph;
    QEMUBH *bh;
    QEMUTimer *boot, *scan, *eapol, *fail, *beacon, *prot, *ini, *leave;
    bool gone, filter; int missed;
    Msg *half; int half_q, half_sn;
    int ict;
    bool level;
    /* the firmware */
    enum { S_OFF, S_ROM, S_LOADED, S_RUNS, S_DEAD } st;
    uint32_t errtab[2][40];
    unsigned ncmd, errors, irqs, starts;
    bool muted;
    Txq tx[NQ];
    Rxq rx[NRX];
    uint8_t rss[128];
    bool has_rss, dry;
    int nrx;
    bool mac[4];
    Phy phy[8];
    Link link[4];
    Sta sta[NSTA];
    uint32_t prot_link, prot_conf, prot_tu;
    bool prot_on, prot_asked;
    /* scan */
    uint32_t scan_uid, scan_flags[67];
    uint8_t chans[67];
    int nchans, at, nssid;
    bool scans;
    /* the network */
    Ap ap[2], *on;
    int step, peer;
    bool authed, assoc, keyed, has_gtk, ba, asked;
    int baid, ba_queue, ask_sn;
    uint8_t pmk[32], ptk[48], gtk[16], anonce[32], snonce[32];
    uint64_t replay, pn;
    uint16_t seq, dseq;
    unsigned nrxd;
    Msg *held; int held_q; uint16_t held_sn;
};

#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "iwl: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "iwl: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define R(s, a) (*(uint32_t *)&(s)->reg[a])     /* (this runs on little endian hosts only) */
#define NOW() qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL)

static void firmware_dies(Iwl *s, uint32_t why);

/* ---- interrupts ---- */

/* MSI-X: every cause has a byte that names its vector; a vector that has fired is quiet until the driver says so. */
static void msix_kick(Iwl *s)
{
    uint32_t fh = R(s, X_FH) & ~R(s, X_FH_MASK), hw = R(s, X_HW) & ~R(s, X_HW_MASK);
    for (int v = 0; v < (int)s->vectors; v++) {
        uint32_t f = 0, h = 0;
        if (R(s, X_AUTO) & (1u << v)) { continue; }
        for (int b = 0; b < 16; b++) { if ((fh & (1u << b)) && (s->reg[X_RX_IVAR + b] & 0x3f) == v) { f |= 1u << b; } }
        for (int b = 16; b < 32; b++) { if ((fh & (1u << b)) && (s->reg[X_IVAR + b - 16] & 0x3f) == v) { f |= 1u << b; } }
        for (int b = 0; b < 32; b++) { if ((hw & (1u << b)) && (s->reg[X_IVAR + b + 16] & 0x3f) == v) { h |= 1u << b; } }
        if (!f && !h) { continue; }
        for (int b = 0; b < 16; b++) { if ((f & (1u << b)) && !(s->reg[X_RX_IVAR + b] & 0x80)) { R(s, X_FH) &= ~(1u << b); } }
        R(s, X_AUTO) |= 1u << v;
        s->irqs++;
        if (s->irq) { msix_notify(&s->dev, v); }
    }
}
/* MSI and INTx: one register of causes and its mask; with the table in memory switched on the causes are written there. */
static void int_kick(Iwl *s)
{
    uint32_t c = R(s, INT) & R(s, INT_MASK);
    bool up = c != 0;
    if (up && !s->level) {
        s->irqs++;
        if (R(s, ICT) & 0x80000000) {
            uint8_t e[4];
            stl_le_p(e, (c & 0xff) | (c >> 16 & 0xff00));
            pci_dma_write(&s->dev, ((uint64_t)(R(s, ICT) & 0x7ffffff) << 12) + 4 * s->ict, e, 4);
            s->ict = (s->ict + 1) % 1024;
        }
        if (msi_enabled(&s->dev) && s->irq) { msi_notify(&s->dev, 0); }
    }
    s->level = up;
    if (!msi_enabled(&s->dev)) { pci_set_irq(&s->dev, up && s->irq); }
}
static void raise_fh(Iwl *s, int q)
{
    if (msix_enabled(&s->dev)) { R(s, X_FH) |= 1u << q; msix_kick(s); return; }
    R(s, FH_INT) |= 1u << 16; R(s, INT) |= 1u << 31 | 1 << 3; int_kick(s);
}
static void raise_hw(Iwl *s, uint32_t c)
{
    if (msix_enabled(&s->dev)) {
        for (int b = 0; b < 32; b++) { if ((c & (1u << b)) && !(R(s, X_HW_MASK) & (1u << b)) && !(s->reg[X_IVAR + b + 16] & 0x80)) { ERR(s, "cause %d is enabled, but has no vector", b); } }
        R(s, X_HW) |= c; msix_kick(s); return;
    }
    if (c & HW_SW_ERR) { c = (c & ~HW_SW_ERR) | 1u << 25; }
    R(s, INT) |= c; int_kick(s);
}

/* ---- to the host ---- */

static void msg_free(Msg *m) { g_free(m->b); g_free(m); }
/* Every buffer has a number and an address, and gets one packet. The driver gives buffers to queue 0 only, and to another
   one what came back from it: so a queue that has none takes one of queue 0. */
static void rx_flush(Iwl *s, int q)
{
    Rxq *r = &s->rx[q], *own = r;
    bool any = false;
    if (!r->on) { return; }
    while (!g_queue_is_empty(&r->q)) {
        uint8_t d[16], u[4] = { 0 }; Msg *m;
        Rxq *b = own->rd != own->wr % own->size ? own : &s->rx[0];
        if (b->rd == b->wr % b->size) {
            if (!s->dry) { SAY(s, "queue %d: no buffer is free, %u frames wait; its own %d of %d, those of queue 0 %d of %d", q, g_queue_get_length(&r->q), own->rd, own->wr, b->rd, b->wr); }
            s->dry = true; break;
        }
        s->dry = false;
        pci_dma_read(&s->dev, b->free + 16 * b->rd, d, 16);
        if (!ldq_le_p(d + 8) || !lduw_le_p(d)) { ERR(s, "queue %d: an empty buffer descriptor at %d", (int)(b - s->rx), b->rd); break; }
        m = g_queue_pop_head(&r->q);
        pci_dma_write(&s->dev, ldq_le_p(d + 8), m->b, m->n);
        msg_free(m);
        b->rd = (b->rd + 1) % b->size;
        memcpy(u, d, 2);
        pci_dma_write(&s->dev, r->used + 4 * r->at, u, 4);
        r->at = (r->at + 1) % r->size;
        stw_le_p(u, r->at); pci_dma_write(&s->dev, r->stts, u, 2);
        any = true;
    }
    if (any) { raise_fh(s, q); }
}
static Msg *packet(int q, uint32_t flags, int grp, int cmd, uint16_t seq, const void *b, int n)
{
    Msg *m = g_new(Msg, 1);
    m->n = 8 + n; m->b = g_malloc0(m->n);
    stl_le_p(m->b, (4 + n) | q << 16 | flags); m->b[4] = cmd; m->b[5] = grp; stw_le_p(m->b + 6, seq);
    if (n) { memcpy(m->b + 8, b, n); }
    return m;
}
static void put(Iwl *s, int q, Msg *m)
{
    if (m->n > 4096) { ERR(s, "our own message is too long: %d", m->n); msg_free(m); return; }
    g_queue_push_tail(&s->rx[q].q, m);
    qemu_bh_schedule(s->bh);
}
static void notif(Iwl *s, int grp, int cmd, const void *b, int n) { put(s, 0, packet(0, 0, grp, cmd, 0x8000, b, n)); }

/* ---- the access point ---- */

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
static int ies(Ap *a, uint8_t *p, bool ssid)
{
    uint8_t *q = p;
    static const uint8_t ra[] = { 1, 8, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c }, rg[] = { 1, 8, 0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24, 50, 4, 0x30, 0x48, 0x60, 0x6c };
    static const uint8_t wmm[] = { 221, 24, 0, 0x50, 0xf2, 2, 1, 1, 0, 0, 3, 0xa4, 0, 0, 0x27, 0xa4, 0, 0, 0x42, 0x43, 0x5e, 0, 0x62, 0x32, 0x2f, 0 };
    if (ssid) { *q++ = 0; *q++ = strlen(a->ssid); memcpy(q, a->ssid, strlen(a->ssid)); q += strlen(a->ssid); }
    if (a->freq > 5000) { memcpy(q, ra, sizeof(ra)); q += sizeof(ra); } else { memcpy(q, rg, sizeof(rg)); q += sizeof(rg); }
    *q++ = 3; *q++ = 1; *q++ = a->chan;
    if (a->wpa) { memcpy(q, rsn, sizeof(rsn)); q += sizeof(rsn); }
    *q++ = 45; *q++ = 26; memset(q, 0, 26); q[0] = a->freq > 5000 ? 0x6f : 0x2c; q[1] = 0x01; q[2] = 0x17; q[3] = q[4] = 0xff; q += 26;
    *q++ = 61; *q++ = 22; memset(q, 0, 22); q[0] = a->chan; q[1] = a->freq > 5000 ? 5 : 0; q += 22;
    if (a->freq > 5000) {
        static const uint8_t vht[] = { 191, 12, 0xb2, 0x01, 0x80, 0x33, 0xfa, 0xff, 0, 0, 0xfa, 0xff, 0, 0, 192, 5, 1, 42, 0, 0xfc, 0xff };
        static const uint8_t he[] = { 255, 22, 35, 0, 0, 0, 0, 0, 0, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xfa, 0xff, 0xfa, 0xff, 255, 7, 36, 0, 0, 0, 5, 0xfc, 0xff };
        memcpy(q, vht, sizeof(vht)); if (a->wide) { q[2] |= 4; q[18] = 50; } q += sizeof(vht);
        if (a->wide) { memcpy(q, he, 24); q[1] = 26; q[9] |= 8; memcpy(q + 24, he + 20, 4); memcpy(q + 28, he + 24, 9); q += sizeof(he) + 4; }
        else { memcpy(q, he, sizeof(he)); q += sizeof(he); }
    }
    memcpy(q, wmm, sizeof(wmm)); q += sizeof(wmm);
    return q - p;
}
static int on_link(Iwl *s, Ap *a)
{
    for (int i = 0; i < 4; i++) { if (s->link[i].on && s->link[i].active && s->phy[s->link[i].phy & 7].chan == a->chan) { return i; } }
    return 0;
}
/* What the card puts before each frame: 64 bytes, then the frame as it came, deciphered, with its IV. */
static uint8_t *mpdu(Iwl *s, int q, Ap *a, const uint8_t *hdr, int hn, int bn, Msg **out)
{
    Msg *m = g_new(Msg, 1);
    uint8_t *d;
    m->n = 8 + 64 + hn + bn; m->b = g_malloc0(m->n);
    stl_le_p(m->b, (4 + 64 + hn + bn) | q << 16); m->b[4] = 0xc1; stw_le_p(m->b + 6, 0x8000);
    d = m->b + 8;
    stw_le_p(d, hn + bn); d[3] = hn / 2; d[7] = (a->freq > 5000 ? 0 : 0x40) | on_link(s, a);
    stl_le_p(d + 12, 3); stl_le_p(d + 16, 0x7f000000);
    stl_le_p(d + 36, 1 << 14 | 1 << 8); d[40] = 50; d[41] = 52; d[42] = a->chan;
    stl_le_p(d + 44, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); stq_le_p(d + 48, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL));
    memcpy(d + 64, hdr, hn);
    *out = m;
    return d;
}
static bool hears(Iwl *s, Ap *a)
{
    if (s->scans && s->at < s->nchans && s->chans[s->at] == a->chan) { return true; }
    for (int i = 0; i < 4; i++) { if (s->link[i].on && s->link[i].active && s->phy[s->link[i].phy & 7].on && s->phy[s->link[i].phy & 7].chan == a->chan) { return true; } }
    return false;
}
static void mgmt(Iwl *s, Ap *a, uint8_t fc, const uint8_t *body, int n)
{
    uint8_t f[24] = { fc }, *d; Msg *m;
    if (!hears(s, a)) { ERR(s, "the card is not on channel %d for the answer %02x", a->chan, fc); return; }
    memcpy(f + 4, s->conf.macaddr.a, 6);
    if (fc == 0x80) { memset(f + 4, 0xff, 6); }
    memcpy(f + 10, a->bssid, 6); memcpy(f + 16, a->bssid, 6);
    stw_le_p(f + 22, (s->seq++ & 0xfff) << 4);
    d = mpdu(s, 0, a, f, 24, n, &m);
    memcpy(d + 64 + 24, body, n);
    if (s->peer >= 0 && a == s->on) { stl_le_p(d + 12, ldl_le_p(d + 12) | 4 | s->peer << 24); }
    put(s, 0, m);
}
static void beacon(Iwl *s, Ap *a, uint8_t fc)
{
    uint8_t b[400] = { 0 };
    stq_le_p(b, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); stw_le_p(b + 8, 100); stw_le_p(b + 10, a->wpa ? 0x11 : 0x01);
    mgmt(s, a, fc, b, 12 + ies(a, b + 12, true));
}
static void beacon_step(void *o)
{
    Iwl *s = o;
    if ((!s->assoc && !s->gone) || s->st != S_RUNS) { return; }
    if (s->gone) {                              /* (ten beacons in a second) */
        uint8_t r[20] = { 0 }; int l = s->peer >= 0 ? s->sta[s->peer].link : -1;
        if (l < 0 || !s->link[l].active) { return; }
        s->missed += 10; stl_le_p(r, l); stl_le_p(r + 4, s->missed); stl_le_p(r + 8, s->missed); stl_le_p(r + 12, 0xff); notif(s, 3, 0xf6, r, 20);
    } else if (hears(s, s->on) && !s->filter) { beacon(s, s->on, 0x80); }   /* (if asked, only those are passed on that say something new) */
    timer_mod(s->beacon, NOW() + 1000);
}

static void leave_step(void *o)
{
    Iwl *s = o;
    s->gone = !s->gone; s->missed = 0; SAY(s, "the access point %s", s->gone ? "is gone" : "is there again");
    if (s->gone) { s->authed = s->assoc = s->keyed = s->ba = false; s->step = 0; timer_del(s->eapol); timer_mod(s->leave, NOW() + 12000); }
}

/* An Ethernet frame for the station: to the queue that the hash of its addresses chooses, or to queue 0 (which does what
   is not IP for one receiver). In a block each frame carries its number and up to where all have come. */
static void held_out(Iwl *s) { if (s->held) { put(s, s->held_q, s->held); s->held = NULL; } }
static void half_out(Iwl *s) { if (s->half) { stl_le_p(s->half->b + 24, s->baid << 24 | s->half_sn << 12 | ((s->half_sn + 1) & 0xfff)); put(s, s->half_q, s->half); s->half = NULL; } }
static void rx_data(Iwl *s, const uint8_t *eth, int n, bool enc)
{
    bool mc = eth[0] & 1, ip = !mc && (lduw_be_p(eth + 12) == 0x800 || lduw_be_p(eth + 12) == 0x86dd), ba = s->ba && !mc;
    int hn = mc ? 24 : 26, iv = enc ? 8 : 0, pad = mc ? 0 : 2, bn = iv + pad + 8 + n - 14 + (enc ? 8 : 0), q = 0;
    uint8_t h[26] = { mc ? 0x08 : 0x88, 0x02 | (enc ? 0x40 : 0) }, *d, *p; Msg *m;
    uint16_t sn = mc ? s->seq++ & 0xfff : s->dseq++ & 0xfff; bool second;
    if (!s->assoc) { ERR(s, "data for a station that is not here"); return; }
    if (!hears(s, s->on)) { SAY(s, "the card is on another channel: a frame is lost"); if (!mc) { s->dseq--; } return; }
    if (ip && s->has_rss) {
        uint32_t x = 5381; int l = MIN(n, 54);
        for (int i = 26; i < l && i < 38; i++) { x = x * 33 + eth[i]; }
        q = s->rss[x & 127];
        if (q >= s->nrx) { ERR(s, "frames go to queue %d, which does not exist", q); q = 0; }
    }
    second = s->half && ba && s->half_q == q;
    if (second) { sn = s->half_sn; s->dseq--; s->pn--; h[1] |= 8; } else { half_out(s); }
    memcpy(h + 4, eth, 6); memcpy(h + 10, s->on->bssid, 6); memcpy(h + 16, eth + 6, 6); stw_le_p(h + 22, sn << 4);
    d = mpdu(s, q, s->on, h, hn, bn, &m);
    p = d + 64 + hn;
    if (enc) { s->pn++; p[0] = s->pn; p[1] = s->pn >> 8; p[3] = 0x20 | (mc ? 0x40 : 0); stl_le_p(p + 4, s->pn >> 16); p += 8; d[2] = 0x40; }
    if (pad) { p += 2; d[3] |= 0x20; }
    memcpy(p, "\xaa\xaa\x03\0\0\0", 6); memcpy(p + 6, eth + 12, n - 12);
    stl_le_p(d + 12, 3 | 4 | s->peer << 24 | (enc ? 1 << 3 | 1 << 5 | 1 << 6 | 2 << 8 | 1 << 11 : 0));
    if (s->on->freq > 5000) { stl_le_p(d + 36, 3 << 14 | 4 << 8 | (s->on->wide ? 3 : 2) << 11 | 1 << 5 | 9); }      /* HE 80 MHz, two streams, MCS 9 */
    else { stl_le_p(d + 36, 3 << 14 | 2 << 8 | 1 << 5 | 7); }
    if (!mc && ++s->nrxd % 64 == 0) { SAY(s, "%u frames for the station, this one of %d bytes to queue %d", s->nrxd, n, q); }
    if (!ba) { held_out(s); put(s, q, m); return; }
    if (second) {                               /* (the card takes A-MSDUs apart: the same numbers in all the pieces) */
        uint8_t *a = s->half->b + 8;
        a[3] |= 0x40; a[4] = 1; a[64 + 1] |= 8; stl_le_p(a + 16, s->baid << 24 | sn << 12 | sn); put(s, q, s->half); s->half = NULL;
        d[3] |= 0x40; d[4] = 0x82; stl_le_p(d + 16, s->baid << 24 | sn << 12 | ((sn + 1) & 0xfff)); put(s, q, m); return;
    }
    if (s->held && s->held_q != q) { held_out(s); }
    if (s->held) {                              /* this one first, then the one it has overtaken */
        stl_le_p(d + 16, s->baid << 24 | sn << 12 | s->held_sn); put(s, q, m);
        stl_le_p(s->held->b + 8 + 16, s->baid << 24 | s->held_sn << 12 | ((sn + 1) & 0xfff)); held_out(s);
        return;
    }
    stl_le_p(d + 16, s->baid << 24 | sn << 12 | ((sn + 1) & 0xfff));
    if (s->amsdu && s->nrxd % s->amsdu == 0) { s->half = m; s->half_q = q; s->half_sn = sn; timer_mod(s->ini, NOW() + 2); return; }
    if (s->swap && s->nrxd % s->swap == 0) { s->held = m; s->held_q = q; s->held_sn = sn; timer_mod(s->ini, NOW() + 2); return; }
    put(s, q, m);
}
static void ask_block(Iwl *s)
{
    uint8_t b[9] = { 3, 0, 7 };
    if (s->asked) { return; }
    s->asked = true; s->ask_sn = s->dseq & 0xfff;
    stw_le_p(b + 3, 1 << 1 | 64 << 6); stw_le_p(b + 7, (s->dseq & 0xfff) << 4);
    mgmt(s, s->on, 0xd0, b, 9);
}

/* ---- the four messages of WPA2 ---- */

static void eapol(Iwl *s, uint16_t info, const uint8_t *data, int dn)
{
    SAY(s, "message %d of the handshake", s->step * 2 - 1);
    uint8_t f[400] = { 0 }, *k = f + 14, mic[20];
    memcpy(f, s->conf.macaddr.a, 6); memcpy(f + 6, s->on->bssid, 6); f[12] = 0x88; f[13] = 0x8e;
    k[0] = 2; k[1] = 3; stw_be_p(k + 2, 95 + dn); k[4] = 2; stw_be_p(k + 5, info); stw_be_p(k + 7, 16);
    stq_be_p(k + 9, ++s->replay); memcpy(k + 17, s->anonce, 32); stw_be_p(k + 97, dn);
    if (dn) { memcpy(k + 99, data, dn); }
    if (info & 0x100) { struct iovec v = { k, 99 + dn }; hmac(s->ptk, 16, &v, 1, mic); memcpy(k + 81, mic, 16); }
    rx_data(s, f, 14 + 99 + dn, false);
}
static void eapol_step(void *o)
{
    Iwl *s = o;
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
static void eapol_came(Iwl *s, const uint8_t *k, int n)
{
    uint16_t info = lduw_be_p(k + 5);
    uint8_t c[200], mic[20], mine[16];
    if (n < 99 || n > sizeof(c) || k[1] != 3) { ERR(s, "EAPOL of %d bytes, type %d", n, k[1]); return; }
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
    else if (s->step == 2) { SAY(s, "message 4 is right: the network is open to it"); s->step = 0; s->keyed = true; timer_del(s->eapol); }
}

/* ---- what the station sends ---- */

static void sent_mgmt(Iwl *s, const uint8_t *f, int n)
{
    uint8_t b[400] = { 0 };
    Ap *a = !memcmp(f + 4, s->ap[0].bssid, 6) ? &s->ap[0] : !memcmp(f + 4, s->ap[1].bssid, 6) ? &s->ap[1] : NULL;
    SAY(s, "sends a frame %02x of %d bytes to %s", f[0], n, a ? a->ssid : "nobody we know");
    if (memcmp(f + 10, s->conf.macaddr.a, 6)) { ERR(s, "a frame from another address"); }
    if (!a) { return; }
    if (!hears(s, a)) { ERR(s, "a frame %02x for channel %d, where the card is not", f[0], a->chan); return; }
    if ((f[0] == 0xb0 || f[0] == 0x00) && !s->prot_asked) { ERR(s, "frame %02x without a time in which the card stays on the channel", f[0]); }
    switch (f[0]) {
    case 0xb0:
        s->on = a; s->authed = true; s->assoc = s->keyed = s->has_gtk = s->ba = false; s->step = 0;
        stw_le_p(b + 2, 2); mgmt(s, a, 0xb0, b, 6); break;
    case 0x00: case 0x20:
        if (!s->authed || a != s->on) { ERR(s, "association without authentication"); return; }
        if (a->wpa && !memmem(f, n, rsn, 8)) { ERR(s, "association without RSN"); }
        SAY(s, "asks to join%s%s%s", memmem(f + 28, n - 28, "\xbf\x0c", 2) ? ", VHT" : "", memmem(f + 28, n - 28, "\xff\x1a\x23", 3) || memmem(f + 28, n - 28, "\xff\x16\x23", 3) ? ", HE" : "", memmem(f + 28, n - 28, "\x6c", 1) ? "" : "");
        stw_le_p(b, a->wpa ? 0x11 : 1); stw_le_p(b + 4, 0xc001);
        s->assoc = true; s->dseq = 100; s->nrxd = 0; mgmt(s, a, f[0] + 0x10, b, 6 + ies(a, b + 6, false));
        timer_mod(s->beacon, NOW() + 300); s->asked = false;
        if (a->wpa) { s->step = 1; timer_mod(s->eapol, NOW() + 5); }
        if (s->away) { timer_mod(s->leave, NOW() + s->away); s->away = 0; }
        if (s->crash && s->crashes) { s->crashes--; timer_mod(s->fail, NOW() + s->crash); }
        break;
    case 0xc0: case 0xa0: s->authed = s->assoc = s->keyed = s->ba = false; s->step = 0; timer_del(s->eapol); timer_del(s->fail); break;
    case 0xd0:
        if (f[24] == 3 && f[25] == 1 && f[26] == 7) {
            SAY(s, "answers the block: status %d, %d frames", lduw_le_p(f + 27), lduw_le_p(f + 29) >> 6);
            if (!lduw_le_p(f + 27)) { if (s->baid < 0) { ERR(s, "it agrees to a block of which the card has not been told"); } else { s->ba = true; } }
        } else if (f[24] == 3 && f[25] == 0) { ERR(s, "it asks for a block itself (tid %d); the firmware does that", lduw_le_p(f + 27) >> 2 & 15); }
        break;
    }
}
static void sent_data(Iwl *s, const uint8_t *f, int n, bool noenc, bool sum)
{
    uint8_t b[2400]; int h = f[0] & 0x80 ? 26 : 24;
    if (s->gone) { return; }
    if ((f[0] & 0x0c) != 0x08) { sent_mgmt(s, f, n); return; }
    if (f[0] & 0x40) { return; }                /* (null data: are you there?) */
    if (!s->assoc || memcmp(f + 4, s->on->bssid, 6)) { SAY(s, "data without a network"); return; }
    if (!hears(s, s->on)) { ERR(s, "data on another channel"); return; }
    if ((f[0] & 0x80) && (f[24] & 0x80)) { ERR(s, "an A-MSDU nobody asked for"); return; }
    if (n < h + 8 || memcmp(f + h, "\xaa\xaa\x03", 3)) { ERR(s, "data without LLC (%d bytes, %02x %02x)", n, f[h], f[h + 1]); return; }
    if (n - h - 6 + 12 > sizeof(b)) { ERR(s, "a frame of %d bytes", n); return; }
    memcpy(b, f + 16, 6); memcpy(b + 6, f + 10, 6); memcpy(b + 12, f + h + 6, n - h - 6);
    n = n - h - 6 + 12;
    if (b[12] == 0x88 && b[13] == 0x8e) { eapol_came(s, b + 14, n - 14); return; }
    if (s->on->wpa) {
        if (!s->keyed) { ERR(s, "data before the keys"); return; }
        if (noenc || !(f[1] & 0x40)) { ERR(s, "data in the clear"); return; }
    }
    ask_block(s);
    if (sum) { net_checksum_calculate(b, n, CSUM_ALL); }
    qemu_send_packet(qemu_get_queue(s->nic), b, n);
}
static ssize_t iwl_receive(NetClientState *nc, const uint8_t *b, size_t n)
{
    Iwl *s = qemu_get_nic_opaque(nc);
    if (!s->assoc || s->st != S_RUNS || (s->on->wpa && !(s->keyed && s->peer >= 0 && s->sta[s->peer].key)) || n > 1514 || n < 14) { return n; }
    if (!(b[0] & 1) && memcmp(b, s->conf.macaddr.a, 6)) { return n; }
    if (g_queue_get_length(&s->rx[0].q) > 512 || g_queue_get_length(&s->rx[1].q) > 512) { return n; }
    rx_data(s, b, n, s->on->wpa);
    return n;
}
static NetClientInfo iwl_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = iwl_receive };

/* The pieces of one descriptor in a row. */
static int gather(Iwl *s, uint64_t at, uint8_t *b, int max, int *tbs)
{
    uint8_t t[256]; int n = 0, k;
    pci_dma_read(&s->dev, at, t, 256);
    k = lduw_le_p(t) & 0x1f; *tbs = k;
    if (!k || k > 25) { ERR(s, "a descriptor with %d pieces", k); return -1; }
    for (int i = 0; i < k; i++) {
        int l = lduw_le_p(t + 2 + 10 * i); uint64_t a = ldq_le_p(t + 4 + 10 * i);
        if (!l || !a) { ERR(s, "piece %d of a descriptor is empty (%d bytes)", i, l); return -1; }
        if ((a >> 32) != ((a + l - 1) >> 32)) { ERR(s, "a piece crosses 4 GB"); }
        if (n + l > max) { ERR(s, "%d bytes in one descriptor", n + l); return -1; }
        pci_dma_read(&s->dev, a, b + n, l); n += l;
    }
    return n;
}
static void tx_kick(Iwl *s, int q)
{
    Txq *t = &s->tx[q];
    int first = t->rd, frames = 0, bytes = 0;
    while (t->on && t->rd != t->wr) {
        uint8_t b[4096], e[4]; int tbs, n = gather(s, t->tfd + 256ull * (t->rd & (t->size - 1)), b, sizeof(b), &tbs), h, pad;
        const uint8_t *c = b + 4, *f = b + 32; uint32_t off; uint16_t flags;
        int idx = t->rd++;
        if (n < 32 + 24) { if (n >= 0) { ERR(s, "queue %d: a frame of %d bytes", q, n - 32); } continue; }
        if (b[0] != 0x1c || lduw_le_p(b + 2) != (q << 8 | (idx & 0xff))) { ERR(s, "queue %d, %d: command %02x with number %04x", q, idx, b[0], lduw_le_p(b + 2)); }
        pci_dma_read(&s->dev, t->bc + 2 * (idx & (t->size - 1)), e, 2);
        off = ldl_le_p(c + 4); flags = lduw_le_p(c + 2);
        h = (f[0] & 0x0c) == 8 && (f[0] & 0x80) ? 26 : 24; pad = off & 0x2000 ? 2 : 0;
        if (h == 26 && !pad) { ERR(s, "a header of 26 bytes without padding"); }
        if (n - 32 - pad != lduw_le_p(c)) { ERR(s, "queue %d: it says %d bytes, there are %d", q, lduw_le_p(c), n - 32 - pad); }
        if ((lduw_le_p(e) & 0x3fff) != lduw_le_p(c) || lduw_le_p(e) >> 14 != DIV_ROUND_UP(2 + 10 * tbs, 64) - 1) { ERR(s, "queue %d, %d: the table of lengths says %04x for %d bytes in %d pieces", q, idx, lduw_le_p(e), lduw_le_p(c), tbs); }
        if ((off >> 8 & 0x1f) * 2 != h) { ERR(s, "a header of %d bytes, the command says %d", h, (off >> 8 & 0x1f) * 2); }
        if (!(f[1] & 0x40) != !!(flags & 2)) { ERR(s, "frame %02x %02x, but flags %x", f[0], f[1], flags); }
        if ((f[1] & 0x40) && !(s->peer >= 0 && s->sta[s->peer].key)) { ERR(s, "encrypted, but the card has no key"); }
        memmove(b + 32 + h, b + 32 + h + pad, n - 32 - h - pad); n -= pad;
        frames++; bytes += n - 32; t->sent++;
        sent_data(s, f, n - 32, flags & 2, off & 0x40);
        if (s->st != S_RUNS) { return; }
        if (t->tid > 7 || t->sent < 16 || s->gone) {       /* alone: an answer for each */
            uint8_t r[48] = { 1 };
            stl_le_p(r + 4, 1 << 14 | 1 << 8); stw_le_p(r + 28, lduw_le_p(f + 22)); stw_le_p(r + 30, n - 32);
            r[33] = __builtin_ctz(t->sta) << 4 | (t->tid & 15); stw_le_p(r + 34, lduw_le_p(f)); stw_le_p(r + 36, q); stw_le_p(r + 40, s->gone ? 0x83 : 1); stw_le_p(r + 42, 1); stl_le_p(r + 44, t->rd);
            put(s, 0, packet(0, 0, 0, 0x1c, q << 8 | (idx & 0xff), r, 48)); first = t->rd; frames = 0;
        }
    }
    if (frames) {                               /* in a block: one answer for all */
        uint8_t r[40] = { 0 };
        r[4] = __builtin_ctz(t->sta); stl_le_p(r + 8, bytes); stw_le_p(r + 12, frames); stw_le_p(r + 14, frames); stw_le_p(r + 16, frames);
        stl_le_p(r + 24, 3 << 14 | 4 << 8 | 2 << 11 | 1 << 5 | 9); stw_le_p(r + 28, 1); stw_le_p(r + 32, q); stw_le_p(r + 34, t->rd); r[37] = t->tid;
        if (t->rd != first) { put(s, 0, packet(0, 0, 0, 0xc5, 0x8000, r, 40)); }
    }
}

/* ---- the firmware's commands ---- */

static uint32_t W(const uint8_t *p, int i) { return ldl_le_p(p + 4 * i); }
static void scan_step(void *o)
{
    Iwl *s = o;
    if (!s->scans || s->st != S_RUNS) { return; }
    if (s->at >= 0) {
        for (int i = 0; i < 2; i++) { if (s->ap[i].chan == s->chans[s->at] && !s->gone) { beacon(s, &s->ap[i], 0x80); if (s->nssid) { beacon(s, &s->ap[i], 0x50); } } }
    }
    if (s->at + 1 >= s->nchans) {
        uint8_t r[16] = { 0 };
        s->scans = false; stl_le_p(r, s->scan_uid); r[6] = 1; notif(s, 0, 0x0f, r, 16); SAY(s, "the scan is done");
        return;
    }
    s->at++;
    timer_mod(s->scan, NOW() + 20);
}
static void prot_step(void *o)
{
    Iwl *s = o; uint8_t r[16];
    if (s->st != S_RUNS) { return; }
    stl_le_p(r, s->prot_link); stl_le_p(r + 4, 1); stl_le_p(r + 8, !s->prot_on); stl_le_p(r + 12, s->prot_conf);
    s->prot_on = !s->prot_on; s->prot_asked = s->prot_on; notif(s, 3, 0xfb, r, 16);
    if (s->prot_on) { timer_mod(s->prot, NOW() + s->prot_tu); }
}
static void ini_step(void *o)                   /* what takes the firmware some time after a command */
{
    Iwl *s = o;
    if (s->held || s->half) { held_out(s); half_out(s); qemu_bh_schedule(s->bh); return; }
    if (s->st == S_RUNS) { notif(s, 0, 0x04, NULL, 0); }
}
static void fail_step(void *o)
{
    Iwl *s = o;
    if (s->st != S_RUNS || !s->assoc) { return; }
    firmware_dies(s, 0x1234);
}
static void queue_cfg(Iwl *s, const uint8_t *p, uint8_t *r, int *rn)
{
    uint32_t op = W(p, 0);
    if (op == 0) {
        int q = 1; Txq *t; int n = 8 << W(p, 4);
        while (q < NQ && s->tx[q].on) { q++; }
        if (q == NQ) { ERR(s, "too many queues"); return; }
        t = &s->tx[q]; memset(t, 0, sizeof(*t));
        t->on = true; t->sta = W(p, 1); t->tid = W(p, 2); t->size = n; t->bc = ldq_le_p(p + 20); t->tfd = ldq_le_p(p + 28);
        if (!t->sta || !t->bc || !t->tfd || (t->tfd & 255) || n > 65536) { ERR(s, "queue for stations %x: %d descriptors at %" PRIx64 ", lengths at %" PRIx64, t->sta, n, t->tfd, t->bc); }
        for (int i = 0; i < 32; i++) { if ((t->sta & (1u << i)) && (i >= NSTA || !s->sta[i].on)) { ERR(s, "a queue for station %d, which does not exist", i); } }
        SAY(s, "queue %d for stations %x, tid %d: %d frames", q, t->sta, t->tid, n);
        stw_le_p(r, q); *rn = 8;
    } else if (op == 1) {
        bool any = false;
        for (int q = 1; q < NQ; q++) { if (s->tx[q].on && s->tx[q].sta == W(p, 1) && (uint32_t)s->tx[q].tid == W(p, 2)) { any = true; if (s->tx[q].rd != s->tx[q].wr) { ERR(s, "queue %d goes with frames in it", q); } s->tx[q].on = false; SAY(s, "queue %d goes", q); } }
        if (!any) { ERR(s, "a queue goes that is not there: stations %x tid %d", W(p, 1), W(p, 2)); }
    }
}
static void nvm(uint8_t *r)
{
    r[7] = 1; stl_le_p(r + 8, 0x1f); stl_le_p(r + 12, 3); stl_le_p(r + 16, 3); stl_le_p(r + 20, 1); stl_le_p(r + 24, 110);
    for (int i = 0; i < 51; i++) {
        uint32_t f = i < 13 ? 0x30f : i < 14 ? 0 : i < 18 ? 0xf0b : i < 22 ? 0xf13 : i < 31 ? 0 : i < 43 ? 0xf13 : i < 48 ? 0xf0b : 0;
        stl_le_p(r + 28 + 4 * i, f);
    }
}
static void command(Iwl *s, int grp, int cmd, uint16_t seq, const uint8_t *p, int n)
{
    uint8_t r[600] = { 0 }; int rn = 4, g = grp == 1 ? 0 : grp;
    s->ncmd++;
    SAY(s, "command %02x.%02x, %d bytes", grp, cmd, n);
    if (s->mute && s->ncmd == s->mute && !s->muted) { s->muted = true; SAY(s, "says nothing more"); s->st = S_DEAD; return; }
#define NEED(k) do { if (n != (k)) { ERR(s, "command %02x.%02x has %d bytes instead of %d", grp, cmd, n, (int)(k)); return; } } while (0)
    switch (g << 8 | cmd) {
    case 0x006a: timer_mod(s->ini, NOW() + 20); break;
    case 0x001c: ERR(s, "a frame in the queue of the commands"); break;
    case 0x0008: {
        int id = W(p, 0), op = W(p, 1); Phy *y = &s->phy[id & 7]; NEED(32);
        if (id > 7) { ERR(s, "channel context %d", id); break; }
        if (op == 1 && y->on) { ERR(s, "channel context %d exists already", id); }
        if (op != 1 && !y->on) { ERR(s, "channel context %d does not exist", id); }
        y->on = op != 3; y->chan = W(p, 2); y->band = p[12]; y->width = p[13];
        SAY(s, "context %d %s: channel %d, band %d, width %d, control %d", id, op == 3 ? "goes" : "is", y->chan, y->band, y->width, p[14]); break;
    }
    case 0x000d: {
        const uint8_t *q = p + 616 + lduw_le_p(p + 596); NEED(1940);
        if (s->scans) { ERR(s, "a scan during a scan"); }
        s->scan_uid = W(p, 0); s->nchans = MIN(p[45], 67); s->nssid = 0; s->at = -1; s->scans = true;
        for (int i = 0; i < 20; i++) { if (p[1132 + 34 * i + 1] || p[1132 + 34 * i] == 0) { s->nssid++; } }
        for (int i = 0; i < s->nchans; i++) { s->chans[i] = p[48 + 8 * i + 4]; s->scan_flags[i] = ldl_le_p(p + 48 + 8 * i); }
        if (!s->nchans) { ERR(s, "a scan without channels"); }
        if (lduw_le_p(p + 598) < 24 || q[0] != 0x40 || memcmp(q + 10, s->conf.macaddr.a, 6)) { ERR(s, "the request to send is %02x, %d bytes", q[0], lduw_le_p(p + 598)); }
        SAY(s, "scan %d: %d channels, %d names, dwell %d", s->scan_uid, s->nchans, s->nssid, p[12]);
        timer_mod(s->scan, NOW() + 5); break;
    }
    case 0x000e:
        if (s->scans) { uint8_t c[16] = { 0 }; s->scans = false; timer_del(s->scan); stl_le_p(c, s->scan_uid); c[6] = 2; notif(s, 0, 0x0f, c, 16); }
        else { stl_le_p(r, 2); }
        break;
    case 0x001e: {
        NEED(8); rn = 132; stw_le_p(r, W(p, 0)); int k = 0;
        for (int q = 1; q < NQ && k < 16; q++) {
            Txq *t = &s->tx[q];
            if (t->on && (t->sta & (1u << (W(p, 0) & 31))) && (lduw_le_p(p + 4) & (1 << (t->tid & 15)))) { stw_le_p(r + 4 + 8 * k, t->tid); stw_le_p(r + 6 + 8 * k, q); stw_le_p(r + 8 + 8 * k, t->rd); stw_le_p(r + 10 + 8 * k, t->rd); k++; }
        }
        stw_le_p(r + 2, k); break;
    }
    case 0x00b3: NEED(176); memcpy(s->rss, p + 48, 128); s->has_rss = W(p, 0) & 1; break;
    case 0x00c8: NEED(28); rn = 24 + 440; stw_le_p(r + 4, lduw_le_p(p) == 0x5a5a ? 0x4954 : lduw_le_p(p)); stl_le_p(r + 8, 0x18); r[16] = p[2]; stl_le_p(r + 20, 110); { uint8_t v[468] = { 0 }; nvm(v); memcpy(r + 24, v + 28, 440); } break;
    case 0x00d2: NEED(60); s->filter = W(p, 6); SAY(s, "beacons: %s", s->filter ? "only new ones" : "all"); break;
    case 0x0200: rn = 260; stl_le_p(r + 32, 1); break;
    case 0x020f: { uint8_t v[444] = { 0 }; stl_le_p(v, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); if (W(p, 0) & 1) { notif(s, 0x10, 0, v, 444); } notif(s, 2, 0xfd, NULL, 0); break; }
    case 0x0308: {
        int id = W(p, 0), op = W(p, 1); NEED(52);
        if (id > 3) { ERR(s, "interface %d", id); break; }
        if ((op == 1) == s->mac[id]) { ERR(s, "interface %d: action %d, but it %s", id, op, s->mac[id] ? "exists" : "does not exist"); }
        if (op == 3) { for (int i = 0; i < 4; i++) { if (s->link[i].on && s->link[i].mac == id) { ERR(s, "interface %d goes before its link", id); } } }
        s->mac[id] = op != 3; SAY(s, "interface %d: action %d, type %d, associated %d, aid %x, generations %d%d%d%d", id, op, W(p, 2), W(p, 9), lduw_le_p(p + 40), p[24], p[25], p[26], p[27]); break;
    }
    case 0x0309: {
        int op = W(p, 0), id = W(p, 1); Link *l = &s->link[id & 3]; uint32_t m = W(p, 6); NEED(208);
        if (id > 3) { ERR(s, "link %d", id); break; }
        if ((op == 1) == l->on) { ERR(s, "link %d: action %d, but it %s", id, op, l->on ? "exists" : "does not exist"); }
        if (op == 1) { l->mac = W(p, 2); l->phy = -1; l->active = false; if (l->mac > 3 || !s->mac[l->mac]) { ERR(s, "a link of interface %d, which does not exist", l->mac); } }
        if (op == 3) { if (l->active) { ERR(s, "link %d goes while it is active", id); } for (int i = 0; i < NSTA; i++) { if (s->sta[i].on && s->sta[i].link == (uint32_t)id) { ERR(s, "link %d goes before station %d", id, i); } } }
        l->on = op != 3;
        if (op == 2) {
            l->phy = W(p, 3);
            if (m & 1) { l->active = W(p, 7); }
            if (l->active && (l->phy < 0 || l->phy > 7 || !s->phy[l->phy].on)) { ERR(s, "link %d is active on channel context %d, which does not exist", id, l->phy); }
        }
        SAY(s, "link %d: action %d, context %d, active %d, changes %x, beacons every %d", id, op, l->phy, l->active, m, W(p, 34)); break;
    }
    case 0x030a: {
        int id = W(p, 0); Sta *t = &s->sta[id & 15]; NEED(104);
        if (id >= NSTA) { ERR(s, "station %d", id); break; }
        if (!t->on) { memset(t, 0, sizeof(*t)); }
        t->on = true; t->link = W(p, 1); memcpy(t->addr, p + 16, 6); t->type = W(p, 6);
        if (t->link > 3 || !s->link[t->link].on) { ERR(s, "station %d at link %d, which does not exist", id, t->link); }
        if (t->type == 0 && (!memcmp(t->addr, s->ap[0].bssid, 6) || !memcmp(t->addr, s->ap[1].bssid, 6))) { s->peer = id; }
        SAY(s, "station %d: type %d, link %d, aid %x, mfp %d, mimo %d, blocks %d", id, t->type, t->link, W(p, 7), W(p, 9), W(p, 10), W(p, 15)); break;
    }
    case 0x030c: {
        int id = W(p, 0); NEED(4);
        if (id >= NSTA || !s->sta[id].on) { ERR(s, "station %d goes, which does not exist", id); break; }
        for (int q = 1; q < NQ; q++) { if (s->tx[q].on && s->tx[q].sta == 1u << id) { ERR(s, "station %d goes before its queue %d", id, q); } }
        if (id == s->peer && s->baid >= 0) { ERR(s, "station %d goes before its block", id); }
        s->sta[id].on = false; if (id == s->peer) { s->peer = -1; } SAY(s, "station %d goes", id); break;
    }
    case 0x0305: {
        int op = W(p, 1); NEED(24);
        if (op == 1) { s->prot_link = W(p, 0); s->prot_conf = W(p, 2); s->prot_tu = W(p, 3); s->prot_on = false; s->prot_asked = true; if (s->prot_link > 3 || !s->link[s->prot_link].active) { ERR(s, "time for link %d, which is not active", s->prot_link); } timer_mod(s->prot, NOW() + 3); }
        else { timer_del(s->prot); s->prot_on = s->prot_asked = false; }
        SAY(s, "time on the channel: action %d, %d TU", op, W(p, 3)); break;
    }
    case 0x050d:
        for (int i = 0; i < p[0]; i++) {
            const uint8_t *d = p + 4 + 32 * i; int q = d[0]; Rxq *t = &s->rx[q & 15];
            if (n < 4 + 32 * (i + 1) || !q || q >= NRX) { ERR(s, "receive queue %d of %d in %d bytes", q, p[0], n); break; }
            t->on = true; t->stts = ldq_le_p(d + 4); t->free = ldq_le_p(d + 12); t->used = ldq_le_p(d + 20); t->size = s->rx[0].size; t->rd = t->at = 0; s->nrx = MAX(s->nrx, q + 1);
            if (!t->stts || !t->free || !t->used) { ERR(s, "receive queue %d without memory", q); }
            SAY(s, "receive queue %d: %d buffers, the driver is at %d", q, t->size, t->wr);
        }
        break;
    case 0x0502: {
        uint32_t m = W(p, 1), k = W(p, 2);
        if (n != 12 + ROUND_UP(k, 4) && n != 12 + k) { ERR(s, "a word for the queues of %d bytes, %d in the command", k, n); }
        for (int q = 0; q < s->nrx; q++) { if (m & (1u << q)) { g_autofree uint8_t *v = g_malloc0(4 + k); stl_le_p(v, k); memcpy(v + 4, p + 12, k); put(s, q, packet(q, 0, 5, 0xff, 0x8000, v, 4 + k)); } }
        break;
    }
    case 0x050f: {
        uint8_t u[20] = { 0 }; int id = W(p, 0); NEED(40);
        if (id >= NSTA || !s->sta[id].on) { ERR(s, "rates for station %d, which does not exist", id); break; }
        s->sta[id].tlc = true; SAY(s, "station %d: width %d, mode %d, chains %x, flags %x, MPDU up to %d", id, p[4], p[5], p[6], lduw_le_p(p + 8), lduw_le_p(p + 36));
        stl_le_p(u, id); stl_le_p(u + 4, 1); stl_le_p(u + 8, p[5] >= 3 ? 3 << 14 | 4 << 8 | MIN(p[4], 3) << 11 | 1 << 5 | 9 : 1 << 14 | 1 << 8 | 3); notif(s, 5, 0xf7, u, 20); break;
    }
    case 0x0516:
        if (W(p, 0) == 0) { NEED(16); s->baid = 5; stl_le_p(r, 5); s->ba_queue = 0; SAY(s, "block 5: stations %x, tid %d, from %d, %d frames", W(p, 1), W(p, 2), lduw_le_p(p + 12), lduw_le_p(p + 14)); if (lduw_le_p(p + 12) != s->ask_sn) { ERR(s, "the block begins at %d instead of %d", lduw_le_p(p + 12), s->ask_sn); } }
        else { SAY(s, "the block goes"); s->ba = false; s->baid = -1; }
        break;
    case 0x0517: queue_cfg(s, p, r, &rn); break;
    case 0x0518: {
        uint32_t op = W(p, 0), m = W(p, 1), id = W(p, 2), fl = W(p, 3); NEED(80);
        if (s->peer < 0 || !(m & (1u << s->peer))) { ERR(s, "a key for stations %x, the network is %d", m, s->peer); break; }
        if (op == 1) {
            bool group = fl & 0x40;
            if ((fl & 7) != 2) { ERR(s, "a key of kind %d", fl & 7); }
            if (memcmp(p + 16, group ? s->gtk : s->ptk + 32, 16)) { ERR(s, "the wrong key %d", id); }
            if (group) { s->has_gtk = true; } else { s->sta[s->peer].key = true; }
        } else if (op == 3) { if (fl & 0x40) { s->has_gtk = false; } else { s->sta[s->peer].key = false; } }
        SAY(s, "key %d: action %d, stations %x, flags %x", id, op, m, fl); break;
    }
    case 0x0c02: rn = 468; nvm(r); break;
    default: break;
    }
    put(s, 0, packet(0, 0, grp, cmd, seq, r, rn));
}
static void cmd_kick(Iwl *s)
{
    Txq *t = &s->tx[0];
    while (t->on && s->st == S_RUNS && t->rd != t->wr) {
        static uint8_t b[25 * 65536]; int tbs, n = gather(s, t->tfd + 256ull * (t->rd & (t->size - 1)), b, sizeof(b), &tbs), idx = t->rd;
        t->rd++;
        if (n < 0) { continue; }
        if (n < 8 || lduw_le_p(b + 2) != (idx & 0xff)) { ERR(s, "command %d has number %04x, %d bytes", idx, lduw_le_p(b + 2), n); continue; }
        if (b[1] == 0) { command(s, 0, b[0], lduw_le_p(b + 2), b + 4, n - 4); continue; }
        if (lduw_le_p(b + 4) != n - 8) { ERR(s, "command %02x.%02x says %d bytes, there are %d", b[1], b[0], lduw_le_p(b + 4), n - 8); }
        command(s, b[1], b[0], lduw_le_p(b + 2), b + 8, n - 8);
    }
}
static void kick(void *o)
{
    Iwl *s = o;
    if (s->st == S_RUNS) { cmd_kick(s); }
    for (int q = 1; q < NQ && s->st == S_RUNS; q++) { if (s->tx[q].on && s->tx[q].rd != s->tx[q].wr) { tx_kick(s, q); } }
    for (int q = 0; q < NRX && s->st >= S_LOADED; q++) { rx_flush(s, q); }
}

/* ---- start and end of the firmware ---- */

static void forget(Iwl *s)
{
    for (int q = 0; q < NRX; q++) { while (!g_queue_is_empty(&s->rx[q].q)) { msg_free(g_queue_pop_head(&s->rx[q].q)); } s->rx[q].on = false; }
    if (s->held) { msg_free(s->held); s->held = NULL; }
    if (s->half) { msg_free(s->half); s->half = NULL; }
    memset(s->tx, 0, sizeof(s->tx)); memset(s->mac, 0, sizeof(s->mac)); memset(s->phy, 0, sizeof(s->phy)); memset(s->link, 0, sizeof(s->link)); memset(s->sta, 0, sizeof(s->sta));
    s->nrx = 1; s->filter = s->has_rss = s->scans = s->prot_on = s->prot_asked = s->authed = s->assoc = s->keyed = s->has_gtk = s->ba = false; s->peer = s->baid = -1; s->step = 0;
    timer_del(s->scan); timer_del(s->prot); timer_del(s->ini); timer_del(s->eapol); timer_del(s->fail); timer_del(s->beacon);
}
static void firmware_dies(Iwl *s, uint32_t why)
{
    fprintf(stderr, "iwl: the firmware fails (%x)\n", why);
    s->st = S_DEAD;
    for (int i = 0; i < 2; i++) { s->errtab[i][0] = 1; s->errtab[i][1] = why; s->errtab[i][2] = 0x111; }
    raise_hw(s, HW_SW_ERR);
}
static void reset(Iwl *s)
{
    SAY(s, "reset");
    s->st = S_OFF; timer_del(s->boot); forget(s);
    R(s, INT) = R(s, INT_MASK) = R(s, FH_INT) = R(s, ICT) = R(s, X_FH) = R(s, X_HW) = R(s, X_AUTO) = 0; R(s, X_FH_MASK) = R(s, X_HW_MASK) = ~0u;
    memset(s->reg + X_RX_IVAR, 0, 16 + 48); s->ict = 0; s->level = false;
    g_hash_table_remove_all(s->prph); memset(s->errtab, 0, sizeof(s->errtab));
    for (int i = 0; i < NRX; i++) { s->rx[i].wr = 0; }
    if (!msi_enabled(&s->dev) && !msix_enabled(&s->dev)) { pci_set_irq(&s->dev, 0); }
}
static void boot_step(void *o)
{
    Iwl *s = o;
    uint8_t c[0x68], p[0x67c], a[16]; Txq *t = &s->tx[0]; Rxq *r = &s->rx[0]; int um = 0, lm = 0;
    if (s->st == S_LOADED) {                    /* it runs: its first words */
        uint8_t m[144] = { 0 };
        s->st = S_RUNS;
        stw_le_p(m, 0xcafe);
        for (int i = 0; i < 2; i++) { stl_le_p(m + 4 + 48 * i, 101); stl_le_p(m + 4 + 48 * i + 16, LMAC_ERR); }
        stl_le_p(m + 100, 101); stl_le_p(m + 108, UMAC_ERR); stl_le_p(m + 116, 0x51120); stl_le_p(m + 120, 0);
        notif(s, 0, 0x01, m, 144); return;
    }
    if (s->st != S_ROM) { return; }
    s->starts++;
    pci_dma_read(&s->dev, ldq_le_p(s->reg + CTXT), c, sizeof(c));
    pci_dma_read(&s->dev, ldq_le_p(s->reg + IML), a, 16);
    if (!ldq_le_p(s->reg + CTXT) || !R(s, IML_N) || !ldq_le_p(a)) { ERR(s, "start without context information or loader (%u bytes)", R(s, IML_N)); return; }
    if (ldl_le_p(c + 0x60) != sizeof(p) || !ldq_le_p(c + 0x58)) { ERR(s, "the scratch area has %u bytes instead of %zu", ldl_le_p(c + 0x60), sizeof(p)); return; }
    pci_dma_read(&s->dev, ldq_le_p(c + 0x58), p, sizeof(p));
    if ((ldl_le_p(p + 8) & 0xf0000) != 0xf0000 || lduw_le_p(p) != (R(s, HW_REV) & 0xffff)) { ERR(s, "flags %08x for the card %04x", ldl_le_p(p + 8), lduw_le_p(p)); }
    for (int i = 0; i < 64; i++) {
        for (int k = 0; k < 2; k++) {
            uint64_t at = ldq_le_p(p + 0x7c + 512 * k + 8 * i);
            if (!at) { continue; }
            pci_dma_read(&s->dev, at, a, 16); (*(k ? &lm : &um))++;
        }
    }
    if (!um || !lm) { ERR(s, "firmware with %d and %d parts", um, lm); return; }
    t->on = true; t->tfd = ldq_le_p(c + 0x34); t->size = 8 << lduw_le_p(c + 0x44);
    r->on = true; r->free = ldq_le_p(p + 0x30); r->used = ldq_le_p(c + 0x3c); r->stts = ldq_le_p(c + 0x10); r->size = 1 << lduw_le_p(c + 0x46); r->rd = r->at = 0;
    if (!t->tfd || !r->free || !r->used || !r->stts || r->size < 64 || r->size > 4096) { ERR(s, "rings: %" PRIx64 " %" PRIx64 " %" PRIx64 " %" PRIx64 ", %d buffers", t->tfd, r->free, r->used, r->stts, r->size); return; }
    SAY(s, "the firmware is loaded: %d and %d parts, %d commands, %d buffers", um, lm, t->size, r->size);
    s->st = S_LOADED;
    raise_hw(s, HW_ALIVE);
    timer_mod(s->boot, NOW() + 15);
}

/* ---- registers ---- */

static uint32_t *prph(Iwl *s, uint32_t a)
{
    uint32_t *v = g_hash_table_lookup(s->prph, GUINT_TO_POINTER(a));
    if (!v) { v = g_new0(uint32_t, 1); g_hash_table_insert(s->prph, GUINT_TO_POINTER(a), v); }
    return v;
}
static uint32_t prph_read(Iwl *s, uint32_t a)
{
    if (!(R(s, GP) & 1u << 21)) { ERR(s, "register %06x inside the card is read without asking for it", a); }
    switch (a) {
    case 0xa07824: case 0xa07824 + UMAC: return 1u << 31;
    case 0xa2b800: return 0x910;
    case 0xa200b0: return 2u << 24 | 0x910;
    }
    return *prph(s, a);
}
static void prph_write(Iwl *s, uint32_t a, uint32_t v)
{
    if (!(R(s, GP) & 1u << 21)) { ERR(s, "register %06x inside the card is written without asking for it", a); }
    *prph(s, a) = v;
    if (a == 0xa05c04 + UMAC && (v & 1u << 20) && s->st == S_RUNS) {
        uint8_t c[0x68], p[0x20], z[4] = { 0 };
        pci_dma_read(&s->dev, ldq_le_p(s->reg + CTXT), c, sizeof(c)); pci_dma_read(&s->dev, ldq_le_p(c + 0x58), p, sizeof(p));
        if (!ldq_le_p(p + 0x10) || !ldl_le_p(p + 0x18)) { ERR(s, "the regulatory data is announced, but there is none"); }
        SAY(s, "regulatory data: %u bytes", ldl_le_p(p + 0x18));
        notif(s, 0x0c, 0xfe, z, 4);
    }
    if (a == 0xa05c10 + UMAC && (v & 1u << 24) && s->st >= S_RUNS) { firmware_dies(s, 0x71); }
}
static uint32_t mem_read(Iwl *s, uint32_t a)
{
    if (!(R(s, GP) & 1u << 21)) { ERR(s, "memory %06x of the card is read without asking for it", a); }
    if (a >= LMAC_ERR && a < LMAC_ERR + 160) { return s->errtab[0][(a - LMAC_ERR) / 4]; }
    if (a >= UMAC_ERR && a < UMAC_ERR + 160) { return s->errtab[1][(a - UMAC_ERR) / 4]; }
    return 0;
}
static uint64_t iwl_read(void *o, hwaddr at, unsigned size)
{
    Iwl *s = o; uint32_t v;
    if (at == GP) {
        v = R(s, GP) & ~(1u << 20 | 1u << 28 | 1u << 27);
        return v | (v & (1u << 6 | 1u << 21) ? 1u << 20 : 0) | (v & 1u << 29 ? 1u << 28 : 0) | (s->rfkill ? 0 : 1u << 27);
    }
    if (at == PRPH_RD) { return prph_read(s, R(s, PRPH_RA) & 0xffffff); }
    if (at == MEM_RD) { v = mem_read(s, R(s, MEM_RA)); R(s, MEM_RA) += 4; return v; }
    v = 0; memcpy(&v, s->reg + at, size);
    return v;
}
static void iwl_write(void *o, hwaddr at, uint64_t v, unsigned size)
{
    Iwl *s = o;
    switch (at) {
    case INT: R(s, INT) &= ~v; int_kick(s); return;
    case FH_INT: R(s, FH_INT) &= ~v; return;
    case INT_MASK: R(s, INT_MASK) = v; int_kick(s); return;
    case RESET: if (v & 0x80) { reset(s); } if ((v & 2) && s->st >= S_RUNS) { firmware_dies(s, 0x72); } return;
    case GP:
        if (v & 1u << 31) { reset(s); R(s, GP) = 0; return; }
        if ((v & 1u << 7) && !(R(s, GP) & 1u << 7)) { s->st = S_ROM; timer_mod(s->boot, NOW() + 20); }
        R(s, GP) = v; return;
    case DOORBELL:
        if ((v & 3) == 1) { if (s->st >= S_LOADED) { firmware_dies(s, 0x71); } return; }
        if (v & 3) { SAY(s, "stops as asked"); if (s->st == S_RUNS || s->st == S_LOADED) { forget(s); s->st = S_DEAD; raise_hw(s, HW_RESET_DONE); } }
        return;
    case ICT: s->ict = 0; break;
    case 0x30: case 0x34: case 0x38: case 0x3c: return;     /* (the address, which cannot be written) */
    case PRPH_WD: prph_write(s, R(s, PRPH_WA) & 0xffffff, v); return;
    case MEM_WD: R(s, MEM_WA) += 4; return;
    case WRPTR: {
        uint32_t q = v >> 16; uint16_t w = v;
        if (q >= 512) { if (q - 512 >= NRX) { ERR(s, "receive queue %d", q - 512); return; } if (w & 7) { ERR(s, "receive queue %d: %d is no multiple of 8", q - 512, w); } s->rx[q - 512].wr = w; }
        else if (q >= NQ || !s->tx[q].on) { if (s->st == S_RUNS) { ERR(s, "queue %d is told of %d frames, but does not exist", q, w); } return; }
        else { if ((uint16_t)(w - s->tx[q].rd) > s->tx[q].size) { ERR(s, "queue %d: from %d to %d, but it has %d", q, s->tx[q].rd, w, s->tx[q].size); return; } s->tx[q].wr = w; }
        qemu_bh_schedule(s->bh); return;
    }
    case X_FH: R(s, X_FH) &= ~v; return;
    case X_HW: R(s, X_HW) &= ~v; return;
    case X_FH_MASK: case X_HW_MASK: R(s, at) = v; msix_kick(s); return;
    case X_AUTO: R(s, X_AUTO) &= ~v; msix_kick(s); return;
    }
    if (at + size <= BAR) { memcpy(s->reg + at, &v, size); }
}
static const MemoryRegionOps iwl_ops = { .read = iwl_read, .write = iwl_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 1, .max_access_size = 4 }, .impl = { .min_access_size = 1, .max_access_size = 4 } };

static void iwl_realize(PCIDevice *dev, Error **errp)
{
    Iwl *s = TESTIWL(dev); const uint8_t *m;
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init_io(&s->bar, OBJECT(s), &iwl_ops, s, "testiwl", BAR);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar);
    if (msi_init(dev, 0xd0, 1, true, false, errp)) { return; }
    pcie_endpoint_cap_init(dev, 0x40); pcie_cap_flr_init(dev);
    if (s->vectors) {
        if (msix_init(dev, s->vectors, &s->bar, 0, 0x2000, &s->bar, 0, 0x3000, 0x80, errp)) { return; }
        for (int i = 0; i < (int)s->vectors; i++) { msix_vector_use(dev, i); }
    }
    s->bh = qemu_bh_new(kick, s); s->prph = g_hash_table_new_full(NULL, NULL, NULL, g_free);
    s->boot = timer_new_ms(QEMU_CLOCK_VIRTUAL, boot_step, s); s->scan = timer_new_ms(QEMU_CLOCK_VIRTUAL, scan_step, s);
    s->eapol = timer_new_ms(QEMU_CLOCK_VIRTUAL, eapol_step, s); s->fail = timer_new_ms(QEMU_CLOCK_VIRTUAL, fail_step, s);
    s->beacon = timer_new_ms(QEMU_CLOCK_VIRTUAL, beacon_step, s); s->leave = timer_new_ms(QEMU_CLOCK_VIRTUAL, leave_step, s); s->prot = timer_new_ms(QEMU_CLOCK_VIRTUAL, prot_step, s);
    s->ini = timer_new_ms(QEMU_CLOCK_VIRTUAL, ini_step, s);
    for (int i = 0; i < NRX; i++) { g_queue_init(&s->rx[i].q); }
    if (!s->ssid) { s->ssid = g_strdup("FreeTNU-BE"); }
    if (!s->pass) { s->pass = g_strdup("freetnu-wifi"); }
    s->ap[0] = (Ap){ .chan = 36, .freq = 5180, .wpa = true, .wide = s->wide, .bssid = { 2, 0x51, 0xbe, 0, 0, 0x36 } };
    s->ap[1] = (Ap){ .chan = 6, .freq = 2437, .bssid = { 2, 0x51, 0xbe, 0, 0, 0x06 } };
    snprintf(s->ap[0].ssid, 33, "%s", s->ssid); snprintf(s->ap[1].ssid, 33, "%.27s-Open", s->ssid);
    pbkdf2(s->pass, s->ap[0].ssid, s->pmk);
    memcpy(s->gtk, "the group's key!", 16);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    s->nic = qemu_new_nic(&iwl_net, &s->conf, object_get_typename(OBJECT(dev)), dev->qdev.id, &dev->qdev.mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
    reset(s);
    R(s, HW_REV) = 0x47 << 4 | 2; R(s, RF_ID) = 0x112200;
    m = s->conf.macaddr.a;
    R(s, 0x30) = m[0] << 24 | m[1] << 16 | m[2] << 8 | m[3]; R(s, 0x34) = m[4] << 8 | m[5];
}
/* A reset by way of the configuration, of this function only. */
static void iwl_config(PCIDevice *dev, uint32_t at, uint32_t v, int n) { pci_default_write_config(dev, at, v, n); pcie_cap_flr_write_config(dev, at, v, n); }
static void iwl_reset(DeviceState *d) { Iwl *s = TESTIWL(d); if (s->st != S_OFF) { SAY(s, "reset by the bus"); } reset(s); }
static const Property iwl_props[] = {
    DEFINE_NIC_PROPERTIES(Iwl, conf),
    DEFINE_PROP_STRING("ssid", Iwl, ssid), DEFINE_PROP_STRING("pass", Iwl, pass),
    DEFINE_PROP_UINT32("irq", Iwl, irq, 1), DEFINE_PROP_UINT32("vectors", Iwl, vectors, 16),
    DEFINE_PROP_UINT32("crash", Iwl, crash, 0), DEFINE_PROP_UINT32("crashes", Iwl, crashes, ~0u), DEFINE_PROP_UINT32("away", Iwl, away, 0), DEFINE_PROP_UINT32("mute", Iwl, mute, 0), DEFINE_PROP_UINT32("rfkill", Iwl, rfkill, 0),
    DEFINE_PROP_UINT32("swap", Iwl, swap, 0), DEFINE_PROP_UINT32("amsdu", Iwl, amsdu, 0), DEFINE_PROP_UINT32("wide", Iwl, wide, 0), DEFINE_PROP_UINT32("log", Iwl, log, 0),
};
static void iwl_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = iwl_realize; k->config_write = iwl_config; k->vendor_id = 0x8086; k->device_id = 0x272b; k->revision = 0x1a;
    k->subsystem_vendor_id = 0x8086; k->subsystem_id = 0x00f4; k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_props(DEVICE_CLASS(c), iwl_props); device_class_set_legacy_reset(DEVICE_CLASS(c), iwl_reset);
}
static const TypeInfo iwl_info = { .name = TYPE_TESTIWL, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Iwl), .class_init = iwl_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void iwl_register(void) { type_register_static(&iwl_info); }
type_init(iwl_register)
