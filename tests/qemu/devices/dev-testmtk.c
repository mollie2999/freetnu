/* testmtk: MediaTek's MT7921 (14c3:7961), MT7902, MT7925 and MT7927 as far as their drivers see them (mt76 of Linux,
 * mwx of OpenBSD), with the two access points of testap.h behind them.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No firmware runs here: this answers as it
 * would. There are the registers with their windows, who owns the chip (host or firmware), the rings of WFDMA with MSI
 * or INTx, the loading of the firmware, its commands and events, descriptors of what is sent and received, scans,
 * keys, sessions of aggregates.
 *   device=      0x7961 (the default), 0x0608, 0x7902, or of the newer kind 0x7925 and 0x7927
 *   gen=         how the access point sends its data: 5, 6 (the default) or 7 for Wi-Fi 5, 6 or 7
 *   netdev=      where both access points lead (-netdev user,id=n -device testmtk,netdev=n)
 *   ssid= pass=  the network on channel 36, WPA2 ("FreeTNU-MTK", "freetnu-wifi"); the open one on channel 6: SSID-Open
 *   msi=0        no message ever arrives
 *   crash=MS     the firmware fails so long after the first association
 *   silent=1     ... and says nothing about it
 *   swap=1       of the aggregates every other pair of frames arrives in the wrong order
 *   log=1        what the driver says, on stderr; what it does wrong is always told, as "mtk: ERROR"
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
#include "qom/object.h"
#include "testap.h"

#define TYPE_TESTMTK "testmtk"
OBJECT_DECLARE_SIMPLE_TYPE(Mtk, TESTMTK)
#define BAR (2 << 20)
#define TXR(i) (0xd4300 + 16 * (i))
#define RXR(i) (0xd4500 + 16 * (i))
#define INT_STA 0xd4200
#define INT_ENA 0xd4204
#define GLO 0xd4208
#define MCU_CMD 0xd41f0
#define SW_ENA 0xd41f4
#define PCIE_INT 0x10188
#define LPCTL 0xe0010
#define MISC 0xe00f0
#define REMAP 0xfe24c
#define DUMMY 0x02120
#define NTX 18
#define NRX 8
#define C3(s) ((s)->id != 0x7961 && (s)->id != 0x7902)       /* the newer kind: MT7925, MT7927 */
#define DATAQ(s) ((s)->id == 0x7927 ? 4 : 2)

typedef struct { uint8_t *b; int n; } Msg;
struct Mtk {
    PCIDevice dev;
    MemoryRegion bar;
    NICState *nic;
    NICConf conf;
    char *ssid, *pass;
    uint32_t msi, silent, crash, log, swap, id;
    uint32_t *reg;
    QEMUBH *bh;
    QEMUTimer *hold, *scan, *fail, *beacon, *free;
    bool fw_own, dead, dying, line, msg;
    /* the firmware */
    enum { S_ROM, S_PATCH, S_RUNS } st;
    uint32_t dl_at, dl_len, dl_got, patches, regions;
    bool sem;
    GQueue out[NRX];
    /* scan, stays on a channel */
    struct { uint8_t band, ch; } chans[64];
    int nchans, at, on_ch;
    uint8_t scan_seq;
    Air air;
    int wcid;                   /* the access point's line of the table of stations */
    bool htrans, busy; uint32_t gen; Msg *held; unsigned sleeps;
    uint32_t tok[64]; int ntok;
    unsigned errors, irqs;
};

#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "mtk: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "mtk: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define R(s, a) ((s)->reg[(a) / 4])
static uint64_t now(void) { return qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL); }

/* ---- interrupts ---- */

static void irq(Mtk *s)
{
    bool l = (R(s, INT_STA) & R(s, INT_ENA)) && (R(s, PCIE_INT) & 0xff);
    if (l && !s->line) {
        s->irqs++;
        if (msi_enabled(&s->dev)) { if (s->msi) { msi_notify(&s->dev, 0); } }
    }
    if (!msi_enabled(&s->dev) && s->msi) { pci_set_irq(&s->dev, l); }
    s->line = l;
}

/* ---- the rings ---- */

