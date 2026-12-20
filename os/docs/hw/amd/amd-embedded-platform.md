---
doc_id: amd.amd-embedded-platform
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "AMD PPR (Processor Programming Reference) for Family 17h/19h/1Ah and MakepadOS x86_64 kernel, 2026-12-06"
applies_to: "AMD Ryzen Embedded V1000..V3000, R1000..R2000, 7000/8000, AI 300 x86_64 platforms"
---

# AMD Embedded x86_64 Platform Reference

AMD Ryzen Embedded mini-PCs and industrial SBCs integrate an x86_64 Zen CPU complex, an integrated Radeon GPU (`0x1002`), and the AMD Fusion Controller Hub (**FCH**, PCI vendor `0x1022`) on one SoC package.

## Boot & Platform Readiness Checklist for MakepadOS x86_64

| Subsystem | AMD Embedded Hardware | MakepadOS Kernel Status |
|---|---|---|
| Firmware & Display | UEFI x86_64 + GOP framebuffer | Ready (`os/platforms/x86_64/boot`, `kernel/src/dev/gop.rs`) |
| IOMMU (AMD-Vi) | ACPI `IVRS` table (`0x10`/`0x11`/`0x40` IVHD blocks), MMIO `CONTROL` offset `0x18` bit 0 | Ready (`core/src/acpi.rs` IVRS parser + `kernel/src/arch/x86_64/iommu.rs` safely disables translation before PCI/DMA init) |
| PCIe Enumeration | ACPI `MCFG` ECAM (`0xE000_0000` or `0xF000_0000` typical) | Ready (`kernel/src/dev/pci.rs` walks bridges, sizes 64-bit BAR0/BAR2/BAR5, wakes D3hot, maps WC with 2 MiB pages) |
| Serial Console | Legacy LPC COM1 (`0x3F8`) OR AMD FCH DesignWare 8250 MMIO UART (`0xFEDC_9000` UART0 / `0xFEDC_A000` UART1, 4-byte stride, 48 MHz) | Ready (`kernel/src/dev/serial.rs` probes COM1 first, then falls back to FCH MMIO UART0/UART1) |
| Timers | Invariant TSC (`CPUID 0x80000007 EDX[8]`), HPET (`ACPI HPET`), ACPI PM Timer (`FADT`) | Ready (`kernel/src/arch/x86_64/time.rs`) |
| Interrupts | xAPIC / x2APIC + IOAPIC + PCIe MSI / MSI-X | Ready (`kernel/src/arch/x86_64/apic.rs`, `dev/pci.rs`) |
| Storage | PCIe NVMe (`class 01:08:02`) | Ready (`kernel/src/dev/nvme.rs`) |
| USB / HID | AMD FCH xHCI (`class 0C:03:30`) | Ready (`kernel/src/dev/xhci.rs`) |
| Networking | Realtek `r8125` 2.5 GbE (`10ec:8125`) — common on Ryzen mini-PCs; also `r8168` (`10ec:8168`), Intel `igc` (`8086:125C`), AMD `amd-xgbe` (`1022:1458`) | `r8125` ready (`kernel/src/dev/r8125.rs`); `r8168`/`igc`/`amd-xgbe` noted below for boards without `r8125` |

## AMD FCH (`0x1022`) MMIO Peripheral Map

| Physical Address | Size | Block | Notes |
|---|---|---|---|
| `0xFED8_0000` | 8 KiB | FCH PMIO / ACPI / SMI / IOMUX / Misc | `PMIO` at `+0x300`, `IOMUX` at `+0xD00`, `GPIO` at `+0x1500` |
| `0xFEDC_2000` | 4 KiB | FCH I2C0 | DesignWare I2C controller |
| `0xFEDC_3000` | 4 KiB | FCH I2C1 | DesignWare I2C controller |
| `0xFEDC_4000` | 4 KiB | FCH I2C2 | DesignWare I2C controller |
| `0xFEDC_5000` | 4 KiB | FCH I2C3 | DesignWare I2C controller |
| `0xFEDC_9000` | 4 KiB | FCH UART0 | DesignWare 8250, 32-bit register stride (`reg * 4`), 48 MHz refclk |
| `0xFEDC_A000` | 4 KiB | FCH UART1 | DesignWare 8250, 32-bit register stride (`reg * 4`), 48 MHz refclk |
| `0xFEDC_E000` | 4 KiB | FCH UART2 | DesignWare 8250 (present on Renoir / Rembrandt / Phoenix+) |
| `0xFEDC_F000` | 4 KiB | FCH UART3 | DesignWare 8250 (present on Renoir / Rembrandt / Phoenix+) |

### FCH DesignWare 8250 MMIO UART programming

- Registers sit at `base + reg * 4` (`RBR/THR = 0x00`, `IER = 0x04`, `FCR = 0x08`, `LCR = 0x0C`, `MCR = 0x10`, `LSR = 0x14`, `SCR = 0x1C`, `USR = 0x7C`).
- Presence check: `LSR != 0xFF` and `SCR` retains `0x5A` / `0xA5` (preserving UEFI-configured baud divisor when already initialized so early output matches host terminal rate, typically 115200 8N1).
- Never touch FCH UART MMIO unless COM1 (`0x3F8`) is absent and the physical page maps cleanly via `vmm::map_mmio`.

## Open Unknowns & Active RE Frontier

- [HARDWARE VERIFY] Confirm which NIC (Realtek `r8125`, `r8168`, Intel `igc`, or AMD `amd-xgbe`) and UART (LPC COM1 vs FCH MMIO UART0) are populated on the physical AMD embedded box on first UEFI boot.
- [PROVISIONAL] Boards with `r8168` (`10ec:8168`) or Intel `igc` (`8086:125C`) will need a dedicated clean-room NIC driver crate if `r8125` is not fitted.

## Revision Log

- 2026-12-06 · r1 · Documented AMD Embedded x86_64 platform map, FCH MMIO UARTs, ACPI IVRS IOMMU contract, and peripheral status.
