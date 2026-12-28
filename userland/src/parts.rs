//! The partition table of a disk: read, changed in memory, written back.
//!
//! GPT and MBR (with the logical partitions in an extended one). What this
//! module does not understand it leaves alone: attributes, the boot code in
//! the first sector, the numbers and the identity of every partition that
//! stays. A table that is damaged or unusual is refused, not repaired.
//! Everything is in sectors of the disk; new partitions begin and end at whole
//! MiB.
use crate::diskfmt::{crc32, guid_fmt, guid_parse, pread, pwrite, random_guid};
use crate::sys;
use alloc::{format, string::String, vec, vec::Vec};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind { Gpt, Mbr }

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub num: u32,
    pub start: u64,
    pub sectors: u64,
    /// GPT: the type as text; MBR: "0x83"
    pub ty: String,
    pub name: String,
    pub id: [u8; 16],
    pub attrs: u64,
    /// MBR: starts the computer (the active one)
    pub active: bool,
    /// logical: where the table is that names it
    ebr: u64,
}
impl Entry {
    pub fn end(&self) -> u64 { self.start + self.sectors }
    pub fn logical(&self) -> bool { self.ebr != 0 }
    pub fn uuid(&self) -> String { guid_fmt(&self.id) }
    pub fn type_name(&self) -> &'static str { TYPES.iter().find(|t| t.1.eq_ignore_ascii_case(&self.ty) || t.2 == self.ty).map_or("", |t| t.3) }
}

#[derive(Clone)]
pub struct Table {
    pub kind: Kind,
    pub ss: u64,
    pub total: u64,
    /// the first and the last sector for partitions
    pub first: u64,
    pub last: u64,
    pub id: [u8; 16],
    pub entries: Vec<Entry>,
    /// MBR: the extended partition: slot (0..4), type, start, length
    pub extended: Option<(usize, u8, u64, u64)>,
    /// sector 0 as it is
    head: Vec<u8>,
    /// GPT: how many entries the table has room for
    slots: usize,
}

/// Short name, GPT type, MBR type, what it is.
pub const TYPES: &[(&str, &str, &str, &str)] = &[
    ("linux", "0fc63daf-8483-4772-8e79-3d69d8477de4", "0x83", "Linux files"),
    ("efi", "c12a7328-f81f-11d2-ba4b-00a0c93ec93b", "0xef", "EFI System Partition"),
    ("windows", "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", "0x07", "Windows files"),
    ("swap", "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f", "0x82", "Swap"),
    ("freetnu", "3e1f4b52-9a8d-4c07-b0e9-46524545544e", "0x83", "FreeTNU root"),
    ("bios", "21686148-6449-6e6f-744e-656564454649", "0xda", "BIOS boot"),
    ("fat", "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", "0x0c", "FAT32"),
    ("recovery", "de94bba4-06d1-4d40-a16a-bfd50179d6ac", "0x27", "Windows recovery"),
    ("msr", "e3c9e316-0b5c-4db8-817d-f92df00215ae", "0x00", "Reserved by Windows"),
    ("lvm", "e6d6d379-f507-44c2-a23c-238f2a3df928", "0x8e", "LVM"),
    ("luks", "ca7d7ccb-63ed-4c53-861c-1742536059cc", "0xe8", "Encrypted (LUKS)"),
    ("home", "933ac7e1-2eb4-4f13-b844-0e14e2aef915", "0x83", "Linux home"),
];

fn le16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn le64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }
fn is_extended(t: u8) -> bool { matches!(t, 0x05 | 0x0F | 0x85) }

/// One line of an MBR: active, type, start, length. (The old way to count,
/// cylinders and heads, says "look at the numbers instead".)
fn slot(active: bool, ty: u8, start: u32, len: u32) -> [u8; 16] {
    let mut e = [0u8; 16];
    e[0] = if active { 0x80 } else { 0 };
    if ty != 0 { e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]); }
    e[4] = ty;
    e[8..12].copy_from_slice(&start.to_le_bytes());
    e[12..16].copy_from_slice(&len.to_le_bytes());
    e
}

