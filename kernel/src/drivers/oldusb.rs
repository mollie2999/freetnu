//! The USB controllers from before xHCI: EHCI (USB 2.0), and OHCI and UHCI
//! (USB 1.1), as in computers made until about 2012.
//!
//! The USB code (xhci.rs) speaks the language of xHCI only. `Old` is an xHCI
//! controller made of software: it reads the same rings and contexts, does
//! what the commands say, moves one transfer of an endpoint at a time through
//! the real controller, and answers with the same events. So keyboards,
//! disks, hubs, network adapters and usbfs know nothing of all this.
//!
//! `Host` is the real controller. Every endpoint has a queue head in memory
//! (QH, ED) on one of its lists: one for each period of interrupt endpoints
//! (1, 2, 4 … 128 ms), and those for control and bulk. What is moved goes
//! through a buffer of the endpoint's below 4 GiB: OHCI and UHCI see no more.
//!
//! EHCI has no idea of full and low speed. On its own ports such a device is
//! left to the OHCI or UHCI controller beside it, which has the same socket;
//! behind a high-speed hub it is reached with split transactions.
//!
//! Isochronous transfers are in oldiso.rs.
use super::pci::{self, PciDevice};
use crate::arch::{cpu::{self, dma_mb}, pit};
use crate::drivers::net::spin_ms;
use crate::mm::{paging::map_phys, phys_to_virt, pmm};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

pub type Trb = [u32; 4];

pub(super) fn get(at: u64) -> u32 { unsafe { read_volatile(phys_to_virt(at) as *const u32) } }
pub(super) fn put(at: u64, v: u32) { unsafe { write_volatile(phys_to_virt(at) as *mut u32, v) } }

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let start = pit::uptime_us();
    while pit::uptime_us() - start < ms * 1000 { if f() { return true; } core::hint::spin_loop(); }
    false
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Kind { Uhci = 0, Ohci = 1, Ehci = 2 }
use Kind::*;

/// What xHCI calls the outcome of a transfer.
pub const GOOD: u32 = 1; pub const BABBLE: u32 = 3; pub const ERROR: u32 = 4; pub const STALL: u32 = 6; pub const SHORT: u32 = 13;

// ------------------------------------------------------------ the real controller

/// One endpoint, as the hardware wants to know it. `speed`: 1 full, 2 low,
/// 3 high; `tt`: the high-speed hub (address, port) before a slower device;
/// `every`: the period of an interrupt endpoint, 2^n microframes.
#[derive(Clone, Copy)]
pub(super) struct Shape { pub addr: u8, pub ep: u8, pub input: bool, pub ty: u8, pub speed: u8, pub mps: u32, pub mult: u32, pub tt: (u8, u8), pub every: u32 }
pub(super) const CONTROL: u8 = 0; pub(super) const ISO: u8 = 1; pub(super) const BULK: u8 = 2; pub(super) const INT: u8 = 3;

#[derive(Clone, Copy, PartialEq)]
enum Part { Setup, Data, Status }

/// The queue head of an endpoint and its transfer descriptors, in `mem`:
/// the head, at 0x80 the setup packet, from `TDS` on the descriptors.
pub(super) struct Queue {
    mem: u64, list: usize,
    /// EHCI and OHCI: the descriptors are a ring, this is where it stands
    idx: usize,
    parts: Vec<(Part, u32)>,
    input: bool, control: bool,
    /// the parts that have ended, and what they moved
    seen: usize, moved: usize,
    /// UHCI: the next packet's data toggle
    toggle: bool,
}

const LEVELS: usize = 8;
const FRAMES: usize = 1024;
/// EHCI: a halted, an active descriptor
const HALTED: u32 = 0x40; const ACTIVE: u32 = 0x80;
/// UHCI
const U_ACTIVE: u32 = 1 << 23;

pub(super) struct Host {
    pub kind: Kind,
    /// its registers: an address, or for UHCI the first I/O port
    pub regs: u64,
    pub ports: u8,
    /// the queue heads on every list; the first is ours and always idle
    lists: Vec<Vec<u64>>,
    pub frames: u64,
    own: Vec<(u64, usize)>,
    companions: bool, turn: u32,
    /// QEMU's OHCI (it says it is Apple's) gives up after 32 packets out in one frame
    qemu: bool,
}

impl Host {
    fn tds(&self) -> (u64, u64, usize) { match self.kind { Uhci => (0x100, 16, 1000), Ohci => (0x400, 16, 64), Ehci => (0x800, 64, 32) } }
    fn td(&self, q: &Queue, i: usize) -> u64 { let (at, size, n) = self.tds(); q.mem + at + size * ((if self.kind == Uhci { 0 } else { q.idx } + i) % n) as u64 }
    pub fn r(&self, reg: u64) -> u32 { unsafe { if self.kind == Uhci { cpu::inw((self.regs + reg) as u16) as u32 } else { cpu::mmio_read((self.regs + reg) as *const u32) } } }
    pub fn w(&self, reg: u64, v: u32) { unsafe { if self.kind == Uhci { cpu::outw((self.regs + reg) as u16, v as u16) } else { cpu::mmio_write((self.regs + reg) as *mut u32, v) } } }
    /// The number of the frame (1 ms) it is at.
    pub fn frame(&self) -> u32 { match self.kind { Uhci => self.r(6) & 0x7FF, Ohci => self.r(0x3C) & 0xFFFF, Ehci => self.r(0x0C) >> 3 & 0x7FF } }
    /// Let `n` frames begin: after that it holds nothing of what was taken off its lists.
    pub fn pass(&self, n: u32) { for _ in 0..n { let f = self.frame(); if !wait(|| self.frame() != f, 3) { return; } } }

