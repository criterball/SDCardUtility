//! macOS: diskutil discovery, /dev/rdiskN raw access.
//!
//! The app runs as the normal user. Raw card access goes through Apple's
//! `/usr/libexec/authopen`, which shows the standard administrator password
//! prompt and hands back an open file descriptor (as Raspberry Pi Imager does).
//! A read handle is kept per card for the session, so browsing cards asks once;
//! every write asks again. Run as root (`sudo`), files are opened directly.

use super::DiskInfo;
use crate::device::RawDisk;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

const MAX_CARD: u64 = 2_200_000_000_000;

fn run(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

fn field<'a>(info: &'a str, key: &str) -> &'a str {
    info.lines()
        .find_map(|l| l.trim().strip_prefix(key).map(|r| r.trim_start_matches(':').trim()))
        .unwrap_or("")
}

/// Mount points of all slices of /dev/diskN, from `mount` output.
fn disk_mounts(id: &str) -> Vec<String> {
    let prefix = format!("/dev/{id}");
    run("mount", &[])
        .lines()
        .filter_map(|l| {
            let (dev, rest) = l.split_once(" on ")?;
            let is_ours = dev == prefix || dev.strip_prefix(&prefix).is_some_and(|s| s.starts_with('s'));
            if !is_ours {
                return None;
            }
            Some(rest.rsplit_once(" (").map(|(m, _)| m).unwrap_or(rest).to_string())
        })
        .collect()
}

pub fn list_disks() -> Result<Vec<DiskInfo>> {
    let mut out = Vec::new();
    for line in run("diskutil", &["list", "external", "physical"]).lines() {
        let Some(dev) = line.split_whitespace().next().filter(|d| d.starts_with("/dev/disk")) else { continue };
        let id = dev.trim_start_matches("/dev/").to_string();
        let info = run("diskutil", &["info", dev]);
        let size = field(&info, "Disk Size")
            .split('(')
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let mounts = disk_mounts(&id);
        if size == 0 || size > MAX_CARD || mounts.iter().any(|m| m == "/") {
            continue;
        }
        let sector = field(&info, "Device Block Size").split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(512);
        let proto = field(&info, "Protocol");
        out.push(DiskInfo {
            path: format!("/dev/r{id}"),
            id,
            model: field(&info, "Device / Media Name").to_string(),
            size,
            sector,
            bus: if proto.is_empty() { "External".into() } else { proto.to_string() },
            mounts,
        });
    }
    if let Ok(mut c) = read_cache().lock() {
        c.retain(|(p, size), _| out.iter().any(|d| &d.path == p && d.size == *size));
    }
    Ok(out)
}

const AUTHOPEN: &str = "/usr/libexec/authopen";

/// Read handles already granted this session, keyed by device path and size.
fn read_cache() -> &'static Mutex<HashMap<(String, u64), File>> {
    static C: OnceLock<Mutex<HashMap<(String, u64), File>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Ask authopen for `path` and receive the descriptor over a socket (SCM_RIGHTS).
