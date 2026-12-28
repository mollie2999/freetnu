//! Device interrupts: PCI MSI, MSI-X and the legacy INTx lines.
//!
//! A driver asks for an interrupt with a handler. MSI and MSI-X messages are
//! written by the device straight to the boot CPU's local APIC (no IOAPIC or
//! ACPI routing), one vector per message. INTx lines are taken through the
//! 8259 where the firmware routed them to one (the Interrupt Line register
//! says which); several devices may share a line, and every handler on it is
//! asked. Interrupts of devices that are not on PCI (a touchpad's) come by
//! their number on the I/O APICs (GSI), which ACPI gives.
//!
//! Handlers run with the kernel lock held and interrupts off, on the stack
//! of whatever task the CPU was running: they may wake sleepers, queue work
//! and arm callouts, but not sleep (kthread::can_sleep).
//!
//! Safety nets. A vector firing more than STORM times a second is switched
//! off again, so a device that keeps its line asserted cannot lock the
//! machine up. INTx handlers are also called from the timer tick: every
//! tick while their line has never fired (not routed: the driver works, only
//! slower), ten times a second once it has. A handler must therefore cope
//! with being called when its device did not interrupt, which handlers for
//! shared lines do anyway. Boot with `nomsi` to refuse MSI and MSI-X.
//!
//! Single messages (MSI) of OpenBSD's drivers have the same net (`quiet`): the
//! handler is the one the driver would have on a shared line. A device that
//! has been silent for a tenth of a second is asked once; when it had work
//! three times in a row and still no message came, the messages are being
//! lost (a chip or a board whose MSI do not work: the network card sees its
//! cable and receives nothing) and it is asked at every tick from then on,
//! until one arrives. The graphics chips are left out, but for AMD's: their
//! driver has not been seen at work on a real card, and without interrupts a
//! picture never counts as shown and the screen stands still.
use super::pci::{self, PciDevice};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

/// MSI vectors 0x90..0xEF (below the IPIs, clear of the PIC range and of
/// the 0x80 system call gate).
pub const FIRST: u8 = 0x90;
const LINES: usize = 96;
const STORM: u32 = 20_000;

/// What to call: a Rust function, or a C handler that says whether the
/// interrupt was its device's (BSD's `int (*)(void *)`).
#[derive(Clone, Copy)]
pub enum Handler { Rust(fn(usize)), C(extern "C" fn(usize) -> i32) }

impl Handler {
    fn call(self, arg: usize) -> bool { match self { Handler::Rust(f) => { f(arg); true } Handler::C(f) => f(arg) != 0 } }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Msi, Msix(u16), Gsi(u32) }

struct Line {
    name: &'static str,
    dev: PciDevice,
    cap: u8,
    kind: Kind,
    handler: Handler,
    arg: usize,
    off: bool,
    /// disestablished: the vector can be given out again
    free: bool,
}

static MSI: Mutex<Vec<Line>> = Mutex::new(Vec::new());
static COUNT: [AtomicU32; LINES] = [const { AtomicU32::new(0) }; LINES];
static TOTAL: [AtomicU32; LINES] = [const { AtomicU32::new(0) }; LINES];
static WINDOW: [AtomicU32; LINES] = [const { AtomicU32::new(0) }; LINES];
/// When a line's handler ran last (ms), for `quiet`.
static LAST: [AtomicU32; LINES] = [const { AtomicU32::new(0) }; LINES];

/// Offset of PCI capability `id`, if the function has it.
pub fn find_cap(d: &PciDevice, id: u8) -> Option<u8> {
    if pci::read32(d.bus, d.dev, d.func, 0x04) & (1 << 20) == 0 { return None; }
    let mut p = (pci::read32(d.bus, d.dev, d.func, 0x34) & 0xFC) as u8;
    for _ in 0..48 {
        if p < 0x40 { return None; }
        let h = pci::read32(d.bus, d.dev, d.func, p);
        if h as u8 == id { return Some(p); }
        p = ((h >> 8) & 0xFC) as u8;
    }
    None
}

