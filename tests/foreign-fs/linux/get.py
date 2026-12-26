"""The packages for DIR/tree and DIR/k (mk.sh), as files; needs a clone of universev2 in the tree."""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../universev2/tools"))
import alpine
pkgs,prov=alpine.load_index()
names=['linux-virt','busybox-static']
c=[n for n in alpine.closure(['btrfs-progs','btrfs-progs-extra','xfsprogs','xfsprogs-extra'],pkgs,prov)]
for n in names+c+['musl']:
    if n not in pkgs: print('no',n); continue
    print(n, alpine.fetch_apk(pkgs[n]), pkgs[n].size//1024)
