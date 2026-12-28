"""How Bluetooth chips of several makers are given their firmware: the side of
the chip, for btsim.py. Every one has a made-up firmware (`files`, by their
names below /lib/firmware) and complains (FAIL) when it gets something else."""
import random, struct, time

class Chip:
    ids, more, files = (0, 0), "", {}
    alive = False # answers commands like any controller
    sim = None
    def say(self, *a): self.sim.say(*a)
    def cmd(self, op, d):
        """a command: True, it was for the loader"""
        if self.alive: return False
        if op != 0x0C03: self.say("FAIL: command", hex(op), "without a firmware") # (whether it lives may be asked)
        return True
    def request(self, r, d): self.say("FAIL: request", r.hex())
    def bulk(self, d): self.say("FAIL: data without a request")

class Mediatek(Chip):
    """MT7921: orders, answers when asked for, sections"""
    ids = (0x0E8D, 0x7961)
    def __init__(self, stumble=False, chip=0x7961):
        r = random.Random(5); self.chip, self.stumble = chip, stumble; self.regs = {0x80000008: 0, 0x70010200: chip, 0x80021004: 0x8A00_0001, 0x70010020: 0}; self.mem = {0x70002610: 0, 0x70028610: 0x5500, 0x70002510: 0}
        self.parts = [r.randbytes(n) for n in (61000, 0, 500, 250, 100)]; heads, body = b"", b""
        for i, p in enumerate(self.parts): heads += struct.pack("<III", i, 96 + 64 * 5 + len(body), len(p)) + struct.pack("<13I", 0x900000 + i, len(p), i, 0, 7, 1, 0, *[i * 17] * 6); body += p
        self.maps = [heads[64 * i + 12:64 * i + 64] for i in range(5)]
        f = b"20260101120000ab" + b"ALPS" + struct.pack("<HHII", 0x8A10, 0x5A5A, 0, 0) + struct.pack("<16I", 1, 2, 3, 5, *[0] * 12) + heads + body
        name = {0x7961: "BT_RAM_CODE_MT7961_1_2_hdr.bin", 0x7925: "mt7925/BT_RAM_CODE_MT7925_1_2_hdr.bin"}[chip]
        self.files = {"mediatek/" + name: f}; self.reply, self.later, self.part, self.got, self.whole = None, 0, None, b"", {3}
    def answer(self, op, flag, more=b""): self.reply = bytes([0xE4, 5 + len(more), 2, op]) + struct.pack("<H", 1 + len(more)) + bytes([flag]) + more; self.later = 3
    def cmd(self, op, d):
        if op != 0xFC6F: return super().cmd(op, d)
        way, o, n, flag = struct.unpack("<BBHB", d[:5]); d = d[5:]
        if way != 1 or n != len(d) + 1: self.say("FAIL: order", o, "of length", n)
        if self.reply: self.say("FAIL: an order before the answer to the last")
        if o == 1 and flag == 0:
            self.part = next((i for i, m in enumerate(self.maps) if d == b"\0" + m), None); self.got = b""
            if self.part in (None, 1): self.say("FAIL: section", self.part)
            self.answer(1, 2 if self.part in self.whole else 0)
        elif o == 1:
            p = self.parts[self.part]; want = 1 if not self.got else 3 if len(self.got) + len(d) == len(p) else 2; self.got += d
            if flag != want or not p.startswith(self.got): self.say("FAIL: piece at", len(self.got), "flag", flag, "and not", want)
            if self.stumble and len(self.got) > 30000: self.stumble = False; self.say("stumbles"); self.answer(1, 1); return True
            if self.got == p: self.whole.add(self.part)
            self.answer(1, 0)
        elif o == 6:
            if len(self.whole) != 4 or self.mem.get(0x74011890) != 0x10001 or (flag, d) != (0, b"\1"): self.say("FAIL: turned on too early", self.whole, flag, d)
            self.say("firmware whole"); self.alive = True; self.answer(6, 0)
        else: self.say("FAIL: order", o)
        return True
    def request(self, r, d):
        ty, req, hi, lo, n = struct.unpack("<BBHHH", r); reg = hi << 16 | lo
        if (ty, req) == (0xC0, 0x63): return struct.pack("<I", self.regs[reg])
        if (ty, req) == (0xDE, 1): return struct.pack("<I", self.mem.get(reg, 0))
        if (ty, req) == (0x5E, 2):
            v, = struct.unpack("<I", d); was, self.mem[reg] = self.mem.get(reg, 0), v
            if (reg, v & 1) == (0x70002610, 0) and was & 1 or (reg, v & 0x2021) == (0x70028610, 0x2021): self.say("reset"); self.whole = {3}; self.reply = None; self.mem[0x70002510] = 0x100
            return
        if (ty, req, hi, lo, n) == (0xC0, 1, 48, 0, 64):
            if self.reply is None: return b""
            self.later -= 1
            if self.later > 0: return b""
            a, self.reply = self.reply, None; return a
        return super().request(r, d)

