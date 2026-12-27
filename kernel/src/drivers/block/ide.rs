//! IDE: hard disks and CD drives with the wide ribbon cable, and SATA ones behind a
//! controller that the firmware setup has put into "IDE" or "legacy" mode.
//!
//! Two channels with two drives each, one command at a time, polled. Data go
//! by bus-master DMA where the drive and the firmware agreed on a mode, word
//! by word otherwise. (The timings of the ribbon cable are those the firmware
//! has set.)
use super::{ident, register, Disk};
use crate::arch::{cpu, pit};
use crate::drivers::pci::{self, PciDevice};
use crate::mm::{phys_to_virt, pmm};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use spin::Mutex;

const XFER: usize = 64 * 1024;
const BSY: u8 = 0x80; const DF: u8 = 0x20; const DRQ: u8 = 0x08; const ERR: u8 = 0x01;

/// I/O ports of a channel: commands, control, bus master (0: none). `mem`: the buffer, on a
/// 64 KiB boundary (DMA crosses none), and behind it a page for the descriptor.
struct Channel { io: u16, ctl: u16, bm: u16, mem: u64, unit: u8 }

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let start = pit::uptime_us();
    while pit::uptime_us() - start < ms * 1000 { if f() { return true; } crate::arch::smp::serve(); core::hint::spin_loop(); }
    f()
}

pub fn probe() {
    let devs: alloc::vec::Vec<PciDevice> = pci::DEVICES.lock().iter().filter(|d| d.class == 0x01 && d.subclass == 0x01).cloned().collect();
    for d in devs { crate::guard::run("IDE controller", || attach(&d)); }
}

fn attach(d: &PciDevice) {
    let rd = |r: u8| pci::read32(d.bus, d.dev, d.func, r);
    pci::write32(d.bus, d.dev, d.func, 4, rd(4) & 0xFFFF | 5);
    let port = |r: u8| { let v = rd(r); if v & 1 != 0 { (v & 0xFFFC) as u16 } else { 0 } };
    let bm = if d.prog_if & 0x80 != 0 { port(0x20) } else { 0 };
    crate::klog!("ide {:02x}:{:02x}.{}: {}", d.bus, d.dev, d.func, if bm != 0 { "DMA" } else { "no DMA" });
    for c in 0..2u16 {
        // at the addresses of 1984, or where PCI has put them
        let (io, ctl) = if d.prog_if & 1 << (2 * c) != 0 { (port(0x10 + 8 * c as u8), port(0x14 + 8 * c as u8).wrapping_add(2)) } else if c == 0 { (0x1F0, 0x3F6) } else { (0x170, 0x376) };
        if io == 0 || ctl == 2 { continue; }
        let Some(mem) = pmm::low_alloc(1 + XFER / 4096, 16) else { return };
        let ch = Arc::new(Mutex::new(Channel { io, ctl, bm: if bm != 0 { bm + 8 * c } else { 0 }, mem, unit: 0xFF }));
        if !ch.lock().reset() { pmm::low_free(mem, 1 + XFER / 4096); continue; }
        for unit in 0..2 {
            if let Some(dr) = Drive::find(&ch, unit) { register(Box::new(dr), false); }
            else if let Some(cd) = Cd::find(&ch, unit) { super::cd::add(Box::new(cd)); }
        }
    }
}

impl Channel {
    fn status(&self) -> u8 { unsafe { cpu::inb(self.ctl) } }
    fn idle(&self, ms: u64) -> bool { wait(|| self.status() & BSY == 0, ms) }
    /// Both drives begin anew. Is anybody there?
    fn reset(&mut self) -> bool {
        unsafe {
            // (nobody drives the lines)
            if self.status() & 0x7F == 0x7F { return false; }
            cpu::outb(self.ctl, 2 | 4);
            pit::udelay(20);
            cpu::outb(self.ctl, 2); // no interrupts
        }
        crate::drivers::net::spin_ms(150);
        self.unit = 0xFF;
        self.idle(10_000)
    }
    fn select(&mut self, unit: u8, high: u8) {
        unsafe { cpu::outb(self.io + 6, 0xE0 | unit << 4 | high); }
        if self.unit != unit { self.unit = unit; for _ in 0..4 { self.status(); } pit::udelay(1); }
    }

