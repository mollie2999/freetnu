#!/usr/bin/env python3
"""Bluetooth against the simulated radio (btsim.py), without a desktop:
firmware, search, pairing of four kinds, keyboards and mice as input devices,
coming back by themselves, keys that survive a restart.

    QEMU=... python3 tests/qemu/bluetooth.py build/freetnu.iso [SUITE...]

The suites `voice` and `voice1` (a headset with a microphone, spoken to and
listened to through PipeWire, whose packages come from the network) are not
among those that run by default.
"""
import array, http.server, io, math, os, random, struct, subprocess, sys, tempfile, threading, time, wave
from btsim import Sim
HERE = os.path.dirname(os.path.abspath(__file__)); VM = os.path.join(HERE, "..", "..", "tools", "vm.py")
PORT = int(os.environ.get("QS_PORT", "4690"))
RADIO = PORT + 100; bad = []
def check(what, ok, more=""):
    print(("  ok    " if ok else "  FAIL  ") + what + ("" if ok else f"  [{str(more)[-600:]}]"), flush=True)
    if not ok: bad.append(what)
    return ok
def vm(*a, t=120): return subprocess.run([sys.executable, VM, *a], env=dict(os.environ, VM_PORT=str(PORT)), capture_output=True, text=True, timeout=t + 60).stdout
def run(c, t=60): return vm("run", c, str(t), t=t)
def until(f, s=20):
    end = time.monotonic() + s
    while time.monotonic() < end:
        if (r := f()): return r
        time.sleep(.2)
    return f()

def boot(iso, sim={}, ids="", extra=[], mem="1G"):
    global RADIO; RADIO += 1
    s = Sim(RADIO, **sim).start()
    vm("start", iso, "--mem", mem, "--smp", "2", "--", "-snapshot", "-chardev", f"socket,id=bt,host=127.0.0.1,port={RADIO}", "-device", "qemu-xhci,id=x", "-device", "usb-testbt,bus=x.0,chardev=bt" + ids, *extra)
    vm("wait", "login:", "100", t=110); time.sleep(1); vm("login")
    return s

def events(dev, act, s=2):
    """What an input device says while `act` happens: (type, code, value)"""
    run(f"rm -f /tmp/ev; (timeout {s + 2} cat {dev} > /tmp/ev &) ; sleep 0.5")
    act(); time.sleep(s)
    out = run("sleep 2; od -An -v -tx1 -w24 /tmp/ev")
    v = []
    for l in out.splitlines():
        h = l.split()
        if len(h) == 24 and all(len(x) == 2 for x in h):
            try: v.append(struct.unpack("<HHi", bytes.fromhex("".join(h))[16:]))
            except ValueError: pass
    return v

