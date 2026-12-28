#!/usr/bin/env python3
"""Build the images of the wireless drivers that come from Linux.

usage: tools/mkwlan.py --kernel KERNEL --out DIR [--work DIR] [IMAGE...]
  KERNEL   the kernel binary the images are for
  DIR      gets an image for each family (rtw88, rtw89, ...) and modules.wlan,
           which says which card wants which
  IMAGE    only these

The drivers are in kernel/compat/bsd/linuxwlan, one directory for each family,
as Linux and FreeBSD have them (tools/wlan_sync.py). Each image has its own
copy of linuxwlan/core, which is to a driver what Linux's mac80211, PCI and
USB are, on top of OpenBSD's net80211. A file is compiled again when it, or a
header it read, is newer than its object.
"""
import concurrent.futures, os, struct, subprocess, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mkkmod

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = os.path.join(REPO, "kernel", "compat", "bsd")
TOP = os.path.join(SRC, "linuxwlan")
JOBS = min(6, os.cpu_count() or 1)
# the drivers as others wrote them, and our own code
LAX = ["-Wno-everything"] + ["-Werror=" + w for w in ("incompatible-pointer-types", "int-conversion", "implicit-function-declaration", "return-type")]
OURS = ["-Wall", "-Wno-pointer-sign", "-Wno-address-of-packed-member", "-Wno-unused-function", "-Wno-unused-variable", "-Wno-unused-but-set-variable", "-Wno-parentheses", "-Wno-logical-op-parentheses", "-Wno-missing-braces", "-Werror"]

# family: (directories, flags)
IMAGES = {
    "rtw88": (["rtw88", "own/rtw88"], LAX),
    "rtw89": (["rtw89"], LAX),
    "ath9k": (["ath/ath9k", "ath"], LAX + ["-DCONFIG_ATH9K_PCI", "-DCONFIG_ATH9K_BTCOEX_SUPPORT", "-DCONFIG_ATH9K_PCOEM"]),
    "ath10k": (["ath/ath10k", "ath"], LAX + ["-DCONFIG_ATH10K_DEBUG", "-DCONFIG_ATH10K_PCI"]),
    "mt76": (["mt76"] + [f"mt76/mt{x}" for x in ("76x0", "76x2", "7603", "7615", "7921", "7925")] + ["own/mt76"], LAX + ["-DCONFIG_PM", f"-I{TOP}/own/mt76"]),
    "brcmsmac": (["brcmsmac", "brcmsmac/phy", "brcmsmac/brcmutil", "own/brcmsmac"],
                 LAX + ['-DKBUILD_MODNAME="brcmsmac"'] + [f"-I{TOP}/brcmsmac{x}" for x in ("", "/phy", "/include")]),
    "iwlwifi": (["iwlwifi"] + [f"iwlwifi/{d}" for d in ("cfg", "fw", "mld", "pcie", "pcie/gen1_2")] + ["own/iwlwifi"],
                LAX + [f"-I{TOP}/iwlwifi", f"-I{TOP}/own/iwlwifi", "-include", "net/ipv6.h", "-include", "iwl-modparams.h", "-DLX_FIRMWARE_QUIET=1", '-DKBUILD_MODNAME="iwlwifi"', "-DCONFIG_IWLMLD=1", "-DCONFIG_IWLWIFI_DEBUG=1", "-DCONFIG_PM", "-DCONFIG_PM_SLEEP"]),
    "wlsimlx": (["sim"], OURS),
}

def read(p):
    with open(p, encoding="utf-8", errors="replace") as f: return f.read()

def stale(obj, since):
    dep = obj[:-2] + ".d"
    if not os.path.exists(obj) or not os.path.exists(dep): return True
    t = os.path.getmtime(obj)
    if t < since: return True
    for w in read(dep).replace("\\\n", " ").split()[1:]:
        try:
            if os.path.getmtime(w) > t: return True
        except OSError: return True
    return False

class Obj:
    """The symbols and the data of an object file."""
    def __init__(self, path):
        b = self.b = open(path, "rb").read()
        shoff, = struct.unpack_from("<Q", b, 0x28)
        size, num, names = struct.unpack_from("<HHH", b, 0x3A)
        self.sec = [struct.unpack_from("<IIQQQQIIQQ", b, shoff + i * size) for i in range(num)]
        self.sym = []
        for s in self.sec:
            if s[1] != 2: continue
            text = self.sec[s[6]][4]
            for o in range(s[4], s[4] + s[5], 24):
                n, info, _, shndx, value, _ = struct.unpack_from("<IBBHQQ", b, o)
                self.sym.append((b[text + n:b.index(b"\0", text + n)].decode(), info, shndx, value))
    def names(self): return [s[0] for s in self.sym if s[2] and s[1] >> 4 == 1]
    def pointer(self, name):
        """What the pointer `name` points to: (section, offset)."""
        _, _, sec, value = next(s for s in self.sym if s[0] == name)
        for s in self.sec:
            if s[1] != 4 or s[7] != sec: continue
            for o in range(s[4], s[4] + s[5], 24):
                off, info, add = struct.unpack_from("<QQq", self.b, o)
                if off == value: t = self.sym[info >> 32]; return t[2], t[3] + add
        raise SystemExit(f"{name}: points nowhere")
    def at(self, where): return self.sec[where[0]][4] + where[1]

