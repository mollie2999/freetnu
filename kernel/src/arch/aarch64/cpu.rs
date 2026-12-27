//! Low level helpers: system registers, translation tables, interrupts, and
//! the window through which PCI devices have ports.
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

macro_rules! sysreg {
    (read $r:literal) => {{ let v: u64; #[allow(unused_unsafe)] unsafe { core::arch::asm!(concat!("mrs {}, ", $r), out(reg) v, options(nomem, nostack, preserves_flags)); } v }};
    (write $r:literal, $v:expr) => {{ let v: u64 = $v; #[allow(unused_unsafe)] unsafe { core::arch::asm!(concat!("msr ", $r, ", {}"), in(reg) v, options(nostack, preserves_flags)); } }};
}
pub(crate) use sysreg;

// ---------------------------------------------------------------- ports

/// Where the ports of PCI devices are in memory (the host bridge's window),
/// and how many. Those below 0x1000 are the PC's own devices, which are not
/// here: they read as a bus with nobody on it.
static PORTS: AtomicU64 = AtomicU64::new(0);
static PORTS_N: AtomicU64 = AtomicU64::new(0);
pub fn set_ports(virt: u64, len: u64) { PORTS_N.store(len, Ordering::Relaxed); PORTS.store(virt, Ordering::Release); }
#[inline] fn port<T>(p: u16) -> Option<*mut T> {
    let at = PORTS.load(Ordering::Acquire);
    (at != 0 && p >= 0x1000 && (p as u64) < PORTS_N.load(Ordering::Relaxed)).then_some((at + p as u64) as *mut T)
}
#[inline] pub unsafe fn outb(p: u16, v: u8) { if let Some(a) = port(p) { mb(); core::ptr::write_volatile(a, v); } }
#[inline] pub unsafe fn inb(p: u16) -> u8 { port(p).map_or(!0, |a| { let v = core::ptr::read_volatile(a); mb(); v }) }
#[inline] pub unsafe fn outw(p: u16, v: u16) { if let Some(a) = port(p) { mb(); core::ptr::write_volatile(a, v); } }
#[inline] pub unsafe fn inw(p: u16) -> u16 { port(p).map_or(!0, |a| { let v = core::ptr::read_volatile(a); mb(); v }) }
#[inline] pub unsafe fn outl(p: u16, v: u32) { if let Some(a) = port(p) { mb(); core::ptr::write_volatile(a, v); } }
#[inline] pub unsafe fn inl(p: u16) -> u32 { port(p).map_or(!0, |a| { let v = core::ptr::read_volatile(a); mb(); v }) }
#[inline] pub fn io_wait() {}

/// Everything written so far is seen by devices before what comes next.
#[inline] pub fn mb() { unsafe { asm!("dsb sy", options(nostack, preserves_flags)); } }

// ---------------------------------------------------------------- memory

/// The kernel's own half has a register to itself (TTBR1); a program's is in
/// TTBR0. "The kernel's table" for a processor with no program stands for an
/// empty one there.
#[repr(C, align(4096))]
struct Empty([u64; 512]);
static EMPTY: Empty = Empty([0; 512]);
static EMPTY_AT: AtomicU64 = AtomicU64::new(0);
const ROOT: u64 = 0x0000_ffff_ffff_f000;

/// The table of the kernel's half.
pub fn kernel_root() -> u64 { sysreg!(read "ttbr1_el1") & ROOT }
#[inline] pub fn read_cr3() -> u64 {
    let v = sysreg!(read "ttbr0_el1") & ROOT;
    if v == EMPTY_AT.load(Ordering::Relaxed) || v == 0 { kernel_root() } else { v }
}
/// Another program's memory, or the same again: then the processor forgets
/// what it remembers of it.
#[inline] pub unsafe fn write_cr3(v: u64) {
    let v = if v & ROOT == kernel_root() { EMPTY_AT.load(Ordering::Relaxed) } else { v & ROOT };
    asm!("dsb ishst", "msr ttbr0_el1, {}", "isb", "tlbi vmalle1", "dsb nsh", "isb", in(reg) v, options(nostack, preserves_flags));
}
/// Every processor forgets the page at `addr` (the hardware tells the others).
#[inline] pub unsafe fn invlpg(addr: u64) { asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb", in(reg) addr >> 12 & 0xfff_ffff_ffff, options(nostack, preserves_flags)); }
/// Every processor forgets all pages.
#[inline] pub fn flush_everywhere() { unsafe { asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack, preserves_flags)); } }

/// The smallest line of the data and of the instruction cache.
fn lines() -> (u64, u64) { let c = sysreg!(read "ctr_el0"); (4 << (c >> 16 & 15), 4 << (c & 15)) }
/// The frame at `phys` holds instructions now: what was written goes to where
/// instructions are fetched from, and old ones are forgotten.
pub fn sync_code(phys: u64) { sync_code_at(crate::mm::phys_to_virt(phys) as u64, 4096); }
pub fn sync_code_at(start: u64, len: u64) {
    let c = sysreg!(read "ctr_el0");
    let (d, i) = lines();
    unsafe {
        // (IDC, DIC: processors that need the one or the other no more)
        if c >> 28 & 1 == 0 { let mut a = start & !(d - 1); while a < start + len { asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags)); a += d; } }
        asm!("dsb ish", options(nostack, preserves_flags));
        if c >> 29 & 1 == 0 {
            // (an instruction cache may be indexed by the address a program
            // uses: all of it)
            let _ = i;
            asm!("ic ialluis", "dsb ish", options(nostack, preserves_flags));
        }
        asm!("isb", options(nostack, preserves_flags));
    }
}
/// Write back (and forget) what the caches hold of [virt, virt + len), for a
/// device that does not look into them.
pub fn clean_range(virt: u64, len: u64) {
    let (d, _) = lines();
    let mut a = virt & !(d - 1);
    while a < virt + len { unsafe { asm!("dc civac, {}", in(reg) a, options(nostack, preserves_flags)); } a += d; }
    mb();
}

