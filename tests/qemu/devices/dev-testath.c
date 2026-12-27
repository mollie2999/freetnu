/* testath: Qualcomm's QCA6174 (168c:003e) as far as the driver ath10k sees it, with two access points behind it.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No firmware runs here: this answers as it
 * would. There are the copy engines (rings, completions, MSI or INTx), the window on the card's memory, the loader
 * (BMI), HTC with its credits, WMI in its TLV form, HTT with the ring of buffers for what is received.
 *   netdev=      where both access points lead (-netdev user,id=n -device testath,netdev=n)
 *   ssid= pass=  a network on channel 36, WPA2 ("FreeTNU-QCA", "freetnu-wifi"); the open one is on channel 6: SSID-Open
 *   msi=0        no message ever arrives
 *   crash=MS     the firmware fails so long after each association
 *   log=1        what the driver says, on stderr; what it does wrong is always told, as "ath: ERROR"
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/main-loop.h"
#include "qemu/bswap.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/msi.h"
#include "hw/pci/pcie.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "net/checksum.h"
#include "crypto/hash.h"
#include "crypto/hmac.h"
#include "crypto/cipher.h"
#include "crypto/random.h"
#include "qom/object.h"
#include <zlib.h>

#define TYPE_TESTATH "testath"
OBJECT_DECLARE_SIMPLE_TYPE(Ath, TESTATH)
#define BAR (2 << 20)
#define NCE 8
#define CE(i) (0x34400 + 0x400 * (i))
enum { SR_BASE = 0, SR_SIZE = 4, DR_BASE = 8, DR_SIZE = 12, HOST_IE = 0x2c, HOST_IS = 0x30, SR_WR = 0x3c, DR_WR = 0x40, SRRI = 0x44, DRRI = 0x48 };
#define FW_IND 0x3a028
#define CORE_CTRL 0x3a000
#define INTR_EN 0x3a008
#define INTR_CAUSE 0x3a00c
#define LOCAL 0x80000
#define HI 0x800                /* the host interest area is at 0x400800 of the card */
#define PIPES 0x10000
#define SVCS 0x10400
#define STATE 0x10800
#define BOARD 0x11000

typedef struct { const char *what; int chan, freq; bool wpa; uint8_t bssid[6]; char ssid[33]; } Ap;
typedef struct { uint8_t *b; int n; } Msg;

struct Ath {
    PCIDevice dev;
    MemoryRegion bar;
    NICState *nic;
    NICConf conf;
    char *ssid, *pass;
    uint32_t msi, crash, log;
    uint32_t *reg;
    uint8_t *ram;
    QEMUBH *bh;
    QEMUTimer *boot, *scan, *eapol, *fail;
    GQueue out[NCE];
    bool awake, wanted_msi;
    /* the loader and the firmware */
    enum { S_ROM, S_BMI, S_BOOT, S_RUNS, S_DEAD } st;
    uint32_t lz_at, lz_n, lz_crc;
    int eid_htt, eid_wmi, eids;
    /* scan */
    uint32_t scan_id, scan_req, scan_vdev, chans[64];
    int nchans, at;
    bool scans;
    /* the network */
    Ap ap[2], *on;
    int vdev, peer, step;
    bool up, authed, assoc, keyed, has_key, has_gtk;
    uint8_t pmk[32], ptk[48], gtk[16], anonce[32], snonce[32];
    uint64_t replay, pn;
    uint16_t seq;
    /* the ring of buffers */
    uint32_t ring, ring_idx, ring_len, ring_at, buf;
    uint16_t off[10];
    GQueue rx;
    unsigned cmds, errors, irqs;
};

#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "ath: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "ath: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define R(s, a) ((s)->reg[(a) / 4])

static void ce_kick(void *o);

/* ---- interrupts ---- */

static uint32_t summary(Ath *s)
{
    uint32_t v = 0;
    for (int i = 0; i < NCE; i++) { if (R(s, CE(i) + HOST_IS) & R(s, CE(i) + HOST_IE) & 1) { v |= 0x100 << i; } }
    return v;
}
static void irq(Ath *s, bool edge)
{
    uint32_t c = (summary(s) << 3) | (R(s, FW_IND) & 1 ? 0x400 : 0);
    R(s, INTR_CAUSE) = c;
    if (msi_enabled(&s->dev)) {
        if (edge && c) { s->irqs++; if (s->msi) { msi_notify(&s->dev, 0); } }
        return;
    }
    pci_set_irq(&s->dev, (c & R(s, INTR_EN)) != 0);
}
static void done(Ath *s, int ce) { R(s, CE(ce) + HOST_IS) |= 1; irq(s, R(s, CE(ce) + HOST_IE) & 1); }

/* ---- to the host ---- */

