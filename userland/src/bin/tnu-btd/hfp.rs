//! Headsets with their microphone: the Hands-Free Profile 1.8, as the audio
//! gateway (the part of a phone). RFCOMM carries the AT commands of the
//! headset; the voice has a link of its own (SCO), whose packets go through
//! the isochronous endpoints of the controller (usb.rs).
//!
//! The sound server gets it in the way of hsphfpd (org.hsphfpd): there is an
//! Endpoint for each headset, which tells its codecs; ConnectAudio makes the
//! voice link and hands a socket to the sound server, one packet each time:
//! 8 kHz samples, or mSBC at 16 kHz.
use crate::dev::Addr;
use crate::hci::now;
use crate::l2cap::RFCOMM;
use crate::Bt;
use alloc::collections::VecDeque;
use tnu::dbus::{as_, asv, o, s, Msg, Val};
use tnu::prelude::*;
use tnu::sys;

/// Our RFCOMM channel, as the service record says
pub const CHANNEL: u8 = 13;
pub const MANAGER: &str = "org.hsphfpd.ApplicationManager"; pub const ENDPOINT: &str = "org.hsphfpd.Endpoint"; const AGENT: &str = "org.hsphfpd.AudioAgent";
const CVSD: u8 = 1; const MSBC: u8 = 2;
/// Bytes a frame of RFCOMM may have here
const FRAME: usize = 667;
// frame types (with the poll bit where it belongs)
const SABM: u8 = 0x3F; const UA: u8 = 0x73; const DM: u8 = 0x1F; const DISC: u8 = 0x53; const UIH: u8 = 0xEF; const UIH_PF: u8 = 0xFF;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Voice { Off, Codec, Linking, Handing, On, Ending }

/// The sound server: its name, its object, and an agent for each codec it knows
pub struct Agent { pub who: String, path: String, codecs: Vec<(String, String)>, asked: u32 }

/// One headset: its multiplexer, the channel of the commands, the voice
pub struct Hf {
    pub h: u16, pub dev: Addr, cid: u16,
    /// who opened the multiplexer: this side
    ours: bool, dlci: u8, open: bool,
    /// the largest frame it takes; frames we may send, frames it may
    size: usize, credits: usize, given: usize, flow: bool, out: VecDeque<Vec<u8>>,
    line: Vec<u8>,
    features: u32, codecs: Vec<u8>, pub ready: bool, codec: u8,
    /// mSBC did not work with it; it is hidden for a moment, so that the sound
    /// server begins anew
    narrow: bool, pub hidden: bool,
    pub voice: Voice, pub sco: Option<u16>, try_: usize, pub sock: Option<i32>, acquire: Option<Msg>, handed: u32, until: u64,
}

/// CRC of GSM 07.10 (reversed 0x07) over the head of a frame
fn fcs(d: &[u8]) -> u8 { let mut c = 0xFFu8; for b in d { c ^= b; for _ in 0..8 { c = if c & 1 != 0 { c >> 1 ^ 0xE0 } else { c >> 1 }; } } 0xFF - c }
fn frame(addr: u8, kind: u8, credits: Option<u8>, d: &[u8]) -> Vec<u8> {
    let mut f = vec![addr, kind];
    if d.len() < 128 { f.push((d.len() as u8) << 1 | 1); } else { f.push((d.len() as u8) << 1); f.push((d.len() >> 7) as u8); }
    let c = if kind & 0xEF == UIH { fcs(&f[..2]) } else { fcs(&f) };
    f.extend(credits);
    f.extend_from_slice(d);
    f.push(c);
    f
}
fn path(a: &Addr) -> String { format!("/hfp{}", crate::bluez::path(a)) }

/// Ways to ask for the voice link, the best first: (latency, voice setting,
/// retransmissions, packet types). Bits from 6 on forbid a type.
const WIDE: [(u16, u16, u8, u16); 2] = [(13, 3, 2, 0x0380), (8, 3, 2, 0x03C8)];
const NARROW: [(u16, u16, u8, u16); 5] = [(10, 0x60, 1, 0x0380), (7, 0x60, 1, 0x0380), (7, 0x60, 1, 0x03C8), (0xFFFF, 0x60, 1, 0x03C4), (0xFFFF, 0x60, 1, 0x03C1)];

