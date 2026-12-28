//! MediaTek's controllers (MT7921, 7922, 7925, 7902, 7927 and the older 7663
//! and 7668) are mute until their firmware is there (package bt-firmware).
//! Orders go out as an HCI command; the answers are fetched from the control
//! endpoint. The formats are those of Linux's btmtk.c, which is under the ISC
//! licence:
//!
//! Copyright (C) 2021 MediaTek Inc.
//!
//! Permission to use, copy, modify, and/or distribute this software for any
//! purpose with or without fee is hereby granted, provided that the above
//! copyright notice and this permission notice appear in all copies.
//!
//! THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
//! WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
//! MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY
//! SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
//! WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION
//! OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN
//! CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
use crate::hci::{now, Hci};
use tnu::prelude::*;
use tnu::{fs, sys};

const DIR: &str = "/lib/firmware/mediatek";
/// Orders: a piece of the patch, a function on or off, start anew, who has the patch
const PATCH: u8 = 1; const FUNCTION: u8 = 6; const RESET: u8 = 7; const SEMAPHORE: u8 = 0x17;
/// Registers: how the endpoints come out of a reset, the reset of Bluetooth
/// alone (7921, 7922; 7925), what interrupts wait
const EP_RST: u32 = 0x7401_1890; const SUBSYS: u32 = 0x7000_2610; const SUBSYS3: u32 = 0x7002_8610;
const INT0: u32 = 0x7400_0024; const INT1: u32 = 0x7400_0308; const WDT: u32 = 0x7400_03A0; const MISC: u32 = 0x7000_2510;

/// These say 0 when asked what they are
const MT6639: [(u16, u16); 6] = [(0x0489, 0xE13A), (0x0489, 0xE0FA), (0x0489, 0xE10F), (0x0489, 0xE110), (0x0489, 0xE116), (0x13D3, 0x3588)];

/// Is it one of MediaTek's? (Many carry the numbers of who built the card.)
pub fn is(vid: u16, pid: u16) -> bool {
    match vid {
        0x0E8D | 0x35F5 => true,
        0x043E => matches!(pid, 0x3109 | 0x310C),
        0x0489 => matches!(pid, 0xE0C8 | 0xE0CD | 0xE0D8 | 0xE0D9 | 0xE0E0 | 0xE0E2 | 0xE0E4 | 0xE0F1 | 0xE0F2 | 0xE0F5 | 0xE0F6 | 0xE0FA | 0xE102 | 0xE10F..=0xE111 | 0xE113 | 0xE116 | 0xE118 | 0xE11D | 0xE11E
            | 0xE124 | 0xE134 | 0xE135 | 0xE139 | 0xE13A | 0xE14E..=0xE153 | 0xE156 | 0xE158 | 0xE170 | 0xE174),
        0x04CA => matches!(pid, 0x3801 | 0x3802 | 0x3804 | 0x3807 | 0x38E4),
        0x13D3 => matches!(pid, 0x3560 | 0x3563 | 0x3564 | 0x3567 | 0x3568 | 0x3576 | 0x3578..=0x3580 | 0x3583..=0x3585 | 0x3588 | 0x3594 | 0x3596 | 0x3602..=0x3610 | 0x3613..=0x3615 | 0x3620..=0x3622 | 0x3625 | 0x3627 | 0x3628 | 0x3630 | 0x3631 | 0x3633),
        0x2C7C => pid == 0x7009,
        _ => false,
    }
}

fn u4(b: &[u8], o: usize) -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) }
fn read(h: &mut Hci, reg: u32) -> Result<u32, String> { let b = h.usb.ask(0xC0, 0x63, (reg >> 16) as u16, reg as u16, 4)?; u4(&b, 0).ok_or(String::from("MediaTek: a register without a value")) }
fn uread(h: &mut Hci, reg: u32) -> Result<u32, String> { let b = h.usb.ask(0xDE, 1, (reg >> 16) as u16, reg as u16, 4)?; u4(&b, 0).ok_or(String::from("MediaTek: a register without a value")) }
fn uwrite(h: &mut Hci, reg: u32, v: u32) -> Result<(), String> { h.usb.tell(0x5E, 2, (reg >> 16) as u16, reg as u16, &v.to_le_bytes()) }

