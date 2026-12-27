//! ARM's generic interrupt controller, versions 2, 3 and 4.
//!
//! Interrupts 0..15 are calls from other processors, 16..31 belong to one
//! processor (its timer), the rest to devices. The kernel above knows only
//! vectors: 32 the tick, 0x90..0xEF devices, 0xF0..0xF2 calls.
use super::cpu::{mb, sysreg};
use super::tables;
use crate::arch::smp::MAX_CPUS;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
use spin::{Mutex, Once};

struct Gic {
    v3: bool,
    dist: u64,
    cpu: u64,
    redist: alloc::vec::Vec<(u64, u64)>,
    lines: u32,
    /// messages: where to write, first interrupt, how many
    frame: Option<(u64, u32, u32)>,
}
static GIC: Once<Gic> = Once::new();
static TIMER: AtomicU32 = AtomicU32::new(27);
/// The vector of every device interrupt (0: nobody's).
static VECTORS: [AtomicU8; 1020] = [const { AtomicU8::new(0) }; 1020];
/// What each processor has taken and not finished yet.
static TAKEN: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(NOTHING) }; MAX_CPUS];
/// Version 2: the bit of each processor.
static BIT: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
/// Version 3: the registers of each processor's redistributor.
static MINE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Messages that were given out.
static GIVEN: Mutex<alloc::vec::Vec<(u8, u32)>> = Mutex::new(alloc::vec::Vec::new());
/// Messages come through the translation service.
static ITS: AtomicBool = AtomicBool::new(false);
const NOTHING: u32 = 1023;

fn rd(a: u64) -> u32 { unsafe { core::ptr::read_volatile(a as *const u32) } }
fn wr(a: u64, v: u32) { unsafe { core::ptr::write_volatile(a as *mut u32, v) } }
fn rd64(a: u64) -> u64 { unsafe { core::ptr::read_volatile(a as *const u64) } }
fn wr64(a: u64, v: u64) { unsafe { core::ptr::write_volatile(a as *mut u64, v) } }
fn io(phys: u64, len: u64) -> u64 { crate::mm::paging::map_phys(phys, len, true); crate::mm::phys_to_virt(phys) as u64 }

/// The number that names a processor: its four affinity levels.
pub fn own_name() -> u32 { let m = sysreg!(read "mpidr_el1"); (m & 0xff_ffff) as u32 | (m >> 32 & 0xff) as u32 * (1 << 24) }
fn affinity(name: u32) -> u64 { (name & 0xff_ffff) as u64 | ((name >> 24) as u64) << 32 }

/// The first processor: find the controller, give all device interrupts to
/// this processor and switch them off.
pub fn init() -> bool {
    if GIC.get().is_some() { return true; }
    let Some(m) = tables::madt() else { crate::klog!("\x1b[31mgic: the firmware does not describe an interrupt controller\x1b[0m"); return false };
    let v3 = m.version >= 3 || m.version == 0 && !m.redist.is_empty();
    let dist = io(m.dist, 0x10000);
    let lines = ((rd(dist + 4) & 31) + 1) * 32;
    let lines = lines.min(1020);
    let cpu = if v3 { 0 } else { io(m.cpu, 0x2000) };
    let redist = if v3 { m.redist.iter().map(|&(p, n)| { let n = if n == 0 { 0x20000 } else { n }; (io(p, n), n) }).collect() } else { alloc::vec::Vec::new() };
    wr(dist, 0);
    while v3 && rd(dist) >> 31 != 0 { core::hint::spin_loop(); }
    for i in (32..lines).step_by(32) {
        let w = (i / 32 * 4) as u64;
        wr(dist + 0x180 + w, !0); // off
        wr(dist + 0x280 + w, !0); // not pending
        if v3 { wr(dist + 0x80 + w, !0); } // group 1
    }
    for i in (32..lines).step_by(4) { wr(dist + 0x400 + i as u64, 0xa0a0_a0a0); }
    if v3 {
        wr(dist, 1 << 4 | 1 << 1 | 1);
        while rd(dist) >> 31 != 0 { core::hint::spin_loop(); }
        let me = affinity(own_name());
        for i in 32..lines { wr64(dist + 0x6000 + i as u64 * 8, me); }
    } else {
        // (the first eight say who asks)
        let me = (0..8).map(|i| rd(dist + 0x800 + i * 4)).fold(0, |a, v| a | v | v >> 8 | v >> 16 | v >> 24) & 0xff;
        let me = if me == 0 { 1 } else { me };
        for i in (32..lines).step_by(4) { wr(dist + 0x800 + i as u64, me * 0x0101_0101); }
        wr(dist, 1);
    }
    let frame = m.frames.first().map(|&(p, first, n)| {
        let v = io(p, 0x1000);
        let t = rd(v + 8);
        (p, if n == 0 { t >> 16 & 0x3ff } else { first }, if n == 0 { t & 0x3ff } else { n })
    });
    TIMER.store(tables::timer_irq(), Relaxed);
    GIC.call_once(|| Gic { v3, dist, cpu, redist, lines, frame });
    init_cpu();
    let text = match frame {
        Some((_, f, n)) => alloc::format!(", messages from devices as {}-{}", f, f + n - 1),
        None if messages(&m) => alloc::string::String::from(", messages from devices through its translation service"),
        None => alloc::string::String::new(),
    };
    crate::klog!("gic: version {}, {} interrupts{}", if v3 { 3 } else { 2 }, lines, text);
    true
}

