//! What the firmware's ACPI tables say about the board: interrupt controller,
//! timer, console. Read before anything else of ACPI is used.
use alloc::vec::Vec;

fn u16at(t: &[u8], o: usize) -> u32 { t.get(o..o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32) }
fn u32at(t: &[u8], o: usize) -> u32 { t.get(o..o + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) }
fn u64at(t: &[u8], o: usize) -> u64 { u32at(t, o) as u64 | (u32at(t, o + 4) as u64) << 32 }

pub fn find(sig: &[u8; 4]) -> Option<&'static [u8]> {
    (0..).map_while(crate::drivers::acpi::table).map(|t| unsafe {
        let len = (t.add(4) as *const u32).read_unaligned() as usize;
        core::slice::from_raw_parts(t, len)
    }).find(|t| &t[..4] == sig)
}

/// The generic interrupt controller, as MADT describes it.
#[derive(Default)]
pub struct Madt {
    pub version: u8,
    pub dist: u64,
    /// registers of the processor this is asked on (version 2: the same for all)
    pub cpu: u64,
    /// redistributors: where, how long (0: that of one processor)
    pub redist: Vec<(u64, u64)>,
    /// frames that turn a write into an interrupt (GICv2m): where, first, how many
    pub frames: Vec<(u64, u32, u32)>,
    /// interrupt translation services (GICv3)
    pub its: Vec<u64>,
}

pub fn madt() -> Option<Madt> {
    let t = find(b"APIC")?;
    let mut m = Madt::default();
    let mut at = 44;
    while at + 2 <= t.len() && t[at + 1] >= 2 {
        let e = &t[at..(at + t[at + 1] as usize).min(t.len())];
        match e[0] {
            0x0B => {
                if m.cpu == 0 { m.cpu = u64at(e, 32); }
                let r = u64at(e, 60);
                if r != 0 { m.redist.push((r, 0)); }
            }
            0x0C => { m.dist = u64at(e, 8); m.version = e.get(20).copied().unwrap_or(0); }
            0x0D => {
                let base = u64at(e, 8);
                // (without the flag the frame itself says which are its own)
                let (n, first) = if u32at(e, 16) & 1 != 0 { (u16at(e, 20), u16at(e, 22)) } else { (0, 0) };
                m.frames.push((base, first, n));
            }
            0x0E => m.redist.push((u64at(e, 4), u32at(e, 12) as u64)),
            0x0F => m.its.push(u64at(e, 8)),
            _ => {}
        }
        at += t[at + 1] as usize;
    }
    (m.dist != 0).then_some(m)
}

/// The interrupt of the virtual timer.
pub fn timer_irq() -> u32 { find(b"GTDT").map(|t| u32at(t, 64)).filter(|n| (16..32).contains(n)).unwrap_or(27) }

/// The console: kind of UART (3, 13, 14: PL011 or like it; 0, 1, 18: 16550) and
/// where.
pub fn console() -> Option<(u8, u64, u8)> {
    let t = find(b"SPCR")?;
    (t[40] == 0 && u64at(t, 44) != 0).then(|| (t[36], u64at(t, 44), t[41]))
}
