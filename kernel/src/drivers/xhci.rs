//! xHCI (USB 3.x host controller) driver: devices on root ports and behind
//! USB 2/3 hubs (transaction translators for low/full-speed devices), HID
//! boot-protocol keyboards and mice, mass storage (bulk-only SCSI disks as
//! /dev/sdX). Event rings are polled from the timer tick, so no MSI/MSI-X
//! setup is needed. Devices are enumerated at boot and on hot-plug (root
//! port change events, hub status-change endpoints). Key reports become
//! PS/2 set-1 scancodes for the common keyboard layer (layouts, repeat).
//! Every HID interface also has a /dev/hidrawN (hidraw.rs).
//!
//! usbfs: every device is also /dev/bus/usb/BBB/DDD with the Linux usbdevfs
//! interface (descriptors by read(), control/bulk/interrupt/isochronous URBs,
//! claiming interfaces), so libusb and the user-space drivers built on it
//! (libfprint fingerprint readers, SANE scanners, game controllers, SDR,
//! firmware tools) drive devices the kernel has no driver for.
//! Inside the kernel, `Stream` keeps such transfers going (webcams, sound).
//!
//! Devices of no class above are offered to OpenBSD's drivers (Ethernet and
//! wireless adapters, phones): the calls at the end of this file, and
//! compat/bsd/freetnu/usb.c on the other side.
use crate::arch::pit;
use crate::drivers::{hid::Hid, hiddev::{self, Way as Xb, Who}, hidraw::{self, Raw, Wire}, pci, touchpad::{self, Field}};
use crate::mm::{paging::map_phys, phys_to_virt, pmm};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

mod uas;
use uas::{Lane, Uas};

const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_ISOCH: u32 = 5;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_EP: u32 = 12;
const TRB_EVALUATE_CTX: u32 = 13;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_RESET_EP: u32 = 14;
const TRB_SET_TR_DEQ: u32 = 16;
const EV_TRANSFER: u32 = 32;
const EV_CMD_COMPLETE: u32 = 33;
const EV_PORT_CHANGE: u32 = 34;
const RING_TRBS: usize = 256;
/// The event ring: a camera makes 8 events in a millisecond
const EV_TRBS: usize = 1024;

type Trb = [u32; 4];

/// "TD Size" of a TRB, in its place in the third word: how many packets of a transfer of `total` bytes are
/// still to come when `done` of them, with this TRB, are through (xHCI 1.1, 4.11.2.4). Controllers may go by
/// it: a 0 before the end can be the end, and the rest of the transfer is never heard of.
fn rest(total: usize, done: usize, mps: usize) -> u32 {
    if done >= total { return 0; }
    let m = mps.max(1);
    ((total.div_ceil(m) - done / m).min(31) as u32) << 17
}

struct Ring { phys: u64, virt: *mut Trb, idx: usize, cycle: u32 }
unsafe impl Send for Ring {}

impl Ring {
    fn new() -> Option<Ring> {
        let phys = pmm::alloc_zeroed()?;
        let virt = phys_to_virt(phys) as *mut Trb;
        unsafe { write_volatile(virt.add(RING_TRBS - 1), [phys as u32, (phys >> 32) as u32, 0, (TRB_LINK << 10) | 2]); }
        Some(Ring { phys, virt, idx: 0, cycle: 1 })
    }
    fn push(&mut self, t: Trb) -> u64 {
        let at = self.phys + (self.idx * 16) as u64;
        unsafe {
            let p = self.virt.add(self.idx);
            write_volatile(&mut (*p)[0], t[0]);
            write_volatile(&mut (*p)[1], t[1]);
            write_volatile(&mut (*p)[2], t[2]);
            write_volatile(&mut (*p)[3], (t[3] & !1) | self.cycle);
        }
        self.idx += 1;
        if self.idx == RING_TRBS - 1 {
            unsafe {
                let l = self.virt.add(RING_TRBS - 1);
                let c = read_volatile(&(*l)[3]);
                // inside a chained transfer the link is part of the chain
                let chain = if matches!((t[3] >> 10) & 0x3F, TRB_NORMAL | TRB_ISOCH) { t[3] & (1 << 4) } else { 0 };
                write_volatile(&mut (*l)[3], (c & !(1 | 1 << 4)) | chain | self.cycle);
            }
            self.idx = 0;
            self.cycle ^= 1;
        }
        at
    }
    /// Empty, from the beginning. (No controller works on it.)
    fn again(&mut self) {
        unsafe { core::ptr::write_bytes(self.virt as *mut u8, 0, (RING_TRBS - 1) * 16); }
        unsafe { write_volatile(self.virt.add(RING_TRBS - 1), [self.phys as u32, (self.phys >> 32) as u32, 0, (TRB_LINK << 10) | 2]); }
        (self.idx, self.cycle) = (0, 1);
    }
    /// Where the next TRB goes, as the controller wants to hear it.
    fn next(&self) -> u64 { self.phys + (self.idx * 16) as u64 | self.cycle as u64 }
    /// How many TRBs ago the one at `at` was put here.
    fn back(&self, at: u64) -> usize { (self.idx + RING_TRBS - 1 - (at.wrapping_sub(self.phys) / 16) as usize % (RING_TRBS - 1)) % (RING_TRBS - 1) }
}
/// TRBs of a transfer that is taken back do nothing: the ring may still run over them.
fn blank(trbs: impl Iterator<Item = u64>) {
    for at in trbs {
        let p = phys_to_virt(at) as *mut u32;
        unsafe { let v = read_volatile(p.add(3)); write_volatile(p.add(3), (v & !((0x3F << 10) | (1 << 5) | (1 << 2))) | (8 << 10)); }
    }
}

/// The control pipe of a device. After a request that failed it stands still, until `mend`.
struct Pipe { ring: Ring, halted: bool }

/// A control request on its way. A pipe can have several, and whoever waits for one looks for it
/// here by its number: anything may have happened since.
struct Ask { id: u64, slot: u8, trbs: Vec<u64>,
    /// bytes of the data stage that did not come; the completion code
    left: u32, end: Option<u32>,
    /// it is this request of a program (`Urb::seq`): nobody waits for it here
    urb: Option<u64> }
static ASK: AtomicU64 = AtomicU64::new(1);

/// What `Hc::nap` sleeps on, by a number of what it waits for (two that share one are woken for nothing).
fn chan(n: u64) -> usize { static AT: [u8; 1024] = [0; 1024]; &AT as *const u8 as usize + (n % 1024) as usize }

struct Out { dci: u8, ring: Ring, buf: u64, n: u8,
    /// messages that the device has not taken yet, and the last one about its motors, if that has to wait
    busy: u8, next: Option<Vec<u8>> }
#[allow(dead_code)]
struct Keyboard { slot: u8, dci: u8, ring: Ring, buf_phys: u64, port: u8, mouse: bool, iface: u8,
    /// its reports as they are; they are nothing else (no input device)
    raw: Option<Arc<Raw>>, only: bool,
    /// bytes asked for; the fields of the reports (report protocol) and keys held
    len: usize, h: Hid,
    /// where a game controller is spoken to
    out: Option<Out>,
    /// the endpoint's address; its transfer ended in an error: when to start it again, and how often in a row
    addr: u8, again: Option<u64>, errs: u8,
    /// keyboards: the interface that has the lamps, and what they show
    leds: Option<(u8, u8)>,
    /// ... and the fields of the report that lights them (none: the boot protocol's byte)
    lamps: Option<Vec<Field>>,
    /// it repeats its report until then (the interface, when)
    idle: Option<(u8, u64)> }

/// However it goes: no key stays down, and its files go with it.
impl Drop for Keyboard { fn drop(&mut self) { self.h.release(); if let Some(r) = self.raw.take() { r.remove(); } } }

/// A port to look at later. A plug bounces while it goes in, so a new
/// connection has to hold for 100 ms before the port is reset, and a device
/// that did not answer the first time gets more chances, with longer waits.
/// `hub`: the slot of the hub the port is on, 0: the controller's own.
struct Later { hub: u8, port: u8, at: u64, tries: u8 }
/// tries before a port is left alone (until something is plugged in again)
const TRIES: u8 = 5;

#[derive(PartialEq)]
enum Kind { Other, Hid, Hub, Msc, Video, Audio }

/// A configured device: where it sits, its control ring, and hub state
#[allow(dead_code)]
struct Dev {
    /// never used again, unlike the slot (compat/bsd/freetnu/usb.c)
    uid: u32,
    slot: u8, root: u8, route: u32, depth: u8, speed: u32, parent: u8, pport: u8, tt: (u8, u8),
    input: u64, buf: u64, kind: Kind,
    /// usbfs: device descriptor + configuration descriptor, configuration value,
    /// endpoints opened for user space, claimed interfaces (interface, file key)
    desc: Vec<u8>, cfg_val: u8, ueps: Vec<UEp>, max_dci: u32, claims: Vec<(u8, usize)>,
    /// what it calls itself: maker, name, serial number
    names: [String; 3],
    /// offered to OpenBSD's drivers, whole or what of it nobody here has taken; when it came (ms)
    offered: bool, born: u64,
    /// hubs: the slot on each port, the port count, the status-change endpoint
    audio: bool, children: [u8; 16], hub_ports: u8, hub_ss: bool, int_ring: Option<Ring>, int_dci: u8, int_addr: u8, int_changed: bool, int_errs: u8, int_failed: bool,
}

/// An endpoint opened through usbfs
/// (`ty` as in the descriptor: 1 isochronous, 2 bulk, 3 interrupt; `burst`: packets more in one go)
struct UEp { addr: u8, dci: u8, iface: u8, ring: Ring, halted: bool, mps: u32, ty: u8, burst: u32 }

impl Dev {
    /// Vendor and product.
    fn id(&self) -> (u16, u16) { if self.desc.len() >= 12 { (u16::from_le_bytes([self.desc[8], self.desc[9]]), u16::from_le_bytes([self.desc[10], self.desc[11]])) } else { (0, 0) } }
    /// The descriptors of the configuration it is in (the first one, if in none).
    fn active(&self) -> &[u8] {
        let (mut at, d) = (18, &self.desc[..]);
        while at + 9 <= d.len() && d[at + 1] == 2 {
            let n = (u16::from_le_bytes([d[at + 2], d[at + 3]]) as usize).max(9);
            if d[at + 5] == self.cfg_val { return &d[at..(at + n).min(d.len())]; }
            at += n;
        }
        first_config(d)
    }
}
/// The first configuration, in the descriptors of a device.
pub fn first_config(d: &[u8]) -> &[u8] {
    if d.len() < 18 + 9 { return &[]; }
    &d[18..(18 + u16::from_le_bytes([d[20], d[21]]) as usize).clamp(18 + 9, d.len())]
}

/// A device that has left soon after it came, on the same port: which, how
/// often in a row, when it left last.
struct Fickle { root: u8, route: u32, id: (u16, u16), times: u32, left: u64 }
static FICKLE: Mutex<Vec<Fickle>> = Mutex::new(Vec::new());
/// (lives shorter than this, comes back sooner than this)
const SOON: u64 = 15_000;

/// UEp.iface of an endpoint one of OpenBSD's drivers has opened
const BSD_IFACE: u8 = 0xFE;

/// A transfer of one of OpenBSD's drivers. `short`: bytes that arrived, once
/// a control request's data stage has ended early.
struct BsdXfer { uid: u32, slot: u8, dci: u8, cookie: usize, trbs: Vec<(u64, u32)>, len: u32, short: Option<u32> }

/// A usbfs request block in flight or completed
struct Urb {
    /// (`uptr` 0: a program waits in the system call; `narrow`: it is a 32-bit one)
    key: usize, uptr: u64, narrow: bool, slot: u8, dci: u8, ep: u8, ty: u8, flags: u32,
    ubuf: u64, len: usize, pages: Vec<u64>, trbs: Vec<(u64, u32)>, first: (u64, u32),
    done: bool, status: i32, actual: usize, seq: u64,
    /// the pieces of memory in their order, of at most 64 KiB; for the ring, once it has room
    /// (`waits`). The bytes, and whether a transfer ends with it
    parts: Vec<(u64, u32, bool)>, waits: bool,
    /// isochronous: the packets, and for each TRB which it is of
    packets: Vec<Packet>, of: Vec<u16>,
}
/// Memory of all of them together, and how many there are: programs may not fill the memory with them.
static URB_PAGES: AtomicUsize = AtomicUsize::new(0);
static URB_COUNT: AtomicUsize = AtomicUsize::new(0);
const URB_PAGES_MAX: usize = (64 << 20) / 4096;
const URB_COUNT_MAX: usize = 4096;
impl Drop for Urb {
    fn drop(&mut self) {
        URB_COUNT.fetch_sub(1, Ordering::Relaxed);
        URB_PAGES.fetch_sub(self.pages.len(), Ordering::Relaxed);
        for p in self.pages.drain(..) { pmm::free(p); }
    }
}
struct Packet { len: u32, actual: u32, status: i32, done: bool }
/// More packets in one request are refused, as by Linux.
const MAX_PACKETS: usize = 128;
/// Work of usbfs on a ring at most; the rest waits its turn.
const RING_FULL: usize = RING_TRBS - 8;

/// Data that keeps coming in, for a driver of the kernel: every transfer goes
/// back to the ring when `sink` has seen what it brought (in the interrupt).
struct Stream { uid: u32, slot: u8, dci: u8, ep: u8, ring: Ring, iso: bool, burst: u32, mps: u32, size: usize,
    /// every how many transfers there is an interrupt
    every: usize,
    /// the buffer of each transfer, contiguous, and the pages they lie in
    bufs: Vec<u64>, pages: Vec<u64>,
    /// by position in the ring: transfer (0: none, else its number + 1) and bytes before this part
    at: Vec<(u16, u32)>,
    /// the transfers on the ring, oldest first
    order: VecDeque<u16>,
    side: Side }

/// Who takes what arrives (device, endpoint, the bytes), or gives what is to
/// be sent (fills in a transfer and returns its length).
#[derive(Clone, Copy)]
pub enum Side { In(fn(u32, u8, &[u8])), Out(fn(u32, u8, &mut [u8]) -> usize) }

/// How a stream is to run.
pub struct Way { pub ep: u8, pub iso: bool,
    /// bytes in a packet, packets more than one in a service interval (or a burst), bInterval
    pub mps: u32, pub burst: u8, pub int: u8,
    /// bytes in a transfer; transfers on their way; an interrupt every so many
    pub size: usize, pub count: usize, pub every: usize }

/// A mass storage interface: bulk-only, or with several commands at a time (`uas`, then the commands are in `lanes`)
#[allow(dead_code)]
struct Msc { id: u32, disk: Option<usize>, slot: u8, iface: u8, in_dci: u8, out_dci: u8, in_addr: u8, out_addr: u8, in_ring: Ring, out_ring: Ring, data: u64, cmd: u64, tag: u32, luns: u8, serial: String,
    /// endpoints that stand still after an error (by DCI)
    halted: u32,
    /// The command that goes on by itself.
    job: Option<Job>,
    /// largest packet out and in
    mps: [usize; 2],
    /// Commands in a row that never ended. The pipes have to be cleared after the last one. Large transfers
    /// are among them: from now on a page at a time. Its port has been reset for this.
    quiet: u8, stuck: bool, small: bool, anew: bool,
    uas: Option<Box<Uas>>, lanes: Vec<Lane> }
/// So many commands that never ended, and a disk gets no more of them until its port has been reset.
const QUIET: u8 = 4;
impl Msc {
    /// The command under way is given up.
    fn lost(&mut self) {
        let len = self.job.take().map_or(0, |j| j.len);
        (self.quiet, self.stuck) = (self.quiet.saturating_add(1), true);
        crate::klog!("usb: disk {}: a command with {} bytes does not end{}", self.id, len, if len > 4096 && !self.small { ": from now on it gets a page at a time" } else { "" });
        if len > 4096 { self.small = true; }
        if self.quiet == QUIET { crate::klog!("usb: disk {} does not answer any more", self.id); stir(); }
    }
    /// For how long to wait for a command (us).
    fn patience(&self, flush: bool) -> u64 { if self.quiet > 0 { 3_000_000 } else if flush { 60_000_000 } else { 10_000_000 } }
    fn dcis(&self) -> Vec<u8> { match &self.uas { Some(u) => u.dcis().collect(), None => alloc::vec![self.in_dci, self.out_dci] } }
    fn has(&self, dci: u8) -> bool { match &self.uas { Some(u) => u.dcis().any(|d| d == dci), None => self.in_dci == dci || self.out_dci == dci } }
    /// All its memory.
    fn pages(&self) -> Vec<u64> {
        let buf = |a: u64| (0..MSC_BUF / 4096).map(move |i| a + i as u64 * 4096);
        [self.in_ring.phys, self.out_ring.phys, self.cmd].into_iter().chain(buf(self.data)).chain(self.lanes.iter().skip(1).flat_map(|l| buf(l.data()))).chain(self.uas.iter().flat_map(|u| u.pages())).collect()
    }
}
/// A command: its stages follow each other as the controller reports them. `moved`: the bytes of data
/// that came or went; `td`: where on the ring its transfer begins, and how many TRBs it has; `again`:
/// the status was asked for a second time; `waited`: somebody sleeps until it is done.
struct Job { stage: Stage, len: usize, moved: usize, since: u64, read: bool, td: (usize, usize), again: bool, waited: bool }
#[derive(Clone, Copy, PartialEq)]
enum Stage { Command, Data, Status, Stall, Done(bool) }

#[allow(dead_code)]
struct Hc {
    index: usize,
    devs: Vec<Dev>,
    mscs: Vec<Msc>,
    mmio: u64,
    op: u64,
    rt: u64,
    db: u64,
    csz: usize,
    max_ports: u8,
    dcbaa: u64,
    /// the commands on their way, by the place of their TRB, and the event that ends each
    cmd: Ring, cmds: Vec<(u64, Option<Trb>)>,
    /// the control pipes by slot, and what is on them
    pipes: BTreeMap<u8, Pipe>, asks: Vec<Ask>,
    /// whoever holds the controllers now has nothing else locked, and may `nap`
    naps: bool,
    /// How the last command ended (0: it did not); a control request was taken back without the
    /// controller's saying so: it may still write to its memory.
    code: u32, lost: bool,
    ev_phys: u64,
    ev_idx: usize,
    ev_cycle: u32,
    kbds: Vec<Keyboard>,
    /// HID interfaces that are still to be opened for programs (device, interface)
    left: Vec<(u32, u8)>,
    port_dev: [u8; 256], fails: u8,
    pending_ports: Vec<u8>,
    later: Vec<Later>,
    /// our own ports: SuperSpeed, left alone after too many tries, the last failure
    usb3: [bool; 256], failed: [bool; 256], why: &'static str, whys: Vec<(u8, String)>,
    /// when every port is compared with what is known of it
    check_at: u64,
    /// pages of the device being set up, freed if that fails
    scratch: Vec<u64>,
    place: (u8, u8, u8),
    /// usbfs URBs, and the residual of the last control data stage
    urbs: Vec<Urb>, ctrl_resid: u32, urb_seq: u64,
    bsd: Vec<BsdXfer>,
    streams: Vec<Stream>,
    /// QEMU's controller: usb-net refuses a read while it has no frame and
    /// does not say when it has one, so waiting reads are asked for again
    /// at every tick (a doorbell changes nothing for a real controller)
    qemu: bool,
    pci: pci::PciDevice,
    /// pages the controller reads and writes for itself (scratchpads, event ring)
    own: Vec<u64>,
    /// asleep with the machine
    off: bool,
    /// a controller from before xHCI: this is what it has instead of registers and event ring
    old: Option<Box<super::oldusb::Old>>,
}
unsafe impl Send for Hc {}

/// A disk from before the suspend: found again by its serial number and its
/// size, or where it was if it has no number.
struct Kept { hc: usize, id: u32, disk: usize, serial: String, root: u8, route: u32, size: (u64, usize) }
static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

/// For OpenBSD's drivers: transfers that have ended (cookie, completion
/// code, bytes) and devices without a driver here (uid, speed; 0: gone).
static BSD_DONE: Mutex<VecDeque<(usize, u32, u32)>> = Mutex::new(VecDeque::new());
static BSD_DEVS: Mutex<VecDeque<(u32, u8)>> = Mutex::new(VecDeque::new());
/// devices to be found again (usb_needs_reattach)
static BSD_RESET: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static BSD_NEWS: AtomicBool = AtomicBool::new(false);
static UID: AtomicU32 = AtomicU32::new(1);
/// completion code of a transfer whose device is gone
const CODE_GONE: u32 = 255;

extern "C" { fn freetnu_usb_intr(); }

/// Tell the C side what has happened, with no lock of ours held.
fn bsd_news() { if BSD_NEWS.swap(false, Ordering::AcqRel) { unsafe { freetnu_usb_intr() } } }

/// (each in a box: it keeps its place while `nap` lets others at the list)
static HCS: Mutex<Vec<Box<Hc>>> = Mutex::new(Vec::new());

#[inline] fn r32(a: u64) -> u32 { unsafe { crate::arch::cpu::mmio_read(a as *const u32) } }
#[inline] fn w32(a: u64, v: u32) { unsafe { crate::arch::cpu::mmio_write(a as *mut u32, v) } }
#[inline] fn w64(a: u64, v: u64) { w32(a, v as u32); w32(a + 4, (v >> 32) as u32); }

/// Has the program that waits here been killed?
fn killed() -> bool { crate::kthread::can_sleep() && crate::proc::with_current(|p| p.kill.is_some()) }

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let start = pit::uptime_us();
    while pit::uptime_us() - start < ms * 1000 { if f() { return true; } core::hint::spin_loop(); }
    false
}

/// Probe every xHCI controller. Returns the number of keyboards found.
pub fn init() -> usize {
    if crate::cmdline_arg("noxhci").is_some() { crate::klog!("xhci: disabled by 'noxhci'"); return 0; }
    let mut devs: Vec<pci::PciDevice> = pci::DEVICES.lock().iter().filter(|d| d.class == 0x0C && d.subclass == 0x03 && matches!(d.prog_if, 0x00 | 0x10 | 0x20 | 0x30)).cloned().collect();
    if crate::cmdline_arg("nooldusb").is_some() { devs.retain(|d| d.prog_if == 0x30); }
    // the newest first: they hand on what is not for them
    devs.sort_by_key(|d| core::cmp::Reverse(d.prog_if));
    if devs.is_empty() { crate::klog!("xhci: this computer shows no USB controller"); }
    begin(devs)
}