def suite_basic(iso):
    s = boot(iso)
    check("the cryptography", "cryptography ok" in run("/usr/libexec/tnu-btd --selftest"))
    check("the controller", "00:1A:7D:DA:71:13" in until(lambda: (o := run("bluetooth")) and "Bluetooth on" in o and o or "", 20), run("dmesg | grep btd"))
    o = run("bluetooth scan 13", 60)
    for n in ("Test Mouse", "Test Headphones", "Test Keyboard", "Test LE Mouse", "Test Phone"): check("found: " + n, n in o, o)
    # old Bluetooth, no code
    o = run("bluetooth pair 'Test Mouse'", 60)
    check("mouse: paired and connected", "paired" in o and "\nconnected" in o.replace("\r", ""), o)
    check("mouse: ready", until(s.mouse.ready), s.mouse.log)
    e = events("/dev/input/event1", lambda: (s.mouse.move(5, -3), s.mouse.move(0, 0, 1), s.mouse.move(0, 0, 0)))
    check("mouse: movement and click", (2, 0, 5) in e and (2, 1, -3) in e and (1, 272, 1) in e and (1, 272, 0) in e, e)
    s.drop(s.mouse); check("mouse: gone is gone", until(lambda: "connected" not in run("bluetooth | grep 'Test Mouse'"), 10))
    s.call(s.mouse); until(lambda: s.mouse.h); s.mouse.open(0x11); s.mouse.open(0x13)
    check("mouse: comes back by itself", until(s.mouse.ready, 10), s.mouse.log)
    e = events("/dev/input/event1", lambda: s.mouse.move(7, 7)); check("mouse: moves again", (2, 0, 7) in e, e)
    # Low Energy, a code typed on the keyboard, secure connections
    run("(bluetooth pair 'Test Keyboard' > /tmp/kb 2>&1 &)")
    code = until(lambda: next((w for w in run("cat /tmp/kb").split() if len(w) == 6 and w.isdigit()), None), 30)
    if check("keyboard: a code is shown", code, run("cat /tmp/kb")): s.keyboard.code = int(code)
    check("keyboard: ready", until(s.keyboard.ready, 30), s.keyboard.log + [run("cat /tmp/kb")])
    e = events("/dev/input/event0", lambda: (s.keyboard.key_(2, 4), s.keyboard.key_(0), s.keyboard.notify(2, b"\xe9\0"), s.keyboard.notify(2, b"\0\0")))
    check("keyboard: A with shift", [x for x in e if x[0] == 1][:4] == [(1, 42, 1), (1, 30, 1), (1, 42, 0), (1, 30, 0)], e)
    check("keyboard: louder", (1, 115, 1) in e, e)
    o = run("bluetooth"); check("keyboard: battery", "battery 87%" in o, o)
    # Low Energy 4.0, an address that changes
    o = run("bluetooth scan 6; bluetooth pair 'Test LE Mouse'", 60); check("LE mouse: paired", "\nconnected" in o.replace("\r", ""), o)
    check("LE mouse: ready", until(s.lemouse.ready), s.lemouse.log)
    e = events("/dev/input/event1", lambda: s.lemouse.notify(1, bytes([0, 9, 2, 1]))); check("LE mouse: moves", (2, 0, 9) in e and (2, 8, 1) in e, e)
    s.lemouse.awake = False; s.drop(s.lemouse); s.lemouse.hide(); time.sleep(1); s.lemouse.awake = True
    check("LE mouse: comes back with another address", until(s.lemouse.ready, 20), s.lemouse.log)
    check("LE mouse: known by its real one", "11:22:33:44:55:04" in run("bluetooth"))
    # numbers compared
    o = run("echo n | bluetooth pair 'Test Phone'"); check("phone: not paired after a no", "402713" in o and "pairing refused" in s.phone.log, o)
    o = run("bluetooth scan 13 > /dev/null; echo y | bluetooth pair 'Test Phone'", 40); check("phone: paired after a yes", "paired" in s.phone.log, o)
    run("bluetooth remove 'Test Phone'")
    # the service starts again: the keys are on disk
    check("the keys are nobody's business", "-rw-------" in run("ls -l /var/lib/tnu-btd/devices"))
    for r in (s.mouse, s.keyboard, s.lemouse): r.ccc = set() if r.le else None
    for r in (s.mouse, s.keyboard, s.lemouse): s.drop(r)
    run("bootctl restart bluetooth"); check("after a restart: keyboard", until(s.keyboard.ready, 30), s.keyboard.log); check("after a restart: LE mouse", until(s.lemouse.ready, 30), s.lemouse.log)
    o = run("bluetooth connect 'Test Mouse'", 40); check("after a restart: connected from here", "connected" in o and until(s.mouse.ready), o)
    o = run("bluetooth off; sleep 1; bluetooth"); check("off", "Bluetooth off" in o and all(r.h is None for r in s.all), o)
    o = run("bluetooth connect 'Test Mouse'"); check("off: says so", "Bluetooth is off" in o, o)
    o = run("bluetooth on; rfkill block bluetooth; sleep 1; bluetooth; rfkill; rfkill unblock bluetooth; sleep 1; rfkill; bluetooth"); check("the switch of the radio", "Bluetooth off" in o and "  blocked" in o and o.rstrip().split("Bluetooth ")[-1].startswith("on"), o)
    o = run("bluetooth remove 'Test Mouse'; bluetooth"); check("removed", "Bluetooth on" in o and "Test Mouse" not in o, o)
    check("nothing the devices complained about", not [l for l in s.log if "FAIL" in l], [l for l in s.log if "FAIL" in l])

