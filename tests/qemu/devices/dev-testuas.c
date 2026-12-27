/* usb-testuas: a disk in memory that knows both transports, bulk-only and USB Attached SCSI, and does
 * something wrong when it is told to; for kernel/src/drivers/xhci/uas.rs (tests/qemu/uas-fail.txt).
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md).
 *   how=1 fail=N   the N-th transfer: the pipe for statuses stalls
 *   how=2          ... is never answered
 *   how=3          ... is refused with a response
 *   how=4          ... ends with UNIT ATTENTION (a command's own failure, nothing is wrong with the disk)
 *   how=5          ... the pipe for the data stalls
 *   how=7          ... and the four after it are answered with BUSY
 *   how=6          the setting for several commands is refused
 *   luns=2         two disks in one device (the kernel uses one, by the bulk-only transport)
 *   plain=off      it has no bulk-only setting
 *   often=on       not only once: each N-th transfer
 * As with real bridges the two settings share the pipes for data. Commands that wait at the same time are
 * done from the last to the first.
 *
 * SPDX-License-Identifier: GPL-2.0-or-later
 */
#include "qemu/osdep.h"
#include "qemu/main-loop.h"
#include "qemu/bswap.h"
#include "qemu/module.h"
#include "hw/core/qdev-properties.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTUAS "usb-testuas"
OBJECT_DECLARE_SIMPLE_TYPE(TestUas, TESTUAS)
#define TAGS 17
typedef struct Cmd { bool on, read, data_done, answered, counted, bad; uint8_t cdb[16], status, key, asc, answer[64]; uint32_t len, have; uint64_t at; uint32_t order; } Cmd;
struct TestUas {
    USBDevice dev; QEMUBH *bh; USBDesc desc; uint8_t *mem; uint32_t mb, fail, how, luns, lun, seen, order; bool plain, often, failed;
    Cmd cmd[TAGS]; USBPacket *status[TAGS], *data[TAGS];
    /* bulk-only */
    int phase; uint32_t bot_tag, bot_len; uint8_t key, asc;
};

#define PIPE(n) .extra = (uint8_t[]) { 4, 0x24, n, 0 }
#define BULK(a, mps) .bEndpointAddress = a, .bmAttributes = 2, .wMaxPacketSize = mps
#define PLAIN(mps, burst) { .bNumEndpoints = 2, .bInterfaceClass = 8, .bInterfaceSubClass = 6, .bInterfaceProtocol = 0x50, \
    .eps = (USBDescEndpoint[]) { { BULK(0x81, mps), .bMaxBurst = burst }, { BULK(0x02, mps), .bMaxBurst = burst } } }
#define MANY(alt, mps, burst, st) { .bAlternateSetting = alt, .bNumEndpoints = 4, .bInterfaceClass = 8, .bInterfaceSubClass = 6, .bInterfaceProtocol = 0x62, \
    .eps = (USBDescEndpoint[]) { { BULK(0x81, mps), .bMaxBurst = burst, .bmAttributes_super = st, PIPE(3) }, { BULK(0x02, mps), .bMaxBurst = burst, .bmAttributes_super = st, PIPE(4) }, \
        { BULK(0x83, mps), .bmAttributes_super = st, PIPE(2) }, { BULK(0x04, mps), PIPE(1) } } }
static const USBDescIface uas_both_high[] = { PLAIN(512, 0), MANY(1, 512, 0, 0) }, uas_both_super[] = { PLAIN(1024, 15), MANY(1, 1024, 15, 4) };
static const USBDescIface uas_only_high[] = { MANY(0, 512, 0, 0) }, uas_only_super[] = { MANY(0, 1024, 15, 4) };
#define DEVICE_OF(usb, mps0, n, i) { .bcdUSB = usb, .bMaxPacketSize0 = mps0, .bNumConfigurations = 1, \
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0xc0, .nif = n, .ifs = i } } }
static const USBDescDevice both_high = DEVICE_OF(0x0200, 64, 2, uas_both_high), both_super = DEVICE_OF(0x0300, 9, 2, uas_both_super);
static const USBDescDevice only_high = DEVICE_OF(0x0200, 64, 1, uas_only_high), only_super = DEVICE_OF(0x0300, 9, 1, uas_only_super);
static const USBDescStrings uas_strings = { [1] = "FreeTNU", [2] = "Test Bridge", [3] = "U-0001" };