    /// One command, with its data. `big`: 48-bit addresses. `dma`: by itself; otherwise word by word.
    fn command(&mut self, unit: u8, op: u8, lba: u64, count: u32, bytes: usize, write: bool, big: bool, dma: bool, ms: u64) -> Result<(), u8> {
        if !self.idle(5000) { return Err(0xFF); }
        self.select(unit, if big { 0 } else { (lba >> 24) as u8 & 0xF });
        if !self.idle(5000) { return Err(0xFF); }
        let (io, data, desc) = (self.io, self.mem, self.mem + XFER as u64);
        unsafe {
            let regs = |c: u8, l: u32| { cpu::outb(io + 2, c); cpu::outb(io + 3, l as u8); cpu::outb(io + 4, (l >> 8) as u8); cpu::outb(io + 5, (l >> 16) as u8); };
            if big { regs((count >> 8) as u8, (lba >> 24) as u32); }
            regs(count as u8, lba as u32);
            if dma {
                let t = phys_to_virt(desc) as *mut u32;
                t.write_volatile(data as u32);
                t.add(1).write_volatile(1 << 31 | bytes as u32 & 0xFFFF);
                cpu::dma_mb();
                cpu::outb(self.bm, 0);
                cpu::outl(self.bm + 4, desc as u32);
                cpu::outb(self.bm + 2, cpu::inb(self.bm + 2) & 0x60 | 6);
                cpu::outb(self.bm, if write { 0 } else { 8 });
                cpu::outb(io + 7, op);
                cpu::outb(self.bm, if write { 1 } else { 9 });
                for _ in 0..4 { self.status(); }
                // (it is done when the drive is; its interrupt does not come)
                let ended = wait(|| { let s = self.status(); s & (BSY | DRQ) == 0 || cpu::inb(self.bm + 2) & 2 != 0 }, ms);
                let left = wait(|| cpu::inb(self.bm + 2) & 1 == 0, 100);
                cpu::outb(self.bm, 0);
                let (b, s) = (cpu::inb(self.bm + 2), cpu::inb(io + 7));
                cpu::outb(self.bm + 2, b & 0x60 | 6);
                return if ended && left && b & 2 == 0 && s & (BSY | DF | DRQ | ERR) == 0 { Ok(()) } else { Err(s) };
            }
            cpu::outb(io + 7, op);
            for _ in 0..4 { self.status(); }
            let p = phys_to_virt(data) as *mut u16;
            for k in 0..bytes / 512 {
                if !self.idle(ms) { return Err(0xFF); }
                let s = self.status();
                if s & (DF | ERR) != 0 || s & DRQ == 0 { return Err(s); }
                for i in k * 256..(k + 1) * 256 { if write { cpu::outw(io, p.add(i).read()); } else { p.add(i).write(cpu::inw(io)); } }
                for _ in 0..4 { self.status(); }
            }
            if !self.idle(ms) { return Err(0xFF); }
            let s = cpu::inb(io + 7);
            if s & (DF | ERR) != 0 { Err(s) } else { Ok(()) }
        }
    }
    /// A packet, and its data word by word: how many bytes came.
    fn packet(&mut self, unit: u8, cdb: &[u8; 12], into: &mut [u8], dma: bool, ms: u64) -> Result<usize, u8> {
        if !self.idle(5000) { return Err(0xFF); }
        self.select(unit, 0);
        if !self.idle(5000) { return Err(0xFF); }
        let (io, data, desc) = (self.io, self.mem, self.mem + XFER as u64);
        // (that many bytes at once)
        let most = into.len().clamp(2, 0xF000) as u16 & !1;
        unsafe {
            cpu::outb(io + 1, dma as u8); cpu::outb(io + 2, 0); cpu::outb(io + 4, most as u8); cpu::outb(io + 5, (most >> 8) as u8);
            cpu::outb(io + 7, 0xA0);
            for _ in 0..4 { self.status(); }
            let ready = wait(|| { let s = self.status(); s & BSY == 0 && s & (DRQ | ERR) != 0 }, 3000);
            if !ready || self.status() & DRQ == 0 { return Err(cpu::inb(io + 7)); }
            if dma {
                let t = phys_to_virt(desc) as *mut u32;
                t.write_volatile(data as u32);
                t.add(1).write_volatile(1 << 31 | into.len().next_multiple_of(2) as u32 & 0xFFFF);
                cpu::dma_mb();
                cpu::outb(self.bm, 0);
                cpu::outl(self.bm + 4, desc as u32);
                cpu::outb(self.bm + 2, cpu::inb(self.bm + 2) & 0x60 | 6);
                cpu::outb(self.bm, 8);
            }
            for w in cdb.chunks_exact(2) { cpu::outw(io, u16::from_le_bytes([w[0], w[1]])); }
            if dma { cpu::outb(self.bm, 9); }
            for _ in 0..4 { self.status(); }
            if dma {
                let ended = wait(|| { let s = self.status(); s & (BSY | DRQ) == 0 || cpu::inb(self.bm + 2) & 2 != 0 }, ms);
                wait(|| self.status() & BSY == 0, 100);
                cpu::outb(self.bm, 0);
                let (b, s) = (cpu::inb(self.bm + 2), cpu::inb(io + 7));
                cpu::outb(self.bm + 2, b & 0x60 | 6);
                if !ended || b & 2 != 0 || s & (BSY | DRQ | ERR) != 0 { return Err(s); }
                into.copy_from_slice(&self.data(into.len())[..]);
                return Ok(into.len());
            }
            let mut n = 0;
            loop {
                if !self.idle(ms) { return Err(0xFF); }
                let s = cpu::inb(io + 7);
                if s & (ERR | DF) != 0 { return Err(s); }
                if s & DRQ == 0 { return Ok(n.min(into.len())); }
                let k = u16::from_le_bytes([cpu::inb(io + 4), cpu::inb(io + 5)]) as usize;
                for _ in 0..k.div_ceil(2) {
                    let w = cpu::inw(io).to_le_bytes();
                    for b in w { if n < into.len() { into[n] = b; } n += 1; }
                }
                for _ in 0..4 { self.status(); }
            }
        }
    }
    fn data(&self, n: usize) -> &'static mut [u8] { unsafe { core::slice::from_raw_parts_mut(phys_to_virt(self.mem), n) } }
}

