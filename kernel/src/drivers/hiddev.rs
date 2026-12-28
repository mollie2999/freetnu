//! Game controllers, pens and touch screens: HID devices that get a device
//! file of their own (evdev.rs), with the numbers Linux gives to their buttons
//! and axes, by which games and their libraries know them. Reports come by
//! USB (xhci.rs), I2C (touchpad.rs) or from a program (uhid.rs: Bluetooth).
//!
//! Also Microsoft's controllers, which are not HID on USB: the Xbox 360's, by
//! cable or through its receiver, and the Xbox One's and later ones (the
//! protocol Microsoft publishes as MS-GIPUSB).
use super::evdev::{self, Abs, Evdev, Spec};
use super::ff::{self, Shake};
use super::input::{ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, BTN_TOUCH, EV_ABS, EV_KEY};
use super::touchpad::{self, value, Field, Kind};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, Ordering};

/// Who a device is: its name, where it is, bus, vendor, product, version, its serial number, and how
/// it is sent something (a report with its number)
#[derive(Clone, Default)]
pub struct Who { pub name: String, pub phys: String, pub id: [u16; 4], pub uniq: String, pub tell: Option<Tell> }
/// (in process context, with nothing locked: it may sleep until the message has gone)
pub type Tell = Arc<dyn Fn(&[u8]) + Send + Sync>;

const JOYSTICK: (u16, u16) = (1, 4); const GAMEPAD: (u16, u16) = (1, 5);
const HAT0X: u16 = 0x10; const PRESSURE: u16 = 0x18; const TILT_X: u16 = 0x1A; const TILT_Y: u16 = 0x1B;
const TOOL_PEN: u16 = 0x140; const TOOL_RUBBER: u16 = 0x141; const STYLUS: u16 = 0x14B; const STYLUS2: u16 = 0x14C;

enum Sort {
    /// what each field becomes
    Pad(Vec<(Field, To)>),
    Pen,
    Touch { slots: Vec<Option<u32>>, next: i32, frame: Vec<(u32, i32, i32, bool)>, expect: usize },
}
#[derive(Clone, Copy)]
enum To { Key(u16), Axis(u16), Hat(u16) }

/// One of the devices in a HID interface: the fields of one application (and one report).
pub(super) struct Part { dev: Arc<Evdev>, rid: u8, fields: Vec<Field>, sort: Sort }

/// Is there something for this file in the reports?
pub(super) fn wanted(fields: &[Field]) -> bool { fields.iter().any(|f| f.kind == Kind::Input && sort_of(f.top).is_some()) }
fn sort_of(top: (u16, u16)) -> Option<u8> { match top { JOYSTICK | GAMEPAD => Some(0), (2, u) if u != 0 => Some(0), (0x0D, 1 | 2) => Some(1), (0x0D, 4) => Some(2), _ => None } }

/// The setting that makes a touch screen tell of every finger (Device Mode = 2): (report, its bytes)
pub(super) fn touch_mode(all: &[Field]) -> Option<(u8, Vec<u8>)> {
    if !all.iter().any(|f| f.top == (0x0D, 4)) { return None; }
    let f = all.iter().find(|f| f.kind == Kind::Feature && f.top == (0x0D, 0x0E) && f.page == 0x0D && f.usage == 0x52)?;
    Some((f.rid, touchpad::filled(all, f, 2)))
}

