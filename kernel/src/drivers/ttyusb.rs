//! USB serial adapters and modems as terminals: /dev/ttyUSB0 (FTDI, Prolific,
//! CP210x, CH340 and the others) and /dev/ttyACM0 (modems, Arduino boards),
//! with Linux's names, numbers and requests. The chips are driven by OpenBSD's
//! drivers; between them and this file is compat/bsd/freetnu/ucom.c.
//!
//! The nodes belong to whoever sits at the computer (the group `seat`), like
//! cameras and scanners. Such a terminal is not the controlling one of a
//! session: a program talks to a device there, nobody logs in.
use crate::fs::devfile::{self, DevFile};
use crate::fs::vfs::{self, Device, Kind, Node};
use crate::syscall::{get, put};
use crate::tty::{self, Ldisc, Termios};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use spin::Mutex;

extern "C" {
    fn freetnu_ucom_open(sc: usize) -> i32;
    fn freetnu_ucom_close(sc: usize);
    fn freetnu_ucom_param(sc: usize, speed: u32, bits: i32, stop: i32, parity: i32, wires: i32) -> i32;
    fn freetnu_ucom_set(sc: usize, what: i32, on: i32);
    fn freetnu_ucom_room(sc: usize) -> i32;
    fn freetnu_ucom_write(sc: usize, p: *mut u8, len: u32) -> i32;
    fn freetnu_ucom_more(sc: usize);
}

/// What waits to be sent, at most; what was received and nobody has read: the
/// device is not asked for more above the first, and again below the second.
const OUT: usize = 64 << 10;
const FULL: usize = 32 << 10;
const LOW: usize = 8 << 10;
const DTR: i32 = 1; const RTS: i32 = 2; const BREAK: i32 = 3;
// the wires, as TIOCMGET has them
const M_DTR: u32 = 2; const M_RTS: u32 = 4; const M_CTS: u32 = 0x20; const M_CAR: u32 = 0x40; const M_RNG: u32 = 0x80; const M_DSR: u32 = 0x100;
const CBAUD: u32 = 0o10017; const BOTHER: u32 = 0o10000; const HUPCL: u32 = 0o2000; const CRTSCTS: u32 = 1 << 31;
const SPEEDS: [u32; 31] = [0, 50, 75, 110, 134, 150, 200, 300, 600, 1200, 1800, 2400, 4800, 9600, 19200, 38400,
    57600, 115200, 230400, 460800, 500000, 576000, 921600, 1000000, 1152000, 1500000, 2000000, 2500000, 3000000, 3500000, 4000000];

struct St { ld: Ldisc, out: VecDeque<u8>, sending: bool, full: bool, stopped: bool, wires: u32, excl: bool, opens: u32, speed: u32, counts: [u32; 11] }
pub struct Port { id: i32, acm: bool, n: usize, uid: u32, iface: u8, port: u8, sc: usize, gone: AtomicBool, busy: AtomicBool, at: Mutex<Option<String>>, st: Mutex<St> }

static ALL: Mutex<Vec<Arc<Port>>> = Mutex::new(Vec::new());
static NEWS: Mutex<Vec<(Arc<Port>, bool)>> = Mutex::new(Vec::new());
static WAITING: AtomicBool = AtomicBool::new(false);
static IDS: AtomicI32 = AtomicI32::new(0);
/// Closed by their last user: the thread sends what is left and closes the device.
static CLOSING: Mutex<Vec<Arc<Port>>> = Mutex::new(Vec::new());
static CHAN: u8 = 0;

fn by_id(id: i32) -> Option<Arc<Port>> { ALL.lock().iter().find(|p| p.id == id).cloned() }
fn news(p: Arc<Port>, come: bool) { NEWS.lock().push((p, come)); WAITING.store(true, Release); crate::services::ask(crate::services::DEVICES); crate::proc::event(); }

// ------------------------------------------------------------------ for ucom.c

