//! Linux: /sys/block discovery, /dev/sdX or /dev/mmcblkN raw access.

use super::DiskInfo;
use crate::device::RawDisk;
use anyhow::{bail, Context, Result};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::process::Command;

const MAX_CARD: u64 = 2_200_000_000_000;
const BLKRRPART: libc::c_ulong = 0x125F;

fn read_trim(p: &str) -> String {
    fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// (device, mountpoint) pairs from /proc/mounts, with octal escapes decoded.
fn mounts() -> Vec<(String, String)> {
    let txt = fs::read_to_string("/proc/mounts").unwrap_or_default();
    txt.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let dev = it.next()?.to_string();
            let mp = it.next()?.replace("\\040", " ");
            Some((dev, mp))
        })
        .collect()
}

/// Kernel names of partitions belonging to disk `name` (e.g. sdb -> sdb1, sdb2).
fn partitions_of(name: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(format!("/sys/block/{name}"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with(name) && fs::metadata(format!("/sys/block/{name}/{n}/partition")).is_ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn disk_mounts(name: &str, all: &[(String, String)]) -> Vec<String> {
    let mut devs = vec![format!("/dev/{name}")];
    devs.extend(partitions_of(name).into_iter().map(|p| format!("/dev/{p}")));
    all.iter().filter(|(d, _)| devs.contains(d)).map(|(_, m)| m.clone()).collect()
}

pub fn list_disks() -> Result<Vec<DiskInfo>> {
    let all = mounts();
    let mut out = Vec::new();
    for e in fs::read_dir("/sys/block").context("read /sys/block")?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if ["loop", "ram", "zram", "dm-", "sr", "md", "nbd"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let base = format!("/sys/block/{name}");
        let link = fs::read_link(&base).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let removable = read_trim(&format!("{base}/removable")) == "1";
        let is_mmc = name.starts_with("mmcblk") && !name.contains("boot") && !name.contains("rpmb");
        let is_usb = link.contains("/usb");
        if !(removable || is_mmc || is_usb) {
            continue;
        }
        let size = read_trim(&format!("{base}/size")).parse::<u64>().unwrap_or(0) * 512;
        let m = disk_mounts(&name, &all);
        let is_system = m.iter().any(|p| p == "/" || p == "/boot" || p == "/boot/efi" || p == "/usr");
        if size == 0 || size > MAX_CARD || is_system {
            continue;
        }
        let model = if is_mmc {
            read_trim(&format!("{base}/device/name"))
        } else {
            format!("{} {}", read_trim(&format!("{base}/device/vendor")), read_trim(&format!("{base}/device/model")))
                .trim()
                .to_string()
        };
        let sector = read_trim(&format!("{base}/queue/logical_block_size")).parse().unwrap_or(512);
        out.push(DiskInfo {
            path: format!("/dev/{name}"),
            id: name.clone(),
            model: if model.is_empty() { "Unknown device".into() } else { model },
            size,
            sector,
            bus: if is_mmc { "SD".into() } else if is_usb { "USB".into() } else { "Removable".into() },
            mounts: m,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub fn open_read(d: &DiskInfo) -> Result<RawDisk> {
    let f = OpenOptions::new()
        .read(true)
        .open(&d.path)
        .with_context(|| format!("cannot open {} (run as root, e.g. with pkexec or sudo)", d.path))?;
    Ok(RawDisk::new(f, d.size, d.sector))
}

pub struct Guard;

pub fn open_write(d: &DiskInfo, _clear_layout: bool, log: &dyn Fn(String)) -> Result<(RawDisk, Guard)> {
    let all = mounts();
    let name = d.id.clone();
    let mut devs = vec![format!("/dev/{name}")];
    devs.extend(partitions_of(&name).into_iter().map(|p| format!("/dev/{p}")));
    for (dev, mp) in all.iter().filter(|(dv, _)| devs.contains(dv)) {
        if mp == "/" || mp == "/boot" {
            bail!("refusing to write to the system disk");
        }
        let st = Command::new("umount").arg(dev).status();
        match st {
            Ok(s) if s.success() => log(format!("Unmounted {dev} ({mp})")),
            _ => bail!("could not unmount {dev} ({mp}) — close programs using it"),
        }
    }
    // O_EXCL on a block device fails if anything still has it mounted.
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_EXCL | libc::O_SYNC)
        .open(&d.path)
        .with_context(|| format!("cannot open {} exclusively for writing", d.path))?;
    Ok((RawDisk::new(f, d.size, d.sector), Guard))
}

pub fn finish(disk: &RawDisk, _g: Guard, log: &dyn Fn(String)) -> Result<()> {
    let r = unsafe { libc::ioctl(disk.f.as_raw_fd(), BLKRRPART as _, 0) };
    if r == 0 {
        log("Kernel re-read the new partition table".into());
    } else {
        log("Note: partition rescan failed; re-insert the card".into());
    }
    Ok(())
}

pub fn disk_of_path(path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let dev = fs::metadata(path).ok()?.dev();
    let (maj, min) = (libc::major(dev), libc::minor(dev));
    let real = fs::canonicalize(format!("/sys/dev/block/{maj}:{min}")).ok()?;
    // A partition's parent directory is the whole disk.
    if real.join("partition").exists() {
        real.parent()?.file_name().map(|s| s.to_string_lossy().to_string())
    } else {
        real.file_name().map(|s| s.to_string_lossy().to_string())
    }
}

pub fn card_details(d: &DiskInfo) -> super::CardDetails {
    let base = format!("/sys/block/{}", d.id);
    let mut c = super::CardDetails {
        read_only: match read_trim(&format!("{base}/ro")).as_str() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        },
        fields: vec![],
    };
    // Native SD/MMC slots expose the card's own registers (USB readers hide them).
    for (k, label) in [
        ("name", "Card product name"),
        ("manfid", "Manufacturer ID"),
        ("oemid", "OEM / application ID"),
        ("serial", "Card serial"),
        ("date", "Manufacture date"),
        ("hwrev", "Hardware revision"),
        ("fwrev", "Firmware revision"),
        ("cid", "CID register"),
        ("csd", "CSD register"),
    ] {
        let v = read_trim(&format!("{base}/device/{k}"));
        if !v.is_empty() {
            c.fields.push((label.into(), v));
        }
    }
    if c.fields.is_empty() {
        let rev = read_trim(&format!("{base}/device/rev"));
        if !rev.is_empty() {
            c.fields.push(("Reader firmware".into(), rev));
        }
        c.fields.push(("Card ID (CID)".into(), "not available through this USB reader".into()));
    }
    c
}

pub fn is_elevated() -> bool {
    unsafe { libc::geteuid() == 0 }
}
