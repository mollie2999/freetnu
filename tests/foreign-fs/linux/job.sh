modprobe() { :; }
m() { n=$1 d=$2 o=$3; mkdir -p /mnt/$n; mount -t $4 -o "$o" $d /mnt/$n || { echo "MOUNT $n FAILED"; dmesg | tail -3; return 1; }; }
done_() { sh /list.sh /mnt/$1 > /tmp/man; cp /tmp/man /mnt/$1/MANIFEST; sync; umount /mnt/$1; echo "$1: $(wc -l < /tmp/man) entries $(md5sum < /tmp/man | cut -c1-12)"; }
xfsx() { # reflink copies and preallocated room
  cd /mnt/$1; xfs_io -f -c "falloc 0 1m" -c "pwrite -q 8192 100" prealloc; xfs_io -f -c "reflink text4M" reflinked 2>/dev/null; xfs_io -c "pwrite -q -S 0x41 1000000 5000" reflinked 2>/dev/null; cd /; }
ls /dev/vd*
( mkfs.btrfs -q -f -L plain /dev/vda && m b1 /dev/vda rw btrfs && sh /fill.sh /mnt/b1 && xfsx b1 && cd /mnt/b1 && btrfs -q subvolume create sub && cp -r a sub/ && btrfs -q subvolume snapshot sub snap && echo changed > snap/a/new && cd / && done_ b1 )
( mkfs.btrfs -q -f --csum xxhash /dev/vdb && m b2 /dev/vdb compress-force=zstd btrfs && sh /fill.sh /mnt/b2 && xfsx b2 && done_ b2 )
( mkfs.btrfs -q -f -n 4096 --csum sha256 /dev/vdc && m b3 /dev/vdc compress-force=lzo btrfs && MANY=400 sh /fill.sh /mnt/b3 && mount -o remount,compress-force=zlib /mnt/b3 && mkdir /mnt/b3/z && cp /mnt/b3/text4M /mnt/b3/random6M /mnt/b3/one /mnt/b3/f4095 /mnt/b3/z/ && done_ b3 )
( mkfs.btrfs -q -f -d raid0 -m raid1 /dev/vdd /dev/vde && btrfs device scan >/dev/null; m b4 /dev/vdd rw btrfs && MANY=300 sh /fill.sh /mnt/b4 && done_ b4 )
( mkfs.btrfs -q -f -d raid5 -m raid1c3 /dev/vdf /dev/vdg /dev/vdh 2>/dev/null && btrfs device scan >/dev/null; m b5 /dev/vdf rw btrfs && MANY=300 sh /fill.sh /mnt/b5 && done_ b5 )
( mkfs.xfs -q -f -L plain /dev/vdi && m x1 /dev/vdi rw xfs && MANY=12000 BIG=60000 sh /fill.sh /mnt/x1 && xfsx x1 && done_ x1 )
( mkfs.xfs -q -f -m crc=0 /dev/vdj && m x2 /dev/vdj rw xfs && sh /fill.sh /mnt/x2 && done_ x2 )
( mkfs.xfs -q -f -b size=1024 -n size=8192 -i size=512,nrext64=0 -m bigtime=0,inobtcount=0 /dev/vdk && m x3 /dev/vdk rw xfs && BIG=60000 sh /fill.sh /mnt/x3 && xfsx x3 && done_ x3 )
