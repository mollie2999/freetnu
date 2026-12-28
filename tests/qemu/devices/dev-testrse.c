/* testrse: Realtek's RTL8191SE/RTL8192SE (10ec:8172) as far as the driver rse sees it, with two access points behind it.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. No firmware runs here: this answers as it
 * would. There are the switch of the clock (what is off forgets what is written), the fuses, the loader with its three
 * pieces, the radio behind its serial line with the channel, the rings with their OWN bits, and the interrupts.
 *   netdev=      where both access points lead (-netdev user,id=n -device testrse,netdev=n)
 *   ssid= pass=  a network with WPA2 ("FreeTNU-RSE", "freetnu-wifi") on channel 11; the open one is on channel 6: SSID-Open
 *   chains=      12 (one sends, two receive), 11 or 22;   cut= the version of the chip
 *   fw=          the file that has to arrive in the card, byte by byte; else anything does
 *   radio=0      the switch of the laptop is off
 *   log=1        what the driver does, on stderr; what it does wrong is always told, as "rse: ERROR"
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

#define TYPE_TESTRSE "testrse"
OBJECT_DECLARE_SIMPLE_TYPE(Rse, TESTRSE)
#define NQ 9
enum { FUNC = 0x02, FSM = 0x04, CLK = 0x08, EPROM = 0x0a, EFUSE = 0x30, CMDR = 0x40, TCR = 0x44, RCR = 0x48, MACID = 0x50, BSSID = 0x58,
       FWCMD = 0x2c0, GPIO = 0x2ec, IMR = 0x300, ISR = 0x308, POLL = 0x500, CMDBASE = 0x538, RXBASE = 0x53c, EPHY = 0x554 };
static const uint16_t base_of[NQ] = { 0x530, 0x52c, 0x528, 0x524, 0x534, 0x51c, 0x518, 0x514, 0x520 };
static const uint32_t int_of[NQ] = { 0x10, 0x08, 0x04, 0x02, 0, 0x80, 0x40, 0x100, 0x20 };
#define OWN 0x80000000u
#define EOR 0x40000000u
#define FIRST 0x08000000u
#define LAST 0x04000000u

struct Rse {
    PCIDevice dev;
    MemoryRegion io, bar;
    NICState *nic; NICConf conf;
    char *ssid, *pass, *fw;
    uint32_t log, chains, cut, radio;
    uint8_t r[0x4000], fuse[512];
    uint32_t rf[2][64], tx[NQ]; int rx, piece;
    bool runs;
    uint8_t *file; size_t filen, at;
    Air air; QEMUTimer *beacon; QEMUBH *bh; uint32_t todo;
    unsigned errors; uint64_t gpn, last_pn;
};
#define SAY(s, ...) do { if ((s)->log) { fprintf(stderr, "rse: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
#define ERR(s, ...) do { if ((s)->errors++ < 100) { fprintf(stderr, "rse: ERROR: " __VA_ARGS__); fputc('\n', stderr); } } while (0)
static uint32_t R(Rse *s, int a) { return ldl_le_p(s->r + a); }
static void W(Rse *s, int a, uint32_t v) { stl_le_p(s->r + a, v); }
static bool on(Rse *s) { return s->r[CLK + 1] & 0x80; }
static void rd(Rse *s, uint32_t a, void *p, int n) { if (!a || pci_dma_read(&s->dev, a, p, n)) { ERR(s, "reads %d bytes at %x", n, a); } }
static void wr(Rse *s, uint32_t a, const void *p, int n) { if (!a || pci_dma_write(&s->dev, a, p, n)) { ERR(s, "writes %d bytes at %x", n, a); } }

static void irq(Rse *s)
{
    bool want = R(s, ISR) & R(s, IMR);
    if (msi_enabled(&s->dev)) { if (want) { msi_notify(&s->dev, 0); } } else { pci_set_irq(&s->dev, want); }
}
static void event(Rse *s, uint32_t bits) { W(s, ISR, R(s, ISR) | bits); irq(s); }

static void aes(const uint8_t k[16], const uint8_t *in, uint8_t *out, int n)
{
    g_autoptr(QCryptoCipher) c = qcrypto_cipher_new(QCRYPTO_CIPHER_ALGO_AES_128, QCRYPTO_CIPHER_MODE_ECB, k, 16, &error_abort);
    qcrypto_cipher_encrypt(c, in, out, n, &error_abort);
}
/* CCMP. h: the header of hn bytes, d: n bytes of data, turned over in place; mic: what goes with them. */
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

