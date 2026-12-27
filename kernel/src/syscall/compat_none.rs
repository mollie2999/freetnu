//! Programs for 32-bit x86, where the processor does not run them.
use crate::arch::idt::TrapFrame;
pub fn dispatch(tf: &mut TrapFrame) { tf.set_ret(-38i64 as u64); }
pub(super) fn modify_ldt(_: u64, _: u64, _: u64) -> i64 { -38 }