static void out_raw(Ath *s, int ce, const void *b, int n)
{
    Msg *m = g_new(Msg, 1);
    m->b = g_memdup2(b, n); m->n = n;
    g_queue_push_tail(&s->out[ce], m);
    qemu_bh_schedule(s->bh);
}
static void out_flush(Ath *s, int ce)
{
    uint32_t base = R(s, CE(ce) + DR_BASE), n = R(s, CE(ce) + DR_SIZE), at = R(s, CE(ce) + DRRI);
    bool any = false;
    if (!n) { return; }
    while (!g_queue_is_empty(&s->out[ce]) && at != R(s, CE(ce) + DR_WR) % n) {
        Msg *m = g_queue_pop_head(&s->out[ce]);
        uint8_t d[8];
        pci_dma_read(&s->dev, base + at * 8, d, 8);
        if (!ldl_le_p(d)) { ERR(s, "a buffer at address 0 on pipe %d", ce); }
        pci_dma_write(&s->dev, ldl_le_p(d), m->b, m->n);
        stw_le_p(d + 4, m->n); stw_le_p(d + 6, 0);
        pci_dma_write(&s->dev, base + at * 8, d, 8);
        at = (at + 1) % n;
        R(s, CE(ce) + DRRI) = at;
        g_free(m->b); g_free(m);
        any = true;
    }
    if (any) { done(s, ce); }
}
static void htc(Ath *s, int ce, int eid, const void *b, int n)
{
    g_autofree uint8_t *m = g_malloc0(8 + n);
    m[0] = eid; stw_le_p(m + 2, n); memcpy(m + 8, b, n);
    if (n + 8 > 2048) { ERR(s, "our own message is too long: %d", n); return; }
    out_raw(s, ce, m, n + 8);
}
static void credits(Ath *s, int eid, int n)
{
    uint8_t m[16] = { 0, 2, 8, 0, 8 };
    m[8] = 1; m[9] = 4; m[12] = eid; m[13] = n;
    out_raw(s, 1, m, 16);
}
/* an event of WMI, in parts of (tag, length) */
typedef struct { uint8_t b[2040]; int n; } Ev;
static void ev_start(Ev *e, uint32_t id) { stl_le_p(e->b, id); e->n = 4; }
static void ev_put(Ev *e, int tag, const void *p, int n)
{
    stw_le_p(e->b + e->n, ROUND_UP(n, 4)); stw_le_p(e->b + e->n + 2, tag); e->n += 4;
    memset(e->b + e->n, 0, ROUND_UP(n, 4));
    if (n) { memcpy(e->b + e->n, p, n); }
    e->n += ROUND_UP(n, 4);
}
static void ev_send(Ath *s, Ev *e) { htc(s, 2, s->eid_wmi, e->b, e->n); }
static void ev_words(Ath *s, uint32_t id, int tag, int n, ...)
{
    uint8_t w[64]; Ev e; va_list ap;
    va_start(ap, n);
    for (int i = 0; i < n; i++) { stl_le_p(w + 4 * i, va_arg(ap, uint32_t)); }
    va_end(ap);
    ev_start(&e, id); ev_put(&e, tag, w, 4 * n); ev_send(s, &e);
}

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
        memcpy(q, vht, sizeof(vht)); q += sizeof(vht);
    }
    memcpy(q, wmm, sizeof(wmm)); q += sizeof(wmm);
    return q - p;
}
static void mgmt(Ath *s, Ap *a, uint8_t fc, const uint8_t *body, int n)
{
    uint8_t f[600] = { fc }, h[40]; Ev e;
    memcpy(f + 4, s->conf.macaddr.a, 6);
    if (fc == 0x80) { memset(f + 4, 0xff, 6); }
    memcpy(f + 10, a->bssid, 6); memcpy(f + 16, a->bssid, 6);
    stw_le_p(f + 22, (s->seq++ & 0xfff) << 4);
    memcpy(f + 24, body, n);
    stl_le_p(h, a->chan); stl_le_p(h + 4, 50); stl_le_p(h + 8, 6000); stl_le_p(h + 12, a->freq > 5000 ? 0 : 1); stl_le_p(h + 16, 24 + n); stl_le_p(h + 20, 0);
    for (int i = 0; i < 4; i++) { stl_le_p(h + 24 + 4 * i, i < 2 ? 50 : 128); }
    ev_start(&e, 0x7001); ev_put(&e, 44, h, 40); ev_put(&e, 17, f, 24 + n); ev_send(s, &e);
}
static void beacon(Ath *s, Ap *a, uint8_t fc)
{
    uint8_t b[400] = { 0 };
    stq_le_p(b, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); stw_le_p(b + 8, 100); stw_le_p(b + 10, a->wpa ? 0x11 : 0x01);
    mgmt(s, a, fc, b, 12 + ies(a, b + 12, true));
}

/* ---- what is received: into the buffers, and told by HTT ---- */

