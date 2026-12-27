//! The registers for floating point and vectors. The kernel does not use them:
//! while a program runs, and in every call it makes, they are the program's.
//! (SVE stays off: programs are not told of it.)
use alloc::boxed::Box;
use core::arch::asm;

/// v0 to v31, FPSR, FPCR: struct user_fpsimd_state.
pub const FPU_MAX: usize = 528;
#[repr(C, align(16))]
#[derive(Clone)]
pub struct Fpu(pub [u8; FPU_MAX]);
impl Fpu { pub fn zeroed() -> Box<Fpu> { unsafe { Box::new_zeroed().assume_init() } } }
pub fn fpu_size() -> usize { FPU_MAX }
pub fn xcr0() -> u64 { 0 }
pub fn xsave_on() -> bool { false }

macro_rules! all { ($op:literal) => { concat!(
    ".arch_extension fp\n.arch_extension simd\n",
    $op, " q0, q1, [{0}]\n", $op, " q2, q3, [{0}, #32]\n", $op, " q4, q5, [{0}, #64]\n", $op, " q6, q7, [{0}, #96]\n",
    $op, " q8, q9, [{0}, #128]\n", $op, " q10, q11, [{0}, #160]\n", $op, " q12, q13, [{0}, #192]\n", $op, " q14, q15, [{0}, #224]\n",
    $op, " q16, q17, [{0}, #256]\n", $op, " q18, q19, [{0}, #288]\n", $op, " q20, q21, [{0}, #320]\n", $op, " q22, q23, [{0}, #352]\n",
    $op, " q24, q25, [{0}, #384]\n", $op, " q26, q27, [{0}, #416]\n", $op, " q28, q29, [{0}, #448]\n", $op, " q30, q31, [{0}, #480]\n") } }

pub fn fxsave(f: &mut Fpu) {
    unsafe { asm!(all!("stp"), "mrs {1}, fpsr", "mrs {2}, fpcr", "str {1:w}, [{0}, #512]", "str {2:w}, [{0}, #516]", in(reg) f.0.as_mut_ptr(), out(reg) _, out(reg) _, options(nostack)); }
}
pub fn fxrstor(f: &Fpu) {
    unsafe { asm!(all!("ldp"), "ldr {1:w}, [{0}, #512]", "ldr {2:w}, [{0}, #516]", "msr fpsr, {1}", "msr fpcr, {2}", in(reg) f.0.as_ptr(), out(reg) _, out(reg) _, options(nostack)); }
}
pub fn sanitize_fpu(f: &mut Fpu) {
    // the bits that exist in both
    let w = |f: &mut Fpu, at: usize, m: u32| { let v = u32::from_le_bytes(f.0[at..at + 4].try_into().unwrap()) & m; f.0[at..at + 4].copy_from_slice(&v.to_le_bytes()); };
    w(f, 512, 0xf800_009f);
    w(f, 516, 0x07ff_9f07);
}
pub fn fxsave_current(f: &mut Fpu) { fxsave(f); }
pub fn fxrstor_current(f: &Fpu) { fxrstor(f); }
pub fn fxrstor_from(f: &Fpu) { fxrstor(f); }
/// (they are on since enable_features)
pub fn sse_on() {}
pub fn for_firmware() {}
pub fn on_cpu() {}
pub fn fpu_init() {}
pub fn fresh_fpu() -> Box<Fpu> { Fpu::zeroed() }
