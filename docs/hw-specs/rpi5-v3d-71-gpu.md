# Raspberry Pi 5 (BCM2712) VideoCore VII (V3D 7.1) GPU Hardware Interface Specification

- **Target Silicon / GPU:** Broadcom BCM2712 (Raspberry Pi 5), VideoCore VII (`V3D 7.1`, `ver = 71`: `TVER = 7`, `REV = 1`), 1 core, 3 slices, 12 QPUs (4 QPUs/slice, 16-way SIMD each), up to 8 simultaneous color render targets, 40-bit physical addressing (`PA_WIDTH = 40`), 32-bit GPU virtual address space (`4 GiB`, 4 KiB pages) `[COMMUNITY-RE]`
- **Policy:** Clean-room Stage-A factual hardware specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). Contains **only** unprotectable hardware and interoperability facts (MMIO bases, register offsets, bitfields, interrupt assignments, state-transition invariants, cache/TLB flush protocols, tiling geometry, and command-list packet architecture). Zero third-party source code, zero copyleft/proprietary commentary, and zero vendor firmware or DTB dumps.
- **Permitted Sources:** Broadcom VideoCore architecture specifications (`[VENDOR-DOC]`), ARM GIC-400 and ARMv8-A architecture standards (`[SPEC]`), unprotectable public BCM2712 / V3D 7.1 hardware interface facts cross-checked against public Linux DRM V3D and BCM2712 device-tree hardware descriptions (`[COMMUNITY-RE]`), and bit-exact V3D 7.1 (`ver = 71`) packet/descriptor/enum hardware tables extracted from MIT-licensed public Mesa V3D packet XML definitions (`[MIT-REF-VERIFIED]`).
- **Provenance Tags (applied to every section and hardware claim):**
  - `[VENDOR-DOC]` — Official vendor architectural or datasheet documentation (Broadcom / ARM / Raspberry Pi).
  - `[SPEC]` — Open architectural standard (ARMv8-A memory ordering, GIC-400 SPI numbering, TBDR pipeline invariants).
  - `[COMMUNITY-RE]` — Unprotectable public hardware interface facts verified across public BCM2712 / V3D 7.1 hardware interface descriptions.
  - `[MIT-REF-VERIFIED]` — Unprotectable V3D 7.1 (`ver = 71`) binary wire opcodes, packet lengths, bitfield ranges, alignments, and numeric enum codes verified bit-exact against MIT-licensed public V3D packet schema definitions (`min_ver <= 71 <= max_ver`).
  - `[PROVISIONAL]` — Runtime/silicon behavior or formula inferred from architecture lineage; **must be confirmed on live BCM2712 hardware during Stage-B bring-up**.
  - `[UNKNOWN]` — Hardware encoding or behavior not yet verified (none remaining in CLE packets, descriptors, or core format enums).

---

## 0. Zero Vendor Firmware Redistribution Boundary & V3D 7.1 vs V3D 4.2 Delta Summary

### 0.1 Firmware & Boot Artifact Boundary `[VENDOR-DOC]` `[SPEC]`

- The Raspberry Pi 5 EEPROM bootloader and VideoCore start firmware remain exclusively on the user's own physical hardware (SPI EEPROM / boot partition) and are **never** bundled, mirrored, or committed to this repository.
- This specification covers direct bare-metal ARM64 (`AArch64`) MMIO programming of the V3D 7.1 GPU block, BCM2712 PM power/reset registers, and optional VideoCore Property Mailbox clock/power requests provided by the board's resident firmware.

### 0.2 Critical V3D 7.1 (BCM2712 / Pi 5) Differences vs V3D 4.2 (BCM2711 / Pi 4) & VC4 (V3D 2.1) `[COMMUNITY-RE]`

Stage-B implementers **MUST NOT** reuse V3D 4.2 (Pi 4) or VC4 (Pi 1–3) register offsets, interrupt bits, or packet/descriptor layouts verbatim. Every verified V3D 7.1 divergence is summarized below:

| Subsystem | V3D 4.2 (BCM2711 / Pi 4) | V3D 7.1 (BCM2712 / Pi 5) | Impact on Stage-B Driver |
|---|---|---|---|
| **MMIO Apertures** | `hub`, `core0`, `bridge` (legacy AXI bridge reset) | `hub` (`0x10_0200_0000`), `core0` (`0x10_0200_8000`), **`sms`** (`0x10_0203_0800`); **no `bridge` block** | Must use `SMS` + BCM2712 `PM` (`0x10_7d20_0000`) for reset; do not touch `0x10_0200_4000` |
| **PM / ASB Block** | `PM_GRAFX` + legacy `ASB_V3D_M/S_CTRL` | `brcm,bcm2712-pm` at `0x10_7d20_0000` (`PM_GRAFX` `+0x10c`, `PM_V3DRSTN` `BIT(6)`); **no legacy `asb`/`rpivid_asb`** | Use `PM_GRAFX` + `SMS_REE_CS` isolation/reset instead of legacy ASB |
| **Compute Topology** | 2 slices × 4 QPUs = 8 QPUs, 4 RTs max | **3 slices × 4 QPUs = 12 QPUs**, **8 RTs max**, native packed FP16 & 4×8 dot-product ALU ops | Tile sizing and MRT packets scale to 8 color attachments |
| **MMU PA Width** | Typically 36-bit (`PA_WIDTH = 6`) | **40-bit PA** (`PA_WIDTH = 10`, `30 + 10 = 40`), 28-bit PFN in PTE `[27:0]` | Supports full >4 GiB RAM without bounce buffers |
| **`V3D_MMUC_CONTROL_CLEAR`** | `BIT(3)` | **`BIT(11)`** | Never use `BIT(3)` on `ver >= 71` |
| **GMP Register Offsets** | Core `0x00800` (`STATUS`), `0x00804` (`CFG`), `0x00808` (`VIO_ADDR`) | Core **`0x00600`** (`STATUS`), **`0x00604`** (`CFG`), **`0x00608`** (`VIO_ADDR`) | Writing `0x00800+` on V3D 7.1 hits the wrong block |
| **GMP Violation IRQ** | Core `V3D_CTL_INT_STS` `BIT(5)` | **Moved to Hub `V3D_HUB_INT_STS` `BIT(6)` (`V3D_V7_HUB_INT_GMPV`)** | Core `BIT(5)` is now `PCTR` on V3D 7.1 |
| **Core IRQ Bits 5..7** | `BIT(5)=GMPV`, `BIT(6)=PCTR`, `BIT(7)=CSDDONE` | **`BIT(5)=PCTR`, `BIT(6)=CSDDONE`** | Mask/dispatch must use V3D 7.1 bit positions |
| **MMU Violation AXI IDs** | `v3d41` client ID table | **Dedicated V3D 7.1 AXI client ID ranges** (`L2T`, `CLE`, `PTB`, `PSE`, `CSD`, `TLB`, `MMU`, `TFU`, `GMP`) | Decode `V3D_MMU_VIO_ID` using V3D 7.1 table (§2.4) |
| **L2T Clean Erratum** | Requires pre-clean `L2TFLS` poll (`GFXH-1897`) | **Not required on `ver >= 71`** | Skip pre-clean wait (still poll `TMUWCF` and `L2TFLS` after write) |
| **Tile Binning Config (`code=120`)** | Encodes RT count, Max BPP, MSAA, double-buffer | Replaced those bits with explicit **`Log2 Tile Width` (`[10:8]`)** and **`Log2 Tile Height` (`[13:11]`)** (`0=8..3=64` px) `[MIT-REF-VERIFIED]` | Emit explicit log2 tile dimensions in `Tile Binning Mode Cfg` |
| **Tile Render Config (`code=121`)** | `sub-id=0` Common (Max BPP), `1` Color (4 RTs), `2` ZS Clear, `3..5` Clear Colors Part 1..3 | `sub-id=0` Common (**adds `Depth-buffer disable`, `Log2 Tile W/H`**), **`sub-id=1` ZS Clear**, **`sub-id=2..4` Render Target Part 1..3** (8 RTs, 5-bit `Render Target Type Clamp`, on-chip SRAM `Base Address` & `Stride`) `[MIT-REF-VERIFIED]` | Do not emit V3D 4.2 `sub-id` assignments or Color packet on V3D 7.1 |
| **Tile Clear (`code=25`)** | `Clear Tile Buffers` (2 B: 1 B payload flags) | **`Clear Render Targets` (1 B: 0-byte payload!)** `[MIT-REF-VERIFIED]` | Emitting a payload byte after opcode `25` desynchronizes the RCL parser! |
| **Clipper XY Scaling (`code=110`)** | Half-extents in **`1/256th`** of a pixel | Half-extents in **`1/64th`** of a pixel `[MIT-REF-VERIFIED]` | Using `* 256.0` on Pi 5 scales all geometry 4× too large! |
| **Cfg Bits (`code=96`) & Blend Cfg (`code=84`)** | `Cfg Bits` had Early-Z bits `[17:16]`; `Blend Cfg` had 4-bit RT mask `[27:24]` | `Cfg Bits` removes bits `[17:16]`, adds `Z Clipping mode [23:22]`, `Z Clamp [10]`, `Depth Bounds Test [5]`; `Blend Cfg` widens RT mask to **8 bits `[31:24]`** `[MIT-REF-VERIFIED]` | Use V3D 7.1 `Cfg Bits` and 8-bit `Blend Cfg` |
| **`GL Shader State Record`** | **36 bytes** (included 4 B default-attrib address at byte 8 & separate-VPM bits `[11:10]`) | **Shrank to 32 bytes** (default-attrib address & bits `[11:10]` removed, shifting FS/VS/CS code/uniform addresses down by 4 B; added `Never defer FEP depth writes` bit 20); **BCM2712 D0 (`7.1.10`)** adds `Draw Index` variant shifting bits `5..23` `[MIT-REF-VERIFIED]` | Use 32 B V3D 7.1 record (and detect C0/C1 vs D0 `7.1.10`!) |
| **`Texture Shader State`** | 24 B (`sRGB` bit 3, `Array Stride` at `[57:32]`) | **24 B** (`Transfer func [4:2]`, YCbCr `Cb`/`Cr` pointers `[189:138]`; **V3D 7.1.5+ adds `R/B swap` at bit 32** shifting `Array Stride` to `[56:33]`) `[MIT-REF-VERIFIED]` | Use 24 B V3D 7.1.5+ layout (`[56:33]` stride, bit 32 `R/B swap`) |
| **VC4 (V3D 2.1) Warning** | N/A | **Completely different packet opcodes and layouts from VC4** (e.g., VC4 `TILE_BINNING_MODE_CFG=112`, `STORE_TILE_BUFFER_GENERAL=28`, `Disable VG-Mask` do NOT apply; V3D 7.1 uses `120`, `29`, `30`, `13`) `[MIT-REF-VERIFIED]` | Never reference 2013 VideoCore IV PRM packet opcodes for V3D 7.1 |

---

## 1. V3D 7.1 Hardware Topology, MMIO Apertures, Power & Reset

### 1.1 MMIO Apertures & GIC-400 Interrupt Assignments (`brcm,2712-v3d`) `[COMMUNITY-RE]`

On BCM2712, the `soc` bus maps peripheral addresses `0x7c00_0000..0x7fff_ffff` to CPU 40-bit physical addresses `0x10_7c00_0000..0x10_7fff_ffff` (`ranges = <0x7c000000 0x10 0x7c000000 0x04000000>`), while the V3D 7.1 subsystem sits directly in the `0x10_0200_0000` 40-bit MMIO window (`Device-nGnRnE` strongly ordered uncached mapping required on ARM64 `[SPEC]`):

| Block / DT Name | Compatible / Role | 40-bit CPU Physical Base | Aperture Size | Notes |
|---|---|---:|---:|---|
| **`hub`** | `brcm,2712-v3d` `reg[0]` | `0x10_0200_0000` | `0x4000` (16 KiB) | Shared Hub control, IDENT, Hub IRQs, MMUC, MMU, TFU `[COMMUNITY-RE]` |
| **`core0`** | `brcm,2712-v3d` `reg[1]` | `0x10_0200_8000` | `0x6000` (24 KiB) | Core 0 IDENT, Core IRQs, Cache CTL, CLE (`CT0`/`CT1`), PTB, GMP, CSD, PCTR `[COMMUNITY-RE]` |
| **`sms`** | `brcm,2712-v3d` `reg[2]` | `0x10_0203_0800` | `0x0700` (1792 B) | Secure Memory System / System State Manager (`REE_CS`, `TEE_CS`) for reset isolation `[COMMUNITY-RE]` |
| **`pm`** | `brcm,bcm2712-pm` | `0x10_7d20_0000` | `0x0308` (776 B) | Power Management & Reset (`PM_GRAFX` at `+0x10c`, `PM_PASSWORD = 0x5a00_0000`) `[COMMUNITY-RE]` |

> **No `bridge` Aperture on BCM2712 `[COMMUNITY-RE]`:** Unlike BCM2711 / V3D 4.2, `brcm,2712-v3d` does **not** expose a `bridge` MMIO window (e.g. `0x10_0200_4000`). Do not access unmapped bridge registers on Pi 5; reset is controlled exclusively through `sms` (`0x10_0203_0800`) and `pm` (`0x10_7d20_0000`).

#### GIC-400 Interrupt Assignments `[COMMUNITY-RE]` `[SPEC]`

| Line | DT `interrupts` Entry | GIC-400 INTID (`SPI + 32`) | Trigger | Sources Covered |
|---|---|---:|---|---|
| **`hub` IRQ** | `GIC_SPI 250` | `282` | Level-High | MMU faults (`CAP`, `PTI`, `WRV`), V3D 7.1 `GMPV` (`BIT(6)`), `TFUC`, `TFUF`, `MSO` |
| **`core0` IRQ** | `GIC_SPI 249` | `281` | Level-High | `FRDONE` (`BIT(0)`), `FLDONE` (`BIT(1)`), `OUTOMEM` (`BIT(2)`), `SPILLUSE`, `TRFB`, `PCTR` (`BIT(5)`), `CSDDONE` (`BIT(6)`), QPU |

*(Note: Verify `v3d` `interrupts` against the live Pi 5 FDT at boot `[PROVISIONAL]`, as some BCM2712 DT revisions also list `mip1` in the `247..254` SPI range; see companion [rpi5-bcm2712-soc.md](rpi5-bcm2712-soc.md).)*

---

### 1.2 Power-On, Clock Enable & Soft-Reset Sequence `[COMMUNITY-RE]`

#### A. Power Domain & Clock Prerequisites
1. **Power Domain (`BCM2835_POWER_DOMAIN_GRAFX_V3D`) via `pm` (`0x10_7d20_0000`) `[COMMUNITY-RE]`:**
   - Every write to `PM` registers **must** OR in the 8-bit password prefix **`PM_PASSWORD = 0x5a00_0000`** (`bits [31:24]`).
   - Register **`PM_GRAFX`** at `pm_base + 0x10c`:
     | Bit | Mask | Field | Semantics |
     |---:|---:|---|---|
     | `0` | `0x0000_0001` | `PM_POWUP` | Power-up request (`1` = request power on) |
     | `1` | `0x0000_0002` | `PM_POWOK` | Power-up OK status (poll until `1` after setting `PM_POWUP`) |
     | `2` | `0x0000_0004` | `PM_ISPOW` | Power-domain isolation (`0` = de-assert isolation once powered) |
     | `3` | `0x0000_0008` | `PM_MEMREP` | Memory repair control/status |
     | `4` | `0x0000_0010` | `PM_MRDONE` | Memory repair done status |
     | `5` | `0x0000_0020` | `PM_ISFUNC` | Functional isolation status |
     | `6` | `0x0000_0040` | `PM_V3DRSTN` | Active-low V3D reset (`0` = held in reset, `1` = released from reset) |
   - **Power-On Flow:**
     1. Read `PM_GRAFX`; if `(val & PM_POWOK) == 0`, write `PM_PASSWORD | val | PM_POWUP` and poll until `(PM_GRAFX & PM_POWOK) != 0`.
     2. Clear isolation (`PM_ISPOW`) while preserving `PM_POWUP` (write `PM_PASSWORD | (val & ~PM_ISPOW)`).
     3. De-assert reset by setting `PM_V3DRSTN` (`BIT(6)`): write `PM_PASSWORD | val | PM_V3DRSTN`.
     - *(Note: On BCM2712, firmware may already hand off `PM_GRAFX` powered up or gated; read `PM_GRAFX` first. Legacy `ASB_V3D_M/S_CTRL` steps from BCM2835/2711 do not apply on `brcm,bcm2712-pm` `[COMMUNITY-RE]`, `[PROVISIONAL]` confirm exact `PM_MEMREP`/`PM_ISFUNC` reset-default state on live Pi 5 hardware.)*
