# Apple M4 (`t8132`) Direct-AP Bare-Metal `AVD v4` Hardware Video Decode Specification

> **Provenance & Clean-Room Status:** Strictly factual Stage-A hardware interface specification per
> `docs/legal/PROVENANCE-AND-CLEAN-ROOM.md`. All register addresses, bitfield positions, DMA/SRAM
> partition constants, buffer sizing formulas, and H.264/HEVC/AV1 command-FIFO word layouts below
> are derived from owned `t8132` hardware telemetry (`[VERIFIED-HW]`), live `t8132` ADT properties
> (`[DT-VERIFIED]`), and unprotectable silicon interoperability facts. Contains **zero** third-party
> source code, **zero** copied comments, **zero** firmware blobs, and **zero** private machine data.
> Complements [`docs/hw-specs/apple-m4-ave-avd.md`](apple-m4-ave-avd.md) (§3, §7.5, §10).

---

## 1. Executive Architecture Conclusion: 100% Direct-AP Decode `[VERIFIED-HW]`

On Apple M4 (`t8132`, `/arm-io/avd`, `avd-version = 4`, unified MMIO base `AVD_BASE = 0x3_a000_0000`,
size `0x140_4000`), bare-metal hardware video decode **does NOT require Cortex-M3 firmware, does NOT
require `APIODMA 5.0` (`+0x107_0000`), and does NOT require `dart-avd` `SID 1` or `SID 2`**:

1. **All `VDEC` Hardware Registers Are Directly AP-Accessible:**
   - The internal Cortex-M3 maps the video decode hardware registers at `0x4110_xxxx` (`VDEC`),
     `0x4140_xxxx` (wrapper/clock-gate), and `0x4107_xxxx` (`APIODMA`), which are 1:1 aliases of
     AP physical offsets `AVD_BASE + 0x110_xxxx` (`0x3_a110_xxxx`), `AVD_BASE + 0x140_xxxx`
     (`0x3_a140_xxxx`), and `AVD_BASE + 0x107_xxxx` (`0x3_a107_xxxx`).
   - The M3 private register range `0x5001_xxxx` is strictly the M3's local mailbox, interrupt
     router, boot-ready handshake, and timestamp counter (`AVD_BASE + 0x10a_8000` from the AP). It
     does not gate `VDEC` clocks or resets.
2. **Role of `APIODMA 5.0` and Cortex-M3 Under Stock OS:**
   - Under stock OS operation, `APIODMA 5.0` (`+0x107_0000`) **never** writes a single `VDEC`
     register; every `SID 1` (`0xdeadcafe`) burst sub-packet targets only M3 DMEM
     (`+0x109_4000..+0x10a_7fff`).
   - The Cortex-M3 performs only two functions on `VDEC`:
     1. A one-time post-reset `VDEC` enable pass (setting `bit 30` alongside `bit 31` on the 21
        `CONFIG_MODE` registers and all internal DMA client config registers, plus `AVD_BASE + 0x140_0000 = 3`).
     2. Per-picture translation of the `SID 1` job struct into a flat sequence of 32-bit instruction
        words pushed directly into `CMDBUF_DATA[ch]` (`AVD_BASE + 0x110_000c + ch * 4`), plus
        programming one VP-to-back-end instruction FIFO slot (`+0x110_01d0..+0x110_02c0`) and
        acknowledging `INT_STATUS[ch]` (`+0x110_0194 + ch * 4`) bit `2` (`0x4`).
3. **Direct-AP Bare-Metal Operating Mode:**
   - Hold the Cortex-M3 permanently in reset (`W32 AVD_BASE + 0x10a_8008 = 0xe`).
   - Configure **only `dart-avd` `SID 0`** (`mapper-avd`, `0x3_a102_0000`) for all working buffers,
     compressed DPB recon slots, bitstream inputs, and pitch-linear NV12 output surfaces.
   - Perform the combined static fabric + `VDEC` init once from the AP (§3).
   - Submit pictures directly by writing 32-bit command words into `CMDBUF_DATA[ch]` (`ch = 4` for
     H.264 `AVP0`, `ch = 0` for HEVC `HVP0`, `ch = 9` for AV1 `OVP0`) and polling `INT_STATUS[ch]`
     bit `2` (`0x4`) for completion (§4–§6). Zero Thumb-2 M3 shim is needed.

---

## 2. Power, Clocks, Reset, `PMP`, and `dart-avd` Bring-Up (`t8132`) `[DT-VERIFIED]` `[VERIFIED-HW]`

### 2.1 Hardware Apertures & Power/Reset Resources

| Resource | Physical Base / ID | Size / Detail | Role |
|---|---|---|---|
| `AVD` MMIO (`reg[0]`) | `0x3_a000_0000` | `0x140_4000` | Unified fabric (`+0x0..+0x4fff`), M3 (`+0x108_0000..+0x10a_8fff`), `VDEC` (`+0x110_0000..+0x110_efff`), wrapper (`+0x140_0000..+0x140_00ff`) |
| `dart-avd` `TRAD` (`reg[0]`) | `0x3_a102_0000` | `0x2_0000` | 4-level 16 KiB DART (`dart,t8110`, `dart-id = 0x1a`, `vm-base = 0x100_0000_0000`, `vm-size = 0x300_0000_0000`) |
| `PMGR` `AVD_SYS` | `0x3_8070_0580` | Device `0x9d` | Primary power domain (parent PMGR device `0x38`); write `0xf`, poll `(val & 0xf0) == 0xf0` |
| `ARST` soft reset | Device `0x9d` | `function-avd_reset` | Assert reset bit (`BIT(31)` on PS reg `0x3_8070_0580`), wait `>= 10 us`, deassert reset bit |
| `PMP` `SOC-DEV-PS-REQ` | Array index `20` (`BIT(20)`) | `0x0010_0000` | Required in `PMP` `SOC-DEV-PS-REQ` mask when `PMP` RTKit power/DVFS management is active (see `apple-m4-ave-avd.md` §9.17) |
| `AIC3` External IRQs | `0x3b4`, `0x3b5` (`AVD`); `0x3bb` (`dart-avd`) | Optional | Direct-AP bare-metal operation supports pure polling of `VDEC` `INT_STATUS[ch]` without AIC3 routing |

### 2.2 Power-On & `dart-avd` `SID 0` Bring-Up Order

1. **Power Domain, Optional Reset & Mandatory Fabric Wake (`axi2af-hack`):**
   - `AVD_SYS` (`0x3_8070_0580`, device `0x9d`) is the **only** hardware PMGR PS register for `AVD`
     (parent `0x38` `AFISOCNI2` and its ancestors `0x20`/`0x26`/`0x25` are always-on fabric with no
     PS registers; `0x132` `AVD-SOC-VNOM` and `0x131` `AVD-SOC-VMAX` are virtual `PMP` perf votes,
     and there are no `AVD` child PS sub-domains).
   - Power on `AVD_SYS` (`0x3_8070_0580`, bits `[3:0] = 0xf`, wait bits `[7:4] == 0xf`). If `PMP`
     RTKit is active, include `BIT(20)` (`0x0010_0000`, `AVD`) in `SOC-DEV-PS-REQ` prior to raising
     clocks/performance states (default boot clock works without `PMP`).
   - On clean cold power-up, an `ARST` pulse is optional (stock OS only pulses `ARST` `0x9d` on hang
     recovery). If you do pulse `ARST` (`BIT(31)` on `0x3_8070_0580`, wait `>= 10 us`, clear
     `BIT(31)`, wait `(rd32 & 0xf0) == 0xf0`), do it **before** `dart-avd` init and **before** the
     mandatory fabric wake below, because `ARST` clears `+0x000_0104` / `+0x000_0108` bit `0`.
   - **Mandatory Fabric Wake BEFORE ANY `+0x110_xxxx` or `+0x140_xxxx` Access:**
     On `t8132`, `AVDAXI2AF` blocks downstream `VDEC` / wrapper accesses until bit `0` of both fabric
     gate registers is set (reading `+0x110_0000` earlier triggers an asynchronous `SError`!):
     - `RMW32 AVD_BASE + 0x000_0104 |= 0x1` (`0x0001_0000 -> 0x0001_0001`)
     - `RMW32 AVD_BASE + 0x000_0108 |= 0x1` (`0x0004_1336 -> 0x0004_1337`)
     - `DSB SY`
   - Only **after** the fabric wake above, verify hardware identity:
     - `R32 AVD_BASE + 0x110_0000 == 0x0004_0010` (`AVD_VERSION`, v4.0.16)
     - `R32 AVD_BASE + 0x110_0004 == 0x000f_3144` (`AVD_CAPS`)
2. **`dart-avd` (`0x3_a102_0000`) `SID 0` Setup:**
   - Initialize `dart-avd` in 4-level 16 KiB translation mode (`DART_TCR[0]` translation enabled +
     4-level bit `3` set, identical to `dart-ave` and `dart-scaler`).
   - Only **`SID 0`** needs translation tables in Direct-AP mode (`SID 1` and `SID 2` may remain
     disabled/unmapped).
   - **L2 Table Sizing for 4K (`3840x2160`):** Each 16 KiB DART L2 page table covers `2,048` 16 KiB
     pages (`32 MiB`). A 4K H.264 decode session with 1× `1 MiB` VP-to-BE FIFO, 8× scratch buffers,
     2× colocated MV buffers (~`4.8 MiB`), 4–8× compressed DPB recon slots (~`12.6 MiB` each =
     `50–101 MiB`), 2× pitch-linear NV12 outputs (`23.75 MiB`), and bitstream buffers requires
     **~`85–135 MiB`** of `SID 0` IOVA space -> allocate **`>= 5` L2 tables** (recommend `8` L2
     tables = `256 MiB` IOVA span) in `dart-avd` `SID 0`.
   - Flush `dart-avd` TLB after mapping buffers, and issue `DC CVAC` + `DSB SY` before submitting
     bitstreams and `DC IVAC` + `DSB SY` before CPU reads of decoded NV12 output planes.

---

## 3. Complete One-Time AP-Direct `AVD v4` Static Initialization Sequence `[VERIFIED-HW]`

All 406+ initialization writes observed across H.264, HEVC, and AV1 on `t8132` are **100%
codec-independent**. In Direct-AP mode, execute Phases A through E once after `AVD_SYS` power-on
and reset. All offsets are byte offsets from `AVD_BASE = 0x3_a000_0000`, all accesses are 32-bit
(`W32` / `R32`).

### 3.1 Phase A — Fabric Wake, Wrapper Release & Cortex-M3 Permanent Halt

