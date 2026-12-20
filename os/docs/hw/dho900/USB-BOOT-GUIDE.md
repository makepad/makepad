---
doc_id: "dho900-usb-boot-guide"
platform: "rk3399"
last_verified: "2026-12-20"
revision: 1
confidence: "VERIFIED-HW"
upstream_baseline: "MakepadOS DHO800/DHO900 recovery, store, and USB boot implementation"
applies_to: "Rigol DHO800 and DHO900 series (RK3399)"
---

# MakepadOS USB boot on Rigol DHO800/DHO900

## 1. How the scope boots

Stock U-Boot starts from the internal microSD. It can select an Android-format recovery image. It has no front-port USB boot driver. The MakepadOS recovery image therefore carries everything needed to start the kernel before looking for a USB stick.

```text
Internal microSD → Rockchip IDB → stock U-Boot
    ├─ boot starts with KRNL → stock Android (requires the Android partitions)
    └─ boot starts with MKPB → recovery.img
                                ├─ Stage-1 arm64 Image
                                ├─ board device tree with OOS boot arguments removed
                                └─ compressed factory Stage-2
                                    └─ Stage-2 mounts the front USB-A store
```

The boot path uses no OOS kernel, scripts, or filesystem. Stage-1 is at most 160 KiB. The roughly 2.5 MiB estimate covers the **entire recovery image**, including the factory kernel. Its actual size depends on the input files. Kernel and application updates belong on the store so the recovery image can stay fixed.

On a stock card, the one-time LAN installation changes `recovery`, two strike-record sectors in `misc`, and the four-byte selector in `boot` (`KRNL` → `MKPB`). It never modifies `uboot`, `trust`, `parameter`, the pristine `backup` partition (`KRNL`), or `rigol` factory calibration.

## 2. Step 1: Make Your MakepadOS USB Stick

Use matching MakepadOS release artifacts. Supply the standard library as a pre-built bundle or a source directory. The base repository pack is required. Add `--commercial-pack commercial.pack` for the optional commercial sources or `--kernel kernel.Image` to include a kernel update.

```sh
dho900-img usb-make --out makepad-usb.img --size-mib 2048 \
  --jit-elf makepad-jit.elf --std-bundle std.bundle --git-pack base.pack
```

The default image is **2,086 MiB** and fits a nominal 4 GB stick. The first partition is a 36 MiB FAT32 volume named `MAKEPAD_USB`, containing `README.txt` and `VERSION.txt`. The latter records the hashes of the JIT and optional kernel as stored. The second partition is a 2 GiB `MAKEPAD_STORE` containing the compressed JIT, standard library, and repository pack. The tool remounts this store before publishing the image.

Writing the image replaces the partition table and all existing files on the selected stick. Identify the whole removable disk by its capacity and model before writing.

- **macOS** — Run `diskutil list external physical`. Set `disk=/dev/diskN` using the number of the stick. Run `diskutil unmountDisk "$disk"`, then `sudo dd if=makepad-usb.img of="$disk" bs=4m && sync && diskutil eject "$disk"`.
- **Linux** — Run `lsblk -o NAME,PATH,SIZE,MODEL,TRAN,MOUNTPOINTS`. Unmount each mounted partition of the stick. Set `disk=/dev/sdX` using its whole-disk path, then run `sudo dd if=makepad-usb.img of="$disk" bs=4M conv=fsync status=progress`.
- **Windows** — Find the removable disk number and capacity in Disk Management. In a raw image writer, select `makepad-usb.img`, confirm that disk as the destination, write the image, and eject the stick. Cancel any Windows prompt to format the store partition.

## 3. Step 2: One-Command Install & Automatic Backup

Build the immutable `~2.5 MiB` Zero-OOS `recovery.img` from `makepados-stage1`, factory Stage-2, and the scope's stock device tree (ELF or flat `Image` input is accepted):

