//! CD, DVD and Blu-ray drives: SATA (AHCI), IDE, USB and virtual ones, all of
//! which speak the same packets. Discs are read, not written.
//!
//! A disc is /dev/sr0 (sr1, ...) while it is in the drive, and is mounted on
//! /media/LABEL like a USB stick; a thread looks for new ones.
use super::{ident, Disk};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

/// Why a command failed: sense key, code and its qualifier.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sense(pub u8, pub u8, pub u8);
/// The drive does not answer, or it is no longer there.
pub const SILENT: Sense = Sense(0xFE, 0, 0);
pub const GONE: Sense = Sense(0xFF, 0, 0);
/// The answer to REQUEST SENSE.
pub fn sense(b: &[u8]) -> Sense { if b.len() < 14 { SILENT } else { Sense(b[2] & 0xF, b[12], b[13]) } }

/// Whatever takes a packet to the drive.
pub trait Packet: Send {
    /// One command with its answer (at most `limit` bytes): how many came.
    fn packet(&mut self, cdb: &[u8; 12], into: &mut [u8], ms: u64) -> Result<usize, Sense>;
    fn limit(&self) -> usize { 32 * 1024 }
    /// Awake again; `lost`: the controller has forgotten everything.
    fn resume(&mut self, _lost: bool) {}
    /// "SATA", "IDE", "USB"
    fn bus(&self) -> &'static str;
}
type Link = Arc<Mutex<Box<dyn Packet>>>;

struct Drive { link: Link, model: String, serial: String, /** the disc that is in it, as a disk; None: none, or one that is no good */ disk: Option<(usize, Arc<AtomicBool>)>, looked: bool, gone: bool }
static DRIVES: Mutex<Vec<Drive>> = Mutex::new(Vec::new());

const SEC: usize = 2048;

fn cdb(b: &[u8]) -> [u8; 12] { let mut c = [0u8; 12]; c[..b.len()].copy_from_slice(b); c }

/// A drive was found.
pub fn add(mut link: Box<dyn Packet>) {
    let mut b = [0u8; 36];
    let mut model = String::from("CD/DVD drive");
    // (the first command after a reset may be answered with "there was a reset")
    for _ in 0..3 {
        if link.packet(&cdb(&[0x12, 0, 0, 0, 36]), &mut b, 3000).is_ok() {
            model = alloc::format!("{} {}", ident(b[8..16].iter().map(|c| *c as char)), ident(b[16..32].iter().map(|c| *c as char)));
            model = String::from(model.trim());
            break;
        }
    }
    // unit serial number
    let mut b = [0u8; 64];
    let serial = match link.packet(&cdb(&[0x12, 1, 0x80, 0, 64]), &mut b, 3000) { Ok(n) if n > 4 && b[1] == 0x80 => ident(b[4..(4 + b[3] as usize).min(n)].iter().take_while(|c| **c != 0).map(|c| *c as char)), _ => String::new() };
    crate::klog!("cd: {} ({})", model, link.bus());
    DRIVES.lock().push(Drive { link: Arc::new(Mutex::new(link)), model, serial, disk: None, looked: false, gone: false });
    if UP.load(Ordering::Relaxed) { watch(); crate::kthread::kwakeup(&DRIVES as *const _ as usize); }
}

/// Is a disc in the drive that can be read? None: it is being looked at.
fn ready(l: &mut dyn Packet) -> Option<Result<(), Sense>> {
    match l.packet(&cdb(&[0]), &mut [], 5000) {
        Ok(_) => Some(Ok(())),
        // "not ready to ready change", a reset: ask again; "becoming ready"
        Err(Sense(6, ..)) | Err(Sense(2, 4, 1 | 7 | 8)) => None,
        Err(e) => Some(Err(e)),
    }
}