/// An order and what came of it: the flag, and a word if there is one.
fn order(h: &mut Hci, op: u8, flag: u8, d: &[u8]) -> Result<(u8, Option<u16>), String> {
    let n = d.len() as u16 + 1;
    let mut p = vec![1, op, n as u8, (n >> 8) as u8, flag];
    p.extend_from_slice(d);
    h.usb.command(0xFC6F, &p)?;
    let (end, mut tries) = (now() + 10_000, 0);
    loop {
        if let Ok(e) = h.usb.ask(0xC0, 1, 48, 0, 64) {
            if e.len() >= 7 {
                if e[3] != op { return Err(format!("MediaTek: answer {} to order {}", e[3], op)); }
                return Ok((e[6], (e.len() >= 9).then(|| u16::from_be_bytes([e[7], e[8]]))));
            }
        }
        if h.usb.gone { return Err(String::from("MediaTek: the controller is gone")); }
        if now() >= end { return Err(format!("MediaTek: no answer to order {}", op)); }
        tries += 1;
        if tries > 3 { sys::sleep_ms(1); }
    }
}

/// The file of a chip
fn name(id: u32, version: u32, flavour: bool) -> Option<String> {
    let v = (version & 0xFF) + 1;
    Some(match id {
        0x6639 => format!("mt7927/BT_RAM_CODE_MT6639_2_{:x}_hdr.bin", v),
        0x7925 => format!("mt7925/BT_RAM_CODE_MT7925_1_{:x}_hdr.bin", v),
        0x7961 if flavour => format!("BT_RAM_CODE_MT7961_1a_{:x}_hdr.bin", v),
        0x7922 | 0x7961 | 0x7902 => format!("BT_RAM_CODE_MT{:04x}_1_{:x}_hdr.bin", id, v),
        _ => return None,
    })
}

fn pieces(h: &mut Hci, d: &[u8]) -> Result<(), String> {
    let n = d.chunks(250).count();
    for (i, c) in d.chunks(250).enumerate() {
        let flag = if i == 0 { 1 } else if i + 1 == n { 3 } else { 2 };
        if order(h, PATCH, flag, c)?.0 == 1 { return Err(format!("MediaTek: piece {} of the firmware was refused", i)); }
    }
    Ok(())
}

/// A file of sections, each with a description the chip wants to see first
fn sections(h: &mut Hci, id: u32, f: &[u8]) -> Result<(), String> {
    let bad = || String::from("MediaTek: the firmware file is damaged");
    let n = u4(f, 32 + 12).ok_or_else(bad)? as usize;
    if n > 64 { return Err(bad()); }
    for i in 0..n {
        let map = f.get(96 + 64 * i..160 + 64 * i).ok_or_else(bad)?;
        let (at, len, kind) = (u4(map, 4).unwrap() as usize, u4(map, 16).unwrap() as usize, u4(map, 32).unwrap());
        // (this one hangs when it is given the parts meant for others)
        if len == 0 || (id == 0x6639 && kind & 0xFF != 1) { continue; }
        let d = at.checked_add(len).and_then(|e| f.get(at..e)).ok_or_else(bad)?;
        let mut q = vec![0u8];
        q.extend_from_slice(&map[12..64]);
        let mut tries = 0;
        loop {
            match order(h, PATCH, 0, &q)?.0 {
                2 => break,
                1 => { tries += 1; if tries == 20 { return Err(String::from("MediaTek: someone else is loading the firmware")); } sys::sleep_ms(100); }
                _ => { pieces(h, d)?; break; }
            }
        }
    }
    sys::sleep_ms(100);
    Ok(())
}

