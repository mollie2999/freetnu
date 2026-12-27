#!/usr/bin/env python3
"""drmtime.kmod, the test of the graphics drivers' clock, compiled like a
graphics driver for the kernel and the drm.kmod that were built last.
  usage: tests/kmod/drmtime.py [OUTDIR]     (default build/test/progs/bin/kmod; run after `make kmods`, before tests/progs/build.sh makes the disk)
"""
import os, subprocess, sys
top = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(top, "tools"))
import drm_sync as d, mkdrm, mkkmod

out = sys.argv[1] if len(sys.argv) > 1 else f"{top}/build/test/progs/bin/kmod"
kmods, kernel = os.environ.get("KMODS", f"{top}/build/kmods"), os.environ.get("KERNEL", f"{top}/kernel/target/x86_64-unknown-none/release/freetnu")
os.makedirs(out, exist_ok=True)
inc = d.include_flags(mkdrm.SRC, d.COPY, f"{top}/build/drm-obj") + [f"-I{mkdrm.SRC}/freetnu/include", f"-I{mkdrm.SRC}/{mkdrm.GLUE}"]
subprocess.run([d.CLANG, "-c", f"{top}/tests/kmod/drmtime.c", "-o", f"{out}/drmtime.o"] + mkdrm.CFLAGS + inc + mkdrm.STRICT, check=True)
sys.argv = ["mkkmod", "--kernel", kernel, "-o", f"{out}/drmtime.kmod", "--needs", f"{kmods}/drm.kmod", f"{out}/drmtime.o"]
rc = mkkmod.main()
os.unlink(f"{out}/drmtime.o")
sys.exit(rc)
