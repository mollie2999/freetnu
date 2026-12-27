//! PCI enumeration through the legacy configuration mechanism (0xCF8/0xCFC),
//! or where there are no ports through memory.
#[cfg(target_arch = "x86_64")]
use crate::arch::cpu::{inl, outl};
#[cfg(not(target_arch = "x86_64"))]
use crate::arch::cpu::{mmio_read, mmio_write};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

#[derive(Clone, Copy, Debug)]
pub struct PciDevice {
    pub bus: u8, pub dev: u8, pub func: u8,
    pub vendor: u16, pub device: u16,
    pub class: u8, pub subclass: u8, pub prog_if: u8,
}

pub static DEVICES: Mutex<Vec<PciDevice>> = Mutex::new(Vec::new());

#[cfg(target_arch = "x86_64")]
fn own_read(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    let addr = 0x8000_0000u32 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC);
    unsafe { outl(0xCF8, addr); inl(0xCFC) }
}
#[cfg(target_arch = "x86_64")]
fn own_write(bus: u8, dev: u8, func: u8, off: u8, v: u32) {
    let addr = 0x8000_0000u32 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC);
    unsafe { outl(0xCF8, addr); outl(0xCFC, v) }
}

/// (without a PC's ports all of them are in memory)
#[cfg(not(target_arch = "x86_64"))]
fn own_read(bus: u8, dev: u8, func: u8, off: u8) -> u32 { own_ecam(bus, dev, func).map_or(!0, |p| unsafe { mmio_read(crate::mm::phys_to_virt(p + (off & 0xFC) as u64) as *const u32) }) }
#[cfg(not(target_arch = "x86_64"))]
fn own_write(bus: u8, dev: u8, func: u8, off: u8, v: u32) { if let Some(p) = own_ecam(bus, dev, func) { unsafe { mmio_write(crate::mm::phys_to_virt(p + (off & 0xFC) as u64) as *mut u32, v) } } }

/// Buses of a PCI domain that is reached through a device (vmd.rs), at numbers
/// that no other bus has: `count` from `at` on. In the domain the first of them
/// is `first`; its configuration registers are in memory from `base` on.
#[derive(Clone, Copy, Debug)]
pub struct Window { pub base: u64, pub first: u8, pub at: u8, pub count: u8 }
static WINDOWS: Mutex<Vec<Window>> = Mutex::new(Vec::new());
static WINDOWED: AtomicBool = AtomicBool::new(false);

fn window(bus: u8) -> Option<Window> {
    if !WINDOWED.load(Ordering::Relaxed) { return None; }
    WINDOWS.lock().iter().find(|w| bus >= w.at && bus - w.at < w.count).copied()
}

/// Numbers for `count` buses of a domain; fewer if there are not so many in a row.
pub fn add_window(base: u64, first: u8, count: u8) -> Option<Window> {
    let mut used = [false; 256];
    used[0] = true;
    for d in DEVICES.lock().iter() {
        used[d.bus as usize] = true;
        if (d.class, d.subclass) == (6, 4) { let r = read32(d.bus, d.dev, d.func, 0x18); for b in r >> 8 & 0xFF..=r >> 16 & 0xFF { used[b as usize] = true; } }
    }
    for w in WINDOWS.lock().iter() { for b in 0..w.count { used[(w.at + b) as usize] = true; } }
    let (mut n, mut at) = (0u8, 0u8);
    for b in (1..=255u8).rev() { if used[b as usize] { if n >= 2 { break; } n = 0; continue; } n += 1; at = b; if n == count { break; } }
    if n < 2 { return None; }
    let w = Window { base, first, at, count: n };
    WINDOWS.lock().push(w);
    WINDOWED.store(true, Ordering::Relaxed);
    Some(w)
}

/// The function at an address, if there is one.
pub fn look(bus: u8, dev: u8, func: u8) -> Option<PciDevice> {
    let id = read32(bus, dev, func, 0);
    if id & 0xFFFF == 0xFFFF || id == 0 { return None; }
    let cls = read32(bus, dev, func, 0x08);
    Some(PciDevice { bus, dev, func, vendor: id as u16, device: (id >> 16) as u16, class: (cls >> 24) as u8, subclass: (cls >> 16) as u8, prog_if: (cls >> 8) as u8 })
}