static void rx_flush(Ath *s)
{
    uint8_t m[8 + 16 * 8] = { 0x12 }, i[4];
    int n = 0;
    if (!s->ring) { return; }
    pci_dma_read(&s->dev, s->ring_idx, i, 4);
    while (!g_queue_is_empty(&s->rx) && s->ring_at != ldl_le_p(i) % s->ring_len && n < 16) {
        Msg *g = g_queue_pop_head(&s->rx);
        uint8_t a[4];
        pci_dma_read(&s->dev, s->ring + 4 * s->ring_at, a, 4);
        s->ring_at = (s->ring_at + 1) % s->ring_len;
        pci_dma_write(&s->dev, ldl_le_p(a), g->b, g->n);
        memcpy(m + 8 + 8 * n, a, 4); stw_le_p(m + 8 + 8 * n + 4, g->n - s->off[1] * 4);
        n++;
        g_free(g->b); g_free(g);
    }
    if (!n) { return; }
    SAY(s, "%d frames in the ring, up to %u of %u", n, s->ring_at, ldl_le_p(i));
    stw_le_p(m + 2, s->peer); m[4] = s->vdev; stw_le_p(m + 6, n);
    htc(s, 1, s->eid_htt, m, 8 + 8 * n);
    if (!g_queue_is_empty(&s->rx)) { qemu_bh_schedule(s->bh); }
}
/* An Ethernet frame for the station, as the card hands it over: a header without QoS, the first one in the descriptor. */
static void rx_data(Ath *s, const uint8_t *eth, int n, bool enc)
{
    int at = s->off[1] * 4, len = 24 + 8 + n - 14;
    bool mc = eth[0] & 1;
    Msg *g;
    uint8_t *b, *h;
    SAY(s, "for the station: %d bytes, type %02x%02x%s", n, eth[12], eth[13], enc ? ", encrypted" : "");
    if (!s->ring || !s->assoc || at + len > s->buf) { ERR(s, "no room for %d bytes (ring %x, buffers of %u)", len, s->ring, s->buf); return; }
    g = g_new(Msg, 1); g->n = at + len; b = g->b = g_malloc0(g->n);
    h = b + at;                                 /* (native Wi-Fi) */
    h[0] = 0x08; h[1] = 0x02 | (enc ? 0x40 : 0);
    memcpy(h + 4, eth, 6); memcpy(h + 10, s->on->bssid, 6); memcpy(h + 16, eth + 6, 6);
    stw_le_p(h + 22, (s->seq & 0xfff) << 4);
    memcpy(h + 24, "\xaa\xaa\x03\0\0\0", 6); memcpy(h + 30, eth + 12, n - 12);
    h = b + s->off[0] * 4;                      /* (as it was on the air) */
    h[0] = mc ? 0x08 : 0x88; memcpy(h + 1, b + at + 1, 23);
    if (enc) { uint8_t *iv = h + (mc ? 24 : 28); s->pn++; iv[0] = s->pn; iv[1] = s->pn >> 8; iv[3] = 0x20 | (mc ? 0x40 : 0); stl_le_p(iv + 4, s->pn >> 16); }
    h = b + s->off[2] * 4;                      /* ppdu start: VHT 80 MHz, two streams, MCS 9 */
    for (int i = 0; i < 4; i++) { memset(h + 4 * i, 0x80, 4); if (i < 2) { h[4 * i] = 50; } }
    h[16] = 52;
    if (s->on->freq > 5000) { stl_le_p(h + 20, 0x0cu << 24 | 0xb); stl_le_p(h + 24, 2 | 1 << 10); stl_le_p(h + 28, 9 << 4 | 1); }
    else { stl_le_p(h + 20, 0x08u << 24 | 0xb); stl_le_p(h + 24, 15); stl_le_p(h + 28, 1 << 7); }
    stl_le_p(b + s->off[4] * 4, (enc ? 6u : 7u) << 28 | (s->seq & 0xfff) << 16 | (enc ? 1 << 13 : 0) | 1 << 11 | s->peer);
    stl_le_p(b + s->off[6] * 4, len); stl_le_p(b + s->off[6] * 4 + 8, 1 << 8);
    stl_le_p(b + s->off[7] * 4 + 16, 3 << 14 | len);
    stl_le_p(b + s->off[8] * 4, 1u << 31 | 3 | (mc ? 4 : 0));
    s->seq++;
    g_queue_push_tail(&s->rx, g);
    qemu_bh_schedule(s->bh);
}

/* ---- the four messages of WPA2 ---- */

static void eapol(Ath *s, uint16_t info, const uint8_t *data, int dn)
{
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
    Ath *s = o;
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
static void eapol_came(Ath *s, const uint8_t *k, int n)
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

static void sent_mgmt(Ath *s, const uint8_t *f, int n)
{
    uint8_t b[400] = { 0 };
    Ap *a = !memcmp(f + 4, s->ap[0].bssid, 6) ? &s->ap[0] : !memcmp(f + 4, s->ap[1].bssid, 6) ? &s->ap[1] : NULL;
    SAY(s, "sends a frame %02x of %d bytes to %s", f[0], n, a ? a->ssid : "nobody we know");
    if (memcmp(f + 10, s->conf.macaddr.a, 6)) { ERR(s, "a frame from another address"); }
    if (!a) { return; }
    switch (f[0]) {
    case 0xb0:
        s->on = a; s->authed = true; s->assoc = s->keyed = s->has_key = s->has_gtk = false; s->step = 0;
        stw_le_p(b + 2, 2); mgmt(s, a, 0xb0, b, 6); break;
    case 0x00: case 0x20:
        if (!s->authed || a != s->on) { ERR(s, "association without authentication"); return; }
        if (a->wpa && !memmem(f, n, rsn, 8)) { ERR(s, "association without RSN"); }
        stw_le_p(b, a->wpa ? 0x11 : 1); stw_le_p(b + 4, 0xc001);
        s->assoc = true; mgmt(s, a, f[0] + 0x10, b, 6 + ies(a, b + 6, false)); break;
    case 0xc0: case 0xa0: s->authed = s->assoc = s->keyed = false; s->step = 0; timer_del(s->eapol); timer_del(s->fail); break;
    case 0xd0: break;
    }
}
static void sent_data(Ath *s, const uint8_t *f, int n, bool eth, bool noenc, bool sum)
{
    uint8_t b[2400]; int h = f[0] & 0x80 ? 26 : 24;
    if (eth) { if (n > sizeof(b)) { return; } memcpy(b, f, n); }
    else {
        if ((f[0] & 0x0c) != 0x08) { sent_mgmt(s, f, n); return; }
        if (f[0] & 0x40) { return; }            /* (null data: are you there?) */
        if (f[0] & 0x80) { ERR(s, "native Wi-Fi with QoS control"); }
        if (!s->assoc || memcmp(f + 4, s->on->bssid, 6)) { SAY(s, "data without a network"); return; }
        if (n < h + 8 || memcmp(f + h, "\xaa\xaa\x03", 3)) { ERR(s, "data without LLC (%d bytes, %02x %02x)", n, f[h], f[h + 1]); return; }
        memcpy(b, f + 16, 6); memcpy(b + 6, f + 10, 6); memcpy(b + 12, f + h + 6, n - h - 6);
        if (n - h - 6 + 12 > sizeof(b)) { return; }
        n = n - h - 6 + 12;
    }
    SAY(s, "from the station: %d bytes, type %02x%02x%s%s", n, b[12], b[13], noenc ? ", in the clear" : "", sum ? ", checksum to do" : "");
    if (b[12] == 0x88 && b[13] == 0x8e) { eapol_came(s, b + 14, n - 14); return; }
    if (s->on && s->on->wpa) {
        if (!s->keyed) { ERR(s, "data before the keys"); return; }
        if (noenc || (!eth && !(f[1] & 0x40))) { ERR(s, "data in the clear"); return; }
        if (!s->has_key) { ERR(s, "encrypted data, but the card has no key"); return; }
    }
    if (sum) { net_checksum_calculate(b, n, CSUM_ALL); }
    qemu_send_packet(qemu_get_queue(s->nic), b, n);
}
static ssize_t ath_receive(NetClientState *nc, const uint8_t *b, size_t n)
{
    Ath *s = qemu_get_nic_opaque(nc);
    if (!s->assoc || (s->on->wpa && !(s->keyed && s->has_key)) || n > 1514 || n < 14) { return n; }
    if (!(b[0] & 1) && memcmp(b, s->conf.macaddr.a, 6)) { return n; }
    if (g_queue_get_length(&s->rx) > 512) { return n; }
    rx_data(s, b, n, s->on->wpa);
    return n;
}
static NetClientInfo ath_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = ath_receive };

