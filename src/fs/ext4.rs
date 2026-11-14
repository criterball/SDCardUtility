//! Read-only ext2/3/4: block-usage map from group bitmaps, label, and small file reads
//! (enough to read /etc/os-release, following symlinks).

use crate::device::BlockDev;
use crate::util::{le16, le32, Ranges};
use anyhow::{bail, Result};

const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const RO_SPARSE_SUPER: u32 = 0x1;
const COMPAT_HAS_JOURNAL: u32 = 0x4;
const BG_BLOCK_UNINIT: u16 = 0x2;
const INODE_EXTENTS_FL: u32 = 0x80000;
const INODE_INLINE_FL: u32 = 0x1000_0000;

pub struct Group {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub flags: u16,
    #[allow(dead_code)] // for v0.4 shrink
    pub free_blocks: u32,
}

pub struct Ext4 {
    base: u64,
    pub bs: u64,
    pub blocks: u64,
    pub first_data_block: u64,
    pub bpg: u64,
    pub ipg: u64,
    pub inode_size: u64,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub reserved_gdt: u64,
    #[allow(dead_code)] // for v0.4 shrink
    pub free_blocks: u64,
    pub label: String,
    pub version: &'static str,
    pub needs_recovery: bool,
    pub clean: bool,
    pub groups: Vec<Group>,
}

fn is_power_of(mut n: u64, b: u64) -> bool {
    if n == 0 {
        return false;
    }
    while n % b == 0 {
        n /= b;
    }
    n == 1
}

impl Ext4 {
    pub fn open(dev: &mut dyn BlockDev, base: u64, part_size: u64) -> Result<Option<Ext4>> {
        let mut sb = [0u8; 1024];
        if part_size < 4096 {
            return Ok(None);
        }
        dev.read_at(base + 1024, &mut sb)?;
        if le16(&sb, 56) != 0xEF53 {
            return Ok(None);
        }
        let log = le32(&sb, 24);
        if log > 6 {
            bail!("ext: unsupported block size");
        }
        let bs = 1024u64 << log;
        let incompat = le32(&sb, 96);
        let blocks = le32(&sb, 4) as u64 | if incompat & INCOMPAT_64BIT != 0 { (le32(&sb, 0x150) as u64) << 32 } else { 0 };
        let free_blocks = le32(&sb, 12) as u64 | if incompat & INCOMPAT_64BIT != 0 { (le32(&sb, 0x158) as u64) << 32 } else { 0 };
        let first_data_block = le32(&sb, 20) as u64;
        let bpg = le32(&sb, 32) as u64;
        let ipg = le32(&sb, 40) as u64;
        let rev = le32(&sb, 76);
        let inode_size = if rev >= 1 { le16(&sb, 88) as u64 } else { 128 };
        let compat = le32(&sb, 92);
        let ro_compat = le32(&sb, 100);
        if bpg == 0 || ipg == 0 || blocks == 0 || blocks * bs > part_size + bs {
            bail!("ext: inconsistent superblock");
        }
        let desc_size = if incompat & INCOMPAT_64BIT != 0 { (le16(&sb, 254) as u64).max(32) } else { 32 };
        let ngroups = (blocks - first_data_block).div_ceil(bpg);
        let label = String::from_utf8_lossy(&sb[120..136]).trim_end_matches('\0').trim().to_string();
        let version = if incompat & (INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG) != 0 {
            "ext4"
        } else if compat & COMPAT_HAS_JOURNAL != 0 {
            "ext3"
        } else {
            "ext2"
        };
        let mut fs = Ext4 {
            base,
            bs,
            blocks,
            first_data_block,
            bpg,
            ipg,
            inode_size,
            compat,
            incompat,
            ro_compat,
            reserved_gdt: le16(&sb, 206) as u64,
            free_blocks,
            label,
            version,
            needs_recovery: incompat & INCOMPAT_RECOVER != 0,
            clean: le16(&sb, 58) & 1 == 1,
            groups: Vec::new(),
        };
        if incompat & INCOMPAT_META_BG != 0 {
            return Ok(Some(fs)); // groups left empty -> treated as fully used
        }
        let gdt_off = base + (first_data_block + 1) * bs;
        let mut gdt = vec![0u8; (ngroups * desc_size) as usize];
        dev.read_at(gdt_off, &mut gdt)?;
        for g in 0..ngroups as usize {
            let d = &gdt[g * desc_size as usize..(g + 1) * desc_size as usize];
            let hi = |o: usize| if desc_size >= 64 { (le32(d, o) as u64) << 32 } else { 0 };
            fs.groups.push(Group {
                block_bitmap: le32(d, 0) as u64 | hi(0x20),
                inode_bitmap: le32(d, 4) as u64 | hi(0x24),
                inode_table: le32(d, 8) as u64 | hi(0x28),
                flags: le16(d, 0x12),
                free_blocks: le16(d, 0x0C) as u32 | if desc_size >= 64 { (le16(d, 0x2C) as u32) << 16 } else { 0 },
            });
        }
        Ok(Some(fs))
    }