/// The bus numbers a bridge in a window has in its registers are the domain's.
fn renumber(w: &Window, bus: u8, dev: u8, func: u8, v: u32, by: u8) -> u32 {
    if (in_window(w, bus, dev, func, 0x0C) >> 16) & 0x7F != 1 { return v; }
    let n = |i: u32| { let b = (v >> i) as u8; if v & 0xFF_FF00 == 0 { b as u32 } else { b.wrapping_add(by) as u32 } };
    v & 0xFF00_0000 | n(16) << 16 | n(8) << 8 | n(0)
}
fn in_window(w: &Window, bus: u8, dev: u8, func: u8, off: u16) -> u32 {
    let Some(p) = window_place(w, bus, dev, func) else { return !0 };
    unsafe { core::ptr::read_volatile(crate::mm::phys_to_virt(p + (off & 0xFFC) as u64) as *const u32) }
}
fn window_place(w: &Window, bus: u8, dev: u8, func: u8) -> Option<u64> {
    if dev > 31 || func > 7 { return None; }
    let p = w.base + (((bus - w.at) as u64) << 20 | (dev as u64) << 15 | (func as u64) << 12);
    crate::mm::paging::map_phys(p, 4096, true);
    Some(p)
}

fn raw_read(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    let Some(w) = window(bus) else { return own_read(bus, dev, func, off) };
    let v = in_window(&w, bus, dev, func, off as u16);
    if off & 0xFC == 0x18 { renumber(&w, bus, dev, func, v, w.at.wrapping_sub(w.first)) } else { v }
}
fn raw_write(bus: u8, dev: u8, func: u8, off: u8, v: u32) {
    let Some(w) = window(bus) else { return own_write(bus, dev, func, off, v) };
    let v = if off & 0xFC == 0x18 { renumber(&w, bus, dev, func, v, w.first.wrapping_sub(w.at)) } else { v };
    if let Some(p) = window_place(&w, bus, dev, func) {
        let p = crate::mm::phys_to_virt(p + (off & 0xFC) as u64) as *mut u32;
        // (read back: what comes next may already need it)
        unsafe { core::ptr::write_volatile(p, v); core::ptr::read_volatile(p); }
    }
}

pub fn read32(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    if let Some(m) = masked(bus, dev, func, off) {
        return match m { Mask::Value(v) => v, Mask::At((b, d, f), r) => raw_read(b, d, f, r) };
    }
    raw_read(bus, dev, func, off)
}

pub fn write32(bus: u8, dev: u8, func: u8, off: u8, v: u32) {
    match masked(bus, dev, func, off) {
        Some(Mask::At((b, d, f), r)) => raw_write(b, d, f, r, v),
        Some(Mask::Value(_)) => {}
        None => raw_write(bus, dev, func, off, v),
    }
}

/// The registers of PCI Express from 0x100 on are only reached through
/// memory, where the firmware's MCFG table says: 4 KiB for each function.
/// (address of bus 0, first bus, last bus)
static ECAM: spin::Once<Option<(u64, u8, u8)>> = spin::Once::new();

fn ecam(bus: u8, dev: u8, func: u8) -> Option<u64> {
    match window(bus) { Some(w) => window_place(&w, bus, dev, func), None => own_ecam(bus, dev, func) }
}

fn own_ecam(bus: u8, dev: u8, func: u8) -> Option<u64> {
    let (base, first, last) = (*ECAM.call_once(find_ecam))?;
    if bus < first || bus > last { return None; }
    let p = base + ((bus as u64) << 20 | (dev as u64) << 15 | (func as u64) << 12);
    crate::mm::paging::map_phys(p, 4096, true);
    Some(p)
}

