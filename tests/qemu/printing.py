#!/usr/bin/env python3
"""Printers and scanners in QEMU, through CUPS and SANE.

    QEMU=... python3 tests/qemu/printing.py build/freetnu.iso [SUITE...]

Suites:
  net   a printer and scanner on the network, found by mDNS on a second cable
  ipp   the same machine on USB, with IPP over USB (tnu-printd)
  old   a laser printer on USB that wants PCL

The machine behind them is `ippeveprinter` of CUPS (macOS has it) with a
scanner added here. QEMU needs devices/dev-testprn.c. The packages come from
the network, or from PRINT_REPO=http://10.0.2.2:PORT (repo_server.py).
"""
import os, re, socket, struct, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__)); VM = os.path.join(HERE, "../../tools/vm.py")
PORT = int(os.environ.get("QS_PORT", "4720")); fails = []
def check(what, ok, more=""):
    print(("  ok    " if ok else "  FAIL  ") + what + ("" if ok or not more else f"  [{more}]"), flush=True)
    if not ok: fails.append(what)
    return ok
def vm(*a, t=120): return subprocess.run([sys.executable, VM, *a], env=dict(os.environ, VM_PORT=str(PORT)), capture_output=True, text=True, timeout=t + 60).stdout
def run(c, t=60): return vm("run", c, str(t), t=t).replace("\r", "")
def until(f, s=20):
    e = time.time() + s
    while time.time() < e:
        if f(): return True
        time.sleep(.5)
    return False

# ---------------------------------------------------------------- the machine

