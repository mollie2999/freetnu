// fst TYPE IMAGE...: the kernel's readers of Btrfs and XFS, run here. Compares what they find with MANIFEST on the disk (linux/mk.sh)
extern crate alloc;
#[path = "../../../kernel/src/fs/reader.rs"] mod reader;
#[path = "../../../kernel/src/fs/xfs.rs"] mod xfs;
 #[path = "../../../kernel/src/fs/btrfs.rs"] mod btrfs;
 #[path = "../../../kernel/src/fs/lzo.rs"] mod lzo;
#[path = "../../../kernel/src/drivers/block/kdf.rs"] pub mod kdf;
mod drivers { pub mod block { pub use crate::kdf; } }
mod diskfs {
    pub type R<T> = Result<T, &'static str>;
    pub struct Space { pub bs: u64, pub blocks: u64, pub free: u64, pub inodes: u64, pub free_inodes: u64 }
    pub trait DiskFs: Send {
        fn dev(&self) -> usize; fn name(&self) -> &'static str; fn magic(&self) -> i64; fn read_only(&self) -> bool; fn root(&self) -> u32;
        fn meta(&mut self, ino: u32) -> R<crate::ext2::Meta>; fn read_dir(&mut self, ino: u32) -> R<Vec<(String, u32, u8)>>; fn parent(&mut self, ino: u32) -> R<u32>; fn read_link(&mut self, ino: u32) -> R<String>;
        fn read_file(&mut self, ino: u32) -> R<Vec<u8>>; fn read_pages(&mut self, ino: u32, idx: u64, buf: &mut [u8]) -> R<()>; fn where_is(&mut self, _i: u32, _x: u64, _n: usize) -> Option<Vec<(usize, u64, usize)>>;
        fn special(&self) -> bool; fn read_dev(&mut self, _ino: u32) -> R<u32>; fn read_xattrs(&mut self, ino: u32) -> R<Vec<(String, Vec<u8>)>>; fn space(&mut self) -> Space; fn describe(&self) -> String; fn pending(&self) -> usize; fn commit(&mut self) -> R<()>;
        fn alloc_inode(&mut self, _: u16, _: u32) -> R<u32>; fn free_inode(&mut self, _: u32) -> R<()>; fn set_meta(&mut self, _: u32, _: u16, _: u32, _: u32, _: u64, _: u16) -> R<()>; fn write_file(&mut self, _: u32, _: &[u8], _: usize) -> R<()>;
        fn write_pages(&mut self, _: u32, _: &[(u64, &[u8])], _: u64) -> R<()>; fn write_link(&mut self, _: u32, _: &str) -> R<()>; fn write_dir(&mut self, _: u32, _: u32, _: &[(String, u32, u8)]) -> R<()>; fn write_xattrs(&mut self, _: u32, _: &[(String, Vec<u8>)]) -> R<()>;
    }
}
mod ext2 {
    #[derive(Debug)] pub struct Meta { pub mode: u16, pub uid: u32, pub gid: u32, pub size: u64, pub mtime: u64, pub links: u16, pub xattr: bool }
    pub const FT_UNKNOWN: u8 = 0; pub const FT_REG: u8 = 1; pub const FT_DIR: u8 = 2; pub const FT_SYMLINK: u8 = 7; pub const FT_CHR: u8 = 3; pub const FT_BLK: u8 = 4; pub const FT_FIFO: u8 = 5; pub const FT_SOCK: u8 = 6;
    pub const S_IFMT: u16 = 0o170000; pub const S_IFDIR: u16 = 0o040000; pub const S_IFREG: u16 = 0o100000; pub const S_IFLNK: u16 = 0o120000;
}
use diskfs::*; use std::os::unix::fs::FileExt;
struct Src(Vec<std::fs::File>);
impl reader::Source for Src {
    fn read(&self, d: usize, off: u64, b: &mut [u8]) -> bool { self.0[d].read_exact_at(b, off).is_ok() }
    fn all(&self) -> Vec<usize> { (0..self.0.len()).collect() }
    fn say(&self, t: &str) { println!("  says: {t}"); }
}
fn md5(d: &[u8]) -> String { sum("md5", d) }
fn sum(how: &str, d: &[u8]) -> String {
    use std::io::Write; let mut c = std::process::Command::new("/usr/bin/openssl"); let mut p = c.args(["dgst", &format!("-{how}")]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    p.stdin.take().unwrap().write_all(d).unwrap(); let o = p.wait_with_output().unwrap(); String::from_utf8_lossy(&o.stdout).split("= ").last().unwrap().trim().to_string()
}
fn sha(d: &[u8]) -> String { kdf::hash(kdf::Hash::Sha256, d).iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_string() }
fn walk(f: &mut reader::ReadOnly, ino: u32, up: u32, path: &str, v: &mut Vec<String>) {
    let m = f.meta(ino).unwrap_or_else(|e| panic!("{path}: {e}")); let t = m.mode & 0o170000;
    if t == 0o040000 {
        let l = f.read_dir(ino).unwrap_or_else(|e| panic!("{path}: {e}")); assert_eq!(f.parent(ino).unwrap(), up, "the parent of {path}");
        v.push(format!("{:x} {} {} {path} {}", m.mode, m.uid, m.gid, l.len() + 2));
        for (n, i, t) in l { let k = f.meta(i).unwrap_or_else(|e| panic!("{path}/{n}: {e}")).mode >> 12; let w = match k { 8 => 1, 4 => 2, 2 => 3, 6 => 4, 1 => 5, 12 => 6, 10 => 7, _ => 0 }; assert_eq!(t, w, "type of {path}/{n}"); walk(f, i, ino, &format!("{path}/{n}"), v); }
    } else if t == 0o120000 { v.push(format!("{:x} {} {} {} {path} -> {}", m.mode, m.uid, m.gid, m.links, &md5((f.read_link(ino).unwrap() + "\n").as_bytes())[..32]));
    } else if t == 0o100000 {
        let d = f.read_file(ino).unwrap_or_else(|e| panic!("{path}: {e}"));
        // the same in pieces
        let mut p = vec![0xAAu8; 5 * 4096]; let mut i = 0; while i * 4096 < d.len() { f.read_pages(ino, i as u64, &mut p).unwrap(); let e = d.len().min((i + 5) * 4096); assert!(p[..e - i * 4096] == d[i * 4096..e] && p[e - i * 4096..].iter().all(|b| *b == 0), "{path} in pieces"); i += 5; }
        if !path.ends_with("/MANIFEST") { v.push(format!("{:x} {} {} {} {} {} {path} {}", m.mode, m.uid, m.gid, m.links, m.size, m.mtime, sha(&d))); }
    } else { let d = f.read_dev(ino).unwrap(); let (a, b) = if t == 0o010000 { (0, 0) } else { (d >> 20, d & 0xfffff) }; v.push(format!("{:x} {} {} {} {a:x} {b:x} {path}", m.mode, m.uid, m.gid, m.links)); }
}
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect(); let src = Src(a[1..].iter().map(|f| std::fs::File::open(f).unwrap()).collect());
    let fs: Box<dyn reader::Reader> = match a[0].as_str() { "xfs" => Box::new(xfs::Xfs::mount(Box::new(src), 0).unwrap_or_else(|e| panic!("{e}"))),
         t => Box::new(btrfs::Btrfs::mount(Box::new(src), 0, t.strip_prefix("btrfs").unwrap().trim_start_matches(':')).unwrap_or_else(|e| panic!("{e}"))),
        #[cfg(any())] _ => panic!() };
    let mut f = reader::ReadOnly::new(0, fs); let t0 = std::time::Instant::now();
    let s = f.space(); println!("  {}  {} blocks of {}, {} free", f.describe().replace('\n', " "), s.blocks, s.bs, s.free);
    let r = f.root(); let mut v = vec![]; walk(&mut f, r, r, ".", &mut v); v.sort();
    let l = f.read_dir(r).unwrap(); let m = l.iter().find(|x| x.0 == "MANIFEST").expect("MANIFEST").1; let m = String::from_utf8(f.read_file(m).unwrap()).unwrap(); let mut w: Vec<String> = m.lines().map(|l| l.replace("  ", " ")).collect(); w.sort();
    // (MANIFEST came after the list was made: the top has one more)
    let mut bad = 0; let fix = |s: &String| -> String { if s.contains(" . ") { s.rsplit_once(' ').unwrap().0.to_string() } else { s.clone() } };
    let (v, w): (std::collections::BTreeSet<_>, std::collections::BTreeSet<_>) = (v.iter().map(fix).collect(), w.iter().map(fix).collect());
    for x in v.symmetric_difference(&w).take(12) { bad += 1; println!("  {} {x}", if v.contains(x) { "ours  " } else { "theirs" }); }
    // attributes
    for (n, i, _) in &l { if n == "xa" || n == "xd" { let mut x = f.read_xattrs(*i).unwrap(); x.sort(); println!("  {n}: {} attributes, sizes {:?}, xattr={}", x.len(), x.iter().map(|x| x.1.len()).collect::<Vec<_>>(), f.meta(*i).unwrap().xattr); if n == "xa" { for x in x { println!("    {} = {}", x.0, String::from_utf8_lossy(&x.1[..x.1.len().min(30)])); } } } }
    println!("  {} entries in {:?}: {}", v.len(), t0.elapsed(), if bad == 0 { "all the same" } else { "DIFFERENT" });
}