/* ---- the firmware: WMI ---- */

static uint32_t W(const uint8_t *p, int i) { return ldl_le_p(p + 4 * i); }
static const uint8_t *tlv(const uint8_t *p, int n, int tag, int nth, int *len)
{
    while (n >= 4) {
        int l = lduw_le_p(p), t = lduw_le_p(p + 2);
        if (4 + l > n) { return NULL; }
        if (t == tag && nth-- == 0) { if (len) { *len = l; } return p + 4; }
        p += 4 + l; n -= 4 + l;
    }
    return NULL;
}
static void ready(Ath *s)
{
    /* what the real one says of itself (WLAN.RM.4.4.1) */
    uint8_t v[23 * 4 + 5 * 8] = { 0 }, r[36], m[180] = { 0 }; Ev e;
    static const uint8_t svc[] = { 0, 1, 3, 4, 5, 8, 11, 12, 13, 16, 17, 18, 26, 27, 29, 33, 35, 65 };
    const uint32_t w[] = { 0x100001, 1 << 24, 53, 0x5f414351, 0x4c4d, 0, 0, 3, 1, 2, 0x85b, 0x338001b2, 0xfffa, 0, 63, 0, 0, 512, 0, 64 };
    const uint32_t g[] = { 0x6c, 0, 0, 0, 0x1ffff, 2312, 2732, 4912, 6100 };
    for (int i = 0; i < ARRAY_SIZE(w); i++) { stl_le_p(v + 4 * i, w[i]); }
    for (int i = 0; i < 9; i++) { stl_le_p(r + 4 * i, g[i]); }
    for (int i = 0; i < ARRAY_SIZE(svc); i++) { m[svc[i] / 4 * 4] |= 1 << svc[i] % 4; }
    ev_start(&e, 1); ev_put(&e, 32, v, 20 * 4 + 40); ev_put(&e, 33, r, 36); ev_put(&e, 16, m, 180); ev_put(&e, 18, NULL, 0); ev_send(s, &e);
}
static void scan_ev(Ath *s, int what, int why, int freq) { ev_words(s, 0x3001, 36, 6, what, why, freq, s->scan_req, s->scan_id, s->scan_vdev); }
static void scan_step(void *o)
{
    Ath *s = o;
    if (!s->scans || s->st != S_RUNS) { return; }
    if (s->at >= s->nchans) { s->scans = false; scan_ev(s, 2, 0, 0); return; }
    scan_ev(s, 8, 0, s->chans[s->at]);
    for (int i = 0; i < 2; i++) { if (s->ap[i].freq == s->chans[s->at]) { beacon(s, &s->ap[i], 0x80); beacon(s, &s->ap[i], 0x50); } }
    s->at++;
    timer_mod(s->scan, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 25);
}
static void peer_map(Ath *s, int vdev, const uint8_t *mac)
{
    uint8_t m[12] = { 3, vdev };
    s->peer = s->peer % 100 + 1;
    stw_le_p(m + 2, s->peer); memcpy(m + 4, mac, 6); htc(s, 1, s->eid_htt, m, 12);
}
static void wmi(Ath *s, const uint8_t *p, int n)
{
    uint32_t id = W(p, 0) & 0xffffff;
    const uint8_t *t; const uint8_t *q = p + 8; int l;           /* the first part, after its head */
    p += 4; n -= 4; s->cmds++;
    if (n < 4 || lduw_le_p(p) + 4 > n) { ERR(s, "command %x: its parts do not fit (%d bytes)", id, n); return; }
    switch (id) {
    case 0x1: {
        uint8_t a[24 + 8 + 4] = { 0 }; Ev e;
        const uint32_t w[] = { 1 << 24, 53, 0x5f414351, 0x4c4d, 0, 0 };
        for (int i = 0; i < 6; i++) { stl_le_p(a + 4 * i, w[i]); }
        memcpy(a + 24, s->conf.macaddr.a, 6);
        SAY(s, "init"); ev_start(&e, 2); ev_put(&e, 35, a, sizeof(a)); ev_send(s, &e); break;
    }
    case 0x3001:
        s->scan_id = W(q, 0); s->scan_req = W(q, 1); s->scan_vdev = W(q, 2); s->at = 0;
        t = tlv(p, n, 16, 0, &l);
        s->nchans = t ? MIN(l / 4, 64) : 0;
        for (int i = 0; i < s->nchans; i++) { s->chans[i] = W(t, i); }
        SAY(s, "scan of %d channels, id %x, flags %x", s->nchans, s->scan_id, W(q, 14));
        if (s->scans) { ERR(s, "a scan during a scan"); }
        s->scans = true; scan_ev(s, 1, 0, 0); timer_mod(s->scan, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 5); break;
    case 0x3002: SAY(s, "stop the scan"); if (s->scans) { s->scans = false; timer_del(s->scan); scan_ev(s, 2, 1, 0); } break;
    case 0x3003: SAY(s, "channel list, %d bytes", n); break;
    case 0x4003: SAY(s, "pdev param %u = %u", W(q, 1), W(q, 2)); break;
    case 0x5001: SAY(s, "vdev %u: made, type %u, " MAC_FMT, W(q, 0), W(q, 1), MAC_ARG(q + 12)); s->vdev = W(q, 0); break;
    case 0x5002: SAY(s, "vdev %u: deleted", W(q, 0)); break;
    case 0x5003: case 0x5004:
        t = tlv(p, n, 80, 0, NULL);
        SAY(s, "vdev %u: %s on %u MHz, centre %u, mode %x", W(q, 0), id & 1 ? "starts" : "starts again", t ? W(t, 0) : 0, t ? W(t, 1) : 0, t ? W(t, 3) & 0xff : 0);
        ev_words(s, 0x5001, 40, 4, W(q, 0), W(q, 1), id == 0x5004, 0); break;
    case 0x5005: SAY(s, "vdev %u: up, association %u, " MAC_FMT, W(q, 0), W(q, 1), MAC_ARG(q + 8)); s->up = true;
        if (s->crash && s->assoc) { timer_mod(s->fail, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + s->crash); }
        break;
    case 0x5006: SAY(s, "vdev %u: stops", W(q, 0)); ev_words(s, 0x5002, 41, 1, W(q, 0)); break;
    case 0x5007: SAY(s, "vdev %u: down", W(q, 0)); s->up = false; break;
    case 0x5008: SAY(s, "vdev %u: param %u = %u", W(q, 0), W(q, 1), W(q, 2)); break;
    case 0x5009:
        t = tlv(p, n, 17, 0, &l);
        SAY(s, "key %u for " MAC_FMT ", flags %x, cipher %u, %u bytes", W(q, 3), MAC_ARG(q + 4), W(q, 4), W(q, 5), W(q, 20));
        if (s->on && s->on->wpa && t && W(q, 5) == 4) {
            bool pair = W(q, 3) == 0;
            if (!pair && s->has_gtk) { SAY(s, "the group key goes"); }   /* (written over with anything) */
            else if (W(q, 20) != 16 || memcmp(t, pair ? s->ptk + 32 : s->gtk, 16)) { ERR(s, "%s key is not the one agreed on", pair ? "this pairwise" : "this group"); }
            else if (pair) { s->has_key = true; } else { s->has_gtk = true; }
        }
        ev_words(s, 0x5003, 42, 6, W(q, 0), W(q, 1), W(q, 2), W(q, 3), W(q, 4), 0);
        { uint8_t m[28] = { 0xb, 6 | (W(q, 3) == 0 ? 0x80 : 0) }; stw_le_p(m + 2, s->peer); htc(s, 1, s->eid_htt, m, 28); } break;  /* (it is this one that the driver waits for) */
    case 0x6001: SAY(s, "peer " MAC_FMT " of vdev %u", MAC_ARG(q + 4), W(q, 0)); peer_map(s, W(q, 0), q + 4); break;
    case 0x6002: { uint8_t m[4] = { 4 }; SAY(s, "peer " MAC_FMT " goes", MAC_ARG(q + 4)); stw_le_p(m + 2, s->peer); htc(s, 1, s->eid_htt, m, 4); break; }
    case 0x6005:
        SAY(s, "peer " MAC_FMT ": associated as %u, flags %x, mode %u", MAC_ARG(q), W(q, 4), W(q, 5), W(q, 14));
        if (s->assoc && s->on->wpa && !s->keyed) { s->step = 1; timer_mod(s->eapol, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 20); }
        break;
    case 0x1d001: { SAY(s, "echo %x", W(q, 0)); ev_words(s, 0x1d001, 54, 1, W(q, 0)); break; }
    case 0x11001: { uint8_t m[8] = { 6 }; SAY(s, "suspend"); htc(s, 1, 0, m, 8); break; }
    default: SAY(s, "command %x, %d bytes", id, n);
    }
}

