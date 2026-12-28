#!/usr/bin/env python3
"""Do the Intel drivers (iwm, iwx) accept the firmware we ship? Their own
iwm_read_firmware()/iwx_read_firmware(), cut out of the driver and compiled for
this computer, reads every image and has to get to its end; and what it found
has to be all there is in the file (it was in 0.6.0 that one section type more
in the images of 7265D, 8260 and 8265 made the driver refuse them: error 22).
usage: fwparse.py DIRECTORY [with the files iwm-*, iwx-*: /lib/firmware]"""
import glob, os, re, struct, subprocess, sys, tempfile

BSD = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../kernel/compat/bsd")
TOP = """
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stddef.h>
#include <stdbool.h>
#include <errno.h>
#define __FreeTNU__ 1
#define __packed __attribute__((packed))
#define u_char unsigned char
#define bus_addr_t uint64_t
#define le32_to_cpup(p) (*(p))
#define IEEE80211_NWID_LEN 32
struct ieee80211_frame { uint8_t b[24]; };
#define le32toh(x) (x)
#define le16toh(x) (x)
#define htole32(x) (x)
#define htole16(x) (x)
#define roundup(x, y) ((((x) + ((y) - 1)) / (y)) * (y))
#define howmany(x, y) (((x) + ((y) - 1)) / (y))
#define nitems(a) (sizeof(a) / sizeof((a)[0]))
#define setbit(a, i) (((uint8_t *)(a))[(i) / 8] |= 1 << ((i) % 8))
#define NBBY 8
#define KASSERT(x) do { if (!(x)) { printf("KASSERT %s\\n", #x); exit(3); } } while (0)
#define DPRINTF(x) do { printf x; } while (0)
#define DEVNAME(sc) "X"
#define M_DEVBUF 0
#define M_WAITOK 0
#define M_NOWAIT 0
#define M_ZERO 0
#define INFSLP 0
#define tsleep_nsec(a, b, c, d) abort()
#define wakeup(a) ((void)(a))
#define free(p, t, n) free(p)
#define malloc(n, t, f) calloc(1, n)
#define ETHER_ADDR_LEN 6
#define IEEE80211_CHAN_MAX 255
#define IFF_DEBUG 4
static const char *File;
static int loadfirmware(const char *name, u_char **p, size_t *n) {
	FILE *f = fopen(File, "rb"); if (!f) return ENOENT;
	fseek(f, 0, SEEK_END); *n = ftell(f); rewind(f); *p = (malloc)(*n); fread(*p, 1, *n, f); fclose(f); return 0;
}
"""

def cut(src, first, last):
    """The functions from `first` to `last`, and what lies between them."""
    a = re.search(r"^[a-z][^\n]*\n%s\(" % first, src, re.M).start(); b = src.index("\n}\n", re.search(r"^%s\(" % last, src, re.M).start()) + 3
    return src[a:b]

