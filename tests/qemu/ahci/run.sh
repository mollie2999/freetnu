#!/bin/sh
# SATA disks and a CD drive on AHCI controllers as those of 2005 to 2010 (kernel/src/drivers/block/ahci.rs): read, written,
# and read again after suspend to RAM. Needs a QEMU with tests/qemu/devices/ahci-old.patch, which says what each word means.
# usage: QEMU=... tests/qemu/ahci/run.sh ISO [WORD[,WORD...] ...]     (KEEP=DIR keeps the logs)
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; ISO="$1"; shift
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
sum() { md5 -q 2>/dev/null || md5sum | cut -c1-32; }
for i in 0 1 2; do dd if=/dev/urandom of="$T/$i.img" bs=1M count=48 2>/dev/null; dd if="$T/$i.img" bs=1M count=32 2>/dev/null | sum > "$T/$i.sum"; done
dd if=/dev/urandom of="$T/cd.img" bs=1M count=8 2>/dev/null; sum < "$T/cd.img" > "$T/cd.sum"
# (SeaBIOS leaves it alone because of its class; the kernel sees AHCI)
D="-drive if=none,format=raw,snapshot=on"
bad=0
# (a disk with the description of a RAID, as AMD's older chipsets write it)
python3 - "$T/2.img" "$T/raid.img" <<'E'
import sys
b = bytearray(open(sys.argv[1], "rb").read()); b[-63 * 512:-63 * 512 + 24] = b"Promise Technology, Inc."; open(sys.argv[2], "wb").write(b)
E
for t in ${*:-none 32 sss pi0 mute ae slow shaky 32,sss,pi0,mute,ae,slow raid amdraid}; do
  echo "00:10.0 8 01060102" > "$T/mask"; third=2.img; can=3
  # (in RAID mode: one of three disks belongs to a RAID; and AMD's newer chipsets, whose RAIDs nobody can recognise)
  case $t in raid) printf '00:10.0 0 43921002\n00:10.0 8 01040002\n' > "$T/mask"; third=raid.img; can=2;; amdraid) printf '00:10.0 0 79051022\n00:10.0 8 01040002\n' > "$T/mask"; can=0;; esac
  AHCI_OLD=$t python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/ahci/check.txt" --out "$T/log" --qemu-args "-smp 2 -cpu max -m 6G -fw_cfg name=opt/freetnu.pcimask,file=$T/mask \
 -device ahci,id=old,addr=10.0 $D,id=a,file=$T/0.img -device ide-hd,bus=old.0,drive=a $D,id=b,file=$T/1.img -device ide-hd,bus=old.1,drive=b \
 $D,id=c,file=$T/$third -device ide-hd,bus=old.4,drive=c $D,id=d,media=cdrom,file=$T/cd.img -device ide-cd,bus=old.5,drive=d" > "$T/out" 2>&1 || true
  ok=0; for i in 0 1 2; do [ "$(grep -ac "$(cat "$T/$i.sum")" "$T/log")" -lt 2 ] || ok=$((ok + 1)); done
  if [ $ok = 3 ] && [ "$(grep -ac '^good /dev/sd' "$T/log")" = $can ] && grep -aq "$(cat "$T/cd.sum")" "$T/log" && ! grep -aq "ahci: ERROR" "$T/out"; then echo "$t: ok"; else echo "$t: FAILED ($ok disks)"; grep -a "ahci: ERROR" "$T/out" | sort | uniq -c | head -5; bad=1; fi
  [ -z "${KEEP:-}" ] || cp "$T/log" "$KEEP/ahci-$t.log"
done
exit $bad