/// The translation service, for the first processor.
fn messages(m: &tables::Madt) -> bool {
    let mine = MINE[crate::arch::smp::id()].load(Relaxed);
    if mine == 0 || m.its.is_empty() { return false; }
    let on = super::its::init(mine, mine - crate::mm::hhdm());
    ITS.store(on, Relaxed);
    on
}

/// Every processor: its own part of the controller.
pub fn init_cpu() {
    let Some(g) = GIC.get() else { return };
    let me = crate::arch::smp::id();
    let bank = if g.v3 {
        let name = own_name();
        let mut found = 0;
        for &(base, len) in &g.redist {
            let mut at = base;
            while at < base + len {
                let t = rd64(at + 8);
                if (t >> 32) as u32 == name { found = at; break; }
                if t & 1 << 4 != 0 { break; } // the last of this region
                at += if t & 2 != 0 { 0x40000 } else { 0x20000 };
            }
            if found != 0 { break; }
        }
        if found == 0 { crate::klog!("\x1b[31mgic: no redistributor for processor {:#x}\x1b[0m", name); return; }
        MINE[me].store(found, Relaxed);
        wr(found + 0x14, rd(found + 0x14) & !2); // awake
        while rd(found + 0x14) & 4 != 0 { core::hint::spin_loop(); }
        let sgi = found + 0x10000;
        wr(sgi + 0x80, !0);
        sgi
    } else { g.dist };
    wr(bank + 0x180, 0xffff_0000);
    wr(bank + 0x280, !0);
    for i in 0..8 { wr(bank + 0x400 + i * 4, 0xa0a0_a0a0); }
    wr(bank + 0x100, 0xffff);
    if g.v3 {
        sysreg!(write "s3_0_c12_c12_5", sysreg!(read "s3_0_c12_c12_5") | 1); // system registers
        unsafe { core::arch::asm!("isb"); }
        sysreg!(write "s3_0_c4_c6_0", 0xf0);  // every priority
        sysreg!(write "s3_0_c12_c12_3", 0);
        sysreg!(write "s3_0_c12_c12_4", 0);   // finished means finished
        sysreg!(write "s3_0_c12_c12_7", 1);
        unsafe { core::arch::asm!("isb"); }
    } else {
        BIT[me].store((rd(g.dist + 0x800) & 0xff).max(1) as u8, Relaxed);
        wr(g.cpu + 4, 0xf0);
        wr(g.cpu + 8, 0);
        wr(g.cpu, 1);
    }
    switch(TIMER.load(Relaxed), true);
    super::cpu::note_kind();
}

