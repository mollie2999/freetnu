//! tnu-localdns: names in `.local` for every program.
//!
//! Printers, scanners and small computers tell their names by multicast DNS
//! (RFC 6762). The C library here only knows ordinary name servers, so this
//! one stands between: `NAME.local` it asks on the network itself, all else
//! goes on to the servers of /etc/resolv.conf unchanged. The address
//! (127.0.0.53) and the copy of the real servers in
//! /run/systemd/resolve/resolv.conf are those of systemd-resolved: programs
//! that make containers look for them there.
#![no_std]
#![no_main]

use tnu::net::Ip;
use tnu::prelude::*;
use tnu::{fs, net, sys};

tnu::entry!(main);

const HERE: Ip = Ip::V4([127, 0, 0, 53]);
const CONF: &str = "/etc/resolv.conf";
const REAL: &str = "/run/systemd/resolve/resolv.conf";
const GROUP4: [u8; 4] = [224, 0, 0, 251];
const GROUP6: [u8; 16] = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xfb];
/// A question is asked again on the network after so long (ms), and given up
const AGAIN: [u64; 3] = [0, 400, 1200];
const GIVE_UP: u64 = 2500;
/// The other kind of address may come a moment later
const OTHER: u64 = 120;
/// Questions to real servers under way at a time, and how long
const MOST: usize = 256;
const PATIENCE: u64 = 10_000;
const TCP_MOST: usize = 16;

fn now() -> u64 { sys::clock_monotonic_ms() }
fn be(b: &[u8], i: usize) -> u16 { b.get(i..i + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]])) }

// ------------------------------------------------------------------- DNS

/// A name in small letters with its dots, and where it ends; None: not one.
fn name(p: &[u8], mut i: usize) -> Option<(String, usize)> {
    let (mut s, mut end, mut hops) = (Vec::new(), None, 0);
    loop {
        let l = *p.get(i)? as usize;
        if l == 0 { break; }
        if l & 0xc0 == 0xc0 {
            end = end.or(Some(i + 2)); hops += 1;
            if hops > 32 { return None; }
            i = (l & 0x3f) << 8 | *p.get(i + 1)? as usize;
            continue;
        }
        if l > 63 || s.len() + l > 255 { return None; }
        if !s.is_empty() { s.push(b'.'); }
        s.extend(p.get(i + 1..i + 1 + l)?.iter().map(|c| c.to_ascii_lowercase()));
        i += 1 + l;
    }
    Some((String::from_utf8_lossy(&s).into_owned(), end.unwrap_or(i + 1)))
}

fn put_name(o: &mut Vec<u8>, n: &str) {
    for l in n.split('.') { o.push(l.len() as u8); o.extend_from_slice(l.as_bytes()); }
    o.push(0);
}

/// The one question of a query: name, type, where it ends.
fn question(p: &[u8]) -> Option<(String, u16, usize)> {
    if p.len() < 17 || p[2] & 0xf8 != 0 || be(p, 4) != 1 { return None; }
    let (n, i) = name(p, 12)?;
    if i + 4 > p.len() { return None; }
    Some((n, be(p, i), i + 4))
}

/// `printer.local`, but not `pc.company.local`: that is a domain of somebody's own server
fn is_local(n: &str) -> bool { n.strip_suffix(".local").is_some_and(|h| !h.is_empty() && !h.contains('.')) }

/// The addresses for `want` in an answer by multicast.
fn addresses(p: &[u8], want: &str) -> Vec<Ip> {
    let mut v = Vec::new();
    if p.len() < 12 || p[2] & 0x80 == 0 { return v; }
    let mut i = 12;
    for _ in 0..be(p, 4) { match name(p, i) { Some((_, e)) => i = e + 4, None => return v } }
    for _ in 0..be(p, 6) as usize + be(p, 8) as usize + be(p, 10) as usize {
        let Some((n, e)) = name(p, i) else { break };
        let l = be(p, e + 8) as usize;
        let Some(d) = p.get(e + 10..e + 10 + l) else { break };
        // (a time to live of 0: it is leaving)
        let gone = p[e + 4..e + 8] == [0; 4];
        let a = match be(p, e) { 1 => d.try_into().ok().map(Ip::V4), 28 => d.try_into().ok().map(Ip::V6), _ => None };
        // an address of one link only says nothing without the link
        if let Some(a) = a.filter(|a| n == want && !gone && !matches!(a, Ip::V6([0xfe, 0x80, ..])) && !v.contains(a)) { v.push(a); }
        i = e + 10 + l;
    }
    v
}

