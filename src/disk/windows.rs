//! Windows: \\.\PhysicalDriveN via storage IOCTLs.

use super::DiskInfo;
use crate::device::RawDisk;
use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::Storage::FileSystem::{
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumePathNameW, GetVolumePathNamesForVolumeNameW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
const IOCTL_DISK_DELETE_DRIVE_LAYOUT: u32 = 0x0007_C100;

const SHARE_RW: u32 = 0x1 | 0x2;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

const BUS_USB: u32 = 7;
const BUS_SD: u32 = 12;
const BUS_MMC: u32 = 13;
const MAX_CARD: u64 = 2_200_000_000_000; // SDXC upper limit is 2 TB

fn ioctl(f: &File, code: u32, input: &[u8], out: &mut [u8]) -> std::io::Result<usize> {
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            code,
            if input.is_empty() { std::ptr::null() } else { input.as_ptr() as *const c_void },
            input.len() as u32,
            if out.is_empty() { std::ptr::null_mut() } else { out.as_mut_ptr() as *mut c_void },
            out.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(ret as usize) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn from_wide(b: &[u16]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n])
}

fn open_query(path: &str) -> std::io::Result<File> {
    OpenOptions::new().access_mode(0).share_mode(SHARE_RW).open(path)
}

fn cstr_at(buf: &[u8], off: u32) -> String {
    let off = off as usize;
    if off == 0 || off >= buf.len() {
        return String::new();
    }
    let end = buf[off..].iter().position(|&c| c == 0).map(|p| off + p).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[off..end]).trim().to_string()
}

/// Physical disk numbers backing a volume (\\.\C: or \\?\Volume{..}).
fn volume_disks(vol: &str) -> Vec<u32> {
    let Ok(f) = open_query(vol) else { return vec![] };
    let mut out = vec![0u8; 8 + 24 * 16];
    let Ok(_) = ioctl(&f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut out) else { return vec![] };
    let n = u32::from_le_bytes(out[0..4].try_into().unwrap()).min(16) as usize;
    (0..n).map(|i| u32::from_le_bytes(out[8 + i * 24..12 + i * 24].try_into().unwrap())).collect()
}

struct Volume {
    path: String,         // \\?\Volume{guid} (no trailing slash)
    letters: Vec<String>, // "F:"
    disks: Vec<u32>,
}