def ids(obj):
    """The cards of a driver's tables: ("pci", vendor, device), ("usb", vendor, product)."""
    out = []
    for n in obj.names():
        if not n.startswith("lx_ids_"): continue
        bus, at = n.split("_")[2], obj.at(obj.pointer(n))
        while bus == "pci":
            v, d = struct.unpack_from("<HH", obj.b, at)
            if v == 0: break
            out.append(("pci", v, d)); at += 24
        while bus == "usb":
            flags, v, p = struct.unpack_from("<HHH", obj.b, at)
            if flags == 0: break
            if flags & 3 == 3: out.append(("usb", v, p))
            at += 32
    return out

def main():
    a = sys.argv[1:]
    kernel = out = None
    work, names = os.path.join(REPO, "build", "wlan-obj"), []
    while a:
        x = a.pop(0)
        if x == "--kernel" and a: kernel = a.pop(0)
        elif x == "--out" and a: out = a.pop(0)
        elif x == "--work" and a: work = os.path.abspath(a.pop(0))
        elif x in IMAGES: names.append(x)
        else: print(__doc__); return 2
    if not kernel or not out: print(__doc__); return 2
    names = names or [n for n in IMAGES if n != "wlsimlx"]
    os.makedirs(f"{work}/inc", exist_ok=True); os.makedirs(out, exist_ok=True)
    for l in ("machine", "amd64"):
        if not os.path.islink(f"{work}/inc/{l}"): os.symlink(f"{SRC}/machine", f"{work}/inc/{l}")
    inc = [f"-I{TOP}/include", f"-I{SRC}/freetnu/include", f"-I{SRC}/freetnu/gen/opt", f"-I{work}/inc", f"-I{SRC}/dev/pci/drm/include",
           f"-I{SRC}/dev/pci/drm/include/uapi", f"-I{SRC}", f"-I{SRC}/arch"]
    since = max(os.path.getmtime(p) for p in (os.path.abspath(__file__), mkkmod.__file__))
    base = [mkkmod.CLANG] + mkkmod.CFLAGS + ["-ffunction-sections", "-fdata-sections", f"-ffile-prefix-map={SRC}=sys"]
    jobs, objs = [], {}
    def add(path, obj, flags):
        if stale(obj, since): jobs.append((path, obj, base + flags + ["-MD", "-MF", obj[:-2] + ".d", "-o", obj, path]))
        return obj
    core = []
    for f in sorted(os.listdir(f"{TOP}/core")):
        # net.c is OpenBSD's side: Linux's headers are not for it
        if f.endswith(".c"): core.append(add(f"{TOP}/core/{f}", f"{work}/core_{f[:-2]}.o", OURS + (inc[1:] if f == "net.c" else inc)))
    for n in names:
        dirs, flags = IMAGES[n]
        objs[n] = []
        for dd in dirs:
            for f in sorted(os.listdir(f"{TOP}/{dd}")):
                if f.endswith(".c"):
                    objs[n].append(add(f"{TOP}/{dd}/{f}", f"{work}/{n}_{dd.replace('/', '_')}_{f[:-2]}.o",
                                       ["-include", f"{TOP}/include/lx.h", f"-I{TOP}/{dd}"] + inc + flags))
    def one(j):
        r = subprocess.run(j[2], capture_output=True, text=True)
        if r.returncode and os.path.exists(j[1]): os.unlink(j[1])
        return j[0], r.returncode, r.stderr
    failed = 0
    with concurrent.futures.ThreadPoolExecutor(JOBS) as ex:
        for f, rc, err in ex.map(one, jobs):
            if rc: failed += 1; print(f"{f}:\n{err}")
    print(f"{len(jobs)} compiled, {failed} failed, {len(core) + sum(map(len, objs.values()))} in all")
    if failed: return 1
    cards = {}
    for n in names:
        found = {"pci": [], "usb": [], "init": []}
        for o in objs[n]:
            e = Obj(o)
            for s in e.names():
                for k in found:
                    if s.startswith(f"lx_{k}_"): found[k].append(s)
            for c in ids(e): cards.setdefault(c, n)
        entry = f"{work}/{n}_entry.c"
        text = f'const char lx_family[] = "{n}";\n'
        for k, t in (("pci", "struct pci_driver"), ("usb", "struct usb_driver")):
            text += f"{t};\n" + "".join(f"extern {t} {s};\n" for s in found[k])
            room = len(found[k]) + 9        # (core.h: LX_MORE, and the end)
            text += f"{t} *lx_{k}_drivers[{room}] = {{ " + "".join(f"&{s}, " for s in found[k]) + f"0 }};\nconst int lx_{k}_room = {room};\n"
        text += "".join(f"extern int {s}(void);\n" for s in found["init"]) + "int (*const lx_inits[])(void) = { " + "".join(f"{s}, " for s in found["init"]) + "0 };\n"
        with open(entry, "w") as f: f.write(text)
        r = subprocess.run(base + [entry, "-o", entry[:-2] + ".o"], capture_output=True, text=True)
        if r.returncode: print(r.stderr); return 1
        argv, sys.argv = sys.argv, ["mkkmod", "--kernel", kernel, "-o", f"{out}/{n}.kmod", "--exports", "", *core, *objs[n], entry[:-2] + ".o"]
        rc = mkkmod.main()
        sys.argv = argv
        if rc: return rc
        print(f"{out}/{n}.kmod: {os.path.getsize(f'{out}/{n}.kmod') // 1024} KiB, {len(set(c for c in cards if cards[c] == n))} cards")
    with open(f"{out}/modules.wlan", "w") as f:
        for (bus, v, d), n in sorted(cards.items()): f.write(f"{bus} {v:04x}:{d:04x} {n}\n")
    return 0

if __name__ == "__main__": sys.exit(main())
