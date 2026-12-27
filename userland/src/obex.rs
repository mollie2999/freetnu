//! OBEX 1.5, as far as phones and computers send each other files with it over
//! Bluetooth (Object Push Profile): `Push` sends, `Take` receives. Each has the
//! connection's descriptor (not blocking) and is told when to look at it.
use alloc::{format, string::{String, ToString}, vec, vec::Vec};
use crate::{net, sys};

/// What one packet may have here
const OURS: usize = 32767;
const CONNECT: u8 = 0x80; const DISCONNECT: u8 = 0x81; const PUT: u8 = 2; const GET: u8 = 3; const SETPATH: u8 = 0x85; const ABORT: u8 = 0xFF; const FINAL: u8 = 0x80;
const CONTINUE: u8 = 0x90; const OK: u8 = 0xA0; const BAD: u8 = 0xC0; const FORBIDDEN: u8 = 0xC3; const MISSING: u8 = 0xC4; const BROKEN: u8 = 0xD0; const UNKNOWN: u8 = 0xD1; const FULL: u8 = 0xE0;
// headers
const NAME: u8 = 1; const TYPE: u8 = 0x42; const LENGTH: u8 = 0xC3; const BODY: u8 = 0x48; const END: u8 = 0x49;

fn why(code: u8) -> String {
    String::from(match code & 0x7F { 0x40 | 0x4F => "the device does not take this kind of file", 0x41 | 0x43 => "the device refused it", 0x44 => "the device does not know this", 0x4D | 0x60 | 0x61 => "there is no room for it on the device",
        0x46 => "the device does not accept files", 0x48 => "nobody accepted it on the device", c => return format!("the device ended it (error {:02x})", c) })
}

/// The kind of a file, by its name: a phone takes only what it knows.
pub fn mime(name: &str) -> &'static str {
    let e = name.rsplit_once('.').map(|x| x.1.to_ascii_lowercase()).unwrap_or_default();
    match e.as_str() {
        "jpg" | "jpeg" => "image/jpeg", "png" => "image/png", "gif" => "image/gif", "webp" => "image/webp", "heic" => "image/heic", "svg" => "image/svg+xml", "bmp" => "image/bmp", "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4", "mkv" => "video/x-matroska", "webm" => "video/webm", "mov" => "video/quicktime", "avi" => "video/x-msvideo", "3gp" => "video/3gpp",
        "mp3" => "audio/mpeg", "m4a" | "aac" => "audio/mp4", "ogg" | "opus" => "audio/ogg", "flac" => "audio/flac", "wav" => "audio/x-wav",
        "txt" | "log" | "md" => "text/plain", "html" | "htm" => "text/html", "csv" => "text/csv", "vcf" => "text/x-vcard", "ics" => "text/calendar", "xml" => "text/xml",
        "pdf" => "application/pdf", "zip" => "application/zip", "epub" => "application/epub+zip", "apk" => "application/vnd.android.package-archive", "json" => "application/json",
        "doc" => "application/msword", "xls" => "application/vnd.ms-excel", "ppt" => "application/vnd.ms-powerpoint",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document", "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text", "ods" => "application/vnd.oasis.opendocument.spreadsheet", _ => "application/octet-stream",
    }
}
/// A name from outside as the name of a file: no path, nothing hidden, nothing odd.
pub fn safe_name(n: &str) -> String {
    let n = n.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = n.chars().filter(|c| !c.is_control()).collect();
    s = s.trim().trim_start_matches('.').to_string();
    while s.len() > 200 {
        // (the ending stays)
        let (a, e) = match s.rsplit_once('.') { Some((a, e)) if e.len() < 12 && !a.is_empty() => (a.to_string(), format!(".{}", e)), _ => (s.clone(), String::new()) };
        let mut a = a; a.pop(); s = a + &e;
    }
    if s.is_empty() { String::from("file") } else { s }
}
/// A path in `dir` that is free: `photo.jpg`, `photo (1).jpg`, ...
pub fn free_path(dir: &str, name: &str) -> String {
    let (a, e) = match name.rsplit_once('.') { Some((a, e)) if !a.is_empty() => (a, format!(".{}", e)), _ => (name, String::new()) };
    (0..10_000).map(|i| if i == 0 { crate::fs::join(dir, name) } else { crate::fs::join(dir, &format!("{} ({}){}", a, i, e)) }).find(|p| sys::lstat(p).is_err()).unwrap_or_else(|| crate::fs::join(dir, name))
}

