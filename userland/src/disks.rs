//! Disks as a person sees them: what is on them, and what can be done with
//! it. Partitions are made, deleted, formatted and get another size here;
//! `tnudisk` and the installer are what one sees of it.
//!
//! Two rules hold for everything. What is mounted, or used in another way, is
//! not touched (only a mounted ext4 may get longer). And when a partition
//! changes its size, files are never outside of it: before it gets shorter the
//! file system does, and after it got longer the file system follows.
use crate::diskfmt::{self, FatNode};
use crate::parts::{self, Kind, Table};
use crate::{fs, process, sys, time, util};
use alloc::{format, string::String, string::ToString, vec, vec::Vec};

pub const MIB: u64 = 1 << 20;
pub const LOOK: &str = "/run/tnudisk";

/// What is at the start of a device, from its signature.
pub fn signature(fd: i32) -> &'static str {
    let at = |off: u64, n: usize| -> Vec<u8> {
        // whole sectors: some drives have 4096 byte ones
        let a = off & !4095;
        let len = ((off + n as u64 - a) as usize).div_ceil(4096) * 4096;
        diskfmt::pread(fd, a, len).map(|d| d[(off - a) as usize..(off - a) as usize + n].to_vec()).unwrap_or_default()
    };
    let is = |off: u64, sig: &[u8]| at(off, sig.len()) == sig;
    if is(3, b"NTFS    ") { return "NTFS"; }
    if is(3, b"EXFAT   ") { return "exFAT"; }
    if is(82, b"FAT32") { return "FAT32"; }
    if is(54, b"FAT1") { return "FAT"; }
    if is(0, b"LUKS\xba\xbe") { return "encrypted (LUKS)"; }
    if is(3, b"-FVE-FS-") { return "encrypted (BitLocker)"; }
    if is(0, b"XFSB") { return "XFS"; }
    if is(32, b"NXSB") { return "APFS"; }
    if is(512, b"LABELONE") { return "LVM"; }
    if is(4086, b"SWAPSPACE2") { return "swap"; }
    if is(0x10040, b"_BHRfS_M") { return "Btrfs"; }
    if is(0x8001, b"CD001") { return "ISO 9660"; }
    if is(0, b"FTNUROOT") { return "FreeTNU 0.2"; }
    let sb = at(1024, 100);
    if sb.len() == 100 && sb[56..58] == [0x53, 0xEF] { return if sb[96] & 0x40 != 0 { "ext4" } else if sb[92] & 4 != 0 { "ext3" } else { "ext2" }; }
    ""
}

/// What can be made: name, signature, program, package, type of partition.
/// Without a program: we do it ourselves.
pub struct Fs { pub id: &'static str, pub sig: &'static str, pub tool: &'static str, pub package: &'static str, pub ty: &'static str, pub about: &'static str }
pub const FILE_SYSTEMS: &[Fs] = &[
    Fs { id: "ext4", sig: "ext4", tool: "", package: "", ty: "linux", about: "for FreeTNU and Linux" },
    Fs { id: "fat32", sig: "FAT32", tool: "", package: "", ty: "fat", about: "every computer and camera reads it; files up to 4 GiB" },
    Fs { id: "exfat", sig: "exFAT", tool: "mkfs.exfat", package: "exfatprogs", ty: "windows", about: "Windows, macOS, Linux; for sticks and cards" },
    Fs { id: "ntfs", sig: "NTFS", tool: "mkfs.ntfs", package: "ntfs-3g-progs", ty: "windows", about: "for Windows" },
    Fs { id: "swap", sig: "swap", tool: "", package: "", ty: "swap", about: "memory for what does not fit into the RAM" },
];
pub fn file_system(id: &str) -> Result<&'static Fs, String> {
    let id = match id { "vfat" | "fat" => "fat32", x => x };
    FILE_SYSTEMS.iter().find(|f| f.id == id).ok_or_else(|| format!("{}: this file system cannot be made here (possible: {})", id, FILE_SYSTEMS.iter().map(|f| f.id).collect::<Vec<_>>().join(", ")))
}

