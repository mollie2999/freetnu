//! RFCOMM (TS 07.10): serial lines over one L2CAP channel to a device. A line
//! belongs to the headset's commands (hfp.rs) or to a program (profile.rs).
use crate::l2cap::RFCOMM;
use crate::Bt;
use alloc::collections::VecDeque;
use tnu::prelude::*;

/// Bytes a frame may have here
const FRAME: usize = 667;
/// Frames the other side may send before it hears of more
const GIVEN: usize = 7;
// frame types (with the poll bit where it belongs)
const SABM: u8 = 0x3F; const UA: u8 = 0x73; const DM: u8 = 0x1F; const DISC: u8 = 0x53; const UIH: u8 = 0xEF; const UIH_PF: u8 = 0xFF;

/// Whose line it is
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum What { Hands, Prog(u32) }

pub struct Line {
    pub dlci: u8, pub what: Option<What>, pub open: bool,
    /// we want it: the server's channel there
    want: u8,
    /// the largest frame it takes; frames we may send, frames it may
    size: usize, credits: usize, given: usize, flow: bool, out: VecDeque<Vec<u8>>,
    /// its data has nowhere to go for now: no more credits
    pub full: bool,
    /// closed here as soon as all is sent
    last: bool,
}
impl Line {
    fn new(dlci: u8) -> Line { Line { dlci, what: None, open: false, want: 0, size: 127, credits: 0, given: 0, flow: false, out: VecDeque::new(), full: false, last: false } }
    /// There is room for more to send.
    pub fn room(&self) -> bool { self.open && self.out.len() < 4 }
}

/// All lines of one device: `ours` if this side opened the channel (`cid` 0: not yet)
pub struct Mux { pub h: u16, pub cid: u16, ours: bool, up: bool, pub lines: Vec<Line> }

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

impl Bt {
    fn mux(&mut self, h: u16) -> Option<&mut Mux> { self.muxes.iter_mut().find(|m| m.h == h) }
    pub fn line(&mut self, h: u16, dlci: u8) -> Option<&mut Line> { self.mux(h)?.lines.iter_mut().find(|l| l.dlci == dlci) }
    pub fn rf_has(&self, h: u16, w: What) -> bool { self.muxes.iter().any(|m| m.h == h && m.lines.iter().any(|l| l.what == Some(w))) }

    /// Ask for a line to a server there.
    pub fn rf_open(&mut self, h: u16, channel: u8, what: What) {
        if self.mux(h).is_none() { self.muxes.push(Mux { h, cid: 0, ours: false, up: false, lines: Vec::new() }); self.l2_open(h, RFCOMM); }
        let Some(m) = self.mux(h) else { return };
        let mut l = Line::new(0);
        (l.want, l.what) = (channel, Some(what));
        m.lines.push(l);
        self.rf_start(h);
    }
    /// The lines that have waited for the multiplexer
    fn rf_start(&mut self, h: u16) {
        let Some(m) = self.mux(h).filter(|m| m.up) else { return };
        let side = !m.ours as u8;
        let mut go = Vec::new();
        for i in 0..m.lines.len() {
            if m.lines[i].dlci != 0 { continue; }
            let d = m.lines[i].want << 1 | side;
            // (one line to a server at a time)
            if m.lines.iter().any(|l| l.dlci == d) { continue; }
            m.lines[i].dlci = d;
            go.push(d);
        }
        for d in go { self.rf_params(h, true, d); }
    }
    /// The channel for RFCOMM is open: `out` if we asked for it.
    pub fn rf_channel(&mut self, h: u16, cid: u16, out: bool) {
        if self.mux(h).is_none() { self.muxes.push(Mux { h, cid: 0, ours: false, up: false, lines: Vec::new() }); }
        let Some(m) = self.mux(h) else { return };
        // both began at once: one is enough
        if m.cid != 0 { return self.l2_close(h, cid); }
        (m.cid, m.ours) = (cid, out);
        if out { self.rf_raw(h, frame(3, SABM, None, &[])); }
    }
    /// The channel, or the link, is gone, and all lines with it.
    pub fn rf_gone(&mut self, h: u16) {
        let Some(i) = self.muxes.iter().position(|m| m.h == h) else { return };
        let m = self.muxes.remove(i);
        for l in m.lines { self.rf_over(h, l.dlci, l.what); }
        self.l2_close(h, m.cid);
    }
    fn rf_over(&mut self, h: u16, dlci: u8, what: Option<What>) {
        match what { Some(What::Hands) => self.hf_closed(h), Some(What::Prog(id)) => self.prog_closed(id, dlci != 0), None => {} }
    }
    /// End a line when the other side has all of it (or can take no more).
    pub fn rf_end(&mut self, h: u16, dlci: u8) {
        if let Some(x) = self.line(h, dlci) { x.last = true; x.what = None; self.rf_write(h, dlci); }
    }
    /// End a line from this side.
    pub fn rf_close(&mut self, h: u16, dlci: u8) {
        let Some(m) = self.mux(h) else { return };
        let Some(i) = m.lines.iter().position(|l| l.dlci == dlci) else { return };
        let (a, l) = (1 | (m.ours as u8) << 1 | dlci << 2, m.lines.remove(i));
        if dlci != 0 { self.rf_raw(h, frame(a, DISC, None, &[])); }
        self.rf_over(h, dlci, l.what);
        self.rf_idle(h);
    }
    /// The last line is gone: so is the reason for the channel.
    fn rf_idle(&mut self, h: u16) { if self.mux(h).is_some_and(|m| m.lines.is_empty() && m.ours) { self.rf_gone(h); } }

