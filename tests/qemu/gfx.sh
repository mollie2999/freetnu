#!/bin/sh
# The graphics drivers on the simulated cards (tests/qemu/devices): xe on three chips, i915 with the GuC and
# with execution lists, nouveau, and the power of a laptop's second GPU.
#   QEMU=... tests/qemu/gfx.sh [ISO] [TEST...]      (xe xe-b080 xe-9a49 i915-guc i915 nouveau gpupower gfx-devmap)
# Needs build/kmods, tests/progs/build.sh and mke2fs. Transcripts: build/test/gfx-*.log
set -u
cd "$(dirname "$0")/../.."
iso="${1:-build/freetnu.iso}"; [ $# -gt 0 ] && shift
[ $# -gt 0 ] || set -- xe xe-b080 xe-9a49 i915-guc i915 nouveau gpupower gfx-devmap
M=${MKE2FS:-$(command -v mke2fs || echo /opt/homebrew/opt/e2fsprogs/sbin/mke2fs)}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
P=${QS_PORT:-4800}; B=build/test/progs/bin
mkdir -p "$T/d/fw" "$T/d/kmods"
python3 tests/qemu/devices/mkxefw.py "$T/d/fw" > /dev/null || exit 1
cp $B/xetest $B/xetest32 $B/drmabi32 $B/drmabi64 $B/i915test32 $B/i915test64 $B/nouveautest "$T/d/" || exit 1
cp build/kmods/drm.kmod build/kmods/xe.kmod build/kmods/i915.kmod build/kmods/nouveau.kmod build/kmods/modules.pci "$T/d/kmods/" || exit 1
"$M" -q -t ext2 -d "$T/d" "$T/d.img" 160M || exit 1
python3 tests/qemu/ssdt-gpu.py "$T/ssdt.bin" > /dev/null
disk() { echo "-drive file=$1,format=raw,if=ide,index=1"; }
one() { # NAME PORT
    x="-smp ${SMP:-4} -cpu max -m 4G -snapshot"; t=$1
    case $1 in
        xe) x="$x -vga vmware $(disk "$T/d.img") -device intel-xe-test,addr=0x10" ;;
        xe-*) t=xe; x="$x -vga vmware $(disk "$T/d.img") -device intel-xe-test,addr=0x10,devid=0x${1#xe-}" ;;
        i915) x="$x -vga vmware $(disk "$T/d.img") -device intel-xe-test,addr=0x10,devid=0x9a49" ;;
        i915-guc) t=i915; x="$x -vga vmware $(disk "$T/d.img") -device intel-xe-test,addr=0x10,devid=0x9a49 -fw_cfg name=opt/freetnu.cmdline,string=i915.enable_guc=3" ;;
        nouveau) x="$x -vga vmware $(disk "$T/d.img") -device nvidia-test,addr=0x10" ;;
        gpupower) x="$x -acpitable sig=SSDT,rev=2,data=$T/ssdt.bin -device pcie-root-port,id=peg,bus=pcie.0,addr=6.0,chassis=1 -device testgpu,bus=peg,id=gpu" ;;
        gfx-devmap) x="$x $(disk build/test/progs/progs.img) -fw_cfg name=opt/freetnu.cmdline,string=gfxtest" ;;
    esac
    QS_PORT=$2 QS_WAIT=${QS_WAIT:-120} python3 tools/qemu_script.py "$iso" "tests/qemu/$t.txt" --out "build/test/gfx-$1.log" --qemu-args "$x" > "build/test/gfx-$1.out" 2>&1
    r=$?; w="$(grep -aE 'KERNEL PANIC|lockup:|SELF-TEST FAILED' "build/test/gfx-$1.log" | head -3)$(grep -E 'TIMEOUT|: ERROR|not a valid device' "build/test/gfx-$1.out" | grep -v 0x123456000 | head -3)"
    if [ $r = 0 ] && [ -z "$w" ]; then echo "ok      $1"; else echo "FAILED  $1: $w"; echo "$1" >> "$T/bad"; fi
}
i=0
for n; do one "$n" $((P + i * 2)) & i=$((i + 1)); [ $((i % ${JOBS:-2})) = 0 ] && wait; done; wait
[ ! -e "$T/bad" ]
