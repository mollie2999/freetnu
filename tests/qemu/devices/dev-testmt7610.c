/* testmt7610, usb-testmt7610: MediaTek's MT7610, MT7630 and MT7650 as far as their driver sees them (linuxwlan/own/mt76
 * with mt76x02 of Linux), on PCI Express and on USB, with the two access points of testap.h behind them.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No firmware runs here: this answers as it
 * would. There are the power switch, the efuse, both ways to load the firmware, its messages, the radio's registers
 * behind their door, the baseband's measuring, the rings or the pipes, the keys, what became of the frames.
 *   device=      0x7610 (the default), 0x7630 (2.4 GHz only), 0x7650
 *   netdev=      where both access points lead (-netdev user,id=n -device testmt7610,netdev=n)
 *   ssid= pass=  the network on channel 36 (0x7630: on 1), WPA2 ("FreeTNU-MT0", "freetnu-wifi"); the open one on channel 6
 *   tssi=0       the card does not measure what it sends: it goes by its thermometer
 *   log=1        what the driver does, on stderr; what it does wrong is always told, as "mt0: ERROR"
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
#include "hw/core/qdev-properties.h"
#include "hw/usb/usb.h"
#include "../usb/desc.h"
#include "qom/object.h"
#include "testap.h"

#define BAR (1 << 20)
typedef struct { int n; uint32_t info; uint8_t b[]; } Msg;
typedef struct Mt0 {
    void *bus; bool usb;
    NICState *nic; NICConf conf;
    char *ssid, *pass;
    uint32_t id, log, tssi;
    uint32_t reg[0x40000 / 4];
    uint8_t rf[8][128], rfw[8][128], ee[512];
    bool on, runs, was_on;
    uint32_t loaded, cal[256];
    GQueue rx, ev;                      /* what waits for the driver: frames, answers */
    struct { uint32_t a, b; } stat[64]; unsigned sh, st;
    Air air; QEMUTimer *beacon; QEMUBH *bh;
    unsigned errors; uint64_t gpn;
    void (*wake)(struct Mt0 *);
} Mt0;
#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "mt0: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "mt0: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define R(s, a) ((s)->reg[(a) / 4])

static void aes(const uint8_t k[16], const uint8_t *in, uint8_t *out, int n)
{
    g_autoptr(QCryptoCipher) c = qcrypto_cipher_new(QCRYPTO_CIPHER_ALGO_AES_128, QCRYPTO_CIPHER_MODE_ECB, k, 16, &error_abort);
    qcrypto_cipher_encrypt(c, in, out, n, &error_abort);
}

/* CCMP: the group's frames come as they are: with this card the system opens them. h: the frame's header of hn bytes, d: n bytes of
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

/* ---- the radio ---- */

/* The first 20 MHz that it listens to, in MHz, from what the driver made the oscillator of; 0: nonsense. The middle is
 * unit * (N + a fraction), the unit 15, 30 or 60 MHz, twice that for 5 GHz. */
static int freq(Mt0 *s)
{
    const uint8_t *r = s->rf[0];
    bool g = s->rf[5][0] == 0x45 && s->rf[6][0] == 0x44, a = s->rf[5][0] == 0x44 && s->rf[6][0] == 0x45;
    static const int unit[4] = { 30, 15, 0, 60 }; static const int wide[4] = { 0, 0, 10, 30 };
    int n = r[29] | (r[30] & 1) << 8, w = R(s, 0x2004) >> 3 & 3, part = R(s, 0x2300) >> 8 & 3;
    double k = r[30] & 0x80 ? (r[26] | r[27] << 8 | (r[28] & 3) << 16) / 262144.0 : (r[31] & 31) / (8.0 + (r[32] & 31));
    if (g == a || !(r[4] & 0x80)) { return 0; }
    return (int)(unit[r[24] & 3] * (a ? 2 : 1) * (n + k) + 0.5) - wide[w] + 20 * part;
}
static bool tuned(Mt0 *s, Ap *a) { return freq(s) == a->freq; }

/* ---- to the driver ---- */