impl Table {
    /// An empty table for a disk of `total` sectors of `ss` bytes.
    pub fn new(kind: Kind, ss: u64, total: u64) -> Result<Table, String> {
        if !(512..=4096).contains(&ss) || total * ss < 4 << 20 { return Err(String::from("this disk is too small for partitions")); }
        if kind == Kind::Mbr && total > u32::MAX as u64 + 1 { return Err(String::from("an MBR table can only describe 2 TiB: use GPT")); }
        let mut t = Table { kind, ss, total, first: 0, last: 0, id: random_guid(), entries: Vec::new(), extended: None, head: vec![0u8; ss as usize], slots: 128 };
        t.bounds();
        if kind == Kind::Mbr { let id = t.id; t.head[440..444].copy_from_slice(&id[..4]); }
        Ok(t)
    }

    /// GPT: what the two copies of the table leave free. A disk can have
    /// become longer since they were written (that of a virtual machine).
    fn bounds(&mut self) {
        match self.kind {
            Kind::Gpt => { let e = (self.slots as u64 * 128).div_ceil(self.ss); self.first = 2 + e; self.last = self.total - 2 - e; }
            Kind::Mbr => { self.first = 1; self.last = self.total.min(u32::MAX as u64) - 1; }
        }
    }
    fn mib(&self) -> u64 { (1 << 20) / self.ss }

    /// The table of a disk; None: it has none.
    pub fn read(fd: i32, ss: u64, total: u64) -> Result<Option<Table>, String> {
        if !(512..=4096).contains(&ss) || total * ss < 1 << 20 { return Ok(None); }
        let head = pread(fd, 0, ss as usize)?;
        if le16(&head, 510) != 0xAA55 { return Ok(None); }
        let slots: Vec<&[u8]> = head[446..510].chunks(16).collect();
        // a file system without a table has the same two bytes at the end
        if slots.iter().any(|e| e[0] & 0x7F != 0) || slots.iter().all(|e| e[4] == 0) && (&head[3..11] == b"NTFS    " || &head[3..11] == b"EXFAT   " || &head[54..57] == b"FAT" || &head[82..85] == b"FAT") { return Ok(None); }
        if slots.iter().any(|e| e[4] == 0xEE) { return Self::read_gpt(fd, ss, total, head.clone()).map(Some); }
        Self::read_mbr(fd, ss, total, head.clone()).map(Some)
    }

    fn read_gpt(fd: i32, ss: u64, total: u64, head: Vec<u8>) -> Result<Table, String> {
        let copy = |lba: u64| -> Option<(Vec<u8>, Vec<u8>)> {
            let h = pread(fd, lba * ss, ss as usize).ok()?;
            let len = le32(&h, 12) as usize;
            if &h[..8] != b"EFI PART" || !(92..=ss as usize).contains(&len) || le64(&h, 24) != lba { return None; }
            let mut z = h[..len].to_vec();
            z[16..20].fill(0);
            if crc32(&z) != le32(&h, 16) { return None; }
            let (n, size) = (le32(&h, 80) as usize, le32(&h, 84) as usize);
            if n == 0 || n > 1024 || size != 128 { return None; }
            let e = pread(fd, le64(&h, 72).checked_mul(ss)?, (n * size).div_ceil(ss as usize) * ss as usize).ok()?;
            if crc32(&e[..n * size]) != le32(&h, 88) { return None; }
            Some((h, e[..n * size].to_vec()))
        };
        let (h, e) = copy(1).or_else(|| copy(total - 1)).ok_or("the partition table (GPT) is damaged, or of a kind that is not known here")?;
        let mut t = Table { kind: Kind::Gpt, ss, total, first: 0, last: 0, id: h[56..72].try_into().unwrap(), entries: Vec::new(), extended: None, head, slots: e.len() / 128 };
        t.bounds();
        // (some tools leave more room before the first one, and mean it)
        t.first = t.first.max(le64(&h, 40).min(t.mib()));
        for (i, x) in e.chunks(128).enumerate() {
            if x[..16].iter().all(|&b| b == 0) { continue; }
            let (a, b) = (le64(x, 32), le64(x, 40));
            if b < a || b >= total { return Err(format!("partition {} ends behind the disk: the table is damaged", i + 1)); }
            let name: Vec<u16> = x[56..128].chunks(2).map(|c| le16(c, 0)).take_while(|&u| u != 0).collect();
            t.entries.push(Entry { num: i as u32 + 1, start: a, sectors: b - a + 1, ty: guid_fmt(x[..16].try_into().unwrap()), name: String::from_utf16_lossy(&name), id: x[16..32].try_into().unwrap(), attrs: le64(x, 48), active: false, ebr: 0 });
        }
        t.sound()?;
        Ok(t)
    }