/// A CD or DVD drive.
struct Cd { ch: Arc<Mutex<Channel>>, unit: u8, dma: bool }

impl Cd {
    fn find(ch: &Arc<Mutex<Channel>>, unit: u8) -> Option<Cd> {
        if crate::cmdline_arg("nocd").is_some() { return None; }
        let mut c = ch.lock();
        c.select(unit, 0);
        c.idle(3000);
        // (its mark, which IDENTIFY DEVICE makes it write again)
        if matches!(c.status(), 0x7F | 0xFF) { return None; }
        let _ = c.command(unit, 0xEC, 0, 0, 512, false, false, false, 3000);
        let mark = unsafe { (cpu::inb(c.io + 4), cpu::inb(c.io + 5)) };
        if mark != (0x14, 0xEB) && mark != (0x69, 0x96) { return None; }
        c.command(unit, 0xA1, 0, 0, 512, false, false, false, 3000).ok()?;
        let id = c.data(512);
        let w = |i: usize| u16::from_le_bytes([id[i * 2], id[i * 2 + 1]]);
        // packets of 12 bytes, a CD drive, a DMA mode that is set
        if w(0) & 0x3 != 0 || w(0) >> 8 & 0x1F != 5 { return None; }
        let dma = c.bm != 0 && w(49) & 1 << 8 != 0 && w(62) & 1 << 15 == 0 && (w(63) >> 8 & 7 != 0 || w(53) & 4 != 0 && w(88) >> 8 != 0 || !matches!(w(76), 0 | 0xFFFF)) && crate::cmdline_arg("idepio").is_none();
        Some(Cd { ch: ch.clone(), unit, dma })
    }
}

