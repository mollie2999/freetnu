//! tnu-printd: printers on USB set themselves up.
//!
//! Printers of today speak IPP over USB: HTTP, as on a network, on a pair of
//! bulk endpoints. Each gets a port on the loopback interface here, and every
//! request that comes in goes to the printer over a free pair, so to CUPS and
//! SANE it is a printer (and a scanner) on a network. Older ones are left to
//! the `usb` backend of CUPS. For a printer not seen before
//! /usr/libexec/tnu-print-add makes the queue.
#![no_std]
#![no_main]

use tnu::prelude::*;
use tnu::collections::VecDeque;
use tnu::{fs, net, process, sys};

tnu::entry!(main);

const DIR: &str = "/var/lib/tnu-printd";
const ADD: &str = "/usr/libexec/tnu-print-add";
/// The first port, as with ipp-usb of other systems
const PORT: u16 = 60000;
/// A printer that is silent for so long in the middle of an answer gives none (seconds)
const PATIENCE: u64 = 300;
const CHUNK: usize = 16384;

#[repr(C)]
struct Urb { ty: u8, ep: u8, _p: u16, status: i32, flags: u32, _p2: u32, buf: u64, len: i32, actual: i32, start: i32, packets: i32, errors: i32, signr: u32, ctx: u64 }
const SUBMIT: u64 = 0x8038550A; const REAP: u64 = 0x4008550D; const CLAIM: u64 = 0x8004550F; const CONTROL: u64 = 0xC0185500; const ALT: u64 = 0x80085504; const DISCARD: u64 = 0x550B;

fn secs() -> u64 { sys::clock_monotonic_ms() / 1000 }

// ------------------------------------------------------------------ HTTP

/// Where a message ends. The bytes themselves pass unchanged.
#[derive(Default)]
struct Http { at: At, head: Vec<u8>, line: Vec<u8>, first: String }
#[derive(Default, PartialEq, Clone, Copy, Debug)]
enum At { #[default] Head, Body(u64), Size, Chunk(u64), Trailer, ToEnd, Done }

impl Http {
    /// Take what belongs to the message; the rest is the next one's.
    /// `answer_to`: the method of the request, for an answer.
    fn feed(&mut self, d: &[u8], answer_to: Option<&str>) -> usize {
        let mut i = 0;
        while i < d.len() && self.at != At::Done {
            match self.at {
                At::Head => {
                    self.head.push(d[i]);
                    i += 1;
                    if self.head.ends_with(b"\r\n\r\n") || self.head.ends_with(b"\n\n") { self.headed(answer_to); }
                    else if self.head.len() > 65536 { self.at = At::ToEnd; }
                }
                At::Body(n) | At::Chunk(n) => {
                    let k = n.min((d.len() - i) as u64);
                    i += k as usize;
                    let left = n - k;
                    self.at = match (self.at, left) { (At::Body(_), 0) => At::Done, (At::Body(_), n) => At::Body(n), (_, 0) => At::Size, (_, n) => At::Chunk(n) };
                }
                At::Size | At::Trailer => {
                    let c = d[i];
                    i += 1;
                    if c != b'\n' { self.line.push(c); continue; }
                    let l = String::from_utf8_lossy(&core::mem::take(&mut self.line)).trim().to_string();
                    self.at = match self.at {
                        // (the end of the line after a chunk)
                        At::Size if l.is_empty() => At::Size,
                        At::Size => match u64::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16) { Ok(0) => At::Trailer, Ok(n) => At::Chunk(n), Err(_) => At::ToEnd },
                        _ if l.is_empty() => At::Done,
                        a => a,
                    };
                }
                At::ToEnd => return d.len(),
                At::Done => {}
            }
        }
        i
    }
    fn headed(&mut self, answer_to: Option<&str>) {
        let t = String::from_utf8_lossy(&core::mem::take(&mut self.head)).into_owned();
        let mut l = t.lines();
        self.first = l.next().unwrap_or("").to_string();
        let (mut len, mut chunked) = (None, false);
        for h in l {
            let Some((k, v)) = h.split_once(':') else { continue };
            if k.trim().eq_ignore_ascii_case("content-length") { len = v.trim().parse::<u64>().ok(); }
            if k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") { chunked = true; }
        }
        let code = self.first.split(' ').nth(1).and_then(|c| c.parse::<u32>().ok()).unwrap_or(0);
        self.at = match answer_to {
            // 100 Continue: the answer itself is still to come
            Some(_) if (100..200).contains(&code) => At::Head,
            Some(m) if m == "HEAD" || code == 204 || code == 304 => At::Done,
            _ if chunked => At::Size,
            _ => match len { Some(0) => At::Done, Some(n) => At::Body(n), None if answer_to.is_some() => At::ToEnd, None => At::Done },
        };
    }
    fn method(&self) -> &str { self.first.split(' ').next().unwrap_or("") }
}

