//! Local APIC timer as the system tick, for machines whose chipset gates the
//! 8254 PIT clock (common on recent Intel laptops): there IRQ0 never fires,
//! so nothing that sleeps would ever wake up. Same vector (32) and rate as
//! the PIT tick; calibrated against the TSC. xAPIC (MMIO) and x2APIC (MSRs).
use super::cpu::{inb, outb, rdmsr, rdtsc, wrmsr};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static X2: AtomicBool = AtomicBool::new(false);
static MMIO: AtomicU64 = AtomicU64::new(0);
static PER_TICK: AtomicU64 = AtomicU64::new(0);
/// TSC-deadline mode (CPUID.1:ECX[24]): the timers are set to a value of the
/// time stamp counter. Without it they count down.
static TSC_DL: AtomicBool = AtomicBool::new(false);
const MSR_TSC_DEADLINE: u32 = 0x6E0;

const SVR: u32 = 0xF0;
const EOI: u32 = 0xB0;
const LVT_TIMER: u32 = 0x320;
const LVT_LINT0: u32 = 0x350;
const LVT_LINT1: u32 = 0x360;
const TMR_INIT: u32 = 0x380;
const TMR_CUR: u32 = 0x390;
const TMR_DIV: u32 = 0x3E0;
const TIMER_VECTOR: u32 = 32;

pub fn active() -> bool { ACTIVE.load(Ordering::Relaxed) }

fn rd(reg: u32) -> u32 {
    if X2.load(Ordering::Relaxed) { unsafe { rdmsr(0x800 + (reg >> 4)) as u32 } }
    else { unsafe { core::ptr::read_volatile((MMIO.load(Ordering::Relaxed) + reg as u64) as *const u32) } }
}
fn wr(reg: u32, v: u32) {
    if X2.load(Ordering::Relaxed) { unsafe { wrmsr(0x800 + (reg >> 4), v as u64) } }
    else { unsafe { core::ptr::write_volatile((MMIO.load(Ordering::Relaxed) + reg as u64) as *mut u32, v) } }
}

pub fn eoi() { wr(EOI, 0); }

/// True if PIT channel 0 is counting (read its counter twice, ~2 ms apart).
pub fn pit_counts() -> bool {
    let read = || unsafe { outb(0x43, 0x00); let lo = inb(0x40) as u16; let hi = inb(0x40) as u16; lo | hi << 8 };
    let a = read();
    let mut changed = false;
    let start = rdtsc();
    let span = super::pit::tsc_mhz().max(1) * 2_000; // ~2 ms
    while rdtsc() - start < span {
        if read() != a { changed = true; break; }
    }
    changed
}

fn delay_us(us: u64) {
    let start = rdtsc();
    let span = super::pit::tsc_mhz().max(1) * us;
    while rdtsc() - start < span { core::hint::spin_loop(); }
}

/// The timer interrupts once for each time it is set (`alarm`).
fn once(vector: u32) {
    if TSC_DL.load(Ordering::Relaxed) {
        wr(LVT_TIMER, 0b10 << 17 | vector);
        // the LVT write must be visible before the first deadline (SDM 10.5.4.1)
        unsafe { core::arch::asm!("mfence", options(nostack)); }
        unsafe { wrmsr(MSR_TSC_DEADLINE, 0); }
    } else {
        wr(LVT_TIMER, vector);
        wr(TMR_INIT, 0);
    }
}
/// `once` for the first processor. Some processors have the deadlines in name
/// only, until they get new microcode: see one arrive before they are trusted.
fn begin(vector: u32) {
    once(vector);
    if !TSC_DL.load(Ordering::Relaxed) { return; }
    let (reg, bit) = (0x200 + (vector / 32) * 0x10, 1 << (vector % 32));
    unsafe { wrmsr(MSR_TSC_DEADLINE, rdtsc() + super::pit::tsc_mhz().max(1) * 100); }
    let start = rdtsc();
    // (it is not served yet: interrupts are off, or that one does nothing)
    while rd(reg) & bit == 0 && unsafe { rdmsr(MSR_TSC_DEADLINE) } != 0 && rdtsc() - start < super::pit::tsc_mhz().max(1) * 20_000 { core::hint::spin_loop(); }
    if rdtsc() - start < super::pit::tsc_mhz().max(1) * 20_000 { return; }
    crate::klog!("lapic: no deadline came, counting instead");
    TSC_DL.store(false, Ordering::Relaxed);
    once(vector);
}