2. **V3D Clock Enable via VideoCore Property Mailbox `[COMMUNITY-RE]` `[PROVISIONAL]`:**
   - Ensure the V3D clock is enabled and rated (stock 800 MHz nominal, up to 910–960 MHz boost on BCM2712) before accessing `hub`/`core0` MMIO (unclocked MMIO reads return `0xdead_beef` or trigger SError).
   - Property Mailbox Tag `0x0003_8002` (`SET_CLOCK_RATE`) / `0x0003_8001` (`SET_CLOCK_STATE`), **Clock ID = `5` (`V3D`)** `[COMMUNITY-RE]`, `[PROVISIONAL]` confirm clock ID `5` and minimum/maximum rate query (`0x0003_0007` / `0x0003_0004`) on live Pi 5 EEPROM firmware.

#### B. V3D 7.1 SMS Registers (`0x10_0203_0800`) & Full GPU Soft-Reset Sequence `[COMMUNITY-RE]`

| Offset | Name | Width | Bitfields |
|---:|---|---:|---|
| `+0x00000` | `V3D_SMS_REE_CS` | 32 | Rich Execution Environment Control/Status (used by OS/bare-metal kernel) |
| `+0x00400` | `V3D_SMS_TEE_CS` | 32 | Trusted Execution Environment Control/Status |

`V3D_SMS_REE_CS` / `V3D_SMS_TEE_CS` Bitfields `[COMMUNITY-RE]`:
- `BITS[3:0]`: `V3D_SMS_STATE` (`shift = 0`, `mask = 0xf`):
  - Write `0x4` to initiate SMS reset isolation.
  - Observed busy states during reset: `0xa` = `V3D_SMS_ISOLATING_FOR_RESET`, `0xb` = `V3D_SMS_RESETTING`.
- `BIT(19)`: `CLEAR_OUR_MODE_EXIT`, `BIT(20)`: `OUR_MODE_EXIT`, `BIT(21)`: `THEIR_MODE_ENTER`, `BIT(22)`: `THEIR_MODE_EXIT`
- `BIT(23)`: `CLEAR_SVP_MODE_ENTER`, `BIT(24)`: `SVP_MODE_ENTER`, `BIT(25)`: `CLEAR_SVP_MODE_EXIT`, `BIT(26)`: `SVP_MODE_EXIT`
- `BIT(27)`: `CLEAR_LOCK`, `BIT(28)`: `LOCK`, `BIT(29)`: `CLEAR_POWER_OFF`, `BIT(30)`: `POWER_OFF`, `BIT(31)`: `INTERRUPT`

**Mandatory V3D 7.1 Soft-Reset Sequence (for init and hang recovery) `[COMMUNITY-RE]`:**
1. **Quiesce AXI via Core 0 GMP (if GPU was active):**
   - Write `V3D_GMP_CFG` (`core0 + 0x00604`) = `V3D_GMP_CFG_STOP_REQ` (`BIT(1)` = `0x2`).
   - Poll `V3D_GMP_STATUS` (`core0 + 0x00600`) up to 100 ms until `(status & (0x7f << 24 | 0x7f << 16 | BIT(3))) == 0` (`WR_COUNT == 0 && RD_COUNT == 0 && CFG_BUSY == 0`).
2. **Isolate & Reset SMS (`ver >= 71` mandatory):**
   - Write `V3D_SMS_REE_CS` (`sms + 0x00000`) = `0x4` (`V3D_SMS_STATE = 0x4`).
   - Poll `V3D_SMS_REE_CS & 0xf` up to 100 ms until `state != 0xa` (`ISOLATING_FOR_RESET`) **and** `state != 0xb` (`RESETTING`).
3. **Pulse `BCM2835_RESET_V3D` (`PM_V3DRSTN`):**
   - Read `PM_GRAFX` (`pm + 0x10c`); write `PM_PASSWORD | (val & ~PM_V3DRSTN)` (assert reset low), wait briefly (`>= 10 us` `[PROVISIONAL]`), then write `PM_PASSWORD | val | PM_V3DRSTN` (release reset high).
4. **Re-initialize baseline HW state:**
   - Initialize Core 0 (`V3D_CTL_L2TFLSTA = 0`, `V3D_CTL_L2TFLEND = 0xffff_ffff`), program MMU page table & flush TLB (§2), and unmask Hub/Core interrupts (§3.2).

---

### 1.3 Hub & Core 0 Identification Registers (`HUB_IDENT0..3`, `CORE_IDENT0..2`) `[COMMUNITY-RE]`

#### Hub Base (`0x10_0200_0000`)

| Offset | Register | Bitfields & Expected V3D 7.1 (BCM2712) Values |
|---:|---|---|
| `+0x00000` | `V3D_HUB_AXICFG` | AXI bus configuration `[COMMUNITY-RE]` |
| `+0x00004` | `V3D_HUB_UIFCFG` | UIF tiling configuration (read/bootstrap config) `[COMMUNITY-RE]` |
| `+0x00008` | `V3D_HUB_IDENT0` | Magic ASCII signature **`0x4255_4856`** (`"VHUB"` little-endian) `[COMMUNITY-RE]` |
| `+0x0000c` | `V3D_HUB_IDENT1` | `[3:0]` `TVER` = **`7`**; `[7:4]` `REV` = **`1`** (`ver = TVER * 10 + REV = 71`); `[11:8]` `NCORES` = **`1`**; `[15:12]` `NHOSTS`; `[16]` `WITH_L3C` = **`0`**; `[17]` `WITH_TFU`; `[18]` `WITH_TSY`; `[19]` `WITH_MSO` `[COMMUNITY-RE]` |
| `+0x00010` | `V3D_HUB_IDENT2` | `[7:0]` `L3C_NKB` = **`0`** (no L3C on BCM2712); `[8]` `WITH_MMU` = **`1`** `[COMMUNITY-RE]` |
| `+0x00014` | `V3D_HUB_IDENT3` | `[7:0]` `IPIDX`; `[15:8]` `IPREV` (minor silicon stepping) `[COMMUNITY-RE]` |

#### Core 0 Base (`0x10_0200_8000`)

| Offset | Register | Bitfields & Expected V3D 7.1 (BCM2712) Values |
|---:|---|---|
| `+0x00000` | `V3D_CTL_IDENT0` | `[23:0]` ASCII `"V3D"` (`0x443356` little-endian); `[31:24]` `VER` (`V3D_IDENT0_VER`) `[COMMUNITY-RE]` *(confirm exact `VER` byte on live BCM2712 `[PROVISIONAL]`; canonical version check is `HUB_IDENT1.TVER * 10 + HUB_IDENT1.REV == 71`)* |
| `+0x00004` | `V3D_CTL_IDENT1` | `[3:0]` `REV`; `[7:4]` `NSLC` = **`3`** (slices); `[11:8]` `QUPS` = **`4`** (**QPUs per slice**; total QPUs = `NSLC * QUPS = 12`); `[15:12]` `NTMU` (TMUs per slice; total TMUs = `NSLC * NTMU` `[PROVISIONAL]` expected `1/slice = 3`); `[23:16]` `NSEM` (semaphores); `[31:28]` `VPM_SIZE` (multiples of 1 KiB) `[COMMUNITY-RE]` |
| `+0x00008` | `V3D_CTL_IDENT2` | `[28]` `BCG_INT` (coherent L2/BCG interrupt capability flag) `[COMMUNITY-RE]` |
| `+0x00018` | `V3D_CTL_MISCCFG` | `[0]` `OVRTMUOUT` (only set on `ver < 41`; leave `0` on V3D 7.1); `[3:1]` `QRMAXCNT` `[COMMUNITY-RE]` |

---

## 2. V3D 7.1 MMU, Cache Flush Sequences & GMP

### 2.1 MMU Geometry & Flat 1-Level Page Table `[COMMUNITY-RE]`

- **Page Size:** `4 KiB` (`V3D_MMU_PAGE_SHIFT = 12`, `PAGE_SIZE = 0x1000`).
- **Virtual Address Space:** `va_width = 30 + V3D_MMU_DEBUG_INFO.VA_WIDTH[7:4]` = **32 bits (`4 GiB`)** (`VA_WIDTH = 2`).
- **Physical Address Space:** `pa_width = 30 + V3D_MMU_DEBUG_INFO.PA_WIDTH[11:8]` = **40 bits (`1 TiB`)** (`PA_WIDTH = 10` on BCM2712).
- **Page Table Layout:** Single-level flat array of `2^(32 - 12) = 1,048,576` (`1M`) 32-bit little-endian PTEs = **exact size `4 MiB` (`4096 * 1024 = 0x40_0000` bytes)**, physically contiguous and `4 KiB`-aligned, mapped Normal-NC or cache-cleaned (`dc cvac` + `dsb sy`) before TLB invalidation.
- **Address 0 Guard:** Keep VA page `0` (`0x0000_0000..0x0000_0fff`) **invalid** (`PTE = 0`) so null pointers in command lists or shader descriptors immediately raise `MMU_PTI` rather than silently corrupting RAM.

### 2.2 32-Bit Page Table Entry (PTE) Format `[COMMUNITY-RE]`

| Bits | Name | Semantics |
|---:|---|---|
| `31` | `V3D_PTE_SUPERPAGE` | `0` for standard 4 KiB page mapping; `1` enables superpage coalescing (`[PROVISIONAL]` leave `0` for 4 KiB pages) |
| `30` | Reserved | Must be `0` |
| `29` | `V3D_PTE_WRITEABLE` | `1` = GPU read/write permitted; `0` = GPU read-only (writes trigger `MMU_WRV`) |
| `28` | `V3D_PTE_VALID` | `1` = valid mapping; `0` = invalid PTE (access triggers `MMU_PTI` or redirects to `ILLEGAL_ADDR`) |
| `27:0` | `PFN` | Physical page frame number: `phys_addr >> 12` (28-bit PFN × 4 KiB = full **40-bit PA** `[39:12]`) |

> **No PTE Cacheable Bit `[COMMUNITY-RE]`:** Unlike ARM LPAE descriptors, V3D PTEs do **not** encode memory cacheability attributes. GPU L2T/slice caching is controlled internally by V3D hardware pipelines; CPU/GPU coherency relies on ARM64 cache maintenance (`dc cvac` / `dc civac` + `dsb sy` or Normal-NC DMA memory) paired with V3D L2T/slice flushes (§2.5).

### 2.3 Hub MMUC & MMU Registers (`0x10_0200_0000`) `[COMMUNITY-RE]`

| Offset | Register | Width | Bitfields & Semantics |
|---:|---|---:|---|
| `+0x01000` | `V3D_MMUC_CONTROL` | 32 | `BIT(0)` `ENABLE`; `BIT(1)` `FLUSH` (write `1` to flush MMU cache); `BIT(2)` `FLUSHING` (RO busy); **`BIT(11)` `CLEAR` on V3D 7.1** *(was `BIT(3)` on `ver < 71`; not required in standard `flush_all`)* |
| `+0x01200` | `V3D_MMU_CTL` | 32 | `BIT(0)` `ENABLE`; `BIT(1)` `TLB_STATS_ENABLE`; `BIT(2)` `TLB_CLEAR` (write `1` to invalidate TLB); `BIT(3)` `TLB_STATS_CLEAR`; `BIT(7)` `TLB_CLEARING` (RO busy); `BIT(9)` `WRITE_VIOLATION_EXCEPTION`; `BIT(10)` `WRITE_VIOLATION_INT`; `BIT(11)` `WRITE_VIOLATION_ABORT`; `BIT(12)` `WRITE_VIOLATION`; `BIT(16)` `PT_INVALID_ENABLE`; `BIT(17)` `PT_INVALID_EXCEPTION`; `BIT(18)` `PT_INVALID_INT`; `BIT(19)` `PT_INVALID_ABORT`; `BIT(20)` `PT_INVALID`; `BIT(24)` `CAP_EXCEEDED_EXCEPTION`; `BIT(25)` `CAP_EXCEEDED_INT`; `BIT(26)` `CAP_EXCEEDED_ABORT`; `BIT(27)` `CAP_EXCEEDED` |
| `+0x01204` | `V3D_MMU_PT_PA_BASE` | 32 | `pt_phys_addr >> 12` (28-bit PFN of the 4 MiB flat page table) |
| `+0x01208` | `V3D_MMU_HIT` | 32 | TLB hit counter (when `TLB_STATS_ENABLE = 1`) |
| `+0x0120c` | `V3D_MMU_MISSES` | 32 | TLB miss counter |
| `+0x01210` | `V3D_MMU_STALLS` | 32 | TLB stall counter |
| `+0x01214` | `V3D_MMU_ADDR_CAP` | 32 | `BIT(31)` `ENABLE`; `BITS[11:0]` `MPAGE` (max page cap boundary) |
| `+0x01218` | `V3D_MMU_SHOOT_DOWN` | 32 | `BITS[27:0]` `PAGE` (target VA page); `BIT(28)` `SHOOT` (trigger single-page shootdown); `BIT(29)` `SHOOTING` (RO busy) |
| `+0x0121c` | `V3D_MMU_BYPASS_START` | 32 | Start address of MMU translation bypass range |
| `+0x01220` | `V3D_MMU_BYPASS_END` | 32 | End address of MMU translation bypass range |
| `+0x0122c` | `V3D_MMU_VIO_ID` | 32 | AXI client ID of the faulting unit (see §2.4 V3D 7.1 table) |
| `+0x01230` | `V3D_MMU_ILLEGAL_ADDR` | 32 | `BIT(31)` `ENABLE`; fallback PA payload when invalid PTE redirection is enabled |
| `+0x01234` | `V3D_MMU_VIO_ADDR` | 32 | Faulting GPU VA (`full_va = (val as u64) << (va_width - 32)`) |
| `+0x01238` | `V3D_MMU_DEBUG_INFO` | 32 | `BITS[3:0]` `VERSION`; `BITS[7:4]` `VA_WIDTH` (`va_width = 30 + val`); `BITS[11:8]` `PA_WIDTH` (`pa_width = 30 + val`, expected `10` = 40-bit PA) |

### 2.4 V3D 7.1 MMU Violation AXI Client IDs (`V3D_MMU_VIO_ID`) `[COMMUNITY-RE]`

When Hub IRQ bits `MMU_WRV`, `MMU_PTI`, or `MMU_CAP` fire, read `V3D_MMU_VIO_ID` (`hub + 0x0122c`) and match against the V3D 7.1 half-open ranges `[start, end)`:

| `VIO_ID` Range (`[start, end)`) | Hardware Client | Role |
|---|---|---|
| `0x00 .. 0x30` | **`L2T`** | L2 Texture / General Data Cache |
| `0x30 .. 0x38` | **`CLE`** | Command List Executor (`CT0`/`CT1` fetch) |
| `0x38 .. 0x39` | **`PTB`** | Primitive Tile Binner (tile alloc / TSDA) |
| `0x39 .. 0x3A` | **`PSE`** | Primitive Setup Engine |
| `0x3A .. 0x3B` | **`CSD`** | Compute Shader Dispatch |
| `0x40 .. 0x60` | **`TLB`** | Tile Buffer (load/store tile memory) |
| `0x60 .. 0x70` | **`MMU`** | MMU Page Table Walker |
| `0x7C .. 0x7E` | **`TFU`** | Texture Formatting Unit |
| `0x7F .. 0x80` | **`GMP`** | General Memory Protection |

