/* testgve: Google's virtual network card (1ae0:0042) as far as the driver gve sees it; and testid: a card that has the
 * number of any other, and is dead.
 *
 * Not part of QEMU; built like dev-testcam.c (docs/testing.md), in hw/misc. testgve has the registers, the queue of
 * commands, page lists, two queues each way in the first of the card's formats (GQI, registered pages), its MSI-X with
 * their doorbells and the counters of what has been sent.
 *   netdev=      -netdev user,id=n -device testgve,netdev=n
 *   log=1        what the driver says, on stderr; what it does wrong is always told, as "gve: ERROR"
 *   lose=N       every Nth interrupt does not arrive
 * testid: vendor= device= class=, fill= (what every register reads as: 0 or 0xffffffff), and log=1 for what is written.
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/bswap.h"
#include "qemu/main-loop.h"
#include "hw/pci/pci_device.h"
#include "hw/pci/msix.h"
#include "hw/pci/pcie.h"
#include "hw/core/qdev-properties.h"
#include "net/net.h"
#include "net/checksum.h"
#include "qom/object.h"

#define TYPE_TESTGVE "testgve"
OBJECT_DECLARE_SIMPLE_TYPE(Gve, TESTGVE)
#define NQ 2
#define NTFY (2 * NQ)
#define RING 512
#define DB_Q 64                 /* the doorbells of queues begin here, those of interrupts at 0 */
#define ERR(...) do { fprintf(stderr, "gve: ERROR: " __VA_ARGS__); fputc('\n', stderr); } while (0)
#define LOG(s, ...) do { if ((s)->log) { fprintf(stderr, "gve: " __VA_ARGS__); fputc('\n', stderr); } } while (0)

typedef struct { bool on; uint32_t qpl, ntfy, done, posted; uint64_t ring, data; int size, buf, seq; } Queue;
typedef struct { bool on; int n; uint64_t page[RING]; } Qpl;

struct Gve {
    PCIDevice dev;
    MemoryRegion regs, dbs, mbar;
    NICState *nic;
    NICConf conf;
    uint32_t log, lose, count, sent, got;
    uint32_t status, pfn, events;
    uint64_t counters, irqs;
    bool res, masked[NTFY + 1], pending[NTFY + 1];
    Queue tx[NQ], rx[NQ];
    Qpl qpl[2 * NQ];
    QEMUBH *bh;
};

static void rd(Gve *s, uint64_t a, void *p, int n) { if (pci_dma_read(&s->dev, a, p, n)) { ERR("reads %d bytes at %" PRIx64, n, a); } }
static void wr(Gve *s, uint64_t a, const void *p, int n) { if (pci_dma_write(&s->dev, a, p, n)) { ERR("writes %d bytes at %" PRIx64, n, a); } }
static void wr32(Gve *s, uint64_t a, uint32_t v) { v = cpu_to_be32(v); wr(s, a, &v, 4); }
static uint32_t b32(const uint8_t *p) { return ldl_be_p(p); }
static uint64_t b64(const uint8_t *p) { return ldq_be_p(p); }

static void event(Gve *s, int n)
{
    if (s->masked[n]) { s->pending[n] = true; return; }
    if (s->lose && ++s->count % s->lose == 0) { return; }
    if (msix_enabled(&s->dev)) { msix_notify(&s->dev, n); }
}

/* n bytes at an offset of a page list */
static void copy(Gve *s, uint32_t id, uint64_t at, uint8_t *b, int n, bool out)
{
    Qpl *q = id < 2 * NQ ? &s->qpl[id] : NULL;
    if (!q || !q->on) { ERR("page list %u is not registered", id); memset(b, 0, out ? n : 0); return; }
    while (n > 0) {
        int m = MIN(n, 4096 - (int)(at & 4095));
        if (at / 4096 >= q->n) { ERR("offset %" PRIx64 " is outside of list %u", at, id); return; }
        if (out) { rd(s, q->page[at / 4096] + (at & 4095), b, m); } else { wr(s, q->page[at / 4096] + (at & 4095), b, m); }
        b += m; at += m; n -= m;
    }
}

