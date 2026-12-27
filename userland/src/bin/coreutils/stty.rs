//! stty: how a terminal or a serial line is set up.
use tnu::{prelude::*, sys};

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct T { f: [u32; 4], line: u8, cc: [u8; 19], speed: [u32; 2] }
const I: usize = 0; const O: usize = 1; const C: usize = 2; const L: usize = 3;
const FLAGS: &[(&str, usize, u32)] = &[
    ("parenb", C, 0o400), ("parodd", C, 0o1000), ("cmspar", C, 0o10000000000), ("hupcl", C, 0o2000), ("cstopb", C, 0o100), ("cread", C, 0o200), ("clocal", C, 0o4000), ("crtscts", C, 0o20000000000),
    ("ignbrk", I, 0o1), ("brkint", I, 0o2), ("ignpar", I, 0o4), ("parmrk", I, 0o10), ("inpck", I, 0o20), ("istrip", I, 0o40), ("inlcr", I, 0o100), ("igncr", I, 0o200), ("icrnl", I, 0o400), ("ixon", I, 0o2000), ("ixoff", I, 0o10000), ("iuclc", I, 0o1000), ("ixany", I, 0o4000), ("imaxbel", I, 0o20000), ("iutf8", I, 0o40000),
    ("opost", O, 0o1), ("olcuc", O, 0o2), ("ocrnl", O, 0o10), ("onlcr", O, 0o4), ("onocr", O, 0o20), ("onlret", O, 0o40),
    ("isig", L, 0o1), ("icanon", L, 0o2), ("iexten", L, 0o100000), ("echo", L, 0o10), ("echoe", L, 0o20), ("echok", L, 0o40), ("echonl", L, 0o100), ("noflsh", L, 0o200), ("tostop", L, 0o400), ("echoctl", L, 0o1000), ("echoke", L, 0o4000)];
const CHARS: &[(&str, usize)] = &[("intr", 0), ("quit", 1), ("erase", 2), ("kill", 3), ("eof", 4), ("eol", 11), ("eol2", 16), ("start", 8), ("stop", 9), ("susp", 10), ("rprnt", 12), ("werase", 14), ("lnext", 15), ("discard", 13)];
const SPEEDS: [u32; 31] = [0, 50, 75, 110, 134, 150, 200, 300, 600, 1200, 1800, 2400, 4800, 9600, 19200, 38400,
    57600, 115200, 230400, 460800, 500000, 576000, 921600, 1000000, 1152000, 1500000, 2000000, 2500000, 3000000, 3500000, 4000000];
const CBAUD: u32 = 0o10017; const BOTHER: u32 = 0o10000;

