//! Commands to the controller and its answers.
use crate::usb::{Pkt, Usb};
use alloc::collections::VecDeque;
use tnu::prelude::*;
use tnu::sys;

pub struct Hci {
    pub usb: Usb,
    /// commands waiting for the controller to take another; the one it works on
    q: VecDeque<(u16, Vec<u8>)>, busy: Option<(u16, u64)>,
    /// packets that came while a command was waited for
    pub later: VecDeque<Pkt>,
    pub addr: [u8; 6], pub manufacturer: u16, pub version: u8, pub le: bool,
    /// data packets the controller has room for: (free, size), and for LE if it keeps them apart
    pub acl: (usize, usize), pub lepool: Option<(usize, usize)>,
    /// the largest voice packet; whether mSBC passes through it unharmed
    pub sco: usize, pub wide: bool,
}

pub fn now() -> u64 { sys::clock_monotonic_ms() }

impl Hci {
    pub fn new(usb: Usb) -> Hci { Hci { usb, q: VecDeque::new(), busy: None, later: VecDeque::new(), addr: [0; 6], manufacturer: 0, version: 0, le: false, acl: (0, 27), lepool: None, sco: 64, wide: false } }

    pub fn cmd(&mut self, op: u16, p: &[u8]) { self.q.push_back((op, p.to_vec())); self.pump(); }
    /// Send what waits. A command without an answer for 5 s is given up.
    pub fn pump(&mut self) {
        if self.busy.is_some_and(|b| now() < b.1) { return; }
        self.busy = None;
        if let Some((op, p)) = self.q.pop_front() { if self.usb.command(op, &p).is_ok() { self.busy = Some((op, now() + 5000)); } }
    }
    pub fn answered(&mut self, op: u16) { if self.busy.is_some_and(|b| b.0 == op) { self.busy = None; } self.pump(); }

    fn wait(&mut self, ms: u64, mut f: impl FnMut(&[u8]) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
        let end = now() + ms;
        loop {
            let mut got = None;
            for p in self.usb.reap() {
                if let Pkt::Event(e) = &p { if got.is_none() { if let Some(r) = f(e) { got = Some(r); continue; } } }
                self.later.push_back(p);
            }
            if got.is_some() { return got; }
            if now() >= end || self.usb.gone { return None; }
            poll(&mut [(self.usb.fd, 4, 0)], 50);
        }
    }
    /// One command and its answer (from the status on): only while setting up.
    pub fn sync(&mut self, op: u16, p: &[u8], ms: u64) -> Result<Vec<u8>, String> {
        self.usb.command(op, p)?;
        let r = self.wait(ms, |e| match e[0] {
            0x0E if e.len() >= 6 && u16::from_le_bytes([e[3], e[4]]) == op => Some(e[5..].to_vec()),
            0x0F if e.len() >= 6 && u16::from_le_bytes([e[4], e[5]]) == op => Some(vec![e[2]]),
            _ => None,
        }).ok_or_else(|| format!("command {:04x}: no answer", op))?;
        if r[0] != 0 { return Err(format!("command {:04x}: error {:02x}", op, r[0])); }
        Ok(r)
    }
    /// One command, and exactly this event after it
    pub fn expect(&mut self, op: u16, p: &[u8], want: &[u8], ms: u64) -> Result<(), String> {
        self.usb.command(op, p)?;
        let e = self.wait(ms, |e| (e[0] == want[0]).then(|| e.to_vec())).ok_or_else(|| format!("command {:04x}: no answer", op))?;
        if e != want { return Err(format!("command {:04x}: an unexpected answer", op)); }
        Ok(())
    }
    pub fn wait_vendor(&mut self, sub: u8, ms: u64) -> Option<Vec<u8>> {
        let is = |e: &[u8]| (e[0] == 0xFF && e.len() >= 3 && e[2] == sub).then(|| e.to_vec());
        if let Some(i) = self.later.iter().position(|p| matches!(p, Pkt::Event(e) if is(e).is_some())) { if let Some(Pkt::Event(e)) = self.later.remove(i) { return Some(e); } }
        self.wait(ms, is)
    }

