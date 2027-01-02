# Rockchip RK3566 RKNPU2 (`0xfde4_0000`) and IOMMUv2 (`0xfde4_b000`) Hardware Interface & Provenance Card

- **Target ID / Silicon:** `rockchip,rk3568-rknpu` / `rockchip,iommu-v2` on RK3566 (`pollen,microduck-face-board-v1`)
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). Contains unprotectable hardware interface facts only (MMIO bases, register offsets, bitfields, clock/power/reset bindings, bus ordering, and safety invariants); zero third-party code, comments, or non-trivial vendor tables.
- **Permitted Sources:** Flattened Device Tree and read-only stock runtime telemetry from an owned MicroDuck Face Board V1.0 robot; Rockchip RK3568 TRM V1.1 (Part 1 and Part 2, which cover RK3566); published NVDLA-lineage public hardware documentation (`[COMMUNITY-RE]`); and repository SoC maps ([rk3566-soc-io-map.md](../../os/docs/hw/rk3566/rk3566-soc-io-map.md), [microduck-face-board-v1.md](../../os/docs/hw/rk3566/microduck-face-board-v1.md), [rk3566-csi-gc2093.md](../../os/docs/hw/rk3566/rk3566-csi-gc2093.md)).

## Evidence Marks and Firmware Boundary

| Mark | Meaning in this card |
| --- | --- |
| `[DT-VERIFIED]` | Directly observed in the flattened Device Tree installed on the owned RK3566 robot. |
| `[VERIFIED-HW]` | Directly reported by read-only queries on the running stock system of that owned robot, or by the log of a MakepadOS trial boot on it where the text says so. |
| `[TRM]` | Published Rockchip RK3568 Technical Reference Manual V1.1 (covering RK3566). |
| `[COMMUNITY-RE]` | Unprotectable hardware register/block facts documented by public open-source hardware descriptions of the RK3568/RK3588 NVDLA-derived RKNPU2 silicon. |
| `[PROVISIONAL]` | Derived or single-source hardware detail requiring on-device readback before a driver relies on it. |
| `[UNKNOWN]` | Not yet established from a permitted source; never fill with a guess. |

**VERIFY ON HARDWARE** marks any register offset, bit index, or reset state that must be confirmed by live readback on the owned robot before Stage B writes to it.

### Zero Vendor Firmware / Runtime Redistribution Boundary

- The RK3566 RKNPU2 executes register-command (`regcmd`) DMA streams directly in fixed-function hardware and **requires no proprietary on-chip firmware blob** `[COMMUNITY-RE]`.
- The stock Linux system ships Rockchip's proprietary userspace runtime (`librknnrt` v2.3.2 `[VERIFIED-HW]`) and compiled `.rknn` model files. **No Rockchip runtime binaries, `.rknn` blobs, or vendor Device Tree blobs are ever committed, bundled, or redistributed.** Stage B generates original `regcmd` streams directly from weights supplied on the owner's system.

---

## 1. Verified SoC Integration on the MicroDuck Face Board V1.0 (`RK3566`)

### 1.1 MMIO Apertures, Interrupts, QoS & Shared Resources

| Block | Compatible | Physical Base | Size | Interrupt (GICv3) | Power Domain | Evidence |
| --- | --- | --- | --- | --- | --- | --- |
| **RKNPU2 core** | `rockchip,rk3568-rknpu`, `rockchip,rknpu` | `0xfde4_0000` | `0x10000` (64 KiB) | SPI `151` (`0x97`), INTID `183`, level-high | `PD_NPU` (DT ID `6`) | `[DT-VERIFIED]` |
| **NPU IOMMUv2** | `rockchip,iommu-v2` | `0xfde4_b000` | `0x40` (64 B) | SPI `151` (`0x97`), INTID `183`, level-high (`rknpu_mmu`) | `PD_NPU` (DT ID `6`) | `[DT-VERIFIED]` |
| **NPU QoS** | `rockchip,rk3568-qos`, `syscon` | `0xfe18_0000` | `0x20` (32 B) | none | `PD_NPU` (`pm_qos`) | `[DT-VERIFIED]` |
| **SCMI mailbox** | `arm,scmi-smc` (`0x8200_0010`) | `0x0010_f000` (shmem) | `0x100` (256 B) | none (SMC call) | Always on (BL31) | `[DT-VERIFIED]` |

Key integration invariants:
- **Nested IOMMU window:** `iommu@fde4b000` sits inside the NPU's 64 KiB aperture at offset `+0xb000` (`0xfde4_b000..0xfde4_b03f`) `[DT-VERIFIED]`. Map the full `0xfde4_0000..0xfde4_ffff` window as `Device-nGnRnE` (as part of the `0xfc00_0000..0xfe8d_ffff` peripheral aperture in `rk3566-soc-io-map.md`).
- **Shared GICv3 IRQ:** The NPU core and its IOMMUv2 share **SPI 151 (INTID 183, level-high)** `[DT-VERIFIED]`. Every ISR invocation must inspect both `MMU_INT_STATUS` (`0xfde4_b020`) and `PC_INTERRUPT_STATUS` (`0xfde4_0028`).
- **32-bit DMA headroom:** All DRAM on the 1 GiB board resides below `0x4000_0000` (`< 4 GiB`), fitting cleanly within 32-bit DMA and IOMMU DTE addressing `[DT-VERIFIED]` `[TRM]`.

### 1.2 Power Domain (`PD_NPU`), Regulator Supply & OPP Table

