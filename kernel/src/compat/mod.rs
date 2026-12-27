//! Code from other kernels, compiled from C (kernel/compat) and the Rust
//! functions it stands on.
#[cfg(target_arch = "x86_64")]
pub mod bsd;
#[cfg(target_arch = "x86_64")]
pub mod gfx;
#[cfg(target_arch = "x86_64")]
pub mod nvidia;
// (the C code is built for PCs only so far)
#[cfg(not(target_arch = "x86_64"))]
mod none;
#[cfg(not(target_arch = "x86_64"))]
pub use none::{bsd, gfx, nvidia};
