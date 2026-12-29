//! When the timer of each processor interrupts next.
//!
//! A sleep ends where it began: the processor that puts a task with a deadline
//! aside (runq::park) sets its own timer for that moment, once. The clock tick
//! of a processor that works is one more moment of that kind, so an idle one is
//! only interrupted for sleeps that end there. The first processor ticks always
//! (power::pace says how often), for the devices without an interrupt.
//!
//! Should a timer be missed, the first processor's tick still finds every sleep
//! that is over, on whatever processor (runq::refresh): late, but never lost.
use super::timers;
use crate::arch::{lapic, pit, smp};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const NEVER: u64 = u64::MAX;
pub const MS: u64 = 1_000_000;
/// The interrupt of the first processor's own timer while its tick comes from
/// elsewhere (the 8254).
pub const VECTOR: u64 = 0xF3;

/// Moments of one processor (uptime in ns): the next tick, the first sleep that
/// ends, and what its timer is set to; and how long from one tick to the next.
struct Alarm { tick: AtomicU64, sleep: AtomicU64, set: AtomicU64, every: AtomicU64 }
static ALARMS: [Alarm; smp::MAX_CPUS] = [const { Alarm { tick: AtomicU64::new(NEVER), sleep: AtomicU64::new(NEVER), set: AtomicU64::new(NEVER), every: AtomicU64::new(MS) } }; smp::MAX_CPUS];

fn mine() -> &'static Alarm { &ALARMS[smp::id()] }

fn want(a: &Alarm) -> u64 {
    // (while the machine sleeps no program's time comes)
    if crate::drivers::power::waiting() { return a.tick.load(Relaxed); }
    a.tick.load(Relaxed).min(a.sleep.load(Relaxed)).min(timers::due_here())
}
fn set(a: &Alarm, at: u64) { a.set.store(at, Relaxed); lapic::alarm(at); }

/// The moments of this processor may have changed: set its timer. One that is
/// set for too early does no harm to a processor that works, and is left alone;
/// an idle one (`exact`) would wake up for nothing.
pub fn rearm(exact: bool) {
    let a = mine();
    let now = pit::uptime_ns();
    let raw = want(a);
    let at = if raw <= now { a.tick.load(Relaxed).min(now + MS) } else { raw };
    let was = a.set.load(Relaxed);
    if at < was || exact && at != was { set(a, at); }
}

/// The timer's interrupt is here: is it time for a clock tick? Sets the timer
/// for the next one first, whatever happens to this one.
pub fn came() -> bool {
    let (a, now) = (mine(), pit::uptime_ns());
    let at = a.tick.load(Relaxed);
    let tick = at != NEVER && now + 10_000 >= at;
    if tick {
        let every = a.every.load(Relaxed);
        a.tick.store(if at + every > now { at + every } else { now + every }, Relaxed);
    }
    // (for a sleep that is over the look at the tasks sets it anew)
    let at = want(a);
    set(a, if at <= now { a.tick.load(Relaxed).min(now + MS) } else { at });
    tick
}

/// Is a sleep over that ends on this processor, or a timer?
pub fn due() -> bool { let now = pit::uptime_ns(); mine().sleep.load(Relaxed) <= now || timers::due_here() <= now }
/// When the timer of this processor interrupts next.
pub fn next() -> u64 { mine().set.load(Relaxed) }

/// The first sleep that ends on processor `c` (under the lock of the run queue).
pub fn first(c: usize, at: u64) { ALARMS[c].sleep.store(at, Relaxed); }

/// This processor has work, and a clock tick every millisecond with it.
pub fn start() { mine().tick.store(pit::uptime_ns() + MS, Relaxed); rearm(false); }
/// It has none.
pub fn stop() { mine().tick.store(NEVER, Relaxed); }
/// It starts, and its timer is off.
pub fn reset() { let a = mine(); a.tick.store(NEVER, Relaxed); a.set.store(NEVER, Relaxed); }

/// The first processor's tick every `ms`, if its own timer is the clock.
pub fn tick_every(ms: u64) {
    let a = &ALARMS[0];
    a.every.store(ms.max(1) * MS, Relaxed);
    if !lapic::active() { return; }
    a.tick.store(pit::uptime_ns() + ms.max(1) * MS, Relaxed);
    rearm(true);
}
/// Its timer has lost what it was set to (suspend to RAM).
pub fn again() { mine().set.store(NEVER, Relaxed); rearm(true); }

/// Somebody's timer may be off though a sleep ends there (the machine slept):
/// that processor looks for itself.
pub fn repair() {
    for i in (0..smp::count()).filter(|i| *i != smp::id()) {
        let a = &ALARMS[i];
        if a.set.load(Relaxed) > a.sleep.load(Relaxed) && smp::cpu(i).online.load(Relaxed) { smp::call(i); }
    }
}

/// How long a sleep may be stretched so that several end together: what the
/// task allows (PR_SET_TIMERSLACK), nothing for one of real time, and for a
/// wait for files also a thousandth of it: nobody who waits for ten seconds
/// minds ten milliseconds.
pub fn slack(p: &super::Process, dl: u64, now: u64, files: bool) -> u64 {
    if p.rtprio != 0 { return 0; }
    let s = p.slack.0;
    if files { s.max((dl.saturating_sub(now) >> 10).min(50 * MS)) } else { s }
}

/// For /proc/sched_debug.
pub fn report() -> alloc::string::String {
    use core::fmt::Write;
    let (mut s, now) = (alloc::string::String::from("alarms_us"), pit::uptime_ns());
    let left = |t: u64| if t == NEVER { -1 } else { (t as i64 - now as i64) / 1000 };
    for a in &ALARMS[..smp::count()] { let _ = write!(s, " {}/{}/{}", left(a.tick.load(Relaxed)), left(a.sleep.load(Relaxed)), left(a.set.load(Relaxed))); }
    s.push('\n');

    s
}