    fn read_mbr(fd: i32, ss: u64, total: u64, head: Vec<u8>) -> Result<Table, String> {
        let mut id = [0u8; 16];
        id[..4].copy_from_slice(&head[440..444]);
        let mut t = Table { kind: Kind::Mbr, ss, total, first: 0, last: 0, id, entries: Vec::new(), extended: None, head, slots: 4 };
        t.bounds();
        let entry = |num: u32, e: &[u8], base: u64, ebr: u64| Entry { num, start: base + le32(e, 8) as u64, sectors: le32(e, 12) as u64, ty: format!("0x{:02x}", e[4]), name: String::new(), id: [0; 16], attrs: 0, active: e[0] & 0x80 != 0, ebr };
        for i in 0..4 {
            let e: [u8; 16] = t.head[446 + i * 16..462 + i * 16].try_into().unwrap();
            if e[4] == 0 || le32(&e, 12) == 0 { continue; }
            if is_extended(e[4]) {
                if t.extended.is_some() { return Err(String::from("this disk has two extended partitions: such a table is not changed here")); }
                t.extended = Some((i, e[4], le32(&e, 8) as u64, le32(&e, 12) as u64));
            } else { t.entries.push(entry(i as u32 + 1, &e, 0, 0)); }
        }
        if let Some((_, _, base, len)) = t.extended {
            let (mut at, mut num) = (base, 5);
            loop {
                let s = pread(fd, at * ss, ss as usize)?;
                if le16(&s, 510) != 0xAA55 { if at == base { break; } return Err(String::from("the list of logical partitions is damaged")); }
                if s[450] != 0 && le32(&s, 458) != 0 { t.entries.push(entry(num, &s[446..462], at, at)); num += 1; }
                if !is_extended(s[466]) || le32(&s, 474) == 0 { break; }
                let next = base + le32(&s, 470) as u64;
                if next <= at || next >= base + len || num > 60 { return Err(String::from("the list of logical partitions is damaged")); }
                at = next;
            }
        }
        for e in &t.entries { if e.end() > total { return Err(format!("partition {} ends behind the disk: the table is damaged", e.num)); } }
        t.sound()?;
        Ok(t)
    }

    /// No two partitions have the same place.
    fn sound(&self) -> Result<(), String> {
        let mut v: Vec<&Entry> = self.entries.iter().collect();
        v.sort_by_key(|e| e.start);
        for w in v.windows(2) { if w[0].end() > w[1].start { return Err(format!("partitions {} and {} overlap: such a table is not changed here", w[0].num, w[1].num)); } }
        if let Some((_, _, a, n)) = self.extended {
            for e in &self.entries { if e.logical() != (e.start >= a && e.end() <= a + n) { return Err(String::from("a partition lies across the extended one: such a table is not changed here")); } }
        }
        Ok(())
    }

    pub fn get(&self, num: u32) -> Option<&Entry> { self.entries.iter().find(|e| e.num == num) }

    /// What is free, in whole MiB: (start, length, inside the extended partition).
    pub fn free(&self) -> Vec<(u64, u64, bool)> {
        let mib = self.mib();
        let mut v = Vec::new();
        let mut gaps = |from: u64, to: u64, used: &mut Vec<(u64, u64)>, inside: bool| {
            used.sort();
            let mut at = from;
            for &(a, b) in used.iter().chain(core::iter::once(&(to, to))) {
                // (a logical partition has its own table in front of it)
                let (x, y) = (at.next_multiple_of(mib), a.max(at) / mib * mib);
                if y > x && y - x > inside as u64 * mib { v.push((x, y - x, inside)); }
                at = at.max(b);
            }
        };
        let ext = self.extended.map(|(_, _, a, n)| (a, a + n));
        let mut outer: Vec<(u64, u64)> = self.entries.iter().filter(|e| !e.logical()).map(|e| (e.start, e.end())).chain(ext).collect();
        gaps(self.first, self.last + 1, &mut outer, false);
        if let Some((a, b)) = ext {
            let mut inner: Vec<(u64, u64)> = self.entries.iter().filter(|e| e.logical()).map(|e| (e.ebr.min(e.start), e.end())).collect();
            gaps(a, b, &mut inner, true);
        }
        v.sort();
        v
    }

