//! Block-device abstraction: raw disks (any OS) and plain image files.

use crate::util::AlignedBuf;
use anyhow::{bail, Context, Result};
use std::fs::File;

/// Random-access, read-only view of a disk or image. Any offset/length allowed.
pub trait BlockDev: Send {
    fn size(&self) -> u64;
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()>;
}

#[cfg(windows)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, off)
}
#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}
#[cfg(windows)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(f, buf, off)
}
#[cfg(unix)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(f, buf, off)
}

pub fn read_full(f: &File, mut buf: &mut [u8], mut off: u64) -> Result<()> {
    while !buf.is_empty() {
        let n = pread(f, buf, off).with_context(|| format!("read failed at offset {off}"))?;
        if n == 0 {
            bail!("unexpected end of device at offset {off}");
        }
        off += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

pub fn write_full(f: &File, mut buf: &[u8], mut off: u64) -> Result<()> {
    while !buf.is_empty() {
        let n = pwrite(f, buf, off).with_context(|| format!("write failed at offset {off}"))?;
        if n == 0 {
            bail!("device refused write at offset {off}");
        }
        off += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

/// A plain image file used as a device (analysis of .img files, tests).
pub struct FileDev {
    f: File,
    size: u64,
}
impl FileDev {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let size = f.metadata()?.len();
        Ok(Self { f, size })
    }
}
impl BlockDev for FileDev {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        if off + buf.len() as u64 > self.size {
            bail!("read beyond end of image");
        }
        read_full(&self.f, buf, off)
    }
}

/// A raw physical disk. All device I/O goes through a sector-aligned bounce buffer.
pub struct RawDisk {
    pub f: File,
    pub size: u64,
    pub sector: u64,
    bounce: AlignedBuf,
}

const BOUNCE: usize = 1 << 20;

impl RawDisk {
    pub fn new(f: File, size: u64, sector: u32) -> Self {
        let sector = if sector >= 512 && sector.is_power_of_two() { sector as u64 } else { 512 };
        Self { f, size, sector, bounce: AlignedBuf::new(BOUNCE) }
    }

    /// Read with offset and length that are sector multiples, buffer must be AlignedBuf memory.
    pub fn read_aligned(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        debug_assert!(off % self.sector == 0 && buf.len() as u64 % self.sector == 0);
        read_full(&self.f, buf, off)
    }

    /// Write sector-aligned data (buf should come from an AlignedBuf).
    pub fn write_aligned(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        if off % self.sector != 0 || buf.len() as u64 % self.sector != 0 {
            bail!("internal error: unaligned write {off}+{}", buf.len());
        }
        if off + buf.len() as u64 > self.size {
            bail!("write beyond end of card (offset {off})");
        }
        write_full(&self.f, buf, off)
    }

    pub fn flush(&mut self) -> Result<()> {
        self.f.sync_all().context("flush to card")?;
        Ok(())
    }

    /// Drop OS-cached pages so the next reads really come from the card.
    /// Windows opens disks unbuffered and macOS uses raw /dev/rdisk, so only Linux needs this.
    pub fn drop_cache(&mut self) {
        #[cfg(target_os = "linux")]
        unsafe {
            use std::os::unix::io::AsRawFd;
            let fd = self.f.as_raw_fd();
            libc::fsync(fd);
            libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
}

impl BlockDev for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        if off + buf.len() as u64 > self.size {
            bail!("read beyond end of card");
        }
        let s = self.sector;
        while !buf.is_empty() {
            let a_start = off / s * s;
            let skip = (off - a_start) as usize;
            let want = (skip + buf.len()).min(BOUNCE);
            let a_len = ((want as u64 + s - 1) / s * s).min(self.size - a_start) as usize;
            read_full(&self.f, &mut self.bounce[..a_len], a_start)?;
            let n = (a_len - skip).min(buf.len());
            buf[..n].copy_from_slice(&self.bounce[skip..skip + n]);
            buf = &mut buf[n..];
            off += n as u64;
        }
        Ok(())
    }
}