// ------------------------------------------------------------------ printers

/// What a device offers: pairs of endpoints for IPP over USB, or an old printer interface.
#[derive(Default)]
struct What { ipp: Vec<(u8, u8, u8, u8)>, old: Option<(u8, u8)> }
fn look(d: &[u8]) -> What {
    let (mut w, mut i, mut cur) = (What::default(), 18, None);
    while i + 2 <= d.len() && d[i] >= 2 && i + d[i] as usize <= d.len() {
        let x = &d[i..i + d[i] as usize];
        if x[1] == 4 && x.len() >= 9 {
            cur = (x[5..8] == [7, 1, 4]).then_some((x[2], x[3], 0, 0));
            if x[5..7] == [7, 1] && x[7] != 4 && w.old.is_none() { w.old = Some((x[2], x[3])); }
        }
        if x[1] == 5 && x.len() >= 7 && x[3] & 3 == 2 {
            if let Some(c) = cur.as_mut() {
                if x[2] & 0x80 != 0 { c.2 = x[2]; } else { c.3 = x[2]; }
                if c.2 != 0 && c.3 != 0 { let c = *c; if !w.ipp.iter().any(|y| y.0 == c.0) { w.ipp.push(c); } cur = None; }
            }
        }
        i += x.len();
    }
    w
}

/// A request on its way: from the program at `s` to the printer and back.
struct Trip { s: i32, req: Http, ans: Http, out: Vec<u8>, back: Vec<u8>, heard: u64 }
struct Pair { rx: u8, tx: u8, trip: Option<Trip>, rbuf: Option<(Box<Urb>, Vec<u8>)>, wbuf: Option<(Box<Urb>, Vec<u8>)> }
struct Printer { path: String, fd: i32, name: String, listen: i32, pairs: Vec<Pair>, wait: VecDeque<(i32, Vec<u8>)>, gone: bool }

impl Printer {
    fn open(path: &str, w: &What, name: String, port: u16) -> Result<Printer, String> {
        let fd = sys::open(path, sys::O_RDWR | 0o2000000 | 0o4000, 0) as i32;
        if fd < 0 { return Err(sys::strerror(fd as i64).to_string()); }
        let mut pairs = Vec::new();
        for (n, alt, rx, tx) in &w.ipp {
            let k = *n as u32;
            if sys::ioctl(fd, CLAIM, &k as *const u32 as u64) < 0 { continue; }
            let a = [k, *alt as u32];
            if sys::ioctl(fd, ALT, a.as_ptr() as u64) < 0 { continue; }
            pairs.push(Pair { rx: *rx, tx: *tx, trip: None, rbuf: None, wbuf: None });
        }
        if pairs.is_empty() { sys::close(fd); return Err(String::from("its interfaces are in use")); }
        let l = net::socket(2, 1 | 0o4000 | 0o2000000, 0) as i32;
        net::setsockopt_int(l, 1, 2, 1);
        let r = net::bind(l, &net::sockaddr(net::Ip::V4([127, 0, 0, 1]), port));
        if l < 0 || r < 0 || net::listen(l, 16) < 0 { sys::close(l); sys::close(fd); return Err(format!("port {}: {}", port, sys::strerror(r))); }
        Ok(Printer { path: path.to_string(), fd, name, listen: l, pairs, wait: VecDeque::new(), gone: false })
    }
    fn submit(&mut self, i: usize, ep: u8, d: Vec<u8>) -> bool {
        let mut u = Box::new(Urb { ty: 3, ep, _p: 0, status: 0, flags: 0, _p2: 0, buf: 0, len: d.len() as i32, actual: 0, start: 0, packets: 0, errors: 0, signr: 0, ctx: 0 });
        u.buf = d.as_ptr() as u64;
        let r = sys::ioctl(self.fd, SUBMIT, &*u as *const Urb as u64);
        if r < 0 { self.gone |= r == -19; return false; }
        let p = &mut self.pairs[i];
        if ep & 0x80 != 0 { p.rbuf = Some((u, d)); } else { p.wbuf = Some((u, d)); }
        true
    }
    /// This exchange is over, well or not.
    fn end(&mut self, i: usize, well: bool) {
        let Some(t) = self.pairs[i].trip.take() else { return };
        for b in [&self.pairs[i].rbuf, &self.pairs[i].wbuf].into_iter().flatten() { if !well { sys::ioctl(self.fd, DISCARD, &*b.0 as *const Urb as u64); } }
        // the program may have another request for this connection
        if well && t.s >= 0 && t.back.is_empty() && t.ans.at == At::Done { self.wait.push_back((t.s, Vec::new())); }
        else if t.s >= 0 { sys::close(t.s); }
    }