static void send_all(Gve *s, int i)
{
    Queue *q = &s->tx[i];
    uint32_t was = q->done;
    if (q->posted - q->done > q->size) { ERR("tx %d: %u posted, %u done", i, q->posted, q->done); return; }
    while (q->done != q->posted) {
        uint8_t d[16], pkt[65536];
        rd(s, q->ring + (q->done % q->size) * 16, d, 16);
        int type = d[0] >> 4, flags = d[0] & 15, cnt = d[3], len = lduw_be_p(d + 4), n = lduw_be_p(d + 6), at = 0;
        if (type == 1) { ERR("tx %d: a TSO packet: nobody has said it can", i); }
        else if (type != 0) { ERR("tx %d: a packet begins with type %d", i, type); q->done++; continue; }
        if (cnt < 1 || cnt > q->posted - q->done) { ERR("tx %d: %d descriptors, %u are there", i, cnt, q->posted - q->done); q->done = q->posted; break; }
        copy(s, q->qpl, b64(d + 8), pkt, n, true); at = n;
        for (int k = 1; k < cnt; k++) {
            uint8_t e[16];
            rd(s, q->ring + ((q->done + k) % q->size) * 16, e, 16);
            if (e[0] >> 4 == 3) { continue; }
            if (e[0] >> 4 != 2) { ERR("tx %d: descriptor %d of a packet has type %d", i, k, e[0] >> 4); }
            n = lduw_be_p(e + 6);
            if (at + n > sizeof(pkt)) { ERR("tx %d: too long", i); break; }
            copy(s, q->qpl, b64(e + 8), pkt + at, n, true); at += n;
        }
        if (at != len) { ERR("tx %d: %d bytes, and it said %d", i, at, len); }
        if (flags & 1) { net_checksum_calculate(pkt, at, CSUM_ALL); }
        q->done += cnt; s->sent++;
        if (at < 14) { ERR("tx %d: a packet of %d bytes", i, at); continue; }
        if (at < 60) { memset(pkt + at, 0, 60 - at); at = 60; }
        qemu_send_packet(qemu_get_queue(s->nic), pkt, at);
    }
    if (q->done != was) { wr32(s, s->counters + 4 * i, q->done); event(s, q->ntfy); }
}

static ssize_t receive(NetClientState *nc, const uint8_t *b, size_t len)
{
    Gve *s = qemu_get_nic_opaque(nc);
    uint8_t pkt[2 + 65536];
    int i = len > 40 ? (b[34] ^ b[35] ^ b[36] ^ b[37]) & 1 : 0, at = 0, all = len + 2;
    if (!s->rx[i].on) { i = 0; }
    Queue *q = &s->rx[i];
    if (!q->on || len > 65000) { return len; }
    memset(pkt, 0, 2); memcpy(pkt + 2, b, len);
    if ((int)(q->posted - q->done) * q->buf < all) { LOG(s, "rx %d: no room (%u)", i, q->posted - q->done); return len; }
    while (at < all) {
        uint64_t slot; uint8_t d[64] = { 0 };
        int n = MIN(all - at, q->buf), k = q->done % q->size;
        uint16_t f = q->seq;
        rd(s, q->data + 8 * k, &slot, 8);
        copy(s, q->qpl, be64_to_cpu(slot), pkt + at, n, false);
        at += n;
        if (at < all) { f |= 1 << 13; }
        if (len > 34 && b[12] == 8 && b[13] == 0) { f |= 1 << 7 | (b[23] == 6 ? 1 << 9 : b[23] == 17 ? 1 << 10 : 0); }
        stl_be_p(d + 48, 0x1234 + i); stw_be_p(d + 60, n); stw_be_p(d + 62, f);
        wr(s, q->ring + 64 * k, d, 62);
        smp_wmb();
        wr(s, q->ring + 64 * k + 62, d + 62, 2);
        q->done++; q->seq = q->seq == 7 ? 1 : q->seq + 1;
    }
    s->got++;
    event(s, q->ntfy);
    return len;
}

static bool can_receive(NetClientState *nc)
{
    Gve *s = qemu_get_nic_opaque(nc);
    return s->rx[0].on && s->rx[0].posted - s->rx[0].done > 40 && (!s->rx[1].on || s->rx[1].posted - s->rx[1].done > 40);
}