static bool rx_put(Mtk *s, int r, const uint8_t *b, int n)
{
    uint32_t *q = &R(s, RXR(r)), size = q[1] & 0xfff;
    int left = n;
    if (!(R(s, GLO) & 4) || !size) { return false; }
    /* room for all of it? */
    { uint32_t i = q[3]; int l = n;
      while (l > 0) { uint8_t d[16]; if (i == q[2]) { return false; } pci_dma_read(&s->dev, q[0] + 16 * i, d, 16); l -= ldl_le_p(d + 4) >> 16 & 0x3fff; i = (i + 1) % size; if (!(ldl_le_p(d + 4) >> 16 & 0x3fff)) { ERR(s, "a buffer of no size in ring %d", r); return false; } } }
    while (left > 0) {
        uint8_t d[16]; int l;
        pci_dma_read(&s->dev, q[0] + 16 * q[3], d, 16);
        if (ldl_le_p(d + 4) >> 31) { ERR(s, "buffer %u of ring %d is already used (it points at %u)", q[3], r, q[2]); }
        l = MIN(left, ldl_le_p(d + 4) >> 16 & 0x3fff);
        pci_dma_write(&s->dev, ldl_le_p(d) | (uint64_t)(ldl_le_p(d + 8) & 15) << 32, b, l);
        b += l; left -= l;
        stl_le_p(d + 4, 1u << 31 | (left ? 0 : 1 << 30) | l << 16); stl_le_p(d + 12, 0);
        pci_dma_write(&s->dev, q[0] + 16 * q[3] + 4, d + 4, 4);
        q[3] = (q[3] + 1) % size;
    }
    R(s, INT_STA) |= r < 4 ? 1 << r : C3(s) ? 1 << (12 + r - 4) : 1 << (22 + r - 4);
    return true;
}
static void flush(Mtk *s)
{
    if (s->dead) { return; }
    if (s->fw_own) {
        bool any = false;
        for (int r = 0; r < NRX; r++) { any |= !g_queue_is_empty(&s->out[r]); }
        if (any && (R(s, SW_ENA) & 1) && !(R(s, MCU_CMD) & 1)) { SAY(s, "wakes the host"); R(s, MCU_CMD) |= 1; R(s, INT_STA) |= 1 << 29; irq(s); }
        return;
    }
    for (int r = 0; r < NRX; r++) {
        while (!g_queue_is_empty(&s->out[r])) {
            Msg *m = g_queue_peek_head(&s->out[r]);
            if (!rx_put(s, r, m->b, m->n)) { break; }
            g_queue_pop_head(&s->out[r]); g_free(m->b); g_free(m);
        }
    }
    irq(s);
    if (s->dying) { s->dying = false; s->dead = true; }
}
static void out(Mtk *s, int r, const uint8_t *b, int n)
{
    Msg *m = g_new(Msg, 1);
    if (g_queue_get_length(&s->out[r]) > 2048) { g_free(m); return; }
    m->b = g_memdup2(b, n); m->n = n;
    g_queue_push_tail(&s->out[r], m);
    qemu_bh_schedule(s->bh);
}
/* events come from ring 0 until the firmware runs, then from ring 4 (MT7902, MT7925: always from ring 0; MT7927: ring 6) */
static int evq(Mtk *s) { return s->id == 0x7927 ? 6 : s->id != 0x7961 || s->st != S_RUNS ? 0 : 4; }

static void event(Mtk *s, int eid, int ext, int seq, int option, const void *p, int n)
{
    uint8_t b[2000] = { 0 }; int h = C3(s) ? 32 : 24;
    stl_le_p(b, 7u << 27 | (h + 12 + n)); stw_le_p(b + h, 12 + n); stw_le_p(b + h + 2, 0xe000);
    b[h + 4] = eid; b[h + 5] = seq; b[h + 6] = option; b[h + 8] = ext;
    memcpy(b + h + 12, p, n);
    out(s, evq(s), b, h + 12 + n);
}

/* ---- what is received ---- */

