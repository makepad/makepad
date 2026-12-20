# Apple Silicon M4 (`apple,t8132`) Neural Engine (`ANE` / `H16G`) Hardware Interface & Provenance Card

- **Target ID / Silicon:** Apple M4 (`apple,t8132`), 16-core Apple Neural Engine (`ANE` / `H16G`, `/arm-io/ane`, `/arm-io/dart-ane` `dart-id = 0x1c`, PMP `ANE0` `dvfs_slot = 3`)
- **Policy:** Clean-room Stage-A factual hardware specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md), [README.md](README.md), and [apple-m4-t8132.md](apple-m4-t8132.md)
- **Permitted Sources:** Owned `t8132` live Apple Device Tree (`ADT`) & EL2 hardware telemetry documented in [apple-m4-el2-gxf-sptm.md](apple-m4-el2-gxf-sptm.md), [apple-m4-ave-avd.md](apple-m4-ave-avd.md), [apple-m4-agx-g16g.md](apple-m4-agx-g16g.md), and [os/docs/hw/apple/mmio-bases.md](../../os/docs/hw/apple/mmio-bases.md); ARMv8/ARMv9 architectural specifications; and strictly unprotectable public hardware/interoperability facts from published academic and community documentation (zero third-party source code, zero copyleft excerpts, zero vendor firmware).
- **Provenance Tags (applied to every hardware claim):**
  - `[VERIFIED-HW]` — Directly verified live on owned `t8132` hardware (e.g., `dart-ane` multi-TRAD / DAPF invariants and PMP dashboard behavior).
  - `[VERIFIED-ADT]` — Observed directly in owned `t8132` ADT dumps or the repository's cross-SoC DT catalog (`os/docs/hw/apple/`).
  - `[COMMUNITY-RE]` — Unprotectable public hardware & interoperability facts (ANE `H13..H16` architecture lineage, Task Descriptor logical sections, `.hwx` container structure, SRAM/1×1-conv microarchitectural rules, and H13/H14 community register findings).
  - `[PROVISIONAL]` — Cross-generation architectural pattern (e.g., H13/H14/A18 behavior projected onto M4 `H16G`) that MUST be confirmed on live `t8132` hardware before production use.
  - `[UNKNOWN]` — Unverified `t8132` `H16G` register offset, bitfield, IRQ, or firmware ABI that MUST NOT be guessed in Stage B; resolve via the live `t8132` probe checklist (§6.1–§6.2) or an explicitly user-approved read-only MIT reference lookup (§6.3).

---

## 1. Zero Vendor Firmware Redistribution Boundary

MakepadOS **never** bundles, embeds, commits, or redistributes any Apple firmware, proprietary compiler binary, compiled `.hwx` artifact, or raw device tree:

- **Strictly On-Device / Owner-Supplied State (Never Bundled or Committed):**
  - `iBoot` / `mBoot`, `1TR` (One True Recovery), `SPTM` / `GL2` firmware, `LocalPolicy` signatures, and live Apple Device Trees (`ADT` — including `/arm-io/ane`, `/arm-io/dart-ane`, `/arm-io/pmgr`, `/arm-io/pmp`).
  - Any pre-loaded ANE coprocessor firmware segments placed into RAM by `iBoot` (`ane-firmware-text` / `ane-firmware-data` / `iop-ane-nub` `segment-ranges`), if present on `t8132`. Bare-metal Stage-1/kernel code preserves firmware carveouts and consumes live ADT segment descriptors in RAM without shipping vendor blobs.
  - Proprietary macOS kernel drivers (`AppleH11ANEInterface`, `AppleH16ANE`), user-space daemons (`aned`), Apple's proprietary MIL-to-HWX compiler (`ANECompiler` / `ANECompilerService` / `Zin`), and any `.hwx` files emitted by Apple's toolchain.
- **Clean-Room Program Generation Boundary:**
  - `libs/ai/ane/` compiles Makepad's in-repo models (starting with Whisper's encoder in `libs/ai/models/speech/src/whisper/`) directly into original hardware Task Descriptors (`TD`s) and 64-byte-aligned weight buffers in RAM from this factual Stage-A specification. No Apple compiler, Core ML framework, or private macOS user-client API is linked or invoked on MakepadOS.
- **Coprocessor Firmware vs Direct Host MMIO Distinction (`H13` vs `H14..H16G`):**
  - **M1 (`H13`, `t8103` / `t600x`):** `[VERIFIED-ADT]` `[COMMUNITY-RE]` Exposes **no ASC mailbox** and no RTKit firmware node (`ane@26bc04000` / `ane@285c04000`). The host AP drives the Task Manager (`TM`), Task Queue (`TQ`), Base Address Registers (`BAR`), and IRQ registers directly over MMIO.
  - **M2 (`H14`, `t8112` / `t602x`):** `[VERIFIED-ADT]` `[COMMUNITY-RE]` Introduces a dedicated **ASCv4 mailbox** (`mailbox@26b408000` `apple,t8112-ane-mailbox`, `apple,asc-mailbox-v4` on `t8112`; `mailbox@285408000` on `t602x`, at `+0x140_8000` above the ANE base) alongside `ane@26a000000` / `ane@284000000` for RTKit-assisted coprocessor lifecycle, power-gating, and queue management.
  - **A18 Pro (`t8140`, H16/H17 era):** `[VERIFIED-ADT]` Explicitly advertises `ane-firmware-text@0` and `ane-firmware-data@0` (`compatible = "apple,asc-mem"`) alongside `ane@400000000` and triple-TRAD `dart-ane` (`0x4_0180_0000`, `0x4_0182_0000`, `0x4_0184_0000`).
  - **M4 (`H16G`, `t8132`):** `[VERIFIED-ADT]` `[PROVISIONAL]` `[UNKNOWN]` Exposes a 32 MiB `/arm-io/ane` aperture (`0x5_0000_0000`, size `0x200_0000`) with the exact same `+0x180_0000` relative offset to its triple-TRAD `dart-ane` (`0x5_0180_0000`, `0x5_0182_0000`, `0x5_0184_0000`) as `t8140` (`0x4_0000_0000` -> `0x4_0180_0000`) and `t6050` (`0x5_0800_0000` -> `0x5_0980_0000`), and registers `ANE0` as a PMP-ACKed SoC device (`fl = 3`, `array_idx = 13`). Whether `t8132` `H16G` runs full RTKit v12 ASCv6 firmware-mediated submission (like `AVE` / `AGX G16G`) or uses ASC/RTKit for boot/power/error handling alongside direct host MMIO `TQ` submission is **`[UNKNOWN]`** until live `t8132` ADT (`iop-ane-nub` / `segment-ranges`) and EL2 Stage-2 MMIO traces confirm it (§6.1). Stage-B MUST preserve any iBoot-preloaded ANE firmware carveouts unconditionally and abstract submission behind a transport trait (§5.1).

---

## 2. Apple Silicon ANE Generations & Qualification Matrix

### 2.1 Cross-Generation Silicon Matrix (`H13` .. `H17/H18`)

Apple numbers M-series ANE hardware architectures by the `H(n + 12)` convention (`M1 -> H13`, `M2 -> H14`, `M3 -> H15`, `M4 -> H16`, `M5 -> H17`) `[COMMUNITY-RE]`:

