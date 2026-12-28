//! The root image of the live system: a tar file whose file data is read when
//! a program asks for it.
//!
//! The module the boot loader put in memory is either the tar file itself or,
//! for the big editions, that file packed as a row of small gzip members, each
//! unpacking to 256 KiB (tools/pgzip.py). Members can be unpacked on their own,
//! so nothing is unpacked in advance: a system of 3 GiB starts with the 1 GiB
//! the boot loader read, and the pages of a file come into memory as they are
//! used and leave it again when memory is needed.
//!
//! What was unpacked last stays for a moment (`BUFS`): programs are read a few
//! pages at a time, mostly in a row.
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use miniz_oxide::inflate::core::{decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;
use spin::Mutex;

/// A gzip member whose length is known: where its data starts and ends (its sum
/// and length follow), where what is in it goes, and the sum of that.
pub struct Part { pub data: usize, pub end: usize, pub to: usize, pub len: usize, pub crc: u32 }
impl Part {
    /// Unpack it from `from`. False: it is damaged.
    pub fn unpack(&self, from: &[u8], to: &mut [u8], st: &mut DecompressorOxide) -> bool {
        st.init();
        let (r, _, k) = decompress(st, from, to, 0, TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF);
        r == TINFLStatus::Done && k == self.len && super::reader::crc32(&to[..k]) == self.crc
    }
    /// It was damaged: try once more, then take it from the stick (fs::medium).
    /// What was right goes into the image in memory, for the next time.
    pub fn mend(&mut self, n: usize, raw: &'static [u8], to: &mut [u8], st: &mut DecompressorOxide) -> Result<(), String> {
        if self.unpack(&raw[self.data..self.end], to, st) {
            crate::klog!("\x1b[33minitramfs: part {} of the root image came out right the second time\x1b[0m", n);
            return Ok(());
        }
        let body = self.end - self.data;
        // (what comes from the stick may be bad once and good the next time)
        let mut tries = 0;
        let good = loop {
            let r = super::medium::again(raw, self.data, self.end + 8);
            if let Ok(good) = &r {
                self.crc = u32::from_le_bytes([good[body], good[body + 1], good[body + 2], good[body + 3]]);
                if self.unpack(&good[..body], to, st) { break r?; }
            }
            tries += 1;
            if tries == 4 { r?; return Err(String::from("on the stick it is damaged too")); }
        };
        let at = raw[self.data..].as_ptr() as *mut u8;
        for (i, b) in good.iter().enumerate() { unsafe { at.add(i).write_volatile(*b); } }
        let lost = good.iter().enumerate().filter(|(i, b)| unsafe { at.add(*i).read_volatile() } != **b).count();
        if lost != 0 { crate::klog!("\x1b[31minitramfs: {} bytes at {:#x} do not keep what is written there: the memory of this computer is faulty\x1b[0m", lost, (at as u64).wrapping_sub(crate::mm::hhdm())); }
        Ok(())
    }
}

/// An unpacked member.
struct Buf { part: usize, used: u64, data: Vec<u8> }

struct Image {
    /// the module as the boot loader left it
    raw: &'static [u8],
    /// none: `raw` is the tar file
    parts: Vec<Part>,
    size: u64,
    bufs: Vec<Buf>,
    clock: u64,
    state: Box<DecompressorOxide>,
}

static IMAGE: Mutex<Option<Image>> = Mutex::new(None);
/// members unpacked since the start, and how often one was still there
static UNPACKED: AtomicU64 = AtomicU64::new(0);
static KEPT: AtomicU64 = AtomicU64::new(0);

/// Memory for unpacked members: a 64th of it, between 2 and 64 MiB.
fn most(part: usize) -> usize {
    let ram = crate::mm::pmm::stats().0 as usize * 4096;
    ((ram / 64).clamp(2 << 20, 64 << 20) / part.max(1)).max(2)
}

/// The live system reads its files from `raw` from now on.
pub fn set(raw: &'static [u8], parts: Vec<Part>, size: u64) {
    *IMAGE.lock() = Some(Image { raw, parts, size, bufs: Vec::new(), clock: 0, state: Box::new(DecompressorOxide::new()) });
}

/// Length of the tar file; 0 without one.
pub fn size() -> u64 { IMAGE.lock().as_ref().map_or(0, |i| i.size) }

impl Image {
    fn unpack(&mut self, n: usize, to: &mut [u8]) -> bool {
        let p = &mut self.parts[n];
        UNPACKED.fetch_add(1, Ordering::Relaxed);
        if p.unpack(&self.raw[p.data..p.end], to, &mut self.state) { return true; }
        match p.mend(n, self.raw, to, &mut self.state) {
            Ok(()) => true,
            Err(e) => { crate::klog!("\x1b[31minitramfs: part {} of the root image is damaged: {}\x1b[0m", n, e); false }
        }
    }

    /// The unpacked member `n`: its place in `bufs`.
    fn part(&mut self, n: usize) -> Option<usize> {
        self.clock += 1;
        if let Some(i) = self.bufs.iter().position(|b| b.part == n) {
            KEPT.fetch_add(1, Ordering::Relaxed);
            self.bufs[i].used = self.clock;
            return Some(i);
        }
        let len = self.parts[n].len;
        let mut data = Vec::new();
        // a new buffer while there is room, else the one not used for longest
        let room = self.bufs.is_empty() || self.bufs.len() < most(len) && !crate::mm::pmm::short();
        if !room || data.try_reserve_exact(len).is_err() {
            let i = (0..self.bufs.len()).min_by_key(|i| self.bufs[*i].used)?;
            data = self.bufs.swap_remove(i).data;
            if data.capacity() < len { data = Vec::new(); data.try_reserve_exact(len).ok()?; }
        }
        data.resize(len, 0);
        if !self.unpack(n, &mut data) { return None; }
        self.bufs.push(Buf { part: n, used: self.clock, data });
        Some(self.bufs.len() - 1)
    }
}

/// Read the tar file at `off`. False: past its end, or it cannot be read.
pub fn read(off: u64, out: &mut [u8]) -> bool {
    let mut g = IMAGE.lock();
    let Some(im) = g.as_mut() else { return false };
    if off.checked_add(out.len() as u64).is_none_or(|e| e > im.size) { return false; }
    if im.parts.is_empty() { out.copy_from_slice(&im.raw[off as usize..off as usize + out.len()]); return true; }
    let mut done = 0;
    while done < out.len() {
        let at = off as usize + done;
        let n = im.parts.partition_point(|p| p.to + p.len <= at);
        let (to, len) = (im.parts[n].to, im.parts[n].len);
        let k = (to + len - at).min(out.len() - done);
        if k == len && !im.bufs.iter().any(|b| b.part == n) {
            // all of it is wanted: no need to keep it here
            if !im.unpack(n, &mut out[done..done + k]) { return false; }
        } else {
            let Some(i) = im.part(n) else { return false };
            out[done..done + k].copy_from_slice(&im.bufs[i].data[at - to..at - to + k]);
        }
        done += k;
    }
    true
}

/// Memory is short: forget what was unpacked. Returns the bytes freed.
pub fn shrink() -> usize {
    // (this also runs from inside a read)
    let Some(mut g) = IMAGE.try_lock() else { return 0 };
    let Some(im) = g.as_mut() else { return 0 };
    // one stays: without any memory at all the next page must still come in
    im.bufs.sort_by_key(|b| b.used);
    let n = im.bufs.len().saturating_sub(1);
    im.bufs.drain(..n).map(|b| b.data.capacity()).sum()
}

/// /proc/bootimage: how the image is packed and used.
pub fn status() -> alloc::string::String {
    let g = IMAGE.lock();
    let Some(im) = g.as_ref() else { return alloc::string::String::from("no root image\n") };
    alloc::format!("size {} KiB\nin memory {} KiB\nparts {}\nunpacked now {}\nunpacked {}\nstill there {}\n{}", im.size / 1024, im.raw.len() / 1024,
        im.parts.len(), im.bufs.len(), UNPACKED.load(Ordering::Relaxed), KEPT.load(Ordering::Relaxed), super::medium::status())
}
