#!/usr/bin/env python3
"""A disk with Mesa and test programs for a kernel test, from universev2's packages.

usage: tests/qemu/gldisk.py REPO OUT.img [--with DIR] [PACKAGE...]

REPO is the `out` directory of universev2 (Packages and the .tpkg files). The
packages (default: Mesa with virgl, eglinfo, modetest) and what they need are
unpacked into an ext2 image, DIR's files go into its /t. In the guest:

  mount /dev/sdb /mnt/gl; for d in dev proc sys tmp; do mount --bind /$d /mnt/gl/$d; done
  chroot /mnt/gl /usr/bin/eglinfo
"""
import os, re, shutil, subprocess, sys, tarfile, tempfile

DEFAULT = ["mesa-dri-gallium", "mesa-egl", "mesa-gbm", "mesa-gles", "mesa-utils", "libdrm-tests"]

def key(v):
    return [(1, int(x)) if x.isdigit() else (0, x) for x in re.findall(r"\d+|[a-z]+", v)]

def index(repo):
    """The newest version of every package: name -> (file, needs)."""
    best, provides = {}, {}
    for e in open(os.path.join(repo, "Packages"), errors="replace").read().split("\n\n"):
        f = dict(l.split(": ", 1) for l in e.splitlines() if ": " in l)
        if "Package" not in f: continue
        n = f["Package"]
        if n in best and key(best[n]["Version"]) >= key(f["Version"]): continue
        best[n] = f
        for p in f.get("Provides", "").split(","):
            if p.strip(): provides.setdefault(re.split(r"[ (=<>]", p.strip())[0], n)
    return best, provides

def main():
    a = sys.argv[1:]
    if len(a) < 2: print(__doc__); return 2
    extra = None
    if "--with" in a: i = a.index("--with"); extra = a[i + 1]; del a[i:i + 2]
    repo, out, want = a[0], a[1], a[2:] or DEFAULT
    best, provides = index(repo)
    todo, have = list(want), []
    while todo:
        n = todo.pop()
        n = n if n in best else provides.get(n, n)
        if n in have: continue
        if n not in best: print("not there:", n); continue
        have.append(n)
        todo += [re.split(r"[ (=<>|]", d.strip())[0] for d in best[n].get("Depends", "").split(",") if d.strip()]
    stage = tempfile.mkdtemp(prefix="gldisk", dir=os.path.dirname(os.path.abspath(out)))
    try:
        for d in ("dev", "proc", "sys", "tmp", "t", "etc", "bin", "lib", "usr/bin", "usr/lib"): os.makedirs(os.path.join(stage, d), exist_ok=True)
        for n in sorted(have):
            with tarfile.open(os.path.join(repo, best[n]["Filename"])) as t:
                for m in t:
                    if not m.name.startswith("files/"): continue
                    m.name = m.name[6:]
                    if not m.name or m.name.startswith(("usr/share/doc", "usr/share/man", "usr/share/locale", "usr/share/terminfo")): continue  # (terminfo has names a Mac takes for the same)
                    if m.islnk() and m.linkname.startswith("files/"): m.linkname = m.linkname[6:]
                    m.mode |= 0o600
                    t.extract(m, stage, filter="tar")
        if extra: shutil.copytree(extra, os.path.join(stage, "t"), dirs_exist_ok=True)
        kib = int(subprocess.check_output(["du", "-sk", stage]).split()[0])
        mke2fs = shutil.which("mke2fs") or "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs"
        if os.path.exists(out): os.remove(out)
        subprocess.run([mke2fs, "-q", "-t", "ext2", "-L", "gldisk", "-m", "0", "-d", stage, out, f"{kib + kib // 8 + 8192}k"], check=True)
        print(f"{out}: {len(have)} packages, {os.path.getsize(out) >> 20} MiB")
    finally:
        shutil.rmtree(stage, ignore_errors=True)

if __name__ == "__main__": sys.exit(main())
