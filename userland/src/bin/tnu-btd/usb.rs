//! The controller's USB transport (Bluetooth Core, Vol 4 Part B) through
//! usbfs: commands are control transfers, events come on the interrupt
//! endpoint, data on the two bulk ones, the voice of headsets on the two
//! isochronous ones of the next interface.
use tnu::prelude::*;
use tnu::{fs, sys};

#[repr(C)]
struct Urb { ty: u8, ep: u8, _p: u16, status: i32, flags: u32, _p2: u32, buf: u64, len: i32, actual: i32, start: i32, packets: i32, errors: i32, signr: u32, ctx: u64, iso: [[u32; 3]; ISO] }
/// Packets of an isochronous transfer at most
const ISO: usize = 16;
const SUBMIT: u64 = 0x8038550A; const REAP: u64 = 0x4008550D; const CLAIM: u64 = 0x8004550F; const CONTROL: u64 = 0xC0185500; const DETACH: u64 = 0xC0105512; const ALT: u64 = 0x80085504; const BULK: u64 = 0xC0185502;

struct Xfer { urb: Box<Urb>, data: Vec<u8> }
#[derive(Clone, PartialEq, Debug)]
pub enum Pkt { Event(Vec<u8>), Acl(Vec<u8>), Sco(Vec<u8>) }

/// A setting of the voice interface: how much it carries each millisecond
#[derive(Clone, Copy)]
struct Alt { iface: u8, n: u8, rx: u8, tx: u8, size: usize }

pub struct Usb {
    pub fd: i32, pub path: String, pub vid: u16, pub pid: u16, pub release: u16,
    /// it calls its interface by the class that Broadcom took for itself
    pub broadcom: bool,
    ev: (u8, usize), tx: u8,
    xfers: Vec<Xfer>, evbuf: Vec<u8>, aclbuf: Vec<u8>,
    /// Intel's boot loader sends events on the bulk endpoint and takes the firmware there
    pub boot: bool,
    pub gone: bool,
    alts: Vec<Alt>, claimed: bool,
    /// the voice link: its number, the setting in use; what came of a packet; which half of a rhythm
    voice: Option<(u16, Alt)>, scobuf: Vec<u8>, odd: bool,
}

/// The class of an interface that speaks HCI. Broadcom's call theirs their own.
fn speaks(d: &[u8], class: &[u8]) -> bool {
    class == [0xE0, 1, 1] || (class == [0xFF, 1, 1] && matches!(id(d).0, 0x05AC | 0x0A5C | 0x0B05 | 0x050D | 0x13D3 | 0x413C | 0x0930 | 0x0489 | 0x04CA | 0x105B | 0x0BB4))
}
/// Is there an interface of the class for all?
fn speaks_as_all(d: &[u8]) -> bool {
    let mut i = 18;
    while i + 9 <= d.len() && d[i] >= 2 { if d[i + 1] == 4 && d[i + 5..i + 8] == [0xE0, 1, 1] { return true; } i += d[i] as usize; }
    d[4..7] == [0xE0, 1, 1]
}
/// Controllers whose descriptors do not say that they are
fn known(d: &[u8]) -> bool {
    matches!(id(d), (0x044E, 0x3001 | 0x3002) | (0x04BF, 0x030A) | (0x057C, 0x3800) | (0x05AC, 0x8213 | 0x8215 | 0x8218 | 0x821A | 0x821B | 0x821F | 0x8281) | (0x0A5C, 0x21E1) | (0x0BDB, 0x1002) | (0x0C10, 0) | (0x0E8D, 0x763F) | (0x19FF, 0x0239))
}
fn id(d: &[u8]) -> (u16, u16) { (u16::from_le_bytes([d[8], d[9]]), u16::from_le_bytes([d[10], d[11]])) }

