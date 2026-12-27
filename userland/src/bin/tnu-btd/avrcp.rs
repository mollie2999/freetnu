//! The buttons of headphones: AVRCP over AVCTP, this side being the player
//! ("target"). What is pressed there becomes a key of a keyboard with media
//! keys, so it goes to whatever the desktop has them do. The device is told
//! whether something plays, for the lights and the button that does both.
//!
//! Its volume is its own: this side does not set it (no absolute volume).
use crate::audio::Now;
use crate::hci::now;
use crate::l2cap::AVCTP;
use crate::Bt;
use tnu::prelude::*;
use tnu::sys;

const PID: [u8; 2] = [0x11, 0x0E];
/// The Bluetooth SIG, whose commands ("vendor dependent") these are
const SIG: [u8; 3] = [0, 0x19, 0x58];
/// Answers
const NOT_THERE: u8 = 8; const ACCEPTED: u8 = 9; const REJECTED: u8 = 10; const STABLE: u8 = 12; const CHANGED: u8 = 13; const INTERIM: u8 = 15;
/// What it can be told of when it happens: playing or not, another title
const EVENTS: [u8; 2] = [1, 2];

/// Consumer control, one 16 bit usage at a time
const KEYS: [u8; 23] = [5, 0x0C, 9, 1, 0xA1, 1, 0x15, 0, 0x26, 0xFF, 3, 0x19, 0, 0x2A, 0xFF, 3, 0x75, 0x10, 0x95, 1, 0x81, 0, 0xC0];

/// The buttons of one device
pub struct Remote {
    h: u16, uhid: Option<i32>, asked: bool,
    /// the button that is down, and until when it is believed
    down: u8, until: u64,
    /// who wants to know when it plays or stops: the channel and the transaction; what it knows
    wants: Option<(u16, u8)>, told: u8,
}

fn usage(op: u8) -> u16 {
    match op { 0x41 => 0xE9, 0x42 => 0xEA, 0x43 => 0xE2, 0x44 => 0xB0, 0x45 => 0xB7, 0x46 => 0xB1, 0x48 => 0xB4, 0x49 => 0xB3, 0x4B => 0xB5, 0x4C => 0xB6, _ => 0 }
}

impl Bt {
    fn remote(&mut self, h: u16) -> Option<&mut Remote> { self.remotes.iter_mut().find(|r| r.h == h) }
    fn playing(&self, h: u16) -> bool { self.streams.iter().any(|s| s.h == h && s.now == Now::Playing) }

    /// Headphones that have buttons and do not connect them by themselves;
    /// buttons that were never let go; news for who asked.
    pub fn remote_tick(&mut self) {
        let t = now();
        let due: Vec<u16> = self.streams.iter().filter(|s| s.now as u8 >= Now::Ready as u8 && t > s.ready + 1500).map(|s| s.h)
            .filter(|h| self.conns.iter().any(|c| c.h == *h && !c.chans.iter().any(|x| x.psm == AVCTP)) && !self.remotes.iter().any(|r| r.h == *h && r.asked))
            .filter(|h| self.devs.iter().any(|d| d.conn == Some(*h) && d.bonded && (d.has(0x110E) || d.has(0x110F)))).collect();
        for h in due { self.remote_new(h).asked = true; self.l2_open(h, AVCTP); }
        for h in self.remotes.iter().filter(|r| r.down != 0 && t > r.until).map(|r| r.h).collect::<Vec<_>>() { self.press(h, 0); }
        for h in self.remotes.iter().filter(|r| r.wants.is_some()).map(|r| r.h).collect::<Vec<_>>() {
            let now = self.play_state(h);
            let Some(r) = self.remote(h) else { continue };
            if r.told == now { continue; }
            r.told = now;
            if let Some((cid, tid)) = r.wants.take() { self.avrcp(h, cid, tid, CHANGED, 0x31, &[1, now]); }
        }
    }
    /// 0 nothing was played yet, 1 it plays, 2 it waits
    fn play_state(&mut self, h: u16) -> u8 { if self.playing(h) { 1 } else if self.remote(h).is_some_and(|r| r.told != 0) { 2 } else { 0 } }

    fn remote_new(&mut self, h: u16) -> &mut Remote {
        let i = self.remotes.iter().position(|r| r.h == h).unwrap_or_else(|| { self.remotes.push(Remote { h, uhid: None, asked: false, down: 0, until: 0, wants: None, told: 0 }); self.remotes.len() - 1 });
        &mut self.remotes[i]
    }
    pub fn remote_opened(&mut self, h: u16) { self.remote_new(h); }
    /// The channel is gone, or did not come about (it is not tried again).
    pub fn remote_closed(&mut self, h: u16) {
        if self.chan(h, AVCTP).is_some() { return; }
        self.press(h, 0);
        if let Some(r) = self.remote(h) { r.asked = true; r.wants = None; if let Some(f) = r.uhid.take() { sys::close(f); } }
    }
    pub fn remote_gone(&mut self, h: u16) { self.remote_closed(h); self.remotes.retain(|r| r.h != h); }