/// Let interrupt `n` come, or hold it back.
pub fn switch(n: u32, on: bool) {
    let Some(g) = GIC.get() else { return };
    let bank = if n < 32 && g.v3 { MINE[crate::arch::smp::id()].load(Relaxed) + 0x10000 } else { g.dist };
    mb();
    wr(bank + if on { 0x100 } else { 0x180 } + (n / 32 * 4) as u64, 1 << (n % 32));
}

/// Device interrupt `n` raises `vector` from now on.
pub fn route(n: u32, vector: u8, level: bool) -> bool {
    let Some(g) = GIC.get() else { return false };
    if n < 32 || n >= g.lines { return false; }
    switch(n, false);
    let r = g.dist + 0xC00 + (n / 16 * 4) as u64;
    let bit = 2 << (n % 16 * 2);
    wr(r, if level { rd(r) & !bit } else { rd(r) | bit });
    VECTORS[n as usize].store(vector, Relaxed);
    switch(n, true);
    true
}

/// A message for `vector` from PCI function `rid`: what it writes where.
pub fn message(vector: u8, rid: u32) -> Option<(u64, u32)> {
    if ITS.load(Relaxed) { return super::its::message(vector, rid); }
    let (at, first, n) = GIC.get()?.frame?;
    let mut given = GIVEN.lock();
    let irq = match given.iter().find(|g| g.0 == vector) {
        Some(g) => g.1,
        None => { let i = (first..first + n).find(|i| !given.iter().any(|g| g.1 == *i))?; given.push((vector, i)); i }
    };
    route(irq, vector, false).then_some((at + 0x40, irq))
}
/// Can devices send messages here?
pub fn has_messages() -> bool { ITS.load(Relaxed) || GIC.get().is_some_and(|g| g.frame.is_some()) }

/// An interrupt has come: which vector. None: it was nothing after all.
pub fn take() -> Option<u64> {
    let g = GIC.get()?;
    let me = crate::arch::smp::id();
    let raw = if g.v3 { let v = sysreg!(read "s3_0_c12_c12_0") as u32; mb(); v } else { rd(g.cpu + 0xC) };
    let n = if g.v3 { raw & 0xff_ffff } else { raw & 0x3ff };
    if (1020..1024).contains(&n) { return None; }
    TAKEN[me].store(raw, Relaxed);
    if n == TIMER.load(Relaxed) { super::lapic::timer_came(); return Some(32); }
    match n {
        0..=2 => Some(0xF0 + n as u64),
        super::its::FIRST.. if n - super::its::FIRST < 256 => Some((n - super::its::FIRST) as u64),
        32..=1019 if VECTORS[n as usize].load(Relaxed) != 0 => Some(VECTORS[n as usize].load(Relaxed) as u64),
        _ => { if (16..1020).contains(&n) { switch(n, false); crate::klog!("gic: interrupt {} is nobody's: off", n); } done(); None }
    }
}

/// The interrupt this processor took is served.
pub fn done() {
    let Some(g) = GIC.get() else { return };
    let raw = TAKEN[crate::arch::smp::id()].swap(NOTHING, Relaxed);
    if raw == NOTHING { return; }
    mb();
    if g.v3 { sysreg!(write "s3_0_c12_c12_1", raw as u64); unsafe { core::arch::asm!("isb"); } } else { wr(g.cpu + 0x10, raw); }
}

/// Call another processor (`name`: see `own_name`) with 0xF0..0xF2.
pub fn call(name: u32, vector: u8) {
    let Some(g) = GIC.get() else { return };
    let n = (vector - 0xF0) as u32;
    mb();
    if g.v3 {
        let a = |k: u32| (name >> k & 0xff) as u64;
        sysreg!(write "s3_0_c12_c11_5", a(24) << 48 | a(16) << 32 | (n as u64) << 24 | a(8) << 16 | (a(0) / 16) << 44 | 1 << (a(0) % 16));
        unsafe { core::arch::asm!("isb"); }
    } else {
        let to = (0..crate::arch::smp::count()).find(|i| crate::arch::smp::cpu(*i).lapic_id == name).map_or(0, |i| BIT[i].load(Relaxed));
        if to != 0 { wr(g.dist + 0xF00, (to as u32) << 16 | n); }
    }
}
