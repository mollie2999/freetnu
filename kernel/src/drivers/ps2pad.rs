//! Touchpads on the PS/2 mouse port (Synaptics, ALPS, Elantech): most laptops
//! before 2015, and many after. OpenBSD's pms(4) speaks their language
//! (kernel/compat/bsd/freetnu/pckbc.c); here is what lies on both sides of it:
//! the bytes of the port, which keyboard.rs reads, and /dev/input/eventN.
//!
//! The older ones say where one finger is and how many there are. Such a pad
//! has all its fingers at that place here, and carries INPUT_PROP_SEMI_MT, by
//! which libinput knows; two fingers that move scroll all the same.
use super::evdev::{self, Abs, Evdev, Spec};
use super::input::{self, EV_ABS, EV_KEY};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::c_int;
use spin::Mutex;

const SLOTS: usize = 10;
/// The fingers a pad without places of their own can count.
const COUNTED: usize = 5;
static RING: Mutex<VecDeque<u8>> = Mutex::new(VecDeque::new());
static CHAN: u8 = 0;
static ABOUT: Mutex<(String, u64)> = Mutex::new((String::new(), 0));

/// A byte that came from the port while it is ours (interrupt context).
pub fn byte(b: u8) {
    let mut r = RING.lock();
    // (nobody reads: the old ones are worth nothing)
    if r.len() >= 256 { r.clear(); }
    r.push_back(b);
    drop(r);
    crate::kthread::kwakeup(&CHAN as *const _ as usize);
}

#[no_mangle] pub extern "C" fn freetnu_aux_chan() -> *const u8 { &CHAN }
#[no_mangle] pub extern "C" fn freetnu_aux_present() -> c_int { (crate::cmdline_arg("nopad").is_none() && super::keyboard::has_aux()) as c_int }
/// 1: the port is OpenBSD's; 0: it has nothing; 2: it is a mouse.
#[no_mangle] pub extern "C" fn freetnu_aux_claim(what: c_int) -> c_int {
    RING.lock().clear();
    super::keyboard::aux_claim(what == 1, what == 2) as c_int - 1
}
#[no_mangle] pub extern "C" fn freetnu_aux_put(b: c_int) -> c_int { super::keyboard::aux_put(b as u8) as c_int - 1 }
#[no_mangle] pub extern "C" fn freetnu_aux_get() -> c_int {
    if let Some(b) = RING.lock().pop_front() { return b as c_int; }
    // an interrupt that has not come, or got lost
    super::keyboard::aux_poll().map_or(-1, |b| b as c_int)
}

/// struct freetnu_pad
#[repr(C)] #[derive(Clone, Copy)]
pub struct Hw { maker: c_int, clickpad: c_int, slots: c_int, x_min: c_int, x_max: c_int, y_min: c_int, y_max: c_int, x_res: c_int, y_res: c_int }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct Touch { x: c_int, y: c_int, z: c_int }
pub struct Pad { dev: Arc<Evdev>, hw: Hw, ids: [i32; SLOTS], next: i32, fingers: usize, extra: u8, own: u8 }

const BTN_LEFT: u16 = 0x110; const BTN_RIGHT: u16 = 0x111;
const BTN_TOUCH: u16 = 0x14A;
/// BTN_TOOL_FINGER, _DOUBLETAP, _TRIPLETAP, _QUADTAP, _QUINTTAP
const TOOLS: [u16; 5] = [0x145, 0x14D, 0x14E, 0x14F, 0x148];
const MT_SLOT: u16 = 0x2F; const MT_X: u16 = 0x35; const MT_Y: u16 = 0x36; const MT_ID: u16 = 0x39; const MT_PRESSURE: u16 = 0x3A;

fn spec(hw: &Hw) -> Spec {
    // (names and numbers as Linux has them: libinput knows some pads by these)
    let (name, product, most) = match hw.maker { 1 => ("AlpsPS/2 ALPS GlidePoint", 8, 127), 2 => ("ETPS/2 Elantech Touchpad", 14, 255), _ => ("SynPS/2 Synaptics TouchPad", 7, 255) };
    let x = |code| Abs { code, min: hw.x_min, max: hw.x_max, res: hw.x_res, ..Default::default() };
    let y = |code| Abs { code, min: hw.y_min, max: hw.y_max, res: hw.y_res, ..Default::default() };
    let z = |code| Abs { code, min: 0, max: most, ..Default::default() };
    let slots = if hw.slots > 0 { hw.slots } else { COUNTED as i32 };
    let mut keys: Vec<u16> = TOOLS.to_vec();
    keys.extend([BTN_LEFT, BTN_TOUCH]);
    if hw.clickpad == 0 { keys.push(BTN_RIGHT); }
    let mut props = alloc::vec![0u16];                  // INPUT_PROP_POINTER
    if hw.clickpad != 0 { props.push(2); }              // INPUT_PROP_BUTTONPAD
    if hw.slots == 0 { props.push(3); }                 // INPUT_PROP_SEMI_MT
    Spec { name: String::from(name), phys: String::from("isa0060/serio1/input0"), id: [0x11, 2, product, 0], keys, props,
        abs: alloc::vec![x(0), y(1), z(0x18), Abs { code: MT_SLOT, max: slots - 1, ..Default::default() }, x(MT_X), y(MT_Y), Abs { code: MT_ID, max: 65535, ..Default::default() }, z(MT_PRESSURE)], ..Default::default() }
}

