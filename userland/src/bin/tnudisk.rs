//! tnudisk — partitions: make, delete, format, and change their size with
//! what is on them. With words for scripts, without any with menus.
//! The work itself: tnu::disks.  Exit status: 0 ok, 1 failure, 2 usage.
#![no_std]
#![no_main]
use tnu::disks::{self, Disk, Part, FILE_SYSTEMS, MIB};
use tnu::parts::Kind;
use tnu::prelude::*;
use tnu::tui::Tui;
use tnu::{sys, util};

tnu::entry!(main);

const USAGE: &str = "Usage: tnudisk                                   menus
       tnudisk list [DISK] [--tsv]               disks, partitions and free space
       tnudisk create DISK [SIZE] [--fs FS] [--name NAME] [--type TYPE] [--at START]
       tnudisk format PARTITION FS [--name NAME]
       tnudisk resize PARTITION SIZE|max|min     what is on it stays
       tnudisk delete PARTITION
       tnudisk type PARTITION TYPE
       tnudisk table DISK gpt|mbr                a new, empty table: erases the disk

  SIZE       20G, 512M, 50% (of the disk); without: all of the free space
  FS         ext4, fat32, exfat, ntfs, swap
  TYPE       linux, efi, windows, swap, ... or the number itself
  PARTITION  /dev/sda2, or the place where it is mounted
  -y, --yes  do not ask
  --tsv      for other programs: one line each, separated by tabs
";

fn usage(e: &str) -> i32 { eprintln!("tnudisk: {}\n\n{}", e, USAGE.trim_end()); 2 }

fn main() -> i32 {
    let mut rest: Vec<String> = Vec::new();
    let (mut fs, mut name, mut ty, mut at, mut yes, mut tsv) = (None, String::new(), None, None, false, false);
    let mut it = tnu::env::args().into_iter().skip(1);
    while let Some(a) = it.next() {
        let (k, v) = match a.split_once('=') { Some((k, v)) if k.starts_with("--") => (String::from(k), Some(String::from(v))), _ => (a.clone(), None) };
        match k.as_str() {
            "-h" | "--help" => { print!("{}", USAGE); return 0; }
            "-y" | "--yes" => yes = true,
            "--tsv" => tsv = true,
            "--fs" | "--name" | "--type" | "--at" => {
                let Some(v) = v.or_else(|| it.next()) else { return usage(&format!("{} needs a value", k)) };
                match k.as_str() { "--fs" => fs = Some(v), "--name" => name = v, "--type" => ty = Some(v), _ => at = Some(v) }
            }
            x if x.starts_with('-') => return usage(&format!("unknown option '{}'", x)),
            _ => rest.push(a),
        }
    }
    if sys::geteuid() != 0 { eprintln!("tnudisk: must be run as root (try: sudo tnudisk)"); return 1; }
    let r: Vec<&str> = rest.iter().map(|s| s.as_str()).collect();
    let res = match r[..] {
        [] => { if !tnu::io::is_tty(0) || !tnu::io::is_tty(1) { return usage("the menus need a terminal"); } return Ui { t: Tui::new("Disks and partitions") }.run(); }
        ["list"] => list(None, tsv),
        ["list", d] => list(Some(d), tsv),
        ["create", d] | ["create", d, _] => create(d, r.get(2).copied(), fs.as_deref(), &name, ty.as_deref(), at.as_deref()),
        ["format", p, f] => disks::file_system(f).and_then(|f| ask(yes, &format!("Everything on {} will be lost.", p)).and_then(|_| disks::format(&device(p), f, &name))).map(|_| println!("{} is an empty {} now", p, f)),
        ["resize", p, s] => resize(p, s, yes),
        ["delete", p] => disks::find_part(p).and_then(|(d, i)| { ask(yes, &format!("{} ({}) and everything on it will be lost.", d.parts[i].dev, describe(&d.parts[i])))?; disks::delete(&d, &d.parts[i])?; println!("{} is free space now", d.parts[i].dev); Ok(()) }),
        ["type", p, t] => disks::find_part(p).and_then(|(d, i)| disks::set_type(&d, &d.parts[i], t)),
        ["table", d, k] => { let k = match k { "gpt" => Kind::Gpt, "mbr" | "msdos" => Kind::Mbr, _ => return usage("the table is gpt or mbr") }; disks::find(d).and_then(|x| { ask(yes, &format!("Everything on {} ({} {}) will be lost.", d, util::human_size(x.bytes), x.model))?; disks::new_table(&x, k)?; println!("{} has an empty table now", d); Ok(()) }) }
        _ => return usage("these words are not known"),
    };
    match res { Ok(()) => 0, Err(e) => { eprintln!("tnudisk: {}", e); 1 } }
}