#[no_mangle]
pub extern "C" fn freetnu_tty_new(sc: usize, uid: u32, iface: i32, port: i32, modem: i32) -> i32 {
    let mut l = ALL.lock();
    let acm = modem != 0;
    let Some(n) = (0..128).find(|n| !l.iter().any(|p| p.acm == acm && p.n == *n)) else { return -1 };
    // 9600 8N1 at first; what is set stays until the device is pulled out
    let mut ld = Ldisc::new();
    ld.t.cflag = 0o15 | 0o60 | 0o200 | HUPCL | 0o4000;
    let p = Arc::new(Port { id: IDS.fetch_add(1, Relaxed), acm, n, uid, iface: iface as u8, port: port as u8, sc, gone: AtomicBool::new(false), busy: AtomicBool::new(false), at: Mutex::new(None),
        st: Mutex::new(St { ld, out: VecDeque::new(), sending: false, full: false, stopped: false, wires: 0, excl: false, opens: 0, speed: 9600, counts: [0; 11] }) });
    if l.is_empty() && p.id == 0 { crate::kthread::spawn("ttyusb", closer); }
    l.push(p.clone());
    drop(l);
    crate::klog!("tty: {}", p.name());
    let id = p.id;
    news(p, true);
    id
}

#[no_mangle]
pub extern "C" fn freetnu_tty_gone(id: i32) {
    let Some(p) = by_id(id) else { return };
    p.gone.store(true, Release);
    if p.st.lock().opens == 0 { ALL.lock().retain(|q| q.id != id); }
    p.tell();
    news(p, false);
}

#[no_mangle]
pub extern "C" fn freetnu_tty_input(id: i32, d: *const u8, len: u32) -> i32 {
    let Some(p) = by_id(id) else { return 0 };
    let d = unsafe { core::slice::from_raw_parts(d, len as usize) };
    let mut echo = Vec::new();
    let mut s = p.st.lock();
    s.counts[5] += len;
    let xon = s.ld.t.iflag & tty::IXON != 0;
    let (start, stop) = (s.ld.t.cc[8], s.ld.t.cc[9]);
    for &b in d {
        if xon && (b == start || b == stop) { s.stopped = b == stop; continue; }
        s.ld.input(b, &mut echo);
    }
    if !echo.is_empty() { let t = s.ld.t; tty::opost(&t, &echo, &mut s.out); }
    s.full = s.ld.available() > FULL;
    let more = !s.full;
    drop(s);
    p.kick();
    p.tell();
    more as i32
}

#[no_mangle]
pub extern "C" fn freetnu_tty_sent(id: i32) {
    let Some(p) = by_id(id) else { return };
    p.st.lock().sending = false;
    p.kick();
    p.tell();
}

#[no_mangle]
pub extern "C" fn freetnu_tty_status(id: i32, lsr: u8, msr: u8) {
    let Some(p) = by_id(id) else { return };
    let mut s = p.st.lock();
    let new = [(0x10, M_CTS), (0x20, M_DSR), (0x40, M_RNG), (0x80, M_CAR)].iter().filter(|b| msr & b.0 != 0).fold(s.wires & (M_DTR | M_RTS), |a, b| a | b.1);
    for (i, b) in [M_CTS, M_DSR, M_RNG, M_CAR].iter().enumerate() { if (new ^ s.wires) & b != 0 { s.counts[i] += 1; } }
    // break, framing, parity, overrun
    for (b, i) in [(0x10, 9), (0x08, 6), (0x04, 8), (0x02, 7)] { if lsr & b != 0 { s.counts[i] += 1; } }
    s.wires = new;
    drop(s);
    p.tell();
}

// ------------------------------------------------------------------ the port

struct Turn<'a>(&'a Port);
impl Drop for Turn<'_> { fn drop(&mut self) { self.0.busy.store(false, Release); crate::kthread::kwakeup(self.0.chan()); } }

impl Port {
    fn name(&self) -> String { format!("tty{}{}", if self.acm { "ACM" } else { "USB" }, self.n) }
    fn major(&self) -> u32 { if self.acm { 166 } else { 188 } }
    fn chan(&self) -> usize { self as *const Port as usize }
    fn tell(&self) { crate::proc::tell(self.chan() as u64); crate::kthread::kwakeup(self.chan()); }
    fn gone(&self) -> bool { self.gone.load(Acquire) }
    /// Opening, closing and setting up go one after the other.
    fn turn(&self) -> Turn<'_> { while self.busy.swap(true, AcqRel) { crate::kthread::ksleep(self.chan(), 100, false); } Turn(self) }

