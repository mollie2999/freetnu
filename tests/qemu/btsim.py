#!/usr/bin/env python3
"""The radio of usb-testbt (tests/qemu/devices/dev-testbt.c): a Bluetooth
controller and the devices around it, written from the Bluetooth Core
Specification and not from tnu-btd's code.

  mouse       11:22:33:44:55:01  old Bluetooth, pairs without a code; HID
  headphones  11:22:33:44:55:02  old Bluetooth; plays SBC (A2DP), keeps what it hears
  headset     11:22:33:44:55:06  old Bluetooth; headphones with a microphone (HFP): a tone of 1 kHz as
                                 CVSD samples; with mSBC it says back what it hears
  phone       11:22:33:44:55:05  old Bluetooth, wants the numbers compared
  droid       11:22:33:44:55:07  old Bluetooth, a phone that takes files and sends them (OBEX Object Push)
  keyboard    C0:22:33:44:55:03  Low Energy, secure connections, a code is typed on it; HID over GATT
  lemouse     (private address)  Low Energy as of 4.0; its real address is 11:22:33:44:55:04

Use: Sim(port).start(), then QEMU with
  -chardev socket,id=bt,host=127.0.0.1,port=PORT -device usb-testbt,chardev=bt
intel=FILE.sfi: the controller waits in Intel's boot loader for that file.
"""
import math, os, socket, struct, threading, time

# ------------------------------------------------------------------ cryptography
P = 2**256 - 2**224 + 2**192 + 2**96 - 1
B = 0x5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b
G = (0x6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296, 0x4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5)
def ec_add(a, b):
    if a is None: return b
    if b is None: return a
    if a[0] == b[0]:
        if (a[1] + b[1]) % P == 0: return None
        l = (3 * a[0] * a[0] - 3) * pow(2 * a[1], -1, P) % P
    else: l = (b[1] - a[1]) * pow(b[0] - a[0], -1, P) % P
    x = (l * l - a[0] - b[0]) % P
    return x, (l * (a[0] - x) - a[1]) % P
def ec_mul(k, p):
    r = None
    while k:
        if k & 1: r = ec_add(r, p)
        p = ec_add(p, p); k >>= 1
    return r
def on_curve(p): return (p[1] ** 2 - p[0] ** 3 + 3 * p[0] - B) % P == 0
def pk(p): return p[0].to_bytes(32, "little") + p[1].to_bytes(32, "little")
def unpk(b): return int.from_bytes(b[:32], "little"), int.from_bytes(b[32:64], "little")

def _sbox():
    p = q = 1; s = [0x63] * 256
    while True:
        p = p ^ (p << 1) & 255 ^ (0x1b if p & 0x80 else 0)
        q ^= q << 1; q ^= q << 2; q ^= q << 4; q &= 255
        if q & 0x80: q ^= 9
        r = lambda n: (q << n | q >> (8 - n)) & 255
        s[p] = q ^ r(1) ^ r(2) ^ r(3) ^ r(4) ^ 0x63
        if p == 1: return s
S = _sbox()
def aes(key, d):
    w = [list(key[i:i + 4]) for i in range(0, 16, 4)]; rc = 1
    for i in range(4, 44):
        t = list(w[i - 1])
        if i % 4 == 0: t = [S[x] for x in t[1:] + t[:1]]; t[0] ^= rc; rc = rc << 1 ^ (0x11b if rc & 0x80 else 0)
        w.append([a ^ b for a, b in zip(w[i - 4], t)])
    k = [sum(w[i:i + 4], []) for i in range(0, 44, 4)]
    x2 = lambda a: a << 1 ^ (0x11b if a & 0x80 else 0)
    s = [a ^ b for a, b in zip(d, k[0])]
    for r in range(1, 11):
        s = [S[s[(i + 4 * (i % 4)) % 16]] for i in range(16)]
        if r < 10:
            o = []
            for c in range(0, 16, 4):
                a = s[c:c + 4]
                o += [x2(a[i]) ^ x2(a[(i + 1) % 4]) ^ a[(i + 1) % 4] ^ a[(i + 2) % 4] ^ a[(i + 3) % 4] for i in range(4)]
            s = o
        s = [a ^ b for a, b in zip(s, k[r])]
    return bytes(s)
