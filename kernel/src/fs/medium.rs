//! The stick or disc this system was started from, read once more.
//!
//! The boot loader reads the root image with the drivers of the firmware, and
//! there are computers on which what arrives in memory is not what is on the
//! stick: every stick is "damaged" there, however often it is written. Our own
//! drivers run by the time the image is unpacked. So whoever finds a part of it
//! damaged (its sum is wrong) looks for the stick, takes the part from there,
//! and says what was different: that tells a bad stick from a bad reading.
use super::volume::{self, Pieces};
use crate::drivers::block;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;

struct Found { dev: usize, on: String, at: Pieces }
/// The path of the file the boot loader read, and where it put it.
static WHAT: Mutex<Option<(String, &'static [u8])>> = Mutex::new(None);
static FOUND: Mutex<Option<Found>> = Mutex::new(None);
/// Devices looked at in vain.
static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The system has started: nobody waits for a stick any more.
static UP: AtomicBool = AtomicBool::new(false);
/// Parts that came from the stick, and what was wrong with the first.
static MENDED: AtomicUsize = AtomicUsize::new(0);
/// Reads of the stick that brought something else the second time.
static ODD: AtomicUsize = AtomicUsize::new(0);
static FIRST: Mutex<String> = Mutex::new(String::new());

pub fn set(path: &str, raw: &'static [u8]) { *WHAT.lock() = Some((String::from(path), raw)); }
pub fn up() { UP.store(true, Ordering::Relaxed); }

fn look() -> Option<Found> {
    let (path, raw) = WHAT.lock().as_ref().map(|w| (w.0.clone(), w.1))?;
    let all: Vec<usize> = { let b = block::BLKS.lock(); (0..b.len()).filter(|i| b[*i].count != 0).collect() };
    for dev in all {
        if SEEN.lock().contains(&dev) { continue; }
        if let Some((on, at)) = volume::find_file(dev, &path, raw.len() as u64) {
            // it is the same file if it says the same in most places
            let same = (0..16).filter(|i| {
                let off = (raw.len() as u64 - 64) / 16 * i;
                let mut b = [0u8; 64];
                volume::read_pieces(dev, &at, off, &mut b) && b[..] == raw[off as usize..off as usize + 64]
            }).count();
            if same >= 8 { return Some(Found { dev, on, at }); }
            crate::klog!("initramfs: {} is another image ({} of 16 samples are the same)", on, same);
        }
        SEEN.lock().push(dev);
    }
    None
}

/// Where the image was found: "sda" or "sda1 (astraOS.iso)".
pub fn name() -> Option<String> {
    if let Some(f) = FOUND.lock().as_ref() { return Some(f.on.clone()); }
    let f = if UP.load(Ordering::Relaxed) { look() } else { crate::drivers::xhci::wait_for(look) }?;
    let n = f.on.clone();
    crate::klog!("initramfs: the image is on {}: what is damaged is read again from there", n);
    *FOUND.lock() = Some(f);
    Some(n)
}

/// Read the file on the stick. (Not every stick answers the first time.)
pub fn read(off: u64, buf: &mut [u8]) -> bool {
    if name().is_none() { return false; }
    let (dev, at) = match FOUND.lock().as_ref() { Some(f) => (f.dev, f.at.clone()), None => return false };
    for t in 0..3 {
        if volume::read_pieces(dev, &at, off, buf) { spoil(buf); return true; }
        crate::klog!("\x1b[33minitramfs: {} bytes at {:#x} of the image could not be read ({} of 3)\x1b[0m", buf.len(), off, t + 1);
        crate::arch::pit::udelay(100_000);
    }
    false
}

/// The same, for bytes that have no sum of their own: only what comes twice
/// in the same way counts. (There are computers whose USB ports lose or spoil
/// something now and then.)
pub fn surely(off: u64, buf: &mut [u8]) -> bool {
    let mut b = alloc::vec![0u8; buf.len()];
    if !read(off, buf) { return false; }
    for _ in 0..6 {
        if !read(off, &mut b) { return false; }
        if b[..] == *buf { return true; }
        if ODD.fetch_add(1, Ordering::Relaxed) < 10 { crate::klog!("\x1b[33minitramfs: {} bytes at {:#x} of the image come in another way each time\x1b[0m", b.len(), off); }
        buf.copy_from_slice(&b);
    }
    false
}

/// The image makes no sense at the byte `at`, neither in memory nor on the
/// stick: whose fault is it?
pub fn compare(raw: &[u8], at: usize) -> String {
    let Some(on) = name() else { return String::from("the image is damaged in memory, and the stick was not found again") };
    let from = (at & !4095).min(raw.len());
    let old = &raw[from..raw.len().min(from + 4096)];
    let place = format!("{} of {} MiB", at >> 20, raw.len() >> 20);
    let (mut a, mut b) = (alloc::vec![0u8; old.len()], alloc::vec![0u8; old.len()]);
    if !read(from as u64, &mut a) || !read(from as u64, &mut b) { return format!("{} cannot be read at {}", on, place); }
    let few = |d: &[u8]| d[(at - from).min(d.len())..].iter().take(6).map(|c| format!("{:02x}", c)).collect::<String>();
    let seen = format!("[{} {}]", few(old), few(&a));
    crate::klog!("initramfs: at {:#x} the memory has {:02x?}, {} has {:02x?}", at, &old[(at - from).min(old.len())..][..16.min(raw.len() - at)], on, &a[(at - from).min(a.len())..][..16.min(raw.len() - at)]);
    if a != b { return format!("{} cannot be read at {}: it says something else each time {}{}", on, place, seen, few(&b)); }
    if a != old { return format!("the image is damaged at {}, in memory and on {} in different ways {}", place, on, seen); }
    let what = if a.iter().all(|c| *c == 0) { ", there are only zeros" } else if a.iter().all(|c| *c == 0xff) { ", nothing was written there" } else { "" };
    format!("the copy on {} is damaged at {}{} {}", on, place, what, seen)
}

/// `raw[from..to]` as it is on the stick; Err: why there is nothing better
/// than what is in memory.
pub fn again(raw: &[u8], from: usize, to: usize) -> Result<Vec<u8>, String> {
    let mut b = Vec::new();
    if b.try_reserve_exact(to - from).is_err() { return Err(String::from("no memory to read it again")); }
    b.resize(to - from, 0);
    let Some(on) = name() else { return Err(String::from("the stick was not found again")) };
    if !read(from as u64, &mut b) { return Err(format!("{} cannot be read there", on)); }
    let old = &raw[from..to];
    let n = old.iter().zip(&b).filter(|(x, y)| x != y).count();
    if n == 0 { return Err(format!("the same is on {} itself", on)); }
    let i = old.iter().zip(&b).position(|(x, y)| x != y).unwrap_or(0);
    let k = (i + 8).min(b.len());
    let at = (old.as_ptr() as u64 + i as u64).wrapping_sub(crate::mm::hhdm());
    let what = format!("{} of {} bytes were wrong from {:#x} on (byte {:#x} of the image): {:02x?} instead of {:02x?}", n, b.len(), at, from + i, &old[i..k], &b[i..k]);
    if MENDED.fetch_add(1, Ordering::Relaxed) == 0 { *FIRST.lock() = what.clone(); }
    crate::klog!("\x1b[33minitramfs: the firmware read {} badly: {}\x1b[0m", on, what);
    Ok(b)
}

/// For /proc/bootimage.
pub fn status() -> String {
    let odd = match ODD.load(Ordering::Relaxed) { 0 => String::new(), n => format!("unsteady reads {}\n", n) };
    match MENDED.load(Ordering::Relaxed) { 0 => odd, n => format!("read again {}\nfirst {}\n{}", n, FIRST.lock(), odd) }
}

/// For tests (hurtimage=N:K): every Kth read of the stick brings something else.
fn spoil(buf: &mut [u8]) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let Some(k) = crate::cmdline_arg("hurtimage").and_then(|n| n.split_once(':')).and_then(|k| k.1.parse::<usize>().ok()) else { return };
    if k != 0 && N.fetch_add(1, Ordering::Relaxed) % k == k - 1 { let i = buf.len() / 3; buf[i..].iter_mut().take(32).for_each(|b| *b ^= 0xa5); }
}

/// For tests (boot option hurtimage=N): spoil N places of the image, as such a firmware does.
pub fn hurt(raw: &'static [u8]) {
    let Some(n) = crate::cmdline_arg("hurtimage") else { return };
    let n = n.split(':').next().unwrap_or("");
    let mut places: Vec<usize> = Vec::new();
    if n == "head" { places.extend([0, raw.len() / 3]); } else { let n = n.parse::<usize>().unwrap_or(0); places.extend((0..n).map(|i| raw.len() / (n + 1) * (i + 1))); places.push(raw.len() - 6_000); }
    for p in &places { for i in 0..512.min(raw.len() - p) { unsafe { core::ptr::write_volatile(raw.as_ptr().add(p + i) as *mut u8, 0x5a); } } }
    crate::klog!("initramfs: TEST: spoiled at {:x?}", places);
}
