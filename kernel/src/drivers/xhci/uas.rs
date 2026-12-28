//! USB Attached SCSI (T10's UAS): disks that take several commands at a time. A command goes out on
//! one pipe, its status with the sense data comes back on a second one, and data uses two more. At
//! SuperSpeed every command has a stream of its own on the last three (xHCI 1.2, 4.12), so that all
//! of it is handed over at once and the disk chooses what it does first. Slower disks say by a message
//! when they are ready for the data, and get one command at a time here.
//!
//! No command moves more than the bulk-only transport's do (64 KiB, some bridges fail with more);
//! what is larger becomes several at a time. A disk with which this does not work goes on with the
//! bulk-only transport from the first thing that goes wrong (`uas_down`), and what was on its way is
//! done again.
use super::*;
use crate::arch::smp;

/// Commands at a time, and the bytes that one moves.
const LANES: usize = 8;
const PART: usize = MSC_BUF;
/// The largest transfer for the block layer: half of the lanes.
pub(super) const MOST: usize = 4 * PART;
/// Status of a command that did not get as far as to have one.
const LOST: u8 = 0xFF;
/// Room for the status and sense data of one command, and where it begins in the page.
const ROOM: usize = 128;
const STATUS: u64 = 1024;

/// Bridges that say they can do this, and cannot.
static DENIED: &[(u16, u16)] = &[(0x059F, 0x105F), (0x059F, 0x1061), (0x0984, 0x0301), (0x0B05, 0x1932), (0x17EF, 0x3899), (0x2537, 0x1066), (0x2537, 0x1068)];
/// ... and those that have shown it here.
static FAILED: Mutex<Vec<(u16, u16)>> = Mutex::new(Vec::new());

/// The setting of an interface for this: its number, and the pipes for commands, status, data that
/// comes and data that goes (address, max packet, burst, streams as a power of two).
pub(super) struct Offer { alt: u8, pipes: [(u8, u32, u8, u8); 4] }

pub(super) fn offer(cfg: &[u8], iface: u8) -> Option<Offer> {
    // (each pipe says by a descriptor behind it which of the four it is)
    let (mut alt, mut eps) = (None, Vec::new());
    for d in descs(cfg) {
        match d[1] {
            4 if d.len() >= 9 => {
                if alt.is_some() { break; }
                if d[2] == iface && d[5..8] == [8, 6, 0x62] { alt = Some(d[3]); }
            }
            5 if d.len() >= 7 && alt.is_some() && eps.len() < 8 => eps.push((0, d[3] & 3 == 2 && d[2] & 0x70 == 0 && d[2] & 15 != 0, (d[2], (u16::from_le_bytes([d[4], d[5]]) & 0x7FF) as u32, 0, 0))),
            0x30 if d.len() >= 6 => if let Some(e) = eps.last_mut() { (e.2.2, e.2.3) = (d[2].min(15), d[3] & 0x1F); },
            0x24 if d.len() >= 3 => if let Some(e) = eps.last_mut() { e.0 = d[2]; },
            _ => {}
        }
    }
    let pipe = |n: u8| eps.iter().find(|e| e.0 == n && e.1 && e.2.1 != 0 && (e.2.0 & 0x80 != 0) == matches!(n, 2 | 3)).map(|e| e.2);
    let pipes = [pipe(1)?, pipe(2)?, pipe(3)?, pipe(4)?];
    let all = pipes.iter().fold(0u32, |a, p| a | 1 << ep_dci(p.0));
    (all.count_ones() == 4).then_some(Offer { alt: alt?, pipes })
}

/// One of the four pipes: a ring, or one for each stream and the table that tells the controller of them.
struct Line { addr: u8, dci: u8, mps: u32, burst: u8, rings: Vec<Ring>, table: u64 }

pub(super) struct Uas { alt: u8, lines: Vec<Line>, streams: bool,
    /// The page with the commands and their statuses.
    page: u64,
    /// The bulk-only pipes of the interface's first setting (in, out: address, max packet, burst).
    plain: Option<[(u8, u32, u8); 2]>,
    /// Something went wrong that is not a command's own failure: what. How often in a row it was begun anew.
    sick: Option<&'static str>, tries: u8,
    /// The sense data of the last command that failed, in the older form.
    sense: [u8; 18] }

#[derive(Clone, Copy, PartialEq)]
enum State { Free, Going,
    /// It went well, said the disk (when), but the end of its data has not been seen: on the older controllers
    /// that can come later. If it does not come, there was less data.
    Told(u64),
    Over(u8) }