/// Packets over the connection
struct Link { fd: i32, rx: Vec<u8>, tx: Vec<u8>, over: bool }
impl Link {
    fn new(fd: i32) -> Link { sys::fcntl(fd, 4, 0o4000); Link { fd, rx: Vec::new(), tx: Vec::new(), over: false } }
    fn put(&mut self, code: u8, d: &[u8]) { self.tx.push(code); self.tx.extend_from_slice(&((d.len() + 3) as u16).to_be_bytes()); self.tx.extend_from_slice(d); self.flush(); }
    fn flush(&mut self) {
        while !self.tx.is_empty() { let n = net::send(self.fd, &self.tx); if n <= 0 { if n != -11 && n != -4 { self.over = true; self.tx.clear(); } return; } self.tx.drain(..n as usize); }
    }
    /// The next whole packet: its code and what is in it
    fn get(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut b = [0u8; 8192];
        loop {
            if self.rx.len() >= 3 {
                let n = u16::from_be_bytes([self.rx[1], self.rx[2]]) as usize;
                if n < 3 { self.over = true; return None; }
                if self.rx.len() >= n { let p: Vec<u8> = self.rx.drain(..n).collect(); return Some((p[0], p[3..].to_vec())); }
            }
            let n = sys::read(self.fd, &mut b);
            if n <= 0 { if n != -11 && n != -4 { self.over = true; } return None; }
            self.rx.extend_from_slice(&b[..n as usize]);
        }
    }
    fn events(&self) -> u16 { 1 | if self.tx.is_empty() { 0 } else { 4 } }
}

fn bytes(h: u8, d: &[u8]) -> Vec<u8> { let mut v = vec![h]; v.extend_from_slice(&((d.len() + 3) as u16).to_be_bytes()); v.extend_from_slice(d); v }
fn headers(mut b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut v = Vec::new();
    while let Some(h) = b.first() {
        let (skip, n) = match h >> 6 { 0 | 1 => { if b.len() < 3 { break; } (3, u16::from_be_bytes([b[1], b[2]]) as usize) } 2 => (1, 2), _ => (1, 5) };
        let Some(d) = b.get(skip..n).filter(|_| n >= skip) else { break };
        v.push((*h, d));
        b = &b[n..];
    }
    v
}

// ------------------------------------------------------------------ sending

#[derive(PartialEq, Clone, Copy, Debug)]
enum At { Connecting, Ready, Sending(bool), Stopping, Over }
/// What has happened: the connection stands, some of the file is there, all of it, or not
pub enum Sent { Ready, Moved, Done, Failed(String), Closed }