/// MAIR_EL1: ordinary memory, registers of devices, memory that gathers
/// writes (mm/pte.rs names them by these places). The loader's tables use
/// places of its own choice: they get what we have at first and are written
/// anew below.
const MAIR: u64 = 0xff | 0x04 << 8 | 0x44 << 16;

/// The tables the loader made name kinds of memory by its own places in MAIR:
/// give every entry ours. Runs once, on the loader's stack, with nothing else
/// at work.
pub fn own_memory_kinds() {
    let theirs = sysreg!(read "mair_el1");
    let kind = |i: u64| match theirs >> (i * 8) & 0xff { 0xff => 0u64, v if v & 0xf0 == 0 => 1, 0x44 => 2, _ => 0 };
    // first only the entries that change, through a value of MAIR where both
    // old and new places are right, if there is one: with Limine there is
    if theirs & 0xff_ffff == MAIR { return; }
    fn walk(t: u64, level: u32, kind: &dyn Fn(u64) -> u64) {
        let t = unsafe { &mut *(crate::mm::phys_to_virt(t) as *mut [u64; 512]) };
        for e in t.iter_mut() {
            if *e & 1 == 0 { continue; }
            if level < 3 && *e & 2 != 0 { walk(*e & ROOT, level + 1, kind); continue; }
            *e = *e & !(7 << 2) | kind(*e >> 2 & 7) << 2;
        }
    }
    let root = kernel_root();
    unsafe {
        // everything stays ordinary memory while the entries are changed
        sysreg!(write "mair_el1", 0xffff_ffff_ffff_ffff);
        asm!("isb", options(nostack));
        flush_everywhere();
        walk(root, 0, &kind);
        asm!("dsb ish", options(nostack));
        sysreg!(write "mair_el1", MAIR);
        asm!("isb", options(nostack));
        flush_everywhere();
    }
}

/// The registers of a processor that say how memory looks, taken from the
/// first one for the others.
#[derive(Clone, Copy)]
pub struct Modes { pub mair: u64, pub tcr: u64, pub ttbr1: u64, pub sctlr: u64 }
pub fn modes() -> Modes { Modes { mair: sysreg!(read "mair_el1"), tcr: sysreg!(read "tcr_el1"), ttbr1: sysreg!(read "ttbr1_el1"), sctlr: sysreg!(read "sctlr_el1") } }
pub unsafe fn set_modes(m: &Modes) {
    asm!("dsb ish", "msr mair_el1, {0}", "msr tcr_el1, {1}", "msr ttbr1_el1, {2}", "isb", "tlbi vmalle1", "dsb nsh", "isb", "msr sctlr_el1, {3}", "isb",
        in(reg) m.mair, in(reg) m.tcr, in(reg) m.ttbr1, in(reg) m.sctlr, options(nostack));
    write_cr3(kernel_root());
}