```
W32 +0x000_0104 = 0x0001_0001    // Fabric active gate ON (set bit 0)
W32 +0x000_0108 = 0x0004_1337    // Fabric link/clock active ON (set bit 0)
W32 +0x140_0014 = 0x0000_0001    // AVDWRAPCTRL_AVDCTRL_IDLE = 1 (during init)
W32 +0x140_0018 = 0x0000_0001    // AVDWRAPCTRL_AVDCTRL_CLOCKGATEENABLE = 1
W32 +0x107_0000 = 0x0000_0000    // APIODMA idle/disabled
W32 +0x110_01cc = 0x0000_0014    // VDEC MCC DSID = 20 (0x14)
W32 +0x10a_8008 = 0x0000_000e    // Hold Cortex-M3 permanently in reset (NEVER release)
W32 +0x10a_8098 = 0x0000_0001    // M3 clock/wrapper reset clear
W32 +0x10a_8010 = 0x0000_0000    // M3 control = 0
W32 +0x10a_8048 = 0x0000_0000    // M3 IRQ mask = 0
```

### 3.2 Phase B — `AVDAXI2AF` Fabric Flow-Control Credits (`+0x000..+0x038`)

| Offset | Value | Hardware Function |
|---|---|---|
| `+0x000` | `0x8000_001a` | `UP_CMD_CREDIT` (GS) |
| `+0x004` | `0x800b_000c` | `UP_CMD_CREDIT` (BULKRD) |
| `+0x008` | `0x800b_000c` | `UP_CMD_CREDIT` (BULKWR) |
| `+0x00c` | `0x800b_000c` | `UP_CMD_CREDIT` (LLTRD) |
| `+0x010` | `0x8000_0003` | `UP_CMD_CREDIT` (VCP_REQ1) |
| `+0x014` | `0x8000_0003` | `UP_CMD_CREDIT` (VCP_CPL) |
| `+0x018` | `0x8000_0011` | `UP_CMD_TOKEN_ALLOC` |
| `+0x01c` | `0x8000_001e` | `UP_DATA_CREDIT` (GS) |
| `+0x020` | `0x8010_000c` | `UP_DATA_CREDIT` (BULKWR) |
| `+0x024` | `0x8016_0006` | `UP_DATA_CREDIT` (VCP_REQ1) |
| `+0x028` | `0x8008_0002` | `UP_DATA_CREDIT` (VCP_CPL) |
| `+0x02c` | `0x8008_0002` | `UP_DATA_TOKEN_ALLOC` |
| `+0x030` | `0x8000_0013` | `DN_CMD_FLOW_TOKEN_ALLOC` |
| `+0x034` | `0x8000_000f` | `DN_PULL_TOKEN_ALLOC` |
| `+0x038` | `0x8000_000f` | `DN_PULL_TOKEN_ALLOC` (secondary) |

### 3.3 Phase C — `VDEC` Sub-Block Mode & Internal DMA/SRAM Partition Table (`+0x110_xxxx`)

1. **Sub-Block `CONFIG_MODE` Init (`21` registers, initial `0x8000_0000`, upgraded to `0xc000_0000` in Phase E):**
   - `MCTL`: `+0x110_0008`
   - Front-end parsers (`12` blocks, `+0x110_1000..+0x110_1b00`, stride `0x100`):
     `HVP0..3` (`1000..1300`), `AVP0..3` (`1400..1700`), `LVP0` (`1800`), `OVP0..2` (`1900..1b00`)
   - Back-end pixel pipeline (`8` blocks, `+0x110_4000..+0x110_4700`, stride `0x100`):
     `QT` (`4000`), `IPMC` (`4100`), `LF` (`4200`), `MV` (`4300`), `TP` (`4400`), `PC` (`4500`),
     `SWR` (`4600`), `LR` (`4700`)

2. **Internal DMA Top Clock-Gating Enables:**
   - `W32 +0x110_c000 = 0x1` (`DMAVPTOP_CLKGATINGEN`)
   - `W32 +0x110_e000 = 0x1` (back-end DMA bank 0 clock-gating enable)
   - `W32 +0x110_e800 = 0x1` (back-end DMA bank 1 clock-gating enable)

3. **Static Internal DMA Client Config & SRAM Buffer Partition Table (`108` clients):**
   Each standard DMA client block at base `B` has three 32-bit registers:
   - `B + 0x00`: `DMACONFIG` (write listed value, then Phase E ORs `0xc000_0000` to release/enable)
   - `B + 0x04`: `DMABFRCONFIG` (`bits [28:16]` = SRAM pool start offset, `bits [12:0]` = SRAM slot size)
   - `B + 0x10`: `DMACONFIGEXT` (client bus ID)

   **Bank 0 — Front-End VP DMA Clients (`0x110_c080..0x110_d5c0`):**

   | Client Base | `+0x00` (`DMACONFIG`) | `+0x04` (`DMABFRCONFIG`) | `+0x10` (`EXT`) |
   |---|---|---|---|
   | `0x110_c080`..`c140` (`i=0..3`, stride `0x40`) | `0x8002_07ff` | `(i * 0x28) << 16 \| 0x28` | `0x01 + i` |
   | `0x110_c180`..`c240` (`i=0..3`, stride `0x40`) | `0x8001_07ff` | `(0xbe + i * 0x28) << 16 \| 0x28` | `0x56 + i` |
   | `0x110_c280`..`c340` (`i=0..3`, stride `0x40`) | `0x8002_07ff` | `(0xa0 + i * 0x20) << 16 \| 0x20` | `0x0d + i` |
   | `0x110_c380`..`c440` (`i=0..3`, stride `0x40`) | `0x8002_07ff` | `(i * 0x04) << 16 \| 0x04` | `0x11 + i` |
   | `0x110_c480`..`c540` (`i=0..3`, stride `0x40`) | `0x8002_07ff` | `(0x120 + i * 0x06) << 16 \| 0x06` | `0x15 + i` |
   | `0x110_c580`..`c640` (`i=0..3`, stride `0x40`) | `0x8001_07ff` | `(0x15e + i * 0x20) << 16 \| 0x20` | `0x5a + i` |
   | `0x110_c680` | `0x8002_07ff` | `0x0138_0018` | `0x21` |
   | `0x110_c6c0` | `0x8002_07ff` | `0x0010_000a` | `0x22` |
   | `0x110_c700` | `0x8002_07ff` | `0x0150_000e` | `0x23` |
   | `0x110_c740` | `0x8002_07ff` | `0x001a_000a` | `0x24` |
   | `0x110_c780` | `0x8002_07ff` | `0x015e_000a` | `0x25` |
   | `0x110_c7c0` | `0x8002_07ff` | `0x0024_000c` | `0x26` |
   | `0x110_c800` | `0x8002_07ff` | `0x0168_0012` | `0x27` |
   | `0x110_c840` | `0x8002_07ff` | `0x0030_000a` | `0x28` |
   | `0x110_c880` | `0x8002_07ff` | `0x017a_000a` | `0x29` |
   | `0x110_c8c0` | `0x8001_07ff` | `0x01de_0018` | `0x5e` |
   | `0x110_c900`..`c980` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x184 + i * 0x16) << 16 \| 0x16` | `0x2a + i` |
   | `0x110_ca00`..`ca80` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x3a + i * 0x0a) << 16 \| 0x0a` | `0x2e + i` |
   | `0x110_cb00`..`cb80` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x1c6 + i * 0x14) << 16 \| 0x14` | `0x32 + i` |
   | `0x110_cc00`..`cc80` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x58 + i * 0x04) << 16 \| 0x04` | `0x36 + i` |
   | `0x110_cd00`..`cd80` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x202 + i * 0x08) << 16 \| 0x08` | `0x3a + i` |
   | `0x110_ce00`..`ce80` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x64 + i * 0x08) << 16 \| 0x08` | `0x3e + i` |
   | `0x110_cf00`..`cf80` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x21a + i * 0x0e) << 16 \| 0x0e` | `0x42 + i` |
   | `0x110_d000`..`d080` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x244 + i * 0x0e) << 16 \| 0x0e` | `0x46 + i` |
   | `0x110_d100`..`d180` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x26e + i * 0x0e) << 16 \| 0x0e` | `0x4a + i` |
   | `0x110_d200`..`d280` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x7c + i * 0x16) << 16 \| 0x16` | `0x4e + i` |
   | `0x110_d300`..`d380` (`i=0..2`, stride `0x40`) | `0x8002_07ff` | `(0x298 + i * 0x66) << 16 \| 0x66` | `0x52 + i` |
   | `0x110_d400`..`d480` (`i=0..2`, stride `0x40`) | `0x8001_07ff` | `(0x1f6 + i * 0x16) << 16 \| 0x16` | `0x5f + i` |
   | `0x110_d500`..`d5c0` (`i=0..3`, stride `0x40`) | `0x8001_13ff` | `(0x3ca + i * 0xf2) << 16 \| 0xf2` | `0x63 + i` |

   **Bank 1 — Back-End Pixel & MV DMA Clients (`0x110_e080..0x110_e9a8`):**

   | Client Base | `+0x00` (`DMACONFIG`) | `+0x04` (`DMABFRCONFIG`) | `+0x10` (`EXT`) | Notes |
   |---|---|---|---|---|
   | `0x110_e080` | `0x8002_07ff` | `0x0000_001c` | `0x69` | |
   | `0x110_e0c0` | `0x8002_07ff` | `0x0000_002e` | `0x6a` | |
   | `0x110_e100` | `0x8002_07ff` | `0x001c_0054` | `0x71` | |
   | `0x110_e140` | `0x8002_07ff` | `0x002e_009e` | `0x72` | |
   | `0x110_e180` | `0x8002_07ff` | `0x0070_0016` | `0x6f` | |
   | `0x110_e1c0` | `0x8002_07ff` | `0x00cc_0022` | `0x70` | |
   | `0x110_e200` | `0x8002_07ff` | `0x0086_0032` | `0x75` | |
   | `0x110_e240` | `0x8002_07ff` | `0x00ee_0032` | `0x76` | |
   | `0x110_e280` | `0x8002_07ff` | `0x00b8_000c` | `0x73` | |
   | `0x110_e2c0` | `0x8002_07ff` | `0x0120_000c` | `0x74` | |
   | `0x110_e300` | `0x8002_07ff` | `0x00c4_0046` | `0x77` | |
   | `0x110_e340` | `0x8002_07ff` | `0x012c_0046` | `0x78` | |
   | `0x110_e380` | `0x8002_07ff` | `0x010a_001a` | `0x79` | |
   | `0x110_e3c0` | `0x8002_07ff` | `0x0172_0032` | `0x7a` | |
   | `0x110_e400` | `0x8002_07ff` | `0x0124_002a` | `0x7d` | |
   | `0x110_e440` | `0x8002_07ff` | `0x01a4_002a` | `0x7e` | |
   | `0x110_e480` | `0x8002_07ff` | `0x014e_000a` | `0x7b` | |
   | `0x110_e4c0` | `0x8002_07ff` | `0x01ce_000a` | `0x7c` | |
   | `0x110_e500` | `0x8002_7fff` | `0x0168_00d0` | `0x85` | |
   | `0x110_e540` | `0x8002_07ff` | `0x015c_000c` | `0x83` | |
   | `0x110_e580` | `0x8002_07ff` | `0x01d8_000c` | `0x84` | |
   | `0x110_e5c0` | `0x8002_07ff` | `0x0238_0012` | `0x7f` | |
   | `0x110_e600` | `0x8002_07ff` | `0x01e4_0020` | `0x80` | |
   | `0x110_e640` | `0x8002_07ff` | `0x024a_006c` | `0x81` | |
   | `0x110_e680` | `0x8002_07ff` | `0x0204_0060` | `0x82` | |
   | `0x110_e6c0` | `0x8023_4272` | *special* | `0xffff_ffff` | Also `+0x08=0x02ce_009e`, `+0x0c=0x02b6_000c`, `+0x14=0xffff_ffff`, `+0x2c=0x8789` |
   | `0x110_e700` | `0x8023_4272` | *special* | `0xffff_ffff` | Also `+0x08=0x036c_009e`, `+0x0c=0x02c2_000c`, `+0x14=0xffff_ffff`, `+0x2c=0x888a` |
   | `0x110_e740` | `0x8002_07ff` | `0x0158_0004` | `0x67` | |
   | `0x110_e880` | `0x8002_07ff` | `0x0000_0016` | `0x6b` | `WRDMAMVABOVEINFO` |
   | `0x110_e8c0` | `0x8002_07ff` | `0x0000_0022` | `0x6c` | `RDDMAMVABOVEINFO` |
   | `0x110_e900` | `0x8002_07ff` | `0x0016_0022` | `0x6d` | `WRDMAMVCOLO` |
   | `0x110_e940` | `0x8002_07ff` | `0x0022_003a` | `0x6e` | `RDDMAMVCOLO` |
   | `0x110_e980` | `0x8055_0007` | — | — | `RDDMAZIP` (`+0x28 = 0x8d8f_8c8e`; Phase E ORs `0x8000_0003`) |

