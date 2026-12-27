//! A processor's own interrupts: its timer, and calls between processors.
use super::cpu::{rdtsc, sysreg};
use super::gic;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

static ACTIVE: AtomicBool = AtomicBool::new(false);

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

/// This processor's timer interrupts at `at` (uptime in ns), once; NEVER: not at
/// all.
pub fn alarm(at: u64) {
    if at == u64::MAX { return stop(); }
    let left = at.saturating_sub(super::pit::uptime_ns()).min(3_600_000_000_000);
    sysreg!(write "cntv_cval_el0", rdtsc() + (left as u128 * super::pit::tsc_khz() as u128 / 1_000_000) as u64 + 1);
    sysreg!(write "cntv_ctl_el0", 1);
    unsafe { core::arch::asm!("isb"); }
}
fn stop() { sysreg!(write "cntv_ctl_el0", 0); unsafe { core::arch::asm!("isb"); } }

pub fn start_timer(hz: u64) -> bool {
    if !gic::init() { return false; }
    ACTIVE.store(true, Relaxed);
    crate::proc::alarm::tick_every(1);
    crate::klog!("timer: tick at {} Hz from the system counter ({} kHz)", hz, super::pit::tsc_khz());
    true
}

/// The timer's interrupt was taken: its line stays up until there is a new
/// time (alarm::came sets one at once) or it is off.
pub fn timer_came() { stop(); }

pub fn tsc_deadline() -> bool { true }
pub fn ap_init() { gic::init_cpu(); stop(); }

pub fn save() -> Option<[u32; 9]> { None }
pub fn restore(_: &[u32; 9]) {}