static int channel(Rse *s) { return s->rf[0][0x18] & 0xff; }
static bool tuned(Rse *s, Ap *a) { return on(s) && s->runs && channel(s) == a->chan && (s->r[0x800 + 3] & 3); }

/* A frame for the driver: what the receiver says of the signal (32 bytes), the frame, its sum. */
static void give(Rse *s, Ap *a, const uint8_t *f, int n)
{
    uint8_t d[32], b[2600] = { 0 }; uint32_t w, rcr = R(s, RCR), base = R(s, RXBASE), at; bool ofdm = f[0] != 0x80;
    if (!tuned(s, a) || (s->r[CMDR] & 0xc0) != 0xc0) { return; }
    if (!(f[4] & 1) && memcmp(f + 4, s->r + MACID, 6)) { return; }
    if ((rcr & 0x800000) && (f[0] & 0x0c) == 8 && memcmp(s->r + BSSID, a->bssid, 6)) { return; }
    at = base + 32 * s->rx; rd(s, at, d, 32); w = ldl_le_p(d);
    if (!(w & OWN)) { SAY(s, "no free descriptor (%d)", s->rx); event(s, 0x0800); return; }
    if ((w & 0x3fff) < 32 + n + 4) { ERR(s, "a buffer of %u bytes", w & 0x3fff); return; }
    b[4] = 60 << 1; b[5] = 0x80 | 30;                   /* -50 dBm, both ways to say it */
    memcpy(b + 32, f, n); memset(b + 32 + n, 0xee, 4);
    wr(s, ldl_le_p(d + 24), b, 32 + n + 4);
    stl_le_p(d + 12, ofdm ? 4 : 0);
    stl_le_p(d, (w & EOR) | (n + 4) | 4 << 16 | LAST | FIRST);
    wr(s, at, d, 32);
    s->rx = w & EOR ? 0 : s->rx + 1;
    event(s, 1);
}
static void mgmt(void *o, Ap *a, uint8_t *f, int n) { give(o, a, f, n); }
static void data(void *o, const uint8_t *eth, int n, bool enc)
{
    Rse *s = o; uint8_t f[2400] = { 0x88, 0x02 }; int h = 26, len = n - 14 + 8, at = h; bool mc = eth[0] & 1;
    if (len > 2300) { return; }
    if (mc) { f[0] = 0x08; at = h = 24; }
    memcpy(f + 4, eth, 6); memcpy(f + 10, s->air.on->bssid, 6); memcpy(f + 16, eth + 6, 6);
    stw_le_p(f + 22, ((mc ? s->air.seq++ : s->air.qseq++) & 0xfff) << 4);
    if (enc && s->air.on->wpa) {
        uint64_t pn = mc ? ++s->gpn : ++s->air.pn;
        f[1] |= 0x40; f[at] = pn; f[at + 1] = pn >> 8; f[at + 3] = 0x20 | (mc ? 1 << 6 : 0); stl_le_p(f + at + 4, pn >> 16); at += 8;
    }
    memcpy(f + at, "\xaa\xaa\x03\0\0\0", 6); memcpy(f + at + 6, eth + 12, n - 12);
    if (enc && s->air.on->wpa) { ccmp(mc ? s->air.gtk : s->air.ptk + 32, f, h, mc ? s->gpn : s->air.pn, f + at, len, false, f + at + len); len += 8; }
    give(s, s->air.on, f, at + len);
}
static void lan(void *o, const uint8_t *eth, int n) { Rse *s = o; qemu_send_packet(qemu_get_queue(s->nic), eth, n); }
static void wrong(void *o, const char *what) { Rse *s = o; ERR(s, "%s", what); }
/* (this card opens nothing: the system does it, and has the keys once message 4 has come) */
static void keys(Rse *s) { if (s->air.keyed) { s->air.has_key = s->air.has_gtk = true; } }
static ssize_t from_lan(NetClientState *nc, const uint8_t *b, size_t n)
{
    Rse *s = qemu_get_nic_opaque(nc);
    keys(s);
    if (air_open(&s->air) && ((b[0] & 1) || !memcmp(b, s->conf.macaddr.a, 6))) { data(s, b, n, true); }
    return n;
}

