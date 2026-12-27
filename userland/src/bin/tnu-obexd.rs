//! tnu-obexd: files over Bluetooth, for the programs of a session.
//!
//! The D-Bus interface of BlueZ's obexd (org.bluez.obex on the session bus):
//! a desktop makes a session with a device and gives it files, or registers an
//! agent, which is asked about every file that is offered. The connections come
//! from tnu-btd (org.bluez.ProfileManager1), the protocol is in obex.rs.
//! D-Bus starts it when a program asks for it; with nothing to do it ends.
#![no_std]
#![no_main]
use tnu::dbus::{self, asv, o, s, Bus, Msg, Val};
use tnu::obex::{self, Got, Push, Sent, Take};
use tnu::prelude::*;
use tnu::{fs, sys};

tnu::entry!(main);

const ROOT: &str = "/org/bluez/obex"; const NAME: &str = "org.bluez.obex";
const PROPS: &str = "org.freedesktop.DBus.Properties"; const OM: &str = "org.freedesktop.DBus.ObjectManager";
const SESSION: &str = "org.bluez.obex.Session1"; const PUSH: &str = "org.bluez.obex.ObjectPush1"; const TRANSFER: &str = "org.bluez.obex.Transfer1";
const OPP: &str = "00001105-0000-1000-8000-00805f9b34fb";
const CALLS: &str = "/tnu/obex/calls"; const SERVES: &str = "/tnu/obex/serves";

fn now() -> u64 { sys::clock_monotonic_ms() }