// what x86 code asks for; there is nothing like it here
pub fn read_cr0() -> u64 { 0 }
pub fn read_cr4() -> u64 { 0 }
/// Where the last fault was.
#[inline] pub fn read_cr2() -> u64 { sysreg!(read "far_el1") }

// ---------------------------------------------------------------- time

/// The system counter: the same on every processor, at the rate of
/// CNTFRQ_EL0 (24 MHz to 1 GHz).
#[inline] pub fn rdtsc() -> u64 {
    let v: u64;
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)); }
    v
}

// ---------------------------------------------------------------- interrupts

#[inline] pub fn cli() { unsafe { asm!("msr daifset, #3", options(nomem, nostack, preserves_flags)); } }
#[inline] pub fn sti() { unsafe { asm!("msr daifclr, #3", options(nomem, nostack, preserves_flags)); } }
/// Interrupts off; true if they were on (give it back to `irq_restore`).
#[inline] pub fn irq_save() -> bool { let on = interrupts_enabled(); cli(); on }
#[inline] pub fn irq_restore(on: bool) { if on { sti(); } }
/// Sleep until an interrupt, also one that is masked.
#[inline] pub fn hlt() { unsafe { asm!("dsb sy", "wfi", options(nomem, nostack, preserves_flags)); } }
#[inline] pub fn interrupts_enabled() -> bool { sysreg!(read "daif") & 0x80 == 0 }
pub fn halt_forever() -> ! { loop { cli(); hlt(); } }

// ---------------------------------------------------------------- what it is

/// "ARM Cortex-A76", as far as the number says so.
pub fn brand_string(buf: &mut [u8; 48]) -> &str {
    let m = sysreg!(read "midr_el1");
    let (maker, part) = (m >> 24 & 0xff, m >> 4 & 0xfff);
    let name = match (maker, part) {
        (0x41, 0xd03) => "ARM Cortex-A53", (0x41, 0xd05) => "ARM Cortex-A55", (0x41, 0xd07) => "ARM Cortex-A57", (0x41, 0xd08) => "ARM Cortex-A72", (0x41, 0xd09) => "ARM Cortex-A73",
        (0x41, 0xd0a) => "ARM Cortex-A75", (0x41, 0xd0b) => "ARM Cortex-A76", (0x41, 0xd0c) => "ARM Neoverse N1", (0x41, 0xd0d) => "ARM Cortex-A77", (0x41, 0xd40) => "ARM Neoverse V1",
        (0x41, 0xd41) => "ARM Cortex-A78", (0x41, 0xd44) => "ARM Cortex-X1", (0x41, 0xd46) => "ARM Cortex-A510", (0x41, 0xd47) => "ARM Cortex-A710", (0x41, 0xd48) => "ARM Cortex-X2",
        (0x41, 0xd49) => "ARM Neoverse N2", (0x41, 0xd4d) => "ARM Cortex-A715", (0x41, 0xd4e) => "ARM Cortex-X3", (0x41, 0xd4f) => "ARM Neoverse V2",
        (0x51, 0x001) => "Qualcomm Oryon", (0x51, _) => "Qualcomm processor", (0x61, _) => "Apple processor", (0xc0, _) => "Ampere processor", (0, _) => "64-bit ARM processor (emulated)", _ => "64-bit ARM processor",
    };
    let n = name.len().min(48);
    buf[..n].copy_from_slice(&name.as_bytes()[..n]);
    core::str::from_utf8(&buf[..n]).unwrap_or("?")
}
pub fn vendor(buf: &mut [u8; 12]) -> &str {
    let m = sysreg!(read "midr_el1");
    let s = alloc::format!("{:#010x}", m & 0xffff_ffff);
    buf[..10].copy_from_slice(&s.as_bytes()[..10]);
    core::str::from_utf8(&buf[..10]).unwrap_or("?")
}