static void put(Mt0 *s, GQueue *q, uint32_t info, const uint8_t *b, int n)
{
    Msg *m = g_malloc(sizeof(*m) + n);
    if (g_queue_get_length(q) > 400) { g_free(m); return; }
    m->n = n; m->info = info; memcpy(m->b, b, n);
    g_queue_push_tail(q, m); s->wake(s);
}
static bool hears(Mt0 *s) { return s->on && s->runs && (R(s, 0x1004) & 8); }
/* A frame of 802.11 (h: its header) from an access point: what the receiver says of it, two bytes to an even place */
static void rx80211(Mt0 *s, Ap *a, const uint8_t *f, int h, int n, bool open)
{
    uint8_t o[2600] = { 0 }; int pad = h & 2, w = 0xff; bool uc = !(f[4] & 1);
    if (!hears(s)) { return; }
    for (int i = 0; i < 128; i++) { uint8_t m[8]; stl_le_p(m, R(s, 0x1800 + 8 * i)); stl_le_p(m + 4, R(s, 0x1804 + 8 * i)); if (!memcmp(m, a->bssid, 6)) { w = i; break; } }
    if (uc && memcmp(f + 4, s->conf.macaddr.a, 6)) { return; }
    stl_le_p(o, (uc ? 1 << 4 : 1 << 6) | (open ? 1 << 16 | 2 << 19 : 0) | (pad ? 1 << 14 : 0) | 1 << 13 | ((f[0] & 0x0c) == 8 ? 2 : 0));
    stl_le_p(o + 4, w | n << 16);
    stw_le_p(o + 10, a->freq > 5000 ? 1 << 13 : 1 << 13);     /* 6 Mbit/s */
    o[12] = o[13] = (uint8_t)-50;
    memcpy(o + 32, f, h); memcpy(o + 32 + h + pad, f + h, n - h);
    put(s, &s->rx, 32 + pad + n, o, 32 + pad + n);
}
static void mgmt(void *o, Ap *a, uint8_t *f, int n) { Mt0 *s = o; if (tuned(s, a)) { rx80211(s, a, f, 24, n, false); } }
static bool key_of(Mt0 *s, int w)       /* does the card have the pairwise key at this place? */
{
    uint8_t k[16];
    if ((R(s, 0xa800 + 4 * w) >> 1 & 7) != 4) { return false; }
    for (int i = 0; i < 4; i++) { stl_le_p(k + 4 * i, R(s, 0x8000 + 32 * w + 4 * i)); }
    if (!s->air.has_key) { air_key(&s->air, true, k, 16); }
    return s->air.has_key;
}
static void data(void *o, const uint8_t *eth, int n, bool enc)
{
    Mt0 *s = o; uint8_t f[2400] = { 0x88, 0x02 }; int h = 26, len = n - 14 + 8, at = h, w = -1; bool mc = eth[0] & 1;
    if (len > 2300 || !tuned(s, s->air.on)) { return; }
    if (mc) { f[0] = 0x08; at = h = 24; }
    memcpy(f + 4, eth, 6); memcpy(f + 10, s->air.on->bssid, 6); memcpy(f + 16, eth + 6, 6);
    stw_le_p(f + 22, ((mc ? s->air.seq++ : s->air.qseq++) & 0xfff) << 4);
    if (enc && s->air.on->wpa) {
        uint64_t pn = mc ? ++s->gpn : ++s->air.pn;
        f[1] |= 0x40; f[at] = pn; f[at + 1] = pn >> 8; f[at + 3] = 0x20 | (mc ? 1 << 6 : 0); stl_le_p(f + at + 4, pn >> 16); at += 8;
    }
    memcpy(f + at, "\xaa\xaa\x03\0\0\0", 6); memcpy(f + at + 6, eth + 12, n - 12);
    if (!enc || !s->air.on->wpa) { rx80211(s, s->air.on, f, h, at + len, false); return; }
    if (mc) { ccmp(s->air.gtk, f, h, s->gpn, f + at, len, false, f + at + len); rx80211(s, s->air.on, f, h, at + len + 8, false); return; }
    for (int i = 0; i < 128 && w < 0; i++) { uint8_t m[8]; stl_le_p(m, R(s, 0x1800 + 8 * i)); stl_le_p(m + 4, R(s, 0x1804 + 8 * i)); if (!memcmp(m, s->air.on->bssid, 6)) { w = i; } }
    if (w < 0 || !key_of(s, w)) { ERR(s, "encrypted data come and the card has no key for them"); return; }
    rx80211(s, s->air.on, f, h, at + len, true);
}
static void lan(void *o, const uint8_t *eth, int n) { Mt0 *s = o; qemu_send_packet(qemu_get_queue(s->nic), eth, n); }
static void wrong(void *o, const char *what) { Mt0 *s = o; ERR(s, "%s", what); }
static ssize_t from_lan(NetClientState *nc, const uint8_t *b, size_t n)
{
    Mt0 *s = qemu_get_nic_opaque(nc);
    if (air_open(&s->air) && ((b[0] & 1) || !memcmp(b, s->conf.macaddr.a, 6))) { data(s, b, n, true); }
    return n;
}

