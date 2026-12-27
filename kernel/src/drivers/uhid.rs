//! /dev/uhid: input devices whose reports a program brings, as on Linux
//! (include/uapi/linux/uhid.h). tnu-btd uses it for Bluetooth keyboards and
//! mice. Every open file is one device; it lasts until it is destroyed or
//! closed. Its keys and movements join those of the other devices
//! (input.rs); a game controller gets a device file of its own (hiddev.rs),
//! and each has one for its reports as they are (hidraw.rs).
use super::hid::Hid;
use super::hiddev::Who;
use super::hidraw::{self, Raw, Wire};
use super::touchpad;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use alloc::vec::Vec;
use spin::Mutex;

const DESTROY: u32 = 1; const START: u32 = 2; const STOP: u32 = 3; const OPEN: u32 = 4;
const OUTPUT: u32 = 6; const GET_REPORT: u32 = 9; const GET_REPLY: u32 = 10; const CREATE2: u32 = 11; const INPUT2: u32 = 12; const SET_REPORT: u32 = 13; const SET_REPLY: u32 = 14;
/// struct uhid_event: the type, then a union as large as CREATE2's part
const EVENT: usize = 4 + 128 + 64 + 64 + 2 + 2 + 4 * 4 + 4096;

pub struct Uhid { h: Mutex<Option<Hid>>, q: Mutex<VecDeque<Vec<u8>>>, raw: Mutex<Option<Arc<Raw>>>,
    /// questions to the program: their numbers, and the answers (error, bytes)
    asks: Mutex<Vec<(u32, Option<(u16, Vec<u8>)>)>> }
static ALL: Mutex<Vec<Arc<Uhid>>> = Mutex::new(Vec::new());
/// After the failure of a program (guard.rs).
pub fn let_go() { crate::guard::unlock(&ALL); for u in ALL.lock().iter() { crate::guard::unlock(&u.h); crate::guard::unlock(&u.q); crate::guard::unlock(&u.raw); crate::guard::unlock(&u.asks); } }

pub fn open(flags: u32) -> i64 { crate::fs::devfile::install(Arc::new(File(Arc::new(Uhid { h: Mutex::new(None), q: Mutex::new(VecDeque::new()), raw: Mutex::new(None), asks: Mutex::new(Vec::new()) }))), flags) }

/// From the timer: keys held down.
pub fn poll() {
    let Some(all) = ALL.try_lock() else { return };
    for u in all.iter() { if let Some(mut h) = u.h.try_lock() { if let Some(h) = h.as_mut() { h.repeat(); } } }
}

impl Uhid {
    fn tell(&self, ty: u32, rest: &[u8]) {
        let mut e = Vec::from(ty.to_le_bytes());
        e.extend_from_slice(rest);
        // (nobody reads: as on Linux, no more than 32 wait)
        { let mut q = self.q.lock(); if q.len() < 32 { q.push_back(e); } }
        crate::proc::event();
    }
    /// A question to the program, and its answer within five seconds (nothing is locked).
    fn question(&self, ty: u32, rest: &[u8]) -> Result<Vec<u8>, i64> {
        static NUMBER: AtomicU32 = AtomicU32::new(1);
        let id = NUMBER.fetch_add(1, Ordering::Relaxed);
        self.asks.lock().push((id, None));
        let mut e = Vec::from(id.to_le_bytes());
        e.extend_from_slice(rest);
        self.tell(ty, &e);
        let end = crate::arch::pit::uptime_ms() + 5000;
        let r = loop {
            if let Some((_, Some((err, b)))) = self.asks.lock().iter_mut().find(|a| a.0 == id) { break if *err == 0 { Ok(core::mem::take(b)) } else { Err(-5) }; }
            let now = crate::arch::pit::uptime_ms();
            if self.raw.lock().is_none() { break Err(-19); }
            if now >= end { break Err(-5); }
            if crate::kthread::ksleep(self as *const Uhid as usize, (end - now).min(100), true) == crate::kthread::Wake::Interrupted { break Err(-4); }
        };
        self.asks.lock().retain(|a| a.0 != id);
        r
    }
    /// A report for the device, as /dev/hidraw got it (hidraw.rs). `answer`: the program has to say that it arrived.
    pub fn send(&self, kind: u8, b: &[u8], answer: bool) -> Result<(), i64> {
        if b.len() > 4096 { return Err(-22); }
        // (what kind it is has other numbers here: feature, output, input)
        let (ty, size) = (3u8.wrapping_sub(kind), (b.len() as u16).to_le_bytes());
        if answer { let mut r = alloc::vec![b[0], ty, size[0], size[1]]; r.extend_from_slice(b); return self.question(SET_REPORT, &r).map(|_| ()); }
        let mut r = b.to_vec();
        r.resize(4096, 0);
        r.extend_from_slice(&[size[0], size[1], ty]);
        self.tell(OUTPUT, &r);
        Ok(())
    }
    /// The report `id` of the device, with its number.
    pub fn ask(&self, kind: u8, id: u8) -> Result<Vec<u8>, i64> { self.question(GET_REPORT, &[id, 3u8.wrapping_sub(kind)]) }
    fn answered(&self, id: u32, err: u16, b: &[u8]) {
        if let Some(a) = self.asks.lock().iter_mut().find(|a| a.0 == id) { a.1 = Some((err, b.to_vec())); }
        crate::kthread::kwakeup(self as *const Uhid as usize);
    }
}

