//! Force feedback, as Linux's input devices offer it to programs: an effect is written down
//! (EVIOCSFF), played and stopped (an event EV_FF with its number), and taken away (EVIOCRMFF, or
//! the program closes the file). Game controllers have two motors, a strong and a weak one, and
//! know nothing of effects: the thread "rumble" works out how strong both are from all that is
//! played at the moment, and tells the controller when that changes (hiddev.rs has the messages).
//! A device that a program made (/dev/uinput) gets the effects themselves (evdev.rs).
use super::evdev::Evdev;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

pub const EV_FF: u16 = 0x15;
pub const RUMBLE: u16 = 0x50; pub const PERIODIC: u16 = 0x51;
const SQUARE: u16 = 0x58; const TRIANGLE: u16 = 0x59; const SINE: u16 = 0x5A; const CUSTOM: u16 = 0x5D;
pub const GAIN: u16 = 0x60; pub const AUTOCENTER: u16 = 0x61;
/// What the two motors are good for
pub const MOTORS: [u16; 6] = [RUMBLE, PERIODIC, SQUARE, TRIANGLE, SINE, GAIN];

/// struct ff_effect of a 64-bit program; that of a 32-bit one ends 4 bytes earlier, with a pointer
/// that nobody uses here
pub type Effect = [u8; 48];
/// How a controller is told: the strong motor, the weak one
pub type Shake = Arc<dyn Fn(u16, u16) + Send + Sync>;

/// One that is written down: whose it is, how often it is still played, and since when (ms). `busy`:
/// the program behind the device is asked about it.
struct Slot { owner: usize, e: Effect, left: u32, since: u64, busy: bool }
struct State { slots: Vec<Option<Slot>>, gain: u16, told: (u16, u16) }
pub struct Ff { pub bits: Vec<u16>, pub most: usize, now: Mutex<State>, shake: Option<Shake> }

fn w(e: &Effect, i: usize) -> u16 { u16::from_le_bytes([e[i], e[i + 1]]) }

impl Ff {
    pub fn new(bits: Vec<u16>, most: usize, shake: Option<Shake>) -> Ff {
        let slots = if bits.is_empty() { 0 } else { most.min(GAIN as usize) };
        Ff { bits, most: slots, now: Mutex::new(State { slots: (0..slots).map(|_| None).collect(), gain: 0xFFFF, told: (0, 0) }), shake }
    }
    pub fn unlock(&self) { crate::guard::unlock(&self.now); }

    /// A program writes an effect down: a new one (its number is -1), or another in the place of one of its
    /// own. The number, and what was there. It counts from `done` on.
    pub fn begin(&self, who: usize, e: &Effect) -> Result<(usize, Option<Effect>), i64> {
        if self.bits.is_empty() { return Err(-38); }
        let (ty, id, wave) = (w(e, 0), w(e, 2) as i16, w(e, 16));
        let has = |b: u16| self.bits.binary_search(&b).is_ok();
        if !(0x4F..=0x57).contains(&ty) || !has(ty) || ty == PERIODIC && (!(SQUARE..=CUSTOM).contains(&wave) || !has(wave)) { return Err(-22); }
        let mut n = self.now.lock();
        if id == -1 {
            let i = n.slots.iter().position(|s| s.is_none()).ok_or(-28i64)?;
            n.slots[i] = Some(Slot { owner: who, e: *e, left: 0, since: 0, busy: true });
            return Ok((i, None));
        }
        let s = usize::try_from(id).ok().and_then(|i| n.slots.get_mut(i)).and_then(|s| s.as_mut()).ok_or(-22i64)?;
        if s.owner != who { return Err(-13); }
        if s.busy { return Err(-16); }
        if w(&s.e, 0) != ty || ty == PERIODIC && w(&s.e, 16) != wave { return Err(-22); }
        s.busy = true;
        Ok((id as usize, Some(s.e)))
    }
    /// ... `ok`: it is taken; otherwise all is as it was.
    pub fn done(&self, i: usize, e: &Effect, old: Option<Effect>, ok: bool) {
        let mut n = self.now.lock();
        let Some(s) = n.slots.get_mut(i) else { return };
        if !ok && old.is_none() { *s = None; return; }
        let Some(s) = s else { return };
        s.busy = false;
        if ok { s.e = *e; s.e[2..4].copy_from_slice(&(i as u16).to_le_bytes()); if s.left > 0 { s.since = crate::arch::pit::uptime_ms(); } }
        drop(n);
        self.wake();
    }
    /// It is taken away by its owner.
    pub fn remove(&self, who: usize, id: i32) -> Result<(), i64> {
        if self.bits.is_empty() { return Err(-38); }
        let mut n = self.now.lock();
        let s = usize::try_from(id).ok().and_then(|i| n.slots.get_mut(i)).ok_or(-22i64)?;
        match s { None => return Err(-22), Some(s) if s.owner != who => return Err(-13), Some(s) if s.busy => return Err(-16), _ => *s = None }
        drop(n);
        self.wake();
        Ok(())
    }
    /// A file is closed: the numbers of what it has written down, which goes with it.
    pub fn leave(&self, who: usize) -> Vec<usize> {
        let mut n = self.now.lock();
        let gone: Vec<usize> = (0..n.slots.len()).filter(|i| n.slots[*i].as_ref().is_some_and(|s| s.owner == who)).collect();
        for i in &gone { n.slots[*i] = None; }
        drop(n);
        if !gone.is_empty() { self.wake(); }
        gone
    }
    /// The event EV_FF of a program: an effect is played so many times (0: stopped), or everything is weaker.
    /// False: there is nothing of the kind.
    pub fn play(&self, code: u16, v: i32) -> bool {
        let mut n = self.now.lock();
        match code {
            GAIN | AUTOCENTER => {
                if self.bits.binary_search(&code).is_err() || !(0..=0xFFFF).contains(&v) { return false; }
                if code == GAIN { n.gain = v as u16; }
            }
            _ => {
                let Some(Some(s)) = n.slots.get_mut(code as usize) else { return false };
                (s.left, s.since) = (v.max(0) as u32, crate::arch::pit::uptime_ms());
            }
        }
        drop(n);
        self.wake();
        true
    }

