//! MBR (incl. extended/logical) and GPT partition tables.

use crate::device::BlockDev;
use crate::util::{le16, le32, le64};
use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Scheme {
    None,
    Mbr,
    Gpt,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Part {
    pub num: u32,
    pub start: u64,
    pub size: u64,
    pub type_name: String,
    /// MBR type byte (0 for GPT)
    pub mbr_type: u8,
    pub gpt_type: String,
    pub name: String,
    /// Extended-partition container (holds logical partitions, no filesystem)
    pub container: bool,
}
impl Part {
    pub fn end(&self) -> u64 {
        self.start + self.size
    }
}

#[derive(Clone, Debug)]
pub struct Table {
    pub scheme: Scheme,
    pub parts: Vec<Part>,
    /// Byte offset just past the last thing that must be kept (last partition end).
    pub end: u64,
}

const SECTOR: u64 = 512;

fn mbr_type_name(t: u8) -> &'static str {
    match t {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x0B | 0x0C => "FAT32",
        0x07 => "NTFS/exFAT",
        0x05 | 0x0F | 0x85 => "Extended",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0x8E => "Linux LVM",
        0xEF => "EFI System",
        0xEE => "GPT protective",
        _ => "Other",
    }
}

fn guid_str(b: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        le32(b, 0),
        le16(b, 4),
        le16(b, 6),
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn gpt_type_name(g: &str) -> &'static str {
    match g {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI System",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Basic data",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => "Linux LVM",
        "B921B045-1DF0-41C3-AF44-4C6F280D3FAE" => "Linux root (ARM64)",
        _ => "Other",
    }
}

pub fn parse(dev: &mut dyn BlockDev) -> Result<Table> {
    let size = dev.size();
    let mut mbr = [0u8; 512];
    dev.read_at(0, &mut mbr)?;
    let none = Table { scheme: Scheme::None, parts: vec![], end: size };
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok(none);
    }
    let entries: Vec<(u8, u64, u64)> = (0..4)
        .map(|i| {
            let e = &mbr[446 + i * 16..462 + i * 16];
            (e[4], le32(e, 8) as u64, le32(e, 12) as u64)
        })
        .collect();
    // A bare FAT/exFAT boot sector (no partition table, "superfloppy")
    let looks_vbr = &mbr[3..11] == b"EXFAT   " || &mbr[82..87] == b"FAT32" || &mbr[54..59] == b"FAT16" || &mbr[54..59] == b"FAT12";
    if entries.iter().any(|e| e.0 == 0xEE) {
        if let Some(t) = parse_gpt(dev, size)? {
            return Ok(t);
        }
    }
    let valid = entries.iter().all(|&(t, s, n)| t == 0 || (n > 0 && (s + n) * SECTOR <= size + SECTOR * 2048));
    if !valid || entries.iter().all(|e| e.0 == 0) {
        if looks_vbr {
            let p = Part { num: 1, start: 0, size, type_name: "Whole disk".into(), mbr_type: 0, gpt_type: String::new(), name: String::new(), container: false };
            return Ok(Table { scheme: Scheme::None, parts: vec![p], end: size });
        }
        return Ok(none);
    }
    let mut parts = Vec::new();
    for (i, &(t, s, n)) in entries.iter().enumerate() {
        if t == 0 || n == 0 {
            continue;
        }
        let container = matches!(t, 0x05 | 0x0F | 0x85);
        parts.push(Part {
            num: i as u32 + 1,
            start: s * SECTOR,
            size: n * SECTOR,
            type_name: mbr_type_name(t).into(),
            mbr_type: t,
            gpt_type: String::new(),
            name: String::new(),
            container,
        });
        if container {
            let mut next = 5;
            let mut ebr = s;
            for _ in 0..128 {
                let mut b = [0u8; 512];
                if ebr * SECTOR + 512 > size {
                    break;
                }
                dev.read_at(ebr * SECTOR, &mut b)?;
                if b[510] != 0x55 || b[511] != 0xAA {
                    break;
                }
                let (lt, ls, ln) = (b[446 + 4], le32(&b, 446 + 8) as u64, le32(&b, 446 + 12) as u64);
                if lt != 0 && ln > 0 {
                    parts.push(Part {
                        num: next,
                        start: (ebr + ls) * SECTOR,
                        size: ln * SECTOR,
                        type_name: mbr_type_name(lt).into(),
                        mbr_type: lt,
                        gpt_type: String::new(),
                        name: String::new(),
                        container: false,
                    });
                    next += 1;
                }
                let (nt, ns) = (b[462 + 4], le32(&b, 462 + 8) as u64);
                if !matches!(nt, 0x05 | 0x0F | 0x85) || ns == 0 {
                    break;
                }
                ebr = s + ns;
            }
        }
    }
    let end = parts.iter().map(|p| p.end()).max().unwrap_or(size).min(size);
    Ok(Table { scheme: Scheme::Mbr, parts, end })
}

