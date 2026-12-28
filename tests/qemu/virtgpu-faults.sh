#!/bin/sh
# The driver for virtio-gpu and a host that answers late, wrong, twice or not at
# all (tests/qemu/devices/dev-testvgpu.c says how). While a program shows
# pictures the device breaks: they go on, after a restart of the device if need
# be, and the machine lives. Then the same from the start of the machine on.
# And two that take their time: work that is longer than the patience with a silent
# host disturbs nobody, and a display that was given up keeps nobody's memory.
#   QEMU=... tests/qemu/virtgpu-faults.sh [ISO]     (about ten minutes)
# Needs tests/progs/build.sh. Transcripts: build/test/virtgpu-*.log
set -u
cd "$(dirname "$0")/../.."
iso="${1:-build/freetnu.iso}"
out=build/test
bad=0
login='WAIT login:
SEND root\\n
WAIT assword
SEND freetnu\\n
WAIT #
SEND mkdir -p /mnt/p; mount /dev/sda /mnt/p; echo REA"DY"\\n
WAIT READY
'
run() { # NAME DEVICE-OPTIONS
    python3 tools/qemu_script.py "$iso" "$out/virtgpu-$1.txt" --out "$out/virtgpu-$1.log" --qemu-args "-smp 4 -cpu max ${QEMU_MORE:-} -vga none -device virtio-gpu-test-pci,id=vg,gl=on,hostmem=64M$2 -snapshot -drive file=build/test/progs/progs.img,format=raw,if=ide,index=1 -fw_cfg name=opt/freetnu.cmdline,string=virtio_gpu.wait=3" > "$out/virtgpu-$1.out" 2>&1
}
ok() { if [ "$1" = 0 ]; then echo "ok      $2"; else echo "FAILED  $2"; bad=1; fi; }

# (after five restarts in ten minutes the display is given up: not more in one machine)
n=0
for list in "silent noirq late error" "nomem type short long" "id twice index broken" "fence display edid storm lost silent!"; do
    n=$((n + 1))
    printf "$login" > $out/virtgpu-run$n.txt
    for f in $list; do cat >> $out/virtgpu-run$n.txt <<X
SEND echo; echo "=== $f"; (/mnt/p/virgltest hold 10; echo HE"LD-$f") &\\n
WAIT holding
SLEEP 1
MON qom-set /machine/peripheral/vg/virtio-backend fault $f
WAIT HELD-$f
MON qom-set /machine/peripheral/vg/virtio-backend fault none
SLEEP 1
X
    done
    [ $n = 4 ] || printf 'SEND echo; echo "=== after"; /mnt/p/virgltest; echo HE"LD-after"\\n\nWAIT HELD-after\n' >> $out/virtgpu-run$n.txt
    printf 'SEND echo; echo ALI"VE"\\n\nWAIT ALIVE\nSEND poweroff\\n\nSLEEP 4\n' >> $out/virtgpu-run$n.txt
    run run$n ""
    ok $? "machine $n lives"
    for f in $list; do
        part="$(sed -n "/^=== $f/,/HELD-$f/p" $out/virtgpu-run$n.log | tr -d '\r')"
        case $f in
            # (its context cannot come back)
            'silent!') echo "$part" | grep -q "^held: [1-9].*context was lost" ;;
            *) echo "$part" | grep -q "virgltest: all .* passed" ;;
        esac
        ok $? "while a picture is shown: $f"
    done
    [ $n = 4 ] || { sed -n '/^=== after/,$p' $out/virtgpu-run$n.log | grep -q "virgltest: all .* passed"; ok $? "after them everything works"; }
done
for f in slow:long 'silent!:dead'; do
    c=${f#*:}; f=${f%:*}
    { printf "$login"; cat <<X
SEND (/mnt/p/virgltest $c; dmesg | grep "is started again" | tail -1; echo HE"LD") &\\n
WAIT holding
SLEEP 1
MON qom-set /machine/peripheral/vg/virtio-backend fault $f
WAIT HELD
SEND poweroff\\n
SLEEP 4
X
    } > $out/virtgpu-$c.txt
    run $c ""
    ok $? "the machine lives: $c"
    grep -q "virgltest: all .* passed" $out/virtgpu-$c.log; ok $? "  what programs see of it"
    [ $c = dead ] || { grep -q "the device is started again" $out/virtgpu-$c.log; [ $? = 1 ]; ok $? "  the host is not taken for dead"; }
done
for f in silent display edid capset config storm; do
    { printf "$login"; cat <<X
SEND echo; echo "=== gpu"; cat /proc/driver/gpu; ls /dev/dri; echo "=== test"; /mnt/p/virgltest; echo TES"TED"\\n
WAIT TESTED
SEND poweroff\\n
SLEEP 4
X
    } > $out/virtgpu-start-$f.txt
    run "start-$f" ",start=$f"
    ok $? "broken from the start, the machine lives: $f"
    log=$out/virtgpu-start-$f.log
    case $f in
        silent) grep -q "driver=virtio_gpu" $log; [ $? = 1 ]; ok $? "  there is no driver" ;;
        capset | config) grep -q "render=none" $log && ! grep -q renderD128 $log; ok $? "  there is no 3D"; grep -q "virgltest: all .* passed" $log; ok $? "  and the rest works" ;;
        *) grep -q "virgltest: all .* passed" $log; ok $? "  it works" ;;
    esac
done
[ $bad = 0 ] && echo "virtgpu-faults: all passed" || echo "virtgpu-faults: some FAILED"
exit $bad