    /// Send what there is, one transfer at a time.
    fn kick(&self) {
        if self.gone() { return; }
        let mut s = self.st.lock();
        if s.sending || s.stopped || s.out.is_empty() || s.opens == 0 { return; }
        let n = s.out.len().min(unsafe { freetnu_ucom_room(self.sc) }.max(1) as usize);
        let mut d: Vec<u8> = s.out.drain(..n).collect();
        s.sending = true;
        s.counts[4] += n as u32;
        drop(s);
        if unsafe { freetnu_ucom_write(self.sc, d.as_mut_ptr(), n as u32) } == 0 { let mut s = self.st.lock(); s.sending = false; s.out.clear(); }
    }

    /// Until everything is sent, or `ms`. False: a signal came.
    fn drain(&self, ms: u64, intr: bool) -> bool {
        let end = crate::arch::pit::uptime_ms() + ms;
        loop {
            if self.gone() || { let s = self.st.lock(); s.out.is_empty() && !s.sending } || crate::arch::pit::uptime_ms() >= end { return true; }
            if crate::kthread::ksleep(self.chan(), 100, intr) == crate::kthread::Wake::Interrupted { return false; }
        }
    }

    /// The speed and the shape of a character, as the termios have them.
    fn param(&self) -> i32 {
        let (c, speed) = { let s = self.st.lock(); (s.ld.t.cflag, s.speed) };
        if speed == 0 { return 0; }
        let parity = if c & 0o400 == 0 { 0 } else if c & 0o1000 != 0 { 1 } else { 2 };
        unsafe { freetnu_ucom_param(self.sc, speed, 5 + (c >> 4 & 3) as i32, if c & 0o100 != 0 { 2 } else { 1 }, parity, (c & CRTSCTS != 0) as i32) }
    }

    fn wire(&self, bits: u32, on: bool) {
        for (b, w) in [(M_DTR, DTR), (M_RTS, RTS)] {
            if bits & b == 0 { continue; }
            { let mut s = self.st.lock(); if on { s.wires |= b; } else { s.wires &= !b; } }
            unsafe { freetnu_ucom_set(self.sc, w, on as i32); }
        }
    }

    fn set_termios(&self, t: Termios, speed: Option<u32>, flush: bool) {
        let _turn = self.turn();
        let mut s = self.st.lock();
        let (old, was) = (s.ld.t, s.speed);
        if t.cflag & CBAUD != BOTHER || speed.is_none() {
            let i = (t.cflag & 15) as usize + if t.cflag & BOTHER != 0 { 15 } else { 0 };
            if t.cflag & CBAUD != BOTHER { s.speed = SPEEDS[i.min(30)]; }
        } else { s.speed = speed.unwrap(); }
        s.ld.set_termios(t, flush);
        if t.iflag & tty::IXON == 0 { s.stopped = false; }
        let (now, more) = (s.speed, core::mem::take(&mut s.full));
        drop(s);
        if (old.cflag ^ t.cflag) & !HUPCL != 0 || was != now {
            if now == 0 { self.wire(M_DTR | M_RTS, false); }
            else {
                if was == 0 { self.wire(M_DTR | M_RTS, true); }
                // what the chip cannot do stays as it was
                if self.param() != 0 { let mut s = self.st.lock(); s.ld.t.cflag = old.cflag; s.speed = was; }
            }
        }
        if more { unsafe { freetnu_ucom_more(self.sc); } }
        self.kick();
        self.tell();
    }

