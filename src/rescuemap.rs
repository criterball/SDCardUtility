//! ddrescue-style rescue imaging with a resumable map file.
//!
//! Output is a raw `.img` the size of the card plus a map file in GNU ddrescue's
//! format (`<img>.map`), so a run can be resumed later, here or with ddrescue.
//!
//! * Pass 1 (copy): read 1 MiB chunks; a chunk that fails is marked
//!   non-trimmed (`*`) and skipped, so all the easy data is saved first while
//!   the card still works.
//! * Pass 2 (scrape): failed chunks are read one 512-byte sector at a time with
//!   retries; sectors that still fail are marked bad (`-`).

use crate::device::BlockDev;
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

const CHUNK: u64 = 1 << 20;
const SECTOR: u64 = 512;
/// This many failed chunks in a row in pass 1 means the card is gone.
const DEAD_CHUNKS: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum St {
    NonTried,   // '?'
    NonTrimmed, // '*'
    Bad,        // '-'
    Done,       // '+'
}
impl St {
    fn ch(self) -> char {
        match self {
            St::NonTried => '?',
            St::NonTrimmed => '*',
            St::Bad => '-',
            St::Done => '+',
        }
    }
    fn from(c: char) -> Option<St> {
        Some(match c {
            '?' => St::NonTried,
            '*' | '/' => St::NonTrimmed, // treat non-scraped like non-trimmed
            '-' => St::Bad,
            '+' => St::Done,
            _ => return None,
        })
    }
}

/// Sorted, gap-free list of (start, len, status) covering the whole device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    pub size: u64,
    pub r: Vec<(u64, u64, St)>,
    pub pass: u32,
}

impl Map {
    pub fn new(size: u64) -> Self {
        Map { size, r: vec![(0, size, St::NonTried)], pass: 1 }
    }

    pub fn set(&mut self, start: u64, len: u64, st: St) {
        if len == 0 {
            return;
        }
        let end = start + len;
        let mut out = Vec::with_capacity(self.r.len() + 2);
        for &(s, l, x) in &self.r {
            let e = s + l;
            if e <= start || s >= end {
                out.push((s, l, x));
                continue;
            }
            if s < start {
                out.push((s, start - s, x));
            }
            if s <= start {
                out.push((start, len, st));
            }
            if e > end {
                out.push((end, e - end, x));
            }
        }
        // merge neighbours with equal status
        let mut m: Vec<(u64, u64, St)> = Vec::with_capacity(out.len());
        for x in out {
            match m.last_mut() {
                Some(l) if l.2 == x.2 && l.0 + l.1 == x.0 => l.1 += x.1,
                _ => m.push(x),
            }
        }
        self.r = m;
    }

    pub fn total(&self, st: St) -> u64 {
        self.r.iter().filter(|x| x.2 == st).map(|x| x.1).sum()
    }

    fn regions(&self, st: St) -> Vec<(u64, u64)> {
        self.r.iter().filter(|x| x.2 == st).map(|x| (x.0, x.1)).collect()
    }

    pub fn to_text(&self, pos: u64) -> String {
        let mut s = String::from("# Mapfile. Created by SDCardUtility (GNU ddrescue format)\n# current_pos  current_status  current_pass\n");
        let finished = self.total(St::NonTried) + self.total(St::NonTrimmed) == 0;
        let cur = if finished { '+' } else if self.pass == 1 { '?' } else { '*' };
        s += &format!("0x{pos:08X}     {cur}               {}\n", self.pass);
        s += "#      pos        size  status\n";
        for &(a, l, st) in &self.r {
            s += &format!("0x{a:08X}  0x{l:08X}  {}\n", st.ch());
        }
        s
    }

    pub fn parse(txt: &str, size: u64) -> Result<Map> {
        let mut lines = txt.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
        let status = lines.next().context("map file: missing status line")?;
        let pass = status.split_whitespace().nth(2).and_then(|x| x.parse().ok()).unwrap_or(1);
        let hex = |t: &str| u64::from_str_radix(t.trim_start_matches("0x").trim_start_matches("0X"), 16);
        let mut r = Vec::new();
        for l in lines {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 3 {
                bail!("map file: bad line '{l}'");
            }
            let st = f[2].chars().next().and_then(St::from).with_context(|| format!("map file: bad status in '{l}'"))?;
            r.push((hex(f[0])?, hex(f[1])?, st));
        }
        let mut m = Map { size, r: vec![(0, size, St::NonTried)], pass };
        let mut at = 0;
        for (a, l, st) in r {
            if a != at || a + l > size {
                bail!("map file does not match this card (gap or overrun at 0x{a:X})");
            }
            m.set(a, l, st);
            at = a + l;
        }
        if at != size {
            bail!("map file covers {at} bytes but the card has {size}");
        }
        Ok(m)
    }
}

