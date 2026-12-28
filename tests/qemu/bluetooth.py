#!/usr/bin/env python3
"""Bluetooth against the simulated radio (btsim.py), without a desktop:
firmware, search, pairing of four kinds, keyboards and mice as input devices,
coming back by themselves, keys that survive a restart.

    QEMU=... python3 tests/qemu/bluetooth.py build/freetnu.iso [SUITE...]

The suites `voice` and `voice1` (a headset with a microphone, spoken to and
listened to through PipeWire) and `obex` (files, through D-Bus) take packages
from the network and are not among those that run by default.
"""
import array, hashlib, http.server, io, math, os, random, struct, subprocess, sys, tarfile, tempfile, threading, time, wave
from btsim import Sim
import btchips as chips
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

def chip(iso, c, file=None):
    """A chip of btchips.py: what it says before its firmware is there, and after"""
    d = tempfile.mkdtemp(); at = "/mnt/f"; box = io.BytesIO()
    with tarfile.open(fileobj=box, mode="w") as t:
        for n, b in c.files.items(): i = tarfile.TarInfo("lib/firmware/" + n); i.size = len(b); t.addfile(i, io.BytesIO(b))
    s = boot(iso, dict(chip=c), ",vid=0x%04x,pid=0x%04x" % c.ids + c.more, disk({"fw.tar": box.getvalue()})[1])
    works = lambda: "Bluetooth on" in until(lambda: (o := run("bluetooth 2>&1")) and "Bluetooth on" in o and o or "", 30)
    if c.alive: check("works from its ROM", works(), run("dmesg | grep btd")); check("and says what is missing", (file or "/lib/firmware/" + [*c.files][0]) in run("dmesg | grep btd"), run("dmesg | grep btd"))
    else: check("without the file it says what is missing", "bt-firmware" in until(lambda: (o := run("bluetooth 2>&1")) and "bt-firmware" in o and o or "", 20), run("dmesg | grep btd"))
    run("mkdir -p /mnt/f; mount /dev/sda /mnt/f; tar -xf /mnt/f/fw.tar -C /; bootctl restart bluetooth")
    return s, works
def loads(iso, c):
    s, works = chip(iso, c)
    check("the firmware arrives whole", until(lambda: "firmware whole" in s.log, 60), s.log[-5:] + [run("dmesg | grep btd")])
    check("then the controller works", works(), run("dmesg | grep btd"))
    o = run("bluetooth scan 5"); check("and finds devices", "Test Keyboard" in o, o)
    check("nothing complained about", not [l for l in s.log if "FAIL" in l], [l for l in s.log if "FAIL" in l])
    return s
def suite_mediatek(iso): loads(iso, chips.Mediatek())
def suite_mediatek2(iso): s = loads(iso, chips.Mediatek(True, 0x7925)); check("after a reset, when it stumbled", s.log.index("stumbles") < s.log.index("reset") < s.log.index("firmware whole"), s.log)
def suite_mediatek3(iso): s = loads(iso, chips.OldMediatek()); check("turned on, and may sleep", "turned on" in s.log and "sleeps 05400640060000" in s.log, s.log)
def suite_qualcomm(iso): loads(iso, chips.Qualcomm())
def suite_qualcomm2(iso): loads(iso, chips.Qualcomm(0x130201))
def suite_ar3012(iso): loads(iso, chips.Ar3012())
def suite_ar3011(iso): loads(iso, chips.Ar3011())
def suite_broadcom(iso): loads(iso, chips.Broadcom())
def suite_intelrom(iso): loads(iso, chips.IntelRom())
def suite_intelrom2(iso):
    """a patch that the chip does not take: it works without"""
    s, works = chip(iso, chips.IntelRom(True)); check("given up", until(lambda: "patch given up" in s.log, 30), s.log[-5:]); check("works all the same", works(), run("dmesg | grep btd"))
def suite_inteltwice(iso, c=None):
    c = c or chips.IntelTwice(); s = loads(iso, c); check("the loader came first", s.log.index("loader whole") < s.log.index("firmware whole"), s.log); check("the settings of the board", c.ddc == c.files[c.names[2]], c.ddc)
    return c