/* ---- HTT ---- */

static void htt(Ath *s, const uint8_t *p, int n)
{
    switch (p[0]) {
    case 0: { uint8_t m[4] = { 0, 28, 3, 0 }; SAY(s, "HTT version"); htc(s, 1, s->eid_htt, m, 4); break; }
    case 2:
        s->ring_idx = W(p + 4, 0); s->ring = W(p + 4, 1); s->ring_len = lduw_le_p(p + 12); s->buf = lduw_le_p(p + 14); s->ring_at = 0;    /* (what it says at 18 is how far the ring is full) */
        for (int i = 0; i < 10; i++) { s->off[i] = lduw_le_p(p + 20 + 2 * i); }
        SAY(s, "ring of %u buffers of %u bytes at %x, payload at %u, flags %x", s->ring_len, s->buf, s->ring, s->off[1] * 4, lduw_le_p(p + 16)); break;
    case 1: {
        uint8_t f0 = p[1], b[2400], c[6] = { 7, 0, 1 }; uint16_t f1 = lduw_le_p(p + 2); int len = lduw_le_p(p + 4), id = lduw_le_p(p + 6), at = 0; uint32_t fr = ldl_le_p(p + 8);
        if (len > sizeof(b)) { ERR(s, "a frame of %d bytes", len); len = 0; }
        if (f0 >> 5 == 3) { pci_dma_read(&s->dev, fr, b, len); }
        else {
            for (int i = 0; at < len && i < 2; i++) { uint8_t d[8]; int k; pci_dma_read(&s->dev, fr + 8 * i, d, 8); k = MIN(W(d, 1), len - at); pci_dma_read(&s->dev, W(d, 0), b + at, k); at += k; }
            if (at != len) { ERR(s, "a frame of %d bytes in pieces of %d", len, at); }
        }
        if (n < 16 + MIN(len, 24) || memcmp(p + 16, b, MIN(len, 24))) { ERR(s, "the head of a frame is not the one sent before (type %d, %d of %d bytes)", f0 >> 5, n - 16, len); }
        c[0] = 7; stw_le_p(c + 4, id); htc(s, 1, s->eid_htt, c, 6);
        sent_data(s, b, len, f0 >> 5 == 2, f0 & 4, f1 & 0x4000); break;
    }
    case 7: {
        uint8_t b[2048], m[20] = { 14 }; int len = MIN(W(p, 3), sizeof(b));
        pci_dma_read(&s->dev, W(p, 1), b, len); stl_le_p(m + 4, W(p, 2)); htc(s, 1, s->eid_htt, m, 20); sent_mgmt(s, b, len); break;
    }
    default: SAY(s, "HTT %d, %d bytes", p[0], n);
    }
}