/// The disc: sectors, and the first one of its last session. Err: why it is no disk.
fn disc(l: &mut dyn Packet) -> Result<(u64, u64), &'static str> {
    // the table of contents: is there a track with data?
    let mut t = [0u8; 804];
    if let Ok(n) = l.packet(&cdb(&[0x43, 0, 0, 0, 0, 0, 0, 3, 36]), &mut t, 10_000) {
        let n = n.min(2 + u16::from_be_bytes([t[0], t[1]]) as usize).min(t.len());
        if n >= 12 && t[4..n].chunks_exact(8).filter(|e| e[2] != 0xAA).all(|e| e[1] & 4 == 0) { return Err("a music CD, which has no files"); }
    }
    let mut c = [0u8; 8];
    if l.packet(&cdb(&[0x25]), &mut c, 10_000) != Ok(8) { return Err("it cannot be read"); }
    let (last, ss) = (u32::from_be_bytes([c[0], c[1], c[2], c[3]]) as u64, u32::from_be_bytes([c[4], c[5], c[6], c[7]]));
    // (some say 2352, or nothing: a data sector has 2048 all the same)
    if last < 16 || last == 0xFFFF_FFFF || (ss as usize != SEC && ss != 2352 && ss != 0) { return Err("an empty disc"); }
    // the last session
    let mut s = [0u8; 12];
    let first = match l.packet(&cdb(&[0x43, 0, 1, 0, 0, 0, 0, 0, 12]), &mut s, 10_000) { Ok(12) if s[2] != s[3] => u32::from_be_bytes([s[8], s[9], s[10], s[11]]) as u64, _ => 0 };
    Ok((last + 1, if first < last { first } else { 0 }))
}

/// First sectors of the last session, of the discs that have more than one.
static SESSIONS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
/// Where the file system of block device `b` begins to be looked for.
pub fn session(b: usize) -> u64 { let Some(i) = super::info(b) else { return 0 }; SESSIONS.lock().iter().find(|s| s.0 == i.disk).map_or(0, |s| s.1) }

struct Disc { link: Link, sectors: u64, model: String, serial: String, out: Arc<AtomicBool>, limit: usize }

impl Disc {
    fn go(l: &mut dyn Packet, lba: u64, buf: &mut [u8]) -> Result<(), Sense> {
        let (n, a) = ((buf.len() / SEC) as u16, (lba as u32).to_be_bytes());
        let k = l.packet(&cdb(&[0x28, 0, a[0], a[1], a[2], a[3], 0, (n >> 8) as u8, n as u8]), buf, 20_000)?;
        if k == buf.len() { Ok(()) } else { Err(SILENT) }
    }
}

impl Disk for Disc {
    fn sector_size(&self) -> usize { SEC }
    fn sectors(&self) -> u64 { self.sectors }
    fn max_xfer(&self) -> usize { self.limit }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool {
        if buf.is_empty() || buf.len() % SEC != 0 || lba + (buf.len() / SEC) as u64 > self.sectors { return false; }
        let mut l = self.link.lock();
        let mut why = GONE;
        for k in 0..4 {
            if self.out.load(Ordering::Acquire) { return false; }
            match Disc::go(&mut **l, lba, buf) {
                Ok(()) => return true,
                // another disc, or none: this one is gone
                Err(Sense(2, 0x3A, _)) | Err(Sense(6, 0x28, _)) | Err(GONE) => { self.out.store(true, Ordering::Release); return false; }
                Err(e) => why = e,
            }
            // (the motor starts again; dust: another try helps)
            if matches!(why, Sense(2, 4, _)) { crate::drivers::net::spin_ms(300 * k + 100); }
        }
        drop(l);
        // one bad sector does not take its neighbours with it
        if buf.len() > SEC { return (0..buf.len() / SEC).all(|i| self.read(lba + i as u64, &mut buf[i * SEC..(i + 1) * SEC])); }
        crate::klog!("cd: {}: sector {} cannot be read ({:x}/{:02x}/{:02x})", self.model, lba, why.0, why.1, why.2);
        false
    }
    fn write(&mut self, _: u64, _: &[u8]) -> bool { false }
    fn suspend(&mut self) {}
    // (`resume` below does it, for empty drives too)
    fn resume(&mut self, _lost: bool) {}
    fn read_only(&self) -> bool { true }
    fn model(&self) -> String { self.model.clone() }
    fn serial(&self) -> String { self.serial.clone() }
    fn kind(&self) -> &'static str { "CD" }
}