def disk(files):
    d = tempfile.mkdtemp()
    for n, b in files.items(): open(os.path.join(d, n), "wb").write(b)
    img = os.path.join(d, "..", os.path.basename(d) + ".img")
    subprocess.run([os.environ.get("MKE2FS", "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs"), "-q", "-t", "ext2", "-d", d, img, "8M"], check=True)
    return d, ["-drive", f"file={img},format=raw,if=ide,index=1"]

def intel(iso, tlv):
    """Intel's boot loader and a made-up firmware file"""
    rnd = random.Random(1); body = bytearray()
    for i in range(700): n = rnd.randrange(5, 250); body += struct.pack("<HB", 0xFC8E, n) + rnd.randbytes(n)
    body += struct.pack("<HBI", 0xFC0E, 4, 0x24000800); body += b"\x8e\xfc\x01\x00" * 8
    while len(body) % 4: body += struct.pack("<HB", 0xFC8E, 0)
    name = "ibt-0041-0041.sfi" if tlv else "ibt-19-16-4.sfi"
    d, img = disk({name: rnd.randbytes(644) + (rnd.randbytes(8) + b"\0\0\2\0" + rnd.randbytes(308) if tlv else b"") + body})
    s = boot(iso, dict(intel=os.path.join(d, name), tlv=tlv), ",vid=0x8087,pid=0x0026", img)
    check("without the file it says what is missing", "bt-firmware" in until(lambda: (o := run("bluetooth 2>&1")) and "firmware" in o and o or "", 20))
    run("mkdir -p /mnt/f /lib/firmware/intel; mount /dev/sda /mnt/f; cp /mnt/f/*.sfi /lib/firmware/intel/")
    check("the firmware arrives whole", until(lambda: "firmware whole" in s.log, 60), s.log[-5:]); check("and starts at the right place", until(lambda: "start at 0x24000800" in s.log, 20), s.log[-5:])
    check("then the controller works", "Bluetooth on" in until(lambda: (o := run("bluetooth")) and "Bluetooth on" in o and o or "", 20), run("dmesg | grep btd"))
def suite_intel(iso): intel(iso, False)
def suite_ax210(iso): intel(iso, True)

def suite_realtek2(iso): suite_realtek(iso, True)
def suite_realtek(iso, second=False):
    """An RTL8761BU: the patch for its ROM out of a file with three, in the two formats there are"""
    rnd = random.Random(2); parts = [rnd.randbytes(n) for n in (3000, 41000, 2000)]; conf = rnd.randbytes(25)
    f = b"Realtech" + b"\x11\x22\x33\x44" + struct.pack("<H", 3) + struct.pack("<3H", 1, 2, 3) + struct.pack("<3H", *map(len, parts))
    at = [len(f) + 12, len(f) + 12 + 3000, len(f) + 12 + 44000]; f += struct.pack("<3I", *at) + b"".join(parts) + b"\x0e\x01\0\x51\x04\xfd\x77"
    whole = parts[1][:-4] + b"\x11\x22\x33\x44"
    if second:
        piece = lambda rom, rank, b: struct.pack("<BBHI", rom, rank, 0, len(b)) + b; sec = lambda k, *x: (lambda d: struct.pack("<II", k, len(d)) + d)(struct.pack("<HH", len(x), 0) + b"".join(x))
        f = b"RTBTCore" + bytes(8) + struct.pack("<I", 3) + sec(1, piece(1, 15, parts[0]), piece(2, 15, parts[1])) + sec(2, piece(2, 3, parts[2])) + struct.pack("<II", 8, 0) + b"\xff\2\1\1\x0e\1\0\x51\4\xfd\x77"; whole = parts[2] + parts[1]
    d, img = disk({"rtl8761bu_fw.bin": f, "rtl8761bu_config.bin": conf})
    s = boot(iso, dict(realtek=whole + conf), "", img)
    check("works without its patch", "Bluetooth on" in until(lambda: (o := run("bluetooth")) and "Bluetooth on" in o and o or "", 20))
    run("mkdir -p /mnt/f /lib/firmware/rtl_bt; mount /dev/sda /mnt/f; cp /mnt/f/*.bin /lib/firmware/rtl_bt/; bootctl restart bluetooth")
    check("the patch arrives whole", until(lambda: "patch whole" in s.log, 30), s.log[-5:])
    check("then the controller works", "Bluetooth on" in until(lambda: (o := run("bluetooth")) and "Bluetooth on" in o and o or "", 20), run("dmesg | grep btd"))
    check("nothing complained about", not [l for l in s.log if "FAIL" in l], s.log)

