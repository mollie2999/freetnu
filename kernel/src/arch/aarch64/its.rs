//! The interrupt translation service of GICv3 and 4: what a device writes to
//! it becomes an interrupt. Used where the controller takes no messages itself
//! (a GICv2m frame is simpler and preferred): servers, computers with
//! Snapdragon processors, QEMU without a hypervisor.
//!
//! A device is known by a number (from PCI's bus, device and function, as the
//! firmware's IORT says) and has EVENTS messages. Message and device name an
//! interrupt from 8192 on ("LPI"); here that is 8192 + the kernel's vector.
//! They all go to the first processor, as the other interrupts do.
use super::cpu::mb;
use super::tables;
use crate::mm::{phys_to_virt, pmm};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use spin::Mutex;

pub const FIRST: u32 = 8192;
const EVENTS: u32 = 32;
const RUN: u64 = 0x10000;
/// 14 bits of interrupt numbers: 8192..16383
const ID_BITS: u64 = 14;

struct Its {
    id: u32,
    phys: u64,
    regs: u64,
    queue: u64,
    at: u64,
    /// table of devices: where, how many in a piece (0: one piece), known ones
    devices: u64,
    per: u64,
    limit: u64,
    entry: u64,
    /// the first processor, as commands name it
    target: u64,
    known: Vec<(u32, u32)>,
}
static ALL: Mutex<Vec<Its>> = Mutex::new(Vec::new());
/// vector -> service, device, event
static GIVEN: Mutex<Vec<(u8, usize, u32, u32)>> = Mutex::new(Vec::new());
static PROPS: Mutex<u64> = Mutex::new(0);
/// Does the controller look into the caches? If not, they are written out.
static COHERENT: AtomicBool = AtomicBool::new(true);

fn rd(a: u64) -> u32 { unsafe { core::ptr::read_volatile(a as *const u32) } }
fn wr(a: u64, v: u32) { unsafe { core::ptr::write_volatile(a as *mut u32, v) } }
fn rd64(a: u64) -> u64 { unsafe { core::ptr::read_volatile(a as *const u64) } }
fn wr64(a: u64, v: u64) { unsafe { core::ptr::write_volatile(a as *mut u64, v) } }

/// What was written at `phys` can be seen by the controller.
fn publish(phys: u64, len: u64) {
    if !COHERENT.load(Relaxed) {
        let v = phys_to_virt(phys) as u64;
        for at in (v & !63..v + len).step_by(64) { unsafe { core::arch::asm!("dc civac, {}", in(reg) at); } }
    }
    mb();
}
fn put(phys: u64, v: u64) { wr64(phys_to_virt(phys) as u64, v); }
/// Zeroed memory, 64 KiB each, aligned.
fn run(n: u64) -> Option<u64> {
    let p = pmm::take_run(n * 16, 16, u64::MAX)?;
    unsafe { core::ptr::write_bytes(phys_to_virt(p), 0, (n * RUN) as usize); }
    publish(p, n * RUN);
    Some(p)
}

/// Shareable and cached; where the register does not take that, not cached.
fn set_base(reg: u64, v: u64, cached: u64, plain: u64) {
    wr64(reg, v | cached | 1 << 10);
    if rd64(reg) >> 10 & 3 == 0 { COHERENT.store(false, Relaxed); wr64(reg, v | plain); }
}

/// The first processor: `rdist` are the registers of its redistributor, at
/// `rdist_phys`. True if devices can send messages.
pub fn init(rdist: u64, rdist_phys: u64) -> bool {
    let Some(m) = tables::madt() else { return false };
    if m.its.is_empty() || rd(rdist + 8) & 1 == 0 { return false; }
    if rd(rdist) & 1 != 0 {
        // somebody before us has set it up, and that cannot be undone everywhere
        wr(rdist, rd(rdist) & !1);
        mb();
        if rd(rdist) & 1 != 0 { crate::klog!("gic: messages were in use before the start: devices are asked instead"); return false; }
    }
    let (Some(props), Some(pending)) = (run(1), run(1)) else { return false };
    set_base(rdist + 0x70, props | (ID_BITS - 1), 7 << 7, 1 << 7);
    set_base(rdist + 0x78, pending | 1 << 62, 7 << 7, 1 << 7);
    wr(rdist, rd(rdist) | 1);
    mb();
    *PROPS.lock() = props;
    let mut all = ALL.lock();
    for &(id, phys) in &m.its {
        match service(id, phys, rdist, rdist_phys) {
            Some(i) => all.push(i),
            None => crate::klog!("\x1b[31mgic: the translation service at {:#x} does not answer\x1b[0m", phys),
        }
    }
    !all.is_empty()
}

