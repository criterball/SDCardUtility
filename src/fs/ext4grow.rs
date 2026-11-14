//! Offline ext4 grow: extend an unmounted, clean ext4 filesystem to fill a larger
//! partition (used after restoring an image to a bigger card).
//!
//! Written from the ext4 on-disk format documentation. Design informed by
//! go-filesystems/ext4 Grow() (BSD-3-Clause) and resize2fs (GPL, read for
//! reference only); no code copied from either.
//!
//! What it does, in order:
//! 1. the partial last group gets its new blocks (bitmap padding bits cleared);
//! 2. new block groups are added, each with its own bitmaps and a zeroed inode table
//!    (legal with or without flex_bg), plus backup superblock / GDT / reserved-GDT in
//!    sparse_super groups;
//! 3. the group descriptor table may grow into the reserved GDT blocks; the resize
//!    inode (7) is updated to match and extended for the new backup groups;
//! 4. superblock counts are updated and every superblock/GDT copy rewritten with
//!    fresh checksums.
//!
//! Only plans the writes; nothing touches the device here.

use super::ext4csum::{self as cs, Sb};
use crate::device::BlockDev;
use anyhow::{bail, Result};

const COMPAT_RESIZE_INODE: u32 = 0x10;
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_64BIT: u32 = 0x80;
const RO_SPARSE_SUPER: u32 = 0x1;
const RO_GDT_CSUM: u32 = 0x10;
const RO_BIGALLOC: u32 = 0x200;
const RO_METADATA_CSUM: u32 = 0x400;
const RO_ORPHAN_PRESENT: u32 = 0x10000;
const COMPAT_SPARSE_SUPER2: u32 = 0x200;
const BG_ITABLE_ZEROED: u16 = 0x4;

/// One planned write: data at an absolute byte offset, or a run of zeros.
#[derive(Debug)]
pub enum W {
    Data(u64, Vec<u8>),
    Zero(u64, u64),
}

pub struct GrowPlan {
    pub writes: Vec<W>,
    pub old_blocks: u64,
    pub new_blocks: u64,
    pub old_groups: u64,
    pub new_groups: u64,
    pub block_size: u64,
}

impl GrowPlan {
    pub fn summary(&self) -> String {
        format!(
            "ext4 grown from {} to {} ({} -> {} block groups)",
            crate::util::human(self.old_blocks * self.block_size),
            crate::util::human(self.new_blocks * self.block_size),
            self.old_groups,
            self.new_groups
        )
    }
    pub fn bytes(&self) -> u64 {
        self.writes.iter().map(|w| match w {
            W::Data(_, d) => d.len() as u64,
            W::Zero(_, n) => *n,
        }).sum()
    }
}

fn get16(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn get32(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn put16(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 4].copy_from_slice(&(v as u32).to_le_bytes());
}

fn is_power_of(mut n: u64, b: u64) -> bool {
    while n > 1 && n % b == 0 {
        n /= b;
    }
    n == 1
}

/// Groups that hold a backup superblock + GDT (sparse_super: 0, 1, powers of 3, 5, 7).
pub fn has_super(sb: &Sb, g: u64) -> bool {
    if sb.ro_compat() & RO_SPARSE_SUPER == 0 {
        return true;
    }
    g == 0 || g == 1 || is_power_of(g, 3) || is_power_of(g, 5) || is_power_of(g, 7)
}

/// Descriptor field helpers (lo/hi split for 64-byte descriptors).
struct Desc<'a> {
    d: &'a mut [u8],
    big: bool,
}
impl Desc<'_> {
    fn get(&self, lo: usize, hi: usize, w32: bool) -> u64 {
        let l = if w32 { get32(self.d, lo) } else { get16(self.d, lo) };
        let h = if self.big { if w32 { get32(self.d, hi) } else { get16(self.d, hi) } } else { 0 };
        l | h << if w32 { 32 } else { 16 }
    }
    fn set(&mut self, lo: usize, hi: usize, w32: bool, v: u64) {
        if w32 {
            put32(self.d, lo, v);
            if self.big {
                put32(self.d, hi, v >> 32);
            }
        } else {
            put16(self.d, lo, v);
            if self.big {
                put16(self.d, hi, v >> 16);
            }
        }
    }
    fn block_bitmap(&self) -> u64 {
        self.get(0x00, 0x20, true)
    }
    fn free_blocks(&self) -> u64 {
        self.get(0x0C, 0x2C, false)
    }
    fn free_inodes(&self) -> u64 {
        self.get(0x0E, 0x2E, false)
    }
}