/// Controllers that did not start, and why.
static LOST: Mutex<Vec<(pci::PciDevice, &'static str)>> = Mutex::new(Vec::new());
const NO_ROOM: &str = "no memory for it";
const NO_PLACE: &str = "the firmware gave it no address";

/// The devices without an address have one now (pciroom.rs).
pub fn again() {
    let mut devs = Vec::new();
    LOST.lock().retain(|(d, why)| { if *why == NO_PLACE { devs.push(*d); } *why != NO_PLACE });
    if !devs.is_empty() { begin(devs); }
}

fn begin(devs: Vec<pci::PciDevice>) -> usize {
    let mut total = 0;
    // Every controller is started (a laptop has a second one for its Type-C
    // ports, often the first in the list). Within a budget the ports are
    // looked at now: a keyboard may be needed; the others follow after boot.
    let budget: u64 = crate::cmdline_arg("xhci_budget").and_then(|v| v.parse().ok()).unwrap_or(2500);
    let mut new = Vec::new();
    for d in devs {
        match crate::guard::run("USB controller", || unsafe { Hc::start(&d) }).unwrap_or(Err("its driver failed")) {
            Ok(hc) => new.push((d, Box::new(hc))),
            Err(why) => { crate::klog!("xhci {:02x}:{:02x}.{}: does not start: {}", d.bus, d.dev, d.func, why); LOST.lock().push((d, why)); }
        }
    }
    // the ports have just been powered: what is plugged in shows after 100 ms
    if !new.is_empty() { crate::drivers::net::spin_ms(100); }
    let t1 = pit::uptime_ms();
    for (d, mut hc) in new {
        hc.index = HCS.lock().len();
        for p in 1..=hc.max_ports {
            if hc.port(p) & 1 == 0 { continue; }
            if pit::uptime_ms() - t1 > budget || RUNS.load(Ordering::Acquire) { hc.look_later(0, p, 0, 0); } else { hc.try_port(p, 0); }
        }
        // what hangs on the hubs among them (once: a device that fails is tried again later)
        while pit::uptime_ms() - t1 < budget && hc.later.iter().any(|l| l.hub != 0 && l.tries == 0) { hc.poll(); hc.service_later(); drop_wait(1); }
        if !hc.later.is_empty() { crate::klog!("xhci: {} port(s) are looked at again after boot", hc.later.len()); }
        total += hc.kbds.iter().filter(|k| !k.mouse).count();
        let (op, idx) = (hc.op, hc.index);
        if hc.old.is_some() {
            crate::drivers::irq::establish_intx(&d, "usb", crate::drivers::irq::Handler::C(old_irq), idx);
            if let Some(o) = &mut hc.old { o.listen(idx); }
            HCS.lock().push(hc);
            continue;
        }
        HCS.lock().push(hc);
        // event ring interrupts: keys and transfers are handled at once
        if crate::drivers::irq::request_msi(&d, "xhci", irq, idx).is_some() { w32(op, r32(op) | 4); } // USBCMD.INTE
    }
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !HCS.lock().is_empty() && !ONCE.swap(true, Ordering::AcqRel) { crate::kthread::spawn("usb", run); }
    stir();
    total
}

/// The thread "usb" sets devices up and lets them go: resets take their time, devices answer
/// when they like, and nobody else waits for that. The interrupt and the tick only write down what has
/// happened and wake it. Before it runs (the start of the system), `poll` does its work.
static RUNS: AtomicBool = AtomicBool::new(false);
static STIR: AtomicBool = AtomicBool::new(false);
/// The computer goes to sleep: the thread stops between two devices. It is in the middle of one.
static HOLD: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
fn stir() { if !STIR.swap(true, Ordering::AcqRel) { crate::kthread::kwakeup(&STIR as *const _ as usize); } }

fn run() {
    RUNS.store(true, Ordering::Release);
    loop {
        STIR.store(false, Ordering::Release);
        let mut due = 1000;
        if !HOLD.load(Ordering::Acquire) {
            BUSY.store(true, Ordering::Release);
            for i in 0.. {
                let mut hcs = HCS.lock();
                let Some(hc) = hcs.get_mut(i) else { break };
                if hc.off { continue; }
                hc.naps = true;
                let ok = crate::guard::run("USB controller", || hc.work()).is_some();
                // (`nap` gives the lock back before anything of ours goes on: it is held here in any case)
                hc.naps = false;
                if ok { due = due.min(hc.due()); } else { hc.failure(); }
            }
            nodes();
            hidraw::service();
            bsd_news();
            crate::guard::run("USB disks", || { anew(); disks(true) });
            let now = pit::uptime_ms();
            due = due.min(PENDING_MSC.lock().iter().map(|n| n.at.saturating_sub(now)).min().unwrap_or(1000));
            BUSY.store(false, Ordering::Release);
        }
        if !STIR.load(Ordering::Acquire) { crate::kthread::ksleep(&STIR as *const _ as usize, due.max(1), false); }
    }
}

/// Nothing is set up from now on, until `go_on`. False: a device takes too long. (By a thread, before the suspend.)
pub fn hold() -> bool {
    if !RUNS.load(Ordering::Acquire) { return true; }
    HOLD.store(true, Ordering::Release);
    let t = pit::uptime_ms();
    while BUSY.load(Ordering::Acquire) {
        if pit::uptime_ms() - t > 10_000 { go_on(); return false; }
        crate::kthread::ksleep(chan(0), 10, false);
    }
    true
}
pub fn go_on() { HOLD.store(false, Ordering::Release); stir(); }

/// MSI: the event ring has new entries.
fn irq(i: usize) {
    {
        let Some(mut hcs) = HCS.try_lock() else { return };
        let Some(hc) = hcs.get_mut(i).filter(|h| !h.off) else { return };
        w32(hc.op + 4, 1 << 3);                      // USBSTS.EINT
        w32(hc.rt + 0x20, r32(hc.rt + 0x20) | 1);    // IMAN.IP (IE kept)
        if crate::guard::run("USB controller", || hc.poll()).is_none() { hc.failure(); }
    }
    bsd_news();
}

/// The line of an older controller. Those that share it are asked in turn.
extern "C" fn old_irq(i: usize) -> i32 {
    if !crate::drivers::oldusb::heard(i) { return 0; }
    // (where the lock is taken, its holder or the next tick looks)
    if let Some(mut hcs) = HCS.try_lock() {
        if let Some(hc) = hcs.get_mut(i).filter(|h| !h.off) { if crate::guard::run("USB controller", || hc.poll()).is_none() { hc.failure(); } }
    }
    bsd_news();
    1
}

/// Called from the timer interrupt.
pub fn poll() {
    if let Some(mut hcs) = HCS.try_lock() {
        for hc in hcs.iter_mut() {
            if hc.off { continue; }
            if crate::guard::run("USB controller", || { hc.poll(); if !RUNS.load(Ordering::Relaxed) { hc.work(); } }).is_none() { hc.failure(); continue; }
            if hc.qemu { for x in hc.bsd.iter().filter(|x| x.dci > 1 && x.dci & 1 == 1) { w32(hc.db + 4 * x.slot as u64, x.dci as u32); } }
        }
    }
    // the lamps of the keyboards
    static SHOWN: AtomicU32 = AtomicU32::new(!0);
    let lamps = crate::drivers::keyboard::lamps() as u32;
    if SHOWN.swap(lamps, Ordering::Relaxed) != lamps { stir(); }
    bsd_news();
}

// PORTSC: connected, enabled, reset, power; connection changed, every change;
// the warm reset of SuperSpeed ports; what a write must leave as it is
const CCS: u32 = 1; const PED: u32 = 2; const PR: u32 = 1 << 4; const PP: u32 = 1 << 9; const CSC: u32 = 1 << 17;
const CHANGES: u32 = 0x00FE_0000; const WPR: u32 = 1 << 31; const KEEP: u32 = 0x0E00_C3E0;

impl Hc {
    /// Its code failed: the third time it is not called any more.
    fn failure(&mut self) {
        self.fails += 1;
        if self.fails >= 3 { self.off = true; crate::klog!("xhci: {:02x}:{:02x}.{} is left alone from now on", self.place.0, self.place.1, self.place.2); }
    }

    fn new(d: &pci::PciDevice, (mmio, op, rt, db): (u64, u64, u64, u64), csz: usize, max_ports: u8, dcbaa: u64, cmd: Ring, ev: u64, usb3: [bool; 256], own: Vec<u64>, old: Option<Box<super::oldusb::Old>>) -> Hc {
        Hc { index: 0, devs: Vec::new(), mscs: Vec::new(), mmio, op, rt, db, csz, max_ports, dcbaa, cmd, cmds: Vec::new(), left: Vec::new(), pipes: BTreeMap::new(), asks: Vec::new(), naps: false, code: 0, lost: false, ev_phys: ev, ev_idx: 0, ev_cycle: 1, kbds: Vec::new(), port_dev: [0; 256], fails: 0, pending_ports: Vec::new(), later: Vec::new(), usb3, failed: [false; 256], why: "", whys: Vec::new(), check_at: 0, scratch: Vec::new(), place: (d.bus, d.dev, d.func), urbs: Vec::new(), ctrl_resid: 0, urb_seq: 0, bsd: Vec::new(), streams: Vec::new(), qemu: d.vendor == 0x1b36 && d.device == 0x000d, pci: *d, own, off: false, old }
    }

    /// One of the controllers from before xHCI (oldusb.rs).
    fn start_old(d: &pci::PciDevice) -> Result<Hc, &'static str> {
        let old = crate::drivers::oldusb::Old::start(d)?;
        let (dcbaa, cmd) = (pmm::alloc_zeroed().ok_or(NO_ROOM)?, Ring::new().ok_or(NO_ROOM)?);
        let own = alloc::vec![dcbaa, cmd.phys];
        Ok(Hc::new(d, (0, 0, 0, 0), 32, old.ports, dcbaa, cmd, 0, [false; 256], own, Some(Box::new(old))))
    }

    unsafe fn start(d: &pci::PciDevice) -> Result<Hc, &'static str> {
        // awake, with the address the firmware gave it (D3 to D0 may lose it)
        let bars = [pci::read32(d.bus, d.dev, d.func, 0x10), pci::read32(d.bus, d.dev, d.func, 0x14)];
        if super::gpu::power_state(d).unwrap_or(0) != 0 {
            super::gpu::set_power(d, 0);
            crate::drivers::net::spin_ms(10);
            if pci::read32(d.bus, d.dev, d.func, 0x10) & !0xF != bars[0] & !0xF { for i in 0..2 { pci::write32(d.bus, d.dev, d.func, 0x10 + 4 * i as u8, bars[i]); } }
        }
        if d.prog_if != 0x30 { return Hc::start_old(d); }
        // Series 7 to 9 chipsets give their ports to the USB 2 controllers
        // until told otherwise: SuperSpeed on, then the USB 2 lines over here
        if d.vendor == 0x8086 && matches!(d.device, 0x1e31 | 0x8c31 | 0x9c31 | 0x8cb1 | 0x9cb1) {
            for (to, can) in [(0xD8, 0xDC), (0xD0, 0xD4)] { pci::write32(d.bus, d.dev, d.func, to, pci::read32(d.bus, d.dev, d.func, can)); }
        }
        // enable memory space + bus mastering
        let cmd = pci::read32(d.bus, d.dev, d.func, 0x04);
        pci::write32(d.bus, d.dev, d.func, 0x04, cmd | 0x6);
        let bar0 = pci::read32(d.bus, d.dev, d.func, 0x10);
        let mut base = (bar0 & !0xF) as u64;
        if bar0 & 0x6 == 0x4 { base |= (pci::read32(d.bus, d.dev, d.func, 0x14) as u64) << 32; }
        if base == 0 { return Err(NO_PLACE); }
        map_phys(base, 0x10000, true);
        let mmio = phys_to_virt(base) as u64;
        if r32(mmio) == !0 { return Err("its registers do not answer"); }
        let caplen = (r32(mmio) & 0xFF) as u64;
        let hcs1 = r32(mmio + 4);
        let hcs2 = r32(mmio + 8);
        let hcc1 = r32(mmio + 0x10);
        let max_slots = (hcs1 & 0xFF) as u8;
        let max_ports = (hcs1 >> 24) as u8;
        let csz = if hcc1 & 4 != 0 { 64 } else { 32 };
        let op = mmio + caplen;
        let rt = mmio + (r32(mmio + 0x18) & !0x1F) as u64;
        let db = mmio + (r32(mmio + 0x14) & !0x3) as u64;
        map_phys(base, (rt - mmio).max(db - mmio) + 0x1000, true);

        // BIOS -> OS handoff (USB Legacy Support capability)
        let mut xecp = ((hcc1 >> 16) & 0xFFFF) as u64 * 4;
        let mut usb3 = [false; 256];
        while xecp != 0 {
            let cap = mmio + xecp;
            let v = r32(cap);
            if v & 0xFF == 1 {
                w32(cap, v | (1 << 24));
                let ok = wait(|| r32(cap) & (1 << 16) == 0, 1000);
                w32(cap + 4, r32(cap + 4) & 0xFFFF_1FEE); // disable SMIs
                crate::klog!("xhci: BIOS handoff {}", if ok { "complete" } else { "timed out (forced)" });
            } else if v & 0xFF == 2 { // Supported Protocol: which ports are SuperSpeed
                let r = r32(cap + 8);
                for p in (r & 0xFF)..((r & 0xFF) + (r >> 8 & 0xFF)).min(256) { usb3[p as usize] = v >> 24 >= 3; }
            }
            let next = (v >> 8) & 0xFF;
            xecp = if next == 0 { 0 } else { xecp + next as u64 * 4 };
        }

        // stop + reset
        w32(op, r32(op) & !1);
        wait(|| r32(op + 4) & 1 != 0, 100);
        w32(op, r32(op) | 2);
        pit::udelay(1000); // Intel's may hang the machine when read sooner
        if !wait(|| r32(op) & 2 == 0 && r32(op + 4) & (1 << 11) == 0, 1000) { return Err("it does not come out of its reset"); }

        w32(op + 0x38, max_slots as u32);
        let mut own = Vec::new();
        let dcbaa = pmm::alloc_zeroed().ok_or(NO_ROOM)?;
        own.push(dcbaa);
        let sp = (((hcs2 >> 21) & 0x1F) << 5) | ((hcs2 >> 27) & 0x1F);
        if sp > 0 {
            let arr = pmm::alloc_zeroed().ok_or(NO_ROOM)?;
            own.push(arr);
            for i in 0..sp.min(512) as usize {
                let pg = pmm::alloc_zeroed().ok_or(NO_ROOM)?;
                own.push(pg);
                *(phys_to_virt(arr) as *mut u64).add(i) = pg;
            }
            *(phys_to_virt(dcbaa) as *mut u64) = arr;
        }
        w64(op + 0x30, dcbaa);
        let cmd_ring = Ring::new().ok_or(NO_ROOM)?;
        w64(op + 0x18, cmd_ring.phys | 1);

        // event ring (one segment) for interrupter 0
        let ev = pmm::alloc_contig(EV_TRBS / 256).ok_or(NO_ROOM)?;
        let erst = pmm::alloc_zeroed().ok_or(NO_ROOM)?;
        own.push(erst);
        own.push(cmd_ring.phys);
        for i in 0..EV_TRBS / 256 { own.push(ev + i as u64 * 4096); }
        let e = phys_to_virt(erst) as *mut u64;
        *e = ev;
        *(e.add(1)) = EV_TRBS as u64;
        let ir = rt + 0x20;
        w32(ir + 0x08, 1);
        w64(ir + 0x18, ev);
        w64(ir + 0x10, erst);
        w32(ir, r32(ir) | 2); // IE (we still poll)

        w32(op, r32(op) | 1); // run
        if !wait(|| r32(op + 4) & 1 == 0, 1000) { return Err("it does not run"); }
        for p in 0..max_ports as u64 { let a = op + 0x400 + 0x10 * p; let v = r32(a); if v & PP == 0 { w32(a, v & KEEP | PP); } }
        crate::klog!("xhci {:02x}:{:02x}.{}: xHCI {}.{}, {} ports, {} slots, {}-byte contexts",
            d.bus, d.dev, d.func, r32(mmio) >> 24, (r32(mmio) >> 16) & 0xFF, max_ports, max_slots, csz);
        Ok(Hc::new(d, (mmio, op, rt, db), csz, max_ports, dcbaa, cmd_ring, ev, usb3, own, None))
    }

    fn port(&self, p: u8) -> u32 { if let Some(o) = &self.old { o.port(p) } else { r32(self.op + 0x400 + 0x10 * (p as u64 - 1)) } }
    fn set_port(&mut self, p: u8, v: u32) { if let Some(o) = &mut self.old { o.set_port(p, v) } else { w32(self.op + 0x400 + 0x10 * (p as u64 - 1), v) } }

    /// There is something on the ring of an endpoint.
    fn bell(&mut self, slot: u8, dci: u8) { if let Some(o) = &mut self.old { o.bell(slot, dci); } else { w32(self.db + 4 * slot as u64, dci as u32); } }

    fn next_event(&mut self) -> Option<Trb> {
        if let Some(o) = &mut self.old { if o.events.is_empty() { o.poll(); } return o.events.pop_front(); }
        let p = phys_to_virt(self.ev_phys + (self.ev_idx * 16) as u64) as *const Trb;
        if unsafe { read_volatile(&(*p)[3]) } & 1 != self.ev_cycle { return None; }
        // (the rest of it is not read before the bit that says it is there)
        crate::arch::cpu::dma_mb();
        let t = unsafe { read_volatile(p) };
        self.ev_idx += 1;
        if self.ev_idx == EV_TRBS { self.ev_idx = 0; self.ev_cycle ^= 1; }
        w64(self.rt + 0x20 + 0x18, (self.ev_phys + (self.ev_idx * 16) as u64) | 8);
        Some(t)
    }

    fn handle_async(&mut self, t: Trb) {
        let ty = (t[3] >> 10) & 0x3F;
        match ty {
            EV_TRANSFER => {
                let slot = (t[3] >> 24) as u8;
                let ep = ((t[3] >> 16) & 0x1F) as u8;
                if let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot && d.int_dci == ep && d.kind == Kind::Hub) {
                    match t[2] >> 24 { 1 | 13 => { d.int_changed = true; d.int_errs = 0; } 26 | 27 => {} _ => { d.int_failed = true; d.int_errs = d.int_errs.saturating_add(1); } }
                    stir();
                    return;
                }
                if ep == 1 { if !self.bsd_event(slot, 1, t) { self.ask_event(slot, t); } return; }
                if self.stream_event(slot, ep, t) || self.bsd_event(slot, ep, t) || self.urb_event(slot, ep, t) || self.job_event(slot, ep, t) { return; }
                if let Some(i) = self.kbds.iter().position(|k| k.slot == slot && k.out.as_ref().is_some_and(|o| o.dci == ep)) {
                    let Some(o) = &mut self.kbds[i].out else { return };
                    o.busy = o.busy.saturating_sub(1);
                    if t[2] >> 24 == 1 { if let Some(m) = o.next.take() { self.say(i, &m); } }
                    return;
                }
                if let Some(i) = self.kbds.iter().position(|k| k.slot == slot && k.dci == ep) {
                    let code = t[2] >> 24;
                    if matches!(code, 26 | 27) { return; } // stopped by us
                    if code != 1 && code != 13 {
                        // the endpoint is halted: service_hid() starts it again
                        let k = &mut self.kbds[i];
                        k.again = Some(pit::uptime_ms() + (5 << k.errs.min(6)));
                        k.errs = k.errs.saturating_add(1);
                        stir();
                        return;
                    }
                    let k = &mut self.kbds[i];
                    k.errs = 0;
                    let n = k.len - ((t[2] & 0xFF_FFFF) as usize).min(k.len);
                    // (the page is ours until it is on the ring again)
                    let r = unsafe { core::slice::from_raw_parts(phys_to_virt(k.buf_phys) as *const u8, n) };
                    if let Some(raw) = &k.raw { raw.input(r); }
                    if k.only {} else if k.h.whole() { if let Some(m) = k.h.report(r) { self.say(i, &m); } } else {
                        let rep: [u8; 8] = unsafe { read_volatile(phys_to_virt(k.buf_phys) as *const [u8; 8]) };
                        if k.mouse { k.h.boot_mouse(rep, n); } else { k.h.boot(rep); }
                    }
                    let k = &mut self.kbds[i];
                    k.ring.push([k.buf_phys as u32, (k.buf_phys >> 32) as u32, k.len as u32, (TRB_NORMAL << 10) | (1 << 5)]);
                    self.bell(slot, ep);
                }
            }
            EV_PORT_CHANGE => {
                let port = (t[0] >> 24) as u8;
                if !self.pending_ports.contains(&port) { self.pending_ports.push(port); }
                stir();
            }
            EV_CMD_COMPLETE => {
                let at = t[0] as u64 | (t[1] as u64) << 32;
                if let Some(c) = self.cmds.iter_mut().find(|c| c.0 == at) { c.1 = Some(t); crate::kthread::kwakeup(chan(at / 16)); }
            }
            _ => {}
        }
    }

    fn poll(&mut self) {
        let mut n = 0;
        while let Some(t) = self.next_event() { self.handle_async(t); n += 1; if n > EV_TRBS { break; } }
        // software typematic repeat
        for k in self.kbds.iter_mut() { k.h.repeat(); }
    }

    /// What there is to do for devices that come, go or fail: by the thread (see `run`).
    fn work(&mut self) {
        // hot-plug: (dis)connections reported by port status change events
        while let Some(p) = self.pending_ports.pop() { if p != 0 && p <= self.max_ports { self.port_changed(p); } }
        self.service_hubs();
        self.service_later();
        while !self.left.is_empty() {
            let (uid, iface) = self.left.remove(0);
            if let Err(e) = self.hid_attach(uid, iface) { crate::klog!("usb: interface {} of a device: no file for its reports ({})", iface, e); }
        }
        self.service_hid();
        self.service_resets();
    }
    /// In how many milliseconds there is more of it, if nothing happens before.
    fn due(&self) -> u64 {
        let now = pit::uptime_ms();
        let keys = self.kbds.iter().flat_map(|k| [k.again, k.idle.map(|i| i.1)]).flatten();
        self.later.iter().map(|l| l.at).chain(keys).chain([self.check_at]).min().unwrap_or(now).saturating_sub(now)
    }

    /// Let go of the controllers and sleep, until `kwakeup(chan)` or for `ms`. False: this is no
    /// place to sleep (the tick, the start of the system, or whoever called holds more than the
    /// controllers). Afterwards everything may be different but the list of devices of this
    /// controller, and that only for the thread that changes it (`work`).
    #[inline(never)]
    fn nap(&mut self, chan: usize, ms: u64) -> bool {
        if !self.naps || !crate::kthread::can_sleep() { return false; }
        self.naps = false;
        // (the guard is on the stack of whoever called; we hold the lock, and take it again for them)
        unsafe { HCS.force_unlock(); }
        crate::kthread::ksleep(chan, ms.max(1), false);
        core::mem::forget(HCS.lock());
        core::hint::black_box(self).naps = true;
        true
    }
    /// Nothing for `ms` milliseconds.
    fn rest(&mut self, ms: u64) {
        let end = pit::uptime_us() + ms * 1000;
        loop {
            let now = pit::uptime_us();
            if now >= end { return; }
            if !self.nap(chan(0), (end - now).div_ceil(1000)) { core::hint::spin_loop(); }
        }
    }
    /// Until `f` says so, for at most `ms`. Whether it did.
    fn until(&mut self, ms: u64, mut f: impl FnMut(&mut Hc) -> bool) -> bool {
        let start = pit::uptime_us();
        loop {
            if f(self) { return true; }
            if pit::uptime_us() - start >= ms * 1000 { return false; }
            if !self.nap(chan(0), 2) { core::hint::spin_loop(); }
        }
    }

    fn command(&mut self, t: Trb) -> Option<Trb> { self.command_for(t, 150, false) }
    /// A command, and its event. `slow`: a device has a say in it, so there may be time for a nap.
    fn command_for(&mut self, t: Trb, ms: u64, slow: bool) -> Option<Trb> {
        self.code = 0;
        let at = self.cmd.push(t);
        self.cmds.push((at, None));
        crate::arch::cpu::dma_mb();
        if let Some(o) = &mut self.old { o.command(t, at); } else { w32(self.db, 0); }
        let start = pit::uptime_us();
        let ev = loop {
            // (not there: the controller was started anew meanwhile)
            let i = self.cmds.iter().position(|c| c.0 == at)?;
            if let Some(ev) = self.cmds[i].1 { self.cmds.swap_remove(i); break ev; }
            // (one that waits for a device keeps those behind it waiting)
            let ms = if self.cmds.iter().any(|c| c.0 != at && c.1.is_none()) { ms.max(1500) } else { ms };
            if pit::uptime_us() - start >= ms * 1000 { self.cmds.swap_remove(i); return None; }
            if let Some(t) = self.next_event() { self.handle_async(t); continue; }
            if !slow || !self.nap(chan(at / 16), 20) { core::hint::spin_loop(); }
        };
        self.code = ev[2] >> 24;
        if self.code != 1 {
            // (an endpoint that is to stop and has stopped by itself: nothing is wrong)
            let k = (t[3] >> 10) & 0x3F;
            if (k, self.code) != (15, 19) { crate::klog!("xhci: command {} failed (code {})", k, self.code); }
            return None;
        }
        Some(ev)
    }

    /// A control request up to its end. `ctrl_resid`: how much of the data did not come.
    fn control(&mut self, slot: u8, req: [u8; 8], buf: u64, len: u16) -> bool { let ms = if self.naps { 1000 } else { 300 }; self.control_for(slot, req, buf, len, ms).is_ok() }
    /// The same for as long as `ms` (or until the program that waits is killed), and what went wrong.
    fn control_for(&mut self, slot: u8, req: [u8; 8], buf: u64, len: u16, ms: u64) -> Result<(), i64> {
        let id = self.ask(slot, req, buf, len, None).ok_or(-19i64)?;
        let start = pit::uptime_us();
        loop {
            // (the device can go while we sleep, and what was asked of it goes with it)
            let a = self.asks.iter().position(|a| a.id == id).ok_or(-19i64)?;
            if let Some(code) = self.asks[a].end {
                self.ctrl_resid = self.asks.remove(a).left;
                self.mend(slot);
                return match code { 1 => Ok(()), 3 => Err(-75), 6 => Err(-32), _ => Err(-71) };
            }
            // (one before it failed, and whoever asked for that has not seen it yet)
            self.mend(slot);
            let gone = (pit::uptime_us() - start) / 1000;
            let killed = self.naps && killed();
            if gone >= ms || killed { if self.unask(id) { return Err(if killed { -4 } else { -110 }); } continue; }
            if let Some(t) = self.next_event() { self.handle_async(t); continue; }
            if !self.nap(chan(id), (ms - gone).min(100)) { core::hint::spin_loop(); }
        }
    }

    /// Put a control request on the pipe of a device. Its number; None: there is no such device.
    fn ask(&mut self, slot: u8, req: [u8; 8], buf: u64, len: u16, urb: Option<u64>) -> Option<u64> {
        self.mend(slot);
        let ring = &mut self.pipes.get_mut(&slot)?.ring;
        let w = |i: usize| u32::from_le_bytes([req[i], req[i + 1], req[i + 2], req[i + 3]]);
        let input = req[0] & 0x80 != 0;
        let trt = if len == 0 { 0 } else if input { 3 } else { 2 };
        let mut trbs = alloc::vec![ring.push([w(0), w(4), 8, (TRB_SETUP << 10) | (1 << 6) | (trt << 16)])];
        // (IN data: interrupt on short packet, for the length actually returned)
        if len > 0 { trbs.push(ring.push([buf as u32, (buf >> 32) as u32, len as u32, (TRB_DATA << 10) | if input { (1 << 16) | (1 << 2) } else { 0 }])); }
        trbs.push(ring.push([0, 0, 0, (TRB_STATUS << 10) | (1 << 5) | if input && len > 0 { 0 } else { 1 << 16 }]));
        let id = ASK.fetch_add(1, Ordering::Relaxed);
        self.asks.push(Ask { id, slot, trbs, left: 0, end: None, urb });
        crate::arch::cpu::dma_mb();
        self.bell(slot, 1);
        Some(id)
    }
    /// An event of a control pipe. Only the status stage interrupts on success; an error of any
    /// stage (a STALL halts the pipe) ends the request early.
    fn ask_event(&mut self, slot: u8, t: Trb) {
        let (ptr, code) = (t[0] as u64 | (t[1] as u64) << 32, t[2] >> 24);
        if matches!(code, 26..=28) { return; } // stopped by us
        let ok = matches!(code, 1 | 13);
        if !ok { if let Some(p) = self.pipes.get_mut(&slot) { p.halted = true; } }
        let mine = |a: &Ask| a.slot == slot && a.end.is_none();
        // (an error that names no TRB is of the oldest)
        let Some(i) = self.asks.iter().position(|a| mine(a) && a.trbs.contains(&ptr)).or_else(|| self.asks.iter().position(|a| mine(a) && !ok)) else { return };
        let a = &mut self.asks[i];
        // (the data stage speaks up only when it was short; not every controller calls it so)
        if ok && a.trbs.last() != Some(&ptr) { a.left = t[2] & 0xFF_FFFF; return; }
        a.end = Some(if ok { 1 } else { code });
        crate::kthread::kwakeup(chan(a.id));
        if a.urb.is_some() {
            let a = self.asks.remove(i);
            self.urb_answered(&a);
            self.mend(slot);
        }
    }
    /// A control pipe that stands still after an error goes on, with what is behind the request that failed.
    fn mend(&mut self, slot: u8) {
        let Some(p) = self.pipes.get_mut(&slot).filter(|p| p.halted) else { return };
        p.halted = false;
        let _ = self.command([0, 0, 0, (TRB_RESET_EP << 10) | (1 << 16) | ((slot as u32) << 24)]);
        self.pipe_on(slot);
    }
    /// A control pipe that is stopped goes on with the oldest request on it.
    fn pipe_on(&mut self, slot: u8) {
        let Some(p) = self.pipes.get(&slot) else { return };
        let asked = self.asks.iter().filter(|a| a.slot == slot && a.end.is_none()).map(|a| a.trbs[0]);
        let first = asked.chain(self.bsd.iter().filter(|x| x.slot == slot && x.dci == 1).map(|x| x.trbs[0].0)).max_by_key(|at| p.ring.back(*at));
        // (with the cycle bit it was given)
        let deq = first.map_or(p.ring.next(), |at| at | (unsafe { read_volatile((phys_to_virt(at) as *const u32).add(3)) } & 1) as u64);
        let _ = self.command([deq as u32, (deq >> 32) as u32, 0, (TRB_SET_TR_DEQ << 10) | (1 << 16) | ((slot as u32) << 24)]);
        if first.is_some() { self.bell(slot, 1); }
    }
    /// Take back a control request: the controller has let go of its memory then. False: it has just ended.
    fn unask(&mut self, id: u64) -> bool {
        let Some(slot) = self.asks.iter().find(|a| a.id == id).map(|a| a.slot) else { return true };
        let _ = self.command([0, 0, 0, (15 << 10) | (1 << 16) | ((slot as u32) << 24)]); // Stop Endpoint
        let lost = self.code == 0;
        let Some(i) = self.asks.iter().position(|a| a.id == id) else { return true };
        let ended = self.asks[i].end.is_some();
        if !ended { let a = self.asks.remove(i); blank(a.trbs.iter().copied()); self.lost |= lost && a.trbs.len() > 2; }
        if !self.pipes.get(&slot).is_some_and(|p| p.halted) { self.pipe_on(slot); }
        !ended
    }

    /// Recover a halted endpoint: Reset Endpoint, then let it go on at `deq`
    /// (Ring::next: the TRBs of the failed transfer are skipped)
    fn reset_ep(&mut self, slot: u8, dci: u8, deq: u64) {
        let _ = self.command([0, 0, 0, (TRB_RESET_EP << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]);
        let _ = self.command([deq as u32, (deq >> 32) as u32, 0, (TRB_SET_TR_DEQ << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]);
    }

    fn ctx(&self, base: u64, idx: usize) -> *mut u32 { phys_to_virt(base + (idx * self.csz) as u64) as *mut u32 }

    /// Look at a port in `ms` milliseconds.
    fn look_later(&mut self, hub: u8, port: u8, ms: u64, tries: u8) {
        self.later.retain(|l| (l.hub, l.port) != (hub, port));
        self.later.push(Later { hub, port, at: pit::uptime_ms() + ms, tries });
    }

    /// Something happened on one of our own ports (or it is just checked).
    fn port_changed(&mut self, p: u8) {
        let before = self.port(p);
        // A port with any change bit still set reports nothing new: all of
        // them go, and those that come while they are cleared.
        let mut sc = before;
        for _ in 0..4 { if sc & CHANGES == 0 { break; } self.set_port(p, sc & KEEP | sc & CHANGES); sc = self.port(p); }
        let (i, plugged) = (p as usize, before & CSC != 0);
        if self.port_dev[i] != 0 && (sc & CCS == 0 || plugged) {
            let slot = core::mem::take(&mut self.port_dev[i]);
            let (id, lived) = self.devs.iter().find(|d| d.slot == slot).map_or(((0, 0), 0), |d| (d.id(), pit::uptime_ms() - d.born));
            self.remove(slot);
            crate::klog!("usb: device {:04x}:{:04x} on port {} disconnected after {}.{} s", id.0, id.1, p, lived / 1000, lived / 100 % 10);
        }
        if sc & CCS == 0 {
            self.later.retain(|l| (l.hub, l.port) != (0, p));
            self.failed[i] = false;
            // a SuperSpeed link that gave up (Inactive, Compliance) stays so until a warm reset
            if self.usb3[i] && matches!(sc >> 5 & 0xF, 6 | 10) { self.set_port(p, sc & KEEP | WPR); }
            return;
        }
        if plugged { self.failed[i] = false; }
        if self.port_dev[i] == 0 && !self.failed[i] && (plugged || !self.later.iter().any(|l| (l.hub, l.port) == (0, p))) { self.look_later(0, p, 100, 0); }
    }

    fn try_port(&mut self, p: u8, tries: u8) {
        let i = p as usize;
        if self.port_dev[i] != 0 || self.port(p) & CCS == 0 { return; }
        self.why = "";
        if self.probe_port(p, tries) { self.whys.retain(|w| w.0 != p); return; }
        if self.port(p) & CCS == 0 { return; } // pulled out meanwhile
        let sc = self.port(p);
        self.whys.retain(|w| w.0 != p);
        self.whys.push((p, String::from(self.why)));
        if tries + 1 < TRIES { self.look_later(0, p, 200 << tries, tries + 1); }
        else { self.failed[i] = true; crate::klog!("usb: port {}: the device does not work after {} tries: {} (status {:08x})", p, TRIES, self.why, sc); }
    }

    /// Reset a port and set up the device on it.
    fn probe_port(&mut self, port: u8, tries: u8) -> bool {
        let sc = self.port(port);
        let link = sc >> 5 & 0xF;
        let ss = self.usb3[port as usize];
        // the third time: off and on again, as if it had been pulled out
        if tries == 3 {
            self.set_port(port, sc & KEEP & !PP);
            self.rest(150);
            let v = self.port(port); self.set_port(port, v & KEEP | PP);
            self.until(500, |h| h.port(port) & CCS != 0);
            self.rest(100);
        }
        // USB 3 ports enable themselves; USB 2 ports need a reset
        if sc & PED == 0 || link != 0 || tries > 0 {
            let warm = ss && (tries > 0 || matches!(link, 6 | 10));
            let v = self.port(port);
            self.set_port(port, v & KEEP | if warm { WPR } else { PR });
            if !self.until(300, |h| { let v = h.port(port); v & (1 << 21) != 0 && v & PR == 0 }) { self.why = "the port does not finish its reset"; }
            // recovery: 10 ms are the rule, not every device keeps to it
            self.rest(15 + 35 * tries.min(2) as u64);
        }
        let sc = self.port(port);
        self.set_port(port, sc & KEEP | sc & CHANGES);
        if sc & (CCS | PED) != CCS | PED { if self.why.is_empty() { self.why = "the port is not enabled after the reset"; } return false; }
        let speed = match sc >> 10 & 0xF { 0 => if ss { 4 } else { 1 }, v => v };
        match self.enumerate(port, 0, 0, speed, 0, 0, (0, 0)) { Some(slot) => { self.port_dev[port as usize] = slot; true } None => false }
    }

    /// One port per tick, so the system never stands still for long.
    fn service_later(&mut self) {
        let now = pit::uptime_ms();
        if now >= self.check_at {
            // an event may have been missed: compare the ports with what is known
            self.check_at = now + 1000;
            for p in 1..=self.max_ports {
                let sc = self.port(p);
                let have = self.port_dev[p as usize] != 0;
                if sc & CSC != 0 || (sc & CCS != 0) != have && !(self.failed[p as usize] && sc & CCS != 0) { self.port_changed(p); }
            }
        }
        let Some(i) = self.later.iter().position(|l| l.at <= now) else { return };
        let l = self.later.swap_remove(i);
        if l.hub == 0 { self.try_port(l.port, l.tries); return; }
        let Some(i) = self.devs.iter().position(|d| d.slot == l.hub) else { return };
        self.hub_try(self.devs[i].slot, l.port, l.tries);
    }

    /// A control request without data to a device that is set up.
    fn request(&mut self, slot: u8, req: [u8; 8]) -> bool { self.request_data(slot, req, 0, 0) }
    fn request_data(&mut self, slot: u8, req: [u8; 8], buf: u64, len: u16) -> bool {
        self.control(slot, req, buf, len)
    }

    /// Keyboards and pointers: start endpoints again that an error has
    /// stopped, and light the lamps.
    fn service_hid(&mut self) {
        let now = pit::uptime_ms();
        let lamps = crate::drivers::keyboard::lamps();
        for i in 0..self.kbds.len() {
            let Some(k) = self.kbds.get_mut(i) else { return };
            let (slot, dci, addr, errs) = (k.slot, k.dci, k.addr, k.errs);
            if k.again.is_some_and(|t| t <= now) {
                k.again = None;
                if errs >= 8 { k.errs = 0; self.restart(slot); return; }
                let deq = k.ring.next();
                self.reset_ep(slot, dci, deq);
                self.request(slot, [0x02, 1, 0, 0, addr, 0, 0, 0]); // CLEAR_FEATURE(HALT): both sides start at DATA0
                let Some(k) = self.kbds.iter_mut().find(|k| (k.slot, k.dci) == (slot, dci)) else { return };
                k.ring.push([k.buf_phys as u32, (k.buf_phys >> 32) as u32, k.len as u32, (TRB_NORMAL << 10) | (1 << 5)]);
                self.bell(slot, dci);
                return;
            }
            if let Some((iface, _)) = k.idle.filter(|i| i.1 <= now) {
                k.idle = None;
                self.request(slot, [0x21, 0x0A, 0, 0, iface, 0, 0, 0]); // SET_IDLE 0: from now on only what changes
                return;
            }
            if let Some((iface, shown)) = k.leds.filter(|l| l.1 != lamps) {
                let _ = shown;
                k.leds = Some((iface, lamps));
                let Some(buf) = self.devs.iter().find(|d| d.slot == slot).map(|d| d.buf) else { continue };
                let (rid, d) = k.lamps.as_ref().and_then(|l| touchpad::lamps(l, lamps)).filter(|(_, d)| d.len() < 256).unwrap_or((0, alloc::vec![lamps]));
                unsafe { core::ptr::copy_nonoverlapping(d.as_ptr(), phys_to_virt(buf), d.len()); }
                self.request_data(slot, [0x21, 9, rid, 2, iface, 0, d.len() as u8, 0], buf, d.len() as u16); // SET_REPORT(output)
                return;
            }
        }
    }

    /// Set a device up from the start: its port is reset.
    fn restart(&mut self, slot: u8) {
        let Some(d) = self.devs.iter().find(|d| d.slot == slot) else { return };
        let (root, parent, pport) = (d.root, d.parent, d.pport);
        crate::klog!("usb: device in slot {} is started again", slot);
        self.remove(slot);
        // (tries = 1: a reset even where the port is enabled)
        if parent == 0 { self.port_dev[root as usize] = 0; self.look_later(0, root, 0, 1); }
        else if let Some(h) = self.devs.iter_mut().find(|d| d.slot == parent) { h.children[pport as usize] = 0; self.look_later(parent, pport, 0, 1); }
    }

    /// Address a new device and set it up by class. `route`/`depth`: its
    /// place below hubs; `tt`: the high-speed hub (slot, port) translating
    /// for a low/full-speed device.
    fn enumerate(&mut self, root: u8, route: u32, depth: u8, speed: u32, parent: u8, pport: u8, tt: (u8, u8)) -> Option<u8> {
        let speed_name = match speed { 1 => "full", 2 => "low", 3 => "high", 4 => "super", _ => "super+" };
        self.why = "the controller has no slot for it";
        let ev = self.command([0, 0, 0, TRB_ENABLE_SLOT << 10])?;
        self.why = "";
        let slot = (ev[3] >> 24) as u8;
        self.scratch.clear();
        let r = match crate::guard::run("USB device", || self.setup_device(slot, root, route, depth, speed, parent, pport, tt)) { Some(r) => r, None => { self.why = "its driver failed"; None } };
        let place = if route == 0 { alloc::format!("{}", root) } else { alloc::format!("{}.{:x}", root, route) };
        match r {
            Some(kind) => {
                let id = self.devs.last().map_or((0, 0), |d| d.id());
                crate::klog!("usb {}-{}: new {}-speed USB device {:04x}:{:04x}: {} (slot {})", self.index + 1, place, speed_name, id.0, id.1, kind, slot);
                Some(slot)
            }
            None => {
                crate::klog!("usb {}-{}: {}-speed device: {}", self.index + 1, place, speed_name, if self.why.is_empty() { "cannot be set up" } else { self.why });
                self.kbds.retain(|k| k.slot != slot);
                self.mscs.retain(|m| m.slot != slot);
                self.devs.retain(|d| d.slot != slot);
                self.pipes.remove(&slot);
                self.asks.retain(|a| a.slot != slot);
                let off = self.command([0, 0, 0, (TRB_DISABLE_SLOT << 10) | ((slot as u32) << 24)]).is_some();
                unsafe { *(phys_to_virt(self.dcbaa) as *mut u64).add(slot as usize) = 0; }
                let pages = core::mem::take(&mut self.scratch);
                if off { for p in pages { pmm::free(p); } }
                None
            }
        }
    }

    fn setup_device(&mut self, slot: u8, root: u8, route: u32, depth: u8, speed: u32, parent: u8, pport: u8, tt: (u8, u8)) -> Option<&'static str> {
        let out_ctx = self.page()?;
        unsafe { *(phys_to_virt(self.dcbaa) as *mut u64).add(slot as usize) = out_ctx; }
        let input = self.page()?;
        let ep0 = self.ring()?;
        let ep0_at = ep0.phys;
        self.pipes.insert(slot, Pipe { ring: ep0, halted: false });
        let mps: u32 = match speed { 2 => 8, 1 => 64, 3 => 64, _ => 512 };
        let slot_dw0 = route | (speed << 20) | (1 << 27);
        let slot_dw1 = (root as u32) << 16;
        let slot_dw2 = tt.0 as u32 | (tt.1 as u32) << 8;
        unsafe {
            *self.ctx(input, 0).add(1) = 0b11; // add slot + ep0
            let s = self.ctx(input, 1);
            *s = slot_dw0; *s.add(1) = slot_dw1; *s.add(2) = slot_dw2;
            let e = self.ctx(input, 2);
            *e.add(1) = (3 << 1) | (4 << 3) | (mps << 16);
            *e.add(2) = (ep0_at as u32) | 1;
            *e.add(3) = (ep0_at >> 32) as u32;
            *e.add(4) = 8;
        }
        self.why = "it does not take an address";
        self.command_for([input as u32, (input >> 32) as u32, 0, (TRB_ADDRESS_DEVICE << 10) | ((slot as u32) << 24)], 1000, true)?;
        self.rest(10); // it may take 2 ms to listen to its new address, some take more
        let buf = self.page()?;
        let bv = phys_to_virt(buf);
        let mut dev = Dev { uid: UID.fetch_add(1, Ordering::Relaxed), slot, root, route, depth, speed, parent, pport, tt, input, buf, kind: Kind::Other, audio: false, children: [0; 16], hub_ports: 0, hub_ss: false, int_ring: None, int_dci: 0, int_addr: 0, int_changed: false, int_errs: 0, int_failed: false,
            desc: Vec::new(), cfg_val: 0, ueps: Vec::new(), max_dci: 1, claims: Vec::new(), names: Default::default(), offered: false, born: pit::uptime_ms() };
        // device descriptor (first 8 bytes) to learn the real EP0 max packet size
        self.why = "it does not answer";
        let mut real_mps = None;
        for i in 0..3 {
            if i > 0 { self.rest(20); }
            if let Some(d) = self.descriptor(slot, 1, 0, 0, buf, 8) { real_mps = d.get(7).map(|m| *m as u32); }
            if real_mps.is_some() { break; }
        }
        let real_mps = real_mps?;
        if speed <= 3 && matches!(real_mps, 8 | 16 | 32 | 64) && real_mps != mps {
            unsafe {
                core::ptr::write_bytes(phys_to_virt(input), 0, 4096);
                *self.ctx(input, 0).add(1) = 0b10;
                *self.ctx(input, 2).add(1) = (3 << 1) | (4 << 3) | (real_mps << 16);
            }
            self.command([input as u32, (input >> 32) as u32, 0, (TRB_EVALUATE_CTX << 10) | ((slot as u32) << 24)])?;
        }
        // full device descriptor: identify WiFi adapters from the BSD tables
        self.why = "it does not say what it is";
        for i in 0..3 {
            if i > 0 { self.rest(20); }
            dev.desc = self.descriptor(slot, 1, 0, 0, buf, 18).filter(|d| d.len() == 18).unwrap_or_default();
            if !dev.desc.is_empty() { break; }
        }
        if dev.desc.is_empty() { return None; }
        let (dev_class, dev_proto) = (dev.desc[4], dev.desc[6]);
        crate::drivers::wlan::usb_device(dev.id().0, dev.id().1, root);
        // configuration descriptor (up to a page), and those of the others, for the programs that
        // choose one themselves (usbfs, sysfs)
        self.why = "it does not give its configuration";
        let mut cfg = Vec::new();
        for k in 0..dev.desc[17].clamp(1, 8) {
            let all = |h: &mut Hc| {
                let d = h.descriptor(slot, 2, k, 0, buf, 9)?;
                let n = u16::from_le_bytes([*d.get(2)?, *d.get(3)?]).clamp(9, 4096);
                h.descriptor(slot, 2, k, 0, buf, n).filter(|d| d.len() >= 9)
            };
            let Some(mut c) = all(self) else { if k == 0 { return None; } break };
            // (its length is what came of it: whoever goes from one to the next relies on it)
            let n = c.len() as u16;
            c[2..4].copy_from_slice(&n.to_le_bytes());
            dev.desc.extend_from_slice(&c);
            if k == 0 { cfg = c; }
        }
        let cfg_val = cfg[5];
        // interfaces we drive: HID boot keyboard/mouse, hub, mass storage (bulk-only SCSI)
        #[derive(Clone, Copy, PartialEq)] enum Want { None, Kbd, Mouse, Hub, Msc, Xbox }
        let mut want = Want::None;
        let mut in_sel = false; // parsing the endpoints of the chosen interface
        let mut iface = 0u8;
        let mut plain = false; // a disk that knows the bulk-only transport
        let mut eps: Vec<(u8, u8, u32, u8, u8)> = Vec::new(); // (address, attributes, max packet, interval, burst)
        let mut hids: Vec<HidIf> = Vec::new();
        let mut in_hid = false;
        // Microsoft's game controllers: (interface, which, endpoints in and out)
        let mut boxes: Vec<(u8, Xb, [Option<(u8, u32, u8)>; 2])> = Vec::new();
        let mut in_box = false;
        // Endpoints by DCI that an interface has already (0 is the control pipe): each is there once,
        // whatever the device says.
        let mut seen = 1u32 | 2;
        let mut i = 0;
        while i + 2 <= cfg.len() {
            let len = cfg[i] as usize;
            if len < 2 || i + len > cfg.len() { break; }
            if cfg[i + 1] == 5 && len >= 7 && (in_hid || in_box || in_sel) {
                let bit = 1 << ep_dci(cfg[i + 2]);
                if seen & bit != 0 || cfg[i + 2] & 0x70 != 0 { i += len; continue; }
                seen |= bit;
            }
            // every HID interface of the device: receivers and gaming mice have several
            match cfg[i + 1] {
                4 if len >= 9 => {
                    in_hid = cfg[i + 5] == 3 && cfg[i + 3] == 0;
                    let way = hiddev::xbox(cfg[i + 5], cfg[i + 6], cfg[i + 7]).filter(|_| cfg[i + 3] == 0);
                    in_box = way.is_some();
                    if let Some(w) = way { boxes.push((cfg[i + 2], w, [None; 2])); }
                    if in_hid { hids.push(HidIf::new(&cfg[i..i + len])); }
                }
                5 if len >= 7 && in_box && cfg[i + 3] & 3 == 3 => if let Some(b) = boxes.last_mut() {
                    let e = &mut b.2[(cfg[i + 2] & 0x80 == 0) as usize];
                    if e.is_none() { *e = Some((cfg[i + 2], (u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]) & 0x7FF) as u32, cfg[i + 6])); }
                },
                0x21 | 5 if in_hid => if let Some(h) = hids.last_mut() { h.take(&cfg[i..i + len]); },
                _ => {}
            }
            match cfg[i + 1] {
                4 if len >= 9 => {
                    let (c, sc, p) = (cfg[i + 5], cfg[i + 6], cfg[i + 7]);
                    let w = match (c, sc, p) {
                        (3, 1, 1) => Want::Kbd, (3, 1, 2) => Want::Mouse, (9, _, _) => Want::Hub,
                        (8, 6, 0x50 | 0x62) => Want::Msc, _ => Want::None,
                    };
                    // the first interface (alternate setting 0) we can drive wins; a hub device is only a hub
                    in_sel = want == Want::None && w != Want::None && cfg[i + 3] == 0 && (dev_class != 9 || w == Want::Hub);
                    if in_sel { want = w; iface = cfg[i + 2]; plain = p == 0x50; }
                }
                5 if len >= 7 && in_sel => {
                    eps.push((cfg[i + 2], cfg[i + 3] & 3, (u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]) & 0x7FF) as u32, cfg[i + 6], 0));
                }
                0x30 if len >= 6 && in_sel => { if let Some(e) = eps.last_mut() { e.4 = cfg[i + 2].min(15); } }
                _ => {}
            }
            i += len;
        }
        let audio = super::uaudio::is_audio(&cfg);
        // One that comes back again and again gets the least there is, and no driver.
        let fickle = FICKLE.lock().iter().find(|f| (f.root, f.route, f.id) == (root, route, dev.id()) && f.times >= 3 && pit::uptime_ms() < f.left + SOON).map(|f| f.times);
        if let Some(n) = fickle.filter(|n| *n == 3) {
            let id = dev.id();
            crate::klog!("usb: {:04x}:{:04x} on port {} has left {} times in a row soon after it came: from now on no driver touches it", id.0, id.1, root, n);
        }
        // Which configuration one gets that nobody here drives is for OpenBSD's drivers to say, of all
        // it has: a phone turns into something else with each, and some leave the bus for it.
        let theirs = want == Want::None && fickle.is_none() && hids.is_empty() && boxes.is_empty() && !audio && dev_class != 9 && !crate::drivers::uvc::is_camera(&cfg);
        if !theirs {
            self.why = "it does not take its configuration";
            if !self.control(slot, [0x00, 9, cfg_val, 0, 0, 0, 0, 0], 0, 0) { return None; }
            dev.cfg_val = cfg_val;
        }
        self.why = "its endpoints cannot be opened";
        boxes.retain(|b| b.2[0].is_some());
        if want == Want::None && dev_class != 9 && !boxes.is_empty() { want = Want::Xbox; }
        for k in 0..3 { let id = dev.desc[14 + k]; if id != 0 { match self.string(slot, id, buf) { Some(s) => dev.names[k] = s, None => break } } }
        let mut ports = alloc::vec![dev.root];
        for k in 0..dev.depth { let p = ((dev.route >> (4 * k)) & 0xF) as u8; if p != 0 { ports.push(p); } }
        // HID interfaces that are no input devices, for later: they get a file for their reports
        let mut rest: Vec<u8> = if dev_class != 9 && want != Want::Hub && fickle.is_none() { hids.iter().filter(|h| h.ep.is_some()).map(|h| h.iface).collect() } else { Vec::new() };
        // report descriptors: pointers of any kind, keyboards, and the media keys beside them
        if matches!(want, Want::None | Want::Kbd | Want::Mouse) && dev_class != 9 {
            for h in hids.iter_mut().filter(|h| h.ep.is_some()) { self.hid_learn(slot, buf, h); }
            hids.retain(|h| h.ep.is_some() && (h.boot && matches!(h.proto, 1 | 2) || h.pointer() || h.keys() || h.media() || hiddev::wanted(&h.fields)));
            // (the buttons of a headset too)
            if hids.iter().any(|h| h.boot && matches!(h.proto, 1 | 2) || h.pointer() || h.keys() || hiddev::wanted(&h.fields) || audio && h.media()) {
                if want == Want::None { want = Want::Mouse; }
            } else { hids.clear(); }
        }
        let r = match want {
            Want::Kbd | Want::Mouse => {
                let mut conf = Vec::new();
                let mut new = Vec::new();
                let (mut kbd, mut ptr, mut own) = (false, false, false);
                for h in hids {
                    let Some((addr, mps, int)) = h.ep else { continue };
                    let idle = self.hid_begin(slot, &h);
                    let ring = self.ring()?;
                    conf.push((ep_dci(addr) as u32, 7, mps, int, 0, ring.phys));
                    dev.claims.push((h.iface, 0));
                    rest.retain(|i| *i != h.iface);
                    if h.is_kbd() { kbd = true } else if h.fields.is_empty() || h.pointer() { ptr = true } else if hiddev::wanted(&h.fields) { own = true }
                    if h.absolute() { TABLET_NEW.store(true, Ordering::Release); }
                    let page = self.page()?;
                    new.extend(self.hid_new(&dev, h, idle, false, ring, page));
                }
                self.configure(&dev, &conf, None)?;
                for k in new { self.hid_go(k); }
                dev.kind = Kind::Hid;
                match (kbd, ptr) { (true, true) => "HID keyboard and pointer", (true, _) => "HID keyboard", (_, true) => "HID pointer", _ if own => "game controller, pen or touch screen", _ => "audio device with buttons" }
            }
            Want::Xbox => {
                let (mut conf, mut new) = (Vec::new(), Vec::new());
                for (iface, way, eps) in boxes {
                    let Some((addr, mps, int)) = eps[0] else { continue };
                    let dci = ((addr & 0xF) * 2 + 1) as u32;
                    let ring = self.ring()?;
                    conf.push((dci, 7, mps, int, 0, ring.phys));
                    let out = match eps[1] {
                        Some((a, mps, int)) => { let (d, r) = (((a & 0xF) * 2) as u32, self.ring()?); conf.push((d, 3, mps, int, 0, r.phys)); Some(Out { dci: d as u8, ring: r, buf: self.page()?, n: 0, busy: 0, next: None }) }
                        None => None,
                    };
                    dev.claims.push((iface, 0));
                    let mut who = self.who(&dev, iface);
                    let uid = dev.uid;
                    if out.is_some() { who.tell = Some(alloc::sync::Arc::new(move |m: &[u8]| shake(uid, iface, m))); }
                    let (h, first) = Hid::xbox(way, who);
                    new.push((Keyboard { slot, dci: dci as u8, ring, buf_phys: self.page()?, port: root, mouse: true, iface, raw: None, only: false, len: mps.clamp(1, 1024) as usize, h, out, addr, again: None, errs: 0, leds: None, lamps: None, idle: None }, first));
                }
                self.configure(&dev, &conf, None)?;
                for (k, first) in new {
                    self.hid_go(k);
                    for m in first { self.say(self.kbds.len() - 1, &m); }
                }
                dev.kind = Kind::Hid;
                "game controller"
            }
            Want::Hub => {
                if depth >= 5 { self.why = "too many hubs one behind the other"; return None; }
                self.setup_hub(&mut dev, dev_proto, &eps)?;
                "hub"
            }
            Want::Msc => {
                let &(in_addr, _, in_mps, _, in_burst) = eps.iter().find(|e| e.0 & 0x80 != 0 && e.1 == 2)?;
                let &(out_addr, _, out_mps, _, out_burst) = eps.iter().find(|e| e.0 & 0x80 == 0 && e.1 == 2)?;
                let (in_dci, out_dci) = (((in_addr & 0xF) * 2 + 1) as u32, ((out_addr & 0xF) * 2) as u32);
                let (in_ring, out_ring) = (self.ring()?, self.ring()?);
                let data = pmm::alloc_contig(MSC_BUF / 4096)?;
                self.scratch.extend((0..MSC_BUF / 4096).map(|i| data + i as u64 * 4096));
                let offer = uas::offer(&cfg, iface).map(|o| (self.uas_lanes(&dev, &o, plain), o)).filter(|o| o.0 > 0);
                let (uas, lanes) = match offer {
                    Some((n, o)) => { let (u, l) = self.uas_open(&dev, iface, &o, n, plain.then_some([(in_addr, in_mps, in_burst), (out_addr, out_mps, out_burst)]), data)?; (Some(Box::new(u)), l) }
                    None if !plain => { self.why = "this controller cannot do what the disk asks for"; return None; }
                    None => { self.configure(&dev, &[(in_dci, 6, in_mps, 0, in_burst, in_ring.phys), (out_dci, 2, out_mps, 0, out_burst, out_ring.phys)], None)?; (None, Vec::new()) }
                };
                let cmd = self.page()?;
                // serial number: string descriptor iSerialNumber, UTF-16 in US English
                let sn = dev.desc.get(16).copied().unwrap_or(0);
                let serial = match if sn != 0 { self.descriptor(slot, 3, sn, 0x409, buf, 255) } else { None } {
                    Some(d) => { let n = (d[0] as usize).clamp(2, d.len().max(2)) & !1; crate::drivers::block::ident(char::decode_utf16(d.get(2..n).unwrap_or(&[]).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]))).filter_map(|c| c.ok())) }
                    None => String::new(),
                };
                // the highest LUN (stalls on single-LUN devices: then 0)
                // (a question of the bulk-only transport)
                let maxlun = if uas.is_none() && self.control(slot, [0xA1, 0xFE, 0, 0, iface, 0, 1, 0], buf, 1) && self.ctrl_resid == 0 { unsafe { *bv } } else { 0 };
                let id = MSC_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                self.mscs.push(Msc { id, disk: None, slot, iface, in_dci: in_dci as u8, out_dci: out_dci as u8, in_addr, out_addr, in_ring, out_ring, data, cmd, tag: 1, halted: 0, luns: maxlun.min(7) + 1, serial, job: None, mps: [out_mps as usize, in_mps as usize], quiet: 0, stuck: false, small: false, anew: false, uas, lanes });
                PENDING_MSC.lock().push(New { hc: self.index, id, lun: 0, since: 0, at: 0, empty: false });
                dev.claims.push((iface, 0));
                dev.kind = Kind::Msc;
                match self.mscs.last().map_or(0, |m| m.lanes.len()) { 0 | 1 => "mass storage", _ => "mass storage, with several commands at a time" }
            }
            Want::None if crate::drivers::uvc::is_camera(&cfg) => {
                for f in crate::drivers::uvc::interfaces(&cfg) { dev.claims.push((f, 0)); }
                dev.kind = Kind::Video;
                VIDEO.lock().push((dev.uid, self.index as u8 + 1, slot + 1, Some(dev.desc[..18 + cfg.len()].to_vec())));
                "camera"
            }
            Want::None if audio => { dev.kind = Kind::Audio; "audio device" }
            Want::None if !rest.is_empty() => { dev.offered = spare(&cfg, &dev.claims); "HID device for programs" }
            Want::None => {
                // not ours: it has an address, and is offered to OpenBSD's drivers
                dev.offered = fickle.is_none();
                if dev.offered { "for the drivers of networks and modems, if one knows it" } else { "left alone" }
            }
        };
        // and so is what is left of one with several functions (a modem that is a disk too)
        if !dev.offered && fickle.is_none() && !matches!(dev.kind, Kind::Hub | Kind::Other) && spare(&cfg, &dev.claims) { dev.offered = true; }
        if dev.offered {
            BSD_DEVS.lock().push_back((dev.uid, speed as u8));
            BSD_NEWS.store(true, Ordering::Release);
        }
        if audio {
            for f in super::uaudio::interfaces(&cfg) { dev.claims.push((f, 0)); }
            dev.audio = true;
            AUDIO.lock().push((dev.uid, self.index as u8 + 1, slot + 1, Some(dev.desc[..18 + cfg.len()].to_vec())));
        }
        let info = super::usbsysfs::Info { bus: self.index as u8 + 1, num: slot + 1, uid: dev.uid, pci: super::gfxsysfs::pci_dir(&self.pci), ports, speed: dev.speed, desc: dev.desc.clone(), names: dev.names.clone(), hub_ports: dev.hub_ports, root_ports: self.max_ports.min(31) };
        USB_NODES.lock().push((info.bus, info.num, Some(Box::new(info))));
        NODES.store(true, Ordering::Release);
        let hub = dev.kind == Kind::Hub;
        self.left.extend(rest.into_iter().map(|i| (dev.uid, i)));
        self.devs.push(dev);
        if hub { self.arm_hub(slot); }
        self.why = "";
        Some(r)
    }

    /// Who the device is, to the drivers of its HID interface `iface`.
    fn who(&self, d: &Dev, iface: u8) -> Who {
        let w = |i: usize| d.desc.get(i..i + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
        let name = alloc::format!("{} {}", d.names[0].trim(), d.names[1].trim());
        let mut place = alloc::format!("{}", d.root);
        for k in 0..d.depth { let p = (d.route >> (4 * k)) & 0xF; if p != 0 { let _ = write!(place, ".{}", p); } }
        let pci = alloc::format!("{:04x}:{:02x}:{:02x}.{}", 0, self.pci.bus, self.pci.dev, self.pci.func);
        Who { name: if name.trim().is_empty() { alloc::format!("USB device {:04x}:{:04x}", w(8), w(10)) } else { String::from(name.trim()) }, phys: alloc::format!("usb-{}-{}/input{}", pci, place, iface), id: [3, w(8), w(10), w(12)], uniq: d.names[2].clone(), tell: None }
    }

    /// Read what the reports of a HID interface hold (`buf`: a page for it).
    fn hid_learn(&mut self, slot: u8, buf: u64, h: &mut HidIf) {
        if h.rlen == 0 { return; }
        let Some(d) = self.descriptor(slot, 0x22, 0, h.iface as u16, buf, h.rlen.min(4096)) else { return };
        h.fields = touchpad::parse_descriptor(&d);
        h.desc = d;
        // a touch screen may have to be told to be one
        if let Some((rid, mut set)) = hiddev::touch_mode(&h.fields) {
            if rid != 0 { set.insert(0, rid); }
            let n = set.len().min(256);
            unsafe { core::ptr::copy_nonoverlapping(set.as_ptr(), phys_to_virt(buf), n); }
            self.control(slot, [0x21, 9, rid, 3, h.iface, 0, n as u8, (n >> 8) as u8], buf, n as u16);
        }
        h.outs = Some(h.fields.iter().filter(|f| f.kind == touchpad::Kind::Output).cloned().collect());
        h.fields.retain(|f| f.kind == touchpad::Kind::Input);
        // The boot protocol is for keyboards whose reports are no different. Mice with keys to
        // program and keyboards with media keys have numbered reports, and many of them send
        // those whatever they are told: the number would be read as Ctrl or Shift held down.
        if h.boot && h.proto == 1 && (!h.keys() || touchpad::boot_layout(&h.fields)) { h.fields.clear(); }
    }
    /// Tell a HID interface how it is to report. Until when a keyboard repeats its reports.
    fn hid_begin(&mut self, slot: u8, h: &HidIf) -> Option<u64> {
        // The boot protocol (SET_PROTOCOL) where nothing says what the reports hold. The other one is
        // what every device begins with after its reset, and asking for it does harm: Linux never
        // does, and there are mice that take the request itself for the boot protocol.
        if h.boot && h.fields.is_empty() { self.control(slot, [0x21, 0x0B, 0, 0, h.iface, 0, 0, 0], 0, 0); }
        // SET_IDLE 0: a report only when something changes. While the system starts, keyboards say it
        // twice a second: a key that was down before is not seen otherwise.
        let early = h.is_kbd() && pit::uptime_ms() < 30_000;
        self.control(slot, [0x21, 0x0A, 0, if early { 125 } else { 0 }, h.iface, 0, 0, 0], 0, 0);
        early.then(|| pit::uptime_ms() + 30_000)
    }
    /// What there is of a HID interface from now on: `ring` is that of its endpoint, `page` for the reports.
    /// `only`: it is no input device.
    fn hid_new(&self, dev: &Dev, h: HidIf, idle: Option<u64>, only: bool, ring: Ring, page: u64) -> Option<Keyboard> {
        let (addr, mps, _) = h.ep?;
        let mut who = self.who(dev, h.iface);
        let (uid, n, ep) = (dev.uid, h.iface, h.out);
        who.tell = Some(alloc::sync::Arc::new(move |m: &[u8]| { let _ = match ep { Some(ep) => hid_send(uid, n, ep, m), None => hid_request(uid, n, true, hidraw::OUTPUT, m[0], &mut m.to_vec()).map(|_| ()) }; }));
        let (is_kbd, iface) = (h.is_kbd(), h.iface);
        // A report can take several packets, and one that fills its packet does not end the
        // transfer: with more room than whole packets the next report goes into the same one.
        let m = mps.clamp(1, 1024) as usize;
        let long = if !h.fields.is_empty() { touchpad::longest(&h.fields, touchpad::Kind::Input) } else if is_kbd { 8 } else { 1 };
        let len = long.div_ceil(m).clamp(1, 4096 / m) * m;
        let boots = h.boot && h.proto == 2;
        // (a mouse with keys has no lamps, and some stop when they are sent one)
        let lamps = h.outs.filter(|_| is_kbd && !only);
        let lit = is_kbd && !only && lamps.as_ref().is_none_or(|l| touchpad::lamps(l, 0).is_some());
        let raw = hidraw::add(&who, &h.desc, Wire::Usb { uid: dev.uid, iface, out: h.out });
        let mut d = if only { Hid::new(Vec::new()) } else { Hid::of(h.fields, &who) };
        if boots { d.may_boot(); }
        Some(Keyboard { slot: dev.slot, dci: ep_dci(addr), ring, buf_phys: page, port: dev.root, mouse: !is_kbd, iface, raw, only, len, h: d, out: None, addr, again: None, errs: 0, leds: lit.then_some((iface, 0xFF)), lamps, idle: idle.map(|t| (iface, t)) })
    }
    /// It is set up: its reports may come.
    fn hid_go(&mut self, mut k: Keyboard) {
        k.ring.push([k.buf_phys as u32, (k.buf_phys >> 32) as u32, k.len as u32, (TRB_NORMAL << 10) | (1 << 5)]);
        self.bell(k.slot, k.dci);
        self.kbds.push(k);
    }

    /// Drive a HID interface of a device that is there already: one that is no input device, beside
    /// others or alone, or one that a program has given back. EBUSY: somebody has it.
    fn hid_attach(&mut self, uid: u32, iface: u8) -> Result<(), i64> {
        let di = self.at(uid)?;
        let d = &self.devs[di];
        let (slot, audio) = (d.slot, d.audio);
        if d.kind == Kind::Hub || d.claims.iter().any(|c| c.0 == iface) { return Err(-16); }
        let mut h = HidIf::find(d.active(), iface).filter(|h| h.ep.is_some()).ok_or(-61i64)?;
        let (ring, page, tmp) = (Ring::new().ok_or(-12i64)?, pmm::alloc_zeroed(), pmm::alloc_zeroed());
        let (Some(page), Some(tmp)) = (page, tmp) else { for p in [Some(ring.phys), page, tmp].into_iter().flatten() { pmm::free(p); } return Err(-12) };
        // (nobody else gets it while the device is asked)
        self.devs[di].claims.push((iface, 0));
        self.hid_learn(slot, tmp, &mut h);
        let idle = self.hid_begin(slot, &h);
        self.let_go(tmp);
        let r = self.hid_open(uid, &h, ring.phys);
        let di = match r { Ok(di) => di, Err(e) => { if let Ok(di) = self.at(uid) { self.devs[di].claims.retain(|c| *c != (iface, 0)); } pmm::free(ring.phys); pmm::free(page); return Err(e); } };
        let input = h.boot && matches!(h.proto, 1 | 2) || h.pointer() || h.keys() || hiddev::wanted(&h.fields) || h.media() && (audio || self.kbds.iter().any(|k| k.slot == slot && !k.only));
        if h.absolute() { TABLET_NEW.store(true, Ordering::Release); }
        let Some(k) = self.hid_new(&self.devs[di], h, idle, !input, ring, page) else { return Err(-61) };
        if self.devs[di].kind == Kind::Other { self.devs[di].kind = Kind::Hid; }
        self.hid_go(k);
        Ok(())
    }
    /// Its endpoint, on a device that has others open. The device's place in the list.
    fn hid_open(&mut self, uid: u32, h: &HidIf, ring: u64) -> Result<usize, i64> {
        let di = self.at(uid)?;
        let (addr, mps, int) = h.ep.ok_or(-61i64)?;
        let dci = ep_dci(addr) as u32;
        // (what a program had opened of it)
        self.open_iface(di, h.iface, None);
        if self.taken(di) & 1 << dci != 0 { return Err(-16); }
        let max = self.used_dci(di).max(dci);
        self.cfg_eps(di, 0, &[(dci, 7, mps, int, 0, ring)], max).ok_or(-5i64)?;
        self.devs[di].max_dci = max;
        Ok(di)
    }
    /// A program wants to drive a HID interface itself: it is no input device any more. ENODATA: it was none.
    fn hid_detach(&mut self, uid: u32, iface: u8) -> Result<(), i64> {
        let di = self.at(uid)?;
        let slot = self.devs[di].slot;
        // (Microsoft's controllers are not HID, and stay: nothing here could take them back)
        let hid = self.interfaces(di).any(|i| i[2] == iface && i[5] == 3);
        let mine = |k: &Keyboard| hid && k.slot == slot && k.iface == iface;
        let Some(dci) = self.kbds.iter().find(|k| mine(k)).map(|k| k.dci) else { return Err(if self.devs[di].claims.contains(&(iface, 0)) { -16 } else { -61 }) };
        let _ = self.command([0, 0, 0, (15 << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]); // Stop Endpoint
        self.open_iface(di, iface, None); // (what goes out of hidraw)
        let max = self.used_dci_but(di, dci);
        let closed = self.cfg_eps(di, 1 << dci, &[], max).is_some();
        self.devs[di].max_dci = max;
        if let Some(i) = self.kbds.iter().position(|k| mine(k)) {
            let k = self.kbds.remove(i);
            if closed { pmm::free(k.ring.phys); pmm::free(k.buf_phys); }
        }
        self.devs[di].claims.retain(|c| *c != (iface, 0));
        if self.devs[di].kind == Kind::Hid && self.devs[di].claims.is_empty() { self.devs[di].kind = Kind::Other; }
        Ok(())
    }
    /// The endpoint by which a HID interface takes reports: it is opened for the first.
    fn hid_out(&mut self, uid: u32, iface: u8, ep: u8) -> Result<(), i64> {
        let di = self.at(uid)?;
        if self.devs[di].ueps.iter().any(|e| e.addr == ep) { return Ok(()); }
        if !self.devs[di].claims.contains(&(iface, 0)) { return Err(-19); }
        let dci = ep_dci(ep);
        if self.taken(di) & 1 << dci != 0 { return Err(-16); }
        let (mut in_it, d) = (false, self.devs[di].active());
        let e = descs(d).find_map(|d| { if d[1] == 4 && d.len() >= 9 { in_it = d[2] == iface && d[3] == 0; } (in_it && d[1] == 5 && d.len() >= 7 && d[2] == ep).then(|| ((u16::from_le_bytes([d[4], d[5]]) & 0x7FF) as u32, d[6])) });
        let (mps, int) = e.ok_or(-19i64)?;
        let ring = Ring::new().ok_or(-12i64)?;
        let max = self.used_dci(di).max(dci as u32);
        if self.cfg_eps(di, 0, &[(dci as u32, 3, mps, int, 0, ring.phys)], max).is_none() { pmm::free(ring.phys); return Err(-5); }
        self.devs[di].max_dci = max;
        self.devs[di].ueps.push(UEp { addr: ep, dci, iface, ring, halted: false, mps, ty: 3, burst: 0 });
        Ok(())
    }

    /// A message to a game controller.
    fn say(&mut self, i: usize, m: &[u8]) {
        let k = &mut self.kbds[i];
        let Some(o) = &mut k.out else { return };
        // (one that takes nothing any more is told nothing more)
        if o.busy >= 32 { return; }
        o.busy += 1;
        let (slot, dci, n) = (k.slot, o.dci, m.len().min(64));
        let at = o.buf + (o.n % 64) as u64 * 64;
        o.n = o.n.wrapping_add(1);
        unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), phys_to_virt(at), n); }
        o.ring.push([at as u32, (at >> 32) as u32, n as u32, (TRB_NORMAL << 10) | (1 << 5)]);
        self.bell(slot, dci);
    }

    /// Configure Endpoint: `eps` = (DCI, type, max packet, interval, burst, ring); `hub` = (ports, multi-TT, TT think time)
    fn configure(&mut self, dev: &Dev, eps: &[(u32, u32, u32, u8, u8, u64)], hub: Option<(u8, bool, u32)>) -> Option<()> {
        let input = dev.input;
        let max_dci = eps.iter().map(|e| e.0).max().unwrap_or(1);
        unsafe {
            core::ptr::write_bytes(phys_to_virt(input), 0, 4096);
            let mut add = 1u32;
            for e in eps { add |= 1 << e.0; }
            *self.ctx(input, 0).add(1) = add;
            let s = self.ctx(input, 1);
            let (hub_bit, mtt, nports, ttt) = match hub { Some((n, m, t)) => (1u32 << 26, (m as u32) << 25, (n as u32) << 24, t << 16), None => (0, 0, 0, 0) };
            *s = dev.route | (dev.speed << 20) | (max_dci << 27) | hub_bit | mtt;
            *s.add(1) = (dev.root as u32) << 16 | nports;
            *s.add(2) = dev.tt.0 as u32 | (dev.tt.1 as u32) << 8 | ttt;
            for &(dci, ty, mps, int, burst, ring) in eps {
                let interval: u32 = if ty & 3 != 3 { 0 } else if dev.speed >= 3 { (int.clamp(1, 16) - 1) as u32 } else {
                    let frames = int.max(1) as u32 * 8; let mut l = 0; while (1u32 << (l + 1)) <= frames { l += 1; } l.clamp(3, 10)
                };
                let e = self.ctx(input, dci as usize + 1);
                let (streams, ring) = pipe_of(ring);
                *e = interval << 16 | streams;
                *e.add(1) = (3 << 1) | (ty << 3) | ((burst as u32) << 8) | (mps << 16);
                *e.add(2) = ring as u32;
                *e.add(3) = (ring >> 32) as u32;
                *e.add(4) = if ty & 3 == 3 { mps | ((mps * (burst as u32 + 1)) << 16) } else { 3072 };
            }
        }
        self.command([input as u32, (input >> 32) as u32, 0, (TRB_CONFIGURE_EP << 10) | ((dev.slot as u32) << 24)])?;
        Some(())
    }

    // ------------------------------------------------------------ hubs

    fn setup_hub(&mut self, dev: &mut Dev, proto: u8, eps: &[(u8, u8, u32, u8, u8)]) -> Option<()> {
        let ss = dev.speed >= 4;
        let bv = phys_to_virt(dev.buf);
        let slot = dev.slot;
        // hub descriptor: USB 2 (0x29) or SuperSpeed (0x2A)
        let dt: u8 = if ss { 0x2A } else { 0x29 };
        self.why = "it does not say how many ports it has";
        if !self.control(slot, [0xA0, 6, 0, dt, 0, 0, 12, 0], dev.buf, 12) || self.ctrl_resid > 5 || unsafe { *bv.add(2) } == 0 { return None; }
        self.why = "its endpoints cannot be opened";
        let (ports, chars, pwr) = unsafe { (*bv.add(2), u16::from_le_bytes([*bv.add(3), *bv.add(4)]), *bv.add(5)) };
        let ports = ports.min(15);
        let &(ep_addr, _, ep_mps, ep_int, _) = eps.iter().find(|e| e.0 & 0x80 != 0 && e.1 == 3)?;
        let dci = ((ep_addr & 0xF) * 2 + 1) as u32;
        let ring = self.ring()?;
        // (A hub with a translator for each port, protocol 2, uses one for all of
        // them until its alternate setting is chosen: one is enough here.)
        let _ = proto;
        let ttt = if ss { 0 } else { ((chars >> 5) & 3) as u32 };
        self.configure(dev, &[(dci, 7, ep_mps, ep_int, 0, ring.phys)], Some((ports, false, ttt)))?;
        if ss { self.control(slot, [0x20, 12, dev.depth, 0, 0, 0, 0, 0], 0, 0); } // SET_HUB_DEPTH
        for p in 1..=ports { self.control(slot, [0x23, 3, 8, 0, p, 0, 0, 0], 0, 0); } // PORT_POWER
        dev.kind = Kind::Hub;
        dev.hub_ports = ports;
        dev.hub_ss = ss;
        dev.int_dci = dci as u8;
        dev.int_addr = ep_addr;
        dev.int_ring = Some(ring);
        // Every port once (what is plugged in already), when it has power and a connection has held for
        // 100 ms; from then on what the hub reports.
        for p in 1..=ports { self.look_later(slot, p, (pwr as u64 * 2).clamp(20, 510) + 100, 0); }
        Some(())
    }

    fn arm_hub(&mut self, slot: u8) {
        let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot) else { return };
        let (buf, dci) = (d.buf + 2048, d.int_dci);
        if let Some(r) = d.int_ring.as_mut() {
            r.push([buf as u32, (buf >> 32) as u32, 4, (TRB_NORMAL << 10) | (1 << 5) | (1 << 2)]);
            self.bell(slot, dci);
        }
    }

    /// The status of a hub's port, and what has changed. (Its buffer is used by one at a time: the
    /// thread, or whoever works for it while the system starts.)
    fn hub_status(&mut self, slot: u8, p: u8) -> Option<(u16, u16)> {
        let buf = self.devs.iter().find(|d| d.slot == slot)?.buf;
        if !self.control(slot, [0xA3, 0, 0, 0, p, 0, 4, 0], buf, 4) || self.ctrl_resid != 0 { return None; }
        let b = unsafe { read_volatile(phys_to_virt(buf) as *const [u8; 4]) };
        Some((u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]])))
    }

    /// Port `p` of a hub changed (or is looked at for the first time). Is
    /// there a device that is not known yet?
    fn hub_port(&mut self, slot: u8, p: u8) -> bool {
        let Some((st, ch)) = self.hub_status(slot, p) else { crate::klog!("usb: hub {} port {}: GET_STATUS failed", slot, p); return false };
        let Some(i) = dev_of(self, slot) else { return false };
        // acknowledge the changes
        let feats: &[(u32, u8)] = if self.devs[i].hub_ss { &[(0, 16), (3, 19), (4, 20), (5, 29), (6, 25), (7, 26)] } else { &[(0, 16), (1, 17), (2, 18), (3, 19), (4, 20)] };
        for &(bit, feat) in feats {
            if ch & (1 << bit) != 0 { self.control(slot, [0x23, 1, feat, 0, p, 0, 0, 0], 0, 0); }
        }
        let connected = st & 1 != 0;
        let Some(i) = dev_of(self, slot) else { return false };
        let mut child = self.devs[i].children[p as usize];
        if child != 0 && (!connected || ch & 1 != 0) {
            self.devs[i].children[p as usize] = 0;
            self.remove(child);
            child = 0;
            crate::klog!("usb: device on hub {} port {} disconnected", slot, p);
        }
        if !connected { self.later.retain(|l| (l.hub, l.port) != (slot, p)); }
        connected && child == 0
    }

    /// Set up the device on a hub's port, or see to it that this is tried again.
    fn hub_try(&mut self, slot: u8, p: u8, tries: u8) {
        if !self.devs.iter().any(|d| d.slot == slot && d.children[p as usize] == 0) || !self.hub_port(slot, p) { return; }
        self.why = "";
        if self.hub_probe(slot, p, tries) { return; }
        if tries + 1 < TRIES { self.look_later(slot, p, 200 << tries, tries + 1); }
        else { crate::klog!("usb: hub {} port {}: the device does not work after {} tries: {}", slot, p, TRIES, self.why); }
    }

    fn hub_probe(&mut self, slot: u8, p: u8, tries: u8) -> bool {
        let Some(d) = self.devs.iter().find(|d| d.slot == slot) else { return false };
        let (ss, high, root, depth) = (d.hub_ss, d.speed == 3, d.root, d.depth);
        // a low/full-speed device behind a high-speed hub talks through the hub's TT
        let (tt, route) = (d.tt, d.route | ((p.min(15) as u32) << (4 * depth as u32)));
        // reset the port (a warm reset for a SuperSpeed one that failed), then
        // it is enabled with the device's speed
        self.control(slot, [0x23, 3, if ss && tries > 0 { 28 } else { 4 }, 0, p, 0, 0, 0], 0, 0);
        let mut st = 0u16;
        for _ in 0..50 {
            self.rest(10);
            let Some((now, ch)) = self.hub_status(slot, p) else { self.why = "the hub does not answer"; return false };
            st = now;
            if st & (1 << 4) == 0 && (ch & (1 << 4) != 0 || st & 2 != 0) { break; }
        }
        let feats: &[u8] = if ss { &[20, 16, 29, 25] } else { &[20, 16, 17] };
        for &feat in feats { self.control(slot, [0x23, 1, feat, 0, p, 0, 0, 0], 0, 0); }
        if st & 2 == 0 { crate::klog!("usb: hub {} port {}: not enabled after reset (status {:04x})", slot, p, st); self.why = "the port is not enabled after the reset"; return false; }
        self.rest(15 + 35 * tries.min(2) as u64); // reset recovery
        let speed = if ss { 4 } else if st & (1 << 9) != 0 { 2 } else if st & (1 << 10) != 0 { 3 } else { 1 };
        let Some(child) = self.enumerate(root, route, depth + 1, speed, slot, p, if speed <= 2 && high { (slot, p) } else { tt }) else { return false };
        match self.devs.iter_mut().find(|d| d.slot == slot) { Some(d) => d.children[p as usize] = child, None => self.remove(child) }
        true
    }

    /// String descriptor `id`, in US English.
    fn string(&mut self, slot: u8, id: u8, buf: u64) -> Option<String> {
        let d = self.descriptor(slot, 3, id, 0x409, buf, 255)?;
        let n = (d[0] as usize).clamp(2, d.len().max(2)) & !1;
        let s: String = char::decode_utf16(d.get(2..n)?.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]))).filter_map(|c| c.ok()).filter(|c| !c.is_control()).collect();
        Some(String::from(s.trim()))
    }
    /// Ask a device for a descriptor of at most `len` bytes (a page): what it gives of it, if it is of this kind.
    fn descriptor(&mut self, slot: u8, kind: u8, id: u8, lang: u16, buf: u64, len: u16) -> Option<Vec<u8>> {
        let (l, n) = (lang.to_le_bytes(), len.to_le_bytes());
        if !self.control(slot, [if kind == 0x22 { 0x81 } else { 0x80 }, 6, id, kind, l[0], l[1], n[0], n[1]], buf, len) { return None; }
        let got = (len as usize).saturating_sub(self.ctrl_resid as usize);
        let d = unsafe { core::slice::from_raw_parts(phys_to_virt(buf) as *const u8, got) }.to_vec();
        // (the description of reports is no descriptor of the usual form)
        (kind == 0x22 || d.len() >= 2 && d[1] == kind).then_some(d)
    }
    /// Memory for the device that is being set up: it is freed if that fails.
    fn page(&mut self) -> Option<u64> { let p = pmm::alloc_zeroed()?; self.scratch.push(p); Some(p) }
    fn ring(&mut self) -> Option<Ring> { let r = Ring::new()?; self.scratch.push(r.phys); Some(r) }

    /// A device went away: its children too, then its slot. What the controller reads and writes for
    /// it is freed only when it has let go of it.
    fn remove(&mut self, slot: u8) {
        let Some(i) = self.devs.iter().position(|d| d.slot == slot) else { return };
        let d = self.devs.remove(i);
        for &c in d.children.iter() { if c != 0 { self.remove(c); } }
        let off = self.command([0, 0, 0, (TRB_DISABLE_SLOT << 10) | ((slot as u32) << 24)]).is_some();
        let ctx = unsafe { let p = (phys_to_virt(self.dcbaa) as *mut u64).add(slot as usize); core::mem::replace(&mut *p, 0) };
        let mut pages = alloc::vec![ctx, d.input, d.buf];
        pages.extend(self.pipes.remove(&slot).map(|p| p.ring.phys));
        pages.extend(d.ueps.iter().map(|e| e.ring.phys).chain(d.int_ring.iter().map(|r| r.phys)));
        USB_NODES.lock().push((self.index as u8 + 1, slot + 1, None));
        NODES.store(true, Ordering::Release);
        for s in self.streams.extract_if(.., |x| x.slot == slot) { pages.extend(s.pages); pages.push(s.ring.phys); }
        if d.audio { AUDIO.lock().push((d.uid, self.index as u8 + 1, slot + 1, None)); }
        if d.kind == Kind::Video { VIDEO.lock().push((d.uid, self.index as u8 + 1, slot + 1, None)); }
        // whoever waits for an answer of it does not find the question any more
        for a in self.asks.extract_if(.., |a| a.slot == slot) { crate::kthread::kwakeup(chan(a.id)); }
        // URBs of the device end with ENODEV (their buffers are freed when reaped)
        for u in self.urbs.iter_mut().filter(|u| u.slot == slot && !u.done) { u.done = true; u.status = -19; u.actual = 0; crate::kthread::kwakeup(chan(u.seq)); }
        for x in self.bsd.extract_if(.., |x| x.uid == d.uid) { BSD_DONE.lock().push_back((x.cookie, CODE_GONE, 0)); }
        if d.offered { BSD_DEVS.lock().push_back((d.uid, 0)); }
        self.leaves(&d);
        BSD_NEWS.store(true, Ordering::Release);
        // unplugged with keys down: they go up
        for k in self.kbds.iter_mut().filter(|k| k.slot == slot) {
            k.h.release();
        }
        pages.extend(self.kbds.iter().filter(|k| k.slot == slot).flat_map(|k| [k.ring.phys, k.buf_phys].into_iter().chain(k.out.iter().flat_map(|o| [o.ring.phys, o.buf]))));
        self.kbds.retain(|k| k.slot != slot);
        for m in self.mscs.extract_if(.., |m| m.slot == slot) {
            if let Some(d) = m.disk { if let Some(mut g) = GONE_DISKS.try_lock() { g.push(d); } }
            pages.extend(m.pages());
            crate::kthread::kwakeup(chan(m.id as u64));
        }
        self.later.retain(|l| l.hub != slot);
        if off { for p in pages { if p != 0 { pmm::free(p); } } }
    }

    /// Has the port of a device, or that of the hub it is behind, lost its connection? The thread that
    /// clears up may not have come to it.
    fn unplugged(&self, slot: u8) -> bool { self.old.is_none() && self.devs.iter().find(|d| d.slot == slot).is_none_or(|d| self.port(d.root) & (CCS | CSC) != CCS) }
    /// Keep count of the devices that do not stay.
    fn leaves(&self, d: &Dev) {
        let (now, id) = (pit::uptime_ms(), d.id());
        let mut all = FICKLE.lock();
        all.retain(|f| now < f.left + 4 * SOON);
        let i = all.iter().position(|f| (f.root, f.route, f.id) == (d.root, d.route, id));
        if now > d.born + SOON { if let Some(i) = i { all.swap_remove(i); } return; }
        match i { Some(i) => { all[i].times += 1; all[i].left = now; } None => all.push(Fickle { root: d.root, route: d.route, id, times: 1, left: now }) }
    }

    /// Hubs whose status-change endpoint fired: look at their ports
    fn service_hubs(&mut self) {
        let news: Vec<u8> = self.devs.iter().filter(|d| d.int_changed || d.int_failed).map(|d| d.slot).collect();
        for slot in news {
            let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot) else { continue };
            let failed = core::mem::take(&mut d.int_failed);
            d.int_changed = false;
            // after an error: every port, for what was not reported
            let bits = if failed { !0 } else { unsafe { u32::from_le_bytes(read_volatile(phys_to_virt(d.buf + 2048) as *const [u8; 4])) } };
            let (ports, errs, dci, addr, deq) = (d.hub_ports, d.int_errs, d.int_dci, d.int_addr, d.int_ring.as_ref().map(|r| r.next()));
            if errs >= 8 { if errs == 8 { crate::klog!("usb: hub {} does not answer any more", slot); } continue; }
            if failed {
                if let Some(deq) = deq { self.reset_ep(slot, dci, deq); }
                self.control(slot, [0x02, 1, 0, 0, addr, 0, 0, 0], 0, 0);
            }
            // (a new connection has to hold for 100 ms: hub_try() comes back for it)
            for p in 1..=ports { if bits & (1 << p) != 0 && self.hub_port(slot, p) { self.look_later(slot, p, 100, 0); } }
            self.arm_hub(slot);
        }
    }

    // ------------------------------------------------------------ mass storage (bulk-only transport)

    /// Let a bulk endpoint that stands still after an error, or that we stop, begin anew on both sides.
    fn unstall(&mut self, mi: usize, dci: u8) {
        let m = &mut self.mscs[mi];
        let (slot, halted) = (m.slot, m.halted & 1 << dci != 0);
        m.halted &= !(1 << dci);
        let (deq, addr) = if dci == m.in_dci { (m.in_ring.next(), m.in_addr) } else { (m.out_ring.next(), m.out_addr) };
        if halted { self.reset_ep(slot, dci, deq); } else {
            let _ = self.command([0, 0, 0, (15 << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]); // Stop Endpoint
            let _ = self.command([deq as u32, (deq >> 32) as u32, 0, (TRB_SET_TR_DEQ << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]);
        }
        self.request(slot, [0x02, 1, 0, 0, addr, 0, 0, 0]);
    }

    /// After a command that never ended: Bulk-Only Mass Storage Reset, then both pipes from the beginning.
    fn msc_reset(&mut self, mi: usize) {
        let m = &mut self.mscs[mi];
        m.stuck = false;
        let (slot, iface, pipes) = (m.slot, m.iface, [m.in_dci, m.out_dci]);
        self.request(slot, [0x21, 0xFF, 0, 0, iface, 0, 0, 0]);
        for d in pipes { self.unstall(mi, d); }
    }

    /// Queue `len` bytes of the data buffer on an endpoint, one TRB per page.
    fn send(&mut self, mi: usize, input: bool, phys: u64, len: usize) {
        let m = &mut self.mscs[mi];
        let (slot, dci, mps) = (m.slot, if input { m.in_dci } else { m.out_dci }, m.mps[input as usize]);
        let ring = if input { &mut m.in_ring } else { &mut m.out_ring };
        let (from, mut n, mut off) = (ring.idx, 0, 0);
        while off < len {
            let k = (4096 - ((phys + off as u64) & 0xFFF) as usize).min(len - off);
            let last = off + k >= len;
            let a = phys + off as u64;
            // chain, interrupt on short packet; interrupt on completion at the end
            let flags = (TRB_NORMAL << 10) | (1 << 2) | if last { 1 << 5 } else { 1 << 4 };
            off += k; n += 1;
            ring.push([a as u32, (a >> 32) as u32, k as u32 | rest(len, off, mps), flags]);
        }
        if let Some(j) = &mut m.job { j.td = (from, n); }
        self.bell(slot, dci);
    }

    /// Begin a command that moves `len` bytes of the buffer, or none.
    fn begin(&mut self, mi: usize, lun: u8, cdb: &[u8], read: bool, len: usize) {
        self.wrap(mi, lun, cdb, read, len);
        self.mscs[mi].job = Some(Job { stage: Stage::Command, len, moved: 0, since: pit::uptime_us(), read, td: (0, 0), again: false, waited: false });
        self.send(mi, false, self.mscs[mi].cmd, 31);
    }
    fn job_event(&mut self, slot: u8, dci: u8, t: Trb) -> bool {
        let Some(mi) = self.mscs.iter().position(|m| m.slot == slot && m.has(dci)) else { return false };
        if self.mscs[mi].uas.is_some() { self.uas_event(mi, dci, t); return true; }
        let code = t[2] >> 24;
        if matches!(code, 26..=28) { return true; } // stopped by us
        let m = &mut self.mscs[mi];
        if !matches!(code, 1 | 13) { m.halted |= 1 << dci; }
        let Some(j) = &m.job else { return true };
        let (stage, again, len, read, cmd, data, input) = (j.stage, j.again, j.len, j.read, m.cmd, m.data, m.in_dci == dci);
        // Which TRB is it? (A short transfer can tell twice, and the second time we are further on.)
        let ring = if input { &m.in_ring } else { &m.out_ring };
        let k = ((t[0] as u64 | (t[1] as u64) << 32).wrapping_sub(ring.phys) / 16) as usize;
        if k >= RING_TRBS - 1 || (k + RING_TRBS - 1 - j.td.0) % (RING_TRBS - 1) >= j.td.1 { return true; }
        let trb = unsafe { read_volatile(ring.virt.add(k)) };
        let next = match stage {
            Stage::Command if code == 1 && !input => if len > 0 { self.send(mi, read, data, len); Stage::Data } else { self.send(mi, true, cmd + 64, 13); Stage::Status },
            Stage::Data if matches!(code, 1 | 13) && input == read => {
                let to = (trb[0] as u64 | (trb[1] as u64) << 32).wrapping_sub(data) as usize + (trb[2] & 0x1_FFFF) as usize;
                if let Some(j) = &mut m.job { j.moved = to.saturating_sub((t[2] & 0xFF_FFFF) as usize).min(len); }
                self.send(mi, true, cmd + 64, 13);
                Stage::Status
            }
            // (the pipe has to be cleared before the device can say how it went: `scsi` does that)
            Stage::Data if code == 6 && input == read => Stage::Stall,
            Stage::Status if code == 6 && input && !again => { if let Some(j) = &mut m.job { j.again = true; } Stage::Stall }
            Stage::Status if matches!(code, 1 | 13) && input => Stage::Done(self.answer(mi)),
            Stage::Done(_) | Stage::Stall => stage,
            _ => Stage::Done(false),
        };
        let m = &mut self.mscs[mi];
        if let Some(j) = &mut m.job {
            j.stage = next;
            if j.waited && matches!(next, Stage::Done(_) | Stage::Stall) { crate::kthread::kwakeup(chan(m.id as u64)); }
        }
        true
    }
    /// Take the event that is next, if it is one of this device's job.
    fn own_event(&mut self, mi: usize) -> bool {
        let (t, cycle) = if let Some(o) = &mut self.old { if o.events.is_empty() { o.poll(); } (o.events.front().copied().unwrap_or([0; 4]), 1) }
            else { (unsafe { read_volatile(phys_to_virt(self.ev_phys + (self.ev_idx * 16) as u64) as *const Trb) }, self.ev_cycle) };
        let (m, dci) = (&self.mscs[mi], (t[3] >> 16 & 0x1F) as u8);
        if t[3] & 1 != cycle || (t[3] >> 10) & 0x3F != EV_TRANSFER || (t[3] >> 24) as u8 != m.slot || !m.has(dci) { return false; }
        self.next_event().is_some_and(|t| self.job_event((t[3] >> 24) as u8, dci, t))
    }
    /// The status the device sent: is it for our command, and good?
    fn answer(&self, mi: usize) -> bool {
        let csw = unsafe { core::slice::from_raw_parts(phys_to_virt(self.mscs[mi].cmd + 64), 13) };
        let n = |k: usize| u32::from_le_bytes([csw[k], csw[k + 1], csw[k + 2], csw[k + 3]]);
        n(0) == 0x5342_5355 && n(4) == self.mscs[mi].tag.wrapping_sub(1) && csw[12] == 0
    }
    /// The command block for the device.
    fn wrap(&mut self, mi: usize, lun: u8, cdb: &[u8], input: bool, len: usize) {
        let (cmd, tag) = (self.mscs[mi].cmd, self.mscs[mi].tag);
        self.mscs[mi].tag = tag.wrapping_add(1);
        unsafe {
            let c = phys_to_virt(cmd);
            core::ptr::write_bytes(c, 0, 96);
            core::ptr::copy_nonoverlapping(0x4342_5355u32.to_le_bytes().as_ptr(), c, 4);
            core::ptr::copy_nonoverlapping(tag.to_le_bytes().as_ptr(), c.add(4), 4);
            core::ptr::copy_nonoverlapping((len as u32).to_le_bytes().as_ptr(), c.add(8), 4);
            *c.add(12) = if input { 0x80 } else { 0 };
            *c.add(13) = lun;
            *c.add(14) = cdb.len() as u8;
            core::ptr::copy_nonoverlapping(cdb.as_ptr(), c.add(15), cdb.len().min(16));
        }
    }

    /// One SCSI command: CBW, data, CSW. Returns the bytes moved.
    fn scsi(&mut self, mi: usize, lun: u8, cdb: &[u8], input: bool, len: usize) -> Result<usize, ()> {
        if self.mscs[mi].uas.is_some() { return self.uas_scsi(mi, lun, cdb, input, len); }
        if self.mscs[mi].quiet >= QUIET { return Err(()); }
        if self.mscs[mi].stuck { self.msc_reset(mi); }
        // (what an earlier one left standing)
        for dci in [self.mscs[mi].in_dci, self.mscs[mi].out_dci] { if self.mscs[mi].halted & 1 << dci != 0 { self.unstall(mi, dci); } }
        self.begin(mi, lun, cdb, input, len);
        if let Some(j) = &mut self.mscs[mi].job { j.waited = self.naps; }
        let start = pit::uptime_us();
        loop {
            let m = &mut self.mscs[mi];
            let (id, cmd, j) = (m.id, m.cmd, m.job.as_mut().ok_or(())?);
            match j.stage {
                Stage::Done(ok) => { let n = j.moved; m.job = None; if ok { m.quiet = 0; } return if ok { Ok(n) } else { Err(()) }; }
                Stage::Stall => {
                    j.stage = Stage::Status;
                    for dci in [self.mscs[mi].in_dci, self.mscs[mi].out_dci] { if self.mscs[mi].halted & 1 << dci != 0 { self.unstall(mi, dci); } }
                    self.send(mi, true, cmd + 64, 13);
                    continue;
                }
                _ => {}
            }
            let (gone, slot) = (pit::uptime_us() - start, m.slot);
            if gone > 50_000 && self.unplugged(slot) { self.mscs[mi].job = None; return Err(()); }
            let m = &mut self.mscs[mi];
            if gone > m.patience(false) { m.lost(); return Err(()); }
            if let Some(t) = self.next_event() { self.handle_async(t); continue; }
            if !self.nap(chan(id as u64), 100) { core::hint::spin_loop(); }
        }
    }
}

// ------------------------------------------------------------ USB disks

const MSC_BUF: usize = 64 * 1024;

/// Mass storage devices whose disk is not set up yet. `since`: when unit `lun` was asked first whether
/// it is ready; `at`: when to ask again (ms); `empty`: it says that it has no medium.
struct New { hc: usize, id: u32, lun: u8, since: u64, at: u64, empty: bool }
static PENDING_MSC: Mutex<Vec<New>> = Mutex::new(Vec::new());
static MSC_ID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
/// USB disks unplugged (block layer disk indices), handled in process context
static GONE_DISKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The system starts from a disk that is not there yet: USB disks take
/// seconds to appear. They are not mounted anywhere before the root is.
pub fn wait_for_root(spec: &str) -> Option<usize> {
    let b = wait_for(|| crate::drivers::block::find(spec))?;
    LATE.lock().retain(|d| !crate::drivers::block::volumes_of(*d).contains(&b));
    Some(b)
}
/// The same for something else that is looked for on the disks.
pub fn wait_for<T>(mut look: impl FnMut() -> Option<T>) -> Option<T> {
    let t = pit::uptime_ms();
    let mut said = false;
    loop {
        if let Some(b) = look() { return Some(b); }
        if HCS.lock().is_empty() || pit::uptime_ms() - t > 15_000 { return None; }
        if !said { crate::klog!("usb: waiting for the disk with the root filesystem"); said = true; }
        poll();
        disks(false);
        drop_wait(20);
    }
}
/// Before the first program: the disks that are plugged in are there when it looks for them,
/// also behind a hub, and also one that has to spin up first.
pub fn settle() {
    let t = pit::uptime_ms();
    let more = || HCS.lock().iter().any(|h| !h.off && (!h.pending_ports.is_empty() || h.later.iter().any(|l| l.tries == 0))) || PENDING_MSC.lock().iter().any(|n| !n.empty);
    while more() && pit::uptime_ms() - t < 5000 { poll(); disks(false); drop_wait(5); }
}
/// Disks found while waiting, still to be mounted
static LATE: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// What a unit of a mass storage device is.
enum Unit { Disk(UsbDisk), Disc, Not(&'static str),
    /// not ready; `true`: without a medium
    Later(bool) }

impl Hc {
    /// Ask a unit what it is, without waiting for it.
    fn unit(&mut self, mi: usize, lun: u8) -> Unit {
        let mut model = String::new();
        if self.scsi(mi, lun, &[0x12, 0, 0, 0, 36, 0], true, 36).is_ok() {
            let d = unsafe { core::slice::from_raw_parts(phys_to_virt(self.mscs[mi].data), 36) };
            if d[0] & 0x1F == 5 { return Unit::Disc; }
            if d[0] & 0x1F != 0 && d[0] & 0x1F != 0x0E { return Unit::Not("not a disk"); }
            model = alloc::format!("{} {}", core::str::from_utf8(&d[8..16]).unwrap_or("").trim(), core::str::from_utf8(&d[16..32]).unwrap_or("").trim());
        }
        if self.scsi(mi, lun, &[0, 0, 0, 0, 0, 0], true, 0).is_err() {
            let sense = self.scsi(mi, lun, &[0x03, 0, 0, 0, 18, 0], true, 18);
            let d = unsafe { core::slice::from_raw_parts(phys_to_virt(self.mscs[mi].data), 18) };
            return Unit::Later(sense.is_ok_and(|n| n >= 13) && d[2] & 15 == 2 && d[12] == 0x3A);
        }
        let Some((sectors, bs)) = self.capacity(mi, lun) else { return Unit::Not("it does not say how large it is") };
        // (what the block layer can work with; everything else would be a wrong place in memory or on the disk)
        if !bs.is_power_of_two() || !(512..=4096).contains(&bs) { return Unit::Not("blocks of a size that is not supported"); }
        if sectors < 2 || sectors.checked_mul(bs as u64).is_none_or(|n| n > i64::MAX as u64) { return Unit::Not("an impossible size"); }
        let most = if self.mscs[mi].lanes.len() > 1 { uas::MOST } else { MSC_BUF };
        Unit::Disk(UsbDisk { hc: self.index, id: self.mscs[mi].id, lun, sectors, bs, model, serial: self.mscs[mi].serial.clone(), big: sectors > 0xFFFF_FFFF, going: None, tags: Vec::with_capacity(8), left: false, most, failed: false, no_cache: false })
    }
}

/// Disks that have come and gone. The thread calls it; while the system starts, whoever waits for one.
fn disks(mount: bool) {
    let auto = mount && crate::cmdline_arg("noautomount").is_none();
    if mount {
        let late = core::mem::take(&mut *LATE.lock());
        if auto { for d in late { for b in crate::drivers::block::volumes_of(d) { crate::fs::volume::automount(b); } } }
    }
    let gone = core::mem::take(&mut *GONE_DISKS.lock());
    for d in gone {
        crate::fs::volume::device_gone(&crate::drivers::block::blocks_of(d));
        crate::drivers::block::remove_disk(d);
    }
    let now = pit::uptime_ms();
    let due: Vec<New> = PENDING_MSC.lock().extract_if(.., |n| n.at <= now).collect();
    for mut new in due {
        let (hc, id) = (new.hc, new.id);
        let r = {
            let mut hcs = HCS.lock();
            let Some(h) = hcs.get_mut(hc) else { continue };
            // (nothing else is locked: it may sleep while the device works)
            h.naps = true;
            let r = (|| {
                let mi = h.mscs.iter().position(|m| m.id == id)?;
                if new.lun == 0 && !new.empty && new.since == 0 && h.turn_over(mi) { return None; }
                if new.since == 0 { new.since = now; }
                // the first unit that answers with a medium; each has 5 s to get ready, 3 to find out that it has none
                while new.lun < h.mscs[mi].luns {
                    match h.unit(mi, new.lun) {
                        Unit::Later(empty) if pit::uptime_ms() - new.since < if empty { 3000 } else { 5000 } => { new.empty = empty; new.at = pit::uptime_ms() + 100; return Some(None); }
                        Unit::Later(_) => {}
                        Unit::Not(why) => crate::klog!("usb: mass storage device {}, unit {}: {}", id, new.lun, why),
                        u => return Some(Some(u)),
                    }
                    new.lun += 1;
                    new.since = pit::uptime_ms();
                }
                Some(Some(Unit::Not("")))
            })();
            h.naps = false;
            r
        };
        match r {
            None => {}
            Some(None) => PENDING_MSC.lock().push(new),
            Some(Some(Unit::Disc)) => if crate::cmdline_arg("nocd").is_none() { crate::drivers::block::cd::add(Box::new(UsbCd { hc, id, lun: new.lun })); },
            Some(Some(Unit::Disk(d))) => {
                crate::drivers::block::register(Box::new(d), false);
                let n = crate::drivers::block::disks().len() - 1;
                if let Some(h) = HCS.lock().get_mut(hc) { if let Some(m) = h.mscs.iter_mut().find(|m| m.id == id) { m.disk = Some(n); } }
                // (the table is the device's word, and read before anybody has asked for it)
                crate::guard::run("partitions", || crate::drivers::block::scan_partitions(n));
                // still there? (it may have been pulled while we were busy)
                if !HCS.lock().get(hc).is_some_and(|h| h.mscs.iter().any(|m| m.id == id)) { GONE_DISKS.lock().retain(|g| *g != n); crate::drivers::block::remove_disk(n); continue; }
                if !mount { LATE.lock().push(n); } else if auto { for b in crate::drivers::block::volumes_of(n) { crate::fs::volume::automount(b); } }
            }
            _ => crate::klog!("usb: mass storage device {}: no medium or not a disk", id),
        }
    }
}

fn drop_wait(ms: u64) { let t = pit::uptime_us(); while pit::uptime_us() - t < ms * 1000 { core::hint::spin_loop(); } }

/// Wireless adapters and modems that are first a CD with their driver for Windows, and become what
/// they are when they are told to. The modems' commands are those of OpenBSD's umsm(4).
#[derive(Clone, Copy)]
enum Turn {
    /// The disc is ejected
    Eject,
    /// A command of their own, and how many bytes they answer
    Cmd(&'static [u8], u16),
    /// A request on the control pipe
    Ask([u8; 8]),
}
const HUAWEI: Turn = Turn::Ask([0x00, 3, 1, 0, 2, 0, 0, 0]);
const HUAWEI_CMD: Turn = Turn::Cmd(&[0x11, 6, 0, 0, 0, 0], 0);
const REZERO: Turn = Turn::Cmd(&[1, 0, 0, 0, 0, 0], 0);
const LONGCHEER: Turn = Turn::Cmd(&[6, 0xF5, 4, 2, 0x52, 0x70], 0x80);
const TRUINSTALL: Turn = Turn::Ask([0x40, 0x0B, 1, 0, 0, 0, 0, 0]);
static TURNS: &[(u16, u16, Turn)] = &[
    // Wi-Fi: Realtek, MediaTek, Ralink
    (0x0BDA, 0x1A2B, Turn::Eject), (0x0E8D, 0x2870, Turn::Eject), (0x148F, 0x2878, Turn::Eject), (0x148F, 0x2578, Turn::Eject),
    // modems
    (0x12D1, 0x1001, HUAWEI), (0x12D1, 0x1003, HUAWEI), (0x12D1, 0x1008, HUAWEI), (0x12D1, 0x140C, HUAWEI), (0x12D1, 0x1411, HUAWEI), (0x12D1, 0x1414, HUAWEI),
    (0x12D1, 0x1406, HUAWEI_CMD), (0x12D1, 0x1429, HUAWEI_CMD), (0x12D1, 0x1442, HUAWEI_CMD), (0x12D1, 0x1446, HUAWEI_CMD), (0x12D1, 0x14AC, HUAWEI_CMD),
    (0x12D1, 0x14B7, HUAWEI_CMD), (0x12D1, 0x14C5, HUAWEI_CMD), (0x12D1, 0x14FE, HUAWEI_CMD), (0x12D1, 0x1505, HUAWEI_CMD), (0x12D1, 0x1520, HUAWEI_CMD),
    (0x12D1, 0x1526, HUAWEI_CMD), (0x12D1, 0x1C0B, HUAWEI_CMD), (0x12D1, 0x1F01, HUAWEI_CMD), (0x12D1, 0x1573, TRUINSTALL), (0x1199, 0x0FFF, TRUINSTALL),
    (0x1C9E, 0x9401, LONGCHEER), (0x1C9E, 0x98FF, LONGCHEER), (0x1BBB, 0xF000, LONGCHEER), (0x1BBB, 0xF017, LONGCHEER),
    (0x0E8D, 0x0002, Turn::Cmd(&[0xF0, 1, 3, 0, 0, 0], 0)), (0x0AF0, 0x6971, Turn::Cmd(&[1, 0, 0, 0, 0, 0], 1)),
    (0x05C6, 0x1000, REZERO), (0x1410, 0x4100, REZERO), (0x0AF0, 0x6911, REZERO), (0x0AF0, 0xD055, REZERO), (0x16D8, 0x6006, REZERO), (0x16D8, 0x6803, REZERO),
    (0x05C6, 0xF000, Turn::Eject), (0x0408, 0x1000, Turn::Eject), (0x19D2, 0x2000, Turn::Eject), (0x19D2, 0x0083, Turn::Eject), (0x19D2, 0x0117, Turn::Eject),
    (0x1410, 0x5010, Turn::Eject), (0x1410, 0x5030, Turn::Eject), (0x1410, 0x5031, Turn::Eject), (0x1410, 0x6000, Turn::Eject), (0x0421, 0x0610, Turn::Eject),
    (0x19D2, 0x0103, Turn::Cmd(&[0x85, 1, 1, 1, 0x18, 1, 1, 1, 1, 1, 0, 0], 0x20)), (0x19D2, 0xFFF5, Turn::Cmd(&[0x9F, 3, 0, 0, 0, 0], 0xC0)),
];

impl Hc {
    /// Whether this is one of those: it has been told, and will leave and come back.
    fn turn_over(&mut self, mi: usize) -> bool {
        let (slot, iface) = (self.mscs[mi].slot, self.mscs[mi].iface);
        let Some(di) = self.devs.iter().position(|d| d.slot == slot) else { return false };
        let id = self.devs[di].id();
        let Some(turn) = TURNS.iter().find(|t| (t.0, t.1) == id).map(|t| t.2) else { return false };
        // only where there is a disc (some of the numbers are those of telephones too); some
        // modems keep their number and go on having it, as the third function
        if iface == 2 || self.scsi(mi, 0, &[0x12, 0, 0, 0, 36, 0], true, 36).is_err() { return false; }
        if unsafe { *phys_to_virt(self.mscs[mi].data) } & 0x1F != 5 { return false; }
        crate::klog!("usb: {:04x}:{:04x} shows a disc with a driver for Windows: it is told to become what it is", id.0, id.1);
        let _ = match turn {
            Turn::Eject => {
                let _ = self.scsi(mi, 0, &[0x1E, 0, 0, 0, 0, 0], true, 0);
                self.scsi(mi, 0, &[0x1B, 0, 0, 0, 2, 0], true, 0).is_ok()
            }
            Turn::Cmd(c, n) => self.scsi(mi, 0, c, true, n as usize).is_ok(),
            Turn::Ask(r) => {
                self.control(slot, r, 0, 0)
            }
        };
        true
    }
}

/// A CD or DVD drive.
struct UsbCd { hc: usize, id: u32, lun: u8 }
impl crate::drivers::block::cd::Packet for UsbCd {
    fn packet(&mut self, cdb: &[u8; 12], into: &mut [u8], _ms: u64) -> Result<usize, crate::drivers::block::cd::Sense> {
        use crate::drivers::block::cd::{sense, GONE, SILENT};
        let mut hcs = HCS.lock();
        let h = hcs.get_mut(self.hc).ok_or(GONE)?;
        let mi = h.mscs.iter().position(|m| m.id == self.id).ok_or(GONE)?;
        if into.len() > MSC_BUF { return Err(SILENT); }
        let at = |h: &Hc, n: usize| unsafe { core::slice::from_raw_parts(phys_to_virt(h.mscs[mi].data), n) };
        if let Ok(n) = h.scsi(mi, self.lun, cdb, true, into.len()) { into[..n].copy_from_slice(at(h, n)); return Ok(n); }
        match h.scsi(mi, self.lun, &[3, 0, 0, 0, 18, 0, 0, 0, 0, 0, 0, 0], true, 18) { Ok(n) => Err(sense(at(h, n))), Err(()) => Err(SILENT) }
    }
    fn bus(&self) -> &'static str { "USB" }
}

struct UsbDisk { hc: usize, id: u32, lun: u8, sectors: u64, bs: usize, model: String, serial: String, big: bool,
    /// What `Msc::job` does: a write (block, bytes), or a flush of no bytes.
    going: Option<(u64, usize)>,
    /// One that takes several commands (uas.rs): the writes that go on (lane, block, how many; a flush
    /// has none); there may be lanes of a read that was given up. The largest transfer.
    tags: Vec<(usize, u64, u64)>, left: bool, most: usize, failed: bool,
    /// It does not know SYNCHRONIZE CACHE: there is nothing to empty.
    no_cache: bool }

impl UsbDisk {
    fn cdb(&self, write: bool, l: u64, n: usize) -> ([u8; 16], usize) {
        let mut c = [0u8; 16];
        c[0] = if write { if self.big { 0x8A } else { 0x2A } } else if self.big { 0x88 } else { 0x28 };
        if self.big { c[2..10].copy_from_slice(&l.to_be_bytes()); c[10..14].copy_from_slice(&(n as u32).to_be_bytes()); (c, 16) }
        else { c[2..6].copy_from_slice(&(l as u32).to_be_bytes()); c[7..9].copy_from_slice(&(n as u16).to_be_bytes()); (c, 10) }
    }
    /// Look at the command that goes on by itself. True: it still does.
    fn look(&mut self) -> bool {
        let Some((lba, len)) = self.going else { return false };
        {
            let mut hcs = HCS.lock();
            let m = hcs.get_mut(self.hc).and_then(|h| {
                while let Some(t) = h.next_event() { h.handle_async(t); }
                let id = self.id;
                // (one that was pulled out does not go on)
                let late = h.mscs.iter().any(|m| m.id == id && m.job.as_ref().is_some_and(|j| pit::uptime_us() - j.since > 50_000) && h.unplugged(m.slot));
                h.mscs.iter_mut().find(|m| m.id == id && !late)
            });
            let Some(m) = m else { self.going = None; self.failed = true; return false };
            match &m.job {
                Some(j) if !matches!(j.stage, Stage::Done(_) | Stage::Stall) => { if pit::uptime_us() - j.since < m.patience(len == 0) { return true; } m.lost(); }
                Some(Job { stage: Stage::Done(true), .. }) => { m.quiet = 0; m.job = None; self.going = None; return false; }
                _ => { m.job = None; }
            }
        }
        // once more, with patience (the buffer still holds what is to be written)
        self.going = None;
        let ok = if len == 0 { self.empty() } else { self.repeat(lba, len) };
        if !ok { crate::klog!("usb: {} of block {} (+{}) failed", if len == 0 { "emptying the cache" } else { "writing" }, lba, len / self.bs); self.failed = true; }
        false
    }
    /// The write that is in the buffer, again.
    fn repeat(&mut self, lba: u64, len: usize) -> bool {
        let (c, l) = self.cdb(true, lba, len / self.bs);
        let mut hcs = HCS.lock();
        let Some(h) = hcs.get_mut(self.hc) else { return false };
        let Some(mi) = h.mscs.iter().position(|m| m.id == self.id) else { return false };
        for _ in 0..3 {
            if h.mscs[mi].quiet >= QUIET { return false; }
            h.msc_reset(mi);
            // (what went wrong is read into the command's page, not over the data)
            let _ = h.scsi(mi, self.lun, &[0, 0, 0, 0, 0, 0], true, 0);
            // (a page at a time, once more would be no better: the data is in the buffer as a whole)
            if h.mscs[mi].small && len > 4096 { return self.bits(h, mi, lba, len); }
            if h.scsi(mi, self.lun, &c[..l], false, len) == Ok(len) { return true; }
        }
        false
    }
    /// The write that is in the buffer, a page at a time.
    fn bits(&self, h: &mut Hc, mi: usize, lba: u64, len: usize) -> bool {
        let data = unsafe { core::slice::from_raw_parts(phys_to_virt(h.mscs[mi].data), len) }.to_vec();
        for (i, b) in data.chunks(4096).enumerate() {
            let (c, l) = self.cdb(true, lba + (i * 4096 / self.bs) as u64, b.len() / self.bs);
            let mut ok = false;
            for _ in 0..3 {
                unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), phys_to_virt(h.mscs[mi].data), b.len()); }
                if h.scsi(mi, self.lun, &c[..l], false, b.len()) == Ok(b.len()) { ok = true; break; }
                let _ = h.scsi(mi, self.lun, &[0x03, 0, 0, 0, 18, 0], true, 18);
            }
            if !ok { return false; }
        }
        true
    }
    fn empty(&mut self) -> bool {
        let mut hcs = HCS.lock();
        let Some(h) = hcs.get_mut(self.hc) else { return false };
        let Some(mi) = h.mscs.iter().position(|m| m.id == self.id) else { return false };
        if h.scsi(mi, self.lun, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], false, 0).is_ok() { return true; }
        // ILLEGAL REQUEST: many sticks do not know the command
        if h.scsi(mi, self.lun, &[0x03, 0, 0, 0, 18, 0], true, 18).is_ok() { self.no_cache = unsafe { *phys_to_virt(h.mscs[mi].data).add(2) } & 15 == 5; }
        self.no_cache
    }
    fn wait(&mut self) { while self.look() | self.reap() { crate::arch::smp::serve(); core::hint::spin_loop(); } }
    fn rw(&mut self, lba: u64, buf: *mut u8, len: usize, write: bool) -> bool {
        while self.look() { crate::arch::smp::serve(); core::hint::spin_loop(); }
        self.clear_of(lba, (len / self.bs) as u64);
        let mut hcs = HCS.lock();
        let Some(h) = hcs.get_mut(self.hc) else { return false };
        let Some(mi) = h.mscs.iter().position(|m| m.id == self.id) else { return false };
        let data = phys_to_virt(h.mscs[mi].data);
        let mut done = 0usize;
        while done < len {
            let mut n = ((len - done) / self.bs).min(if h.mscs[mi].small { 4096 } else { MSC_BUF } / self.bs);
            if n == 0 { return false; }
            let l = lba + (done / self.bs) as u64;
            if write { unsafe { core::ptr::copy_nonoverlapping(buf.add(done), data, n * self.bs); } }
            let mut ok = false;
            for _ in 0..3 {
                let (c, cl) = self.cdb(write, l, n);
                match h.scsi(mi, self.lun, &c[..cl], !write, n * self.bs) {
                    Ok(m) if m == n * self.bs => { ok = true; break; }
                    _ => {
                        let _ = h.scsi(mi, self.lun, &[0x03, 0, 0, 0, 18, 0], true, 18);
                        if h.mscs[mi].small { n = n.min(4096 / self.bs); self.most = 4096; }
                        // (what the disk had to say is where the data was)
                        if write { unsafe { core::ptr::copy_nonoverlapping(buf.add(done), data, n * self.bs); } }
                    }
                }
            }
            if !ok { return false; }
            if !write { unsafe { core::ptr::copy_nonoverlapping(data, buf.add(done), n * self.bs); } }
            done += n * self.bs;
        }
        true
    }
}

