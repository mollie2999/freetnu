//! How fast the processors run, where they do not choose for themselves as
//! Intel's since Skylake do (HWP, in power.rs). A firmware may hand the
//! machine over in a slow state, or in the slow one of a laptop on battery:
//! without this it stays there for good.
//!
//! * Intel Sandy Bridge to Broadwell, later ones whose firmware hides HWP,
//!   Goldmont; Nehalem and Westmere; Silvermont and Airmont (these want a
//!   voltage with each ratio): IA32_PERF_CTL.
//! * AMD since Zen 3, some Zen 2: CPPC. The processor chooses, like HWP.
//! * AMD since family 10h: up to eight steps, MSRs C001_0061 to 006B.
//!
//! For the first and the last we look every few milliseconds how much of the
//! time each processor was at work (MPERF against the time stamp counter),
//! and choose by that and by the preference (`energy_performance_preference`,
//! the power profiles of the desktop). In doubt it is the highest: a processor
//! that is through sooner sleeps longer.
//! In a virtual machine the host decides. `nocpufreq`: all stays as it was.
use crate::arch::{cpu::{cpuid, rdmsr, rdmsr_try, rdtsc, wrmsr, wrmsr_try}, pit, smp};
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Way { /// ratio in bits 8-15, or for the oldest in bits 0-7
    Ratio(u32), Atom, Cppc, Steps }

/// Levels: lowest, the one without turbo, highest. And what a level is, in kHz.
pub struct Found { pub way: Way, pub low: u32, pub base: u32, pub high: u32, pub text: String }
static UNIT: AtomicU32 = AtomicU32::new(100_000);
static STEP: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];
/// Atom: voltages for the lowest and the highest ratio, and for turbo
static VOLT: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

const PERF_STATUS: u32 = 0x198; const PERF_CTL: u32 = 0x199; const MISC: u32 = 0x1A0;
const CAP: u32 = 0xC001_02B0; const ENABLE: u32 = 0xC001_02B1; const REQUEST: u32 = 0xC001_02B3;
const LIMIT: u32 = 0xC001_0061; const COMMAND: u32 = 0xC001_0062; const STEPS: u32 = 0xC001_0064; const HWCR: u32 = 0xC001_0015;

/// Family and model of this processor.
fn model() -> (u32, u32) {
    let v = cpuid(1, 0).eax;
    let f = v >> 8 & 15;
    let m = v >> 4 & 15;
    (if f == 15 { f + (v >> 20 & 255) } else { f }, if f == 15 || f == 6 { m | (v >> 16 & 15) << 4 } else { m })
}

/// None: with the reason.
pub fn find(intel: bool, amd: bool) -> Result<Found, &'static str> {
    if cpuid(1, 0).ecx & 1 << 31 != 0 { return Err("a virtual machine: the host decides"); }
    let (f, m) = model();
    if intel { intel_way(f, m) } else if amd { amd_way(f) } else { Err("not known for this maker") }
}

fn intel_way(f: u32, m: u32) -> Result<Found, &'static str> {
    if f != 6 || cpuid(1, 0).ecx & 1 << 7 == 0 { return Err("the processor has no SpeedStep"); }
    let old = matches!(m, 0x1A | 0x1E | 0x1F | 0x2E | 0x25 | 0x2C | 0x2F);
    let atom = matches!(m, 0x37 | 0x4A | 0x4D | 0x5A | 0x5D | 0x4C);
    let core = matches!(m, 0x2A | 0x2D | 0x3A | 0x3E | 0x3C | 0x3F | 0x45 | 0x46 | 0x3D | 0x47 | 0x4F | 0x56 | 0x4E | 0x5E | 0x55 | 0x8E | 0x9E | 0xA5 | 0xA6 | 0x5C | 0x5F | 0x7A | 0x66);
    if !old && !atom && !core { return Err("frequency left to the firmware (no HWP, and an unknown model)"); }
    // some servers keep it for themselves
    if rdmsr_try(0x1AA).is_some_and(|v| v & 1 << 8 != 0) { return Err("the firmware keeps the frequency for itself"); }
    let misc = rdmsr_try(MISC).ok_or("no MISC_ENABLE")?;
    if misc & 1 << 16 == 0 && misc & 1 << 20 != 0 { return Err("SpeedStep is off, and the firmware has locked that"); }
    let get = |n| rdmsr_try(n).ok_or("the processor does not say its frequencies");
    let turbo = cpuid(6, 0).eax & 1 << 1 != 0;
    let (way, low, base, high);
    if atom {
        let (r, v) = (get(0x66A)?, get(0x66B)?);
        (low, base) = ((r >> 8) as u32 & 0x7F, (r >> 16) as u32 & 0x7F);
        high = if turbo { (get(0x66C)? as u32 & 0x7F).max(base) } else { base };
        for (i, x) in [v >> 8 & 0x7F, v >> 16 & 0x7F, get(0x66D)? & 0x7F].into_iter().enumerate() { VOLT[i].store(x as u32, Relaxed); }
        UNIT.store(bus(get(0xCD)? as usize & 15), Relaxed);
        way = Way::Atom;
    } else {
        let r = get(0xCE)?;
        (low, base) = ((r >> 40) as u32 & 0xFF, (r >> 8) as u32 & 0xFF);
        high = if turbo { (rdmsr_try(0x1AD).unwrap_or(0) as u32 & 0xFF).max(base) } else { base };
        // (which bits it is tells the state it is in)
        let now = get(PERF_STATUS)? as u32 & 0xFFFF;
        let shift = if old { 0 } else { 8 };
        if old && (now >> 8 != 0 || now > high.max(base) + 1) { return Err("frequency left to the firmware (an unknown form)"); }
        UNIT.store(if old { 133_333 } else { 100_000 }, Relaxed);
        way = Way::Ratio(shift);
    }
    if low == 0 || base < low || base > 100 { return Err("the processor says nothing useful about its frequencies"); }
    Ok(Found { way, low, base, high, text: String::from("Intel SpeedStep") })
}
/// The clock an Atom multiplies.
fn bus(i: usize) -> u32 { *[83_300, 100_000, 133_300, 116_700, 80_000, 93_300, 90_000, 88_900, 87_500].get(i).unwrap_or(&100_000) }

