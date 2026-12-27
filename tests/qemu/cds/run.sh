#!/bin/sh
# CD and DVD drives (kernel/src/drivers/block/cd.rs) behind every controller QEMU has for them: a disc with ISO 9660
# is read and given back, another one with UDF is put in and read, and taken out while it is mounted.
# usage: tests/qemu/cds/run.sh ISO [sata|ide|idepio|usb|virtio...]     (KEEP=DIR keeps the logs; UDF needs macOS's hdiutil)
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; ISO="$1"; shift
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
sum() { md5 -q 2>/dev/null || md5sum | cut -c1-32; }
for i in 1 2; do mkdir -p "$T/$i/dir"; dd if=/dev/urandom of="$T/$i/big.bin" bs=1M count=20 2>/dev/null; echo hello > "$T/$i/dir/A long name with blanks.txt"; sum < "$T/$i/big.bin" > "$T/$i.sum"; done
xorriso -as mkisofs -quiet -R -J -V FIRST -o "$T/1.iso" "$T/1" 2>/dev/null
if command -v hdiutil >/dev/null; then hdiutil makehybrid -quiet -udf -udf-volume-name SECOND -o "$T/2.iso" "$T/2"; else xorriso -as mkisofs -quiet -J -V SECOND -o "$T/2.iso" "$T/2" 2>/dev/null; fi
bad=0
for t in ${*:-sata ide idepio usb virtio}; do
  a="-drive if=none,id=disc,media=cdrom,format=raw,readonly=on,file=$T/1.iso"; o=quiet=0
  case $t in
    sata) a="$a -device ide-cd,bus=ide.1,drive=disc,id=tray";;
    ide|idepio) a="$a -device piix3-ide,id=i -device ide-cd,bus=i.0,drive=disc,id=tray"; o=$t;;
    usb) a="$a -device qemu-xhci -device usb-bot,id=b -device scsi-cd,bus=b.0,drive=disc,id=tray";;
    virtio) a="$a -device virtio-scsi-pci,id=v -device scsi-cd,bus=v.0,drive=disc,id=tray";;
  esac
  sed -e "s|@SECOND@|change disc $T/2.iso raw|" -e "s|@FORCE@|eject -f disc|" "$ROOT/tests/qemu/cds/check.txt" > "$T/script"
  python3 "$ROOT/tools/qemu_script.py" "$ISO" "$T/script" --out "$T/log" --qemu-args "-smp 2 -cpu max $a -fw_cfg name=opt/freetnu.cmdline,string=$o" > /dev/null 2>&1 || true
  if grep -aq "sum $(cat "$T/1.sum")" "$T/log" && grep -aq "sum $(cat "$T/2.sum")" "$T/log" && grep -aq "^eject 0" "$T/log" && grep -aq "detached (device removed)" "$T/log"; then echo "$t: ok"; else echo "$t: FAILED"; bad=1; fi
  [ -z "${KEEP:-}" ] || cp "$T/log" "$KEEP/cd-$t.log"
done
exit $bad