pub struct Part {
    pub dev: String,
    pub num: u32,
    /// in bytes
    pub start: u64,
    pub bytes: u64,
    pub name: String,
    pub what: &'static str,
    pub ty: String,
    pub fs: &'static str,
    pub mounts: Vec<String>,
    /// why nobody may change it now, beside being mounted
    pub held: Option<String>,
}
pub struct Disk {
    pub dev: String,
    pub bytes: u64,
    pub ss: u64,
    pub model: String,
    pub kind: String,
    pub read_only: bool,
    /// None: there is no table; an error: it cannot be changed here
    pub table: Result<Option<Table>, String>,
    pub parts: Vec<Part>,
    /// a file system without a table, and where it is mounted
    pub whole: &'static str,
    pub mounts: Vec<String>,
}

struct Fd(i32);
impl Drop for Fd { fn drop(&mut self) { sys::close(self.0); } }
fn open(dev: &str, write: bool) -> Result<Fd, String> {
    let r = sys::open(dev, if write { sys::O_RDWR } else { sys::O_RDONLY } | sys::O_CLOEXEC, 0);
    if r < 0 { Err(format!("{}: {}", dev, sys::strerror(r))) } else { Ok(Fd(r as i32)) }
}

fn unescape(s: &str) -> String { s.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\") }
/// (device, place, type, options)
fn mounts() -> Vec<(String, String, String, String)> {
    let root = sys::persist_status().lines().find_map(|l| l.strip_prefix("device=").map(String::from)).unwrap_or_default();
    fs::read_to_string("/proc/mounts").unwrap_or_default().lines().filter_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        let [d, at, ty, o, ..] = w[..] else { return None };
        Some((if at == "/" && !root.is_empty() { root.clone() } else { unescape(d) }, unescape(at), String::from(ty), String::from(o)))
    }).collect()
}
/// Devices that are in use without being mounted, and by whom.
fn holders() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = fs::read_to_string("/proc/swaps").unwrap_or_default().lines().skip(1).filter_map(|l| l.split_whitespace().next()).map(|d| (String::from(d), String::from("it is used as swap (swapoff ends that)"))).collect();
    for l in sys::block_devices().lines() {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() < 4 || f[3] != "dm" { continue; }
        let title = fs::read_to_string(&format!("/sys/block/{}/dm/name", f[0])).unwrap_or_default();
        for d in fs::block_below(f[0]) { v.push((format!("/dev/{}", d), format!("/dev/mapper/{} is open on it", title.trim()))); }
    }
    v
}

pub fn part_dev(disk: &str, num: u32) -> String { if disk.ends_with(|c: char| c.is_ascii_digit()) { format!("{}p{}", disk, num) } else { format!("{}{}", disk, num) } }

/// Every disk that can have partitions.
pub fn all() -> Vec<Disk> {
    let (m, h) = (mounts(), holders());
    let at = |dev: &str| m.iter().filter(|x| x.0 == dev).map(|x| x.1.clone()).collect::<Vec<_>>();
    let mut v = Vec::new();
    for l in sys::block_devices().lines() {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() < 5 || matches!(f[3], "part" | "dm" | "CD") { continue; }
        let (dev, bytes, ss) = (format!("/dev/{}", f[0]), f[1].parse::<u64>().unwrap_or(0), f[2].parse::<u64>().unwrap_or(512).max(512));
        if bytes == 0 { continue; }
        let mut d = Disk { bytes, ss, model: String::from(f[4].trim()), kind: String::from(f[3]), read_only: false, table: Ok(None), parts: Vec::new(), whole: "", mounts: at(&dev), dev };
        match open(&d.dev, false) {
            Err(e) => d.table = Err(e),
            Ok(fd) => {
                let mut ro = 0i32;
                d.read_only = sys::ioctl(fd.0, 0x125E, &mut ro as *mut i32 as u64) >= 0 && ro != 0; // BLKROGET
                d.table = Table::read(fd.0, ss, bytes / ss);
                if !matches!(d.table, Ok(Some(_))) { d.whole = signature(fd.0); }
            }
        }
        if let Ok(Some(t)) = &d.table {
            for e in &t.entries {
                let p = part_dev(&d.dev, e.num);
                let sig = open(&p, false).map_or("", |f| signature(f.0));
                d.parts.push(Part { num: e.num, start: e.start * ss, bytes: e.sectors * ss, name: e.name.clone(), what: e.type_name(), ty: e.ty.clone(), fs: sig, mounts: at(&p), held: h.iter().find(|x| x.0 == p).map(|x| x.1.clone()), dev: p });
            }
            d.parts.sort_by_key(|p| p.start);
        }
        v.push(d);
    }
    v
}