impl super::cd::Packet for Cd {
    fn packet(&mut self, cdb: &[u8; 12], into: &mut [u8], ms: u64) -> Result<usize, super::cd::Sense> {
        use super::cd::{sense, SILENT};
        let mut c = self.ch.lock();
        // (only what is read from the disc: answers are of no fixed length)
        let dma = self.dma && cdb[0] == 0x28 && into.len() <= XFER;
        let s = match c.packet(self.unit, cdb, into, dma, ms) { Ok(n) => return Ok(n), Err(s) => s };
        if s & (BSY | DRQ) != 0 { c.reset(); if dma { self.dma = false; crate::klog!("cd: DMA does not work, it goes on without"); } return Err(SILENT); }
        let mut b = [0u8; 18];
        match c.packet(self.unit, &[3, 0, 0, 0, 18, 0, 0, 0, 0, 0, 0, 0], &mut b, false, 3000) { Ok(_) => Err(sense(&b)), Err(_) => { c.reset(); Err(SILENT) } }
    }
    fn limit(&self) -> usize { XFER / 2 }
    fn resume(&mut self, _lost: bool) { self.ch.lock().reset(); }
    fn bus(&self) -> &'static str { "IDE" }
}

struct Drive { ch: Arc<Mutex<Channel>>, unit: u8, sectors: u64, ss: usize, big: bool, dma: bool, cache: bool, model: String, serial: String }

