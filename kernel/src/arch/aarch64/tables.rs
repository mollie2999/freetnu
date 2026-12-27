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
    /// interrupt translation services (GICv3): number, where
    pub its: Vec<(u32, u64)>,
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
            0x0F => m.its.push((u32at(e, 4), u64at(e, 8))),
            _ => {}
        }
        at += t[at + 1] as usize;
    }
    (m.dist != 0).then_some(m)
}

/// What a PCI function is called at the interrupt translation service, and at
/// which one (IORT: from the bridge, maybe through a memory unit, to it).
/// Without the table the names are the same.
pub fn translate(rid: u32) -> (Option<u32>, u32) {
    let Some(t) = find(b"IORT") else { return (None, rid) };
    let node = |at: usize| t.get(at..at + 16).map(|n| (n[0], u16at(n, 1) as usize, u32at(n, 8) as usize, u32at(n, 12) as usize));
    let mut at = u32at(t, 40) as usize;
    for _ in 0..u32at(t, 36) {
        let Some((kind, len, _, _)) = node(at) else { break };
        if len < 16 { break; }
        // the bridge of the first group of buses
        if kind == 2 && u32at(t, at + 28) == 0 {
            let (mut here, mut id) = (at, rid);
            for _ in 0..4 {
                let Some((_, _, n, maps)) = node(here) else { break };
                let hit = (0..n).map(|i| here + maps + i * 20).find(|&m| u32at(t, m + 16) & 1 == 0 && id >= u32at(t, m) && id - u32at(t, m) <= u32at(t, m + 4));
                let Some(m) = hit else { break };
                (id, here) = (id - u32at(t, m) + u32at(t, m + 8), u32at(t, m + 12) as usize);
                if t.get(here) == Some(&0) { return (Some(u32at(t, here + 20)), id); }
            }
        }
        at += len;
    }
    (None, rid)
}

/// The interrupt of the virtual timer.
pub fn timer_irq() -> u32 { find(b"GTDT").map(|t| u32at(t, 64)).filter(|n| (16..32).contains(n)).unwrap_or(27) }

/// The serial line the firmware uses itself.
pub fn console() -> bool {
    let Some(t) = find(b"SPCR") else { return false };
    let at = u64at(t, 44);
    if t.len() < 52 || t[40] != 0 || at == 0 { return false; }
    let pl011 = match t[36] { 3 | 13 | 14 => true, 0 | 1 | 18 => false, _ => return false };
    crate::mm::paging::map_phys(at, 0x1000, true);
    crate::drivers::serial::init_at(crate::mm::phys_to_virt(at) as u64, pl011, if pl011 || t[43] == 3 { 4 } else { 1 });
    true
}

/// Does the firmware answer calls at all? (FADT)
pub fn psci() -> bool { find(b"FACP").is_some_and(|t| t.len() > 130 && u16at(t, 129) & 1 != 0) }
/// Is the firmware called with HVC (a virtual machine) or SMC? (FADT)
pub fn psci_by_hvc() -> bool { find(b"FACP").is_some_and(|t| t.len() > 130 && u16at(t, 129) & 2 != 0) }
