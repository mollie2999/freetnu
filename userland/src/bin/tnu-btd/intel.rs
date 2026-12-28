//! Intel's controllers start in a boot loader and wait for their firmware
//! (ibt-*.sfi, package bt-firmware): all from the Wireless-AC 8260 to the
//! AX211 and BE200; those of the BE201 and later wait twice, first for a
//! better loader. The file is a signed header and a list of HCI commands, sent
//! in pieces; then the chip is told where to start. The Wireless 7260, 3160,
//! 7265 and 3165 run from their ROM and take a patch: commands, and what has
//! to be answered to each.
use crate::hci::Hci;
use tnu::prelude::*;
use tnu::{fs, sys};

const DIR: &str = "/lib/firmware/intel";
const SEND: u16 = 0xFC09;

fn secure_send(h: &mut Hci, kind: u8, d: &[u8]) -> Result<(), String> {
    for c in d.chunks(252) {
        let mut p = vec![kind];
        p.extend_from_slice(c);
        h.sync(SEND, &p, 3000)?;
    }
    Ok(())
}

/// What a chip that describes itself in fields says (AX210 and later)
struct Fields { hw: u32, step: u32, state: u32, elliptic: bool, base: String, id: String }
fn fields(v: &[u8]) -> Fields {
    let (mut i, mut f, mut id) = (1, [0u32; 256], String::new());
    while i + 2 <= v.len() && i + 2 + v[i + 1] as usize <= v.len() {
        let d = &v[i + 2..i + 2 + v[i + 1] as usize];
        f[v[i] as usize] = d.iter().take(4).rev().fold(0, |a, b| a << 8 | *b as u32);
        // (a part of a file's name)
        if v[i] == 0x50 { id = d.iter().take_while(|c| **c != 0).map(|c| *c as char).filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect(); }
        i += 2 + d.len();
    }
    let top = |t: u32| (((t & 0xFFF) << 4 | t >> 24 & 15) as u16).swap_bytes();
    Fields { hw: f[0x12] >> 16 & 0x3F, step: f[0x10] >> 24 & 15, state: f[0x1C], elliptic: f[0x2F] == 1, base: format!("ibt-{:04x}-{:04x}", top(f[0x10]), top(f[0x11])), id }
}
/// What the chip runs
const LOADER: u32 = 1; const BETTER: u32 = 2; const FIRMWARE: u32 = 3;

/// Some boards want a weaker or stronger answer on the line between the two
/// halves of the radio: the computer's own firmware knows.
fn line(h: &mut Hci) {
    let v = fs::read("/sys/firmware/efi/efivars/UefiCnvCommonDSBR-e65d8884-d4af-4b20-8d03-772ecc3da531").ok().filter(|v| v.len() == 9).map_or(0, |v| u32::from_le_bytes(v[5..9].try_into().unwrap()));
    let _ = h.sync(0xFC0A, &[v as u8 & 1, (v >> 4) as u8 & 15], 2000);
}

pub fn setup(h: &mut Hci) -> Result<String, String> {
    let r = chip(h);
    h.usb.boot = false;
    r
}

