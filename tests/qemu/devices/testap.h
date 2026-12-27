/* testap.h: two access points for the simulated wireless cards (dev-testmtk.c): a WPA2 one on channel 36 and an open
 * one on channel 6, both leading to the card's netdev. The card hands over what the station sends and gets what the
 * station is to receive; it does not know what is in it. */
#include "crypto/hash.h"
#include "crypto/hmac.h"
#include "crypto/cipher.h"
#include "crypto/random.h"
#include "net/net.h"
#include "net/checksum.h"
#include "qemu/cutils.h"

typedef struct { int chan, freq; bool wpa; uint8_t bssid[6]; char ssid[33]; } Ap;
typedef struct Air {
    void *card;
    const char *who;
    const uint8_t *mac;                                             /* of the station */
    void (*mgmt)(void *card, Ap *a, uint8_t *f, int n);             /* a frame of 802.11 for the station */
    void (*data)(void *card, const uint8_t *eth, int n, bool enc);  /* one of Ethernet */
    void (*lan)(void *card, const uint8_t *eth, int n);             /* from the station to the network */
    void (*err)(void *card, const char *what);
    bool log;
    Ap ap[2], *on;
    int step;
    bool authed, assoc, keyed, has_key, has_gtk, ba_tx, ba_rx;      /* ba_tx: the station sends aggregates; ba_rx: it takes them */
    uint8_t pmk[32], ptk[48], gtk[16], anonce[32];
    uint64_t replay, pn;
    uint16_t seq, qseq;                                             /* of all frames; of data with QoS */
    QEMUTimer *eapol;
    int beacons;
} Air;
#define ASAY(a, ...) do { if ((a)->log) { fprintf(stderr, "%s: ", (a)->who); fprintf(stderr, __VA_ARGS__); fputc('\n', stderr); } } while (0)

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
static void air_mgmt(Air *s, Ap *a, uint8_t fc, const uint8_t *body, int n)
{
    uint8_t f[600] = { fc };
    memcpy(f + 4, s->mac, 6);
    if (fc == 0x80) { memset(f + 4, 0xff, 6); }
    memcpy(f + 10, a->bssid, 6); memcpy(f + 16, a->bssid, 6);
    stw_le_p(f + 22, (s->seq++ & 0xfff) << 4);
    memcpy(f + 24, body, n);
    s->mgmt(s->card, a, f, 24 + n);
}
static void air_beacon(Air *s, Ap *a, uint8_t fc)
{
    uint8_t b[400] = { 0 };
    int n;
    stq_le_p(b, qemu_clock_get_us(QEMU_CLOCK_VIRTUAL)); stw_le_p(b + 8, 100); stw_le_p(b + 10, a->wpa ? 0x11 : 0x01);
    n = 12 + ies(a, b + 12, true);
    if (fc == 0x80) { memcpy(b + n, "\x05\x04\x00\x01\x00\x00", 6); n += 6; }       /* (TIM: nothing is kept for anyone) */
    air_mgmt(s, a, fc, b, n);
}

