//! Speed benchmark (non-destructive).
//!
//! Measures, at queue depth 1:
//! - sequential read and write (4 MiB requests) over a test region in the middle of the card,
//! - random 4 KiB reads anywhere on the card,
//! - random 4 KiB writes inside the test region.
//!
//! The region's original contents are read first (that read is the sequential-read
//! measurement), and written back and verified at the end, so nothing on the card changes.
//! Results are rated against the SD speed classes and the A1/A2 app-performance classes.

use crate::disk::{self, DiskInfo};
use crate::fakecheck::{check_writable, new_nonce, xorshift, SectorIo};
use crate::job::Progress;
use crate::util::{human, AlignedBuf};
use anyhow::{bail, Result};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CHUNK: usize = 4 << 20;
const IO4K: usize = 4096;

#[derive(Clone, Copy)]
pub struct BenchCfg {
    /// Size of the test region (saved, written, restored).
    pub region: u64,
    /// Duration of each random-I/O phase.
    pub secs: f64,
}

impl Default for BenchCfg {
    fn default() -> Self {
        Self { region: 256 << 20, secs: 8.0 }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BenchResult {
    /// Bytes per second.
    pub seq_read: f64,
    pub seq_write: f64,
    /// 4 KiB operations per second.
    pub rand_read: f64,
    pub rand_write: f64,
}

/// SD bus speed class the sequential write speed qualifies for (MB = 10^6 bytes).
pub fn speed_class(seq_write: f64) -> &'static str {
    let mb = seq_write / 1e6;
    match mb {
        x if x >= 90.0 => "V90",
        x if x >= 60.0 => "V60",
        x if x >= 30.0 => "U3 / V30",
        x if x >= 10.0 => "Class 10 / U1 / V10",
        x if x >= 6.0 => "Class 6 / V6",
        x if x >= 4.0 => "Class 4",
        x if x >= 2.0 => "Class 2",
        _ => "below Class 2",
    }
}

/// App-performance class (A1: 1500/500 IOPS, A2: 4000/2000 IOPS, both need 10 MB/s sustained).
pub fn app_class(r: &BenchResult) -> &'static str {
    if r.seq_write >= 10e6 && r.rand_read >= 4000.0 && r.rand_write >= 2000.0 {
        "A2"
    } else if r.seq_write >= 10e6 && r.rand_read >= 1500.0 && r.rand_write >= 500.0 {
        "A1"
    } else {
        "below A1"
    }
}

/// Test region: centred on the card, 4 MiB aligned.
fn region(size: u64, want: u64) -> Result<(u64, u64)> {
    let len = want.min(size / 4) / CHUNK as u64 * CHUNK as u64;
    if len < CHUNK as u64 {
        bail!("card is too small to benchmark");
    }
    let start = (size / 2 - len / 2) / CHUNK as u64 * CHUNK as u64;
    Ok((start, len))
}

fn rnd_off(x: &mut u64, base: u64, span: u64) -> u64 {
    *x = xorshift(*x);
    base + (*x % (span / IO4K as u64)) * IO4K as u64
}

pub fn run_bench(io: &mut dyn SectorIo, p: &Progress, cfg: BenchCfg, out: &Mutex<Option<BenchResult>>) -> Result<BenchResult> {
    let size = io.size();
    let (start, len) = region(size, cfg.region)?;
    let n = (len / CHUNK as u64) as usize;
    let dur = Duration::from_secs_f64(cfg.secs);
    let mut r = BenchResult::default();
    let mut rng = new_nonce();
    p.log(format!("Test region: {} at {} (saved and put back afterwards)", human(len), human(start)));

    // 1. sequential read = saving the region
    p.phase("Sequential read (saving test region)", len);
    let mut backup: Vec<AlignedBuf> = Vec::with_capacity(n);
    let t = Instant::now();
    for i in 0..n {
        if p.cancel.load(Relaxed) {
            bail!("cancelled by user (nothing was written)");
        }
        let mut b = AlignedBuf::new(CHUNK);
        io.read(start + (i * CHUNK) as u64, &mut b)?;
        backup.push(b);
        p.add(CHUNK as u64);
    }
    r.seq_read = len as f64 / t.elapsed().as_secs_f64().max(1e-6);
    p.log(format!("Sequential read: {}/s", human(r.seq_read as u64)));
    *out.lock().unwrap() = Some(r);

    // 2. random 4K read, whole card, read-only
    p.phase("Random 4K read", 0);
    let mut b4 = AlignedBuf::new(IO4K);
    let (t, mut ops) = (Instant::now(), 0u64);
    while t.elapsed() < dur && !p.cancel.load(Relaxed) {
        io.read(rnd_off(&mut rng, 0, size / IO4K as u64 * IO4K as u64), &mut b4)?;
        ops += 1;
    }
    r.rand_read = ops as f64 / t.elapsed().as_secs_f64().max(1e-6);
    p.log(format!("Random 4K read: {:.0} IOPS ({}/s)", r.rand_read, human((r.rand_read * IO4K as f64) as u64)));
    *out.lock().unwrap() = Some(r);
    if p.cancel.load(Relaxed) {
        bail!("cancelled by user (nothing was written)");
    }

    // 3+4. writes; from here on the region must always be restored
    let w = write_tests(io, p, start, len, n, dur, &mut rng, &mut r);
    *out.lock().unwrap() = Some(r);

    // 5. restore and verify
    p.phase("Restoring test region", len * 2);
    let mut bad = 0usize;
    for (i, b) in backup.iter().enumerate() {
        if io.write(start + (i * CHUNK) as u64, b).is_err() {
            bad += 1;
        }
        p.add(CHUNK as u64);
    }
    let _ = io.flush();
    io.drop_cache();
    let mut chk = AlignedBuf::new(CHUNK);
    for (i, b) in backup.iter().enumerate() {
        if io.read(start + (i * CHUNK) as u64, &mut chk).is_err() || chk[..] != b[..] {
            bad += 1;
        }
        p.add(CHUNK as u64);
    }
    if bad > 0 {
        bail!("WARNING: {bad} part(s) of the test region at {} could not be put back exactly — data on this card may be damaged", human(start));
    }
    p.log("Test region restored and verified".into());
    w?;
    Ok(r)
}