### 3.4 Phase D — `AVDAXI2AF` Link / Arbiter / Transaction Limits (`+0x100..+0x10fc`)

```
W32 +0x140_0018 = 0x0000_0001
W32 +0x140_004c = 0x0000_0001    // ADS/KPS clock-gate enable
W32 +0x000_0100 = 0x0000_00ff    // CPG_CG_ENA
W32 +0x000_0104 = 0x0001_0001    // Fabric active gate ON
W32 +0x000_0108 = 0x0004_1331    // Fabric active link mode
W32 +0x000_0304 = 0x0202_0000    // UP_ARB_RESOURCE_THRESHOLD_A
W32 +0x000_0314 = 0xc000_0140    // UP_ARB_M_LLT_AW_WEIGHT
W32 +0x000_031c = 0xc000_05a0    // UP_ARB_M_BULK_AW_WEIGHT
W32 +0x000_0330 = 0x0000_ffff
W32 +0x000_0334 = 0x0000_ffff
W32 +0x000_0408 = 0x0010_0031    // DN_ARB_PULL_GC_SATURATION
W32 +0x000_0748 = 0x0030_0000    // AXI_M_LLT_TLIMIT (non-zero transaction limit required!)
W32 +0x000_0848 = 0x0100_0040    // AXI_M_BULK_TLIMIT (non-zero transaction limit required!)
W32 +0x000_0a00 = 0x7fff_ffff    // DEBUG_CG_ENA
W32 +0x000_0a04 = 0x0000_0101    // DEBUG_ERROR_CNTL
W32 +0x000_0cf8 = 1;  +0x000_0df8 = 1;  +0x000_0ef8 = 1;  +0x000_0ff8 = 1;  +0x000_10f8 = 1
W32 +0x000_0cfc = 1;  +0x000_0dfc = 1;  +0x000_0efc = 1;  +0x000_0ffc = 1;  +0x000_10fc = 1
```

### 3.5 Phase E — Mandatory `VDEC` Functional Enable Pass (Replaces Cortex-M3 Boot Init!)

In stock macOS, the AP clears `AVDWRAPCTRL_AVDCTRL_IDLE` (`+0x140_0014 = 0`) right before
Cortex-M3 executes this exact sequence once on boot. In Direct-AP mode, the **AP must execute every
step below** after Phases A–D:

0. **`W32 +0x140_0014 = 0x0000_0000` + `DSB SY`** (**mandatory**: clear `AVDWRAPCTRL_AVDCTRL_IDLE`
   to ungate `VDEC` core clocks before enabling sub-blocks or reading `MCTL_STATUS`! Leaving
   `+0x140_0014 = 1` with `+0x140_0018 = 1` keeps `VDEC` clock-gated and reads `MCTL_STATUS = 0`.)
1. `W32 +0x140_0000 = 0x0000_0003` (wrapper VDEC core/IRQ enable; `+0x140_0004` is wrapper IRQ status)
2. `W32 +0x110_0008 = 0x0000_0000` (clear `MCTL_CONFIG_MODE`)
3. `W32 +0x110_0190 = 0x0000_0000` (clear `MCTL` IRQ enable/status)
4. `W32 +0x110_03cc = 0x0000_0000`
5. Clear all 15 VP-to-BE FIFO slot status flags:
   `for slot in 0..15 { W32 +0x110_037c + slot * 4 = 0x1; }`
6. **Enable all 21 `VDEC` sub-blocks with `0xc000_0000` (`bits [31:30]` = clock-gate + un-reset):**
   - `for i in 0..12 { W32 +0x110_1000 + i * 0x100 = 0xc000_0000; }` (`HVP0..3`, `AVP0..3`, `LVP0`, `OVP0..2`)
   - `W32 +0x110_0008 = 0xc000_0000` (`MCTL`)
   - `for i in 0..8  { W32 +0x110_4000 + i * 0x100 = 0xc000_0000; }` (`QT`, `IPMC`, `LF`, `MV`, `TP`, `PC`, `SWR`, `LR`)
7. Enable all four DMA top clock gates:
   `W32 +0x110_c000 = 1; W32 +0x110_c02c = 1; W32 +0x110_e000 = 1; W32 +0x110_e800 = 1;`
8. **Release all 108 internal DMA clients (`RMW |= 0xc000_0000`):**
   - For every client base `B` in §3.3 (including `0x110_e6c0`, `0x110_e700`, `0x110_e740`; excluding
     only `0x110_e980`): `RMW32 B |= 0xc000_0000` (sets bit `30` alongside bit `31`).
   - For `0x110_e980` (`RDDMAZIP`): `RMW32 +0x110_e980 |= 0x8000_0003`.
9. Enable `MCTL` completion/error status bits: `RMW32 +0x110_0190 |= 0x5`.
10. Verify the engine is fresh: `R32 +0x110_03b8 == 0` (`MCTL_STATUS`). A nonzero value is left over
    from an earlier picture, so the engine was not reset. `0` alone does not prove a reset (§4.3).

---

## 4. `VDEC` (`+0x110_0000`) Direct-AP Submission, Poll, Diagnostics & Reset `[VERIFIED-HW]`

### 4.1 Hardware Parser Channel Bank Table (`slot = 0..13`, bank stride = `0x38` B)

Each `CMDBUF` / `INT` register bank has **14** 32-bit slots (`0x38` bytes per bank). **CRITICAL:**
hardware bank slot **`12`** (`+0x03c`/`+0x074`/`+0x0ac`/`+0x0e4`/`+0x18c`/`+0x1c4`) is unused
`OVP3`; **`MCTL` is hardware bank slot `13`** (`+0x040`/`+0x078`/`+0x0b0`/`+0x0e8`/`+0x120`
`PAUSE`/`+0x190`/`+0x1c8`). **NEVER** compute `MCTL` offsets as `base + 12 * 4` (that hits unused
`OVP3` at `+0x03c`, which still reads `CAP = 0x80` while leaving `MCTL` completely untouched!).

| Bank Slot | Parser Unit | Codec | `CMDBUF_DATA` | `CMDBUF_CAP/WP` | `CMDBUF_USED/RP` | `CMDBUF_CTRL` | `INT_ENABLE` | `INT_STATUS` |
|---|---|---|---|---|---|---|---|---|
| `0..3` | `HVP0..3` | HEVC (H.265) | `+0x110_000c + s*4` | `+0x110_0044 + s*4` | `+0x110_007c + s*4` | `+0x110_00b4 + s*4` | `+0x110_015c + s*4` | `+0x110_0194 + s*4` |
| **`4..7`** | **`AVP0..3`** | **H.264 (AVC)** | **`+0x110_001c`** (`s=4`) | **`+0x110_0054`** | **`+0x110_008c`** | **`+0x110_00c4`** | **`+0x110_016c`** | **`+0x110_01a4`** |
| `8` | `LVP0` | VP9 / Legacy | `+0x110_002c` | `+0x110_0064` | `+0x110_009c` | `+0x110_00d4` | `+0x110_017c` | `+0x110_01b4` |
| `9..11` | `OVP0..2` | AV1 | `+0x110_0030` (`s=9`) | `+0x110_0068` | `+0x110_00a0` | `+0x110_00d8` | `+0x110_0180` | `+0x110_01b8` |
| *`12`* | *`OVP3` (unused)* | *—* | *`+0x110_003c`* | *`+0x110_0074`* | *`+0x110_00ac`* | *`+0x110_00e4`* | *`+0x110_018c`* | *`+0x110_01c4`* |
| **`13`** | **`MCTL`** | **Back-End Ctrl** | **`+0x110_0040`** | **`+0x110_0078`** | **`+0x110_00b0`** | **`+0x110_00e8`** *(do NOT write!)* | **`+0x110_0190`** | **`+0x110_01c8`** |

*(Single-pipe bare-metal decoding uses bank slot `4` for H.264, `0` for HEVC, and `9` for AV1 as
the front-end entropy parser, paired with bank slot **`13`** `MCTL` for the back-end pixel pipeline.
`MCTL` pause/halt register is at `+0x110_0120` (`+0x0ec + 13 * 4`), which must remain `0` during
normal decode.)*

### 4.2 VP-to-Back-End Instruction FIFO Slot Registers (`slot = 0..14`)

The front-end entropy parser translates bitstream syntax into intermediate macroblock/CTU tokens
stored in a DRAM ring buffer addressed by `slot` (`0..14`), which the back-end pixel pipeline
(`MCTL`, bank slot `13`) consumes concurrently via `AVD_RD_DMA_PIPE_INSN` (`0x110_d500..0x110_d5c0`).
Single-pipe decode needs only **`slot = 0`** with a **`1 MiB` (`0x10_0000` B)** `SID 0` RW buffer
(16 KiB-aligned):

