//! virtio-gpu, 2D: the display of a virtual machine that has no frame buffer
//! the firmware could hand over (QEMU's `virtio-gpu-pci`, what UTM gives a
//! guest on an ARM Mac). The picture is in ordinary memory; the parts that
//! were drawn on are sent to the host from the clock, at most 60 times a
//! second. To everything above it is a linear frame buffer like the
//! firmware's: the text consoles, /dev/fb0 and drivers/drm.rs draw on it.
//! (virtio 1.2, 5.7)
use super::{addr, Device, Seg, Virtq, VENDOR};
use crate::arch::pit;
use crate::drivers::console::{self, FbInfo, FBINFO};
use crate::drivers::fb::{self, Framebuffer};
use crate::drivers::net::Dma;
use crate::drivers::pci::{self, PciDevice};
use crate::mm::{phys_to_virt, pmm};
use core::sync::atomic::{AtomicU64, Ordering};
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
}

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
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

fn attach(d: &PciDevice) -> Result<Gpu, &'static str> {
    let mut dev = Device::open(d)?;
    dev.negotiate(0, 0)?;
    let vq = match dev.queue(0, 16) { Ok(q) => q, Err(e) => { dev.fail(); return Err(e); } };
    let Some(page) = Dma::new(4096) else { dev.fail(); return Err("out of memory"); };
    dev.driver_ok();
    let mut g = Gpu { dev, vq, page, phys: 0, w: USUAL.0, h: USUAL.1, pending: 0, last: 0 };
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
    /// Send the lines that were drawn on. Never waits.
    fn step(&mut self) {
        while self.pending > 0 && self.vq.pop().is_some() { self.pending -= 1; }
        let now = pit::uptime_ms();
        if self.pending > 0 || self.vq.broken() || now.saturating_sub(self.last) < FRAME_MS { return; }
        let Some((y0, y1)) = fb::drawn(self.h as usize) else { return };
        self.last = now;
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

/// Timer tick (interrupt context: only ever try the lock).
pub fn tick() { if let Some(mut g) = GPU.try_lock() { if let Some(g) = g.as_mut() { g.step(); } } }

/// The last picture before nothing runs any more: send it and wait a moment.
pub fn last() {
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
    let ok = g.dev.restart().and_then(|_| g.dev.negotiate(0, 0)).and_then(|_| g.dev.program(&mut g.vq));
    g.pending = 0;
    match ok {
        Ok(()) => { g.dev.driver_ok(); if !g.show() { crate::klog!("vtgpu: the picture does not come back"); } fb::painted(0, g.h as usize); }
        Err(e) => crate::klog!("vtgpu: {}", e),
    }
}