```sh
dho900-img build-recovery --out recovery.img --stage1 stage1.Image \
  --factory-stage2 stage2.Image --dtb rk-kernel.dtb
dho900-img verify recovery.img
```

Connect the scope to your LAN while running Stock Rigol Android (which listens on TCP port `55555` — no external `adb` binary is required). First run a standalone backup or `--dry-run` pre-flight check (writes zero bytes):

```sh
# Optional standalone full backup (add --include-rigol for the 500 MiB calibration archive)
dho900-img backup --ip <scope-ip> --dir ~/.makepad/dho900-backups/unit-backup

# Dry-run pre-flight: verifies PARM, SHA-256 backup, and backup[0..4]==KRNL with zero writes
dho900-img install --ip <scope-ip> --recovery recovery.img \
  --backup-dir ~/.makepad/dho900-backups/unit-backup --dry-run

# One-command install (keeps Android userdata 100% untouched; use your Front USB-A stick)
dho900-img install --ip <scope-ip> --recovery recovery.img \
  --backup-dir ~/.makepad/dho900-backups/unit-backup
```

`dho900-img install` automatically backs up `parameter`, `idb`, `uboot`, `trust`, `boot`, `recovery`, `backup[0..32 MiB]`, and `misc` with remote-vs-local SHA-256 parity (`manifest.sha256`), enforces the hard `backup[0..4] == KRNL` safety interlock, flashes and SHA-256 verifies `recovery`, initializes the A/B `BootStrikeRecord` in `misc` sectors `128`/`136`, and flips `boot[0..4]` from `KRNL` to `MKPB` strictly as the final atomic step.

**Optional standalone no-USB mode (`--internal-store-mib 1024`):** If you want persistent warm-cache storage without keeping a Front USB-A stick inserted (and without opening the case), pass `--internal-store-mib 1024` (or `2048`). This pre-allocates a zero-filled, non-sparse `/data/makepad_store.img` (`dd conv=fsync`, never `fallocate`) and formats a valid `MKPSTR01` store inside it; Stage-2 only mounts it when Android's ext4 journal is 100% clean (`INCOMPAT_RECOVER == 0`), zero sparse/unwritten extents exist, and zero ext4 metadata overlaps. Leaving `--internal-store-mib 0` (the default) touches `userdata` zero times and is recommended for most owners.

Plug your MakepadOS USB stick into the **Front USB-A** port and power-cycle the scope. The first cold boot populates the `~279 MiB` warm Relax JIT cache; subsequent power-ons warm-boot straight into MakepadOS in **`~5.6 s`** (and silently commit `strikes = 0` at `t = 21.5 s`).

## 4. How to Return to Stock Rigol Android (4 Ways)

You can return to 100% unmodified Stock Rigol Android at any time without opening the case:

| Method | How It Works |
| --- | --- |
| **1. Three rapid power cycles** | With the default 3-strike policy, power ON and turn OFF before `21.5 s` three times in a row (boots 2 and 3 enter Safe Mode). On the **4th power-on**, immutable `makepados-stage1` never launches Stage-2 or USB — it verifies `backup[0..4] == KRNL`, restores `boot[0..4] = KRNL` with 512-byte readback verification, emits **3 piezo chirps** on `GPIO4_A3`, and resets straight into Stock Rigol Android. |
| **2. Front-panel `Default` key** | Hold or press **`Default`** during Stage-1's early power-on window (brief orange SINGLE LED cue) to trigger the same verified revert immediately. |
| **3. In-app UI button** | Open **Settings → Reboot to Stock Rigol** (Stage-2 flushes the store, restores `KRNL`, and resets). |
| **4. Network / Uninstall** | While running MakepadOS, run `dho900-img ota reboot-stock` (Stage-2 Part 2). While running Stock Android, run `dho900-img uninstall --ip <scope-ip> --restore-recovery ~/.makepad/dho900-backups/unit-backup/recovery.bin --remove-internal-store` to restore both `boot` and the original factory `recovery` partition bit-for-bit. |

