#!/bin/sh
# Run on Raspberry Pi OS with sudo sh ./deploy-tryboot.sh.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
umask 077
boot=/boot/firmware
die() { printf '%s\n' "$*" >&2; exit 1; }

[ "$#" -eq 0 ] || die 'Run sudo sh ./deploy-tryboot.sh without arguments.'
CDPATH='' cd -P "$(dirname "$0")"
grep -q " $boot vfat " /proc/self/mounts || die "Mount the Pi boot partition at $boot first."
[ -s "$boot/config.txt" ] || die "Missing Raspberry Pi OS config.txt at $boot."
[ -s "$boot/@DTB@" ] || die "Missing stock @DTB@ at $boot. Supply your own Pi 5 device tree."
if [ -f "$boot/autoboot.txt" ] && grep -Eq '^[[:space:]]*(tryboot_a_b[[:space:]]*=[[:space:]]*1|\[tryboot\])' "$boot/autoboot.txt"; then
    die 'This kit requires single-partition tryboot. Check autoboot.txt.'
fi
if grep -Eiq '^[[:space:]]*(kernel[[:space:]]*=[[:space:]]*makepados\.img|include[[:space:]]+tryboot\.txt)' "$boot/config.txt"; then
    die 'The default boot already uses a trial file. Check config.txt.'
fi
for name in makepados.img tryboot.txt; do
    [ -f "$name" ] && [ -s "$name" ] && [ ! -L "$name" ] || die "Invalid kit file $name."
    [ ! -L "$boot/$name" ] || die "Unexpected link at $boot/$name."
    [ ! -e "$boot/$name" ] || [ -f "$boot/$name" ] || die "Unexpected destination $boot/$name."
done

# Stage on the FAT partition so each final rename stays on that filesystem.
tmp="$boot/.makepad-trial-$$"
mkdir "$tmp"
trap 'rm -f "$tmp/makepados.img" "$tmp/tryboot.txt"; rmdir "$tmp"' 0
trap 'exit 1' HUP INT TERM
cp makepados.img "$tmp/makepados.img"
cmp makepados.img "$tmp/makepados.img"

# Keep user overlays, conditional sections and comments. Exclude Linux's
# initrd (MakepadOS interprets one as a resident ELF) and kernel path prefix.
awk -F= '
    NR == FNR { if (NF > 1) trial[$1] = 1; next }
    /^[[:space:]]*(initramfs[[:space:]]|((auto_initramfs|ramfsfile|ramfsaddr|os_prefix)[[:space:]]*=))/ { next }
    { key = $1; gsub(/[[:space:]]/, "", key); if (!(key in trial)) print }
' tryboot.txt "$boot/config.txt" > "$tmp/tryboot.txt"
printf '%s\n' '[all]' >> "$tmp/tryboot.txt"
cat tryboot.txt >> "$tmp/tryboot.txt"

if [ -f "$boot/tryboot.txt" ] || [ -f "$boot/makepados.img" ]; then
    backup="$boot/makepad-backup-$(date -u +%Y%m%d-%H%M%S)-$$"
    mkdir "$backup"
    for name in tryboot.txt makepados.img; do
        if [ -f "$boot/$name" ]; then
            cp "$boot/$name" "$backup/$name"
            cmp "$boot/$name" "$backup/$name"
        fi
    done
    printf 'Previous trial saved in %s\n' "$backup"
fi
sync
mv -f "$tmp/makepados.img" "$boot/makepados.img"
mv -f "$tmp/tryboot.txt" "$boot/tryboot.txt"
sync
cat <<'INSTRUCTIONS'
Trial installed. Store packs remain in this directory.
The reset after the trial returns to Raspberry Pi OS. Recovery from a
hang requires the trial kernel to have armed PM_WDOG.

Run once when ready
  sudo reboot "0 tryboot"

After a warm reset, read the crash ring if the RAM slot was preserved
and Raspberry Pi OS permits access to /dev/mem. From this directory,
enter the 0x address printed after "retained log at" on the UART.
  printf 'Ring address? ' && read -r RING_PA
  sudo dd if=/dev/mem bs=4096 skip="$((${RING_PA:?} / 4096))" count=16 | python3 ./read-crash-ring.py
INSTRUCTIONS
