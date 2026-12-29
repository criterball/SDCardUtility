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
- macOS release: `./macos/build-mac.sh` → universal `.dmg` (ad-hoc signed). Raw access via `/usr/libexec/authopen` (fd passed over a socket), read handle cached per card for the session. Hardware test on a Mac still to do.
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
  visuals.rs     drawn card, layout bar, picture of the running job, speed curve
  theme.rs       nine themes (contrast-tested), fonts, text size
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
- **v0.4 Resize**: `.img.xz` input (done Nov 14); expand on restore / grow (done Nov 14, `ext4grow.rs`, hardware-tested 16 -> 64 GB); offline journal replay before growing (done Nov 14, `jbd2.rs`, hardware-tested); ext4 shrink for smaller cards (Nov 15: `overlay.rs` copy-on-write view + `ext4shrink.rs`, wired into backup as an option: GUI checkbox, CLI `--shrink`, sidecar `shrunk` flag; dx-root checksum bug fixed (stale leaf tail in htree root); PiHole 15.39 -> 3.90 GB image, e2fsck matches the pre-shrink baseline; hardware-tested Nov 15 on the 64 GB card: backup --shrink 63.86 GB -> 3.90 GB image (100 s), restore without expand, analyze --check clean, expand back to 63.86 GB, check clean; Pi boot test PASSED Nov 15: Pi OS Lite trixie, first boot, then shrink backup 63.32 -> 3.22 GB rootfs (3.77 GB image, 1.22 GB gz), restored at minimum size, booted fine; GUI checkbox now on by default); Pi boot after shrink and after restore OK (user, 2026-12-29).
- **v0.5.0** (done, Dec 29): pictures (`visuals.rs`), 3 more themes, Linux .deb + AppImage (`linux/make_linux.sh`). Test builds take `--demo backup|verify|restore|scan|idle|toolarge` for sample data.

## Testing
- Unit tests use synthetic disk images made in `temp` (no hardware needed).
- Hardware tests need a **spare card the user names as safe to overwrite**. Writes only ever go to that card.

## v0.4 research notes (2026-11-14)
- Raspberry Pi OS trixie rootfs: 4 KiB blocks, 32768 blocks/group, 8144 inodes/group, 256-byte inodes,
  features has_journal, ext_attr, resize_inode (150 reserved GDT blocks), dir_index, orphan_file, filetype,
  extent, flex_bg (16 groups/flex), metadata_csum + metadata_csum_seed, sparse_super, large_file, dir_nlink,
  extra_isize. NOT 64bit: 32-byte group descriptors (128 per block).
- Grow 16 GB -> 64 GB: about 115 -> 476 groups, GDT 1 -> 4 blocks, taken from the reserved GDT blocks
  (resize inode 7 bookkeeping must shrink accordingly). Backup superblock/GDT in sparse_super groups
  (0, 1, powers of 3, 5, 7).
- References: go-filesystems/ext4 (BSD-3, may port with notice): Grow() adds groups with in-group
  metadata, fixes the partial last group, extends the resize inode, refreshes backups. Does NOT handle
  the GDT outgrowing its blocks. e2fsprogs resize2fs + kernel fs/ext4/resize.c (GPL): reference only.
- Checksums needed: crc32c superblock, group descriptor (crc32c, low 16 bits), block/inode bitmap
  checksums in the descriptors, seed = s_checksum_seed (metadata_csum_seed).
- Validation: Cygwin e2fsprogs 1.44.5 (predates orphan_file, so may complain about it), our own checks,
  and finally booting the card in a Raspberry Pi.