    // ---- lists
    fn levels(&self) -> usize { if self.kind == Ohci { 6 } else { LEVELS } }
    fn link(&self) -> u64 { if self.kind == Ohci { 12 } else { 0 } }
    fn tag(&self) -> u32 { if self.kind == Ohci { 0 } else { 2 } }
    /// What the last queue head of a list points to.
    fn after(&self, l: usize) -> u32 {
        let (n, none) = (self.levels(), if self.kind == Ohci { 0 } else { 1 });
        let head = |l: usize| self.lists[l][0] as u32 | self.tag();
        match (self.kind, l) {
            (_, l) if l > 0 && l < n => head(0),
            (Ehci, l) if l == n => head(n),       // a circle
            (Uhci, 0) => head(n), (Uhci, l) if l == n => head(n + 1),
            _ => none,
        }
    }
    pub fn insert(&mut self, l: usize, q: u64) {
        let last = *self.lists[l].last().unwrap();
        put(q + self.link(), self.after(l));
        dma_mb();
        put(last + self.link(), q as u32 | self.tag());
        self.lists[l].push(q);
    }
    /// Take a queue head off its list, and wait until the controller has let go of it.
    pub fn detach(&mut self, l: usize, q: u64) {
        let Some(i) = self.lists[l].iter().position(|x| *x == q) else { return };
        // OHCI: passed over; and the lists it goes through at its leisure stand still
        let list = if self.kind == Ohci && l >= self.levels() { 1 << (4 + l - self.levels()) } else { 0 };
        if self.kind == Ohci { put(q, get(q) | 1 << 14); if list != 0 { self.w(4, self.r(4) & !list); } dma_mb(); self.pass(2); }
        put(self.lists[l][i - 1] + self.link(), get(q + self.link()));
        self.lists[l].remove(i);
        dma_mb();
        match self.kind {
            Ehci if l == self.levels() => {
                // "asynchronous advance": it says when it has forgotten
                self.w(4, 1 << 5);
                self.w(0, self.r(0) | 1 << 6);
                wait(|| self.r(4) & 1 << 5 != 0, 5);
                self.w(4, 1 << 5);
            }
            Ohci if list != 0 => { self.w(if list == 1 << 4 { 0x24 } else { 0x2C }, 0); self.w(4, self.r(4) | list); self.w(8, list >> 3); }
            _ => self.pass(2),
        }
    }
    fn low(&mut self, n: usize) -> Option<u64> { let p = low(n)?; self.own.push((p, n)); Some(p) }

    /// The empty lists, and the table that says which one belongs to which frame.
    fn prepare(&mut self) -> Option<()> {
        let (heads, n) = (self.low(1)?, self.levels());
        for l in 0..n + 2 { self.lists.push(alloc::vec![heads + 128 * l as u64]); }
        for l in 0..n + 2 {
            let h = self.lists[l][0];
            put(h + self.link(), self.after(l));
            match self.kind {
                Uhci => put(h + 4, 1),
                Ohci => put(h, 1 << 14), // skip
                Ehci => {
                    put(h + 4, 2 << 12 | if l == n { 1 << 15 } else { 0 });
                    put(h + 8, 1 << 30);
                    put(h + 16, 1); put(h + 20, 1); put(h + 24, HALTED);
                }
            }
        }
        self.frames = self.low(1)?;
        // frame i is for the list whose period fits: 1 in 2 for that of 2 ms, 1 in 4 for that of 4 …
        for i in 0..if self.kind == Ohci { 32 } else { FRAMES } {
            let l = (i as u32 | 1 << (n - 2)).trailing_zeros() as usize + 1;
            put(self.frames + 4 * i as u64, self.lists[l][0] as u32 | self.tag());
        }
        Some(())
    }

    // ---- queues
    fn open(&mut self, s: &Shape) -> Option<Queue> {
        let mem = low(if self.kind == Uhci { 4 } else { 1 })?;
        let n = self.levels();
        let list = match s.ty { INT => (s.every.saturating_sub(3) as usize).min(n - 1), BULK if self.kind != Ehci => n + 1, _ => n };
        let q = Queue { mem, list, idx: 0, parts: Vec::new(), input: s.input, control: s.ty == CONTROL, seen: 0, moved: 0, toggle: false };
        let ring = self.tds().2;
        match self.kind {
            Uhci => put(mem + 4, 1),
            Ohci => {
                put(mem, s.addr as u32 | (s.ep as u32) << 7 | if q.control { 0 } else if s.input { 2 << 11 } else { 1 << 11 } | ((s.speed == 2) as u32) << 13 | s.mps << 16);
                put(mem + 4, self.td(&q, 0) as u32); put(mem + 8, self.td(&q, 0) as u32);
            }
            Ehci => {
                for i in 0..ring { let t = self.td(&q, i); put(t, self.td(&q, i + 1) as u32); put(t + 4, 1); }
                let speed = match s.speed { 3 => 2, 2 => 1, _ => 0 };
                let slow = s.speed != 3;
                put(mem + 4, s.addr as u32 | (s.ep as u32) << 8 | speed << 12 | (q.control as u32) << 14 | s.mps << 16 | ((q.control && slow) as u32) << 27 | if !slow && s.ty != INT { 4 << 28 } else { 0 });
                // the microframes for it: those of its period; for a slow one where its split begins and where the answer is fetched
                self.turn += 1;
                let when = if s.ty != INT { 0 } else if slow { 1 << (self.turn & 3) | (0x1C << (self.turn & 3)) << 8 } else { match s.every { 0 => 0xFF, 1 => 0x55, 2 => 0x11, _ => 1 << (self.turn & 7) } };
                put(mem + 8, when | if slow { (s.tt.0 as u32) << 16 | (s.tt.1 as u32) << 23 } else { 0 } | s.mult.clamp(1, 3) << 30);
                put(mem + 16, self.td(&q, 0) as u32); put(mem + 20, 1);
            }
        }
        dma_mb();
        self.insert(list, mem);
        Some(q)
    }
    fn close(&mut self, q: Queue) {
        self.detach(q.list, q.mem);
        pmm::low_free(q.mem, if self.kind == Uhci { 4 } else { 1 });
    }

    /// The most bytes one `start` can move.
    fn most(&self, s: &Shape) -> usize { let m = s.mps.max(1) as usize; let n = match self.kind { Uhci => m * 900, _ if self.qemu && s.ty == BULK && !s.input => m * 24, _ => usize::MAX }; n.min(ROOM / m * m) }

