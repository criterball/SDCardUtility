//! macOS: diskutil discovery, /dev/rdiskN raw access.

use super::DiskInfo;
use crate::device::RawDisk;
use anyhow::{bail, Context, Result};
use std::fs::OpenOptions;
use std::process::Command;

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
    Ok(out)
}

pub fn open_read(d: &DiskInfo) -> Result<RawDisk> {
    let f = OpenOptions::new()
        .read(true)
        .open(&d.path)
        .with_context(|| format!("cannot open {} (administrator rights needed)", d.path))?;
    Ok(RawDisk::new(f, d.size, d.sector))
}

pub struct Guard;

pub fn open_write(d: &DiskInfo, _clear_layout: bool, log: &dyn Fn(String)) -> Result<(RawDisk, Guard)> {
    let st = Command::new("diskutil").args(["unmountDisk", &format!("/dev/{}", d.id)]).status();
    if !st.map(|s| s.success()).unwrap_or(false) {
        bail!("could not unmount /dev/{} — close programs using it", d.id);
    }
    log(format!("Unmounted all volumes on /dev/{}", d.id));
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&d.path)
        .with_context(|| format!("cannot open {} for writing", d.path))?;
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

pub fn is_elevated() -> bool {
    unsafe { libc::geteuid() == 0 }
}