    /// The firmware, if the chip needs one
    fn firmware(&mut self) -> Result<String, String> {
        let (v, p) = (self.usb.vid, self.usb.pid);
        if v == 0x8087 && p != 0x07DA { crate::intel::setup(self) } // (07da: a CSR chip under Intel's name)
        else if crate::mediatek::is(v, p) { crate::mediatek::setup(self) }
        else if crate::qualcomm::is(v, p) { crate::qualcomm::setup(self) }
        else if crate::qualcomm::is_ar3012(v, p) && crate::qualcomm::ar3012(self)? { self.usb.gone = true; Err(String::from("Atheros AR3012: has its firmware and comes back with it")) }
        else if self.usb.broadcom { crate::broadcom::setup(self) }
        else { crate::realtek::setup(self) }
    }
    /// Reset, load firmware if the chip needs it, ask what it can do. A chip
    /// that works without what it did not get is taken as it is.
    pub fn setup(&mut self, name: &str) -> Result<String, String> {
        let fw = self.firmware();
        if self.usb.gone { return Err(fw.err().unwrap_or(String::from("the controller is gone"))); }
        match (self.start(name), fw) {
            (Ok(()), Ok(w)) => Ok(w),
            (Ok(()), Err(e)) => Ok(format!("works from its ROM ({})", e)),
            (Err(_), Err(e)) | (Err(e), Ok(_)) => Err(e),
        }
    }
    fn start(&mut self, name: &str) -> Result<(), String> {
        self.sync(0x0C03, &[], 5000)?;
        let v = self.sync(0x1001, &[], 2000)?;
        (self.version, self.manufacturer) = (v[1], u16::from_le_bytes([v[5], v[6]]));
        let a = self.sync(0x1009, &[], 2000)?;
        self.addr.copy_from_slice(&a[1..7]);
        let f = self.sync(0x1003, &[], 2000)?;
        self.le = f[5] & 0x40 != 0;
        let b = self.sync(0x1005, &[], 2000)?;
        self.sco = b[3] as usize;
        // transparent voice over eSCO; chips of other makers often say so and garble it
        self.wide = f[3] & 8 != 0 && f[4] & 0x80 != 0 && (matches!(self.manufacturer, 70 | 93) || self.manufacturer == 2 && !matches!(self.usb.pid, 0x07DC | 0x0A2A));
        self.acl = (u16::from_le_bytes([b[4], b[5]]) as usize, u16::from_le_bytes([b[1], b[2]]) as usize);
        self.sync(0x0C01, &[0xFF, 0xFF, 0xFB, 0xFF, 0x07, 0xF8, 0xBF, 0x3D], 2000)?;
        if f[7] & 0x08 != 0 { let _ = self.sync(0x0C56, &[1], 2000); } // simple pairing
        let _ = self.sync(0x0C45, &[2], 2000);                      // inquiry results with names
        let _ = self.sync(0x080F, &[5, 0], 2000);                   // sniff mode and role switch allowed
        let _ = self.sync(0x0C24, &[0x0C, 0x01, 0x1C], 2000);       // a laptop with audio
        let mut n = [0u8; 248];
        let k = name.len().min(247);
        n[..k].copy_from_slice(&name.as_bytes()[..k]);
        let _ = self.sync(0x0C13, &n, 2000);
        if self.le {
            let _ = self.sync(0x0C6D, &[1, 0], 2000);
            self.sync(0x2001, &[0x9F, 1, 0, 0, 0, 0, 0, 0], 2000)?;
            let b = self.sync(0x2002, &[], 2000)?;
            let (size, n) = (u16::from_le_bytes([b[1], b[2]]) as usize, b[3] as usize);
            if n > 0 && size > 0 { self.lepool = Some((n, size)); }
        }
        Ok(())
    }
}

/// poll(2): (descriptor, events, what happened)
pub fn poll(fds: &mut [(i32, u16, u16)], ms: i32) {
    let mut b: Vec<u8> = Vec::with_capacity(fds.len() * 8);
    for f in fds.iter() { b.extend_from_slice(&f.0.to_le_bytes()); b.extend_from_slice(&f.1.to_le_bytes()); b.extend_from_slice(&[0, 0]); }
    unsafe { sys::syscall3(7, b.as_mut_ptr() as u64, fds.len() as u64, ms as i64 as u64) };
    for (i, f) in fds.iter_mut().enumerate() { f.2 = u16::from_le_bytes([b[i * 8 + 6], b[i * 8 + 7]]); }
}
