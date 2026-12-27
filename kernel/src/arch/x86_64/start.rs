//! What the loader says of the other processors, and their first steps
//! (arch/smp.rs has the rest).
use core::arch::global_asm;
use core::sync::atomic::AtomicU64;

#[repr(C)]
pub struct MpInfo { processor_id: u32, lapic_id: u32, _reserved: u64, pub goto_address: AtomicU64, pub extra_argument: u64 }
impl MpInfo { pub fn name(&self) -> u32 { self.lapic_id } }

#[repr(C)]
pub struct MpResponse { revision: u64, flags: u32, bsp_lapic_id: u32, pub cpu_count: u64, pub cpus: *const *mut MpInfo }
impl MpResponse { pub fn first(&self) -> u32 { self.bsp_lapic_id } }

global_asm!(
    ".section .text",
    ".global ap_trampoline",
    "ap_trampoline:",
    "cli",
    "mov rsp, [rdi + 24]", // extra_argument: our stack for this CPU
    "xor rbp, rbp",
    "call ap_main",
    "2: hlt",
    "jmp 2b",
    ".global ap_helper",
    "ap_helper:",
    "cli",
    "mov rsp, [rdi + 24]",
    "xor rbp, rbp",
    "call ap_help",
    "ud2",
    ".global ap_rest",
    "ap_rest:",
    "cli",
    "lock inc dword ptr [rip + AP_RESTS]",
    "3: hlt",
    "jmp 3b",
);
extern "C" { pub fn ap_trampoline(); pub fn ap_helper(); pub fn ap_rest(); }
