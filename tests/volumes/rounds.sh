# rounds.sh DEVICE TYPE NAME SECONDS: mount, write files that grow at the same time (one with
# fsync, so that others are written back half done), delete, unmount, mount again, compare.
# Several at once on different disks, on FreeTNU:
#   mkfs.vfat -F 32 /dev/vda; mkfs.exfat /dev/vdb; mkfs.ext4 -q /dev/vdc
#   (sh rounds.sh /dev/vda vfat a 70 &); (sh rounds.sh /dev/vdc ext4 c 70 &); sh rounds.sh /dev/vdb exfat b 70
# then fsck.vfat -n, fsck.exfat -n and e2fsck -fn must find nothing.
# (exFAT gave 1 to 3 wrong files in 20 rounds before 0.5.18: a cluster was freed twice)
d=$1; t=$2; m=$3; T=$4; n=0; bad=0; e=$(( $(date +%s) + T )); mkdir -p /m/$m; rm -f /tmp/$m.*
while [ $(date +%s) -lt $e ]; do
mount -t $t $d /m/$m || exit 1
[ -f /m/$m/sum ] && { cd /m/$m; for x in f1 f2 log log2; do cmp $x /tmp/$m.$x || bad=$((bad+1)); done; cd /; }
cd /m/$m
dd if=/dev/urandom of=f1 bs=64k count=$((n % 40 + 8)) conv=fsync 2>/dev/null & dd if=/dev/urandom of=f2 bs=1M count=$((n % 9 + 1)) 2>/dev/null; wait
echo $n >> log; mkdir -p x/y$n; cp f2 x/y$n/g; dd if=log of=log2 conv=fsync 2>/dev/null; rm -r x/y$n; md5sum f1 f2 log log2 > sum; for x in f1 f2 log log2; do cp $x /tmp/$m.$x; done; cd /
umount /m/$m; n=$((n+1)); done; echo "RESULT $m $t: $n rounds, $bad wrong"