pub fn find(dev: &str) -> Result<Disk, String> { all().into_iter().find(|d| d.dev == dev).ok_or_else(|| format!("{}: there is no such disk (see: tnudisk list)", dev)) }
/// The disk and the partition of a device, or of the place where it is mounted.
pub fn find_part(name: &str) -> Result<(Disk, usize), String> {
    for d in all() { if let Some(i) = d.parts.iter().position(|p| p.dev == name || p.mounts.iter().any(|m| m == name)) { return Ok((d, i)); } }
    Err(format!("{}: there is no such partition (see: tnudisk list)", name))
}

impl Disk {
    fn table(&self) -> Result<Table, String> {
        if self.read_only { return Err(format!("{} is write protected", self.dev)); }
        match &self.table { Ok(Some(t)) => Ok(t.clone()), Ok(None) => Err(format!("{} has no partition table yet (tnudisk table {} gpt makes one, and erases the disk)", self.dev, self.dev)), Err(e) => Err(format!("{}: {}", self.dev, e)) }
    }
    /// Why nobody may erase it now.
    pub fn busy(&self) -> Option<String> {
        if let Some(m) = self.mounts.first() { return Some(format!("{} is mounted on {}", self.dev, m)); }
        self.parts.iter().find_map(|p| p.busy())
    }
    /// The live medium is in it.
    pub fn is_live(&self) -> bool { self.whole == "ISO 9660" || fs::exists(crate::setup::LIVE) && open(&self.dev, false).is_ok_and(|f| diskfmt::pread(f.0, 32768, 4096).is_ok_and(|s| &s[1..6] == b"CD001" && s[40..72].starts_with(b"FREETNU_LIVE"))) }
}
impl Part {
    pub fn busy(&self) -> Option<String> {
        if let Some(m) = self.mounts.first() { return Some(format!("{} is mounted on {}", self.dev, m)); }
        self.held.as_ref().map(|h| format!("{} is in use: {}", self.dev, h))
    }
    fn idle(&self) -> Result<(), String> { self.busy().map_or(Ok(()), Err) }
}

/// Write the changed table and wait until the kernel has it.
fn store(d: &Disk, t: &Table) -> Result<(), String> {
    let fd = open(&d.dev, true)?;
    t.write(fd.0)?;
    parts::reread(fd.0)
}

/// A new, empty table: the end of everything on the disk.
pub fn new_table(d: &Disk, kind: Kind) -> Result<(), String> {
    if d.read_only { return Err(format!("{} is write protected", d.dev)); }
    if let Some(b) = d.busy() { return Err(b); }
    if d.is_live() { return Err(String::from("the live system is running from this disk")); }
    let t = Table::new(kind, d.ss, d.bytes / d.ss)?;
    let fd = open(&d.dev, true)?;
    // what was there: a table of the other kind, a file system without one
    let edge = MIB.min(d.bytes / 4) / 4096 * 4096;
    diskfmt::pwrite(fd.0, 0, &vec![0u8; edge as usize])?;
    diskfmt::pwrite(fd.0, (d.bytes - edge) / 4096 * 4096, &vec![0u8; edge as usize])?;
    t.write(fd.0)?;
    parts::reread(fd.0)
}