/// The settings of the interface with isochronous endpoints
fn alts(d: &[u8]) -> Vec<Alt> {
    let (mut v, mut i, mut at): (Vec<Alt>, usize, Option<Alt>) = (Vec::new(), 18, None);
    while i + 2 <= d.len() && d[i] >= 2 && i + d[i] as usize <= d.len() {
        let x = &d[i..i + d[i] as usize];
        if x[1] == 4 && x.len() >= 9 { at = (speaks(d, &x[5..8]) || (known(d) && x[2] == 1)).then_some(Alt { iface: x[2], n: x[3], rx: 0, tx: 0, size: 0 }); }
        if x[1] == 5 && x.len() >= 7 && x[3] & 3 == 1 {
            if let Some(a) = at.as_mut() {
                if x[2] & 0x80 != 0 { a.rx = x[2]; a.size = (x[4] as usize | (x[5] as usize) << 8) & 0x7FF; } else { a.tx = x[2]; }
                if a.rx != 0 && a.tx != 0 && a.size != 0 { v.push(*a); at = None; }
            }
        }
        i += x.len();
    }
    v
}

/// The endpoints of the HCI interface: events, data in, data out.
fn endpoints(d: &[u8]) -> Option<(u8, (u8, usize), u8, u8)> {
    let (mut i, mut hci, mut num) = (18, speaks(d, &d[4..7]) || known(d), 0);
    let whole = hci;
    let (mut ev, mut rx, mut tx) = (None, None, None);
    while i + 2 <= d.len() && d[i] >= 2 && i + d[i] as usize <= d.len() {
        let x = &d[i..i + d[i] as usize];
        if x[1] == 4 && x.len() >= 9 {
            if ev.is_some() && rx.is_some() && tx.is_some() { break; }
            hci = speaks(d, &x[5..8]) || (whole && x[2] == 0);
            if hci { num = x[2]; }
        }
        if x[1] == 5 && x.len() >= 7 && hci {
            match (x[3] & 3, x[2] & 0x80 != 0) { (3, true) => ev = Some((x[2], (x[4] as usize | (x[5] as usize) << 8) & 0x7FF)), (2, true) => rx = Some(x[2]), (2, false) => tx = Some(x[2]), _ => {} }
        }
        i += x.len();
    }
    Some((num, ev?, rx?, tx?))
}

/// What is on the bus: controllers, and loaders that become one (their number)
pub fn find() -> Vec<(String, (u16, u16), bool)> {
    let mut v = Vec::new();
    for bus in fs::read_dir("/dev/bus/usb").unwrap_or_default() {
        for dev in fs::read_dir(&format!("/dev/bus/usb/{}", bus.name)).unwrap_or_default() {
            let p = format!("/dev/bus/usb/{}/{}", bus.name, dev.name);
            let Ok(d) = fs::read(&p) else { continue };
            if d.len() <= 18 { continue; }
            let i = id(&d);
            if crate::qualcomm::is_ar3011(i.0, i.1) { v.push((p, i, true)); } else if endpoints(&d).is_some() { v.push((p, i, false)); }
        }
    }
    v
}

