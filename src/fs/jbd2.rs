//! ext4 journal (JBD2) replay, offline, so that a filesystem backed up from a running
//! system ("journal needs recovery") can be brought to a clean state and resized.
//!
//! Written from the JBD2 on-disk format (kernel Documentation/filesystems/ext4/journal).
//! The three-pass structure (scan, collect revokes, replay) follows lwext4's
//! ext4_journal.c, Copyright (c) 2015 Grzegorz Kostka and Kaho Ng, BSD-3-Clause
//! (see THIRD_PARTY.md); this is a fresh Rust implementation, no code copied.
//!
//! Safety rules: a descriptor/revoke/commit block with a bad checksum ends the log
//! (the transaction is treated as never committed, like the kernel does); a data
//! block whose v2/v3 checksum is wrong makes the whole replay refuse.

use super::ext4csum::{crc32c, read_sb};
use crate::device::BlockDev;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap};

const JBD2_MAGIC: u32 = 0xC03B_3998;
const BT_DESCRIPTOR: u32 = 1;
const BT_COMMIT: u32 = 2;
const BT_SB_V1: u32 = 3;
const BT_SB_V2: u32 = 4;
const BT_REVOKE: u32 = 5;

const INC_REVOKE: u32 = 0x1;
const INC_64BIT: u32 = 0x2;
const INC_ASYNC_COMMIT: u32 = 0x4;
const INC_CSUM_V2: u32 = 0x8;
const INC_CSUM_V3: u32 = 0x10;
const INC_FAST_COMMIT: u32 = 0x20;

const FLAG_ESCAPE: u32 = 0x1;
const FLAG_SAME_UUID: u32 = 0x2;
const FLAG_LAST_TAG: u32 = 0x8;

const EXT4_INCOMPAT_RECOVER: u32 = 0x4;
const EXT4_INCOMPAT_JOURNAL_DEV: u32 = 0x8;
const EXT4_COMPAT_HAS_JOURNAL: u32 = 0x4;
const EXT4_RO_ORPHAN_PRESENT: u32 = 0x10000;

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// Planned replay: block writes (absolute offset, data) in apply order.
pub struct Replay {
    pub transactions: u32,
    pub blocks: usize,
    pub revoked: usize,
    pub writes: Vec<(u64, Vec<u8>)>,
    /// Orphaned inodes remain after replay (deleted-but-open files); the kernel
    /// cleans them on the next mount. Resizing should wait for that.
    pub orphans_left: bool,
}

struct J<'a> {
    dev: &'a mut dyn BlockDev,
    base: u64,
    bs: u64,
    map: Vec<(u64, u64, u64)>,
    first: u32,
    maxlen: u32,
    incompat: u32,
    seed: u32,
}

