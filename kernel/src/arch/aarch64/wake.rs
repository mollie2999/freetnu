//! Suspend to RAM: not yet (it takes PSCI's SYSTEM_SUSPEND).
pub fn reserve(base: u64, len: u64) -> (u64, u64) { (base, len) }
pub fn page() -> u64 { 0 }
pub fn prepare(_: u64, _: u64, _: u64) -> bool { false }
pub struct Mtrr;
pub fn mtrr_read() -> Mtrr { Mtrr }
pub fn mtrr_restore(_: &Mtrr) -> bool { true }
pub fn sleep(_: fn(u64)) -> bool { false }
