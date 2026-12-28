//! virtio-gpu, 2D: the display of a virtual machine that has no frame buffer
//! the firmware could hand over (QEMU's `virtio-gpu-pci`, what UTM gives a
//! guest on an ARM Mac). The picture is in ordinary memory; the parts that
//! were drawn on are sent to the host from the clock, at most 60 times a
//! second, a program's finished picture at once. To everything above it is a
//! linear frame buffer like the firmware's: the text consoles, /dev/fb0 and
//! drivers/drm.rs draw on it.
//! (virtio 1.2, 5.7)
//!
//! Once there is a root file system virtio_gpu.kmod takes the device
//! (compat/bsd/freetnu/drm/virtio_gpu_entry.c): pointer, resizing, 3D. Then
//! this file only tells it which lines of the console were drawn on, and has
//! the device back if that driver fails, or for the last picture.
use super::{addr, Device, Seg, Virtq, VENDOR};
use crate::arch::pit;
use crate::drivers::console::{self, FbInfo, FBINFO};
use crate::drivers::fb::{self, Framebuffer};
use crate::drivers::net::Dma;
use crate::drivers::pci::{self, PciDevice};
use crate::mm::{phys_to_virt, pmm};
use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

const GET_DISPLAY_INFO: u32 = 0x100;
const RESOURCE_CREATE_2D: u32 = 0x101;
const SET_SCANOUT: u32 = 0x103;
const RESOURCE_FLUSH: u32 = 0x104;
const TRANSFER_TO_HOST_2D: u32 = 0x105;
const RESOURCE_ATTACH_BACKING: u32 = 0x106;
const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
/// Blue in the low byte, the high one ignored: the layout of the firmware's.
const B8G8R8X8: u32 = 2;
/// The one picture there is.
const PICTURE: u32 = 1;
/// Answers are here in the page of commands.
const ANSWER: usize = 2048;
/// Between two pictures.
const FRAME_MS: u64 = 16;
/// What the host is not asked about, or does not say.
const USUAL: (u32, u32) = (1280, 800);

struct Gpu {
    dev: Device,
    vq: Virtq,
    page: Dma,
    phys: u64,
    w: u32,
    h: u32,
    /// commands the host has not answered
    pending: u32,
    last: u64,
    /// the value of `FLIP` those commands are for
    carries: u64,
}

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
/// The device while virtio_gpu.kmod has it, with the memory it takes to use it
/// without that driver: there may be none to get when that is needed.
static SPARE: Mutex<Option<Gpu>> = Mutex::new(None);
/// virtio_gpu.kmod's `flush` (gfx.h), 0 without it.
static FLUSH: AtomicUsize = AtomicUsize::new(0);
static SENDING: AtomicBool = AtomicBool::new(false);
static SENT: AtomicU64 = AtomicU64::new(0);
/// A program has finished a picture the host does not have yet: since when
/// (uptime in us), 0 for none.
static FLIP: AtomicU64 = AtomicU64::new(0);
/// A host that does not answer holds nobody up for longer.
const PATIENCE_US: u64 = 100_000;
/// The memory of the picture: first byte, length.
static AT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));

/// Is this address in the picture? (Then it is ordinary memory.)
pub fn owns(phys: u64) -> bool {
    let a = AT.0.load(Ordering::Relaxed);
    phys >= a && phys - a < AT.1.load(Ordering::Relaxed)
}

/// Is the screen this one?
pub fn active() -> bool { AT.1.load(Ordering::Relaxed) != 0 }

