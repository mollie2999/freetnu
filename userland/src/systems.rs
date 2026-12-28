//! The other systems of this computer, and the list of what its firmware
//! starts: an installer that leaves something beside the new system has to
//! know both.
use crate::disks::{self, Disk, Look, Part};
use crate::{diskfmt, fs, sys};
use alloc::{format, string::String, vec, vec::Vec};

/// Something that can be started from the menu of ours.
pub struct System {
    pub name: String,
    /// the EFI partition it starts from (its GUID), and the file on it
    pub part: String,
    pub path: String,
    pub disk: String,
}

const EFI: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const ARCH: &str = if cfg!(target_arch = "aarch64") { "aa64" } else { "x64" };
/// What starts a Linux, the best first.
const LOADERS: [&str; 5] = ["shim", "grub", "systemd-boot", "refind_", "limine_"];

/// A file whose name may be written in any way: FAT does not care.
fn any(at: &str, rel: &str) -> Option<String> {
    let mut p = String::from(at);
    for x in rel.split('/') { let e = fs::read_dir(&p).ok()?.into_iter().find(|e| e.name.eq_ignore_ascii_case(x))?; p = format!("{}/{}", p, e.name); }
    Some(p)
}

/// Look at a partition where it is, or mount it for as long as `f` runs.
fn with<T>(p: &Part, f: impl FnOnce(&str) -> T) -> Option<T> {
    if let Some(m) = p.mounts.first() { return Some(f(m)); }
    let _l = Look::at(&p.dev, true).ok()?;
    Some(f(disks::LOOK))
}

