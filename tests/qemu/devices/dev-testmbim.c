/* usb-testmbim: a modem of the mobile network (MBIM 1.0), with its card and its operator, as the driver umb sees it.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/usb.
 *   netdev=    -netdev user,id=n -device usb-testmbim,netdev=n   the operator's network: IP packets go there without Ethernet
 *   dell=on    a Dell DW5821e (413c:81d7): the first configuration is of its maker, MBIM is in the second
 *   pin=1234   the card asks for a PIN; three wrong ones and it wants the PUK, 12345678
 *   apn=NAME   only this access point gives a connection       user=NAME,password=WORD   it asks for them (CHAP)
 *   abroad=on  another operator's network                      nosim=on   no card in it
 *   switch=on  the laptop's switch for the radios is off
 * Everything goes to stderr with testmbim: in front, a mistake of the driver with ERROR.
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qapi/error.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "qemu/bswap.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTMBIM "usb-testmbim"
OBJECT_DECLARE_SIMPLE_TYPE(TestMbim, TESTMBIM)
struct TestMbim {
    USBDevice dev;
    NICState *nic;
    NICConf conf;
    bool dell, abroad, nosim, rfswitch;
    char *pin, *apn, *user, *password;
    USBEndpoint *in, *intr;
    bool open, radio, unlocked, attached, active;
    int left, pukleft;
    uint32_t alarms;
    struct { uint8_t b[1024]; uint32_t n; } answers[32];
    uint32_t nanswers;
    uint8_t out[16384], pkt[4096];
    uint32_t outn, len, at, seq, inseq, lasttid;
    struct { uint8_t b[1600]; uint32_t n; } rx[32];
    uint32_t nrx;
};
#define SAY(...) fprintf(stderr, "testmbim: " __VA_ARGS__)
#define WRONG(...) SAY("ERROR " __VA_ARGS__)
static const uint8_t BASIC[16] = { 0xa2, 0x89, 0xcc, 0x33, 0xbc, 0xbb, 0x8b, 0x4f, 0xb6, 0xb0, 0x13, 0x3e, 0xc2, 0xaa, 0xe6, 0xdf };
static const uint8_t INTERNET[16] = { 0x7e, 0x5e, 0x2a, 0x7e, 0x4e, 0x6f, 0x72, 0x72, 0x73, 0x6b, 0x65, 0x6e, 0x7e, 0x5e, 0x2a, 0x7e };
static const uint8_t MY4[4] = { 10, 0, 2, 15 }, GW4[4] = { 10, 0, 2, 2 }, DNS4[4] = { 10, 0, 2, 3 }, FAR[6] = { 0x52, 0x55, 10, 0, 2, 2 };
static const uint8_t MY6[16] = { 0xfe, 0xc0, [15] = 0x77 }, GW6[16] = { 0xfe, 0x80, [15] = 2 }, DNS6[16] = { 0xfe, 0xc0, [15] = 3 };

#define DATA { .bEndpointAddress = USB_DIR_IN | 1, .bmAttributes = 2, .wMaxPacketSize = 512 }, { .bEndpointAddress = USB_DIR_OUT | 2, .bmAttributes = 2, .wMaxPacketSize = 512 }
static const USBDescIface ifs[] = {
    { .bInterfaceNumber = 0, .bNumEndpoints = 1, .bInterfaceClass = 2, .bInterfaceSubClass = 14, .ndesc = 3, .descs = (USBDescOther[]) {
        { .data = (uint8_t[]) { 5, 0x24, 0, 0x10, 0x01 } }, { .data = (uint8_t[]) { 5, 0x24, 6, 0, 1 } },
        { .data = (uint8_t[]) { 12, 0x24, 0x1b, 0, 1, 0, 4, 16, 128, 0xdc, 5, 0x20 } } },
      .eps = (USBDescEndpoint[]) { { .bEndpointAddress = USB_DIR_IN | 3, .bmAttributes = 3, .wMaxPacketSize = 64, .bInterval = 5 } } },
    { .bInterfaceNumber = 1, .bNumEndpoints = 0, .bInterfaceClass = 10, .bInterfaceProtocol = 2 },
    { .bInterfaceNumber = 1, .bAlternateSetting = 1, .bNumEndpoints = 2, .bInterfaceClass = 10, .bInterfaceProtocol = 2, .eps = (USBDescEndpoint[]) { DATA } } };
static const USBDescIface makers[] = { { .bInterfaceNumber = 0, .bNumEndpoints = 2, .bInterfaceClass = 0xff, .bInterfaceSubClass = 0xff, .eps = (USBDescEndpoint[]) { DATA } } };
static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Modem", [3] = "1" };
#define MBIMCONF(n) { .bNumInterfaces = 2, .bConfigurationValue = n, .bmAttributes = 0xa0, .bMaxPower = 250, .nif = ARRAY_SIZE(ifs), .ifs = ifs }
static const USBDescDevice device = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1, .confs = (USBDescConfig[]) { MBIMCONF(1) } };
static const USBDescDevice two = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 2, .confs = (USBDescConfig[]) {
    { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0xa0, .bMaxPower = 250, .nif = 1, .ifs = makers }, MBIMCONF(2) } };
#define ID(v, p) .id = { .idVendor = v, .idProduct = p, .bcdDevice = 0x100, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .str = strings
static const USBDesc plain = { ID(0x2c7c, 0x0512), .full = &device, .high = &device }, dw5821 = { ID(0x413c, 0x81d7), .full = &two, .high = &two };

/* ---- messages ---- */
static uint8_t *answer(TestMbim *s, uint32_t type, uint32_t tid, uint32_t n)
{
    uint8_t *b;
    if (s->nanswers == ARRAY_SIZE(s->answers)) { WRONG("32 answers and nobody reads them\n"); s->nanswers--; }
    b = s->answers[s->nanswers].b; s->answers[s->nanswers++].n = n;
    memset(b, 0, sizeof(s->answers[0].b));
    stl_le_p(b, type); stl_le_p(b + 4, n); stl_le_p(b + 8, tid);
    s->alarms++; usb_wakeup(s->intr, 0);
    return b;
}
/* the information after the head: whoever makes it appends words, and texts at the end */
typedef struct { uint8_t b[700]; uint32_t n, text; } Info;
static void word(Info *i, uint32_t v) { stl_le_p(i->b + i->n, v); i->n += 4; }
static void bytes(Info *i, const void *p, uint32_t n) { memcpy(i->b + i->n, p, n); i->n += n; }
static void text(Info *i, uint32_t at, const char *t)
{
    uint32_t n = strlen(t);
    stl_le_p(i->b + at, i->n); stl_le_p(i->b + at + 4, n * 2);
    for (uint32_t k = 0; k < n; k++) { stw_le_p(i->b + i->n + 2 * k, t[k]); }
    i->n = ROUND_UP(i->n + 2 * n, 4);
}
static void done(TestMbim *s, uint32_t tid, uint32_t cid, uint32_t status, Info *i)
{
    uint8_t *b = answer(s, 0x80000003, tid, 48 + i->n);
    stl_le_p(b + 12, 1); memcpy(b + 20, BASIC, 16); stl_le_p(b + 36, cid); stl_le_p(b + 40, status); stl_le_p(b + 44, i->n); memcpy(b + 48, i->b, i->n);
}
static void tell(TestMbim *s, uint32_t cid, Info *i)
{
    uint8_t *b = answer(s, 0x80000007, 0, 44 + i->n);
    stl_le_p(b + 12, 1); memcpy(b + 20, BASIC, 16); stl_le_p(b + 36, cid); stl_le_p(b + 40, i->n); memcpy(b + 44, i->b, i->n);
}
static bool registered(TestMbim *s) { return s->radio && s->unlocked && !s->nosim; }
static Info pininfo(TestMbim *s) { Info i = { 0 }; word(&i, s->left ? 2 : 11); word(&i, !s->unlocked); word(&i, s->unlocked ? 3 : s->left ? s->left : s->pukleft); return i; }
static Info sim(TestMbim *s) { Info i = { 0 }; word(&i, s->nosim ? 2 : s->unlocked ? 1 : s->left ? 0 : 6); for (int k = 0; k < 6; k++) { word(&i, 0); } return i; }
static Info reg(TestMbim *s)
{
    Info i = { 0 };
    word(&i, 0); word(&i, !registered(s) ? 1 : s->abroad ? 4 : 3); word(&i, 1); word(&i, 0x3f); word(&i, 1);
    for (int k = 0; k < 7; k++) { word(&i, 0); }
    if (registered(s)) { text(&i, 20, "22288"); text(&i, 28, s->abroad ? "Lontano" : "Prova"); }
    return i;
}
static Info service(TestMbim *s) { Info i = { 0 }; word(&i, 0); word(&i, s->attached ? 2 : 4); word(&i, s->attached ? 0x20 : 0); word(&i, s->attached ? 50000000 : 0); word(&i, 0); word(&i, s->attached ? 150000000 : 0); word(&i, 0); return i; }
static Info connection(TestMbim *s, uint32_t iptype) { Info i = { 0 }; word(&i, 0); word(&i, s->active ? 1 : 3); word(&i, 0); word(&i, iptype); bytes(&i, INTERNET, 16); word(&i, 0); return i; }