| SoC Family | Chip ID | ANE Gen | Cores | Advertised Peak / Dense FP16 Reality | ADT / DT Main Base | ASC Mailbox / Firmware | Paired `dart-ane` TRAD Bases | Status / Notes |
|---|---|---|---:|---|---|---|---|---|
| **M1** | `t8103` | `H13` | 16 | 11 TOPS / ~5.5–11 TFLOPS `[COMMUNITY-RE]` | `0x2_6bc0_4000` (`apple,t8103-ane`) `[VERIFIED-ADT]` | **None** (direct host MMIO TQ) `[VERIFIED-ADT]` `[COMMUNITY-RE]` | `0x2_6b80_0000`, `0x2_6b81_0000`, `0x2_6b82_0000` (`t8103-dart`) `[VERIFIED-ADT]` | Best-documented public baseline (`H13` direct MMIO) |
| **M1 Pro/Max** | `t6000/1` | `H13` | 16 | 11 TOPS `[COMMUNITY-RE]` | `0x2_85c0_4000` (`apple,t6000-ane`) `[VERIFIED-ADT]` | **None** (direct host MMIO TQ) `[VERIFIED-ADT]` | `0x2_8580_0000`, `0x2_8581_0000`, `0x2_8582_0000` (`t6000-dart`) `[VERIFIED-ADT]` | Same `H13` register family as `t8103` |
| **M2** | `t8112` | `H14` | 16 | 15.8 TOPS `[COMMUNITY-RE]` | `0x2_6a00_0000` (`apple,t8112-ane`) `[VERIFIED-ADT]` | **`0x2_6b40_8000`** (`apple,t8112-ane-mailbox`, `asc-mailbox-v4`) `[VERIFIED-ADT]` | `0x2_6b80_0000`, `0x2_6b81_0000`, `0x2_6b82_0000` (`t8110-dart`) `[VERIFIED-ADT]` | First generation with dedicated ANE ASC mailbox + `t8110` DART |
| **M2 Pro/Max** | `t6020/1` | `H14` | 16 | 15.8 TOPS `[COMMUNITY-RE]` | `0x2_8400_0000` (`apple,t6021-ane`) `[VERIFIED-ADT]` | **`0x2_8540_8000`** (`apple,t6021-ane-mailbox`, `asc-mailbox-v4`) `[VERIFIED-ADT]` | `0x2_8580_0000`, `0x2_8581_0000`, `0x2_8582_0000` (`t8110-dart`) `[VERIFIED-ADT]` | Matches `t8112` `+0x140_8000` mailbox offset |
| **M3** | `t8122` / `t603x` | `H15` | 16 | 18 TOPS `[COMMUNITY-RE]` | `[UNKNOWN]` | `[PROVISIONAL]` ASC/RTKit mailbox | `[UNKNOWN]` (`t8110-dart`) | Not yet populated in repo DT snapshot |
| **M4 (Target)** | **`t8132`** | **`H16G`** | **16** | **38 TOPS (INT8) / ~19 TFLOPS dense FP16** `[COMMUNITY-RE]` | **`0x5_0000_0000`** (`0x200_0000` = 32 MiB, `/arm-io/ane`) `[VERIFIED-ADT]` | `[PROVISIONAL]` ASC/RTKit inside `0x5_0000_0000`; exact sub-region `[UNKNOWN]` | **`0x5_0180_0000` (`DARTLLT`), `0x5_0182_0000` (`DARTBRD`), `0x5_0184_0000` (`DARTBWR`)** (`t8110-dart`, `dart-id = 0x1c`) `[VERIFIED-ADT]` | Primary MakepadOS bring-up target (`j773g` / `t8132`) |
| **A18 Pro** | `t8140` | `H17P` / H16-era | 16 | 35 TOPS `[COMMUNITY-RE]` | `0x4_0000_0000` (`apple,t8140-ane`) `[VERIFIED-ADT]` | `ane-firmware-text@0`, `ane-firmware-data@0` (`apple,asc-mem`) `[VERIFIED-ADT]` | `0x4_0180_0000`, `0x4_0182_0000`, `0x4_0184_0000` (`t8140-ane-dart`) `[VERIFIED-ADT]` | Confirms `+0x180_0000` DART offset & pre-loaded `asc-mem` pattern |
| **M5-class (`T6050`)** | `t6050` | `H17/H18` | 16 | — | `0x5_0800_0000` (`apple,t6050-ane`) `[VERIFIED-ADT]` | `[PROVISIONAL]` ASC/RTKit | `0x5_0980_0000`, `0x5_0982_0000`, `0x5_0984_0000` (`t6050-dart`) `[VERIFIED-ADT]` | Same `+0x180_0000` triple-DART spacing (distinct from AGX3C Neural Accelerators) |

*(Note on M5+ GPU Neural Accelerators: per [os/docs/hw/apple/open-gaps.md](../../os/docs/hw/apple/open-gaps.md), M5 `G17*` per-core GPU matrix units are part of AGX3C and are completely separate silicon from the dedicated `/arm-io/ane` block documented here.)*

### 2.2 Verified M4 (`t8132`) Hardware Topology & `dart-ane` IOMMU Specification

The following `t8132` facts are `[VERIFIED-ADT]` and `[VERIFIED-HW]` from owned M4 hardware telemetry (cross-referenced with [apple-m4-el2-gxf-sptm.md](apple-m4-el2-gxf-sptm.md) §7.2, §9.6.6, §9.6.9 and [apple-m4-ave-avd.md](apple-m4-ave-avd.md) §9.17):

| Subsystem / Resource | ADT Path / Identifier | Physical Base (PA) | Size / Count | Hardware Semantics & Verification |
|---|---|---:|---:|---|
| **ANE Core Window** | `/arm-io/ane` | `0x5_0000_0000` | `0x200_0000` (32 MiB) | Top-level ANE aperture `[VERIFIED-ADT]`. Sub-`reg[]` split (TM/TQ, ASC mailbox, SRAM, firmware `segment-ranges`) is `[UNKNOWN]` pending live ADT dump (§6.1). *Caution:* `0x5_0165_c000` (`0x4000`) is a shared SoC block mapped by AGX firmware (`HwData` slot 12 `[COMMUNITY-RE]`); never blind-write unprobed pages inside `0x5_0000_0000..+0x200_0000`. |
| **`dart-ane` `TRAD\0`** | `/arm-io/dart-ane` (`dart-id = 0x1c`, `DARTLLT`) | `0x5_0180_0000` | `0xc000` `[PROVISIONAL]` | Gen3 `dart,t8110` primary low-latency/control translation instance (`DARTLLT` — Task Descriptors / command queues / firmware control) `[VERIFIED-ADT]`. |
| **`dart-ane` `TRAD\x01`** | `/arm-io/dart-ane` (`DARTBRD`) | `0x5_0182_0000` | `0xc000` `[PROVISIONAL]` | Gen3 `dart,t8110` bulk-read DMA translation instance (`DARTBRD` — weight banks & input activation tiles) `[VERIFIED-ADT]`. |
| **`dart-ane` `TRAD\x02`** | `/arm-io/dart-ane` (`DARTBWR`) | `0x5_0184_0000` | `0xc000` `[PROVISIONAL]` | Gen3 `dart,t8110` bulk-write DMA translation instance (`DARTBWR` — output activation tiles & telemetry writeback) `[VERIFIED-ADT]`. |
| **`dart-ane` `FPAD\0`** | `/arm-io/dart-ane` (`DAPFLLT`, `reg[3]`) | `0x5_0181_0000` | `0x4000` `[PROVISIONAL]` | Hardware DMA Address Protection Filter (`DAPF`) for `DARTLLT`; ADT `dapf-instance-0` carries **5 × 52-byte records (`260 B`)** `[VERIFIED-ADT]` `[VERIFIED-HW]`. |
| **`dart-ane` `FPAG\0`** | `/arm-io/dart-ane` (`PS_PROT`) | `0x3_8079_c000` | `0x4000` | Shared PMGR clock-protection bank (never blind-shield); **3 clock-protection slices: `37, 36, 35`** (bit `4` = `0x10` at `0x3_8079_c000 + 0x140 + (slice - 1) * 0x40`) `[VERIFIED-ADT]` `[VERIFIED-HW]`. |
| **`dart-ane` Tunables** | `dart-tunables-instance-0/1/2` | — | **50 entries** (`6 + 22 + 22`) | Highest tunable count of all 29 `dart,t8110` nodes on `t8132` (`max_trad = 3`, `max_tunables = 50`) `[VERIFIED-ADT]`. |
| **`dart-ane` IOVA Geometry** | `page-size`, `vm-base`, `vm-size` | `0x100_0000_0000` (`1 TiB`) | `0x300_0000_0000` (`3 TiB`) | `16 KiB` pages (`PAGE_SHIFT = 14`), **3-table / 4-level walk** (`L0[36] -> L1[25] -> L2[14]`, `root_level = 0`, `DART_TCR = 0x9` = `TCR_TRANSLATE \| TCR_THREE_LEVEL`, `V2` leaf PTE with mandatory `0xfffULL << 40` subpage end) `[VERIFIED-ADT]` `[VERIFIED-HW]`. |
| **`dart-ane` Active SIDs** | `sid`, `bypass-10` | — | **`[0, 10, 11, 15]`** (`0, 0xa, 0xb, 0xf`) | `SID 10` is bypass (`bypass-10` -> `DART_TCR = 0x2`) `[VERIFIED-ADT]`. `SIDs 0, 11, 15` translate (`TCR = 0x9`); exact child mapper names & per-SID roles (TD vs weight/tile vs ASC firmware) are `[UNKNOWN]` pending live ADT dump (§6.1). |
| **PMP `ANE0` Power / DVFS** | `/arm-io/pmp/iop-pmp-nub/soc-device[13]` | `PS-REQ`: `0x3_803d_0c40`<br>`DVFS W`: `0x3_803d_0cd8`<br>`DVFS R`: `0x3_803c_19b0` | `array_idx = 13`, `id = 6`, `dvfs_slot = 3` | Bit mask **`0x0000_2000`** (`BIT(13)`); **ACKed by PMP (`fl = 3`)** via `SOC-DEV-PS-ACK` (`0x3_803c_1900` bit `13`) `[VERIFIED-ADT]`. |
| **PMGR `ANE` Domains** | `/arm-io/ane` `clock-gates` / `function-*-reset` | `[UNKNOWN]` (inside `0x3_8070_0000`) | `[UNKNOWN]` | Resolve parent-first PMGR `PS` chain and any `ARST` reset device ID dynamically from live ADT (never hardcode) `[VERIFIED-HW]`. |
| **AIC3 Interrupts** | `/arm-io/ane`, `/arm-io/dart-ane` `interrupts` | AIC3 `0x3_8100_0000` | `[UNKNOWN]` | Exact external IRQ numbers for ANE completion/error, ASC mailbox (if present), and `dart-ane` fault are `[UNKNOWN]` pending live ADT dump (§6.1). |