def jpeg(w, h):
    """a page: white, with a black square (each block of 8 by 8 of one colour: that needs no DCT)"""
    code = ["00", "010", "011", "100", "101", "110", "1110", "11110", "111110"]; bits, last = [], 0
    for y in range(0, h, 8):
        for x in range(0, w, 8):
            v = -128 if 100 < y < 200 and 100 < x < 200 else 127; d, last = v - last, v; k = abs(d).bit_length()
            bits.append(code[k] + (format(d if d > 0 else d + (1 << k) - 1, f"0{k}b") if k else "") + "0")
    b = "".join(bits); b += "1" * (-len(b) % 8); data = int(b, 2).to_bytes(len(b) // 8, "big").replace(b"\xff", b"\xff\0")
    seg = lambda m, d: b"\xff" + bytes([m]) + struct.pack(">H", 2 + len(d)) + d
    return (b"\xff\xd8" + seg(0xE0, b"JFIF\0\1\1\1\0\x64\0\x64\0\0") + seg(0xDB, b"\0" + b"\x08" * 64) + seg(0xC0, struct.pack(">BHHB", 8, h, w, 1) + b"\1\x11\0") + seg(0xC4, b"\0" + bytes([0, 1, 5, 1, 1, 1] + [0] * 10) + bytes(range(9)))
            + seg(0xC4, b"\x10" + bytes([1] + [0] * 15) + b"\0") + seg(0xDA, b"\1\1\0\0\x3f\0") + data + b"\xff\xd9")
W, H = 850, 1100
INPUT = f"""<scan:PlatenInputCaps><scan:MinWidth>16</scan:MinWidth><scan:MaxWidth>2550</scan:MaxWidth><scan:MinHeight>16</scan:MinHeight><scan:MaxHeight>3300</scan:MaxHeight><scan:MaxScanRegions>1</scan:MaxScanRegions>
<scan:SettingProfiles><scan:SettingProfile><scan:ColorModes><scan:ColorMode>Grayscale8</scan:ColorMode></scan:ColorModes><scan:DocumentFormats><pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat><scan:DocumentFormatExt>image/jpeg</scan:DocumentFormatExt></scan:DocumentFormats>
<scan:SupportedResolutions><scan:DiscreteResolutions><scan:DiscreteResolution><scan:XResolution>100</scan:XResolution><scan:YResolution>100</scan:YResolution></scan:DiscreteResolution></scan:DiscreteResolutions></scan:SupportedResolutions></scan:SettingProfile></scan:SettingProfiles></scan:PlatenInputCaps>"""
CAPS = f"""<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerCapabilities xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm"><pwg:Version>2.63</pwg:Version><pwg:MakeAndModel>Test Printer</pwg:MakeAndModel><pwg:SerialNumber>1234</pwg:SerialNumber><scan:Platen>{INPUT}</scan:Platen></scan:ScannerCapabilities>"""
STATUS = """<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerStatus xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm"><pwg:Version>2.63</pwg:Version><pwg:State>Idle</pwg:State></scan:ScannerStatus>"""

class Machine:
    """HTTP as the printer speaks it, on a socket: the scanner's part here, the rest from ippeveprinter."""
    def __init__(self, port):
        self.port, self.dir, self.pages, self.asked = port, tempfile.mkdtemp(), 0, []
        self.eve = subprocess.Popen(["ippeveprinter", "-d", self.dir, "-p", str(port + 1), "-r", "off", "-k", "Test Printer"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        l = socket.socket(); l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); l.bind(("127.0.0.1", port)); l.listen(8)
        threading.Thread(target=self.wait, args=(l,), daemon=True).start()
    def wait(self, l):
        while True: threading.Thread(target=self.talk, args=(l.accept()[0],), daemon=True).start()
    @staticmethod
    def message(f, answer=False, head_only=False):
        """One HTTP message as it is, and its first line"""
        raw = f.readline()
        if not raw: return None, ""
        first, n, chunked = raw.decode("latin1"), None, False
        while (l := f.readline()) not in (b"\r\n", b"\n", b""):
            k, _, v = l.decode("latin1").partition(":"); raw += l
            if k.lower() == "content-length": n = int(v)
            if k.lower() == "transfer-encoding": chunked = "chunked" in v.lower()
        raw += b"\r\n"
        if answer and first.split()[1].startswith("1"): return raw, first
        if head_only: return raw, first
        if chunked:
            while True:
                l = f.readline(); k = int(l.split(b";")[0], 16); raw += l + f.read(k + 2)
                if k == 0: break
        elif n: raw += f.read(n)
        return raw, first
    def talk(self, c):
        f = c.makefile("rb")
        try:
            while True:
                # (the head first: who sends "Expect: 100-continue" waits for the word)
                first = f.readline().decode("latin1")
                if not first: break
                head = first.encode("latin1"); n, chunked, expect = 0, False, False
                while (l := f.readline()) not in (b"\r\n", b"\n", b""):
                    k, _, v = l.decode("latin1").partition(":")
                    if k.lower() == "content-length": n = int(v)
                    if k.lower() == "transfer-encoding": chunked = "chunked" in v.lower()
                    if k.lower() == "expect": expect = True; continue
                    if k.lower() == "host": l = b"Host: localhost\r\n"
                    head += l
                if expect: c.sendall(b"HTTP/1.1 100 Continue\r\n\r\n")
                body = b""
                if chunked:
                    while True:
                        l = f.readline(); k = int(l.split(b";")[0], 16); body += l + f.read(k + 2)
                        if k == 0: break
                elif n: body = f.read(n)
                m, path = first.split()[:2]; self.asked.append(f"{m} {path}")
                if path.startswith("/eSCL"): c.sendall(self.scan(m, path)); continue
                e = socket.create_connection(("127.0.0.1", self.port + 1)); e.sendall(head + b"\r\n" + body); g = e.makefile("rb")
                while True:
                    raw, l = self.message(g, True, m == "HEAD")
                    if raw is None: raise OSError("no answer")
                    if l.split()[1].startswith("1"): continue
                    c.sendall(raw); break
                e.close()
        except (OSError, ValueError, IndexError) as e: self.asked.append(repr(e))
        c.close()
    def scan(self, m, path):
        a = lambda code, t, d, more="": f"HTTP/1.1 {code}\r\nContent-Type: {t}\r\nContent-Length: {len(d)}\r\n{more}\r\n".encode() + (d if isinstance(d, bytes) else d.encode())
        if path.endswith("ScannerCapabilities"): return a("200 OK", "text/xml", CAPS)
        if path.endswith("ScannerStatus"): return a("200 OK", "text/xml", STATUS)
        if m == "POST": self.pages = 1; return a("201 Created", "text/xml", "", f"Location: http://localhost:{self.port}/eSCL/ScanJobs/1\r\n")
        if path.endswith("NextDocument") and self.pages: self.pages = 0; return a("200 OK", "image/jpeg", jpeg(W, H))
        return a("200 OK" if m == "DELETE" else "404 Not Found", "text/xml", "")
    def printed(self): return sorted(x for x in os.listdir(self.dir) if re.match(r"\d", x))

# ---------------------------------------------------------------- its cable

class Cable:
    """The other end of a network card: a printer that tells its name by mDNS (192.168.77.2; it is reached at 10.0.2.2)"""
    def __init__(self, port, at):
        self.at = at; self.asked = 0; self.l = socket.socket(); self.l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); self.l.bind(("127.0.0.1", port)); self.l.listen(1)
        threading.Thread(target=self.go, daemon=True).start()
    def go(self):
        self.s, _ = self.l.accept(); f = self.s.makefile("rb")
        while (h := f.read(4)):
            d = f.read(struct.unpack(">I", h)[0])
            if d[12:14] == b"\x08\x00" and d[23] == 17 and d[36:38] == struct.pack(">H", 5353) and not d[14 + 20 + 8 + 2] & 0x80: self.query(d[42:], d)
    def query(self, q, frame):
        n, at, want = struct.unpack(">H", q[4:6])[0], 12, []
        for _ in range(n):
            name = []
            while q[at]:
                if q[at] & 0xC0: p = struct.unpack(">H", q[at:at + 2])[0] & 0x3FFF; at += 1; name += self.name(q, p); break
                name.append(q[at + 1:at + 1 + q[at]].decode()); at += 1 + q[at]
            at += 5; want.append(".".join(name).lower())
        if any(w.endswith(("_ipp._tcp.local", "_uscan._tcp.local")) or w == "printer.local" for w in want): self.asked += 1; self.answer(q, frame)
    def name(self, q, p):
        o = []
        while q[p] and not q[p] & 0xC0: o.append(q[p + 1:p + 1 + q[p]].decode()); p += 1 + q[p]
        return o + (self.name(q, struct.unpack(">H", q[p:p + 2])[0] & 0x3FFF) if q[p] else [])
    def answer(self, q, frame):
        nm = lambda *l: b"".join(bytes([len(x)]) + x.encode() for x in l) + b"\0"
        rr = lambda n, t, d, c=0x8001: n + struct.pack(">HHIH", t, c, 120, len(d)) + d
        txt = lambda *l: b"".join(bytes([len(x)]) + x.encode() for x in l)
        host = nm("printer", "local"); r = [rr(host, 1, socket.inet_aton("10.0.2.2"))]
        for svc, t in (("_ipp", txt("txtvers=1", "qtotal=1", "rp=ipp/print", "ty=Test Printer", "pdl=application/pdf,image/pwg-raster,image/urf,image/jpeg", "URF=CP1,IS1,MT1,RS300,SRGB24,W8,DM1", "UUID=6de6e2a4-4a0f-3e0c-6f1e-2f0c7ee2a4c0")),
                       ("_uscan", txt("txtvers=1", "ty=Test Printer", "rs=eSCL", "vers=2.63", "pdl=image/jpeg", "cs=grayscale", "is=platen", "duplex=F", "UUID=6de6e2a4-4a0f-3e0c-6f1e-2f0c7ee2a4c0"))):
            me = nm("Test Printer", svc, "_tcp", "local")
            r += [rr(nm(svc, "_tcp", "local"), 12, me, 1), rr(me, 33, struct.pack(">HHH", 0, 0, self.at) + host), rr(me, 16, t)]
            if svc == "_ipp": r.append(rr(nm("_universal", "_sub", svc, "_tcp", "local"), 12, me, 1))
        ip4, src = socket.inet_aton, socket.inet_aton("192.168.77.2"); port, = struct.unpack(">H", frame[34:36])
        def out(d, mac, dst, to):
            u = struct.pack(">HHHH", 5353, to, 8 + len(d), 0) + d
            ip = struct.pack(">BBHHHBBH4s4s", 0x45, 0, 20 + len(u), 1, 0, 255, 17, 0, src, dst); s = sum(struct.unpack(">10H", ip)); s = (s & 0xFFFF) + (s >> 16); s = (s & 0xFFFF) + (s >> 16)
            e = mac + b"\x52\x54\0\x77\0\x02\x08\0" + ip[:10] + struct.pack(">H", ~s & 0xFFFF) + ip[12:] + u
            self.s.sendall(struct.pack(">I", len(e)) + e)
        # to a port of its own: to it alone, with the question again (RFC 6762 6.7)
        if port != 5353: out(q[:2] + b"\x84\0" + q[4:6] + struct.pack(">HHH", len(r), 0, 0) + q[12:] + b"".join(r), frame[6:12], frame[26:30], port)
        else: out(struct.pack(">HHHHHH", 0, 0x8400, 0, len(r), 0, 0) + b"".join(r), b"\x01\0\x5e\0\0\xfb", ip4("224.0.0.251"), 5353)

# ---------------------------------------------------------------- suites

def boot(iso, extra):
    vm("start", iso, "--mem", "2G", "--", *extra); vm("wait", "login:", "90"); vm("login")
    repo = os.environ.get("PRINT_REPO"); add = f"echo 'repo universe {repo} stable' > /etc/tpkg/sources.list; " if repo else ""
    o = run(add + "for i in 1 2 3 4 5 6; do tpkg update 2>&1 | grep -q 'could not be updated' || break; sleep 3; done; tpkg install -y printing 2>&1 | tail -4; sleep 3; bootctl list | grep -E 'cupsd|avahi|printd'", 200)
    check("the package `printing` starts what it needs", o.count("running") >= 3, o)
def page(m, queue):
    n = len(m.printed()); o = run(f"echo 'Hello from FreeTNU' > /tmp/a.txt; lp -d {queue} /tmp/a.txt; sleep 6; lpstat -o; lpstat -W completed -o; tail -4 /var/log/cups/error_log", 60)
    check("a page is printed", until(lambda: len(m.printed()) > n, 30) and os.path.getsize(os.path.join(m.dir, m.printed()[-1])) > 1000, o)
def scan(m):
    # a pixel of the black square, one of the paper
    o = run("scanimage -L; scanimage --format=pnm > /tmp/s.pnm; n=$(wc -c < /tmp/s.pnm); echo size $n; for y in 150 600; do tail -c $(((850 * (1100 - y) - 150) * 3)) /tmp/s.pnm | head -c 3 | od -An -tx1; done", 90)
    check("the scanner is there", "Test Printer" in o, o); size = int((o.split("size ") + ["0"])[1].split()[0])
    check("a page is scanned", 0 < size - W * H * 3 < 100 and " 00 00 00" in o and " ff ff ff" in o, o + str(m.asked[-8:]))

def suite_net(iso):
    """Found by its name on the network."""
    m = Machine(PORT + 20); c = Cable(PORT + 30, PORT + 20)
    boot(iso, ["-netdev", f"socket,id=n2,connect=127.0.0.1:{PORT + 30}", "-device", "e1000,netdev=n2,mac=52:54:00:77:00:01"])
    o = run("ip addr add 192.168.77.1/24 dev em1; ip link set em1 up; sleep 6; lpstat -e; lpinfo -v | grep -v '^network [a-z]*$'", 60)
    check("the printer is found", "Test_Printer" in o and c.asked > 0, o); page(m, "Test_Printer"); scan(m)
    o = run("getent hosts printer.local; getent hosts nobody.local || echo none; tail -1 /etc/resolv.conf; tpkg remove -y printing localdns | tail -1; sleep 1; tail -1 /etc/resolv.conf; ps ax | grep -c '[t]nu-localdns'", 40)
    check("names in .local, and their end", "10.0.2.2" in o and "none" in o and "nameserver 127.0.0.53" in o and "nameserver 10.0.2.3" in o and o.strip().endswith("0"), o); m.eve.terminate()
def suite_ipp(iso):
    """IPP over USB: a queue of its own, without a question."""
    m = Machine(PORT + 24)
    boot(iso, ["-chardev", f"socket,id=p1,host=127.0.0.1,port={PORT + 24}", "-chardev", f"socket,id=p2,host=127.0.0.1,port={PORT + 24}", "-device", "usb-testprn,chardev=p1,chardev2=p2"])
    q = lambda: run("lpstat -v"); check("the queue is there", until(lambda: "Test_Printer" in q(), 30), run("lpstat -v; cat /var/lib/tnu-printd/log; dmesg | grep printd") + str(m.asked[-6:]))
    page(m, "FreeTNU_Test_Printer"); scan(m)
    o = run("cd /tmp; for i in 1 2 3 4 5 6; do curl -s http://localhost:60000/eSCL/ScannerCapabilities > c$i & done; wait; cat c1 c2 c3 c4 c5 c6 | grep -c ScannerCapabilities; echo", 40); check("six at once", o.count("6") >= 1, o); m.eve.terminate()
def suite_old(iso):
    """PCL for a laser printer."""
    got = tempfile.mktemp(); boot(iso, ["-chardev", f"file,id=p1,path={got}", "-device", "usb-testprn,chardev=p1,ipp=off"])
    check("the queue is there", until(lambda: "usb://" in run("lpstat -v"), 30), run("lpstat -v; cat /var/lib/tnu-printd/log; dmesg | grep printd; lpinfo -v"))
    o = run("Q=$(lpstat -v | sed -n 's/^device for \\([^:]*\\):.*/\\1/p' | head -1); echo Hello > /tmp/a.txt; lp -d $Q /tmp/a.txt; sleep 8; lpstat -o; tail -3 /var/log/cups/error_log", 60)
    d = lambda: open(got, "rb").read(); check("PCL arrives", until(lambda: b"\x1bE" in d() and len(d()) > 500, 30), o + repr(d()[:80]))

if __name__ == "__main__":
    a = sys.argv[1:]; names = a[1:] or ["net", "ipp", "old"]
    if not a: sys.exit(__doc__)
    for n in names:
        print("==", n, flush=True)
        try: globals()["suite_" + n](a[0])
        except Exception as e: check(f"{n} stopped: {e!r}", False)
        finally: vm("stop")
    print(f"{len(fails)} failed" if fails else "all passed"); sys.exit(bool(fails))
