//! Full capacity test (destructive), in the spirit of H2testw / f3.
//!
//! Every 512-byte block of the card is written with a pattern that carries a per-run nonce
//! and the block's own address, then everything is read back. Each block is then:
//! - good: its own pattern came back;
//! - overwritten: a pattern for a *different* address came back, so a later write wrapped
//!   around onto it (typical fake card);
//! - lost: anything else (discarded write, garbage, stale data);
//! - error: the card reported a read error.
//!
//! Unlike the quick check this catches fakes that wrap at any size, and it measures
//! sustained write and read speed. The card is left blank afterwards.

use crate::disk::{self, DiskInfo};
use crate::fakecheck::{check_writable, fill_pattern, new_nonce, pattern_block, SectorIo, BLK, MAGIC};
use crate::job::Progress;
use crate::util::{human, human_duration, le64, AlignedBuf};
use anyhow::{bail, Result};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;
use std::time::Instant;

pub const CAP_CELLS: usize = 400;
const CHUNK: usize = 4 << 20;
const RETRY: usize = 64 << 10;
/// Give up when this many chunks in a row can't be written (card gone or dead).
const MAX_WRITE_FAILS: u32 = 16;

#[derive(Clone, Copy, Default)]
pub struct CapCell {
    pub bytes: u64,
    pub written: u64,
    pub checked: u64,
    pub good: u64,
    pub overwritten: u64,
    pub lost: u64,
    pub errors: u64,
}

#[derive(Default)]
pub struct CapMap {
    pub size: u64,
    pub cells: Vec<CapCell>,
}

#[derive(Default, Debug)]
pub struct CapStats {
    pub size: u64,
    pub good: u64,
    pub overwritten: u64,
    pub lost: u64,
    pub errors: u64,
    pub write_errors: u64,
    /// Offset of the first block that didn't keep its data.
    pub first_bad: Option<u64>,
    pub write_bps: f64,
    pub read_bps: f64,
}

pub struct CapReport {
    pub ok: bool,
    #[allow(dead_code)] // read by tests
    pub stats: CapStats,
    pub summary: String,
}

fn cell_of(off: u64, size: u64) -> usize {
    ((off as u128 * CAP_CELLS as u128 / size as u128) as usize).min(CAP_CELLS - 1)
}

/// First byte of cell `c` (consistent with `cell_of`).
fn cell_start(c: usize, size: u64) -> u64 {
    (c as u128 * size as u128).div_ceil(CAP_CELLS as u128) as u64
}

/// Split [off, off+n) into (cell, bytes) pieces.
fn spans(off: u64, n: u64, size: u64) -> Vec<(usize, u64)> {
    let mut v = Vec::new();
    let (mut a, end) = (off, off + n);
    while a < end {
        let c = cell_of(a, size);
        let b = cell_start(c + 1, size).min(end);
        v.push((c, b - a));
        a = b;
    }
    v
}

/// Is `b` a pattern block from this run (for any address)?
fn is_our_pattern(b: &[u8], nonce: u64, size: u64, scratch: &mut [u8; BLK]) -> bool {
    if &b[0..8] != MAGIC || le64(b, 8) != nonce {
        return false;
    }
    let o = le64(b, 16);
    if o % BLK as u64 != 0 || o >= size {
        return false;
    }
    pattern_block(scratch, nonce, o);
    b == &scratch[..]
}

