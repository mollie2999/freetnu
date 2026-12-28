//! The serial line, used as a mirror of the kernel console: a 16550 UART on
//! COM1, or what the firmware names as its console where there is no such port.
//!
//! A real one needs 90 microseconds for a character: a line of text 7 ms, and the
//! messages of a start several seconds. So they wait in `QUEUE` and go out
//! sixteen at a time whenever the port has room (`pump`). What must not be lost
//! is written at once (`flush`: a stop screen, the end). In a virtual machine a
//! character takes no time, and nothing waits. `serial=queue` and `serial=now`
//! at boot choose.
use crate::arch::cpu::{inb, mmio_read, mmio_write, outb};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

const COM1: u16 = 0x3F8;
static PRESENT: AtomicBool = AtomicBool::new(false);
/// Its registers in memory (0: ports), how far apart they are; an ARM PL011?
static AT: AtomicU64 = AtomicU64::new(0);
static STEP: AtomicU8 = AtomicU8::new(1);
static PL011: AtomicBool = AtomicBool::new(false);

pub fn init() -> bool {
    unsafe {
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x80);
        outb(COM1, 0x01); // 115200 baud
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03);
        outb(COM1 + 2, 0xC7);
        outb(COM1 + 4, 0x1E); // loopback test
        outb(COM1, 0xAE);
        if inb(COM1) != 0xAE { return false; }
        outb(COM1 + 4, 0x0F);
    }
    PRESENT.store(true, Ordering::Relaxed);
    true
}

/// One with its registers at `virt`, which the firmware has set up.
pub fn init_at(virt: u64, pl011: bool, step: u8) {
    AT.store(virt, Ordering::Relaxed);
    STEP.store(step, Ordering::Relaxed);
    PL011.store(pl011, Ordering::Relaxed);
    PRESENT.store(true, Ordering::Release);
}

const ROOM: usize = 65536;
struct Queue { text: [u8; ROOM], from: usize, len: usize }
static QUEUE: spin::Mutex<Queue> = spin::Mutex::new(Queue { text: [0; ROOM], from: 0, len: 0 });
static QUEUED: AtomicBool = AtomicBool::new(false);

/// The clock runs: from now on text may wait.
pub fn begin() {
    let queue = match crate::cmdline_arg("serial") { Some("queue") => true, Some("now") => false, _ => crate::arch::cpu::cpuid(1, 0).ecx & 1 << 31 == 0 };
    if queue && AT.load(Ordering::Relaxed) == 0 { QUEUED.store(true, Ordering::Release); }
}
/// Sixteen characters if the port has room, from the timer of the first processor.
pub fn pump() {
    if !QUEUED.load(Ordering::Acquire) { return; }
    let Some(mut q) = QUEUE.try_lock() else { return };
    let mut rounds = 0;
    while q.len > 0 && rounds < 4 && unsafe { inb(COM1 + 5) } & 0x20 != 0 {
        for _ in 0..q.len.min(16) { let b = q.text[q.from]; q.from = (q.from + 1) % ROOM; q.len -= 1; unsafe { outb(COM1, b); } }
        rounds += 1;
    }
}
/// Everything goes out now, and nothing waits any more.
pub fn flush() {
    if !QUEUED.swap(false, Ordering::AcqRel) { return; }
    // (whoever held it may have been stopped)
    let mut q = match QUEUE.try_lock() { Some(q) => q, None => { unsafe { QUEUE.force_unlock(); } QUEUE.lock() } };
    while q.len > 0 { let b = q.text[q.from]; q.from = (q.from + 1) % ROOM; q.len -= 1; write_byte(b); }
}

pub fn write_byte(b: u8) {
    if !PRESENT.load(Ordering::Acquire) { return; }
    if QUEUED.load(Ordering::Acquire) {
        if let Some(mut q) = QUEUE.try_lock() {
            if q.len < ROOM { let at = (q.from + q.len) % ROOM; q.text[at] = b; q.len += 1; return; }
            // full: as fast as the port is
            let at = q.from; let old = core::mem::replace(&mut q.text[at], b); q.from = (at + 1) % ROOM;
            return put(old);
        }
    }
    put(b);
}
/// How often in a row there was no room for a character. After fifty
/// nobody waits any more, until there is room again: the other end of a virtual
/// machine's line may be open and not read, and every line of text took seconds.
static STUCK: AtomicU8 = AtomicU8::new(0);
/// Waits until the port has room. (false: it has none, the character is lost)
fn room(ready: impl Fn() -> bool) -> bool {
    let most = if STUCK.load(Ordering::Relaxed) < 50 { 100_000 } else { 1 };
    for _ in 0..most { if ready() { if STUCK.load(Ordering::Relaxed) != 0 { STUCK.store(0, Ordering::Relaxed); } return true; } }
    if most > 1 { STUCK.fetch_add(1, Ordering::Relaxed); }
    false
}
fn put(b: u8) {
    let (at, step) = (AT.load(Ordering::Relaxed), STEP.load(Ordering::Relaxed) as u64);
    unsafe {
        if at == 0 { if room(|| inb(COM1 + 5) & 0x20 != 0) { outb(COM1, b); } return; }
        let (data, state, bit, busy) = if PL011.load(Ordering::Relaxed) { (at, at + 0x18, 0x20, true) } else { (at, at + 5 * step, 0x20, false) };
        let get = || if step == 4 { mmio_read(state as *const u32) } else { mmio_read(state as *const u8) as u32 };
        if !room(|| (get() & bit != 0) != busy) { return; }
        if step == 4 { mmio_write(data as *mut u32, b as u32) } else { mmio_write(data as *mut u8, b) }
    }
}

pub fn write_str(s: &str) {
    for b in s.bytes() {
        if b == b'\n' { write_byte(b'\r'); }
        write_byte(b);
    }
}

/// What somebody typed at the other end.
pub fn read_byte() -> Option<u8> {
    if !PRESENT.load(Ordering::Acquire) { return None; }
    let (at, step) = (AT.load(Ordering::Relaxed), STEP.load(Ordering::Relaxed) as u64);
    unsafe {
        if at == 0 { return (inb(COM1 + 5) & 1 != 0).then(|| inb(COM1)); }
        let get = |o: u64| if step == 4 { mmio_read((at + o) as *const u32) } else { mmio_read((at + o) as *const u8) as u32 };
        let some = if PL011.load(Ordering::Relaxed) { get(0x18) & 0x10 == 0 } else { get(5 * step) & 1 != 0 };
        some.then(|| get(0) as u8)
    }
}

pub fn present() -> bool { PRESENT.load(Ordering::Relaxed) }