static uint32_t command(Gve *s, const uint8_t *c)
{
    const uint8_t *p = c + 8;
    uint32_t op = b32(c), id = b32(p);
    uint8_t d[64] = { 0 };
    LOG(s, "command %x", op);
    switch (op) {
    case 1:                     /* what are you */
        if (b32(p + 8) != 1 || b32(p + 12) < 52) { ERR("describe: version %u, room for %u", b32(p + 8), b32(p + 12)); return 0xfffffff7; }
        stq_be_p(d, 4096); stw_be_p(d + 10, RING); stw_be_p(d + 12, RING); stw_be_p(d + 14, NQ); stw_be_p(d + 16, 1500); stw_be_p(d + 18, NTFY);
        stw_be_p(d + 22, RING); memcpy(d + 24, s->conf.macaddr.a, 6); stw_be_p(d + 30, 1); stw_be_p(d + 32, 52);
        stw_be_p(d + 40, 3); stw_be_p(d + 42, 4);
        wr(s, b64(p), d, 52);
        return 1;
    case 2:                     /* where counters and doorbells are told */
        s->counters = b64(p); s->irqs = b64(p + 8);
        if (b32(p + 20) < NTFY) { ERR("%u doorbells of interrupts", b32(p + 20)); }
        if (p[32] != 2) { ERR("the format of the queues is %d", p[32]); }
        for (int i = 0; i < b32(p + 20) && i <= NTFY; i++) { wr32(s, s->irqs + i * b32(p + 24), i); }
        s->res = true;
        return 1;
    case 3: {                   /* a page list */
        uint32_t n = b32(p + 4);
        if (id >= 2 * NQ || n > RING || b64(p + 16) != 4096 || s->qpl[id].on) { ERR("page list %u of %u pages of %" PRIu64, id, n, b64(p + 16)); return 0xfffffff7; }
        rd(s, b64(p + 8), s->qpl[id].page, 8 * n);
        for (int i = 0; i < n; i++) { s->qpl[id].page[i] = be64_to_cpu(s->qpl[id].page[i]); if (s->qpl[id].page[i] & 4095) { ERR("list %u: page %d is at %" PRIx64, id, i, s->qpl[id].page[i]); } }
        s->qpl[id].n = n; s->qpl[id].on = true;
        return 1; }
    case 4:
        if (id >= 2 * NQ || !s->qpl[id].on) { ERR("list %u is given back, and is not there", id); return 0xfffffff8; }
        s->qpl[id].on = false;
        return 1;
    case 5: case 6: {
        bool rx = op == 6;
        if (id >= NQ || !s->res) { ERR("queue %u", id); return 0xfffffff7; }
        Queue *q = rx ? &s->rx[id] : &s->tx[id];
        if (q->on) { ERR("%cx %u is there already", rx ? 'r' : 't', id); }
        *q = rx ? (Queue){ .on = true, .ntfy = b32(p + 12), .ring = b64(p + 24), .data = b64(p + 32), .qpl = b32(p + 40), .size = lduw_be_p(p + 44), .buf = lduw_be_p(p + 46), .seq = 1 }
                : (Queue){ .on = true, .ring = b64(p + 16), .qpl = b32(p + 24), .ntfy = b32(p + 28), .size = RING };
        uint64_t r = b64(p + (rx ? 16 : 8));
        LOG(s, "%cx %u: ring %" PRIx64 " list %u size %d buf %d ntfy %u", rx ? 'r' : 't', id, q->ring, q->qpl, q->size, q->buf, q->ntfy);
        if (q->size != RING || q->ntfy >= NTFY || (rx && q->buf != 2048)) { ERR("%cx %u: size %d ntfy %u buf %d", rx ? 'r' : 't', id, q->size, q->ntfy, q->buf); q->on = false; return 0xfffffff7; }
        wr32(s, r, DB_Q + (rx ? NQ : 0) + id); wr32(s, r + 4, (rx ? NQ : 0) + id);
        wr32(s, s->counters + 4 * ((rx ? NQ : 0) + id), 0);
        qemu_bh_schedule(s->bh);
        return 1; }
    case 7: case 8: {
        Queue *q = id < NQ ? (op == 8 ? &s->rx[id] : &s->tx[id]) : NULL;
        if (!q || !q->on) { ERR("queue %u goes, and is not there", id); return 0xfffffff8; }
        q->on = false;
        return 1; }
    case 9:
        s->res = false;
        return 1;
    case 0xb:
        LOG(s, "parameter %u = %" PRIu64, id, b64(p + 8));
        return 1;
    case 0xf:
        return 1;
    }
    LOG(s, "command %x is not known", op);
    return 0xfffffffe;
}