/* ---- from the driver ---- */

/* A frame with what is to be done with it (20 bytes before it) */
static void sent(Mt0 *s, const uint8_t *w, int n)
{
    uint8_t f[2600]; const uint8_t *p = w + 20; int len = lduw_le_p(w + 6) & 0x3fff, h, wcid = w[5], pad; bool enc = false; int k;
    if (n >= 20 + 16 && n < 20 + 24 && (p[0] & 0x0c) == 4) { SAY(s, "from the station: control frame %02x", p[0]); return; } /* (asks for a block acknowledgement) */
    if (n < 20 + 24 || n > 2600) { ERR(s, "a frame of %d bytes", n); return; }
    if (!(R(s, 0x1004) & 4)) { ERR(s, "a frame while the sender is off"); }
    h = (p[0] & 0x0c) == 8 && (p[0] & 0x80) ? 26 : 24; pad = h & 2;
    if (h + pad + (len - h) > n - 20 + 3) { ERR(s, "a frame says %d bytes and has %d", len, n - 20 - pad); return; }
    memcpy(f, p, h); memcpy(f + h, p + h + pad, len - h);
    if (f[1] & 0x40) {
        k = key_of(s, wcid);
        if (!k) { ERR(s, "a frame to encrypt with key %d, which is none", wcid); return; }
        enc = true;
    }
    if (tuned(s, &s->air.ap[0]) || tuned(s, &s->air.ap[1])) { air_sent(&s->air, f, len, false, enc, false); }
    if (w[19] && s->st - s->sh < 64) {
        s->stat[s->st % 64].a = 1 | 1 << 5 | (w[4] & 1) << 7 | wcid << 8 | (uint32_t)lduw_le_p(w + 2) << 16;
        s->stat[s->st++ % 64].b = w[19] << 8;
        R(s, 0x200) |= 1 << 22;
    }
}
static void wr(Mt0 *s, uint32_t a, uint32_t v);
static uint32_t rd(Mt0 *s, uint32_t a);
static void rf_put(Mt0 *s, int bank, int reg, uint8_t v) { s->rf[bank][reg] = v; s->rfw[bank][reg] = 1; }
/* A message to the firmware: n bytes after its head */
static void message(Mt0 *s, uint32_t info, const uint8_t *m, int n)
{
    static const uint8_t none[8];
    int cmd = info >> 20 & 127, seq = info >> 16 & 15;
    uint32_t id = n >= 4 ? ldl_le_p(m) : 0, v = n >= 8 ? ldl_le_p(m + 4) : 0;
    uint8_t r[256]; int rn = 0;
    if (!s->runs) { ERR(s, "message %d while no firmware runs", cmd); return; }
    switch (cmd) {
    case 1: SAY(s, "chooses %u: %u", id, v); if (id != 1 && id != 2) { ERR(s, "chooses %u", id); } break;
    case 10: case 12:
        for (int i = 0; i + 8 <= n; i += 8) {
            uint32_t a = ldl_le_p(m + i), x = ldl_le_p(m + i + 4);
            if (a & 0x80000000) {
                int b = a >> 16 & 0x7fff, g = a & 0xffff;
                if (b > 7 || g > 127) { ERR(s, "register %d of the radio's bank %d", g, b); continue; }
                if (cmd == 12) { rf_put(s, b, g, x); } else { x = s->rf[b][g]; }
            } else if (a >= 0x410000 && a < 0x420000) { if (cmd == 12) { wr(s, a - 0x410000, x); } else { x = rd(s, a - 0x410000); } }
            else { ERR(s, "a list with the address %x", a); }
            stl_le_p(r + rn, a); stl_le_p(r + rn + 4, x); rn += 8;
        }
        if (cmd == 12) { rn = 0; }
        break;
    case 31:
        SAY(s, "calibrates %u: %x", id, v);
        if (s->id == 0x7630) { ERR(s, "a MT7630 is told to calibrate"); }
        if (id != 1 && id != 2 && id != 3 && id != 12 && id != 0xff) { ERR(s, "calibrates %u", id); } else { s->cal[id]++; }
        break;
    case 20: SAY(s, "radio %s", id == 0x31 ? "on" : "off"); break;
    default: SAY(s, "message %d of %d bytes", cmd, n);
    }
    if (seq) { put(s, &s->ev, seq << 16 | (rn ? rn : 8), rn ? r : none, rn ? rn : 8); }
}