/// The LAPIC timer is the clock, `hz` times a second. Returns false if there is
/// no usable APIC.
pub fn start_timer(hz: u64) -> bool {
    let Some(per_tick) = setup(hz) else { return false };
    begin(TIMER_VECTOR);
    ACTIVE.store(true, Ordering::Relaxed);
    crate::proc::alarm::tick_every(1);
    crate::klog!("lapic: timer tick at {} Hz ({}, {})", hz, if X2.load(Ordering::Relaxed) { "x2APIC" } else { "xAPIC" },
        if tsc_deadline() { alloc::string::String::from("deadlines") } else { alloc::format!("{} counts per tick", per_tick) });
    true
}

/// The BSP keeps the PIT as its tick, but the other CPUs need the local APIC
/// (IPIs, their own timers), and its own timer ends the sleeps here.
pub fn setup_for_smp(hz: u64) -> bool {
    if ACTIVE.load(Ordering::Relaxed) || PER_TICK.load(Ordering::Relaxed) != 0 { return true; }
    if setup(hz).is_none() { return false; }
    begin(crate::proc::alarm::VECTOR as u32);
    true
}

/// This processor's timer interrupts at `at` (uptime in ns), once; NEVER: not
/// at all. It may come too early when that is far away or it counts a little
/// too fast: whoever is waiting for it looks at the clock.
pub fn alarm(at: u64) {
    let per_tick = PER_TICK.load(Ordering::Relaxed);
    if per_tick == 0 { return; } // (no timer)
    let deadlines = TSC_DL.load(Ordering::Relaxed);
    if at == u64::MAX { if deadlines { unsafe { wrmsr(MSR_TSC_DEADLINE, 0); } } else { wr(TMR_INIT, 0); } return; }
    // (an hour at most, which cannot overflow)
    let left = at.saturating_sub(super::pit::uptime_ns()).min(3_600_000_000_000);
    if deadlines { unsafe { wrmsr(MSR_TSC_DEADLINE, rdtsc() + (left as u128 * super::pit::tsc_khz() as u128 / 1_000_000) as u64 + 1); } }
    else { wr(TMR_INIT, (left as u128 * per_tick as u128 * super::pit::HZ as u128 / 1_000_000_000 + 1).min(u32::MAX as u128) as u32); }
}

/// This CPU's local APIC id.
pub fn id() -> u32 {
    if X2.load(Ordering::Relaxed) { unsafe { rdmsr(0x802) as u32 } } else { rd(0x20) >> 24 }
}

/// Enable this CPU's local APIC and calibrate its timer (left masked).
fn setup(hz: u64) -> Option<u64> {
    let c = super::cpu::cpuid(1, 0);
    if c.edx & (1 << 9) == 0 { crate::klog!("lapic: no local APIC"); return None; }
    let mut base = unsafe { rdmsr(0x1B) };
    if base & (1 << 11) == 0 { base |= 1 << 11; unsafe { wrmsr(0x1B, base) }; }
    if base & (1 << 10) != 0 {
        X2.store(true, Ordering::Relaxed);
    } else {
        let phys = base & 0xFFFF_F000;
        MMIO.store(crate::drivers::net::map_mmio(phys, 0x1000), Ordering::Relaxed);
    }
    // software-enable, spurious vector 0xFF; keep the 8259 reachable through
    // LINT0 (ExtINT) if the firmware left it masked
    wr(SVR, rd(SVR) | 0x1FF);
    if rd(LVT_LINT0) & (1 << 16) != 0 { wr(LVT_LINT0, 0x700); }
    if rd(LVT_LINT1) & (1 << 16) != 0 { wr(LVT_LINT1, 0x400); }
    // calibrate: count down from max for 10 ms (masked, one-shot)
    wr(TMR_DIV, 0x3); // divide by 16
    wr(LVT_TIMER, 1 << 16 | TIMER_VECTOR);
    wr(TMR_INIT, 0xFFFF_FFFF);
    delay_us(10_000);
    let elapsed = 0xFFFF_FFFFu32 - rd(TMR_CUR);
    wr(TMR_INIT, 0);
    let per_tick = (elapsed as u64 * 100 / hz).max(1);
    if elapsed < 1000 { crate::klog!("lapic: timer does not count ({} in 10 ms)", elapsed); return None; }
    PER_TICK.store(per_tick, Ordering::Relaxed);
    // an invariant TSC is required too, or deadlines drift with the clock
    let dl = super::cpu::cpuid(1, 0).ecx & (1 << 24) != 0 && crate::cmdline_arg("notscdeadline").is_none();
    TSC_DL.store(dl, Ordering::Relaxed);
    Some(per_tick)
}

