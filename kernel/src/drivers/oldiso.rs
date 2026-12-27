//! Isochronous transfers (sound, cameras) on the older USB controllers: each
//! transfer is one descriptor for one moment. EHCI and UHCI find it through
//! their table of frames, OHCI has a queue whose descriptors carry the number
//! of the frame. Many wait at once; one whose time has passed is told as
//! missed. See oldusb.rs.
use super::oldusb::{get, low, place, put, Host, Kind::*, Shape, ERROR, GOOD, BABBLE, SHORT};
use crate::arch::cpu::dma_mb;
use crate::mm::{phys_to_virt, pmm};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

const MISSED: u32 = 23;

/// A transfer that waits: its descriptor, its microframe, its place on the ring.
struct Item { slot: usize, when: u32, bits: Vec<(u64, u64, u32, u32)>, len: usize, pos: (u64, u32) }

pub(super) struct Stream {
    s: Shape,
    /// descriptors of 128 bytes, and a buffer of `size` bytes for each
    tds: u64, bufs: u64, size: usize, n: usize,
    /// OHCI: the endpoint's descriptor
    ed: u64,
    free: usize, due: u32, all: VecDeque<Item>,
}

impl Stream {
    fn td(&self, i: usize) -> u64 { self.tds + 128 * (i % self.n) as u64 }
    fn buf(&self, i: usize) -> u64 { self.bufs + (self.size * i) as u64 }
    fn pages(&self) -> (usize, usize) { (self.n / 32, (self.n * self.size).div_ceil(4096)) }
    /// microframes after which the frame numbers begin again
    fn round(h: &Host) -> u32 { if h.kind == Ohci { 65536 * 8 } else { 2048 * 8 } }
    /// from `b` to `a`
    fn since(h: &Host, a: u32, b: u32) -> i32 { let m = Self::round(h); let d = a.wrapping_sub(b) & (m - 1); if d >= m / 2 { d as i32 - m as i32 } else { d as i32 } }

    pub fn new(h: &mut Host, s: &Shape) -> Option<Stream> {
        let n = if s.every < 3 { 128 } else { 32 };
        let size = ((s.mult.clamp(1, 3) * s.mps) as usize).next_multiple_of(16).max(16);
        let mut r = Stream { s: *s, tds: 0, bufs: 0, size, n, ed: 0, free: 0, due: 0, all: VecDeque::new() };
        let (a, b) = r.pages();
        r.tds = low(a)?;
        let Some(m) = low(b) else { pmm::low_free(r.tds, a); return None };
        r.bufs = m;
        if h.kind == Ohci {
            let Some(e) = low(1) else { pmm::low_free(r.tds, a); pmm::low_free(r.bufs, b); return None };
            r.ed = e;
            put(e, s.addr as u32 | (s.ep as u32) << 7 | if s.input { 2 << 11 } else { 1 << 11 } | 1 << 15 | s.mps << 16);
            put(e + 4, r.tds as u32); put(e + 8, r.tds as u32);
            h.insert(0, e);
        }
        Some(r)
    }
    pub fn close(mut self, h: &mut Host) {
        self.stop(h);
        if self.ed != 0 { h.detach(0, self.ed); pmm::low_free(self.ed, 1); }
        let (a, b) = self.pages();
        pmm::low_free(self.tds, a); pmm::low_free(self.bufs, b);
    }
    /// (OHCI: the descriptor behind the last one has to stay free; and nothing may wait half a round)
    pub fn room(&self) -> bool { self.all.len() + 1 < self.n && self.all.len() << self.s.every < 700 * 8 }

