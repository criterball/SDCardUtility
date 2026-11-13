//! Quick fake-capacity check.
//!
//! Fake cards report a bigger size than the flash they really have. Writes past the real
//! size are either discarded or wrap around onto lower addresses (the controller ignores
//! the high address bits). Reading the card can't reveal this; only writing can.
//!
//! The check, which is non-destructive when the card behaves:
//! 1. Save the original contents of ~128–256 test areas spread over the whole card.
//! 2. Write a unique, verifiable pattern to every area (each 512-byte block carries a
//!    per-run nonce and its own address).
//! 3. Read every area back and classify it.
//! 4. Put the original contents back (in reverse write order, so wrapped writes are undone
//!    correctly too) and read them back to confirm.
//!
//! Areas sit at offset 0 and every multiple of a power-of-two spacing. Under address
//! truncation (mod 2^k), a wrapped write therefore lands exactly on another test area, where
//! the collision is detected. Discarded writes are detected directly.

use crate::device::RawDisk;
use crate::disk::{self, DiskInfo};
use crate::job::Progress;
use crate::util::{human, le64, AlignedBuf};
use anyhow::{bail, Result};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;

pub(crate) const MAGIC: &[u8; 8] = b"SDCUFAKE";
pub(crate) const BLK: usize = 512;
const MAX_SAMPLE: u64 = 256 << 10;
const TARGET_AREAS: u64 = 256;

/// Sector-level I/O a check needs. Implemented by raw disks and by test fakes.
pub trait SectorIo {
    fn size(&self) -> u64;
    fn sector(&self) -> u64;
    fn read(&mut self, off: u64, buf: &mut [u8]) -> Result<()>;
    fn write(&mut self, off: u64, buf: &[u8]) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
    /// Make sure following reads come from the card, not an OS cache.
    fn drop_cache(&mut self) {}
}

