//! /dev/hidrawN: the reports of a HID device as they are, for programs that
//! know it better than we do: security keys (FIDO), game controllers (Steam,
//! SDL), keyboards and mice with lamps and profiles, uninterruptible power
//! supplies. Every HID interface has one, whether it is an input device too
//! (hid.rs) or not. The interface is Linux's (include/uapi/linux/hidraw.h).
//!
//! Reports come from xhci.rs and uhid.rs, in an interrupt too; what goes to
//! the device waits for it, with nothing locked.
use super::hiddev::Who;
use super::touchpad::{self, Kind as Sort};
use super::uhid::Uhid;
use crate::fs::devfile::{self, DevFile};
use crate::fs::vfs::{self, Device, Kind, Node};
use crate::syscall::{get, put_bytes, uslice};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use spin::Mutex;

/// Linux takes the number as it comes; programs read it from /sys
pub const MAJOR: u32 = 243;
const MOST: usize = 64;
/// Reports that wait for a program that does not read (the newest are dropped then), and bytes in one.
const QUEUE: usize = 64;
const LONGEST: usize = 16384;
/// The group of whoever sits at the computer
const SEAT: u32 = 120;

/// The kinds of reports, by their numbers in a request to the device
pub const INPUT: u8 = 1; pub const OUTPUT: u8 = 2; pub const FEATURE: u8 = 3;

/// How the device is spoken to
pub enum Wire {
    /// device, interface, and the endpoint for what goes out
    Usb { uid: u32, iface: u8, out: Option<u8> },
    /// a program stands behind it
    Program(Weak<Uhid>),
}

pub struct Raw { n: usize, who: Who, desc: Vec<u8>, seat: bool, wire: Wire, files: Mutex<Vec<Arc<Client>>>, gone: AtomicBool, busy: AtomicBool,
    /// its directory in /sys
    at: Mutex<Option<String>> }
struct Client { q: Mutex<VecDeque<Vec<u8>>>, revoked: AtomicBool }

static ALL: Mutex<Vec<Arc<Raw>>> = Mutex::new(Vec::new());
/// Those that have come (true) or gone: their files are made and removed in process context.
static NEWS: Mutex<Vec<(Arc<Raw>, bool)>> = Mutex::new(Vec::new());
static WAITING: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// After the failure of a program (guard.rs).
pub fn let_go() {
    use crate::guard::unlock;
    unlock(&ALL); unlock(&NEWS);
    for r in ALL.lock().iter() { unlock(&r.files); unlock(&r.at); r.busy.store(false, Release); for c in r.files.lock().iter() { unlock(&c.q); } }
}

/// May whoever sits at the computer have it? Security keys and game controllers are made for programs of
/// theirs. What says of itself that it has keys to type or a pointer is root's: its reports are what is typed.
fn for_seat(desc: &[u8], vendor: u16) -> bool {
    let f = touchpad::parse_descriptor(desc);
    let typed = f.iter().any(|f| f.page == 7 || matches!(f.top, (1, 1 | 2 | 6 | 7)));
    // (Valve's controllers describe themselves as their maker's own)
    !typed && f.iter().any(|f| f.kind == Sort::Input && matches!(f.top, (0xF1D0, 1) | (1, 4 | 5)) || vendor == 0x28DE)
}

/// A device with this description. None: it has none, or there are too many.
pub fn add(who: &Who, desc: &[u8], wire: Wire) -> Option<Arc<Raw>> {
    if desc.is_empty() { return None; }
    let seat = for_seat(desc, who.id[1]);
    let mut all = ALL.lock();
    if all.len() >= MOST { return None; }
    // (a number is not used again at once: the files of the last one may still be there)
    let from = NEXT.load(Relaxed);
    let n = (from..from + 4 * MOST).map(|n| n % (4 * MOST)).find(|n| !all.iter().any(|r| r.n == *n))?;
    NEXT.store((n + 1) % (4 * MOST), Relaxed);
    let r = Arc::new(Raw { n, who: who.clone(), desc: desc.to_vec(), seat, wire, files: Mutex::new(Vec::new()), gone: AtomicBool::new(false), busy: AtomicBool::new(false), at: Mutex::new(None) });
    all.push(r.clone());
    drop(all);
    news(r.clone(), true);
    Some(r)
}
fn news(r: Arc<Raw>, come: bool) { NEWS.lock().push((r, come)); WAITING.store(true, Release); }

