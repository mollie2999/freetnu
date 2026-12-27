//! What the loader says of the other processors, and their first steps
//! (arch/smp.rs has the rest).
use core::arch::global_asm;
use core::sync::atomic::AtomicU64;

#[repr(C)]
pub struct MpInfo { processor_id: u32, _reserved1: u32, mpidr: u64, _reserved: u64, pub goto_address: AtomicU64, pub extra_argument: u64 }
fn short(mpidr: u64) -> u32 { (mpidr & 0xff_ffff) as u32 | (mpidr >> 32 & 0xff) as u32 * (1 << 24) }
impl MpInfo { pub fn name(&self) -> u32 { short(self.mpidr) } }

#[repr(C)]
pub struct MpResponse { revision: u64, flags: u64, bsp_mpidr: u64, pub cpu_count: u64, pub cpus: *const *mut MpInfo }
impl MpResponse { pub fn first(&self) -> u32 { short(self.bsp_mpidr) } }

global_asm!(
    ".section .text",
    // The loader leaves us on the stack pointer of programs (SP_EL0): the
    // kernel has its own
    ".global start",
    "start:",
    "msr daifset, #15",
    "mov x9, sp",
    "msr spsel, #1",
    "mov sp, x9",
    "mov x29, xzr", "mov x30, xzr",
    "b kmain",
    ".global ap_trampoline",
    "ap_trampoline:",
    "adrp x10, ap_main", "add x10, x10, :lo12:ap_main",
    "b 1f",
    ".global ap_helper",
    "ap_helper:",
    "adrp x10, ap_help", "add x10, x10, :lo12:ap_help",
    "1:",
    "msr daifset, #15",
    "msr spsel, #1",
    "ldr x9, [x0, #32]", // extra_argument: our stack for this processor
    "mov sp, x9",
    "mov x29, xzr", "mov x30, xzr",
    "br x10",
    ".global ap_rest",
    "ap_rest:",
    "msr daifset, #15",
    "adrp x9, AP_RESTS", "add x9, x9, :lo12:AP_RESTS",
    "2: ldaxr w10, [x9]", "add w10, w10, #1", "stlxr w11, w10, [x9]", "cbnz w11, 2b",
    "3: wfi",
    "b 3b",
);
extern "C" { pub fn ap_trampoline(); pub fn ap_helper(); pub fn ap_rest(); }
