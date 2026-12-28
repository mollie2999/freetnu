//! How long a processor may take to come back from its rest.
//!
//! The deeper a processor sleeps, the longer it needs to wake up: for the last
//! steps up to a millisecond. Nobody notices while the machine lies idle, but
//! it adds to every picture and every key while somebody uses it. So the last
//! ones wait until there was no input and no new picture for a moment, and a
//! program can ask for less: whoever holds /dev/cpu_dma_latency open says with
//! a number of microseconds what it can bear (sound servers, measuring tools);
//! the smallest one counts, until the file is closed.
use crate::arch::{pit, smp};
use crate::fs::devfile::{self, DevFile};
use crate::syscall::*;
use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering::Relaxed};
use spin::Mutex;

/// While somebody uses the machine (µs), and for how long after that (ms).
const IN_USE: i32 = 150;
const AFTER: u64 = 100;
/// "Whatever you like" (Linux's PM_QOS_CPU_LATENCY_DEFAULT_VALUE).
const ANY: i32 = 2_000_000_000;

static USED: AtomicU64 = AtomicU64::new(0);
/// Input came, or a picture was shown.
pub fn used() { USED.store(pit::uptime_ms().max(1), Relaxed); }

/// The least of what the open files say.
static ASKED: AtomicI32 = AtomicI32::new(ANY);
static FILES: Mutex<Vec<Arc<AtomicI32>>> = Mutex::new(Vec::new());
fn count() { ASKED.store(FILES.lock().iter().map(|f| f.load(Relaxed)).min().unwrap_or(ANY), Relaxed); }

/// The most that waking up may take now, in µs.
pub fn limit() -> i32 {
    let used = USED.load(Relaxed);
    let asked = ASKED.load(Relaxed);
    if used != 0 && pit::uptime_ms() < used + AFTER { asked.min(IN_USE) } else { asked }
}

struct Wish(Arc<AtomicI32>);

pub fn open(flags: u32) -> i64 {
    let w = Arc::new(AtomicI32::new(ANY));
    FILES.lock().push(w.clone());
    // (if there is no number left for it, it is dropped again)
    devfile::install(Arc::new(Wish(w)), flags)
}
impl Drop for Wish {
    fn drop(&mut self) { FILES.lock().retain(|f| !Arc::ptr_eq(f, &self.0)); count(); }
}
impl DevFile for Wish {
    fn label(&self) -> String { String::from("/dev/cpu_dma_latency") }
    /// What counts for all.
    fn read(&self, buf: &mut [u8]) -> i64 {
        let b = ASKED.load(Relaxed).to_le_bytes();
        let n = buf.len().min(4);
        buf[..n].copy_from_slice(&b[..n]);
        n as i64
    }
    /// Four bytes, or the number in hexadecimal digits.
    fn write(&self, d: &[u8]) -> i64 {
        let us = if let Ok(b) = <[u8; 4]>::try_from(d) { i32::from_le_bytes(b) } else {
            let s = core::str::from_utf8(d).unwrap_or("").trim_matches(|c: char| c.is_whitespace() || c == '\0');
            match i32::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16) { Ok(n) => n, Err(_) => return EINVAL }
        };
        let before = ASKED.load(Relaxed);
        self.0.store(if us < 0 { ANY } else { us }, Relaxed);
        count();
        // (those that sleep too deeply already choose again)
        if ASKED.load(Relaxed) < before { for i in (0..smp::count()).filter(|i| *i != smp::id()) { smp::call(i); } }
        d.len() as i64
    }
}
