---
doc_id: intel.platform-pch
platform: intel
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Intel 600/700/800-Series PCH Datasheets, Intel Core Ultra SoC Tile Specs, and Intel VT-d Architecture Specification, 2026-12-06"
applies_to: "Intel x86_64 host platforms (Tiger Lake through Panther Lake) running MakepadOS"
---

# Intel PCH & x86_64 Host Platform Integration

## 1. Boot, Timers, and Clocks

- **UEFI Boot**: MakepadOS boots directly via its x86_64 UEFI loader (`os/makepad_os/boot/`), receiving ACPI RSDP (`MCFG`, `MADT`, `DMAR`), physical memory map, and UEFI GOP framebuffer in `BootInfo`.
- **Invariant TSC**: All Tiger Lake through Panther Lake processors expose `CPUID.80000007H:EDX[8] = 1` (Invariant TSC) and `CPUID.15H` crystal clock ratio (`EBX/EAX * ECX`), providing a monotonic nanosecond clock (`KernelPalTable::monotonic_ns`) shared across cores without HPET/ACPI PM-timer stalls.
- **Interrupt Routing**: Local APIC / x2APIC with MSI / MSI-X vectors routed exclusively to the boot OsJit core (`os/makepad_os/kernel/src/dev/pci.rs`).

## 2. Intel LPSS / PCIe Serial UART

Modern Intel mobile and mini-PC platforms expose 16550-compatible **LPSS (Low Power Subsystem) MMIO UARTs** on PCI bus 0 (32-bit MMIO stride, 4-byte register spacing) in addition to optional legacy SuperIO COM1 (`0x3F8`):
- Typical PCI IDs (`vendor 0x8086`): Tiger/Alder/Raptor Lake LPSS UART0..2 (`0xA0A8`, `0x51A8`, `0x54A8`, `0x7AA8`), Meteor/Lunar Lake Serial IO UART (`0x7E25`, `0xA825`).
- Early kernel logging falls back cleanly between COM1 `0x3F8`, ACPI SPCR MMIO UART, and framebuffer console.

## 3. Intel VT-d / ACPI `DMAR` IOMMU Overview

Intel platforms expose DMA Remapping Hardware Units (DRHUs) via the ACPI **`DMAR`** table:
- Note that Intel integrated GPUs frequently reside on their own dedicated DRHU (`INCLUDE_PCI_ALL = 0`, explicit PCI `00:02.0` scope) because graphics DMA coherency and RMRR/SATC reserved memory regions (for UEFI GOP stolen memory / GTT) differ from general PCIe peripherals.
- MakepadOS's GPU isolation does not depend on host VT-d being active for GPU shaders: every GPU domain executes in its own 4-level 48-bit PPGTT with GPU W^X enforced in page tables (`os/makepad_os/intel/src/gtt.rs`). When VT-d is enabled in the kernel, GPU physical addresses are identity-mapped or translated cleanly through the PAL DMA allocator (`KernelPalTable::dma_alloc`).

## 4. Common Intel Platform I/O Devices

| Subsystem | Controller | Notes for MakepadOS |
|---|---|---|
| PCIe Root / ECAM | ACPI `MCFG` segment 0 (`bus 00..FF`) | iGPU always at `00:02.0`; discrete Arc behind PCIe root port (`01:00.0` or behind internal Gfx switch bridge). |
| USB | Intel PCH / Thunderbolt xHCI (`class 0x0C:0x03:0x30`) | Standard xHCI host controller for HID keyboard/mouse input. |
| Storage | PCIe NVMe (`class 0x01:0x08:0x02`) | Standard NVMe admin/IO queues for persistent MakepadOS store. |
| Ethernet | Intel I225-V/LM (`0x15F3`, `0x15F2`) & I226-V/LM (`0x125C`, `0x125B`) | 2.5 GbE PCIe NICs (`vendor 0x8086`, `class 0x02:0x00`), MSI-X capable. |

## Open Unknowns & Active RE Frontier

- [UNKNOWN] On discrete Arc Alchemist/Battlemage cards (which include an onboard PCIe switch bridge between root port and GPU endpoint + audio function), verify that `os/makepad_os/kernel/src/dev/pci.rs` bridge-window validation accepts Resizable BAR2 (`LMEM`) prefetchable windows above 4 GiB (`HARDWARE VERIFY`).
- [PROVISIONAL] ACPI `DMAR` RMRR/SATC handling when UEFI leaves VT-d pre-enabled on Core Ultra laptops awaits live hardware capture.

## Revision Log

- 2026-12-06 · r1 · Initial Intel PCH, LPSS UART, VT-d/DMAR, invariant TSC, and platform I/O integration guide.
