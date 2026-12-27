#!/bin/sh
# A PC as Intel's Core Ultra 200 (chipset behind a second host bridge, bus 0x80)
# whose firmware leaves VT-d on: keyboard, mouse and network have to work.
# usage: tests/qemu/vtd/run.sh ISO [IR|CLR]     (needs zig, qemu with edk2)
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
ISO="$1"; KIND="${2:-PLAIN}"
FW="${OVMF:-/opt/homebrew/share/qemu/edk2-x86_64-code.fd}"
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
mkdir -p "$T/esp/EFI/BOOT"; echo mine > "$T/esp/mine"
zig cc "-D$KIND" -target x86_64-uefi -ffreestanding -fno-stack-protector -O1 -nostdlib -Wno-empty-body \
    -Wl,--subsystem,efi_application "$ROOT/tests/qemu/vtd/firmware.c" -o "$T/esp/EFI/BOOT/BOOTX64.EFI"
USB="-device pcie-root-port,id=ra,bus=pch,addr=0x14,chassis=1 -device qemu-xhci,id=xh,bus=ra"
[ "$KIND" != CLR ] || USB="-device qemu-xhci,id=xh,bus=pcie.0,addr=0x14"
python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/vtd/check.txt" --out "$T/log" --qemu-args "-device intel-iommu,intremap=on -nic none -smp 4 -cpu max -drive if=pflash,format=raw,readonly=on,file=$FW -drive if=none,id=esp,format=raw,file=fat:rw:$T/esp -device nvme,drive=esp,serial=esp,bootindex=0 -device pxb-pcie,id=pch,bus_nr=128,bus=pcie.0 $USB -device usb-kbd,bus=xh.0 -device usb-mouse,bus=xh.0 -device pcie-root-port,id=rp,bus=pch,addr=0x1c,chassis=2 -netdev user,id=n -device e1000e,bus=rp,netdev=n"
grep -a "vt-d: .*left on" "$T/log" >/dev/null || { echo "FAIL: the firmware did not leave VT-d on"; exit 1; }
[ "$(grep -a -c "keyboard or pointer" "$T/log")" -ge 2 ] || { echo "FAIL: no keyboard or mouse"; exit 1; }
grep -a "inet 10.0.2" "$T/log" >/dev/null || { echo "FAIL: no address from the network"; exit 1; }
echo "ok ($KIND)"