impl crate::drivers::block::Disk for UsbDisk {
    fn sector_size(&self) -> usize { self.bs }
    fn sectors(&self) -> u64 { self.sectors }
    fn max_xfer(&self) -> usize { self.most }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> bool { self.rw(lba, buf.as_mut_ptr(), buf.len(), false) }
    /// The controller is free for others while the device works; what it reports
    /// about them is left for those who have the kernel lock.
    fn fetch(&mut self, lba: u64, bytes: usize, sink: &mut dyn FnMut(usize, &[u8])) -> bool {
        let (n, id) = (bytes / self.bs, self.id);
        if self.going.is_some() || n == 0 || lba + n as u64 > self.sectors { return false; }
        if self.tags.iter().any(|t| t.1 < lba + n as u64 && lba < t.1 + t.2) { return false; }
        if let Some(ok) = self.fetch_parts(lba, bytes, sink) { return ok; }
        if bytes > MSC_BUF || !self.tags.is_empty() { return false; }
        let (c, l) = self.cdb(false, lba, n);
        let mut begun = false;
        let since = pit::uptime_us();
        loop {
            if let Some(mut hcs) = HCS.try_lock() {
                let Some(h) = hcs.get_mut(self.hc) else { return false };
                let Some(mi) = h.mscs.iter().position(|m| m.id == id) else { return false };
                if !begun {
                    let m = &h.mscs[mi];
                    if m.stuck || m.quiet >= QUIET || m.small && bytes > 4096 { return false; }
                    h.begin(mi, self.lun, &c[..l], true, bytes);
                    begun = true;
                }
                while h.own_event(mi) {}
                match h.mscs[mi].job.as_ref().map(|j| (j.stage, j.moved)) {
                    Some((Stage::Done(ok), n)) => {
                        h.mscs[mi].job = None;
                        if !ok || n != bytes { return false; }
                        h.mscs[mi].quiet = 0;
                        break;
                    }
                    // (`read` clears it up and tries again)
                    Some((Stage::Command | Stage::Data | Stage::Status, _)) => if pit::uptime_us() - since > h.mscs[mi].patience(false) { h.mscs[mi].lost(); return false; },
                    _ => { h.mscs[mi].job = None; return false; }
                }
            }
            crate::arch::smp::serve();
            core::hint::spin_loop();
        }
        // (nobody else uses the buffer: the disk is ours)
        let data = { let Some(hcs) = HCS.try_lock() else { return false }; hcs.get(self.hc).and_then(|h| h.mscs.iter().find(|m| m.id == id)).map(|m| m.data) };
        let Some(data) = data else { return false };
        sink(0, unsafe { core::slice::from_raw_parts(phys_to_virt(data), bytes) });
        true
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> bool { self.rw(lba, buf.as_ptr() as *mut u8, buf.len(), true) }
    fn flush(&mut self) -> bool { self.wait(); self.no_cache || self.empty() }
    fn begin_write(&mut self, lba: u64, buf: &[u8]) -> bool {
        while self.look() { crate::arch::smp::serve(); core::hint::spin_loop(); }
        let n = buf.len() / self.bs;
        if n == 0 || lba + n as u64 > self.sectors { return false; }
        if self.tagged() && self.begin_parts(lba, buf) { return true; }
        self.wait();
        // (what was meant for one that takes several commands)
        if buf.len() > MSC_BUF { return self.rw(lba, buf.as_ptr() as *mut u8, buf.len(), true); }
        let (c, l) = self.cdb(true, lba, n);
        let mut hcs = HCS.lock();
        let Some(h) = hcs.get_mut(self.hc) else { return false };
        let Some(mi) = h.mscs.iter().position(|m| m.id == self.id) else { return false };
        if h.mscs[mi].small && buf.len() > 4096 { drop(hcs); return self.rw(lba, buf.as_ptr() as *mut u8, buf.len(), true); }
        if h.mscs[mi].quiet >= QUIET { return false; }
        if h.mscs[mi].stuck { h.msc_reset(mi); }
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), phys_to_virt(h.mscs[mi].data), n * self.bs); }
        h.begin(mi, self.lun, &c[..l], false, n * self.bs);
        self.going = Some((lba, n * self.bs));
        true
    }
    fn begin_flush(&mut self) -> bool {
        self.wait();
        if self.no_cache || self.tagged() && self.begin_sync() { return true; }
        let mut hcs = HCS.lock();
        let Some(h) = hcs.get_mut(self.hc) else { return false };
        let Some(mi) = h.mscs.iter().position(|m| m.id == self.id) else { return false };
        if h.mscs[mi].quiet >= QUIET { return false; }
        if h.mscs[mi].stuck { h.msc_reset(mi); }
        h.begin(mi, self.lun, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], false, 0);
        self.going = Some((0, 0));
        true
    }
    fn poll(&mut self) -> (bool, bool) {
        if self.reap() { return (self.tags.iter().any(|t| t.2 > 0), self.tags.iter().any(|t| t.2 == 0)); }
        if !self.look() { return (false, false); }
        let write = self.going.is_some_and(|g| g.1 > 0);
        (write, !write)
    }
    fn room(&mut self) -> Option<bool> {
        // (enough for the largest write)
        if self.tagged() { let (free, all) = self.lanes_free(); return Some(free >= (self.most / MSC_BUF).min(all)); }
        Some(!(self.look() | self.reap()))
    }
    fn finish(&mut self) { self.wait(); }
    fn failed(&mut self) -> bool { core::mem::take(&mut self.failed) }
    fn model(&self) -> String { self.model.clone() }
    fn serial(&self) -> String { self.serial.clone() }
    fn kind(&self) -> &'static str { "USB" }
}