**Power rail (`rknpu-supply`):** Supplied by **RK809 `DCDC_REG4`** (`vdd_npu`, on I2C0 `0x20`) `[DT-VERIFIED]`:
- Marked `regulator-always-on` and `regulator-boot-on` `[DT-VERIFIED]`.
- Boot-initialized voltage: **`900,000 uV` (0.90 V)**; hardware bounds `500,000 .. 1,350,000 uV`; ramp delay `6,001 uV/us` `[DT-VERIFIED]`.
- Read-only stock regulator telemetry confirms `vdd_npu = 900,000 uV`, state `enabled`, and `available_frequencies = 200..900 MHz` `[VERIFIED-HW]`. A rate being listed as available does not show that 0.90 V carries it on L0 silicon (see the OPP table): **the bare-metal bring-up cap stays at `<= 600 MHz`**.
- Per `microduck-face-board-v1.md`, **I2C0 is read-only during initial bring-up** (it also powers CPU, logic, and DRAM). Do not reprogram RK809 `DCDC_REG4` in early bring-up.

**PMU power domain (`PD_NPU`, DT ID `6`, PMU base `0xfdd9_0000`):**
All PMU software control registers use Rockchip write-masked writes (`bits [31:16]` = write-enable mask for `bits [15:0]`, matching `os/kernel/src/arch/arm64/board/rk3566/cru.rs::hiword`).

