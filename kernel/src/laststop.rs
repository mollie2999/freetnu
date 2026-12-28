//! What the last start ended with, and starting more carefully after that.
//!
//! A computer that stops while it starts, and then starts again by itself, does
//! the same for ever: nobody can read why, or get at it. So the stop screen
//! writes down why it came, in a variable of the UEFI firmware (nothing else is
//! there this early, and a live system has no disk of its own). The next start
//! reads that. If the computer had stopped within two minutes, it starts without what
//! a computer can do without: first without the driver of the graphics card, sound
//! and the deep ways to save power, then also without the code in the firmware's
//! tables and all processors but one, and only then without the network cards too:
//! without a network nobody can ask for help or fetch a better version. If that does
//! not help, or if nothing can be written down, the page with the reason stays.
//!
//! A careful start that went well is followed by an ordinary one, in case it was
//! a chance; when that stops too, this version of the kernel goes on being careful
//! here. Another version begins anew, and so does `careful=0` on the command line, or
//! a 0 written to /proc/sys/kernel/careful.
use crate::drivers::efi;
use alloc::format;
use alloc::string::{String, ToString};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use spin::{Mutex, Once};

const NAME: &str = "FreeTNULastStop";
/// Milliseconds: who has come this far has started (`careful.after=SECONDS`).
fn early() -> u64 { crate::cmdline_arg("careful.after").and_then(|v| v.parse().ok()).unwrap_or(120u64) * 1000 }
const MOST: u32 = 3;
const VERSION: &str = crate::RELEASE;

/// `kind`: 's' it stopped, 'k' stay as careful as `level`, 't' try it the ordinary way.
#[derive(Clone, Default)]
struct Record { kind: char, level: u32, tries: u32, up: u64, version: String, why: String }

fn parse(d: &[u8]) -> Option<Record> {
    let t = core::str::from_utf8(d).ok()?;
    let (head, why) = t.split_once('\n').unwrap_or((t, ""));
    let mut w = head.split(' ');
    let kind = w.next()?.chars().next().filter(|c| "skt".contains(*c))?;
    let mut n = || w.next()?.parse::<u64>().ok();
    let (level, tries, up) = (n()?.min(MOST as u64) as u32, n()?.min(99) as u32, n()?);
    Some(Record { kind, level, tries, up, version: w.next()?.into(), why: why.into() })
}
fn text(r: &Record) -> String { format!("{} {} {} {} {}\n{}", r.kind, r.level, r.tries, r.up, r.version, r.why) }

/// How careful this start is, and what was read when it began.
static LEVEL: AtomicU32 = AtomicU32::new(0);
static LAST: Mutex<Option<Record>> = Mutex::new(None);
pub fn level() -> u32 { LEVEL.load(Relaxed) }

/// How careful to be after `r`.
fn after(r: &Record) -> u32 {
    match r.kind {
        _ if r.version != VERSION => 0,
        's' if r.up < early() => (r.level + 1).min(MOST),
        'k' => r.level,
        _ => 0,
    }
}

/// As early as the firmware can be asked.
pub fn read() {
    let Some(r) = efi::own(NAME).and_then(|d| parse(&d)) else { return };
    if r.kind == 's' {
        let l = format!("the last start stopped after {} s ({}{}): {}", r.up / 1000, r.version, if r.level > 0 { ", careful" } else { "" }, r.why.replace('\n', " | "));
        crate::klog!("laststop: {}", l);
        crate::guard::tell(l);
    }
    let level = if crate::cmdline_arg("careful") == Some("0") { 0 } else { after(&r) };
    if level > 0 {
        LEVEL.store(level, Relaxed);
        let aml = level > 1 || r.why.contains("while: ACPI");
        let more = format!("careful={} gfx=safe snd=off cstate=1 nocpufreq d3=off d3cold=off gpu.rest=off astra.gl=0{}{}", level, if aml { " acpi.aml=0" } else { "" }, match level { 0 | 1 => "", 2 => " nosmp sci=off", _ => " nosmp nobsd sci=off" });
        crate::klog!("laststop: this start is a careful one: {}", more);
        crate::guard::tell(format!("careful start {}: without graphics driver, sound{}", level, match level { 3.. => ", network, battery and touchpad", _ if aml => ", battery and touchpad", _ => "" }));
        MORE.call_once(|| more);
    }
    *LAST.lock() = Some(r);
}
/// What the careful start adds to the command line.
static MORE: Once<String> = Once::new();
pub fn more() -> &'static str { MORE.get().map_or("", |s| s.as_str()) }

/// The stop screen is up. Write down why; true if starting again by itself makes sense.
pub fn stopped(why: &[String]) -> bool {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if ONCE.swap(true, Relaxed) { return false; }
    let up = crate::arch::pit::uptime_ms();
    let tries = LAST.try_lock().and_then(|l| l.as_ref().filter(|r| r.version == VERSION).map(|r| r.tries)).unwrap_or(0);
    let mut w: String = why.join("\n");
    if let Some((i, _)) = w.char_indices().nth(500) { w.truncate(i); }
    let r = Record { kind: 's', level: level(), tries, up, version: VERSION.to_string(), why: w };
    let kept = efi::set_own(NAME, text(&r).as_bytes());
    up >= early() || kept && level() < MOST
}

/// /proc/sys/kernel/careful: how careful this start is. Written, 0 makes the next one
/// an ordinary one whatever was remembered (somebody misses what was left out).
pub fn level_read() -> String { format!("{}\n", level()) }
pub fn level_write(d: &[u8]) -> i64 {
    if d.trim_ascii() != b"0" { return -22; }
    if LAST.lock().is_none() { return d.len() as i64; }
    if !efi::set_own(NAME, &[]) { return -5; }
    *LAST.lock() = None;
    crate::klog!("laststop: the next start is an ordinary one, as asked for");
    d.len() as i64
}

/// The computer has been up for a while: what the next start should do.
fn settled() {
    let Some(r) = LAST.lock().clone() else { return };
    let next = match r.kind {
        's' if level() > 0 => { let tries = r.tries + 1; Some(Record { kind: if tries > 1 { 'k' } else { 't' }, level: level(), tries, up: 0, version: VERSION.to_string(), why: String::new() }) }
        'k' if level() > 0 => return,
        _ => None,
    };
    let done = efi::set_own(NAME, next.as_ref().map_or(String::new(), text).as_bytes());
    crate::klog!("laststop: {}{}", match &next { None => "all is well again", Some(r) if r.kind == 'k' => "it stays careful until another version of the kernel is there", _ => "the next start is an ordinary one" }, if done { "" } else { " (the firmware did not take that)" });
    *LAST.lock() = next;
}
pub fn start() {
    if LAST.lock().is_none() { return; }
    crate::kthread::spawn("laststop", || {
        static WAIT: u8 = 0;
        while crate::arch::pit::uptime_ms() < early() { crate::kthread::ksleep(&raw const WAIT as usize, early() - crate::arch::pit::uptime_ms().min(early()) + 10, false); }
        settled();
    });
}

/// `crash=N`: stop at the end of the start as long as it is not more careful than
/// that (tests/qemu/laststop).
pub fn test() { if crate::cmdline_arg("crash").and_then(|v| v.parse::<u32>().ok()).is_some_and(|n| level() < n) { crate::guard::off(); panic!("crash= on the command line"); } }