/// An interface of class HID: interrupt endpoint (address, max packet, interval), input fields
struct HidIf { iface: u8, boot: bool, proto: u8, rlen: u16, ep: Option<(u8, u32, u8)>, fields: Vec<Field>,
    /// the endpoint for what goes to it, if it has one; the description of its reports, as it came
    out: Option<u8>, desc: Vec<u8>,
    /// what can be sent to it (none: it does not say)
    outs: Option<Vec<Field>> }
impl HidIf {
    /// From its descriptor (`d`: whole ones here and in `take`)
    fn new(d: &[u8]) -> HidIf { HidIf { iface: d[2], boot: d[6] == 1, proto: d[7], rlen: 0, ep: None, out: None, desc: Vec::new(), fields: Vec::new(), outs: None } }
    /// ... and those behind it
    fn take(&mut self, d: &[u8]) {
        if d[1] == 0x21 && d.len() >= 9 && d[6] == 0x22 { self.rlen = u16::from_le_bytes([d[7], d[8]]); }
        if d[1] != 5 || d.len() < 7 || d[3] & 3 != 3 || d[2] & 0x7F == 0 { return; }
        if d[2] & 0x80 == 0 { self.out = self.out.or(Some(d[2])); }
        else if self.ep.is_none() { self.ep = Some((d[2], (u16::from_le_bytes([d[4], d[5]]) & 0x7FF) as u32, d[6])); }
    }
    /// The first setting of interface `iface` in a configuration, if it is one of these.
    fn find(cfg: &[u8], iface: u8) -> Option<HidIf> {
        let mut all = descs(cfg).skip_while(|d| !(d[1] == 4 && d.len() >= 9 && d[2] == iface && d[3] == 0));
        let mut h = all.next().filter(|d| d[5] == 3).map(HidIf::new)?;
        for d in all.take_while(|d| d[1] != 4) { h.take(d); }
        Some(h)
    }
    fn is_kbd(&self) -> bool { self.boot && self.proto == 1 || self.keys() && !self.pointer() }
    /// it says where on the screen, not how far
    fn absolute(&self) -> bool { self.pointer() && self.fields.iter().any(|f| (f.page, f.usage) == (1, 0x30) && !f.relative && !matches!(f.top, (0x0D | 2, _) | (1, 4) | (1, 5))) }
    /// keys as a keyboard's, whichever protocol its interface claims
    fn keys(&self) -> bool { self.fields.iter().any(|f| f.page == 7 && matches!(f.top, (1, 6 | 7))) }
    fn has(&self, page: u16, usage: u16) -> bool { self.fields.iter().any(|f| f.page == page && f.usage == usage && f.variable && f.top.0 != 0x0D) }
    fn pointer(&self) -> bool { self.has(1, 0x30) && self.has(1, 0x31) && self.has(9, 1) && !self.fields.iter().any(|f| matches!(f.top, (1, 4) | (1, 5))) } // (no joysticks)
    fn media(&self) -> bool { self.fields.iter().any(|f| f.page == 0x0C && f.top.0 == 0x0C) }
}
/// An absolute pointer has appeared: /dev/input/event4 is made in process context
pub(super) static TABLET_NEW: AtomicBool = AtomicBool::new(false);

