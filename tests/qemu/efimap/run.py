#!/usr/bin/env python3
"""What the firmware of some computers does and QEMU's does not. QEMU's debugger changes it just before the kernel looks.

map: the firmware's memory map lies in memory that the bootloader's direct map leaves out, as on an HP Spectre
13-af0xx (0.5.19 to 0.5.23 stopped there: "Page Fault at k+..., address ...", in efi::init). The map
is moved to memory reserved for ACPI; the kernel has to start all the same.
sse: the firmware's code for its variables uses the registers of SSE, as on a Dell Latitude 3310 (0.5.23 stopped there:
"Invalid Opcode at 7add4159": they were not switched on yet). It has to start without giving the firmware up.
usage: tests/qemu/efimap/run.py ISO KERNEL [map|sse]     (KERNEL: with symbols; it is put into a copy of ISO)"""
import os, shutil, socket, struct, subprocess, sys, tempfile, time

FW = next(f for f in ("/opt/homebrew/share/qemu/edk2-x86_64-code.fd", "/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/qemu/edk2-x86_64-code.fd") if os.path.exists(f))
VARS = next(f for f in ("/opt/homebrew/share/qemu/edk2-i386-vars.fd", "/usr/share/OVMF/OVMF_VARS.fd", "/usr/share/qemu/edk2-i386-vars.fd") if os.path.exists(f))
if len(sys.argv) not in (3, 4) or sys.argv[3:] not in ([], ["map"], ["sse"]): sys.exit(__doc__)
iso, kernel = sys.argv[1:3]; sse = sys.argv[3:] == ["sse"]; T = tempfile.mkdtemp(dir=os.environ.get("TMPDIR"))

def symbol(end):
    """The address of the symbol whose (mangled) name ends so."""
    b = open(kernel, "rb").read(); at = struct.unpack_from("<Q", b, 40)[0]; size, n = struct.unpack_from("<HH", b, 58)
    for i in range(n):
        _, kind, _, _, off, ln, link = struct.unpack_from("<IIQQQQI", b, at + i * size)
        if kind != 2: continue
        names = struct.unpack_from("<Q", b, at + link * size + 24)[0]
        for o in range(off, off + ln, 24):
            name, _, _, _, value = struct.unpack_from("<IBBHQ", b, o); s = b[names + name:b.index(b"\0", names + name)].decode()
            if s.split(".llvm")[0].endswith(end): return value
    sys.exit(f"no symbol {end}")

class Gdb:
    def __init__(s, path):
        s.s = socket.socket(socket.AF_UNIX); s.s.settimeout(180); s.buf = b""
        for _ in range(50):
            try: s.s.connect(path); break
            except OSError: time.sleep(0.2)
    def ask(s, c):
        s.s.sendall(b"$" + c.encode() + b"#%02x" % (sum(c.encode()) & 255))
        while True:
            while b"#" not in s.buf or len(s.buf) < s.buf.index(b"#") + 3: s.buf += s.s.recv(65536)
            i = s.buf.index(b"#"); r = s.buf[:i]; s.buf = s.buf[i + 3:]; s.s.sendall(b"+")
            return r[r.index(b"$") + 1:].decode()
    def read(s, a, n): return b"".join(bytes.fromhex(s.ask(f"m{a + i:x},{min(n - i, 1024):x}")) for i in range(0, n, 1024))
    def write(s, a, d):
        for i in range(0, len(d), 512):
            x = s.ask(f"M{a + i:x},{len(d[i:i + 512]):x}:{d[i:i + 512].hex()}")
            if x != "OK": sys.exit(f"writing {len(d)} bytes at {a:#x}: {x}")