    /// How long the partition can get at the most, in sectors: what is free
    /// directly behind it belongs to it then.
    pub fn longest(&self, num: u32) -> u64 {
        let Some(p) = self.get(num) else { return 0 };
        let limit = match self.extended { Some((_, _, a, n)) if p.logical() => a + n, _ => self.last + 1 };
        let next = self.entries.iter().filter(|e| e.num != num && e.start >= p.end()).map(|e| if e.logical() && p.logical() { e.ebr.min(e.start) } else { e.start })
            .chain(self.extended.filter(|x| !p.logical() && x.2 >= p.end()).map(|x| x.2)).min().unwrap_or(limit).min(limit);
        // (the last whole MiB; a partition that ends in between keeps its end)
        ((next / self.mib() * self.mib()).max(p.end())) - p.start
    }

    /// A new partition of `sectors` (0: all of the space) at `at`, or where
    /// it fits best: the smallest place that is large enough.
    pub fn add(&mut self, at: Option<u64>, sectors: u64, ty: &str, name: &str) -> Result<u32, String> {
        let mib = self.mib();
        let want = sectors.next_multiple_of(mib);
        let ty = self.type_of(ty)?;
        let mut places = self.free();
        // (a primary one is no longer possible when all four are taken)
        let primaries = self.entries.iter().filter(|e| !e.logical()).count() + self.extended.is_some() as usize;
        if self.kind == Kind::Mbr && primaries >= 4 { places.retain(|p| p.2); if places.is_empty() { return Err(String::from("an MBR table has room for four partitions only, and all are in use")); } }
        if self.kind == Kind::Gpt && self.entries.len() >= self.slots { return Err(String::from("the partition table is full")); }
        let room = |p: &(u64, u64, bool)| p.1 - if p.2 { mib } else { 0 };
        let p = match at {
            Some(a) => { if a % mib != 0 { return Err(String::from("a partition begins at a whole MiB")); } let p = places.iter().find(|p| a >= p.0 + if p.2 { mib } else { 0 } && a < p.0 + p.1).ok_or("there is no free space at this place")?; (if p.2 { a - mib } else { a }, p.0 + p.1 - a + if p.2 { mib } else { 0 }, p.2) }
            None if sectors == 0 => *places.iter().max_by_key(|p| room(p)).ok_or("there is no free space on this disk")?,
            None => *places.iter().filter(|p| room(p) >= want).min_by_key(|p| room(p)).ok_or_else(|| match places.iter().map(|p| room(p)).max() { Some(m) => format!("there is not that much free space in one piece: {} at the most", crate::util::human_size(m * self.ss)), None => String::from("there is no free space on this disk") })?,
        };
        let (start, ebr) = if p.2 { (p.0 + mib, p.0) } else { (p.0, 0) };
        let len = if sectors == 0 { room(&p) } else { want };
        if len > room(&p) { return Err(format!("there is less free space at this place: {}", crate::util::human_size(room(&p) * self.ss))); }
        let num = if p.2 { 5 + self.entries.iter().filter(|e| e.logical() && e.start < start).count() as u32 } else { (1..=self.slots as u32).find(|n| self.get(*n).is_none() && self.extended.is_none_or(|x| x.0 as u32 + 1 != *n)).unwrap() };
        if p.2 { for e in self.entries.iter_mut().filter(|e| e.logical() && e.num >= num) { e.num += 1; } }
        self.entries.push(Entry { num, start, sectors: len, ty, name: name.chars().take(36).collect(), id: if self.kind == Kind::Gpt { random_guid() } else { [0; 16] }, attrs: 0, active: false, ebr });
        self.entries.sort_by_key(|e| e.num);
        Ok(num)
    }