/// In process context, after the devices themselves are in /sys.
pub fn service() {
    if !WAITING.load(Acquire) { return; }
    let Some(news) = NEWS.try_lock().map(|mut n| { WAITING.store(false, Release); core::mem::take(&mut *n) }) else { return };
    for (r, come) in news { if come { r.describe(); } else { r.forget(); } }
}

/// What a request with its own turn at the device gives back.
struct Turn<'a>(&'a Raw);
impl Drop for Turn<'_> { fn drop(&mut self) { self.0.busy.store(false, Release); crate::kthread::kwakeup(self.0.object() as usize); } }

impl Raw {
    fn object(&self) -> u64 { self as *const Raw as u64 }
    fn is_gone(&self) -> bool { self.gone.load(Acquire) }

    /// A report of the device (with its number, where they have one).
    pub fn input(&self, r: &[u8]) {
        if r.is_empty() { return; }
        let files = self.files.lock();
        if files.is_empty() { return; }
        for c in files.iter() { let mut q = c.q.lock(); if q.len() < QUEUE { q.push_back(r.to_vec()); } }
        drop(files);
        crate::proc::tell(self.object());
    }

    /// It was unplugged, or somebody else drives it now.
    pub fn remove(self: &Arc<Self>) {
        if self.gone.swap(true, AcqRel) { return; }
        ALL.lock().retain(|r| !Arc::ptr_eq(r, self));
        news(self.clone(), false);
        crate::proc::tell(self.object());
    }