| Register | Offset (from `AVD_BASE`) | Value Before First Slice of Frame |
|---|---|---|
| `FIFO_BASE_LO[slot]` | `+0x110_01d0 + slot * 4` | `fifo_dva as u32` (low 32 bits of 40-bit `SID 0` IOVA) |
| `FIFO_BASE_HI[slot]` | `+0x110_020c + slot * 4` | `(fifo_dva >> 32) as u32` (`0x100` for `0x100_xxxx_xxxx`) |
| `FIFO_SIZE[slot]` | `+0x110_0248 + slot * 4` | `0x0010_0000` (`1 MiB`) |
| **`FIFO_WP[slot]`** | **`+0x110_0284 + slot * 4`** | `0` *(advanced by front-end VP parser as it emits tokens)* |
| **`FIFO_RP[slot]`** | **`+0x110_02c0 + slot * 4`** | `0` *(advanced by back-end `MCTL` as it drains tokens)* |
| `FIFO_FLAG[slot]` | `+0x110_037c + slot * 4` | Bit `0` reads `1` while an `MCTL` kick waits on the slot (§4.3 step 3); Phase E writes `0x1` once, which does not clear a waiting kick. After completion, if `(val & 0x2) != 0`, W1C write `0x2` |

### 4.3 Per-Picture Direct-AP Submission & Completion State Machine

1. **Exit Wrapper Idle:**
   - `W32 +0x140_0014 = 0x0` (ungates VDEC core clocks; write `0x1` only when completely idle).
   - `W32 +0x110_c030 = 0xffff_ffff` (clear global VDEC DMA fault/status latches).
2. **Arm Front-End Channel (`ch`), Back-End `MCTL` (bank slot `13`), & VP->BE FIFO Slot (`slot = 0`):**
   - Write `FIFO_BASE_LO/HI/SIZE/WP/RP[0]` (§4.2) and clear any stale `FIFO_FLAG[0]` (`if (R32(+0x110_037c) & 0x2) != 0 { W32 +0x110_037c = 0x2; }` — do NOT re-write `0x1` per picture).
   - Front-end channel (`ch = 4` H.264 / `0` HEVC / `9` AV1):
     - `W32 CMDBUF_CTRL[ch] = 0x0` (e.g., `+0x110_00c4 = 0` for `AVP0`; applies to `ch = 0..11` ONLY).
     - Clear stale status: `W32 INT_STATUS[ch] = R32 INT_STATUS[ch]`.
     - Enable status flags: `RMW32 INT_ENABLE[ch] |= 0x7` (bits `[2:0]`: error/status/done; leave
       bit `3` = `0x8` FIFO-watermark IRQ disabled in polled mode).
   - Back-end `MCTL` (**bank slot `13`**):
     - **DO NOT write `+0x110_00e8` (`CMDBUF_CTRL[13]`)** — hardware reset value must be preserved
       (neither AP nor Cortex-M3 ever writes `+0x110_00e8`). Ensure `+0x110_0120` (`PAUSE[13]`) is `0`.
     - Clear stale status: `W32 +0x110_01c8 = R32(+0x110_01c8)` (`INT_STATUS[13]`).
     - Ensure status flags enabled: `RMW32 +0x110_0190 |= 0x5` (`INT_ENABLE[13]`, keep bit `3 = 0x8` disabled).
3. **Stream 32-Bit Instruction Words Into Front-End `CMDBUF_DATA[ch]` AND Kick `MCTL` (bank slot `13`):**
   - Push the codec command stream (e.g. 52/72 words for H.264, ending in `0x2b00_0400` `END_OF_PIC`)
     into `CMDBUF_DATA[ch]` with FIFO-space polling:
     ```
     // Poll until hardware command FIFO has room for N words (wrapping u32 subtraction):
     loop {
         let cap  = rd32(AVD_BASE + 0x110_0044 + ch * 4);
         let used = rd32(AVD_BASE + 0x110_007c + ch * 4);
         if cap.wrapping_sub(used) > N { break; }
     }
     for w in words {
         wr32(AVD_BASE + 0x110_000c + ch * 4, w);
     }
     ```
   - **Kick Back-End `MCTL` (bank slot `13`, `+0x110_0040`) — Exactly One 32-Bit Word Per Picture:**
     Wait until `R32(+0x110_0078) != R32(+0x110_00b0)` (`CMDBUF_CAP[13] != CMDBUF_USED[13]`), then
     push **EXACTLY ONE 32-bit kick word per picture**, whatever its slice count, into `CMDBUF_DATA[13]` (`+0x110_0040`) — **NEVER**
     push `0x2b00_0400`, `PIC_CFG`, buffer addresses, or `0x2b00_0204` to `MCTL` (all picture
     descriptors and `0x2b00_0400` travel from front-end VP to `MCTL` through DRAM `FIFO[slot]`!):
     ```
     MCTL_KICK = 0x2b00_000f                    // bits [3:0] ALWAYS 0xf (all 4 codecs)
               | (1 << 9)                       // bit 9 (0x200): picture start (matches START_PIC of slice 0)
               | ((fifo_slot & 0xf) << 4)       // bits [7:4]: 0 for slot 0
               | ((bypass_mode & 1) << 11)      // bit 11 (0x800): 0 for normal FIFO slots 0..14
     // For a picture on slot 0:
     W32 AVD_BASE + 0x110_0040 = 0x2b00_020f
     ```
     **Never kick once per slice.** One kick drains `FIFO[slot]` through every slice up to
     `END_OF_PIC`. With a second kick (`0x2b00_000f` for slice 1) both two-slice B pictures tried
     decoded pixel-exact with one `DONE`, but ended with `FIFO_FLAG[0] = 0x1`, and the next picture,
     a plain IDR, hung with `FIFO_RP = 0x10` and `CTULAST`/`MCTL_STATUS` still those of the picture
     before `[VERIFIED-HW]`. The unused kick had taken the first 16 bytes of the new picture's stream.
     Bit `0` of `FIFO_FLAG` follows such a waiting kick in every capture `[VERIFIED-HW]`:

     | State of the slot | `FIFO_FLAG` bit `0` |
     |---|---|
     | Picture complete, one kick given | `0` |
     | Picture stuck in the back-end, its kick started | `0` |
     | Another picture kicked behind that stuck one, even after Phase E wrote `0x1` | `1` |
     | Kicked, but `AVP0` never wrote a token (`FIFO_WP = 0`) | `1` |
     | Two-slice picture complete, two kicks given | `1` |

     That a two-slice picture completes on one kick alone follows from the last row. Its own run is
     pending: Gate D3's `b-slices-*` and `ip-slices`, each followed by another clip's IDR.
     **IMPORTANT (Streaming Concurrency):** Kick `MCTL` (`+0x110_0040 = 0x2b00_020f`) **immediately
     after pushing `CMDBUF_DATA[ch]` (or right after `AVP0` finishes for small frames), BEFORE
     waiting for `INT_STATUS[ch]` on large frames!** The `1 MiB` VP->BE DRAM FIFO (`slot 0`) is a
     live streaming ring buffer; for high-bitrate 1080p/4K pictures whose intermediate tokens exceed
     `1 MiB`, `AVP0`/`HVP0`/`OVP0` will stall until `MCTL` drains `slot 0`.
4. **Poll for BOTH Front-End (`ch`) AND Back-End (`MCTL`, bank slot `13`) Completion:**
   - Poll front-end `INT_STATUS[ch]` (`+0x110_01a4` for `AVP0`, `+0x110_0194` for `HVP0`,
     `+0x110_01b8` for `OVP0`):
     - **`bit 2` (`0x4`):** Front-end entropy parse **DONE** -> W1C write `0x4` and wait until
       `(R32 & 0x4) == 0`.
     - **`bits [1:0]` (`0x3`):** Front-end parser/stream error flags.
   - Poll back-end **`INT_STATUS[13]` (`+0x110_01c8`)**:
     - **`bit 2` (`0x4`):** Back-end pixel reconstruction (`QT`/`IPMC`/`LF`/`MV`/`TP`/`PC`/`SWR`/`LR`)
       and `SWR` NV12 DRAM write **COMPLETE** -> W1C write `W32 +0x110_01c8 = 0x4` and wait until
       `(R32(+0x110_01c8) & 0x4) == 0`.
     - **`bits [1:0]` (`0x3`):** Back-end error/warning flags.
   - `bit 3` (`0x8`) alone on both channels is the FIFO watermark, not an error: a picture that
     reads `0x8` on both at the timeout has hung without a reported fault `[VERIFIED-HW]`.
   - `CTULAST` packs macroblock coordinates as `PIC_MB_DIM` does (`(y << 12) | x`) and follows the
     back-end: it reads the last macroblock after a good picture (`0x5007` at `8x6`) and `0x0006` in a
     picture whose back-end stopped in its first row `[VERIFIED-HW]`.
   - `FIFO_WP[0]`/`FIFO_RP[0]` are byte offsets. After a good `8x6` I_PCM/skip P picture both read
     `0x2800` `[VERIFIED-HW]`: every token written was consumed.
   - The FIFO stream starts with the picture and slice words, `SLICE_CMD` last, without `START_PIC`,
     `OUTPUT_FMT` and the State 2 hints and address, and the four Stage 9 words (`71` words for a B
     picture with two references). Tokens follow per macroblock, each starting `0x0100_0000 | mb_xy`:
     a `B_Skip` macroblock is four words (`0100_0001 0204_1000 050f_0000 0080_0000`) `[VERIFIED-HW]`.
   - Acknowledge **`FIFO_FLAG[slot]`** (`+0x110_037c + slot * 4`): if `(R32 & 0x2) != 0`, W1C write `0x2`.
   - `MCTL_STATUS` (`+0x110_03b8`) reads `0x0` after a reset, `0x2f` after every completed picture, and
     `0x0` again while the back-end is stuck inside one `[VERIFIED-HW]`. Bit `0` is therefore not a busy
     flag, and `0x0` does not mean healthy.
     If a picture stalls, inspect `CTULAST` (`+0x110_03bc`), `FIFO_WP[0]` (`+0x110_0284`, VP write
     pointer), `FIFO_RP[0]` (`+0x110_02c0`, `MCTL` read pointer), `+0x110_c030` (VP/pipe DMA err),
     and `+0x110_e80c`/`+0x110_e810` (inter-DMA err).
   - Issue `DSB SY` + `DC IVAC` over the destination NV12 Y and UV output planes before CPU reads.