class OldMediatek(Mediatek):
    """MT7668: a patch, then a function to be turned on"""
    def __init__(self): self.regs = {0x80000008: 0, 0x70010200: 0x7668}; self.mem = {}; self.fw = random.Random(6).randbytes(40030); self.files = {"mediatek/mt7668pr2h.bin": self.fw}; self.reply, self.got, self.ram, self.asked, self.on = None, b"", False, 0, False
    def cmd(self, op, d):
        if op == 0xFC7A: self.say("sleeps", d.hex()); self.sim.done(op); return True
        if op != 0xFC6F: return Chip.cmd(self, op, d)
        o, flag, d = d[1], d[4], d[5:]; p = self.fw[30:]
        if o == 0x17: self.answer(o, 2)
        elif (o, flag, d) == (6, 3, b"\1"): self.ram = True; self.answer(o, 0)
        elif o == 1:
            self.got += d
            if not self.ram or not p.startswith(self.got) or flag != (1 if len(self.got) == 250 else 3 if self.got == p else 2): self.say("FAIL: piece at", len(self.got))
            self.answer(o, 0)
        elif (o, flag) == (7, 4): self.say("firmware whole" if self.got == p else "FAIL: started too early"); self.answer(o, 0)
        elif (o, flag, d) == (6, 4, b"\0"): self.asked += 1; self.answer(o, 0, b"\4\x20" if self.asked < 4 else b"\4\4" if self.on else b"\0\0")
        elif (o, flag, d) == (6, 0, b"\1"): self.on = self.alive = True; self.say("turned on"); self.answer(o, 0)
        else: self.say("FAIL: order", o, flag, d.hex())
        return True

class Loader(Chip):
    """A request with the head of a file, then the file through the data endpoint"""
    want = None # the name of the file that is coming, its rest
    def begin(self, d):
        n = next((n for n, f in self.files.items() if f.startswith(d) and n not in self.had), None)
        if n is None or len(d) != self.head(n): self.say("FAIL: head of", len(d), "bytes for", n)
        else: self.want = [n, self.files[n][len(d):]]
    def bulk(self, d):
        if not self.want or not self.want[1].startswith(d): self.say("FAIL: file damaged"); return
        n, self.want[1] = self.want[0], self.want[1][len(d):]
        if not self.want[1]: self.sim.out(b"\x12"); self.want = None; self.had.append(n); self.say("got", n); self.whole(n)

class Qualcomm(Loader):
    """QCA6174 (the ROM 3.2), and the WCN6855 with settings for its board"""
    ids = (0x0CF3, 0xE300); alive = True
    def __init__(self, rom=0x302, newer=True):
        r = random.Random(7); self.rom, self.patch, self.state, self.had = rom, 0x10, 0, []; wcn = rom >> 16
        h = 40 if wcn else 28; f = bytearray(r.randbytes(h + 70001)); f[16:22] = struct.pack("<HHH", rom >> 16, rom & 0xFFFF, 0x3E8 if newer else 0x10)
        self.ram, self.board = (0x400C1211, b"\1\4\0\x80") if wcn else (0, bytes(4))
        self.names = f"qca/rampatch_usb_{rom:08x}.bin", f"qca/nvm_usb_{rom:08x}{'_gf_0104' if wcn else ''}.bin"; self.files = {self.names[0]: bytes(f), self.names[1]: b"\2\x20\0\0" + r.randbytes(2000)}
        if wcn: self.ids = (0x0489, 0xE0CC)
        self.heads, self.deaf = (h, 4), 0
    def head(self, n): return self.heads[self.names.index(n)]
    def whole(self, n):
        if n == self.names[0]: self.state |= 0x80; self.patch = 0x3E8
        else: self.state |= 0x40; self.deaf = time.time() + .08 if self.rom >> 16 else 0; self.say("firmware whole")
    def cmd(self, op, d):
        if time.time() < self.deaf: self.say("FAIL: a command while it starts")
        return False
    def request(self, r, d):
        if r[:2] == b"\xc0\x09": return struct.pack("<III", self.rom, self.patch, self.ram) + self.board
        if r[:2] == b"\xc0\x05": return bytes([self.state])
        if r[:2] == b"\x40\x01": return self.begin(d)
        return super().request(r, d)

