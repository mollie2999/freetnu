//! Disks behind the controllers whose drivers are OpenBSD's: RAID and SAS
//! adapters, VMware's paravirtual SCSI, UFS, Realtek's card readers
//! (compat/bsd/freetnu/sd.c). One command at a time, polled.
use super::{ident, register_as, remove_disk, Disk, Naming};
use crate::mm::{phys_to_virt, pmm};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

extern "C" {
    fn freetnu_sd_rw(sc: *mut c_void, write: c_int, lba: u64, count: u32, buf: *mut u8) -> c_int;
    fn freetnu_sd_flush(sc: *mut c_void) -> c_int;
    fn freetnu_sd_info(sc: *mut c_void, what: c_int, buf: *mut c_char, len: usize) -> u64;
}

/// Found before the block layer was up; and those registered: their number, and whether they are gone.
static EARLY: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static KNOWN: Mutex<Vec<(usize, usize, Arc<AtomicBool>)>> = Mutex::new(Vec::new());
static UP: AtomicBool = AtomicBool::new(false);
/// The data on their way, for all of these disks (in one piece, where every controller reaches it).
static BUFFER: Mutex<u64> = Mutex::new(0);
const XFER: usize = 64 * 1024;

struct ScsiDisk { sc: usize, card: bool, gone: Arc<AtomicBool>, sectors: u64, ss: usize, max: usize, ro: bool, model: String, serial: String }

fn number(sc: usize, what: c_int) -> u64 { unsafe { freetnu_sd_info(sc as *mut c_void, what, core::ptr::null_mut(), 0) } }
fn text(sc: usize, what: c_int) -> String {
    let mut b = [0u8; 128];
    unsafe { freetnu_sd_info(sc as *mut c_void, what, b.as_mut_ptr() as *mut c_char, b.len()); }
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from(String::from_utf8_lossy(&b[..n]).trim())
}

/// Memory cards are asked by OpenBSD's drivers as if they were SCSI disks.
fn is_card(sc: usize) -> bool { text(sc, 6).starts_with("sdmmc") }

fn add(sc: usize, gone: Arc<AtomicBool>) -> usize {
    let card = is_card(sc);
    let model = alloc::format!("{} ({})", text(sc, 4), text(sc, 6));
    let n = register_as(Box::new(ScsiDisk { sc, card, gone: gone.clone(), sectors: number(sc, 0), ss: number(sc, 1) as usize, max: (number(sc, 2) as usize).min(XFER), ro: number(sc, 3) != 0, model, serial: ident(text(sc, 5).chars()) }), if card { Naming::Mmc } else { Naming::Sd });
    let n = super::BLKS.lock()[n].disk;
    let mut k = KNOWN.lock();
    match k.iter_mut().find(|x| Arc::ptr_eq(&x.2, &gone)) { Some(x) => x.1 = n, None => k.push((sc, n, gone)) }
    n
}

/// The block layer is ready: those found until now.
pub fn probe() {
    UP.store(true, Ordering::Release);
    if EARLY.lock().is_empty() { return; }
    for sc in core::mem::take(&mut *EARLY.lock()) { add(sc, Arc::new(AtomicBool::new(false))); }
}

#[no_mangle]
pub extern "C" fn freetnu_disk_add(sc: *mut c_void) {
    if !UP.load(Ordering::Acquire) { EARLY.lock().push(sc as usize); return; }
    let sc = sc as usize;
    let gone = Arc::new(AtomicBool::new(false));
    if !is_card(sc) {
        let n = add(sc, gone);
        crate::guard::run("partitions", || super::scan_partitions(n));
        return;
    }
    // whoever has found the card keeps the reader locked until it is done with it: read it after that
    KNOWN.lock().push((sc, usize::MAX, gone.clone()));
    crate::kthread::spawn("sdcard", move || {
        static C: u8 = 0;
        crate::kthread::ksleep(&C as *const u8 as usize, 100, false);
        if gone.load(Ordering::Acquire) { return; }
        crate::guard::run("SD card", || {
            let n = add(sc, gone.clone());
            super::scan_partitions(n);
            if gone.load(Ordering::Acquire) { remove_disk(n); return; }
            if crate::cmdline_arg("noautomount").is_none() { for b in super::volumes_of(n) { crate::fs::volume::automount(b); } }
        });
    });
}

/// (its memory is freed afterwards: nobody may ask it for anything any more)
#[no_mangle]
pub extern "C" fn freetnu_disk_remove(sc: *mut c_void) {
    EARLY.lock().retain(|&x| x != sc as usize);
    let k = { let mut k = KNOWN.lock(); k.iter().position(|x| x.0 == sc as usize).map(|i| k.swap_remove(i)) };
    let Some((_, n, gone)) = k else { return };
    gone.store(true, Ordering::Release);
    if n == usize::MAX { return; }
    crate::fs::volume::device_gone(&super::blocks_of(n));
    remove_disk(n);
}

impl ScsiDisk {
    fn there(&self) -> bool { !self.gone.load(Ordering::Acquire) }
    fn go(&mut self, lba: u64, bytes: usize, out: Option<&[u8]>, into: Option<&mut [u8]>) -> bool {
        let n = bytes / self.ss;
        if n == 0 || bytes > XFER || lba + n as u64 > self.sectors || !self.there() { return false; }
        let mut at = BUFFER.lock();
        if *at == 0 { *at = pmm::low_alloc(XFER / 4096, 1).unwrap_or(0); }
        if *at == 0 { return false; }
        let b = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(*at), bytes) };
        if let Some(o) = out { b.copy_from_slice(o); }
        let ok = unsafe { freetnu_sd_rw(self.sc as *mut c_void, out.is_some() as c_int, lba, n as u32, b.as_mut_ptr()) == 0 };
        if let (true, Some(i)) = (ok, into) { i.copy_from_slice(b); }
        ok
    }
}

impl Disk for ScsiDisk {
    fn sector_size(&self) -> usize { self.ss }
    fn sectors(&self) -> u64 { self.sectors }
    fn max_xfer(&self) -> usize { self.max }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool { self.go(lba, buf.len(), None, Some(buf)) }
    fn write(&mut self, lba: u64, buf: &[u8]) -> bool { !self.ro && self.go(lba, buf.len(), Some(buf), None) }
    fn flush(&mut self) -> bool { self.there() && unsafe { freetnu_sd_flush(self.sc as *mut c_void) == 0 } }
    /// (sd.c does it, when its controller is told)
    fn suspend(&mut self) {}
    fn read_only(&self) -> bool { self.ro }
    fn model(&self) -> String { self.model.clone() }
    fn serial(&self) -> String { self.serial.clone() }
    fn kind(&self) -> &'static str { if self.card { "SD" } else { "SCSI" } }
}
