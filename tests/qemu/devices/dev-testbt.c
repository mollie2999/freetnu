/* usb-testbt: a Bluetooth controller on USB for tests, whose radio is a program.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md). Commands and
 * data go out on `chardev` as H4 packets (a type byte, then the packet), and
 * what comes in the same way goes to the guest: events (4) on the interrupt
 * endpoint, data (2) on the bulk one. tests/qemu/btsim.py is the other end.
 * vid/pid make it look like a certain chip. An event of type 0x84 goes to the
 * bulk endpoint, as from Intel's boot loader. Voice packets (3) go through
 * interface 1, whose settings have isochronous endpoints of several sizes;
 * alts=N leaves only the first N of them.
 *
 * For chips that are given a firmware: a request of the maker's goes out as
 * 0x10, its 8 bytes, what is told; a question is answered by 0x10, a length of
 * two bytes (0xffff: refused) and the answer. After request 0x40/1 the bulk
 * endpoint takes a file (0x11, two bytes of length, the piece) until 0x12
 * comes. 0x13, a release and a product number: the device goes and comes back
 * with these. class=255 is what Broadcom's say, release=N the bcdDevice.
 */
#include "qemu/osdep.h"
#include "qapi/error.h"
#include "qemu/module.h"
#include "chardev/char-fe.h"
#include "hw/core/qdev-properties.h"
#include "hw/core/qdev-properties-system.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTBT "usb-testbt"
OBJECT_DECLARE_SIMPLE_TYPE(TestBt, TESTBT)

typedef struct { GByteArray *b; guint pos; } Pkt;
struct TestBt {
    USBDevice dev;
    CharFrontend cs;
    uint16_t vid, pid;
    uint8_t alts, class;
    uint16_t release;
    bool file;               /* the bulk endpoint takes a firmware */
    USBPacket *asked;        /* a question that waits for its answer */
    USBDescIface ifs[8];
    USBDesc desc;
    USBDescDevice device;
    USBDescConfig conf;
    GByteArray *in;
    GQueue q[3];             /* to the guest: events, data, voice */
    GByteArray *voice;       /* a voice packet from the guest, until it is whole */
    GByteArray *out;         /* a data packet from the guest, until it is whole */
    USBEndpoint *ep[2];
};

static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Bluetooth" };
static const USBDescIface ifaces[] = { { .bInterfaceNumber = 0, .bNumEndpoints = 3, .bInterfaceClass = 0xe0, .bInterfaceSubClass = 1, .bInterfaceProtocol = 1,
    .eps = (USBDescEndpoint[]) {
        { .bEndpointAddress = 0x81, .bmAttributes = 3, .wMaxPacketSize = 64, .bInterval = 1 },
        { .bEndpointAddress = 0x82, .bmAttributes = 2, .wMaxPacketSize = 512 },
        { .bEndpointAddress = 0x02, .bmAttributes = 2, .wMaxPacketSize = 512 } } },
#define VOICE(n, size) { .bInterfaceNumber = 1, .bAlternateSetting = n, .bNumEndpoints = 2, .bInterfaceClass = 0xe0, .bInterfaceSubClass = 1, .bInterfaceProtocol = 1, \
    .eps = (USBDescEndpoint[]) { /* (every millisecond at high speed) */ \
        { .bEndpointAddress = 0x83, .bmAttributes = 1, .wMaxPacketSize = size, .bInterval = 4 }, \
        { .bEndpointAddress = 0x03, .bmAttributes = 1, .wMaxPacketSize = size, .bInterval = 4 } } }
    VOICE(0, 0), VOICE(1, 9), VOICE(2, 17), VOICE(3, 25), VOICE(4, 33), VOICE(5, 49), VOICE(6, 63) };
static const USBDescDevice device = { .bcdUSB = 0x0200, .bDeviceClass = 0xe0, .bDeviceSubClass = 1, .bDeviceProtocol = 1, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 2, .bConfigurationValue = 1, .bmAttributes = 0xc0, .bMaxPower = 50, .nif = ARRAY_SIZE(ifaces), .ifs = ifaces } } };

static void to_host(TestBt *s, uint8_t type, const uint8_t *d, int n)
{
    qemu_chr_fe_write_all(&s->cs, &type, 1);
    qemu_chr_fe_write_all(&s->cs, d, n);
}

