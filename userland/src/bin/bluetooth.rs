//! bluetooth — Bluetooth devices from the command line.
//!
//!   bluetooth                    the controller and the known devices
//!   bluetooth scan [SECONDS]     look for devices (12 s)
//!   bluetooth pair DEVICE        pair, then connect
//!   bluetooth connect DEVICE     connect | disconnect | remove
//!   bluetooth send DEVICE FILE   send files (as many as there are)
//!   bluetooth receive [DIR]      take the files others send, into DIR (.)
//!   bluetooth on | off           the radio
//!   bluetooth visible [off]      let others find this computer for 3 minutes
//!
//! DEVICE is an address or a name. The work is tnu-btd's.
#![no_std]
#![no_main]
use tnu::prelude::*;
use tnu::obex::{self, Got, Push, Sent, Take};
use tnu::{fs, net, sys};
tnu::entry!(main);

fn prompt(p: &str) -> Option<String> {
    print!("{}", p);
    tnu::io::flush();
    let (mut l, mut b) = (Vec::new(), [0u8; 1]);
    while sys::read(0, &mut b) == 1 { if b[0] == b'\n' { return Some(String::from_utf8_lossy(&l).into_owned()); } l.push(b[0]); }
    None
}

struct Conn { fd: i32, buf: Vec<u8> }
impl Conn {
    fn open() -> Option<Conn> {
        let fd = net::socket(net::AF_UNIX, net::SOCK_STREAM | net::SOCK_CLOEXEC, 0) as i32;
        let mut sa = vec![1u8, 0];
        sa.extend_from_slice(b"/run/tnu-btd.sock\0");
        let r = net::connect(fd, &sa);
        if r == -13 { eprintln!("bluetooth: only administrators can do this: try with sudo"); return None; }
        if r < 0 { eprintln!("bluetooth: the service tnu-btd is not running (bootctl start bluetooth)"); return None; }
        Some(Conn { fd, buf: Vec::new() })
    }
    fn line(&mut self) -> Option<String> {
        loop {
            if let Some(p) = self.buf.iter().position(|b| *b == b'\n') { let l: Vec<u8> = self.buf.drain(..=p).collect(); return Some(String::from_utf8_lossy(&l[..p]).into_owned()); }
            let mut b = [0u8; 4096];
            let n = sys::read(self.fd, &mut b);
            if n <= 0 { return None; }
            self.buf.extend_from_slice(&b[..n as usize]);
        }
    }
    fn tell(&self, t: &str) { net::write_all(self.fd, format!("{}\n", t).as_bytes()); }
    /// One request: its lines, or why not. Questions are put to the user.
    fn ask(&mut self, t: &str) -> Result<Vec<String>, String> {
        self.tell(t);
        let mut v = Vec::new();
        loop {
            let Some(l) = self.line() else { return Err(String::from("tnu-btd went away")) };
            if l == "OK" { return Ok(v); }
            if let Some(e) = l.strip_prefix("ERR ") { return Err(e.to_string()); }
            if let Some(n) = l.strip_prefix("SHOW ") { println!("Type this code on the device, then Enter: {}", n); tnu::io::flush(); continue; }
            let Some(q) = l.strip_prefix("ASK ") else { v.push(l); continue };
            let yes = |p: &str| if prompt(p).is_some_and(|a| a.trim().is_empty() || a.trim().to_lowercase().starts_with('y')) { "yes" } else { "no" };
            if let Some(n) = q.strip_prefix("confirm ") { self.tell(yes(&format!("Does the device show {}? [Y/n] ", n))); }
            else if q == "allow" { self.tell(yes("Allow the device to pair? [Y/n] ")); }
            else { let a = prompt(if q == "pin" { "The device's PIN (often 0000): " } else { "The code the device shows: " }).unwrap_or_default(); self.tell(a.trim()); }
        }
    }
}

fn table(v: &[String], all: bool) {
    let mut n = 0;
    for l in v {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() < 6 || (!all && !f[2].contains("paired")) { continue; }
        n += 1;
        let kind = f[1].trim_start_matches("input-").trim_start_matches("audio-");
        let batt = if f[4] == "-" { String::new() } else { format!(", battery {}%", f[4]) };
        println!("  {}  {:<28} {:<11} {}{}", f[0], f[5], kind, f[2].replace(',', ", "), batt);
    }
    if n == 0 { println!("  {}", if all { "nothing found" } else { "no paired devices" }); }
}

fn size(n: u64) -> String { if n < 1024 { format!("{} B", n) } else if n < 1 << 20 { format!("{} KiB", n >> 10) } else { format!("{}.{} MiB", n >> 20, (n >> 10 & 1023) * 10 / 1024) } }
/// How far it is, on a terminal; `end`: this was it
fn progress(name: &str, done: u64, all: Option<u64>, end: bool) {
    if end { println!("{}{}: {}", if tnu::io::is_tty(1) { "\r\x1b[K" } else { "" }, name, size(done)); tnu::io::flush(); return; }
    if !tnu::io::is_tty(1) { return; }
    match all.filter(|n| *n > 0) { Some(n) => print!("\r\x1b[K{}: {}% of {}", name, done * 100 / n, size(n)), None => print!("\r\x1b[K{}: {}", name, size(done)) }
    tnu::io::flush();
}
fn wait(fd: i32, events: u16) { sys::poll(&mut [sys::PollFd { fd, events, revents: 0 }], -1); }

