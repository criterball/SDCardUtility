//! Image files: .img.gz / .img streams and the .json sidecar written next to each backup.

use crate::partition::{Part, Scheme};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ImageMeta {
    pub tool: String,
    pub version: String,
    pub created: String,
    pub source_model: String,
    pub source_size: u64,
    /// Uncompressed image size in bytes.
    pub image_size: u64,
    /// SHA-256 of the uncompressed image.
    pub sha256: String,
    /// SHA-256 of the file on disk (.img.gz).
    pub file_sha256: String,
    pub os_name: Option<String>,
    pub raspberry_pi: bool,
    pub skip_free: bool,
    pub scheme: Scheme,
    pub partitions: Vec<Part>,
    /// Byte ranges holding real data (others are zero / free space).
    pub used: Vec<(u64, u64)>,
    /// Smallest card the image can be restored to.
    pub min_restore_size: u64,
    /// Rescue backups: byte ranges that could not be read and are zeros in the image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bad: Vec<(u64, u64)>,
    /// The last ext4 partition was shrunk to its minimum; expanding on restore gives the
    /// space back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shrunk: bool,
}

pub fn meta_path(img: &Path) -> PathBuf {
    let mut s = img.as_os_str().to_owned();
    s.push(".json");
    PathBuf::from(s)
}

pub fn load_meta(img: &Path) -> Option<ImageMeta> {
    let txt = std::fs::read_to_string(meta_path(img)).ok()?;
    serde_json::from_str(&txt).ok()
}

pub fn save_meta(img: &Path, m: &ImageMeta) -> Result<()> {
    std::fs::write(meta_path(img), serde_json::to_string_pretty(m)?).context("write .json sidecar")
}

pub fn is_gzip(path: &Path) -> bool {
    let mut b = [0u8; 2];
    File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && b == [0x1F, 0x8B]
}

const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];

pub fn is_xz(path: &Path) -> bool {
    let mut b = [0u8; 6];
    File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && b == XZ_MAGIC
}

/// Uncompressed byte stream of an image file (.img.gz, .img.xz or plain .img).
pub fn open_stream(path: &Path) -> Result<Box<dyn Read + Send>> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    if is_gzip(path) {
        Ok(Box::new(flate2::read::MultiGzDecoder::new(BufReader::with_capacity(1 << 20, f))))
    } else if is_xz(path) {
        Ok(Box::new(XzReader::new(BufReader::with_capacity(1 << 20, f))))
    } else {
        Ok(Box::new(BufReader::with_capacity(1 << 20, f)))
    }
}

/// Streaming xz decoder. lzma-rs only decodes into a `Write`, so it runs on a
/// worker thread and hands 1 MB chunks over a bounded channel.
pub struct XzReader {
    rx: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    cur: Vec<u8>,
    pos: usize,
    done: bool,
}

struct ChanWriter {
    tx: std::sync::mpsc::SyncSender<std::io::Result<Vec<u8>>>,
    buf: Vec<u8>,
}
const XZ_CHUNK: usize = 1 << 20;
impl Write for ChanWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= XZ_CHUNK {
            self.flush()?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(XZ_CHUNK + 65536));
            // A closed receiver means the reader was dropped (job cancelled): stop decoding.
            self.tx.send(Ok(chunk)).map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "reader closed"))?;
        }
        Ok(())
    }
}

impl XzReader {
    pub fn new<R: std::io::BufRead + Send + 'static>(mut src: R) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        std::thread::spawn(move || {
            let mut w = ChanWriter { tx: tx.clone(), buf: Vec::with_capacity(XZ_CHUNK + 65536) };
            let r = lzma_rs::xz_decompress(&mut src, &mut w).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("xz: {e}")));
            let r = r.and_then(|_| w.flush());
            if let Err(e) = r {
                let _ = tx.send(Err(e));
            }
        });
        XzReader { rx, cur: Vec::new(), pos: 0, done: false }
    }
}