def suite_inteltwice1(iso): c = suite_inteltwice(iso); check("the line to the radio, in the second loader", c.line == (2, b"\0\0"), c.line)
def suite_inteltwice2(iso): suite_inteltwice(iso, chips.IntelTwice(True))

def suite_realtek2(iso): suite_realtek(iso, True)
def suite_realtek(iso, second=False):
    """An RTL8761BU: the patch for its ROM out of a file with three, in the two formats there are"""
    rnd = random.Random(2); parts = [rnd.randbytes(n) for n in (3000, 41000, 2000)]; sig = rnd.randbytes(300); conf = rnd.randbytes(25 if not second else 252 - 43300 % 252)
    f = b"Realtech" + b"\x11\x22\x33\x44" + struct.pack("<H", 3) + struct.pack("<3H", 1, 2, 3) + struct.pack("<3H", *map(len, parts))
    at = [len(f) + 12, len(f) + 12 + 3000, len(f) + 12 + 44000]; f += struct.pack("<3I", *at) + b"".join(parts) + b"\x0e\x01\0\x51\x04\xfd\x77"
    whole = parts[1][:-4] + b"\x11\x22\x33\x44"
    if second:
        piece = lambda rom, rank, b, key=0: struct.pack("<BBHI", rom, rank, key, len(b)) + b; sec = lambda k, *x: (lambda d: struct.pack("<II", k, len(d)) + d)(struct.pack("<HH", len(x), 0) + b"".join(x))
        f = b"RTBTCore" + bytes(8) + struct.pack("<I", 4) + sec(1, piece(1, 15, parts[0]), piece(2, 15, parts[1])) + sec(3, piece(2, 1, parts[0], 4), piece(2, 1, sig, 5)) + sec(2, piece(2, 3, parts[2])) + struct.pack("<II", 8, 0) + b"\xff\2\1\1\x0e\1\0\x51\4\xfd\x77"; whole = sig + parts[2] + parts[1]
    d, img = disk({"rtl8761bu_fw.bin": f, "rtl8761bu_config.bin": conf})
    s = boot(iso, dict(realtek=whole + conf, key=5 * second), "", img)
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

def buttons(hp, play):
    """The buttons of headphones; `play(seconds)` lets them hear something"""
    sig = b"\x48\0\0\x19\x58"; log = lambda: hp.log[-4:] + [run("dmesg | grep btd | tail -4")]
    check("the buttons are connected", until(lambda: any(c[1] == 0x17 and c[2] == 3 for c in hp.ch.values()), 10), log())
    a = hp.answer(hp.ask_av(1, 0xFF, 0x30, b"\xff" * 5)); check("it is a panel", a == (12, b"\xff\x30\x07\x48\0\x19\x58"), a)
    a = hp.answer(hp.pdu(1, 0x10, b"\3")); check("events it can tell", a == (12, sig + b"\x10\0\0\4\3\2\1\2"), a)
    a = hp.answer(hp.pdu(1, 0x77)); check("an unknown command", a == (10, sig + b"\x77\0\0\1\0"), a)
    a = hp.answer(hp.pdu(3, 0x31, b"\x0d\0\0\0\0")); check("an unknown event", a == (10, sig + b"\x31\0\0\1\1"), a)
    until(lambda: hp.state != "streaming", 15); time.sleep(1) # (the sound server keeps it going for a while)
    t = hp.pdu(3, 0x31, b"\1\0\0\0\0"); a = hp.answer(t); check("told when it plays", a and a[0] == 15 and a[1][:-1] == sig + b"\x31\0\0\2\1" and a[1][-1] in (0, 2), a)
    play(4); a = hp.answer(t, 8); check("it plays", a == (13, sig + b"\x31\0\0\2\1\1"), a)
    t = hp.pdu(3, 0x31, b"\1\0\0\0\0"); a = hp.answer(t); check("still", a == (15, sig + b"\x31\0\0\2\1\1"), a)
    a = hp.answer(t, 20); check("it stops", a == (13, sig + b"\x31\0\0\2\1\2"), a)
    hp.av.clear(); hp.button(0x4B); a = hp.answer(hp.tid); check("a button is accepted", a == (9, b"\x48\x7c\xcb\0"), a)
    e = events("/dev/input/event0", lambda: [hp.button(b) for b in (0x44, 0x46, 0x4C, 0x41, 0x42, 0x45)])
    check("the buttons are keys", [x[1:] for x in e if x[0] == 1] == [(k, v) for k in (200, 201, 165, 115, 114, 166) for v in (1, 0)], e)
    e = events("/dev/input/event0", lambda: hp.button(0x4B, False), 4); check("one that is never let go", [x[1:] for x in e if x[0] == 1 and x[2] != 2] == [(163, 1), (163, 0)], e)
    hp.av.clear(); hp.button(0x71); a = hp.answer(hp.tid); check("a button that is not one", a == (8, b"\x48\x7c\xf1\0"), a)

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
    buttons(hs, lambda s: run(f"{env}; (timeout {s} pw-play /tmp/tone.wav >/dev/null 2>&1 &)"))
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