static bool streams(TestUas *s) { return s->dev.speed == USB_SPEED_SUPER; }
static bool many(TestUas *s) { return !s->plain || s->dev.altsetting[0] == 1; }

/* What a command does: its answer, or the place in memory. */
static void uas_begin(TestUas *s, Cmd *c, const uint8_t *cdb)
{
    uint64_t blocks = (uint64_t)s->mb << 11;
    memset(c, 0, sizeof(*c));
    c->on = true; c->order = ++s->order; c->read = true; memcpy(c->cdb, cdb, 16);
    switch (cdb[0]) {
    case 0x00: case 0x1b: case 0x35: break;
    case 0x03: c->answer[0] = 0x70; c->answer[2] = s->key; c->answer[7] = 10; c->answer[12] = s->asc; c->len = MIN(18, cdb[4]); break;
    case 0x12:
        if (cdb[1] & 1) { goto unknown; }
        c->answer[2] = 6; c->answer[3] = 2; c->answer[4] = 31; memcpy(c->answer + 8, "FreeTNU Test Bridge     1.0 ", 28); c->len = MIN(36, cdb[4]); break;
    case 0x25: stl_be_p(c->answer, blocks - 1); stl_be_p(c->answer + 4, 512); c->len = 8; break;
    case 0x28: case 0x2a:
        c->read = cdb[0] == 0x28; c->at = (uint64_t)ldl_be_p(cdb + 2) << 9; c->len = lduw_be_p(cdb + 7) << 9;
        if (c->at + c->len > blocks << 9) { c->len = 0; c->status = 2; c->key = 5; c->asc = 0x21; }
        c->at += (uint64_t)s->lun * (blocks << 9);
        break;
    default: unknown: c->status = 2; c->key = 5; c->asc = 0x20; break;
    }
    c->data_done = c->len == 0;
}
static bool is_transfer(Cmd *c) { return c->cdb[0] == 0x28 || c->cdb[0] == 0x2a; }
static void uas_move(TestUas *s, Cmd *c, USBPacket *p)
{
    uint32_t n = MIN(p->iov.size - p->actual_length, c->len - c->have);
    usb_packet_copy(p, is_transfer(c) ? s->mem + c->at + c->have : c->answer + c->have, n);
    c->have += n;
    if (c->have == c->len) { c->data_done = true; }
}
static void uas_end(TestUas *s, USBPacket **pp, int status)
{
    USBPacket *p = *pp;
    *pp = NULL; p->status = status; usb_packet_complete(&s->dev, p);
}
static void uas_forget(TestUas *s) { memset(s->cmd, 0, sizeof(s->cmd)); s->phase = 0; }

