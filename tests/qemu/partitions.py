#!/usr/bin/env python3
"""partitions.py ISO [CASE...]: disks are partitioned in a virtual machine
with tnudisk, and looked at from outside: both copies of the table, e2fsck on
every ext4, and the check sums of the files that were there before.
CASE: new, grow, shrink, mbr, ntfs; and with the installer, beside what is on
the disk: free, cut, replace, bios (that one encrypted; all: the default). Needs e2fsprogs
(E2FSPROGS: where), and OVMF (OVMF, OVMF_VARS: its files), and zig. QEMU: the emulator. KEEP: a directory for the transcripts."""
import os, re, shutil, socket, struct, subprocess, sys, tempfile, threading, time, zlib
P = os.environ.get("E2FSPROGS", "/opt/homebrew/opt/e2fsprogs/sbin"); MIB = 1 << 20
OVMF = os.environ.get("OVMF", "/opt/homebrew/share/qemu/edk2-x86_64-code.fd"); VARS = os.environ.get("OVMF_VARS", "/opt/homebrew/share/qemu/edk2-i386-vars.fd")

class VM:
    def __init__(self, iso, disks, uefi=None, keys="", password="freetnu", secret=""):
        """uefi: the file with the variables of the firmware. keys: pressed in the first menu."""
        a = ["-cdrom", iso, "-boot", "d"] if iso else []; self.mon = tempfile.mktemp(prefix="mon.", dir="/tmp")
        for i, d in enumerate(disks): a += ["-drive", f"file={d},format=raw,if=none,id=d{i}", "-device", f"virtio-blk-pci,drive=d{i}"]
        if uefi: a += ["-drive", f"if=pflash,format=raw,readonly=on,file={OVMF}", "-drive", f"if=pflash,format=raw,file={uefi}"]
        self.q = subprocess.Popen(["nice", os.environ.get("QEMU", "qemu-system-x86_64"), "-M", "q35", "-m", "2G", "-smp", "2", "-cpu", "max", "-display", "none", "-monitor", f"unix:{self.mon},server=on,wait=off", "-serial", "stdio", "-nic", "none", *a], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.text = bytearray(); self.n = 0; threading.Thread(target=self.read, daemon=True).start()
        if keys: self.keys = keys; return
        if secret: self.wait(b"assphrase", 120); time.sleep(1); self.say(secret)
        self.wait(b"login:", 240); self.say("root"); self.wait(b"assword", 20); self.say(password); self.wait(b"# ", 30); self.sh("stty -echo; umount -a 2>/dev/null; true")
    def key(self, k):
        c = socket.socket(socket.AF_UNIX); c.connect(self.mon); c.recv(4096); c.sendall(f"sendkey {k}\n".encode()); time.sleep(.3); c.close()
    def shot(self, to):
        c = socket.socket(socket.AF_UNIX); c.connect(self.mon); c.recv(4096); c.sendall(f"screendump {to}\n".encode()); time.sleep(1); c.close()
    def read(self):
        while b := self.q.stdout.read1(65536): self.text.extend(b)
    def wait(self, w, t):
        end = time.time() + t
        while time.time() < end:
            if w in self.text: return
            time.sleep(.05)
        raise Exception(f"waited in vain for {w!r}")
    def say(self, s): self.q.stdin.write(s.encode() + b"\n"); self.q.stdin.flush()
    def sh(self, c, t=240):
        """The output of a command, and its exit status."""
        self.n += 1; at = len(self.text); self.say(f"{c}; echo EN\"\"D{self.n}=$?"); self.wait(b"END%d=" % self.n, t); time.sleep(.1)
        out = bytes(self.text[at:]).decode("latin1").replace("\r", ""); m = re.search(rf"END{self.n}=(\d+)", out)
        return out[:m.start()], int(m.group(1))
    def end(self):
        self.sh("sync"); self.say("poweroff")
        try: self.q.wait(60)
        except subprocess.TimeoutExpired: self.q.kill()

def gpt(p):
    """The partitions, if both copies of the table are right and the same."""
    f = open(p, "rb"); size = os.path.getsize(p) // 512; seen = []
    m = f.read(512); assert m[510:] == b"\x55\xaa" and m[450] == 0xEE, "no protective MBR"
    for at in (1, size - 1):
        f.seek(at * 512); h = f.read(512); assert h[:8] == b"EFI PART", f"no table at {at}"
        crc, = struct.unpack_from("<I", h, 16); assert zlib.crc32(h[:16] + bytes(4) + h[20:92]) == crc, "check sum of the table"
        my, other, first, last = struct.unpack_from("<4Q", h, 24); assert my == at and other == (size - 1 if at == 1 else 1), "a copy says the wrong place"
        ent, n, sz, ec = struct.unpack_from("<QIII", h, 72); f.seek(ent * 512); e = f.read(n * sz); assert zlib.crc32(e) == ec, "check sum of the entries"
        seen.append([(i + 1, *struct.unpack_from("<QQ", e, i * sz + 32), e[i * sz + 56:i * sz + 128].decode("utf-16le").rstrip("\0"), e[i * sz + 16:i * sz + 32]) for i in range(n) if any(e[i * sz:i * sz + 16])])
        assert all(first <= x[1] <= x[2] <= last for x in seen[-1]), "a partition outside"
    assert seen[0] == seen[1], "the copies differ"; return seen[0]
def mbr(p):
    f = open(p, "rb"); v = []
    def tab(at): f.seek(at * 512); s = f.read(512); assert s[510:] == b"\x55\xaa", f"no table at {at}"; return [(s[446 + 16 * i + 4], *struct.unpack_from("<II", s, 454 + 16 * i)) for i in range(4)]
    for i, (t, a, n) in enumerate(tab(0)):
        if t in (5, 15): base = a; at = a; ext = (a, n)
        elif t: v.append((i + 1, t, a, n))
    if "ext" in locals():
        k = 5
        while True:
            t = tab(at)
            if t[0][0]: v.append((k, t[0][0], at + t[0][1], t[0][2])); k += 1
            if not t[1][0]: break
            at = base + t[1][1]
    return v
def fsck(p, start, n):
    """e2fsck on a piece of the disk; the blocks the file system has."""
    d = tempfile.mktemp(suffix=".ext4"); subprocess.run(["dd", f"if={p}", f"of={d}", "bs=1048576", f"skip={start // 2048}", f"count={n // 2048}", "conv=sparse"], check=True, capture_output=True)
    subprocess.run([P + "/e2fsck", "-y", "-E", "journal_only", d], capture_output=True)
    r = subprocess.run([P + "/e2fsck", "-fn", d], capture_output=True, text=True); h = subprocess.run([P + "/dumpe2fs", "-h", d], capture_output=True, text=True).stdout; os.unlink(d)
    assert r.returncode == 0, "e2fsck: " + r.stdout[-900:]
    g = lambda k: int(re.search(rf"^{k}: +(\d+)", h, re.M).group(1)); return g("Block count") * g("Block size")
def blank(d, name, mib):
    p = f"{d}/{name}"; f = open(p, "wb"); f.truncate(mib * MIB); f.close(); return p
def with_ext4(d, name, mib, part, opts=()):
    """A GPT disk with one ext4 partition of `part` MiB, made by Linux's tools, full of files."""
    t = f"{d}/{name}.tree"; os.makedirs(t + "/a/b")
    for i in range(300): open(f"{t}/a/{'b/' if i % 3 else ''}f{i}", "wb").write(os.urandom((i * 7919) % 400000))
    p = blank(d, name, mib); fs = f"{d}/{name}.fs"
    subprocess.run([P + "/mke2fs", "-q", "-F", "-t", "ext4", *opts, "-E", "root_owner=0:0", "-d", t, fs, f"{part}M"], check=True)
    subprocess.run(["dd", f"if={fs}", f"of={p}", "bs=1048576", "seek=1", "conv=notrunc,sparse"], check=True, capture_output=True); os.unlink(fs)
    e = bytearray(16384); e[:16] = bytes.fromhex("af3dc60f838472478e793d69d8477de4"); e[16:32] = os.urandom(16); struct.pack_into("<QQ", e, 32, 2048, 2048 + part * 2048 - 1); e[56:64] = "data".encode("utf-16le")
    n = mib * 2048; g = os.urandom(16)
    def head(my, other, ent): h = bytearray(512); h[:16] = b"EFI PART\0\0\1\0\x5c\0\0\0"; struct.pack_into("<4Q", h, 24, my, other, 34, n - 34); h[56:72] = g; struct.pack_into("<QIII", h, 72, ent, 128, 128, zlib.crc32(e)); struct.pack_into("<I", h, 16, zlib.crc32(h[:92])); return h
    f = open(p, "r+b"); m = bytearray(512); m[450] = 0xEE; struct.pack_into("<II", m, 454, 1, n - 1); m[510:] = b"\x55\xaa"; f.write(m); f.write(head(1, n - 1, 2)); f.write(e); f.seek((n - 33) * 512); f.write(e); f.write(head(n - 1, 1, n - 33)); f.close(); return p

SUM = "(cd {} && find a -type f | sort | xargs sha256sum | sha256sum)"
def digest(o): return re.search(r"[0-9a-f]{64}", o).group(0)

def new(vm, d, need):
    need("table", vm.sh("tnudisk table /dev/vda gpt -y"))
    need("refuses a second word", (lambda r: (r[0], 0 if r[1] == 2 else 9))(vm.sh("tnudisk create")))
    need("ext4", vm.sh("tnudisk create /dev/vda 600M --fs ext4 --name data")); need("fat32", vm.sh("tnudisk create /dev/vda 100M --fs fat32 --name PICS")); need("swap", vm.sh("tnudisk create /dev/vda 64M --fs swap")); need("the rest, made by the kernel", vm.sh("mv /sbin/mkfs.ext4 /sbin/x && tnudisk create /dev/vda --fs ext4 --name rest && mv /sbin/x /sbin/mkfs.ext4"))
    o = need("list", vm.sh("tnudisk list /dev/vda --tsv"))
    assert len(re.findall(r"^part\t", o, re.M)) == 4 and "\text4\tdata" in o and "\tFAT32\tPICS" in o, "the list: " + o
    need("they work", vm.sh("mkdir -p /mnt/a /mnt/b && mount /dev/vda1 /mnt/a && mount /dev/vda2 /mnt/b && cp /bin/coreutils /mnt/a/ && cp /bin/coreutils /mnt/b/ && swapon /dev/vda3 && sync && cmp /bin/coreutils /mnt/b/coreutils"))
    for c, w in [("tnudisk delete /dev/vda1 -y", "mounted on /mnt/a"), ("tnudisk format /dev/vda3 ext4 -y", "used as swap"), ("tnudisk table /dev/vda gpt -y", "is mounted")]:
        o, r = vm.sh(c); assert r == 1 and w in o, f"{c}: {o}"
    # beside mounted ones the others can change
    need("delete beside mounted ones", vm.sh("tnudisk delete /dev/vda4 -y && ls /dev/vda1 && ! ls /dev/vda4 2>/dev/null && cmp /bin/coreutils /mnt/a/coreutils && echo more > /mnt/a/more && sync"))
    need("close", vm.sh("swapoff /dev/vda3; umount /mnt/a /mnt/b"))
def new_after(p, need):
    g = gpt(p); assert [(x[0], (x[2] - x[1] + 1) // 2048, x[3]) for x in g] == [(1, 600, "data"), (2, 100, "PICS"), (3, 64, "")], f"{g}"
    assert fsck(p, g[0][1], g[0][2] - g[0][1] + 1) == 600 * MIB, "size of the file system"
def grow(vm, d, need):
    for v, m in (("vda", "a"), ("vdb", "b")): need("mount", vm.sh(f"mkdir -p /mnt/{m} && mount /dev/{v}1 /mnt/{m}"))
    was = [digest(vm.sh(SUM.format(f"/mnt/{m}"))[0]) for m in "ab"]
    # in steps, while a program writes
    need("writer", vm.sh("(for i in 1 2 3 4 5 6 7 8; do cp /bin/coreutils /mnt/a/w$i; cp /bin/coreutils /mnt/b/w$i; sleep 0.2; done; echo WRIT\"\"TEN) & true"))
    for s in ("500M", "1G", "max"): need(f"grow to {s}", vm.sh(f"tnudisk resize /dev/vda1 {s} && tnudisk resize /mnt/b {s}")); print("   ", vm.sh("df -m /mnt/a /mnt/b | tail -2")[0].strip().replace("\n", " | "))
    vm.wait(b"WRITTEN", 60)
    need("the space is there", vm.sh("head -c 1500000000 /dev/zero | tr '\\0' x > /mnt/a/big && head -c 1500000000 /dev/zero | tr '\\0' y > /mnt/b/big && sync && for i in 1 2 3 4 5 6 7 8; do cmp /bin/coreutils /mnt/a/w$i && cmp /bin/coreutils /mnt/b/w$i || exit 1; done"))
    assert was == [digest(vm.sh(SUM.format(f"/mnt/{m}"))[0]) for m in "ab"], "files changed"
    need("umount", vm.sh("umount /mnt/a /mnt/b && mount /dev/vda1 /mnt/a && tail -c 5 /mnt/a/big && umount /mnt/a"))
def grow_after(p, need):
    g = gpt(p); n = g[0][2] - g[0][1] + 1; assert n > 2900 * 2048, f"{g}"; b = fsck(p, g[0][1], n); assert n * 512 - b < 40 * MIB, f"the file system has {b // MIB} MiB"
def shrink(vm, d, need):
    was = digest(vm.sh("mkdir -p /mnt/a && mount /dev/vda1 /mnt/a && " + SUM.format("/mnt/a"))[0])
    o, r = vm.sh("tnudisk resize /dev/vda1 300M -y"); assert r == 1 and "mounted" in o, o
    need("umount", vm.sh("umount /mnt/a"))
    o, r = vm.sh("tnudisk resize /dev/vda1 20M -y"); assert r == 1 and "at least" in o, o
    need("shrink", vm.sh("tnudisk resize /dev/vda1 300M -y")); need("a second one behind it", vm.sh("tnudisk create /dev/vda --fs ext4 --name two"))
    assert was == digest(vm.sh("mount /dev/vda1 /mnt/a && " + SUM.format("/mnt/a"))[0]), "files changed"
    need("min", vm.sh("umount /mnt/a && tnudisk resize /dev/vda1 min -y")); need("grow again, not mounted", vm.sh("tnudisk resize /dev/vda1 300M"))
    assert was == digest(vm.sh("mount /dev/vda1 /mnt/a && " + SUM.format("/mnt/a"))[0]), "files changed"; need("umount", vm.sh("umount /mnt/a"))
def shrink_after(p, need):
    g = gpt(p); assert len(g) == 2 and g[0][2] - g[0][1] + 1 == 300 * 2048, f"{g}"
    for x in g: b = fsck(p, x[1], x[2] - x[1] + 1); assert (x[2] - x[1] + 1) * 512 - b < 40 * MIB, f"{b}"
def mbr_(vm, d, need):
    need("table", vm.sh("tnudisk table /dev/vda mbr -y"))
    for i in range(4): need("primary", vm.sh("tnudisk create /dev/vda 64M --fs ext4"))
    o, r = vm.sh("tnudisk create /dev/vda 64M"); assert r == 1 and "four partitions" in o, o
    # an extended one with three logical ones, made elsewhere
    need("list", vm.sh("tnudisk list /dev/vdb")); o = vm.sh("tnudisk list /dev/vdb --tsv")[0]; assert len(re.findall(r"^part\t", o, re.M)) == 4, o
    need("delete the middle one", vm.sh("tnudisk delete /dev/vdb6 -y")); need("a new logical one", vm.sh("tnudisk create /dev/vdb 40M --at 201M --fs ext4")); need("one at the end", vm.sh("tnudisk create /dev/vdb --at 401M --fs fat32"))
    need("grow a logical one", vm.sh("tnudisk resize /dev/vdb6 max")); need("list", vm.sh("tnudisk list /dev/vdb; ls /dev/vdb*"))
def mbr_after(p, need):
    v = mbr(p)
    if p.endswith("0"): assert [x[0] for x in v] == [1, 2, 3, 4], f"{v}"; [fsck(p, x[2], x[3]) for x in v]; return
    print("   ", [(n, hex(t), a // 2048, l // 2048) for n, t, a, l in v]); assert [x[0] for x in v] == [1, 5, 6, 7, 8], f"{v}"; l = sorted(v, key=lambda x: x[2]); assert all(a[2] + a[3] < b[2] for a, b in zip(l[1:], l[2:])), f"{v}"
    six = v[2]; assert fsck(p, six[2], six[3]) <= six[3] * 512
def logical(d, name):
    """1: 100 MiB; extended from 150 MiB on; logical at 151 (49), 200+1 (50), 301 (99)."""
    p = blank(d, name, 800); f = open(p, "r+b")
    def tab(at, l): s = bytearray(512); [struct.pack_into("<B3xB3xII", s, 446 + 16 * i, 0, *x) for i, x in enumerate(l)]; s[510:] = b"\x55\xaa"; f.seek(at * 512); f.write(s)
    M = 2048; tab(0, [(0x83, M, 100 * M), (5, 150 * M, 600 * M)]); tab(150 * M, [(0x83, M, 49 * M), (5, 50 * M, 51 * M)]); tab(200 * M, [(0x83, M, 50 * M), (5, 150 * M, 100 * M)]); tab(300 * M, [(0x83, M, 99 * M)]); f.close(); return p
def ntfs(vm, d, need):
    need("table", vm.sh("tnudisk table /dev/vda gpt -y")); need("ntfs", vm.sh("tnudisk create /dev/vda 2500M --type windows --name Windows && mkfs.ntfs -Q -F /dev/vda1"))
    was = digest(vm.sh("mkdir -p /mnt/a && mount /dev/vda1 /mnt/a && mkdir -p /mnt/a/a && for i in 1 2 3 4 5 6 7 8 9; do cp /bin/coreutils /mnt/a/a/$i; done; sync; " + SUM.format("/mnt/a") + "; umount /mnt/a")[0])
    need("shrink", vm.sh("tnudisk resize /dev/vda1 1500M -y")); need("beside it", vm.sh("tnudisk create /dev/vda 300M --fs ext4"))
    assert was == digest(vm.sh("mount /dev/vda1 /mnt/a && " + SUM.format("/mnt/a") + "; umount /mnt/a")[0]), "files changed"
    need("delete", vm.sh("tnudisk delete /dev/vda2 -y")); o, r = vm.sh("tnudisk resize /dev/vda1 max"); assert r == 1 and "has yet to check" in o, o
    need("grow", vm.sh("ntfsfix -d /dev/vda1 && tnudisk resize /dev/vda1 max"))
    assert was == digest(vm.sh("mount /dev/vda1 /mnt/a && df -m /mnt/a && " + SUM.format("/mnt/a") + "; umount /mnt/a")[0]), "files changed"
def ntfs_after(p, need): g = gpt(p); assert len(g) == 1 and g[0][2] - g[0][1] > 2900 * 2048, f"{g}"

# ---------------------------------------------- the installer, beside others
STANDIN = b""
def standin(d):
    """What stands where Windows has its loader, on a disk of its own."""
    global STANDIN
    subprocess.run(["zig", "cc", "-target", "x86_64-uefi", "-O1", "-ffreestanding", "-fshort-wchar", "-mno-red-zone", "-nostdlib", "-o", d + "/standin.efi", os.path.dirname(os.path.abspath(__file__)) + "/src/standin.c"], check=True); STANDIN = open(d + "/standin.efi", "rb").read()
    p = blank(d, "standin", 1); f = open(p, "r+b"); f.write(STANDIN); f.close(); return p
def others(vm, need, free=0):
    """A disk as Windows and Debian leave it: an EFI partition, NTFS, ext4."""
    need("table", vm.sh("tnudisk table /dev/vda gpt -y")); need("EFI", vm.sh('tnudisk create /dev/vda 200M --fs fat32 --type efi --name "EFI system partition"'))
    need("ntfs", vm.sh('tnudisk create /dev/vda 4G --type windows --name "Basic data partition" && mkfs.ntfs -Q -F /dev/vda2')); need("ext4", vm.sh("tnudisk create /dev/vda %s --fs ext4 --name debian" % ("1500M" if free else "")))
    need("files", vm.sh("mkdir -p /mnt/e /mnt/w /mnt/d && mount /dev/vda1 /mnt/e && mkdir -p /mnt/e/EFI/Microsoft/Boot /mnt/e/EFI/debian && head -c %d /dev/vdb > /mnt/e/EFI/Microsoft/Boot/bootmgfw.efi && cp /usr/share/limine/BOOTX64.EFI /mnt/e/EFI/debian/shimx64.efi && mount /dev/vda2 /mnt/w && mkdir -p /mnt/w/Windows/System32 /mnt/w/a && cp /bin/coreutils /mnt/w/Windows/System32/ntoskrnl.exe && for i in 1 2 3 4 5 6; do cp /bin/coreutils /mnt/w/a/$i; head -c $((i * 77777)) /dev/urandom > /mnt/w/a/r$i; done; mount /dev/vda3 /mnt/d && mkdir -p /mnt/d/etc /mnt/d/a && printf 'NAME=\"Debian GNU/Linux\"\\nID=debian\\n' > /mnt/d/etc/os-release && cp /bin/coreutils /mnt/d/a/x; sync" % len(STANDIN)))
    r = [digest(vm.sh(SUM.format(f"/mnt/{m}"))[0]) for m in "wd"]; need("umount", vm.sh("umount /mnt/e /mnt/w /mnt/d; ntfsfix -d /dev/vda2")); return r
def config(vm, need, more): need("configuration", vm.sh("umask 077; printf 'disk=/dev/vda\\nuser=anna\\nuser_password=anna-7-x\\nroot_password=root-7-x\\nhostname=beside\\n%s\\n' > /root/c.conf" % more))
def install(vm, need, more, was, keep="wd"):
    print("   ", *vm.sh("sysinstall --list --tsv --places")[0].replace("\t", " | ").split("\n")[1:-1], sep="\n    "); config(vm, need, more); need("check", vm.sh("sysinstall --config /root/c.conf --check"))
    o = need("install", vm.sh("sysinstall --config /root/c.conf", 900)); print("   ", *[l for l in o.split("\n") if "beside" in l or "firmware" in l or "only for" in l])
    for m, n, w in zip("wd", (2, 3), was):
        if m in keep: assert w == digest(vm.sh(f"mount /dev/vda{n} /mnt/{m} && {SUM.format('/mnt/' + m)}; umount /mnt/{m}")[0]), f"files on {m} changed"
def started(d, p, need, uefi, local=True, menu=("Windows",)):
    """The installed system starts by itself; and its menu starts the other one."""
    longer = "replace" in p
    if longer: os.truncate(p, os.path.getsize(p) + 1500 * MIB)
    vm = VM(None, [p], uefi, password="root-7-x", secret="" if uefi else "hidden-7-x")
    try:
        need("root", vm.sh("grep ' / ' /proc/mounts && df -m / && cat /etc/fstab && mount /boot/efi && umount /boot/efi")); need("clock", vm.sh(("" if local else "! ") + "grep LOCAL /etc/adjtime"))
        if longer: print("   ", need("the root gets longer", vm.sh("tnudisk resize / max && df -m / && cp /bin/coreutils /root/x && sync && cmp /bin/coreutils /root/x")).split("\n")[-3])
        need("the disk", vm.sh("tnudisk list /dev/vda")); uefi and need("time for the menu", vm.sh("mount /boot/efi && sed -i 's/^timeout: 6/timeout: 90/' /boot/efi/EFI/BOOT/limine.conf /boot/efi/boot/limine/limine.conf && grep -c '^timeout: 90' /boot/efi/EFI/BOOT/limine.conf && umount /boot/efi")); vm.end()
    except: open("/tmp/partitions-started.log", "wb").write(vm.text); vm.q.kill(); raise
    if longer: x = gpt(p)[-1]; assert (x[2] - x[1]) // 2048 > 3800, f"{x}"; assert fsck(p, x[1], x[2] - x[1] + 1) > 3800 * MIB
    if not uefi: return
    vm = VM(None, [p], uefi, keys="x")
    try:
        time.sleep(35); vm.shot("/tmp/partitions-menu.ppm")
        [vm.key("down") for _ in range(4)]; vm.key("ret"); time.sleep(8); vm.shot("/tmp/partitions-other.ppm"); vm.wait(b"WINDOWSISHERE", 40)
    finally: vm.q.kill()
def free_(vm, d, need): install(vm, need, "place=free", others(vm, need, 1))
def cut(vm, d, need):
    was = others(vm, need); config(vm, need, "place=free"); o, r = vm.sh("sysinstall --config /root/c.conf --check"); assert r == 1 and "free space" in o, o
    config(vm, need, "place=shrink:/dev/vda2:3900M"); o, r = vm.sh("sysinstall --config /root/c.conf --check"); assert r == 1 and "at the most" in o, o
    install(vm, need, "place=shrink:/dev/vda2:2G", was)
def replace(vm, d, need):
    was = others(vm, need); config(vm, need, "place=/dev/vda1"); o, r = vm.sh("sysinstall --config /root/c.conf --check"); assert r == 1 and "needed to start" in o, o
    # an installation that fails half way leaves the others as they were
    config(vm, need, "place=/dev/vda3"); o = need("list", vm.sh("tnudisk list /dev/vda --tsv")); o, r = vm.sh("mv /usr/share/limine/limine /root/l && printf '#!/bin/sh\\nexit 3\\n' > /usr/share/limine/limine && chmod 755 /usr/share/limine/limine && sysinstall --config /root/c.conf", 900); assert r == 1 and "other partitions are as they were" in o, o
    need("after the failure", vm.sh("mv /root/l /usr/share/limine/limine; ls /dev/vda2 && ! ls /dev/vda3 2>/dev/null && ! ls /dev/vda4 2>/dev/null"))
    install(vm, need, "place=free", was, "w")
def bios(vm, d, need):
    need("ntfs", vm.sh('tnudisk table /dev/vda gpt -y && tnudisk create /dev/vda 2G --type windows --name data && mkfs.ntfs -Q -F /dev/vda1 && mkdir -p /mnt/w && mount /dev/vda1 /mnt/w && mkdir /mnt/w/a && cp /bin/coreutils /mnt/w/a/ && umount /mnt/w')); config(vm, need, "place=free\\nencrypt_password=hidden-7-x"); need("install", vm.sh("sysinstall --config /root/c.conf", 900)); need("the files", vm.sh("mount /dev/vda1 /mnt/w && cmp /bin/coreutils /mnt/w/a/coreutils && umount /mnt/w"))
def beside_after(local=True, uefi=True):
    def f(p, need):
        d = os.path.dirname(p); g = gpt(p); print("   ", [(x[0], x[1] // 2048, (x[2] - x[1] + 1) // 2048, x[3]) for x in g]); x = next(x for x in g if x[3] == "FreeTNU"); uefi and fsck(p, x[1], x[2] - x[1] + 1); started(d, p, need, d + "/vars" if uefi else None, local)
    return f

CASES = {"new": (lambda d: [blank(d, "new0", 2048)], new, new_after), "grow": (lambda d: [with_ext4(d, "grow0", 3072, 300), with_ext4(d, "grow1", 3072, 300, ("-O", "^resize_inode,^metadata_csum,uninit_bg,^64bit"))], grow, grow_after),
    "shrink": (lambda d: [with_ext4(d, "shrink0", 1200, 1000)], shrink, shrink_after), "mbr": (lambda d: [blank(d, "mbr0", 400), logical(d, "mbr1")], mbr_, mbr_after), "ntfs": (lambda d: [blank(d, "ntfs0", 3000)], ntfs, ntfs_after),
    "free": (lambda d: [blank(d, "free0", 9000), standin(d)], free_, beside_after()), "cut": (lambda d: [blank(d, "cut0", 7000), standin(d)], cut, beside_after()), "replace": (lambda d: [blank(d, "replace0", 7000), standin(d)], replace, beside_after()), "bios": (lambda d: [blank(d, "bios0", 5000)], bios, beside_after(False, False))}

def main():
    if len(sys.argv) < 2: sys.exit(__doc__)
    bad = 0
    for c in sys.argv[2:] or CASES:
        make, run, after = CASES[c]; d = tempfile.mkdtemp(prefix="partitions."); disks = make(d); vm = None
        def need(what, r):
            if r[1] != 0: raise Exception(f"{what}: exit {r[1]}: {r[0][-700:]}")
            return r[0]
        try:
            uefi = d + "/vars" if c in ("free", "cut", "replace") else None
            if uefi: shutil.copy(VARS, uefi)
            vm = VM(sys.argv[1], disks, uefi); run(vm, d, need); vm.end()
            for p in disks: p.endswith("standin") or after(p, need)
            print(f"{c}: ok", flush=True)
        except Exception as e: bad = 1; print(f"{c}: FAILED: {e}", flush=True)
        finally:
            if vm: vm.q.kill()
            if vm and os.environ.get("KEEP"): open(f"{os.environ['KEEP']}/partitions-{c}.log", "wb").write(vm.text)
            if not os.environ.get("STAY"): subprocess.run(["rm", "-rf", d])
            else: print(d)
    sys.exit(bad)
main()