### 2.5 MMU Initialization, TLB Invalidation & Cache Flush Protocols `[COMMUNITY-RE]`

#### A. Initial Page-Table Setup (`set_page_table`)
1. Allocate zeroed, `4 KiB`-aligned, physically contiguous `4 MiB` page table (`1,048,576 × u32`). Ensure CPU visibility to DRAM (`dsb sy` + `dc cvac` if cached).
2. Write `V3D_MMU_PT_PA_BASE` (`hub + 0x01204`) = `(pt_pa >> 12) as u32`.
3. Write `V3D_MMU_CTL` (`hub + 0x01200`) = `ENABLE | PT_INVALID_ENABLE | PT_INVALID_ABORT | PT_INVALID_INT | WRITE_VIOLATION_ABORT | WRITE_VIOLATION_INT | CAP_EXCEEDED_ABORT | CAP_EXCEEDED_INT` (at minimum `ENABLE | PT_INVALID_ENABLE | WRITE_VIOLATION_ABORT` = `0x0001_0801`; enabling the `*_INT` and `*_ABORT` bits ensures clean fault reporting via Hub IRQ SPI 250).
4. Execute **Full TLB + MMUC Flush** (below).

#### B. Full TLB & MMUC Flush Sequence (mandatory after inserting/removing PTEs)
1. Ensure CPU writes to the 4 MiB page table have reached Point of Coherency (`dc cvac` over modified PTE cachelines if CPU-cached, followed by `dsb sy`).
2. Poll `V3D_MMU_CTL` (`hub + 0x01200`) up to 100 ms until `(val & BIT(7) /* TLB_CLEARING */) == 0`.
3. Write `V3D_MMU_CTL` = `V3D_MMU_CTL | BIT(2)` (`TLB_CLEAR`).
4. Write `V3D_MMUC_CONTROL` (`hub + 0x01000`) = `BIT(1) | BIT(0)` (`FLUSH | ENABLE`).
5. Poll `V3D_MMU_CTL` up to 100 ms until `(val & BIT(7) /* TLB_CLEARING */) == 0`.
6. Poll `V3D_MMUC_CONTROL` up to 100 ms until `(val & BIT(2) /* FLUSHING */) == 0`.
- *(Optional single-page shootdown via `V3D_MMU_SHOOT_DOWN`: write `SHOOT (BIT(28)) | (va >> 12)` and poll `!(SHOOT_DOWN & SHOOTING (BIT(29)))`; full flush above is safe and simple for batch map updates.)*

#### C. Core 0 Cache Flush & Clean Registers (`0x10_0200_8000`)

| Offset | Register | Bitfields & V3D 7.1 Behavior |
|---:|---|---|
| `+0x00020` | `V3D_CTL_L2CACTL` | `BIT(0)` `L2CENA`, `BIT(1)` `L2CDIS`, `BIT(2)` `L2CCLR`. **NO-OP on `ver >= 33` (including V3D 7.1) — DO NOT WRITE on BCM2712.** |
| `+0x00024` | `V3D_CTL_SLCACTL` | Slice L1 cache invalidation: `BITS[3:0]` `ICC` (instruction), `BITS[11:8]` `UCC` (uniform), `BITS[19:16]` `TDCCS` (TMU data), `BITS[27:24]` `TVCCS` (TMU vertex/varying). Write **`0x0f0f_0f0f`** to invalidate all slice caches. |
| `+0x00030` | `V3D_CTL_L2TCACTL` | `BIT(0)` `L2TFLS` (write `1` to start L2T flush/clear/clean; poll until `0`); `BITS[2:1]` `FLM` flush mode: **`0` = `FLM_FLUSH`** (invalidate cachelines), **`1` = `FLM_CLEAR`** (drop lines without writeback), **`2` = `FLM_CLEAN`** (write dirty lines back to DRAM, mark clean); `BIT(8)` `TMUWCF` (write `1` to flush TMU write combiner; poll until `0`). |
| `+0x00034` | `V3D_CTL_L2TFLSTA` | L2T flush start address range; set to **`0x0000_0000`** once at core init for full-cache flushes. |
| `+0x00038` | `V3D_CTL_L2TFLEND` | L2T flush end address range; set to **`0xffff_ffff`** once at core init for full-cache flushes. |

**Exact V3D 7.1 Cache Sequences `[COMMUNITY-RE]`:**
- **Invalidate before GPU job (`invalidate_caches`):**
  1. Write `V3D_CTL_SLCACTL` = `0x0f0f_0f0f`.
  2. Flush L1 TMU write combiner: write `V3D_CTL_L2TCACTL` = `BIT(8)` (`TMUWCF`); poll `!(L2TCACTL & BIT(8))` (100 ms).
  3. Flush L2T: write `V3D_CTL_L2TCACTL` = `BIT(0) | (0 << 1)` (`L2TFLS | FLM_FLUSH`); poll `!(L2TCACTL & BIT(0))` (100 ms).
- **Clean after GPU job / before CPU or Display HVS scanout (`clean_caches`):**
  1. *(V3D 7.1 skips the pre-clean `GFXH-1897` wait required on `ver < 71`.)*
  2. Write `V3D_CTL_L2TCACTL` = `BIT(8)` (`TMUWCF`); poll `!(L2TCACTL & BIT(8))` (100 ms).
  3. Write `V3D_CTL_L2TCACTL` = `BIT(0) | (2 << 1)` (`L2TFLS | FLM_CLEAN` = `0x5`); poll `!(L2TCACTL & BIT(0))` (100 ms).
  - *(Serialize `clean_caches` so two cleans never overlap on `L2TCACTL`.)*

### 2.6 GMP (General Memory Protection) on V3D 7.1 `[COMMUNITY-RE]`

> **CRITICAL V3D 7.1 RELOCATION:** Core GMP registers moved from `0x00800+` (V3D 4.2) to **`0x00600+`** on V3D 7.1, and the GMP violation IRQ moved from Core `BIT(5)` to Hub `BIT(6)`.

| Core 0 Offset (`ver >= 71`) | Legacy Offset (`ver < 71`) | Register | Bitfields |
|---:|---:|---|---|
| **`+0x00600`** | `+0x00800` | `V3D_GMP_STATUS` | `BIT(0)` `VIO`; `BIT(1)` `INVPROT`; `BIT(2)` `CNTOVF`; `BIT(3)` `CFG_BUSY`; `BIT(4)` `RD_ACTIVE`; `BIT(5)` `WR_ACTIVE`; `BITS[22:16]` `RD_COUNT`; `BITS[30:24]` `WR_COUNT`; `BIT(31)` `GMPRST` |
| **`+0x00604`** | `+0x00804` | `V3D_GMP_CFG` | `BIT(0)` `PROT_ENABLE` (`0` = disabled / allow all GPU accesses); `BIT(1)` `STOP_REQ` (quiesce AXI before reset); `BIT(3)` `LBURSTEN` |
| **`+0x00608`** | `+0x00808` | `V3D_GMP_VIO_ADDR` | Faulting address on GMP violation |

**Minimal Bare-Metal GMP Setup:** After reset, `V3D_GMP_CFG.PROT_ENABLE` (`BIT(0)`) is `0` (memory protection disabled, all MMU-mapped accesses permitted). Explicitly verify `(V3D_GMP_CFG & 1) == 0` (or write `0` to `V3D_GMP_CFG`) during init so GPU memory accesses are never blocked by stale GMP state.

---

## 3. Command List Executor (CLE) & Interrupt Architecture

### 3.1 Core 0 CLE & PTB Registers (`0x10_0200_8000`) `[COMMUNITY-RE]`

| Offset | Register | Role | Notes |
|---:|---|---|---|
| `+0x00100` | `V3D_CLE_CT0CS` | Thread 0 (Binner) Control & Status | Diagnostic readback; legacy bits `[PROVISIONAL]`: `BIT(0)` `CTMODE`, `BIT(3)` `CTERR`, `BIT(4)` `CTSUBS`, `BIT(5)` `CTRUN`, `BIT(15)` `CTRSTA` `[VENDOR-DOC]` |
| `+0x00104` | `V3D_CLE_CT1CS` | Thread 1 (Renderer) Control & Status | Same status layout as `CT0CS` `[PROVISIONAL]` |
| `+0x00108` | `V3D_CLE_CT0EA` | Thread 0 Current End Address | Live CLE hardware end pointer (RO diagnostic when using Queue regs) |
| `+0x0010c` | `V3D_CLE_CT1EA` | Thread 1 Current End Address | Live CLE hardware end pointer |
| `+0x00110` | `V3D_CLE_CT0CA` | Thread 0 Current Execution Address | Live CLE instruction pointer (essential for hang debugging!) |
| `+0x00114` | `V3D_CLE_CT1CA` | Thread 1 Current Execution Address | Live CLE instruction pointer |
| `+0x00134` | `V3D_CLE_BFC` | Binning Flush Count | Increments when BCL completes `FLUSH` (`INT_FLDONE`) |
| `+0x00138` | `V3D_CLE_RFC` | Render Frame Count | Increments when RCL completes `END_OF_RENDERING` (`INT_FRDONE`) |
| `+0x0015c` | `V3D_CLE_CT0QTS` | Thread 0 Queue Tile State Address | `BIT(1)` = **`V3D_CLE_CT0QTS_ENABLE`** (`0x2`); write `ENABLE \| tsda_gpu_va` (`tsda_gpu_va` must be aligned so bit 1 is free — 256 B / 4 KiB aligned) |
| `+0x00160` | `V3D_CLE_CT0QBA` | Thread 0 Queue Base Address | 32-bit GPU VA of BCL start |
| `+0x00164` | `V3D_CLE_CT1QBA` | Thread 1 Queue Base Address | 32-bit GPU VA of RCL start |
| `+0x00168` | `V3D_CLE_CT0QEA` | Thread 0 Queue End Address | 32-bit GPU VA of BCL end (**writing `CT0QEA` launches the binning job!**) |
| `+0x0016c` | `V3D_CLE_CT1QEA` | Thread 1 Queue End Address | 32-bit GPU VA of RCL end (**writing `CT1QEA` launches the render job!**) |
| `+0x00170` | `V3D_CLE_CT0QMA` | Thread 0 Queue Memory Address | 32-bit GPU VA of Tile Allocation buffer |
| `+0x00174` | `V3D_CLE_CT0QMS` | Thread 0 Queue Memory Size | Byte size of Tile Allocation buffer |
| `+0x00300` | `V3D_PTB_BPCA` | PTB Current Binning Pool Address | Live binner allocation cursor (RO diagnostic) |
| `+0x00304` | `V3D_PTB_BPCS` | PTB Current Binning Pool Size | Live remaining pool bytes (RO diagnostic) |
| `+0x00308` | `V3D_PTB_BPOA` | PTB Overflow Pool Address | Write GPU VA of newly allocated overflow chunk on `INT_OUTOMEM` |
| `+0x0030c` | `V3D_PTB_BPOS` | PTB Overflow Pool Size | Write byte size of **ONLY that single overflow chunk** (**writing `BPOS` resumes the stalled binner!**) |

> **Submission Ordering Invariants `[COMMUNITY-RE]`:**
> 1. **Binning (CT0):** Write `CT0QMA`, `CT0QMS`, `CT0QTS` (`V3D_CLE_CT0QTS_ENABLE | qts_va`), `CT0QBA`, and **LAST** `CT0QEA` (kicks execution). Note: no standalone `CT0QPURGE` register exists; to abort/reset a wedged CLE queue, run the full SMS + PM reset sequence (§1.2.B).
> 2. **Rendering (CT1):** Write `CT1QBA`, and **LAST** `CT1QEA` (kicks execution).
> 3. **OOM Overflow Safety Invariant (`INT_OUTOMEM`):** Always write `BPOA` **before** `BPOS`, and write **strictly the size of the individual overflow chunk** to `BPOS` (never the total size of a larger multi-slot pool — overstating `BPOS` allows PTB DMA to overwrite adjacent GPU allocations).

---

### 3.2 Hub & Core Interrupt Registers & V3D 7.1 Bit Map `[COMMUNITY-RE]`

Both Hub (`0x10_0200_0000`) and Core 0 (`0x10_0200_8000`) share identical interrupt register offsets:

| Offset | Hub Register | Core 0 Register | Semantics |
|---:|---|---|---|
| `+0x00050` | `V3D_HUB_INT_STS` | `V3D_CTL_INT_STS` | Raw pending interrupt status (RO) |
| `+0x00054` | `V3D_HUB_INT_SET` | `V3D_CTL_INT_SET` | Write `1` to force-set interrupt bits (test/SW) |
| `+0x00058` | `V3D_HUB_INT_CLR` | `V3D_CTL_INT_CLR` | Write `1` to acknowledge/clear pending bits (W1C) |
| `+0x0005c` | `V3D_HUB_INT_MSK_STS` | `V3D_CTL_INT_MSK_STS` | Current interrupt mask (`1` = masked/disabled, `0` = enabled) |
| `+0x00060` | `V3D_HUB_INT_MSK_SET` | `V3D_CTL_INT_MSK_SET` | Write `1` to mask (disable) interrupt sources |
| `+0x00064` | `V3D_HUB_INT_MSK_CLR` | `V3D_CTL_INT_MSK_CLR` | Write `1` to unmask (enable) interrupt sources |

#### Hub Interrupt Bits (GIC SPI 250 / INTID 282) `[COMMUNITY-RE]`

| Bit | Mask | Name | Description |
|---:|---:|---|---|
| `0` | `0x01` | `V3D_HUB_INT_TFUF` | Texture Formatting Unit fault |
| `1` | `0x02` | `V3D_HUB_INT_TFUC` | Texture Formatting Unit job complete |
| `2` | `0x04` | `V3D_HUB_INT_MSO` | Memory/Multisample overflow |
| `3` | `0x08` | `V3D_HUB_INT_MMU_CAP` | MMU address capacity exceeded |
| `4` | `0x10` | `V3D_HUB_INT_MMU_PTI` | MMU Page Table Invalid fault (read `VIO_ADDR` & `VIO_ID`) |
| `5` | `0x20` | `V3D_HUB_INT_MMU_WRV` | MMU Write Violation fault (write to non-writeable PTE) |
| **`6`** | **`0x40`** | **`V3D_V7_HUB_INT_GMPV`** | **V3D 7.1 ONLY:** GMP violation (moved from Core `BIT(5)`) |

- **Recommended V3D 7.1 Hub Unmask Value:** Write `HUB_INT_MSK_SET = 0xffff_ffff`, then `HUB_INT_MSK_CLR = 0x7a` (`GMPV | MMU_WRV | MMU_PTI | MMU_CAP | TFUC`).

#### Core 0 Interrupt Bits (GIC SPI 249 / INTID 281) `[COMMUNITY-RE]`

| Bit | Mask | Name (V3D 7.1) | V3D 4.2 Bit | Description |
|---:|---:|---|---:|---|
| **`0`** | `0x01` | **`V3D_INT_FRDONE`** | `0` | **Render Frame Done** (RCL / CT1 complete) |
| **`1`** | `0x02` | **`V3D_INT_FLDONE`** | `1` | **Binner Flush Done** (BCL / CT0 complete) |
| **`2`** | `0x04` | **`V3D_INT_OUTOMEM`** | `2` | **Binner Out-of-Memory** (supply `BPOA` then `BPOS`!) |
| `3` | `0x08` | `V3D_INT_SPILLUSE` | `3` | Spill buffer used |
| `4` | `0x10` | `V3D_INT_TRFB` | `4` | Transform feedback buffer full |
| **`5`** | **`0x20`** | **`V3D_INT_PCTR`** *(V3D 7.1)* | `6` | Performance counter interrupt (`GMPV` vacated bit 5!) |
| **`6`** | **`0x40`** | **`V3D_INT_CSDDONE`** *(V3D 7.1)* | `7` | Compute Shader Dispatch complete |
| `27:16` | `0x0fff_0000` | `V3D_INT_QPU` | `27:16` | Per-QPU interrupt flags |