def xor(a, b): return bytes(x ^ y for x, y in zip(a, b))
def cmac(k, m):
    def dbl(b): v = int.from_bytes(b, "big") << 1; return ((v ^ 0x87 if v >> 128 else v) & (1 << 128) - 1).to_bytes(16, "big")
    k1 = dbl(aes(k, bytes(16))); n = max(1, (len(m) + 15) // 16); last = m[(n - 1) * 16:]
    last = xor(last, k1) if len(last) == 16 else xor(last + b"\x80" + bytes(15 - len(last)), dbl(k1))
    x = bytes(16)
    for i in range(n - 1): x = aes(k, xor(x, m[i * 16:i * 16 + 16]))
    return aes(k, xor(x, last))
rev = lambda b: bytes(b[::-1])

# ------------------------------------------------------------------ the devices
MOUSE = bytes.fromhex("05010902a1010901a1008501050919012905150025019505750181029501750381010501093009311580257f750895028106093895018106c0c0")
KEYS = bytes.fromhex("05010906a1018501050719e029e71500250175019508810295017508810195067508150025651900296581 00c0050c0901a101850219002a3c021500263c0295017510810 0c0".replace(" ", ""))
def bd(s): return bytes.fromhex(s.replace(":", ""))[::-1]

class Remote:
    le = False; name = ""; cls = 0; bonded = None
    def __init__(self, sim): self.sim, self.h, self.enc, self.ch, self.cid, self.id, self.rx = sim, None, False, {}, 0x70, 0, b""; self.log = []
    def up(self, h): self.h, self.enc, self.ch, self.rx = h, False, {}, b""
    def down(self): self.h = None; self.enc = False; self.ch = {}
    def say(self, *a): self.log.append(" ".join(map(str, a))); self.sim.say(self.name + ":", *a)
    # L2CAP
    def send(self, cid, d):
        f = struct.pack("<HH", len(d), cid) + d
        for i in range(0, len(f), 200): self.sim.acl_in(self.h, 1 if i else 2, f[i:i + 200])
    def signal(self, code, i, d): self.send(5 if self.le else 1, struct.pack("<BBH", code, i, len(d)) + d)
    def acl(self, first, d):
        self.rx = d if first else self.rx + d
        if len(self.rx) >= 4 and len(self.rx) >= 4 + (n := struct.unpack("<H", self.rx[:2])[0]):
            f, self.rx = self.rx, b""; self.frame(struct.unpack("<H", f[2:4])[0], f[4:4 + n])
    def open(self, psm): self.cid += 1; self.id += 1; self.ch[self.cid] = [0, psm, 0]; self.signal(2, self.id, struct.pack("<HH", psm, self.cid))
    def to(self, psm, d):
        for c in self.ch.values():
            if c[1] == psm and c[2] == 3: self.send(c[0], d); return True
    def frame(self, cid, d):
        if cid in (1, 5): return self.sig(d)
        if cid in self.ch: self.data(self.ch[cid], d)
    def sig(self, d):
        code, i, n = struct.unpack("<BBH", d[:4]); d = d[4:4 + n]; h = lambda o: struct.unpack("<H", d[o:o + 2])[0]
        if code == 2:
            if h(0) != 1 and not self.enc: self.say("FAIL: channel", h(0), "without encryption"); return self.signal(3, i, struct.pack("<HHHH", 0, h(2), 3, 0))
            if not self.accepts(h(0)): return self.signal(3, i, struct.pack("<HHHH", 0, h(2), 2, 0))
            self.cid += 1; c = self.ch[self.cid] = [h(2), h(0), 0]
            self.signal(3, i, struct.pack("<HHHH", self.cid, h(2), 0, 0)); self.id += 1
            self.signal(4, self.id, struct.pack("<HHBBH", c[0], 0, 1, 2, 672))
        elif code == 3 and h(4) == 0: c = self.ch[h(2)]; c[0] = h(0); self.id += 1; self.signal(4, self.id, struct.pack("<HHBBH", c[0], 0, 1, 2, 672))
        elif code == 3 and h(4) != 1: self.say("refused", h(4)); self.ch.pop(h(2), None)
        elif code == 4: c = self.ch[h(0)]; self.signal(5, i, struct.pack("<HHH", c[0], 0, 0)); self.conf(c, 1)
        elif code == 5: self.conf(self.ch[h(0)], 2)
        elif code == 6: self.signal(7, i, d[:4]); self.ch.pop(h(0), None)
        elif code == 0x13: self.say("interval", "accepted" if h(0) == 0 else "refused")
    def conf(self, c, bit):
        was = c[2]; c[2] |= bit
        if c[2] == 3 and was != 3: self.opened(c)
    def accepts(self, psm): return psm == 1
    def opened(self, c): pass
    def data(self, c, d):
        if c[1] == 1 and d[0] == 6: # service discovery, in small pieces
            all_ = self.sdp(); at = 0; cont = d[-2:] if d[-3] == 2 else b""
            if cont: at = struct.unpack(">H", cont)[0]
            part = all_[at:at + 60]; more = struct.pack(">BH", 2, at + 60) if at + 60 < len(all_) else b"\0"
            body = struct.pack(">H", len(part)) + part + more
            self.send(c[0], b"\x07" + d[1:3] + struct.pack(">H", len(body)) + body)

def seq(*x): b = b"".join(x); return (b"\x35" + bytes([len(b)]) if len(b) < 256 else b"\x36" + struct.pack(">H", len(b))) + b
def u16(v): return b"\x09" + struct.pack(">H", v)
def uu(v): return b"\x19" + struct.pack(">H", v)
def st(b): return b"\x25" + bytes([len(b)]) + b

class Mouse(Remote):
    name, addr, cls, io = "Test Mouse", bd("11:22:33:44:55:01"), 0x002580, 3
    def accepts(self, psm): return psm in (1, 0x11, 0x13)
    def sdp(self): return seq(seq(u16(1), seq(uu(0x1124)), u16(0x100), st(b"Test Mouse"), u16(0x206), seq(seq(b"\x08\x22", st(MOUSE)))), seq(u16(1), seq(uu(0x1200)), u16(0x201), u16(0x46d), u16(0x202), u16(0xb00c), u16(0x203), u16(1)))
    def opened(self, c): self.say("channel", hex(c[1]))
    def move(self, x, y, btn=0): return self.to(0x13, bytes([0xA1, 1, btn, x & 255, y & 255, 0]))
    def ready(self): return any(c[1] == 0x13 and c[2] == 3 for c in self.ch.values())

class Phone(Mouse): name, addr, cls, io = "Test Phone", bd("11:22:33:44:55:05"), 0x5A020C, 1

class Headphones(Remote):
    name, addr, cls, io = "Test Headphones", bd("11:22:33:44:55:02"), 0x240418, 3
    def __init__(self, sim): super().__init__(sim); self.media = []; self.state = "idle"; self.conf_ = b""; self.aac = True; self.av = []; self.tid = 0
    def accepts(self, psm): return psm in (1, 0x17, 0x19)
    # AVRCP: what is asked, and what came back (transaction, answer, the rest)
    def ask_av(self, kind, unit, op, d=b""): self.tid = self.tid + 1 & 15; self.to(0x17, bytes([self.tid << 4, 0x11, 0x0E, kind, unit, op]) + d); return self.tid
    def pdu(self, kind, n, d=b""): return self.ask_av(kind, 0x48, 0, b"\0\x19\x58" + struct.pack(">BBH", n, 0, len(d)) + d)
    def button(self, op, up=True): self.ask_av(0, 0x48, 0x7C, bytes([op, 0])); return up and self.ask_av(0, 0x48, 0x7C, bytes([op | 0x80, 0]))
    def answer(self, tid, s=3):
        for _ in range(int(s * 20)):
            for i, a in enumerate(self.av):
                if a[0] == tid: return self.av.pop(i)[1:]
            time.sleep(.05)
    def sdp(self): return seq(seq(u16(1), seq(uu(0x110B)), u16(4), seq(seq(uu(0x100), u16(0x19)), seq(uu(0x19), u16(0x103))), u16(9), seq(seq(uu(0x110D), u16(0x103)))),
        seq(u16(1), seq(uu(0x110E), uu(0x110F)), u16(4), seq(seq(uu(0x100), u16(0x17)), seq(uu(0x17), u16(0x104))), u16(9), seq(seq(uu(0x110E), u16(0x106))), u16(0x311), u16(1)))
    def data(self, c, d):
        if c[1] == 0x17:
            if d[0] & 15 != 2 or d[1:3] != b"\x11\x0e": self.say("FAIL: AVCTP", d.hex())
            return self.av.append((d[0] >> 4, d[3], d[4:]))
        if c[1] != 0x19: return super().data(c, d)
        if c is not next(x for x in self.ch.values() if x[1] == 0x19):
            if self.state != "streaming": self.say("FAIL: sound while", self.state)
            return self.media.append((time.monotonic(), d))
        if d[0] & 3: return
        s, b = d[1] & 63, d[2:]; ok = bytes([d[0] | 2, d[1]])
        if s == 1: self.send(c[0], ok + bytes([5 << 2, 8] + [6 << 2, 8] * self.aac))
        elif s in (2, 12): self.send(c[0], ok + (bytes([1, 0, 7, 6, 0, 0, 0x3F, 0xFF, 2, 53]) if b[0] >> 2 == 5 else bytes([1, 0, 7, 8, 0, 2, 0x80, 1, 4, 0x83, 0xE8, 0])))
        elif s == 3: self.conf_ = b; self.state = "configured"; self.say("configured", b.hex()); self.send(c[0], ok)
        elif s in (6, 7, 9, 8, 10): self.state = {6: "open", 7: "streaming", 9: "open", 8: "idle", 10: "idle"}[s]; self.say(self.state); self.send(c[0], ok)
        else: self.send(c[0], bytes([d[0] | 3, d[1], 0x19]))
    def heard(self):
        """What was played: (codec, packets, SBC frames, seconds, what is wrong)"""
        bad, last, frames, aac = [], None, 0, self.conf_[7:8] == b"\2"
        for _, p in self.media:
            v, t, n = p[0], p[1] & 127, struct.unpack(">H", p[2:4])[0]
            if v != 0x80: bad.append("not RTP")
            if last is not None and n != (last + 1) & 0xFFFF: bad.append(f"packet {last} then {n}")
            last = n
            if aac: # one LATM frame: AudioMuxElement with its configuration
                if len(p) < 30: bad.append("no AAC frame")
                continue
            k = p[12] & 15; frames += k; b = p[13:]
            if not k or len(b) % k: bad.append("frames of unequal length")
            elif any(b[i] != 0x9C for i in range(0, len(b), len(b) // k)): bad.append("no SBC frame")
        return "AAC" if aac else "SBC", len(self.media), frames, (self.media[-1][0] - self.media[0][0]) if self.media else 0, bad[:5]

def crc(d):
    c = 0xFF
    for b in d:
        for i in range(8): c = c >> 1 ^ (0xE0 if (c ^ b >> i) & 1 else 0)
    return 0xFF - c
class Headset(Headphones):
    """The Hands-Free unit of HFP 1.8 on RFCOMM channel 5. `begins`: it opens RFCOMM itself."""
    name, addr, cls, io = "Test Headset", bd("11:22:33:44:55:06"), 0x240404, 3
    features = 0x80 | 0x100; codecs = "1,2"; alone = False; odd = 0
    def __init__(self, sim): super().__init__(sim); self.at_ = b""; self.calls = []; self.sco = None; self.spoken = []; self.mute = False
    def up(self, h): super().up(h); self.dlci = 0; self.first = False; self.todo = []; self.cred = 0; self.ind = {}; self.slc = False
    def down(self): super().down(); self.sco = None
    def accepts(self, psm): return psm in (1, 3) + (() if self.alone else (0x17, 0x19))
    def sdp(self):
        hf = seq(u16(1), seq(uu(0x111E), uu(0x1203)), u16(4), seq(seq(uu(0x100)), seq(uu(3), b"\x08\x05")), u16(9), seq(seq(uu(0x111E), u16(0x108))), u16(0x311), u16(0x3F))
        return seq(hf) if self.alone else seq(super().sdp()[2:], hf)
    def opened(self, c):
        super().opened(c)
        if c[1] == 3 and self.first: self.rf(3, 0x3F)
        if c[1] == 1 and self.first == 1: # which channel has the gateway? asked in small pieces
            self.rec = b""; self.ask(b"\0")
    def begin(self): self.first = 1; self.open(1)
    def ask(self, cont): p = seq(uu(0x111F)) + struct.pack(">H", 20) + seq(u16(4)) + cont; self.to(1, b"\6\0\1" + struct.pack(">H", len(p)) + p)
    def rf(self, a, kind, d=b"", cr=None):
        h = bytes([a, kind]) + (bytes([len(d) << 1 | 1]) if len(d) < 128 else struct.pack("<H", len(d) << 1)); f = crc(h[:2] if kind & 0xEF == 0xEF else h)
        self.to(3, h + (b"" if cr is None else bytes([cr])) + d + bytes([f]))
    def mux(self, t, d): self.rf(3 if self.first else 1, 0xEF, bytes([t, len(d) << 1 | 1]) + d)
    def cmd(self, t):
        if self.cred <= 0: self.say("FAIL: no credit for", t)
        self.cred -= 1; self.rf((3 if self.first else 1) | self.dlci << 2, 0xEF, t.encode() + b"\r")
    def data(self, c, d):
        if c[1] == 1 and d[0] == 7:
            n = struct.unpack(">H", d[5:7])[0]; self.rec += d[7:7 + n]
            if n > 20: self.say("FAIL: more than asked for")
            if d[7 + n]: return self.ask(d[7 + n:])
            i = self.rec.find(b"\x19\0\x03\x08"); self.say("their channel", self.rec[i + 4] if i > 0 else self.rec.hex()); self.dlci = self.rec[i + 4] << 1 if i > 0 else 0; self.first = 2; return self.open(3)
        if c[1] != 3: return super().data(c, d)
        a, kind = d[0], d[1]; n, o = (d[2] >> 1, 3) if d[2] & 1 else (struct.unpack("<H", d[2:4])[0] >> 1, 4); dl = a >> 2; ours = 3 if self.first else 1
        if d[-1] != crc(d[:2] if kind & 0xEF == 0xEF else d[:o]): return self.say("FAIL: checksum")
        if kind == 0xFF and dl: self.cred += d[o]; o += 1
        b = d[o:o + n]
        if o + n + 1 != len(d): self.say("FAIL: length")
        if kind == 0x3F:
            if dl not in (0, 10): self.say("FAIL: channel", dl); return self.rf(a, 0x1F)
            self.rf(a, 0x73); return dl and self.begun(dl)
        if kind == 0x73: return self.begun(dl) if dl else self.mux(0x83, struct.pack("<BBBBHBB", self.dlci, 0xF0, 7, 0, 300, 0, 3))
        if kind == 0x53: self.say("RFCOMM ends"); return self.rf(a, 0x73)
        if kind & 0xEF != 0xEF: return self.say("FAIL: frame", hex(kind))
        if dl == 0:
            t, v = b[0], b[2:]
            if t == 0x83: self.cred = v[7]; self.mux(0x81, struct.pack("<BBBBHBB", v[0], 0xE0, 7, 0, min(300, v[4] | v[5] << 8), 0, 3))
            elif t == 0x81: self.cred = v[7]; self.rf(3 | self.dlci << 2, 0x3F)
            elif t == 0xE3: self.mux(0xE1, v)
            elif t not in (0xE1,): self.say("FAIL: message", hex(t))
            return
        if dl != self.dlci: return self.say("FAIL: data for", dl)
        if n > 300: self.say("FAIL: frame of", n)
        if kind == 0xEF or n: self.rf(ours | dl << 2, 0xFF, b"", 1)
        self.at_ += b
        while (i := self.at_.find(b"\r\n", 2)) > 0 and self.at_[:2] == b"\r\n": l, self.at_ = self.at_[2:i].decode(), self.at_[i + 2:]; self.line(l)
    def begun(self, dl): self.dlci = dl; self.mux(0xE3, bytes([dl << 2 | 3, 0x8D])); self.todo = [f"AT+BRSF={self.features}", "BAC", "AT+CIND=?", "AT+CIND?", "AT+CMER=3,0,0,1", "AT+BIND=1,2", "AT+BIND=?", "AT+BIND?", "AT+VGS=9", "AT+BIEV=2,63", "AT+NONSENSE"]; self.next()
    def next(self):
        t = self.todo.pop(0) if self.todo else None
        if t == "BAC":
            if not self.ind.get("wide"): return self.next()
            t = "AT+BAC=" + self.codecs
        if t: self.asked = t; self.cmd(t)
    def line(self, l):
        self.calls.append(l)
        if l in ("OK", "ERROR"):
            if (l == "OK") != (self.asked != "AT+NONSENSE"): self.say("FAIL:", self.asked, "->", l)
            if self.asked.startswith("AT+CMER"): self.slc = True; self.say("hands-free")
            self.next()
        elif l.startswith("+BRSF:"): self.ind["wide"] = bool(int(l[6:]) & 0x200) and bool(self.features & 0x80)
        elif l.startswith("+BCS:"): self.asked = "AT+BCS=" + l[5:].strip(); self.say("codec", l[5:].strip()); self.cmd(self.asked)
    # the voice
    def voice(self, h, wide, alt6=False):
        self.sco = h; self.spoken = []; self.wide = wide; size = (60 if alt6 else 24) if wide else 48; self.say("voice", "mSBC" if wide else "CVSD")
        def go():
            t, n, k = time.monotonic(), 0, 0
            while self.sco == h:
                if wide: d = self.spoken[k] if k < len(self.spoken) else bytes(size); k += k < len(self.spoken); step = size / 8000
                else: d = b"".join(struct.pack("<h", int(9000 * math.sin(2 * math.pi * 1000 * (n * 24 + i) / 8000))) for i in range(24)); step = .003
                self.sim.out(b"\3" + struct.pack("<HB", h, len(d)) + d); n += 1
                time.sleep(max(0, t + n * step - time.monotonic()))
        threading.Thread(target=go, daemon=True).start()
    def hear(self, d): self.spoken.append(d)

class Droid(Remote):
    """Object Push on RFCOMM channel 12, with little frames and few credits; it sends files too."""
    name, addr, cls, io = "Test Droid", bd("11:22:33:44:55:07"), 0x5A020C, 3
    MOST = 1700; no = 0; slow = 0
    def __init__(self, sim): super().__init__(sim); self.files = []; self.cond = threading.Condition(); self.last = None
    def up(self, h): super().up(h); self.reset()
    def reset(self): self.first, self.dl, self.cred, self.given, self.size, self.buf, self.there, self.goal = 0, 0, 0, 0, 127, bytearray(), False, 0; self.wake()
    def down(self): super().down(); self.reset()
    def wake(self):
        with self.cond: self.cond.notify_all()
    def wait(self, f, s=15):
        with self.cond: return self.cond.wait_for(f, s)
    def accepts(self, psm): return psm in (1, 3)
    def sdp(self):
        rec = lambda u, ch, *more: seq(u16(0), b"\x0a\0\1\0" + bytes([ch]), u16(1), seq(uu(u)), u16(4), seq(seq(uu(0x100)), seq(uu(3), bytes([8, ch])), *more))
        return seq(rec(0x111F, 3), rec(0x1105, 12, seq(uu(8))), rec(0x1132, 26, seq(uu(8))), seq(u16(1), seq(uu(0x110A)), u16(4), seq(seq(uu(0x100), u16(0x19)), seq(uu(0x19), u16(0x103)))))
    def opened(self, c):
        if c[1] == 1 and self.first == 1: self.rec = b""; self.ask(b"\0")
        if c[1] == 3 and self.first: self.rf(3, 0x3F)
    def ask(self, cont): p = seq(uu(0x1105)) + struct.pack(">H", 600) + seq(b"\x0a\0\0\xff\xff") + cont; self.to(1, b"\6\0\1" + struct.pack(">H", len(p)) + p)
    def rf(self, a, kind, d=b"", cr=None):
        h = bytes([a, kind]) + (bytes([len(d) << 1 | 1]) if len(d) < 128 else struct.pack("<H", len(d) << 1)); f = crc(h[:2] if kind & 0xEF == 0xEF else h)
        self.to(3, h + (b"" if cr is None else bytes([cr])) + d + bytes([f]))
    def mux(self, t, d): self.rf(3 if self.first else 1, 0xEF, bytes([t, len(d) << 1 | 1]) + d)
    def data(self, c, d):
        if c[1] == 1 and d[0] == 7:
            n = struct.unpack(">H", d[5:7])[0]; self.rec += d[7:7 + n]
            if d[7 + n]: return self.ask(d[7 + n:])
            i = self.rec.find(b"\x19\0\x03\x08"); self.goal = self.rec[i + 4] if i > 0 else -1; self.say("their channel", self.goal); self.first = 2
            if self.goal > 0: self.open(3)
            return self.wake()
        if c[1] != 3: return super().data(c, d)
        a, kind = d[0], d[1]; n, o = (d[2] >> 1, 3) if d[2] & 1 else (struct.unpack("<H", d[2:4])[0] >> 1, 4); dl = a >> 2; ours = 3 if self.first else 1
        if d[-1] != crc(d[:2] if kind & 0xEF == 0xEF else d[:o]): return self.say("FAIL: checksum")
        if kind == 0xFF and dl: self.cred += d[o]; o += 1
        b = d[o:o + n]
        if o + n + 1 != len(d): self.say("FAIL: length")
        if kind == 0x3F:
            if dl not in (0, 24): self.say("FAIL: channel", dl); return self.rf(a, 0x1F)
            self.rf(a, 0x73)
            if dl: self.begun(dl); threading.Thread(target=self.server, daemon=True).start()
            return
        if kind == 0x73: return self.begun(dl) if dl else self.mux(0x83, struct.pack("<BBBBHBB", self.goal << 1, 0xF0, 7, 0, 600, 0, 5))
        if kind == 0x1F: self.say("line refused"); self.goal = -1; return self.wake()
        if kind == 0x53:
            self.rf(a, 0x73); self.there = False; self.say("line ends"); return self.wake()
        if kind & 0xEF != 0xEF: return self.say("FAIL: frame", hex(kind))
        if dl == 0:
            t, v = b[0], b[2:]
            if t == 0x83: self.cred = v[7]; self.size = min(600, v[4] | v[5] << 8); self.given = 2; self.mux(0x81, struct.pack("<BBBBHBB", v[0], 0xE0, 7, 0, self.size, 0, 2))
            elif t == 0x81: self.cred = v[7]; self.size = min(600, v[4] | v[5] << 8); self.given = 5; self.dl = v[0]; self.rf(3 | v[0] << 2, 0x3F)
            elif t == 0xE3: self.mux(0xE1, v)
            elif t != 0xE1: self.say("FAIL: message", hex(t))
            return
        if dl != self.dl or not self.there: return self.say("FAIL: data for", dl)
        if n > self.size: self.say("FAIL: frame of", n)
        if n:
            self.given -= 1
            if self.given < 0: self.say("FAIL: more than allowed")
            if self.slow: time.sleep(self.slow)
            self.given += 1; self.rf(ours | dl << 2, 0xFF, b"", 1)
        with self.cond: self.buf += b; self.cond.notify_all()
    def begun(self, dl): self.dl = dl; self.there = True; self.mux(0xE3, bytes([dl << 2 | 3, 0x8D])); self.wake()
    # OBEX
    def write(self, d):
        for i in range(0, len(d), self.size):
            if not self.wait(lambda: self.cred > 0 or not self.there) or not self.there: return False
            self.cred -= 1; self.rf((3 if self.first else 1) | self.dl << 2, 0xEF, d[i:i + self.size])
        return True
    def say_(self, code, d=b""): return self.write(bytes([code]) + struct.pack(">H", len(d) + 3) + d)
    def packet(self, s=60):
        full = lambda: len(self.buf) >= 3 and len(self.buf) >= struct.unpack(">H", self.buf[1:3])[0]
        if not self.wait(lambda: full() or not self.there, s) or not full(): return None, b""
        n = struct.unpack(">H", self.buf[1:3])[0]; p = bytes(self.buf[:n]); del self.buf[:n]; return p[0], p[3:]
    def server(self):
        name = kind = size = None; got = b""
        while True:
            op, d = self.packet()
            if op is None: return
            if op != 0x80 and len(d) + 3 > self.MOST: self.say("FAIL: packet of", len(d) + 3)
            if op == 0x80: self.peer = struct.unpack(">H", d[2:4])[0]; self.say_(0xA0, b"\x10\0" + struct.pack(">H", self.MOST))
            elif op == 0x81: self.say("goodbye"); self.say_(0xA0)
            elif op == 0xFF: self.say("aborted"); got = b""; self.say_(0xA0)
            elif op in (2, 0x82):
                o = 0; end = False
                while o < len(d):
                    h = d[o]; n = struct.unpack(">H", d[o + 1:o + 3])[0] if h < 0x80 else 5; v = d[o + (3 if h < 0x80 else 1):o + n]; o += n
                    if h == 1: name = v.decode("utf-16-be").rstrip("\0"); got = b""
                    elif h == 0x42: kind = v.rstrip(b"\0").decode()
                    elif h == 0xC3: size = struct.unpack(">I", v)[0]
                    elif h in (0x48, 0x49): got += v; end |= h == 0x49
                if self.no: self.no -= 1; self.say("refused", name); self.say_(0xC3); continue
                if op == 2: self.say_(0x90); continue
                if not end or size != len(got): self.say("FAIL: end", end, size, len(got))
                self.files.append((name, kind, got)); self.say("file", name, kind, len(got)); self.say_(0xA0)
            else: self.say("FAIL: request", hex(op)); self.say_(0xD1)
    def reach(self):
        """A line to the computer's Object Push: made by the phone"""
        if self.h is None:
            self.sim.call(self)
            if not self.wait(lambda: self.h is not None) : return False
            for _ in range(50):
                if self.enc: break
                time.sleep(.1)
        self.first = 1; self.goal = 0; self.open(1)
        return self.wait(lambda: self.there or self.goal < 0) and self.there
    def give(self, name, data, kind=None, step=3000, stop=None, lose=None):
        """Send a file: the last answer (0xA0: it has it)"""
        if not self.there and not self.reach(): return None
        self.say_(0x80, b"\x10\0\x20\0"); r = self.packet()
        if r[0] != 0xA0: return r[0]
        n = (name + "\0").encode("utf-16-be"); h = b"\1" + struct.pack(">H", len(n) + 3) + n + b"\xc3" + struct.pack(">I", len(data))
        if kind: h += b"\x42" + struct.pack(">H", len(kind) + 4) + kind.encode() + b"\0"
        at = 0; self.say_(2, h); r = self.packet()[0] # (the headers alone, as phones do it)
        while r == 0x90:
            if stop is not None and at >= stop: self.say_(0xFF); return self.packet()[0]
            if lose is not None and at >= lose: self.sim.drop(self); return None
            part = data[at:at + step]; at += len(part); last = at >= len(data)
            self.say_(0x82 if last else 2, (b"\x49" if last else b"\x48") + struct.pack(">H", len(part) + 3) + part); r = self.packet(90)[0]
            if last: return r
        return r
    def bye(self): # everything down, as a phone does it
        if self.there: self.say_(0x81); self.packet(5); self.rf(3 | self.dl << 2, 0x53); self.there = False; time.sleep(.3)
        for k, c in list(self.ch.items()): self.id += 1; self.signal(6, self.id, struct.pack("<HH", c[0], k)); self.ch.pop(k, None)
        self.reset()

class Le(Remote):
    le = True; io = 3; flags = 1; rpa = None; appearance = 0; irk = None; random = 0; report = b""
    def __init__(self, sim): super().__init__(sim); self.key = None; self.table(); self.ccc = set(); self.p = None; self.code = None; self.mtu = 23; self.awake = True
    def adv(self): return bytes([2, 1, 6, 3, 3, 0x12, 0x18, 3, 0x19]) + struct.pack("<H", self.appearance)
    def rsp(self): n = self.name.encode(); return bytes([len(n) + 1, 9]) + n
    def air(self): return self.rpa or self.addr
    def table(self):
        """handle: (type, value). The first report is input, the second output."""
        t = {}; n = [0]
        def a(ty, v=b""): n[0] += 1; t[n[0]] = [ty, v]; return n[0]
        def ch(u, props, v): h = a(0x2803); t[h][1] = struct.pack("<BHH", props, h + 1, u); return a(u, v)
        a(0x2800, struct.pack("<H", 0x1800)); ch(0x2A00, 2, self.name.encode())
        a(0x2800, struct.pack("<H", 0x180A)); ch(0x2A50, 2, struct.pack("<BHHH", 2, 0x46d, 0xb01d, 7))
        a(0x2800, struct.pack("<H", 0x180F)); self.bat = ch(0x2A19, 0x12, bytes([87])); a(0x2902, b"\0\0")
        a(0x2800, struct.pack("<H", 0x1812)); ch(0x2A4A, 2, bytes([0x11, 1, 0, 1])); ch(0x2A4B, 2, self.report)
        self.rep = []
        for i, k in self.reports: self.rep.append((i, ch(0x2A4D, 0x12, bytes(8)))); a(0x2902, b"\0\0"); a(0x2908, bytes([i, 1]))
        ch(0x2A4D, 0x0E, b"\0"); a(0x2908, bytes([1, 2])); ch(0x2A4C, 4, b"\0"); self.t = t
    def up(self, h): super().up(h); self.p = None; self.mtu = 23
    def notify(self, rid, d):
        h = dict(self.rep)[rid]
        if h not in self.ccc: return False
        if not self.enc: self.say("FAIL: not encrypted")
        self.send(4, struct.pack("<BH", 0x1B, h) + d); return True
    def ready(self): return self.h is not None and self.enc and all(h in self.ccc for _, h in self.rep)
    def frame(self, cid, d): return self.att(d) if cid == 4 else self.smp(d) if cid == 6 else super().frame(cid, d)
    def att(self, d):
        op = d[0]; h = lambda o: struct.unpack("<H", d[o:o + 2])[0]; t = self.t; end = lambda s: next((k - 1 for k in sorted(t) if k > s and t[k][0] == 0x2800), 0xFFFF)
        err = lambda at, e: self.send(4, struct.pack("<BBHB", 1, op, at, e))
        if op == 2: self.mtu = min(h(1), 185); return self.send(4, struct.pack("<BH", 3, 185))
        if op in (0x10, 8):
            out = b""; size = None
            for k in sorted(t):
                if h(1) <= k <= h(3) and t[k][0] == h(5):
                    e = struct.pack("<H", k) + (struct.pack("<H", end(k)) if op == 0x10 else b"") + t[k][1]
                    if size not in (None, len(e)) or len(out) + len(e) + 2 > min(self.mtu, 60): break
                    size = len(e); out += e
            return self.send(4, bytes([op + 1, size]) + out) if out else err(h(1), 0x0A)
        if op == 4:
            out = b"".join(struct.pack("<HH", k, t[k][0]) for k in sorted(t) if h(1) <= k <= h(3))[:20]
            return self.send(4, bytes([5, 1]) + out) if out else err(h(1), 0x0A)
        if op in (0x0A, 0x0C, 0x12) and h(1) not in t: return err(h(1), 1)
        if op in (0x0A, 0x0C, 0x12) and t[h(1)][0] not in (0x2A00,) and not self.enc: return err(h(1), 5)
        if op == 0x0A: return self.send(4, b"\x0b" + t[h(1)][1][:self.mtu - 1])
        if op == 0x0C: return self.send(4, b"\x0d" + t[h(1)][1][h(3):h(3) + self.mtu - 1])
        if op == 0x12:
            if t[h(1)][0] == 0x2902 and d[3] & 1: self.ccc.add(max(k for k in t if k < h(1) and t[k][0] not in (0x2803, 0x2902, 0x2908)))
            return self.send(4, b"\x13")
        if op == 3: return
        err(0, 6)
    # pairing, as the responder
    def smp(self, d):
        op = d[0]; p = self.p; s = self.sim
        if op == 1:
            self.p = p = {"req": d[:7], "round": 0, "ra": self.sim.addr, "na": None}
            sc = self.sc and d[3] & 8
            p["res"] = bytes([2, self.io, 0, 1 | (4 if self.io != 3 else 0) | (8 if sc else 0), 16, 0, 2 if sc and self.irk else 0 if sc else 1 | (2 if self.irk else 0)]); p["sc"] = bool(sc)
            p["code"] = self.io == 2 and d[1] == 4; self.say("pairing,", "secure" if sc else "legacy", "code" if p["code"] else "no code"); return self.send(6, p["res"])
        if op == 5: self.say("pairing failed", d[1]); self.p = None; return
        if not p: return
        ia, ra = b"\0" + rev(s.addr), bytes([self.random]) + rev(self.air()); tk = lambda: p["pin"].to_bytes(16, "big") if p["code"] else bytes(16)
        fail = lambda e, why: (self.say("FAIL:", why), self.send(6, bytes([5, e])))
        if op == 0x0C:
            p["pka"] = unpk(d[1:65]); p["sk"] = int.from_bytes(os.urandom(31), "big"); p["pkb"] = ec_mul(p["sk"], G); self.send(6, b"\x0c" + pk(p["pkb"]))
            p["dh"] = ec_mul(p["sk"], p["pka"])[0].to_bytes(32, "big")
            if not on_curve(p["pka"]): return fail(11, "bad key")
            if not p["code"]: p["nb"] = os.urandom(16); self.send(6, b"\x03" + rev(cmac(p["nb"], p["pkb"][0].to_bytes(32, "big") + p["pka"][0].to_bytes(32, "big") + b"\0")))
            return
        c1 = lambda r: aes(tk(), xor(aes(tk(), xor(r, rev(p["res"]) + rev(p["req"]) + bytes([ra[0], 0]))), bytes(4) + ia[1:] + ra[1:]))
        if op == 3:
            p["ca"] = d[1:]
            def go():
                if p["code"] and "pin" not in p:
                    end = time.monotonic() + 40
                    while self.code is None and time.monotonic() < end: time.sleep(.1)
                    p["pin"] = self.code or 0
                p["nb"] = os.urandom(16)
                if p["sc"]: r = bytes([0x80 | p["pin"] >> p["round"] & 1]); self.send(6, b"\x03" + rev(cmac(p["nb"], p["pkb"][0].to_bytes(32, "big") + p["pka"][0].to_bytes(32, "big") + r)))
                else: self.send(6, b"\x03" + rev(c1(p["nb"])))
            return threading.Thread(target=go, daemon=True).start()
        if op == 4:
            na = p["na"] = rev(d[1:17])
            if p["sc"]:
                if p["code"]:
                    r = bytes([0x80 | p["pin"] >> p["round"] & 1])
                    if cmac(na, p["pka"][0].to_bytes(32, "big") + p["pkb"][0].to_bytes(32, "big") + r) != rev(p["ca"]): return fail(4, "wrong code in round %d" % p["round"])
                    p["round"] += 1
                return self.send(6, b"\x04" + rev(p["nb"]))
            if c1(na) != rev(p["ca"]): return fail(4, "wrong confirm value")
            self.key = (aes(tk(), p["nb"][8:] + na[8:]), 0, bytes(8)); return self.send(6, b"\x04" + rev(p["nb"]))
        if op == 0x0D:
            salt = bytes.fromhex("6C888391AAF5A53860370BDB5A6083BE"); t = cmac(salt, p["dh"]); f5 = lambda n: cmac(t, bytes([n]) + b"btle" + p["na"] + p["nb"] + ia + ra + b"\1\0")
            mk = f5(0); r = p["pin"].to_bytes(16, "big") if p["code"] else bytes(16); io = lambda x: bytes([x[3], x[2], x[1]])
            if cmac(mk, p["na"] + p["nb"] + r + io(p["req"]) + ia + ra) != rev(d[1:17]): return fail(11, "DHKey check")
            self.key = (f5(1), 0, bytes(8)); self.send(6, b"\x0d" + rev(cmac(mk, p["nb"] + p["na"] + r + io(p["res"]) + ra + ia)))
    def encrypted(self):
        p, self.p = self.p, None
        if not p: return self.say("encrypted again")
        self.say("paired"); self.bonded = True
        if p["res"][6] & 1: self.key = (os.urandom(16), 0x1234, os.urandom(8)); self.send(6, b"\x06" + rev(self.key[0])); self.send(6, b"\x07" + struct.pack("<H", 0x1234) + self.key[2])
        if p["res"][6] & 2: self.send(6, b"\x08" + rev(self.irk)); self.send(6, b"\x09" + bytes([0]) + self.addr)

class Keyboard(Le):
    name, addr, io, sc, appearance, report, random, reports = "Test Keyboard", bd("C0:22:33:44:55:03"), 2, True, 0x3C1, KEYS, 1, [(1, 8), (2, 2)]
    def key_(self, mod, *k): return self.notify(1, bytes([mod, 0]) + bytes(k) + bytes(6 - len(k)))
class LeMouse(Le):
    name, addr, sc, appearance, report, reports, random = "Test LE Mouse", bd("11:22:33:44:55:04"), False, 0x3C2, MOUSE, [(1, 4)], 1
    def __init__(self, sim): self.irk = bytes(range(16)); self.hide(); super().__init__(sim)
    def hide(self): r = os.urandom(2) + bytes([os.urandom(1)[0] & 63 | 64]); self.rpa = rev(aes(self.irk, bytes(13) + rev(r)))[:3] + r

# ------------------------------------------------------------------ the controller
class Sim:
    addr = bd("00:1A:7D:DA:71:13")
    def __init__(self, port, intel=None, quiet=False, tlv=False, realtek=None, key=0, chip=None):
        self.key, self.chip = key, chip
        if chip: chip.sim = self
        self.tlv, self.realtek = tlv, realtek; self.port, self.quiet, self.log, self.lock = port, quiet, [], threading.RLock()
        self.mouse, self.headphones, self.keyboard, self.lemouse, self.phone, self.headset, self.droid = self.all = [c(self) for c in (Mouse, Headphones, Keyboard, LeMouse, Phone, Headset, Droid)]; self.deaf, self.small = 0, False
        self.links, self.s, self.scan, self.sk, self.wait = {}, None, 0, None, None
        self.intel, self.boot, self.fw, self.scanmode, self.sent = intel, bool(intel), b"", 0, 0
    def say(self, *a):
        t = " ".join(map(str, a)); self.log.append(t)
        if not self.quiet: print("  sim:", t, flush=True)
    def start(self):
        l = socket.socket(); l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); l.bind(("127.0.0.1", self.port)); l.listen(1)
        threading.Thread(target=self.run, args=(l,), daemon=True).start(); return self
    def out(self, b):
        with self.lock:
            if self.s: self.s.sendall(b)
    def evt(self, code, d): self.sent += 1; self.out(bytes([0x84 if self.boot and self.sent & 1 else 4, code, len(d)]) + d)
    def meta(self, sub, d): self.evt(0x3E, bytes([sub]) + d)
    def done(self, op, d=b"\0"): self.evt(0x0E, struct.pack("<BH", 1, op) + d)
    def stat(self, op, s=0): self.evt(0x0F, struct.pack("<BBH", s, 1, op))
    def acl_in(self, h, pb, d): h is not None and self.out(b"\x02" + struct.pack("<HH", h | pb << 12, len(d)) + d)
    def run(self, l):
        while True:
            self.s, _ = l.accept(); self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); f = self.s.makefile("rb")
            threading.Thread(target=self.beat, args=(self.s,), daemon=True).start()
            try:
                while (t := f.read(1)):
                    if t == b"\1": h = f.read(3); d = f.read(h[2]); self.cmd(h[0] | h[1] << 8, d)
                    elif t == b"\2": h = f.read(4); hf, n = struct.unpack("<HH", h); self.acl(hf & 0xFFF, hf >> 12 & 3, f.read(n))
                    elif t == b"\x10" and (h := f.read(8)): # a request of the maker's own
                        r = self.chip.request(h, f.read(h[6] | h[7] << 8) if h[0] < 128 else b"") if self.chip else None
                        if h[0] & 128: self.out(b"\x10" + struct.pack("<H", 0xFFFF if r is None else len(r)) + (r or b""))
                    elif t == b"\x11": h = f.read(2); self.chip.bulk(f.read(h[0] | h[1] << 8))
                    elif t == b"\3":
                        h = f.read(3); hf, n = struct.unpack("<HB", h); d = f.read(n); r = self.headset
                        if r.sco == hf & 0xFFF: r.hear(d)
                        elif r.sco is not None: self.say("FAIL: voice for", hex(hf))
            except (ConnectionError, ValueError): pass
    def acl(self, h, pb, d):
        if len(d) > 251 and self.links.get(h) and self.links[h].le: self.say("FAIL: LE packet of", len(d))
        self.evt(0x13, struct.pack("<BHH", 1, h, 1))
        if r := self.links.get(h): r.acl(pb != 1, d)
    def beat(self, s):
        while s is self.s:
            time.sleep(.1)
            for r in self.all:
                if r.le and self.scan and r.h is None and r.awake:
                    a = bytes([r.random]) + r.air()
                    for t, d in [(0, r.adv())] + ([(4, r.rsp())] if self.scan == 2 else []): self.meta(2, bytes([1, t]) + a + bytes([len(d)]) + d + bytes([200]))
            self.le_try()
    def le_try(self):
        with self.lock:
            r = next((r for r in self.all if self.wait and r.le and r.h is None and r.awake and r.air() == self.wait[1:]), None)
            if not r: return
            w, self.wait = self.wait, None; h = 0x40 + self.all.index(r); self.links[h] = r; r.up(h)
        self.meta(1, struct.pack("<BHBB", 0, h, 0, w[0]) + w[1:] + struct.pack("<HHHB", 24, 0, 500, 0)); r.say("connected")
    def at(self, a): return next((r for r in self.all if not r.le and r.addr == a), None)
    def link(self, r): h = 0x20 + self.all.index(r); self.links[h] = r; r.up(h); self.evt(3, struct.pack("<BH", 0, h) + r.addr + b"\1\0")
    def drop(self, r, why=0x13):
        if getattr(r, "sco", None) is not None: self.unvoice(r, why)
        if r.h is not None: h = r.h; self.links.pop(h, None); r.down(); self.evt(5, struct.pack("<BHB", 0, h, why))
    def unvoice(self, r, why=0x13): h, r.sco = r.sco, None; r.say("voice ends"); self.evt(5, struct.pack("<BHB", 0, h, why))
    def call(self, r): self.evt(4, r.addr + r.cls.to_bytes(3, "little") + b"\1")
    def boot_cmd(self, op, d):
        if op == 0xFC05 and self.tlv:
            t = lambda k, v, n=4: bytes([k, n]) + v.to_bytes(n, "little")
            return self.done(op, b"\0" + t(0x10, 0x410) + t(0x11, 0x410) + t(0x12, 0x17 << 16 | 0x3700) + t(0x1C, 1 if self.boot else 3, 1) + t(0x1D, 0x1234, 2) + t(0x2F, 1, 1))
        if op == 0xFC05: return self.done(op, bytes([0, 0x37, 0x13, 0x10, 0x06 if not self.fw or self.boot else 0x23, 4, 0, 0, 0, 0]))
        if op == 0xFC0D: return self.done(op, bytes([0, 0, 0, 0, 0x10, 0, 0]) + bytes(14))
        if op == 0xFC09:
            self.fw += d[1:]; self.done(op); sfi = open(self.intel, "rb").read(); want = sfi[644:] if self.tlv else sfi[:384] + sfi[388:]
            if self.fw == want: self.say("firmware whole"); self.evt(0xFF, bytes([6, 0]) + struct.pack("<HB", 0xFC09, 0))
            elif not want.startswith(self.fw): self.say("FAIL: firmware damaged at", len(self.fw)); self.fw = want[:0]
            return
        if op == 0xFC01: self.say("start at", hex(struct.unpack("<I", d[4:8])[0])); self.boot = False; time.sleep(.2); return self.evt(0xFF, bytes([2, 0, 0, 0, 0, 0]))
        self.say("FAIL: command", hex(op), "to the boot loader")
    def cmd(self, op, d):
        if op == 0x0C03: # the controller starts anew: nobody is connected any more
            for r in [r for r in self.all if r.h is not None]: self.links.pop(r.h, None); r.down()
        if self.chip and self.chip.cmd(op, d): return
        if not self.chip and (self.boot or op == 0xFC05): return self.boot_cmd(op, d)
        A = d[:6]; r = self.at(A) if len(d) >= 6 else None; H = struct.unpack("<H", d[:2])[0] if len(d) >= 2 else 0; L = self.links.get(H)
        if op == 0x1001 and self.realtek: self.done(op, bytes([0, 10, 0x0B, 0, 10, 0x5D, 0, 0x61, 0x87])) # an RTL8761BU as it comes from the ROM
        elif op == 0xFC6D: self.done(op, b"\0\1")
        elif op == 0xFC61: self.done(op, bytes([0, self.key, 0]))
        elif op == 0xFC20:
            i = self.sent_fw = getattr(self, "sent_fw", -1) + 1; self.fw += d[1:]; self.done(op, bytes([0, d[0]]))
            if d[0] & 127 != (i if i < 128 else (i - 1) % 127 + 1): self.say("FAIL: piece", i, "is numbered", d[0] & 127)
            if d[0] & 128: self.say("patch whole" if self.fw == self.realtek else "FAIL: patch damaged"); self.realtek = None
        elif op == 0x1001: self.done(op, bytes([0, 9, 0, 0, 9, 2, 0, 0, 0]))
        elif op == 0x1009: self.done(op, b"\0" + self.addr)
        elif op == 0x1003: self.done(op, b"\0" + bytes([255, 255, 255, 255, 0xDB, 255, 0x5B, 0x87]))
        elif op == 0x1005: self.done(op, struct.pack("<BHBHH", 0, 1021, 64, 6, 8))
        elif op == 0x2002: self.done(op, struct.pack("<BHB", 0, 251, 4))
        elif op == 0x0C1A: self.scanmode = d[0]; self.done(op)
        elif op == 0x200C: self.scan = d[0] and self.scan_type + 1; self.done(op)
        elif op == 0x200B: self.scan_type = d[0]; self.done(op)
        elif op == 0x0401:
            self.stat(op)
            for r in self.all:
                if not r.le: n = r.name.encode(); self.evt(0x2F, b"\1" + r.addr + b"\1\0" + r.cls.to_bytes(3, "little") + b"\0\0" + bytes([206]) + (bytes([len(n) + 1, 9]) + n).ljust(240, b"\0"))
            threading.Timer(1, lambda: self.evt(1, b"\0")).start()
        elif op == 0x0419: self.stat(op); self.evt(7, b"\0" + A + (r.name.encode() if r else b"?").ljust(248, b"\0"))
        elif op == 0x0405: self.stat(op); r and self.link(r) or r or self.evt(3, b"\4\0\0" + A + b"\1\0")
        elif op == 0x0409: self.stat(op); self.link(r)
        elif op == 0x0406: self.stat(op); self.unvoice(self.headset, 0x16) if H == self.headset.sco else L and self.drop(L, 0x16)
        elif op == 0x0428: # a voice link: transparent, or CVSD over 16-bit samples
            self.stat(op); _, tx, rx, lat, vs, eff, pk_ = struct.unpack("<HIIHHBH", d); wide = vs & 3 == 3; self.deaf, no = max(0, self.deaf - 1), self.deaf
            if (tx, rx) != (8000, 8000) or not wide and vs != 0x60 or not L.enc: self.say("FAIL: voice link", d.hex())
            self.evt(0x2C, struct.pack("<BH", 0x0D if no else 0, 0x100) + L.addr + b"\2\x0c\2" + struct.pack("<HHB", 60, 60, 3 if wide else 2))
            if not no: L.voice(0x100, wide, not self.small)
        elif op == 0x0411: self.stat(op); self.evt(0x17, L.addr)
        elif op == 0x040B:
            self.done(op, b"\0" + A)
            if r.bonded == d[6:22]: self.evt(6, struct.pack("<BH", 0, r.h))
            else: self.evt(6, struct.pack("<BH", 6 if not r.bonded else 5, r.h))
        elif op == 0x040C: self.done(op, b"\0" + A); self.evt(0x31, A)
        elif op == 0x042B: self.done(op, b"\0" + A); self.evt(0x32, A + bytes([r.io, 0, 4])); r.number = 123456 if r.io == 3 else 402713; self.evt(0x33, A + struct.pack("<I", r.number))
        elif op == 0x042C: self.done(op, b"\0" + A); r.bonded = os.urandom(16); self.evt(0x36, b"\0" + A); self.evt(0x18, A + r.bonded + b"\4"); self.evt(6, struct.pack("<BH", 0, r.h)); r.say("paired")
        elif op == 0x042D: self.done(op, b"\0" + A); self.evt(0x36, b"\5" + A); self.evt(6, struct.pack("<BH", 5, r.h)); r.say("pairing refused")
        elif op == 0x0413: self.stat(op); L.enc = True; self.evt(8, struct.pack("<BHB", 0, H, 1))
        elif op == 0x200D: self.wait = bytes([d[5]]) + d[6:12]; self.stat(op, 0 if len(d) == 25 else 0x12); self.le_try()
        elif op == 0x200E: self.done(op); w, self.wait = self.wait, None; w and self.meta(1, b"\2" + bytes(17))
        elif op == 0x2019:
            self.stat(op); k = (rev(d[12:28]), struct.unpack("<H", d[10:12])[0], d[2:10])
            if L.key == k: L.enc = True; self.evt(8, struct.pack("<BHB", 0, H, 1)); L.encrypted()
            else: L.say("wrong key"); self.evt(8, struct.pack("<BHB", 6, H, 0))
        elif op == 0x2025: self.stat(op); self.sk = int.from_bytes(os.urandom(31), "big"); self.meta(8, b"\0" + pk(ec_mul(self.sk, G)))
        elif op == 0x2026: self.stat(op); q = unpk(d[:64]); self.meta(9, b"\0" + ec_mul(self.sk, q)[0].to_bytes(32, "little") if on_curve(q) else b"\x0b" + bytes(32))
        elif op == 0x2013: self.stat(op)
        else: self.done(op)

if __name__ == "__main__":
    import sys
    s = Sim(int(sys.argv[1]), sys.argv[2] if len(sys.argv) > 2 else None).start()
    for l in sys.stdin:
        try: print(eval(l, {"s": s}))
        except Exception as e: print(repr(e))