fn set_msi_enable(d: &PciDevice, cap: u8, on: bool) {
    let c = pci::read32(d.bus, d.dev, d.func, cap);
    let v = if on { c | 1 << 16 } else { c & !(1 << 16) };
    pci::write32(d.bus, d.dev, d.func, cap, v);
}

/// Physical address of memory BAR `n`.
fn bar(d: &PciDevice, n: u8) -> u64 {
    let lo = pci::read32(d.bus, d.dev, d.func, 0x10 + 4 * n);
    if lo & 1 != 0 { return 0; }
    let mut a = (lo & !0xF) as u64;
    if lo & 0x6 == 0x4 { a |= (pci::read32(d.bus, d.dev, d.func, 0x14 + 4 * n) as u64) << 32; }
    a
}

/// The MSI-X table of `d`: (virtual address, entries).
fn msix_table(d: &PciDevice, cap: u8) -> Option<(u64, u64)> {
    let ctrl = pci::read32(d.bus, d.dev, d.func, cap) >> 16;
    let size = (ctrl & 0x7FF) as u64 + 1;
    let t = pci::read32(d.bus, d.dev, d.func, cap + 4);
    let base = bar(d, (t & 7) as u8);
    if base == 0 { return None; }
    Some((crate::drivers::net::map_mmio(base + (t & !7) as u64, (size * 16).max(0x1000)), size))
}

/// Number of MSI-X messages the function has (0: no MSI-X).
pub fn msix_count(d: &PciDevice) -> u16 {
    match find_cap(d, 0x11) { Some(cap) => ((pci::read32(d.bus, d.dev, d.func, cap) >> 16) & 0x7FF) as u16 + 1, None => 0 }
}

pub fn has_msi(d: &PciDevice) -> bool { find_cap(d, 0x05).is_some() }

/// Mask or unmask one MSI-X table entry.
fn msix_mask_entry(table: u64, entry: u64, masked: bool) {
    unsafe { core::ptr::write_volatile((table + entry * 16 + 12) as *mut u32, masked as u32); }
}

/// The number that a function signs its messages with.
fn rid(d: &PciDevice) -> u32 { (d.bus as u32) << 8 | (d.dev as u32) << 3 | d.func as u32 }

/// MSI-X: program table entry `entry` for `vector`. The first entry set up
/// for a function masks all the others and turns MSI-X on.
fn setup_msix(d: &PciDevice, cap: u8, entry: u16, vector: u8, first: bool) -> bool {
    let Some((at, what)) = crate::arch::cpu::message(vector, rid(d)) else { return false };
    let Some((table, size)) = msix_table(d, cap) else { return false };
    if entry as u64 >= size { return false; }
    // function mask on while the table is written
    let c = pci::read32(d.bus, d.dev, d.func, cap);
    pci::write32(d.bus, d.dev, d.func, cap, c | 1 << 31 | 1 << 30);
    unsafe {
        if first { for i in 0..size { msix_mask_entry(table, i, true); } }
        let e = table + entry as u64 * 16;
        core::ptr::write_volatile(e as *mut u32, at as u32);
        core::ptr::write_volatile((e + 4) as *mut u32, (at >> 32) as u32);
        core::ptr::write_volatile((e + 8) as *mut u32, what);
    }
    msix_mask_entry(table, entry as u64, false);
    let c = pci::read32(d.bus, d.dev, d.func, cap) & !(1 << 30);
    pci::write32(d.bus, d.dev, d.func, cap, c | 1 << 31);
    true
}

/// Mask a line (storm, or the driver let go of it).
fn mask(l: &Line) {
    match l.kind {
        Kind::Msix(e) => { if let Some((table, size)) = msix_table(&l.dev, l.cap) { if (e as u64) < size { msix_mask_entry(table, e as u64, true); } } }
        Kind::Msi => set_msi_enable(&l.dev, l.cap, false),
        Kind::Gsi(n) => gsi_mask(n, true),
    }
}

// ---------------------------------------------------------------- GSIs