fn find_ecam() -> Option<(u64, u8, u8)> {
    let (t, len) = super::aml::host::table(b"MCFG")?;
    let n = |o: u64, k: usize| super::aml::host::mem_read(t + o, k);
    for e in (44..len.saturating_sub(15)).step_by(16) {
        let (base, segment, first, last) = (n(e, 8), n(e + 8, 2), n(e + 10, 1) as u8, n(e + 11, 1) as u8);
        if base == 0 || segment != 0 || first != 0 { continue; }
        #[cfg(not(target_arch = "x86_64"))]
        return Some((base, first, last));
        // it must show the same device as the ports do
        crate::mm::paging::map_phys(base, 4096, true);
        let v = unsafe { core::ptr::read_volatile(crate::mm::phys_to_virt(base) as *const u32) };
        if v != raw_read(0, 0, 0, 0) { crate::klog!("pci: MCFG at {:#x} shows {:08x} for 00:00.0: not used", base, v); continue; }
        return Some((base, first, last));
    }
    None
}

/// Any of the 4096 bytes of configuration registers. What cannot be reached
/// reads as ones, as a register that does not exist.
pub fn read_ext(bus: u8, dev: u8, func: u8, off: u16) -> u32 {
    if off < 0x100 { return read32(bus, dev, func, off as u8); }
    if off > 0xFFC || MASKS.get().is_some_and(|m| m.iter().any(|(a, ..)| *a == (bus, dev, func))) { return !0; }
    ecam(bus, dev, func).map_or(!0, |p| unsafe { core::ptr::read_volatile(crate::mm::phys_to_virt(p + (off & 0xFFC) as u64) as *const u32) })
}
pub fn write_ext(bus: u8, dev: u8, func: u8, off: u16, v: u32) {
    if off < 0x100 { return write32(bus, dev, func, off as u8, v); }
    if off > 0xFFC || MASKS.get().is_some_and(|m| m.iter().any(|(a, ..)| *a == (bus, dev, func))) { return; }
    if let Some(p) = ecam(bus, dev, func) { unsafe { core::ptr::write_volatile(crate::mm::phys_to_virt(p + (off & 0xFFC) as u64) as *mut u32, v) } }
}

/// Configuration registers that answer something else, for driver tests: the
/// host of a virtual machine (nobody else) can dress a memory card of QEMU's
/// up as a device it does not have (tests/qemu/fakepci.py). In
/// opt/freetnu.pcimask, a line `BB:DD.F REG VALUE` or `BB:DD.F REG @BB:DD.F
/// REG` (a base address may be followed by an offset to it) for each, all hexadecimal; `BB:DD.F poke OFFSET VALUE` writes to the
/// memory behind its first BAR.
#[derive(Clone, Copy)]
enum Mask { Value(u32), At((u8, u8, u8), u8) }
static MASKS: spin::Once<Vec<((u8, u8, u8), u8, Mask)>> = spin::Once::new();

fn masked(bus: u8, dev: u8, func: u8, off: u8) -> Option<Mask> {
    let m = MASKS.get()?;
    if m.is_empty() { return None; }
    m.iter().find(|(a, r, _)| *a == (bus, dev, func) && *r == off & 0xFC).map(|(_, _, m)| *m)
}

fn read_masks() -> Vec<((u8, u8, u8), u8, Mask)> {
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    let place = |s: &str| {
        let (b, r) = s.split_once(':')?;
        let (d, f) = r.split_once('.')?;
        Some((hex(b)? as u8, hex(d)? as u8, hex(f)? as u8))
    };
    let Some(t) = super::fwcfg::file("opt/freetnu.pcimask") else { return Vec::new() };
    core::str::from_utf8(&t).unwrap_or("").lines().filter_map(|l| {
        let mut w = l.split_whitespace();
        let (at, reg) = (place(w.next()?)?, w.next()?);
        if reg == "poke" {
            let bar = (raw_read(at.0, at.1, at.2, 0x14) as u64) << 32 | (raw_read(at.0, at.1, at.2, 0x10) & !15) as u64;
            raw_write(at.0, at.1, at.2, 4, raw_read(at.0, at.1, at.2, 4) | 6);
            let p = bar + hex(w.next()?)? as u64;
            crate::mm::paging::map_phys(p, 4, true);
            unsafe { core::ptr::write_volatile(crate::mm::phys_to_virt(p) as *mut u32, hex(w.next()?)?) }
            return None;
        }
        let (reg, v) = (hex(reg)? as u8, w.next()?);
        Some((at, reg, match v.strip_prefix('@') { Some(o) => {
            let (p, r) = (place(o)?, hex(w.next()?)? as u8);
            match w.next().and_then(hex) { Some(add) => Mask::Value((raw_read(p.0, p.1, p.2, r) & !15).wrapping_add(add)), None => Mask::At(p, r) }
        } None => Mask::Value(hex(v)?) }))
    }).collect()
}

