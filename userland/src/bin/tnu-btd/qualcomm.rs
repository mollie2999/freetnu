//! Qualcomm's controllers work from their ROM, some of them badly: a patch
//! (qca/rampatch_usb_*) and the settings of the board (qca/nvm_usb_*, both of
//! the package bt-firmware) go to them through the data endpoint. The older
//! Atheros AR3012 is told the same way (ar3k/*), but comes back as another
//! device; the AR3011 has nothing at all but a loader (ath3k-1.fw).
use crate::hci::Hci;
use crate::usb::Usb;
use tnu::prelude::*;
use tnu::{fs, sys};

const DIR: &str = "/lib/firmware";
/// Requests: here comes a file, how far are you, what are you
const LOAD: u8 = 1; const STATE: u8 = 5; const NORMAL: u8 = 7; const VERSION: u8 = 9; const SWITCH: u8 = 10;
const PATCHED: u8 = 0x80; const CONFIGURED: u8 = 0x40;

/// (ROM; size of the header of the patch and of the settings, where the
/// patch has its version)
const ROMS: [(u32, usize, usize, usize); 10] = [
    (0x100, 20, 4, 8), (0x101, 20, 4, 8), (0x200, 28, 4, 16), (0x201, 28, 4, 16), (0x300, 28, 4, 16), (0x302, 28, 4, 16),
    (0x0013_0100, 40, 4, 16), (0x0013_0200, 40, 4, 16), (0x0013_0201, 40, 4, 16), (0x0019_0200, 40, 4, 16),
];

pub fn is(vid: u16, pid: u16) -> bool {
    match vid {
        // QCA61x4, 9377
        0x0CF3 if matches!(pid, 0x535B | 0xE007 | 0xE009 | 0xE010 | 0xE300 | 0xE301 | 0xE360 | 0xE500) => true,
        0x0489 if matches!(pid, 0xE092 | 0xE09F | 0xE0A2) => true,
        0x04CA if matches!(pid, 0x3011 | 0x3015 | 0x3016 | 0x301A | 0x3021) => true,
        0x13D3 if matches!(pid, 0x3491 | 0x3496 | 0x3501 | 0x3503) => true,
        0x0B05 => matches!(pid, 0x1825 | 0x1868),
        // WCN6855, WCN785x
        0x0CF3 => matches!(pid, 0xE600 | 0xE700),
        0x0489 => matches!(pid, 0xE0C7 | 0xE0C9..=0xE0CC | 0xE0CE | 0xE0D0 | 0xE0D6 | 0xE0DE | 0xE0DF | 0xE0E1 | 0xE0E3 | 0xE0EA | 0xE0EC | 0xE0F3 | 0xE0FC | 0xE100 | 0xE103 | 0xE10A | 0xE10D | 0xE11B | 0xE11C | 0xE11F | 0xE141 | 0xE14A | 0xE14B | 0xE14D),
        0x04CA => matches!(pid, 0x3022..=0x3024 | 0x3A22 | 0x3A24 | 0x3A26 | 0x3A27),
        0x10AB => matches!(pid, 0x9108 | 0x9109 | 0x9208 | 0x9209 | 0x9308 | 0x9309 | 0x9408 | 0x9409 | 0x9508 | 0x9509 | 0x9608 | 0x9609 | 0x9F09),
        0x13D3 => matches!(pid, 0x3623 | 0x3624),
        0x28DE => pid == 0x1401,
        0x2C7C => matches!(pid, 0x0130..=0x0132),
        _ => false,
    }
}
pub fn is_ar3012(vid: u16, pid: u16) -> bool {
    match vid {
        0x0489 => matches!(pid, 0xE036 | 0xE03C | 0xE04D | 0xE04E | 0xE056 | 0xE057 | 0xE05F | 0xE076 | 0xE078 | 0xE095),
        0x04C5 => pid == 0x1330,
        0x04CA => matches!(pid, 0x3004..=0x3008 | 0x300B | 0x300D | 0x300F | 0x3010 | 0x3014 | 0x3018),
        0x0930 => matches!(pid, 0x0219 | 0x021C | 0x0220 | 0x0227),
        0x0B05 => pid == 0x17D0,
        0x0CF3 => matches!(pid, 0x0036 | 0x3004 | 0x3008 | 0x311D..=0x311F | 0x3121 | 0x817A | 0x817B | 0xE003..=0xE006),
        0x13D3 => matches!(pid, 0x3362 | 0x3375 | 0x3393 | 0x3395 | 0x3402 | 0x3408 | 0x3423 | 0x3432 | 0x3472 | 0x3474 | 0x3487 | 0x3490),
        _ => false,
    }
}
/// A loader, not yet a controller
pub fn is_ar3011(vid: u16, pid: u16) -> bool {
    matches!((vid, pid), (0x0CF3, 0x3000 | 0x3002 | 0xE019) | (0x0489, 0xE027 | 0xE03D) | (0x04F2, 0xAFF1) | (0x0930, 0x0215) | (0x13D3, 0x3304) | (0x03F0, 0x311D))
}

fn u4(b: &[u8], o: usize) -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) }
fn u2(b: &[u8], o: usize) -> Option<u32> { Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as u32) }

