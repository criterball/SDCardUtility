//! FAT12/16/32 consistency check (read-only) with a small set of safe repairs.
//!
//! Checks: boot sector against its FAT32 backup, FAT copies against each other,
//! the "clean shutdown" flag, the directory tree (broken chains, loops,
//! cross-linked clusters, size vs chain length), lost clusters, and the FAT32
//! FSInfo free-cluster count.
//!
//! Repairs offered (only metadata sectors are written, never file data):
//! restore a damaged boot sector from its backup (or refresh the backup),
//! copy FAT #1 over a differing FAT #2, set the clean flag, and correct the
//! FSInfo free count. Lost and cross-linked clusters are reported, not "fixed",
//! because the usual fix (freeing them) throws data away.

use crate::device::BlockDev;
use anyhow::{bail, Result};

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub kind: String,
    pub files: u64,
    pub dirs: u64,
    pub clusters: u64,
    pub free: u64,
    pub cluster_size: u64,
    /// Problems found, in plain words.
    pub issues: Vec<String>,
    /// Repairs that can be applied: (description, absolute offset, new bytes).
    pub fixes: Vec<(String, u64, Vec<u8>)>,
}

struct Geo {
    base: u64,
    bps: u64,
    spc: u64,
    reserved: u64,
    nfats: u64,
    fatsz: u64,
    root_entries: u64,
    clusters: u64,
    bits: u32,
    root_cluster: u64,
    fsinfo: u64,
    backup: u64,
}

