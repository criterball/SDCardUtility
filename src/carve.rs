//! Photo/video recovery by file carving (read-only), in the spirit of PhotoRec.
//!
//! Every 512-byte sector start is checked for a JPEG, PNG or MP4/MOV header.
//! The file length comes from walking the format's own structure (JPEG
//! markers, PNG chunks, ISO-BMFF boxes), so no filesystem is needed. Files
//! must be stored in one piece (normal for cards written by cameras/phones);
//! fragmented files come out truncated or are skipped.

use crate::device::BlockDev;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

const SECTOR: u64 = 512;
const SCAN: usize = 4 << 20;
const MAX_IMAGE: u64 = 128 << 20;
const MAX_VIDEO: u64 = 16 << 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Carved {
    pub offset: u64,
    pub len: u64,
    pub ext: &'static str,
    pub path: PathBuf,
}

/// Sequential reader with a small cache, for walking structures past the scan buffer.
struct Rd<'a> {
    dev: &'a mut dyn BlockDev,
    base: u64,
    buf: Vec<u8>,
}
impl Rd<'_> {
    fn byte(&mut self, off: u64) -> Option<u8> {
        if off >= self.dev.size() {
            return None;
        }
        if off < self.base || off >= self.base + self.buf.len() as u64 {
            let start = off / SECTOR * SECTOR;
            let n = ((1u64 << 20).min(self.dev.size() - start)) as usize;
            self.buf.resize(n, 0);
            self.dev.read_at(start, &mut self.buf).ok()?;
            self.base = start;
        }
        Some(self.buf[(off - self.base) as usize])
    }
    fn bytes<const N: usize>(&mut self, off: u64) -> Option<[u8; N]> {
        let mut a = [0u8; N];
        for (i, x) in a.iter_mut().enumerate() {
            *x = self.byte(off + i as u64)?;
        }
        Some(a)
    }
}

/// JPEG: walk marker segments to SOS, then entropy data to EOI.
fn jpeg_len(r: &mut Rd, at: u64) -> Option<u64> {
    let mut p = at + 2;
    loop {
        if p - at > MAX_IMAGE {
            return None;
        }
        if r.byte(p)? != 0xFF {
            return None;
        }
        let mut m = r.byte(p + 1)?;
        while m == 0xFF {
            p += 1; // fill bytes
            m = r.byte(p + 1)?;
        }
        match m {
            0xD9 => return Some(p + 2 - at),
            0x01 | 0xD0..=0xD7 => p += 2,
            0xDA => {
                let [h, l] = r.bytes::<2>(p + 2)?;
                p += 2 + u16::from_be_bytes([h, l]) as u64;
                // entropy-coded data: stop at a marker that isn't stuffing or a restart
                loop {
                    if p - at > MAX_IMAGE {
                        return None;
                    }
                    if r.byte(p)? == 0xFF {
                        let n = r.byte(p + 1)?;
                        if n == 0x00 || (0xD0..=0xD7).contains(&n) || n == 0xFF {
                            p += if n == 0xFF { 1 } else { 2 };
                            continue;
                        }
                        break; // next marker (EOI, or another SOS for progressive)
                    }
                    p += 1;
                }
            }
            0xC0..=0xFE => {
                let [h, l] = r.bytes::<2>(p + 2)?;
                let len = u16::from_be_bytes([h, l]) as u64;
                if len < 2 {
                    return None;
                }
                p += 2 + len;
            }
            _ => return None,
        }
    }
}

/// PNG: walk chunks to IEND.
fn png_len(r: &mut Rd, at: u64) -> Option<u64> {
    let mut p = at + 8;
    loop {
        let len = u32::from_be_bytes(r.bytes::<4>(p)?) as u64;
        let ty = r.bytes::<4>(p + 4)?;
        if !ty.iter().all(|c| c.is_ascii_alphabetic()) || len > MAX_IMAGE {
            return None;
        }
        p += 12 + len;
        if &ty == b"IEND" {
            return Some(p - at);
        }
        if p - at > MAX_IMAGE {
            return None;
        }
    }
}

