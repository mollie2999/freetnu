#!/bin/bash
# mk.sh DIR: reference disks made by a real Linux in QEMU, in DIR. DIR/k is an unpacked
# linux-virt package of Alpine, DIR/tree a root with busybox.static, btrfs-progs,
# xfsprogs(-extra) and attr (get.py fetches them). Every disk gets a list of all that
# is on it, MANIFEST; `cargo run --release -- TYPE DIR/d-NAME.img...` compares.
set -e
H=$(cd "$(dirname "$0")" && pwd); cd "$1"
python3 "$H/mkinit.py" tree k i.gz init="$H/init" job.sh="$H/job.sh" fill.sh="$H/fill.sh" list.sh="$H/list.sh"
A=(); n=0
for d in b1 b2 b3 b4a b4b b5a b5b b5c x1 x2 x3; do
  rm -f d-$d.img; truncate -s 512m d-$d.img
  A+=(-drive "file=d-$d.img,format=raw,if=none,id=x$n,cache=unsafe" -device "virtio-blk-pci,drive=x$n"); n=$((n+1))
done
qemu-system-x86_64 -machine q35 -cpu max -smp 4 -m 2G -nographic -no-reboot -kernel k/boot/vmlinuz-virt -initrd i.gz -append "console=ttyS0 quiet panic=1" "${A[@]}" < /dev/null > linux.log
grep entries linux.log
