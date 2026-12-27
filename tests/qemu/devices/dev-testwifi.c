/* testwifi: a PCI card with the number of a wireless card and nothing behind its registers.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. It does not make a driver work: it
 * shows that one that finds a dead or mad card gives up, and does not take the computer with it.
 *   vendor=, device=, revision=   its number
 *   mode=0  registers are memory   1  all read as ones   2  as zero   3  as noise
 *   irqs=N  interrupts it sends by itself, one a millisecond, once its driver has asked for them
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/msi.h"
#include "hw/pci/pcie.h"
#include "hw/core/qdev-properties.h"
#include "qom/object.h"

#define TYPE_TESTWIFI "testwifi"
OBJECT_DECLARE_SIMPLE_TYPE(TestWifi, TESTWIFI)
#define SIZE (2 << 20)
struct TestWifi {
    PCIDevice dev;
    MemoryRegion bar[2];
    QEMUTimer *t;
    uint8_t *mem;
    uint16_t vendor, device;
    uint8_t revision;
    uint32_t mode, irqs, noise, reads, writes;
};

static uint64_t wifi_read(void *o, hwaddr at, unsigned size)
{
    TestWifi *s = o;
    uint64_t v = 0;
    s->reads++;
    switch (s->mode) {
    case 0: memcpy(&v, s->mem + at, size); return v;
    case 1: return ~0ull;
    case 2: return 0;
    default: s->noise = s->noise * 1103515245 + 12345; return (s->noise >> 8) ^ ((uint64_t)s->noise << 17);
    }
}
static void wifi_write(void *o, hwaddr at, uint64_t v, unsigned size)
{
    TestWifi *s = o;
    s->writes++;
    memcpy(s->mem + at, &v, size);
}
static const MemoryRegionOps wifi_ops = { .read = wifi_read, .write = wifi_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { .min_access_size = 1, .max_access_size = 8 }, .impl = { .min_access_size = 1, .max_access_size = 8 } };

static void wifi_tick(void *o)
{
    TestWifi *s = o;
    if (s->irqs && msi_enabled(&s->dev)) { s->irqs--; msi_notify(&s->dev, 0); }
    if (s->irqs) { timer_mod(s->t, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1); }
}

static void wifi_realize(PCIDevice *dev, Error **errp)
{
    TestWifi *s = TESTWIFI(dev);
    uint8_t *c = dev->config;
    pci_set_word(c + PCI_VENDOR_ID, s->vendor); pci_set_word(c + PCI_DEVICE_ID, s->device); pci_set_byte(c + PCI_REVISION_ID, s->revision);
    pci_set_word(c + PCI_SUBSYSTEM_VENDOR_ID, 0x1a3b); pci_set_word(c + PCI_SUBSYSTEM_ID, 0x2130);
    pci_set_byte(c + PCI_INTERRUPT_PIN, 1);
    s->mem = g_malloc0(SIZE + 8); s->noise = s->device;
    for (int i = 0; i < 2; i++) {
        memory_region_init_io(&s->bar[i], OBJECT(s), &wifi_ops, s, "testwifi", SIZE);
        pci_register_bar(dev, i * 2, PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar[i]);
    }
    if (pci_pm_init(dev, 0x40, errp) < 0 || msi_init(dev, 0x50, 1, true, false, errp) < 0 || pcie_endpoint_cap_init(dev, 0x70) < 0) { return; }
    s->t = timer_new_ms(QEMU_CLOCK_VIRTUAL, wifi_tick, s);
    if (s->irqs) { timer_mod(s->t, 1000); }
}
static void wifi_exit(PCIDevice *dev)
{
    TestWifi *s = TESTWIFI(dev);
    timer_free(s->t); msi_uninit(dev); pcie_cap_exit(dev); g_free(s->mem);
}
static const Property wifi_props[] = {
    DEFINE_PROP_UINT16("vendor", TestWifi, vendor, 0x168c), DEFINE_PROP_UINT16("device", TestWifi, device, 0x0034), DEFINE_PROP_UINT8("revision", TestWifi, revision, 1),
    DEFINE_PROP_UINT32("mode", TestWifi, mode, 0), DEFINE_PROP_UINT32("irqs", TestWifi, irqs, 0) };
static void wifi_class_init(ObjectClass *klass, const void *data)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(klass);
    k->realize = wifi_realize; k->exit = wifi_exit; k->class_id = PCI_CLASS_NETWORK_OTHER; k->vendor_id = 0x168c; k->device_id = 0x34;
    device_class_set_props(DEVICE_CLASS(klass), wifi_props);
}
static const TypeInfo wifi_info = { .name = TYPE_TESTWIFI, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(TestWifi), .class_init = wifi_class_init,
    .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } };
static void wifi_register(void) { type_register_static(&wifi_info); }
type_init(wifi_register)
