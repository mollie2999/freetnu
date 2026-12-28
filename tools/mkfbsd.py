#!/usr/bin/env python3
"""Build the images of the network drivers that come from FreeBSD.

usage: tools/mkfbsd.py --kernel KERNEL --out DIR [--work DIR] [IMAGE...]
  KERNEL   the kernel binary the images are for
  DIR      gets an image for each family (bxe, ...) and modules.net,
           which says which card wants which
  IMAGE    only these

The drivers are in kernel/compat/bsd/freebsd/dev, as FreeBSD has them. Each
image has its own copy of freebsd/core, which is to a driver what FreeBSD's
kernel is, on top of OpenBSD's. A driver's file reads include/fb.h first; every
header that it asks for by name is one made here: it is empty, and leads to
OpenBSD's of that name while fb.h itself is read.
"""
import concurrent.futures, os, re, subprocess, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mkkmod
from mkwlan import Obj, stale, read, LAX, OURS, JOBS, SRC, REPO

TOP = os.path.join(SRC, "freebsd")
# family: (directories, flags, files that are left out, cards: "vendor device...; ...")
IMAGES = {
    "bxe": (["dev/bxe"], [], "", "14e4 164e 164f 1650 1662 1663 166f 168a 16a5 16a9 168e 16ae 16af 163d 163e 163f 16a2 16a1 16a4 168d 16ab 16ad"),
    "ena": (["dev/ena", "dev/ena-com"], [], "", "1d0f 0ec2 1ec2 ec20 ec21"),
    "gve": (["dev/gve"], [], "", "1ae0 0042"),
    "mana": (["dev/mana"], ["-DFB_OWN_BITS"], "", "1414 00ba"),
    "sfxge": (["dev/sfxge", "dev/sfxge/common"], [], "", "1924 0803 0813 0903 0923 1903 1923 0a03 1a03 0b03 1b03"),
    "qlnxe": (["dev/qlnxe"], ["-DCONFIG_ECORE_L2", "-DECORE_CONFIG_DIRECT_HWFN"],
              "ecore_sriov ecore_vf ecore_rdma ecore_roce ecore_iwarp ecore_ooo ecore_ll2 qlnx_rdma", "1077 1634 1644 1654 1656 8070"),
    "qlxgb": (["dev/qlxgb"], [], "", "1077 8020"),
    "qlxgbe": (["dev/qlxgbe"], [], "", "1077 8030"),
    "cxgb": (["dev/cxgb", "dev/cxgb/common", "dev/cxgb/sys"], [], "", "1425 0020 0021 0022 0023 0024 0025 0026 0030 0031 0032 0035 0036 0037"),
    "cxgbe": (["dev/cxgbe", "dev/cxgbe/common"], [], "", "1425 4400 4401 4402 4403 4404 4405 4406 4407 4408 4409 440a 440e "
              "5400 5401 5402 5403 5407 5409 540a 540d 540e 5410 5411 5412 5414 5415 5418 5419 541a 541b 5483 5484 "
              "6400 6401 6402 6403 6404 6405 6406 6407 6408 6409 640d 6410 6411 6414 6415 6480 6481 6482 6483 6484"),
    "enic": (["dev/enic", "dev/iflib"], [], "", "1137 0043 0071"),
    "axgbe": (["dev/axgbe", "dev/iflib"], [], "", "1022 1458 1459"),
    "liquidio": (["dev/liquidio", "dev/liquidio/base"], [], "", "177d 9702"),
}
ASKS = re.compile(r'^[ \t]*#[ \t]*include[ \t]*(?:<([^>]+)>|"([^"]+)")', re.M)

def shadow(work, families):
    """Headers for what the drivers of each family include and do not have themselves (what a family has comes first in its search)."""
    made = set()
    for top, d in [([f"{TOP}/{d}" for d in ds], f"{TOP}/{d}") for ds in families for d in ds]:
        for p, _, files in os.walk(d):
            for f in files:
                if not f.endswith((".c", ".h")): continue
                for m in ASKS.finditer(read(f"{p}/{f}")):
                    n = m[1] or m[2]
                    if m[2] and (os.path.exists(f"{p}/{n}") or any(os.path.exists(f"{x}/{n}") for x in top)): continue
                    if any(os.path.exists(f"{x}/{n}") for x in [TOP, f"{TOP}/dev", f"{TOP}/include"] + top): continue
                    made.add(n)
    for f in ("fb.h",):
        for m in ASKS.finditer(read(f"{TOP}/include/{f}")):
            if m[1]: made.add(m[1])
    for p, _, files in os.walk(f"{work}/shadow"):
        for f in files:
            if os.path.relpath(f"{p}/{f}", f"{work}/shadow") not in made: os.unlink(f"{p}/{f}")
    for n in made:
        p = f"{work}/shadow/{n}"
        os.makedirs(os.path.dirname(p), exist_ok=True)
        has = any(os.path.exists(f"{x}/{n}") for x in (SRC, f"{SRC}/freetnu/include", f"{SRC}/freetnu/gen/opt", f"{work}/inc"))
        t = f"#ifdef FB_INSIDE\n#include_next <{n}>\n#endif\n" if has else "\n"
        if not os.path.exists(p) or read(p) != t:
            with open(p, "w") as o: o.write(t)