impl Usb {
    pub fn open(path: &str) -> Result<Usb, String> {
        let d = fs::read(path).map_err(|e| format!("{}: {}", path, sys::strerror(e)))?;
        let (iface, ev, rx, tx) = endpoints(&d).ok_or("not a Bluetooth controller")?;
        let fd = sys::open(path, sys::O_RDWR | 0o2000000 | 0o4000, 0) as i32;
        if fd < 0 { return Err(format!("{}: {}", path, sys::strerror(fd as i64))); }
        let mut u = Usb::claim(fd, path, &d, iface, ev, tx)?;
        for _ in 0..4 { u.submit(3, ev.0, vec![0; ev.1.max(16)])?; }
        for _ in 0..6 { u.submit(3, rx, vec![0; 1032])?; }
        Ok(u)
    }
    /// A device that only takes a firmware, on endpoint 2
    pub fn loader(path: &str) -> Result<Usb, String> {
        let d = fs::read(path).map_err(|e| format!("{}: {}", path, sys::strerror(e)))?;
        if d.len() <= 18 { return Err(format!("{}: no descriptors", path)); }
        let fd = sys::open(path, sys::O_RDWR | 0o2000000 | 0o4000, 0) as i32;
        if fd < 0 { return Err(format!("{}: {}", path, sys::strerror(fd as i64))); }
        Usb::claim(fd, path, &d, 0, (0, 0), 2)
    }
    fn claim(fd: i32, path: &str, d: &[u8], iface: u8, ev: (u8, usize), tx: u8) -> Result<Usb, String> {
        let det = [iface as u32, 0x5516, 0, 0];
        sys::ioctl(fd, DETACH, det.as_ptr() as u64);
        let n = iface as u32;
        let r = sys::ioctl(fd, CLAIM, &n as *const u32 as u64);
        if r < 0 { sys::close(fd); return Err(format!("{}: {}", path, sys::strerror(r))); }
        let (vid, pid) = id(d);
        Ok(Usb { fd, path: path.to_string(), vid, pid, release: u16::from_le_bytes([d[12], d[13]]), broadcom: !speaks_as_all(d) || vid == 0x0A5C, ev, tx,
            xfers: Vec::new(), evbuf: Vec::new(), aclbuf: Vec::new(), boot: false, gone: false, alts: alts(d), claimed: false, voice: None, scobuf: Vec::new(), odd: false })
    }

    fn submit(&mut self, ty: u8, ep: u8, data: Vec<u8>) -> Result<(), String> { self.submit_iso(ty, ep, data, &[]) }
    fn submit_iso(&mut self, ty: u8, ep: u8, data: Vec<u8>, packets: &[usize]) -> Result<(), String> {
        // (interrupt endpoints: type 1; the kernel takes the endpoint's own)
        let ty = if ep == self.ev.0 { 1 } else { ty };
        let mut iso = [[0u32; 3]; ISO];
        for (d, n) in iso.iter_mut().zip(packets) { d[0] = *n as u32; }
        let mut x = Xfer { urb: Box::new(Urb { ty, ep, _p: 0, status: 0, flags: if packets.is_empty() { 0 } else { 2 }, _p2: 0, buf: 0, len: data.len() as i32, actual: 0, start: 0, packets: packets.len() as i32, errors: 0, signr: 0, ctx: 0, iso }), data };
        x.urb.buf = x.data.as_ptr() as u64;
        let r = sys::ioctl(self.fd, SUBMIT, &*x.urb as *const Urb as u64);
        if r < 0 { if r == -19 { self.gone = true; } return Err(format!("USB transfer: {}", sys::strerror(r))); }
        self.xfers.push(x);
        Ok(())
    }