#### Mandatory `dart-ane` Multi-TRAD Lockstep & `DAPFLLT` Invariants `[VERIFIED-HW]`

1. **Triple-TRAD Lockstep Synchronization:** Because `dart-ane` splits ANE bus traffic across three `dart,t8110` instances (`DARTLLT`, `DARTBRD`, `DARTBWR`), `TTBR[sid]` (`+0x1400 + sid*4`), `TCR[sid]` (`+0x1000 + sid*4`), `ENABLE_STREAMS` (`+0xc00`), and `TLB_CMD` (`+0x80`) MUST be programmed identically across **all three** unlocked `TRAD` instances for every translating SID (`0, 11, 15`) and bypass SID (`10`). (`AppleT8110DART::_recoverFromPowerDown` explicitly asserts `DART_TTBR[inst 0][sid] == DART_TTBR[inst i][sid]` for `i = 1, 2`.)
2. **Non-Coherent Page-Table Walks:** `dart,t8110` hardware walkers bypass AP write-back caches. Allocate DART L0/L1/L2 page tables as Normal-NC or execute `dc cvac` + `dsb sy` over every modified 64-byte cache line **before** writing `DART_TLB_OP` (`+0x80 = (1 << 8) | sid`, polling bit `31 == 0`).
3. **V2 Leaf PTE Subpage End Mask:** Every valid 16 KiB leaf PTE MUST include **`(0xfffULL << 40)`** (`(0xfff << 40) | ((pa >> 4) & 0x0000_003f_ffff_fc00) | 1 | prot_bits`; `os/platforms/apple/drivers/apple_dart` `PteFormat::V2::leaf` already enforces this). Omitting `0xfff << 40` limits DMA to bytes `[0..3]` per page and causes immediate subpage faults.
4. **`DAPFLLT` (`0x5_0181_0000`) Exact 52-Byte Programming Order:** Replay the 5 × 52-byte records from `dapf-instance-0` into `slot = 0x5_0181_0000 + idx * 0x40` in exact order and width (`write32(slot+0x04, r4[@+0x18])`, `write64(slot+0x08, start[@+0x00])`, `write64(slot+0x10, end[@+0x08])`, `write32(slot+0x00, (e[49]<<4)|e[50])`, `write32(slot+0x20, r20[@+0x10])` unconditionally) followed by `dsb sy`, **after** FPAG clock-protection clear + tunables + `TTBR`/`TCR` and **before** `ENABLE_STREAMS` (per [apple-m4-el2-gxf-sptm.md](apple-m4-el2-gxf-sptm.md) §9.6.9).

### 2.3 M4 (`H16G`) Compute, Precision & Memory Hierarchy Characteristics `[COMMUNITY-RE]`

- **Compute Fabric & the 38 TOPS vs 19 TFLOPS Distinction:** `[COMMUNITY-RE]`
  - M4 `H16G` implements a **16-core neural fabric** marketed by Apple at **38 TOPS (INT8)**.
  - Low-level silicon benchmarks show that **INT8 and FP16 execute at nearly identical raw MAC throughput (~19 TFLOPS dense FP16 peak)**: the MAC array executes natively in FP16, while INT8 (W8A16) and newer INT4/LUT weight encodings dequantize on the fly during `KernelDMASrc` fetch. Apple's 38 TOPS headline reflects the industry 2× INT8 / structured-sparsity counting convention; the real runtime win of INT8/palettized weights is **2×–4× lower DRAM weight bandwidth**, not 2× MAC cycles.
- **Data Types:** `[COMMUNITY-RE]`
  - **FP16** (`IEEE 754 binary16`): native activation and weight compute format across all `H13..H16G` generations.
  - **INT8 (W8A16)** and **INT4 / LUT palettized weights** (`H15`/`H16G`): bandwidth-saving weight formats dequantized into FP16 MAC pipes.
  - **FP32 / BF16:** Not native in the ANE MAC core; host/compiler must cast FP32 tensors (e.g., Whisper mel inputs, LayerNorm accumulators if split, or final logits) to/from FP16 at the boundary.
- **On-Chip SRAM Hierarchy (`32 MiB` Ceiling on M4 `H16G`):** `[COMMUNITY-RE]` `[PROVISIONAL]`
  - M4 `H16G` provides an aggregate **~32 MiB on-chip SRAM working-set budget** (`[COMMUNITY-RE]`; per-tile / per-core L2 staging ceilings such as 1–2 MiB `MemCacheSize`/`L2Size` thresholds on earlier H13 configs also govern single-operand tiling).
  - Keeping active weights and chained intermediate activation tensors strictly **under 32 MiB** sustains near-peak compute; spilling intermediate tensors to unified LPDDR5X DRAM incurs a steep bandwidth cliff.
- **Native Tensor Layout & 64-Byte Alignment:** `[COMMUNITY-RE]`
  - Preferred logical layout is **4D channels-first (`NCHW`, specifically `[1, C, 1, S]` for 1D audio / transformer sequence tensors)** (with internal 5D `NCDHW` DMA tile addressing).
  - Row / innermost spatial strides MUST be aligned to **64-byte boundaries** (`32 × FP16` elements) for full DMA burst efficiency without alignment faults or copy-padding overhead.

---

## 3. MMIO Register Map & Submission Protocol (TQ / TD / Event / IRQ)

### 3.1 Clean-Room Power-Up, Reset & DART Bring-Up Sequence (`t8132`)

Every bare-metal ANE bring-up on `t8132` follows the same ordering invariants proven on `AVE`, `AVD`, and `SCALER0` (`os/platforms/apple/core/src/apple_pmgr.rs` + `apple_dart`):

1. **PMGR Power-Domain Chain (`[VERIFIED-HW]` mechanism; exact `t8132` ANE chain `[UNKNOWN]`):**
   - Resolve `/arm-io/ane` `clock-gates` parent-first via `AdtView::resolve_pmgr_chain_all` and power on each physical `PS` register (`PS_TARGET = 0xf`, clear `AUTO_PM_EN` bit `28`, poll `PS_ACTUAL == 0xf`).
   - If `/arm-io/ane` exposes a `function-*-reset` (`ARST`) property, pulse `PMGR_PS_RESET` (bit `31`) via `pulse_arst_reset` only while DMA streams are disabled.
2. **Clear `dart-ane` FPAG Clock-Protection Slices (`[VERIFIED-ADT]` `[VERIFIED-HW]`):**
   - Clear bit `4` (`0x10`) in shared PMGR `FPAG` (`0x3_8079_c000`) for all three ANE slices **`37, 36, 35`** via `set_fpag_clock_protect(..., false)` (checking for `0xdead_beef` / `0xffff_ffff` sentinel readback).
3. **Initialize `dart-ane` Triple-TRAD + Tunables + `DAPFLLT` (`[VERIFIED-ADT]` `[VERIFIED-HW]`):**
   - Replay all 50 `dart-tunables-instance-{0,1,2}` writes (`6` -> `0x5_0180_0000`, `22` -> `0x5_0182_0000`, `22` -> `0x5_0184_0000`).
   - Allocate 3-table (4-level, `va_bits = 42`, `TCR = 0x9`) 16 KiB translation trees for active translating SIDs (`0, 11, 15`), set `SID 10` bypass (`TCR = 0x2`), write identical `TTBR`/`TCR` across all three TRADs, and flush TLBs (`TLB_CMD = 0` flush-all) across all three TRADs.
   - Program all 5 × 52-byte `dapf-instance-0` entries into `DAPFLLT` (`0x5_0181_0000`), execute `dsb sy`, W1C-clear fault registers (`+0x100`), and set `ENABLE_STREAMS` (`+0xc00`) for `[0, 10, 11, 15]`.
4. **PMP `ANE0` Power-State & DVFS Vote (`[VERIFIED-ADT]` `[PROVISIONAL]`):**
   - When PMP is active (`PMP-STATUS 0x3_803c_0010 bit 0 == 1`), assert **`SOC-DEV-PS-REQ` bit `13` (`0x0000_2000`)** at `0x3_803d_0c40` and poll **`SOC-DEV-PS-ACK` (`0x3_803c_1900`) bit `13 == 1`** (required because `ANE0` has `fl = 3` ACKed).
   - Optionally raise `ANE0` performance state via `SOC-DEV-DVFS` write register **`0x3_803d_0cd8`** (`dvfs_slot = 3`, active bit `61 = 1`, `perf_level` in `[4:0]`, optional `DCS` floor in `[51:48]`) and confirm readback at **`0x3_803c_19b0`**. *(Exact legal `ANE0` `perf_level` count and OPP MHz/mV table on `t8132` are `[UNKNOWN]` — read dynamically from `/arm-io/ane` or `/arm-io/pmgr` ADT!)*