impl Read for XzReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.cur.len() {
            if self.done {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(Ok(c)) => {
                    self.cur = c;
                    self.pos = 0;
                }
                Ok(Err(e)) => {
                    self.done = true;
                    return Err(e);
                }
                Err(_) => {
                    self.done = true;
                    return Ok(0);
                }
            }
        }
        let n = out.len().min(self.cur.len() - self.pos);
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Uncompressed size of a single-stream .xz file, read from its index at the
/// end of the file (no decompression). None if the layout isn't the simple case
/// (multiple streams, stream padding, damaged footer); callers then measure.
pub fn xz_uncompressed_size(path: &Path) -> Option<u64> {
    use std::io::{Seek, SeekFrom};
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len < 32 {
        return None;
    }
    let mut foot = [0u8; 12];
    f.seek(SeekFrom::Start(len - 12)).ok()?;
    f.read_exact(&mut foot).ok()?;
    if &foot[10..12] != b"YZ" {
        return None;
    }
    let backward = (u32::from_le_bytes(foot[4..8].try_into().ok()?) as u64 + 1) * 4;
    if backward + 12 + 12 > len {
        return None;
    }
    let mut idx = vec![0u8; backward as usize];
    f.seek(SeekFrom::Start(len - 12 - backward)).ok()?;
    f.read_exact(&mut idx).ok()?;
    if idx[0] != 0 {
        return None;
    }
    let mut p = 1usize;
    let varint = |p: &mut usize| -> Option<u64> {
        let mut v = 0u64;
        for i in 0..9 {
            let b = *idx.get(*p)?;
            *p += 1;
            v |= ((b & 0x7F) as u64) << (7 * i);
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    };
    let n = varint(&mut p)?;
    let mut total = 0u64;
    let mut unpadded = 0u64;
    for _ in 0..n {
        unpadded += varint(&mut p)?.div_ceil(4) * 4;
        total = total.checked_add(varint(&mut p)?)?;
    }
    // Single stream only: header (12) + padded blocks + index + footer (12) == file length.
    (12 + unpadded + backward + 12 == len).then_some(total)
}

/// Fill `buf` as far as possible; returns bytes read (short only at end of stream).
pub fn read_fill(r: &mut dyn Read, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("reading image"),
        }
    }
    Ok(n)
}

