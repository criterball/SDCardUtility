//! Read-only exFAT: used-cluster map from the allocation bitmap, and the volume label.
//! Lets backups skip free space on SDXC cards (everything above 32 GB is exFAT).

use crate::device::BlockDev;
use crate::util::Ranges;
use anyhow::{bail, Result};

fn le32(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub struct ExFat {
    pub label: String,
    /// Absolute byte ranges in use (boot region + FAT area + allocated clusters).
    pub used: Ranges,
}

/// Ok(None) = not exFAT. Err = exFAT but the map can't be trusted (copy in full).
pub fn open(dev: &mut dyn BlockDev, base: u64, part_size: u64) -> Result<Option<ExFat>> {
    let mut br = vec![0u8; 12 * 512];
    dev.read_at(base, &mut br)?;
    if &br[3..11] != b"EXFAT   " {
        return Ok(None);
    }
    if !crate::exfatcheck::region_ok(&br) {
        bail!("exFAT boot region checksum is wrong");
    }
    if u16::from_le_bytes([br[106], br[107]]) & 0x2 != 0 {
        bail!("exFAT volume was not cleanly removed (dirty flag)");
    }
    let bps = 1u64 << br[108];
    let csize = bps << br[109];
    let (fat_off, fat_len, heap, cc, root) = (le32(&br, 80), le32(&br, 84), le32(&br, 88), le32(&br, 92), le32(&br, 96));
    if heap * bps + cc * csize > part_size || fat_len * bps > 512 << 20 || (cc + 2) * 4 > fat_len * bps {
        bail!("exFAT geometry does not fit the partition");
    }
    let mut fat = vec![0u8; (fat_len * bps) as usize];
    dev.read_at(base + fat_off * bps, &mut fat)?;
    let max = cc + 2;
    let cl_off = |c: u64| base + heap * bps + (c - 2) * csize;
    // Root directory (FAT chain), looking for the bitmap and label entries.
    let (mut bitmap, mut label) = (None, String::new());
    let mut c = root;
    let mut n = 0;
    'walk: while c >= 2 && c < max && n < 4096 {
        let mut d = vec![0u8; csize as usize];
        dev.read_at(cl_off(c), &mut d)?;
        for e in d.chunks_exact(32) {
            match e[0] {
                0x00 => break 'walk,
                0x81 if bitmap.is_none() => bitmap = Some((le32(e, 20), le64(e, 24))),
                0x83 => {
                    let k = (e[1] as usize).min(11);
                    let u: Vec<u16> = (0..k).map(|i| u16::from_le_bytes([e[2 + 2 * i], e[3 + 2 * i]])).collect();
                    label = String::from_utf16_lossy(&u);
                }
                _ => {}
            }
        }
        c = le32(&fat, (c * 4) as usize);
        n += 1;
    }
    let Some((bf, blen)) = bitmap else { bail!("exFAT allocation bitmap not found") };
    if bf < 2 || bf >= max || blen < cc.div_ceil(8) {
        bail!("exFAT allocation bitmap entry is invalid");
    }
    // The bitmap itself is contiguous in practice; follow the FAT if it says otherwise.
    let mut bm = Vec::with_capacity(blen as usize);
    let mut c = bf;
    while (bm.len() as u64) < blen {
        if c < 2 || c >= max {
            bail!("exFAT bitmap chain broken");
        }
        let mut d = vec![0u8; csize as usize];
        dev.read_at(cl_off(c), &mut d)?;
        bm.extend_from_slice(&d);
        let nx = le32(&fat, (c * 4) as usize);
        c = if nx == 0 { c + 1 } else { nx }; // 0 = NoFatChain (contiguous)
    }
    let mut used = Ranges::default();
    used.push(base, base + heap * bps);
    let mut run: Option<u64> = None;
    for i in 0..cc {
        let set = bm[(i / 8) as usize] & (1 << (i % 8)) != 0;
        match (set, run) {
            (true, None) => run = Some(i),
            (false, Some(s)) => {
                used.push(cl_off(s + 2), cl_off(i + 2));
                run = None;
            }
            _ => {}
        }
    }
    if let Some(s) = run {
        used.push(cl_off(s + 2), cl_off(cc + 2));
    }
    used.normalize(0);
    Ok(Some(ExFat { label, used }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdformat::{plan, tests::Sparse, FsKind};

    #[test]
    fn used_map_from_bitmap() {
        let p = plan(2 << 30, FsKind::ExFat, "PHOTOS", 3).unwrap();
        let mut d = Sparse::new(2 << 30);
        d.apply(&p);
        let ps = p.part_start;
        let e = open(&mut d, ps, p.part_size).unwrap().unwrap();
        assert_eq!(e.label, "PHOTOS");
        let mut br = vec![0u8; 512];
        d.read_at(ps, &mut br).unwrap();
        let heap = ps + le32(&br, 88) * 512;
        // Fresh volume: metadata area + the 6 system clusters (bitmap, 4x up-case, root) only.
        assert_eq!(e.used.0, vec![(ps, heap + 6 * p.cluster)]);
        // Mark clusters 100..103 used in the bitmap: they must appear in the map.
        let bm_sec = heap / 512;
        let mut s = *d.sec.get(&bm_sec).unwrap();
        s[(98 / 8) as usize] |= 0b1111 << (98 % 8); // cluster index 98 = cluster 100
        d.sec.insert(bm_sec, s);
        let e = open(&mut d, ps, p.part_size).unwrap().unwrap();
        assert_eq!(e.used.0[1], (heap + 98 * p.cluster, heap + 102 * p.cluster));
        // Dirty volume: refuse (caller copies the partition in full).
        let mut s0 = *d.sec.get(&(ps / 512)).unwrap();
        s0[106] |= 2;
        d.sec.insert(ps / 512, s0);
        assert!(open(&mut d, ps, p.part_size).is_err());
    }
}