/// Before the first program, once PCI is known: only where there is no other
/// display.
pub fn probe() {
    if FBINFO.lock().is_some() { return; }
    let Some(d) = pci::DEVICES.lock().iter().find(|d| d.vendor == VENDOR && d.device == 0x1050).copied() else { return };
    match attach(&d) {
        Ok(g) => {
            let (w, h, phys) = (g.w as usize, g.h as usize, g.phys);
            AT.0.store(phys, Ordering::Relaxed);
            AT.1.store(size(g.w, g.h), Ordering::Relaxed);
            *GPU.lock() = Some(g);
            fb::watch(h);
            *FBINFO.lock() = Some(FbInfo { phys, virt: 0, width: w, height: h, pitch: w * 4, bpp: 32, rshift: 16, gshift: 8, bshift: 0 });
            let log = crate::log::tail(16 << 10);
            console::init(Framebuffer { addr: phys_to_virt(phys) as *mut u32, width: w, height: h, stride: w, shadow: alloc::vec![0; w * h],
                rshift: 16, gshift: 8, bshift: 0, dirty: false, last_flush: 0, hidden: false });
            crate::drivers::splash::init();
            // what was said before there was a screen
            if !crate::drivers::splash::hides() && !crate::log::QUIET.load(Ordering::Relaxed) { console::write_kernel(&log); }
            crate::tty::resized();
            crate::klog!("vtgpu {}: {}x{}, console {}x{}", addr(&d), w, h, console::size().0, console::size().1);
        }
        Err(e) => crate::klog!("vtgpu {}: {}", addr(&d), e),
    }
}

fn size(w: u32, h: u32) -> u64 { (w as u64 * h as u64 * 4).next_multiple_of(4096) }

fn prepare(d: &PciDevice) -> Result<Gpu, &'static str> {
    let mut dev = Device::open(d)?;
    dev.negotiate(0, 0)?;
    let vq = match dev.queue(0, 16) { Ok(q) => q, Err(e) => { dev.fail(); return Err(e); } };
    let Some(page) = Dma::new(4096) else { dev.fail(); return Err("out of memory"); };
    Ok(Gpu { dev, vq, page, phys: 0, w: USUAL.0, h: USUAL.1, pending: 0, last: 0, carries: 0 })
}

fn attach(d: &PciDevice) -> Result<Gpu, &'static str> {
    let mut g = prepare(d)?;
    g.dev.driver_ok();
    if g.ask(GET_DISPLAY_INFO, &[], 24 + 16 * 24) == Some(OK_DISPLAY_INFO) {
        let n = |o: usize| u32::from_le_bytes(g.page.slice(ANSWER + 24 + o, 4).try_into().unwrap());
        let (w, h, on) = (n(8), n(12), n(16));
        if on != 0 && (320..=8192).contains(&w) && (200..=8192).contains(&h) { (g.w, g.h) = (w, h); }
    }
    g.phys = pmm::alloc_contig((size(g.w, g.h) / 4096) as usize).ok_or("no memory for the picture")?;
    if !g.show() { g.dev.fail(); return Err("the host does not take the picture"); }
    Ok(g)
}