def suite_files(iso):
    """Files to a phone and from it, with nothing but the command"""
    s = boot(iso, extra=disk({"full": os.urandom(7600000)})[1]); d = s.droid; sha = lambda b: hashlib.sha256(b).hexdigest(); rnd = random.Random(3); log = lambda: d.log[-8:] + [run("dmesg | grep btd | tail -4")]
    has = lambda n: next((f for f in d.files if f[0] == n), None)
    until(lambda: "Bluetooth on" in run("bluetooth"), 20); o = run("bluetooth scan 13; bluetooth pair 'Test Droid'", 60); check("paired", "paired" in o and "\nconnected" in o.replace("\r", ""), o)
    run("mkdir -p /tmp/o /tmp/in; cd /tmp/o; head -c 300000 /dev/urandom > big.jpg; echo hello > 'città è.txt'; : > empty.pdf; echo x > y.odd; sync")
    o = run("cd /tmp/o; bluetooth send 'Test Droid' big.jpg; echo RC=$?", 90); f = has("big.jpg")
    check("a file goes to the phone", "RC=0" in o and "big.jpg: 292 KiB" in o and f and f[1] == "image/jpeg" and sha(f[2]) in run("sha256sum /tmp/o/big.jpg"), [o, f and f[:2]] + log())
    check("it says goodbye", until(lambda: "goodbye" in d.log and "line ends" in d.log, 5), log())
    o = run("cd /tmp/o; bluetooth send 11:22:33:44:55:07 'città è.txt' empty.pdf y.odd; echo RC=$?", 60)
    check("three, one of them empty, names as they are", "RC=0" in o and has("città è.txt") == ("città è.txt", "text/plain", b"hello\n") and has("empty.pdf") == ("empty.pdf", "application/pdf", b"") and has("y.odd")[1] == "application/octet-stream", [o, d.files[1:]])
    d.no = 1; o = run("cd /tmp/o; bluetooth send 'Test Droid' big.jpg y.odd; echo RC=$?", 60); check("one is refused, the other goes", "big.jpg: the device refused it" in o and "y.odd: 2 B" in o and "RC=1" in o, [o] + log())
    o = run("cd /tmp/o; bluetooth send 'Test Droid' /tmp /tmp/nothing; echo RC=$?"); check("not a file", "/tmp: not a file" in o and "RC=1" in o, o)
    s.drop(d); o = run("cd /tmp/o; bluetooth send 'Test Droid' y.odd; echo RC=$?", 60); check("the connection is made for it", "RC=0" in o, [o] + log()); check("and ends after it", until(lambda: d.h is None, 15), log())
    run("bluetooth pair 'Test Mouse'", 40); o = run("bluetooth send 'Test Mouse' /tmp/o/y.odd; echo RC=$?", 60); check("a mouse takes none", "the device takes no files" in o and "RC=1" in o and s.mouse.h, o)
    s.drop(d); check("nobody waits: no service", d.give("a.txt", b"abc") is None and d.goal == -1, log()); d.bye()
    # the other way round
    run("(bluetooth receive /tmp/in > /tmp/got 2>&1 &); sleep 1")
    pic = rnd.randbytes(250000); check("a file from the phone", d.give("Foto 1.jpg", pic, "image/jpeg") == 0xA0 and sha(pic) in run("sha256sum '/tmp/in/Foto 1.jpg'"), [run("cat /tmp/got; ls -la /tmp/in")] + log())
    check("another one over the same line", d.give("Foto 1.jpg", b"12345") == 0xA0 and "12345" in run("cat '/tmp/in/Foto 1 (1).jpg'"), [run("ls -la /tmp/in")] + log()); d.bye()
    check("again, with a name that means harm", until(lambda: d.give("../../etc/.profile", b"evil") == 0xA0, 5) and "evil" in run("cat /tmp/in/profile") and "evil" not in run("cat /etc/.profile 2>&1"), [run("ls -laR /tmp/in")] + log())
    check("cancelled on the phone", d.give("half.bin", bytes(90000), stop=40000) == 0xA0 and "half" not in run("ls /tmp/in") and until(lambda: "half.bin: cancelled there" in run("cat /tmp/got"), 5), run("ls /tmp/in; cat /tmp/got"))
    check("an empty one", d.give("none.txt", b"") == 0xA0 and " 0 " in run("ls -l /tmp/in/none.txt"), run("ls -l /tmp/in")); s.drop(d)
    run("mkdir -p /mnt/f; mount /dev/sda /mnt/f; pkill bluetooth; sleep 1; (bluetooth receive /mnt/f > /tmp/got 2>&1 &); sleep 1")
    check("no room", d.give("big.bin", pic) == 0xE0 and "big" not in run("ls /mnt/f") and "there is no room" in run("cat /tmp/got"), [run("ls -la /mnt/f; cat /tmp/got; df /mnt/f")] + log()); s.drop(d)
    run("pkill bluetooth; sleep 1; umount /mnt/f; (bluetooth receive /tmp/in > /tmp/got 2>&1 &); sleep 1"); d.goal = 0
    d.give("lost.bin", bytes(300000), lose=100000); check("the phone goes out of reach", until(lambda: "lost" not in run("ls /tmp/in") and "lost.bin: the device closed" in run("cat /tmp/got"), 8), run("ls /tmp/in; cat /tmp/got"))
    run("(bluetooth send 'Test Droid' /tmp/o/big.jpg > /tmp/sent 2>&1; echo RC=$? >> /tmp/sent) & sleep 3", 20); check("both ways one after the other", until(lambda: "RC=0" in run("cat /tmp/sent"), 30), [run("cat /tmp/sent")] + log())
    d.slow = .05; run("(bluetooth send 'Test Droid' /tmp/o/big.jpg > /tmp/sent 2>&1 &); sleep 2; pkill bluetooth"); d.slow = 0; check("the command is ended", until(lambda: d.h is None or not d.there, 15), log())
    check("the daemon is the same as at the beginning", "Restarts: 0" in run("bootctl status bluetooth"), run("bootctl status bluetooth"))
    check("nothing the devices complained about", not [l for l in s.log if "FAIL" in l], [l for l in s.log if "FAIL" in l])

