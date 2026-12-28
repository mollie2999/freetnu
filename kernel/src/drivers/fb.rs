//! Linear framebuffer with a RAM shadow buffer (VRAM reads are very slow on
//! real hardware, so scrolling is done in RAM and blitted).
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::{AcqRel, Acquire, Relaxed, Release}};

/// A display that has to be told what changed (virtio/gpu.rs): the lines drawn
/// on since it last asked. `WATCHED` is its height, 0 without one: then
/// drawing costs one look at it.
static WATCHED: AtomicUsize = AtomicUsize::new(0);
static FIRST: AtomicU32 = AtomicU32::new(u32::MAX);
static BEHIND: AtomicU32 = AtomicU32::new(0);
/// The program that has the display mapped it.
pub static MAPPED: AtomicBool = AtomicBool::new(false);

pub fn watch(height: usize) { WATCHED.store(height, Release); painted(0, height); }
/// Lines `y0..y1` were drawn on.
#[inline] pub fn painted(y0: usize, y1: usize) {
    if WATCHED.load(Relaxed) == 0 || y0 >= y1 { return; }
    FIRST.fetch_min(y0 as u32, AcqRel);
    BEHIND.fetch_max(y1 as u32, AcqRel);
}
pub fn waiting() -> bool { BEHIND.load(Acquire) != 0 }
/// The lines to send, and none from now on.
pub fn drawn(height: usize) -> Option<(usize, usize)> {
    // (who mapped the frame buffer draws without telling)
    if MAPPED.load(Relaxed) {
        FIRST.store(u32::MAX, Relaxed); BEHIND.store(0, Relaxed);
        return Some((0, height));
    }
    let end = BEHIND.swap(0, AcqRel) as usize;
    if end == 0 { return None; }
    // (none: another processor is in the middle of `painted`, and its first
    // line went with the lines before)
    let first = match FIRST.swap(u32::MAX, AcqRel) { u32::MAX => 0, f => f as usize };
    (first < end.min(height)).then(|| (first, end.min(height)))
}

pub struct Framebuffer {
    pub addr: *mut u32,
    pub width: usize,
    pub height: usize,
    pub stride: usize, // in pixels
    pub shadow: Vec<u32>,
    pub rshift: u8, pub gshift: u8, pub bshift: u8,
    /// the shadow is newer than VRAM (scrolls are batched, see `flush`)
    pub dirty: bool,
    pub last_flush: u64,
    /// a virtual terminal that is not on screen: drawing only updates its text grid
    pub hidden: bool,
}

unsafe impl Send for Framebuffer {}

impl Framebuffer {
    #[inline]
    pub fn color(&self, rgb: u32) -> u32 {
        let r = (rgb >> 16) & 0xff; let g = (rgb >> 8) & 0xff; let b = rgb & 0xff;
        (r << self.rshift) | (g << self.gshift) | (b << self.bshift)
    }

    #[inline]
    pub fn put(&mut self, x: usize, y: usize, c: u32) {
        if self.hidden { return; }
        let i = y * self.width + x;
        self.shadow[i] = c;
        if !self.dirty { unsafe { self.addr.add(y * self.stride + x).write_volatile(c); } painted(y, y + 1); }
    }

    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, c: u32) {
        if self.hidden { return; }
        for yy in y..(y + h).min(self.height) {
            let row = yy * self.width;
            for xx in x..(x + w).min(self.width) { self.shadow[row + xx] = c; }
            if self.dirty { continue; }
            unsafe {
                let dst = self.addr.add(yy * self.stride);
                for xx in x..(x + w).min(self.width) { dst.add(xx).write_volatile(c); }
            }
        }
        if !self.dirty { painted(y, (y + h).min(self.height)); }
    }

    /// Scroll up by `rows` pixel rows, filling with `bg`.
    pub fn scroll(&mut self, rows: usize, bg: u32) {
        if self.hidden { return; }
        let w = self.width; let h = self.height;
        if rows >= h { self.fill_rect(0, 0, w, h, bg); return; }
        self.shadow.copy_within(rows * w.., 0);
        for p in &mut self.shadow[(h - rows) * w..] { *p = bg; }
        // VRAM is slow (uncached or write-combined over PCIe): redraw at most
        // ~60 times a second instead of once per scrolled line
        self.dirty = true;
    }

    /// Copy the shadow to VRAM if it changed. `force` ignores the rate limit.
    pub fn flush(&mut self, force: bool) {
        if !self.dirty || self.hidden { return; }
        let now = crate::arch::pit::uptime_ms();
        if !force && now.saturating_sub(self.last_flush) < 16 { return; }
        self.blit_all();
        self.dirty = false;
        self.last_flush = now;
    }

    pub fn blit_all(&mut self) {
        if self.hidden { return; }
        for y in 0..self.height {
            unsafe {
                let src = self.shadow.as_ptr().add(y * self.width);
                let dst = self.addr.add(y * self.stride);
                core::ptr::copy_nonoverlapping(src, dst, self.width);
            }
        }
        painted(0, self.height);
    }
}

impl Framebuffer {
    /// Same geometry, no pixels: the screen of a VT in the background.
    pub fn detached(&self) -> Framebuffer {
        Framebuffer { addr: self.addr, width: self.width, height: self.height, stride: self.stride, shadow: Vec::new(),
            rshift: self.rshift, gshift: self.gshift, bshift: self.bshift, dirty: false, last_flush: 0, hidden: true }
    }
}