static uint64_t reg_read(void *o, hwaddr a, unsigned n)
{
    Gve *s = o;
    switch (a) {
    case 0: return s->status;
    case 8: case 12: return NQ;
    case 16: return s->pfn;
    case 24: return s->events;
    }
    return 0;
}

static void reg_write(void *o, hwaddr a, uint64_t v, unsigned n)
{
    Gve *s = o;
    switch (a) {
    case 16:
        s->pfn = v; s->events = 0;
        if (!v) {               /* the queue of commands goes, and with it everything */
            for (int i = 0; i < NQ; i++) { s->tx[i].on = s->rx[i].on = false; }
            for (int i = 0; i < 2 * NQ; i++) { s->qpl[i].on = false; }
            s->res = false;
        }
        return;
    case 20:
        while (s->pfn && s->events != (uint32_t)v) {
            uint8_t c[64];
            uint64_t at = (uint64_t)s->pfn * 4096 + (s->events & 63) * 64;
            rd(s, at, c, 64); wr32(s, at + 4, command(s, c)); s->events++;
        }
        return;
    case 4: LOG(s, "driver status %" PRIx64, v); return;
    case 31: return;            /* its version, a letter at a time */
    }
    ERR("register %" HWADDR_PRIx " = %" PRIx64 " (%u bytes)", a, v, n);
}

static void db_write(void *o, hwaddr a, uint64_t v, unsigned n)
{
    Gve *s = o;
    int i = a / 4;
    if (n != 4 || (a & 3)) { ERR("doorbell at %" HWADDR_PRIx ", %u bytes", a, n); return; }
    if (i < NTFY) {
        s->masked[i] = v >> 30 & 1;
        if (!s->masked[i] && s->pending[i]) { s->pending[i] = false; event(s, i); }
        return;
    }
    i -= DB_Q;
    if (i >= 0 && i < NQ && s->tx[i].on) { s->tx[i].posted = v; qemu_bh_schedule(s->bh); return; }
    if (i >= NQ && i < 2 * NQ && s->rx[i - NQ].on) { s->rx[i - NQ].posted = v; qemu_bh_schedule(s->bh); return; }
    ERR("doorbell %" HWADDR_PRIx " = %" PRIx64 ": nobody's", a, v);
}

static uint64_t db_read(void *o, hwaddr a, unsigned n) { return 0; }
/* (big-endian, all of it) */
static const MemoryRegionOps reg_ops = { .read = reg_read, .write = reg_write, .endianness = DEVICE_BIG_ENDIAN, .valid = { 1, 4 } };
static const MemoryRegionOps db_ops = { .read = db_read, .write = db_write, .endianness = DEVICE_BIG_ENDIAN, .valid = { 1, 8 } };

static void work(void *o)
{
    Gve *s = o;
    for (int i = 0; i < NQ; i++) { if (s->tx[i].on) { send_all(s, i); } }
    qemu_flush_queued_packets(qemu_get_queue(s->nic));
}

static NetClientInfo net_info = { .type = NET_CLIENT_DRIVER_NIC, .size = sizeof(NICState), .can_receive = can_receive, .receive = receive };

static void gve_realize(PCIDevice *d, Error **errp)
{
    Gve *s = TESTGVE(d);
    s->status = 1 << 2;
    memory_region_init_io(&s->regs, OBJECT(s), &reg_ops, s, "gve-regs", 4096);
    memory_region_init_io(&s->dbs, OBJECT(s), &db_ops, s, "gve-dbs", 4096);
    pci_register_bar(d, 0, PCI_BASE_ADDRESS_SPACE_MEMORY, &s->regs);
    pci_register_bar(d, 2, PCI_BASE_ADDRESS_SPACE_MEMORY, &s->dbs);
    if (msix_init_exclusive_bar(d, NTFY + 1, 1, errp)) { return; }
    for (int i = 0; i <= NTFY; i++) { msix_vector_use(d, i); }
    s->bh = qemu_bh_new_guarded(work, s, &DEVICE(s)->mem_reentrancy_guard);
    qemu_macaddr_default_if_unset(&s->conf.macaddr);
    s->nic = qemu_new_nic(&net_info, &s->conf, TYPE_TESTGVE, DEVICE(d)->id, &DEVICE(d)->mem_reentrancy_guard, s);
}

