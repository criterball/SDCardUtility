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
}

pub fn backup(o: BackupOpts, p: &Progress) -> Result<String> {
    if let Some(parent) = o.out.parent() {
        if disk::disk_of_path(parent).as_deref() == Some(o.disk.id.as_str()) {
            bail!("the image cannot be saved onto the card that is being backed up");
        }
    }
    p.phase("Analysing card", 0);
    // Read-only handle: the source card is never written.
    let mut dev = disk::open_read(&o.disk)?;
    let a = analyze(&mut dev, &o.disk.model)?;
    log_analysis(&a, p);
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
        let dev = &mut dev;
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
    };
    image::save_meta(&o.out, &meta)?;
    let name = o.out.file_name().unwrap().to_string_lossy().to_string();
    std::fs::write(sha_path(&o.out), format!("{file_hash} *{name}\n"))?;
    let gz_size = std::fs::metadata(&o.out)?.len();
    p.log(format!("Saved {} ({} compressed)", o.out.display(), human(gz_size)));

    if o.verify {
        verify_image(&o.out, &raw, a.image_end, p)?;
    }
    Ok(format!(
        "Backup complete: {} image stored in {} ({})",
        human(a.image_end),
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
    if !image::is_gzip(path) {
        let _ = image::open_stream(path)?; // rejects xz with a clear message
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
        p.log("Note: expanding the last partition is not available in this build yet; Raspberry Pi OS grows its root partition on first boot.".into());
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