/* ---- HTC, the loader ---- */

static void control(Ath *s, const uint8_t *p, int n)
{
    if (lduw_le_p(p) == 2) {
        uint8_t m[8] = { 3 }; int svc = lduw_le_p(p + 2), e = ++s->eids;
        if (svc == 0x300) { s->eid_htt = e; } else if (svc == 0x100) { s->eid_wmi = e; }
        SAY(s, "service %x is endpoint %d", svc, e);
        stw_le_p(m + 2, svc); m[5] = e; stw_le_p(m + 6, 2048); htc(s, 1, 0, m, 8);
    } else if (lduw_le_p(p) == 5 || lduw_le_p(p) == 4) { SAY(s, "HTC is set up"); ready(s); }
}
static void bmi(Ath *s, const uint8_t *p, int n)
{
    uint32_t a = n > 4 ? W(p, 1) : 0, l = n > 8 ? W(p, 2) : 0; uint8_t r[2048] = { 0 };
    if (n > 256 + 12) { ERR(s, "a loader command of %d bytes", n); }
    switch (W(p, 0)) {
    case 1: SAY(s, "loader: done, %u bytes at %x, crc %08x; the firmware starts", s->lz_n, s->lz_at, s->lz_crc); s->st = S_BOOT; timer_mod(s->boot, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 30); break;
    case 2: l = MIN(l, 2048); for (int i = 0; i < l; i++) { r[i] = s->ram[(a + i) & 0xfffff]; } out_raw(s, 1, r, l); break;
    case 3: if (12 + l > n) { ERR(s, "loader: %u bytes in a command of %d", l, n); l = 0; } for (int i = 0; i < l; i++) { s->ram[(a + i) & 0xfffff] = p[12 + i]; } break;
    case 4: SAY(s, "loader: run %x with %x, after %u bytes, crc %08x", a, l, s->lz_n, s->lz_crc); out_raw(s, 1, r, 4); break;
    case 6: stl_le_p(r, a < BAR ? R(s, a) : 0); out_raw(s, 1, r, 4); break;
    case 7: if (a < BAR) { R(s, a) = l; } break;
    case 8: stl_le_p(r, 12); stl_le_p(r + 4, 0x05030000); stl_le_p(r + 8, 0xe); out_raw(s, 1, r, 12); SAY(s, "loader: who are you"); break;
    case 13: if (a) { s->lz_at = a; s->lz_n = 0; s->lz_crc = crc32(0, NULL, 0); } break;
    case 14: if (8 + a > n) { ERR(s, "loader: %u bytes of the stream in %d", a, n); a = n - 8; } s->lz_n += a; s->lz_crc = crc32(s->lz_crc, p + 8, a); break;
    case 5: break;                              /* (where the firmware starts: the ROM's own business) */
    default: ERR(s, "loader command %u", W(p, 0));
    }
}
static void boot_step(void *o)
{
    Ath *s = o; uint8_t m[8] = { 1 };
    if (s->st == S_ROM) { R(s, FW_IND) |= 2; s->st = S_BMI; return; }
    if (s->st != S_BOOT) { return; }
    s->st = S_RUNS; s->eids = 0;
    stw_le_p(m + 2, 2); stw_le_p(m + 4, 1792); m[6] = 8; htc(s, 1, 0, m, 8);
}
static void from_host(Ath *s, int ce, uint8_t *p, int n)
{
    int len;
    if (ce == 0 && s->st == S_BMI) { bmi(s, p, n); return; }
    if (s->st != S_RUNS) { ERR(s, "%d bytes on pipe %d, and no firmware runs", n, ce); return; }
    len = lduw_le_p(p + 2);
    if (n < 8 || len + 8 > n) { ERR(s, "pipe %d: %d bytes said, %d there", ce, len, n - 8); return; }
    if (p[0] == 0) { control(s, p + 8, len); }
    else if (p[0] == s->eid_wmi) { if (p[1] & 1) { credits(s, p[0], DIV_ROUND_UP(len + 8, 1792)); } wmi(s, p + 8, len); }
    else if (p[0] == s->eid_htt) { htt(s, p + 8, len); }
    else { ERR(s, "endpoint %d", p[0]); }
}