fn le16(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn le32(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}

fn geo(bs: &[u8], base: u64, part_size: u64) -> Option<Geo> {
    if bs[510] != 0x55 || bs[511] != 0xAA {
        return None;
    }
    let bps = le16(bs, 11);
    let spc = bs[13] as u64;
    let reserved = le16(bs, 14);
    let nfats = bs[16] as u64;
    let root_entries = le16(bs, 17);
    let tot = if le16(bs, 19) != 0 { le16(bs, 19) } else { le32(bs, 32) };
    let fatsz = if le16(bs, 22) != 0 { le16(bs, 22) } else { le32(bs, 36) };
    if ![512, 1024, 2048, 4096].contains(&bps) || spc == 0 || !spc.is_power_of_two() || !(1..=2).contains(&nfats) || reserved == 0 || fatsz == 0 {
        return None;
    }
    if tot * bps > part_size + bps {
        return None;
    }
    let first_data = reserved + nfats * fatsz + (root_entries * 32).div_ceil(bps);
    if tot <= first_data {
        return None;
    }
    let clusters = (tot - first_data) / spc;
    let bits = if clusters < 4085 { 12 } else if clusters < 65525 { 16 } else { 32 };
    Some(Geo {
        base,
        bps,
        spc,
        reserved,
        nfats,
        fatsz,
        root_entries,
        clusters,
        bits,
        root_cluster: if bits == 32 { le32(bs, 44) } else { 0 },
        fsinfo: if bits == 32 { le16(bs, 48) } else { 0 },
        backup: if bits == 32 { le16(bs, 50) } else { 0 },
    })
}

impl Geo {
    fn fat_off(&self, i: u64) -> u64 {
        self.base + (self.reserved + i * self.fatsz) * self.bps
    }
    fn root_off(&self) -> u64 {
        self.fat_off(self.nfats)
    }
    fn data_off(&self) -> u64 {
        self.root_off() + (self.root_entries * 32).div_ceil(self.bps) * self.bps
    }
    fn csize(&self) -> u64 {
        self.spc * self.bps
    }
    fn cl_off(&self, c: u64) -> u64 {
        self.data_off() + (c - 2) * self.csize()
    }
    fn get(&self, fat: &[u8], c: u64) -> u64 {
        let c = c as usize;
        match self.bits {
            32 => fat.get(c * 4..c * 4 + 4).map(|b| le32(b, 0) & 0x0FFF_FFFF).unwrap_or(0),
            16 => fat.get(c * 2..c * 2 + 2).map(|b| le16(b, 0)).unwrap_or(0),
            _ => {
                let o = c + c / 2;
                let Some(b) = fat.get(o..o + 2) else { return 0 };
                let v = le16(b, 0);
                if c & 1 == 1 { v >> 4 } else { v & 0xFFF }
            }
        }
    }
    fn eoc(&self, v: u64) -> bool {
        v >= match self.bits {
            32 => 0x0FFF_FFF8,
            16 => 0xFFF8,
            _ => 0xFF8,
        }
    }
    fn bad(&self, v: u64) -> bool {
        v == match self.bits {
            32 => 0x0FFF_FFF7,
            16 => 0xFFF7,
            _ => 0xFF7,
        }
    }
}

/// Windows keeps a volume-dirty flag in byte 65 of the main FAT32 boot sector only,
/// so that byte is not compared against the backup.
fn differs_ignoring_flags(a: &[u8], b: &[u8]) -> bool {
    a.iter().zip(b).enumerate().any(|(i, (x, y))| i != 65 && x != y)
}

fn name83(e: &[u8]) -> String {
    let b = String::from_utf8_lossy(&e[0..8]).trim_end().to_string();
    let x = String::from_utf8_lossy(&e[8..11]).trim_end().to_string();
    if x.is_empty() { b } else { format!("{b}.{x}") }
}

/// Check the FAT filesystem whose boot sector is at byte `base`.
pub fn check(dev: &mut dyn BlockDev, base: u64, part_size: u64) -> Result<Report> {
    let mut r = Report::default();
    let mut bs = vec![0u8; 512];
    dev.read_at(base, &mut bs)?;
    let mut g = geo(&bs, base, part_size);
    // FAT32 keeps a backup boot sector (normally sector 6).
    let mut bk = vec![0u8; 512];
    dev.read_at(base + 6 * 512, &mut bk)?;
    let gb = geo(&bk, base, part_size).filter(|x| x.bits == 32);
    match (&g, &gb) {
        (None, Some(_)) => {
            r.issues.push("Boot sector is damaged; its backup copy (sector 6) is intact".into());
            r.fixes.push(("Restore the boot sector from its backup".into(), base, bk.clone()));
            g = gb;
        }
        (None, None) => bail!("no valid FAT boot sector at this position"),
        (Some(m), _) if m.bits == 32 && differs_ignoring_flags(&bk, &bs) => {
            r.issues.push("Backup boot sector differs from the main one".into());
            r.fixes.push(("Refresh the backup boot sector".into(), base + m.backup * m.bps, bs.clone()));
        }
        _ => {}
    }
    let g = g.unwrap();
    r.kind = format!("FAT{}", g.bits);
    r.clusters = g.clusters;
    r.cluster_size = g.csize();
    if g.fatsz * g.bps > 512 << 20 {
        bail!("FAT is implausibly large");
    }

    // FAT copies
    let mut fat = vec![0u8; (g.fatsz * g.bps) as usize];
    dev.read_at(g.fat_off(0), &mut fat)?;
    if g.nfats == 2 {
        let mut f2 = vec![0u8; fat.len()];
        dev.read_at(g.fat_off(1), &mut f2)?;
        let diff = fat.chunks(g.bps as usize).zip(f2.chunks(g.bps as usize)).filter(|(a, b)| a != b).count();
        if diff > 0 {
            r.issues.push(format!("The two FAT copies differ in {diff} sector(s)"));
            r.fixes.push(("Copy FAT #1 over FAT #2".into(), g.fat_off(1), fat.clone()));
        }
    }
    // clean-shutdown flag in FAT entry 1
    let (flag_ok, fix_entry1) = match g.bits {
        32 => {
            let v = le32(&fat, 4);
            (v & 0x0800_0000 != 0, (v | 0x0800_0000) as u32)
        }
        16 => {
            let v = le16(&fat, 2);
            (v & 0x8000 != 0, (v | 0x8000) as u32)
        }
        _ => (true, 0),
    };
    if !flag_ok {
        r.issues.push("Volume was not cleanly removed (dirty flag set)".into());
        let mut s = fat[..g.bps as usize].to_vec();
        if g.bits == 32 {
            s[4..8].copy_from_slice(&fix_entry1.to_le_bytes());
        } else {
            s[2..4].copy_from_slice(&(fix_entry1 as u16).to_le_bytes());
        }
        for i in 0..g.nfats {
            r.fixes.push(("Mark the volume clean".into(), g.fat_off(i), s.clone()));
        }
    }

    // Walk the directory tree.
    let max = g.clusters + 2;
    let mut owner: Vec<u32> = vec![0; max as usize]; // 0 = free, else index into names
    let mut names: Vec<String> = vec![String::new()];
    let mut stack: Vec<(Option<u64>, String)> = vec![(if g.bits == 32 { Some(g.root_cluster) } else { None }, String::new())];
    let mut issues_left = 200; // cap the message list on badly damaged volumes
    let mut note = |r: &mut Report, s: String| {
        if issues_left > 0 {
            r.issues.push(s);
        } else if issues_left == 0 {
            r.issues.push("… more problems not listed".into());
        }
        issues_left -= 1;
    };
    // Follow a chain, claiming its clusters. Returns the number of clusters.
    let chain = |start: u64, id: u32, path: &str, owner: &mut Vec<u32>, names: &Vec<String>, r: &mut Report, note: &mut dyn FnMut(&mut Report, String)| -> u64 {
        let mut c = start;
        let mut n = 0u64;
        while c >= 2 && c < max {
            if owner[c as usize] == id {
                note(r, format!("{path}: cluster chain loops back on itself"));
                break;
            }
            if owner[c as usize] != 0 {
                note(r, format!("{path}: cross-linked with {} at cluster {c}", names[owner[c as usize] as usize]));
                break;
            }
            owner[c as usize] = id;
            n += 1;
            let v = g.get(&fat, c);
            if g.eoc(v) {
                return n;
            }
            if v == 0 || g.bad(v) || v >= max {
                note(r, format!("{path}: cluster chain is broken at cluster {c}"));
                return n;
            }
            c = v;
        }
        if c != start && (c < 2 || c >= max) {
            note(r, format!("{path}: chain points outside the volume"));
        }
        n
    };
    let mut seen_dirs = std::collections::HashSet::new();
    let mut root_done = false;
    while let Some((start, path)) = stack.pop() {
        let raw = match start {
            None => {
                let mut b = vec![0u8; (g.root_entries * 32) as usize];
                dev.read_at(g.root_off(), &mut b)?;
                b
            }
            Some(c) => {
                if !seen_dirs.insert(c) {
                    continue;
                }
                if !root_done {
                    names.push("/".into());
                    let id = names.len() as u32 - 1;
                    chain(c, id, "/", &mut owner, &names, &mut r, &mut note);
                }
                let mut b = Vec::new();
                let mut cur = c;
                let mut k = 0;
                while cur >= 2 && cur < max && k < 65536 {
                    let mut s = vec![0u8; g.csize() as usize];
                    dev.read_at(g.cl_off(cur), &mut s)?;
                    b.extend_from_slice(&s);
                    let v = g.get(&fat, cur);
                    if g.eoc(v) || v < 2 {
                        break;
                    }
                    cur = v;
                    k += 1;
                }
                b
            }
        };
        root_done = true;
        for e in raw.chunks_exact(32) {
            if e[0] == 0 {
                break;
            }
            if e[0] == 0xE5 || e[11] == 0x0F || e[11] & 0x08 != 0 || e[0] == b'.' {
                continue;
            }
            let name = format!("{path}/{}", name83(e));
            let first = (le16(e, 20) << 16 | le16(e, 26)) & if g.bits == 32 { 0x0FFF_FFFF } else { 0xFFFF };
            let size = le32(e, 28);
            names.push(name.clone());
            let id = names.len() as u32 - 1;
            if e[11] & 0x10 != 0 {
                r.dirs += 1;
                if first < 2 || first >= max {
                    note(&mut r, format!("{name}: directory has an invalid start cluster"));
                    continue;
                }
                chain(first, id, &name, &mut owner, &names, &mut r, &mut note);
                stack.push((Some(first), name));
            } else {
                r.files += 1;
                if size == 0 {
                    continue;
                }
                if first < 2 || first >= max {
                    note(&mut r, format!("{name}: file has an invalid start cluster"));
                    continue;
                }
                let n = chain(first, id, &name, &mut owner, &names, &mut r, &mut note);
                let need = size.div_ceil(g.csize());
                if n < need {
                    note(&mut r, format!("{name}: size says {need} cluster(s) but the chain has only {n}"));
                } else if n > need {
                    note(&mut r, format!("{name}: chain has {n} cluster(s), more than its size needs ({need})"));
                }
            }
        }
    }

    // Lost clusters: allocated in the FAT, owned by nothing.
    let (mut lost, mut chains) = (0u64, 0u64);
    let mut pointed = vec![false; max as usize];
    for c in 2..max {
        let v = g.get(&fat, c);
        if v >= 2 && v < max && owner[c as usize] == 0 {
            pointed[v as usize] = true;
        }
    }
    for c in 2..max {
        let v = g.get(&fat, c);
        if v == 0 {
            r.free += 1;
        } else if !g.bad(v) && owner[c as usize] == 0 {
            lost += 1;
            if !pointed[c as usize] {
                chains += 1;
            }
        }
    }
    let mut free_after = r.free;
    if lost > 0 {
        note(&mut r, format!("{lost} lost cluster(s) in {chains} chain(s) ({}) are allocated but belong to no file", crate::util::human(lost * g.csize())));
        if let Some(fx) = save_lost(dev, &g, &fat, &owner, &pointed, max)? {
            free_after -= 1; // the new FOUND.nnn directory takes one cluster
            r.fixes.extend(fx);
        }
    }

    // FSInfo free count
    if g.bits == 32 && g.fsinfo > 0 && g.fsinfo < g.reserved {
        let mut fi = vec![0u8; 512];
        dev.read_at(base + g.fsinfo * g.bps, &mut fi)?;
        if le32(&fi, 0) == 0x4161_5252 && le32(&fi, 484) == 0x6141_7272 {
            let stored = le32(&fi, 488);
            if stored != 0xFFFF_FFFF && stored != free_after {
                if stored != r.free {
                    r.issues.push(format!("FSInfo free count is {stored}, actual free clusters {}", r.free));
                }
                fi[488..492].copy_from_slice(&(free_after as u32).to_le_bytes());
                r.fixes.push(("Correct the FSInfo free-cluster count".into(), base + g.fsinfo * g.bps, fi));
            }
        }
    }
    Ok(r)
}

/// FAT date and time words for "now".
fn fat_now() -> (u16, u16) {
    use chrono::{Datelike, Timelike};
    let t = chrono::Local::now();
    let date = (((t.year().clamp(1980, 2107) - 1980) as u16) << 9) | ((t.month() as u16) << 5) | t.day() as u16;
    let time = ((t.hour() as u16) << 11) | ((t.minute() as u16) << 5) | (t.second() as u16 / 2);
    (date, time)
}

fn dir_entry(name: &[u8; 11], attr: u8, cluster: u64, size: u64, bits: u32) -> [u8; 32] {
    let (d, t) = fat_now();
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    e[14..16].copy_from_slice(&t.to_le_bytes());
    e[16..18].copy_from_slice(&d.to_le_bytes());
    e[18..20].copy_from_slice(&d.to_le_bytes());
    if bits == 32 {
        e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    }
    e[22..24].copy_from_slice(&t.to_le_bytes());
    e[24..26].copy_from_slice(&d.to_le_bytes());
    e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    e[28..32].copy_from_slice(&(size.min(u32::MAX as u64) as u32).to_le_bytes());
    e
}

/// chkdsk-style recovery: list each well-formed lost chain as FOUND.nnn\FILEnnnn.CHK.
/// Nothing is freed; the data just becomes reachable again. Returns the writes, or
/// None when it can't be done safely (FAT12, no free cluster, full root directory).
fn save_lost(dev: &mut dyn BlockDev, g: &Geo, fat: &[u8], owner: &[u32], pointed: &[bool], max: u64) -> Result<Option<Vec<(String, u64, Vec<u8>)>>> {
    if g.bits == 12 {
        return Ok(None);
    }
    // Well-formed chains: every cluster lost, no repeats, ends in end-of-chain.
    let mut found: Vec<(u64, u64)> = Vec::new();
    for c in 2..max {
        let v = g.get(fat, c);
        if v == 0 || g.bad(v) || owner[c as usize] != 0 || pointed[c as usize] {
            continue;
        }
        let (mut cur, mut n) = (c, 0u64);
        let ok = loop {
            if cur < 2 || cur >= max || owner[cur as usize] != 0 || n > max {
                break false;
            }
            n += 1;
            let nx = g.get(fat, cur);
            if g.eoc(nx) {
                break true;
            }
            if nx == 0 || g.bad(nx) {
                break false;
            }
            cur = nx;
        };
        if ok {
            found.push((c, n));
        }
    }
    let per_dir = (g.csize() / 32 - 2) as usize;
    if found.is_empty() {
        return Ok(None);
    }
    found.truncate(per_dir.min(9999));
    let Some(dircl) = (2..max).find(|&c| g.get(fat, c) == 0) else { return Ok(None) };

    // Root directory: a free slot, and a FOUND.nnn name not yet used.
    let mut slots: Vec<u64> = Vec::new(); // absolute offsets of root entries
    let mut raw = Vec::new();
    if g.bits == 32 {
        let mut c = g.root_cluster;
        let mut k = 0;
        while c >= 2 && c < max && k < 65536 {
            let mut b = vec![0u8; g.csize() as usize];
            dev.read_at(g.cl_off(c), &mut b)?;
            slots.extend((0..b.len() as u64 / 32).map(|i| g.cl_off(c) + i * 32));
            raw.extend_from_slice(&b);
            let v = g.get(fat, c);
            if g.eoc(v) || v < 2 {
                break;
            }
            c = v;
            k += 1;
        }
    } else {
        raw = vec![0u8; (g.root_entries * 32) as usize];
        dev.read_at(g.root_off(), &mut raw)?;
        slots.extend((0..g.root_entries).map(|i| g.root_off() + i * 32));
    }
    let ents: Vec<&[u8]> = raw.chunks_exact(32).collect();
    let Some(slot) = ents.iter().position(|e| e[0] == 0 || e[0] == 0xE5) else { return Ok(None) };
    let used_names: Vec<&[u8]> = ents.iter().take_while(|e| e[0] != 0).map(|e| &e[..11]).collect();
    let Some(num) = (0..1000).find(|i| !used_names.contains(&format!("FOUND   {i:03}").as_bytes())) else { return Ok(None) };
    let dname: [u8; 11] = format!("FOUND   {num:03}").as_bytes().try_into().unwrap();

    let mut dir = vec![0u8; g.csize() as usize];
    dir[..32].copy_from_slice(&dir_entry(b".          ", 0x10, dircl, 0, g.bits));
    dir[32..64].copy_from_slice(&dir_entry(b"..         ", 0x10, 0, 0, g.bits));
    for (i, (start, n)) in found.iter().enumerate() {
        let name: [u8; 11] = format!("FILE{i:04}CHK").as_bytes().try_into().unwrap();
        let o = 64 + i * 32;
        dir[o..o + 32].copy_from_slice(&dir_entry(&name, 0x20, *start, n * g.csize(), g.bits));
    }
    let what = format!("Save {} lost chain(s) as FOUND.{num:03}\\FILEnnnn.CHK files", found.len());
    let mut w = vec![
        (what.clone(), g.cl_off(dircl), dir),
        (what.clone(), slots[slot], dir_entry(&dname, 0x10, dircl, 0, g.bits).to_vec()),
    ];
    for i in 0..g.nfats {
        let (o, bytes) = if g.bits == 32 {
            let keep = le32(fat, (dircl * 4) as usize) & 0xF000_0000;
            (dircl * 4, ((keep | 0x0FFF_FFFF) as u32).to_le_bytes().to_vec())
        } else {
            (dircl * 2, 0xFFFFu16.to_le_bytes().to_vec())
        };
        w.push((what.clone(), g.fat_off(i) + o, bytes));
    }
    Ok(Some(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdformat::{plan, tests::Sparse, FsKind};

    const PS: u64 = 4 << 20; // partition start from sdformat

    struct Vol {
        d: Sparse,
        bs: Vec<u8>,
    }
    impl Vol {
        fn new() -> Vol {
            let p = plan(2 << 30, FsKind::Fat32, "T", 1).unwrap();
            let mut d = Sparse::new(2 << 30);
            d.apply(&p);
            let mut bs = vec![0u8; 512];
            d.read_at(PS, &mut bs).unwrap();
            Vol { d, bs }
        }
        fn g(&self) -> Geo {
            geo(&self.bs, PS, (2 << 30) - PS).unwrap()
        }
        fn w(&mut self, off: u64, b: &[u8]) {
            for (i, c) in b.iter().enumerate() {
                let a = off + i as u64;
                self.d.sec.entry(a / 512).or_insert([0u8; 512])[(a % 512) as usize] = *c;
            }
        }
        fn set_fat(&mut self, c: u64, v: u32) {
            let g = self.g();
            for i in 0..2 {
                self.w(g.fat_off(i) + c * 4, &v.to_le_bytes());
            }
        }
        /// Add a root-dir file entry #slot with a chain of `n` clusters starting at `first`.
        fn file(&mut self, slot: u64, name: &[u8; 11], first: u64, n: u64, size: u32) {
            let g = self.g();
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(name);
            e[11] = 0x20;
            e[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
            e[26..28].copy_from_slice(&(first as u16).to_le_bytes());
            e[28..32].copy_from_slice(&size.to_le_bytes());
            self.w(g.cl_off(2) + slot * 32, &e);
            for c in first..first + n {
                self.set_fat(c, if c + 1 == first + n { 0x0FFF_FFFF } else { c as u32 + 1 });
            }
        }
        fn fix_fsinfo(&mut self) {
            let r = check(&mut self.d, PS, (2 << 30) - PS).unwrap();
            for (_, off, b) in r.fixes {
                self.w(off, &b);
            }
        }
    }

    #[test]
    fn fresh_format_is_clean() {
        let mut v = Vol::new();
        let r = check(&mut v.d, PS, (2 << 30) - PS).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        assert_eq!(r.kind, "FAT32");
    }

    #[test]
    fn finds_and_repairs_problems() {
        let mut v = Vol::new();
        let cs = v.g().csize() as u32;
        v.file(1, b"GOOD    JPG", 10, 3, 3 * cs - 100);
        v.fix_fsinfo(); // a consistent volume with one file
        assert!(check(&mut v.d, PS, (2 << 30) - PS).unwrap().issues.is_empty());

        v.file(2, b"SHORT   TXT", 20, 1, 3 * cs); // chain shorter than size
        v.file(3, b"CROSS   BIN", 12, 1, 100); // shares GOOD.JPG's last cluster
        v.set_fat(40, 41); // lost chain 40-41
        v.set_fat(41, 0x0FFF_FFFF);
        let g = v.g();
        v.w(g.fat_off(1) + 4000, &[9, 9, 9, 9]); // FAT copies differ
        v.w(g.fat_off(0) + 4, &0x0700_0000u32.to_le_bytes()); // dirty flag (FAT1)
        v.w(PS, &[0u8; 512]); // main boot sector destroyed
        let r = check(&mut v.d, PS, (2 << 30) - PS).unwrap();
        let all = r.issues.join("\n");
        for want in ["Boot sector is damaged", "FAT copies differ", "not cleanly", "/SHORT.TXT: size says 3", "/CROSS.BIN: cross-linked with /GOOD.JPG", "lost cluster(s) in 1 chain", "FSInfo free count"] {
            assert!(all.contains(want), "missing '{want}' in:\n{all}");
        }
        // Apply the safe repairs; afterwards only the data problems remain.
        for (_, off, b) in &r.fixes {
            v.w(*off, b);
        }
        let r2 = check(&mut v.d, PS, (2 << 30) - PS).unwrap();
        let all2 = r2.issues.join("\n");
        assert!(r2.fixes.is_empty(), "{:?}", r2.fixes.iter().map(|f| &f.0).collect::<Vec<_>>());
        for gone in ["Boot sector", "FAT copies", "not cleanly", "FSInfo"] {
            assert!(!all2.contains(gone), "'{gone}' still reported:\n{all2}");
        }
        assert!(all2.contains("cross-linked"), "{all2}");
        assert!(!all2.contains("lost cluster"), "lost chain should now be a file:
{all2}");
        // The lost chain 40-41 is now FOUND.000\FILE0000.CHK, two clusters long.
        let fat = crate::fs::fat::Fat::open(&mut v.d, PS, (2 << 30) - PS).unwrap().unwrap();
        let root = fat.root_dir(&mut v.d).unwrap();
        assert!(root.iter().any(|e| e.name == "found.000" && e.attr & 0x10 != 0), "{:?}", root.iter().map(|e| &e.name).collect::<Vec<_>>());
    }
}
