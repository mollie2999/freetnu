#!/usr/bin/env python3
"""A computer that stops while it starts (kernel/src/laststop.rs): the next start is a careful one, the page
stays when that does not help, and nothing is remembered for ever.
usage: tests/qemu/laststop/run.py ISO KERNEL [--pictures DIR] [name ...]
ISO: a live image of FreeTNU (minimal is enough); its kernel is replaced by KERNEL. Needs xorriso, QEMU and its UEFI firmware."""
import os, shutil, socket, struct, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__)); ROOT = os.path.normpath(os.path.join(HERE, "../../.."))
FW = next((f for f in ("/opt/homebrew/share/qemu/edk2-x86_64-code.fd", "/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/qemu/edk2-x86_64-code.fd") if os.path.exists(f)), None)
VARS = next((f for f in ("/opt/homebrew/share/qemu/edk2-i386-vars.fd", "/usr/share/OVMF/OVMF_VARS.fd", "/usr/share/qemu/edk2-i386-vars.fd") if os.path.exists(f)), None)
a = sys.argv[1:]; pics = None
if "--pictures" in a: i = a.index("--pictures"); pics = a[i + 1]; del a[i:i + 2]; os.makedirs(pics, exist_ok=True)
if len(a) < 2: sys.exit(__doc__)
iso, kernel, only = a[0], a[1], a[2:]
T = tempfile.mkdtemp(dir=os.environ.get("TMPDIR")); bad = 0

def build():
    d = f"{T}/iso"; subprocess.run(["xorriso", "-osirrox", "on", "-indev", iso, "-extract", "/", d], check=True, capture_output=True)
    subprocess.run(["chmod", "-R", "u+w", d]); shutil.copy(kernel, f"{d}/boot/freetnu")
    # a picture for the start, so that people see the calm page: 64 x 64, pink
    open(f"{d}/boot/start.splash", "wb").write(b"TNUSPL1\n" + struct.pack("<5H", 64, 64, 90, 200, 4) + bytes([40, 40, 40, 255, 0, 132, 0, 0]) + bytes([255, 0, 132, 255]) * 4096)
    open(f"{d}/boot/limine/limine.conf", "w").write("timeout: 0\nserial: no\n\n/FreeTNU\n    protocol: limine\n    path: boot():/boot/freetnu\n    module_path: boot():/boot/initrd.tar\n    module_path: boot():/boot/start.splash\n    cmdline: init=/sbin/bootd splash debug careful.after=25\n")
    pack()
def pack():
    d = f"{T}/iso"
    subprocess.run(["xorriso", "-as", "mkisofs", "-R", "-r", "-J", "-V", "FREETNU_LIVE", "-b", "boot/limine/limine-bios-cd.bin", "-no-emul-boot", "-boot-load-size", "4", "-boot-info-table",
        "--efi-boot", "boot/limine/limine-uefi-cd.bin", "-efi-boot-part", "--efi-boot-image", "--protective-msdos-label", d, "-o", f"{T}/t.iso"], check=True, capture_output=True)

def start(name, options, until, vars=True, mem="2G", limit=150, more=()):
    """One start. Returns (what ended it, the log)."""
    log, mon = f"{T}/{name}.log", f"{T}/m"
    if os.path.exists(mon): os.remove(mon)
    cmd = ["qemu-system-x86_64", "-M", "q35", "-m", mem, "-smp", "2", "-cpu", "max", "-display", "none", "-no-reboot", "-serial", f"file:{log}", "-monitor", f"unix:{mon},server=on,wait=off", "-cdrom", f"{T}/t.iso", "-nic", "none"]
    if options: cmd += ["-fw_cfg", f"name=opt/freetnu.cmdline,string={options}"]
    if vars: cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={FW}", "-drive", f"if=pflash,format=raw,file={T}/vars.fd"]
    q = subprocess.Popen(cmd + list(more)); t = time.time(); end = "time"
    read = lambda: open(log, "rb").read().decode(errors="replace") if os.path.exists(log) else ""
    while time.time() - t < limit:
        if q.poll() is not None: end = "restart"; break
        if until and until in read(): end = "seen"; time.sleep(1); break
        time.sleep(0.5)
    if q.poll() is None:
        if pics:
            s = socket.socket(socket.AF_UNIX); s.connect(mon); s.sendall(f"screendump {T}/p.ppm\n".encode()); time.sleep(1.5); s.close()
            subprocess.run(["ffmpeg", "-y", "-loglevel", "error", "-i", f"{T}/p.ppm", f"{pics}/{name}.png"])
        q.kill()
    q.wait(); return end, read()

