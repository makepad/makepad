# Raspberry Pi 5 (`BCM2712` SoC) Hardware Interface & Provenance Card

- **Target ID / Silicon:** Raspberry Pi 5 (`brcm,bcm2712`, C0 / C1 / D0 steppings; quad-core ARM Cortex-A76 ARMv8.2-A, 40-bit PA, 4 KiB / 16 KiB pages, ARM GIC-400, VideoCore VII V3D 7.1) paired with Raspberry Pi RP1 I/O controller (`0x1de4:0x0001`; companion spec: [rpi5-rp1-io.md](rpi5-rp1-io.md))
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). Contains strictly unprotectable hardware interface facts — zero third-party source code, zero vendor firmware binaries, zero Devicetree blobs.
- **Permitted Sources:** Official Raspberry Pi hardware/bootloader/`config.txt` documentation, ARMv8-A Architecture Reference Manual, ARM Cortex-A76 TRM, ARM GIC-400 TRM & GICv2 Architecture Specification, ARM PrimeCell PL011 UART TRM, ARM PSCI v1.0/v1.1 & SMCCC Specifications, Linux ARM64 `Image` Boot Protocol, Devicetree Specification v0.4 (`simple-framebuffer` binding), SD Host Controller Simplified Specification v3.0/v4.10, PCI Express Base Specification r3.0/r4.0, and public community interoperability register facts.

### Provenance Tag Legend

| Tag | Meaning |
| --- | --- |
| `[VENDOR-DOC]` | Confirmed in official Raspberry Pi, ARM, or silicon vendor documentation / TRM. |
| `[STANDARD]` | Defined by an open industry architecture or bus standard (ARMv8-A, GICv2, PSCI, SDHCI, PCIe, Devicetree). |
| `[COMMUNITY-RE]` | Publicly documented unprotectable hardware interoperability fact (MMIO base, offset, bitfield, or SPI line) where no public Broadcom BCM2712 TRM exists. |
| `[PROVISIONAL]` | Expected hardware behavior or variant-dependent detail requiring confirmation via live hardware probe telemetry on an owned Raspberry Pi 5 during Stage-B bring-up. |
| `[UNKNOWN]` | Undocumented proprietary silicon interface explicitly excluded from Day-1 bring-up. |

---

## 1. Zero Vendor Firmware Redistribution Boundary

MakepadOS **never** bundles, embeds, commits, or redistributes any Raspberry Pi or Broadcom firmware binaries, bootloaders, EEPROM images, or vendor Devicetree blobs (`[VENDOR-DOC]`):

- **Onboard SPI Flash EEPROM (stays strictly on the physical board):** Unlike Raspberry Pi 4 (which required `bootcode.bin`, `start4.elf`, and `fixup4.dat` on the SD card), Raspberry Pi 5 folds the VideoCore stage-2 bootloader, LPDDR4X memory initialization, early PCIe2/RP1 initialization, network/NVMe/SD/USB boot loaders, and the EL3 PSCI secure monitor (`armstub8-2712` equivalent) into the onboard SPI flash EEPROM. Legacy `start*.elf` and `fixup*.dat` files are obsolete on Pi 5.
- **User-owned FAT32 boot partition:** The user supplies and retains Raspberry Pi's stock `bcm2712-rpi-5-b.dtb` (and any D0 stepping overlay `overlays/bcm2712d0.dtbo` or `bcm2712d0-rpi-5-b.dtb` if present) on their own boot medium alongside plain-text `config.txt` / `autoboot.txt` configuration files.
- **MakepadOS deliverables:** Only original, `MIT OR Apache-2.0` artifacts (`makepados.img` ARM64 `Image` binary plus plain-text `config.txt` / `autoboot.txt` templates).

---

## 2. Boot, Recovery, `tryboot` A/B & Kernel Handoff Contract

### 2.1 Minimum FAT32 Boot Partition Files `[VENDOR-DOC]` `[PROVISIONAL]`

Raspberry Pi 5's SPI EEPROM locates the first MBR/GPT FAT32 boot partition according to `BOOT_ORDER` (Section 2.7) and searches for `config.txt` and kernel/DTB files:

| File on FAT32 Partition | Required for MakepadOS? | Role & Notes |
| --- | --- | --- |
| `config.txt` | **Yes** | Primary EEPROM configuration directives (kernel filename, UART, PCIe, framebuffer depth). |
| `makepados.img` | **Yes** | MakepadOS ARM64 Linux `Image` binary (named by `kernel=makepados.img`; if `kernel=` is omitted, EEPROM searches `kernel_2712.img` then `kernel8.img`). |
| `bcm2712-rpi-5-b.dtb` | **Yes (recommended / required for DTB boot)** | Stock user-owned base DTB. By default EEPROM enforces `os_check=1` and halts (`Code 7`) if `bcm2712-rpi-5-b.dtb` is missing. EEPROM loads this DTB into low RAM and dynamically patches live `/memory` size, `/reserved-memory`, board revision/MAC, `/chosen/bootargs`, `/chosen/bootloader`, and `/chosen/framebuffer` (`simple-framebuffer`) before passing its physical address in `x0`. On BCM2712 D0 stepping, EEPROM automatically loads `bcm2712d0-rpi-5-b.dtb` or applies `overlays/bcm2712d0.dtbo` when present. |
| `autoboot.txt` / `tryboot.txt` | Optional (required for A/B `tryboot`) | Fail-safe A/B boot slot selector (Section 2.5). |
| `start4.elf` / `fixup4.dat` / `bootcode.bin` | **Not used** | Obsolete on Pi 5; ignored because stage-2 firmware resides in SPI EEPROM. |

- **Bare FAT32 without a `.dtb` file (`os_check=0` + `device_tree=`):** Setting `os_check=0` and leaving `device_tree=` empty allows the SPI EEPROM to boot a bare FAT32 partition containing **only** `config.txt` + `kernel=makepados.img`, bypassing the OS-compatibility check (`[VENDOR-DOC]`). However, when no `.dtb` is supplied, the EEPROM does **not** synthesize a full peripheral DTB (`x0` may be `0` or a minimal stub `[PROVISIONAL]` — verify on live hardware). Because MakepadOS's common ARM64 boot entry rejects `x0 == 0` and uses DTB discovery for RAM banks, carveouts, GIC, and `simple-framebuffer`, standard MakepadOS deployment places the user's stock `bcm2712-rpi-5-b.dtb` on the FAT32 partition.

### 2.2 `config.txt` Directives `[VENDOR-DOC]`

Recommended plain-text `config.txt` directives for MakepadOS bring-up on Raspberry Pi 5:

```ini
[pi5]
arm_64bit=1
kernel=makepados.img
enable_uart=1
uart_2ndstage=1
framebuffer_depth=32
framebuffer_ignore_alpha=1
dtparam=pciex1
# Optional (uncertified Gen 3 8 GT/s for NVMe; omit or set 2 if unstable):
# dtparam=pciex1_gen=3
```

| Directive | Effect |
| --- | --- |
| `arm_64bit=1` | Guarantees AArch64 execution mode (default on Pi 5, explicit for clarity). |
| `kernel=makepados.img` | Loads `makepados.img` instead of `kernel_2712.img` / `kernel8.img`. Optional `kernel_address=0x00200000` pins load PA (default for `Image` with `text_offset=0` is `0x0020_0000` or `0x0008_0000` `[PROVISIONAL]`). |
| `enable_uart=1` | Enables the BCM2712 debug PL011 UART (`UART10` on the dedicated 3-pin JST-SH debug header) and leaves it initialized at `115200 8N1`. |
| `uart_2ndstage=1` | Emits SPI EEPROM stage-2 boot diagnostics on `UART10` (invaluable for bring-up and `tryboot` verification). |
| `framebuffer_depth=32` + `framebuffer_ignore_alpha=1` | Requests a 32-bit `x8r8g8b8` / `a8r8g8b8` `simple-framebuffer` from EEPROM instead of the 16-bit `r5g6b5` default (`[PROVISIONAL]` — verify live Pi 5 EEPROM honors `framebuffer_depth=32` or falls back to `r5g6b5`). |
| `dtparam=pciex1` | Enables the external 1-lane PCIe FFC connector (`pcie1`) in the DTB (`status = "okay"`). |
| `dtparam=pciex1_gen=3` | Requests PCIe Gen 3 (8.0 GT/s) on `pcie1` instead of default certified Gen 2 (5.0 GT/s). |
| `os_check=0` | Disables the EEPROM check for official Raspberry Pi OS markers if booting a minimal custom layout. |

### 2.3 ARM64 Linux `Image` 64-Byte Header & CPU Entry Contract `[STANDARD]` `[VENDOR-DOC]`

MakepadOS links a standard ARM64 Linux `Image` header at offset `0x00`:

| Offset | Size | Field | Value / Requirement |
| ---: | ---: | --- | --- |
| `0x00` | 4 | `code0` | Branch instruction to `_start` (e.g., `b _start`). |
| `0x04` | 4 | `code1` | `0` (reserved / NOP). |
| `0x08` | 8 | `text_offset` | Little-endian `0` (load offset relative to 2 MiB-aligned RAM base). |
| `0x10` | 8 | `image_size` | Little-endian effective image size in bytes, including BSS. |
| `0x18` | 8 | `flags` | Bit `0` = `0` (little-endian); Bits `[2:1]` = `0b01` (4 KiB page granule) or `0b10` (16 KiB); Bit `3` = `1` (may be placed anywhere in RAM). For 4 KiB MakepadOS: `0x0A`. |
| `0x20` | 24 | `res2..res4` | `0`. |
| `0x38` | 4 | `magic` | `0x644D5241` (`"ARM\x64"` little-endian). |
| `0x3C` | 4 | `res5` | `0`. |

