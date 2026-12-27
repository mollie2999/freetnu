/* usb-testeth: cheap USB Ethernet adapters, as far as the drivers uche and udav see them.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/usb.
 *   chip=0x9200   WCH CH9200 (1a86:e092)
 *   chip=0x9601   Davicom DM9601 (0a46:9601); 0x9620: a DM9620, which frames otherwise until it is told not to
 *   chip=0x9700   CoreChip SR9700 (0fe6:9702): the DM9601's registers, no PHY to talk to
 *   netdev=       -netdev user,id=n -device usb-testeth,chip=0x9200,netdev=n
 *   unplug=MS     the cable is out for the first MS milliseconds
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

#define TYPE_TESTETH "usb-testeth"
OBJECT_DECLARE_SIMPLE_TYPE(TestEth, TESTETH)
struct TestEth {
    USBDevice dev;
    NICState *nic;
    NICConf conf;
    uint32_t chip, unplug;
    int64_t since;
    USBEndpoint *in;
    uint8_t r[256], out[4096], pkt[4096], next[4096];
    uint32_t outn, len, at, nextn;
};
#define WRONG(...) fprintf(stderr, "testeth: ERROR " __VA_ARGS__)

static const USBDescIface iface = { .bInterfaceNumber = 0, .bNumEndpoints = 3, .bInterfaceClass = 0xff, .eps = (USBDescEndpoint[]) {
    { .bEndpointAddress = USB_DIR_IN | 1, .bmAttributes = 2, .wMaxPacketSize = 512 }, { .bEndpointAddress = USB_DIR_OUT | 2, .bmAttributes = 2, .wMaxPacketSize = 512 },
    { .bEndpointAddress = USB_DIR_IN | 3, .bmAttributes = 3, .wMaxPacketSize = 16, .bInterval = 9 } } };
static const USBDescStrings strings = { [1] = "FreeTNU", [2] = "Test Ethernet", [3] = "1" };
static const USBDescDevice device = { .bcdUSB = 0x0200, .bMaxPacketSize0 = 64, .bNumConfigurations = 1,
    .confs = (USBDescConfig[]) { { .bNumInterfaces = 1, .bConfigurationValue = 1, .bmAttributes = 0x80, .bMaxPower = 100, .nif = 1, .ifs = &iface } } };
#define DESC(n, v, p) static const USBDesc n = { .id = { .idVendor = v, .idProduct = p, .bcdDevice = 0x100, .iManufacturer = 1, .iProduct = 2, .iSerialNumber = 3 }, .full = &device, .high = &device, .str = strings }
DESC(ch9200, 0x1a86, 0xe092); DESC(dm9601, 0x0a46, 0x9601); DESC(dm9620, 0x0a46, 0x9620); DESC(sr9700, 0x0fe6, 0x9702);

static bool eth_link(TestEth *s) { return qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) - s->since >= s->unplug; }
static uint16_t phy(TestEth *s, int reg)
{
    switch (reg) {
    case 0: return 0x3100; case 1: return eth_link(s) ? 0x782d : 0x7809; case 2: return 0x0181; case 3: return 0xb8a0;
    case 4: return 0x01e1; case 5: return eth_link(s) ? 0x45e1 : 0; case 6: return 1;
    }
    return 0;
}
static ssize_t eth_receive(NetClientState *nc, const uint8_t *b, size_t size)
{
    TestEth *s = qemu_get_nic_opaque(nc);
    size_t l = MAX(size, 60);
    uint8_t *o = s->next;
    if (!s->dev.attached || !eth_link(s) || size > 1514) { return size; }
    if (s->chip == 0x9200 ? !(s->r[64] & 2) : !(s->r[5] & 1)) { return size; }
    if (s->nextn) { return 0; }
    if (s->chip == 0x9200) {                /* the frame, then 64 bytes; its length 16 from the end */
        memcpy(o, b, size); memset(o + size, 0, l - size + 64);
        stw_le_p(o + l + 48, l); s->nextn = l + 64;
    } else {                                /* status, length with the CRC, the frame, the CRC */
        o[0] = b[0] & 1 ? 0x40 : 0; stw_le_p(o + 1, l + 4);
        memcpy(o + 3, b, size); memset(o + 3 + size, 0, l - size + 4); s->nextn = l + 7;
        if (s->chip == 0x9620 && (s->r[0x29] & 0x80)) { memmove(o + 1, o, s->nextn); o[0] = 1; s->nextn++; }
    }
    usb_wakeup(s->in, 0);
    return size;
}
static NetClientInfo eth_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = eth_receive };

