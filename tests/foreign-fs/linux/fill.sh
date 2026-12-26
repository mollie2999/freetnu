# fill.sh DIR: files of every kind, always the same
cd $1 || exit 1
umask 022
rnd() { openssl_seed=$1; awk -v s=$1 -v n=$2 'BEGIN{srand(s); for(i=0;i<n;i+=8) printf "%08x", int(rand()*4294967295)}' | head -c $2; }
: > empty; printf x > one; rnd 1 4095 > f4095; rnd 2 4096 > f4096; rnd 3 4097 > f4097; rnd 4 100000 > f100k
head -c 6000000 /dev/urandom > random6M
i=0; while [ $i -lt 60000 ]; do echo "line $i of a text that can be compressed, line $i again and again"; i=$((i+1)); done > text4M
yes "the same words over and over" | head -c 3000000 > same3M
mkdir -p a/b/c/d/e/f; echo deep > a/b/c/d/e/f/deep
mkdir many; i=0; while [ $i -lt ${MANY:-3000} ]; do echo $i > "many/a file with a rather long name, so that many blocks are needed $i"; i=$((i+1)); done
dd if=/dev/zero of=holes bs=4096 count=1 2>/dev/null; echo start | dd of=holes conv=notrunc 2>/dev/null; echo middle | dd of=holes bs=1 seek=5000000 conv=notrunc 2>/dev/null; truncate -s 9000001 holes
# many extents: two files that grow in turn
i=0; while [ $i -lt 300 ]; do echo "one $i" | dd bs=5000 conv=sync 2>/dev/null >> frag1; echo "two $i" | dd bs=7000 conv=sync 2>/dev/null >> frag2; [ $((i % 3)) = 0 ] && sync -f frag1 2>/dev/null; i=$((i+1)); done
ln frag1 hard1; ln frag1 a/b/hard2; ln -s f4096 link; ln -s "$(yes long/ | head -n 200 | tr -d '\n')end" longlink; ln -s /etc/passwd abs
mkfifo pipe; mknod null c 1 3; mknod disk b 8 17
echo secret > mode600; chmod 600 mode600; echo s > suid; chmod 4755 suid; mkdir sticky; chmod 1777 sticky; echo own > owned; chown 1000:100 owned
echo ü > "Übergröße – naïve 日本"; echo dots > "...hidden .name"
echo attrs > xa; setfattr -n user.small -v hello xa; setfattr -n user.other -v "$(rnd 9 1000)" xa; 
mkdir xd; i=0; while [ $i -lt 40 ]; do setfattr -n user.attr$i -v "value $i $(rnd $i 200)" xd; i=$((i+1)); done; setfattr -n user.big -v "$(rnd 77 ${BIG:-3500})" xd
i=0; while [ $i -lt 200 ]; do echo gone > gone$i; i=$((i+1)); done; sync; rm gone*
touch -t 200102030405.06 old; echo x > new