#[allow(clippy::too_many_arguments)]
fn write_tests(
    io: &mut dyn SectorIo,
    p: &Progress,
    start: u64,
    len: u64,
    n: usize,
    dur: Duration,
    rng: &mut u64,
    r: &mut BenchResult,
) -> Result<()> {
    // Incompressible data, so controllers that compress or dedupe can't cheat.
    let mut buf = AlignedBuf::new(CHUNK);
    let mut x = *rng | 1;
    for c in buf.chunks_exact_mut(8) {
        x = xorshift(x);
        c.copy_from_slice(&x.to_le_bytes());
    }
    p.phase("Sequential write", len);
    let t = Instant::now();
    for i in 0..n {
        if p.cancel.load(Relaxed) {
            bail!("cancelled by user");
        }
        buf[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        io.write(start + (i * CHUNK) as u64, &buf)?;
        p.add(CHUNK as u64);
    }
    io.flush()?;
    r.seq_write = len as f64 / t.elapsed().as_secs_f64().max(1e-6);
    p.log(format!("Sequential write: {}/s", human(r.seq_write as u64)));

    p.phase("Random 4K write", 0);
    let (t, mut ops) = (Instant::now(), 0u64);
    while t.elapsed() < dur {
        if p.cancel.load(Relaxed) {
            bail!("cancelled by user");
        }
        let o = rnd_off(rng, start, len);
        io.write(o, &buf[(ops as usize % 1024) * IO4K..][..IO4K])?;
        ops += 1;
    }
    io.flush()?;
    r.rand_write = ops as f64 / t.elapsed().as_secs_f64().max(1e-6);
    p.log(format!("Random 4K write: {:.0} IOPS ({}/s)", r.rand_write, human((r.rand_write * IO4K as f64) as u64)));
    Ok(())
}

pub fn summary(r: &BenchResult, usb: bool) -> String {
    let mut s = format!(
        "Sequential read {}/s, write {}/s; random 4K read {:.0} IOPS, write {:.0} IOPS. Meets: {}, {}.",
        human(r.seq_read as u64),
        human(r.seq_write as u64),
        r.rand_read,
        r.rand_write,
        speed_class(r.seq_write),
        app_class(r)
    );
    if usb {
        s.push_str(" (USB readers usually limit random I/O, so A1/A2 cards can score lower here than in a phone or a Raspberry Pi.)");
    }
    s
}

/// Job entry point.
pub fn benchmark(d: DiskInfo, p: &Progress, out: &Mutex<Option<BenchResult>>) -> Result<String> {
    check_writable(&d)?;
    p.phase("Preparing card", 0);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write_in_place(&d, &log)?;
    let r = run_bench(&mut ws.disk, p, BenchCfg::default(), out);
    let fin = ws.finish(&log);
    let r = r?;
    fin?;
    Ok(summary(&r, d.bus.to_ascii_lowercase().contains("usb")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakecheck::tests::MemCard;

    #[test]
    fn bench_leaves_card_unchanged() {
        let mut c = MemCard::new(64 << 20, 64 << 20, false);
        let before = c.data.clone();
        let p = Progress::new(false);
        let out = Mutex::new(None);
        let r = run_bench(&mut c, &p, BenchCfg { region: 8 << 20, secs: 0.05 }, &out).unwrap();
        assert!(r.seq_read > 0.0 && r.seq_write > 0.0 && r.rand_read > 0.0 && r.rand_write > 0.0, "{r:?}");
        assert!(c.data == before, "test region must be restored");
    }

    #[test]
    fn region_is_aligned_and_inside() {
        for size in [16u64 << 20, 1 << 30, 63_864_569_856] {
            let (s, l) = region(size, 256 << 20).unwrap();
            assert!(s % CHUNK as u64 == 0 && l % CHUNK as u64 == 0 && s + l <= size && l > 0);
        }
        assert!(region(8 << 20, 256 << 20).is_err());
    }

    #[test]
    fn ratings() {
        assert_eq!(speed_class(35e6), "U3 / V30");
        assert_eq!(speed_class(12e6), "Class 10 / U1 / V10");
        assert_eq!(speed_class(1e6), "below Class 2");
        let a1 = BenchResult { seq_read: 90e6, seq_write: 20e6, rand_read: 2000.0, rand_write: 600.0 };
        assert_eq!(app_class(&a1), "A1");
        let a2 = BenchResult { rand_read: 4500.0, rand_write: 2100.0, ..a1 };
        assert_eq!(app_class(&a2), "A2");
        assert_eq!(app_class(&BenchResult { seq_write: 5e6, ..a2 }), "below A1");
    }
}