    /// The type `t` ("linux", "0x83", a GUID) as this table writes it.
    pub fn type_of(&self, t: &str) -> Result<String, String> {
        if let Some(x) = TYPES.iter().find(|x| x.0 == t || x.1.eq_ignore_ascii_case(t)) { return Ok(String::from(if self.kind == Kind::Gpt { x.1 } else { x.2 })); }
        let t = t.to_ascii_lowercase();
        match self.kind {
            Kind::Gpt if t.len() == 36 && t.bytes().filter(u8::is_ascii_hexdigit).count() == 32 && t.bytes().any(|c| c != b'0' && c != b'-') => Ok(guid_fmt(&guid_parse(&t))),
            Kind::Mbr if t.strip_prefix("0x").and_then(|h| u8::from_str_radix(h, 16).ok()).is_some_and(|n| n != 0 && n != 0xEE && !is_extended(n)) => Ok(t),
            _ => Err(format!("{}: there is no such type of partition", t)),
        }
    }
    pub fn set_type(&mut self, num: u32, t: &str) -> Result<(), String> { let t = self.type_of(t)?; let e = self.entries.iter_mut().find(|e| e.num == num).ok_or("there is no such partition")?; e.ty = t; Ok(()) }

    pub fn remove(&mut self, num: u32) -> Result<(), String> {
        let i = self.entries.iter().position(|e| e.num == num).ok_or("there is no such partition")?;
        let gone = self.entries.remove(i);
        if gone.logical() {
            // the ones behind it move up, as everywhere
            for e in self.entries.iter_mut().filter(|e| e.logical() && e.num > num) { e.num -= 1; }
            if !self.entries.iter().any(|e| e.logical()) { self.extended = None; }
        }
        Ok(())
    }

    pub fn resize(&mut self, num: u32, sectors: u64) -> Result<(), String> {
        let most = self.longest(num);
        let ss = self.ss;
        let e = self.entries.iter_mut().find(|e| e.num == num).ok_or("there is no such partition")?;
        if sectors == 0 { return Err(String::from("a partition cannot be empty")); }
        if sectors > most { return Err(format!("there is no more free space behind this partition: {} at the most", crate::util::human_size(most * ss))); }
        e.sectors = sectors;
        Ok(())
    }

    /// Write the table. The copy goes first: whenever the power fails, one of
    /// the two is whole.
    pub fn write(&self, fd: i32) -> Result<(), String> {
        self.sound()?;
        match self.kind { Kind::Gpt => self.write_gpt(fd), Kind::Mbr => self.write_mbr(fd) }?;
        crate::diskfmt::flush(fd)
    }