/* ---- from the driver ---- */

static void sent(Rse *s, int q, const uint8_t *d, uint8_t *f, int n)
{
    uint32_t w1 = ldl_le_p(d + 4), w3 = ldl_le_p(d + 12), w4 = ldl_le_p(d + 16), w5 = ldl_le_p(d + 20); bool enc = false; int h;
    static const uint8_t sel[NQ] = { 2, 0, 5, 6, 0x10, 0x13, 0x12, 0x11, 0 };
    if (n < 24) { ERR(s, "a frame of %d bytes", n); return; }
    if ((w1 >> 8 & 31) != sel[q]) { ERR(s, "queue %d says it is %u", q, w1 >> 8 & 31); }
    if ((w3 >> 16 & 0xfff) != lduw_le_p(f + 22) >> 4) { ERR(s, "number %u, and in the frame %u", w3 >> 16 & 0xfff, lduw_le_p(f + 22) >> 4); }
    if ((w5 >> 9 & 63) > 11) { ERR(s, "rate %u", w5 >> 9 & 63); }
    if (!(w4 & OWN) && !(R(s, 0x2c4) & 0xfff)) { ERR(s, "the firmware is to choose the rate, and has none"); }
    if (s->r[0x42]) { ERR(s, "a frame while the queues are paused (%02x)", s->r[0x42]); return; }
    h = (f[0] & 0x0c) == 8 && (f[0] & 0x80) ? 26 : 24;
    if (f[1] & 0x40) {
        uint8_t mic[8]; int len = n - h - 16; uint64_t pn = f[h] | f[h + 1] << 8 | (uint64_t)ldl_le_p(f + h + 4) << 16;
        keys(s);
        if (len < 8 || !s->air.has_key) { ERR(s, "an encrypted frame of %d bytes", n); return; }
        if (pn <= s->last_pn) { ERR(s, "packet number %" PRIu64 " after %" PRIu64, pn, s->last_pn); }
        s->last_pn = pn;
        ccmp(s->air.ptk + 32, f, h, pn, f + h + 8, len, true, mic);
        if (memcmp(mic, f + h + 8 + len, 8)) { ERR(s, "a frame with a wrong sum of CCMP"); return; }
        memmove(f + h, f + h + 8, len); n = h + len; enc = true;
    }
    if (tuned(s, &s->air.ap[0]) || tuned(s, &s->air.ap[1])) {
        bool was = s->air.assoc;
        air_sent(&s->air, f, n, false, enc, false);
        if (s->air.assoc && !was) { s->last_pn = s->gpn = s->air.pn = 0; }
    } else { SAY(s, "a frame on channel %d, where nobody is", channel(s)); }
}
/* The firmware: code for one memory, for another, then its settings */
static void firmware(Rse *s, uint32_t dw0, uint8_t *b, int n)
{
    static const uint8_t done[3] = { 0x03, 0x0c, 0x90 };
    if (!(dw0 & 0x10000000)) { ERR(s, "a piece of firmware that does not say so"); return; }
    if (s->piece > 2) { ERR(s, "more firmware than there is"); return; }
    if (s->file) {
        if (s->piece < 2) {
            uint32_t want = ldl_le_p(s->file + (s->piece ? 12 : 8));
            if (n != want || memcmp(b, s->file + s->at, n)) { ERR(s, "piece %d of the firmware came wrong (%d bytes, %u in the file)", s->piece, n, want); return; }
            s->at += n;
        } else {
            uint8_t w[48]; memcpy(w, s->file + 32, 48); w[2] = 1; w[6] = s->chains / 10 << 4 | s->chains % 10;
            if (n != 48 || memcmp(b, w, 48)) { ERR(s, "the settings of the firmware are wrong (%d bytes, bus %u, antennas %02x)", n, b[2], b[6]); return; }
        }
    }
    if (s->piece == 2 && !(s->r[TCR] & 0x20)) { ERR(s, "settings before its processor runs"); return; }
    SAY(s, "piece %d of the firmware: %d bytes", s->piece, n);
    s->r[TCR] |= done[s->piece++];
    if (s->piece == 3) { s->runs = true; s->r[0x364] = 0; SAY(s, "the firmware runs"); }
}
static void send_all(Rse *s, int q)
{
    uint8_t d[64], b[65536]; int k = 0;
    while (s->tx[q] && k++ < 1024) {
        uint32_t w, n;
        rd(s, s->tx[q], d, 64); w = ldl_le_p(d);
        if (!(w & OWN)) { break; }
        n = w & 0xffff;
        if ((w & (FIRST | LAST)) != (FIRST | LAST)) { ERR(s, "tx %d: a frame in pieces", q); }
        if (n != ldl_le_p(d + 28)) { ERR(s, "tx %d: %u bytes, and the buffer has %u", q, n, ldl_le_p(d + 28)); }
        rd(s, ldl_le_p(d + 32), b, n);
        if (q == 5) { firmware(s, w, b, n); }
        else if (!s->runs) { ERR(s, "tx %d: no firmware runs", q); }
        else { if ((w >> 16 & 0xff) != 32) { ERR(s, "tx %d: the frame begins at %u", q, w >> 16 & 0xff); } sent(s, q, d, b, n); }
        w &= ~OWN; { uint8_t x[4]; stl_le_p(x, w); wr(s, s->tx[q], x, 4); }
        s->tx[q] = ldl_le_p(d + 36);
        if (!s->tx[q]) { ERR(s, "tx %d: the ring ends", q); }
        event(s, int_of[q]);
    }
}
static void work(void *o) { Rse *s = o; uint32_t t = s->todo; s->todo = 0; for (int q = 0; q < NQ; q++) { if (t >> q & 1) { send_all(s, q); } } }