AGENT = """import dbus, dbus.service, dbus.mainloop.glib, sys, time, os
from gi.repository import GLib
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True); bus = dbus.SessionBus(); L = GLib.MainLoop(); mode = sys.argv[1]; O = 'org.bluez.obex'; T = O + '.Transfer1'
def say(*a): print(*a, flush=True)
bus.add_signal_receiver(lambda i, c, x, path: say('CHANGED', path, *[f'{k}={v}' for k, v in sorted(c.items())]), 'PropertiesChanged', 'org.freedesktop.DBus.Properties', O, path_keyword='path')
bus.add_signal_receiver(lambda p, i: say('ADDED', p, *sorted(i)), 'InterfacesAdded', 'org.freedesktop.DBus.ObjectManager', O)
bus.add_signal_receiver(lambda p, i: say('REMOVED', p, *sorted(i)), 'InterfacesRemoved', 'org.freedesktop.DBus.ObjectManager', O)
obj = lambda p, i: dbus.Interface(bus.get_object(O, p, introspect=False), i)
class Agent(dbus.service.Object):
    @dbus.service.method(O + '.Agent1', in_signature='o', out_signature='s')
    def AuthorizePush(self, t):
        p = obj(t, 'org.freedesktop.DBus.Properties').GetAll(T); se = obj(p['Session'], 'org.freedesktop.DBus.Properties').GetAll(O + '.Session1')
        say('ASKED', p['Name'], p.get('Size'), p.get('Type'), p['Status'], se['Destination'], se['Source'])
        if 'no' in p['Name']: raise dbus.DBusException('no', name=O + '.Error.Rejected')
        return '/tmp/in/' + p['Name'] if 'abs' in p['Name'] else ''
    @dbus.service.method(O + '.Agent1')
    def Cancel(self): say('CANCEL')
    @dbus.service.method(O + '.Agent1')
    def Release(self): say('RELEASE')
if mode == 'agent':
    a = Agent(bus, '/agent'); obj('/org/bluez/obex', O + '.AgentManager1').RegisterAgent(dbus.ObjectPath('/agent')); say('READY'); L.run()
# (before anything happens: it takes a moment until it hears)
left = 0
def over(i, c, x, path):
    global left
    if c.get('Status') in ('complete', 'error'):
        left -= 1
        if not left: say('OBJECTS', len(obj('/', 'org.freedesktop.DBus.ObjectManager').GetManagedObjects())); c_ = obj('/org/bluez/obex', O + '.Client1').RemoveSession(s); GLib.timeout_add(300, L.quit)
bus.add_signal_receiver(over, 'PropertiesChanged', 'org.freedesktop.DBus.Properties', O, path_keyword='path')
c = obj('/org/bluez/obex', O + '.Client1')
try: s = c.CreateSession(sys.argv[2], {'Target': 'opp'})
except dbus.DBusException as e: say('ERROR', e.get_dbus_name(), e.get_dbus_message()); sys.exit(1)
say('SESSION', s); pu = obj(s, O + '.ObjectPush1')
for f in sys.argv[3:]:
    try: t, p = pu.SendFile(f); say('QUEUED', t, p['Name'], p['Size'], p['Status']); left += 1
    except dbus.DBusException as e: say('ERROR', e.get_dbus_name())
    if mode == 'cancel': GLib.timeout_add(700, lambda: obj(t, T).Cancel())
if left: L.run()
"""
def suite_obex(iso):
    """The same through org.bluez.obex, as desktops do it: tnu-obexd (dbus and Python come from the network)"""
    s = boot(iso, mem="2G"); d = s.droid; port = PORT + 320; log = lambda: d.log[-8:] + [run("cat /tmp/agent; dmesg | grep btd | tail -4")]
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), Files); threading.Thread(target=srv.serve_forever, daemon=True).start()
    env = "export XDG_RUNTIME_DIR=/run/user/0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus"; Files.have = {"a.py": AGENT.encode()}
    o = run(f"""{env}; for i in 1 2 3 4 5 6; do tpkg update 2>&1 | grep -q 'could not be updated' || break; sleep 3; done; tpkg install -y dbus py3-dbus py3-gobject3 >/tmp/inst 2>&1; curl -s -o /tmp/a.py http://10.0.2.2:{port}/a.py; mkdir -p /run/user/0 /tmp/in; bootctl restart dbus; sleep 1; (dbus-daemon --session --address=$DBUS_SESSION_BUS_ADDRESS --nofork >/dev/null 2>&1 &); sleep 1; python3 -c 'import dbus, gi; print("THERE")'""", 150)
    if not check("D-Bus is there", "THERE" in o, [o, run("tail -5 /tmp/inst")]): return
    o = run("bluetooth scan 13; bluetooth pair 'Test Droid'", 60); check("paired", "\nconnected" in o.replace("\r", ""), o)
    run("cd /tmp; head -c 200000 /dev/urandom > big.jpg; echo hello > 'a b.txt'; head -c 3000000 /dev/zero > long.bin")
    o = run(f"{env}; python3 /tmp/a.py send 11:22:33:44:55:07 /tmp/big.jpg '/tmp/a b.txt' /tmp/nothing", 60)
    check("two files, one that is not there", "ERROR org.bluez.obex.Error.InvalidArguments" in o and o.count("Status=complete") == 2 and [f[0] for f in d.files] == ["big.jpg", "a b.txt"] and "Transferred=200000" in o and "OBJECTS 4" in o, [o] + log())
    check("the session is taken away", "REMOVED /org/bluez/obex/client/session0" in o and until(lambda: "goodbye" in d.log, 5), [o] + log())
    d.no = 1; o = run(f"{env}; python3 /tmp/a.py send 11:22:33:44:55:07 /tmp/big.jpg /tmp/big.jpg", 60); check("one refused, one taken", "Status=error" in o and "Status=complete" in o, [o] + log())
    o = run(f"{env}; python3 /tmp/a.py cancel 11:22:33:44:55:07 /tmp/long.bin", 60); check("cancelled here", "Status=error" in o and until(lambda: "aborted" in d.log, 5), [o] + log())
    o = run(f"{env}; python3 /tmp/a.py send 11:22:33:44:55:01 /tmp/big.jpg", 60); check("nothing at this address", "ERROR org.bluez.obex.Error.Failed" in o, o)
    until(lambda: d.h is None, 15); check("without an agent no service", d.give("a.txt", b"abc") is None and d.goal == -1, log()); s.drop(d)
    run(f"{env}; (python3 /tmp/a.py agent > /tmp/agent 2>&1 &); sleep 3; mkdir -p /root/Downloads; ls /root"); pic = random.Random(4).randbytes(150000); sha = hashlib.sha256(pic).hexdigest()
    check("the phone sends: into Downloads", d.give("pic.jpg", pic, "image/jpeg") == 0xA0 and sha in run("sha256sum /root/Downloads/pic.jpg"), log())
    o = run("cat /tmp/agent"); check("the agent was asked", "ASKED pic.jpg 150000 image/jpeg queued 11:22:33:44:55:07 00:1A:7D:DA:71:13" in o and "Status=active" in o and "Status=complete" in o and "Filename=/root/Downloads/pic.jpg" in o, o)
    check("the same again, and where the agent wants it", d.give("pic.jpg", b"x") == 0xA0 and d.give("abs.txt", b"there") == 0xA0 and "there" in run("ls /root/Downloads; cat /tmp/in/abs.txt") and "pic (1).jpg" in run("ls /root/Downloads"), [run("ls /root/Downloads /tmp/in")] + log())
    check("the agent says no", d.give("no.txt", b"x") == 0xC3 and "no.txt" not in run("ls /root/Downloads /tmp/in"), log())
    run("bootctl restart bluetooth; sleep 3"); check("the Bluetooth service starts again: still there", until(lambda: "Bluetooth on" in run("bluetooth"), 10) and until(lambda: d.give("after.txt", b"new") == 0xA0, 5), log())
    d.bye(); run("pkill python3; sleep 1"); check("the agent is gone: so is the service", d.give("a.txt", b"abc") is None and d.goal == -1, log()); s.drop(d)
    check("it needs little", int((run("grep VmRSS /proc/$(pidof tnu-obexd)/status").split("VmRSS:") + ["99999"])[1].split()[0]) < 1500, run("ps aux | grep obexd"))
    check("with nothing to do it ends", until(lambda: "GONE" in run("pidof tnu-obexd || echo GONE"), 90), run("ps aux | grep obex"))
    check("nothing the devices complained about", not [l for l in s.log if "FAIL" in l], [l for l in s.log if "FAIL" in l]); srv.shutdown()

if __name__ == "__main__":
    iso = os.path.abspath(sys.argv[1])
    for n in sys.argv[2:] or ["basic", "intel", "ax210", "inteltwice1", "inteltwice2", "intelrom", "intelrom2", "realtek", "realtek2", "mediatek", "mediatek2", "mediatek3", "qualcomm", "qualcomm2", "ar3012", "ar3011", "broadcom", "files"]:
        print("==", n, flush=True)
        try: globals()["suite_" + n](iso)
        except Exception as e: check(f"{n} stopped: {e!r}", False)
        finally: vm("stop")
    print(f"{len(bad)} failed" if bad else "all passed"); sys.exit(bool(bad))