    fn write_gpt(&self, fd: i32) -> Result<(), String> {
        let (ss, last) = (self.ss, self.total - 1);
        let sectors = (self.slots as u64 * 128).div_ceil(ss);
        let mut e = vec![0u8; (sectors * ss) as usize];
        for p in &self.entries {
            if p.start < self.first.min(2 + sectors) || p.end() > self.last + 1 { return Err(format!("partition {} lies where the table has to be", p.num)); }
            let x = &mut e[(p.num as usize - 1) * 128..p.num as usize * 128];
            x[..16].copy_from_slice(&guid_parse(&p.ty));
            x[16..32].copy_from_slice(&p.id);
            x[32..40].copy_from_slice(&p.start.to_le_bytes());
            x[40..48].copy_from_slice(&(p.end() - 1).to_le_bytes());
            x[48..56].copy_from_slice(&p.attrs.to_le_bytes());
            for (k, u) in p.name.encode_utf16().take(36).enumerate() { x[56 + k * 2..58 + k * 2].copy_from_slice(&u.to_le_bytes()); }
        }
        let sum = crc32(&e[..self.slots * 128]);
        let head = |my: u64, other: u64, at: u64| {
            let mut h = vec![0u8; ss as usize];
            h[..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            for (o, v) in [(24, my), (32, other), (40, self.first), (48, self.last), (72, at)] { h[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
            h[56..72].copy_from_slice(&self.id);
            for (o, v) in [(80, self.slots as u32), (84, 128), (88, sum)] { h[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
            let c = crc32(&h[..92]);
            h[16..20].copy_from_slice(&c.to_le_bytes());
            h
        };
        pwrite(fd, (last - sectors) * ss, &e)?;
        pwrite(fd, last * ss, &head(last, 1, last - sectors))?;
        crate::diskfmt::flush(fd)?;
        pwrite(fd, 2 * ss, &e)?;
        pwrite(fd, ss, &head(1, last, 2))?;
        // the line in the MBR that keeps old programs away; one with real
        // partitions beside it was made on purpose
        let mut m = self.head.clone();
        if m[446..510].chunks(16).all(|x| x[4] == 0 || x[4] == 0xEE) {
            m[446..510].fill(0);
            let mut s = slot(false, 0xEE, 1, (self.total - 1).min(u32::MAX as u64) as u32);
            s[1..4].copy_from_slice(&[0, 2, 0]);
            s[5..8].fill(0xFF);
            m[446..462].copy_from_slice(&s);
        }
        m[510..512].copy_from_slice(&[0x55, 0xAA]);
        pwrite(fd, 0, &m)
    }

    fn write_mbr(&self, fd: i32) -> Result<(), String> {
        let ty = |e: &Entry| e.ty.strip_prefix("0x").and_then(|h| u8::from_str_radix(h, 16).ok()).filter(|t| *t != 0).ok_or_else(|| format!("{}: there is no such type of partition", e.ty));
        if let Some((_, _, base, _)) = self.extended {
            // every logical partition has a small table in front of it that
            // names it and the next one; the first is at the beginning
            let mut l: Vec<&Entry> = self.entries.iter().filter(|e| e.logical()).collect();
            l.sort_by_key(|e| e.start);
            let place = |e: &Entry| e.ebr as u32 - base as u32;
            let lone = l.first().is_none_or(|e| e.ebr != base);
            let write = |at: u64, own: Option<&Entry>, next: Option<&&Entry>| -> Result<(), String> {
                let mut s = pread(fd, at * self.ss, self.ss as usize)?;
                if le16(&s, 510) != 0xAA55 { s.fill(0); }
                s[446..510].fill(0);
                if let Some(e) = own { s[446..462].copy_from_slice(&slot(e.active, ty(e)?, (e.start - at) as u32, e.sectors as u32)); }
                if let Some(n) = next { s[462..478].copy_from_slice(&slot(false, 0x05, place(n), (n.end() - n.ebr) as u32)); }
                s[510..512].copy_from_slice(&[0x55, 0xAA]);
                pwrite(fd, at * self.ss, &s)
            };
            // from the last to the first: a chain is never longer than what is written
            for (i, e) in l.iter().enumerate().rev() { write(e.ebr, Some(e), l.get(i + 1))?; }
            if lone { write(base, None, l.first())?; }
            crate::diskfmt::flush(fd)?;
        }
        let mut m = self.head.clone();
        m[446..510].fill(0);
        for e in self.entries.iter().filter(|e| !e.logical()) {
            let at = 446 + (e.num as usize - 1) * 16;
            // (an entry that stays as it was keeps every byte, also the old way to count)
            let o = &self.head[at..at + 16];
            let same = o[4] == ty(e)? && le32(o, 8) as u64 == e.start && le32(o, 12) as u64 == e.sectors && (o[0] == 0x80) == e.active;
            let s = if same { o.to_vec() } else { slot(e.active, ty(e)?, e.start as u32, e.sectors as u32).to_vec() };
            m[at..at + 16].copy_from_slice(&s);
        }
        if let Some((i, t, a, n)) = self.extended { let at = 446 + i * 16; let s = if is_extended(self.head[at + 4]) { self.head[at..at + 16].to_vec() } else { slot(false, t, a as u32, n as u32).to_vec() }; m[at..at + 16].copy_from_slice(&s); }
        m[510..512].copy_from_slice(&[0x55, 0xAA]);
        pwrite(fd, 0, &m)
    }
}

/// The kernel reads the table again. EBUSY: a partition that is in use would
/// have changed.
pub fn reread(fd: i32) -> Result<(), String> {
    let e = sys::ioctl(fd, 0x125F, 0); // BLKRRPART
    if e == -16 { return Err(String::from("a partition of this disk that is in use would have changed")); }
    if e < 0 { return Err(format!("the kernel cannot read the new table: {}", sys::strerror(e))); }
    Ok(())
}