fn send(mut c: Conn, dev: &str, files: &[String]) -> i32 {
    for f in files { if !sys::stat(f).is_ok_and(|s| s.is_file()) { eprintln!("bluetooth: {}: not a file", f); return 1; } }
    if let Err(e) = c.ask(&format!("call 1105 {}", dev)) { eprintln!("bluetooth: {}", if e.contains("have this service") { "the device takes no files" } else { &e }); return 1; }
    // the connection to the service is the one to the device now
    let mut p = Push::new(c.fd);
    let (mut i, mut bad) = (0, 0);
    loop {
        if p.ready() {
            let Some(f) = files.get(i) else { break };
            if let Err(e) = p.send(f, fs::basename(f)) { eprintln!("bluetooth: {}", e); bad += 1; i += 1; continue; }
        }
        let name = files.get(i).map(|f| fs::basename(f)).unwrap_or("");
        match p.step() {
            None => wait(p.fd(), p.events()),
            Some(Sent::Ready) => {}
            Some(Sent::Moved) => progress(name, p.done, Some(p.size), false),
            Some(Sent::Done) => { progress(name, p.done, None, true); i += 1; }
            Some(Sent::Failed(e)) => { eprintln!("bluetooth: {}: {}", name, e); if !p.ready() { return 1; } bad += 1; i += 1; }
            Some(Sent::Closed) => { if i < files.len() { eprintln!("bluetooth: the device closed the connection"); return 1; } break }
        }
    }
    p.close();
    (bad > 0) as i32
}

fn receive(dir: &str) -> i32 {
    if !fs::is_dir(dir) { eprintln!("bluetooth: {}: not a directory", dir); return 1; }
    println!("Waiting for files from paired devices (Ctrl-C ends it)");
    tnu::io::flush();
    loop {
        let Some(mut c) = Conn::open() else { return 1 };
        let who = match c.ask("serve 1105") { Ok(v) => v.first().and_then(|l| l.split('\t').nth(1).map(String::from)).unwrap_or_default(), Err(e) => { eprintln!("bluetooth: {}", e); return 1 } };
        let mut t = Take::new(c.fd);
        loop {
            let e = match t.step() { None => { wait(t.fd(), t.events()); continue } Some(Got::Offer) => t.accept(&obex::free_path(dir, &t.name.clone()), true), e => e };
            match e {
                Some(Got::Moved) => progress(&t.name, t.done, t.size, false),
                Some(Got::Done(p)) => progress(&format!("{}: {}", who, p), t.done, None, true),
                Some(Got::Failed(e)) => eprintln!("bluetooth: {}: {}", t.name, e),
                Some(Got::Closed) => break,
                _ => {}
            }
        }
    }
}

fn main() -> i32 {
    let a: Vec<String> = tnu::env::args().into_iter().skip(1).collect();
    let cmd = a.first().map(|s| s.as_str()).unwrap_or("status");
    let rest = a.get(1..).unwrap_or(&[]).join(" ");
    if matches!(cmd, "help" | "-h" | "--help") || !matches!(cmd, "status" | "devices" | "scan" | "pair" | "connect" | "disconnect" | "remove" | "on" | "off" | "visible" | "send" | "receive") {
        println!("usage: bluetooth [scan [SECONDS] | pair DEVICE | connect DEVICE | disconnect DEVICE | remove DEVICE | send DEVICE FILE... | receive [DIR] | on | off | visible [off]]");
        return if cmd.trim_start_matches('-').starts_with('h') { 0 } else { 2 };
    }
    let Some(mut c) = Conn::open() else { return 1 };
    let fail = |e: String| { eprintln!("bluetooth: {}", e); 1 };
    if cmd == "send" {
        if a.len() < 3 { eprintln!("usage: bluetooth send DEVICE FILE..."); return 2; }
        return send(c, &a[1], &a[2..]);
    }
    if cmd == "receive" { return receive(a.get(1).map_or(".", |s| s.as_str())); }
    match cmd {
        "status" | "devices" => {
            match c.ask("status") {
                Ok(v) => if let Some(f) = v.first().map(|l| l.split('\t').collect::<Vec<_>>()) { println!("Bluetooth {} ({}){}", f.get(1).unwrap_or(&""), f[0], if f.get(3) == Some(&"visible") { ", visible to others" } else { "" }); },
                Err(e) => return fail(e),
            }
            match c.ask("devices") { Ok(v) => { table(&v, false); 0 } Err(e) => fail(e) }
        }
        "scan" => {
            let s = rest.parse::<u64>().unwrap_or(12).clamp(1, 120);
            if let Err(e) = c.ask("scan on") { return fail(e); }
            println!("Looking for devices, {} seconds...", s);
            sys::sleep_ms(s * 1000);
            let _ = c.ask("scan off");
            match c.ask("devices") { Ok(v) => { table(&v, true); 0 } Err(e) => fail(e) }
        }
        "on" | "off" => match c.ask(&format!("power {}", cmd)) { Ok(_) => { println!("Bluetooth is {}", cmd); 0 } Err(e) => fail(e) },
        "visible" => match c.ask(if rest == "off" { "visible off" } else { "visible on" }) { Ok(_) => { println!("{}", if rest == "off" { "hidden" } else { "visible to others for 3 minutes" }); 0 } Err(e) => fail(e) },
        _ if rest.is_empty() => { eprintln!("bluetooth: which device? (bluetooth scan)"); 2 }
        _ => {
            if let Err(e) = c.ask(&format!("{} {}", cmd, rest)) { return fail(e); }
            println!("{}", match cmd { "pair" => "paired", "connect" => "connected", "disconnect" => "disconnected", _ => "removed" });
            if cmd == "pair" { match c.ask(&format!("connect {}", rest)) { Ok(_) => println!("connected"), Err(e) => return fail(e) } }
            0
        }
    }
}