fn set_bit(b: &mut [u8], i: u64) {
    b[(i / 8) as usize] |= 1 << (i % 8);
}
fn clear_bit(b: &mut [u8], i: u64) {
    b[(i / 8) as usize] &= !(1 << (i % 8));
}

/// Plan growing the ext4 filesystem at byte `base` to fill `new_size` bytes.
pub fn plan_grow(dev: &mut dyn BlockDev, base: u64, new_size: u64) -> Result<GrowPlan> {
    let sb0 = cs::read_sb(dev, base)?;
    let (compat, incompat, ro) = (get32(&sb0.raw, 0x5C) as u32, sb0.incompat(), sb0.ro_compat());
    if get16(&sb0.raw, 0x3A) & 1 == 0 || get16(&sb0.raw, 0x3A) & 2 != 0 {
        bail!("ext4 was not cleanly unmounted (or has errors); not resizing it");
    }
    if incompat & INCOMPAT_RECOVER != 0 {
        bail!("the ext4 journal needs to be replayed first");
    }
    // Orphans (files deleted while open) are fine: growing never touches those inodes,
    // and the kernel finishes deleting them at the next mount as usual.
    let _ = ro & RO_ORPHAN_PRESENT;
    if incompat & INCOMPAT_META_BG != 0 || ro & RO_BIGALLOC != 0 || compat & COMPAT_SPARSE_SUPER2 != 0 {
        bail!("this ext4 layout (meta_bg / bigalloc / sparse_super2) is not supported for resizing");
    }
    if incompat & INCOMPAT_64BIT != 0 {
        bail!("64-bit ext4 is not supported for resizing yet");
    }
    if ro & RO_GDT_CSUM != 0 && ro & RO_METADATA_CSUM == 0 {
        bail!("ext4 with the old uninit_bg checksums is not supported for resizing yet");
    }
    let csum = sb0.has_csum();
    let bs = sb0.block_size();
    let bpg = sb0.bpg();
    let ipg = sb0.ipg();
    let fdb = sb0.first_data_block();
    let ds = sb0.desc_size();
    let isz = sb0.inode_size() as u64;
    let itb = (ipg * isz).div_ceil(bs);
    let dpb = bs / ds as u64;
    let apb = bs / 4; // block addresses per block
    let old_blocks = sb0.blocks();
    let old_groups = sb0.groups();
    let old_gdt = old_groups.div_ceil(dpb);
    let rsv_old = get16(&sb0.raw, 0xCE);

    let mut new_blocks = (new_size / bs).min(u32::MAX as u64);
    if new_blocks <= old_blocks {
        bail!("the partition is not larger than the filesystem; nothing to grow");
    }
    // Drop a final group too small to hold its own metadata (+ a little room).
    let (mut new_groups, mut new_gdt);
    loop {
        new_groups = (new_blocks - fdb).div_ceil(bpg);
        new_gdt = new_groups.div_ceil(dpb);
        let last = new_groups - 1;
        if last >= old_groups {
            let last_len = new_blocks - (fdb + last * bpg);
            let hdr = if has_super(&sb0, last) { 1 + new_gdt + rsv_old.saturating_sub(new_gdt - old_gdt) } else { 0 };
            if last_len < hdr + 2 + itb + 64 {
                new_blocks = fdb + last * bpg;
                continue;
            }
        }
        break;
    }
    if new_blocks <= old_blocks {
        bail!("too little extra space to add a block group");
    }
    let extra = new_gdt - old_gdt;
    if extra > 0 && (compat & COMPAT_RESIZE_INODE == 0 || extra > rsv_old) {
        bail!("the group descriptor table would need {extra} more block(s) but only {rsv_old} are reserved");
    }
    let rsv_new = rsv_old - extra;

    let mut sb = sb0.clone();
    let mut gdt = cs::read_gdt(dev, base, &sb0)?;
    gdt.resize((new_gdt * bs) as usize, 0);
    let mut writes: Vec<W> = Vec::new();

    // 1. the old last group gets the blocks that now exist past its old end
    let lg = old_groups - 1;
    let lg_start = fdb + lg * bpg;
    let (old_len, new_len) = (old_blocks - lg_start, (new_blocks - lg_start).min(bpg));
    if new_len > old_len {
        let d = &mut gdt[lg as usize * ds..(lg as usize + 1) * ds];
        if get16(d, 0x12) as u16 & cs::BG_BLOCK_UNINIT != 0 {
            bail!("last block group has an uninitialised bitmap; not supported");
        }
        let mut desc = Desc { d, big: ds >= 64 };
        let bb = desc.block_bitmap();
        let mut bm = vec![0u8; bs as usize];
        dev.read_at(base + bb * bs, &mut bm)?;
        for i in old_len..new_len {
            clear_bit(&mut bm, i);
        }
        let free = desc.free_blocks() + (new_len - old_len);
        desc.set(0x0C, 0x2C, false, free);
        if csum {
            cs::set_bitmap_csums(&sb, d, Some(cs::block_bitmap_csum(&sb, &bm)), None);
        }
        writes.push(W::Data(base + bb * bs, bm));
    }

    // 2. new groups
    let flags_new = cs::BG_INODE_UNINIT | BG_ITABLE_ZEROED;
    for g in old_groups..new_groups {
        let gstart = fdb + g * bpg;
        let glen = (new_blocks - gstart).min(bpg);
        let hdr = if has_super(&sb, g) { 1 + new_gdt + rsv_new } else { 0 };
        let (bb, ib, it) = (gstart + hdr, gstart + hdr + 1, gstart + hdr + 2);
        let used = hdr + 2 + itb;
        if used > glen {
            bail!("internal error: group {g} too small for its metadata");
        }
        let mut bbm = vec![0u8; bs as usize];
        for i in 0..used {
            set_bit(&mut bbm, i);
        }
        for i in glen..bs * 8 {
            set_bit(&mut bbm, i);
        }
        let mut ibm = vec![0u8; bs as usize];
        for i in ipg..bs * 8 {
            set_bit(&mut ibm, i);
        }
        let d = &mut gdt[g as usize * ds..(g as usize + 1) * ds];
        d.fill(0);
        let mut desc = Desc { d, big: ds >= 64 };
        desc.set(0x00, 0x20, true, bb);
        desc.set(0x04, 0x24, true, ib);
        desc.set(0x08, 0x28, true, it);
        desc.set(0x0C, 0x2C, false, glen - used);
        desc.set(0x0E, 0x2E, false, ipg);
        desc.set(0x1C, 0x32, false, ipg); // itable_unused
        put16(d, 0x12, flags_new as u64);
        if csum {
            cs::set_bitmap_csums(&sb, d, Some(cs::block_bitmap_csum(&sb, &bbm)), Some(cs::inode_bitmap_csum(&sb, &ibm)));
        }
        writes.push(W::Data(base + bb * bs, bbm));
        writes.push(W::Data(base + ib * bs, ibm));
        writes.push(W::Zero(base + it * bs, itb * bs));
        if hdr > 0 && rsv_new > 0 {
            // backup copies of the reserved GDT blocks: content is not used, keep them clean
            writes.push(W::Zero(base + (gstart + 1 + new_gdt) * bs, rsv_new * bs));
        }
    }

    // 3. resize inode: converted reserved blocks leave it, new backup groups join it
    if compat & COMPAT_RESIZE_INODE != 0 {
        let (ioff, mut inode) = cs::read_inode(dev, base, &sb0, &gdt, 7)?;
        let dind_blk = get32(&inode, 0x28 + 13 * 4);
        if dind_blk == 0 {
            bail!("resize inode has no double-indirect block");
        }
        let mut dind = vec![0u8; bs as usize];
        dev.read_at(base + dind_blk * bs, &mut dind)?;
        for i in 0..extra {
            let idx = ((old_gdt + i) % apb) as usize * 4;
            let want = fdb + 1 + old_gdt + i;
            if get32(&dind, idx) != want {
                bail!("resize inode layout not as expected (slot {} = {}, expected {want})", old_gdt + i, get32(&dind, idx));
            }
            put32(&mut dind, idx, 0);
        }
        let backups: Vec<u64> = (1..new_groups).filter(|&g| has_super(&sb, g)).collect();
        let old_backups = backups.iter().filter(|&&g| g < old_groups).count();
        if backups.len() as u64 > apb {
            bail!("too many backup groups for the resize inode");
        }
        for j in 0..rsv_new {
            let blk = fdb + 1 + new_gdt + j;
            let idx = ((new_gdt + j) % apb) as usize * 4;
            if get32(&dind, idx) != blk {
                bail!("resize inode layout not as expected (reserved block {blk})");
            }
            let mut ind = vec![0u8; bs as usize];
            dev.read_at(base + blk * bs, &mut ind)?;
            for (k, &bg) in backups.iter().enumerate() {
                let want = fdb + bg * bpg + 1 + new_gdt + j;
                if k < old_backups {
                    if get32(&ind, k * 4) != want {
                        bail!("resize inode backup list not as expected (group {bg})");
                    }
                } else {
                    put32(&mut ind, k * 4, want);
                }
            }
            writes.push(W::Data(base + blk * bs, ind));
        }
        writes.push(W::Data(base + dind_blk * bs, dind));
        let sectors = (1 + rsv_new * (1 + backups.len() as u64)) * (bs / 512);
        put32(&mut inode, 0x1C, sectors);
        if csum {
            cs::set_inode_csum(&sb, 7, &mut inode);
        }
        writes.push(W::Data(ioff, inode));
    }

    // 3b. Inodes waiting for orphan processing carry the marker i_dtime == s_inodes_count
    // (deleted, links 0). Old orphan-list code reads any i_dtime below the inode count as a
    // "next orphan" pointer, so the marker must follow the new count. Not every marked inode
    // is still listed in the orphan file, so scan the used part of every old inode table.
    // A real deletion time can never be this small, so nothing else is touched.
    let (old_icount, new_icount) = (get32(&sb0.raw, 0x00), new_groups * ipg);
    if old_icount != new_icount {
        let mut table = vec![0u8; (itb * bs) as usize];
        for g in 0..old_groups as usize {
            let d = &gdt[g * ds..(g + 1) * ds];
            let flags = get16(d, 0x12);
            if csum && flags & 1 != 0 {
                continue; // INODE_UNINIT: no inodes in use
            }
            let unused = if csum { get16(d, 0x1C) | if ds >= 64 { get16(d, 0x32) << 16 } else { 0 } } else { 0 };
            let used = ipg.saturating_sub(unused);
            if used == 0 {
                continue;
            }
            let it = get32(d, 0x08) | if ds >= 64 { get32(d, 0x28) << 32 } else { 0 };
            let len = (used * isz) as usize;
            let off0 = base + it * bs;
            dev.read_at(off0, &mut table[..len.div_ceil(512) * 512])?;
            for k in 0..used as usize {
                let raw = &table[k * isz as usize..(k + 1) * isz as usize];
                if get32(raw, 0x14) == old_icount && get16(raw, 0x1A) == 0 {
                    let ino = (g as u64 * ipg + k as u64 + 1) as u32;
                    let mut inode = raw.to_vec();
                    put32(&mut inode, 0x14, new_icount);
                    if csum {
                        cs::set_inode_csum(&sb0, ino, &mut inode);
                    }
                    writes.push(W::Data(off0 + k as u64 * isz, inode));
                }
            }
        }
    }

    // 4. superblock counts
    let (mut free_b, mut free_i) = (0u64, 0u64);
    for g in 0..new_groups as usize {
        let d = &mut gdt[g * ds..(g + 1) * ds];
        let desc = Desc { d, big: ds >= 64 };
        free_b += desc.free_blocks();
        free_i += desc.free_inodes();
    }
    let r_old = get32(&sb.raw, 0x08);
    put32(&mut sb.raw, 0x04, new_blocks);
    put32(&mut sb.raw, 0x08, (r_old as u128 * new_blocks as u128 / old_blocks as u128) as u64);
    put32(&mut sb.raw, 0x0C, free_b);
    put32(&mut sb.raw, 0x00, new_groups * ipg);
    put32(&mut sb.raw, 0x10, free_i);
    put16(&mut sb.raw, 0xCE, rsv_new);
    // descriptor checksums last (they cover every field set above)
    if csum {
        for g in 0..new_groups as usize {
            let c = cs::gd_csum(&sb, g as u32, &gdt[g * ds..(g + 1) * ds]);
            put16(&mut gdt[g * ds..(g + 1) * ds], 0x1E, c as u64);
        }
    }

    // 5. primary + backup superblocks and GDTs
    let mut primary = sb.clone();
    put16(&mut primary.raw, 0x5A, 0);
    if csum {
        primary.set_csum();
    }
    writes.push(W::Data(base + 1024, primary.raw.clone()));
    writes.push(W::Data(base + (fdb + 1) * bs, gdt.clone()));
    for g in (1..new_groups).filter(|&g| has_super(&sb, g)) {
        let gstart = fdb + g * bpg;
        let mut copy = sb.clone();
        put16(&mut copy.raw, 0x5A, g);
        if csum {
            copy.set_csum();
        }
        let mut blk = vec![0u8; bs as usize];
        blk[..1024].copy_from_slice(&copy.raw);
        writes.push(W::Data(base + gstart * bs, blk));
        writes.push(W::Data(base + (gstart + 1) * bs, gdt.clone()));
    }
    Ok(GrowPlan { writes, old_blocks, new_blocks, old_groups, new_groups, block_size: bs })
}

