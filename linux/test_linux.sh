#!/bin/bash
# In a throwaway Linux VM only:  linux/test_linux.sh OUT_DIR
# Installs the .deb and runs backup, wipe, restore and expand on a pretend card in memory (scsi_debug).
set -uo pipefail
out=$(cd "$1" && pwd); w=$(mktemp -d); bad=0
ok() { if [ "$1" = 0 ]; then echo "PASS $2"; else echo "FAIL $2"; bad=1; fi; }
desk() { export DISPLAY=:0 XAUTHORITY=$HOME/.Xauthority; }
sudo modprobe -r scsi_debug 2>/dev/null; sudo modprobe scsi_debug dev_size_mb=600 removable=1 || exit 1
sleep 2; disk=
for b in /sys/block/sd*; do grep -q scsi_debug "$b/device/model" && disk=$(basename "$b"); done
[ -n "$disk" ] || { echo "no pretend card"; exit 1; }
echo "pretend card: $disk"
printf 'label: dos\nstart=8192,size=131072,type=c\nstart=139264,type=83\n' | sudo sfdisk -q /dev/$disk; sudo udevadm settle
sudo mkfs.vfat -n BOOTFS /dev/${disk}1 >/dev/null; sudo mkfs.ext4 -qO ^64bit -L rootfs /dev/${disk}2; mkdir "$w/a" "$w/b"
sudo mount /dev/${disk}1 "$w/a"; sudo mount /dev/${disk}2 "$w/b"
head -c 9000000 /dev/urandom | sudo tee "$w/a/kernel.img" >/dev/null
sudo mkdir -p "$w/b/etc" "$w/b/home/pi"; printf 'ID=debian\nVERSION_CODENAME=trixie\nPRETTY_NAME="Debian"\n' | sudo tee "$w/b/etc/os-release" >/dev/null
sudo cp -r /usr/share/doc/[a-d]* "$w/b/home/pi/"; head -c 60000000 /dev/urandom | sudo tee "$w/b/home/pi/big.bin" >/dev/null
sums() { (cd "$w" && sudo find a b -type f -print0 | sort -z | sudo xargs -0 sha256sum); }
sums > "$w/before"; sudo umount "$w/a" "$w/b"; echo "$(wc -l < "$w/before") files on it"

sudo apt-get install -yq "$out"/*.deb >"$w/apt.log" 2>&1; ok $? "deb installs"
sdcardutility --version; ok $? "deb program answers"
"$out"/*.AppImage --version; ok $? "AppImage program answers"
s="sudo sdcardutility --cli"
$s list | tee "$w/list"; grep -q "^$disk " "$w/list"; ok $? "card is listed"
[ "$(grep -c '|' "$w/list")" = 1 ]; ok $? "the VM's own disk is not listed"
before=$(sudo sha256sum /dev/$disk)
$s backup $disk "$w/c.img.gz" --shrink >"$w/backup.log" 2>&1; ok $? "backup with shrink"
grep -qi '"shrunk": *true' "$w/c.img.gz.json"; ok $? "image is shrunk"
[ "$before" = "$(sudo sha256sum /dev/$disk)" ]; ok $? "card unchanged by the backup"
sudo dd if=/dev/zero of=/dev/$disk bs=4M status=none 2>/dev/null; sync; sudo blockdev --rereadpt /dev/$disk
$s restore "$w/c.img.gz" $disk --yes-erase >"$w/restore.log" 2>&1; ok $? "restore and verify"
$s expand $disk --yes >"$w/expand.log" 2>&1; ok $? "expand"
sudo udevadm settle; sudo blockdev --rereadpt /dev/$disk; sudo udevadm settle
sudo e2fsck -fn /dev/${disk}2 >"$w/fsck.log" 2>&1; ok $? "ext4 is clean"
sudo fsck.vfat -n /dev/${disk}1 >"$w/fsckv.log" 2>&1; ok $? "FAT is clean"
sudo mount -o ro /dev/${disk}1 "$w/a"; sudo mount -o ro /dev/${disk}2 "$w/b"
sums > "$w/after"; cmp "$w/before" "$w/after"; ok $? "all files identical"
df -h "$w/b" | tail -1; sudo umount "$w/a" "$w/b"

desk; sudo loginctl unlock-sessions 2>/dev/null
n=0
for p in /usr/bin/sdcardutility "$(ls "$out"/*.AppImage)"; do
  n=$((n+1)); sudo --preserve-env=DISPLAY,XAUTHORITY "$p" >"$w/run$n" 2>&1 &
  win=$(timeout 25 xdotool search --sync --onlyvisible --name '^SD Card Utility$' | tail -1); [ -n "$win" ]; ok $? "window opens: $p"
  if [ -n "$win" ]; then
    sleep 4; timeout 10 import -window "$win" "$out/shot$n.png"
    timeout 10 xdotool windowactivate --sync "$win" key --clearmodifiers alt+F4
    for i in $(seq 20); do xdotool search --onlyvisible --name '^SD Card Utility$' >/dev/null || break; sleep 0.5; done
  fi
  ! xdotool search --onlyvisible --name '^SD Card Utility$' >/dev/null; ok $? "closes"
  head -3 "$w/run$n"
done
sudo apt-get remove -yq sdcardutility >/dev/null 2>&1; [ ! -e /usr/bin/sdcardutility ]; ok $? "deb removes cleanly"
[ $bad = 0 ] || tail -n 6 "$w"/*.log
sudo modprobe -r scsi_debug; sudo rm -rf "$w"; exit $bad
