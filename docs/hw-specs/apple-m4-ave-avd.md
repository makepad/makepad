# Apple M4 (`t8132`) Hardware Video & Media Engines: `AVE`, `AVD`, `SCALER0`, and `JPEG0/1`

> **Provenance & Clean-Room Status:** Strictly factual Stage-A hardware specification per
> `docs/legal/PROVENANCE-AND-CLEAN-ROOM.md`. All register bases, sizes, DART stream IDs,
> interrupt numbers, firmware segment bounds, and PMGR power-domain addresses below are
> `[DT-VERIFIED]` from live owned `t8132` hardware ADT telemetry and factual architectural specs.
> Contains **zero** third-party source code, driver excerpts, or proprietary tables.

---

## 1. Overview & Engine Topology (`t8132`, Base M4)

Base M4 (`t8132`, `/arm-io` parent bus translation base `0x2_0000_0000`) provides four distinct
hardware media engines, each backed by a Gen3 `dart,t8110` IOMMU operating in **4-level 16 KiB
translation mode** (`vm-base = 0x100_0000_0000`, `vm-size = 0x300_0000_0000`, `DART_TCR` bit `3`
set, `L0 -> L1 -> L2 -> 16 KiB page`):

| Engine | ADT Path | `compatible` | Architecture | DART (`dart-id`) | Primary Use in MakepadOS |
|---|---|---|---|---|---|
| **`AVE`** | `/arm-io/ave` | `ave2` | ASC/RTKit firmware + MMIO/SRAM | `/arm-io/dart-ave` (`0x19`) | Hardware H.264 / H.265 video encoder (DeskLink) |
| **`AVD`** | `/arm-io/avd` | `avd,t8103` (`avd-version = 4`) | Direct MMIO + PIODMA (no RTKit) | `/arm-io/dart-avd` (`0x1a`) | Hardware H.264 / H.265 / AV1 video decoder |
| **`SCALER0`** | `/arm-io/scaler0` | `scaler,t8101`, `scaler,s5l8960x` (`hardware-version = 20`) | Direct MMIO + PIODMA (no RTKit) | `/arm-io/dart-scaler` (`0x16`) | Hardware CSC (BGRA/RGBA <-> NV12/P010) & scaling |
| **`JPEG0/1`** | `/arm-io/jpeg0`, `/arm-io/jpeg1` | `jpeg,t8101`, `jpeg,s5l8920x` | Direct MMIO | `/arm-io/dart-jpeg0` (`0x17`), `dart-jpeg1` (`0x18`) | Hardware JPEG encode/decode |

*(Note: base `t8132` does not include a ProRes hardware accelerator node; ProRes blocks are present
only on higher-tier `t6040`/`t6041` SoCs.)*

---

## 2. `AVE` — Apple Video Encoder (`/arm-io/ave`) `[DT-VERIFIED]`

### 2.1 MMIO Register Windows

| `reg` Index | Physical Base | Size | Function / Notes | EL2 Watchpoint Policy |
|---|---|---|---|---|
| `reg[0]` | `0x4_2110_0000` | `0x45_c000` | Core `AVE` encoder register bank | Watch (`w,trace` or `rw,trace`) |
| `reg[1]` | `0x4_2180_0000` | `0x80_0000` | Secondary `AVE` SRAM / register aperture | Watch (`w,trace`) |
| `reg[2]` | `0x4_2105_0000` | `0x4000` | **ASC / RTKit mailbox & doorbell block** | **Primary watch + `DOORBELL_DUMP`** |
| `reg[3]` | `0x3_8070_8000` | `0x4000` | **Shared PMGR `VENC_*` PS bank** | **SKIP in generic MMIO watch** (inside `/arm-io/pmgr`) |
| `reg[4]` | `0x4_2000_0000` | `0x100_0000` | `AVE` fabric / firmware / SRAM window | Watch (`w,trace`) |

- **AIC3 External IRQs:** `0x3ca`, `0x3c4`, `0x3c3`, `0x3c6`, `0x3c5`.
- **Firmware (`pre-loaded = 1`, `segment-names = "__TEXT;__DATA"`):**
  Two 32-byte `segment-ranges` descriptors `(phys, iova, remap, size, flags)`:
  - `__TEXT`: `iova = 0x0`, `remap = 0x100_0000_0000`, `size = 0x14_8000`, `flags = 1`
  - `__DATA`: `iova = 0x14_8000`, `remap = 0x100_0014_8000`, `size = 0x12_c000`, `flags = 0`
  *(Physical load addresses are discovered dynamically from live ADT `segment-ranges`.)*

### 2.2 IOMMU (`/arm-io/dart-ave`, `dart-id = 0x19`)

- **Register Banks:**
  - `reg[0]`: `0x4_2108_0000` (`0xc000`) — `TRAD/DART` (primary translation instance; snoop target)
  - `reg[1]`: `0x4_210a_0000` (`0xc000`) — `TRAD1/CPUDART`
  - `reg[2]`: `0x4_2109_4000` (`0x4000`) — `UMMS/SMMU`
  - `reg[3]`: `0x4_210b_0000` (`0x4000`) — `FPAD1/CPU_DAPF`
  - `reg[4]`: `0x3_8079_c000` (`0x4000`) — Shared `FPAG/PS_PROT` (slices `10, 11`; **never blind-shield**)
- **AIC3 IRQ:** `0x3c7`.
- **Stream IDs:** `sid = [0, 15]` (`mapper-ave` on SID `0`, `bypass-15`, `remap = 1`).
- **Address Space:** `vm-base = 0x100_0000_0000`, `vm-size = 0x300_0000_0000` (4-level DART).

### 2.3 PMGR Power-Domain Dependency Chain

| PMGR Device ID | Name | PS Register PA | Parent |
|---|---|---|---|
| `0x4e` | `VENC_SYS` (via virtual `VENC-SYS-V` `0x14f`) | `0x3_8070_0308` | `0x23` (`MEDIA`) |
| `0xac` | `VENC_DMA` (via virtual `VENC-DMA-V` `0x180`) | `0x3_8070_8000` | `0x4e` (`VENC_SYS`) |
| `0xad` | `VENC_PIPE4` | `0x3_8070_8008` | `0xac` (`VENC_DMA`) |
| `0xae` | `VENC_PIPE5` | `0x3_8070_8010` | `0xac` (`VENC_DMA`) |
| `0xaf` | `VENC_ME0` (via virtual `VENC-ME0-V` `0x189`) | `0x3_8070_8018` | `0xac` (`VENC_DMA`) |
| `0xb0` | `VENC_ME1` (via virtual `VENC-ME1-V` `0x18a`) | `0x3_8070_8020` | `0xaf` (`VENC_ME0`) |

---

## 3. `AVD` — Apple Video Decoder (`/arm-io/avd`) `[DT-VERIFIED]`

### 3.1 MMIO, Interrupts & Architecture

- **MMIO `reg[0]`:** `0x3_a000_0000` (`0x140_4000`, 20.0 MiB unified register/command/SRAM aperture).
- **Version:** `compatible = "avd,t8103"`, `avd-version = 4` (M4 adds hardware AV1 decode alongside H.264/H.265).
- **Execution Model:** Direct MMIO + PIODMA command submission (no RTKit/ASC firmware mailbox).
- **AIC3 External IRQs:** `0x3b4`, `0x3b5`.
- **Reset Function:** `function-avd_reset` (`ARST` device `0x9d`).

### 3.2 IOMMU (`/arm-io/dart-avd`, `dart-id = 0x1a`)

- **Register Banks:**
  - `reg[0]`: `0x3_a102_0000` (`0x20000`) — `TRAD/DART` (snoop target)
  - `reg[1]`: `0x3_8079_c000` (`0x4000`) — Shared `FPAG/PS_PROT` (slice `40`; **never blind-shield**)
- **AIC3 IRQ:** `0x3bb`.
- **Stream IDs:** `sid = [0, 1, 2]` (`mapper-avd` `0`, `mapper-avd-piodma` `1`, `mapper-avd-adsbuf` `2`), `ignore-secondary`.
- **Address Space:** `vm-base = 0x100_0000_0000`, `vm-size = 0x300_0000_0000` (4-level DART).

### 3.3 PMGR Power-Domain Chain

| PMGR Device ID | Name | PS Register PA | Parent |
|---|---|---|---|
| `0x9d` | `AVD_SYS` (via virtual `AVD-SYS-V` `0x133`) | `0x3_8070_0580` | `0x38` |

---

## 4. `SCALER0` — Hardware Color-Space Converter & Scaler (`/arm-io/scaler0`) `[DT-VERIFIED]`

### 4.1 MMIO, Interrupts & Architecture

| `reg` Index | Physical Base | Size | Function / Notes |
|---|---|---|---|
| `reg[0]` | `0x5_0500_0000` | `0x3_8000` | Core `SCALER0` register bank (`hardware-version = 0x14` / 20) |
| `reg[1]` | `0x5_0521_0000` | `0x4000` | PIO / DMA control block |
| `reg[2]` | `0x5_0520_4000` | `0x4000` | Companion control block |
| `reg[3]` | `0x5_0400_0000` | `0x8000` | Fabric / auxiliary block |

- **Execution Model:** Direct MMIO + PIODMA descriptor submission (no RTKit/ASC).
- **AIC3 External IRQs:** `0x410`, `0x412`.
- **Reset Function:** `function-device_reset` (`ARST` device `0x99`).

### 4.2 IOMMU (`/arm-io/dart-scaler`, `dart-id = 0x16`)

- **Register Banks:**
  - `reg[0]`: `0x5_0526_0000` (`0x20000`) — `TRAD/DART` (snoop target)
  - `reg[1]`: `0x3_8079_c000` (`0x4000`) — Shared `FPAG/PS_PROT` (slice `34`; **never blind-shield**)
- **AIC3 IRQ:** `0x411`.
- **Stream IDs:** `sid = [0, 1]` (`mapper-scaler` `0`, `mapper-scaler-piodma` `1`), `manual-availability = 1`.
- **Address Space:** `vm-base = 0x100_0000_0000`, `vm-size = 0x300_0000_0000` (4-level DART).

### 4.3 PMGR Power-Domain Chain

| PMGR Device ID | Name | PS Register PA | Parent |
|---|---|---|---|
| `0x99` | `MSR` (via virtual `MSR-V` `0x147`) | `0x3_8070_0560` | `0x98` |
| `0x9a` | `MSR_ASE_CORE` | `0x3_8070_0568` | `0x99` (`MSR`) |

---

## 5. `JPEG0` & `JPEG1` (`/arm-io/jpeg0`, `/arm-io/jpeg1`) `[DT-VERIFIED]`

- **`/arm-io/jpeg0`:** `reg[0] = 0x3_a500_0000` (`0x4000`), IRQ `0x3fb`; `/arm-io/dart-jpeg0` (`dart-id = 0x17`, `reg[0] = 0x3_a502_0000`, `0xc000`, IRQ `0x3fc`, FPAG slice `38`, SID `0`).
- **`/arm-io/jpeg1`:** `reg[0] = 0x3_a506_0000` (`0x4000`), IRQ `0x3fe`; `/arm-io/dart-jpeg1` (`dart-id = 0x18`, `reg[0] = 0x3_a508_0000`, `0xc000`, IRQ `0x3ff`, FPAG slice `39`, SID `0`).
- **Shared PMGR PS Reg:** `JPG` (`0x9c`) = `0x3_8070_0578` (parent `0x38`).

---

## 6. Clean-Room EL2 Live Capture Procedure (Zero-Reboot, M1–M5 Generic)

Once macOS boots under `apple_hv` (Stage 1 RO NVMe or Stage 2 isolated partition), live hardware
protocols are captured without rebooting using `apple-img hv` over `MAKEPAD1` USB-C:

1. **Arm hot-selectable ADT watchpoints + DART snoopers (chip-generic M1–M5):**
   ```sh
   apple-img hv <dev> watch-preset <adt_file> ave w,trace,doorbell --dump-len 128
   apple-img hv <dev> watch-preset <adt_file> avd w,trace,doorbell --dump-len 128 --start-id 120
   apple-img hv <dev> watch-preset <adt_file> scaler0 w,trace,doorbell --dump-len 128 --start-id 140
   ```
   `watch-preset` resolves every non-PMGR `reg` aperture and paired `dart-*` instance from the
   target ADT, skipping shared `/arm-io/pmgr` pages (`0x3_8070_8000`, `0x3_8079_c000`) automatically.
2. **Stream live MMIO, DART mapping, and doorbell DMA dumps:**
   ```sh
   apple-img hv <dev> trace-follow video_trace.log --interval-ms 50
   ```
3. **Translate & extract full command rings, firmware tables, and pixel/bitstream buffers on demand:**
   ```sh
   apple-img hv <dev> dart-translate <dart_pa> <sid> <iova>
   apple-img hv <dev> dart-dump <dart_pa> <sid> <iova> <len> cmdbuf.bin
   ```

*(Sections 7+ below document factual live-captured `t8132` hardware register layouts and boot
sequences observed under our clean-room EL2 hypervisor.)*

---

## 7. Live-Verified `t8132` Media Fabric, QoS Arbiter & Boot Init Sequences `[VERIFIED-HW]`

Captured directly on owned M4 (`t8132`) hardware under `apple_hv` Stage 0 (`11,673` MMIO ops,
`331` DART updates across `AVE`, `AVD`, and `SCALER0`, zero storage access).

### 7.1 Unified Media Fabric Power / Clock Control (`+0x104`, `+0x108`)

`AVE` (`reg[4] = 0x4_2000_0000`), `AVD` (`reg[0] = 0x3_a000_0000`), and `SCALER0`
(`reg[3] = 0x5_0400_0000`) share an identical 32-bit fabric wake/sleep register pair:

| Offset | Role | Wake Sequence (RMW) | Idle / Sleep Sequence (RMW) |
|---|---|---|---|
| `+0x104` | Fabric power / active gate | `0x10000 -> 0x10001` (set bit `0`) | `0x10001 -> 0x10000` (clear bit `0`) |
| `+0x108` | Fabric clock / link control | `0x41336 -> 0x41337` (set bit `0`) | `0x41337 -> 0x41336` (or `0x41331 -> 0x41330` on `SCALER0`) |

### 7.2 Unified Media Bandwidth Arbiter / QoS Block

`SCALER0` (`reg[2] = 0x5_0520_4000`, base `+0x000`) and `AVE` (`reg[0]+0xdc000 = 0x4_211d_c000`)
expose the same memory-client QoS arbiter register layout:

| Relative Offset | Function | `SCALER0` Boot Value | `AVE` Boot Value |
|---|---|---|---|
| `+0x000` | Arbiter global enable | `0x101` | `0x100 -> 0x101` |
| `+0x004` | Burst / window config | `0x1000` | `0x40 -> 0x1000` |
| `+0x008` / `+0x014` | Aux control | `0x0` / `0x0` | `—` / `0x0` |
| `+0x400` | Arbiter mode / enable | `0xe01` | `0x2900 -> 0xa2900 -> 0xa2903` |
| `+0x404, +0x408, ...` | Per-client port enable (`u32 = 1`) | `+0x404..+0x438` (14 ports) | `+0x404..+0x4a0` (40 ports) |
| `+0x724..` | Per-client QoS weights (`u32` pairs) | `+0x724..+0x790` | `+0x744..+0x868` |

### 7.3 `SCALER0` (`hardware-version = 0x14`) Boot Initialization `[VERIFIED-HW]`

Observed initialization sequence across `reg[0..3]` (`0x5_0500_0000`, `0x5_0521_0000`,
`0x5_0520_4000`, `0x5_0400_0000`):

1. **Core Reset & Version Probe (`reg[0]`):**
   - `W32 +0x04 = 0x1`, `W32 +0x04 = 0x0` (soft reset pulse).
   - `R32 +0x00 -> 0x010e0037` (`SCALER_HW_VERSION`).
   - `W32 +0x7c = 0x1` (DPG select).
2. **PIODMA Probe & Config (`reg[1]`):**
   - `R32 +0xb4 -> 0x00050000` (`APIODMA` version `5,0`: `pio_header_size = 4`,
     `next_ptr_header_size = 16`, `rsvd_count = 5`).
   - `RMW +0x00: 0x2 -> 0x0`; `RMW +0x10..+0x20: 0xfff2, 0xfff2, 0xfff3, 0xfff0, 0xfff0`.
3. **Fabric Tunables (`reg[3]`):**
   - Wake fabric (`+0x104`, `+0x108`), write `+0x330/+0x334 = 0xffff`, `+0x000..+0x038`
     channel limits (bit `31` enable + burst fields), `+0x100 = 0xff`, `+0x304 = 0x04040000`,
     `+0x314 = 0xc0000140`, `+0x31c = 0xc00005a0`, `+0x408 = 0x00100031`,
     `+0xa00 = 0x7fffffff`, `+0x400c = 0x0`.
4. **Bandwidth Arbiter (`reg[2]`):** Program `+0x400..+0x790`, then enable `+0x000 = 0x101`,
   `+0x004 = 0x1000`, `+0x008 = 0`, `+0x014 = 0`, and sleep fabric until first job submission.

### 7.4 `AVE` (`ave2`) Boot Initialization `[VERIFIED-HW]`

1. Wake fabric (`reg[4]+0x104/+0x108`).
2. `W32 reg[2]+0x118 = 0x1` (ASC mailbox control/enable).
3. Program `AVE` QoS arbiter (`reg[0]+0xdc000..+0xdc868`), finishing with `+0xdc400 = 0xa2903`,
   `+0xdc000 = 0x101`.
4. Map pre-loaded firmware segments into `dart-ave` SID `0` (4-level DVA):
   - `__TEXT` RO at `0x100_0000_0000` (`0x14_8000` B),
   - `__DATA` RW at `0x100_0014_8000` (`0x12_c000` B),
   - `144 KiB` dynamic heap/ring RW at `0x100_0027_8000..0x100_0029_c000`.
5. Sleep fabric (`reg[4]+0x104 = 0x10000`, `+0x108 = 0x41336`). RTKit v12 ASC firmware boots
   lazily on the first userspace encode session open.

### 7.5 `AVD` (`avd-version = 4`) Cortex-M3 Coprocessor & PIODMA Layout `[VERIFIED-HW]`

On `t8132`, `AVD v4` (`reg[0] = 0x3_a000_0000`, size `0x140_4000`) embeds an internal ARM
Cortex-M3 (Thumb-2) controller alongside its PIODMA engine and `dart-avd` (`+0x1020000..+0x1040000`):

| Offset (from `0x3_a000_0000`) | Role | Observed Values / Notes |
|---|---|---|
| `+0x0000104` / `+0x0000108` | Media fabric wake/sleep | Same as §7.1 |
| `+0x1002014` | `ADS_STATUS` (DRM sideband) | `bits [22:19]` = time/chipID/boardID/ecID valid (FairPlay DRM only; clear decode needs none) |
| `+0x1020000..+0x1040000` | Embedded `dart-avd` TRAD | SID `1` (`piodma`) maps `16 × 256 KiB` work rings (`0x100_0000_0000`, stride `0xc0000`) |
| `+0x1070000..+0x1080000` | `AVD` PIODMA control | Command submission ring registers |
| `+0x1080000..+0x1094000` | Cortex-M3 `IMEM` SRAM | Thumb-2 vector table + firmware uploaded word-by-word while `+0x10a8008 == 0xe` |
| `+0x1094000..+0x109a168` | Cortex-M3 `DMEM` SRAM | Context/queue state (`+0x109508c/90` Decode Q R/W ptrs; `+0x1096894/98` Output Q R/W ptrs) |
| `+0x10a8008` | Cortex-M3 reset control | `0xe` = hold in reset during IMEM upload; `0x0` = release reset / start M3 |
| `+0x10a8098` / `+0x10a8010` / `+0x10a8048` | M3 clock/boot/IRQ clear | `1`, `0`, `0` during reset hold prior to IMEM upload |
| `+0x1100000` / `+0x1100004` | `AVD_VERSION` / `AVD_CAPS` | `0x00040010` / `0x000f3144` on `t8132` |
| `+0x1400014` / `+0x1400018` / `+0x140004c` | Wrapper idle & clock gates | `W32 +0x1400014 = 1` exits wrapper idle |

---

## 8. `SCALER0` (`IOSA` `0x010e0037`) & `APIODMA 5.0` Live Frame Submission Spec `[VERIFIED-HW]`

Captured end-to-end on owned `t8132` hardware executing real 640×360 BGRA -> 640×360 NV12 (`81.9 us/frame`)
and 640×360 BGRA -> 320×180 NV12 (`2x` downscale) jobs under EL2 Stage-2 watchpoints + live `dart-dump`
of the 128 KiB `APIODMA 5.0` command buffer.

### 8.1 `dart-scaler` (`0x5_0526_0000`) Stream ID Assignment

| Stream ID | Role | Observed 4-Level DVA Layout |
|---|---|---|
| `SID 0` | Pixel surfaces (source BGRA & destination NV12 Y/UV) | 16 KiB-aligned RW mappings starting at `0x100_0000_0000` (destination NV12 at `0x100_0000_0000`, source BGRA at `0x100_0005_c000` for 640×360) |
| `SID 1` | Persistent `APIODMA 5.0` command-list buffer | `128 KiB` RW buffer mapped at `0x100_0000_0000..0x100_0002_0000` |

### 8.2 `APIODMA 5.0` (`reg[1]` = `0x5_0521_0000`) Per-Frame Submission Sequence

Per frame (after core wake `reg[0]+0x178 = 1`, `reg[0]+0x018 = 0x3e1b`, and `reg[1]+0x008 = 0x3df`,
`reg[1]+0x000 = 0`, `reg[1]+0x010..+0x020 = [0xfff2, 0xfff2, 0xfff3, 0xfff0, 0xfff0]`):

1. **Target MMIO Windows (`+0x024..+0x030`, high words `+0x0f0..+0x0fc`):**
   Four 64 KiB target windows addressed by `win[31:30]` inside command-list headers, encoded as `(pa >> 4)`:
   - `win 0`: `+0x024 = (scaler0_reg0_pa + 0x00000) >> 4` (`0x50500000`), `+0x0f0 = 0`
   - `win 1`: `+0x028 = (scaler0_reg0_pa + 0x10000) >> 4` (`0x50501000`), `+0x0f4 = 0`
   - `win 2`: `+0x02c = (scaler0_reg0_pa + 0x20000) >> 4` (`0x50502000`), `+0x0f8 = 0`
   - `win 3`: `+0x030 = (scaler0_reg0_pa + 0x30000) >> 4` (`0x50503000`), `+0x0fc = 0`
2. **Command-List Pointer & Doorbell:**
   - `+0x050 = cmd_dva >> 32` (`0x100` for `0x100_0000_0000`)
   - `+0x04c = cmd_dva & 0xffff_ffff` (`0x0`)
   - `+0x0d8 = frame_seq` (`1, 2, 3, ...` monotonically increasing sequence tag)
   - `+0x054 = ((word_count) << 8) | 0x11` (doorbell + total 32-bit word count: `0x12c11` = `300` words = `1,200 B` for 1:1 CSC)
3. **Completion IRQ Arm & Ack:**
   - Arm: `reg[1]+0x008 = 0x0`, `reg[1]+0x004 = 0x41`
   - On completion interrupt: `reg[0]+0x01c = 0x1` (W1C frame-done ack)