static bool wide_is(const uint8_t *info, uint32_t len, uint32_t at, const char *want, const char *what)
{
    uint32_t off = ldl_le_p(info + at), n = ldl_le_p(info + at + 4);
    char t[128] = "";
    if (n && (off + n > len || off % 4 || n > 254)) { WRONG("%s at %u, %u bytes, in %u\n", what, off, n, len); return false; }
    for (uint32_t k = 0; k < n / 2; k++) { t[k] = lduw_le_p(info + off + 2 * k); }
    SAY("%s \"%s\"\n", what, t);
    return !want || !strcmp(t, want);
}
static void command(TestMbim *s, uint32_t tid, const uint8_t *m, uint32_t len)
{
    uint32_t cid = ldl_le_p(m + 36), set = ldl_le_p(m + 40), n = ldl_le_p(m + 44), status = 0, k;
    const uint8_t *in = m + 48;
    Info i = { 0 };
    if (len < 48 || n != len - 48) { WRONG("a command of %u bytes with %u of information\n", len, n); return; }
    if (memcmp(m + 20, BASIC, 16)) { done(s, tid, cid, 9, &i); return; }
    switch (cid) {
    case 1:                                 /* what it is */
        word(&i, 1); word(&i, 1); word(&i, 1); word(&i, 2); word(&i, 0x3f); word(&i, 3); word(&i, 1); word(&i, 8);
        for (k = 0; k < 8; k++) { word(&i, 0); }
        text(&i, 40, "004999010640000"); text(&i, 48, "T77W968.F1"); text(&i, 56, "DW5821e Test");
        break;
    case 2: i = sim(s); break;
    case 3:
        if (set) { s->radio = ldl_le_p(in) == 1 && !s->rfswitch; SAY("radio %s\n", s->radio ? "on" : "off"); if (!s->radio) { s->attached = s->active = false; } }
        word(&i, !s->rfswitch); word(&i, s->radio);
        break;
    case 4:
        if (set) {
            uint32_t type = ldl_le_p(in);
            if (s->unlocked) { status = 28; }
            else if (type == 2 && s->left) {
                if (wide_is(in, n, 8, s->pin, "PIN")) { s->unlocked = true; s->left = 3; } else { s->left--; status = 2; }
            } else if (type == 11 && !s->left) {
                if (wide_is(in, n, 8, "12345678", "PUK") && wide_is(in, n, 16, NULL, "new PIN")) { s->unlocked = true; s->left = 3; } else { s->pukleft--; status = 2; }
            } else { WRONG("PIN of type %u with %d attempts left\n", type, s->left); status = 2; }
            SAY("card %s, %d attempts\n", s->unlocked ? "unlocked" : "locked", s->left);
        }
        i = pininfo(s);
        if (s->unlocked && set) { Info t = sim(s); done(s, tid, cid, status, &i); tell(s, 2, &t); return; }
        break;
    case 9: i = reg(s); break;
    case 10:
        if (set) {
            if (ldl_le_p(in)) { s->attached = s->active = false; } else if (registered(s)) { s->attached = true; } else { status = s->nosim ? 3 : 7; }
            SAY("packet service %s\n", s->attached ? "attached" : "detached");
            Info t = reg(s); tell(s, 9, &t);
        }
        i = service(s);
        break;
    case 11: word(&i, 21); word(&i, 99); word(&i, 5); word(&i, 1); word(&i, 1); break;
    case 12:
        if (!set) { i = connection(s, 1); break; }
        if (n < 60 || memcmp(in + 44, INTERNET, 16)) { WRONG("a connection of %u bytes or not for the Internet\n", n); status = 21; break; }
        if (ldl_le_p(in + 4) == 0) { s->active = false; SAY("disconnected\n"); }
        else if (!s->attached) { status = 12; }
        else if (!wide_is(in, n, 8, s->apn && *s->apn ? s->apn : NULL, "access point")) { status = 18; }
        else if (s->user && *s->user && (ldl_le_p(in + 36) != 2 || !wide_is(in, n, 16, s->user, "user") || !wide_is(in, n, 24, s->password, "password"))) { status = 19; }
        else { s->active = true; s->seq = 0; SAY("connected, %s\n", ldl_le_p(in + 40) == 3 ? "IPv4 and IPv6" : "IPv4"); }
        if (!status) { i = connection(s, ldl_le_p(in + 40)); Info t = service(s); done(s, tid, cid, 0, &i); if (s->active) { t = (Info) { 0 }; word(&t, 21); word(&t, 99); word(&t, 5); word(&t, 1); word(&t, 1); tell(s, 11, &t); } return; }
        break;
    case 15:
        if (!s->active) { status = 16; break; }
        word(&i, 0); word(&i, 15); word(&i, 15); word(&i, 1); word(&i, 60); word(&i, 1); word(&i, 68); word(&i, 88); word(&i, 92);
        word(&i, 1); word(&i, 108); word(&i, 1); word(&i, 112); word(&i, 1428); word(&i, 1428);
        word(&i, 24); bytes(&i, MY4, 4); word(&i, 64); bytes(&i, MY6, 16); bytes(&i, GW4, 4); bytes(&i, GW6, 16); bytes(&i, DNS4, 4); bytes(&i, DNS6, 16);
        break;
    default: SAY("command %u not here\n", cid); status = 9;
    }
    if (cid != 4 && status) { i.n = 0; }
    if (status) { SAY("command %u refused: %u\n", cid, status); }
    done(s, tid, cid, status, &i);
}
static void message(TestMbim *s, const uint8_t *m, uint32_t len)
{
    uint32_t type = ldl_le_p(m), tid = ldl_le_p(m + 8);
    if (len < 12 || ldl_le_p(m + 4) != len) { WRONG("a message of %u bytes says %u\n", len, ldl_le_p(m + 4)); return; }
    if (tid == s->lasttid) { WRONG("number %u twice\n", tid); }
    s->lasttid = tid;
    if (type == 1) { s->open = true; SAY("open, answers of %u bytes at most\n", ldl_le_p(m + 12)); answer(s, 0x80000001, tid, 16); return; }
    if (type == 2) { s->open = s->active = s->attached = false; SAY("closed\n"); answer(s, 0x80000002, tid, 16); return; }
    if (!s->open) { stl_le_p(answer(s, 0x80000004, tid, 16) + 12, 5); return; }
    if (type == 3) { command(s, tid, m, len); return; }
    WRONG("message of type %x\n", type);
}