impl Drive {
    fn find(ch: &Arc<Mutex<Channel>>, unit: u8) -> Option<Drive> {
        let mut c = ch.lock();
        c.select(unit, 0);
        c.idle(3000);
        // what a drive says of itself after a reset; nobody: what was written does not stay
        let (mid, high) = unsafe {
            if matches!(c.status(), 0 | 0xFF) { return None; }
            let s = (cpu::inb(c.io + 4), cpu::inb(c.io + 5));
            cpu::outb(c.io + 2, 0x55); cpu::outb(c.io + 3, 0xAA);
            if cpu::inb(c.io + 2) != 0x55 || cpu::inb(c.io + 3) != 0xAA { return None; }
            s
        };
        if (mid, high) == (0x14, 0xEB) || (mid, high) == (0x69, 0x96) { return None; }
        if c.command(unit, 0xEC, 0, 0, 512, false, false, false, 3000).is_err() { return None; }
        let id = c.data(512);
        let w = |i: usize| u16::from_le_bytes([id[i * 2], id[i * 2 + 1]]);
        let text = |a: usize, b: usize| (a..b).flat_map(|i| { let v = w(i); [(v >> 8) as u8 as char, v as u8 as char] });
        let model: String = text(27, 47).collect();
        let mut model = String::from(model.trim());
        let big = w(83) & 1 << 10 != 0;
        let sectors = if big { w(100) as u64 | (w(101) as u64) << 16 | (w(102) as u64) << 32 | (w(103) as u64) << 48 } else { w(60) as u64 | (w(61) as u64) << 16 };
        if sectors == 0 || w(49) & 1 << 9 == 0 { crate::klog!("ide: {}: too old, it does not know block numbers", model); return None; }
        // sectors larger than 512 bytes: only by DMA
        let ss = if w(106) & 0xD000 == 0x5000 { ((w(117) as usize | (w(118) as usize) << 16) * 2).clamp(512, 4096) } else { 512 };
        // a DMA mode is set (by the firmware), or it is a SATA disk, for which it does not matter
        let dma = c.bm != 0 && w(49) & 1 << 8 != 0 && (w(63) >> 8 & 7 != 0 || w(53) & 4 != 0 && w(88) >> 8 != 0 || !matches!(w(76), 0 | 0xFFFF)) && crate::cmdline_arg("idepio").is_none();
        if w(217) == 1 { model.push_str(" (SSD)"); } else if w(217) > 1 && w(217) != 0xFFFF { model.push_str(&alloc::format!(" ({} rpm)", w(217))); }
        let (serial, cache) = (ident(text(10, 20)), w(83) & 1 << 12 != 0);
        drop(c);
        let mut d = Drive { ch: ch.clone(), unit, sectors, ss, big, dma, cache, model, serial };
        // does it work? Otherwise the slow way
        if d.dma && !d.go(&mut ch.lock(), 0, 1, false) { crate::klog!("ide: {}: DMA does not work, it goes on without", d.model); d.ch.lock().reset(); d.dma = false; }
        if !d.dma && d.ss != 512 { return None; }
        Some(d)
    }
    fn go(&self, c: &mut Channel, lba: u64, n: usize, write: bool) -> bool {
        let op = match (self.dma, write, self.big) {
            (true, false, true) => 0x25, (true, true, true) => 0x35, (true, false, _) => 0xC8, (true, true, _) => 0xCA,
            (_, false, true) => 0x24, (_, true, true) => 0x34, (_, false, _) => 0x20, (_, true, _) => 0x30,
        };
        c.command(self.unit, op, lba, n as u32, n * self.ss, write, self.big, self.dma, 10_000).is_ok()
    }
    /// (the other drive of the channel uses the same buffer: it is ours until the data are out)
    fn tried(&self, lba: u64, n: usize, out: Option<&[u8]>, mut into: Option<&mut [u8]>) -> bool {
        if n == 0 || lba + n as u64 > self.sectors { return false; }
        let (mut c, write, bytes) = (self.ch.lock(), out.is_some(), n * self.ss);
        for k in 0..3 {
            if let Some(b) = out { c.data(bytes).copy_from_slice(&b[..bytes]); }
            if self.go(&mut c, lba, n, write) { if let Some(b) = &mut into { b[..bytes].copy_from_slice(c.data(bytes)); } return true; }
            crate::klog!("ide: {}: {} sector {} (+{}) failed{}", self.model, if write { "writing" } else { "reading" }, lba, n, if k < 2 { ", once more" } else { "" });
            c.reset();
        }
        false
    }
}

impl Disk for Drive {
    fn sector_size(&self) -> usize { self.ss }
    fn sectors(&self) -> u64 { self.sectors }
    fn max_xfer(&self) -> usize { XFER }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool { self.tried(lba, buf.len() / self.ss, None, Some(buf)) }
    fn write(&mut self, lba: u64, buf: &[u8]) -> bool { self.tried(lba, buf.len() / self.ss, Some(buf), None) }
    fn flush(&mut self) -> bool { !self.cache || self.ch.lock().command(self.unit, if self.big { 0xEA } else { 0xE7 }, 0, 0, 0, false, false, false, 60_000).is_ok() }
    fn suspend(&mut self) { self.flush(); let _ = self.ch.lock().command(self.unit, 0xE0, 0, 0, 0, false, false, false, 10_000); }
    fn resume(&mut self, _lost: bool) { let mut c = self.ch.lock(); c.reset(); let _ = c.command(self.unit, 0xEC, 0, 0, 512, false, false, false, 15_000); }
    fn model(&self) -> String { self.model.clone() }
    fn serial(&self) -> String { self.serial.clone() }
    fn kind(&self) -> &'static str { "ATA" }
}