/// MP4/MOV (ISO base media): walk top-level boxes; needs ftyp, moov and mdat.
fn bmff_len(r: &mut Rd, at: u64, dev_size: u64) -> Option<u64> {
    let mut p = at;
    let (mut moov, mut mdat) = (false, false);
    loop {
        let Some(hdr) = r.bytes::<8>(p) else { break };
        let ty = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let known = [b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"uuid", b"meta", b"pdin", b"moof", b"mfra", b"udta"];
        if !known.iter().any(|k| **k == ty) {
            break;
        }
        let mut size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        if size == 1 {
            size = u64::from_be_bytes(r.bytes::<8>(p + 8)?);
        } else if size == 0 {
            size = dev_size - p; // "to end of file": can't tell, give up below
        }
        if size < 8 || p + size > dev_size || p + size - at > MAX_VIDEO {
            return None;
        }
        moov |= &ty == b"moov";
        mdat |= &ty == b"mdat";
        p += size;
    }
    (moov && mdat).then_some(p - at)
}

fn detect(b: &[u8]) -> Option<&'static str> {
    if b.len() >= 12 {
        if b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF && (0xC0..=0xFE).contains(&b[3]) {
            return Some("jpg");
        }
        if b[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
            return Some("png");
        }
        if &b[4..8] == b"ftyp" && u32::from_be_bytes([b[0], b[1], b[2], b[3]]) >= 16 {
            return Some(if &b[8..10] == b"qt" { "mov" } else { "mp4" });
        }
    }
    None
}

/// Scan `dev` and save every recoverable file into `out`. `tick(done_bytes, files)`
/// is called often; return false to stop (files found so far are kept).
pub fn carve(dev: &mut dyn BlockDev, out: &Path, tick: &mut dyn FnMut(u64, usize) -> bool) -> Result<Vec<Carved>> {
    std::fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let size = dev.size();
    let mut found = Vec::new();
    let mut buf = vec![0u8; SCAN];
    let mut off = 0u64;
    let mut next = 0u64; // skip inside files already recovered
    while off < size {
        if !tick(off, found.len()) {
            break;
        }
        let n = (SCAN as u64).min(size - off) as usize;
        if dev.read_at(off, &mut buf[..n]).is_err() {
            off += n as u64; // unreadable area: skip (use Rescue image first on failing cards)
            continue;
        }
        let mut hits = Vec::new();
        for s in (0..n).step_by(SECTOR as usize) {
            let at = off + s as u64;
            if at < next {
                continue;
            }
            if let Some(ext) = detect(&buf[s..n.min(s + 16)]) {
                hits.push((at, ext));
            }
        }
        for (at, ext) in hits {
            if at < next {
                continue;
            }
            let mut r = Rd { dev: &mut *dev, base: u64::MAX, buf: Vec::new() };
            let len = match ext {
                "jpg" => jpeg_len(&mut r, at),
                "png" => png_len(&mut r, at),
                _ => bmff_len(&mut r, at, size),
            };
            let Some(len) = len.filter(|&l| l >= 256 && at + l <= size) else { continue };
            let path = out.join(format!("{}_{:010}.{ext}", ext, at / SECTOR));
            save(dev, at, len, &path)?;
            found.push(Carved { offset: at, len, ext, path });
            next = (at + len).next_multiple_of(SECTOR);
        }
        off += n as u64;
    }
    tick(size.min(off), found.len());
    Ok(found)
}

