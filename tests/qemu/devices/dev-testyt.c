/* testyt: Motorcomm's YT6801 (1f0a:6801), a gigabit Ethernet card, as far as the driver dwqe sees it.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. There are the registers of the chip's own
 * (reset, fuses with the address, the switches that keep interrupts in), the MAC behind them with one transmit and one
 * receive ring, and a PHY that has always finished negotiating.
 *   netdev=   -netdev user,id=n -device testyt,netdev=n
 *   msi=0     no message ever arrives
 *   nomac=1   the fuses hold no address
 *   hang=N    after N frames sent, the transmitter stops until the next reset
 *   log=1     what the driver writes, on stderr; what it does wrong is always told, as "yt: ERROR"
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/main-loop.h"
#include "qemu/bswap.h"
#include "qemu/host-utils.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/msi.h"
#include "hw/pci/pcie.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "net/checksum.h"
#include "qom/object.h"

#define TYPE_TESTYT "testyt"
OBJECT_DECLARE_SIMPLE_TYPE(Yt, TESTYT)
#define BAR 0x8000
#define G(r) (0x2000 + (r))              /* the MAC */
#define CH(r) G(0x1100 + (r))            /* its only DMA channel */
enum { CONF = 0, FILTER = 8, HASH0 = 0x10, HASH1 = 0x14, VLAN_INCL = 0x60, VERSION = 0x110, FEATURE = 0x11c, MDIO_A = 0x200, MDIO_D = 0x204, ADDR_HI = 0x300, ADDR_LO = 0x304, TXQ = 0xd00, RXQ = 0xd30, DMA_MODE = 0x1000 };
enum { TX_CTL = 4, RX_CTL = 8, TX_HI = 0x10, TX_LO = 0x14, RX_HI = 0x18, RX_LO = 0x1c, TX_END = 0x20, RX_END = 0x28, TX_LEN = 0x2c, RX_LEN = 0x30, IE = 0x34, ST = 0x60 };
#define OWN (1u << 31)

struct Yt {
    PCIDevice dev;
    MemoryRegion bar;
    NICState *nic;
    NICConf conf;
    uint32_t msi, nomac, hang, log;
    uint32_t reg[BAR / 4];
    uint32_t tx, rx, sent;
    uint8_t frame[65536];
    int len;
    uint16_t vlan;
    bool vlan_ok, stuck, up;
    QEMUTimer *wake;
    QEMUBH *bh;
};
#define R(s, r) ((s)->reg[(r) / 4])
#define LOG(s, ...) do { if ((s)->log) { fprintf(stderr, "yt: " __VA_ARGS__); } } while (0)
#define WRONG(...) fprintf(stderr, "yt: ERROR " __VA_ARGS__)

static void yt_irq(Yt *s)
{
    uint32_t st = R(s, CH(ST)), en = R(s, CH(IE));
    bool on = (st & en & 0x41) && (en & (1 << 15));
    if (on && !(R(s, 0x1010) & 1)) { static bool said; if (!said) { said = true; WRONG("an interrupt while 'wake on LAN' keeps it in\n"); } on = false; }
    if (msi_enabled(&s->dev)) { if (on && s->msi) { msi_notify(&s->dev, 0); } }
    else { pci_set_irq(&s->dev, on); }
}
static void mac_reset(Yt *s)
{
    memset(&s->reg[G(0) / 4], 0, 0x2000);
    R(s, G(VERSION)) = 0x1052;
    R(s, G(FEATURE)) = (1 << 14) | (1 << 16) | (1 << 27) | 1;                            /* checksums, VLAN tags */
    R(s, G(FEATURE + 4)) = 7 | 7 << 6 | 1 << 14;                                        /* 16 KiB each way, 40 bits */
    s->tx = s->rx = s->sent = 0; s->len = 0; s->vlan_ok = s->stuck = false;
}
static uint64_t ring(Yt *s, int hi, int lo) { return (uint64_t)R(s, CH(hi)) << 32 | R(s, CH(lo)); }

