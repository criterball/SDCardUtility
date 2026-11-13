//! SD-spec formatting (quick format: metadata only), following the layout rules
//! of the SD Association's File System Specification as used by SD Card Formatter:
//!
//! * up to 32 GiB (SDSC/SDHC): one FAT32 partition, 32 KiB clusters, 4 MiB
//!   boundary unit (BU); the partition starts at 4 MiB and the FAT32 data area
//!   is aligned to the BU, so every cluster sits inside one erase block.
//! * above 32 GiB (SDXC): one exFAT partition, 128 KiB clusters, BU 16/32/64 MiB
//!   by card size; the partition, the FAT and the cluster heap are BU-aligned.
//!
//! `plan()` only computes the sectors to write. Nothing touches a disk here.

use anyhow::{bail, Result};

const S: u64 = 512;
const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Fat32,
    ExFat,
}

impl FsKind {
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Fat32 => "FAT32",
            FsKind::ExFat => "exFAT",
        }
    }
    /// What the SD specification uses for a card of this size.
    pub fn for_size(size: u64) -> FsKind {
        if size <= 32 * GIB { FsKind::Fat32 } else { FsKind::ExFat }
    }
}

/// A finished format plan: byte ranges to write, in ascending order.
pub struct Plan {
    pub kind: FsKind,
    pub part_start: u64,
    pub part_size: u64,
    pub cluster: u64,
    pub clusters: u64,
    pub writes: Vec<(u64, Vec<u8>)>,
}

impl Plan {
    pub fn summary(&self) -> String {
        format!(
            "{} partition of {} at {} MiB, {} clusters of {} KiB ({} usable)",
            self.kind.name(),
            crate::util::human(self.part_size),
            self.part_start >> 20,
            self.clusters,
            self.cluster / 1024,
            crate::util::human(self.clusters * self.cluster)
        )
    }
    pub fn bytes(&self) -> u64 {
        self.writes.iter().map(|w| w.1.len() as u64).sum()
    }
}