fn parse_gpt(dev: &mut dyn BlockDev, size: u64) -> Result<Option<Table>> {
    let mut h = [0u8; 512];
    dev.read_at(SECTOR, &mut h)?;
    if &h[0..8] != b"EFI PART" {
        return Ok(None);
    }
    let ent_lba = le64(&h, 72);
    let num = le32(&h, 80).min(1024) as u64;
    let esz = le32(&h, 84) as u64;
    if esz < 128 || esz > 4096 {
        return Ok(None);
    }
    let mut ents = vec![0u8; (num * esz) as usize];
    dev.read_at(ent_lba * SECTOR, &mut ents)?;
    let mut parts = Vec::new();
    for i in 0..num as usize {
        let e = &ents[i * esz as usize..(i + 1) * esz as usize];
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = le64(e, 32);
        let last = le64(e, 40);
        let g = guid_str(&e[0..16]);
        let name: Vec<u16> = (0..36).map(|k| le16(e, 56 + k * 2)).take_while(|&c| c != 0).collect();
        parts.push(Part {
            num: i as u32 + 1,
            start: first * SECTOR,
            size: (last + 1 - first) * SECTOR,
            type_name: gpt_type_name(&g).into(),
            mbr_type: 0,
            gpt_type: g,
            name: String::from_utf16_lossy(&name),
            container: false,
        });
    }
    let ent_end = (ent_lba * SECTOR + num * esz).next_multiple_of(SECTOR);
    let end = parts.iter().map(|p| p.end()).max().unwrap_or(0).max(ent_end).min(size);
    Ok(Some(Table { scheme: Scheme::Gpt, parts, end }))
}

// ---------------------------------------------------------------- GPT repair

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// After restoring a GPT image onto a disk of a different size, rebuild the primary
/// header and write the backup header + entries at the true end of the disk.
/// Returns the (offset, data) writes to perform; all writes are whole sectors.
pub fn gpt_relocate_backup(lba1: &[u8], entries: &[u8], disk_size: u64) -> Option<Vec<(u64, Vec<u8>)>> {
    if &lba1[0..8] != b"EFI PART" {
        return None;
    }
    let hsz = (le32(lba1, 12) as usize).clamp(92, 512);
    let num = le32(lba1, 80) as u64;
    let esz = le32(lba1, 84) as u64;
    let ent_sectors = (num * esz).div_ceil(SECTOR);
    let last = disk_size / SECTOR - 1;
    let ent = &entries[..(num * esz) as usize];
    let mut prim = lba1[..512].to_vec();
    prim[32..40].copy_from_slice(&last.to_le_bytes());
    prim[48..56].copy_from_slice(&(last - ent_sectors - 1).to_le_bytes());
    prim[88..92].copy_from_slice(&crc32(ent).to_le_bytes());
    let fix_crc = |h: &mut Vec<u8>| {
        h[16..20].fill(0);
        let c = crc32(&h[..hsz]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
    };
    let mut back = prim.clone();
    back[24..32].copy_from_slice(&last.to_le_bytes());
    back[32..40].copy_from_slice(&1u64.to_le_bytes());
    back[72..80].copy_from_slice(&(last - ent_sectors).to_le_bytes());
    fix_crc(&mut prim);
    fix_crc(&mut back);
    let mut ent_padded = ent.to_vec();
    ent_padded.resize((ent_sectors * SECTOR) as usize, 0);
    Some(vec![
        ((last - ent_sectors) * SECTOR, ent_padded),
        (last * SECTOR, back),
        (SECTOR, prim),
    ])
}

/// Update an MBR partition entry's sector count (used when expanding a partition).
#[allow(dead_code)] // for v0.4 expand
pub fn mbr_set_size(mbr: &mut [u8], index: usize, sectors: u32) {
    let o = 446 + index * 16 + 12;
    mbr[o..o + 4].copy_from_slice(&sectors.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crc_known() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
