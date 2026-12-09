# Hardware Interface Specifications (Clean-Room Stage-A Cards)

This directory holds **Stage-A factual hardware interface and provenance cards** produced under [Engineering Provenance and Clean-Room Interoperability Policy](../legal/PROVENANCE-AND-CLEAN-ROOM.md).

Each card documents **only unprotectable hardware and interoperability facts** (register offsets, bitfields, boot handoff contracts, wire protocols, timing constraints, and safety invariants) alongside explicit firmware non-redistribution boundaries. Detailed per-subsystem MMIO tables and machine-readable catalogs live in [`os/makepad_os/docs/hw/`](../../os/makepad_os/docs/hw/README.md).

## Target Index

| Target | Architecture / Silicon | Card | Detailed Catalog |
| --- | --- | --- | --- |
| Rigol DHO800 / DHO900 | Rockchip RK3399 (ARM64) + Mali-T860 + Xilinx XC7Z015 | [rigol-dho900.md](rigol-dho900.md) | [os/makepad_os/docs/hw/dho900/](../../os/makepad_os/docs/hw/dho900/README.md) |
| Apple Silicon M4 | Apple `t8132` (ARM64, 16 KiB pages, SPTM/1TR boot) | [apple-m4-t8132.md](apple-m4-t8132.md) | [os/makepad_os/docs/hw/apple/](../../os/makepad_os/docs/hw/apple/README.md) |
| x86-64 / NVIDIA (planned) | x86-64 UEFI + NVIDIA GPU (`os/makepad_os/nv/`, `nv_sass/`) | *Upcoming* | — |
| AMD GPUs & Embedded APUs | RDNA / GCN / DCN | *See detailed catalog* | [os/makepad_os/docs/hw/amd/](../../os/makepad_os/docs/hw/amd/README.md) |
| Intel GPUs & Core / Arc | Gen12 / Xe-LP / Xe-HPG / Xe2 | *See detailed catalog* | [os/makepad_os/docs/hw/intel/](../../os/makepad_os/docs/hw/intel/README.md) |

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