    fn press(&mut self, h: u16, op: u8) {
        let Some(r) = self.remote(h) else { return };
        if op == r.down { r.until = now() + 2000; return; }
        (r.down, r.until) = (op, now() + 2000);
        if r.uhid.is_none() {
            if op == 0 { return; }
            // (the keyboard comes with the first button that is pressed)
            let Some((name, addr)) = self.dev_of(h).map(|d| (d.alias(), d.addr)) else { return };
            let f = self.uhid(&format!("{} (buttons)", name), &addr, (0, 0, 0), &KEYS);
            if let Some(r) = self.remote(h) { r.uhid = f; }
        }
        if let Some(f) = self.remote(h).and_then(|r| r.uhid) { crate::uhid_input(f, &usage(op).to_le_bytes()); }
    }

    fn avctp_send(&mut self, h: u16, cid: u16, tid: u8, d: &[u8]) {
        let Some(to) = self.conns.iter().find(|c| c.h == h).and_then(|c| c.chans.iter().find(|x| x.cid == cid)).map(|x| x.dcid) else { return };
        let mut p = vec![tid << 4 | 2, PID[0], PID[1]];
        p.extend_from_slice(d);
        self.l2_send(h, to, &p);
    }
    /// An answer to one of the SIG's commands
    fn avrcp(&mut self, h: u16, cid: u16, tid: u8, kind: u8, pdu: u8, d: &[u8]) {
        let mut p = vec![kind, 0x48, 0, SIG[0], SIG[1], SIG[2], pdu, 0, 0, d.len() as u8];
        p.extend_from_slice(d);
        self.avctp_send(h, cid, tid, &p);
    }

    pub fn avctp(&mut self, h: u16, cid: u16, d: &[u8]) {
        // whole commands only (none that is answered here comes in pieces)
        if d.len() < 6 || d[0] & 0x0E != 0 { return; }
        let tid = d[0] >> 4;
        if d[1..3] != PID { // another profile: it is not here
            if let Some(to) = self.conns.iter().find(|c| c.h == h).and_then(|c| c.chans.iter().find(|x| x.cid == cid)).map(|x| x.dcid) { self.l2_send(h, to, &[tid << 4 | 3, d[1], d[2]]); }
            return;
        }
        let b = &d[3..];
        let (kind, unit, op, rest) = (b[0] & 15, b[1], b[2], &b[3..]);
        let mut same = b.to_vec();
        match op {
            // a button: which one, and whether it goes up
            0x7C if kind == 0 && !rest.is_empty() => {
                let (key, up) = (rest[0] & 0x7F, rest[0] & 0x80 != 0);
                same[0] = if usage(key) == 0 { NOT_THERE } else { ACCEPTED };
                self.avctp_send(h, cid, tid, &same);
                if usage(key) != 0 { self.press(h, if up { 0 } else { key }); }
            }
            // what unit is this? A panel (as remote controls have it)
            0x30 if kind == 1 => self.avctp_send(h, cid, tid, &[STABLE, 0xFF, 0x30, 7, 0x48, SIG[0], SIG[1], SIG[2]]),
            0x31 if kind == 1 => self.avctp_send(h, cid, tid, &[STABLE, 0xFF, 0x31, 7, 0x48, 0xFF, 0xFF, 0xFF]),
            0 if unit == 0x48 && rest.len() >= 7 && rest[..3] == SIG => {
                let (pdu, whole) = (rest[3], rest[4] & 3 == 0);
                let n = u16::from_be_bytes([rest[5], rest[6]]) as usize;
                let Some(a) = rest.get(7..7 + n).filter(|_| whole) else { return self.avrcp(h, cid, tid, REJECTED, pdu, &[1]) };
                match (pdu, a.first().copied()) {
                    (0x10, Some(2)) => self.avrcp(h, cid, tid, STABLE, pdu, &[2, 1, SIG[0], SIG[1], SIG[2]]),
                    (0x10, Some(3)) => self.avrcp(h, cid, tid, STABLE, pdu, &[3, 2, EVENTS[0], EVENTS[1]]),
                    // no settings (repeat, shuffle), and no titles: the sound server does not know them
                    (0x11, _) => self.avrcp(h, cid, tid, STABLE, pdu, &[0]),
                    (0x20, _) => self.avrcp(h, cid, tid, STABLE, pdu, &[1, 0, 0, 0, 1, 0, 0x6A, 0, 0]),
                    // length and place are not known
                    (0x30, _) => { let s = self.play_state(h); self.avrcp(h, cid, tid, STABLE, pdu, &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, s]) }
                    (0x31, Some(1)) if kind == 3 => {
                        let s = self.play_state(h);
                        let r = self.remote_new(h);
                        (r.wants, r.told) = (Some((cid, tid)), s);
                        self.avrcp(h, cid, tid, INTERIM, pdu, &[1, s]);
                    }
                    (0x31, Some(2)) if kind == 3 => self.avrcp(h, cid, tid, INTERIM, pdu, &[2, 0, 0, 0, 0, 0, 0, 0, 0]),
                    (0x31 | 0x10, _) => self.avrcp(h, cid, tid, REJECTED, pdu, &[1]),
                    _ => self.avrcp(h, cid, tid, REJECTED, pdu, &[0]),
                }
            }
            _ => { same[0] = NOT_THERE; self.avctp_send(h, cid, tid, &same); }
        }
    }
}
