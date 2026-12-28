//! An ext4 file system that is in use gets more room.
//!
//! The groups of blocks that come are written while nothing refers to them.
//! Then one transaction makes them part of the file system: the descriptors,
//! the end of the group that was the last one, and the superblock. If power
//! fails, it has the old size or the new one.
use super::*;

const COMPAT_RESIZE_INODE: u32 = 0x10;
const RESIZE_INO: u32 = 7;

impl Fs {
    /// Use `to` blocks of the device (what it has not is left out).
    pub fn grow(&mut self, to: u64) -> R<()> {
        if self.ro { return Err("the file system is mounted read-only"); }
        if to < self.blocks as u64 { return Err("a file system in use can only grow"); }
        let to = to.min(block::size(self.dev) / self.bs as u64).min(0xFFFF_F000) as u32;
        if to <= self.blocks { return Ok(()); }
        // nothing waits and everything is in its place: then what goes wrong
        // until the commit is undone by forgetting it
        self.commit()?;
        self.settle()?;
        let was = (self.blocks, self.groups, self.gdt_blocks, self.free_blocks, self.free_inodes, self.inodes, self.sb.clone(), self.gd.clone());
        let r = self.add_groups(to);
        if r.is_err() || self.blocks == was.0 {
            for b in core::mem::take(&mut self.dirty) { self.cache.remove(&b); }
            (self.blocks, self.groups, self.gdt_blocks, self.free_blocks, self.free_inodes, self.inodes, self.sb, self.gd) = was;
            self.touched.clear();
            (self.gd_dirty, self.sb_dirty) = (false, false);
            return r;
        }
        self.commit()?;
        if let Err(e) = self.write_backups() { crate::klog!("ext4: {}: copies of the superblock: {}", block::name(self.dev), e); }
        self.flush()?;
        crate::klog!("ext4: {}: {} MiB instead of {}", block::name(self.dev), self.blocks as u64 * self.bs as u64 >> 20, was.0 as u64 * self.bs as u64 >> 20);
        Ok(())
    }

    fn add_groups(&mut self, to: u32) -> R<()> {
        let (bs, per) = (self.bs, (self.bs / self.desc) as u32);
        let itb = (self.ipg as usize * self.isz).div_ceil(bs) as u32;
        let (from, had) = (self.groups, self.gdt_blocks);
        let reserved = le16(&self.sb, 206) as u32;
        let mut groups = (to - self.first_data).div_ceil(self.bpg).min(u32::MAX / self.ipg);
        let mut new = (self.first_data as u64 + groups as u64 * self.bpg as u64).min(to as u64) as u32;
        // a last group that would only hold what describes it is left out
        let least = 1 + groups.div_ceil(per) + reserved + 3 + itb + 256;
        if groups > from && new - self.group_start(groups - 1) < least { groups -= 1; new = self.group_start(groups); }
        if new <= self.blocks { return Ok(()); }
        let need = groups.div_ceil(per);
        let resize = le32(&self.sb, 92) & COMPAT_RESIZE_INODE != 0;

        // the group that was the last one gets longer
        let last = from - 1;
        let bb = self.block_bitmap(last)?;
        let (a, b) = (self.group_blocks(last), (new - self.group_start(last)).min(self.bpg));
        let bm = self.get_mut(bb)?;
        for i in a..b { bm[(i / 8) as usize] &= !(1 << (i % 8)); }
        self.gd[last as usize].free_b += b - a;
        self.free_blocks += (b - a) as u64;

        // more descriptors: in the blocks that were kept for them, or in the
        // groups they describe
        if need > had && self.first_meta() == u32::MAX {
            if resize {
                if reserved < need - had { return Err("no more room for group descriptors (unmount it and use resize2fs)"); }
                self.take_reserved(had, need - had)?;
                put16(&mut self.sb, 206, (reserved - (need - had)) as u16);
            } else {
                let v = le32(&self.sb, 96) | INCOMPAT_META_BG;
                put32(&mut self.sb, 96, v);
                put32(&mut self.sb, 0x104, had);
            }
        }
        (self.blocks, self.groups, self.gdt_blocks) = (new, groups, need);
        for n in had..need { let at = self.gdt_loc(n); self.set_new(at); }

        let zero = vec![0u8; bs * 64];
        for g in from..groups {
            let base = self.group_start(g);
            let (nb, meta) = (self.group_blocks(g), self.base_meta(g));
            let (bb, ib, it) = (base + meta, base + meta + 1, base + meta + 2);
            let used = meta + 2 + itb;
            let mut bm = vec![0u8; bs];
            for i in (0..used).chain(nb..bs as u32 * 8) { bm[(i / 8) as usize] |= 1 << (i % 8); }
            self.wr(bb, &bm)?;
            let bbc = self.seed.map_or(0, |s| crc32c(s, &bm[..self.bpg as usize / 8]));
            bm.fill(0);
            for i in self.ipg as usize..bs * 8 { bm[i / 8] |= 1 << (i % 8); }
            self.wr(ib, &bm)?;
            let ibc = self.seed.map_or(0, |s| crc32c(s, &bm[..self.ipg as usize / 8]));
            // (with checksums the descriptor says that nobody has used the table)
            if !self.csum { let mut k = 0; while k < itb { let n = (itb - k).min(64); self.wr(it + k, &zero[..n as usize * bs])?; k += n; } }
            self.gd.push(Gd { bb, ib, it, free_b: nb - used, free_i: self.ipg, dirs: 0, flags: if self.csum { BG_INODE_UNINIT } else { 0 }, unused: if self.csum { self.ipg } else { 0 }, bbc, ibc });
            self.free_blocks += (nb - used) as u64;
            self.free_inodes += self.ipg;
            self.inodes += self.ipg;
        }
        if resize && self.first_meta() == u32::MAX { self.reserve_in_new(from)?; }
        self.flush()?;
        let (old, keep) = (le32(&self.sb, 4) as u64, le32(&self.sb, 8) as u64);
        put32(&mut self.sb, 0, self.inodes);
        put32(&mut self.sb, 4, new);
        put32(&mut self.sb, 8, (keep * new as u64 / old.max(1)) as u32);
        put32(&mut self.sb, 0x248, 0); // (what the metadata takes: whoever wants it counts)
        (self.gd_dirty, self.sb_dirty) = (true, true);
        Ok(())
    }