- **Recommended V3D 7.1 Core 0 Unmask Value:** Write `CTL_INT_MSK_SET = 0xffff_ffff`, then `CTL_INT_MSK_CLR = 0x47` (`CSDDONE | OUTOMEM | FLDONE | FRDONE`).
- **ISR Acknowledge Rule:** Read `INT_STS`, immediately write `INT_CLR = sts` (before dispatching work so new edges are not lost), then service each bit. For polling bring-up (without GIC), mask all IRQs or clear `INT_CLR` before launch and poll `CTL_INT_STS` + `HUB_INT_STS` (checking for fault bits on every poll iteration).

---

## 4. V3D 7.1 CLE Packet Bit-Exact Specification (BCL + RCL) `[MIT-REF-VERIFIED]`

### 4.0 Packet Framing, Bit Numbering & Type Encoding Conventions `[MIT-REF-VERIFIED]`

- **Packet Wire Framing:** Every CLE packet starts with a **1-byte opcode at byte offset `0`**, followed immediately by `payload_bytes = ceil(max_bit / 8)` little-endian payload bytes (`total_bytes = 1 + payload_bytes`). All bit ranges `[hi:lo]` in §4 packet tables are **0-based bit offsets into the payload (starting at packet byte `1`, bit `0`)**. Unused payload bits must be written `0`.
- **Memory Descriptor Framing (§5):** In-memory descriptors have **no opcode byte**; all bit ranges `[hi:lo]` in §5 start at **struct byte `0`, bit `0`**.
- **Aligned Address Encoding:** Whenever an `address` field has bit width `W < 32` starting at bit `S = 32 - W` inside a 32-bit word (or overlays flags in bits `[S-1:0]`), the hardware assumes the low `S` address bits are `0` (requiring `2^S`-byte alignment) and places `gpu_va[31:S]` directly in bits `[31:S]` (`word = (gpu_va & !((1 << S) - 1)) | low_fields`).
- **`minus_one` Fields:** Fields marked `(val - 1)` encode `logical_value - 1` in hardware (e.g., `0` encodes `1`). **Critical trap:** `Tile Binning Mode Cfg` (`120`) encodes `Width - 1` and `Height - 1`, whereas `Tile Rendering Mode Cfg (Common)` (`121/0`) encodes raw `Image Width` and `Image Height` with **no** `-1` bias!
- **Fixed-Point & Float Encodings:**
  - `f32`: IEEE-754 single-precision float (`u32` little-endian bit pattern).
  - `f16`: IEEE-754 binary16 half-float (`u16` little-endian bit pattern).
  - `f187`: 16-bit truncated IEEE-754 float = `(f32_bits >> 16) as u16` (1 sign, 8 exponent, 7 mantissa bits).
  - `u14.8`: 22-bit unsigned fixed-point (`round(val * 256.0)`, 14 integer + 8 fractional bits).
  - `u4.8`: 12-bit unsigned fixed-point (`round(val * 256.0)`, clamped to `0..=0xfff`).
  - `s8.8`: 16-bit signed two's-complement fixed-point (`round(val * 256.0) as i16 as u16`).

---

### 4.1 Tile Sizing, TSDA & Tile Allocation Buffer Math `[COMMUNITY-RE]` `[MIT-REF-VERIFIED]`

#### A. Tile Dimension Selection (`tile_sizes[]`) `[COMMUNITY-RE]` `[MIT-REF-VERIFIED]`
V3D 7.1 selects tile pixel dimensions `(tile_w, tile_h)` from the hardware ladder and encodes `log2(dim) - 3` explicitly into both `Tile Binning Mode Cfg` (`120`) and `Tile Rendering Mode Cfg (Common)` (`121/0`):

| Ladder Index | `tile_w` (px) | `tile_h` (px) | `Log2 Tile W` | `Log2 Tile H` | Pixels / Tile | Typical Usage |
|---:|---:|---:|---:|---:|---:|---|
| `0` | `64` | `64` | `3` | `3` | `4,096` | Single 32-bpp RT, 1× sample, single-buffered (**Makepad default**) |
| `1` | `64` | `32` | `3` | `2` | `2,048` | Single 32-bpp RT double-buffered (`idx += 1`) or 2× 32-bpp RTs |
| `2` | `32` | `32` | `2` | `2` | `1,024` | 4× MSAA single 32-bpp RT, or heavier MRT |
| `3` | `32` | `16` | `2` | `1` | `512` | High-BPP / deep MRT (up to 8 RTs) |
| `4` | `16` | `16` | `1` | `1` | `256` | Maximum MRT + 4× MSAA |
| `5` | `16` | `8` | `1` | `0` | `128` | Extreme BPP + MRT + MSAA |
| `6` | `8` | `8` | `0` | `0` | `64` | Minimum tile size |

- **Tile Grid Counts:** `width_in_tiles = (fb_width + tile_w - 1) / tile_w`, `height_in_tiles = (fb_height + tile_h - 1) / tile_h`, `total_tiles = width_in_tiles * height_in_tiles`.

#### B. Tile State Data Array (TSDA) & Tile Allocation Pool Sizing `[COMMUNITY-RE]`
- **TSDA (`CT0QTS`):** `48 bytes/tile`; `tsda_size = align_up(48 * total_tiles, 4096)`. Align `tsda_gpu_va` to at least `256 bytes` (`4 KiB` recommended; `CT0QTS` uses `BIT(1)` for `ENABLE`).
- **Tile Allocation Pool (`CT0QMA` / `CT0QMS`):**
  - Initial block size = **`128 B/tile`** (`code = 1`), overflow block size = **`64 B/tile`** (`code = 0`).
  - `initial_bytes = align_up(total_tiles * 128 + min((total_tiles * 128 * draw_count) / 2, 512 KiB), 4096)`.
  - Example (`1920×1080`, `64×64` tiles = `30 × 17 = 510` tiles): TSDA = `28 KiB`, initial tile alloc = `64 KiB` + headroom (`256 KiB`–`512 KiB` preallocated avoids `INT_OUTOMEM`).

---

### 4.2 Control-Flow & Synchronization Packets (BCL & RCL) `[MIT-REF-VERIFIED]`

| Opcode (Dec / Hex) | Packet Name | Stream | Total Size | Payload Field Bit Ranges (`[hi:lo]` from byte 1) |
|---|---|---|---:|---|
| `0` (`0x00`) | `Halt` | B/R | `1 B` | *(none)* — stops CLE thread immediately |
| `1` (`0x01`) | `NOP` | B/R | `1 B` | *(none)* |
| `4` (`0x04`) | `Flush` | B | `1 B` | *(none)* — flushes PTB binned lists, raises `INT_FLDONE`, increments `BFC` |
| `5` (`0x05`) | `Flush All State` | B | `1 B` | *(none)* — flushes all binning state + tile lists |
| `6` (`0x06`) | `Start Tile Binning` | B | `1 B` | *(none)* — immediately follows `Tile Binning Mode Cfg` (`120`) |
| `7` (`0x07`) | `Increment Semaphore` | B/R | `1 B` | *(none)* |
| `8` (`0x08`) | `Wait on Semaphore` | B/R | `1 B` | *(none)* |
| `9` (`0x09`) | `Wait for previous frame` | B/R | `1 B` | *(none)* |
| `10` (`0x0a`) | `Enable Z-only rendering` | R | `1 B` | *(none)* |
| `11` (`0x0b`) | `Disable Z-only rendering` | R | `1 B` | *(none)* |
| `12` (`0x0c`) | `End of Z-only rendering in frame` | R | `1 B` | *(none)* |
| **`13` (`0x0d`)** | **`End of rendering`** | R | **`1 B`** | *(none)* — terminates RCL, raises `INT_FRDONE`, increments `RFC` |
| `14` (`0x0e`) | `Wait for transform feedback` | B | `2 B` | `[7:0]` `Block count` (`u8`) |
| `15` (`0x0f`) | `Branch to auto-chained sub-list` | B/R | `5 B` | `[31:0]` `address` (`u32` GPU VA) |
| `16` (`0x10`) | `Branch` | B/R | `5 B` | `[31:0]` `address` (`u32` GPU VA) |
| `17` (`0x11`) | `Branch to Sub-list` | B/R | `5 B` | `[31:0]` `address` (`u32` GPU VA; 1-level HW return stack) |
| `18` (`0x12`) | `Return from sub-list` | B/R | `1 B` | *(none)* |
| `19` (`0x13`) | `Flush VCD cache` | B/R | `1 B` | *(none)* |
| `20` (`0x14`) | `Start Address of Generic Tile List` | R | `9 B` | `[31:0]` `start` (`u32` VA), `[63:32]` `end` (`u32` VA) |
| **`21` (`0x15`)** | **`Branch to Implicit Tile List`** | R | **`2 B`** | `[7:0]` `tile list set number` (`u8`, `0` for single-core) |
| `22` (`0x16`) | `Branch to Explicit Supertile` | R | `8 B` | `[7:0]` `column number`, `[15:8]` `row number`, `[23:16]` `explicit supertile number`, `[55:24]` `Absolute address` (`u32` VA) |
| `23` (`0x17`) | `Supertile Coordinates` | R | `3 B` | `[7:0]` `column number in supertiles` (`u8`), `[15:8]` `row number in supertiles` (`u8`) |
| **`25` (`0x19`)** | **`Clear Render Targets`** *(V3D 7.1)* | R | **`1 B`** | *(none — 0-byte payload on V3D 7.1! Clears using configured RT & ZS clear values)* |
| `26` (`0x1a`) | `End of Loads` | R | `1 B` | *(none)* — marks end of tile load sequence before geometry |
| `27` (`0x1b`) | `End of Tile Marker` | R | `1 B` | *(none)* — marks end of tile rendering/stores |
| `124` (`0x7c`) | `Tile Coordinates` | R | `4 B` | `[11:0]` `tile column number` (`u12`), `[23:12]` `tile row number` (`u12`) |
| `125` (`0x7d`) | `Tile Coordinates Implicit` | R | `1 B` | *(none)* — advances tile in HW supertile order |
| `126` (`0x7e`) | `Tile List Initial Block Size` | R | `2 B` | `[1:0]` `Size of first block` (`0=64B`, `1=128B`, `2=256B`), `[2]` `Use auto-chained tile lists` (`bool`) |

> **CL Cache-Flush Errata Note (`codes 76, 77`) `[MIT-REF-VERIFIED]`:** Packets `76` (`L1 Cache Flush Control`, 3 B) and `77` (`L2T Cache Flush Control`, 10 B) exist in silicon but are subject to `GFXH-1888`/`GFXH-1895`/`GFXH-1897` race hazards; perform all L1/L2T cache maintenance via Core 0 MMIO (`V3D_CTL_SLCACTL`, `V3D_CTL_L2TCACTL`) per §2.5.C.

---

### 4.3 Binning & Render-Target Configuration Packets (BCL + RCL) `[MIT-REF-VERIFIED]`

#### A. `Number of Layers` (`code = 119 / 0x77`, `2 B`, BCL/RCL)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[7:0]` | `8` | `uint` (`val - 1`) | `Number of Layers` (`0` = 1 layer) |

#### B. `Tile Binning Mode Cfg` (`code = 120 / 0x78`, `9 B`, BCL — V3D 7.1 Layout)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[1:0]` | `2` | — | Reserved (`0`) |
| `[3:2]` | `2` | `uint` | `tile allocation initial block size`: `0 = 64 B`, `1 = 128 B` (recommended), `2 = 256 B` |
| `[5:4]` | `2` | `uint` | `tile allocation block size` (overflow): `0 = 64 B` (recommended), `1 = 128 B`, `2 = 256 B` |
| `[7:6]` | `2` | — | Reserved (`0`) |
| `[10:8]` | `3` | `uint` | **`Log2 Tile Width` (V3D 7.1):** `0 = 8 px`, `1 = 16 px`, `2 = 32 px`, `3 = 64 px` |
| `[13:11]` | `3` | `uint` | **`Log2 Tile Height` (V3D 7.1):** `0 = 8 px`, `1 = 16 px`, `2 = 32 px`, `3 = 64 px` |
| `[31:14]` | `18` | — | Reserved (`0`) |
| `[47:32]` | `16` | `uint` (`val - 1`) | **`Width (in pixels) - 1`** |
| `[63:48]` | `16` | `uint` (`val - 1`) | **`Height (in pixels) - 1`** |

#### C. `Tile Rendering Mode Cfg (Common)` (`code = 121 / 0x79`, `sub-id = 0`, `9 B`, RCL — V3D 7.1 Layout)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[2:0]` | `3` | `uint` | **`sub-id = 0`** |
| `[3]` | `1` | — | Reserved (`0`) |
| `[7:4]` | `4` | `uint` (`val - 1`) | `Number of Render Targets - 1` (`0` = 1 RT .. `7` = 8 RTs) |
| `[23:8]` | `16` | `uint` | **`Image Width (pixels)`** *(exact pixel width — NO `-1` bias!)* |
| `[39:24]` | `16` | `uint` | **`Image Height (pixels)`** *(exact pixel height — NO `-1` bias!)* |
| `[41:40]` | `2` | — | Reserved (`0`) |
| `[42]` | `1` | `bool` | `Multisample Mode (4x)` |
| `[43]` | `1` | `bool` | `Double-buffer in non-ms mode` |
| `[44]` | `1` | `bool` | **`Depth-buffer disable` (V3D 7.1)** (`1` = no Z/S buffer allocated in tile SRAM) |
| `[45]` | `1` | `uint` | `Early-Z Test and Update Direction`: `0 = LT/LE`, `1 = GT/GE` |
| `[46]` | `1` | `bool` | `Early-Z disable` |
| `[50:47]` | `4` | `Internal Depth Type` | `0 = depth_32f`, `1 = depth_24`, `2 = depth_16` (§5.6) |
| `[51]` | `1` | `bool` | `Early Depth/Stencil Clear` |
| `[54:52]` | `3` | `uint` | **`Log2 Tile Width` (V3D 7.1):** `0 = 8 px`, `1 = 16 px`, `2 = 32 px`, `3 = 64 px` |
| `[57:55]` | `3` | `uint` | **`Log2 Tile Height` (V3D 7.1):** `0 = 8 px`, `1 = 16 px`, `2 = 32 px`, `3 = 64 px` |
| `[63:58]` | `6` | `uint` | `Pad` (`0`) |

#### D. `Tile Rendering Mode Cfg (ZS Clear Values)` (`code = 121 / 0x79`, `sub-id = 1`, `9 B`, RCL — V3D 7.1)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[3:0]` | `4` | `uint` | **`sub-id = 1`** *(was `2` on V3D 4.2!)* |
| `[7:4]` | `4` | — | Reserved (`0`) |
| `[15:8]` | `8` | `uint` | `Stencil Clear Value` |
| `[47:16]` | `32` | `f32` | `Z Clear Value` (e.g. `1.0_f32`) |
| `[63:48]` | `16` | `uint` | Unused (`0`) |

#### E. `Tile Rendering Mode Cfg (Render Target Part1 / Part2 / Part3)` (`code = 121 / 0x79`, `sub-id = 2/3/4`, `9 B` each, RCL — V3D 7.1)
Emit **Part1** (`sub-id = 2`) once per active color RT (`0..7`). Emit **Part2** (`sub-id = 3`) and **Part3** (`sub-id = 4`) when an RT's clear color exceeds 32 bits (64-bpp or 128-bpp internal formats; for 32-bpp `RGBA8` (`Internal Type = 8`), all 4 bytes fit in Part1's 32-bit `Clear Color low bits`):