type Props = Vec<(&'static str, Val)>;
/// A file on its way, or that was
struct File { path: String, state: &'static str, name: String, file: String, size: Option<u64>, done: u64, kind: String, told: u64 }
impl File {
    fn props(&self, session: &str) -> Props {
        let mut p = vec![("Status", s(self.state)), ("Session", o(session)), ("Name", s(&self.name)), ("Transferred", Val::T(self.done))];
        if !self.file.is_empty() { p.push(("Filename", s(&self.file))); }
        if !self.kind.is_empty() { p.push(("Type", s(&self.kind))); }
        if let Some(n) = self.size { p.push(("Size", Val::T(n))); }
        p
    }
}
enum Line { Waiting, Out(Push), In(Take) }
/// A connection to a device: `owner` made it ("" if the device did), `create` waits for it
struct Session { path: String, dev: String, owner: String, line: Line, create: Option<Msg>, call: u32, files: Vec<File>, last: u32, now: Option<usize>, ask: u32 }
impl Session {
    fn props(&self, us: &str) -> Props { vec![("Source", s(us)), ("Destination", s(&self.dev)), ("Target", s(OPP)), ("Root", s("/"))] }
}

struct D { bus: Bus, sys: Bus, us: String, all: Vec<Session>, last: u32, agent: Option<(String, String)>, idle: u64 }

fn dev_path(a: &str) -> String { format!("/org/bluez/hci0/dev_{}", a.to_ascii_uppercase().replace(':', "_")) }
fn dev_addr(p: &str) -> String { p.rsplit("dev_").next().unwrap_or("").replace('_', ":") }
/// Where files go if the agent names none: the user's folder for downloads
fn downloads() -> String {
    let home = tnu::env::var("HOME").unwrap_or_else(|| String::from("/"));
    let conf = fs::read_to_string(&format!("{}/.config/user-dirs.dirs", home)).unwrap_or_default();
    let d = conf.lines().find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR=")).map(|v| v.trim_matches('"').replace("$HOME", &home)).unwrap_or_else(|| format!("{}/Downloads", home));
    if fs::is_dir(&d) { d } else { home }
}

impl D {
    fn fail(&mut self, m: &Msg, n: &str, t: &str) { self.bus.error(m, &format!("{}.Error.{}", NAME, n), t); }
    fn bluez(&mut self, path: &str, iface: &str, f: &str, a: &[Val]) -> u32 { self.sys.call("org.bluez", path, iface, f, a) }
    /// Tell tnu-btd which connections are for here: the ones made here, and
    /// those of others if somebody answers for them.
    fn register(&mut self) {
        self.bluez("/org/bluez", "org.bluez.ProfileManager1", "RegisterProfile", &[o(CALLS), s(OPP), asv(vec![("Name", s("Object Push")), ("Role", s("client"))])]);
        if self.agent.is_some() { self.serve(true); }
        let a = self.sys.call_wait_for(3000, "org.bluez", "/org/bluez/hci0", PROPS, "Get", &[s("org.bluez.Adapter1"), s("Address")]);
        if let Some(a) = a.filter(|m| m.kind == dbus::RETURN).and_then(|m| m.args().first().and_then(|x| x.str().map(String::from))) { self.us = a; }
    }
    fn serve(&mut self, on: bool) {
        if on { self.bluez("/org/bluez", "org.bluez.ProfileManager1", "RegisterProfile", &[o(SERVES), s(OPP), asv(vec![("Name", s("Object Push")), ("Role", s("server")), ("Channel", Val::Q(9))])]); }
        else { self.bluez("/org/bluez", "org.bluez.ProfileManager1", "UnregisterProfile", &[o(SERVES)]); }
    }

    // -------------------------------------------------------------- objects

    fn objects(&self) -> Vec<(String, Vec<(&'static str, Props)>)> {
        let mut v = vec![(String::from(ROOT), vec![("org.bluez.obex.Client1", vec![]), ("org.bluez.obex.AgentManager1", vec![])])];
        for x in self.all.iter().filter(|x| !matches!(x.line, Line::Waiting)) {
            v.push((x.path.clone(), self.session(x)));
            for f in &x.files { v.push((f.path.clone(), vec![(TRANSFER, f.props(&x.path))])); }
        }
        v
    }
    fn session(&self, x: &Session) -> Vec<(&'static str, Props)> { let mut v = vec![(SESSION, x.props(&self.us))]; if matches!(x.line, Line::Out(_)) { v.push((PUSH, vec![])); } v }
    fn added(&mut self, p: &str, l: Vec<(&'static str, Props)>) { self.bus.signal("/", OM, "InterfacesAdded", &[o(p), dbus::asasv(l)]); }
    fn removed(&mut self, p: &str, l: &[&str]) { self.bus.signal("/", OM, "InterfacesRemoved", &[o(p), dbus::as_(l)]); }
    /// A session is over; what was under way failed.
    fn end(&mut self, i: usize) {
        let mut x = self.all.remove(i);
        if let Some(m) = x.create.take() { return self.fail(&m, "Failed", "no connection to the device"); }
        for f in &mut x.files {
            if matches!(f.state, "queued" | "active") { f.state = "error"; self.bus.props_changed(&f.path, TRANSFER, vec![("Status", s("error"))]); }
            self.removed(&f.path, &[TRANSFER]);
        }
        if x.ask != 0 { self.agent_cancel(); }
        self.removed(&x.path, &[SESSION, PUSH]);
        if let Line::Out(p) = x.line { p.close(); }
    }
    fn agent_cancel(&mut self) { if let Some((w, p)) = self.agent.clone() { self.bus.call(&w, &p, "org.bluez.obex.Agent1", "Cancel", &[]); } }
    fn state(&mut self, i: usize, k: usize, st: &'static str) {
        let f = &mut self.all[i].files[k];
        f.state = st;
        f.told = now();
        let p = f.path.clone();
        let v = vec![("Transferred", Val::T(f.done)), ("Status", s(st))];
        self.bus.props_changed(&p, TRANSFER, v);
    }
    fn moved(&mut self, i: usize, done: u64) {
        let Some(k) = self.all[i].now else { return };
        let f = &mut self.all[i].files[k];
        f.done = done;
        if now() < f.told + 200 { return; }
        f.told = now();
        let p = f.path.clone();
        self.bus.props_changed(&p, TRANSFER, vec![("Transferred", Val::T(done))]);
    }

    // -------------------------------------------------------------- sending

    /// The next file that waits
    fn next(&mut self, i: usize) {
        loop {
            let x = &mut self.all[i];
            let Line::Out(p) = &mut x.line else { return };
            if !p.ready() { return; }
            let Some(k) = x.files.iter().position(|f| f.state == "queued") else { return };
            let r = p.send(&x.files[k].file, &x.files[k].name);
            x.now = Some(k);
            if r.is_ok() { return self.state(i, k, "active"); }
            self.state(i, k, "error");
        }
    }
    fn out(&mut self, i: usize) {
        loop {
            let Line::Out(p) = &mut self.all[i].line else { return };
            let Some(e) = p.step() else { return };
            let done = p.done;
            match e {
                Sent::Ready => {
                    let x = &mut self.all[i];
                    let (path, m) = (x.path.clone(), x.create.take());
                    let l = self.session(&self.all[i]);
                    self.added(&path, l);
                    if let Some(m) = m { self.bus.reply(&m, &[o(&path)]); }
                }
                Sent::Moved => self.moved(i, done),
                Sent::Done => { if let Some(k) = self.all[i].now.take() { self.all[i].files[k].done = done; self.state(i, k, "complete"); } self.next(i); }
                Sent::Failed(why) => {
                    if let Some(m) = self.all[i].create.take() { self.fail(&m, "Failed", &why); self.all.remove(i); return; }
                    if let Some(k) = self.all[i].now.take() { self.state(i, k, "error"); }
                    self.next(i);
                }
                Sent::Closed => return self.end(i),
            }
        }
    }

    // -------------------------------------------------------------- receiving

    fn took(&mut self, i: usize, e: Got) -> bool {
        let Line::In(t) = &self.all[i].line else { return false };
        let done = t.done;
        match e {
            Got::Offer => {
                let f = File { path: String::new(), state: "queued", name: t.name.clone(), file: String::new(), size: t.size, done: 0, kind: t.kind.clone(), told: 0 };
                let k = self.file(i, f);
                self.all[i].now = Some(k);
                let p = self.all[i].files[k].path.clone();
                match self.agent.clone() {
                    Some((w, at)) => { self.all[i].ask = self.bus.call(&w, &at, "org.bluez.obex.Agent1", "AuthorizePush", &[o(&p)]); }
                    None => self.refuse(i),
                }
            }
            Got::Moved => self.moved(i, done),
            Got::Done(_) => if let Some(k) = self.all[i].now.take() { self.all[i].files[k].done = done; self.state(i, k, "complete"); },
            Got::Failed(_) => if let Some(k) = self.all[i].now.take() { self.state(i, k, "error"); },
            Got::Closed => { self.end(i); return false; }
        }
        true
    }
    fn file(&mut self, i: usize, mut f: File) -> usize {
        let x = &mut self.all[i];
        x.last += 1;
        f.path = format!("{}/transfer{}", x.path, x.last - 1);
        let (p, l) = (f.path.clone(), vec![(TRANSFER, f.props(&x.path))]);
        // (what is over is kept for a while: programs still ask for it)
        if x.files.len() > 64 && x.now.is_none() { let old = x.files.remove(0); self.removed(&old.path, &[TRANSFER]); }
        self.all[i].files.push(f);
        self.added(&p, l);
        self.all[i].files.len() - 1
    }
    fn refuse(&mut self, i: usize) {
        if let Line::In(t) = &mut self.all[i].line { t.refuse(); }
        if let Some(k) = self.all[i].now.take() { self.state(i, k, "error"); }
    }
    /// The agent's answer: where the file goes, or no
    fn answered(&mut self, i: usize, m: &Msg) {
        self.all[i].ask = 0;
        if m.kind != dbus::RETURN { return self.refuse(i); }
        let to = m.args().first().and_then(|x| x.str().map(String::from)).unwrap_or_default();
        let Some(k) = self.all[i].now else { return };
        let Line::In(t) = &mut self.all[i].line else { return };
        let (path, new) = if to.starts_with('/') { (to, false) } else { (obex::free_path(&downloads(), &if to.is_empty() { t.name.clone() } else { obex::safe_name(&to) }), true) };
        self.all[i].files[k].file = path.clone();
        self.bus.props_changed(&self.all[i].files[k].path, TRANSFER, vec![("Filename", s(&path))]);
        self.state(i, k, "active");
        let Line::In(t) = &mut self.all[i].line else { return };
        if let Some(e) = t.accept(&path, new) { self.took(i, e); }
    }

    // -------------------------------------------------------------- the buses

    /// From tnu-btd: a connection
    fn system(&mut self, m: Msg) -> bool {
        let mut fds: Vec<i32> = (0..m.fds).filter_map(|_| if self.sys.fds.is_empty() { None } else { Some(self.sys.fds.remove(0)) }).collect();
        match m.kind {
            dbus::CALL if m.member == "NewConnection" && !fds.is_empty() => {
                let a = dev_addr(m.args().first().and_then(|x| x.str()).unwrap_or(""));
                let fd = fds.remove(0);
                self.sys.reply(&m, &[]);
                if m.path == SERVES {
                    self.last += 1;
                    let x = Session { path: format!("{}/server/session{}", ROOT, self.last - 1), dev: a, owner: String::new(), line: Line::In(Take::new(fd)), create: None, call: 0, files: Vec::new(), last: 0, now: None, ask: 0 };
                    let (p, l) = (x.path.clone(), self.session(&x));
                    self.all.push(x);
                    self.added(&p, l);
                } else if let Some(x) = self.all.iter_mut().find(|x| matches!(x.line, Line::Waiting) && x.dev == a) { x.line = Line::Out(Push::new(fd)); } else { sys::close(fd); }
            }
            dbus::CALL => { let l = m.member.clone(); if matches!(l.as_str(), "Release" | "RequestDisconnection") { self.sys.reply(&m, &[]); } else { self.sys.error(&m, "org.freedesktop.DBus.Error.UnknownMethod", "no such method"); } }
            // it did not come about
            dbus::ERROR => if let Some(i) = self.all.iter().position(|x| x.call == m.reply_to && x.create.is_some()) {
                let why = m.args().first().and_then(|x| x.str().map(String::from)).unwrap_or_default();
                let x = self.all.remove(i);
                if let Some(c) = x.create { self.fail(&c, "Failed", &why); }
            },
            // tnu-btd has begun anew
            dbus::SIGNAL if m.member == "NameOwnerChanged" => { let a = m.args(); if a.first().and_then(|x| x.str()) == Some("org.bluez") && a.get(2).and_then(|x| x.str()).is_some_and(|x| !x.is_empty()) { self.register(); } }
            _ => {}
        }
        for f in fds { sys::close(f); }
        true
    }
    fn call(&mut self, m: Msg) {
        let a = m.args();
        let arg = |i: usize| a.get(i).and_then(|x| x.str()).unwrap_or("").to_string();
        if m.kind == dbus::RETURN || m.kind == dbus::ERROR { if let Some(i) = self.all.iter().position(|x| x.ask == m.reply_to && x.ask != 0) { self.answered(i, &m); } return; }
        if m.kind == dbus::SIGNAL {
            if m.member != "NameOwnerChanged" || !arg(2).is_empty() { return; }
            let who = arg(0);
            if self.agent.as_ref().is_some_and(|x| x.0 == who) { self.agent = None; self.serve(false); }
            while let Some(i) = self.all.iter().position(|x| x.owner == who) { self.end(i); }
            return;
        }
        let at = self.all.iter().position(|x| x.path == m.path);
        let file = self.all.iter().enumerate().find_map(|(i, x)| Some((i, x.files.iter().position(|f| f.path == m.path)?)));
        match (m.iface.as_str(), m.member.as_str()) {
            ("org.freedesktop.DBus.Peer", "Ping") => self.bus.reply(&m, &[]),
            (_, "GetManagedObjects") => { let v = self.objects().into_iter().map(|(p, l)| Val::E(Box::new(o(&p)), Box::new(dbus::asasv(l)))).collect(); self.bus.reply(&m, &[Val::A("{oa{sa{sv}}}".into(), v)]) }
            (PROPS, "GetAll" | "Get") => {
                let p = self.objects().into_iter().find(|x| x.0 == m.path).and_then(|x| x.1.into_iter().find(|i| i.0 == arg(0))).map(|i| i.1);
                match (m.member.as_str(), p) {
                    ("GetAll", Some(p)) => self.bus.reply(&m, &[asv(p)]),
                    (_, Some(p)) => match p.into_iter().find(|x| x.0 == arg(1)) { Some((_, v)) => self.bus.reply(&m, &[dbus::v(v)]), None => self.bus.error(&m, "org.freedesktop.DBus.Error.InvalidArgs", "no such property") },
                    _ => self.bus.error(&m, "org.freedesktop.DBus.Error.UnknownObject", "no such object or interface"),
                }
            }
            (_, "Introspect") => {
                let mut x = String::from("<node>\n");
                for (p, l) in self.objects() {
                    if p == m.path { for (i, _) in l { x.push_str(&format!(" <interface name=\"{}\"/>\n", i)); } }
                    else if let Some(r) = p.strip_prefix(&format!("{}/", m.path.trim_end_matches('/'))) { x.push_str(&format!(" <node name=\"{}\"/>\n", r)); }
                }
                x.push_str("</node>\n");
                self.bus.reply(&m, &[s(&x)])
            }
            ("org.bluez.obex.AgentManager1", "RegisterAgent") => {
                if self.agent.as_ref().is_some_and(|x| x.0 != m.sender) { return self.fail(&m, "AlreadyExists", "another program is asked about files"); }
                if self.agent.replace((m.sender.clone(), arg(0))).is_none() { self.serve(true); }
                self.bus.reply(&m, &[])
            }
            ("org.bluez.obex.AgentManager1", "UnregisterAgent") => {
                if self.agent.as_ref().is_none_or(|x| x.0 != m.sender) { return self.fail(&m, "DoesNotExist", "no such agent"); }
                self.agent = None;
                self.serve(false);
                self.bus.reply(&m, &[])
            }
            ("org.bluez.obex.Client1", "CreateSession") => {
                let t = a.get(1).and_then(|x| x.get("Target")).and_then(|x| x.str()).unwrap_or("opp").to_ascii_lowercase();
                if t != "opp" && t != OPP { return self.fail(&m, "NotSupported", "only files can be sent"); }
                let d = arg(0).to_ascii_uppercase();
                if d.len() != 17 { return self.fail(&m, "InvalidArguments", "not an address"); }
                self.last += 1;
                let call = self.bluez(&dev_path(&d), "org.bluez.Device1", "ConnectProfile", &[s(OPP)]);
                self.all.push(Session { path: format!("{}/client/session{}", ROOT, self.last - 1), dev: d, owner: m.sender.clone(), line: Line::Waiting, create: Some(m), call, files: Vec::new(), last: 0, now: None, ask: 0 });
            }
            ("org.bluez.obex.Client1", "RemoveSession") => match self.all.iter().position(|x| x.path == arg(0) && x.owner == m.sender) { Some(i) => { self.end(i); self.bus.reply(&m, &[]) } None => self.fail(&m, "DoesNotExist", "no such session") },
            (PUSH, "SendFile") if at.is_some() => {
                let (i, f) = (at.unwrap(), arg(0));
                let Some(st) = sys::stat(&f).ok().filter(|x| x.is_file()) else { return self.fail(&m, "InvalidArguments", "no such file") };
                let k = self.file(i, File { path: String::new(), state: "queued", name: fs::basename(&f).to_string(), kind: String::from(obex::mime(&f)), file: f, size: Some(st.size), done: 0, told: 0 });
                let (p, v) = (self.all[i].files[k].path.clone(), self.all[i].files[k].props(&self.all[i].path));
                self.bus.reply(&m, &[o(&p), asv(v)]);
                self.next(i);
            }
            (PUSH, _) if at.is_some() => self.fail(&m, "NotSupported", "only files can be sent"),
            (TRANSFER, "Cancel") if file.is_some() => {
                let (i, k) = file.unwrap();
                if self.all[i].files[k].state == "queued" && self.all[i].now != Some(k) { self.state(i, k, "error"); }
                else if self.all[i].now == Some(k) { match &mut self.all[i].line { Line::Out(p) => p.stop(), Line::In(_) => self.end(i), _ => {} } }
                self.bus.reply(&m, &[])
            }
            (TRANSFER, _) if file.is_some() => self.fail(&m, "NotSupported", "this cannot be done with it"),
            _ => self.bus.error(&m, "org.freedesktop.DBus.Error.UnknownMethod", &format!("no method {}.{} here", m.iface, m.member)),
        }
    }

    fn run(&mut self) -> i32 {
        loop {
            loop { match self.bus.recv(0) { Ok(Some(m)) => self.call(m), Ok(None) => break, Err(()) => return 0 } }
            loop { match self.sys.recv(0) { Ok(Some(m)) => { self.system(m); } Ok(None) => break, Err(()) => return 1 } }
            let mut i = 0;
            while i < self.all.len() {
                let path = self.all[i].path.clone();
                match self.all[i].line {
                    Line::Out(_) => self.out(i),
                    Line::In(_) => while let Some(e) = if let Line::In(t) = &mut self.all[i].line { t.step() } else { None } { if !self.took(i, e) { break; } },
                    _ => {}
                }
                if self.all.get(i).is_some_and(|x| x.path == path) { i += 1; }
            }
            // nobody needs it: D-Bus starts it again
            if self.agent.is_some() || !self.all.is_empty() { self.idle = now(); } else if now() > self.idle + 60_000 { return 0; }
            let mut f = vec![sys::PollFd { fd: self.bus.fd, events: 1, revents: 0 }, sys::PollFd { fd: self.sys.fd, events: 1, revents: 0 }];
            for x in &self.all { let (fd, events) = match &x.line { Line::Out(p) => (p.fd(), p.events()), Line::In(t) => (t.fd(), t.events()), _ => continue }; if events != 0 { f.push(sys::PollFd { fd, events, revents: 0 }); } }
            if self.bus.queue.is_empty() && self.sys.queue.is_empty() { sys::poll(&mut f, if self.agent.is_some() || !self.all.is_empty() { -1 } else { 20_000 }); }
        }
    }
}

fn main() -> i32 {
    let addr = tnu::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let Some(path) = addr.split(';').find_map(|a| a.strip_prefix("unix:path=")).map(|p| p.split(',').next().unwrap_or("").to_string()) else { eprintln!("tnu-obexd: no session bus"); return 1 };
    let sys = match Bus::connect(dbus::SYSTEM_BUS) { Ok(b) => b, Err(e) => { eprintln!("tnu-obexd: {}", e); return 1 } };
    let bus = match Bus::connect(&path) { Ok(b) => b, Err(e) => { eprintln!("tnu-obexd: {}", e); return 1 } };
    let mut d = D { bus, sys, us: String::new(), all: Vec::new(), last: 0, agent: None, idle: now() };
    d.sys.take_fds = true;
    d.sys.add_match("type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluez'");
    d.bus.add_match("type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'");
    d.register();
    if !d.bus.own(NAME) { eprintln!("tnu-obexd: another program is {}", NAME); return 1; }
    d.run()
}
