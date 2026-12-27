//! A processor's own interrupts: its timer, and calls between processors.
use super::cpu::{rdtsc, sysreg};
use super::gic;
use crate::arch::smp::MAX_CPUS;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Counts between two ticks of the first processor.
static EVERY: AtomicU64 = AtomicU64::new(0);
static NEXT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

pub fn active() -> bool { ACTIVE.load(Relaxed) }
pub fn eoi() { gic::done(); }
pub fn pit_counts() -> bool { false }
pub fn setup_for_smp(_: u64) -> bool { gic::init() }
pub fn id() -> u32 { gic::own_name() }
pub fn send_ipi(dest: u32, vector: u8) { gic::call(dest, vector); }
pub fn send_init(_: u32) {}
pub fn send_startup(_: u32, _: u64) {}
/// (there is no interrupt that cannot be masked)
pub fn send_nmi(_: u32) {}

fn per_tick() -> u64 { (super::pit::tsc_khz() * 1000 / super::pit::HZ).max(1) }
fn set(at: u64) {
    NEXT[crate::arch::smp::id()].store(at, Relaxed);
    sysreg!(write "cntv_cval_el0", at);
    sysreg!(write "cntv_ctl_el0", 1);
    unsafe { core::arch::asm!("isb"); }
}

pub fn start_timer(hz: u64) -> bool {
    if !gic::init() { return false; }
    EVERY.store(per_tick(), Relaxed);
    ACTIVE.store(true, Relaxed);
    set(rdtsc() + per_tick());
    crate::klog!("timer: tick at {} Hz from the system counter ({} kHz)", hz, super::pit::tsc_khz());
    true
}

/// The tick of the first processor every `ms`.
pub fn tick_every(ms: u64) {
    if !active() { return; }
    EVERY.store(per_tick() * ms.max(1), Relaxed);
    set(rdtsc() + per_tick() * ms.max(1));
}

/// The timer's interrupt was taken: its line stays up until there is a new
/// time or it is off.
pub fn timer_came() {
    let me = crate::arch::smp::id();
    if me != 0 { ap_timer_stop(); return; }
    let (now, every) = (rdtsc(), EVERY.load(Relaxed).max(1));
    let next = NEXT[0].load(Relaxed) + every;
    // (late by more than a tick, after a stop in a debugger or a host: go on from now)
    set(if next + every < now { now + every } else { next });
}

pub fn tsc_deadline() -> bool { true }
pub fn ap_timer_arm() { set(rdtsc() + per_tick()); }
pub fn ap_timer_stop() { sysreg!(write "cntv_ctl_el0", 0); unsafe { core::arch::asm!("isb"); } }
pub fn ap_init() { gic::init_cpu(); ap_timer_stop(); }

pub fn save() -> Option<[u32; 9]> { None }
pub fn restore(_: &[u32; 9]) {}
