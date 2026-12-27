/* usb-testphone: a phone with four configurations, for tests.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md). Its interfaces
 * are laid out as an iPhone's: pictures; pictures and the maker's own; the same
 * and the maker's network. It says on standard error which configuration it is
 * told to take, and turns into something else at each: from the second on it
 * leaves the bus and comes back after a second, unless patient=1.
 *   leave=MS   leaves MS milliseconds after every configuration, whatever is done
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qapi/error.h"
#include "hw/core/qdev-properties.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTPHONE "usb-testphone"
OBJECT_DECLARE_SIMPLE_TYPE(TestPhone, TESTPHONE)
struct TestPhone {
    USBDevice dev;
    QEMUTimer *t;
    uint32_t leave, sets, patient, visits;
    bool away;
};

#define EPS(a, b) (USBDescEndpoint[]) { { .bEndpointAddress = USB_DIR_OUT | a, .bmAttributes = 2, .wMaxPacketSize = 512 }, { .bEndpointAddress = USB_DIR_IN | b, .bmAttributes = 2, .wMaxPacketSize = 512 } }
#define PICTURES { .bInterfaceNumber = 0, .bNumEndpoints = 2, .bInterfaceClass = 6, .bInterfaceSubClass = 1, .bInterfaceProtocol = 1, .eps = EPS(1, 1) }
#define MAKER { .bInterfaceNumber = 1, .bNumEndpoints = 2, .bInterfaceClass = 0xff, .bInterfaceSubClass = 0xfe, .bInterfaceProtocol = 2, .eps = EPS(2, 2) }
static const USBDescIface one[] = { PICTURES }, two[] = { PICTURES, MAKER }, three[] = { PICTURES, MAKER,
    { .bInterfaceNumber = 2, .bAlternateSetting = 0, .bNumEndpoints = 0, .bInterfaceClass = 0xff, .bInterfaceSubClass = 0xfd, .bInterfaceProtocol = 1 },
    { .bInterfaceNumber = 2, .bAlternateSetting = 1, .bNumEndpoints = 2, .bInterfaceClass = 0xff, .bInterfaceSubClass = 0xfd, .bInterfaceProtocol = 1, .eps = EPS(3, 3) } };
static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Phone", [3] = "0123456789" };
#define CONF(v, n, k, i) { .bNumInterfaces = n, .bConfigurationValue = v, .bmAttributes = 0xc0, .bMaxPower = 250, .nif = k, .ifs = i }
static const USBDescDevice device = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 4,
    .confs = (USBDescConfig[]) { CONF(1, 1, 1, one), CONF(2, 1, 1, one), CONF(3, 2, 2, two), CONF(4, 3, 4, three) } };
static const USBDesc desc = { .id = { .idVendor = 0x46f4, .idProduct = 0x0cb6, .bcdDevice = 1, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &device, .high = &device, .str = strings };

static void phone_tick(void *o)
{
    TestPhone *s = o;
    if (s->away) {
        s->away = false; s->sets = 0; s->visits++;
        fprintf(stderr, "testphone: is back, %u\n", s->visits);
        usb_device_attach(&s->dev, &error_abort);
    } else if (s->dev.attached) {
        fprintf(stderr, "testphone: leaves\n");
        s->away = true;
        usb_device_detach(&s->dev);
        timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1000);
    }
}

static void phone_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestPhone *s = TESTPHONE(dev);
    int r = usb_desc_handle_control(dev, p, request, value, index, length, data);
    if (r >= 0) {
        if (request == (DeviceOutRequest | USB_REQ_SET_CONFIGURATION)) {
            fprintf(stderr, "testphone: configuration %d\n", value);
            s->sets++;
            if (s->leave || (s->sets > 1 && !s->patient)) { timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + (s->leave ? s->leave : 50)); }
        }
        return;
    }
    if (request >> 8 == 0xc0 || request >> 8 == 0x40) { fprintf(stderr, "testphone: request %04x value %x index %x length %d\n", request, value, index, length); }
    p->status = USB_RET_STALL;
}
static void phone_data(USBDevice *dev, USBPacket *p)
{
    if (p->pid == USB_TOKEN_IN) { p->status = USB_RET_NAK; } else { p->actual_length = p->iov.size; }
}

static void phone_realize(USBDevice *dev, Error **errp)
{
    TestPhone *s = TESTPHONE(dev);
    dev->usb_desc = &desc;
    usb_desc_init(dev);
    s->t = timer_new_ms(QEMU_CLOCK_VIRTUAL, phone_tick, s);
}
static void phone_unrealize(USBDevice *dev) { timer_free(TESTPHONE(dev)->t); }

static const Property phone_props[] = { DEFINE_PROP_UINT32("leave", TestPhone, leave, 0), DEFINE_PROP_UINT32("patient", TestPhone, patient, 0) };
static void phone_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Phone"; uc->realize = phone_realize; uc->unrealize = phone_unrealize;
    uc->handle_attach = usb_desc_attach; uc->handle_control = phone_control; uc->handle_data = phone_data;
    uc->set_interface = NULL;
    device_class_set_props(DEVICE_CLASS(klass), phone_props);
}
static const TypeInfo phone_info = { .name = TYPE_TESTPHONE, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestPhone), .class_init = phone_class_init };
static void phone_register(void) { type_register_static(&phone_info); }
type_init(phone_register)