/// Run the test on an already-opened device. Destroys all data on it.
pub fn run_capacity(io: &mut dyn SectorIo, p: &Progress, map: &Mutex<CapMap>) -> Result<CapReport> {
    let size = io.size() / BLK as u64 * BLK as u64;
    if size == 0 {
        bail!("card reports zero size");
    }
    {
        let mut m = map.lock().unwrap();
        m.size = size;
        m.cells = vec![CapCell::default(); CAP_CELLS];
        for c in 0..CAP_CELLS {
            m.cells[c].bytes = cell_start(c + 1, size) - cell_start(c, size);
        }
    }
    let nonce = new_nonce();
    let mut st = CapStats { size, ..Default::default() };
    let mut buf = AlignedBuf::new(CHUNK);
    let mut exp = vec![0u8; CHUNK];

    // 1. write
    p.phase("Writing test pattern to the whole card", size);
    let t = Instant::now();
    let mut off = 0u64;
    let mut fails = 0u32;
    while off < size {
        if p.cancel.load(Relaxed) {
            bail!("cancelled by user — the card has been partly overwritten; format it before use");
        }
        let n = (CHUNK as u64).min(size - off) as usize;
        fill_pattern(&mut buf[..n], nonce, off);
        match io.write(off, &buf[..n]) {
            Ok(()) => fails = 0,
            Err(e) => {
                st.write_errors += n as u64;
                fails += 1;
                if st.write_errors <= 20 * CHUNK as u64 {
                    p.log(format!("Write error at {}: {e:#}", human(off)));
                }
                if fails >= MAX_WRITE_FAILS {
                    bail!("the card stopped accepting writes at {} — it is failing, fake, or was removed", human(off));
                }
            }
        }
        {
            let mut m = map.lock().unwrap();
            for (c, k) in spans(off, n as u64, size) {
                m.cells[c].written += k;
            }
        }
        off += n as u64;
        p.add(n as u64);
    }
    io.flush()?;
    st.write_bps = size as f64 / t.elapsed().as_secs_f64().max(0.001);
    p.log(format!("Wrote {} at {}/s", human(size), human(st.write_bps as u64)));

    // 2. read back and classify
    io.drop_cache();
    p.phase("Reading back and verifying", size);
    let t = Instant::now();
    let mut scratch = [0u8; BLK];
    off = 0;
    while off < size {
        if p.cancel.load(Relaxed) {
            bail!("cancelled by user during verification — the card was fully overwritten; format it before use");
        }
        let n = (CHUNK as u64).min(size - off) as usize;
        fill_pattern(&mut exp[..n], nonce, off);
        // Byte ranges (within the chunk) the card refused to read.
        let mut errs: Vec<(usize, usize)> = Vec::new();
        if io.read(off, &mut buf[..n]).is_err() {
            let mut o = 0;
            while o < n {
                let k = RETRY.min(n - o);
                if io.read(off + o as u64, &mut buf[o..o + k]).is_err() {
                    errs.push((o, o + k));
                }
                o += k;
            }
            p.log(format!("Read error(s) near {}", human(off)));
        }
        // Per-cell tallies for this chunk: (good, overwritten, lost, errors).
        let sp = spans(off, n as u64, size);
        let c0 = sp[0].0;
        let mut tally = vec![[0u64; 4]; sp.len()];
        if errs.is_empty() && buf[..n] == exp[..n] {
            for (i, &(_, k)) in sp.iter().enumerate() {
                tally[i][0] = k;
            }
        } else {
            for (k, b) in buf[..n].chunks_exact(BLK).enumerate() {
                let bo = k * BLK;
                let class = if errs.iter().any(|&(s, e)| bo >= s && bo < e) {
                    3
                } else if b == &exp[bo..bo + BLK] {
                    0
                } else if is_our_pattern(b, nonce, size, &mut scratch) {
                    1
                } else {
                    2
                };
                if class != 0 {
                    st.first_bad.get_or_insert(off + bo as u64);
                }
                // A block never straddles cells' accounting by more than its own size; attribute it to its start.
                tally[cell_of(off + bo as u64, size) - c0][class] += BLK as u64;
            }
        }
        {
            let mut m = map.lock().unwrap();
            for (i, &(c, k)) in sp.iter().enumerate() {
                let t = tally[i];
                let cell = &mut m.cells[c];
                cell.checked += k;
                cell.good += t[0];
                cell.overwritten += t[1];
                cell.lost += t[2];
                cell.errors += t[3];
                st.good += t[0];
                st.overwritten += t[1];
                st.lost += t[2];
                st.errors += t[3];
            }
        }
        off += n as u64;
        p.add(n as u64);
    }
    st.read_bps = size as f64 / t.elapsed().as_secs_f64().max(0.001);
    p.log(format!("Verified {} at {}/s", human(size), human(st.read_bps as u64)));

    // 3. leave the card blank: no stale partition table or GPT backup header
    let blank = (1u64 << 20).min(size) as usize;
    buf[..blank].fill(0);
    let a = io.write(0, &buf[..blank]);
    let b = io.write(size - blank as u64, &buf[..blank]);
    let _ = io.flush();
    if a.is_ok() && b.is_ok() {
        p.log("Cleared the start and end of the card: it is now blank and needs formatting".into());
    }

    Ok(verdict(st))
}