/// A new partition; `at` and `bytes` None: where there is most room, all of it.
pub fn create(d: &Disk, at: Option<u64>, bytes: Option<u64>, ty: &str, name: &str) -> Result<String, String> {
    let mut t = d.table()?;
    let n = t.add(at.map(|a| a / d.ss), bytes.map_or(0, |b| (b / d.ss).max(1)), ty, name)?;
    // logical partitions behind it get another number: nobody may be using them
    if let Some(p) = d.parts.iter().find(|p| p.num >= n && t.kind == Kind::Mbr && p.num > 4 && p.busy().is_some()) { return Err(format!("{}; it would get another number", p.busy().unwrap())); }
    store(d, &t)?;
    let dev = part_dev(&d.dev, n);
    // what a file system left there long ago must not come back
    let fd = open(&dev, true)?;
    let e = t.get(n).unwrap();
    wipe(fd.0, e.sectors * d.ss)?;
    diskfmt::flush(fd.0)?;
    Ok(dev)
}

fn wipe(fd: i32, bytes: u64) -> Result<(), String> {
    let n = (128 << 10).min(bytes) / 4096 * 4096;
    diskfmt::pwrite(fd, 0, &vec![0u8; n as usize])?;
    diskfmt::pwrite(fd, (bytes - n) / 4096 * 4096, &vec![0u8; n as usize])
}

pub fn delete(d: &Disk, p: &Part) -> Result<(), String> {
    p.idle()?;
    let mut t = d.table()?;
    if let Some(b) = d.parts.iter().filter(|x| t.kind == Kind::Mbr && p.num > 4 && x.num > p.num).find_map(|x| x.busy()) { return Err(format!("{}; it would get another number", b)); }
    t.remove(p.num)?;
    store(d, &t)
}

pub fn set_type(d: &Disk, p: &Part, ty: &str) -> Result<(), String> { let mut t = d.table()?; t.set_type(p.num, ty)?; store(d, &t) }

