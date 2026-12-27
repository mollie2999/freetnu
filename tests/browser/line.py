"""The line between the computer in QEMU and the world, as it is at home: far away, it loses packets, its name server has its ways.
Ethernet frames come and go as UDP datagrams (-netdev dgram); beyond the line is QEMU's own network.
  delay=40   there and back, ms     loss=1   per cent, each way     rate=20   Mbit/s towards the computer
  dns=       names in .test are the host (10.0.2.2); the question for an IPv6 address: none (there is none, the default),
             silent (never answered), dead (an address where nobody answers)
  dnsloss=   per cent of the questions for names that get lost
  closed=1   nothing else but the host can be reached"""
import heapq, random, select, socket, struct, threading, time

class Line:
    def __init__(self, port, spec):
        o = dict(x.split("=") for x in spec.split(",") if x); self.half = float(o.get("delay", 0)) / 2000; self.loss = float(o.get("loss", 0)) / 100; self.rate = float(o.get("rate", 0)) * 125000; self.dns = o.get("dns", "none"); self.dnsloss = float(o.get("dnsloss", 0)) / 100; self.closed = o.get("closed") == "1"
        self.a, self.b = self.end(port + 3), self.end(port + 4); self.ways = {self.a: ("127.0.0.1", port + 2), self.b: ("127.0.0.1", port + 5)}; self.asked = []; self.lost = self.sent = 0
        d = lambda i, here, there: f"dgram,id={i},local.type=inet,local.host=127.0.0.1,local.port={here},remote.type=inet,remote.host=127.0.0.1,remote.port={there}"
        self.args = ["-netdev", d("n0", port + 2, port + 3), "-netdev", "user,id=u0", "-netdev", "hubport,id=h0,hubid=1,netdev=u0", "-netdev", d("d1", port + 5, port + 4), "-netdev", "hubport,id=h1,hubid=1,netdev=d1"]
        threading.Thread(target=self.run, daemon=True).start()
    def end(self, port):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20); s.bind(("127.0.0.1", port)); return s
    def run(self):
        wait, n, free = [], 0, 0.0
        while True:
            now = time.time()
            while wait and wait[0][0] <= now:
                _, _, to, f = heapq.heappop(wait)
                try: to.sendto(f, self.ways[to])
                except OSError: pass  # (nobody there yet, or no more)
            for s in select.select([self.a, self.b], [], [], max(0, wait[0][0] - now) if wait else 1)[0]:
                try: f = s.recv(65536)
                except OSError: continue
                out = s is self.a; now = time.time(); n += 1; at = now + self.half
                if out and (r := self.name(f)) is not None:
                    if r: heapq.heappush(wait, (now + 2 * self.half, n, self.a, r))
                    continue
                if self.closed and out and self.far(f): continue
                self.sent += 1
                if len(f) > 60 and random.random() < self.loss: self.lost += 1; continue
                if self.rate and not out: free = max(free, now) + len(f) / self.rate; at = free + self.half
                heapq.heappush(wait, (at, n, self.b if out else self.a, f))
    def far(self, f): return f[12:14] == b"\x08\x00" and f[30:33] != b"\x0a\x00\x02" and f[30] < 224 and f[30:34] != b"\xff" * 4 or f[12:14] == b"\x86\xdd" and f[38] >> 5 == 1
    def name(self, f):
        """None: not a question about a name of ours; else what is answered (nothing: b"")."""
        if f[12:14] != b"\x08\x00" or f[23] != 17: return None
        u = 14 + (f[14] & 15) * 4; q = f[u + 8:]
        if f[u + 2:u + 4] != b"\0\x35" or len(q) < 17: return None
        i = 12; w = []
        while q[i]: w.append(q[i + 1:i + 1 + q[i]].decode("ascii", "replace")); i += 1 + q[i]
        ty = struct.unpack(">H", q[i + 1:i + 3])[0]; self.asked.append((time.time(), ".".join(w), ty)); ours = w[-1].lower() == "test"
        if not ours and not self.closed: return None
        if random.random() < self.dnsloss: return b""
        a = b""
        if ours and ty == 1: a = bytes((10, 0, 2, 2))
        if ours and ty == 28 and self.dns == "silent": return b""
        if ours and ty == 28 and self.dns == "dead": a = socket.inet_pton(socket.AF_INET6, "fec0::dead")
        d = q[:2] + (b"\x81\x80" if ours else b"\x81\x83") + b"\0\x01" + struct.pack(">H", 1 if a else 0) + b"\0\0\0\0" + q[12:i + 5] + (b"\xc0\x0c" + struct.pack(">HHIH", ty, 1, 5, len(a)) + a if a else b"")
        ip = bytearray(struct.pack(">BBHHHBBH", 0x45, 0, 28 + len(d), 0, 0, 64, 17, 0) + f[30:34] + f[26:30]); c = sum(struct.unpack(">10H", ip)); c = (c & 0xffff) + (c >> 16); c = (c & 0xffff) + (c >> 16); ip[10:12] = struct.pack(">H", 0xffff - c)
        return f[6:12] + f[:6] + b"\x08\x00" + bytes(ip) + f[u + 2:u + 4] + f[u:u + 2] + struct.pack(">HH", 8 + len(d), 0) + d
