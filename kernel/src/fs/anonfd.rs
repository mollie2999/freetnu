//! Anonymous-inode file descriptors used by event loops (wayland-server,
//! Qt, GLib, systemd-style daemons): timerfd, signalfd and inotify.
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use spin::Mutex;

// ------------------------------------------------------------ timerfd

/// Times are in nanoseconds of uptime, 0: not set.
pub struct TimerFd {
    pub next: u64,
    pub interval: u64,
    /// as Process::by_clock
    pub clock: u8,
    /// `next` was given as a time of that clock: it moves when the clock is set
    pub abs: bool,
    /// TFD_TIMER_CANCEL_ON_SET, and that this has happened
    pub cancel: bool,
    pub cancelled: bool,
}

/// Timers by a clock that can be set, or that goes on while the machine sleeps.
static BY_CLOCK: Mutex<Vec<Weak<Mutex<TimerFd>>>> = Mutex::new(Vec::new());

/// The wall clock was moved by `d` ns (`set`: not just corrected), or with
/// `slept` the machine did not count so many: timers for a time of it follow.
pub fn clock_moved(d: i64, set: bool, slept: bool) {
    let all: Vec<_> = { let mut v = BY_CLOCK.lock(); v.retain(|w| w.strong_count() > 0); v.iter().filter_map(|w| w.upgrade()).collect() };
    for t in all {
        let mut g = t.lock();
        if g.clock != 1 && !slept { continue; }
        if g.next != 0 && g.abs { g.next = g.next.saturating_add_signed(-d).max(1); }
        if g.next != 0 && g.cancel && set { g.cancelled = true; }
        drop(g);
        crate::proc::tell(Arc::as_ptr(&t) as *const u8 as u64);
    }
}

fn now() -> u64 { crate::arch::pit::uptime_ns() }

impl TimerFd {
    pub fn new(clock: u8) -> Arc<Mutex<TimerFd>> {
        let t = Arc::new(Mutex::new(TimerFd { next: 0, interval: 0, clock, abs: false, cancel: false, cancelled: false }));
        if clock != 0 { let mut v = BY_CLOCK.lock(); v.retain(|w| w.strong_count() > 0); v.push(Arc::downgrade(&t)); }
        t
    }
    /// Expirations since the last read (and re-arm periodic timers). Err: the
    /// clock was set meanwhile.
    pub fn take(&mut self) -> Result<u64, i64> {
        if core::mem::take(&mut self.cancelled) { return Err(-125); }
        let now = now();
        if self.next == 0 || now < self.next { return Ok(0); }
        if self.interval == 0 { self.next = 0; return Ok(1); }
        let n = 1 + (now - self.next) / self.interval;
        self.next += n * self.interval;
        Ok(n)
    }
    pub fn ready(&self) -> bool { self.cancelled || self.next != 0 && now() >= self.next }
    /// Moves at every expiration, read or not.
    pub fn edge(&self) -> u64 {
        if !self.ready() { return 0; }
        let n = if self.interval == 0 { 0 } else { now().saturating_sub(self.next) / self.interval };
        super::epoll::fold(&[self.next, n, self.cancelled as u64])
    }
    /// (remaining, interval) for timerfd_gettime: a periodic timer that ran out
    /// tells when it does the next time.
    pub fn get(&self) -> (u64, u64) {
        if self.next == 0 { return (0, self.interval); }
        let now = now();
        let next = if self.interval != 0 && now >= self.next { self.next + (1 + (now - self.next) / self.interval) * self.interval } else { self.next };
        (next.saturating_sub(now), self.interval)
    }
    /// When the scheduler has to look (0: never).
    pub fn deadline(&self) -> u64 { self.next }
}

// ------------------------------------------------------------ signalfd

pub struct SigFd { pub tgid: u32, pub mask: u64, pub pending: u64 }

static SIGFDS: Mutex<Vec<Weak<Mutex<SigFd>>>> = Mutex::new(Vec::new());

pub fn register_sigfd(s: &Arc<Mutex<SigFd>>) {
    let mut v = SIGFDS.lock();
    v.retain(|w| w.strong_count() > 0);
    v.push(Arc::downgrade(s));
}

/// A signal became pending for thread group `tgid` (called with the process
/// table locked, so it must not touch it).
pub fn signal_sent(tgid: u32, sig: u32) {
    let bit = 1u64 << (sig - 1);
    let Some(v) = SIGFDS.try_lock() else { return };
    for w in v.iter() {
        if let Some(s) = w.upgrade() {
            if let Some(mut g) = s.try_lock() { if g.tgid == tgid && g.mask & bit != 0 { g.pending |= bit; crate::proc::event(); } }
        }
    }
}

/// Pending signals of thread group `tgid` were discarded (not read).
pub fn signal_dropped(tgid: u32, bit: u64) {
    for s in SIGFDS.lock().iter().filter_map(|w| w.upgrade()) { let mut g = s.lock(); if g.tgid == tgid { g.pending &= !bit; } }
}

// ------------------------------------------------------------ inotify

/// Watches are recorded and reported as valid; change events are generated
/// for files created, deleted, moved or written through the VFS.
pub struct Inotify { pub watches: BTreeMap<i32, (u64, u32, String)>, pub next_wd: i32, pub queue: Vec<u8> }

static INOTIFIES: Mutex<Vec<Weak<Mutex<Inotify>>>> = Mutex::new(Vec::new());

pub fn register_inotify(i: &Arc<Mutex<Inotify>>) {
    let mut v = INOTIFIES.lock();
    v.retain(|w| w.strong_count() > 0);
    v.push(Arc::downgrade(i));
}

pub const IN_MODIFY: u32 = 0x2;
pub const IN_ATTRIB: u32 = 0x4;
pub const IN_MOVED_FROM: u32 = 0x40;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE: u32 = 0x200;
pub const IN_ISDIR: u32 = 0x4000_0000;

/// Something changed in directory node `dir_ino` (entry `name`), or the node
/// `dir_ino` itself when `name` is empty.
pub fn notify(dir_ino: u64, name: &str, mask: u32) {
    let Some(v) = INOTIFIES.try_lock() else { return };
    if v.is_empty() { return; }
    for w in v.iter() {
        let Some(i) = w.upgrade() else { continue };
        let Some(mut g) = i.try_lock() else { continue };
        let hits: Vec<i32> = g.watches.iter().filter(|(_, (ino, m, _))| *ino == dir_ino && *m & mask & 0xfff != 0).map(|(wd, _)| *wd).collect();
        if !hits.is_empty() { crate::proc::stamp(crate::proc::stamp_of(Arc::as_ptr(&i) as *const u8 as u64)); }
        for wd in hits {
            if g.queue.len() > 64 * 1024 { break; }
            // struct inotify_event { int wd; u32 mask, cookie, len; char name[len]; }
            let nl = if name.is_empty() { 0 } else { (name.len() + 1 + 15) & !15 };
            g.queue.extend_from_slice(&wd.to_le_bytes());
            g.queue.extend_from_slice(&mask.to_le_bytes());
            g.queue.extend_from_slice(&0u32.to_le_bytes());
            g.queue.extend_from_slice(&(nl as u32).to_le_bytes());
            let start = g.queue.len();
            g.queue.extend_from_slice(name.as_bytes());
            g.queue.resize(start + nl, 0);
        }
    }
}