/// The interrupts in use: number, registers of the I/O APIC, pin, what is written there.
static ROUTES: Mutex<Vec<(u32, usize, u32, u32)>> = Mutex::new(Vec::new());

/// The I/O APIC that has interrupt `gsi`: its registers and the pin.
fn ioapic(gsi: u32) -> Option<(usize, u32)> {
    let t = (0..).map_while(crate::drivers::acpi::table).find(|t| unsafe { core::slice::from_raw_parts(*t, 4) } == b"APIC")?;
    let len = unsafe { (t.add(4) as *const u32).read_unaligned() } as usize;
    let b = unsafe { core::slice::from_raw_parts(t, len) };
    let w = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let mut at = 44;
    while at + 2 <= len && b[at + 1] >= 2 {
        if b[at] == 1 && at + 12 <= len && gsi >= w(at + 8) {
            let base = crate::drivers::net::map_mmio(w(at + 4) as u64, 0x1000) as usize;
            let pin = gsi - w(at + 8);
            if pin <= io_read(base, 1) >> 16 & 0xFF { return Some((base, pin)); }
        }
        at += b[at + 1] as usize;
    }
    None
}
fn io_read(base: usize, r: u32) -> u32 { unsafe { core::ptr::write_volatile(base as *mut u32, r); core::ptr::read_volatile((base + 0x10) as *const u32) } }
fn io_write(base: usize, r: u32, v: u32) { unsafe { core::ptr::write_volatile(base as *mut u32, r); core::ptr::write_volatile((base + 0x10) as *mut u32, v); } }

/// Hold an interrupt back, or let it come again. A device that keeps its line
/// up until it is read, which takes a thread that sleeps, is held back by its
/// handler and let go by the thread.
pub fn gsi_mask(gsi: u32, held: bool) {
    #[cfg(target_arch = "aarch64")]
    return crate::arch::gic::switch(gsi, !held);
    #[cfg(target_arch = "x86_64")]
    ioapic_mask(gsi, held);
}
#[cfg(target_arch = "x86_64")]
fn ioapic_mask(gsi: u32, held: bool) {
    let mut routes = ROUTES.lock();
    let Some(r) = routes.iter_mut().find(|r| r.0 == gsi) else { return };
    r.3 = if held { r.3 | 1 << 16 } else { r.3 & !(1 << 16) };
    io_write(r.1, 0x10 + r.2 * 2, r.3);
}

/// Route interrupt `gsi` of the I/O APICs to a new vector.
pub fn establish_gsi(gsi: u32, level: bool, active_low: bool, name: &'static str, handler: Handler, arg: usize) -> Option<u8> {
    if !usable() { return None; }
    #[cfg(target_arch = "x86_64")]
    let (base, pin) = ioapic(gsi)?;
    let nobody = PciDevice { bus: 0xFF, dev: 0xFF, func: 0xFF, vendor: 0, device: 0, class: 0, subclass: 0, prog_if: 0 };
    let vector = slot(&mut MSI.lock(), Line { name, dev: nobody, cap: 0, kind: Kind::Gsi(gsi), handler, arg, off: false, free: false })?;
    #[cfg(target_arch = "aarch64")]
    if !crate::arch::gic::route(gsi, vector, level) { MSI.lock()[(vector - FIRST) as usize].free = true; return None; }
    #[cfg(target_arch = "x86_64")]
    {
    let mut routes = ROUTES.lock();
    let how = vector as u32 | (active_low as u32) << 13 | (level as u32) << 15;
    routes.retain(|r| r.0 != gsi);
    routes.push((gsi, base, pin, how));
    drop(routes);
    io_write(base, 0x10 + pin * 2, 1 << 16);
    io_write(base, 0x11 + pin * 2, crate::arch::lapic::id() << 24);
    io_write(base, 0x10 + pin * 2, how);
    }
    crate::klog!("irq: {} uses interrupt {} ({}, active {}) on vector {:#x}", name, gsi, if level { "level" } else { "edge" }, if active_low { "low" } else { "high" }, vector);
    Some(vector)
}

