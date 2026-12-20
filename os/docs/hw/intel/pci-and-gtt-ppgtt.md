---
doc_id: intel.pci-and-gtt-ppgtt
platform: intel
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public Intel Graphics PRMs (Gen12/Xe-LP, Xe-HPG, Xe-LPG, Xe2) and Linux i915/xe MMIO/PPGTT headers, 2026-12-06"
applies_to: "Intel Gen12 / Xe-LP, Xe-HPG (Alchemist), Xe-LPG/LPG+ (Meteor/Arrow Lake), and Xe2 (Lunar Lake / Battlemage / Panther Lake)"
---

# PCI enumeration, BAR0/BAR2, Forcewake, GGTT, and 4-Level PPGTT

## 1. PCIe Identity and BAR Layout

Intel display controllers appear under PCI vendor `0x8086` and class `0x03` (`0x0300` VGA controller or `0x0380` Display controller):

| BAR | Name | Caching | Purpose |
|---|---|---|---|
| BAR0 (64-bit) | `GTTMMADR` | Uncached (MMIO) + WC/UC (GGTT) | Combined MMIO + GGTT aperture (typically 16 MiB total: lower half `0x0000_0000..bar0_size/2` = MMIO registers; upper half `bar0_size/2..bar0_size` = 64-bit GGTT PTE array). |
| BAR2 (64-bit, prefetchable) | `GMADR` (iGPU) / `LMEM` (dGPU) | Write-Combining (`WC`) | CPU-visible graphics aperture on iGPUs (256 MiB..4 GiB), or discrete VRAM (`LMEM`, up to 16 GiB via Resizable BAR) on Arc Alchemist/Battlemage. |
| BAR4 | I/O (legacy iGPU) | Unused | Legacy VGA I/O port bar; unused by MakepadOS. |

Before touching any MMIO register, the host enables `PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER` in PCI `COMMAND` (`0x04`).

## 2. `GMD_ID` Hardware Discovery

Starting with Xe-LPG (`Meteor Lake`, IP `12.70`), Intel exposes a dedicated hardware IP-version register (`GMD_ID`) instead of relying solely on PCI Device IDs:

- Graphics `GMD_ID`: MMIO `0x0000_0D8C`
- Media `GMD_ID`: MMIO `0x001C_0D8C`
- Display `GMD_ID`: MMIO `0x0005_10A0` (Xe_LPD+ / Xe2_LPD)

Bit layout of a 32-bit `GMD_ID` word:
- `[31:22]`: `arch_id` (major IP version: `12`, `20`, `30`)
- `[21:14]`: `release_id` (minor IP version: `0`, `55`, `70`, `71`, `74`, `1`, `4`)
- `[5:0]`: `revision_step` (silicon stepping)

On Gen12 Xe-LP (`12.00`/`12.10`) and Xe-HPG (`12.55`), `0x0D8C` reads zero or reserved; the driver falls back cleanly to the PCI Device ID profile table (`os/platforms/x86_64/intel/src/pci.rs`).

## 3. Forcewake Power Domains (`GT`, `Render`, `Media`)

Intel GT cores aggressively power-gate into RC6 sleep between bursts. Reads from power-gated GT/Engine registers return `0` or `0xFFFF_FFFF` unless the corresponding **Forcewake** domain is held.

Forcewake request registers use Intel's **masked write** convention:
- Acquire bit `k`: write `((1 << k) << 16) | (1 << k)` (for bit 0: `0x0001_0001`).
- Release bit `k`: write `(1 << k) << 16` (for bit 0: `0x0001_0000`).

| Domain | Request MMIO | ACK Status MMIO | Coverage |
|---|---|---|---|
| Render | `0x0000_A278` | `0x0000_0D84` | `RCS0`, 3D pipeline, EU/XVE state, render caches |
| GT / Blitter / Common | `0x0000_A188` | `0x0013_0044` | `BCS0`, `CCS0`, `GMD_ID`, `GFX_TLB_INV`, GuC, L3/GAM |
| Media (VDBOX0) | `0x0000_A540` | `0x0000_0D50` | Media video decode/encode engines |

