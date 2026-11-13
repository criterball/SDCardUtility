//! OS-specific disk discovery, raw open, and unmount/lock handling.
//! Every platform module exposes the same functions; the rest of the app is OS-agnostic.

use crate::device::{BlockDev, RawDisk};
use anyhow::Result;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[derive(Clone, Debug, PartialEq)]
pub struct DiskInfo {
    /// Raw device path: \\.\PhysicalDrive4, /dev/sdb, /dev/rdisk4 ...
    pub path: String,
    /// Short human id: "Disk 4", "sdb", "disk4"
    pub id: String,
    pub model: String,
    pub size: u64,
    pub sector: u32,
    pub bus: String,
    /// Mounted volumes on this disk: "F:", "/media/pi/bootfs", ...
    pub mounts: Vec<String>,
}

impl DiskInfo {
    pub fn label(&self) -> String {
        let m = if self.mounts.is_empty() { String::new() } else { format!("[{}] ", self.mounts.join(" ")) };
        format!("{m}{} — {} ({}, {})", self.model, crate::util::human(self.size), self.bus, self.id)
    }
}

/// List removable SD/USB disks. System and fixed internal disks are never returned.
pub fn list_disks() -> Result<Vec<DiskInfo>> {
    platform::list_disks()
}

/// Open a disk read-only. The card is never modified through this handle.
pub fn open_read(d: &DiskInfo) -> Result<RawDisk> {
    platform::open_read(d)
}

/// Unmount/lock every volume on the disk and open it for writing a whole new image.
/// On Windows the old partition table is deleted first so nothing can remount mid-write.
pub fn open_write(d: &DiskInfo, log: &dyn Fn(String)) -> Result<WriteSession> {
    let (disk, guard) = platform::open_write(d, true, log)?;
    Ok(WriteSession { disk, _guard: Some(guard) })
}

/// Like `open_write`, but leaves the partition table alone: for tests that must put
/// every byte back exactly (the fake check).
pub fn open_write_in_place(d: &DiskInfo, log: &dyn Fn(String)) -> Result<WriteSession> {
    let (disk, guard) = platform::open_write(d, false, log)?;
    Ok(WriteSession { disk, _guard: Some(guard) })
}

/// Identifier (DiskInfo::id) of the physical disk that holds `path`, if any.
pub fn disk_of_path(path: &std::path::Path) -> Option<String> {
    platform::disk_of_path(path)
}

pub fn is_elevated() -> bool {
    platform::is_elevated()
}

/// Extra hardware facts for the Diagnostics tab.
#[derive(Clone, Debug, Default)]
pub struct CardDetails {
    /// Some(true) = card/reader reports write protection (lock switch or worn-out card).
    pub read_only: Option<bool>,
    /// Label/value pairs: firmware, serial, card ID registers (Linux native slots) ...
    pub fields: Vec<(String, String)>,
}

pub fn card_details(d: &DiskInfo) -> CardDetails {
    platform::card_details(d)
}

pub struct WriteSession {
    pub disk: RawDisk,
    _guard: Option<platform::Guard>,
}

impl WriteSession {
    /// Flush, ask the OS to re-read the partition table, release locks.
    pub fn finish(mut self, log: &dyn Fn(String)) -> Result<()> {
        self.disk.flush()?;
        if let Some(g) = self._guard.take() {
            platform::finish(&self.disk, g, log)?;
        }
        Ok(())
    }
}

impl BlockDev for WriteSession {
    fn size(&self) -> u64 {
        self.disk.size
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.disk.read_at(off, buf)
    }
}