impl SectorIo for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector(&self) -> u64 {
        self.sector
    }
    fn read(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.read_aligned(off, buf)
    }
    fn write(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.write_aligned(off, buf)
    }
    fn flush(&mut self) -> Result<()> {
        RawDisk::flush(self)
    }
    fn drop_cache(&mut self) {
        RawDisk::drop_cache(self)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AreaState {
    Pending,
    /// The area kept its data.
    Good,
    /// Shares physical flash with a lower area: writes wrapped around (typical fake).
    Aliased,
    /// Data did not come back (discarded write, garbage, old data).
    Lost,
    /// The card reported an I/O error.
    Error,
}

#[derive(Default)]
pub struct FakeMap {
    pub size: u64,
    pub areas: Vec<(u64, AreaState)>,
}

pub struct Outcome {
    pub fake: bool,
    pub summary: String,
}

/// Test area offsets and the length of each area.
pub fn plan(size: u64, sector: u64) -> Result<(Vec<u64>, usize)> {
    if size < 16 << 20 {
        bail!("card is too small for the fake check");
    }
    let spacing = (size / TARGET_AREAS).next_power_of_two().max(1 << 20);
    let len = MAX_SAMPLE.min(spacing).max(sector);
    // Only grid positions: an off-grid area would never collide with a wrapped write.
    let v: Vec<u64> = (0..).map(|i| i * spacing).take_while(|&o| o + len <= size).collect();
    Ok((v, len as usize))
}

pub(crate) fn xorshift(mut x: u64) -> u64 {
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

/// Fill one 512-byte block with the pattern for absolute byte offset `off`.
pub(crate) fn pattern_block(b: &mut [u8], nonce: u64, off: u64) {
    b[0..8].copy_from_slice(MAGIC);
    b[8..16].copy_from_slice(&nonce.to_le_bytes());
    b[16..24].copy_from_slice(&off.to_le_bytes());
    let mut x = (nonce ^ off.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
    for c in b[24..].chunks_exact_mut(8) {
        x = xorshift(x);
        c.copy_from_slice(&x.to_le_bytes());
    }
}

pub(crate) fn fill_pattern(buf: &mut [u8], nonce: u64, base: u64) {
    for (k, b) in buf.chunks_exact_mut(BLK).enumerate() {
        pattern_block(b, nonce, base + (k * BLK) as u64);
    }
}

/// Which test area wrote this block? None if it isn't one of our pattern blocks.
fn block_owner(b: &[u8], nonce: u64, offs: &[u64], len: usize, scratch: &mut [u8; BLK]) -> Option<usize> {
    if &b[0..8] != MAGIC || le64(b, 8) != nonce {
        return None;
    }
    let o = le64(b, 16);
    let j = offs.partition_point(|&s| s + len as u64 <= o);
    if j >= offs.len() || offs[j] > o {
        return None;
    }
    pattern_block(scratch, nonce, o);
    (b == &scratch[..]).then_some(j)
}

/// Per-run random value stamped into every pattern block, so data from an earlier run never counts.
pub(crate) fn new_nonce() -> u64 {
    xorshift(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1)
}

/// Refuse write tests on write-protected or changed/removed cards.
pub(crate) fn check_writable(d: &DiskInfo) -> Result<()> {
    if disk::card_details(d).read_only == Some(true) {
        bail!("the card is write-protected, so it can't be write-tested");
    }
    let now = disk::list_disks()?;
    if !now.iter().any(|x| x.path == d.path && x.size == d.size) {
        bail!("card changed or was removed — refresh and select it again");
    }
    Ok(())
}

fn find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn set_state(map: &Mutex<FakeMap>, i: usize, s: AreaState) {
    map.lock().unwrap().areas[i].1 = s;
}

/// Run the check on an already-opened device. Always tries to put the original data back.
pub fn run_check(io: &mut dyn SectorIo, p: &Progress, map: &Mutex<FakeMap>) -> Result<Outcome> {
    let size = io.size();
    let (offs, len) = plan(size, io.sector())?;
    let n = offs.len();
    {
        let mut m = map.lock().unwrap();
        m.size = size;
        m.areas = offs.iter().map(|&o| (o, AreaState::Pending)).collect();
    }
    let nonce = new_nonce();
    let total = (n * len) as u64;
    p.log(format!("{n} test areas of {} each, spaced over {}", human(len as u64), human(size)));

    // 1. save originals
    p.phase("Saving original data of test areas", total);
    let mut backup: Vec<Option<AlignedBuf>> = Vec::with_capacity(n);
    let mut state = vec![AreaState::Pending; n];
    for (i, &o) in offs.iter().enumerate() {
        if p.cancel.load(Relaxed) {
            bail!("cancelled by user (nothing was written)");
        }
        let mut b = AlignedBuf::new(len);
        match io.read(o, &mut b) {
            Ok(()) => backup.push(Some(b)),
            Err(e) => {
                p.log(format!("Read error at {}: {e:#}", human(o)));
                backup.push(None);
                state[i] = AreaState::Error;
                set_state(map, i, AreaState::Error);
            }
        }
        p.add(len as u64);
    }

    // 2. write patterns
    p.phase("Writing test pattern", total);
    let mut written: Vec<usize> = Vec::with_capacity(n);
    let mut cancelled = false;
    let mut buf = AlignedBuf::new(len);
    for (i, &o) in offs.iter().enumerate() {
        if p.cancel.load(Relaxed) {
            cancelled = true;
            break;
        }
        if backup[i].is_some() {
            fill_pattern(&mut buf, nonce, o);
            // Counted as written even on error: part of the area may have changed.
            written.push(i);
            if let Err(e) = io.write(o, &buf) {
                p.log(format!("Write error at {}: {e:#}", human(o)));
                state[i] = AreaState::Error;
                set_state(map, i, AreaState::Error);
            }
        }
        p.add(len as u64);
    }
    let flushed = io.flush();

    // 3. read back and classify
    if !cancelled {
        io.drop_cache();
        p.phase("Reading test pattern back", total);
        let mut parent: Vec<usize> = (0..n).collect();
        let mut scratch = [0u8; BLK];
        for (i, &o) in offs.iter().enumerate() {
            p.add(len as u64);
            if state[i] != AreaState::Pending {
                continue;
            }
            if let Err(e) = io.read(o, &mut buf) {
                p.log(format!("Read-back error at {}: {e:#}", human(o)));
                state[i] = AreaState::Error;
                continue;
            }
            let mut lost = false;
            let mut mine = true;
            for b in buf.chunks_exact(BLK) {
                match block_owner(b, nonce, &offs, len, &mut scratch) {
                    Some(j) if j == i => {}
                    Some(j) => {
                        mine = false;
                        let (a, c) = (find(&mut parent, i), find(&mut parent, j));
                        parent[a.max(c)] = a.min(c);
                    }
                    None => lost = true,
                }
            }
            state[i] = if lost { AreaState::Lost } else if mine { AreaState::Good } else { AreaState::Pending };
        }
        // Areas that share flash: the lowest one is real, the rest are wrapped writes.
        for i in 0..n {
            if find(&mut parent, i) != i && matches!(state[i], AreaState::Good | AreaState::Pending) {
                state[i] = AreaState::Aliased;
            } else if state[i] == AreaState::Pending {
                state[i] = AreaState::Good;
            }
        }
        let mut m = map.lock().unwrap();
        for i in 0..n {
            m.areas[i].1 = state[i];
        }
    }

    // 4. restore originals, newest write first
    p.phase("Restoring original data", (written.len() * len * 2) as u64);
    let mut restore_bad = 0usize;
    for &i in written.iter().rev() {
        if let Some(b) = &backup[i] {
            if let Err(e) = io.write(offs[i], b) {
                p.log(format!("Could not restore area at {}: {e:#}", human(offs[i])));
                restore_bad += 1;
            }
        }
        p.add(len as u64);
    }
    let _ = io.flush();
    io.drop_cache();
    for &i in &written {
        if let Some(b) = &backup[i] {
            if io.read(offs[i], &mut buf).is_err() || buf[..] != b[..] {
                restore_bad += 1;
            }
        }
        p.add(len as u64);
    }
    if restore_bad > 0 {
        p.log(format!("WARNING: {restore_bad} test area(s) could not be put back exactly"));
    } else {
        p.log("Original data restored and verified".into());
    }
    let warn = if restore_bad > 0 {
        format!(" WARNING: {restore_bad} test area(s) could not be put back exactly — data on this card may be damaged.")
    } else {
        String::new()
    };
    if cancelled {
        bail!("cancelled by user — test incomplete.{}", if warn.is_empty() { " Original data restored." } else { &warn });
    }
    flushed?;

    Ok(verdict(&offs, len, &state, size, warn))
}

fn verdict(offs: &[u64], len: usize, state: &[AreaState], size: u64, warn: String) -> Outcome {
    let n = state.len();
    let bad: Vec<usize> = (0..n).filter(|&i| state[i] != AreaState::Good).collect();
    let aliased = state.iter().filter(|&&s| s == AreaState::Aliased).count();
    let wrap = if aliased > 0 { " Writes to high addresses wrapped around onto lower ones, which is typical of a fake card." } else { "" };
    let Some(&fb) = bad.first() else {
        return Outcome {
            fake: false,
            summary: format!(
                "No sign of fake capacity: all {n} test areas across the full {} kept their data. \
                 (Quick check. Run a full capacity test for complete certainty.){warn}",
                human(size)
            ),
        };
    };
    // Fake: (nearly) everything from the first failure upwards is bad.
    let top_contig = (n - fb) * 9 <= (fb..n).filter(|&i| state[i] != AreaState::Good).count() * 10;
    let summary = if top_contig && fb > 0 {
        let good_end = offs[fb - 1] + len as u64;
        format!(
            "FAKE CARD: it reports {} but data stored beyond about {} is lost. \
             Real capacity is between {} and {}; only use the first {}.{wrap}{warn}",
            human(size),
            human(offs[fb]),
            human(good_end),
            human(offs[fb]),
            human(good_end)
        )
    } else if top_contig {
        format!("Card FAILED: none of the {n} test areas kept its data. The card is broken or fake.{wrap}{warn}")
    } else {
        format!(
            "Card FAILED: {} of {n} test areas did not keep their data, scattered across the card. \
             The flash is unreliable; don't trust this card with data.{wrap}{warn}",
            bad.len()
        )
    };
    Outcome { fake: true, summary }
}

/// Job entry point: dismount, run the check, release the card.
pub fn fake_check(d: DiskInfo, p: &Progress, map: &Mutex<FakeMap>) -> Result<String> {
    check_writable(&d)?;
    p.phase("Preparing card", 0);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write_in_place(&d, &log)?;
    let r = run_check(&mut ws.disk, p, map);
    let fin = ws.finish(&log);
    let o = r?;
    fin?;
    if o.fake {
        bail!("{}", o.summary);
    }
    Ok(o.summary)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// In-memory card. `real` bytes of flash; addresses >= real either wrap (mod real) or
    /// are discarded (reads return zeros).
    pub(crate) struct MemCard {
        pub data: Vec<u8>,
        pub reported: u64,
        pub wrap: bool,
        /// Bytes that read back flipped (failing flash cells).
        pub corrupt: Vec<u64>,
    }
    impl MemCard {
        pub(crate) fn new(real: usize, reported: u64, wrap: bool) -> Self {
            let mut x = 0x1234_5678u64;
            let data = (0..real)
                .map(|_| {
                    x = xorshift(x);
                    x as u8
                })
                .collect();
            Self { data, reported, wrap, corrupt: Vec::new() }
        }
        fn map(&self, off: u64) -> Option<usize> {
            let r = self.data.len() as u64;
            if off < r {
                Some(off as usize)
            } else if self.wrap {
                Some((off % r) as usize)
            } else {
                None
            }
        }
    }
    impl SectorIo for MemCard {
        fn size(&self) -> u64 {
            self.reported
        }
        fn sector(&self) -> u64 {
            512
        }
        fn read(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
            for (k, b) in buf.iter_mut().enumerate() {
                let a = off + k as u64;
                *b = self.map(a).map(|i| self.data[i]).unwrap_or(0) ^ if self.corrupt.contains(&a) { 0xFF } else { 0 };
            }
            Ok(())
        }
        fn write(&mut self, off: u64, buf: &[u8]) -> Result<()> {
            for (k, &b) in buf.iter().enumerate() {
                if let Some(i) = self.map(off + k as u64) {
                    self.data[i] = b;
                }
            }
            Ok(())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn check(card: &mut MemCard) -> (Outcome, Vec<AreaState>) {
        let p = Progress::new(false);
        let m = Mutex::new(FakeMap::default());
        let o = run_check(card, &p, &m).unwrap();
        let s = m.lock().unwrap().areas.iter().map(|a| a.1).collect();
        (o, s)
    }

    const MB: u64 = 1 << 20;

    #[test]
    fn genuine_card_passes_and_is_unchanged() {
        let mut c = MemCard::new((256 * MB) as usize, 256 * MB, false);
        let before = c.data.clone();
        let (o, s) = check(&mut c);
        assert!(!o.fake, "{}", o.summary);
        assert!(s.iter().all(|&x| x == AreaState::Good));
        assert!(c.data == before, "original data must be restored");
    }

    #[test]
    fn wrapping_fake_detected_and_restored() {
        // 64 MiB of flash pretending to be 1 GiB, wrapping mod 64 MiB (address truncation)
        let mut c = MemCard::new((64 * MB) as usize, 1024 * MB, true);
        let before = c.data.clone();
        let (o, s) = check(&mut c);
        assert!(o.fake, "{}", o.summary);
        assert!(o.summary.starts_with("FAKE CARD"), "{}", o.summary);
        assert!(s.contains(&AreaState::Aliased));
        let (offs, _) = plan(1024 * MB, 512).unwrap();
        let first_bad = offs.iter().zip(&s).find(|(_, &st)| st != AreaState::Good).unwrap().0;
        assert_eq!(*first_bad, 64 * MB, "{}", o.summary);
        assert!(c.data == before, "wrapped writes must be undone");
    }

    #[test]
    fn wrapping_fake_smaller_than_spacing() {
        // 8 MiB real, reports 4 GiB: spacing (16 MiB) is bigger than the real flash
        let mut c = MemCard::new((8 * MB) as usize, 4096 * MB, true);
        let before = c.data.clone();
        let (o, _) = check(&mut c);
        assert!(o.fake, "{}", o.summary);
        assert!(c.data == before);
    }

    #[test]
    fn odd_size_wrap_never_damages_data() {
        // Wraps at a size that isn't on the test grid: may go undetected, but must stay safe.
        let mut c = MemCard::new((61 * MB + 512 * 1024) as usize, 1024 * MB, true);
        let before = c.data.clone();
        let (o, _) = check(&mut c);
        assert!(!o.summary.contains("WARNING"), "{}", o.summary);
        assert!(c.data == before);
    }

    #[test]
    fn discarding_fake_detected() {
        let mut c = MemCard::new((100 * MB) as usize, 1024 * MB, false);
        let before = c.data.clone();
        let (o, s) = check(&mut c);
        assert!(o.summary.starts_with("FAKE CARD"), "{}", o.summary);
        assert!(s.contains(&AreaState::Lost));
        assert!(c.data == before);
    }

    #[test]
    fn plan_covers_card() {
        for size in [16 * MB, 1000 * MB, 31_914_983_424u64, 2_000_000_000_000] {
            let (v, len) = plan(size, 512).unwrap();
            assert_eq!(v[0], 0);
            assert!(*v.last().unwrap() + len as u64 <= size);
            assert!(size - *v.last().unwrap() <= 2 * (v[1] - v[0]), "areas must reach the end of the card");
            assert!(v.len() >= 16 &&v.len() <= TARGET_AREAS as usize + 1, "{size}: {}", v.len());
        }
    }
}