static const Property gve_props[] = {
    DEFINE_NIC_PROPERTIES(Gve, conf),
    DEFINE_PROP_UINT32("log", Gve, log, 0),
    DEFINE_PROP_UINT32("lose", Gve, lose, 0),
};

static void gve_class(ObjectClass *c, const void *data)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = gve_realize; k->vendor_id = 0x1ae0; k->device_id = 0x0042; k->subsystem_vendor_id = 0x1ae0; k->subsystem_id = 0x0058;
    k->class_id = PCI_CLASS_NETWORK_ETHERNET;
    device_class_set_props(DEVICE_CLASS(c), gve_props);
}

/* ---- a card that is dead ---- */

#define TYPE_TESTID "testid"
OBJECT_DECLARE_SIMPLE_TYPE(Id, TESTID)
struct Id { PCIDevice dev; MemoryRegion bar[3]; uint32_t vendor, device, cls, fill, log, n; };

static uint64_t id_read(void *o, hwaddr a, unsigned n) { Id *s = o; return n == 8 ? (uint64_t)s->fill << 32 | s->fill : s->fill & (n == 4 ? ~0u : (1u << 8 * n) - 1); }
static void id_write(void *o, hwaddr a, uint64_t v, unsigned n) { Id *s = o; s->n++; if (s->log && s->n < 200) { fprintf(stderr, "testid: %" HWADDR_PRIx " = %" PRIx64 " (%u)\n", a, v, n); } }
static const MemoryRegionOps id_ops = { .read = id_read, .write = id_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { 1, 8 }, .impl = { 1, 8 } };

static void id_realize(PCIDevice *d, Error **errp)
{
    Id *s = TESTID(d);
    static const uint32_t size[3] = { 16 << 20, 8 << 20, 1 << 20 };
    pci_config_set_vendor_id(d->config, s->vendor); pci_config_set_device_id(d->config, s->device); pci_config_set_class(d->config, s->cls);
    pci_set_word(d->config + PCI_SUBSYSTEM_VENDOR_ID, s->vendor); pci_set_word(d->config + PCI_SUBSYSTEM_ID, 1);
    d->config[PCI_INTERRUPT_PIN] = 1;
    for (int i = 0; i < 3; i++) {
        memory_region_init_io(&s->bar[i], OBJECT(s), &id_ops, s, "testid", size[i]);
        pci_register_bar(d, 2 * i, PCI_BASE_ADDRESS_SPACE_MEMORY | PCI_BASE_ADDRESS_MEM_TYPE_64, &s->bar[i]);
    }
    if (msix_init(d, 32, &s->bar[2], 4, 0x80000, &s->bar[2], 4, 0x90000, 0x90, errp)) { return; }
    for (int i = 0; i < 32; i++) { msix_vector_use(d, i); }
    if (pci_pm_init(d, 0x40, errp) < 0) { return; }
    pcie_endpoint_cap_init(d, 0x50);
}

static const Property id_props[] = {
    DEFINE_PROP_UINT32("vendor", Id, vendor, 0x14e4),
    DEFINE_PROP_UINT32("device", Id, device, 0x168e),
    DEFINE_PROP_UINT32("class", Id, cls, PCI_CLASS_NETWORK_ETHERNET),
    DEFINE_PROP_UINT32("fill", Id, fill, 0),
    DEFINE_PROP_UINT32("log", Id, log, 0),
};

static void id_class(ObjectClass *c, const void *data)
{
    PCIDeviceClass *k = PCI_DEVICE_CLASS(c);
    k->realize = id_realize; k->vendor_id = 0x14e4; k->device_id = 0x168e; k->class_id = PCI_CLASS_NETWORK_ETHERNET;
    device_class_set_props(DEVICE_CLASS(c), id_props);
}

static const TypeInfo types[] = {
    { .name = TYPE_TESTGVE, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Gve), .class_init = gve_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_CONVENTIONAL_PCI_DEVICE }, { } } },
    { .name = TYPE_TESTID, .parent = TYPE_PCI_DEVICE, .instance_size = sizeof(Id), .class_init = id_class, .interfaces = (const InterfaceInfo[]) { { INTERFACE_PCIE_DEVICE }, { } } },
};
DEFINE_TYPES(types)