With a replacement microSD (Chapter 5), simply **refitting the untouched original card** restores the factory boot chain, Android partitions, and calibration independently of any software.

## 5. Build a dedicated replacement internal microSD

Use a stock backup from the **same scope**. Keep the factory card intact. Work from a read-only full-card image or an existing partition backup on the computer.

| Required input in `stock-backup/` | Contents |
| --- | --- |
| `idb.bin` or `loader1.bin` | Rockchip first-stage loader starting at LBA 64, at most 7,104 sectors |
| `parameter.bin` | Stock PARM block beginning at LBA 8,192, including its text and CRC |
| `uboot.bin`, `trust.bin` | Stock Rockchip boot components |
| `boot.bin`, `backup_boot.bin` or `backup.bin` | The stock boot partition and its independent `KRNL` backup |

For example, the following commands extract the required inputs from an existing regular file named `stock-card.img` on macOS or Linux. They read the original image and create a fresh backup directory.

```sh
(
  set -eu
  test -f stock-card.img
  mkdir stock-backup
  extract() {
    dd if=stock-card.img of="stock-backup/$1.bin" bs=512 skip="$2" count="$3"
    test "$(wc -c < "stock-backup/$1.bin")" -eq "$((512 * $3))"
  }
  extract idb 64 7104
  extract parameter 8192 16
  extract uboot 16384 8192
  extract trust 24576 8192
  extract boot 122880 65536
  extract backup_boot 319488 65536
)
```

Include the same scope’s `rigol.bin` to retain the factory calibration on the replacement. Include `resource.bin`, `kernel.bin`, and `misc.bin` when available. The builder also copies supplied `cache.bin`, `system.bin`, `metadata.bin`, `verity_mode.bin`, `baseparamer.bin`, and `frp.bin` into their stock partitions. Missing optional payloads leave empty space in the image. Keep the full factory backup for returning to stock.

```sh
dho900-img store store.img 2048 --std std-src --git-pack base.pack \
  --compress-jit --put /sys/makepad-jit.elf=makepad-jit.elf
dho900-img sd-make --stock-backup-dir stock-backup --recovery recovery.img \
  --store-img store.img --makepad-mib 2048 --out dho900-sd.img
```

The builder preserves the stock partition addresses through `rigol`, places the `makepad` partition at the original start of userdata, and moves the growing userdata partition after it. Use a replacement card large enough for the resulting image. Write `dho900-sd.img` to that card using the whole-disk process in chapter 2. For physical access, follow the manufacturer's service procedure for the exact model.

## 6. Troubleshooting and emergency reference

- **Only the small USB volume appears on the computer.** Open `VERSION.txt` on `MAKEPAD_USB`. The larger partition has a MakepadOS store format. Keep it intact.
- **Stock Android still starts with the USB stick attached.** This is expected with the original stock selector. Confirm which internal card and recovery release are installed.
- **Stage-1 starts, but the application does not.** Try a supported USB mass-storage stick directly in the front port, without a hub. Check the release pairing and the hashes in `VERSION.txt`. A supported firmware may briefly show the orange SINGLE LED during its escape window or STOP during revert. LED signaling is best effort. UART2 is the diagnostic console for loader and kernel messages.
- **The replacement card does not boot.** Refit the saved factory card. Check the replacement image's IDB, stock boot components, board-specific device tree, and card capacity before retrying.
- **The PC enumerates `2207:330c`.** This is the RK3399 MaskROM/RockUSB emergency interface on the rear device port. Consult the recovery documentation for the exact board revision before attempting service. Keep the original card and calibration backup available.

## Open Unknowns & Active RE Frontier

- USB mass-storage compatibility across unusual high-speed hubs and bridge controllers remains an ongoing test matrix item.

## Revision Log

- rev 1 (2026-12-20): Added hardware-library frontmatter and required closing sections.
