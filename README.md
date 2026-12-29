# SD Card Utility

Back up and restore SD / microSD cards. The app understands Raspberry Pi cards. One Rust code base (egui GUI) gives the same look and behaviour on Windows, Linux and macOS.

> ### ⚠️ WARNING: this program can wipe your data
> It writes straight to raw disks. Restore, Format, the full capacity test and the repair functions can **destroy everything on the drive you pick**. If you are not careful, that can be the wrong card, a USB drive with your only backup, or a disk your system needs. **There is no undo for an erased card.**
>
> - **Check the name, size and drive letter of the selected card, every time**, before you confirm.
> - Unplug other USB drives and cards first.
> - Keep a separate backup of anything you can't lose.
> - Don't pull the card or switch off the computer while it is writing.
>
> This is a **home-made** hobby project, written with the AI assistant **[Claude](https://claude.ai) (Anthropic)** as a contributor. It has been tested, but it comes with **no warranty of any kind** (see [LICENSE](LICENSE)). **You use it at your own risk: your system and your data are your own responsibility.**

**Completely open source** under the [GNU GPL v3 or later](LICENSE) (versions up to 0.4.1 were released under the MIT License). Use it, study it, fork it, improve it. This repository does not take issues or pull requests.

Downloads are on the [Releases](../../releases) page: a portable `.exe` for Windows, a `.deb` and an AppImage for Linux, and a universal `.dmg` for macOS (Apple Silicon and Intel, macOS 11 or newer).

## Screenshots
Shown with sample data.

| Backup (Dark) | Restore (Light) |
| --- | --- |
| ![Backup running, dark theme](docs/screenshot-backup.png) | ![Restore running, light theme](docs/screenshot-restore.png) |
| **Settings (Purple)** | |
| ![Settings tab](docs/screenshot-settings.png) | Nine high-contrast themes, monospace or any installed font, text size 11–30 pt. |

Backup analyses the card, detects the OS and shows how much data will really be copied. Restore takes `.img.gz`, `.img.xz` or `.img`; an `.img.xz` is unpacked while it is written.

## Features
- Lists only removable SD/USB card readers. System and internal disks are never shown.
- **Backup → `.img.gz`.** The source card is opened **read-only** and is never modified.
  - Reads MBR (including logical partitions) and GPT partition tables. Nothing past the last partition is imaged.
  - **Skip free space**: inside FAT12/16/32, exFAT and ext2/3/4, only allocated clusters and blocks are read; free space is stored as zeros, which compress to almost nothing. Swap keeps only its header. Unknown filesystems are copied in full.
  - Safety: if an ext4 journal needs recovery, or an exFAT volume is marked dirty (the card was pulled without a clean shutdown), that partition is copied in full.
  - Auto-naming from `/etc/os-release` and `/etc/rpi-issue`, e.g. `RaspberryPiOS_trixie_2026-11-13.img.gz`. Falls back to the volume label, then the card model. The name is editable.
  - Writes a `.json` sidecar (layout, data map, SHA-256) and a `.sha256` file. Optional verify pass.
  - **Shrink** (PiShrink-style, on by default): the last ext4 partition is shrunk to its minimum plus 64 MB, so the image fits a smaller card. It all happens in memory on the way into the image; the card is still only read. A journal that needs recovery is replayed first (in memory too). The shrunk filesystem is checked before anything is written; if it can't be shrunk, a normal backup is made instead. MBR cards only (Raspberry Pi OS uses MBR); not used in Rescue mode.
  - **Rescue mode** for failing cards: read errors are retried in smaller pieces, then sector by sector; sectors that still can't be read are stored as zeros and listed in the log and the sidecar. It stops with a clear message if the card stops responding altogether (32 MB unreadable in a row).
- **Restore**: `.img.gz` (from this app or Raspberry Pi Imager-compatible gzip), `.img.xz` (as downloaded from raspberrypi.com, streamed without extracting first) or plain `.img`.
  - Locks and dismounts the card's volumes and clears the old table. The partition table is written last.
  - Uses the sidecar's data map to skip free space, which makes restores faster.
  - Reads the card back and checks it against the image's SHA-256.
  - Rebuilds the GPT backup header at the end of a different-size card.
  - **Expand** (a checkbox, asked each time): grows the last partition and its ext4 filesystem to fill a larger card, after replaying the ext4 journal if needed, then checks it. Use it to get the space back after restoring a shrunk image.

## Diagnostics
- Card info: exact size, write-protect state, reader details, and card ID registers (Linux native slots).
- Read-only surface scan with a speed map and bad-sector list.
- **Quick fake check**: writes a pattern to about 256 areas spread over the card (~64 MB), reads it back, then puts the original data back and checks it. It catches cards whose writes past the real capacity are discarded or wrap around onto lower addresses, and estimates the real capacity. Fakes that wrap at an unusual size can slip through, which the full capacity test catches.
- **Speed benchmark**: sequential and random 4K read/write at queue depth 1, rated against the SD speed classes (C2–C10, U1/U3, V6–V90) and app classes (A1/A2). It uses a 256 MB area that is saved first and put back afterwards.
- **Full capacity test** (erases the card): writes every sector with an address-stamped pattern, reads it all back, and reports the real capacity, wrapped or lost data, and sustained write/read speed, with a map of the card. The card is left blank for formatting.

## Recovery
- **Rescue image** (for a card with read errors; the card is only read): works like GNU ddrescue. Pass 1 copies everything that reads easily and skips failing areas. Pass 2 goes back and reads those sector by sector. The output is a raw `.img` plus a `.map` file in ddrescue's format. If the rescue stops (cancelled, or the card drops out), running it again with the same file name continues where it left off. The map also works with ddrescue on Linux.
- **Check FAT / exFAT filesystem**: checks FAT12/16/32 and exFAT partitions (for exFAT: the boot-region checksums, the up-case table, and the allocation bitmap against the files). It compares the boot sector with its backup and the two FAT copies, walks the directory tree (broken chains, loops, cross-linked files, sizes that don't match their chains), and looks for lost clusters and a wrong free-space count. The check only reads. **Repair** fixes the safe metadata problems: the boot sector from its backup, FAT #2 from FAT #1, the clean flag, and the free count. Lost cluster chains are saved as `FOUND.000\FILEnnnn.CHK` files, as chkdsk does; nothing is freed or deleted. Cross-linked files are only reported. The original sectors are saved to an undo file first.
- **Recover photos and videos** (read-only): finds JPEG, PNG, MP4 and MOV files by their content, even after the card was formatted or its filesystem is damaged, and saves them to a folder you choose. Each file's length comes from its own internal structure, so recovered files are complete, not padded. Files must be stored in one piece, which is normal on camera and phone cards.
- **Find lost partitions**: looks for FAT, exFAT, ext2/3/4 and swap filesystems that the partition table no longer lists. Quick mode checks 1 MB-aligned starts; deep mode reads every sector. The scan itself is read-only. If something is missing, **Rebuild partition table** writes a new MBR listing what was found. It first saves the old sector 0 to a file, so you can undo it, and it doesn't touch filesystem data.
- **Format (SD specification)**: one FAT32 partition for cards up to 32 GB, exFAT above that. It's laid out like the official SD Card Formatter: 4/16/32/64 MB boundary units, 32 KB (FAT32) or 128 KB (exFAT) clusters, and filesystem areas aligned to the card's erase blocks. It's a quick format by default; **Full erase** overwrites every sector with zeros first. Everything written is read back and checked.

## Settings (look and readability)
- **Nine colour themes**: six dark (Dark, the default; High contrast dark; Midnight blue; Navy and gold; Purple; Matrix) and three light (Light; High contrast light; Cream). Every theme is checked by a unit test: body text has at least 7:1 contrast with its background (WCAG AAA, the highest level), dimmed text and status colours at least 4.5:1, and borders and map cells at least 3:1. The default dark theme's text contrast is 14.1:1.
- **Font**: the built-in font, the built-in **monospace** font (Hack, every letter the same width) for all text, any known readable font installed on the computer (e.g. Verdana, Comic Sans MS, Consolas, DejaVu Sans Mono), or any `.ttf`/`.otf` file. Accessibility fonts such as **OpenDyslexic** and **Atkinson Hyperlegible** are listed automatically once installed.
- **Pictures**: the card and its partitions are drawn to scale, and a running job shows what goes where, with speed, time left and a speed curve. They use the colours of the theme. The movement can be switched off.
- **Text size** from 11 to 30 pt (A− / A+ buttons or slider). The tab bar and theme list wrap onto more rows instead of overlapping.
- A live preview shows easily confused letters (b d p q, I l 1, O 0, rn m) in the chosen font.
- Settings are saved next to the program (`SDCardUtility.settings.json`, portable) or, if that folder is read-only, in the user's settings folder.

## Not yet implemented
- Shrinking or expanding a GPT card, or a logical last partition (MBR primary partitions only).
- Rebuilding the partition table of a GPT card (MBR cards only for now).
- Photo/video recovery of fragmented files (each file must be stored in one piece).
- exFAT repair beyond the boot region and the clean flag (other exFAT problems are reported only).

## Roadmap
- **v0.1 Backup & restore** (done).
- **v0.2 Diagnostics & testing** (done): card info, read-only surface scan, speed benchmark, quick fake-capacity check, full capacity test (H2testw/F3 style).
- **v0.3 Recovery** (done): rescue imaging of failing cards (two-pass, resumable, ddrescue map format), lost-partition finder and MBR rebuild, FAT/exFAT check with safe repairs (lost data saved as `.CHK` files), photo/video recovery (JPEG, PNG, MP4/MOV), SD-spec formatting, `.img.xz` restore, exFAT free-space skipping in backups.
- **v0.4 Resize & readability** (done): PiShrink-style ext4 shrink in backups (images fit smaller cards), expand on restore, in-memory ext4 journal replay, and a Settings tab (themes, fonts, text size).
- **v0.4.1 macOS app**: universal `.dmg` (Apple Silicon + Intel), card access through the standard macOS password prompt (`authopen`), settings kept outside the app. Same features as Windows; not yet tested with a real card on a Mac.
- **v0.5.0 Pictures and Linux packages**: drawn card layout and job progress, three more themes (Navy and gold, Purple, Matrix), `.deb` and AppImage for Linux.

## Build
Install [Rust](https://rustup.rs), then:
```
cargo build --release          # Windows: asks for admin rights via UAC when started
cargo test --release --features dev-unelevated
```
`env.ps1` sets up the author's portable Windows toolchain (Rust GNU target, self-contained linker); it isn't needed with a normal Rust install.

## macOS
- **Install:** open `SDCardUtility-v…-macos-universal.dmg` and drag **SD Card Utility** onto **Applications**. The app is ad-hoc signed, not notarized by Apple: the first time, right-click it and choose **Open** (on macOS 15 and later: System Settings › Privacy & Security › **Open Anyway**).
- **Card access:** the app runs as you, not as root. When it first reads a card, macOS shows its standard administrator password prompt (Apple's `authopen`, the same mechanism Raspberry Pi Imager uses). Read access is remembered while the app is open; anything that writes to a card (restore, format, repair, tests) asks again.
- Only external physical disks are listed (`diskutil list external physical`); the startup disk never appears. Devices are `/dev/rdiskN`; volumes are unmounted with `diskutil` before writing, and macOS mounts the new volumes when the card is re-inserted.
- Settings are kept in `~/Library/Application Support/SDCardUtility/` (never inside the app).
- Card ID registers (CID/CSD) aren't available through macOS card readers.
- Build: `./macos/build-mac.sh` (tests, universal build, icon, ad-hoc signature, `.dmg` in `dist/macos/`). The icon comes from the same drawing as the Windows one (`macos/make_icns.py`).

## Linux
- **Install:** the `.deb` package, or the AppImage (make it executable, then start it). Needs glibc 2.39 or newer: Linux Mint 22, Ubuntu 24.04, Debian 13 and later.
- Run with root rights. The app offers a "Restart with administrator rights" button (pkexec). Devices are `/dev/sdX` and `/dev/mmcblkN`.
- Build: `cargo build --release`, or `linux/make_linux.sh OUT_DIR` for both packages.
- `ci/github-build.yml` is a GitHub Actions workflow that builds Windows, Linux and macOS. Copy it to `.github/workflows/` to enable it.

## Developer command line (hidden)
```
SDCardUtility --cli list
SDCardUtility --cli analyze <disk|file.img> [--check]   # --check cross-verifies the ext4 data map
SDCardUtility --cli backup  <disk> <out.img.gz> [--full] [--no-verify] [--rescue]
SDCardUtility --cli findparts <disk|file.img> [--deep]   # read-only lost-partition scan
SDCardUtility --cli rescue <disk> <out.img>                 # ddrescue-style; rerun to resume from <out.img>.map
SDCardUtility --cli carve <disk|file.img> <out-folder>       # recover JPEG/PNG/MP4/MOV by content
SDCardUtility --cli fatcheck <disk|file.img> [--repair]    # repair only on a card; undo file saved to the current folder
SDCardUtility --cli rebuild-table <disk> --yes [--deep]  # write MBR from the scan (old sector 0 saved to the current folder)
SDCardUtility --cli restore-mbr <sector0.bin> <disk> --yes
SDCardUtility --cli format <disk> --yes-erase [--fat32|--exfat] [--label NAME] [--overwrite]
SDCardUtility --cli restore <image> <disk> --yes-erase [--no-verify]
SDCardUtility --cli scan <disk> [--seconds N]
SDCardUtility --cli fakecheck <disk> --yes-write
SDCardUtility --cli captest <disk> --yes-erase
SDCardUtility --cli bench <disk> --yes-write
   add --log <file> to save output
```
