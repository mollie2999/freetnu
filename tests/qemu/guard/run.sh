#!/bin/sh
# A driver that fails (fail=NAME: it panics, fault=NAME: it reads from nowhere, deep=NAME: it runs out of stack) is left
# out and the computer starts all the same (kernel/src/guard.rs).
# usage: tests/qemu/guard/run.sh ISO [fail=NAME|fault=NAME|deep=NAME ...]
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
ISO="$1"; shift
[ $# -gt 0 ] || set -- fail=ACPI fault=ACPI fail=VT-d fail=PS/2-keyboard fail=USB fail=USB-controller fault=USB-device fail=graphics fail=power fault=sound fail=SMBIOS \
    fail=network-cards fault=pci0 fail=em0 fail=drivers fail=disks fault=SATA fail=NVMe fail=partitions fail=virtio fail=timeout fail=xhci fail=systq fail=kworker fail=packets fault=clock deep=kworker deep=bsd
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
truncate -s 64M "$T/a.img" "$T/b.img"
BAD=0
for W in "$@"; do
    if python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/guard/check.txt" --out "$T/log" --qemu-args "-fw_cfg name=opt/freetnu.cmdline,string=$W -smp 2 -cpu max -nic none -netdev user,id=n -device e1000e,netdev=n -device qemu-xhci,id=xh -device usb-kbd,bus=xh.0 -device intel-hda -device hda-duplex -device ahci,id=ah -drive if=none,id=a,format=raw,file=$T/a.img -device ide-hd,drive=a,bus=ah.0 -drive if=none,id=b,format=raw,file=$T/b.img -device nvme,drive=b,serial=b" >/dev/null 2>&1 \
        && grep -a "going on without it" "$T/log" >/dev/null && grep -a "guard: sh failed.*sysrq triggered failure" "$T/log" >/dev/null; then echo "ok    $W: $(grep -a -m1 "going on without it" "$T/log" | cut -c1-150)"
    else echo "FAIL  $W"; tail -c 1500 "$T/log"; BAD=1; fi
done
exit $BAD