impl Bt {
    fn hf(&mut self, h: u16) -> Option<&mut Hf> { self.hfs.iter_mut().find(|x| x.h == h) }
    /// Headsets are of use when a sound server takes their voice.
    pub fn hf_wanted(&self) -> bool { self.hf_agent.is_some() && self.hci.usb.voice() }

    /// Connect to the headset's commands, if it does not do it itself.
    pub fn hf_tick(&mut self) {
        let t = now();
        if self.hf_wanted() {
            let due: Vec<u16> = self.conns.iter().filter(|c| !c.le && c.enc && !c.hf_tried && t > c.since + 2500 && !self.hfs.iter().any(|x| x.h == c.h))
                .filter(|c| self.devs.iter().any(|d| d.conn == Some(c.h) && d.bonded && !d.blocked && d.hfp != 0 && d.pairing.is_none()))
                .filter(|c| !self.streams.iter().any(|x| x.h == c.h && (x.now as u8) < crate::audio::Now::Ready as u8)).map(|c| c.h).collect();
            for h in due { self.hf_connect(h); }
        }
        let late: Vec<u16> = self.hfs.iter().filter(|x| matches!(x.voice, Voice::Codec | Voice::Linking | Voice::Handing) && t > x.until).map(|x| x.h).collect();
        for h in late { self.hf_failed(h, "the headset does not answer"); }
    }
    pub fn hf_connect(&mut self, h: u16) {
        let Some(c) = self.conn(h) else { return };
        c.hf_tried = true;
        if !c.chans.iter().any(|x| x.psm == RFCOMM) { self.l2_open(h, RFCOMM); }
    }
    /// The channel for RFCOMM is open: `out` if we asked for it.
    pub fn hf_opened(&mut self, h: u16, cid: u16, out: bool) {
        let Some(d) = self.dev_of(h) else { return };
        let (dev, ch) = (d.addr, d.hfp);
        if self.hfs.iter().any(|x| x.h == h) { return self.l2_close(h, cid); }
        if let Some(c) = self.conn(h) { c.hf_tried = true; }
        self.hfs.push(Hf { h, dev, cid, ours: out, dlci: if out { ch << 1 } else { 0 }, open: false, size: 127, credits: 0, given: 0, flow: false, out: VecDeque::new(), line: Vec::new(),
            features: 0, codecs: vec![CVSD], ready: false, codec: CVSD, narrow: false, hidden: false, voice: Voice::Off, sco: None, try_: 0, sock: None, acquire: None, handed: 0, until: 0 });
        if out { self.hf_raw(h, frame(3, SABM, None, &[])); }
    }
    pub fn hf_closed(&mut self, h: u16) {
        let Some(i) = self.hfs.iter().position(|x| x.h == h) else { return };
        self.hf_quiet(h, "the headset is gone");
        let x = self.hfs.remove(i);
        if let Some(sco) = x.sco { self.hci.cmd(0x0406, &[sco as u8, (sco >> 8) as u8, 0x13]); self.hci.usb.voice_off(); }
        self.l2_close(h, x.cid);
        self.dirty = true;
    }

    // -------------------------------------------------------------- RFCOMM