static void rxd(Mtk *s, uint8_t *b, int *at, int ch, bool uc, bool known, bool enc, uint16_t fc, uint16_t seq, bool trans, int hl)
{
    uint32_t w1 = 1 << 12 | 1 << 13 | 1 << 14 | (known ? s->wcid : 0x3ff) | (enc ? 1 << 11 | 4 << 16 | 1u << 31 : 0);
    int n = 24, pad = (trans ? 14 : hl) % 4 ? 1 : 0, gen = known && (fc & 0x8c) == 0x88 ? s->gen : 5;
    if (C3(s)) {
        stl_le_p(b + 4, 1 << 17 | 1 << 18 | 1 << 19 | (known ? s->wcid : 0xfff) | (enc ? 1 << 16 | 1u << 31 : 0));
        stl_le_p(b + 8, hl << 8 | (trans ? 1 << 7 : 0) | pad << 13 | (enc ? 4 << 16 : 0) | (s->air.ba_rx && uc && known ? 0 : 1u << 30));
        stl_le_p(b + 12, ch << 8 | (uc ? 1 : 2) << 16);
        n = 32; stl_le_p(b + n, fc); stl_le_p(b + n + 8, seq); n += 16;
        if (enc) { uint64_t pn = ++s->air.pn; for (int i = 0; i < 6; i++) { b[n + i] = pn >> 8 * i; } n += 16; }
        stl_le_p(b + n, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); n += 16;
        stl_le_p(b + n, gen > 5 ? 11 | 1 << 7 : ch > 14 ? 0xb : 0); stl_le_p(b + n + 8, gen > 6 ? 13 << 11 | 2 : gen > 5 ? 8 << 11 | 2 : ch > 14 ? 1 << 11 : 0);
        stl_le_p(b + n + 12, 0x7c7c7c7c); n += 16;
        *at = n + 2 * pad;
        return;
    }
    stl_le_p(b + 4, w1); stl_le_p(b + 8, hl << 8 | (trans ? 1 << 13 : 0) | pad << 14 | (s->air.ba_rx && uc && known ? 0 : 1u << 30));
    stl_le_p(b + 12, ch << 8 | (uc ? 1 : 2) << 16);
    stl_le_p(b + n, fc); stl_le_p(b + n + 8, seq); n += 16;                                     /* group 4: of the header */
    if (enc) { uint64_t pn = ++s->air.pn; for (int i = 0; i < 6; i++) { b[n + i] = pn >> 8 * i; } n += 16; }      /* group 1: the number of the packet */
    stl_le_p(b + n, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); n += 8;                             /* group 2: the time */
    stl_le_p(b + n, gen > 5 ? 11 | 1 << 7 | 2 << 12 | 8 << 24 : ch > 14 && known && !(fc & 4) && enc ? 9 | 1 << 7 | 2 << 12 | 4 << 24 : ch > 14 ? 0xb | 1 << 24 : 0 << 24);
    stl_le_p(b + n + 4, 0x7c7c7c7c); n += 8;                                                    /* group 3: rate and strength */
    *at = n + 2 * pad;
}
static void air_to_sta_mgmt(void *c, Ap *a, uint8_t *f, int n)
{
    Mtk *s = c; uint8_t b[1000] = { 0 }; int at;
    if (s->st != S_RUNS) { return; }
    rxd(s, b, &at, a->chan, !(f[4] & 1), a == s->air.on && s->air.authed && f[0] != 0x80 && f[0] != 0x50, false, f[0], lduw_le_p(f + 22), false, 24);
    memcpy(b + at, f, n);
    stl_le_p(b, 2u << 27 | (at + n));
    out(s, DATAQ(s), b, at + n);
}
static void hold_step(void *o)
{
    Mtk *s = o; Msg *m = s->held;
    s->held = NULL;
    if (m) { out(s, DATAQ(s), m->b, m->n); g_free(m->b); g_free(m); }
}
static void air_to_sta(void *c, const uint8_t *eth, int n, bool enc)
{
    Mtk *s = c; uint8_t b[2048] = { 0 }; int at;
    bool mc = eth[0] & 1, qos = !mc;
    uint16_t seq = ((qos ? s->air.qseq++ : s->air.seq++) & 0xfff) << 4, fc = (qos ? 0x88 : 0x08) | 0x200 | (enc ? 0x4000 : 0);
    if (s->st != S_RUNS) { return; }
    SAY(s, "for the station: %d bytes, type %02x%02x%s", n, eth[12], eth[13], enc ? ", encrypted" : "");
    rxd(s, b, &at, s->air.on->chan, !mc, true, enc, fc & ~0x4000, seq, s->htrans, qos ? 26 : 24);
    if (s->htrans) { memcpy(b + at, eth, n); n += at; }
    else {
        uint8_t *h = b + at;
        stw_le_p(h, fc); memcpy(h + 4, eth, 6); memcpy(h + 10, s->air.on->bssid, 6); memcpy(h + 16, eth + 6, 6); stw_le_p(h + 22, seq); h += qos ? 26 : 24;
        memcpy(h, "\xaa\xaa\x03\0\0\0", 6); memcpy(h + 6, eth + 12, n - 12);
        n = at + (qos ? 26 : 24) + 6 + n - 12;
    }
    stl_le_p(b, 2u << 27 | 3 << 23 | n);
    if (s->swap && s->air.ba_rx && qos && n > 1000 && !s->held && (seq >> 4) % 8 == 3) {
        /* this one waits for the next */
        Msg *m = g_new(Msg, 1); m->b = g_memdup2(b, n); m->n = n;
        s->held = m; timer_mod(s->hold, now() + 5); return;
    }
    out(s, DATAQ(s), b, n);
    hold_step(s);
}
static void air_to_lan(void *c, const uint8_t *b, int n) { Mtk *s = c; qemu_send_packet(qemu_get_queue(s->nic), b, n); }
static void air_err(void *c, const char *w) { Mtk *s = c; ERR(s, "%s", w); }
static ssize_t mtk_receive(NetClientState *nc, const uint8_t *b, size_t n)
{
    Mtk *s = qemu_get_nic_opaque(nc);
    if (!air_open(&s->air) || n > 1514 || n < 14 || s->dead) { return n; }
    if (!(b[0] & 1) && memcmp(b, s->conf.macaddr.a, 6)) { return n; }
    if (g_queue_get_length(&s->out[2]) > 512) { return n; }
    air_to_sta(s, b, n, s->air.on->wpa);
    return n;
}
static NetClientInfo mtk_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = mtk_receive };

/* ---- the firmware's commands ---- */