impl Gpu {
    /// A command in the page at `at`: its header, then `body`.
    fn write(&mut self, at: usize, what: u32, body: &[u32]) -> usize {
        let b = self.page.slice_mut(at, 24 + body.len() * 4);
        b[..24].fill(0);
        b[..4].copy_from_slice(&what.to_le_bytes());
        for (i, v) in body.iter().enumerate() { b[24 + i * 4..28 + i * 4].copy_from_slice(&v.to_le_bytes()); }
        24 + body.len() * 4
    }
    /// Ask and wait for the answer: its type.
    fn ask(&mut self, what: u32, body: &[u32], answer: usize) -> Option<u32> {
        let n = self.write(0, what, body);
        self.page.slice_mut(ANSWER, 24).fill(0);
        let p = self.page.phys;
        self.vq.run(&[Seg::out(p, n), Seg::inp(p + ANSWER as u64, answer)], 1000).ok()?;
        Some(u32::from_le_bytes(self.page.slice(ANSWER, 4).try_into().unwrap()))
    }
    /// Make the picture and put it on the first screen.
    fn show(&mut self) -> bool {
        let (w, h, a) = (self.w, self.h, self.phys);
        self.ask(RESOURCE_CREATE_2D, &[PICTURE, B8G8R8X8, w, h], 24) == Some(OK_NODATA)
            && self.ask(RESOURCE_ATTACH_BACKING, &[PICTURE, 1, a as u32, (a >> 32) as u32, size(w, h) as u32, 0], 24) == Some(OK_NODATA)
            && self.ask(SET_SCANOUT, &[0, 0, w, h, 0, PICTURE], 24) == Some(OK_NODATA)
    }
    /// From a device in any state to one that shows the picture.
    fn begin(&mut self) -> Result<(), &'static str> {
        (self.pending, self.carries) = (0, 0);
        super::enable(&self.dev.pci);
        self.dev.restart()?;
        self.dev.negotiate(0, 0)?;
        self.dev.program(&mut self.vq)?;
        self.dev.driver_ok();
        if self.show() { Ok(()) } else { Err("the picture does not come back") }
    }
    /// Send the lines that were drawn on. Never waits.
    fn step(&mut self) {
        let waited = self.pending > 0;
        while self.pending > 0 && self.vq.pop().is_some() { self.pending -= 1; }
        if self.pending > 0 || self.vq.broken() { return; }
        if waited && self.carries != 0 {
            // (unless the next picture is there already)
            let _ = FLIP.compare_exchange(self.carries, 0, Ordering::AcqRel, Ordering::Relaxed);
            crate::proc::tell(crate::proc::thing::DISPLAY);
        }
        let (now, flip) = (pit::uptime_ms(), FLIP.load(Ordering::Acquire));
        if flip == 0 && now.saturating_sub(self.last) < FRAME_MS { return; }
        let Some((y0, y1)) = fb::drawn(self.h as usize) else { let _ = FLIP.compare_exchange(flip, 0, Ordering::AcqRel, Ordering::Relaxed); return };
        (self.last, self.carries) = (now, flip);
        let (w, y, n) = (self.w, y0 as u32, (y1 - y0) as u32);
        let p = self.page.phys;
        let a = self.write(0, TRANSFER_TO_HOST_2D, &[0, y, w, n, y * w * 4, 0, PICTURE, 0]);
        let b = self.write(256, RESOURCE_FLUSH, &[0, y, w, n, PICTURE, 0]);
        for (at, len, ans) in [(0, a, ANSWER as u64), (256, b, ANSWER as u64 + 256)] {
            if self.vq.add(&[Seg::out(p + at, len), Seg::inp(p + ans, 24)], 0).is_some() { self.pending += 1; }
        }
        self.vq.kick();
    }
}

/// A program's picture is complete (drivers/drm.rs): off it goes, without
/// waiting for the clock. If the host still has the one before, the next tick
/// after its answer sends this.
pub fn picture() {
    if !active() || FLUSH.load(Ordering::Relaxed) != 0 { return; }
    FLIP.store(pit::uptime_us().max(1), Ordering::Release);
    if let Some(mut g) = GPU.try_lock() { if let Some(g) = g.as_mut() { g.step(); } }
}

/// The time for a program that waits for its picture to be shown: it stands
/// still while the host does not have the picture.
pub fn shown(now: u64) -> u64 {
    match FLIP.load(Ordering::Acquire) { 0 => now, t if now.saturating_sub(t) > PATIENCE_US => now, t => t - 1 }
}

/// Timer tick (interrupt context: only ever try the lock).
pub fn tick() {
    if FLUSH.load(Ordering::Relaxed) == 0 {
        if let Some(mut g) = GPU.try_lock() { if let Some(g) = g.as_mut() { g.step(); } }
        return;
    }
    let now = pit::uptime_ms();
    if !fb::waiting() && !fb::MAPPED.load(Ordering::Relaxed) || now.saturating_sub(SENT.load(Ordering::Relaxed)) < FRAME_MS || SENDING.swap(true, Ordering::AcqRel) { return; }
    SENT.store(now, Ordering::Relaxed);
    // (that driver sleeps)
    crate::kthread::WORK.queue(|| {
        let f = FLUSH.load(Ordering::Acquire);
        let h = FBINFO.lock().map_or(0, |i| i.height);
        if let Some((y0, y1)) = fb::drawn(h).filter(|_| f != 0) {
            let f: extern "C" fn(c_int, c_int) -> c_int = unsafe { core::mem::transmute(f) };
            if f(y0 as c_int, y1 as c_int) != 0 { fb::painted(y0, y1); }
        }
        SENDING.store(false, Ordering::Release);
    });
}

