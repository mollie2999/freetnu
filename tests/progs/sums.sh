# sums.sh: checksums, od and split against known answers, whatever the size; no more than a piece in memory
bad=0; is() { [ "$2" = "$3" ] || { echo "WRONG $1: $2, not $3"; bad=$((bad+1)); }; }
cd /tmp; one() { "$@" | cut -d' ' -f1; }
is sha256 "$(printf abc | one sha256sum)" ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
is sha1 "$(printf abc | one sha1sum)" a9993e364706816aba3e25717850c26c9cd0d89d
is md5 "$(printf abc | one md5sum)" 900150983cd24fb0d6963f7d28e17f72
is sha512 "$(printf abc | one sha512sum | cut -c1-16)" ddaf35a193617aba
is empty "$(printf '' | one md5sum)" d41d8cd98f00b204e9800998ecf8427e
is cksum "$(printf 123456789 | cksum)" "930766865 9"
# a million times "a" (FIPS 180), in pieces that end anywhere
m=$(head -c 1000000 /dev/zero | tr '\0' a > ma; one sha1sum ma); is million "$m" 34aa973cd4c4daa4f61eeb2bdbad27316534016f
is million256 "$(one sha256sum ma)" cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0
is million5 "$(cat ma | one md5sum)" 7707d6ae4e027c70eea2a935c2296f21
is crc "$(cksum < ma)" "$(cat ma | cksum)"
# lengths around the edges of a block and of a piece: the same from a file and through a pipe
for n in 0 1 55 56 63 64 65 127 128 131071 131072 131073 262144 300001; do head -c $n ma > e; for h in md5sum sha1sum sha256sum sha512sum; do is "$h $n" "$(one $h e)" "$( (head -c $((n / 3)) e; tail -c +$((n / 3 + 1)) e) | one $h)"; done; done
sha256sum ma e > list; sha256sum -c list > out || is check failed OK; is check "$(tr '\n' ' ' < out)" "ma: OK e: OK "
echo x >> e; sha256sum -c list > /dev/null 2>&1 && is check OK failed
is od "$(od -An -tx1 -N4 /dev/zero)" " 00 00 00 00"; is odlen "$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n' | wc -c | tr -d ' ')" 32
is odskip "$(printf 0123456789 | od -An -c -j3 -N2 | tr -d ' ')" 34
rm -f pc*; split -b 300000 ma pc; is split "$(ls pc* | tr '\n' ' ')" "pcaa pcab pcac pcad "; cat pc* | cmp - ma || is split other same
rm -f pc*; seq 1 50000 > ln; split -l 20000 ln pc; is lines "$(wc -l < pcaa | tr -d ' ') $(wc -l < pcac | tr -d ' ')" "20000 10000"; cat pc* | cmp - ln || is splitlines other same
rm -f pc* ma e ln list out; echo "RESULT sums: $bad wrong"
