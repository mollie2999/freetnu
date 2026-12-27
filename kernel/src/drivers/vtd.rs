//! Intel VT-d, switched off. Firmware may hand the machine over with the
//! remapping of DMA still on ("Kernel DMA Protection", "Control IOMMU Pre-boot
//! Behavior"): then no device reaches memory that the firmware has not opened
//! for it. Nothing says so: USB finds no keyboard and no mouse, a network card
//! has a link and never receives a frame. The same units may also turn away
//! interrupts in the ordinary format. This kernel has no tables for them, so
//! what is on goes off, before the first driver starts.
use super::aml::host::{mem_read, table};
use crate::arch::pit;
use crate::mm::{paging::map_phys, phys_to_virt};
use alloc::{format, string::String, vec::Vec};
use core::ptr::{read_volatile, write_volatile};

const GCMD: u64 = 0x18;
const GSTS: u64 = 0x1C;
const FSTS: u64 = 0x34;
const PMEN: u64 = 0x64;
const IQH: u64 = 0x80;
const IQT: u64 = 0x88;
const TE: u32 = 1 << 31;
const QIE: u32 = 1 << 26;
const IRE: u32 = 1 << 25;
/// what is a state and not an order for once (SRTP, SFL, WBF, SIRTP)
const LASTING: u32 = 0x96FF_FFFF;

static SAID: spin::Mutex<String> = spin::Mutex::new(String::new());

fn rd(b: u64, r: u64) -> u32 { unsafe { read_volatile((phys_to_virt(b) as u64 + r) as *const u32) } }
fn wr(b: u64, r: u64, v: u32) { unsafe { write_volatile((phys_to_virt(b) as u64 + r) as *mut u32, v) } }
fn wait(f: impl Fn() -> bool) -> bool {
    let t = pit::uptime_us();
    while pit::uptime_us() - t < 100_000 { if f() { return true; } core::hint::spin_loop(); }
    false
}

/// The units of the DMAR table: where their registers are.
fn units() -> Vec<u64> {
    let mut v = Vec::new();
    let Some((t, len)) = table(b"DMAR") else { return v };
    let mut o = 48;
    while o + 16 <= len {
        let (kind, n) = (mem_read(t + o, 2), mem_read(t + o + 2, 2));
        if n < 4 { break; }
        let base = mem_read(t + o + 8, 8);
        if kind == 0 && n >= 16 && base != 0 && base & 0xFFF == 0 && !v.contains(&base) { v.push(base); }
        o += n;
    }
    v
}

fn off(b: u64, bit: u32) -> bool {
    if rd(b, GSTS) & bit == 0 { return true; }
    wr(b, GCMD, rd(b, GSTS) & LASTING & !bit);
    wait(|| rd(b, GSTS) & bit == 0)
}

/// Every unit off (at boot, and again after a suspend to RAM).
pub fn quiet() {
    if crate::cmdline_arg("vtd") == Some("keep") { crate::klog!("vt-d: left as the firmware has it (vtd=keep)"); return; }
    let all = units();
    let mut on = Vec::new();
    for (i, &b) in all.iter().enumerate() {
        map_phys(b, 0x1000, true);
        if rd(b, 0) == !0 || rd(b, 0) == 0 { continue; } // (hidden, or no power)
        let was = rd(b, GSTS);
        let (faults, guard) = (rd(b, FSTS), if rd(b, 8) & 0x60 != 0 { rd(b, PMEN) } else { 0 });
        if was & (TE | IRE | QIE) == 0 && guard & (1 << 31) == 0 && guard & 1 == 0 { continue; }
        let mut ok = off(b, TE) & off(b, IRE);
        if was & QIE != 0 { wait(|| rd(b, IQH) & 0x7FFF0 == rd(b, IQT) & 0x7FFF0); ok &= off(b, QIE); }
        if guard & (1 << 31) != 0 || guard & 1 != 0 { wr(b, PMEN, guard & !(1 << 31)); ok &= wait(|| rd(b, PMEN) & 1 == 0); }
        let mut what = Vec::new();
        for (bit, n) in [(TE, "DMA"), (IRE, "interrupts"), (QIE, "queue")] { if was & bit != 0 { what.push(n); } }
        if guard & 1 != 0 || guard & (1 << 31) != 0 { what.push("protected memory"); }
        on.push(format!("unit {} ({:#x}): {}{}{}", i, b, what.join(", "), if ok { " off" } else { " could NOT be switched off" }, if faults & 2 != 0 { ", it had turned devices away" } else { "" }));
    }
    let s = if all.is_empty() { String::from("none") } else if on.is_empty() { format!("{} units, all off", all.len()) } else { format!("{} units, left on by the firmware: {}", all.len(), on.join("; ")) };
    crate::klog!("vt-d: {}", s);
    *SAID.lock() = s;
}

/// For /proc/driver/usb.
pub fn report() -> String { SAID.lock().clone() }
