//! exFAT consistency check (read-only) with safe repairs, the exFAT twin of fatcheck.rs.
//!
//! Checks: main and backup boot region checksums, the volume-dirty flag, the
//! up-case table checksum, and the directory tree against the allocation bitmap
//! (clusters used by two files, clusters a file uses that the bitmap calls
//! free, and clusters the bitmap marks used that no file owns).
//! Repairs: restore a damaged boot region from the intact copy, clear the dirty flag.

use crate::fatcheck::Report;
use crate::device::BlockDev;
use crate::sdformat::boot_checksum;
use anyhow::{bail, Result};

fn le16(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn le32(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub fn region_ok(r: &[u8]) -> bool {
    &r[3..11] == b"EXFAT   " && r[510] == 0x55 && r[511] == 0xAA && (0..128).all(|i| le32(r, 11 * 512 + i * 4) == boot_checksum(r) as u64)
}

pub fn check(dev: &mut dyn BlockDev, base: u64) -> Result<Report> {
    let mut r = Report { kind: "exFAT".into(), ..Default::default() };
    let mut main = vec![0u8; 12 * 512];
    let mut backup = vec![0u8; 12 * 512];
    dev.read_at(base, &mut main)?;
    dev.read_at(base + 12 * 512, &mut backup)?;
    let b = match (region_ok(&main), region_ok(&backup)) {
        (true, true) => {
            if main[..106] != backup[..106] || main[108..112] != backup[108..112] || main[113..] != backup[113..] {
                r.issues.push("Backup boot region differs from the main one".into());
                r.fixes.push(("Refresh the backup boot region".into(), base + 12 * 512, main.clone()));
            }
            main.clone()
        }
        (false, true) => {
            r.issues.push("Main boot region is damaged; the backup copy is intact".into());
            r.fixes.push(("Restore the boot region from its backup".into(), base, backup.clone()));
            backup.clone()
        }
        (true, false) => {
            r.issues.push("Backup boot region is damaged".into());
            r.fixes.push(("Rewrite the backup boot region".into(), base + 12 * 512, main.clone()));
            main.clone()
        }
        (false, false) => bail!("no valid exFAT boot region here"),
    };
    let sshift = b[108] as u32;
    let cshift = b[109] as u32;
    if !(9..=12).contains(&sshift) || sshift + cshift > 25 {
        bail!("exFAT geometry out of range");
    }
    let bps = 1u64 << sshift;
    let csize = bps << cshift;
    let (fat_off, fat_len, heap, cc, root) = (le32(&b, 80), le32(&b, 84), le32(&b, 88), le32(&b, 92), le32(&b, 96));
    r.clusters = cc;
    r.cluster_size = csize;
    if fat_len * bps > 512 << 20 || (cc + 2) * 4 > fat_len * bps {
        bail!("exFAT FAT size out of range");
    }
    let flags = le16(&b, 106);
    if flags & 0x2 != 0 {
        r.issues.push("Volume was not cleanly removed (dirty flag set)".into());
        let mut s = b[..512].to_vec();
        s[106..108].copy_from_slice(&((flags & !0x2) as u16).to_le_bytes());
        r.fixes.push(("Mark the volume clean".into(), base, s)); // flags are excluded from the checksum
    }
    let mut fat = vec![0u8; (fat_len * bps) as usize];
    dev.read_at(base + fat_off * bps, &mut fat)?;
    let cl_off = |c: u64| base + heap * bps + (c - 2) * csize;
    let next = |c: u64| le32(&fat, (c * 4) as usize);
    let max = cc + 2;

    // Collect the clusters of an allocation (contiguous if NoFatChain, else via the FAT).
    let clusters_of = |first: u64, len: u64, nofat: bool| -> std::result::Result<Vec<u64>, String> {
        let n = len.div_ceil(csize);
        if n == 0 {
            return Ok(vec![]);
        }
        if first < 2 || first >= max {
            return Err(format!("invalid first cluster {first}"));
        }
        if nofat {
            if first + n > max {
                return Err("runs past the end of the volume".into());
            }
            return Ok((first..first + n).collect());
        }
        let mut v = Vec::new();
        let mut c = first;
        while v.len() < n as usize {
            if c < 2 || c >= max {
                return Err(format!("FAT chain broken after {} cluster(s)", v.len()));
            }
            if v.len() > max as usize {
                return Err("FAT chain loops".into());
            }
            v.push(c);
            c = next(c);
        }
        Ok(v)
    };

    let mut owner: Vec<u32> = vec![0; max as usize];
    let mut names: Vec<String> = vec![String::new()];
    let mut bitmap: Option<(u64, u64)> = None;
    let mut upcase: Option<(u64, u64, u64)> = None;
    let claim = |list: &[u64], name: String, owner: &mut Vec<u32>, names: &mut Vec<String>, r: &mut Report| {
        names.push(name);
        let id = names.len() as u32 - 1;
        for &c in list {
            let o = owner[c as usize];
            if o != 0 {
                if r.issues.len() < 200 {
                    r.issues.push(format!("{}: cross-linked with {} at cluster {c}", names[id as usize], names[o as usize]));
                }
                break;
            }
            owner[c as usize] = id;
        }
    };

    // Walk directories: (first cluster, size in bytes or 0 = follow FAT, nofat, path)
    let mut stack = vec![(root, 0u64, false, String::new())];
    let mut dirs_seen = std::collections::HashSet::new();
    while let Some((first, len, nofat, path)) = stack.pop() {
        if !dirs_seen.insert(first) {
            continue;
        }
        let list = if len == 0 {
            // root: FAT chain of unknown length
            let mut v = Vec::new();
            let mut c = first;
            while c >= 2 && c < max && v.len() < 65536 {
                v.push(c);
                let n = next(c);
                if n >= 0xFFFF_FFF7 || n < 2 {
                    break;
                }
                c = n;
            }
            v
        } else {
            match clusters_of(first, len, nofat) {
                Ok(v) => v,
                Err(e) => {
                    r.issues.push(format!("{path}/: {e}"));
                    continue;
                }
            }
        };
        claim(&list, if path.is_empty() { "/".into() } else { format!("{path}/") }, &mut owner, &mut names, &mut r);
        let mut raw = Vec::with_capacity(list.len() * csize as usize);
        for &c in &list {
            let mut s = vec![0u8; csize as usize];
            dev.read_at(cl_off(c), &mut s)?;
            raw.extend_from_slice(&s);
        }
        let ents: Vec<&[u8]> = raw.chunks_exact(32).collect();
        let mut i = 0;
        while i < ents.len() {
            let e = ents[i];
            match e[0] {
                0x00 => break,
                0x81 => bitmap = Some((le32(e, 20), le64(e, 24))),
                0x82 => upcase = Some((le32(e, 20), le64(e, 24), le32(e, 4))),
                0x85 => {
                    let sec = e[1] as usize;
                    let attr = le16(e, 4);
                    if sec < 2 || i + sec >= ents.len() || ents[i + 1][0] != 0xC0 {
                        r.issues.push(format!("{path}: damaged directory entry set"));
                        i += 1;
                        continue;
                    }
                    let st = ents[i + 1];
                    let nlen = st[3] as usize;
                    let mut name16 = Vec::new();
                    for k in 2..=sec {
                        if ents[i + k][0] == 0xC1 {
                            for j in 0..15 {
                                name16.push(le16(ents[i + k], 2 + j * 2) as u16);
                            }
                        }
                    }
                    name16.truncate(nlen);
                    let name = format!("{path}/{}", String::from_utf16_lossy(&name16));
                    let (flags, first, dlen) = (st[1], le32(st, 20), le64(st, 24));
                    let nofat = flags & 0x2 != 0;
                    if attr & 0x10 != 0 {
                        r.dirs += 1;
                        if dlen > 0 {
                            stack.push((first, dlen, nofat, name));
                        }
                    } else {
                        r.files += 1;
                        match clusters_of(first, dlen, nofat) {
                            Ok(v) => claim(&v, name, &mut owner, &mut names, &mut r),
                            Err(e) => {
                                if r.issues.len() < 200 {
                                    r.issues.push(format!("{name}: {e}"));
                                }
                            }
                        }
                    }
                    i += sec;
                }
                _ => {}
            }
            i += 1;
        }
    }

    let Some((bm_first, bm_len)) = bitmap else {
        r.issues.push("No allocation bitmap entry in the root directory".into());
        return Ok(r);
    };
    let bm_list = clusters_of(bm_first, bm_len, false).or_else(|_| clusters_of(bm_first, bm_len, true)).unwrap_or_default();
    claim(&bm_list, "(allocation bitmap)".into(), &mut owner, &mut names, &mut r);
    if let Some((uf, ul, ucs)) = upcase {
        let l = clusters_of(uf, ul, false).or_else(|_| clusters_of(uf, ul, true)).unwrap_or_default();
        claim(&l, "(up-case table)".into(), &mut owner, &mut names, &mut r);
        let mut t = vec![0u8; ul.min(1 << 20) as usize];
        if !l.is_empty() {
            dev.read_at(cl_off(l[0]), &mut t)?;
            let cs = t.iter().fold(0u32, |c, &x| (if c & 1 != 0 { 0x8000_0000 } else { 0 }) + (c >> 1) + x as u32);
            if cs as u64 != ucs {
                r.issues.push("Up-case table checksum is wrong".into());
            }
        }
    }
    let mut bm = vec![0u8; bm_len as usize];
    let mut off = 0usize;
    for &c in &bm_list {
        let n = (csize as usize).min(bm.len() - off);
        dev.read_at(cl_off(c), &mut bm[off..off + n])?;
        off += n;
    }
    let (mut lost, mut unmarked) = (0u64, 0u64);
    for c in 2..max {
        let i = (c - 2) as usize;
        let used = bm.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0);
        let owned = owner[c as usize] != 0;
        if !used {
            r.free += 1;
        }
        if used && !owned {
            lost += 1;
        }
        if owned && !used {
            unmarked += 1;
        }
    }
    if unmarked > 0 {
        r.issues.push(format!("{unmarked} cluster(s) belong to files but are marked free in the bitmap (new files could overwrite them)"));
    }
    if lost > 0 {
        r.issues.push(format!("{lost} cluster(s) ({}) are marked used but belong to no file", crate::util::human(lost * csize)));
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdformat::{plan, tests::Sparse, FsKind};

    fn vol() -> (Sparse, u64) {
        let p = plan(2 << 30, FsKind::ExFat, "X", 7).unwrap();
        let mut d = Sparse::new(2 << 30);
        d.apply(&p);
        (d, p.part_start)
    }

    fn w(d: &mut Sparse, off: u64, b: &[u8]) {
        for (i, c) in b.iter().enumerate() {
            let a = off + i as u64;
            d.sec.entry(a / 512).or_insert([0u8; 512])[(a % 512) as usize] = *c;
        }
    }

    #[test]
    fn fresh_exfat_is_clean() {
        let (mut d, ps) = vol();
        let r = check(&mut d, ps).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
    }

    #[test]
    fn detects_and_repairs() {
        let (mut d, ps) = vol();
        let mut br = vec![0u8; 512];
        d.read_at(ps, &mut br).unwrap();
        let (heap, root) = (le32(&br, 88), le32(&br, 96));
        let csize = 512u64 << br[109];
        // Add a contiguous (NoFatChain) file of 3 clusters at cluster 10 that the bitmap doesn't mark.
        let mut set = [[0u8; 32]; 3];
        set[0][0] = 0x85;
        set[0][1] = 2;
        set[0][4] = 0x20;
        set[1][0] = 0xC0;
        set[1][1] = 0x3;
        set[1][3] = 5;
        set[1][20..24].copy_from_slice(&10u32.to_le_bytes());
        set[1][24..32].copy_from_slice(&(3 * csize - 7).to_le_bytes());
        set[2][0] = 0xC1;
        for (j, ch) in "a.jpg".encode_utf16().enumerate() {
            set[2][2 + j * 2..4 + j * 2].copy_from_slice(&ch.to_le_bytes());
        }
        let root_off = ps + heap * 512 + (root - 2) * csize;
        for (k, e) in set.iter().enumerate() {
            w(&mut d, root_off + 96 + k as u64 * 32, e);
        }
        // dirty flag, and a damaged main boot region
        w(&mut d, ps + 106, &[2, 0]);
        w(&mut d, ps + 200, &[0x12]);
        let r = check(&mut d, ps).unwrap();
        let all = r.issues.join("\n");
        for want in ["Main boot region is damaged", "3 cluster(s) belong to files but are marked free"] {
            assert!(all.contains(want), "missing '{want}' in:\n{all}");
        }
        assert_eq!(r.files, 1);
        for (_, off, b) in &r.fixes {
            w(&mut d, *off, b);
        }
        let r2 = check(&mut d, ps).unwrap();
        assert!(!r2.issues.join("\n").contains("boot region"), "{:?}", r2.issues);
        assert!(r2.fixes.is_empty());
    }
}
