#!/bin/sh
# discs.sh DIR [big]: the readers of ISO 9660 and UDF (kernel/src/fs) on images made here, in DIR, with
# xorriso and with macOS's hdiutil. big: with a file of more than 4 GiB
cd "$(dirname "$0")"; cargo build --release --offline -q || exit 1; f=$PWD/target/release/fst; mkdir -p "$1/disc"; cd "$1" || exit 1; bad=0
if [ ! -d disc/tree ]; then
    mkdir -p disc/tree/many disc/tree/a/b/c/d/e/f/g/h/i/j/k; cd disc/tree
    for i in $(seq 1 700); do echo "file $i" > "many/a rather long name for a file, number $i.text"; done
    echo deep > a/b/c/d/e/f/g/h/i/j/k/deep; : > empty; head -c 3000000 /dev/urandom > three.bin; head -c 4096 /dev/urandom > page.bin
    ln -s many/nothing link; ln -s "../$(printf 'long/%.0s' $(seq 1 60))end" longlink; ln -s /etc/passwd abs; echo x > "perché ñ 日本.txt"; echo x > UPPER.TXT; chmod 750 three.bin; chmod 4755 page.bin
    mkdir void; touch -t 200102030405 empty; touch -t 199912312359 UPPER.TXT; cd ../..
fi
t() { echo "$1: $2"; k=$1; shift 2; o=$("$f" "$k" "$@" 2>&1); echo "$o" | tail -6; echo "$o" | grep -q "all the same" || bad=1; }
# (without the mark of Rock Ridge: what remains is Joliet, or the short names)
n() { LC_ALL=C perl -pi -e 's/SP\x07\x01\xbe\xef/XX\x07\x01\xbe\xef/g' "$1"; }
x() { xorriso -as mkisofs -quiet "$@" 2>/dev/null; }
x -R -V ROCK -o disc/rock.iso disc/tree; t rock "xorriso, Rock Ridge" disc/rock.iso disc/tree
x -R -J -joliet-long -V BOTH -o disc/both.iso disc/tree; t rock "xorriso, both" disc/both.iso disc/tree
mkdir -p disc/simple/sub/more; echo one > disc/simple/one.txt; echo two > disc/simple/sub/two; head -c 100000 /dev/urandom > disc/simple/sub/more/three.dat
if command -v hdiutil >/dev/null; then
    rm -f disc/h.iso disc/hj.iso
    mkdir -p disc/files; cp -R disc/tree/many disc/tree/three.bin disc/tree/empty disc/tree/a disc/tree/page.bin disc/files/ 2>/dev/null; chmod 644 disc/files/*.bin
    hdiutil makehybrid -quiet -udf -udf-volume-name UDF102 -o disc/h.iso disc/files; t udf "macOS, UDF 1.02" disc/h.iso disc/files
    rm -f disc/hi.iso; hdiutil makehybrid -quiet -iso -iso-volume-name PLAIN -o disc/hi.iso disc/simple; n disc/hi.iso; t plain "macOS, short names" disc/hi.iso disc/simple
    hdiutil makehybrid -quiet -iso -joliet -joliet-volume-name JOL -o disc/hj.iso disc/files; n disc/hj.iso; t joliet "macOS, Joliet" disc/hj.iso disc/files
    for v in 1.50 2.01 2.50 2.60; do
        rm -f disc/u.dmg; hdiutil create -quiet -size 40m -layout NONE -fs UDF -fsargs "-r $v" -volname "UDF $v" disc/u.dmg || continue
        m=$PWD/disc/mnt; mkdir -p "$m"; hdiutil attach -quiet -nobrowse -mountpoint "$m" disc/u.dmg || continue
        # (macOS writes accents its own way: not that name)
        for x in disc/tree/[!p]* disc/tree/page.bin; do cp -R "$x" "$m/"; done; rm -rf "$m/.fseventsd" "$m/.Trashes" "$m/.Spotlight-V100"; rm -f "$m/many/a rather long name for a file, number 7.text"; find "$m" -name "._*" -delete; rm -rf disc/utree; cp -Rp "$m/" disc/utree; hdiutil detach -quiet "$m"
        t udf "macOS, UDF $v" disc/u.dmg disc/utree
    done
fi
if [ "$2" = big ]; then
    mkdir -p disc/big; [ -f disc/big/large ] || { mkfile -n 4400m disc/big/large 2>/dev/null || truncate -s 4400M disc/big/large; printf 'the end' | dd of=disc/big/large bs=1 seek=4613734393 conv=notrunc 2>/dev/null; }
    x -R -iso-level 3 -V BIG -o disc/big.iso disc/big; t rock "more than 4 GiB" disc/big.iso disc/big; rm -f disc/big.iso
fi
exit $bad