### 3.2 Functional MMIO Blocks & H13 -> H16G Protocol Delta Matrix

Because Apple restructured ANE host control between `H13` (M1 direct MMIO) and `H14..H16G` (M2–M4 ASC/RTKit introduction), Stage-A explicitly separates **verified cross-generation block roles** from **unverified `t8132` `H16G` offsets**:

| Functional Block / Mechanism | `H13` (M1 `t8103`) Baseline | `H14` (M2 `t8112`) Delta | `H15` (M3) / `H16G` (M4 `t8132`) Status | Evidence Tag |
|---|---|---|---|---|
| **Primary MMIO Base** | `0x2_6bc0_4000` (`ane@26bc04000`) | `0x2_6a00_0000` (`ane@26a000000`) | **`0x5_0000_0000`** (`0x200_0000`, `/arm-io/ane`) | `[VERIFIED-ADT]` |
| **Fabric / `SET` Power & Clock Gate** | `SET0` / PMGR power partition control registers | Power-gate (`pwgate`) + ASC-coordinated power state | `[UNKNOWN]` exact sub-offset inside `0x5_0000_0000` (check for unified `+0x104/+0x108` fabric pair seen on `AVE`/`AVD`/`SCALER0`) | `[COMMUNITY-RE]` `[UNKNOWN]` |
| **ASC / RTKit Mailbox Coprocessor** | **Absent** (host AP owns all MMIO) | **Present:** `0x2_6b40_8000` (`apple,asc-mailbox-v4`, `+0x140_8000`) | `[PROVISIONAL]` Likely `ASCv6` + RTKit v12 (mirroring `t8140` `apple,asc-mem` + `t8132` `AVE`/`AGX`); exact mailbox base, `CPU_CONTROL` (`+0x44`), `A2I`/`I2A` (`+0x110/+0x114/+0x800/+0x830`), and app endpoints (`0x20..`) are `[UNKNOWN]` | `[VERIFIED-ADT]` `[PROVISIONAL]` `[UNKNOWN]` |
| **Task Manager (`TM`) & `TQ_EN`** | `TM` sub-block; **`TM_TQ_EN` at `+0xc`** relative to `TM` base (e.g., `TQ_EN \|= 0x3000` in recovery/init sequences) | Present (exact `TM` base shifted; firmware-coordinated) | `[UNKNOWN]` whether host AP touches `TM_TQ_EN` directly on `H16G` or whether ASC firmware owns `TM`/`TQ` exclusively | `[COMMUNITY-RE]` `[UNKNOWN]` |
| **Task Queue (`TQ`) Ring / Push / Status** | `TQ` ring registers (`TQ_STATUS`, `TQ_NID1`, enqueue/push doorbell) submit hardware Task Descriptors (`TD`) | Firmware-mediated or hybrid `TQ` dispatch | `[UNKNOWN]` exact `TQ` ring descriptor stride, push doorbell offset, and `TQ` count on `H16G` (probe via EL2 `watch-preset`) | `[COMMUNITY-RE]` `[UNKNOWN]` |
| **`BAR` / `KRN` / `DMA` Base Registers** | Per-queue / per-procedure `BAR[]` IOVA table slots binding TD chains, weight blobs, and input/output surfaces | Preserved conceptually (exact slot count & programming owner may move into firmware procedure call) | `[PROVISIONAL]` BAR-indexed indirect surface addressing; exact `H16G` `BAR[]` MMIO offset vs in-RAM procedure struct is `[UNKNOWN]` | `[COMMUNITY-RE]` `[PROVISIONAL]` `[UNKNOWN]` |
| **Completion / Error Event & IRQ** | `TM_IRQ_*` completion & error status / mask / W1C ack registers routed to AIC | ASC mailbox completion events and/or `TM_IRQ` | `[UNKNOWN]` exact AIC3 IRQ numbers, W1C status offsets, and firmware completion ring format on `t8132` | `[COMMUNITY-RE]` `[UNKNOWN]` |
| **DART IOMMU (`dart-ane`)** | 3 × `t8020` DARTs (`0x2_6b80/1/2_0000`) | 3 × `t8110` DARTs (`0x2_6b80/1/2_0000`) | **3 × `t8110` TRADs** (`0x5_0180/2/4_0000`), **`DAPFLLT`** (`0x5_0181_0000`), **`FPAG`** (`0x3_8079_c000` slices `37,36,35`), 3-table 16 KiB `3 TiB` space | `[VERIFIED-ADT]` `[VERIFIED-HW]` |

### 3.3 Dual-Path Submission Contract (`Path A` vs `Path B`) `[PROVISIONAL]`

Until live `t8132` EL2 traces determine whether `AppleH16ANE` submits compiled programs through an RTKit ASCv6 ring (`Path A`) or direct host MMIO `TQ` writes (`Path B`), `apple_ane` MUST keep the transport abstract behind one clean state machine:

1. **Prepare (Common to Path A & Path B):**
   - Map immutable packed FP16/INT8 weights (`IoProt::RO`), TD chain buffer (`IoProt::RO`), input activations (`IoProt::RO`), and output activations (`IoProt::RW`) at 16 KiB-aligned DVAs in `dart-ane` (`vm-base = 0x100_0000_0000`) across all 3 `TRAD`s, followed by `TLB_CMD` flush.
   - Clean CPU D-cache (`dc cvac` + `dsb sy`) over the TD chain, weight buffer (once at load), and input activation buffer.
2. **Submit:**
   - **Path A (ASCv6 / RTKit v12 Firmware-Mediated, analogous to `apple_ave` / `apple_agx`):** `[PROVISIONAL]` Boot pre-loaded `__TEXT`/`__DATA` `segment-ranges` via `apple_rtkit` (`HELLO`, `EPMAP`, `STARTEP` all system EPs including `EP 7` if advertised, `IOP_PWR_STATE`, `AP_PWR_STATE`), allocate firmware shared heap/ring, write the procedure/TD-chain submission packet containing `BAR[]` DVAs + TD-head DVA + TD count, clean D-cache, and ring the ASC mailbox application-endpoint doorbell.
   - **Path B (Direct Host MMIO `TQ` Ring, `H13`-style):** `[PROVISIONAL]` Write `BAR[]` IOVA bindings, enqueue `(td_head_dva, td_count, q_flags)` into the active `TQ` ring slot, issue `dsb sy`, and ring the `TQ` push/doorbell register.
3. **Complete, Invalidate & Fault Quarantine:**
   - Wait asynchronously on AIC3 IRQ (or bounded `CNTVCT_EL0` poll in selftest/bring-up; never stall the UI thread!).
   - W1C-ack completion IRQ / consume firmware RX ring entry.
   - Invalidate CPU D-cache (`dc ivac` + `dsb sy`) over output activation buffers before CPU consumers read them.
   - On timeout or error IRQ: sample `DART_ERROR` (`+0x100`), `ERROR_ADDR_LO/HI` (`+0x170/+0x174`) across **all three** `dart-ane` TRADs (`DARTLLT`, `DARTBRD`, `DARTBWR`), log `(trad_idx, sid, fault_kind, dva)`, disable/reset the queue, and **quarantine DMA pages** (never free buffers while in-flight DMA is unconfirmed idle).

---

## 4. Task Descriptor (TD) & `.hwx` Program Format + Microarchitectural Rules

### 4.1 `.hwx` Compiled Program Container `[COMMUNITY-RE]`

Apple's compiler (`ANECompiler` / `Zin`) packages compiled ANE programs into **`.hwx`** files (modified Mach-O containers using custom magic variants such as `0xBEEFFACE` alongside standard Mach-O segment/section headers `[COMMUNITY-RE]`):

- **Container Structure:** `[COMMUNITY-RE]`
  - **Mach-O-like Header & Load Commands:** Identifies target ANE architecture (`H13`..`H16G`), compiler ABI/TD version, procedure entry points, and memory-region sizes.
  - **`__TEXT` / Kernel Descriptor Sections (e.g., `__KERN_0`):** Stores the contiguous linked list / array of hardware **Task Descriptors (`TD`s)** and per-layer descriptor metadata.
  - **`__DATA` / Weight Sections:** Stores 64-byte-aligned packed FP16 / INT8 / palettized weight blobs referenced by `BAR` index + byte offset from `KernelDMASrc`.
  - **Procedure / Live-Surface Binding Manifest:** Maps logical input/output tensor indices to hardware `BAR` slots, surface byte offsets, 64-byte row/plane strides, and intermediate scratch/SRAM requirements.
- **Bare-Metal MakepadOS Simplification:** On bare-metal MakepadOS, `apple_ane` executes raw **in-memory TD chains + packed weight buffers** directly from `dart-ane` DMA slabs without needing `.hwx` code-signing or macOS `aned`. `libs/ai/ane` may optionally serialize/parse clean-room `.hwx` containers for offline inspection and host diffing.

