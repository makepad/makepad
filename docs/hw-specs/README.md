# Hardware Interface Specifications (Clean-Room Stage-A Cards)

This directory holds **Stage-A factual hardware interface and provenance cards** produced under [Engineering Provenance and Clean-Room Interoperability Policy](../legal/PROVENANCE-AND-CLEAN-ROOM.md).

Each card documents **only unprotectable hardware and interoperability facts** (register offsets, bitfields, boot handoff contracts, wire protocols, timing constraints, and safety invariants) alongside explicit firmware non-redistribution boundaries. Detailed per-subsystem MMIO tables and machine-readable catalogs live in [`os/docs/hw/`](../../os/docs/hw/README.md).

## Target Index

| Target | Architecture / Silicon | Card | Detailed Catalog |
| --- | --- | --- | --- |
| PCIe GPU assignment | x86-64, Intel VT-d and AMD-Vi | [x86-pci-assignment.md](x86-pci-assignment.md) | [VMM](../../os/docs/hw/vmm/) |
| Rigol DHO800 / DHO900 | Rockchip RK3399 (ARM64) + Mali-T860 + Xilinx XC7Z015 | [rigol-dho900.md](rigol-dho900.md) | [os/docs/hw/dho900/](../../os/docs/hw/dho900/README.md) |
| RK3399 video encoder & RGA2 | Rockchip `VEPU121` (Hantro H1 family) H.264 encoder with direct BGRA input + `RGA2` CSC | [rk3399-vepu-rga2.md](rk3399-vepu-rga2.md) | [DHO900 card](rigol-dho900.md) |
| Apple Silicon M4 | Apple `t8132` (ARM64, 16 KiB pages, SPTM/1TR boot) | [apple-m4-t8132.md](apple-m4-t8132.md) | [os/docs/hw/apple/](../../os/docs/hw/apple/README.md) |
| Apple Silicon M4 PCIe Wi-Fi | Broadcom `BCM4388C2` WLAN function 0 on `t8132` (Sakhalin) | [apple-m4-bcm4388-wifi.md](apple-m4-bcm4388-wifi.md) | [M4 PCIe and Bluetooth companion](apple-m4-bcm4388-bt.md) |
| Apple Silicon M4 CPU DVFS | Apple `t8132` `ECPU0` / `PCPU0` ACC/APSC cluster DVFS & P-state tables | [apple-m4-cpu-dvfs.md](apple-m4-cpu-dvfs.md) | [os/docs/hw/apple/](../../os/docs/hw/apple/README.md) |
| Apple Silicon M4 GPU | Apple `t8132` AGX `G16G` (`AGX3B` ISA, `HAL 200`, UAT + RTKit v12) | [apple-m4-agx-g16g.md](apple-m4-agx-g16g.md) | [os/docs/hw/apple/](../../os/docs/hw/apple/README.md) |
| Apple Silicon M4 ANE | Apple `t8132` Neural Engine `H16G` (triple-TRAD `dart-ane`, PMP `ANE0`, TQ/TD, 1×1-conv SRAM model) | [apple-m4-ane.md](apple-m4-ane.md) | [os/docs/hw/apple/](../../os/docs/hw/apple/README.md) |
| Apple Silicon M4 EL2 / SPTM | Apple `t8132` EL2 Stage-2 MMU, GXF/SPRR, in-EL2 SPTM/TXM ABI & macOS safety invariants | [apple-m4-el2-gxf-sptm.md](apple-m4-el2-gxf-sptm.md) | [os/docs/hw/apple/](../../os/docs/hw/apple/README.md) |
| Raspberry Pi 5 SoC & Boot | Broadcom `BCM2712` (4× Cortex-A76, 40-bit PA, GIC-400/MIP, Mailbox, SDHCI, `brcmstb` PCIe, `tryboot` & `PM_WDOG`) | [rpi5-bcm2712-soc.md](rpi5-bcm2712-soc.md) | [RP1 I/O companion](rpi5-rp1-io.md) |
| Raspberry Pi 5 RP1 Southbridge | Raspberry Pi `RP1` (`0x1DE4:0x0001`, MSI-X, Cadence GEM 1GbE + BCM54213PE, dual xHCI USB 3.0) | [rpi5-rp1-io.md](rpi5-rp1-io.md) | [BCM2712 SoC companion](rpi5-bcm2712-soc.md) |
| Raspberry Pi 5 GPU | Broadcom VideoCore VII `V3D 7.1` (12 QPUs, 4 KiB MMU, SMS reset, CLE BCL/RCL, 8 RTs, UIF tiling) | [rpi5-v3d-71-gpu.md](rpi5-v3d-71-gpu.md) | [V3D 7.1 QPU ISA companion](rpi5-v3d-71-qpu-isa.md) |
| Raspberry Pi 5 QPU Shader ISA | Broadcom `V3D 7.1` 64-bit QPU ISA (unified 64-entry RF, dual-issue ALU, signals, VPM/TMU/TLB, shader ABIs) | [rpi5-v3d-71-qpu-isa.md](rpi5-v3d-71-qpu-isa.md) | [V3D 7.1 GPU companion](rpi5-v3d-71-gpu.md) |
| MicroDuck face board Wi-Fi | WuQi `WQ9201S` SDIO on RK3566 `SDMMC1`: wiring, enumeration, bring-up gates; chip protocol still open | [wq9201s-sdio.md](wq9201s-sdio.md) | [RK3566 map](../../os/docs/hw/rk3566/rk3566-soc-io-map.md) |
| MicroDuck face board NPU | Rockchip `RKNPU2` (1 core, `0xfde40000`) + `IOMMUv2` on RK3566: power, clock and reset wiring, IOMMU containment, bring-up gates; block encodings still open | [rk3566-rknpu2.md](rk3566-rknpu2.md) | [RK3566 map](../../os/docs/hw/rk3566/rk3566-soc-io-map.md) |
| x86-64 / NVIDIA (planned) | x86-64 UEFI + NVIDIA GPU (`os/platforms/x86_64/nv/`, `nv_sass/`) | *Upcoming* | — |
| AMD GPUs & Embedded APUs | RDNA / GCN / DCN | *See detailed catalog* | [os/docs/hw/amd/](../../os/docs/hw/amd/README.md) |
| Intel GPUs & Core / Arc | Gen12 / Xe-LP / Xe-HPG / Xe2 | *See detailed catalog* | [os/docs/hw/intel/](../../os/docs/hw/intel/README.md) |

---

## Template for New Hardware Targets

When adding a new target card (`docs/hw-specs/<target>.md`) in Stage A:

```markdown
# <Target Name> Hardware Interface & Provenance Card

- **Target ID / Silicon:** `<soc / board / pci id>`
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md).
- **Permitted Sources:** <Vendor TRMs/datasheets, open standards, live probes on owned hardware, public community register facts>.

## 1. Zero Vendor Firmware Redistribution Boundary
State clearly what remains exclusively on the user's device (bootloaders, bitstreams, calibration, vendor DTBs/ADTs, microcode) and is never bundled or committed.

## 2. Boot & Recovery Handoff Contract
Document entry state, exception level, memory reservations, and non-destructive rollback invariants.

## 3. Core CPU, MMU, Interrupt & Clock Interfaces
Document base apertures, page sizes, interrupt controller layout, watchdog, and thermal limits.

## 4. Bus, Display, DMA & Peripheral Contracts
Document PCIe/USB/I2C/SPI/display register facts and timing constraints.

## 5. Evidence & Verification Status
Tag claims as `[VERIFIED-HW]`, `[DT-VERIFIED]`, `[COMMUNITY-RE]`, `[PROVISIONAL]`, or `[UNKNOWN]`.
```
