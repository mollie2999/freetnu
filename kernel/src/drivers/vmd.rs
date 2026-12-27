//! Intel's Volume Management Device ("RST", "VMD" in the firmware's setup; on by
//! default in most laptops since the 11th generation): a device that keeps the
//! ports of the NVMe drives to itself. It has three windows: the configuration
//! registers of a PCI domain of its own (1 MiB for each bus), the room for the
//! registers of the devices in it, and one for its table of interrupts.
//!
//! The domain is shown here as more buses of the only one there is, at numbers
//! nobody uses (pci.rs, `Window`): a drive behind it is then a drive like others.
//! Interrupts of what is behind it arrive as VMD's own, which nobody takes: the
//! drivers of disks ask instead of waiting for them (nvme.rs, ahci.rs).
use super::pci::{self, PciDevice, Window};
use super::pciroom::{bars, read, write, Bar};
use alloc::{format, vec::Vec};

/// Everything Intel has called so: servers (Skylake, Ice Lake), then Tiger Lake
/// and its successors.
pub fn is(d: &PciDevice) -> bool {
    d.vendor == 0x8086 && matches!(d.device, 0x201D | 0x28C0 | 0x9A0B | 0x467F | 0x4C3D | 0xA77F | 0x7D0B | 0xAD0B | 0xB06F | 0xB07F | 0xB60B)
}

const MIB: u64 = 1 << 20;

pub fn probe() {
    let devs: Vec<PciDevice> = pci::DEVICES.lock().iter().filter(|d| is(d)).cloned().collect();
    for d in devs { attach(&d); }
}

fn attach(d: &PciDevice) {
    let at = format!("vmd {:02x}:{:02x}.{}", d.bus, d.dev, d.func);
    if super::gpu::power_state(d).unwrap_or(0) != 0 { super::gpu::set_power(d, 0); }
    let all = bars(d);
    let get = |r: u8| all.iter().find(|b| b.reg == r && b.at != 0).map(|b| (b.at, b.size));
    let (Some((config, len)), Some((room, size))) = (get(0x10), get(0x18)) else { crate::klog!("{}: the firmware gave it no room", at); return };
    write(d, 4, read(d, 4) & 0xFFFF | 6);
    // The first bus of the domain, if it does not have all of them (bit 0 of 0x40).
    let first = if d.device != 0x201D && read(d, 0x40) & 1 != 0 { match read(d, 0x44) >> 8 & 3 { 1 => 128, 2 => 224, _ => 0 } } else { 0 };
    let Some(w) = pci::add_window(config, first, (len / MIB).min(16) as u8) else { crate::klog!("{}: no bus numbers left for what is behind it", at); return };
    let mut b = Build { w, next: w.at, cur: room, end: room + size, found: Vec::new(), full: 0 };
    b.bus(w.at, 32, 0);
    let ports = b.found.iter().filter(|d| (d.class, d.subclass) == (6, 4)).count();
    crate::klog!("{}: {} ports and {} devices behind it, from bus {:02x} on", at, ports, b.found.len() - ports, w.at);
    if b.full != 0 { crate::klog!("{}: no room for the registers of {} devices", at, b.full); }
    pci::DEVICES.lock().extend(b.found);
}

/// What a bridge is on PCI Express (4 a port of the root, 5 the upper end of a switch, 6 a lower one).
fn port_kind(d: &PciDevice) -> Option<u32> {
    if read(d, 4) & 1 << 20 == 0 { return None; }
    let mut p = read(d, 0x34) as u8 & 0xFC;
    for _ in 0..48 {
        if p < 0x40 { break; }
        let c = read(d, p);
        if c & 0xFF == 0x10 { return Some(c >> 20 & 0xF); }
        p = (c >> 8) as u8 & 0xFC;
    }
    None
}

struct Build { w: Window, next: u8, cur: u64, end: u64, found: Vec<PciDevice>, full: usize }

impl Build {
    /// What is on a bus: numbers for the buses below it, then addresses, the
    /// largest first. The firmware's own are not kept: what it has set up of the
    /// domain is only what it needed itself.
    fn bus(&mut self, bus: u8, devs: u8, depth: u8) {
        let mut ports = Vec::new();
        let mut need: Vec<(PciDevice, Bar)> = Vec::new();
        for dev in 0..devs {
            for func in 0..8 {
                let Some(d) = pci::look(bus, dev, func) else { if func == 0 { break } else { continue } };
                let kind = read(&d, 0x0C) >> 16;
                self.found.push(d);
                write(&d, 4, read(&d, 4) & 0xFFFF & !7);
                need.extend(bars(&d).into_iter().map(|b| (d, b)));
                if kind & 0x7F == 1 { ports.push(d); }
                if func == 0 && kind & 0x80 == 0 { break; }
            }
        }
        need.sort_by(|a, b| b.1.size.cmp(&a.1.size));
        for (d, b) in need {
            let size = b.size.max(4096);
            let at = (self.cur + size - 1) & !(size - 1);
            if at + size > self.end { self.full += 1; write(&d, b.reg, 0); if b.wide { write(&d, b.reg + 4, 0); } continue; }
            write(&d, b.reg, at as u32);
            if b.wide { write(&d, b.reg + 4, (at >> 32) as u32); }
            self.cur = at + size;
        }
        for d in &ports {
            // no window for ports nor for memory that may be read ahead
            write(d, 0x1C, read(d, 0x1C) & 0xFFFF_0000 | 0x00F0); write(d, 0x24, 0x0000_FFF0); write(d, 0x28, 0); write(d, 0x2C, 0);
            if self.next as u16 + 1 >= self.w.at as u16 + self.w.count as u16 || depth > 3 { write(d, 0x18, read(d, 0x18) & 0xFF00_0000); write(d, 0x20, 0x0000_FFF0); continue; }
            self.next += 1;
            let below = self.next;
            let last = self.w.at + (self.w.count - 1);
            write(d, 0x18, read(d, 0x18) & 0xFF00_0000 | (last as u32) << 16 | (below as u32) << 8 | bus as u32);
            let from = (self.cur + MIB - 1) & !(MIB - 1);
            let n = self.found.len();
            self.cur = from;
            // (a port of PCI Express has one device below it, which may answer to all numbers)
            self.bus(below, if matches!(port_kind(d), Some(4 | 6)) { 1 } else { 32 }, depth + 1);
            write(d, 0x18, read(d, 0x18) & 0xFF00_0000 | (self.next as u32) << 16 | (below as u32) << 8 | bus as u32);
            let to = (self.cur + MIB - 1) & !(MIB - 1);
            if self.found.len() == n || to == from || to > self.end || to > 1 << 32 { write(d, 0x20, 0x0000_FFF0); self.cur = from; }
            else { write(d, 0x20, (to - 1) as u32 & 0xFFF0_0000 | (from >> 16) as u32 & 0xFFF0); self.cur = to; }
            write(d, 4, read(d, 4) & 0xFFFF | 6);
        }
    }
}