    fn hf_raw(&mut self, h: u16, f: Vec<u8>) {
        let Some(cid) = self.hf(h).map(|x| x.cid) else { return };
        if let Some(d) = self.conns.iter().find(|c| c.h == h).and_then(|c| c.chans.iter().find(|x| x.cid == cid)).map(|x| x.dcid) { self.l2_send(h, d, &f); }
    }
    /// A message on the multiplexer's own channel
    fn hf_mux(&mut self, h: u16, kind: u8, cmd: bool, d: &[u8]) {
        let Some(x) = self.hf(h) else { return };
        let mut m = vec![kind | (cmd as u8) << 1 | 1, (d.len() as u8) << 1 | 1];
        m.extend_from_slice(d);
        let a = 1 | (x.ours as u8) << 1;
        self.hf_raw(h, frame(a, UIH, None, &m));
    }
    /// The parameters of the channel, and the first credits
    fn hf_params(&mut self, h: u16, cmd: bool, dlci: u8) {
        let Some(x) = self.hf(h) else { return };
        x.given = 7;
        let cid = x.cid;
        let n = if cmd { FRAME } else { x.size };
        let n = self.conns.iter().find(|c| c.h == h).and_then(|c| c.chans.iter().find(|x| x.cid == cid)).map_or(n, |c| n.min(c.mtu - 5)) as u16;
        self.hf_mux(h, 0x80, cmd, &[dlci, if cmd { 0xF0 } else { 0xE0 }, 7, 0, n as u8, (n >> 8) as u8, 0, 7]);
    }
    fn hf_write(&mut self, h: u16) {
        loop {
            let Some(x) = self.hf(h) else { return };
            if !x.open || (x.flow && x.credits == 0) { return; }
            let Some(d) = x.out.pop_front() else { return };
            if x.flow { x.credits -= 1; }
            let a = 1 | (x.ours as u8) << 1 | x.dlci << 2;
            self.hf_raw(h, frame(a, UIH, None, &d));
        }
    }
    pub fn hf_frame(&mut self, h: u16, d: &[u8]) {
        if d.len() < 4 { return; }
        let (a, kind) = (d[0], d[1]);
        let (n, at) = if d[2] & 1 != 0 { ((d[2] >> 1) as usize, 3) } else { ((d[2] >> 1) as usize | (d[3] as usize) << 7, 4) };
        let head = if kind & 0xEF == UIH { &d[..2] } else { &d[..at] };
        if d[d.len() - 1] != fcs(head) { return; }
        let dlci = a >> 2;
        let Some(x) = self.hf(h) else { return };
        // (a frame that gives credits has them before its data)
        let at = if kind == UIH_PF && dlci != 0 && x.flow { x.credits += d.get(at).copied().unwrap_or(0) as usize; at + 1 } else { at };
        let Some(b) = d.get(at..at + n).filter(|_| at + n < d.len()) else { return };
        match kind {
            SABM => {
                let known = dlci == 0 || (dlci >> 1 == CHANNEL && (dlci & 1 == 1) == x.ours);
                self.hf_raw(h, frame(a, if known { UA } else { DM }, None, &[]));
                if known && dlci != 0 { self.hf_begun(h, dlci); }
            }
            UA if dlci == 0 && x.ours && !x.open => { let n = x.dlci; self.hf_params(h, true, n) }
            UA if dlci == x.dlci && !x.open => self.hf_begun(h, dlci),
            UA => {}
            DM | 0x0F => self.hf_closed(h),
            DISC => { let all = dlci == 0 || dlci == x.dlci; self.hf_raw(h, frame(a, UA, None, &[])); if all { self.hf_closed(h); } }
            UIH | UIH_PF if dlci == 0 => { let b = b.to_vec(); self.hf_control(h, &b) }
            UIH | UIH_PF if dlci == x.dlci && x.open => {
                if !b.is_empty() {
                    x.given = x.given.saturating_sub(1);
                    x.line.extend_from_slice(b);
                    if x.line.len() > 1024 { x.line.clear(); }
                }
                if x.flow && x.given < 4 { x.given += 7; let a = 1 | (x.ours as u8) << 1 | dlci << 2; self.hf_raw(h, frame(a, UIH_PF, Some(7), &[])); }
                self.hf_write(h);
                while let Some(l) = self.hf(h).and_then(|x| { let i = x.line.iter().position(|c| *c == b'\r')?; Some(x.line.drain(..=i).collect::<Vec<u8>>()) }) {
                    let l = String::from_utf8_lossy(&l).trim().to_string();
                    if !l.is_empty() { self.hf_at(h, &l); }
                }
            }
            _ => {}
        }
    }
    /// The channel of the commands is there.
    fn hf_begun(&mut self, h: u16, dlci: u8) {
        let Some(x) = self.hf(h) else { return };
        if x.open { return; }
        (x.dlci, x.open) = (dlci, true);
        self.hf_mux(h, 0xE0, true, &[dlci << 2 | 3, 0x8D]); // ready to send and to receive
        self.hf_write(h);
    }
    fn hf_control(&mut self, h: u16, b: &[u8]) {
        if b.len() < 2 { return; }
        let (kind, cmd, d) = (b[0] & 0xFC, b[0] & 2 != 0, &b[2..]);
        let Some(x) = self.hf(h) else { return };
        match kind {
            0x80 if d.len() >= 8 => {
                x.size = (u16::from_le_bytes([d[4], d[5]]) as usize).clamp(23, FRAME);
                x.flow = d[1] >> 4 == if cmd { 0xF } else { 0xE };
                if x.flow { x.credits = d[7] as usize & 7; }
                if cmd { return self.hf_params(h, false, d[0]); }
                let a = 3 | x.dlci << 2;
                self.hf_raw(h, frame(a, SABM, None, &[]));
            }
            0xE0 if cmd => self.hf_mux(h, 0xE0, false, d),
            0x90 if cmd => { let d = if d.len() == 1 { vec![d[0], 3, 3, 0, 0x11, 0x13, 0, 0] } else { d.to_vec() }; self.hf_mux(h, 0x90, false, &d) } // the speed of a line there is not
            0x50 | 0x20 | 0xA0 | 0x60 if cmd => self.hf_mux(h, kind, false, d),
            0xC0 => {}
            _ if cmd => self.hf_mux(h, 0x10, false, &[b[0]]),
            _ => {}
        }
    }

