---
doc_id: nvidia.gb202-reservations
platform: nvidia
last_verified: 2026-12-12
revision: 3
confidence: PROVISIONAL
upstream_baseline: "NVIDIA 570.144 GSP-RM, NVIDIA 610.57.04 register references for comparison, Linux Nouveau/nova-core R570 references, PCIe Base Specification, AMD PG054 v3.3, ACPI 6.4"
applies_to: "GB202, PCI 10de:2b85, discrete cold boot with firmware scanout"
---

# GB202 memory reservations before GSP launch

[VERIFIED-HW] The [UEFI handoff](gb202-handoff.md) established a 32 GiB
BAR1 with a live scanout spanning aperture bytes [0, `0x1680000`).
The [FSP observation](gb202-gsp.md#fsp-transport-and-gsp-handoff) established
boot success and version 4.76. Neither observation by itself proves free GPU
memory ownership.

[COMMUNITY-RE] NVIDIA's [product specifications](https://www.nvidia.com/en-us/geforce/graphics-cards/compare/)
list 32 GB GDDR7 for this product. [NVIDIA SMI](https://docs.nvidia.com/deploy/nvidia-smi/index.html#fb-memory-usage)
accounts for framebuffer and BAR1 mappings separately. For an independent
comparison on the same board, [NVML memory information v2](https://docs.nvidia.com/deploy/nvml-api/latest/api/structnvmlMemory__v2__t.html)
reports physical total and driver/firmware reservation in bytes. Those
aggregate counts give no addresses or ownership on another boot.

## Host DMA sizing

[PROVISIONAL] With separate 4 KiB pages per object, the measured
[570.144 payloads](gb202-gsp.md#container-boundaries) and
[cold boot profile](gb202-gsp.md#cold-boot-and-dma-objects) occupy
**15,826 pages** (`0x3dd2000` bytes) in host memory. This count assumes framebuffer
FRTS, three logs and the [two shared queues](gb202-gsp.md#queue-geometry-and-ownership).
It excludes source containers, IOMMU tables, guard space and optional buffers.

| DMA objects | Pages |
|---|---:|
| RM image and three levels of page addresses | 15,513 + 1 + 1 + 31 |
| RM signature, bootloader payload and FMC image | 1 + 49 + 49 |
| WPR metadata, FMC arguments, LibOS list and RM arguments | 1 + 1 + 1 + 1 |
| Three logs, shared address list and two queues | 48 + 1 + 64 + 64 |

[COMMUNITY-RE] Page rounding changes backing size only. The FMC image
occupies 199,240 bytes and the bootloader payload 200,704 bytes. Each
needs a contiguous DMA range. The 256-byte WPR descriptor in host
memory describes a separate reservation in GPU memory.

## Host DMA admission, BusMaster and cache coherency

[VERIFIED-HW] Physical MakepadOS boots retained the firmware scanout,
reported IOMMU translation off, observed zero direct-map aliases across
all four probed BAR0 UC pages and all 5,760 BAR1 WC scanout pages, and
recorded the following PCI configuration words on the single-bridge route
whose memory windows covered BAR0, BAR1 and BAR3:

* Display function Command/Status (`0x04`): `0x00100003` (I/O and Memory Space enabled, **BusMaster bit 2 clear**).
* Immediate upstream bridge Command/Status (`0x04`): `0x00100007` (I/O, Memory and BusMaster enabled).
* Display function PCIe Device Control/Status (P+`0x08`): `0x000b2920` (Relaxed Ordering bit 4 clear, **Enable No Snoop bit 11 set**, Transactions Pending bit 21 clear).
* Display function PCIe Link Capabilities (P+`0x0c`): `0x0047f905`.
* Host RAM rehearsal for the R570 allocation profile passed twice, including blocks above 4 GiB, without exposing any address to the GPU.

[COMMUNITY-RE] The PCI Express [capability ID](https://edc.intel.com/content/www/us/en/design/publications/14th-generation-core-processors-ioe-p-registers/pci-express-capability-list-register-expcaplst-offset-80/)
is `0x10`. Let P be its validated byte offset in the display function's
conventional PCI configuration space. The [standard layout](https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf#page=380)
places Device Control and Device Status together at P+`0x08`, immediately
before Link Capabilities at P+`0x0c`. These offsets are independent of
BAR0 and the RM configuration mirror.

| Configuration dword | Bits in dword | Interpretation |
|---|---|---|
| Display function `0x04` | 1, 2 | [PCI Command](https://edc.intel.com/content/www/us/en/design/publications/core-processors-series-3-cfg-and-mem-registers/001/pci-command-pcicmd-offset-4/) enables memory responses and initiation of upstream memory requests (BusMaster) respectively. |
| Immediate upstream bridge `0x04` | 1, 2 | [Bridge Command](https://docs.amd.com/r/en-US/pg054-7series-pcie/Core-Response-to-Command-Register-Settings) enables downstream memory forwarding and upstream bus mastering respectively. |
| Display function P+`0x08` | 4, 11 | [Device Control](https://docs.amd.com/api/khub/documents/i5H6gUtR_mD96EDqiB2hvg/content#page=41) permits Relaxed Ordering and No Snoop respectively. A set bit gives permission without identifying the attributes of any particular transaction. |
| Same P+`0x08` | 21 | [Device Status bit 5](https://edc.intel.com/content/www/us/en/design/publications/core-processors-series-3-cfg-and-mem-registers/001/pci-express-device-status-register-devicests-0-2-0-pci-offset-7a/) reports outstanding non-posted requests. Zero cannot establish posted-write completion or a stopped engine. |

[COMMUNITY-RE] With PCI Command bit 2 (BusMaster) clear on the display
function, the GPU is architecturally forbidden from initiating upstream
PCIe memory reads or writes; neither FSP COT DMA nor GSP-RM queue DMA
can access host RAM until bit 2 is set on the display function (and on
every upstream bridge along the path, which already has bit 2 set).

[PROVISIONAL] Separate passive probes from active DMA launch:

1. **Passive probe phase:** Keep PCI Command bit 2 clear, verify P is
   dword-aligned with P+`0x0f` inside the first 256 bytes, preserve raw
   words, and never write Command/Status or resize BARs.
2. **Active launch gate:** Enable BusMaster (set bit 2 in display
   function `0x04`, preserving all other writable bits and not writing
   W1C status bits) only after all 15,826+ DMA pages are allocated,
   populated, pinned, disjoint from reserved/MMIO/aliased spans, and
   cache-synchronized. With IOMMU translation verified off and no active
   requester-remapping scope bound to this device, device-visible DMA
   addresses are 1:1 host physical addresses (64-bit addressing supported
   across COT, FMC args, WPR meta, radix tables, LibOS list and queues).
3. **Shutdown/abort:** Before unpinning or freeing any DMA buffer, execute
   the [GSP teardown sequence](gb202-gsp.md#safe-gsp-shutdown-and-recovery)
   and confirm engine halt; clear BusMaster (bit 2) if halting after an
   unrecoverable error before touching backing pages.

### FMC DMA target selectors and x86-64 cache coherency

[COMMUNITY-RE] The [cold FMC arguments](gb202-gsp.md#fmc-arguments) encode
`0` for local framebuffer, `1` for coherent system memory (PCIe snooped)
and `2` for noncoherent system memory (PCIe non-snooped). Both NVIDIA
570.144 and Nouveau `gh100.c` pass **`target = 1` (coherent)** for the
256-byte `GspFwWprMeta` descriptor (`bootGspRmParams.target`) and
**`target = 2` (noncoherent)** for the LibOS region-list pointer
(`gspRmParams.target`).

[PROVISIONAL] On x86-64, PCIe root complexes maintain hardware cache
coherency for snooped DMA transactions, **except** when a device emits a
PCIe TLP with the `No Snoop` attribute set — which Device Control bit 11
(`0x000b2920`) currently permits. If the GPU emits non-snooped TLPs for
`target = 2` surfaces (LibOS region list, `RMARGS`, logs, or noncoherent
buffers), dirty CPU WB cache lines will not be visible to the GPU and
stale CPU cache lines can mask GPU writes. Required clean-room
safeguards on x86-64:

* Flush all CPU-populated boot DMA buffers (`FMC image`, `FMC args`,
  `WPR meta`, `LibOS region list`, `RMARGS`, `radix tables`, `RM image`,
  `bootloader`, `RM signature`, and initial command queue slots/header)
  from CPU caches with `clflush`/`clflushopt` + `mfence` before writing
  FSP EMEM / command tail.
* Map ongoing bidirectional host DMA surfaces (the shared command/status
  queue ring, log buffers, USERD, and offscreen test semaphores/buffers)
  as coherent snooped memory (or explicitly flush before GPU publish and
  invalidate before CPU readback).
* Verify on silicon whether clearing Device Control bit 11 (`Enable No
  Snoop` = 0) and/or passing `target = 1` for `gspRmParams.target` is
  accepted by GB202 570.144 FMC without fault, while keeping explicit
  boot-time cache flushes regardless. [ACPI 6.4 §6.2.17](https://uefi.org/sites/default/files/resources/ACPI_Spec_6_4_Jan22.pdf#page=414)
  governs inherited platform coherency; verify the requester's IVRS scope
  independently when IOMMU tables are parsed.

## GB202 VRAM capacity, WPR1/WPR2 and VGA workspace registers

[COMMUNITY-RE] Aligned 32-bit BAR0 registers report physical framebuffer
capacity, Write-Protected Region (WPR) state, and legacy VGA workspace
placement across Hopper/Blackwell and open-source R570 references. All
offsets below are BAR0 byte offsets accessed via uncached (UC) 32-bit
reads. Any return matching `0xbadfxxxx` indicates a PRI timeout or
privilege-level denial and must be rejected as invalid.

| Register | BAR0 offset | Bitfields and decoding | Scope and provenance |
|---|---:|---|---|
| `NV_USABLE_FB_SIZE_IN_MB` (`NV_PGC6_AON_SECURE_SCRATCH_GROUP_42`) | `0x001183a4` | Full 32-bit usable framebuffer size directly in MiB (expected `0x00008000` = 32,768 MiB on a 32 GiB card). | [COMMUNITY-RE] GA102+, Hopper, Blackwell usable-FB query register written by early firmware/FSP. |
| `NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE` (legacy PFB block) | `0x00100ce0` | Bits `3:0` = `LOWER_SCALE`, bits `9:4` = `LOWER_MAG`, bit `30` = `ECC_MODE`. Raw bytes = `(LOWER_MAG << LOWER_SCALE) * 1 MiB`; if bit 30 is set, usable bytes = `raw / 16 * 15`. | [COMMUNITY-RE] Turing through Ada and `nova-core`; confirm on GB202 silicon whether populated or aliased. |
| `NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE` (high-PRI Blackwell block) | `0x001fa3e0` | Bits `3:0` = `LOWER_SCALE`, bits `27:4` = `LOWER_MAG`. Privilege mask at `0x001fa7c4`. | [COMMUNITY-RE] Published in [GB100 `dev_fb.h`](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/610.57.04/src/common/inc/swref/published/blackwell/gb100/dev_fb.h); confirm on GB202 silicon against `0x100ce0` and `0x1183a4`. |
| `NV_PFB_PRI_MMU_WPR1_ADDR_LO`, `_HI` | `0x001fa81c`, `0x001fa820` | Bits `31:4` hold `byte_addr >> 12` (alignment shift 12, physical bits `39:12`). Disabled reset sentinel: `LO` field `0x0fffffff`, `HI` field `0`. | [COMMUNITY-RE] Published in [GH100 `dev_fb.h`](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/610.57.04/src/common/inc/swref/published/hopper/gh100/dev_fb.h) (earlier TU102/GA102 placed WPR1 at `0x1fa80c`/`0x1fa810`). Privilege mask at `0x001fa7cc`. |
| `NV_PFB_PRI_MMU_WPR2_ADDR_LO`, `_HI` | `0x001fa824`, `0x001fa828` | Bits `31:4` hold `byte_addr >> 12` (`byte_addr = ((reg >> 4) as u64) << 12`, max 1 TiB). Lower bound is **inclusive**, upper bound is **exclusive** (`[lo, hi)`). Disabled reset sentinel: `LO` field `0x0fffffff`, `HI` field `0`. | [COMMUNITY-RE] Turing through Hopper/Blackwell (`gh100/dev_fb.h`, `nova-core`). Privilege mask at `0x001fa7cc`. |
| `NV_PDISP_VGA_WORKSPACE_BASE` | `0x00625f04` | Bit `3` = `STATUS_VALID`; bits `31:8` = `ADDR` (64 KiB-aligned workspace base in framebuffer). | [COMMUNITY-RE] PDISP workspace locator used to derive `vgaWorkspaceSize` when display is fused on. |

### Pre-launch WPR2 active check and Blackwell reset invariant

[COMMUNITY-RE] WPR2 is active whenever the decoded `NV_PFB_PRI_MMU_WPR2_ADDR_HI`
field (`(reg >> 4)`) is nonzero (and `LO <= HI`). On a clean cold boot before
FSP COT submission, `WPR2_ADDR_LO` bits `31:4` read `0x0fffffff` and
`WPR2_ADDR_HI` bits `31:4` read `0`.

[COMMUNITY-RE] **Critical GB202 invariant:** Unlike Turing, Ampere and Ada,
Hopper (`GH100`) and Blackwell (`GB202`) have **no** `booter_unload` SEC2
microcode binary to tear down an already-active WPR2 from host software. If
WPR2 is already active (`HI != 0`) at boot entry, FSP COT / GSP launch must
abort immediately — attempting to boot GSP with WPR2 already up fails with
`NV_ERR_RESET_REQUIRED` (`unexpected WPR2 already up`). Clearing a stale
WPR2 without a live GSP requires a PCIe Secondary Bus Reset (SBR) on the
upstream bridge or a full platform cold power cycle; ordinary Function Level
Reset (FLR) does not clear a locked WPR2.

### Passive VRAM capacity verification policy

[PROVISIONAL] Because NVIDIA's published Blackwell headers list both
`0x001183a4` (`NV_USABLE_FB_SIZE_IN_MB`) and two `LOCAL_MEMORY_RANGE`
locations (`0x00100ce0` vs `0x001fa3e0`), the first passive GB202 capacity
probe must read all three registers plus `WPR1_ADDR_LO/HI` (`0x1fa81c/20`),
`WPR2_ADDR_LO/HI` (`0x1fa824/28`), and `NV_PDISP_VGA_WORKSPACE_BASE`
(`0x625f04`) using single aligned 32-bit UC reads, log every raw dword,
reject any `0xbadfxxxx` or `0xffffffff` result, and verify that the
usable MiB register agrees with the active `LOCAL_MEMORY_RANGE` decode
and fits the physical board (32 GiB) before populating `GspFwWprMeta.fbSize`.

## Framebuffer sizing, FRTS end placement and scanout preservation

[COMMUNITY-RE] For the [revision 1 profile](gb202-gsp.md#wpr-revision-1),
the [LibOS heap dimensions](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gsp/gsp_fw_heap.h)
give 132 MiB (22 MiB OS + 14 MiB base RM + 96 MiB client) plus 96 KiB per
started GiB of physical framebuffer, with the allowance rounded up to whole
MiB. Any capacity above 21 GiB through 32 GiB yields a **135 MiB** protected
heap (`0x8700000`, `GspFwWprMeta` +128). The inverse calculation cannot
recover framebuffer capacity (+176).

[COMMUNITY-RE] The [chain-of-trust request](gb202-gsp.md#chain-of-trust-request)
takes **`frtsVidmemOffset`** (distance **downward from the end of physical
framebuffer**) at COT body +24 and **`frtsVidmemSize`** = 1 MiB (`0x100000`)
at body +32. In [WPR metadata](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/arch/nvalloc/common/inc/gsp/gsp_fw_wpr_meta.h),
`frtsOffset` (+152) and all other placement offsets start at zero under
GB20x implicit firmware placement, while `frtsSize` (+160) is `0x100000`,
`nonWprHeapSize` (+104) is `0x220000`, `vgaWorkspaceSize` (+192) is
`0x20000` (128 KiB, or up to `0x100000` when display workspace requires
1 MiB), and `pmuReservedSize` (+244) is `0x1820000`.

[PROVISIONAL] Top-of-VRAM reservation layout for discrete GB202 cold boot:

1. **Reference FRTS distance from FB end:** Non-WPR heap (`0x220000`) + PMU
   reservation (`0x1820000`) = `0x1a40000`, rounded up to 2 MiB alignment =
   **`0x1c00000`** (28 MiB below FB end).
2. **VGA workspace interaction:** When `NV_PDISP_VGA_WORKSPACE_BASE`
   (`0x625f04`) has bit 3 (`STATUS_VALID`) set and points near the top of
   VRAM, `vgaWorkspaceSize` covers `[vga_base, fb_end)` (typically
   `0x20000` [128 KiB], or fallback `0x100000` [1 MiB] when display is
   enabled without a reported top-of-VRAM address). Because `0x1c00000`
   leaves `0x1c0000` (1.75 MiB) of headroom above `0x1a40000`, it exceeds
   both `0x20000` and `0x100000` workspace sizes, though platform-specific
   end reservations or recovery margins in `kern_fsp_gh100.c` can add to
   the distance.
3. **Authoritative post-boot map:** After `GSP_INIT_DONE` (`0x1001`),
   query **`GET_GSP_STATIC_INFO` (RPC 65)** and read both
   `fbRegionInfoParams` (16-entry region table with `base`, `limit`,
   `reserved`, `bProtected`) and `fwWprLayoutOffset` (`nonWprHeapOffset`,
   `frtsOffset`) to obtain the exact usable VRAM bounds.

### Preservation of the UEFI GOP scanout at BAR1+0

[COMMUNITY-RE] On this 32 GiB card, FSP COT and GSP-RM place FRTS,
WPR2 (heap + RM ELF + bootloader ≈ 200 MiB), non-WPR heap, and PMU
reservations at the **top** of physical VRAM, far above the UEFI GOP
framebuffer at VRAM `[0, 0x1680000)` (~22.5 MiB at the bottom). However,
booting GSP-RM via FSP COT does **not** guarantee preservation of an
unregistered UEFI GOP scanout:

* `GspSystemInfo.bPreserveVideoMemoryAllocations` (+908) controls RM
  preservation of tracked video memory allocations across power/driver
  transitions (set `0` on discrete cold boot in Nouveau/open-RM); it does
  not register a raw pre-boot GOP surface.
* `GspFwWprMeta.vgaWorkspaceSize` (+192, `0x20000` or `0x100000`) reserves
  only the legacy VGA/EFI workspace scratch area, not a 22.5 MiB
  3440×1440 linear scanout.
* [PROVISIONAL] During early GSP-RM initialization (before native display
  modeset), early display-engine bring-up can reconfigure display heads or
  crossbar routing. Keep the diagnostic recovery console / Ethernet control
  independent of GOP scanout survival during the first GSP launch trial,
  and never allocate offscreen accelerator test buffers from raw BAR1
  offsets — allocate all GPU buffers through GSP-RM after verifying
  `fbRegionInfoParams`.

## Passive register evidence

[VERIFIED-HW] The GB202 FSP boot word at BAR0 `0xad00bc` read `0x000000ff`,
the FSP version at `0x8f0334` read `0x0000044c` (4.76), and channel-zero
head/tail pairs (`0x8f2c00/04`, `0x8f2c80/84`) read empty (`0x0`, `0x0`)
across two consecutive samples while firmware scanout remained active.
Reading EMEM data (`0x8f2ac4`) can advance cursors and remains outside
passive observation.

[COMMUNITY-RE] The GB202 [FSP boot word](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_therm_addendum.h)
at BAR0 `0xad00bc` reports success as a full 32-bit `0xff`, and the
[version](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_fsp_addendum.h)
at `0x8f0334` uses bits 11–8 (major) and 7–0 (minor). None of these
fields reports VRAM capacity or WPR2 carveout state; those require the
PFB/AON/PDISP reads listed above.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Confirm on physical GB202 silicon via single passive UC reads:
(1) exact raw values and host read permission (no `0xbadfxxxx`) for
`0x001183a4` (`NV_USABLE_FB_SIZE_IN_MB`), `0x00100ce0` vs `0x001fa3e0`
(`LOCAL_MEMORY_RANGE`), `0x001fa81c/20` (`WPR1_ADDR_LO/HI`),
`0x001fa824/28` (`WPR2_ADDR_LO/HI`), and `0x00625f04`
(`NV_PDISP_VGA_WORKSPACE_BASE`); (2) whether `frtsVidmemOffset = 0x1c00000`
and `vgaWorkspaceSize = 0x20000` (vs `0x100000`) are accepted by GB202
570.144 FSP COT v2 and whether the BAR1+0 firmware scanout survives
undisturbed through `GSP_INIT_DONE`; (3) whether clearing PCIe Device
Control bit 11 (`Enable No Snoop`) or keeping `clflushopt` + `mfence` on
`target = 2` surfaces is sufficient for clean FMC/GSP-RM DMA visibility
under x86-64 with IOMMU off; and (4) the exact ACPI IVRS requester scope
for the display function.

## Revision Log

- 2026-12-12 · r1 · Counted host DMA pages and separated firmware placement inputs from observable GB202 status.
- 2026-12-12 · r2 · Bounded passive PCIe checks for host DMA permission and ordering.
- 2026-12-12 · r3 · Documented GB202 VRAM capacity registers (`0x1183a4`, `0x100ce0`, `0x1fa3e0`), WPR1/WPR2 decoding and no-`booter_unload` invariant, `NV_PDISP_VGA_WORKSPACE_BASE` (`0x625f04`), FRTS end placement vs GOP scanout preservation, and PCI BusMaster / x86-64 `No Snoop` cache coherency rules.
