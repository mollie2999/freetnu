/*
 * testlaptop: a battery, the mains, a lid and what an ASUS laptop switches
 * by WMI (charge limit, power profile, keyboard light), as eight 32-bit
 * ports for the ACPI table of tests/qemu/ssdt-laptop.py. The values are
 * properties that the monitor changes while the machine runs:
 *
 *	qom-set /machine/peripheral/lap charge 23000
 *
 * With ecdelay=N there is an embedded controller too (ports 0x62 and 0x66,
 * ssdt-laptop.py ec): the first five values are bytes 0-19 of its memory, it
 * needs N microseconds for every step, and says when the mains change (_Q10).
 *
 * What the system sets is reported on standard error ("laptop: ...").
 *
 * SPDX-License-Identifier: GPL-2.0-or-later
 */
#include "qemu/osdep.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "hw/isa/isa.h"
#include "hw/core/qdev-properties.h"

#define TYPE_TESTLAPTOP "testlaptop"
OBJECT_DECLARE_SIMPLE_TYPE(TestLaptop, TESTLAPTOP)
enum { STATE, RATE, CHARGE, VOLTAGE, MAINS, LIMIT, PROFILE, LIGHT_LID, REGS };
static const char *const names[REGS] = { "state", "rate", "charge", "voltage", "mains", "limit", "profile", "light" };

struct TestLaptop {
    ISADevice isa; MemoryRegion io, data, cmd; uint32_t r[REGS];
    /* the controller: what it is doing, the address, the answer, when it is through */
    uint32_t delay, was, steps; uint8_t doing, addr, out; bool full; int64_t ready;
};

/* ---- the embedded controller */
static bool ec_works(TestLaptop *s) { return qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) < s->ready; }
static void ec_step(TestLaptop *s) { s->ready = qemu_clock_get_ns(QEMU_CLOCK_VIRTUAL) + s->delay * 1000LL; s->steps++; }
static uint64_t ec_read(void *op, hwaddr a, unsigned size) { TestLaptop *s = op; s->full = false; return s->out; }
static uint64_t ec_status(void *op, hwaddr a, unsigned size)
{
    TestLaptop *s = op;
    bool w = ec_works(s);
    return (s->full && !w ? 1 : 0) | (w ? 2 : 0) | (s->r[MAINS] != s->was ? 0x20 : 0);
}
static void ec_write(void *op, hwaddr a, uint64_t v, unsigned size)
{
    TestLaptop *s = op;
    if (ec_works(s)) { fprintf(stderr, "laptop: ERROR: the controller was not ready for %#x\n", (unsigned)v); }
    if (s->doing == 0x80) { s->out = v < 20 ? s->r[v / 4] >> (8 * (v % 4)) : 0; s->full = true; s->doing = 0; }
    else if (s->doing == 0x81) { s->addr = v; s->doing = 1; }
    else if (s->doing == 1) { fprintf(stderr, "laptop: controller %u = %u\n", s->addr, (unsigned)v); s->doing = 0; }
    else { fprintf(stderr, "laptop: ERROR: data without a command\n"); }
    ec_step(s);
}
static void ec_command(void *op, hwaddr a, uint64_t v, unsigned size)
{
    TestLaptop *s = op;
    if (ec_works(s) || s->doing) { fprintf(stderr, "laptop: ERROR: command %#x in the middle of %#x\n", (unsigned)v, s->doing); }
    s->doing = 0;
    if (v == 0x80 || v == 0x81) { s->doing = v; }
    if (v == 0x84) { s->out = s->r[MAINS] != s->was ? 0x10 : 0; s->was = s->r[MAINS]; s->full = true; }
    ec_step(s);
}
static const MemoryRegionOps ec_data_ops = { .read = ec_read, .write = ec_write, .valid = { 1, 1 } };
static const MemoryRegionOps ec_cmd_ops = { .read = ec_status, .write = ec_command, .valid = { 1, 1 } };


static uint64_t lap_read(void *op, hwaddr a, unsigned size) { return ((TestLaptop *)op)->r[(a / 4) % REGS]; }
static void lap_write(void *op, hwaddr a, uint64_t v, unsigned size)
{
    TestLaptop *s = op;
    int i = (a / 4) % REGS;
    if (i < LIMIT) { fprintf(stderr, "laptop: ERROR: %s written\n", names[i]); return; }
    s->r[i] = v;
    fprintf(stderr, "laptop: %s %u\n", names[i], (unsigned)v);
}
static const MemoryRegionOps lap_ops = { .read = lap_read, .write = lap_write, .endianness = DEVICE_LITTLE_ENDIAN, .valid = { 4, 4 }, .impl = { 4, 4 } };

static void lap_realize(DeviceState *d, Error **errp)
{
    TestLaptop *s = TESTLAPTOP(d);
    memory_region_init_io(&s->io, OBJECT(s), &lap_ops, s, "testlaptop", REGS * 4);
    isa_register_ioport(ISA_DEVICE(d), &s->io, 0x5c0);
    if (!s->delay) { return; }
    s->was = s->r[MAINS];
    memory_region_init_io(&s->data, OBJECT(s), &ec_data_ops, s, "testlaptop-ec-data", 1);
    memory_region_init_io(&s->cmd, OBJECT(s), &ec_cmd_ops, s, "testlaptop-ec-cmd", 1);
    isa_register_ioport(ISA_DEVICE(d), &s->data, 0x62);
    isa_register_ioport(ISA_DEVICE(d), &s->cmd, 0x66);
}
static void lap_init(Object *o)
{
    /* half full, on battery, the lid open (bit 8 of the last) */
    static const uint32_t first[REGS] = { 1, 9000, 25000, 11400, 0, 100, 0, 0x101 };
    TestLaptop *s = TESTLAPTOP(o);
    object_property_add_uint32_ptr(o, "ecdelay", &s->delay, OBJ_PROP_FLAG_READWRITE);
    object_property_add_uint32_ptr(o, "ecsteps", &s->steps, OBJ_PROP_FLAG_READ);
    for (int i = 0; i < REGS; i++) {
        s->r[i] = first[i];
        object_property_add_uint32_ptr(o, names[i], &s->r[i], OBJ_PROP_FLAG_READWRITE);
    }
}
static void lap_class_init(ObjectClass *k, const void *data) { DEVICE_CLASS(k)->realize = lap_realize; DEVICE_CLASS(k)->user_creatable = true; }
static const TypeInfo lap_info = { .name = TYPE_TESTLAPTOP, .parent = TYPE_ISA_DEVICE, .instance_size = sizeof(TestLaptop), .instance_init = lap_init, .class_init = lap_class_init };
static void lap_register(void) { type_register_static(&lap_info); }
type_init(lap_register)
