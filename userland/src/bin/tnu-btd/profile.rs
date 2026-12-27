//! Services of other programs, as org.bluez.ProfileManager1 has them: a program
//! names a service (sending files, a serial line), and gets a socket for every
//! connection, whoever began it. `tnu-obexd` is one. The command `bluetooth`
//! does the same without D-Bus: its connection to ctl.rs becomes the line.
use crate::dev::{uuid16, Addr};
use crate::hci::now;
use crate::rfcomm::What;
use crate::{Bt, Reply};
use tnu::dbus::{asv, o, Msg, Val};
use tnu::prelude::*;
use tnu::{net, sys};

/// Whose: a name and an object on the bus, or a client of ctl.rs
#[derive(Clone, PartialEq)]
pub enum Own { Bus(String, String), Ctl(u32) }
pub struct Profile { own: Own, pub uuid: String, pub name: String, /// our channel, 0: it only calls others
    pub ch: u8, pub version: u16, trusted: bool }
/// A line of a program: our end of the socket, what did not fit into it yet
pub struct Prog { id: u32, h: u16, dlci: u8, own: Own, pub fd: Option<i32>, back: Vec<u8>, call: u32, over: bool, want: Reply }
/// A program wants to call a device: first the link, then the channel
pub struct Want { dev: Addr, uuid: String, own: Own, reply: Reply, begun: bool, asked: bool, until: u64 }

/// `1105`, `0x1105` or in full
pub fn uuid(t: &str) -> Option<String> {
    let s = t.trim().to_ascii_lowercase();
    if s.len() == 36 && s.bytes().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == b'-' } else { c.is_ascii_hexdigit() }) { return Some(s); }
    let h = s.strip_prefix("0x").unwrap_or(&s);
    if h.len() == 4 { u16::from_str_radix(h, 16).ok().map(uuid16) } else { None }
}
/// The bytes of an SDP element with this UUID
fn element(u: &str) -> Vec<u8> {
    if let Some(n) = u.strip_prefix("0000").filter(|r| r.ends_with("-0000-1000-8000-00805f9b34fb")).and_then(|r| u16::from_str_radix(&r[..4], 16).ok()) { return vec![0x19, (n >> 8) as u8, n as u8]; }
    let mut v = vec![0x1C]; v.extend(crate::dev::unhex(&u.replace('-', ""))); v
}
fn seq(v: &[Vec<u8>]) -> Vec<u8> { let b = v.concat(); let mut s = vec![0x35, b.len() as u8]; s.extend(b); s }
/// Services that speak OBEX: files, synchronisation, phone book, messages
fn obex(u: &str) -> bool { [0x1104, 0x1105, 0x1106, 0x112F, 0x1132, 0x1133].iter().any(|n| u == uuid16(*n)) }

impl Profile {
    pub fn record(&self) -> Vec<(u16, Vec<u8>)> {
        let u = element(&self.uuid);
        let mut stack = vec![seq(&[element(&uuid16(0x100))]), seq(&[element(&uuid16(3)), vec![8, self.ch]])];
        if obex(&self.uuid) { stack.push(seq(&[element(&uuid16(8))])); }
        let mut name = vec![0x25, self.name.len().min(60) as u8]; name.extend(self.name.bytes().take(60));
        let mut v = vec![(0, vec![0x0A, 0, 1, 1, self.ch]), (1, seq(&[u.clone()])), (4, seq(&stack)), (5, vec![0x35, 3, 0x19, 0x10, 2]),
            (6, vec![0x35, 9, 9, 0x65, 0x6E, 9, 0, 0x6A, 9, 1, 0]), (9, seq(&[seq(&[u, vec![9, (self.version >> 8) as u8, self.version as u8]])])), (0x100, name)];
        // files of any kind
        if self.uuid == uuid16(0x1105) { v.push((0x303, vec![0x35, 14, 8, 1, 8, 2, 8, 3, 8, 4, 8, 5, 8, 6, 8, 0xFF])); }
        v
    }
}

impl Bt {
    pub fn prog_serves(&self) -> bool { self.profiles.iter().any(|p| p.ch != 0) }

