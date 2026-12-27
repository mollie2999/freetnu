#!/bin/sh
# Disks behind Intel's VMD (kernel/src/drivers/vmd.rs), and one of a RAID that Intel's firmware has made.
# QEMU has no VMD: a host bridge of its own (pxb-pcie, bus 224) stands for the hidden domain. Its bus is hidden
# from the kernel, and a device of QEMU's is dressed up as the VMD whose windows show it (opt/freetnu.pcimask).
# usage: tests/qemu/vmd/run.sh ISO
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; ISO="$1"
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
truncate -s 64M "$T/a.img" "$T/b.img" "$T/c.img"
printf 'behind a port' | dd of="$T/a.img" conv=notrunc 2>/dev/null; printf 'behind a switch' | dd of="$T/b.img" conv=notrunc 2>/dev/null
# (the last sector but one: Intel's signature, one disk, one volume)
printf 'Intel Raid ISM Cfg Sig. 1.3.00' | dd of="$T/c.img" conv=notrunc bs=1 seek=$((67108864 - 1024)) 2>/dev/null
printf '\002\001' | dd of="$T/c.img" conv=notrunc bs=1 seek=$((67108864 - 1024 + 56)) 2>/dev/null
cat > "$T/mask" <<M
00:10.0 0 9a0b8086
00:10.0 8 01040001
00:10.0 10 be000004
00:10.0 14 0
00:10.0 18 d2000000
00:10.0 1c 0
00:10.0 20 d4100004
00:10.0 24 0
00:10.0 40 1
00:10.0 44 200
00:10.0 34 0
e0:00.0 0 ffffffff
e0:01.0 0 ffffffff
e1:00.0 0 ffffffff
e2:00.0 0 ffffffff
e3:00.0 0 ffffffff
e4:00.0 0 ffffffff
M
D="-drive if=none,format=raw,snapshot=on"
python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/vmd/check.txt" --out "$T/log" --qemu-args "-smp 2 -cpu max -fw_cfg name=opt/freetnu.pcimask,file=$T/mask \
 -device pci-testdev,addr=10.0 -device pxb-pcie,id=v,bus_nr=224,bus=pcie.0 \
 -device pcie-root-port,id=v0,bus=v,addr=0.0,chassis=20,slot=20 -device pcie-root-port,id=v1,bus=v,addr=1.0,chassis=21,slot=21 \
 $D,id=a,file=$T/a.img -device nvme,bus=v0,drive=a,serial=PORT \
 -device x3130-upstream,id=up,bus=v1 -device xio3130-downstream,id=dn,bus=up,chassis=22,slot=22 $D,id=b,file=$T/b.img -device nvme,bus=dn,drive=b,serial=SWITCH \
 $D,id=c,file=$T/c.img -device ide-hd,bus=ide.1,drive=c" > /dev/null 2>&1 || { tail -c 3000 "$T/log"; echo FAIL; exit 1; }
grep -a "vmd\|nvme\|RAID" "$T/log" | head -20; echo ok