fn service(id: u32, phys: u64, rdist: u64, rdist_phys: u64) -> Option<Its> {
    crate::mm::paging::map_phys(phys, 0x20000, true);
    let regs = phys_to_virt(phys) as u64;
    wr(regs, rd(regs) & !1);
    for i in 0.. { if rd(regs) >> 31 != 0 { break; } if i > 10_000_000 { return None; } core::hint::spin_loop(); }
    let t = rd64(regs + 8);
    let target = if t & 1 << 19 != 0 { rdist_phys >> 16 } else { rd64(rdist + 8) >> 8 & 0xffff } << 16;
    let mut its = Its { id, phys, regs, queue: run(1)?, at: 0, devices: 0, per: 0, limit: 0, entry: (t >> 4 & 15) + 1, target, known: Vec::new() };
    let ids = (t >> 13 & 31) + 1;
    for i in 0..8 {
        let reg = regs + 0x100 + i * 8;
        let was = rd64(reg);
        let (kind, size) = (was >> 56 & 7, (was >> 48 & 31) + 1);
        if kind != 1 && kind != 4 { continue; }
        let table = run(1)?;
        // pages of 64 KiB, or the largest the service has
        let mut page = 0;
        for p in [2u64, 1, 0] { wr64(reg, p << 8); if rd64(reg) >> 8 & 3 == p { page = p; break; } }
        let bytes = [4096u64, 16384, 65536][page as usize];
        let mut v = 1 << 63 | table | page << 8 | (RUN / bytes - 1);
        if kind == 1 {
            its.devices = table;
            its.limit = RUN / size;
            // more devices than one piece has room for: a table of pieces
            if 1u64 << ids > its.limit && page == 2 {
                wr64(reg, 1 << 62 | page << 8);
                if rd64(reg) & 1 << 62 != 0 { v |= 1 << 62; its.per = RUN / size; its.limit = its.per * (RUN / 8); }
            }
            its.limit = its.limit.min(1 << ids);
        }
        set_base(reg, v, 7 << 59, 1 << 59);
    }
    set_base(regs + 0x80, 1 << 63 | its.queue | 15, 7 << 59, 1 << 59);
    wr64(regs + 0x88, 0);
    wr(regs, rd(regs) | 1);
    // collection 0 is the first processor
    its.command([0x09, 0, 1 << 63 | target, 0]) .then_some(())?;
    its.command([0x0D, 0, 0, 0]).then_some(())?;
    Some(its)
}

impl Its {
    /// Give the service a command and wait until it is done.
    fn command(&mut self, c: [u64; 4]) -> bool {
        for c in [c, [0x05, 0, self.target, 0]] {
            for (i, w) in c.iter().enumerate() { put(self.queue + self.at + i as u64 * 8, *w); }
            publish(self.queue + self.at, 32);
            self.at = (self.at + 32) % RUN;
        }
        wr64(self.regs + 0x88, self.at);
        for _ in 0..10_000_000 {
            let r = rd64(self.regs + 0x90);
            if r & 1 != 0 { crate::klog!("\x1b[31mgic: the translation service refuses command {:#x}\x1b[0m", c[0]); wr64(self.regs + 0x88, self.at | 1); return false; }
            if r & 0xf_ffe0 == self.at { return true; }
            core::hint::spin_loop();
        }
        false
    }

    /// Make a device known.
    fn device(&mut self, dev: u32) -> bool {
        if self.known.iter().any(|k| k.0 == dev) { return true; }
        if dev as u64 >= self.limit { return false; }
        if self.per != 0 {
            let slot = self.devices + dev as u64 / self.per * 8;
            if rd64(phys_to_virt(slot) as u64) >> 63 == 0 {
                let Some(piece) = run(1) else { return false };
                put(slot, piece | 1 << 63);
                publish(slot, 8);
            }
        }
        // (EVENTS entries of at most 16 bytes)
        let Some(table) = pmm::alloc_reserve_zeroed() else { return false };
        publish(table, 4096);
        if self.entry * EVENTS as u64 > 4096 || !self.command([0x08 | (dev as u64) << 32, EVENTS.trailing_zeros() as u64 - 1, 1 << 63 | table, 0]) { return false; }
        self.known.push((dev, 0));
        true
    }
}

/// A message with which PCI function `rid` raises `vector`: where, what.
pub fn message(vector: u8, rid: u32) -> Option<(u64, u32)> {
    let (id, dev) = tables::translate(rid);
    let mut all = ALL.lock();
    let n = match id { Some(id) => all.iter().position(|i| i.id == id)?, None => 0 };
    let its = all.get_mut(n)?;
    if !its.device(dev) { return None; }
    let mut given = GIVEN.lock();
    let at = (its.phys + 0x1_0040, 0);
    if let Some(g) = given.iter().find(|g| g.0 == vector && g.1 == n && g.2 == dev) { return Some((at.0, g.3)); }
    if let Some(i) = given.iter().position(|g| g.0 == vector) {
        // the vector was another device's
        let (_, m, d, e) = given.swap_remove(i);
        let i = if m == n { &mut *its } else { return None };
        i.command([0x0F | (d as u64) << 32, e as u64, 0, 0]);
    }
    let event = (0..EVENTS).find(|e| !given.iter().any(|g| g.1 == n && g.2 == dev && g.3 == *e))?;
    let props = *PROPS.lock();
    unsafe { core::ptr::write_volatile(phys_to_virt(props).cast::<u8>().add(vector as usize), 0xa3); } // on, our one priority
    publish(props + vector as u64, 1);
    if !its.command([0x0A | (dev as u64) << 32, event as u64 | ((FIRST + vector as u32) as u64) << 32, 0, 0]) { return None; }
    if !its.command([0x0C | (dev as u64) << 32, event as u64, 0, 0]) { return None; }
    given.push((vector, n, dev, event));
    Some((at.0, event))
}
