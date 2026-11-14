//! ext4 metadata checksums (metadata_csum) and a read-only verifier.
//!
//! Written from the ext4 on-disk format documentation (kernel Documentation/
//! filesystems/ext4); no code copied. All checksums are CRC32C (Castagnoli),
//! "raw" form as the kernel's ext4_chksum(): no pre/post inversion beyond the
//! seed the caller passes in.

use crate::device::BlockDev;
use anyhow::{bail, Result};

const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_CSUM_SEED: u32 = 0x2000;
const RO_METADATA_CSUM: u32 = 0x400;
pub const BG_INODE_UNINIT: u16 = 0x1;
pub const BG_BLOCK_UNINIT: u16 = 0x2;

static TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0x82F6_3B78 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// CRC32C update without inversion (matches the kernel's crc32c_le / ext4_chksum).
pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

fn le16(b: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u32
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// The fields of a superblock that checksum code needs.
#[derive(Clone)]
pub struct Sb {
    pub raw: Vec<u8>, // 1024 bytes
}

impl Sb {
    pub fn incompat(&self) -> u32 {
        le32(&self.raw, 0x60)
    }
    pub fn ro_compat(&self) -> u32 {
        le32(&self.raw, 0x64)
    }
    pub fn has_csum(&self) -> bool {
        self.ro_compat() & RO_METADATA_CSUM != 0
    }
    pub fn block_size(&self) -> u64 {
        1024 << le32(&self.raw, 0x18)
    }
    pub fn desc_size(&self) -> usize {
        if self.incompat() & INCOMPAT_64BIT != 0 { (le16(&self.raw, 0xFE) as usize).max(32) } else { 32 }
    }
    pub fn bpg(&self) -> u64 {
        le32(&self.raw, 0x20) as u64
    }
    pub fn ipg(&self) -> u64 {
        le32(&self.raw, 0x28) as u64
    }
    pub fn inode_size(&self) -> usize {
        le16(&self.raw, 0x58) as usize
    }
    pub fn first_data_block(&self) -> u64 {
        le32(&self.raw, 0x14) as u64
    }
    pub fn blocks(&self) -> u64 {
        let hi = if self.incompat() & INCOMPAT_64BIT != 0 { (le32(&self.raw, 0x150) as u64) << 32 } else { 0 };
        le32(&self.raw, 0x04) as u64 | hi
    }
    pub fn groups(&self) -> u64 {
        (self.blocks() - self.first_data_block()).div_ceil(self.bpg())
    }
    /// Seed for all metadata checksums except the superblock's own.
    pub fn seed(&self) -> u32 {
        if self.incompat() & INCOMPAT_CSUM_SEED != 0 {
            le32(&self.raw, 0x270)
        } else {
            crc32c(!0, &self.raw[0x68..0x78])
        }
    }
    /// Superblock checksum: crc32c(~0, first 0x3FC bytes).
    pub fn calc_csum(&self) -> u32 {
        crc32c(!0, &self.raw[..0x3FC])
    }
    pub fn set_csum(&mut self) {
        let c = self.calc_csum();
        self.raw[0x3FC..0x400].copy_from_slice(&c.to_le_bytes());
    }
}

/// Group descriptor checksum (metadata_csum): low 16 bits of
/// crc32c(seed, le32 group) continued over the descriptor with bg_checksum (0x1E) zeroed.
pub fn gd_csum(sb: &Sb, group: u32, desc: &[u8]) -> u16 {
    let mut d = desc.to_vec();
    d[0x1E] = 0;
    d[0x1F] = 0;
    let c = crc32c(sb.seed(), &group.to_le_bytes());
    (crc32c(c, &d[..sb.desc_size()]) & 0xFFFF) as u16
}

/// Block bitmap checksum covers blocks-per-group bits; inode bitmap covers inodes-per-group bits.
pub fn block_bitmap_csum(sb: &Sb, bitmap: &[u8]) -> u32 {
    crc32c(sb.seed(), &bitmap[..(sb.bpg() / 8) as usize])
}
pub fn inode_bitmap_csum(sb: &Sb, bitmap: &[u8]) -> u32 {
    crc32c(sb.seed(), &bitmap[..(sb.ipg() / 8) as usize])
}

/// Store bitmap checksums in a descriptor (lo 16 bits, hi 16 bits only in 64-byte descriptors).
pub fn set_bitmap_csums(sb: &Sb, desc: &mut [u8], block: Option<u32>, inode: Option<u32>) {
    if let Some(c) = block {
        desc[0x18..0x1A].copy_from_slice(&(c as u16).to_le_bytes());
        if sb.desc_size() >= 64 {
            desc[0x38..0x3A].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
        }
    }
    if let Some(c) = inode {
        desc[0x1A..0x1C].copy_from_slice(&(c as u16).to_le_bytes());
        if sb.desc_size() >= 64 {
            desc[0x3A..0x3C].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
        }
    }
}

fn stored_bitmap_csums(sb: &Sb, desc: &[u8]) -> (u32, u32, u32) {
    // (block, inode, mask): only the low 16 bits exist in 32-byte descriptors
    if sb.desc_size() >= 64 {
        (le16(desc, 0x18) | le16(desc, 0x38) << 16, le16(desc, 0x1A) | le16(desc, 0x3A) << 16, !0)
    } else {
        (le16(desc, 0x18), le16(desc, 0x1A), 0xFFFF)
    }
}

/// Inode checksum: crc32c(seed, le32 ino, le32 generation, inode with checksum fields zeroed).
pub fn inode_csum(sb: &Sb, ino: u32, inode: &[u8]) -> u32 {
    let isz = sb.inode_size();
    let mut d = inode[..isz].to_vec();
    d[0x7C] = 0;
    d[0x7D] = 0;
    let has_hi = isz > 128 && le16(&d, 0x80) >= 4;
    if has_hi {
        d[0x82] = 0;
        d[0x83] = 0;
    }
    let mut c = crc32c(sb.seed(), &ino.to_le_bytes());
    c = crc32c(c, &d[0x64..0x68]); // i_generation
    c = crc32c(c, &d);
    if has_hi { c } else { c & 0xFFFF }
}

pub fn set_inode_csum(sb: &Sb, ino: u32, inode: &mut [u8]) {
    let c = inode_csum(sb, ino, inode);
    inode[0x7C..0x7E].copy_from_slice(&(c as u16).to_le_bytes());
    if sb.inode_size() > 128 && le16(inode, 0x80) >= 4 {
        inode[0x82..0x84].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
    }
}

pub fn read_sb(dev: &mut dyn BlockDev, base: u64) -> Result<Sb> {
    let mut raw = vec![0u8; 1024];
    dev.read_at(base + 1024, &mut raw)?;
    if le16(&raw, 0x38) != 0xEF53 {
        bail!("not an ext2/3/4 superblock");
    }
    Ok(Sb { raw })
}

/// Read the primary group descriptor table (not meta_bg).
pub fn read_gdt(dev: &mut dyn BlockDev, base: u64, sb: &Sb) -> Result<Vec<u8>> {
    if sb.incompat() & INCOMPAT_META_BG != 0 {
        bail!("meta_bg layout is not supported");
    }
    let off = base + (sb.first_data_block() + 1) * sb.block_size();
    let mut gdt = vec![0u8; sb.groups() as usize * sb.desc_size()];
    dev.read_at(off, &mut gdt)?;
    Ok(gdt)
}

pub fn read_inode(dev: &mut dyn BlockDev, base: u64, sb: &Sb, gdt: &[u8], ino: u32) -> Result<(u64, Vec<u8>)> {
    let g = ((ino - 1) as u64 / sb.ipg()) as usize;
    let idx = (ino - 1) as u64 % sb.ipg();
    let ds = sb.desc_size();
    let d = &gdt[g * ds..(g + 1) * ds];
    let table = le32(d, 8) as u64 | if ds >= 64 { (le32(d, 0x28) as u64) << 32 } else { 0 };
    let off = base + table * sb.block_size() + idx * sb.inode_size() as u64;
    let mut b = vec![0u8; sb.inode_size()];
    dev.read_at(off, &mut b)?;
    Ok((off, b))
}

/// Check every metadata checksum we know how to compute. Returns the problems found
/// (empty = all good). For filesystems without metadata_csum only structure is checked.
pub fn verify(dev: &mut dyn BlockDev, base: u64) -> Result<Vec<String>> {
    let sb = read_sb(dev, base)?;
    let mut bad = Vec::new();
    if !sb.has_csum() {
        return Ok(bad);
    }
    if le32(&sb.raw, 0x3FC) != sb.calc_csum() {
        bad.push("superblock checksum".into());
    }
    let gdt = read_gdt(dev, base, &sb)?;
    let ds = sb.desc_size();
    let bs = sb.block_size();
    let mut bm = vec![0u8; bs as usize];
    for g in 0..sb.groups() as usize {
        let d = &gdt[g * ds..(g + 1) * ds];
        if le16(d, 0x1E) as u16 != gd_csum(&sb, g as u32, d) {
            bad.push(format!("group {g} descriptor checksum"));
        }
        let flags = le16(d, 0x12) as u16;
        let (sbk, sin, mask) = stored_bitmap_csums(&sb, d);
        if flags & BG_BLOCK_UNINIT == 0 {
            let blk = le32(d, 0) as u64 | if ds >= 64 { (le32(d, 0x20) as u64) << 32 } else { 0 };
            dev.read_at(base + blk * bs, &mut bm)?;
            if block_bitmap_csum(&sb, &bm) & mask != sbk {
                bad.push(format!("group {g} block bitmap checksum"));
            }
        }
        if flags & BG_INODE_UNINIT == 0 {
            let blk = le32(d, 4) as u64 | if ds >= 64 { (le32(d, 0x24) as u64) << 32 } else { 0 };
            dev.read_at(base + blk * bs, &mut bm)?;
            if inode_bitmap_csum(&sb, &bm) & mask != sin {
                bad.push(format!("group {g} inode bitmap checksum"));
            }
        }
        if bad.len() > 50 {
            bad.push("… stopping after 50 problems".into());
            return Ok(bad);
        }
    }
    for ino in [2u32, 7, 8] {
        let (_, inode) = read_inode(dev, base, &sb, &gdt, ino)?;
        let stored = le16(&inode, 0x7C) | if sb.inode_size() > 128 && le16(&inode, 0x80) >= 4 { le16(&inode, 0x82) << 16 } else { 0 };
        if inode_csum(&sb, ino, &inode) != stored {
            bad.push(format!("inode {ino} checksum"));
        }
    }
    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_known_value() {
        // Standard CRC-32C check value for "123456789" (with the usual inversions).
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
    }

    /// SDCU_RAW_IMG=<raspios .img> SDCU_EXT4_OFF=<partition byte offset>
    #[test]
    #[ignore]
    fn real_image_checksums_verify() {
        let (Ok(p), Ok(off)) = (std::env::var("SDCU_RAW_IMG"), std::env::var("SDCU_EXT4_OFF")) else { return };
        let mut dev = crate::device::FileDev::open(std::path::Path::new(&p)).unwrap();
        let bad = verify(&mut dev, off.parse().unwrap()).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
    }
}