### 8.3 `APIODMA 5.0` Command-List Instruction Encoding (`u32 LE` stream)

Each packet consists of one 32-bit header word followed by `N` 32-bit register data words:

```
bits [1:0]   = opcode (`1` = burst 32-bit MMIO write to target window)
bits [15:2]  = byte offset within selected 64 KiB target window (`reg_off = hdr & 0xfffc`)
bits [29:16] = extra_bytes (`(N - 1) * 4`, so `N = (((hdr >> 16) & 0x3fff) / 4) + 1` consecutive registers)
bits [31:30] = window index `win` (`0..3`, selecting `reg[0] + win * 0x10000`)
```

### 8.4 Verified `SCALER0` (`reg[0]`) Frame Register Map (BGRA -> NV12)

Decoded directly by diffing live 1:1 (`640x360 BGRA -> 640x360 NV12`) vs `2x` downscale
(`640x360 BGRA -> 320x180 NV12`) `APIODMA 5.0` command buffers:

| Window & Offset | Width | Role | 1:1 (`640x360 -> 640x360`) | `2x` (`640x360 -> 320x180`) |
|---|---|---|---|---|
| `win0 +0x0080` | `u32` | Frame commit / start trigger | `0x00000001` (last command) | `0x00000001` |
| `win0 +0x0198..+0x019c` | `u64` | Source plane 0 DVA (`lo, hi`, BGRA) | `0x100_0005_c000` | `0x100_0001_c000` |
| `win0 +0x01d8` | `u32` | Source plane 0 stride (bytes) | `2560` (`0x0a00`) | `2560` (`0x0a00`) |
| `win0 +0x01f8` | `u32` | Input channel swizzle | `0x03020100` (BGRA) | `0x03020100` |
| `win0 +0x01fc..+0x0200` | `2xu32` | Source total width, height | `640, 360` | `640, 360` |
| `win0 +0x0234/+0x0238/+0x023c` | `3xu32` | Source per-plane widths | `640, 640, 640` | `640, 640, 640` |
| `win0 +0x0244/+0x0248/+0x024c` | `3xu32` | Source per-plane heights | `360, 360, 360` | `360, 360, 360` |
| `win0 +0x0290..+0x0294` | `u64` | Destination plane 0 DVA (`lo, hi`, NV12 Y) | `0x100_0000_0200` | `0x100_0000_0200` |
| `win0 +0x0298..+0x029c` | `u64` | Destination plane 1 DVA (`lo, hi`, NV12 UV) | `0x100_0003_8600` (`+0x38400`) | `0x100_0000_e800` (`+0xe600`) |
| `win0 +0x02c0` / `+0x02c4` | `2xu32` | Destination Y stride / UV stride (bytes) | `640, 640` | `320, 320` |
| `win0 +0x02d8` | `u32` | Output channel swizzle | `0x03000102` (NV12) | `0x03000102` |
| `win0 +0x02dc..+0x02e0` | `2xu32` | Destination total width, height | `640, 360` | `320, 180` |
| `win0 +0x0308` / `+0x0314` | `2xu32` | Destination luma (Y) width, height | `640, 360` | `320, 180` |
| `win0 +0x030c` / `+0x0318` | `2xu32` | Destination chroma (UV) width, height | `320, 180` | `160, 90` |
| `win0 +0x0310` / `+0x031c` | `2xu32` | Destination plane 2 width, height | `640, 360` | `320, 180` |
| `win0 +0x100c/+0x1010/+0x1014/+0x1018/+0x1020/+0x1024` | `u32` | Horizontal scale ratios (`Q10.22`, `1.0 = 0x00400000`) | `0x00400000` (1.0×) | `0x00800000` (2.0×) / `0x00200000` (0.5× inv) |
| `win0 +0x200c/+0x2010/+0x2014/+0x2018/+0x2020/+0x2024` | `u32` | Vertical scale ratios (`Q10.22`, `1.0 = 0x00400000`) | `0x00400000` (1.0×) | `0x00800000` (2.0×) / `0x00200000` (0.5× inv) |
| `win0 +0x3800` | `u32` | CSC unit control (`0x000e0000` cfg -> `0x000e0003` enable) | `0x000e0003` | `0x000e0003` |
| `win0 +0x3814..+0x3834` | `9xi16` | 3×3 RGB->YCbCr CSC matrix (`Q0.12` signed LE in low 16b) | BT.709 video range: `[748, 2516, 254; -412, -1387, 1799; 1799, -1634, -165]` | Same |
| `win0 +0x3838..+0x3840` | `3xu32` | CSC output offsets `(Y, Cb, Cr)` | `0x00101000, 0x00802000, 0x00802000` (`+16, +128, +128`) | Same |

---

## 9. `AVE` (`t8132`) Live Hardware Boot, Mailbox & Command Ring Spec `[VERIFIED-HW]`

Captured end-to-end on owned `t8132` hardware executing live `640x360` NV12 H.264 and HEVC hardware encodes
(`UsingHardwareAcceleratedVideoEncoder=1`, 3 frames each, 0 errors) under EL2 Stage-2 watchpoints + live
`dart-dump` of the active `dart-ave` (`0x4_2108_0000`, `SID 0`) shared-memory rings while the session remained live.

### 9.1 Hardware Aperture Roles (`t8132`)

| Aperture | Base PA (`t8132`) | Role |
|---|---|---|
| `ave.reg[0]` | `0x4_2110_0000` (`+0x45c000`) | Encoder pipeline clock/QoS registers (`+0xdc004..+0xdc850`) |
| `ave.reg[1]` | `0x4_2180_0000` (`+0x800000`) | Coprocessor CPU control & timer (`+0x360020` timebase freq `24_000_000 Hz`, `+0x378000` 64-bit tick counter, `+0x600044` `CPU_CONTROL`, `+0x600048` `CPU_STATUS`, `+0x600400`, `+0x600808`) |
| `ave.reg[2]` | `0x4_2105_0000` (`+0x004000`) | Host-to-firmware 4-word boot mailbox (`+0x18..+0x24`), doorbell (`+0x0c`), W1C IRQ/status (`+0x10`), gate (`+0x118`) |
| `ave.reg[4]` | `0x4_2000_0000` (`+0x1000000`) | Fabric / QoS clock control (`+0x000..+0xb04`, `+0x4008..+0x4034`; enable bit 0 on `+0x104`/`+0x108`) |
| `dart-ave` | `0x4_2108_0000` (`+0x00c000`) | 4-level `SID 0` IOVA space (`__TEXT` RO at `0x100_0000_0000`, `__DATA` RW at `0x100_0014_8000`, shared ring & surfaces above `0x100_002a_0000`) |

### 9.2 Verified 5-Stage Firmware Boot & IPC Handshake (`ave.reg[1]` + `ave.reg[2]`)

1. **Fabric & Mailbox Release:** Enable fabric bits (`ave[4]+0x104 |= 1`, `ave[4]+0x108 |= 1`), program QoS defaults, and clear mailbox gate `ave[2]+0x118 = 0`.
2. **Pre-Boot Mailbox & CPU Start:**
   - Write protocol magic `ave[2]+0x0018 = 0x0804_2006`, shared ring DVA low `ave[2]+0x001c = ring_iova as u32`, DVA high `ave[2]+0x0020 = (ring_iova >> 32) as u32` (`0x100`).
   - Release coprocessor CPU: `ave[1]+0x600808 = 1`, `ave[1]+0x600044 = 0`, `ave[1]+0x600400 = 0x10000`, `ave[1]+0x600044 = 0x10` (`RUN`).
3. **Stage-1 Ready & Stage-2 Shared Heap Handshake:**
   - Firmware asserts `ave[2]+0x0010` bit `0` (`0x1`); host W1C acks `ave[2]+0x0010 = 1` and reads `MSG0 (+0x18) = 2` (`num_channels`), `MSG1 (+0x1c) = 0x1f280` (firmware descriptor/state offset), `MSG2 (+0x20) = 0x100` (`ipc_ch_entry_size` = 256-byte 64-bit channel descriptor stride), and `MSG3 (+0x24) = 0xc0000` (768 KiB firmware heap allocation request).
   - Host writes `ave[2]+0x0028 = 0`, `+0x002c = 0`, `+0x0018 = ring_iova as u32`, `+0x001c = (ring_iova >> 32) as u32`, `+0x0020 = 0x0140_0000` (20 MiB shared IPC heap), `+0x0024 = 0`, and rings doorbell **`ave[2]+0x000c = 1`**.
4. **Stage-3/4a/4b Internal Ring Sync & Boot-Init Struct:**
   - Firmware maps the 20 MiB `ring_iova` region into its 64-bit firmware VA space and signals `ave[2]+0x0010 = 1` with `boot_fw_va_base = ((MSG1 as u64) << 32) | (MSG0 as u64)` (observed on macOS: `MSG0 = 0x8002_4000`, `MSG1 = 0xffff_ffff` -> `0xffff_ffff_8002_4000`, mapping `ring_iova + 0x0000`).
   - Host allocates & DART-maps (`SID 0`) the 768 KiB (`MSG3 = 0xc0000`) `fw_heap_dva` buffer, zeroes and populates the 44-byte (`0x50`-byte zeroed) exchange/boot-init struct at `ring_iova + 0x00c0` (§9.4), D-cache cleans it, and replies `MSG0 = (boot_fw_va_base + 0xc0) as u32`, `MSG1 = (boot_fw_va_base >> 32) as u32` (`0xffff_ffff`), `MSG2 = 0`, `MSG3 = 0`, doorbell `ave[2]+0x000c = 1`.
   - Firmware populates the channel descriptor table at `ipc_ch_buf_fw_va` (`boot_fw_va_base + 0x28000`) and signals `ave[2]+0x0010 = 1` (`MSG0/MSG1 = ipc_ch_buf_fw_va`, `MSG2 = 0x12_c000`); host writes `+0x24 = 0x0804_2006`, waits for `+0x24 == 0`, verifies `+0x34 == 1`, and cache-invalidates `ring_iova + 0x28000`.
5. **Steady-State Doorbells & Shutdown:**
   - **Host -> Firmware command doorbell:** `ave[2]+0x000c = 0x2`.
   - **Firmware -> Host completion / async status (`ave[2]+0x0010`):** bit `1` (`0x2`) = command completion (W1C ack `ave[2]+0x0010 = 0x2`); bit `3` (`0x8`) = firmware log/async event (W1C ack `ave[2]+0x0010 = 0x8`, then echo `ave[2]+0x000c = 0x8`).
   - **Clean Shutdown:** `ave[2]+0x0018 = 0`, `ave[2]+0x000c = 0x2`, poll `ave[1]+0x600048` transition `0x6c -> 0x6e` (WFI/halted), verify `ave[2]+0x0018 == 0x0804_2006`, clear `+0x10 = 0`, set `+0x118 = 1`, and clear fabric bit 0 on `ave[4]+0x104`/`+0x108`.

### 9.3 Shared-Memory Channel & H.264 Session Command Layout (`ring_iova`, stride `0x5000`)

| Offset from `ring_iova` | Width | Role | Observed Live Value (`640x360`, 30 fps, 1.5 Mbps) |
|---|---|---|---|
| `+0x0000` | `u32` | Channel command / state | `0x0000_0009` |
| `+0x0010` | `u32` | Codec profile tag | `0x0a` (H.264) / `0x14` (HEVC) |
| `+0x001c` | `u32` | Codec selector | `1` (H.264) / `2` (HEVC) |
| `+0x00c8..+0x00d8` | `2xu64+u32` | FW internal ring handles & size | `0xffff_ffff_8004_c000`, `0xffff_ffff_8003_8000`, `0x10000` |
| `+0x00dc..+0x00e4` | `u64+u32` | Scratch / trace buffer DVA & size | `0x100_01d3_4000`, `0xc0000` (768 KiB) |
| `+0x5000` | `u32` | Session / frame encode command ID | `0x0000_0006` |
| `+0x501c` | `u32` | Session codec ID | `1` (H.264) |
| `+0x5048..+0x5050` | `u64+u32` | Session state / DPB pool DVA & size | `0x100_01bf_4000`, `0x13c000` |
| `+0x5220` | `u32` | Target frame rate (fps) | `30` (`0x1e`) |
| `+0x5238` | `u32` | Target average bitrate (bps) | `1_500_000` (`0x0016_e360`) |
| `+0x5240/+0x5244/+0x5248` | `3xu32` | Initial / min / max QP | `26, 26, 26` (`0x1a`) |
| `+0x5368/+0x536c` | `2xu32` | Encoded width, 16px-aligned height | `640` (`0x280`), `368` (`0x170`) |
| `+0x5390..+0x53c8` | `4x(u64+u32)` | Reconstructed reference luma/chroma slots (2 slots) | `0x100_002a_5000` (`0x3c000`), `0x100_002a_0000` (`0x4000`), `0x100_0030_9000`, `0x100_0030_4000` |
| `+0x5d50..+0x5f78` | `6x(u64+u32)` | 3 × ME/colocated pools (`0x74000` each) + 3 × `48 KiB` pools | `0x100_0036_8000..0x100_004f_0000` |
| `+0x6350/+0x6390/+0x63d0` | `3x(u64+u32)` | QP map (`16 KiB`), input NV12 surface (`48 KiB+`), metadata (`16 KiB`) | `0x100_019b_4000`, `0x100_019b_c000`, `0x100_019c_c000` |
| `+0x6410..+0x65c8` | `4x4x(u64+u32)` | 4 bitstream output buffer descriptor pairs (`0x3c000` payload + `0x180` header) | `0x100_019d_4000..0x100_01be_c000` |
| `+0x7974..+0x7d30` | `u16[]` | Flat-16 (`0x10`) quantization scaling lists | `0x0010_0010` |
| `+0x7d4c/+0x7d50` | `2xu32` | H.264 `pic_width_in_mbs_minus1`, `pic_height_in_map_units_minus1` | `39` (`0x27`), `22` (`0x16`) for `640x368` |

### 9.4 Stage-4b Boot-Init / Exchange Struct, Firmware-VA Translation & `0x8000_0000` Diagnostics

1. **Firmware VA <-> `ring_iova` Translation:**
   - The 64-bit address returned in Stage 4a (`boot_fw_va_base = ((MSG1 as u64) << 32) | (MSG0 as u64)`) maps directly to **`ring_iova + 0x0000`** across the full 20 MiB (`0x140_0000`) shared IPC region:
     - `fw_va = boot_fw_va_base + ring_offset`
     - `ring_offset = fw_va - boot_fw_va_base`
   - On macOS, `boot_fw_va_base = 0xffff_ffff_8002_4000` (`+0x24000` = 144 KiB above `0xffff_ffff_8000_0000`, corresponding to the pre-mapped 144 KiB firmware buffer in §7.4). If a bare-metal host observes `MSG0 = 0x8000_0000` with **`MSG1 = 0xffff_ffff`**, `boot_fw_va_base = 0xffff_ffff_8000_0000` is a valid firmware VA base for `ring_iova + 0x0000` (all sub-allocations simply rebase relative to `boot_fw_va_base`). If `MSG1 == 0`, verify that `dart-ave` `TRAD0` (`0x4_2108_0000`, `SID 0`) maps `__TEXT` RO, `__DATA` RW, and the full 20 MiB `ring_iova` RW (`TRAD1` `0x4_210a_0000` receives `0` writes during normal operation).
2. **Required Pre-Stage-4b Allocations (Missing Any Causes Stage-4b Timeout):**
   - Allocate and DART-map (`TRAD0`, `SID 0`, RW) a separate **768 KiB (`0xc0000` = Stage-2 `MSG3`) firmware heap buffer (`fw_heap_dva`)** before sending Stage 4b.
   - Carve out and zero three buffers inside `ring_iova` (offsets below match live macOS placement, all relative to `ring_iova` / `boot_fw_va_base`):
     - Exchange / boot-init struct: `ring_iova + 0x00c0`, size `0x50` bytes (zeroed) -> `boot_fw_va_base + 0x00c0`.
     - Shared notification/state buffer: `ring_iova + 0x14000`, size `0x10000` (64 KiB, zeroed) -> `boot_fw_va_base + 0x14000`.
     - Channel descriptor table (`ipc_ch_buf`): `ring_iova + 0x28000`, size `num_channels * 0x100` (`0x200` B, 16 KiB-aligned, zeroed) -> `boot_fw_va_base + 0x28000`.
3. **44-Byte (`0x2c`-Byte) Boot-Init / Exchange Struct at `ring_iova + 0x00c0`:**

| Struct Offset | Offset in `ring_iova` | Width | Alignment | Value |
|---|---|---|---|---|
| `+0x00` | `+0x00c0` | `u64` | 8 B | `0` |
| `+0x08` | `+0x00c8` | `u64` | 8 B | `ipc_ch_buf_fw_va = boot_fw_va_base + 0x28000` |
| `+0x10` | `+0x00d0` | `u64` | 8 B | `share_mem_fw_va = boot_fw_va_base + 0x14000` |
| `+0x18` | `+0x00d8` | `u32` | 4 B | `share_mem_size = 0x0001_0000` (64 KiB) |
| `+0x1c` | `+0x00dc` | `u64` | **4 B (unaligned!)** | `fw_heap_dva` (768 KiB `SID 0` DVA) |
| `+0x24` | `+0x00e4` | `u32` | 4 B | `fw_heap_size = 0x000c_0000` (768 KiB) |
| `+0x28` | `+0x00e8` | `u32` | 4 B | `chip_id = 0x18` (`24` for `t8132`) |

   Clean D-cache (`DC CVAC` + `DSB SY`) over all three carved buffers, then write **all four** Stage-4b words (`MSG0 = (boot_fw_va_base + 0xc0) as u32`, `MSG1 = (boot_fw_va_base >> 32) as u32` = `0xffff_ffff`, `MSG2 = 0`, `MSG3 = 0`) and ring `ave[2]+0x000c = 1`.

### 9.5 Shared-Memory IPC Channel Table & 64-Byte Ownership-Bit Ring Engine

1. **Channel Descriptor Table (`ring_iova + 0x28000`, `num_channels` × `0x100` B):**
   After Stage 4b completes and `ave[2]+0x0034 == 1`, invalidate D-cache at `ring_iova + 0x28000` and parse `num_channels` (`2`) descriptors of stride `0x100` (256 bytes):

| Entry Offset | Width | Alignment | Meaning |
|---|---|---|---|
| `+0x00..+0x3f` | `char[64]` | 1 B | NUL-terminated ASCII channel name: `"IO"` (Host->FW commands), `"IO_T2H"` (FW->Host completions); firmware may also name `"CRIT"` / `"ERR"` |
| `+0x40` | `u32` | 4 B | Direction: `0` = Host->FW TX (producer, `owner_parity = 1`), `1` = FW->Host RX (consumer, `owner_parity = 0`) |
| `+0x44` | `u32` | 4 B | Doorbell / IRQ bit index `bit` (`1` -> mask `0x2` for `"IO"`; `3` -> mask `0x8` for `"IO_T2H"`) |
| `+0x48` | `u32` | 4 B | `num_entries` (ring slot count) |
| `+0x4c` | `u64` | **4 B (unaligned!)** | `ring_fw_va` -> translate via `ring_offset = ring_fw_va - boot_fw_va_base` |

2. **64-Byte (`0x40`-Stride) Lock-Free Ownership-Bit Ring (No Head/Tail MMIO):**
   Each ring slot at `ring_base + idx * 0x40` has three 64-bit header words:
   - `+0x00` (`u64`): `msg_fw_va | owner_bit` (bit `[0]` = ownership bit; bits `[63:2]` = 4-byte-aligned firmware VA of the command/response buffer inside `ring_iova`).
   - `+0x08` (`u64`): `msg_size` (zero-extended `u32` command byte length).
   - `+0x10` (`u64`): `msg_meta` (zero-extended `u32`, `0` on host TX).
3. **TX Procedure (`"IO"`, `direction = 0`, bit `1` -> mask `0x2`):**
   - **Init:** For each `i in 0..num_entries`, write `slot[+0x00] = 1`, `slot[+0x08] = 0`, `slot[+0x10] = 0` and D-cache clean 64 B.
   - **Send:** Place the command payload anywhere inside `ring_iova` (e.g. `ring_iova + 0x5000`, `cmd_fw_va = boot_fw_va_base + ring_off`) and D-cache clean the payload. Verify `(slot[+0x00] & 1) == 1`; write `slot[+0x08] = cmd_size`, `slot[+0x10] = 0`, then `slot[+0x00] = cmd_fw_va` (bit `0 = 0` transfers ownership to FW); `DSB ST` + D-cache clean 64 B; advance `tail = (tail + 1) % num_entries`; ring **`ave[2]+0x000c = (1 << chan_bit)`** (`0x2`). Firmware sets bit `0` back to `1` and asserts `ave[2]+0x0010` bit `1` (`0x2`, W1C ack) upon consuming the slot.
4. **RX Procedure (`"IO_T2H"`, `direction = 1`, bit `3` -> mask `0x8`):**
   - **Init:** Leave all slots untouched (firmware owns them with bit `0 == 1`).
   - **Recv:** On `ave[2]+0x0010 & (1 << chan_bit)` (`0x8`), W1C ack `ave[2]+0x0010 = 0x8` and D-cache invalidate 64 B at `head`. While `(slot[+0x00] & 1) == 0`: read `w0 = slot[+0x00]`, `msg_fw_va = w0 & ~3ULL`, `msg_size = slot[+0x08]`, `msg_meta = slot[+0x10]`; D-cache invalidate `[ring_base_host + (msg_fw_va - boot_fw_va_base), msg_size]`; **preserve `msg_fw_va` and set only bit `0`** (`slot[+0x00] = w0 | 1`, NOT bare `1`, because firmware reclaims the `share_mem` buffer pointer from `slot[+0x00] & ~3ULL` on the doorbell echo and faults with `far = 0x0` if wiped!) + D-cache clean 64 B; advance `head = (head + 1) % num_entries`; echo doorbell **`ave[2]+0x000c = (1 << chan_bit)`** (`0x8`).

### 9.6 H.264 Command Opcodes, `Process_AVC` (`cmd = 8`) & `pCodedHeader` (`0xbaa8`) ABI

1. **Common 72-Byte (`0x48`-Byte) Command Header:**

| Offset | Width | Role |
|---|---|---|
| `+0x00` | `u16` | Opcode: `3` = Open (`0x48` B), `6` = Start_AVC (`0x3180` B), `8` = Process_AVC (`0x63d8` B; HEVC `0xb1c0` B), `9` = Complete (`0x48` B), `10` = Flush (`0x48` B), `7` = Stop (`0x48` B), `4` = Close (`0x48` B) |
| `+0x08` | `u64` | Host command cookie / sequence tag |
| `+0x10` | `u64` | Session handle (`0x0a` for H.264, `0x14` for HEVC) |
| `+0x18` | `u32` | Session instance ID (`1`) |
| `+0x1c` | `u32` | Codec ID (`1` = H.264, `2` = HEVC) |
| `+0x20` | `u32` | Sub-command / frame slot tag: equals opcode for `3, 4, 6, 7, 9, 10`; for **`Process_AVC` (`8`)** MUST be **`0x15 + frame_slot_idx`** (`frame_slot_idx` in `0..=29`, i.e. `0x15..=0x32`) |
| `+0x24` | `u32` | Priority / timeout (`0xc8` = 200) |
| `+0x28` | `u32` | Session flags (`0x36` observed for H.264) |
| `+0x30..+0x3f` | `16 B` | Host timestamp / metadata |
| `+0x40` | `i32` | Firmware completion status (`0` = OK, non-zero = error) |

