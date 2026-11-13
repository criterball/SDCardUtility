# SD Card Utility

Back up and restore SD / microSD cards. The app understands Raspberry Pi cards. One Rust code base (egui GUI) gives the same look and behaviour on Windows, Linux and macOS.

> ### ⚠️ Use at your own risk
> This is a **home-made** hobby project, written with the AI assistant **[Claude](https://claude.ai) (Anthropic)** as a contributor.
> The tool reads and **writes raw disks**. A wrong choice of target can erase data permanently.
> It has been tested, but it comes with **no warranty of any kind** (see [LICENSE](LICENSE)).
> Keep your own backups, and double-check the selected card before every restore.

**Completely open source** under the [MIT License](LICENSE). Use it, study it, fork it, improve it. Issues and pull requests are welcome.

Windows downloads are on the [Releases](../../releases) page.

## Screenshots
| Backup | Restore |
| --- | --- |
| ![Backup tab](docs/screenshot-backup.png) | ![Restore tab](docs/screenshot-restore.png) |

The Backup tab analyses the card, detects the OS and shows how much data will really be copied. This card wasn't shut down cleanly, so its Linux partition is copied in full for safety.

## Features
- Lists only removable SD/USB card readers. System and internal disks are never shown.
- **Backup → `.img.gz`.** The source card is opened **read-only** and is never modified.
  - Reads MBR (including logical partitions) and GPT partition tables. Nothing past the last partition is imaged.
  - **Skip free space**: inside FAT12/16/32 and ext2/3/4, only allocated clusters and blocks are read; free space is stored as zeros, which compress to almost nothing. Swap keeps only its header. Unknown filesystems are copied in full.
  - Safety: if an ext4 journal needs recovery (the card was pulled without a clean shutdown), that partition is copied in full.
  - Auto-naming from `/etc/os-release` and `/etc/rpi-issue`, e.g. `RaspberryPiOS_trixie_2026-11-13.img.gz`. Falls back to the volume label, then the card model. The name is editable.
  - Writes a `.json` sidecar (layout, data map, SHA-256) and a `.sha256` file. Optional verify pass.
- **Restore**: `.img.gz` (from this app or Raspberry Pi Imager-compatible gzip) or plain `.img`.
  - Locks and dismounts the card's volumes and clears the old table. The partition table is written last.
  - Uses the sidecar's data map to skip free space, which makes restores faster.
  - Reads the card back and checks it against the image's SHA-256.
  - Rebuilds the GPT backup header at the end of a different-size card.

## Diagnostics
- Card info: exact size, write-protect state, reader details, and card ID registers (Linux native slots).
- Read-only surface scan with a speed map and bad-sector list.
- **Quick fake check**: writes a pattern to about 256 areas spread over the card (~64 MB), reads it back, then puts the original data back and checks it. It catches cards whose writes past the real capacity are discarded or wrap around onto lower addresses, and estimates the real capacity. Fakes that wrap at an unusual size can slip through, which the full capacity test catches.
- **Speed benchmark**: sequential and random 4K read/write at queue depth 1, rated against the SD speed classes (C2–C10, U1/U3, V6–V90) and app classes (A1/A2). It uses a 256 MB area that is saved first and put back afterwards.
- **Full capacity test** (erases the card): writes every sector with an address-stamped pattern, reads it all back, and reports the real capacity, wrapped or lost data, and sustained write/read speed, with a map of the card. The card is left blank for formatting.

## Not yet implemented
- Shrinking ext4 so an image fits a smaller card (planned).
- Expanding the last partition on a larger card (planned; Raspberry Pi OS expands itself on first boot).
- `.img.xz` input.

## Roadmap
- **v0.2 Diagnostics & testing:** card info, read-only surface scan, speed benchmark, quick fake-capacity check, full capacity test (H2testw/F3 style).
- **v0.3 Recovery:** rescue imaging of failing cards (ddrescue style), lost-partition recovery, FAT repair, photo/file carving, SD-spec formatting.
- **v0.4 Resize:** ext4 shrink for smaller cards, expand on restore, `.img.xz` input.

## Build
Install [Rust](https://rustup.rs), then:
```
cargo build --release          # Windows: asks for admin rights via UAC when started
cargo test --release --features dev-unelevated
```
`env.ps1` sets up the author's portable Windows toolchain (Rust GNU target, self-contained linker); it isn't needed with a normal Rust install.

## Linux / macOS
The same source builds natively (`cargo build --release`) on Linux (needs `libgtk-3-dev` for file dialogs) and on macOS.
`ci/github-build.yml` is a GitHub Actions workflow that builds all three. Copy it to `.github/workflows/` to enable it.
- Linux: run with root rights. The app offers a "Restart with administrator rights" button (pkexec). Devices are `/dev/sdX` and `/dev/mmcblkN`.
- macOS: the same button uses the standard admin prompt. Devices are `/dev/rdiskN`; volumes are unmounted with `diskutil`.

## Developer command line (hidden)
```
SDCardUtility --cli list
SDCardUtility --cli analyze <disk|file.img> [--check]   # --check cross-verifies the ext4 data map
SDCardUtility --cli backup  <disk> <out.img.gz> [--full] [--no-verify]
SDCardUtility --cli restore <image> <disk> --yes-erase [--no-verify]
SDCardUtility --cli scan <disk> [--seconds N]
SDCardUtility --cli fakecheck <disk> --yes-write
SDCardUtility --cli captest <disk> --yes-erase
SDCardUtility --cli bench <disk> --yes-write
   add --log <file> to save output
```