static void eapol(Air *s, uint16_t info, const uint8_t *data, int dn)
{
    uint8_t f[400] = { 0 }, *k = f + 14, mic[20];
    memcpy(f, s->mac, 6); memcpy(f + 6, s->on->bssid, 6); f[12] = 0x88; f[13] = 0x8e;
    k[0] = 2; k[1] = 3; stw_be_p(k + 2, 95 + dn); k[4] = 2; stw_be_p(k + 5, info); stw_be_p(k + 7, 16);
    stq_be_p(k + 9, ++s->replay); memcpy(k + 17, s->anonce, 32); stw_be_p(k + 97, dn);
    if (dn) { memcpy(k + 99, data, dn); }
    if (info & 0x100) { struct iovec v = { k, 99 + dn }; hmac(s->ptk, 16, &v, 1, mic); memcpy(k + 81, mic, 16); }
    s->data(s->card, f, 14 + 99 + dn, false);
}
static void eapol_step(void *o)
{
    Air *s = o;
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
static void eapol_came(Air *s, const uint8_t *k, int n)
{
    uint16_t info = lduw_be_p(k + 5);
    uint8_t c[200], mic[20], mine[16];
    if (n < 99 || n > sizeof(c) || k[1] != 3) { s->err(s->card, "an odd frame of EAPOL"); return; }
    if (s->step == 1 && !(info & 0x200)) {
        uint8_t d[1 + 76 + 1] = { 0 }, t[60]; const uint8_t *me = s->on->bssid, *it = s->mac;
        const char *l = "Pairwise key expansion";
        bool lo = memcmp(me, it, 6) < 0, no = memcmp(s->anonce, k + 17, 32) < 0;
        memcpy(d + 1, lo ? me : it, 6); memcpy(d + 7, lo ? it : me, 6);
        memcpy(d + 13, no ? s->anonce : k + 17, 32); memcpy(d + 45, no ? k + 17 : s->anonce, 32);
        for (int i = 0; i < 3; i++) { struct iovec v[2] = { { (void *)l, strlen(l) }, { d, 78 } }; d[77] = i; hmac(s->pmk, 32, v, 2, t + 20 * i); }
        memcpy(s->ptk, t, 48);
    }
    memcpy(c, k, n); memcpy(mine, c + 81, 16); memset(c + 81, 0, 16);
    { struct iovec v = { c, n }; hmac(s->ptk, 16, &v, 1, mic); }
    if (memcmp(mic, mine, 16)) { ASAY(s, "message %d: wrong passphrase", s->step * 2); return; }
    if (s->step == 1) { ASAY(s, "message 2 is right"); s->step = 2; eapol_step(s); }
    else if (s->step == 2) { ASAY(s, "message 4 is right: the network is open to it"); s->step = 0; s->keyed = true; timer_del(s->eapol); }
}

/* ---- what the station sends ---- */

static void air_sent_mgmt(Air *s, const uint8_t *f, int n)
{
    uint8_t b[400] = { 0 };
    Ap *a = !memcmp(f + 4, s->ap[0].bssid, 6) ? &s->ap[0] : !memcmp(f + 4, s->ap[1].bssid, 6) ? &s->ap[1] : NULL;
    ASAY(s, "sends a frame %02x of %d bytes to %s", f[0], n, a ? a->ssid : "nobody we know");
    if (n < 24) { s->err(s->card, "a frame without a header"); return; }
    if (memcmp(f + 10, s->mac, 6)) { s->err(s->card, "a frame from another address"); }
    if (f[0] == 0x40) { for (int i = 0; i < 2; i++) { air_beacon(s, &s->ap[i], 0x50); } return; }
    if (!a) { return; }
    switch (f[0]) {
    case 0xb0:
        s->on = a; s->authed = true; s->assoc = s->keyed = s->has_key = s->has_gtk = s->ba_tx = s->ba_rx = false; s->step = 0;
        stw_le_p(b + 2, 2); air_mgmt(s, a, 0xb0, b, 6); break;
    case 0x00: case 0x20:
        if (!s->authed || a != s->on) { s->err(s->card, "association without authentication"); return; }
        if (a->wpa && !memmem(f, n, rsn, 8)) { s->err(s->card, "association without RSN"); }
        stw_le_p(b, a->wpa ? 0x11 : 1); stw_le_p(b + 4, 0xc001);
        s->assoc = true; air_mgmt(s, a, f[0] + 0x10, b, 6 + ies(a, b + 6, false));
        if (a->wpa) { s->step = 1; timer_mod(s->eapol, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 50); }
        break;
    case 0xc0: case 0xa0: s->authed = s->assoc = s->keyed = s->ba_tx = s->ba_rx = false; s->step = 0; timer_del(s->eapol); break;
    case 0xd0:
        if (n >= 33 && f[24] == 3 && f[25] == 0) {      /* "may I send aggregates?" */
            uint8_t r[9] = { 3, 1, f[26], 0, 0, f[27], f[28], 0, 0 };
            ASAY(s, "asks to send aggregates of TID %d", f[27] >> 2 & 15);
            s->ba_tx = true; air_mgmt(s, a, 0xd0, r, 9);
        } else if (n >= 33 && f[24] == 3 && f[25] == 1) {
            ASAY(s, "answers %d to our aggregates", lduw_le_p(f + 27));
            s->ba_rx = !lduw_le_p(f + 27);
        } else if (n >= 28 && f[24] == 3 && f[25] == 2) { ASAY(s, "ends a session of aggregates"); if (f[26] & 8) { s->ba_tx = false; } else { s->ba_rx = false; } }
        break;
    }
}
/* The access point wants to send aggregates of TID 0, from the frame it is at. */
static void air_addba(Air *s)
{
    uint8_t r[9] = { 3, 0, 1, 0x02, 0x10, 0, 0, 0, 0 };  /* immediate, TID 0, 64 frames */
    stw_le_p(r + 7, s->qseq << 4);
    air_mgmt(s, s->on, 0xd0, r, 9);
}
/* Data: a frame of Ethernet (eth) or of 802.11, which the card was told to encrypt (enc) or not. */
static void air_sent(Air *s, const uint8_t *f, int n, bool eth, bool enc, bool sum)
{
    uint8_t b[2400];
    if (eth) { if (n > sizeof(b) || n < 14) { s->err(s->card, "a frame of Ethernet that is none"); return; } memcpy(b, f, n); }
    else {
        int h = f[0] & 0x80 ? 26 : 24;
        if ((f[0] & 0x0c) != 0x08) { air_sent_mgmt(s, f, n); return; }
        if (f[0] & 0x40) { return; }            /* (null data: are you there?) */
        if (!s->assoc || memcmp(f + 4, s->on->bssid, 6)) { ASAY(s, "data without a network"); return; }
        if ((f[1] & 3) != 1) { s->err(s->card, "data that is not for the access point"); return; }
        if (n < h + 8 || memcmp(f + h, "\xaa\xaa\x03", 3)) { s->err(s->card, "data without LLC"); return; }
        if (n - h - 6 + 12 > sizeof(b)) { s->err(s->card, "data too long"); return; }
        memcpy(b, f + 16, 6); memcpy(b + 6, f + 10, 6); memcpy(b + 12, f + h + 6, n - h - 6);
        n = n - h - 6 + 12;
    }
    ASAY(s, "from the station: %d bytes, type %02x%02x%s", n, b[12], b[13], enc ? "" : ", in the clear");
    if (!s->assoc) { return; }
    if (memcmp(b + 6, s->mac, 6)) { s->err(s->card, "data from another address"); }
    if (b[12] == 0x88 && b[13] == 0x8e) { eapol_came(s, b + 14, n - 14); return; }
    if (s->on->wpa) {
        if (!s->keyed) { s->err(s->card, "data before the keys"); return; }
        if (!enc) { s->err(s->card, "data in the clear"); return; }
        if (!s->has_key) { s->err(s->card, "encrypted data, but the card has no key"); return; }
    }
    if (sum) { net_checksum_calculate(b, n, CSUM_ALL); }
    s->lan(s->card, b, n);
}
static bool air_open(Air *s) { return s->assoc && (!s->on->wpa || (s->keyed && s->has_key)); }
/* A key the card was given: does it have the right bytes? */
static void air_key(Air *s, bool pair, const uint8_t *k, int n)
{
    if (!s->on || !s->on->wpa) { s->err(s->card, "a key for a network without one"); return; }
    if (n != 16 || memcmp(k, pair ? s->ptk + 32 : s->gtk, 16)) { s->err(s->card, pair ? "a wrong pairwise key" : "a wrong group key"); return; }
    ASAY(s, "the %s key is right", pair ? "pairwise" : "group");
    if (pair) { s->has_key = true; } else { s->has_gtk = true; }
}
static void air_init(Air *s, const char *ssid, const char *pass)
{
    s->ap[0] = (Ap){ 36, 5180, true, { 0x02, 0xf7, 0, 0, 0, 0x36 } }; s->ap[1] = (Ap){ 6, 2437, false, { 0x02, 0xf7, 0, 0, 0, 0x06 } };
    pstrcpy(s->ap[0].ssid, 33, ssid); pstrcpy(s->ap[1].ssid, 33, "SSID-Open");
    pbkdf2(pass, ssid, s->pmk); qcrypto_random_bytes(s->gtk, 16, &error_abort);
    s->eapol = timer_new_ms(QEMU_CLOCK_VIRTUAL, eapol_step, s);
}