- **Entry Register State (`[STANDARD]`):**
  - `x0`: Physical address of the patched Flattened Device Tree (FDT/DTB), 8-byte aligned, located in low RAM (`< 4 GiB`).
  - `x1`, `x2`, `x3`: `0`.
  - **Exception Level:** Non-Secure **`EL2`** (default with Pi 5 EEPROM's embedded EL3 secure monitor) or **`EL1`** if firmware drops to EL1 prior to entry. Entry code MUST handle both `EL2` (dropping cleanly to `EL1` with `HCR_EL2.RW = 1`, `CNTHCTL_EL2` timer access enabled, `CPTR_EL2` FP/SIMD untrapped, `VTTBR_EL2 = 0`) and `EL1` directly.
  - **MMU & Cache State:** MMU disabled (`SCTLR_EL1.M = 0`), data cache disabled (`SCTLR_EL1.C = 0`), interrupts masked (`DAIF = 0xF`). Image memory cleaned to PoC by loader.
- **CPU Topology & Generic Timer (`[VENDOR-DOC]` `[COMMUNITY-RE]`):**
  - Four symmetric ARM Cortex-A76 cores (ARMv8.2-A, 40-bit PA `ID_AA64MMFR0_EL1.PARange = 0b0010`, 64-byte cache lines, `MT = 1`).
  - **`MPIDR_EL1` affinity values (core index is in `Aff1` `[15:8]`, `Aff0 = 0`):**
    - Core 0 (BSP): `0x0000_0000`
    - Core 1: `0x0000_0100`
    - Core 2: `0x0000_0200`
    - Core 3: `0x0000_0300`
  - **Architectural Generic Timer (`CNTFRQ_EL0`):** **`54,000,000 Hz`** (`54 MHz` crystal oscillator, `~18.5185 ns/tick`), programmed by firmware before handoff. Always read `CNTFRQ_EL0` dynamically rather than hardcoding.

### 2.4 PSCI SMC Interface `[STANDARD]` `[VENDOR-DOC]`

Pi 5's embedded EL3 secure monitor exposes ARM PSCI v1.0/v1.1 via `/psci` with `method = "smc"` (`SMC #0`):

| Function | FID (`x0`) | Arguments (`x1..x3`) | Behavior |
| --- | --- | --- | --- |
| `PSCI_VERSION` | `0x8400_0000` | — | Returns `(major << 16) | minor`. |
| `PSCI_CPU_OFF` | `0x8400_0002` | — | Powers down calling core; does not return on success. |
| `PSCI_CPU_ON_64` | `0xC400_0003` | `x1 = target_mpidr`, `x2 = entry_pa`, `x3 = context_id` | Starts secondary core at `entry_pa` (MMU off, `x0 = context_id`). **Critical:** `target_mpidr` MUST be the DTB `/cpus/cpu@N` `reg` value (`0x100`, `0x200`, `0x300`), **not** flat indices `1, 2, 3`. |
| `PSCI_AFFINITY_INFO_64` | `0xC400_0004` | `x1 = target_mpidr`, `x2 = lowest_aff_level` | `0` = ON, `1` = OFF, `2` = ON_PENDING. |
| `PSCI_SYSTEM_OFF` | `0x8400_0008` | — | Clean board power-off via PMIC. |
| `PSCI_SYSTEM_RESET` | `0x8400_0009` | — | Cold/warm full system reset. |
| `PSCI_FEATURES` | `0x8400_000A` | `x1 = psci_fid` | Returns `>= 0` if `psci_fid` is supported (`-1` `NOT_SUPPORTED`). |
| `PSCI_SYSTEM_RESET2_32` / `_64` | `0x8400_0012` / `0xC400_0012` | `x1 = reset_type`, `x2 = cookie` | Architectural warm reset (`reset_type = 0`) or vendor-specific reset (`reset_type` bit 31 = `1`, e.g., `0x8000_0000` + `cookie`). Probe support via `PSCI_FEATURES` before relying on vendor reset (`[PROVISIONAL]`). |

### 2.5 Unbrickable `tryboot` A/B Fail-Safe Boot Mechanism `[VENDOR-DOC]` `[COMMUNITY-RE]` `[PROVISIONAL]`

Raspberry Pi 5's SPI EEPROM implements an ephemeral one-shot `tryboot` switch that automatically reverts to the known-good slot on crash, hang, watchdog reset, or power cycle — enabling zero-SD-swap autonomous A/B bring-up:

1. **Mode A — Single-partition `tryboot.txt`:** Place known-good configuration in `config.txt` (e.g. `kernel=makepados-a.img`) and candidate configuration in `tryboot.txt` (e.g. `kernel=makepados-b.img`). When `tryboot` is active, EEPROM loads `tryboot.txt` instead of `config.txt` for **one boot only**.
2. **Mode B — Partition-level A/B `autoboot.txt` (<= 512 bytes on Partition 1):**
   ```ini
   [all]
   tryboot_a_b=1
   boot_partition=2

   [tryboot]
   boot_partition=3
   ```
   - Normal boots and post-watchdog/power-cycle recoveries load Partition 2 (Slot A).
   - A `tryboot` reboot evaluates `[tryboot]` and boots Partition 3 (Slot B) for **one boot only**.
   - Once Slot B passes self-tests and reaches healthy uptime, software commits the upgrade by atomically swapping `boot_partition` in `autoboot.txt`.
3. **Programmatically Triggering One-Shot `tryboot` from Bare Metal:**
   - **Path 1 — VideoCore Mailbox `SET_REBOOT_FLAGS` (recommended primary path):** Send Property Tag `0x0003_8064` (Channel 8, 4-byte request `u32 = 0x0000_0001` for `tryboot`), verify response code `0x8000_0000`, then invoke `PSCI_SYSTEM_RESET` (`0x8400_0009`) or a BCM2712 watchdog reset (`[VENDOR-DOC]` `[PROVISIONAL: verify mailbox tag 0x0003_8064 acceptance on target Pi 5 EEPROM build]`).
   - **Path 2 — `PSCI_SYSTEM_RESET2` (`0x8400_0012` / `0xC400_0012`):** Probe via `PSCI_FEATURES`; vendor-specific `reset_type` (`bit 31 = 1`) and `cookie` carry reboot partition/flags into firmware (`[PROVISIONAL: exact armstub8-2712 cookie encoding must be probed on live hardware]`).
   - **Path 3 — Direct `PM_RSTS` register write:** The EEPROM latches reboot partition and reset reason across warm resets in `PM_RSTS` (Section 2.6). Partition number `p` (`0..63`) is interleaved across even bits `{0, 2, 4, 6, 8, 10}` (`[COMMUNITY-RE]`). Exact `PM_RSTS` bit vs mailbox tag precedence for `tryboot` on BCM2712 is `[PROVISIONAL]` — prefer Path 1 (`0x0003_8064`) + live probe verification.
4. **Detecting Active `tryboot` After Boot:** Inspect DTB `/chosen/bootloader/tryboot` (32-bit cell: `1` = booted via `tryboot`, `0` = normal) and `/chosen/bootloader/partition` injected by SPI EEPROM (`[VENDOR-DOC]` `[PROVISIONAL]`).

### 2.6 BCM2712 Hardware Watchdog & Power Manager (`brcm,bcm2712-pm`) `[COMMUNITY-RE]` `[VENDOR-DOC]`

- **DTB Node:** `/soc/watchdog@7d200000`, `compatible = "brcm,bcm2712-pm"`, `reg = <0x7d200000 0x308>` -> **40-bit CPU PA `0x10_7D20_0000`**, size `0x308` bytes. (Unlike BCM2835/2711, BCM2712 PM has no `asb` / `rpivid_asb` apertures.)
- **Write Password:** Every write to `PM_RSTC`, `PM_RSTS`, or `PM_WDOG` MUST OR **`PM_PASSWORD = 0x5A00_0000`** into bits `[31:24]`; writes lacking `0x5A` are ignored by hardware.

| Offset | Register | Width | Fields & Semantics |
| ---: | --- | ---: | --- |
| `+0x1C` | `PM_RSTC` | 32-bit | Reset Control. Bits `[5:4]` `WRCFG`: `0b10` (`0x0000_0020`) = `WRCFG_FULL_RESET` (arm full reset on watchdog expiry). Write `0x5A00_0102` (`PM_PASSWORD \| 0x102`) to **stop/disarm** the watchdog (`[COMMUNITY-RE]`). |
| `+0x20` | `PM_RSTS` | 32-bit | Reset Status / Scratch. Bit `12` (`0x1000`) = Power-On Reset (`POR`). Even bits `{0, 2, 4, 6, 8, 10}` encode a 6-bit reboot partition (`0x555` = partition 63 = firmware halt). |
| `+0x24` | `PM_WDOG` | 32-bit | Watchdog Countdown. Bits `[19:0]` (`PM_WDOG_TIME_SET = 0x000F_FFFF`) hold remaining ticks. Clock rate = **`65,536 Hz`** (`2^16` ticks/s); reading returns remaining ticks. **Maximum timeout is `0xFFFFF / 65536 ≈ 15.99998 s`!** |

- **Watchdog Arm / Kick Sequence:**
  1. Compute `ticks = (timeout_ms * 65536 / 1000).clamp(1, 0x000F_FFFF)` (keep operational timeout `<= 15 s`, e.g., `12 s` with a `<= 4 s` heartbeat kick).
  2. Write `PM_WDOG = 0x5A00_0000 | (ticks & 0x000F_FFFF)`.
  3. Read `cur = PM_RSTC`; write `PM_RSTC = 0x5A00_0000 | (cur & !0x30) | 0x20`.
  4. **Kick (reload):** Re-write `PM_WDOG = 0x5A00_0000 | ticks`.
  5. **Immediate Forced Reboot:** Write `PM_WDOG = 0x5A00_000A` (~150 us) then `PM_RSTC = 0x5A00_0020`.

### 2.7 Pi 5 SPI EEPROM `BOOT_ORDER` & Network Boot (TFTP / HTTP) `[VENDOR-DOC]`

The SPI EEPROM `BOOT_ORDER` 32-bit hex value is evaluated **right-to-left**, one 4-bit nibble per attempt:

| Nibble | Boot Mode | Notes |
| :---: | --- | --- |
| `0x1` | microSD Card | BCM2712 SDHCI (`sdio1`) slot. |
| `0x2` | Network (PXE / TFTP) | DHCP + TFTP over RP1 Gigabit Ethernet; fetches `config.txt`, DTB, and `kernel` from TFTP root (`TFTP_IP`, `TFTP_PREFIX` / `TFTP_PREFIX_STR`). |
| `0x3` | RPIBOOT | USB device boot mode from host PC over USB-C. |
| `0x4` | USB Mass Storage | USB-A ports via RP1 xHCI. |
| `0x5` | BCM-USB-MSD | USB-C host mass storage (not used on Pi 5). |
| `0x6` | NVMe | External `pcie1` FFC NVMe SSD (set `PCIE_PROBE=1` in EEPROM config for non-HAT+ adapters). |
| `0x7` | HTTP / HTTPS Boot | Fetches boot assets directly over HTTP(S) via RP1 Gigabit Ethernet (`HTTP_HOST`, `HTTP_PORT`, `HTTP_PATH`). |
| `0xE` | STOP | Halt and flash error pattern. |
| `0xF` | RESTART | Loop back to rightmost nibble. |

- **Useful `BOOT_ORDER` Values:** `0xF416` (NVMe -> SD -> USB -> loop), `0xF641` (SD -> USB -> NVMe -> loop), `0xF12` (TFTP -> SD -> loop), `0xF17` (HTTP -> SD -> loop).
- **Autonomous Netboot Keys (EEPROM config):** `BOOT_UART=1`, `PCIE_PROBE=1`, `TFTP_IP=192.0.2.10` (example documentation IP), `TFTP_PREFIX=0`, `HTTP_HOST=...`, `HTTP_PATH=...`, static override `CLIENT_IP`/`SUBNET`/`GATEWAY` if DHCP is absent.

### 2.8 `simple-framebuffer` DTB Node Format `[STANDARD]` `[VENDOR-DOC]`

When an HDMI display is attached at boot, the Pi 5 SPI EEPROM initializes scanout and injects a `simple-framebuffer` node under `/chosen`:

- **Compatible:** `"simple-framebuffer"`
- **Required Properties:**
  - `reg`: `(phys_base, size_bytes)` — physical linear framebuffer address in RAM (typically below 4 GiB, page-aligned) and byte size (`>= stride * height`).
  - `width`, `height`: Active pixel dimensions (`u32`, big-endian).
  - `stride`: Bytes per scanline (`u32`, big-endian).
  - `format`: Pixel format string — `"r5g6b5"` (16 bpp), `"x8r8g8b8"` / `"a8r8g8b8"` (32 bpp little-endian `B, G, R, X/A` in memory), or `"x8b8g8r8"` / `"a8b8g8r8"` (32 bpp little-endian `R, G, B, X/A`).
- **Reservation Invariant:** The framebuffer `reg` span MUST be excluded from the kernel frame allocator even if it is not duplicated in `/reserved-memory`.

---

## 3. BCM2712 (C0 / C1 / D0) 40-Bit Physical Memory Map & Kernel Contract

### 3.1 40-Bit CPU Physical Address Map `[COMMUNITY-RE]` `[VENDOR-DOC]`

All peripheral addresses MUST be discovered dynamically from the live DTB by translating each node's `reg` through its ancestor `ranges` properties; the table below documents the canonical BCM2712 layout for verification and early-boot sanity checks:

| 40-Bit CPU Physical Base | Size | DTB Bus / Child Addr | Subsystem / Block | Memory Attr | Tag |
| ---: | ---: | --- | --- | --- | --- |
| `0x00_0000_0000` | 2–16 GiB (with holes) | `/memory` | LPDDR4X System RAM (low carveout for `armstub8` / firmware; upper banks `>= 0x01_0000_0000` on 8/16 GiB boards; parse `/memory`, `/reserved-memory`, `/memreserve/`) | Normal WB | `[VENDOR-DOC]` |
| `0x10_0000_0000` | Window | `/axi` (`ranges`) | Main AXI high-speed peripheral aperture | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0010_0000` | `0x9310` | `/axi/pcie@100000` | PCIe0 Root Complex (x1; unused on Pi 5 Model B) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0011_0000` | `0x9310` | `/axi/pcie@110000` | **PCIe1 Root Complex** (external x1 FFC — NVMe / HAT+) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0012_0000` | `0x9310` | `/axi/pcie@120000` | **PCIe2 Root Complex** (internal x4 Gen 2 — RP1 southbridge) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0013_0000` | `0xC0` | `/axi/msi-controller@130000` | **MIP0** MSI-X Interrupt Controller (64 SPIs, serves PCIe2 / RP1) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0013_1000` | `0xC0` | `/axi/msi-controller@131000` | **MIP1** MSI-X Interrupt Controller (8 SPIs, serves PCIe1) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_00FF_F000` | `0x260` | `/axi/mmc@fff000` (`host`) | **SDHCI eMMC2** Host Controller (microSD slot) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_00FF_F400` | `0x200` | `/axi/mmc@fff000` (`cfg`) | SDHCI eMMC2 Broadcom CFG / PHY wrapper | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0200_0000` | `0x4000` | `/axi/gpu@1002000000` (`hub`) | **V3D 7.1 GPU** Hub registers | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0200_8000` | `0x6000` | `/axi/gpu@1002000000` (`core0`) | V3D 7.1 GPU Core 0 registers | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_0203_0800` | `0x0700` | `/axi/gpu@1002000000` (`sms`) | V3D 7.1 GPU Shared Memory Slice (SMS) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7C00_0000` | Window | `/soc` (`ranges`: `0x7c00_0000` -> `0x10_7c00_0000`) | SoC internal peripheral window | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7C01_3880` | `0x40` | `/soc/mailbox@7c013880` | **VideoCore Property Mailbox** | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7C58_0000` | `0x1_A000` | `/soc/hvs@7c580000` | **HVS (SCALER6)** Display Compositor | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7C70_0000` | Window | `/soc/hdmi@...` / display clocks | HDMI0 / HDMI1 / Pixel Valve / display clock blocks | Device-nGnRnE | `[PROVISIONAL]` |
| `0x10_7D00_1000` | `0x200` | `/soc/serial@7d001000` | **PL011 Debug UART10** (3-pin JST-SH debug header) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7D20_0000` | `0x308` | `/soc/watchdog@7d200000` | **Power Manager & Watchdog** (`brcm,bcm2712-pm`) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7FFF_9000` | `0x1000` | `/soc/interrupt-controller@7fff9000` | **ARM GIC-400 Distributor (`GICD`)** | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7FFF_A000` | `0x2000` | (reg 1) | **ARM GIC-400 CPU Interface (`GICC`)** | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7FFF_C000` | `0x2000` | (reg 2) | ARM GIC-400 Virtual Interface Control (`GICH`) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x10_7FFF_E000` | `0x2000` | (reg 3) | ARM GIC-400 Virtual CPU Interface (`GICV`) | Device-nGnRnE | `[COMMUNITY-RE]` |
| `0x18_0000_0000` | `0x3_0000_0000` | `pcie1` `ranges` (64-bit) | PCIe1 outbound 64-bit prefetchable window (`0x18_0000_0000..0x1A_FFFF_FFFF`) | Device-nGnRnE | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `0x1B_0000_0000` | `0xFFFF_FFFC` | `pcie1` `ranges` (32-bit) | PCIe1 outbound 32-bit MMIO window (`0x1B_0000_0000..0x1B_FFFF_FFFB`) | Device-nGnRnE | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `0x1C_0000_0000` | `0x3_0000_0000` | `pcie2` `ranges` (64-bit) | PCIe2 outbound 64-bit window (`0x1C_0000_0000..0x1E_FFFF_FFFF`) | Device-nGnRnE | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `0x1F_0000_0000` | `0xFFFF_FFFC` | `pcie2` `ranges` (32-bit) | **PCIe2 / RP1 Outbound MMIO Window** (RP1 BAR1 4 MiB peripheral space starts at `0x1F_0000_0000`) | Device-nGnRnE | `[VENDOR-DOC]` `[COMMUNITY-RE]` |

### 3.2 BCM2712 C0 / C1 vs D0 Stepping Differences `[VENDOR-DOC]` `[PROVISIONAL]`

- **Functional & Address Parity:** The D0 stepping removes unused set-top-box "dark silicon" (~33% smaller 16 nm die, ~30% lower idle power) while preserving identical ARM Cortex-A76, V3D 7.1, GIC-400, PCIe1/PCIe2, SDHCI, UART10, Mailbox, PM/Watchdog, and RP1 address maps.
- **DTB Gating Rule:** Never probe SoC blocks absent from the live DTB or marked `status = "disabled"`; rely strictly on DTB-enumerated nodes because D0 omits internal C0-only sub-blocks and adjusts SoC-internal pinmux overlays via `bcm2712d0`.

### 3.3 MakepadOS ARM64 Kernel Contract Nuances (40-Bit PA, DTB, GIC-400, SMP)

Audit of MakepadOS's existing ARM64 kernel (`os/kernel/src/arch/arm64/` and `os/core/src/dtb.rs`) identifies six concrete platform contract requirements for Stage-B BCM2712 integration:

1. **40-Bit Physical Address Support in VA Layout & `TCR_EL1`:**
   - `VA_HHDM_BASE` (`0xFFFF_8000_0000_0000`), `VA_DMA_BASE` (`0xFFFF_9000_0000_0000`), and `VA_MMIO_BASE` (`0xFFFF_A000_0000_0000`) each reserve 16 TiB (44 bits of offset space), so 40-bit physical addresses (`0x00_0000_0000..0xFF_FFFF_FFFF`, including `0x10_7FFF_9000` and `0x1F_0000_0000`) fit directly under `VA_MMIO_BASE + pa` and `VA_HHDM_BASE + pa` without aliasing.
   - Common `entry.rs` (`MKP_MMU_ON`) already reads `ID_AA64MMFR0_EL1.PARange` (`2` = 40-bit on Cortex-A76) and installs it into `TCR_EL1.IPS`; `DESC_ADDR_MASK` (`0x0000_FFFF_FFFF_F000`) preserves all 40 PA bits.
2. **Low-4-GiB Boot Handoff vs High-RAM & Early Page-Table Pool:**
   - Common `entry.rs` currently requires `kernel_pa + __image_size <= 4 GiB` and `dtb_pa < 4 GiB` (covering `[0..4 GiB)` in `BOOT_TABLES.l2_lo`). Pi 5 EEPROM loads `Image` and DTB well below 4 GiB, satisfying this precondition.
   - However, **8 GiB and 16 GiB Pi 5 boards place RAM banks above `0x01_0000_0000`**, and all peripherals reside above `0x10_0000_0000`. The BCM2712 board init MUST NOT enforce `< 4 GiB` ceilings on `/memory` banks or MMIO apertures (unlike `board/virt.rs`).
   - Before `HHDM_READY`, early table allocations draw from the 64-page static `POOL`. Map large MMIO apertures (e.g., `0x10_7C00_0000`, `0x10_0000_0000`, `0x1F_0000_0000` 4 MiB RP1 BAR1) with 2 MiB blocks (`map_range`) rather than 4 KiB page-by-page `map_mmio` so `POOL` is not exhausted before RAM is mapped.
3. **Hierarchical DTB `ranges` Translation Required in `os/core/src/dtb.rs`:**
   - `DtbNode::reg()` currently extracts raw child address cells without walking parent/ancestor `ranges` properties. On BCM2712, `/soc` child nodes carry 32-bit child addresses (e.g., `0x7fff9000`, `0x7d001000`, `0x7c013880`) and `/axi` children carry relative offsets (`0x00fff000`, `0x00110000`, `0x00120000`) that MUST be translated through parent `ranges` to yield 40-bit CPU PAs (`0x10_7fff_9000`, `0x10_00ff_f000`, etc.). Stage B must add ancestor `ranges` translation to `DtbView` / `DtbNode`.
4. **Full GIC-400 (GICv2) Support Required in `irq.rs` / `irq_probe.rs`:**
   - `irq.rs` currently stores only `GicV3Controller`, and `irq_probe.rs`'s `GicV2Controller` stub omits: (a) `GICD_ITARGETSR` SPI CPU routing, (b) `GICD_IPRIORITYR` priority init, (c) `GICD_ICFGR` edge vs level trigger setup (mandatory for edge-rising MIP SPIs!), (d) separate per-CPU `init_cpu()` for secondary cores (`GICC_PMR`, `GICC_CTLR`, local PPI 30 enable), and (e) writing the **unmasked** raw `GICC_IAR` value (preserving CPUID bits `[12:10]` for SGIs) back to `GICC_EOIR`.
5. **Symmetric Cortex-A76 `MPIDR` & GICv2 SGI Addressing:**
   - `psci.rs` currently assumes RK3399's `rk3399_role(mpidr)` split. BCM2712 has 4 symmetric Cortex-A76 cores with `MPIDR` `{0x000, 0x100, 0x200, 0x300}` (`Aff1` = core index, `Aff0 = 0`). GIC-400 `GICD_SGIR` routes SGIs by 8-bit CPU interface target mask (`1 << core_index`), NOT `Aff1`.
6. **Non-1:1 DMA Offsets & `simple-framebuffer` Formats:**
   - VideoCore Mailbox buffers MUST reside in `< 4 GiB` physical RAM (32-bit mailbox register); RP1 DMA masters require `dma_addr = cpu_pa + 0x10_0000_0000` (see [rpi5-rp1-io.md](rpi5-rp1-io.md)); BCM2712 SDHCI uses 1:1 CPU physical addresses (64-bit ADMA2). `DtbView::find_simple_framebuffer()` currently accepts only 32-bit formats (`x8r8g8b8` etc.), so either ensure `framebuffer_depth=32` or add `r5g6b5` handling.

---

## 4. Subsystem Register & Protocol Specifications

### 4.1 ARM PL011 Debug UART (`UART10` at `0x10_7D00_1000`) `[VENDOR-DOC]` `[STANDARD]` `[COMMUNITY-RE]`

- **Physical Interface:** Dedicated 3-pin JST-SH 1.0 mm debug header (3.3 V TTL: Pin 1 RX, Pin 2 GND, Pin 3 TX).
- **MMIO Base:** `0x10_7D00_1000` (size `0x200`, `/soc/serial@7d001000`, `compatible = "arm,pl011"`).
- **Interrupt:** GIC-400 SPI `121` (INTID `153`, level-high) `[COMMUNITY-RE]` `[PROVISIONAL: confirm from DTB]`.
- **Reference Clock (`UARTCLK`):** `44,236,800 Hz` (`44.2368 MHz`) on Pi 5 `[COMMUNITY-RE]` (some builds / DTB clock overrides report `48,000,000 Hz`; read clock rate from DTB / Mailbox if reprogramming baud).

| Offset | Register | Key Bitfields (`[VENDOR-DOC]` ARM PL011 TRM) |
| ---: | --- | --- |
| `+0x00` | `UARTDR` | `[7:0]` Data byte; `[11:8]` RX error flags (`OE`, `BE`, `PE`, `FE`). |
| `+0x04` | `UARTRSR/ECR` | Read: receive error status; Write any value: clear error flags. |
| `+0x18` | `UARTFR` | Flag Register (RO): Bit `7` `TXFE`, Bit `6` `RXFF`, Bit `5` `TXFF` (TX FIFO full), Bit `4` `RXFE` (RX FIFO empty), Bit `3` `BUSY` (TX shift register active). |
| `+0x24` | `UARTIBRD` | `[15:0]` Integer Baud Rate Divisor. |
| `+0x28` | `UARTFBRD` | `[5:0]` Fractional Baud Rate Divisor (`round(frac * 64)`). |
| `+0x2C` | `UARTLCR_H` | Bit `4` `FEN` (1 = enable 16/32-byte FIFOs), Bits `[6:5]` `WLEN` (`0b11` = 8-bit), Bit `3` `STP2` (`0` = 1 stop), Bit `1` `PEN` (`0` = no parity). Writing `UARTLCR_H` latches `IBRD`/`FBRD`. |
| `+0x30` | `UARTCR` | Bit `0` `UARTEN`, Bit `8` `TXE`, Bit `9` `RXE`. |
| `+0x34` | `UARTIFLS` | FIFO interrupt trigger levels (`[2:0]` TX, `[5:3]` RX). |
| `+0x38` | `UARTIMSC` | Interrupt Mask Set/Clear: Bit `4` `RXIM`, Bit `5` `TXIM`, Bit `6` `RTIM` (receive timeout). |
| `+0x3C` | `UARTRIS` | Raw Interrupt Status. |
| `+0x40` | `UARTMIS` | Masked Interrupt Status. |
| `+0x44` | `UARTICR` | Interrupt Clear Register (W1C; write `0x7FF` to clear all). |

- **Preserving EEPROM-Initialized Baud (Recommended Early Bring-Up Path):**
  - When `enable_uart=1` / `uart_2ndstage=1` is active in `config.txt`, the Pi 5 EEPROM already initializes `UART10` to `115200 8N1` with `UARTEN | TXE | RXE` enabled. Early kernel logging can immediately inspect `UARTCR` (if bit 0 & bit 8 are set) and transmit without touching `IBRD`/`FBRD`, avoiding any clock-rate assumption before DTB/Mailbox init.
- **Baud Rate Formula & Safe Reprogramming Sequence:**
  - $\text{Divisor} = \frac{\text{UARTCLK}}{16 \times \text{Baud}}$; $\text{IBRD} = \lfloor \text{Divisor} \rfloor$, $\text{FBRD} = \lfloor (\text{Divisor} - \text{IBRD}) \times 64 + 0.5 \rfloor$.
  - Examples for `115200` baud: at `44.2368 MHz` -> `IBRD = 24, FBRD = 0` (exact); at `48.0 MHz` -> `IBRD = 26, FBRD = 3`.
  - **Sequence:** (1) Poll `UARTFR.BUSY == 0`; (2) Clear `UARTCR.UARTEN = 0`; (3) Clear `UARTLCR_H.FEN = 0` to flush FIFOs; (4) Write `UARTIBRD` and `UARTFBRD`; (5) Write `UARTLCR_H = (0b11 << 5) | (1 << 4)` (8N1 + FIFO enable); (6) Write `UARTICR = 0x7FF`; (7) Write `UARTCR = (1 << 9) | (1 << 8) | (1 << 0)`.
- **Polled TX / RX:** TX spins while `UARTFR & (1 << 5) != 0`, then writes byte to `UARTDR`; RX checks `UARTFR & (1 << 4) == 0`, then reads `UARTDR & 0xFF`.

---

### 4.2 ARM GIC-400 (GICv2) & BCM2712 MIP MSI-X Bridge `[STANDARD]` `[COMMUNITY-RE]`

#### 4.2.1 GIC-400 Register Map (`GICD = 0x10_7FFF_9000`, `GICC = 0x10_7FFF_A000`) `[STANDARD]`

| Aperture | Offset | Register | Function |
| --- | ---: | --- | --- |
| `GICD` | `+0x000` | `GICD_CTLR` | Bit `0` = `EnableGrp0` (or `Enable` in NS view); Bit `1` = `EnableGrp1` (set `1` in NS EL1/EL2). |
| `GICD` | `+0x004` | `GICD_TYPER` | Bits `[4:0]` `ITLinesNumber`: max INTIDs = `32 * (ITLinesNumber + 1)` (typically 320–512 lines on BCM2712). |
| `GICD` | `+0x080 + 4n` | `GICD_IGROUPR<n>` | Interrupt Group (1 bit/INTID; managed by EL3 if Security Extensions active). |
| `GICD` | `+0x100 + 4n` | `GICD_ISENABLER<n>` | Set-Enable (W1S; `n = 0` banked per CPU for SGIs/PPIs `0..31`; `n >= 1` shared for SPIs `32+`). |
| `GICD` | `+0x180 + 4n` | `GICD_ICENABLER<n>` | Clear-Enable (W1C). |
| `GICD` | `+0x280 + 4n` | `GICD_ICPENDR<n>` | Clear-Pending (W1C). |
| `GICD` | `+0x380 + 4n` | `GICD_ICACTIVER<n>` | Clear-Active (W1C). |
| `GICD` | `+0x400 + 4n` | `GICD_IPRIORITYR<n>` | 1 byte per INTID (lower numeric value = higher priority; e.g., `0xA0` default; `0..31` banked per CPU). |
| `GICD` | `+0x800 + 4n` | `GICD_ITARGETSR<n>` | 1 byte CPU-interface bitmask per INTID (`0..7` RO self-mask; `n >= 8` RW for SPIs: `0x01` = CPU 0). |
| `GICD` | `+0xC00 + 4n` | `GICD_ICFGR<n>` | 2 bits per INTID (`[2k+1]`): `0b00` = level-sensitive, `0b10` = edge-triggered. |
| `GICD` | `+0xF00` | `GICD_SGIR` | Software Generated Interrupt: `[3:0]` SGI INTID `0..15`, `[23:16]` `CPUTargetList` (`1 << cpu_if`), `[25:24]` `TargetListFilter` (`0b00` = use list, `0b01` = all except self). |
| `GICC` | `+0x000` | `GICC_CTLR` | Bit `0` = Enable signaling (`1` for NS Group 1 in NS view). |
| `GICC` | `+0x004` | `GICC_PMR` | Priority Mask Register (`0xF0` allows priorities `0x00..0xE0`). |
| `GICC` | `+0x008` | `GICC_BPR` | Binary Point (`0` = no preemption grouping). |
| `GICC` | `+0x00C` | `GICC_IAR` | Interrupt Acknowledge (RO): `[9:0]` INTID (`1023` = spurious), `[12:10]` `CPUID` (for SGIs). |
| `GICC` | `+0x010` | `GICC_EOIR` | End of Interrupt (WO): **MUST write the full raw `GICC_IAR` value** (preserving `[12:10]` for SGIs). |

- **BSP & Secondary CPU Init Contract (`[STANDARD]`):**
  - **BSP (once):** Disable `GICD_CTLR = 0`; query `lines = 32 * ((GICD_TYPER & 0x1F) + 1)`; disable, clear-pending, and clear-active all SPIs (`32..lines`); set all SPI priorities to `0xA0`; read BSP's own CPU interface mask from `GICD_ITARGETSR[0] & 0xFF` and route all SPIs to BSP; configure `GICD_ICFGR` (`0b00` level for direct peripheral SPIs, `0b10` edge-rising for MIP SPIs); enable `GICD_CTLR = 1`.
  - **Every CPU (BSP + each secondary after `PSCI_CPU_ON`):** Clear/mask local PPIs (`GICD_ICENABLER[0] = 0xFFFF_0000`), enable SGIs (`GICD_ISENABLER[0] = 0x0000_FFFF`), set SGI/PPI priorities (`0xA0`), write `GICC_PMR = 0xF0`, `GICC_BPR = 0`, `GICC_CTLR = 1`, then enable timer PPI `30` (`CNTP`).

#### 4.2.2 BCM2712 Interrupt Routing Table `[COMMUNITY-RE]` `[PROVISIONAL]`

*(GIC INTID = `16 + PPI` for PPIs, `32 + SPI` for SPIs. Always parse exact numbers and trigger flags from the live DTB!)*

| Source / Peripheral | GIC Type & Number | GIC INTID | Trigger | Tag / Notes |
| --- | --- | ---: | --- | --- |
| Virtual Timer (`CNTV`) | PPI `11` | `27` | Level-low | `[STANDARD]` |
| Non-Secure Physical Timer (`CNTP`) | PPI `14` | `30` | Level-low | `[STANDARD]` (MakepadOS tick timer) |
| VideoCore Mailbox (`mailbox@7c013880`) | SPI `33` | `65` | Level-high | `[COMMUNITY-RE]` |
| PL011 Debug UART10 (`serial@7d001000`) | SPI `121` | `153` | Level-high | `[COMMUNITY-RE]` |
| **MIP0** (`mip0`, PCIe2 / RP1 MSI-X, 64 vectors) | SPI `128..191` | `160..223` | Edge-rising | `[COMMUNITY-RE]` (`msi-offset = 0`) |
| PCIe0 INTx (`INTA..INTD`) / RC + Built-in MSI | SPI `209..212` / `213, 214` | `241..246` | Level-high | `[COMMUNITY-RE]` (unused on Pi 5) |
| **PCIe1** INTx (`INTA..INTD`) / RC + Built-in MSI | SPI `219..222` / `223, 224` | `251..256` | Level-high | `[COMMUNITY-RE]` (external NVMe FFC) |
| **PCIe2** INTx (`INTA..INTD`) / RC + Built-in MSI | SPI `229..232` / `233, 234` | `261..266` | Level-high | `[COMMUNITY-RE]` (RP1 link) |
| **MIP1** (`mip1`, PCIe1 MSI-X, 8 vectors) | SPI `247..254` | `279..286` | Edge-rising | `[COMMUNITY-RE]` `[PROVISIONAL: verify DTB `msi-ranges` vs V3D SPIs below]` |
| **V3D 7.1 GPU** (`gpu@1002000000`, core / hub) | SPI `249, 250` | `281, 282` | Level-high | `[COMMUNITY-RE]` `[PROVISIONAL: potential overlap with `mip1` in some DT revisions — MUST read both from live DTB!]` |
| **SDHCI eMMC2** (`mmc@fff000`) | SPI `273` | `305` | Level-high | `[COMMUNITY-RE]` |

#### 4.2.3 BCM2712 MIP (`brcm,bcm2712-mip`) MSI-X Controller `[COMMUNITY-RE]`

The BCM2712 MIP bridges PCIe MSI-X memory writes targeting the 64-bit doorbell address **`0x0000_00FF_FFFF_F000`** (size `0x1000`) to edge-triggered GIC-400 SPIs:

- **Instances:** `mip0` at `0x10_0013_0000` (size `0xC0`, 64 vectors, `msi-offset = 0`, GIC SPIs `128..191`, serves `pcie2` / RP1); `mip1` at `0x10_0013_1000` (size `0xC0`, 8 vectors, `msi-offset = 8`, serves `pcie1`).

| Offset | Register | Description |
| ---: | --- | --- |
| `+0x00` | `MIP_INT_RAISE` | Writing bit index `n` (or MSI-X data payload `msi_offset + n`) asserts MIP line `n`. |
| `+0x10` | `MIP_INT_CLEAR` | Writing vector index clears a latched level interrupt (not needed for edge-triggered mode). |
| `+0x20` | `MIP_INT_CFGL_HOST` | Trigger mode for vectors `0..31`: `0` = level, `1` = edge (set bit `n = 1` for MSI-X edge interrupts). |
| `+0x30` | `MIP_INT_CFGH_HOST` | Trigger mode for vectors `32..63`. |
| `+0x40` | `MIP_INT_MASKL_HOST` | Host interrupt mask for vectors `0..31`: `1` = masked, `0` = unmasked. |
| `+0x50` | `MIP_INT_MASKH_HOST` | Host interrupt mask for vectors `32..63`: `1` = masked, `0` = unmasked. |
| `+0x60` | `MIP_INT_MASKL_VPU` | VPU mask `0..31` (set `0xFFFF_FFFF` so VPU does not contend with ARM). |
| `+0x70` | `MIP_INT_MASKH_VPU` | VPU mask `32..63` (set `0xFFFF_FFFF`). |
| `+0x80` | `MIP_INT_STATUSL_HOST` | Pending status `0..31` (RO). |
| `+0x90` | `MIP_INT_STATUSH_HOST` | Pending status `32..63` (RO). |
| `+0xA0` | `MIP_INT_STATUSL_VPU` | VPU status `0..31` (RO). |
| `+0xB0` | `MIP_INT_STATUSH_VPU` | VPU status `32..63` (RO). |

- **MSI-X Doorbell Wire Protocol (`[COMMUNITY-RE]`):** Programming a PCIe endpoint's MSI-X table entry `k` with `MsgAddr = 0x0000_00FF_FFFF_F000` (`Lo = 0xFFFF_F000`, `Hi = 0x0000_00FF`) and `MsgData = msi_offset + vector_bit` causes a PCIe Memory Write TLP to assert MIP bit `vector_bit`, firing the corresponding GIC-400 SPI (configured edge-rising in `GICD_ICFGR`).

---

### 4.3 VideoCore Property Mailbox (`0x10_7C01_3880`) `[VENDOR-DOC]` `[COMMUNITY-RE]`

- **MMIO Base:** `0x10_7C01_3880` (size `0x40`, `/soc/mailbox@7c013880`, `compatible = "brcm,bcm2835-mbox"`), GIC SPI `33`.

| Offset | Register | Bitfields / Purpose |
| ---: | --- | --- |
| `+0x00` | `MBOX0_READ` | Read response word from VideoCore (`[31:4]` buffer addr, `[3:0]` channel). |
| `+0x10` | `MBOX0_PEEK` | Non-destructive peek of head entry. |
| `+0x14` | `MBOX0_SENDER` | Sender ID (`[1:0]`). |
| `+0x18` | `MBOX0_STATUS` | Bit `31` = `FULL`, Bit `30` = `EMPTY` (poll until `EMPTY == 0` before reading `MBOX0_READ`). |
| `+0x1C` | `MBOX0_CONFIG` | Bit `0` = `DATA_IRQ_EN` (enable SPI 33 when RX FIFO non-empty). |
| `+0x20` | `MBOX1_WRITE` | Write request word to VideoCore (`(buf_pa & !0xF) \| channel`). |
| `+0x38` | `MBOX1_STATUS` | Bit `31` = `FULL` (poll until `FULL == 0` before writing `MBOX1_WRITE`), Bit `30` = `EMPTY`. |

- **Channel 8 (`0x8`) Buffer Addressing & Cache Coherency Rules on BCM2712 (`[COMMUNITY-RE]` `[PROVISIONAL]`):**
  - Because `MBOX1_WRITE` is a **32-bit** register with bits `[3:0]` carrying channel `8`, the property buffer MUST be **16-byte aligned** and allocated in **low 32-bit physical RAM** (`PA < 0x1_0000_0000`, and prefer `< 0x4000_0000` [1 GiB] for maximum VideoCore VPU compatibility `[PROVISIONAL: verify whether BCM2712 VPU firmware accepts 0..4 GiB or strictly 0..1 GiB]`).
  - **No Legacy `0xC000_0000` Uncached Alias:** Unlike BCM2835/BCM2711, BCM2712 does **not** expose the legacy `0xC000_0000` uncached SDRAM alias across the ARM/AXI fabric. Pass the physical RAM address directly (or follow `/soc` `dma-ranges` if non-zero `[PROVISIONAL]`).
  - **Mandatory Cache Maintenance:** Before writing `MBOX1_WRITE`, execute `dc cvac` across the entire buffer + `dsb sy` (or allocate the buffer in Normal Non-Cacheable memory `VA_DMA_BASE`). After reading the matching Channel-8 response from `MBOX0_READ`, execute `dc ivac` + `dsb sy` before reading buffer words.
- **Channel 8 Wire Buffer Format (all little-endian `u32` words) `[VENDOR-DOC]`:**
  - `word[0]`: Total buffer size in bytes (multiple of 4).
  - `word[1]`: Request/Response code — `0x0000_0000` on request; VideoCore overwrites with `0x8000_0000` (success) or `0x8000_0001` (parse error).
  - `word[2..]`: Sequence of tags, each: `[tag_id, value_buf_bytes, req_len (0x0000_0000..; VideoCore sets bit 31 + resp_len), payload words (padded to 4-byte multiple)]`.
  - Final word: End tag `0x0000_0000`.

| Tag ID | Name | Request Payload | Response Payload | Notes |
| --- | --- | --- | --- | --- |
| `0x0000_0001` | Get Firmware Revision | 0 B | `u32` rev | `[VENDOR-DOC]` |
| `0x0001_0001` | Get Board Model | 0 B | `u32` model | `[VENDOR-DOC]` |
| `0x0001_0002` | Get Board Revision | 0 B | `u32` rev | Encodes Pi 5 model, RAM size, stepping (`[VENDOR-DOC]`). |
| `0x0001_0003` | Get Board MAC Address | 0 B | 6 bytes (padded to 8 B) | Network byte order; matches RP1 Ethernet MAC (`[VENDOR-DOC]`). |
| `0x0001_0004` | Get Board Serial | 0 B | `u64` serial | `[VENDOR-DOC]` |
| `0x0001_0005` | Get ARM Memory | 0 B | `u32 base`, `u32 size` | Legacy 32-bit report; **use DTB `/memory` for > 4 GiB boards**. |
| `0x0002_0001` / `0x0002_8001` | Get / Set Power State | `u32 dev_id` (Set adds `u32 state`: bit 0 on, bit 1 wait) | `u32 dev_id`, `u32 state` | Legacy device power IDs (`0` SD, `1` UART0, `3` USB, ...). |
| `0x0003_0030` / `0x0003_8030` | Get / Set Domain State | `u32 domain_id` (Set adds `u32 state`: `0`=off, `1`=on) | `u32 domain_id`, `u32 state` | Power domains (e.g., V3D domain ID; verify exact BCM2712 V3D domain ID vs `brcm,bcm2712-pm` reset/power-domain binding `[PROVISIONAL]`). |
| `0x0003_0002` / `0x0003_8002` | Get / Set Clock Rate | `u32 clk_id` (Set adds `u32 hz`, optional `u32 skip_turbo`) | `u32 clk_id`, `u32 hz` | Clock IDs: `1` EMMC, `2` UART, `3` ARM, `4` CORE, **`5` V3D**, `8` SDRAM, `9` PIXEL, `12` EMMC2, `14` PIXEL_BVB (`[VENDOR-DOC]`). |
| `0x0003_0047` | Get Clock Rate Measured | `u32 clk_id` | `u32 clk_id`, `u32 hz` | Measures live hardware clock frequency (`[VENDOR-DOC]`). |
| `0x0003_0004` / `0x0003_0007` | Get Max / Min Clock Rate | `u32 clk_id` | `u32 clk_id`, `u32 hz` | `[VENDOR-DOC]` |
| `0x0003_0006` | Get Temperature | `u32 sensor_id` (`0`) | `u32 id`, `u32 milli_c` | SoC die temperature in thousandths of °C (`[VENDOR-DOC]`). |
| `0x0003_000A` | Get Max Temperature | `u32 sensor_id` (`0`) | `u32 id`, `u32 milli_c` | Thermal throttle limit (`85000` m°C typical). |
| `0x0003_0046` | Get Throttled | `u32` (`0`) | `u32 flags` | Bit 0 under-voltage, bit 1 freq-capped, bit 2 throttled, bit 3 soft temp limit; bits 16..19 sticky since boot (`[VENDOR-DOC]`). |
| `0x0003_0064` / `0x0003_8064` | Get / Set Reboot Flags | `u32 flags` (Set: `0x1` = `tryboot`) | `u32 flags` | Ephemeral one-shot `tryboot` flag (Section 2.5; `[VENDOR-DOC]` `[PROVISIONAL]`). |
| `0x0004_0001..0x0004_8009` | Legacy Framebuffer Tags | — | — | **Deprecated / gutted on Pi 5** (`[VENDOR-DOC]`). Do not rely on mailbox framebuffer allocation; use DTB `simple-framebuffer` (Section 4.6). |

---

### 4.4 BCM2712 SDHCI / eMMC2 (`0x10_00FF_F000`) `[STANDARD]` `[COMMUNITY-RE]`

- **DTB Node:** `/axi/mmc@fff000`, `compatible = "brcm,bcm2712-sdhci", "brcm,sdhci-brcmstb"`.
- **Apertures:**
  - `host`: **`0x10_00FF_F000`**, size `0x260` (SDHCI Spec v3.0/v4.x standard registers + CQHCI v5.10 at offset `+0x200` if enabled).
  - `cfg`: **`0x10_00FF_F400`**, size `0x200` (Broadcom `brcmstb` SDIO CFG/PHY/tuning registers).
- **Interrupt:** GIC-400 SPI `273` (INTID `305`, level-high).
- **DMA Address Translation:** 1:1 CPU physical addresses across BCM2712 AXI (supports 64-bit ADMA2; no legacy `0xC000_0000` offset). Non-coherent — software MUST perform `dc cvac` before DMA writes to card and `dc ivac` after DMA reads from card (or use `NormalNcDma`).

#### 4.4.1 Standard SDHCI Host Register Map (`host` Base `0x10_00FF_F000`) `[STANDARD]`

| Offset | Size | Register | Key Fields |
| ---: | ---: | --- | --- |
| `+0x00` | 32 | `SDMA_SYSADDR` / `ARG2` | 32-bit SDMA buffer PA (or Auto-CMD23 block count in v4). |
| `+0x04` | 16 | `BLOCK_SIZE` | `[11:0]` Transfer block size (`512` = `0x200`); `[14:12]` SDMA boundary (`0b111` = 512 KiB). |
| `+0x06` | 16 | `BLOCK_COUNT` | Number of blocks (`1..65535`). |
| `+0x08` | 32 | `ARGUMENT` | 32-bit SD command argument. |
| `+0x0C` | 16 | `TRANSFER_MODE` | Bit `0` `DMA_EN`, Bit `1` `BLKCNT_EN`, Bits `[3:2]` `AUTOCMD` (`0b01` = CMD12), Bit `4` `DATA_DIR` (`1` = read, `0` = write), Bit `5` `MULTI_BLK`. |
| `+0x0E` | 16 | `COMMAND` | `[13:8]` CMD index, `[7:6]` CMD type, Bit `5` `DATA_PRESENT`, Bit `4` `IDX_CHK`, Bit `3` `CRC_CHK`, `[1:0]` Resp type (`00` none, `01` R2 136-bit, `10` 48-bit, `11` 48-bit+busy). Writing `+0x0E` issues the command. |
| `+0x10..+0x1C` | 4×32 | `RESPONSE[0..3]` | Card response bits (R2 128-bit shifted right by 8 bits per SDHCI spec). |
| `+0x20` | 32 | `BUFFER_DATA_PORT` | 32-bit PIO FIFO read/write port. |
| `+0x24` | 32 | `PRESENT_STATE` | Bit `0` `CMD_INHIBIT`, Bit `1` `DAT_INHIBIT`, Bit `10` `BUF_WR_EN`, Bit `11` `BUF_RD_EN`, Bit `16` `CARD_INSERTED`, Bit `18` `CARD_DETECT`. |
| `+0x28` | 8 | `HOST_CONTROL_1` | Bit `1` `DATA_WIDTH` (`1` = 4-bit), Bit `2` `HIGH_SPEED_EN`, Bits `[4:3]` `DMA_SEL` (`00` SDMA, `10` 32-bit ADMA2, `11` 64-bit ADMA2). |
| `+0x29` | 8 | `POWER_CONTROL` | Bit `0` `SD_BUS_PWR`, Bits `[3:1]` `SD_BUS_VOLT` (`0b111` = 3.3 V, `0b110` = 3.0 V, `0b101` = 1.8 V). |
| `+0x2C` | 16 | `CLOCK_CONTROL` | Bit `0` `INT_CLK_EN`, Bit `1` `INT_CLK_STABLE` (poll `== 1`), Bit `2` `SD_CLK_EN`, Bits `[15:8]` `SDCLK_FREQ_SEL` (low 8 bits of 10-bit `N`), Bits `[7:6]` upper 2 bits of 10-bit `N` (`f_sdclk = f_base / (2 * N)`, `N = 0` divides by 1). |
| `+0x2E` | 8 | `TIMEOUT_CONTROL` | `[3:0]` Data timeout counter (`2^(13 + val)` TMCLK cycles; `0xE` = max). |
| `+0x2F` | 8 | `SOFTWARE_RESET` | Bit `0` `SW_RST_ALL`, Bit `1` `SW_RST_CMD`, Bit `2` `SW_RST_DAT` (self-clearing; poll until `0`). |
| `+0x30` | 16 | `NORMAL_INT_STATUS` | Bit `0` `CMD_COMPLETE`, Bit `1` `XFER_COMPLETE`, Bit `3` `DMA_INT`, Bit `4` `BUF_WR_RDY`, Bit `5` `BUF_RD_RDY`, Bit `15` `ERR_INT` (W1C). |
| `+0x32` | 16 | `ERROR_INT_STATUS` | Bit `0` `CMD_TIMEOUT`, `1` `CMD_CRC`, `4` `DAT_TIMEOUT`, `5` `DAT_CRC`, `9` `ADMA_ERR` (W1C). |
| `+0x34` / `+0x36` | 16 | `NORMAL/ERR_INT_STAT_EN` | Must enable bits here for status polling even when IRQs are masked. |
| `+0x38` / `+0x3A` | 16 | `NORMAL/ERR_INT_SIG_EN` | Enables GIC SPI 273 assertion. |
| `+0x3E` | 16 | `HOST_CONTROL_2` | Bit `3` `SIGNALING_1V8_EN`, Bit `12` `HOST_V4_EN`, Bit `13` `ADDR_64BIT_EN`. |
| `+0x40` / `+0x44` | 2×32 | `CAPABILITIES_0/1` | Base clock MHz (`CAP0[15:8]`), ADMA2 support (`CAP0[19]`), 64-bit System Bus (`CAP0[28]`), 3.3 V (`CAP0[24]`). |
| `+0x54` | 32 | `ADMA_ERR_STATUS` | ADMA2 error state & length mismatch diagnostics. |
| `+0x58` / `+0x5C` | 2×32 | `ADMA_SYSADDR_LO/HI` | 64-bit physical base of ADMA2 descriptor table. |
| `+0xFE` | 16 | `HOST_VERSION` | `[7:0]` Spec version (`0x02` = v3.00, `0x03` = v4.00, etc.). |

#### 4.4.2 SD Card Bring-Up, PIO & ADMA2 Protocol `[STANDARD]`

1. **Reset & Clock Init:** Write `SW_RST_ALL = 1`, wait until `0`. Read `CAPABILITIES_0` base clock (`f_base`, typically `200 MHz` on BCM2712 `[PROVISIONAL]`; verify against `CAP0[15:8]` and Mailbox Clock ID `12` `EMMC2`). Set `POWER_CONTROL = (0b111 << 1) | 1` (3.3 V on), wait `>= 1 ms`. Program 10-bit divider for `<= 400 kHz`, set `INT_CLK_EN = 1`, wait `INT_CLK_STABLE == 1`, set `SD_CLK_EN = 1`. Enable all `NORMAL/ERR_INT_STAT_EN` bits, set `TIMEOUT_CONTROL = 0xE`. Wait `>= 74` SD clock cycles.
2. **Card Identification (`400 kHz`, 1-bit bus):**
   - `CMD0` (`arg = 0`, no resp): `GO_IDLE_STATE`.
   - `CMD8` (`arg = 0x0000_01AA`, R7 48-bit): `SEND_IF_COND`; verify echo `0x1AA` (SD v2.0+ card).
   - Loop `CMD55` (`arg = 0`, R1) + `ACMD41` (`arg = 0x40FF_8000` [HCS=1, 3.2–3.4 V; keep `S18R = 0` for Day-1 3.3 V bring-up!], R3) until `OCR[31] == 1` (power-up complete, timeout `<= 1.5 s`). Record `CCS = OCR[30]` (`1` = SDHC/SDXC 512-byte block addressing; `0` = SDSC byte addressing).
   - `CMD2` (`arg = 0`, R2 136-bit): `ALL_SEND_CID`.
   - `CMD3` (`arg = 0`, R6 48-bit): `SEND_RELATIVE_ADDR` -> `RCA = resp0 & 0xFFFF_0000`.
   - `CMD9` (`arg = RCA`, R2 136-bit): `SEND_CSD` -> compute capacity (CSD v2.0: `sectors = (C_SIZE + 1) * 1024`).
   - `CMD7` (`arg = RCA`, R1b): `SELECT_CARD` (enters Transfer State).
3. **4-Bit Bus & Speed Upgrade:**
   - `CMD55` (`RCA`) + `ACMD6` (`arg = 2`, R1): switch card to 4-bit bus; set `HOST_CONTROL_1.DATA_WIDTH = 1`.
   - Raise SD clock to `25 MHz` (Default Speed), or issue `CMD6` (`arg = 0x80FF_FFF1`, 64-byte status read) to switch to **High Speed 50 MHz**, set `HOST_CONTROL_1.HIGH_SPEED_EN = 1`, and switch clock to `50 MHz`.
   - For SDSC (`CCS == 0`) only, issue `CMD16` (`arg = 512`).
4. **Block Read / Write:**
   - Single-block: `CMD17` (read) / `CMD24` (write), `BLOCK_SIZE = 512`, `BLOCK_COUNT = 1`.
   - Multi-block: `CMD18` (read) / `CMD25` (write), `TRANSFER_MODE` sets `MULTI_BLK | BLKCNT_EN | AUTOCMD12` (or follow with explicit `CMD12` `STOP_TRANSMISSION`).
   - **PIO Mode:** Poll `NORMAL_INT_STATUS.BUF_RD_RDY` / `BUF_WR_RDY`, transfer 128×32-bit words per 512-byte block via `BUFFER_DATA_PORT`, then wait `XFER_COMPLETE`.
   - **64-Bit ADMA2 Mode:** Set `HOST_CONTROL_1.DMA_SEL = 0b11` (64-bit ADMA2; if using v4 mode also set `HOST_CONTROL_2.HOST_V4_EN | ADDR_64BIT_EN`). Build 16-byte descriptors (`[attr_u16, len_u16, addr_lo_u32, addr_hi_u32, rsvd_u32]` in v4 16-byte mode, or 12-byte `[attr_u16, len_u16, addr_lo_u32, addr_hi_u32]` in v3 64-bit mode — verify `HOST_VERSION` / `HOST_CONTROL_2` on live silicon `[PROVISIONAL]`): `attr` bits: bit `0` `VALID`, bit `1` `END` (last descriptor), bit `2` `INT`, bits `[5:4]` `ACT` (`0b10` = `TRAN`, `0b11` = `LINK`, `0b00` = `NOP`); `len = 0` means `65536` bytes. Clean descriptor table & TX buffers (`dc cvac`), write `ADMA_SYSADDR_LO/HI`, set `TRANSFER_MODE.DMA_EN = 1`, issue command, wait `XFER_COMPLETE`, invalidate RX buffers (`dc ivac`).
- **Broadcom Quirks & `CFG` Block (`0x10_00FF_F400`):** `[PROVISIONAL]`
  - If booting from microSD, the SPI EEPROM leaves power rails (`vmmc`/`vqmmc` 3.3 V) and `CFG` PHY defaults active. Day-1 3.3 V 4-bit High-Speed (50 MHz) operation works via standard SDHCI registers without touching undocumented `CFG` DLL tuning registers.
  - UHS-I 1.8 V switching (`SDR50`/`SDR104`/`DDR50`) requires `CFG` register PHY/DLL calibration and regulator switching and is explicitly deferred (`[PROVISIONAL]`/`[UNKNOWN]`).

---

### 4.5 BCM2712 `brcmstb` PCIe Root Complexes (`pcie1` NVMe & `pcie2` RP1) `[STANDARD]` `[COMMUNITY-RE]`

BCM2712 integrates three Broadcom STB (`brcm,bcm2712-pcie`) PCIe Root Complexes:

| Instance | RC MMIO Base (size `0x9310`) | Lanes & Speed | Attached Function | INTx / RC+MSI SPIs | MSI-X Bridge |
| --- | ---: | --- | --- | --- | --- |
| `pcie0` | `0x10_0010_0000` | x1 | Unused on Pi 5 Model B | `209..212` / `213, 214` | — |
| **`pcie1`** | **`0x10_0011_0000`** | x1 Gen 2 (Gen 3 opt.) | External FFC (NVMe / PCIe HAT+) | `219..222` / `223, 224` | `mip1` (`0x10_0013_1000`) |
| **`pcie2`** | **`0x10_0012_0000`** | x4 Gen 2 (5.0 GT/s) | **RP1 Southbridge** (`0x1de4:0x0001`) | `229..232` / `233, 234` | `mip0` (`0x10_0013_0000`) |

#### 4.5.1 `brcmstb` PCIe Root Complex Register Map `[COMMUNITY-RE]`

| Offset | Register | Key Fields & Purpose |
| ---: | --- | --- |
| `+0x0000..+0x0FFF` | `RC_CFG_SPACE` | Direct MMIO access to Root Port (Bus 0 Dev 0 Fn 0) standard PCIe Type-1 config space (Vendor/Device ID, Command/Status, Primary/Secondary/Subordinate Bus numbers, Memory Base/Limit, Link Control/Status in PCIe Cap). |
| `+0x4008` | `PCIE_MISC_MISC_CTRL` | Inbound/outbound control: `SCB_ACCESS_EN` (bit 12), `CFG_READ_UR_MODE` (bit 13), `MAX_BURST_SIZE` (`[21:20]`), `SCB0_SIZE` (`[31:27]` encoded inbound BAR2 size: `log2(size) - 15` for `>= 64 KiB`, `0x1F` = 64 GiB `[PROVISIONAL]`). |
| `+0x400C..+0x402B` | `CPU_2_PCIE_MEM_WIN0..3_LO/HI` | Stride 8 B per window (`WINn_LO = 0x400C + 8n`, `WINn_HI = 0x4010 + 8n`): target 64-bit PCIe bus address for outbound CPU->PCIe window `n`. |
| `+0x4034` / `+0x4038` | `RC_BAR2_CONFIG_LO` / `HI` | Inbound DMA window PCIe bus base address (`LO[31:12]` + size code in `LO[4:0]`, `HI[31:0]` upper 32 bits). |
| `+0x4044` / `+0x4048` | `MSI_BAR_CONFIG_LO` / `HI` | Built-in RC MSI doorbell PCIe address (bit 0 of `LO` = enable; used if MIP is bypassed). |
| `+0x4064` | `MSI_DATA_CONFIG` | Built-in RC MSI match value (`[15:0]`) & mask (`[31:16]`: `0xFFE0` for 32 vectors). |
| `+0x4068` | `PCIE_MISC_PCIE_STATUS` | Bit `7` = RC Mode (`1`), Bit `5` = `DL_ACTIVE` (Data Link Up), Bit `4` = `PHYLINKUP` (PHY Link Up). Link is ready when `(val & 0x30) == 0x30`. |
| `+0x4070..+0x407C` | `CPU_2_PCIE_MEM_WIN0..3_BASE_LIMIT` | Stride 4 B: `[15:4]` CPU base `[31:20]` (1 MiB units), `[31:20]` CPU limit `[31:20]` (inclusive 1 MiB units). |
| `+0x4080..+0x409C` | `CPU_2_PCIE_MEM_WIN0..3_BASE_HI` / `LIMIT_HI` | Stride 8 B (`BASE_HI = 0x4080 + 8n`, `LIMIT_HI = 0x4084 + 8n`): bits `[7:0]` hold CPU address bits `[39:32]`. |
| `+0x40AC` / `+0x40B0` | `UBUS_BAR2_CONFIG_REMAP_LO` / `HI` | Inbound DMA target CPU physical address offset (`LO` bit 0 = `ACCESS_ENABLE`, `[31:12]` = CPU PA `[31:12]`, `HI` = CPU PA `[63:32]`). |
| `+0x4204` / `+0x4304` | `HARD_PCIE_HARD_DEBUG` | PHY/SerDes/CLKREQ debug & clock control (`[PROVISIONAL: verify exact BCM2712 offset 0x4304 vs 0x4204 on live hardware]`). |
| `+0x4500` | `MSI_INTR2` Block | Built-in 32-vector RC MSI controller: `+0x00` `STATUS`, `+0x08` `CLR` (W1C), `+0x10` `MASK_SET`, `+0x14` `MASK_CLR`. Raises RC MSI GIC SPI (`224` for `pcie1`, `234` for `pcie2`). |
| `+0x8000` | `PCIE_EXT_CFG_DATA` | 4 KiB config space window for the downstream BDF selected in `EXT_CFG_INDEX`. |
| `+0x9000` | `PCIE_EXT_CFG_INDEX` | BDF selector: write `(bus << 20) | (dev << 15) | (fn << 12)`, issue `dsb sy`, then read/write `EXT_CFG_DATA + (reg & 0xFFC)`. **Note:** Bus `0` Dev `0` Fn `0` is accessed directly at `+0x0000..+0x0FFF`, NOT via `EXT_CFG_DATA`; Bus `1` Dev `> 0` must be rejected in software to avoid UR hangs on single-endpoint root ports! |
| `+0x9210` | `RGR1_SW_INIT_1` | Bridge / PERST# reset control (BCM2712 may use `PCIE_MISC_PCIE_CTRL` at `+0x4064` / `+0x4060` for `PERSTB` `[PROVISIONAL]` — verify before resetting `pcie1`!). |

#### 4.5.2 Outbound (`ranges`) & Inbound (`dma-ranges`) Translation Windows `[COMMUNITY-RE]` `[PROVISIONAL]`

| Controller | Direction | Source Space | Target Space | Size / Purpose |
| --- | --- | --- | --- | --- |
| `pcie1` (NVMe) | Outbound (32-bit MMIO) | CPU `0x1B_0000_0000..0x1B_FFFF_FFFB` | PCIe `0x00_0000_0000..0x00_FFFF_FFFB` (or `0x00_8000_0000`+; read DTB `ranges`) | Endpoint 32-bit BARs (NVMe BAR0) |
| `pcie1` (NVMe) | Outbound (64-bit MMIO) | CPU `0x18_0000_0000..0x1A_FFFF_FFFF` | PCIe `0x04_0000_0000` (read DTB `ranges`) | Endpoint 64-bit prefetchable BARs |
| `pcie1` (NVMe) | Inbound (DMA) | PCIe `0x10_0000_0000..0x1F_FFFF_FFFF` (or `0x00_0000_0000..0x0F_FFFF_FFFF`; **verify DTB `dma-ranges` & `RC_BAR2_CONFIG`!**) | CPU RAM `0x00_0000_0000..` | NVMe PRP/SGL & queue DMA |
| **`pcie2` (RP1)** | Outbound (32-bit MMIO) | CPU **`0x1F_0000_0000..0x1F_FFFF_FFFB`** | PCIe `0x00_0000_0000..` (RP1 BAR1 = `0x1F_0000_0000` 4 MiB) | **RP1 Peripherals, GEM, xHCI, MSI-X** |
| **`pcie2` (RP1)** | Outbound (64-bit MMIO) | CPU `0x1C_0000_0000..0x1E_FFFF_FFFF` | PCIe `0x04_0000_0000` (read DTB `ranges`) | Extended window |
| **`pcie2` (RP1)** | **Inbound (DMA)** | PCIe **`0x10_0000_0000..0x1F_FFFF_FFFF`** | CPU RAM **`0x00_0000_0000..0x0F_FFFF_FFFF`** | **RP1 DMA Offset `+0x10_0000_0000`** (64 GiB window) |

#### 4.5.3 What Pi 5 SPI EEPROM Pre-Configures vs OS Responsibilities `[VENDOR-DOC]` `[PROVISIONAL]`

- **`pcie2` (Internal x4 Link to RP1):**
  - **EEPROM pre-configures:** Trains the x4 Gen 2 link, sets Root Port bus numbers (`0 -> 1`), enumerates RP1 (`01:00.0`, VID `0x1DE4` / DID `0x0001`), programs outbound window (`0x1F_0000_0000` -> RP1 BAR1 4 MiB), programs inbound DMA window (`RC_BAR2` PCIe `0x10_0000_0000` -> CPU `0x0`), and enables `MSE | BME` in PCIe Command register.
  - **OS contract:** **Do NOT assert `PERST#` or reset `pcie2` during Day-1 bring-up** (resetting `pcie2` tears down RP1 clocks/clocks_main and breaks live peripherals). Instead: (1) verify `PCIE_MISC_PCIE_STATUS & 0x30 == 0x30`; (2) read `RC_BAR2_CONFIG_LO/HI` and `UBUS_BAR2_CONFIG_REMAP` (and DTB `dma-ranges`) to confirm the live inbound DMA offset (`+0x10_0000_0000`); (3) inspect RP1 config space via `EXT_CFG_INDEX = (1 << 20)` + `EXT_CFG_DATA` to read live BAR0/BAR1/BAR2 and configure MSI-X table entries pointing to `mip0` (`0x0000_00FF_FFFF_F000`).
- **`pcie1` (External x1 FFC for NVMe):**
  - **When booted from NVMe or `PCIE_PROBE=1` in EEPROM:** Link is typically already trained and NVMe endpoint (`01:00.0`) enumerated (`PCIE_MISC_PCIE_STATUS & 0x30 == 0x30`). OS can read existing BAR0 / outbound & inbound windows, enable `BME | MSE`, and attach MakepadOS's existing `os/core/src/nvme.rs` driver directly (applying the live `pcie1` inbound DMA offset read from `RC_BAR2_CONFIG` / DTB `dma-ranges`!).
  - **When booted from SD without `PCIE_PROBE=1`:** `pcie1` may be uninitialized (`DL_ACTIVE == 0`). Full cold bring-up requires deasserting `PERST#` (after `>= 100 ms` refclk settle), waiting for `DL_ACTIVE | PHYLINKUP`, configuring `CPU_2_PCIE_MEM_WIN0` + `RC_BAR2_CONFIG` + `UBUS_BAR2_CONFIG_REMAP`, setting Root Port Secondary/Subordinate Bus = `1` and Memory Base/Limit, assigning NVMe BAR0 inside `0x1B_0000_0000` (or `0x18_0000_0000`), and enabling `MSE | BME` (`[PROVISIONAL: confirm exact BCM2712 PERST# / reset register polarity on live hardware before cold-resetting pcie1]`).
  - **Interrupt choice for `pcie1` NVMe:** Use either `mip1` MSI-X (up to 8 vectors, `MsgAddr = 0xFF_FFFF_F000`, `MsgData = 8 + k`) OR the RC's built-in 32-vector `MSI_INTR2` (`+0x4500`, GIC SPI `224`) if more than 8 MSI vectors are needed or `mip1` overlaps another SPI in the live DTB.

---

### 4.6 Display Handoff & BCM2712 HVS (`SCALER6`) / HDMI Overview `[VENDOR-DOC]` `[COMMUNITY-RE]` `[PROVISIONAL]` `[UNKNOWN]`

- **Day-1 Linear Scanout (`simple-framebuffer`) `[VENDOR-DOC]` `[STANDARD]`:**
  - Read `/chosen/framebuffer@<addr>` (`compatible = "simple-framebuffer"`) from the live DTB.
  - Reserve `[phys_base, phys_base + size)` from the frame allocator.
  - Map the framebuffer either as `NormalNcDma` (`VA_DMA_BASE + phys_base`, write-combining / non-cacheable) or `KernelRw` (Write-Back) with mandatory `dc cvac` + `dsb sy` over every dirty rectangle / frame before scanout visibility.
  - Prefer `framebuffer_depth=32` + `framebuffer_ignore_alpha=1` in `config.txt` for 32-bit `Bgrx8888` (`x8r8g8b8`) matching Makepad's native pixel pipeline.
- **BCM2712 HVS (`SCALER6`, `0x10_7C58_0000`, size `0x1_A000`) Double-Buffering Overview `[COMMUNITY-RE]` `[PROVISIONAL]`:**
  - BCM2712 upgrades the VideoCore display compositor to Gen-6 HVS (`SCALER6`), which fetches per-channel **Display Lists (`dlist`)** describing active planes (source format, pitch, alpha, scaling, and physical framebuffer base address) and composites them into Pixel Valves feeding HDMI0 and HDMI1.
  - Channel status blocks expose live frame counter (`FRCNT`) and field state (`OFIELD`) for tear-free VSync pacing.
  - **Provisional Tear-Free Page Flip Concept:** Once live hardware registers at `0x10_7C58_0000` are dumped on an owned Pi 5 while EEPROM's `simple-framebuffer` is actively scanning out, Stage B can inspect the active channel's `dlist` pointer, locate the plane's source-address word, and swap between two page-aligned RAM framebuffers atomically on VSync (`FRCNT` increment) **without** reprogramming HDMI clocks or PHYs (`[PROVISIONAL]` — exact `SCALER6` channel register offsets and 40-bit plane pointer encoding MUST be confirmed by live hardware probe first!).
- **Explicit `[UNKNOWN]` Boundary (Out of Day-1 Scope):**
  - Full BCM2712 HDMI 2.1 controller, TMDS/FRL PHY PLLs, Pixel Valve timing generators, CEC, and HDMI audio infoframe registers have no public Broadcom TRM (`[UNKNOWN]`). Day-1 MakepadOS preserves the HDMI video mode established by SPI EEPROM and performs scanout via `simple-framebuffer` (upgrading to HVS6 page-flip only after live register verification).

---

## 5. Evidence & Hardware Verification Checklist

All `[PROVISIONAL]` and `[UNKNOWN]` items below must be logged on an owned Raspberry Pi 5 during initial Stage-B UART bring-up before locking drivers:

| Item | Tag | Live Verification Probe |
| --- | --- | --- |
| Live DTB `/memory`, `/reserved-memory`, `/axi` & `/soc` `ranges` / `dma-ranges` | `[PROVISIONAL]` | Dump parsed DTB banks, carveouts, and `ranges` for both C0 and D0 boards. |
| Exact `x0` value when booting with `os_check=0` + empty `device_tree=` | `[PROVISIONAL]` | Test bare FAT32 without `.dtb` on UART10; confirm standard MakepadOS path keeps stock `bcm2712-rpi-5-b.dtb`. |
| `UART10` clock (`44.2368 MHz` vs `48 MHz`) & EEPROM pre-init `IBRD`/`FBRD` | `[PROVISIONAL]` | Read `UARTIBRD`, `UARTFBRD`, `UARTLCR_H`, `UARTCR` on entry before modifying UART10. |
| Exact GIC-400 SPI numbers for `mip1` vs `v3d` & `ITLinesNumber` | `[PROVISIONAL]` | Print `GICD_TYPER` and DTB `interrupts` / `msi-ranges` for `mip0`, `mip1`, `v3d`, `sdio1`, `uart10`, `pcie1`, `pcie2`. |
| VideoCore Mailbox buffer PA range (`< 1 GiB` vs `< 4 GiB`) & `0x0003_8064` `tryboot` | `[PROVISIONAL]` | Issue `GET_BOARD_REV` (`0x0001_0002`), `GET_MAC` (`0x0001_0003`), `GET_TEMP` (`0x0003_0006`), and test `SET_REBOOT_FLAGS(1)` + `PSCI_SYSTEM_RESET` A/B failover. |
| `PSCI_SYSTEM_RESET2` (`0x8400_0012` / `0xC400_0012`) & `PM_RSTS` `tryboot` bit | `[PROVISIONAL]` | Query `PSCI_FEATURES(0x8400_0012)` and log `/chosen/bootloader/tryboot` + `PM_RSTS` across cold boot, watchdog reset, and `tryboot`. |
| `simple-framebuffer` format with `framebuffer_depth=32` | `[PROVISIONAL]` | Log `/chosen/framebuffer` `reg`, `width`, `height`, `stride`, `format` with HDMI monitor attached. |
| `pcie1` cold-reset `PERST#` offset & `RC_BAR2` inbound DMA offset on NVMe | `[PROVISIONAL]` | Read `PCIE_MISC_PCIE_STATUS`, `RC_BAR2_CONFIG_LO/HI`, `UBUS_BAR2_CONFIG_REMAP` on `pcie1` and `pcie2` from both SD boot and NVMe boot. |
| `SDHCI` base clock (`CAPABILITIES_0`) & 64-bit ADMA2 descriptor size (12 B vs 16 B) | `[PROVISIONAL]` | Read `HOST_VERSION`, `CAPABILITIES_0/1`, `HOST_CONTROL_2` at `0x10_00FF_F000`. |
| `HVS` (`SCALER6`) active display-list pointer & HDMI PHY/modeset | `[PROVISIONAL]` / `[UNKNOWN]` | Inspect `0x10_7C58_0000` read-only during active `simple-framebuffer` scanout before attempting page-flip; HDMI PHY remains out of scope for Day 1. |