pub(super) fn parts(all: &[Field], who: &Who) -> Vec<Part> {
    let mut seen: Vec<((u16, u16), u8)> = Vec::new();
    let mut out: Vec<Part> = Vec::new();
    for f in all.iter().filter(|f| f.kind == Kind::Input) {
        let Some(k) = sort_of(f.top) else { continue };
        if seen.contains(&(f.top, f.rid)) { continue; }
        seen.push((f.top, f.rid));
        let fields: Vec<Field> = all.iter().filter(|x| x.kind == Kind::Input && x.top == f.top && x.rid == f.rid).cloned().collect();
        let made = match k { 0 => pad(fields, who), 1 => pen(fields, who), _ => touch(fields, who) };
        if let Some(p) = made { crate::klog!("input: {} ({}) is event{}", p.dev.spec.name, match k { 0 => "game controller", 1 => "pen", _ => "touch screen" }, p.dev.num); out.push(p); }
    }
    out
}
/// Its two motors, and how they are told.
fn motors(s: &mut Spec, shake: Shake) { s.ff = ff::MOTORS.to_vec(); s.effects = 16; s.shake = Some(shake); }
/// The message for the motors of Sony's controllers by cable: the DualShock 4's, and the DualSense's (which
/// is told to behave like it).
fn sony(who: &Who) -> Option<fn(u8, u8) -> Vec<u8>> {
    match who.id {
        [3, 0x054C, 0x05C4 | 0x09CC | 0x0BA0, _] => Some(|strong, weak| { let mut m = alloc::vec![0; 32]; m[..6].copy_from_slice(&[5, 1, 0, 0, weak, strong]); m }),
        [3, 0x054C, 0x0CE6 | 0x0DF2, _] => Some(|strong, weak| { let mut m = alloc::vec![0; 48]; m[..5].copy_from_slice(&[2, 3, 0, weak, strong]); m }),
        _ => None,
    }
}
fn spec(who: &Who, what: &str) -> Spec { Spec { name: alloc::format!("{}{}", who.name, what), phys: who.phys.clone(), id: who.id, ..Spec::default() } }
fn axis(code: u16, min: i32, max: i32) -> Abs {
    let span = (max as i64 - min as i64) as i32;
    Abs { code, min, max, fuzz: span >> 8, flat: span >> 4, res: 0 }
}

/// The number of the highest of the buttons in a list, counted from its first
fn span(f: &Field) -> u16 { f.lmax.saturating_sub(f.lmin).clamp(0, 127) as u16 }

fn pad(fields: Vec<Field>, who: &Who) -> Option<Part> {
    let mut s = spec(who, "");
    if let (Some(m), Some(tell)) = (sony(who), who.tell.clone()) { motors(&mut s, Arc::new(move |strong, weak| tell(&m((strong >> 8) as u8, (weak >> 8) as u8)))); }
    let mut to: Vec<(Field, To)> = Vec::new();
    let base = if fields[0].top == GAMEPAD { 0x130 } else { 0x120 };
    let button = |n: u16| if n <= 16 { base + n - 1 } else { 0x2C0 + (n - 17).min(0x3F) };
    let mut hats = 0;
    for f in &fields {
        // axes in the order Linux gives them; one that is taken gets the next free one
        let mut free = |s: &mut Spec, mut c: u16| { while s.abs.iter().any(|a| a.code == c) { c += 1; if c >= HAT0X { return None; } } s.abs.push(axis(c, f.lmin, f.lmax)); Some(To::Axis(c)) };
        let t = match (f.page, f.usage) {
            (9, n) if f.variable && n > 0 => Some(To::Key(button(n))),
            (9, n) => { for i in 0..=span(f) { s.keys.push(button(n.saturating_add(i).max(1))); } Some(To::Key(0)) }
            (1, u @ 0x30..=0x38) if f.variable && !f.relative => free(&mut s, u & 0xF),
            (1, 0x39) if f.variable && hats < 4 => { let c = HAT0X + 2 * hats; hats += 1; for c in [c, c + 1] { s.abs.push(Abs { code: c, min: -1, max: 1, ..Abs::default() }); } Some(To::Hat(c)) }
            (1, u @ 0x90..=0x93) => Some(To::Key([0x220, 0x221, 0x223, 0x222][u as usize - 0x90])),
            (2, 0xBA) => free(&mut s, 7), (2, 0xBB) => free(&mut s, 6), (2, 0xC4) => free(&mut s, 9), (2, 0xC5) => free(&mut s, 10), (2, 0xC8) => free(&mut s, 8), (2, 0xB0) => free(&mut s, 5),
            (0x0C, 0x223) => Some(To::Key(172)), (0x0C, 0x224) => Some(To::Key(158)), (0x0C, 0xB2) => Some(To::Key(167)),
            _ => None,
        };
        if let Some(t) = t { if let To::Key(k) = t { if k != 0 { s.keys.push(k); } } to.push((f.clone(), t)); }
    }
    if s.keys.is_empty() || s.abs.is_empty() && s.keys.len() < 4 { return None; }
    let rid = fields[0].rid;
    let dev = evdev::add(s)?;
    // (where the first stick rests: nothing moves before the first report)
    for (f, t) in &to { if let To::Axis(c) = t { if f.lmin >= 0 && *c < 2 { dev.emit(EV_ABS, *c, ((f.lmin as i64 + f.lmax as i64 + 1) / 2) as i32); } } }
    Some(Part { dev, rid, fields: Vec::new(), sort: Sort::Pad(to) })
}