/* ---- the registers ---- */

static uint64_t reg_read(void *o, hwaddr a, unsigned n)
{
    Rse *s = o; uint64_t v = 0;
    if (a >= 0x40 && a < 0x1000 && !on(s)) { return 0; }
    for (int i = 0; i < n; i++) { v |= (uint64_t)s->r[a + i] << 8 * i; }
    return v;
}
static void reg_write(void *o, hwaddr a, uint64_t v, unsigned n)
{
    Rse *s = o; uint8_t was[8];
    if (a & (n - 1)) { ERR(s, "%u bytes at %" HWADDR_PRIx, n, a); return; }
    if (a >= 0x40 && !on(s)) {
        /* (it is told to be quiet before its clock runs) */
        if (a != 0x40 && a != 0x44 && a != 0x561 && a != 0x562) { ERR(s, "writes %" PRIx64 " to %" HWADDR_PRIx " of a card that is off", v, a); }
        return;
    }
    memcpy(was, s->r + a, n);
    if (a == ISR) { W(s, ISR, R(s, ISR) & ~(uint32_t)v); irq(s); return; }
    if (a >= GPIO && a < GPIO + 2) { return; }
    if (a >= 0x8a0 && a < 0x8c0) { return; }
    for (int i = 0; i < n; i++) { s->r[a + i] = v >> 8 * i; }
    if (a <= CLK + 1 && a + n > CLK + 1) {
        uint8_t c = s->r[CLK + 1];
        if (!(c & 0xc0)) { s->r[CLK + 1] |= 0x40; }
        if (!(c & 0x80) && s->runs) { SAY(s, "off"); s->runs = false; s->air.authed = s->air.assoc = false; }
        if (!(c & 0x80)) { memset(s->r + 0x40, 0, 0x1000 - 0x40); s->r[GPIO] = s->radio ? 8 : 0; s->rx = 0; }
    }
    if ((a <= FUNC + 1 && a + n > FUNC + 1) || (a <= CLK && a + n > CLK)) {
        bool cpu = (s->r[FUNC + 1] & 4) && (s->r[CLK] & 4);
        if (cpu && s->piece == 2) { s->r[TCR] |= 0x20; }
        if (cpu && s->piece < 2) { ERR(s, "its processor is started without code"); }
        if (a <= FUNC + 1 && !(s->r[FUNC + 1] & 4)) { s->piece = 0; s->at = 80; s->runs = false; }
    }
    switch (a) {
    case EFUSE:
        if (!(v & OWN)) { W(s, EFUSE, (v & ~0xffull) | OWN | s->fuse[v >> 8 & 511]); }
        return;
    case CMDR: case CMDR + 1:
        if ((s->r[CMDR] & 0x10) && (s->r[CMDR + 1] & 0x07)) { if (!s->piece) { s->r[TCR] |= 0xc0; } }
        return;
    case TCR:           /* its lowest byte says how far the firmware is */
        s->r[TCR] = v ? was[0] : 0; return;
    case FWCMD:
        if (!s->runs) { ERR(s, "an order to the firmware, which does not run"); return; }
        SAY(s, "order %08x (rates %03x)", (uint32_t)v, R(s, 0x2c4)); W(s, FWCMD, 0); return;
    case POLL:
        s->todo |= v & 0x1ff; qemu_bh_schedule(s->bh); s->r[POLL] = s->r[POLL + 1] = 0; return;
    case IMR: irq(s); return;
    case RXBASE: s->rx = 0; return;
    case EPHY: s->r[EPHY] &= ~0x20; return;
    case 0x840: case 0x844: {
        int p = (a - 0x840) / 4, g = v >> 20 & 63, c = channel(s);
        s->rf[p][g] = v & 0xfffff;
        if (!p && g == 0x18 && c != channel(s)) { SAY(s, "channel %d", channel(s)); }
        return; }
    case 0x824: case 0x82c: {
        int p = (a - 0x824) / 8;
        if ((v & OWN) && !(was[3] & 0x80)) { for (int i = 0; i < 2; i++) { if (i == p || !p) { int g = R(s, 0x824 + 8 * i) >> 23 & 63; W(s, 0x8a0 + 4 * i, s->rf[i][g]); W(s, 0x8b8 + 4 * i, s->rf[i][g]); } } }
        return; }
    }
    for (int q = 0; q < NQ; q++) { if (a == base_of[q]) { s->tx[q] = v; if (v & 255) { ERR(s, "ring %d is at %x", q, (uint32_t)v); } } }
}
static const MemoryRegionOps ops = { .read = reg_read, .write = reg_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { 1, 4 }, .impl = { 1, 4 } };

