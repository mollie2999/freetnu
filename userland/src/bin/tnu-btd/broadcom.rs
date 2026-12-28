//! Broadcom's controllers work from their ROM. A patch makes them better: a
//! list of commands (*.hcd) that Broadcom gives only to those who sell the
//! cards, so it is not in a package; who has it (it is in the driver for
//! Windows, or in linux-firmware for a few) puts it into /lib/firmware/brcm.
use crate::hci::Hci;
use tnu::prelude::*;
use tnu::{fs, sys};

const DIR: &str = "/lib/firmware/brcm";
/// LMP subversion: what the file is called after
const CHIPS: [(u16, &str); 12] = [
    (0x2105, "BCM20703A1"), (0x210B, "BCM43142A0"), (0x2112, "BCM4314A0"), (0x2118, "BCM20702A0"), (0x2126, "BCM4335A0"), (0x220E, "BCM20702A1"),
    (0x230F, "BCM4356A2"), (0x4106, "BCM4335B0"), (0x410E, "BCM20702B0"), (0x6109, "BCM4335C0"), (0x610C, "BCM4354"), (0x6607, "BCM4350C5"),
];

pub fn setup(h: &mut Hci) -> Result<String, String> {
    h.sync(0x0C03, &[], 5000)?;
    sys::sleep_ms(100);
    let v = h.sync(0x1001, &[], 2000)?;
    if v.len() < 9 || v[5..7] != [15, 0] { return Ok(String::from("no firmware needed")); }
    let (rev, sub) = (u16::from_le_bytes([v[2], v[3]]), u16::from_le_bytes([v[7], v[8]]));
    let chip = CHIPS.iter().find(|c| c.0 == sub).map_or("BCM", |c| c.1);
    // the chip knows its numbers best
    let (vid, pid) = match h.sync(0xFC5A, &[], 2000) { Ok(p) if p.len() >= 5 => (u16::from_le_bytes([p[1], p[2]]), u16::from_le_bytes([p[3], p[4]])), _ => (h.usb.vid, h.usb.pid) };
    let names = [format!("{}-{:04x}-{:04x}.hcd", chip, vid, pid), format!("BCM-{:04x}-{:04x}.hcd", vid, pid), format!("{}-{:04x}-{:04x}.hcd", chip, h.usb.vid, h.usb.pid)];
    let Some((n, f)) = names.iter().find_map(|n| Some((n, fs::read(&format!("{}/{}", DIR, n)).ok()?))) else {
        return Ok(format!("Broadcom {} (build {}), from its ROM: {}/{} would patch it", chip, rev & 0xFFF, DIR, names[0]));
    };
    sys::klog(&format!("tnu-btd: loading {} ({} KiB)", n, f.len().div_ceil(1024)));
    h.sync(0xFC2E, &[], 2000)?;
    sys::sleep_ms(50);
    let mut at = 0;
    while at + 3 <= f.len() {
        let (op, end) = (u16::from_le_bytes([f[at], f[at + 1]]), at + 3 + f[at + 2] as usize);
        let p = f.get(at + 3..end).ok_or_else(|| format!("{}/{}: damaged", DIR, n))?;
        h.sync(op, p, 2000)?;
        at = end;
    }
    sys::sleep_ms(250); // the patch starts
    h.sync(0x0C03, &[], 5000)?;
    sys::sleep_ms(100);
    Ok(format!("Broadcom {}, firmware {} loaded", chip, n))
}
