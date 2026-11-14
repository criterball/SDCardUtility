//! Backup and restore jobs. They run on worker threads and report through `Progress`.

use crate::analyze::{analyze, Analysis};
use crate::device::BlockDev;
use crate::disk::{self, DiskInfo};
use crate::image::{self, hex, read_fill, HashWriter, ImageMeta};
use crate::partition::{self, Scheme};
use crate::util::{human, AlignedBuf, Ranges};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

const CHUNK: usize = 4 << 20;
const HEAD: u64 = 1 << 20;

pub struct Progress {
    pub phase: Mutex<String>,
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub phase_start: Mutex<Instant>,
    pub cancel: AtomicBool,
    pub log: Mutex<Vec<String>>,
    pub result: Mutex<Option<Result<String, String>>>,
    /// Optional mirror of the log to a file / stdout (CLI mode).
    pub echo: bool,
}

impl Progress {
    pub fn new(echo: bool) -> Self {
        Self {
            phase: Mutex::new(String::new()),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            phase_start: Mutex::new(Instant::now()),
            cancel: AtomicBool::new(false),
            log: Mutex::new(Vec::new()),
            result: Mutex::new(None),
            echo,
        }
    }
    pub fn phase(&self, name: &str, total: u64) {
        *self.phase.lock().unwrap() = name.to_string();
        self.total.store(total, Relaxed);
        self.done.store(0, Relaxed);
        *self.phase_start.lock().unwrap() = Instant::now();
        self.log(format!("== {name}"));
    }
    pub fn log(&self, s: String) {
        if self.echo {
            println!("{s}");
        }
        self.log.lock().unwrap().push(format!("{} {s}", chrono::Local::now().format("%H:%M:%S")));
    }
    fn check(&self) -> Result<()> {
        if self.cancel.load(Relaxed) {
            bail!("cancelled by user");
        }
        Ok(())
    }
    pub(crate) fn add(&self, n: u64) {
        self.done.fetch_add(n, Relaxed);
    }
}

pub fn spawn<F>(echo: bool, f: F) -> Arc<Progress>
where
    F: FnOnce(&Progress) -> Result<String> + Send + 'static,
{
    let p = Arc::new(Progress::new(echo));
    let p2 = p.clone();
    std::thread::spawn(move || {
        let r = f(&p2).map_err(|e| format!("{e:#}"));
        match &r {
            Ok(m) => p2.log(format!("Finished: {m}")),
            Err(e) => p2.log(format!("ERROR: {e}")),
        }
        *p2.result.lock().unwrap() = Some(r);
    });
    p
}

// ===================================================================== backup

pub struct BackupOpts {
    pub disk: DiskInfo,
    pub out: PathBuf,
    pub skip_free: bool,
    pub verify: bool,
    /// Rescue mode for failing cards: read around errors, zero-fill unreadable sectors.
    pub rescue: bool,
    /// Shrink the last ext4 partition to its minimum (in memory only) so the image fits
    /// smaller cards.
    pub shrink: bool,
}

/// Extra free space kept in a shrunk filesystem.
const SHRINK_SLACK: u64 = 64 << 20;

/// Shrink the last partition's ext4 inside `ov` (the card itself is never written) and
/// patch its MBR entry. Returns the analysis of the shrunk view, or None when there is
/// nothing to shrink. On error `ov` may hold partial changes; the caller discards them.
fn shrink_last(ov: &mut crate::overlay::Overlay, a: &Analysis, model: &str, p: &Progress) -> Result<Option<(Analysis, String)>> {
    if a.table.scheme != Scheme::Mbr {
        p.log("Shrink: only MBR cards are supported (Raspberry Pi OS uses MBR); not shrinking".into());
        return Ok(None);
    }
    let Some((i, last)) = a.table.parts.iter().enumerate().filter(|(_, x)| !x.container).max_by_key(|(_, x)| x.start) else {
        return Ok(None);
    };
    let last = last.clone();
    if a.fs[i].kind != "ext4" {
        p.log(format!("Shrink: the last partition is {}, not ext4; not shrinking", a.fs[i].kind));
        return Ok(None);
    }
    if last.num > 4 {
        p.log("Shrink: the last partition is a logical partition; not shrinking".into());
        return Ok(None);
    }
    p.phase("Checking ext4 journal", 0);
    if let Some(r) = crate::fs::jbd2::plan_replay(ov, last.start, last.size)? {
        p.log(format!(
            "Replaying ext4 journal in memory: {} transaction(s), {} block(s), {} revoked",
            r.transactions, r.blocks, r.revoked
        ));
        for (off, d) in &r.writes {
            p.check()?;
            ov.write_at(*off, d)?;
        }
        if crate::fs::jbd2::plan_replay(ov, last.start, last.size)?.is_some() {
            bail!("the ext4 journal still needs recovery after replay");
        }
    }
    p.phase("Shrinking ext4 in memory (the card is not written)", 0);
    let t = Instant::now();
    let r = crate::fs::ext4shrink::shrink(ov, last.start, SHRINK_SLACK)?;
    p.check()?;
    p.phase("Checking shrunk filesystem", 0);
    let bad = crate::fs::ext4grow::check(ov, last.start)?;
    if !bad.is_empty() {
        for b in bad.iter().take(20) {
            p.log(format!("  problem: {b}"));
        }
        bail!("the shrunk filesystem failed its consistency check ({} problem(s))", bad.len());
    }
    let mut mbr = vec![0u8; 512];
    ov.read_at(0, &mut mbr)?;
    partition::mbr_set_size(&mut mbr, (last.num - 1) as usize, (r.new_size() / 512) as u32);
    ov.write_at(0, &mbr)?;
    let a2 = analyze(ov, model)?;
    if a2.image_end >= a.image_end {
        bail!("internal: the shrunk image is not smaller");
    }
    let msg = format!("Partition {}: {} ({:.1}s)", last.num, r.summary(), t.elapsed().as_secs_f64());
    p.log(msg.clone());
    Ok(Some((a2, msg)))
}

