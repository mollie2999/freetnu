//! GPIO controllers as a source of interrupts. A touchpad's line often ends at
//! a pin of the chipset instead of an input of the I/O APIC; ACPI calls it
//! GpioInt then and names the controller. All pins of a controller share one
//! interrupt, and its registers say which it was.
//!
//! * AMD (AMDI0030 and relatives): a register for each pin
//! * Intel since Skylake: pads in groups of up to 32 and groups in communities,
//!   numbered differently in each chipset (`FAMILIES`); Apollo and Gemini Lake:
//!   one device for each community
//!
//! A pin gets a number that nobody else has (`PIN`), and the functions here take
//! the numbers of the I/O APICs too: who has an interrupt need not know where
//! it comes from. `nogpio` at boot: none of this, pads are read by the clock.
//!
//! The registers are from OpenBSD's drivers pchgpio(4), aplgpio(4), glkgpio(4)
//! and amdgpio(4); the numbers of the pads were compared with those that Linux
//! and Intel's data sheets give, and corrected where they differ (Tiger Lake-H,
//! Meteor Lake):
//!
//! Copyright (c) 2016, 2020 Mark Kettenis
//! Copyright (c) 2019, 2020 James Hastings
//!
//! Permission to use, copy, modify, and distribute this software for any
//! purpose with or without fee is hereby granted, provided that the above
//! copyright notice and this permission notice appear in all copies.
//!
//! THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
//! WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
//! MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
//! ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
//! WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
//! ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
//! OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
use super::aml::{self, Object};
use super::irq;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

/// Numbers from here on are pins: the controller in bits 16 to 23, its pin below.
pub const PIN: u32 = 1 << 31;

/// Pads `base` to `limit` of the chipset, in the registers `bank` of a
/// community; ACPI calls the first of them `first`.
struct Group { bar: u8, bank: u8, base: u16, limit: u16, first: u16 }
const fn g(bar: u8, bank: u8, base: u16, limit: u16, first: u16) -> Group { Group { bar, bank, base, limit, first } }
/// `start`: the first pad of each community.
struct Family { ids: &'static [&'static str], is: usize, ie: usize, start: &'static [u16], groups: &'static [Group] }

