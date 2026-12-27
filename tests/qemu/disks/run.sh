#!/bin/sh
# Disks behind every controller QEMU has besides AHCI, NVMe and virtio: IDE (kernel/src/drivers/block/ide.rs, by DMA and
# word by word), and RAID, SAS, SCSI and UFS (block/scsi.rs on OpenBSD's drivers). Three disks (UFS: one) are read, and
# written and read again.
# usage: tests/qemu/disks/run.sh ISO [NAME...]     (KEEP=DIR keeps the logs)
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; ISO="$1"; shift
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
sum() { md5 -q 2>/dev/null || md5sum | cut -c1-32; }
for i in 0 1 2; do dd if=/dev/urandom of="$T/$i.img" bs=1M count=48 2>/dev/null; dd if="$T/$i.img" bs=1M count=32 2>/dev/null | sum > "$T/$i.sum"; done
bad=0
for t in ${*:-dma idepio megasas megasas-gen2 mptsas1068 pvscsi lsi53c895a ufs}; do
  n=3; o=$t
  case $t in
    dma|idepio) c=piix3-ide;;
    ufs) c=ufs; n=1;;
    *) c=$t;;
  esac
  a="-device $c,id=i"; [ $t != ufs ] || a="$a,serial=ufs0,nutrs=8"
  i=0; while [ $i -lt $n ]; do
    a="$a -drive if=none,id=d$i,format=raw,file=$T/$i.img,snapshot=on"
    case $t in
      dma|idepio) a="$a -device ide-hd,bus=i.$((i / 2)),unit=$((i % 2)),drive=d$i";;
      ufs) a="$a -device ufs-lu,drive=d$i,lun=$i";;
      *) a="$a -device scsi-hd,bus=i.0,scsi-id=$i,drive=d$i,serial=DISK$i";;
    esac
    i=$((i + 1)); done
  python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/disks/check.txt" --out "$T/log" --qemu-args "-smp 2 -cpu max $a -fw_cfg name=opt/freetnu.cmdline,string=$o" > /dev/null 2>&1 || true
  ok=0; i=0; while [ $i -lt $n ]; do ! grep -aq "$(cat "$T/$i.sum")" "$T/log" || ok=$((ok + 1)); i=$((i + 1)); done
  if [ $ok = $n ] && [ "$(grep -ac '^good /dev/sd' "$T/log")" = $n ]; then echo "$t: ok"; else echo "$t: FAILED"; bad=1; fi
  [ -z "${KEEP:-}" ] || cp "$T/log" "$KEEP/disks-$t.log"
done
exit $bad