/* ---- the registers ---- */

static void power(Mt0 *s)
{
    bool on = (R(s, 0x80) & 3) == 3;
    if (R(s, 0x80) & 0xc && s->on) { s->runs = false; R(s, 0x730) = 0; }
    if (on != s->on) {
        SAY(s, "%s", on ? "on" : "off");
        if (!on) { s->runs = false; R(s, 0x730) = 0; R(s, 0x1004) = 0; s->air.authed = s->air.assoc = false; }
        s->on = on;
    }
}
static void started(Mt0 *s) { if (s->loaded < 20000) { ERR(s, "only %u bytes of firmware came", s->loaded); } SAY(s, "firmware runs: %u bytes", s->loaded); s->runs = true; R(s, 0x730) = 1; s->loaded = 0; }
static uint32_t rd(Mt0 *s, uint32_t a)
{
    uint32_t v = a < sizeof(s->reg) ? R(s, a) : 0;
    switch (a) {
    case 0x0000: return s->id << 16 | 0x0002;
    case 0x0020: return v | (s->on ? 3 << 22 : 0);
    case 0x07b0: if (v == 0) { return 0; } R(s, a) = 0; return 1;       /* a semaphore: free once */
    case 0x0230: case 0x0234: return v;
    case 0x1000: return 0x76100001;
    case 0x1200: return 0;
    case 0x1718: if (s->sh == s->st) { return 0; } return s->stat[s->sh++ % 64].a;
    case 0x1798: return s->sh == s->st ? 0 : s->stat[s->sh % 64].b;
    case 0x2000: return 0x76100000;
    }
    if (a >= 0x1700 && a < 0x1740) { return 0; }        /* counters */
    return v;
}
static void wr(Mt0 *s, uint32_t a, uint32_t v)
{
    if (a >= 0x80000) { s->loaded += 4; return; }
    if (a >= sizeof(s->reg)) { ERR(s, "writes %x to %x", v, a); return; }
    if (!s->on && a >= 0x1000 && a < 0x3000) { ERR(s, "writes %x to %x of a card that is off", v, a); return; }
    switch (a) {
    case 0x0024: {
        int at = v >> 16 & 0x3f0;
        if (v & 1u << 30) { v &= ~(1u << 30 | 0x3f); if (at >= 512) { v |= 0x3f; } else { for (int i = 0; i < 4; i++) { R(s, 0x28 + 4 * i) = ldl_le_p(s->ee + at + 4 * i); } } }
        R(s, a) = v | 1u << 31; return; }
    case 0x0080: R(s, a) = v; power(s); return;
    case 0x0200: R(s, a) &= ~v; s->wake(s); return;
    case 0x0500:
        if (v & 1u << 31) {
            int b = v >> 15 & 7, g = v >> 8 & 127;
            if (v & 1u << 30) { rf_put(s, b, g, v); } else { v = (v & ~0xff) | s->rf[b][g]; }
            v &= ~(1u << 31);
        }
        R(s, a) = v; return;
    case 0x0718: if (v == 3 && s->id != 0x7610) { started(s); } return;
    case 0x070c: if (v == 0x300 && s->id == 0x7610) { started(s); } return;
    case 0x2088:        /* CORE 34: measure; CORE 35: what it was */
        if (v & 0x10) { R(s, 0x208c) = s->rf[7][73] == 0x02 ? (uint8_t)-4 : R(s, 0x2718) >> 31 ? 3 : 60; }
        else { R(s, 0x208c) = (v & 0xff) == 0x41 ? 0x02 : (v & 0xff) == 0x42 ? 0x07 : 0; }
        R(s, a) = v & ~0x10; return;
    }
    R(s, a) = v;
    if (a == 0x1204 || a == 0x204 || (a >= 0x300 && a < 0x400) || a == 0x208 || a == 0x20c) { s->wake(s); }
}

