//! The functions of the shared library in vdso.rs: the clock, and the way back
//! from a signal handler.

pub const MACHINE: u32 = 183;
pub const VERSION: &str = "LINUX_2.6.39";

core::arch::global_asm!(r#"
.pushsection .rodata.vdso, "a"
.balign 64
.globl vdso_code
vdso_code:
// in: w2 = 0 since the start, 1 wall clock, 2 with the time asleep.
// out: x3 = ns; or x4 = 1: ask the kernel. Changes x5 x6 x8 to x15.
2:  adr x8, vdso_code
    sub x8, x8, #1, lsl #12
    sub x8, x8, #0x800
3:  ldr x9, [x8]
    tbnz x9, #0, 4f
    dmb ishld
    ldr x10, [x8, #8]
    cmp x10, #1
    b.ne 5f
    isb
    mrs x11, cntvct_el0
    ldp x12, x13, [x8, #16]
    subs x11, x11, x12
    csel x11, x11, xzr, hs
    umulh x14, x11, x13
    mul x15, x11, x13
    extr x3, x14, x15, #32
    cbz w2, 6f
    cmp w2, #2
    b.eq 7f
    ldp x12, x13, [x8, #40]
    cbz x12, 8f
    subs x14, x3, x13
    csel x14, x14, xzr, hs
    smulh x15, x14, x12
    mul x14, x14, x12
    extr x14, x15, x14, #40
    add x3, x3, x14
8:  ldr x12, [x8, #32]
    add x3, x3, x12
    b 6f
7:  ldr x12, [x8, #56]
    add x3, x3, x12
6:  dmb ishld
    ldr x12, [x8]
    cmp x12, x9
    b.ne 3b
    mov x4, #0
    ret
4:  yield
    b 3b
5:  mov x4, #1
    ret

.balign 32
.globl vdso_clock_gettime
vdso_clock_gettime:
    cmp w0, #11
    b.hi 9f
    mov w5, #1
    lsl w5, w5, w0
    mov w6, #0x921          // REALTIME, REALTIME_COARSE, REALTIME_ALARM, TAI
    mov w2, #1
    tst w5, w6
    b.ne 1f
    mov w6, #0x52           // MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE
    mov w2, #0
    tst w5, w6
    b.ne 1f
    mov w6, #0x280          // BOOTTIME, BOOTTIME_ALARM
    mov w2, #2
    tst w5, w6
    b.eq 9f
1:  mov x7, x30
    bl 2b
    mov x30, x7
    cbnz x4, 9f
    movz x5, #0xca00
    movk x5, #0x3b9a, lsl #16
    udiv x6, x3, x5
    msub x3, x6, x5, x3
    stp x6, x3, [x1]
    mov w0, #0
    ret
9:  mov x8, #113
    svc #0
    ret

.balign 32
.globl vdso_gettimeofday
vdso_gettimeofday:
    cbnz x1, 9f
    cbz x0, 9f
    mov w2, #1
    mov x7, x30
    bl 2b
    mov x30, x7
    cbnz x4, 9f
    movz x5, #0xca00
    movk x5, #0x3b9a, lsl #16
    udiv x6, x3, x5
    msub x3, x6, x5, x3
    mov x5, #1000
    udiv x3, x3, x5
    stp x6, x3, [x0]
    mov w0, #0
    ret
9:  mov x8, #169
    svc #0
    ret

// what a handler returns to (debuggers know it by these two instructions)
.balign 32
    nop
.globl vdso_sigreturn
vdso_sigreturn:
    mov x8, #139
    svc #0
.globl vdso_code_end
vdso_code_end:
.popsection
"#);

extern "C" {
    static vdso_code: u8;
    static vdso_clock_gettime: u8;
    static vdso_gettimeofday: u8;
    static vdso_sigreturn: u8;
    static vdso_code_end: u8;
}

fn at(s: *const u8) -> usize { s as usize - (&raw const vdso_code) as usize }
pub fn code() -> &'static [u8] { unsafe { core::slice::from_raw_parts(&raw const vdso_code, at(&raw const vdso_code_end)) } }
pub fn functions() -> [(&'static str, usize); 3] {
    [("__kernel_clock_gettime", at(&raw const vdso_clock_gettime)), ("__kernel_gettimeofday", at(&raw const vdso_gettimeofday)), ("__kernel_rt_sigreturn", sigreturn())]
}
/// Where the way back is in the code.
pub fn sigreturn() -> usize { at(&raw const vdso_sigreturn) }