5. **Idle / Clean Shutdown / Hang Recovery Sequence (`ARST` & `dart-avd` Domain Coupling!):**
   - **Drain Outstanding AXI Transactions (before any reset or power-down):**
     1. `RMW32 +0x000_0748 &= 0xf800_f800` (throttle LLT master limits to 0)
     2. `RMW32 +0x000_0848 &= 0xf800_f800` (throttle BULK master limits to 0)
     3. Poll `(R32 +0x000_074c & 0x07ff_07ff) == 0` (wait 10 us/iter)
     4. Poll `(R32 +0x000_084c & 0x07ff_07ff) == 0` (wait 10 us/iter)
   - **Enter Idle / Teardown:**
     1. `W32 +0x140_0014 = 0x1` (wrapper idle)
     2. `W32 +0x000_0104 = 0x0001_0000`, `W32 +0x000_0108 = 0x0004_1330` (fabric sleep)
   - **Hang / Fault Recovery (power cycle, never `ARST` alone):**
     `dart-avd` (`0x3_a102_0000`) resides inside the **`AVD_SYS` (`0x9d`, `0x3_8070_0580`)**
     power/reset domain and behind the `AVD` fabric, so a reset of the domain also wipes its
     `TCR`, `TTBR`, `FPAG` and `SID 0` enable.
     An `ARST` pulse (`BIT(31)`) on the powered domain **does not reset a hung engine**: right after it
     the fabric gates still read their live values `0x0001_0001`/`0x0004_1331`, in every attempt seen
     `[VERIFIED-HW]`. It can look successful, because an engine stuck inside a picture reads
     `MCTL_STATUS = 0` like a fresh one; its front-end then parses the next pictures, its back-end takes
     nothing (`CMDBUF_USED[13]` grows by one per picture, `FIFO_RP = 0`), and every one of them hangs.
     After a power cycle the gates read `0x0001_0000`/`0x0004_1336` and the engine decodes again
     `[VERIFIED-HW]`. "Enter Idle" writes `0x0004_1330`, so bits `[2:1]` of `+0x000_0108` prove the reset.
     Required order:
     1. Drain AXI transactions (steps 1–4 above).
     2. Disable `dart-avd` `SID 0` while the fabric is still awake, then enter idle.
     3. Power `AVD_SYS` off (`PS_ACTUAL == 0`) and on (`PS_ACTUAL == 0xf`), pulse `ARST` as at power-on,
        and check `(R32 +0x000_0108 & 0x7) == 0x6` before waking the fabric.
     4. **Re-run fabric wake (`RMW32 +0x000_0104 |= 1; RMW32 +0x000_0108 |= 1; DSB SY`) BEFORE
        touching any `+0x110_xxxx` or `+0x140_xxxx` register**, then re-run full §3 Phases B–E.
     5. **Re-initialize `dart-avd`** (`SID 0` `TTBR`/`TCR`/`FPAG`, TLB invalidate), after the fabric wake
        as in §2.2. A recovery that touched `dart-avd` while the fabric slept left an SError pending;
        the cold bring-up, which never does, left none `[VERIFIED-HW]`. That this access raised it is
        likely but `[UNKNOWN]`.

---

## 5. Complete Bare-Metal H.264 (`AVP0`, `ch = 4`) Hardware Decode Protocol `[VERIFIED-HW]`

### 5.1 `dart-avd` `SID 0` Working, DPB, Scratch & Output Buffers (Arbitrary `W x H` up to `3840x2160`)

Let `mb_w = pic_width_in_mbs_minus1 + 1`, `mb_h = pic_height_in_map_units_minus1 + 1`,
`aligned_w = mb_w * 16`, `aligned_h = mb_h * 16`. All buffers live in `dart-avd` `SID 0` (40-bit
IOVA `>= 0x100_0000_0000`, 16 KiB-aligned base addresses, zero-initialized on session create):