    pub fn group_has_super(&self, g: u64) -> bool {
        if self.ro_compat & RO_SPARSE_SUPER == 0 {
            return true;
        }
        g <= 1 || is_power_of(g, 3) || is_power_of(g, 5) || is_power_of(g, 7)
    }

    pub fn gdt_blocks(&self) -> u64 {
        let ds = if self.incompat & INCOMPAT_64BIT != 0 { 64 } else { 32 };
        (self.groups.len() as u64 * ds).div_ceil(self.bs)
    }

    pub fn itable_blocks(&self) -> u64 {
        (self.ipg * self.inode_size).div_ceil(self.bs)
    }

    /// Can the block bitmaps be trusted for a used-blocks-only copy?
    pub fn bitmaps_trusted(&self) -> Result<(), String> {
        if self.groups.is_empty() {
            return Err("meta_bg layout not supported for free-space skipping".into());
        }
        if self.needs_recovery {
            return Err("journal needs recovery (card was not cleanly shut down)".into());
        }
        if self.compat & COMPAT_HAS_JOURNAL == 0 && !self.clean {
            return Err("filesystem not cleanly unmounted".into());
        }
        Ok(())
    }

    /// Absolute byte ranges of allocated blocks (plus all metadata).
    pub fn used_ranges(&self, dev: &mut dyn BlockDev) -> Result<Ranges> {
        let mut r = Ranges::default();
        let bs = self.bs;
        let abs = |b: u64| self.base + b * bs;
        // Everything before the first group (boot block / superblock at 1024).
        r.push(self.base, abs(self.first_data_block + 1));
        let mut bitmap = vec![0u8; bs as usize];
        let itb = self.itable_blocks();
        let meta = 1 + self.gdt_blocks() + self.reserved_gdt;
        for (g, gd) in self.groups.iter().enumerate() {
            let g = g as u64;
            let gstart = self.first_data_block + g * self.bpg;
            let gcount = self.bpg.min(self.blocks - gstart);
            // metadata always kept, wherever flex_bg placed it
            r.push(abs(gd.block_bitmap), abs(gd.block_bitmap + 1));
            r.push(abs(gd.inode_bitmap), abs(gd.inode_bitmap + 1));
            r.push(abs(gd.inode_table), abs(gd.inode_table + itb));
            if gd.flags & BG_BLOCK_UNINIT != 0 {
                if self.group_has_super(g) {
                    r.push(abs(gstart), abs(gstart + meta.min(gcount)));
                }
                continue;
            }
            dev.read_at(abs(gd.block_bitmap), &mut bitmap)?;
            let mut run: Option<u64> = None;
            for i in 0..gcount {
                let used = bitmap[(i / 8) as usize] & (1 << (i % 8)) != 0;
                match (used, run) {
                    (true, None) => run = Some(i),
                    (false, Some(s)) => {
                        r.push(abs(gstart + s), abs(gstart + i));
                        run = None;
                    }
                    _ => {}
                }
            }
            if let Some(s) = run {
                r.push(abs(gstart + s), abs(gstart + gcount));
            }
        }
        r.normalize(0);
        Ok(r)
    }

    // ------------------------------------------------------------ file access

    fn read_inode(&self, dev: &mut dyn BlockDev, ino: u64) -> Result<Vec<u8>> {
        if ino == 0 || self.groups.is_empty() {
            bail!("bad inode");
        }
        let g = ((ino - 1) / self.ipg) as usize;
        let idx = (ino - 1) % self.ipg;
        let gd = self.groups.get(g).ok_or_else(|| anyhow::anyhow!("inode out of range"))?;
        let mut b = vec![0u8; self.inode_size.max(128) as usize];
        dev.read_at(self.base + gd.inode_table * self.bs + idx * self.inode_size, &mut b)?;
        Ok(b)
    }

    /// Block map of an extent-mapped inode: Vec<(logical, physical, len)>, sorted.
    pub fn block_map(&self, dev: &mut dyn BlockDev, ino: u64) -> Result<Vec<(u64, u64, u64)>> {
        let inode = self.read_inode(dev, ino)?;
        if le32(&inode, 0x20) & INODE_EXTENTS_FL == 0 {
            bail!("inode {ino} is not extent-mapped");
        }
        let mut map = Vec::new();
        self.extents(dev, &inode[0x28..0x28 + 60], 0, &mut map)?;
        map.sort_unstable();
        Ok(map)
    }

