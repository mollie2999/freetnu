//! Input devices that come and go: /dev/input/event8 and up, one for each game
//! controller, pen and touch screen (hiddev.rs), and for each device a program
//! makes (/dev/uinput: Steam's virtual controllers, remote desktops, tools
//! that type). Keyboards, mice and the touchpad share the fixed ones of
//! input.rs.
//!
//! Every open file has its own queue. When the device goes, readers get
//! ENODEV, and its number is not used again soon.
use super::input::{self, EV_ABS, EV_KEY, EV_LED, EV_REL, EV_SW, EV_SYN};
use crate::fs::devfile::{self, DevFile};
use crate::syscall::{get, put_bytes};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;

pub const FIRST: usize = 8;
const LAST: usize = 190;
const EV_MSC: u16 = 4; const EV_SND: u16 = 0x12; const EV_REP: u16 = 0x14;
const MT_SLOT: u16 = input::ABS_MT_SLOT; const MT_ID: u16 = input::ABS_MT_TRACKING_ID;
/// The group of whoever sits at the computer (game controllers are theirs).
const SEAT: u32 = 120;

#[derive(Clone, Copy, Default)]
pub struct Abs { pub code: u16, pub min: i32, pub max: i32, pub fuzz: i32, pub flat: i32, pub res: i32 }

/// What a device is and what it can say.
#[derive(Clone, Default)]
pub struct Spec {
    pub name: String, pub phys: String,
    /// bus, vendor, product, version
    pub id: [u16; 4],
    pub keys: Vec<u16>, pub rel: Vec<u16>, pub abs: Vec<Abs>, pub msc: Vec<u16>, pub sw: Vec<u16>, pub led: Vec<u16>, pub snd: Vec<u16>,
    pub props: Vec<u16>, pub repeats: bool,
}
impl Spec {
    fn events(&self) -> Vec<usize> {
        let mut v = alloc::vec![0];
        for (on, e) in [(!self.keys.is_empty(), EV_KEY), (!self.rel.is_empty(), EV_REL), (!self.abs.is_empty(), EV_ABS), (!self.msc.is_empty(), EV_MSC), (!self.sw.is_empty(), EV_SW),
            (!self.led.is_empty(), EV_LED), (!self.snd.is_empty(), EV_SND), (self.repeats, EV_REP)] { if on { v.push(e as usize); } }
        v
    }
    /// What udev would call it.
    fn tag(&self) -> &'static str {
        let key = |r: core::ops::Range<u16>| self.keys.iter().any(|k| r.contains(k));
        if key(0x140..0x142) { "TABLET" } else if key(0x120..0x140) { "JOYSTICK" } else if self.props.contains(&1) && !self.abs.is_empty() { "TOUCHSCREEN" }
        else if key(0x145..0x146) { "TOUCHPAD" } else if key(0x110..0x111) { "MOUSE" } else if self.keys.iter().filter(|k| **k < 100).count() > 30 { "KEYBOARD" } else { "KEY" }
    }
}

struct Now { down: [u64; 12], abs: Vec<i32>, sw: u64, led: u64, slots: Vec<[i32; 16]>, slot: usize, told: usize, news: bool }
pub struct Evdev { pub num: usize, pub spec: Spec, now: Mutex<Now>, files: Mutex<Vec<Arc<Client>>>, grab: AtomicUsize, gone: AtomicBool, maker: Option<Arc<Uinput>> }
struct Client { id: usize, q: Mutex<VecDeque<[u8; 24]>> }

/// After the failure of a program (guard.rs).
pub fn let_go() {
    use crate::guard::unlock;
    unlock(&ALL); unlock(&NEWS);
    for e in ALL.lock().iter() { unlock(&e.now); unlock(&e.files); for c in e.files.lock().iter() { unlock(&c.q); } }
}
static ALL: Mutex<Vec<Arc<Evdev>>> = Mutex::new(Vec::new());
/// Devices that have come (true) or gone: their files are made and removed in
/// process context.
static NEWS: Mutex<Vec<(Arc<Evdev>, bool)>> = Mutex::new(Vec::new());
static WAITING: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicUsize = AtomicUsize::new(FIRST);
static CLIENTS: AtomicUsize = AtomicUsize::new(1);