2. **`Process_AVC` (`cmd = 8`, `0x63d8` Bytes) Sub-Struct & Surface Descriptor Offsets:**
   Following the `0x48`-byte header, `Process_AVC` packs three contiguous blocks:
   - `cmd + 0x0048` (`0x954` B): per-frame GOP / rate-control / picture parameters.
   - `cmd + 0x099c` (`0x924` B): per-frame slice / SPS / PPS parameter block.
   - `cmd + 0x12c0` (`0x5118` B): per-frame input NV12 and output bitstream/metadata descriptors:

| Offset from `cmd` | Width | Constraint / Meaning |
|---|---|---|
| `+0x5830` | `u64` | Input NV12 Plane 0 (Luma Y) `SID 0` DVA (non-zero) |
| `+0x5838` | `u32` | Input Y plane byte size (non-zero) |
| `+0x583c` | `u32` | Input Y plane row stride in bytes (**must be non-zero and 64-byte aligned**: `stride & 0x3f == 0`) |
| `+0x5850` | `u64` | Input NV12 Plane 1 (Chroma UV) `SID 0` DVA |
| `+0x5858` | `u32` | Input UV plane byte size |
| `+0x585c` | `u32` | Input UV plane row stride in bytes (**64-byte aligned**: `stride & 0x3f == 0`) |
| `+0x61b0` | `u8` | `0` |
| `+0x61b4` | `u32` | `frame_slot_idx` (`0..=29`, matching header `+0x20 = 0x15 + frame_slot_idx`) |
| `+0x61b8` | `u64` | Output bitstream buffer `SID 0` DVA (non-zero) |
| `+0x61c0` | `u64` | Output metadata buffer (`pCodedHeader`, `0xbaa8` B = 47,784 B) `SID 0` DVA (**must be zeroed before submit**) |
| `+0x61c8` | `u32` | Output bitstream buffer max capacity in bytes (non-zero) |

3. **`pCodedHeader` (`0xbaa8`-Byte Output Metadata Buffer) Completion Fields:**
   On `"IO_T2H"` completion (`cmd + 0x40 == 0`), D-cache invalidate `pCodedHeader` and the output bitstream buffer:

| Offset in `pCodedHeader` | Width | Meaning |
|---|---|---|
| `+0x0a8` | `u32` | Echoed driver frame number |
| `+0x0ac` | `u32` | Encoded frame status/type: `0..=3` or `6` = encoded frame; `4` = dropped/skipped frame; other = invalid |
| `+0x118` | `u32` | `num_slices` (`0..=32`; `>= 33` invalid) |
| `+0x120 + i * 0x10` (`i < num_slices`) | `u32` | Slice `i` encoded byte count (`data_size`). For H.264 (`codec = 1`), **total encoded payload bytes = `sum_{i=0..num_slices-1} u32[+0x120 + i*0x10]`** (for HEVC `codec = 2`, also add `u32[+0x128 + i*0x10]` per slice) |
| `+0x324` | `2xu64` | Firmware encode timestamps / counters |

   *(Bitstream framing note: `AVE` hardware/firmware writes encoded slice payloads into the output bitstream DVA at `cmd + 0x61b8`; the host constructs and prepends standard H.264/HEVC SPS and PPS parameter-set NALUs matching the session configuration when emitting a standalone Annex-B / AVCC stream.)*

### 9.7 Bare-Metal Minimal MMIO Init (`ave[4]` & `ave[0]+0xdc000` Required vs ADT Tunables)

- **Power/Clock Gates (`ave[4]` `0x4_2000_0000`):** Only `+0x0104` (set bit `0`: `0x10000 -> 0x10001`) and `+0x0108` (set bit `0`: `0x41336 -> 0x41337`) are driven directly by PMGR fabric power control. Both are strictly required before touching `ave[0..2]` or `dart-ave`.
- **QoS / Arbiter Tunables (`ave[0]+0xdc000..+0xdc868` & remaining `ave[4]+0x000..+0x4034`):** All remaining 251 writes in `ave[0]+0xdc000..+0xdc868` and 41 writes in `ave[4]` come from the generic `/arm-io/ave` ADT tunable tables. On bare metal:
  - **Strictly required for DMA/AXI traffic:** `ave[0]+0xdc404..+0xdc4a0 = 1` (enables all 40 DMA client ports), `ave[0]+0xdc400 = 0xa2903` (arbiter mode/enable), and `ave[0]+0xdc000 = 0x101` (arbiter global enable).
  - **Recommended:** Replay the full `/arm-io/ave` ADT tunable arrays for `ave[0]` and `ave[4]` verbatim so AXI burst credits and QoS weights match hardware reset characterization identically.

### 9.8 `Start_AVC` Tail (`+0x2fd0..+0x3180`), `Process_AVC` Minimal Frame Fields & Bitstream Format

1. **`Start_AVC` (`cmd = 6`, `0x3180` B) Tail Beyond `+0x2fd0` & Pool Requirements:**
   - All non-zero `0x100_xxxx_xxxx` DVA pools inside `Start_AVC` (`+0x0048` session state `0x13c000` B, `+0x0390..+0x03c8` reconstructed DPB reference luma/chroma slots, `+0x0d50..+0x0f78` ME/colocated pools, and `+0x1350..+0x15c8` QP/staging/bitstream pools) are active DMA targets and **must** map to valid RW `dart-ave` `TRAD0` `SID 0` memory of at least their declared byte sizes before submitting `Process_AVC` (`+0x0058/+0x0060` secondary scratch may remain `0`).
   - `Start_AVC + 0x291c..+0x2fcf` (`0x6b4` B) is the H.264 **SPS** parameter block (`+0x2dcc` `u32` `sps_bit_len`, `+0x2dd0..+0x2fcf` `512 B` optional pre-serialized Annex-B SPS bytes; both `0` at `Start_AVC` time).
   - `Start_AVC + 0x2fd0..+0x314f` (`0x180` B) is the H.264 **PPS** parameter block — **contains three mandatory non-zero default bytes past `+0x3000`**:

| Offset from `Start_AVC` | Offset in PPS | Width | Default / Required Value | Meaning |
|---|---|---|---|---|
| `+0x2fd8` | `+0x08` | `u32` | `1` (CABAC) or `0` (CAVLC) | `entropy_coding_mode_flag` |
| `+0x3020` | `+0x50` | `u8` | `1` | `deblocking_filter_control_present_flag` |
| `+0x3023` | `+0x53` | `u8` | `1` | `transform_8x8_mode_flag` (High profile) |
| `+0x3048` | `+0x78` | `u8` | `1` | PPS active/valid flag |
| `+0x304c` | `+0x7c` | `u32` | `0` (`<= 0x800` if set) | Optional pre-serialized Annex-B PPS bit length |
| `+0x3050..+0x314f` | `+0x80` | `256 B` | `0` | Optional pre-serialized Annex-B PPS bytes |
| `+0x3150` | — | `u8` | `0` | Auxiliary 1-bit session flag |
| `+0x3151..+0x317f` | — | `47 B` | `0` | Guaranteed zero padding |

2. **`Process_AVC` (`cmd = 8`, `0x63d8` B) Minimal Required Fields (`+0x0048..+0x63d7`):**
   - **Block 0 (`cmd + 0x0048..+0x099b`, `0x954` B — RC / Feedback State):**
     - Frame `0`: copy initial `0x154`-byte RC state from `Start_AVC + 0x27c8` (all zeros for constant-QP bring-up, zero-padded to `0x954` B).
     - Frame `N > 0`: copy the `0x954` bytes at `pCodedHeader + 0xb150` returned by the previous completed frame back into `cmd + 0x0048`.
   - **Block 1 (`cmd + 0x099c..+0x12bf`, `0x924` B — H.264 `SliceHeader` Block):**
     Zero all `0x924` bytes, then populate both the structured syntax fields and the **pre-serialized raw slice-header suffix bitstream** (starts directly at `ue(v) slice_type` — **no** Annex-B start code, **no** NAL header byte, **no** `first_mb_in_slice`, **no** emulation-prevention `0x03` bytes):

| Offset from `Process_AVC` | Offset in `SliceHeader` | Width | IDR (`frame_num = 0`) | P-frame (`frame_num = n`) | Meaning |
|---|---|---|---|---|---|
| `+0x099c` | `+0x00` | `u32` | `0` | `0` | Header flags / `first_mb_in_slice` |
| `+0x09a0` | `+0x04` | `u32` | `0` | `1` | Non-IDR indicator (`0` = IDR/I, `1` = P) |
| `+0x09a8` | `+0x0c` | `u32` | `2` (I-slice) | `0` (P-slice) | H.264 `slice_type` (`0` = P, `1` = B, `2` = I) |
| `+0x09ac` | `+0x10` | `u32` | `0` | `0` | `pic_parameter_set_id` |
| `+0x09b4` | `+0x18` | `u32` | `0` | `n` | H.264 `frame_num` |
| `+0x09ba` | `+0x1e` | `u8` | `1` | `0` | **`is_idr_pic`** (`1` = IDR, `0` = non-IDR) |
| `+0x09bc` | `+0x20` | `u32` | `1` | `1` | `idr_pic_id` / active marker (default `1`) |
| `+0x09c0` | `+0x24` | `u32` | `0` | `2 * n` | H.264 `pic_order_cnt_lsb` |
| `+0x09e8` | `+0x4c` | `i32` | `qp - 26` | `qp - 26` | `slice_qp_delta` (`qp - (pic_init_qp_minus26 + 26)`) |
| `+0x0eb8` | `+0x51c` | `u32` | exact bit count | exact bit count | **`slice_hdr_bit_len`**: total bit count written into `+0x0ebc` |
| `+0x0ebc..+0x12bb` | `+0x520` | `1024 B` | MSB-first bit stream | MSB-first bit stream | **`slice_hdr_bits`**: H.264 slice header starting at `ue(v) slice_type`, `ue(v) pps_id`, `u(log2_max_frame_num_minus4+4) frame_num`, [`ue(v) idr_pic_id` if IDR], `u(log2_max_pic_order_cnt_lsb_minus4+4) poc_lsb`, [`num_ref_idx_active_override_flag` + `ref_pic_list_modification` if P], `dec_ref_pic_marking`, [`cabac_init_idc` if P & CABAC], `se(v) slice_qp_delta`, `ue(v) disable_deblocking_filter_idc` |

   - **Block 2 (`cmd + 0x12c0..+0x63d7`, `0x5118` B — Hardware Frame Job Descriptor):**
     In addition to the surface & output buffer descriptors at `+0x5830..+0x61c8` (§9.6), set the per-frame control words:

| Offset from `Process_AVC` | Offset in Block 2 | Width | IDR / P Value | Meaning |
|---|---|---|---|---|
| `+0x6228` | `+0x4f68` | `u64` | `0, 1, 2, ...` | Monotonic driver `frame_number` (echoed in `pCodedHeader + 0x0a8`) |
| `+0x6238` | `+0x4f78` | `u32` | **`3` = IDR**, **`1` = P**, `0` = I, `2` = B, `4` = drop, `5` = flush, `6` = B-ref | **`frame_type`** enum |
| `+0x6240` | `+0x4f80` | `u32` | `qp` (e.g. `26`) | Per-frame base QP / slice parameter |
| `+0x6264` | `+0x4fa4` | `u32` | `0, 1, 2, ...` | Display / encode frame index |
| `+0x6268` | `+0x4fa8` | `u64` | timestamp | Frame timestamp / PTS |

3. **Output Bitstream Format (`Process_AVC + 0x61b8`):**
   - `AVE` hardware/firmware writes **standard Annex-B (`00 00 00 01 <nal_hdr> ...`) H.264 NAL units** with hardware emulation-prevention bytes (`00 00 03`) directly into the output bitstream buffer at `cmd + 0x61b8` (the host driver copies `total_bytes = sum_{i=0..num_slices-1} pCodedHeader[+0x120 + i*0x10]` verbatim via raw `memcpy` without start-code insertion or AVCC length-prefixing).
   - For each encoded slice, hardware prepends `00 00 00 01`, the slice NAL header (`0x65` IDR / `0x41` non-IDR), `ue(v) first_mb_in_slice`, and the host's pre-serialized slice-header suffix bits from `Process_AVC + 0x0eb8/+0x0ebc`, followed by hardware CABAC/CAVLC macroblock data and RBSP trailing bits.
   - Because `Start_AVC + 0x2dcc` (`sps_bit_len`) and `+0x304c` (`pps_bit_len`) are zero during session start, emit/prepend matching Annex-B SPS (`00 00 00 01 67 ...`) and PPS (`00 00 00 01 68 ...`) NALUs on the host ahead of every IDR frame's hardware output slice to produce a standalone Annex-B stream playable by any H.264 decoder.

### 9.9 Post-Ready Command Sequence, `cmd+0x2c` Power Mask, `CPU_STATUS` & Stage-1 `FwLog` Buffer

1. **Command Sequence Between `ave[2]+0x0034 == 1` and `Start_AVC(6)`:**
   - All runtime IPC commands flow through the same 64-byte `"IO"` TX ring engine: IOP-level commands **`op = 1` (`Config`, `0x78` B — mandatory immediately after `ave[2]+0x0034 == 1`! See §9.11)** and `op = 2` (`Halt`, `0x48` B on shutdown), followed by channel commands (`op = 3` Open, `4` Close, `6` Start, `7` Stop, `8` Process, `9` Complete, `10` Flush, `11` Priority, `12` Reset). The live startup cadence is **`Config(1)` -> `Open(3)` -> `Start_AVC(6)`** (`cmd_size = 0x3180`).
   - On every channel command (`Open(3)`, `Start_AVC(6)`, `Process_AVC(8)`, ...), the host populates **`cmd + 0x2c` (`u32`)** with the `VENC` PMGR sub-domain status bitmask (live `t8132` observed value: **`0x0000_01e0`**).
   - `Start_AVC + 0x0048` (`u64`) / `+0x0050` (`u32`) session scratch buffer must be RW-mapped on `TRAD0` `SID 0` with size `>= Stage-4b MSG2` (`0x12_c000`; macOS allocates `0x13_c000`).
   - After draining any `"IO_T2H"` RX reply (such as `Config(1)` / `Open(3)` / `Start_AVC(6)`), preserve the buffer pointer and set only bit `0` (`slot[+0x00] = w0 | 1`) + `DSB ST` + `DC CVAC`, W1C ack `ave[2]+0x0010 = 0x8`, and echo **`ave[2]+0x000c = 0x8`**. When inspecting TX slot ownership (`tx_w0`) from the AP, invalidate the 64-byte cache line (`DC IVAC`) before reading.
2. **Required `ave[4]` (`0x4_2000_0000`) & `ave[0]+0xdc000` Init Before `Start_AVC(6)`:**
   - `Open(3)` runs purely in firmware RAM and succeeds without full fabric/QoS init, whereas `Start_AVC(6)` (`~1.28 ms` on `t8132`) activates the `VENC_PIPE4/5` and `VENC_ME0/1` hardware pipelines. Before issuing `Start_AVC(6)`, ensure:
     - All 6 `VENC_*` PMGR PS domains (§2.3) report actual state `0xf` (ON); `ave[3]` (`0x3_8070_8000`) needs no direct writes outside those PS registers.
     - **`ave[4]` (`0x4_2000_0000`) fabric & AXI channel enables** are programmed from `/arm-io/ave` ADT tunables (live `t8132` values):
       - `+0x000..+0x038`: `[0x8000_001b, 0x800c_000d, 0x800c_000d, 0x800c_000d, 0x8001_0003, 0x8001_0003, 0x8000_0011, 0x8000_0020, 0x8010_0010, 0x8018_0008, 0x8008_0004, 0x8008_0004, 0x8000_0015, 0x8000_000f, 0x8000_000f]`
       - `+0x100 = 0xff`, `+0x104 = 0x10001`, `+0x108 = 0x41331` (after wake `0x41337`), `+0x304 = 0x0404_0000`, `+0x314 = 0xc000_0140`, `+0x31c = 0xc000_05a0`, `+0x324 = 0xc000_05a0`, `+0x338 = 0x0005_0020`, `+0x33c = 0x000a_0030`, `+0x408 = 0x0010_0031`, `+0x748 = 0x0020_0000`, `+0x848 = 0x0018_0030`, `+0x948 = 0x0100_0018`, `+0xb00 = 0x7fff_ffff`, `+0xb04 = 0x101`
       - **`+0x4008/+0x400c/+0x4014/+0x4018 = 0`**, **`+0x401c..+0x4034 = 1`** (7 fabric port enables!)
     - **`ave[0]+0xdc000` (`0x4_211d_c000`) QoS arbiter:** `+0xdc004 = 0x1000`, `+0xdc014 = 0`, `+0xdc404..+0xdc4a0 = 1`, `+0xdc4a4 = 0`, full ADT QoS weights at `+0xdc724..+0xdc868` (non-zero credits), finishing with `+0xdc400 = 0xa2903` and `+0xdc000 = 0x101`.
3. **`ave[1]+0x600048` (`CPU_STATUS`) Encoding & Live Firmware Log Buffer (`FwLog`):**
   - `ave[1]+0x600048`: `0x6c` = coprocessor in WFI idle waiting for mailbox/doorbell; `0x6e` = halted / shutdown WFI; **`0x68` (bit `2` cleared)** = coprocessor actively executing or stalled on an AXI/MMIO hardware access or firmware spin/trap.
   - **Live Firmware Log Capture (Stage-1 52-byte Config Struct at `cfg_dva` passed in Stage-1 `MSG1`/`MSG2`):**
     Allocate a RW `TRAD0` `SID 0` log buffer `fw_log_dva` of size `0x10200` (512-byte zeroed header with `u32[0] = 0x10200` + `64 KiB` log body at `+0x200`), D-cache clean it, and write into the Stage-1 config struct (`cfg_dva`):
     - `cfg + 0x20` (`u64`): `fw_log_dva`
     - `cfg + 0x28` (`u32`): `0x10200` (`fw_log_size`)
     - `cfg + 0x30` (`u32`): `0xffff_ffff` (verbose firmware log mask)
     On any command timeout or error, invalidate D-cache (`DC IVAC`) and inspect `fw_log_dva + 0x000..+0x200` (ring pointers/header) and `fw_log_dva + 0x200..` (firmware log output), plus `share_mem` (`ring_iova + 0x14000`).

### 9.10 Full 52-Byte Stage-1 `cfg` Layout (`t8132`), `boot_fw_va_base` Formula & Exhaustive `Start_AVC` DVA Audit

1. **Exact 52-Byte Stage-1 Config Struct (`cfg_dva` passed in Stage-1 `(MSG2 << 32) | MSG1`):**
   Leaving `cfg + 0x04..+0x17` zeroed advertises `DevID = 0` (`INVALID`), `sve_num = 0`, and `dev_sub_id_flag = 0`; the firmware boots and passes `Open(3)` (pure software handle allocation) but crashes with a NULL-pointer Data Abort write (`far = 0x0`, `esr = 0x96000147`) on `Start_AVC(6)` because zero SVE/VENC core contexts were initialized. Populate all 52 bytes on `t8132` (M4) before Stage-1 `DOORBELL = 1`:

| Offset | Width | Field | Exact `t8132` (M4) Value | Notes |
|---|---|---|---|---|
| `+0x00` | `u32` | `core_id` | `0` | `AVEIOP0` instance index |
| `+0x04` | `u32` | `dev_id` | **`0x1a`** (`26`) | SoC enum ID for `t8132` (`t6040` = `0x1b`, `t6041` = `0x1c`) |
| `+0x08` | `u32` | `sve_num` | **`1`** | Active SVE/VENC engine count (`1` on `t8132`, `2` on `t6041`) |
| `+0x0c` | `u32` | `num_per_group` | **`1`** | SVE engines per group (`1` on `t8132`, `2` on `t6041`) |
| `+0x10` | `u64` | `dev_sub_id_flag` | **`0x1`** | Active SVE bitmask: `(1u64 << sve_num) - 1` |
| `+0x18` | `u32` | `active_mcc_tier` | `0` | Always `0` on `t8132` (only non-zero on `t6041` / `t6050`) |
| `+0x1c` | `u32` | (pad) | `0` | Reserved padding |
| `+0x20` | `u64` | `fw_log_dva` | `fw_log_dva` | 16 KiB-aligned RW `SID 0` buffer (`u32[0] = fw_log_size`, `+0x04..+0x1ff = 0`) |
| `+0x28` | `u32` | `fw_log_size` | **`0x20200`** (default) or `0x10200` | `0x200`-byte header + ring payload (`0x20000` payload on stock OS) |
| `+0x2c` | `u32` | (pad) | `0` | Reserved padding |
| `+0x30` | `u32` | `fw_log_level` | `0xffff_ffff` (verbose) or `0` | Firmware log verbosity mask |

2. **`boot_fw_va_base` Alignment Formula (Stage-4a):**
   The firmware maps `fw_log_dva` into its own virtual address space starting at `0xffff_ffff_8000_0000` in 16 KiB (`0x4000`) pages and returns the next available VA in Stage-4a:
   - `boot_fw_va_base = 0xffff_ffff_8000_0000 + align_up(fw_log_size, 0x4000)`
   - `fw_log_size = 0` -> `0xffff_ffff_8000_0000`; `0x10200` -> `0xffff_ffff_8001_4000`; `0x20200` (stock OS default) -> `0xffff_ffff_8002_4000`. There is no other hidden Stage-1/2 VA reservation.

3. **Exhaustive `Start_AVC(6)` (`0x3180` B) Header Constants & Complete 37-Slot DVA Pool Checklist:**
   - **Header (`+0x0000..+0x007f`):** `+0x00 = 6`, `+0x08 = 0x1f4` (`500`), `+0x10 = session_handle` (`0xa`), `+0x18 = 1`, `+0x1c = 1`, `+0x20 = 6`, `+0x24 = 0xc8` (`200`), `+0x28 = 0x36` (`54`), `+0x2c = 0x1e0` (`480`), `+0x58/+0x60 = 0` (unused), `+0x7c = 1`.
   - **Every active `(u64 dva, u32 size)` pool entry in `Start_AVC(6)` (`640x368` H.264 baseline — all RW `TRAD0` `SID 0`):**