impl T {
    fn set(&mut self, name: &str) -> bool {
        let (on, n) = match name.strip_prefix('-') { Some(n) => (false, n), None => (true, name) };
        let mut each = |l: &[&str]| for w in l { self.set(w); };
        match name {
            "raw" | "-cooked" => { each(&["-ignbrk", "-brkint", "-ignpar", "-parmrk", "-inpck", "-istrip", "-inlcr", "-igncr", "-icrnl", "-ixon", "-ixoff", "-ixany", "-imaxbel", "-opost", "-isig", "-icanon"]); self.cc[6] = 1; self.cc[5] = 0; }
            "cooked" | "-raw" => { each(&["brkint", "ignpar", "istrip", "icrnl", "ixon", "opost", "isig", "icanon", "-istrip"]); self.cc[4] = 4; }
            "sane" => {
                self.f[I] = 0o2402 | self.f[I] & 0o40000; self.f[O] = 0o5; self.f[L] = 0o105073; self.f[C] |= 0o200;
                self.cc = [3, 0x1c, 0x7f, 0x15, 4, 0, 1, 0, 0x11, 0x13, 0x1a, 0, 0x12, 0x0f, 0x17, 0x16, 0, 0, 0];
            }
            "cs5" | "cs6" | "cs7" | "cs8" => self.f[C] = self.f[C] & !0o60 | (name.as_bytes()[2] - b'5') as u32 * 0o20,
            "nl" => each(&["-icrnl", "-onlcr"]), "-nl" => each(&["icrnl", "-inlcr", "-igncr", "onlcr", "-ocrnl", "-onlret"]),
            "evenp" | "parity" => each(&["parenb", "-parodd", "cs7"]), "oddp" => each(&["parenb", "parodd", "cs7"]), "-evenp" | "-parity" | "-oddp" => each(&["-parenb", "cs8"]),
            "pass8" => each(&["-parenb", "-istrip", "cs8"]), "litout" => each(&["-parenb", "-istrip", "-opost", "cs8"]),
            "cbreak" => each(&["-icanon"]), "-cbreak" => each(&["icanon"]),
            _ => {
                let n = match n { "hup" => "hupcl", "tandem" => "ixoff", "crterase" => "echoe", "crtkill" => "echoke", "ctlecho" => "echoctl", n => n };
                let Some(f) = FLAGS.iter().find(|f| f.0 == n) else { return false };
                if on { self.f[f.1] |= f.2; } else { self.f[f.1] &= !f.2; }
            }
        }
        true
    }
    fn baud(&mut self, v: u32) {
        self.f[C] = self.f[C] & !(CBAUD | CBAUD << 16) | match SPEEDS.iter().position(|s| *s == v) { Some(i) if i < 16 => i as u32, Some(i) => BOTHER | (i as u32 - 15), None => BOTHER };
        self.speed = [v, v];
    }
    fn rate(&self) -> u32 { let c = self.f[C] & CBAUD; if c == BOTHER { self.speed[1] } else { SPEEDS[(c as usize & 15) + if c & BOTHER != 0 { 15 } else { 0 }] } }
}

fn character(s: &str) -> Option<u8> {
    let b = s.as_bytes();
    match b { b"^-" | b"undef" | b"" => Some(0), b"^?" => Some(0x7f), [b'^', c] => Some(c.to_ascii_uppercase() & 0x1f), [c] => Some(*c), _ => match s.strip_prefix("0x") { Some(h) => u8::from_str_radix(h, 16).ok(), None => s.parse().ok() } }
}
fn shown(c: u8) -> String { match c { 0 => String::from("<undef>"), 0x7f => String::from("^?"), c if c < 32 => format!("^{}", (c + 64) as char), c if c < 127 => (c as char).to_string(), c => format!("M-{:#x}", c) } }