    /// Map logical file blocks to physical blocks: Vec<(logical, physical, len)>.
    fn extents(&self, dev: &mut dyn BlockDev, node: &[u8], depth_guard: u32, out: &mut Vec<(u64, u64, u64)>) -> Result<()> {
        if le16(node, 0) != 0xF30A || depth_guard > 8 {
            bail!("bad extent header");
        }
        let n = le16(node, 2) as usize;
        let depth = le16(node, 6);
        for i in 0..n {
            let e = &node[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let mut len = le16(e, 4) as u64;
                if len > 32768 {
                    len -= 32768; // uninitialized extent: reads as zeros, still mapped
                }
                let start = ((le16(e, 6) as u64) << 32) | le32(e, 8) as u64;
                out.push((le32(e, 0) as u64, start, len));
            } else {
                let leaf = ((le16(e, 8) as u64) << 32) | le32(e, 4) as u64;
                let mut b = vec![0u8; self.bs as usize];
                dev.read_at(self.base + leaf * self.bs, &mut b)?;
                self.extents(dev, &b, depth_guard + 1, out)?;
            }
        }
        Ok(())
    }

    fn read_inode_data(&self, dev: &mut dyn BlockDev, inode: &[u8], limit: u64) -> Result<Vec<u8>> {
        let size = (le32(inode, 4) as u64 | (le32(inode, 0x6C) as u64) << 32).min(limit);
        let flags = le32(inode, 0x20);
        let iblock = &inode[0x28..0x28 + 60];
        if flags & INODE_INLINE_FL != 0 {
            return Ok(iblock[..(size as usize).min(60)].to_vec());
        }
        let mut map = Vec::new();
        if flags & INODE_EXTENTS_FL != 0 {
            self.extents(dev, iblock, 0, &mut map)?;
        } else {
            // ext2/3 direct blocks + single indirect (enough for small files/dirs)
            for i in 0..12 {
                let b = le32(iblock, i * 4) as u64;
                if b != 0 {
                    map.push((i as u64, b, 1));
                }
            }
            let ind = le32(iblock, 48) as u64;
            if ind != 0 {
                let mut b = vec![0u8; self.bs as usize];
                dev.read_at(self.base + ind * self.bs, &mut b)?;
                for (k, c) in b.chunks_exact(4).enumerate() {
                    let p = le32(c, 0) as u64;
                    if p != 0 {
                        map.push((12 + k as u64, p, 1));
                    }
                }
            }
        }
        let mut out = vec![0u8; size as usize];
        for (lblk, pblk, len) in map {
            for k in 0..len {
                let off = (lblk + k) * self.bs;
                if off >= size {
                    break;
                }
                let n = (size - off).min(self.bs) as usize;
                dev.read_at(self.base + (pblk + k) * self.bs, &mut out[off as usize..off as usize + n])?;
            }
        }
        Ok(out)
    }

    fn lookup(&self, dev: &mut dyn BlockDev, dir_ino: u64, name: &str) -> Result<Option<u64>> {
        let inode = self.read_inode(dev, dir_ino)?;
        let data = self.read_inode_data(dev, &inode, 16 << 20)?;
        let mut o = 0usize;
        while o + 8 <= data.len() {
            let ino = le32(&data, o) as u64;
            let rec = le16(&data, o + 4) as usize;
            let nlen = data[o + 6] as usize;
            if rec < 8 {
                break;
            }
            if ino != 0 && o + 8 + nlen <= data.len() && &data[o + 8..o + 8 + nlen] == name.as_bytes() {
                return Ok(Some(ino));
            }
            o += rec;
        }
        Ok(None)
    }