/// An empty file system on a partition or on a whole disk without a table.
pub fn format(dev: &str, f: &Fs, label: &str) -> Result<(), String> {
    let (d, i) = match find_part(dev) { Ok((d, i)) => { d.parts[i].idle()?; (d, Some(i)) } Err(e) => { let d = find(dev).map_err(|_| e)?; if d.is_live() { return Err(String::from("the live system is running from this disk")); } if let Some(b) = d.busy() { return Err(b); } (d, None) } };
    if d.read_only { return Err(format!("{} is write protected", d.dev)); }
    let (bytes, start) = i.map_or((d.bytes, 0), |i| (d.parts[i].bytes, d.parts[i].start));
    if !f.tool.is_empty() && process::find_in_path(f.tool).is_none() { return Err(format!("{} is made with the package {} (tpkg install {})", f.id, f.package, f.package)); }
    let label: String = label.chars().filter(|c| !c.is_control()).collect();
    { let fd = open(dev, true)?; wipe(fd.0, bytes)?; diskfmt::flush(fd.0)?; }
    let run = |a: &[&str]| -> Result<(), String> { let (c, out) = process::output_all(a); if c == 0 { Ok(()) } else { Err(format!("{}: {}", a[0], last_line(&out))) } };
    match f.id {
        "ext4" if process::find_in_path("mkfs.ext4").is_some() => {
            let mut l = String::new();
            for c in label.chars() { if l.len() + c.len_utf8() > 16 { break; } l.push(c); }
            run(&["mkfs.ext4", "-q", "-F", "-L", &l, dev])?;
        }
        "ext4" => {
            let fd = open(dev, true)?;
            let mut l = [0u8; 16];
            let mut n = 0;
            for c in label.chars() { if n + c.len_utf8() > 16 { break; } n += c.encode_utf8(&mut l[n..]).len(); }
            let e = sys::ioctl(fd.0, 0x4010_4601, l.as_ptr() as u64);
            if e == -28 { return Err(String::from("ext4 needs 64 MiB at least")); }
            if e < 0 { return Err(format!("the file system could not be made: {} (see: dmesg)", sys::strerror(e))); }
        }
        "fat32" => {
            let fd = open(dev, true)?;
            let l: String = label.chars().filter(|c| c.is_ascii_alphanumeric() || " _-".contains(*c)).take(11).collect();
            diskfmt::write_fat32(fd.0, 0, start / d.ss, bytes / d.ss, d.ss, if l.is_empty() { "NO NAME" } else { &l }, FatNode::dir(), time::now())?;
        }
        "exfat" => run(&["mkfs.exfat", "-L", &label.chars().take(11).collect::<String>(), dev])?,
        "ntfs" => {
            // (Windows starts from it only if it says where it begins)
            let (l, at) = (label.chars().take(32).collect::<String>(), format!("{}", start / d.ss));
            let mut a = vec!["mkfs.ntfs", "-Q", "-F", "-L", &l];
            if start > 0 && start / d.ss < u32::MAX as u64 { a.extend(["-p", &at, "-H", "255", "-S", "63"]); }
            a.push(dev);
            run(&a)?
        }
        "swap" => run(&["mkswap", "-f", "-L", &label.chars().take(15).collect::<String>(), dev])?,
        _ => return Err(format!("{}: this file system cannot be made here", f.id)),
    }
    // the type says what is on it; an EFI partition stays one
    if let Some(i) = i {
        let mut t = d.table()?;
        let p = &d.parts[i];
        let ty = t.type_of(f.ty)?;
        if p.ty != ty && !(f.id == "fat32" && p.what.starts_with("EFI")) && !(f.id == "ext4" && matches!(p.what, "Linux home" | "FreeTNU root")) { t.set_type(p.num, &ty)?; store(&d, &t)?; }
    }
    Ok(())
}
fn last_line(s: &str) -> String { s.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("it failed without a word").to_string() }

/// Something that is mounted only as long as we look at it.
pub struct Look;
impl Look {
    pub fn at(dev: &str, ro: bool) -> Result<Look, String> {
        fs::mkdir_p(LOOK, 0o700).map_err(|e| format!("{}: {}", LOOK, sys::strerror(e)))?;
        let e = sys::mount_data(dev, LOOK, "", if ro { sys::MS_RDONLY } else { 0 }, if ro { "ro" } else { "" });
        if e < 0 { return Err(format!("{} cannot be mounted: {}", dev, sys::strerror(e))); }
        Ok(Look)
    }
}
impl Drop for Look { fn drop(&mut self) { sys::umount(LOOK); sys::rmdir(LOOK); } }

/// Used and total bytes of a mounted file system.
pub fn used(at: &str) -> Option<(u64, u64)> { sys::statfs(at).ok().map(|(bs, blocks, free)| ((blocks.saturating_sub(free)) * bs, blocks * bs)) }

const EXT: [&str; 3] = ["ext2", "ext3", "ext4"];
fn tool(t: &str, package: &str) -> Result<(), String> { if process::find_in_path(t).is_some() { Ok(()) } else { Err(format!("this needs {} from the package {} (tpkg install {})", t, package, package)) } }

