/* usb-testprn: a printer on USB for tests.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md). With ipp=on it
 * has two interfaces for IPP over USB, whose bytes go to and come from
 * `chardev` and `chardev2`; else it is an old laser printer, and what is
 * printed comes out of `chardev`. tests/qemu/printing.py is the other end.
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

#define TYPE_TESTPRN "usb-testprn"
OBJECT_DECLARE_SIMPLE_TYPE(TestPrn, TESTPRN)

typedef struct { TestPrn *s; CharFrontend cs; GByteArray *in; USBEndpoint *ep; } Pipe;
struct TestPrn {
    USBDevice dev;
    Pipe pipe[2];
    bool ipp;
    USBDesc desc;
};

#define ID_OLD "MFG:Hewlett-Packard;MDL:HP LaserJet 4;CMD:PCL,PJL;CLS:PRINTER;"
#define ID_IPP "MFG:FreeTNU;MDL:Test Printer;CMD:PDF,URF;CLS:PRINTER;"
static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Printer", [3] = "1234", [4] = "Hewlett-Packard", [5] = "HP LaserJet 4" };
#define EPS(n) .bNumEndpoints = 2, .eps = (USBDescEndpoint[]) { \
        { .bEndpointAddress = 0x80 | (n), .bmAttributes = 2, .wMaxPacketSize = 512 }, { .bEndpointAddress = (n), .bmAttributes = 2, .wMaxPacketSize = 512 } }
static const USBDescIface ipp[] = {
    { .bInterfaceNumber = 0, .bAlternateSetting = 0, .bInterfaceClass = 7, .bInterfaceSubClass = 1, .bInterfaceProtocol = 2, EPS(1) },
    { .bInterfaceNumber = 0, .bAlternateSetting = 1, .bInterfaceClass = 7, .bInterfaceSubClass = 1, .bInterfaceProtocol = 4, EPS(1) },
    { .bInterfaceNumber = 1, .bAlternateSetting = 0, .bInterfaceClass = 7, .bInterfaceSubClass = 1, .bInterfaceProtocol = 4, EPS(2) } };
static const USBDescDevice dev_ipp = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 2, .bConfigurationValue = 1, .bmAttributes = 0xc0, .bMaxPower = 50, .nif = 3, .ifs = ipp } } };
static const USBDescDevice dev_old = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0xc0, .bMaxPower = 50, .nif = 1, .ifs = ipp } } };

static int prn_can_read(void *o) { Pipe *p = o; return p->in->len < 65536 ? 4096 : 0; }
static void prn_read(void *o, const uint8_t *d, int n)
{
    Pipe *p = o;
    g_byte_array_append(p->in, d, n);
    if (p->ep) { usb_wakeup(p->ep, 0); }
}

static void prn_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestPrn *s = TESTPRN(dev);
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    if (request == ((USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE) << 8)) {
        const char *id = s->ipp ? ID_IPP : ID_OLD;
        int n = strlen(id) + 2;
        data[0] = n >> 8; data[1] = n;
        memcpy(data + 2, id, MIN(n, length) - 2);
        p->actual_length = MIN(n, length);
        return;
    }
    if (request == ((USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE) << 8 | 1)) { data[0] = 0x18; p->actual_length = 1; return; }
    if ((request & 0xff) == 2) { return; }
    p->status = USB_RET_STALL;
}

static void prn_data(USBDevice *dev, USBPacket *p)
{
    TestPrn *s = TESTPRN(dev);
    Pipe *c = &s->pipe[p->ep->nr == 2];
    if (p->pid == USB_TOKEN_OUT) {
        guint8 b[4096];
        size_t left = p->iov.size;
        while (left) {
            size_t n = MIN(left, sizeof(b));
            usb_packet_copy(p, b, n);
            qemu_chr_fe_write_all(&c->cs, b, n);
            left -= n;
        }
        return;
    }
    if (!c->in->len) { p->status = USB_RET_NAK; return; }
    size_t n = MIN(p->iov.size, c->in->len);
    usb_packet_copy(p, c->in->data, n);
    g_byte_array_remove_range(c->in, 0, n);
    qemu_chr_fe_accept_input(&c->cs);
}

static void prn_realize(USBDevice *dev, Error **errp)
{
    TestPrn *s = TESTPRN(dev);
    s->desc = (USBDesc) { .id = { .idVendor = 0x46f4, .idProduct = s->ipp ? 0x0cb0 : 0x0cb1, .bcdDevice = 0x100, .iManufacturer = s->ipp ? 1 : 4, .iProduct = s->ipp ? 2 : 5, .iSerialNumber = 3 },
                          .high = s->ipp ? &dev_ipp : &dev_old, .str = strings };
    dev->usb_desc = &s->desc;
    usb_desc_init(dev);
    for (int i = 0; i < 2; i++) {
        s->pipe[i].s = s;
        s->pipe[i].in = g_byte_array_new();
        s->pipe[i].ep = usb_ep_get(dev, USB_TOKEN_IN, i + 1);
        qemu_chr_fe_set_handlers(&s->pipe[i].cs, prn_can_read, prn_read, NULL, NULL, &s->pipe[i], NULL, true);
    }
}

static const Property prn_props[] = { DEFINE_PROP_CHR("chardev", TestPrn, pipe[0].cs), DEFINE_PROP_CHR("chardev2", TestPrn, pipe[1].cs), DEFINE_PROP_BOOL("ipp", TestPrn, ipp, true) };
static void prn_class_init(ObjectClass *k, const void *d)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(k);
    uc->product_desc = "Test Printer";
    uc->realize = prn_realize; uc->handle_control = prn_control; uc->handle_data = prn_data;
    uc->handle_attach = usb_desc_attach;
    device_class_set_props(DEVICE_CLASS(k), prn_props);
}
static const TypeInfo prn_info = { .name = TYPE_TESTPRN, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestPrn), .class_init = prn_class_init };
static void prn_register(void) { type_register_static(&prn_info); }
type_init(prn_register)