`[PROVISIONAL]` **HARDWARE VERIFY**: On Xe-LPG / Xe2 multi-tile packages, confirm whether `FORCEWAKE_ACK_GT` stays at `0x130044` for primary GT0 and verify ACK latency under cold RC6 exit (MakepadOS bounds polling to 50 ms with RAII release on `Drop`).

## 4. Global GTT (`GGTT`)

The GGTT maps a 32-bit GPU global address space (`0..4 GiB`, 4 KiB pages) used by hardware structures that cannot live exclusively in PPGTT:
- Display scanout framebuffers (`PLANE_SURF` takes a 4 KiB-aligned GGTT offset!)
- Engine ring buffers (`RING_START`), HW Status Pages (`RING_HWS_PGA`), Logical Ring Contexts (`LRCA`), and GuC CTB descriptors.

Each 64-bit GGTT PTE lives at `BAR0_GGTT_BASE + (ggtt_va >> 12) * 8`:
- Bit `0`: `PRESENT` (`1`)
- Bit `1`: `LOCAL_MEM` (`1` on discrete LMEM, `0` for host system RAM)
- Bits `[47:12]`: 4 KiB-aligned physical address
- PAT bits (`[4:3]` / Xe2 `[6:3]`): Write-Back / Write-Combining / Uncached memory attributes.

## 5. 4-Level 48-bit PPGTT (`PML4 -> PDP -> PD -> PT`) and GPU W^X

Each hardware execution context (and isolated MakepadOS domain) owns a 4-level 48-bit Per-Process GTT (`PML4 -> PDP -> PD -> PT`), indexed by 9 bits per level (`[47:39]`, `[38:30]`, `[29:21]`, `[20:12]`, 512 × 64-bit entries per 4 KiB table).

MakepadOS enforces **strict GPU W^X** across every PPGTT mapping:
- Shader code pages (`SHADER_RX` / `LMEM_RX`): `PRESENT | EXECUTABLE`, `WRITABLE = 0` (`RW` bit cleared).
- Read-only DMA buffers (`DMA_RO`): `PRESENT`, `WRITABLE = 0`, `EXECUTABLE = 0`.
- Read-write targets & storage buffers (`DMA_RW` / `LMEM_RW`): `PRESENT | WRITABLE`, `EXECUTABLE = 0`.
- Any attempt to map a page with both `WRITABLE` and `EXECUTABLE` fails immediately with `IntelError::WxViolation`.

## 6. TLB Invalidation (`GFX_TLB_INV`)

After updating PPGTT entries, the driver invalidates GPU TLBs under `ForcewakeDomain::Gt`:
- Gen12 / Xe-HPG: write `0x0000_0001` to `GEN12_GFX_TLB_INV_CR` (`0xCED8`) and `GEN12_BLT_TLB_INV_CR` (`0xCEDC`), then poll until bit `0` clears.
- Xe-LPG / Xe2 (`GMD_ID >= 12.70`): write `0x0000_0001` to `XEHP_GFX_TLB_INV_CR` (`0xCEF8`) and poll until bit `0` clears (`HARDWARE VERIFY` MCR multicast steering on multi-slice parts).

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Exact PAT index table programming (`PAT_INDEX(0..15)` at `0x4800..0x483C`) for non-coherent vs 1-way coherent system RAM on Meteor Lake and Lunar Lake needs live-silicon verification.
- [PROVISIONAL] Multicast register (`MCR`) steering (`MCR_SELECTOR` `0x0FDC`) around `XEHP_GFX_TLB_INV_CR` (`0xCEF8`) requires live verification on multi-DSS Battlemage hardware.

## Revision Log

- 2026-12-06 · r1 · Initial PCI, BAR0/BAR2, Forcewake, GGTT, and 4-level 48-bit PPGTT specification.
