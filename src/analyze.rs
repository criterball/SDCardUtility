//! Whole-card analysis: partitions, filesystems, data map and a suggested image name.

use crate::device::BlockDev;
use crate::fs::{self, FsInfo};
use crate::partition::{self, Part, Table};
use crate::util::{sanitize_name, Ranges};
use anyhow::Result;

#[derive(Clone, Debug)]
pub struct Analysis {
    pub disk_size: u64,
    pub table: Table,
    /// One entry per partition in `table.parts` (containers get a default entry).
    pub fs: Vec<FsInfo>,
    /// Bytes [0, image_end) are imaged; nothing past the last partition is kept.
    pub image_end: u64,
    /// Ranges that must be read when skipping free space. Everything else is written as zeros.
    pub used: Ranges,
    pub os_name: Option<String>,
    pub is_rpi: bool,
    pub suggested_name: String,
    pub notes: Vec<String>,
}

impl Analysis {
    pub fn used_bytes(&self) -> u64 {
        self.used.total()
    }
}

pub fn analyze(dev: &mut dyn BlockDev, fallback_name: &str) -> Result<Analysis> {
    let table = partition::parse(dev)?;
    let disk_size = dev.size();
    let image_end = table.end.min(disk_size).next_multiple_of(512).min(disk_size);
    let mut fs_list = Vec::new();
    let mut notes = Vec::new();
    for p in &table.parts {
        if p.container {
            fs_list.push(FsInfo { kind: "container".into(), ..Default::default() });
            continue;
        }
        let info = fs::probe(dev, p);
        if !info.note.is_empty() {
            notes.push(format!("Partition {}: {}", p.num, info.note));
        }
        fs_list.push(info);
    }

    // Data map: gaps between partitions (bootloaders, EBRs, GPT) are kept in full;
    // inside known filesystems only allocated ranges are kept.
    let mut used = Ranges::default();
    let mut real: Vec<&Part> = table.parts.iter().filter(|p| !p.container).collect();
    real.sort_by_key(|p| p.start);
    let mut cur = 0u64;
    for p in &real {
        if p.start > cur {
            used.push(cur, p.start.min(image_end));
        }
        cur = cur.max(p.end());
    }
    if cur < image_end {
        used.push(cur, image_end);
    }
    for (p, f) in table.parts.iter().zip(&fs_list) {
        if p.container {
            continue;
        }
        match &f.used {
            Some(r) => used.0.extend(r.0.iter().copied()),
            None => used.push(p.start, p.end()),
        }
    }
    if table.parts.is_empty() {
        used.push(0, image_end);
        notes.push("No partition table found: the whole card will be copied.".into());
    }
    // Merge nearby ranges to keep reads large, align to 4 KiB.
    for r in used.0.iter_mut() {
        r.0 = r.0 / 4096 * 4096;
        r.1 = r.1.next_multiple_of(4096).min(image_end);
    }
    used.normalize(256 * 1024);
    used.clip(image_end);

    // ---- naming
    let os = fs_list.iter().find_map(|f| f.os.clone());
    let is_rpi = fs_list.iter().any(|f| f.rpi_boot) || fs_list.iter().any(|f| f.rpi_issue.is_some());
    let os_name = os.as_ref().map(|o| {
        if is_rpi && (o.id == "debian" || o.id == "raspbian") {
            let c = if o.codename.is_empty() { o.version_id.clone() } else { o.codename.clone() };
            format!("RaspberryPiOS_{c}")
        } else if !o.pretty.is_empty() {
            o.pretty.clone()
        } else {
            format!("{} {}", o.id, o.version_id)
        }
    });
    let date = chrono::Local::now().format("%Y-%m-%d");
    let base = match (&os_name, is_rpi) {
        (Some(n), _) => sanitize_name(n),
        (None, true) => "RaspberryPi".into(),
        (None, false) => {
            let lbl = fs_list.iter().map(|f| f.label.trim()).find(|l| !l.is_empty()).unwrap_or("");
            if lbl.is_empty() { sanitize_name(fallback_name) } else { sanitize_name(lbl) }
        }
    };
    let base = if base.is_empty() { "SDCard".to_string() } else { base };
    Ok(Analysis {
        disk_size,
        table,
        fs: fs_list,
        image_end,
        used,
        os_name,
        is_rpi,
        suggested_name: format!("{base}_{date}"),
        notes,
    })
}