static void drop_all(Ath *s)
{
    Msg *m;
    for (int i = 0; i < NCE; i++) { while ((m = g_queue_pop_head(&s->out[i]))) { g_free(m->b); g_free(m); } }
    while ((m = g_queue_pop_head(&s->rx))) { g_free(m->b); g_free(m); }
    s->ring = 0; s->scans = s->authed = s->assoc = s->keyed = s->has_key = s->has_gtk = s->up = false; s->step = 0;
    timer_del(s->scan); timer_del(s->eapol); timer_del(s->boot); timer_del(s->fail);
}
static void restart(Ath *s)
{
    drop_all(s);
    s->st = S_ROM; R(s, FW_IND) = 0;
    memset(s->ram, 0, 1 << 20);
    stl_le_p(s->ram + HI + 0xf8, 0x400000 + STATE); stl_le_p(s->ram + HI + 0x54, 0x400000 + BOARD);
    stl_le_p(s->ram + STATE, 0x400000 + PIPES); stl_le_p(s->ram + STATE + 4, 0x400000 + SVCS); stl_le_p(s->ram + STATE + 32, 2);
    timer_mod(s->boot, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 5);
}
static void fail_step(void *o)
{
    Ath *s = o;
    SAY(s, "the firmware fails"); drop_all(s); s->st = S_DEAD; R(s, FW_IND) |= 1; irq(s, true);
}

/* ---- the copy engines ---- */

static void ce_move(Ath *s, uint32_t to, uint32_t from, int n)
{
    uint8_t b[2048];
    n = MIN(n, sizeof(b));
    if (from >= 0xfff00000) { memcpy(b, s->ram + (from & 0xfffff), MIN(n, 0x100000 - (from & 0xfffff))); } else { pci_dma_read(&s->dev, from, b, n); }
    if (to >= 0xfff00000) { memcpy(s->ram + (to & 0xfffff), b, MIN(n, 0x100000 - (to & 0xfffff))); } else { pci_dma_write(&s->dev, to, b, n); }
}
static void ce_kick(void *o)
{
    Ath *s = o;
    static const int from[] = { 0, 3, 4 };
    for (int k = 0; k < 3; k++) {
        int c = CE(from[k]); uint32_t n = R(s, c + SR_SIZE); bool any = false;
        while (n && R(s, c + SRRI) != R(s, c + SR_WR) % n) {
            uint8_t b[4096]; int len = 0; uint32_t at = R(s, c + SRRI), first = at; bool more = true;
            while (more) {
                uint8_t d[8]; int l;
                if (at == R(s, c + SR_WR) % n) { break; }        /* (the rest is not there yet) */
                pci_dma_read(&s->dev, R(s, c + SR_BASE) + 8 * at, d, 8);
                l = MIN(lduw_le_p(d + 4), sizeof(b) - len);
                if (!l) { ERR(s, "pipe %d: descriptor %u is empty", from[k], at); }
                pci_dma_read(&s->dev, ldl_le_p(d), b + len, l); len += l;
                more = d[6] & 1; at = (at + 1) % n;
            }
            if (more) { ERR(s, "pipe %d: pieces from %u are missing", from[k], first); break; }
            R(s, c + SRRI) = at; any = true;
            from_host(s, from[k], b, len);
        }
        if (any) { done(s, from[k]); }
    }
    {   /* the window on the card's memory */
        int c = CE(7); uint32_t n = R(s, c + SR_SIZE), m = R(s, c + DR_SIZE); bool any = false;
        while (n && m && R(s, c + SRRI) != R(s, c + SR_WR) % n && R(s, c + DRRI) != R(s, c + DR_WR) % m) {
            uint8_t a[8], b[8]; uint32_t at = R(s, c + SRRI), to = R(s, c + DRRI);
            pci_dma_read(&s->dev, R(s, c + SR_BASE) + 8 * at, a, 8); pci_dma_read(&s->dev, R(s, c + DR_BASE) + 8 * to, b, 8);
            ce_move(s, ldl_le_p(b), ldl_le_p(a), lduw_le_p(a + 4));
            stw_le_p(b + 4, lduw_le_p(a + 4)); stw_le_p(b + 6, 0); pci_dma_write(&s->dev, R(s, c + DR_BASE) + 8 * to, b, 8);
            R(s, c + SRRI) = (at + 1) % n; R(s, c + DRRI) = (to + 1) % m; any = true;
        }
        if (any) { done(s, 7); }
    }
    rx_flush(s);
    out_flush(s, 1); out_flush(s, 2);
}