/// Bluetooth's part of the chip begins anew; the Wi-Fi's does not notice.
fn restart(h: &mut Hci, id: u32) -> Result<(), String> {
    match id {
        0x7922 => {
            let v = uread(h, SUBSYS)?; uwrite(h, SUBSYS, v | 0x2020)?; uwrite(h, EP_RST, 0x0001_0001)?;
            let v = uread(h, SUBSYS)?; uwrite(h, SUBSYS, v | 1)?; sys::sleep_ms(100);
        }
        0x7925 | 0x6639 => {
            let v = uread(h, SUBSYS3)?; uwrite(h, SUBSYS3, v | 1 << 5)?;
            let v = uread(h, SUBSYS3)?; uwrite(h, SUBSYS3, v & 0xFFFF_00FF | 1 << 13)?; uwrite(h, EP_RST, 0x0001_0001)?;
            let v = uread(h, SUBSYS3)?; uwrite(h, SUBSYS3, v | 1)?;
            for r in [INT0, INT1] { uwrite(h, r, 0xFF)?; uread(h, r)?; }
            sys::sleep_ms(100);
        }
        _ => {
            uwrite(h, EP_RST, 0x0001_0001)?; uread(h, WDT)?; uwrite(h, SUBSYS, 1)?;
            for r in [INT0, INT1] { uwrite(h, r, 0xFF)?; uread(h, r)?; }
            sys::sleep_ms(20); uwrite(h, SUBSYS, 0)?; uread(h, SUBSYS)?;
        }
    }
    for _ in 0..50 { if uread(h, MISC)? & 0x100 != 0 { return Ok(()); } sys::sleep_ms(20); }
    Err(String::from("MediaTek: the reset does not end"))
}

fn file(n: &str) -> Result<Vec<u8>, String> { fs::read(&format!("{}/{}", DIR, n)).map_err(|_| format!("{}/{} is missing: install the package bt-firmware", DIR, n)) }

pub fn setup(h: &mut Hci) -> Result<String, String> {
    let mut id = read(h, 0x8000_0008)?;
    if id != 0x7663 { id = read(h, 0x7001_0200)?; }
    if id == 0 && MT6639.contains(&(h.usb.vid, h.usb.pid)) { id = 0x6639; }
    if matches!(id, 0x7663 | 0x7668) { return old(h, id); }
    let (version, flavour) = (read(h, 0x8002_1004)?, read(h, 0x7001_0020)? & 0x80 != 0);
    let n = name(id, version, flavour).ok_or_else(|| format!("MediaTek {:04x}: not known yet", id))?;
    let f = file(&n)?;
    sys::klog(&format!("tnu-btd: loading {} ({} KiB)", n, f.len() / 1024));
    if let Err(e) = sections(h, id, &f) {
        sys::klog(&format!("tnu-btd: {}: once more, from a reset", e));
        restart(h, id)?;
        sections(h, id, &f)?;
    }
    uwrite(h, EP_RST, 0x0001_0001)?;
    order(h, FUNCTION, 0, &[1])?;
    Ok(format!("MediaTek {:04x}, firmware {:x} loaded", id, u4(&f, 20).unwrap_or(0) >> 16))
}

/// The chips before 2020: one patch, and Bluetooth is a function to be turned on.
fn old(h: &mut Hci, id: u32) -> Result<String, String> {
    if order(h, SEMAPHORE, 1, &[])?.0 == 2 {
        let n = format!("mt{:04x}pr2h.bin", id);
        let f = file(&n)?;
        if f.len() < 31 { return Err(format!("{}/{}: damaged", DIR, n)); }
        sys::klog(&format!("tnu-btd: loading {} ({} KiB)", n, f.len() / 1024));
        order(h, FUNCTION, 3, &[1])?; // the memory it goes to
        pieces(h, &f[30..])?;
        order(h, RESET, 4, &[])?;
        sys::sleep_ms(10);
    }
    let end = now() + 5000;
    let on = loop {
        match order(h, FUNCTION, 4, &[0])? {
            (_, Some(0x404)) => break true,
            (_, Some(0x420)) if now() < end => sys::sleep_ms(2),
            (_, Some(0x420)) => return Err(String::from("MediaTek: Bluetooth does not come on")),
            _ => break false,
        }
    };
    if !on { order(h, FUNCTION, 0, &[1])?; }
    let _ = h.sync(0xFC7A, &[5, 0x40, 6, 0x40, 6, 0, 0], 2000); // sleep between two packets
    Ok(format!("MediaTek {:04x}, firmware loaded", id))
}
