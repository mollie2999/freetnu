/* usb-testmouse: a gaming mouse with keys to program, for tests.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md). Two interfaces
 * that both say they know the boot protocol, as the mice with a Holtek chip
 * (04d9:a067) have them: 0 is the pointer, with 16 bits for each direction; 1 is
 * a keyboard with numbered reports (1: keys, 3: media keys, whose usages go to
 * 7fff). It takes SET_PROTOCOL and goes on as before, and refuses lamps.
 * It moves ten times a second and holds the left button two seconds out of four.
 * Interface 1 says twice a second that no key is down; with key=1 it presses and
 * releases A instead.
 *
 * down=1: it moves down, not to the right. boot=1: it takes any SET_PROTOCOL for
 * the boot protocol and has 8 bits for each direction from then on, whatever its
 * descriptor says. Read as 16 bits, a step down is a jump of 256 to the right. boot=2:
 * not even a reset makes it forget that.
 * full=1: the packets of its endpoint are as long as its reports (6 bytes), and what
 * asks for more gets what a real bus gives: a full packet does not end a transfer,
 * and the next one that does not fit any more is an error.
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "hw/core/qdev-properties.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTMOUSE "usb-testmouse"
OBJECT_DECLARE_SIMPLE_TYPE(TestMouse, TESTMOUSE)
struct TestMouse {
    USBDevice dev;
    QEMUTimer *t;
    USBEndpoint *ep[2];
    uint32_t n, key, down, boot, full, had;
    bool plain;
    bool news[2];
};

static const uint8_t pointer[] = {
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x95, 0x08, 0x75, 0x01, 0x81, 0x02,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x06,
    0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0, 0xc0 };
static const uint8_t keys[] = {
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x85, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
    0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0xff, 0x05, 0x07, 0x19, 0x00, 0x29, 0xff, 0x81, 0x00, 0xc0,
    0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x03, 0x15, 0x00, 0x26, 0xff, 0x7f, 0x19, 0x00, 0x2a, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x01, 0x81, 0x00, 0xc0 };
static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Gaming Mouse" };
#define IFACES(size) { \
    { .bInterfaceNumber = 0, .bNumEndpoints = 1, .bInterfaceClass = USB_CLASS_HID, .bInterfaceSubClass = 1, .bInterfaceProtocol = 2, \
      .ndesc = 1, .descs = (USBDescOther[]) { { .data = (uint8_t[]) { 9, 0x21, 0x10, 0x01, 0, 1, 0x22, sizeof(pointer), 0 } } }, \
      .eps = (USBDescEndpoint[]) { { .bEndpointAddress = 0x81, .bmAttributes = 3, .wMaxPacketSize = (size), .bInterval = 1 } } }, \
    { .bInterfaceNumber = 1, .bNumEndpoints = 1, .bInterfaceClass = USB_CLASS_HID, .bInterfaceSubClass = 1, .bInterfaceProtocol = 1, \
      .ndesc = 1, .descs = (USBDescOther[]) { { .data = (uint8_t[]) { 9, 0x21, 0x10, 0x01, 0, 1, 0x22, sizeof(keys), 0 } } }, \
      .eps = (USBDescEndpoint[]) { { .bEndpointAddress = 0x82, .bmAttributes = 3, .wMaxPacketSize = 8, .bInterval = 1 } } } }
static const USBDescIface ifaces[] = IFACES(8), ifaces_full[] = IFACES(6);
#define DEVICE(i) { .bcdUSB = 0x0110, .bMaxPacketSize0 = 8, .bNumConfigurations = 1, \
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 2, .bConfigurationValue = 1, .bmAttributes = 0xa0, .bMaxPower = 50, .nif = 2, .ifs = (i) } } }
static const USBDescDevice device = DEVICE(ifaces), device_full = DEVICE(ifaces_full);
#define DESC(d) { .id = { .idVendor = 0x46f4, .idProduct = 0x0cb5, .bcdDevice = 1, .iManufacturer = 1, .iProduct = 2 }, .full = (d), .str = strings }
static const USBDesc desc = DESC(&device), desc_full = DESC(&device_full);

static void mouse_tick(void *o)
{
    TestMouse *s = o;
    s->n++;
    s->news[0] = true;
    if (s->ep[0]) { usb_wakeup(s->ep[0], 0); }
    if (s->n % 5 == 0) { s->news[1] = true; if (s->ep[1]) { usb_wakeup(s->ep[1], 0); } }
    timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 100);
}

static void mouse_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    if (request == (InterfaceRequest | USB_REQ_GET_DESCRIPTOR) && value >> 8 == 0x22 && index < 2) {
        int n = MIN(length, index ? sizeof(keys) : sizeof(pointer));
        memcpy(data, index ? keys : pointer, n); p->actual_length = n; return;
    }
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    switch (request) {
    case ClassInterfaceOutRequest | 0x09: fprintf(stderr, "testmouse: lamps asked of interface %d, refused\n", index); break;
    case ClassInterfaceOutRequest | 0x0b: fprintf(stderr, "testmouse: interface %d, protocol %d\n", index, value); if (index == 0) { TESTMOUSE(dev)->plain = TESTMOUSE(dev)->boot; } return;
    case ClassInterfaceOutRequest | 0x0a: return; /* idle */
    }
    p->status = USB_RET_STALL;
}