fn ask(yes: bool, what: &str) -> Result<(), String> {
    if yes { return Ok(()); }
    if !tnu::io::is_tty(0) { return Err(format!("{} (say --yes if you mean it)", what)); }
    print!("{} Go on? [y/N] ", what);
    tnu::io::flush();
    let mut b = [0u8; 64];
    let n = sys::read(0, &mut b).max(0) as usize;
    if matches!(b[..n].first(), Some(b'y' | b'Y')) { Ok(()) } else { Err(String::from("nothing was changed")) }
}
/// A partition is also named by the place where it is mounted.
fn device(p: &str) -> String { disks::find_part(p).map_or_else(|_| String::from(p), |(d, i)| d.parts[i].dev.clone()) }

fn describe(p: &Part) -> String {
    let mut s = util::human_size(p.bytes);
    for x in [if p.fs.is_empty() { p.what } else { p.fs }, p.name.as_str()] { if !x.is_empty() { s.push_str(", "); s.push_str(x); } }
    s
}

/// Partitions and free space in the order they have on the disk: (start, Err(length, logical) | Ok(index)).
fn rows(d: &Disk) -> Vec<(u64, Result<usize, u64>)> {
    let mut v: Vec<(u64, Result<usize, u64>)> = d.parts.iter().enumerate().map(|(i, p)| (p.start, Ok(i))).collect();
    if let Ok(Some(t)) = &d.table { v.extend(t.free().into_iter().map(|(a, n, _)| (a * d.ss, Err(n * d.ss)))); }
    v.sort_by_key(|x| x.0);
    v
}

fn list(only: Option<&str>, tsv: bool) -> Result<(), String> {
    let all = disks::all();
    if let Some(o) = only { if !all.iter().any(|d| d.dev == o) { return Err(format!("{}: there is no such disk", o)); } }
    let clean = |s: &str| s.chars().map(|c| if c == '\t' || c.is_control() { ' ' } else { c }).collect::<String>();
    for d in all.iter().filter(|d| only.is_none_or(|o| d.dev == o)) {
        let table = match &d.table { Ok(Some(t)) => if t.kind == Kind::Gpt { "gpt" } else { "mbr" }, Ok(None) => "none", Err(_) => "damaged" };
        if tsv { println!("disk\t{}\t{}\t{}\t{}\t{}\t{}\t{}", d.dev, d.bytes, table, d.kind, clean(&d.model), d.whole, d.mounts.join(",")); }
        else {
            println!("{}  {}  {}  {}{}", d.dev, util::human_size(d.bytes), d.kind, d.model, match &d.table { Ok(Some(t)) => format!("  ({})", if t.kind == Kind::Gpt { "GPT" } else { "MBR" }), Ok(None) => format!("  (no partition table{})", if d.whole.is_empty() { String::new() } else { format!(": {}", d.whole) }), Err(e) => format!("  ({})", e) });
        }
        for (start, r) in rows(d) {
            match r {
                Ok(i) => {
                    let p = &d.parts[i];
                    if tsv { println!("part\t{}\t{}\t{}\t{}\t{}\t{}\t{}", p.dev, start, p.bytes, p.ty, p.fs, clean(&p.name), p.mounts.join(",")); continue; }
                    let use_ = p.mounts.first().map(|m| match disks::used(m) { Some((u, t)) if t > 0 => format!("on {}, {} used", m, util::human_size(u)), _ => format!("on {}", m) }).or_else(|| p.held.clone()).unwrap_or_default();
                    println!("  {:<16} {:>6}  {:<10} {:<22} {:<18} {}", p.dev, util::human_size(p.bytes), p.fs, p.what, p.name, use_);
                }
                Err(n) => if tsv { println!("free\t{}\t{}\t{}", d.dev, start, n) } else { println!("  {:<16} {:>6}", "free space", util::human_size(n)) },
            }
        }
    }
    Ok(())
}