    fn ioctl(&self, req: u32, arg: u64) -> Result<i64, i64> {
        const EINTR: i64 = -4;
        let intr = |ok: bool| if ok { Ok(()) } else { Err(EINTR) };
        match req {
            0x5401 => { let t = self.st.lock().ld.t; put(arg, t)?; }
            0x5402 | 0x5403 | 0x5404 => {
                let t = get::<Termios>(arg)?;
                if req != 0x5402 { intr(self.drain(30_000, true))?; }
                self.set_termios(t, None, req == 0x5404);
            }
            // TCGETS2, TCSETS2, TCSETSW2, TCSETSF2: any speed there is
            0x802C_542A => { let (t, v) = { let s = self.st.lock(); (s.ld.t, s.speed) }; put(arg, t)?; put(arg + 36, [v, v])?; }
            0x402C_542B..=0x402C_542D => {
                let (t, v) = (get::<Termios>(arg)?, get::<[u32; 2]>(arg + 36)?);
                if req != 0x402C_542B { intr(self.drain(30_000, true))?; }
                self.set_termios(t, Some(v[1]), req == 0x402C_542D);
            }
            0x5409 | 0x5425 => { // TCSBRK, TCSBRKP
                intr(self.drain(30_000, true))?;
                if req == 0x5425 || arg == 0 {
                    unsafe { freetnu_ucom_set(self.sc, BREAK, 1); }
                    let end = crate::arch::pit::uptime_ms() + if req == 0x5425 && arg != 0 { arg.min(100) * 100 } else { 250 };
                    while !self.gone() { let now = crate::arch::pit::uptime_ms(); if now >= end { break; } crate::kthread::ksleep(&CHAN as *const u8 as usize + 1, end - now, false); }
                    unsafe { freetnu_ucom_set(self.sc, BREAK, 0); }
                }
            }
            0x5427 | 0x5428 => unsafe { freetnu_ucom_set(self.sc, BREAK, (req == 0x5427) as i32) },
            0x540A => { // TCXONC
                match arg { 0 => self.st.lock().stopped = true, 1 => { self.st.lock().stopped = false; self.kick(); } 2 | 3 => {} _ => return Err(-22) }
            }
            0x540B => { // TCFLSH
                if arg > 2 { return Err(-22); }
                let more = { let mut s = self.st.lock(); if arg != 1 { s.ld.flush(); } if arg != 0 { s.out.clear(); } arg != 1 && core::mem::take(&mut s.full) };
                if more { unsafe { freetnu_ucom_more(self.sc); } }
                self.tell();
            }
            0x540C | 0x540D => self.st.lock().excl = req == 0x540C, // TIOCEXCL, TIOCNXCL
            0x5440 => { let e = self.st.lock().excl as i32; put(arg, e)?; }
            0x5411 => { let n = self.st.lock().out.len() as i32; put(arg, n)?; } // TIOCOUTQ
            0x541B => { let n = self.st.lock().ld.available() as i32; put(arg, n)?; } // FIONREAD
            0x5413 => { let w = self.st.lock().ld.winsize.unwrap_or((0, 0)); put(arg, [w.0, w.1, 0u16, 0u16])?; }
            0x5414 => { let w = get::<[u16; 4]>(arg)?; self.st.lock().ld.winsize = Some((w[0], w[1])); }
            0x5415 => { let w = self.st.lock().wires; put(arg, w)?; } // TIOCMGET
            0x5416 | 0x5417 => { let b = get::<u32>(arg)?; let _turn = self.turn(); self.wire(b, req == 0x5416); }
            0x5418 => { let b = get::<u32>(arg)?; let _turn = self.turn(); self.wire(b & (M_DTR | M_RTS), true); self.wire(!b & (M_DTR | M_RTS), false); }
            0x545C => { // TIOCMIWAIT
                let was = self.st.lock().counts;
                let ask = [M_CTS, M_DSR, M_RNG, M_CAR];
                loop {
                    let now = self.st.lock().counts;
                    if (0..4).any(|i| arg as u32 & ask[i] != 0 && now[i] != was[i]) { break; }
                    if self.gone() { return Err(-5); }
                    if crate::kthread::ksleep(self.chan(), 0, true) == crate::kthread::Wake::Interrupted { return Err(EINTR); }
                }
            }
            0x545D => { // TIOCGICOUNT: cts dsr rng dcd rx tx frame overrun parity brk
                let c = self.st.lock().counts;
                let mut v = [0u32; 20];
                v[..4].copy_from_slice(&c[..4]);
                (v[4], v[5]) = (c[5], c[4]);
                v[6..10].copy_from_slice(&c[6..10]);
                put(arg, v)?;
            }
            0x541E => { let mut v = [0u32; 18]; v[0] = 4; v[1] = self.n as u32; v[7] = 115200; put(arg, v)?; } // TIOCGSERIAL
            0x541F => { get::<[u32; 18]>(arg)?; }
            _ => return Err(-25),
        }
        Ok(0)
    }
}

