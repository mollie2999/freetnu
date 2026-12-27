//! Which program pays for the memory of graphics buffers: those of the C
//! drivers (gfx.rs) and of the simple display driver (drivers/drm.rs).
use crate::mm::pmm;
use alloc::{collections::BTreeMap, sync::Arc};
use spin::Mutex;

/// The pages of a buffer are in no program's tables as its own and may be
/// mapped nowhere. They count for the program that made the buffer: when
/// memory runs out, in its control group, and against a limit.
struct Payer { pages: i64, /** the simple display driver's: ordinary shared memory */ dumb: i64, group: Option<Arc<crate::cgroup::Data>> }
static PAYERS: Mutex<BTreeMap<u64, Payer>> = Mutex::new(BTreeMap::new());

/// A number no other program gets (ids come back).
fn number(tgid: u32, start_ms: u64) -> u64 { start_ms << 22 | tgid as u64 }

/// The running program; 0 for a thread of the kernel.
pub extern "C" fn program() -> u64 {
    let procs = crate::proc::PROCS.lock();
    procs.get(&crate::proc::current_pid()).filter(|p| p.space.is_some()).and_then(|p| procs.get(&p.tgid)).map_or(0, |p| number(p.tgid, p.start_ms))
}

/// `n` pages more (or less) for buffers of `program`. False: that is too much
/// for one program, three quarters of all memory. Only a program that asks for
/// itself is told so. When another one needs room on the card, or a driver
/// clears the card for a sleep, buffers move to the computer's memory: that
/// must not fail for the one who has nothing to do with them, so they only
/// count (and the program is the first to go when memory runs out).
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub fn charge(program: u64, n: i64) -> bool {
    if program == 0 || n == 0 { return true; }
    let most = pmm::stats().0 as i64 / 4 * 3;
    let full = n > 0 && { let all = PAYERS.lock(); all.get(&program).map_or(0, |p| p.pages) + n > most };
    // (PAYERS is not locked here: PROCS comes before it, see `held`)
    if full && self::program() == program { return false; }
    let mut all = PAYERS.lock();
    let p = all.entry(program).or_insert_with(|| Payer { pages: 0, dumb: 0, group: crate::cgroup::data() });
    let n = n.max(-p.pages);
    p.pages += n;
    if let Some(g) = &p.group { g.add(false, n); }
    if p.pages == 0 && p.dumb == 0 { all.remove(&program); }
    true
}
/// The same for buffers of drivers/drm.rs, which are in the control group's
/// account as shared memory and must stay below `most`.
pub fn dumb(program: u64, n: i64, most: i64) -> bool {
    if program == 0 || n == 0 { return true; }
    let mut all = PAYERS.lock();
    if n > 0 && all.get(&program).map_or(0, |p| p.dumb) + n > most { return false; }
    let p = all.entry(program).or_insert_with(|| Payer { pages: 0, dumb: 0, group: crate::cgroup::data() });
    p.dumb = (p.dumb + n).max(0);
    if p.pages == 0 && p.dumb == 0 { all.remove(&program); }
    true
}
/// Pages of buffers this program made, besides the `mapped` pages it has in its
/// address space (proc::kill_largest_of; PROCS is locked).
pub fn held(tgid: u32, start_ms: u64, mapped: u64) -> u64 {
    PAYERS.lock().get(&number(tgid, start_ms)).map_or(0, |p| p.pages as u64 + (p.dumb as u64).saturating_sub(mapped))
}