    // -------------------------------------------------------------- the commands

    fn hf_say(&mut self, h: u16, t: &str) {
        let Some(x) = self.hf(h) else { return };
        let t = format!("\r\n{}\r\n", t);
        for p in t.as_bytes().chunks(x.size) { x.out.push_back(p.to_vec()); }
        self.hf_write(h);
    }
    fn hf_at(&mut self, h: u16, l: &str) {
        let up = l.to_ascii_uppercase();
        let (name, arg) = up.find('=').map_or((up.as_str(), ""), |i| (&up[..i + 1], &up[i + 1..]));
        let nums: Vec<u32> = arg.split(',').filter_map(|t| t.trim().parse().ok()).collect();
        let wide = self.hf_wide();
        let Some(x) = self.hf(h) else { return };
        let mut ok = true;
        match (name, arg) {
            ("AT+BRSF=", _) => {
                x.features = nums.first().copied().unwrap_or(0);
                // refuse a call; HF indicators; choose the codec if it can
                let f = 0x20 | 0x400 | if wide && x.features & 0x80 != 0 { 0x200 } else { 0 };
                self.hf_say(h, &format!("+BRSF: {}", f));
            }
            ("AT+BAC=", _) => { x.codecs = nums.iter().map(|n| *n as u8).collect(); self.dirty = true; }
            ("AT+BCS=", _) => {
                let n = nums.first().copied().unwrap_or(0) as u8;
                self.hf_say(h, "OK");
                return self.hf_codec(h, n);
            }
            ("AT+CIND=", "?") => self.hf_say(h, "+CIND: (\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),(\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"battchg\",(0-5))"),
            ("AT+CIND?", _) => { let on = (x.voice == Voice::On) as u8; self.hf_say(h, &format!("+CIND: 1,{},0,0,5,0,5", on)) }
            ("AT+CMER=", _) => { self.hf_say(h, "OK"); return self.hf_ready(h); }
            ("AT+CHLD=", "?") => self.hf_say(h, "+CHLD: 0"),
            ("AT+BIND=", "?") => self.hf_say(h, "+BIND: (2)"),
            ("AT+BIND?", _) => self.hf_say(h, "+BIND: 2,1"),
            ("AT+BIEV=", _) => if let [2, v @ 0..=100, ..] = nums[..] { self.hf_battery(h, v as u8); },
            ("AT+XAPL=", _) => self.hf_say(h, "+XAPL=iPhone,2"),
            ("AT+IPHONEACCEV=", _) => for p in nums.get(1..).unwrap_or(&[]).chunks_exact(2) { if p[0] == 1 && p[1] <= 9 { self.hf_battery(h, (p[1] as u8 + 1) * 10); } },
            ("AT+COPS?", _) => self.hf_say(h, "+COPS: 0"),
            ("AT+BIND=" | "AT+BIA=" | "AT+NREC=" | "AT+CLIP=" | "AT+CCWA=" | "AT+CMEE=" | "AT+VGS=" | "AT+VGM=" | "AT+COPS=" | "AT+CNUM" | "AT+CLCC" | "AT", _) => {}
            // no calls to take, make or end; a voice link begins when a program wants it
            _ => ok = false,
        }
        self.hf_say(h, if ok { "OK" } else { "ERROR" });
    }
    fn hf_battery(&mut self, h: u16, v: u8) { if let Some(d) = self.dev_of(h) { d.battery = Some(v); self.dirty = true; } }
    /// mSBC goes if the controller can.
    fn hf_wide(&self) -> bool { self.hci.wide }
    fn hf_msbc(&self, x: &Hf) -> bool { self.hf_wide() && !x.narrow && x.features & 0x80 != 0 && x.codecs.contains(&MSBC) }