pub fn map_path(img: &Path) -> PathBuf {
    let mut s = img.as_os_str().to_owned();
    s.push(".map");
    PathBuf::from(s)
}

#[cfg(windows)]
fn pwrite(f: &File, b: &[u8], off: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < b.len() {
        done += std::os::windows::fs::FileExt::seek_write(f, &b[done..], off + done as u64)?;
    }
    Ok(())
}
#[cfg(unix)]
fn pwrite(f: &File, b: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, b, off)
}

pub struct Hooks<'a> {
    /// Called with (bytes rescued so far, bytes still to try); return false to stop.
    pub tick: &'a mut dyn FnMut(&Map) -> bool,
    pub log: &'a dyn Fn(String),
}

/// Run (or resume) a rescue of `dev` into `img`. Returns the final map.
/// Stopping early (cancel, dead card) saves the map so a later run continues.
pub fn rescue(dev: &mut dyn BlockDev, img: &Path, retries: u32, h: Hooks) -> Result<Map> {
    let size = dev.size();
    let mp = map_path(img);
    let mut map = match std::fs::read_to_string(&mp) {
        Ok(t) if img.exists() => {
            let m = Map::parse(&t, size)?;
            (h.log)(format!("Resuming from {} ({} already rescued)", mp.display(), crate::util::human(m.total(St::Done))));
            m
        }
        _ => Map::new(size),
    };
    let f = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(img).with_context(|| format!("open {}", img.display()))?;
    if f.metadata()?.len() != size {
        f.set_len(size)?;
    }
    let save = |m: &Map, pos: u64| -> Result<()> {
        let tmp = mp.with_extension("map.tmp");
        std::fs::write(&tmp, m.to_text(pos))?;
        std::fs::rename(&tmp, &mp).context("save map file")
    };
    let mut last_save = std::time::Instant::now();
    let mut buf = vec![0u8; CHUNK as usize];
    let mut stopped: Option<String> = None;

    // Pass 1: copy.
    let mut fails = 0u32;
    'p1: for (s, l) in map.regions(St::NonTried) {
        let mut off = s;
        while off < s + l {
            let n = (CHUNK - off % CHUNK).min(s + l - off);
            let b = &mut buf[..n as usize];
            if dev.read_at(off, b).is_ok() {
                pwrite(&f, b, off).context("writing rescue image")?;
                map.set(off, n, St::Done);
                fails = 0;
            } else {
                map.set(off, n, St::NonTrimmed);
                fails += 1;
                if fails >= DEAD_CHUNKS {
                    stopped = Some(format!("the card stopped responding ({DEAD_CHUNKS} MB in a row unreadable)"));
                    break 'p1;
                }
            }
            off += n;
            if !(h.tick)(&map) {
                stopped = Some("cancelled".into());
                break 'p1;
            }
            if last_save.elapsed().as_secs() >= 5 {
                save(&map, off)?;
                last_save = std::time::Instant::now();
            }
        }
    }

    // Pass 2: scrape failed chunks sector by sector.
    if stopped.is_none() {
        map.pass = 2;
        let mut sec = [0u8; SECTOR as usize];
        'p2: for (s, l) in map.regions(St::NonTrimmed) {
            let mut off = s;
            while off < s + l {
                // Whole chunk first: after a resume, "failed" chunks are often fine again.
                if off % CHUNK == 0 && s + l - off >= CHUNK && dev.read_at(off, &mut buf).is_ok() {
                    pwrite(&f, &buf, off).context("writing rescue image")?;
                    map.set(off, CHUNK, St::Done);
                    off += CHUNK;
                    if !(h.tick)(&map) {
                        stopped = Some("cancelled".into());
                        break 'p2;
                    }
                    continue;
                }
                let n = (SECTOR - off % SECTOR).min(s + l - off);
                let b = &mut sec[..n as usize];
                let ok = (0..=retries).any(|_| dev.read_at(off, b).is_ok());
                if ok {
                    pwrite(&f, b, off).context("writing rescue image")?;
                }
                map.set(off, n, if ok { St::Done } else { St::Bad });
                off += n;
                if !(h.tick)(&map) {
                    stopped = Some("cancelled".into());
                    break 'p2;
                }
                if last_save.elapsed().as_secs() >= 5 {
                    save(&map, off)?;
                    last_save = std::time::Instant::now();
                }
            }
        }
    }
    f.sync_all()?;
    save(&map, 0)?;
    if let Some(why) = stopped {
        bail!("rescue stopped: {why}. Progress is saved in {}; run the rescue again to continue.", mp.display());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_set_and_text_roundtrip() {
        let mut m = Map::new(10 << 20);
        m.set(0, 3 << 20, St::Done);
        m.set(3 << 20, 1 << 20, St::NonTrimmed);
        m.set(3 << 20, 512, St::Bad);
        m.set((3 << 20) + 512, (1 << 20) - 512, St::Done);
        m.set(4 << 20, 1 << 20, St::Done);
        assert_eq!(m.r, vec![(0, 3 << 20, St::Done), (3 << 20, 512, St::Bad), ((3 << 20) + 512, (2 << 20) - 512, St::Done), (5 << 20, 5 << 20, St::NonTried)]);
        let t = m.to_text(0);
        assert_eq!(Map::parse(&t, 10 << 20).unwrap().r, m.r);
        assert!(Map::parse(&t, 11 << 20).is_err(), "map from another card is refused");
    }

    /// Card with permanently bad sectors and a dead stretch; output must equal the
    /// source everywhere except the bad sectors (zeros), and the map must say so.
    struct Flaky {
        data: Vec<u8>,
        bad: Vec<u64>,
        reads: u64,
        fail_after: Option<u64>,
    }
    impl BlockDev for Flaky {
        fn size(&self) -> u64 {
            self.data.len() as u64
        }
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
            self.reads += 1;
            if self.fail_after.is_some_and(|n| self.reads > n) {
                bail!("device gone");
            }
            let (s, e) = (off / 512, (off + buf.len() as u64).div_ceil(512));
            if self.bad.iter().any(|&b| b >= s && b < e) {
                bail!("I/O error");
            }
            buf.copy_from_slice(&self.data[off as usize..off as usize + buf.len()]);
            Ok(())
        }
    }

    fn card() -> Flaky {
        card_of(8)
    }
    fn card_of(mib: u64) -> Flaky {
        let data: Vec<u8> = (0..(mib << 20)).map(|i| (i * 7 % 253) as u8 + 1).collect();
        Flaky { data, bad: vec![10, 11, 4000, 9000], reads: 0, fail_after: None }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sdcu_rescue_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("card.img")
    }

    fn run(dev: &mut Flaky, img: &Path) -> Result<Map> {
        let mut tick = |_: &Map| true;
        rescue(dev, img, 1, Hooks { tick: &mut tick, log: &|_| {} })
    }

    #[test]
    fn rescues_everything_but_bad_sectors() {
        let mut c = card();
        let img = tmp("a");
        let m = run(&mut c, &img).unwrap();
        assert_eq!(m.total(St::Bad), 4 * 512);
        assert_eq!(m.total(St::Done), c.data.len() as u64 - 4 * 512);
        let out = std::fs::read(&img).unwrap();
        for (i, (a, b)) in out.iter().zip(&c.data).enumerate() {
            let s = i as u64 / 512;
            if c.bad.contains(&s) {
                assert_eq!(*a, 0);
            } else {
                assert_eq!(a, b, "byte {i}");
            }
        }
        let _ = std::fs::remove_dir_all(img.parent().unwrap());
    }

    #[test]
    fn resume_after_card_dies() {
        let img = tmp("b");
        let mut c = card_of(80);
        c.fail_after = Some(3); // dies after three reads
        c.bad.clear();
        let e = run(&mut c, &img).unwrap_err().to_string();
        assert!(e.contains("stopped responding") && e.contains("run the rescue again"), "{e}");
        let saved = Map::parse(&std::fs::read_to_string(map_path(&img)).unwrap(), 80 << 20).unwrap();
        assert_eq!(saved.total(St::Done), 3 << 20);
        // Card works again: the second run reads only the 77 missing chunks, and the image is complete.
        let mut c2 = card_of(80);
        c2.bad.clear();
        let m = run(&mut c2, &img).unwrap();
        assert_eq!(m.total(St::Done), 80 << 20);
        assert_eq!(c2.reads, 77);
        assert!(std::fs::read(&img).unwrap() == c2.data);
        let _ = std::fs::remove_dir_all(img.parent().unwrap());
    }
}