/// Look at every drive once. `mount`: a new disc is mounted.
fn look(mount: bool) {
    for i in 0.. {
        let Some((link, model, serial, disk, looked, gone)) = DRIVES.lock().get(i).map(|d| (d.link.clone(), d.model.clone(), d.serial.clone(), d.disk.clone(), d.looked, d.gone)) else { break };
        if gone { continue; }
        // (somebody is reading: there is a disc)
        let Some(mut l) = link.try_lock() else { continue };
        let now = ready(&mut **l);
        let changed = disk.as_ref().is_some_and(|d| d.1.load(Ordering::Acquire));
        let there = match now {
            None if disk.is_none() => continue,
            // a drive that has been reset, or was given another disc: a unit attention tells
            None => { drop(l); if !same(&link, disk.as_ref().map(|d| d.0)) { away(i); } continue; }
            Some(Ok(())) => true,
            Some(Err(GONE)) => { drop(l); away(i); if let Some(d) = DRIVES.lock().get_mut(i) { d.gone = true; } crate::klog!("cd: {} is gone", model); continue; }
            // "no medium", "the tray is open"
            Some(Err(Sense(2, ..))) => false,
            Some(Err(_)) => !changed && disk.is_some(),
        };
        if changed || (!there && disk.is_some()) { drop(l); away(i); continue; }
        if !there { if let Some(d) = DRIVES.lock().get_mut(i) { d.looked = false; } continue; }
        if disk.is_some() || looked { continue; }
        if let Some(d) = DRIVES.lock().get_mut(i) { d.looked = true; }
        let (sectors, first) = match disc(&mut **l) { Ok(x) => x, Err(why) => { crate::klog!("cd: {}: {}", model, why); continue; } };
        let limit = l.limit();
        drop(l);
        let out = Arc::new(AtomicBool::new(false));
        let b = super::register_as(Box::new(Disc { link: link.clone(), sectors, model, serial, out: out.clone(), limit }), super::Naming::Sr);
        let Some(n) = super::info(b).map(|i| i.disk) else { continue };
        { let mut s = SESSIONS.lock(); s.retain(|x| x.0 != n); if first != 0 { s.push((n, first)); } }
        if let Some(d) = DRIVES.lock().get_mut(i) { d.disk = Some((n, out)); }
        if mount && crate::cmdline_arg("noautomount").is_none() { crate::fs::volume::automount(b); }
    }
}

/// After "something has changed": is it still the disc that was there?
fn same(link: &Link, disk: Option<usize>) -> bool {
    let Some(d) = disk else { return true };
    let mut l = link.lock();
    for _ in 0..50 {
        match ready(&mut **l) { None => crate::drivers::net::spin_ms(20), Some(Ok(())) => return disc(&mut **l).is_ok_and(|x| x.0 == super::disk(d).sectors), Some(Err(_)) => return false }
    }
    false
}

/// The disc was taken out.
fn away(i: usize) {
    let Some((n, out)) = DRIVES.lock().get_mut(i).and_then(|d| { d.looked = false; d.disk.take() }) else { return };
    out.store(true, Ordering::Release);
    crate::fs::volume::device_gone(&super::blocks_of(n));
    super::remove_disk(n);
}

/// While the system starts: discs that are in the drives. They take seconds
/// to be read for the first time, so nobody waits for one here.
pub fn probe() { look(false); }

/// The system is up. (No thread before there is a drive.)
static UP: AtomicBool = AtomicBool::new(false);
static WATCHED: AtomicBool = AtomicBool::new(false);
pub fn watch() {
    UP.store(true, Ordering::Relaxed);
    if DRIVES.lock().is_empty() || WATCHED.swap(true, Ordering::Relaxed) { return; }
    crate::kthread::spawn("cd", || {
        // (those that were there at the start are mounted now)
        if crate::cmdline_arg("noautomount").is_none() {
            let l: Vec<usize> = DRIVES.lock().iter().filter_map(|d| d.disk.as_ref().map(|x| x.0)).collect();
            for n in l { for b in super::volumes_of(n) { crate::fs::volume::automount(b); } }
        }
        loop {
            let any = !DRIVES.lock().iter().all(|d| d.gone);
            crate::kthread::ksleep(&DRIVES as *const _ as usize, if any { 2000 } else { 0 }, false);
            crate::guard::run("CD drive", || look(true));
        }
    });
}
pub fn resume(lost: bool) {
    let l: Vec<Link> = DRIVES.lock().iter().filter(|d| !d.gone).map(|d| d.link.clone()).collect();
    for l in l { l.lock().resume(lost); }
}

/// CDROMEJECT, on the drive `b` is in.
pub fn eject(b: usize) -> i64 {
    let Some(i) = super::info(b) else { return -6 };
    let Some((k, link)) = DRIVES.lock().iter().enumerate().find(|(_, d)| d.disk.as_ref().is_some_and(|x| x.0 == i.disk)).map(|(k, d)| (k, d.link.clone())) else { return -25 };
    if super::claimed(b) { return -16; }
    // it may be locked
    let r = { let mut l = link.lock(); let _ = l.packet(&cdb(&[0x1E]), &mut [], 5000); l.packet(&cdb(&[0x1B, 0, 0, 0, 2]), &mut [], 20_000) };
    if r.is_err() { return -5; }
    away(k);
    0
}