pub struct Push { l: Link, at: At, max: usize, id: Option<[u8; 4]>, file: Option<i32>, pub size: u64, pub done: u64, next: u64, buf: Vec<u8> }
impl Push {
    pub fn new(fd: i32) -> Push {
        let mut l = Link::new(fd);
        let n = (OURS as u16).to_be_bytes();
        l.put(CONNECT, &[0x10, 0, n[0], n[1]]);
        Push { l, at: At::Connecting, max: 255, id: None, file: None, size: 0, done: 0, next: 0, buf: Vec::new() }
    }
    pub fn fd(&self) -> i32 { self.l.fd }
    pub fn events(&self) -> u16 { self.l.events() }
    pub fn ready(&self) -> bool { self.at == At::Ready }
    /// Begin with a file, under this name there.
    pub fn send(&mut self, path: &str, name: &str) -> Result<(), String> {
        if self.at != At::Ready { return Err("another file is under way".into()); }
        let f = sys::open(path, sys::O_RDONLY | 0o2000000 | 0o4000, 0);
        if f < 0 { return Err(format!("{}: {}", path, sys::strerror(f))); }
        let f = f as i32;
        let st = sys::fstat(f).ok().filter(|s| s.mode & 0o170000 == 0o100000);
        let Some(st) = st else { sys::close(f); return Err(format!("{}: not a file", path)) };
        (self.file, self.size, self.done, self.next) = (Some(f), st.size as u64, 0, 0);
        self.buf.clear();
        let mut h = Vec::new();
        if let Some(i) = self.id { h.push(0xCB); h.extend_from_slice(&i); }
        let mut n: Vec<u8> = name.encode_utf16().flat_map(|c| c.to_be_bytes()).collect();
        n.extend_from_slice(&[0, 0]);
        h.extend(bytes(NAME, &n));
        let mut t = mime(name).as_bytes().to_vec(); t.push(0);
        h.extend(bytes(TYPE, &t));
        // (of what is larger than the header can say, nothing is said)
        if self.size <= u32::MAX as u64 { h.push(LENGTH); h.extend_from_slice(&(self.size as u32).to_be_bytes()); }
        self.part(h);
        Ok(())
    }
    /// The next piece; `h`: the headers before it
    fn part(&mut self, mut h: Vec<u8>) {
        let Some(f) = self.file else { return };
        let room = self.max.saturating_sub(h.len() + 6).max(1);
        // one byte more than fits, to know whether this is the last
        while self.buf.len() <= room {
            let mut b = vec![0u8; room + 1 - self.buf.len()];
            let n = sys::read(f, &mut b);
            if n < 0 { return self.stop(); }
            if n == 0 { break; }
            self.buf.extend_from_slice(&b[..n as usize]);
        }
        let last = self.buf.len() <= room;
        let d: Vec<u8> = self.buf.drain(..self.buf.len().min(room)).collect();
        self.next = d.len() as u64;
        h.extend(bytes(if last { END } else { BODY }, &d));
        self.at = At::Sending(last);
        self.l.put(if last { PUT | FINAL } else { PUT }, &h);
    }
    /// Not the rest of this file after all
    pub fn stop(&mut self) { if matches!(self.at, At::Sending(_)) { self.at = At::Stopping; self.l.put(ABORT, &[]); } }
    fn shut(&mut self) { if let Some(f) = self.file.take() { sys::close(f); } }
    pub fn step(&mut self) -> Option<Sent> {
        self.l.flush();
        let Some((code, d)) = self.l.get() else {
            if !self.l.over || self.at == At::Over { return None; }
            // (first the file, then the connection)
            let mid = matches!(self.at, At::Sending(_) | At::Stopping);
            self.shut();
            let first = core::mem::replace(&mut self.at, if mid { At::Ready } else { At::Over }) == At::Connecting;
            return Some(if mid || first { Sent::Failed("the device closed the connection".into()) } else { Sent::Closed });
        };
        match self.at {
            At::Connecting if code == OK && d.len() >= 4 => {
                self.max = (u16::from_be_bytes([d[2], d[3]]) as usize).clamp(255, OURS);
                self.id = headers(&d[4..]).iter().find(|h| h.0 == 0xCB).and_then(|h| h.1.try_into().ok());
                self.at = At::Ready;
                Some(Sent::Ready)
            }
            At::Connecting => { self.at = At::Over; Some(Sent::Failed(why(code))) }
            At::Sending(last) if code == CONTINUE && !last => { self.done += self.next; self.part(Vec::new()); Some(Sent::Moved) }
            At::Sending(true) if code == OK => { self.done += self.next; self.shut(); self.at = At::Ready; Some(Sent::Done) }
            At::Sending(_) => { self.shut(); self.at = At::Ready; Some(Sent::Failed(why(code))) }
            // (what is answered to the piece before comes first; the other answer may be here already)
            At::Stopping if code == CONTINUE => self.step(),
            At::Stopping => { self.shut(); self.at = At::Ready; Some(Sent::Failed("cancelled".into())) }
            _ => self.step(),
        }
    }
    /// Say goodbye, if nothing is under way.
    pub fn close(mut self) { if self.at == At::Ready { self.l.put(DISCONNECT, &[]); let mut b = [0u8; 16]; if sys::readable(self.l.fd, 1000) { sys::read(self.l.fd, &mut b); } } }
}
impl Drop for Push { fn drop(&mut self) { self.shut(); sys::close(self.l.fd); } }

// ------------------------------------------------------------------ receiving

/// A file is offered (say `accept` or `refuse`), some of it is there, all of it, or not
pub enum Got { Offer, Moved, Done(String), Failed(String), Closed }