| `Start_AVC` Offset(s) | Entry Count | Declared Size (`+0x08`) | Backing Allocation / Notes |
|---|---|---|---|
| `+0x0048` | 1 | `0x13c000` | Session state/scratch (`>= Stage-4b MSG2 = 0x12c000`) |
| `+0x0390`, `+0x03a0` | 2 | `0x3c000`, `0x4000` | DPB slot 0 payload (`base + 0x5000`) & metadata (`base + 0x0`) in `0x40000` block |
| `+0x03b0`, `+0x03c0` | 2 | `0x3c000`, `0x4000` | DPB slot 1 payload (`base + 0x5000`) & metadata (`base + 0x0`) in `0x40000` block |
| `+0x07d0`, `+0x07e0` | 2 | `0x20800`, `0` | Working pool A0 (`0x24000` B backed; `+0x07e0` repeats same DVA with size `0`) |
| `+0x07f0`, `+0x0800` | 2 | `0x20800`, `0` | Working pool A1 (`0x24000` B backed; `+0x0800` repeats same DVA with size `0`) |
| `+0x0c10` | 1 | `0x14000` | Working pool B (`80 KiB`) |
| `+0x0d50`, `+0x0d60`, `+0x0d70` | 3 | `0x74000` each | ME / reference working buffers (`3 × 464 KiB`, `0x78000` aligned) |
| `+0x0f50`, `+0x0f60`, `+0x0f70` | 3 | `0x0c000` each | ME / colocated metadata buffers (`3 × 48 KiB`) |
| `+0x1130`, `+0x1140` | 2 | `0x20000` each | Auxiliary working buffers (`2 × 128 KiB`) |
| `+0x1350`, `+0x1390`, `+0x13d0` | 3 | `0x04000`, `0x0c000`, `0x04000` | QP / context staging buffers |
| `+0x1410/+0x1420`, `+0x1430/+0x1440`, `+0x1490/+0x14a0`, `+0x14b0/+0x14c0`, `+0x1510/+0x1520`, `+0x1530/+0x1540`, `+0x1590/+0x15a0`, `+0x15b0/+0x15c0` | 16 (8 pairs) | `0x3c000`, `0x00180` per pair | 4 × 2-plane reference/staging blocks (`0x40000` B each: data at `+0x0`, tail header at `+0x3c000`) |

   *(Note: `+0x25a0..+0x25a7` holds two `u32` scalars `[0, 0x100]`, not a DVA.)*

### 9.11 Mandatory Post-Ready `Config(1)` Command (`op = 1`, `0x78` B) & Exact `Open(3)` Layout

1. **`TX #0` After `ave[2]+0x0034 == 1`: Mandatory IOP-Level `Config(1)` (`0x78` Bytes = 120 Bytes):**
   Immediately after Stage-5 ready (`ave[2]+0x0034 == 1`), before issuing `Open(3)` or `Start_AVC(6)`, the host submits an IOP-level **`Config` (`op = 1`)** command (`0x78` B, placed inside `ring_iova` at e.g. `ring_iova + 0x0140`, submitted on `"IO"` TX slot with `fw_va = boot_fw_va_base + offset`, `size = 0x78`, `DOORBELL = 0x2`). Live `t8132` startup cadence is **`TX #0 = Config(1)` -> `TX #1 = Open(3)` -> `TX #2 = Start_AVC(6)`**.

| Offset in `Config(1)` | Width | Exact `t8132` Value | Meaning |
|---|---|---|---|
| `+0x00` | `u32` | **`1`** | Opcode `1` (`Config`; `2` = `Halt` `0x48` B on shutdown) |
| `+0x08` | `u64` | `0` | Reserved / flags |
| `+0x18` | `u32` | `0` | Reserved |
| `+0x20` | `u32` | **`0xffff_ffff`** | Global channel mask / wildcard (`+0x24 = 0`) |
| `+0x30` | `u64` | **`0x002d_c6c0`** | Timeout budget (`3,000,000` ticks) |
| `+0x38` | `u64` | non-zero ticks | Host timestamp (`CNTPCT`) |
| `+0x48` | `u8` | `0` | Feature flag 0 (`0` on `t8132`) |
| `+0x49` | `u8` | **`1`** | Feature flag 1 (`1` = enabled) |
| `+0x4a` | `u8` | **`1`** | Feature flag 2 (`1` = enabled; `u32[+0x48] = 0x0001_0100`) |
| `+0x50` | `u64` | `0` | Reserved |
| `+0x60` | `u32` | **`0x12`** (`18`) | `AVE` MCC dataset ID (`DSID`, from `/arm-io/ave` `function-mcc_dataset`) |
| `+0x68` | `u64` | `0` | Optional global trace/dump `SID 0` DVA (`0` on stock OS) |
| `+0x70` | `u32` | `0` | Optional global trace/dump byte size (`0` on stock OS) |

   *(All remaining bytes in `0x00..0x77` are zero. Wait for `"IO_T2H"` RX completion and verify `reply + 0x40 == 0` before proceeding to `Open(3)`.)*

2. **Exact `Open(3)` (`0x48` Bytes = 72 Bytes) Request & Reply Semantics:**
   - **Request (`0x48` B inside `ring_iova`):** `+0x00 (u16) = 3`, `+0x08 (u64) = 0x1f4` (`500`), `+0x10 (u64) = session_handle` (`0xa`), `+0x18 (u32) = 1`, `+0x1c (u32) = 1` (H.264; `2` = HEVC), `+0x20 (u32) = 3`, `+0x24 (u32) = 0xc8` (`200`), `+0x28 (u32) = 0x36` (`54`), `+0x2c (u32) = 0x0000_01e0` (VENC power/clock mask, set on every channel command), `+0x30 (u64) = 0x05a0_6e00`, `+0x38 (u64) = timestamp`, `+0x40 (u64) = 0`.
   - **Reply (`"IO_T2H"`):** Firmware returns a fixed `0x48`-byte completion struct populating only `+0x00 = op (3)`, `+0x10 = session_handle (0xa)`, and `+0x40 = status (0)`; zero values at `+0x18/+0x1c` in the reply are expected and normal.
   - **Command-buffer VA constraint:** Every command buffer passed in an `"IO"` TX slot (`Config`, `Open`, `Start_AVC`, `Process_AVC`) must reside completely within `[ring_iova, ring_iova + ring_size)` so `slot[+0x10] = boot_fw_va_base + (cmd_dva - ring_iova)` maps validly into firmware VA space.

### 9.12 `Process_AVC(8)` Lookahead Queue, `Complete(9)` (`0x48` B) Flush & Full Block-2 Audit

1. **Why Single `Process_AVC(8)` Parks Cleanly in WFI (`cpu_st = 0x6c`) Without Replying:**
   - The live `t8132` `Start_AVC(6)` session template has **1-frame lookahead / MCTF pipeline buffering** active (`Start_AVC + 0x02fc = 1`, `+0x0370 = 2`).
   - Verified across live H.264 hardware captures:
     - Single-frame emit (Frame 0): host submits `Process_AVC(8)` (frame 0) followed immediately by **`Complete(9)`** (`op = 9`, `0x48` B); firmware then emits `"IO_T2H"` completion for `Process_AVC(8)` (`~1.1–1.2 ms`) followed by `"IO_T2H"` completion for `Complete(9)` (`~0.15–0.20 ms`).
     - Streaming multi-frame emit (Frames 1..N): submitting `Process_AVC(8)` (frame `k+1`) kicks emission of frame `k`, and submitting `Complete(9)` at stream end flushes the final buffered frame.
   - Submitting a single `Process_AVC(8)` with neither a second `Process_AVC(8)` nor `Complete(9)` causes firmware to consume the TX slot cleanly (`tx_w0 |= 1`) and enter healthy WFI (`cpu_st = 0x6c`, zero errors) waiting for the next frame or `Complete(9)`.

2. **Exact `Complete(9)` (`op = 9`, `0x48` Bytes = 72 Bytes) Request Layout:**
   Place inside `ring_iova` (zeroed first), submit on the next `"IO"` TX slot (`fw_va = boot_fw_va_base + offset`, `size = 0x48`, `DOORBELL = 0x2`):

| Offset in `Complete(9)` | Width | Exact `t8132` Value | Meaning |
|---|---|---|---|
| `+0x00` | `u16` | **`9`** | Opcode `9` (`Complete`) |
| `+0x08` | `u64` | **`0x3e8`** (`1000`) | Timeout (ms) |
| `+0x10` | `u64` | **`session_handle`** (`0xa`) | Active channel handle from `Open(3)` |
| `+0x18` | `u32` | **`1`** | Instance flag |
| `+0x1c` | `u32` | **`1`** | Codec (`1` = H.264, `2` = HEVC) |
| `+0x20` | `u32` | **`9`** | Command slot (`9` = Complete) |
| `+0x24` | `u32` | **`0`** | Flags (`0` on live `t8132`, or `0xc8` if bit-2 flag set) |
| `+0x28` | `u32` | **`0x36`** (`54`) | Session mode/profile tag |
| `+0x2c` | `u32` | **`0x1e0`** (or `0x140`) | `VENC` DPM clock/power mask |
| `+0x30` | `u64` | **`0x05a0_6e00`** | Timeout budget ticks |
| `+0x38` | `u64` | non-zero ticks | Host timestamp (`CNTPCT`) |
| `+0x40` | `i32` | `0` | Completion status (`0` = OK) |

3. **Exhaustive `Process_AVC(8)` (`0x63d8` B) Header & Block-2 (`+0x12c0..+0x63d7`) Audit:**
   - **Header (`+0x00..+0x47`):** `+0x00 (u16) = 8`, `+0x08 (u64) = 0x3e8`, `+0x10 (u64) = 0xa`, `+0x18 (u32) = 1`, `+0x1c (u32) = 1`, `+0x20 (u32) = 0x15 + frame_slot_idx`, `+0x24 (u32) = 0` (or `0xc8`), `+0x28 (u32) = 0x36`, `+0x2c (u32) = 0x1e0`, `+0x30 (u64) = 0x05a0_6e00`, `+0x38 (u64) = timestamp`, `+0x40 (u64) = 0`.
   - **Block 2 (`+0x12c0..+0x63d7`, `0x5118` B):** Zeroed completely before population; no fields from `Start_AVC` are copied into it, and `SliceHeader` writes only to Block 1 (`+0x099c..+0x12bf`). Every populated field in Block 2 is:
     - `+0x5830..+0x586f` (64 B): Linear NV12 Y (`+0x5830` DVA, `+0x5838` size, `+0x583c` stride) and UV (`+0x5850` DVA, `+0x5858` size, `+0x585c` stride).
     - **`+0x58f0..+0x592f` (64 B):** Secondary / MCTF input surface descriptor — copy the same 64 bytes from `+0x5830..+0x586f` here when MCTF/secondary pyramid input is active in `Start_AVC`.
     - `+0x61b0 (u8) = 0`, `+0x61b4 (u32) = frame_slot_idx`, `+0x61b8 (u64) = bitstream_dva`, `+0x61c0 (u64) = pCodedHeader_dva` (zeroed `0xbaa8` B), `+0x61c8 (u32) = bitstream_max_bytes`.
     - `+0x6228 (u64) = frame_number`, `+0x6238 (u32) = frame_type` (`3` = IDR, `1` = P), `+0x6240 (u32) = qp`, `+0x6264 (u32) = display_idx`, `+0x6268 (u64) = timestamp`.

### 9.13 Live-Verified Full `Start_AVC(6)` Tail & Complete 40-Word `Process_AVC(8)` Layout `[VERIFIED-HW]`

Direct live DRAM extraction of `"IO"` TX ring slots (`ring_iova + 0x28200`), `"IO_T2H"` RX ring slots (`ring_iova + 0x37a00`), `Start_AVC(6)` (`ring_iova + 0x5000`, full `0x3180` B), both `Process_AVC(8)` slots (`+0x0a000` slot 0 & `+0x50000` slot 1, full `0x63d8` B each), and raw hardware bitstream output buffers on owned `t8132` hardware confirms every remaining non-zero field:

1. **Full `Start_AVC(6)` Tail (`+0x2fd8..+0x3158`):**
   - `+0x2fd8 = 1`, `+0x3004..=0x301c = 0xffff_fff3` (`-13`, 7 × `u32`), `+0x3020 = 0x0100_0001` (deblocking + 8×8 transform), `+0x302c..=0x3044 = 0xffff_fff3` (`-13`, 7 × `u32`), `+0x3048 = 1` (PPS active), `+0x3150 = 1`, `+0x3158 = 1`.
   - **`Start_AVC +0x0d50[0..2]` (`0x74000` B each) and `+0x0f50[0..2]` (`0xc000` B each)** are the pre-registered per-slot bitstream output buffers and `pCodedHeader` buffers — the exact same DVAs must be passed at `Process_AVC +0x61b8` (`bitstream_dva`), `+0x61c0` (`hdr_dva`), and `+0x61c8` (`0x74000`).
2. **Firmware Reclaim Behavior on `"IO"` TX Ring:**
   - When `AVEIOP0` consumes a submitted TX descriptor, it clears `slot[+0x08]` (`size = 0`) and sets bit 0 on `slot[+0x00]` (`w0 |= 1`) while preserving `fw_va` bits `[63:2]`.
3. **Complete Live-Verified `Process_AVC(8)` (`0x63d8` B) Non-Zero Word Map (40 Words Total):**
   - **Header (`+0x00..+0x47`):** `+0x00 = 8`, `+0x08 = cookie` (`700 + 100 * frame_num`), `+0x10 = session_handle`, `+0x18 = 1`, `+0x1c = 1` (H.264), `+0x20 = 0x15 + slot_idx`, `+0x24 = 0`, `+0x28 = 0x36`, **`+0x2c = 0x0140`** (also `0x0140` on `Complete(9)`), **`+0x30 (u64) = 0x02c4_0200`**, `+0x38 (u64) = timestamp`.
   - **Block 1 (`+0x099c..+0x12bc`, 6 words — firmware-native Annex-B slice header generation):** `+0x099c = 1`, `+0x09a8 = 2`, `+0x09bc = 1`, `+0x09d4 = 1`, `+0x0eb4 = 1`, `+0x12bc = 0xffff_ffff`. With `+0x099c = 1`, firmware synthesizes the complete Annex-B slice header (`00 00 00 01 65 ...` / `00 00 00 01 21 e1 ...`) directly into `bitstream_dva` without requiring host-built slice-header suffix bits.
   - **Block 2 `SVERC` (`+0x1610..+0x29fc`, 4 words):** `+0x1610 = fps` (`30`), `+0x1620 = bitrate_bps` (`1_500_000`), `+0x1680 = 3`, `+0x29fc = 0xffff_ffff`.
   - **Block 2 Input Surface (`+0x5830..+0x58ec`):** `+0x5830 (u64) = y_dva`, `+0x5838 = y_stride * height`, `+0x583c = y_stride`, `+0x5850 (u64) = uv_dva`, `+0x5858 = uv_stride * (height / 2)`, `+0x585c = uv_stride`, **`+0x58e8 = width`**, **`+0x58ec = height`** (no `+0x58f0` mirror copy in single-pass H.264).
   - **Block 2 Output & Timing (`+0x61b4..+0x6278`):** `+0x61b4 = slot_idx`, `+0x61b8 (u64) = bs_dva` (`Start_AVC +0x0d50[slot_idx]`), `+0x61c0 (u64) = hdr_dva` (`Start_AVC +0x0f50[slot_idx]`), `+0x61c8 = 0x74000`, `+0x6228 (u64) = frame_num`, **`+0x6238 = 5`** (normal RC coding: frame 0 auto-IDR, subsequent frames P-frames; `3` forces mid-stream IDR), **`+0x6268 (u64) = f64::to_bits(fps)`** (`0x403e_0000_0000_0000` for `30.0`), **`+0x6270 (u64) = pts_ticks`** at **`+0x6278 = 14_400_000`** (`0x00db_ba00` Hz timescale; e.g. `480_000` ticks/frame at 30 fps).
   - **Live Raw Output Confirmed:** `bitstream_dva` directly receives standard Annex-B H.264 NAL units (`00 00 00 01 21 e1 ...`, exact byte length matching VideoToolbox output).

### 9.14 Arbitrary-Resolution `(W, H)` Buffer Formulas, `Start_AVC(6)` Scaling & Clean Shutdown (`Halt(2)`)

Verified across `t8132` (`dev_id = 0x1a`, H.264 `codec = 1`, 8-bit 4:2:0 non-lossless) buffer-size calculators, descriptor wiring, SPS/level lookup tables, and live `640×368` captures. Let `aligned_w = align_up(W, 16)`, `aligned_h = align_up(H, 16)`, `mb_w = aligned_w >> 4`, `mb_h = aligned_h >> 4`, and `align16K(x) = (x + 0x3fff) & ~0x3fff`.

#### 1. Exact `Start_AVC(6)` Working-Buffer Scaling Formulas (All 11 Buffer Groups)

All 16 values below match the live `640×368` capture byte-for-byte. Every `SID 0` buffer allocation is rounded up to 16 KiB pages (`align16K`) by the allocator; where `Start_AVC` takes a raw sub-region byte length rather than the page-rounded backing size, both are listed explicitly.

| `Start_AVC(6)` Offset(s) | Slots | Role | Exact `t8132` H.264 8-bit 4:2:0 Formula (inputs `W = aligned_w`, `H = aligned_h`) | `640×368` (verified) | `1920×1088` (1080p) |
|---|---|---|---|---|---|
| `+0x0048` / `+0x0050` | 1 | `FwClient` state | Fixed constant `0x13_c000` (resolution-independent) | `0x13_c000` | **`0x13_c000`** |
| `+0x0390/+0x03a0`, `+0x03b0/+0x03c0` | 2 pairs | `Recon` (compressed Y+UV data & metadata headers) | `tx = (W+31)>>5`, `ty = (H+0x23)>>5`; `y_data = (((W+31)<<5) & ~0x3ff) * ty`; `y_hdr = ((32 << ((-(clz32(tx-1)+clz32(ty-1))) & 31)) + 0x7f) & ~0x7f`; `cx = ((W/2)+15)>>4`, `cy = ((H/2)+0x13)>>4`; `c_data = (((((W/2)<<5)+0x1e0) & ~0x1ff) * cy + 0x7f) & ~0x7f`; `c_hdr = ((8 << ((-(clz32(cx-1)+clz32(cy-1))) & 31)) + 0x7f) & ~0x7f`. Backing alloc per slot: `align16K(y_hdr + c_hdr + y_data + c_data)`. **DVA layout inside each slot:** `+0x03a0` (`y_hdr` DVA) = `base`, `+0x03a8` = `y_hdr`; `+0x0390` (`y_data` DVA) = **`base + y_hdr + c_hdr`**, `+0x0398` = `y_data` (chroma header sits at `base + y_hdr`, chroma data at `base + y_hdr + c_hdr + y_data`). | `y_data = 0x3_c000`, `y_hdr = 0x4000`, `c_hdr = 0x1000`, `y_off = +0x5000`, alloc = `0x6_0000` | `y_data = 0x20_d000`, `y_hdr = 0x2_0000`, `c_hdr = 0x8000`, `c_data = 0x10_6800`, **`y_off = +0x2_8000`**, **alloc = `0x33_c000`** |
| `+0x07d0/+0x07e0`, `+0x07f0/+0x0800` | 2 slots | `LFSRef` | `lfs_w = (mb_w + 3) >> 2`; `lfs_h = ((H << 4) + 0x3f0) & ~0xff`; `field_sz = (((lfs_h * lfs_w) + 0x1ff) & ~0x1ff) << 1`; backing alloc = `align16K(field_sz)`. Store `dva` at both `+0x07d0` & `+0x07e0` (`+0x07d8 = field_sz`, `+0x07e8 = 0`); repeat for slot 1 at `+0x07f0/+0x0800`. | field `0x2_0800` (alloc `0x2_4000`) | **field `0x10_a400`** (**alloc `0x10_c000`**) |
| `+0x0c10` / `+0x0c18` | 1 | `LFSResult` | `raw = ((((((W + 31) >> 5) * 0xa0) + 0x3f) & ~0x3f) * ((H + 63) >> 6) + 0x400) << 2`; alloc & field = `align16K(raw)`. | `0x1_4000` (`raw = 0x1_3c00`) | **`0xa_4000`** (`raw = 0xa_0600`) |
| `+0x0d50[0..2]` (stride `0x10`) | 3 | `CodedData` (bitstream slots) | `raw = max(W * H * 3 / 2, 640 * 480 * 3 / 2)`; alloc & field = `align16K(raw)`. Must also match `Process_AVC +0x61c8`. | `0x7_4000` (`raw = 0x7_0800`) | **`0x30_0000`** (`raw = 0x2f_d000`) |
| `+0x0f50[0..2]` (stride `0x10`) | 3 | `CodedHeader` (`pCodedHeader`) | Fixed `0xbaa8` B -> alloc & field = **`0xc000`** (resolution-independent). | `0xc000` | **`0xc000`** |
| `+0x1130[0..1]` (stride `0x10`) | 2 | `Colocated` (MV store) | `raw = (mb_w * mb_h) << 7` (`128 B` per macroblock); alloc & field = `align16K(raw)`. | `0x2_0000` (`raw = 0x1_cc00`) | **`0x10_0000`** (`raw = 0xf_f000`) |
| `+0x1350` / `+0x1358` | 1 | `SrcNeighborInfo` | `raw = max((((W + 15) >> 2) & ~3) << 6, 0x4000)`; alloc & field = `align16K(raw)`. | `0x4000` | **`0x8000`** (`raw = 0x7800`) |
| `+0x1390` / `+0x1398` | 1 | `SrcNeighborPixel` | `raw = max((((W + 15) >> 2) & ~3) << 8, 0x4000)`; alloc & field = `align16K(raw)`. | `0xc000` (`raw = 0xa000`) | **`0x2_0000`** (`raw = 0x1_e000`) |
| `+0x13d0` / `+0x13d8` | 1 | `SrcNeighborData` | `raw = max(mb_w * 56, 0x4000)`; alloc & field = `align16K(raw)`. | `0x4000` | **`0x4000`** (`raw = 0x1a40`) |
| `+0x1410..+0x15c8` (`4×2` pairs) | 8 pairs | `EntropyCoding` (data + header per pair) | `ec_data = (((W << 6) + 0x3c0) & ~0x3ff) * ((mb_h + 3) >> 2)`; `ec_hdr = (H + 0x7f) & ~0x7f`; backing alloc per slot = `align16K(ec_data + ec_hdr)`. **DVA layout per pair:** `data_dva = base`, `data_sz = ec_data`; **`hdr_dva = base + ec_data`**, `hdr_sz = ec_hdr`. Pair offsets: `(+0x1410/+0x1420), (+0x1430/+0x1440), (+0x1490/+0x14a0), (+0x14b0/+0x14c0), (+0x1510/+0x1520), (+0x1530/+0x1540), (+0x1590/+0x15a0), (+0x15b0/+0x15c0)`. | `ec_data = 0x3_c000`, `ec_hdr = 0x180`, alloc = `0x4_0000` | **`ec_data = 0x1f_e000`**, **`ec_hdr = 0x480`**, **alloc = `0x20_0000`** |

*(Total `1920×1088` backing pool across all 11 groups = **`0x025c_0000` (37.75 MiB)** before optional 16 KiB guard pages.)*

#### 2. `Start_AVC(6)` & `Process_AVC(8)` Resolution-, FPS-, Bitrate- & Profile/Level-Dependent Words