/// A new device. None: there are too many.
pub fn add(spec: Spec) -> Option<Arc<Evdev>> { make(spec, None) }
fn make(mut spec: Spec, maker: Option<Arc<Uinput>>) -> Option<Arc<Evdev>> {
    for l in [&mut spec.keys, &mut spec.rel, &mut spec.msc, &mut spec.sw, &mut spec.led, &mut spec.snd, &mut spec.props] { l.sort_unstable(); l.dedup(); }
    spec.keys.retain(|k| *k < 768);
    spec.abs.sort_by_key(|a| a.code); spec.abs.dedup_by_key(|a| a.code);
    let mut all = ALL.lock();
    let mut num = NEXT.load(Ordering::Relaxed);
    for n in 0.. {
        if n > LAST - FIRST { return None; }
        if !all.iter().any(|d| d.num == num) { break; }
        num = if num >= LAST { FIRST } else { num + 1 };
    }
    NEXT.store(if num >= LAST { FIRST } else { num + 1 }, Ordering::Relaxed);
    let fingers = spec.abs.iter().find(|a| a.code == MT_SLOT).map_or(0, |a| a.max.clamp(0, 31) as usize + 1);
    let mut empty = [0; 16]; empty[(MT_ID - MT_SLOT) as usize] = -1;
    // an axis that has its middle at 0 begins there
    let abs = spec.abs.iter().map(|a| 0.clamp(a.min.min(a.max), a.max.max(a.min))).collect();
    let d = Arc::new(Evdev { num, now: Mutex::new(Now { down: [0; 12], abs, sw: 0, led: 0, slots: alloc::vec![empty; fingers], slot: 0, told: 0, news: false }),
        files: Mutex::new(Vec::new()), grab: AtomicUsize::new(0), gone: AtomicBool::new(false), maker, spec });
    all.push(d.clone());
    drop(all);
    NEWS.lock().push((d.clone(), true));
    WAITING.store(true, Ordering::Release);
    Some(d)
}

/// In process context: /dev/input/eventN and what /sys says about it.
pub fn service() {
    if !WAITING.load(Ordering::Acquire) { return; }
    let Some(news) = NEWS.try_lock().map(|mut n| { WAITING.store(false, Ordering::Release); core::mem::take(&mut *n) }) else { return };
    for (d, come) in news { if come { input::describe(&d.sys()); } else { input::forget(d.num); } }
}

/// /proc/bus/input/devices
pub(super) fn list() -> Vec<input::Sys> { ALL.lock().iter().map(|d| d.sys()).collect() }

impl Evdev {
    fn sys(&self) -> input::Sys {
        let s = &self.spec;
        let v = |l: &[u16]| l.iter().map(|x| *x as usize).collect::<Vec<usize>>();
        let tag = s.tag();
        input::Sys { d: self.num, name: s.name.clone(), phys: s.phys.clone(), id: s.id, ev: s.events(), tag_ev: s.events(), keys: v(&s.keys), rel: v(&s.rel), msc: v(&s.msc), sw: v(&s.sw), led: v(&s.led),
            abs: s.abs.iter().map(|a| a.code as usize).collect(), props: v(&s.props), parent: String::from("virtual"), uevent: "", tag: format!("ID_INPUT=1\nID_INPUT_{}=1", tag), gid: if tag == "JOYSTICK" { SEAT } else { 13 } }
    }