fn save(dev: &mut dyn BlockDev, at: u64, len: u64, path: &Path) -> Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?);
    let mut b = vec![0u8; 1 << 20];
    let mut done = 0u64;
    while done < len {
        let n = (b.len() as u64).min(len - done) as usize;
        dev.read_at(at + done, &mut b[..n])?;
        f.write_all(&b[..n])?;
        done += n as u64;
    }
    f.flush()?;
    Ok(())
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

    /// JPEG-shaped stream: SOI, APP1 holding an embedded thumbnail JPEG, DQT, SOS,
    /// entropy data with stuffed FF00 and a restart marker, EOI.
    fn fake_jpeg(body: usize) -> Vec<u8> {
        let mut thumb = vec![0xFF, 0xD8, 0xFF, 0xDB, 0, 4, 1, 2, 0xFF, 0xDA, 0, 2, 9, 9, 0xFF, 0xD9];
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE1];
        j.extend_from_slice(&((thumb.len() + 2) as u16).to_be_bytes());
        j.append(&mut thumb);
        j.extend_from_slice(&[0xFF, 0xDB, 0, 67]);
        j.extend(std::iter::repeat_n(1u8, 65));
        j.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0]);
        for i in 0..body {
            j.push((i * 31 % 251) as u8);
            if i % 1000 == 0 {
                j.extend_from_slice(&[0xFF, 0x00]);
            }
            if i % 5000 == 0 {
                j.extend_from_slice(&[0xFF, 0xD3]);
            }
        }
        // body bytes are < 0xFB, so the only FF bytes are the stuffing/restart ones above
        j.extend_from_slice(&[0xFF, 0xD9]);
        j
    }

    fn fake_png(n: usize) -> Vec<u8> {
        let mut p = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        for (ty, len) in [(b"IHDR", 13usize), (b"IDAT", n), (b"IEND", 0)] {
            p.extend_from_slice(&(len as u32).to_be_bytes());
            p.extend_from_slice(ty);
            p.extend((0..len).map(|i| (i % 200) as u8));
            p.extend_from_slice(&[1, 2, 3, 4]);
        }
        p
    }

    fn fake_mp4(n: usize) -> Vec<u8> {
        let mut ftyp = b"isom".to_vec();
        ftyp.extend_from_slice(&[0, 0, 2, 0]);
        ftyp.extend_from_slice(b"isomiso2mp41");
        ftyp.resize(24, 0);
        let mut v = Vec::new();
        for (ty, body) in [(b"ftyp", ftyp), (b"mdat", (0..n).map(|i| (i % 97) as u8).collect()), (b"moov", vec![7u8; 500])] {
            v.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
            v.extend_from_slice(ty);
            v.extend_from_slice(&body);
        }
        v
    }

    #[test]
    fn carves_jpeg_png_mp4_and_skips_embedded() {
        let files = [(1u64 << 20, fake_jpeg(300_000), "jpg"), (3 << 20, fake_png(50_000), "png"), ((5 << 20) + 512, fake_mp4(2_000_000), "mp4"), ((9 << 20) + 4096, fake_jpeg(20_000), "jpg")];
        let mut d = vec![0u8; 12 << 20];
        for (at, f, _) in &files {
            d[*at as usize..*at as usize + f.len()].copy_from_slice(f);
        }
        // A truncated JPEG header with no end must be ignored.
        d[(11 << 20)..(11 << 20) + 4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        let out = std::env::temp_dir().join(format!("sdcu_carve_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let got = carve(&mut Mem(d), &out, &mut |_, _| true).unwrap();
        assert_eq!(got.len(), 4, "{got:?}");
        for ((at, f, ext), c) in files.iter().zip(&got) {
            assert_eq!((c.offset, c.len, c.ext), (*at, f.len() as u64, *ext));
            assert!(std::fs::read(&c.path).unwrap() == *f);
        }
        let _ = std::fs::remove_dir_all(&out);
    }

    /// Real files: SDCU_CARVE_FILES=<dir with .jpg/.png> packs them sector-aligned with
    /// junk between, carves, and checks every file comes back byte-identical.
    #[test]
    #[ignore]
    fn carve_real_files() {
        let Ok(dir) = std::env::var("SDCU_CARVE_FILES") else { return };
        let mut d = Vec::new();
        let mut want = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let ext = p.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
            if !["jpg", "jpeg", "png", "mp4", "mov"].contains(&ext.as_str()) {
                continue;
            }
            let f = std::fs::read(&p).unwrap();
            d.extend((0..70_000).map(|i| (i * 13 % 241) as u8)); // junk
            d.resize(d.len().next_multiple_of(512), 0);
            want.push((d.len() as u64, f.clone(), p));
            d.extend_from_slice(&f);
        }
        d.resize(d.len().next_multiple_of(512) + 512, 0);
        let out = std::env::temp_dir().join(format!("sdcu_carve_real_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let got = carve(&mut Mem(d), &out, &mut |_, _| true).unwrap();
        for (at, f, p) in &want {
            let c = got.iter().find(|c| c.offset == *at);
            match c {
                Some(c) if std::fs::read(&c.path).unwrap() == *f => {}
                Some(c) => panic!("{} carved with wrong length {} (want {})", p.display(), c.len, f.len()),
                None => panic!("{} not found", p.display()),
            }
        }
        eprintln!("{} real files carved byte-identical ({} found in total)", want.len(), got.len());
        let _ = std::fs::remove_dir_all(&out);
    }
}
