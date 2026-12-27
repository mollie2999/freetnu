# full.sh DEVICE TYPE: a disk that becomes full says so to the program that writes, and what it
# took is there after an unmount. DEVICE is a small empty file system (8 to 64 MB) of that TYPE.
d=$1; t=$2; m=/m/full; bad=0; mkdir -p $m; no() { echo "WRONG $t: $*"; bad=$((bad+1)); }
again() { umount $m; mount -t $t $d $m || exit 1; }
size() { stat -c %s $1; }
mount -t $t $d $m || exit 1; cd /tmp; free=$(df -k $m | tail -1 | awk '{print $4}')
# one file that is too large: as much as fits, and an error
dd if=/dev/urandom of=/tmp/src bs=1024 count=$((free + 500)) 2>/dev/null
cp /tmp/src $m/big 2>/tmp/err && no "a file larger than the disk was taken"; grep -qi 'no space' /tmp/err || no "message: $(cat /tmp/err)"
n=$(size $m/big); [ $((n / 1024)) -gt $((free * 9 / 10 - 200)) ] || no "only $n bytes of $free KB"
again; [ "$(size $m/big)" = "$n" ] || no "$(size $m/big) bytes after the mount, $n before"
head -c $n /tmp/src | cmp - $m/big || no "the contents changed"
# what is deleted or cut can be used at once, also with nothing written in between
rm $m/big; dd if=/tmp/src of=$m/a bs=1024 count=$((free * 6 / 10)) 2>/dev/null || no "no room after rm"
for i in 1 2 3; do dd if=/tmp/src of=$m/a bs=1024 count=$((free * 6 / 10)) 2>/dev/null || no "no room for the same file again ($i)"; done
dd if=/tmp/src of=$m/b bs=1024 count=$((free * 6 / 10)) 2>/dev/null && no "two of them have no room"
rm $m/b; again; head -c $((free * 6 / 10 * 1024)) /tmp/src | cmp - $m/a || no "a is wrong"
# small files until it is full
rm $m/a; mkdir $m/s; n=0; while [ $n -lt 9000 ] && head -c 9000 /tmp/src 2>/dev/null > $m/s/$n; do n=$((n+1)); done 2>/dev/null
[ $n -gt 100 ] || no "only $n small files"; sync; again; k=0; head -c 9000 /tmp/src > /tmp/nine
while [ $k -lt $n ]; do cmp -s /tmp/nine $m/s/$k || { no "small file $k of $n"; break; }; k=$((k+1)); done
rm -r $m/s; : > $m/z || no "no file after rm -r"
# (4 GiB is more than FAT has room for in the size of a file: the volume must live on)
[ $t = vfat ] && { dd if=/dev/zero of=$m/z bs=1 count=1 seek=4294967296 2>/dev/null && no "4 GiB on FAT"; echo x > $m/after; again; [ "$(cat $m/after)" = x ] || no "nothing is written after that"; }
umount $m; echo "RESULT full $t: $n small files, $bad wrong"