fn create(dev: &str, size: Option<&str>, fs: Option<&str>, name: &str, ty: Option<&str>, at: Option<&str>) -> Result<(), String> {
    let f = fs.map(disks::file_system).transpose()?;
    let d = disks::find(dev)?;
    let bytes = match size { None | Some("max") => None, Some(s) => Some(disks::size(s, d.bytes)?) };
    let at = at.map(|a| disks::size(a, d.bytes)).transpose()?;
    let new = disks::create(&d, at, bytes, ty.or(f.map(|f| f.ty)).unwrap_or("linux"), name)?;
    println!("{}", new);
    if let Some(f) = f { disks::format(&new, f, name).map_err(|e| format!("{} was made, but has no file system: {}", new, e))?; }
    Ok(())
}

fn resize(what: &str, size: &str, yes: bool) -> Result<(), String> {
    // an open encrypted volume: its file system takes what is there
    if let Some(m) = what.strip_prefix("/dev/mapper/") {
        if size != "max" { return Err(format!("{}: only its file system can grow (max)", m)); }
        let at = tnu::fs::read_to_string("/proc/mounts").unwrap_or_default().lines().find_map(|l| { let mut w = l.split_whitespace(); (w.next() == Some(what)).then(|| w.next().map(String::from)).flatten() });
        return disks::fill(what, at.as_deref());
    }
    let (d, i) = disks::find_part(what)?;
    let p = &d.parts[i];
    let to = match size { "max" => disks::most(&d, p), "min" => disks::least(p)?, s => disks::size(s, d.bytes)? };
    if to < p.bytes { ask(yes, &format!("{} gets {} instead of {}. A copy of important files is a good idea first; do not switch the computer off.", p.dev, util::human_size(to), util::human_size(p.bytes)))?; }
    disks::resize(&d, p, to, &|s| println!("{}...", s))?;
    let (d, i) = disks::find_part(&p.dev)?;
    println!("{}: {}", d.parts[i].dev, util::human_size(d.parts[i].bytes));
    if d.parts[i].fs == "encrypted (LUKS)" && to > p.bytes { println!("The encrypted volume uses it after the next start; then: tnudisk resize /dev/mapper/NAME max"); }
    Ok(())
}

// ------------------------------------------------------------------ menus

struct Ui { t: Tui }
const FOOT: &str = "Up/Down move  Enter select  Esc back  Ctrl-C quit";

impl Ui {
    fn run(mut self) -> i32 {
        let mut cur = 0;
        loop {
            self.t.background("Looking for disks...");
            let ds: Vec<Disk> = disks::all();
            let mut items: Vec<(String, String)> = ds.iter().map(|d| (d.dev.clone(), format!("{} {} {}", util::human_size(d.bytes), d.kind, d.model))).collect();
            items.push((String::from("Look again"), String::from("after a disk was connected")));
            self.t.background(FOOT);
            let Some(i) = self.t.menu("Disks", if ds.is_empty() { "No disk was found." } else { "Nothing is changed without a question." }, &items, cur.min(items.len() - 1)) else { break };
            cur = i;
            if let Some(d) = ds.get(i) { self.disk(&d.dev.clone()); }
            if self.t.cancel { break; }
        }
        self.t.end();
        0
    }