static int bt_can_read(void *o) { return 4096; }
static void bt_read(void *o, const uint8_t *d, int n)
{
    TestBt *s = o;
    g_byte_array_append(s->in, d, n);
    for (;;) {
        uint8_t *b = s->in->data;
        guint len = s->in->len, need, kind;
        if (len && b[0] == 0x12) { s->file = false; g_byte_array_remove_range(s->in, 0, 1); continue; }
        if (len < 5 && !(len >= 3 && b[0] == 0x10)) { return; }
        if (b[0] == 0x10) {
            guint n = b[1] | b[2] << 8, have = n == 0xffff ? 0 : n;
            if (len < 3 + have) { return; }
            USBPacket *p = s->asked;
            if (p) {
                s->asked = NULL;
                memcpy(s->dev.data_buf, b + 3, MIN(have, sizeof(s->dev.data_buf)));
                p->actual_length = have;
                p->status = n == 0xffff ? USB_RET_STALL : USB_RET_SUCCESS;
                g_byte_array_remove_range(s->in, 0, 3 + have);
                usb_generic_async_ctrl_complete(&s->dev, p);
            } else { g_byte_array_remove_range(s->in, 0, 3 + have); }
            continue;
        }
        if (b[0] == 0x13) {
            s->desc.id.bcdDevice = b[1] | b[2] << 8;
            s->desc.id.idProduct = b[3] | b[4] << 8;
            s->file = false;
            usb_device_detach(&s->dev);
            g_byte_array_set_size(s->in, 0);
            usb_device_attach(&s->dev, NULL);
            return;
        }
        kind = (b[0] & 0x7f) == 4 ? 0 : b[0] == 3 ? 2 : 1;
        need = 1 + (kind == 0 ? 2 + b[2] : kind == 2 ? 3 + b[3] : 4 + (b[3] | b[4] << 8));
        if (len < need) { return; }
        Pkt *p = g_new0(Pkt, 1);
        p->b = g_byte_array_new();
        g_byte_array_append(p->b, b + 1, need - 1);
        if (b[0] & 0x80) { kind = 1; }
        g_byte_array_remove_range(s->in, 0, need);
        g_queue_push_tail(&s->q[kind], p);
        if (kind < 2) { usb_wakeup(s->ep[kind], 0); continue; }
        if (s->q[2].length > 40) { /* nobody listens */
            p = g_queue_pop_head(&s->q[2]); g_byte_array_free(p->b, true); g_free(p);
        }
    }
}

static void bt_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    if (request == ((USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_DEVICE) << 8)) { to_host(TESTBT(dev), 1, data, length); return; }
    TestBt *s = TESTBT(dev);
    if ((request >> 8 & 0x60) == USB_TYPE_VENDOR) {
        uint8_t b[8] = { request >> 8, request, value, value >> 8, index, index >> 8, length, length >> 8 };
        to_host(s, 0x10, b, 8);
        if (request & USB_DIR_IN << 8) { s->asked = p; p->status = USB_RET_ASYNC; return; }
        qemu_chr_fe_write_all(&s->cs, data, length);
        if (request == 0x4001) { s->file = true; }
        return;
    }
    p->status = USB_RET_STALL;
}
static void bt_cancel(USBDevice *dev, USBPacket *p) { if (TESTBT(dev)->asked == p) { TESTBT(dev)->asked = NULL; } }