impl State { fn busy(self) -> bool { matches!(self, State::Going | State::Told(_)) } }
/// One command: what it is, its buffer, and how far it is. `open`: its data is on a ring; `td`: where.
pub(super) struct Lane { data: u64, state: State, lun: u8, cdb: ([u8; 16], usize), read: bool, len: usize, moved: usize, open: bool, td: (usize, usize), since: u64, waited: bool, sense: [u8; 18] }
impl Lane {
    fn new(data: u64) -> Lane { Lane { data, state: State::Free, lun: 0, cdb: ([0; 16], 0), read: false, len: 0, moved: 0, open: false, td: (0, 0), since: 0, waited: false, sense: [0; 18] } }
    pub(super) fn data(&self) -> u64 { self.data }
}

impl Uas {
    pub(super) fn dcis(&self) -> impl Iterator<Item = u8> + '_ { self.lines.iter().map(|l| l.dci) }
    pub(super) fn pages(&self) -> impl Iterator<Item = u64> + '_ { self.lines.iter().flat_map(|l| l.rings.iter().map(|r| r.phys).chain([l.table])).chain([self.page]) }
    /// The ring for command `k` on one of the pipes, and its stream (0: none).
    fn ring(&mut self, line: usize, k: usize) -> (&mut Ring, u32) {
        let l = &mut self.lines[line];
        if l.table != 0 { (&mut l.rings[k], k as u32 + 1) } else { (&mut l.rings[0], 0) }
    }
    /// The controller learns where the rings begin.
    fn tables(&self) {
        for l in self.lines.iter().filter(|l| l.table != 0) {
            for (k, r) in l.rings.iter().enumerate() {
                let at = r.next() | 1 << 1; // (a primary stream with a ring)
                unsafe { write_volatile((phys_to_virt(l.table) as *mut Trb).add(k + 1), [at as u32, (at >> 32) as u32, 0, 0]); }
            }
        }
    }
    /// For Configure Endpoint. (The table of a pipe with streams has 2, 4, 8 ... places twice; see `pipe_of`.)
    fn eps(&self) -> Vec<(u32, u32, u32, u8, u8, u64)> {
        self.lines.iter().map(|l| {
            let size = (1..15).find(|n| 2usize << n > l.rings.len()).unwrap_or(1);
            (l.dci as u32, if l.addr & 0x80 != 0 { 6 } else { 2 }, l.mps, 0, l.burst, if l.table != 0 { l.table | size } else { l.rings[0].phys })
        }).collect()
    }
}

impl Hc {
    /// Can it be done with this device and this controller, and how many commands at a time?
    pub(super) fn uas_lanes(&self, dev: &Dev, o: &Offer, plain: bool) -> usize {
        let id = dev.id();
        if crate::cmdline_arg("nouas").is_some() || plain && (DENIED.contains(&id) || FAILED.lock().contains(&id)) { return 0; }
        // (without streams it is no faster than what these disks have besides)
        if dev.speed < 4 { return !plain as usize; }
        let most = o.pipes[1..].iter().map(|p| p.3).min().unwrap_or(0);
        // ASMedia's first bridge has the number of the good ones, but 32 streams
        if plain && matches!(id, (0x174C, 0x5106 | 0x55AA)) && most == 5 { return 0; }
        // Fresco Logic's, Etron's, and old ones of VIA and ASMedia have streams that do not work
        if self.old.is_some() || matches!((self.pci.vendor, self.pci.device), (0x1B73, 0..=0x10FF) | (0x1B6F, _) | (0x1106, 0x3432) | (0x1B21, 0x1042)) { return 0; }
        let table = r32(self.mmio + 0x10) >> 12 & 15; // HCCPARAMS1: room for 2, 4, 8 ... twice
        if table == 0 || most == 0 { return 0; }
        LANES.min((2 << table) - 1).min(1 << most.min(16))
    }