fn file(n: &str) -> Result<Vec<u8>, String> { fs::read(&format!("{}/{}", DIR, n)).map_err(|_| format!("{}/{} is missing: install the package bt-firmware", DIR, n)) }
/// The header as a request, the rest through the data endpoint
fn load(u: &mut Usb, name: &str, f: &[u8], head: usize) -> Result<(), String> {
    if f.len() <= head { return Err(format!("{}/{}: damaged", DIR, name)); }
    sys::klog(&format!("tnu-btd: loading {} ({} KiB)", name, f.len().div_ceil(1024)));
    u.tell(0x40, LOAD, 0, 0, &f[..head])?;
    sys::sleep_ms(20); // the endpoint changes its duty
    for c in f[head..].chunks(4096) { u.bulk(c)?; }
    Ok(())
}

struct Version { rom: u32, patch: u32, ram: u32, board: u16 }
fn version(u: &mut Usb) -> Result<Version, String> {
    let v = u.ask(0xC0, VERSION, 0, 0, 16)?;
    if v.len() < 16 { return Err(String::from("Qualcomm: no version")); }
    let board = u16::from_be_bytes([v[12], v[13]]);
    Ok(Version { rom: u4(&v, 0).unwrap(), patch: u4(&v, 4).unwrap(), ram: u4(&v, 8).unwrap(), board: if v[15] == 0x80 && board != 0xFFFF { board } else { 0 } })
}
fn state(u: &mut Usb) -> Result<u8, String> { u.ask(0xC0, STATE, 0, 0, 1)?.first().copied().ok_or(String::from("Qualcomm: no state")) }

/// What the files of a chip are called: the patch, the settings
fn names(v: &Version) -> (String, String) {
    let dir = if v.rom == 0x0013_0201 && v.board == 0x030A { "qca/QCA2066" } else { "qca" };
    let gf = if matches!(v.ram, 0x400C_1200 | 0x400C_1211) { "_gf" } else { "" };
    let board = if v.board != 0 { format!("_{:04x}", v.board) } else { String::new() };
    (format!("{}/rampatch_usb_{:08x}.bin", dir, v.rom), format!("{}/nvm_usb_{:08x}{}{}.bin", dir, v.rom, gf, board))
}

pub fn setup(h: &mut Hci) -> Result<String, String> {
    let u = &mut h.usb;
    let v = version(u)?;
    let Some(&(_, head, settings, at)) = ROMS.iter().find(|r| r.0 == v.rom) else {
        return if v.rom >> 16 != 0 { Ok(format!("Qualcomm {:08x}, needs no firmware", v.rom)) } else { Err(format!("Qualcomm: ROM {:x} is not known", v.rom)) };
    };
    let st = state(u)?;
    let name = names(&v).0;
    if st & PATCHED == 0 {
        let f = file(&name)?;
        // for this ROM, and newer than what is there
        let (Some(high), Some(low), Some(patch)) = (u2(&f, at), u2(&f, at + 2), u2(&f, at + 4)) else { return Err(format!("{}/{}: damaged", DIR, name)) };
        let rom = if v.rom >> 16 != 0 { high << 16 | low } else { low };
        if rom != v.rom || patch <= v.patch { return Err(format!("{}/{} is for ROM {:x}, version {:x}; the chip has {:x}, {:x}", DIR, name, rom, patch, v.rom, v.patch)); }
        load(u, &name, &f, head)?;
    }
    let v = version(u)?;
    if st & CONFIGURED == 0 {
        let (n, plain) = (names(&v).1, names(&Version { board: 0, ..v }).1);
        // (a board without settings of its own does with the common ones)
        let (n, f) = match file(&n) { Ok(f) => (n, f), Err(e) => match file(&plain) { Ok(f) => (plain, f), _ => return Err(e) } };
        load(u, &n, &f, settings)?;
        if v.rom >= 0x0013_0201 { sys::sleep_ms(100); } // it starts anew by itself
    }
    Ok(format!("Qualcomm {:x}, patch {:x}", v.rom, v.patch))
}

/// The AR3012 with its first firmware. true: it goes away now, and comes back
/// with the new one.
pub fn ar3012(h: &mut Hci) -> Result<bool, String> {
    let u = &mut h.usb;
    if u.release > 1 { return Ok(false); }
    let v = u.ask(0xC0, VERSION, 0, 0, 20)?;
    let (Some(rom), Some(build), Some(&clock)) = (u4(&v, 0), u4(&v, 4), v.get(12)) else { return Err(String::from("Atheros: no version")) };
    let st = state(u)?;
    if st & PATCHED == 0 {
        let n = format!("ar3k/AthrBT_0x{:08x}.dfu", rom);
        let f = file(&n)?;
        let end = f.len().saturating_sub(8);
        if u4(&f, end) != Some(rom) || u4(&f, end + 4).is_none_or(|b| b <= build) { return Err(format!("{}/{} is not for this chip", DIR, n)); }
        load(u, &n, &f, 20)?;
    }
    let n = format!("ar3k/ramps_0x{:08x}_{}.dfu", rom, match clock { 0 => 26, 1 => 40, 2 => 19, _ => 0 });
    let f = file(&n)?;
    load(u, &n, &f, 20)?;
    if state(u)? & 0x3F != 0x0E { u.tell(0x40, NORMAL, 0, 0, &[])?; }
    // (it is gone before it can answer)
    let _ = u.tell(0x40, SWITCH, 0, 0, &[]);
    Ok(true)
}

/// Firmware for a loader; what comes back is a controller.
pub fn ar3011(path: &str) -> Result<(), String> {
    let mut u = Usb::loader(path)?;
    let f = file("ath3k-1.fw")?;
    load(&mut u, "ath3k-1.fw", &f, 20)
}
