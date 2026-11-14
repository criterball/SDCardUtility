//! Hidden developer/test command line:  SDCardUtility --cli <command> ... [--log file]
//!   list
//!   analyze <disk|image.img>
//!   backup  <disk> <out.img.gz> [--full] [--no-verify] [--rescue] [--shrink]
//!   restore <image> <disk> --yes-erase [--no-verify]
//!   format  <disk> --yes-erase [--fat32|--exfat] [--label NAME] [--overwrite]   (SD-spec quick format)
//!   rebuild-table <disk> --yes [--deep]   (scan, save old sector 0 next to the exe's cwd, write new MBR)
//!   restore-mbr <sector0.bin> <disk> --yes
//!   rescue  <disk|image> <out.img>   (ddrescue-style, resumable via <out.img>.map)
//!   carve   <disk|image> <out-folder>   (recover JPEG/PNG/MP4/MOV by content, read-only)
//!   fatcheck <disk|image> [--repair]   (repair only on a card; undo file saved to the current folder)
//!   expand  <disk> --yes   (grow the last partition + its ext4 to fill the card)
//!   findparts <disk|image.img> [--deep]   (read-only lost-partition scan + proposed MBR preview)
//! <disk> is the id shown by `list` (e.g. 4, "Disk 4", sdb, disk4).

use crate::device::FileDev;
use crate::disk::{self, DiskInfo};
use crate::job::{self, Progress};
use crate::util::human;
use anyhow::{bail, Result};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;

fn find_disk(sel: &str) -> Result<DiskInfo> {
    let disks = disk::list_disks()?;
    disks
        .into_iter()
        .find(|d| d.id == sel || d.id == format!("Disk {sel}") || d.path == sel)
        .ok_or_else(|| anyhow::anyhow!("no removable disk '{sel}' (use `list`)"))
}

pub fn run(args: Vec<String>) -> i32 {
    let mut log_file: Option<PathBuf> = None;
    let mut a: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(x) = it.next() {
        if x == "--log" {
            log_file = it.next().map(PathBuf::from);
        } else {
            a.push(x);
        }
    }
    let mut out: Vec<String> = Vec::new();
    let r = exec(&a, &mut out);
    if let Err(e) = &r {
        out.push(format!("ERROR: {e:#}"));
        eprintln!("ERROR: {e:#}");
    }
    if let Some(f) = log_file {
        if let Ok(mut fh) = std::fs::File::create(f) {
            for l in &out {
                let _ = writeln!(fh, "{l}");
            }
        }
    }
    if r.is_ok() { 0 } else { 1 }
}

fn wait(p: &Progress, out: &mut Vec<String>) -> Result<String> {
    let mut last = String::new();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let ph = p.phase.lock().unwrap().clone();
        let done = p.done.load(Relaxed);
        let tot = p.total.load(Relaxed);
        let el = p.phase_start.lock().unwrap().elapsed().as_secs_f64().max(0.1);
        let line = if tot > 0 {
            format!("{ph}: {:.1}% {} / {} ({}/s)", done as f64 * 100.0 / tot as f64, human(done), human(tot), human((done as f64 / el) as u64))
        } else {
            ph.clone()
        };
        if line != last {
            println!("{line}");
            last = line;
        }
        if let Some(r) = p.result.lock().unwrap().clone() {
            out.extend(p.log.lock().unwrap().iter().cloned());
            return r.map_err(|e| anyhow::anyhow!(e));
        }
    }
}

