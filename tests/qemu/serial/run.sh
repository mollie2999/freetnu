#!/bin/sh
# A USB serial adapter (QEMU's, an FTDI): tests/progs/serial.c talks through it to an echo, then it is pulled out.
#   usage: tests/qemu/serial/run.sh ISO      (build/test/progs/progs.img has to be there: tests/progs/build.sh)
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"; ROOT="$(cd "$HERE/../../.." && pwd)"
D="${KEEP:-$(mktemp -d)}"; mkdir -p "$D"; rm -f "$D/echo"
# (reading and sending apart: QEMU stands still while nobody takes what it writes)
python3 -I -c '
import queue, socket, sys, threading, time
for _ in range(600):
    try: s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); break
    except OSError: time.sleep(0.1)
q = queue.Queue()
def back():
    while True: s.sendall(q.get())
threading.Thread(target=back, daemon=True).start()
while True:
    d = s.recv(65536)
    if not d: break
    q.put(d)
' "$D/echo" &
E=$!
trap 'kill $E 2>/dev/null || true' EXIT
QS_PORT="${QS_PORT:-4900}" python3 "$ROOT/tools/qemu_script.py" "$1" "$HERE/check.txt" --out "$D/log" --qemu-args "-smp 2 -cpu max -device qemu-xhci -chardev socket,id=e,path=$D/echo,server=on,wait=off -device usb-serial,chardev=e,id=ser -drive file=$ROOT/build/test/progs/progs.img,format=raw,if=ide,index=1" >"$D/out" 2>&1 || { tail -5 "$D/out"; exit 1; }
grep -a "^FAILED\|^serial:\|^poll\|^node\|there and back\|^wires\|idVendor:\|usb 1-\|ttyUSB0$" "$D/log" | tr -d '\r'
grep -aq "^serial: all ok" "$D/log" && grep -aq "^node gone" "$D/log"