fn same(a: &PciDevice, b: &PciDevice) -> bool { a.bus == b.bus && a.dev == b.dev && a.func == b.func }

fn intx_off(d: &PciDevice) {
    let cmd = pci::read32(d.bus, d.dev, d.func, 0x04);
    pci::write32(d.bus, d.dev, d.func, 0x04, cmd & 0xFFFF | 1 << 10);
}

/// Can this machine take message signaled interrupts? Its local APIC decides,
/// not whether that also drives the clock (`lapic::active`): older processors
/// keep the PIT for that.
pub fn usable() -> bool {
    crate::cmdline_arg("nomsi").is_none() && crate::arch::lapic::setup_for_smp(crate::arch::pit::HZ)
}

/// A free vector slot: a new one, or one a driver gave back.
fn slot(lines: &mut Vec<Line>, l: Line) -> Option<u8> {
    let i = lines.iter().position(|x| x.free).unwrap_or(lines.len());
    if i >= LINES { return None; }
    if i == lines.len() { lines.push(l); } else { lines[i] = l; }
    TOTAL[i].store(0, Ordering::Relaxed);
    LOST[i].store(false, Ordering::Relaxed);
    FOUND[i].store(0, Ordering::Relaxed);
    LAST[i].store(crate::arch::pit::uptime_ms() as u32, Ordering::Relaxed);
    Some(FIRST + i as u8)
}

/// Route MSI-X message `entry` of the device to a new vector. Returns the
/// vector.
pub fn establish_msix(d: &PciDevice, entry: u16, name: &'static str, handler: Handler, arg: usize) -> Option<u8> {
    if !usable() { return None; }
    let cap = find_cap(d, 0x11)?;
    let mut lines = MSI.lock();
    let first = !lines.iter().any(|l| !l.free && same(&l.dev, d) && matches!(l.kind, Kind::Msix(_)));
    let vector = slot(&mut lines, Line { name, dev: *d, cap, kind: Kind::Msix(entry), handler, arg, off: false, free: false })?;
    if !setup_msix(d, cap, entry, vector, first) {
        lines[(vector - FIRST) as usize].free = true;
        return None;
    }
    intx_off(d);
    crate::klog!("irq: {} {:02x}:{:02x}.{} uses MSI-X message {} on vector {:#x}", name, d.bus, d.dev, d.func, entry, vector);
    Some(vector)
}

/// Route the device's (single) MSI message to a new vector.
pub fn establish_msi(d: &PciDevice, name: &'static str, handler: Handler, arg: usize) -> Option<u8> {
    if !usable() { return None; }
    let cap = find_cap(d, 0x05)?;
    let mut lines = MSI.lock();
    let vector = slot(&mut lines, Line { name, dev: *d, cap, kind: Kind::Msi, handler, arg, off: false, free: false })?;
    let ctrl = pci::read32(d.bus, d.dev, d.func, cap) >> 16;
    let is64 = ctrl & (1 << 7) != 0;
    let Some((at, what)) = crate::arch::cpu::message(vector, rid(d)).filter(|m| is64 || m.0 >> 32 == 0) else {
        lines[(vector - FIRST) as usize].free = true;
        return None;
    };
    set_msi_enable(d, cap, false);
    pci::write32(d.bus, d.dev, d.func, cap + 4, at as u32);
    let data_off = if is64 { pci::write32(d.bus, d.dev, d.func, cap + 8, (at >> 32) as u32); cap + 12 } else { cap + 8 };
    pci::write32(d.bus, d.dev, d.func, data_off, what); // fixed, edge
    // one message (MME = 0), then enable; INTx off
    let c = pci::read32(d.bus, d.dev, d.func, cap) & !(0x7 << 20);
    pci::write32(d.bus, d.dev, d.func, cap, c | 1 << 16);
    intx_off(d);
    crate::klog!("irq: {} {:02x}:{:02x}.{} uses MSI vector {:#x}", name, d.bus, d.dev, d.func, vector);
    Some(vector)
}