| Packet (`sub-id`) | Payload Bits | Width | Type | Field |
|---|---|---:|---|---|
| **Part1** (`sub-id = 2`) | `[2:0]` | `3` | `uint` | **`sub-id = 2`** |
| | `[5:3]` | `3` | `uint` | `Render Target number` (`0..7`) |
| | `[6]` | `1` | — | Reserved (`0`) |
| | `[17:7]` | `11` | `uint` | `Base Address` — on-chip tile buffer SRAM offset in **multiples of 512 bits (64 B)** (`0` for RT0) |
| | `[24:18]` | `7` | `uint` (`val - 1`) | `Stride - 1` — on-chip tile buffer row stride (`[PROVISIONAL]` confirm exact unit for 64×64 32-bpp tile on live Pi 5) |
| | `[26:25]` | `2` | `Internal BPP` | `0 = 32 bpp`, `1 = 64 bpp`, `2 = 128 bpp` |
| | `[31:27]` | `5` | `Render Target Type Clamp` | V3D 7.1 5-bit type+clamp enum (`8 = 8` for RGBA8/BGRA8/R8, `9 = 16f`, `10 = 32f`, §5.6) |
| | `[63:32]` | `32` | `uint` | `Clear Color low bits` (bits `[31:0]` of 128-bit clear color; packs `R | (G << 8) | (B << 16) | (A << 24)` for 8-bit unorm) |
| **Part2** (`sub-id = 3`) | `[2:0]` | `3` | `uint` | **`sub-id = 3`** |
| | `[5:3]` | `3` | `uint` | `Render Target number` (`0..7`) |
| | `[23:6]` | `18` | — | Reserved (`0`) |
| | `[63:24]` | `40` | `uint` | `Clear Color mid bits` (bits `[71:32]` of 128-bit clear color) |
| **Part3** (`sub-id = 4`) | `[2:0]` | `3` | `uint` | **`sub-id = 4`** |
| | `[5:3]` | `3` | `uint` | `Render Target number` (`0..7`) |
| | `[7:6]` | `2` | — | Reserved (`0`) |
| | `[63:8]` | `56` | `uint` | `Clear Color top bits` (bits `[127:72]` of 128-bit clear color) |

#### F. `Multicore Rendering Supertile Cfg` (`code = 122 / 0x7a`, `9 B`, RCL)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[7:0]` | `8` | `uint` (`val - 1`) | `Supertile Width in Tiles - 1` |
| `[15:8]` | `8` | `uint` (`val - 1`) | `Supertile Height in Tiles - 1` |
| `[23:16]` | `8` | `uint` | `Total Frame Width in Supertiles` |
| `[31:24]` | `8` | `uint` | `Total Frame Height in Supertiles` |
| `[43:32]` | `12` | `uint` | `Total Frame Width in Tiles` |
| `[55:44]` | `12` | `uint` | `Total Frame Height in Tiles` |
| `[56]` | `1` | `bool` | `Multicore Enable` (`0` on BCM2712 1-core V3D) |
| `[59:57]` | `3` | — | Reserved (`0`) |
| `[60]` | `1` | `bool` | `Supertile Raster Order` (`1` = raster order, `0` = Morton/Z order) |
| `[63:61]` | `3` | `uint` (`val - 1`) | `Number of Bin Tile Lists - 1` (`0` = 1 list) |

#### G. `Multicore Rendering Tile List Set Base` (`code = 123 / 0x7b`, `5 B`, RCL)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[3:0]` | `4` | `uint` | `Tile List Set Number` (`0`) |
| `[5:4]` | `2` | — | Reserved (`0`) |
| `[31:6]` | `26` | `address` | **`address[31:6]`** — 64-byte aligned Tile Allocation buffer GPU VA (`word = (va & !0x3f) | (set & 0xf)`) |

---

### 4.4 Tile Load & Store Packets (RCL) `[MIT-REF-VERIFIED]`

*(Note: V3D 7.1 has no legacy VC4 `STORE_MULTI_SAMPLE_RESOLVED_TILE_COLOR_BUFFER_EXTENDED` packet; MSAA resolve is performed directly by `Store Tile Buffer General` (`29`) via `Decimate mode`.)*

#### A. `Store Tile Buffer General` (`code = 29 / 0x1d`, `13 B`, RCL)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[3:0]` | `4` | `uint` | `Buffer to Store`: `0..7 = RT 0..7` (`4..7` added in V3D 7.1), `8 = None`, `9 = Z`, `10 = Stencil`, `11 = Z+Stencil` |
| `[6:4]` | `3` | `Memory Format` | `0 = Raster` (linear scanout!), `1 = Lineartile`, `2 = UB-linear 1-col`, `3 = UB-linear 2-col`, `4 = UIF No XOR`, `5 = UIF XOR` |
| `[7]` | `1` | `bool` | `Flip Y` |
| `[9:8]` | `2` | `Dither Mode` | `0 = None`, `1 = RGB`, `2 = A`, `3 = RGBA` |
| `[11:10]` | `2` | `Decimate Mode` | `0 = sample 0`, `1 = 4x` (MSAA resolve), `3 = all samples` |
| `[17:12]` | `6` | `Output Image Format` | 6-bit format enum (§5.6, e.g. `27 = rgba8`, `0 = srgb8_alpha8`, `30 = r8`, `43 = d24s8`, `40 = d32f`) |
| `[18]` | `1` | `bool` | `Clear buffer being stored` (`1` = clear tile SRAM after store) |
| `[19]` | `1` | `bool` | `Channel Reverse` (ABGR <-> RGBA full channel reversal) |
| `[20]` | `1` | `bool` | **`R/B swap`** (`1` = store internal `RGBA8` directly as little-endian `BGRA8` / `XRGB8888` HDMI scanout!) |
| `[27:21]` | `7` | — | Reserved (`0`) |
| `[47:28]` | `20` | `uint` | `Height in UB or Stride`: **byte row stride** for `Memory Format = 0 (Raster)`; padded height in UIF blocks for UIF |
| `[63:48]` | `16` | `uint` | `Height` (pixel height, used when `Flip Y = 1`) |
| `[95:64]` | `32` | `address` | `Address` (`u32` GPU VA of destination surface / scanout framebuffer) |

#### B. `Load Tile Buffer General` (`code = 30 / 0x1e`, `13 B`, RCL)
| Payload Bits | Width | Type | Field |
|---|---:|---|---|
| `[3:0]` | `4` | `uint` | `Buffer to Load`: `0..3 = RT 0..3` *(RT `4..7` = `4..7` `[PROVISIONAL]`)*, `8 = None`, `9 = Z`, `10 = Stencil`, `11 = Z+Stencil` |
| `[6:4]` | `3` | `Memory Format` | `0..5` (same as Store) |
| `[7]` | `1` | `bool` | `Flip Y` |
| `[9:8]` | `2` | — | Reserved (`0`) |
| `[11:10]` | `2` | `Decimate Mode` | `0 = sample 0`, `1 = 4x`, `3 = all samples` |
| `[17:12]` | `6` | `Output Image Format` | `Input Image Format` (shares `Output Image Format` enum, §5.6) |
| `[18]` | `1` | `bool` | `Force alpha 1` |
| `[19]` | `1` | `bool` | `Channel Reverse` |
| `[20]` | `1` | `bool` | `R/B swap` |
| `[27:21]` | `7` | — | Reserved (`0`) |
| `[47:28]` | `20` | `uint` | `Height in UB or Stride` |
| `[63:48]` | `16` | `uint` | `Height` (for `Flip Y`) |
| `[95:64]` | `32` | `address` | `Address` (`u32` GPU VA of source surface) |

---

### 4.5 Geometry, Draw & Pipeline State Packets (BCL) `[MIT-REF-VERIFIED]`

#### A. Draw & Index/Vertex Setup Packets
| Opcode (Dec / Hex) | Packet Name | Total Size | Payload Field Bit Ranges (`[hi:lo]` from byte 1) |
|---|---|---:|---|
| `32` (`0x20`) | `Indexed Prim List` | `10 B` | `[5:0]` `mode` (`Primitive`), `[7:6]` `Index type` (`0=8b, 1=16b, 2=32b`), `[38:8]` `Length` (`u31`), `[39]` `Enable Primitive Restarts`, `[71:40]` `Index Offset` (`u32`, element offset) |
| `33` (`0x21`) | `Indirect Indexed Instanced Prim List` | `11 B` | `[5:0]` `mode`, `[7:6]` `Index type`, `[38:8]` `Number of records` (`u31`), `[39]` `Enable Primitive Restarts`, `[71:40]` `Address` (`u32` VA), `[79:72]` `Stride in multiples of 4 B` (`u8`) |
| **`34` (`0x22`)** | **`Indexed Instanced Prim List`** | **`14 B`** | `[5:0]` `mode`, `[7:6]` `Index type`, `[38:8]` `Instance Length` (`u31`), `[39]` `Enable Primitive Restarts`, `[71:40]` `Number of Instances` (`u32`), `[103:72]` `Index Offset` (`u32`) |
| `36` (`0x24`) | `Vertex Array Prims` | `10 B` | `[7:0]` `mode` (`Primitive`), `[39:8]` `Length` (`u32`), `[71:40]` `Index of First Vertex` (`u32`) |
| `37` (`0x25`) | `Indirect Vertex Array Instanced Prims` | `11 B` | `[7:0]` `mode`, `[39:8]` `Number of records` (`u32`), `[71:40]` `Address` (`u32` VA), `[79:72]` `Stride in multiples of 4 B` (`u8`) |
| **`38` (`0x26`)** | **`Vertex Array Instanced Prims`** | **`14 B`** | `[7:0]` `mode`, `[39:8]` `Instance Length` (`u32`), `[71:40]` `Number of Instances` (`u32`), `[103:72]` `Index of First Vertex` (`u32`) |
| `39` (`0x27`) | `Vertex Array Single Instance Prims` | `14 B` | `[7:0]` `mode`, `[39:8]` `Instance Length` (`u32`), `[71:40]` `Instance ID` (`u32`), `[103:72]` `Index of First Vertex` (`u32`) |
| `43` (`0x2b`) | `Base Vertex Base Instance` | `9 B` | `[31:0]` `Base Vertex` (`u32`), `[63:32]` `Base Instance` (`u32`) |
| **`44` (`0x2c`)** | **`Index Buffer Setup`** | **`9 B`** | `[31:0]` `Address` (`u32` GPU VA), `[63:32]` `Size` (`u32` bytes) — **must precede `Indexed Prim List` (`32`/`34`)!** |
| `54` (`0x36`) | `Set InstanceID` | `5 B` | `[31:0]` `Instance ID` (`u32`) |
| `55` (`0x37`) | `Set PrimitiveID` | `5 B` | `[31:0]` `Primitive ID` (`u32`) |
| `56` (`0x38`) | `Prim List Format` | `2 B` | `[5:0]` `primitive type` (`0=Points`, `1=Lines`, `2=Triangles`), `[7]` `tri strip or fan` (`bool`) |
| `57` (`0x39`) | `Serial Number List Start` | `5 B` | `[1:0]` `block size` (`0=64B`, `1=128B`, `2=256B`), `[31:6]` `address[31:6]` (64 B aligned) |

#### B. Shader State Binding & VCM Cache
| Opcode (Dec / Hex) | Packet Name | Total Size | Payload Field Bit Ranges (`[hi:lo]` from byte 1) |
|---|---|---:|---|
| **`64` (`0x40`)** | **`GL Shader State`** | **`5 B`** | `[4:0]` `number of attribute arrays` (`u5`), `[31:5]` **`address[31:5]`** (32 B-aligned GPU VA of `GL Shader State Record`; `word = (va & !0x1f) | (n_attrs & 0x1f)`) |
| `65` (`0x41`) | `GL Shader State including TS` | `5 B` | Same layout as `64` (record followed by Tessellation records) |
| `66` (`0x42`) | `GL Shader State including GS` | `5 B` | Same layout as `64` (record followed by Geometry Shader record) |
| `67` (`0x43`) | `GL Shader State including TS/GS` | `5 B` | Same layout as `64` |
| `71` (`0x47`) | `VCM Cache Size` | `2 B` | `[3:0]` `16-vertex batches for binning` (`u4`), `[7:4]` `16-vertex batches for rendering` (`u4`) |

#### C. Blend, Stencil, Color Mask, Depth & Rasterizer State (V3D 7.1 Layouts)
| Opcode (Dec / Hex) | Packet Name | Total Size | Payload Field Bit Ranges (`[hi:lo]` from byte 1) |
|---|---|---:|---|
| `80` (`0x50`) | `Stencil Cfg` | `6 B` | `[7:0]` `Stencil Ref Value`, `[15:8]` `Stencil Test Mask`, `[18:16]` `Stencil Test Function` (`Compare Function`), `[21:19]` `Stencil Test Fail Op`, `[24:22]` `Depth Test Fail Op`, `[27:25]` `Stencil Pass Op` (`Stencil Op`), `[28]` `Front Config`, `[29]` `Back Config`, `[39:32]` `Stencil Write Mask` |
| `83` (`0x53`) | `Blend Enables` | `2 B` | `[7:0]` `Mask` (`u8`: bit `i` enables blending for RT `i`, `0..7`) |
| **`84` (`0x54`)** | **`Blend Cfg`** *(V3D 7.1)* | **`5 B`** | `[3:0]` `Alpha blend mode`, `[7:4]` `Alpha blend src factor`, `[11:8]` `Alpha blend dst factor`, `[15:12]` `Color blend mode`, `[19:16]` `Color blend src factor`, `[23:20]` `Color blend dst factor`, **`[31:24]` `Render Target Mask` (`u8`, widened to 8 RTs in V3D 7.1!)** |
| `86` (`0x56`) | `Blend Constant Color` | `9 B` | `[15:0]` `Red (F16)`, `[31:16]` `Green (F16)`, `[47:32]` `Blue (F16)`, `[63:48]` `Alpha (F16)` |
| `87` (`0x57`) | `Color Write Masks` | `5 B` | `[31:0]` `Mask` (`u32`: 4 bits RGBA per RT × 8 RTs; **`0` = write enabled, `1` = channel masked/disabled** `[PROVISIONAL]` verify polarity on live Pi 5!) |
| `88` (`0x58`) | `Zero All Centroid Flags` | `1 B` | *(none)* |
| `89` (`0x59`) | `Centroid Flags` | `5 B` | `[3:0]` `Varying offset V0`, `[5:4]` `Action lower`, `[7:6]` `Action higher` (`Varying Flags Action`), `[31:8]` `Flags for varyings V0*24` (`u24`) |
| `91` (`0x5b`) | `Sample State` | `5 B` | `[3:0]` `Mask` (`u4`), `[31:16]` `Coverage` (`f187`) |
| `92` (`0x5c`) | `Occlusion Query Counter` | `5 B` | `[31:0]` `address` (`u32` GPU VA; `0` disables counter) |
| **`93` (`0x5d`)** | **`Depth Bounds Test Limits`** *(V3D 7.1)* | **`9 B`** | `[31:0]` `Lower Test Limit` (`f32`), `[63:32]` `Upper Test Limit` (`f32`) |
| **`96` (`0x60`)** | **`Cfg Bits`** *(V3D 7.1)* | **`4 B`** | `[0]` `Enable Forward Facing Primitive`, `[1]` `Enable Reverse Facing Primitive`, `[2]` `Clockwise Primitives`, `[3]` `Enable Depth Offset`, `[4]` `Line Rasterization` (`1b`), `[5]` **`Depth Bounds Test Enable` (V7.1)**, `[7:6]` `Rasterizer Oversample Mode` (`u2`), `[10]` **`Z Clamp Mode` (V7.1)**, `[11]` `Direct3D Wireframe triangles mode`, `[14:12]` `Depth-Test Function` (`Compare Function`), `[15]` `Z updates enable`, *(bits `[17:16]` removed in V7.1!)*, `[18]` `Stencil enable`, `[19]` `Blend enable`, `[20]` `Direct3D Point-fill mode`, `[21]` `Direct3D Provoking Vertex`, **`[23:22]` `Z Clipping mode` (V7.1: `0=NONE`, `1=MIN_ONE_TO_ONE`, `2=ZERO_TO_ONE`)** |
| `97` (`0x61`) | `Zero All Flat Shade Flags` | `1 B` | *(none)* |
| `98` (`0x62`) | `Flat Shade Flags` | `5 B` | `[3:0]` `Varying offset V0`, `[5:4]` `Action lower`, `[7:6]` `Action higher`, `[31:8]` `Flags for varyings V0*24` (`u24`) |
| `99` (`0x63`) | `Zero All Non-perspective Flags` | `1 B` | *(none)* |
| `100` (`0x64`) | `Non-perspective Flags` | `5 B` | `[3:0]` `Varying offset V0`, `[5:4]` `Action lower`, `[7:6]` `Action higher`, `[31:8]` `Flags for varyings V0*24` (`u24`) |