d = f"{T}/iso"; subprocess.run(["xorriso", "-osirrox", "on", "-indev", iso, "-extract", "/", d], check=True, capture_output=True)
subprocess.run(["chmod", "-R", "u+w", d]); shutil.copy(kernel, f"{d}/boot/freetnu")
open(f"{d}/boot/limine/limine.conf", "w").write("timeout: 0\nserial: no\n\n/FreeTNU\n    protocol: limine\n    kaslr: no\n    path: boot():/boot/freetnu\n    module_path: boot():/boot/initrd.tar\n    cmdline: init=/sbin/bootd keymap=us\n")
subprocess.run(["xorriso", "-as", "mkisofs", "-R", "-r", "-J", "-V", "FREETNU_LIVE", "-b", "boot/limine/limine-bios-cd.bin", "-no-emul-boot", "-boot-load-size", "4", "-boot-info-table",
    "--efi-boot", "boot/limine/limine-uefi-cd.bin", "-efi-boot-part", "--efi-boot-image", "--protective-msdos-label", d, "-o", f"{T}/t.iso"], check=True, capture_output=True)
shutil.copy(VARS, f"{T}/vars.fd"); os.chmod(f"{T}/vars.fd", 0o644)
q = subprocess.Popen(["qemu-system-x86_64", "-M", "q35", "-m", "2G", "-smp", "2", "-cpu", "max", "-display", "none", "-no-reboot", "-serial", f"file:{T}/log", "-S", "-gdb", f"unix:{T}/gdb,server=on,wait=off",
    "-drive", f"if=pflash,format=raw,readonly=on,file={FW}", "-drive", f"if=pflash,format=raw,file={T}/vars.fd", "-cdrom", f"{T}/t.iso"])
try:
    g = Gdb(f"{T}/gdb"); at = symbol("kmain"); g.ask("?")
    assert g.ask(f"Z1,{at:x},1") == "OK"; print("stopped before the map is read:", g.ask("c")[:3])
    r = struct.unpack("<Q", g.read(symbol("6limine10EFI_MEMMAP") + 40, 8))[0]
    _, old, n, each = struct.unpack("<4Q", g.read(r, 32)); m = g.read(old, n)
    lines = [struct.unpack_from("<IxxxxQQQ", m, i) for i in range(0, n - n % each, each)]
    place = max((l for l in lines if l[0] in (0, 10) and l[1] >= 1 << 20 and l[1] < 2 << 30), key=lambda l: l[3])
    if place[3] * 4096 < n: sys.exit("no place for the map")
    if sse:
        # movaps xmm0, xmm0; mov rax, (the function that was there); jmp rax
        st = struct.unpack("<Q", g.read(struct.unpack("<Q", g.read(symbol("6limine16EFI_SYSTEM_TABLE") + 40, 8))[0] + 8, 8))[0] & 0xffffffff
        assert g.ask("Qqemu.PhyMemMode:1") == "OK"; rt = struct.unpack("<Q", g.read(st + 88, 8))[0]; at2 = place[1] + 0x18
        for i, o in enumerate((72, 80, 88)):
            old = g.read(rt + o, 8); g.write(at2 + 32 * i, b"\x0f\x28\xc0\x48\xb8" + old + b"\xff\xe0"); g.write(rt + o, struct.pack("<Q", at2 + 32 * i))
        print(f"the runtime services at {rt:#x} go through {at2:#x}"); g.ask("Qqemu.PhyMemMode:0")
    else:
        place = place[1] + 0x18; new = old - (old & 0xffffffff) + place
        print(f"the map: {n // each} lines at {old:#x}, moved to {new:#x}; there before: {g.ask(f'm{new:x},8')}")
        assert g.ask("Qqemu.PhyMemMode:1") == "OK"; g.write(place, m); assert g.read(place, n) == m; g.ask("Qqemu.PhyMemMode:0")
        g.write(r + 8, struct.pack("<Q", new))
    g.ask(f"z1,{at:x},1"); g.s.sendall(b"$c#63")
    t = time.time(); log = ""
    while time.time() - t < 120 and q.poll() is None and "login:" not in log: time.sleep(1); log = open(f"{T}/log", errors="replace").read()
    ok = "login:" in log and "guard: " not in log
    for l in log.splitlines():
        if any(w in l for w in ("efi:", "Page Fault", "call trace", "guard", "laststop")): print("   ", l[:170])
    print("ok: it starts" if ok else "FAILED: it does not start, or without the firmware"); sys.exit(0 if ok else 1)
finally: q.kill(); q.wait(); shutil.rmtree(T)
