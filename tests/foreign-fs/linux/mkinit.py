"""mkinit.py TREE KERNELTREE OUT.cpio.gz FILE=PATH...: an initramfs (newc)"""
import os,sys,gzip,stat
tree,ktree,out,*extra=sys.argv[1:]
o=bytearray(); ino=1
def put(name,mode,data=b'',rdev=(0,0)):
    global ino
    n=name.encode()+b'\0'
    h='070701'+''.join('%08x'%x for x in (ino,mode,0,0,1,0,len(data),0,0,rdev[0],rdev[1],len(n),0)); ino+=1
    o.extend(h.encode()); o.extend(n); o.extend(b'\0'*(-len(o)%4)); o.extend(data); o.extend(b'\0'*(-len(o)%4))
for d in ('dev','proc','sys','mnt','tmp','run'): put(d,0o40755)
put('dev/console',0o20600,b'',(5,1))
def walk(root):
    for p,ds,fs in os.walk(root):
        r=os.path.relpath(p,root); 
        for x in sorted(ds)+sorted(fs):
            f=os.path.join(p,x); n=os.path.normpath(os.path.join(r,x)); s=os.lstat(f)
            if stat.S_ISLNK(s.st_mode): put(n,0o120777,os.readlink(f).encode())
            elif stat.S_ISDIR(s.st_mode): put(n,0o40755)
            else: put(n,0o100755,open(f,'rb').read())
walk(tree)
want=['kernel/crypto/crc32c_generic','kernel/crypto/xxhash_generic','kernel/crypto/blake2b_generic','kernel/lib/libcrc32c','kernel/crypto/xor','kernel/lib/raid6/raid6_pq','kernel/fs/btrfs/btrfs','kernel/fs/xfs/xfs','kernel/drivers/block/virtio_blk','kernel/fs/ntfs3/ntfs3']
k=os.path.join(ktree,'lib/modules'); k=os.path.join(k,os.listdir(k)[0])
put('modules',0o40755)
for w in want: put('modules/'+os.path.basename(w)+'.ko',0o100644,gzip.open(os.path.join(k,w+'.ko.gz')).read())
for e in extra:
    n,f=e.split('=',1); put(n,0o100755,open(f,'rb').read())
put('TRAILER!!!',0)
gzip.open(out,'wb',1).write(bytes(o))
