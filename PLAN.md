# SD Card Utility (Windows) — Plan

Created 2026-11-13. A portable Win32 GUI app that backs up and restores SD / microSD card images.

## Decisions (agreed with the user)
| Topic | Decision |
|---|---|
| Image format | `.img.gz` (gzip). Raspberry Pi Imager and Etcher can flash it; the app restores `.img.gz`, `.img.xz` and plain `.img` |
| Smaller target cards | Yes: shrink the Linux (ext4) filesystem to its minimum, PiShrink-style |
| Larger target cards | Ask each time: a checkbox to grow the last partition and its filesystem to fill the card |
| Interface | Win32 GUI window |

## Tech (as built)
The original C++/MinGW plan was replaced by **Rust** so one code base runs on Windows, Linux and macOS.
- Rust + egui/eframe GUI, `rfd` file dialogs, `flate2` (zlib-rs) gzip, `lzma-rs` xz (restore only), `sha2`, `serde_json` sidecars.
- Windows: manifest embedded by `build.rs` sets `requireAdministrator`. `--features dev-unelevated` skips it for tests.
- Portable toolchain: `. .\env.ps1` (Rust under `%TOOLS_ROOT%\tools`). Tests: `cargo test --release --features dev-unelevated`.
- CI: `ci/github-build.yml` builds and tests Windows (MSVC), Linux and macOS (arm64).
- Resize (v0.4) will use our own ext4 code, working only on the backup image or the restored target, never on the source card.

## Architecture
```
src/
  main.rs        entry: GUI, or `--cli <command>`
  gui.rs         Backup / Restore / Diagnostics tabs, confirm dialogs, maps
  cli.rs         list | analyze | backup | restore | scan | fakecheck | captest | bench
  job.rs         Progress + worker threads; backup, restore, surface scan
  analyze.rs     partition + filesystem analysis, used-data map, OS naming
  partition.rs   MBR (incl. logical) and GPT parse/rewrite
  fs/ext4.rs     read-only ext4: superblock, group bitmaps, journal state, os-release
  fs/fat.rs      FAT12/16/32 used-cluster map, label
  image.rs       gzip/xz streaming, sidecar, hashing
  rescue.rs      error-tolerant reader for failing cards (backup Rescue mode)
  fatcheck.rs    FAT12/16/32 consistency check + safe metadata repairs
  carve.rs       photo/video recovery by content (structure-walking length detection)
  rescuemap.rs   two-pass ddrescue-style rescue image + resumable map file
  findpart.rs    scan for FAT/exFAT/ext/swap headers missing from the table; MBR rebuild
  sdformat.rs    SD-spec format plans (FAT32/exFAT layouts), written by job::format_card
  device.rs      RawDisk / FileDev block I/O (aligned, unbuffered)
  disk/          per-OS enumeration, lock/dismount, open_write / open_write_in_place
  fakecheck.rs   quick non-destructive fake-capacity check; shared pattern + SectorIo trait
  capacity.rs    full destructive capacity test (H2testw/f3 style)
  bench.rs       non-destructive speed benchmark + speed/app class rating
  util.rs        aligned buffers, ranges, formatting
```

## Backup flow
1. Pick a card. Only removable/USB/SD bus types are listed; the system disk is always excluded.
2. Parse the partition table and identify each filesystem (FAT, ext4, other).
3. Detect the name: read `/etc/os-release` from ext4 (e.g. `RaspberryPiOS_bookworm`), then fall back to volume labels, then to the card model. The default filename is `<name>_<YYYY-MM-DD>.img.gz`; the user can edit the name and folder.
4. Read the used blocks only. Free blocks are written as zeros, which gzip compresses to almost nothing. Unknown filesystems are copied in full, and nothing is copied past the last partition.
5. If shrink is enabled for ext4: build a temporary sparse image in `temp`, run e2fsck plus a minimal resize on it, shrink the partition entry, cut the file to the new end, then gzip it.
6. Write a `.sha256` file and a small `.json` sidecar (original card size, partitions, minimum restore size).

## Restore flow
1. Pick the image and target card, then show the image's minimum size against the card size. Refuse if it doesn't fit.
2. Confirmation that names the exact card (model and size).
3. Lock and dismount the target's volumes, stream-decompress, write, then read back to verify.
4. If the **Expand** checkbox is ticked and there is spare space: grow the last partition, then the ext4 filesystem.

## Milestones
- **v0.1** (done): list cards, backup to `.img.gz` (used blocks only, auto-naming), restore + verify, GPT backup header fix-up.
- **v0.2 Diagnostics** (done): card info, surface scan, quick fake check, full capacity test, speed benchmark.
- **v0.3 Recovery** (done; GUI: Recovery tab): rescue imaging (done Nov 14: backup Rescue mode `rescue.rs`; two-pass resumable Rescue image with ddrescue map `rescuemap.rs`), lost-partition recovery (finder + MBR rebuild with undo file done Nov 14, `findpart.rs`), FAT check + safe repairs incl. lost chains -> FOUND.nnn\FILEnnnn.CHK (done Nov 14, `fatcheck.rs`; exFAT check `exfatcheck.rs`), file carving (done Nov 14, `carve.rs`: JPEG/PNG/MP4/MOV), SD-spec formatting (done Nov 14, `sdformat.rs`: FAT32 ≤32 GB / exFAT above, BU-aligned, quick or full erase).
- **v0.4 Resize**: ext4 shrink for smaller cards, expand on restore, `.img.xz` input (done early, Nov 14).

## Testing
- Unit tests use synthetic disk images made in `temp` (no hardware needed).
- Hardware tests need a **spare card the user names as safe to overwrite**. Writes only ever go to that card.