pub fn class_name(c: u8, s: u8, p: u8) -> &'static str {
    match (c, s, p) {
        (0x01, 0x01, _) => "IDE controller",
        (0x01, 0x06, _) => "SATA controller (AHCI)",
        (0x01, 0x08, _) => "NVMe controller",
        (0x01, _, _) => "Storage controller",
        (0x02, 0x00, _) => "Ethernet controller",
        (0x02, 0x80, _) => "Network controller",
        (0x02, _, _) => "Network controller",
        (0x03, _, _) => "VGA compatible controller",
        (0x04, 0x03, _) => "Audio device",
        (0x04, _, _) => "Multimedia controller",
        (0x06, 0x00, _) => "Host bridge",
        (0x06, 0x01, _) => "ISA bridge",
        (0x06, 0x04, _) => "PCI bridge",
        (0x06, _, _) => "Bridge",
        (0x0C, 0x03, 0x00) => "USB controller (UHCI)",
        (0x0C, 0x03, 0x10) => "USB controller (OHCI)",
        (0x0C, 0x03, 0x20) => "USB controller (EHCI)",
        (0x0C, 0x03, 0x30) => "USB controller (xHCI)",
        (0x0C, 0x05, _) => "SMBus",
        (0x08, _, _) => "System peripheral",
        (0x11, _, _) => "Signal processing controller",
        _ => "Unclassified device",
    }
}

pub fn scan() -> usize {
    if MASKS.call_once(read_masks).len() != 0 { crate::klog!("pci: the virtual machine's host masks configuration registers (driver test)"); }
    let mut list = Vec::new();
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            let id = read32(bus, dev, 0, 0);
            if id & 0xFFFF == 0xFFFF { continue; }
            let hdr = (read32(bus, dev, 0, 0x0C) >> 16) as u8;
            let nf = if hdr & 0x80 != 0 { 8 } else { 1 };
            for func in 0..nf {
                let id = read32(bus, dev, func, 0);
                if id & 0xFFFF == 0xFFFF { continue; }
                let cls = read32(bus, dev, func, 0x08);
                list.push(PciDevice {
                    bus, dev, func,
                    vendor: id as u16, device: (id >> 16) as u16,
                    class: (cls >> 24) as u8, subclass: (cls >> 16) as u8, prog_if: (cls >> 8) as u8,
                });
            }
        }
    }
    // A port passes on what its device writes to memory, and with it the
    // device's interrupts, only if it may master the bus itself. Firmware
    // leaves that off above devices it had no use for: a network card that
    // nobody starts from finds its cable, and never receives a frame.
    let mut woken = 0;
    for d in list.iter().filter(|d| (d.class, d.subclass) == (6, 4)) {
        if (read32(d.bus, d.dev, d.func, 0x0C) >> 16) & 0x7F != 1 || (read32(d.bus, d.dev, d.func, 0x18) >> 8) & 0xFF == 0 { continue; }
        let c = read32(d.bus, d.dev, d.func, 4) & 0xFFFF;
        if c & 6 != 6 { write32(d.bus, d.dev, d.func, 4, c | 6); woken += 1; }
    }
    if woken != 0 { crate::klog!("pci: {} bridges did not pass on what their devices write: they do now", woken); }
    let n = list.len();
    *DEVICES.lock() = list;
    n
}

/// Configuration space of every function, for suspend to RAM.
pub fn save() -> Vec<(PciDevice, [u32; 64])> {
    DEVICES.lock().iter().map(|d| (*d, core::array::from_fn(|i| read32(d.bus, d.dev, d.func, i as u8 * 4)))).collect()
}