static void beacons(void *o)
{
    Mt0 *s = o;
    timer_mod(s->beacon, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 102);
    if (!hears(s)) { return; }
    for (int i = 0; i < 2; i++) { if (tuned(s, &s->air.ap[i])) { air_beacon(&s->air, &s->air.ap[i], 0x80); } }
}
static NetClientInfo net_info = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = from_lan };

/* What was burnt into the card: an own address, no amplifier outside, both bands */
static void burn(Mt0 *s)
{
    static const uint8_t bounds[7] = { 48, 64, 112, 128, 140, 157, 0 };
    uint8_t *e = s->ee;
    memset(e, 0, 512);
    stw_le_p(e, s->id == 0x7630 ? 0x7610 : s->id); e[2] = 0x04; e[3] = 0x02;
    memcpy(e + 4, s->conf.macaddr.a, 6);
    stw_le_p(e + 0x22, 0); stw_le_p(e + 0x24, 0);
    stw_le_p(e + 0x34, (s->id == 0x7630 ? 1 << 12 : 0) | 3 << 8 | 0x11);
    stw_le_p(e + 0x36, s->tssi ? 1 << 13 : 0);
    e[0x3a] = 0x52;
    for (int i = 0x52; i < 0x62; i++) { e[i] = 0x18; }
    stw_le_p(e + 0x6e, (uint8_t)-20 << 8 | 90);
    for (int i = 0x78; i < 0xa0; i++) { e[i] = 0x16; }
    e[0xd0] = 0x28; e[0xd1] = (uint8_t)-10; e[0xd2] = 0x26;
    memcpy(e + 0xd4, bounds, 7);
    for (int i = 0xf0; i < 0x100; i += 2) { stw_le_p(e + i, 30 << 8 | 90); }
    memset(e + 0x1e0, 0xff, 8); memset(e + 0x1e8, 0, 21);       /* what is used of the fuses, and what is free */
}
static bool core_init(Mt0 *s, DeviceState *d, void *bus, Error **errp)
{
    if (s->id != 0x7610 && s->id != 0x7630 && s->id != 0x7650) { error_setg(errp, "device= is 0x7610, 0x7630 or 0x7650"); return false; }
    s->bus = bus;
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    burn(s);
    R(s, 0x7b0) = 1; R(s, 0x24) = 1u << 31;
    g_queue_init(&s->rx); g_queue_init(&s->ev);
    s->nic = qemu_new_nic(&net_info, &s->conf, object_get_typename(OBJECT(d)), d->id, &d->mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
    s->air = (Air){ .card = s, .who = "mt0", .mac = s->conf.macaddr.a, .mgmt = mgmt, .data = data, .lan = lan, .err = wrong, .log = s->log };
    air_init(&s->air, s->ssid ? s->ssid : "FreeTNU-MT0", s->pass ? s->pass : "freetnu-wifi");
    if (s->id == 0x7630) { s->air.ap[0].chan = 1; s->air.ap[0].freq = 2412; }
    s->beacon = timer_new_ms(QEMU_CLOCK_VIRTUAL, beacons, s);
    timer_mod(s->beacon, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 102);
    return true;
}
#define CORE_PROPS(T) DEFINE_NIC_PROPERTIES(T, c.conf), DEFINE_PROP_STRING("ssid", T, c.ssid), DEFINE_PROP_STRING("pass", T, c.pass), \
    DEFINE_PROP_UINT32("device", T, c.id, 0x7610), DEFINE_PROP_UINT32("log", T, c.log, 0), DEFINE_PROP_UINT32("tssi", T, c.tssi, 1)

/* ---- PCI Express: rings ---- */

#define TYPE_PCI0 "testmt7610"
typedef struct { PCIDevice dev; MemoryRegion bar; Mt0 c; bool line; } Pci0;
DECLARE_INSTANCE_CHECKER(Pci0, PCI0, TYPE_PCI0)

static void pci0_irq(Pci0 *p)
{
    bool on = R(&p->c, 0x200) & R(&p->c, 0x204);
    if (msi_enabled(&p->dev)) { if (on && !p->line) { msi_notify(&p->dev, 0); } }
    else if (on != p->line) { pci_set_irq(&p->dev, on); }
    p->line = on;
}
static void pci0_rx(Pci0 *p, int q, GQueue *from)
{
    Mt0 *s = &p->c; uint32_t ring = 0x3c0 + 16 * q, base = R(s, ring), count = R(s, ring + 4) & 0xfff, cpu = R(s, ring + 8) & 0xfff, *dma = &R(s, ring + 12);
    while (!g_queue_is_empty(from) && count && (R(s, 0x208) & 4) && (*dma + 1) % count != (cpu + 1) % count) {
        uint8_t d[16]; Msg *m = g_queue_pop_head(from); int room;
        pci_dma_read(&p->dev, base + 16 * *dma, d, 16);
        room = ldl_le_p(d + 4) >> 16 & 0x3fff;
        if (ldl_le_p(d + 4) & 1u << 31) { ERR(s, "ring %d: place %u was not given back", q, *dma); }
        if (m->n > room) { ERR(s, "ring %d: %d bytes, and room for %d", q, m->n, room); g_free(m); continue; }
        pci_dma_write(&p->dev, ldl_le_p(d), m->b, m->n);
        stl_le_p(d + 4, 1u << 31 | 1 << 30 | m->n << 16); stl_le_p(d + 12, m->info);
        pci_dma_write(&p->dev, base + 16 * *dma, d, 16);
        *dma = (*dma + 1) % count; R(s, 0x200) |= 1 << q; g_free(m);
        if ((*dma) == cpu) { break; }
    }
}
static void pci0_tx(Pci0 *p, int q)
{
    Mt0 *s = &p->c; uint32_t ring = 0x300 + 16 * q, base = R(s, ring), count = R(s, ring + 4) & 0xfff, cpu = R(s, ring + 8) & 0xfff, *dma = &R(s, ring + 12);
    g_autofree uint8_t *b = g_malloc(8192); int n = 0; uint32_t info = 0; bool any = false;
    if (!count || !(R(s, 0x208) & 1)) { return; }
    while (*dma != cpu) {
        uint8_t d[16]; uint32_t c, l0, l1; bool last;
        pci_dma_read(&p->dev, base + 16 * *dma, d, 16);
        c = ldl_le_p(d + 4); l0 = c >> 16 & 0x3fff; l1 = c & 0x3fff; last = c & (1 << 30 | 1 << 14);
        if (c & 1u << 31) { ERR(s, "ring %d: place %u is said to be done", q, *dma); }
        if (n + l0 + l1 > 8192) { ERR(s, "ring %d: a frame without an end", q); break; }
        if (!n) { info = ldl_le_p(d + 12); }
        pci_dma_read(&p->dev, ldl_le_p(d), b + n, l0); n += l0;
        if (!(c & 1 << 30) && l1) { pci_dma_read(&p->dev, ldl_le_p(d + 8), b + n, l1); n += l1; }
        stl_le_p(d + 4, c | 1u << 31); pci_dma_write(&p->dev, base + 16 * *dma + 4, d + 4, 4);
        *dma = (*dma + 1) % count; any = true;
        if (last) { if (q == 8) { message(s, info, b, n); } else { sent(s, b, n); } n = 0; }
    }
    if (any) { R(s, 0x200) |= 1 << (q + 4); }
}
static void pci0_work(void *o)
{
    Pci0 *p = o; Mt0 *s = &p->c;
    if (R(s, 0x20c)) {
        for (int i = 0; i < 10; i++) { if (R(s, 0x20c) & 1 << i) { R(s, 0x30c + 16 * i) = R(s, 0x308 + 16 * i) = 0; } }
        for (int i = 0; i < 2; i++) { if (R(s, 0x20c) & 1 << (16 + i)) { R(s, 0x3cc + 16 * i) = 0; } }
        R(s, 0x20c) = 0;
    }
    if (s->on) { for (int i = 0; i < 10; i++) { pci0_tx(p, i); } pci0_rx(p, 1, &s->ev); pci0_rx(p, 0, &s->rx); }
    pci0_irq(p);
}
static void pci0_wake(Mt0 *s) { qemu_bh_schedule(s->bh); }
static uint64_t pci0_read(void *o, hwaddr a, unsigned size) { Pci0 *p = o; return rd(&p->c, a); }
static void pci0_write(void *o, hwaddr a, uint64_t v, unsigned size) { Pci0 *p = o; wr(&p->c, a, v); if (a == 0x200 || a == 0x204) { pci0_irq(p); } }
static const MemoryRegionOps pci0_ops = { .read = pci0_read, .write = pci0_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 4, .max_access_size = 4 } };
static void pci0_realize(PCIDevice *dev, Error **errp)
{
    Pci0 *p = PCI0(dev);
    if (!core_init(&p->c, DEVICE(dev), p, errp)) { return; }
    p->c.wake = pci0_wake;
    p->c.bh = qemu_bh_new_guarded(pci0_work, p, &DEVICE(dev)->mem_reentrancy_guard);
    pci_set_word(dev->config + PCI_DEVICE_ID, p->c.id);
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init_io(&p->bar, OBJECT(p), &pci0_ops, p, "testmt7610", BAR);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_SPACE_MEMORY, &p->bar);
    pcie_endpoint_cap_init(dev, 0x80);
    msi_init(dev, 0x50, 1, true, false, NULL);
}
static const Property pci0_props[] = { CORE_PROPS(Pci0) };
static void pci0_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c); DeviceClass *dc = DEVICE_CLASS(c);
    k->realize = pci0_realize; k->vendor_id = 0x14c3; k->device_id = 0x7610; k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_props(dc, pci0_props); dc->hotpluggable = false; set_bit(DEVICE_CATEGORY_NETWORK, dc->categories);
}