/* The transmitter: descriptors from s->tx to the tail. */
static void yt_send(void *opaque)
{
    Yt *s = opaque;
    uint32_t d[4], n = R(s, CH(TX_LEN)) + 1;
    uint64_t base = ring(s, TX_HI, TX_LO);
    bool done = false;
    if (!(R(s, CH(TX_CTL)) & 1) || !(R(s, G(CONF)) & 2) || s->stuck || !base) { return; }
    if (((R(s, G(TXQ)) >> 2) & 3) != 2) { WRONG("sending with the queue off\n"); return; }
    for (int i = 0; i < n && base + 16ull * s->tx != ((uint64_t)R(s, CH(TX_HI)) << 32 | R(s, CH(TX_END))); i++) {
        dma_addr_t at = base + 16ull * s->tx;
        pci_dma_read(&s->dev, at, d, 16);
        for (int j = 0; j < 4; j++) { d[j] = le32_to_cpu(d[j]); }
        if (!(d[3] & OWN)) { WRONG("descriptor %u handed over without OWN (%08x)\n", s->tx, d[3]); break; }
        if (d[3] & (1 << 30)) { s->vlan = d[3]; s->vlan_ok = d[3] & (1 << 16); }       /* a context descriptor */
        else {
            uint32_t l = d[2] & 0x3fff;
            if (d[3] & (1 << 29)) { s->len = 0; }
            if (s->len + l > sizeof(s->frame)) { WRONG("a frame that never ends\n"); s->len = 0; l = 0; }
            pci_dma_read(&s->dev, (uint64_t)d[1] << 32 | d[0], s->frame + s->len, l); s->len += l;
            if (d[3] & (1 << 28)) {
                if (s->len != (d[3] & 0x7fff)) { WRONG("frame of %d bytes announced as %u\n", s->len, d[3] & 0x7fff); }
                if ((d[3] >> 16) & 3) { net_checksum_calculate(s->frame, s->len, ((d[3] >> 16) & 3) == 1 ? CSUM_IP : CSUM_ALL); }
                if (s->len < 60) { memset(s->frame + s->len, 0, 60 - s->len); s->len = 60; }
                qemu_send_packet(qemu_get_queue(s->nic), s->frame, s->len);
                s->len = 0; s->sent++;
                if (s->hang && s->sent >= s->hang) { s->stuck = true; s->hang = 0; LOG(s, "stuck\n"); }
            }
        }
        d[3] &= ~OWN; d[3] = cpu_to_le32(d[3] & ~(1u << 15));
        pci_dma_write(&s->dev, at + 12, &d[3], 4);
        s->tx = (s->tx + 1) % n; done = true;
        if (s->stuck) { break; }
    }
    if (done) { R(s, CH(ST)) |= 1 | 1 << 15; yt_irq(s); }
}
static bool wanted(Yt *s, const uint8_t *b)
{
    uint32_t f = R(s, G(FILTER));
    uint8_t me[6];
    if (f & 1) { return true; }
    if (!memcmp(b, "\xff\xff\xff\xff\xff\xff", 6)) { return !(f & (1 << 5)); }
    if (b[0] & 1) {
        uint32_t h = revbit32(~net_crc32_le(b, 6)) >> 26;
        return (f & (1 << 4)) || ((f & 4) && (R(s, G(h & 32 ? HASH1 : HASH0)) >> (h & 31) & 1));
    }
    stl_le_p(me, R(s, G(ADDR_LO))); stw_le_p(me + 4, R(s, G(ADDR_HI)));
    return !memcmp(me, b, 6);
}
static ssize_t yt_receive(NetClientState *nc, const uint8_t *b, size_t len)
{
    Yt *s = qemu_get_nic_opaque(nc);
    uint32_t d[4], n = R(s, CH(RX_LEN)) + 1, room = 0;
    uint64_t base = ring(s, RX_HI, RX_LO);
    uint8_t buf[2048];
    if (!(R(s, CH(RX_CTL)) & 1) || !(R(s, G(CONF)) & 1) || (R(s, G(0xa0)) & 3) != 2 || !base) { return len; }
    if (!wanted(s, b)) { return len; }
    room = MIN((R(s, CH(RX_CTL)) >> 1) & 0x3fff ? : 2048, sizeof(buf));
    if (len + 4 > room) { LOG(s, "%zu bytes: too long\n", len); return len; }
    if (s->rx == ((R(s, CH(RX_END)) - R(s, CH(RX_LO))) / 16) % n) { R(s, CH(ST)) |= 1 << 7; return 0; }
    dma_addr_t at = base + 16ull * s->rx;
    pci_dma_read(&s->dev, at, d, 16);
    for (int j = 0; j < 4; j++) { d[j] = le32_to_cpu(d[j]); }
    if (!(d[3] & OWN) || !(d[3] & (1 << 24))) { WRONG("receive descriptor %u not ours: %08x\n", s->rx, d[3]); return len; }
    memcpy(buf, b, len);
    size_t l = MAX(len, 60);
    memset(buf + len, 0, l + 4 - len);
    pci_dma_write(&s->dev, (uint64_t)d[1] << 32 | d[0], buf, l + 4);
    uint32_t type = 0;
    if (lduw_be_p(b + 12) == 0x0800) { type = 1 << 4; if (b[23] == 6) { type |= 2; } else if (b[23] == 17) { type |= 1; } }
    else if (lduw_be_p(b + 12) == 0x86dd) { type = 1 << 5; if (b[20] == 6) { type |= 2; } else if (b[20] == 17) { type |= 1; } }
    d[0] = 0; d[1] = cpu_to_le32(type); d[2] = 0; d[3] = cpu_to_le32(3u << 28 | (l + 4));
    pci_dma_write(&s->dev, at, d, 16);
    s->rx = (s->rx + 1) % n;
    R(s, CH(ST)) |= 1 << 6 | 1 << 15; yt_irq(s);
    return len;
}
static bool yt_can(NetClientState *nc)
{
    Yt *s = qemu_get_nic_opaque(nc);
    uint32_t n = R(s, CH(RX_LEN)) + 1;
    return !(R(s, CH(RX_CTL)) & 1) || s->rx != ((R(s, CH(RX_END)) - R(s, CH(RX_LO))) / 16) % n;
}
static NetClientInfo yt_net = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .receive = yt_receive, .can_receive = yt_can };