impl J<'_> {
    fn phys(&self, jblk: u32) -> Result<u64> {
        let l = jblk as u64;
        let i = self.map.partition_point(|&(lo, _, _)| lo <= l);
        if i > 0 {
            let (lo, p, n) = self.map[i - 1];
            if l < lo + n {
                return Ok(p + (l - lo));
            }
        }
        bail!("journal block {jblk} is not mapped")
    }
    fn read(&mut self, jblk: u32) -> Result<Vec<u8>> {
        let p = self.phys(jblk)?;
        let mut b = vec![0u8; self.bs as usize];
        self.dev.read_at(self.base + p * self.bs, &mut b)?;
        Ok(b)
    }
    fn next(&self, b: u32) -> u32 {
        if b + 1 >= self.maxlen { self.first } else { b + 1 }
    }
    fn csum_v23(&self) -> bool {
        self.incompat & (INC_CSUM_V2 | INC_CSUM_V3) != 0
    }
    fn tag_bytes(&self) -> usize {
        if self.incompat & INC_CSUM_V3 != 0 {
            16
        } else {
            let mut sz = 12;
            if self.incompat & INC_CSUM_V2 != 0 {
                sz += 2;
            }
            if self.incompat & INC_64BIT != 0 { sz } else { sz - 4 }
        }
    }
    /// Descriptor/revoke blocks: crc32c(seed, block with the 4-byte tail zeroed).
    fn tail_ok(&self, b: &[u8]) -> bool {
        if !self.csum_v23() {
            return true;
        }
        let n = b.len();
        let mut c = b.to_vec();
        c[n - 4..].fill(0);
        crc32c(self.seed, &c) == be32(b, n - 4)
    }
    /// Commit block: crc32c(seed, block with h_chksum[0] (offset 16) zeroed).
    fn commit_ok(&self, b: &[u8]) -> bool {
        if !self.csum_v23() {
            return true;
        }
        let mut c = b.to_vec();
        c[16..20].fill(0);
        crc32c(self.seed, &c) == be32(b, 16)
    }
    /// Tags of a descriptor block: (fs block, flags, tag checksum).
    fn tags(&self, b: &[u8]) -> Vec<(u64, u32, u32)> {
        let tb = self.tag_bytes();
        let end = b.len() - if self.csum_v23() { 4 } else { 0 };
        let mut out = Vec::new();
        let mut p = 12;
        while p + tb <= end {
            let lo = be32(b, p) as u64;
            let (flags, csum, hi) = if self.incompat & INC_CSUM_V3 != 0 {
                (be32(b, p + 4), be32(b, p + 12), be32(b, p + 8) as u64)
            } else {
                let flags = u16::from_be_bytes([b[p + 6], b[p + 7]]) as u32;
                let csum = u16::from_be_bytes([b[p + 4], b[p + 5]]) as u32;
                let hi = if self.incompat & INC_64BIT != 0 { be32(b, p + 8) as u64 } else { 0 };
                (flags, csum, hi)
            };
            let blk = lo | if self.incompat & INC_64BIT != 0 { hi << 32 } else { 0 };
            out.push((blk, flags, csum));
            p += tb;
            if flags & FLAG_SAME_UUID == 0 {
                p += 16;
            }
            if flags & FLAG_LAST_TAG != 0 {
                break;
            }
        }
        out
    }
}