#### D. Viewport, Scissor, Clipper & Line/Point State (V3D 7.1 Layouts)
| Opcode (Dec / Hex) | Packet Name | Total Size | Payload Field Bit Ranges (`[hi:lo]` from byte 1) |
|---|---|---:|---|
| `104` (`0x68`) | `Point size` | `5 B` | `[31:0]` `Point Size` (`f32`) |
| `105` (`0x69`) | `Line width` | `5 B` | `[31:0]` `Line width` (`f32`) |
| `106` (`0x6a`) | `Depth Offset` | `9 B` | `[15:0]` `Depth Offset Factor` (`f187`), `[31:16]` `Depth Offset Units` (`f187`), `[63:32]` `Limit` (`f32`) |
| **`107` (`0x6b`)** | **`Clip Window`** | **`9 B`** | `[15:0]` `Left Pixel Coord` (`u16`), `[31:16]` `Bottom Pixel Coord` (`u16`), `[47:32]` `Width in pixels` (`u16`), `[63:48]` `Height in pixels` (`u16`) |
| **`108` (`0x6c`)** | **`Viewport Offset`** | **`9 B`** | `[21:0]` `Fine X` (`u14.8`), `[31:22]` `Coarse X` (`i10`), `[53:32]` `Fine Y` (`u14.8`), `[63:54]` `Coarse Y` (`i10`) |
| `109` (`0x6d`) | `Clipper Z min/max clipping planes` | `9 B` | `[31:0]` `Minimum Zw` (`f32`), `[63:32]` `Maximum Zw` (`f32`) |
| **`110` (`0x6e`)** | **`Clipper XY Scaling`** *(V3D 7.1!)* | **`9 B`** | `[31:0]` **`Viewport Half-Width in 1/64th of pixel`** (`f32`: `half_w * 64.0`), `[63:32]` **`Viewport Half-Height in 1/64th of pixel`** (`f32`: `half_h * 64.0`) — **V3D 4.2 used `1/256th`!** |
| `111` (`0x6f`) | `Clipper Z Scale and Offset` | `9 B` | `[31:0]` `Viewport Z Scale (Zc to Zs)` (`f32`), `[63:32]` `Viewport Z Offset (Zc to Zs)` (`f32`) |
| **`112` (`0x70`)** | **`Clipper Z Scale and Offset no guardband`** *(V3D 7.1)* | **`9 B`** | `[31:0]` `Viewport Z Scale (Zc to Zs)` (`f32`), `[63:32]` `Viewport Z Offset (Zc to Zs)` (`f32`) |

---

## 5. V3D 7.1 Memory Descriptors, Tiling Math & Format Enums `[MIT-REF-VERIFIED]`

### 5.1 `GL Shader State Record` (`32 Bytes`, `32-Byte` Aligned) `[MIT-REF-VERIFIED]`

- **Alignment & Size:** **Exactly `32 bytes` (`0x20`)**, must be **`32-byte` aligned** (referenced by `GL Shader State` opcode `64` via `address[31:5]`). Immediately followed in memory by `number_of_attribute_arrays` contiguous `16-byte` `GL Shader State Attribute Record` entries.
- **V3D 7.1 vs V3D 4.2:** Shrank from `36 bytes` to **`32 bytes`** (removed `Address of default attribute values` at byte 8 and separate-VPM flags `[11:10]`, shifting FS/VS/CS code and uniform addresses down by 4 bytes; added `Never defer FEP depth writes`).
- **BCM2712 Stepping Difference (`C0/C1` vs `D0` `V3D 7.1.10`) `[MIT-REF-VERIFIED]`:**
  - **C0/C1 (`V3D 7.1.2..7.1.7`):** Uses `GL Shader State Record` (below).
  - **D0 (`V3D 7.1.10`, newer Pi 5 boards):** Uses `GL Shader State Record Draw Index` (still `32 bytes`, identical bytes `3..31`, but inserts `cs_basevertex`/`cs_drawindex` and `vs_basevertex`/`vs_drawindex` in bytes `0..2`, shifting bits `5..20` upward!). Check `V3D_HUB_IDENT3.IPREV` on live silicon to select the right byte `0..2` flag map!

#### A. Bytes `0..2` (`Bits [23:0]`): Pipeline & Shader Flags — Both V3D 7.1 Steppings
| Bit (C0/C1 `7.1.2..7.1.7`) | Bit (D0 `7.1.10` Draw Index) | Field (`bool`) |
|---:|---:|---|
| `0` | `0` | `Point size in shaded vertex data` |
| `1` | `1` | `Enable clipping` |
| `2` | `2` | `Vertex ID read by coordinate shader` |
| `3` | `3` | `Instance ID read by coordinate shader` |
| `4` | `4` | `Base Instance ID read by coordinate shader` |
| — | **`5`** | `cs_basevertex` *(D0 `7.1.10` only)* |
| — | **`6`** | `cs_drawindex` *(D0 `7.1.10` only)* |
| `5` | `7` | `Vertex ID read by vertex shader` |
| `6` | `8` | `Instance ID read by vertex shader` |
| `7` | `9` | `Base Instance ID read by vertex shader` |
| — | **`10`** | `vs_basevertex` *(D0 `7.1.10` only)* |
| — | **`11`** | `vs_drawindex` *(D0 `7.1.10` only)* |
| `8` | `12` | `Fragment shader does Z writes` |
| `9` | `13` | `Turn off early-z test` |
| `12` | `15` | `Fragment shader uses real pixel centre W in addition to centroid W2` |
| `13` | `16` | `Enable Sample Rate Shading` |
| `14` | `17` | `Any shader reads hardware-written Primitive ID` |
| `15` | `18` | `Insert Primitive ID as first varying to fragment shader` |
| `16` | `19` | `Turn off scoreboard` |
| `17` | `20` | `Do scoreboard wait on first thread switch` |
| `18` | `21` | `Disable implicit point/line varyings` |
| `19` | `22` | `No prim pack` |
| `20` | `23` | `Never defer FEP depth writes` |

#### B. Bytes `3..31` (`Bits [255:24]`): VPM Segments & Stage Code/Uniform Pointers (Identical on All V3D 7.1 Steppings)
| Byte Offset | Bits `[hi:lo]` | Width | Type | Field |
|---:|---|---:|---|---|
| `3` | `[31:24]` | `8` | `uint` | `Number of varyings in Fragment Shader` (scalar 32-bit varying count) |
| `4` | `[35:32]` | `4` | `uint` | `Coordinate Shader output VPM segment size` |
| `4` | `[39:36]` | `4` | `uint` | `Min Coord Shader output segments required in play (+ VCM cache)` |
| `5` | `[43:40]` | `4` | `uint` | `Coordinate Shader input VPM segment size` |
| `5` | `[47:44]` | `4` | `uint` (`val - 1`) | `Min Coord Shader input segments required in play - 1` |
| `6` | `[51:48]` | `4` | `uint` | `Vertex Shader output VPM segment size` |
| `6` | `[55:52]` | `4` | `uint` | `Min Vertex Shader output segments required in play (+ VCM cache)` |
| `7` | `[59:56]` | `4` | `uint` | `Vertex Shader input VPM segment size` |
| `7` | `[63:60]` | `4` | `uint` (`val - 1`) | `Min Vertex Shader input segments required in play - 1` |
| `8..11` | `[64]` / `[65]` / `[66]` | `1/1/1` | `bool` | `FS 4-way threadable` / `FS start in final thread section` / `FS Propagate NaNs` |
| `8..11` | `[95:67]` | `29` | `address` | **`Fragment Shader Code Address[31:3]`** (8-byte aligned GPU VA: `(va & !7) \| flags`) |
| `12..15` | `[127:96]` | `32` | `address` | `Fragment Shader Uniforms Address` (`u32` GPU VA) |
| `16..19` | `[128]` / `[129]` / `[130]` | `1/1/1` | `bool` | `VS 4-way threadable` / `VS start in final thread section` / `VS Propagate NaNs` |
| `16..19` | `[159:131]` | `29` | `address` | **`Vertex Shader Code Address[31:3]`** (8-byte aligned GPU VA) |
| `20..23` | `[191:160]` | `32` | `address` | `Vertex Shader Uniforms Address` (`u32` GPU VA) |
| `24..27` | `[192]` / `[193]` / `[194]` | `1/1/1` | `bool` | `CS 4-way threadable` / `CS start in final thread section` / `CS Propagate NaNs` |
| `24..27` | `[223:195]` | `29` | `address` | **`Coordinate Shader Code Address[31:3]`** (8-byte aligned GPU VA) |
| `28..31` | `[255:224]` | `32` | `address` | `Coordinate Shader Uniforms Address` (`u32` GPU VA) |

---

### 5.2 `GL Shader State Attribute Record` (`16 Bytes`) `[MIT-REF-VERIFIED]`

Packed contiguously (`N` entries × `16 bytes`, up to `31` entries via 5-bit count in `GL Shader State`) immediately after the 32-byte `GL Shader State Record`:

| Byte Offset | Bits `[hi:lo]` | Width | Type | Field |
|---:|---|---:|---|---|
| `0..3` | `[31:0]` | `32` | `address` | `Address` (`u32` GPU VA of vertex/instance stream base + attribute offset) |
| `4` | `[33:32]` | `2` | `uint` | `Vec size`: `0 = 4 components`, `1 = 1`, `2 = 2`, `3 = 3` |
| `4` | `[36:34]` | `3` | `uint` | `Type`: `1 = half-float`, `2 = float`, `3 = fixed`, `4 = byte`, `5 = short`, `6 = int`, `7 = int2_10_10_10` |
| `4` | `[37]` | `1` | `bool` | `Signed int type` |
| `4` | `[38]` | `1` | `bool` | `Normalized int type` |
| `4` | `[39]` | `1` | `bool` | `Read as int/uint` |
| `5` | `[43:40]` | `4` | `uint` | `Number of values read by Coordinate shader` |
| `5` | `[47:44]` | `4` | `uint` | `Number of values read by Vertex shader` |
| `6..7` | `[63:48]` | `16` | `uint` | **`Instance Divisor`** (`0` = per-vertex, `1` = per-instance for Makepad instanced quads/meshes) |
| `8..11` | `[95:64]` | `32` | `uint` | `Stride` (byte stride between consecutive elements) |
| `12..15` | `[127:96]` | `32` | `uint` | `Maximum Index` (bounds-clamp index for out-of-range reads) |

---

### 5.3 `Texture Shader State` (`24 Bytes`, V3D 7.1.5+ Layout) `[MIT-REF-VERIFIED]`

- **Size & Alignment:** **Exactly `24 bytes` (`192` bits)**. Referenced by `TMU Config Parameter 0` (must be at least **`16-byte` aligned**; align descriptor array slots to `32` or `64 bytes`).
- **Texture Surface Base Alignment:** `Texture base pointer` overlays bits `[5:0]` with texture flags, so the pixel buffer GPU VA **must be `64-byte` aligned** (`dword0 = (tex_va & !0x3f) | flags`).
- **Silicon Stepping Caveat (`7.1.2` vs `7.1.5+`) `[MIT-REF-VERIFIED]`:** V3D `7.1.5+` (Raspberry Pi 5 production BCM2712 silicon) placed `R/B swap` at bit `32` and `Array Stride` at bits `[56:33]`, whereas early `7.1.2` lacked bit `32` and placed `Array Stride` at `[57:32]`.

| Dword / Byte | Bits `[hi:lo]` | Width | Type | Field |
|---:|---|---:|---|---|
| `D0` (`0..3`) | `[31:6]` | `26` | `address` | **`Texture base pointer[31:6]`** (64 B-aligned GPU VA; low 6 bits overlaid below) |
| `D0` (`0`) | `[0]` | `1` | `bool` | `Flip texture X Axis` |
| `D0` (`0`) | `[1]` | `1` | `bool` | `Flip texture Y Axis` |
| `D0` (`0`) | `[4:2]` | `3` | `uint` | **`Transfer func` (V3D 7.1):** `0 = None`, `1 = sRGB`, `2 = PQ`, `3 = HLG`, `4 = PQ BT1886`, `5 = HLG BT1886` |
| `D0` (`0`) | `[5]` | `1` | `bool` | `Reverse` (channel reversal) |
| `D1` (`4`) | `[32]` | `1` | `bool` | **`R/B swap`** *(V3D `7.1.5+`)* |
| `D1` (`4..7`) | `[56:33]` | `24` | `uint` | `Array Stride (64-byte aligned)` *(V3D `7.1.5+`, in 64 B units)* |
| `D1..D2` (`7..8`) | `[71:58]` | `14` | `uint` | `Image Width` (`0` = `16384`; `dim & 0x3fff`) |
| `D2` (`9..10`) | `[85:72]` | `14` | `uint` | `Image Height` (`0` = `16384`; `dim & 0x3fff`) |
| `D2..D3` (`10..12`) | `[99:86]` | `14` | `uint` | `Image Depth` (`1` for 2D textures) |
| `D3` (`12..13`) | `[106:100]` | `7` | `Texture Data Formats` | `Texture type` (7-bit format code, §5.6: `0 = R8`, `2 = RG8`, `4 = RGBA8`, `18 = RGBA16F`, `24 = DEPTH24_X8`, `23 = DEPTH COMP32F`) |
| `D3` (`13`) | `[107]` | `1` | `bool` | `Extended` (`1` for 2D/3D/cube/extended descriptors) |
| `D3` (`13..14`) | `[110:108]` | `3` | `uint` | `Swizzle R` (`0=Zero, 1=One, 2=Red, 3=Green, 4=Blue, 5=Alpha`) |
| `D3` (`13..14`) | `[113:111]` | `3` | `uint` | `Swizzle G` |
| `D3` (`14`) | `[116:114]` | `3` | `uint` | `Swizzle B` |
| `D3` (`14..15`) | `[119:117]` | `3` | `uint` | `Swizzle A` |
| `D3` (`15`) | `[123:120]` | `4` | `uint` | `Max Level` (`0` for non-mipped) |
| `D3` (`15`) | `[127:124]` | `4` | `uint` | `Base Level` (`0`) |
| `D4` (`16`) | `[131:128]` | `4` | `uint` | `Level 0 UB_PAD` (UIF vertical padding) |
| `D4` (`16`) | `[132]` | `1` | `bool` | `Level 0 XOR enable` |
| `D4` (`16`) | `[134]` | `1` | `bool` | `Level 0 is strictly UIF` |
| `D4` (`16`) | `[135]` | `1` | `bool` | `UIF XOR disable` (`1` for `UIF_NO_XOR`, `0` for `UIF_XOR`) |
| `D4` (`17`) | `[136]` / `[137]` | `1` / `1` | `uint` | `Chroma offset x` / `Chroma offset y` (YCbCr, `0` for RGB) |
| `D4..D5` (`17..20`) | `[163:138]` | `26` | `uint` | `texture base pointer Cb` (`cb_va >> 6`, 64 B-aligned, `0` for RGB) |
| `D5` (`20..23`) | `[189:164]` | `26` | `uint` | `texture base pointer Cr` (`cr_va >> 6`, 64 B-aligned, `0` for RGB) |
| `D5` (`23`) | `[191:190]` | `2` | `uint` | `Pad` (`0`) |

---

### 5.4 `Sampler State` (`24 Bytes`) & `TMU Config Parameters` (`4 Bytes` Each) `[MIT-REF-VERIFIED]`