    fn hf_ready(&mut self, h: u16) {
        let Some(x) = self.hf(h).filter(|x| !x.ready) else { return };
        x.ready = true;
        if let Some(d) = self.dev_of(h) { sys::klog(&format!("tnu-btd: {} has a microphone", d.alias())); }
        self.dirty = true;
        self.connected_ok(h);
    }

    // -------------------------------------------------------------- the sound server

    /// The headsets, as they are on the bus
    pub fn hf_objects(&self) -> Vec<(String, crate::bluez::Props)> {
        self.hfs.iter().filter(|x| x.ready && !x.hidden && self.hf_agent.is_some()).map(|x| (path(&x.dev), vec![("RemoteAddress", s(&crate::dev::show(&x.dev))), ("LocalAddress", s(&crate::dev::show(&self.hci.addr))),
            ("Profile", s("handsfree")), ("Role", s("client")), ("Version", s("1.8")), ("Connected", Val::B(true)), ("AudioCodecs", if self.hf_msbc(x) { as_(&["CVSD", "mSBC"]) } else { as_(&["CVSD"]) })])).collect()
    }
    pub fn hf_call(&mut self, m: Msg) {
        let a = m.args();
        let arg = |i: usize| a.get(i).and_then(|x| x.str()).unwrap_or("").to_string();
        match (m.iface.as_str(), m.member.as_str()) {
            (MANAGER, "RegisterApplication") => {
                if self.hf_agent.as_ref().is_some_and(|x| x.who != m.sender) { return self.dbus_error(&m, "org.hsphfpd.Error.AlreadyExists", "another sound server has the headsets"); }
                self.ok(&m, &[]);
                // which codecs, and under which name each
                let Some(b) = self.bus.as_mut() else { return };
                let asked = b.call(&m.sender, &arg(0), "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &[]);
                self.hf_agent = Some(Agent { who: m.sender.clone(), path: arg(0), codecs: Vec::new(), asked });
                for c in &mut self.conns { c.hf_tried = false; }
                self.dirty = true;
            }
            (MANAGER, "UnregisterApplication") => { if self.hf_agent.as_ref().is_some_and(|x| x.who == m.sender && x.path == arg(0)) { self.hf_agent_left(); } self.ok(&m, &[]) }
            (ENDPOINT, "ConnectAudio") => {
                let wide = arg(0) == "mSBC";
                let known = self.hf_agent.as_ref().is_some_and(|x| x.codecs.iter().any(|c| c.0 == if wide { "mSBC" } else { "PCM_s16le_8kHz" }));
                let Some(i) = self.hfs.iter().position(|x| x.ready && path(&x.dev) == m.path) else { return self.dbus_error(&m, "org.hsphfpd.Error.NotConnected", "no such headset") };
                if !known || (wide && !self.hf_msbc(&self.hfs[i])) { return self.dbus_error(&m, "org.hsphfpd.Error.NotSupported", "not with this codec"); }
                let x = &mut self.hfs[i];
                if x.acquire.is_some() || !matches!(x.voice, Voice::Off | Voice::Ending) { return self.dbus_error(&m, "org.hsphfpd.Error.InProgress", "the voice link is in use"); }
                x.codec = if wide { MSBC } else { CVSD };
                x.acquire = Some(m);
                // (or as soon as the link before this one is taken down)
                if x.voice == Voice::Off { let h = x.h; self.hf_voice(h); }
            }
            _ => self.dbus_error(&m, "org.freedesktop.DBus.Error.UnknownMethod", &format!("no method {}.{} here", m.iface, m.member)),
        }
    }
    /// An answer of the sound server: true if it was to a question from here
    pub fn hf_reply(&mut self, m: &Msg) -> bool {
        let ok = m.kind == tnu::dbus::RETURN;
        if let Some(a) = self.hf_agent.as_mut().filter(|a| a.asked == m.reply_to && a.asked != 0) {
            a.asked = 0;
            for e in m.args().first().map(|x| x.items().to_vec()).unwrap_or_default() {
                let Val::E(p, ifs) = &e else { continue };
                if let (Some(p), Some(c)) = (p.str(), ifs.get(AGENT).and_then(|x| x.get("AgentCodec")).and_then(|x| x.str())) { a.codecs.push((c.to_string(), p.to_string())); }
            }
            return true;
        }
        let Some(h) = self.hfs.iter().find(|x| x.handed == m.reply_to && x.handed != 0).map(|x| x.h) else { return false };
        let to = self.hf_agent_for(h);
        let Some(x) = self.hf(h) else { return true };
        x.handed = 0;
        if x.voice != Voice::Handing { return true; }
        if !ok { self.hf_failed(h, "the sound server does not take it"); return true; }
        x.voice = Voice::On;
        let t = format!("{}/audio", path(&x.dev));
        if let (Some(m), Some((who, at))) = (x.acquire.take(), to) { self.ok(&m, &[o(&t), s(&who), o(&at)]); }
        // the headset shows a call, as it does for one of a program on a phone
        self.hf_say(h, "+CIEV: 2,1");
        true
    }
    /// Who takes the voice of this headset in the codec it has now
    fn hf_agent_for(&self, h: u16) -> Option<(String, String)> {
        let c = if self.hfs.iter().find(|x| x.h == h)?.codec == MSBC { "mSBC" } else { "PCM_s16le_8kHz" };
        let a = self.hf_agent.as_ref()?;
        Some((a.who.clone(), a.codecs.iter().find(|x| x.0 == c)?.1.clone()))
    }
    pub fn hf_agent_left(&mut self) {
        self.hf_agent = None;
        self.dirty = true;
        let v: Vec<u16> = self.hfs.iter().map(|x| x.h).collect();
        for h in v { self.hf_quiet(h, "the sound server is gone"); self.hf_release(h); }
    }

    // -------------------------------------------------------------- the voice

    /// Someone wants to talk: first both agree on the codec, if there was a choice.
    fn hf_voice(&mut self, h: u16) {
        let wide = self.hf_wide();
        // (there is one set of endpoints for it)
        if self.hfs.iter().any(|x| x.h != h && x.voice != Voice::Off) { return self.hf_failed(h, "another headset is in use"); }
        let Some(x) = self.hf(h) else { return };
        x.until = now() + 6000;
        x.try_ = 0;
        if wide && x.features & 0x80 != 0 { x.voice = Voice::Codec; let t = format!("+BCS: {}", x.codec); self.hf_say(h, &t); } else { self.hf_link(h); }
    }
    fn hf_codec(&mut self, h: u16, n: u8) {
        let Some(x) = self.hf(h) else { return };
        if x.voice != Voice::Codec { return; }
        if n != x.codec { return self.hf_failed(h, "the headset wants another codec"); }
        self.hf_link(h);
    }
    /// Ask for the voice link, in the next way there is.
    fn hf_link(&mut self, h: u16) {
        let Some(x) = self.hf(h) else { return };
        let ways: &[(u16, u16, u8, u16)] = if x.codec == MSBC { &WIDE } else { &NARROW };
        let Some(&(latency, setting, effort, packets)) = ways.get(x.try_) else { return self.hf_failed(h, "no voice link comes about") };
        x.try_ += 1;
        x.voice = Voice::Linking;
        let mut p = h.to_le_bytes().to_vec();
        for v in [8000u32, 8000] { p.extend_from_slice(&v.to_le_bytes()); }
        p.extend_from_slice(&latency.to_le_bytes()); p.extend_from_slice(&setting.to_le_bytes()); p.push(effort); p.extend_from_slice(&packets.to_le_bytes());
        self.hci.cmd(0x0428, &p);
    }
    /// What became of it: the link's number, or an error
    pub fn hf_linked(&mut self, a: &Addr, res: Result<u16, u8>) {
        let Some(i) = self.hfs.iter().position(|x| x.dev == *a) else { if let Ok(sco) = res { self.drop_link(sco); } return };
        let h = self.hfs[i].h;
        match (res, self.hfs[i].voice) {
            (Ok(sco), Voice::Linking) => {
                let codec = self.hfs[i].codec;
                self.hfs[i].sco = Some(sco);
                if let Err(e) = self.hci.usb.voice_on(sco, codec == MSBC, self.hci.sco) { sys::klog(&format!("tnu-btd: the voice link: {}", e)); return self.hf_failed(h, "the controller's voice endpoints do not work"); }
                let mut f = [0i32; 2];
                // SOCK_SEQPACKET: one write is one packet
                if unsafe { sys::syscall6(53, 1, 5 | 0o4000 | 0o2000000, 0, f.as_mut_ptr() as u64, 0, 0) } < 0 { return self.hf_failed(h, "no socket"); }
                let to = self.hf_agent_for(h);
                let x = &mut self.hfs[i];
                x.sock = Some(f[0]);
                let t = path(&x.dev);
                let props = vec![("Endpoint", o(&t)), ("Name", s("tnu")), ("AirCodec", s(if codec == MSBC { "mSBC" } else { "CVSD" })), ("RxVolumeControl", s("none")), ("TxVolumeControl", s("none")), ("MTU", Val::Q(self.hci.sco.clamp(60, 255) as u16))];
                if let (Some((who, at)), Some(b)) = (to, self.bus.as_mut()) {
                    x.voice = Voice::Handing;
                    x.handed = b.call_fd(&who, &at, AGENT, "NewConnection", &[o(&format!("{}/audio", t)), Val::H(0), asv(props)], Some(f[1]));
                }
                sys::close(f[1]);
            }
            (Ok(sco), _) => self.drop_link(sco),
            (Err(_), Voice::Linking) => self.hf_link(h),
            (Err(_), _) => {}
        }
    }
    /// It does not work out, or is over: whoever waits is told, the socket closes.
    fn hf_quiet(&mut self, h: u16, why: &str) {
        let Some(x) = self.hf(h) else { return };
        let (m, f) = (x.acquire.take(), x.sock.take());
        if let Some(f) = f { sys::close(f); }
        if let Some(m) = m { self.dbus_error(&m, "org.hsphfpd.Error.Failed", why); }
    }
    fn hf_failed(&mut self, h: u16, why: &str) {
        sys::klog(&format!("tnu-btd: no voice from the headset: {}", why));
        // the next time without mSBC
        if let Some(x) = self.hf(h) { if x.codec == MSBC && matches!(x.voice, Voice::Codec | Voice::Linking) { (x.narrow, x.hidden) = (true, true); } }
        self.dirty = true;
        self.hf_quiet(h, why);
        self.hf_release(h);
    }
    fn hf_release(&mut self, h: u16) {
        let Some(x) = self.hf(h) else { return };
        let was = x.voice;
        match x.sco { Some(sco) => { x.voice = Voice::Ending; if was != Voice::Ending { self.drop_link(sco); } } None => x.voice = Voice::Off }
        self.hci.usb.voice_off();
        if was == Voice::On { self.hf_say(h, "+CIEV: 2,0"); }
    }
    /// A link has ended; true if it was the voice of a headset.
    pub fn hf_unlinked(&mut self, sco: u16) -> bool {
        let Some(h) = self.hfs.iter().find(|x| x.sco == Some(sco)).map(|x| x.h) else { return false };
        let was = self.hf(h).map(|x| { x.sco = None; core::mem::replace(&mut x.voice, Voice::Off) });
        self.hci.usb.voice_off();
        if was == Some(Voice::Ending) && self.hf(h).is_some_and(|x| x.acquire.is_some()) { self.hf_voice(h); return true; }
        self.hf_quiet(h, "the headset ended it");
        // (the sound server does not look after a link that ends by itself: it gets a new headset)
        if was == Some(Voice::On) { self.hf_say(h, "+CIEV: 2,0"); if let Some(x) = self.hf(h) { x.hidden = true; } self.dirty = true; }
        true
    }
    /// What the headset's microphone hears
    pub fn hf_heard(&mut self, d: &[u8]) {
        let h = u16::from_le_bytes([d[0], d[1]]) & 0xFFF;
        if let Some(f) = self.hfs.iter().find(|x| x.sco == Some(h)).and_then(|x| x.sock) { sys::write(f, &d[3..]); }
    }
    /// What it shall play
    pub fn hf_pump(&mut self) {
        let Some((h, f, sco)) = self.hfs.iter().find_map(|x| Some((x.h, x.sock?, x.sco?))) else { return };
        let mut b = [0u8; 1024];
        loop {
            let n = sys::read(f, &mut b);
            if n == -11 || n == -4 { return; }
            if n <= 0 { self.hf_quiet(h, ""); return self.hf_release(h); }
            for p in b[..n as usize].chunks(self.hci.sco.clamp(24, 255)) { self.hci.usb.say(sco, p); }
        }
    }
}