pub fn stty(a: &[String]) -> i32 {
    let (mut fd, mut name, mut all, mut save, mut words) = (0, String::from("standard input"), false, false, Vec::new());
    let mut i = 1;
    while i < a.len() {
        match a[i].as_str() {
            "-a" | "--all" => all = true, "-g" | "--save" => save = true,
            "-F" => { i += 1; name = a.get(i).cloned().unwrap_or_default(); fd = -1; }
            w if w.starts_with("-F") => { name = w[2..].to_string(); fd = -1; }
            w if w.starts_with("--file=") => { name = w[7..].to_string(); fd = -1; }
            w => words.push(w.to_string()),
        }
        i += 1;
    }
    // (without waiting for the other end of a line)
    if fd < 0 { let r = sys::open(&name, sys::O_RDWR | sys::O_NONBLOCK, 0); if r < 0 { eprintln!("stty: {}: {}", name, sys::strerror(r)); return 1; } fd = r as i32; }
    let mut t = T { f: [0; 4], line: 0, cc: [0; 19], speed: [0; 2] };
    // TCGETS2, or TCGETS where that is not known
    let two = sys::ioctl(fd, 0x802C_542A, &mut t as *mut T as u64) >= 0;
    if !two { let r = sys::ioctl(fd, 0x5401, &mut t as *mut T as u64); if r < 0 { eprintln!("stty: {}: {}", name, sys::strerror(r)); return 1; } }
    let mut ws = [0u16; 4];
    let sized = sys::ioctl(fd, 0x5413, ws.as_mut_ptr() as u64) >= 0;
    if save { println!("{}", t.f.iter().map(|f| format!("{:x}", f)).chain(t.cc.iter().map(|c| format!("{:x}", c))).collect::<Vec<_>>().join(":")); return 0; }
    if words.is_empty() {
        print!("speed {} baud; ", t.rate());
        if all && sized { print!("rows {}; columns {}; ", ws[0], ws[1]); }
        println!("line = {};", t.line);
        let mut sane = t; sane.set("sane");
        let c: Vec<String> = CHARS.iter().filter(|c| all || t.cc[c.1] != sane.cc[c.1]).map(|c| format!("{} = {};", c.0, shown(t.cc[c.1]))).chain((all || t.f[L] & 2 == 0).then(|| format!("min = {}; time = {};", t.cc[6], t.cc[5]))).collect();
        for l in c.chunks(7) { println!("{}", l.join(" ")); }
        for k in [C, I, O, L] {
            let mut l: Vec<String> = FLAGS.iter().filter(|f| f.1 == k && (all || (t.f[k] ^ sane.f[k]) & f.2 != 0)).map(|f| format!("{}{}", if t.f[k] & f.2 != 0 { "" } else { "-" }, f.0)).collect();
            if k == C && (all || t.f[C] & 0o60 != 0o60) { l.insert(0, format!("cs{}", 5 + (t.f[C] >> 4 & 3))); }
            if !l.is_empty() { println!("{}", l.join(" ")); }
        }
        return 0;
    }
    let (was, size) = (t, ws);
    let mut w = words.iter();
    while let Some(k) = w.next() {
        let mut number = || w.next().and_then(|n| n.parse::<u32>().ok());
        let ok = match k.as_str() {
            "size" => { println!("{} {}", ws[0], ws[1]); true }
            "speed" => { println!("{}", t.rate()); true }
            "rows" => number().map(|n| ws[0] = n as u16).is_some(),
            "cols" | "columns" => number().map(|n| ws[1] = n as u16).is_some(),
            "min" => number().map(|n| t.cc[6] = n as u8).is_some(),
            "time" => number().map(|n| t.cc[5] = n as u8).is_some(),
            "line" => number().map(|n| t.line = n as u8).is_some(),
            "ispeed" | "ospeed" => number().map(|n| t.baud(n)).is_some(),
            k if k.contains(':') => { // what -g said
                let v: Vec<u32> = k.split(':').filter_map(|x| u32::from_str_radix(x, 16).ok()).collect();
                if v.len() == 23 { t.f.copy_from_slice(&v[..4]); for i in 0..19 { t.cc[i] = v[4 + i] as u8; } }
                v.len() == 23
            }
            k if k.as_bytes()[0].is_ascii_digit() => k.parse().map(|n| t.baud(n)).is_ok(),
            k => match CHARS.iter().find(|c| c.0 == k) { Some(c) => w.next().and_then(|s| character(s)).map(|v| t.cc[c.1] = v).is_some(), None => t.set(k) },
        };
        if !ok { eprintln!("stty: invalid argument '{}'", k); return 1; }
    }
    if ws != size { let r = sys::ioctl(fd, 0x5414, ws.as_ptr() as u64); if r < 0 { eprintln!("stty: {}: {}", name, sys::strerror(r)); return 1; } }
    if t != was {
        let r = sys::ioctl(fd, if two { 0x402C_542C } else { 0x5403 }, &t as *const T as u64);
        if r < 0 { eprintln!("stty: {}: {}", name, sys::strerror(r)); return 1; }
        // did the line take all of it?
        let mut n = t;
        sys::ioctl(fd, if two { 0x802C_542A } else { 0x5401 }, &mut n as *mut T as u64);
        if n.f != t.f || two && n.rate() != t.rate() { eprintln!("stty: {}: unable to perform all requested operations", name); return 1; }
    }
    0
}