#### A. `Sampler State` (`24 Bytes`, `8-Byte` Aligned minimum; `32 B` recommended)
| Dword / Byte | Bits `[hi:lo]` | Width | Type | Field |
|---:|---|---:|---|---|
| `D0` (`0`) | `[0]` | `1` | `bool` | `Mag filter Nearest` (`0 = Linear`, `1 = Nearest`) |
| `D0` (`0`) | `[1]` | `1` | `bool` | `Min filter Nearest` (`0 = Linear`, `1 = Nearest`) |
| `D0` (`0`) | `[2]` | `1` | `bool` | `Mip filter Nearest` (`0 = Linear`, `1 = Nearest`) |
| `D0` (`0`) | `[3]` | `1` | `bool` | `Anisotropy Enable` |
| `D0` (`0`) | `[6:4]` | `3` | `Compare Function` | `Depth Compare Function` (`0..7`, §5.6) |
| `D0` (`0`) | `[7]` | `1` | `bool` | `sRGB Disable` |
| `D0` (`1..2`) | `[19:8]` | `12` | `u4.8` | `Min Level-of-Detail` (`0` for level 0) |
| `D0` (`2..3`) | `[31:20]` | `12` | `u4.8` | `Max Level-of-Detail` (`0` for non-mipped, `0x0f00` for max) |
| `D1` (`4..5`) | `[47:32]` | `16` | `s8.8` | `Fixed Bias` (`0`) |
| `D1` (`6`) | `[50:48]` | `3` | `Wrap Mode` | `Wrap S` (`0=REPEAT`, `1=CLAMP`, `2=MIRROR`, `3=BORDER`, `4=MIRROR_ONCE`) |
| `D1` (`6`) | `[53:51]` | `3` | `Wrap Mode` | `Wrap T` |
| `D1` (`6..7`) | `[56:54]` | `3` | `Wrap Mode` | `Wrap R` |
| `D1` (`7`) | `[57]` | `1` | `bool` | `Wrap I Border` |
| `D1` (`7`) | `[60:58]` | `3` | `Border Color Mode` | `0 = 0000`, `1 = 0001`, `2 = 1111`, `7 = Follows` (uses `D2..D5`) |
| `D1` (`7`) | `[62:61]` | `2` | `uint` | `Maximum Anisotropy` |
| `D2..D5` (`8..23`) | `[95:64]`..`[191:160]` | `4×32` | `uint` | `Border color word 0..3` (RGBA channels when `Border Color Mode = 7`) |

#### B. `TMU Config Parameters 0 / 1 / 2` (QPU Uniform Stream Words for Texture Sampling, V3D 7.1)
| Word | Bits `[hi:lo]` | Width | Type | Field |
|---|---|---:|---|---|
| **Param 0** (`4 B`) | `[31:4]` | `28` | `address` | `Texture state address[31:4]` (`16 B`-aligned `Texture Shader State` VA) |
| | `[3:0]` | `4` | `uint` | `Return words of texture data` (`1..4` words; `0` = default/4) |
| **Param 1** (`4 B`) | `[31:3]` | `29` | `address` | `Sampler state address[31:3]` (`8 B`-aligned `Sampler State` VA) |
| | `[0]` / `[1]` / `[2]` | `1/1/1` | `bool` | `Output Type 32-bit` / `Unnormalized coordinates` / `Per-pixel mask enable` |
| **Param 2** (`4 B`, V3D 7.1) | `[0]` / `[1]` | `1` / `1` | `bool` | `Offset Format 8` / `Disable AutoLOD` |
| | `[3:2]` / `[4]` | `2` / `1` | `uint` / `bool` | `Sample Number` / `Coefficient Mode` |
| | `[6:5]` / `[7]` | `2` / `1` | `uint` / `bool` | `Gather Component` / `Gather Mode` |
| | `[11:8]` / `[15:12]` / `[19:16]` | `4/4/4` | `int` | `Offset S` / `Offset T` / `Offset R` |
| | `[23:20]` | `4` | `TMU Op` | `15 = Regular` (`0..10` = atomics / L1 cache ops, §5.6) |
| | `[24]` / `[25]` / `[26]` | `1/1/1` | `bool` | `LOD Query` / **`DIM query` (V7.1)** / **`Write conversion` (V7.1)** |

---

### 5.5 Surface Tiling Modes & UIF Math `[COMMUNITY-RE]` `[MIT-REF-VERIFIED]`

#### A. `Memory Format` Enum (`Store`/`Load Tile Buffer General` bits `[6:4]`) `[MIT-REF-VERIFIED]`
| Enum Value | Name | Usage |
|---:|---|---|
| **`0`** | `Raster` | **Linear row-major** — use for `Store Tile Buffer General` (`29`) straight into BCM2712 HVS/HDMI linear scanout framebuffers and CPU readback buffers |
| **`1`** | `Lineartile` | Linear-ordered 64 B microtiles (small mips `< 1` UIF block wide) |
| **`2`** | `UB-linear (1 UIF block wide)` | 1-column UIF-block linear |
| **`3`** | `UB-linear (2 UIF blocks wide)` | 2-column UIF-block linear |
| **`4`** | `UIF (No XOR)` | 4-column UIF blocks without XOR scrambling (render-to-texture & small 2D textures) |
| **`5`** | `UIF (XOR)` | 4-column UIF blocks with XOR bank-conflict scrambling (large 2D textures & RTTs) |

#### B. Microtile (`utile`, 64 B) & UIF Block (`256 B = 2 × 2 utiles`) Geometry `[COMMUNITY-RE]`
| Bytes / Pixel (`cpp`) | Typical Makepad Format | Utile Width × Height (px) | UIF Block Width × Height (px) | 4-Column UIF Stripe Width (px) |
|---:|---|---:|---:|---:|
| `1` | `R8` (glyph atlas) | `8 × 8` | `16 × 16` | `64` |
| `2` | `RG8`, `R16F`, `RGB565` | `8 × 4` | `16 × 8` | `64` |
| `4` | `RGBA8`, `BGRA8`, `D24S8`, `D32F` | `4 × 4` | `8 × 8` | `32` |
| `8` | `RGBA16F` | `4 × 2` | `8 × 4` | `32` |
| `16` | `RGBA32F` | `2 × 2` | `4 × 4` | `16` |

- **UIF Alignment & XOR:** Width padded to 4 UIF-block columns (`4 * uif_block_w` px = `1024 B/row`, `4×4` UIF blocks = `4 KiB` page); height padded to `uif_block_h`. In `UIF (XOR)`, odd 4-column stripes (`((ub_x / 4) & 1) != 0`) apply `ub_y ^= 0x10` (`[PROVISIONAL]` verify height threshold `>= 4` vs `>= 16` UIF blocks on live Pi 5).
- **Linear Scanout (`Memory Format = 0 / Raster`):** In `Store Tile Buffer General` (`29`), `Height in UB or Stride` carries the **row byte stride** (prefer `64-byte` aligned base address & stride). Set `Output Image Format = 27 (rgba8)` and `R/B swap = 1` to write `BGRA8` (`XRGB8888`) directly into HDMI scanout memory with zero CPU swizzle!

---

### 5.6 Complete V3D 7.1 Integer Enum Reference Tables `[MIT-REF-VERIFIED]`

#### A. Makepad Core Surface Format Quick-Map
| Makepad Format | `cpp` | `Render Target Type Clamp` (`Part1 [31:27]`) | `Internal BPP` (`[26:25]`) | `Output Image Format` (`Store [17:12]`) | `Texture Data Format` (`Tex [106:100]`) | Notes |
|---|---:|---:|---:|---:|---:|---|
| `RGBA8_UNORM` | `4` | `8` (`8`) | `0` (`32`) | **`27`** (`rgba8`) | **`4`** (`RGBA8`) | Primary color RTT & texture |
| `SRGB8_ALPHA8` | `4` | `8` (`8`) | `0` (`32`) | **`0`** (`srgb8_alpha8`) | **`4`** (`RGBA8`) + `Transfer func = 1 (sRGB)` | sRGB target / texture |
| `BGRA8_UNORM` | `4` | `8` (`8`) | `0` (`32`) | **`27`** (`rgba8`) + `R/B swap = 1` | **`4`** (`RGBA8`) + `R/B swap = 1` (or swizzle `4,3,2,5`) | Direct HDMI scanout (`XRGB8888`) |
| `R8_UNORM` | `1` | `8` (`8`) | `0` (`32`) | **`30`** (`r8`) | **`0`** (`R8`) | Glyph / SDF atlas |
| `RG8_UNORM` | `2` | `8` (`8`) | `0` (`32`) | **`29`** (`rg8`) | **`2`** (`RG8`) | Dual-channel atlas |
| `RGBA16F` | `8` | `9` (`16f`) | `1` (`64`) | **`18`** (`rgba16f`) | **`18`** (`RGBA16F`) | HDR render target |
| `D24S8` | `4` | *(Depth: `Internal Depth Type = 1`)* | — | **`43`** (`d24s8`) | **`24`** (`DEPTH24_X8`) | Standard depth+stencil (`D` high, `S` low) |
| `D32F` | `4` | *(Depth: `Internal Depth Type = 0`)* | — | **`40`** (`d32f`) | **`23`** (`DEPTH COMP32F`) / **`29`** (`R32F`) | Float depth |

#### B. `Output Image Format` (6-bit, `Store`/`Load Tile Buffer General`)
*(Channels named low-bit to high-bit unless noted)*

| Value | Name | Value | Name | Value | Name | Value | Name |
|---:|---|---:|---|---:|---|---:|---|
| `0` | `srgb8_alpha8` | `15` | `rgba32ui` | `30` | `r8` | `47` | `bstc10` *(V7.1)* |
| `1` | `srgb` | `16` | `rg32ui` | `31` | `rgba8i` | `48` | `bstc10_srgb` *(V7.1)* |
| `2` | `rgb10_a2ui` | `17` | `r32ui` | `32` | `rg8i` | `49` | `bstc10_pq` *(V7.1)* |
| `3` | `rgb10_a2` | `18` | `rgba16f` | `33` | `r8i` | `50` | `rgba10x6` *(V7.1)* |
| `4` | `abgr1555` | `19` | `rg16f` | `34` | `rgba8ui` | `55` | `bstc10_hlg` *(V7.1)* |
| `5` | `alpha-masked abgr1555` | `20` | `r16f` | `35` | `rg8ui` | `56` | `rgba10x6_hlg` *(V7.1)* |
| `6` | `abgr4444` | `21` | `rgba16i` | `36` | `r8ui` | `57` | `rgb10_a2_hlg` *(V7.1)* |
| `7` | `bgr565` | `22` | `rg16i` | `39` | `bstc8` | `58` | `bstc10_pq_bt1886` *(V7.1)* |
| `8` | `r11f_g11f_b10f` | `23` | `r16i` | `40` | `d32f` | `59` | `rgba10x6_pq_bt1886` *(V7.1)* |
| `9` | `rgba32f` | `24` | `rgba16ui` | `41` | `d24` | `60` | `rgb10_a2_pq_bt1886` *(V7.1)* |
| `10` | `rg32f` | `25` | `rg16ui` | `42` | `d16` | `61` | `bstc10_hlg_bt1886` *(V7.1)* |
| `11` | `r32f` | `26` | `r16ui` | `43` | `d24s8` | `62` | `rgba10x6_hlg_bt1886` *(V7.1)* |
| `12` | `rgba32i` | `27` | `rgba8` | `44` | `s8` | `63` | `rgb10_a2_hlg_bt1886` *(V7.1)* |
| `13` | `rg32i` | `28` | `rgb8` | `45` | `rgba5551` | | |
| `14` | `r32i` | `29` | `rg8` | `46` | `bstc8_srgb` *(V7.1)* | | |

#### C. `Texture Data Formats` (7-bit, `Texture Shader State [106:100]`)
| Value | Name | Value | Name | Value | Name | Value | Name |
|---:|---|---:|---|---:|---|---:|---|
| `0` | `R8` | `18` | `RGBA16F` | `36` | `RG11_EAC` | `102` | `R16I` |
| `1` | `R8_SNORM` | `19` | `R11F_G11F_B10F` | `37` | `SIGNED_RG11_EAC` | `103` | `R16UI` |
| `2` | `RG8` | `20` | `RGB9_E5` | `38` | `RGBA8_ETC2_EAC` | `104` | `RG16I` |
| `3` | `RG8_SNORM` | `21` | `DEPTH_COMP16` | `39` | `YCBCR_LUMA` | `105` | `RG16UI` |
| `4` | `RGBA8` | `22` | `DEPTH_COMP24` | `40` | `YCBCR_420_CHROMA` | `106` | `RGBA16I` |
| `5` | `RGBA8_SNORM` | `23` | `DEPTH_COMP32F` | `48` | `BC1` | `107` | `RGBA16UI` |
| `6` | `RGB565` *(B low)* | `24` | `DEPTH24_X8` *(X low, D high)* | `49` | `BC2` | `108` | `R32I` |
| `7` | `RGBA4` *(A low)* | `25` | `R4` | `50` | `BC3` | `109` | `R32UI` |
| `8` | `RGB5_A1` *(A low)* | `26` | `R1` | `64..77` | `ASTC_4x4 .. ASTC_12x12` | `110` | `RG32I` |
| `9` | `RGB10_A2` | `27` | `S8` (unfiltered 8b) | `96` | `R8I` | `111` | `RG32UI` |
| `10` | `R16` | `28` | `S16` (unfiltered 16b) | `97` | `R8UI` | `112` | `RGBA32I` |
| `11` | `R16_SNORM` | `29` | `R32F` (unfiltered 32b) | `98` | `RG8I` | `113` | `RGBA32UI` |
| `12` | `RG16` | `30` | `RG32F` (unfiltered 64b) | `99` | `RG8UI` | `114` | `RGB10_A2UI` |
| `13` | `RG16_SNORM` | `31` | `RGBA32F` (unfiltered 128b) | `100` | `RGBA8I` | `115` | `A1_RGB5` |
| `14` | `RGBA16` | `32` | `RGB8_ETC2` | `101` | `RGBA8UI` | `116` | `RGBA10X6` *(V7.1)* |
| `15` | `RGBA16_SNORM` | `33` | `RGB8_PUNCHTHROUGH_A1` | | | `117` | `RG10X6` *(V7.1)* |
| `16` | `R16F` | `34` | `R11_EAC` | | | `118` | `R10X6` *(V7.1)* |
| `17` | `RG16F` | `35` | `SIGNED_R11_EAC` | | | | |

#### D. Internal Tile Types, Clamping & Pipeline State Enums
- **`Internal Type`:** `0 = 8i`, `1 = 8ui`, `2 = 8`, `4 = 16i`, `5 = 16ui`, `6 = 16f`, `8 = 32i`, `9 = 32ui`, `10 = 32f`.
- **`Internal BPP`:** `0 = 32`, `1 = 64`, `2 = 128`.
- **`Internal Depth Type`:** `0 = depth_32f`, `1 = depth_24`, `2 = depth_16`.
- **`Render Target Type Clamp` (V3D 7.1, 5-bit in `Render Target Part1 [31:27]`):**
  - Unclamped: `0 = 8i`, `1 = 16i`, `2 = 32i`, `4 = 8ui`, `5 = 16ui`, `6 = 32ui`, **`8 = 8`**, **`9 = 16f`**, **`10 = 32f`**.
  - Clamped: `16 = 8i_clamped`, `17 = 16i_clamped`, `18 = 32i_clamped`, `20 = 8ui_clamped`, `21 = 16ui_clamped`, `22 = 32ui_clamped`, `24 = 16f_clamp_norm ([0,1])`, `25 = 16f_clamp_pos ([0,inf))`, `26 = 16f_clamp_pq`, `27 = 16f_clamp_hlg` *(sentinel `32` = software `invalid`, not encodable in 5 bits)*.
