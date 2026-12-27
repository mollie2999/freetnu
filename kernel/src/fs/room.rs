//! Is there room on the disk for what a program writes?
//!
//! Files are written to memory first and to the disk later. A program must
//! hear that the disk is full when it writes, not when nobody listens any
//! more: what is promised here is counted against what is free. The count is
//! kept on the safe side (what is deleted or written over only shows when it
//! is made anew), and made anew when it says that nothing is left.

use alloc::collections::BTreeMap;
use core::sync::atomic::Ordering;
use spin::Mutex;
use super::vfs::{Kind, Node};

/// Its table of files grows out of the free space.
const NTFS: i64 = 0x5346_544e;

struct Room {
    /// size of a block, and how many are neither used nor promised
    bs: u64,
    left: u64,
    /// the same for files; None: they are not counted here
    files: Option<u64>,
    /// blocks that a new file takes for itself
    each: u64,
    /// `persist::GEN` when this was counted
    gen: u64,
}
static ROOMS: Mutex<BTreeMap<u16, Room>> = Mutex::new(BTreeMap::new());

fn count(vol: u16) -> Option<Room> {
    let gen = super::persist::GEN.load(Ordering::Relaxed);
    let (magic, bs, free, inodes, files) = if vol == 0 { super::diskroot::statfs().map(|s| (0, s.bs, s.free, s.inodes, s.free_inodes))? } else { super::volume::statfs(vol).map(|s| (s.0, s.1, s.3, s.4, s.5))? };
    if bs == 0 { return None; }
    // some of it goes to the lists of blocks and to directories that grow
    let spare = free / 128 + if free * bs > 1 << 20 { 8 } else { 2 };
    Some(Room { bs, left: free.saturating_sub(spare), files: (inodes != 0).then_some(files), each: (magic == NTFS) as u64, gen })
}

/// Take `n` blocks (counted from the block size) and `files` files; how many
/// blocks there are.
fn take(vol: u16, files: u64, n: impl Fn(u64) -> u64) -> Result<(), (u64, u64)> {
    let mut fresh = false;
    loop {
        let mut rooms = ROOMS.lock();
        if !rooms.contains_key(&vol) {
            drop(rooms);
            let Some(mut r) = count(vol) else { return Ok(()) }; // (not on a disk, or it is gone)
            // (something may have been deleted that is not written yet)
            if !fresh { r.gen = 0; }
            ROOMS.lock().insert(vol, r);
            continue;
        }
        let Some(r) = rooms.get_mut(&vol) else { continue };
        let want = n(r.bs) + files * r.each;
        if want <= r.left && r.files.is_none_or(|f| f >= files) {
            r.left -= want;
            if let Some(f) = &mut r.files { *f -= files; }
            return Ok(());
        }
        // nothing changed since it was counted: it is as it is
        if fresh || r.gen == super::persist::GEN.load(Ordering::Relaxed) { return Err((r.left, r.bs)); }
        drop(rooms);
        if vol == 0 { super::diskroot::sync(); } else { super::volume::flush(vol); }
        ROOMS.lock().remove(&vol);
        fresh = true;
    }
}

/// The disk a node is on, or will be.
fn disk_of(n: &Node) -> Option<(u16, u64)> {
    let g = n.inner.lock();
    if !g.on_disk && (g.vol == 0 || g.vol >= super::overlay::OVERLAY) { return None; }
    let size = match &g.kind { Kind::File(_) if !g.loaded => g.disk_size, Kind::File(d) => d.len() as u64, Kind::Shm(o) => o.size(), _ => return None };
    Some((g.vol, size))
}

/// A file is to reach to `end` (None: `len` more than it has): how far it can.
/// EFBIG: the file system has no larger ones. Called with no node locked.
pub fn grow(n: &Node, from: Option<u64>, len: u64) -> Result<u64, i64> {
    let Some((vol, size)) = disk_of(n) else { return Ok(len) };
    let from = from.unwrap_or(size);
    let mut len = len;
    if from.saturating_add(len) > u32::MAX as u64 {
        len = super::volume::largest(vol).saturating_sub(from).min(len);
        if len == 0 { return Err(-27); }
    }
    let end = from.saturating_add(len);
    if end <= size { return Ok(len); }
    // (a hole that is left takes nothing)
    let begin = size.max(from);
    match take(vol, 0, |bs| end.div_ceil(bs) - begin.div_ceil(bs)) {
        Ok(()) => Ok(len),
        Err((left, bs)) => {
            let most = (begin.div_ceil(bs) + left) * bs;
            let fits = most.saturating_sub(from).min(len);
            if fits == 0 || from > size { return Ok(0); }
            // what is left goes to this one
            match take(vol, 0, |bs| (from + fits).div_ceil(bs) - begin.div_ceil(bs)) { Ok(()) => Ok(fits), Err(_) => Ok(0) }
        }
    }
}

/// A new file in a directory of this volume.
pub fn one_more(vol: u16, on_disk: bool, dir: bool) -> bool {
    if !on_disk && (vol == 0 || vol >= super::overlay::OVERLAY) { return true; }
    take(vol, 1, |_| dir as u64).is_ok()
}

/// The volume is no longer in use.
pub fn forget(vol: u16) { ROOMS.lock().remove(&vol); }