    /// Something happened; what is no news is not told.
    pub fn emit(&self, typ: u16, code: u16, v: i32) {
        let mut n = self.now.lock();
        match typ {
            EV_SYN if code == 0 => { if !core::mem::take(&mut n.news) { return; } drop(n); self.tell(EV_SYN, 0, 0); return; }
            EV_KEY => {
                if self.spec.keys.binary_search(&code).is_err() { return; }
                let (w, b) = (code as usize / 64, 1u64 << (code % 64));
                let was = n.down[w] & b != 0;
                if v == 2 { if !was { return; } } else if was == (v != 0) { return; }
                if v != 0 { n.down[w] |= b; } else { n.down[w] &= !b; }
            }
            EV_ABS if code == MT_SLOT => { if v >= 0 && (v as usize) < n.slots.len() { n.slot = v as usize; } return; }
            EV_ABS if (0x30..0x3F).contains(&code) && !n.slots.is_empty() => {
                let (s, c) = (n.slot, (code - MT_SLOT) as usize);
                if n.slots[s][c] == v || !self.spec.abs.iter().any(|a| a.code == code) { return; }
                n.slots[s][c] = v;
                if n.told != s { n.told = s; self.tell(EV_ABS, MT_SLOT, s as i32); }
            }
            EV_ABS => {
                let Some(i) = self.spec.abs.iter().position(|a| a.code == code) else { return };
                if n.abs[i] == v { return; }
                n.abs[i] = v;
            }
            EV_REL => if v == 0 || !self.spec.rel.contains(&code) { return; },
            EV_LED | EV_SW if code < 64 => {
                let w = if typ == EV_LED { &mut n.led } else { &mut n.sw };
                if (*w >> code & 1 != 0) == (v != 0) { return; }
                *w ^= 1 << code;
            }
            EV_MSC | EV_SND | EV_REP => {}
            _ => return,
        }
        n.news = true;
        self.tell(typ, code, v);
    }
    pub fn sync(&self) { self.emit(EV_SYN, 0, 0); }

    /// To all who have it open, or to the one who wants it alone.
    fn tell(&self, typ: u16, code: u16, v: i32) {
        if typ != EV_SYN && typ != EV_LED { input::stir(); }
        if input::paused() { return; }
        let e = input::event(typ, code, v);
        let only = self.grab.load(Ordering::Relaxed);
        for c in self.files.lock().iter().filter(|c| only == 0 || only == c.id) {
            let mut q = c.q.lock();
            // (who does not read is told that something is missing)
            if q.len() >= 1024 { q.clear(); q.push_back(input::event(EV_SYN, 3, 0)); }
            q.push_back(e);
        }
        if typ == EV_SYN { crate::proc::tell(self.object()); }
    }
    fn object(&self) -> u64 { crate::proc::thing::INPUT + self.num as u64 }

    /// It was unplugged.
    pub fn remove(self: &Arc<Self>) {
        if self.gone.swap(true, Ordering::AcqRel) { return; }
        ALL.lock().retain(|d| !Arc::ptr_eq(d, self));
        NEWS.lock().push((self.clone(), false));
        WAITING.store(true, Ordering::Release);
        crate::proc::tell(self.object());
    }

