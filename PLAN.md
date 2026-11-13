# SD Card Utility (Windows) — Plan

Created 2026-11-13. A portable Win32 GUI app that backs up and restores SD / microSD card images.

## Decisions (agreed with the user)
| Topic | Decision |
|---|---|
| Image format | `.img.gz` (gzip). Raspberry Pi Imager and Etcher can flash it; the app restores `.img.gz` and plain `.img` |
| Smaller target cards | Yes: shrink the Linux (ext4) filesystem to its minimum, PiShrink-style |
| Larger target cards | Ask each time: a checkbox to grow the last partition and its filesystem to fill the card |
| Interface | Win32 GUI window |

## Tech
- C/C++17, built with the portable MinGW (`tools\mingw64`, GCC 16.2), statically linked into one `.exe`.
- zlib, vendored as source, for gzip.
- Manifest set to `requireAdministrator`, needed for raw access to `\\.\PhysicalDriveN`.
- ext4 shrink/grow: first try compiling e2fsprogs (`e2fsck`, `resize2fs`) with MinGW. They are proven correct, so the app can't corrupt a filesystem through its own resize bugs. If that fails, fall back to our own resize code. Either way, resizing **only ever touches the backup image or the restored target, never the source card**.

## Architecture
```
src/
  main.cpp          GUI (backup/restore tabs, progress, log)
  disk.cpp/.h       enumerate removable disks (SetupDi/IOCTL), lock/dismount volumes, raw read/write
  partition.cpp/.h  MBR + GPT parse/rewrite
  ext4.cpp/.h       read-only ext4: superblock, block-group bitmaps, read /etc/os-release
  fat.cpp/.h        FAT32 used-cluster map + volume label
  imagefmt.cpp/.h   gzip reader/writer (zlib) with streaming
  shrink.cpp/.h     resize pipeline (e2fsprogs or our own)
  jobs.cpp/.h       backup/restore worker thread, progress, cancel, SHA-256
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
1. Skeleton GUI, list cards, full raw backup to `.img.gz`.
2. Restore and verify.
3. FAT/ext4 readers: auto-naming and used-blocks-only backup.
4. Shrink (backup) and expand (restore).
5. Polish: speed and time remaining, logs, error handling, edge cases (GPT, NOOBS/multi-partition, exFAT camera cards).

## Testing
- Unit tests use synthetic disk images made in `temp` (no hardware needed).
- Hardware tests need a **spare card the user names as safe to overwrite**. Writes only ever go to that card.
