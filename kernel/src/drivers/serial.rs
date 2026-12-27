//! The serial line, used as a mirror of the kernel console: a 16550 UART on
//! COM1, or what the firmware names as its console where there is no such port.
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

pub fn write_byte(b: u8) {
    if !PRESENT.load(Ordering::Acquire) { return; }
    let (at, step) = (AT.load(Ordering::Relaxed), STEP.load(Ordering::Relaxed) as u64);
    let mut guard = 0;
    unsafe {
        if at == 0 {
            while inb(COM1 + 5) & 0x20 == 0 && guard < 100_000 { guard += 1; }
            outb(COM1, b);
            return;
        }
        let (data, state, bit, busy) = if PL011.load(Ordering::Relaxed) { (at, at + 0x18, 0x20, true) } else { (at, at + 5 * step, 0x20, false) };
        let get = || if step == 4 { mmio_read(state as *const u32) } else { mmio_read(state as *const u8) as u32 };
        while (get() & bit != 0) == busy && guard < 100_000 { guard += 1; }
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
