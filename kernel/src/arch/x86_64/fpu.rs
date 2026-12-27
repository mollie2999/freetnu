//! The registers for floating point and vectors. The kernel does not use them:
//! while a program runs, and in every call it makes, they are the program's.
use alloc::boxed::Box;
use core::sync::atomic::Ordering;
use spin::Mutex;

/// User FPU/vector state: the fxsave image, or the XSAVE area (AVX, AVX-512)
/// when the CPU has it. FPU_MAX covers x87..AVX-512 (AMX is left off).
pub const FPU_MAX: usize = 4096;
#[repr(C, align(64))]
#[derive(Clone)]
pub struct Fpu(pub [u8; FPU_MAX]);
impl Fpu { pub fn zeroed() -> Box<Fpu> { unsafe { Box::new_zeroed().assume_init() } } }
static XSAVE_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static XSAVE_SIZE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(512);
static XCR0: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(3);
/// Bytes of user FPU state (512 without XSAVE).
pub fn fpu_size() -> usize { XSAVE_SIZE.load(Ordering::Relaxed) }
pub fn xcr0() -> u64 { XCR0.load(Ordering::Relaxed) }
pub fn xsave_on() -> bool { XSAVE_ON.load(Ordering::Relaxed) }

static FPU_INIT: Mutex<Option<Box<Fpu>>> = Mutex::new(None);

#[inline] pub fn fxsave(f: &mut Fpu) {
    unsafe {
        if xsave_on() { core::arch::asm!("xsave64 [{}]", in(reg) f.0.as_mut_ptr(), in("eax") u32::MAX, in("edx") u32::MAX, options(nostack)); }
        else { core::arch::asm!("fxsave64 [{}]", in(reg) f.0.as_mut_ptr(), options(nostack)); }
    }
}
#[inline] pub fn fxrstor(f: &Fpu) {
    unsafe {
        if xsave_on() { core::arch::asm!("xrstor64 [{}]", in(reg) f.0.as_ptr(), in("eax") u32::MAX, in("edx") u32::MAX, options(nostack)); }
        else { core::arch::asm!("fxrstor64 [{}]", in(reg) f.0.as_ptr(), options(nostack)); }
    }
}
/// Make an XSAVE image from user memory safe for xrstor (a bad header or
/// reserved MXCSR bits would fault in the kernel).
pub fn sanitize_fpu(f: &mut Fpu) {
    let mx = u32::from_le_bytes(f.0[24..28].try_into().unwrap()) & 0xFFFF;
    f.0[24..28].copy_from_slice(&mx.to_le_bytes());
    if xsave_on() {
        let bv = u64::from_le_bytes(f.0[512..520].try_into().unwrap()) & xcr0();
        f.0[512..520].copy_from_slice(&bv.to_le_bytes());
        for b in &mut f.0[520..576] { *b = 0; } // XCOMP_BV (standard format) and reserved
    }
}
pub fn fxsave_current(f: &mut Fpu) { fxsave(f); }
pub fn fxrstor_current(f: &Fpu) { fxrstor(f); }
pub fn fxrstor_from(f: &Fpu) { fxrstor(f); }

/// The registers of SSE, which the AES instructions use. (An encrypted root is
/// opened before there are programs.)
pub fn sse_on() {
    unsafe {
        let mut cr0 = super::cpu::read_cr0();
        cr0 &= !(1 << 2); // EM
        cr0 |= 1 << 1;    // MP
        cr0 &= !(1 << 3); // TS
        super::cpu::write_cr0(cr0);
        super::cpu::write_cr4(super::cpu::read_cr4() | (1 << 9) | (1 << 10)); // OSFXSR, OSXMMEXCPT
    }
}

/// The registers as code of the firmware may expect them (UEFI, 2.3.4: calling conventions of
/// x64). It can be called before there are programs, when the bootloader has left SSE off: an
/// instruction of SSE is an invalid one then.
pub fn for_firmware() {
    sse_on();
    let mxcsr: u32 = 0x1F80;
    unsafe { core::arch::asm!("fninit", "ldmxcsr [{}]", in(reg) &mxcsr, options(nostack)); }
}

/// Enable SSE for user mode (the kernel itself is soft-float and never
/// touches vector registers) and capture a clean initial FPU image.
pub fn fpu_init() {
    sse_on();
    unsafe {
        // XSAVE: AVX/AVX2 (and AVX-512) for user programs, llvmpipe above all
        let c1 = super::cpu::cpuid(1, 0);
        if c1.ecx & (1 << 26) != 0 && super::cpu::cpuid(0, 0).eax >= 0xD {
            let supported = { let d = super::cpu::cpuid(0xD, 0); d.eax as u64 | (d.edx as u64) << 32 };
            let mut want = 3u64; // x87, SSE
            if c1.ecx & (1 << 28) != 0 { want |= 4; } // AVX
            if super::cpu::cpuid(7, 0).ebx & (1 << 16) != 0 && supported & 0xE0 == 0xE0 { want |= 0xE0; } // AVX-512
            want &= supported;
            super::cpu::write_cr4(super::cpu::read_cr4() | (1 << 18)); // OSXSAVE
            core::arch::asm!("xsetbv", in("ecx") 0u32, in("eax") want as u32, in("edx") (want >> 32) as u32, options(nostack));
            let size = super::cpu::cpuid(0xD, 0).ebx as usize;
            if size <= FPU_MAX && size >= 576 {
                XCR0.store(want, Ordering::Relaxed);
                XSAVE_SIZE.store(size, Ordering::Relaxed);
                XSAVE_ON.store(true, Ordering::Relaxed);
                crate::klog!("cpu: XSAVE on, {} bytes of state{}{}", size, if want & 4 != 0 { ", AVX" } else { "" }, if want & 0xE0 != 0 { ", AVX-512" } else { "" });
            } else {
                core::arch::asm!("xsetbv", in("ecx") 0u32, in("eax") 3u32, in("edx") 0u32, options(nostack));
            }
        }
        core::arch::asm!("fninit", options(nostack));
        let mxcsr: u32 = 0x1F80;
        core::arch::asm!("ldmxcsr [{}]", in(reg) &mxcsr, options(nostack));
    }
    let mut f = Fpu::zeroed();
    fxsave(&mut f);
    *FPU_INIT.lock() = Some(f);
}

pub fn fresh_fpu() -> Box<Fpu> {
    let g = FPU_INIT.lock();
    match g.as_ref() { Some(f) => f.clone(), None => Fpu::zeroed() }
}

/// Another processor: the same switches as on the first.
pub fn on_cpu() {
    unsafe {
        if xsave_on() {
            let x = xcr0();
            core::arch::asm!("xsetbv", in("ecx") 0u32, in("eax") x as u32, in("edx") (x >> 32) as u32, options(nostack));
        }
        core::arch::asm!("fninit", options(nostack));
        let mxcsr: u32 = 0x1F80;
        core::arch::asm!("ldmxcsr [{}]", in(reg) &mxcsr, options(nostack));
    }
}