    fn ioctl(&self, me: &Client, req: u64, arg: u64) -> Result<i64, i64> {
        if req >> 8 & 0xFF != 0x45 { return Err(-25); }
        let (nr, size) = ((req & 0xFF) as u16, (req >> 16 & 0x3FFF) as usize);
        let mut out = alloc::vec![0u8; size];
        let s = &self.spec;
        let words = |out: &mut Vec<u8>, w: &[u64]| for (i, b) in out.iter_mut().enumerate() { *b = w.get(i / 8).map_or(0, |w| (w >> (i % 8 * 8)) as u8); };
        let bits = |out: &mut Vec<u8>, l: &mut dyn Iterator<Item = usize>| for b in l { if let Some(x) = out.get_mut(b / 8) { *x |= 1 << (b % 8); } };
        let text = |out: &mut Vec<u8>, t: &str| { let k = t.len().min(size.saturating_sub(1)); out[..k].copy_from_slice(&t.as_bytes()[..k]); out.truncate((k + 1).min(size)); out.len() as i64 };
        let ints = |out: &mut Vec<u8>, l: &[i32]| for (o, v) in out.chunks_exact_mut(4).zip(l) { o.copy_from_slice(&v.to_le_bytes()); };
        let w = |l: &[u16]| l.iter().map(|x| *x as usize).collect::<Vec<_>>().into_iter();
        let r = match nr {
            0x01 => { ints(&mut out, &[0x010001]); 0 }
            0x02 => { for (o, v) in out.chunks_exact_mut(2).zip(s.id) { o.copy_from_slice(&v.to_le_bytes()); } 0 }
            0x03 if req >> 30 & 2 != 0 => { if !s.repeats { return Err(-38); } ints(&mut out, &[250, 33]); 0 }
            0x06 => text(&mut out, &s.name),
            0x07 => text(&mut out, &s.phys),
            0x08 => return Err(-2),
            0x09 => { bits(&mut out, &mut w(&s.props)); size as i64 }
            0x0A => {
                let code: u32 = get(arg)?;
                if !(0x30..0x3F).contains(&code) { return Err(-22); }
                let n = self.now.lock();
                let v: Vec<i32> = core::iter::once(code as i32).chain(n.slots.iter().map(|l| l[code as usize - MT_SLOT as usize])).collect();
                ints(&mut out, &v); 0
            }
            0x18 => { words(&mut out, &self.now.lock().down); size as i64 }
            0x19 => { words(&mut out, &[self.now.lock().led]); size as i64 }
            0x1A => size as i64,
            0x1B => { words(&mut out, &[self.now.lock().sw]); size as i64 }
            0x20 => { bits(&mut out, &mut s.events().into_iter()); size as i64 }
            0x21 => { bits(&mut out, &mut w(&s.keys)); size as i64 }
            0x22 => { bits(&mut out, &mut w(&s.rel)); size as i64 }
            0x23 => { bits(&mut out, &mut s.abs.iter().map(|a| a.code as usize)); size as i64 }
            0x24 => { bits(&mut out, &mut w(&s.msc)); size as i64 }
            0x25 => { bits(&mut out, &mut w(&s.sw)); size as i64 }
            0x31 => { bits(&mut out, &mut w(&s.led)); size as i64 }
            0x32 => { bits(&mut out, &mut w(&s.snd)); size as i64 }
            0x26..=0x3F => size as i64,
            0x40..=0x7F => {
                let code = nr - 0x40;
                let i = s.abs.iter().position(|a| a.code == code).ok_or(-22i64)?;
                let (a, n) = (&s.abs[i], self.now.lock());
                let v = if code == MT_SLOT { n.slot as i32 } else { n.abs[i] };
                ints(&mut out, &[v, a.min, a.max, a.fuzz, a.flat, a.res]); 0
            }
            0x84 => 0, // EVIOCGEFFECTS: none at a time
            0x90 => {
                if arg == 0 { return self.grab.compare_exchange(me.id, 0, Ordering::AcqRel, Ordering::Relaxed).map(|_| 0).map_err(|_| -22); }
                return self.grab.compare_exchange(0, me.id, Ordering::AcqRel, Ordering::Relaxed).map(|_| 0).map_err(|_| -16);
            }
            0x91 | 0xA0 | 0x03 | 0xC0..=0xFF => return Ok(0), // EVIOCREVOKE, EVIOCSCLOCKID, EVIOCSREP, EVIOCSABS
            _ => return Err(-22),
        };
        if req >> 30 & 2 != 0 { put_bytes(arg, &out)?; }
        Ok(r)
    }
}

// ------------------------------------------------------------------ /dev/input/eventN

struct File { dev: Arc<Evdev>, me: Arc<Client>, node: Arc<crate::fs::vfs::Node> }