    fn msg(&mut self, title: &str, text: &str, b: &[&str]) -> Option<usize> { self.t.background(FOOT); let r = self.t.choose(title, text, b); self.t.background(FOOT); r }
    /// Do it, and say when it did not work.
    fn work(&mut self, title: &str, f: impl FnOnce(&dyn Fn(&str)) -> Result<(), String>) {
        self.t.background("Please wait. Do not switch the computer off.");
        let t = &self.t;
        let r = f(&|s| { t.progress(title, s, 50, &[]); tnu::io::flush(); });
        if let Err(e) = r { let mut e = e; if let Some(c) = e.get(..1) { let u = c.to_ascii_uppercase(); e.replace_range(..1, &u); } self.msg(title, &format!("{}.", e.trim_end_matches('.')), &["OK"]); }
    }

    fn disk(&mut self, dev: &str) {
        let mut cur = 0;
        while !self.t.cancel {
            let d = match disks::find(dev) { Ok(d) => d, Err(e) => { self.msg("Disk", &e, &["OK"]); return; } };
            let r = rows(&d);
            let mut items: Vec<(String, String)> = r.iter().map(|(_, r)| match r {
                Ok(i) => { let p = &d.parts[*i]; (p.dev.clone(), format!("{:>6} {:<8} {}{}", util::human_size(p.bytes), p.fs, if p.name.is_empty() { p.what } else { &p.name }, p.mounts.first().map(|m| format!("  on {}", m)).unwrap_or_default())) }
                Err(n) => (String::from("free space"), format!("{:>6}", util::human_size(*n))),
            }).collect();
            items.push((String::from("New table"), String::from("erases the whole disk")));
            let text = match &d.table { Ok(Some(t)) => format!("{}  {}  {}\nPartition table: {}", d.dev, util::human_size(d.bytes), d.model, if t.kind == Kind::Gpt { "GPT" } else { "MBR" }), Ok(None) => format!("{}  {}  {}\nThere is no partition table{}.", d.dev, util::human_size(d.bytes), d.model, if d.whole.is_empty() { String::new() } else { format!(", but {} on the whole disk", d.whole) }), Err(e) => format!("{}  {}  {}\n{}", d.dev, util::human_size(d.bytes), d.model, e) };
            self.t.background(FOOT);
            let Some(i) = self.t.menu("Partitions", &text, &items, cur.min(items.len() - 1)) else { return };
            cur = i;
            match r.get(i) { None => self.table(&d), Some((at, Err(n))) => self.new(&d, *at, *n), Some((_, Ok(p))) => self.part(&d, *p) }
        }
    }

    fn table(&mut self, d: &Disk) {
        let Some(k) = self.msg("New table", &format!("{} gets a new, empty partition table.\n\nGPT is right for every computer since 2012 or so and for disks over 2 TiB. MBR is for older ones.", d.dev), &["GPT", "MBR", "Back"]).filter(|k| *k < 2) else { return };
        if self.msg("Last question", &format!("EVERYTHING on {} ({} {}) will be lost. This cannot be undone.", d.dev, util::human_size(d.bytes), d.model), &["Back", "Erase the disk"]) != Some(1) { return; }
        self.work("New table", |_| disks::new_table(d, if k == 0 { Kind::Gpt } else { Kind::Mbr }));
    }

