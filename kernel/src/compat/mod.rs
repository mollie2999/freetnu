//! Code from other kernels, compiled from C (kernel/compat) and the Rust
//! functions it stands on.
pub mod bsd;
mod memory;
// (the simple display driver does not use all of it yet)
#[allow(dead_code)]
pub mod payers;
#[cfg(target_arch = "x86_64")]
pub mod gfx;
#[cfg(target_arch = "x86_64")]
pub mod nvidia;
// (the graphics drivers are for PCs so far)
#[cfg(not(target_arch = "x86_64"))]
mod none;
#[cfg(not(target_arch = "x86_64"))]
pub use none::{gfx, nvidia};