fn has(l: &[Field], page: u16, usage: u16) -> Option<&Field> { l.iter().find(|f| f.page == page && f.usage == usage) }

fn pen(fields: Vec<Field>, who: &Who) -> Option<Part> {
    let mut s = spec(who, if fields[0].top.1 == 2 { " Pen" } else { "" });
    let (x, y) = (has(&fields, 1, 0x30)?, has(&fields, 1, 0x31)?);
    if x.relative { return None; }
    let ax = |code, f: &Field| Abs { code, min: f.lmin, max: f.lmax, res: touchpad::res(f), ..Abs::default() };
    s.abs = alloc::vec![ax(0, x), ax(1, y)];
    s.keys = alloc::vec![TOOL_PEN, BTN_TOUCH];
    for (u, c) in [(0x30, PRESSURE), (0x3D, TILT_X), (0x3E, TILT_Y)] { if let Some(f) = has(&fields, 0x0D, u) { s.abs.push(Abs { code: c, min: f.lmin, max: f.lmax, ..Abs::default() }); } }
    for (u, k) in [(0x44, STYLUS), (0x5A, STYLUS2), (0x3C, TOOL_RUBBER), (0x45, TOOL_RUBBER)] { if has(&fields, 0x0D, u).is_some() { s.keys.push(k); } }
    // on a screen, or a tablet beside it
    s.props.push(if fields[0].top.1 == 2 { 1 } else { 0 });
    Some(Part { dev: evdev::add(s)?, rid: fields[0].rid, fields, sort: Sort::Pen })
}

fn touch(fields: Vec<Field>, who: &Who) -> Option<Part> {
    let mut s = spec(who, "");
    let (x, y) = (has(&fields, 1, 0x30)?, has(&fields, 1, 0x31)?);
    let ax = |code, f: &Field| Abs { code, min: f.lmin, max: f.lmax, res: touchpad::res(f), ..Abs::default() };
    s.abs = alloc::vec![ax(0, x), ax(1, y), Abs { code: ABS_MT_SLOT, max: 9, ..Abs::default() }, ax(ABS_MT_POSITION_X, x), ax(ABS_MT_POSITION_Y, y), Abs { code: ABS_MT_TRACKING_ID, max: 0xFFFF, ..Abs::default() }];
    s.keys = alloc::vec![BTN_TOUCH];
    s.props = alloc::vec![1];
    Some(Part { dev: evdev::add(s)?, rid: fields[0].rid, fields, sort: Sort::Touch { slots: alloc::vec![None; 10], next: 1, frame: Vec::new(), expect: 0 } })
}