fn put16(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 4].copy_from_slice(&(v as u32).to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// FAT short label: upper-case, 11 bytes, printable ASCII only.
fn fat_label(l: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    let clean: Vec<u8> = l
        .to_ascii_uppercase()
        .bytes()
        .filter(|c| c.is_ascii_graphic() && !b"\"*+,./:;<=>?[\\]|".contains(c) || *c == b' ')
        .take(11)
        .collect();
    out[..clean.len()].copy_from_slice(&clean);
    out
}

fn mbr(part_start: u64, part_size: u64, ptype: u8, serial: u32) -> Vec<u8> {
    let mut m = vec![0u8; 512];
    put32(&mut m, 440, serial as u64);
    let e = 446;
    m[e + 1..e + 4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // LBA only
    m[e + 4] = ptype;
    m[e + 5..e + 8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    put32(&mut m, e + 8, part_start / S);
    put32(&mut m, e + 12, part_size / S);
    m[510] = 0x55;
    m[511] = 0xAA;
    m
}

/// Partition start / boundary unit (in bytes) for a card size, per the SD spec tables.
fn bu_for(size: u64, kind: FsKind) -> u64 {
    match kind {
        FsKind::Fat32 => 4 << 20,
        FsKind::ExFat if size <= 128 * GIB => 16 << 20,
        FsKind::ExFat if size <= 512 * GIB => 32 << 20,
        FsKind::ExFat => 64 << 20,
    }
}

pub fn plan(disk_size: u64, kind: FsKind, label: &str, serial: u32) -> Result<Plan> {
    if disk_size < 64 << 20 {
        bail!("card too small to format ({} bytes)", disk_size);
    }
    if disk_size / S > u32::MAX as u64 + 1 {
        bail!("cards over 2 TiB need GPT, which SD formatting does not use");
    }
    let bu = bu_for(disk_size, kind);
    let part_start = bu;
    let part_size = (disk_size - part_start) / S * S;
    let mut p = match kind {
        FsKind::Fat32 => fat32(part_start, part_size, bu, label, serial)?,
        FsKind::ExFat => exfat(part_start, part_size, bu, label, serial)?,
    };
    // MBR, plus clear the rest of the first MiB (old GPT header/entries, boot loaders)
    // and the last 33 sectors (old backup GPT) so no stale table is ever picked up.
    let ptype = if kind == FsKind::Fat32 { 0x0C } else { 0x07 };
    p.writes.push((0, mbr(part_start, part_size, ptype, serial)));
    p.writes.push((S, vec![0u8; ((1 << 20).min(part_start) - S) as usize]));
    let tail = (disk_size / S - 33) * S;
    if !p.writes.iter().any(|(o, d)| tail < o + d.len() as u64 && *o < disk_size) {
        p.writes.push((tail, vec![0u8; (disk_size / S * S - tail) as usize]));
    }
    p.writes.sort_by_key(|w| w.0);
    for w in p.writes.windows(2) {
        assert!(w[0].0 + w[0].1.len() as u64 <= w[1].0, "internal error: overlapping format writes");
    }
    Ok(p)
}

// ------------------------------------------------------------------ FAT32

fn fat32(ps: u64, psize: u64, bu: u64, label: &str, serial: u32) -> Result<Plan> {
    let n = psize / S; // sectors in the partition
    // 32 KiB clusters as the SD spec uses for SDHC; smaller only if the card is so
    // small that FAT32's minimum cluster count would not be reached.
    let mut spc = 64u64;
    while spc > 1 && n / spc < 65_525 + 1024 {
        spc /= 2;
    }
    if n / spc < 65_525 + 1024 {
        bail!("card too small for FAT32");
    }
    // FAT size with the minimum 32 reserved sectors is an upper bound (more reserved = fewer clusters).
    let mut fsz = 1u64;
    loop {
        let clusters = (n - 32 - 2 * fsz) / spc;
        let need = ((clusters + 2) * 4).div_ceil(S);
        if need <= fsz {
            break;
        }
        fsz = need;
    }
    // Reserved sectors chosen so the data area starts on a BU boundary (absolute).
    let bus = bu / S;
    let mut rsv = (bus - (ps / S + 2 * fsz) % bus) % bus;
    while rsv < 32 {
        rsv += bus;
    }
    if rsv > 0xFFFF {
        bail!("internal error: reserved area too large");
    }
    let clusters = (n - rsv - 2 * fsz) / spc;
    if clusters < 65_525 || clusters > 0x0FFF_FFF5 || (clusters + 2) * 4 > fsz * S {
        bail!("internal error: FAT32 geometry ({clusters} clusters, FAT {fsz} sectors)");
    }

    let mut bs = vec![0u8; 512];
    bs[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    bs[3..11].copy_from_slice(b"SDCUTIL ");
    put16(&mut bs, 11, S);
    bs[13] = spc as u8;
    put16(&mut bs, 14, rsv);
    bs[16] = 2;
    bs[21] = 0xF8;
    put16(&mut bs, 24, 63);
    put16(&mut bs, 26, 255);
    put32(&mut bs, 28, ps / S);
    put32(&mut bs, 32, n);
    put32(&mut bs, 36, fsz);
    put32(&mut bs, 44, 2); // root directory cluster
    put16(&mut bs, 48, 1); // FSInfo sector
    put16(&mut bs, 50, 6); // backup boot sector
    bs[64] = 0x80;
    bs[66] = 0x29;
    put32(&mut bs, 67, serial as u64);
    let lab = if label.trim().is_empty() { *b"NO NAME    " } else { fat_label(label) };
    bs[71..82].copy_from_slice(&lab);
    bs[82..90].copy_from_slice(b"FAT32   ");
    bs[510] = 0x55;
    bs[511] = 0xAA;

    let mut fsinfo = vec![0u8; 512];
    put32(&mut fsinfo, 0, 0x4161_5252);
    put32(&mut fsinfo, 484, 0x6141_7272);
    put32(&mut fsinfo, 488, clusters - 1); // root uses one cluster
    put32(&mut fsinfo, 492, 3);
    put32(&mut fsinfo, 508, 0xAA55_0000);

    // Whole reserved area: boot, FSInfo, backups at 6/7, everything else zero.
    let mut reserved = vec![0u8; (rsv * S) as usize];
    reserved[..512].copy_from_slice(&bs);
    reserved[512..1024].copy_from_slice(&fsinfo);
    reserved[6 * 512..7 * 512].copy_from_slice(&bs);
    reserved[7 * 512..8 * 512].copy_from_slice(&fsinfo);

    let mut fat = vec![0u8; (fsz * S) as usize];
    put32(&mut fat, 0, 0x0FFF_FFF8);
    put32(&mut fat, 4, 0x0FFF_FFFF);
    put32(&mut fat, 8, 0x0FFF_FFFF); // root directory: one cluster, end of chain

    let mut root = vec![0u8; (spc * S) as usize];
    if !label.trim().is_empty() {
        root[..11].copy_from_slice(&lab);
        root[11] = 0x08; // volume label entry
    }

    let fat_at = ps + rsv * S;
    let data_at = fat_at + 2 * fsz * S;
    debug_assert_eq!(data_at % bu, 0);
    Ok(Plan {
        kind: FsKind::Fat32,
        part_start: ps,
        part_size: psize,
        cluster: spc * S,
        clusters,
        writes: vec![(ps, reserved), (fat_at, fat.clone()), (fat_at + fsz * S, fat), (data_at, root)],
    })
}

// ------------------------------------------------------------------ exFAT

/// exFAT checksum step used for both the boot region and the up-case table.
fn cs_step(cs: u32, b: u8) -> u32 {
    (if cs & 1 != 0 { 0x8000_0000 } else { 0 }) + (cs >> 1) + b as u32
}

pub fn boot_checksum(sectors: &[u8]) -> u32 {
    let mut cs = 0u32;
    for (i, &b) in sectors[..11 * 512].iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        cs = cs_step(cs, b);
    }
    cs
}

/// Uncompressed up-case table covering the whole BMP (allowed by the exFAT spec).
pub fn upcase_table() -> Vec<u8> {
    let mut t = Vec::with_capacity(65536 * 2);
    for c in 0u32..65536 {
        let up = char::from_u32(c)
            .map(|ch| {
                let mut u = ch.to_uppercase();
                match (u.next(), u.next()) {
                    (Some(x), None) if (x as u32) < 0x10000 => x as u32,
                    _ => c,
                }
            })
            .unwrap_or(c); // surrogates map to themselves
        t.extend_from_slice(&(up as u16).to_le_bytes());
    }
    t
}

fn exfat(ps: u64, psize: u64, bu: u64, label: &str, serial: u32) -> Result<Plan> {
    let n = psize / S;
    let bus = bu / S;
    let spc = if psize >= 32 * GIB { 256u64 } else { 64 }; // 128 KiB per SD spec (32 KiB on small test volumes)
    let spc_shift = spc.trailing_zeros() as u8;
    let fat_off = (bus / 2).max(24);
    // Cluster heap starts at the first BU boundary that leaves room for the FAT.
    let mut heap_off = bus;
    let (mut cc, mut fat_len);
    loop {
        cc = (n - heap_off) / spc;
        fat_len = ((cc + 2) * 4).div_ceil(S);
        if fat_off + fat_len <= heap_off {
            break;
        }
        heap_off += bus;
    }
    if cc > 0xFFFF_FFF5 {
        bail!("internal error: too many exFAT clusters");
    }
    let csize = spc * S;
    let clusters_for = |bytes: u64| bytes.div_ceil(csize).max(1);

    // Cluster 2: allocation bitmap, then up-case table, then root directory.
    let bitmap_len = cc.div_ceil(8);
    let up = upcase_table();
    let up_cs = up.iter().fold(0u32, |c, &b| cs_step(c, b));
    let (bm_cl, up_cl, root_cl) = (2u64, 2 + clusters_for(bitmap_len), 2 + clusters_for(bitmap_len) + clusters_for(up.len() as u64));
    let used_clusters = root_cl - 2 + 1;

    // FAT: entries 0/1 + chains for the three system objects.
    let mut fat = vec![0u8; (fat_len * S) as usize];
    put32(&mut fat, 0, 0xFFFF_FFF8);
    put32(&mut fat, 4, 0xFFFF_FFFF);
    for (first, count) in [(bm_cl, clusters_for(bitmap_len)), (up_cl, clusters_for(up.len() as u64)), (root_cl, 1)] {
        for c in first..first + count {
            let next = if c + 1 == first + count { 0xFFFF_FFFF } else { c + 1 };
            put32(&mut fat, (c * 4) as usize, next);
        }
    }

    let mut bitmap = vec![0u8; (clusters_for(bitmap_len) * csize) as usize];
    for i in 0..used_clusters as usize {
        bitmap[i / 8] |= 1 << (i % 8);
    }
    let mut upbuf = up.clone();
    upbuf.resize((clusters_for(up.len() as u64) * csize) as usize, 0);

    let mut root = vec![0u8; csize as usize];
    let mut e = 0usize;
    let lab: Vec<u16> = label.trim().encode_utf16().take(11).collect();
    if !lab.is_empty() {
        root[0] = 0x83;
        root[1] = lab.len() as u8;
        for (i, ch) in lab.iter().enumerate() {
            put16(&mut root, 2 + i * 2, *ch as u64);
        }
        e += 32;
    }
    root[e] = 0x81; // allocation bitmap
    put32(&mut root, e + 20, bm_cl);
    put64(&mut root, e + 24, bitmap_len);
    e += 32;
    root[e] = 0x82; // up-case table
    put32(&mut root, e + 4, up_cs as u64);
    put32(&mut root, e + 20, up_cl);
    put64(&mut root, e + 24, up.len() as u64);

    // Boot region: main boot sector, 8 extended boot sectors, OEM, reserved, checksum.
    let mut br = vec![0u8; 12 * 512];
    {
        let b = &mut br[..512];
        b[..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        b[3..11].copy_from_slice(b"EXFAT   ");
        put64(b, 64, ps / S);
        put64(b, 72, n);
        put32(b, 80, fat_off);
        put32(b, 84, fat_len);
        put32(b, 88, heap_off);
        put32(b, 92, cc);
        put32(b, 96, root_cl);
        put32(b, 100, serial as u64);
        put16(b, 104, 0x0100);
        b[108] = 9;
        b[109] = spc_shift;
        b[110] = 1;
        b[111] = 0x80;
        b[112] = 0;
        b[120..510].fill(0xF4);
        b[510] = 0x55;
        b[511] = 0xAA;
    }
    for i in 1..=8 {
        put32(&mut br, i * 512 + 508, 0xAA55_0000);
    }
    let cs = boot_checksum(&br);
    for i in 0..128 {
        put32(&mut br, 11 * 512 + i * 4, cs as u64);
    }
    let mut region = br.clone();
    region.extend_from_slice(&br); // backup boot region, sectors 12..23
    region.resize((fat_off * S) as usize, 0); // clear up to the FAT

    let heap = ps + heap_off * S;
    debug_assert_eq!(heap % bu, 0);
    let mut sys = bitmap;
    sys.extend_from_slice(&upbuf);
    sys.extend_from_slice(&root);
    Ok(Plan {
        kind: FsKind::ExFat,
        part_start: ps,
        part_size: psize,
        cluster: csize,
        clusters: cc,
        writes: vec![(ps, region), (ps + fat_off * S, fat), (heap, sys)],
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::device::BlockDev;
    use std::collections::BTreeMap;

    /// Sparse card: unwritten sectors read as zero.
    pub(crate) struct Sparse {
        pub size: u64,
        pub sec: BTreeMap<u64, [u8; 512]>,
    }
    impl Sparse {
        pub fn new(size: u64) -> Self {
            Self { size, sec: BTreeMap::new() }
        }
        pub fn apply(&mut self, p: &Plan) {
            for (off, d) in &p.writes {
                assert!(off % 512 == 0 && d.len() % 512 == 0 && off + d.len() as u64 <= self.size);
                for (i, c) in d.chunks(512).enumerate() {
                    self.sec.insert(off / 512 + i as u64, c.try_into().unwrap());
                }
            }
        }
    }
    impl BlockDev for Sparse {
        fn size(&self) -> u64 {
            self.size
        }
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
            for (i, b) in buf.iter_mut().enumerate() {
                let a = off + i as u64;
                *b = self.sec.get(&(a / 512)).map(|s| s[(a % 512) as usize]).unwrap_or(0);
            }
            Ok(())
        }
    }

    fn rd(d: &mut Sparse, off: u64, n: usize) -> Vec<u8> {
        let mut b = vec![0u8; n];
        d.read_at(off, &mut b).unwrap();
        b
    }
    fn le32(b: &[u8], o: usize) -> u64 {
        u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
    }

    #[test]
    fn fat32_sdhc_layout() {
        for size in [7_948_206_080u64, 15_931_539_456, 31_914_983_424, 2_000_000_000] {
            let p = plan(size, FsKind::Fat32, "My Card", 0x1234_5678).unwrap();
            let mut d = Sparse::new(size);
            d.apply(&p);
            let t = crate::partition::parse(&mut d).unwrap();
            assert_eq!(t.parts.len(), 1);
            assert_eq!((t.parts[0].start, t.parts[0].mbr_type), (4 << 20, 0x0C));
            let bs = rd(&mut d, 4 << 20, 512);
            let (spc, rsv, fsz) = (bs[13] as u64, u16::from_le_bytes([bs[14], bs[15]]) as u64, le32(&bs, 36));
            let data = (4 << 20) + (rsv + 2 * fsz) * 512;
            assert_eq!(data % (4 << 20), 0, "data area BU-aligned for {size}");
            if size > 4 * GIB {
                assert_eq!(spc, 64, "32 KiB clusters");
            }
            assert_eq!(rd(&mut d, (4 << 20) + 6 * 512, 512), bs, "backup boot sector");
            // Our own FAT reader and the lost-partition probe both accept it.
            let fat = crate::fs::fat::Fat::open(&mut d, 4 << 20, t.parts[0].size).unwrap().expect("FAT parse");
            assert_eq!(fat.bits(), 32);
            let probe = crate::findpart::probe(&rd(&mut d, 4 << 20, 4096)).unwrap();
            assert_eq!((probe.0, probe.2.as_str()), ("FAT32", "MY CARD"));
        }
    }

    #[test]
    fn exfat_sdxc_layout() {
        let size = 63_864_569_856u64; // the 64 GB test card
        let p = plan(size, FsKind::ExFat, "SDCUTEST", 0xCAFE_F00D).unwrap();
        assert_eq!((p.part_start, p.cluster), (16 << 20, 128 << 10));
        let mut d = Sparse::new(size);
        d.apply(&p);
        let t = crate::partition::parse(&mut d).unwrap();
        assert_eq!((t.parts[0].start, t.parts[0].mbr_type), (16 << 20, 0x07));
        let ps = p.part_start;
        let br = rd(&mut d, ps, 12 * 512);
        assert_eq!(&br[3..11], b"EXFAT   ");
        assert_eq!(le32(&br, 11 * 512), boot_checksum(&br) as u64);
        assert_eq!(rd(&mut d, ps + 12 * 512, 12 * 512), br, "backup boot region");
        let (fat_off, fat_len, heap, cc, root) = (le32(&br, 80), le32(&br, 84), le32(&br, 88), le32(&br, 92), le32(&br, 96));
        assert_eq!((ps + heap * 512) % (16 << 20), 0, "cluster heap BU-aligned");
        assert_eq!((ps + fat_off * 512) % (8 << 20), 0);
        assert!(fat_off + fat_len <= heap && (cc + 2) * 4 <= fat_len * 512);
        assert!(heap + cc * 256 <= le32(&br, 72));
        // Root directory entries point at a bitmap and a valid up-case table.
        let csz = 128u64 << 10;
        let cl = |c: u64| ps + heap * 512 + (c - 2) * csz;
        let rootd = rd(&mut d, cl(root), 96);
        assert_eq!(rootd[0], 0x83);
        let label: Vec<u16> = (0..rootd[1] as usize).map(|i| u16::from_le_bytes([rootd[2 + 2 * i], rootd[3 + 2 * i]])).collect();
        assert_eq!(String::from_utf16(&label).unwrap(), "SDCUTEST");
        assert_eq!((rootd[32], rootd[64]), (0x81, 0x82));
        let up_len = u64::from_le_bytes(rootd[88..96].try_into().unwrap());
        let up = rd(&mut d, cl(le32(&rootd, 84)), up_len as usize);
        assert_eq!(up.iter().fold(0u32, |c, &b| cs_step(c, b)) as u64, le32(&rootd, 68));
        assert_eq!(&up[b'a' as usize * 2..b'a' as usize * 2 + 2], &[b'A', 0]);
        // Bitmap marks exactly the system clusters; FAT chains end properly.
        let bm = rd(&mut d, cl(le32(&rootd, 52)), 4);
        let used = root - 2 + 1;
        assert_eq!(u32::from_le_bytes(bm.try_into().unwrap()) as u64, (1u64 << used) - 1);
        let fat = rd(&mut d, ps + fat_off * 512, 64);
        assert_eq!(le32(&fat, root as usize * 4), 0xFFFF_FFFF);
        assert_eq!(crate::findpart::probe(&rd(&mut d, ps, 4096)).unwrap().0, "exFAT");
        // Old backup GPT at the very end is cleared.
        assert!(p.writes.iter().any(|(o, _)| *o == (size / 512 - 33) * 512));
    }

    #[test]
    fn refuses_tiny_and_huge() {
        assert!(plan(32 << 20, FsKind::Fat32, "", 1).is_err());
        assert!(plan(3 << 40, FsKind::ExFat, "", 1).is_err());
    }

    #[test]
    fn label_cleanup() {
        assert_eq!(&fat_label("boot fs.1*"), b"BOOT FS1   ");
    }

    /// Writes formatted image files for checking with other tools:
    /// SDCU_FMT_DIR=<dir> cargo test --release write_images -- --ignored
    #[test]
    #[ignore]
    fn write_images() {
        let Ok(dir) = std::env::var("SDCU_FMT_DIR") else { return };
        for (name, size, kind) in [("fat32.img", 300u64 << 20, FsKind::Fat32), ("exfat.img", 2u64 << 30, FsKind::ExFat)] {
            let p = plan(size, kind, "SDCU TEST", 0x2026_1114).unwrap();
            let path = std::path::Path::new(&dir).join(name);
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(size).unwrap();
            for (off, d) in &p.writes {
                crate::device::write_full(&f, d, *off).unwrap();
            }
            eprintln!("{}: {}", path.display(), p.summary());
        }
    }
}