/* ---- USB: pipes ---- */

#define TYPE_USB0 "usb-testmt7610"
typedef struct { USBDevice dev; Mt0 c; uint8_t out[8][16384 + 64]; int n[8]; USBEndpoint *in[2]; int at[2]; uint32_t fce; } Usb0;
DECLARE_INSTANCE_CHECKER(Usb0, USB0, TYPE_USB0)

#define EP(a) { .bEndpointAddress = (a), .bmAttributes = 2, .wMaxPacketSize = 512 }
static const USBDescIface iface = { .bInterfaceNumber = 0, .bNumEndpoints = 8, .bInterfaceClass = 0xff, .bInterfaceSubClass = 2, .bInterfaceProtocol = 0xff,
    .eps = (USBDescEndpoint[]) { EP(USB_DIR_IN | 4), EP(USB_DIR_IN | 5), EP(8), EP(4), EP(5), EP(6), EP(7), EP(9) } };
static const USBDescStrings strings = { [1] = "MediaTek", [2] = "WiFi", [3] = "1.0" };
static const USBDescDevice device = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0x80, .bMaxPower = 250, .nif = 1, .ifs = &iface } } };
#define DESC(n, p) static const USBDesc n = { .id = { .idVendor = 0x0e8d, .idProduct = p, .bcdDevice = 0x100, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &device, .high = &device, .str = strings }
DESC(d7610, 0x7610); DESC(d7630, 0x7630); DESC(d7650, 0x7650);