pub struct Take { l: Link, pub name: String, pub kind: String, pub size: Option<u64>, pub done: u64, file: Option<(i32, String)>, held: Vec<u8>, asked: bool, last: bool, begun: bool, gone: bool }
impl Take {
    pub fn new(fd: i32) -> Take { Take { l: Link::new(fd), name: String::new(), kind: String::new(), size: None, done: 0, file: None, held: Vec::new(), asked: false, last: false, begun: false, gone: false } }
    pub fn fd(&self) -> i32 { self.l.fd }
    pub fn events(&self) -> u16 { if self.asked { 0 } else { self.l.events() } }
    /// Nothing is under way (what the last file was called stays known).
    fn clear(&mut self) { (self.asked, self.last, self.begun) = (false, false, false); self.held.clear(); }
    /// What is there of a file that does not become whole goes.
    fn drop_file(&mut self) { if let Some((f, p)) = self.file.take() { sys::close(f); sys::unlink(&p); } }
    /// The offered file goes to `path`; `new`: only if there is none.
    pub fn accept(&mut self, path: &str, new: bool) -> Option<Got> {
        if !self.asked { return None; }
        self.asked = false;
        // no link is followed: the name is not ours
        let f = sys::open(path, sys::O_WRONLY | sys::O_CREAT | 0o2000000 | sys::O_NOFOLLOW | if new { 0o200 } else { sys::O_TRUNC }, 0o644);
        if f < 0 { self.clear(); self.l.put(BROKEN, &[]); return Some(Got::Failed(format!("{}: {}", path, sys::strerror(f)))); }
        self.file = Some((f as i32, path.to_string()));
        let d = core::mem::take(&mut self.held);
        self.store(&d)
    }
    pub fn refuse(&mut self) { if self.asked { self.clear(); self.l.put(FORBIDDEN, &[]); } }
    fn store(&mut self, d: &[u8]) -> Option<Got> {
        let (f, path) = self.file.clone()?;
        if !crate::io::write_all(f, d) { self.drop_file(); self.clear(); self.l.put(FULL, &[]); return Some(Got::Failed("there is no room for it".into())); }
        self.done += d.len() as u64;
        if !self.last { self.l.put(CONTINUE, &[]); return Some(Got::Moved); }
        self.file = None;
        sys::close(f);
        self.l.put(OK, &[]);
        Some(Got::Done(path))
    }
    pub fn step(&mut self) -> Option<Got> {
        self.l.flush();
        if self.asked { return None; }
        loop {
            let Some((code, d)) = self.l.get() else {
                if !self.l.over || self.gone { return None; }
                let mid = self.file.is_some();
                self.gone = !mid;
                self.drop_file();
                self.clear();
                return Some(if mid { Got::Failed("the device closed the connection".into()) } else { Got::Closed });
            };
            match code {
                CONNECT if d.len() >= 4 => {
                    let n = (OURS as u16).to_be_bytes();
                    let a = [0x10, 0, n[0], n[1]];
                    // (another service, asked for by its name)
                    if headers(&d[4..]).iter().any(|h| h.0 == 0x46) { self.l.put(MISSING, &a); continue; }
                    self.l.put(OK, &a);
                }
                DISCONNECT => self.l.put(OK, &[]),
                ABORT => { let mid = self.file.is_some(); self.drop_file(); self.clear(); self.l.put(OK, &[]); if mid { return Some(Got::Failed("cancelled there".into())); } }
                0x02 | 0x82 => {
                    if !self.begun { self.clear(); (self.name, self.kind, self.size, self.done, self.begun) = (String::new(), String::new(), None, 0, true); }
                    let (mut body, mut end) = (Vec::new(), false);
                    for (h, v) in headers(&d) {
                        match h {
                            NAME => { let u: Vec<u16> = v.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect(); self.name = String::from_utf16_lossy(&u); }
                            TYPE => self.kind = String::from_utf8_lossy(v).trim_end_matches('\0').chars().filter(|c| c.is_ascii_graphic()).take(100).collect(),
                            LENGTH => self.size = v.try_into().ok().map(|b| u32::from_be_bytes(b) as u64),
                            BODY | END => { body.extend_from_slice(v); end |= h == END; }
                            _ => {}
                        }
                    }
                    self.last = code & FINAL != 0;
                    if self.file.is_some() { let r = self.store(&body); if self.last { self.begun = false; } return r; }
                    // (a last packet without an end would be: delete this file)
                    if self.last && !end { self.clear(); self.l.put(BAD, &[]); continue; }
                    if body.is_empty() && !end { self.l.put(CONTINUE, &[]); continue; }
                    self.name = safe_name(&self.name);
                    if self.last { self.begun = false; }
                    (self.held, self.asked) = (body, true);
                    return Some(Got::Offer);
                }
                GET | 0x83 => self.l.put(MISSING, &[]),
                SETPATH => self.l.put(FORBIDDEN, &[]),
                _ => self.l.put(UNKNOWN, &[]),
            }
        }
    }
}
impl Drop for Take { fn drop(&mut self) { self.drop_file(); sys::close(self.l.fd); } }
