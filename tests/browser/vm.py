"""A computer in QEMU for bench.py: x86 (emulated on a Mac, KVM on Linux) or 64-bit ARM (at full speed on a Mac with such a
processor). Its serial console, its keyboard, mouse and wheel, its screen.
QEMU=PROGRAM: another QEMU for x86; QEMU_CARD="virtio-vga-gl": another card; QEMU_NESTED=1: that QEMU runs in a machine of its
own (its sockets are then ports, and this computer is one network further away)."""
import json, os, platform, random, re, socket, struct, subprocess, sys, time, zlib
HERE = os.path.dirname(os.path.abspath(__file__)); ROOT = os.path.dirname(os.path.dirname(HERE))
CLEAN = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b[()][A-Z0-9]|\r")

class Machine:
    def __init__(self, iso, arm, port, out, w=1920, h=1080, mem="6G", smp=4, options="", more=[], net=""):
        self.port, self.w, self.h, self.out = port, w, h, out; self.qmp = os.path.join(out, "q"); deep = os.environ.get("QEMU_NESTED"); same = arm == (platform.machine() in ("arm64", "aarch64"))
        fast = ["-accel", "hvf" if sys.platform == "darwin" else "kvm", "-cpu", "host"] if same and (sys.platform == "darwin" or os.path.exists("/dev/kvm")) else ["-accel", "tcg,thread=multi", "-cpu", "max"]
        self.fast = "tcg" not in fast[1]
        if arm:
            uefi = next(f for f in ("/opt/homebrew/share/qemu/edk2-aarch64-code.fd", "/usr/share/AAVMF/AAVMF_CODE.fd", "/usr/share/qemu/edk2-aarch64-code.fd") if os.path.exists(f))
            a = ["qemu-system-aarch64", "-M", "virt,gic-version=3", "-drive", f"if=pflash,format=raw,readonly=on,file={uefi}", "-device", f"virtio-gpu-pci,xres={w},yres={h}", "-drive", f"if=none,id=i,file={iso},format=raw,readonly=on", "-device", "virtio-blk-pci,drive=i,bootindex=0"]
        else:
            a = [os.environ.get("QEMU", "qemu-system-x86_64"), "-M", "q35", "-vga", "none", "-device", os.environ.get("QEMU_CARD", "VGA,vgamem_mb=64") + f",xres={w},yres={h}", "-drive", f"if=none,id=i,file={iso},format=raw,snapshot=on", "-device", "ide-hd,drive=i,bootindex=0"]
            if options: f = os.path.join(out, "options.txt"); open(f, "w").write(options); a += ["-fw_cfg", "name=opt/freetnu.cmdline,file=" + f]
        net_ = ["-netdev", "user,id=n0" + (",net=10.5.0.0/24" if deep else "")]
        if net: import line; self.line = line.Line(port, net); net_ = self.line.args
        a += [*fast, "-m", mem, "-smp", str(smp), "-display", "none", "-no-reboot", "-serial", f"tcp:127.0.0.1:{port},server=on,wait=off,logfile={out}/serial.txt", "-qmp", f"tcp:127.0.0.1:{port + 1},server=on,wait=off" if deep else f"unix:{self.qmp},server=on,wait=off",
              "-device", "qemu-xhci", "-device", "usb-kbd", "-device", "usb-tablet", *net_, "-device", "virtio-net-pci,netdev=n0" if arm else "e1000e,netdev=n0", *more]
        self.p = subprocess.Popen(["nice", *a], stdin=subprocess.DEVNULL, stderr=open(os.path.join(out, "qemu.txt"), "w")); open(os.path.join(out, "pid"), "w").write(str(self.p.pid)); self.join()
    def join(self):
        deep = os.environ.get("QEMU_NESTED")
        for _ in range(100 if not deep else 600):
            try:
                self.s = socket.create_connection(("127.0.0.1", self.port), 2)
                if deep: self.q = socket.create_connection(("127.0.0.1", self.port + 1), 2); self.q.settimeout(3); self.q.recv(1, socket.MSG_PEEK); self.q.settimeout(None)
                else: self.q = socket.socket(socket.AF_UNIX); self.q.connect(self.qmp)
                break
            except OSError: time.sleep(.1)
        else: raise SystemExit(open(os.path.join(self.out, "qemu.txt")).read())
        self.f = self.q.makefile("rw"); self.f.readline(); self.ask("qmp_capabilities")
    def ask(self, what, **a):
        self.f.write(json.dumps({"execute": what, "arguments": a}) + "\n"); self.f.flush()
        while True:
            r = json.loads(self.f.readline() or '{"error": "gone"}')
            if "return" in r or "error" in r: return r
    # ---- the console
    def until(self, done, secs):
        buf = b""; end = time.time() + secs; self.s.settimeout(.3)
        while time.time() < end:
            try: d = self.s.recv(65536)
            except socket.timeout: continue
            if not d: raise SystemExit("the machine has stopped")
            buf += d; t = CLEAN.sub("", buf.decode("utf-8", "replace"))
            if done(t): return t, True
        return CLEAN.sub("", buf.decode("utf-8", "replace")), False
    def say(self, t): self.s.sendall(t.encode())
    def run(self, cmd, secs=30):
        """Runs a command at the prompt and gives back what it said."""
        m = f"ZZ{random.randrange(10**6)}Q"; self.say(f'echo B""{m}; ' + cmd + (" " if cmd.rstrip().endswith("&") else "; ") + f'echo {m}""=$?\n'); t, ok = self.until(lambda t: re.search(m + r"=\d+", t), secs)
        # (a slow machine shows the typed line two times: what counts begins after the word that the command says itself)
        t = t[t.rfind("B" + m) + len(m) + 1:].lstrip("\n") if "B" + m in t else t; r = re.search(m + r"=(\d+)", t); self.status = int(r[1]) if r else 124
        return t[:r.start()] if r else t + f"\n[no answer after {secs} s]"
    # ---- hands
    def key(self, *k): self.ask("send-key", keys=[{"type": "qcode", "data": x} for x in k])
    def write(self, t):
        for c in t: self.key(*(["shift", c.lower()] if c.isupper() else [{" ": "spc", ".": "dot", "/": "slash", "-": "minus", "\n": "ret"}.get(c, c)])); time.sleep(.08)
    def move(self, x, y): self.ask("input-send-event", events=[{"type": "abs", "data": {"axis": n, "value": int(v * 32767 / m)}} for n, v, m in (("x", x, self.w), ("y", y, self.h))])
    def press(self, b="left"):
        for d in (True, False): self.ask("input-send-event", events=[{"type": "btn", "data": {"button": b, "down": d}}]); time.sleep(.06)
    def click(self, x, y): self.move(x, y); time.sleep(.15); self.press()
    def wheel(self, up=False): self.ask("input-send-event", events=[{"type": "btn", "data": {"button": "wheel-up" if up else "wheel-down", "down": d}} for d in (True, False)])
    # ---- eyes
    def shot(self, png):
        f = os.path.join(self.out, "s.ppm"); r = self.ask("screendump", filename=f); time.sleep(.3)
        for _ in range(20):
            if os.path.exists(f): break
            time.sleep(.2)
        else: print("no picture of the screen:", r, flush=True); return
        b = open(f, "rb").read(); m = re.match(rb"P6\s+(\d+)\s+(\d+)\s+\d+\s", b); w, h, px = int(m[1]), int(m[2]), b[m.end():]; os.remove(f)
        raw = b"".join(b"\0" + px[y * w * 3:(y + 1) * w * 3] for y in range(h)); part = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
        open(png, "wb").write(b"\x89PNG\r\n\x1a\n" + part(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + part(b"IDAT", zlib.compress(raw, 6)) + part(b"IEND", b""))
    def stop(self):
        self.p.terminate()
        try: self.p.wait(10)
        except subprocess.TimeoutExpired: self.p.kill()