fn all_volumes() -> Vec<Volume> {
    let mut v = Vec::new();
    let mut name = [0u16; 512];
    let h = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if h as isize == -1 {
        return v;
    }
    loop {
        let full = from_wide(&name);
        let path = full.trim_end_matches('\\').to_string();
        let mut paths = [0u16; 1024];
        let mut ret = 0u32;
        let mut letters = Vec::new();
        let w = wide(&full);
        if unsafe { GetVolumePathNamesForVolumeNameW(w.as_ptr(), paths.as_mut_ptr(), paths.len() as u32, &mut ret) } != 0 {
            for p in paths[..ret as usize].split(|&c| c == 0) {
                let s = String::from_utf16_lossy(p);
                if !s.is_empty() {
                    letters.push(s.trim_end_matches('\\').to_string());
                }
            }
        }
        let disks = volume_disks(&path);
        v.push(Volume { path, letters, disks });
        if unsafe { FindNextVolumeW(h, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    unsafe { FindVolumeClose(h) };
    v
}

fn system_disks() -> Vec<u32> {
    let mut buf = [0u16; 260];
    let n = unsafe { windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW(buf.as_mut_ptr(), 260) };
    let windir = String::from_utf16_lossy(&buf[..n as usize]);
    let drive = windir.get(0..2).unwrap_or("C:");
    volume_disks(&format!("\\\\.\\{drive}"))
}

pub fn list_disks() -> Result<Vec<DiskInfo>> {
    let sys = system_disks();
    let vols = all_volumes();
    let mut out = Vec::new();
    for n in 0..64u32 {
        let path = format!("\\\\.\\PhysicalDrive{n}");
        let Ok(f) = open_query(&path) else { continue };
        // STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery }
        let q = [0u8; 12];
        let mut desc = vec![0u8; 1024];
        if ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut desc).is_err() {
            continue;
        }
        let removable = desc[10] != 0;
        let bus = u32::from_le_bytes(desc[28..32].try_into().unwrap());
        let vendor = cstr_at(&desc, u32::from_le_bytes(desc[12..16].try_into().unwrap()));
        let product = cstr_at(&desc, u32::from_le_bytes(desc[16..20].try_into().unwrap()));
        let mut geo = [0u8; 256];
        if ioctl(&f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo).is_err() {
            continue; // reader without media
        }
        let sector = u32::from_le_bytes(geo[20..24].try_into().unwrap());
        let size = u64::from_le_bytes(geo[24..32].try_into().unwrap());
        let card_bus = matches!(bus, BUS_USB | BUS_SD | BUS_MMC);
        if sys.contains(&n) || !(card_bus || removable) || size == 0 || size > MAX_CARD {
            continue;
        }
        let mut mounts: Vec<String> =
            vols.iter().filter(|v| v.disks.contains(&n)).flat_map(|v| v.letters.clone()).collect();
        mounts.sort();
        let model = format!("{vendor} {product}").trim().to_string();
        out.push(DiskInfo {
            path,
            id: format!("Disk {n}"),
            model: if model.is_empty() { "Unknown device".into() } else { model },
            size,
            sector,
            bus: match bus {
                BUS_USB => "USB".into(),
                BUS_SD => "SD".into(),
                BUS_MMC => "MMC".into(),
                b => format!("bus {b}"),
            },
            mounts,
        });
    }
    Ok(out)
}

fn disk_number(d: &DiskInfo) -> Result<u32> {
    d.path.trim_start_matches("\\\\.\\PhysicalDrive").parse().context("bad disk path")
}

pub fn open_read(d: &DiskInfo) -> Result<RawDisk> {
    let f = OpenOptions::new()
        .access_mode(GENERIC_READ)
        .share_mode(SHARE_RW)
        .open(&d.path)
        .with_context(|| format!("cannot open {} for reading (run as administrator)", d.id))?;
    Ok(RawDisk::new(f, d.size, d.sector))
}

/// Holds locked + dismounted volume handles until the write is finished.
pub struct Guard {
    _volumes: Vec<File>,
}

pub fn open_write(d: &DiskInfo, clear_layout: bool, log: &dyn Fn(String)) -> Result<(RawDisk, Guard)> {
    let n = disk_number(d)?;
    if system_disks().contains(&n) {
        bail!("refusing to write to the system disk");
    }
    let mut locked = Vec::new();
    for v in all_volumes().into_iter().filter(|v| v.disks.contains(&n)) {
        let name = if v.letters.is_empty() { v.path.clone() } else { v.letters.join(" ") };
        let f = OpenOptions::new()
            .access_mode(GENERIC_READ | GENERIC_WRITE)
            .share_mode(SHARE_RW)
            .open(&v.path)
            .with_context(|| format!("open volume {name}"))?;
        let mut ok = false;
        for _ in 0..20 {
            if ioctl(&f, FSCTL_LOCK_VOLUME, &[], &mut []).is_ok() {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        if !ok {
            bail!("volume {name} is in use — close any programs or Explorer windows using it");
        }
        ioctl(&f, FSCTL_DISMOUNT_VOLUME, &[], &mut []).with_context(|| format!("dismount {name}"))?;
        log(format!("Locked and dismounted volume {name}"));
        locked.push(f);
    }
    let f = OpenOptions::new()
        .access_mode(GENERIC_READ | GENERIC_WRITE)
        .share_mode(SHARE_RW)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
        .open(&d.path)
        .with_context(|| format!("cannot open {} for writing (run as administrator)", d.id))?;
    if clear_layout {
        // Remove the old partition table so Windows cannot remount anything mid-write.
        match ioctl(&f, IOCTL_DISK_DELETE_DRIVE_LAYOUT, &[], &mut []) {
            Ok(_) => log("Cleared old partition table".into()),
            Err(e) => log(format!("Note: could not clear partition table ({e}), continuing")),
        }
        let _ = ioctl(&f, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
    }
    Ok((RawDisk::new(f, d.size, d.sector), Guard { _volumes: locked }))
}

pub fn finish(disk: &RawDisk, g: Guard, log: &dyn Fn(String)) -> Result<()> {
    drop(g);
    match ioctl(&disk.f, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []) {
        Ok(_) => log("Windows re-read the new partition table".into()),
        Err(e) => log(format!("Note: partition rescan failed ({e}); re-insert the card")),
    }
    Ok(())
}

pub fn disk_of_path(path: &std::path::Path) -> Option<String> {
    let p = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = p.to_string_lossy().trim_start_matches("\\\\?\\").to_string();
    let w = wide(&s);
    let mut root = [0u16; 260];
    if unsafe { GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), 260) } == 0 {
        return None;
    }
    let root = from_wide(&root);
    let vol = root.trim_end_matches('\\');
    volume_disks(&format!("\\\\.\\{vol}")).first().map(|n| format!("Disk {n}"))
}

const IOCTL_DISK_IS_WRITABLE: u32 = 0x0007_0024;
const ERROR_WRITE_PROTECT: i32 = 19;

pub fn card_details(d: &DiskInfo) -> super::CardDetails {
    let mut c = super::CardDetails::default();
    let Ok(f) = OpenOptions::new().access_mode(GENERIC_READ).share_mode(SHARE_RW).open(&d.path) else { return c };
    c.read_only = match ioctl(&f, IOCTL_DISK_IS_WRITABLE, &[], &mut []) {
        Ok(_) => Some(false),
        Err(e) if e.raw_os_error() == Some(ERROR_WRITE_PROTECT) => Some(true),
        Err(_) => None,
    };
    let q = [0u8; 12];
    let mut desc = vec![0u8; 1024];
    if ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut desc).is_ok() {
        let rev = cstr_at(&desc, u32::from_le_bytes(desc[20..24].try_into().unwrap()));
        let serial = cstr_at(&desc, u32::from_le_bytes(desc[24..28].try_into().unwrap()));
        if !rev.is_empty() {
            c.fields.push(("Reader firmware".into(), rev));
        }
        if !serial.is_empty() {
            c.fields.push(("Reader serial".into(), serial));
        }
    }
    c.fields.push((
        "Card ID (CID)".into(),
        "not available through USB readers on Windows (Linux with a built-in SD slot can read it)".into(),
    ));
    c
}

pub fn is_elevated() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}