    /// Begin a transfer between the endpoint and the buffer at `data`.
    fn start(&mut self, q: &mut Queue, s: &Shape, setup: Option<[u8; 8]>, data: u64, len: usize, input: bool) {
        q.parts.clear(); (q.seen, q.moved, q.input) = (0, 0, input);
        let mps = s.mps.max(1) as usize;
        let per = match self.kind { Uhci => mps, Ohci => (4096 / mps).max(1) * mps, Ehci => (16384 / mps).max(1) * mps };
        if let Some(r) = setup { for i in 0..2 { put(q.mem + 0x80 + 4 * i as u64, u32::from_le_bytes([r[4 * i], r[4 * i + 1], r[4 * i + 2], r[4 * i + 3]])); } q.parts.push((Part::Setup, 8)); }
        let mut left = len;
        while left > 0 || (setup.is_none() && q.parts.is_empty()) { let n = left.min(per); q.parts.push((Part::Data, n as u32)); left -= n; }
        if setup.is_some() { q.parts.push((Part::Status, 0)); }
        let (n, mut at, mut packet) = (q.parts.len(), data, setup.is_some() || q.toggle);
        let mut first = 0;
        for j in 0..n {
            let ((part, len), t, next, last) = (q.parts[j], self.td(q, j), self.td(q, j + 1) as u32, j + 1 == n);
            // the setup packet; data; and the status, which goes the other way
            let (pid, buf, one) = match part { Part::Setup => (2, q.mem + 0x80, false), Part::Data => (input as u32, at, packet), Part::Status => ((!input || q.parts.len() == 2) as u32, 0, true) };
            if part == Part::Data { at += len as u64; packet = !packet; }
            match self.kind {
                Uhci => {
                    let pid = [0xE1, 0x69, 0x2D][pid as usize];
                    put(t, if last { 1 } else { next | 4 });
                    put(t + 8, pid | (s.addr as u32) << 8 | (s.ep as u32) << 15 | (one as u32) << 19 | (len.wrapping_sub(1) & 0x7FF) << 21);
                    put(t + 12, buf as u32);
                    put(t + 4, U_ACTIVE | 3 << 27 | ((s.speed == 2) as u32) << 26 | ((part == Part::Data && input) as u32) << 29 | (last as u32) << 24);
                }
                Ohci => {
                    let pid = [1, 2, 0][pid as usize];
                    let toggle = if part == Part::Setup { 2 } else if setup.is_some() { 3 } else { 0 };
                    // (a short packet is all right in the last piece; before that it stops the queue)
                    let rest = part == Part::Data && (last || q.parts[j + 1].0 == Part::Status);
                    put(t + 4, if len == 0 { 0 } else { buf as u32 });
                    put(t + 8, next);
                    put(t + 12, if len == 0 { 0 } else { (buf + len as u64 - 1) as u32 });
                    put(t, 0xF << 28 | toggle << 24 | if last { 0 } else { 7 << 21 } | pid << 19 | (rest as u32) << 18);
                }
                Ehci => {
                    // after a short packet: the status, or the end
                    put(t + 4, if part == Part::Data && input { self.td(q, if setup.is_some() { n - 1 } else { n }) as u32 } else { 1 });
                    put(t + 12, buf as u32);
                    for k in 1..5 { put(t + 12 + 4 * k, if buf == 0 { 0 } else { ((buf & !0xFFF) + 4096 * k) as u32 }); }
                    let token = ACTIVE | pid << 8 | 3 << 10 | (last as u32) << 15 | len << 16 | ((part != Part::Setup) as u32) << 31;
                    if j == 0 { first = token; } else { put(t + 8, token); }
                }
            }
        }
        dma_mb();
        match self.kind {
            Uhci => put(q.mem + 4, self.td(q, 0) as u32),
            Ohci => { put(q.mem + 4, self.td(q, n) as u32); dma_mb(); if !matches!(q.list, 0..=5) { self.w(8, 1 << (q.list - 5)); } }
            Ehci => put(self.td(q, 0) + 8, first),
        }
    }

    /// Has the transfer ended? Its outcome, and how much was moved.
    fn look(&mut self, q: &mut Queue) -> Option<(u32, usize)> {
        let n = q.parts.len();
        while q.seen < n {
            let (j, (part, len)) = (q.seen, q.parts[q.seen]);
            let t = self.td(q, j);
            // (outcome, bytes that were not moved); none: it is still to come
            let (code, left) = match self.kind {
                Uhci => {
                    let v = get(t + 4);
                    if v & U_ACTIVE != 0 { return None; }
                    if v & 1 << 22 != 0 { (if v & 1 << 20 != 0 { BABBLE } else if v & 0x26 << 16 != 0 { ERROR } else { STALL }, len) } else { (GOOD, len - (v.wrapping_add(1) & 0x7FF).min(len)) }
                }
                Ohci => {
                    let head = get(q.mem + 8);
                    let (at, size, m) = self.tds();
                    let gone = (((head & !0xF) as u64 - (q.mem + at)) / size) as usize;
                    if (gone + m - q.idx % m) % m <= j { return None; }
                    dma_mb();
                    let (cc, now) = (get(t) >> 28, get(t + 4));
                    let left = if now == 0 { 0 } else { (get(t + 12) + 1).wrapping_sub(now).min(len) };
                    match cc { 0 | 9 => (GOOD, left), 0xE | 0xF => return None, 4 => (STALL, left), 8 => (BABBLE, left), _ => (ERROR, left) }
                }
                Ehci => {
                    let v = get(t + 8);
                    if v & HALTED != 0 { (if v & 0x10 != 0 { BABBLE } else if v >> 10 & 3 == 0 { ERROR } else { STALL }, v >> 16 & 0x7FFF) } else if v & ACTIVE != 0 { return None } else { (GOOD, v >> 16 & 0x7FFF) }
                }
            };
            if part == Part::Data { q.moved += (len - left.min(len)) as usize; }
            if code != GOOD { self.settle(q, false); return Some((code, q.moved)); }
            if part == Part::Data { q.toggle = !q.toggle; }
            q.seen += 1;
            if part == Part::Data && q.input && left > 0 {
                if !q.control { break; }
                // on to the status: EHCI is there by itself, the others stand still
                q.seen = n - 1;
                let to = self.td(q, n - 1) as u32;
                match self.kind { Uhci => put(q.mem + 4, to), Ohci if get(q.mem + 8) & 1 != 0 => { put(q.mem + 8, to | get(q.mem + 8) & 2); dma_mb(); self.w(8, 2); } _ => {} }
            }
        }
        self.settle(q, false);
        Some((GOOD, q.moved))
    }

    /// The queue is at rest: make it ready for the next transfer. `again`: with the first data toggle.
    fn settle(&mut self, q: &mut Queue, again: bool) {
        let n = q.parts.len();
        q.toggle &= !again && !q.control;
        match self.kind {
            Uhci => put(q.mem + 4, 1),
            Ohci => {
                let (tail, carry) = (self.td(q, n) as u32, if again { 0 } else { get(q.mem + 8) & 2 });
                put(q.mem + 4, tail); put(q.mem + 8, tail | carry);
            }
            Ehci => {
                for j in 0..n { put(self.td(q, j) + 8, 0); }
                let (to, now) = (self.td(q, n) as u32, get(q.mem + 24));
                // (where it is by itself, unless it was stopped by an error or by us)
                if again || now & (HALTED | ACTIVE) != 0 || get(q.mem + 16) != to {
                    put(q.mem + 16, to); put(q.mem + 20, 1); dma_mb();
                    put(q.mem + 24, if again { 0 } else { now & 1 << 31 });
                }
            }
        }
        dma_mb();
        if self.kind != Uhci { q.idx = (q.idx + n) % self.tds().2; }
        q.parts.clear();
    }

