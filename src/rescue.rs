//! Rescue reading for failing cards (ddrescue style, simplified).
//!
//! `RescueDev` wraps any `BlockDev` so that reads never fail. A read that errors
//! is retried in 64 KiB pieces, and pieces that still fail are read one 512-byte
//! sector at a time (with a few retries). Sectors that cannot be read at all are
//! returned as zeros and recorded, so the backup can carry on and report exactly
//! which byte ranges of the image are missing.

use crate::device::BlockDev;
use crate::util::Ranges;
use anyhow::{bail, Result};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

const PIECE: usize = 64 * 1024;
const SECTOR: usize = 512;
/// This much unreadable data in a row means the card has died or was removed.
const DEAD_RUN: u64 = 32 << 20;

pub struct RescueDev<'a, D: BlockDev> {
    pub inner: D,
    /// Extra attempts per sector after the first failure.
    pub retries: u32,
    /// Off = plain pass-through (errors propagate), for normal backups.
    pub active: bool,
    bad: Ranges,
    /// Number of failed read calls (all levels), for the log.
    pub errors: u64,
    /// Checked between sector retries so Cancel works inside a damaged area.
    pub stop: Option<&'a AtomicBool>,
    dead_run: u64,
}

impl<'a, D: BlockDev> RescueDev<'a, D> {
    pub fn new(inner: D, retries: u32) -> Self {
        Self { inner, retries, active: true, bad: Ranges::default(), errors: 0, stop: None, dead_run: 0 }
    }

    /// Unreadable byte ranges found so far (sorted, merged).
    pub fn bad(&self) -> &Ranges {
        &self.bad
    }

    fn try_read(&mut self, off: u64, buf: &mut [u8]) -> bool {
        match self.inner.read_at(off, buf) {
            Ok(()) => true,
            Err(_) => {
                self.errors += 1;
                false
            }
        }
    }

    fn read_sectors(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        // Sector boundaries are absolute, so an unaligned first/last piece is fine.
        let mut pos = 0usize;
        while pos < buf.len() {
            let cur = off + pos as u64;
            let n = (SECTOR - (cur % SECTOR as u64) as usize).min(buf.len() - pos);
            let s = &mut buf[pos..pos + n];
            if self.stop.is_some_and(|c| c.load(Relaxed)) {
                bail!("cancelled");
            }
            let mut ok = false;
            for _ in 0..=self.retries {
                if self.try_read(cur, s) {
                    ok = true;
                    break;
                }
            }
            if ok {
                self.dead_run = 0;
            } else {
                self.dead_run += n as u64;
                if self.dead_run >= DEAD_RUN {
                    bail!("the card stopped responding ({} in a row unreadable at offset {cur}) — it may have been removed or failed completely", crate::util::human(DEAD_RUN));
                }
                s.fill(0);
                let end = cur + n as u64;
                match self.bad.0.last_mut() {
                    Some(last) if last.1 == cur => last.1 = end, // reads run forwards: extend
                    _ => self.bad.push(cur, end),
                }
            }
            pos += n;
        }
        Ok(())
    }
}