/* ---- packets ---- */
static uint16_t sum(const uint8_t *b, int n, uint32_t v) { for (int k = 0; k < n; k++) { v += k & 1 ? b[k] : b[k] << 8; } while (v >> 16) { v = (v & 0xffff) + (v >> 16); } return v; }
static ssize_t mb_receive(NetClientState *nc, const uint8_t *b, size_t size)
{
    TestMbim *s = qemu_get_nic_opaque(nc);
    uint8_t r[128] = { 0 };
    if (!s->dev.attached || size < 34) { return size; }
    if (b[12] == 8 && b[13] == 6 && b[21] == 1 && !memcmp(b + 38, MY4, 4)) {          /* who has it: I */
        memcpy(r, b + 6, 6); memcpy(r + 6, s->conf.macaddr.a, 6); memcpy(r + 12, b + 12, 8); r[21] = 2;
        memcpy(r + 22, s->conf.macaddr.a, 6); memcpy(r + 28, MY4, 4); memcpy(r + 32, b + 22, 10);
        qemu_send_packet(nc, r, 60); return size;
    }
    if (b[12] == 0x86 && b[13] == 0xdd && size >= 78 && b[20] == 58 && b[54] >= 133 && b[54] <= 137) {      /* neighbours */
        if (b[54] != 135 || memcmp(b + 62, MY6, 16)) { return size; }
        memcpy(r, b + 6, 6); memcpy(r + 6, s->conf.macaddr.a, 6); r[12] = 0x86; r[13] = 0xdd; r[14] = 0x60; r[19] = 32; r[20] = 58; r[21] = 255;
        memcpy(r + 22, MY6, 16); memcpy(r + 38, b + 22, 16); r[54] = 136; r[58] = 0x60; memcpy(r + 62, MY6, 16); r[78] = 2; r[79] = 1; memcpy(r + 80, s->conf.macaddr.a, 6);
        stw_be_p(r + 56, ~sum(r + 22, 64, 32 + 58)); qemu_send_packet(nc, r, 86); return size;
    }
    if (!((b[12] == 8 && !b[13]) || (b[12] == 0x86 && b[13] == 0xdd)) || !s->active) { return size; }
    if (s->nrx == ARRAY_SIZE(s->rx)) { return 0; }
    size = b[12] == 8 ? MIN(size - 14, lduw_be_p(b + 16)) : MIN(size - 14, lduw_be_p(b + 18) + 40);
    memcpy(s->rx[s->nrx].b, b + 14, MIN(size, 1600)); s->rx[s->nrx++].n = size;
    usb_wakeup(s->in, 0);
    return size + 14;
}
static NetClientInfo mb_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = mb_receive };