fn authopen(path: &str, write: bool) -> Result<File> {
    let mut sv = [0 as libc::c_int; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        bail!("socketpair failed: {}", std::io::Error::last_os_error());
    }
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
    let flags = if write { libc::O_RDWR } else { libc::O_RDONLY };
    let child = Command::new(AUTHOPEN)
        .args(["-stdoutpipe", "-o", &flags.to_string(), path])
        .stdin(Stdio::null())
        .stdout(Stdio::from(theirs))
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start {AUTHOPEN}"))?;

    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    let n = loop {
        let n = unsafe { libc::recvmsg(std::os::fd::AsRawFd::as_raw_fd(&ours), &mut msg, 0) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break n;
    };
    let mut fd = -1;
    if n > 0 {
        let c = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        if !c.is_null() && unsafe { (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS } {
            fd = unsafe { std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const libc::c_int) };
        }
    }
    let out = child.wait_with_output().ok();
    if fd < 0 {
        let why = out.map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string()).unwrap_or_default();
        if why.is_empty() {
            bail!("access to {path} was not granted (the password prompt was cancelled)");
        }
        bail!("access to {path} was not granted: {why}");
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_device(path: &str, write: bool) -> Result<File> {
    if root() {
        return OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)
            .with_context(|| format!("cannot open {path}"));
    }
    authopen(path, write)
}

/// A cached handle is only reused while it still reads (the card may have been swapped).
fn still_works(f: &File, sector: u32) -> bool {
    let mut b = vec![0u8; sector.max(512) as usize];
    std::os::unix::fs::FileExt::read_at(f, &mut b, 0).is_ok()
}

pub fn open_read(d: &DiskInfo) -> Result<RawDisk> {
    let key = (d.path.clone(), d.size);
    let mut cache = read_cache().lock().unwrap();
    if let Some(f) = cache.get(&key) {
        if still_works(f, d.sector) {
            if let Ok(c) = f.try_clone() {
                return Ok(RawDisk::new(c, d.size, d.sector));
            }
        }
        cache.remove(&key);
    }
    let f = open_device(&d.path, false).with_context(|| format!("cannot open {} for reading", d.path))?;
    if let Ok(c) = f.try_clone() {
        cache.insert(key, c);
    }
    Ok(RawDisk::new(f, d.size, d.sector))
}

pub struct Guard;

pub fn open_write(d: &DiskInfo, _clear_layout: bool, log: &dyn Fn(String)) -> Result<(RawDisk, Guard)> {
    let st = Command::new("diskutil").args(["unmountDisk", &format!("/dev/{}", d.id)]).status();
    if !st.map(|s| s.success()).unwrap_or(false) {
        bail!("could not unmount /dev/{} — close programs using it", d.id);
    }
    log(format!("Unmounted all volumes on /dev/{}", d.id));
    let f = open_device(&d.path, true).with_context(|| format!("cannot open {} for writing", d.path))?;
    Ok((RawDisk::new(f, d.size, d.sector), Guard))
}

pub fn finish(_disk: &RawDisk, _g: Guard, log: &dyn Fn(String)) -> Result<()> {
    log("Done. macOS will mount the new volumes after the card is re-inserted.".into());
    Ok(())
}

pub fn disk_of_path(path: &std::path::Path) -> Option<String> {
    let out = run("df", &[path.to_str()?]);
    let dev = out.lines().nth(1)?.split_whitespace().next()?;
    let id = dev.trim_start_matches("/dev/");
    // disk4s1 -> disk4
    let num: String = id.strip_prefix("disk")?.chars().take_while(|c| c.is_ascii_digit()).collect();
    if num.is_empty() { None } else { Some(format!("disk{num}")) }
}

pub fn card_details(d: &DiskInfo) -> super::CardDetails {
    let info = run("diskutil", &["info", &format!("/dev/{}", d.id)]);
    let ro = field(&info, "Media Read-Only");
    let ro = if ro.is_empty() { field(&info, "Read-Only Media") } else { ro };
    let mut c = super::CardDetails {
        read_only: match ro {
            "Yes" => Some(true),
            "No" => Some(false),
            _ => None,
        },
        fields: vec![],
    };
    for k in ["Device Location", "Removable Media", "Solid State", "Media Type"] {
        let v = field(&info, k);
        if !v.is_empty() {
            c.fields.push((k.into(), v.into()));
        }
    }
    c
}

/// Root, or able to ask for access through authopen (always present on macOS).
pub fn is_elevated() -> bool {
    root() || std::path::Path::new(AUTHOPEN).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// The descriptor hand-over works (a readable file needs no password prompt).
    #[test]
    fn authopen_passes_descriptor() {
        let p = std::env::temp_dir().join(format!("sdcu_authopen_{}.bin", std::process::id()));
        std::fs::write(&p, b"hello card").unwrap();
        let mut f = authopen(p.to_str().unwrap(), false).unwrap();
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!(s, "hello card");
    }

    #[test]
    fn missing_device_is_an_error() {
        assert!(authopen("/dev/rdisk_does_not_exist", false).is_err());
    }
}
