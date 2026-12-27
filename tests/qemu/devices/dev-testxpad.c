/* usb-testxpad: Microsoft's game controllers as a computer sees them, for the
 * test of kernel/src/drivers/hiddev.rs (tests/qemu/xpad.txt).
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md).
 *   kind=0  the Xbox 360's, by cable
 *   kind=1  its receiver: a controller joins, plays and leaves
 *   kind=2  the Xbox One's: silent until it is switched on, and its middle
 *           button is said again and again until somebody confirms it
 * Every 200 ms A goes down or up and the left stick moves. What it is told is
 * printed.
 *
 * SPDX-License-Identifier: GPL-2.0-or-later
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "hw/core/qdev-properties.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTXPAD "usb-testxpad"
OBJECT_DECLARE_SIMPLE_TYPE(TestXpad, TESTXPAD)
struct TestXpad { USBDevice dev; QEMUTimer *t; USBEndpoint *ep; uint32_t kind; int n; bool on, news, guide, confirmed; };

static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Controller" };
#define IFACE(name, sub, proto, out) \
    static const USBDescIface name = { .bInterfaceNumber = 0, .bNumEndpoints = 2, .bInterfaceClass = 0xff, .bInterfaceSubClass = sub, .bInterfaceProtocol = proto, \
        .eps = (USBDescEndpoint[]) { { .bEndpointAddress = 0x81, .bmAttributes = 3, .wMaxPacketSize = 32, .bInterval = 4 }, { .bEndpointAddress = out, .bmAttributes = 3, .wMaxPacketSize = 32, .bInterval = 8 } } }; \
    static const USBDescDevice name##_dev = { .bcdUSB = 0x0200, .bDeviceClass = 0xff, .bDeviceSubClass = 0xff, .bDeviceProtocol = 0xff, .bMaxPacketSize0 = 8, .bNumConfigurations = 1, \
        .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0xa0, .bMaxPower = 250, .nif = 1, .ifs = &name } } }
IFACE(cable, 0x5d, 1, 0x02); IFACE(air, 0x5d, 129, 0x01); IFACE(one, 0x47, 0xd0, 0x01);
#define DESC(name, prod) static const USBDesc name##_desc = { .id = { .idVendor = 0x045e, .idProduct = prod, .bcdDevice = 0x114, .iManufacturer = 1, .iProduct = 2 }, .full = &name##_dev, .str = strings }
DESC(cable, 0x028e); DESC(air, 0x0719); DESC(one, 0x02ea);

static void xpad_tick(void *o)
{
    TestXpad *s = o;
    if (s->on) { s->n++; s->news = true; if (s->ep) { usb_wakeup(s->ep, 0); } }
    timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 200);
}
static void xpad_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) < 0) { p->status = USB_RET_STALL; }
}
static void xpad_data(USBDevice *dev, USBPacket *p)
{
    TestXpad *s = TESTXPAD(dev);
    uint8_t b[64] = { 0 };
    if (p->pid == USB_TOKEN_OUT) {
        int n = MIN(p->iov.size, sizeof(b));
        usb_packet_copy(p, b, n);
        fprintf(stderr, "xpad: told");
        for (int i = 0; i < n; i++) { fprintf(stderr, " %02x", b[i]); }
        fprintf(stderr, "\n");
        if (s->kind == 2) { if (b[0] == 5 && b[1] == 0x20 && b[3] == 1) { s->on = true; } if (b[0] == 1 && b[1] == 0x20 && b[5] == 7) { s->confirmed = true; } }
        return;
    }
    if (!s->news) { p->status = USB_RET_NAK; return; }
    s->news = false;
    bool down = s->n & 1;
    int16_t x = down ? 0x1234 : 0, y = down ? -0x2000 : 0;
    if (s->kind == 2) {
        if (s->n >= 6 && !s->confirmed) { uint8_t g[] = { 7, 0x30, 9, 2, 1, 0x5b }; usb_packet_copy(p, g, sizeof(g)); return; }
        b[0] = 0x20; b[2] = s->n; b[3] = 14; b[4] = down ? 0x10 : 0; b[5] = down ? 1 : 0; stw_le_p(b + 6, down ? 1023 : 0); stw_le_p(b + 10, x); stw_le_p(b + 12, y);
        usb_packet_copy(p, b, 18); return;
    }
    uint8_t *r = b;
    if (s->kind == 1) {
        if (s->n == 1 || s->n == 12) { b[0] = 8; b[1] = s->n == 1 ? 0x80 : 0; usb_packet_copy(p, b, 2); return; }
        if (s->n > 12) { p->status = USB_RET_NAK; return; }
        b[1] = 1; b[3] = 0xf0; r = b + 4;
    }
    r[1] = 0x14; r[2] = down ? 1 : 0; r[3] = down ? 0x10 : 0; r[4] = down ? 255 : 0; stw_le_p(r + 6, x); stw_le_p(r + 8, y);
    usb_packet_copy(p, b, s->kind == 1 ? 29 : 20);
}
static void xpad_realize(USBDevice *dev, Error **errp)
{
    TestXpad *s = TESTXPAD(dev);
    dev->usb_desc = s->kind == 0 ? &cable_desc : s->kind == 1 ? &air_desc : &one_desc;
    usb_desc_init(dev);
    s->on = s->kind != 2;
    s->ep = usb_ep_get(dev, USB_TOKEN_IN, 1);
    s->t = timer_new_ms(QEMU_CLOCK_VIRTUAL, xpad_tick, s);
    timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 15000);
}
static void xpad_unrealize(USBDevice *dev) { timer_free(TESTXPAD(dev)->t); }
static const Property xpad_props[] = { DEFINE_PROP_UINT32("kind", TestXpad, kind, 0) };
static void xpad_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Controller"; uc->realize = xpad_realize; uc->unrealize = xpad_unrealize;
    uc->handle_attach = usb_desc_attach; uc->handle_control = xpad_control; uc->handle_data = xpad_data;
    device_class_set_props(DEVICE_CLASS(klass), xpad_props);
}
static const TypeInfo xpad_info = { .name = TYPE_TESTXPAD, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestXpad), .class_init = xpad_class_init };
static void xpad_register(void) { type_register_static(&xpad_info); }
type_init(xpad_register)