    /// The groups below `end` that have a copy of the superblock, without the first.
    fn copies(&self, end: u32) -> Vec<u32> { (1..end).filter(|&g| self.has_super(g)).collect() }

    /// `n` blocks kept for descriptors become some: mkfs.ext4 gives them to an
    /// inode of their own, whose second level names them, and each of them
    /// names the same block in the other groups that have copies.
    fn take_reserved(&mut self, had: u32, n: u32) -> R<()> {
        const ODD: &str = "the blocks kept for growing are not as expected (run e2fsck)";
        let mut i = self.read_inode(RESIZE_INO)?;
        let dind = i.block(13);
        if dind == 0 { return Err(ODD); }
        let copies = self.copies(self.groups);
        for k in had..had + n {
            let (at, idx) = (self.first_data + 1 + k, (k % self.per()) as usize * 4);
            if le32(self.get(dind)?, idx) != at { return Err(ODD); }
            let bpg = self.bpg;
            let list = self.get(at)?;
            for (j, g) in copies.iter().enumerate() { if le32(list, j * 4) != g * bpg + at { return Err(ODD); } }
            put32(self.get_mut(dind)?, idx, 0);
        }
        i.add_blocks512(-((n as usize * (1 + copies.len()) * (self.bs / 512)) as i64));
        self.write_inode(RESIZE_INO, &i)
    }

    /// The new groups with copies keep the same blocks free.
    fn reserve_in_new(&mut self, from: u32) -> R<()> {
        let left = le16(&self.sb, 206) as u32;
        let (all, before) = (self.copies(self.groups), self.copies(from).len());
        if left == 0 || all.len() == before { return Ok(()); }
        if all.len() > self.per() as usize { return Err("no more room for group descriptors (unmount it and use resize2fs)"); }
        for k in self.gdt_blocks..self.gdt_blocks + left {
            let at = self.first_data + 1 + k;
            let bpg = self.bpg;
            let list = self.get_mut(at)?;
            for (j, g) in all.iter().enumerate().skip(before) { put32(list, j * 4, g * bpg + at); }
        }
        let mut i = self.read_inode(RESIZE_INO)?;
        i.add_blocks512((left as usize * (all.len() - before) * (self.bs / 512)) as i64);
        self.write_inode(RESIZE_INO, &i)
    }

    /// The copies of the superblock and of the descriptors in other groups.
    fn write_backups(&mut self) -> R<()> {
        let per = (self.bs / self.desc) as u32;
        let first = self.first_meta().min(self.gdt_blocks);
        let mut table = Vec::new();
        for n in 0..first { let at = self.gdt_loc(n); table.extend_from_slice(self.get(at)?); }
        for g in self.copies(self.groups) {
            let base = self.group_start(g);
            let mut blk = vec![0u8; self.bs];
            blk[..1024].copy_from_slice(&self.sb);
            put16(&mut blk, 90, g as u16);
            if self.seed.is_some() { let c = crc32c(!0, &blk[..0x3FC]); put32(&mut blk, 0x3FC, c); }
            self.wr(base, &blk)?;
            if g / per < first { self.wr(base + 1, &table)?; }
        }
        for n in first..self.gdt_blocks {
            let blk = { let at = self.gdt_loc(n); self.get(at)?.clone() };
            for g in [n * per + 1, n * per + per - 1] { if g < self.groups { self.wr(self.group_start(g) + self.has_super(g) as u32, &blk)?; } }
        }
        Ok(())
    }
}