// ------------------------------------------------------------ usbfs (/dev/bus/usb)

/// Cameras found (with their descriptors) or gone: (uid, bus, device number)
static VIDEO: Mutex<Vec<(u32, u8, u8, Option<Vec<u8>>)>> = Mutex::new(Vec::new());
pub fn video_news() -> Vec<(u32, u8, u8, Option<Vec<u8>>)> { VIDEO.try_lock().map(|mut v| core::mem::take(&mut *v)).unwrap_or_default() }
/// The same for sound
static AUDIO: Mutex<Vec<(u32, u8, u8, Option<Vec<u8>>)>> = Mutex::new(Vec::new());
pub fn audio_news() -> Vec<(u32, u8, u8, Option<Vec<u8>>)> { AUDIO.try_lock().map(|mut v| core::mem::take(&mut *v)).unwrap_or_default() }

/// Devices added (true) or removed: (bus, device number = slot); the nodes
/// are made in process context (service_usbfs).
///
/// To the outside a device's number is its slot + 1: the first is the
/// controller, as everywhere.
static USB_NODES: Mutex<Vec<(u8, u8, Option<alloc::boxed::Box<super::usbsysfs::Info>>)>> = Mutex::new(Vec::new());

/// Devices whose configuration was chosen: bus, slot, its number and how many interfaces it has.
static USB_CONFIGS: Mutex<Vec<(u8, u8, u8, u8)>> = Mutex::new(Vec::new());
/// There is something in one of these two.
static NODES: AtomicBool = AtomicBool::new(false);