    /// The pipes of a device that is being set up. `plain`: its bulk-only ones, which it goes back to.
    /// None: it does not take the setting (and is not asked again).
    pub(super) fn uas_open(&mut self, dev: &Dev, iface: u8, o: &Offer, lanes: usize, plain: Option<[(u8, u32, u8); 2]>, data: u64) -> Option<(Uas, Vec<Lane>)> {
        let streams = dev.speed >= 4;
        let mut u = Uas { alt: o.alt, lines: Vec::new(), streams, page: self.page()?, plain, sick: None, tries: 0, sense: [0; 18] };
        for (i, &(addr, mps, burst, _)) in o.pipes.iter().enumerate() {
            let many = streams && i > 0;
            let mut l = Line { addr, dci: ep_dci(addr), mps, burst, rings: Vec::new(), table: if many { self.page()? } else { 0 } };
            for _ in 0..if many { lanes } else { 1 } { l.rings.push(self.ring()?); }
            u.lines.push(l);
        }
        u.tables();
        let mut all = alloc::vec![Lane::new(data)];
        while all.len() < lanes {
            let d = pmm::alloc_contig(PART / 4096)?;
            self.scratch.extend((0..PART / 4096).map(|i| d + i as u64 * 4096));
            all.push(Lane::new(d));
        }
        let mut ok = self.configure(dev, &u.eps(), None).is_some();
        self.why = "its pipes for several commands cannot be opened";
        // Several units in one device (a card reader, a dock): only the other transport says how many there are,
        // and one of them is used, the first with a medium. They stay with it.
        if ok && plain.is_some() && self.control(dev.slot, [0xA1, 0xFE, 0, 0, iface, 0, 1, 0], data, 1) && self.ctrl_resid == 0 && unsafe { *phys_to_virt(data) } != 0 {
            (ok, self.why) = (false, "it is several disks: they get one command at a time");
        }
        if !ok || !self.control(dev.slot, [1, 11, o.alt, 0, iface, 0, 0, 0], 0, 0) {
            if plain.is_some() { FAILED.lock().push(dev.id()); }
            return None;
        }
        Some((u, all))
    }

    fn ring_bell(&mut self, slot: u8, dci: u8, stream: u32) { if stream == 0 { self.bell(slot, dci); } else { w32(self.db + 4 * slot as u64, dci as u32 | stream << 16); } }

    /// Data for or from command `k`, a TRB for each page.
    fn uas_data(&mut self, mi: usize, k: usize) {
        let m = &mut self.mscs[mi];
        let (Some(u), Some(l)) = (&mut m.uas, m.lanes.get_mut(k)) else { return };
        let line = if l.read { 2 } else { 3 };
        let (dci, mps) = (u.lines[line].dci, u.lines[line].mps as usize);
        let (ring, stream) = u.ring(line, k);
        let (from, mut n, mut off) = (ring.idx, 0, 0);
        while off < l.len {
            let len = (l.len - off).min(4096);
            let (a, left) = (l.data + off as u64, l.len - off - len);
            // chained, an interrupt for a short packet; at the end one in any case
            let flags = (TRB_NORMAL << 10) | (1 << 2) | if left == 0 { 1 << 5 } else { 1 << 4 };
            ring.push([a as u32, (a >> 32) as u32, len as u32 | (left.div_ceil(mps).min(31) as u32) << 17, flags]);
            (off, n) = (off + len, n + 1);
        }
        (l.open, l.td) = (true, (from, n));
        let slot = m.slot;
        self.ring_bell(slot, dci, stream);
    }
    /// Room for what the disk says about command `k`.
    fn uas_ask(&mut self, mi: usize, k: usize) {
        let m = &mut self.mscs[mi];
        let Some(u) = &mut m.uas else { return };
        let (at, dci) = (u.page + STATUS + (k * ROOM) as u64, u.lines[1].dci);
        let (ring, stream) = u.ring(1, k);
        ring.push([at as u32, (at >> 32) as u32, ROOM as u32, (TRB_NORMAL << 10) | (1 << 5) | (1 << 2)]);
        let slot = m.slot;
        self.ring_bell(slot, dci, stream);
    }
    /// Begin the command that is written down in lane `k`.
    fn uas_go(&mut self, mi: usize, k: usize) {
        let m = &mut self.mscs[mi];
        let (Some(u), Some(l)) = (&mut m.uas, m.lanes.get_mut(k)) else { return };
        (l.state, l.moved, l.open, l.since) = (State::Going, 0, false, pit::uptime_us());
        let mut iu = [0u8; 32];
        iu[0] = 1;
        iu[2..4].copy_from_slice(&(k as u16 + 1).to_be_bytes());
        iu[9] = l.lun;
        iu[16..].copy_from_slice(&l.cdb.0);
        let at = u.page + (k * 64) as u64;
        unsafe { core::ptr::copy_nonoverlapping(iu.as_ptr(), phys_to_virt(at), 32); }
        let data = u.streams && l.len > 0;
        self.uas_ask(mi, k);
        if data { self.uas_data(mi, k); }
        let m = &mut self.mscs[mi];
        let Some(u) = &mut m.uas else { return };
        let dci = u.lines[0].dci;
        u.lines[0].rings[0].push([at as u32, (at >> 32) as u32, 32, (TRB_NORMAL << 10) | (1 << 5)]);
        let slot = m.slot;
        self.bell(slot, dci);
    }
    fn uas_begin(&mut self, mi: usize, k: usize, lun: u8, cdb: &[u8], read: bool, len: usize) {
        let Some(l) = self.mscs[mi].lanes.get_mut(k) else { return };
        let mut c = [0; 16];
        c[..cdb.len().min(16)].copy_from_slice(&cdb[..cdb.len().min(16)]);
        (l.lun, l.cdb, l.read, l.len, l.waited) = (lun, (c, cdb.len().min(16)), read, len.min(PART), false);
        self.uas_go(mi, k);
    }

