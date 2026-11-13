//! Lost-partition finder (read-only), in the spirit of TestDisk's analyse step.
//!
//! Scans a card or image for filesystem headers that are not (or no longer)
//! described by a partition table: FAT12/16/32 and exFAT boot sectors,
//! ext2/3/4 primary superblocks and Linux swap headers. Nothing is written;
//! the result is a list a later step can turn into a new partition table.

use crate::device::BlockDev;
use anyhow::Result;

const MIB: u64 = 1 << 20;
const SECTOR: u64 = 512;
/// Bytes needed from a candidate start to recognise every supported header.
const PROBE: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Byte offset of the filesystem start on the device.
    pub offset: u64,
    /// Filesystem size in bytes as recorded in its own header.
    pub size: u64,
    pub kind: &'static str,
    pub label: String,
}

fn u16le(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn u32le(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn text(b: &[u8]) -> String {
    let s: String = b.iter().take_while(|&&c| c != 0).map(|&c| c as char).collect();
    s.trim().to_string()
}

/// Recognise a filesystem whose first byte is `b[0]` (`b` holds at least PROBE bytes).
pub fn probe(b: &[u8]) -> Option<(&'static str, u64, String)> {
    // exFAT boot sector
    if &b[3..11] == b"EXFAT   " && b[510] == 0x55 && b[511] == 0xAA {
        let shift = b[108];
        if (9..=12).contains(&shift) {
            return Some(("exFAT", u64le(b, 72) << shift, String::new()));
        }
    }
    // FAT12/16/32 boot sector
    if b[510] == 0x55 && b[511] == 0xAA && (b[0] == 0xEB || b[0] == 0xE9) {
        let bps = u16le(b, 11);
        let spc = b[13] as u64;
        let reserved = u16le(b, 14);
        let nfats = b[16];
        if matches!(bps, 512 | 1024 | 2048 | 4096) && spc.is_power_of_two() && reserved > 0 && (1..=2).contains(&nfats) {
            let total = match u16le(b, 19) {
                0 => u32le(b, 32),
                n => n,
            };
            let (kind, label) = if &b[82..87] == b"FAT32" {
                ("FAT32", text(&b[71..82]))
            } else if &b[54..59] == b"FAT12" {
                ("FAT12", text(&b[43..54]))
            } else if &b[54..59] == b"FAT16" || &b[54..57] == b"FAT" {
                ("FAT16", text(&b[43..54]))
            } else {
                return None;
            };
            if total > 0 {
                let label = if label == "NO NAME" { String::new() } else { label };
                return Some((kind, total * bps, label));
            }
        }
    }
    // ext2/3/4 primary superblock at +1024 (backup copies have s_block_group_nr != 0)
    let sb = &b[1024..2048];
    if u16le(sb, 56) == 0xEF53 && u16le(sb, 90) == 0 {
        let log = u32le(sb, 24);
        if log <= 6 {
            let bs = 1024u64 << log;
            let first_data = u32le(sb, 20);
            // first data block is 1 for 1K blocks, else 0 — a cheap consistency check
            if first_data == (bs == 1024) as u64 {
                let mut blocks = u32le(sb, 4);
                if u32le(sb, 96) & 0x80 != 0 {
                    blocks |= u32le(sb, 0x150) << 32; // 64bit feature
                }
                let compat = u32le(sb, 92);
                let incompat = u32le(sb, 96);
                let kind = if incompat & 0x40 != 0 || incompat & 0x80 != 0 {
                    "ext4"
                } else if compat & 0x4 != 0 {
                    "ext3"
                } else {
                    "ext2"
                };
                if blocks > 0 {
                    return Some((kind, blocks * bs, text(&sb[120..136])));
                }
            }
        }
    }
    // Linux swap (4 KiB pages)
    if &b[4086..4096] == b"SWAPSPACE2" {
        let last = u32le(b, 1024 + 4);
        return Some(("swap", (last + 1) * 4096, text(&b[1024 + 28..1024 + 44])));
    }
    None
}

/// Scan the device. `deep` checks every 512-byte sector (a full read of the card);
/// otherwise only 1 MiB-aligned starts plus sector 63 (old DOS layouts) are checked.
/// `progress(done_bytes)` is called regularly; return false from `keep_going` to stop.
pub fn scan(dev: &mut dyn BlockDev, deep: bool, mut progress: impl FnMut(u64) -> bool) -> Result<Vec<Found>> {
    let size = dev.size();
    let mut found = Vec::new();
    let mut add = |off: u64, b: &[u8], next: &mut u64| {
        if let Some((kind, len, label)) = probe(b) {
            // Ignore headers that claim to run past the end of the card (stale or garbage).
            if len >= 64 * 1024 && off + len <= size {
                found.push(Found { offset: off, size: len, kind, label });
                // Don't look inside a filesystem we already found.
                *next = (off + len).next_multiple_of(SECTOR);
            }
        }
    };
    if !deep {
        let mut starts = vec![63 * SECTOR];
        starts.extend((0..size / MIB).map(|i| i * MIB));
        starts.sort_unstable();
        let mut buf = vec![0u8; PROBE];
        let mut next = 0u64;
        for (i, off) in starts.into_iter().enumerate() {
            if off < next || off + PROBE as u64 > size {
                continue;
            }
            if i % 64 == 0 && !progress(off) {
                break;
            }
            if dev.read_at(off, &mut buf).is_ok() {
                add(off, &buf, &mut next);
            }
        }
    } else {
        const CHUNK: usize = 4 << 20;
        let mut buf = vec![0u8; CHUNK + PROBE];
        let mut off = 0u64;
        let mut next = 0u64;
        while off + PROBE as u64 <= size {
            if !progress(off) {
                break;
            }
            let n = ((CHUNK + PROBE) as u64).min(size - off) as usize;
            if dev.read_at(off, &mut buf[..n]).is_ok() {
                let mut p = 0usize;
                while p + PROBE <= n && p < CHUNK {
                    let at = off + p as u64;
                    if at >= next {
                        add(at, &buf[p..p + PROBE], &mut next);
                    }
                    p += SECTOR as usize;
                }
            }
            off += CHUNK as u64;
        }
    }
    progress(size);
    Ok(found)
}

/// MBR partition type byte for a found filesystem.
pub fn mbr_type(kind: &str) -> u8 {
    match kind {
        "FAT12" => 0x01,
        "FAT16" => 0x0E,
        "FAT32" => 0x0C,
        "exFAT" => 0x07,
        "swap" => 0x82,
        _ => 0x83, // ext2/3/4
    }
}

/// Build a replacement MBR (in memory only) listing `found` as primary partitions.
/// Boot code and disk signature are kept from `old`. Refuses more than four
/// filesystems, overlaps, unaligned starts and anything past 2 TiB.
/// Partition ends are rounded up to 1 MiB where there is room (see below).
pub fn build_mbr(found: &[Found], disk_size: u64, old: &[u8; 512]) -> Result<[u8; 512]> {
    if found.is_empty() {
        anyhow::bail!("no filesystems to put in the table");
    }
    if found.len() > 4 {
        anyhow::bail!("{} filesystems found; an MBR holds at most 4 primary partitions", found.len());
    }
    let mut v: Vec<&Found> = found.iter().collect();
    v.sort_by_key(|f| f.offset);
    for w in v.windows(2) {
        if w[0].offset + w[0].size > w[1].offset {
            anyhow::bail!("{} at sector {} overlaps {} at sector {}", w[0].kind, w[0].offset / SECTOR, w[1].kind, w[1].offset / SECTOR);
        }
    }
    let mut m = [0u8; 512];
    m[..446].copy_from_slice(&old[..446]);
    for (i, f) in v.iter().enumerate() {
        if f.offset == 0 || f.offset % SECTOR != 0 || f.offset + f.size > disk_size {
            anyhow::bail!("{} at byte {} can't be described by an MBR entry", f.kind, f.offset);
        }
        // Filesystems are often a little smaller than their partition (mkfs rounds down).
        // Modern tools align partitions to 1 MiB, so extend the end to the next MiB
        // boundary when that stays clear of the next filesystem and the card's end.
        let mut end = f.offset + f.size;
        let limit = v.get(i + 1).map(|n| n.offset).unwrap_or(disk_size);
        if f.offset % MIB == 0 && end.next_multiple_of(MIB) <= limit {
            end = end.next_multiple_of(MIB);
        }
        let (start, len) = (f.offset / SECTOR, (end - f.offset).div_ceil(SECTOR));
        if start + len > u32::MAX as u64 {
            anyhow::bail!("{} lies beyond the 2 TiB MBR limit", f.kind);
        }
        let e = &mut m[446 + i * 16..462 + i * 16];
        e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS unused: LBA only
        e[4] = mbr_type(f.kind);
        e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        e[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        e[12..16].copy_from_slice(&(len as u32).to_le_bytes());
    }
    m[510] = 0x55;
    m[511] = 0xAA;
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mem(Vec<u8>);
    impl BlockDev for Mem {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
            buf.copy_from_slice(&self.0[off as usize..off as usize + buf.len()]);
            Ok(())
        }
    }

    fn fat32(d: &mut [u8], at: usize, bytes: u64, label: &str) {
        let b = &mut d[at..at + 512];
        b[0] = 0xEB;
        b[11..13].copy_from_slice(&512u16.to_le_bytes());
        b[13] = 8;
        b[14..16].copy_from_slice(&32u16.to_le_bytes());
        b[16] = 2;
        b[32..36].copy_from_slice(&((bytes / 512) as u32).to_le_bytes());
        b[71..82].copy_from_slice(format!("{label:<11}").as_bytes());
        b[82..90].copy_from_slice(b"FAT32   ");
        b[510] = 0x55;
        b[511] = 0xAA;
    }

    fn ext4(d: &mut [u8], at: usize, bytes: u64, group: u16, label: &str) {
        let sb = &mut d[at + 1024..at + 2048];
        sb[4..8].copy_from_slice(&((bytes / 4096) as u32).to_le_bytes());
        sb[24..28].copy_from_slice(&2u32.to_le_bytes()); // 4 KiB blocks
        sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
        sb[90..92].copy_from_slice(&group.to_le_bytes());
        sb[96..100].copy_from_slice(&0x40u32.to_le_bytes()); // extents
        sb[120..120 + label.len()].copy_from_slice(label.as_bytes());
    }

    /// Raspberry Pi style card with its partition table wiped.
    fn wiped_pi_card() -> Vec<u8> {
        let mut d = vec![0u8; 96 << 20];
        fat32(&mut d, 4 << 20, 16 << 20, "bootfs");
        ext4(&mut d, 20 << 20, 64 << 20, 0, "rootfs");
        // A backup superblock inside the ext4 area and a stray FAT image stored as a file: both ignored.
        ext4(&mut d, (20 << 20) + (32 << 20), 64 << 20, 1, "rootfs");
        fat32(&mut d, 40 << 20, 1 << 20, "INNER");
        d
    }

    fn expect() -> Vec<Found> {
        vec![
            Found { offset: 4 << 20, size: 16 << 20, kind: "FAT32", label: "bootfs".into() },
            Found { offset: 20 << 20, size: 64 << 20, kind: "ext4", label: "rootfs".into() },
        ]
    }

    #[test]
    fn quick_scan_finds_pi_partitions() {
        let mut dev = Mem(wiped_pi_card());
        assert_eq!(scan(&mut dev, false, |_| true).unwrap(), expect());
    }

    #[test]
    fn deep_scan_finds_unaligned_partition() {
        let mut d = wiped_pi_card();
        // An old-style FAT16-free layout: FAT32 starting at sector 2051 (not MiB-aligned), in free space.
        fat32(&mut d, 2051 * 512, 1 << 20, "ODD");
        let mut dev = Mem(d);
        let got = scan(&mut dev, true, |_| true).unwrap();
        assert_eq!(got[0], Found { offset: 2051 * 512, size: 1 << 20, kind: "FAT32", label: "ODD".into() });
        assert_eq!(got[1..], expect()[..]);
        // The quick scan can't see it (not aligned).
        let quick = scan(&mut dev, false, |_| true).unwrap();
        assert_eq!(quick, expect());
    }

    #[test]
    fn oversized_header_ignored() {
        let mut d = vec![0u8; 8 << 20];
        fat32(&mut d, 1 << 20, 64 << 20, "TOOBIG"); // claims more than the card holds
        assert!(scan(&mut Mem(d), false, |_| true).unwrap().is_empty());
    }

    /// MBR whose table was wiped, rebuilt from a scan, must parse back to the same partitions.
    fn rebuild_roundtrip(mut dev: impl BlockDev + WriteMbr) {
        let before = crate::partition::parse(&mut dev).unwrap();
        let mut mbr = [0u8; 512];
        dev.read_at(0, &mut mbr).unwrap();
        let mut wiped = mbr;
        wiped[446..510].fill(0);
        dev.set_mbr(&wiped);
        let found = scan(&mut dev, false, |_| true).unwrap();
        let new = build_mbr(&found, dev.size(), &wiped).unwrap();
        assert_eq!(new[440..446], mbr[440..446], "disk signature kept");
        dev.set_mbr(&new);
        let after = crate::partition::parse(&mut dev).unwrap();
        let key = |t: &crate::partition::Table| t.parts.iter().map(|p| (p.start, p.size, p.mbr_type)).collect::<Vec<_>>();
        assert_eq!(key(&after), key(&before));
    }

    trait WriteMbr {
        fn set_mbr(&mut self, m: &[u8; 512]);
    }
    impl WriteMbr for Mem {
        fn set_mbr(&mut self, m: &[u8; 512]) {
            self.0[..512].copy_from_slice(m);
        }
    }

    #[test]
    fn rebuild_synthetic_pi_card() {
        let mut d = wiped_pi_card();
        let mut tbl = [0u8; 512];
        let e = |t: &mut [u8; 512], i: usize, ty: u8, s: u32, n: u32| {
            let o = 446 + i * 16;
            t[o + 4] = ty;
            t[o + 8..o + 12].copy_from_slice(&s.to_le_bytes());
            t[o + 12..o + 16].copy_from_slice(&n.to_le_bytes());
        };
        e(&mut tbl, 0, 0x0C, 8192, 32768);
        e(&mut tbl, 1, 0x83, 40960, 131072);
        tbl[440..444].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        tbl[510] = 0x55;
        tbl[511] = 0xAA;
        d[..512].copy_from_slice(&tbl);
        rebuild_roundtrip(Mem(d));
    }

    #[test]
    fn build_mbr_refuses_overlap_and_too_many() {
        let a = Found { offset: 1 << 20, size: 8 << 20, kind: "FAT32", label: String::new() };
        let b = Found { offset: 4 << 20, size: 8 << 20, kind: "ext4", label: String::new() };
        assert!(build_mbr(&[a.clone(), b], 64 << 20, &[0; 512]).is_err());
        let many: Vec<Found> = (1..=5).map(|i| Found { offset: i << 20, size: 1 << 20, kind: "FAT16", label: String::new() }).collect();
        assert!(build_mbr(&many, 64 << 20, &[0; 512]).is_err());
        assert!(build_mbr(&[a], 64 << 20, &[0; 512]).is_ok());
    }

    /// Real image: SDCU_RAW_IMG=<file.img>  cargo test --release rebuild_real_image -- --ignored
    #[test]
    #[ignore]
    fn rebuild_real_image() {
        let Ok(p) = std::env::var("SDCU_RAW_IMG") else { return };
        struct Overlay(crate::device::FileDev, [u8; 512]);
        impl BlockDev for Overlay {
            fn size(&self) -> u64 {
                self.0.size()
            }
            fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
                self.0.read_at(off, buf)?;
                if off < 512 {
                    let n = (512 - off as usize).min(buf.len());
                    buf[..n].copy_from_slice(&self.1[off as usize..off as usize + n]);
                }
                Ok(())
            }
        }
        impl WriteMbr for Overlay {
            fn set_mbr(&mut self, m: &[u8; 512]) {
                self.1 = *m;
            }
        }
        let mut f = crate::device::FileDev::open(std::path::Path::new(&p)).unwrap();
        let mut m = [0u8; 512];
        f.read_at(0, &mut m).unwrap();
        rebuild_roundtrip(Overlay(f, m));
    }
}