pub fn backup(o: BackupOpts, p: &Progress) -> Result<String> {
    if let Some(parent) = o.out.parent() {
        if disk::disk_of_path(parent).as_deref() == Some(o.disk.id.as_str()) {
            bail!("the image cannot be saved onto the card that is being backed up");
        }
    }
    p.phase("Analysing card", 0);
    // Read-only handle: the source card is never written.
    let mut dev = crate::rescue::RescueDev::new(disk::open_read(&o.disk)?, 2);
    dev.active = o.rescue;
    dev.stop = Some(&p.cancel);
    if o.rescue {
        p.log("Rescue mode: read errors are retried sector by sector; unreadable sectors are stored as zeros".into());
    }
    let mut a = analyze(&mut dev, &o.disk.model)?;
    log_analysis(&a, p);
    // Everything below reads through a copy-on-write view; only a shrink changes it.
    let mut ov = crate::overlay::Overlay::new(&mut dev);
    let mut shrunk = false;
    if o.shrink && o.rescue {
        p.log("Shrink is not used in Rescue mode (unreadable sectors could hide filesystem data)".into());
    } else if o.shrink {
        match shrink_last(&mut ov, &a, &o.disk.model, p) {
            Ok(Some((a2, _))) => {
                p.log(format!("Image shrunk: {} -> {}", human(a.image_end), human(a2.image_end)));
                a = a2;
                shrunk = true;
            }
            Ok(None) => {}
            Err(e) => {
                p.check()?;
                ov.discard();
                p.log(format!("Not shrinking: {e:#}. The backup is made at full size instead."));
            }
        }
    }
    let ranges = if o.skip_free {
        a.used.clone()
    } else {
        let mut r = Ranges::default();
        r.push(0, a.image_end);
        r
    };
    p.log(format!(
        "Image size {} (card {}), reading {} of data",
        human(a.image_end),
        human(a.disk_size),
        human(ranges.total())
    ));

    if let Some(free) = crate::util::free_space(&o.out) {
        if free < ranges.total() {
            p.log(format!(
                "Warning: only {} free at the destination for up to {} of data. Compression usually makes the image much smaller, but the backup may run out of space.",
                human(free),
                human(ranges.total())
            ));
        }
    }
    let part = part_path(&o.out);
    let file = std::fs::File::create(&part).with_context(|| format!("create {}", part.display()))?;
    let fname = o.out.file_name().map(|s| s.to_string_lossy().trim_end_matches(".gz").to_string()).unwrap_or_default();
    let hw = HashWriter { inner: BufWriter::with_capacity(1 << 20, file), hash: Sha256::new() };
    let mut gz = flate2::GzBuilder::new().filename(fname).write(hw, flate2::Compression::new(5));

    p.phase("Reading card", a.image_end);
    let mut raw_hash = Sha256::new();
    let res: Result<()> = std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>>>(6);
        let end = a.image_end;
        let ranges = &ranges;
        let dev = &mut ov;
        let reader = s.spawn(move || {
            let mut off = 0u64;
            while off < end {
                if p.cancel.load(Relaxed) {
                    break;
                }
                let len = (CHUNK as u64).min(end - off) as usize;
                let mut buf = vec![0u8; len];
                let r = fill_chunk(dev, ranges, off, &mut buf);
                let failed = r.is_err();
                if tx.send(r.map(|_| buf)).is_err() || failed {
                    break;
                }
                off += len as u64;
            }
        });
        for msg in rx {
            p.check()?;
            let buf = msg?;
            raw_hash.update(&buf);
            gz.write_all(&buf).context("writing image (is the backup drive full?)")?;
            p.add(buf.len() as u64);
        }
        p.check()?;
        reader.join().ok();
        Ok(())
    });
    if let Err(e) = res {
        drop(gz);
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    let hw = gz.finish().context("finish compression")?;
    let file_hash = hex(&hw.hash.finalize());
    let file = hw.inner.into_inner().map_err(|e| anyhow::anyhow!("flush: {e}"))?;
    file.sync_all()?;
    drop(file);
    let _ = std::fs::remove_file(&o.out);
    std::fs::rename(&part, &o.out).context("rename finished image")?;
    let raw = hex(&raw_hash.finalize());

    drop(ov);
    let meta = ImageMeta {
        tool: "SDCardUtility".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        created: chrono::Local::now().to_rfc3339(),
        source_model: o.disk.model.clone(),
        source_size: a.disk_size,
        image_size: a.image_end,
        sha256: raw.clone(),
        file_sha256: file_hash.clone(),
        os_name: a.os_name.clone(),
        raspberry_pi: a.is_rpi,
        skip_free: o.skip_free,
        scheme: a.table.scheme,
        partitions: a.table.parts.clone(),
        used: ranges.0.clone(),
        min_restore_size: a.image_end,
        bad: dev.bad().0.clone(),
        shrunk,
    };
    if o.rescue {
        let b = dev.bad();
        if b.0.is_empty() {
            p.log(format!("Rescue: no unreadable sectors ({} read errors recovered by retrying)", dev.errors));
        } else {
            p.log(format!("Rescue: {} unreadable in {} area(s), stored as zeros:", human(b.total()), b.0.len()));
            for &(s, e) in b.0.iter().take(20) {
                p.log(format!("  bytes {s}..{e} (sectors {}..{})", s / 512, e.div_ceil(512)));
            }
            if b.0.len() > 20 {
                p.log(format!("  … {} more listed in the .json sidecar", b.0.len() - 20));
            }
        }
    }
    image::save_meta(&o.out, &meta)?;
    let name = o.out.file_name().unwrap().to_string_lossy().to_string();
    std::fs::write(sha_path(&o.out), format!("{file_hash} *{name}\n"))?;
    let gz_size = std::fs::metadata(&o.out)?.len();
    p.log(format!("Saved {} ({} compressed)", o.out.display(), human(gz_size)));

    if o.verify {
        verify_image(&o.out, &raw, a.image_end, p)?;
    }
    Ok(format!(
        "Backup complete: {} image{} stored in {} ({})",
        human(a.image_end),
        if shrunk { " (shrunk)" } else { "" },
        human(gz_size),
        name
    ))
}

