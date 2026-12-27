//! The system counter is one for all processors: nothing to compare.
pub fn now() -> u64 { super::cpu::rdtsc() }
pub fn init() {}
pub fn answer() {}
pub fn align(_: usize) {}
pub fn test_apart() -> bool { false }
pub fn plain() -> bool { true }
pub fn report(_: usize) { crate::vdso::update(); }
pub fn watch() {}
pub fn tell() {}