    /// Something of this disk has ended (everything in it is the device's word).
    pub(super) fn uas_event(&mut self, mi: usize, dci: u8, t: Trb) {
        let (code, left, at) = (t[2] >> 24, (t[2] & 0xFF_FFFF) as usize, t[0] as u64 | (t[1] as u64) << 32);
        if matches!(code, 26..=28) { return; } // stopped by us
        let m = &mut self.mscs[mi];
        let Some(u) = &mut m.uas else { return };
        let good = matches!(code, 1 | 13);
        let Some(line) = u.lines.iter().position(|l| l.dci == dci) else { return };
        let Some(k) = u.lines[line].rings.iter().position(|r| at & !0xFFF == r.phys) else { if !good { u.sick = Some("a pipe has failed"); } return };
        if !good { u.sick = Some(["the pipe for commands has failed", "the pipe for statuses has failed", "the pipe for data that comes has failed", "the pipe for data that goes has failed"][line & 3]); return; }
        let Some(l) = m.lanes.get_mut(k) else { return };
        if !l.state.busy() { return; }
        match line {
            1 if l.state == State::Going => {
                let iu = unsafe { core::slice::from_raw_parts(phys_to_virt(u.page + STATUS + (k * ROOM) as u64) as *const u8, ROOM) };
                let n = ROOM - left.min(ROOM);
                if n < 4 || u16::from_be_bytes([iu[2], iu[3]]) as usize != k + 1 { u.sick = Some("a status is for no command"); return; }
                match iu[0] {
                    // it is over: the status, and sense data
                    3 if n >= 16 => {
                        let s = &iu[16..16 + (u16::from_be_bytes([iu[14], iu[15]]) as usize).min(n - 16)];
                        l.sense = [0; 18];
                        // (there are two forms: here it is the older one)
                        if s.len() >= 4 && s[0] & 0x7F >= 0x72 { (l.sense[0], l.sense[2], l.sense[7], l.sense[12], l.sense[13]) = (0x70, s[1] & 15, 10, s[2], s[3]); }
                        else { let n = s.len().min(18); l.sense[..n].copy_from_slice(&s[..n]); }
                        if iu[6] == 0 { u.tries = 0; }
                        l.state = if iu[6] == 0 && l.open { State::Told(pit::uptime_us()) } else { State::Over(iu[6]) };
                    }
                    // it wants the data (without streams)
                    6 | 7 if !u.streams && l.len > 0 && !l.open && l.moved == 0 && (iu[0] == 6) == l.read => { self.uas_ask(mi, k); self.uas_data(mi, k); return; }
                    4 => { u.sick = Some("it refuses a command"); return; }
                    _ => { u.sick = Some("a status is none"); return; }
                }
                if l.waited { crate::kthread::kwakeup(chan(m.id as u64)); }
            }
            2 | 3 if l.open && (line == 2) == l.read => {
                // which page of it? (a short transfer can tell twice)
                let i = (at & 0xFFF) as usize / 16;
                let page = (i + RING_TRBS - 1 - l.td.0) % (RING_TRBS - 1);
                if i >= RING_TRBS - 1 || page >= l.td.1 { return; }
                l.moved = ((page + 1) * 4096).min(l.len).saturating_sub(left);
                if code == 13 || page + 1 == l.td.1 {
                    l.open = false;
                    if l.state != State::Going { l.state = State::Over(0); if l.waited { crate::kthread::kwakeup(chan(m.id as u64)); } }
                }
            }
            _ => {}
        }
    }

    /// The end of the data that has not come is not waited for any longer.
    fn uas_settle(&mut self, mi: usize) {
        let now = pit::uptime_us();
        for l in &mut self.mscs[mi].lanes { if matches!(l.state, State::Told(t) if now.saturating_sub(t) > 10_000) { l.state = State::Over(0); } }
    }