    /// Take the transfer back. What was moved until now, or how it has ended meanwhile.
    fn stop(&mut self, q: &mut Queue) -> (Option<u32>, usize) {
        if q.parts.is_empty() { return (None, 0); }
        self.detach(q.list, q.mem);
        let r = match self.look(q) {
            Some((code, n)) => (Some(code), n),
            None => {
                let (t, len) = (self.td(q, q.seen), q.parts[q.seen].1);
                let data = q.parts[q.seen].0 == Part::Data;
                // the piece it is in the middle of
                let part = match self.kind {
                    Ohci if data && get(t) >> 28 >= 0xE && get(t + 4) != 0 => len - (get(t + 12) + 1).wrapping_sub(get(t + 4)).min(len),
                    Ehci if data && get(q.mem + 12) == t as u32 && get(q.mem + 24) & ACTIVE != 0 => len - (get(q.mem + 24) >> 16 & 0x7FFF).min(len),
                    _ => 0,
                };
                let n = q.moved + part as usize;
                self.settle(q, false);
                (None, n)
            }
        };
        if self.kind == Ohci { put(q.mem, get(q.mem) & !(1 << 14)); }
        self.insert(q.list, q.mem);
        r
    }

    // ---- ports, as xHCI shows them
    fn port(&self, p: u8) -> u32 {
        let on = |v: u32, bit: u32, as_: u32| if v & 1 << bit != 0 { 1 << as_ } else { 0 };
        let speed = |v: u32| if v == 0 { 0 } else { v << 10 };
        match self.kind {
            Uhci => {
                let v = self.r(0x10 + 2 * (p as u64 - 1));
                1 << 9 | on(v, 0, 0) | on(v, 2, 1) | on(v, 1, 17) | if v & 4 != 0 { speed(if v & 1 << 8 != 0 { 2 } else { 1 }) } else { 7 << 5 }
            }
            Ohci => {
                let v = self.r(0x54 + 4 * (p as u64 - 1));
                on(v, 8, 9) | on(v, 0, 0) | on(v, 1, 1) | on(v, 16, 17) | if v & 2 != 0 { speed(if v & 1 << 9 != 0 { 2 } else { 1 }) } else { 7 << 5 }
            }
            Ehci => {
                let v = self.r(0x44 + 4 * (p as u64 - 1));
                if v & 1 << 13 != 0 { return 1 << 9 | 7 << 5; } // another controller has it
                on(v, 12, 9) | on(v, 0, 0) | on(v, 2, 1) | on(v, 1, 17) | if v & 4 != 0 { speed(3) } else { 7 << 5 }
            }
        }
    }
    fn power(&mut self, p: u8, on: bool) {
        match self.kind {
            Uhci => {}
            Ohci => self.w(0x54 + 4 * (p as u64 - 1), if on { 1 << 8 } else { 1 << 9 }),
            Ehci => { let a = 0x44 + 4 * (p as u64 - 1); let v = self.r(a) & !0x2A; self.w(a, if on { v | 1 << 12 } else { v & !(1 << 12) }); }
        }
    }
    fn clear(&mut self, p: u8) {
        match self.kind {
            Uhci => { let a = 0x10 + 2 * (p as u64 - 1); self.w(a, self.r(a) & 0x1244 | 0x80A); }
            Ohci => self.w(0x54 + 4 * (p as u64 - 1), 0x1F << 16),
            Ehci => { let a = 0x44 + 4 * (p as u64 - 1); self.w(a, self.r(a) | 0x2A); }
        }
    }
    /// Reset a port. Afterwards it is enabled, or there is nothing for us on it.
    fn reset(&mut self, p: u8) {
        match self.kind {
            Uhci => {
                let a = 0x10 + 2 * (p as u64 - 1);
                self.w(a, 1 << 9);
                spin_ms(55);
                self.w(a, 0);
                pit::udelay(20);
                for _ in 0..10 {
                    self.w(a, 1 << 2);
                    pit::udelay(20);
                    let v = self.r(a);
                    if v & 1 == 0 || v & 0xE == 4 { break; }
                    self.w(a, 0xA | v & 4);
                }
            }
            Ohci => {
                // (10 ms each time)
                let a = 0x54 + 4 * (p as u64 - 1);
                for _ in 0..5 {
                    self.w(a, 1 << 4);
                    wait(|| self.r(a) & 1 << 20 != 0, 30);
                    self.w(a, 1 << 20);
                    if self.r(a) & 1 == 0 { break; }
                }
            }
            Ehci => {
                let a = 0x44 + 4 * (p as u64 - 1);
                let v = self.r(a) & !0x2A;
                // low speed shows on the wires
                if !(self.companions && v >> 10 & 3 == 1) {
                    self.w(a, v & !4 | 1 << 8);
                    spin_ms(55);
                    self.w(a, self.r(a) & !(0x2A | 1 << 8));
                    wait(|| self.r(a) & 1 << 8 == 0, 5);
                    pit::udelay(200);
                }
                let v = self.r(a) & !0x2A;
                if v & 4 == 0 && v & 1 != 0 && self.companions { self.w(a, v | 1 << 13); }
            }
        }
    }

    fn halt(&mut self) {
        match self.kind {
            Uhci => { self.w(4, 0); self.w(0, 0); wait(|| self.r(2) & 1 << 5 != 0, 5); }
            Ohci => { self.w(0x14, 1 << 31); self.w(4, 0); self.pass(1); }
            Ehci => { self.w(8, 0); self.w(0, self.r(0) & !0x31); wait(|| self.r(4) & 1 << 12 != 0, 20); }
        }
    }
}
impl Drop for Host { fn drop(&mut self) { for (p, n) in self.own.drain(..) { pmm::low_free(p, n); } } }

/// Memory all of them can reach, empty.
pub(super) fn low(n: usize) -> Option<u64> {
    let p = pmm::low_alloc(n, 1)?;
    unsafe { core::ptr::write_bytes(phys_to_virt(p), 0, n * 4096); }
    Some(p)
}

const NO_ROOM: &str = "no memory for it below 4 GiB";
const NO_PLACE: &str = "the firmware gave it no address";