    fn fds(&self, v: &mut Vec<(i32, u16)>) {
        v.push((self.listen, 1));
        // (usbfs: ready to write means that a transfer has ended)
        if self.pairs.iter().any(|p| p.rbuf.is_some() || p.wbuf.is_some()) { v.push((self.fd, 4)); }
        // (one whose request has begun waits for a free pair)
        for w in self.wait.iter().filter(|w| w.1.is_empty()) { v.push((w.0, 1)); }
        for t in self.pairs.iter().filter_map(|p| p.trip.as_ref()) {
            let want = if t.req.at != At::Done && t.out.len() < 4 * CHUNK { 1 } else { 0 } | if t.back.is_empty() { 0 } else { 4 };
            if t.s >= 0 && want != 0 { v.push((t.s, want)); }
        }
    }

    fn step(&mut self) {
        while let s @ 0.. = net::accept(self.listen) as i32 { sys::fcntl(s, 4, 0o4000); sys::fcntl(s, 2, 1); self.wait.push_back((s, Vec::new())); }
        // connections without a request yet
        let mut b = vec![0u8; CHUNK];
        let mut k = 0;
        while k < self.wait.len() {
            let w = &mut self.wait[k];
            if w.1.is_empty() {
                let n = sys::read(w.0, &mut b);
                if n == -11 || n == -4 { k += 1; continue; }
                if n <= 0 { sys::close(w.0); self.wait.remove(k); continue; }
                w.1.extend_from_slice(&b[..n as usize]);
            }
            let Some(p) = self.pairs.iter_mut().find(|p| p.trip.is_none() && p.rbuf.is_none() && p.wbuf.is_none()) else { break };
            let (s, first) = self.wait.remove(k).unwrap();
            let mut t = Trip { s, req: Http::default(), ans: Http::default(), out: Vec::new(), back: Vec::new(), heard: secs() };
            let n = t.req.feed(&first, None);
            t.out.extend_from_slice(&first[..n]);
            p.trip = Some(t);
        }
        self.reap();
        for i in 0..self.pairs.len() { self.trip(i, &mut b); }
    }

    fn reap(&mut self) {
        loop {
            let mut at = 0u64;
            let r = sys::ioctl(self.fd, REAP, &mut at as *mut u64 as u64);
            if r < 0 { self.gone |= r == -19; return; }
            for p in &mut self.pairs {
                // (written by the kernel behind the compiler's back)
                let done = |u: &Urb| unsafe { (core::ptr::read_volatile(&u.status), core::ptr::read_volatile(&u.actual).max(0) as usize) };
                if p.wbuf.as_ref().is_some_and(|b| &*b.0 as *const Urb as u64 == at) {
                    let (u, _) = p.wbuf.take().unwrap();
                    if done(&u).0 != 0 { if let Some(t) = p.trip.as_mut() { t.heard = 0; } }
                } else if p.rbuf.as_ref().is_some_and(|b| &*b.0 as *const Urb as u64 == at) {
                    let (u, d) = p.rbuf.take().unwrap();
                    let (st, n) = done(&u);
                    let Some(t) = p.trip.as_mut() else { continue };
                    if st != 0 { t.heard = 0; continue; }
                    if n > 0 { t.heard = secs(); }
                    let m = t.req.method().to_string();
                    let k = t.ans.feed(&d[..n], Some(&m));
                    if t.s >= 0 { t.back.extend_from_slice(&d[..k]); }
                }
            }
        }
    }