fn fill_chunk(dev: &mut dyn BlockDev, ranges: &Ranges, off: u64, buf: &mut [u8]) -> Result<()> {
    let end = off + buf.len() as u64;
    let i = ranges.0.partition_point(|&(_, e)| e <= off);
    for &(s, e) in &ranges.0[i..] {
        if s >= end {
            break;
        }
        let a = s.max(off);
        let b = e.min(end);
        dev.read_at(a, &mut buf[(a - off) as usize..(b - off) as usize])?;
    }
    Ok(())
}

fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}
fn sha_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".sha256");
    PathBuf::from(s)
}

pub fn verify_image(path: &Path, expect: &str, size: u64, p: &Progress) -> Result<()> {
    p.phase("Verifying image file", size);
    let mut r = image::open_stream(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        p.check()?;
        let n = read_fill(&mut *r, &mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
        p.add(n as u64);
    }
    let got = hex(&h.finalize());
    if got != expect || total != size {
        bail!("verification FAILED: image file does not match what was read from the card");
    }
    p.log("Image verified OK (SHA-256 match)".into());
    Ok(())
}

pub fn log_analysis(a: &Analysis, p: &Progress) {
    p.log(format!("Partition table: {:?}, card size {}", a.table.scheme, human(a.disk_size)));
    for (part, f) in a.table.parts.iter().zip(&a.fs) {
        let used = f.used.as_ref().map(|r| human(r.total())).unwrap_or_else(|| "all".into());
        p.log(format!(
            "  #{} {:<12} {:>10} at {:>10}  fs={} label='{}' used={}",
            part.num,
            part.type_name,
            human(part.size),
            human(part.start),
            f.kind,
            f.label,
            used
        ));
    }
    if let Some(n) = &a.os_name {
        p.log(format!("Detected OS: {n}{}", if a.is_rpi { " (Raspberry Pi)" } else { "" }));
    }
    for n in &a.notes {
        p.log(format!("Note: {n}"));
    }
}

// =============================================================== surface scan

pub const SCAN_CELLS: usize = 400;

#[derive(Clone, Copy, Default)]
pub struct ScanCell {
    pub bytes: u64,
    pub secs: f64,
    pub bad_sectors: u32,
}

#[derive(Default)]
pub struct ScanMap {
    pub cells: Vec<ScanCell>,
    pub bad: Vec<u64>, // first bad sector offsets (bytes)
    pub bad_total: u64,
}

/// Read every sector of the card (never writes). Fills `map` as it goes.
pub fn surface_scan(d: DiskInfo, p: &Progress, map: &Mutex<ScanMap>) -> Result<String> {
    let mut dev = disk::open_read(&d)?;
    let size = dev.size;
    let sector = dev.sector;
    {
        let mut m = map.lock().unwrap();
        *m = ScanMap { cells: vec![ScanCell::default(); SCAN_CELLS], ..Default::default() };
    }
    let cell_of = |off: u64| ((off as u128 * SCAN_CELLS as u128 / size as u128) as usize).min(SCAN_CELLS - 1);
    p.phase("Surface scan (read-only)", size);
    let mut buf = AlignedBuf::new(CHUNK);
    let mut off = 0u64;
    let started = Instant::now();
    while off < size {
        p.check()?;
        let n = (CHUNK as u64).min(size - off) as usize;
        let t = Instant::now();
        let mut bad_here = Vec::new();
        if dev.read_aligned(off, &mut buf[..n]).is_err() {
            // Retry in 64 KiB pieces, then single sectors, to pin down bad sectors.
            let mut o = 0usize;
            while o < n {
                let k = (64 << 10).min(n - o);
                if dev.read_aligned(off + o as u64, &mut buf[o..o + k]).is_err() {
                    let mut s = 0usize;
                    while s < k {
                        let so = off + (o + s) as u64;
                        if dev.read_aligned(so, &mut buf[o + s..o + s + sector as usize]).is_err() {
                            bad_here.push(so);
                        }
                        s += sector as usize;
                    }
                }
                o += k;
            }
        }
        let secs = t.elapsed().as_secs_f64();
        {
            let mut m = map.lock().unwrap();
            let c = cell_of(off);
            m.cells[c].bytes += n as u64;
            m.cells[c].secs += secs;
            for &b in &bad_here {
                m.cells[cell_of(b)].bad_sectors += 1;
                if m.bad.len() < 200 {
                    m.bad.push(b);
                }
            }
            m.bad_total += bad_here.len() as u64;
        }
        if !bad_here.is_empty() {
            p.log(format!("{} unreadable sector(s) near {}", bad_here.len(), human(off)));
        }
        off += n as u64;
        p.add(n as u64);
    }
    let el = started.elapsed().as_secs_f64().max(0.001);
    let m = map.lock().unwrap();
    let speeds: Vec<f64> = m.cells.iter().filter(|c| c.secs > 0.0).map(|c| c.bytes as f64 / c.secs).collect();
    let min = speeds.iter().cloned().fold(f64::INFINITY, f64::min);
    let avg = size as f64 / el;
    let verdict = if m.bad_total == 0 { "no unreadable sectors".to_string() } else { format!("{} UNREADABLE sectors — back up your data and replace this card", m.bad_total) };
    Ok(format!(
        "Scan complete: {verdict}. Average read {}/s, slowest area {}/s, time {}",
        human(avg as u64),
        human(min as u64),
        crate::util::human_duration(el)
    ))
}

// ==================================================================== restore

pub struct RestoreOpts {
    pub image: PathBuf,
    pub disk: DiskInfo,
    pub expand: bool,
    pub verify: bool,
}

/// Uncompressed size and hash of an image (from the sidecar, or by reading it once).
pub fn measure_image(path: &Path, p: &Progress) -> Result<(u64, Option<String>, Option<ImageMeta>)> {
    if let Some(m) = image::load_meta(path) {
        return Ok((m.image_size, Some(m.sha256.clone()), Some(m)));
    }
    if image::is_xz(path) {
        if let Some(n) = image::xz_uncompressed_size(path) {
            return Ok((n, None, None));
        }
    } else if !image::is_gzip(path) {
        return Ok((std::fs::metadata(path)?.len(), None, None));
    }
    let len = std::fs::metadata(path)?.len();
    p.phase("Measuring compressed image", len);
    let mut r = image::open_stream(path)?;
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        p.check()?;
        let n = read_fill(&mut *r, &mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        p.done.store((total / 3).min(len), Relaxed); // rough: compressed position unknown
    }
    Ok((total, None, None))
}

pub fn restore(o: RestoreOpts, p: &Progress) -> Result<String> {
    if disk::disk_of_path(&o.image).as_deref() == Some(o.disk.id.as_str()) {
        bail!("the image file is stored on the target card itself");
    }
    let (size, expect, meta) = measure_image(&o.image, p)?;
    if size == 0 {
        bail!("image is empty");
    }
    if size > o.disk.size {
        bail!(
            "image ({}) is larger than the target card ({}). Shrinking is not available for this image yet.",
            human(size),
            human(o.disk.size)
        );
    }
    // Re-check the target is still the same physical card before erasing it.
    let now = disk::list_disks()?;
    if !now.iter().any(|d| d.path == o.disk.path && d.size == o.disk.size) {
        bail!("target card changed or was removed — refresh and select it again");
    }
    let used = meta.as_ref().filter(|m| m.skip_free).map(|m| Ranges(m.used.clone()));
    if used.is_some() {
        p.log("Free-space map present: unused areas will be skipped (faster restore)".into());
    }

    p.phase("Preparing card", 0);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write(&o.disk, &log)?;
    let sector = ws.disk.sector;

    p.phase("Writing card", size);
    let mut head = AlignedBuf::new(HEAD as usize);
    let mut head_len = 0usize;
    let mut skipped: Vec<(u64, usize)> = Vec::new();
    let mut hasher = Sha256::new();
    let res: Result<()> = std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel::<Result<(AlignedBuf, usize)>>(4);
        let img = &o.image;
        let reader = s.spawn(move || {
            let mut r = match image::open_stream(img) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            loop {
                if p.cancel.load(Relaxed) {
                    break;
                }
                let mut b = AlignedBuf::new(CHUNK);
                match read_fill(&mut *r, &mut b) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(Ok((b, n))).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        let mut off = 0u64;
        for msg in rx {
            p.check()?;
            let (buf, n) = msg?;
            if off + n as u64 > size {
                bail!("image is longer than expected");
            }
            hasher.update(&buf[..n]);
            let mut start = 0usize;
            if off < HEAD {
                // keep the partition table area for last so the OS can't mount half-written partitions
                let k = ((HEAD - off) as usize).min(n);
                head[off as usize..off as usize + k].copy_from_slice(&buf[..k]);
                head_len = head_len.max(off as usize + k);
                start = k;
            }
            if start < n {
                let w_off = off + start as u64;
                let len = n - start;
                let free = used.as_ref().is_some_and(|u| !u.overlaps(w_off, w_off + len as u64));
                if free && buf[start..n].iter().all(|&b| b == 0) {
                    skipped.push((w_off, len));
                } else {
                    let padded = (len as u64).next_multiple_of(sector) as usize;
                    ws.disk.write_aligned(w_off, &buf[start..start + padded])?;
                }
            }
            off += n as u64;
            p.add(n as u64);
        }
        p.check()?;
        reader.join().ok();
        if off != size {
            bail!("image ended early ({} of {})", human(off), human(size));
        }
        let hl = (head_len as u64).next_multiple_of(sector) as usize;
        ws.disk.write_aligned(0, &head[..hl])?;
        ws.disk.flush()?;
        Ok(())
    });
    if let Err(e) = res {
        p.log("Write aborted — the card is incomplete and must be restored again.".into());
        let _ = ws.finish(&log);
        return Err(e);
    }
    let written = hex(&hasher.finalize());
    if let Some(e) = &expect {
        if *e != written {
            let _ = ws.finish(&log);
            bail!("image data does not match its recorded SHA-256 — the image file is damaged");
        }
    }
    if !skipped.is_empty() {
        let s: u64 = skipped.iter().map(|x| x.1 as u64).sum();
        p.log(format!("Skipped {} of free space", human(s)));
    }

    if o.verify {
        p.phase("Verifying card", size);
        let mut h = Sha256::new();
        let mut buf = AlignedBuf::new(CHUNK);
        let zeros = vec![0u8; CHUNK];
        let mut si = 0usize;
        let mut off = 0u64;
        while off < size {
            p.check()?;
            let n = (CHUNK as u64).min(size - off) as usize;
            // skipped regions always sit inside one chunk-aligned window (they come from chunks)
            let mut pos = 0usize;
            while pos < n {
                let cur = off + pos as u64;
                if si < skipped.len() && skipped[si].0 == cur {
                    let k = skipped[si].1.min(n - pos);
                    h.update(&zeros[..k]);
                    pos += k;
                    si += 1;
                } else {
                    let next_skip = if si < skipped.len() && skipped[si].0 < off + n as u64 { (skipped[si].0 - off) as usize } else { n };
                    let k = next_skip - pos;
                    let rd = (k as u64).next_multiple_of(sector) as usize;
                    ws.disk.read_aligned(cur, &mut buf[..rd])?;
                    h.update(&buf[..k]);
                    pos += k;
                }
            }
            off += n as u64;
            p.add(n as u64);
        }
        if hex(&h.finalize()) != written {
            let _ = ws.finish(&log);
            bail!("VERIFY FAILED: data read back from the card differs — the card may be faulty or fake");
        }
        p.log("Card verified OK (SHA-256 match)".into());
    }

    // GPT: move the backup header to the real end of this card.
    let scheme = meta.as_ref().map(|m| m.scheme).unwrap_or_else(|| {
        if head.len() > 1024 && &head[512..520] == b"EFI PART" { Scheme::Gpt } else { Scheme::Mbr }
    });
    if scheme == Scheme::Gpt {
        fix_gpt(&mut ws, p)?;
    }
    if o.expand {
        expand_last(&mut ws, p)?;
    }
    ws.finish(&log)?;
    Ok(format!("Restore complete: {} written to {}", human(size), o.disk.id))
}

fn fix_gpt(ws: &mut disk::WriteSession, p: &Progress) -> Result<()> {
    let mut lba1 = [0u8; 512];
    ws.read_at(512, &mut lba1)?;
    if &lba1[0..8] != b"EFI PART" {
        return Ok(());
    }
    let ent_lba = crate::util::le64(&lba1, 72);
    let bytes = (crate::util::le32(&lba1, 80) as u64 * crate::util::le32(&lba1, 84) as u64) as usize;
    let mut ents = vec![0u8; bytes];
    ws.read_at(ent_lba * 512, &mut ents)?;
    if let Some(writes) = partition::gpt_relocate_backup(&lba1, &ents, ws.disk.size) {
        for (off, data) in writes {
            let mut b = AlignedBuf::new(data.len());
            b.copy_from_slice(&data);
            ws.disk.write_aligned(off, &b)?;
        }
        ws.disk.flush()?;
        p.log("GPT backup header rebuilt at end of card".into());
    }
    Ok(())
}

/// One filesystem found by the lost-partition scan, and whether the current table lists it.
#[derive(Clone, Debug)]
pub struct LostFs {
    pub fs: crate::findpart::Found,
    pub in_table: bool,
}

/// Read-only scan for filesystems missing from the partition table.
pub fn find_lost(d: DiskInfo, deep: bool, p: &Progress, out: &Mutex<Option<Vec<LostFs>>>) -> Result<String> {
    let mut dev = disk::open_read(&d)?;
    let table = partition::parse(&mut dev).map(|t| t.parts).unwrap_or_default();
    p.log(format!("Current partition table lists {} partition(s)", table.iter().filter(|x| !x.container).count()));
    p.phase(if deep { "Deep scan for lost partitions" } else { "Quick scan for lost partitions" }, d.size);
    let found = crate::findpart::scan(&mut dev, deep, |n| {
        p.done.store(n, Relaxed);
        !p.cancel.load(Relaxed)
    })?;
    p.check()?;
    let res: Vec<LostFs> = found
        .into_iter()
        .map(|f| {
            let in_table = table.iter().any(|t| !t.container && t.start == f.offset);
            LostFs { fs: f, in_table }
        })
        .collect();
    let lost = res.iter().filter(|x| !x.in_table).count();
    for x in &res {
        p.log(format!(
            "  {} {} at sector {} ({}), label '{}'{}",
            x.fs.kind,
            human(x.fs.size),
            x.fs.offset / 512,
            human(x.fs.offset),
            x.fs.label,
            if x.in_table { "" } else { "  ← NOT in the partition table" }
        ));
    }
    if lost > 0 {
        let all: Vec<_> = res.iter().map(|x| x.fs.clone()).collect();
        let mut old = [0u8; 512];
        dev.read_at(0, &mut old)?;
        match crate::findpart::build_mbr(&all, d.size, &old) {
            Ok(m) => {
                p.log("A rebuilt MBR would list (preview only, nothing written):".into());
                for i in 0..4 {
                    let e = &m[446 + i * 16..462 + i * 16];
                    if e[4] != 0 {
                        let s0 = u32::from_le_bytes(e[8..12].try_into()?);
                        let n = u32::from_le_bytes(e[12..16].try_into()?);
                        p.log(format!("  #{} type 0x{:02X} start sector {s0}, {}", i + 1, e[4], human(n as u64 * 512)));
                    }
                }
            }
            Err(e) => p.log(format!("No MBR can be proposed from these results: {e}")),
        }
    }
    *out.lock().unwrap() = Some(res.clone());
    Ok(match (res.len(), lost) {
        (0, _) => "No filesystems found".into(),
        (n, 0) => format!("{n} filesystem(s) found, all listed in the partition table"),
        (n, l) => format!("{n} filesystem(s) found, {l} missing from the partition table (nothing was changed)"),
    })
}

/// Quick-format the whole card per the SD specification (new MBR + one FAT32/exFAT
/// partition). Only filesystem metadata is written; old data in the clusters is not
/// overwritten but becomes unreachable. Everything written is read back and compared.
pub fn format_card(d: DiskInfo, kind: crate::sdformat::FsKind, label: String, overwrite: bool, p: &Progress) -> Result<String> {
    let now = disk::list_disks()?;
    if !now.iter().any(|x| x.path == d.path && x.size == d.size) {
        bail!("card changed or was removed — refresh and select it again");
    }
    let serial = (chrono::Local::now().timestamp() as u32) ^ (d.size as u32).rotate_left(7);
    let plan = crate::sdformat::plan(d.size, kind, &label, serial)?;
    p.log(format!("Format plan: {}", plan.summary()));
    p.phase("Preparing card", 0);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write(&d, &log)?;
    let mut buf = AlignedBuf::new(CHUNK);
    if overwrite {
        // Full erase: zeros over every sector, so old files can't be recovered.
        p.phase("Erasing card (writing zeros)", d.size);
        buf.fill(0);
        let mut off = 0u64;
        while off < ws.disk.size {
            p.check()?;
            let n = (CHUNK as u64).min(ws.disk.size - off) as usize;
            ws.disk.write_aligned(off, &buf[..n])?;
            off += n as u64;
            p.add(n as u64);
        }
        ws.disk.flush()?;
        p.log(format!("Erased {} with zeros", human(ws.disk.size)));
    }
    p.phase("Writing filesystem", plan.bytes());
    for (off, data) in &plan.writes {
        for (i, c) in data.chunks(CHUNK).enumerate() {
            p.check()?;
            buf[..c.len()].copy_from_slice(c);
            ws.disk.write_aligned(off + (i * CHUNK) as u64, &buf[..c.len()])?;
            p.add(c.len() as u64);
        }
    }
    ws.disk.flush()?;
    ws.disk.drop_cache();
    p.phase("Verifying", plan.bytes());
    for (off, data) in &plan.writes {
        for (i, c) in data.chunks(CHUNK).enumerate() {
            p.check()?;
            ws.disk.read_aligned(off + (i * CHUNK) as u64, &mut buf[..c.len()])?;
            if &buf[..c.len()] != c {
                let _ = ws.finish(&log);
                bail!("VERIFY FAILED at offset {}: the card did not keep what was written — it may be faulty or fake", off + (i * CHUNK) as u64);
            }
            p.add(c.len() as u64);
        }
    }
    ws.finish(&log)?;
    Ok(format!("Formatted {} as {}{}", d.id, plan.summary(), if label.trim().is_empty() { String::new() } else { format!(", label '{}'", label.trim()) }))
}

/// Write a rebuilt MBR listing the filesystems found by the lost-partition scan.
/// The current sector 0 is saved to `undo_dir` first (restore it with `restore-mbr`).
/// Only sector 0 is written; filesystem data is not touched.
pub fn rebuild_table(d: DiskInfo, found: Vec<crate::findpart::Found>, undo_dir: PathBuf, p: &Progress) -> Result<String> {
    let now = disk::list_disks()?;
    if !now.iter().any(|x| x.path == d.path && x.size == d.size) {
        bail!("card changed or was removed — refresh and select it again");
    }
    let mut old = [0u8; 512];
    disk::open_read(&d)?.read_at(0, &mut old)?;
    let mbr = crate::findpart::build_mbr(&found, d.size, &old)?;
    // A GPT disk keeps its real table elsewhere; refuse rather than half-convert it.
    if (0..4).any(|i| old[446 + i * 16 + 4] == 0xEE) {
        bail!("this card uses GPT; rebuilding is only supported for MBR cards");
    }
    std::fs::create_dir_all(&undo_dir)?;
    let undo = undo_dir.join(format!("mbr-backup_{}_{}.bin", crate::util::sanitize_name(&d.model), chrono::Local::now().format("%Y-%m-%d_%H%M%S")));
    std::fs::write(&undo, old).with_context(|| format!("save {}", undo.display()))?;
    p.log(format!("Old sector 0 saved to {} (undo with: --cli restore-mbr <file> <disk> --yes)", undo.display()));
    write_sector0(&d, &mbr, p)?;
    Ok(format!("Partition table rebuilt with {} partition(s); old table saved to {}", found.len(), undo.display()))
}

/// Put back a sector 0 saved by `rebuild_table`.
pub fn restore_mbr(d: DiskInfo, file: PathBuf, p: &Progress) -> Result<String> {
    let b = std::fs::read(&file).with_context(|| format!("read {}", file.display()))?;
    if b.len() != 512 || b[510] != 0x55 && b[510] != 0 {
        bail!("{} is not a saved 512-byte sector 0", file.display());
    }
    write_sector0(&d, &b, p)?;
    Ok(format!("Sector 0 restored from {}", file.display()))
}

fn write_sector0(d: &DiskInfo, data: &[u8], p: &Progress) -> Result<()> {
    let log = |s: String| p.log(s);
    // In place: the old layout must not be deleted first, only sector 0 changes.
    let mut ws = disk::open_write_in_place(d, &log)?;
    let n = ws.disk.sector as usize;
    let mut buf = AlignedBuf::new(n);
    ws.disk.read_aligned(0, &mut buf)?; // keep the rest of a 4K sector intact
    buf[..512].copy_from_slice(data);
    ws.disk.write_aligned(0, &buf)?;
    ws.disk.flush()?;
    ws.disk.drop_cache();
    let mut chk = AlignedBuf::new(n);
    ws.disk.read_aligned(0, &mut chk)?;
    if chk[..512] != data[..512] {
        let _ = ws.finish(&log);
        bail!("VERIFY FAILED: sector 0 did not keep the new data");
    }
    ws.finish(&log)?;
    p.log("Sector 0 written and verified; the OS was asked to re-read the partition table".into());
    Ok(())
}

/// ddrescue-style rescue of a failing card into a raw .img with a resumable map file.
/// The card is only read.
pub fn rescue_card(d: DiskInfo, out: PathBuf, p: &Progress) -> Result<String> {
    if let Some(parent) = out.parent() {
        if disk::disk_of_path(parent).as_deref() == Some(d.id.as_str()) {
            bail!("the rescue image cannot be saved onto the card being rescued");
        }
    }
    // A new rescue needs room for the whole card (a resumed one already has its file).
    let have = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    if let Some(free) = crate::util::free_space(&out) {
        if free + have < d.size {
            bail!("not enough space: the rescue image needs {} but only {} is free there", human(d.size), human(free + have));
        }
    }
    let mut dev = disk::open_read(&d)?;
    p.phase("Rescuing card (pass 1: copy, pass 2: scrape)", d.size);
    let log = |s: String| p.log(s);
    let mut tick = |m: &crate::rescuemap::Map| {
        use crate::rescuemap::St;
        p.done.store(d.size - m.total(St::NonTried) - if m.pass >= 2 { m.total(St::NonTrimmed) } else { 0 }, Relaxed);
        !p.cancel.load(Relaxed)
    };
    let m = crate::rescuemap::rescue(&mut dev, &out, 2, crate::rescuemap::Hooks { tick: &mut tick, log: &log })?;
    use crate::rescuemap::St;
    let bad = m.total(St::Bad);
    let areas = m.r.iter().filter(|x| x.2 == St::Bad).count();
    for &(s, l, _) in m.r.iter().filter(|x| x.2 == St::Bad).take(20) {
        p.log(format!("  unreadable: bytes {s}..{} (sectors {}..{})", s + l, s / 512, (s + l).div_ceil(512)));
    }
    p.log(format!("Map file: {}", crate::rescuemap::map_path(&out).display()));
    Ok(if bad == 0 {
        format!("Rescue complete: all {} read; image saved to {}", human(d.size), out.display())
    } else {
        format!("Rescue complete: {} unreadable in {areas} area(s) (stored as zeros); image saved to {}", human(bad), out.display())
    })
}

/// Recover photos and videos by carving (read-only on the card).
pub fn carve_card(d: DiskInfo, out: PathBuf, p: &Progress) -> Result<String> {
    if disk::disk_of_path(&out).as_deref() == Some(d.id.as_str()) {
        bail!("recovered files cannot be saved onto the card being scanned");
    }
    let mut dev = disk::open_read(&d)?;
    p.phase("Scanning for photos and videos", d.size);
    let mut last = 0usize;
    let found = crate::carve::carve(&mut dev, &out, &mut |n, files| {
        p.done.store(n, Relaxed);
        if files > last {
            last = files;
            if files % 25 == 0 {
                p.log(format!("{files} files recovered so far"));
            }
        }
        !p.cancel.load(Relaxed)
    })?;
    let mut by: std::collections::BTreeMap<&str, (usize, u64)> = Default::default();
    for c in &found {
        let e = by.entry(c.ext).or_default();
        e.0 += 1;
        e.1 += c.len;
    }
    for (ext, (n, b)) in &by {
        p.log(format!("  {ext}: {n} file(s), {}", human(*b)));
    }
    let stopped = if p.cancel.load(Relaxed) { " (stopped early)" } else { "" };
    Ok(format!("{} file(s) recovered to {}{stopped}", found.len(), out.display()))
}

/// Check every FAT partition on a device; returns the summary text.
pub fn fat_check_dev(dev: &mut dyn BlockDev, p: &Progress) -> Result<(String, Vec<(u64, crate::fatcheck::Report)>)> {
    let t = partition::parse(dev)?;
    let mut out = Vec::new();
    for part in t.parts.iter().filter(|x| !x.container) {
        let res = crate::fatcheck::check(dev, part.start, part.size).or_else(|_| crate::exfatcheck::check(dev, part.start));
        match res {
            Ok(r) => {
                p.log(format!(
                    "Partition {} ({}): {} files, {} folders, {} free of {}",
                    part.num,
                    r.kind,
                    r.files,
                    r.dirs,
                    human(r.free * r.cluster_size),
                    human(r.clusters * r.cluster_size)
                ));
                if r.issues.is_empty() {
                    p.log("  no problems found".into());
                }
                for i in &r.issues {
                    p.log(format!("  problem: {i}"));
                }
                let mut last = "";
                for f in &r.fixes {
                    if f.0 != last {
                        p.log(format!("  can repair: {}", f.0));
                        last = &f.0;
                    }
                }
                out.push((part.start, r));
            }
            Err(_) => p.log(format!("Partition {}: not FAT/exFAT, skipped", part.num)),
        }
    }
    let probs: usize = out.iter().map(|x| x.1.issues.len()).sum();
    let fixes: usize = out.iter().map(|x| { let mut d: Vec<&String> = x.1.fixes.iter().map(|f| &f.0).collect(); d.dedup(); d.len() }).sum();
    let msg = match (out.len(), probs) {
        (0, _) => "No FAT or exFAT filesystem found".to_string(),
        (n, 0) => format!("{n} filesystem(s) checked: no problems"),
        (n, k) => format!("{n} filesystem(s) checked: {k} problem(s), {fixes} can be repaired safely"),
    };
    Ok((msg, out))
}

/// Check FAT filesystems on a card; with `repair`, apply the safe repairs after
/// saving every sector that will change to `undo_dir`.
pub fn fat_check(d: DiskInfo, repair: bool, undo_dir: PathBuf, p: &Progress) -> Result<String> {
    p.phase("Checking FAT filesystems", 0);
    let mut dev = disk::open_read(&d)?;
    let (msg, reports) = fat_check_dev(&mut dev, p)?;
    let fixes: Vec<(String, u64, Vec<u8>)> = reports.into_iter().flat_map(|x| x.1.fixes).collect();
    if !repair || fixes.is_empty() {
        return Ok(msg);
    }
    // Undo file: for each fix, offset + original bytes.
    std::fs::create_dir_all(&undo_dir)?;
    let undo = undo_dir.join(format!("fat-repair-undo_{}_{}.bin", crate::util::sanitize_name(&d.model), chrono::Local::now().format("%Y-%m-%d_%H%M%S")));
    let mut u = Vec::new();
    for (_, off, data) in &fixes {
        let mut old = vec![0u8; data.len()];
        dev.read_at(*off, &mut old)?;
        u.extend_from_slice(&off.to_le_bytes());
        u.extend_from_slice(&(old.len() as u64).to_le_bytes());
        u.extend_from_slice(&old);
    }
    std::fs::write(&undo, &u)?;
    p.log(format!("Original sectors saved to {}", undo.display()));
    drop(dev);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write_in_place(&d, &log)?;
    let sec = ws.disk.sector;
    let mut last_what: Option<&String> = None;
    for (what, off, data) in &fixes {
        // read-modify-write whole sectors
        let a = off / sec * sec;
        let e = (off + data.len() as u64).next_multiple_of(sec);
        let mut b = AlignedBuf::new((e - a) as usize);
        ws.disk.read_aligned(a, &mut b)?;
        b[(off - a) as usize..(off - a) as usize + data.len()].copy_from_slice(data);
        ws.disk.write_aligned(a, &b)?;
        if Some(what) != last_what {
            p.log(format!("Repaired: {what}"));
            last_what = Some(what);
        }
    }
    ws.disk.flush()?;
    ws.finish(&log)?;
    let mut dev = disk::open_read(&d)?;
    let (after, _) = fat_check_dev(&mut dev, p)?;
    let mut kinds: Vec<&String> = fixes.iter().map(|f| &f.0).collect();
    kinds.dedup();
    Ok(format!("{} repair(s) applied. Re-check: {after}", kinds.len()))
}


/// Write `data` at any byte offset through sector-aligned read-modify-write.
fn write_any(ws: &mut disk::WriteSession, off: u64, data: &[u8]) -> Result<()> {
    let sec = ws.disk.sector;
    let a = off / sec * sec;
    let e = (off + data.len() as u64).next_multiple_of(sec);
    let mut b = AlignedBuf::new((e - a) as usize);
    if a != off || e != off + data.len() as u64 {
        ws.disk.read_aligned(a, &mut b)?;
    }
    b[(off - a) as usize..(off - a) as usize + data.len()].copy_from_slice(data);
    ws.disk.write_aligned(a, &b)
}

/// Grow the last (MBR, primary) partition and its ext4 filesystem to fill the card.
/// The partition entry is enlarged first, then the filesystem, so an interruption
/// never leaves a filesystem bigger than its partition. Everything is re-checked after.
pub fn expand_last(ws: &mut disk::WriteSession, p: &Progress) -> Result<String> {
    let t = partition::parse(ws)?;
    if t.scheme != Scheme::Mbr {
        bail!("expanding is only supported on MBR cards (Raspberry Pi OS uses MBR)");
    }
    let Some(last) = t.parts.iter().filter(|x| !x.container).max_by_key(|x| x.start).cloned() else {
        bail!("no partition to expand");
    };
    if last.num > 4 {
        bail!("the last partition is a logical partition; expanding those is not supported");
    }
    let disk_size = ws.disk.size.min((u32::MAX as u64) * 512);
    let new_size = (disk_size - last.start) / 4096 * 4096;
    if new_size < last.size + (16 << 20) {
        let m = "the last partition already fills the card; nothing to expand".to_string();
        p.log(m.clone());
        return Ok(m);
    }
    // 0. A card imaged from a running system has a journal that needs recovery.
    // Replay it here (on the restored copy only) the way the kernel would at mount.
    p.phase("Checking ext4 journal", 0);
    if let Some(r) = crate::fs::jbd2::plan_replay(ws, last.start, last.size)? {
        p.log(format!(
            "Replaying ext4 journal: {} transaction(s), {} block(s), {} revoked",
            r.transactions, r.blocks, r.revoked
        ));
        for (off, d) in &r.writes {
            p.check()?;
            write_any(ws, *off, d)?;
        }
        ws.disk.flush()?;
        ws.disk.drop_cache();
        if crate::fs::jbd2::plan_replay(ws, last.start, last.size)?.is_some() {
            bail!("the ext4 journal still needs recovery after replay; not resizing");
        }
        if r.orphans_left {
            p.log("Some deleted-but-open files remain; Linux finishes removing them at first boot".into());
        }
    }
    p.phase("Planning filesystem grow", 0);
    let plan = crate::fs::ext4grow::plan_grow(ws, last.start, new_size)?;
    p.log(format!("Partition {}: {} -> {}; {}", last.num, human(last.size), human(new_size), plan.summary()));
    // 1. partition entry
    let mut mbr = vec![0u8; 512];
    ws.read_at(0, &mut mbr)?;
    partition::mbr_set_size(&mut mbr, (last.num - 1) as usize, (new_size / 512) as u32);
    write_any(ws, 0, &mbr)?;
    ws.disk.flush()?;
    // 2. filesystem
    p.phase("Growing ext4 filesystem", plan.bytes());
    crate::fs::ext4grow::apply(&plan, &mut |off, d| {
        p.check()?;
        write_any(ws, off, d)?;
        p.add(d.len() as u64);
        Ok(())
    })?;
    ws.disk.flush()?;
    ws.disk.drop_cache();
    // 3. verify
    p.phase("Checking grown filesystem", 0);
    let bad = crate::fs::ext4grow::check(ws, last.start)?;
    if !bad.is_empty() {
        for b in &bad {
            p.log(format!("  problem: {b}"));
        }
        bail!("the grown filesystem failed its consistency check ({} problem(s))", bad.len());
    }
    p.log("Grown filesystem checked: all checksums, bitmaps, counts and backups consistent".into());
    Ok(format!("Expanded partition {} to {} ({})", last.num, human(new_size), plan.summary()))
}

/// Standalone expand of a card that already holds an image.
pub fn expand_card(d: DiskInfo, p: &Progress) -> Result<String> {
    let now = disk::list_disks()?;
    if !now.iter().any(|x| x.path == d.path && x.size == d.size) {
        bail!("card changed or was removed — refresh and select it again");
    }
    p.phase("Preparing card", 0);
    let log = |s: String| p.log(s);
    let mut ws = disk::open_write_in_place(&d, &log)?;
    let r = expand_last(&mut ws, p);
    ws.finish(&log)?;
    r
}

#[cfg(test)]
mod shrink_backup_tests {
    use super::*;

    /// Back up a whole-disk image file with shrinking (no hardware):
    /// SDCU_BACKUP_DISK=<disk.img> SDCU_BACKUP_OUT=<out.img.gz>
    #[test]
    #[ignore]
    fn backup_image_file_shrunk() {
        let (Ok(inp), Ok(out)) = (std::env::var("SDCU_BACKUP_DISK"), std::env::var("SDCU_BACKUP_OUT")) else { return };
        let size = std::fs::metadata(&inp).unwrap().len();
        let disk = DiskInfo {
            path: inp.clone(),
            id: "test".into(),
            model: "TestImage".into(),
            size,
            sector: 512,
            bus: "file".into(),
            mounts: vec![],
        };
        let p = Progress::new(true);
        let opts = BackupOpts { disk, out: PathBuf::from(&out), skip_free: true, verify: true, rescue: false, shrink: true };
        let m = backup(opts, &p).unwrap();
        eprintln!("{m}");
        let meta = image::load_meta(Path::new(&out)).unwrap();
        assert!(meta.shrunk, "image was not shrunk");
        assert!(meta.image_size < size);
    }
}
