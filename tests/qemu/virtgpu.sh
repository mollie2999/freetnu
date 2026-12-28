#!/bin/sh
# The driver for virtio-gpu, as programs and the person at the screen see it.
#   [QEMU=...] tests/qemu/virtgpu.sh [ISO] [CASE...]      (all cases: three minutes)
#   test   virtgpu-test.txt on every kind of the device
#   safe   gfx=safe: no picture is left out, the text comes back, the blue screen shows
#   crash  the driver fails as it starts: the simple one has the display, and keeps it
#   size   the window changes its size, and the screen with it
# With a QEMU that has tests/qemu/devices/dev-testvgpu.c also on the simulated host.
# Needs tests/progs/build.sh. Transcripts: build/test/virtgpu-*.log. A host that
# fails has virtgpu-faults.sh.
set -u
cd "$(dirname "$0")/../.."
iso="${1:-build/freetnu.iso}"
[ $# = 0 ] || shift
out=build/test
bad=0
mkdir -p $out
export QS_WAIT="${QS_WAIT:-100}"
sim=$("${QEMU:-qemu-system-x86_64}" -device help 2> /dev/null | grep -c '"virtio-gpu-test-pci"')
ok() { if [ "$1" = 0 ]; then echo "ok      $2"; else echo "FAILED  $2"; bad=1; fi; }
run() { # NAME SCRIPT CMDLINE QEMU-ARGS
    printf '%s' "$3" > "$out/virtgpu-$1.cmdline"
    [ -z "$3" ] || set -- "$1" "$2" "$3" "$4 -fw_cfg name=opt/freetnu.cmdline,file=$out/virtgpu-$1.cmdline"
    python3 tools/qemu_script.py "$iso" "tests/qemu/$2.txt" --out "$out/virtgpu-$1.log" --qemu-args "-smp 4 -cpu max -vga none -snapshot -drive file=$out/progs/progs.img,format=raw,if=ide,index=1 $4" > "$out/virtgpu-$1.out" 2>&1
}
for case in ${*:-test safe crash size}; do case $case in
test)
    for d in virtio-gpu-pci virtio-vga virtio-gpu-pci,vectors=0 virtio-gpu-test-pci,id=vg,gl=on,hostmem=64M; do
        case $d in *-test-*) [ "$sim" = 0 ] && { echo "skipped $d: not in this QEMU"; continue; } ;; esac
        n=$(echo "test-$d" | tr -c 'a-z0-9\n' -)
        run "$n" virtgpu-test "" "-device $d"; ok $? "$d"
        grep -q "vgpu: ERROR" "$out/virtgpu-$n.out"; [ $? = 1 ]; ok $? "  the host found nothing wrong"
    done ;;
safe)
    rm -f $out/vgpu-safe-1.ppm $out/vgpu-safe-2.ppm
    run safe virtgpu-safe gfx=safe "-msg timestamp=on -device virtio-gpu-pci"; ok $? "gfx=safe"
    python3 - "$out" << 'X'; ok $? "  every picture came to the host, and both screens are right"
import collections, datetime, re, sys
out = sys.argv[1]; bad = 0
made = int(re.search(rb"KMS-OK (\d+) pictures", open(out + "/virtgpu-safe.log", "rb").read())[1])
runs, last = [], 0        # pictures without a pause: how many, in how many seconds
for l in open(out + "/virtgpu-safe.out", errors="replace"):
    m = re.search(r"(\S+)Z virtio_gpu_cmd_res_flush ", l)
    if not m: continue
    t = datetime.datetime.fromisoformat(m[1]).timestamp()
    if t - last > 0.2: runs.append([0, t, t])
    runs[-1][0] += 1; runs[-1][2] = last = t
got = next((n for n, a, b in runs if b - a > 1.5), 0)
print(f"        {made} pictures were made, {got} came")
bad |= got < made
def colours(name):
    head = open(name, "rb").read().split(b"\n", 3); p = head[3]
    c = collections.Counter(p[i:i + 3] for i in range(0, len(p) // 3 * 3, 3 * 7)); n = sum(c.values())
    return c.most_common(1)[0][0].hex(), c.most_common(1)[0][1] / n, len(c)
for name, back in ("vgpu-safe-1.ppm", "000000"), ("vgpu-safe-2.ppm", "0000aa"):
    c, share, n = colours(out + "/" + name)
    print(f"        {name}: {share:.0%} is {c}, {n} colours")
    bad |= c != back or not 0.5 < share < 0.999
sys.exit(bad)
X
    ;;
crash)
    # (the simulated host never answers the driver's first picture: there is something for its watch to find)
    d=virtio-gpu-pci; [ "$sim" = 0 ] || d=virtio-gpu-test-pci,id=vg,start=lost
    run crash virtgpu-crash "kmodcrash=virtio_gpu virtio_gpu.wait=2" "-device $d"; ok $? "a driver that fails as it starts" ;;
size)
    : > $out/virtgpu-size.log
    ( i=0; while [ $i -lt 100 ] && ! grep -q "^screen: .*waiting" $out/virtgpu-size.log; do sleep 1; i=$((i + 1)); done
      python3 tests/qemu/vncsize.py $((5900 + ${VNC:-490})) 1440 900 ) > $out/virtgpu-size.size 2>&1 &
    run size virtgpu-size "" "-device virtio-vga -vnc 127.0.0.1:${VNC:-490}"; ok $? "the guest has the new size"
    wait $!; grep -q "^1440x900" $out/virtgpu-size.size; ok $? "and so has the viewer" ;;
*) echo "no case is called $case"; bad=1 ;;
esac; done
[ $bad = 0 ] && echo "virtgpu: all passed" || echo "virtgpu: some FAILED"
exit $bad