/// The thread that closes: what was written last still has to go out.
fn closer() {
    loop {
        let Some(p) = ({ let mut l = CLOSING.lock(); if l.is_empty() { None } else { Some(l.remove(0)) } }) else { crate::kthread::ksleep(&CHAN as *const u8 as usize, 0, false); continue };
        p.drain(5000, false);
        let _turn = p.turn();
        if p.st.lock().opens != 0 { continue; }
        if !p.gone() {
            if p.st.lock().ld.t.cflag & HUPCL != 0 { p.wire(M_DTR | M_RTS, false); }
            unsafe { freetnu_ucom_close(p.sc); }
        }
        let mut s = p.st.lock();
        s.sending = false; s.stopped = false; s.excl = false; s.out.clear(); s.ld.flush();
        drop(s);
        if p.gone() { ALL.lock().retain(|q| q.id != p.id); }
    }
}

// ------------------------------------------------------------------ open files

pub fn open(acm: bool, n: usize, node: Arc<Node>, flags: u32) -> i64 {
    let Some(p) = ALL.lock().iter().find(|p| p.acm == acm && p.n == n && !p.gone()).cloned() else { return -6 };
    if p.st.lock().excl && !crate::syscall::is_root() { return -16; }
    let turn = p.turn();
    let first = { let mut s = p.st.lock(); s.opens += 1; s.opens == 1 };
    let file = Arc::new(File { p: p.clone(), node, nap: flags & crate::fs::file::O_NONBLOCK == 0 });
    if first {
        // (left open by one that is just closing: that is fine too)
        let e = unsafe { freetnu_ucom_open(p.sc) };
        if e != 0 || p.gone() { drop(turn); return -5; }
        p.param();
        p.wire(M_DTR | M_RTS, true);
    }
    drop(turn);
    devfile::install(file, flags)
}

struct File { p: Arc<Port>, node: Arc<Node>, /// reads may wait
    nap: bool }
impl Drop for File {
    fn drop(&mut self) {
        let last = { let mut s = self.p.st.lock(); s.opens -= 1; s.opens == 0 };
        if last { CLOSING.lock().push(self.p.clone()); crate::kthread::kwakeup(&CHAN as *const u8 as usize); }
    }
}
impl DevFile for File {
    fn label(&self) -> String { format!("/dev/{}", self.p.name()) }
    fn node(&self) -> Option<Arc<Node>> { Some(self.node.clone()) }
    fn read(&self, buf: &mut [u8]) -> i64 {
        if buf.is_empty() { return 0; }
        let p = &self.p;
        let mut s = p.st.lock();
        // VMIN 0: what comes within VTIME tenths of a second, or nothing
        let t = s.ld.t;
        if self.nap && t.lflag & tty::ICANON == 0 && t.cc[tty::VMIN] == 0 && t.cc[tty::VTIME] != 0 && s.ld.available() == 0 {
            drop(s);
            let end = crate::arch::pit::uptime_ms() + t.cc[tty::VTIME] as u64 * 100;
            loop {
                let now = crate::arch::pit::uptime_ms();
                if now >= end || p.gone() || p.st.lock().ld.available() > 0 { break; }
                if crate::kthread::ksleep(p.chan(), end - now, true) == crate::kthread::Wake::Interrupted { return -4; }
            }
            s = p.st.lock();
        }
        let r = match s.ld.read(buf) { Some(n) => n as i64, None if p.gone() => 0, None => -11 };
        let more = s.full && s.ld.available() < LOW;
        if more { s.full = false; }
        drop(s);
        if more && !p.gone() { unsafe { freetnu_ucom_more(p.sc); } }
        r
    }
    fn write(&self, d: &[u8]) -> i64 {
        if self.p.gone() { return -5; }
        let mut s = self.p.st.lock();
        // (a line end can become two characters)
        let n = d.len().min(OUT.saturating_sub(s.out.len()) / 2);
        if n == 0 && !d.is_empty() { return -11; }
        let t = s.ld.t;
        tty::opost(&t, &d[..n], &mut s.out);
        drop(s);
        self.p.kick();
        n as i64
    }
    fn poll(&self) -> u16 {
        if self.p.gone() { return 0x19; }
        let s = self.p.st.lock();
        s.ld.waiting() as u16 | if s.out.len() < OUT / 2 { 4 } else { 0 }
    }
    fn edge(&self) -> u64 { let s = self.p.st.lock(); s.counts[5] as u64 | (s.counts[4] as u64) << 32 }
    fn stamp(&self) -> Option<u64> { Some(self.p.chan() as u64) }
    fn ioctl(&self, req: u64, arg: u64) -> i64 { if self.p.gone() { return -5; } self.p.ioctl(req as u32, arg).unwrap_or_else(|e| e) }
}