fn chip(h: &mut Hci) -> Result<String, String> {
    // these do not say that they take commands, or sleep, before a reset
    if matches!(h.usb.pid, 0x07DC | 0x0A2A | 0x0AA7) { let _ = h.sync(0x0C03, &[], 5000); }
    // the boot loader may answer on either endpoint
    h.usb.boot = true;
    let mut v = h.sync(0xFC05, &[0xFF], 2000).or_else(|_| h.sync(0xFC05, &[], 2000))?;
    let old = |v: &[u8]| v.len() == 10 && v[1] == 0x37;
    let mut f = fields(&v);
    // (their files are named after what the older question tells)
    if !old(&v) && matches!(f.hw, 0x11..=0x14) { v = h.sync(0xFC05, &[], 2000)?; }
    if old(&v) {
        let (hw, rev, fw) = (v[2], v[3], v[4]);
        if matches!(hw, 7 | 8) { h.usb.boot = false; return patch(h, &v); }
        if fw == 0x23 { return Ok(format!("Intel {:02x}.{:02x}, firmware running", hw, rev)); }
        if fw != 0x06 { return Err(format!("Intel {:02x}: unknown firmware state {:02x}", hw, fw)); }
        // the boot loader: what it wants to be given
        let p = h.sync(0xFC0D, &[], 2000)?;
        if p.len() < 7 { return Err(String::from("no boot parameters")); }
        let name = if matches!(hw, 0x0B | 0x0C) { format!("ibt-{}-{}", hw, u16::from_le_bytes([p[4], p[5]])) } else { format!("ibt-{}-{}-{}", hw, rev, v[5]) };
        load(h, &name, 0, false)?;
        settings(h, &name);
        return Ok(format!("Intel, firmware {} loaded", name));
    }
    if f.state == FIRMWARE { return Ok(String::from("Intel, firmware running")); }
    if !matches!(f.state, LOADER | BETTER) { return Err(format!("Intel {:02x}: unknown firmware state {}", f.hw, f.state)); }
    if f.hw >= 0x1E && f.state == LOADER {
        load(h, &format!("{}-iml", f.base), f.hw, f.elliptic)?;
        f = fields(&h.sync(0xFC05, &[0xFF], 2000)?);
        if f.state == LOADER { return Err(format!("Intel {:02x}: the second loader does not run", f.hw)); }
        if f.state == BETTER && (matches!(f.hw, 0x1E | 0x22) && f.step == 1 || f.hw == 0x1F) { line(h); }
    }
    let name = if f.hw >= 0x1E && !f.id.is_empty() { format!("{}-{}", f.base, f.id) } else { f.base.clone() };
    if f.state != FIRMWARE { load(h, &name, f.hw, f.elliptic)?; }
    h.usb.boot = false;
    settings(h, &name);
    if matches!(f.hw, 0x1C | 0x1D) { line(h); }
    Ok(format!("Intel, firmware {} loaded", name))
}

/// The settings of the board, one command for each
fn settings(h: &mut Hci, name: &str) {
    h.usb.boot = false;
    let Ok(ddc) = fs::read(&format!("{}/{}.ddc", DIR, name)) else { return };
    let mut i = 0;
    while i < ddc.len() && i + 1 + ddc[i] as usize <= ddc.len() { let n = 1 + ddc[i] as usize; let _ = h.sync(0xFC8B, &ddc[i..i + n], 1000); i += n; }
}

/// A patch for a chip that runs from its ROM
fn patch(h: &mut Hci, v: &[u8]) -> Result<String, String> {
    let what = format!("Intel {:02x}.{:02x}", v[2], v[3]);
    if v[9] != 0 { return Ok(format!("{}, patch {:02x} in place", what, v[9])); }
    let names = [format!("ibt-hw-{:x}.{:x}.{:x}-fw-{:x}.{:x}.{:x}.{:x}.{:x}.bseq", v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]), format!("ibt-hw-{:x}.{:x}.bseq", v[1], v[2])];
    // it works without, only worse
    let Some((n, f)) = names.iter().find_map(|n| Some((n, fs::read(&format!("{}/{}", DIR, n)).ok()?))) else { return Ok(format!("{}, {}/{} is missing: install the package bt-firmware", what, DIR, names[0])); };
    sys::klog(&format!("tnu-btd: loading {} ({} KiB)", n, f.len().div_ceil(1024)));
    h.sync(0xFC11, &[1, 0], 2000)?;
    let r = replay(h, &f);
    // and out again: as it was, with the patch, or without it
    h.sync(0xFC11, &[0, match r { Ok(true) => 2, Ok(false) => 0, Err(_) => 1 }], 2000)?;
    match r { Ok(_) => Ok(format!("{}, firmware {} loaded", what, n)), Err(e) => Ok(format!("{} without its patch ({}: {})", what, n, e)) }
}
/// Every command of the file, and the last of the events that must come of
/// it. true: there was a patch among them.
fn replay(h: &mut Hci, f: &[u8]) -> Result<bool, String> {
    let bad = || String::from("damaged");
    let (mut at, mut patched) = (0, false);
    while at < f.len() {
        if f[at] != 1 { return Err(bad()); }
        let c = f.get(at + 1..at + 4).ok_or_else(bad)?;
        let op = u16::from_le_bytes([c[0], c[1]]);
        let p = f.get(at + 4..at + 4 + c[2] as usize).ok_or_else(bad)?;
        at += 4 + p.len();
        let mut want = None;
        while f.get(at) == Some(&2) {
            let n = 2 + *f.get(at + 2).ok_or_else(bad)? as usize;
            want = Some(f.get(at + 1..at + 1 + n).ok_or_else(bad)?);
            at += 1 + n;
        }
        h.expect(op, p, want.ok_or_else(bad)?, 3000)?;
        patched |= op == 0xFC8E;
    }
    Ok(patched)
}