const ICR_LO: u32 = 0x300;
const ICR_HI: u32 = 0x310;

/// Fixed-delivery IPI to the CPU with local APIC id `dest`.
pub fn send_ipi(dest: u32, vector: u8) {
    if X2.load(Ordering::Relaxed) {
        unsafe { wrmsr(0x830, (dest as u64) << 32 | 1 << 14 | vector as u64); }
    } else {
        // wait for the previous IPI to be delivered
        for _ in 0..100_000 { if rd(ICR_LO) & (1 << 12) == 0 { break; } core::hint::spin_loop(); }
        wr(ICR_HI, dest << 24);
        wr(ICR_LO, 1 << 14 | vector as u32);
    }
}

fn icr(dest: u32, low: u32) {
    if X2.load(Ordering::Relaxed) { unsafe { wrmsr(0x830, (dest as u64) << 32 | low as u64); } } else {
        for _ in 0..100_000 { if rd(ICR_LO) & (1 << 12) == 0 { break; } core::hint::spin_loop(); }
        wr(ICR_HI, dest << 24);
        wr(ICR_LO, low);
    }
}
/// INIT: the processor waits for a start-up IPI.
pub fn send_init(dest: u32) { icr(dest, 0x4500); }
/// Start-up IPI: run the real mode code at `page` (below 1 MiB).
pub fn send_startup(dest: u32, page: u64) { icr(dest, 0x4600 | (page >> 12) as u32 & 0xFF); }
/// An NMI to the CPU with local APIC id `dest`: it arrives with interrupts
/// off too.
pub fn send_nmi(dest: u32) { icr(dest, 1 << 14 | 4 << 8); }

/// Registers of the boot processor's APIC that suspend to RAM loses.
const SAVED: [u32; 9] = [0x80, 0xD0, 0xE0, LVT_LINT0, LVT_LINT1, 0x370, 0x340, 0x330, TMR_DIV];

pub fn save() -> Option<[u32; 9]> {
    if !ACTIVE.load(Ordering::Relaxed) && PER_TICK.load(Ordering::Relaxed) == 0 { return None; }
    let x2 = X2.load(Ordering::Relaxed);
    // (the destination registers do not exist or are read-only in x2APIC mode)
    Some(SAVED.map(|r| if x2 && matches!(r, 0xD0 | 0xE0) { 0 } else { rd(r) }))
}
pub fn restore(s: &[u32; 9]) {
    let x2 = X2.load(Ordering::Relaxed);
    on(x2);
    wr(SVR, rd(SVR) | 0x1FF);
    for (r, v) in SAVED.iter().zip(s) { if !(x2 && matches!(*r, 0xD0 | 0xE0)) { wr(*r, *v); } }
    // forget what the firmware left unfinished
    for _ in 0..8 { wr(EOI, 0); }
    once(if active() { TIMER_VECTOR } else { crate::proc::alarm::VECTOR as u32 });
    crate::proc::alarm::tick_every(1);
    crate::proc::alarm::again();
}

/// Enable this CPU's APIC in the mode the kernel uses: from off to x2APIC
/// goes only through xAPIC mode.
fn on(x2: bool) {
    let base = unsafe { rdmsr(0x1B) };
    if base & (1 << 11) == 0 { unsafe { wrmsr(0x1B, base | 1 << 11); } }
    if x2 { unsafe { wrmsr(0x1B, rdmsr(0x1B) | 3 << 10); } }
}

pub fn tsc_deadline() -> bool { TSC_DL.load(Ordering::Relaxed) }

/// Local APIC of an application processor: same mode as the BSP; its timer
/// uses TSC deadlines when the CPU has them (else it counts, with the BSP's
/// calibration: the APIC timers share the bus clock). The timer is left
/// stopped: the CPU starts idle.
pub fn ap_init() {
    on(X2.load(Ordering::Relaxed));
    wr(SVR, rd(SVR) | 0x1FF);
    wr(LVT_LINT0, 1 << 16);
    wr(LVT_LINT1, 0x400); // NMI
    wr(TMR_DIV, 0x3);
    once(TIMER_VECTOR);
}
