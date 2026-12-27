/* usb-testphone: a phone with four configurations, for tests.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md). Its interfaces
 * are laid out as an iPhone's: pictures; pictures and the maker's own; the same
 * and the maker's network. It says on standard error which configuration it is
 * told to take, and turns into something else at each: from the second on it
 * leaves the bus and comes back after a second, unless patient=1.
 *   leave=MS   leaves MS milliseconds after every configuration, whatever is done
 *   apple=1|2  is an iPhone with its personal hotspot, of the time before iOS 16 (1) or
 *              after (2: frames packed as in NCM); the network is netdev=ID, and the
 *              hotspot is on trust=MS milliseconds after it has been plugged in (3000)
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qapi/error.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "qemu/bswap.h"
#include "hw/usb/usb.h"
#include "desc.h"
#include "qom/object.h"

#define TYPE_TESTPHONE "usb-testphone"
OBJECT_DECLARE_SIMPLE_TYPE(TestPhone, TESTPHONE)
struct TestPhone {
    USBDevice dev;
    QEMUTimer *t;
    uint32_t leave, sets, patient, visits, apple, trust;
    bool away;
    NICState *nic;
    NICConf conf;
    int64_t since;
    USBEndpoint *in;
    uint32_t n, used, sizes[22];       /* frames that wait, one after the other */
    uint8_t frames[40000], ntb[44000], out[4096];
    uint32_t len, at, outn;            /* what is being sent; what has come of a frame */
    bool said;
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

static const USBDesc apple = { .id = { .idVendor = 0x05ac, .idProduct = 0x12a8, .bcdDevice = 1, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &device, .high = &device, .str = strings };

/* the hotspot */
static bool phone_on(TestPhone *s) { return qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) - s->since >= s->trust; }
static ssize_t phone_receive(NetClientState *nc, const uint8_t *buf, size_t size)
{
    TestPhone *s = qemu_get_nic_opaque(nc);
    if (!phone_on(s) || !s->dev.attached || size > 1514) { return size; }
    if (s->n == (s->apple > 1 ? 22 : 1) || s->used + size + 4 > sizeof(s->frames)) { return 0; }
    memcpy(s->frames + s->used, buf, size);
    s->sizes[s->n++] = size; s->used += size;
    usb_wakeup(s->in, 0);
    return size;
}
static NetClientInfo phone_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = phone_receive };

static void phone_pack(TestPhone *s)
{
    uint32_t i, at = 12 + 8 + 22 * 4, from = 0;
    if (s->apple == 1) {
        s->ntb[0] = s->ntb[1] = 0;
        memcpy(s->ntb + 2, s->frames, s->used);
        s->len = s->used + 2;
    } else {
        memset(s->ntb, 0, at);
        memcpy(s->ntb, "NCMH", 4); stw_le_p(s->ntb + 4, 12); stw_le_p(s->ntb + 10, 12);
        memcpy(s->ntb + 12, "NCM0", 4); stw_le_p(s->ntb + 16, 8 + 22 * 4);
        for (i = 0; i < s->n; i++) {
            at = (at + 3) & ~3;
            stw_le_p(s->ntb + 20 + i * 4, at); stw_le_p(s->ntb + 22 + i * 4, s->sizes[i]);
            memcpy(s->ntb + at, s->frames + from, s->sizes[i]);
            at += s->sizes[i]; from += s->sizes[i];
        }
        stw_le_p(s->ntb + 8, at);
        s->len = at;
        if (s->n > 3 && !s->said) { s->said = true; fprintf(stderr, "testphone: %u frames in one transfer\n", s->n); }
    }
    s->n = s->used = s->at = 0;
    qemu_flush_queued_packets(qemu_get_queue(s->nic));
}
static void phone_network(TestPhone *s, USBPacket *p)
{
    uint32_t k;
    if (p->pid == USB_TOKEN_OUT) {
        k = MIN(p->iov.size, sizeof(s->out) - s->outn);
        usb_packet_copy(p, s->out + s->outn, k);
        s->outn += k; p->actual_length = p->iov.size;
        if (p->iov.size % 512 != 0) {
            if (!phone_on(s)) { fprintf(stderr, "testphone: a frame with the hotspot off\n"); }
            else { qemu_send_packet(qemu_get_queue(s->nic), s->out, s->outn); }
            s->outn = 0;
        }
        return;
    }
    if (s->len == 0) { if (s->n == 0) { p->status = USB_RET_NAK; return; } phone_pack(s); }
    k = MIN(p->iov.size, s->len - s->at);
    usb_packet_copy(p, s->ntb + s->at, k);
    s->at += k;
    /* (one that fills its packets is followed by an empty one) */
    if (s->at == s->len && (k % 512 != 0 || k < p->iov.size)) { s->len = s->at = 0; }
}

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
    if (s->apple && request == 0xc000 && length >= 6) { memcpy(data, s->conf.macaddr.a, 6); p->actual_length = 6; return; }
    if (s->apple > 1 && request == 0x4104 && index == 2) { return; }
    if (s->apple && request == 0xc045 && length >= 4) {
        data[0] = data[1] = phone_on(s) ? 4 : 3; data[2] = 3; data[3] = phone_on(s) ? 4 : 0;
        if (s->apple > 1 && !phone_on(s)) { data[0] = 4; }       /* (the first byte says something else) */
        p->actual_length = s->apple > 1 ? 4 : 1;
        return;
    }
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
    if (TESTPHONE(dev)->apple && p->ep->nr == 3) { phone_network(TESTPHONE(dev), p); return; }
    if (p->pid == USB_TOKEN_IN) { p->status = USB_RET_NAK; } else { p->actual_length = p->iov.size; }
}

static void phone_realize(USBDevice *dev, Error **errp)
{
    TestPhone *s = TESTPHONE(dev);
    dev->usb_desc = s->apple ? &apple : &desc;
    usb_desc_init(dev);
    s->since = qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL);
    if (s->apple) {
        s->patient = 1;
        qemu_macaddr_default_if_unset(&s->conf.macaddr);
        s->nic = qemu_new_nic(&phone_net, &s->conf, object_get_typename(OBJECT(s)), s->dev.qdev.id, &s->dev.qdev.mem_reentrancy_guard, s);
        s->in = usb_ep_get(dev, USB_TOKEN_IN, 3);
    }
    s->t = timer_new_ms(QEMU_CLOCK_VIRTUAL, phone_tick, s);
}
static void phone_unrealize(USBDevice *dev) { timer_free(TESTPHONE(dev)->t); if (TESTPHONE(dev)->nic) { qemu_del_nic(TESTPHONE(dev)->nic); } }

static const Property phone_props[] = { DEFINE_PROP_UINT32("leave", TestPhone, leave, 0), DEFINE_PROP_UINT32("patient", TestPhone, patient, 0),
    DEFINE_PROP_UINT32("apple", TestPhone, apple, 0), DEFINE_PROP_UINT32("trust", TestPhone, trust, 3000), DEFINE_NIC_PROPERTIES(TestPhone, conf) };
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
