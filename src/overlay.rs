//! Copy-on-write view of a read-only device.
//!
//! Writes land in 4 KiB pages held in memory; "remaps" make a byte range read from
//! another place of the same view (used to move file data without copying it).
//! The device underneath is never written. Used to shrink a filesystem on its way
//! into a backup image while the source card stays untouched.

use crate::device::BlockDev;
use anyhow::{bail, Result};
use std::collections::BTreeMap;

const PS: u64 = 4096;

pub struct Overlay<'a> {
    lower: &'a mut dyn BlockDev,
    pages: BTreeMap<u64, Vec<u8>>,
    /// dst start -> (len, src start); ranges never overlap each other
    remaps: BTreeMap<u64, (u64, u64)>,
}

impl<'a> Overlay<'a> {
    pub fn new(lower: &'a mut dyn BlockDev) -> Self {
        Self { lower, pages: BTreeMap::new(), remaps: BTreeMap::new() }
    }

    /// Forget every write and remap: the view reads the device as it is again.
    pub fn discard(&mut self) {
        self.pages.clear();
        self.remaps.clear();
    }

    /// Bytes held in memory by written pages.
    pub fn dirty_bytes(&self) -> u64 {
        self.pages.len() as u64 * PS
    }

    pub fn write_at(&mut self, off: u64, data: &[u8]) -> Result<()> {
        let end = off + data.len() as u64;
        if end > self.lower.size() {
            bail!("overlay write beyond end of device");
        }
        let mut pos = off;
        while pos < end {
            let pg = pos / PS;
            let ps = pg * PS;
            if !self.pages.contains_key(&pg) {
                let n = PS.min(self.lower.size() - ps) as usize;
                let mut b = vec![0u8; PS as usize];
                self.read_at(ps, &mut b[..n])?;
                self.pages.insert(pg, b);
            }
            let n = (end.min(ps + PS) - pos) as usize;
            let page = self.pages.get_mut(&pg).unwrap();
            let s = (pos - ps) as usize;
            page[s..s + n].copy_from_slice(&data[(pos - off) as usize..(pos - off) as usize + n]);
            pos += n as u64;
        }
        Ok(())
    }

    /// From now on, reading [dst, dst+len) returns what [src, src+len) holds.
    /// `src` must not itself be a remap destination.
    pub fn remap(&mut self, dst: u64, src: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let overlaps = |m: &BTreeMap<u64, (u64, u64)>, a: u64, b: u64| {
            m.range(..b).next_back().is_some_and(|(&d, &(l, _))| d + l > a)
        };
        if overlaps(&self.remaps, dst, dst + len) {
            bail!("internal: overlapping remap at {dst}");
        }
        if overlaps(&self.remaps, src, src + len) {
            bail!("internal: remap source is itself remapped ({src})");
        }
        if src < dst + len && dst < src + len {
            bail!("internal: remap onto itself");
        }
        self.remaps.insert(dst, (len, src));
        // Pages already written inside dst would hide the new data: drop whole ones,
        // refresh the remapped part of partial ones.
        let (p0, p1) = (dst / PS, (dst + len - 1) / PS);
        let keys: Vec<u64> = self.pages.range(p0..=p1).map(|(&k, _)| k).collect();
        for k in keys {
            let (ps, pe) = (k * PS, k * PS + PS);
            if ps >= dst && pe <= dst + len {
                self.pages.remove(&k);
            } else {
                let (a, b) = (ps.max(dst), pe.min(dst + len));
                let mut tmp = vec![0u8; (b - a) as usize];
                self.read_at(src + (a - dst), &mut tmp)?;
                let page = self.pages.get_mut(&k).unwrap();
                page[(a - ps) as usize..(b - ps) as usize].copy_from_slice(&tmp);
            }
        }
        Ok(())
    }

    fn read_lower(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        let end = off + buf.len() as u64;
        let mut pos = off;
        while pos < end {
            let i = (pos - off) as usize;
            if let Some((&d, &(l, s))) = self.remaps.range(..=pos).next_back() {
                if pos < d + l {
                    let seg = end.min(d + l);
                    let j = (seg - off) as usize;
                    self.read_at(s + (pos - d), &mut buf[i..j])?;
                    pos = seg;
                    continue;
                }
            }
            let next = self.remaps.range(pos + 1..).next().map(|(&d, _)| d).unwrap_or(u64::MAX);
            let seg = end.min(next);
            let j = (seg - off) as usize;
            self.lower.read_at(pos, &mut buf[i..j])?;
            pos = seg;
        }
        Ok(())
    }
}

impl BlockDev for Overlay<'_> {
    fn size(&self) -> u64 {
        self.lower.size()
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        let end = off + buf.len() as u64;
        let mut pos = off;
        while pos < end {
            let pg = pos / PS;
            let i = (pos - off) as usize;
            if let Some(p) = self.pages.get(&pg) {
                let n = (end.min(pg * PS + PS) - pos) as usize;
                let s = (pos - pg * PS) as usize;
                buf[i..i + n].copy_from_slice(&p[s..s + n]);
                pos += n as u64;
                continue;
            }
            let next = self.pages.range(pg + 1..).next().map(|(&k, _)| k * PS).unwrap_or(u64::MAX);
            let seg = end.min(next);
            let j = (seg - off) as usize;
            self.read_lower(pos, &mut buf[i..j])?;
            pos = seg;
        }
        Ok(())
    }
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

    #[test]
    fn writes_and_remaps() {
        let mut m = Mem((0..65536u32).map(|i| (i % 251) as u8).collect());
        let orig = m.0.clone();
        let mut ov = Overlay::new(&mut m);
        ov.write_at(100, &[1, 2, 3]).unwrap();
        ov.write_at(8190, &[9; 10]).unwrap(); // crosses a page boundary
        ov.remap(20000, 40000, 5000).unwrap();
        ov.write_at(21000, &[7; 4]).unwrap(); // write inside remapped range
        let mut all = vec![0u8; 65536];
        ov.read_at(0, &mut all).unwrap();
        let mut want = orig.clone();
        want[100..103].copy_from_slice(&[1, 2, 3]);
        want[8190..8200].copy_from_slice(&[9; 10]);
        want.copy_within(40000..45000, 20000);
        want[21000..21004].copy_from_slice(&[7; 4]);
        assert_eq!(all, want);
        // remap over an already written page refreshes it
        ov.remap(8000, 50000, 300).unwrap();
        want.copy_within(50000..50300, 8000);
        ov.read_at(0, &mut all).unwrap();
        assert_eq!(all, want);
        drop(ov);
        assert_eq!(m.0, orig, "lower device untouched");
    }
}