static void block(TestMbim *s, const uint8_t *b, uint32_t len)
{
    uint32_t ndp = lduw_le_p(b + 10), n;
    uint8_t f[1700];
    if (len < 28 || memcmp(b, "NCMH", 4) || lduw_le_p(b + 4) != 12 || lduw_le_p(b + 8) != len || ndp + 16 > len || ndp % 4) { WRONG("block of %u bytes: %.4s, says %u, table at %u\n", len, b, lduw_le_p(b + 8), ndp); return; }
    if (lduw_le_p(b + 6) != (uint16_t)s->seq++) { WRONG("block %u, not %u\n", lduw_le_p(b + 6), s->seq - 1); s->seq = lduw_le_p(b + 6) + 1; }
    n = lduw_le_p(b + ndp + 4);
    if (memcmp(b + ndp, "IPS\0", 4) || ndp + n > len) { WRONG("table %.3s%u of %u\n", b + ndp, b[ndp + 3], n); return; }
    if (!s->active) { WRONG("packets without a connection\n"); return; }
    for (uint32_t k = 8; k + 4 <= n; k += 4) {
        uint32_t at = lduw_le_p(b + ndp + k), l = lduw_le_p(b + ndp + k + 2);
        if (!at || !l) { if (k + 4 != n) { WRONG("the end in the middle\n"); } return; }
        if (at + l > len || l > 1500 || at % 4) { WRONG("packet of %u at %u\n", l, at); continue; }
        if (l > 1428) { WRONG("packet of %u, the operator takes 1428\n", l); }
        memcpy(f, FAR, 6); memcpy(f + 6, s->conf.macaddr.a, 6); stw_be_p(f + 12, b[at] >> 4 == 6 ? 0x86dd : 0x800);
        memcpy(f + 14, b + at, l); memset(f + 14 + l, 0, 60);
        qemu_send_packet(qemu_get_queue(s->nic), f, MAX(l + 14, 60));
    }
    WRONG("a table without an end\n");
}
static void mb_data(USBDevice *dev, USBPacket *p)
{
    TestMbim *s = TESTMBIM(dev);
    uint32_t k, n;
    if (p->pid == USB_TOKEN_OUT && p->ep->nr == 2) {
        k = MIN(p->iov.size, sizeof(s->out) - s->outn);
        usb_packet_copy(p, s->out + s->outn, k); s->outn += k; p->actual_length = p->iov.size;
        if (p->iov.size % 512 == 0 && p->iov.size && s->outn < 8192) { return; }
        if (s->outn) { block(s, s->out, s->outn); }
        s->outn = 0; return;
    }
    if (p->pid == USB_TOKEN_IN && p->ep->nr == 3) {
        uint8_t m[8] = { 0xa1, 1 };
        if (!s->alarms) { p->status = USB_RET_NAK; return; }
        s->alarms--; usb_packet_copy(p, m, 8); return;
    }
    if (p->pid != USB_TOKEN_IN || p->ep->nr != 1) { p->status = USB_RET_STALL; return; }
    if (!s->len) {
        if (!s->nrx) { p->status = USB_RET_NAK; return; }
        for (n = 0, k = 0; n < s->nrx && n < 8 && k + s->rx[n].n + 4 < 3000; n++) { k += ROUND_UP(s->rx[n].n, 4); }
        memset(s->pkt, 0, sizeof(s->pkt));
        memcpy(s->pkt, "NCMH", 4); s->pkt[4] = 12; stw_le_p(s->pkt + 6, s->inseq++); s->pkt[10] = 12;
        memcpy(s->pkt + 12, "IPS\0", 4); stw_le_p(s->pkt + 16, 12 + 4 * n);
        for (k = 0, s->len = 24 + 4 * n; k < n; k++) {
            stw_le_p(s->pkt + 20 + 4 * k, s->len); stw_le_p(s->pkt + 22 + 4 * k, s->rx[k].n);
            memcpy(s->pkt + s->len, s->rx[k].b, s->rx[k].n); s->len += ROUND_UP(s->rx[k].n, 4);
        }
        stw_le_p(s->pkt + 8, s->len);
        memmove(s->rx, s->rx + n, sizeof(s->rx[0]) * (s->nrx - n)); s->nrx -= n; s->at = 0;
        qemu_flush_queued_packets(qemu_get_queue(s->nic));
    }
    k = MIN(p->iov.size, s->len - s->at);
    usb_packet_copy(p, s->pkt + s->at, k); s->at += k;
    if (s->at == s->len && (k % 512 != 0 || k < p->iov.size)) { s->len = s->at = 0; }
}
static void mb_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestMbim *s = TESTMBIM(dev);
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    if (index) { WRONG("request %04x to interface %u\n", request, index); }
    switch (request) {
    case 0x2100: message(s, data, length); return;
    case 0xa101:
        if (!s->nanswers) { p->actual_length = 0; return; }
        if ((uint32_t)length < s->answers[0].n) { WRONG("%d bytes for an answer of %u\n", length, s->answers[0].n); }
        p->actual_length = MIN((uint32_t)length, s->answers[0].n); memcpy(data, s->answers[0].b, p->actual_length);
        memmove(s->answers, s->answers + 1, sizeof(s->answers[0]) * --s->nanswers); return;
    case 0xa180: {
        uint8_t t[28] = { 28, 0, 1, 0, 0, 0x10, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0, 0x20, 0, 0, 4, 0, 0, 0, 4, 0, 16, 0 };
        p->actual_length = MIN(length, 28); memcpy(data, t, p->actual_length); return;
    }
    case 0x2105: SAY("reset\n"); s->open = s->active = s->attached = false; s->nanswers = s->alarms = 0; return;
    case 0x2186: return;
    }
    WRONG("request %04x value %x index %x length %d\n", request, value, index, length);
    p->status = USB_RET_STALL;
}
static void mb_reset(USBDevice *dev)
{
    TestMbim *s = TESTMBIM(dev);
    s->open = s->active = s->attached = s->radio = false; s->nanswers = s->alarms = s->nrx = s->len = s->outn = s->seq = 0; s->lasttid = ~0;
}
static void mb_realize(USBDevice *dev, Error **errp)
{
    TestMbim *s = TESTMBIM(dev);
    dev->usb_desc = s->dell ? &dw5821 : &plain;
    usb_desc_init(dev);
    s->unlocked = !s->pin || !*s->pin; s->left = 3; s->pukleft = 10;
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    s->nic = qemu_new_nic(&mb_net, &s->conf, object_get_typename(OBJECT(s)), s->dev.qdev.id, &s->dev.qdev.mem_reentrancy_guard, s);
    s->in = usb_ep_get(dev, USB_TOKEN_IN, 1); s->intr = usb_ep_get(dev, USB_TOKEN_IN, 3);
}
static void mb_unrealize(USBDevice *dev) { if (TESTMBIM(dev)->nic) { qemu_del_nic(TESTMBIM(dev)->nic); } }
static const Property mb_props[] = { DEFINE_PROP_BOOL("dell", TestMbim, dell, false), DEFINE_PROP_BOOL("abroad", TestMbim, abroad, false), DEFINE_PROP_BOOL("nosim", TestMbim, nosim, false),
    DEFINE_PROP_BOOL("switch", TestMbim, rfswitch, false), DEFINE_PROP_STRING("pin", TestMbim, pin), DEFINE_PROP_STRING("apn", TestMbim, apn), DEFINE_PROP_STRING("user", TestMbim, user),
    DEFINE_PROP_STRING("password", TestMbim, password), DEFINE_NIC_PROPERTIES(TestMbim, conf) };
static void mb_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Modem"; uc->realize = mb_realize; uc->unrealize = mb_unrealize; uc->handle_reset = mb_reset;
    uc->handle_attach = usb_desc_attach; uc->handle_control = mb_control; uc->handle_data = mb_data;
    device_class_set_props(DEVICE_CLASS(klass), mb_props);
}
static const TypeInfo mb_info = { .name = TYPE_TESTMBIM, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestMbim), .class_init = mb_class_init };
static void mb_register(void) { type_register_static(&mb_info); }
type_init(mb_register)