| Buffer | Count | Exact Hardware Size Formula (8-bit 4:2:0) | `640x360` (`40x23` MB) | `1920x1080` (`120x68` MB) | `3840x2160` (`240x135` MB) |
|---|---|---|---|---|---|
| **`vp_fifo`** (VP->BE ring, `slot 0`) | 1 | Fixed `0x10_0000` (`1 MiB`) | `1 MiB` | `1 MiB` | `1 MiB` |
| **`scratch_pipe0`** (State 2) | 1 | `align16KB(mb_w * 20)` | `16 KiB` | `16 KiB` | `16 KiB` |
| **`scratch_A`** (stats sink, State 4/5) | 1 | Fixed `16 KiB` (`>= 0x200` B per frame) | `16 KiB` | `16 KiB` | `16 KiB` |
| **`scratch_B`** (line buf 1, State 4/5) | 1 | `align16KB(mb_w * 36)` | `16 KiB` | `16 KiB` | `16 KiB` |
| **`scratch_C`** (line buf 2, State 4/5) | 1 | `align16KB(mb_w * 32)` (10-bit: `* 40`) | `16 KiB` | `16 KiB` | `16 KiB` |
| **`scratch_D`** (line buf 3, State 4/5) | 1 | `align16KB(mb_w * 128)` (10-bit: `* 160`) | `16 KiB` | `16 KiB` | `32 KiB` |
| **`coloc_A`** (above-MV scratch, State 5) | 1 | `align16KB(mb_w * 64)` | `16 KiB` | `16 KiB` | `16 KiB` |
| **`coloc_B`** (the picture's own motion, State 5; read back after a B `SLICE_CMD`) | 1 per DPB slot | `align16KB(mb_w * mb_h * 76)` | `80 KiB` (`256 KiB` safe) | `624 KiB` | `2.36 MiB` (`0x25_c000`) |
| **DPB Recon Slot** (internal compressed) | `max_refs + 1` (2..17) | See sub-plane formulas below | `384 KiB` (`0x6_0000`) | `3.41 MiB` (`0x36_8000`) | `12.58 MiB` (`0xc9_4000`) |
| **Output NV12 Surface** (pitch-linear) | 1..2 | `Y = stride * aligned_h`, `UV = stride * aligned_h / 2` | `345 KiB` (`0x5_6400`) | `3.00 MiB` (`0x2f_d000`) | `11.88 MiB` (`0xbd_d800`) |
| **Bitstream Input Buffer** | 1 | `align16KB(max_au_bytes)` | `128 KiB` | `1 MiB` | `4 MiB` |

**Motion stores and B pictures `[VERIFIED-HW]`:** every P or B picture writes its own motion to the
`coloc_B` named in its Stage 5 header, `64` bytes per macroblock. A B slice additionally reads the store of
its colocated picture (`RefPicList1[0]`, ITU-T H.264 §8.4.1.2.1). `SLICE_CMD` bit `18` announces that
address, and the two words right after `SLICE_CMD` carry it. On an `8x6` all-`B_Skip` picture (CABAC,
spatial direct, no weights, P as colocated picture, non-reference, `PIC_CFG` bit `12` set):

| Stream | Result |
|---|---|
| Bit `18` set, colocated address after `SLICE_CMD` | Pixel-exact, `47 us` |
| Bit `18` clear, no address | `AVP0` parses every macroblock; the back-end stops in the first row (`CTULAST = 6`) with no error bit. Every B kind tried stops the same way, whatever `coloc_B` names |
| Bit `18` set on a P slice, no address | `AVP0` stops at `SLICE_CMD` |

In the exact run the header named the colocated store too, and the picture changed `216` bytes of it. So
the header address is a write target: it must be the picture's own store, for a non-reference B as well,
or the picture corrupts the motion that later B pictures read.

An intra picture's Stage 4 header has no `coloc_B`, so nothing writes its store. The driver zeroes it
before the first B picture that reads it.

Gate D3 of the `avd-selftest` kernel then decoded pixel-exact, with no picture changing another DPB
slot `[VERIFIED-HW]`:
- an intra colocated picture whose store was zeroed (`b-past-*`): zeros read as intra. Filling the store
  with what the hardware writes for an intra macroblock (`b-past-hw-intra`) decodes the same;
- a colocated picture whose reference moved within the reference table since (`gop-evict-temporal`);
- temporal direct with motion, implicit weights (`WTPRED_HDR` mode `2`), references among B pictures,
  CAVLC B pictures, and two slices per B picture, each with its own colocated address.

The `76` B/MB of `coloc_B` is not too small for P pictures: each store ends at an unmapped 16 KiB guard
page, and P pictures at `16x9` and `54x30` raised no `dart-avd` fault, so they write at most `113` and
`80` B/MB `[VERIFIED-HW]` (the `128` B/MB of `apple-m4-ave-avd.md` §9.14 is the encoder's store).

**Exact Compressed DPB Recon Slot Sub-Plane Formulas (`t8132` Apple Lossless Tile Format):**
- Let `tx = ceil(aligned_w / 32)`, `ty = ceil(aligned_h / 32)`, `l2x = ceil_log2(tx)`, `l2y = ceil_log2(ty)` (where `ceil_log2(1) = 0`, `ceil_log2(20) = 5`, `ceil_log2(12) = 4`, `ceil_log2(120) = 7`, `ceil_log2(68) = 7`):
  - `y_data_bytes  = align16KB(align32(aligned_w) * align32(aligned_h))` (`640x368 -> 640*384 = 0x3_c000`; `1920x1088 -> 1920*1088 = 0x1f_e000`; `3840x2160 -> 3840*2176 = 0x7f_8000`)
  - `y_hdr_bytes   = align16KB(align128(32 << (l2x + l2y)))` (`640x368 -> 0x4000`; `1920x1088 -> 0x4_0000`; `3840x2160 -> 0x8_0000`)
  - `uv_data_bytes = align16KB(align32(aligned_w) * (align32(aligned_h) / 2))` (`640x368 -> 0x1_e000`; `1920x1088 -> 0x0f_f000`; `3840x2160 -> 0x3f_c000`)
  - `uv_hdr_bytes  = align16KB(align128(8 << (l2x + l2y)))` (`640x368 -> 0x2000`/`0x4000`; `1920x1088 -> 0x1_0000`; `3840x2160 -> 0x2_0000`)
- Each DPB slot is written by hardware during decode as the **current recon slot** (`cur_y_hdr`, `cur_y_data`, `cur_uv_hdr`, `cur_uv_data`) and passed back unmodified as a **reference DPB slot** (`ref[k]`) on subsequent P/B frames. The AP never needs to decode or touch the compressed DPB bytes.

### 5.2 Verified Pitch-Linear NV12 Output Surface Format `[VERIFIED-HW]`

Setting `PIC_CFG` bit `19` (`0x0008_0000`) and `OUTPUT_FMT = 0x0030_003a` instructs the `SWR`
(Secondary Writer) back-end to emit **100% uncompressed, untiled, pitch-linear NV12** directly into
the `out_y` and `out_uv` `SID 0` buffers (verified pixel-by-pixel on live `t8132` hardware):

- **Luma (`Y`) plane:** `aligned_h` rows of `aligned_w` bytes, row stride = `out_y_stride` (must be
  `>= aligned_w`, 64-byte aligned — e.g., `640`, `1920`, `3840`). Byte offset `(x, y)` is
  `y * out_y_stride + x`.
- **Chroma (`UV` interleaved `Cb, Cr` pairs):** `aligned_h / 2` rows of `aligned_w` bytes, row
  stride = `out_uv_stride` (`== out_y_stride`). Byte offset `(cx, cy)` is
  `cy * out_uv_stride + cx * 2` (`+0 = Cb/U`, `+1 = Cr/V`).
- **Display Cropping:** Hardware decodes full macroblock multiples (`aligned_w x aligned_h`, e.g.
  `640x368` for `640x360`, `1920x1088` for `1920x1080`). Apply SPS `frame_crop_{left,right,top,bottom}_offset`
  (`* 2` pixels for 4:2:0) when displaying or uploading the NV12 texture.
- **Note on `out_y` Alignment:** Alignment to 64 bytes (`0x40`) or 512 bytes (`0x200`, matching
  `IOSurface` `0x100_0108_c200` observed on macOS) is supported; 16 KiB alignment (`+0x000`) is
  recommended for bare metal.

### 5.3 Bitstream Input Format Contract (`AVP0`) `[VERIFIED-HW]`

`AVP0` does **NOT** parse SPS, PPS, NAL framing, or H.264 slice headers. For each VCL slice NAL
(NAL type `1` non-IDR or `5` IDR):

1. The host strips any Annex-B start code (`00 00 01` / `00 00 00 01`) or AVCC 4-byte length prefix
   and parses the 1-byte NAL header + Exp-Golomb slice header (removing `00 00 03` emulation
   prevention bytes only in the temporary software header parser, **NOT** in the DMA buffer!).
2. Keep the **raw RBSP+EPB slice payload bytes** (with original `00 00 03` emulation-prevention
   bytes intact — hardware strips `00 00 03` internally!) in `SID 0` memory.
3. Compute the slice payload start byte & bit offset from `hdr_bits` (total bits consumed by the
   slice header after the 1-byte NAL header, measured in the raw NAL stream):
   - **CABAC (`entropy_coding_mode_flag == 1`):** CABAC aligns to the next byte boundary via
     `cabac_alignment_one_bit`:
     - `start_byte = nal_hdr_offset + 1 + ((hdr_bits + 7) >> 3)` (accounting for any `00 00 03`
       byte inside the slice header itself)
     - `bit_offset = 0`
   - **CAVLC (`entropy_coding_mode_flag == 0`, Baseline Profile):**
     - `start_byte = nal_hdr_offset + 1 + (hdr_bits >> 3)`
     - `bit_offset = hdr_bits & 7` (placed in `SLICE_BS_HI` bits `[17:15]`!)
4. Pass `bs_dva = buf_dva + start_byte` and `bs_len = nal_end_offset - start_byte` to State 9.
   *(Verified live on `640x360` Frame 2: `00 00 00 1f | 21 | e2 08 7f | cd 95 ...` has `hdr_bits = 22`,
   CABAC byte-aligns to 3 header bytes -> `start_byte = 4 + 1 + 3 = 8`, `bs_dva = 0x100_010e_8008`,
   `bs_len = 35 - 8 = 27 = 0x1b`.)*

### 5.4 Static `VDEC` DMA Cache/QoS Hint Constants (`DMA_HINT[0..9]`) `[VERIFIED-HW]`

Ten 32-bit constants embedded in the `CMDBUF` stream (identical across all 4 codecs on `t8132`;
`0x14 = 20` matches `AVD` MCC DSID `+0x110_01cc`):

| Index | Constant | Role |
|---|---|---|
| `DMA_HINT[0]` | `0x0414_0014` | Read/VP scratch hint 0 (State 2) |
| `DMA_HINT[1]` | `0x0014_0014` | Read/VP scratch hint 1 (State 2) |
| `DMA_HINT[2]` | `0x0414_0014` | Line-buffer scratch hint 0 (State 4/5) |
| `DMA_HINT[3]` | `0x0414_0014` | Line-buffer scratch hint 1 (State 4/5) |
| `DMA_HINT[4]` | `0x0414_0014` | Colocated MV read/write hint (State 5 P/B only) |
| `DMA_HINT[5]` | `0x0007_0007` | Current DPB recon & SWR output QoS hint (State 4/5) |
| `DMA_HINT[6..9]` | `0x0007_0007` (×4) | Reference DPB read QoS hints (State 5 P/B only) |

### 5.5 Exact Bitfield Definitions of H.264 `CMDBUF[4]` Hardware Words `[VERIFIED-HW]`

#### A. Picture-Level Words (States 1, 2, 4, 5, 6)

| Word Name | Exact Bitfield Layout | Live `640x360` P-Frame Value |
|---|---|---|
| **`START_PIC`** | `0x2b00_0000 \| (first_slice << 9) \| ((fifo_slot & 0xf) << 4)` (`first_slice = 1` on slice 0 -> emits Picture Header; `0` on slices 1..N-1 -> jumps straight to Slice words) | `0x2b00_0200` (`slot=0, first=1`) |
| **`PIC_CFG`** | `0x2db0_0000` \| `(1 << 19)` [SWR NV12 out en] \| `(is_intra_only << 13)` [`1` if IDR or `num_refs==0` -> State 4/10; `0` -> State 5/6/11] \| `(write_recon_dpb << 12)` [`1` if `nal_ref_idc != 0` / stored in DPB] \| `0x2e0` (standard clear decode: `0x2a0 \| 0x40`) \| `((bit_depth_m8_mode) << 0..3)` (`0` for 8-bit 4:2:0) | `0x2db8_12e0` (P-frame); `0x2db8_32e0` (reference IDR; `0x2db8_22e0` if non-ref intra) |
| **`PIC_CFG2`** | Fixed `0x0100_0000` | `0x0100_0000` |
| **`PIC_DIM_PX`** | `((aligned_h - 1) << 16) \| (aligned_w - 1)` | `0x016f_027f` (`367 << 16 \| 639`) |
| **`PIC_CROP_OFF`** | `0x0000_0000` (non-zero only for sub-picture tile offsets) | `0x0000_0000` |
| **`PIC_DIM_8x8`** | `((aligned_h / 8 - 1) << 16) \| (aligned_w / 8 - 1)` (`((mb_h * 2 - 1) << 16) \| (mb_w * 2 - 1)`) | `0x002d_004f` (`45 << 16 \| 79`) |
| **`SPS_CFG`** | `((chroma_format_idc & 3) << 24)` \| `(separate_colour_plane << 23)` \| `((bit_depth_luma_m8 & 0xf) << 19)` \| `((bit_depth_chroma_m8 & 0xf) << 15)` \| `0x2800` [H.264 16x16 MB mode] \| `(transform_8x8_mode_flag << 7)` \| `(direct_8x8_inference_flag << 0)` | `0x0100_2881` (`4:2:0, 8b, t8x8=1, d8x8=1`) |
| **`SPS_PPS_FLAGS`** | `((nal_type != 5) << 21)` \| `(entropy_coding_mode_flag << 20)` [`1`=CABAC, `0`=CAVLC] \| `(constrained_intra_pred_flag << 19)` \| `(qpprime_y_zero_transform_bypass_flag << 18)` | `0x0030_0000` (non-IDR, CABAC) |
| **`CHROMA_QP_OFF`** | `((chroma_qp_index_offset & 0x1f) << 5) \| (second_chroma_qp_index_offset & 0x1f)` (5-bit signed two's complement each; if PPS has no `second_chroma_qp_index_offset`, repeat `chroma_qp_index_offset`) | `0x0000_0000` |
| **`OUTPUT_FMT`** | Fixed `0x0030_003a` (pitch-linear 8-bit NV12 via `SWR`) | `0x0030_003a` |
| **`TILE_OFFSET`** | `0x0000_0000` | `0x0000_0000` |
| **`OUTPUT_DIM_PX`** | `((aligned_h - 1) << 16) \| (aligned_w - 1)` (matches `PIC_DIM_PX`) | `0x016f_027f` |
| **`SCALING_FLAGS`** | `0x0000_0000` if default flat/standard matrices; if custom matrices present: `0x0100_0000 \| mask_4x4[5:0] \| (mask_8x8[5:0] << 6)` (for each set bit in `0..5`, emit 4× `u32` (16 bytes) for 4×4 lists, then for each set bit in `6..11`, emit 16× `u32` (64 bytes) for 8×8 lists in State 8) | `0x0000_0000` |
| **`REF_DPB_META[k]`** | `(((num_refs - 1) & 0xf) << 28)` \| `(1 << 24)` [valid] \| `(is_long_term << 17)` \| `(clamp(cur_poc - ref_poc[k], -32768, 32767) & 0x1ffff)` | `0x0100_0001` (`1` short-term ref, `poc_diff=1`) |

#### B. Slice-Level Words (States 9, 10, 11, 12)

| Word Name | Exact Bitfield Layout | Live `640x360` P-Frame Value |
|---|---|---|
| **`SLICE_BS_HI`** | `0x2d80_0000 \| ((cavlc_bit_offset & 7) << 15) \| ((bs_dva >> 32) & 0x3ff)` (`cavlc_bit_offset = 0` for CABAC) | `0x2d80_0100` |
| **`SLICE_BS_LO`** | `bs_dva as u32` (low 32 bits of slice VCL payload `SID 0` IOVA) | `0x010e_8008` |
| **`SLICE_BS_LEN`** | `bs_len_bytes` (remaining bytes of slice NAL starting at `bs_dva`) | `0x0000_001b` (`27` B) |
| **`SLICE_MB_POS`** | `0x2c00_0000 \| (((first_mb_in_slice / mb_w) & 0xfff) << 12) \| ((first_mb_in_slice % mb_w) & 0xfff)` | `0x2c00_0000` (`mb_x=0, mb_y=0`) |
| **`SLICE_QP`** | `0x2d90_0000 \| (((26 + pic_init_qp_minus26 + slice_qp_delta) & 0x7f) << 10)` | `0x2d90_6800` (`QP = 26`) |
| **`SLICE_DBF`** | `0x2da0_0000 \| ((dbf_idc == 0) << 17) \| ((dbf_idc != 1) << 16) \| ((beta_div2 & 0xf) << 12) \| ((alpha_c0_div2 & 0xf) << 8)` | `0x2da3_0000` (`dbf_idc=0, a=0, b=0`) |
| **`REF_LIST_L0[i]`** | `0x2dc0_0000 \| ((i & 0xf) << 4) \| (dpb_ref_idx & 0xf)` (`i = 0..=num_ref_l0_m1`, P/B slices only) | `0x2dc0_0000` (`L0[0] -> ref[0]`) |
| **`REF_LIST_L1[j]`** | `0x2dc0_0100 \| ((j & 0xf) << 4) \| (dpb_ref_idx & 0xf)` (`j = 0..=num_ref_l1_m1`, B slices only) | *(omitted on P-slice)* |
| **`WTPRED_HDR`** | `0x2dd0_0000 \| ((wp_mode & 3) << 6) \| ((luma_denom & 7) << 3) \| (chroma_denom & 7)` (P/B slices only; `wp_mode = weighted_pred_flag` for P, `weighted_bipred_idc` for B; for B implicit bipred `wp_mode == 2`, force low 6 bits to `0x2d` = `(5<<3)\|5`) | `0x2dd0_0000` (`wp_mode=0`) |
| **`WTPRED_PAIR`** | Only when `(P && wp_mode==1)` or `(B && wp_mode==1)`: for each flagged L0/L1 luma/Cb/Cr entry, emit pair `[0x2de0_0000 \| comp_list_base \| ((ref_idx & 0xf) << 9) \| (weight & 0x1ff), 0x2df0_0000 \| (offset & 0xffff)]` where `comp_list_base` = `0x4000` (L0 Y), `0x8000` (L0 Cb), `0xc000` (L0 Cr), `0x6000` (L1 Y), `0xa000` (L1 Cb), `0xe000` (L1 Cr) | *(omitted when `wp_mode==0`)* |
| **`PIC_MB_DIM`** | Two-word opcode emitted on **slice 0 only**: `[0x2a00_0000, ((mb_h - 1) << 12) \| (mb_w - 1)]` | `[0x2a00_0000, 0x0001_6027]` (`22<<12 \| 39`) |
| **`SLICE_CMD`** | `0x2d00_0000 \| (hw_slice_type << 16) \| (temporal_direct << 15) \| ((num_ref_l0_m1 & 0xf) << 11) \| ((num_ref_l1_m1 & 0xf) << 7) \| ((cabac_init_idc & 3) << 5) \| (b_l1_0_lt << 4)` where `hw_slice_type`: **`2` = I-slice**, **`1` = P-slice**, **`0` = B-slice** (`temporal_direct = (slice==B && !direct_spatial_mv_pred_flag)`). Bit `18` (`0x0004_0000`) is set on B slices only and means that `coloc_read.lo`, `coloc_read.hi` follow (§5.1) `[VERIFIED-HW]` | `0x2d01_0000` (P-slice, `l0_m1=0, cabac_init=0`) |
| **`END_OF_PIC`** | Fixed `0x2b00_0400` — emitted **after the last slice only** (commits frame decode!) | `0x2b00_0400` |

### 5.6 Exact Word-by-Word `CMDBUF[4]` Stream Order (IDR vs P/B) `[VERIFIED-HW]`

Push the following exact 32-bit words into `CMDBUF_DATA[4]` (`AVD_BASE + 0x110_001c`) using the
FIFO-space poll in §4.3:

1. **Stage 1 — Frame Start (`1` word):**
   - `[0]` `START_PIC` (`0x2b00_0200` for `slot = 0`, `first_slice = 1`)
2. **Stage 2 — Picture Header (`13` words):**
   - `[0..8]` `PIC_CFG`, `PIC_CFG2`, `PIC_DIM_PX`, `PIC_CROP_OFF`, `PIC_DIM_8x8`, `SPS_CFG`,
     `SPS_PPS_FLAGS`, `CHROMA_QP_OFF`, `OUTPUT_FMT`
   - `[9..10]` `DMA_HINT[0]` (`0x0414_0014`), `DMA_HINT[1]` (`0x0014_0014`)
   - `[11..12]` `scratch_pipe0_dva.lo`, `scratch_pipe0_dva.hi`
3. **Stage 4 (IDR / Intra-Only, `PIC_CFG[13] == 1`: `28` words) OR Stage 5 (P/B, `PIC_CFG[13] == 0`: `36` words):**
   - `[0..1]` `DMA_HINT[2]` (`0x0414_0014`), `DMA_HINT[3]` (`0x0414_0014`)
   - `[2..9]` `scratch_A.lo`, `scratch_A.hi`, `scratch_B.lo`, `scratch_B.hi`, `scratch_C.lo`,
     `scratch_C.hi`, `scratch_D.lo`, `scratch_D.hi`
   - `[10]` `DMA_HINT[5]` (`0x0007_0007`)
   - `[11..18]` `cur_y_hdr.lo`, `cur_y_hdr.hi`, `cur_y_data.lo`, `cur_y_data.hi`, `cur_uv_hdr.lo`,
     `cur_uv_hdr.hi`, `cur_uv_data.lo`, `cur_uv_data.hi`
   - `[19..24]` `out_y.lo`, `out_y.hi`, `out_y_stride`, `out_uv.lo`, `out_uv.hi`, `out_uv_stride`
   - `[25..26]` `TILE_OFFSET` (`0`), `OUTPUT_DIM_PX`
   - **If IDR / Intra-Only (`PIC_CFG[13] == 1`):**
     - `[27]` `SCALING_FLAGS` (`0` if default) -> jump to Stage 8 (if `SCALING_FLAGS[11:0] != 0`) else Stage 9.
   - **If P/B (`PIC_CFG[13] == 0`):**
     - `[27]` `DMA_HINT[4]` (`0x0414_0014`)
     - `[28..31]` `coloc_A.lo`, `coloc_A.hi`, `coloc_B.lo`, `coloc_B.hi` (the current picture's own store)
     - `[32..35]` `DMA_HINT[6..9]` (`0x0007_0007` × 4) -> proceed to Stage 6.
4. **Stage 6 — Reference DPB Slots (P/B only, `9 * N_refs + 1` words):**
   - For each active reference `k in 0..N_refs` (`1 <= N_refs <= 16`):
     - `REF_DPB_META[k]`, `ref[k].y_hdr.lo`, `ref[k].y_hdr.hi`, `ref[k].y_data.lo`, `ref[k].y_data.hi`,
       `ref[k].uv_hdr.lo`, `ref[k].uv_hdr.hi`, `ref[k].uv_data.lo`, `ref[k].uv_data.hi`
   - Followed by `1` word: `SCALING_FLAGS` (`0` if default).
5. **Stage 8 — Optional Custom Scaling Matrices (only when `SCALING_FLAGS & 0xfff != 0`):**
   - For `i in 0..6`: if `(SCALING_FLAGS >> i) & 1 != 0`, push `4` `u32` words (16 packed `u8` entries, raster/hardware order).
   - For `i in 0..6`: if `(SCALING_FLAGS >> (6 + i)) & 1 != 0`, push `16` `u32` words (64 packed `u8` entries).
6. **Stage 9 — Per-Slice Bitstream & Position (`4` words; repeated per slice, preceded by `0x2b00_0000 | (slot << 4)` for slices `1..N-1`):**
   - `SLICE_BS_HI`, `SLICE_BS_LO`, `SLICE_BS_LEN`, `SLICE_MB_POS`
7. **Stage 10 (IDR) OR Stage 11/12 (P/B) — Per-Slice Decode Command & Commit:**
   - `SLICE_QP`, `SLICE_DBF`
   - **If P/B picture (`PIC_CFG[13] == 0`):**
     - If `hw_slice_type != 2` (P or B slice): push `REF_LIST_L0[0..=num_ref_l0_m1]`.
     - If `hw_slice_type == 0` (B slice): push `REF_LIST_L1[0..=num_ref_l1_m1]`.
     - If `hw_slice_type != 2` (P or B slice): push `WTPRED_HDR`, and if explicit weights enabled,
       push all `WTPRED_PAIR` words.
   - **If `slice_idx == 0`:** push `0x2a00_0000`, then `((mb_h - 1) << 12) | (mb_w - 1)`.
   - Push **`SLICE_CMD`** (`0x2d0x_xxxx`).
   - **If `hw_slice_type == 0` (B slice):** push `coloc_read.lo`, `coloc_read.hi`, the `coloc_B` of this
     slice's `REF_LIST_L1[0]`. Every B slice of the picture carries its own pair.
   - **If last slice of picture:** push **`0x2b00_0400`** (`END_OF_PIC` / hardware commit!).

### 5.7 Live-Verified `640x360` H.264 P-Frame Golden Vector (`72` Words) `[VERIFIED-HW]`

Exact `CMDBUF[4]` word stream corresponding to our live `640x360` Frame 2 P-slice (`21 e2 08 7f cd 95 ...`)
decoded cleanly to pitch-linear NV12 (`nv12_sum = 43070402`) on owned `t8132` hardware:

```text
// Stage 1 (1 word):
[00] 0x2b000200                                 // START_PIC (slot=0, first_slice=1)

// Stage 2 (13 words):
[01] 0x2db812e0  [02] 0x01000000  [03] 0x016f027f  [04] 0x00000000
[05] 0x002d004f  [06] 0x01002881  [07] 0x00300000  [08] 0x00000000
[09] 0x0030003a  [10] 0x04140014  [11] 0x00140014
[12] scratch_pipe0.lo (0x01290000)  [13] 0x00000100

// Stage 5 (36 words — P-frame; for IDR use Stage 4: omit [41..49], emit SCALING_FLAGS at [41]):
[14] 0x04140014  [15] 0x04140014
[16] scratch_A.lo  [17] 0x100  [18] scratch_B.lo  [19] 0x100
[20] scratch_C.lo  [21] 0x100  [22] scratch_D.lo  [23] 0x100
[24] 0x00070007
[25] cur_y_hdr.lo  [26] 0x100  [27] cur_y_data.lo [28] 0x100
[29] cur_uv_hdr.lo [30] 0x100  [31] cur_uv_data.lo [32] 0x100
[33] out_y.lo      [34] 0x100  [35] 0x00000280   // stride = 640
[36] out_uv.lo     [37] 0x100  [38] 0x00000280   // stride = 640
[39] 0x00000000    [40] 0x016f027f               // TILE_OFFSET, OUTPUT_DIM_PX
[41] 0x04140014
[42] coloc_A.lo    [43] 0x100  [44] coloc_B.lo    [45] 0x100
[46] 0x00070007    [47] 0x00070007  [48] 0x00070007  [49] 0x00070007

// Stage 6 (10 words — 1 ref DPB slot + SCALING_FLAGS):
[50] 0x01000001                                 // 1 ref, valid=1, short-term, poc_diff=1
[51] ref0_y_hdr.lo [52] 0x100  [53] ref0_y_data.lo [54] 0x100
[55] ref0_uv_hdr.lo [56] 0x100 [57] ref0_uv_data.lo [58] 0x100
[59] 0x00000000                                 // SCALING_FLAGS = 0

// Stage 9 (4 words — Slice 0 bitstream):
[60] 0x2d800100    [61] 0x010e8008  [62] 0x0000001b  [63] 0x2c000000

// Stage 11 (8 words — P-slice decode & commit):
[64] 0x2d906800    [65] 0x2da30000  [66] 0x2dc00000  [67] 0x2dd00000
[68] 0x2a000000    [69] 0x00016027  [70] 0x2d010000  [71] 0x2b000400
```

*(For an IDR frame at `640x360`, change `[01]` to `0x2db8_32e0`, `[07]` to `0x0010_0000` (CABAC, IDR),
omit `[41..58]` (Stage 5 tail & Stage 6 refs), emit `[41] = 0x0000_0000` (`SCALING_FLAGS`), omit
`[66..67]` (`REF_LIST_L0` & `WTPRED_HDR`), and change `SLICE_CMD` to `0x2d02_0000` (I-slice) —
total `52` words.)*

**Unexplained in this vector `[UNKNOWN]`:** `REF_DPB_META` reads distance `1`, but the slice header
(`e2 08 7f`) carries `pic_order_cnt_lsb = 2` for every possible split of its 11 `frame_num` + POC bits,
and `frame_num = 1` puts the picture right after the IDR at POC `0`, a POC distance of `2`. The stock
driver may store half the POC distance, or another distance. P pictures decode pixel-exact with either
value. A B picture tells them apart only at a distance: scaling takes a ratio of two distances (§8.4.1.2.3),
so halving both changes nothing until one leaves `-128..127`. Gate D3's `b-far-temporal` (distances `24`
and `96`) would fail if the hardware doubled what it is given. It decodes pixel-exact, as does the same clip
with halves (`b-far-meta-half`), so full POC distances are right for B pictures `[VERIFIED-HW]`.

---

## 6. HEVC (`HVP0`, `ch = 0`) & AV1 (`OVP0`, `ch = 9`) Delta Specification `[VERIFIED-HW]`

Both HEVC and AV1 share the **exact same Direct-AP initialization (§3), VP-to-BE FIFO slot setup
(§4.2), FIFO-space polling (§4.3), `INT_STATUS[ch]` bit-2 completion ack, `DMA_HINT[0..9]`
constants (§5.4), compressed DPB recon format (§5.1), and pitch-linear NV12 `SWR` output (§5.2)**
as H.264. Key per-codec deltas observed on `t8132`:

### 6.1 HEVC (H.265) Delta (`HVP0`, `ch = 0`)

| Property | H.264 (`AVP0`, `ch = 4`) | HEVC (`HVP0`, `ch = 0`) |
|---|---|---|
| `CMDBUF` registers | `ch = 4` (`DATA +0x110_001c`, `INT +0x110_01a4`) | **`ch = 0`** (`DATA +0x110_000c`, `CAP +0x110_0044`, `USED +0x110_007c`, `CTRL +0x110_00b4`, `IEN +0x110_015c`, `INT +0x110_0194`) |
| `START_PIC` / `END_OF_PIC` | `0x2b00_0200` / `0x2b00_0400` | Identical (`0x2b00_0200` / `0x2b00_0400`) |
| `PIC_CFG` / `PIC_DIM_8x8` / `PIC_DIM_PX` | `0x2db8_12e0` / `0x002d_004f` / `0x016f_027f` | Identical (`0x2db8_12e0` / `0x002d_004f` / `0x016f_027f` for `640x368`) |
| `OUTPUT_FMT` | `0x0030_003a` | **`0x0030_0030`** (observed live for HEVC pitch-linear NV12; 8-bit 4:2:0) |
| `SPS_CFG` (HEVC) | `0x0100_2881` (16x16 MB) | **`0x0100_1190`** (observed live for 32x32 CTU, 8-bit 4:2:0, `min_cb/max_tb/depth` fields) + extra HEVC SPS/PPS feature word (`0x0022_1010`: SAO, AMP, strong-intra-smoothing, TMVP, PCM, scaling-list enables) |
| Tile & CTU geometry | `0x2a00_0000`, `((mb_h-1)<<12)\|(mb_w-1)` | `0x2a00_0000` + CTU grid (`ceil(W/ctu)`, `ceil(H/ctu)`) and tile column/row descriptors when `tiles_enabled_flag == 1` |
| Slice command words | `0x2d01_0000`, `0x2dc0_0000`, `0x2dd0_0000`, `0x2d90_6800`, `0x2da3_0000`, `0x2d80_0100` | Same `0x2d` opcode family (`0x2d01_0004`, `0x2dc0_0000`, `0x2dd0_006d`, `0x2d90_6800`, `0x2da5_00c0`, `0x2d80_0000 \| bs_hi`, `bs_lo`, `bs_len`, `0x2c00_xxxx` CTU addr); supports up to `8` active reference pictures (`REF_DPB_META[0..7]`) and `4` scaling-list sizes (`4x4`, `8x8`, `16x16`, `32x32` with DC coeffs) |
| Working / scratch buffers | `1` pipe + `4` line + `2` colocated | `1` pipe + `6` line/SAO/CTU scratch buffers (`16 KiB` each at `640x360`, scaling linearly with `ctu_w`) + colocated MV buffer (`16 KiB`–`2 MiB`) + compressed DPB recon slots (identical formula to §5.1) |

### 6.2 AV1 Delta (`OVP0`, `ch = 9`)

| Property | H.264 (`AVP0`, `ch = 4`) | AV1 (`OVP0`, `ch = 9`) |
|---|---|---|
| `CMDBUF` registers | `ch = 4` (`DATA +0x110_001c`, `INT +0x110_01a4`) | **`ch = 9`** (`DATA +0x110_0030`, `CAP +0x110_0068`, `USED +0x110_00a0`, `CTRL +0x110_00d8`, `IEN +0x110_0180`, `INT +0x110_01b8`) |
| `START_PIC` / `END_OF_PIC` | `0x2b00_0200` / `0x2b00_0400` | Identical (`0x2b00_0200` / `0x2b00_0400`) |
| `PIC_CFG` / `PIC_CFG2` | `0x2db8_32e0` / `0x0100_0000` | **`0x2db8_32e0`** (keyframe) / **`0x0300_0000`** (`PIC_CFG2` codec tag `3`) |
| Frame Header & Coding Tools | Single `SPS_PPS_FLAGS` word | Extended AV1 frame descriptor covering superblock size (`64x64` / `128x128`), CDF probability-table buffer DVA (`prob_buf`), segmentation map buffer, CDEF / Loop Restoration (`LR` block `+0x110_4700`) filter params, global motion / warped-motion params, and film-grain params (`LR` & `SWR` write pitch-linear NV12 output) |
| Reference DPB Slots | Up to `16` H.264 refs | AV1 `7` reference slots (`LAST`, `LAST2`, `LAST3`, `GOLDEN`, `BWDREF`, `ALTREF2`, `ALTREF`) with per-ref scaling factors (`0x0001_0000` = 1:1) |
| Bitstream Input | Per-slice raw VCL RBSP | Per-tile OBU tile-data DVA + byte length table (multiple tiles per frame; `OVP0..2` supports up to 3 parallel tile pipes) |
| Working Buffers (`64x64` live) | `7` scratch/coloc buffers | `15` scratch/CDF/seg/CDEF/LR line buffers (`16 KiB` each at `64x64`; scales with superblock width) + compressed DPB recon + pitch-linear NV12 output |

---

## 7. Bring-Up Implementation Order Recommendation (Stage-B)

1. **Step 1 — Direct-AP `AVD` Init & Register Readback:** Power `AVD_SYS` (`0x3_8070_0580`), reset
   `ARST 0x9d`, init `dart-avd` `SID 0`, wake `+0x000_0104/+0x000_0108`, read
   `AVD_VERSION == 0x0004_0010` and `AVD_CAPS == 0x000f_3144`, execute §3 Phases A–E (with M3 held
   at `+0x10a_8008 = 0xe`), and verify `R32 +0x110_03b8 == 0` (`MCTL_STATUS`).
2. **Step 2 — Single-Frame H.264 IDR Proof (`52` words on `CMDBUF[4]`):** Map `dart-avd` `SID 0`
   buffers (§5.1), submit a known `640x360` H.264 IDR frame (e.g., from `AVE` bare-metal output or
   synthetic color-bar stream), poll `INT_STATUS[4]` (`+0x110_01a4`) bit `2`, and verify exact
   pitch-linear NV12 luma/chroma planes.
3. **Step 3 — Multi-Frame H.264 DPB (`I + P + B`, CABAC & CAVLC, up to 4K):** Wire ring-managed
   compressed DPB recon slots (`max_refs + 1`), Exp-Golomb SPS/PPS/slice-header parser, `REF_LIST_L0/L1`,
   and `VideoStreamDecoder` integration (feeding decoded NV12 directly into `SCALER0` or GPU NV12
   sampler).
4. **Step 4 — HEVC (`HVP0`, `ch = 0`) & AV1 (`OVP0`, `ch = 9`) Extensions:** Reuse the exact same
   Direct-AP `AVD` init, `dart-avd` `SID 0` pool, compressed DPB allocator, and pitch-linear NV12
   output path, adding only the `HVP0` / `OVP0` header/slice/tile word encoders (§6).

---

## 8. Verified Bare-Metal Direct-AP Stage-B Silicon Telemetry (`t8132`) `[VERIFIED-HW]`

Verified end-to-end on owned `t8132` bare-metal hardware in Stage-2 EL1 with Cortex-M3 held
permanently in reset (`+0x10a_8008 = 0xe`), zero Cortex-M3 firmware, zero `APIODMA 5.0`, and only
`dart-avd` `SID 0` active:

- **Init & Identity:** `AVD_VERSION = 0x0004_0010`, `AVD_CAPS = 0x000f_3144`, `MCTL_STATUS = 0x0`
  (idle), `CMDBUF_CAP[4]` (`AVP0`) = `0x80` (`128` words), `CMDBUF_CAP[13]` (`MCTL`) = `0x80`,
  `0` MMIO faults, `0` SErrors.
- **Standalone CAVLC Baseline (`128x96`, IDR + P1 + P2):** `28 us` / `32 us` / `32 us` per frame;
  100% byte-exact Y and UV CRC-32 match against a software H.264 reference decoder across all 3
  frames (`0` `dart-avd` faults).
- **Live `1920x1080` High-Profile CABAC (`SCALER0 + AVE -> AVD v4` Loopback, 4 frames, default
  boot clocks):** `1,271 us` (IDR) / `558 us` / `547 us` / `547 us` (`730 us` average = `~1,368 FPS`,
  `~1,828 FPS` steady-state P-frames); exact limited-range BT.709 NV12 luma and chroma bars directly
  from `SWR`, simultaneous `SCALER0 + AVE + AVD` coexistence, `0` `dart-avd`/`dart-ave`/`dart-scaler`
  faults, `0` SErrors, clean AXI drain & `AVD_SYS` power-down.
  A later run of the same gate averaged `488 us` per frame (`850 us` IDR, `366-372 us` P).
- **B picture (`128x96`, CABAC, spatial direct, non-reference):** `47 us`, pixel-exact with `SLICE_CMD`
  bit `18` and the colocated address after it. Hang recovery by power cycle succeeded on the first attempt
  every time in that run, with no SError.
