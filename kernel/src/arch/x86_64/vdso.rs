//! The functions of the shared library in vdso.rs: the clock.

pub const MACHINE: u32 = 62;
pub const VERSION: &str = "LINUX_2.6";

core::arch::global_asm!(r#"
.pushsection .rodata.vdso, "a"
.balign 64
.globl vdso_code
vdso_code:
# in: ecx = 0 since the start, 1 wall clock, 2 with the time asleep.
# out: rax = ns, or CF set: ask the kernel. Changes rcx rdx r8 r9 r10.
2:  lea r8, [rip + vdso_code - 0x1800]
3:  mov r9, [r8]
    test r9b, 1
    jnz 4f
    cmp qword ptr [r8 + 8], 1
    jne 5f
    lfence
    rdtsc
    shl rdx, 32
    or rax, rdx
    xor edx, edx
    sub rax, [r8 + 16]
    cmovs rax, rdx
    mul qword ptr [r8 + 24]
    shrd rax, rdx, 32
    test ecx, ecx
    jz 6f
    cmp ecx, 2
    je 7f
    mov r10, rax
    cmp qword ptr [r8 + 40], 0
    je 8f
    xor edx, edx
    sub rax, [r8 + 48]
    cmovs rax, rdx
    imul qword ptr [r8 + 40]
    shrd rax, rdx, 40
    add r10, rax
8:  mov rax, [r8 + 32]
    add rax, r10
    jmp 6f
7:  add rax, [r8 + 56]
6:  cmp r9, [r8]
    jne 3b
    clc
    ret
4:  pause
    jmp 3b
5:  stc
    ret

.balign 32
.globl vdso_clock_gettime
vdso_clock_gettime:
    endbr64
    cmp edi, 11
    ja 9f
    mov eax, 0x921          # REALTIME, REALTIME_COARSE, REALTIME_ALARM, TAI
    mov ecx, 1
    bt eax, edi
    jc 1f
    mov eax, 0x52           # MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE
    xor ecx, ecx
    bt eax, edi
    jc 1f
    mov eax, 0x280          # BOOTTIME, BOOTTIME_ALARM
    mov ecx, 2
    bt eax, edi
    jnc 9f
1:  call 2b
    jc 9f
    mov rcx, rax
    shr rax, 9
    movabs rdx, 0x44B82FA09B5A53
    mul rdx
    shr rdx, 11
    imul rax, rdx, 1000000000
    sub rcx, rax
    mov [rsi], rdx
    mov [rsi + 8], rcx
    xor eax, eax
    ret
9:  mov eax, 228
    syscall
    ret

.balign 32
.globl vdso_gettimeofday
vdso_gettimeofday:
    endbr64
    test rsi, rsi
    jnz 9f
    test rdi, rdi
    jz 9f
    mov ecx, 1
    call 2b
    jc 9f
    mov rcx, rax
    shr rax, 9
    movabs rdx, 0x44B82FA09B5A53
    mul rdx
    shr rdx, 11
    imul rax, rdx, 1000000000
    sub rcx, rax
    mov [rdi], rdx
    mov rax, rcx
    movabs rdx, 0x20C49BA5E353F7D
    mul rdx
    shr rdx, 3
    mov [rdi + 8], rdx
    xor eax, eax
    ret
9:  mov eax, 96
    syscall
    ret

.balign 32
.globl vdso_time
vdso_time:
    endbr64
    mov ecx, 1
    call 2b
    jc 9f
    shr rax, 9
    movabs rdx, 0x44B82FA09B5A53
    mul rdx
    shr rdx, 11
    mov rax, rdx
    test rdi, rdi
    jz 1f
    mov [rdi], rax
1:  ret
9:  mov eax, 201
    syscall
    ret
.globl vdso_code_end
vdso_code_end:
.popsection
"#);

extern "C" {
    static vdso_code: u8;
    static vdso_clock_gettime: u8;
    static vdso_gettimeofday: u8;
    static vdso_time: u8;
    static vdso_code_end: u8;
}

fn at(s: *const u8) -> usize { s as usize - (&raw const vdso_code) as usize }
pub fn code() -> &'static [u8] { unsafe { core::slice::from_raw_parts(&raw const vdso_code, at(&raw const vdso_code_end)) } }
pub fn functions() -> [(&'static str, usize); 3] {
    [("__vdso_clock_gettime", at(&raw const vdso_clock_gettime)), ("__vdso_gettimeofday", at(&raw const vdso_gettimeofday)), ("__vdso_time", at(&raw const vdso_time))]
}