    fn trip(&mut self, i: usize, b: &mut [u8]) {
        let Some(t) = self.pairs[i].trip.as_mut() else { return };
        // from the program
        while t.s >= 0 && t.req.at != At::Done && t.out.len() < 4 * CHUNK {
            let n = sys::read(t.s, b);
            if n == -11 || n == -4 { break; }
            if n <= 0 { return self.end(i, false); }
            let k = t.req.feed(&b[..n as usize], None);
            t.out.extend_from_slice(&b[..k]);
        }
        // to it. If it has gone away, the answer is heard to its end all the same
        while t.s >= 0 && !t.back.is_empty() {
            let n = sys::write(t.s, &t.back);
            if n == -11 || n == -4 { break; }
            if n <= 0 { sys::close(t.s); t.s = -1; t.back.clear(); break; }
            t.back.drain(..n as usize);
        }
        let over = t.ans.at == At::Done && t.back.is_empty();
        let (more, room) = (t.ans.at != At::Done && !t.req.first.is_empty(), t.back.len() < 16 * CHUNK);
        if t.heard == 0 || secs() > t.heard + PATIENCE { return self.end(i, false); }
        // (an answer before the whole request has been sent: a refusal)
        if over { let well = t.req.at == At::Done && t.out.is_empty(); if self.pairs[i].wbuf.is_none() { self.end(i, well); } return; }
        if self.pairs[i].wbuf.is_none() {
            let t = self.pairs[i].trip.as_mut().unwrap();
            if !t.out.is_empty() { let n = t.out.len().min(CHUNK); let d: Vec<u8> = t.out.drain(..n).collect(); let tx = self.pairs[i].tx; self.submit(i, tx, d); }
        }
        if self.pairs[i].rbuf.is_none() && more && room { let rx = self.pairs[i].rx; self.submit(i, rx, vec![0; CHUNK]); }
    }
}
impl Drop for Printer {
    fn drop(&mut self) {
        sys::close(self.fd); sys::close(self.listen);
        for (s, _) in &self.wait { sys::close(*s); }
        for t in self.pairs.iter().filter_map(|p| p.trip.as_ref()) { if t.s >= 0 { sys::close(t.s); } }
    }
}