    /// One request after the other. (Error: a signal came first.)
    fn turn(&self) -> Result<Turn<'_>, i64> {
        while self.busy.swap(true, AcqRel) { if crate::kthread::ksleep(self.object() as usize, 100, true) == crate::kthread::Wake::Interrupted { return Err(-4); } }
        Ok(Turn(self))
    }

    /// A report to the device: its number (0: they have none), then what is in it. `plain`: by a request in
    /// any case, and not by the endpoint for what goes out. The bytes sent.
    fn send(&self, kind: u8, b: &[u8], plain: bool) -> Result<i64, i64> {
        if b.len() < 2 || b.len() > LONGEST { return Err(-22); }
        let _turn = self.turn()?;
        if self.is_gone() { return Err(-19); }
        let body = if b[0] == 0 { &b[1..] } else { b };
        match &self.wire {
            Wire::Usb { uid, iface, out: Some(ep) } if kind == OUTPUT && !plain => super::xhci::hid_send(*uid, *iface, *ep, body)?,
            Wire::Usb { uid, iface, .. } => { super::xhci::hid_request(*uid, *iface, true, kind, b[0], &mut body.to_vec())?; }
            Wire::Program(p) => p.upgrade().ok_or(-19i64)?.send(kind, b, plain)?,
        }
        Ok(b.len() as i64)
    }
    /// Ask the device for its report `id`, of `len` bytes with the number.
    fn ask(&self, kind: u8, id: u8, len: usize) -> Result<Vec<u8>, i64> {
        if len < 2 || len > LONGEST { return Err(-22); }
        let _turn = self.turn()?;
        if self.is_gone() { return Err(-19); }
        match &self.wire {
            Wire::Usb { uid, iface, .. } => {
                // (without numbers the report begins behind the place for it)
                let at = (id == 0) as usize;
                let mut b = alloc::vec![0u8; (len - at).min(4096)];
                let n = super::xhci::hid_request(*uid, *iface, false, kind, id, &mut b)?;
                b.truncate(n);
                if at == 1 { b.insert(0, 0); }
                Ok(b)
            }
            Wire::Program(p) => { let mut b = p.upgrade().ok_or(-19i64)?.ask(kind, id)?; b.truncate(len); Ok(b) }
        }
    }

    // -------------------------------------------------------------- /dev and /sys

    fn name(&self) -> String { format!("hidraw{}", self.n) }
    fn uevent(&self) -> String { format!("MAJOR={}\nMINOR={}\nDEVNAME={}\n", MAJOR, self.n, self.name()) }

    /// Linux's layout, by which programs find out whose the reports are:
    /// 1-4:1.0/0003:1050:0407.0002/hidraw/hidraw1
    fn describe(&self) {
        static COUNT: AtomicUsize = AtomicUsize::new(1);
        let (name, id) = (self.name(), self.who.id);
        let hid = format!("{:04X}:{:04X}:{:04X}.{:04X}", id[0], id[1], id[2], COUNT.fetch_add(1, Relaxed) & 0xFFFF);
        let parent = match self.wire { Wire::Usb { uid, iface, .. } => super::usbsysfs::iface_of(uid, iface), Wire::Program(_) => None }.unwrap_or(String::from("/sys/devices/virtual/misc/uhid"));
        let text = |p: String, s: &[u8]| { let _ = vfs::create(&p, Kind::File(Vec::from(s)), 0o444, 0, 0); };
        let link = |p: String, to: &str| { let _ = vfs::create(&p, Kind::Symlink(String::from(to)), 0o777, 0, 0); };
        let of = format!("{}/{}", parent, hid);
        let at = format!("{}/hidraw/{}", of, name);
        for d in [&at[..], "/sys/class/hidraw", "/sys/bus/hid/devices", "/sys/dev/char"] { let _ = vfs::mkdir_p(d, 0o755, 0, 0); }
        // (names come from the device: one line each)
        let line = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
        let about = format!("DRIVER=hid-generic\nHID_ID={:04X}:{:08X}:{:08X}\nHID_NAME={}\nHID_PHYS={}\nHID_UNIQ={}\nMODALIAS=hid:b{:04X}g0001v{:08X}p{:08X}\n",
            id[0], id[1], id[2], line(&self.who.name), line(&self.who.phys), line(&self.who.uniq), id[0], id[1], id[2]);
        text(format!("{}/uevent", of), about.as_bytes());
        text(format!("{}/report_descriptor", of), &self.desc);
        link(format!("{}/subsystem", of), "/sys/bus/hid");
        link(format!("/sys/bus/hid/devices/{}", hid), &format!("../../..{}", &of["/sys".len()..]));
        text(format!("{}/dev", at), format!("{}:{}\n", MAJOR, self.n).as_bytes());
        text(format!("{}/uevent", at), self.uevent().as_bytes());
        link(format!("{}/subsystem", at), "/sys/class/hidraw");
        link(format!("{}/device", at), "../..");
        let to = format!("../..{}", &at["/sys".len()..]);
        link(format!("/sys/class/hidraw/{}", name), &to);
        link(format!("/sys/dev/char/{}:{}", MAJOR, self.n), &to);
        let (mode, group) = if self.seat { (0o660, SEAT) } else { (0o600, 0) };
        let _ = vfs::create(&format!("/dev/{}", name), Kind::Dev(Device::Hidraw(self.n as u8)), mode, 0, group);
        crate::net::uevent("add", &at, "hidraw", &self.uevent());
        *self.at.lock() = Some(of);
    }
    fn forget(&self) {
        let Some(of) = self.at.lock().take() else { return };
        let name = self.name();
        for p in [format!("/dev/{}", name), format!("/sys/class/hidraw/{}", name), format!("/sys/dev/char/{}:{}", MAJOR, self.n), format!("/sys/bus/hid/devices/{}", of.rsplit('/').next().unwrap_or(""))] { let _ = vfs::unlink(&p, false); }
        super::usbsysfs::rmtree(&of);
        crate::net::uevent("remove", &format!("{}/hidraw/{}", of, name), "hidraw", &self.uevent());
    }
}

// ------------------------------------------------------------------ open files

struct File { raw: Arc<Raw>, me: Arc<Client>, node: Arc<Node> }