/// Create and remove /dev/bus/usb nodes (from syscall context).
pub fn service_usbfs() {
    use crate::fs::vfs;
    super::evdev::service();
    if TABLET_NEW.swap(false, Ordering::AcqRel) && vfs::lookup("/dev/input/event4", true).is_err() { crate::drivers::input::register(crate::drivers::input::TABLET); }
    nodes();
    hidraw::service();
}

/// Their files in /dev and /sys (nothing of ours is locked).
fn nodes() {
    if !NODES.swap(false, Ordering::AcqRel) { return; }
    let ev = core::mem::take(&mut *USB_NODES.lock());
    for (bus, num, info) in ev { match info { Some(i) => super::usbsysfs::add(&i), None => super::usbsysfs::remove(bus, num) } }
    let c = core::mem::take(&mut *USB_CONFIGS.lock());
    for (bus, slot, v, n) in c { super::usbsysfs::configured(bus, slot + 1, v, n); }
}

/// Has this configuration an interface that nobody has taken and that one of
/// OpenBSD's drivers may know (networks, modems, those of the maker's own)?
fn spare(cfg: &[u8], claims: &[(u8, usize)]) -> bool {
    let mut i = 0;
    while i + 2 <= cfg.len() && cfg[i] >= 2 && i + cfg[i] as usize <= cfg.len() {
        if cfg[i + 1] == 4 && cfg[i] >= 9 && matches!(cfg[i + 5], 2 | 0xE0 | 0xEF | 0xFF) && !claims.iter().any(|c| c.0 == cfg[i + 2]) { return true; }
        i += cfg[i] as usize;
    }
    false
}

/// The descriptors in `b`, one after the other, up to the first that cannot be one: each has its length,
/// of at least 2, and its type.
fn descs(b: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = b;
    core::iter::from_fn(move || { let n = *rest.first()? as usize; if n < 2 || n > rest.len() { return None; } let d; (d, rest) = rest.split_at(n); Some(d) })
}
/// What an endpoint context says of its ring; or of its table of streams, which has its size in the low bits
/// of the address: 4 places for 1, 8 for 2 ...
fn pipe_of(ring: u64) -> (u32, u64) { match ring & 15 { 0 => (0, ring | 1), n => ((n as u32) << 10 | 1 << 15, ring & !15) } }
fn dev_of(hc: &Hc, slot: u8) -> Option<usize> { hc.devs.iter().position(|d| d.slot == slot) }

/// read(): the device descriptor followed by the configuration descriptors. (A file belongs to the
/// device it was opened for, `uid`: another one can get the same number later.)
pub fn usbfs_read(id: u16, uid: u32, off: u64, buf: &mut [u8]) -> i64 {
    let desc = {
        let hcs = HCS.lock();
        let Some(d) = hcs.get(((id >> 8) as usize).wrapping_sub(1)).and_then(|hc| hc.devs.iter().find(|d| d.uid == uid)) else { return -19 };
        d.desc.clone()
    };
    let Some(rest) = usize::try_from(off).ok().and_then(|o| desc.get(o..)) else { return 0 };
    let n = buf.len().min(rest.len());
    buf[..n].copy_from_slice(&rest[..n]);
    n as i64
}

pub fn usbfs_poll(id: u16, uid: u32, key: usize) -> u16 {
    let Some(hcs) = HCS.try_lock() else { return 0 };
    let Some(hc) = hcs.get(((id >> 8) as usize).wrapping_sub(1)) else { return 0x18 };
    if hc.at(uid).is_err() { return 0x18 | 4; } // POLLERR | POLLHUP (and reapable)
    if hc.urbs.iter().any(|u| u.key == key && u.uptr != 0 && u.done) { 4 | 0x100 } else { 0 } // POLLOUT | POLLWRNORM
}

/// The open file is closed: cancel its URBs, release its interfaces.
pub fn usbfs_close(id: u16, uid: u32, key: usize) {
    let mut hcs = HCS.lock();
    let Some(hc) = hcs.get_mut(((id >> 8) as usize).wrapping_sub(1)) else { return };
    hc.cancel(|u| u.key == key);
    let ended: Vec<Urb> = hc.urbs.extract_if(.., |u| u.key == key).collect();
    if let Ok(d) = hc.at(uid) { hc.devs[d].claims.retain(|c| c.1 != key); }
    drop(hcs);
    drop(ended);
}

pub enum UIoctl { Done(i64), Block(u64) }

fn rd32(b: &[u8], o: usize) -> u32 { b.get(o..o + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())) }
fn rd64(b: &[u8], o: usize) -> u64 { rd32(b, o) as u64 | (rd32(b, o + 4) as u64) << 32 }

/// An ioctl of usbfs. What the program has in its memory is read before the controllers are locked, and
/// written when they are not any more.
pub fn usbfs_ioctl(id: u16, uid: u32, key: usize, req: u64, arg: u64, nonblock: bool, write: bool) -> UIoctl {
    use UIoctl::Done;
    let (nr, size) = ((req & 0xFF) as u32, ((req >> 16) & 0x3FFF) as usize);
    if (req >> 8) & 0xFF != 0x55 { return Done(-25); }
    if !write { return Done(-1); }
    // The size of what `arg` points to belongs to the request, and tells a 32-bit program from another.
    let narrow = match (nr, size) {
        (0 | 2, 24) | (10, 56) | (12 | 13, 8) | (18, 16) => false,
        (0 | 2, 16) | (10, 44) | (12 | 13, 4) | (18, 12) => true,
        (3 | 5 | 15 | 16 | 21 | 26 | 30, 4) | (4 | 17, 8) | (8, 260) | (27, 264) | (11 | 20 | 31, 0) => false,
        (32, 1..) => false,
        _ => return Done(-25),
    };
    let r = match nr {
        12 | 13 => match reap(id, uid, key) {
            Ok(Some(u)) => deliver(u, arg),
            Ok(None) if nr == 13 || nonblock => Err(-11),
            Ok(None) => return UIoctl::Block(crate::proc::soon(20)),
            Err(e) => Err(e),
        },
        10 => Urb::read(key, arg, narrow).and_then(|u| usbfs_on(id, uid, |hc| hc.submit(uid, u)).map(|_| 0)),
        0 => usbfs_control(id, uid, key, arg, narrow),
        2 => usbfs_bulk(id, uid, key, arg, narrow),
        _ => usbfs_simple(id, uid, key, nr, size, arg),
    };
    Done(r.unwrap_or_else(|e| e))
}

/// After the failure of a program (guard.rs). Whoever locks the controllers next may have others locked.
pub fn let_go() {
    crate::guard::unlock(&HCS);
    for h in HCS.lock().iter_mut() { h.naps = false; }
}

/// Do something with the controller of a device for a program. It may `nap`: nothing else is locked.
fn usbfs_on<R>(id: u16, uid: u32, f: impl FnOnce(&mut Hc) -> Result<R, i64>) -> Result<R, i64> {
    let mut hcs = HCS.lock();
    let hc = hcs.get_mut(((id >> 8) as usize).wrapping_sub(1)).filter(|h| !h.off).ok_or(-19i64)?;
    hc.at(uid)?;
    hc.naps = true;
    crate::guard::test("usbfs");
    let r = f(hc);
    hc.naps = false;
    r
}

/// CONTROL { bRequestType, bRequest, wValue, wIndex, wLength, timeout, data }
fn usbfs_control(id: u16, uid: u32, key: usize, arg: u64, narrow: bool) -> Result<i64, i64> {
    let b = crate::syscall::uslice(arg, if narrow { 16 } else { 24 })?.to_vec();
    let setup: [u8; 8] = b[..8].try_into().unwrap();
    let (len, ms, data) = (u16::from_le_bytes([setup[6], setup[7]]) as usize, rd32(&b, 8) as u64, if narrow { rd32(&b, 12) as u64 } else { rd64(&b, 16) });
    if len > 4096 { return Err(-22); }
    let input = setup[0] & 0x80 != 0;
    let mut mem = alloc::vec![0u8; len];
    if !input { mem.copy_from_slice(crate::syscall::uslice(data, len)?); }
    let n = usbfs_on(id, uid, |hc| {
        hc.may(uid, key, &setup)?;
        if let Some(r) = hc.sets(uid, key, &setup) { return r.map(|_| 0); }
        let slot = hc.devs[hc.at(uid)?].slot;
        let page = pmm::alloc_zeroed().ok_or(-12i64)?;
        unsafe { core::ptr::copy_nonoverlapping(mem.as_ptr(), phys_to_virt(page), len); }
        let r = hc.control_for(slot, setup, page, len as u16, if ms == 0 { u64::MAX } else { ms });
        let n = if input { len.saturating_sub(hc.ctrl_resid as usize) } else { len };
        if r.is_ok() && input { unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(page) as *const u8, mem.as_mut_ptr(), n); } }
        hc.let_go(page);
        r.map(|_| n)
    })?;
    if input && n > 0 { crate::syscall::put_bytes(data, &mem[..n])?; }
    Ok(n as i64)
}

/// BULK { ep, len, timeout, data }: one request, up to its end
fn usbfs_bulk(id: u16, uid: u32, key: usize, arg: u64, narrow: bool) -> Result<i64, i64> {
    let b = crate::syscall::uslice(arg, if narrow { 16 } else { 24 })?.to_vec();
    let (ep, len, ms, data) = (rd32(&b, 0) as u8, rd32(&b, 4) as usize, rd32(&b, 8) as u64, if narrow { rd32(&b, 12) as u64 } else { rd64(&b, 16) });
    if rd32(&b, 0) > 255 { return Err(-22); }
    let u = Urb::new(key, 0, narrow, 3, ep, 0, data, len, Vec::new())?;
    let u = usbfs_on(id, uid, |hc| { let seq = hc.submit(uid, u)?; hc.finish(seq, ms) })?;
    if u.status < 0 { return Err(u.status as i64); }
    if ep & 0x80 != 0 { u.copy_out(data, u.actual)?; }
    Ok(u.actual as i64)
}

/// The requests with small arguments, or none.
fn usbfs_simple(id: u16, uid: u32, key: usize, nr: u32, size: usize, arg: u64) -> Result<i64, i64> {
    use crate::syscall::put_bytes;
    let given = match nr { 3 | 5 | 15 | 16 | 21 => 4, 4 | 8 | 18 => 8, 27 => 264, _ => 0 };
    let b = crate::syscall::uslice(arg, given)?.to_vec();
    let (a, second) = (rd32(&b, 0), rd32(&b, 4));
    // (interfaces and endpoints have small numbers: 257 is not 1)
    if given != 0 && nr != 5 && a > 255 { return Err(-22); }
    let one = a as u8;
    let speed = |d: &Dev| match d.speed { 2 => 1u32, 1 => 2, 3 => 3, 4 => 5, _ => 6 };
    match nr {
        3 | 21 => usbfs_on(id, uid, |hc| { // RESETEP, CLEAR_HALT
            let di = hc.at(uid)?;
            let iface = hc.iface_with(di, one).ok_or(-2i64)?;
            hc.own(uid, iface, key)?;
            let di = hc.at(uid)?;
            if let Some(k) = hc.devs[di].ueps.iter().position(|e| e.addr == one) { hc.reset_uep(di, k); }
            let slot = hc.devs[di].slot;
            if nr == 21 { hc.control_for(slot, [0x02, 1, 0, 0, one, 0, 0, 0], 0, 0, 1000)?; }
            Ok(0)
        }),
        4 => usbfs_on(id, uid, |hc| { if second > 255 { return Err(-22); } hc.own(uid, one, key)?; hc.set_iface(uid, one, second as u8) }), // SETINTERFACE
        5 => usbfs_on(id, uid, |hc| { // SETCONFIGURATION
            let v = a as i32;
            if v < 0 || v == hc.devs[hc.at(uid)?].cfg_val as i32 { return Ok(0); }
            if v > 255 { return Err(-22); }
            hc.set_config(uid, key, v as u8)
        }),
        8 => { // GETDRIVER { interface, driver[256] }
            let name = usbfs_on(id, uid, |hc| { let di = hc.at(uid)?; hc.driver(di, one).ok_or(-61) })?;
            let mut out = alloc::vec![0u8; 260];
            out[0..4].copy_from_slice(&a.to_le_bytes());
            out[4..4 + name.len()].copy_from_slice(name.as_bytes());
            put_bytes(arg, &out).map(|_| 0)
        }
        11 => usbfs_on(id, uid, |hc| { // DISCARDURB (arg = the URB's user address)
            let seq = hc.urbs.iter().find(|u| arg != 0 && u.key == key && u.uptr == arg && !u.done).map(|u| u.seq).ok_or(-22i64)?;
            hc.cancel(|u| u.seq == seq);
            Ok(0)
        }),
        15 => usbfs_on(id, uid, |hc| hc.own(uid, one, key).map(|_| 0)), // CLAIMINTERFACE
        27 => usbfs_on(id, uid, |hc| { // DISCONNECT_CLAIM { interface, flags, driver }: 1 only from this driver, 2 not from this one
            let di = hc.at(uid)?;
            if let Some(n) = hc.driver(di, one) {
                let same = b[8..].starts_with(n.as_bytes()) && b.get(8 + n.len()).is_none_or(|c| *c == 0);
                if second & 1 != 0 && !same || second & 2 != 0 && same { return Err(-16); }
            }
            if hc.devs[di].claims.contains(&(one, 0)) { hc.hid_detach(uid, one)?; }
            hc.own(uid, one, key).map(|_| 0)
        }),
        16 => usbfs_on(id, uid, |hc| { // RELEASEINTERFACE
            let di = hc.at(uid)?;
            let i = hc.devs[di].claims.iter().position(|c| *c == (one, key)).ok_or(-22i64)?;
            hc.devs[di].claims.remove(i);
            let (slot, eps): (u8, Vec<u8>) = (hc.devs[di].slot, hc.devs[di].ueps.iter().filter(|e| e.iface == one).map(|e| e.dci).collect());
            hc.cancel(|u| u.slot == slot && u.key == key && eps.contains(&u.dci));
            Ok(0)
        }),
        17 => { // CONNECTINFO { devnum, slow }
            let (num, slow) = usbfs_on(id, uid, |hc| { let d = &hc.devs[hc.at(uid)?]; Ok((d.slot as u32 + 1, (d.speed == 2) as u32)) })?;
            let mut out = [0u8; 8];
            out[..4].copy_from_slice(&num.to_le_bytes()); out[4..].copy_from_slice(&slow.to_le_bytes());
            put_bytes(arg, &out).map(|_| 0)
        }
        // IOCTL { ifno, ioctl_code, data }: DISCONNECT / CONNECT a kernel driver
        18 => usbfs_on(id, uid, |hc| match second & 0xFF {
            22 => hc.hid_detach(uid, one).map(|_| 0),
            // (how many drivers have taken it)
            23 => { if !hc.iface_exists(hc.at(uid)?, one) { return Err(-22); } match hc.hid_attach(uid, one) { Ok(()) => Ok(1), Err(-61) => Ok(0), Err(e) => Err(e) } }
            _ => Err(-25),
        }),
        // RESET (the port is not reset; endpoints keep their state), DROP_PRIVILEGES
        20 | 30 => usbfs_on(id, uid, |_| Ok(0)),
        26 => put_bytes(arg, &0u32.to_le_bytes()).map(|_| 0), // GET_CAPABILITIES
        31 => usbfs_on(id, uid, |hc| Ok(speed(&hc.devs[hc.at(uid)?]) as i64)), // GET_SPEED
        32 => { // CONNINFO_EX(size) { size, busnum, devnum, speed, num_ports, ports[7] }
            let out = usbfs_on(id, uid, |hc| {
                let d = &hc.devs[hc.at(uid)?];
                let mut out = [0u8; 24];
                for (k, v) in [24, (id >> 8) as u32, d.slot as u32 + 1, speed(d)].into_iter().enumerate() { out[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes()); }
                let ports = core::iter::once(d.root).chain((0..d.depth.min(6)).map(|k| (d.route >> (4 * k) & 0xF) as u8).filter(|p| *p != 0));
                for (k, p) in ports.take(7).enumerate() { out[17 + k] = p; out[16] = k as u8 + 1; }
                Ok(out)
            })?;
            put_bytes(arg, &out[..size.min(24)]).map(|_| 0)
        }
        _ => Err(-25),
    }
}

/// The oldest request of a file that has ended. (Also when the device is gone, but then there is an
/// end to it.)
fn reap(id: u16, uid: u32, key: usize) -> Result<Option<Urb>, i64> {
    let mut hcs = HCS.lock();
    let hc = hcs.get_mut(((id >> 8) as usize).wrapping_sub(1)).ok_or(-19i64)?;
    let i = hc.urbs.iter().enumerate().filter(|(_, u)| u.key == key && u.done && u.uptr != 0).min_by_key(|(_, u)| u.seq).map(|(i, _)| i);
    match i { Some(i) => Ok(Some(hc.urbs.remove(i))), None => hc.at(uid).map(|_| None) }
}

/// Tell the program how its request ended: in the request itself, and its address at `arg`.
fn deliver(u: Urb, arg: u64) -> Result<i64, i64> {
    use crate::syscall::put_bytes;
    let (at_actual, at_errors, at_packets) = if u.narrow { (20, 32, 44) } else { (28, 40, 56) };
    let (mut bad, mut status) = (0i32, u.status);
    if u.ty == 0 {
        // (each packet has its place, however much came)
        if u.dci & 1 == 1 { u.copy_out(u.ubuf, u.len)?; }
        for (j, p) in u.packets.iter().enumerate() {
            bad += (p.status != 0) as i32;
            let mut b = [0u8; 8];
            b[..4].copy_from_slice(&p.actual.to_le_bytes()); b[4..].copy_from_slice(&p.status.to_le_bytes());
            put_bytes(u.uptr + at_packets + 4 + 12 * j as u64, &b)?;
        }
        if status == -115 { status = 0; }
    } else if u.status >= 0 && u.actual > 0 && u.input() {
        // (control: after the 8-byte setup packet)
        u.copy_out(u.ubuf + if u.ty == 2 { 8 } else { 0 }, u.actual)?;
    }
    put_bytes(u.uptr + 4, &status.to_le_bytes())?;
    put_bytes(u.uptr + at_actual, &(u.actual as i32).to_le_bytes())?;
    put_bytes(u.uptr + at_errors, &bad.to_le_bytes())?;
    if u.narrow { put_bytes(arg, &(u.uptr as u32).to_le_bytes())? } else { put_bytes(arg, &u.uptr.to_le_bytes())? }
    Ok(0)
}

/// Bytes `at..at + len` of these pages as pieces for the controller: none
/// crosses 64 KiB. One transfer, whose last piece says so.
fn pieces(pages: &[u64], at: usize, len: usize, out: &mut Vec<(u64, u32, bool)>) {
    let from = out.len();
    let (mut off, end) = (at, at + len);
    while off < end {
        let p = pages[off / 4096] + (off % 4096) as u64;
        let n = (4096 - off % 4096).min(end - off) as u32;
        match out[from..].last_mut() { Some(l) if l.0 + l.1 as u64 == p && l.0 >> 16 == p >> 16 => l.1 += n, _ => out.push((p, n, false)) }
        off += n as usize;
    }
    if out.len() == from { out.push((pages[0], 0, false)); }
    out.last_mut().unwrap().2 = true;
}

fn ep_dci(ep: u8) -> u8 { (ep & 0xF) * 2 + if ep & 0x80 != 0 { 1 } else { 0 } }

impl Urb {
    /// SUBMITURB: what the program says in its memory (nothing is locked).
    fn read(key: usize, at: u64, narrow: bool) -> Result<Urb, i64> {
        let b = crate::syscall::uslice(at, if narrow { 44 } else { 56 })?.to_vec();
        let (ty, ep, flags) = (b[0], b[1], rd32(&b, 8));
        let (ubuf, len, n) = if narrow { (rd32(&b, 12) as u64, rd32(&b, 16), rd32(&b, 24)) } else { (rd64(&b, 16), rd32(&b, 24), rd32(&b, 36)) };
        let mut packets = Vec::new();
        if ty == 0 {
            // usbdevfs_iso_packet_desc { length, actual_length, status } behind the request
            let n = n as usize;
            if n == 0 || n > MAX_PACKETS { return Err(-22); }
            let d = crate::syscall::uslice(at + if narrow { 44 } else { 56 }, n * 12)?.to_vec();
            packets.extend(d.chunks_exact(12).map(|p| Packet { len: rd32(p, 0), actual: 0, status: -18, done: false }));
        }
        Urb::new(key, at, narrow, ty, ep, flags, ubuf, len as usize, packets)
    }

    /// A request with its memory, and what goes out copied into it.
    fn new(key: usize, uptr: u64, narrow: bool, ty: u8, ep: u8, flags: u32, ubuf: u64, len: usize, packets: Vec<Packet>) -> Result<Urb, i64> {
        URB_COUNT.fetch_add(1, Ordering::Relaxed); // (`drop` takes it back)
        let mut u = Urb { key, uptr, narrow, slot: 0, dci: if ty == 2 { 1 } else { ep_dci(ep) }, ep, ty, flags, ubuf, len, pages: Vec::new(), trbs: Vec::new(), first: (0, 0), done: false, status: -115, actual: 0, seq: 0, parts: Vec::new(), waits: true, packets, of: Vec::new() };
        if URB_COUNT.load(Ordering::Relaxed) > URB_COUNT_MAX { return Err(-12); }
        let mut from = ubuf;
        match ty {
            2 => {
                if len < 8 { return Err(-22); }
                let setup = crate::syscall::uslice(ubuf, 8)?.to_vec();
                u.len = u16::from_le_bytes([setup[6], setup[7]]) as usize;
                if u.len + 8 > len || u.len > 4096 { return Err(-22); }
                u.trbs = alloc::vec![(rd64(&setup, 0), 0)]; // (`setup` reads it)
                from += 8;
            }
            0 => u.len = u.packets.iter().fold(0usize, |a, p| a.saturating_add(p.len as usize)),
            1 | 3 => {}
            _ => return Err(-22),
        }
        if u.len > 1 << 20 { return Err(-22); }
        // memory in pieces as large as there are
        let n = u.len.div_ceil(4096).max(1);
        if URB_PAGES.load(Ordering::Relaxed) + n > URB_PAGES_MAX { return Err(-12); }
        while u.pages.len() < n {
            let mut want = (n - u.pages.len()).min(16);
            let at = loop { match if want == 1 { pmm::alloc_zeroed() } else { pmm::alloc_contig(want) } { Some(p) => break p, None if want == 1 => return Err(-12), None => want /= 2 } };
            // (nothing that was in it before may reach the program)
            if want > 1 { unsafe { core::ptr::write_bytes(phys_to_virt(at), 0, want * 4096); } }
            for j in 0..want { u.pages.push(at + 4096 * j as u64); }
            URB_PAGES.fetch_add(want, Ordering::Relaxed);
        }
        if !u.input() && u.len > 0 { u.fill(crate::syscall::uslice(from, u.len)?); }
        Ok(u)
    }
    /// One of ours to an interrupt endpoint, with these bytes.
    fn ours(ep: u8, data: &[u8]) -> Result<Urb, i64> {
        // (made like one that brings something: there is no program to copy from)
        let mut u = Urb::new(0, 0, false, 3, ep | 0x80, 0, 0, data.len(), Vec::new())?;
        (u.ep, u.dci) = (ep, ep_dci(ep));
        u.fill(data);
        Ok(u)
    }
    fn fill(&mut self, src: &[u8]) {
        for (part, &p) in src.chunks(4096).zip(&self.pages) { unsafe { core::ptr::copy_nonoverlapping(part.as_ptr(), phys_to_virt(p), part.len()); } }
    }
    /// The request of a control transfer that is not on its way yet.
    fn setup(&self) -> [u8; 8] { self.trbs.first().map_or(0, |t| t.0).to_le_bytes() }
    /// Does it bring something?
    fn input(&self) -> bool { if self.ty == 2 { self.ep & 0x80 != 0 || self.trbs.first().is_some_and(|t| t.0 & 0x80 != 0) } else { self.ep & 0x80 != 0 } }

    /// The first `n` bytes that came, to the program (nothing is locked).
    fn copy_out(&self, to: u64, n: usize) -> Result<(), i64> {
        for (k, &p) in self.pages.iter().enumerate() {
            let m = n.min(self.len).saturating_sub(k * 4096).min(4096);
            if m == 0 { break; }
            crate::syscall::put_bytes(to + (k * 4096) as u64, unsafe { core::slice::from_raw_parts(phys_to_virt(p), m) })?;
        }
        Ok(())
    }
}

