---
doc_id: intel.index
platform: intel
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public Intel Graphics Programmer's Reference Manuals (Gen12/Xe-LP, Xe-HPG/DG2, Xe-LPG/MTL, Xe2/LNL/BMG), Linux i915/xe public headers, and Mesa Iris/ANV/Intel compiler baseline, 2026-12-06"
applies_to: "Intel Gen12 / Xe-LP (Tiger/Alder/Raptor Lake), Xe-HPG (Arc Alchemist), Xe-LPG/LPG+ (Meteor/Arrow Lake), and Xe2-LPG/HPG (Lunar Lake / Arc Battlemage / Panther Lake)"
---

# Intel GPU and x86_64 Platform hardware library

Start with PCIe enumeration (`vendor_id = 0x8086`, class `0x03`), map BAR0 (`GTTMMADR`: first half MMIO registers, second half 64-bit GGTT PTE aperture) and BAR2 (`GMADR` aperture on iGPUs or local memory `LMEM` on discrete Arc GPUs), acquire GT/Render **Forcewake** domains before touching GT engine registers, and read `GMD_ID` (`0x0D8C` on Xe-LPG/Xe2, PCI ID fallback on Gen12/Xe-HPG) to select the exact graphics, media, and display IP profile.

| Generation | Example Platforms / GPUs | Graphics IP (`GMD_ID`) | EU / XVE SIMD | GRF File / Thread | Display IP |
|---|---|---|---|---|---|
| `Gen12XeLp` | Tiger Lake, Rocket Lake, Alder Lake, Raptor Lake, Iris Xe MAX (DG1) | `12.00` / `12.10` (PCI ID) | SIMD8 / SIMD16 | 128 × 32 B (4 KiB) | Gen12 / Xe_LPD (`12.0` / `13.0`) |
| `XeHpg` | Intel Arc Alchemist A310/A380/A580/A750/A770, A350M..A770M (DG2) | `12.55` (PCI ID) | SIMD8 / SIMD16 (XVE) | 128 × 32 B (256 large) | Xe_LPD (`13.0`) |
| `XeLpg` | Core Ultra 100 (Meteor Lake), Core Ultra 200H/S (Arrow Lake) | `12.70` / `12.71` / `12.74` | SIMD8 / SIMD16 (XVE) | 128 × 32 B (256 large) | Xe_LPD+ (`14.0`) |
| `Xe2Lpg` | Core Ultra 200V (Lunar Lake), Panther Lake (Xe3 forward-compat) | `20.04` / `30.00` | SIMD16 / SIMD32 (XVE) | 256 × 64 B (16 KiB) | Xe2_LPD (`20.0`) |
| `Xe2Hpg` | Intel Arc Battlemage B570 / B580 (BMG-G21) | `20.01` | SIMD16 / SIMD32 (XVE) | 256 × 64 B (16 KiB) | Xe2_HPD (`14.1`) |

## Driver index

| Consumer | Specification and register contract |
|---|---|
| PCI enumeration, BAR0/BAR2, Forcewake, GGTT & PPGTT | [PCI, Forcewake, GGTT & PPGTT](pci-and-gtt-ppgtt.md) · [PCI IDs](catalog/pci_ids.toml) · [IP versions](catalog/ip_versions.toml) |
| Command streamers, Execlists & GuC CTB submission | [Command streams, Execlists & GuC](command-stream-and-guc.md) |
| Shader compiler, EU/XVE 128-bit ISA & SWSB | [Intel EU / XVE ISA reference](eu-xve-isa.md) · [GPU profiles](catalog/gpus.toml) |
| Display pipes, UEFI GOP handoff & VSync page flips | [Display pipes and flips](display-pipes-and-flips.md) |
| x86_64 host platform (PCH, UART, VT-d, TSC, I/O) | [Intel PCH & x86_64 platform](intel-platform-pch.md) · [SoC catalog](catalog/socs.toml) |

## Clean-room driver architecture in MakepadOS

1. **`os/platforms/x86_64/intel/` (`makepad-os-intel`, `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`)** implements Intel PCI `0x8086` GPU identification (45+ IDs), `GMD_ID` probing, RAII Forcewake GT/Render/Media domain guards, BAR0 64-bit GGTT management, 4-level 48-bit PPGTT (`PML4 -> PDP -> PD -> PT`) with strict GPU W^X validation and `GFX_TLB_INV`, `RCS0`/`BCS0`/`CCS0` ring + Execlist submission and GuC CTB H2G/G2H packet framing, 3D/Blit/Compute state emission (`RENDER_SURFACE_STATE`, `3DSTATE_*`, `3DPRIMITIVE`, `XY_FAST_COLOR_BLT`, `COMPUTE_WALKER`), and Intel Display Pipe A..D UEFI GOP handoff + atomic `PLANE_SURF` VSync flips.
2. **`os/platforms/x86_64/intel_isa/` (`makepad-os-intel-isa`, `#![forbid(unsafe_code)]`)** compiles `makepad_shader::shader_ir` draw shaders and compute kernels straight to Intel Gen12 / Xe-HPG / Xe2 128-bit EU/XVE machine code with SWSB software scoreboard scheduling, packed into the fail-closed `MKPINT1` binary container.
3. **`os/relax_host/src/hal_intel.rs`** bridges `makepad-hal` (`backend_id::INTEL = 8`, `dialect::INTEL_XE = 8`) directly to `IntelDevice` over `KernelPalTable` PCIe BAR0/BAR2 + coherent DMA with zero software rasterizer fallback.

## Catalog semantics

- [SoCs](catalog/socs.toml) indexes Intel mobile/desktop/embedded platforms from Tiger Lake through Panther Lake by CPU microarchitecture, integrated GPU generation, PCH/tile architecture, memory bus, and display IP.
- [GPUs](catalog/gpus.toml) records each Intel GPU generation's ISA profile, EU/XVE native SIMD width, GRF file depth/width, SWSB width, LSC availability, and command streamer engines.
- [PCI IDs](catalog/pci_ids.toml) maps `0x8086:device_id` to canonical SKU names, `IntelGpuGen` variants, integrated/discrete classification, and expected `GMD_ID`.
- [IP versions](catalog/ip_versions.toml) specifies the `GMD_ID` bitfield layout and graphics/media/display IP version matrix across `12.0`, `12.55`, `12.70`, `12.71`, `20.01`, `20.04`, and `30.00`.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Physical boot validation on live Tiger/Alder/Meteor/Lunar Lake and Arc Alchemist/Battlemage silicon is pending; Forcewake ACK offsets, GuC-vs-Execlists pre-init state after UEFI GOP, multicast MCR steering on `XEHP_GFX_TLB_INV_CR`, and `PLANE_SURF` GGTT handoff offsets carry `HARDWARE VERIFY` annotations.
- [PROVISIONAL] Cold-boot GuC firmware loading (required on Xe-HPG/Xe-LPG/Xe2 when UEFI leaves GuC halted and Execlists disabled) is framed in [Command streams, Execlists & GuC](command-stream-and-guc.md) and awaits live silicon capture.

## Revision Log

- 2026-12-06 · r1 · Established clean-room Intel GPU (Gen12 / Xe-HPG / Xe-LPG / Xe2) and platform hardware library and catalogs.