/// The registers of the chipset's own bridge (LPC, eSPI) as they were: some
/// firmware forgets after a suspend to RAM where the ports of the power
/// management are. Only asked for when they do not answer.
pub fn restore_chipset(all: &[(PciDevice, [u32; 64])]) {
    for (d, c) in all {
        if (d.bus, d.class, d.subclass) != (0, 6, 1) { continue; }
        for i in 16..64 {
            let off = i as u8 * 4;
            if read32(d.bus, d.dev, d.func, off) != c[i] { write32(d.bus, d.dev, d.func, off, c[i]); }
        }
    }
}

/// Was the function in D3 when its registers were read?
fn asleep(c: &[u32; 64]) -> bool {
    if c[1] & 1 << 20 == 0 { return false; }
    let mut p = (c[13] & 0xFC) as usize;
    for _ in 0..48 {
        if p < 0x40 { break; }
        if c[p / 4] & 0xFF == 1 { return p + 4 < 256 && c[p / 4 + 1] & 3 == 3; }
        p = (c[p / 4] >> 8 & 0xFC) as usize;
    }
    false
}

/// Write back what is different: power state first, then the header from its
/// end (base addresses before the command register), then the capabilities
/// that hold settings. Bridges come before what is behind them (the list is
/// sorted by bus).
pub fn restore(all: &[(PciDevice, [u32; 64])]) {
    for (d, c) in all {
        let put = |off: u8, v: u32| if read32(d.bus, d.dev, d.func, off) != v { write32(d.bus, d.dev, d.func, off, v); };
        // (what slept before the machine did sleeps on: a GPU that is switched
        // off, and its port, which would switch it on. pcipower.rs has what they
        // need when somebody wakes them)
        if c[0] & 0xFFFF == 0xFFFF || asleep(c) { continue; }
        if read32(d.bus, d.dev, d.func, 0) != c[0] { crate::klog!("pci {:02x}:{:02x}.{}: not there after the suspend", d.bus, d.dev, d.func); continue; }
        if super::gpu::power_state(d).unwrap_or(0) != 0 { super::gpu::set_power(d, 0); }
        let bridge = (c[3] >> 16) & 0x7F == 1;
        for i in (1..16).rev() {
            let off = i as u8 * 4;
            match off {
                0x04 => write32(d.bus, d.dev, d.func, off, c[i] & 0xFFFF),
                // (a bridge's secondary status is write 1 to clear)
                0x1C if bridge => write32(d.bus, d.dev, d.func, off, c[i] & 0xFFFF),
                0x08 => {}
                _ => put(off, c[i]),
            }
        }
        if c[1] & (1 << 20) == 0 { continue; }
        let mut p = (c[13] & 0xFC) as usize;
        for _ in 0..48 {
            if p < 0x40 { break; }
            let v = c[p / 4];
            let at = |o: usize| (p + o < 256).then(|| (p as u8 + o as u8, c[(p + o) / 4]));
            match v & 0xFF {
                0x05 => {
                    // MSI: address and data, then the control word
                    for o in [4usize, 8, 12, 16] { if let Some((r, x)) = at(o) { put(r, x); } }
                    put(p as u8, v);
                }
                0x11 => put(p as u8, v),
                0x10 => {
                    // PCI Express: the control halves (device, link, slot, root, and
                    // their second registers); the status halves are write 1 to clear
                    let ver = (v >> 16) & 0xF;
                    for o in [0x08usize, 0x10, 0x18, 0x1C, 0x28, 0x30, 0x38] {
                        if ver < 2 && o >= 0x28 { break; }
                        if let Some((r, x)) = at(o) {
                            let x = if o == 0x10 { x & !(1 << 5) } else { x };
                            if read32(d.bus, d.dev, d.func, r) & 0xFFFF != x & 0xFFFF { write32(d.bus, d.dev, d.func, r, x & 0xFFFF); }
                        }
                    }
                }
                _ => {}
            }
            p = ((v >> 8) & 0xFC) as usize;
        }
    }
}