/// The system on a partition: its name, id and relatives. Windows has the id "windows".
pub fn on(p: &Part) -> Option<(String, String)> {
    if p.fs == "encrypted (BitLocker)" { return Some((String::from("Windows"), String::from("windows"))); }
    if !matches!(p.fs, "NTFS" | "ext4" | "ext3" | "btrfs" | "XFS") { return None; }
    with(p, |at| {
        if p.fs == "NTFS" { return any(at, "Windows/System32/ntoskrnl.exe").map(|_| (String::from("Windows"), String::from("windows"))); }
        ["", "/@", "/root"].iter().find_map(|r| {
            let t = ["etc/os-release", "usr/lib/os-release"].iter().find_map(|f| fs::read_to_string(&format!("{}{}/{}", at, r, f)).ok().filter(|t| !t.is_empty()))?;
            let g = |k: &str| String::from(t.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").trim_matches('"'));
            let n = g("NAME=");
            Some((if n.is_empty() { String::from("Linux") } else { n }, format!("{} {}", g("ID="), g("ID_LIKE="))))
        })
    })?
}

/// The name of the Linux whose loader is in the folder `dir`, of those that are there.
fn named(dir: &str, there: &[(String, String)]) -> String {
    let d = dir.to_ascii_lowercase();
    if let Some(x) = there.iter().find(|x| x.1.split_whitespace().any(|w| d == w || d.starts_with(&format!("{}-", w)) || d.starts_with(&format!("{}_", w)))) { return x.0.clone(); }
    if matches!(d.as_str(), "systemd" | "boot" | "limine" | "refind" | "grub" | "linux") { return if let [x] = there { x.0.clone() } else { String::from("Linux") }; }
    let mut c = dir.chars();
    c.next().map(|f| f.to_ascii_uppercase()).into_iter().chain(c).collect()
}

/// What can be started from an EFI partition that is mounted at `at`: (file, name).
fn loaders(at: &str, there: &[(String, String)]) -> Vec<(String, String)> {
    let mut v = Vec::new();
    let rel = |p: String| String::from(&p[at.len()..]);
    if let Some(p) = any(at, "EFI/Microsoft/Boot/bootmgfw.efi") { v.push((rel(p), String::from("Windows"))); }
    if let Some(e) = any(at, "EFI") {
        let mut dirs: Vec<String> = fs::read_dir(&e).unwrap_or_default().into_iter().filter(|d| !["boot", "microsoft", "tools"].iter().any(|x| d.name.eq_ignore_ascii_case(x))).map(|d| d.name).collect();
        dirs.sort();
        for d in dirs {
            let files = fs::read_dir(&format!("{}/{}", e, d)).unwrap_or_default();
            if d.eq_ignore_ascii_case("astraOS") { if let Some(p) = any(at, &format!("EFI/BOOT/BOOT{}.EFI", ARCH)) { v.push((rel(p), String::from("astraOS"))); } continue; }
            if let Some(f) = LOADERS.iter().find_map(|l| files.iter().find(|f| { let n = f.name.to_ascii_lowercase(); n.starts_with(l) && n.ends_with(".efi") && (n.contains(ARCH) || n[l.len()..] == *".efi") })) { v.push((format!("{}/{}/{}", &e[at.len()..], d, f.name), named(&d, there))); }
        }
    }
    // (whoever has no folder of their own has only the one file every firmware looks for)
    if v.is_empty() {
        if let Some(p) = any(at, &format!("EFI/BOOT/BOOT{}.EFI", ARCH)) {
            let own = any(at, "boot/freetnu").is_some();
            let name = if own { if any(at, "boot/limine/start.png").is_some() { "astraOS" } else { "FreeTNU" } } else { "" };
            if own { v.push((rel(p), String::from(name))); } else if !there.is_empty() { v.push((rel(p), named("boot", there))); }
        }
    }
    v
}

/// The other systems of this computer that start with UEFI. `skip`: a
/// partition is not looked at, because it is about to go.
pub fn others(all: &[Disk], skip: &dyn Fn(&Disk, &Part) -> bool) -> Vec<System> {
    let mut v: Vec<System> = Vec::new();
    for d in all {
        if d.is_live() { continue; }
        let there: Vec<(String, String)> = d.parts.iter().filter(|p| !skip(d, p)).filter_map(on).filter(|x| x.1 != "windows").collect();
        for p in d.parts.iter().filter(|p| p.ty.eq_ignore_ascii_case(EFI) && !skip(d, p)) {
            let Ok(Some(t)) = &d.table else { continue };
            let Some(id) = t.get(p.num).map(|e| e.uuid()) else { continue };
            for (path, name) in with(p, |at| loaders(at, &there)).unwrap_or_default() { v.push(System { name, part: id.clone(), path, disk: if d.model.is_empty() { d.dev.clone() } else { d.model.clone() } }); }
        }
    }
    // two of the same name: where they are says which is which
    let names: Vec<String> = v.iter().map(|x| x.name.clone()).collect();
    for x in v.iter_mut() { if names.iter().filter(|n| **n == x.name).count() > 1 || x.name == "FreeTNU" { x.name = format!("{} ({})", x.name, x.disk); } }
    v
}

// ------------------------------------------------- the list of the firmware

const VARS: &str = "/sys/firmware/efi/efivars";
const GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Was this computer started by UEFI (and not by an old BIOS)?
pub fn uefi() -> bool { fs::exists("/sys/firmware/efi") }

fn var(n: &str) -> Option<Vec<u8>> { fs::read(&format!("{}/{}-{}", VARS, n, GLOBAL)).ok().filter(|b| b.len() > 4).map(|b| b[4..].to_vec()) }
fn set(n: &str, b: &[u8]) -> Result<(), String> {
    // kept, for the firmware and for systems
    let mut v = 7u32.to_le_bytes().to_vec();
    v.extend(b);
    fs::write(&format!("{}/{}-{}", VARS, n, GLOBAL), &v).map_err(|e| format!("the firmware did not take {}: {}", n, sys::strerror(e)))
}
fn wide(s: &str) -> Vec<u8> { s.encode_utf16().chain([0]).flat_map(|c| c.to_le_bytes()).collect() }

/// An entry: the partition (number, first block, blocks, GUID) and the file on it.
fn entry(name: &str, num: u32, first: u64, blocks: u64, id: &[u8; 16], file: &str) -> Vec<u8> {
    let mut p = vec![4u8, 1, 42, 0];
    p.extend(num.to_le_bytes()); p.extend(first.to_le_bytes()); p.extend(blocks.to_le_bytes()); p.extend(id); p.extend([2, 2]);
    let f = wide(file);
    p.extend([4, 4]); p.extend((f.len() as u16 + 4).to_le_bytes()); p.extend(f);
    p.extend([0x7f, 0xff, 4, 0]);
    let mut v = 1u32.to_le_bytes().to_vec();
    v.extend((p.len() as u16).to_le_bytes()); v.extend(wide(name)); v.extend(p);
    v
}

/// The name of an entry, and the partition it is on.
fn what(b: &[u8]) -> (String, Option<[u8; 16]>) {
    let u: Vec<u16> = b.get(6..).unwrap_or(&[]).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    let mut i = 6 + (u.len() + 1) * 2;
    let mut part = None;
    while let Some(n) = b.get(i..i + 4) {
        let l = u16::from_le_bytes([n[2], n[3]]) as usize;
        if l < 4 || n[0] == 0x7f { break; }
        if n[0] == 4 && n[1] == 1 && l >= 42 { part = b.get(i + 24..i + 40).map(|g| g.try_into().unwrap()); }
        i += l;
    }
    (String::from_utf16_lossy(&u), part)
}

/// The firmware starts `name` first: `file` on the partition `num` of a disk
/// with sectors of `ss`. `here`: every partition of this computer; an entry of
/// the same name whose partition is gone is used again.
pub fn enter(name: &str, num: u32, start: u64, sectors: u64, id: &[u8; 16], file: &str, here: &[[u8; 16]]) -> Result<(), String> {
    let list = fs::read_dir(VARS).map_err(|e| format!("the firmware does not show its list: {}", sys::strerror(e)))?;
    let have: Vec<(u16, String, Option<[u8; 16]>)> = list.iter().filter_map(|f| {
        let k = f.name.strip_prefix("Boot")?.strip_suffix(GLOBAL)?.strip_suffix('-')?;
        let n = if k.len() == 4 { u16::from_str_radix(k, 16).ok()? } else { return None };
        let w = what(&var(&format!("Boot{}", k))?);
        Some((n, w.0, w.1))
    }).collect();
    let n = have.iter().find(|x| x.1 == name && (x.2.as_ref() == Some(id) || x.2.is_some_and(|p| !here.contains(&p)))).map(|x| x.0).unwrap_or_else(|| (0..=u16::MAX).find(|n| !have.iter().any(|x| x.0 == *n)).unwrap_or(0));
    let (key, v) = (format!("Boot{:04X}", n), entry(name, num, start, sectors, id, file));
    if var(&key).as_ref() != Some(&v) { set(&key, &v)?; }
    let was = var("BootOrder").unwrap_or_default();
    let mut o = n.to_le_bytes().to_vec();
    for c in was.chunks_exact(2).filter(|c| u16::from_le_bytes([c[0], c[1]]) != n) { o.extend(c); }
    if o != was { set("BootOrder", &o)?; }
    if var(&key).as_ref() != Some(&v) { return Err(String::from("the firmware did not keep the new entry")); }
    Ok(())
}

/// The GUIDs of all partitions.
pub fn ids(all: &[Disk]) -> Vec<[u8; 16]> { all.iter().filter_map(|d| d.table.as_ref().ok()?.as_ref()).flat_map(|t| t.entries.iter().map(|e| e.id)).collect() }

/// Has the first sector code that a BIOS would start?
pub fn bios_code(dev: &str) -> bool { fs::File::open(dev).ok().and_then(|f| diskfmt::pread(f.fd, 0, 512).ok()).is_some_and(|b| b[..440].iter().any(|c| *c != 0)) }