static void scan_done(Mtk *s)
{
    uint8_t d[600] = { 0 };
    d[0] = s->scan_seq; d[4] = s->nchans; d[6] = 1; memcpy(d + 17, "00", 2);
    SAY(s, "scan of %d channels done", s->nchans);
    s->nchans = 0;
    if (C3(s)) { static const uint8_t t[16] = { 0, 0, 0, 0, 0, 0, 4, 0, 2, 0, 8, 0, 41, 'D', 'E', 0 }; event(s, 0x0e, 0, 0, 4, t, 16); return; }
    event(s, 0x0d, 0, 0, 0, d, sizeof(d));
}
static void scan_step(void *o)
{
    Mtk *s = o;
    if (s->st != S_RUNS || !s->nchans || s->dead) { return; }
    if (s->at == s->nchans) { scan_done(s); return; }
    for (int i = 0; i < 2; i++) { if (s->chans[s->at].ch == s->air.ap[i].chan && s->chans[s->at].band == (s->air.ap[i].freq > 5000 ? 2 : 1)) { air_beacon(&s->air, &s->air.ap[i], 0x80); air_beacon(&s->air, &s->air.ap[i], 0x50); } }
    s->at++;
    timer_mod(s->scan, now() + 15);
}
static void beacon_step(void *o)
{
    Mtk *s = o;
    if (s->st == S_RUNS && !s->dead && !s->nchans) {
        for (int i = 0; i < 2; i++) { if (s->on_ch == s->air.ap[i].chan) { air_beacon(&s->air, &s->air.ap[i], 0x80); } }
        if (s->air.assoc && s->air.keyed && !s->air.ba_rx && !(s->air.beacons++ % 8)) { air_addba(&s->air); }
    }
    timer_mod(s->beacon, now() + 100);
}
static void starec(Mtk *s, const uint8_t *p, int n)
{
    int idx = p[1] | p[6] << 8, k = 8;
    for (int i = 0; i < lduw_le_p(p + 2) && k + 4 <= n; i++) {
        int tag = lduw_le_p(p + k), len = lduw_le_p(p + k + 2);
        const uint8_t *t = p + k;
        if (len < 4 || k + len > n) { ERR(s, "STA_REC: part %d of %d bytes in %d", tag, len, n - k); return; }
        SAY(s, "  station %d: part %d, %d bytes", idx, tag, len);
        if (tag == 0) {         /* basic: conn_type, conn_state, qos, aid, address */
            if (t[8] && !memcmp(t + 12, s->air.on ? s->air.on->bssid : s->air.ap[0].bssid, 6)) { s->wcid = idx; SAY(s, "  the access point is station %d, state %d", idx, t[8]); }
        } else if (tag == 17 || tag == 12) {       /* a key; the state of "add" is upside down */
            if (t[4] == 0) {
                for (int j = 0; j < t[5] && 8 + 36 * (j + 1) <= len; j++) {
                    const uint8_t *q = t + 8 + 36 * j;
                    SAY(s, "  key %d of kind %d, %d bytes, for station %d", q[2], q[0], q[3], idx);
                    if (q[0] == 5) { air_key(&s->air, q[2] == 0, q + 4, q[3]); }
                }
            }
        } else if (tag == 0x27 && len >= 68) {          /* a key, for the newer kind */
            if (t[4]) { SAY(s, "  key %d of kind %d, %d bytes, for station %d", t[16], t[15], t[17], idx); if (t[15] == 4) { air_key(&s->air, t[6], t + 20, t[17]); } }
        } else if (tag == 0x2b) { s->htrans = !t[6]; SAY(s, "  header translation %s", s->htrans ? "on" : "off");
        } else if (tag == 13) {                 /* what was in the table of older chips: header translation */
            int m = lduw_le_p(t + 4), z = 8;     /* (the header of wtbl_req: wlan_idx, operation, number) */
            (void)m;
            while (z + 8 <= len - 4) { int tg = lduw_le_p(t + 4 + z), l = lduw_le_p(t + 4 + z + 2); if (l < 4) { break; } if (tg == 6) { s->htrans = !t[4 + z + 6]; SAY(s, "  header translation %s", s->htrans ? "on" : "off"); } z += l; }
        } else if (tag == 6) { SAY(s, "  aggregates: %s, TID %d, window %d", t[5] == 1 ? "of the station" : t[5] == 2 ? "of the access point" : "none", t[4], lduw_le_p(t + 10)); }
        k += len;
    }
}
static void reply(Mtk *s, bool uni, int cid, int seq, const void *p, int n)
{
    uint8_t e[8] = { cid };
    if (uni) { event(s, 1, 0, seq, 0, e, 8); } else { event(s, cid, 0, seq, 0, p, n); }
}
static void restart(Mtk *s)
{
    s->st = S_ROM; s->patches = s->regions = s->dl_len = s->dl_got = 0; s->sem = false; s->nchans = 0; s->on_ch = 0; s->wcid = 0; s->htrans = s->dead = s->dying = false; if (s->held) { g_free(s->held->b); g_free(s->held); s->held = NULL; } s->ntok = 0;
    s->air.authed = s->air.assoc = s->air.keyed = s->air.ba_rx = s->air.ba_tx = s->air.has_key = s->air.has_gtk = false; s->air.step = 0;
    timer_del(s->air.eapol); timer_del(s->fail); timer_del(s->scan);
    for (int r = 0; r < NRX; r++) { Msg *m; while ((m = g_queue_pop_head(&s->out[r]))) { g_free(m->b); g_free(m); } }
    R(s, MISC) = 0;             /* (1 once it was told to start: ready to be loaded; 3 when the firmware runs) */
}
static void fail_step(void *o)
{
    Mtk *s = o; uint8_t d[64];
    SAY(s, "the firmware fails now");
    memcpy(d, "ASSERT at the test's order", 27); memset(d + 27, 0, 37);
    s->crash = 0;
    if (s->silent) { s->dead = true; return; }
    event(s, C3(s) ? 0x0a : 0xf0, 0, 0, C3(s) ? 4 : 0, d, 64); s->dying = true;
}
static void command(Mtk *s, uint8_t *b, int n)
{
    uint32_t w0 = ldl_le_p(b); int len, cid, seq, ext = 0, m; uint8_t *p; bool uni;
    if (n < 48 || (w0 & 0xffff) != n || (w0 >> 23 & 3) != 2 || w0 >> 25 != 0x20) { ERR(s, "a command with descriptor %08x of %d bytes", w0, n); return; }
    len = lduw_le_p(b + 32); uni = !(lduw_le_p(b + 34) & 0x8000); seq = b[39];
    if (len != n - 32 || b[37] != 0xa0 || !seq || seq > 15) { ERR(s, "a command of %d bytes in %d, kind %02x, number %d", len, n, b[37], seq); return; }
    if (uni) { cid = lduw_le_p(b + 34); p = b + 48; m = n - 48; } else { cid = b[36]; ext = b[41]; p = b + 64; m = n - 64; if (m < 0) { ERR(s, "a short command"); return; } }
    SAY(s, "command %s%02x%s%02x, %d bytes, number %d", uni ? "u" : "", cid, ext ? "/" : " ", ext, m, seq);
    if (uni) {
        if (s->st != S_RUNS) { ERR(s, "command u%02x, but the firmware does not run", cid); return; }
        if (cid == 3) { starec(s, p, m); }
        else if (cid == 2 && m >= 4) {      /* the network: its parts */
            for (int k = 4; k + 4 <= m;) { int t = lduw_le_p(p + k), l = lduw_le_p(p + k + 2); if (l < 4 || k + l > m) { ERR(s, "BSS_INFO: part %d of %d bytes in %d", t, l, m - k); break; }
                if (t == 0) { SAY(s, "  network %d: %s, %02x:%02x", p[0], p[k + 4] ? "on" : "off", p[k + 16], p[k + 17]); }
                if (t == 2) { s->on_ch = p[k + 4]; SAY(s, "  it is on channel %d", s->on_ch); }
                k += l; }
        } else if (cid == 0x27 && m >= 28) {      /* may I stay on a channel? */
            uint8_t g[24] = { 0 };
            if (lduw_le_p(p + 4) == 0) {
                s->on_ch = p[10]; SAY(s, "  stays on channel %d for %u ms", s->on_ch, ldl_le_p(p + 20));
                if (C3(s)) { reply(s, true, cid, seq, NULL, 0); }
                stw_le_p(g + 6, 20); g[8] = p[8]; g[9] = p[9]; g[11] = p[10]; g[13] = p[12]; g[17] = p[19]; stl_le_p(g + 20, ldl_le_p(p + 20));
                event(s, 0x27, 0, 0, 4, g, 24);
            }
            return;     /* (its driver does not wait) */
        }
        else if (C3(s) && cid == 0x0e) {       /* what the chip can do, or an order in words */
            uint8_t d[100] = { 5 }; int k = 4; static const uint8_t phy[13] = { 1, 1, 1, 2, 2, 0, 1, 1, 1, 1, 3, 1, 1 };
            if (lduw_le_p(p + 4) != 3) { SAY(s, "  \"%.40s\"", p + 4 + 4 + 8); return; }
            d[k] = 7; d[k + 2] = 12; memcpy(d + k + 4, s->conf.macaddr.a, 6); k += 12;
            d[k] = 8; d[k + 2] = 20; memcpy(d + k + 4, phy, 13); k += 20;
            d[k] = 0x18; d[k + 2] = 8; k += 8;
            d[k] = 0x20; d[k + 2] = 12; k += 12;
            d[k] = 0x22; d[k + 2] = 16; k += 16;
            event(s, 0x0e, 0, seq, 0, d, k); return;
        } else if (C3(s) && cid == 0x2d) { uint8_t d[80] = { 0 }; d[4] = 1; d[6] = 76; memcpy(d + 12, p + 8, 4); stl_le_p(d + 16, 1); event(s, 0x2d, 0, seq, 0, d, 80); return; }
        else if (C3(s) && cid == 0x07) {        /* the computer goes to sleep, or wakes */
            uint8_t d[24] = { 0 }; d[6] = 20; d[16] = 2; d[17] = d[18] = 2; d[19] = p[8]; SAY(s, "  the host %s", p[8] ? "sleeps" : "is awake"); event(s, 3, 0, 0, 4, d, 24); return;
        } else if (C3(s) && cid == 0x16) {
            bool any = false;
            for (int k = 4; k + 4 <= m;) { int t = lduw_le_p(p + k), l = lduw_le_p(p + k + 2); if (l < 4 || k + l > m) { ERR(s, "SCAN: part %d of %d bytes in %d", t, l, m - k); break; }
                if (t == 2) { SAY(s, "  no more scan"); s->nchans = 0; }
                if (t == 12) { any = true; s->nchans = s->at = 0; for (int i = 0; i < p[k + 5] && i < 64; i++) { s->chans[s->nchans].band = p[k + 8 + 2 * i]; s->chans[s->nchans++].ch = p[k + 9 + 2 * i]; } }
                k += l; }
            if (any) { SAY(s, "  scan of %d channels", s->nchans); if (!s->nchans) { ERR(s, "a scan of nothing"); } timer_mod(s->scan, now() + 15); }
        }
        if (!C3(s) || (b[43] & 1)) { reply(s, true, cid, seq, NULL, 0); }
        return;
    }
    switch (cid) {
    case 0x10: { uint8_t e[4] = { 0 }; int v;
        if (ldl_le_p(p) == 1) { v = s->st == S_PATCH ? 1 : 2; s->sem = true; } else { v = 3; if (!s->sem) { ERR(s, "releases what it does not hold"); } s->sem = false; }
        event(s, 4, v, seq, 0, e, 4); break; }
    case 0x01: case 0x05:
        if (s->st == S_RUNS) { ERR(s, "firmware for a chip that runs"); }
        if (s->dl_got != s->dl_len) { ERR(s, "%u of %u bytes came", s->dl_got, s->dl_len); }
        s->dl_at = ldl_le_p(p); s->dl_len = ldl_le_p(p + 4); s->dl_got = 0;
        SAY(s, "  %u bytes for %08x, mode %08x", s->dl_len, s->dl_at, ldl_le_p(p + 8));
        if (cid == 5) { s->patches++; } else { s->regions++; }
        event(s, 1, 0, seq, 0, "\0\0\0", 4); break;
    case 0x07:
        if (s->dl_got != s->dl_len || !s->patches) { ERR(s, "the patch is not whole: %u of %u", s->dl_got, s->dl_len); }
        s->st = S_PATCH; event(s, 1, 0, seq, 0, "\0\0\0", 4); break;
    case 0x02:
        if (s->dl_got != s->dl_len || !s->regions || s->st != S_PATCH) { ERR(s, "the firmware is not whole: %u of %u, %u regions", s->dl_got, s->dl_len, s->regions); }
        event(s, 1, 0, seq, 0, "\0\0\0", 4); flush(s);
        s->st = S_RUNS; R(s, MISC) = 3; SAY(s, "the firmware runs"); break;
    case 0x04: case 0xef: SAY(s, "  start"); if (s->st != S_RUNS) { R(s, MISC) = 1; } break;
    case 0x8a: {
        uint8_t d[200] = { 4 }; int k = 4;
        const uint8_t phy[12] = { 1, 1, 1, 2, 2, 0, 1, 1, 1, 1, 3, 1 };
        stl_le_p(d + k, 7); stl_le_p(d + k + 4, 8); memcpy(d + k + 8, s->conf.macaddr.a, 6); k += 16;
        stl_le_p(d + k, 8); stl_le_p(d + k + 4, 12); memcpy(d + k + 8, phy, 12); k += 20;
        stl_le_p(d + k, 0x18); stl_le_p(d + k + 4, 4); k += 12;                                  /* no 6 GHz */
        stl_le_p(d + k, 0x20); stl_le_p(d + k + 4, 8); k += 16;
        event(s, 0x8a, 0, seq, 0, d, k); break; }
    case 0x03: {        /* scan */
        int c = p[8 + 4 * 36 + 7], x, z = 8 + 4 * 36 + 8;
        if (m < z + 64 + 2 + 600 + 4 + 64) { ERR(s, "a scan of %d bytes", m); break; }
        s->scan_seq = p[0]; s->nchans = 0; s->at = 0;
        x = p[z + 64 + 2 + 600];
        for (int i = 0; i < c && i < 32; i++) { s->chans[s->nchans].band = p[z + 2 * i]; s->chans[s->nchans++].ch = p[z + 2 * i + 1]; }
        for (int i = 0; i < x && i < 32; i++) { const uint8_t *q = p + z + 64 + 2 + 600 + 4 + 2 * i; s->chans[s->nchans].band = q[0]; s->chans[s->nchans++].ch = q[1]; }
        SAY(s, "  scan of %d and %d channels, %d names, %d bytes of elements", c, x, p[4], lduw_le_p(p + z + 64));
        if (!s->nchans) { ERR(s, "a scan of nothing"); }
        timer_mod(s->scan, now() + 15); break; }
    case 0x1b: if (s->nchans) { timer_del(s->scan); scan_done(s); } break;
    case 0xed:
        if (ext == 0x01) { uint8_t d[24] = { 0 }; memcpy(d, p, 4); stl_le_p(d + 4, 1); event(s, 0xed, ext, seq, 0, d, 24); }
        else if (ext == 0x2c) { uint8_t d[8] = { 0 }; stl_le_p(d + 4, 45); event(s, 0xed, ext, seq, 0, d, 8); }
        else if (b[43]) { event(s, 0xed, ext, seq, 0, "\0\0\0\0\0\0\0", 8); }
        break;
    case 0xc0: if (b[38] == 0) { uint8_t d[8]; memcpy(d, p, 4); stl_le_p(d + 4, 0); event(s, 5, 0, seq, 0, d, 8); } break;
    default: if (b[38] == 0) { event(s, cid, 0, seq, 0, "\0\0\0\0\0\0\0", 8); } break;       /* (a question) */
    }
}