def build(x, where):
    d = BSD + "/dev/pci/if_iw%s" % x; src = open(d + ".c").read(); var = open(d + "var.h").read()
    code = "\n".join(cut(src, f, f) for f in ["iw%s_%s" % (x, f) for f in ("store_cscheme", "firmware_store_section", "set_default_calib", "fw_info_free", "fw_version_str", "read_firmware")])
    code = re.search(r"^struct iw%s_tlv_calib_data \{.*?^\}[^;]*;" % x, src, re.S | re.M).group(0) + "\n" + code
    names = re.findall(r"\bsc->([a-z_0-9]+)", code)
    soft = re.search(r"^struct iw%s_softc \{.*?^\};" % x, var, re.S | re.M).group(0)
    fields = []
    for n in dict.fromkeys(names):
        m = re.search(r"^\t[a-z][^;{}]*\b%s(\[[^;]*\])*;" % n, soft, re.M)
        if n == "sc_ic": continue
        if not m: sys.exit("no field %s" % n)
        fields.append(m.group(0))
    # the types these fields need, in the order of the header
    types = [m.group(0) for m in re.finditer(r"^(struct|enum) (iw%s_\w+) \{.*?^\}[^;\n]*;" % x, var, re.S | re.M) if re.search(r"fw_info|ucode_type|device_family|ucode_status|iwx_uc\b|error_event|firmware_version", m.group(2))]
    defs = "\n".join(re.findall(r"^#define\s+IW%s_(?:UCODE_SECT_MAX|FW_STATUS\w*|UCODE_\w+|FW\w+|DEVICE_FAMILY\w*|MAX_\w+|DEFAULT\w+|ERROR_EVENT\w+|.*STATUS.*)[^\n]*" % x.upper(), var, re.M))
    more = "\n".join(re.findall(r"^#define\s+IW%s_(?:DEFAULT_SCAN_CHANNELS|MAX_SCAN_CHANNELS|FW_ADDR_CACHE_CONTROL)[^\n]*" % x.upper(), src, re.M))
    main = """
int main(int n, char **v) {
	static struct iw%s_softc sc; sc.sc_fwname = File = v[1];
	int e = iw%s_read_firmware(&sc), all = 0;
	for (int i = 0; i < IW%s_UCODE_TYPE_MAX; i++) all += sc.sc_fw.fw_sects[i].fw_count;
	printf("RESULT %%d sections %%d version %%s channels %%d\\n", e, all, sc.sc_fwver, sc.sc_capa_n_scan_channels);
	return 0;
}""" % (x, x, x.upper())
    ic = "struct ifnet { int if_flags; };\nstruct ieee80211com { struct ifnet ic_if; };\n"
    c = TOP + ic + '#include "%s/dev/pci/if_iw%sreg.h"\n' % (os.path.abspath(BSD), x) + defs + "\n" + more + "\n" + "\n".join(types) + "\nstruct iw%s_softc {\n\tstruct ieee80211com sc_ic;\n" % x + "\n".join(fields) + "\n};\n" + code + main
    p = os.path.join(where, "iw%s.c" % x); open(p, "w").write(c)
    subprocess.run([os.environ.get("CC", "cc"), "-std=gnu11", "-w", "-g", "-fsanitize=address,undefined", "-fno-sanitize=alignment", "-o", p[:-2], p], check=True)
    return p[:-2]

def sections(f):
    """How many pieces of code and data the file has: types 1 to 3 are the old
    form, 19 (runtime), 20 (init), 21 (wake) and 24 (the usniffer) the new one."""
    d = open(f, "rb").read(); at = 88; n = 0; kinds = set()
    while at + 8 <= len(d):
        t, l = struct.unpack_from("<II", d, at); at += 8 + (l + 3 & ~3); kinds.add(t); n += t in (19, 20, 21, 24, 34)
    return n, kinds

def main():
    root = sys.argv[1]; bad = 0; seen = 0
    with tempfile.TemporaryDirectory() as tmp:
        for x in "mx":
            exe = build(x, tmp)
            for f in sorted(glob.glob(root + "/iw%s-*" % x)):
                if f.endswith(".pnvm") or not os.path.isfile(f): continue
                r = subprocess.run([exe, f], capture_output=True, text=True); m = re.search(r"RESULT (-?\d+) sections (\d+) version (\S*) channels (\d+)", r.stdout)
                want, kinds = sections(f); ok = bool(m) and m[1] == "0" and int(m[2]) == want and not r.returncode; bad += not ok; seen += 1
                print("%s %s: %s" % ("ok  " if ok else "FAIL", os.path.basename(f), "error %s, %s of %d sections, version %s, %s channels" % (m[1], m[2], want, m[3], m[4]) if m else r.stdout[-300:] + r.stderr[-600:]))
                if not ok: print("     " + " | ".join(l for l in r.stdout.splitlines() if "error" in l or "short" in l))
    if not seen: sys.exit("no firmware in " + root)
    sys.exit(bad and "%d of %d refused" % (bad, seen))

if __name__ == "__main__": main()