unsafe fn host(d: &PciDevice) -> Result<Host, &'static str> {
    let (rd, wr) = (|r: u8| pci::read32(d.bus, d.dev, d.func, r), |r: u8, v: u32| pci::write32(d.bus, d.dev, d.func, r, v));
    let kind = match d.prog_if { 0x00 => Uhci, 0x10 => Ohci, _ => Ehci };
    let new = |regs: u64| Host { kind, regs, ports: 0, lists: Vec::new(), frames: 0, own: Vec::new(), companions: false, turn: 0, qemu: kind == Ohci && d.vendor == 0x106b };
    wr(4, rd(4) & 0xFFFF | if kind == Uhci { 5 } else { 6 });
    if kind == Uhci {
        let io = rd(0x20) & 0xFFE0;
        if io == 0 { return Err(NO_PLACE); }
        let mut h = new(io as u64);
        // the firmware's keyboard for DOS goes, then the controller begins anew
        wr(0xC0, 0x8F00);
        h.w(4, 0); h.w(0, 0);
        wait(|| h.r(2) & 1 << 5 != 0, 5);
        h.w(0, 2);
        if !wait(|| h.r(0) & 2 == 0, 20) { return Err("it does not come out of its reset"); }
        wr(0xC0, 0x2000);
        // as many ports as there are registers with the bit that is always set
        while h.ports < 8 { let v = h.r(0x10 + 2 * h.ports as u64); if v == 0xFFFF || v & 0x80 == 0 { break; } h.ports += 1; }
        if h.ports == 0 { h.ports = 2; }
        h.prepare().ok_or(NO_ROOM)?;
        h.w(2, 0x3F); h.w(6, 0);
        cpu::outl(io as u16 + 8, h.frames as u32);
        cpu::outb(io as u16 + 0xC, 0x40);
        h.w(0, 0xC1); // run, configured, 64 bytes at the end of a frame
        return if wait(|| h.r(2) & 1 << 5 == 0, 20) { Ok(h) } else { Err("it does not run") };
    }
    let bar = rd(0x10);
    let mut base = (bar & !0xF) as u64;
    if bar & 6 == 4 { base |= (rd(0x14) as u64) << 32; }
    if base == 0 || bar & 1 != 0 { return Err(NO_PLACE); }
    map_phys(base & !0xFFF, 0x2000, true);
    let mut h = new(phys_to_virt(base) as u64);
    if h.r(0) == !0 { return Err("its registers do not answer"); }
    if kind == Ohci {
        if h.r(4) & 1 << 8 != 0 { // the firmware has it
            h.w(8, 1 << 3);
            wait(|| h.r(4) & 1 << 8 == 0, 1000);
        }
        h.w(0x14, 1 << 31);
        h.w(4, h.r(4) & 1 << 9); // reset on the bus
        spin_ms(50);
        let fi = match h.r(0x34) & 0x3FFF { 0 => 0x2EDF, v => v };
        h.w(8, 1);
        if !wait(|| h.r(8) & 1 == 0, 10) { return Err("it does not come out of its reset"); }
        // (2 ms from here until it runs)
        h.prepare().ok_or(NO_ROOM)?;
        let n = h.levels();
        h.w(0x18, h.frames as u32);
        h.w(0x20, h.lists[n][0] as u32); h.w(0x28, h.lists[n + 1][0] as u32); h.w(0x24, 0); h.w(0x2C, 0);
        h.w(0x34, fi | (fi - 210) * 6 / 7 << 16 | !h.r(0x34) & 1 << 31);
        h.w(0x40, fi * 9 / 10);
        h.w(0x0C, !0);
        h.w(4, h.r(4) & 1 << 9 | 2 << 6 | 0x3F); // it runs, every list is used
        h.ports = (h.r(0x48) & 0xFF).clamp(1, 15) as u8;
        h.w(0x50, 1 << 16);
        for p in 1..=h.ports { h.power(p, true); }
        spin_ms(((h.r(0x48) >> 24) as u64 * 2).max(2));
        let f = h.frame();
        return if wait(|| h.frame() != f, 20) { Ok(h) } else { Err("it does not run") };
    }
    // EHCI: capabilities first, then the registers
    let (cap, sp, cp) = (h.r(0) & 0xFF, h.r(4), h.r(8));
    let mut at = (cp >> 8 & 0xFF) as u8;
    for _ in 0..16 {
        if at < 0x40 { break; }
        let v = rd(at & !3);
        if v & 0xFF == 1 {
            if v & 1 << 16 != 0 { wr(at, v | 1 << 24); let ok = wait(|| rd(at) & 1 << 16 == 0, 1000); crate::klog!("ehci: BIOS handoff {}", if ok { "complete" } else { "timed out (forced)" }); if !ok { wr(at, rd(at) & !(1 << 16)); } }
            wr(at, rd(at) | 1 << 24);
            wr(at + 4, 0); // no more interrupts for the firmware
        }
        at = (v >> 8) as u8;
    }
    h.regs += cap as u64;
    h.companions = sp >> 12 & 0xF != 0;
    h.ports = (sp & 0xF).max(1) as u8;
    h.w(8, 0);
    h.w(0, h.r(0) & !0x31);
    wait(|| h.r(4) & 1 << 12 != 0, 20);
    h.w(0, 2);
    if !wait(|| h.r(0) & 2 == 0, 300) { return Err("it does not come out of its reset"); }
    h.prepare().ok_or(NO_ROOM)?;
    if cp & 1 != 0 { h.w(0x10, 0); }
    h.w(0x14, h.frames as u32);
    let n = h.levels();
    h.w(0x18, h.lists[n][0] as u32);
    h.w(4, 0x3F);
    h.w(0, 1 << 16 | 0x31); // it runs, both schedules, tells at once
    h.w(0x40, 1);           // the ports are ours, not the older controllers'
    if !wait(|| h.r(4) & 1 << 12 == 0, 20) { return Err("it does not run"); }
    spin_ms(5);
    for p in 1..=h.ports { h.power(p, true); }
    Ok(h)
}

// ------------------------------------------------------------ interrupts

const MANY: usize = 32;
static REGS: [AtomicU64; MANY] = [const { AtomicU64::new(0) }; MANY];
static WHAT: [AtomicU8; MANY] = [const { AtomicU8::new(0) }; MANY];