/// An answer to `q`, whose question ends at `end`.
fn answer(q: &[u8], end: usize, rcode: u8, ips: &[Ip], ttl: u32) -> Vec<u8> {
    let ty = be(q, end - 4);
    let mut o = q[..end].to_vec();
    o[2] = 0x80 | (q[2] & 1); o[3] = 0x80 | rcode;
    o[6..12].fill(0);
    let mut n = 0u16;
    for a in ips {
        let d: &[u8] = match a { Ip::V4(a) if ty == 1 => a, Ip::V6(a) if ty == 28 => a, _ => continue };
        o.extend_from_slice(&[0xc0, 12]); o.extend_from_slice(&ty.to_be_bytes()); o.extend_from_slice(&[0, 1]);
        o.extend_from_slice(&ttl.to_be_bytes()); o.extend_from_slice(&(d.len() as u16).to_be_bytes()); o.extend_from_slice(d);
        n += 1;
    }
    o[6..8].copy_from_slice(&n.to_be_bytes());
    o
}

// ------------------------------------------------------------------ state

type From = (Ip, u16);
/// A name that is being asked for, or was.
struct Name { name: String, ips: Vec<Ip>, start: u64, sent: usize, first: Option<u64>, done: Option<u64>, who: Vec<(From, Vec<u8>)> }
/// A question passed on: from one port of its own, with a number of its own.
struct Passed { fd: i32, id: u16, was: u16, from: From, until: u64, q: Vec<u8> }

/// m4, m6: a port of our own, so that answers come to us alone (RFC 6762 6.7) and
/// through a firewall; g4, g6: port 5353, where those speak who only know the group
struct State { real: Vec<Ip>, names: Vec<Name>, passed: Vec<Passed>, udp: i32, m4: i32, m6: i32, g4: i32, g6: i32 }

fn random() -> u16 { let mut b = [0u8; 2]; unsafe { sys::syscall3(318, b.as_mut_ptr() as u64, 2, 0) }; u16::from_ne_bytes(b) }

impl State {
    fn reply(&self, to: From, d: &[u8]) { net::sendto(self.udp, d, Some(&net::sockaddr(to.0, to.1))); }

    fn query(&mut self, from: From, q: &[u8]) {
        let Some((n, ty, end)) = question(q) else { return };
        if !is_local(&n) { return self.pass(from, q); }
        // only addresses are asked for this way
        if !matches!(ty, 1 | 28) { return self.reply(from, &answer(q, end, 0, &[], 0)); }
        let t = now();
        self.names.retain(|x| x.done.is_none_or(|u| u > t));
        if let Some(i) = self.names.iter().position(|x| x.name == n) {
            if self.names[i].done.is_some() { return self.tell(i, from, q); }
            if self.names[i].who.len() < 64 { self.names[i].who.push((from, q.to_vec())); }
            return;
        }
        if self.names.len() >= MOST { return; }
        self.names.push(Name { name: n, ips: Vec::new(), start: t, sent: 0, first: None, done: None, who: vec![(from, q.to_vec())] });
    }

    fn tell(&mut self, i: usize, from: From, q: &[u8]) {
        let Some((_, _, end)) = question(q) else { return };
        // nobody here has it: perhaps a server knows
        if self.names[i].ips.is_empty() { return self.pass(from, q); }
        let a = answer(q, end, 0, &self.names[i].ips, 30);
        self.reply(from, &a);
    }

    fn pass(&mut self, from: From, q: &[u8]) {
        let real = if self.real.is_empty() { net::nameservers().into_iter().filter(|a| *a != HERE).collect() } else { self.real.clone() };
        let end = question(q).map_or(q.len(), |x| x.2);
        if self.passed.len() >= MOST { let p = self.passed.remove(0); sys::close(p.fd); }
        let v6 = real.iter().any(|a| a.is_v6());
        let fd = if real.is_empty() { -1 } else { net::socket(if v6 { net::AF_INET6 } else { net::AF_INET }, net::SOCK_DGRAM | net::SOCK_CLOEXEC | 0o4000, 0) as i32 };
        let mut p = Passed { fd, id: random(), was: be(q, 0), from, until: now() + PATIENCE, q: q.to_vec() };
        p.q[..2].copy_from_slice(&p.id.to_be_bytes());
        let mut ok = false;
        // all at once: the first good answer counts
        if fd >= 0 { for a in &real { ok |= net::sendto(fd, &p.q, Some(&net::sockaddr(if v6 { mapped(*a) } else { *a }, 53))) > 0; } }
        if ok { p.q.truncate(end); return self.passed.push(p); }
        if fd >= 0 { sys::close(fd); }
        self.reply(from, &answer(q, end, 2, &[], 0));
    }