fn control(fd: i32, setup: [u8; 6], len: u16) -> Vec<u8> {
    let mut d = vec![0u8; len as usize];
    let mut c = [0u8; 24];
    c[..6].copy_from_slice(&setup);
    c[6..8].copy_from_slice(&len.to_le_bytes());
    c[8..12].copy_from_slice(&3000u32.to_le_bytes());
    c[16..24].copy_from_slice(&(d.as_mut_ptr() as u64).to_le_bytes());
    let n = sys::ioctl(fd, CONTROL, c.as_mut_ptr() as u64);
    d.truncate(n.max(0) as usize);
    d
}
fn text(fd: i32, i: u8) -> String {
    if i == 0 { return String::new(); }
    let d = control(fd, [0x80, 6, i, 3, 9, 4], 255);
    let u: Vec<u16> = d.get(2..).unwrap_or(&[]).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    char::decode_utf16(u).map(|c| c.unwrap_or('?')).filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

// ------------------------------------------------------------------ all of them

/// Printers seen before: who, its port, its name
fn known() -> Vec<(String, u16, String)> {
    fs::read_to_string(&format!("{}/printers", DIR)).unwrap_or_default().lines()
        .filter_map(|l| { let mut f = l.split('\t'); Some((f.next()?.to_string(), f.next()?.parse().ok()?, f.next()?.to_string())) }).collect()
}

fn main() -> i32 {
    if tnu::env::args().get(1).is_some_and(|a| a == "--selftest") { return selftest(); }
    sys::ignore(13);
    sys::mkdir(DIR, 0o700);
    // news of devices
    let ue = net::socket(16, 3 | 0o4000 | 0o2000000, 15) as i32;
    net::bind(ue, &[16, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
    let (mut on, mut seen): (Vec<Printer>, Vec<String>) = (Vec::new(), Vec::new());
    let mut scan = 0;
    loop {
        if secs() >= scan {
            scan = secs() + 60;
            let mut now = Vec::new();
            for bus in fs::read_dir("/dev/bus/usb").unwrap_or_default() {
                for dev in fs::read_dir(&format!("/dev/bus/usb/{}", bus.name)).unwrap_or_default() { now.push(format!("/dev/bus/usb/{}/{}", bus.name, dev.name)); }
            }
            seen.retain(|p| now.contains(p));
            on.retain(|p| now.contains(&p.path));
            for p in now { if !seen.contains(&p) { found(&p, &mut on); seen.push(p); } }
        }
        for p in &mut on { p.step(); }
        for p in on.iter().filter(|p| p.gone) { sys::klog(&format!("tnu-printd: {} is gone", p.name)); }
        on.retain(|p| !p.gone);
        let mut st = 0;
        while sys::wait4(-1, &mut st, 1) > 0 {}
        let mut v = vec![(ue, 1u16)];
        for p in &on { p.fds(&mut v); }
        let mut b: Vec<u8> = Vec::with_capacity(v.len() * 8);
        for f in &v { b.extend_from_slice(&f.0.to_le_bytes()); b.extend_from_slice(&f.1.to_le_bytes()); b.extend_from_slice(&[0, 0]); }
        let busy = on.iter().any(|p| p.pairs.iter().any(|x| x.trip.is_some()));
        let ms = if busy { 2000 } else { (scan.saturating_sub(secs()) * 1000).max(500) as i32 };
        unsafe { sys::syscall3(7, b.as_mut_ptr() as u64, v.len() as u64, ms as u64) };
        let mut e = [0u8; 4096];
        while let n @ 1.. = sys::read(ue, &mut e) {
            let t = &e[..n as usize];
            // (a moment, for its other interfaces)
            if t.windows(8).any(|w| w == b"/bus/usb") || t.windows(13).any(|w| w == b"SUBSYSTEM=usb") { scan = scan.min(secs() + 1); }
        }
    }
}

fn found(path: &str, on: &mut Vec<Printer>) {
    let Ok(d) = fs::read(path) else { return };
    if d.len() < 18 { return; }
    let w = look(&d);
    if w.ipp.is_empty() && w.old.is_none() { return; }
    let fd = sys::open(path, sys::O_RDWR | 0o2000000, 0) as i32;
    if fd < 0 { return; }
    let (maker, model, serial) = (text(fd, d[14]), text(fd, d[15]), text(fd, d[16]));
    let id = w.old.map(|(n, alt)| { let r = control(fd, [0xA1, 0, 0, 0, alt, n], 1023); String::from_utf8_lossy(r.get(2..).unwrap_or(&[])).into_owned() }).unwrap_or_default();
    sys::close(fd);
    let name = if model.to_lowercase().starts_with(&maker.to_lowercase()) || maker.is_empty() { model } else { format!("{} {}", maker, model) };
    let name = if name.trim().is_empty() { String::from("USB printer") } else { name.replace('\t', " ") };
    let who = format!("{:04x}:{:04x}:{}", u16::from_le_bytes([d[8], d[9]]), u16::from_le_bytes([d[10], d[11]]), serial.replace(['\t', '\n'], " "));
    let mut all = known();
    let old = all.iter().find(|k| k.0 == who).map(|k| k.1);
    let port = old.unwrap_or_else(|| (PORT..).find(|p| !all.iter().any(|k| k.1 == *p)).unwrap_or(PORT));
    if !w.ipp.is_empty() {
        match Printer::open(path, &w, name.clone(), port) {
            Ok(p) => { sys::klog(&format!("tnu-printd: {}: IPP over USB, port {}", name, port)); on.push(p); }
            Err(e) => return sys::klog(&format!("tnu-printd: {}: {}", name, e)),
        }
    } else { sys::klog(&format!("tnu-printd: {}: a printer", name)); }
    if old.is_some() { return; }
    all.push((who, port, name.clone()));
    let _ = fs::write(&format!("{}/printers", DIR), all.iter().map(|k| format!("{}\t{}\t{}\n", k.0, k.1, k.2)).collect::<String>().as_bytes());
    let how = if w.ipp.is_empty() { id } else { format!("http://localhost:{}", port) };
    let _ = process::spawn_logged("/bin/tsh", &["tsh", ADD, &how, &name], &tnu::env::vars(), &format!("{}/log", DIR), true);
}

fn selftest() -> i32 {
    let mut bad = 0;
    let mut check = |what: &str, d: &[u8], m: Option<&str>, want: usize, at: At| {
        // whole, and byte by byte
        let mut h = Http::default();
        let n = h.feed(d, m);
        let mut g = Http::default();
        let k: usize = d.iter().map(|c| g.feed(&[*c], m)).sum();
        if (n, k, h.at, g.at) != (want, want, at, at) { bad += 1; println!("{}: {} and {} instead of {}, {:?} and {:?}", what, n, k, want, h.at, g.at); }
    };
    check("GET", b"GET / HTTP/1.1\r\nHost: a\r\n\r\nGET", None, 27, At::Done);
    check("length", b"POST / HTTP/1.1\r\ncontent-LENGTH: 3\r\n\r\nabcX", None, 41, At::Done);
    check("chunks", b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n10;x=y\r\n0123456789abcdef\r\n0\r\n\r\nX", None, 86, At::Done);
    check("trailer", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nA: b\r\n\r\nX", Some("GET"), 58, At::Done);
    check("continue", b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhiX", Some("POST"), 65, At::Done);
    check("HEAD", b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\nX", Some("HEAD"), 39, At::Done);
    check("no length", b"HTTP/1.0 200 OK\r\n\r\nabc", Some("GET"), 22, At::ToEnd);
    println!("tnu-printd: HTTP {}", if bad == 0 { "ok" } else { "WRONG" });
    bad
}