fn rd32(d: &[u8], o: usize) -> u32 { d.get(o..o + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) }

struct File(Arc<Uhid>);
impl File {
    fn tell(&self, ty: u32, rest: &[u8]) { self.0.tell(ty, rest) }
    fn destroy(&self) -> bool {
        ALL.lock().retain(|u| !Arc::ptr_eq(u, &self.0));
        if let Some(r) = self.0.raw.lock().take() { r.remove(); hidraw::service(); }
        match self.0.h.lock().take() { Some(mut h) => { h.release(); super::evdev::service(); true } None => false }
    }
}
impl Drop for File { fn drop(&mut self) { self.destroy(); } }

impl crate::fs::devfile::DevFile for File {
    fn label(&self) -> String { String::from("/dev/uhid") }
    fn read(&self, buf: &mut [u8]) -> i64 {
        let Some(e) = self.0.q.lock().pop_front() else { return -11 };
        let n = e.len().min(buf.len());
        buf[..n].copy_from_slice(&e[..n]);
        let z = EVENT.min(buf.len());
        if z > n { buf[n..z].fill(0); }
        n.max(z) as i64
    }
    fn write(&self, d: &[u8]) -> i64 {
        if d.len() < 4 { return -22; }
        let r16 = |o: usize| d.get(o..o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as usize);
        match u32::from_le_bytes(d[..4].try_into().unwrap()) {
            CREATE2 => {
                let size = r16(260);
                let Some(rd) = d.get(280..280 + size).filter(|r| !r.is_empty() && size <= 4096) else { return -22 };
                if self.0.h.lock().is_some() { return -114; }
                let text = |b: &[u8]| String::from_utf8_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]).into_owned();
                let who = Who { name: text(&d[4..132]), phys: text(&d[132..196]), id: [r16(262) as u16, r16(264) as u16, r16(268) as u16, r16(272) as u16], uniq: text(&d[196..260]), tell: Some({ let u = Arc::downgrade(&self.0); Arc::new(move |m: &[u8]| if let Some(u) = u.upgrade() { let _ = u.send(hidraw::OUTPUT, m, false); }) }) };
                let h = Hid::of(touchpad::parse_descriptor(rd), &who);
                if h.absolute() && crate::fs::vfs::lookup("/dev/input/event4", true).is_err() { super::input::register(super::input::TABLET); }
                crate::klog!("uhid: {}", who.name);
                super::evdev::service();
                *self.0.raw.lock() = hidraw::add(&who, rd, Wire::Program(Arc::downgrade(&self.0)));
                hidraw::service();
                *self.0.h.lock() = Some(h);
                ALL.lock().push(self.0.clone());
                self.tell(START, &0u64.to_le_bytes());
                self.tell(OPEN, &[]);
            }
            INPUT2 => {
                let Some(r) = d.get(6..6 + r16(4)) else { return -22 };
                if let Some(raw) = &*self.0.raw.lock() { raw.input(r); }
                // (taken out: nothing is locked while a key does what it does)
                let Some(mut h) = self.0.h.lock().take() else { return -22 };
                h.report(r);
                *self.0.h.lock() = Some(h);
                crate::proc::event();
            }
            DESTROY => { if !self.destroy() { return -22; } self.tell(STOP, &[]); }
            GET_REPLY => { let Some(b) = d.get(12..12 + r16(10)) else { return -22 }; self.0.answered(rd32(d, 4), r16(8) as u16, b); }
            SET_REPLY => self.0.answered(rd32(d, 4), r16(8) as u16, &[]),
            GET_REPORT | SET_REPORT => {}
            _ => return -95,
        }
        d.len() as i64
    }
    fn poll(&self) -> u16 { 4 | if self.0.q.lock().is_empty() { 0 } else { 1 } }
    fn stamp(&self) -> Option<u64> { Some(crate::proc::thing::ALL) }
}