    /// Self-check: walk every in-use inode and verify all of its blocks (data, extent-tree
    /// nodes, xattr blocks) lie inside `used`. Returns (inodes checked, blocks checked, misses).
    pub fn verify_used_map(&self, dev: &mut dyn BlockDev, used: &crate::util::Ranges) -> Result<(u64, u64, Vec<String>)> {
        let mut misses = Vec::new();
        let (mut ninodes, mut nblocks) = (0u64, 0u64);
        let mut ibm = vec![0u8; self.bs as usize];
        let abs = |b: u64| self.base + b * self.bs;
        for (g, gd) in self.groups.iter().enumerate() {
            if gd.flags & 0x1 != 0 {
                continue; // INODE_UNINIT: no inodes in use
            }
            dev.read_at(abs(gd.inode_bitmap), &mut ibm)?;
            for i in 0..self.ipg {
                if ibm[(i / 8) as usize] & (1 << (i % 8)) == 0 {
                    continue;
                }
                let ino = g as u64 * self.ipg + i + 1;
                let inode = self.read_inode(dev, ino)?;
                if le16(&inode, 0x1A) == 0 {
                    continue; // links_count 0: deleted / reserved
                }
                ninodes += 1;
                let mut runs: Vec<(u64, u64)> = Vec::new();
                let acl = le32(&inode, 0x68) as u64 | (le16(&inode, 0x76) as u64) << 32;
                if acl != 0 {
                    runs.push((acl, 1));
                }
                let flags = le32(&inode, 0x20);
                let mode = le16(&inode, 0) & 0xF000;
                let fast_link = mode == 0xA000 && le32(&inode, 4) < 60 && flags & INODE_EXTENTS_FL == 0;
                if flags & INODE_EXTENTS_FL != 0 && flags & INODE_INLINE_FL == 0 {
                    self.extent_runs(dev, &inode[0x28..0x28 + 60], 0, &mut runs)?;
                } else if flags & INODE_INLINE_FL == 0 && !fast_link {
                    for k in 0..15 {
                        let b = le32(&inode, 0x28 + k * 4) as u64;
                        if b != 0 {
                            runs.push((b, 1)); // direct + top-level indirect pointers
                        }
                    }
                }
                for (start, len) in runs {
                    nblocks += len;
                    let (s, e) = (abs(start), abs(start + len));
                    // every byte of the run must be covered
                    let i0 = used.0.partition_point(|&(_, re)| re <= s);
                    let mut pos = s;
                    for &(rs, re) in &used.0[i0..] {
                        if rs > pos || pos >= e {
                            break;
                        }
                        pos = pos.max(re);
                    }
                    if pos < e && misses.len() < 20 {
                        misses.push(format!("inode {ino}: blocks {start}+{len} not in used map"));
                    }
                }
            }
        }
        Ok((ninodes, nblocks, misses))
    }

    /// Physical block runs of an extent tree, including the tree's own index/leaf blocks.
    fn extent_runs(&self, dev: &mut dyn BlockDev, node: &[u8], depth_guard: u32, out: &mut Vec<(u64, u64)>) -> Result<()> {
        if le16(node, 0) != 0xF30A || depth_guard > 8 {
            bail!("bad extent header");
        }
        let n = le16(node, 2) as usize;
        let depth = le16(node, 6);
        for i in 0..n {
            let e = &node[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let mut len = le16(e, 4) as u64;
                if len > 32768 {
                    len -= 32768;
                }
                out.push((((le16(e, 6) as u64) << 32) | le32(e, 8) as u64, len));
            } else {
                let leaf = ((le16(e, 8) as u64) << 32) | le32(e, 4) as u64;
                out.push((leaf, 1));
                let mut b = vec![0u8; self.bs as usize];
                dev.read_at(self.base + leaf * self.bs, &mut b)?;
                self.extent_runs(dev, &b, depth_guard + 1, out)?;
            }
        }
        Ok(())
    }

    /// Read a file by absolute path, following symlinks.
    pub fn read_path(&self, dev: &mut dyn BlockDev, path: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let mut parts: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
        parts.reverse();
        let mut stack: Vec<u64> = vec![2];
        let mut hops = 0;
        while let Some(comp) = parts.pop() {
            let cur = *stack.last().unwrap();
            match comp.as_str() {
                "." => continue,
                ".." => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    continue;
                }
                _ => {}
            }
            let Some(ino) = self.lookup(dev, cur, &comp)? else { return Ok(None) };
            let inode = self.read_inode(dev, ino)?;
            let mode = le16(&inode, 0) & 0xF000;
            if mode == 0xA000 {
                hops += 1;
                if hops > 8 {
                    return Ok(None);
                }
                let size = le32(&inode, 4) as usize;
                let flags = le32(&inode, 0x20);
                let target = if size < 60 && flags & (INODE_EXTENTS_FL | INODE_INLINE_FL) == 0 {
                    inode[0x28..0x28 + size].to_vec()
                } else {
                    self.read_inode_data(dev, &inode, 4096)?
                };
                let t = String::from_utf8_lossy(&target).to_string();
                if t.starts_with('/') {
                    stack.truncate(1);
                }
                for c in t.split('/').filter(|s| !s.is_empty()).rev() {
                    parts.push(c.to_string());
                }
                continue;
            }
            if parts.is_empty() {
                return Ok(if mode == 0x8000 { Some(self.read_inode_data(dev, &inode, limit)?) } else { None });
            }
            stack.push(ino);
        }
        Ok(None)
    }
}
