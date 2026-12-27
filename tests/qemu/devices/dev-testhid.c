/* usb-testhid: a HID device that is no input device, for the test of kernel/src/drivers/hidraw.rs
 * (tests/qemu/hidraw.txt, tests/progs/hidraw.c).
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md).
 *   interface 0  like a security key: reports of 64 bytes without a number, an endpoint for each way.
 *                What it is sent comes back with every bit turned round.
 *   interface 1  its maker's own: input 2 and output 3 of 8 bytes, feature 4 of 16, and one endpoint.
 *                Output 3 comes back as input 2; the feature keeps what it is given.
 * What does not come the way it has to is refused: output for interface 0 by a request, for example.
 *
 * SPDX-License-Identifier: GPL-2.0-or-later
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTHID "usb-testhid"
OBJECT_DECLARE_SIMPLE_TYPE(TestHid, TESTHID)
#define WAITING 8
struct TestHid { USBDevice dev; uint8_t key[WAITING][64], own[WAITING][9], feature[17]; int nkey, nown; };

static const uint8_t key_rep[] = { 0x06, 0xd0, 0xf1, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x20, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x81, 0x02, 0x09, 0x21, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x91, 0x02, 0xc0 };
static const uint8_t own_rep[] = { 0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
    0x85, 0x02, 0x95, 0x08, 0x09, 0x02, 0x81, 0x02, 0x85, 0x03, 0x95, 0x08, 0x09, 0x03, 0x91, 0x02, 0x85, 0x04, 0x95, 0x10, 0x09, 0x04, 0xb1, 0x02, 0xc0 };
#define HIDDESC(rep) .ndesc = 1, .descs = (USBDescOther[]) { { .data = (uint8_t[]) { 9, 0x21, 0x11, 1, 0, 1, 0x22, sizeof(rep), 0 } } }
static const USBDescStrings hid_strings = { [1] = "FreeTNU", [2] = "Test Key", [3] = "K-0001" };
static const USBDescIface hid_ifs[] = {
    { .bInterfaceNumber = 0, .bNumEndpoints = 2, .bInterfaceClass = 3, HIDDESC(key_rep),
      .eps = (USBDescEndpoint[]) { { .bEndpointAddress = 0x81, .bmAttributes = 3, .wMaxPacketSize = 64, .bInterval = 2 }, { .bEndpointAddress = 0x01, .bmAttributes = 3, .wMaxPacketSize = 64, .bInterval = 2 } } },
    { .bInterfaceNumber = 1, .bNumEndpoints = 1, .bInterfaceClass = 3, HIDDESC(own_rep),
      .eps = (USBDescEndpoint[]) { { .bEndpointAddress = 0x82, .bmAttributes = 3, .wMaxPacketSize = 16, .bInterval = 2 } } },
};
static const USBDescDevice hid_device = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 2, .bConfigurationValue = 1, .bmAttributes = 0x80, .bMaxPower = 50, .nif = 2, .ifs = hid_ifs } } };
static const USBDesc hid_desc = { .id = { .idVendor = 0x1209, .idProduct = 0x0001, .bcdDevice = 0x100, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &hid_device, .str = hid_strings };

static void hid_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestHid *s = TESTHID(dev);
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    switch (request) {
    case InterfaceRequest | USB_REQ_GET_DESCRIPTOR:
        if (value >> 8 == 0x22 && index < 2) {
            const uint8_t *r = index ? own_rep : key_rep;
            int n = index ? sizeof(own_rep) : sizeof(key_rep);
            p->actual_length = MIN(n, length); memcpy(data, r, p->actual_length); return;
        }
        break;
    case ClassInterfaceOutRequest | 0x0a: return; /* SET_IDLE */
    case ClassInterfaceOutRequest | 0x09: /* SET_REPORT: numbered, so its number is the first byte */
        if (index == 1 && value == 0x0203 && length == 9 && data[0] == 3 && s->nown < WAITING) {
            memcpy(s->own[s->nown], data, 9); s->own[s->nown++][0] = 2;
            usb_wakeup(usb_ep_get(dev, USB_TOKEN_IN, 2), 0); return;
        }
        if (index == 1 && value == 0x0304 && length == 17 && data[0] == 4) { memcpy(s->feature, data, 17); return; }
        break;
    case ClassInterfaceRequest | 0x01: /* GET_REPORT */
        if (index == 1 && value == 0x0304) { s->feature[0] = 4; p->actual_length = MIN(17, length); memcpy(data, s->feature, p->actual_length); return; }
        break;
    }
    p->status = USB_RET_STALL;
}
static void hid_data(USBDevice *dev, USBPacket *p)
{
    TestHid *s = TESTHID(dev);
    if (p->pid == USB_TOKEN_OUT && p->ep->nr == 1) {
        if (s->nkey == WAITING) { p->status = USB_RET_NAK; return; }
        uint8_t b[64] = { 0 };
        usb_packet_copy(p, b, MIN(p->iov.size, 64));
        for (int i = 0; i < 64; i++) { s->key[s->nkey][i] = ~b[i]; }
        s->nkey++;
        usb_wakeup(usb_ep_get(dev, USB_TOKEN_IN, 1), 0);
    } else if (p->pid == USB_TOKEN_IN && p->ep->nr == 1 && s->nkey) {
        usb_packet_copy(p, s->key[0], MIN(p->iov.size, 64)); memmove(s->key[0], s->key[1], sizeof(s->key) - 64); s->nkey--;
    } else if (p->pid == USB_TOKEN_IN && p->ep->nr == 2 && s->nown) {
        usb_packet_copy(p, s->own[0], MIN(p->iov.size, 9)); memmove(s->own[0], s->own[1], sizeof(s->own) - 9); s->nown--;
    } else { p->status = USB_RET_NAK; }
}
static void hid_reset(USBDevice *dev) { TestHid *s = TESTHID(dev); s->nkey = s->nown = 0; memset(s->feature, 0, sizeof(s->feature)); }
static void hid_realize(USBDevice *dev, Error **errp) { dev->usb_desc = &hid_desc; usb_desc_create_serial(dev); usb_desc_init(dev); }
static void hid_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Key"; uc->realize = hid_realize; uc->handle_reset = hid_reset;
    uc->handle_attach = usb_desc_attach; uc->handle_control = hid_control; uc->handle_data = hid_data;
}
static const TypeInfo hid_info = { .name = TYPE_TESTHID, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestHid), .class_init = hid_class_init };
static void hid_register(void) { type_register_static(&hid_info); }
type_init(hid_register)