static void beacons(void *o)
{
    Rse *s = o;
    timer_mod(s->beacon, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 102);
    for (int i = 0; i < 2; i++) { if (tuned(s, &s->air.ap[i])) { air_beacon(&s->air, &s->air.ap[i], 0x80); } }
}
static NetClientInfo net_info = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = from_lan };

/* The fuses: blocks of 8 bytes behind a head, one of them half empty, one written twice */
static void burn(Rse *s)
{
    uint8_t rom[128]; int at = 0;
    memset(rom, 0xff, 128); memset(s->fuse, 0xff, 512);
    stw_le_p(rom, 0x8129); stw_le_p(rom + 0x0a, 0x10ec); stw_le_p(rom + 0x0c, 0x8172);
    memcpy(rom + 0x12, s->conf.macaddr.a, 6);
    for (int i = 0x50; i < 0x62; i++) { rom[i] = 0x24 + (i & 3); }
    memset(rom + 0x62, 0x11, 11); rom[0x6d] = 0; stw_le_p(rom + 0x7c, 4); rom[0x7e] = s->chains == 22 ? 0 : s->chains == 11 ? 3 : 1;
    s->fuse[at++] = 0x2c; for (int i = 0; i < 4; i++) { s->fuse[at++] = 0x77; }         /* written once more below */
    for (int k = 0; k < 16; k++) {
        int m = 0;
        for (int i = 0; i < 4; i++) { if (rom[8 * k + 2 * i] == 0xff && rom[8 * k + 2 * i + 1] == 0xff) { m |= 1 << i; } }
        if (m == 15) { continue; }
        s->fuse[at++] = k << 4 | m;
        for (int i = 0; i < 8; i++) { if (!(m >> i / 2 & 1)) { s->fuse[at++] = rom[8 * k + i]; } }
    }
}
static void rse_realize(PCIDevice *d, Error **errp)
{
    Rse *s = TESTRSE(d);
    if (s->fw && s->fw[0]) { if (!g_file_get_contents(s->fw, (char **)&s->file, &s->filen, NULL) || s->filen < 80) { error_setg(errp, "fw=%s cannot be read", s->fw); return; } }
    d->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init_io(&s->bar, OBJECT(s), &ops, s, "rse", sizeof(s->r));
    memory_region_init(&s->io, OBJECT(s), "rse-io", 256);
    pci_register_bar(d, 0, PCI_BASE_ADDRESS_SPACE_IO, &s->io);
    pci_register_bar(d, 1, PCI_BASE_ADDRESS_SPACE_MEMORY, &s->bar);
    if (pci_pm_init(d, 0x40, errp) < 0 || msi_init(d, 0x50, 1, true, false, errp) < 0) { return; }
    pcie_endpoint_cap_init(d, 0x70);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    burn(s);
    s->r[EPROM] = 0x20; W(s, FSM, s->cut << 16); s->at = 80;
    s->bh = qemu_bh_new_guarded(work, s, &DEVICE(s)->mem_reentrancy_guard);
    s->nic = qemu_new_nic(&net_info, &s->conf, TYPE_TESTRSE, DEVICE(d)->id, &DEVICE(d)->mem_reentrancy_guard, s);
    s->air = (Air){ .card = s, .who = "rse", .mac = s->conf.macaddr.a, .mgmt = mgmt, .data = data, .lan = lan, .err = wrong, .log = s->log };
    air_init(&s->air, s->ssid ? s->ssid : "FreeTNU-RSE", s->pass ? s->pass : "freetnu-wifi");
    s->air.ap[0].chan = 11; s->air.ap[0].freq = 2462;
    s->beacon = timer_new_ms(QEMU_CLOCK_VIRTUAL, beacons, s);
    timer_mod(s->beacon, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 102);
}
static const Property rse_props[] = {
    DEFINE_NIC_PROPERTIES(Rse, conf), DEFINE_PROP_STRING("ssid", Rse, ssid), DEFINE_PROP_STRING("pass", Rse, pass), DEFINE_PROP_STRING("fw", Rse, fw),
    DEFINE_PROP_UINT32("log", Rse, log, 0), DEFINE_PROP_UINT32("chains", Rse, chains, 12), DEFINE_PROP_UINT32("cut", Rse, cut, 2), DEFINE_PROP_UINT32("radio", Rse, radio, 1),
};
static void rse_class(ObjectClass *c, const void *data)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = rse_realize; k->vendor_id = 0x10ec; k->device_id = 0x8172; k->revision = 0x10; k->subsystem_vendor_id = 0x10ec; k->subsystem_id = 0xe020;
    k->class_id = PCI_CLASS_NETWORK_OTHER;
    device_class_set_props(DEVICE_CLASS(c), rse_props);
}
static const TypeInfo types[] = {
    { .name = TYPE_TESTRSE, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Rse), .class_init = rse_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } },
};
DEFINE_TYPES(types)
