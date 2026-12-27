//! What the kernel needs from the processor and from the board around it.
//!
//! Every architecture has its own directory with modules of the same names.
//! The names are those of the PC, where the kernel grew up: `gdt` is whatever
//! belongs to a program while it runs besides its registers, `idt` the way
//! into the kernel, `lapic` the interrupt controller of a processor, `pic` the
//! old one, `pit` the clock, `tsc` the counter behind it. On ARM most of them
//! are short.
#[cfg(target_arch = "x86_64")]
#[path = "x86_64/mod.rs"]
mod imp;
#[cfg(target_arch = "aarch64")]
#[path = "aarch64/mod.rs"]
mod imp;
pub use imp::*;
pub mod smp;
