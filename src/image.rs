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

/// Uncompressed byte stream of an image file.
pub fn open_stream(path: &Path) -> Result<Box<dyn Read + Send>> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    if is_gzip(path) {
        Ok(Box::new(flate2::read::MultiGzDecoder::new(BufReader::with_capacity(1 << 20, f))))
    } else {
        let mut magic = [0u8; 6];
        let _ = File::open(path)?.read(&mut magic);
        if magic == [0xFD, b'7', b'z', b'X', b'Z', 0] {
            anyhow::bail!("xz images are not supported yet — please extract to .img first");
        }
        Ok(Box::new(BufReader::with_capacity(1 << 20, f)))
    }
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