| Struct & Offset | Width | Field Meaning | `640×360 @ 30fps, 1.5 Mbps` | `1920×1080 @ 120fps, 12 Mbps` |
|---|---|---|---|---|
| `Start_AVC +0x0220` | `u32` | `ExpectedFrameRate` (`iFrameRate`; defaults to `30` if `<= 0`) | `30` | **`120`** (or `60`) |
| `Start_AVC +0x0238` | `u32` | `AverageBitRate` (bits/sec) | `1_500_000` | **`12_000_000`** |
| `Start_AVC +0x02b8` | `u32` | Rate-control target FPS copy | `30` | **`120`** (or `60`) |
| `Start_AVC +0x0310` | `u32` | Rate-control max/nominal FPS copy | `30` | **`120`** (or `60`) |
| `Start_AVC +0x0368` | `u32` | `aligned_w` (`align_up(W, 16)`) | `640` | **`1920`** |
| `Start_AVC +0x036c` | `u32` | `aligned_h` (`align_up(H, 16)`) | `368` | **`1088`** |
| `Start_AVC +0x25d4` | `u32` | `sSliceMap.iNum` (slice count, `1..=32`) | `1` | **`1`** |
| `Start_AVC +0x25dc` | `u32` | `sSliceMap.iHeight[0]` (single-slice height = `aligned_h`) | `368` | **`1088`** |
| `Start_AVC +0x291c` | `u32` | `ProfileEnum` (`2`=Baseline 66, `4`=Main 77, `6`=High 100) | `6` (High) | **`6`** (High) |
| `Start_AVC +0x2938` | `u32` | `LevelEnum` (lookup table below; **not** raw `level_idc`!) | `9` (`level_idc=30`, L3.0) | **`16`** (`level_idc=51`, L5.1; `14` for 1080p60 L4.2) |
| `Start_AVC +0x2d4c` | `u32` | SPS `pic_width_in_mbs_minus1` (`mb_w - 1`) | `39` (`0x27`) | **`119`** (`0x77`) |
| `Start_AVC +0x2d50` | `u32` | SPS `pic_height_in_map_units_minus1` (`mb_h - 1`) | `22` (`0x16`) | **`67`** (`0x43`) |
| `Start_AVC +0x2db4` | `u32` | SPS `frame_cropping_flag` (`1` if `W != aligned_w \|\| H != aligned_h`) | `1` | **`1`** (`1088 != 1080`) |
| `Start_AVC +0x2dbc` | `u32` | SPS `frame_crop_right_offset` (`(aligned_w - W) / 2` for 4:2:0) | `0` | **`0`** |
| `Start_AVC +0x2dc4` | `u32` | SPS `frame_crop_bottom_offset` (`(aligned_h - H) / 2` for 4:2:0) | `4` (`(368-360)/2`) | **`4`** (`(1088-1080)/2`) |
| `Start_AVC +0x2dc8` | `u32` | SPS `vui_parameters_present_flag` | `1` | **`1`** |
| `Process_AVC +0x1610` | `u32` | Per-frame `SVERC` FPS | `30` | **`120`** (or `60`) |
| `Process_AVC +0x1620` | `u32` | Per-frame `SVERC` target bitrate (bps) | `1_500_000` | **`12_000_000`** |
| `Process_AVC +0x5838/3c` | `u32` | Linear NV12 Y plane size (`y_stride * aligned_h`) & `y_stride` | `640*368`, `640` | `y_stride * 1088`, `y_stride` (`>= 1920`, 64-B aligned) |
| `Process_AVC +0x5858/5c` | `u32` | Linear NV12 UV plane size (`uv_stride * (aligned_h/2)`) & `uv_stride` | `640*184`, `640` | `uv_stride * 544`, `uv_stride` |
| `Process_AVC +0x58e8/ec` | `u32` | Source frame `width`, `height` | `640`, `360` (or `368`) | **`1920`**, **`1080`** (or `1088`) |
| `Process_AVC +0x61c8` | `u32` | `bitstream_max_bytes` (must match `Start_AVC +0x0d50[slot]` size) | `0x7_4000` | **`0x30_0000`** |
| `Process_AVC +0x6268` | `u64` | `f64::to_bits(fps)` | `0x403e_0000_0000_0000` (`30.0`) | **`0x405e_0000_0000_0000`** (`120.0`) / `0x404e_0000_0000_0000` (`60.0`) |
| `Process_AVC +0x6270` | `u64` | `pts_ticks` at `+0x6278 = 14_400_000` Hz | `frame * 480_000` | **`frame * 120_000`** (`120 fps`) / `frame * 240_000` (`60 fps`) |

- **`LevelEnum` Table (`Start_AVC +0x2938`, 1-based index into 20-entry table):**
  `9` -> L3.0 (`level_idc=30`, `40,500` MB/s, `1,620` MB/f), `10` -> L3.1 (`31`, `108,000` MB/s, `3,600` MB/f), `11` -> L3.2 (`32`, `216,000` MB/s, `5,120` MB/f), `12` -> L4.0 (`40`, `245,760` MB/s, `8,192` MB/f — 1080p30), `13` -> L4.1 (`41`, `245,760` MB/s, `8,192` MB/f, 50 Mbps), `14` -> L4.2 (`42`, `522,240` MB/s, `8,704` MB/f — **1080p60**), `15` -> L5.0 (`50`, `589,824` MB/s — insufficient for 1080p120!), **`16` -> L5.1 (`51`, `983,040` MB/s, `36,864` MB/f, 240 Mbps — required for 1080p120: `8,160 * 120 = 979,200 <= 983,040`)**, `17` -> L5.2 (`52`, `2,073,600` MB/s, 240 Mbps — 4K60 / 1080p240 headroom).
- **Unmodified userspace-template constants:** `+0x0214 = 925` (`0x39d`), `+0x0218 = 24`, `+0x26f8 = 21` (`0x15`) are copied verbatim from userspace `InitParams` without kernel driver modification; retain their verified defaults unless a firmware log explicitly flags a constraint.

#### 3. Exact Clean Shutdown Sequence (`Stop(7)` -> `Close(4)` -> `Halt(2)` -> `CPU_STATUS = 0x6e`)

1. **Channel Teardown:** After flushing the final frame with `Complete(9)`, submit `Stop(7)` (`op = 7`, `0x48` B) and wait for `"IO_T2H"` completion + `ave[2]+0x0010 = 0x8` W1C ack, then submit `Close(4)` (`op = 4`, `0x48` B) and wait for `"IO_T2H"` completion + ack. (Same `0x48`-byte channel header layout as `Complete(9)` with `+0x00 = 7` / `4`, `+0x20 = 7` / `4`.)
2. **IOP-Level `Halt(2)` (`op = 2`, `0x48` Bytes = 72 Bytes, zeroed first, inside `ring_iova`):**

| Offset in `Halt(2)` | Width | Exact `t8132` Value | Meaning |
|---|---|---|---|
| `+0x00` | `u32` | **`2`** | Opcode `2` (`Halt`) |
| `+0x08` | `u64` | `0` | Unused (IOP-level, no channel cookie) |
| `+0x18` | `u32` | `0` | Unused |
| `+0x20` | `u32` | **`0xffff_ffff`** | Broadcast / IOP-level sentinel (`+0x24 = 0`) |
| `+0x30` | `u64` | **`0x002d_c6c0`** | Timeout budget (`3,000,000` ticks) |
| `+0x38` | `u64` | non-zero ticks | Host timestamp (`CNTPCT`) |
| `+0x40` | `i32` | `0` | Completion status (`0` = OK) |

   Submit `Halt(2)` on `"IO"` TX ring (`size = 0x48`, `DOORBELL = 0x2`), wait for `"IO_T2H"` RX completion (`~1.23 ms`, `status = 0`), preserve `w0 | 1`, W1C ack `ave[2]+0x0010 = 0x8`, and echo `ave[2]+0x000c = 0x8`.
3. **IOP Halt Doorbell & Clean Quiesce:**
   - Write `ave[2]+0x0018 = 0x0` (`MSG0 = 0`).
   - Write `ave[2]+0x000c = 0x2` (`DOORBELL = 0x2`).
   - Poll `ave[1]+0x600048` (`CPU_STATUS`) until **`== 0x6e`** (`~290 µs`, transitions `0x6c -> 0x6e`) **and** poll `ave[2]+0x0018` (`MSG0`) until **`== 0x0804_2006`** (firmware clean-halt sentinel).
   - Write `ave[2]+0x0118 = 0x1`.
   - Clear fabric enable bit 0: `ave[4]+0x0104 &= ~1` (`0x1_0000`), `ave[4]+0x0108 &= ~1` (`0x4_1330`), then power down PMGR domains (`AVE` / `VENC*`).

### 9.15 4K (`3840×2160`) Bring-Up, `VENC0`/`MSR0` DVFS Architecture, Encoder Speed Knobs, H.264 vs HEVC Capabilities & `SCALER0` `MSR20` Limits (`t8132`)

Verified against owned `t8132` ADT (`/arm-io/pmgr`, `/arm-io/pmp`, `/arm-io/ave`, `/arm-io/scaler0`), static hardware capability tables (`dev_id = 0x1a`, `MSR20` `hardware-version = 0x14`), `AVE` buffer-size/command-packing logic, and live `t8132` hardware captures.

#### 1. `VENC0` (`AVE`) and `MSR0` (`SCALER0`) DVFS & Clock Architecture on M4 (`t8132`)

- **Engine Count (`t8132`, `dev_id = 0x1a`):** Base M4 implements **`sve_num = 1`** (`1` VENC hardware core, `num_per_group = 1`, `max_clients = 64`). Dual VENC (`sve_num = 2`) exists only on higher-tier dies (`dev_id = 0x17`, `0x1f`).
- **Shared `VDD_SOC` Rail & `PMP` DVFS Ownership:**
  - Both `VENC0` (`/arm-io/pmgr/clocks[39]`, `clk_idx = 0x4f`, `clock-id = 0x1ae`) and `MSR0` (`clocks[36]`, `clk_idx = 0x4c`, `clock-id = 0x18f`) reside on the **`SOC` (`VDD_SOC`) voltage rail** (`/arm-io/pmgr/voltage-states0`: 4 discrete rail states at **`660 mV` (`P0`), `670 mV` (`P1`), `760 mV` (`P2`), `790 mV` (`P3`)**; entries encode sentinel `1` rather than Hz because clock-frequency selection is owned by the **`PMP`** RTKit coprocessor).
  - Neither `AVE` nor `SCALER0` writes PLL/divider registers directly. Instead, their ADT `clock-gates`/`power-gates` contain **virtual PMP perf-state voters** (`flag = 0x52`):
    - `AVE` (`/arm-io/pmp/iop-pmp-nub/soc-device[19]`, `id = 0x0a`): **`VENC-AVE-VNOM`** (`dev 0x14d`, `w0 = 0x0a00_0152`, `VMid/VNOM = 1`) and **`VENC-AVE-VMAX`** (`dev 0x14c`, `w0 = 0x0a00_0252`, `VMax = 2`). `AVE` perf-state mapping: `Off/VMin -> 0`, `VMid/VMid2 -> 1 (VNOM)`, `VMax -> 2 (VMAX)`.
    - `SCALER0` (`soc-device[21]`, `id = 0x0c`): **`MSR-SOC-VNOM`** (`dev 0x146`, `w0 = 0x0c01_0152`, level `1`) and **`MSR-SOC-VMAX`** (`dev 0x145`, `w0 = 0x0c01_0252`, level `2`). ADT specifies `perf-clocks = [0, 3]` and **`perf-workloads = [0x7e8fff, 0, 0x7e9000, 0]`** (`0x7e9000 == 8,294,400 == 3840 × 2160`), switching `SCALER0` to its maximum clock state (`MSR-SOC-VMAX`) at `>= 4K` frame area.
  - Under macOS, PMGR encodes per-client perf votes into a 64-bit PMP dashboard word (`bits[4:0]` = SOC/device perf-state, `bits[35:32..47:44]` = auxiliary domain nibbles, `bits[51:48]` = `DCS` state, `bit[61] = 1`) written directly to the auto-notifying PMP PTD update window (`0x3_803d_0000 + slot * 8`; see §9.17), serviced by the **`PMP` RTKit coprocessor** (`/arm-io/pmp`, `reg[0] = 0x3_80e0_0000`, shared SRAM `reg[2] = 0x3_8050_0000` `size = 0xc0000`). Although iBoot pre-loads the PMP firmware into RAM (`pre-loaded = 1`), `PMP` does **not** run until started via RTKit mailbox handshake (`[PMP] PMP started`).
- **Bare-Metal PMGR Telemetry Slices & Voltage-Safety Invariant:**
  - `PMGR_SOC` (`reg[0] = 0x3_8070_0000`) + `0x20100 + clk_idx * 0x20` (`perf-regs[2]`) exposes per-clock gate/ACG control (`+0x00` bits `[2:0]`, poll `0x3_8072_0004` bit 0) and active-cycle telemetry counters (`+0x10/+0x14`): **`FAST_AF` = `0x3_8072_0960`**, **`MSR0` = `0x3_8072_0a80`**, **`VENC0` = `0x3_8072_0ae0`**. These registers do **not** program PLL/divider frequencies.
  - `PMGRCLKGEN_SOC_TOP` (`reg[2] = 0x3_8000_0000`, `size = 0x7c000`; `perf-regs[1]` = `0x3_8006_d800` for `PLL0..9` telemetry) holds SoC PLLs and NCLK mux/dividers initialized by iBoot for the boot `VDD_SOC` voltage. **Safety invariant:** Bare-metal EL1 must **never** raise `PMGRCLKGEN_SOC_TOP` NCLK dividers for `VENC0`/`MSR0` without first raising `VDD_SOC` (`voltage-states0` up to `790 mV` via SPMI/PMU or booted `PMP`), as overclocking above the active rail voltage triggers hard SoC hang/SError. Safe bare-metal clock boost requires booting `PMP` RTKit and voting `VENC-AVE-VMAX` + `MSR-SOC-VMAX`; without `PMP`, maximize throughput via `AVE` `eThroughputMode`, `LookAhead = 0`, `CAVLC`, and `SCALER0 || AVE` double-buffered overlap.

#### 2. 4K (`3840×2160`) `AVE` H.264 Working Buffers, `Start_AVC(6)` / `Process_AVC(8)` Parameters & Caps

- **Hardware Resolution Range (`t8132`, `dev_id = 0x1a`):**
  - **H.264 (AVC):** Min `192×96` (1 slice; 2/3/4-slice mins `352×208`, `496×336`, `656×464`), **Max `4096×4096`**. **`3840×2160` (`240×135` MBs = `32,400` MBs) is natively supported and exact 16×16 aligned (`aligned_w = 3840`, `aligned_h = 2160`, zero cropping).**
- **Exact `3840×2160` Working-Buffer Sizes (Verified Against All 11 `t8132` Calculators):**

| `Start_AVC(6)` Offset(s) | Slots | Role | Exact `3840×2160` Sub-Fields & Backing Alloc (`align16K`) | Total Bytes |
|---|---|---|---|---|
| `+0x0048` / `+0x0050` | 1 | `FwClient` | `0x13_c000` | `0x0013_c000` |
| `+0x0390/+0x03a0`, `+0x03b0/+0x03c0` | 2 | `Recon` | `tx=120, ty=68`; `y_hdr=0x8_0000`, `c_hdr=0x2_0000`, **`y_off=+0xa_0000`**, `y_data=0x7f_8000`, `c_data=0x3f_c000`; **alloc = `0xc9_4000`** (`12.58 MiB`/slot) | `0x0192_8000` |
| `+0x07d0/+0x07e0`, `+0x07f0/+0x0800` | 2 | `LFSRef` | `lfs_w=60, lfs_h=0x8a00`; **field = `0x40_b000`**, **alloc = `0x40_c000`** (`4.05 MiB`/slot) | `0x0081_8000` |
| `+0x0c10` / `+0x0c18` | 1 | `LFSResult` | `raw = 0x27_e800`; **alloc & field = `0x28_0000`** (`2.50 MiB`) | `0x0028_0000` |
| `+0x0d50[0..2]` (stride `0x10`) | 3 | `CodedData` | `raw = 0xbd_d800` (`3840*2160*3/2`); **alloc & field = `0xbe_0000`** (`11.875 MiB`/slot; see cap note below) | `0x023a_0000` |
| `+0x0f50[0..2]` (stride `0x10`) | 3 | `CodedHeader` | Fixed `0xc000` | `0x0002_4000` |
| `+0x1130[0..1]` (stride `0x10`) | 2 | `Colocated` | `raw = 32400 << 7 = 0x3f_4800`; **alloc & field = `0x3f_8000`** (`3.97 MiB`/slot) | `0x007f_0000` |
| `+0x1350` / `+0x1390` / `+0x13d0` | 1 ea. | `SNI` / `SNP` / `SND` | **`0x1_0000`** (`raw 0xf000`) / **`0x3_c000`** / **`0x4000`** (`raw 0x3480`) | `0x0005_0000` |
| `+0x1410..+0x15c8` (`4×2` pairs) | 8 | `EntropyCoding` | **`ec_data = 0x7f_8000`**, **`ec_hdr = 0x880`**, **alloc = `0x7f_c000`** (`7.98 MiB`/slot) | `0x03fe_0000` |

  - **`CodedData` 4K Cap Check:** For standard 8-bit 4:2:0 (`is_lossless = 0`), the calculator computes `base = align16(W) * H * 3 / 2` (`0xbd_d800` -> `0xbe_0000`) with floor `640×480×3/2 = 0x7_0800` and non-binding cap `2 * base`. Only when `rc_mode == 2` and `qp >= 13` and `size > 0x80_0001` (`8 MiB`) does the driver optionally halve the buffer (`0x5f_0000`, floored at `0x40_0000`). Using **`0xbe_0000`** is guaranteed safe for all RC modes (total 4K working pool = **`0x090e_0000` = `144.88 MiB`**, `9,272` 16 KiB pages = **5 DART L2 tables**; `0x5f_0000` shrinks the pool to `0x07f1_0000` = `127.06 MiB`, `8,132` pages). Ensure `dart-ave` `SID 0` supports **`>= 6` L2 page tables (`>= 192 MiB` IOVA span)** to cover the working pool plus input NV12 ring surfaces and rings.
- **4K `Start_AVC(6)` & `Process_AVC(8)` Overrides (Delta from §9.14):**
  - `Start_AVC +0x0368 / +0x036c` = `3840`, `2160`; `Start_AVC +0x25d4 / +0x25dc` = `1`, `2160` (`sSliceMap.iNum = 1`, `iHeight[0] = 2160`).
  - `Start_AVC +0x2d4c / +0x2d50` = `239` (`0xef`), `134` (`0x86`); **`+0x2db4 / +0x2dbc / +0x2dc4` = `0`, `0`, `0`** (no cropping).
  - **`Start_AVC +0x2938` (`LevelEnum`):** `16` = L5.1 (`983,040` MB/s -> 4K30), **`17` = L5.2** (`level_idc = 52`, `2,073,600` MB/s, `36,864` MB/f, 240 Mbps -> **4K60**), **`18` = L6.0** (`level_idc = 60`, `4,177,920` MB/s, 240 Mbps -> **4K120**), `19` = L6.1 (`61`, 480 Mbps), `20` = L6.2 (`62`, 800 Mbps).
  - `Start_AVC +0x0238` / `Process_AVC +0x1620`: `25_000_000..50_000_000` bps (`25–50 Mbps` nominal for 4K60).
  - `Process_AVC +0x5838/3c` = `0x7e_9000` (`3840 * 2160`), `3840`; `+0x5858/5c` = `0x3f_4800` (`3840 * 1080`), `3840`; `+0x58e8/ec` = `3840`, `2160`; `+0x61c8` = `0xbe_0000` (matching `Start_AVC +0x0d50`).

#### 3. `AVE` Low-Latency / Max-FPS Tuning Knobs & H.264 vs HEVC Capabilities (`t8132`)

- **Verified Firmware Speed / Latency Knobs:**
  - **`Process_AVC +0x1680` (`u32`, `Block2 + 0x3c0` = `eThroughputMode`):** Controls hardware ME/RDO speed-vs-quality tier per frame. Live captures sent **`3` (`Normal`)**. Full enum: `1` = `Slow`, `2` = `Medium`, `3` = `Normal`, `4` = `Turbo-low`, **`5` = `Turbo`** (rated 4K60 tier), **`6` = `Ultra`**, **`7` = `Ultra1`** (fastest tier; sets firmware fast-path flag at `Block2_ext + 0x743`). Sweeping `3 -> 5 -> 6 -> 7` directly reduces hardware cycles/MB on the AVE pipeline.
  - **`Start_AVC +0x02fc` (`u32`, `MaxLookAhead`):** Live captures sent `1` (1-frame lookahead buffer). Setting **`0`** removes lookahead buffering latency (emits frame 0 immediately without waiting for frame 1 or `Complete(9)`).
  - **`Start_AVC +0x2fd8` (`u32`, PPS `entropy_coding_mode_flag`):** `1` = CABAC (default), **`0` = CAVLC** (reduces serial bit-level entropy bottleneck at high 4K MB/s and high bitrates).
  - **`SearchRange` (`t8132` `DevCap`):** H.264 supports mode `0` (`192×96`, default) and mode `1` (`128×64`); HEVC additionally supports mode `6` (`96×64`).
  - **Zero-Overhead `SCALER0 || AVE` Overlap:** Double-buffer two NV12 surfaces (`nv12[0..1]`, `11.875 MiB` each) and trigger `SCALER0` for frame `N+1` immediately after ringing `AVE` TX doorbell for frame `N`. Because `SCALER0` (`0x5_0500_0000` / `dart-scaler`) and `AVE` (`0x4_2100_0000` / `dart-ave`) are fully independent engines, frame period collapses from `T_scaler + T_ave` to `max(T_scaler, T_ave) = T_ave`.
- **H.264 vs HEVC Capability & Throughput Comparison (`t8132`, `dev_id = 0x1a`):**

| Metric (`t8132`, `dev_id = 0x1a`) | H.264 (AVC, `codec = 1`) | HEVC (`codec = 2`) |
|---|---|---|
| Max hardware resolution | **`4096 × 4096`** | **`8192 × 16384` / `16384 × 8192`** (`65536 × 8192` tiled) |
| Rated real-time pixel rate (8-bit 4:2:0) | **`248,832,000` pix/s** (`4K @ 30 FPS`, `1080p @ 120 FPS`) | **`497,664,000` pix/s** (**`4K @ 60 FPS`**, 8-bit & 10-bit — **2× H.264!**) |
| Rated `DevCap` `Throughput` ceiling | `972,000` MB/s (`mode = 3` `Normal`) | **`1,944,000` MB/s** (`mode = 5` `Turbo`, `1,134k..1,944k` MB/s) |
| Smallest `SearchRange` preset | `128 × 64` (mode 1) | `96 × 64` (mode 6) |
| Live `run42` `640×360` timings (`Start` / IDR / P1 / P2) | `1.39 ms` / `1.16 ms` / `0.58 ms` / `1.28 ms` (3-frame span `4.27 ms`) | `3.27 ms` / `1.28 ms` / `0.83 ms` / `0.65 ms` (3-frame span `4.28 ms`) |

  - **4K Throughput Guidance:** At `640×360`, H.264 and HEVC have identical ~`4.27–4.28 ms` 3-frame latency. At `3840×2160`, linear MB scaling from bare-metal `1080p` (`6.285 ms` AVE H.264 at `mode = 3`) predicts ~`25.0 ms` (~`40 FPS`) baseline H.264 before `eThroughputMode = 5/6/7` and `CAVLC` tuning. If H.264 saturates the single VENC engine below 60 FPS, **HEVC (`codec = 2`)** is Apple's native 2×-throughput 4K60 path on `t8132` due to 32×32/64×64 CTUs reducing transform/entropy block count by 4×–16× relative to 16×16 H.264 macroblocks.

#### 4. `SCALER0` (`MSR20`, `hardware-version = 0x14`) 4K Limits & DART Requirements