    fn rf_raw(&mut self, h: u16, f: Vec<u8>) {
        let Some(cid) = self.mux(h).map(|x| x.cid) else { return };
        if let Some(d) = self.conns.iter().find(|c| c.h == h).and_then(|c| c.chans.iter().find(|x| x.cid == cid)).map(|x| x.dcid) { self.l2_send(h, d, &f); }
    }
    /// A message on the multiplexer's own channel
    fn rf_mux(&mut self, h: u16, kind: u8, cmd: bool, d: &[u8]) {
        let Some(x) = self.mux(h) else { return };
        let mut m = vec![kind | (cmd as u8) << 1 | 1, (d.len() as u8) << 1 | 1];
        m.extend_from_slice(d);
        let a = 1 | (x.ours as u8) << 1;
        self.rf_raw(h, frame(a, UIH, None, &m));
    }
    /// The parameters of a line, and the first credits
    fn rf_params(&mut self, h: u16, cmd: bool, dlci: u8) {
        let Some(m) = self.mux(h) else { return };
        let cid = m.cid;
        let Some(x) = m.lines.iter_mut().find(|l| l.dlci == dlci) else { return };
        x.given = GIVEN;
        let n = if cmd { FRAME } else { x.size };
        let n = self.conns.iter().find(|c| c.h == h).and_then(|c| c.chans.iter().find(|x| x.cid == cid)).map_or(n, |c| n.min(c.mtu - 5)) as u16;
        self.rf_mux(h, 0x80, cmd, &[dlci, if cmd { 0xF0 } else { 0xE0 }, 7, 0, n as u8, (n >> 8) as u8, 0, GIVEN as u8]);
    }
    pub fn rf_send(&mut self, h: u16, dlci: u8, d: &[u8]) {
        let Some(x) = self.line(h, dlci) else { return };
        for p in d.chunks(x.size) { x.out.push_back(p.to_vec()); }
        self.rf_write(h, dlci);
    }
    fn rf_write(&mut self, h: u16, dlci: u8) {
        loop {
            let Some(m) = self.mux(h) else { return };
            let a = 1 | (m.ours as u8) << 1 | dlci << 2;
            let Some(x) = m.lines.iter_mut().find(|l| l.dlci == dlci) else { return };
            if !x.open || (x.flow && x.credits == 0) { return; }
            let last = x.last;
            let Some(d) = x.out.pop_front() else { if last { self.rf_close(h, dlci); } return };
            if x.flow { x.credits -= 1; }
            self.rf_raw(h, frame(a, UIH, None, &d));
        }
    }
    /// It may send more, if what came has found its place.
    pub fn rf_more(&mut self, h: u16, dlci: u8) {
        let Some(m) = self.mux(h) else { return };
        let a = 1 | (m.ours as u8) << 1 | dlci << 2;
        let Some(x) = m.lines.iter_mut().find(|l| l.dlci == dlci) else { return };
        if x.flow && x.open && !x.full && x.given < 4 { x.given += GIVEN; self.rf_raw(h, frame(a, UIH_PF, Some(GIVEN as u8), &[])); }
    }
    pub fn rf_frame(&mut self, h: u16, d: &[u8]) {
        if d.len() < 4 { return; }
        let (a, kind) = (d[0], d[1]);
        let (n, at) = if d[2] & 1 != 0 { ((d[2] >> 1) as usize, 3) } else { ((d[2] >> 1) as usize | (d[3] as usize) << 7, 4) };
        let head = if kind & 0xEF == UIH { &d[..2] } else { &d[..at] };
        if d[d.len() - 1] != fcs(head) { return; }
        let dlci = a >> 2;
        let Some(m) = self.mux(h) else { return };
        let ours = m.ours;
        // (a frame that gives credits has them before its data)
        let mut at = at;
        if kind == UIH_PF && dlci != 0 { if let Some(x) = m.lines.iter_mut().find(|l| l.dlci == dlci && l.flow) { x.credits += d.get(at).copied().unwrap_or(0) as usize; at += 1; } }
        let Some(b) = d.get(at..at + n).filter(|_| at + n < d.len()) else { return };
        match kind {
            SABM if dlci == 0 => { m.up = true; self.rf_raw(h, frame(a, UA, None, &[])); self.rf_start(h); }
            SABM => {
                // what is open already, or a server of ours
                if self.line(h, dlci).is_some_and(|x| x.open) { return self.rf_raw(h, frame(a, UA, None, &[])); }
                let what = if (dlci & 1 == 1) == ours { self.rf_server(h, dlci >> 1) } else { None };
                self.rf_raw(h, frame(a, if what.is_some() { UA } else { DM }, None, &[]));
                let Some(m) = self.mux(h) else { return };
                if what.is_none() { return m.lines.retain(|l| l.dlci != dlci); }
                if !m.lines.iter().any(|l| l.dlci == dlci) { m.lines.push(Line::new(dlci)); }
                if let Some(x) = self.line(h, dlci) { x.what = what; }
                self.rf_begun(h, dlci);
            }
            UA if dlci == 0 => if ours && !m.up { m.up = true; self.rf_start(h); },
            UA => if self.line(h, dlci).is_some_and(|x| !x.open && x.want != 0) { self.rf_begun(h, dlci) },
            DM | 0x0F | DISC => {
                if kind == DISC { self.rf_raw(h, frame(a, UA, None, &[])); }
                if dlci == 0 { return self.rf_gone(h); }
                let Some(m) = self.mux(h) else { return };
                let Some(i) = m.lines.iter().position(|l| l.dlci == dlci) else { return };
                let l = m.lines.remove(i);
                self.rf_over(h, dlci, l.what);
                self.rf_idle(h);
            }
            UIH | UIH_PF if dlci == 0 => { let b = b.to_vec(); self.rf_control(h, &b) }
            UIH | UIH_PF => {
                let Some(x) = self.line(h, dlci).filter(|x| x.open) else { return };
                if !b.is_empty() { x.given = x.given.saturating_sub(1); }
                match x.what { Some(What::Hands) => self.hf_data(h, b), Some(What::Prog(id)) if !b.is_empty() => self.prog_data(id, b), _ => {} }
                self.rf_more(h, dlci);
                self.rf_write(h, dlci);
            }
            _ => {}
        }
    }
    /// Who answers at a channel here.
    fn rf_server(&mut self, h: u16, ch: u8) -> Option<What> {
        if ch == crate::hfp::CHANNEL { return (self.hf_wanted() && !self.rf_has(h, What::Hands)).then_some(What::Hands); }
        self.prog_called(h, ch).map(What::Prog)
    }
    /// The line is there.
    fn rf_begun(&mut self, h: u16, dlci: u8) {
        let Some(x) = self.line(h, dlci) else { return };
        x.open = true;
        let what = x.what;
        self.rf_mux(h, 0xE0, true, &[dlci << 2 | 3, 0x8D]); // ready to send and to receive
        match what { Some(What::Hands) => self.hf_opened(h, dlci), Some(What::Prog(id)) => self.prog_opened(id, h, dlci), None => {} }
        self.rf_write(h, dlci);
    }
    fn rf_control(&mut self, h: u16, b: &[u8]) {
        if b.len() < 2 { return; }
        let (kind, cmd, d) = (b[0] & 0xFC, b[0] & 2 != 0, &b[2..]);
        let Some(m) = self.mux(h) else { return };
        match kind {
            0x80 if d.len() >= 8 && d[0] >> 1 != 0 => {
                let ours = m.ours;
                if cmd && !m.lines.iter().any(|l| l.dlci == d[0]) { m.lines.push(Line::new(d[0])); }
                let Some(x) = m.lines.iter_mut().find(|l| l.dlci == d[0]) else { return };
                x.size = (u16::from_le_bytes([d[4], d[5]]) as usize).clamp(23, FRAME);
                x.flow = d[1] >> 4 == if cmd { 0xF } else { 0xE };
                if x.flow && !x.open { x.credits = d[7] as usize & 7; }
                if cmd { return self.rf_params(h, false, d[0]); }
                self.rf_raw(h, frame(1 | (ours as u8) << 1 | d[0] << 2, SABM, None, &[]));
            }
            0xE0 if cmd => self.rf_mux(h, 0xE0, false, d),
            0x90 if cmd => { let d = if d.len() == 1 { vec![d[0], 3, 3, 0, 0x11, 0x13, 0, 0] } else { d.to_vec() }; self.rf_mux(h, 0x90, false, &d) } // the speed of a line there is not
            0x50 | 0x20 | 0xA0 | 0x60 if cmd => self.rf_mux(h, kind, false, d),
            0xC0 => {}
            _ if cmd => self.rf_mux(h, 0x10, false, &[b[0]]),
            _ => {}
        }
    }
}