/* ---- what the driver sends ---- */

static void free_step(void *o)
{
    Mtk *s = o; uint8_t b[8 + 4 * 66] = { 0 };
    if (!s->ntok || s->dead) { s->ntok = 0; return; }
    if (C3(s)) {
        int k = 12;
        stl_le_p(b + 4, 5 << 16); stl_le_p(b + 8, 1u << 31 | s->wcid << 12);
        for (int i = 0; i < s->ntok; i += 2, k += 4) { stl_le_p(b + k, s->tok[i] | (i + 1 < s->ntok ? s->tok[i + 1] : 0x7fff) << 15); }
        stl_le_p(b, 6u << 27 | s->ntok << 16 | k); out(s, evq(s), b, k); s->ntok = 0; return;
    }
    stl_le_p(b, 6u << 27 | s->ntok << 16 | (12 + 4 * s->ntok));
    stl_le_p(b + 8, 1u << 31 | s->wcid << 14);
    for (int i = 0; i < s->ntok; i++) { stl_le_p(b + 12 + 4 * i, s->tok[i] << 16 | 1); }
    out(s, evq(s), b, 12 + 4 * s->ntok);
    s->ntok = 0;
}
static void frame(Mtk *s, uint64_t at, int n)
{
    uint8_t d[64], f[2600]; int len = 0; uint32_t w[8]; bool last = false, eth; unsigned hinfo, fmt, wcid;
    if (n != 64) { ERR(s, "a descriptor of %d bytes for a frame", n); return; }
    pci_dma_read(&s->dev, at, d, 64);
    for (int i = 0; i < 8; i++) { w[i] = ldl_le_p(d + 4 * i); }
    if (C3(s)) { hinfo = w[1] >> 16 & 31; fmt = w[1] >> 14 & 3; wcid = w[1] & 0xfff; } else { hinfo = w[1] >> 11 & 31; fmt = w[1] >> 16 & 3; wcid = w[1] & 0x3ff; }
    if ((w[0] >> 23 & 3) || (!C3(s) && !(w[1] >> 31))) { ERR(s, "a frame with descriptor %08x %08x", w[0], w[1]); }
    if (!(lduw_le_p(d + 32) & 0x8000)) { ERR(s, "a frame without a number"); return; }
    for (int i = 0; i < 4 && !last; i++) {
        const uint8_t *p = d + 40 + 12 * (i / 2); uint32_t a = ldl_le_p(i & 1 ? p + 8 : p); int l = lduw_le_p(i & 1 ? p + 6 : p + 4);
        last = l & 0x8000; l &= 0xfff;
        if (len + l > sizeof(f)) { ERR(s, "a frame too long"); return; }
        pci_dma_read(&s->dev, a, f + len, l); len += l;
    }
    if (!last) { ERR(s, "a frame without an end"); }
    if (len + 32 != (w[0] & 0xffff)) { ERR(s, "a frame of %d bytes, told as %u", len, (w[0] & 0xffff) - 32); }
    eth = fmt == 0;
    if (!eth && fmt != 2) { ERR(s, "a frame of kind %u", fmt); }
    if (!eth && hinfo * 2 != ((f[0] & 0x8c) == 0x88 ? 26 : 24)) { ERR(s, "a header told as %u bytes, frame %02x", hinfo * 2, f[0]); }
    if ((eth || (f[0] & 0x0c) == 0x08) && wcid != s->wcid && !(f[0] & 0x40)) { ERR(s, "data for station %u, the access point is %d", wcid, s->wcid); }
    /* first that it is sent, then what comes of it */
    if ((w[5] & 0xff) >= 3 && (w[5] >> 10 & 1)) {
        uint8_t t[64] = { 0 };
        if (C3(s)) { stl_le_p(t, 64); stl_le_p(t + 16, 1 << 6 | 0xb); stl_le_p(t + 24, wcid << 16); stl_le_p(t + 28, (w[5] & 0xff) << 24); out(s, evq(s), t, 64); }
        else { stl_le_p(t, 40); stl_le_p(t + 8, 1 << 6 | 0xb); stl_le_p(t + 16, wcid << 16); stl_le_p(t + 20, (w[5] & 0xff) << 24);
        out(s, evq(s), t, 40); }
    }
    s->tok[s->ntok++] = lduw_le_p(d + 32) & 0x7fff;
    if (s->ntok == 32) { free_step(s); } else if (s->ntok == 1) { timer_mod(s->free, now() + 1); }
    { bool was = s->air.assoc; air_sent(&s->air, f, len, eth, w[3] >> 1 & 1, false);
      if (!was && s->air.assoc && s->crash) { timer_mod(s->fail, now() + s->crash); } }
}
static void kick(void *o)
{
    Mtk *s = o; uint8_t *b;
    if ((R(s, GLO) & 1) && !s->fw_own) {
        b = g_malloc(1 << 14);
        for (int i = 0; i < NTX; i++) {
            int r = (i + 16) % NTX;             /* (the firmware's ring first: what follows counts what came) */
            uint32_t *q = &R(s, TXR(r)), size = q[1] & 0xfff;
            int k = 0;
            while (size && q[3] != q[2]) {
                uint8_t d[16]; uint32_t c, l; uint64_t a;
                if (q[2] >= size) { ERR(s, "ring %d of %u points at %u", r, size, q[2]); break; }
                pci_dma_read(&s->dev, q[0] + 16 * q[3], d, 16);
                c = ldl_le_p(d + 4); l = c >> 16 & 0x3fff; a = ldl_le_p(d) | (uint64_t)(ldl_le_p(d + 12) & 15) << 32;
                if (c >> 31) { ERR(s, "slot %u of ring %d was already sent (it points at %u)", q[3], r, q[2]); }
                if (!(c >> 30 & 1)) { ERR(s, "slot %u of ring %d: more than one part (%08x)", q[3], r, c); }
                if (!s->dead) {
                    if (r == 16) { s->dl_got += l; }
                    else if (r == 17 || r == 15) { pci_dma_read(&s->dev, a, b, l); if ((r == 15) != (s->id != 0x7961)) { ERR(s, "a command in ring %d", r); } command(s, b, l); }
                    else { frame(s, a, l); }
                }
                stl_le_p(d + 4, c | 1u << 31); pci_dma_write(&s->dev, q[0] + 16 * q[3] + 4, d + 4, 4);
                q[3] = (q[3] + 1) % size; k++;
            }
            if (k) { R(s, INT_STA) |= r >= 15 ? 1 << (25 + r - 15) : 1 << (4 + r); }
        }
        g_free(b);
    }
    flush(s);
}

