//! Read-only FAT12/16/32: used-cluster map, volume label, root directory, small file reads.

use crate::device::BlockDev;
use crate::util::{le16, le32, Ranges};
use anyhow::Result;

pub struct Fat {
    base: u64,
    #[allow(dead_code)]
    bps: u64,
    cluster: u64,
    bits: u32,
    fat: Vec<u8>,
    clusters: u32,
    data_off: u64,      // byte offset of cluster 2 (relative to partition)
    root_off: u64,      // FAT12/16 fixed root dir
    root_len: u64,
    root_cluster: u32,  // FAT32
    pub label: String,
}

pub struct DirEnt {
    pub name: String, // lower-case 8.3 name
    pub attr: u8,
    pub cluster: u32,
    pub size: u32,
}

impl Fat {
    pub fn open(dev: &mut dyn BlockDev, base: u64, part_size: u64) -> Result<Option<Fat>> {
        let mut bs = [0u8; 512];
        dev.read_at(base, &mut bs)?;
        if bs[510] != 0x55 || bs[511] != 0xAA {
            return Ok(None);
        }
        let bps = le16(&bs, 11) as u64;
        let spc = bs[13] as u64;
        let reserved = le16(&bs, 14) as u64;
        let nfats = bs[16] as u64;
        let root_entries = le16(&bs, 17) as u64;
        let tot = if le16(&bs, 19) != 0 { le16(&bs, 19) as u64 } else { le32(&bs, 32) as u64 };
        let fatsz = if le16(&bs, 22) != 0 { le16(&bs, 22) as u64 } else { le32(&bs, 36) as u64 };
        if ![512, 1024, 2048, 4096].contains(&bps) || spc == 0 || !spc.is_power_of_two() || !(1..=2).contains(&nfats) || reserved == 0 || fatsz == 0 {
            return Ok(None);
        }
        if tot * bps > part_size + bps {
            return Ok(None);
        }
        let root_secs = (root_entries * 32).div_ceil(bps);
        let first_data = reserved + nfats * fatsz + root_secs;
        if tot <= first_data {
            return Ok(None);
        }
        let clusters = ((tot - first_data) / spc) as u32;
        let bits = if clusters < 4085 { 12 } else if clusters < 65525 { 16 } else { 32 };
        let fat_bytes = (fatsz * bps).min(256 << 20) as usize;
        let mut fat = vec![0u8; fat_bytes];
        dev.read_at(base + reserved * bps, &mut fat)?;
        let mut f = Fat {
            base,
            bps,
            cluster: spc * bps,
            bits,
            fat,
            clusters,
            data_off: first_data * bps,
            root_off: (reserved + nfats * fatsz) * bps,
            root_len: root_secs * bps,
            root_cluster: if bits == 32 { le32(&bs, 44) } else { 0 },
            label: String::new(),
        };
        let bpb_label = if bits == 32 { &bs[71..82] } else { &bs[43..54] };
        let mut label = String::from_utf8_lossy(bpb_label).trim().to_string();
        if let Ok(ents) = f.root_dir(dev) {
            if let Some(v) = ents.iter().find(|e| e.attr & 0x08 != 0 && e.attr != 0x0F) {
                label = v.name.replace('.', "").to_uppercase();
            }
        }
        if label == "NO NAME" {
            label.clear();
        }
        f.label = label;
        Ok(Some(f))
    }

    pub fn bits(&self) -> u32 {
        self.bits
    }

    fn entry(&self, c: u32) -> u32 {
        let c = c as usize;
        match self.bits {
            32 => self.fat.get(c * 4..c * 4 + 4).map(|b| le32(b, 0) & 0x0FFF_FFFF).unwrap_or(0),
            16 => self.fat.get(c * 2..c * 2 + 2).map(|b| le16(b, 0) as u32).unwrap_or(0),
            _ => {
                let o = c + c / 2;
                let Some(b) = self.fat.get(o..o + 2) else { return 0 };
                let v = le16(b, 0) as u32;
                if c & 1 == 1 { v >> 4 } else { v & 0xFFF }
            }
        }
    }

    fn is_eoc(&self, v: u32) -> bool {
        match self.bits {
            32 => v >= 0x0FFF_FFF8,
            16 => v >= 0xFFF8,
            _ => v >= 0xFF8,
        }
    }

    /// Absolute byte ranges that hold data: boot area, FATs, root dir, allocated clusters.
    pub fn used_ranges(&self) -> Ranges {
        let mut r = Ranges::default();
        r.push(self.base, self.base + self.data_off);
        let mut run: Option<u32> = None;
        for c in 2..self.clusters + 2 {
            let used = self.entry(c) != 0;
            match (used, run) {
                (true, None) => run = Some(c),
                (false, Some(s)) => {
                    r.push(self.cl_off(s), self.cl_off(c));
                    run = None;
                }
                _ => {}
            }
        }
        if let Some(s) = run {
            r.push(self.cl_off(s), self.cl_off(self.clusters + 2));
        }
        r.normalize(0);
        r
    }

    fn cl_off(&self, c: u32) -> u64 {
        self.base + self.data_off + (c as u64 - 2) * self.cluster
    }

    fn read_chain(&self, dev: &mut dyn BlockDev, start: u32, limit: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut c = start;
        let mut guard = 0;
        while c >= 2 && c < self.clusters + 2 && out.len() < limit && guard < 1_000_000 {
            let mut b = vec![0u8; self.cluster as usize];
            dev.read_at(self.cl_off(c), &mut b)?;
            out.extend_from_slice(&b);
            let n = self.entry(c);
            if self.is_eoc(n) || n < 2 {
                break;
            }
            c = n;
            guard += 1;
        }
        Ok(out)
    }

    pub fn root_dir(&self, dev: &mut dyn BlockDev) -> Result<Vec<DirEnt>> {
        let raw = if self.bits == 32 {
            self.read_chain(dev, self.root_cluster, 4 << 20)?
        } else {
            let mut b = vec![0u8; self.root_len as usize];
            dev.read_at(self.base + self.root_off, &mut b)?;
            b
        };
        let mut v = Vec::new();
        for e in raw.chunks_exact(32) {
            if e[0] == 0 {
                break;
            }
            if e[0] == 0xE5 || e[11] == 0x0F {
                continue;
            }
            let base = String::from_utf8_lossy(&e[0..8]).trim_end().to_string();
            let ext = String::from_utf8_lossy(&e[8..11]).trim_end().to_string();
            let name = if ext.is_empty() { base } else { format!("{base}.{ext}") }.to_lowercase();
            v.push(DirEnt {
                name,
                attr: e[11],
                cluster: ((le16(e, 20) as u32) << 16) | le16(e, 26) as u32,
                size: le32(e, 28),
            });
        }
        Ok(v)
    }

    pub fn read_file(&self, dev: &mut dyn BlockDev, e: &DirEnt, limit: usize) -> Result<Vec<u8>> {
        let mut d = self.read_chain(dev, e.cluster, limit.min(e.size as usize))?;
        d.truncate(e.size as usize);
        Ok(d)
    }
}