Verified directly from the static `MSR20` (`hw_ver = 0x14`, `sub = 0x010e_0037`) capability record:

- **Maximum Dimensions:** `MaxSourceWidth = 65,536`, `MaxSourceHeight = 65,536`, `MaxDestWidth = 65,536`, `MaxDestHeight = 65,536` (`MaxAseSource = 32,768 × 32,768`, `Min = 4`). `3840 × 2160` is >17× below every hardware bound.
- **Stride Limit:** `max_stride_bytes` (`hwCaps + 0x1c4`) is **`0` (disabled)** on `MSR16+`/`MSR20`. All `IOSA` width, height, and stride registers (`§8.4`: `win0 +0x1d8`, `+0x1fc..+0x200`, `+0x234..+0x24c`, `+0x2c0..+0x2c4`, `+0x2dc..+0x2e0`, `+0x308..+0x31c`) are 32-bit `u32` words; `BGRA8888` stride **`15,360` (`0x3c00`)** and `NV12` Y/UV stride **`3,840` (`0x0f00`)** fit within 16 bits and are exact 64-byte multiples (`240 × 64` and `60 × 64`).
- **Single-Pass Execution:** 1:1 linear `3840×2160 BGRA8888 -> NV12` executes in a single pass with no horizontal striping/tiling required (`win0 +0x100c..+0x2024` remain `0x0040_0000`). Scaled from `1920×1080` (`0.878 ms`), 4K CSC takes **~`3.5 ms` (~`285 FPS`)** at post-iBoot clocks — ~7× faster than `AVE` and completely hidden once overlapped with `AVE`.
- **Critical `dart-scaler` L2 Table Sizing Warning:** A `3840×2160` `BGRA8888` frame is **`33,177,600` B (`0x01fa_4000`, `2,025` 16 KiB pages = `31.64 MiB`)**, and an `NV12` output frame is **`12,441,600` B (`0x00bd_d800`, `760` pages = `11.875 MiB`)**, totaling **`2,785` pages (`43.52 MiB`)** (or `3,545` pages / `55.39 MiB` with double-buffered NV12). Because a single 16 KiB DART L2 page table maps only `2,048` pages (`32 MiB`), `dart-scaler` `SID 0` **must** allocate **`>= 2` L2 tables** (recommend `>= 3` L2 tables = `96 MiB` IOVA span) before submitting 4K frames.

### 9.16 `AVE` HEVC (`codec = 2`, 8-bit 4:2:0 Main Profile) Exact Protocol (`t8132`)

Verified against `t8132` (`dev_id = 0x1a`) command builders (`Start_HEVC`, `Process_HEVC`, `ExtractCodedHeader`), all 11 HEVC working-buffer calculators, HEVC VPS/SPS/PPS/Slice/STRPS serializers, and live `t8132` HEVC hardware captures (`497.7 Mpix/s` rated real-time 4K60 rate — `2×` H.264).

#### 1. Session Cadence & Command Header Deltas vs H.264 (`§9.7`–`§9.14`)

Boot stages `1..4b` (`AVE` power/clock/fabric, `dart-ave`, firmware ELF load, `Init(0)`, `Config(1)`) and shutdown (`Halt(2)`) are **100% identical** to H.264. Only the per-session commands change `codec_id` (`+0x1c`) from `1` to **`2`** and use the HEVC payloads below:

| Command | Op (`+0x00` `u16`) | Total Bytes | Header Key Fields (`+0x18`, `+0x1c`, `+0x20`, `+0x24`, `+0x28`, `+0x2c`) |
|---|---|---|---|
| `Config(1)` | `1` | `0x78` | Identical to H.264 (`+0x20 = 0xffff_ffff`, `+0x60 = 0x12` MCC DSID) |
| `Open(3)` | `3` | Same as H.264 | `+0x18 = 1`, **`+0x1c = 2`** (`HEVC`), rest identical to H.264 |
| `Start_HEVC(6)` | `6` | **`0x1_3f28`** (`81,704` B) | `+0x18 = 1`, **`+0x1c = 2`**, `+0x20 = 6`, **`+0x24 = 0xc8`**, `+0x28 = 0x36`, **`+0x2c = 0x0000_01e0`** |
| `Process_HEVC(8)` | `8` | **`0xb1bc`** (zero `0xb1c0`) | `+0x18 = 1`, **`+0x1c = 2`**, `+0x20 = 0x15 + slot_idx`, **`+0x24 = 0`**, `+0x28 = 0x36`, **`+0x2c = 0x0000_0020`** (`[VERIFIED-HW]` live `t8132` DRAM capture) |
| `Complete(9)` | `9` | `0x48` | `+0x18 = 1`, **`+0x1c = 2`**, `+0x20 = 9`, `+0x28 = 0x36`, **`+0x2c = 0x0000_0020`** |
| `Halt(2)` | `2` | Same as H.264 | Identical to `§9.14` |

#### 2. All 11 HEVC (`codec = 2`, 8-bit 4:2:0) Working-Buffer Formulas & Verified Sizes

Let `ctu32_w = (W + 31) >> 5`, `ctu32_h = (H + 31) >> 5`, and `align16k(x) = (x + 0x3fff) & ~0x3fff`. For `Start_HEVC(6)` (`+0x0368..+0x27c7`), all 11 DVA slots sit at the **exact same command offsets** as `Start_AVC(6)` (`§9.14`):

| Buffer Role (`Start_HEVC` Offset) | Slots | Exact HEVC (`codec = 2`, 8-bit 4:2:0) Formula | `640×360` | `1920×1080` | `3840×2160` (4K) |
|---|---|---|---|---|---|
| `FwClient` (`+0x0048/+0x0050`) | 1 | Fixed `0x13_c000` | `0x13_c000` | `0x13_c000` | `0x13_c000` |
| `Recon` (`+0x0390..+0x03c0`) | 2 | **Identical to H.264** (`§9.14`/`§9.15`) | `0x6_0000` (`y_off 0x5000`) | `0x32_8000` (`y_off 0x2_8000`) | `0xc9_4000` (`y_off 0xa_0000`) |
| `LFSRef` (`+0x07d0..+0x0800`) | 2 | Live `t8132` HEVC: `ctu32_w * ctu32_h * 0x80` (`align16k` backing) | `0x7800` (`0x8000`) | `0x3_fc00` (`0x4_0000`) | `0xf_f000` (`0x10_0000`) |
| `LFSResult` (`+0x0c10/+0x0c18`) | 1 | **Identical to H.264** | `0x1_4000` | `0xa_4000` | `0x28_0000` |
| `CodedData` (`+0x0d50[0..2]`) | 3 | `align16k(max(align32(W) * align16(H) * 3 / 2, 640*480*3/2))` | `0x7_4000` | `0x2f_8000` | `0xbe_0000` (`11.88 MiB`) |
| `CodedHeader` (`+0x0f50[0..2]`) | 3 | Fixed `0xc000` (`48 KiB`) | `0xc000` | `0xc000` | `0xc000` |
| `Colocated` (`+0x1130[0..1]`) | 2 | `align16k(ctu32_w * ((ctu32_h + 1) & ~1) * 64)` | `0x4000` | `0x2_0000` | **`0x8_0000`** (`5×` < H.264) |
| `SNI` (`+0x1350`) / `SNP` (`+0x1390`) / `SND` (`+0x13d0`) | 1 ea. | Live `t8132` single-slice (`+0x1360/+0x13a0/+0x13e0 = 0`): `align16k(max(ctu32_w * 0xc0 / 0x200 / ..., 0x4000))` | `0x4000` ea. | `0x4000` / `0x8000` / `0x4000` | `0x8000` / `0x1_0000` / `0x4000` |
| `SNFwData` (`+0x2520[0..1]`, stride `0x10`) | **2 (`t8132`)** | **LIVE-VERIFIED OFFSET `+0x2520/+0x2530` (NOT `+0x2540/+0x2550`!):** `align16k(max((((W * 2 + 0x3e) & ~0x3f) + 0x7f) & ~0x7f, 0x4000))` | `0x4000` | `0x4000` | `0x4000` |
| `SliceHeader` (per-frame `Process_HEVC +0x0d88`) | 3 | `256 × 1 KiB` RW buffer (`0x4000`..`0x4_0000`; firmware writes Annex-B HEVC slice header `00 00 00 01 28/02 01 ...` here while CABAC payload goes to `CodedData`) | `0x4000` | `0x4000` | `0x4000` |
| `EntropyCoding` (`+0x1410,+0x1430,+0x1490,+0x14b0`) | **4 (`2×2` on `t8132`)** | **LIVE-VERIFIED `t8132` (`[VERIFIED-HW]`):** `ec_data_bytes = 0x900 * ctu32_w * ((ctu32_h + 1) >> 1)` (`ec_hdr_bytes = (align16(H) + 0x7f) & ~0x7f`; `alloc = align16k(ec_data + ec_hdr)`). `2 × 2 = 4` slots (`j = 0..1` stride `+0x80`, `i = 0..1` stride `+0x20`). | **`0x4_4000`** (`0x4_3800 + 0x180`) | **`0x24_0000`** (`0x23_dc00 + 0x480`) | **`0x8f_8000`** (`0x8f_7000 + 0x880`) |

- **Live-Verified `Start_HEVC(6)` Key Fields (`[VERIFIED-HW]`, 307 non-zero words in `0x1_3f28` B):**
  - Header & `VideoParams`: `+0x0078 = 0x100`, `+0x00c0 = 2` (HEVC), `+0x0208 = 1`, `+0x0300 = 0x776` (HEVC capability mask vs `0x202` H.264), `+0x0370 = 0x0200_0002`, `+0x0384 = 0`.
  - Control block (`+0x2580..+0x27c0`): `+0x2580 = 0x0100_0004`, `+0x2584 = 0x0000_0100`, `+0x258c = 0`, `+0x259c = 1`, `+0x26e0 = 0x000a_0000`, `+0x26fc = 0x15`, `+0x2700 = 2`, `+0x270c = 2`, `+0x2710 = 1`.
  - Parameter-set descriptor table (`+0x27c8..+0x291b`) & raw Annex-B slots (`VPS+0x2ec4`, `SPS+0x1c74`, `PPS+0x2198`) stay **zero** on `t8132`; firmware reads only the structured fields.
  - `ProfileTierLevel` (`VPS` `+0x291c` & `SPS` `+0x58e8`): `Tier` at `+0x18`, `Profile` at `+0x1c`, `compat[1..2]` at `+0x20 = 0x0001_0100`, `flags` at `+0x40 = 0x0101_0001`, **`LevelEnum` at `+0x50`** (`3 = L2.1 (63)`, `7 = L4.1`, `9 = L5.1`, `10 = L5.2`).
  - `HEVC_SPS[0]` (`+0x58e8`): **`+0x01d4 = ctu32_w`** (`20` / `60` / `120`) and **`+0x01d8 = ctu32_h`** (`12` / `34` / `68`) are mandatory; `+0x0200..+0x0218 = [4; 7]`; VUI/HRD defaults at `+0x1bc8..+0x1c70`.
  - `HEVC_PPS[0]` (`+0x95e0`): `+0x002a = 1`, `+0x002c = 2`, `-13` (`0xffff_fff3`) QP offset tables at `+0x0034..+0x004c` & `+0x0054..+0x006c`, WPP `+0x0075 = 1`, `+0x0886 = 1`, `+0x2154 = 2`, `+0x2194 = 1`.
  - `HEVC_RPS_Ext` (`+0xe120`): `num_short_term_ref_pic_sets = 4` (`nn = [4, 1, 2, 3]`), including **`AbsDeltaPocS0` at `strps[i] + 0x120`** (`1, 2, ...`), plus mandatory encoder-pipe tail enables **`+0x13ef4 = 1`, `+0x13ef8 = 1`, `+0x13f00 = 1`**.
  - **Live Bare-Metal `t8132` 4K (`3840×2160`) Zero-Copy `SCALER0 || AVE` HEVC Performance (`[VERIFIED-HW]`):**
    - Boot clock (`Normal=3`): `25.84 ms` (`38.7 FPS`); Boot clock (`Turbo=5`/`Ultra1=7`): **`14.21 ms` (`70.3 FPS`)**.
    - `PMP` RTKit v12 + `AP PMC VOVD` (`SOC=3, 790 mV`, `Ultra1=7`, `MaxLookAhead=0`): **`9.55 ms` (`min 9.48 ms / max 9.67 ms` = `104.7 FPS` end-to-end 4K H.265/HEVC**, with `4K SCALER0 = 2.61 ms` / `383.7 FPS` completely overlapped; `1.64×` faster than 4K H.264 `63.7 FPS` at the same `VOVD` clock!).

#### 3. `Start_HEVC(6)` Exact Region Map & Field Offsets (`0x1_3f28` B)

Zero-initialize the entire `0x1_3f28`-byte buffer first, then populate:

| `Start_HEVC` Range | Size | Role & Required Fields |
|---|---|---|
| `+0x0000..+0x0067` | `0x68` | Command header: `+0x00 u16 = 6`, `+0x08 u64 = cookie`, `+0x10 u64 = session_handle`, `+0x18 u32 = 1`, `+0x1c u32 = 2`, `+0x20 u32 = 6`, `+0x24 u32 = 0xc8`, `+0x28 u32 = 0x36`, `+0x2c u32 = 0x1e0`, `+0x30/+0x38 = timeout/ts`, `+0x48 u64 = FwClient_dva`, `+0x50 u32 = 0x13_c000`. |
| `+0x0068..+0x0367` | `0x300` | `VideoParams` — **100% shared struct with `Start_AVC`** (reuse the same live-verified `Start_AVC` constants; key fields: **`+0x0078 u32 |= 0x100`**, `+0x0220 u32 = fps`, `+0x0238 u32 = bitrate_bps`, **`+0x02fc u32 = MaxLookAhead` (`0` for zero-latency immediate emit)**, `+0x0310 u32 = fps`). |
| `+0x0368..+0x27c7` | `0x2460` | **100% shared** 11-buffer DVA table, `sSliceMap`, and `+0x2580..+0x27c0` block with `Start_AVC` (populate ALL 2-slot neighbor arrays `SNI[0..1]` `+0x1350/+0x1360`, `SNP[0..1]` `+0x1390/+0x13a0`, `SND[0..1]` `+0x13d0/+0x13e0`, `SNFwData[0..1]` `+0x2540/+0x2550`, and `2×2` `EntropyCoding` slots `+0x1410/+0x1430/+0x1490/+0x14b0` with full `ctu32_h` `ec_data_bytes`; reuse live-verified `Start_AVC` `+0x0370..+0x27c0` constants, with `+0x0368 = W`, `+0x036c = H`, **CRITICAL `t8132` (`hw_rev >= 0x1e`) flags `+0x2584 u8 = 1` and `+0x26ea u8 = 1`**, **`+0x259c u32 = 2`** (matching `VPS+0x51c = 2`, `SPS+0x200 = 2`, `max_dec_pic_buffering_minus1 = 1` so firmware never indexes beyond `Recon[0..1]`), `+0x25d4 = 1`, `+0x25dc = H` since `360`, `1080`, `2160` are exact multiples of `MinCbSizeY = 8`). |
| **`+0x27c8..+0x291b`** | **`0x154`** | **CRITICAL HEVC Parameter-Set Descriptor Table (`4 + 21 × 16` B, populated ONLY for `codec == 2` — NOT zero!):**<br>• **`+0x27c8 u32 = count`** (`3` for 1 VPS + 1 SPS + 1 PPS; max `21`).<br>• **`+0x27cc + i * 16`** (`16`-B entries `{u32 ps_type, u32 ps_id, u32 byte_offset, u32 byte_len}` where `ps_type`: `1 = VPS`, `2 = SPS`, `3 = PPS`; `byte_offset` is the running sum of preceding entries' `byte_len`, max combined `0x800` B):<br>  - Entry 0 (`+0x27cc`): `[1, 0, 0, vps_len]`<br>  - Entry 1 (`+0x27dc`): `[2, 0, vps_len, sps_len]`<br>  - Entry 2 (`+0x27ec`): `[3, 0, vps_len + sps_len, pps_len]`<br>  - Entries `3..20` (`+0x27fc..+0x291b`): `0`. |
| **`+0x291c..+0x58e7`** | **`0x2fcc`** | **`HEVC_VPS` struct** (offsets below relative to `vps = cmd + 0x291c`):<br>• `+0x00 u32 = 0` (`vps_id`), `+0x04 u8 = 1` (`base_layer_internal`), `+0x05 u8 = 1` (`base_layer_available`), `+0x08 u32 = 0` (`max_layers_minus1`), `+0x0c u32 = 0` (`max_sub_layers_minus1`), `+0x10 u8 = 1` (`temporal_id_nesting_flag`).<br>• **`+0x14`: `ProfileTierLevel` (`PTL`, shared layout with SPS):** `ptl+0x00 u32 = 0` (`profile_space`), `ptl+0x04 u32 = TierEnum` (`1 = Main`, `2 = High`), `ptl+0x08 u32 = ProfileEnum` (`1 = Main` 8-bit 4:2:0, `2 = Main 10`, `3 = Main Still`, `4 = Main RExt`, `5 = MV-HEVC`), `ptl+0x0c..+0x2b u8[32]` (`profile_compatibility_flag[1] = 1` for Main), `ptl+0x2c..+0x2f u8[4] = [1, 0, 1, 1]` (`progressive, !interlaced, non_packed, frame_only`), **`ptl+0x3c u32 = LevelEnum`** (`4=L3.0(90)`, `5=L3.1(93)`, `6=L4.0(120)`, `7=L4.1(123, 1080p60)`, `8=L5.0(150, 4K30)`, **`9=L5.1(153, 4K60)`**, **`10=L5.2(156, 4K120)`**, `11=L6.0(180)`, `12=L6.1(183)`, `13=L6.2(186)`).<br>• `+0x518 u8 = 1` (`sub_layer_ordering_info_present`), `+0x51c u32 = 2` (`max_dec_pic_buffering_minus1[0]`), `+0x538 u32 = 0` (`max_num_reorder_pics[0]` for IPPP), `+0x554 u32 = 0` (`max_latency_increase_plus1[0]`), `+0x570/+0x574 u32 = 0, 0`, `+0x978 u8 = 0` (`timing_info_present`).<br>• **`+0x2ec4 u32 = vps_nalu_len_with_startcode_and_epb * 8` (TOTAL BITS including `00 00 00 01` start code and all `0x03` EPBs!)**, **`+0x2ec8 u8[0x100]`**: pre-encoded Annex-B VPS NALU (`00 00 00 01 40 01 ...`), **`+0x2fc8 u32 = vps_epb_byte_count * 8` (EPB COUNT IN BITS — `+8` per inserted `0x03` byte, NOT byte count!)**. |
| **`+0x58e8..+0x95df`** | `2 × 0x1e7c` | **`HEVC_SPS[0..1]`** (populate `[0]` at `sps = cmd + 0x58e8`, leave `[1]` at `+0x7764` zero; `+0x00..+0x07` reserved zero; offsets relative to `sps`; **exact `t8132` HW caps verified against live `t8132` HEVC bitstream!**):<br>• `+0x08 u32 = 0` (`vps_id`), `+0x0c u32 = 0` (`max_sub_layers_minus1`, must be `< 7`), `+0x10 u8 = 1` (`temporal_id_nesting_flag`).<br>• **`+0x14`: `ProfileTierLevel` (`PTL`)** — identical to `VPS + 0x14`.<br>• `+0x1c0 u32 = 0` (`sps_id`), `+0x1c4 u32 = 1` (`chroma_format_idc = 4:2:0`), `+0x1c8 u32 = 0` (`separate_colour_plane_flag`, must be `0`).<br>• **`+0x1cc u32 = align16(W)`** (`pic_width_in_luma_samples`), **`+0x1d0 u32 = align16(H)`** (`pic_height_in_luma_samples`; live `640×360` uses `640×368` with `conf=1, crop_bottom=4`; `3840×2160` is exact 16-aligned with `+0x1dc u8 = 0` `conformance_window_flag = 0`; crop L/R/T/B at `+0x1e0/+0x1e4/+0x1e8/+0x1ec`).<br>• `+0x1f0/+0x1f4 u32 = 0, 0` (`bit_depth_luma/chroma_minus8` for 8-bit), **`+0x1f8 u32 = 7`** (`log2_max_pic_order_cnt_lsb_minus4`, `<= 12`; `7` -> 11-bit POC `0..2047` matching live captures).<br>• `+0x1fc u8 = 1` (`sub_layer_ordering_info_present`), `+0x200 u32 = 2..4` (`max_dec_pic_buffering_minus1[0]`; live captures use `4`), `+0x21c u32 = 0` (`max_num_reorder_pics[0]`), `+0x238 u32 = 0`.<br>• **CRITICAL `t8132` CU/TU Hierarchy (`32×32` CTU — NOT `64×64`!):** `+0x254 u32 = 0` (`log2_min_luma_cb_size_minus3` -> `8×8`), **`+0x258 u32 = 2`** (**`32×32` CTU** — `t8132` VENC hardware uses `32×32` CTUs matching the `ctu32_w` buffer formulas; setting `3` (`64×64`) wedges firmware on Frame #0!), `+0x25c u32 = 0` (`log2_min_tb_minus2` -> `4×4`), `+0x260 u32 = 3` (`log2_diff_max_min_tb` -> `32×32`), **`+0x264 u32 = 1`** (`max_transform_hierarchy_depth_inter`, NOT `2`!), **`+0x268 u32 = 0`** (`max_transform_hierarchy_depth_intra`, NOT `2`!).<br>• **`+0x26c/+0x26d u8 = 1, 0`** (default scaling list; matches live `t8132` HEVC capture; `0, 0` also valid if mirrored in Annex-B SPS).<br>• **CRITICAL `t8132` Tool Flags:** **`+0x1b18 u8 = 0`** (**`amp_enabled_flag = 0`** — `t8132` VENC does NOT support AMP; setting `1` wedges firmware on Frame #0!), **`+0x1b19 u8 = 0`** (or `1` if `sl+0x0161/+0x0162` SAO flags are populated; `0` disables SAO for simplest/fastest bring-up), `+0x1b1a u8 = 0` (`pcm_enabled`).<br>• `+0x1bb4 u8 = 0` (or `1`; `sps_temporal_mvp_enabled`; `0` omits slice TMVP syntax for IPPP), **`+0x1bb5 u8 = 0`** (`strong_intra_smoothing_enabled = 0`, matching live `t8132` captures), `+0x1bb8 u8 = 0` (`vui_parameters_present`).<br>• **`+0x1c74 u32 = sps_nalu_len_with_startcode_and_epb * 8` (TOTAL BITS including `00 00 00 01` start code and all `0x03` EPBs!)**, **`+0x1c78 u8[0x200]`**: pre-encoded Annex-B SPS NALU (`00 00 00 01 42 01 ...`, must match every field above bit-for-bit), **`+0x1e78 u32 = sps_epb_byte_count * 8` (EPB COUNT IN BITS — `+8` per inserted `0x03` byte!)**. |
| **`+0x95e0..+0xe11f`** | `2 × 0x25a0` | **`HEVC_PPS[0..1]`** (populate `[0]` at `pps = cmd + 0x95e0`, leave `[1]` at `+0xbb80` zero; `+0x00..+0x07` reserved zero; offsets relative to `pps`):<br>• `+0x08 u32 = 0` (`pps_id`), `+0x0c u32 = 0` (`sps_id`), `+0x10 u8 = 0` (`dependent_slice_segments`), `+0x11 u8 = 0` (`output_flag_present`), `+0x14 u32 = 0` (`num_extra_slice_header_bits`, must be `0`).<br>• `+0x18 u8 = 0` (`sign_data_hiding`), `+0x19 u8 = 0` (`cabac_init_present`), `+0x1c/+0x20 u32 = 0, 0` (`num_ref_idx_l0/l1_default_active_minus1`).<br>• **`+0x24 i32 = 0`** (`init_qp_minus26`), `+0x28 u8 = 0` (`constrained_intra_pred`), `+0x29 u8 = 0` (`transform_skip`), `+0x2a u8 = 1` (`cu_qp_delta_enabled`), **`+0x2c u32 = 2`** (`diff_cu_qp_delta_depth = 2`, matching `32×32 -> 8×8` CU hierarchy in live `t8132` captures).<br>• `+0x30 i32 = 0` (`cb_qp_offset`), `+0x50 i32 = 0` (`cr_qp_offset`), `+0x70..+0x75 u8`: `slice_chroma_qp_offsets = 0`, `weighted_pred = 0` (or `1` as in live captures), `weighted_bipred = 0`, `transquant_bypass = 0`, `tiles_enabled = 0`, **`entropy_coding_sync = 1`** (WPP; live `t8132` captures set `1`, or `0` if non-WPP single-slice).<br>• **`+0x884 u8 = 0`** (`loop_filter_across_slices = 0`, matching live `t8132` captures), `+0x885 u8 = 1` (`deblocking_filter_control_present`), `+0x886 u8 = 0` (`deblocking_filter_override`), `+0x887 u8 = 0` (`deblocking_filter_disabled`).<br>• **`+0x2198 u32 = pps_nalu_len_with_startcode_and_epb * 8` (TOTAL BITS including `00 00 00 01` start code and all `0x03` EPBs!)**, **`+0x219c u8[0x400]`**: pre-encoded Annex-B PPS NALU (`00 00 00 01 44 01 ...`, matching fields above), **`+0x259c u32 = pps_epb_byte_count * 8` (EPB COUNT IN BITS — `+8` per inserted `0x03` byte!)**. |
| **`+0xe120..+0x13ef7`** | **`0x5dd8`** | **`HEVC_RPS_Ext` struct** (offsets relative to `ext = cmd + 0xe120`; **CRITICAL: both syntax AND precomputed internal variables MUST be populated!**):<br>• **`+0x0000 u32 = 1`** (`num_short_term_ref_pic_sets`, `<= 64`; `1` for simple IPPP).<br>• **`+0x0004` (`strps[0]`, stride `0x164` B — offsets relative to `strps0 = ext + 0x0004`):**<br>  - `+0x0000 u8 = 0` (`inter_ref_pic_set_prediction_flag`)<br>  - **`+0x0030 u32 = 1`** (`num_negative_pics`), `+0x0034 u32 = 0` (`num_positive_pics`)<br>  - **`+0x0038 u16[16] = [0, ...]`** (`delta_poc_s0_minus1[0] = 0` -> `delta_poc = -1`; **NOT `+0x3c`!**)<br>  - **`+0x0058 u8[16] = [1, ...]`** (`used_by_curr_pic_s0_flag[0] = 1`; **NOT `+0x5c`!**)<br>  - **`+0x00b8 u32 = 1`** (`NumNegativePics` — precomputed copy of `+0x30`), `+0x00bc u32 = 0` (`NumPositivePics`)<br>  - **`+0x00c0 u8[16] = [1, ...]`** (`UsedByCurrPicS0[0] = 1` — precomputed copy of `+0x58`)<br>  - **`+0x00e0 i32[16] = [-1, ...]`** (`DeltaPocS0[0] = 0xffff_ffff` = `-(delta_poc_s0_minus1[0] + 1)`)<br>  - **`+0x0160 u32 = 1`** (`NumDeltaPocs = NumNegativePics + NumPositivePics`)<br>• `+0x5a68 u8 = 0` (`long_term_ref_pics_present_flag`), `+0x5a6c u32 = 0` (`num_long_term_ref_pics_sps`, `<= 16`), `+0x5dd4 u32 = 1` (`active_rps_count`). |
| `+0x13ef8..+0x13f27` | `0x30` | Tail: `+0x13ef8 u8 = 0`, `+0x13efc..+0x13f23` (`40` B, optional per-client telemetry/zeroed). |

#### 4. `Process_HEVC(8)` Exact Region Map & Field Offsets (`0xb1bc` B)

Zero-initialize `0xb1c0` bytes first, then populate:

| `Process_HEVC` Range | Size | Role & Required Fields |
|---|---|---|
| `+0x0000..+0x0047` | `0x48` | Header: `+0x00 u16 = 8`, `+0x08 u64 = cookie`, `+0x10 u64 = session_handle`, `+0x18 u32 = 1`, `+0x1c u32 = 2`, `+0x20 u32 = 0x15 + slot_idx`, **`+0x24 u32 = 0`** (NOT `0xc8` — `0xc8` is only set for flush/reconfig!), `+0x28 u32 = 0x36`, **`+0x2c u32 = 0x0020`** (active HW mask verified in live `t8132` DRAM capture), `+0x30 u64 = 0x02c4_0200` (timeout), `+0x38 = ts`. |
| `+0x0048..+0x099b` | `0x954` | **Block 0** — same `0x954`-byte control block as `Process_AVC` (`§9.8`, RC feedback from previous `CodedHeader`). |
| **`+0x09a0..+0x5d8f`** | **`0x53f0`** | **Block 1 (`HEVC_SliceHeader`, live `t8132` KEXT-to-FW layout):**<br>• **Firmware-autonomous header mode (verified in live `t8132` DRAM capture):** `+0x09a8 = 1`, `+0x09b8 = 2`, `+0x0ab8 = 0x0001_0100`, `+0x0b44 = 0x0001_0000`, `+0x0b4c = 5`, `+0x0b50 = 5`, `+0x0cf8 = 3`, `+0x0d70 = 0xffff_ffff`, `+0x0d74 = 0xffff_ffff`, `+0x0d7c = 1`. **Ensure `Start_HEVC` `SPS`/`PPS` tool flags (`SAO`, `WPP`, `TMVP`, `scaling_list`, `weighted_pred`) match the active mode!**<br>• **`+0x0d88..+0x1587` (`sl + 0x03e8`, `256 × u64` = `0x800` B — MANDATORY!):** Output slice-header DVA table initialized by the HEVC slice helper: `u64(cmd + 0x0d88 + i * 8) = slice_hdr_iova + i * 0x400` (`i = 0..255`). Firmware writes each slice's Annex-B HEVC slice header (`00 00 00 01 28/02 01 ...`, length in `pCodedHeader + 0x128 + i * 0x10`) to `slice_hdr_iova + i * 0x400`, while writing raw CABAC slice payload bytes (length in `pCodedHeader + 0x120 + i * 0x10`) to `CodedData`.<br>• **Host-driven slice-header override offsets (relative to `sl = cmd + 0x09a0`):** `+0x0004` (`nal_unit_type`: `20` IDR, `1` P), `+0x000c` (`pps_id`), `+0x0018` (`slice_type`: `2` I, `0` P, `1` B), `+0x0024` (`poc_lsb`), `+0x011b` (`num_ref_idx_active_override_flag`), `+0x011c` (`ref_idx_override[L0,L1]`: `[-1,-1]` IDR, `[0,-1]` 1-ref P), `+0x035c` (`curDpbBufMapLx`: `0` IDR/1-ref P, `4` >=2-ref P), `+0x0364` (`distScaleFactor[4][4]` `u16[16]`: `0` IDR, `0x0100` `[0][0]` for 1-ref IPPP), `+0x03a0` (`five_minus_max_num_merge_cand`), `+0x03a8` (`slice_qp_delta`), `+0x03e0` (`0`), `+0x0be8` (`num_long_term_pics = 0`). |
| **`+0x5d90..+0xaea7`** | **`0x5118`** | **Block 2 — 100% IDENTICAL struct to `Process_AVC` Block 2 (`+0x12c0`), shifted by `+0x4ad0` (verified exact, zero padding shift):**<br>• `+0x60e0 u32 = fps`, `+0x60f0 u32 = bitrate_bps`, **`+0x6150 u32 = eThroughputMode`** (`3=Normal`, **`5=Turbo`** 4K60 tier, **`6=Ultra`**, **`7=Ultra1`**), `+0x74cc u32 = 0xffff_ffff`, plus 4 live `t8132` HEVC control words: **`+0x74d0 = 0x100`**, **`+0x74dc = 1`**, **`+0x74e0 = 1`**, **`+0xad68 = 0xffff_ffff`**.<br>• `+0xa300..+0xa3bc`: NV12 input surface DVA / plane sizes (`Y = W * H`, `UV = W * H / 2`) / strides (`W`, `W`) / dims (`W`, `H`).<br>• `+0xac84..+0xad48`: `slot_idx`, `CodedData` DVA, `CodedHeader` DVA, `CodedData` max bytes, `frame_num`, `frame_type` (`5` in live IDR/P captures, identical to `Process_AVC`), `fps_f64`, `pts`, `timescale`. |
| **`+0xaea8..+0xb013`** | **`0x16c`** | **Block 3 (`slice_rps_vars`, copied from `HEVC_RPS + 0x5ac0`):**<br>• **IDR:** All `0x16c` bytes `0`.<br>• **P-frame (normal SPS short-term RPS `SPS strps[idx]`):** **`+0x0000 u8` (`cmd + 0xaea8`) = `1`** (`short_term_ref_pic_set_sps_flag = 1`), **`+0x0004 u32` (`cmd + 0xaeac`) = `strps_idx`** (`0` for `SPS strps[0]`, `delta_poc = -1`), and **all remaining bytes (`+0x0008..+0x016b`) = `0`** (only populated when `short_term_ref_pic_set_sps_flag == 0` for inline custom per-slice RPS). |
| **`+0xb014..+0xb1bb`** | **`0x1a8`** | **Block 4 (`slice_lt_rps_vars`, copied from `HEVC_RPS + 0x5c2c`):** Holds **long-term** reference slice variables only (`num_long_term_sps @ +0x00`, `num_long_term_pics @ +0x04`, `lt_idx_sps/poc_lsb_lt/used_by_curr_pic_lt/delta_poc_msb` arrays; short-term `PocStCurrBefore` working state stays host-private past `+0x5dd4`). **All `0x1a8` bytes are `0` for BOTH IDR and P-frames** whenever `long_term_ref_pics_present_flag == 0`. |

#### 5. CRITICAL HEVC `pCodedHeader` Slice-Size Extraction & Annex-B Framing

- **Live-Verified `t8132` Firmware-Autonomous `Process_HEVC(8)` Layout (`+0xad08 = 5`, `[VERIFIED-HW]`):** Direct DRAM extraction of live `t8132` `Process_HEVC(8)` command slots (`0xb1bc` B) confirms that in firmware-autonomous slice-header mode (`+0xad08 = 5`, matching `Process_AVC`), Block 1 holds **10 constant control words plus a 256-entry output slice-header DVA table** where firmware writes complete Annex-B HEVC slice headers (`00 00 00 01 28/02 01 ...`), while raw CABAC slice payloads go to `CodedData[slot]` (`+0xac88`):
  - Header: `+0x002c = 0x0020`, `+0x0030 (u64) = 0x02c4_0200`.
  - Block 1 (`+0x09a8..+0x1587`): `+0x09a8 = 1`, `+0x09b8 = 2`, `+0x0ab8 = 0x0001_0100`, `+0x0b44 = 0x0001_0000`, `+0x0b4c = 5`, `+0x0b50 = 5`, `+0x0cf8 = 3`, `+0x0d70 = 0xffff_ffff`, `+0x0d74 = 0xffff_ffff`, `+0x0d7c = 1`, and **`+0x0d88 + i * 8` (`u64`, `i = 0..256`) = `slice_hdr_iova[slot] + i * 0x400`** (`256 × 1 KiB = 256 KiB` per frame slot in `dart-ave` `SID 0`).
  - Block 2 extra control words: `+0x74d0 = 0x0000_0100`, `+0x74dc = 1`, `+0x74e0 = 1`, `+0xad68 = 0xffff_ffff`.
  - Blocks 3 & 4 (`+0xaea8..+0xb1bb`): all zeros in firmware-autonomous mode.
- **HEVC Slice-Size Summation & Output Assembly (`pCodedHeader`):** Read `num_slices = u32(pCodedHeader + 0x118)` (`1..32`). For each slice `i in 0..num_slices`:
  - H.264 (`codec == 1`): `total += u32(pCodedHeader + 0x120 + i * 0x10)` (complete Annex-B slice in `CodedData[slot]`).
  - **HEVC (`codec == 2`):** **`data_len = u32(pCodedHeader + 0x120 + i * 0x10)`** (raw CABAC slice bytes in `CodedData[slot]`) + **`hdr_len = u32(pCodedHeader + 0x128 + i * 0x10)`** (Annex-B slice header bytes in `slice_hdr[slot] + i * 0x400`). Concatenate `slice_hdr[i][0..hdr_len]` followed immediately by `CodedData[data_off..data_off + data_len]` to produce the complete Annex-B HEVC slice NALU, and prepend standard Annex-B **`VPS` (`00 00 00 01 40 01 ...`) + `SPS` (`00 00 00 01 42 01 ...`) + `PPS` (`00 00 00 01 44 01 ...`)** before IDR keyframes for standard decoders (`ffmpeg`, `VideoToolbox`, WebCodecs).

---

### 9.17 Safe Bare-Metal `PMP` RTKit Bring-Up & `VENC-AVE-VMAX` / `MSR-SOC-VMAX` Clock/Voltage Boost (`t8132`)

Verified against owned `t8132` ADT (`/arm-io/pmp`, `/arm-io/pmp/iop-pmp-nub`, `/arm-io/dart-pmp`), `t8132` PMGR/PMP register packing logic, and reference Apple Silicon PMP bring-up hardware invariants.

#### 1. Hardware MMIO Map, Post-iBoot State & Critical Safety Invariant

| Block | Physical Base (`t8132`) | Size | Key Registers / Role |
|---|---|---|---|
| `ASCv6` CPU Control (`/arm-io/pmp reg[0]`) | `0x3_80e0_0000` | `0x4000` | `+0x44` (`CPU_CONTROL`): **`BIT(4) = 0x10` (`CPU_RUN`)** |
| `ASC` Mailbox v4 (`/arm-io/pmp reg[1]`) | `0x3_80e0_8000` | `0x4000` | RTKit v12 mailbox (same `A2I`/`I2A` registers as `§9.1`; AIC IRQs `877..880`) |
| Pre-loaded PMP SRAM (`/arm-io/pmp reg[2]`) | `0x3_8050_0000` | `0xc0000` | `__TEXT` `0x3_8050_0000` (`0x3c000`), `__DATA` `0x3_8053_c000` (`0x68000`); bootargs TLV offset at **`+0x22c`** (`u32`), length at **`+0x230`** (`u32`) |
| `PMS_PTS_PTD` Read Bank | **`0x3_803c_0000`** | `0x10000` | `0x3_803c_0000 + slot * 16` (`16`-B records: `u64 value`, `u64 hw_timestamp`) |
| `PMS_PTS_PTD` Update (Write) Bank (`/arm-io/pmp reg[3]`) | **`0x3_803d_0000`** | `0x10000` | **`0x3_803d_0000 + slot * 8`** (`8`-B writes auto-notify PMP hardware — **NO write to `PMP_EXT_SW_GEN` `0x3_8870_0000` is required**) |
| `PMC_DVFM_IF` (`PMGR reg[48] + 0x80_0000`) | **`0x3_8280_0000`** | `0x10_0000` | Hardware rail voter arbiter (`DCS`=rail 0, `SOC`=rail 1, `DISP`=rail 2; agents: `0=PMP`, `1=CLPC`, `2=GFX`, `3=AP`):<br>• Static voter enable: **`0x3_828a_c000 + rail * 4`** (`+0x00` `DCS`, `+0x04` `SOC`, `+0x08` `DISP`; bits: `BIT(0)=PMP`, `BIT(1)=CLPC`, `BIT(2)=GFX`, `BIT(3)=AP`)<br>• Dynamic/LTR enable: `0x3_828a_c020` (dyn), `0x3_828a_c024` (LTR `en=BIT(1), ka=BIT(0)`), `0x3_8286_0000` (LTR value, default `0xffff_ffff`)<br>• Per-agent voter & ACK: **`0x3_8280_0000 + (agent << 14)`** (`AP` = **`0x3_8280_c000`**, ACK = **`0x3_8280_c004`** poll `BIT(agent) == 0`)<br>• Live hardware rail state: **`0x3_828a_a000 + rail * 4`** (`+0x00` `DCS`, `+0x04` `SOC`, `+0x08` `DISP`) |
| `dart-pmp` (`dart,t8110`, `dart-id = 9`) | `0x3_8030_0000` (`reg[0]` `TRAD`), **`0x3_8079_c000` (`reg[1]` `FPAG` `PS_PROT`)** | `0xc000` / `0x4000` | `SID 0` translating (`42`-bit IOVA `0x100_0000_0000..0x110_0000_0000`), **`SID 12` & `SID 13` = `TCR_BYPASS_DART`** (`bypass-12`/`bypass-13`); **`reg[1]` is shared PMGR `FPAG` (`PS_PROT`, `clock-protection-slice-index = 3`, NOT `FPAD`/DAPF — never write DAPF rules to `0x3_8079_c000`!)**. Apply `dart-tunables-instance-0` (`144` B) onto `reg[0]`; if `DART_T8110_PROTECT` `LOCK == 0`, allocate a fresh `SID 0` L1/L2 tree (ignoring iBoot's `l2-tt-0`); if `LOCK == 1`, reuse the existing locked L1 table at `l2-tt-0`. |
| PMGR Power Gates | `clock-gates = [0x7e, 0x7f]` | — | Enable `ps_pmp` and `ps_pms_sram` before accessing PMP MMIO/SRAM |

- **Post-iBoot Quiescent State:** iBoot pre-loads `t8132pmp` firmware into `0x3_8050_0000` (`pre-loaded = 1`), leaves `0x3_80e0_0044` `BIT(4) == 0` (CPU halted), and `PMP-STATUS` (`0x3_803c_0010`) `BIT(0) == 0`. While PMP is halted, PTD writes are ignored.
- **CRITICAL SAFETY INVARIANT (Prevent PMP Bus-Error Hang & Ignored Votes):** Once started, `t8132` PMP actively polls **`AGX` (`ps_gfx`)** and active SoC subsystem sensors and takes a **fatal bus error** if `ps_gfx` is powered down or `SOC-DEV-PS-REQ` mismatches powered hardware. Furthermore, **PMP ignores `SOC-DEV-DVFS` votes for any device whose `SOC-DEV-PS-REQ` bit is `0`**. **Before asserting `CPU_RUN`**, ensure `ps_pmp`, `ps_pms_sram`, and `ps_gfx` (`AGX`) are powered on, and pre-write the steady-state `SOC-DEV-PS-REQ` mask to `0x3_803d_0c40` using **0-based `soc-device[]` array indices (`0..33`, NOT `id - 1`!)**:
  - Steady-state active mask: `DCS(0) | AMCC(1) | SOC-NI0..5(2..7) | SOC-AON(8) | SOC-REST(9) | EACC0(10) | PACC0(11) | AGX(12) | DISP(15) | DISPEXT1(17) | ATC0..3(24..27) | ANS(28) | PCIE(29)` = **`0x3f02_9fff`** (add `AVE(19) | MSR(21)` = `0x0028_0000` -> **`0x3f2a_9fff`** when `AVE` and `SCALER0` are powered on).

#### 2. Verified `t8132` PTD Dashboard Slots & Exact `soc-device[]` Bit Map

From `/arm-io/pmp/iop-pmp-nub/ptd-range` (`read = 0x3_803c_0000 + slot * 16`, `write = 0x3_803d_0000 + slot * 8`):

| PTD Range (`id`) | `start` (`cnt`) | Read Base | Write Base | Role |
|---|---|---|---|---|
| `PMP-STATUS` (`2`) | `1` (`1`) | **`0x3_803c_0010`** | `0x3_803d_0008` | `BIT(0) == 1` -> `PMP_REPORT_READY` |
| `DVFS-STATE` (`3`) | `8` (`4`) | **`0x3_803c_0080`** | `0x3_803d_0040` | Live DVFS rail state readback (`+0x00 = DCS (0..5)`, `+0x10 = SOC (0..3)`, `+0x20 = DISP (0..5)`) |
| `SOC-DEV-PS-REQ` (`10`) | `392` (`8`) | **`0x3_803c_1880`** | **`0x3_803d_0c40`** | Bitmask of powered SoC devices (**`BIT(array_idx)` `0..33` in `soc-device[]` — NOT `id - 1`!**) |
| `SOC-DEV-PS-ACK` (`11`) | `400` (`8`) | **`0x3_803c_1900`** | `0x3_803d_0c80` | PMP power-state acknowledgement bitmask (`BIT(array_idx)` for `flags & 2` ACKed devices) |
| **`SOC-DEV-DVFS` (`12`)** | `408` (`24`) | **`0x3_803c_1980 + dvfs_slot * 16`** | **`0x3_803d_0cc0 + dvfs_slot * 8`** | Per-device 64-bit DVFS vote register |
| `SOC-DEV-BWR` (`13`) | `432` (`8`) | `0x3_803c_1b00` | `0x3_803d_0d80` | Bandwidth-request slots |
| `DVFS-CEIL` (`15`) | `450` (`1`) | `0x3_803c_1c20` | `0x3_803d_0e10` | Optional thermal/CLPC percentage ceiling (disabled when `0` / `bit 59 == 0`; do **not** write during normal boot — `0` imposes no cap) |

Exact verified `/arm-io/pmp/iop-pmp-nub/soc-device` (`34 × 0x7c`-B entries) bit map (`SOC-DEV-PS-REQ` / `ACK` bit = `array_idx`; `dvfs_slot` increments sequentially for entries with `+0x2c != 0`):

| `array_idx` (`PS-REQ` Bit) | Bit Mask | Device | `id` | ACKed? (`fl & 2`) | `dvfs_slot` | `SOC-DEV-DVFS` Write Addr | `SOC-DEV-DVFS` Read Addr |
|---|---|---|---|---|---|---|---|
| `0`..`9` | `0x0000_03ff` | `DCS(0)`, `AMCC(1)`, `SOC-NI0..5(2..7)`, `SOC-AON(8)`, `SOC-REST(9)` | `1,2,23..28,16,17` | No (`fl=1`) | — | — | — |
| `10` / `11` | `0x0000_0c00` | `EACC0` / `PACC0` | `3` / `4` | **Yes** (`fl=3`) | `0` / `1` | `0x3_803d_0cc0` / `0cc8` | `0x3_803c_1980` / `1990` |
| **`12`** | **`0x0000_1000`** | **`AGX`** | `5` | **Yes** (`fl=3`) | `2` | `0x3_803d_0cd0` | `0x3_803c_19a0` |
| `13` / `14` | `0x0000_6000` | `ANE0` / `ISP` | `6` / `7` | `13` Yes / `14` No | `3` / `4` | `0x3_803d_0cd8` / `0ce0` | `0x3_803c_19b0` / `19c0` |
| `15`..`18` | `0x0007_8000` | `DISP(15)`, `DISPEXT0(16)`, `DISPEXT1(17)`, `SCODEC(18)` | `8,9,18,14` | No (`fl=1`) | `5..8` | `0x3_803d_0ce8..0d00` | `0x3_803c_19d0..1a00` |
| **`19`** | **`0x0008_0000`** | **`AVE`** | **`10`** | No (`fl=1`) | **`9`** | **`0x3_803d_0d08`** | **`0x3_803c_1a10`** |
| **`20`** | **`0x0010_0000`** | **`AVD`** | **`11`** | No (`fl=1`) | **`10`** | **`0x3_803d_0d10`** | **`0x3_803c_1a20`** |
| **`21`** | **`0x0020_0000`** | **`MSR`** (`SCALER0`) | **`12`** | No (`fl=1`) | **`11`** | **`0x3_803d_0d18`** | **`0x3_803c_1a30`** |
| `22` / `23` | `0x00c0_0000` | `JPEG` / `LTR` | `13` / `15` | No (`fl=1`/`0`) | `12` / `13` | `0x3_803d_0d20` / `0d28` | `0x3_803c_1a40` / `1a50` |
| `24`..`27` | `0x0f00_0000` | `ATC0`..`ATC3` | `19..22` | **Yes** (`fl=3`) | `14..17` | `0x3_803d_0d30..0d48` | `0x3_803c_1a60..1a90` |
| `28` / `29` / `30` | `0x7000_0000` | `ANS` / `PCIE` / `GFXC` | `30` / `31` / `32` | No (`fl=1`/`0`/`1`) | `18` / — / — | `0x3_803d_0d50` / — / — | `0x3_803c_1aa0` / — / — |
| `31`..`33` | `0x3_8000_0000` | `SBR`, `SEP`, `SIO` | `33..35` | No (`fl=0`) | — | — | — |

#### 3. Minimal Safe Bare-Metal PMP & PMC Bring-Up Sequence (`t8132`)

1. **Power & Pre-Vote:** Enable `ps_pmp`, `ps_pms_sram`, and `ps_gfx`; initialize `dart-pmp` (`0x3_8030_0000`, `SID 0`); pre-write the steady-state `SOC-DEV-PS-REQ` mask **`0x3f02_9fff`** (or **`0x3f2a_9fff`** if `AVE` and `SCALER0` are already powered on) to `0x3_803d_0c40`.
2. **Patch PMP SRAM Bootargs (`0x3_8050_0000`):** Read `off = u32(sram + 0x22c)` and `sz = u32(sram + 0x230)`. Walk `(key: u32_le, len: u32_le, val[len])` TLV entries within `sram + off .. sram + off + sz` and overwrite:
   - `'BDID'` (`0x4244_4944`) <- `/chosen/board-id` (or `/product/board-id`, `u32`, e.g. `0x2a`)
   - `'DVID'` (`0x4456_4944`) <- `/chosen/dram-vendor-id` (`u32`, e.g. `0x6`)
   - `'DCAP'` (`0x4443_4150`) <- `/arm-io/pmp/iop-pmp-nub/dram-capacity` if present (leave untouched if absent)
   Execute `DC CVAU` / `DSB SY` after patching SRAM.
3. **Start PMP CPU & RTKit v12 Handshake (Exact System-EP Requirements):**
   - Set `0x3_80e0_0044 |= 0x10` (`CPU_RUN`).
   - Send `SET_IOP_PWR_STATE(0x220 = INIT)` (`ep = 0`, `msg = (6 << 52) | 0x220`) to initiate wake, then answer `HELLO(12, 12)` -> `HELLO_REPLY(12, 12)` and `EPMAP` -> `EPMAP_REPLY`.
   - **CRITICAL (`EPMAP = 0x9f`):** Upon `EPMAP_LAST`, send `STARTEP` (`(5 << 52) | (ep << 32) | 2`) for **ALL advertised system endpoints (`ep = 1, 2, 3, 4, 7`)** — **including `EP 7` (`bit 7` of `0x9f`)!** Without starting `EP 7`, `t8132` PMP never sends `IOP_PWR_STATE_ACK`.
   - **CRITICAL (`EP 4` `IOREPORT` & `EP 7` `SYSTEM7`):**
     - `EP 4` (`IOREPORT`): on `type = 1` (`BUFFER_REQUEST` in `bits [59:52]`), allocate zeroed `dart-pmp` `SID 0` buffer (`size = ((msg >> 44) & 0xff) << 12`) and reply `(1 << 52) | ((size >> 12) << 44) | iova`. **On BOTH `type = 0x8` AND `type = 0xc`, echo `msg` back verbatim on `ep = 4` (`send(4, msg)`) — skipping `0xc` hangs PMP before `IOP_PWR_STATE_ACK`!**
     - **`EP 7` (`SYSTEM7`):** on `type = 1` (`BUFFER_REQUEST`), allocate zeroed `dart-pmp` `SID 0` buffer and reply with **`type = 5` (`5u64 << 52`, NOT `1`!)**: `(5 << 52) | ((size >> 12) << 44) | iova`. On **`type = 0x8` AND `type = 0xc`**, echo `msg` back verbatim on `ep = 7` (`send(7, msg)`).
   - Wait for `IOP_PWR_STATE_ACK` (`ep = 0`, `type = 7`, state `0x220` or `0x20`).
   - Send `SET_AP_PWR_STATE(0x20 = ON)` (`ep = 0`, `(0xb << 52) | 0x20`) and wait for `SET_AP_PWR_STATE_ACK(0x20)`.
   - **ONLY AFTER** both `IOP_PWR_STATE_ACK` and `AP_PWR_STATE_ACK` complete, send **`STARTEP(0x20)`** (`(5 << 52) | (0x20 << 32) | 2`).
4. **Service Application Endpoint `ep = 0x20`:** Decode `opc = (msg >> 48) & 0xff`; every reply places **`opc | 1`** in bits `[55:48]`:
   - `0x10` (`GET_IOVA_TABLE`): **On `t8132`, reply plain `0x11u64 << 48` (`0x0011_0000_0000_0000`)** — `t8132` has no `pio-ranges` (PMP accesses MMIO via its bypassed streams + `FPAG`/`PS_PROT` `0x3_8079_c000`, so no 170-entry PIO table is built on `t8132`).
   - `0x12` (`MALLOC`, `size = msg & 0xff_ffff`): allocate zeroed 16 KiB-aligned `dart-pmp` `SID 0` DMA buffer, reply `(0x13 << 48) | iova`.
   - `0x14` (`FREE`, `iova = msg & 0xffff_ffff_ffff`): free DMA buffer, reply `0x15 << 48`.
   - `0x30` (`SET_BUF`, `iova = msg & 0xffff_ffff_ffff`): read `u64 value_buf_iova = read64(iova)`, reply `0x31 << 48`.
   - `0x32` (`REGISTER_IOREG`, `iova = msg & 0xffff_ffff_ffff`): descriptor at `iova` has `{char name[0x30] @ +0x00, u32 size @ +0x40, u32 wire_index @ +0x48}`.
     - On `t8132`, if `name` is `"dcs-monitor"`, `"disp-monitor"`, `"dispext0-monitor"`, or `"dispext1-monitor"` and `size == 4`, write **`1u32`** (LE) into `value_buf_iova`!
     - Else if `size == 0` and ADT property `/arm-io/pmp/iop-pmp-nub/<name>` exists, copy its raw bytes into `value_buf_iova` and set `size = prop_len`.
     - Record `table[wire_index] = size` (keyed strictly by **`wire_index`**, not arrival order!).
     - Reply **`(0x33 << 48) | (size as u64)`** (`bits [47:32] = 0` on `t8132`).
   - `0x34` (`SET_IOREG`, `idx = msg & 0xffff`): reply **`(0x35 << 48) | (table[idx] as u64)`**.
   - `0x36` (`ADVERTISE_DONE`): reply **`(0x37 << 48) | 8`** (fixed return value `8` on `t8132`).
5. **Wait Ready & Enable `PMC_DVFM_IF` (`0x3_8280_0000`) Voters:**
   - Poll `PMP-STATUS` (`0x3_803c_0010`) until **`BIT(0) == 1`** (`READY`).
   - Enable `PMC` static voters on ALL 3 rails (`DCS = 0x3_828a_c000`, `SOC = 0x3_828a_c004`, `DISP = 0x3_828a_c008`): set **`BIT(0) | BIT(1) | BIT(2) | BIT(3)` (`|= 0xf`)** (`PMP`, `CLPC`, `GFX`, `AP` — setting only `BIT(2)` leaves `PMP`/`AP` voters masked if iBoot left them clear!).
   - Enable `PMC` LTR interface: RMW `0x3_828a_c024 = (old & ~3) | 3` (`en=1, ka=1`), then write `0x3_8286_0000 = 0xffff_ffff`.
   - Confirm `AGX` ACK (`0x3_828a_c020 |= BIT(2)`; `SOC-DEV-PS-REQ |= BIT(12)`; poll `SOC-DEV-PS-ACK BIT(12) == 1`; `0x3_828a_c020 &= ~BIT(2)`).

#### 4. Exact `SOC-DEV-DVFS` 64-Bit Vote Word, Rail State Encoding & Direct `AP` PMC Voter

Verified directly from the `t8132` PMGR PTD writer and `PMC` rail tables (`/arm-io/pmgr/events`, `/arm-io/pmgr/voltage-states0`, `/arm-io/pmgr/voltage-states2`):

- **Hardware `SOC` & `DCS` Rail State Numbers (`0x3_803c_0080/90` & `0x3_828a_a000/4`):**
  - `SOC` rail (`voltage-states0`, 4 states): **`0 = SOC_VMIN` (`660 mV`)**, **`1 = SOC_VNOM` (`670 mV`)**, **`2 = SOC_VMAX` (`760 mV`)**, **`3 = SOC_VOVD` (`790 mV`)**.
  - `DCS` rail (`voltage-states2`, 6 states): **`0..5` = `DCS_F1..DCS_F6`** (`595, 650, 695, 760, 810, 870 mV`).
- **`SOC-DEV-DVFS` 64-Bit PTD Word (`0x3_803d_0cc0 + dvfs_slot * 8`):**

```text
word = (1 << 61)                         // bit 61: active/valid vote flag (0x2000_0000_0000_0000)
     | ((dcs_state & 0xf) << 48)         // bits [51:48]: DCS domain floor (0..5; 0 = unvoted, 5 = max DRAM fabric)
     | ((aux3 & 0xf) << 44)              // bits [47:44]: aux domain 3 (0 for AVE/MSR)
     | ((aux2 & 0xf) << 40)              // bits [43:40]: aux domain 2 (0 for AVE/MSR)
     | ((aux1 & 0xf) << 36)              // bits [39:36]: aux domain 1 (0 for AVE/MSR)
     | ((aux0 & 0xf) << 32)              // bits [35:32]: aux domain 0 (0 for AVE/MSR)
     | (perf_level & 0x1f)               // bits [4:0]: device SOC perf-state (0 = Off/VMin, 1 = VNOM, 2 = VMAX, 3 = VOVD)
```

- **Boosting `AVE` (`VENC-AVE-VMAX`) and `SCALER0` (`MSR-SOC-VMAX`) Safely:**
  1. **Assert the TRUE `SOC-DEV-PS-REQ` bits (`BIT(array_idx)`)** in `0x3_803d_0c40`: **`|= (1 << 19) | (1 << 21)` (`0x0028_0000` — `AVE` bit `19`, `MSR` bit `21`!)** — **NOT** `bit 9` / `bit 11`!
  2. Write `AVE` DVFS vote (`0x3_803d_0d08`, `dvfs_slot = 9`) = **`0x2000_0000_0000_0002`** (`VENC-AVE-VMAX`, `SOC = 2`), or **`0x2005_0000_0000_0002`** with `DCS = 5` floor.
  3. Write `MSR` DVFS vote (`0x3_803d_0d18`, `dvfs_slot = 11`) = **`0x2000_0000_0000_0002`** (`MSR-SOC-VMAX`, `SOC = 2`), or **`0x2005_0000_0000_0002`** with `DCS = 5` floor.
  4. **Direct `AP` Hardware PMC Voter (`0x3_8280_c000`, Agent 3 — optional direct floor / `SOC_VOVD` = `3` & `DCS_F6` = `5`):**
     With `BIT(3)` set in `0x3_828a_c000/4/8`, RMW **`0x3_8280_c000`** (`bits [3:0] = DCS 0..5`, `bits [7:4] = SOC 0..3`, `bits [11:8] = DISP 0..5` — e.g. `(2 << 4) | 5 = 0x25` for `SOC_VMAX + DCS_F6`, or `(3 << 4) | 5 = 0x35` for `SOC_VOVD + DCS_F6`), then poll **`0x3_8280_c004`** until **`(val & BIT(3)) == 0`** (`timeout = 192 ms`).
  5. **Verify via Dual Readback (Zero Manual PLL/SPMI Writes):** Read BOTH `PMP` PTD `DVFS-STATE` (`0x3_803c_0080` `DCS`, `0x3_803c_0090` `SOC`, `0x3_803c_00a0` `DISP`) AND live `PMC` hardware state (`0x3_828a_a000` `DCS`, `0x3_828a_a004` `SOC`, `0x3_828a_a008` `DISP`), plus `SOC-DEV-DVFS` readback (`0x3_803c_1a10` `AVE`, `0x3_803c_1a30` `MSR`). PMP/PMC atomically raises `VDD_SOC` via SPMI (`760 mV` `VMAX` / `790 mV` `VOVD`) and steps `VENC0` / `MSR0` clocks safely without any direct `PMGRCLKGEN` writes.
  6. **Teardown / Idle Drop:** Write `0x2000_0000_0000_0000` to `0x3_803d_0d08` / `0x3_803d_0d18`, clear bits `19` and `21` in `0x3_803d_0c40`, and if `AP` voter (`0x3_8280_c000`) was raised, clear `SOC`/`DCS` nibbles back to `0` and poll `0x3_8280_c004 BIT(3) == 0`.

---

## 10. `AVD v4` (`t8132`, H.264 / HEVC / AV1) Live Decode Protocol Spec `[VERIFIED-HW]`

Captured end-to-end on owned `t8132` hardware executing live hardware H.264 (`640x360`), HEVC (`640x360`),
and AV1 (`64x64`) decodes (`UsingHardwareAcceleratedVideoDecoder=1`, 0 errors) under EL2 Stage-2 watchpoints
plus live `dart-dump` of `dart-avd` (`0x3_a102_0000`) `SID 0` and `SID 1` buffers.

### 10.1 Static Boot & Cortex-M3 / `APIODMA 5.0` Bring-Up (Identical Across H.264, HEVC, AV1)

Out of 410 unique MMIO registers written inside `avd.reg[0]` (`0x3_a000_0000`), 406 are codec-independent static
initialization writes; all per-picture decode dispatch passes through Cortex-M3 DMEM + doorbell `+0x10a8054`:

1. **Wrapper release:** `avd+0x1400018 = 1`, `avd+0x140004c = 1`.
2. **`APIODMA 5.0` init (`avd+0x1070000`):** `+0x00 = 0`, `+0x10..+0x20 = [0xfff2, 0xfff2, 0xfff3, 0xfff0, 0xfff0]` (identical to `SCALER0` §8.2!), `+0x24 = (avd_pa + 0x1070000) >> 4` (`0x3a10_7000`), `+0xf0 = 0`.
3. **Cortex-M3 boot (`avd+0x10a8000`):** `+0x08 = 0xe` (hold reset), `+0x98 = 1`, `+0x10 = 0`, `+0x48 = 0`, `+0x50 = 1`, `+0x68 = 1`, `+0x5c = 1`, `+0x74 = 1`, `+0x48 = 0x8` (enable completion IRQ bit 3), **`+0x08 = 1` (release M3 CPU)**.
4. **Init descriptors:** Submit two setup slots at M3 DMEM offsets `0x1096cf8` and `0x1096d58` (`[6, 1, 1]`).

### 10.2 Cortex-M3 DMEM 96-Byte Job Queue (`avd+0x1096cf8 + slot * 0x60`) & Doorbell

| Slot Offset | Width | Role | HEVC (`codec=0`) | H.264 (`codec=1`) | AV1 (`codec=3`) |
|---|---|---|---|---|---|
| `+0x00` | `u32` | Job command & codec (`(codec_id << 10) \| 1`) | `0x0000_0001` | `0x0000_0401` | `0x0000_0c01` |
| `+0x04` | `u32` | Flags & frame index (`0x4000_0000 \| (idx << 16)`) | `0x4000_0000..` | `0x4000_0000..` | `0x4000_0000..` |
| `+0x0c` | `u32` | Monotonic job sequence number | `1, 2, 3` | `1, 2, 3` | `1, 2` |
| `+0x10` | `u32` | Queue / profile mode tag | `0x0001_0003` | `0x0001_0003` | `0x0000_0103` |
| `+0x14` | `u32` | Active flag | `1` | `1` | `1` |
| `+0x1c/+0x24/+0x38/+0x3c/+0x40` | `u32` | M3 DMEM completion/telemetry pointers (stride `0x188c`/slot) | `0x0109712c..` | `0x01097120..` | `0x01097124..` |
| `+0x20/+0x28/+0x2c/+0x44/+0x48` | `u32` | Byte offsets of section headers inside `SID 1` cmd buffer | `0x378, 0x75c, 0xbd4, 0xb40, 0xbbc` | `0x454, 0x638, 0x81c, 0x898, 0x8b0` | `0x60c` (`+0x40`), `0x578` (`+0x44`), `0x5f4` (`+0x48`) |
| `+0x30` (`+0x2c` AV1) | `u32` | Frame budget / command-list metadata word (matches `SID 1 +0x20`) | `0x0003_6a54` | `0x0008_c950` | `0x0000_c60c` |
| `+0x4c..+0x58` | `4xu32` | `SID 1` command buffer span & DVA high tags | `0x40000, 0x10040100, 0, 0x40100` | Same | `0, 0x10040100, 0x10000000, 0x40100` |

**Per-Picture Submission & Ack Sequence:**
1. Wake & ungate: `avd+0x10a8048 = 0x9`, `avd+0x1400014 = 0`.
2. Populate 96-byte slot at `avd + slot_off`, then ring doorbell **`avd+0x10a8054 = slot_off`**.
3. Re-arm completion IRQ mask: `avd+0x10a8048 = 0x8`.
4. On completion IRQ: W1C ack **`avd+0x10a804c = 0x8`**, then re-enable idle gating `avd+0x1400014 = 1`.

### 10.3 `dart-avd` `SID 1` (`0x100_0000_0000`) Picture Command-List Layout (`0xdeadcafe`)

| Field | HEVC (`+0x04 = 0`) | H.264 (`+0x04 = 1`) | AV1 (`+0x04 = 3`) |
|---|---|---|---|
| Checksum / header magic | `+0x00` checksum, `+0x08 = 0x10`, `+0x14 = 0xdeadcafe`, `+0x18 = 0x0001_0101` | Same | Same |
| Aligned dimensions `(h-1)<<16 \| (w-1)` | `+0x3c = 0x016f_027f` (`640x368`) | `+0x3c = 0x016f_027f` (`640x368`) | `+0x2c/+0x3c/+0xe4 = 0x003f_003f` (`64x64`) |
| 14 × 1 MiB DPB / scratch pool DVAs | lo `+0x060..+0x094`, hi `+0x210..+0x244` (`0x100`), sz `0x100000` | lo `+0x060..+0x094`, hi `+0x268..+0x29c` (`0x100`), sz `+0x098..+0x0d0` | lo `+0x1d8..+0x20c`, hi `+0x210..+0x248` (`0x100`), sz `+0x24c..+0x284` |
| Output NV12 Y DVA (`lo, hi`) & stride | `+0x200`, `+0x30c`, stride `+0x208` (`640`) | `+0x258`, `+0x3e8`, stride `+0x260` (`640`) | `+0x360`, `+0x364`, stride `+0x368` (`64`) |
| Output NV12 UV DVA (`lo, hi`) & stride | `+0x204`, `+0x310`, stride `+0x20c` (`640`) | `+0x25c`, `+0x3ec`, stride `+0x264` (`640`) | `+0x36c`, `+0x370`, stride `+0x374` (`64`) |
| Input bitstream slice DVA & byte length | hi `+0xd28` (`0x100`), lo `+0xd2c`, len `+0xd30` (`0x13b`) | hi `+0xc4c` (`0x2d80_0000 \| hi`), lo `+0xc54`, len `+0xc58` (`0x1b`) | Tile/OBU descriptor buffers at `+0x288..+0x354` |

### 10.4 Bare-Metal `AVD v4` Cortex-M3 Firmware Dependency vs Direct `APIODMA 5.0`

1. **Host AP Never Kicks `AVD` `APIODMA 5.0` Directly:**
   - During normal `t8132` operation, the AP configures `avd+0x1070000` (`APIODMA 5.0`) static settings (`+0x00`, `+0x10..+0x20`, `+0x24 = (avd_pa + 0x1070000) >> 4`, `+0xf0`) only; the AP **never** writes `+0x04c/+0x050/+0x054` (command-list DVA / kick) on `avd+0x1070000`.
   - Direct AP accesses to `avd+0x1100000` are restricted to version/caps reads (`+0x1100000/+0x1100004`), hang diagnostics, status polling (`+0x11002ec/+0x11002f0`), and soft reset / IRQ clear (`+0x110014c = 0x14`, `+0x110e308/+0x110e4d0/+0x110e4d4/+0x110e510/+0x110e514 = 0xffff_ffff`).
2. **Hybrid `SID 1` (`0xdeadcafe`) Job Format Requires Cortex-M3 Execution:**
   - The `SID 1` command buffer is **not** a standalone `APIODMA 5.0` packet stream:
     - `+0x000..+0x450`: picture / DPB / output NV12 header parsed by the Cortex-M3 firmware.
     - `+0x454/+0x638/+0x81c/+0x898` (H.264; offsets passed via M3 DMEM slot `+0x20/+0x28/+0x2c/+0x44/+0x48`): embedded `APIODMA 5.0` burst-write sub-packets that the Cortex-M3 kicks through `avd+0x1070000`.
     - `+0x8b0..+0x0c58`: internal AVD video-processor / bitstream coprocessor instruction stream sequenced by the Cortex-M3.
3. **Bare-Metal Bring-Up Implication:**
   - Unlike `AVE` (whose `__TEXT` and `__DATA` segments are pre-loaded into RAM by iBoot and advertised in ADT `segment-ranges`), `AVD v4`'s Cortex-M3 IMEM (`avd+0x1080000..+0x1094000`) is **not** pre-loaded by iBoot — it is volatile SRAM initialized by the host driver on every cold boot.
   - Consequently, `AVD v4` cannot execute `0xdeadcafe` `SID 1` jobs on bare metal without either (a) writing an original clean-room Thumb-2 M3 scheduler in `avd+0x1080000` (or bypassing M3 to drive `avd+0x1070000` + `avd+0x1100000` directly from the AP once the internal `avd+0x1100000` codec state machine is mapped), or (b) prioritizing `SCALER0` + `AVE` (which is iBoot pre-loaded) first for bare-metal video encode.