def main():
    a = sys.argv[1:]
    kernel = out = None
    work, names = os.path.join(REPO, "build", "fbsd-obj"), []
    while a:
        x = a.pop(0)
        if x == "--kernel" and a: kernel = a.pop(0)
        elif x == "--out" and a: out = a.pop(0)
        elif x == "--work" and a: work = os.path.abspath(a.pop(0))
        elif x in IMAGES: names.append(x)
        else: print(__doc__); return 2
    if not kernel or not out: print(__doc__); return 2
    names = names or list(IMAGES)
    os.makedirs(f"{work}/inc", exist_ok=True); os.makedirs(out, exist_ok=True)
    for l in ("machine", "amd64"):
        if not os.path.islink(f"{work}/inc/{l}"): os.symlink(f"{SRC}/machine", f"{work}/inc/{l}")
    os.makedirs(f"{work}/shadow", exist_ok=True)
    shadow(work, [IMAGES[n][0] for n in names])
    bsd = [f"-I{SRC}/freetnu/include", f"-I{SRC}/freetnu/gen/opt", f"-I{work}/inc", f"-I{SRC}", f"-I{SRC}/arch"]
    since = max(os.path.getmtime(p) for p in (os.path.abspath(__file__), mkkmod.__file__))
    base = [mkkmod.CLANG] + mkkmod.CFLAGS + ["-ffunction-sections", "-fdata-sections", f"-ffile-prefix-map={SRC}=sys"]
    jobs, objs = [], {}
    def add(path, obj, flags):
        if stale(obj, since): jobs.append((path, obj, base + flags + ["-MD", "-MF", obj[:-2] + ".d", "-o", obj, path]))
        return obj
    core = [add(f"{TOP}/core/{f}", f"{work}/core_{f[:-2]}.o", [f"-I{TOP}/include"] + bsd + OURS) for f in sorted(os.listdir(f"{TOP}/core")) if f.endswith(".c")]
    for n in names:
        dirs, flags, without, _ = IMAGES[n]
        without = without.split()
        objs[n] = []
        for dd in dirs:
            for f in sorted(os.listdir(f"{TOP}/{dd}")):
                if f.endswith(".c") and f[:-2] not in without:
                    objs[n].append(add(f"{TOP}/{dd}/{f}", f"{work}/{n}_{dd.replace('/', '_')}_{f[:-2]}.o",
                                       [f"-I{TOP}/{d}" for d in dirs] + [f"-I{work}/shadow", f"-I{TOP}/include", f"-I{TOP}/dev", f"-I{TOP}"] + bsd + ["-include", f"{TOP}/include/fb.h"] + LAX + ["-ferror-limit=0"] + flags))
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
    lines = []
    for n in names:
        syms = [s for o in objs[n] for s in Obj(o).names()]
        mods, inits = ([s for s in syms if s.startswith(p)] for p in ("fb_module_", "fb_init_"))
        entry = f"{work}/{n}_entry.c"
        text = f'struct fb_module;\nconst char fb_family[] = "{n}";\n' + "".join(f"extern const struct fb_module {s};\n" for s in mods)
        text += "const struct fb_module *const fb_modules[] = { " + "".join(f"&{s}, " for s in mods) + "0 };\n"
        text += "struct fb_init;\n" + "".join(f"extern const struct fb_init {s};\n" for s in inits)
        text += "const struct fb_init *const fb_inits[] = { " + "".join(f"&{s}, " for s in inits) + "0 };\n"
        with open(entry, "w") as f: f.write(text)
        r = subprocess.run(base + [entry, "-o", entry[:-2] + ".o"], capture_output=True, text=True)
        if r.returncode: print(r.stderr); return 1
        argv, sys.argv = sys.argv, ["mkkmod", "--kernel", kernel, "-o", f"{out}/{n}.kmod", "--exports", "", *core, *objs[n], entry[:-2] + ".o"]
        rc = mkkmod.main()
        sys.argv = argv
        if rc: return rc
        print(f"{out}/{n}.kmod: {os.path.getsize(f'{out}/{n}.kmod') // 1024} KiB")
    for n in IMAGES:
        if not os.path.exists(f"{out}/{n}.kmod"): continue
        v, *ds = IMAGES[n][3].split()
        lines += [f"pci {v}:{d} {n}" for d in ds]
    with open(f"{out}/modules.net", "w") as f: f.write("\n".join(lines) + "\n")
    return 0

if __name__ == "__main__": sys.exit(main())
