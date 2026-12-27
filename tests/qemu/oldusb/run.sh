#!/bin/sh
# Keyboard, tablet, hub, disk, network adapter and sound on the USB controllers from before xHCI (kernel/src/drivers/oldusb.rs).
# usage: tests/qemu/oldusb/run.sh ISO [uhci|ohci|ehci|both ...]
#   both: an EHCI controller with its three UHCI companions: a slower device goes to them
set -eu
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; ISO="$1"; shift
[ $# -gt 0 ] || set -- uhci ohci ehci both
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
dd if=/dev/urandom of="$T/d.img" bs=1M count=32 2>/dev/null
want="$(dd if="$T/d.img" bs=1M count=16 2>/dev/null | md5 -q 2>/dev/null || dd if="$T/d.img" bs=1M count=16 2>/dev/null | md5sum | cut -c1-32)"
bad=0
for k in "$@"; do
  B="-drive if=none,id=d,format=raw,file=$T/d.img,snapshot=on -netdev user,id=n"
  case "$k" in
    uhci) A="-device piix3-usb-uhci,id=u -device usb-hub,bus=u.0,port=1 -device usb-kbd,bus=u.0,port=1.1 -device usb-storage,bus=u.0,port=1.2,drive=d,serial=OLD -device usb-net,bus=u.0,port=1.3,netdev=n -device usb-tablet,bus=u.0,port=2";;
    ohci) A="-device pci-ohci,id=u,num-ports=4 -device usb-hub,bus=u.0,port=1 -device usb-kbd,bus=u.0,port=1.1 -device usb-storage,bus=u.0,port=2,drive=d,serial=OLD -device usb-net,bus=u.0,port=3,netdev=n -device usb-tablet,bus=u.0,port=4";;
    ehci) A="-device usb-ehci,id=u -device usb-kbd,bus=u.0 -device usb-storage,bus=u.0,drive=d,serial=OLD -device usb-tablet,bus=u.0";;
    both) A="-device ich9-usb-ehci1,id=u,addr=1d.7,multifunction=on -device ich9-usb-uhci1,masterbus=u.0,firstport=0,addr=1d.0,multifunction=on -device ich9-usb-uhci2,masterbus=u.0,firstport=2,addr=1d.1 -device ich9-usb-uhci3,masterbus=u.0,firstport=4,addr=1d.2 \
 -device usb-storage,bus=u.0,port=1,drive=d,serial=OLD -device usb-kbd,bus=u.0,port=2,usb_version=1 -device usb-tablet,bus=u.0,port=3 -device usb-net,bus=u.0,port=4,netdev=n";;
  esac
  if python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/oldusb/check.txt" --out "$T/log" --qemu-args "-smp 2 -cpu max $B $A" > /dev/null 2>&1 && grep -aq "$want" "$T/log"; then echo "$k: ok"; else echo "$k: FAILED"; bad=1; fi
  case "$k" in uhci|ohci)
    # sound: isochronous transfers. Two seconds of a tone, without a hole.
    A="-device $([ $k = uhci ] && echo piix3-usb-uhci || echo pci-ohci),id=u -audiodev wav,id=w,path=$T/o.wav -device usb-audio,bus=u.0,audiodev=w"
    python3 "$ROOT/tools/qemu_script.py" "$ISO" "$ROOT/tests/qemu/oldusb/sound.txt" --out "$T/log2" --qemu-args "-smp 2 -cpu max $A" > /dev/null 2>&1 || true
    if python3 - "$T/o.wav" <<'P'
import struct, sys
b = open(sys.argv[1], "rb").read(); rate = struct.unpack("<I", b[24:28])[0]; b = b[44:]; n = len(b) // 4
l = struct.unpack("<%dh" % (2 * n), b[:4 * n])[::2]; on = [i for i, x in enumerate(l) if x]
s = l[on[0]:on[-1] + 1] if on else []
hole = run = 0
for x in s: run = 0 if x else run + 1; hole = max(hole, run)
sys.exit(not (len(s) / rate > 1.9 and hole < 20))
P
    then echo "$k, sound: ok"; else echo "$k, sound: FAILED"; bad=1; fi;; esac
  [ -z "${KEEP:-}" ] || cp "$T/log" "$KEEP/oldusb-$k.log"
done
exit $bad