/* ---- registers ---- */

static uint32_t chip(Mtk *s, uint32_t a)         /* an address of the chip, for one of the window */
{
    if (C3(s)) { return a >= 0x130000 && a < 0x140000 ? (R(s, 0x155024) >> 16 == 0x1850 ? R(s, 0x120) : (R(s, 0x155024) >> 16) << 16 | (a & 0xffff)) : a; }
    return a >= 0x40000 && a < 0x50000 ? (R(s, REMAP) & 0xffff) << 16 | (a & 0xffff) : a;
}
static uint64_t mtk_read(void *o, hwaddr at, unsigned size)
{
    Mtk *s = o; uint32_t a = chip(s, at);
    switch (a) {
    case 0x70010200: return s->id;
    case 0x70010204: return 0x8a10;
    case 0x70010020: return 0;
    case 0x18060010: return 0;
    case LPCTL: return s->fw_own ? 4 : 0;
    case 0xc1604: if (s->id == 0x7927) { return s->busy ? 0 : 0x1d1e; } break;
    }
    if (a >= BAR) { return a == 0x18000140 ? R(s, 0x40140) : 0; }
    if (s->fw_own && ((a >= TXR(0) && a < RXR(8)) || (a >= 0x20000 && a < 0x30000))) { ERR(s, "register %05x is read while the chip sleeps", a); }
    return R(s, a);
}
static void mtk_write(void *o, hwaddr at, uint64_t v, unsigned size)
{
    Mtk *s = o; uint32_t a = chip(s, at);
    if (C3(s) && a == 0xf0140) {
        if ((R(s, a) & 1) && !(v & 1)) { SAY(s, "reset"); restart(s); }
        R(s, a) = (v & 1) | (v & 1 ? 0x10 : 0); return;
    }
    if (a == 0x1f8600 && s->id == 0x7927) { if ((v & 0x10) && !s->busy) { SAY(s, "reset"); restart(s); } s->busy = v & 0x10; R(s, a) = v; return; }
    if (a == 0x18000140) {
        uint32_t was = R(s, 0x40140);
        if ((was & 1) && !(v & 1)) { SAY(s, "reset"); restart(s); }
        R(s, 0x40140) = (v & 1) | (v & 1 ? 0x10 : 0); return;
    }
    if (a >= BAR) { return; }
    if (s->fw_own && ((a >= TXR(0) && a < RXR(8)) || (a >= 0x20000 && a < 0x30000))) { ERR(s, "register %05x is written while the chip sleeps", a); }
    switch (a) {
    case INT_STA: R(s, a) &= ~v; irq(s); return;
    case INT_ENA: case PCIE_INT: R(s, a) = v; irq(s); return;
    case MCU_CMD: R(s, a) &= ~v; return;
    case LPCTL:
        if (v & 1) { if (!s->fw_own) { SAY(s, "sleeps"); } s->fw_own = true; if (s->st == S_RUNS && ++s->sleeps % 4 == 0) { R(s, DUMMY) = 0; R(s, GLO) &= ~5; SAY(s, "forgets its rings"); } }
        if (v & 2) { if (s->fw_own) { SAY(s, "wakes"); } s->fw_own = false; }
        qemu_bh_schedule(s->bh); return;
    case GLO: R(s, a) = v & ~0xa; qemu_bh_schedule(s->bh); return;
    case 0xd420c: for (int i = 0; i < NTX; i++) { if (v >> i & 1) { R(s, TXR(i) + 12) = 0; } } return;
    case 0xd4280: for (int i = 0; i < NRX; i++) { if (v >> i & 1) { R(s, RXR(i) + 12) = 0; } } return;
    case 0xd4100: if ((R(s, a) & 0x10) && !(v & 0x10)) { for (int i = 0; i < NTX; i++) { R(s, TXR(i) + 12) = 0; } for (int i = 0; i < NRX; i++) { R(s, RXR(i) + 12) = 0; } } R(s, a) = v; return;
    }
    R(s, a) = v;
    if ((a >= TXR(0) && a < TXR(NTX) && (a & 15) == 8) || (a >= RXR(0) && a < RXR(NRX) && (a & 15) == 8)) { qemu_bh_schedule(s->bh); }
}
static const MemoryRegionOps mtk_ops = { .read = mtk_read, .write = mtk_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 4, .max_access_size = 4 }, .impl = { .min_access_size = 4, .max_access_size = 4 } };