    pub fn command(&mut self, op: u16, params: &[u8]) -> Result<(), String> {
        let mut p = vec![op as u8, (op >> 8) as u8, params.len() as u8];
        p.extend_from_slice(params);
        if self.boot && op == 0xFC09 { return self.submit(3, self.tx, p); }
        self.control([0x20, 0, 0, 0, 0, 0], p.as_ptr() as u64, p.len()).map(|_| ()).map_err(|e| format!("command {:04x}: {}", op, e))
    }
    fn control(&mut self, setup: [u8; 6], at: u64, n: usize) -> Result<usize, String> {
        let mut c = [0u8; 24];
        c[..6].copy_from_slice(&setup);
        c[6..8].copy_from_slice(&(n as u16).to_le_bytes());
        c[8..12].copy_from_slice(&2000u32.to_le_bytes());
        c[16..24].copy_from_slice(&at.to_le_bytes());
        self.now(CONTROL, &mut c)
    }
    fn now(&mut self, what: u64, c: &mut [u8; 24]) -> Result<usize, String> {
        let r = sys::ioctl(self.fd, what, c.as_mut_ptr() as u64);
        if r < 0 { if r == -19 { self.gone = true; } return Err(sys::strerror(r).to_string()); }
        Ok(r as usize)
    }
    /// A request of the maker's own, with an answer of at most `n` bytes
    pub fn ask(&mut self, ty: u8, req: u8, value: u16, index: u16, n: usize) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; n];
        let ([v, w], [i, j]) = (value.to_le_bytes(), index.to_le_bytes());
        let got = self.control([ty, req, v, w, i, j], b.as_mut_ptr() as u64, n).map_err(|e| format!("request {:02x}: {}", req, e))?;
        b.truncate(got);
        Ok(b)
    }
    /// ... with something to tell
    pub fn tell(&mut self, ty: u8, req: u8, value: u16, index: u16, d: &[u8]) -> Result<(), String> {
        let ([v, w], [i, j]) = (value.to_le_bytes(), index.to_le_bytes());
        self.control([ty, req, v, w, i, j], d.as_ptr() as u64, d.len()).map(|_| ()).map_err(|e| format!("request {:02x}: {}", req, e))
    }
    /// Firmware for the data endpoint, waited for
    pub fn bulk(&mut self, d: &[u8]) -> Result<(), String> {
        let mut c = [0u8; 24];
        c[..4].copy_from_slice(&(self.tx as u32).to_le_bytes());
        c[4..8].copy_from_slice(&(d.len() as u32).to_le_bytes());
        c[8..12].copy_from_slice(&3000u32.to_le_bytes());
        c[16..24].copy_from_slice(&(d.as_ptr() as u64).to_le_bytes());
        match self.now(BULK, &mut c) { Ok(n) if n == d.len() => Ok(()), Ok(n) => Err(format!("firmware: {} bytes of {} taken", n, d.len())), Err(e) => Err(format!("firmware: {}", e)) }
    }
    pub fn acl(&mut self, p: Vec<u8>) -> Result<(), String> { self.submit(3, self.tx, p) }

    // -------------------------------------------------------------- voice

    /// Can this controller carry voice at all?
    pub fn voice(&self) -> bool { !self.alts.is_empty() }
    /// The link `h` carries voice from now on, `wide` as mSBC. `mtu`: the
    /// largest packet the controller takes.
    pub fn voice_on(&mut self, h: u16, wide: bool, mtu: usize) -> Result<(), String> {
        self.voice_off();
        let has = |n: u8| self.alts.iter().find(|a| a.n == n).copied();
        // 16-bit samples need 17 bytes each millisecond; mSBC 9, or a packet of 60 at once
        let alt = if wide { has(6).or(has(3).filter(|_| mtu >= 72 && self.vid == 0x0BDA)).or(has(1)) } else { has(2).or(self.alts.iter().find(|a| a.size >= 17).copied()) }.ok_or("no fitting endpoints")?;
        let n = alt.iface as u32;
        if !self.claimed {
            let det = [n, 0x5516, 0, 0];
            sys::ioctl(self.fd, DETACH, det.as_ptr() as u64);
            let r = sys::ioctl(self.fd, CLAIM, &n as *const u32 as u64);
            if r < 0 { return Err(format!("interface {}: {}", n, sys::strerror(r))); }
            self.claimed = true;
        }
        self.alt(n, alt.n as u32)?;
        self.voice = Some((h, alt));
        for _ in 0..4 { self.listen(alt)?; }
        Ok(())
    }
    fn alt(&mut self, iface: u32, n: u32) -> Result<(), String> {
        let a = [iface, n];
        let r = sys::ioctl(self.fd, ALT, a.as_ptr() as u64);
        if r < 0 { return Err(format!("setting {} of interface {}: {}", n, iface, sys::strerror(r))); }
        Ok(())
    }
    /// 8 ms of listening
    fn listen(&mut self, a: Alt) -> Result<(), String> { self.submit_iso(0, a.rx, vec![0; a.size * 8], &[a.size; 8]) }
    pub fn voice_off(&mut self) {
        // (the transfers under way end with the endpoints)
        if let Some((_, a)) = self.voice.take() { self.scobuf.clear(); let _ = self.alt(a.iface as u32, 0); }
    }
    /// One packet for the headset. When the controller does not keep up it is left out.
    pub fn say(&mut self, h: u16, p: &[u8]) {
        let Some((_, a)) = self.voice.filter(|v| v.0 == h) else { return };
        if p.is_empty() || p.len() > 255 || self.xfers.iter().filter(|x| x.urb.ep == a.tx).count() >= 12 { return; }
        let mut d = vec![h as u8, (h >> 8) as u8, p.len() as u8];
        d.extend_from_slice(p);
        let mut n: Vec<usize> = d.chunks(a.size).map(|c| c.len()).collect();
        // a packet at once, then silence until the next is due: every 7.5 ms
        if a.n == 6 { self.odd = !self.odd; n.resize(7 + self.odd as usize, 0); }
        if n.len() > ISO { return; }
        let _ = self.submit_iso(0, a.tx, d, &n);
    }
    /// Voice packets begin with their link's number and length; USB cuts them too.
    fn heard(&mut self, x: &Xfer, h: u16, out: &mut Vec<Pkt>) {
        let mut at = 0;
        for i in 0..x.urb.packets as usize {
            // (written by the kernel behind the compiler's back)
            let [len, n, st] = unsafe { core::ptr::read_volatile(&x.urb.iso[i]) };
            let d = x.data.get(at..at + n.min(len) as usize).unwrap_or(&[]);
            at += len as usize;
            if st != 0 { self.scobuf.clear(); continue; }
            self.scobuf.extend_from_slice(d);
            while self.scobuf.len() >= 3 {
                if u16::from_le_bytes([self.scobuf[0], self.scobuf[1]]) & 0xFFF != h { self.scobuf.clear(); break; }
                let n = 3 + self.scobuf[2] as usize;
                if self.scobuf.len() < n { break; }
                out.push(Pkt::Sco(self.scobuf.drain(..n).collect()));
            }
        }
    }

    /// What has come in since the last time. (USB cuts packets at will: they
    /// are put together again by the lengths in their headers.)
    pub fn reap(&mut self) -> Vec<Pkt> {
        let mut out = Vec::new();
        loop {
            let mut at = 0u64;
            let r = sys::ioctl(self.fd, REAP, &mut at as *mut u64 as u64);
            if r < 0 { if r == -19 { self.gone = true; } break; }
            let Some(i) = self.xfers.iter().position(|x| &*x.urb as *const Urb as u64 == at) else { continue };
            let x = self.xfers.swap_remove(i);
            if x.urb.ty == 0 {
                if let Some((h, a)) = self.voice.filter(|v| v.1.rx == x.urb.ep) {
                    let st = unsafe { core::ptr::read_volatile(&x.urb.status) };
                    // (one from before the endpoints were set up anew)
                    if st == -108 || st == -2 { continue; }
                    self.heard(&x, h, &mut out);
                    let _ = self.listen(a);
                }
                continue;
            }
            if x.urb.ep & 0x80 == 0 { continue; }
            // (written by the kernel behind the compiler's back)
            let (st, n) = unsafe { (core::ptr::read_volatile(&x.urb.status), core::ptr::read_volatile(&x.urb.actual)) };
            let d = &x.data[..(n.max(0) as usize).min(x.data.len())];
            if x.urb.ep == self.ev.0 || self.boot { self.evbuf.extend_from_slice(d); } else { self.aclbuf.extend_from_slice(d); }
            while self.evbuf.len() >= 2 && self.evbuf.len() >= 2 + self.evbuf[1] as usize { let n = 2 + self.evbuf[1] as usize; out.push(Pkt::Event(self.evbuf.drain(..n).collect())); }
            while self.aclbuf.len() >= 4 {
                let n = 4 + u16::from_le_bytes([self.aclbuf[2], self.aclbuf[3]]) as usize;
                if self.aclbuf.len() < n { break; }
                out.push(Pkt::Acl(self.aclbuf.drain(..n).collect()));
            }
            if matches!(st, -19 | -108) { self.gone = true; break; }
            let (ep, len) = (x.urb.ep, x.data.len());
            if self.submit(3, ep, vec![0; len]).is_err() { break; }
        }
        out
    }
}
impl Drop for Usb { fn drop(&mut self) { sys::close(self.fd); } }