impl Part {
    /// A report; true if it was for this one.
    pub(super) fn report(&mut self, rid: u8, data: &[u8]) -> bool {
        if rid != self.rid { return false; }
        let d = &self.dev;
        match &mut self.sort {
            Sort::Pad(to) => {
                for (f, t) in to.iter() {
                    // (short: this report says nothing about the rest)
                    if f.end() > data.len() * 8 { continue; }
                    let v = value(f, data);
                    match *t {
                        To::Key(0) => {
                            let on = touchpad::usages(f, data);
                            let base = if f.top == GAMEPAD { 0x130 } else { 0x120 };
                            for n in f.usage.max(1)..=f.usage.saturating_add(span(f)) { d.emit(EV_KEY, if n <= 16 { base + n - 1 } else { 0x2C0 + (n - 17).min(0x3F) }, on.contains(&(n as i32)) as i32); }
                        }
                        To::Key(k) => d.emit(EV_KEY, k, (v != 0) as i32),
                        To::Axis(c) => d.emit(EV_ABS, c, v.max(f.lmin).min(f.lmax)),
                        To::Hat(c) => {
                            // eight directions (or four), clockwise from above; anything else is the middle
                            let n = f.lmax.saturating_sub(f.lmin).saturating_add(1);
                            let i = if (f.lmin..=f.lmax).contains(&v) { (v - f.lmin) * if n <= 4 { 2 } else { 1 } } else { 8 };
                            let (x, y) = [(0, -1), (1, -1), (1, 0), (1, 1), (0, 1), (-1, 1), (-1, 0), (-1, -1), (0, 0)][i.clamp(0, 8) as usize];
                            d.emit(EV_ABS, c, x); d.emit(EV_ABS, c + 1, y);
                        }
                    }
                }
            }
            Sort::Pen => {
                let on = |u: u16| has(&self.fields, 0x0D, u).is_some_and(|f| value(f, data) != 0);
                let tip = on(0x42) || on(0x45);
                let near = tip || match has(&self.fields, 0x0D, 0x32) { Some(f) => value(f, data) != 0, None => true };
                let rubber = near && (on(0x3C) || on(0x45));
                if near { for (page, u, c) in [(1, 0x30, 0), (1, 0x31, 1), (0x0D, 0x30, PRESSURE), (0x0D, 0x3D, TILT_X), (0x0D, 0x3E, TILT_Y)] { if let Some(f) = has(&self.fields, page, u) { d.emit(EV_ABS, c, value(f, data)); } } }
                // (one tool leaves before the other comes)
                d.emit(EV_KEY, BTN_TOUCH, tip as i32);
                d.emit(EV_KEY, STYLUS, (near && on(0x44)) as i32); d.emit(EV_KEY, STYLUS2, (near && on(0x5A)) as i32);
                if rubber { d.emit(EV_KEY, TOOL_PEN, 0); d.emit(EV_KEY, TOOL_RUBBER, 1); } else { d.emit(EV_KEY, TOOL_RUBBER, 0); d.emit(EV_KEY, TOOL_PEN, near as i32); }
            }
            Sort::Touch { slots, next, frame, expect } => {
                // the fingers of a frame can come in several reports: the first says how many there are
                let count = self.fields.iter().find(|f| f.page == 0x0D && f.usage == 0x54).map(|f| value(f, data) as usize);
                let most = self.fields.iter().filter_map(|f| f.finger).max().map_or(1, |n| (n + 1).min(64));
                match count { Some(c) if c > 0 => { frame.clear(); *expect = c.min(64); } None => { frame.clear(); *expect = most; } _ => {} }
                for n in 0..most {
                    if frame.len() >= *expect { break; }
                    let get = |page: u16, u: u16| self.fields.iter().find(|f| (f.finger == Some(n) || f.finger.is_none() && most == 1) && f.page == page && f.usage == u).map(|f| value(f, data));
                    let (Some(x), Some(y)) = (get(1, 0x30), get(1, 0x31)) else { continue };
                    frame.push((get(0x0D, 0x51).unwrap_or(n as i32) as u32, x, y, get(0x0D, 0x42).unwrap_or(1) != 0 && get(0x0D, 0x47).unwrap_or(1) != 0));
                }
                if frame.len() < *expect { return true; }
                *expect = 0;
                let frame = core::mem::take(frame);
                fingers(d, slots, next, &frame);
            }
        }
        d.sync();
        true
    }
    /// The device is gone.
    pub(super) fn end(&mut self) { self.dev.remove(); }
}