static void mtk_realize(PCIDevice *dev, Error **errp)
{
    Mtk *s = TESTMTK(dev);
    s->reg = g_malloc0(BAR); s->fw_own = true; R(s, C3(s) ? 0xf0140 : 0x40140) = 0x11;
    pci_set_word(dev->config + PCI_DEVICE_ID, s->id);
    if (s->id == 0x0608) { s->id = 0x7961; }   /* the MT7921K: another number on the bus, the same chip */
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init_io(&s->bar, OBJECT(s), &mtk_ops, s, "testmtk", BAR);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_MEM_TYPE_64 | PCI_BASE_ADDRESS_MEM_PREFETCH, &s->bar);
    if (msi_init(dev, 0xe0, 1, true, true, errp)) { return; }
    pcie_endpoint_cap_init(dev, 0x80);
    s->bh = qemu_bh_new(kick, s);
    s->hold = timer_new_ms(QEMU_CLOCK_VIRTUAL, hold_step, s); s->scan = timer_new_ms(QEMU_CLOCK_VIRTUAL, scan_step, s);
    s->fail = timer_new_ms(QEMU_CLOCK_VIRTUAL, fail_step, s); s->beacon = timer_new_ms(QEMU_CLOCK_VIRTUAL, beacon_step, s); s->free = timer_new_ms(QEMU_CLOCK_VIRTUAL, free_step, s);
    for (int i = 0; i < NRX; i++) { g_queue_init(&s->out[i]); }
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    s->air = (Air){ .card = s, .who = "mtk", .mac = s->conf.macaddr.a, .mgmt = air_to_sta_mgmt, .data = air_to_sta, .lan = air_to_lan, .err = air_err, .log = s->log };
    air_init(&s->air, s->ssid ? s->ssid : "FreeTNU-MTK", s->pass ? s->pass : "freetnu-wifi");
    timer_mod(s->beacon, now() + 100);
    s->nic = qemu_new_nic(&mtk_net, &s->conf, object_get_typename(OBJECT(dev)), dev->qdev.id, &dev->qdev.mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
}
static const Property mtk_props[] = {
    DEFINE_NIC_PROPERTIES(Mtk, conf),
    DEFINE_PROP_STRING("ssid", Mtk, ssid), DEFINE_PROP_STRING("pass", Mtk, pass),
    DEFINE_PROP_UINT32("device", Mtk, id, 0x7961), DEFINE_PROP_UINT32("msi", Mtk, msi, 1), DEFINE_PROP_UINT32("swap", Mtk, swap, 0),
    DEFINE_PROP_UINT32("crash", Mtk, crash, 0), DEFINE_PROP_UINT32("silent", Mtk, silent, 0), DEFINE_PROP_UINT32("log", Mtk, log, 0), DEFINE_PROP_UINT32("gen", Mtk, gen, 6),
};
static void mtk_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = mtk_realize; k->vendor_id = 0x14c3; k->device_id = 0x7961; k->revision = 0;
    k->subsystem_vendor_id = 0x1a3b; k->subsystem_id = 0x4680; k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_props(DEVICE_CLASS(c), mtk_props);
}
static const TypeInfo mtk_info = { .name = TYPE_TESTMTK, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Mtk), .class_init = mtk_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void mtk_register(void) { type_register_static(&mtk_info); }
type_init(mtk_register)