### 4.2 Task Descriptor (`TD`) Logical Architecture & Versioned Register Groups

Across Apple Silicon generations, Apple's compiler targets **14+ versioned Task Descriptor register-group layouts** (for example, `version-10` on M1/`H13`, whose first kernel-DMA/common register group starts at base `0x5500` with 34 registers `[COMMUNITY-RE]`, and compact ~384-byte `0x180` descriptor profiles on early H11/H13 targets `[COMMUNITY-RE]`). Each TD configures one autonomous hardware tile/layer execution unit and chains to the next TD without host CPU intervention:

| Logical TD Section | Hardware Unit Configured | Key Parameters Encoded | `H16G` Exact Offsets / Bitfields |
|---|---|---|---|
| **1. `Header` & Chaining** | Task Manager (`TM`) / Sequencer | `TID` (task ID), `NID` (node/next ID), `DTID` (dependency task ID), log/event trigger bits, next-TD pointer/stride & chain-terminate flag (`[COMMUNITY-RE]`). Allows mid-flight task-queue preemption boundaries. | `[UNKNOWN]` (confirm total `H16G` TD byte size — e.g., `0x180` vs `0x200+` — and word offsets via §6) |
| **2. `Common`** | Shared Op & Tensor Geometry | Operation class (conv, elementwise, pool, reduce, copy), 4D/5D tensor shape (`N, C, H, W, D`), input/output precision (`FP16`, `INT8`), spatial padding, stride, broadcast rules (`[COMMUNITY-RE]`). | `[UNKNOWN]` |
| **3. `KernelDMASrc`** | 16×-Wide Weight DMA Engine (`DARTBRD`) | Weight `BAR` slot index, byte offset, tile byte length, packed weight layout, bias/scale vector offset, INT8 / INT4-LUT dequantization scale/zero-point config (`[COMMUNITY-RE]`). | `[UNKNOWN]` |
| **4. `TileDMASrc`** | Input Activation DMA Engine (`DARTBRD`) | Input `BAR` slot index (or on-chip L2 SRAM bypass), base offset, **64-byte-aligned** row/plane/channel strides, input tile crop/halo, channels-first `NCHW`/`NCDHW` fetch geometry (`[COMMUNITY-RE]`). | `[UNKNOWN]` |
| **5. `L2` / SRAM Staging** | On-Chip L2 / Scratchpad SRAM | On-chip SRAM base offsets for input, intermediate, and output tiles; residency/pinning flags keeping chained layer outputs in SRAM without DRAM spill (`[COMMUNITY-RE]`). | `[UNKNOWN]` |
| **6. `NE` (Neural Core)** | 16-Core MAC Array + Fused Post-Op | Convolution kernel `(Kh, Kw)`, dilation, group count, MAC accumulation mode, fused bias addition, fused post-MAC activation (ReLU, SiLU, GELU approximation, clamp, affine scale) (`[COMMUNITY-RE]`). | `[UNKNOWN]` |
| **7. `PE` / Planar Engine** | Non-MAC Elementwise & Reduction Unit | Residual `Add`, elementwise `Mul`/`Sub`, channel/spatial reductions (mean, variance, max, sum-exp), reciprocal / `rsqrt` primitives for LayerNorm and Softmax (`[COMMUNITY-RE]`). | `[UNKNOWN]` |
| **8. `TileDMADst`** | Output Activation DMA Engine (`DARTBWR`) | Destination `BAR` slot index (or suppress DRAM writeback when consumed purely from L2 SRAM by the next chained TD), base offset, **64-byte-aligned** output strides (`[COMMUNITY-RE]`). | `[UNKNOWN]` |

*(Clean-Room Invariant: Stage-B `libs/ai/ane/src/td.rs` MUST model these 8 logical sections as typed Rust structs first and keep `H16G` hardware bit-packing gated behind verified register tables populated only after §6 live probes or an explicitly user-approved MIT reference lookup — NEVER fabricate `H16G` bit offsets.)*

### 4.3 Crucial ANE Microarchitectural & Graph-Lowering Rules `[COMMUNITY-RE]`

Benchmarking and compiler studies (`ml-ane-transformers`, `arXiv:2606.22283`, `mil-hwx-compiler`) establish six hard rules that dominate ANE throughput:

1. **`1×1` Convolution Beats `matmul` by Up to ~3×:**
   - The ANE MAC fabric is physically architected around 4D spatial convolutions. Expressing linear projections (`Y = X W^T + b`, `[S, C_in] × [C_out, C_in]^T`) as a raw 2D `matmul` hits a slow fallback datapath up to **3× slower** than the mathematically identical **`1×1` 2D convolution** (`Conv2d(C_in -> C_out, k = 1×1)`) over a 4D tensor shaped **`[1, C_in, 1, S]`** with weight `[C_out, C_in, 1, 1]`.
   - **Rule for `libs/ai/ane`:** Lower *every* static-weight linear layer (Q/K/V/Out projections, FFN up/down projections, Cross-KV projections) to `Conv1x1`!