    fn fs(&mut self, title: &str) -> Option<&'static disks::Fs> {
        let items: Vec<(String, String)> = FILE_SYSTEMS.iter().map(|f| (String::from(f.id), String::from(f.about))).collect();
        self.t.background(FOOT);
        self.t.menu(title, "File system:", &items, 0).map(|i| &FILE_SYSTEMS[i])
    }

    /// A size with what is possible; None for Esc.
    fn size(&mut self, title: &str, d: &Disk, min: u64, max: u64, now: u64) -> Option<u64> {
        let mut text = format!("Size, from {} to {} (20G, 512M, max):", util::human_size(min), util::human_size(max));
        let mut v = if now == max { String::from("max") } else { format!("{}M", now / MIB) };
        loop {
            self.t.background(FOOT);
            v = self.t.input(title, &text, &v, false)?;
            match if v.trim() == "max" { Ok(max) } else { disks::size(&v, d.bytes) } { Ok(n) if (min..=max).contains(&n) => return Some(n), Ok(_) => text = format!("It has to be from {}M to {}M:", min.div_ceil(MIB), max / MIB), Err(e) => text = format!("{}. From {} to {}:", e, util::human_size(min), util::human_size(max)) }
        }
    }

    fn new(&mut self, d: &Disk, at: u64, room: u64) {
        let logical = matches!(&d.table, Ok(Some(t)) if t.free().iter().any(|f| f.0 * d.ss == at && f.2));
        let (at, room) = if logical { (at + MIB, room - MIB) } else { (at, room) };
        let Some(n) = self.size("New partition", d, MIB, room, room) else { return };
        let Some(f) = self.fs("New partition") else { return };
        self.t.background(FOOT);
        let Some(name) = self.t.input("New partition", "Name (may be empty):", "", false) else { return };
        self.work("New partition", |say| { say("Writing the partition table"); let p = disks::create(d, Some(at), Some(n), f.ty, &name)?; say("Making the file system"); disks::format(&p, f, &name).map_err(|e| format!("{} was made, but has no file system: {}", p, e)) });
    }

    fn part(&mut self, d: &Disk, i: usize) {
        let p = &d.parts[i];
        let mut text = format!("{}  {}  {}\n{}", p.dev, util::human_size(p.bytes), if p.fs.is_empty() { "nothing known on it" } else { p.fs }, p.what);
        if !p.name.is_empty() { text.push_str(&format!(", \"{}\"", p.name)); }
        if let Some(b) = p.busy() { text.push_str(&format!("\n\n{}.", b)); }
        let items: Vec<(String, String)> = [("Change the size", "what is on it stays"), ("Format", "everything on it is lost"), ("Delete", "everything on it is lost")].iter().map(|x| (String::from(x.0), String::from(x.1))).collect();
        self.t.background(FOOT);
        match self.t.menu("Partition", &text, &items, 0) {
            Some(0) => {
                let max = disks::most(d, p);
                self.t.background("Looking at what is on it...");
                // (a mounted one, or one of a kind that cannot get shorter, can still grow)
                let (min, why) = match disks::least(p) { Ok(m) => (m, None), Err(e) => (p.bytes, Some(e)) };
                if min >= max { let text = match why { Some(e) => format!("It cannot get shorter: {}.\n\nIt cannot get longer: there is no free space directly behind it.", e), None => String::from("There is no room to change anything: it is full, and there is no free space directly behind it.") }; self.msg("Size", &text, &["OK"]); return; }
                if let Some(e) = why { if self.msg("Size", &format!("It can only get longer: {}.", e), &["Go on", "Back"]) != Some(0) { return; } }
                let Some(n) = self.size("Size", d, min, max, if max > p.bytes { max } else { p.bytes }) else { return };
                if n < p.bytes && self.msg("Size", &format!("{} gets {} instead of {}. What is on it is moved together.\n\nHave a copy of important files, and do not switch the computer off meanwhile.", p.dev, util::human_size(n), util::human_size(p.bytes)), &["Back", "Go on"]) != Some(1) { return; }
                self.work("Size", |say| disks::resize(d, p, n, say));
            }
            Some(1) => {
                if let Some(b) = p.busy() { self.msg("Format", &format!("{}. Unmount it first.", b), &["OK"]); return; }
                let Some(f) = self.fs("Format") else { return };
                self.t.background(FOOT);
                let Some(name) = self.t.input("Format", "Name (may be empty):", "", false) else { return };
                if self.msg("Last question", &format!("Everything on {} ({}) will be lost. This cannot be undone.", p.dev, describe(p)), &["Back", "Format"]) != Some(1) { return; }
                self.work("Format", |say| { say("Making the file system"); disks::format(&p.dev, f, &name) });
            }
            Some(2) => {
                if let Some(b) = p.busy() { self.msg("Delete", &format!("{}. Unmount it first.", b), &["OK"]); return; }
                if self.msg("Last question", &format!("{} ({}) and everything on it will be lost. This cannot be undone.", p.dev, describe(p)), &["Back", "Delete"]) != Some(1) { return; }
                self.work("Delete", |say| { say("Writing the partition table"); disks::delete(d, p) });
            }
            _ => {}
        }
    }
}