static FAMILIES: &[Family] = &[
    // Sunrise Point-LP: Skylake, Kaby Lake
    Family { ids: &["INT344B"], is: 0x100, ie: 0x120, start: &[0, 48, 120], groups: &[
        g(0, 0, 0, 23, 0), g(0, 1, 24, 47, 24), g(1, 0, 48, 71, 48), g(1, 1, 72, 95, 72), g(1, 2, 96, 119, 96), g(2, 0, 120, 143, 120),
        g(2, 1, 144, 151, 144)] },
    // Sunrise Point-H, Union Point
    Family { ids: &["INT3451", "INT345D"], is: 0x100, ie: 0x120, start: &[0, 48, 181], groups: &[
        g(0, 0, 0, 23, 0), g(0, 1, 24, 47, 24), g(1, 0, 48, 71, 48), g(1, 1, 72, 95, 72), g(1, 2, 96, 108, 96), g(1, 3, 109, 132, 120),
        g(1, 4, 133, 156, 144), g(1, 5, 157, 180, 168), g(2, 0, 181, 191, 192)] },
    // Cannon Point-H: Coffee Lake, Comet Lake-H
    Family { ids: &["INT3450"], is: 0x100, ie: 0x120, start: &[0, 51, 155, 249], groups: &[
        g(0, 0, 0, 24, 0), g(0, 1, 25, 50, 32), g(1, 0, 51, 74, 64), g(1, 1, 75, 98, 96), g(1, 2, 99, 106, 128), g(1, 4, 115, 146, 160),
        g(2, 0, 155, 178, 192), g(2, 1, 179, 202, 224), g(2, 2, 203, 215, 256), g(2, 3, 216, 239, 288), g(3, 2, 269, 286, 320),
        g(3, 3, 287, 298, 352)] },
    // Cannon Point-LP: Whiskey Lake, Comet Lake
    Family { ids: &["INT34BB"], is: 0x100, ie: 0x120, start: &[0, 68, 181], groups: &[
        g(0, 0, 0, 24, 0), g(0, 1, 25, 50, 32), g(0, 2, 51, 58, 64), g(1, 0, 68, 92, 96), g(1, 1, 93, 116, 128), g(1, 2, 117, 140, 160),
        g(1, 3, 141, 172, 192), g(1, 4, 173, 180, 224), g(2, 0, 181, 204, 256), g(2, 1, 205, 228, 288)] },
    // Ice Lake
    Family { ids: &["INT3455"], is: 0x100, ie: 0x110, start: &[0, 59, 153, 216], groups: &[
        g(0, 0, 0, 7, 0), g(0, 1, 8, 33, 32), g(0, 2, 34, 58, 64), g(1, 0, 59, 82, 96), g(1, 1, 83, 103, 128), g(1, 2, 104, 123, 160),
        g(1, 3, 124, 152, 192), g(2, 0, 153, 176, 224), g(2, 2, 183, 206, 256), g(3, 0, 216, 223, 288), g(3, 1, 224, 231, 320)] },
    // Ice Lake-N
    Family { ids: &["INT34C3"], is: 0x100, ie: 0x120, start: &[0, 72, 175, 205], groups: &[
        g(0, 1, 9, 34, 32), g(0, 2, 35, 55, 64), g(0, 3, 56, 63, 96), g(0, 4, 64, 71, 128), g(1, 0, 72, 95, 160), g(1, 1, 96, 121, 192),
        g(1, 2, 122, 150, 224), g(1, 3, 151, 174, 256), g(2, 1, 181, 204, 288), g(3, 0, 205, 212, 0)] },
    // Jasper Lake
    Family { ids: &["INT34C8"], is: 0x100, ie: 0x120, start: &[0, 92, 195, 225], groups: &[
        g(0, 0, 0, 19, 320), g(0, 2, 29, 54, 32), g(0, 3, 55, 75, 64), g(0, 4, 76, 83, 96), g(0, 5, 84, 91, 128), g(1, 0, 92, 115, 160),
        g(1, 1, 116, 141, 192), g(1, 2, 142, 170, 224), g(1, 3, 171, 194, 256), g(2, 1, 201, 224, 288), g(3, 0, 225, 232, 0)] },
    // Lakefield
    Family { ids: &["INT34C4"], is: 0x100, ie: 0x110, start: &[0, 60, 149, 238], groups: &[
        g(0, 0, 0, 31, 0), g(0, 1, 32, 59, 32), g(1, 0, 60, 91, 64), g(1, 1, 92, 123, 96), g(1, 2, 124, 148, 128), g(2, 0, 149, 180, 160),
        g(2, 1, 181, 212, 192), g(2, 2, 213, 237, 224), g(3, 0, 238, 266, 256)] },
    // Tiger Lake, Alder Lake-P, Raptor Lake-P
    Family { ids: &["INT34C5", "INTC1055"], is: 0x100, ie: 0x120, start: &[0, 67, 171, 260], groups: &[
        g(0, 0, 0, 25, 0), g(0, 1, 26, 41, 32), g(0, 2, 42, 66, 64), g(1, 0, 67, 74, 96), g(1, 1, 75, 98, 128), g(1, 2, 99, 119, 160),
        g(1, 3, 120, 143, 192), g(1, 4, 144, 170, 224), g(2, 0, 171, 194, 256), g(2, 1, 195, 219, 288), g(2, 3, 226, 250, 320),
        g(3, 0, 260, 267, 352)] },
    // Tiger Lake-H
    Family { ids: &["INT34C6"], is: 0x100, ie: 0x120, start: &[0, 79, 181, 218, 267], groups: &[
        g(0, 0, 0, 24, 0), g(0, 1, 25, 44, 32), g(0, 2, 45, 70, 64), g(0, 3, 71, 78, 96), g(1, 0, 79, 104, 128), g(1, 1, 105, 128, 160),
        g(1, 2, 129, 136, 192), g(1, 3, 137, 153, 224), g(1, 4, 154, 180, 256), g(2, 0, 181, 193, 288), g(2, 1, 194, 217, 320),
        g(3, 0, 218, 241, 352), g(3, 1, 242, 251, 384), g(3, 2, 252, 266, 416), g(4, 0, 267, 281, 448)] },
    // Alder Lake-S, Raptor Lake-S
    Family { ids: &["INTC1056", "INTC1085"], is: 0x200, ie: 0x220, start: &[0, 95, 151, 200, 270], groups: &[
        g(0, 0, 0, 24, 0), g(0, 1, 25, 47, 32), g(0, 2, 48, 59, 64), g(0, 3, 60, 86, 96), g(0, 4, 87, 94, 128), g(1, 0, 95, 118, 160),
        g(1, 1, 119, 126, 192), g(1, 2, 127, 150, 224), g(2, 1, 160, 175, 256), g(2, 2, 176, 199, 288), g(3, 0, 200, 207, 320),
        g(3, 1, 208, 230, 352), g(3, 2, 231, 245, 384), g(3, 3, 246, 269, 416), g(4, 0, 270, 294, 448)] },
    // Alder Lake-N
    Family { ids: &["INTC1057"], is: 0x100, ie: 0x120, start: &[0, 67, 169, 249], groups: &[
        g(0, 0, 0, 25, 0), g(0, 1, 26, 41, 32), g(0, 2, 42, 66, 64), g(1, 0, 67, 74, 96), g(1, 1, 75, 94, 128), g(1, 2, 95, 118, 160),
        g(1, 3, 119, 139, 192), g(1, 4, 140, 168, 224), g(2, 0, 169, 192, 256), g(2, 1, 193, 217, 288), g(2, 3, 224, 248, 320),
        g(3, 0, 249, 256, 352)] },
    // Meteor Lake, Lunar Lake
    Family { ids: &["INTC105E", "INTC1083"], is: 0x200, ie: 0x210, start: &[0, 53, 103, 184, 204], groups: &[
        g(0, 0, 0, 4, 0), g(0, 1, 5, 28, 32), g(0, 2, 29, 52, 64), g(1, 0, 53, 77, 96), g(1, 1, 78, 102, 128), g(2, 0, 103, 128, 160),
        g(2, 1, 129, 154, 192), g(2, 2, 155, 169, 224), g(2, 3, 170, 183, 256), g(3, 0, 184, 191, 288), g(3, 1, 192, 203, 320),
        g(4, 0, 204, 228, 352), g(4, 1, 229, 253, 384), g(4, 2, 254, 285, 416), g(4, 3, 286, 288, 448)] },
    // Meteor Lake-S
    Family { ids: &["INTC1082"], is: 0x200, ie: 0x210, start: &[0, 74, 120], groups: &[
        g(0, 0, 0, 27, 0), g(0, 1, 28, 46, 32), g(0, 2, 47, 73, 64), g(1, 0, 74, 93, 96), g(1, 1, 94, 95, 128), g(1, 2, 96, 119, 160),
        g(2, 0, 120, 135, 192), g(2, 1, 136, 147, 224)] },
    // Meteor Point-S: Arrow Lake
    Family { ids: &["INTC1084"], is: 0x200, ie: 0x220, start: &[0, 88, 137, 233, 302], groups: &[
        g(0, 0, 0, 24, 0), g(0, 1, 25, 38, 32), g(0, 2, 39, 56, 64), g(0, 3, 57, 87, 96), g(1, 0, 88, 102, 128), g(1, 1, 103, 114, 160),
        g(1, 2, 115, 136, 192), g(2, 0, 137, 145, 224), g(2, 1, 146, 169, 256), g(2, 2, 170, 189, 288), g(2, 3, 190, 193, 320),
        g(2, 4, 194, 201, 352), g(2, 5, 202, 232, 384), g(3, 0, 233, 240, 416), g(3, 1, 241, 263, 448), g(3, 2, 264, 277, 480),
        g(3, 3, 278, 301, 512), g(4, 0, 302, 322, 544), g(4, 1, 323, 338, 576)] },
];