def check(name, got, end, *words, never=()):
    global bad
    miss = [w for w in words if w not in got[1]] + [f"NOT {w}" for w in never if w in got[1]]
    ok = got[0] == end and not miss
    print(f"{'ok   ' if ok else 'FAIL '} {name}" + ("" if ok else f": ended by {got[0]}, wanted {end}; missing {miss}"), flush=True)
    if not ok: bad = 1; shutil.copy(f"{T}/{name}.log", os.environ.get("KEEP", ".") + f"/{name}.log") if os.environ.get("KEEP") else print(got[1][-1500:])

def fresh(): shutil.copy(VARS, f"{T}/vars.fd"); os.chmod(f"{T}/vars.fd", 0o644)
OK = "laststop: "; UP = "init: started PID"

def once():
    """It stops the ordinary way every time, and careful starts work."""
    fresh()
    check("once-1", start("once-1", "crash=1", None), "restart", "crash= on the command line")
    check("once-2", start("once-2", "crash=1", "the next start is an ordinary one"), "seen", "this start is a careful one: careful=1", "the last start stopped after")
    check("once-3", start("once-3", "crash=1", None), "restart", never=("careful one",))
    check("once-4", start("once-4", "crash=1", "it stays careful until"), "seen", "careful=1")
    check("once-5", start("once-5", "crash=1", UP), "seen", "careful=1", never=("the last start stopped",))
    check("once-6", start("once-6", "careful=0", "all is well again"), "seen", never=("careful one",))
    check("once-7", start("once-7", "", UP), "seen", never=("laststop:",))
def always():
    """Nothing helps: the fourth page stays."""
    fresh()
    check("always-1", start("always-1", "crash=4", None), "restart")
    check("always-2", start("always-2", "crash=4", None), "restart", "careful=1")
    check("always-3", start("always-3", "crash=4", None), "restart", "careful=2", "nosmp", never=("nobsd",))
    check("always-4", start("always-4", "crash=4", None, limit=45), "time", "careful=3", "nobsd")
    check("always-5", start("always-5", "crash=4", None, limit=45), "time", "careful=3")
def level2():
    """The second careful start works, and it has a network."""
    fresh()
    check("level2-1", start("level2-1", "crash=2", None), "restart")
    check("level2-2", start("level2-2", "crash=2", None), "restart", "careful=1")
    check("level2-3", start("level2-3", "crash=2", "the next start is an ordinary one"), "seen", "careful=2", UP, never=("nobsd",))
def level3():
    """Only the most careful start works."""
    fresh()
    for i, w in enumerate(((), ("careful=1",), ("careful=2",))): check(f"level3-{i + 1}", start(f"level3-{i + 1}", "crash=3", None), "restart", *w)
    check("level3-4", start("level3-4", "crash=3", "the next start is an ordinary one"), "seen", "careful=3", "nobsd", UP)
def bios():
    """No firmware that remembers: the page stays at once."""
    check("bios", start("bios", "crash=1", None, vars=False, limit=60), "time", "crash= on the command line")
def firmware():
    """Code of the firmware that fails."""
    fresh()
    check("firmware-fails", start("firmware-fails", "fail=firmware", UP), "seen", "firmware failed, going on without it", "not asked for anything any more")
    check("firmware-faults", start("firmware-faults", "fault=firmware", UP), "seen", "firmware failed, going on without it")
    check("firmware-stops", start("firmware-stops", "fail=firmware crash=1", None, limit=60), "time", "crash= on the command line")
def damaged():
    """Known reasons, for which no start is better than another, say so and stay."""
    fresh(); subprocess.run(["mv", f"{T}/t.iso", f"{T}/good.iso"], check=True)
    open(f"{T}/iso/boot/initrd.tar", "wb").write(bytes.fromhex("1f8b0800000000000003") + b"nothing that could be unpacked" * 200); pack()
    check("damaged", start("damaged", "", None, limit=25), "time", "CANNOT START", "the live system cannot start")
    os.replace(f"{T}/good.iso", f"{T}/t.iso")

try:
    build()
    for f in (once, always, level2, level3, bios, firmware, damaged):
        if not only or f.__name__ in only: f()
finally: shutil.rmtree(T)
sys.exit(bad)