| PMU Register | Offset | `PD_NPU` Bit | Polarity / Meaning | Status |
| --- | --- | --- | --- | --- |
| `PMU_BUS_IDLE_SFTCON0` | `0x50` | **Bit `2`** | `1` requests NPU BIU bus idle, `0` releases | `[PROVISIONAL]` **VERIFY ON HARDWARE** (bit index from the [eighth trial boot](#first-look-from-makepados-reads-only); GPU is then bit `1`) |
| `PMU_BUS_IDLE_ACK` | `0x60` | **Bit `2`** | `1` idle acknowledged, `0` active | `[PROVISIONAL]` **VERIFY ON HARDWARE** |
| `PMU_BUS_IDLE_ST` | `0x68` | **Bit `2`** | `1` bus idle, `0` bus active | `[PROVISIONAL]` **VERIFY ON HARDWARE** |
| `PMU_PWR_DWN_ST` | `0x98` | **Bit `1`** | `0` powered on, `1` powered off | `[TRM]` (cross-checked with `rk3566-soc-io-map.md` `GPU=0, NPU=1, ..., VI=6, PIPE=8, CENTER=9`) |
| `PMU_PWR_GATE_SFTCON` | `0xa0` | **Bit `1`** | `0` power on, `1` power gate off | `[TRM]` **VERIFY ON HARDWARE** before writing. **Never set bit `9` (`CENTER`).** |

**OPP table (`//npu-opp-table`, `[DT-VERIFIED]` / `[VERIFIED-HW]`):**
The Device Tree defines `rockchip,max-volt = 1.00 V` and `rockchip,init-freq = 900 MHz` (900,000 kHz). Stock runtime telemetry confirms `200..900 MHz` active OPPs and `900 MHz` current frequency (`1000 MHz` is `status = "disabled"` in the DT) `[DT-VERIFIED]` `[VERIFIED-HW]`.

| Frequency (Hz) | Nominal `opp-microvolt` (L0) | PVTM Bin L1 / L2 / L3 | Safe at Boot `vdd_npu = 0.90 V`? | Status |
| ---: | ---: | --- | --- | --- |
| `200,000,000` | `850 mV` | `850 mV` | Yes (50 mV margin) | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `297,000,000` *(node `opp-300000000`)* | `850 mV` | `850 mV` | Yes (50 mV margin) | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `400,000,000` | `850 mV` | `850 mV` | Yes (50 mV margin) | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `600,000,000` *(DT `assigned-clock-rates`)* | `850 mV` | `850 mV` | **Yes (recommended bring-up ceiling)** | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `700,000,000` | `875 mV` | `850 / 850 / 850 mV` | Yes (25 mV L0 margin) | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `800,000,000` | `925 mV` | `900 / 875 / 850 mV` | **No** (exceeds 0.90 V at L0) | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `900,000,000` *(stock active rate)* | `975 mV` | `950 / 925 / 900 mV` | **No** (requires PMIC voltage raise or PVTM L3 proof) | `[DT-VERIFIED]` `[VERIFIED-HW]` |
| `1,000,000,000` | `1000 mV` | `975 / 950 / 925 mV` | **Disabled in DT** — do not use | `[DT-VERIFIED]` |

> **Voltage safety rule:** Until a verified `vdd_npu` voltage control path exists (via RK809 or SCMI), cap the NPU core clock at **`<= 600 MHz`** (the DT `assigned-clock-rates` default) so worst-case L0 silicon always stays below the `0.90 V` boot rail. Note the DT also specifies `rockchip,low-temp = 0` (+50 mV below 0 °C) and `mbist-vmin` OTP trims (`825 / 900 / 950 mV`).

### 1.3 CRU Clocks & Soft Resets (Cross-Checked Against `rk3566-soc-io-map.md` & `cru.rs`)

CRU base is `0xfdd2_0000` (`cru.rs::CRU`). All select, gate, and reset registers use `hiword(mask, value)`. Gate bit `1` stops a clock (`0` runs); reset bit `1` holds a block in reset (`0` releases).

**Device Tree clock and reset bindings `[DT-VERIFIED]`:**
- `npu@fde40000` clocks: `scmi_clk = <&scmi_clk 2>` (BL31 SCMI clock protocol `0x14`, ID `2`), `clk = <&cru 0x23>` (assigned `600 MHz`), `aclk = <&cru 0x28>`, `hclk = <&cru 0x29>`.
- `iommu@fde4b000` clocks: `aclk = <&cru 0x28>`, `iface = <&cru 0x29>`.
- `power-domain@6` (`PD_NPU`) clocks: `<&cru 0x27>`, `<&cru 0x25>`, `<&cru 0x26>` (NPU BIU bus clocks).
- `npu@fde40000` resets: `srst_a = <&cru 0x2b>` (43), `srst_h = <&cru 0x2c>` (44).

**CRU register mapping (consistent with `CRU+0x100+4n`, `CRU+0x300+4n`, `CRU+0x400+4n` in `rk3566-soc-io-map.md`):**

| Function | CRU Offset | Register Name | Bits | Meaning | Status |
| --- | --- | --- | --- | --- | --- |
| **Reset (`srst_a`, `0x2b`)** | `CRU + 0x408` | `CRU_SOFTRST_CON02` | **Bit `11`** | `aresetn_npu` (AXI / core soft reset). Matches `0x400 + 4*(43/16)`, bit `43%16` (`43 = 32 + 11`). | `[TRM]` `[DT-VERIFIED]` |
| **Reset (`srst_h`, `0x2c`)** | `CRU + 0x408` | `CRU_SOFTRST_CON02` | **Bit `12`** | `hresetn_npu` (AHB / register interface soft reset). Matches `44 = 32 + 12`. | `[TRM]` `[DT-VERIFIED]` |
| **BIU Resets** | `CRU + 0x408` | `CRU_SOFTRST_CON02` | Bits `8, 9, 10` | `aresetn_npu_biu`, `hresetn_npu_biu`, `presetn_npu_biu`. Leave released during normal NPU soft reset. | `[TRM]` |
| **PVTM/PVTPLL Resets** | `CRU + 0x408` | `CRU_SOFTRST_CON02` | Bits `13..15` | `presetn_npu_pvtm`, `resetn_npu_pvtm`, `resetn_npu_pvtpll`. Do not assert unless managing PVTPLL. | `[TRM]` |
| **Clock Gates (`aclk`/`hclk`)** | `CRU + 0x30c` | `CRU_CLKGATE_CON03` | **Bit `7` (`aclk_npu`), Bit `8` (`hclk_npu`)** | Main NPU & IOMMUv2 AXI (`0x28`) and AHB (`0x29`) clock gates (`0` = enabled). | `[TRM]` **VERIFY ON HARDWARE** |
| **BIU / Pre Clock Gates** | `CRU + 0x30c` *(or `0x310`)* | `CRU_CLKGATE_CON03` / `CON04` | Bits `0..6` | `clk_npu_src` (0), `clk_npu_np5` (1), `hclk_npu_pre` (2), `pclk_npu_pre` (3), `aclk_npu_biu` (4), `hclk_npu_biu` (5), `pclk_npu_biu` (6). | `[PROVISIONAL]` **VERIFY ON HARDWARE** (confirm whether bits `0..4` sit in `0x30c` or `0x310`) |
| **Core Clock Mux (`clk`, `0x23`)** | `CRU + 0x11c` | `CRU_CLKSEL_CON07` | `[15]`, `[8]`, `[7]`, lower mux/div | `[15]` `clk_npu_pre_mux_sel` (`0` CRU pre, `1` PVTPLL); `[8]` `clk_npu_pre_ndft_sel`; `[7]` `clk_npu_np5_sel`; lower parent/divider fields `[UNKNOWN]`. | `[TRM]` / `[PROVISIONAL]` **VERIFY ON HARDWARE** |
| **Bus Clock Dividers** | `CRU + 0x120` | `CRU_CLKSEL_CON08` | `[3:0]` `hclk_npu_pre_div`, `[7:4]` `pclk_npu_pre_div` | Divider = `div_con + 1`. | `[TRM]` **VERIFY ON HARDWARE** |

> **Integration note for `cru.rs`:** `os/kernel/src/arch/arm64/board/rk3566/cru.rs` currently models `Uart`, `I2c`, `Sdmmc`, `Gpio`, `Usb3`, `Usb2Hosts`, `Watchdog`, `Pwm2`, and `Tsadc` (plus `check_pipe` on `PMU`). Adding `Block::Npu` in Stage B fits the exact `Bits`/`Lines` pattern (`resets = bits(CRU + 0x408, 0b11 << 11)` and `check_npu` reading `PMU + 0x98`/`0xa0` bit 1 and bus idle) once Gate 0 confirms the gate register (`0x30c` vs `0x310`) and `PMU_BUS_IDLE` bit on hardware.

---

## 2. NPU Hardware Pipeline Blocks & Address Map

### 2.1 Silicon Profile (`RK3566` / `RK3568` RKNPU2)

| Parameter | Fact | Status |
| --- | --- | --- |
| Core count | **1** NVDLA-derived RKNPU2 core (single core, unlike RK3588's 3 cores) | `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| Peak throughput | Up to **~0.8–1.0 TOPS** INT8 (scales linearly with core clock: ~0.6 TOPS @ 600 MHz, ~0.9 TOPS @ 900 MHz) | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| Numeric formats | **INT8**, INT16, **FP16**, BFP16 (INT8 gives peak MAC rate) | `[COMMUNITY-RE]` |
| On-chip SRAM (`CBUF`) | Partitioned Convolution Buffer SRAM (~256 KiB class; exact bank count/size on RK3566 to confirm) | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| Execution model | Fixed-function pipeline driven by DMA-fetched 64-bit register-command (`regcmd`) streams executed by the `PC` block; no programmable scalar/vector shader ISA | `[COMMUNITY-RE]` |

### 2.2 Sub-Block MMIO Address Map (Base `0xfde4_0000`, 64 KiB)

| Offset Range | Block | NVDLA Lineage Equivalent | Functional Role | Status |
| --- | --- | --- | --- | --- |
| `0x0000 – 0x0fff` | **PC** (Program / Command Processor) | *(Rockchip custom addition)* | Fetches 64-bit `regcmd` packets over DMA, sequences sub-block writes, manages task batching and completion/error interrupts | `[COMMUNITY-RE]` |
| `0x1000 – 0x1fff` | **CNA** (Convolution Network Accelerator) | `CDMA` + `CSC` | Loads input feature maps and weight tiles from DRAM into on-chip `CBUF` SRAM and streams them into `CORE` | `[COMMUNITY-RE]` |
| `0x2000 – 0x2fff` | *(Reserved / CBUF / Auxiliary)* | — | Unconfirmed on RK3566; do not touch without hardware probe | `[UNKNOWN]` |
| `0x3000 – 0x3fff` | **CORE** (MAC Array & Accumulator) | `CMAC` + `CACC` | Executes INT8/INT16/FP16 multiply-accumulate array operations, clock gating, accumulation, and clipping | `[COMMUNITY-RE]` |
| `0x4000 – 0x4fff` | **DPU** (Data Processing Unit) | `SDP` | Post-MAC single-data-path pipeline: bias add (BS), batch-norm/scale (BN), element-wise ops (EW), requantization, and LUT nonlinear activations (ReLU/SiLU/Sigmoid/etc.) | `[COMMUNITY-RE]` |
| `0x5000 – 0x5fff` | **DPU_RDMA** | `SDP_RDMA` | Read DMA engine feeding bias, scale, or element-wise second operands from DRAM into `DPU` | `[COMMUNITY-RE]` |
| `0x6000 – 0x6fff` | **PPU** (Planar Pooling Unit) | `PDP` | 2D planar pooling engine (max/average pooling, stride/padding) fed on-the-fly from `DPU` or via `PPU_RDMA` | `[COMMUNITY-RE]` |
| `0x7000 – 0x7fff` | **PPU_RDMA** | `PDP_RDMA` | Read DMA engine feeding DRAM feature maps directly into `PPU` for standalone pooling passes | `[COMMUNITY-RE]` |
| `0x8000 – 0xafff` | *(Reserved / Aux DMA)* | — | Unconfirmed on RK3566 (`DDMA`/`SDMA` layout differs by generation); do not touch | `[UNKNOWN]` |
| **`0xb000 – 0xb03f`** | **IOMMUv2** (`iommu@fde4b000`) | Rockchip SysMMU v2 | 2-level 4 KiB IOVA->PA translation and DMA fault containment for all NPU AXI masters | `[DT-VERIFIED]` `[TRM]` |
| `0xb040 – 0xffff` | *(Unmapped / Reserved)* | — | Do not access | `[UNKNOWN]` |

### 2.3 PC (Command Processor) Top-Level Registers (`0xfde4_0000`)

All PC registers are 32-bit little-endian MMIO accesses `[COMMUNITY-RE]`:

| Offset | Register | Role | Status |
| --- | --- | --- | --- |
| `0x0000` | `PC_VERSION` | Hardware IP identifier / architecture version (first safe read-only probe target) | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |
| `0x0004` | `PC_VERSION_NUM` | Hardware minor/patch revision number | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |
| `0x0008` | `PC_OPERATION_ENABLE` | Operation enable / kickoff (`bit 0` triggers PC fetch/execution of programmed task) | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |
| `0x0010` | `PC_BASE_ADDRESS` | Base address (IOVA when IOMMU enabled, PA when bypassed) of the 64-bit `regcmd` buffer (aligned; exact low mode bits `[3:0]` to verify) | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |
| `0x0014` | `PC_REGISTER_AMOUNTS` | Count of `regcmd` entries to fetch (`pc_data_amount_scale = 1` on RK3568/RK3566, vs `2` on RK3588; exact `N` vs `N - 1` encoding to verify) | `[COMMUNITY-RE]` `[PROVISIONAL]` **VERIFY ON HARDWARE** |
| `0x0020` | `PC_INTERRUPT_MASK` | Interrupt enable/mask register for NPU completion and error events (polarity & bit positions to verify) | `[COMMUNITY-RE]` `[UNKNOWN]` |
| `0x0024` | `PC_INTERRUPT_CLEAR` | Write-1-to-clear interrupt acknowledge register | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |
| `0x0028` | `PC_INTERRUPT_STATUS` | Masked pending interrupt status | `[PROVISIONAL]` **VERIFY ON HARDWARE** |
| `0x002c` | `PC_INTERRUPT_RAW_STATUS` | Unmasked raw interrupt status | `[PROVISIONAL]` **VERIFY ON HARDWARE** |
| `0x0030` | `PC_TASK_CON` | Task batch control (task count `TASK_NUMBER`, counter clear, ping-pong/chained mode) | `[COMMUNITY-RE]` `[UNKNOWN]` |
| `0x0034` | `PC_TASK_DMA_BASE_ADDR` | DMA base address for multi-task / chained task submission | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |
| `0x003c` | `PC_TASK_STATUS` | Real-time active/finished task counter and sequencer busy state | `[COMMUNITY-RE]` **VERIFY ON HARDWARE** |

**64-bit `regcmd` DMA packet layout `[COMMUNITY-RE]` `[PROVISIONAL]`:**
- Each command in the `PC_BASE_ADDRESS` buffer is one 64-bit little-endian word:
  - `bits [63:48]`: target block enable / selector mask (`PC`, `CNA`, `CORE`, `DPU`, `DPU_RDMA`, `PPU`, `PPU_RDMA`) — exact RK3566 selector bit positions are `[UNKNOWN]` (verify before emitting streams).
  - `bits [47:16]`: 32-bit register data value to write.
  - `bits [15:0]`: register offset within the NPU register space (e.g. `0x1xxx`, `0x3xxx`, `0x4xxx`, `0x6xxx`).
- Chained tasks terminate each task's command stream with trailer entries writing `PC_BASE_ADDRESS`, `PC_REGISTER_AMOUNTS`, and `PC_OPERATION_ENABLE` to launch the next stage or signal final completion `[COMMUNITY-RE]`.

### 2.4 Rockchip IOMMUv2 Register & Page-Table Map (`0xfde4_b000`, Size `0x40`)

Same Rockchip SysMMU v2 register model documented for VICAP in `rk3566-csi-gc2093.md` (`0xfdfe_0800`), extended with 40-bit physical address packing in v2 `[TRM]` `[COMMUNITY-RE]`:

| Offset | Register | Fields / Values | Status |
| --- | --- | --- | --- |
| `0x00` | `MMU_DTE_ADDR` | 4 KiB-aligned physical base address of L1 Directory Table (must be `< 4 GiB`) | `[TRM]` |
| `0x04` | `MMU_STATUS` | `bit 0` `PAGING_ENABLED`; `bit 1` `PAGE_FAULT_ACTIVE`; `bit 2` `STALL_ACTIVE`; `bit 3` `IDLE`; `bit 4` `REPLAY_BUFFER_EMPTY`; `bit 5` `PAGE_FAULT_IS_WRITE` `[PROVISIONAL]`; `[10:6]` fault bus ID `[PROVISIONAL]` | `[TRM]` / `[PROVISIONAL]` |
| `0x08` | `MMU_COMMAND` | `0` Enable paging; `1` Disable paging; `2` Enable stall; `3` Disable stall; `4` Zap cache (flush IOTLB); `5` Page fault done; `6` Force reset | `[TRM]` |
| `0x0c` | `MMU_PAGE_FAULT_ADDR` | 32-bit faulting IOVA captured on page fault | `[TRM]` |
| `0x10` | `MMU_ZAP_ONE_LINE` | Write 4 KiB-aligned IOVA to invalidate one IOTLB entry | `[TRM]` |
| `0x14` | `MMU_INT_RAWSTAT` | `bit 0` page fault; `bit 1` read/write bus error | `[TRM]` |
| `0x18` | `MMU_INT_CLEAR` | Write-1-to-clear (`bit 0` page fault, `bit 1` bus error) | `[TRM]` |
| `0x1c` | `MMU_INT_MASK` | Interrupt enable mask (`bit 0` page fault, `bit 1` bus error) | `[TRM]` |
| `0x20` | `MMU_INT_STATUS` | Masked pending interrupts (`RAWSTAT & MASK`) | `[TRM]` |
| `0x24` | `MMU_AUTO_GATING` | `bit 0` dynamic clock gating enable | `[TRM]` |

**2-level 4 KiB page table (`rockchip,iommu-v2`, `[TRM]` `[PROVISIONAL]`):**
- **IOVA split (32-bit):** `IOVA[31:22]` indexes a 4 KiB L1 Directory Table (1,024 × 32-bit DTEs); `IOVA[21:12]` indexes a 4 KiB L2 Page Table (1,024 × 32-bit PTEs); `IOVA[11:0]` is the 4 KiB byte offset.
- **40-bit PA encoding (v2):** Both DTE and PTE store `PA[31:12]` in entry `bits [31:12]` and pack `PA[39:32]` into `bits [11:4]` (`PA[35:32]` and `PA[39:36]` across the two nibbles). On this 1 GiB board (`PA < 0x4000_0000`), `PA[39:32]` is always `0`.
- **Entry flags (`bits [3:0]`):** `[PROVISIONAL]` `bit 0` present/valid; PTE `bit 1` read permission, `bit 2` write permission (exact v2 DTE/PTE flag bit positions and whether read/write bits are active-high must be **VERIFIED ON HARDWARE** via a contained single-page fault test before relying on read-only protection).
- **Identity-bypass mode:** After reset, `MMU_STATUS[0] == 0` (paging disabled) and NPU AXI transactions pass physical addresses straight through. Because all board DRAM lies below `0x4000_0000`, physically contiguous DMA buffers work in bypass mode, **but any malformed `regcmd` DMA pointer can silently overwrite kernel memory**. During Stage-B bring-up, prefer **IOMMU paging ON** with only the active `regcmd`, weight, input, scratch, and output pages mapped (unmapped guard pages around every tensor).

---

## 3. Bare-Metal Initialization, Task Submission, Fault Recovery & Power-Down

All DMA memory ordering rules from `rk3566-soc-io-map.md#dma-ordering` apply strictly: map NPU DMA buffers Normal Non-Cacheable (or clean/invalidate cacheable aliases on 64-byte boundaries with zero shared cache lines), issue `dsb sy` after writing `regcmd`/input buffers and before ringing the doorbell, and issue `dsb osh` after confirming completion before CPU reads output tensors.

### 3.1 Cold Bring-Up Sequence

1. **Check voltage & clock bounds (read-only):** Confirm `vdd_npu` has not been lowered below its `0.90 V` boot default. Do not raise the NPU core clock above `600 MHz` without verified PMIC/SCMI voltage scaling.
2. **Verify / enable `PD_NPU`:**
   - Read `PMU + 0x98` (`PMU_PWR_DWN_ST`) and `PMU + 0xa0` (`PMU_PWR_GATE_SFTCON`), bit `1`.
   - For first bring-up (matching `cru.rs::check_pipe`), **fail closed** if `PD_NPU` is off or its bus is idle, rather than writing `PMU + 0xa0` before Gate 0 confirms the bus-idle bit index.
   - Once Gate 0 verifies the `PMU_BUS_IDLE` bit: clear gate bit `1` in `PMU + 0xa0` (never modifying bit `9` `CENTER`), poll `PMU + 0x98` bit `1 == 0` (bounded timeout, e.g. 1 ms), clear the `PD_NPU` idle bit in `PMU + 0x50`, and poll `PMU + 0x60` and `PMU + 0x68` until both read `0`.
3. **Enable CRU clocks:** Clear the NPU gate bits (`aclk_npu`, `hclk_npu`, and BIU/pre gates once confirmed at Gate 0) in `CRU_CLKGATE_CON03` (`CRU + 0x30c`, and `0x310` if applicable). Read back to verify `0`. Confirm `CRU_CLKSEL_CON07`/`08` leaves the core clock `<= 600 MHz`.
4. **Reset the NPU core & register interface:** Assert `srst_a` and `srst_h` together (`CRU + 0x408`, `hiword(0b11 << 11, 0b11 << 11)`), wait `>= 10 us`, release (`hiword(0b11 << 11, 0)`), wait `>= 10 us`. Leave BIU resets (`bits 10:8`) untouched.
5. **Probe identity:** Read `PC_VERSION` (`0xfde4_0000`) and `PC_VERSION_NUM` (`0xfde4_0004`). Record and verify non-zero, non-`0xffff_ffff` values before proceeding.
6. **Configure IOMMUv2 (`0xfde4_b000`):**
   - Read `MMU_STATUS` (`+0x04`). Always stall first: write `2` (`ENABLE_STALL`) to `MMU_COMMAND` (`+0x08`), poll `MMU_STATUS` bit `2 == 1` (bounded timeout).
   - Clear any stale faults: write `0x3` to `MMU_INT_CLEAR` (`+0x18`).
   - **Contained mode (recommended for bring-up):** Write 4 KiB-aligned L1 DT physical base to `MMU_DTE_ADDR` (`+0x00`), issue `dsb sy`, write `4` (`ZAP_CACHE`) to `MMU_COMMAND`, write `0` (`ENABLE_PAGING`) to `MMU_COMMAND`, enable fault interrupts (`MMU_INT_MASK` `+0x1c` = `0x3`), write `3` (`DISABLE_STALL`), and confirm `MMU_STATUS` bit `0 == 1` and bit `2 == 0`.
   - **Identity-bypass mode (only after descriptor bounds are proven):** Write `1` (`DISABLE_PAGING`) to `MMU_COMMAND`, mask interrupts (`MMU_INT_MASK = 0`), write `3` (`DISABLE_STALL`), confirm `MMU_STATUS` bit `0 == 0`.
7. **Prepare PC interrupts:** Clear pending PC status (`PC_INTERRUPT_CLEAR` `+0x24`), unmask completion/error bits in `PC_INTERRUPT_MASK` (`+0x20`), and enable GICv3 SPI `151` (INTID `183`, level-high).

### 3.2 Task Submission & Shared-IRQ Completion Flow

1. **Populate DMA buffers:** Write input tensors, weights (pre-resident), and the 64-bit `regcmd` stream (with trailing task-completion trigger) into mapped/aligned DMA memory.
2. **Publish to device:** Execute `dsb sy` (and clean D-cache lines if not Normal Non-Cacheable).
3. **Program PC doorbell:**
   - Clear `PC_INTERRUPT_CLEAR` (`0xfde4_0024`) to ensure no stale status remains.
   - Write `PC_BASE_ADDRESS` (`0xfde4_0010`) with the `regcmd` buffer IOVA (or PA in bypass mode).
   - Write `PC_REGISTER_AMOUNTS` (`0xfde4_0014`) with the entry count (`scale = 1` on RK3566).
   - Write `PC_TASK_CON` (`0xfde4_0030`) with task count / mode bits (and `PC_TASK_DMA_BASE_ADDR` `+0x34` if using chained DMA descriptor mode).
   - Write `PC_OPERATION_ENABLE` (`0xfde4_0008`) to kick off execution.
4. **Wait for GICv3 INTID 183 (with hard deadline):** Bound every wait (e.g., `20–50 ms` for reflex workloads; never infinite wait).
5. **Shared ISR (`INTID 183`):**
   - **First**, read `MMU_INT_STATUS` (`0xfde4_b020`). If non-zero: capture `MMU_PAGE_FAULT_ADDR` (`+0x0c`) and `MMU_STATUS` (`+0x04`), write `MMU_INT_CLEAR` (`+0x18`), issue `5` (`PAGE_FAULT_DONE`) if required, mark the job faulted, and run the soft-reset recovery path below (do not read output buffers).
   - **Second**, read `PC_INTERRUPT_STATUS` (`0xfde4_0028`) and `PC_TASK_STATUS` (`0xfde4_003c`). Acknowledge by writing pending bits to `PC_INTERRUPT_CLEAR` (`0xfde4_0024`).
6. **Consume outputs:** Execute `dsb osh` (and invalidate D-cache lines if cacheable) before reading output tensors.

### 3.3 Timeout / Fault Soft-Reset Recovery

If a task exceeds its deadline or triggers an IOMMUv2 page fault / bus error:
1. Mask PC and IOMMU interrupts (`PC_INTERRUPT_MASK`, `MMU_INT_MASK`).
2. Stall the IOMMU (`MMU_COMMAND = 2`, poll `MMU_STATUS` bit `2 == 1` with bounded timeout) to halt outstanding NPU memory requests cleanly before resetting logic.
3. Assert `srst_a` and `srst_h` (`CRU + 0x408`, bits `11` and `12`), wait `>= 10 us`, release, wait `>= 10 us`.
4. Issue IOMMU `ZAP_CACHE` (`4`) and re-verify `MMU_STATUS` (note: **VERIFY ON HARDWARE** whether `srst_a`/`srst_h` also resets `iommu@fde4b000` and clears `PAGING_ENABLED` — if so, re-write `MMU_DTE_ADDR` and `ENABLE_PAGING` before unstalling!).
5. Unstall IOMMU (`MMU_COMMAND = 3`), clear `PC_INTERRUPT_CLEAR`, and **only now** retire or recycle the failed job's DMA buffers.

### 3.4 Safe Power-Down Sequence

1. Ensure no task is active (`PC_TASK_STATUS` idle) and mask INTID `183`.
2. Stall IOMMU (`MMU_COMMAND = 2`, wait `MMU_STATUS` bit `2 == 1` and bit `3 == 1` `IDLE`).
3. Gate NPU functional clocks (`aclk_npu`, `hclk_npu`) in `CRU_CLKGATE_CON03` (keep BIU clocks running until PMU bus-idle handshake finishes).
4. Assert `PD_NPU` bus-idle request in `PMU + 0x50` (once verified), wait for `PMU + 0x60` (ack) and `PMU + 0x68` (state) bits `== 1` (bounded timeout; abort power-down if bus does not idle).
5. Gate `PD_NPU` in `PMU + 0xa0` (bit `1` = `1`, never modifying bit `9` `CENTER`), wait for `PMU + 0x98` bit `1 == 1`. Gate remaining BIU clocks.

---

## 4. Target Reflex Workloads for the MicroDuck (`INT8`)

The robot's bare-metal reflex architecture pairs the 50 Hz locomotion/servo loop (Cortex-A55, `obs[1,61] -> act[1,14]` MLP — kept on CPU NEON because tiny batch-1 MLPs are faster than NPU DMA submission overhead) with low-latency **on-NPU `INT8` perception reflexes** fed by the GC2093 head camera (`320×180` / `320×240` RGB8 from `rk3566-csi-gc2093.md`) and 48 kHz->16 kHz PDM microphone (`rk3566-audio.md`).

All three target workloads rely strictly on the core NPU hardware primitive set (**`Conv2D 3×3 / 1×1`, `DepthwiseConv2D 3×3`, `Bias/BN/Requant`, `ReLU/ReLU6/SiLU LUT`, `Add/Concat`, `MaxPool/AvgPool`**) so Stage B does not need exotic dynamic shapes or complex post-ops on the NPU.

| Reflex Workload | Input Tensor (`INT8`) | Target Architecture Profile | Compute / Weights (`INT8`) | Cadence & Latency Target (at 600 MHz, ~0.6 TOPS peak) | CPU Post-Processing |
| --- | --- | --- | --- | --- | --- |
| **1. Face / Person Tracker** | `1×3×240×320` *(or `1×3×180×320` / `1×3×320×320`, RGB8 -> INT8)* | Lightweight single-stage anchor-free detector (e.g., NanoDet-Plus / Ultra-Light-Face / YOLOv5n-0.5x class): stem `3×3 s2`, 10–16 DW+PW inverted-residual blocks, tiny 3-level FPN (`P3/8`, `P4/16`, `P5/32`) | ~150–400 MOPS/frame; ~0.4–1.5 MiB weights; ~2–4 MiB activation arena | **30 Hz** (`33.3 ms` period); target **`<= 6 ms`** NPU runtime (`< 20%` frame budget) | Decode top-K boxes + NMS + head-gaze PID on Cortex-A55 (`< 0.5 ms`) |
| **2. Ball / Motion Reflex** | `1×3×120×160` *(or `1×6×120×160` RGB + frame-delta)* | Compact 6-layer Conv/DWConv+PWConv encoder with `1×1` heatmap + offset head (`15×20` grid) | ~20–60 MOPS/frame; ~80–250 KiB weights (fits mostly in CBUF); `< 1 MiB` arena | **30 Hz** (or 60 Hz burst); target **`<= 1.5 ms`** NPU runtime | Argmax centroid + Kalman tracker for kick/follow reflex (`< 0.1 ms`) |
| **3. Tiny VAD / KWS** | `1×1×49×40` *(40-bin log-mel over ~1 s sliding window, 20 ms hop from 16 kHz mic)* | 6–8 layer DS-CNN or TC-ResNet8 (`3×3` / `1×9` DWConv + `1×1` PWConv + Global AvgPool + `1×1` classifier) | ~2–6 MOPS/hop; ~40–120 KiB weights (fully CBUF-resident); `< 128 KiB` arena | **25–50 Hz** (20–40 ms hop); target **`<= 0.3 ms`** NPU burst | 16 kHz FFT/log-mel frontend + hysteresis state machine on CPU |

**Memory & tiling constraints for Stage B:**
- **Total static NPU DMA reservation:** `<= 16 MiB` of physically contiguous Normal-NC DRAM covers all three models' weights (`~2 MiB`), ping-pong activation arenas (`~6 MiB`), `regcmd` ring buffers (`~1 MiB`), and IOMMUv2 page tables (`~64 KiB`), leaving >95% of the robot's 1 GiB DRAM free.
- **Channel & spatial alignment:** Pad feature channels to multiples of 16/32 bytes (`INT8` CBUF atom stride — exact RK3566 CNA/DPU channel alignment unit to confirm at Gate 0) and keep every tensor base 64-byte aligned.
- **Keep off the NPU:** Softmax, NMS, bounding-box decode, FFT/log-mel extraction, and the `61->14` locomotion policy MLP remain on Cortex-A55 NEON.

---

## 5. Open Hardware Unknowns & Gate-0 On-Device Verification Plan

Before Stage B emits live `regcmd` streams, settle these unknowns with read-only probes on the owned stock system (Gate 0) followed by contained bare-metal bring-up gates (Gates 1–3):

### Open `[UNKNOWN]` / `[PROVISIONAL]` Items

1. **`PC_VERSION` (`0xfde4_0000`) & `PC_VERSION_NUM` (`0xfde4_0004`):** Exact reset readback values on the owned robot's RK3566 silicon `[UNKNOWN]`.
2. **CRU clock gates (`CRU + 0x30c` vs `0x310`) & mux fields (`CRU + 0x11c`):** Confirm which register holds `aclk_npu`, `hclk_npu`, and BIU gates (`0x25..0x29`), and read back the stock 600 MHz vs 900 MHz `CRU_CLKSEL_CON07`/`08` values `[PROVISIONAL]`.
3. **PMU bus-idle bit (`PMU + 0x50 / 0x60 / 0x68`):** Confirm that `PD_NPU` uses bit `2` and the GPU bit `1`: one reading with only one of the two domains on, or the stock system with the NPU idle and active, tells them apart `[PROVISIONAL]`.
4. **Reset scope over IOMMUv2:** Whether asserting `srst_a` (`0x2b`) / `srst_h` (`0x2c`) clears `iommu@fde4b000` `PAGING_ENABLED` and `MMU_DTE_ADDR` `[UNKNOWN]`.
5. **IOMMUv2 PTE permission bits (`[3:0]`):** Exact read/write/present bit encoding and fault-clear sequence (`MMU_INT_CLEAR` vs `MMU_COMMAND = 5`) `[PROVISIONAL]`.
6. **PC interrupt, task control & `regcmd` encoding:** Exact bitfields of `PC_INTERRUPT_MASK`/`CLEAR`/`STATUS` (`+0x20..0x2c`), `PC_TASK_CON` (`+0x30`), `PC_TASK_STATUS` (`+0x3c`), `PC_REGISTER_AMOUNTS` (`N` vs `N-1`), and the 16-bit target-block selector masks in `regcmd[63:48]` `[UNKNOWN]`.
7. **Sub-block internal register layouts (`CNA`, `CORE`, `DPU`, `DPU_RDMA`, `PPU`, `PPU_RDMA`):** Exact offsets, CBUF bank size/atom stride (e.g., 16- vs 32-channel INT8 tiling), weight layout, and requantization shift/scale encoding for RK3566 `[UNKNOWN]`.
8. **SCMI clock protocol `0x14` ID `2` behavior:** Whether BL31 SCMI `0x8200_0010` adjusts only CRU dividers or also touches `vdd_npu` on I2C0 `[UNKNOWN]`.

### First Look from MakepadOS (reads only)

The MicroDuck's eighth trial boot read and logged **only** the PMU (`0xfdd9_0000`) and CRU (`0xfdd2_0000`) registers of Gate 0: `PMU+0x50/60/68/98/a0` and `CRU+0x11c/120/30c/310/408`. It decoded `PD_NPU` (bit `1`) and the resets (`CRU+0x408` bits `8..12`) and left the rest raw. It wrote nothing and intentionally did **not** read `0xfde4_0000` (`PC_VERSION` / `PC_VERSION_NUM`) until Gate 0 confirms the bus-idle bit, the clock gates, and that the active parent PLL has power and lock. Do not confuse the NPU with the RGA (2D engine) at `0xfdeb_0000` `[DT-VERIFIED]`, which is in another power domain.

How the loader left them, one boot `[VERIFIED-HW]`:

| Register | Value | Reading |
| --- | --- | --- |
| `PMU+0x98` power state, `PMU+0xa0` power gate | `0x3`, `0x3` | `PD_GPU` (bit `0`) and `PD_NPU` (bit `1`) are off, and gated by software. Every other domain is on. |
| `PMU+0x50` idle request | `0x0` | Nothing asks for idle. |
| `PMU+0x60` idle acknowledge, `PMU+0x68` idle state | `0x6`, `0x6` | Bits `1` and `2` are idle, and no other bit. |
| `CRU+0x11c` `CLKSEL_CON07` | `0x11` | Bit `15` clear: the core clock comes from the CRU, not the PVTPLL. |
| `CRU+0x120` `CLKSEL_CON08` | `0x53` | By the fields above, `hclk` divides by 4 and `pclk` by 6. |
| `CRU+0x30c`, `CRU+0x310` clock gates | `0x0`, `0x0` | No gate of either register is closed, wherever the NPU's bits sit. |
| `CRU+0x408` resets | `0x0` | None is asserted. |

- **The loader hands over with the NPU off.** Bring-up has to power the domain up: a driver that only checks `PD_NPU` and fails closed will stop there on every boot. An access to `0xfde4_0000` before that can hang the bus.
- **Idle bits.** `[PROVISIONAL]` Exactly two domains are off and exactly two idle bits are set, so bits `1` and `2` are the GPU and the NPU. Bit `1` = GPU and bit `2` = NPU follows the order of the power bits. This one reading cannot tell the two apart, as both domains were in the same state, so the order stays open until Gate 0 or a reading with one of them on.
- `[PROVISIONAL]` `CRU+0x310` bits `0..4` may belong to the DDR. A clear bit proves nothing about its meaning, so the reading does not settle the place of the NPU's gates.

### Bring-Up Gates for Stage B

| Gate | Action | Pass Criterion |
| --- | --- | --- |
| **Gate 0 · Stock readback** | On stock system (read-only): dump `PMU+0x50/60/68/98/a0`, `CRU+0x11c/120/30c/310/408`, `0xfde4_0000/0004`, and `0xfde4_b004/b01c/b024` with NPU idle vs active (via stock runtime). | Exact `PD_NPU` idle/gate bits, CRU gate/mux layout, and `PC_VERSION` recorded; all `[PROVISIONAL]` SoC bits promoted to `[VERIFIED-HW]`. |
| **Gate 1 · Bare-metal probe & reset** | Under MakepadOS (<= 600 MHz, `vdd_npu` untouched): verify `PD_NPU` on, open CRU gates, pulse `srst_a`/`srst_h`, read `PC_VERSION` / `PC_VERSION_NUM` and `MMU_STATUS`. | Stable `PC_VERSION` match across 10 reset cycles; `srst_a`/`srst_h` effect on `MMU_STATUS` recorded; zero bus hangs. |
| **Gate 2 · IOMMUv2 containment & fault test** | Enable IOMMUv2 paging with a single mapped scratch page and an intentionally unmapped sentinel IOVA; submit a minimal `regcmd` probe touching the sentinel IOVA. | Shared GICv3 INTID `183` fires, `MMU_INT_STATUS` bit `0` sets, `MMU_PAGE_FAULT_ADDR` equals the sentinel IOVA, and soft-reset recovery leaves the NPU clean. |
| **Gate 3 · Minimal `INT8` Conv/DPU/PPU golden** | Execute a minimal hand-constructed `INT8` `1×1` / `3×3` Conv + DPU bias/ReLU + PPU pool `regcmd` stream under IOMMUv2 paging; compare output tensor bit-for-bit against CPU reference. | Exact bit-identical output, completion IRQ within `< 1 ms`, zero IOMMU faults, and zero guard-page modifications. |
| **Gate 4 · Reflex workload validation** | Run the 30 Hz Face/Person detector, Ball reflex, and VAD/KWS `INT8` graphs concurrently with the 50 Hz servo loop. | Zero missed 50 Hz servo deadlines, detector latency `<= 6 ms`, thermal margin within fan thresholds (`< 75 °C`). |
