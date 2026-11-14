//! Filesystem probing for one partition.

pub mod exfat;
pub mod ext4csum;
pub mod ext4grow;
pub mod ext4shrink;
pub mod ext4;
pub mod fat;
pub mod jbd2;

use crate::device::BlockDev;
use crate::partition::Part;
use crate::util::Ranges;

#[derive(Clone, Debug, Default)]
pub struct OsRelease {
    pub id: String,
    pub pretty: String,
    pub version_id: String,
    pub codename: String,
}

#[derive(Clone, Debug, Default)]
pub struct FsInfo {
    pub kind: String,  // "FAT32", "ext4", "swap", "exFAT", "NTFS", "unknown"
    pub label: String,
    /// Absolute byte ranges holding data. None = unknown, copy the whole partition.
    pub used: Option<Ranges>,
    pub note: String,
    pub os: Option<OsRelease>,
    pub rpi_boot: bool,
    pub rpi_issue: Option<String>,
}

fn parse_os_release(txt: &str) -> OsRelease {
    let mut o = OsRelease::default();
    for l in txt.lines() {
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim().trim_matches('"').to_string();
        match k.trim() {
            "ID" => o.id = v,
            "PRETTY_NAME" => o.pretty = v,
            "VERSION_ID" => o.version_id = v,
            "VERSION_CODENAME" => o.codename = v,
            _ => {}
        }
    }
    o
}

pub fn probe(dev: &mut dyn BlockDev, p: &Part) -> FsInfo {
    let mut info = FsInfo { kind: "unknown".into(), ..Default::default() };
    let mut head = vec![0u8; 4096];
    if p.size < 4096 || dev.read_at(p.start, &mut head).is_err() {
        return info;
    }
    if &head[4086..4096] == b"SWAPSPACE2" {
        info.kind = "swap".into();
        let mut r = Ranges::default();
        r.push(p.start, p.start + 4096); // only the swap header matters
        info.used = Some(r);
        return info;
    }
    if &head[3..11] == b"EXFAT   " {
        info.kind = "exFAT".into();
        match exfat::open(dev, p.start, p.size) {
            Ok(Some(e)) => {
                info.label = e.label;
                info.used = Some(e.used);
            }
            Ok(None) => {}
            Err(e) => info.note = format!("{e}; copied in full"),
        }
        return info;
    }
    if &head[3..11] == b"NTFS    " {
        info.kind = "NTFS".into();
        info.note = "NTFS: copied in full".into();
        return info;
    }
    match ext4::Ext4::open(dev, p.start, p.size) {
        Ok(Some(fs)) => {
            info.kind = fs.version.into();
            info.label = fs.label.clone();
            match fs.bitmaps_trusted() {
                Ok(()) => match fs.used_ranges(dev) {
                    Ok(r) => info.used = Some(r),
                    Err(e) => info.note = format!("could not read block bitmaps ({e}); copied in full"),
                },
                Err(why) => info.note = format!("{why}; copied in full"),
            }
            if let Ok(Some(b)) = fs.read_path(dev, "/etc/os-release", 64 << 10) {
                info.os = Some(parse_os_release(&String::from_utf8_lossy(&b)));
            }
            if let Ok(Some(b)) = fs.read_path(dev, "/etc/rpi-issue", 4096) {
                info.rpi_issue = String::from_utf8_lossy(&b).lines().next().map(|s| s.trim().to_string());
            }
            return info;
        }
        Ok(None) => {}
        Err(e) => {
            info.kind = "ext (damaged?)".into();
            info.note = format!("{e}; copied in full");
            return info;
        }
    }
    if let Ok(Some(fat)) = fat::Fat::open(dev, p.start, p.size) {
        info.kind = format!("FAT{}", fat.bits());
        info.label = fat.label.clone();
        info.used = Some(fat.used_ranges());
        if let Ok(root) = fat.root_dir(dev) {
            let has = |n: &str| root.iter().any(|e| e.name == n);
            info.rpi_boot = (has("config.txt") && has("cmdline.txt"))
                || root.iter().any(|e| e.name.starts_with("bcm27") && e.name.ends_with(".dtb"));
            if let Some(e) = root.iter().find(|e| e.name == "issue.txt") {
                if let Ok(d) = fat.read_file(dev, e, 4096) {
                    info.rpi_issue = String::from_utf8_lossy(&d).lines().next().map(|s| s.trim().to_string());
                }
            }
        }
    }
    info
}