static void eth_data(USBDevice *dev, USBPacket *p)
{
    TestEth *s = TESTETH(dev);
    uint32_t k;
    if (p->pid == USB_TOKEN_OUT && p->ep->nr == 2) {
        k = MIN(p->iov.size, sizeof(s->out) - s->outn);
        usb_packet_copy(p, s->out + s->outn, k);
        s->outn += k; p->actual_length = p->iov.size;
        if (p->iov.size % 512 == 0 && p->iov.size) { return; }
        uint32_t head = s->chip == 0x9200 ? 64 : 2, len = lduw_le_p(s->out);
        if (s->chip == 0x9200 && (len != s->outn || len != lduw_le_p(s->out + 48) || s->out[3] != 0x80 || s->out[51] != 0x80)) { WRONG("%u bytes announced as %u and %u\n", s->outn, len, lduw_le_p(s->out + 48)); }
        else if (s->chip != 0x9200 && len + 2 != s->outn && len + 3 != s->outn) { WRONG("%u bytes announced as %u\n", s->outn, len); }
        else if (s->outn > head) {
            len = s->chip == 0x9200 ? len - 64 : len;
            memset(s->out + s->outn, 0, 64);
            if (eth_link(s)) { qemu_send_packet(qemu_get_queue(s->nic), s->out + head, MAX(len, 60)); }
        }
        s->outn = 0;
        return;
    }
    if (p->pid != USB_TOKEN_IN || p->ep->nr != 1) { p->status = USB_RET_NAK; return; }
    if (!s->len) {
        if (!s->nextn) { p->status = USB_RET_NAK; return; }
        memcpy(s->pkt, s->next, s->nextn); s->len = s->nextn; s->nextn = s->at = 0;
        qemu_flush_queued_packets(qemu_get_queue(s->nic));
    }
    k = MIN(p->iov.size, s->len - s->at);
    usb_packet_copy(p, s->pkt + s->at, k); s->at += k;
    if (s->at == s->len && (k % 512 != 0 || k < p->iov.size)) { s->len = s->at = 0; }
}
static void eth_control(USBDevice *dev, USBPacket *p, int request, int value, int index, int length, uint8_t *data)
{
    TestEth *s = TESTETH(dev);
    if (usb_desc_handle_control(dev, p, request, value, index, length, data) >= 0) { return; }
    index &= 0xff;
    if (s->chip == 0x9200) {
        if (length == 2 && request == 0xc30e) { stw_le_p(data, index < 64 ? phy(s, index / 2) : lduw_le_p(s->r + index)); p->actual_length = 2; return; }
        if (length == 2 && request == 0x430f) { if (index >= 64) { memcpy(s->r + index, data, 2); } return; }
    } else if (request == 0xc000 && index + length <= 256) {
        s->r[1] = eth_link(s) ? 0x40 : 0; s->r[0x2c] = s->chip == 0x9620;
        memcpy(data, s->r + index, length); p->actual_length = length; return;
    } else if ((request == 0x4001 && index + length <= 256) || request == 0x4003) {
        if (request == 0x4003) { s->r[index] = value; } else { memcpy(s->r + index, data, length); }
        s->r[0] &= ~1;
        if (s->r[0x0b] & 4) {               /* read a register of the PHY, or a word of the EEPROM */
            stw_le_p(s->r + 0x0d, s->chip == 0x9700 ? 0xffff : phy(s, s->r[0x0c] & 0x1f)); s->r[0x0b] &= ~5;
        }
        s->r[0x0b] &= ~3;
        return;
    }
    WRONG("request %04x value %x index %x length %d\n", request, value, index, length);
    p->status = USB_RET_STALL;
}
static void eth_realize(USBDevice *dev, Error **errp)
{
    TestEth *s = TESTETH(dev);
    dev->usb_desc = s->chip == 0x9200 ? &ch9200 : s->chip == 0x9620 ? &dm9620 : s->chip == 0x9700 ? &sr9700 : &dm9601;
    usb_desc_init(dev);
    s->since = qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    for (int i = 0; i < 6; i++) { s->r[0x10 + i] = s->conf.macaddr.a[i]; }
    if (s->chip == 0x9200) { for (int i = 0; i < 6; i++) { s->r[74 + i] = s->conf.macaddr.a[5 - i]; } }
    s->r[0x29] = 0x80;
    s->nic = qemu_new_nic(&eth_net, &s->conf, object_get_typename(OBJECT(s)), s->dev.qdev.id, &s->dev.qdev.mem_reentrancy_guard, s);
    s->in = usb_ep_get(dev, USB_TOKEN_IN, 1);
}
static void eth_unrealize(USBDevice *dev) { if (TESTETH(dev)->nic) { qemu_del_nic(TESTETH(dev)->nic); } }
static const Property eth_props[] = { DEFINE_PROP_UINT32("chip", TestEth, chip, 0x9200), DEFINE_PROP_UINT32("unplug", TestEth, unplug, 0), DEFINE_NIC_PROPERTIES(TestEth, conf) };
static void eth_class_init(ObjectClass *klass, const void *data)
{
    USBDeviceClass *uc = USB_DEVICE_CLASS(klass);
    uc->product_desc = "Test Ethernet"; uc->realize = eth_realize; uc->unrealize = eth_unrealize;
    uc->handle_attach = usb_desc_attach; uc->handle_control = eth_control; uc->handle_data = eth_data;
    device_class_set_props(DEVICE_CLASS(klass), eth_props);
}
static const TypeInfo eth_info = { .name = TYPE_TESTETH, .parent = TYPE_USB_DEVICE, .instance_size = sizeof(TestEth), .class_init = eth_class_init };
static void eth_register(void) { type_register_static(&eth_info); }
type_init(eth_register)