    /// What is wrong with it, if this does not work any more: also when a command takes too long.
    fn uas_ill(&self, mi: usize) -> Option<&'static str> {
        let m = &self.mscs[mi];
        let now = pit::uptime_us();
        let late = |us: u64| m.lanes.iter().any(|l| l.state == State::Going && now.saturating_sub(l.since) > if l.len == 0 { us * 4 } else { us });
        m.uas.as_ref()?.sick.or_else(|| late(10_000_000).then_some("a command takes too long")).or_else(|| (late(50_000) && self.unplugged(m.slot)).then_some("it was pulled out"))
    }

    /// A command is over, but not its data: that is taken from the ring. (The others on the pipe go on.)
    fn uas_clear(&mut self, mi: usize) {
        if !self.mscs[mi].lanes.iter().any(|l| l.open && !l.state.busy()) { return; }
        // (the word of it may still be on its way)
        while let Some(t) = self.next_event() { self.handle_async(t); }
        for read in [true, false] {
            let m = &self.mscs[mi];
            if !m.lanes.iter().any(|l| l.open && l.read == read && !l.state.busy()) { continue; }
            let (Some(u), slot) = (&m.uas, m.slot) else { return };
            let (line, streams) = (if read { 2 } else { 3 }, u.streams);
            let dci = u.lines[line].dci;
            let ep = (dci as u32) << 16 | (slot as u32) << 24;
            let mut ok = self.command([0, 0, 0, 15 << 10 | ep]).is_some(); // Stop Endpoint
            // Those that go on do so where they were. For all others the controller hears where their next data
            // will be: it may have forgotten that it has done the last.
            let on = |l: &Lane| l.open && l.read == read && l.state.busy();
            for k in 0..self.mscs[mi].lanes.len() {
                let m = &mut self.mscs[mi];
                if on(&m.lanes[k]) { continue; }
                let Some(u) = &mut m.uas else { return };
                let (ring, stream) = u.ring(line, k);
                let deq = ring.next() | if stream != 0 { 1 << 1 } else { 0 };
                ok = ok && self.command([deq as u32, (deq >> 32) as u32, stream << 16, TRB_SET_TR_DEQ << 10 | ep]).is_some();
                let l = &mut self.mscs[mi].lanes[k];
                if l.read == read { l.open = false; }
            }
            if !ok { if let Some(u) = &mut self.mscs[mi].uas { u.sick = Some("a pipe does not stop"); } return; }
            for k in 0..self.mscs[mi].lanes.len() {
                if on(&self.mscs[mi].lanes[k]) { self.ring_bell(slot, dci, if streams { k as u32 + 1 } else { 0 }); }
            }
        }
    }

    /// Wait for command `k`. Its status, or LOST: then `uas_ill` says more.
    fn uas_wait(&mut self, mi: usize, k: usize) -> u8 {
        let id = self.mscs[mi].id as u64;
        if let Some(l) = self.mscs[mi].lanes.get_mut(k) { l.waited = self.naps; }
        loop {
            self.uas_settle(mi);
            let told = match self.mscs[mi].lanes.get(k).map(|l| l.state) { Some(State::Over(s)) => return s, Some(State::Going) => false, Some(State::Told(_)) => true, _ => return LOST };
            if self.uas_ill(mi).is_some() { return LOST; }
            if let Some(t) = self.next_event() { self.handle_async(t); continue; }
            if !self.nap(chan(id), if told { 5 } else { 100 }) { core::hint::spin_loop(); }
        }
    }

    /// One command, and wait for it: as `scsi`, for a disk that is driven like this.
    pub(super) fn uas_scsi(&mut self, mi: usize, lun: u8, cdb: &[u8], read: bool, len: usize) -> Result<usize, ()> {
        let m = &mut self.mscs[mi];
        // (what went wrong was in the status: it is not asked for)
        if let (Some(u), Some(3)) = (&m.uas, cdb.first()) {
            let n = len.min(18);
            unsafe { core::ptr::copy_nonoverlapping(u.sense.as_ptr(), phys_to_virt(m.data), n); }
            return Ok(n);
        }
        for _ in 0..3 {
            if let Some(why) = self.uas_ill(mi) { self.uas_down(mi, why); }
            self.uas_clear(mi);
            match &self.mscs[mi].uas { None => return self.scsi(mi, lun, cdb, read, len), Some(u) if u.tries > 3 => return Err(()), _ => {} }
            // (with one lane only, a write may be in it)
            if self.mscs[mi].lanes.first().is_none_or(|l| l.state.busy()) { self.uas_wait(mi, 0); continue; }
            self.uas_begin(mi, 0, lun, cdb, read, len);
            let status = self.uas_wait(mi, 0);
            if status == LOST { continue; }
            self.uas_clear(mi);
            let m = &mut self.mscs[mi];
            let (Some(u), Some(l)) = (&mut m.uas, m.lanes.first_mut()) else { return Err(()) };
            l.state = State::Free;
            u.tries = 0;
            if status == 0 { return Ok(l.moved); }
            u.sense = l.sense;
            return Err(());
        }
        Err(())
    }

    /// This does not work: the disk goes on with the bulk-only transport, or, if it has none, begins anew.
    /// The writes that were on their way are done again.
    fn uas_down(&mut self, mi: usize, why: &str) {
        let (slot, iface, id) = { let m = &self.mscs[mi]; (m.slot, m.iface, m.id) };
        let Some(di) = self.devs.iter().position(|d| d.slot == slot) else { return };
        let Some(mut u) = self.mscs[mi].uas.take() else { return };
        if u.tries >= 99 || self.unplugged(slot) {
            (u.sick, u.tries) = (Some("it was pulled out"), 99);
            self.mscs[mi].uas = Some(u);
            for l in &mut self.mscs[mi].lanes { if l.state.busy() { l.state = State::Over(LOST); } l.open = false; }
            return;
        }
        crate::klog!("usb: disk {}: {}: {}", id, why, if u.plain.is_some() { "from now on it gets one command at a time" } else { "it begins anew" });
        for dci in u.dcis() { let _ = self.command([0, 0, 0, 15 << 10 | (dci as u32) << 16 | (slot as u32) << 24]); }
        let drop = u.dcis().fold(0u32, |a, d| a | 1 << d);
        // (with the setting the disk forgets its commands)
        if let Some([i, o]) = u.plain {
            FAILED.lock().push(self.devs[di].id());
            self.request(slot, [1, 11, 0, 0, iface, 0, 0, 0]);
            let eps = { let m = &self.mscs[mi]; [(m.in_dci as u32, 6, i.1, 0, i.2, m.in_ring.phys), (m.out_dci as u32, 2, o.1, 0, o.2, m.out_ring.phys)] };
            let max = self.used_dci(di);
            // (its pages are the controller's as long as it has not let go of them)
            if self.cfg_eps(di, drop, &eps, max).is_some() { self.devs[di].max_dci = max; for p in u.pages() { if p != 0 { pmm::free(p); } } }
        } else {
            u.tries = u.tries.saturating_add(1);
            // (one that does not answer to this either is dead, or gone)
            if !self.request(slot, [1, 11, u.alt, 0, iface, 0, 0, 0]) { u.tries = 99; }
            for l in &mut u.lines { for r in &mut l.rings { r.again(); } }
            u.tables();
            let eps = u.eps();
            let max = eps.iter().map(|e| e.0).max().unwrap_or(1).max(self.used_dci(di));
            u.sick = if self.cfg_eps(di, drop, &eps, max).is_some() && u.tries < 99 { None } else { u.tries = 99; Some("it does not begin anew") };
            self.mscs[mi].uas = Some(u);
        }
        for k in 0..self.mscs[mi].lanes.len() {
            let l = &mut self.mscs[mi].lanes[k];
            l.open = false;
            if !l.state.busy() { continue; }
            l.state = State::Over(LOST);
            // (what is read, and what somebody waits for, is asked for again by whoever wants it)
            if !l.read && !l.waited { let ok = self.uas_again(mi, k); self.mscs[mi].lanes[k].state = State::Over(if ok { 0 } else { LOST }); }
        }
    }

    /// The command of lane `k` once more, also if the disk has to begin anew, or go on in the other way, for it.
    fn uas_rescue(&mut self, mi: usize, k: usize) -> bool {
        for _ in 0..3 {
            if self.uas_again(mi, k) { return true; }
            let Some(why) = self.uas_ill(mi) else { return false };
            (self.mscs[mi].lanes[k].state, self.mscs[mi].lanes[k].open) = (State::Over(LOST), false);
            self.uas_down(mi, why);
        }
        false
    }
    /// The command of lane `k` once more, with patience.
    fn uas_again(&mut self, mi: usize, k: usize) -> bool {
        let (mut left, mut busy) = (3, 0);
        while left > 0 {
            left -= 1;
            if self.mscs[mi].uas.is_some() {
                if self.uas_ill(mi).is_some() { return false; }
                self.uas_clear(mi);
                self.uas_go(mi, k);
                match self.uas_wait(mi, k) {
                    0 if self.mscs[mi].lanes[k].moved == self.mscs[mi].lanes[k].len => return true,
                    LOST => return false,
                    // BUSY, TASK SET FULL: it says to come later
                    8 | 0x28 if busy < 40 => { (left, busy) = (left + 1, busy + 1); self.rest(50); }
                    _ => {}
                }
                continue;
            }
            // (the transport has one buffer: for now it is this one)
            let (lun, cdb, len) = { let l = &self.mscs[mi].lanes[k]; (l.lun, l.cdb, l.len) };
            let swap = |m: &mut Msc| core::mem::swap(&mut m.data, &mut m.lanes[k].data);
            if k != 0 { swap(&mut self.mscs[mi]); }
            let r = self.scsi(mi, lun, &cdb.0[..cdb.1], false, len);
            if k != 0 { swap(&mut self.mscs[mi]); }
            if r == Ok(len) { return true; }
            let _ = self.scsi(mi, lun, &[3, 0, 0, 0, 18, 0], true, 18);
        }
        false
    }
}