impl<D: BlockDev> BlockDev for RescueDev<'_, D> {
    fn size(&self) -> u64 {
        self.inner.size()
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        if !self.active {
            return self.inner.read_at(off, buf);
        }
        if self.try_read(off, buf) {
            return Ok(());
        }
        let mut pos = 0usize;
        while pos < buf.len() {
            let cur = off + pos as u64;
            let n = (PIECE - (cur % PIECE as u64) as usize).min(buf.len() - pos);
            if self.try_read(cur, &mut buf[pos..pos + n]) {
                self.dead_run = 0;
            } else {
                self.read_sectors(cur, &mut buf[pos..pos + n])?;
            }
            pos += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    /// In-memory card where some sectors always fail and one fails only on its first read.
    struct Flaky {
        data: Vec<u8>,
        bad: Vec<u64>,
        flaky: Option<u64>,
        calls: u64,
    }
    impl BlockDev for Flaky {
        fn size(&self) -> u64 {
            self.data.len() as u64
        }
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
            self.calls += 1;
            let (s, e) = (off / 512, (off + buf.len() as u64).div_ceil(512));
            if self.bad.iter().any(|&b| b >= s && b < e) {
                bail!("I/O error");
            }
            if let Some(f) = self.flaky {
                if f >= s && f < e {
                    self.flaky = None;
                    bail!("transient I/O error");
                }
            }
            buf.copy_from_slice(&self.data[off as usize..off as usize + buf.len()]);
            Ok(())
        }
    }

    fn card() -> Flaky {
        let data: Vec<u8> = (0..4u64 << 20).map(|i| (i % 251) as u8 + 1).collect();
        Flaky { data, bad: vec![100, 101, 5000], flaky: Some(3000), calls: 0 }
    }

    #[test]
    fn reads_around_bad_sectors() {
        let want = card().data;
        let mut r = RescueDev::new(card(), 2);
        let mut got = vec![0u8; want.len()];
        for (i, c) in got.chunks_mut(1 << 20).enumerate() {
            r.read_at(i as u64 * (1 << 20), c).unwrap();
        }
        assert_eq!(r.bad().0, vec![(100 * 512, 102 * 512), (5000 * 512, 5001 * 512)]);
        for (i, (a, b)) in got.iter().zip(&want).enumerate() {
            let sec = i as u64 / 512;
            if [100, 101, 5000].contains(&sec) {
                assert_eq!(*a, 0, "bad sector {sec} not zero-filled");
            } else {
                assert_eq!(a, b, "byte {i} wrong");
            }
        }
        // The transient error at sector 3000 was recovered, not marked bad.
        assert!(!r.bad().0.iter().any(|&(s, e)| s <= 3000 * 512 && e > 3000 * 512));
    }

    #[test]
    fn unaligned_reads_and_clean_card() {
        let mut c = card();
        c.bad.clear();
        c.flaky = None;
        let want = c.data.clone();
        let mut r = RescueDev::new(c, 0);
        let mut buf = vec![0u8; 70_000];
        r.read_at(1234, &mut buf).unwrap();
        assert!(buf[..] == want[1234..1234 + 70_000]);
        assert!(r.bad().0.is_empty());
        assert_eq!(r.errors, 0);
        assert_eq!(r.inner.calls, 1);
    }

    #[test]
    fn dead_card_stops_instead_of_crawling() {
        let mut c = card();
        c.data = vec![1u8; 64 << 20];
        c.bad = (2048..(64u64 << 20) / 512).collect(); // everything after 1 MB fails
        let mut r = RescueDev::new(c, 0);
        let mut buf = vec![0u8; 4 << 20];
        let mut res = Ok(());
        for i in 0..16u64 {
            res = r.read_at(i * (4 << 20), &mut buf);
            if res.is_err() {
                break;
            }
        }
        let e = res.unwrap_err().to_string();
        assert!(e.contains("stopped responding"), "{e}");
    }

    #[test]
    fn cancel_inside_damaged_area() {
        let stop = AtomicBool::new(true);
        let mut r = RescueDev::new(card(), 0);
        r.stop = Some(&stop);
        let mut buf = vec![0u8; 1 << 20];
        assert!(r.read_at(0, &mut buf).is_err());
    }

    #[test]
    fn inactive_passes_errors_through() {
        let mut r = RescueDev::new(card(), 2);
        r.active = false;
        let mut buf = vec![0u8; 4096];
        assert!(r.read_at(100 * 512, &mut buf).is_err());
        assert!(r.bad().0.is_empty());
    }

    #[test]
    fn unaligned_read_over_bad_sector() {
        let mut r = RescueDev::new(card(), 0);
        let mut buf = vec![0xAAu8; 1000];
        r.read_at(100 * 512 - 300, &mut buf).unwrap(); // 300 bytes of sector 99, then 100 and part of 101
        assert_eq!(r.bad().0, vec![(100 * 512, 100 * 512 + 700)]);
        assert!(buf[300..].iter().all(|&b| b == 0));
        assert!(buf[..300].iter().all(|&b| b != 0));
    }
}
