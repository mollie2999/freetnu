//! PCs: x86_64.
pub mod cpu;
pub mod gdt;
pub mod idt;
pub mod lapic;
pub mod pic;
pub mod pit;
pub mod syscall_entry;
pub mod tsc;
pub mod wake;
use super::smp;