static void mouse_data(USBDevice *dev, USBPacket *p)
{
    TestMouse *s = TESTMOUSE(dev);
    int i = p->ep->nr - 1;
    if (p->pid != USB_TOKEN_IN || i < 0 || i > 1) { p->status = USB_RET_STALL; return; }
    if (!s->news[i]) { p->status = USB_RET_NAK; return; }
    s->news[i] = false;
    if (i == 0) {
        uint8_t wide[6] = { s->n % 40 < 20, !s->down, 0, s->down, 0, 0 }, narrow[4] = { wide[0], wide[1], wide[3], 0 };
        uint8_t *r = s->plain ? narrow : wide;
        int len = s->plain ? 4 : 6, room = p->iov.size - s->had;
        if (!s->full) { usb_packet_copy(p, r, MIN(p->iov.size, len)); return; }
        /* (what was sent before is lost with the transfer: only its length is kept) */
        if (len > room) { s->had = 0; fprintf(stderr, "testmouse: %d bytes for a place of %d\n", len, room); p->status = USB_RET_BABBLE; return; }
        if (len == 6 && len < room) { s->had += len; p->status = USB_RET_NAK; return; }
        if (s->had) { usb_packet_skip(p, s->had); s->had = 0; }
        usb_packet_copy(p, r, len);
    } else {
        uint8_t r[8] = { 1, 0, s->key && s->n % 10 == 0 ? 4 : 0, 0, 0, 0, 0, 0 };
        usb_packet_copy(p, r, MIN(p->iov.size, 8));
    }
}

static void mouse_realize(USBDevice *dev, Error **errp)
{
    TestMouse *s = TESTMOUSE(dev);
    dev->usb_desc = s->full ? &desc_full : &desc;
    usb_desc_init(dev);
    for (int i = 0; i < 2; i++) { s->ep[i] = usb_ep_get(dev, USB_TOKEN_IN, i + 1); }
    s->t = timer_new_ms(QEMU_CLOCK_VIRTUAL, mouse_tick, s);
    timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1000);
}
static void mouse_reset(USBDevice *dev) { if (TESTMOUSE(dev)->boot < 2) { TESTMOUSE(dev)->plain = false; } }
static void mouse_unrealize(USBDevice *dev) { timer_free(TESTMOUSE(dev)->t); }

static const Property mouse_props[] = { DEFINE_PROP_UINT32("key", TestMouse, key, 0), DEFINE_PROP_UINT32("down", TestMouse, down, 0),
    DEFINE_PROP_UINT32("boot", TestMouse, boot, 0), DEFINE_PROP_UINT32("full", TestMouse, full, 0) };
static void mouse_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Gaming Mouse"; uc->realize = mouse_realize; uc->unrealize = mouse_unrealize;
    uc->handle_attach = usb_desc_attach; uc->handle_reset = mouse_reset; uc->handle_control = mouse_control; uc->handle_data = mouse_data;
    device_class_set_props(DEVICE_CLASS(klass), mouse_props);
}
static const TypeInfo mouse_info = { .name = TYPE_TESTMOUSE, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestMouse), .class_init = mouse_class_init };
static void mouse_register(void) { type_register_static(&mouse_info); }
type_init(mouse_register)
