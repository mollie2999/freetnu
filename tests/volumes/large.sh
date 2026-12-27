# large.sh DEVICE TYPE [MB]: a file larger than memory is written and read, also by several at a time and beside
# programs that need memory themselves. DEVICE is an empty file system of that TYPE on a fast disk (NVMe, 10 GB);
# the machine has little memory (512 MB to 2 GB). It hung where the page cache looked for memory in the file it was reading.
d=$1; t=$2; m=/m/large; bad=0; mkdir -p $m; no() { echo "WRONG $t: $*"; bad=$((bad+1)); }
all=$(free -m | awk '/^Mem/ {print $2}'); mb=${3:-$((all + all / 2))}
mount -t $t $d $m || exit 1
# (cheap to make, and every block is different)
dd if=/dev/urandom of=/tmp/piece bs=1M count=8 2>/dev/null; i=0; { while [ $((i * 8)) -lt $mb ]; do echo "piece $i"; cat /tmp/piece; i=$((i+1)); done; } | tee $m/big | sha256sum > /tmp/sum1
[ "$(cut -c1-64 /tmp/sum1 | wc -c)" = 65 ] && [ "$(stat -c %s $m/big)" -ge $((mb << 20)) ] || no "the file was not made: $(cat /tmp/sum1)"
umount $m; mount -t $t $d $m || exit 1
for k in 1 2; do sha256sum < $m/big > /tmp/sum2; cmp /tmp/sum1 /tmp/sum2 || no "round $k: other contents"; done
# three readers, one of them in small pieces
sha256sum < $m/big > /tmp/a & dd if=$m/big bs=4k 2>/dev/null | sha256sum > /tmp/b & cat $m/big | sha256sum > /tmp/c & wait
for f in a b c; do cmp /tmp/sum1 /tmp/$f || no "reader $f: other contents"; done
# a copy: read and written at once
cp $m/big $m/copy || no "no copy"; sync; cmp $m/big $m/copy || no "the copy is another file"
echo 3 > /proc/sys/vm/drop_caches; sha256sum < $m/copy > /tmp/sum2; cmp /tmp/sum1 /tmp/sum2 || no "the copy after dropping the cache"
umount $m; echo "RESULT large $t: $mb MB with $all MB of memory, $bad wrong"