    pub fn queue(&mut self, h: &mut Host, bits: &[(u64, u64, u32, u32)], len: usize, pos: (u64, u32)) {
        let (i, len) = (self.free % self.n, len.min(self.size));
        self.free += 1;
        let (t, buf, s) = (self.td(i), self.buf(i), self.s);
        let now = h.frame() * 8;
        if self.all.is_empty() || Self::since(h, self.due, now) < 16 { self.due = (now + 32) & (Self::round(h) - 1); }
        let when = self.due;
        self.due = (when + (1 << s.every)) & (Self::round(h) - 1);
        if !s.input {
            let (mut at, mut left) = (buf, len);
            for &(_, mem, n, _) in bits { let k = left.min(n as usize); unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(mem), phys_to_virt(at), k); } at += k as u64; left -= k; }
        }
        let entry = h.frames + 4 * (when as u64 / 8 % 1024);
        let mut kind = 0;
        match h.kind {
            Uhci => {
                put(t + 4, 1 << 23 | 1 << 25 | 1 << 24);
                put(t + 8, if s.input { 0x69 } else { 0xE1 } | (s.addr as u32) << 8 | (s.ep as u32) << 15 | ((len as u32).wrapping_sub(1) & 0x7FF) << 21);
                put(t + 12, buf as u32);
            }
            Ohci => {
                let from = if len == 0 { buf + 4 } else { buf };
                let end = from + len as u64 - 1;
                put(t + 4, from as u32 & !0xFFF);
                put(t + 8, self.td(i + 1) as u32);
                put(t + 12, end as u32);
                put(t + 16, 0xE000 | from as u32 & 0xFFF);
                put(t, 0xF << 28 | when / 8 & 0xFFFF);
                dma_mb();
                put(self.ed + 4, self.td(i + 1) as u32);
            }
            Ehci if s.speed == 3 => {
                for k in 0..8 { put(t + 4 + 4 * k, 0); }
                put(t + 36, buf as u32 & !0xFFF | (s.ep as u32) << 8 | s.addr as u32);
                put(t + 40, ((buf & !0xFFF) + 4096) as u32 | (s.input as u32) << 11 | s.mps);
                put(t + 44, s.mult.clamp(1, 3));
                put(t + 4 + 4 * (when as u64 & 7), 1 << 31 | (len as u32) << 16 | 1 << 15 | buf as u32 & 0xFFF);
            }
            Ehci => {
                // behind a hub's translator: 188 bytes fit into a microframe
                kind = 4;
                let parts = (len as u32).div_ceil(188).max(1);
                put(t + 4, (s.input as u32) << 31 | (s.tt.1 as u32) << 24 | (s.tt.0 as u32) << 16 | (s.ep as u32) << 8 | s.addr as u32);
                put(t + 8, if s.input { 0xFC01 } else { (1 << parts) - 1 });
                put(t + 16, buf as u32);
                put(t + 20, ((buf & !0xFFF) + 4096) as u32 | if s.input { 0 } else { parts | ((parts > 1) as u32) << 3 });
                put(t + 24, 1);
                put(t + 12, 1 << 31 | (len as u32) << 16 | 0x80);
            }
        }
        if h.kind != Ohci {
            put(t, get(entry));
            dma_mb();
            put(entry, t as u32 | kind);
        }
        self.all.push_back(Item { slot: i, when, bits: bits.to_vec(), len, pos });
    }

    fn unlink(&self, h: &Host, it: &Item) {
        if h.kind == Ohci { return; }
        let (mut at, t) = (h.frames + 4 * (it.when as u64 / 8 % 1024), self.td(it.slot));
        // (those of every stream stand before the queue heads)
        for _ in 0..1024 {
            let v = get(at);
            if (v & !0x1F) as u64 == t { put(at, get(t)); break; }
            if v & 1 != 0 || v & 6 == 2 { break; }
            at = (v & !0x1F) as u64;
        }
        dma_mb();
    }

    /// What has had its time: `f` is told the place on the ring, the outcome, and what is missing there.
    pub fn look(&mut self, h: &mut Host, mut f: impl FnMut(u64, u32, u32)) {
        while let Some(it) = self.all.front() {
            let late = Self::since(h, h.frame() * 8, it.when & !7);
            if late < 8 { return; }
            let (t, s) = (self.td(it.slot), &self.s);
            let (code, moved) = match h.kind {
                Uhci => {
                    let v = get(t + 4);
                    if v & 1 << 23 != 0 { (MISSED, 0) } else if v & 1 << 20 != 0 { (BABBLE, 0) } else if v & 0x66 << 16 != 0 { (ERROR, 0) } else { (GOOD, (v.wrapping_add(1) & 0x7FF) as usize) }
                }
                Ohci => {
                    // (it takes it off its queue itself, also when it is too late)
                    if get(t) >> 28 == 0xF { if late < 80 { return; } (MISSED, 0) } else {
                        let v = get(t + 16) & 0xFFFF;
                        match v >> 12 { 0 | 9 => (GOOD, if s.input { (v & 0x7FF) as usize } else { it.len }), 8 => (BABBLE, 0), 0xE | 0xF => (MISSED, 0), _ => (ERROR, 0) }
                    }
                }
                Ehci if s.speed == 3 => {
                    let v = get(t + 4 + 4 * (it.when as u64 & 7));
                    if v & 1 << 31 != 0 { (MISSED, 0) } else if v & 1 << 29 != 0 { (BABBLE, 0) } else if v & 5 << 28 != 0 { (ERROR, 0) } else { (GOOD, if s.input { (v >> 16 & 0xFFF) as usize } else { it.len }) }
                }
                Ehci => {
                    let v = get(t + 12);
                    if v & 0x80 != 0 { (MISSED, 0) } else if v & 0x10 != 0 { (BABBLE, 0) } else if v & 0x6C != 0 { (ERROR, 0) } else { (GOOD, it.len - ((v >> 16 & 0x3FF) as usize).min(it.len)) }
                }
            };
            self.unlink(h, it);
            let it = self.all.pop_front().unwrap();
            let moved = moved.min(it.len);
            if s.input && code == GOOD {
                let (mut at, mut left) = (self.buf(it.slot), moved);
                for &(_, mem, n, _) in &it.bits { let k = left.min(n as usize); unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(at), phys_to_virt(mem), k); } at += k as u64; left -= k; }
            }
            let last = it.bits.last().map_or(0, |b| b.0);
            match place(&it.bits, moved) {
                Some((b, left)) if code == GOOD => f(b.0, SHORT, left),
                _ => f(last, code, if code == GOOD { 0 } else { it.bits.last().map_or(0, |b| b.2) }),
            }
        }
    }

    /// Everything is taken back; where on the ring the first of it stands.
    pub fn stop(&mut self, h: &mut Host) -> Option<(u64, u32)> {
        let first = self.all.front().map(|i| i.pos);
        if self.all.is_empty() { return None; }
        if h.kind == Ohci { put(self.ed, get(self.ed) | 1 << 14); }
        for it in &self.all { self.unlink(h, it); }
        dma_mb();
        h.pass(2);
        self.all.clear();
        if h.kind == Ohci {
            let to = self.td(self.free) as u32;
            put(self.ed + 4, to); put(self.ed + 8, to);
            dma_mb();
            put(self.ed, get(self.ed) & !(1 << 14));
        }
        first
    }
}