/// One file into a waiting boot loader, and off it goes. `hw`: which chip, if
/// it is one that describes itself.
fn load(h: &mut Hci, name: &str, hw: u32, elliptic: bool) -> Result<(), String> {
    let file = format!("{}/{}.sfi", DIR, name);
    let sfi = fs::read(&file).map_err(|_| format!("{} is missing: install the package bt-firmware", file))?;
    if sfi.len() < 2116 { return Err(format!("{}: damaged", file)); }
    sys::klog(&format!("tnu-btd: loading {} ({} KiB)", name, sfi.len() / 1024));
    let r = send(h, &file, &sfi, hw, elliptic);
    // back to where it began, for the next try
    if r.is_err() && !h.usb.gone { let _ = h.usb.command(0xFC01, &[1, 1, 1, 0, 0, 0, 0, 0]); sys::sleep_ms(150); }
    r
}
fn send(h: &mut Hci, file: &str, sfi: &[u8], hw: u32, elliptic: bool) -> Result<(), String> {
    // the newer files are signed twice: RSA, then elliptic; the newest in one
    // header with a signature that quantum computers do not break
    let twice = hw != 0 && sfi[652..656] == [0, 0, 2, 0];
    let body = if hw >= 0x20 && sfi[8..12] == [0, 0x97, 6, 0] {
        for (kind, r) in [(0, 0..128), (3, 128..224), (2, 224..320), (5, 320..372), (4, 372..2116)] { secure_send(h, kind, &sfi[r])?; }
        2116
    } else if elliptic {
        if !twice { return Err(format!("{}: lacks the signature this chip wants", file)); }
        for (kind, r) in [(0, 644..772), (3, 772..868), (2, 868..964)] { secure_send(h, kind, &sfi[r])?; }
        964
    } else {
        for (kind, r) in [(0, 0..128), (3, 128..384), (2, 388..644)] { secure_send(h, kind, &sfi[r])?; }
        if twice { 964 } else { 644 }
    };
    let (mut at, mut from, mut start) = (body, body, 0u32);
    while at + 3 <= sfi.len() {
        let (op, n) = (u16::from_le_bytes([sfi[at], sfi[at + 1]]), 3 + sfi[at + 2] as usize);
        if at + n > sfi.len() { break; }
        if op == 0xFC0E && n >= 7 { start = u32::from_le_bytes(sfi[at + 3..at + 7].try_into().unwrap()); }
        at += n;
        // only whole commands, and a multiple of four bytes
        if (at - from) % 4 == 0 { secure_send(h, 1, &sfi[from..at])?; from = at; }
    }
    h.wait_vendor(0x06, 5000).ok_or("the controller did not accept the firmware")?;
    let mut r = vec![0, 1, 0, 1];
    r.extend_from_slice(&start.to_le_bytes());
    h.usb.command(0xFC01, &r)?;
    h.wait_vendor(0x02, 3000).ok_or("the firmware did not start")?;
    Ok(())
}