    fn wake(&self) {
        if self.shake.is_none() { return; }
        static RUNS: AtomicBool = AtomicBool::new(false);
        if !RUNS.swap(true, Ordering::AcqRel) { crate::kthread::spawn("rumble", run); }
        crate::kthread::kwakeup(&TURN as *const _ as usize);
    }
    /// How strong both motors are now, and when that has to be looked at again.
    fn strength(&self, now: u64) -> ((u16, u16), u64) {
        let mut n = self.now.lock();
        let (gain, mut both, mut due) = (n.gain as u64, [0u64; 2], u64::MAX);
        for s in n.slots.iter_mut().flatten().filter(|s| s.left > 0) {
            let (length, delay) = (w(&s.e, 10) as u64, w(&s.e, 12) as u64);
            if length != 0 { // (0: until it is stopped)
                let over = now.saturating_sub(s.since) / (delay + length);
                s.left = s.left.saturating_sub(over.min(u32::MAX as u64) as u32);
                if s.left == 0 { continue; }
                s.since += over * (delay + length);
            }
            let begin = s.since + delay;
            if now < begin { due = due.min(begin); continue; }
            if length != 0 { due = due.min(begin + length); }
            if w(&s.e, 0) == RUMBLE { for (b, i) in both.iter_mut().zip([16, 18]) { *b += w(&s.e, i) as u64; } continue; }
            // a wave: how it swings is up to the motors, how far is said by its height, which may
            // grow at the beginning and fall towards the end
            let (t, high) = (now - begin, (w(&s.e, 20) as i16).unsigned_abs() as i64);
            let [rise, from, fall, to] = [26, 28, 30, 32].map(|i| w(&s.e, i) as i64);
            let (t, end) = (t as i64, length as i64);
            let v = if t < rise { due = due.min(now + 40); from + (high - from) * t / rise }
                else if end != 0 && fall > 0 && t + fall > end { due = due.min(now + 40); high + (to - high) * (t + fall - end).min(fall) / fall }
                else { if end != 0 && fall > 0 { due = due.min(begin + (end - fall) as u64); } high };
            for b in &mut both { *b += v.clamp(0, 0x7FFF) as u64 * 2; }
        }
        let [a, b] = both.map(|b| (b * gain / 0xFFFF).min(0xFFFF) as u16);
        ((a, b), due)
    }
}

static TURN: AtomicBool = AtomicBool::new(false);
fn run() {
    loop {
        let (now, mut due, mut told) = (crate::arch::pit::uptime_ms(), u64::MAX, false);
        let all: Vec<Arc<Evdev>> = super::evdev::all().into_iter().filter(|d| d.ff.shake.is_some()).collect();
        for d in &all {
            let (want, at) = d.ff.strength(now);
            due = due.min(at);
            let new = { let mut n = d.ff.now.lock(); core::mem::replace(&mut n.told, want) != want };
            // (this may sleep: nothing is locked)
            if let (true, Some(f)) = (new, &d.ff.shake) { f(want.0, want.1); told = true; }
        }
        drop(all);
        // (what has happened while a controller was told is looked at first)
        if !told { crate::kthread::ksleep(&TURN as *const _ as usize, if due == u64::MAX { 0 } else { due.saturating_sub(now).max(1) }, false); }
    }
}