fn amd_way(f: u32) -> Result<Found, &'static str> {
    let most = cpuid(0x8000_0000, 0).eax;
    if most >= 0x8000_0008 && cpuid(0x8000_0008, 0).ebx & 1 << 27 != 0 {
        let c = rdmsr_try(CAP).unwrap_or(0);
        let (low, base, high) = (c as u32 & 0xFF, (c >> 16) as u32 & 0xFF, (c >> 24) as u32 & 0xFF);
        if low != 0 && low <= base && base <= high && wrmsr_try(ENABLE, 1) && rdmsr_try(REQUEST).is_some() {
            UNIT.store(pit::tsc_mhz() as u32 * 1000 / base, Relaxed);
            return Ok(Found { way: Way::Cppc, low, base, high, text: String::from("AMD CPPC") });
        }
    }
    if f < 0x10 || most < 0x8000_0007 || cpuid(0x8000_0007, 0).edx & 1 << 7 == 0 { return Err("frequency left to the firmware (no hardware P-states)"); }
    let l = rdmsr_try(LIMIT).ok_or("the processor does not say its P-states")?;
    let last = (l >> 4 & 7) as u32;
    if last == 0 { return Err("the processor has one P-state only"); }
    // (the list begins with those of the turbo in some families: P0 is the one of the time stamp counter)
    let all: [u32; 8] = core::array::from_fn(|i| rdmsr_try(STEPS + i as u32).filter(|v| v >> 63 != 0).and_then(|v| mhz(f, v)).unwrap_or(0));
    let tsc = pit::tsc_mhz() as u32;
    let first = all.iter().position(|x| *x != 0 && x.abs_diff(tsc) * 20 <= tsc).unwrap_or(0);
    let mut above = u32::MAX;
    for i in 0..=last as usize {
        // (what does not go down is not one of these: the number is only shown, it says nothing then)
        let v = all.get(first + i).copied().filter(|x| *x != 0 && *x < above).unwrap_or(if i == 0 { tsc } else { 0 });
        if v != 0 { above = v; }
        STEP[last as usize - i].store(v * 1000, Relaxed);
    }
    Ok(Found { way: Way::Steps, low: 0, base: last, high: last, text: format!("AMD, {} P-states", last + 1) })
}
/// What a P-state is, in MHz.
fn mhz(family: u32, v: u64) -> Option<u32> {
    let v = v as u32;
    Some(match family {
        0x10 | 0x15 | 0x16 => 100 * ((v & 0x3F) + 0x10) >> (v >> 6 & 7),
        0x11 => 100 * ((v & 0x3F) + 8) >> (v >> 6 & 7),
        0x17 | 0x18 | 0x19 => { let d = v >> 8 & 0x3F; if d == 0 { return None; } 200 * (v & 0xFF) / d }
        0x1A => 5 * (v & 0xFFF),
        _ => return None,
    })
}

pub fn khz(way: Way, level: u32) -> u64 {
    if way == Way::Steps { return STEP[level.min(7) as usize].load(Relaxed) as u64; }
    level as u64 * UNIT.load(Relaxed) as u64
}

// ------------------------------------------------------------------ choosing

struct Load { work: AtomicU64, time: AtomicU64, level: AtomicU32, calm: AtomicU8 }
static LOADS: [Load; smp::MAX_CPUS] = [const { Load { work: AtomicU64::new(0), time: AtomicU64::new(0), level: AtomicU32::new(u32::MAX), calm: AtomicU8::new(0) } }; smp::MAX_CPUS];