#[derive(Clone, Copy)]
enum Kind { Amd, Intel(&'static Family), /// first pad's register, bytes for each, how many
    Broxton(usize, usize, u32) }

struct Pin { pin: u32, level: bool, low: bool, call: fn(usize), config: [u32; 2] }
struct Chip { path: String, kind: Kind, regs: Vec<usize>, first: Vec<usize>, gsi: u32, wired: bool, pins: Vec<Pin> }
static CHIPS: Mutex<Vec<Chip>> = Mutex::new(Vec::new());

// Intel: the first register of a pad
const INVERT: u32 = 1 << 23; const EDGE: u32 = 1 << 25; const EVENT: u32 = 3 << 25; const INPUT: u32 = 1 << 1;
// AMD: the register of a pin
const A_LEVEL: u32 = 1 << 8; const A_LOW: u32 = 1 << 9; const A_POLARITY: u32 = 3 << 9; const A_ON: u32 = 3 << 11; const A_INPUT: u32 = 1 << 16; const A_DRIVE: u32 = 1 << 23; const A_CAME: u32 = 1 << 28;
const A_ALL: usize = 0xFC; const A_DONE: u32 = 1 << 29; const A_WHICH: usize = 0x2F8;

fn r(a: usize) -> u32 { unsafe { core::ptr::read_volatile(a as *const u32) } }
fn w(a: usize, v: u32) { unsafe { core::ptr::write_volatile(a as *mut u32, v) } }

/// Where a pad is: its configuration, "it came", "let it come", and its bit.
struct Place { config: usize, is: usize, ie: usize, bit: u32 }

impl Chip {
    fn place(&self, pin: u32) -> Option<Place> {
        match self.kind {
            Kind::Amd => (pin < 184 && pin != 63).then(|| Place { config: self.regs[0] + pin as usize * 4, is: 0, ie: 0, bit: 0 }),
            Kind::Broxton(at, size, n) => { let b = pin as usize / 32 * 4; (pin < n).then(|| Place { config: self.regs[0] + at + pin as usize * size, is: self.regs[0] + 0x100 + b, ie: self.regs[0] + 0x110 + b, bit: 1 << (pin % 32) }) }
            Kind::Intel(f) => {
                let g = f.groups.iter().find(|g| pin >= g.first as u32 && pin <= g.first as u32 + (g.limit - g.base) as u32)?;
                let (n, bar) = (pin - g.first as u32, g.bar as usize);
                let regs = *self.regs.get(bar)?;
                // (from this revision on a pad has four registers instead of two)
                let size = if r(regs) >> 16 >= 0x92 { 16 } else { 8 };
                Some(Place { config: regs + self.first[bar] + ((g.base - *f.start.get(bar)?) as usize + n as usize) * size, is: regs + f.is + g.bank as usize * 4, ie: regs + f.ie + g.bank as usize * 4, bit: 1 << n })
            }
        }
    }
    /// How the pin says it: on a level or an edge, up or down.
    fn arrange(&self, p: &Pin) {
        let Some(at) = self.place(p.pin) else { return };
        let v = r(at.config);
        let new = if let Kind::Amd = self.kind {
            v & !(A_POLARITY | A_LEVEL | A_DRIVE | A_CAME) | if p.level { A_LEVEL } else { 0 } | if p.low { A_LOW } else { 0 }
        } else { v & !(EVENT | INVERT) | if p.level { 0 } else { EDGE } | if p.low { INVERT } else { 0 } };
        if new != v { w(at.config, new); }
    }
    fn hold(&self, pin: u32, level: bool, held: bool) {
        let Some(at) = self.place(pin) else { return };
        if let Kind::Amd = self.kind {
            let v = r(at.config);
            // (writing "it came" back forgets it: a level says it again)
            if held { w(at.config, v & !(A_ON | A_CAME)); w(at.config, r(at.config) & !A_ON); }
            else { w(at.config, if level { v } else { v & !A_CAME } | A_ON); }
        } else {
            if held { w(at.ie, r(at.ie) & !at.bit); w(at.is, at.bit); }
            else { if level { w(at.is, at.bit); } w(at.ie, r(at.ie) | at.bit); }
        }
    }
    /// What came: the pins that somebody waits for, held back now. Any other is
    /// switched off: it would come again and again.
    fn came(&self, calls: &mut Vec<(fn(usize), u32)>) {
        let mut one = |c: &Chip, pin: u32| match c.pins.iter().find(|p| p.pin == pin) {
            Some(p) => { c.hold(pin, p.level, true); calls.push((p.call, pin)); }
            None => c.hold(pin, true, true),
        };
        match self.kind {
            Kind::Amd => {
                let regs = self.regs[0];
                let which = r(regs + A_WHICH) as u64 | (r(regs + A_WHICH + 4) as u64) << 32;
                for pin in (0..184).filter(|p| which >> (p / 4) & 1 != 0 && *p != 63) {
                    let v = r(regs + pin as usize * 4);
                    if v & A_CAME != 0 && v & A_ON != 0 { one(self, pin); }
                }
                w(regs + A_ALL, r(regs + A_ALL) | A_DONE);
            }
            Kind::Broxton(_, _, n) => for b in 0..n.div_ceil(32) {
                let up = r(self.regs[0] + 0x100 + b as usize * 4) & r(self.regs[0] + 0x110 + b as usize * 4);
                for i in (0..32).filter(|i| up >> i & 1 != 0 && b * 32 + i < n) { one(self, b * 32 + i); }
            },
            Kind::Intel(f) => for g in f.groups {
                let Some(regs) = self.regs.get(g.bar as usize) else { continue };
                let up = r(regs + f.is + g.bank as usize * 4) & r(regs + f.ie + g.bank as usize * 4);
                for i in (0..=(g.limit - g.base) as u32).filter(|i| up >> i & 1 != 0) { one(self, g.first as u32 + i); }
            },
        }
    }
}

fn interrupt(gsi: usize) {
    let mut calls = Vec::new();
    for (i, c) in CHIPS.lock().iter().enumerate().filter(|c| c.1.gsi == gsi as u32) {
        let from = calls.len();
        c.came(&mut calls);
        for x in &mut calls[from..] { x.1 |= PIN | (i as u32) << 16; }
    }
    for (f, line) in calls { f(line as usize); }
}

/// The resources of a _CRS, one after the other: tag and all bytes.
pub fn resources(crs: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut at = 0;
    core::iter::from_fn(move || {
        let tag = *crs.get(at)?;
        let len = if tag & 0x80 == 0 { if tag >> 3 & 15 == 15 { return None; } 1 + (tag & 7) as usize } else { 3 + u16::from_le_bytes([*crs.get(at + 1)?, *crs.get(at + 2)?]) as usize };
        let d = crs.get(at..at + len)?;
        at += len;
        Some((if tag & 0x80 == 0 { tag & 0x78 } else { tag }, d))
    })
}
fn number(d: &[u8], at: usize, n: usize) -> u64 { (0..n).fold(0, |v, i| v | (*d.get(at + i).unwrap_or(&0) as u64) << (8 * i)) }

/// Ranges of memory: address and length.
fn memory(crs: &[u8]) -> Vec<(u64, u64)> {
    resources(crs).filter_map(|(tag, d)| match tag {
        0x86 => Some((number(d, 4, 4), number(d, 8, 4))),
        0x85 => Some((number(d, 4, 4), number(d, 16, 4))),
        0x87 if d.get(3) == Some(&0) => Some((number(d, 10, 4), number(d, 22, 4))),
        0x8A if d.get(3) == Some(&0) => Some((number(d, 14, 8), number(d, 38, 8))),
        _ => None,
    }).collect()
}

/// An interrupt by its number: (number, level, active low). With `pins`, those
/// of GPIO controllers too, which are set up for it.
pub fn wire(crs: &[u8], pins: bool, note: &mut dyn FnMut(&str)) -> Option<(u32, bool, bool)> {
    let direct = resources(crs).find_map(|(tag, d)| match tag {
        0x89 if d.len() >= 9 && d[4] > 0 => Some((number(d, 5, 4) as u32, d[3] & 2 == 0, d[3] & 4 != 0)),
        0x20 if d.len() >= 3 && number(d, 1, 2) != 0 => { let how = *d.get(3).unwrap_or(&1); Some((number(d, 1, 2).trailing_zeros(), how & 1 == 0, how & 8 != 0)) }
        _ => None,
    });
    if direct.is_some() || !pins || crate::cmdline_arg("nogpio").is_some() { return direct; }
    let (_, d) = resources(crs).find(|(tag, d)| *tag == 0x8C && d.len() >= 23 && d[4] == 0)?;
    let how = d[7];
    let pin = number(d, number(d, 14, 2) as usize, 2) as u32;
    let name = d.get(number(d, 17, 2) as usize..)?.split(|c| *c == 0).next()?;
    let name = String::from_utf8_lossy(name).to_string();
    let name = if name.starts_with('\\') { name } else { format!("\\{}", name) };
    match chip(&name).and_then(|i| if CHIPS.lock()[i].place(pin).is_some() { Ok(i) } else { Err(String::from("has no such pin")) }) {
        Ok(i) => {
            note(&format!("interrupt: pin {} of {} ({}, active {})", pin, name, if how & 1 == 0 { "level" } else { "edge" }, ["high", "low", "both", "?"][(how >> 1 & 3) as usize]));
            Some((PIN | (i as u32) << 16 | pin, how & 1 == 0, how >> 1 & 3 != 0))
        }
        Err(e) => { note(&format!("interrupt: pin {} of {}, which {}", pin, name, e)); None }
    }
}

/// The controller of that name, set up if it is new.
fn chip(path: &str) -> Result<usize, String> {
    if let Some(i) = CHIPS.lock().iter().position(|c| c.path == path) { return Ok(i); }
    let id = aml::id_of(&format!("{}._HID", path)).ok_or("the firmware does not describe")?;
    let uid = aml::eval_int(&format!("{}._UID", path)).unwrap_or(0) as usize;
    let one = |a: [u32; 4]| a.get(uid.wrapping_sub(1)).copied().ok_or_else(|| format!("has an unknown number ({})", uid));
    let kind = match &id[..] {
        "AMDI0030" | "AMDI0031" | "AMD0030" => Kind::Amd,
        "INT3452" => Kind::Broxton(0x500, 8, one([78, 77, 47, 43])?),
        "INT3453" => Kind::Broxton(0x600, 16, one([80, 80, 20, 35])?),
        _ => Kind::Intel(FAMILIES.iter().find(|f| f.ids.contains(&&id[..])).ok_or_else(|| format!("has no driver ({})", id))?),
    };
    let crs = match aml::eval_opt(&format!("{}._CRS", path), Vec::new())?.as_deref() { Some(Object::Buffer(b)) => b.clone(), _ => return Err(String::from("has no _CRS")) };
    let ranges = memory(&crs);
    let need = if let Kind::Intel(f) = kind { f.start.len() } else { 1 };
    if ranges.len() < need || ranges.iter().take(need).any(|x| x.0 == 0 || x.1 < 0x300) { return Err(format!("has {} areas of registers instead of {}", ranges.len(), need)); }
    let (gsi, level, low) = wire(&crs, false, &mut |_| {}).ok_or("has no interrupt")?;
    let regs: Vec<usize> = ranges.iter().take(need).map(|x| super::net::map_mmio(x.0, x.1.min(0x10000)) as usize).collect();
    if regs.iter().any(|x| r(*x) == u32::MAX && r(*x + 0xC) == u32::MAX) { return Err(String::from("does not answer")); }
    // (where the pads begin, each community says itself)
    let first: Vec<usize> = regs.iter().zip(&ranges).map(|(x, y)| if let Kind::Intel(_) = kind { (r(x + 0xC) as usize & 0xFFFF).min(y.1 as usize - 0x200) } else { 0 }).collect();
    let mut l = CHIPS.lock();
    // (Apollo Lake's four have one interrupt together)
    let wired = l.iter().any(|c| c.gsi == gsi && c.wired);
    l.push(Chip { path: String::from(path), kind, regs, first, gsi, wired, pins: Vec::new() });
    let i = l.len() - 1;
    drop(l);
    if !wired {
        if irq::establish_gsi(gsi, level, low, "gpio", irq::Handler::Rust(interrupt), gsi as usize).is_none() { return Err(format!("has interrupt {}, which cannot be routed", gsi)); }
        CHIPS.lock()[i].wired = true;
    }
    Ok(i)
}

fn pin_of<T>(line: u32, f: impl FnOnce(&mut Chip, usize) -> T) -> Option<T> {
    let mut l = CHIPS.lock();
    let c = l.get_mut((line >> 16 & 0xFF) as usize)?;
    let i = c.pins.iter().position(|p| p.pin == line & 0xFFFF)?;
    Some(f(c, i))
}

/// `call(line)` at each interrupt; it has to hold the line back and let it go again.
pub fn establish(line: u32, level: bool, low: bool, name: &'static str, call: fn(usize)) -> bool {
    if line & PIN == 0 { return irq::establish_gsi(line, level, low, name, irq::Handler::Rust(call), line as usize).is_some(); }
    {
        let mut l = CHIPS.lock();
        let Some(c) = l.get_mut((line >> 16 & 0xFF) as usize).filter(|c| c.wired) else { return false };
        let pin = line & 0xFFFF;
        let Some(at) = c.place(pin) else { return false };
        c.pins.retain(|p| p.pin != pin);
        c.hold(pin, level, true);
        c.pins.push(Pin { pin, level, low, call, config: [0; 2] });
        c.arrange(&c.pins[c.pins.len() - 1]);
        let config = [r(at.config), if let Kind::Amd = c.kind { 0 } else { r(at.config + 4) }];
        if let Some(p) = c.pins.last_mut() { p.config = config; }
    }
    hold(line, false);
    true
}

/// Hold an interrupt back, or let it come (again).
pub fn hold(line: u32, held: bool) {
    if line & PIN == 0 { return irq::gsi_mask(line, held); }
    pin_of(line, |c, i| c.hold(c.pins[i].pin, c.pins[i].level, held));
}

/// Is the pin saying something at the moment? (Not known of other interrupts.)
pub fn active(line: u32) -> bool {
    line & PIN != 0 && pin_of(line, |c, i| {
        let p = &c.pins[i];
        c.place(p.pin).is_some_and(|at| (r(at.config) & if let Kind::Amd = c.kind { A_INPUT } else { INPUT } != 0) != p.low)
    }).unwrap_or(false)
}

/// After a sleep of the machine: some firmware does not put pads back.
pub fn restore(line: u32) {
    if line & PIN == 0 { return; }
    pin_of(line, |c, i| {
        let p = &c.pins[i];
        let Some(at) = c.place(p.pin) else { return };
        if let Kind::Amd = c.kind { w(at.config, p.config[0] & !(A_CAME | A_ON)); return; }
        // (bit 1 is what the pin says)
        if (r(at.config) ^ p.config[0]) & !INPUT != 0 { w(at.config, p.config[0]); }
        if r(at.config + 4) != p.config[1] { w(at.config + 4, p.config[1]); }
    });
}

/// (The numbers of the pads only show on real computers: at least no table contradicts itself.)
pub fn self_test() -> bool {
    FAMILIES.iter().all(|f| f.groups.iter().all(|g| g.limit >= g.base && g.limit - g.base < 32 && f.start.get(g.bar as usize).is_some_and(|s| *s <= g.base)) && f.groups.windows(2).all(|x| x[1].base > x[0].limit && x[1].bar >= x[0].bar)
        && f.groups.iter().enumerate().all(|(i, a)| f.groups[..i].iter().all(|b| a.first > b.first + (b.limit - b.base) || b.first > a.first + (a.limit - a.base))))
        && wire(&[0x89, 6, 0, 5, 1, 22, 0, 0, 0, 0x79, 0], false, &mut |_| {}) == Some((22, true, true)) && wire(&[0x23, 0x80, 0, 0x18, 0x79, 0], false, &mut |_| {}) == Some((7, true, true))
        && memory(&[0x86, 9, 0, 1, 0, 0, 0x6E, 0xFD, 0, 0, 1, 0, 0x79, 0]) == [(0xFD6E_0000, 0x1_0000)]
}