- **`Compare Function`:** `0 = NEVER`, `1 = LESS`, `2 = EQUAL`, `3 = LEQUAL`, `4 = GREATER`, `5 = NOTEQUAL`, `6 = GEQUAL`, `7 = ALWAYS`.
- **`Blend Factor`:** `0 = ZERO`, `1 = ONE`, `2 = SRC_COLOR`, `3 = INV_SRC_COLOR`, `4 = DST_COLOR`, `5 = INV_DST_COLOR`, `6 = SRC_ALPHA`, `7 = INV_SRC_ALPHA`, `8 = DST_ALPHA`, `9 = INV_DST_ALPHA`, `10 = CONST_COLOR`, `11 = INV_CONST_COLOR`, `12 = CONST_ALPHA`, `13 = INV_CONST_ALPHA`, `14 = SRC_ALPHA_SATURATE`.
- **`Blend Mode`:** `0 = ADD`, `1 = SUB`, `2 = RSUB`, `3 = MIN`, `4 = MAX`, `5 = MUL`, `6 = SCREEN`, `7 = DARKEN`, `8 = LIGHTEN`.
- **`Stencil Op`:** `0 = ZERO`, `1 = KEEP`, `2 = REPLACE`, `3 = INCR`, `4 = DECR`, `5 = INVERT`, `6 = INCWRAP`, `7 = DECWRAP`.
- **`Primitive`:** `0 = POINTS`, `1 = LINES`, `2 = LINE_LOOP`, `3 = LINE_STRIP`, `4 = TRIANGLES`, `5 = TRIANGLE_STRIP`, `6 = TRIANGLE_FAN` (`16..22` = transform-feedback `*_TF` variants).
- **`Index Type`:** `0 = 8-bit`, `1 = 16-bit`, `2 = 32-bit`.
- **`Wrap Mode`:** `0 = REPEAT`, `1 = CLAMP`, `2 = MIRROR`, `3 = BORDER`, `4 = MIRROR_ONCE`.
- **`Filter Mode` (`Sampler State` bits `[2:0]`):** `0 = Linear`, `1 = Nearest` (independent bits for `Mag [0]`, `Min [1]`, `Mip [2]`).
- **`Border Color Mode`:** `0 = 0000`, `1 = 0001`, `2 = 1111`, `7 = Follows`.
- **`Swizzle`:** `0 = Zero`, `1 = One`, `2 = Red`, `3 = Green`, `4 = Blue`, `5 = Alpha`.
- **`Z Clip Mode` (V3D 7.1):** `0 = NONE`, `1 = MIN_ONE_TO_ONE`, `2 = ZERO_TO_ONE`.
- **`Varying Flags Action`:** `0 = unchanged`, `1 = zeroed`, `2 = set`.
- **`TMU Op`:** `0 = Write ADD / Read Prefetch`, `1 = Write SUB / Read Clear`, `2 = Write XCHG / Read Flush`, `3 = Write CMPXCHG / Read Flush`, `4 = Write UMIN / Full L1 Clear`, `5 = Write UMAX`, `6 = Write SMIN`, `7 = Write SMAX`, `8 = Write AND / Read INC`, `9 = Write OR / Read DEC`, `10 = Write XOR / Read NOT`, `15 = Regular`.

---

## 6. End-to-End Bare-Metal Frame Lifecycle Checklist (`os/platforms/rpi5/v3d/`)

This sequence brings up V3D 7.1 from cold reset to visible pixels scanned out by BCM2712 HVS/HDMI `[COMMUNITY-RE]` `[MIT-REF-VERIFIED]` `[SPEC]`:

### Phase 1 — One-Time Hardware Bring-Up
1. **Enable Power & Clock:**
   - Verify/enable `BCM2835_POWER_DOMAIN_GRAFX_V3D` via `PM_GRAFX` (`0x10_7d20_010c`, `PM_PASSWORD = 0x5a00_0000`, `PM_POWUP -> poll PM_POWOK -> clear PM_ISPOW -> set PM_V3DRSTN`).
   - Enable V3D clock (`Clock ID = 5`, 800 MHz) via VideoCore Property Mailbox if not already running.
2. **Soft-Reset V3D 7.1:**
   - Write `V3D_SMS_REE_CS` (`0x10_0203_0800`) = `0x4`; poll `(REE_CS & 0xf) != 0xa && != 0xb` (100 ms).
   - Pulse `PM_V3DRSTN` (`BIT(6)`) low then high in `PM_GRAFX`.
3. **Probe & Verify Silicon Identity:**
   - Assert `V3D_HUB_IDENT0` (`hub + 0x00008`) == `0x4255_4856` (`"VHUB"`).
   - Read `V3D_HUB_IDENT1` (`hub + 0x0000c`): assert `TVER[3:0] == 7 && REV[7:4] == 1` (`ver = 71`) and `NCORES[11:8] == 1`.
   - Read `V3D_HUB_IDENT3` (`hub + 0x00014`): record `IPREV` to distinguish C0/C1 (`7.1.2..7.1.7`) vs D0 (`7.1.10`) `GL Shader State Record` flag layout (§5.1).
   - Read `V3D_CTL_IDENT1` (`core0 + 0x00004`): log `NSLC` (`3`), `QUPS` (`4` -> 12 QPUs), `NTMU`, `VPM_SIZE`.
   - Read `V3D_MMU_DEBUG_INFO` (`hub + 0x01238`): compute `pa_width = 30 + PA_WIDTH[11:8]` (`40`), `va_width = 30 + VA_WIDTH[7:4]` (`32`).
4. **Core & GMP Baseline Init:**
   - Confirm `V3D_GMP_CFG` (`core0 + 0x00604`) = `0` (`PROT_ENABLE = 0`).
   - Write `V3D_CTL_L2TFLSTA` (`core0 + 0x00034`) = `0x0000_0000`.
   - Write `V3D_CTL_L2TFLEND` (`core0 + 0x00038`) = `0xffff_ffff`.
   - Leave `V3D_CTL_MISCCFG` (`core0 + 0x00018`) untouched (`OVRTMUOUT` not needed on V3D 7.1).
5. **Initialize MMU:**
   - Allocate zeroed, 4 KiB-aligned, physically contiguous `4 MiB` flat page table (`VA 0x0000_0000` kept invalid).
   - Write `V3D_MMU_PT_PA_BASE` (`hub + 0x01204`) = `(pt_pa >> 12) as u32`.
   - Write `V3D_MMU_CTL` (`hub + 0x01200`) = `ENABLE | PT_INVALID_ENABLE | PT_INVALID_ABORT | PT_INVALID_INT | WRITE_VIOLATION_ABORT | WRITE_VIOLATION_INT | CAP_EXCEEDED_ABORT | CAP_EXCEEDED_INT`.
   - Run full TLB + MMUC flush (§2.5.B).
6. **Configure Interrupts:**
   - Clear stale status: `V3D_HUB_INT_CLR = 0xffff_ffff`, `V3D_CTL_INT_CLR = 0xffff_ffff`.
   - Unmask Hub faults (`HUB_INT_MSK_SET = ~0`, `HUB_INT_MSK_CLR = 0x7a`) and Core events (`CTL_INT_MSK_SET = ~0`, `CTL_INT_MSK_CLR = 0x47`).

### Phase 2 — Per-Resource / Per-Frame MMU Mapping
7. Map all frame DMA buffers (BCL, RCL, TSDA, Tile Alloc pool, overflow pool, 8 B-aligned shader binaries, 32 B-aligned shader state records, uniform streams, vertex/instance/index buffers, 64 B-aligned UIF textures, and 64 B-aligned linear scanout framebuffer) into the 4 MiB page table with `PTE = V3D_PTE_VALID | [V3D_PTE_WRITEABLE] | ((pa >> 12) & 0x0fff_ffff)`.
8. Clean modified PTE cachelines + `dsb sy`, then run full TLB + MMUC flush (§2.5.B) whenever new pages were mapped or remapped.

### Phase 3 — Binning Pass (CT0 / BCL)
9. **Emit BCL into GPU-mapped buffer:**
   - `Tile Binning Mode Cfg` (`120`, 9 B: `width-1`, `height-1`, `Log2 Tile W=3, H=3` for `64×64`, initial `128 B = 1`, overflow `64 B = 0`)
   - `Start Tile Binning` (`6`, 1 B)
   - `Number of Layers` (`119`, 2 B: `0` = 1 layer)
   - `Prim List Format` (`56`, 2 B: `primitive type = 2 (Triangles)`)
   - Per draw call:
     - `Clip Window` (`107`, 9 B), `Viewport Offset` (`108`, 9 B), `Clipper XY Scaling` (`110`, 9 B — **`* 64.0`**, NOT `* 256.0`!), `Clipper Z Scale and Offset` (`111`, 9 B), `Clipper Z min/max clipping planes` (`109`, 9 B)
     - `Cfg Bits` (`96`, 4 B — V3D 7.1 layout), `Color Write Masks` (`87`, 5 B), `Blend Enables` (`83`, 2 B), `Blend Cfg` (`84`, 5 B — 8-bit RT mask), `Blend Constant Color` (`86`, 9 B)
     - `Zero All Flat Shade Flags` (`97`, 1 B), `Zero All Non-perspective Flags` (`99`, 1 B), `Zero All Centroid Flags` (`88`, 1 B)
     - `GL Shader State` (`64`, 5 B: 32 B-aligned VA of 32 B `GL Shader State Record` + `N × 16 B` attribute records)
     - `Base Vertex Base Instance` (`43`, 9 B, if non-zero)
     - For indexed draws: `Index Buffer Setup` (`44`, 9 B) followed by `Indexed Prim List` (`32`, 10 B) or `Indexed Instanced Prim List` (`34`, 14 B); for non-indexed draws: `Vertex Array Prims` (`36`, 10 B) or `Vertex Array Instanced Prims` (`38`, 14 B)
   - `Flush` (`4`, 1 B) or `Flush All State` (`5`, 1 B)
10. Clean CPU caches for all CPU-written DMA buffers (BCL, descriptors, vertices, uniforms, textures) + `dsb sy`.
11. Invalidate GPU caches (`V3D_CTL_SLCACTL = 0x0f0f_0f0f`, `TMUWCF`, `L2TFLS | FLM_FLUSH`).
12. Clear `V3D_CTL_INT_CLR = FLDONE | OUTOMEM`.
13. **Submit CT0:** Write `CT0QMA`, `CT0QMS`, `CT0QTS` (`ENABLE | tsda_va`), `CT0QBA`, and **LAST** `CT0QEA` *(launches binner!)*.
14. **Wait for `V3D_INT_FLDONE` (`BIT(1)`):**
    - On `V3D_INT_OUTOMEM` (`BIT(2)`): clear `OUTOMEM`, pop/map overflow chunk, write `V3D_PTB_BPOA = chunk_va` then `V3D_PTB_BPOS = chunk_size`, and keep waiting.
    - On any Hub fault (`MMU_PTI`, `MMU_WRV`, `MMU_CAP`, `GMPV`): dump `VIO_ADDR`, `VIO_ID`, `CT0CA`, abort frame, and run SMS+PM reset.
    - Acknowledge `V3D_CTL_INT_CLR = FLDONE`.

### Phase 4 — Rendering Pass (CT1 / RCL) & Visible Scanout
15. **Emit RCL into GPU-mapped buffer:**
    - `Tile Rendering Mode Cfg (Common)` (`121/sub-id=0`, 9 B: raw `width`, `height`, `rt_count - 1`, `Log2 Tile W/H`, `Depth-buffer disable`)
    - `Tile Rendering Mode Cfg (ZS Clear Values)` (`121/sub-id=1`, 9 B, if depth/stencil enabled)
    - `Tile Rendering Mode Cfg (Render Target Part1)` (`121/sub-id=2`, 9 B, for each RT `0..N-1`; emit `Part2` `sub-id=3` and `Part3` `sub-id=4` if >32-bpp clear)
    - `Tile List Initial Block Size` (`126`, 2 B: `1 = 128 B`, `Use auto-chained = 1`)
    - `Multicore Rendering Tile List Set Base` (`123`, 5 B: 64 B-aligned `tile_alloc_va`, set `0`)
    - `Multicore Rendering Supertile Cfg` (`122`, 9 B: grid dimensions, `Multicore Enable = 0`, `Number of Bin Tile Lists - 1 = 0`)
    - **Per tile (or via `Start Address of Generic Tile List` (`20`) + `Supertile Coordinates` (`23`) + `Tile Coordinates Implicit` (`125`)):**
      - `Tile Coordinates Implicit` (`125`, 1 B) or `Tile Coordinates` (`124`, 4 B)
      - `Clear Render Targets` (`25`, **1 B**, 0-byte payload!) **OR** `Load Tile Buffer General` (`30`, 13 B) + `End of Loads` (`26`, 1 B)
      - `Branch to Implicit Tile List` (`21`, 2 B: set `0`)
      - `Store Tile Buffer General` (`29`, 13 B: `Buffer to Store = 0 (RT0)`, `Memory Format = 0 (Raster)` for linear HDMI scanout or `4/5 (UIF)` for RTT, `Output Image Format = 27 (rgba8)`, `R/B swap = 1` for `XRGB8888`, `Height in UB or Stride = fb_stride_bytes`, `Address = fb_gpu_va`)
      - `End of Tile Marker` (`27`, 1 B)
    - `End of rendering` (`13`, 1 B)
16. Clean CPU caches for RCL buffer + `dsb sy`; clear `V3D_CTL_INT_CLR = FRDONE`.
17. **Submit CT1:** Write `CT1QBA`, then **LAST** `CT1QEA` *(launches renderer!)*.
18. **Wait for `V3D_INT_FRDONE` (`BIT(0)`):** Monitor Hub faults concurrently; on `FRDONE`, acknowledge `V3D_CTL_INT_CLR = FRDONE`.
19. **Flush GPU Writes to DRAM (`clean_caches`):** Write `L2TCACTL = TMUWCF (BIT(8))`, poll bit 8 clear; write `L2TCACTL = L2TFLS (BIT(0)) | (FLM_CLEAN (2) << 1)`, poll bit 0 clear; execute `dsb sy` (and `dc ivac` if CPU reads back cached RAM).
20. **Present / Scanout:** Flip the BCM2712 HVS display list pointer to the linear framebuffer physical address; pixels are now visible on HDMI!

---

## 7. Remaining Live Pi 5 Hardware Verification Probes (`[PROVISIONAL]`)

All CLE packet opcodes, byte lengths, bitfield ranges, memory descriptor layouts, and format/state enum integers in §§4–5 are now locked down `[MIT-REF-VERIFIED]`. Only the following runtime/silicon probes remain for first-boot bring-up on live BCM2712 hardware:

1. **Silicon Identity & Stepping (`HUB_IDENT0..3`, `CTL_IDENT0..2`, `MMU_DEBUG_INFO`, `HUB_UIFCFG`):** Record live readbacks on owned Pi 5 boards, specifically `HUB_IDENT3.IPREV` to confirm C0/C1 (`7.1.2..7.1.7`) vs D0 (`7.1.10`) stepping for `GL Shader State Record` bytes `0..2` (§5.1) and `V3D 7.1.5+` `Texture Shader State` `R/B swap` bit 32 (§5.3).
2. **Live FDT Interrupt & PM Cold-Boot Handshake:** Confirm V3D GIC SPIs (`249`/`250`) against live DTB (vs `mip1`), confirm whether `PM_GRAFX` cold power-on needs `PM_MEMREP`/`PM_MRDONE`/`PM_ISFUNC` handshaking, and verify Mailbox Clock ID `5` (`V3D`) rate bounds.
3. **`Render Target Part1.Stride` & `Color Write Masks` Polarity:** Confirm the exact hardware unit of `Render Target Part1.Stride` (`bits [24:18]`, `minus_one`) for a `64×64` 32-bpp tile in on-chip SRAM (and confirm `Color Write Masks` (`87`) bit polarity: `0` = enable vs `1` = mask) via first clear+triangle pixel readback.
4. **TMU Linear vs UIF Sampling & `UIF_XOR` Threshold:** Confirm whether V3D 7.1 TMU requires UIF swizzling (`UIF_NO_XOR`/`UIF_XOR`) for 2D texture sampling (rather than `Raster`) and verify the exact `UIF_XOR` vertical height threshold (`>= 4` vs `>= 16` UIF blocks) on textured quad readback.