/// How short the partition can get with everything on it, in bytes, with
/// some room to go on working. Nothing is changed.
pub fn least(p: &Part) -> Result<u64, String> {
    p.idle()?;
    let air = |n: u64| (n + (n / 10).max(64 * MIB)).next_multiple_of(MIB).min(p.bytes);
    if EXT.contains(&p.fs) {
        tool("resize2fs", "e2fsprogs-extra")?;
        let (c, out) = process::output_all(&["resize2fs", "-P", &p.dev]);
        let n: u64 = out.lines().find_map(|l| l.strip_prefix("Estimated minimum size of the filesystem:")).and_then(|n| n.trim().parse().ok()).ok_or_else(|| format!("resize2fs: {} ({})", last_line(&out), c))?;
        let fd = open(&p.dev, false)?;
        let sb = diskfmt::pread(fd.0, 0, 4096)?;
        return Ok(air(n * (1024u64 << u32::from_le_bytes(sb[1048..1052].try_into().unwrap()).min(6))));
    }
    match p.fs {
        "NTFS" => {
            tool("ntfsresize", "ntfs-3g-progs")?;
            // the kernel sees whether Windows only sleeps, or did not end well
            { let _l = Look::at(&p.dev, false)?; if mounts().iter().any(|m| m.1 == LOOK && m.3.split(',').any(|o| o == "ro")) { return Err(String::from("Windows is not completely shut down, or has yet to check this partition (it does that after every change of the size). Start Windows, hold the Shift key while you click \"Shut down\", then try again")); } }
            let (_, out) = process::output_all(&["ntfsresize", "-i", "-f", "-P", &p.dev]);
            let n = out.lines().find_map(|l| l.split("resize at ").nth(1)?.split(' ').next()?.parse::<u64>().ok()).ok_or_else(|| format!("ntfsresize: {}", last_line(&out)))?;
            Ok((n + (n / 20).max(1 << 30)).next_multiple_of(MIB).min(p.bytes))
        }
        "" => Ok(MIB),
        "encrypted (BitLocker)" => Err(String::from("BitLocker protects this partition. Make room in Windows, with \"Shrink Volume\" in Disk Management")),
        x => Err(format!("a partition with {} cannot get shorter here", x)),
    }
}

/// The longest it can get, in bytes.
pub fn most(d: &Disk, p: &Part) -> u64 { d.table().map_or(p.bytes, |t| t.longest(p.num) * d.ss) }

/// The partition gets `to` bytes, with what is on it.
pub fn resize(d: &Disk, p: &Part, to: u64, say: &dyn Fn(&str)) -> Result<(), String> {
    let to = to / MIB * MIB;
    if to == 0 { return Err(String::from("a partition cannot be empty")); }
    let mut t = d.table()?;
    let ext = EXT.contains(&p.fs);
    if to < p.bytes {
        let min = least(p)?;
        if to < min { return Err(format!("what is on {} needs {} at least", p.dev, util::human_size(min))); }
        let run = |a: &[&str], good: &[i32]| -> Result<(), String> { let (c, out) = process::output_all(a); if c == 0 || good.contains(&c) { Ok(()) } else { Err(format!("{}: {}", a[0], last_line(&out))) } };
        // ("already that small": the partition is longer than what is on it)
        if ext {
            tool("e2fsck", "e2fsprogs")?;
            say("Checking the file system");
            run(&["e2fsck", "-f", "-p", &p.dev], &[1])?;
            say("Moving files, this can take a while");
            if on_it(p)? > to { run(&["resize2fs", &p.dev, &format!("{}K", to / 1024)], &[])?; }
        } else if p.fs == "NTFS" {
            let s = format!("{}", to);
            say("Trying it out");
            run(&["ntfsresize", "-n", "-ff", "-P", "-s", &s, &p.dev], &[])?;
            say("Moving files, this can take a while");
            run(&["ntfsresize", "-ff", "-P", "-s", &s, &p.dev], &[])?;
        }
        sys::sync();
        if ext && on_it(p)? > to { return Err(String::from("the file system did not get shorter; nothing else was changed")); }
        say("Writing the partition table");
        t.resize(p.num, to / d.ss)?;
        return store(d, &t);
    }
    // it gets longer, or the file system alone fills the partition
    if !ext && !matches!(p.fs, "NTFS" | "" | "encrypted (LUKS)") { return Err(format!("a partition with {} cannot get longer here", p.fs)); }
    if !ext { if p.fs != "encrypted (LUKS)" { p.idle()?; } if p.fs == "NTFS" { least(p)?; } }
    if to > p.bytes {
        say("Writing the partition table");
        t.resize(p.num, to / d.ss)?;
        store(d, &t)?;
    }
    if ext { say("Adding the space to the file system"); return fill(&p.dev, p.mounts.first().map(|m| m.as_str())); }
    if p.fs == "NTFS" {
        say("Adding the space to the file system");
        let (c, out) = process::output_all(&["ntfsresize", "-ff", "-P", &p.dev]);
        if c != 0 { return Err(format!("the partition is longer, but NTFS does not use it yet: {}", last_line(&out))); }
    }
    Ok(())
}