    pub fn profile_call(&mut self, m: Msg) {
        let a = m.args();
        let arg = |i: usize| a.get(i).and_then(|x| x.str()).unwrap_or("").to_string();
        match m.member.as_str() {
            "RegisterProfile" => {
                let Some(u) = uuid(&arg(1)) else { return self.dbus_error(&m, "org.bluez.Error.InvalidArguments", "not a UUID") };
                let own = Own::Bus(m.sender.clone(), arg(0));
                let client = a.get(2).and_then(|x| x.get("Role")).is_some_and(|r| r.str() == Some("client"));
                if self.profiles.iter().any(|p| p.own == own || (p.uuid == u && p.ch != 0 && !client)) { return self.dbus_error(&m, "org.bluez.Error.AlreadyExists", "this service is there already"); }
                let get = |k: &str| a.get(2).and_then(|x| x.get(k)).cloned();
                let want = get("Channel").and_then(|x| x.u32()).unwrap_or(0) as u8;
                let ch = if client { 0 } else { self.free_channel(want) };
                if !client && (ch == 0 || (want != 0 && want != ch)) { return self.dbus_error(&m, "org.bluez.Error.NotPermitted", "this channel is in use"); }
                self.profiles.push(Profile { own, name: get("Name").and_then(|x| x.str().map(String::from)).unwrap_or_else(|| String::from("Service")),
                    version: get("Version").and_then(|x| x.u32()).unwrap_or(0x100) as u16, trusted: get("RequireAuthorization").and_then(|x| x.bool()).unwrap_or(false), uuid: u, ch });
                self.dirty = true;
                self.ok(&m, &[]);
            }
            "UnregisterProfile" => {
                let n = self.profiles.len();
                self.profiles.retain(|p| p.own != Own::Bus(m.sender.clone(), arg(0)));
                if self.profiles.len() == n { return self.dbus_error(&m, "org.bluez.Error.DoesNotExist", "no such service"); }
                self.dirty = true;
                self.ok(&m, &[]);
            }
            _ => self.dbus_error(&m, "org.freedesktop.DBus.Error.UnknownMethod", "no such method"),
        }
    }
    /// The channel that is wanted if nobody has it, or (0) any that is free
    fn free_channel(&self, want: u8) -> u8 {
        let free = |c: &u8| *c != crate::hfp::CHANNEL && !self.profiles.iter().any(|p| p.ch == *c);
        (1..=30).filter(|c| *c == want).chain((1..=30).rev()).find(free).unwrap_or(0)
    }
    /// A program has left the bus ("": the bus itself is gone).
    pub fn profile_left(&mut self, who: &str) {
        let n = self.profiles.len();
        let gone = |o: &Own| matches!(o, Own::Bus(w, _) if who.is_empty() || w == who);
        self.profiles.retain(|p| !gone(&p.own));
        self.wants.retain(|w| !gone(&w.own));
        if self.profiles.len() != n { self.dirty = true; }
    }
    /// The command `bluetooth` waits for a connection to a service: one.
    pub fn profile_serve(&mut self, id: u32, u: &str) -> Result<(), &'static str> {
        let u = uuid(u).ok_or("not a service")?;
        if self.profiles.iter().any(|p| p.uuid == u && p.ch != 0) { return Err("another program does this already"); }
        let ch = self.free_channel(9);
        if ch == 0 { return Err("no channel is free"); }
        self.profiles.push(Profile { own: Own::Ctl(id), name: String::from(if u == uuid16(0x1105) { "Object Push" } else { "Service" }), version: 0x100, trusted: false, uuid: u, ch });
        Ok(())
    }

    // -------------------------------------------------------------- calling

    pub fn profile_has(&self, u: &str) -> bool { uuid(u).is_some_and(|u| self.profiles.iter().any(|p| p.uuid == u)) }
    /// A connection to this service of a device
    pub fn profile_connect(&mut self, a: &Addr, u: &str, r: Reply) {
        let Some(u) = uuid(u) else { return self.answer(r, Err(("InvalidArguments", "not a service"))) };
        if !self.on { return self.answer(r, Err(("NotReady", "Bluetooth is off"))); }
        let own = match &r {
            Reply::Bus(m) => match self.profiles.iter().filter(|p| p.uuid == u).max_by_key(|p| matches!(&p.own, Own::Bus(w, _) if *w == m.sender) as u8 * 2 + (p.ch == 0) as u8) { Some(p) => p.own.clone(), None => return },
            Reply::Ctl(id) => Own::Ctl(*id), Reply::Nobody => return,
        };
        self.wants.push(Want { dev: *a, uuid: u, own, reply: r, begun: false, asked: false, until: now() + 40_000 });
        self.profile_tick();
    }
    fn want_failed(&mut self, i: usize, name: &str, why: &str) { let w = self.wants.remove(i); self.answer(w.reply, Err((name, why))); }
    pub fn profile_tick(&mut self) {
        let t = now();
        let n = self.profiles.len();
        self.profiles.retain(|p| !matches!(p.own, Own::Ctl(id) if !self.ctl.has(id)));
        if self.profiles.len() != n { self.dirty = true; }
        let mut i = 0;
        while i < self.wants.len() {
            let w = &self.wants[i];
            let (a, begun, asked) = (w.dev, w.begun, w.asked);
            if t > w.until { self.want_failed(i, "Failed", "the device does not go on"); continue; }
            let Some(d) = self.dev(&a) else { self.want_failed(i, "DoesNotExist", "no such device"); continue };
            let (busy, conn) = (d.connecting.is_some() || d.pairing.is_some(), d.conn);
            let link = conn.and_then(|h| self.conn(h)).map(|c| (c.h, c.enc, c.sdp.is_some()));
            match link {
                _ if busy => {}
                Some((h, true, asking)) => {
                    // where its services are changes from day to day: asked each time
                    if !asked && !asking { self.wants[i].asked = true; self.sdp_start(h); }
                    else if asked && !asking { self.want_failed(i, "Failed", "the device does not tell its services"); continue; }
                }
                _ if begun => { self.want_failed(i, "ConnectionAttemptFailed", "the device does not answer: is it on, and near?"); continue; }
                _ => { self.wants[i].begun = true; self.connect(&a, false, Reply::Nobody); }
            }
            if begun { if let Some(c) = conn.and_then(|h| self.conn(h)) { c.for_prog = true; } }
            i += 1;
        }
        // a link that was made for a program only ends with its last line
        let idle: Vec<u16> = self.conns.iter().filter(|c| c.for_prog && c.enc && c.chans.is_empty() && t > c.quiet + 4000 && !self.wants.iter().any(|w| self.devs.iter().any(|d| d.addr == w.dev && d.conn == Some(c.h)))).map(|c| c.h).collect();
        for h in idle { if let Some(c) = self.conn(h) { c.for_prog = false; } self.drop_link(h); }
        for c in &mut self.conns { if !c.chans.is_empty() { c.quiet = t; } }
    }
    /// The services of a device are known, with their channels.
    pub fn profile_known(&mut self, h: u16) {
        let Some(d) = self.dev_of(h) else { return };
        let (a, chans) = (d.addr, d.chans.clone());
        while let Some(i) = self.wants.iter().position(|w| w.dev == a) {
            let Some(ch) = chans.iter().find(|c| c.0 == self.wants[i].uuid).map(|c| c.1) else { self.want_failed(i, "NotAvailable", "the device does not have this service"); continue };
            let w = self.wants.remove(i);
            let id = self.prog_new(h, w.own, w.reply);
            self.rf_open(h, ch, What::Prog(id));
        }
    }

    // -------------------------------------------------------------- lines

    fn prog_new(&mut self, h: u16, own: Own, want: Reply) -> u32 {
        self.serial += 1;
        self.progs.push(Prog { id: self.serial, h, dlci: 0, own, fd: None, back: Vec::new(), call: 0, over: false, want });
        self.serial
    }
    /// A device calls a channel here.
    pub fn prog_called(&mut self, h: u16, ch: u8) -> Option<u32> {
        let d = self.dev_of(h)?;
        let (ok, trusted) = (d.bonded && !d.blocked, d.trusted);
        let p = self.profiles.iter().find(|p| p.ch == ch && ch != 0 && ok && (trusted || !p.trusted))?;
        let own = p.own.clone();
        Some(self.prog_new(h, own, Reply::Nobody))
    }
    pub fn prog_opened(&mut self, id: u32, h: u16, dlci: u8) {
        let Some((a, name)) = self.dev_of(h).map(|d| (d.addr, d.alias())) else { return };
        let Some(i) = self.progs.iter().position(|x| x.id == id) else { return self.rf_close(h, dlci) };
        self.progs[i].dlci = dlci;
        match self.progs[i].own.clone() {
            // from here on its connection to this daemon is the line
            Own::Ctl(c) => {
                self.profiles.retain(|p| p.own != Own::Ctl(c));
                self.progs[i].want = Reply::Nobody;
                self.dirty = true;
                match self.ctl.line(c, &format!("{}\t{}", crate::dev::show(&a), name)) { Some(f) => self.progs[i].fd = Some(f), None => { self.progs.remove(i); self.rf_close(h, dlci); } }
            }
            Own::Bus(who, path) => {
                let mut f = [0i32; 2];
                if unsafe { sys::syscall6(53, 1, 1 | 0o2000000, 0, f.as_mut_ptr() as u64, 0, 0) } < 0 { self.progs.remove(i); return self.rf_close(h, dlci); }
                sys::fcntl(f[0], 4, 0o4000);
                self.progs[i].fd = Some(f[0]);
                if let Some(b) = self.bus.as_mut() { self.progs[i].call = b.call_fd(&who, &path, "org.bluez.Profile1", "NewConnection", &[o(&crate::bluez::path(&a)), Val::H(0), asv(vec![("Version", Val::Q(0x100)), ("Features", Val::Q(0))])], Some(f[1])); }
                sys::close(f[1]);
            }
        }
    }
    /// The program's answer to NewConnection: true if it was one
    pub fn prog_reply(&mut self, m: &Msg) -> bool {
        let Some(x) = self.progs.iter_mut().find(|x| x.call == m.reply_to && x.call != 0) else { return false };
        x.call = 0;
        let (h, dlci, want) = (x.h, x.dlci, core::mem::replace(&mut x.want, Reply::Nobody));
        if m.kind == tnu::dbus::RETURN { self.answer(want, Ok(())); }
        else { self.answer(want, Err(("Failed", "the program does not take the connection"))); self.rf_close(h, dlci); }
        true
    }
    pub fn prog_data(&mut self, id: u32, d: &[u8]) {
        let Some(x) = self.progs.iter_mut().find(|x| x.id == id) else { return };
        x.back.extend_from_slice(d);
        self.prog_flush(id);
    }
    fn prog_flush(&mut self, id: u32) {
        let Some(i) = self.progs.iter().position(|x| x.id == id) else { return };
        let x = &mut self.progs[i];
        let Some(fd) = x.fd else { return };
        while !x.back.is_empty() { let n = net::send(fd, &x.back); if n <= 0 { if n != -11 && n != -4 { x.back.clear(); x.over = true; } break; } x.back.drain(..n as usize); }
        let (h, dlci, full, over) = (x.h, x.dlci, !x.back.is_empty(), x.over);
        // the line is closed and the program has it all
        if over && !full { sys::close(fd); self.progs.remove(i); return self.rf_close(h, dlci); }
        if let Some(l) = self.line(h, dlci) { let was = core::mem::replace(&mut l.full, full); if was && !full { self.rf_more(h, dlci); } }
    }
    /// The line is closed (`there`: it had been under way at least).
    pub fn prog_closed(&mut self, id: u32, there: bool) {
        let Some(i) = self.progs.iter().position(|x| x.id == id) else { return };
        let want = core::mem::replace(&mut self.progs[i].want, Reply::Nobody);
        self.progs[i].over = true;
        if !matches!(want, Reply::Nobody) { self.answer(want, Err(("ConnectionAttemptFailed", if there { "the device refused the connection" } else { "no connection comes about" }))); }
        if self.progs[i].fd.is_none() { self.progs.remove(i); return; }
        self.prog_flush(id);
    }
    /// What the programs say; whom to wait for
    pub fn prog_pump(&mut self) {
        for (id, h, dlci, fd) in self.progs.iter().filter_map(|x| Some((x.id, x.h, x.dlci, x.fd?))).collect::<Vec<_>>() {
            self.prog_flush(id);
            let mut b = [0u8; 2048];
            while self.txq.len() <= 8 && self.line(h, dlci).is_some_and(|l| l.room()) {
                let n = sys::read(fd, &mut b);
                if n == -11 || n == -4 { break; }
                if n <= 0 { if let Some(i) = self.progs.iter().position(|x| x.id == id) { self.progs.remove(i); sys::close(fd); } self.rf_end(h, dlci); break; }
                self.rf_send(h, dlci, &b[..n as usize]);
            }
        }
    }
    pub fn prog_fds(&self) -> Vec<(i32, u16, u16)> {
        self.progs.iter().filter_map(|x| {
            let l = self.muxes.iter().find(|m| m.h == x.h).and_then(|m| m.lines.iter().find(|l| l.dlci == x.dlci));
            let ev = if self.txq.len() <= 8 && l.is_some_and(|l| l.room()) { 1 } else { 0 } | if x.back.is_empty() { 0 } else { 4 };
            Some((x.fd?, ev, 0)).filter(|_| ev != 0)
        }).collect()
    }
}