class Ar3012(Loader):
    """comes back as another release of itself"""
    ids = (0x0CF3, 0x3004); names = "ar3k/AthrBT_0x11020000.dfu", "ar3k/ramps_0x11020000_40.dfu"
    def __init__(self): r = random.Random(8); self.files = {self.names[0]: r.randbytes(38000) + struct.pack("<II", 0x11020000, 9), self.names[1]: r.randbytes(900)}; self.state, self.had = 1, []
    def head(self, n): return 20
    def whole(self, n): self.state |= 0x80 if n == self.names[0] else 0x40
    def request(self, r, d):
        if r[:2] == b"\xc0\x09": return struct.pack("<IIIB", 0x11020000, 8, 0, 1) + bytes(7)
        if r[:2] == b"\xc0\x05": return bytes([self.state])
        if r[:2] == b"\x40\x01": return self.begin(d)
        if r[:2] == b"\x40\x07": self.state = self.state & 0xC0 | 0x0E; return
        if r[:2] == b"\x40\x0a":
            if self.state != 0xCE: self.say("FAIL: comes back in state", hex(self.state))
            self.say("firmware whole"); self.alive = True; self.sim.out(b"\x13" + struct.pack("<HH", 2, 0x3004)); return
        return super().request(r, d)
class Ar3011(Loader):
    """not a controller until it has its firmware"""
    ids = (0x0CF3, 0x3000)
    def __init__(self): self.files = {"ath3k-1.fw": random.Random(9).randbytes(246804)}; self.had = []
    def head(self, n): return 20
    def whole(self, n): self.say("firmware whole"); self.alive = True; time.sleep(.2); self.sim.out(b"\x13" + struct.pack("<HH", 1, 0x3005))
    def request(self, r, d): return self.begin(d) if r[:2] == b"\x40\x01" else super().request(r, d)

class Broadcom(Chip):
    """BCM20702A1: commands out of a file"""
    ids, more = (0x0A5C, 0x21E8), ",class=255"; alive = True
    def __init__(self): r = random.Random(10); self.list = [(0xFC4C, r.randbytes(r.randrange(5, 255))) for _ in range(150)] + [(0xFC4E, b"\xff" * 4)]; self.files = {"brcm/BCM20702A1-0a5c-21e8.hcd": b"".join(struct.pack("<HB", o, len(d)) + d for o, d in self.list)}; self.at = None
    def cmd(self, op, d):
        if op == 0x1001: self.sim.done(op, struct.pack("<BBHBHH", 0, 6, 0x1000, 6, 15, 0x220E))
        elif op == 0xFC5A: self.sim.done(op, struct.pack("<BHH", 0, *self.ids))
        elif op == 0xFC2E: self.at = 0; self.sim.done(op)
        elif self.at is not None and self.at < len(self.list):
            if (op, d) != self.list[self.at]: self.say("FAIL: command", self.at, "of the file")
            self.at += 1; self.sim.done(op)
            if self.at == len(self.list): self.say("firmware whole")
        else: return False
        return True