fn fingers(d: &Evdev, slots: &mut [Option<u32>], next: &mut i32, frame: &[(u32, i32, i32, bool)]) {
    for s in 0..slots.len() {
        if slots[s].is_some_and(|id| !frame.iter().any(|c| c.3 && c.0 == id)) { slots[s] = None; d.emit(EV_ABS, ABS_MT_SLOT, s as i32); d.emit(EV_ABS, ABS_MT_TRACKING_ID, -1); }
    }
    for &(id, x, y, down) in frame {
        if !down { continue; }
        let old = slots.iter().position(|s| *s == Some(id));
        let Some(s) = old.or_else(|| slots.iter().position(|s| s.is_none())) else { continue };
        d.emit(EV_ABS, ABS_MT_SLOT, s as i32);
        if old.is_none() { slots[s] = Some(id); d.emit(EV_ABS, ABS_MT_TRACKING_ID, *next); *next = (*next + 1) & 0xFFFF; }
        d.emit(EV_ABS, ABS_MT_POSITION_X, x); d.emit(EV_ABS, ABS_MT_POSITION_Y, y);
    }
    // for who knows one finger only
    let first = slots.iter().flatten().next().and_then(|id| frame.iter().find(|c| c.3 && c.0 == *id));
    if let Some(c) = first { d.emit(EV_ABS, 0, c.1); d.emit(EV_ABS, 1, c.2); }
    d.emit(EV_KEY, BTN_TOUCH, first.is_some() as i32);
}

// ------------------------------------------------------------------ Microsoft's

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Way { Cable360, Air360, One }
pub(super) struct Xbox { way: Way, who: Who, dev: Option<Arc<Evdev>>, guide: bool }

/// Which of them an interface is, by its class, subclass and protocol.
pub(super) fn xbox(class: u8, sub: u8, proto: u8) -> Option<Way> {
    match (class, sub, proto) { (0xFF, 0x5D, 1) => Some(Way::Cable360), (0xFF, 0x5D, 129) => Some(Way::Air360), (0xFF, 0x47, 0xD0) => Some(Way::One), _ => None }
}

/// The message for their motors (`n`: its number). The Xbox One's are told in hundredths, and for how
/// long: over and over again, until something else is said.
fn shaking(way: Way, n: u8, strong: u16, weak: u16) -> Vec<u8> {
    let (s, w) = ((strong >> 8) as u8, (weak >> 8) as u8);
    let part = |v: u16| (v as u32 * 100).div_ceil(0xFFFF) as u8;
    match way {
        Way::Cable360 => alloc::vec![0, 8, 0, s, w, 0, 0, 0],
        Way::Air360 => alloc::vec![0, 1, 0x0F, 0xC0, 0, s, w, 0, 0, 0, 0, 0],
        Way::One => alloc::vec![9, 0, n, 9, 0, 0x0F, 0, 0, part(strong), part(weak), 0xFF, 0, 0xFF],
    }
}

const KEYS: [u16; 11] = [0x130, 0x131, 0x133, 0x134, 0x136, 0x137, 0x13A, 0x13B, 0x13C, 0x13D, 0x13E];
impl Xbox {
    /// ... and what it has to be told first.
    pub(super) fn new(way: Way, who: Who) -> (Xbox, Vec<Vec<u8>>) {
        let mut x = Xbox { way, who, dev: None, guide: false };
        // the receiver tells of its controllers when they come
        let first = match way {
            Way::Cable360 => { x.come(); alloc::vec![alloc::vec![1, 3, 6]] } // (its first lamp: no more blinking)
            Way::Air360 => alloc::vec![alloc::vec![8, 0, 0x0F, 0xC0, 0, 0, 0, 0, 0, 0, 0, 0]],
            Way::One => { x.come(); alloc::vec![alloc::vec![5, 0x20, 0, 1, 0]] }
        };
        (x, first)
    }
    fn come(&mut self) {
        if self.dev.is_some() { return; }
        let mut s = spec(&self.who, "");
        if let Some(tell) = self.who.tell.clone() {
            let (way, n) = (self.way, AtomicU8::new(0));
            motors(&mut s, Arc::new(move |strong, weak| tell(&shaking(way, n.fetch_add(1, Ordering::Relaxed), strong, weak))));
        }
        s.keys = KEYS.to_vec();
        let most = if self.way == Way::One { 1023 } else { 255 };
        s.abs = [0, 1, 3, 4].map(|code| Abs { code, min: -32768, max: 32767, fuzz: 16, flat: 128, res: 0 }).to_vec();
        for code in [2, 5] { s.abs.push(Abs { code, max: most, ..Abs::default() }); }
        for code in [HAT0X, HAT0X + 1] { s.abs.push(Abs { code, min: -1, max: 1, ..Abs::default() }); }
        self.dev = evdev::add(s);
        if let Some(d) = &self.dev { crate::klog!("input: {} (game controller) is event{}", d.spec.name, d.num); }
    }
    pub(super) fn end(&mut self) { if let Some(d) = self.dev.take() { d.remove(); } }