impl Hc {
    /// A transfer event for a usbfs endpoint. True when it was one.
    fn urb_event(&mut self, slot: u8, dci: u8, t: Trb) -> bool {
        let ptr = t[0] as u64 | (t[1] as u64) << 32;
        let code = t[2] >> 24;
        let resid = (t[2] & 0xFF_FFFF) as usize;
        let mut ours = false;
        if let Some(i) = self.urbs.iter().position(|u| u.slot == slot && u.dci == dci && !u.done && u.trbs.iter().any(|x| x.0 == ptr)) {
            ours = true;
            if code == 26 || code == 27 { return true; } // stopped (a cancel is in progress)
            if self.urbs[i].ty == 0 { self.packet_event(i, ptr, code, resid as u32); self.feed(slot, dci); return true; }
            let u = &mut self.urbs[i];
            let j = u.trbs.iter().position(|x| x.0 == ptr).unwrap_or(0);
            let before: usize = u.trbs[..j].iter().map(|x| x.1 as usize).sum();
            u.actual = (before + u.trbs[j].1 as usize).saturating_sub(resid).min(u.len);
            u.status = match code {
                1 => 0,
                13 => if u.flags & 1 != 0 && u.ty != 1 { -121 } else { 0 }, // URB_SHORT_NOT_OK -> EREMOTEIO
                6 => -32, 3 => -75, 4 => -71, 22 => -75, _ => -71,
            };
            u.done = true;
            if code != 1 && code != 13 {
                if let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot) { if let Some(e) = d.ueps.iter_mut().find(|e| e.dci == dci) { e.halted = true; } }
            }
            if self.urbs[i].uptr == 0 { crate::kthread::kwakeup(chan(self.urbs[i].seq)); }
            if matches!(code, 1 | 13) { self.feed(slot, dci); }
        } else if self.devs.iter().any(|d| d.slot == slot && d.ueps.iter().any(|e| e.dci == dci)) {
            ours = true; // a late event of a finished or cancelled URB
        }
        ours
    }

    /// A packet of isochronous request `i` has ended. Those before it that
    /// said nothing were left out: their time was missed.
    fn packet_event(&mut self, i: usize, ptr: u64, code: u32, resid: u32) {
        let (slot, dci, seq) = (self.urbs[i].slot, self.urbs[i].dci, self.urbs[i].seq);
        for u in self.urbs.iter_mut().filter(|u| u.slot == slot && u.dci == dci && !u.done && u.seq < seq) { u.done = true; }
        let u = &mut self.urbs[i];
        let j = u.trbs.iter().position(|x| x.0 == ptr).unwrap_or(0);
        let k = u.of[j];
        let p = &mut u.packets[k as usize];
        if p.done { return; } // (a short one tells twice)
        let before: u32 = (0..j).filter(|&x| u.of[x] == k).map(|x| u.trbs[x].1).sum();
        p.actual = (before + u.trbs[j].1).saturating_sub(resid).min(p.len);
        // babble: EOVERFLOW; no answer: EPROTO; too late: EXDEV
        p.status = match code { 1 | 13 => 0, 3 | 31 => -75, 4 | 6 => -71, 23 => -18, _ => -71 };
        p.done = true;
        u.actual += p.actual as usize;
        if k as usize + 1 == u.packets.len() { u.done = true; }
    }

    fn at(&self, uid: u32) -> Result<usize, i64> { self.devs.iter().position(|d| d.uid == uid).ok_or(-19) }
    /// A page that a control request used. (One the controller did not answer for stays where it is.)
    fn let_go(&mut self, page: u64) { if self.lost { self.lost = false; } else { pmm::free(page); } }

    /// The end of request `seq` of a program that waits for it. `ms` 0: however long it takes.
    fn finish(&mut self, seq: u64, ms: u64) -> Result<Urb, i64> {
        let start = pit::uptime_ms();
        loop {
            let i = self.urbs.iter().position(|u| u.seq == seq).ok_or(-19i64)?;
            if self.urbs[i].done { return Ok(self.urbs.swap_remove(i)); }
            let (gone, killed) = (pit::uptime_ms() - start, killed());
            if ms != 0 && gone >= ms || killed {
                self.cancel(|u| u.seq == seq);
                self.urbs.retain(|u| u.seq != seq);
                return Err(if killed { -4 } else { -110 });
            }
            if let Some(t) = self.next_event() { self.handle_async(t); continue; }
            if !self.nap(chan(seq), if ms == 0 { 100 } else { (ms - gone).min(100) }) {
                if gone > 5000 { self.cancel(|u| u.seq == seq); }
                core::hint::spin_loop();
            }
        }
    }

    /// Take back the requests of programs that `which` says and that have not ended: they end with ENOENT.
    fn cancel(&mut self, which: impl Fn(&Urb) -> bool) {
        let these: Vec<(u64, u8, u8)> = self.urbs.iter().filter(|u| !u.done && which(u)).map(|u| (u.seq, u.slot, u.dci)).collect();
        let mut eps: Vec<(u8, u8)> = these.iter().map(|t| (t.1, t.2)).collect();
        eps.sort_unstable();
        eps.dedup();
        for (slot, dci) in eps {
            let mine: Vec<u64> = these.iter().filter(|t| (t.1, t.2) == (slot, dci)).map(|t| t.0).collect();
            if dci != 1 { self.urb_cancel_ep(slot, dci, &mine); continue; }
            for seq in mine {
                let Some(id) = self.asks.iter().find(|a| a.urb == Some(seq)).map(|a| a.id) else { continue };
                if !self.unask(id) { continue; }
                let lost = core::mem::take(&mut self.lost);
                if let Some(u) = self.urbs.iter_mut().find(|u| u.seq == seq) { u.done = true; u.status = -2; u.actual = 0; if lost { u.pages.clear(); } }
            }
        }
    }

    /// A control request of a program was answered.
    fn urb_answered(&mut self, a: &Ask) {
        let Some(u) = self.urbs.iter_mut().find(|u| !u.done && Some(u.seq) == a.urb) else { return };
        u.done = true;
        u.actual = if a.end == Some(1) { u.len.saturating_sub(a.left as usize) } else { 0 };
        u.status = match a.end { Some(1) if a.left > 0 && u.flags & 1 != 0 => -121, Some(1) => 0, Some(6) => -32, Some(3) => -75, _ => -71 };
    }

    /// May this file send such a request? What concerns an interface or an endpoint is for whoever
    /// has taken it (or takes it now, when nobody has). Its address is not for programs.
    fn may(&mut self, uid: u32, key: usize, r: &[u8; 8]) -> Result<(), i64> {
        let di = self.at(uid)?;
        if r[0] == 0 && r[1] == 5 { return Err(-22); }
        if r[0] & 0x60 == 0x40 { return Ok(()); } // its maker's own
        // (what a printer is, is asked with the interface in the other byte)
        if r[0] == 0xA1 && r[1] == 0 && self.interfaces(di).any(|i| i[2] == r[5] && i[5] == 7) { return Ok(()); }
        let iface = match r[0] & 0x1F {
            1 => r[4],
            2 if r[4] & 0x7F != 0 => self.iface_with(di, r[4]).or_else(|| self.iface_with(di, r[4] ^ 0x80)).ok_or(-2i64)?,
            _ => return Ok(()),
        };
        self.own(uid, iface, key)
    }
    /// Requests that change what we know of the device: we make them ourselves.
    fn sets(&mut self, uid: u32, key: usize, r: &[u8; 8]) -> Option<Result<i64, i64>> {
        match (r[0], r[1]) { (0, 9) => Some(self.set_config(uid, key, r[2])), (1, 11) => Some(self.set_iface(uid, r[4], r[2])), _ => None }
    }
    /// Into another configuration, or the same from the start. Not while anybody else uses the device.
    fn set_config(&mut self, uid: u32, key: usize, v: u8) -> Result<i64, i64> {
        let d = &self.devs[self.at(uid)?];
        let slot = d.slot;
        if d.kind != Kind::Other || d.claims.iter().any(|c| c.1 != key) || d.ueps.iter().any(|e| e.iface == BSD_IFACE) || self.streams.iter().any(|s| s.uid == uid) { return Err(-16); }
        self.control_for(slot, [0, 9, v, 0, 0, 0, 0, 0], 0, 0, 5000)?;
        let di = self.at(uid)?;
        self.now_in(di, v);
        // every interface is in its first setting now, and the endpoints count from the start
        let mut ifs: Vec<u8> = self.devs[di].ueps.iter().map(|e| e.iface).chain(self.devs[di].claims.iter().map(|c| c.0)).collect();
        ifs.sort_unstable();
        ifs.dedup();
        for i in ifs {
            let there = v != 0 && self.iface_exists(di, i);
            if !there { self.devs[di].claims.retain(|c| c.0 != i); }
            self.open_iface(di, i, if there { Some(0) } else { None });
        }
        Ok(0)
    }
    fn set_iface(&mut self, uid: u32, iface: u8, alt: u8) -> Result<i64, i64> {
        let slot = self.devs[self.at(uid)?].slot;
        // (a device with one setting only need not know the request)
        if let Err(e) = self.control_for(slot, [0x01, 11, alt, 0, iface, 0, 0, 0], 0, 0, 5000) { if alt != 0 || e != -32 { return Err(e); } }
        let di = self.at(uid)?;
        match self.open_iface(di, iface, Some(alt)) { 0 => Ok(0), e => Err(e) }
    }

    /// Who drives an interface, by the names Linux has for them.
    fn driver(&self, di: usize, iface: u8) -> Option<&'static str> {
        let d = &self.devs[di];
        if d.kind == Kind::Hub { return Some("hub"); }
        if d.claims.iter().find(|c| c.0 == iface)?.1 != 0 { return Some("usbfs"); }
        Some(match (self.interfaces(di).find(|i| i[2] == iface).map_or(0, |i| i[5]), &d.kind) { (1, _) => "snd-usb-audio", (3, _) => "usbhid", (8, _) => if self.mscs.iter().any(|m| m.slot == d.slot && m.uas.is_some()) { "uas" } else { "usb-storage" }, (0x0E, _) => "uvcvideo", (_, Kind::Hid) => "xpad", _ => "kernel" })
    }

    /// The file has this interface, from now on if nobody had it. EBUSY: another file has, or a driver.
    fn own(&mut self, uid: u32, iface: u8, key: usize) -> Result<(), i64> {
        let di = self.at(uid)?;
        if let Some(c) = self.devs[di].claims.iter().find(|c| c.0 == iface) { return if c.1 == key { Ok(()) } else { Err(-16) }; }
        if self.devs[di].kind == Kind::Hub { return Err(-16); }
        if !self.iface_exists(di, iface) { return Err(-22); }
        self.configured(di);
        // (it was asked for its first configuration: that takes a while)
        let di = self.at(uid)?;
        if self.devs[di].claims.iter().any(|c| c.0 == iface && c.1 != key) { return Err(-16); }
        if !self.devs[di].ueps.iter().any(|e| e.iface == iface) { let r = self.open_iface(di, iface, Some(0)); if r < 0 { return Err(r); } }
        if !self.devs[di].claims.contains(&(iface, key)) { self.devs[di].claims.push((iface, key)); }
        Ok(())
    }

    /// The device is in this configuration now; /sys says so too (service_usbfs).
    fn now_in(&mut self, di: usize, v: u8) {
        self.devs[di].cfg_val = v;
        let n = self.devs[di].active().get(4).copied().unwrap_or(0);
        USB_CONFIGS.lock().push((self.index as u8 + 1, self.devs[di].slot, v, n));
        NODES.store(true, Ordering::Release);
    }

    /// A device that has no configuration yet gets its first one.
    fn configured(&mut self, di: usize) {
        let d = &self.devs[di];
        let Some(&v) = first_config(&d.desc).get(5) else { return };
        let uid = d.uid;
        if d.cfg_val == 0 && v != 0 && self.control(d.slot, [0x00, 9, v, 0, 0, 0, 0, 0], 0, 0) { if let Ok(di) = self.at(uid) { self.now_in(di, v); } }
    }

    /// The interface descriptors of the configuration it is in, each with all its settings.
    fn interfaces(&self, di: usize) -> impl Iterator<Item = &[u8]> { descs(self.devs[di].active()).filter(|d| d[1] == 4 && d.len() >= 9) }
    /// The interface with this endpoint: the one that is open, or else the first that has it.
    fn iface_with(&self, di: usize, ep: u8) -> Option<u8> {
        if let Some(e) = self.devs[di].ueps.iter().find(|e| e.addr == ep) { return Some(e.iface); }
        let mut cur = None;
        descs(self.devs[di].active()).find_map(|d| { if d[1] == 4 && d.len() >= 9 { cur = Some(d[2]); } if d[1] == 5 && d.len() >= 7 && d[2] == ep { cur } else { None } })
    }
    fn iface_exists(&self, di: usize, iface: u8) -> bool { iface < BSD_IFACE && self.interfaces(di).any(|i| i[2] == iface) }

    /// (Re)configure the endpoints of an interface: for this setting, or none.
    fn open_iface(&mut self, di: usize, iface: u8, alt: Option<u8>) -> i64 {
        let mut eps: Vec<(u8, u8, u32, u8, u8)> = Vec::new();
        let (mut sel, high) = (false, self.devs[di].speed == 3);
        for d in descs(self.devs[di].active()) {
            match d[1] {
                4 if d.len() >= 9 => sel = d[2] == iface && Some(d[3]) == alt,
                // (number 0 is the control pipe; and each is there once)
                5 if d.len() >= 7 && sel && d[2] & 0x7F != 0 && d[3] & 3 != 0 && !eps.iter().any(|e| e.0 == d[2]) => {
                    let w = u16::from_le_bytes([d[4], d[5]]);
                    eps.push((d[2] & 0x8F, d[3] & 3, (w & 0x7FF) as u32, d[6], if high && d[3] & 1 != 0 { (w >> 11 & 3).min(2) as u8 } else { 0 }));
                }
                0x30 if d.len() >= 6 && sel => { if let Some(e) = eps.last_mut() { e.4 = d[2].min(15); } }
                _ => {}
            }
        }
        eps.retain(|e| e.0 & 0xF != 0);
        // what somebody else uses is not for this interface, whatever the device says
        let others = self.taken(di) & !self.devs[di].ueps.iter().filter(|e| e.iface == iface).fold(0, |a, e| a | 1u32 << e.dci);
        if eps.iter().any(|e| others & 1 << ep_dci(e.0) != 0) { return -16; }
        // drop the interface's previous endpoints
        let old: Vec<u8> = self.devs[di].ueps.iter().filter(|e| e.iface == iface).map(|e| e.dci).collect();
        let mut add: Vec<(u32, u32, u32, u8, u8, u64)> = Vec::new();
        let mut new_eps: Vec<UEp> = Vec::new();
        let mut iso = false;
        for (addr, attr, mps, int, burst) in eps {
            if attr == 1 && mps == 0 { continue; } // (the setting that takes no bandwidth)
            iso |= attr == 1;
            let Some(ring) = Ring::new() else { for e in new_eps { pmm::free(e.ring.phys); } return -12 };
            let dci = ep_dci(addr);
            let ty = attr as u32 + if addr & 0x80 != 0 { 4 } else { 0 };
            add.push((dci as u32, ty, mps, int, burst, ring.phys));
            new_eps.push(UEp { addr, dci, iface, ring, halted: false, mps, ty: attr, burst: burst as u32 });
        }
        let mut drop_mask = 0u32;
        for d in &old { drop_mask |= 1 << d; }
        // (whoever uses them: a mouse whose other interface a program has taken goes on)
        let max_dci = add.iter().map(|e| e.0).max().unwrap_or(1).max(self.used_dci(di));
        if add.is_empty() && drop_mask == 0 { return 0; }
        // (bandwidth is kept for isochronous endpoints: there may be none left)
        if self.cfg_eps(di, drop_mask, &add, max_dci).is_none() { for e in new_eps { pmm::free(e.ring.phys); } return if iso { -28 } else { -5 }; }
        let slot = self.devs[di].slot;
        for u in self.urbs.iter_mut().filter(|u| u.slot == slot && old.contains(&u.dci) && !u.done) { u.done = true; u.status = -108; u.actual = 0; u.trbs.clear(); }
        for e in self.devs[di].ueps.iter().filter(|e| e.iface == iface) { pmm::free(e.ring.phys); }
        self.devs[di].ueps.retain(|e| e.iface != iface);
        self.devs[di].ueps.extend(new_eps);
        self.devs[di].max_dci = max_dci;
        0
    }

    /// Configure Endpoint with drop and add flags (usbfs endpoints)
    fn cfg_eps(&mut self, di: usize, drop_mask: u32, eps: &[(u32, u32, u32, u8, u8, u64)], max_dci: u32) -> Option<()> {
        let (input, slot, route, speed, root, tt) = { let d = &self.devs[di]; (d.input, d.slot, d.route, d.speed, d.root, d.tt) };
        unsafe {
            core::ptr::write_bytes(phys_to_virt(input), 0, 4096);
            let mut add = 1u32;
            for e in eps { add |= 1 << e.0; }
            *self.ctx(input, 0) = drop_mask;
            *self.ctx(input, 0).add(1) = add;
            let s = self.ctx(input, 1);
            *s = route | (speed << 20) | (max_dci << 27);
            *s.add(1) = (root as u32) << 16;
            *s.add(2) = tt.0 as u32 | (tt.1 as u32) << 8;
            for &(dci, ty, mps, int, burst, ring) in eps {
                let interval: u32 = if ty & 3 == 1 { int.clamp(1, 16) as u32 - 1 + if speed >= 3 { 0 } else { 3 } } else if ty & 3 != 3 { 0 } else if speed >= 3 { (int.clamp(1, 16) - 1) as u32 } else {
                    let frames = int.max(1) as u32 * 8; let mut l = 0; while (1u32 << (l + 1)) <= frames { l += 1; } l.clamp(3, 10)
                };
                let e = self.ctx(input, dci as usize + 1);
                let (streams, ring) = pipe_of(ring);
                *e = interval << 16 | streams;
                *e.add(1) = (if ty & 3 == 1 { 0 } else { 3 } << 1) | (ty << 3) | ((burst as u32) << 8) | (mps << 16);
                *e.add(2) = ring as u32;
                *e.add(3) = (ring >> 32) as u32;
                *e.add(4) = if ty & 3 == 1 { let n = mps * (burst as u32 + 1); n | n << 16 } else if ty & 3 == 3 { mps | (mps << 16) } else { 3072 };
            }
        }
        self.command([input as u32, (input >> 32) as u32, 0, (TRB_CONFIGURE_EP << 10) | ((slot as u32) << 24)])?;
        Some(())
    }

    /// Queue a request of a program; it ends from the event ring. Its number.
    fn submit(&mut self, uid: u32, mut u: Urb) -> Result<u64, i64> {
        self.urb_seq += 1;
        u.seq = self.urb_seq;
        let seq = u.seq;
        if u.ty == 2 {
            let setup = u.setup();
            self.may(uid, u.key, &setup)?;
            u.slot = self.devs[self.at(uid)?].slot;
            if let Some(r) = self.sets(uid, u.key, &setup) {
                match r { Err(e @ (-16 | -19 | -22)) => return Err(e), Err(e) => u.status = e as i32, Ok(_) => u.status = 0 }
                u.done = true;
                self.urbs.push(u);
                return Ok(seq);
            }
            if self.asks.iter().filter(|a| a.slot == u.slot).count() >= 64 { return Err(-12); }
            let (slot, page, len) = (u.slot, u.pages[0], u.len as u16);
            self.urbs.push(u);
            if self.ask(slot, setup, page, len, Some(seq)).is_none() { self.urbs.retain(|u| u.seq != seq); return Err(-19); }
            return Ok(seq);
        }
        // as Linux, the first use of an endpoint claims its interface
        let di = self.at(uid)?;
        let iface = self.iface_with(di, u.ep).ok_or(-2i64)?;
        self.own(uid, iface, u.key)?;
        let di = self.at(uid)?;
        u.slot = self.devs[di].slot;
        let k = self.devs[di].ueps.iter().position(|e| e.addr == u.ep).ok_or(-2i64)?;
        let (kind, mps, most) = { let e = &self.devs[di].ueps[k]; (e.ty, e.mps as usize, e.mps * (e.burst + 1)) };
        if (u.ty == 0) != (kind == 1) || u.packets.iter().any(|p| p.len > most) { return Err(-22); }
        if self.devs[di].ueps[k].halted { self.reset_uep(di, k); }
        let mut parts = Vec::new();
        if u.ty == 0 {
            let mut at = 0;
            for (j, p) in u.packets.iter().enumerate() { pieces(&u.pages, at, p.len as usize, &mut parts); u.of.resize(parts.len(), j as u16); at += p.len as usize; }
        } else {
            pieces(&u.pages, 0, u.len, &mut parts);
            // USBDEVFS_URB_ZERO_PACKET: the other side knows by a short packet that this was all
            if u.flags & 0x40 != 0 && !u.input() && u.len > 0 && u.len % mps.max(1) == 0 { parts.push((u.pages[0], 0, true)); }
        }
        if parts.len() > RING_FULL { return Err(-12); }
        u.parts = parts;
        let (slot, dci) = (u.slot, u.dci);
        self.urbs.push(u);
        self.feed(slot, dci);
        Ok(seq)
    }

    /// Put the requests that wait on the ring, in their order, as far as it has room.
    fn feed(&mut self, slot: u8, dci: u8) {
        let Some(di) = dev_of(self, slot) else { return };
        let Hc { devs, urbs, .. } = self;
        let Some(e) = devs[di].ueps.iter_mut().find(|e| e.dci == dci) else { return };
        let mut some = false;
        loop {
            // (the ring is in use from the oldest request that has not ended)
            let mine = |u: &&mut Urb| u.slot == slot && u.dci == dci && !u.done;
            let used = match urbs.iter_mut().filter(|u| mine(u) && !u.waits).min_by_key(|u| u.seq) {
                Some(u) => (e.ring.idx + RING_TRBS - 1 - ((u.first.0 - e.ring.phys) / 16) as usize) % (RING_TRBS - 1), None => 0,
            };
            let Some(u) = urbs.iter_mut().filter(|u| mine(u) && u.waits).min_by_key(|u| u.seq) else { break };
            if used + u.parts.len() > RING_FULL { break; }
            u.waits = false;
            u.first = (e.ring.phys + (e.ring.idx * 16) as u64, e.ring.cycle);
            let (mut begins, per) = (true, e.burst + 1);
            let n = u.parts.len();
            let (mut total, mut done) = (0, 0);
            for j in 0..n {
                let (at, m, ends) = u.parts[j];
                if begins {
                    let last = j + u.parts[j..].iter().position(|p| p.2).unwrap_or(n - 1 - j);
                    (total, done) = (u.parts[j..=last].iter().map(|p| p.1 as usize).sum(), 0);
                }
                done += m as usize;
                let kind = if u.ty == 0 && begins {
                    let packets = u.packets[u.of[j] as usize].len.div_ceil(e.mps.max(1)).max(1);
                    (TRB_ISOCH << 10) | 1 << 31 | (packets.div_ceil(per) - 1) << 7 | ((packets - 1) % per) << 16
                } else { TRB_NORMAL << 10 };
                // the last of a transfer tells; of many packets only the last interrupts
                let fl = kind | 1 << 2 | if ends { 1 << 5 } else { 1 << 4 } | if u.ty == 0 && j + 1 < n { 1 << 9 } else { 0 };
                let p = e.ring.push([at as u32, (at >> 32) as u32, m | rest(total, done, e.mps as usize), fl]);
                u.trbs.push((p, m));
                begins = ends;
            }
            some = true;
        }
        if some { self.bell(slot, dci); }
    }

    /// Recover a halted usbfs endpoint and restart it at its oldest pending URB.
    fn reset_uep(&mut self, di: usize, k: usize) {
        let (slot, dci) = (self.devs[di].slot, self.devs[di].ueps[k].dci);
        let _ = self.command([0, 0, 0, (TRB_RESET_EP << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]);
        self.set_deq(slot, dci);
        if let Some(d) = dev_of(self, slot) { if let Some(e) = self.devs[d].ueps.iter_mut().find(|e| e.dci == dci) { e.halted = false; } }
        if self.urbs.iter().any(|u| u.slot == slot && u.dci == dci && !u.done) { self.bell(slot, dci); }
    }

    /// Point an endpoint's dequeue at its oldest pending URB, or at the enqueue position.
    fn set_deq(&mut self, slot: u8, dci: u8) {
        let ptr = match self.urbs.iter().filter(|u| u.slot == slot && u.dci == dci && !u.done && !u.waits).min_by_key(|u| u.seq) {
            Some(u) => u.first.0 | u.first.1 as u64,
            None => {
                let Some(d) = dev_of(self, slot) else { return };
                let Some(e) = self.devs[d].ueps.iter().find(|e| e.dci == dci) else { return };
                e.ring.phys + (e.ring.idx * 16) as u64 | e.ring.cycle as u64
            }
        };
        let _ = self.command([ptr as u32, (ptr >> 32) as u32, 0, (TRB_SET_TR_DEQ << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]);
    }

    /// Take back these requests on an endpoint: Stop Endpoint, skip their TRBs, go on with the rest.
    fn urb_cancel_ep(&mut self, slot: u8, dci: u8, these: &[u64]) {
        let _ = self.command([0, 0, 0, (15 << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]); // Stop Endpoint
        // (no answer: the controller may still write there, so that memory is not used again)
        let lost = self.code == 0;
        for u in self.urbs.iter_mut().filter(|u| these.contains(&u.seq) && !u.done) {
            u.done = true; u.status = -2; u.actual = 0;
            if lost { u.pages.clear(); }
        }
        // the cancelled URBs' TRBs become No-Ops: the ring may still run over them
        for u in self.urbs.iter_mut().filter(|u| u.slot == slot && u.dci == dci && u.done && u.status == -2 && !u.trbs.is_empty()) {
            blank(u.trbs.drain(..).map(|t| t.0));
        }
        self.set_deq(slot, dci);
        self.feed(slot, dci);
        if self.urbs.iter().any(|u| u.slot == slot && u.dci == dci && !u.done) { self.bell(slot, dci); }
    }
}

// ------------------------------------------------------------ OpenBSD's drivers (compat/bsd/freetnu/usb.c)

impl Hc {
    /// A transfer event of one of OpenBSD's transfers. True when it was one.
    fn bsd_event(&mut self, slot: u8, dci: u8, t: Trb) -> bool {
        let ptr = t[0] as u64 | (t[1] as u64) << 32;
        let (code, resid) = (t[2] >> 24, t[2] & 0xFF_FFFF);
        let Some(i) = self.bsd.iter().position(|x| x.slot == slot && x.dci == dci && x.trbs.iter().any(|b| b.0 == ptr)) else { return false };
        if code == 26 || code == 27 || code == 28 { return true; } // stopped: bsd_stop() is at work
        let x = &mut self.bsd[i];
        let j = x.trbs.iter().position(|b| b.0 == ptr).unwrap_or(0);
        let got = (x.trbs[..j].iter().map(|b| b.1).sum::<u32>() + x.trbs[j].1).saturating_sub(resid).min(x.len);
        let ok = code == 1 || code == 13;
        if dci == 1 && ok && j + 1 != x.trbs.len() {
            // the data stage ended early; the status stage is still to come
            x.short = Some(got);
            return true;
        }
        let actual = if dci == 1 && ok { x.short.unwrap_or(x.len) } else { got };
        let x = self.bsd.swap_remove(i);
        if !ok {
            if let Some(d) = self.devs.iter_mut().find(|d| d.uid == x.uid) {
                if let Some(e) = d.ueps.iter_mut().find(|e| e.dci == dci) { e.halted = true; }
            }
        }
        BSD_DONE.lock().push_back((x.cookie, code, actual));
        BSD_NEWS.store(true, Ordering::Release);
        if dci == 1 && !ok { if let Some(p) = self.pipes.get_mut(&slot) { p.halted = true; } self.mend(slot); }
        true
    }

    fn bsd_start(&mut self, uid: u32, ep: u8, req: Option<[u8; 8]>, pa: u64, len: u32, zlp: bool, cookie: usize) -> i32 {
        let Some(di) = self.devs.iter().position(|d| d.uid == uid) else { return 19 };
        let slot = self.devs[di].slot;
        let mut trbs = Vec::new();
        let dci = if let Some(r) = req {
            self.mend(slot);
            let Some(ring) = self.pipes.get_mut(&slot).map(|p| &mut p.ring) else { return 19 };
            let input = r[0] & 0x80 != 0;
            let trt = if len == 0 { 0 } else if input { 3 } else { 2 };
            let w = |i: usize| u32::from_le_bytes([r[i], r[i + 1], r[i + 2], r[i + 3]]);
            trbs.push((ring.push([w(0), w(4), 8, (TRB_SETUP << 10) | (1 << 6) | (trt << 16)]), 0));
            if len > 0 { trbs.push((ring.push([pa as u32, (pa >> 32) as u32, len, (TRB_DATA << 10) | if input { (1 << 16) | (1 << 2) } else { 0 }]), len)); }
            trbs.push((ring.push([0, 0, 0, (TRB_STATUS << 10) | (1 << 5) | if input && len > 0 { 0 } else { 1 << 16 }]), 0));
            // the configuration a program sees through usbfs
            if r[0] == 0 && r[1] == 9 { self.now_in(di, r[2]); }
            1
        } else {
            let dci = ep_dci(ep);
            let Some(k) = self.devs[di].ueps.iter().position(|e| e.dci == dci && e.iface == BSD_IFACE) else { return 22 };
            if self.devs[di].ueps[k].halted { self.reset_uep(di, k); }
            let e = &mut self.devs[di].ueps[k];
            let mps = e.mps.max(1);
            // a TRB does not cross a 64 KiB boundary
            let (mut at, mut left) = (pa, len);
            loop {
                let n = left.min(0x1_0000 - (at & 0xFFFF) as u32);
                left -= n;
                let fl = (TRB_NORMAL << 10) | if ep & 0x80 != 0 { 1 << 2 } else { 0 } | if left > 0 { 1 << 4 } else if zlp { 0 } else { 1 << 5 };
                trbs.push((e.ring.push([at as u32, (at >> 32) as u32, n | rest(len as usize, (len - left) as usize, mps as usize), fl]), n));
                at += n as u64;
                if left == 0 { break; }
            }
            if zlp { trbs.push((e.ring.push([0, 0, 0, (TRB_NORMAL << 10) | (1 << 5)]), 0)); }
            dci
        };
        self.bsd.push(BsdXfer { uid, slot, dci, cookie, trbs, len, short: None });
        crate::arch::cpu::dma_mb();
        self.bell(slot, dci);
        0
    }

    /// Take back the transfer of an endpoint. False when it has just ended.
    fn bsd_stop(&mut self, uid: u32, ep: u8) -> bool {
        let dci = if ep == 0 { 1 } else { ep_dci(ep) };
        let find = |h: &Hc| h.bsd.iter().position(|x| x.uid == uid && x.dci == dci);
        let Some(i) = find(self) else { return false };
        let slot = self.bsd[i].slot;
        let _ = self.command([0, 0, 0, (15 << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]); // Stop Endpoint
        let Some(i) = find(self) else { return false };
        let x = self.bsd.swap_remove(i);
        if dci == 1 {
            blank(x.trbs.iter().map(|b| b.0));
            self.pipe_on(slot);
        } else {
            self.set_deq(slot, dci);
        }
        true
    }

    fn bsd_open(&mut self, uid: u32, ep: u8, ty: u8, mps: u32, int: u8, burst: u8) -> i32 {
        let Some(di) = self.devs.iter().position(|d| d.uid == uid) else { return 19 };
        let dci = ep_dci(ep);
        if ep & 0xF == 0 || !matches!(ty, 1..=3) || mps == 0 || mps > 0x7FF { return 22; }
        if self.taken(di) & 1 << dci != 0 { return 16; }
        let burst = burst.min(15);
        let Some(ring) = Ring::new() else { return 12 };
        let max = self.used_dci(di).max(dci as u32);
        let kind = ty as u32 + if ep & 0x80 != 0 { 4 } else { 0 };
        if self.cfg_eps(di, 0, &[(dci as u32, kind, mps, int, burst, ring.phys)], max).is_none() { pmm::free(ring.phys); return 5; }
        self.devs[di].ueps.push(UEp { addr: ep, dci, iface: BSD_IFACE, ring, halted: false, mps, ty: 0, burst: 0 });
        self.devs[di].max_dci = max;
        0
    }

    fn bsd_close(&mut self, uid: u32, ep: u8) {
        self.bsd_stop(uid, ep);
        let Some(di) = self.devs.iter().position(|d| d.uid == uid) else { return };
        let dci = ep_dci(ep);
        let Some(k) = self.devs[di].ueps.iter().position(|e| e.dci == dci && e.iface == BSD_IFACE) else { return };
        let e = self.devs[di].ueps.swap_remove(k);
        let max = self.used_dci(di);
        // the ring is freed only when the controller has let go of it
        if self.cfg_eps(di, 1 << dci, &[], max).is_some() { pmm::free(e.ring.phys); }
        self.devs[di].max_dci = max;
    }

    /// Devices that want to be enumerated again: gone, then found on the same port.
    fn service_resets(&mut self) {
        let Some(mut q) = BSD_RESET.try_lock() else { return };
        let mine: Vec<u32> = q.extract_if(.., |u| self.devs.iter().any(|d| d.uid == *u)).collect();
        drop(q);
        for uid in mine { if let Some(slot) = self.devs.iter().find(|d| d.uid == uid).map(|d| d.slot) { self.restart(slot); } }
    }
}

/// The controller that has a device, for the calls from C.
fn bsd_hc<R>(uid: u32, f: impl FnOnce(&mut Hc) -> R) -> Option<R> {
    HCS.lock().iter_mut().find(|h| h.devs.iter().any(|d| d.uid == uid)).map(|h| f(h))
}

#[no_mangle]
pub extern "C" fn freetnu_usb_event(uid: *mut u32, speed: *mut i32) -> i32 {
    let Some((u, s)) = BSD_DEVS.lock().pop_front() else { return 0 };
    // OpenBSD counts low, full, high, super; the controller full, low, high
    let sp = match s { 1 => 2, 2 => 1, 3 => 3, _ => 4 };
    unsafe { *uid = u; *speed = sp; }
    if s == 0 { 2 } else { 1 }
}
#[no_mangle]
pub extern "C" fn freetnu_usb_done(cookie: *mut usize, code: *mut i32, actlen: *mut u32) -> i32 {
    let Some((c, k, n)) = BSD_DONE.lock().pop_front() else { return 0 };
    unsafe { *cookie = c; *code = k as i32; *actlen = n; }
    1
}
#[no_mangle]
pub extern "C" fn freetnu_usb_open(uid: u32, ep: i32, ty: i32, mps: i32, interval: i32, burst: i32) -> i32 {
    bsd_hc(uid, |h| h.bsd_open(uid, ep as u8, ty as u8, mps as u32, interval.clamp(1, 255) as u8, burst as u8)).unwrap_or(19)
}
#[no_mangle]
pub extern "C" fn freetnu_usb_close(uid: u32, ep: i32) { if ep & 0xF != 0 { bsd_hc(uid, |h| h.bsd_close(uid, ep as u8)); } }
#[no_mangle]
pub extern "C" fn freetnu_usb_start(uid: u32, ep: i32, req: *const [u8; 8], pa: u64, len: u32, zlp: i32, cookie: usize) -> i32 {
    let r = if req.is_null() { None } else { Some(unsafe { core::ptr::read_unaligned(req) }) };
    bsd_hc(uid, |h| h.bsd_start(uid, ep as u8, r, pa, len, zlp != 0, cookie)).unwrap_or(19)
}
#[no_mangle]
pub extern "C" fn freetnu_usb_stop(uid: u32, ep: i32) -> i32 { bsd_hc(uid, |h| h.bsd_stop(uid, ep as u8)).unwrap_or(false) as i32 }
/// The configuration a device is in (0: none), and which of its interfaces the
/// kernel's own drivers have; -1: they do not have it.
#[no_mangle]
pub extern "C" fn freetnu_usb_state(uid: u32, taken: *mut i32) -> i32 {
    let (cfg, t) = bsd_hc(uid, |h| {
        let Some(d) = h.devs.iter().find(|d| d.uid == uid) else { return (0, -1) };
        (d.cfg_val as i32, if d.kind == Kind::Other { -1 } else { d.claims.iter().filter(|c| c.0 < 31).fold(0, |a, c| a | 1 << c.0) })
    }).unwrap_or((0, -1));
    unsafe { *taken = t; }
    cfg
}
/// None of OpenBSD's drivers could make sense of it: programs may still.
#[no_mangle]
pub extern "C" fn freetnu_usb_plain(uid: u32) { bsd_hc(uid, |h| if let Some(di) = h.devs.iter().position(|d| d.uid == uid) { h.configured(di); }); }
/// A driver has the interface (-1: the whole device): not for usbfs.
#[no_mangle]
pub extern "C" fn freetnu_usb_claim(uid: u32, iface: i32) {
    bsd_hc(uid, |h| {
        let Some(di) = h.devs.iter().position(|d| d.uid == uid) else { return };
        for i in 0..32u8 { if (iface < 0 || iface == i as i32) && h.iface_exists(di, i) && !h.devs[di].claims.iter().any(|c| c.0 == i) { h.devs[di].claims.push((i, 0)); } }
    });
}
#[no_mangle]
pub extern "C" fn freetnu_usb_reset(uid: u32) { { let mut q = BSD_RESET.lock(); if !q.contains(&uid) { q.push(uid); } } stir(); }

// ------------------------------------------------------------ streams (cameras)

fn with_uid<R>(uid: u32, f: impl FnOnce(&mut Hc, usize) -> Result<R, i64>) -> Result<R, i64> {
    for hc in HCS.lock().iter_mut() { if let Some(di) = hc.devs.iter().position(|d| d.uid == uid) { return f(hc, di); } }
    Err(-19)
}

/// A control request of a driver of the kernel; the bytes transferred.
pub fn control(uid: u32, setup: [u8; 8], data: &mut [u8]) -> Result<usize, i64> {
    let len = u16::from_le_bytes([setup[6], setup[7]]) as usize;
    if len > data.len() || len > 4096 { return Err(-22); }
    with_uid(uid, |hc, di| {
        let page = pmm::alloc_zeroed().ok_or(-12i64)?;
        let v = phys_to_virt(page);
        let input = setup[0] & 0x80 != 0;
        if !input { unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), v, len) } }
        let slot = hc.devs[di].slot;
        let ok = hc.control(slot, setup, page, len as u16);
        let n = if input { len.saturating_sub(hc.ctrl_resid as usize) } else { len };
        if ok && input { unsafe { core::ptr::copy_nonoverlapping(v, data.as_mut_ptr(), n) } }
        hc.let_go(page);
        if ok { Ok(n) } else { Err(-32) }
    })
}