/* ---- registers ---- */

static uint64_t ath_read(void *o, hwaddr at, unsigned size)
{
    Ath *s = o;
    if (at == LOCAL) { return s->awake ? 3 : 1; }
    if (at < LOCAL && !s->awake) { ERR(s, "register %x is read while the card sleeps", (int)at); return 0xdeadbeef; }
    if (at == 0x34000) { return summary(s); }
    return R(s, at);
}
static void ath_write(void *o, hwaddr at, uint64_t v, unsigned size)
{
    Ath *s = o;
    if (at == LOCAL + 4) { s->awake = v & 1; R(s, at) = v; return; }
    if (at == LOCAL + 8) {
        if (!(R(s, at) & 1) && (v & 1)) { SAY(s, "cold reset"); drop_all(s); for (int i = 0; i < NCE; i++) { memset(&R(s, CE(i)), 0, 0x400); } }
        if ((R(s, at) & 1) && !(v & 1)) { restart(s); }
        R(s, at) = v; return;
    }
    if (at < LOCAL && !s->awake) { ERR(s, "register %x is written while the card sleeps", (int)at); return; }
    if (at == 0x800) {
        if (v & 0x40) { restart(s); }
        if (v & 1) { for (int i = 0; i < NCE; i++) { memset(&R(s, CE(i)), 0, 0x400); } }
        R(s, at) = v & ~0x40; return;
    }
    if (at >= CE(0) && at < CE(NCE)) {
        switch ((at - CE(0)) % 0x400) {
        case HOST_IS: R(s, at) &= ~v; irq(s, false); return;
        case HOST_IE: R(s, at) = v; irq(s, false); return;
        case SRRI: case DRRI: return;
        case SR_WR: case DR_WR: R(s, at) = v; qemu_bh_schedule(s->bh); return;
        case SR_BASE: R(s, at) = v; R(s, at - SR_BASE + SRRI) = 0; R(s, at - SR_BASE + SR_WR) = 0; return;
        case DR_BASE: R(s, at) = v; R(s, at - DR_BASE + DRRI) = 0; R(s, at - DR_BASE + DR_WR) = 0; return;
        }
    }
    R(s, at) = v;
    if (at == INTR_EN || at == FW_IND) { irq(s, false); }
}
static const MemoryRegionOps ath_ops = { .read = ath_read, .write = ath_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 4, .max_access_size = 4 }, .impl = { .min_access_size = 4, .max_access_size = 4 } };

static void ath_realize(PCIDevice *dev, Error **errp)
{
    Ath *s = TESTATH(dev);
    s->reg = g_malloc0(BAR); s->ram = g_malloc0(1 << 20);
    R(s, CORE_CTRL) = 0x7ff; R(s, 0x8f0) = 0xa00;
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init_io(&s->bar, OBJECT(s), &ath_ops, s, "testath", BAR);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar);
    if (msi_init(dev, 0x50, 1, true, false, errp)) { return; }
    pcie_endpoint_cap_init(dev, 0x70);
    s->bh = qemu_bh_new(ce_kick, s);
    s->boot = timer_new_ms(QEMU_CLOCK_VIRTUAL, boot_step, s); s->scan = timer_new_ms(QEMU_CLOCK_VIRTUAL, scan_step, s);
    s->eapol = timer_new_ms(QEMU_CLOCK_VIRTUAL, eapol_step, s); s->fail = timer_new_ms(QEMU_CLOCK_VIRTUAL, fail_step, s);
    for (int i = 0; i < NCE; i++) { g_queue_init(&s->out[i]); }
    g_queue_init(&s->rx);
    if (!s->ssid) { s->ssid = g_strdup("FreeTNU-QCA"); }
    if (!s->pass) { s->pass = g_strdup("freetnu-wifi"); }
    s->ap[0] = (Ap){ .chan = 36, .freq = 5180, .wpa = true, .bssid = { 2, 0x51, 0xca, 0, 0, 0x36 } };
    s->ap[1] = (Ap){ .chan = 6, .freq = 2437, .bssid = { 2, 0x51, 0xca, 0, 0, 0x06 } };
    snprintf(s->ap[0].ssid, 33, "%s", s->ssid); snprintf(s->ap[1].ssid, 33, "%.27s-Open", s->ssid);
    pbkdf2(s->pass, s->ap[0].ssid, s->pmk);
    memcpy(s->gtk, "the group's key!", 16);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    s->nic = qemu_new_nic(&ath_net, &s->conf, object_get_typename(OBJECT(dev)), dev->qdev.id, &dev->qdev.mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
}
static const Property ath_props[] = {
    DEFINE_NIC_PROPERTIES(Ath, conf),
    DEFINE_PROP_STRING("ssid", Ath, ssid), DEFINE_PROP_STRING("pass", Ath, pass),
    DEFINE_PROP_UINT32("msi", Ath, msi, 1),
    DEFINE_PROP_UINT32("crash", Ath, crash, 0), DEFINE_PROP_UINT32("log", Ath, log, 0),
};
static void ath_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = ath_realize; k->vendor_id = 0x168c; k->device_id = 0x003e; k->revision = 0x32;
    k->subsystem_vendor_id = 0x168c; k->subsystem_id = 0x3361; k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_props(DEVICE_CLASS(c), ath_props);
}
static const TypeInfo ath_info = { .name = TYPE_TESTATH, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Ath), .class_init = ath_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void ath_register(void) { type_register_static(&ath_info); }
type_init(ath_register)