/// Was it this one? Then it is told that it was heard. (Needs no lock: a line
/// that several share would go on ringing.)
pub fn heard(i: usize) -> bool {
    let (Some(r), Some(k)) = (REGS.get(i), WHAT.get(i)) else { return false };
    let a = r.load(Ordering::Acquire);
    if a == 0 { return false; }
    unsafe {
        match k.load(Ordering::Relaxed) {
            0 => { let v = cpu::inw(a as u16 + 2); if v == 0xFFFF || v & 0x1F == 0 { return false; } cpu::outw(a as u16 + 2, v & 0x1F); }
            1 => { let p = (a + 0xC) as *mut u32; let v = cpu::mmio_read(p) & 0x7F; if v & 2 == 0 { return false; } cpu::mmio_write(p, v); }
            _ => { let p = (a + 4) as *mut u32; let v = cpu::mmio_read(p) & 0x1F; if v & 0x13 == 0 { return false; } cpu::mmio_write(p, v); }
        }
    }
    true
}

// ------------------------------------------------------------ xHCI made of software

/// The buffer of an endpoint
const ROOM: usize = 32 * 1024;

/// A transfer on the ring: its pieces (place on the ring, memory, length, flags).
struct Td { setup: Option<[u8; 8]>, bits: Vec<(u64, u64, u32, u32)>, len: usize, next: (u64, u32), input: bool,
    /// moved already, and what is being moved now
    off: usize, now: usize }

impl Td {
    /// Copy between the pieces from `off` on and the buffer.
    fn copy(&self, buf: u64, n: usize, out: bool) {
        let (mut at, mut left, mut b) = (0usize, n, buf);
        for &(_, mem, len, _) in &self.bits {
            let len = len as usize;
            let skip = self.off.saturating_sub(at).min(len);
            let k = (len - skip).min(left);
            if k > 0 {
                let (m, v) = (phys_to_virt(mem + skip as u64), phys_to_virt(b));
                unsafe { if out { core::ptr::copy_nonoverlapping(m, v, k) } else { core::ptr::copy_nonoverlapping(v, m, k) } }
                b += k as u64; left -= k;
            }
            at += len;
        }
    }
}

/// Where on the ring a transfer ended that moved so much, and what was left there.
pub(super) fn place(bits: &[(u64, u64, u32, u32)], moved: usize) -> Option<((u64, u64, u32, u32), u32)> {
    let mut before = 0usize;
    for b in bits.iter().filter(|b| b.2 > 0) { before += b.2 as usize; if moved < before { return Some((*b, (before - moved) as u32)); } }
    None
}

struct Ep { dci: u8, shape: Shape, q: Option<Queue>, iso: Option<super::oldiso::Stream>, at: u64, cycle: u32, halted: bool, runs: bool, td: Option<Td>, skip: usize, buf: (u64, usize) }
struct Slot { id: u8, speed: u8, tt: (u8, u8), eps: Vec<Ep> }

pub struct Old { host: Host, slots: Vec<Slot>, pub events: VecDeque<Trb>, changed: [u32; 16], pub ports: u8 }
unsafe impl Send for Old {}

const LINK: u32 = 6; const NOOP: u32 = 8;