pub fn open(n: usize, node: Arc<Node>, flags: u32) -> i64 {
    let Some(raw) = ALL.lock().iter().find(|r| r.n == n).cloned() else { return -19 };
    let me = Arc::new(Client { q: Mutex::new(VecDeque::new()), revoked: AtomicBool::new(false) });
    raw.files.lock().push(me.clone());
    devfile::install(Arc::new(File { raw, me, node }), flags)
}
impl Drop for File { fn drop(&mut self) { self.raw.files.lock().retain(|c| !Arc::ptr_eq(c, &self.me)); } }

impl File {
    fn off(&self) -> bool { self.raw.is_gone() || self.me.revoked.load(Acquire) }
    fn request(&self, req: u64, arg: u64) -> Result<i64, i64> {
        let (nr, size) = (req & 0xFF, (req >> 16 & 0x3FFF) as usize);
        if req >> 8 & 0xFF != 0x48 { return Err(-25); }
        let r = &self.raw;
        let text = |s: &str| { let mut b = Vec::from(s.as_bytes()); b.push(0); b.truncate(size); put_bytes(arg, &b)?; Ok(b.len() as i64) };
        match (nr, size) {
            (1, 4) => put_bytes(arg, &(r.desc.len() as u32).to_le_bytes()).map(|_| 0), // HIDIOCGRDESCSIZE
            (2, 4100) => { // HIDIOCGRDESC { size, value[4096] }
                let n: u32 = get(arg)?;
                if n > 4095 { return Err(-22); }
                put_bytes(arg + 4, &r.desc[..r.desc.len().min(n as usize)]).map(|_| 0)
            }
            (3, 8) => { // HIDIOCGRAWINFO { bus, vendor, product }
                let mut b = [0u8; 8];
                b[..4].copy_from_slice(&(r.who.id[0] as u32).to_le_bytes()); b[4..6].copy_from_slice(&r.who.id[1].to_le_bytes()); b[6..].copy_from_slice(&r.who.id[2].to_le_bytes());
                put_bytes(arg, &b).map(|_| 0)
            }
            (4, 1..) => text(&r.who.name),
            (5, 1..) => text(&r.who.phys),
            (8, 1..) => text(&r.who.uniq),
            // HIDIOC[SG]FEATURE, [SG]INPUT, [SG]OUTPUT: the first byte is the number of the report
            (6 | 9 | 0xB, _) => { let b = uslice(arg, size)?.to_vec(); r.send(match nr { 6 => FEATURE, 9 => INPUT, _ => OUTPUT }, &b, true) }
            (7 | 0xA | 0xC, _) => {
                let id: u8 = get(arg)?;
                let b = r.ask(match nr { 7 => FEATURE, 0xA => INPUT, _ => OUTPUT }, id, size)?;
                put_bytes(arg, &b)?;
                Ok(b.len() as i64)
            }
            (0xD, 4) => { self.me.revoked.store(true, Release); crate::proc::tell(r.object()); Ok(0) } // HIDIOCREVOKE
            _ => Err(-25),
        }
    }
}
impl DevFile for File {
    fn label(&self) -> String { format!("/dev/{}", self.raw.name()) }
    fn node(&self) -> Option<Arc<Node>> { Some(self.node.clone()) }
    /// One report, or as much of it as there is room for.
    fn read(&self, buf: &mut [u8]) -> i64 {
        if self.me.revoked.load(Acquire) { return -19; }
        let Some(r) = self.me.q.lock().pop_front() else { return if self.raw.is_gone() { -5 } else { -11 } };
        let n = r.len().min(buf.len());
        buf[..n].copy_from_slice(&r[..n]);
        n as i64
    }
    fn write(&self, d: &[u8]) -> i64 {
        if self.off() { return -19; }
        if d.len() > LONGEST { return -22; }
        // (its memory can change or go while we sleep)
        self.raw.send(OUTPUT, &d.to_vec(), false).unwrap_or_else(|e| e)
    }
    fn poll(&self) -> u16 { if self.off() { 0x18 } else { 4 | !self.me.q.lock().is_empty() as u16 } }
    fn edge(&self) -> u64 { self.me.q.lock().len() as u64 }
    fn stamp(&self) -> Option<u64> { Some(self.raw.object()) }
    fn ioctl(&self, req: u64, arg: u64) -> i64 { if self.off() { return -19; } self.request(req, arg).unwrap_or_else(|e| e) }
}
