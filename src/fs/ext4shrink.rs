//! Offline ext4 shrink (PiShrink-style), done inside a copy-on-write overlay so the
//! source card is never written: the shrunk filesystem only exists in the backup image.
//!
//! Written from the ext4 on-disk format documentation (kernel Documentation/
//! filesystems/ext4) and the kernel's checksum definitions; resize2fs (GPL) was read
//! for the overall approach only, no code copied.
//!
//! Steps:
//! 1. pick the smallest number of whole block groups that holds every used block and
//!    inode plus some slack;
//! 2. inodes living in groups that go away get new numbers in the kept groups;
//! 3. data, extent-tree and xattr blocks past the new end move below it (data moves are
//!    overlay remaps, nothing is copied); affected extent trees are rebuilt;
//! 4. directory entries (and '.'/'..') follow renumbered inodes; directory, htree,
//!    extent-tree, inode and orphan-file checksums are recomputed;
//! 5. the shrunk GDT's freed tail becomes reserved GDT blocks (resize inode updated);
//! 6. bitmaps, descriptors, superblock and all kept backups are rewritten.

use super::ext4csum::{self as cs, crc32c, Sb};
use super::ext4grow::has_super;
use crate::device::BlockDev;
use crate::overlay::Overlay;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;

const COMPAT_RESIZE_INODE: u32 = 0x10;
const COMPAT_SPARSE_SUPER2: u32 = 0x200;
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_MMP: u32 = 0x100;
const INCOMPAT_EA_INODE: u32 = 0x400;
const INCOMPAT_INLINE_DATA: u32 = 0x8000;
const RO_HUGE_FILE: u32 = 0x8;
const RO_GDT_CSUM: u32 = 0x10;
const RO_BIGALLOC: u32 = 0x200;
const RO_METADATA_CSUM: u32 = 0x400;
const FL_INDEX: u32 = 0x1000;
const FL_HUGE_FILE: u32 = 0x40000;
const FL_EXTENTS: u32 = 0x80000;
const FL_INLINE: u32 = 0x1000_0000;
const S_IFDIR: u64 = 0x4000;
const S_IFREG: u64 = 0x8000;
const S_IFLNK: u64 = 0xA000;