impl Old {
    pub fn start(d: &PciDevice) -> Result<Old, &'static str> {
        let host = unsafe { host(d)? };
        let ports = host.ports.min(15);
        crate::klog!("{} {:02x}:{:02x}.{}: {}, {} ports{}", match host.kind { Uhci => "uhci", Ohci => "ohci", Ehci => "ehci" }, d.bus, d.dev, d.func,
            if host.kind == Ehci { "USB 2.0" } else { "USB 1.1" }, ports, if host.companions { ", slower devices are left to the controller beside it" } else { "" });
        Ok(Old { host, slots: Vec::new(), events: VecDeque::new(), changed: [0; 16], ports })
    }
    pub fn name(&self) -> &'static str { match self.host.kind { Uhci => "UHCI", Ohci => "OHCI", Ehci => "EHCI" } }
    pub fn halt(&mut self) { for r in REGS.iter().filter(|r| r.load(Ordering::Relaxed) == self.host.regs) { r.store(0, Ordering::Release); } self.host.halt(); }
    /// Interrupts from now on; `heard` knows it by its number.
    pub fn listen(&mut self, i: usize) {
        if i >= MANY { return; }
        WHAT[i].store(self.host.kind as u8, Ordering::Relaxed);
        REGS[i].store(self.host.regs, Ordering::Release);
        match self.host.kind { Uhci => self.host.w(4, 0xF), Ohci => self.host.w(0x10, 1 << 31 | 2), Ehci => { self.host.w(4, 0x3F); self.host.w(8, 0x13) } }
    }

    pub fn port(&self, p: u8) -> u32 { if p == 0 || p > self.ports { 0 } else { self.host.port(p) | self.changed[p as usize] } }
    pub fn set_port(&mut self, p: u8, v: u32) {
        if p == 0 || p > self.ports { return; }
        if v & 0x00FE_0000 != 0 { self.changed[p as usize] &= !(v & 0x00FE_0000); if v & 1 << 17 != 0 { self.host.clear(p); } }
        let now = self.host.port(p);
        if (v ^ now) & 1 << 9 != 0 { self.host.power(p, v & 1 << 9 != 0); }
        if v & 1 << 4 != 0 { self.host.reset(p); self.changed[p as usize] |= 1 << 21; }
    }

    fn find(&self, slot: u8, dci: u8) -> Option<(usize, usize)> {
        let s = self.slots.iter().position(|s| s.id == slot)?;
        Some((s, self.slots[s].eps.iter().position(|e| e.dci == dci)?))
    }
    fn tell(&mut self, slot: u8, dci: u8, at: u64, code: u32, left: u32) {
        self.events.push_back([at as u32, (at >> 32) as u32, left & 0xFF_FFFF | code << 24, 32 << 10 | (dci as u32) << 16 | (slot as u32) << 24 | 1]);
    }

    /// A command from the ring: it is done at once.
    pub fn command(&mut self, t: Trb, at: u64) {
        let (slot, dci) = ((t[3] >> 24) as u8, (t[3] >> 16 & 0x1F) as u8);
        let input = (t[0] & !0xF) as u64 | (t[1] as u64) << 32;
        let (mut code, mut id) = (GOOD, slot);
        match t[3] >> 10 & 0x3F {
            9 => match (1..=120).find(|i| !self.slots.iter().any(|s| s.id == *i)) { Some(i) => { id = i; self.slots.push(Slot { id: i, speed: 0, tt: (0, 0), eps: Vec::new() }); } None => code = 9 },
            10 => if let Some(i) = self.slots.iter().position(|s| s.id == slot) { let s = self.slots.remove(i); for e in s.eps { self.drop_ep(e); } } else { code = 11 },
            11 => code = self.address(slot, input),
            12 | 13 => code = self.configure(slot, input, t[3] >> 10 & 0x3F == 13),
            14 | 15 => match self.find(slot, dci) {
                Some((s, e)) => { self.stop(s, e); if t[3] >> 10 & 0x3F == 14 { let Old { host, slots, .. } = self; let e = &mut slots[s].eps[e]; e.halted = false; if let Some(q) = &mut e.q { host.settle(q, true); } } }
                None => code = 5,
            },
            16 => match self.find(slot, dci) {
                Some((s, e)) => { self.stop(s, e); let e = &mut self.slots[s].eps[e]; (e.at, e.cycle, e.skip, e.halted) = (input, t[0] & 1, 0, false); }
                None => code = 5,
            },
            _ => code = 5,
        }
        self.events.push_back([at as u32, (at >> 32) as u32, code << 24, 33 << 10 | (id as u32) << 24 | 1]);
    }

    /// The input context: (slot, endpoint `dci`) as words.
    fn ctx(input: u64, i: usize, w: usize) -> u32 { get(input + (i * 32 + w * 4) as u64) }

    fn address(&mut self, slot: u8, input: u64) -> u32 {
        let Some(s) = self.slots.iter().position(|s| s.id == slot) else { return 11 };
        for e in core::mem::take(&mut self.slots[s].eps) { self.drop_ep(e); }
        let (a, c) = (Self::ctx(input, 1, 0), Self::ctx(input, 1, 2));
        let Slot { speed, tt, .. } = &mut self.slots[s];
        // (a hub's slot is its address)
        (*speed, *tt) = ((a >> 20 & 0xF) as u8, (c as u8, (c >> 8) as u8));
        let Some(mut e) = self.new_ep(s, 1, input) else { return 7 };
        let to = [0, 5, slot, 0, 0, 0, 0, 0];
        let code = self.once(&mut e, to);
        if code != GOOD { self.drop_ep(e); return if code == STALL { 4 } else { code }; }
        // from now on it listens to its number
        e.shape.addr = slot;
        if let Some(q) = e.q.take() { self.host.close(q); }
        e.q = self.host.open(&e.shape);
        if e.q.is_none() { self.drop_ep(e); return 7; }
        self.slots[s].eps.push(e);
        GOOD
    }
    /// A request without data, waited for.
    fn once(&mut self, e: &mut Ep, setup: [u8; 8]) -> u32 {
        let Some(q) = &mut e.q else { return 7 };
        self.host.start(q, &e.shape, Some(setup), 0, 0, false);
        let mut r = None;
        wait(|| { r = self.host.look(q); r.is_some() }, 300);
        match r { Some(r) => r.0, None => { self.host.stop(q); ERROR } }
    }

    fn configure(&mut self, slot: u8, input: u64, only: bool) -> u32 {
        let Some(s) = self.slots.iter().position(|s| s.id == slot) else { return 11 };
        let (gone, new) = (Self::ctx(input, 0, 0), Self::ctx(input, 0, 1));
        if only {
            // the size of endpoint 0's packets
            if new & 2 != 0 {
                let mps = Self::ctx(input, 2, 1) >> 16;
                let Old { host, slots, .. } = self;
                if let Some(e) = slots[s].eps.iter_mut().find(|e| e.dci == 1) { e.shape.mps = mps; if let Some(q) = e.q.take() { host.close(q); } e.q = host.open(&e.shape); }
            }
            return GOOD;
        }
        for dci in 2..32u8 {
            if (gone | new) & 1 << dci != 0 { if let Some(i) = self.slots[s].eps.iter().position(|e| e.dci == dci) { let e = self.slots[s].eps.remove(i); self.drop_ep(e); } }
            if new & 1 << dci != 0 { match self.new_ep(s, dci, input) { Some(e) => self.slots[s].eps.push(e), None => return 8 } }
        }
        GOOD
    }

    fn new_ep(&mut self, s: usize, dci: u8, input: u64) -> Option<Ep> {
        let w = |i: usize| Self::ctx(input, dci as usize + 1, i);
        let Slot { id, speed, tt, .. } = self.slots[s];
        let kind = (w(1) >> 3 & 7) as u8; // 1 to 3 out, 4 control, 5 to 7 in
        let shape = Shape { addr: if dci == 1 { 0 } else { id }, ep: dci >> 1, input: kind > 4, ty: kind & 3, speed, mps: w(1) >> 16 & 0x7FF, mult: (w(1) >> 8 & 0xFF) + 1, tt, every: w(0) >> 16 & 0xFF };
        let (mut q, mut iso) = (None, None);
        if shape.ty == ISO { iso = Some(super::oldiso::Stream::new(&mut self.host, &shape)?); } else { q = Some(self.host.open(&shape)?); }
        Some(Ep { dci, shape, q, iso, at: (w(2) & !0xF) as u64 | (w(3) as u64) << 32, cycle: w(2) & 1, halted: false, runs: false, td: None, skip: 0, buf: (0, 0) })
    }
    fn drop_ep(&mut self, mut e: Ep) {
        if let Some(q) = e.q.take() { self.host.close(q); }
        if let Some(i) = e.iso.take() { i.close(&mut self.host); }
        if e.buf.1 > 0 { pmm::low_free(e.buf.0, e.buf.1); }
    }

    /// There is something on the ring of an endpoint.
    pub fn bell(&mut self, slot: u8, dci: u8) {
        let Some((s, e)) = self.find(slot, dci) else { return };
        let ep = &mut self.slots[s].eps[e];
        if ep.halted { return; }
        ep.runs = true;
        if ep.iso.is_some() { self.feed(s, e); } else if ep.td.is_none() { self.begin(s, e); }
    }

    /// The transfer that is next on the ring, if all of it is there.
    fn next(e: &mut Ep) -> Option<Td> {
        let (mut at, mut cycle) = (e.at, e.cycle);
        let mut td = Td { setup: None, bits: Vec::new(), len: 0, next: (0, 0), input: e.shape.input, off: 0, now: 0 };
        for _ in 0..1024 {
            if get(at + 12) & 1 != cycle { return None; }
            dma_mb();
            let t: Trb = [get(at), get(at + 4), get(at + 8), get(at + 12)];
            let mem = t[0] as u64 | (t[1] as u64) << 32;
            let (kind, len) = (t[3] >> 10 & 0x3F, t[2] & 0x1_FFFF);
            if kind == LINK { if t[3] & 2 != 0 { cycle ^= 1; } at = mem & !0xF; continue; }
            let here = at;
            at += 16;
            match kind {
                NOOP => { if td.bits.is_empty() && td.setup.is_none() { (e.at, e.cycle) = (at, cycle); } continue; }
                2 => { let (a, b) = (t[0].to_le_bytes(), t[1].to_le_bytes()); td.setup = Some([a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]]); td.input = a[0] & 0x80 != 0; td.bits.push((here, 0, 0, 0)); continue; }
                4 => td.bits.push((here, 0, 0, t[3])),
                _ => { td.bits.push((here, mem, len, t[3])); td.len += len as usize; if kind == 3 || t[3] & 1 << 4 != 0 { continue; } }
            }
            td.next = (at, cycle);
            return Some(td);
        }
        None
    }

    fn begin(&mut self, s: usize, i: usize) {
        let (slot, e) = { let s = &mut self.slots[s]; (s.id, &mut s.eps[i]) };
        let Some(mut td) = Self::next(e) else { return };
        td.off = core::mem::take(&mut e.skip).min(td.len);
        e.td = Some(td);
        if !Self::go(&mut self.host, e) {
            // no memory, or a request too large for this controller
            let td = e.td.take().unwrap();
            (e.halted, e.at, e.cycle) = (true, td.next.0, td.next.1);
            let (dci, at) = (e.dci, td.bits.last().map_or(0, |b| b.0));
            self.tell(slot, dci, at, ERROR, 0);
        }
    }
    /// Give the next piece of the transfer to the controller.
    fn go(host: &mut Host, e: &mut Ep) -> bool {
        let (Some(td), Some(q)) = (&mut e.td, &mut e.q) else { return false };
        td.now = (td.len - td.off).min(host.most(&e.shape));
        if td.setup.is_some() && td.now < td.len { return false; }
        let pages = td.now.div_ceil(4096).max(1);
        if e.buf.1 < pages {
            if e.buf.1 > 0 { pmm::low_free(e.buf.0, e.buf.1); }
            e.buf = match pmm::low_alloc(pages, 1) { Some(p) => (p, pages), None => { e.buf = (0, 0); return false; } };
        }
        if !td.input { td.copy(e.buf.0, td.now, true); }
        host.start(q, &e.shape, td.setup, e.buf.0, td.now, td.input);
        true
    }

    /// Stop what an endpoint is doing. It goes on from there, unless it is told another place.
    fn stop(&mut self, s: usize, i: usize) {
        let Old { host, slots, .. } = self;
        let e = &mut slots[s].eps[i];
        e.runs = false;
        if let Some(iso) = &mut e.iso { if let Some((at, cycle)) = iso.stop(host) { (e.at, e.cycle) = (at, cycle); } return; }
        let (Some(td), Some(q)) = (&mut e.td, &mut e.q) else { return };
        match host.stop(q) {
            (Some(code), n) => self.ended(s, i, code, n),
            (None, n) => { if td.input { td.copy(e.buf.0, n, false); } e.skip = if td.setup.is_some() { 0 } else { td.off + n }; e.td = None; }
        }
    }

    /// What the controller has finished becomes events.
    pub fn poll(&mut self) {
        for s in 0..self.slots.len() {
            for i in 0..self.slots[s].eps.len() {
                let e = &mut self.slots[s].eps[i];
                if e.iso.is_some() { if e.runs { self.feed(s, i); } continue; }
                if e.td.is_none() { continue; }
                let Some(q) = &mut e.q else { continue };
                if let Some((code, n)) = self.host.look(q) { self.ended(s, i, code, n); }
            }
        }
    }

    fn ended(&mut self, s: usize, i: usize, mut code: u32, n: usize) {
        let Old { host, slots, .. } = self;
        let (slot, e) = { let s = &mut slots[s]; (s.id, &mut s.eps[i]) };
        let Some(td) = &mut e.td else { return };
        if td.input { td.copy(e.buf.0, n, false); }
        let whole = n == td.now;
        td.off += n;
        if code == GOOD && whole && td.off < td.len && e.runs && Self::go(host, e) { return; }
        let td = e.td.take().unwrap();
        let (dci, moved) = (e.dci, td.off);
        if code == GOOD && whole && moved < td.len {
            // stopped between two pieces; or there is no memory for the next
            if !e.runs { e.skip = moved; return; }
            code = ERROR;
        }
        if code == GOOD { (e.at, e.cycle) = td.next; } else { e.halted = true; e.at = td.bits[0].0; }
        let runs = e.runs;
        let last = *td.bits.last().unwrap();
        match (code, place(&td.bits, moved)) {
            (GOOD, Some((b, left))) => {
                // short: said once at the piece, if it wants to know, or at the end
                if b.3 & (1 << 2 | 1 << 5) != 0 { self.tell(slot, dci, b.0, SHORT, left); }
                if last.0 != b.0 && last.3 & 1 << 5 != 0 && (td.setup.is_some() || b.3 & (1 << 2 | 1 << 5) == 0) { self.tell(slot, dci, last.0, if td.setup.is_some() { GOOD } else { SHORT }, last.2); }
            }
            (GOOD, None) => if last.3 & 1 << 5 != 0 { self.tell(slot, dci, last.0, GOOD, 0); },
            (_, Some((b, left))) => self.tell(slot, dci, b.0, code, left),
            (_, None) => self.tell(slot, dci, last.0, code, 0),
        }
        if code == GOOD && runs { self.begin(s, i); }
    }

    /// Isochronous endpoints: many transfers wait for their time at once.
    fn feed(&mut self, s: usize, i: usize) {
        let Old { host, slots, events, .. } = self;
        let (slot, e) = { let s = &mut slots[s]; (s.id, &mut s.eps[i]) };
        let Some(iso) = &mut e.iso else { return };
        iso.look(host, |at, code, left| events.push_back([at as u32, (at >> 32) as u32, left & 0xFF_FFFF | code << 24, 32 << 10 | (e.dci as u32) << 16 | (slot as u32) << 24 | 1]));
        while iso.room() {
            let mut one = Ep { dci: e.dci, shape: e.shape, q: None, iso: None, at: e.at, cycle: e.cycle, halted: false, runs: true, td: None, skip: 0, buf: (0, 0) };
            let td = Self::next(&mut one);
            (e.at, e.cycle) = (one.at, one.cycle);
            let Some(td) = td else { break };
            let next = td.next;
            iso.queue(host, &td.bits, td.len, (e.at, e.cycle));
            (e.at, e.cycle) = next;
        }
    }
}
impl Drop for Old { fn drop(&mut self) { for s in core::mem::take(&mut self.slots) { for e in s.eps { self.drop_ep(e); } } } }