#[no_mangle] pub unsafe extern "C" fn freetnu_pad_new(hw: *const Hw) -> *mut Pad {
    let mut hw = *hw;
    hw.slots = hw.slots.clamp(0, SLOTS as c_int);
    let s = spec(&hw);
    let about = alloc::format!("PS/2: {}, {}, {} x {} units, {}\n", s.name, if hw.clickpad != 0 { "the whole pad is the button" } else { "buttons of its own" }, hw.x_max - hw.x_min, hw.y_max - hw.y_min,
        if hw.slots > 0 { alloc::format!("places of {} fingers", hw.slots) } else { String::from("the place of one finger and how many there are") });
    match evdev::add(s) {
        Some(dev) => {
            crate::klog!("input: {} on the i8042 aux port as /dev/input/event{}", dev.spec.name, dev.num);
            *ABOUT.lock() = (about, 0);
            Box::into_raw(Box::new(Pad { dev, hw, ids: [-1; SLOTS], next: 1, fingers: 0, extra: 0, own: 0 }))
        }
        None => core::ptr::null_mut(),
    }
}

/// What the pad says now. `buttons`: left, middle, right, up, down.
#[no_mangle] pub unsafe extern "C" fn freetnu_pad_frame(p: *mut Pad, buttons: u32, contacts: c_int, t: *const Touch) { (*p).frame(buttons, contacts, core::slice::from_raw_parts(t, SLOTS)); }

impl Pad {
    fn frame(&mut self, buttons: u32, contacts: c_int, t: &[Touch]) {
        let hw = self.hw;
        let counted = hw.slots == 0;
        let mut f = [None; SLOTS];
        if counted {
            // (a finger that only comes near is felt too; Elantech's are counted by the pad)
            let least = if hw.maker == 2 { 1 } else if self.fingers > 0 { 25 } else { 30 };
            if t[0].z >= least { for s in f.iter_mut().take(contacts.clamp(0, COUNTED as c_int) as usize) { *s = Some(t[0]); } }
        } else { for (s, t) in f.iter_mut().zip(t).take(hw.slots as usize) { if t.z > 0 { *s = Some(*t); } } }
        let n = f.iter().flatten().count();
        // one more or one less: the place may be another finger's now, which is no movement
        let anew = counted && n != self.fingers;
        self.fingers = n;
        let d = &self.dev;
        let up = |y: c_int| hw.y_max + hw.y_min - y;
        for (i, (s, id)) in f.iter().zip(self.ids.iter_mut()).enumerate() {
            if s.is_none() && *id < 0 { continue; }
            d.emit(EV_ABS, MT_SLOT, i as i32);
            match s {
                None => { *id = -1; d.emit(EV_ABS, MT_ID, -1); }
                Some(t) => {
                    if *id < 0 || anew { *id = self.next; self.next = if self.next >= 65535 { 1 } else { self.next + 1 }; d.emit(EV_ABS, MT_ID, *id); }
                    d.emit(EV_ABS, MT_X, t.x); d.emit(EV_ABS, MT_Y, up(t.y)); d.emit(EV_ABS, MT_PRESSURE, t.z);
                }
            }
        }
        d.emit(EV_KEY, BTN_TOUCH, (n > 0) as i32);
        for (i, k) in TOOLS.iter().enumerate() { d.emit(EV_KEY, *k, (n.min(TOOLS.len()) == i + 1) as i32); }
        if let Some(t) = f.iter().flatten().next() { d.emit(EV_ABS, 0, t.x); d.emit(EV_ABS, 1, up(t.y)); d.emit(EV_ABS, 0x18, t.z); } else { d.emit(EV_ABS, 0x18, 0); }
        d.emit(EV_KEY, BTN_LEFT, (buttons & 1) as i32);
        d.emit(EV_KEY, BTN_RIGHT, (buttons >> 2 & 1) as i32);
        d.sync();
        // buttons that few pads have: the middle one, and two that scroll
        let extra = (buttons >> 1 & 1 | buttons >> 2 & 6) as u8;
        if extra != self.extra {
            let new = extra & !self.extra;
            self.extra = extra;
            input::mouse(&mut self.own, 0, 0, (new >> 1 & 1) as i32 - (new >> 2 & 1) as i32, 0, (extra & 1) << 2);
        }
        ABOUT.lock().1 += 1;
    }
}

/// The stick between the keys that hangs on the touchpad. `buttons`: left, middle, right.
#[no_mangle] pub extern "C" fn freetnu_mouse(dx: c_int, dy: c_int, dz: c_int, buttons: u32) {
    static OWN: Mutex<u8> = Mutex::new(0);
    input::mouse(&mut OWN.lock(), dx, -dy, -dz, 0, (buttons & 1 | buttons >> 1 & 2 | (buttons & 2) << 1) as u8);
}

/// For /proc/driver/touchpad.
pub fn report() -> String { let a = ABOUT.lock(); if a.0.is_empty() { String::new() } else { alloc::format!("{}reports {}\n", a.0, a.1) } }