/* Everything that can go on, the last command first. */
static void uas_work(void *opaque)
{
    TestUas *s = opaque;
    for (int turn = 0; turn < 4 * TAGS; turn++) {
        int t = 0;
        for (int i = 1; i < TAGS; i++) {
            Cmd *c = &s->cmd[i];
            int k = streams(s) ? i : 0;
            bool can = c->on && (!c->data_done ? s->data[k] || (!streams(s) && !c->answered && s->status[0]) : s->status[k] != NULL);
            if (can && (!t || c->order > s->cmd[t].order)) { t = i; }
        }
        if (!t) { return; }
        Cmd *c = &s->cmd[t];
        int k = streams(s) ? t : 0;
        uint8_t iu[34] = { 0 };
        stw_be_p(iu + 2, t);
        if (is_transfer(c) && !c->counted && s->how == 7) {
            c->counted = true;
            if (++s->seen >= s->fail && s->seen < s->fail + 5) { c->status = 8; c->data_done = true; continue; }
        }
        if (is_transfer(c) && !c->counted && c->status == 0 && s->how && s->how < 6 && !s->failed) {
            c->counted = true; c->bad = ++s->seen >= s->fail; s->failed = c->bad && !s->often; if (c->bad && s->often) { s->seen = 0; }
            if (c->bad) {             if (!s->often) { fprintf(stderr, "usb-testuas: how %u at transfer %u (%s)\n", s->how, s->seen, c->read ? "read" : "write"); } }
        }
        if (c->bad) { /* (as soon as there is the packet that it wants to spoil) */
            switch (s->how) {
            case 1: if (s->status[k]) { c->on = false; uas_end(s, &s->status[k], USB_RET_STALL); continue; } break;
            case 2: c->on = false; continue;
            case 3: if (s->status[k]) { c->on = false; iu[0] = 4; iu[7] = 2; usb_packet_copy(s->status[k], iu, 8); uas_end(s, &s->status[k], USB_RET_SUCCESS); continue; } break;
            case 4: c->bad = false; c->status = 2; c->key = 6; c->asc = 0x29; c->data_done = true; continue;
            case 5: if (s->data[k]) { c->on = false; uas_end(s, &s->data[k], USB_RET_STALL); continue; } break;
            }
        }
        if (!c->data_done && s->data[k]) { uas_move(s, c, s->data[k]); uas_end(s, &s->data[k], USB_RET_SUCCESS); continue; }
        if (!c->data_done) { /* without streams: say that the data may come */
            c->answered = true; iu[0] = c->read ? 6 : 7; usb_packet_copy(s->status[0], iu, 4); uas_end(s, &s->status[0], USB_RET_SUCCESS); continue;
        }
        iu[0] = 3; iu[6] = c->status;
        if (c->status) { stw_be_p(iu + 14, 18); iu[16] = 0x70; iu[18] = c->key; iu[23] = 10; iu[28] = c->asc; }
        usb_packet_copy(s->status[k], iu, MIN(s->status[k]->iov.size, c->status ? 34 : 16));
        c->on = false;
        uas_end(s, &s->status[k], USB_RET_SUCCESS);
    }
}

