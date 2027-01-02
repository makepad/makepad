---
doc_id: amd.index
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public AMD ISA Manuals (Vega, RDNA2, RDNA3, RDNA4), Linux amdgpu public headers, and Mesa ACO/RADV baseline, 2026-12-06"
applies_to: "AMD Embedded Ryzen APUs (GFX9..GFX11.5) and Radeon dGPUs (Navi 2x..4x, GFX10.3..GFX12)"
---

# AMD GPU and Embedded Platform hardware library

Start with the PCIe device identity (`vendor_id = 0x1002`), map BAR0 (VRAM), BAR2 (Doorbell) and BAR5 (MMIO registers), and parse the VRAM-top **IP Discovery binary table** (`VRAM_SIZE - 64 KiB`) before touching any engine register. For pre-discovery GFX9 APUs (Raven, Picasso, Renoir), fall back to the static segment tables keyed by PCI device ID and revision.

| Family | Example SoCs / GPUs | GPU ISA | Wave size | IP Discovery | Display engine |
|---|---|---|---|---|---|
| GFX9 (Vega APU) | Ryzen Embedded V1000/R1000 (Raven/Picasso), V2000/R2000 (Renoir/Lucienne/Cezanne), Raphael/Granite Ridge | GCN5 (`GFX9`) | Wave64 | Static fallback (V1000..V2000) / VRAM table (Raphael+) | DCN 1.0 / 2.1 / 3.1.5 |
| GFX10.3 (RDNA2) | Ryzen Embedded V3000/6000 (Rembrandt), Van Gogh, Mendocino, Navi 21/22/23/24 | RDNA2 (`GFX10.3`) | Wave32 / Wave64 | VRAM-top binary table | DCN 3.0 / 3.0.1 / 3.1.2 |
| GFX11 (RDNA3) | Ryzen Embedded 7000/8000 (Phoenix/Phoenix2/Hawk Point), Navi 31/32/33 | RDNA3 (`GFX11`) | Wave32 / Wave64 | VRAM-top binary table | DCN 3.1.4 / 3.2 |
| GFX11.5 (RDNA3.5) | Ryzen AI 300 / Embedded (Strix Point, Strix Halo, Krackan Point) | RDNA3.5 (`GFX11.5`) | Wave32 / Wave64 | VRAM-top binary table | DCN 3.5 / 3.5.1 |
| GFX12 (RDNA4) | Navi 44 / Navi 48 | RDNA4 (`GFX12`) | Wave32 / Wave64 | VRAM-top binary table | DCN 4.0.1 |

## Driver index

| Consumer | Specification and register contract |
|---|---|
| PCI enumeration and IP block mapping | [PCI discovery and IP table](pci-discovery-and-ip-table.md) · [PCI IDs](catalog/pci_ids.toml) · [IP versions](catalog/ip_versions.toml) |
| GPU virtual memory, GART and domain isolation | [GMC, GPU VM and GART](gmc-vm-and-gart.md) |
| Copy engine and command submission | [SDMA rings and CP PM4 packets](sdma-and-cp-pm4.md) |
| Shader compiler and 3D / compute pipeline | [RDNA and GCN ISA reference](rdna-gcn-isa.md) · [GPU profiles](catalog/gpus.toml) |
| Display scanout and UEFI GOP handoff | [DCN display engine](dcn-display-engine.md) |
| x86_64 embedded host platform (FCH, IOMMU, UART, I/O) | [AMD Embedded platform](amd-embedded-platform.md) · [SoC catalog](catalog/socs.toml) |

## Clean-room driver architecture in MakepadOS

1. **`os/platforms/x86_64/amd/` (`makepad-os-amd`, `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`)** implements PCI BAR profile matching, IP Discovery binary parsing (plus GFX9 static fallback), HDP flush, 4-level 48-bit GPU VM (`VM_CONTEXT0` GART + `VM_CONTEXT1..15` per-domain W^X isolation), SDMA v4/v5/v6 rings, PM4 Type-3 command buffers on CP GFX RB0 and compute queues, 3D descriptor/state emission, and DCN 2.x/3.x/3.5 tear-free VSync scanout flipping.
2. **`os/platforms/x86_64/amd_isa/` (`makepad-os-amd-isa`, `#![forbid(unsafe_code)]`)** compiles `makepad_shader::shader_ir` draw shaders and compute kernels directly to GCN5 (`GFX9`), RDNA2 (`GFX10.3`), and RDNA3 (`GFX11`) machine code packed in the fail-closed `MKPAMD1` binary container.
3. **`os/relax_host/src/hal_amd.rs`** bridges `makepad-hal` (`backend_id::AMD = 7`, `dialect::AMDGPU = 7`) straight to `AmdDevice` over `KernelPalTable` v4 PCIe/DMA seams with zero software rasterizer fallback.

## Catalog semantics

- [SoCs](catalog/socs.toml) indexes AMD Embedded and mobile/desktop APUs by codename, CPU microarchitecture, integrated GPU family, FCH generation, memory architecture, and display/media IP versions.
- [GPUs](catalog/gpus.toml) defines each GPU generation's ISA encoding profile, wave width, register granule rules, descriptor formats, and PM4/SDMA versions.
- [PCI IDs](catalog/pci_ids.toml) maps `0x1002:device_id` to canonical SKU names, family enum variants, APU/dGPU classification, and expected IP Discovery versions.
- [IP versions](catalog/ip_versions.toml) records the numeric HWIDs and major.minor.rev matrix across `GC`, `SDMA`, `MMHUB`, `DCN`, `MP0`/`PSP`, `MP1`/`SMU`, `NBIF`, `HDP`, `OSSSYS`, and `VCN`.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Physical boot validation on a live Ryzen Embedded APU board is pending; register offsets and UEFI GOP pre-initialized CP/SDMA ring states carry `HARDWARE VERIFY` markers until captured on target silicon.
- [PROVISIONAL] Cold-boot PSP/SMU microcode loading (when firmware leaves CP/SDMA uninitialized) is specified in [SDMA and CP PM4](sdma-and-cp-pm4.md) and awaits live silicon capture.

## Revision Log

- 2026-12-06 · r1 · Established clean-room AMD GPU and Embedded APU hardware library and catalogs.