/// Apply a plan through a write callback (offset, bytes). Zero runs go in 1 MiB pieces.
pub fn apply(plan: &GrowPlan, w: &mut dyn FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
    let zeros = vec![0u8; 1 << 20];
    for x in &plan.writes {
        match x {
            W::Data(o, d) => w(*o, d)?,
            W::Zero(o, n) => {
                let mut done = 0;
                while done < *n {
                    let k = (zeros.len() as u64).min(n - done);
                    w(o + done, &zeros[..k as usize])?;
                    done += k;
                }
            }
        }
    }
    Ok(())
}

/// Structural self-check after a grow: bitmap free counts vs descriptors vs superblock,
/// every checksum, and backup superblocks. Returns problems (empty = consistent).
pub fn check(dev: &mut dyn BlockDev, base: u64) -> Result<Vec<String>> {
    let mut bad = cs::verify(dev, base)?;
    let sb = cs::read_sb(dev, base)?;
    let gdt = cs::read_gdt(dev, base, &sb)?;
    let (bs, bpg, ipg, fdb, ds) = (sb.block_size(), sb.bpg(), sb.ipg(), sb.first_data_block(), sb.desc_size());
    let blocks = sb.blocks();
    let (mut sum_b, mut sum_i) = (0u64, 0u64);
    let mut bm = vec![0u8; bs as usize];
    for g in 0..sb.groups() {
        let mut dcopy = gdt[g as usize * ds..(g as usize + 1) * ds].to_vec();
        let flags = get16(&dcopy, 0x12) as u16;
        let glen = (blocks - (fdb + g * bpg)).min(bpg);
        let desc = Desc { d: &mut dcopy, big: ds >= 64 };
        if flags & cs::BG_BLOCK_UNINIT == 0 {
            dev.read_at(base + desc.block_bitmap() * bs, &mut bm)?;
            let free = (0..glen).filter(|&i| bm[(i / 8) as usize] & (1 << (i % 8)) == 0).count() as u64;
            if free != desc.free_blocks() {
                bad.push(format!("group {g}: bitmap has {free} free blocks, descriptor says {}", desc.free_blocks()));
            }
            if (glen..bs * 8).any(|i| bm[(i / 8) as usize] & (1 << (i % 8)) == 0) {
                bad.push(format!("group {g}: block bitmap padding not set"));
            }
        }
        sum_b += desc.free_blocks();
        sum_i += desc.free_inodes();
        if desc.free_inodes() > ipg {
            bad.push(format!("group {g}: free inodes > inodes per group"));
        }
    }
    if get32(&sb.raw, 0x0C) != sum_b {
        bad.push(format!("superblock free blocks {} != sum of groups {sum_b}", get32(&sb.raw, 0x0C)));
    }
    if get32(&sb.raw, 0x10) != sum_i {
        bad.push(format!("superblock free inodes {} != sum of groups {sum_i}", get32(&sb.raw, 0x10)));
    }
    if get32(&sb.raw, 0x00) != sb.groups() * ipg {
        bad.push("inode count does not match group count".into());
    }
    for g in (1..sb.groups()).filter(|&g| has_super(&sb, g)) {
        let mut b = vec![0u8; 1024];
        dev.read_at(base + (fdb + g * bpg) * bs, &mut b)?;
        let copy = Sb { raw: b };
        if get16(&copy.raw, 0x38) != 0xEF53 || get16(&copy.raw, 0x5A) != g || copy.blocks() != blocks {
            bad.push(format!("backup superblock in group {g} missing or stale"));
        } else if sb.has_csum() && get32(&copy.raw, 0x3FC) != copy.calc_csum() as u64 {
            bad.push(format!("backup superblock in group {g} checksum"));
        }
        // Backup GDTs are not kept current by the kernel (free counts go stale), so only
        // the fixed fields must match: bitmap and inode-table locations.
        let mut bg = vec![0u8; gdt.len()];
        dev.read_at(base + (fdb + g * bpg + 1) * bs, &mut bg)?;
        let fixed = |d: &[u8]| -> Vec<u8> {
            let mut v = d[0..12].to_vec();
            if ds >= 64 {
                v.extend_from_slice(&d[0x20..0x2C]);
            }
            v
        };
        if let Some(k) = (0..sb.groups() as usize).find(|&k| fixed(&bg[k * ds..(k + 1) * ds]) != fixed(&gdt[k * ds..(k + 1) * ds])) {
            bad.push(format!("backup GDT in group {g}: locations differ for group {k}"));
        }
    }
    // Resize inode: every reserved GDT block (and its copy in each backup group) listed.
    if get32(&sb.raw, 0x5C) as u32 & COMPAT_RESIZE_INODE != 0 {
        let rsv = get16(&sb.raw, 0xCE);
        let gdt_blocks = sb.groups().div_ceil(bs / ds as u64);
        let apb = bs / 4;
        let (_, inode) = cs::read_inode(dev, base, &sb, &gdt, 7)?;
        let dind_blk = get32(&inode, 0x28 + 13 * 4);
        let mut dind = vec![0u8; bs as usize];
        dev.read_at(base + dind_blk * bs, &mut dind)?;
        let backups: Vec<u64> = (1..sb.groups()).filter(|&g| has_super(&sb, g)).collect();
        let mut listed = 0u64;
        for i in 0..apb {
            let v = get32(&dind, (i * 4) as usize);
            let in_range = i >= gdt_blocks % apb && i < gdt_blocks % apb + rsv;
            if v != 0 {
                listed += 1;
                if !in_range {
                    bad.push(format!("resize inode lists unexpected slot {i}"));
                }
            }
        }
        if listed != rsv {
            bad.push(format!("resize inode lists {listed} reserved GDT blocks, superblock says {rsv}"));
        }
        let mut ind = vec![0u8; bs as usize];
        for j in 0..rsv {
            let blk = fdb + 1 + gdt_blocks + j;
            if get32(&dind, (((gdt_blocks + j) % apb) * 4) as usize) != blk {
                bad.push(format!("resize inode: reserved GDT block {blk} not where expected"));
                break;
            }
            dev.read_at(base + blk * bs, &mut ind)?;
            for (k, &bg) in backups.iter().enumerate() {
                if get32(&ind, k * 4) != fdb + bg * bpg + 1 + gdt_blocks + j {
                    bad.push(format!("resize inode: backup of reserved block {j} in group {bg} missing"));
                    break;
                }
            }
            if get32(&ind, backups.len() * 4) != 0 {
                bad.push(format!("resize inode: extra backup entries for reserved block {j}"));
            }
        }
        let want = (1 + rsv * (1 + backups.len() as u64)) * (bs / 512);
        if get32(&inode, 0x1C) != want {
            bad.push(format!("resize inode i_blocks {} != expected {want}", get32(&inode, 0x1C)));
        }
    }
    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    /// Real-image grow: SDCU_RAW_IMG=<raspios .img> (partition 2 = ext4).
    /// Copies the image, extends it, grows the root filesystem, then checks everything.
    #[test]
    #[ignore]
    fn grow_real_pi_image() {
        let Ok(src) = std::env::var("SDCU_RAW_IMG") else { return };
        let dir = std::env::temp_dir().join(format!("sdcu_grow_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("grow.img");
        std::fs::copy(&src, &img).unwrap();
        let gb: u64 = std::env::var("SDCU_GROW_GB").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
        let new_total: u64 = gb << 30;
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&img).unwrap();
        f.set_len(new_total).unwrap();
        drop(f);
        let mut dev = crate::device::FileDev::open(&img).unwrap();
        let t = crate::partition::parse(&mut dev).unwrap();
        let p = t.parts.iter().find(|p| p.mbr_type == 0x83).unwrap().clone();
        let pre = check(&mut dev, p.start).unwrap();
        assert!(pre.is_empty(), "original image must check clean: {pre:?}");
        let plan = plan_grow(&mut dev, p.start, new_total - p.start).unwrap();
        eprintln!("{} ({} MB of writes)", plan.summary(), plan.bytes() >> 20);
        let mut f = std::fs::OpenOptions::new().write(true).open(&img).unwrap();
        apply(&plan, &mut |o, d| {
            f.seek(SeekFrom::Start(o))?;
            f.write_all(d)?;
            Ok(())
        })
        .unwrap();
        drop(f);
        let mut dev = crate::device::FileDev::open(&img).unwrap();
        let bad = check(&mut dev, p.start).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        // Our ext4 reader still finds the OS and a sane used-block map.
        let fs = crate::fs::ext4::Ext4::open(&mut dev, p.start, new_total - p.start).unwrap().unwrap();
        assert_eq!(fs.blocks, plan.new_blocks);
        assert!(fs.read_path(&mut dev, "/etc/os-release", 65536).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Grow a filesystem file in place for checking with e2fsck afterwards:
    /// SDCU_GROW_FS=<file> SDCU_GROW_OFF=<fs byte offset> SDCU_GROW_TO=<new total file bytes>
    #[test]
    #[ignore]
    fn grow_fs_file() {
        let (Ok(path), Ok(off), Ok(to)) = (std::env::var("SDCU_GROW_FS"), std::env::var("SDCU_GROW_OFF"), std::env::var("SDCU_GROW_TO")) else { return };
        let (off, to): (u64, u64) = (off.parse().unwrap(), to.parse().unwrap());
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        f.set_len(to).unwrap();
        drop(f);
        let mut dev = crate::device::FileDev::open(std::path::Path::new(&path)).unwrap();
        let plan = plan_grow(&mut dev, off, to - off).unwrap();
        eprintln!("{}", plan.summary());
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        apply(&plan, &mut |o, d| {
            f.seek(SeekFrom::Start(o))?;
            f.write_all(d)?;
            Ok(())
        })
        .unwrap();
        drop(f);
        let mut dev = crate::device::FileDev::open(std::path::Path::new(&path)).unwrap();
        let bad = check(&mut dev, off).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
    }
}