fn g16(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn g32(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn p16(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
}
fn p32(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 4].copy_from_slice(&(v as u32).to_le_bytes());
}
fn bit(b: &[u8], i: u64) -> bool {
    b[(i / 8) as usize] & (1 << (i % 8)) != 0
}
fn setb(b: &mut [u8], i: u64) {
    b[(i / 8) as usize] |= 1 << (i % 8);
}
fn clrb(b: &mut [u8], i: u64) {
    b[(i / 8) as usize] &= !(1 << (i % 8));
}
fn ones(b: &[u8], n: u64) -> u64 {
    let full = (n / 8) as usize;
    let mut c: u64 = b[..full].iter().map(|x| x.count_ones() as u64).sum();
    for i in full as u64 * 8..n {
        c += bit(b, i) as u64;
    }
    c
}

pub struct ShrinkResult {
    pub old_blocks: u64,
    pub new_blocks: u64,
    pub old_groups: u64,
    pub new_groups: u64,
    pub block_size: u64,
    pub moved_blocks: u64,
    pub moved_inodes: u64,
    pub rebuilt_trees: u64,
}

impl ShrinkResult {
    pub fn new_size(&self) -> u64 {
        self.new_blocks * self.block_size
    }
    pub fn summary(&self) -> String {
        format!(
            "ext4 shrunk from {} to {} ({} -> {} block groups; moved {} of data, {} inode(s))",
            crate::util::human(self.old_blocks * self.block_size),
            crate::util::human(self.new_size()),
            self.old_groups,
            self.new_groups,
            crate::util::human(self.moved_blocks * self.block_size),
            self.moved_inodes
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct Ext {
    l: u64,
    p: u64,
    n: u64,
    uninit: bool,
}

struct S {
    base: u64,
    sb: Sb,
    bs: u64,
    bpg: u64,
    ipg: u64,
    fdb: u64,
    isz: u64,
    itb: u64,
    csum: bool,
    huge: bool,
    gdt: Vec<u8>,
    bbm: Vec<Vec<u8>>,
    ibm: Vec<Vec<u8>>,
    bdirty: Vec<bool>,
    idirty: Vec<bool>,
    dirs_added: Vec<u64>,
    max_ino_idx: Vec<Option<u64>>,
    old_blocks: u64,
    new_blocks: u64,
    new_groups: u64,
    old_icount: u64,
    new_icount: u64,
    cursor: u64,
    max_run: u64,
    moved_blocks: u64,
    rebuilt: u64,
    xattr_moved: HashMap<u64, u64>,
}

impl S {
    fn desc(&self, g: u64) -> &[u8] {
        &self.gdt[g as usize * 32..g as usize * 32 + 32]
    }
    fn itable(&self, g: u64) -> u64 {
        g32(self.desc(g), 8)
    }
    fn ino_off(&self, ino: u64) -> u64 {
        let g = (ino - 1) / self.ipg;
        self.base + self.itable(g) * self.bs + ((ino - 1) % self.ipg) * self.isz
    }
    fn loc(&self, blk: u64) -> (usize, u64) {
        let r = blk - self.fdb;
        ((r / self.bpg) as usize, r % self.bpg)
    }
    fn used(&self, blk: u64) -> bool {
        let (g, i) = self.loc(blk);
        bit(&self.bbm[g], i)
    }
    fn mark(&mut self, blk: u64) {
        let (g, i) = self.loc(blk);
        setb(&mut self.bbm[g], i);
        self.bdirty[g] = true;
    }
    fn free(&mut self, blk: u64) {
        let (g, i) = self.loc(blk);
        clrb(&mut self.bbm[g], i);
        self.bdirty[g] = true;
        if blk < self.cursor {
            self.cursor = blk;
        }
        self.max_run = u64::MAX;
    }

    /// Next-fit allocation below the new end: a run of `want` blocks if one exists,
    /// otherwise the longest free run found. Returns (start, len), len >= 1.
    fn alloc(&mut self, want: u64) -> Result<(u64, u64)> {
        let want = want.min(self.max_run).max(1);
        let (lo, hi) = (self.fdb, self.new_blocks);
        let start_at = self.cursor.clamp(lo, hi - 1);
        let mut best = (0u64, 0u64);
        for pass in 0..2 {
            let (mut pos, stop) = if pass == 0 { (start_at, hi) } else { (lo, start_at) };
            while pos < stop {
                let (g, i) = self.loc(pos);
                if i % 8 == 0 && pos + 8 <= stop && self.bbm[g][(i / 8) as usize] == 0xFF {
                    pos += 8;
                    continue;
                }
                if self.used(pos) {
                    pos += 1;
                    continue;
                }
                let s = pos;
                while pos < stop && pos - s < want && !self.used(pos) {
                    pos += 1;
                }
                if pos - s == want {
                    for b in s..pos {
                        self.mark(b);
                    }
                    self.cursor = pos;
                    return Ok((s, want));
                }
                if pos - s > best.1 {
                    best = (s, pos - s);
                }
            }
        }
        if best.1 == 0 {
            bail!("ran out of free space while moving data (the filesystem is fuller than its bitmaps say?)");
        }
        self.max_run = best.1;
        for b in best.0..best.0 + best.1 {
            self.mark(b);
        }
        self.cursor = best.0 + best.1;
        Ok(best)
    }

    fn alloc_inode(&mut self, is_dir: bool) -> Result<u64> {
        let first_ino = g32(&self.sb.raw, 0x54).max(11);
        for g in 0..self.new_groups {
            let start = if g == 0 { first_ino - 1 } else { 0 };
            for i in start..self.ipg {
                if !bit(&self.ibm[g as usize], i) {
                    setb(&mut self.ibm[g as usize], i);
                    self.idirty[g as usize] = true;
                    if is_dir {
                        self.dirs_added[g as usize] += 1;
                    }
                    let m = &mut self.max_ino_idx[g as usize];
                    *m = Some(m.map_or(i, |x| x.max(i)));
                    return Ok(g * self.ipg + i + 1);
                }
            }
        }
        bail!("no free inode left in the kept block groups")
    }

    fn ino_seed(&self, ino: u64, gen: u64) -> u32 {
        let c = crc32c(self.sb.seed(), &(ino as u32).to_le_bytes());
        crc32c(c, &(gen as u32).to_le_bytes())
    }
}

/// Extent tree of an inode: (extents, tree blocks).
fn read_tree(ov: &mut Overlay, s: &S, root: &[u8], ino: u64) -> Result<(Vec<Ext>, Vec<u64>)> {
    let mut ex = Vec::new();
    let mut blocks = Vec::new();
    walk_tree(ov, s, root, 0, ino, &mut ex, &mut blocks)?;
    Ok((ex, blocks))
}

fn walk_tree(ov: &mut Overlay, s: &S, node: &[u8], guard: u32, ino: u64, ex: &mut Vec<Ext>, blocks: &mut Vec<u64>) -> Result<()> {
    if g16(node, 0) != 0xF30A || guard > 5 {
        bail!("inode {ino}: bad extent tree");
    }
    let n = g16(node, 2) as usize;
    let depth = g16(node, 6);
    if 12 + n * 12 > node.len() {
        bail!("inode {ino}: bad extent count");
    }
    for k in 0..n {
        let e = &node[12 + k * 12..24 + k * 12];
        if depth == 0 {
            let raw = g16(e, 4);
            let (len, uninit) = if raw > 32768 { (raw - 32768, true) } else { (raw, false) };
            let p = g16(e, 6) << 32 | g32(e, 8);
            if p + len > s.old_blocks || len == 0 {
                bail!("inode {ino}: extent outside the filesystem");
            }
            ex.push(Ext { l: g32(e, 0), p, n: len, uninit });
        } else {
            let child = g16(e, 8) << 32 | g32(e, 4);
            if child >= s.old_blocks {
                bail!("inode {ino}: extent index outside the filesystem");
            }
            blocks.push(child);
            let mut b = vec![0u8; s.bs as usize];
            ov.read_at(s.base + child * s.bs, &mut b)?;
            walk_tree(ov, s, &b, guard + 1, ino, ex, blocks)?;
        }
    }
    Ok(())
}

/// Old-style block map: (logical, physical) data blocks and the indirect blocks.
fn read_blockmap(ov: &mut Overlay, s: &S, iblock: &[u8], ino: u64) -> Result<(Vec<(u64, u64)>, Vec<u64>)> {
    let apb = s.bs / 4;
    let mut data = Vec::new();
    let mut meta = Vec::new();
    for k in 0..12 {
        let p = g32(iblock, k * 4);
        if p != 0 {
            data.push((k as u64, p));
        }
    }
    fn walk(ov: &mut Overlay, s: &S, blk: u64, level: u32, lbase: u64, ino: u64, data: &mut Vec<(u64, u64)>, meta: &mut Vec<u64>) -> Result<()> {
        if blk >= s.old_blocks {
            bail!("inode {ino}: block pointer outside the filesystem");
        }
        meta.push(blk);
        let apb = s.bs / 4;
        let mut b = vec![0u8; s.bs as usize];
        ov.read_at(s.base + blk * s.bs, &mut b)?;
        let span = apb.pow(level - 1);
        for k in 0..apb {
            let p = g32(&b, (k * 4) as usize);
            if p == 0 {
                continue;
            }
            if level == 1 {
                data.push((lbase + k, p));
            } else {
                walk(ov, s, p, level - 1, lbase + k * span, ino, data, meta)?;
            }
        }
        Ok(())
    }
    let mut lbase = 12;
    for (slot, level) in [(12usize, 1u32), (13, 2), (14, 3)] {
        let p = g32(iblock, slot * 4);
        if p != 0 {
            walk(ov, s, p, level, lbase, ino, &mut data, &mut meta)?;
        }
        lbase += apb.pow(level);
    }
    for &(_, p) in &data {
        if p >= s.old_blocks {
            bail!("inode {ino}: block pointer outside the filesystem");
        }
    }
    Ok((data, meta))
}

/// Build a fresh extent tree. Returns the 60-byte root and the tree blocks to write.
fn build_tree(s: &mut S, ex: &[Ext], seed: u32) -> Result<([u8; 60], Vec<(u64, Vec<u8>)>)> {
    let bs = s.bs as usize;
    let per = (bs - 12) / 12;
    let mut entries: Vec<([u8; 12], u64)> = ex
        .iter()
        .map(|e| {
            let mut x = [0u8; 12];
            p32(&mut x, 0, e.l);
            p16(&mut x, 4, if e.uninit { e.n + 32768 } else { e.n });
            p16(&mut x, 6, e.p >> 32);
            p32(&mut x, 8, e.p);
            (x, e.l)
        })
        .collect();
    let mut depth = 0u64;
    let mut out = Vec::new();
    while entries.len() > 4 {
        let mut next = Vec::new();
        for chunk in entries.chunks(per) {
            let (blk, _) = s.alloc(1)?;
            let mut b = vec![0u8; bs];
            p16(&mut b, 0, 0xF30A);
            p16(&mut b, 2, chunk.len() as u64);
            p16(&mut b, 4, per as u64);
            p16(&mut b, 6, depth);
            for (k, (e, _)) in chunk.iter().enumerate() {
                b[12 + k * 12..24 + k * 12].copy_from_slice(e);
            }
            if s.csum {
                let t = 12 + per * 12;
                let c = crc32c(seed, &b[..t]);
                p32(&mut b, t, c as u64);
            }
            out.push((blk, b));
            let mut ix = [0u8; 12];
            p32(&mut ix, 0, chunk[0].1);
            p32(&mut ix, 4, blk);
            p16(&mut ix, 8, blk >> 32);
            next.push((ix, chunk[0].1));
        }
        entries = next;
        depth += 1;
    }
    let mut root = [0u8; 60];
    p16(&mut root, 0, 0xF30A);
    p16(&mut root, 2, entries.len() as u64);
    p16(&mut root, 4, 4);
    p16(&mut root, 6, depth);
    for (k, (e, _)) in entries.iter().enumerate() {
        root[12 + k * 12..24 + k * 12].copy_from_slice(e);
    }
    Ok((root, out))
}

fn add_iblocks(s: &S, raw: &mut [u8], delta_blocks: i64) {
    let unit = if s.huge && g32(raw, 0x20) as u32 & FL_HUGE_FILE != 0 { 1 } else { (s.bs / 512) as i64 };
    let cur = (g32(raw, 0x1C) | g16(raw, 0x74) << 32) as i64;
    let v = (cur + delta_blocks * unit).max(0) as u64;
    p32(raw, 0x1C, v);
    p16(raw, 0x74, v >> 32);
}

fn has_data_blocks(raw: &[u8]) -> bool {
    let mode = g16(raw, 0) & 0xF000;
    let flags = g32(raw, 0x20) as u32;
    if flags & FL_INLINE != 0 {
        return false;
    }
    match mode {
        S_IFREG | S_IFDIR => true,
        S_IFLNK => flags & FL_EXTENTS != 0 || g32(raw, 4) >= 60,
        _ => false,
    }
}

/// Move everything an inode owns below the new end and store it under `new_ino`.
/// Returns the final inode bytes.
fn process_inode(ov: &mut Overlay, s: &mut S, old_ino: u64, new_ino: u64, mut raw: Vec<u8>) -> Result<Vec<u8>> {
    let mut changed = old_ino != new_ino;
    let gen = g32(&raw, 0x64);
    let seed = s.ino_seed(new_ino, gen);
    // extended-attribute block (may be shared between inodes)
    let acl = g32(&raw, 0x68) | g16(&raw, 0x76) << 32;
    if acl != 0 && acl >= s.new_blocks {
        if acl >= s.old_blocks {
            bail!("inode {old_ino}: xattr block outside the filesystem");
        }
        let nb = match s.xattr_moved.get(&acl) {
            Some(&nb) => nb,
            None => {
                let (nb, _) = s.alloc(1)?;
                let mut b = vec![0u8; s.bs as usize];
                ov.read_at(s.base + acl * s.bs, &mut b)?;
                if s.csum {
                    p32(&mut b, 0x10, 0);
                    let c = crc32c(s.sb.seed(), &nb.to_le_bytes());
                    let c = crc32c(c, &b);
                    p32(&mut b, 0x10, c as u64);
                }
                ov.write_at(s.base + nb * s.bs, &b)?;
                s.xattr_moved.insert(acl, nb);
                s.moved_blocks += 1;
                nb
            }
        };
        p32(&mut raw, 0x68, nb);
        p16(&mut raw, 0x76, nb >> 32);
        changed = true;
    }
    let flags = g32(&raw, 0x20) as u32;
    if has_data_blocks(&raw) {
        if flags & FL_EXTENTS != 0 {
            let root = raw[0x28..0x28 + 60].to_vec();
            let (ex, tblocks) = read_tree(ov, s, &root, old_ino)?;
            let depth = g16(&root, 6);
            let must_move = ex.iter().any(|e| e.p + e.n > s.new_blocks) || tblocks.iter().any(|&b| b >= s.new_blocks);
            if must_move || (old_ino != new_ino && depth > 0 && s.csum) {
                let mut out = Vec::with_capacity(ex.len());
                for e in ex {
                    if e.p + e.n <= s.new_blocks {
                        out.push(e);
                        continue;
                    }
                    let keep = s.new_blocks.saturating_sub(e.p);
                    if keep > 0 {
                        out.push(Ext { n: keep, ..e });
                    }
                    let (mut l, mut src, mut rem) = (e.l + keep, e.p + keep, e.n - keep);
                    while rem > 0 {
                        let (dst, got) = s.alloc(rem)?;
                        ov.remap(s.base + dst * s.bs, s.base + src * s.bs, got * s.bs)?;
                        out.push(Ext { l, p: dst, n: got, uninit: e.uninit });
                        s.moved_blocks += got;
                        l += got;
                        src += got;
                        rem -= got;
                    }
                }
                for &b in &tblocks {
                    if b < s.new_blocks {
                        s.free(b);
                    }
                }
                let (root, blocks) = build_tree(s, &out, seed)?;
                for (b, data) in &blocks {
                    ov.write_at(s.base + b * s.bs, data)?;
                }
                raw[0x28..0x28 + 60].copy_from_slice(&root);
                add_iblocks(s, &mut raw, blocks.len() as i64 - tblocks.len() as i64);
                s.rebuilt += 1;
                changed = true;
            }
        } else {
            let (data, meta) = read_blockmap(ov, s, &raw[0x28..0x28 + 60], old_ino)?;
            if data.iter().any(|&(_, p)| p >= s.new_blocks) || meta.iter().any(|&b| b >= s.new_blocks) {
                bail!("inode {old_ino} uses an old-style block map past the new end; not supported");
            }
        }
    }
    if g32(&raw, 0x14) == s.old_icount && g16(&raw, 0x1A) == 0 {
        p32(&mut raw, 0x14, s.new_icount); // orphan_file marker follows the inode count
        changed = true;
    }
    if changed {
        if s.csum {
            cs::set_inode_csum(&s.sb, new_ino as u32, &mut raw);
        }
        ov.write_at(s.ino_off(new_ino), &raw)?;
    }
    Ok(raw)
}

/// Physical blocks of a directory in logical order.
fn dir_blocks(ov: &mut Overlay, s: &S, raw: &[u8], ino: u64) -> Result<Vec<(u64, u64)>> {
    if g32(raw, 0x20) as u32 & FL_EXTENTS != 0 {
        let (ex, _) = read_tree(ov, s, &raw[0x28..0x28 + 60], ino)?;
        let mut v = Vec::new();
        for e in ex {
            if !e.uninit {
                for k in 0..e.n {
                    v.push((e.l + k, e.p + k));
                }
            }
        }
        Ok(v)
    } else {
        Ok(read_blockmap(ov, s, &raw[0x28..0x28 + 60], ino)?.0)
    }
}

/// Recompute a directory block's checksum (leaf tail or htree dx tail).
fn dir_csum(b: &mut [u8], lblk: u64, index_dir: bool, seed: u32, ino: u64) -> Result<()> {
    let bs = b.len();
    // htree root / interior nodes first: their unused dx-entry space can still hold the
    // stale leaf checksum tail from before the directory was indexed, which would
    // otherwise be mistaken for a real leaf tail.
    let dx_co = if !index_dir {
        None
    } else if lblk == 0 {
        Some(24 + b[29] as usize)
    } else if g32(b, 0) == 0 && g16(b, 4) as usize == bs {
        Some(8)
    } else {
        None
    };
    if dx_co.is_none()
        && g32(b, bs - 12) == 0
        && g16(b, bs - 8) == 12
        && b[bs - 6] == 0
        && b[bs - 5] == 0xDE
    {
        let c = crc32c(seed, &b[..bs - 12]);
        p32(b, bs - 4, c as u64);
        return Ok(());
    }
    if let Some(co) = dx_co {
        let (limit, count) = (g16(b, co) as usize, g16(b, co + 2) as usize);
        let tail = co + limit * 8;
        if count > limit || tail + 8 > bs {
            bail!("directory {ino} block {lblk}: bad htree node");
        }
        let mut c = crc32c(seed, &b[..co + count * 8]);
        c = crc32c(c, &b[tail..tail + 4]);
        c = crc32c(c, &[0u8; 4]);
        p32(b, tail + 4, c as u64);
        return Ok(());
    }
    bail!("directory {ino} block {lblk}: no checksum tail")
}

/// Shrink the clean ext4 at `base` inside `ov`. `slack` = extra free bytes to keep.
pub fn shrink(ov: &mut Overlay, base: u64, slack: u64) -> Result<ShrinkResult> {
    let sb0 = cs::read_sb(ov, base)?;
    let (compat, incompat, ro) = (g32(&sb0.raw, 0x5C) as u32, sb0.incompat(), sb0.ro_compat());
    if g16(&sb0.raw, 0x3A) & 1 == 0 || g16(&sb0.raw, 0x3A) & 2 != 0 {
        bail!("ext4 was not cleanly unmounted (or has errors); not shrinking it");
    }
    if incompat & INCOMPAT_RECOVER != 0 {
        bail!("the ext4 journal needs to be replayed first");
    }
    if incompat & (INCOMPAT_META_BG | INCOMPAT_64BIT | INCOMPAT_MMP | INCOMPAT_EA_INODE | INCOMPAT_INLINE_DATA) != 0
        || ro & RO_BIGALLOC != 0
        || compat & COMPAT_SPARSE_SUPER2 != 0
    {
        bail!("this ext4 layout (64bit / meta_bg / bigalloc / inline_data / ea_inode / mmp / sparse_super2) is not supported for shrinking");
    }
    if ro & RO_GDT_CSUM != 0 && ro & RO_METADATA_CSUM == 0 {
        bail!("ext4 with the old uninit_bg checksums is not supported for shrinking");
    }
    if g32(&sb0.raw, 0xE8) != 0 {
        bail!("ext4 has an old-style orphan list; boot the card once and shut down cleanly first");
    }
    let bs = sb0.block_size();
    let (bpg, ipg, fdb, isz) = (sb0.bpg(), sb0.ipg(), sb0.first_data_block(), sb0.inode_size() as u64);
    let itb = (ipg * isz).div_ceil(bs);
    let dpb = bs / 32;
    let apb = bs / 4;
    let old_blocks = sb0.blocks();
    let old_groups = sb0.groups();
    let old_gdt = old_groups.div_ceil(dpb);
    let rsv_old = g16(&sb0.raw, 0xCE);
    let resize = compat & COMPAT_RESIZE_INODE != 0;
    let gdt = cs::read_gdt(ov, base, &sb0)?;
    let csum = sb0.has_csum();

    let mut s = S {
        base,
        sb: sb0.clone(),
        bs,
        bpg,
        ipg,
        fdb,
        isz,
        itb,
        csum,
        huge: ro & RO_HUGE_FILE != 0,
        gdt,
        bbm: Vec::new(),
        ibm: Vec::new(),
        bdirty: vec![false; old_groups as usize],
        idirty: vec![false; old_groups as usize],
        dirs_added: vec![0; old_groups as usize],
        max_ino_idx: vec![None; old_groups as usize],
        old_blocks,
        new_blocks: 0,
        new_groups: 0,
        old_icount: g32(&sb0.raw, 0x00),
        new_icount: 0,
        cursor: 0,
        max_run: u64::MAX,
        moved_blocks: 0,
        rebuilt: 0,
        xattr_moved: HashMap::new(),
    };
    if s.old_icount != old_groups * ipg {
        bail!("ext4 inode count does not match its group count");
    }

    // ---- bitmaps into memory
    let hdr_old = 1 + old_gdt + rsv_old;
    let (mut used_bits, mut used_inodes) = (0u64, 0u64);
    for g in 0..old_groups {
        let d = s.desc(g).to_vec();
        let flags = g16(&d, 0x12) as u16;
        let gstart = fdb + g * bpg;
        let glen = bpg.min(old_blocks - gstart);
        let mut bm = vec![0u8; bs as usize];
        if csum && flags & cs::BG_BLOCK_UNINIT != 0 {
            if has_super(&s.sb, g) {
                for i in 0..hdr_old.min(glen) {
                    setb(&mut bm, i);
                }
            }
            for blk in [g32(&d, 0), g32(&d, 4)].into_iter().chain(g32(&d, 8)..g32(&d, 8) + itb) {
                if blk >= gstart && blk < gstart + glen {
                    setb(&mut bm, blk - gstart);
                }
            }
            for i in glen..bs * 8 {
                setb(&mut bm, i);
            }
        } else {
            ov.read_at(base + g32(&d, 0) * bs, &mut bm)?;
        }
        used_bits += ones(&bm, glen);
        let mut im = vec![0u8; bs as usize];
        if csum && flags & cs::BG_INODE_UNINIT != 0 {
            for i in ipg..bs * 8 {
                setb(&mut im, i);
            }
        } else {
            ov.read_at(base + g32(&d, 4) * bs, &mut im)?;
        }
        used_inodes += ones(&im, ipg);
        s.bbm.push(bm);
        s.ibm.push(im);
    }
    let supers = |n: u64| (0..n).filter(|&g| has_super(&s.sb, g)).count() as u64;
    let meta_old = supers(old_groups) * hdr_old + old_groups * (2 + itb);
    let data_used = used_bits.checked_sub(meta_old).context("ext4 bitmaps count fewer used blocks than its own metadata")?;

    // ---- choose the new size (whole groups)
    let slack_b = slack.div_ceil(bs).max(data_used / 50);
    let slack_i = (used_inodes / 20).max(1024);
    let mut n_new = 0;
    for n in 1..old_groups {
        let ng = n.div_ceil(dpb);
        let hdr = if resize { hdr_old } else { 1 + ng + rsv_old };
        let meta = supers(n) * hdr + n * (2 + itb);
        let cap = (n * bpg).saturating_sub(meta);
        if cap >= data_used + slack_b && n * ipg >= used_inodes + slack_i {
            n_new = n;
            break;
        }
    }
    if n_new == 0 {
        bail!("the filesystem is already about as small as it can be");
    }
    let new_gdt = n_new.div_ceil(dpb);
    let rsv_new = if resize { rsv_old + (old_gdt - new_gdt) } else { rsv_old };
    if resize && rsv_new > apb {
        bail!("too many reserved GDT blocks after shrinking");
    }
    s.new_groups = n_new;
    s.new_blocks = fdb + n_new * bpg;
    s.new_icount = n_new * ipg;
    s.cursor = fdb;
    for g in 0..n_new {
        let d = s.desc(g);
        let (bb, ib, it) = (g32(d, 0), g32(d, 4), g32(d, 8));
        if bb >= s.new_blocks || ib >= s.new_blocks || it + itb > s.new_blocks {
            bail!("block group {g} keeps its metadata past the new end; not supported");
        }
    }
    for ino in [7u64, g32(&s.sb.raw, 0x280)] {
        if ino != 0 && ino > s.new_icount {
            bail!("special inode {ino} would have to move; not supported");
        }
    }

    // ---- inodes in the groups that go away: load them all before any block is reused
    let mut movers: Vec<(u64, Vec<u8>)> = Vec::new();
    for g in n_new..old_groups {
        for i in 0..ipg {
            if bit(&s.ibm[g as usize], i) {
                let ino = g * ipg + i + 1;
                let mut raw = vec![0u8; isz as usize];
                ov.read_at(s.ino_off(ino), &mut raw)?;
                movers.push((ino, raw));
            }
        }
    }
    // metadata of removed groups that flex_bg placed inside the kept area is now free
    for g in n_new..old_groups {
        let d = s.desc(g).to_vec();
        for blk in [g32(&d, 0), g32(&d, 4)].into_iter().chain(g32(&d, 8)..g32(&d, 8) + itb) {
            if blk < s.new_blocks {
                s.free(blk);
            }
        }
    }
    if !resize && new_gdt < old_gdt {
        for g in (0..n_new).filter(|&g| has_super(&sb0, g)).collect::<Vec<_>>() {
            for b in new_gdt..old_gdt {
                s.free(fdb + g * bpg + 1 + b);
            }
        }
    }
    s.cursor = fdb;

    // ---- new numbers for the movers
    let mut map: HashMap<u64, u64> = HashMap::new();
    for (old, raw) in &movers {
        let is_dir = g16(raw, 0) & 0xF000 == S_IFDIR;
        map.insert(*old, s.alloc_inode(is_dir)?);
    }

    let taken: std::collections::HashSet<u64> = map.values().copied().collect();

    // ---- move blocks of every inode; remember directories for the entry pass
    let mut dirs: Vec<(u64, bool, Vec<u8>)> = Vec::new();
    let journal_ino = g32(&s.sb.raw, 0xE0);
    let mut journal_root: Option<Vec<u8>> = None;
    for g in 0..n_new {
        for i in 0..ipg {
            let ino = g * ipg + i + 1;
            // skip slots just handed to movers (their content is written below)
            if ino == 7 || !bit(&s.ibm[g as usize], i) || taken.contains(&ino) {
                continue;
            }
            let mut raw = vec![0u8; isz as usize];
            ov.read_at(s.ino_off(ino), &mut raw)?;
            let before = raw[0x28..0x28 + 60].to_vec();
            let raw = process_inode(ov, &mut s, ino, ino, raw)?;
            if ino == journal_ino && raw[0x28..0x28 + 60] != before[..] {
                journal_root = Some(raw[0x28..0x28 + 60].to_vec());
            }
            if g16(&raw, 0) & 0xF000 == S_IFDIR {
                dirs.push((ino, false, raw));
            }
        }
    }
    let moved_inodes = movers.len() as u64;
    for (old, raw) in movers {
        let new = map[&old];
        let raw = process_inode(ov, &mut s, old, new, raw)?;
        if g16(&raw, 0) & 0xF000 == S_IFDIR {
            dirs.push((new, true, raw));
        }
    }

    // ---- directory entries follow renumbered inodes
    let mut dangling = 0u64;
    for (ino, renumbered, raw) in &dirs {
        if !map.is_empty() || *renumbered {
            let index_dir = g32(raw, 0x20) as u32 & FL_INDEX != 0;
            let seed = s.ino_seed(*ino, g32(raw, 0x64));
            for (lblk, pblk) in dir_blocks(ov, &s, raw, *ino)? {
                let mut b = vec![0u8; bs as usize];
                ov.read_at(base + pblk * bs, &mut b)?;
                let mut dirty = false;
                let mut o = 0usize;
                while o + 8 <= bs as usize {
                    let rec = g16(&b, o + 4) as usize;
                    if rec < 8 || o + rec > bs as usize {
                        bail!("directory {ino} block {lblk}: bad entry");
                    }
                    let e = g32(&b, o);
                    if e != 0 {
                        if let Some(&n) = map.get(&e) {
                            p32(&mut b, o, n);
                            dirty = true;
                        } else if e > s.new_icount {
                            dangling += 1;
                        }
                    }
                    o += rec;
                }
                if dirty || (*renumbered && csum) {
                    if csum {
                        dir_csum(&mut b, lblk, index_dir, seed, *ino)?;
                    }
                    ov.write_at(base + pblk * bs, &b)?;
                }
            }
        }
    }
    if dangling > 0 {
        bail!("{dangling} directory entr(y/ies) point at inodes that are not in use; run a filesystem check (fsck) on the card first");
    }

    // ---- orphan file: entries follow renumbered inodes, block checksums follow moved blocks
    let orphan_ino = g32(&s.sb.raw, 0x280);
    if orphan_ino != 0 {
        let mut raw = vec![0u8; isz as usize];
        ov.read_at(s.ino_off(orphan_ino), &mut raw)?;
        let (ex, _) = read_tree(ov, &s, &raw[0x28..0x28 + 60].to_vec(), orphan_ino)?;
        let of_seed = s.ino_seed(orphan_ino, g32(&raw, 0x64));
        let per = (bs as usize - 8) / 4;
        for e in ex {
            for k in 0..e.n {
                let pb = e.p + k;
                let mut b = vec![0u8; bs as usize];
                ov.read_at(base + pb * bs, &mut b)?;
                let mut dirty = false;
                for j in 0..per {
                    if let Some(&n) = map.get(&g32(&b, j * 4)) {
                        p32(&mut b, j * 4, n);
                        dirty = true;
                    }
                }
                if csum {
                    let c = crc32c(of_seed, &pb.to_le_bytes());
                    let c = crc32c(c, &b[..per * 4]) as u64;
                    if g32(&b, bs as usize - 4) != c {
                        p32(&mut b, bs as usize - 4, c);
                        dirty = true;
                    }
                }
                if dirty {
                    ov.write_at(base + pb * bs, &b)?;
                }
            }
        }
    }

    // ---- resize inode: the GDT's freed tail becomes reserved; dropped backups leave it
    let backups: Vec<u64> = (1..n_new).filter(|&g| has_super(&s.sb, g)).collect();
    if resize {
        let off7 = s.ino_off(7);
        let mut inode = vec![0u8; isz as usize];
        ov.read_at(off7, &mut inode)?;
        let dind_blk = g32(&inode, 0x28 + 13 * 4);
        if dind_blk == 0 || dind_blk >= s.new_blocks {
            bail!("resize inode layout not as expected");
        }
        let mut dind = vec![0u8; bs as usize];
        ov.read_at(base + dind_blk * bs, &mut dind)?;
        for j in 0..rsv_old {
            let blk = fdb + 1 + old_gdt + j;
            let idx = ((old_gdt + j) % apb) as usize * 4;
            if g32(&dind, idx) != blk {
                bail!("resize inode layout not as expected (reserved block {blk})");
            }
            let mut ind = vec![0u8; bs as usize];
            ov.read_at(base + blk * bs, &mut ind)?;
            for k in backups.len()..apb as usize {
                p32(&mut ind, k * 4, 0);
            }
            ov.write_at(base + blk * bs, &ind)?;
        }
        for b in new_gdt..old_gdt {
            let blk = fdb + 1 + b;
            p32(&mut dind, ((b % apb) * 4) as usize, blk);
            let mut ind = vec![0u8; bs as usize];
            for (k, &bg) in backups.iter().enumerate() {
                p32(&mut ind, k * 4, fdb + bg * bpg + 1 + b);
            }
            ov.write_at(base + blk * bs, &ind)?;
        }
        ov.write_at(base + dind_blk * bs, &dind)?;
        p32(&mut inode, 0x1C, (1 + rsv_new * (1 + backups.len() as u64)) * (bs / 512));
        if csum {
            cs::set_inode_csum(&s.sb, 7, &mut inode);
        }
        ov.write_at(off7, &inode)?;
    }

    // ---- bitmaps and descriptors
    let mut ngdt = s.gdt[..n_new as usize * 32].to_vec();
    ngdt.resize((new_gdt * bs) as usize, 0);
    let (mut free_b, mut free_i) = (0u64, 0u64);
    for g in 0..n_new as usize {
        let d = &mut ngdt[g * 32..g * 32 + 32];
        let mut flags = g16(d, 0x12) as u16;
        if s.bdirty[g] {
            flags &= !cs::BG_BLOCK_UNINIT;
            let f = bpg - ones(&s.bbm[g], bpg);
            p16(d, 0x0C, f);
            ov.write_at(base + g32(d, 0) * bs, &s.bbm[g])?;
            if csum {
                cs::set_bitmap_csums(&s.sb, d, Some(cs::block_bitmap_csum(&s.sb, &s.bbm[g])), None);
            }
        }
        if s.idirty[g] {
            flags &= !cs::BG_INODE_UNINIT;
            p16(d, 0x0E, ipg - ones(&s.ibm[g], ipg));
            p16(d, 0x10, g16(d, 0x10) + s.dirs_added[g]);
            if let Some(m) = s.max_ino_idx[g] {
                let unused = g16(d, 0x1C).min(ipg - m - 1);
                p16(d, 0x1C, unused);
            }
            ov.write_at(base + g32(d, 4) * bs, &s.ibm[g])?;
            if csum {
                cs::set_bitmap_csums(&s.sb, d, None, Some(cs::inode_bitmap_csum(&s.sb, &s.ibm[g])));
            }
        }
        p16(d, 0x12, flags as u64);
        free_b += g16(d, 0x0C);
        free_i += g16(d, 0x0E);
        if csum {
            let c = cs::gd_csum(&s.sb, g as u32, d);
            p16(d, 0x1E, c as u64);
        }
    }

    // ---- superblock and every kept copy
    let mut sb = s.sb.clone();
    let r_old = g32(&sb.raw, 0x08);
    p32(&mut sb.raw, 0x00, s.new_icount);
    p32(&mut sb.raw, 0x04, s.new_blocks);
    p32(&mut sb.raw, 0x08, (r_old as u128 * s.new_blocks as u128 / old_blocks as u128) as u64);
    p32(&mut sb.raw, 0x0C, free_b);
    p32(&mut sb.raw, 0x10, free_i);
    p16(&mut sb.raw, 0xCE, rsv_new);
    p32(&mut sb.raw, 0x248, 0); // s_overhead_clusters: let the kernel recompute
    if let Some(root) = journal_root {
        if sb.raw[0xFD] == 1 {
            sb.raw[0x10C..0x10C + 60].copy_from_slice(&root);
        }
    }
    for g in std::iter::once(0).chain(backups.iter().copied()) {
        let mut copy = sb.clone();
        p16(&mut copy.raw, 0x5A, g);
        if csum {
            copy.set_csum();
        }
        let gstart = fdb + g * bpg;
        let sb_off = if g == 0 { base + 1024 } else { base + gstart * bs };
        ov.write_at(sb_off, &copy.raw)?;
        ov.write_at(base + (gstart + 1) * bs, &ngdt)?;
    }

    Ok(ShrinkResult {
        old_blocks,
        new_blocks: s.new_blocks,
        old_groups,
        new_groups: n_new,
        block_size: bs,
        moved_blocks: s.moved_blocks,
        moved_inodes,
        rebuilt_trees: s.rebuilt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A dx root whose unused entry space still holds the old leaf checksum tail (left over
    /// from before the directory was indexed) must get the dx checksum, not a leaf one.
    #[test]
    fn dx_root_with_stale_leaf_tail() {
        let bs = 4096usize;
        let mut b = vec![0u8; bs];
        p32(&mut b, 0, 2); // '.'
        p16(&mut b, 4, 12);
        b[6] = 1;
        b[8] = b'.';
        p32(&mut b, 12, 2); // '..'
        p16(&mut b, 16, (bs - 12) as u64);
        b[18] = 2;
        b[20] = b'.';
        b[21] = b'.';
        b[29] = 8; // dx_root_info.info_length
        let co = 32;
        let limit = (bs - co - 8) / 8;
        p16(&mut b, co, limit as u64);
        p16(&mut b, co + 2, 3);
        // stale leaf tail at bs-12: inode 0, rec_len 12, name_len 0, type 0xDE
        p16(&mut b, bs - 8, 12);
        b[bs - 5] = 0xDE;
        let seed = 0x1234_5678;
        dir_csum(&mut b, 0, true, seed, 42).unwrap();
        let tail = co + limit * 8;
        let mut c = crc32c(seed, &b[..co + 3 * 8]);
        c = crc32c(c, &b[tail..tail + 4]);
        c = crc32c(c, &[0u8; 4]);
        assert_eq!(g32(&b, tail + 4), c as u64);
    }

    /// Shrink a filesystem file into a new file, for checking with e2fsck:
    /// SDCU_SHRINK_FS=<in> SDCU_SHRINK_OUT=<out> [SDCU_SHRINK_SLACK_MB=<n>]
    #[test]
    #[ignore]
    fn shrink_fs_file() {
        let (Ok(inp), Ok(out)) = (std::env::var("SDCU_SHRINK_FS"), std::env::var("SDCU_SHRINK_OUT")) else { return };
        let slack: u64 = std::env::var("SDCU_SHRINK_SLACK_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(64) << 20;
        let mut dev = crate::device::FileDev::open(std::path::Path::new(&inp)).unwrap();
        let sz = dev.size();
        let mut ov = Overlay::new(&mut dev);
        if let Some(r) = crate::fs::jbd2::plan_replay(&mut ov, 0, sz).unwrap() {
            for (o, d) in &r.writes {
                ov.write_at(*o, d).unwrap();
            }
            eprintln!("journal replayed: {} transactions", r.transactions);
        }
        let t = std::time::Instant::now();
        let r = shrink(&mut ov, 0, slack).unwrap();
        eprintln!("{} [{} trees rebuilt, {} MB overlay, {:.1}s]", r.summary(), r.rebuilt_trees, ov.dirty_bytes() >> 20, t.elapsed().as_secs_f64());
        let bad = crate::fs::ext4grow::check(&mut ov, 0).unwrap();
        let mut f = std::io::BufWriter::new(std::fs::File::create(&out).unwrap());
        let mut buf = vec![0u8; 4 << 20];
        let mut off = 0;
        while off < r.new_size() {
            let n = (buf.len() as u64).min(r.new_size() - off) as usize;
            ov.read_at(off, &mut buf[..n]).unwrap();
            f.write_all(&buf[..n]).unwrap();
            off += n as u64;
        }
        f.flush().unwrap();
        assert!(bad.is_empty(), "{bad:?}");
    }
}