fn exec(a: &[String], out: &mut Vec<String>) -> Result<()> {
    macro_rules! say { ($s:expr) => {{ let s: String = $s; println!("{s}"); out.push(s); }}; }
    let has = |f: &str| a.iter().any(|x| x == f);
    match a.first().map(|s| s.as_str()) {
        Some("list") => {
            say!(format!("elevated: {}", disk::is_elevated()));
            for d in disk::list_disks()? {
                say!(format!("{} | {} | {} | {} | sector {} | mounts {:?}", d.id, d.path, d.model, human(d.size), d.sector, d.mounts));
            }
        }
        Some("analyze") => {
            let t = a.get(1).ok_or_else(|| anyhow::anyhow!("analyze <disk|image>"))?;
            let p = Progress::new(true);
            let pb = PathBuf::from(t);
            let an = if pb.is_file() {
                let mut dev = FileDev::open(&pb)?;
                crate::analyze::analyze(&mut dev, "image")?
            } else {
                let d = find_disk(t)?;
                let mut dev = disk::open_read(&d)?;
                crate::analyze::analyze(&mut dev, &d.model)?
            };
            job::log_analysis(&an, &p);
            if has("--check") {
                // Independent cross-check of the ext4 used-block map.
                let mut dev: Box<dyn crate::device::BlockDev> = if pb.is_file() {
                    Box::new(FileDev::open(&pb)?)
                } else {
                    Box::new(disk::open_read(&find_disk(t)?)?)
                };
                for part in &an.table.parts {
                    if let Ok(Some(fs)) = crate::fs::ext4::Ext4::open(&mut *dev, part.start, part.size) {
                        let (ni, nb, miss) = fs.verify_used_map(&mut *dev, &an.used)?;
                        say!(format!("ext4 check partition {}: {ni} inodes, {nb} blocks, {} misses", part.num, miss.len()));
                        for m in miss {
                            say!(format!("  MISS {m}"));
                        }
                    }
                }
            }
            say!(format!("image_end={} used={} ({} ranges) suggested='{}'", human(an.image_end), human(an.used_bytes()), an.used.0.len(), an.suggested_name));
            out.extend(p.log.lock().unwrap().iter().cloned());
        }
        Some("format") => {
            let d = a.get(1).ok_or_else(|| anyhow::anyhow!("format <disk> --yes-erase [--fat32|--exfat] [--label NAME]"))?;
            if !has("--yes-erase") {
                bail!("format erases the card: pass --yes-erase to confirm");
            }
            let disk = find_disk(d)?;
            use crate::sdformat::FsKind;
            let kind = if has("--fat32") { FsKind::Fat32 } else if has("--exfat") { FsKind::ExFat } else { FsKind::for_size(disk.size) };
            let overwrite = has("--overwrite");
            let label = a.iter().position(|x| x == "--label").and_then(|i| a.get(i + 1)).cloned().unwrap_or_default();
            let p = job::spawn(true, move |p| job::format_card(disk, kind, label, overwrite, p));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("rebuild-table") => {
            let d = a.get(1).ok_or_else(|| anyhow::anyhow!("rebuild-table <disk> --yes [--deep]"))?;
            if !has("--yes") {
                bail!("rebuild-table rewrites sector 0: pass --yes to confirm");
            }
            let disk = find_disk(d)?;
            let found = crate::findpart::scan(&mut disk::open_read(&disk)?, has("--deep"), |_| true)?;
            let dir = std::env::current_dir()?;
            let p = job::spawn(true, move |p| job::rebuild_table(disk, found, dir, p));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("restore-mbr") => {
            let (Some(f), Some(d)) = (a.get(1), a.get(2)) else { bail!("restore-mbr <sector0.bin> <disk> --yes") };
            if !has("--yes") {
                bail!("restore-mbr rewrites sector 0: pass --yes to confirm");
            }
            let (disk, file) = (find_disk(d)?, PathBuf::from(f));
            let p = job::spawn(true, move |p| job::restore_mbr(disk, file, p));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("rescue") => {
            let (Some(d), Some(o)) = (a.get(1), a.get(2)) else { bail!("rescue <disk> <out.img>") };
            let img = PathBuf::from(o);
            if PathBuf::from(d).is_file() {
                // Image file as the source (testing, or re-rescuing a copied image).
                let mut dev = FileDev::open(&PathBuf::from(d))?;
                let mut tick = |_: &crate::rescuemap::Map| true;
                let m = crate::rescuemap::rescue(&mut dev, &img, 2, crate::rescuemap::Hooks { tick: &mut tick, log: &|s| println!("{s}") })?;
                say!(format!("rescued {}, unreadable {}", human(m.total(crate::rescuemap::St::Done)), human(m.total(crate::rescuemap::St::Bad))));
            } else {
                let disk = find_disk(d)?;
                let p = job::spawn(true, move |p| job::rescue_card(disk, img, p));
                let m = wait(&p, out)?;
                say!(m);
            }
        }
        Some("carve") => {
            let (Some(d), Some(o)) = (a.get(1), a.get(2)) else { bail!("carve <disk|image> <out-folder>") };
            let dir = PathBuf::from(o);
            if PathBuf::from(d).is_file() {
                let mut dev = FileDev::open(&PathBuf::from(d))?;
                let got = crate::carve::carve(&mut dev, &dir, &mut |_, _| true)?;
                say!(format!("{} file(s) recovered to {}", got.len(), dir.display()));
            } else {
                let disk = find_disk(d)?;
                let p = job::spawn(true, move |p| job::carve_card(disk, dir, p));
                let m = wait(&p, out)?;
                say!(m);
            }
        }
        Some("fatcheck") => {
            let d = a.get(1).ok_or_else(|| anyhow::anyhow!("fatcheck <disk|image> [--repair]"))?;
            if PathBuf::from(d).is_file() {
                let p = Progress::new(true);
                let (m, _) = job::fat_check_dev(&mut FileDev::open(&PathBuf::from(d))?, &p)?;
                out.extend(p.log.lock().unwrap().iter().cloned());
                say!(m);
            } else {
                let (disk, repair, dir) = (find_disk(d)?, has("--repair"), std::env::current_dir()?);
                let p = job::spawn(true, move |p| job::fat_check(disk, repair, dir, p));
                let m = wait(&p, out)?;
                say!(m);
            }
        }
        #[cfg(feature = "dev-tools")]
        Some("fat-unlink") => {
            // TEST ONLY: delete a root-directory entry (and its long-name entries) on a FAT32
            // card without freeing its clusters, which turns the file into a lost chain.
            let (Some(d), Some(name)) = (a.get(1), a.get(2)) else { bail!("fat-unlink <disk> <8.3 NAME> --yes") };
            if !has("--yes") {
                bail!("pass --yes");
            }
            let disk = find_disk(d)?;
            use crate::device::BlockDev;
            let mut dev = disk::open_read(&disk)?;
            let part = crate::partition::parse(&mut dev)?.parts.into_iter().next().ok_or_else(|| anyhow::anyhow!("no partition"))?;
            let mut bs = [0u8; 512];
            dev.read_at(part.start, &mut bs)?;
            let le = |o: usize, n: usize| bs[o..o + n].iter().rev().fold(0u64, |a, &b| a << 8 | b as u64);
            let (bps, spc, rsv, nf, fsz, root) = (le(11, 2), le(13, 1), le(14, 2), le(16, 1), le(36, 4), le(44, 4));
            let data = part.start + (rsv + nf * fsz) * bps;
            let rootoff = data + (root - 2) * spc * bps;
            let mut dir = vec![0u8; (spc * bps) as usize];
            dev.read_at(rootoff, &mut dir)?;
            let (base, ext) = name.split_once('.').unwrap_or((name.as_str(), ""));
            let want = format!("{:<8}{:<3}", base.to_uppercase(), ext.to_uppercase());
            let i = dir.chunks_exact(32).position(|e| e[11] != 0x0F && &e[..11] == want.as_bytes()).ok_or_else(|| anyhow::anyhow!("{want} not found in root"))?;
            let mut k = i;
            loop {
                dir[k * 32] = 0xE5;
                if k == 0 || dir[(k - 1) * 32 + 11] != 0x0F {
                    break;
                }
                k -= 1;
            }
            drop(dev);
            let log = |s: String| println!("{s}");
            let mut ws = disk::open_write_in_place(&disk, &log)?;
            let mut b = crate::util::AlignedBuf::new(dir.len());
            b.copy_from_slice(&dir);
            ws.disk.write_aligned(rootoff, &b)?;
            ws.finish(&log)?;
            say!(format!("unlinked {want} (entries {k}..={i}); its clusters are now lost"));
        }
        Some("expand") => {
            let d = a.get(1).ok_or_else(|| anyhow::anyhow!("expand <disk> --yes"))?;
            if !has("--yes") {
                bail!("expand rewrites the partition table and filesystem metadata: pass --yes to confirm");
            }
            let disk = find_disk(d)?;
            let p = job::spawn(true, move |p| job::expand_card(disk, p));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("findparts") => {
            let t = a.get(1).ok_or_else(|| anyhow::anyhow!("findparts <disk|image> [--deep]"))?;
            let pb = PathBuf::from(t);
            let mut dev: Box<dyn crate::device::BlockDev> =
                if pb.is_file() { Box::new(FileDev::open(&pb)?) } else { Box::new(disk::open_read(&find_disk(t)?)?) };
            let deep = has("--deep");
            let size = dev.size();
            let mut last = std::time::Instant::now();
            let found = crate::findpart::scan(&mut *dev, deep, |d| {
                if last.elapsed().as_secs() >= 5 {
                    eprintln!("  scanned {} of {}", human(d), human(size));
                    last = std::time::Instant::now();
                }
                true
            })?;
            say!(format!("{} filesystem(s) found ({} scan):", found.len(), if deep { "deep" } else { "quick" }));
            for f in &found {
                say!(format!(
                    "  {:<6} start {} (sector {}), size {}, label '{}'",
                    f.kind, f.offset, f.offset / 512, human(f.size), f.label
                ));
            }
            if !found.is_empty() {
                // Preview only: show the MBR a rebuild would write. Nothing is written.
                let mut old = [0u8; 512];
                dev.read_at(0, &mut old)?;
                match crate::findpart::build_mbr(&found, size, &old) {
                    Ok(m) => {
                        say!("Proposed MBR (preview, not written):".to_string());
                        for i in 0..4 {
                            let e = &m[446 + i * 16..462 + i * 16];
                            let (s0, n) = (u32::from_le_bytes(e[8..12].try_into()?), u32::from_le_bytes(e[12..16].try_into()?));
                            if e[4] != 0 {
                                say!(format!("  #{} type 0x{:02X} start sector {s0}, {n} sectors ({})", i + 1, e[4], human(n as u64 * 512)));
                            }
                        }
                    }
                    Err(e) => say!(format!("No MBR can be proposed: {e}")),
                }
            }
        }
        Some("backup") => {
            let (Some(d), Some(o)) = (a.get(1), a.get(2)) else { bail!("backup <disk> <out.img.gz>") };
            let opts = job::BackupOpts { disk: find_disk(d)?, out: PathBuf::from(o), skip_free: !has("--full"), verify: !has("--no-verify"), rescue: has("--rescue"), shrink: has("--shrink") };
            let p = job::spawn(true, move |p| job::backup(opts, p));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("restore") => {
            let (Some(i), Some(d)) = (a.get(1), a.get(2)) else { bail!("restore <image> <disk> --yes-erase") };
            if !has("--yes-erase") {
                bail!("restore erases the card: pass --yes-erase to confirm");
            }
            let opts = job::RestoreOpts { image: PathBuf::from(i), disk: find_disk(d)?, expand: has("--expand"), verify: !has("--no-verify") };
            let p = job::spawn(true, move |p| job::restore(opts, p));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("scan") => {
            let d = find_disk(a.get(1).ok_or_else(|| anyhow::anyhow!("scan <disk> [--seconds N]"))?)?;
            let secs: u64 = a.iter().position(|x| x == "--seconds").and_then(|i| a.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(0);
            let map = std::sync::Arc::new(std::sync::Mutex::new(job::ScanMap::default()));
            let m2 = map.clone();
            let p = job::spawn(true, move |p| job::surface_scan(d, p, &m2));
            if secs > 0 {
                let p2 = p.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                    p2.cancel.store(true, Relaxed);
                });
            }
            let r = wait(&p, out);
            let m = map.lock().unwrap();
            let scanned: Vec<_> = m.cells.iter().filter(|c| c.secs > 0.0).collect();
            let speeds: Vec<u64> = scanned.iter().map(|c| (c.bytes as f64 / c.secs) as u64).collect();
            say!(format!(
                "cells scanned {}/{}  bad sectors {}  speed min {}/s max {}/s",
                scanned.len(),
                m.cells.len(),
                m.bad_total,
                human(speeds.iter().copied().min().unwrap_or(0)),
                human(speeds.iter().copied().max().unwrap_or(0))
            ));
            match r {
                Ok(msg) => say!(msg),
                Err(e) if secs > 0 && e.to_string().contains("cancelled") => say!(format!("stopped after {secs}s as requested")),
                Err(e) => return Err(e),
            }
        }
        Some("fakecheck") => {
            let d = find_disk(a.get(1).ok_or_else(|| anyhow::anyhow!("fakecheck <disk> --yes-write"))?)?;
            if !has("--yes-write") {
                bail!("fakecheck writes test data (and restores it): pass --yes-write to confirm");
            }
            let map = std::sync::Arc::new(std::sync::Mutex::new(crate::fakecheck::FakeMap::default()));
            let m2 = map.clone();
            let p = job::spawn(true, move |p| crate::fakecheck::fake_check(d, p, &m2));
            let r = wait(&p, out);
            let m = map.lock().unwrap();
            let line: String = m
                .areas
                .iter()
                .map(|a| match a.1 {
                    crate::fakecheck::AreaState::Good => '.',
                    crate::fakecheck::AreaState::Aliased => 'A',
                    crate::fakecheck::AreaState::Lost => 'X',
                    crate::fakecheck::AreaState::Error => 'E',
                    crate::fakecheck::AreaState::Pending => '?',
                })
                .collect();
            say!(format!("areas: {line}"));
            say!(r?);
        }
        Some("bench") => {
            let d = find_disk(a.get(1).ok_or_else(|| anyhow::anyhow!("bench <disk> --yes-write"))?)?;
            if !has("--yes-write") {
                bail!("bench writes to a test area (and restores it): pass --yes-write to confirm");
            }
            let res = std::sync::Arc::new(std::sync::Mutex::new(None));
            let p = job::spawn(true, move |p| crate::bench::benchmark(d, p, &res));
            let m = wait(&p, out)?;
            say!(m);
        }
        Some("captest") => {
            let d = find_disk(a.get(1).ok_or_else(|| anyhow::anyhow!("captest <disk> --yes-erase"))?)?;
            if !has("--yes-erase") {
                bail!("captest erases the whole card: pass --yes-erase to confirm");
            }
            let map = std::sync::Arc::new(std::sync::Mutex::new(crate::capacity::CapMap::default()));
            let m2 = map.clone();
            let p = job::spawn(true, move |p| crate::capacity::capacity_test(d, p, &m2));
            let r = wait(&p, out);
            let m = map.lock().unwrap();
            let line: String = m
                .cells
                .iter()
                .map(|c| {
                    if c.lost + c.errors > 0 {
                        'X'
                    } else if c.overwritten > 0 {
                        'A'
                    } else if c.checked >= c.bytes && c.bytes > 0 {
                        '.'
                    } else {
                        '?'
                    }
                })
                .collect();
            for row in line.as_bytes().chunks(40) {
                say!(format!("map: {}", String::from_utf8_lossy(row)));
            }
            say!(r?);
        }
        _ => bail!("commands: list | analyze | backup | restore | scan | fakecheck | captest | bench"),
    }
    Ok(())
}