/// The level for a processor that was at work for `busy` per cent of the time.
fn choose(epp: u8, busy: u32, low: u32, base: u32, top: u32) -> u32 {
    let mid = (low + base + 1) / 2;
    match epp {
        0 => top,
        1..=0xBF => if busy >= 25 { top } else { mid.min(top) },
        0xC0..=0xFE => if busy >= 75 { top } else if busy >= 40 { base.min(top) } else if busy >= 15 { mid.min(top) } else { low },
        _ => if busy >= 50 { base.min(top) } else { low },
    }
}

/// From the timer of each processor; `new`: the preference has changed.
pub fn tick(way: Way, new: bool, epp: u8, turbo: bool, (low, base, high): (u32, u32, u32)) {
    let top = if turbo && epp != 0xFF { high } else { base };
    if way == Way::Cppc {
        if !new { return; }
        let min = if epp == 0 { base.min(top) } else { low };
        unsafe { wrmsr(ENABLE, 1); wrmsr(REQUEST, top as u64 | (min as u64) << 8 | (epp as u64) << 24); }
        return;
    }
    if WRONG.load(Relaxed) { return; }
    let l = &LOADS[smp::id()];
    let t = rdtsc();
    let past = t.wrapping_sub(l.time.load(Relaxed));
    if !new && past < pit::tsc_mhz() * 4000 { return; }
    l.time.store(t, Relaxed);
    let busy = if super::power::counts() {
        let m = unsafe { rdmsr(0xE7) };
        let d = m.wrapping_sub(l.work.swap(m, Relaxed));
        (d as u128 * 100 / past.max(1) as u128).min(100) as u32
    } else { 100 };
    let was = l.level.load(Relaxed);
    let mut to = choose(epp, busy, low, base, top);
    // (up at once, down when it has been quiet for a while)
    if !new && was != u32::MAX && to < was {
        let c = l.calm.load(Relaxed);
        if c < 4 { l.calm.store(c + 1, Relaxed); to = was; }
    } else { l.calm.store(0, Relaxed); }
    if to == was && !new { return; }
    l.level.store(to, Relaxed);
    if !unsafe { set(way, new, turbo, to, (low, base, high)) } && !WRONG.swap(true, Relaxed) {
        crate::klog!("cpufreq: the processor refuses the state {}: its frequency stays as it is", to);
    }
}
/// It did not take what we wrote: never again.
static WRONG: AtomicBool = AtomicBool::new(false);

unsafe fn set(way: Way, new: bool, turbo: bool, to: u32, (low, base, high): (u32, u32, u32)) -> bool {
    let off = if turbo || high == base { 0 } else { 1u64 << 32 };
    match way {
        Way::Ratio(_) | Way::Atom => {
            if new { let m = rdmsr(MISC); if m & 1 << 16 == 0 && !wrmsr_try(MISC, m | 1 << 16) { return false; } }
            wrmsr_try(PERF_CTL, off | match way { Way::Ratio(s) => (to as u64) << s, _ => (to as u64) << 8 | volts(to, low, base) as u64 })
        }
        Way::Steps => {
            if new && cpuid(0x8000_0007, 0).edx & 1 << 9 != 0 { let h = rdmsr_try(HWCR).unwrap_or(0); let w = if turbo { h & !(1 << 25) } else { h | 1 << 25 }; if w != h { wrmsr_try(HWCR, w); } }
            // (no higher than the firmware allows at the moment: heat, a weak power supply)
            wrmsr_try(COMMAND, ((base - to) as u64).max(rdmsr(LIMIT) & 7))
        }
        Way::Cppc => true,
    }
}
/// The voltage an Atom needs for a ratio.
fn volts(to: u32, low: u32, base: u32) -> u32 {
    let [a, b, t] = core::array::from_fn(|i| VOLT[i].load(Relaxed));
    if to > base { t } else { between(to, low, base, a, b) }
}
fn between(to: u32, low: u32, base: u32, a: u32, b: u32) -> u32 {
    if base <= low || b <= a { return a.max(b); }
    a + ((to.max(low) - low) * (b - a)).div_ceil(base - low)
}

/// (Only real processors have all this: at least the arithmetic is looked at.)
pub fn self_test() -> bool {
    mhz(0x17, 1 << 63 | 8 << 8 | 0x88) == Some(3400) && mhz(0x10, 0x0C) == Some(2800) && mhz(0x10, 0x40 | 0x10) == Some(1600) && mhz(0x1A, 0x35C) == Some(4300) && mhz(0x17, 0).is_none()
        && between(8, 8, 20, 40, 64) == 40 && between(20, 8, 20, 40, 64) == 64 && between(9, 8, 20, 40, 64) == 42 && between(9, 8, 8, 40, 64) == 64
        && choose(0x80, 30, 8, 24, 34) == 34 && choose(0x80, 3, 8, 24, 34) == 16 && choose(0xFF, 100, 8, 24, 24) == 24 && choose(0xFF, 3, 8, 24, 24) == 8
        && choose(0xC0, 50, 8, 24, 34) == 24 && choose(0, 0, 8, 24, 34) == 34 && choose(0x80, 3, 0, 2, 2) == 1
}