    /// A message of the controller; what comes back is the answer it wants.
    pub(super) fn report(&mut self, r: &[u8]) -> Option<Vec<u8>> {
        let r = match self.way {
            Way::Air360 => {
                if r.len() >= 2 && r[0] & 8 != 0 {
                    if r[1] & 0x80 == 0 { self.end(); return None; }
                    self.come();
                    return Some(alloc::vec![0, 0, 8, 0x46, 0, 0, 0, 0, 0, 0, 0, 0]);
                }
                if r.len() < 6 || r[1] != 1 { return None; }
                self.come();
                &r[4..]
            }
            _ => r,
        };
        let d = self.dev.as_ref()?;
        let w = |i: usize| i16::from_le_bytes([r[i], r[i + 1]]) as i32;
        let mut sticks = |i: usize| for (k, c) in [0, 1, 3, 4].into_iter().enumerate() { let v = w(i + k * 2); d.emit(EV_ABS, c, if k & 1 == 1 { !v } else { v }); };
        let keys = |on: [bool; 11]| for (k, on) in KEYS.iter().zip(on) { d.emit(EV_KEY, *k, on as i32); };
        let cross = |b: u8| { let v = |more: u8, less: u8| (b & more != 0) as i32 - (b & less != 0) as i32; d.emit(EV_ABS, HAT0X, v(8, 4)); d.emit(EV_ABS, HAT0X + 1, v(2, 1)); };
        if self.way != Way::One {
            if r.len() < 14 || r[0] != 0 || r[1] < 0x14 { return None; }
            let (a, b) = (r[2], r[3]);
            cross(a);
            keys([b & 0x10 != 0, b & 0x20 != 0, b & 0x40 != 0, b & 0x80 != 0, b & 1 != 0, b & 2 != 0, a & 0x20 != 0, a & 0x10 != 0, b & 4 != 0, a & 0x40 != 0, a & 0x80 != 0]);
            d.emit(EV_ABS, 2, r[4] as i32); d.emit(EV_ABS, 5, r[5] as i32);
            sticks(6);
            d.sync();
            return None;
        }
        if r.len() < 4 { return None; }
        match r[0] {
            // it is there (or is back): it has to be told again
            2 => Some(alloc::vec![5, 0x20, r[2], 1, 0]),
            7 if r.len() >= 5 => {
                self.guide = r[4] & 1 != 0;
                d.emit(EV_KEY, 0x13C, self.guide as i32);
                d.sync();
                // (it says so until somebody confirms)
                (r[1] & 0x10 != 0).then(|| alloc::vec![1, 0x20, r[2], 9, 0, 7, 0x20, 2, 0, 0, 0, 0, 0])
            }
            0x20 if r.len() >= 18 => {
                let (a, b) = (r[4], r[5]);
                cross(b);
                keys([a & 0x10 != 0, a & 0x20 != 0, a & 0x40 != 0, a & 0x80 != 0, b & 0x10 != 0, b & 0x20 != 0, a & 8 != 0, a & 4 != 0, self.guide, b & 0x40 != 0, b & 0x80 != 0]);
                d.emit(EV_ABS, 2, w(6) & 0x3FF); d.emit(EV_ABS, 5, w(8) & 0x3FF);
                sticks(10);
                d.sync();
                None
            }
            _ => None,
        }
    }
}