/// How many bytes of the partition the ext file system uses.
fn on_it(p: &Part) -> Result<u64, String> {
    let sb = diskfmt::pread(open(&p.dev, false)?.0, 0, 4096)?;
    let w = |o: usize| u32::from_le_bytes(sb[1024 + o..1028 + o].try_into().unwrap()) as u64;
    Ok((w(4) | if w(96) & 0x80 != 0 { w(0x150) << 32 } else { 0 }) * (1024u64 << w(24).min(6)))
}

/// An ext file system takes all of its device, while it is in use.
pub fn fill(dev: &str, at: Option<&str>) -> Result<(), String> {
    let look = if at.is_none() { Some(Look::at(dev, false)?) } else { None };
    let at = at.unwrap_or(LOOK);
    let fd = open(at, false)?;
    let bs = sys::statfs(at).map_err(|e| format!("{}: {}", at, sys::strerror(e)))?.0.max(1024);
    let bytes = { let f = open(dev, false)?; let mut n = 0u64; if sys::ioctl(f.0, 0x8008_1272, &mut n as *mut u64 as u64) < 0 { return Err(format!("{}: its size is not known", dev)); } n };
    let blocks = bytes / bs;
    let e = sys::ioctl(fd.0, 0x4008_6610, &blocks as *const u64 as u64);
    drop(fd);
    drop(look);
    if e < 0 { return Err(format!("the partition is longer, but the file system does not use it yet: {} (see: dmesg)", sys::strerror(e))); }
    Ok(())
}

/// "20G", "512M", "1.5T", "300" (MiB), "100%".
pub fn size(s: &str, all: u64) -> Result<u64, String> {
    let bad = || format!("{}: not a size (20G, 512M, 50%)", s);
    let t = s.trim().to_ascii_uppercase();
    let t = t.trim_end_matches("IB").trim_end_matches('B');
    let (n, unit) = match t.chars().last() { Some('%') => (&t[..t.len() - 1], 0), Some('K') => (&t[..t.len() - 1], 1 << 10), Some('M') => (&t[..t.len() - 1], MIB), Some('G') => (&t[..t.len() - 1], 1 << 30), Some('T') => (&t[..t.len() - 1], 1 << 40), Some(c) if c.is_ascii_digit() => (t, MIB), _ => return Err(bad()) };
    let (whole, part) = n.trim().split_once(['.', ',']).unwrap_or((n.trim(), ""));
    if whole.is_empty() || part.len() > 3 || !whole.bytes().chain(part.bytes()).all(|c| c.is_ascii_digit()) { return Err(bad()); }
    let milli = whole.parse::<u64>().ok().and_then(|w| w.checked_mul(1000)).ok_or_else(bad)? + format!("{:0<3}", part).parse::<u64>().map_err(|_| bad())?;
    let v = if unit == 0 { if milli > 100_000 { return Err(bad()); } (all as u128 * milli as u128 / 100_000) as u64 } else { u64::try_from(unit as u128 * milli as u128 / 1000).map_err(|_| bad())? };
    if v < MIB { return Err(format!("{}: at least 1 MiB", s)); }
    Ok(v)
}