fn verdict(st: CapStats) -> CapReport {
    let speeds = format!(
        "Write {}/s, read {}/s.",
        human(st.write_bps as u64),
        human(st.read_bps as u64)
    );
    let size = st.size;
    let bad = size - st.good;
    let blank = " The card is now blank: format it before use.";
    let Some(fb) = st.first_bad else {
        return CapReport {
            ok: true,
            summary: format!("Card OK: all {} were written and read back correctly. {speeds}{blank}", human(size)),
            stats: st,
        };
    };
    let summary = if st.overwritten > 0 {
        format!(
            "FAKE CARD: it reports {} but only {} really stores data; writes past the real capacity wrap around \
             and overwrite earlier data. Don't use it for anything you want to keep. {speeds}{blank}",
            human(size),
            human(st.good)
        )
    } else if fb > 0 && bad * 10 >= (size - fb) * 9 {
        format!(
            "FAKE CARD: it reports {} but data stored beyond {} is lost. Real capacity is about {}; \
             if you keep using it, format it with a single partition no bigger than that. {speeds}{blank}",
            human(size),
            human(fb),
            human(fb)
        )
    } else if fb == 0 && bad * 10 >= size * 9 {
        format!("Card FAILED: almost nothing written to it came back. The card is broken. {speeds}{blank}")
    } else {
        format!(
            "Card FAILED: {} did not keep its data ({} lost, {} unreadable{}), first at {}. \
             The flash is unreliable; don't trust this card with data. {speeds}{blank}",
            human(bad),
            human(st.lost),
            human(st.errors),
            if st.overwritten > 0 { format!(", {} overwritten", human(st.overwritten)) } else { String::new() },
            human(fb)
        )
    };
    CapReport { ok: false, stats: st, summary }
}

/// Rough duration at typical SD speeds, for the confirmation dialog.
pub fn estimate(size: u64) -> String {
    human_duration(size as f64 / 20e6 + size as f64 / 70e6)
}

/// Job entry point: dismount, erase-test the whole card, release it.
pub fn capacity_test(d: DiskInfo, p: &Progress, map: &Mutex<CapMap>) -> Result<String> {
    check_writable(&d)?;
    p.phase("Preparing card", 0);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write(&d, &log)?;
    let r = run_capacity(&mut ws.disk, p, map);
    let fin = ws.finish(&log);
    let rep = r?;
    fin?;
    if !rep.ok {
        bail!("{}", rep.summary);
    }
    Ok(rep.summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakecheck::tests::MemCard;

    const MB: u64 = 1 << 20;

    fn run(c: &mut MemCard) -> (CapReport, CapMap) {
        let p = Progress::new(false);
        let m = Mutex::new(CapMap::default());
        let r = run_capacity(c, &p, &m).unwrap();
        (r, m.into_inner().unwrap())
    }

    #[test]
    fn genuine_card_ok_and_left_blank() {
        let mut c = MemCard::new((48 * MB + 4096) as usize, 48 * MB + 4096, false);
        let (r, m) = run(&mut c);
        assert!(r.ok, "{}", r.summary);
        assert_eq!(r.stats.good, 48 * MB + 4096);
        assert!(c.data[..MB as usize].iter().all(|&b| b == 0));
        assert!(c.data[c.data.len() - MB as usize..].iter().all(|&b| b == 0));
        assert!(m.cells.iter().all(|x| x.good == x.bytes && x.checked == x.bytes && x.written == x.bytes));
    }

    #[test]
    fn wrapping_fake_odd_size() {
        // Wraps at a size the quick check's grid would miss.
        let real = 13 * MB + 512 * 1024;
        let mut c = MemCard::new(real as usize, 128 * MB, true);
        let (r, _) = run(&mut c);
        assert!(!r.ok);
        assert!(r.summary.starts_with("FAKE CARD"), "{}", r.summary);
        assert!(r.stats.overwritten > 0);
        assert_eq!(r.stats.good, real, "{:?}", r.stats);
    }

    #[test]
    fn discarding_fake_real_capacity() {
        let real = 24 * MB;
        let mut c = MemCard::new(real as usize, 128 * MB, false);
        let (r, m) = run(&mut c);
        assert!(r.summary.starts_with("FAKE CARD"), "{}", r.summary);
        assert_eq!(r.stats.first_bad, Some(real));
        assert_eq!(r.stats.good, real);
        assert!(m.cells.last().unwrap().lost > 0);
    }

    #[test]
    fn scattered_bad_bytes() {
        let mut c = MemCard::new((32 * MB) as usize, 32 * MB, false);
        c.corrupt = vec![5 * MB + 3, 20 * MB + 700];
        let (r, m) = run(&mut c);
        assert!(r.summary.starts_with("Card FAILED"), "{}", r.summary);
        assert_eq!(r.stats.lost, 2 * BLK as u64);
        assert_eq!(r.stats.first_bad, Some(5 * MB));
        assert_eq!(m.cells.iter().map(|x| x.lost).sum::<u64>(), 2 * BLK as u64);
        assert_eq!(m.cells.iter().map(|x| x.checked).sum::<u64>(), 32 * MB);
    }
}