static void usb0_wake(Mt0 *s) { Usb0 *u = s->bus; for (int i = 0; i < 2; i++) { if (!g_queue_is_empty(i ? &s->ev : &s->rx)) { usb_wakeup(u->in[i], 0); } } }
static void usb0_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *b)
{
    Usb0 *u = USB0(dev); Mt0 *s = &u->c; int r = request & 0xff; uint32_t a = value << 16 | index;
    if (usb_desc_handle_control(dev, p, request, value, index, length, b) >= 0) { return; }
    if ((request >> 8 & 0x7f) != 0x40) { p->status = USB_RET_STALL; return; }
    if (request >> 8 & 0x80) {
        if (r != 0x07 && r != 0x47 && r != 0x63 && r != 0x09) { ERR(s, "asks %02x", r); p->status = USB_RET_STALL; return; }
        for (int i = 0; i + 4 <= length; i += 4) { stl_le_p(b + i, r == 0x09 ? (a + i < 512 ? ldl_le_p(s->ee + a + i) : ~0u) : rd(s, a + i)); }
        p->actual_length = length & ~3; return;
    }
    switch (r) {
    case 0x06: case 0x46: case 0x66: for (int i = 0; i + 4 <= length; i += 4) { wr(s, a + i, ldl_le_p(b + i)); } break;
    case 0x42:
        /* half a register with each */
        if ((index & ~3) == 0x230) { u->fce = index & 2 ? (u->fce & 0xffff) | value << 16 : (u->fce & ~0xffff) | value; }
        break;
    case 0x01:
        if (value == 1) { s->runs = false; s->loaded = 0; R(s, 0x730) = 0; }
        else if (value == 0x12) { if (length != 0x40) { ERR(s, "%d bytes of vectors", length); } started(s); }
        else { ERR(s, "device mode %x", value); }
        break;
    default: ERR(s, "is told %02x %04x %04x", r, value, index);
    }
}
static void usb0_out(Usb0 *u, int e)
{
    Mt0 *s = &u->c; uint8_t *b = u->out[e]; int n = u->n[e], len;
    u->n[e] = 0;
    if (!n) { return; }
    len = lduw_le_p(b);
    if (n < 8 || ROUND_UP(len, 4) + 8 != n) { ERR(s, "pipe %d: %d bytes, and the head says %d", e, n, len); return; }
    if (e) {     /* (pipe 8 is kept at 0: the firmware's) */ sent(s, b + 4, len); return; }
    if (!s->runs) { s->loaded += len; return; }
    message(s, ldl_le_p(b), b + 4, len);
}
static void usb0_data(USBDevice *dev, USBPacket *p)
{
    Usb0 *u = USB0(dev); Mt0 *s = &u->c; int e = p->ep->nr;
    if (p->pid == USB_TOKEN_OUT) {
        int k = e % 8, n = p->iov.size;
        if (u->n[k] + n > sizeof(u->out[k])) { ERR(s, "pipe %d: too much", e); u->n[k] = 0; p->status = USB_RET_STALL; return; }
        usb_packet_copy(p, u->out[k] + u->n[k], n); u->n[k] += n;
        /* the end of a transfer: a short packet, or what the head says */
        if (n % 512 || (u->n[k] >= 8 && u->n[k] == ROUND_UP(lduw_le_p(u->out[k]), 4) + 8)) { usb0_out(u, k); }
        return;
    }
    {
        int i = e == 5; GQueue *q = i ? &s->ev : &s->rx; Msg *m = g_queue_peek_head(q); uint8_t o[2700] = { 0 }; int n, l;
        if (!m) { p->status = USB_RET_NAK; return; }
        if (i) { stl_le_p(o, m->info); memcpy(o + 4, m->b, m->n); n = m->n + 8; }           /* head, answer, four bytes */
        else { l = ROUND_UP(m->n, 4); stw_le_p(o, l); memcpy(o + 4, m->b, m->n); stl_le_p(o + 4 + l, m->info); n = l + 8; }
        l = MIN(n - u->at[i], p->iov.size); usb_packet_copy(p, o + u->at[i], l); u->at[i] += l;
        if (u->at[i] == n && (l < p->iov.size || l % 512)) { u->at[i] = 0; g_free(g_queue_pop_head(q)); }
    }
}
static void usb0_reset(USBDevice *dev) { Usb0 *u = USB0(dev); memset(u->n, 0, sizeof(u->n)); u->at[0] = u->at[1] = 0; }
static void usb0_realize(USBDevice *dev, Error **errp)
{
    Usb0 *u = USB0(dev);
    if (!core_init(&u->c, DEVICE(dev), u, errp)) { return; }
    u->c.wake = usb0_wake; u->c.usb = true;
    dev->usb_desc = u->c.id == 0x7630 ? &d7630 : u->c.id == 0x7650 ? &d7650 : &d7610;
    usb_desc_create_serial(dev); usb_desc_init(dev);
    u->in[0] = usb_ep_get(dev, USB_TOKEN_IN, 4); u->in[1] = usb_ep_get(dev, USB_TOKEN_IN, 5);
}
static const Property usb0_props[] = { CORE_PROPS(Usb0) };
static void usb0_class(ObjectClass *c, const void *d)
{
    USBDeviceClass *k = USB_DEVICE_CLASS(c); DeviceClass *dc = DEVICE_CLASS(c);
    k->realize = usb0_realize; k->product_desc = "MediaTek MT7610U"; k->handle_control = usb0_control; k->handle_data = usb0_data;
    k->handle_reset = usb0_reset; k->handle_attach = usb_desc_attach;
    device_class_set_props(dc, usb0_props); set_bit(DEVICE_CATEGORY_NETWORK, dc->categories);
}
static const TypeInfo mt0_types[] = {
    { .name = TYPE_PCI0, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Pci0), .class_init = pci0_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } },
    { .name = TYPE_USB0, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(Usb0), .class_init = usb0_class },
};
DEFINE_TYPES(mt0_types)