    /// An answer of a real server.
    fn back(&mut self, fd: i32) {
        let Some(i) = self.passed.iter().position(|p| p.fd == fd) else { return };
        let mut b = vec![0u8; 65535];
        loop {
            let (n, from) = net::recvfrom(fd, &mut b);
            if n < 12 { if n >= 0 { continue; } return; }
            let (d, p) = (&mut b[..n as usize], &self.passed[i]);
            let known = from.is_some_and(|f| f.1 == 53 && (self.real.is_empty() || self.real.iter().any(|a| mapped(*a) == mapped(f.0))));
            if !known || be(d, 0) != p.id || d[2] & 0x80 == 0 || be(d, 4) != 1 || d.len() < p.q.len() || !d[12..p.q.len()].eq_ignore_ascii_case(&p.q[12..]) { continue; }
            // one that cannot help is not the last word while others may answer
            if !matches!(d[3] & 15, 0 | 3) && self.real.len() > 1 { continue; }
            d[..2].copy_from_slice(&p.was.to_be_bytes());
            self.reply(p.from, d);
            let p = self.passed.remove(i); sys::close(p.fd);
            return;
        }
    }

    /// Ask the network for the name, for both kinds of address, on every interface.
    fn ask(&self, n: &str) {
        let mut q = vec![0u8, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0];
        for ty in [1u8, 28] { put_name(&mut q, n); q.extend_from_slice(&[0, ty, 0, 1]); }
        for i in net::interfaces() {
            let Some(f) = net::ifinfo(&i) else { continue };
            // up, not the loopback, multicast
            if f.flags & 1 == 0 || f.flags & 8 != 0 || f.flags & 0x1000 == 0 { continue; }
            let idx: u32 = fs::read_to_string(&format!("/sys/class/net/{}/ifindex", i)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            if idx == 0 { continue; }
            if f.addr.is_some() {
                let mut m = [0u8; 12]; m[8..].copy_from_slice(&idx.to_le_bytes());
                m[..4].copy_from_slice(&GROUP4);
                net::setsockopt(self.g4, 0, 35, &m);
                for s in [self.m4, self.g4] { net::setsockopt(s, 0, 32, &m); net::sendto(s, &q, Some(&net::sockaddr(Ip::V4(GROUP4), 5353))); }
            }
            let mut m = GROUP6.to_vec(); m.extend_from_slice(&idx.to_le_bytes());
            net::setsockopt(self.g6, 41, 20, &m);
            for s in [self.m6, self.g6] { net::setsockopt_int(s, 41, 17, idx as i32); net::sendto(s, &q, Some(&net::sockaddr(Ip::V6(GROUP6), 5353))); }
        }
    }

    fn heard(&mut self, fd: i32) {
        let mut b = vec![0u8; 9000];
        loop {
            let (n, from) = net::recvfrom(fd, &mut b);
            if n < 0 { return; }
            if from.is_none_or(|f| f.1 != 5353) { continue; }
            for x in self.names.iter_mut().filter(|x| x.done.is_none()) {
                for a in addresses(&b[..n as usize], &x.name) { if !x.ips.contains(&a) { x.ips.push(a); } x.first = x.first.or(Some(now())); }
            }
        }
    }

    /// What is due; how long until the next (ms).
    fn step(&mut self) -> u64 {
        let (t, mut next) = (now(), 60_000);
        for i in 0..self.names.len() {
            let x = &self.names[i];
            if x.done.is_some() { continue; }
            let both = x.ips.iter().any(|a| a.is_v6()) && x.ips.iter().any(|a| !a.is_v6());
            if both || x.first.is_some_and(|f| t >= f + OTHER) || t >= x.start + GIVE_UP {
                // remembered for a while, that there is none only shortly
                self.names[i].done = Some(t + if self.names[i].ips.is_empty() { 3000 } else { 30_000 });
                for (from, q) in core::mem::take(&mut self.names[i].who) { self.tell(i, from, &q); }
                continue;
            }
            if x.first.is_none() && x.sent < AGAIN.len() && t >= x.start + AGAIN[x.sent] { let n = x.name.clone(); self.names[i].sent += 1; self.ask(&n); }
            let x = &self.names[i];
            next = next.min(match x.first { Some(f) => f + OTHER, None => x.start + AGAIN.get(x.sent).copied().unwrap_or(GIVE_UP) }.saturating_sub(t));
        }
        self.passed.retain(|p| { let on = p.until > t; if !on { sys::close(p.fd); } on });
        if !self.passed.is_empty() { next = next.min(1000); }
        next
    }

    /// Long answers come over TCP: a process for each connection passes them on.
    fn stream(&self, c: i32) {
        if sys::fork() != 0 { return; }
        net::set_timeout(c, PATIENCE);
        let real = if self.real.is_empty() { net::nameservers() } else { self.real.clone() };
        let up = real.iter().filter(|a| **a != HERE).find_map(|a| {
            let s = net::socket(if a.is_v6() { net::AF_INET6 } else { net::AF_INET }, net::SOCK_STREAM, 0) as i32;
            net::set_timeout(s, 5000);
            if net::connect(s, &net::sockaddr(*a, 53)) == 0 { Some(s) } else { sys::close(s); None }
        });
        let Some(up) = up else { sys::exit(1) };
        let end = now() + 60_000;
        while now() < end {
            let mut p = [sys::PollFd { fd: c, events: 1, revents: 0 }, sys::PollFd { fd: up, events: 1, revents: 0 }];
            if sys::poll(&mut p, PATIENCE as i32) <= 0 { break; }
            let mut b = [0u8; 4096];
            let (a, z) = if p[0].revents != 0 { (c, up) } else { (up, c) };
            let n = sys::read(a, &mut b);
            if n <= 0 || !net::write_all(z, &b[..n as usize]) { break; }
        }
        sys::exit(0)
    }
}

fn mapped(a: Ip) -> Ip { match a { Ip::V4(a) => { let mut b = [0u8; 16]; b[10] = 0xff; b[11] = 0xff; b[12..].copy_from_slice(&a); Ip::V6(b) } a => a } }

// ---------------------------------------------------------- /etc/resolv.conf

const MINE: &str = "# tnu-localdns: names in .local, all others from\n";

/// Read who the real servers are, and put ourselves before them.
fn take(real: &mut Vec<Ip>) {
    let t = fs::read_to_string(CONF).unwrap_or_default();
    if let Some(r) = t.strip_prefix(MINE) {
        if real.is_empty() { *real = r.lines().filter_map(|l| l.strip_prefix("# upstream ")).filter_map(|l| Ip::parse(l.trim())).collect(); }
        return;
    }
    *real = t.lines().filter_map(|l| l.strip_prefix("nameserver")).filter_map(|l| Ip::parse(l.trim())).filter(|a| *a != HERE).collect();
    let _ = fs::mkdir_p("/run/systemd/resolve", 0o755);
    let _ = fs::write(REAL, t.as_bytes());
    let mut o = String::from(MINE);
    for a in real.iter() { o.push_str(&format!("# upstream {}\n", a)); }
    for l in t.lines().filter(|l| l.starts_with("search") || l.starts_with("domain") || l.starts_with("options")) { o.push_str(l); o.push('\n'); }
    o.push_str(&format!("nameserver {}\n", HERE));
    let _ = fs::write(CONF, o.as_bytes());
}

/// The file as it was without us.
fn give_back() {
    let t = fs::read_to_string(CONF).unwrap_or_default();
    let Some(r) = t.strip_prefix(MINE) else { return };
    let o: String = r.lines().filter(|l| !l.starts_with("nameserver")).map(|l| match l.strip_prefix("# upstream ") { Some(a) => format!("nameserver {}\n", a), None => format!("{}\n", l) }).collect();
    let _ = fs::write(CONF, o.as_bytes());
}

fn main() -> i32 {
    let args = tnu::env::args();
    if args.get(1).is_some_and(|a| a == "--selftest") { return selftest(); }
    if args.len() > 1 { println!("usage: tnu-localdns [--selftest]"); return 2; }
    let sock = |f: u32, t: u32| net::socket(f, t | net::SOCK_CLOEXEC | 0o4000, 0) as i32;
    let (udp, tcp) = (sock(net::AF_INET, net::SOCK_DGRAM), sock(net::AF_INET, net::SOCK_STREAM));
    net::setsockopt_int(tcp, 1, 2, 1);
    for (s, w) in [(udp, "udp"), (tcp, "tcp")] {
        let r = net::bind(s, &net::sockaddr(HERE, 53));
        if r < 0 { println!("tnu-localdns: {} port 53 of {}: {}", w, HERE, sys::strerror(r)); return 1; }
    }
    net::listen(tcp, 16);
    let (m4, m6) = (sock(net::AF_INET, net::SOCK_DGRAM), sock(net::AF_INET6, net::SOCK_DGRAM));
    let (g4, g6) = (sock(net::AF_INET, net::SOCK_DGRAM), sock(net::AF_INET6, net::SOCK_DGRAM));
    for s in [m6, g6] { net::setsockopt_int(s, 41, 26, 1); }
    // (shared with avahi)
    for s in [g4, g6] { net::setsockopt_int(s, 1, 2, 1); net::setsockopt_int(s, 1, 15, 1); }
    for s in [m4, g4] { net::setsockopt_int(s, 0, 33, 255); }
    for s in [m6, g6] { net::setsockopt_int(s, 41, 18, 255); }
    net::bind(g4, &net::sockaddr(Ip::V4([0; 4]), 5353)); net::bind(g6, &net::sockaddr(Ip::V6([0; 16]), 5353));
    let mut st = State { real: Vec::new(), names: Vec::new(), passed: Vec::new(), udp, m4, m6, g4, g6 };
    // SIGINT, SIGTERM; writes and renames in /etc
    let sig = sys::signal_fd(1 << 1 | 1 << 14) as i32;
    let ino = sys::inotify() as i32;
    sys::inotify_watch(ino, "/etc", 0x8 | 0x80);
    take(&mut st.real);
    let (mut kids, mut b) = (0usize, vec![0u8; 65535]);
    loop {
        let ms = st.step();
        let mut s = 0;
        while sys::wait4(-1, &mut s, 1) > 0 { kids = kids.saturating_sub(1); }
        let mut p: Vec<sys::PollFd> = [udp, tcp, m4, m6, g4, g6, sig, ino].iter().copied().chain(st.passed.iter().map(|p| p.fd)).map(|fd| sys::PollFd { fd, events: 1, revents: 0 }).collect();
        if sys::poll(&mut p, ms as i32) <= 0 { continue; }
        for f in p.iter().filter(|p| p.revents != 0).map(|p| p.fd) {
            if f == sig { give_back(); return 0; }
            else if f == udp { while let (n @ 1.., Some(from)) = net::recvfrom(udp, &mut b) { let q = b[..n as usize].to_vec(); st.query(from, &q); } }
            else if f == tcp { let c = net::accept(tcp) as i32; if c >= 0 { if kids < TCP_MOST { kids += 1; st.stream(c); } sys::close(c); } }
            else if [m4, m6, g4, g6].contains(&f) { st.heard(f); }
            else if f == ino {
                let mut hit = false;
                while let n @ 1.. = sys::read(ino, &mut b) { hit |= b[..n as usize].windows(11).any(|w| w == b"resolv.conf"); }
                if hit { take(&mut st.real); }
            }
            else { st.back(f); }
        }
    }
}

fn selftest() -> i32 {
    let mut bad = 0;
    let mut check = |w: &str, ok: bool| if !ok { bad += 1; println!("{}: wrong", w); };
    let mut q = vec![0x12u8, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]; put_name(&mut q, "Printer.local"); q.extend_from_slice(&[0, 1, 0, 1]);
    let (n, ty, end) = question(&q).unwrap_or_default();
    check("question", n == "printer.local" && ty == 1 && end == q.len());
    let a = answer(&q, end, 0, &[Ip::V4([10, 1, 2, 3]), Ip::V6([1; 16])], 30);
    check("answer", addresses(&a, "printer.local") == [Ip::V4([10, 1, 2, 3])] && be(&a, 6) == 1 && a[..2] == q[..2]);
    check("another name", addresses(&a, "scanner.local").is_empty());
    check("which names", is_local("a.local") && !is_local("a.b.local") && !is_local(".local") && !is_local("local") && !is_local("a.localx"));
    for k in 0..a.len() { let _ = (addresses(&a[..k], "printer.local"), question(&a[..k])); }
    // a name that points at itself
    let mut l = q[..12].to_vec(); l.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
    check("loop", question(&l).is_none());
    println!("tnu-localdns: {}", if bad == 0 { "ok" } else { "WRONG" });
    bad
}