/// Reads and writes that go on side by side.
impl UsbDisk {
    /// Does it take several commands? (Not without waiting for the controllers: with the kernel lock.)
    pub(super) fn tagged(&mut self) -> bool {
        let streams = HCS.lock().get(self.hc).and_then(|h| h.mscs.iter().find(|m| m.id == self.id)).and_then(|m| m.uas.as_ref()).map(|u| u.streams);
        self.most = if streams == Some(true) { MOST } else { MSC_BUF };
        streams.is_some()
    }

    /// Take note of the writes and flushes that have ended. True: some go on.
    pub(super) fn reap(&mut self) -> bool {
        if self.tags.is_empty() && !self.left { return false; }
        let mut hcs = HCS.lock();
        let h = hcs.get_mut(self.hc).map(|h| { while let Some(t) = h.next_event() { h.handle_async(t); } h });
        let found = h.and_then(|h| h.mscs.iter().position(|m| m.id == self.id).map(|mi| (h, mi)));
        let Some((h, mi)) = found else { self.tags.clear(); self.failed = true; return false };
        if let Some(why) = h.uas_ill(mi) { h.uas_down(mi, why); }
        h.uas_settle(mi);
        for i in (0..self.tags.len()).rev() {
            let (k, lba, n) = self.tags[i];
            let Some(l) = h.mscs[mi].lanes.get(k) else { self.tags.swap_remove(i); self.failed = true; continue };
            let mut ok = match l.state { State::Going | State::Told(_) => continue, State::Over(s) => s == 0 && l.moved == l.len || s == 0 && h.mscs[mi].uas.is_none(), State::Free => false };
            // ILLEGAL REQUEST: it does not know the command that empties the cache
            if !ok && n == 0 && l.sense[2] & 15 == 5 { self.no_cache = true; ok = true; }
            if !ok && h.mscs[mi].uas.is_some() { ok = h.uas_rescue(mi, k); }
            if !ok { crate::klog!("usb: {} of block {} (+{}) failed", if n == 0 { "emptying the cache" } else { "writing" }, lba, n); self.failed = true; }
            h.mscs[mi].lanes[k].state = State::Free;
            self.tags.swap_remove(i);
        }
        h.uas_clear(mi);
        // (the lanes of a read that was given up are free when the disk has done with them)
        self.left = false;
        for (k, l) in h.mscs[mi].lanes.iter_mut().enumerate() {
            if self.tags.iter().any(|t| t.0 == k) { continue; }
            if l.state.busy() { self.left = true; } else { l.state = State::Free; }
        }
        !self.tags.is_empty()
    }
    /// Until no write concerns these sectors, and lane 0 is free.
    pub(super) fn clear_of(&mut self, lba: u64, n: u64) {
        while self.reap() && self.tags.iter().any(|t| t.0 == 0 || t.1 < lba + n && lba < t.1 + t.2) { smp::serve(); core::hint::spin_loop(); }
    }
    /// The lanes for writes that are free. (The first one is for what is waited for, if there are others.)
    pub(super) fn lanes_free(&mut self) -> (usize, usize) {
        self.reap();
        let hcs = HCS.lock();
        let Some(m) = hcs.get(self.hc).and_then(|h| h.mscs.iter().find(|m| m.id == self.id)) else { return (0, 0) };
        let all = m.lanes.len();
        ((0..all).filter(|k| (*k > 0 || all == 1) && m.lanes[*k].state == State::Free).count(), all - (all > 1) as usize)
    }
    /// Begin a command in a free lane; it is waited for one if necessary. None: the disk is gone, or this
    /// does not work any more.
    fn issue(&mut self, cdb: &[u8], lba: u64, n: usize, data: &[u8]) -> Option<()> {
        loop {
            self.reap();
            {
                let mut hcs = HCS.lock();
                let h = hcs.get_mut(self.hc)?;
                let mi = h.mscs.iter().position(|m| m.id == self.id)?;
                h.mscs[mi].uas.as_ref()?;
                let all = h.mscs[mi].lanes.len();
                if let Some(k) = (0..all).find(|k| (*k > 0 || all == 1) && h.mscs[mi].lanes[*k].state == State::Free) {
                    let l = &h.mscs[mi].lanes[k];
                    if data.len() > PART { return None; }
                    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), phys_to_virt(l.data), data.len()); }
                    h.uas_begin(mi, k, self.lun, cdb, false, data.len());
                    self.tags.push((k, lba, n as u64));
                    return Some(());
                }
            }
            smp::serve();
            core::hint::spin_loop();
        }
    }
    /// Begin to write. False: it has to be done in the other way.
    pub(super) fn begin_parts(&mut self, lba: u64, buf: &[u8]) -> bool {
        for (i, d) in buf.chunks(PART).enumerate() {
            let (at, n) = (lba + (i * (PART / self.bs)) as u64, d.len() / self.bs);
            self.clear_of(at, n as u64);
            let (c, l) = self.cdb(true, at, n);
            if self.issue(&c[..l], at, n, d).is_none() { return false; }
        }
        true
    }
    /// The disk empties its cache of what has been written so far.
    pub(super) fn begin_sync(&mut self) -> bool {
        while self.reap() { smp::serve(); core::hint::spin_loop(); }
        self.no_cache || self.issue(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0, 0, &[]).is_some()
    }

    /// `Disk::fetch`: in parts, as many at a time as there are lanes. None: the disk is not one of these.
    pub(super) fn fetch_parts(&mut self, lba: u64, bytes: usize, sink: &mut dyn FnMut(usize, &[u8])) -> Option<bool> {
        let r = self.parts(lba, bytes, sink);
        if r == Some(false) { self.left = true; }
        r
    }
    fn parts(&mut self, lba: u64, bytes: usize, sink: &mut dyn FnMut(usize, &[u8])) -> Option<bool> {
        let parts = bytes.div_ceil(PART);
        // which part each lane has
        let mut has = [usize::MAX; LANES];
        let (mut next, mut done) = (0, 0);
        while done < parts {
            let mut over = [0u64; LANES];
            if let Some(mut hcs) = HCS.try_lock() {
                let h = hcs.get_mut(self.hc)?;
                let mi = h.mscs.iter().position(|m| m.id == self.id)?;
                if h.mscs[mi].uas.is_none() { return if next == 0 { None } else { Some(false) }; }
                while h.own_event(mi) {}
                h.uas_settle(mi);
                // (`read` clears up, and tries again)
                if h.uas_ill(mi).is_some() || next == 0 && h.mscs[mi].lanes.iter().any(|l| l.open && !l.state.busy()) { return Some(false); }
                for k in 0..h.mscs[mi].lanes.len().min(LANES) {
                    let l = &mut h.mscs[mi].lanes[k];
                    match l.state {
                        State::Over(0) if has[k] != usize::MAX && l.moved == l.len && !l.open => { l.state = State::Free; over[k] = l.data; }
                        State::Over(_) if has[k] != usize::MAX => return Some(false),
                        // (whoever wanted it does not any more)
                        State::Over(_) if !self.tags.iter().any(|t| t.0 == k) && !l.open => l.state = State::Free,
                        State::Free if next < parts && has[k] == usize::MAX => {
                            let (at, len) = (next * PART, (bytes - next * PART).min(PART));
                            let (c, n) = self.cdb(false, lba + (at / self.bs) as u64, len / self.bs);
                            h.uas_begin(mi, k, self.lun, &c[..n], true, len);
                            has[k] = next;
                            next += 1;
                        }
                        _ => {}
                    }
                }
            }
            // (the lanes are this disk's, and whoever reads from it has it to himself)
            for k in 0..LANES {
                if over[k] == 0 { continue; }
                let at = has[k] * PART;
                sink(at, unsafe { core::slice::from_raw_parts(phys_to_virt(over[k]), (bytes - at).min(PART)) });
                has[k] = usize::MAX;
                done += 1;
            }
            if over == [0; LANES] { smp::serve(); core::hint::spin_loop(); }
        }
        Some(true)
    }
}