static uint16_t phy(Yt *s, int reg)
{
    switch (reg) {
    case 0: return 0x1140;          /* negotiates, gigabit, full duplex */
    case 1: return 0x796d;          /* done, link up, more in register 15 */
    case 2: return 0x4f51; case 3: return 0xe91b;
    case 4: return 0x01e1; case 5: return 0xc1e1; case 6: return 0xf;
    case 9: return 0x0200; case 10: return 0x3800; case 15: return 0x2000;
    }
    return 0;
}
static uint8_t fuse(Yt *s, int at)
{
    const uint8_t *m = s->conf.macaddr.a;
    uint8_t e[] = { 0x08, 0x10, 1, 2, 3, 4,                                     /* some other register comes first */
                    0x20, 0x15, m[5], m[4], m[3], m[2], 0x24, 0x15, m[1], m[0], 0, 0 };
    if (s->nomac) { return 0; }
    return at >= 18 && at < 18 + sizeof(e) ? e[at - 18] : 0;
}
static uint64_t yt_read(void *opaque, hwaddr a, unsigned size) { Yt *s = opaque; return R(s, a & ~3); }
static void yt_write(void *opaque, hwaddr a, uint64_t v, unsigned size)
{
    Yt *s = opaque;
    if (size != 4 || (a & 3)) { WRONG("write of %u bytes at %x\n", size, (int)a); return; }
    LOG(s, "[%04x] = %08x\n", (int)a, (int)v);
    if (a >= 0x2000 && !(R(s, 0x152c) & OWN)) { WRONG("write to the MAC in reset\n"); return; }
    switch (a) {
    case 0x152c:
        if (!(v & OWN)) { memset(s->reg, 0, sizeof(s->reg)); mac_reset(s); }
        R(s, a) = v; s->up = false; timer_mod(s->wake, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 2); return;
    case 0x1500:
        R(s, a) = v;
        if (v & 4) { R(s, 0x1504) = 2 | (s->up ? (uint32_t)fuse(s, (v >> 8) & 0xff) << 24 : 0); }
        return;
    case G(DMA_MODE): if (v & 1) { mac_reset(s); return; } break;
    case G(MDIO_A):
        R(s, a) = v & ~1u;
        if (!(R(s, 0x1004) & 1)) { WRONG("MDIO while the PHY is in reset\n"); }
        if (((v >> 8) & 0xf) != 2) { WRONG("MDIO clock %d\n", (int)(v >> 8) & 0xf); }
        if (((v >> 2) & 3) == 3) { int p = (v >> 21) & 31; R(s, G(MDIO_D)) = p == 0 ? phy(s, (v >> 16) & 31) : 0xffff; }
        return;
    case G(TXQ): R(s, a) = v & ~1u; return;                          /* flushed at once */
    case G(0xb0): R(s, a) &= ~v; return;
    case CH(ST): R(s, a) &= ~v; yt_irq(s); return;
    case CH(IE): R(s, a) = v; yt_irq(s); return;
    case CH(TX_LO): R(s, a) = v; s->tx = 0; return;
    case CH(RX_LO): R(s, a) = v; s->rx = 0; return;
    case CH(TX_CTL): R(s, a) = v; qemu_bh_schedule(s->bh); return;
    case CH(TX_END): R(s, a) = v; qemu_bh_schedule(s->bh); return;
    case CH(RX_END): R(s, a) = v; qemu_flush_queued_packets(qemu_get_queue(s->nic)); return;
    case G(VERSION): case G(FEATURE): case G(FEATURE + 4): return;
    }
    R(s, a) = v;
}
static const MemoryRegionOps yt_ops = { .read = yt_read, .write = yt_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 1, .max_access_size = 4 } };
static void yt_wake(void *opaque) { ((Yt *)opaque)->up = true; }
static void yt_reset(DeviceState *d)
{
    Yt *s = TESTYT(d);
    memset(s->reg, 0, sizeof(s->reg)); mac_reset(s); s->up = false;
    R(s, 0x152c) = OWN; R(s, 0x1100) = 0xffffffff;
}
static void yt_realize(PCIDevice *dev, Error **errp)
{
    Yt *s = TESTYT(dev);
    dev->config[PCI_INTERRUPT_PIN] = 1;
    memory_region_init_io(&s->bar, OBJECT(s), &yt_ops, s, "testyt", BAR);
    pci_register_bar(dev, 0, PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar);
    if (msi_init(dev, 0x50, 1, true, false, errp)) { return; }
    pcie_endpoint_cap_init(dev, 0x70);
    s->wake = timer_new_ms(QEMU_CLOCK_VIRTUAL, yt_wake, s); s->bh = qemu_bh_new(yt_send, s);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    s->nic = qemu_new_nic(&yt_net, &s->conf, object_get_typename(OBJECT(dev)), dev->qdev.id, &dev->qdev.mem_reentrancy_guard, s);
    qemu_format_nic_info_str(qemu_get_queue(s->nic), s->conf.macaddr.a);
}
static const Property yt_props[] = {
    DEFINE_NIC_PROPERTIES(Yt, conf), DEFINE_PROP_UINT32("msi", Yt, msi, 1), DEFINE_PROP_UINT32("nomac", Yt, nomac, 0),
    DEFINE_PROP_UINT32("hang", Yt, hang, 0), DEFINE_PROP_UINT32("log", Yt, log, 0),
};
static void yt_class(ObjectClass *c, const void *d)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = yt_realize; k->vendor_id = 0x1f0a; k->device_id = 0x6801; k->revision = 1; k->class_id = PCI_CLASS_NETWORK_ETHERNET;
    device_class_set_props(DEVICE_CLASS(c), yt_props); device_class_set_legacy_reset(DEVICE_CLASS(c), yt_reset);
}
static const TypeInfo yt_info = { .name = TYPE_TESTYT, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Yt), .class_init = yt_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void yt_register(void) { type_register_static(&yt_info); }
type_init(yt_register)
