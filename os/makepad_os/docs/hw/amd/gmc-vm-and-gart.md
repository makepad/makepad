---
doc_id: amd.gmc-vm-and-gart
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public AMD GFX9/10/11 GMC and VMHUB register reference, 2026-12-06"
applies_to: "GMC v9, v10, v11, v12 (GFX9..GFX12)"
---

# GMC, 4-Level GPU Virtual Memory, and GART

The Graphics Memory Controller (**GMC**) consists of two translation hubs: **GCVM** (serving Graphics/Compute CP, Shader cores, and L2) and **MMHUB** (serving SDMA, VCN, and DCN). Both share the identical 48-bit 4-level page-table walk hardware and support 16 concurrent Virtual Memory IDs (**VMID 0..15**).

## Address space partitioning

| VMID | Role in MakepadOS | Depth | Fault isolation |
|---|---|---|---|
| `VM_CONTEXT0` | Kernel / driver GART & ring buffers, shared scanout framebuffer, SDMA staging | 4-level (or 1-level flat GART) | Privileged driver context |
| `VM_CONTEXT1..15` | Per-domain isolated GPU address spaces (`AmdDevice::create_domain_vm`) | 4-level 48-bit (`PDB2 -> PDB1 -> PDB0 -> PTB`) | Per-VMID hardware fault reporting & GPU W^X |

### APU carved-out framebuffer aperture and coherent host RAM DMA

On AMD Embedded APUs (Raven through Strix Point), UEFI reserves a contiguous region of physical DRAM as UMA VRAM and programs:
- `MC_VM_FB_LOCATION_BASE` / `MC_VM_FB_LOCATION_TOP` (in units of 16 MiB) defining the GPU MC address window of VRAM.
- `MC_VM_AGP_BOT` / `MC_VM_AGP_TOP` (optional direct physical aperture).
- System RAM allocated via `KernelPalTable::dma_alloc` is mapped into GPU VM page tables with `PTE_SYSTEM | PTE_SNOOPED` so the GPU performs cache-coherent PCIe/Infinity Fabric reads and writes directly into host DRAM with zero staging copy.

## 4-level 48-bit GPU page table format

A 48-bit GPU virtual address `va` (`0..0x0000_FFFF_FFFF_FFFF`, 4 KiB pages) indexes four 512-entry 4 KiB tables (`9 + 9 + 9 + 9 + 12 = 48 bits`):
- `PDB2` index: `(va >> 39) & 0x1FF`
- `PDB1` index: `(va >> 30) & 0x1FF`
- `PDB0` index: `(va >> 21) & 0x1FF`
- `PTB` index: `(va >> 12) & 0x1FF`
- Page offset: `va & 0xFFF`

### 64-bit PDE / PTE bit layout

| Bit(s) | Name | Meaning |
|---|---|---|
| `0` | `PTE_VALID` | Entry is valid; `0` raises a VM L2 protection fault |
| `1` | `PTE_SYSTEM` | `1` = host system memory (PCIe / coherent Infinity Fabric); `0` = local VRAM |
| `2` | `PTE_SNOOPED` | `1` = snoop CPU caches (coherent DMA on x86_64) |
| `3` | `PTE_TMZ` | Trusted Memory Zone (must be `0` for normal surfaces) |
| `4` | `PTE_EXECUTABLE` | Instruction fetch allowed (set ONLY on shader code pages; clear on data for GPU W^X) |
| `5` | `PTE_READABLE` | Read permission |
| `6` | `PTE_WRITEABLE` | Write permission (clear on shader code pages and read-only DMA buffers) |
| `11:7` | `PTE_FRAGMENT` | Hardware TLB coalescing fragment size (`0` = 4 KiB, `9` = 2 MiB) |
| `47:12` | `PHYS_ADDR` | 4 KiB-aligned physical address (host bus PA when `PTE_SYSTEM=1`, VRAM MC offset when `0`) |
| `51` | `PTE_PRT` | Partially Resident Texture (unmapped reads return 0 instead of faulting) |
| `54` | `PDE_IS_PTE` | On `PDB0`, allows 2 MiB huge-page leaf mapping directly |
| `58:57` | `PTE_MTYPE` | Memory cacheability type (`0 = NC`, `1 = RW`, `2 = CC`, `3 = UC`) |

## Programming `VM_CONTEXTx` and TLB invalidation

For each active `vmid` (`0..=15`):
1. Write `VM_CONTEXT{vmid}_PAGE_TABLE_START_ADDR_LO32/HI32` (`0` in 4 KiB pages) and `END_ADDR_LO32/HI32` (`(1 << 36) - 1` for full 48-bit space).
2. Write `VM_CONTEXT{vmid}_PAGE_TABLE_BASE_ADDR_LO32/HI32` with the physical address of the root `PDB2` page (plus `PTE_SYSTEM | PTE_SNOOPED` bits in the low bits when `PDB2` lives in host DMA memory).
3. Write `VM_CONTEXT{vmid}_CNTL`: `ENABLE_CONTEXT = 1`, `PAGE_TABLE_DEPTH = 3` (4-level walk: `PDB2 -> PDB1 -> PDB0 -> PTB`), `RANGE_PROTECTION_FAULT_ENABLE_DEFAULT = 1`, `DUMMY_PAGE_PROTECTION_FAULT_ENABLE_DEFAULT = 1`, `PDE0_PROTECTION_FAULT_ENABLE_DEFAULT = 1`, `VALID_PROTECTION_FAULT_ENABLE_DEFAULT = 1`, `READ_PROTECTION_FAULT_ENABLE_DEFAULT = 1`, `WRITE_PROTECTION_FAULT_ENABLE_DEFAULT = 1`, `EXECUTE_PROTECTION_FAULT_ENABLE_DEFAULT = 1`.
4. After any page-table modification, flush GPU TLBs on both GCVM and MMHUB:
   - Write `VM_INVALIDATE_ENG0_REQ = (1 << vmid) | (2 << 17)` (`INVALIDATE_L2_PTES | INVALIDATE_L2_PDE0..2 | FLUSH_TYPE = ALL`).
   - Poll `VM_INVALIDATE_ENG0_ACK` until `(ack & (1 << vmid)) != 0`.

## HDP write-combining coherency flush

CPU writes to write-combining BAR0 VRAM pass through the Host Data Path (**HDP**). Before kicking SDMA or CP rings that read freshly written BAR0 memory, write `0` to `HDP_MEM_COHERENCY_FLUSH_CNTL` (or `BIF_BX_PF0_HDP_MEM_COHERENCY_FLUSH_CNTL`) and read it back as a PCIe posting barrier.

## Open Unknowns & Active RE Frontier

- [HARDWARE VERIFY] On GFX11/11.5 APUs, verify whether `VM_CONTEXT0` preserves UEFI GOP's live scanout translation if DCN continues scanning out through `MC_VM_FB_LOCATION_BASE` during early driver init.
- [PROVISIONAL] Exact `MTYPE_CC` vs `MTYPE_NC` cacheability flags on GFX12 (RDNA4) use shifted bit positions in the upper PTE word.

## Revision Log

- 2026-12-06 · r1 · Documented 4-level 48-bit GPU VM PTE layout, VMID 0..15 context programming, TLB flush, and HDP coherency.