/// Something for a program at a device: it may `nap`, nothing else is locked.
fn waiting<R>(uid: u32, f: impl FnOnce(&mut Hc) -> Result<R, i64>) -> Result<R, i64> {
    let mut hcs = HCS.lock();
    let hc = hcs.iter_mut().find(|h| !h.off && h.at(uid).is_ok()).ok_or(-19i64)?;
    hc.naps = true;
    let r = f(hc);
    hc.naps = false;
    r
}
/// GET_REPORT or SET_REPORT (`set`) of a HID interface: kind and number of the report, and its bytes.
/// How many came or went.
pub fn hid_request(uid: u32, iface: u8, set: bool, kind: u8, id: u8, data: &mut [u8]) -> Result<usize, i64> {
    let len = data.len();
    if len > 4096 { return Err(-22); }
    waiting(uid, |hc| {
        let slot = hc.devs[hc.at(uid)?].slot;
        let page = pmm::alloc_zeroed().ok_or(-12i64)?;
        if set { unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), phys_to_virt(page), len) } }
        let n = (len as u16).to_le_bytes();
        let r = hc.control_for(slot, [if set { 0x21 } else { 0xA1 }, if set { 9 } else { 1 }, id, kind, iface, 0, n[0], n[1]], page, len as u16, 5000);
        let n = if set { len } else { len.saturating_sub(hc.ctrl_resid as usize) };
        if r.is_ok() && !set { unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(page) as *const u8, data.as_mut_ptr(), n) } }
        hc.let_go(page);
        r.map(|_| n)
    })
}
/// A message for the motors of one of Microsoft's controllers. Only the last one counts, if it does not take
/// them as fast as they come.
fn shake(uid: u32, iface: u8, m: &[u8]) {
    let _ = with_uid(uid, |hc, di| {
        let slot = hc.devs[di].slot;
        let Some(i) = hc.kbds.iter().position(|k| k.slot == slot && k.iface == iface) else { return Err(-19) };
        match &mut hc.kbds[i].out { Some(o) if o.busy >= 2 => o.next = Some(m.to_vec()), _ => hc.say(i, m) }
        Ok(())
    });
}
/// A report for a HID interface that has the endpoint `ep` for them; until it has arrived, or 5 seconds.
pub fn hid_send(uid: u32, iface: u8, ep: u8, data: &[u8]) -> Result<(), i64> {
    let u = Urb::ours(ep, data)?;
    let u = waiting(uid, |hc| { hc.hid_out(uid, iface, ep)?; let seq = hc.submit(uid, u)?; hc.finish(seq, 5000) })?;
    if u.status < 0 { Err(u.status as i64) } else { Ok(()) }
}

/// Low, full, high or super speed, as xHCI numbers them.
/// Bus and number of a device, as the outside knows them.
pub fn place_of(uid: u32) -> Option<(u8, u8)> { with_uid(uid, |hc, di| Ok((hc.index as u8 + 1, hc.devs[di].slot + 1))).ok() }
pub fn speed(uid: u32) -> u32 { with_uid(uid, |hc, di| Ok(hc.devs[di].speed)).unwrap_or(0) }

/// Keep transfers going to or from an endpoint.
pub fn stream_start(uid: u32, w: &Way, side: Side) -> Result<(), i64> {
    with_uid(uid, |hc, di| {
        let dci = ep_dci(w.ep);
        if hc.taken(di) & 1 << dci != 0 { return Err(-16); }
        let n = w.count.min(RING_TRBS - 16);
        if n < 2 || w.size == 0 || w.mps == 0 || w.mps > 0x7FF || w.ep & 0xF == 0 { return Err(-22); }
        let burst = w.burst.min(15);
        let ring = Ring::new().ok_or(-12i64)?;
        let (mut bufs, mut pages) = (Vec::new(), Vec::new());
        let give_up = |pages: &Vec<u64>, ring: &Ring| { for p in pages { pmm::free(*p); } pmm::free(ring.phys); };
        // (small ones share a page)
        let (each, per) = if w.size > 2048 { (w.size.div_ceil(4096), 1) } else { (1, 4096 / w.size.next_power_of_two()) };
        while bufs.len() < n {
            let Some(b) = pmm::alloc_contig(each) else { give_up(&pages, &ring); return Err(-12) };
            for k in 0..each { pages.push(b + 4096 * k as u64); }
            for k in 0..per { if bufs.len() < n { bufs.push(b + (k * 4096 / per) as u64); } }
        }
        let max = (dci as u32).max(hc.used_dci(di));
        let ty = if w.iso { 1 } else { 2 } + if w.ep & 0x80 != 0 { 4 } else { 0 };
        if hc.cfg_eps(di, 0, &[(dci as u32, ty, w.mps, w.int, burst, ring.phys)], max).is_none() { give_up(&pages, &ring); return Err(-28); }
        hc.devs[di].max_dci = max;
        let slot = hc.devs[di].slot;
        let mut s = Stream { uid, slot, dci, ep: w.ep, ring, iso: w.iso, burst: burst as u32, mps: w.mps, size: w.size, every: w.every.max(1), bufs, pages, at: alloc::vec![(0, 0); RING_TRBS], order: VecDeque::new(), side };
        for i in 0..n { s.queue(i); }
        hc.streams.push(s);
        hc.bell(slot, dci);
        Ok(())
    })
}

pub fn stream_stop(uid: u32, ep: u8) {
    let _ = with_uid(uid, |hc, di| {
        let dci = ep_dci(ep);
        if let Some(k) = hc.streams.iter().position(|x| x.uid == uid && x.dci == dci) {
            let slot = hc.streams[k].slot;
            let _ = hc.command([0, 0, 0, (15 << 10) | ((dci as u32) << 16) | ((slot as u32) << 24)]); // Stop Endpoint
            let max = hc.used_dci_but(di, dci);
            let _ = hc.cfg_eps(di, 1 << dci, &[], max);
            hc.devs[di].max_dci = max;
            hc.stream_free(k);
        }
        Ok(())
    });
}

impl Stream {
    /// Put transfer `i` on the ring.
    fn queue(&mut self, i: usize) {
        let size = match self.side {
            Side::In(_) => self.size,
            Side::Out(f) => f(self.uid, self.ep, unsafe { core::slice::from_raw_parts_mut(phys_to_virt(self.bufs[i]), self.size) }).min(self.size),
        };
        let pages = size.div_ceil(4096).max(1);
        for k in 0..pages {
            let (off, last) = (k * 4096, k + 1 == pages);
            let len = (size - off).min(4096) as u32;
            let mut ctl = if k == 0 && self.iso {
                // start as soon as possible; packets of the last burst
                let packets = (size as u32).div_ceil(self.mps).max(1);
                let per = self.burst + 1;
                (TRB_ISOCH << 10) | 1 << 31 | (packets.div_ceil(per) - 1) << 7 | ((packets - 1) % per) << 16
            } else { TRB_NORMAL << 10 };
            ctl |= 1 << 2 | if last { 1 << 5 } else { 1 << 4 };
            // every so many transfers interrupt, the others only leave their event
            if self.iso && i % self.every != self.every - 1 { ctl |= 1 << 9; }
            let slot = self.ring.idx;
            let p = self.bufs[i] + off as u64;
            self.ring.push([p as u32, (p >> 32) as u32, len | rest(size, off + len as usize, self.mps as usize), ctl]);
            self.at[slot] = (i as u16 + 1, off as u32);
        }
        self.order.push_back(i as u16);
    }
}

impl Hc {
    fn stream_free(&mut self, k: usize) {
        let s = self.streams.remove(k);
        for p in &s.pages { pmm::free(*p); }
        pmm::free(s.ring.phys);
    }

    /// The endpoints in use on a device, whoever uses them: a bit for each (by DCI).
    fn taken(&self, di: usize) -> u32 {
        let (d, slot) = (&self.devs[di], self.devs[di].slot);
        d.ueps.iter().map(|e| e.dci).chain([1, d.int_dci])
            .chain(self.streams.iter().filter(|s| s.slot == slot).map(|s| s.dci))
            .chain(self.kbds.iter().filter(|k| k.slot == slot).flat_map(|k| [k.dci, k.out.as_ref().map_or(1, |o| o.dci)]))
            .chain(self.mscs.iter().filter(|m| m.slot == slot).flat_map(|m| m.dcis()))
            .fold(0, |a, dci| a | 1 << (dci & 31)) & !1
    }
    /// The highest of them.
    fn used_dci(&self, di: usize) -> u32 { self.used_dci_but(di, 0) }
    fn used_dci_but(&self, di: usize, but: u8) -> u32 { 31 - (self.taken(di) & !(1 << but) | 2).leading_zeros() }

    fn stream_event(&mut self, slot: u8, dci: u8, t: Trb) -> bool {
        let Some(s) = self.streams.iter_mut().find(|s| s.slot == slot && s.dci == dci) else { return false };
        let code = t[2] >> 24;
        if code == 26 || code == 27 || code == 28 { return true; } // being stopped
        // underrun or overrun: nothing was queued in time; it names no transfer
        if code == 14 || code == 15 { self.bell(slot, dci); return true; }
        let ptr = t[0] as u64 | (t[1] as u64) << 32;
        let k = (ptr.wrapping_sub(s.ring.phys) / 16) as usize;
        if k >= RING_TRBS { return true; }
        let (n, off) = s.at[k];
        if n == 0 { return true; }          // the second event of a short transfer
        let i = n as usize - 1;
        let part = (s.size - off as usize).min(4096);
        let got = off as usize + part.saturating_sub((t[2] & 0xFF_FFFF) as usize);
        if (code == 1 || code == 13) && got > 0 { if let Side::In(f) = s.side { f(s.uid, s.ep, unsafe { core::slice::from_raw_parts(phys_to_virt(s.bufs[i]), got) }); } }
        if !s.iso && !matches!(code, 1 | 13) {
            // a bulk endpoint stops at an error: everything is queued anew behind it
            let deq = s.ring.next();
            self.reset_ep(slot, dci, deq);
            let Some(s) = self.streams.iter_mut().find(|s| s.slot == slot && s.dci == dci) else { return true };
            for a in s.at.iter_mut() { a.0 = 0; }
            for i in core::mem::take(&mut s.order) { s.queue(i as usize); }
        } else {
            // transfers end in their order: one older than this was left out
            // (its time was missed) and says nothing of its own
            while let Some(o) = s.order.pop_front() {
                for a in s.at.iter_mut().filter(|a| a.0 == o + 1) { a.0 = 0; }
                s.queue(o as usize);
                if o as usize == i { break; }
            }
        }
        self.bell(slot, dci);
        true
    }
}

/// /proc/driver/usb: every port, what is on it, and what went wrong.
pub fn report() -> String {
    let mut s = String::new();
    let hcs = HCS.lock();
    if hcs.is_empty() { s.push_str("no USB controller\n"); }
    for (d, why) in LOST.lock().iter() { let _ = writeln!(s, "controller {:02x}:{:02x}.{} does not start: {}", d.bus, d.dev, d.func, why); }
    #[cfg(target_arch = "x86_64")]
    { let _ = writeln!(s, "vt-d: {}", super::vtd::report()); }
    for hc in hcs.iter() {
        let _ = writeln!(s, "controller {:02x}:{:02x}.{}: {}, {} ports, status {:#x}", hc.place.0, hc.place.1, hc.place.2, hc.old.as_ref().map_or("xHCI", |o| o.name()), hc.max_ports, if hc.old.is_some() { 0 } else { r32(hc.op + 4) });
        for p in 1..=hc.max_ports {
            let v = hc.port(p);
            let _ = write!(s, "  port {:<2} USB {}  {:08x}  {}", p, if hc.usb3[p as usize] { 3 } else { 2 }, v, if v & PP == 0 { "no power" } else if v & CCS == 0 { "empty" } else if v & PED == 0 { "connected, not enabled" } else { "enabled" });
            let slot = hc.port_dev[p as usize];
            if slot != 0 { let _ = write!(s, ", slot {}", slot); }
            if let Some(l) = hc.later.iter().find(|l| (l.hub, l.port) == (0, p)) { let _ = write!(s, ", try {} to come", l.tries + 1); }
            if hc.failed[p as usize] { s.push_str(", left alone"); }
            if let Some(w) = hc.whys.iter().find(|w| w.0 == p) { let _ = write!(s, ": {}", w.1); }
            s.push('\n');
        }
        for d in hc.devs.iter() {
            let id = d.id();
            let _ = write!(s, "  slot {:<2} {:04x}:{:04x}  port {}", d.slot, id.0, id.1, d.root);
            if d.parent != 0 { let _ = write!(s, ", port {} of the hub in slot {}", d.pport, d.parent); }
            let _ = write!(s, ", {}", match d.speed { 1 => "full speed", 2 => "low speed", 3 => "high speed", 4 => "SuperSpeed", _ => "SuperSpeed+" });
            let _ = write!(s, ", {}", match d.kind { Kind::Hid => "keyboard or pointer", Kind::Hub => "hub", Kind::Msc => "disk", Kind::Video => "camera", Kind::Audio => "sound", Kind::Other => "other" });
            for k in hc.kbds.iter().filter(|k| k.slot == d.slot && k.errs > 0) { let _ = write!(s, ", endpoint {:#x}: {} errors in a row", k.addr, k.errs); }
            s.push('\n');
        }
    }
    s
}

// ------------------------------------------------------------------ suspend

/// The machine goes to sleep. Every device is let go and found again
/// afterwards: a controller forgets them in S3, and in s2idle one that runs
/// keeps the whole platform awake. With `keys` (s2idle) a controller with a
/// keyboard goes on, so that a key wakes the machine.
pub fn suspend(keys: bool) {
    let sizes: Vec<(u64, usize)> = crate::drivers::block::disks().iter().map(|d| (d.sectors, d.ss())).collect();
    let mut hcs = HCS.lock();
    let mut kept = KEPT.lock();
    for h in hcs.iter_mut() {
        if h.off || keys && h.kbds.iter().any(|k| !k.mouse) { continue; }
        for mi in 0..h.mscs.len() {
            let _ = h.scsi(mi, 0, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], true, 0);
            let m = &mut h.mscs[mi];
            // (without a name of its own yet: it is found as a new one)
            let Some(disk) = m.disk.take() else { continue };
            let Some(d) = h.devs.iter().find(|d| d.slot == m.slot) else { continue };
            kept.push(Kept { hc: h.index, id: m.id, disk, serial: m.serial.clone(), root: d.root, route: d.route, size: sizes.get(disk).copied().unwrap_or((0, 0)) });
        }
        for p in 1..=h.max_ports {
            let slot = core::mem::take(&mut h.port_dev[p as usize]);
            if slot != 0 { h.remove(slot); }
        }
        h.pending_ports.clear();
        h.later.clear();
        h.asks.clear();
        h.cmds.clear();
        if let Some(o) = &mut h.old { o.halt(); } else {
            w32(h.op, r32(h.op) & !(1 | 4));
            wait(|| r32(h.op + 4) & 1 != 0, 100);
        }
        h.off = true;
        crate::drivers::gpu::set_power(&h.pci, 3);
    }
    PENDING_MSC.lock().retain(|n| hcs.get(n.hc).is_some_and(|h| h.mscs.iter().any(|m| m.id == n.id)));
}

/// Does this controller run? (One that is a part of a GPU keeps it awake.)
pub fn runs(d: &super::pci::PciDevice) -> bool { HCS.lock().iter().any(|h| !h.off && (h.pci.bus, h.pci.dev, h.pci.func) == (d.bus, d.dev, d.func)) }

/// Start the controllers again and look at their ports.
pub fn resume() {
    let mut hcs = HCS.lock();
    for i in 0..hcs.len() {
        if !hcs[i].off { continue; }
        let d = hcs[i].pci;
        if crate::drivers::gpu::power_state(&d).unwrap_or(0) != 0 { crate::drivers::gpu::set_power(&d, 0); }
        let mut n = match unsafe { Hc::start(&d) } {
            Ok(n) => n,
            Err(why) => { crate::klog!("xhci {:02x}:{:02x}.{}: does not come back: {}", d.bus, d.dev, d.func, why); continue; }
        };
        n.index = i;
        n.urb_seq = hcs[i].urb_seq;
        // what programs still have to fetch
        n.urbs = core::mem::take(&mut hcs[i].urbs);
        for f in core::mem::take(&mut hcs[i].own) { pmm::free(f); }
        *hcs[i] = n;
    }
    // Disks have to be there before the programs go on. Everything else is
    // found like something that is plugged in, one port at a time, while they
    // run already. (An empty port never finishes a reset: not tried)
    let disks = !KEPT.lock().is_empty();
    if disks && !hcs.is_empty() { drop_wait(100); }
    for h in hcs.iter_mut().filter(|h| !h.off) {
        for p in 1..=h.max_ports { if disks && h.port_dev[p as usize] == 0 && h.port(p) & CCS != 0 { h.probe_port(p, 0); } }
        let i = h.index;
        if let Some(o) = &mut h.old { o.listen(i); } else { w32(h.op, r32(h.op) | 4); }
        h.check_at = pit::uptime_ms() + 100;
    }
}

/// Give the disks that are back their old place; true: all are.
pub fn rejoin() -> bool {
    let mut kept = KEPT.lock();
    if kept.is_empty() { return true; }
    let mut hcs = HCS.lock();
    // (the thread is held: what hangs on a hub is set up here)
    for h in hcs.iter_mut().filter(|h| !h.off) { h.poll(); h.service_later(); }
    let news = core::mem::take(&mut *PENDING_MSC.lock());
    for new in news {
        let (hc, id) = (new.hc, new.id);
        let mut found = false;
        if let Some(h) = hcs.get_mut(hc) {
            if let Some(mi) = h.mscs.iter().position(|m| m.id == id) {
                let slot = h.mscs[mi].slot;
                let (root, route) = h.devs.iter().find(|d| d.slot == slot).map_or((0, 0), |d| (d.root, d.route));
                let serial = h.mscs[mi].serial.clone();
                let k = kept.iter().position(|k| k.serial == serial && (!serial.is_empty() || (k.hc, k.root, k.route) == (hc, root, route)));
                if let Some(k) = k {
                    let mut size = (0, 0);
                    for lun in 0..h.mscs[mi].luns {
                        for _ in 0..50 {
                            if h.scsi(mi, lun, &[0, 0, 0, 0, 0, 0], true, 0).is_ok() { break; }
                            let _ = h.scsi(mi, lun, &[0x03, 0, 0, 0, 18, 0], true, 18);
                            drop_wait(100);
                        }
                        if let Some(z) = h.capacity(mi, lun) { size = z; if z == kept[k].size { break; } }
                    }
                    if size == kept[k].size {
                        let k = kept.remove(k);
                        // the disk goes on under its number
                        h.mscs[mi].id = k.id;
                        h.mscs[mi].disk = Some(k.disk);
                        h.mscs[mi].anew = true;
                        found = true;
                    }
                }
            }
        }
        if !found { PENDING_MSC.lock().push(new); }
    }
    kept.is_empty()
}

/// A disk that does not answer any more gets a reset of its port, once, and its old place when it is back.
fn anew() {
    static SINCE: AtomicU64 = AtomicU64::new(0);
    let sizes: Vec<(u64, usize)> = crate::drivers::block::disks().iter().map(|d| (d.sectors, d.ss())).collect();
    let mut more = false;
    {
        let (mut hcs, mut kept) = (HCS.lock(), KEPT.lock());
        for h in hcs.iter_mut().filter(|h| !h.off) {
            while let Some(mi) = h.mscs.iter().position(|m| m.quiet >= QUIET && !m.anew && m.uas.is_none()) {
                let m = &mut h.mscs[mi];
                m.anew = true;
                let (slot, id, serial) = (m.slot, m.id, m.serial.clone());
                let (Some(d), Some(disk)) = (h.devs.iter().find(|d| d.slot == slot), m.disk.take()) else { continue };
                kept.push(Kept { hc: h.index, id, disk, serial, root: d.root, route: d.route, size: sizes.get(disk).copied().unwrap_or((0, 0)) });
                h.restart(slot);
                more = true;
            }
        }
        if kept.is_empty() { return; }
    }
    if more { SINCE.store(pit::uptime_ms(), Ordering::Release); stir(); return; }
    if rejoin() { crate::klog!("usb: the disk is back"); } else if pit::uptime_ms() - SINCE.load(Ordering::Acquire) > 10_000 { give_up(); }
}

/// Those that did not come back are gone.
pub fn give_up() {
    for k in KEPT.lock().drain(..) {
        crate::klog!("usb: disk {} {} does not come back", k.id, k.serial);
        GONE_DISKS.lock().push(k.disk);
    }
}

impl Hc {
    /// Number of sectors and their size.
    fn capacity(&mut self, mi: usize, lun: u8) -> Option<(u64, usize)> {
        self.scsi(mi, lun, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], true, 8).ok()?;
        let d = unsafe { core::slice::from_raw_parts(phys_to_virt(self.mscs[mi].data), 32) };
        let (last, bs) = (u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as u64, u32::from_be_bytes([d[4], d[5], d[6], d[7]]));
        if last != 0xFFFF_FFFF { return Some((last + 1, bs as usize)); }
        // more than 2 TiB: READ CAPACITY (16)
        self.scsi(mi, lun, &[0x9E, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0], true, 32).ok()?;
        let d = unsafe { core::slice::from_raw_parts(phys_to_virt(self.mscs[mi].data), 32) };
        Some((u64::from_be_bytes(d[0..8].try_into().unwrap()).checked_add(1)?, u32::from_be_bytes([d[8], d[9], d[10], d[11]]) as usize))
    }
}
