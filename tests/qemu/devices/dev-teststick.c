/* usb-teststick: a wireless adapter that is a CD with its Windows driver until it is told to eject it.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md). It is 0bda:1a2b, as Realtek's adapters are;
 * when the "disc" is ejected it leaves the bus and comes back after a second as product=ID (0xc811, a
 * RTL8811CU), without a radio: every register reads 0. It says so on standard error.
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/bswap.h"
#include "qapi/error.h"
#include "hw/core/qdev-properties.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTSTICK "usb-teststick"
OBJECT_DECLARE_SIMPLE_TYPE(TestStick, TESTSTICK)
struct TestStick {
    USBDevice dev;
    QEMUTimer *t;
    uint32_t vendor, product, reads;
    bool radio, away;
    uint8_t data[256], csw[13];
    int len, at, csw_at;       /* -1: no status waits */
    USBDesc second;
};

#define EP(a) { .bEndpointAddress = a, .bmAttributes = 2, .wMaxPacketSize = 512 }
static const USBDescIface disc = { .bInterfaceNumber = 0, .bNumEndpoints = 2, .bInterfaceClass = 8, .bInterfaceSubClass = 6, .bInterfaceProtocol = 0x50, .eps = (USBDescEndpoint[]) { EP(0x81), EP(0x02) } };
static const USBDescIface radio = { .bInterfaceNumber = 0, .bNumEndpoints = 4, .bInterfaceClass = 0xff, .bInterfaceSubClass = 0xff, .bInterfaceProtocol = 0xff, .eps = (USBDescEndpoint[]) { EP(0x84), EP(0x05), EP(0x06), EP(0x08) } };
#define DEVICE(i) { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1, .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0x80, .bMaxPower = 250, .nif = 1, .ifs = i } } }
static const USBDescDevice first_device = DEVICE(&disc), second_device = DEVICE(&radio);
static const USBDescStrings strings = { [1] = "Realtek", [2] = "DISK", [3] = "00000001" };
static const USBDesc first = { .id = { .idVendor = 0x0bda, .idProduct = 0x1a2b, .bcdDevice = 0x200, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &first_device, .high = &first_device, .str = strings };

static void stick_tick(void *o)
{
    TestStick *s = o;
    if (s->away) {
        s->away = false; s->radio = true;
        s->second = first; s->second.id.idVendor = s->vendor; s->second.id.idProduct = s->product; s->second.full = s->second.high = &second_device;
        s->dev.usb_desc = &s->second;
        fprintf(stderr, "teststick: is back as %04x:%04x\n", s->vendor, s->product);
        usb_device_attach(&s->dev, &error_abort);
    } else if (s->dev.attached) {
        s->away = true;
        usb_device_detach(&s->dev);
        timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1000);
    }
}

static void stick_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestStick *s = TESTSTICK(dev);
    if (s->radio && request == 0xc005) {
        memset(data, 0, length); p->actual_length = length;
        if (s->reads++ == 0) { fprintf(stderr, "teststick: its driver reads register %x\n", value); }
        return;
    }
    if (s->radio && request == 0x4005) { return; }
    if (!s->radio && request == 0xa1fe) { data[0] = 0; p->actual_length = 1; return; }
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) < 0) { p->status = USB_RET_STALL; }
}

static void stick_data(USBDevice *dev, USBPacket *p)
{
    TestStick *s = TESTSTICK(dev);
    uint8_t c[31];
    int k;
    if (s->radio) { if (p->pid == USB_TOKEN_IN) { p->status = USB_RET_NAK; } else { p->actual_length = p->iov.size; } return; }
    if (p->pid == USB_TOKEN_OUT) {
        if (p->iov.size != 31) { p->status = USB_RET_STALL; return; }
        usb_packet_copy(p, c, 31);
        s->len = s->at = 0; memset(s->data, 0, sizeof(s->data));
        k = MIN(ldl_le_p(c + 8), sizeof(s->data));
        memcpy(s->csw, "USBS", 4); memcpy(s->csw + 4, c + 4, 4); memset(s->csw + 8, 0, 5); s->csw_at = 0;
        fprintf(stderr, "teststick: command %02x %02x %02x %02x %02x\n", c[15], c[16], c[17], c[18], c[19]);
        if (c[15] == 0x12) { s->data[0] = 5; s->data[1] = 0x80; s->data[4] = 31; memcpy(s->data + 8, "Realtek Driver Storage  2.00", 28); s->len = MIN(k, 36); }
        else if (c[15] == 3) { s->data[0] = 0x70; s->data[2] = 2; s->data[7] = 10; s->data[12] = 0x3a; s->len = MIN(k, 18); }
        else if (c[15] == 0x1b && (c[19] & 3) == 2) { timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 20); }
        else if (c[15] != 0x1e) { s->csw[12] = 1; if (k) { s->len = k; } }
        return;
    }
    if (s->at < s->len) { k = MIN(p->iov.size, s->len - s->at); usb_packet_copy(p, s->data + s->at, k); s->at += k; return; }
    if (s->csw_at >= 0) { usb_packet_copy(p, s->csw, MIN(p->iov.size, 13)); s->csw_at = -1; return; }
    p->status = USB_RET_NAK;
}

static void stick_realize(USBDevice *dev, Error **errp)
{
    TestStick *s = TESTSTICK(dev);
    dev->usb_desc = &first;
    usb_desc_init(dev);
    s->csw_at = -1;
    s->t = timer_new_ms(QEMU_CLOCK_VIRTUAL, stick_tick, s);
}
static void stick_unrealize(USBDevice *dev) { timer_free(TESTSTICK(dev)->t); }

static const Property stick_props[] = { DEFINE_PROP_UINT32("vendor", TestStick, vendor, 0x0bda), DEFINE_PROP_UINT32("product", TestStick, product, 0xc811) };
static void stick_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Stick"; uc->realize = stick_realize; uc->unrealize = stick_unrealize;
    uc->handle_attach = usb_desc_attach; uc->handle_control = stick_control; uc->handle_data = stick_data;
    device_class_set_props(DEVICE_CLASS(klass), stick_props);
}
static const TypeInfo stick_info = { .name = TYPE_TESTSTICK, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestStick), .class_init = stick_class_init };
static void stick_register(void) { type_register_static(&stick_info); }
type_init(stick_register)