2. **Channels-First `[1, C, 1, S]` Layout & 64-Byte Stride Alignment:**
   - Keep sequence tensors in `[N=1, C, H=1, W=S]` (channels-first, sequence along innermost `W`) throughout the entire encoder stack so every channel plane's row stride (`align_up(S * 2, 64)` bytes in FP16) aligns to 64 bytes (`32` FP16 elements).
   - Never insert intermediate `[S, C] <-> [C, S]` transposes between layers; transpose only once (or never, since Whisper's mel input `[n_mels, 2*n_ctx]` is *already* channels-first!).
3. **Hard SRAM Working-Set Budget (`<= 32 MiB` on M4 `H16G`):**
   - Keep simultaneously live weights + input/output activation tiles inside the **32 MiB on-chip SRAM** ceiling (and respect single-tile `L2` staging limits).
   - For wide layers whose weights + activations exceed 32 MiB (e.g., Whisper `large-v3-turbo` FFN `1280 -> 5120 -> 1280` at `S = 1500`: `mlp_0` weight = `13.1 MiB`, hidden activation `[1, 5120, 1, 1500]` FP16 = `15.36 MiB`, `mlp_1` weight = `13.1 MiB` -> `41.6 MiB` if monolithic!), **tile along `S`** (e.g., 2–4 tiles of `S_tile = 384..512`, reducing hidden activation to `3.9–5.2 MiB`) or **split `C_hidden` into 4 × `1280` parallel `1×1` conv slices** so every fused step fits comfortably inside SRAM.
4. **Deep Graph Chaining (16–64+ TDs per Submission):**
   - Dispatching one isolated op per submission wastes up to **~70%** of ANE utilization in host/firmware queue latency and DRAM round-trips.
   - Chain entire Transformer blocks (or groups of blocks fitting the TD ring depth) into one linked TD sequence with `L2` SRAM handoff between adjacent ops.
5. **Weight-Stationary Projections + Head-Split Attention (`ml-ane-transformers` Pattern):**
   - Keep `1×1` conv projections weight-stationary over the sequence dimension `S`.
   - Split Multi-Head Self-Attention into per-head subgraphs (`h = 0..n_head-1`, each with `d = 64`): each head computes `Q_h K_h^T * scale` -> `Softmax` -> `× V_h` over a compact `[1, S, 1, S]` score tile (for `S = 1500` FP16: `4.5 MiB` per head, or `1.1 MiB` at `S = 750`), avoiding giant monolithic `[n_head, S, S]` (`90 MiB`!) DRAM spills and eliminating layout-breaking reshapes.
6. **Static-Shape Compilation & Heterogeneous Execution Partitioning:**
   - ANE TDs hardcode tensor dimensions and strides at compile time. Recompiling per-request shapes is slow; compile a small fixed set of static sequence buckets once at model load.

| Workload Profile | Optimal M4 (`t8132`) Engine | Rationale |
|---|---|---|
| **Whisper Audio Encoder** (`Conv1d` stem + 32 encoder blocks, static `S ∈ {384, 768, 1500}`) & **Cross-KV precompute** | **ANE (`H16G`)** | Static shape, high arithmetic intensity (`~19 TFLOPS` FP16), zero GPU contention -> **AGX `G16G` stays 100% free for 120 Hz MakepadOS WM / Fab / Sandbox rendering!** |
| **Whisper Autoregressive Decoder** (`seq_len = 1`, 4 layers in `large-v3-turbo`, dynamic KV cache, greedy/beam sampling, DTW word alignment, mel STFT) | **CPU (`Donan` NEON / AMX / SME)** | Tiny latency-bound `M = 1` matvecs + dynamic KV length; avoids ANE static-shape recompilation and dispatch latency while keeping GPU free. |
| **Dynamic-shape vision / diffusion / large batch LLM prefill** (when UI is idle or paced) | **AGX GPU (`G16G`)** | Programmable compute shaders (`AGX3B`), native dynamic shapes, unified memory bandwidth; gated by `GpuPacing` when sharing with UI. |

---

## 5. MakepadOS `libs/ai` & Whisper Integration Contract (Stage-B Architecture)

Grounded directly in Makepad's existing codebase (`os/platforms/apple/drivers/apple_dart/`, `os/platforms/apple/core/src/apple_adt/media.rs`, `os/platforms/apple/core/src/apple_pmgr.rs`, `os/platforms/apple/drivers/apple_rtkit/`, `libs/ai/metal/src/backend_kind.rs`, `libs/ai/models/speech/src/whisper/accel.rs`, `libs/ai/models/speech/src/whisper/cpu/encoder.rs`, `libs/ai/models/speech/src/whisper/cpu/model.rs`, and `libs/ai/hub/src/whisper_backend.rs`), Stage B splits cleanly into three decoupled crates/modules:

```mermaid
flowchart TD
    Hub["libs/ai/hub/src/whisper_backend.rs (WhisperBackend / SttStream)"]
    Accel["libs/ai/models/speech/src/whisper/accel.rs (try_encode / try_cross_kv)"]
    Wane["libs/ai/models/speech/src/whisper/ane/ (Whisper ANE Encoder + Bucket Cache)"]
    LibAne["libs/ai/ane/ (Static Graph IR, 1x1-Conv Lowerer, SRAM Planner, TD Encoder, Mock/HW Runtime)"]
    Kern["os/kernel (board-apple: ANE syscall/queue service, non-blocking completion)"]
    Drv["os/platforms/apple/drivers/apple_ane/ (no_std, forbid unsafe: PMGR + PMP + Triple-TRAD DART + Transport)"]
    Core["os/platforms/apple/core & drivers: apple_adt, apple_pmgr, apple_pmp, apple_dart, apple_rtkit"]
    Hw["M4 t8132 Silicon: /arm-io/ane (0x5_0000_0000) + dart-ane (0x5_0180/2/4_0000)"]

    Hub --> Accel
    Accel --> Wane
    Wane --> LibAne
    LibAne --> Kern
    Kern --> Drv
    Drv --> Core
    Core --> Hw
```

### 5.1 Bare-Metal Kernel Driver: `os/platforms/apple/drivers/apple_ane/`

- **Crate & Hygiene Contract:**
  - Package name: `makepad-os-driver-apple-ane`, library name `apple_ane`, `license = "MIT OR Apache-2.0"`, `#![cfg_attr(not(test), no_std)]`, `#![forbid(unsafe_code)]`, **zero external crates** (depends strictly on `makepad-os-apple-core` and `makepad-os-core`, matching `apple_ave`, `apple_avd`, and `apple_scaler`).
  - Wired into `os/kernel/Cargo.toml` under feature `board-apple` (optional dependency).
- **Required `makepad-os-apple-core` ADT Extension (`os/platforms/apple/core/src/apple_adt/`):**
  - Add `AdtAne` (mirroring `AdtAve`/`AdtAvd` in `media.rs`) capturing `regs`, optional `asc_mailbox`, optional `fw_segments: [AdtFwSegment; MAX_MEDIA_FW_SEGS]`, `irqs`, `pmgr_chain`, `reset_ps_reg`, PMP `ANE0` metadata (`array_idx = 13`, `dvfs_slot = 3`), and `dart: Option<AdtAneDart>`.
  - Note: existing `AdtMediaDart` already supports `MAX_MEDIA_DART_TRADS = 3`, but only stores `tunables_inst0`/`tunables_inst1` and omits `FPAD` (`DAPF`). Extend `AdtMediaDart` (or add `AdtAneDart`) with `tunables_inst2` (supporting all 50 `dart-ane` tunables: `6 + 22 + 22`), `fpad_reg: Option<Region>`, and `dapf_entries: [AdtDapfEntry; 8]` (for `DAPFLLT`'s 5 × 52-byte records).
- **Driver Submodules (`os/platforms/apple/drivers/apple_ane/src/`):**
  - `regs.rs`: PMGR chain bring-up (`power_on_chain`), `ARST` reset (if advertised), shared `FPAG` clock-protection slice clear (`37, 36, 35`), and PMP `ANE0` `SOC-DEV-PS-REQ` bit `13` / `SOC-DEV-DVFS` slot `3` helper.
  - `dart.rs`: `AneDartGroup` coordinating `apple_dart` / `apple_core::apple_dart` in lockstep across all 3 `TRAD`s (`DARTLLT`, `DARTBRD`, `DARTBWR`), `DAPFLLT` 52-byte record emission, 16 KiB `IovaAllocator` over `[0x100_0000_0000, 0x400_0000_0000)`, and unified fault sampling across all 3 `TRAD`s.
  - `transport.rs`: `AneTransport` trait abstracting **Path A** (`apple_rtkit` `ASCv6` firmware mailbox) vs **Path B** (direct MMIO `TQ` ring) plus a host `MockAneTransport` so all driver unit tests execute in `< 1 s` without hardware.
  - `queue.rs`: Bounded lock-free/non-blocking job submission ring (`AneJob { td_head_dva, td_count, bar_dvas, fence_id }`), timeout + fault quarantine, and clean quiesce/teardown for warm `KernelKexec` (draining in-flight jobs, disabling `dart-ane` streams, flushing TLBs, verifying zero DART faults before releasing buffers).

### 5.2 Clean-Room Compiler & Runtime: `libs/ai/ane/` (`makepad-ai-ane`)

- **Backend Registration (`libs/ai/metal/src/backend_kind.rs`):**
  - Add `BackendKind::Ane` alongside `Metal`, `Vulkan`, `Cuda`, and expose `AneCapabilities { gen, cores, sram_bytes, fp16, w8a16, static_shapes_only }`.
- **Submodules (`libs/ai/ane/src/`):**
  - `ir.rs`: Typed static-shape 4D `[1, C, 1, S]` computation graph IR (`Conv1x1`, `Conv1d`, `Add`, `Mul`, `Gelu`, `LayerNorm`, `SplitHeadAttention`, `Concat`, `Slice`).
  - `lower.rs`: Canonical ANE optimization passes:
    - Rewrites all static linear layers to `Conv1x1` in `[1, C, 1, S]`.
    - Decomposes Multi-Head Attention into head-split chains (`h = 0..n_head-1`).
    - Tiles wide FFN / attention subgraphs along `S` or `C_hidden` so live SRAM working set stays strictly `<= sram_bytes` (`32 MiB` on `H16G`).
    - Eliminates redundant transposes and packs `GGML` `F16` / `Q8_0` weights once into 64-byte-aligned `[C_out, C_in, 1, 1]` FP16 (or W8A16) DMA blobs.
  - `td.rs`: Target-parameterized Task Descriptor encoder (`AneTarget::{H13, H14, H15, H16G}`). Emits the 8 logical TD sections (§4.2) and validates every alignment/stride/BAR/SRAM constraint. **Hard safety gate:** until `H16G` word offsets are promoted from `[UNKNOWN]` to `[VERIFIED-HW]`, `encode_td(AneTarget::H16G, ...)` returns `Err(AneError::TargetSpecIncomplete)` rather than emitting guessed bits!
  - `runtime.rs`: `AneRuntime` trait with:
    1. `MockAneRuntime`: Pure-Rust FP16 reference executor over the lowered `ir.rs` / `td.rs` graph (runs in CI on any host to verify Whisper ANE numerical parity against CPU/Metal).
    2. `DeviceAneRuntime`: Submits compiled `AneProgram`s (`Arc`-owned immutable weight + TD slabs + reusable ping-pong activation slabs) to `apple_ane` on MakepadOS. Zero UI-thread blocking; large weight `Arc`s dropped off realtime audio/UI threads.

### 5.3 Whisper ANE Encoder Backend: `libs/ai/models/speech/src/whisper/ane/`

#### Target Model Dimensions (`WhisperHparams` in `cpu/model.rs`)

| Whisper Model | `n_mels` | `n_audio_ctx` (`S`) | `n_audio_state` (`C`) | `n_audio_head` (`d=64`) | `n_audio_layer` | `ffn_dim` (`4C`) | `n_text_layer` | Encoder Weights (FP16) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `tiny` | 80 | 1500 | 384 | 6 | 4 | 1536 | 4 | ~16 MiB |
| `base` | 80 | 1500 | 512 | 8 | 6 | 2048 | 6 | ~41 MiB |
| `small` | 80 | 1500 | 768 | 12 | 12 | 3072 | 12 | ~176 MiB |
| `medium` | 80 | 1500 | 1024 | 16 | 24 | 4096 | 24 | ~614 MiB |
| **`large-v3-turbo` (Primary)** | **128** | **1500** | **1280** | **20** | **32** | **5120** | **4** | **~1.27 GiB (~39.6 MiB/layer)** |

#### End-to-End `whisper-large-v3-turbo` Encoder Mapping onto ANE (`H16G`)

1. **Zero-Transpose Conv Stem:**
   - Input mel spectrogram `[128, 2 * n_ctx]` (`cpu/encoder.rs:144`) is already channels-first `[1, 128, 1, 2*S]`! Cast `f32 -> f16` with 64-byte row stride (`align_up(2*S*2, 64)`).
   - `Conv1d(128 -> 1280, k=3, s=1, pad=1) + GELU` -> `Conv1d(1280 -> 1280, k=3, s=2, pad=1) + GELU` -> `+ e_pe_transposed[1, 1280, 1, S]`.
   - Eliminates `Tensor::transpose_2d` (`cpu/encoder.rs:175`) completely!
2. **32 × Encoder Transformer Blocks (`EncoderLayer` in `cpu/model.rs:72-88`):**
   - **Pre-Attention LayerNorm (`attn_ln_0_w`, `attn_ln_0_b`, `EPS = 1e-5`):** Channel-axis mean/variance reduction + `rsqrt` + affine scale/bias in `[1, 1280, 1, S]` (with FP16 variance-overflow guard via pre-scaling by `1 / sqrt(C)` or chunked reduction).
   - **Q/K/V Projections:** Three `Conv1x1(1280 -> 1280)` (`3.28 MiB` FP16 weight each; `attn_q_b` / `attn_v_b` fused, `attn_k` bias-free).
   - **Head-Split Self-Attention (`20` heads × `d = 64`):** Split `Q, K, V` into 20 × `[1, 64, 1, S]`; per head compute `scores = Q_h^T K_h * 0.125` (`[1, S, 1, S]`, `4.5 MiB` at `S = 1500`) -> `Softmax` -> `O_h = V_h × scores^T`, concatenate 20 heads back to `[1, 1280, 1, S]`.
   - **Attention Output Projection + Residual:** `Conv1x1(1280 -> 1280)` (`attn_ln_1_w`, `attn_ln_1_b`, `3.28 MiB`) + residual `Add`.
   - **Pre-MLP LayerNorm (`mlp_ln_w`, `mlp_ln_b`) + SRAM-Tiled FFN:**
     - `mlp_0`: `Conv1x1(1280 -> 5120)` (`13.1 MiB` weight) + `GELU` -> `mlp_1`: `Conv1x1(5120 -> 1280)` (`13.1 MiB` weight) + residual `Add`.
     - **SRAM Tiling Constraint:** Monolithic `[1, 5120, 1, 1500]` FP16 hidden activation (`15.36 MiB`) plus both weight matrices (`26.2 MiB`) exceeds M4's `32 MiB` SRAM ceiling. Lowerer splits the FFN into either **4 × `1280` hidden-channel partial sums** (`3.28 MiB` up-weight + `3.84 MiB` hidden slice + `3.28 MiB` down-weight = **`10.4 MiB` working set**, accumulated cleanly via residual `Add`) or **4 sequence tiles of `S_tile = 384`**, keeping every FFN TD chain strictly inside SRAM!
3. **Final LayerNorm + Optional Cross-KV Precompute:**
   - Apply `e_ln_w`/`e_ln_b` (`ln_post`) in `[1, 1280, 1, S]`, then optionally run the 4 decoder layers' static `cross_attn_k_w` / `cross_attn_v_w` (`Conv1x1(1280 -> 1280)`) directly on ANE before converting `[1, 1280, 1, S]` -> `[S, 1280]` `f32` once for the CPU decoder (`cpu/decoder.rs`).
4. **Static-Shape Buckets & Exact `accel.rs` / `whisper_backend.rs` Seam:**
   - Compile static buckets **`S ∈ {384, 768, 1500}`** (corresponding to `7.68 s`, `15.36 s`, and full `30 s` windows, aligned to `64` frames = `128 B` stride) so `set_audio_ctx()` (`mod.rs:136`) and live `SttStream` partials (`whisper_backend.rs:196`) pick the smallest covering bucket with zero runtime recompilation.
   - Generalize `accel.rs::try_encode()` and `accel.rs::try_cross_kv()` (removing the Linux/Android-only `#[cfg]` gate in `accel.rs:278-288` and `cpu/encoder.rs:135,376`) so `accel.rs` offers full-encoder work to `whisper::ane::try_encode()` first when ANE is available (and `MAKEPAD_WHISPER_BACKEND` is `"ane"` or default on Apple Silicon MakepadOS), falling back cleanly to `metal_backend` / `cpu` on any unsupported shape or missing device.
   - Extend `should_preserve_raw_weight_type()` in `cpu/model.rs:11-13` to include `ane_selected()` so `WhisperModel` preserves raw GGML `F16`/`Q8_0` weights for one-time ANE packing, and `release_mapped_weights()` continues to drop mmap pages after upload.
   - **Zero GPU Contention Win:** Because the ANE encoder never touches `AGX G16G`, `GpuPacing` (`mod.rs:41-71`) is unnecessary when running on ANE, and `WhisperBackend::stt_stream()` can skip `gpu_qos::PreemptGate` against the 120 Hz MakepadOS WM / Fab / Sandbox renderer when `accel::backend_name() == "ane"`.
   - **Abort Responsiveness:** Check `aborted()` (`cpu/encoder.rs:134`) between chained encoder block submissions (e.g., 4–8 blocks per submission batch on `large-v3-turbo`), matching the low-latency cancellation contract in `whisper_backend.rs:381-387`.

---

## 6. Live M4 (`t8132`) Hardware Probe Checklist & Verification Matrix

### 6.1 Safe Read-Only ADT Dump & EL2 Stage-2 Capture Procedure (On Owned M4 `t8132`)

Run these non-mutating probes on the owned `t8132` test Mac once online (reusing `apple-img hv` from [apple-m4-ave-avd.md](apple-m4-ave-avd.md) §6):

1. **Step 1 — Read-Only ADT Property Extraction (Zero MMIO Writes):**
   - Dump complete property trees for:
     - `/arm-io/ane` and **all child nodes** (specifically checking for `iop-ane-nub`, `ane-asc`, `compatible`, `reg`, `reg-names`, `interrupts`, `clock-gates`, `function-*-reset`, `pre-loaded`, `segment-names`, `segment-ranges`, `ane-type` / `hardware-version`, and any `perf-states` / `voltage-states` tables).
     - `/arm-io/dart-ane` and **all child mapper nodes** (recording `reg`, `reg-names`, `instance`, `interrupts`, `sid-count`, `sid`, child `mapper-*` `reg` SIDs, `bypass-*`, `remap`, `clock-protection-slice-index`, `dapf-instance-0`, and `dart-tunables-instance-0/1/2`).
     - `/arm-io/pmgr` power-state (`ps-regs` + `devices`) entries matching every `clock-gates` ID referenced by `/arm-io/ane` and `/arm-io/dart-ane`.
2. **Step 2 — Safe Read-Only MMIO Identification Probe (Only on ADT-Verified `ane` Sub-Windows):**
   - After enabling the ADT-resolved PMGR chain and clearing `FPAG` slices `37, 36, 35`, read-probe only the exact `reg[]` bases declared by `/arm-io/ane` (never touching shared `0x3_8079_c000` or `0x5_0165_c000`):
     - If an `ASC` sub-window exists: read `+0x40` (`IDLE_CTRL`), `+0x44` (`CPU_CONTROL`), `+0x48` (`CPU_STATUS`), `+0x110`/`+0x114` (`A2I`/`I2A` control) to verify cold post-iBoot state.
     - Read initial ID/version words at `+0x0000` of each `ane` `reg[]` aperture.
3. **Step 3 — Zero-Reboot EL2 Stage-2 MMIO + SPTM DART Capture (`apple_hv` Stage 2):**
   - Arm watchpoints on `/arm-io/ane` non-PMGR apertures (explicitly excluding `0x3_8079_c000` and `0x5_0165_c000`) plus zero-trap SPTM `table=3` snoop on `dart-ane` (`dart-id = 0x1c`):
     ```sh
     apple-img hv <dev> watch-preset <adt_file> ane w,trace,doorbell --dump-len 256
     apple-img hv <dev> trace-follow ane_trace.log --interval-ms 50
     ```
   - Execute two minimal controlled guest workloads:
     - **Workload A (Single-Op Identity):** One FP16 `1×1 conv` (`[1, 64, 1, 64]` -> `[1, 64, 1, 64]`, known diagonal weights `0x3c00` = `1.0` and distinct input sentinel pattern `0x3c01, 0x3c02, ...`) to isolate exact `DARTLLT` (TD bytes), `DARTBRD` (weights + input), `DARTBWR` (output), and doorbell/mailbox submission sequence.
     - **Workload B (Chained 2-Op + Varying Dimensions):** A 2-op `1×1 conv -> ReLU -> 1×1 conv` and a dimension-sweep (`C ∈ {64, 128}`, `S ∈ {64, 128}`, `k ∈ {1, 3}`) to diff exact `H16G` TD word positions for `TID`/`NextPtr`, `C_in`/`C_out`/`W`/`H`, strides, `BAR` indices, L2 SRAM flags, and activation opcodes!
   - Dump active DMA buffers on doorbell trap:
     ```sh
     apple-img hv <dev> dart-translate 0x501800000 <sid> <iova>
     apple-img hv <dev> dart-dump 0x501800000 <sid> <iova> <len> td_capture.bin
     ```

### 6.2 Verification Matrix (Promoting `[PROVISIONAL]` / `[UNKNOWN]` -> `[VERIFIED-HW]`)

| # | Verification Item | Current Tag | Live `t8132` Probe / Test Criterion | Required Before |
|---:|---|---|---|---|
| 1 | `/arm-io/ane` sub-`reg[]` bases, sizes, `compatible`, and `iop-ane-nub` / `segment-ranges` presence | `[UNKNOWN]` | ADT dump (§6.1 Step 1) confirms exact MMIO sub-windows & whether iBoot pre-loads ANE ASC firmware | `apple_ane` init |
| 2 | Exact `ANE` PMGR `PS` chain, `ARST` reset ID, and `ANE0` OPP / DVFS `perf_level` table | `[UNKNOWN]` | ADT `/arm-io/ane` `clock-gates` + `/arm-io/pmgr` resolution; `PMP` `0x3_803d_0cd8` vote readback at `0x3_803c_19b0` | `apple_ane` power-up |
| 3 | AIC3 external IRQ numbers for `/arm-io/ane` and `/arm-io/dart-ane` | `[UNKNOWN]` | ADT `interrupts` dump + live IRQ delivery observation on completion & synthetic DART fault test | `apple_ane` IRQ path |
| 4 | `dart-ane` SID `[0, 10, 11, 15]` functional roles (mapper names, `DARTLLT`/`DARTBRD`/`DARTBWR` traffic split) | `[PROVISIONAL]` | ADT child `mapper-*` dump + EL2 SPTM `table=3` `dart-id=0x1c` trace during Workload A | `AneDartGroup` mapping |
| 5 | `H16G` submission mechanism (`Path A` ASC/RTKit mailbox vs `Path B` direct MMIO `TQ`) & exact doorbell / completion offsets | `[UNKNOWN]` | EL2 `watch-preset ane` trace on Workload A captures exact boot handshake, submission write, and completion ack | `AneTransport` impl |
| 6 | `H16G` Task Descriptor (`TD`) exact byte size, `Header`/chaining, `Common`, `KernelDMASrc`, `TileDMASrc`, `L2`, `NE`, `PE`, `TileDMADst` bitfields | `[UNKNOWN]` | EL2 `dart-dump` diff across Workload A + B (and/or user-approved MIT reference cross-check §6.3) | `libs/ai/ane/src/td.rs` `H16G` backend |
| 7 | `BAR[]` surface binding table layout & cache-coherency behavior (`DARTBRD`/`DARTBWR` vs CPU WB) | `[PROVISIONAL]` | Bare-metal `1×1 conv` golden test with and without `dc cvac`/`dc ivac` | `DeviceAneRuntime` |
| 8 | Whisper `large-v3-turbo` ANE encoder parity & zero-GPU-contention proof | `[UNKNOWN]` | Bit/ULP parity (`max_abs_err` within FP16 tolerance) vs CPU/Metal on reference 30 s audio; native release timing with 0 AGX submissions during encode | Shipping Whisper ANE |

### 6.3 Candidate MIT-Licensed Stage-A Reference Lookup List (User Approval Required)

Per Makepad's strict clean-room and zero-unapproved-download policy, **no external repository was cloned or downloaded** to produce this card. If the user explicitly approves a read-only Stage-A factual reference lookup to accelerate filling remaining `[UNKNOWN]` `H16G` Task Descriptor bitfields and `.hwx` container headers alongside live `t8132` hardware probes, **ONLY strictly MIT-licensed files** may be consulted (and **NEVER** any copyleft Linux kernel DRM driver code, such as `omarchy-ane/ane/`!):

| Public Reference (License) | Exact Permitted Read-Only Files / Sections | Strictly Excluded Files (DO NOT READ) | Factual Unknowns Filled (Stage A Only) |
|---|---|---|---|
| **`joshuaswarren/mil-hwx-compiler`** (`MIT` — verify per-file header before reading) | • `plugins/H16G/Encoding/*EncoderData.inc`<br>• `plugins/H16G/` target header/descriptor field definitions<br>• `src/writer/` (`HWXObjectWriter` container section/header layout)<br>• `README.md`, `DISCLAIMER.md` | Any third-party binary fixtures, `.hwx` dumps from Apple's compiler, or any file lacking a permissive MIT/Apache-2.0 license | `H16G` TD byte size, register-group base offsets, `Common`/`KernelDMASrc`/`TileDMASrc`/`L2`/`NE`/`PE`/`TileDMADst` bitfield positions, `.hwx` section layout |
| **`joshuaswarren/omarchy-ane`** (`libane/` userspace ONLY — **verify MIT license header per file before reading!**) | • `libane/` userspace `.hwx` parser & `BAR`/surface binding metadata definitions ONLY | **STRICTLY EXCLUDED:** `ane/` (Linux kernel DRM driver modules — copyleft) and any Linux kernel headers | Userspace `.hwx` section parsing, `BAR` slot indexing conventions, surface stride alignment rules |
| **`arXiv:2606.22283`** (*Apple Neural Engine: Architecture, Programming, and Performance*, S. H. Bryngelson — public academic paper) | Architectural chapters on `H13..H16` target tables, `version-10`..`H16` TD register-group organization, SRAM/L2 roofline thresholds, and weight compression | N/A (academic publication; cite factual parameters only) | Cross-generation TD revision matrix, `H16G` SRAM/tiling limits, `INT8`/`INT4` LUT weight formats |
| **`apple/ml-ane-transformers`** (`MIT` paper/README) | Architectural README & paper notes on `1×1 conv` linear lowering, `[1, C, 1, S]` layout, and split-head attention | Copy-pasting Python code (Stage B writes original Rust in `libs/ai/ane/`) | Whisper encoder attention & LayerNorm ANE lowering constraints |

---

## 7. Evidence & Verification Summary

| Domain | Verified Today (`[VERIFIED-ADT]` / `[VERIFIED-HW]`) | Public Interop Baseline (`[COMMUNITY-RE]` / `[PROVISIONAL]`) | Open `t8132` `H16G` Unknowns (`[UNKNOWN]`) |
|---|---|---|---|
| **Silicon & Memory Map** | `/arm-io/ane` `0x5_0000_0000` (`0x200_0000`), `/arm-io/dart-ane` (`0x1c`, triple-TRAD `0x5_0180/2/4_0000`, `DAPFLLT` `0x5_0181_0000` 5×52 B, `FPAG` `0x3_8079_c000` slices `37,36,35`, 50 tunables, `3 TiB` 3-table 16 KiB space, SIDs `[0, 10, 11, 15]`, `bypass-10`), `PMP ANE0` (`array_idx=13`, `fl=3`, `dvfs_slot=3`, `0x3_803d_0cd8`), `H13`/`H14`/`t8140`/`t6050` cross-SoC DT map | `H(n+12)` lineage, 16-core `H16G` ~19 TFLOPS FP16 / 38 TOPS INT8, ~32 MiB SRAM ceiling, 64 B alignment, `[1, C, 1, S]` layout | `/arm-io/ane` sub-`reg[]` split, `iop-ane-nub` / `segment-ranges`, PMGR `PS` chain & `ARST` ID, `ANE0` OPP table, AIC3 IRQs, per-SID `0/11/15` roles |
| **Control & Submission Protocol** | Triple-TRAD lockstep `TTBR`/`TCR`/`TLB_CMD` invariant, non-coherent DART table walks, V2 `0xfff << 40` leaf subpage mask, `DAPFLLT` 52 B write order | `H13` direct MMIO (`TM_TQ_EN +0xc`, `TQ`, `BAR`, `SET`, `TM_IRQ`) vs `H14+` ASC/RTKit mailbox transition; Path A vs Path B transport abstraction | `H16G` ASC/RTKit vs direct `TQ` ownership, exact mailbox/doorbell/IRQ register offsets, firmware endpoint opcodes (if Path A) |
| **TD / `.hwx` & Whisper Compiler** | Existing Makepad Whisper encoder/model/accel/hub interfaces (`cpu/encoder.rs`, `cpu/model.rs`, `accel.rs`, `whisper_backend.rs`) & `apple_dart`/`apple_pmgr`/`apple_rtkit` crate APIs | `.hwx` `0xBEEFFACE` container, 8 logical TD sections (`Header`, `Common`, `KernelDMASrc`, `TileDMASrc`, `L2`, `NE`, `PE`, `TileDMADst`), `1×1 conv` > `matmul`, head-split attention, FFN SRAM tiling | Exact `H16G` TD byte size, word offsets, and bitfield encodings (gated until §6.1–§6.3 verification) |