static void bt_data(USBDevice *dev, USBPacket *p)
{
    TestBt *s = TESTBT(dev);
    if (p->pid == USB_TOKEN_OUT) {
        guint8 b[4096];
        size_t n = MIN(p->iov.size, sizeof(b));
        usb_packet_copy(p, b, n);
        if (p->ep->nr == 2 && s->file) {
            uint8_t l[2] = { n, n >> 8 };
            to_host(s, 0x11, l, 2);
            qemu_chr_fe_write_all(&s->cs, b, n);
            return;
        }
        if (p->ep->nr == 3) {
            g_byte_array_append(s->voice, b, n);
            while (s->voice->len >= 3 && s->voice->len >= 3 + s->voice->data[2]) {
                n = 3 + s->voice->data[2];
                to_host(s, 3, s->voice->data, n);
                g_byte_array_remove_range(s->voice, 0, n);
            }
            return;
        }
        /* Intel's boot loader takes commands here: they have no handle */
        if (n >= 3 && s->out->len == 0 && b[0] == 0x09 && b[1] == 0xfc && 3 + b[2] == n) { to_host(s, 1, b, n); return; }
        g_byte_array_append(s->out, b, n);
        while (s->out->len >= 4) {
            guint need = 4 + (s->out->data[2] | s->out->data[3] << 8);
            if (s->out->len < need) { break; }
            to_host(s, 2, s->out->data, need);
            g_byte_array_remove_range(s->out, 0, need);
        }
        return;
    }
    int kind = p->ep->nr - 1;
    Pkt *k = g_queue_peek_head(&s->q[kind]);
    if (!k) { p->status = kind == 2 ? USB_RET_SUCCESS : USB_RET_NAK; return; }
    size_t n = MIN(p->iov.size, k->b->len - k->pos);
    usb_packet_copy(p, k->b->data + k->pos, n);
    k->pos += n;
    /* (a packet that fills its last transfer is not followed by an empty one: real chips differ) */
    if (k->pos >= k->b->len) { g_queue_pop_head(&s->q[kind]); g_byte_array_free(k->b, true); g_free(k); }
}

/* another setting of the voice interface: what was under way is gone */
static void bt_setting(USBDevice *dev, int interface, int was, int now)
{
    TestBt *s = TESTBT(dev);
    Pkt *p;
    if (interface != 1) { return; }
    g_byte_array_set_size(s->voice, 0);
    while ((p = g_queue_pop_head(&s->q[2]))) { g_byte_array_free(p->b, true); g_free(p); }
}

static void bt_realize(USBDevice *dev, Error **errp)
{
    TestBt *s = TESTBT(dev);
    s->desc = (USBDesc) { .id = { .idVendor = s->vid, .idProduct = s->pid, .bcdDevice = s->release, .iManufacturer = 1, .iProduct = 2 }, .full = &s->device, .high = &s->device, .str = strings };
    s->conf = device.confs[0];
    s->conf.nif = MIN(1 + s->alts, ARRAY_SIZE(ifaces));
    for (int i = 0; i < ARRAY_SIZE(ifaces); i++) { s->ifs[i] = ifaces[i]; s->ifs[i].bInterfaceClass = s->class; }
    s->conf.ifs = s->ifs;
    s->device = device;
    if (s->class != 0xe0) { s->device.bDeviceClass = s->class; }
    s->device.confs = &s->conf;
    dev->usb_desc = &s->desc;
    usb_desc_init(dev);
    s->in = g_byte_array_new();
    s->out = g_byte_array_new();
    s->voice = g_byte_array_new();
    g_queue_init(&s->q[0]); g_queue_init(&s->q[1]); g_queue_init(&s->q[2]);
    s->ep[0] = usb_ep_get(dev, USB_TOKEN_IN, 1);
    s->ep[1] = usb_ep_get(dev, USB_TOKEN_IN, 2);
    qemu_chr_fe_set_handlers(&s->cs, bt_can_read, bt_read, NULL, NULL, s, NULL, true);
}

static const Property bt_props[] = { DEFINE_PROP_CHR("chardev", TestBt, cs), DEFINE_PROP_UINT16("vid", TestBt, vid, 0x46f4), DEFINE_PROP_UINT16("pid", TestBt, pid, 0x0ca4), DEFINE_PROP_UINT8("alts", TestBt, alts, 7),
    DEFINE_PROP_UINT8("class", TestBt, class, 0xe0), DEFINE_PROP_UINT16("release", TestBt, release, 1) };

static void bt_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Bluetooth"; uc->realize = bt_realize;
    uc->handle_attach = usb_desc_attach; uc->handle_control = bt_control; uc->handle_data = bt_data; uc->set_interface = bt_setting; uc->cancel_packet = bt_cancel;
    device_class_set_props(DEVICE_CLASS(klass), bt_props);
}
static const TypeInfo bt_info = { .name = TYPE_TESTBT, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestBt), .class_init = bt_class_init };
static void bt_register(void) { type_register_static(&bt_info); }
type_init(bt_register)