/// virtio_gpu.kmod takes this device.
extern "C" fn release(bus: c_int, dev: c_int, func: c_int) {
    let is = |d: &PciDevice| (d.bus as c_int, d.dev as c_int, d.func as c_int) == (bus, dev, func);
    let mut spare = SPARE.lock();
    if spare.is_some() { return; }
    let mut ours = GPU.lock();
    if ours.is_some() && !ours.as_ref().is_some_and(|g| is(&g.dev.pci)) { return; }
    let d = pci::DEVICES.lock().iter().find(|d| is(d)).copied();
    *spare = match (ours.take(), d) {
        (Some(g), _) => Some(g),
        (None, Some(d)) => prepare(&d).map_err(|e| crate::klog!("vtgpu {}: {}", addr(&d), e)).ok(),
        _ => None,
    };
    if let Some(g) = spare.as_mut() { let _ = g.dev.reset(); }
}

/// ... and has made the picture the console draws on now.
extern "C" fn flusher(f: usize) {
    let Some(i) = *FBINFO.lock() else { return };
    AT.0.store(i.phys, Ordering::Relaxed);
    AT.1.store(size(i.width as u32, i.height as u32), Ordering::Relaxed);
    FLUSH.store(f, Ordering::Release);
    fb::watch(i.height);
}

pub fn export_symbols() {
    crate::kmod::export("freetnu_gfx_virtio", release as *const () as u64);
    crate::kmod::export("freetnu_gfx_flusher", flusher as *const () as u64);
    // (what its buffers cost, and whom)
    crate::kmod::export("freetnu_gfx_program", crate::compat::payers::program as *const () as u64);
    crate::kmod::export("freetnu_gfx_charge", charge as *const () as u64);
}

extern "C" fn charge(program: u64, n: i64) -> core::ffi::c_int { crate::compat::payers::charge(program, n) as core::ffi::c_int }

/// The driver has failed, or nothing will run any more: the device without
/// it, showing what the console draws on. A reset gives a virtio-vga that
/// never got a picture from us the firmware's back. (No waiting for locks:
/// who holds them may be stopped.)
pub fn take_back() {
    let (Some(mut spare), Some(mut ours)) = (SPARE.try_lock(), GPU.try_lock()) else { return };
    let Some(mut g) = spare.take() else { return };
    FLUSH.store(0, Ordering::Release);
    if let Some(i) = FBINFO.try_lock().and_then(|i| *i).filter(|i| owns(i.phys) && i.pitch == i.width * 4) { (g.phys, g.w, g.h) = (i.phys, i.width as u32, i.height as u32); }
    if g.phys == 0 { let _ = g.dev.reset(); return; }
    if let Err(e) = g.begin() { crate::klog!("vtgpu: {}", e); return; }
    fb::painted(0, g.h as usize);
    *ours = Some(g);
}

/// The last picture before nothing runs any more: send it and wait a moment.
pub fn last() {
    take_back();
    let Some(mut g) = GPU.try_lock() else { return };
    let Some(g) = g.as_mut() else { return };
    fb::painted(0, g.h as usize);
    let end = pit::uptime_ms() + 200;
    g.last = 0;
    loop {
        g.step();
        if g.pending == 0 && !fb::waiting() || g.vq.broken() || pit::uptime_ms() > end { break; }
        g.last = 0;
        core::hint::spin_loop();
    }
}

/// The device has forgotten everything (suspend to RAM).
pub fn resume() {
    let mut g = GPU.lock();
    let Some(g) = g.as_mut() else { return };
    match g.begin() { Ok(()) => fb::painted(0, g.h as usize), Err(e) => crate::klog!("vtgpu: {}", e) }
}