pub struct CpuidResult { pub eax: u32, pub ebx: u32, pub ecx: u32, pub edx: u32 }
/// (PCs only: a processor that has none of what is asked for)
pub fn cpuid(_: u32, _: u32) -> CpuidResult { CpuidResult { eax: 0, ebx: 0, ecx: 0, edx: 0 } }
pub unsafe fn rdmsr(_: u32) -> u64 { 0 }
pub unsafe fn wrmsr(_: u32, _: u64) {}

static HAS_PAN: AtomicBool = AtomicBool::new(false);
pub fn has_pan() -> bool { HAS_PAN.load(Ordering::Relaxed) }

/// Turn on what protects the kernel, on every processor: it never writes to
/// what is read-only, never runs what programs can write, and does not touch
/// their memory by accident. (never executable for programs, never for the
/// kernel, no access by accident: the three answers)
pub fn enable_features() -> (bool, bool, bool) {
    if EMPTY_AT.load(Ordering::Relaxed) == 0 {
        let at = crate::limine::EXECUTABLE_ADDRESS.response().map_or(0, |r| &raw const EMPTY as u64 - r.virtual_base + r.physical_base);
        EMPTY_AT.store(at, Ordering::Relaxed);
    }
    let mut s = sysreg!(read "sctlr_el1");
    s |= 1 << 14 | 1 << 15 | 1 << 26; // programs clean caches (DC, CTR, IC) themselves
    s |= 1 << 16 | 1 << 18;           // and may wait (WFI, WFE)
    s &= !(1 << 1 | 1 << 19 | 1 << 24 | 1 << 25); // unaligned access, writable code (JIT), little endian
    let pan = sysreg!(read "id_aa64mmfr1_el1") >> 20 & 15 != 0;
    if pan { s |= 1 << 23; } // (not set by itself at an exception: our entry does it)
    sysreg!(write "sctlr_el1", s);
    HAS_PAN.store(pan, Ordering::Relaxed);
    // programs read the counter themselves, nothing else of the timer; the
    // registers for floating point are theirs too
    sysreg!(write "cntkctl_el1", 1 << 1);
    sysreg!(write "cpacr_el1", 3 << 20);
    sysreg!(write "tpidr_el0", 0);
    sysreg!(write "mdscr_el1", 0);
    unsafe { asm!("isb", options(nostack)); write_cr3(kernel_root()); }
    (true, true, pan)
}

/// A random number of the hardware, if it has one.
pub fn rdrand() -> Option<u64> {
    if sysreg!(read "id_aa64isar0_el1") >> 60 & 15 == 0 { return None; }
    let (v, ok): (u64, u64);
    unsafe { asm!("mrs {}, s3_3_c2_c4_0", "cset {}, ne", out(reg) v, out(reg) ok, options(nomem, nostack)); }
    (ok != 0).then_some(v)
}

/// What programs learn of the processor (AT_HWCAP, AT_HWCAP2), as on Linux.
pub fn hwcap() -> (u64, u64) {
    let f = |r: u64, at: u32| r >> at & 15;
    let (i0, i1, p0) = (sysreg!(read "id_aa64isar0_el1"), sysreg!(read "id_aa64isar1_el1"), sysreg!(read "id_aa64pfr0_el1"));
    let mut h = 0u64;
    let mut put = |yes: bool, bit: u32| if yes { h |= 1 << bit };
    let (fp, simd) = (f(p0, 16), f(p0, 20));
    put(fp != 15, 0); put(simd != 15, 1); put(true, 2);
    put(f(i0, 4) >= 1, 3); put(f(i0, 4) >= 2, 4); put(f(i0, 8) >= 1, 5); put(f(i0, 12) >= 1, 6); put(f(i0, 16) >= 1, 7); put(f(i0, 20) >= 2, 8);
    put(fp == 1, 9); put(simd == 1, 10); put(f(i0, 28) >= 1, 12); put(f(i1, 12) >= 1, 13); put(f(i1, 16) >= 1, 14); put(f(i1, 20) >= 1, 15); put(f(i1, 0) >= 1, 16);
    put(f(i0, 32) >= 1, 17); put(f(i0, 36) >= 1, 18); put(f(i0, 40) >= 1, 19); put(f(i0, 44) >= 1, 20); put(f(i0, 12) >= 2, 21); put(f(i0, 48) >= 1, 23);
    put(f(i1, 20) >= 2, 26); put(f(i0, 52) >= 1, 27); put(f(i1, 36) >= 1, 29);
    (h, 0)
}