def tone(rate, freq, s, n=1):
    b = io.BytesIO(); w = wave.open(b, "wb"); w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
    w.writeframes(array.array("h", (int(12000 * math.sin(2 * math.pi * freq * i / rate)) for i in range(rate * s))).tobytes()); w.close(); return b.getvalue()
def pure(pcm, rate, freq):
    """How much of the sound is nothing but this tone: one sign for each tenth of a second"""
    a = array.array("h", pcm[:len(pcm) // 2 * 2]); n = rate // 10; o = ""
    for k in range(0, len(a) - n, n):
        b = a[k:k + n]; e = sum(x * x for x in b) / n; f = 2 * math.pi * freq / rate
        c, s = (sum(x * g(f * i) for i, x in enumerate(b)) * 2 / n for g in (math.cos, math.sin)); p = (c * c + s * s) / 2 / e if e > 100 else 0
        o += "#" if p > .98 else "+" if p > .8 else "." if e <= 100 else "-"
    return o
class Files(http.server.BaseHTTPRequestHandler):
    """what the guest may fetch, and what it sends"""
    have = {}; got = {}
    def do_GET(self): b = self.have.get(self.path[1:]); self.send_response(200 if b else 404); self.send_header("Content-Length", str(len(b or b""))); self.end_headers(); self.wfile.write(b or b"")
    def do_PUT(self): self.got[self.path[1:]] = self.rfile.read(int(self.headers["Content-Length"])); self.send_response(201); self.end_headers()
    def log_message(self, *a): pass

def suite_voice(iso, alts=7):
    """A headset: speak and listen at the same time, in both codecs, whoever begins and ends."""
    s = boot(iso, {}, f",alts={alts}", mem="3G"); s.small = alts < 7; hs = s.headset; port = PORT + 300 + alts
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), Files); threading.Thread(target=srv.serve_forever, daemon=True).start()
    env = "export XDG_RUNTIME_DIR=/run/user/0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus"
    Files.have = {"tone.wav": tone(48000, 600, 12), "start": f"""#!/bin/sh
{env}
for i in 1 2 3 4 5 6; do tpkg update 2>&1 | grep -q 'could not be updated' || break; sleep 3; done; tpkg install -y dbus pipewire wireplumber pipewire-spa-bluez pipewire-tools >/dev/null 2>&1
mkdir -p /run/user/0 /etc/wireplumber/wireplumber.conf.d
echo 'wireplumber.profiles = {{ main = {{ monitor.bluez.seat-monitoring = disabled, support.logind = disabled }} }}' > /etc/wireplumber/wireplumber.conf.d/test.conf
bootctl restart dbus; sleep 1
(dbus-daemon --session --address=$DBUS_SESSION_BUS_ADDRESS --nofork >/dev/null 2>&1 &); sleep 1
(pipewire >/tmp/pw.log 2>&1 &); sleep 1; (WIREPLUMBER_DEBUG='2,spa.bluez5*:4' wireplumber >/tmp/wp.log 2>&1 &)
curl -s -o /tmp/tone.wav http://10.0.2.2:{port}/tone.wav; sleep 3; grep -q 'Registered to hsphfpd' /tmp/wp.log && echo STARTED
""".encode(), "talk": f"""#!/bin/sh
{env}
(timeout 8 pw-play /tmp/tone.wav >/dev/null 2>&1 &); sleep 1; timeout 6 pw-record --rate 16000 --channels 1 --format s16 /tmp/rec.wav
curl -s -T /tmp/rec.wav http://10.0.2.2:{port}/rec; sleep 4
""".encode()}
    log = lambda: hs.log[-8:] + [run("grep -i hsphfpd /tmp/wp.log | tail -5; dmesg | grep btd | tail -5; bootctl status bluetooth | tail -3")]
    def talk(): Files.got.clear(); run("sh /tmp/talk", 40); return Files.got.get("rec", b"")[44:]
    def both(what, mic, wide):
        rec = pure(talk(), 16000, mic); check(f"{what}: heard from the microphone", rec.count("#") > 35, [rec] + log())
        if not wide: out = pure(b"".join(hs.spoken), 8000, 600); check(f"{what}: spoken into the ear", out.count("#") > 45, [out] + log())
        check(f"{what}: with the right codec", hs.wide == wide, log())
    check("PipeWire is there", "STARTED" in run(f"curl -s -o /tmp/start http://10.0.2.2:{port}/start; curl -s -o /tmp/talk http://10.0.2.2:{port}/talk; sh /tmp/start", 120), run("tail -5 /tmp/wp.log"))
    o = run("bluetooth scan 13; bluetooth pair 'Test Headset'", 60); check("paired and connected", "\nconnected" in o.replace("\r", ""), o)
    check("it takes commands", until(lambda: hs.slc, 10), log()); check("its battery", until(lambda: "battery 63%" in run("bluetooth"), 5), run("bluetooth"))
    # (with mSBC it says back what it hears)
    both("mSBC", 600, True); check("the link ends when nobody listens", until(lambda: hs.sco is None, 10), log())
    n = len(hs.media); run(f"{env}; timeout 3 pw-play /tmp/tone.wav"); check("then music again", len(hs.media) > n + 50, log())
    hs.features = 0x100; s.deaf = 2; s.drop(hs); run("sleep 1; bluetooth connect 'Test Headset'; sleep 4", 40); both("CVSD, at the third attempt", 1000, False)
    s.drop(hs); time.sleep(2); hs.features = 0x180; s.call(hs); until(lambda: hs.h and hs.enc, 5); hs.open(0x19); time.sleep(1); hs.begin()
    check("it comes by itself", until(lambda: hs.slc, 10) and "their channel 13" in hs.log, log()); time.sleep(3); both("then mSBC", 600, True)
    threading.Timer(4, lambda: s.unvoice(hs)).start(); talk(); check("it hangs up", "voice ends" in hs.log[-3:], log()); both("and again", 600, True)
    s.deaf = 9; talk(); s.deaf = 0; time.sleep(1); both("mSBC never comes about: CVSD the next time", 1000, False)
    s.drop(hs); hs.alone = True; hs.bonded = None; run("bluetooth remove 'Test Headset'")
    o = run("bluetooth scan 13; bluetooth pair 'Test Headset'; sleep 3", 60); check("one for calls only", "\nconnected" in o.replace("\r", ""), o); both("one for calls only", 600, True)
    s.drop(hs); check("gone", until(lambda: "bluez" not in run(f"{env}; wpctl status"), 10), run(f"{env}; wpctl status"))
    check("nothing the devices complained about", not [l for l in s.log if "FAIL" in l], [l for l in s.log if "FAIL" in l]); srv.shutdown()
def suite_voice1(iso): suite_voice(iso, 6)

if __name__ == "__main__":
    iso = os.path.abspath(sys.argv[1])
    for n in sys.argv[2:] or ["basic", "intel", "ax210", "realtek", "realtek2"]:
        print("==", n, flush=True)
        try: globals()["suite_" + n](iso)
        except Exception as e: check(f"{n} stopped: {e!r}", False)
        finally: vm("stop")
    print(f"{len(bad)} failed" if bad else "all passed"); sys.exit(bool(bad))
