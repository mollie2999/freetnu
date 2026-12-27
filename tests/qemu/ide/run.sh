#!/bin/sh
# Disks behind an IDE controller (kernel/src/drivers/block/ide.rs): two on one channel, one on the other, by DMA and without.
# usage: tests/qemu/ide/run.sh ISO
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; ISO="$1"
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
sum() { md5 -q 2>/dev/null || md5sum | cut -c1-32; }
A=""; W=""
for i in 0 1 2; do
  dd if=/dev/urandom of="$T/$i.img" bs=1M count=48 2>/dev/null; W="$W $(dd if="$T/$i.img" bs=1M count=32 2>/dev/null | sum)"
  A="$A -drive if=none,id=d$i,format=raw,file=$T/$i.img,snapshot=on -device ide-hd,bus=i.$((i / 2)),unit=$((i % 2)),drive=d$i,serial=IDE$i"
done
bad=0
for o in dma idepio; do
  python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/ide/check.txt" --out "$T/log" --qemu-args "-smp 2 -cpu max -device piix3-ide,id=i $A -fw_cfg name=opt/freetnu.cmdline,string=$o" > /dev/null 2>&1 || true
  n=0; for w in $W; do ! grep -aq "$w" "$T/log" || n=$((n + 1)); done
  if [ $n = 3 ] && [ "$(grep -ac '^good /dev/sd' "$T/log")" = 3 ]; then echo "ide $o: ok"; else echo "ide $o: FAILED"; bad=1; fi
  [ -z "${KEEP:-}" ] || cp "$T/log" "$KEEP/ide-$o.log"
done
exit $bad
