#!/bin/sh
# run.sh DIR: the readers of Btrfs and XFS (kernel/src/fs) on the disks in DIR (linux/mk.sh)
cd "$(dirname "$0")"; cargo build --release --offline -q || exit 1; f=$PWD/target/release/fst; cd "$1"; bad=0
t() { echo "$1: $2"; k=$1; shift 2; o=$("$f" "$k" "$@" 2>&1); echo "$o" | tail -1; echo "$o" | grep -q "all the same" || bad=1; }
t btrfs "subvolumes, snapshots" d-b1.img; t btrfs "zstd, xxhash" d-b2.img; t btrfs "lzo, zlib, sha256, nodes of 4K" d-b3.img
t btrfs "raid0, raid1" d-b4a.img d-b4b.img; t btrfs "raid5, raid1c3" d-b5a.img d-b5b.img d-b5c.img; t btrfs "raid5 without one" d-b5c.img d-b5a.img
t xfs "version 5" d-x1.img; t xfs "version 4" d-x2.img; t xfs "blocks of 1K" d-x3.img
exit $bad