fn after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Plan the replay of the journal of the ext4 filesystem at byte `base`.
/// Ok(None) when no recovery is needed.
pub fn plan_replay(dev: &mut dyn BlockDev, base: u64, part_size: u64) -> Result<Option<Replay>> {
    let sb = read_sb(dev, base)?;
    let compat = le32(&sb.raw, 0x5C);
    if compat & EXT4_COMPAT_HAS_JOURNAL == 0 || sb.incompat() & EXT4_INCOMPAT_RECOVER == 0 {
        return Ok(None);
    }
    if sb.incompat() & EXT4_INCOMPAT_JOURNAL_DEV != 0 || le32(&sb.raw, 0xE0) == 0 {
        bail!("external journals are not supported");
    }
    let jino = le32(&sb.raw, 0xE0) as u64;
    let fs = super::ext4::Ext4::open(dev, base, part_size)?.context("not ext4")?;
    let map = fs.block_map(dev, jino).context("journal inode")?;
    let bs = sb.block_size();
    let mut j = J { dev, base, bs, map, first: 0, maxlen: 0, incompat: 0, seed: 0 };
    let jsb = j.read(0)?;
    let btype = be32(&jsb, 4);
    if be32(&jsb, 0) != JBD2_MAGIC || (btype != BT_SB_V1 && btype != BT_SB_V2) {
        bail!("journal superblock not found");
    }
    if be32(&jsb, 0x0C) as u64 != bs {
        bail!("journal block size differs from the filesystem's");
    }
    j.maxlen = be32(&jsb, 0x10);
    j.first = be32(&jsb, 0x14);
    let seq0 = be32(&jsb, 0x18);
    let start = be32(&jsb, 0x1C);
    if btype == BT_SB_V2 {
        j.incompat = be32(&jsb, 0x28);
    }
    let known = INC_REVOKE | INC_64BIT | INC_ASYNC_COMMIT | INC_CSUM_V2 | INC_CSUM_V3;
    if j.incompat & INC_FAST_COMMIT != 0 {
        bail!("journals with fast commits are not supported");
    }
    if j.incompat & !known != 0 {
        bail!("unknown journal feature {:#x}", j.incompat & !known);
    }
    j.seed = crc32c(!0, &jsb[0x30..0x40]);
    if j.first == 0 || j.first >= j.maxlen {
        bail!("journal superblock is inconsistent");
    }

    let mut writes_map: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let (mut ntrans, mut revoked_count) = (0u32, 0usize);
    if start != 0 {
        // Pass 1 (scan): find the last fully committed transaction.
        let (mut blk, mut seq) = (start, seq0);
        let mut steps = 0u64;
        let last_committed: Option<u32> = loop {
            steps += 1;
            if steps > j.maxlen as u64 * 2 {
                break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) };
            }
            let b = j.read(blk)?;
            if be32(&b, 0) != JBD2_MAGIC || be32(&b, 8) != seq {
                break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) };
            }
            match be32(&b, 4) {
                BT_DESCRIPTOR => {
                    if !j.tail_ok(&b) {
                        break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) };
                    }
                    for _ in j.tags(&b) {
                        blk = j.next(blk);
                    }
                }
                BT_COMMIT => {
                    if !j.commit_ok(&b) {
                        break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) };
                    }
                    seq = seq.wrapping_add(1);
                }
                BT_REVOKE => {
                    if !j.tail_ok(&b) {
                        break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) };
                    }
                }
                _ => break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) },
            }
            blk = j.next(blk);
            if blk == start {
                break if seq == seq0 { None } else { Some(seq.wrapping_sub(1)) };
            }
        };
        if let Some(last) = last_committed {
            ntrans = last.wrapping_sub(seq0).wrapping_add(1);
            // Pass 2: revokes (block -> latest revoking transaction).
            let mut revoked: HashMap<u64, u32> = HashMap::new();
            let rec = if j.incompat & INC_64BIT != 0 { 8 } else { 4 };
            let (mut blk, mut seq) = (start, seq0);
            while !after(seq, last) {
                let b = j.read(blk)?;
                if be32(&b, 0) != JBD2_MAGIC || be32(&b, 8) != seq {
                    bail!("journal changed during replay");
                }
                match be32(&b, 4) {
                    BT_DESCRIPTOR => {
                        for _ in j.tags(&b) {
                            blk = j.next(blk);
                        }
                    }
                    BT_COMMIT => seq = seq.wrapping_add(1),
                    BT_REVOKE => {
                        let used = (be32(&b, 12) as usize).min(b.len());
                        let mut p = 16;
                        while p + rec <= used {
                            let r = if rec == 8 { u64::from_be_bytes(b[p..p + 8].try_into().unwrap()) } else { be32(&b, p) as u64 };
                            revoked.insert(r, seq);
                            p += rec;
                        }
                    }
                    _ => {}
                }
                blk = j.next(blk);
            }
            revoked_count = revoked.len();
            // Pass 3: replay data blocks of committed transactions.
            let fs_blocks = sb.blocks();
            let (mut blk, mut seq) = (start, seq0);
            while !after(seq, last) {
                let b = j.read(blk)?;
                match be32(&b, 4) {
                    BT_DESCRIPTOR => {
                        for (target, flags, csum) in j.tags(&b) {
                            blk = j.next(blk);
                            if let Some(&rs) = revoked.get(&target) {
                                if !after(seq, rs) {
                                    continue; // revoked by this or a later transaction
                                }
                            }
                            let mut data = j.read(blk)?;
                            if j.csum_v23() {
                                let c = crc32c(crc32c(j.seed, &seq.to_be_bytes()), &data);
                                let ok = if j.incompat & INC_CSUM_V3 != 0 { c == csum } else { (c & 0xFFFF) == csum };
                                if !ok {
                                    bail!("journal data block for fs block {target} (transaction {seq}) has a bad checksum; not replaying");
                                }
                            }
                            if flags & FLAG_ESCAPE != 0 {
                                data[..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
                            }
                            if target >= fs_blocks {
                                bail!("journal refers to block {target} beyond the filesystem");
                            }
                            writes_map.insert(target, data);
                        }
                    }
                    BT_COMMIT => seq = seq.wrapping_add(1),
                    _ => {}
                }
                blk = j.next(blk);
            }
        }
    }
    let nblocks = writes_map.len();
    // ext4 superblock after replay: from the replayed block if the log carried it.
    let sb_block = if bs == 1024 { 1 } else { 0 };
    let sb_in_block = if bs == 1024 { 0 } else { 1024 };
    let mut new_sb = match writes_map.get(&sb_block) {
        Some(d) => super::ext4csum::Sb { raw: d[sb_in_block..sb_in_block + 1024].to_vec() },
        None => sb.clone(),
    };
    let inc = new_sb.incompat() & !EXT4_INCOMPAT_RECOVER;
    new_sb.raw[0x60..0x64].copy_from_slice(&inc.to_le_bytes());
    if new_sb.has_csum() {
        new_sb.set_csum();
    }
    let orphans_left = le32(&new_sb.raw, 0xE8) != 0 || new_sb.ro_compat() & EXT4_RO_ORPHAN_PRESENT != 0;
    let mut writes: Vec<(u64, Vec<u8>)> = writes_map.into_iter().map(|(blk, d)| (base + blk * bs, d)).collect();
    writes.push((base + 1024, new_sb.raw.clone()));
    // Journal superblock: empty log. Like the kernel (and e2fsck), skip one sequence
    // number after the last replayed transaction so stale log blocks can never match.
    let mut njsb = jsb.clone();
    njsb[0x1C..0x20].copy_from_slice(&0u32.to_be_bytes());
    let next_seq = if ntrans > 0 { seq0.wrapping_add(ntrans).wrapping_add(1) } else { seq0 };
    njsb[0x18..0x1C].copy_from_slice(&next_seq.to_be_bytes());
    if btype == BT_SB_V2 && j.csum_v23() {
        njsb[0xFC..0x100].fill(0);
        let c = crc32c(!0, &njsb[..1024]);
        njsb[0xFC..0x100].copy_from_slice(&c.to_be_bytes());
    }
    writes.push((base + j.phys(0)? * bs, njsb));
    Ok(Some(Replay { transactions: ntrans, blocks: nblocks, revoked: revoked_count, writes, orphans_left }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    /// Replay a journal inside an image file in place:
    /// SDCU_JBD_IMG=<file> SDCU_JBD_OFF=<fs byte offset> SDCU_JBD_SIZE=<partition bytes>
    #[test]
    #[ignore]
    fn replay_file() {
        let (Ok(p), Ok(off), Ok(sz)) = (std::env::var("SDCU_JBD_IMG"), std::env::var("SDCU_JBD_OFF"), std::env::var("SDCU_JBD_SIZE")) else { return };
        let (off, sz): (u64, u64) = (off.parse().unwrap(), sz.parse().unwrap());
        let mut dev = crate::device::FileDev::open(std::path::Path::new(&p)).unwrap();
        let r = plan_replay(&mut dev, off, sz).unwrap().expect("journal needs recovery");
        eprintln!("transactions {} blocks {} revoked {} orphans_left {}", r.transactions, r.blocks, r.revoked, r.orphans_left);
        let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        for (o, d) in &r.writes {
            f.seek(SeekFrom::Start(*o)).unwrap();
            f.write_all(d).unwrap();
        }
        drop(f);
        let mut dev = crate::device::FileDev::open(std::path::Path::new(&p)).unwrap();
        assert!(plan_replay(&mut dev, off, sz).unwrap().is_none(), "flag must be cleared");
        let bad = crate::fs::ext4csum::verify(&mut dev, off).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
    }
}