pub fn open(num: usize, node: Arc<crate::fs::vfs::Node>, flags: u32) -> i64 {
    let Some(dev) = ALL.lock().iter().find(|d| d.num == num).cloned() else { return -19 };
    let me = Arc::new(Client { id: CLIENTS.fetch_add(1, Ordering::Relaxed), q: Mutex::new(VecDeque::new()) });
    dev.files.lock().push(me.clone());
    devfile::install(Arc::new(File { dev, me, node }), flags)
}
impl Drop for File {
    fn drop(&mut self) {
        self.dev.files.lock().retain(|c| c.id != self.me.id);
        let _ = self.dev.grab.compare_exchange(self.me.id, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}
impl DevFile for File {
    fn label(&self) -> String { format!("/dev/input/event{}", self.dev.num) }
    fn node(&self) -> Option<Arc<crate::fs::vfs::Node>> { Some(self.node.clone()) }
    fn read(&self, buf: &mut [u8]) -> i64 {
        // a 32-bit program's have a time of two 32-bit numbers in front
        let one = if crate::proc::with_current(|p| p.c32.on) { 16 } else { 24 };
        if buf.len() < one { return -22; }
        let mut q = self.me.q.lock();
        if q.is_empty() { return if self.dev.gone.load(Ordering::Acquire) { -19 } else { -11 }; }
        let mut n = 0;
        for o in buf.chunks_exact_mut(one) {
            let Some(e) = q.pop_front() else { break };
            if one == 24 { o.copy_from_slice(&e); } else { o[..4].copy_from_slice(&e[..4]); o[4..8].copy_from_slice(&e[8..12]); o[8..].copy_from_slice(&e[16..]); }
            n += one;
        }
        n as i64
    }
    /// Lamps and sounds, for the program behind a device that has one.
    fn write(&self, d: &[u8]) -> i64 {
        if d.len() < 24 { return -22; }
        for e in d.chunks_exact(24) {
            let (typ, code, v) = parse(e);
            if matches!(typ, EV_LED | EV_SND | EV_REP) { self.dev.emit(typ, code, v); if let Some(m) = &self.dev.maker { m.told(input::event(typ, code, v)); } }
        }
        self.dev.sync();
        (d.len() / 24 * 24) as i64
    }
    fn poll(&self) -> u16 { if self.dev.gone.load(Ordering::Acquire) { 0x19 } else { !self.me.q.lock().is_empty() as u16 } }
    fn edge(&self) -> u64 { self.me.q.lock().len() as u64 }
    fn stamp(&self) -> Option<u64> { Some(self.dev.object()) }
    fn ioctl(&self, req: u64, arg: u64) -> i64 { if self.dev.gone.load(Ordering::Acquire) { return -19; } self.dev.ioctl(&self.me, req, arg).unwrap_or_else(|e| e) }
}
fn parse(e: &[u8]) -> (u16, u16, i32) { (u16::from_le_bytes([e[16], e[17]]), u16::from_le_bytes([e[18], e[19]]), i32::from_le_bytes([e[20], e[21], e[22], e[23]])) }

// ------------------------------------------------------------------ /dev/uinput

pub struct Uinput { spec: Mutex<Spec>, dev: Mutex<Option<Arc<Evdev>>>, q: Mutex<VecDeque<[u8; 24]>> }
struct Maker(Arc<Uinput>);
impl Uinput {
    /// Something for the program behind the device (the oldest goes when it does not read).
    fn told(&self, e: [u8; 24]) {
        { let mut q = self.q.lock(); if q.len() >= 1024 { q.pop_front(); } q.push_back(e); }
        crate::proc::event();
    }
}

pub fn uinput(flags: u32) -> i64 {
    let mut s = Spec::default();
    s.id = [6, 0, 0, 0];
    devfile::install(Arc::new(Maker(Arc::new(Uinput { spec: Mutex::new(s), dev: Mutex::new(None), q: Mutex::new(VecDeque::new()) }))), flags)
}
impl Maker {
    fn end(&self) { if let Some(d) = self.0.dev.lock().take() { d.remove(); service(); } }
    fn control(&self, req: u64, arg: u64) -> Result<i64, i64> {
        if req >> 8 & 0xFF != 0x55 { return Err(-25); }
        let made = self.0.dev.lock().clone();
        let nr = req & 0xFF;
        match nr {
            1 => {
                if made.is_some() { return Err(-22); }
                let s = self.0.spec.lock().clone();
                if s.name.is_empty() { return Err(-22); }
                crate::klog!("uinput: {}", s.name);
                *self.0.dev.lock() = Some(make(s, Some(self.0.clone())).ok_or(-23i64)?);
                service();
            }
            2 => self.end(),
            0x2C => {
                let mut n = Vec::from(format!("input{}", made.ok_or(-2i64)?.num)); n.push(0);
                n.truncate((req >> 16 & 0x3FFF) as usize);
                put_bytes(arg, &n)?;
                return Ok(n.len() as i64);
            }
            0x2D => put_bytes(arg, &5u32.to_le_bytes())?,
            _ if made.is_some() => return Err(-22),
            3 => {
                let b: [u8; 92] = get(arg)?;
                let mut s = self.0.spec.lock();
                for i in 0..4 { s.id[i] = u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]); }
                s.name = text(&b[8..88]);
                if s.name.is_empty() { return Err(-22); }
            }
            4 => {
                let b: [u8; 28] = get(arg)?;
                let v = |i: usize| i32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
                let a = Abs { code: u16::from_le_bytes([b[0], b[1]]), min: v(2), max: v(3), fuzz: v(4), flat: v(5), res: v(6) };
                if a.code >= 0x40 { return Err(-34); }
                let mut s = self.0.spec.lock();
                s.abs.retain(|x| x.code != a.code); s.abs.push(a);
            }
            0x6C => {
                let mut t = Vec::new();
                for i in 0..80 { let c: u8 = get(arg + i)?; if c == 0 { break; } t.push(c); }
                self.0.spec.lock().phys = String::from_utf8_lossy(&t).into_owned();
            }
            0x64..=0x6E => {
                let (mut s, v) = (self.0.spec.lock(), arg as u16);
                if arg >= [0x20, 0x300, 0x10, 0x40, 8, 0x10, 8, 0x80, 0, 0x11, 0x20][nr as usize - 0x64] { return Err(-22); }
                let list = match nr { 0x65 => &s.keys, 0x66 => &s.rel, 0x68 => &s.msc, 0x69 => &s.led, 0x6A => &s.snd, 0x6D => &s.sw, _ => &s.props };
                if nr != 0x64 && nr != 0x67 && nr != 0x6B && list.contains(&v) { return Ok(0); }
                match nr { 0x64 => { if v == EV_REP { s.repeats = true; } } 0x65 => s.keys.push(v), 0x66 => s.rel.push(v), 0x67 => if !s.abs.iter().any(|a| a.code == v) { s.abs.push(Abs { code: v, ..Abs::default() }); },
                    0x68 => s.msc.push(v), 0x69 => s.led.push(v), 0x6A => s.snd.push(v), 0x6D => s.sw.push(v), 0x6E => s.props.push(v), _ => {} } // (no effects)
            }
            _ => return Err(-22),
        }
        Ok(0)
    }
}
fn text(b: &[u8]) -> String { String::from_utf8_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]).into_owned() }
impl Drop for Maker { fn drop(&mut self) { self.end(); } }
impl DevFile for Maker {
    fn label(&self) -> String { String::from("/dev/uinput") }
    fn read(&self, buf: &mut [u8]) -> i64 {
        if buf.len() < 24 { return -22; }
        let Some(e) = self.0.q.lock().pop_front() else { return -11 };
        buf[..24].copy_from_slice(&e);
        24
    }
    fn write(&self, d: &[u8]) -> i64 {
        let made = self.0.dev.lock().clone();
        if let Some(dev) = made {
            for e in d.chunks_exact(24) { let (t, c, v) = parse(e); dev.emit(t, c, v); }
            return (d.len() / 24 * 24) as i64;
        }
        // struct uinput_user_dev, the way before UI_DEV_SETUP
        if d.len() < 1116 { return -22; }
        let v = |i: usize| i32::from_le_bytes(d[i..i + 4].try_into().unwrap());
        let mut s = self.0.spec.lock();
        s.name = text(&d[..80]);
        for i in 0..4 { s.id[i] = u16::from_le_bytes([d[80 + i * 2], d[81 + i * 2]]); }
        for a in s.abs.iter_mut() { let o = 92 + a.code as usize * 4; (a.max, a.min, a.fuzz, a.flat) = (v(o), v(o + 256), v(o + 512), v(o + 768)); }
        1116
    }
    fn poll(&self) -> u16 { 4 | !self.0.q.lock().is_empty() as u16 }
    fn stamp(&self) -> Option<u64> { Some(crate::proc::thing::ALL) }
    fn ioctl(&self, req: u64, arg: u64) -> i64 { self.control(req, arg).unwrap_or_else(|e| e) }
}