/// Route the device's MSI (or MSI-X entry 0) to a new vector running
/// `handler(arg)`. Returns the vector, or None (no capability, `nomsi`).
pub fn request_msi(d: &PciDevice, name: &'static str, handler: fn(usize), arg: usize) -> Option<u8> {
    establish_msi(d, name, Handler::Rust(handler), arg).or_else(|| establish_msix(d, 0, name, Handler::Rust(handler), arg))
}

/// Give a vector back: the message is masked and the handler never runs
/// again (handlers run under the kernel lock, so none is running now).
pub fn disestablish(vector: u8) {
    let mut lines = MSI.lock();
    let Some(l) = lines.get_mut((vector.wrapping_sub(FIRST)) as usize) else { return };
    if l.free { return; }
    mask(l);
    l.free = true;
}

/// After suspend to RAM: the messages of MSI-X are in the devices' memory
/// (those of MSI in the configuration space, which is back already), and the
/// I/O APICs have forgotten everything.
pub fn resume() {
    #[cfg(target_arch = "x86_64")]
    for r in ROUTES.lock().iter() {
        io_write(r.1, 0x10 + r.2 * 2, 1 << 16);
        io_write(r.1, 0x11 + r.2 * 2, crate::arch::lapic::id() << 24);
        io_write(r.1, 0x10 + r.2 * 2, r.3);
    }
    let lines = MSI.lock();
    let mut seen: Vec<(u8, u8, u8)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let Kind::Msix(entry) = l.kind else { continue };
        if l.free || l.off { continue; }
        let at = (l.dev.bus, l.dev.dev, l.dev.func);
        let first = !seen.contains(&at);
        if first { seen.push(at); }
        setup_msix(&l.dev, l.cap, entry, FIRST + i as u8, first);
    }
}

/// An MSI vector fired (called with the kernel lock held). Storms are
/// caught here, not from the timer: a device interrupting non-stop at a
/// higher priority would starve the timer itself.
pub fn dispatch(vector: u8) {
    let i = (vector - FIRST) as usize;
    if i >= LINES { return; }
    TOTAL[i].fetch_add(1, Ordering::Relaxed);
    crate::rng::interrupt();
    let now = crate::arch::pit::uptime_ms() as u32;
    if now.wrapping_sub(WINDOW[i].load(Ordering::Relaxed)) >= 1000 { WINDOW[i].store(now, Ordering::Relaxed); COUNT[i].store(0, Ordering::Relaxed); }
    let n = COUNT[i].fetch_add(1, Ordering::Relaxed) + 1;
    let mut lines = MSI.lock();
    let Some(l) = lines.get_mut(i) else { return };
    if l.off || l.free { return; }
    if n > STORM {
        l.off = true;
        mask(l);
        crate::klog!("irq: {} raised {} interrupts in under a second: message off", l.name, n);
        return;
    }
    // (for tests: as if the message had never arrived)
    if lose(l.name) { TOTAL[i].store(0, Ordering::Relaxed); return; }
    LAST[i].store(now, Ordering::Relaxed);
    FOUND[i].store(0, Ordering::Relaxed);
    let (f, a, name) = (l.handler, l.arg, l.name);
    drop(lines);
    call(i, name, f, a);
}

/// Call the handler of line `i`: did it have something to do? The driver of
/// one that fails is in an unknown state: it is not called again.
fn call(i: usize, name: &'static str, f: Handler, a: usize) -> bool {
    let done = crate::guard::run(name, || f.call(a));
    if done.is_none() { if let Some(l) = MSI.lock().get_mut(i) { l.off = true; mask(l); } }
    done.unwrap_or(false)
}

/// What interrupts are established now, for `undo`.
pub fn mark() -> (Vec<bool>, u32) { (MSI.lock().iter().map(|l| l.free).collect(), NEXT_INTX.load(Ordering::Relaxed)) }
/// The driver that asked for those that came after `mark` has failed: they are let go.
pub fn undo((free, next): (Vec<bool>, u32)) {
    for (i, l) in MSI.lock().iter_mut().enumerate() { if !l.free && free.get(i).copied().unwrap_or(true) { mask(l); l.free = true; } }
    let ids: Vec<u32> = INTX.lock().iter().filter(|x| x.id >= next).map(|x| x.id).collect();
    for i in ids { disestablish_intx(i); }
}