/// Writer adapter that SHA-256 hashes everything passing through.
pub struct HashWriter<W: Write> {
    pub inner: W,
    pub hash: sha2::Sha256,
}
impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let n = self.inner.write(b)?;
        self.hash.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize) -> Vec<u8> {
        // Mixed content: zeros (like free space) and pseudo-random bytes.
        let mut v = vec![0u8; n];
        let mut x = 0x1234_5678u32;
        for (i, b) in v.iter_mut().enumerate() {
            if (i / 300_000) % 2 == 1 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *b = x as u8;
            }
        }
        v
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sdcu_xz_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    fn read_all(p: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        open_stream(p).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn xz_roundtrip_lzma_rs() {
        let data = sample(3_000_000);
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut &data[..], &mut xz).unwrap();
        let p = tmp("a.img.xz");
        std::fs::write(&p, &xz).unwrap();
        assert!(is_xz(&p) && !is_gzip(&p));
        assert_eq!(xz_uncompressed_size(&p), Some(data.len() as u64));
        assert!(read_all(&p) == data);
    }

    /// Multi-block file from the real xz tool (as Raspberry Pi OS images are made), if installed.
    #[test]
    fn xz_multiblock_from_xz_tool() {
        let data = sample(5_000_000);
        let raw = tmp("b.img");
        std::fs::write(&raw, &data).unwrap();
        let ok = std::process::Command::new("xz")
            .args(["-kf", "-1", "--block-size=1MiB"])
            .arg(&raw)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("xz tool not found; skipping");
            return;
        }
        let p = tmp("b.img.xz");
        assert_eq!(xz_uncompressed_size(&p), Some(data.len() as u64));
        assert!(read_all(&p) == data);
    }

    /// An interrupted download: no index to read the size from, and decoding must fail.
    #[test]
    fn xz_truncated_rejected() {
        let data = sample(2_000_000);
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut &data[..], &mut xz).unwrap();
        xz.truncate(xz.len() * 2 / 3);
        let p = tmp("t.img.xz");
        std::fs::write(&p, &xz).unwrap();
        assert_eq!(xz_uncompressed_size(&p), None);
        let mut out = Vec::new();
        assert!(open_stream(&p).unwrap().read_to_end(&mut out).is_err());
    }

    /// A damaged file must fail (xz's CRC64 check), never restore silently wrong data.
    #[test]
    fn xz_corrupt_reports_error() {
        let data = sample(2_000_000);
        let raw = tmp("c.img");
        std::fs::write(&raw, &data).unwrap();
        let ok = std::process::Command::new("xz").args(["-kf", "-1", "--check=crc64"]).arg(&raw).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("xz tool not found; skipping");
            return;
        }
        let p = tmp("c.img.xz");
        let mut xz = std::fs::read(&p).unwrap();
        let mid = xz.len() / 2;
        xz[mid] ^= 0x01;
        std::fs::write(&p, &xz).unwrap();
        let mut out = Vec::new();
        let r = open_stream(&p).unwrap().read_to_end(&mut out);
        assert!(r.is_err(), "corrupt xz decoded without error");
    }

    /// Throughput check: cargo test --release xz_speed -- --ignored --nocapture
    #[test]
    #[ignore]
    fn xz_speed() {
        let data = sample(256 << 20);
        let raw = tmp("s.img");
        std::fs::write(&raw, &data).unwrap();
        let st = std::process::Command::new("xz").args(["-kf", "-6", "-T4"]).arg(&raw).status().unwrap();
        assert!(st.code() != Some(1), "xz failed: {st:?}"); // 2 = warning only
        let p = tmp("s.img.xz");
        let t = std::time::Instant::now();
        let mut r = open_stream(&p).unwrap();
        let mut buf = vec![0u8; 4 << 20];
        let mut n = 0u64;
        loop {
            let k = read_fill(&mut *r, &mut buf).unwrap();
            if k == 0 { break; }
            n += k as u64;
        }
        assert_eq!(n, data.len() as u64);
        let s = t.elapsed().as_secs_f64();
        eprintln!("xz decode: {:.1} MB/s", n as f64 / s / 1e6);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    /// Real image check: SDCU_XZ_IMG=<file.img.xz> (with the extracted <file.img> beside it)
    /// cargo test --release xz_real_image -- --ignored --nocapture
    #[test]
    #[ignore]
    fn xz_real_image() {
        let Ok(xz) = std::env::var("SDCU_XZ_IMG") else { return };
        let xz = PathBuf::from(xz);
        let raw = xz.with_extension("");
        let want = std::fs::metadata(&raw).unwrap().len();
        assert_eq!(xz_uncompressed_size(&xz), Some(want), "index size");
        let (mut a, mut b) = (open_stream(&xz).unwrap(), open_stream(&raw).unwrap());
        let (mut ba, mut bb) = (vec![0u8; 4 << 20], vec![0u8; 4 << 20]);
        let t = std::time::Instant::now();
        let mut n = 0u64;
        loop {
            let ka = read_fill(&mut *a, &mut ba).unwrap();
            let kb = read_fill(&mut *b, &mut bb).unwrap();
            assert_eq!(ka, kb, "length differs near {n}");
            assert!(ba[..ka] == bb[..kb], "data differs in chunk at {n}");
            if ka == 0 { break; }
            n += ka as u64;
        }
        eprintln!("{}: {} bytes identical, {:.1} MB/s", xz.display(), n, n as f64 / t.elapsed().as_secs_f64() / 1e6);
    }
}