// ------------------------------------------------------------------ /dev and /sys

/// In process context, after the devices themselves are in /sys.
pub fn service() {
    if !WAITING.load(Acquire) { return; }
    let Some(news) = NEWS.try_lock().map(|mut n| { WAITING.store(false, Release); core::mem::take(&mut *n) }) else { return };
    for (p, come) in news { if come { p.describe(); } else { p.forget(); } }
}

impl Port {
    fn uevent(&self) -> String { format!("MAJOR={}\nMINOR={}\nDEVNAME={}\n", self.major(), self.n, self.name()) }
    /// Linux's layout, by which programs find the adapter behind a terminal:
    /// 1-4:1.0/ttyUSB0/tty/ttyUSB0, and 1-4:1.0/tty/ttyACM0.
    fn describe(&self) {
        let name = self.name();
        let iface = super::xhci::place_of(self.uid).and_then(|(bus, num)| super::usbsysfs::dir_of(bus, num)).and_then(|d| {
            let end = format!(".{}", self.iface);
            let n = vfs::lookup(&d, true).ok()?;
            vfs::entries(&n).into_iter().map(|e| e.0).find(|e| e.contains(':') && e.ends_with(&end)).map(|e| format!("{}/{}", d, e))
        });
        let text = |p: String, s: &str| { let _ = vfs::create(&p, Kind::File(Vec::from(s.as_bytes())), 0o444, 0, 0); };
        let link = |p: String, to: &str| { let _ = vfs::create(&p, Kind::Symlink(String::from(to)), 0o777, 0, 0); };
        let at = match &iface {
            Some(i) if self.acm => format!("{}/tty/{}", i, name),
            Some(i) => {
                let d = format!("{}/{}", i, name);
                let _ = vfs::mkdir_p("/sys/bus/usb-serial/devices", 0o755, 0, 0);
                let _ = vfs::mkdir_p(&d, 0o755, 0, 0);
                text(format!("{}/port_number", d), &format!("{}\n", self.port));
                link(format!("{}/subsystem", d), "/sys/bus/usb-serial");
                link(format!("/sys/bus/usb-serial/devices/{}", name), &format!("../../..{}", &d["/sys".len()..]));
                format!("{}/tty/{}", d, name)
            }
            None => format!("/sys/devices/virtual/tty/{}", name),
        };
        for d in [&at[..], "/sys/class/tty", "/sys/dev/char"] { let _ = vfs::mkdir_p(d, 0o755, 0, 0); }
        let to = format!("../..{}", &at["/sys".len()..]);
        text(format!("{}/dev", at), &format!("{}:{}\n", self.major(), self.n));
        text(format!("{}/uevent", at), &self.uevent());
        link(format!("{}/subsystem", at), "/sys/class/tty");
        if iface.is_some() { link(format!("{}/device", at), "../.."); }
        link(format!("/sys/class/tty/{}", name), &to);
        link(format!("/sys/dev/char/{}:{}", self.major(), self.n), &to);
        let _ = vfs::create(&format!("/dev/{}", name), Kind::Dev(Device::TtyUsb(self.acm, self.n as u8)), 0o660, 0, 120);
        crate::net::uevent("add", &at, "tty", &self.uevent());
        *self.at.lock() = Some(at);
    }
    fn forget(&self) {
        let name = self.name();
        let Some(at) = self.at.lock().take() else { return };
        for p in [format!("/dev/{}", name), format!("/sys/class/tty/{}", name), format!("/sys/bus/usb-serial/devices/{}", name), format!("/sys/dev/char/{}:{}", self.major(), self.n)] { let _ = vfs::unlink(&p, false); }
        super::usbsysfs::rmtree(at.strip_suffix(&format!("/tty/{}", name)).filter(|_| !self.acm && at.contains("/usb")).unwrap_or(&at));
        crate::net::uevent("remove", &at, "tty", &self.uevent());
    }
}