static void uas_data(USBDevice *dev, USBPacket *p)
{
    TestUas *s = TESTUAS(dev);
    int k = p->stream;
    if (many(s)) {
        if (k >= TAGS || (k != 0) != (streams(s) && p->ep->nr != 4)) { p->status = USB_RET_STALL; return; }
        if (p->ep->nr == 4) {
            uint8_t iu[32] = { 0 };
            usb_packet_copy(p, iu, MIN(p->iov.size, 32));
            int t = lduw_be_p(iu + 2);
            if (t == 0xadde) { p->status = USB_RET_STALL; return; } /* SeaBIOS looks for a disk to start from */
            if (iu[0] != 1 || t == 0 || t >= TAGS || s->cmd[t].on) { fprintf(stderr, "usb-testuas: BAD COMMAND %u, tag %d\n", iu[0], t); p->status = USB_RET_STALL; return; }
            s->lun = 0;
            uas_begin(s, &s->cmd[t], iu + 16);
        } else {
            USBPacket **pp = p->ep->nr == 3 ? &s->status[k] : &s->data[k];
            if (*pp) { fprintf(stderr, "usb-testuas: TWO PACKETS on pipe %d\n", p->ep->nr); p->status = USB_RET_STALL; return; }
            *pp = p; p->status = USB_RET_ASYNC;
        }
        qemu_bh_schedule(s->bh);
        return;
    }
    Cmd *c = &s->cmd[0];
    if (p->pid == USB_TOKEN_OUT && s->phase == 0) {
        uint8_t w[31] = { 0 };
        usb_packet_copy(p, w, MIN(p->iov.size, 31));
        if (p->iov.size != 31 || ldl_le_p(w) != 0x43425355) { fprintf(stderr, "usb-testuas: BAD CBW\n"); p->status = USB_RET_STALL; return; }
        s->bot_tag = ldl_le_p(w + 4); s->bot_len = ldl_le_p(w + 8);
        s->lun = MIN(w[13], s->luns - 1);
        uas_begin(s, c, w + 15);
        s->phase = c->len && s->bot_len ? 1 : 2;
        if (!c->len && s->bot_len) { s->phase = 3; }
    } else if (s->phase == 1 && (p->pid == USB_TOKEN_IN) == c->read) {
        uas_move(s, c, p);
        if (c->data_done || c->have >= s->bot_len) { s->phase = 2; }
    } else if (s->phase == 3) { s->phase = 2; if (p->pid == USB_TOKEN_OUT) { p->actual_length = p->iov.size; }
    } else if (s->phase == 2 && p->pid == USB_TOKEN_IN) {
        uint8_t w[13] = { 0 };
        stl_le_p(w, 0x53425355); stl_le_p(w + 4, s->bot_tag); stl_le_p(w + 8, s->bot_len - MIN(c->have, s->bot_len)); w[12] = c->status ? 1 : 0;
        if (c->cdb[0] != 3) { s->key = c->key; s->asc = c->asc; }
        usb_packet_copy(p, w, MIN(p->iov.size, 13));
        s->phase = 0;
    } else { p->status = USB_RET_STALL; }
}
static void uas_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestUas *s = TESTUAS(dev);
    if (request == (InterfaceOutRequest | USB_REQ_SET_INTERFACE)) {
        if (!s->often) { fprintf(stderr, "usb-testuas: setting %d\n", value); }
        if (s->how == 6 && value == 1) { p->status = USB_RET_STALL; return; }
        uas_forget(s);
    }
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    if (request == (ClassInterfaceRequest | 0xfe) && !many(s)) { data[0] = s->luns - 1; p->actual_length = 1; return; }
    if (request == (ClassInterfaceOutRequest | 0xff) && !many(s)) { s->phase = 0; return; }
    p->status = USB_RET_STALL;
}
static void uas_cancel(USBDevice *dev, USBPacket *p)
{
    TestUas *s = TESTUAS(dev);
    for (int i = 0; i < TAGS; i++) { if (s->status[i] == p) { s->status[i] = NULL; } if (s->data[i] == p) { s->data[i] = NULL; } }
}
static void uas_reset(USBDevice *dev) { TestUas *s = TESTUAS(dev); uas_forget(s); s->key = s->asc = 0; }
static void uas_realize(USBDevice *dev, Error **errp)
{
    TestUas *s = TESTUAS(dev);
    s->desc = (USBDesc) { .id = { .idVendor = 0x1209, .idProduct = 0x0010 + s->how + 0x10 * (s->luns - 1), .bcdDevice = 0x100, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 },
        .high = s->plain ? &both_high : &only_high, .super = s->plain ? &both_super : &only_super, .str = uas_strings };
    dev->usb_desc = &s->desc;
    s->mem = g_malloc0(((size_t)s->mb << 20) * s->luns);
    s->bh = qemu_bh_new(uas_work, s);
    usb_desc_create_serial(dev); usb_desc_init(dev);
}
static void uas_unrealize(USBDevice *dev) { TestUas *s = TESTUAS(dev); qemu_bh_delete(s->bh); g_free(s->mem); }
static const Property testuas_props[] = {
    DEFINE_PROP_UINT32("mb", TestUas, mb, 64), DEFINE_PROP_UINT32("fail", TestUas, fail, 100), DEFINE_PROP_UINT32("how", TestUas, how, 0), DEFINE_PROP_UINT32("luns", TestUas, luns, 1), DEFINE_PROP_BOOL("plain", TestUas, plain, true), DEFINE_PROP_BOOL("often", TestUas, often, false),
};
static void uas_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Bridge"; uc->realize = uas_realize; uc->unrealize = uas_unrealize; uc->handle_reset = uas_reset;
    uc->handle_attach = usb_desc_attach; uc->handle_control = uas_control; uc->handle_data = uas_data; uc->cancel_packet = uas_cancel;
    device_class_set_props(DEVICE_CLASS(klass), testuas_props);
}
static const TypeInfo testuas_info = { .name = TYPE_TESTUAS, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestUas), .class_init = uas_class_init };
static void testuas_register(void) { type_register_static(&testuas_info); }
type_init(testuas_register)