class IntelRom(Chip):
    """Wireless 7260: commands, and the events that must come"""
    ids = (0x8087, 0x07DC); alive = True
    def __init__(self, broken=False):
        r = random.Random(11); self.patch, self.mode, self.at, self.woken = 0, False, 0, False; cc = lambda op, s=0: b"\x0e\4\1" + struct.pack("<HB", op, s)
        self.list = [(0xFC8E, d := r.randbytes(r.randrange(1, 250)), [cc(0xFC8E)]) for _ in range(120)] + [(0xFC2F, b"\1\2", [b"\x0f\4\0\1\x2f\xfc", b"\xff\3\x11\x22\x33"]), (0xFC8E, b"\0", [cc(0xFC8E)])]
        if broken: self.list[60][2][0] = cc(0xFC8E, 1)
        self.broken = broken; self.files = {"intel/ibt-hw-37.7.10-fw-1.80.2.3.d.bseq": b"".join(b"\1" + struct.pack("<HB", o, len(d)) + d + b"".join(b"\2" + e for e in ev) for o, d, ev in self.list)}
    def cmd(self, op, d):
        if op == 0x0C03: self.woken = True; return False
        if not self.woken: self.say("FAIL: command", hex(op), "before a reset"); return True
        if op == 0xFC05: self.sim.done(op, bytes([0, 0x37, 7, 0x10, 1, 0x80, 2, 3, 0xD, self.patch]))
        elif op == 0xFC11:
            self.sim.done(op); self.mode = d[0] == 1
            if d == b"\0\2": self.say("firmware whole" if self.at == len(self.list) else "FAIL: patch damaged"); self.patch = 1
            elif d == b"\0\1": self.say("patch given up")
        elif self.mode and self.at < len(self.list):
            o, w, ev = self.list[self.at]; self.at += 1
            if (op, d) != (o, w): self.say("FAIL: command", self.at, "of the file")
            for e in ev: self.sim.evt(e[0], b"\1" + e[3:5] + b"\0" if self.broken and e[-1:] == b"\1" else e[2:])
        else: return False
        return True

class IntelTwice(Chip):
    """BE201 and later: a loader for the loader. `newest`: the header with three signatures"""
    ids = (0x8087, 0x0037)
    def __init__(self, newest=False):
        r = random.Random(12); self.hw = 0x20 if newest else 0x1E; self.state, self.got, self.line = 1, b"", None
        self.names = "intel/ibt-0190-0191-iml.sfi", "intel/ibt-0190-0191-pci.sfi", "intel/ibt-0190-0191-pci.ddc"; self.files, self.want = {}, {}
        for i, n in enumerate(self.names[:2]):
            body = b"".join(struct.pack("<HB", 0xFC8E, 101) + r.randbytes(101) for _ in range(40 + 300 * i)) + struct.pack("<HBI", 0xFC0E, 4, 0x1000 + i) + b"\x8e\xfc\0" * 3
            h = bytearray(r.randbytes(2116 if newest else 964)); h[8:12] = b"\0\x97\6\0" if newest else b"\0\0\1\0"
            if not newest: h[652:656] = b"\0\0\2\0"
            self.files[n] = bytes(h) + body
            self.want[i + 1] = ([(0, h[:128]), (3, h[128:224]), (2, h[224:320]), (5, h[320:372]), (4, h[372:])] if newest else [(0, h[644:772]), (3, h[772:868]), (2, h[868:])]) + [(1, body)]
        self.files[self.names[2]] = b"\3\1\2\3\2\4\5"; self.sent, self.ddc = [], b""
    @property
    def alive(self): return self.state == 3
    def cmd(self, op, d):
        s = self.sim; s.boot = self.state != 3
        if op == 0xFC05:
            t = lambda k, v, n=4: bytes([k, n]) + v.to_bytes(n, "little"); s.done(op, b"\0" + t(0x10, 0x01000900) + t(0x11, 0x01000910) + t(0x12, self.hw << 16 | 0x3700) + t(0x1C, self.state, 1) + t(0x2F, 1, 1) + (b"\x50\4pci\0" if self.state == 2 else b""))
        elif op == 0xFC09:
            if self.sent and self.sent[-1][0] == d[0]: self.sent[-1][1] += d[1:]
            else: self.sent.append([d[0], bytearray(d[1:])])
            s.done(op); w = self.want[self.state]
            if len(self.sent) == len(w) and len(self.sent[-1][1]) == len(w[-1][1]):
                self.say(("loader" if self.state == 1 else "firmware") + " whole" if [(k, bytes(b)) for k, b in self.sent] == [(k, bytes(b)) for k, b in w] else "FAIL: firmware damaged"); s.evt(0xFF, bytes([6, 0]) + struct.pack("<HB", 0xFC09, 0))
        elif op == 0xFC01:
            if d[4:8] != struct.pack("<I", 0x0FFF + self.state): self.say("FAIL: start at", d.hex())
            self.state += 1; self.sent = []; time.sleep(.1); s.evt(0xFF, bytes([2, 0, 0, 0, 0, 0])); s.boot = self.state != 3
        elif op == 0xFC0A: self.line = (self.state, d); s.done(op)
        elif op == 0xFC8B and self.state == 3: self.ddc += d; s.done(op)
        else: return super().cmd(op, d)
        return True