/// `irq.lose=NAME`: are this driver's messages to be lost?
fn lose(name: &str) -> bool {
    static NAME: spin::Once<Option<&'static str>> = spin::Once::new();
    NAME.call_once(|| crate::cmdline_arg("irq.lose")).is_some_and(|n| !n.is_empty() && name.starts_with(n))
}

/// Is this handler to be called although no message came? `found`: how often in
/// a row it had something to do when that happened. `always`: for AMD's
/// graphics, whose handler does not say.
fn overdue(total: u32, silent: u32, found: u32, always: bool) -> bool {
    if found >= 3 { true } else if always && total == 0 { silent >= 1000 } else { silent >= 100 }
}

/// Timer tick: the devices whose messages may get lost.
fn quiet() {
    let now = crate::arch::pit::uptime_ms() as u32;
    let mut due: [Option<(usize, &'static str, Handler, usize)>; 16] = [None; 16];
    {
        let Some(lines) = MSI.try_lock() else { return };
        let mut slots = due.iter_mut();
        for (i, l) in lines.iter().enumerate() {
            if l.free || l.off || !matches!(l.handler, Handler::C(_)) { continue; }
            let amd = (l.dev.class, l.dev.vendor) == (3, 0x1002);
            if !amd && (l.kind != Kind::Msi || l.dev.class == 3) && !lose(l.name) { continue; }
            let (total, found) = (TOTAL[i].load(Ordering::Relaxed), FOUND[i].load(Ordering::Relaxed));
            if !overdue(total, now.wrapping_sub(LAST[i].load(Ordering::Relaxed)), found, amd) { continue; }
            let Some(s) = slots.next() else { break };
            *s = Some((i, l.name, l.handler, l.arg));
            if amd && total == 0 {
                if !LOST[i].swap(true, Ordering::Relaxed) { crate::klog!("irq: {} {:02x}:{:02x}.{}: no interrupt has arrived in a second, its driver is called at every tick", l.name, l.dev.bus, l.dev.dev, l.dev.func); }
                continue;
            }
            if found >= 3 && !LOST[i].swap(true, Ordering::Relaxed) {
                crate::klog!("irq: {} {:02x}:{:02x}.{}: its interrupts do not arrive ({} so far) although it has work, it is asked at every tick", l.name, l.dev.bus, l.dev.dev, l.dev.func, total);
            }
            LAST[i].store(now, Ordering::Relaxed);
        }
    }
    for (i, name, f, a) in due.into_iter().flatten() {
        ASKED.store(true, Ordering::Relaxed);
        let found = call(i, name, f, a);
        ASKED.store(false, Ordering::Relaxed);
        if found { let n = FOUND[i].load(Ordering::Relaxed); if n < 3 { FOUND[i].store(n + 1, Ordering::Relaxed); } }
    }
}
/// A handler is being called although no message came (with the kernel lock held).
static ASKED: AtomicBool = AtomicBool::new(false);
#[unsafe(no_mangle)]
pub extern "C" fn freetnu_irq_asked() -> i32 { ASKED.load(Ordering::Relaxed) as i32 }
/// How often in a row a handler had work although no message had come.
static FOUND: [AtomicU32; LINES] = [const { AtomicU32::new(0) }; LINES];
/// Said already that a line's messages do not arrive.
static LOST: [AtomicBool; LINES] = [const { AtomicBool::new(false) }; LINES];

// ---------------------------------------------------------------- INTx

struct Intx { name: &'static str, dev: PciDevice, irq: u8, handler: Handler, arg: usize, id: u32 }

static INTX: Mutex<Vec<Intx>> = Mutex::new(Vec::new());
static NEXT_INTX: AtomicU32 = AtomicU32::new(1);
/// Per 8259 line: interrupts taken, storm window and count, masked for good.
static PIC_TOTAL: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
static PIC_WINDOW: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
static PIC_COUNT: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
static PIC_OFF: AtomicU32 = AtomicU32::new(0);

/// The 8259 line the firmware routed the function's INTx pin to, if any.
pub fn intx_line(d: &PciDevice) -> Option<u8> {
    let r = pci::read32(d.bus, d.dev, d.func, 0x3C);
    let (line, pin) = (r as u8, (r >> 8) as u8);
    // 0 is the timer, 1 and 12 the keyboard and mouse, 2 the cascade, 8 the RTC, 13 the FPU
    if pin == 0 || pin > 4 || !matches!(line, 3..=7 | 9..=11 | 14 | 15) { return None; }
    Some(line)
}

/// Take the device's INTx line. Always succeeds: where the line is not
/// routed to the 8259 the handler is called from the timer tick alone.
/// Returns an id for `disestablish_intx`.
pub fn establish_intx(d: &PciDevice, name: &'static str, handler: Handler, arg: usize) -> u32 {
    let irq = intx_line(d).unwrap_or(0);
    let id = NEXT_INTX.fetch_add(1, Ordering::Relaxed);
    let cmd = pci::read32(d.bus, d.dev, d.func, 0x04);
    pci::write32(d.bus, d.dev, d.func, 0x04, cmd & 0xFFFF & !(1 << 10));
    INTX.lock().push(Intx { name, dev: *d, irq, handler, arg, id });
    if irq != 0 {
        crate::klog!("irq: {} {:02x}:{:02x}.{} uses INTx on IRQ {} ({})", name, d.bus, d.dev, d.func, irq, if crate::arch::pic::level_triggered(irq) { "level" } else { "edge" });
        crate::arch::pic::unmask(irq);
    } else {
        crate::klog!("irq: {} {:02x}:{:02x}.{}: INTx is not routed to the 8259, polling at {} Hz", name, d.bus, d.dev, d.func, crate::arch::pit::HZ);
    }
    id
}

/// All interrupts of a device whose driver is gone.
pub fn drop_device(d: &PciDevice) {
    let same = |x: &PciDevice| (x.bus, x.dev, x.func) == (d.bus, d.dev, d.func);
    for l in MSI.lock().iter_mut().filter(|l| !l.free && same(&l.dev)) { mask(l); l.free = true; }
    let ids: Vec<u32> = INTX.lock().iter().filter(|x| same(&x.dev)).map(|x| x.id).collect();
    for i in ids { disestablish_intx(i); }
}

pub fn disestablish_intx(id: u32) {
    let mut l = INTX.lock();
    let Some(i) = l.iter().position(|x| x.id == id) else { return };
    let irq = l.remove(i).irq;
    if irq != 0 && !l.iter().any(|x| x.irq == irq) { crate::arch::pic::mask(irq); }
}

fn call_intx(irq: Option<u8>) -> bool {
    let list: Vec<(Handler, usize, u32, &'static str)> = INTX.lock().iter().filter(|x| irq.map_or(true, |i| x.irq == i)).map(|x| (x.handler, x.arg, x.id, x.name)).collect();
    let mut any = false;
    for (f, a, id, name) in list { match crate::guard::run(name, || f.call(a)) { Some(r) => any |= r, None => disestablish_intx(id) } }
    any
}

/// An 8259 line fired (vectors 34..47; kernel lock held).
pub fn legacy(irq: u8) {
    let i = irq as usize & 15;
    PIC_TOTAL[i].fetch_add(1, Ordering::Relaxed);
    let now = crate::arch::pit::uptime_ms() as u32;
    if now.wrapping_sub(PIC_WINDOW[i].load(Ordering::Relaxed)) >= 1000 { PIC_WINDOW[i].store(now, Ordering::Relaxed); PIC_COUNT[i].store(0, Ordering::Relaxed); }
    if PIC_COUNT[i].fetch_add(1, Ordering::Relaxed) + 1 > STORM {
        // a level-triggered line nobody quiets: back to polling
        crate::arch::pic::mask(irq);
        PIC_OFF.fetch_or(1 << i, Ordering::Relaxed);
        crate::klog!("irq: IRQ {} raised {} interrupts in under a second: masked, its devices are polled", irq, STORM);
        return;
    }
    call_intx(Some(irq));
}

/// Timer tick: the safety net for INTx (see the top of the file).
pub fn tick() {
    quiet();
    let t = crate::arch::pit::ticks();
    let slow = t % 100 == 0;
    let list: Vec<(Handler, usize, u32, &'static str)> = {
        let Some(l) = INTX.try_lock() else { return };
        if l.is_empty() { return; }
        let off = PIC_OFF.load(Ordering::Relaxed);
        l.iter().filter(|x| slow || x.irq == 0 || off & (1 << x.irq) != 0 || PIC_TOTAL[x.irq as usize].load(Ordering::Relaxed) == 0).map(|x| (x.handler, x.arg, x.id, x.name)).collect()
    };
    for (f, a, id, name) in list { if crate::guard::run(name, || f.call(a)).is_none() { disestablish_intx(id); } }
}

/// /proc/interrupts lines.
pub fn report(out: &mut alloc::string::String) {
    use core::fmt::Write;
    for (i, l) in MSI.lock().iter().enumerate() {
        if l.free { continue; }
        let kind = match l.kind { Kind::Msi => alloc::string::String::from("PCI-MSI  "), Kind::Msix(e) => alloc::format!("PCI-MSI-X {}", e), Kind::Gsi(n) => alloc::format!("IO-APIC {}", n) };
        if let Kind::Gsi(_) = l.kind { let _ = writeln!(out, "{:>4}: {:>10}  {}  {}{}", FIRST as usize + i, TOTAL[i].load(Ordering::Relaxed), kind, l.name, if l.off { " (off)" } else { "" }); continue; }
        let _ = writeln!(out, "{:>4}: {:>10}  {}  {:02x}:{:02x}.{}  {}{}", FIRST as usize + i, TOTAL[i].load(Ordering::Relaxed), kind,
            l.dev.bus, l.dev.dev, l.dev.func, l.name, if l.off { " (off)" } else { "" });
    }
    let l = INTX.lock();
    for irq in 0..16u8 {
        let names: Vec<alloc::string::String> = l.iter().filter(|x| x.irq == irq).map(|x| alloc::format!("{:02x}:{:02x}.{} {}", x.dev.bus, x.dev.dev, x.dev.func, x.name)).collect();
        if names.is_empty() { continue; }
        if irq == 0 { let _ = writeln!(out, "poll: {:>10}  timer      {}", "-", names.join(", ")); continue; }
        let _ = writeln!(out, "{:>4}: {:>10}  XT-PIC     {}{}", irq, PIC_TOTAL[irq as usize].load(Ordering::Relaxed), names.join(", "), if PIC_OFF.load(Ordering::Relaxed) & (1 << irq) != 0 { " (masked, polled)" } else { "" });
    }
}

/// For /proc/driver/net: the interrupts of one PCI function, as text.
pub fn describe(d: &PciDevice) -> alloc::string::String {
    let mut parts: Vec<alloc::string::String> = Vec::new();
    for (i, l) in MSI.lock().iter().enumerate() {
        if l.free || !same(&l.dev, d) { continue; }
        parts.push(match l.kind { Kind::Msi => alloc::format!("msi:{}{}", TOTAL[i].load(Ordering::Relaxed), if LOST[i].load(Ordering::Relaxed) { "(lost, polled)" } else { "" }), Kind::Msix(e) => alloc::format!("msix{}:{}", e, TOTAL[i].load(Ordering::Relaxed)), Kind::Gsi(n) => alloc::format!("gsi{}", n) });
    }
    for x in INTX.lock().iter().filter(|x| same(&x.dev, d)) {
        parts.push(if x.irq == 0 { alloc::string::String::from("polled") } else { alloc::format!("intx-irq{}:{}", x.irq, PIC_TOTAL[x.irq as usize].load(Ordering::Relaxed)) });
    }
    if parts.is_empty() { alloc::string::String::from("none") } else { parts.join(",") }
}
