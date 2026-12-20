---
doc_id: nvidia.gb202-compute-3d
platform: nvidia
last_verified: 2026-12-13
revision: 2
confidence: COMMUNITY-RE
upstream_baseline: "NVIDIA open-gpu-kernel-modules 570.144; Linux mainline Nouveau r535/r570 GR/FIFO/MMU; Mesa NVK/NAK Blackwell class headers (clcec0.h, clcec0qmd.h, clce97.h, clcb97sph.h, clcb97tex.h, cl9097tex.h, gh100/dev_mmu.h); NVIDIA Compute Capability 12.0 architectural documentation"
applies_to: "GB202, PCI 10de:2b85, discrete GPU, Blackwell SM120, GSP firmware 570.144.00"
---

# GB202 GR0 Compute (`0xcec0`) and 3D (`0xce97`) Hardware Contract

This document specifies the bare-metal R570.144 GSP-RM and hardware pushbuffer
interfaces for the GB202 Graphics engine (`GR0`, `NV2080_ENGINE_TYPE_GR0 = 0x01`),
SM120 compute dispatch (`BLACKWELL_COMPUTE_B`, class `0xcec0`, `QMDV05_00`),
and minimal 3D rendering (`BLACKWELL_B`, class `0xce97`, SPH v4). All offsets,
bitfields, enum values, and sequences are factual hardware interoperability
contracts extracted from public MIT/upstream headers and architectural
specifications. Channel transport, `0xca6f` allocation, `NV_MMU_VER3` paging,
and BAR0 `0x00bb0090` doorbell rules are defined in [gb202-gsp.md](gb202-gsp.md).

## 1. GR0 Multi-Buffer Context Promotion on R570.144 GSP-RM

Unlike Copy Engines (`0xcab5`, stateless) or single-buffer Falcon engines
(`0xcfb7` NVENC, which promote one 4 KiB buffer via `0x2080012b` with
`entryCount = 0`), GB202 `GR0` requires:

1. Querying the R570.144 static GR context-buffer size/alignment table via
   `0x20800a32`.
2. Performing a **one-time golden context initialization** on a temporary
   privileged `GR0` channel (allocating and promoting all global + golden
   context buffers in VRAM, creating `0xce97` once to trigger FECS golden
   image capture in GSP-RM, then freeing the temporary channel while keeping
   the global VRAM buffers resident).
3. Promoting a **per-channel 8-buffer list** (`MAIN`, `PATCH`, plus the 6
   shared global VRAM buffers) into each user `GR0` channel's `NV_MMU_VER3`
   VASpace with **`PRIVILEGE`** PTE PCF flags before allocating `0xcec0`
   and/or `0xce97`.

### 1.1 GB202 GR0 RM classes and subchannels

[COMMUNITY-RE] Verified against Linux Nouveau `subdev/gsp/rm/gb20x.c`,
`subdev/gsp/rm/engine.c`, `open-gpu-kernel-modules` `570.144`
`g_gpu_class_list.c` / `g_sdk-structures.h`, and Mesa `headers/nv_push.h`:

| Role | Class name | Hex ID | Parent | `GSP_RM_ALLOC` `paramsSize` | Default `GR0` pushbuffer subchannel |
|---|---|---:|---|---:|---:|
| 3D engine | `BLACKWELL_B` | `0xce97` | `0xca6f` channel | **0 bytes** (`NV_GR_ALLOCATION_PARAMETERS` optional / unused by Nouveau) | `0` (`SUBC_3D`) |
| Compute engine | `BLACKWELL_COMPUTE_B` | `0xcec0` | `0xca6f` channel | **0 bytes** (`NV_GR_ALLOCATION_PARAMETERS` optional / unused by Nouveau) | `1` (`SUBC_COMPUTE`) |
| Inline-to-Memory | `BLACKWELL_INLINE_TO_MEMORY_A` | `0xcd40` | `0xca6f` channel | 0 bytes | `2` (`SUBC_I2M`) |
| 2D engine | `FERMI_TWOD_A` | `0x902d` | `0xca6f` channel | 0 bytes | `3` (`SUBC_2D`) |

* **Note on `NV_GR_ALLOCATION_PARAMETERS` (16 bytes, `0x10`):** In `570.144`
  `g_sdk-structures.h` (`NV_GR_ALLOCATION_PARAMETERS_v1A_17`), the optional GR
  allocation parameter struct is `{ u32 version; u32 flags; u32 size; u32 caps; }`
  (used for legacy/vGPU compute/GR capability overrides). On bare-metal R570.144
  GSP-RM, Nouveau (`rm/engine.c` `nvkm_rm_engine_obj_new` and `r535/gr.c`
  `r535_gr_oneinit`) passes **`paramsSize = 0`** (zero payload bytes) when
  allocating both `0xce97` and `0xcec0` under a `GR0` `0xca6f` channel.
* **Single channel for compute + 3D:** Both `0xce97` (subchannel `0`) and
  `0xcec0` (subchannel `1`) may be allocated as children of the same `GR0`
  `0xca6f` channel (`engineType = 0x01`), or on separate `GR0` channels that
  share the same 6 global GR context VRAM buffers.
* **GR0 runlist & `RM_ENGINE_TYPE`:** From `0x20801112`
  (`FIFO_GET_DEVICE_INFO_TABLE`, see [gb202-gsp.md](gb202-gsp.md)), locate the
  entry with `engineData[2] == 0x01` (`RM_ENGINE_TYPE_GR0`, also
  `NV2080_ENGINE_TYPE_GR0 = 0x01`) and read its hardware **`runlist_id`** at
  `engineData[3]` (cross-checked via `0x20800179` with `engineType = 0x01`).
  The GB202 doorbell token written to BAR0 `0x00bb0090` is
  `0x40000000 | ((runlist_id & 0x3fff) << 16) | (hw_chid & 0xffff)`.

### 1.2 GR context buffer size/alignment query (`0x20800a32`)

[COMMUNITY-RE] Verified verbatim against Linux Nouveau `r570/nvrm/gr.h` and
`r570/gr.c` (`r570_gr_get_ctxbufs_and_zcull_info`):

* **Control ID:** `NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO` = **`0x20800a32`**
* **Target object:** `hSubdev` (`0x2080`)
* **CRITICAL R570.144 Payload Size:** **`1,664` bytes (`0x680`)** — NOT R535's
  1,600 bytes. R570.144 expanded
  `NV2080_CTRL_INTERNAL_ENGINE_CONTEXT_PROPERTIES_ENGINE_ID_COUNT` from `0x19`
  (25) to **`0x1a` (26)** by appending `GRAPHICS_SETUP = 0x19`.
* **Wire layout (little-endian):**
  * `engineContextBuffersInfo[8]` (`NV2080_CTRL_INTERNAL_GR_MAX_ENGINES = 8`,
    stride `208` bytes = `26 * 8`). Non-MIG `GR0` is index `0` (bytes
    `0x000..0x0d0`).
  * Each `engine[i]` (`i in 0..26`) at offset `i * 8` is:
    * `+0` (`u32`): `size` (bytes; `0` means buffer not used on this GPU)
    * `+4` (`u32`): `alignment` (bytes)

Relevant `engine[i]` query indices (`NV0080_CTRL_FIFO_GET_ENGINE_CONTEXT_PROPERTIES_ENGINE_ID_*`)
and their mapping to `NV2080_CTRL_GPU_PROMOTE_CTX_BUFFER_ID_*`:

| Query index `i` | Query ID name | `promoteEntry.bufferId` | `bufferId` name | Global | `init` (`bInitialize`) | `ro` (PTE RO) | Allocation size & VA alignment rule |
|---:|---|---:|---|---:|---:|---:|---|
| `0x00` | `GRAPHICS` | `0` | `MAIN` | no | **yes** | no | **`ALIGN(size, 0x1000) + 64 * 0x1000`** (+256 KiB for per-subcontext headers) |
| `0x10` | `GRAPHICS_PATCH` | `2` | `PATCH` | no | **yes** | no | `size` |
| `0x11` | `GRAPHICS_BUNDLE_CB` | `3` | `BUFFER_BUNDLE_CB` | **yes** | no | no | `size` |
| `0x0d` | `GRAPHICS_PAGEPOOL` | `4` | `PAGEPOOL` | **yes** | no | no | `size` |
| `0x13` | `GRAPHICS_ATTRIBUTE_CB` | `5` | `ATTRIBUTE_CB` | **yes** | no | no | `size`; **VA alignment = `next_pow2(size)`** (`1 << ceil(log2(size))`) |
| `0x14` | `GRAPHICS_RTV_CB_GLOBAL` | `6` | `RTV_CB_GLOBAL` | **yes** | no | no | `size` |
| `0x17` | `GRAPHICS_FECS_EVENT` | `9` | `FECS_EVENT` | **yes** | **yes** | no | `size` |
| `0x18` | `GRAPHICS_PRIV_ACCESS_MAP` | `10` | `PRIV_ACCESS_MAP` | **yes** | **yes** | **yes** | `size`; **`bNonmapped = 1` during golden init, `0` on user channels** |
| *(from `0x18`)* | *(synthesized copy of `0x18`)* | `11` | `UNRESTRICTED_PRIV_ACCESS_MAP` | **yes** | **yes** | **yes** | Same `size` & alignment as `0x18`; **promoted ONLY during golden init; omitted on user channels** |

Other defined `NV2080_CTRL_GPU_PROMOTE_CTX_BUFFER_ID_*` values (unused in
non-GFXP, non-PM bare-metal bring-up): `PM = 1`, `GFXP_POOL = 7`,
`GFXP_CTRL_BLK = 8`, `GLOBAL_PRIV_ACCESS_MAP = 12`, `MAX_ENTRIES = 16`.
Query index `0x08` (`GRAPHICS_ZCULL`) reports ZCULL ctxsw size/alignment if
ZCULL context switching is used; `0x15`/`0x16` (`GFXP_POOL`/`GFXP_CTRL_BLK`)
are graphics preemption buffers not required for compute or basic 3D.

* **Sizing and alignment rules (`r535_gr_get_ctxbuf_info`):**
  * Skip any table entry whose queried `size == 0`.
  * For `MAIN` (`bufferId = 0`), add `64 * 0x1000` (`0x40000`, 256 KiB) after
    4 KiB alignment: `alloc_size = align_up(queried_size, 0x1000) + 0x40000`.
    Promote `entry.size = alloc_size` (the full allocated size).
  * Page/alignment selection: `page_shift = 21` (2 MiB) if `alloc_size >= 2 MiB`,
    `16` (64 KiB) if `alloc_size >= 64 KiB`, else `12` (4 KiB). All buffers
    except `ATTRIBUTE_CB` use `va_align = max(queried_alignment, 1 << page_shift)`;
    **`ATTRIBUTE_CB` (`bufferId = 5`) requires power-of-two VA alignment
    `va_align = next_pow2(alloc_size)`**.
  * Every buffer with `init == true` (`MAIN`, `PATCH`, `FECS_EVENT`,
    `PRIV_ACCESS_MAP`, `UNRESTRICTED_PRIV_ACCESS_MAP`) must be **zero-filled
    in VRAM (`FB[1]`)** before `PROMOTE_CTX` (e.g., via `0xcab5` Copy Engine).

### 1.3 `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`) wire layout for GR0

[COMMUNITY-RE] Verified verbatim against `570.144` `g_sdk-structures.h`
(`NV2080_CTRL_GPU_PROMOTE_CTX_PARAMS_v1A_20`) and Linux Nouveau `r535/gr.c`
(`r535_gr_promote_ctx`):

* **Control ID:** `0x2080012b` (`NV2080_CTRL_CMD_GPU_PROMOTE_CTX`)
* **Target object:** `hSubdev` (`0x2080`)
* **Total payload size:** **`560` bytes (`0x230`)** = 48-byte header +
  `16 * 32`-byte `promoteEntry[16]`:
  * `+0x00` (`u32`): `engineType` = **`1`** (`NV2080_ENGINE_TYPE_GR0`)
  * `+0x04` (`u32`): `hClient` = root client handle (`0x0000` `NV01_ROOT`)
  * `+0x08` (`u32`): `hChClient` = channel's client handle (same `hClient`)
  * `+0x0c` (`u32`): `hObject` = `hChannel` (`0xca6f` handle)
  * `+0x10` (`u32`): `hVirtMemory` = `0`
  * `+0x14` (`u32`): pad = `0`
  * `+0x18` (`u64`): `virtAddress` = `0` (unused when `entryCount > 0`)
  * `+0x20` (`u64`): `size` = `0` (unused when `entryCount > 0`)
  * `+0x28` (`u32`): `entryCount` = number of populated entries (`9` on golden
    init, `8` on user channels assuming all 8 queried sizes are non-zero)
  * `+0x2c` (`u32`): pad = `0`
  * `+0x30 + k * 0x20` (`32` bytes each, `k in 0..entryCount`):
    * `+0x00` (`u64`): `gpuPhysAddr` — physical VRAM byte address in `FB[1]`
      when `bInitialize == 1`, else `0`
    * `+0x08` (`u64`): `gpuVirtAddr` — mapped GPU VA in the channel's VASpace
      when `bNonmapped == 0`, else `0`
    * `+0x10` (`u64`): `size` — buffer byte size when `bInitialize == 1`, else `0`
    * `+0x18` (`u32`): `physAttr` — **`4`** when `bInitialize == 1`, else `0`
      (`r535/gr.c` hardcodes `entry->physAttr = 4` for contiguous VRAM context
      buffers; exact RM `NV2080_CTRL_GPU_PROMOTE_CTX_BUFFER_ENTRY` bitfield
      macro names are not in the sparse `570.144` tree and are tracked in
      `Open Unknowns`)
    * `+0x1c` (`u16`): `bufferId` — from table in Section 1.2 (`0, 2, 3, 4, 5, 6, 9, 10, [11]`)
    * `+0x1e` (`u8`): `bInitialize` — **`1`** on golden init whenever
      `entry.init == true` (`MAIN`, `PATCH`, `FECS_EVENT`, `PRIV_ACCESS_MAP`,
      `UNRESTRICTED_PRIV_ACCESS_MAP`); **`1`** on user channels **only** for
      non-global `MAIN` (`0`) and `PATCH` (`2`), and **`0`** for all 6 reused
      global buffers
    * `+0x1f` (`u8`): `bNonmapped` — **`1`** on golden init **only** for
      `PRIV_ACCESS_MAP` (`10`) (leaving `gpuVirtAddr = 0`), **`0`** for all
      other golden entries and **`0`** for all 8 user-channel entries

### 1.4 GPC / TPC topology queries (`0x20800137`, `0x20800138`)

[COMMUNITY-RE] Verified verbatim against Linux Nouveau `r570/nvrm/gr.h` and
`r570/gr.c` (`r570_gr_gpc_mask`, `r570_gr_tpc_mask`):

* **`NV2080_CTRL_CMD_GPU_GET_FERMI_GPC_INFO` (`0x20800137`, 4 bytes, target = `hSubdev`):**
  * `+0` (`u32`, out): `gpcMask` (bitmask of active GPCs on the GPU).
* **`NV2080_CTRL_CMD_GPU_GET_FERMI_TPC_INFO` (`0x20800138`, 8 bytes, target = `hSubdev`):**
  * `+0` (`u32`, in): `gpcId` (bit index from `gpcMask`).
  * `+4` (`u32`, out): `tpcMask` (bitmask of active TPCs in `gpcId`).
* **Total TPC / SM count:** Sum `popcount(tpcMask)` across all set bits in
  `gpcMask`. On GB202 (SM120), each TPC contains 2 SMs (`mp_per_tpc = 2`,
  `max_warps_per_sm = 48`).

### 1.5 `NV_MMU_VER3` PTE / PCF flags for GR context, shader code, and RO buffers

[COMMUNITY-RE] Verified verbatim against Mesa `hwref/hopper/gh100/dev_mmu.h`
and Linux Nouveau `mmu/vmmgh100.c` (`gh100_vmm_valid`). `NV_MMU_VER3_PTE` has
**no execute/NX bit** — SM instruction fetch (I-cache) reads executable SASS
binaries from any valid regular cached/RO/RW VRAM or sysmem PTE. However,
**GR context buffers MUST use `PRIVILEGE` PCF encodings** (`priv = 1` in
`r535/gr.c`), or FECS context load faults:

| Purpose | Aperture (`bits 2:1`) | `NV_MMU_VER3_PTE_PCF` (`bits 7:3`) | PTE low byte (`kind = 0`, `valid = 1`) | Notes |
|---|---|---|---|---|
| Normal user RW VRAM / SASS code / QMD / CB | `0` (`VID`) | `0x10` (`REGULAR_RW_ATOMIC_CACHED_ACD`) | **`0x81`** | `[VERIFIED-HW]` on CE/NVENC; valid for executable SASS |
| Block-linear VRAM (RT / textures / NVENC) | `0` (`VID`) | `0x10` (`REGULAR_RW_ATOMIC_CACHED_ACD`) | **`0x681`** (`kind = 6`) | `[VERIFIED-HW]` on `0xcab5`/`0xcfb7` |
| Read-only user VRAM (optional for SASS/CB) | `0` (`VID`) | `0x14` (`REGULAR_RO_ATOMIC_CACHED_ACD`) | **`0xa1`** | Hardware write-protected regular page |
| **GR context buffer RW (VRAM)** | `0` (`VID`) | **`0x12`** (`PRIVILEGE_RW_ATOMIC_CACHED_ACD`) | **`0x91`** | **Required for `MAIN`, `PATCH`, `BUNDLE_CB`, `PAGEPOOL`, `ATTRIBUTE_CB`, `RTV_CB_GLOBAL`, `FECS_EVENT`** |
| **GR context buffer RO (VRAM)** | `0` (`VID`) | **`0x16`** (`PRIVILEGE_RO_ATOMIC_CACHED_ACD`) | **`0xb1`** | **Required for `PRIV_ACCESS_MAP` (`10`) and `UNRESTRICTED_PRIV_ACCESS_MAP` (`11`)** |
| Host coherent DMA (GPFIFO, PB, semaphores) | `2` (`SYS_COH`) | `0x11` (`REGULAR_RW_ATOMIC_UNCACHED_ACD`) | **`0x8d`** | `[VERIFIED-HW]` bypasses GPU L2 for CPU coherence |

* **40-bit GPU VA window invariant:** Although `NV_MMU_VER3` supports 57-bit
  virtual addresses, several `0xcec0` and `0xce97` methods accept only **40-bit
  VAs** (`SEND_PCAS_A` `addr >> 8`, `SET_COLOR_TARGET_A`,
  `SET_PIPELINE_PROGRAM_ADDRESS_A`, `SET_CONSTANT_BUFFER_SELECTOR_B`,
  `SET_VERTEX_STREAM_A_LOCATION_A`, `NVCE97_SET_SHADER_LOCAL_MEMORY_A`), and
  `NVCE97_SET_SHADER_LOCAL_MEMORY_WINDOW` (`0x077c`) is a **32-bit** base
  (`0xff00_0000`). Place all GR0 context buffers, pushbuffers, QMDs, shaders,
  constant buffers, render targets, and textures strictly in the low VA window
  below `0xfe00_0000` (e.g., `0x0020_0000..0xf000_0000`), leaving
  `0xff00_0000..0xffff_ffff` free for the 3D/compute SLM window and
  `0x1_0000_0000..0x1_ffff_ffff` free for the Hopper+/Blackwell 4 GiB-aligned
  shared-memory window.

### 1.6 Complete GR0 bring-up and teardown sequence (R570.144)

[COMMUNITY-RE] Verified verbatim against Linux Nouveau `r535/gr.c`
(`r535_gr_oneinit`, `r535_gr_chan_new`), `r570/gr.c` (`r570_gr_scrubber_init` —
strictly TU10x-only `0x162/164/166`, **skipped on GB202**), and `r535/fifo.c`
(`r535_chan_alloc`, `r535_gr_ctor`):

1. **Query GR0 static context buffer table (`0x20800a32`, 1,664 B on `hSubdev`):**
   Extract the 8 active `engineContextBuffersInfo[0].engine[i]` entries and
   synthesize `UNRESTRICTED_PRIV_ACCESS_MAP` (`bufferId = 11`) from `0x18`.
2. **One-time Golden Context Init (`r535_gr_oneinit`):**
   * Allocate a temporary `0x90f1` VASpace (`flags = 0x8`, externally owned)
     and bind an `NV_MMU_VER3` page directory (`0x00801813` 32 B, `flags = 1`).
   * Allocate a **direct** `0xca6f` channel under `hDevice` (same Path A contract
     verified on GB202 in [gb202-gsp.md](gb202-gsp.md): `engineType = 1`
     `GR0`, `flags = 0x00200120` — `hw_chid = 1` above `rsvd_chids = 1` with
     `PRIVILEGED_CHANNEL = 1` bit 5 — `internalFlags = 0x00000014`, 4 SYSMEM
     descriptors with `mthdbufMem.size = 0x4000`, `hContextShare = 0`,
     `hPhysChannelGroup = 0`). *(No TSG `0xa06c`/`0x9067` is required on
     bare-metal R570.144.)*
   * Allocate all 9 context buffers in host-owned `FB[1]` VRAM (zeroing the 5
     `init == true` buffers). Map 8 of them into the golden VASpace using
     `PRIVILEGE` PTEs (`| 0x91` RW, `| 0xb1` RO for `UNRESTRICTED_PRIV_ACCESS_MAP`),
     leaving `PRIV_ACCESS_MAP` (`10`) unmapped (`bNonmapped = 1`), and flush
     BAR0 MMU TLB (`0x00b830a0..b0`).
   * Call `0x2080012b` (`PROMOTE_CTX`, 560 B, `engineType = 1`,
     `hObject = hGoldenChan`, `entryCount = 9`).
   * Allocate `0xce97` (`BLACKWELL_B`, `hParent = hGoldenChan`, `paramsSize = 0`).
     GSP-RM captures the golden GR context image during this call.
   * Teardown golden channel: `FREE(hGolden3D)` -> `FREE(hGoldenChan)` ->
     unmap golden VMAs -> `0x00801814` (`UNSET_PAGE_DIRECTORY`) ->
     `FREE(hGoldenVASpace)`. **Keep the 6 global VRAM buffers (`BUNDLE_CB`,
     `PAGEPOOL`, `ATTRIBUTE_CB`, `RTV_CB_GLOBAL`, `FECS_EVENT`,
     `PRIV_ACCESS_MAP`) resident in `FB[1]` for the entire GSP session** (the
     golden `MAIN`, `PATCH`, and `UNRESTRICTED_PRIV_ACCESS_MAP` slices may be
     reclaimed after `FREE(hGoldenChan)`).
3. **User GR0 channel creation:**
   * Allocate a direct `0xca6f` channel under `hDevice` (`engineType = 1`,
     `flags = 0x00200100` for `hw_chid = 1`, `internalFlags = 0x00000014`,
     4 SYSMEM descriptors with `mthdbufMem.size = 0x4000`, `hVASpace = hUserVAS`).
   * Allocate per-channel `MAIN` (`bufferId = 0`, `ALIGN(size, 0x1000) + 0x40000`)
     and `PATCH` (`bufferId = 2`) in `FB[1]` VRAM and zero both.
   * Map all **8** buffers (`MAIN`, `PATCH`, plus the 6 global buffers; skip
     `bufferId = 11`) into the channel's `NV_MMU_VER3` VASpace (`| 0x91` RW for
     buffers `0, 2, 3, 4, 5, 6, 9`; `| 0xb1` RO for `PRIV_ACCESS_MAP = 10`,
     respecting `next_pow2(size)` alignment for `ATTRIBUTE_CB`), and flush TLB.
   * Send `0x2080012b` (`PROMOTE_CTX`, 560 B, `engineType = 1`,
     `hObject = hUserChan`, `entryCount = 8`, `bInitialize = 1` + `physAttr = 4`
     **only** on `MAIN` and `PATCH`; `bNonmapped = 0` on all 8).
   * Bind and schedule the channel: `0xa06f0104` (`BIND`, 4 B `u32 = 1`) ->
     `0xa06f0103` (`GPFIFO_SCHEDULE`, **2 B `[1, 0]`**).
   * Allocate `0xcec0` (`BLACKWELL_COMPUTE_B`, `paramsSize = 0`) and/or `0xce97`
     (`BLACKWELL_B`, `paramsSize = 0`) with `hParent = hUserChan`.
4. **Mandatory GR0 teardown lifetime invariant (`r535_gr_ctor`):**
   * All 8 GR context buffers **must remain mapped in the channel's GPU
     VASpace until AFTER `FREE(hUserChan)` returns**. Free order:
     `0xa06f0103` (`[0, 0]`) -> `FREE(0xcec0)` / `FREE(0xce97)` ->
     `FREE(hUserChan)` -> unmap/reclaim GR context buffers -> `0x00801814` ->
     `FREE(hUserVAS)`.

---

## 2. `NVCEC0` (`0xcec0`) Compute Channel Init & `QMDV05_00` (GB202 SM120)

All method offsets and `QMDV05_00` bitfields below are extracted verbatim from
NVIDIA's MIT Blackwell compute headers (`clcec0.h`, `clcec0qmd.h`) and Mesa
NVK/NAK (`nvk_cmd_dispatch.c`, `nvk_queue.c`, `nak/qmd.rs`).

### 2.1 Mandatory `0xcec0` channel-init pushbuffer methods (subchannel `1`)

[COMMUNITY-RE] Emit once on a newly created `0xcec0` channel before the first
compute QMD launch (subchannel `1` = `SUBC_COMPUTE` on a shared GR0 channel;
subchannel `0` is `0xce97` 3D and host `0xca6f` methods `0x0000..0x00ff`):

| Method offset | Method name | Bitfields / encoding | Bare-metal GB202 SM120 value |
|---:|---|---|---|
| `0x0000` | `SET_OBJECT` | `15:0` `CLASS_ID`, `20:16` `ENGINE_ID` (`0`) | **`0x0000cec0`** (mandatory first method on subchannel `1`) |
| `0x02a0` | `SET_SHADER_SHARED_MEMORY_WINDOW_A` | `16:0` `BASE_ADDRESS_UPPER` (`addr >> 32`) | **`0x00000001`** (Hopper+/Blackwell requires **4 GiB alignment**: `0x1_0000_0000`) |
| `0x02a4` | `SET_SHADER_SHARED_MEMORY_WINDOW_B` | `31:0` `BASE_ADDRESS` (`addr & 0xffffffff`) | **`0x00000000`** |
| `0x07b0` | `SET_SHADER_LOCAL_MEMORY_WINDOW_A` | `16:0` `BASE_ADDRESS_UPPER` | **`0x00000000`** (`0x0000_0000_ff00_0000`) |
| `0x07b4` | `SET_SHADER_LOCAL_MEMORY_WINDOW_B` | `31:0` `BASE_ADDRESS` | **`0xff000000`** |
| `0x0790` | `SET_SHADER_LOCAL_MEMORY_A` | `24:0` `ADDRESS_UPPER` (`slm_va >> 32`) | Required only if kernel uses local memory (`slm_size > 0`) |
| `0x0794` | `SET_SHADER_LOCAL_MEMORY_B` | `31:0` `ADDRESS_LOWER` | 256 B-aligned VRAM VA of SLM backing buffer |
| `0x02e4` | `SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A` | `7:0` `SIZE_UPPER` (`slm_per_tpc >> 32`) | Required when `slm_size > 0`; `slm_per_tpc` must be **32 KiB-aligned** (`!(v & 0x7fff)`) |
| `0x02e8` | `SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_B` | `31:0` `SIZE_LOWER` | `slm_per_tpc & 0xffffffff` |
| `0x02ec` | `SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_C` | `8:0` `MAX_SM_COUNT`; `23:16` `MAX_PLURAL_TPC_GPC_COUNT`; `31:24` `MAX_SINGLETON_TPC_GPC_COUNT` | **`0x000000ff`** (NVK `nvk_queue.c:264`; or exact SM count `<= 0x1ff` from `0x20800137`/`0x20800138` if throttling SLM backing size) |
| `0x0298` | `INVALIDATE_SKED_CACHES` | `0:0` `FORCE_IGNORE_VEID` (`0`) | **`0x00000000`** (emit before QMD launch if reusing QMD addresses) |
| `0x0288` | `SET_QMD_VERSION` | `15:0` `CURRENT`, `31:16` `OLDEST_SUPPORTED` | **Optional / NOT emitted by Mesa NVK** (`nvk_push_dispatch_state_init`). If emitted by CUDA-style runtimes, check/version encoding is `((oldest_maj<<8|oldest_min)<<16) | (cur_maj<<8|cur_min)` (`0x0500_0500` `[PROVISIONAL]`); omitting `0x0288` uses the class-native `QMDV05_00` hardware default. |
| `0x0310` | `SET_SPA_VERSION` | `7:0` `MINOR`, `15:8` `MAJOR` | **Optional / NOT emitted by Mesa NVK** (`nvk_push_dispatch_state_init`). For GB202 SM120, hardware major/minor is `12`/`0` (`0x0c00` `[PROVISIONAL]`); omitting `0x0310` uses the silicon-native SM120 SPA default. |
| `0x07ac` | `SET_TEXTURE_HEADER_VERSION` | `7:0` `MAJOR` | **`1`** (`NVCB97_TEXHEAD_V2_*` on Hopper+/Blackwell if compute kernel samples textures) |
| `0x1574`/`78`/`7c` | `SET_TEX_HEADER_POOL_A/B/C` | `A`: `24:0` VA upper; `B`: `31:0` VA lower; `C`: `31:0` `max_index` (`count - 1`) | Only needed if compute shader uses texture instructions; follow with `0x0244 = 0` (`INVALIDATE_TEXTURE_HEADER_CACHE_NO_WFI`) |
| `0x155c`/`60`/`64` | `SET_TEX_SAMPLER_POOL_A/B/C` | `A`: `24:0` VA upper; `B`: `31:0` VA lower; `C`: `31:0` `max_index` (`count - 1`) | Only needed if compute shader uses sampler instructions; follow with `0x1424 = 0` (`INVALIDATE_SAMPLER_CACHE_NO_WFI`) |

### 2.2 `QMDV05_00` (384 bytes = 96 dwords, 256-byte aligned) SM120 field contract

[COMMUNITY-RE] Verified verbatim against `clcec0qmd.h` (`NVCEC0_QMDV05_00_*`)
and Mesa NAK (`nak/qmd.rs` `Qmd5_0`). All unused words are zeroed. Bit
positions `MW(hi:lo)` refer to dword `lo / 32`, bit `(lo % 32)..=(hi % 32)`:

| Field (`NVCEC0_QMDV05_00_*`) | Bit range `MW(hi:lo)` | Dword | Bits | Exact GB202 SM120 enum / value |
|---|---|---:|---|---|
| `DEPENDENCE_COUNTER` | `143:128` | `4` | `15:0` | `0` (for immediate launch) |
| **`QMD_GROUP_ID`** | `149:144` | `4` | `21:16` | **`0x1f`** (mandatory in Mesa NAK `Qmd5_0::new`; default scheduling group) |
| **`QMD_TYPE`** | `153:151` | `4` | `25:23` | **`0x2` (`GRID_CTA`)** — enum: `0 = QUEUE`, `1 = GRID_NULL`, **`2 = GRID_CTA`**, `3 = GRID_GPC_CGA`, `4 = GRID_GPU_CGA`, `5 = GRID_GPU_GPC_CGA` |
| **`REQUIRE_SCHEDULING_PCAS`** | `158:158` | `4` | `30:30` | **`0` (`FALSE`)** for standalone direct PCAS launch (`1 = TRUE` only when chaining/holding for explicit schedule PCAS) |
| `RELEASE_ENABLE(i)` (`i = 0..2`) | `288+16i` | `9` | `0`, `16` | `0 = FALSE`, **`1 = TRUE`** (enables QMD completion semaphore release `i`) |
| **`RELEASE_STRUCTURE_SIZE(i)`** | `(290+16i):(289+16i)` | `9` | `2:1`, `18:17` | **`0 = SEMAPHORE_FOUR_WORDS`** (16 B payload+timestamp), **`1 = SEMAPHORE_ONE_WORD`** (4 B / 32-bit), **`2 = SEMAPHORE_TWO_WORDS`** (8 B / 64-bit when `PAYLOAD64B = 1`) |
| **`RELEASE_MEMBAR_TYPE(i)`** | `291+16i` | `9` | `3`, `19` | `0 = FE_NONE`, **`1 = FE_SYSMEMBAR`** (set `1` when semaphore or kernel output is read by host CPU) |
| `RELEASE_REDUCTION_ENABLE(i)` | `292+16i` | `9` | `4`, `20` | `0 = FALSE` (normal write), `1 = TRUE` (atomic reduction op in bits `295:293`) |
| `RELEASE_PAYLOAD64B(i)` | `300+16i` | `9` | `12`, `28` | `0 = FALSE` (32-bit), **`1 = TRUE`** (64-bit payload using `PAYLOAD_LOWER` + `PAYLOAD_UPPER`) |
| **`SASS_VERSION`** | `455:448` | `14` | `7:0` | **`0x00`** on SM120 in Mesa NAK `Qmd5_0` (only Kepler QMD v0.6/v1.7 sets `0x30`; Volta through Blackwell leave `SASS_VERSION = 0` in NAK; note `[PROVISIONAL]` until verified on silicon whether bare-metal SM120 requires `0x00` vs non-zero) |
| `API_VISIBLE_CALL_LIMIT` | `456:456` | `14` | `8` | **`1` (`NO_CHECK`)** (`0 = _32`) |
| `SAMPLER_INDEX` | `457:457` | `14` | `9` | **`0` (`INDEPENDENTLY`)** (`1 = VIA_HEADER_INDEX`) |
| **`QMD_MINOR_VERSION`** | `467:464` | `14` | `19:16` | **`0`** (`QMDV05_00`) |
| **`QMD_MAJOR_VERSION`** | `471:468` | `14` | `23:20` | **`5`** (`QMDV05_00`) |
| `INVALIDATE_*_CACHE` | `477:472` | `14` | `29:24` | Bit `24` tex hdr, `25` tex samp, `26` tex data, `27` shader data, `28` icache (`1` on first launch of new SASS), `29` constant cache (`1` on updated CB) |
| `RELEASE_SEMAPHORE0_ADDR_LOWER` | `511:480` | `15` | `31:0` | Semaphore 0 GPU VA bits `31:0` |
| `RELEASE_SEMAPHORE0_ADDR_UPPER` | `536:512` | `16` | `24:0` | Semaphore 0 GPU VA bits `56:32` |
| `RELEASE_SEMAPHORE0_PAYLOAD_LOWER` | `575:544` | `17` | `31:0` | Semaphore 0 payload low 32 bits |
| `RELEASE_SEMAPHORE0_PAYLOAD_UPPER` | `607:576` | `18` | `31:0` | Semaphore 0 payload high 32 bits (when `PAYLOAD64B = 1`) |
| `CWD_MEMBAR_TYPE` | `625:624` | `19` | `17:16` | `0 = L1_NONE`, **`1 = L1_SYSMEMBAR`**, `3 = L1_MEMBAR` (set `1` to flush SM L1 before completion) |
| `PROGRAM_ADDRESS_LOWER_SHIFTED4` | `1055:1024` | `32` | `31:0` | `(code_va >> 4) & 0xffffffff` (**16-byte aligned**, 256-byte alignment recommended; note **NO** SPH header precedes compute SASS!) |
| `PROGRAM_ADDRESS_UPPER_SHIFTED4` | `1076:1056` | `33` | `20:0` | `(code_va >> 36) & 0x1fffff` |
| **`PROGRAM_PREFETCH_SIZE`** | `1085:1077` | `33` | `29:21` | `0` (disables prefetch — used by Mesa NAK `Qmd5_0`, valid on silicon) or `min(ceil(code_bytes / 256), 0x1ff)` paired with `PROGRAM_PREFETCH_ADDR_LOWER/UPPER_SHIFTED` (`MW(1919:1888)` / `MW(1936:1920)`) and `PROGRAM_PREFETCH_TYPE` (`MW(1087:1086) = 0` `PREFETCH_LAUNCH`) |
| `CTA_THREAD_DIMENSION0` | `1103:1088` | `34` | `15:0` | Block X (`ntid.x`, `1..=1024`) |
| `CTA_THREAD_DIMENSION1` | `1119:1104` | `34` | `31:16` | Block Y (`ntid.y`, `1..=1024`) |
| `CTA_THREAD_DIMENSION2` | `1127:1120` | `35` | `7:0` | Block Z (`ntid.z`, `1..=64`) |
| `REGISTER_COUNT` | `1136:1128` | `35` | `16:8` | Per-thread 32-bit GPR count (`1..=255`; must be `>=` highest `R#` used + 1) |
| `BARRIER_COUNT` | `1141:1137` | `35` | `21:17` | Hardware control barriers used (`0..=16`; `0` if kernel uses no `BAR`) |
| `SHARED_MEMORY_SIZE_SHIFTED7` | `1162:1152` | `36` | `10:0` | `align_up(smem_bytes, 0x100) >> 7` (**128-byte units**, rounded up to 256 B) |
| **`MIN_SM_CONFIG_SHARED_MEM_SIZE`** | `1168:1163` | `36` | `16:11` | `(min_carveout_kB / 4) + 1` (see SM120 table below; **`1`** = 0 KiB) |
| **`MAX_SM_CONFIG_SHARED_MEM_SIZE`** | `1174:1169` | `36` | `22:17` | `(max_carveout_kB / 4) + 1` (**`26` = `0x1a`** for 100 KiB SM120 max, or **`1`** for 0 KiB) |
| **`TARGET_SM_CONFIG_SHARED_MEM_SIZE`** | `1180:1175` | `36` | `28:23` | `(target_carveout_kB / 4) + 1` (**`1`** when `smem_bytes == 0`) |
| `SHADER_LOCAL_MEMORY_LOW_SIZE_SHIFTED4` | `1199:1184` | `37` | `15:0` | `align_up(slm_bytes, 16) >> 4` (`0` when unused) |
| `SHADER_LOCAL_MEMORY_HIGH_SIZE_SHIFTED4` | `1215:1200` | `37` | `31:16` | `0` |
| `GRID_WIDTH` | `1279:1248` | `39` | `31:0` | Grid X (`nctaid.x`) |
| `GRID_HEIGHT` | `1295:1280` | `40` | `15:0` | Grid Y (`nctaid.y`) |
| `GRID_DEPTH` | `1327:1312` | `41` | `15:0` | Grid Z (`nctaid.z`) |
| `CONSTANT_BUFFER_ADDR_LOWER_SHIFTED6(i)` | `(1375+64i):(1344+64i)` | `42+2i` | `31:0` | `(cb_va >> 6) & 0xffffffff` (**64-byte aligned**, `i in 0..8`; 256-byte alignment recommended) |
| `CONSTANT_BUFFER_ADDR_UPPER_SHIFTED6(i)` | `(1394+64i):(1376+64i)` | `43+2i` | `18:0` | `(cb_va >> 38) & 0x7ffff` |
| `CONSTANT_BUFFER_SIZE_SHIFTED4(i)` | `(1407+64i):(1395+64i)` | `43+2i` | `31:19` | `align_up(cb_bytes, 16) >> 4` (max 64 KiB = `0x1000`; `0x100` alignment recommended) |
| `CONSTANT_BUFFER_VALID(i)` | `1856+4i` | `58` | `4*i` | **`1` (`TRUE`)** for each bound bank `i` (e.g., bit `0` for `c[0x0]`) |
| `CONSTANT_BUFFER_PREFETCH(i)` | `(1858+4i):(1857+4i)` | `58` | `4*i+2:4*i+1` | `0 = PREFETCH_NONE`, `1 = PREFETCH_PRE`, `2 = PREFETCH_POST` |
| `CONSTANT_BUFFER_INVALIDATE(i)` | `1859+4i` | `58` | `4*i+3` | **`1` (`TRUE`)** to invalidate bank `i` on launch |

#### SM120 (`GB202`) `SM_CONFIG_SHARED_MEM_SIZE` encoding

[COMMUNITY-RE] Verified against Mesa NAK (`nak/qmd.rs:551-660`) and NVIDIA
Compute Capability 12.0 architectural documentation (128 KiB unified L1/shared
memory per SM; max 99 KiB per block / 100 KiB SM carveout). The hardware
6-bit encoding for `MIN_`, `MAX_`, and `TARGET_SM_CONFIG_SHARED_MEM_SIZE` is
identical from Volta (`gv100`) through Blackwell (`Qmd5_0`):

$$\text{hw\_code} = \frac{\text{size\_kB}}{4} + 1$$

| Legal SM120 shared-memory carveout (KiB) | Encoded 6-bit value (`hw_code`) | Hex |
|---:|---:|---:|
| `0` KiB | `1` | `0x01` |
| `8` KiB | `3` | `0x03` |
| `16` KiB | `5` | `0x05` |
| `32` KiB | `9` | `0x09` |
| `64` KiB | `17` | `0x11` |
| `100` KiB | `26` | `0x1a` |

* **Zero-shared-memory kernels (e.g., BGRA->NV12 compute kernel):** Set
  `SHARED_MEMORY_SIZE_SHIFTED7 = 0`, `MIN = 1` (`0x01`), `TARGET = 1` (`0x01`),
  and `MAX = 26` (`0x1a`) (or `MAX = 1` if dedicating all 128 KiB to L1).

### 2.3 QMD launch pushbuffer sequence (`SEND_PCAS_A` + `SEND_SIGNALING_PCAS2_B`)

[COMMUNITY-RE] Verified verbatim against `clcec0.h` and Mesa
`nvk_cmd_dispatch.c:342-355, 550-563`. On `0xcec0` (subchannel `1`), write the
256-byte-aligned 384-byte `QMDV05_00` in GPU-visible memory (flushing host
caches / `sfence` if in host DMA memory), then push:

1. `NVCEC0_SEND_PCAS_A` (`0x02b4`, INC 1 dword):
   * Value = **`(qmd_gpu_va >> 8) as u32`** (40-bit VA, 256-byte aligned).
2. `NVCEC0_SEND_SIGNALING_PCAS2_B` (`0x02c0`, IMMD or INC 1 dword):
   * Bits `3:0` `PCAS_ACTION` = **`0x00000003` (`INVALIDATE_COPY_SCHEDULE`)**
   * Full `PCAS_ACTION` enum in `clcec0.h`: `0 = NOP`, `1 = INVALIDATE`,
     `2 = SCHEDULE`, **`3 = INVALIDATE_COPY_SCHEDULE`**, `6 = INCREMENT_PUT`,
     `7 = DECREMENT_DEPENDENCE`, `8 = PREFETCH`, `9 = PREFETCH_SCHEDULE`,
     `0xA = INVALIDATE_PREFETCH_COPY_SCHEDULE`,
     `0xB = INVALIDATE_PREFETCH_COPY_FORCE_REQUIRE_SCHEDULING`.
   * *(Optional synchronization)* Either enable QMD built-in `RELEASE_ENABLE(0)`
     with `RELEASE_MEMBAR_TYPE(0) = FE_SYSMEMBAR` and `CWD_MEMBAR_TYPE = L1_SYSMEMBAR`,
     or follow `0x02c0` with a channel-level 64-bit WFI semaphore release
     (`0x005c..0x006c`, `SEM_EXECUTE = 0x01100001` on subchannel `0`).

### 2.4 Constant buffer `c[0x0]` direct binding & SM120 ABI note

[COMMUNITY-RE] Verified against Mesa `nvk_cmd_dispatch.c:161-268`, `nak/qmd.rs`,
and public SM120 SASS ABI analyses:

* **No hidden hardware preamble in `c[0x0]`:** Hardware `0xcec0` / `QMDV05_00`
  imposes **zero fixed byte layout** on constant bank `0` (`c[0x0]`). Setting
  `CONSTANT_BUFFER_ADDR_LOWER/UPPER_SHIFTED6(0)` (64 B-aligned GPU VA),
  `CONSTANT_BUFFER_SIZE_SHIFTED4(0)` (16 B units), `CONSTANT_BUFFER_VALID(0) = 1`,
  and `CONSTANT_BUFFER_INVALIDATE(0) = 1` maps `c[0x0][offset]` directly to
  `*(cb0_gpu_va + offset)`. Mesa NVK binds its own Vulkan root descriptor table
  directly at `c[0x0][0x0]` with no CUDA header at all.
* **Compiler-emitted SM120 CUDA ABI (`0x358`/`0x360`/`0x370`/`0x380`):** `[PROVISIONAL]`
  When executing SASS compiled by `ptxas`/`nvcc -arch=sm_120`, the *compiler*
  (not hardware) emits `LDC`/`LDCU` loads against NVIDIA's SM120 driver
  constant-bank convention (`c[0x0][0x358]` = reserved/descriptor word `0`,
  `c[0x0][0x360..0x36c]` = `ntid.x/y/z`, `c[0x0][0x370..0x37c]` = `nctaid.x/y/z`,
  `c[0x0][0x380+]` = kernel arguments). Populating those offsets in a zeroed
  4 KiB (or `>= 0x400`-byte, 256 B-aligned) buffer and binding it to
  `CONSTANT_BUFFER(0)` in `QMDV05_00` works directly with no extra channel
  method or driver preamble, **provided** the kernel does not invoke CUDA
  runtime-only helpers (e.g., `printf`, dynamic parallelism, or non-zero
  `c[0x0]` descriptor tables).

---

## 3. Minimal `NVCE97` (`0xce97`, `BLACKWELL_B`) 3D State & SM120 SPH v4

All method offsets, bitfields, and values below are extracted verbatim from
NVIDIA's MIT Blackwell 3D class headers (`clce97.h`, `clcb97sph.h`,
`clcb97tex.h`, `cl9097tex.h`) and Mesa NVK (`nvk_cmd_draw.c`, `nvk_cmd_clear.c`,
`nvk_shader.c`, `nvk_queue.c`, `nak/sph.rs`). All 3D methods are emitted on
**subchannel `0` (`SUBC_3D`)**.

### 3.1 Minimal one-time `0xce97` channel initialization sequence

[COMMUNITY-RE] Derived verbatim from Mesa `nvk_push_draw_state_init`
(`nvk_cmd_draw.c:144-711`), omitting Vulkan-only MME macros and keeping every
hardware state register required before the first `CLEAR_SURFACE` or textured
quad draw on GB202 (`BLACKWELL_B`):

| Step | Method offset | Method name (`NVCE97_*`) | Value / bitfield encoding | Why required |
|---:|---:|---|---|---|
| 1 | `0x0000` | `SET_OBJECT` | **`0x0000ce97`** (`CLASS_ID = 0xce97`, `ENGINE_ID = 0`) | Binds `BLACKWELL_B` to subchannel `0` |
| 2 | `0x16a8` | `CHECK_SPH_VERSION` | `0x0003_0003` (`CURRENT = 3`, `OLDEST_SUPPORTED = 3`) | Validates shader program header compatibility |
| 3 | `0x1794` | `CHECK_AAM_VERSION` | `0x0002_0002` (`CURRENT = 2`, `OLDEST_SUPPORTED = 2`) | Validates attribute map compatibility |
| 4 | `0x0d94` | `SET_SHADER_CACHE_CONTROL` | **`1`** (`ICACHE_PREFETCH_ENABLE_TRUE`, required for `>= ADA_A`) | Enables Ada/Blackwell I-cache prefetch |
| 5 | `0x07ac` | `SET_TEXTURE_HEADER_VERSION` | **`1`** (`MAJOR = 1`, required for `>= HOPPER_A`) | Selects **Version 2 (`NVCB97_TEXHEAD_V2_*`)** 57-bit TIC headers |
| 6 | `0x1234` | `SET_SAMPLER_BINDING` | **`0`** (`V_INDEPENDENTLY`) | Independent texture/sampler indices in `TEX` instructions |
| 7 | `0x1558` | `SET_RENDER_ENABLE_C` | **`1`** (`MODE_TRUE`) | Unconditional rendering enabled |
| 8 | `0x194c` | `SET_WINDOW_CLIP_ENABLE` | **`0`** (`V_FALSE`) | Disables window clip rects |
| 9 | `0x197c` | `SET_CLIP_ID_TEST` | **`0`** (`ENABLE_FALSE`) | Disables clip-ID rejection |
| 10 | `0x13ac` | `SET_WINDOW_ORIGIN` | **`0`** (`MODE_UPPER_LEFT = 0`, `FLIP_Y_FALSE = 0`) | Top-left pixel origin (matches display scanout) |
| 11 | `0x0df8`/`0x0dfc` | `SET_WINDOW_OFFSET_X` / `_Y` | `0`, `0` | Zero window origin offset |
| 12 | `0x1924` | `SET_VIEWPORT_PIXEL` | **`0`** (`CENTER_AT_HALF_INTEGERS`) | Standard `(x + 0.5, y + 0.5)` pixel centers |
| 13 | `0x192c` | `SET_VIEWPORT_SCALE_OFFSET` | **`1`** (`ENABLE_TRUE`) | Applies NDC-to-screen viewport transform |
| 14 | `0x193c` | `SET_VIEWPORT_CLIP_CONTROL` | **`0x0000_0018`** (`MIN_Z_ZERO_MAX_Z_ONE_FALSE = 0`, `PIXEL_MIN_Z_CLAMP = 1<<3`, `PIXEL_MAX_Z_CLAMP = 1<<4`, `GEOMETRY_GUARDBAND_SCALE_256 = 0`, `Z_CLIP_RANGE = 0`) | Standard clip/guardband; set bit `0` (`0x19`) for `[0, 1]` Z clip |
| 15 | `0x1534` / `0x15d0` | `SET_ANTI_ALIAS_ENABLE` / `SET_ANTI_ALIAS` | `1` (`V_TRUE`), `0` (`SAMPLES_MODE_1X1`) | 1×1 strict rasterization (`SET_POST_PS_INITIAL_COVERAGE` `0x1138 = 1`, `SET_FILL_VIA_TRIANGLE` `0x113c = 0`, `SET_POLY_SMOOTH` `0x0db4 = 0`, `SET_OFFSET_RENDER_TARGET_INDEX` `0x11f0 = 0`) |
| 16 | `0x0fac`, `0x0f90`, `0x135c`, `0x121c` | `SET_CT_MRT_ENABLE`, `SET_SINGLE_CT_WRITE_CONTROL`, `SET_SINGLE_ROP_CONTROL`, `SET_CT_SELECT` | `1`, `1`, `0`, **`1`** (`TARGET_COUNT = 1`, `TARGET0 = 0`) | Enables single color target `0` with explicit per-target write mask |
| 17 | `0x19e0..0x19fc`, `0x19cc`, `0x111c` | `SET_COLOR_COMPRESSION(0..7)`, `SET_Z_COMPRESSION`, `SET_STENCIL_COMPRESSION` | **`0`** (`ENABLE_FALSE` for uncompressed linear/BL surfaces) | Avoids compressed-ROP mismatch on uncompressed render targets |
| 18 | `0x12cc`, `0x12e8`, `0x1380`, `0x1968` | `SET_DEPTH_TEST`, `SET_DEPTH_WRITE`, `SET_STENCIL_TEST`, `SET_ZCULL` | `0`, `0`, `0`, `0` | Disables Z/stencil/ZCULL for 2D/UI quads |
| 19 | `0x1918`, `0x12ec`, `0x2600`, `0x13a8` | `OGL_SET_CULL`, `SET_ALPHA_TEST`, `SET_COLOR_CLAMP`, `SET_PS_SATURATE` | `0` (no culling), `0`, `1`, `0` | Prevents accidental backface culling or alpha-test discard |
| 20 | `0x133c`, `0x12e4`, `0x19c0`, `0x0fdc`, `0x1140` | `SET_BLEND_SEPARATE_FOR_ALPHA`, `SET_BLEND_STATE_PER_TARGET`, `SET_BLEND_FLOAT_OPTION`, `SET_BLEND_OPT_CONTROL`, `SET_BLEND_PER_FORMAT_ENABLE` | `1`, `1`, `1`, `1`, `0x10` (bit `4`) | Clean per-target blend pipeline defaults |
| 21 | `0x15cc` | `SET_RT_LAYER` | `0` (`V = 0`, `CONTROL_V_SELECTS_LAYER = 0`) | Render to array layer `0` |
| 22 | `0x077c` | `SET_SHADER_LOCAL_MEMORY_WINDOW` | **`0xff000000`** | Places 3D SLM aperture away from normal low-VA buffers |
| 23 | `0x1948` | `SET_PRIMITIVE_TOPOLOGY_CONTROL` | **`1`** (`OVERRIDE_USE_SEPARATE_TOPOLOGY_STATE`) | Topology comes from `SET_PRIMITIVE_TOPOLOGY` (`0x1970`) |
| 24 | `0x114c` | `SET_MESH_CONTROL` | **`0`** (`ENABLE_FALSE`) | Traditional vertex pipeline (non-mesh) |
| 25 | `0x0f84`/`0x0f88` | `SET_VERTEX_STREAM_SUBSTITUTE_A` / `_B` | `zero_page_va >> 32`, `zero_page_va & 0xffffffff` | Valid 4 KiB zeroed VRAM/sysmem page for unbound streams |
| 26 | `0x1c00 + b*16` (`b=0..31`) | `SET_VERTEX_STREAM_A_FORMAT(b)` | `0` (`ENABLE_FALSE`) | Disables all 32 vertex streams cleanly |
| 27 | `0x0e00 + i*16` (`i=0..15`) | `SET_SCISSOR_ENABLE(i)` | `0` (`V_FALSE`) | Disables all 16 scissor rects until explicitly enabled |
| 28 | `0x1450`, `0x1454` | `SET_PS_WARP_WATERMARKS`, `SET_PS_REGISTER_WATERMARKS` | `(96 << 16) | 0x8` (`low = 0x8`, `high = 48 * 2 = 96`), `(0x1000 << 16) | 0x80` | Volta+ PS/VS scheduling balance (`nvk_cmd_draw.c:634-641`) |
| 29 | `0x0360`, `0x0364` | `SET_SUBTILING_PERF_KNOB_A`, `_B` | **`0x2016_4010`** (`0x10 | 0x40<<8 | 0x16<<16 | 0x20<<24`), **`0x0000_0020`** | Subtile buffer partitioning (`nvk_shader.c:950-957`) |
| 30 | `0x0280 + i*4` (`i=0..12`) | `SET_VARIABLE_PIXEL_RATE_SAMPLE_ORDER(i)` | NVK Turing+ defaults (`0xa23eb139, 0xfb72ea61, 0xd950c843, 0x88fac4e5, 0x1ab3e1b6, 0xa98fedc2, 0x2107654b, 0xe0539773, 0x698badcf, 0x71032547, 0xdef05397, 0x56789abc, 0x1234`) | Initializes VPRS sample table (optional if VPRS off, recommended on Turing+) |
| 31 | `0x0240 + i*4` (`i=0..7`), `0x02d0` | `SET_ROOT_TABLE_VISIBILITY(i)`, `SET_ROOT_TABLE_PREFETCH` | `0x00033333` (`0x3` per group `0..4`), `0x3f` | Enables Turing+/Blackwell hardware root-table visibility if used (or unbind all CB slots via `0x2410 + g*32` with `valid = 0, slot = 0..15`) |
| 32 | `0x2000 + s*64` (`s=0..5`) | `SET_PIPELINE_SHADER(s)` | `(s << 4) | 0` (`ENABLE_FALSE`) | Explicitly disables all 6 shader stages before binding VS/PS |

* **Note on `SET_MME_DATA_FIFO_CONFIG`:** Mesa NVK (`nvk_cmd_draw.c:178`) skips
  `SET_MME_DATA_FIFO_CONFIG` on **`>= BLACKWELL_A`** (`0xcd97`/`0xce97`). Do
  not emit it on GB202.

### 3.2 Render target 0 + `CLEAR_SURFACE` sequence

[COMMUNITY-RE] Verified verbatim against `clce97.h`, `nvk_cmd_draw.c:1245-1383`,
and `nvk_cmd_clear.c:108-226`:

1. **Surface clip (`0x0ff4` / `0x0ff8`):**
   * `SET_SURFACE_CLIP_HORIZONTAL` (`0x0ff4`): `(width << 16) | 0` (`X = 15:0`, `WIDTH = 31:16`)
   * `SET_SURFACE_CLIP_VERTICAL` (`0x0ff8`): `(height << 16) | 0` (`Y = 15:0`, `HEIGHT = 31:16`)
2. **Color target `0` (`0x0800..0x0820`, stride 64 B per target `j`):**
   * **Pitch-linear 2D target (e.g., direct 3440×1440 BGRA8888 scanout surface — address & pitch MUST be 128-byte aligned, 1×1 non-MSAA, `layer_count = 1`):**
     * `SET_COLOR_TARGET_A(0)` (`0x0800`): `(rt_va >> 32) & 0xff`
     * `SET_COLOR_TARGET_B(0)` (`0x0804`): `rt_va & 0xffffffff`
     * `SET_COLOR_TARGET_WIDTH(0)` (`0x0808`): **`row_pitch_bytes`** (bytes per row when `LAYOUT_PITCH`!)
     * `SET_COLOR_TARGET_HEIGHT(0)` (`0x080c`): `height_pixels`
     * `SET_COLOR_TARGET_FORMAT(0)` (`0x0810`): **`0xcf`** (`A8R8G8B8` = `BGRA8_UNORM` in little-endian memory, matching NvDisplay `A8R8G8B8`) or **`0xd5`** (`A8B8G8R8` = `RGBA8_UNORM`; `0xd0`/`0xd6` for sRGB)
     * `SET_COLOR_TARGET_MEMORY(0)` (`0x0814`): **`0x0000_1000`** (`LAYOUT_PITCH = 1 << 12`, `THIRD_DIMENSION_CONTROL_ARRAY = 0 << 16`)
     * `SET_COLOR_TARGET_THIRD_DIMENSION(0)` (`0x0818`): `1`
     * `SET_COLOR_TARGET_ARRAY_PITCH(0)` (`0x081c`): `0`
     * `SET_COLOR_TARGET_LAYER(0)` (`0x0820`): `0`
   * **Block-linear 2D target (VRAM mapped with `NV_MMU_VER3` `PTE KIND = 0x6`, `| 0x681` — MANDATORY whenever any depth/stencil target is bound or multiple targets mix layouts; see Section 3.5):**
     * `SET_COLOR_TARGET_WIDTH(0)` (`0x0808`): `row_stride_bytes / bpp` (**pixels**, rounded up to 64 B / 16-pixel GOB width; e.g., `3440` for `3440×1440` 32 bpp, **NOT** byte pitch!)
     * `SET_COLOR_TARGET_HEIGHT(0)` (`0x080c`): `height_pixels` (`1440`)
     * `SET_COLOR_TARGET_FORMAT(0)` (`0x0810`): `0xd5` (`A8B8G8R8`) or `0xcf` (`A8R8G8B8`)
     * `SET_COLOR_TARGET_MEMORY(0)` (`0x0814`): `(gob_height_log2 << 4)` (`BLOCK_WIDTH = 0`, `BLOCK_HEIGHT = 7:4` e.g. `1` = `TWO_GOBS` -> `0x0000_0010`, `BLOCK_DEPTH = 0`, **`LAYOUT = 0` (`LAYOUT_BLOCKLINEAR`)**, `THIRD_DIMENSION_CONTROL = 0` `THIRD_DIMENSION_DEFINES_ARRAY_SIZE`)
     * `SET_COLOR_TARGET_THIRD_DIMENSION(0)` (`0x0818`): `1` (layer count)
     * `SET_COLOR_TARGET_ARRAY_PITCH(0)` (`0x081c`): **`array_stride_B >> 2`** (**4-byte dword units**; e.g., for `3440×1440` 32 bpp `y_log2 = 1`: `13760 * 1440 = 0x012e_5800` B -> `0x004b_9600`, or 64 KiB-aligned `0x012f_0000 >> 2 = 0x004b_c000`)
     * `SET_COLOR_TARGET_LAYER(0)` (`0x0820`): `0`
     * Set unused targets `j = 1..7` to `SET_COLOR_TARGET_A/B(j) = 0`, `SET_COLOR_TARGET_WIDTH(j) = 64`, `SET_COLOR_TARGET_HEIGHT(j) = 0`, `SET_COLOR_TARGET_FORMAT(j) = 0` (`DISABLED`), `SET_COLOR_TARGET_MEMORY(j) = 0` (`LAYOUT_BLOCKLINEAR`), `SET_COLOR_TARGET_THIRD_DIMENSION(j) = 1`, `SET_COLOR_TARGET_ARRAY_PITCH(j) = 0`, `SET_COLOR_TARGET_LAYER(j) = 0`.
3. **Color target select & write mask:**
   * `SET_CT_SELECT` (`0x121c`): **`0x0000_0001`** (`TARGET_COUNT = 1`, `TARGET0 = 0`)
   * `SET_CT_WRITE(0)` (`0x1a00`): **`0x0000_1111`** (`R = bit 0`, `G = bit 4`, `B = bit 8`, `A = bit 12`)
   * `SET_COLOR_COMPRESSION(0)` (`0x19e0`): `0` (`ENABLE_FALSE`)
4. **`CLEAR_SURFACE` (`0x19d0`):**
   * `SET_CLEAR_SURFACE_CONTROL` (`0x10f8`): **`0x0000_0010`** (`RESPECT_STENCIL_MASK = 0`, `USE_CLEAR_RECT_TRUE = 1 << 4`, `USE_SCISSOR0 = 0`, `USE_VIEWPORT_CLIP0 = 0`)
   * `SET_COLOR_CLEAR_VALUE(0..3)` (`0x0d80`, `0x0d84`, `0x0d88`, `0x0d8c`): IEEE-754 `f32::to_bits()` for `(R, G, B, A)` (each in `0.0..=1.0` for UNORM targets)
   * `SET_CLEAR_RECT_HORIZONTAL` (`0x0d6c`): `(xmax << 16) | xmin`
   * `SET_CLEAR_RECT_VERTICAL` (`0x0d70`): `(ymax << 16) | ymin`
   * `CLEAR_SURFACE` (`0x19d0`): **`0x0000_003c`** (`Z = 0`, `STENCIL = 0`, `R = bit 2`, `G = bit 3`, `B = bit 4`, `A = bit 5`, `MRT_SELECT = bits 9:6 = 0`, `RT_ARRAY_INDEX = bits 25:10 = 0`)
   * Fence with `SET_REPORT_SEMAPHORE_A/B/C/D` (`0x1b00..0x1b0c`) or host channel `0x005c..0x006c` (`SEM_EXECUTE = 0x01100001`, subchannel `0`).

### 3.3 Minimal textured-quad draw state on `0xce97`

[COMMUNITY-RE] Verified verbatim against `clce97.h`, `clcb97tex.h`, `cl9097tex.h`,
`nvk_cmd_draw.c`, `nvk_shader.c`, and `nvk_queue.c`:

1. **Viewport 0 (`0x0a00..0x0a18` + `0x0c00..0x0c0c`):**
   * `SET_VIEWPORT_SCALE_X(0)` (`0x0a00`): `fui(0.5 * W)`
   * `SET_VIEWPORT_SCALE_Y(0)` (`0x0a04`): `fui(0.5 * H)` (negate if using bottom-up NDC; positive for top-down Vulkan NDC)
   * `SET_VIEWPORT_SCALE_Z(0)` (`0x0a08`): `fui(1.0)`
   * `SET_VIEWPORT_OFFSET_X(0)` (`0x0a0c`): `fui(0.5 * W)`
   * `SET_VIEWPORT_OFFSET_Y(0)` (`0x0a10`): `fui(0.5 * H)`
   * `SET_VIEWPORT_OFFSET_Z(0)` (`0x0a14`): `fui(0.0)`
   * `SET_VIEWPORT_COORDINATE_SWIZZLE(0)` (`0x0a18`): `0x0000_6420` (`X=POS_X(0)`, `Y=POS_Y(2)<<4`, `Z=POS_Z(4)<<8`, `W=POS_W(6)<<12`)
   * `SET_VIEWPORT_CLIP_HORIZONTAL(0)` (`0x0c00`): `(W << 16) | 0`
   * `SET_VIEWPORT_CLIP_VERTICAL(0)` (`0x0c04`): `(H << 16) | 0`
   * `SET_VIEWPORT_CLIP_MIN_Z(0)` (`0x0c08`): `fui(0.0)`
   * `SET_VIEWPORT_CLIP_MAX_Z(0)` (`0x0c0c`): `fui(1.0)`
   * Optional scissor 0: `SET_SCISSOR_ENABLE(0)` (`0x0e00 = 1`), `SET_SCISSOR_HORIZONTAL(0)` (`0x0e04 = (xmax<<16)|xmin`), `SET_SCISSOR_VERTICAL(0)` (`0x0e08 = (ymax<<16)|ymin`).
2. **Blend 0 (optional alpha compositing, or `SET_BLEND(0)` `0x1360 = 0` for opaque copy):**
   * For standard premultiplied/straight alpha (`src_alpha`, `1 - src_alpha`):
     * `SET_BLEND(0)` (`0x1360`): `1`
     * `SET_BLEND_PER_TARGET_SEPARATE_FOR_ALPHA(0)` (`0x1e00`): `1`
     * `SET_BLEND_PER_TARGET_COLOR_OP(0)` (`0x1e04`): `0x8006` (`OGL_FUNC_ADD`)
     * `SET_BLEND_PER_TARGET_COLOR_SOURCE_COEFF(0)` (`0x1e08`): `0x4302` (`OGL_SRC_ALPHA`; or `0x4001` `OGL_ONE` for premultiplied)
     * `SET_BLEND_PER_TARGET_COLOR_DEST_COEFF(0)` (`0x1e0c`): `0x4303` (`OGL_ONE_MINUS_SRC_ALPHA`)
     * `SET_BLEND_PER_TARGET_ALPHA_OP(0)` (`0x1e10`): `0x8006` (`OGL_FUNC_ADD`)
     * `SET_BLEND_PER_TARGET_ALPHA_SOURCE_COEFF(0)` (`0x1e14`): `0x4001` (`OGL_ONE`)
     * `SET_BLEND_PER_TARGET_ALPHA_DEST_COEFF(0)` (`0x1e18`): `0x4303` (`OGL_ONE_MINUS_SRC_ALPHA`)
3. **Texture Header (TIC v2) and Sampler (TSC) pools (for textured quads):**
   * `SET_TEX_HEADER_POOL_A/B/C` (`0x1574`/`0x1578`/`0x157c`): 57-bit pool VA (32-byte aligned entries) and `max_index = count - 1`. Follow with `INVALIDATE_TEXTURE_HEADER_CACHE_NO_WFI` (`0x1428 = 0`).
   * `SET_TEX_SAMPLER_POOL_A/B/C` (`0x155c`/`0x1560`/`0x1564`): 57-bit pool VA (32-byte aligned entries) and `max_index = count - 1`. Follow with `INVALIDATE_SAMPLER_CACHE_NO_WFI` (`0x1424 = 0`).
   * **Blackwell Version 2 Pitch 2D TIC (`NVCB97_TEXHEAD_V2_PITCH_*`, 32 bytes = 8 dwords, `SET_TEXTURE_HEADER_VERSION = 1`):**
     * `MW(31:5)` (`dw0[31:5]`): `tex_va[31:5]` (32-byte aligned)
     * `MW(56:32)` (`dw1[24:0]`): `tex_va[56:32]`
     * `MW(80:64)` (`dw2[16:0]`): `pitch_bytes >> 5` (`PITCH_BITS21TO5`)
     * `MW(98:96)` `X_SOURCE`, `MW(101:99)` `Y_SOURCE`, `MW(104:102)` `Z_SOURCE`, `MW(107:105)` `W_SOURCE`: `0 = ZERO`, `2 = R`, `3 = G`, `4 = B`, `5 = A`, `6 = ONE_INT`, `7 = ONE_FLOAT` (for `BGRA8` stored as `A8B8G8R8`: `X = 4 (B)`, `Y = 3 (G)`, `Z = 2 (R)`, `W = 5 (A)`)
     * `MW(111:108)` `DATA_TYPE`: `0 = UNORM` (`1 = SNORM`, `2 = FLOAT`, `6 = UINT`)
     * `MW(118:112)` `COMPONENTS`: **`0x08`** (`A8B8G8R8`), `0x07` (`X8B8G8R8`), `0x1d` (`R8`), `0x18` (`G8R8`), **`0x01`** (`R32_G32_B32_A32`, with `DATA_TYPE = 2` for `RGBA32F`), `0x03` (`R16_G16_B16_A16`), `0x04` (`R32_G32`), `0x0f` (`R32`)
     * `MW(127:124)` `HEADER_VERSION`: **`0x2`** (`SELECT_PITCH_V2`; use **`0x3`** `SELECT_BLOCKLINEAR_V2` with `GOBS_PER_BLOCK_WIDTH/HEIGHT/DEPTH` at `MW(66:64)`/`MW(69:67)`/`MW(72:70)` for `KIND = 6` block-linear textures)
     * `MW(144:128)` `WIDTH_MINUS_ONE`: `width - 1`
     * `MW(145:145)` `NORMALIZED_COORDS`: `1` (normalized `[0, 1]` UV) or `0` (pixel coords)
     * `MW(149:149)` `S_R_G_B_CONVERSION`: `0` (linear) or `1` (sRGB)
     * `MW(153:150)` `TEXTURE_TYPE`: **`0x1`** (`TWO_D`) or `0x7` (`TWO_D_NO_MIPMAP`)
     * `MW(156:156)` `BORDER_SOURCE`: **must be `1`** (the sampler's border colour). `0` makes the texture its own border: its outer ring of stored texels becomes the border, and a sample of texel `(x, y)` returns stored texel `(x + 1, y + 1)`. `[VERIFIED-HW]` on GB202 through `0xce97` with nearest, normalized, level-0 samples: `RGBA8` `4×4` and `RGBA32F` `4×4` read `0/16` texels right with `0` and `16/16` with `1`; `RGBA32F` `2048×128` is bit-exact over all 1,048,576 words with `1`. No fault or exception is raised, and large areas of one colour look right either way.
     * `MW(82:81)` and `MW(217:216)`: a Blackwell compute runtime sets both fields to `3` in every pitch header, whatever the format. `[VERIFIED-HW]` They change no texel of the nearest level-0 reads above, so `0` is valid there.
     * `MW(176:160)` `HEIGHT_MINUS_ONE`: `height - 1`
   * **Minimal 32-byte TSC Sampler (`NV9097_TEXSAMP0/1_*`, 8 dwords, remaining words 0):**
     * `dw0`: `ADDRESS_U` (`2:0`), `ADDRESS_V` (`5:3`), `ADDRESS_P` (`8:6`) — `0 = WRAP`, **`2 = CLAMP_TO_EDGE`** (e.g. `0x0000_0092` for all `CLAMP_TO_EDGE`).
     * `dw1`: `MAG_FILTER` (`2:0`: `1 = POINT`, **`2 = LINEAR`**), `MIN_FILTER` (`5:4`: `1 = POINT`, **`2 = LINEAR`**), `MIP_FILTER` (`7:6`: **`1 = MIP_NONE`**) — e.g., `0x0000_0062` for bilinear no-mip, `0x0000_0051` for nearest.
4. **Constant buffer 0 binding (optional for uniforms / texture handle):**
   * `SET_CONSTANT_BUFFER_SELECTOR_A` (`0x2380`): `cb_size_bytes` (256-byte aligned, up to 64 KiB)
   * `SET_CONSTANT_BUFFER_SELECTOR_B` (`0x2384`): `(cb_va >> 32) & 0xff`
   * `SET_CONSTANT_BUFFER_SELECTOR_C` (`0x2388`): `cb_va & 0xffffffff`
   * `BIND_GROUP_CONSTANT_BUFFER(group)` (`0x2410 + group * 32`): `(slot << 4) | 1` (`VALID_TRUE = 1`, `SHADER_SLOT = 8:4`; `group = 0` VS, `group = 4` PS — matching `SET_PIPELINE_BINDING`).
   * Inline updates (optional): `LOAD_CONSTANT_BUFFER_OFFSET` (`0x238c`) + `NON_INC`/`ONE_INC` to `LOAD_CONSTANT_BUFFER(0)` (`0x2390`). Flush constant cache with `INVALIDATE_SHADER_CACHES_NO_WFI` (`0x0da4 = 0x1000` `CONSTANT_TRUE`, plus bit `0` `INSTRUCTION_TRUE` on new shaders).
5. **Vertex & Fragment shader binding (`NVCE97_SET_PIPELINE_*`, `j = type`: VS = `1`, PS = `5`):**
   * `SET_PIPELINE_SHADER(j)` (`0x2000 + j*64`): `(j << 4) | 1` (**VS `j = 1` -> `0x2040 = 0x11`**, **PS `j = 5` -> `0x2140 = 0x51`**)
   * `SET_PIPELINE_REGISTER_COUNT(j)` (`0x200c + j*64`): `num_gprs` (`8:0`)
   * `SET_PIPELINE_BINDING(j)` (`0x2010 + j*64`): binding group (`0` for VS, `4` for PS)
   * `SET_PIPELINE_PROGRAM_ADDRESS_A(j)` (`0x2014 + j*64`): `(sph_va >> 32) & 0xff` (**points to the 128-byte SPH v4 header immediately preceding SASS instructions**, 256-byte aligned!)
   * `SET_PIPELINE_PROGRAM_ADDRESS_B(j)` (`0x2018 + j*64`): `sph_va & 0xffffffff`
   * `SET_PIPELINE_PROGRAM_PREFETCH(j)` (`0x201c + j*64`): `min(ceil(total_bytes / 256), 127)` (bits `6:0`)
   * Keep unused stages `j = 0, 2, 3, 4` disabled (`SET_PIPELINE_SHADER(j) = (j << 4) | 0`).
6. **Vertex input (optional — or use vertexless `gl_VertexID` / `SV_VertexID` fullscreen/quad VS!):**
   * If using a vertex buffer on stream `0`:
     * `SET_VERTEX_STREAM_A_FORMAT(0)` (`0x1c00`): `(1 << 12) | stride_bytes`
     * `SET_VERTEX_STREAM_A_LOCATION_A(0)` (`0x1c04`): `(vb_va >> 32) & 0xff`
     * `SET_VERTEX_STREAM_A_LOCATION_B(0)` (`0x1c08`): `vb_va & 0xffffffff`
     * **`SET_VERTEX_STREAM_SIZE_A(0)` (`0x0600`) / `_B(0)` (`0x0604`)**: `(vb_bytes >> 32) & 0xff`, `vb_bytes & 0xffffffff` (**Turing+/Blackwell uses byte size at `0x0600+8j`, NOT legacy `LIMIT_A_A`!**)
     * `SET_VERTEX_ATTRIBUTE_A(a)` (`0x1160 + a*4`): `STREAM` (`4:0`), `SOURCE` (`6:6`, `0 = ACTIVE`, `1 = INACTIVE`), `OFFSET` (`20:7`), `COMPONENT_BIT_WIDTHS` (`26:21`: `1 = R32G32B32A32`, `2 = R32G32B32`, `4 = R32G32`, `0x0a = R8G8B8A8`), `NUMERICAL_TYPE` (`29:27`: `2 = UNORM`, `7 = FLOAT`).
7. **Topology + Draw (`DRAW_VERTEX_ARRAY_BEGIN_END_A/B`):**
   * `SET_PRIMITIVE_TOPOLOGY` (`0x1970`): **`0x0000_0004`** (`TRIANGLELIST`, 6 vertices per quad) or **`0x0000_0005`** (`TRIANGLESTRIP`, 4 vertices per quad)
   * `SET_DRAW_CONTROL_A` (`0x0260`): **`0x0000_0200`** (`PRIMITIVE_ID_FIRST = 0`, `INSTANCE_ID_FIRST = 0`, `SPLIT_MODE_NORMAL_BEGIN_NORMAL_END = 0`, `INSTANCE_ITERATE_ENABLE_TRUE = 1 << 9`)
   * `SET_DRAW_CONTROL_B` (`0x0264`): `instance_count` (`1`)
   * `DRAW_VERTEX_ARRAY_BEGIN_END_A` (`0x0270`): `first_vertex` (`0`)
   * `DRAW_VERTEX_ARRAY_BEGIN_END_B` (`0x0274`): `vertex_count` (`4` for `TRIANGLESTRIP` or `6` for `TRIANGLELIST`)

### 3.4 SM120 128-byte SPH v4 (`NVCB97_SPHV4T1` / `SPHV4T2`) control-word requirements

[COMMUNITY-RE] Verified verbatim against `clcb97sph.h` and Mesa NAK
(`nak/sph.rs`, lines 19–600). Unlike compute shaders (which have **no** SPH),
every `0xce97` graphics shader binary **must** be prefixed by a **128-byte
(32-dword) SPH v4 header** at `sph_va`, with SM120 SASS instructions starting
immediately at `sph_va + 0x80` (256-byte align `sph_va`):

| Field | Bit range `MW(hi:lo)` | Dword | Bits | Vertex (`VTG`, Type 1) | Fragment (`PS`, Type 2) |
|---|---|---:|---|---|---|
| **`SPH_TYPE`** | `4:0` | `0` | `4:0` | **`1`** (`TYPE_01_VTG`) | **`2`** (`TYPE_02_PS`) |
| **`VERSION`** | `9:5` | `0` | `9:5` | **`4`** (mandatory for `sm >= 73`, incl. SM120) | **`4`** (mandatory for `sm >= 73`, incl. SM120) |
| **`SHADER_TYPE`** | `13:10` | `0` | `13:10` | **`1`** (`VERTEX`) | **`5`** (`PIXEL`) |
| **`MRT_ENABLE`** | `14:14` | `0` | `14` | `0` | **`1`** (explicit RT outputs, no color0 broadcast) |
| `KILLS_PIXELS` | `15:15` | `0` | `15` | `0` | `1` if PS executes `KILL`/discard, else `0` |
| `DOES_GLOBAL_STORE` | `16:16` | `0` | `16` | `1` if writes global mem | `1` if writes global mem |
| **`SASS_VERSION`** | `20:17` | `0` | `20:17` | **`1`** (mandatory `nak/sph.rs:511`) | **`1`** (mandatory `nak/sph.rs:511`) |
| `DOES_LOAD_OR_STORE` | `26:26` | `0` | `26` | `1` if uses global mem | `1` if uses global mem |
| `DOES_FP64` | `27:27` | `0` | `27` | `1` if uses FP64, else `0` | `1` if uses FP64, else `0` |
| `SHADER_LOCAL_MEMORY_LOW_SIZE` | `55:32` | `1` | `23:0` | `slm_bytes` (16 B-aligned, `0` if none) | `slm_bytes` (16 B-aligned, `0` if none) |
| `SHADER_LOCAL_MEMORY_HIGH_SIZE` | `87:64` | `2` | `23:0` | `0` | `0` |
| `SHADER_LOCAL_MEMORY_CRS_SIZE` | `119:96` | `3` | `23:0` | `0` (on Volta+, `crs_size = 0`) | `0` |
| `IMAP_POSITION_X/Y/Z/W` | `191:188` | `5` | `31:28` | `0` | Set bits for `gl_FragCoord` components read |
| `IMAP_VERTEX_ID` / `IMAP_INSTANCE_ID` | `351` / `350` (VTG) | `10` | `31` / `30` | Set bit `31` (`351`) if VS reads `SV_VertexID` (`IPA`/attr `0x2f8`) | `0` |
| `GENERIC_IMAP` (VTG inputs) | `319:192` | `6..9` | 1 bit/comp | 4 bits per generic `attr[i]` (`X=0,Y=1,Z=2,W=3`) | — |
| `GENERIC_IMAP` (PS inputs, 2 bits/comp) | `447:192` | `6..13` | 2 bits/comp | — | Per component: `0 = UNUSED`, `1 = CONSTANT`, **`2 = PERSPECTIVE`**, `3 = SCREEN_LINEAR` (e.g., `UV` at generic `0` `X,Y` perspective -> `dw6 = 0x0000_000a`) |
| **`OMAP_POSITION_X/Y/Z/W`** (VTG) | `431:428` | `13` | `15:12` | **`0xf` (`dw13 |= 0x0000_f000`)** — mandatory for VS outputting clip `Position` (`0x70..0x7c`) | — |
| `GENERIC_OMAP` (VTG outputs) | `559:432` | `13..17` | 1 bit/comp | 4 bits per generic `attr[i]` (e.g., `UV` at generic `0` `X,Y` -> bits `433:432 = 0b11`, `dw13 |= 0x0003_0000`) | — |
| **`OMAP_TARGET` (`OMAP_RED/GREEN/BLUE/ALPHA`)** (PS) | `607:576` | `18` | `31:0` | — | 4 bits per RT `i`: **`dw18 = 0x0000_000f`** for RT0 `RGBA` output |
| `OMAP_SAMPLE_MASK` / `OMAP_DEPTH` (PS) | `608` / `609` | `19` | `0` / `1` | — | `0` (unless PS writes sample mask or depth) |
| `PERVERTEX_IMAP` (`_EXT`, SPH v4) | `871:640` | `20..27` | 1 bit/comp | `0` | `0` (only set for Vulkan `PerVertexKHR` barycentric attributes) |

* **Concrete minimal SPH v4 header words for a vertexless textured quad:**
  * **VS (reads `SV_VertexID`, outputs `Position.xyzw` + generic `0.xy` UV):**
    * `dw0` = `1 | (4 << 5) | (1 << 10) | (1 << 17)` = **`0x0002_0481`**
    * `dw10` = `1 << 31` = **`0x8000_0000`** (`IMAP_VERTEX_ID`)
    * `dw13` = `(0xf << 12) | (0x3 << 16)` = **`0x0003_f000`** (`OMAP_POSITION_XYZW` + `GENERIC_OMAP[0].xy`)
    * All other dwords `0`.
  * **PS (reads generic `0.xy` perspective UV, writes RT0 `RGBA`):**
    * `dw0` = `2 | (4 << 5) | (5 << 10) | (1 << 14) | (1 << 17)` = **`0x0002_5482`**
    * `dw6` = `(2 << 0) | (2 << 2)` = **`0x0000_000a`** (`GENERIC_IMAP[0].xy = PERSPECTIVE`)
    * `dw18` = **`0x0000_000f`** (`OMAP_RED/GREEN/BLUE/ALPHA(0)`)
    * All other dwords `0`.

### 3.5 Depth/Stencil (`ZT`) State, Pitch/Block-Linear Mixing Prohibition, and `CLEAR_SURFACE` (`0x19D0`) Validation

[COMMUNITY-RE] All register offsets, bitfields, and enum values below are
verified verbatim against NVIDIA's MIT Blackwell 3D class header (`clce97.h`),
Hopper/Blackwell MMU header (`gh100/dev_mmu.h`), and Mesa NVK
(`nvk_cmd_draw.c`, `nvk_cmd_clear.c`, `nvk_cmd_copy.c`); the pitch-CT +
block-linear-ZT trap behavior is cross-checked against physical GB202
`570.144.00` silicon telemetry `[VERIFIED-HW]`.

#### 3.5.1 Hardware Uniform-Layout Invariant (No Mixing `LAYOUT_PITCH` CT with `SET_ZT_SELECT = 1`)

* **Rule (`[COMMUNITY-RE]` Mesa NVK `nvk_cmd_draw.c:1042-1071, 1263-1270` + `[VERIFIED-HW]` physical GB202 `0xce97`):**
  * On NVIDIA 3D classes (`NV9097` Fermi through `NVCE97` Blackwell), depth and
    stencil (`ZT`) targets have **no pitch-linear mode** — ZROP hardware is
    exclusively **block-linear** (`PTE KIND = 0x6` when uncompressed).
  * Direct rendering to a **`LAYOUT_PITCH`** color target (`0x0814 bit 12 = 1`)
    is legal **only** when **all** of the following hold simultaneously:
    1. **No depth or stencil target is bound (`SET_ZT_SELECT` `0x1538 = 0`)**;
    2. **Every active color target uses `LAYOUT_PITCH`** (no mixing of
       `LAYOUT_PITCH` and `LAYOUT_BLOCKLINEAR` across color targets);
    3. Every active color target is 2D, non-MSAA (`SET_ANTI_ALIAS`
       `0x15d0 = 0` `MODE_1X1`), single-layer (`THIRD_DIMENSION = 1`,
       `LAYER = 0`, `ARRAY_PITCH = 0`), with both base GPU VA and row pitch
       128-byte aligned (`va % 128 == 0 && pitch % 128 == 0`).
  * **Binding a `LAYOUT_PITCH` color target (`0x0814 = 0x1000`) while
    `SET_ZT_SELECT = 1` (`0x1538 = 1`) violates the uniform-layout hardware
    invariant and traps PGRAPH with `NV_PGRAPH_CLASS_ERROR` (`0x00400110`) =
    `0x00000003` (`INVALID_OPERATION`)** on the first rasterizing or clearing
    method (`CLEAR_SURFACE` `0x19d0` or `DRAW_*`).
  * **Observed GB202 silicon proof (`[VERIFIED-HW]`):** Color-only 3D submits
    with `LAYOUT_PITCH` CT0 (`0x0814 = 0x1000`, `A8B8G8R8`, `3440×1440`, pitch
    `13824`) and `SET_ZT_SELECT = 0` executed indexed/instanced/alpha-blended
    draws with zero faults. Enabling `SET_ZT_SELECT = 1` with `ZF32` block-linear
    ZT (`0x0fe8 = 0x0a`, `0x0fec = 0x10`, `0x1228 = 3440`, `0x122c = 1440`,
    `0x1230 = 1`) while CT0 remained `LAYOUT_PITCH` immediately trapped
    `CLEAR_SURFACE` (`0x19d0 = 0x3d`) with `NV_PGRAPH_CLASS_ERROR = 0x3`
    (`st=0x012000a1`, `exc=0x0`, `cls=0x3`, `trap_addr=0x19d0`,
    `trap_lo=0x3d`).
  * **Required hardware solution:** Whenever `SET_ZT_SELECT = 1`, **all active
    color targets must use `LAYOUT_BLOCKLINEAR` (`0x0814 bit 12 = 0`)** backed
    by `NV_MMU_VER3` **`PTE KIND = 0x6` (`vram_phys | 0x681`)** VRAM. If a
    pitch-linear output buffer is subsequently needed (for scanout, host
    readback, or pitch-only consumers), detile the block-linear color target
    using Copy Engine `0xcab5` (`SET_SRC_BLOCK_SIZE = 0x0000_1010` for
    `y_log2 = 1` / `BL_32`, `SET_SRC_WIDTH = align_up(w * 4, 64)`,
    `SET_SRC_HEIGHT = h`, `LAUNCH_DMA = 0x0000_0306` / `0x0000_030e`; see
    [gb202-gsp.md](gb202-gsp.md)), or sample it directly with a
    `SELECT_BLOCKLINEAR_V2` (`0x3`) TIC header.

#### 3.5.2 PGRAPH `CLASS_ERROR` (`0x00400110`) Diagnostic Codes

[COMMUNITY-RE] Standard Fermi+ PGRAPH class/data error codes (`nv50_data_error_names`):

| `NV_PGRAPH_CLASS_ERROR` (`0x00400110`) | Symbolic name | Meaning on `0xce97` |
|---:|---|---|
| **`0x00000003`** | **`INVALID_OPERATION`** | Conflicting pipeline/surface state at execution time (e.g., `LAYOUT_PITCH` CT + `SET_ZT_SELECT = 1` on `0x19d0` `CLEAR_SURFACE` or draw; clearing an unbound target; mismatched layout/sample state) |
| `0x00000004` | `INVALID_VALUE` | Method payload value out of range or misaligned |
| `0x00000005` | `INVALID_ENUM` | Unsupported enum value in a method field |
| `0x00000006` | `INVALID_BITFIELD` | Reserved or illegal bit combination |
| `0x00000008` | `INVALID_ADDRESS` | Illegal or misaligned GPU VA |
| `0x0000000a` | `INVALID_SIZE` | Surface/transfer size constraint violated |
| `0x0000000c` | `OUT_OF_BOUNDS` | Index, layer, or coordinate out of bounds |

#### 3.5.3 Exact `NVCE97` (`0xce97`) Depth/Stencil (`ZT`) and Clear Method Bitfields

[COMMUNITY-RE] Extracted verbatim from `clce97.h` and `gh100/dev_mmu.h`:

| Method offset | Method name (`NVCE97_*`) | Exact bitfields & valid enum values | Bare-metal GB202 value (`3440×1440` `ZF32`, `y_log2 = 1`) |
|---:|---|---|---|
| `0x07f8` | `SET_ZT_READ_ONLY` | `0:0` `ENABLE_Z` (`0 = FALSE`, `1 = TRUE`); `4:4` `ENABLE_STENCIL` (`0 = FALSE`, `1 = TRUE`) | **`0x0000_0000`** (must be `0` to allow Z clears/writes) |
| `0x0d6c` | `SET_CLEAR_RECT_HORIZONTAL` | `15:0` `XMIN`, `31:16` `XMAX` | `(3440 << 16) \| 0` |
| `0x0d70` | `SET_CLEAR_RECT_VERTICAL` | `15:0` `YMIN`, `31:16` `YMAX` | `(1440 << 16) \| 0` |
| `0x0d90` | `SET_Z_CLEAR_VALUE` | `31:0` `V` (IEEE-754 `f32::to_bits()`) | `0x3f80_0000` (`1.0f`, or `0.0f` for reverse-Z) |
| `0x0da0` | `SET_STENCIL_CLEAR_VALUE` | `7:0` `V` | `0x0000_0000` |
| `0x0fe0` | `SET_ZT_A` | `7:0` `OFFSET_UPPER` (`zt_va >> 32`, 40-bit VA) | `(zt_va >> 32) & 0xff` |
| `0x0fe4` | `SET_ZT_B` | `31:0` `OFFSET_LOWER` (`zt_va & 0xffffffff`, min 512 B GOB-aligned; 64 KiB recommended) | `zt_va & 0xffffffff` (VRAM mapped **`PTE KIND = 0x6`**, `vram_phys \| 0x681`) |
| `0x0fe8` | `SET_ZT_FORMAT` | `4:0` `V`: `0x13` `Z16`, `0x14` `Z24S8`, `0x15` `X8Z24`, `0x16` `S8Z24`, `0x17` `S8`, **`0x0a` `ZF32`**, `0x19` `ZF32_X24S8`; **`8:8` `STENCIL_IS_SEPARATE`** (Blackwell `>= NVCD97`: `0 = FALSE`, `1 = TRUE` using `SET_ST_*` `0x0f00..0x0f10` + `0x120c..0x1210`) | **`0x0000_000a`** (`ZF32`, `STENCIL_IS_SEPARATE = 0`) |
| `0x0fec` | `SET_ZT_BLOCK_SIZE` | `3:0` `WIDTH` (`0 = ONE_GOB` only); `7:4` `HEIGHT` (`0 = ONE_GOB` 8 rows, **`1 = TWO_GOBS` 16 rows**, `2 = FOUR_GOBS` 32 rows, `3 = EIGHT_GOBS` 64 rows, `4 = SIXTEEN_GOBS` 128 rows, `5 = THIRTYTWO_GOBS` 256 rows); `11:8` `DEPTH` (`0 = ONE_GOB` only). **No `GOB_HEIGHT` field exists in `0xce97`** (bits `31:12` are zero; Fermi 8-row GOBs are unconditional) | **`0x0000_0010`** (`WIDTH = 0`, `HEIGHT = 1` `TWO_GOBS`, `DEPTH = 0`) |
| `0x0ff0` | `SET_ZT_ARRAY_PITCH` | `31:0` `V` = **`array_stride_B >> 2`** (**4-byte dword units**, matching `SET_COLOR_TARGET_ARRAY_PITCH` `0x081c`; `array_stride_B` aligned to block/tile size, 64 KiB recommended) | **`0x004b_9600`** (`0x012e_5800 >> 2`, or 64 KiB-aligned `0x012f_0000 >> 2 = 0x004b_c000`) |
| `0x0ff4` | `SET_SURFACE_CLIP_HORIZONTAL` | `15:0` `X`, `31:16` `WIDTH` *(Note: `0x0df8` is `SET_WINDOW_OFFSET_X`, NOT surface clip!)* | `(3440 << 16) \| 0` |
| `0x0ff8` | `SET_SURFACE_CLIP_VERTICAL` | `15:0` `Y`, `31:16` `HEIGHT` *(Note: `0x0dfc` is `SET_WINDOW_OFFSET_Y`, NOT surface clip!)* | `(1440 << 16) \| 0` |
| `0x10f8` | `SET_CLEAR_SURFACE_CONTROL` | `0:0` `RESPECT_STENCIL_MASK`, `4:4` `USE_CLEAR_RECT`, `8:8` `USE_SCISSOR0`, `12:12` `USE_VIEWPORT_CLIP0` | **`0x0000_0010`** (`USE_CLEAR_RECT_TRUE`) |
| `0x111c` | `SET_STENCIL_COMPRESSION` | `0:0` `ENABLE` (`0 = FALSE`, `1 = TRUE`) | **`0x0000_0000`** (`ENABLE_FALSE` for `KIND = 0x6`) |
| `0x1208` | `SET_ZT_SPARSE` | `0:0` `ENABLE` (`0 = FALSE`, `1 = TRUE`); `1:1` `UNMAPPED_COMPARE` (`0 = UNMAPPED_0`, `1 = FAIL_ALWAYS`) | **`0x0000_0000`** (`ENABLE_FALSE`) |
| `0x121c` | `SET_CT_SELECT` | `3:0` `TARGET_COUNT` (`0..=8`), `6:4` `TARGET0`, ..., `27:25` `TARGET7` | **`0x0000_0001`** (`TARGET_COUNT = 1`, `TARGET0 = 0`) |
| `0x1228` | `SET_ZT_SIZE_A` | `27:0` `WIDTH` = `row_stride_B / bpp` (**pixels/elements**, rounded up to 64 B GOB width: `align_up(w * bpp, 64) / bpp`) | **`3440`** (`13760 / 4`) |
| `0x122c` | `SET_ZT_SIZE_B` | `17:0` `HEIGHT` (pixels) | **`1440`** |
| `0x1230` | `SET_ZT_SIZE_C` | `15:0` `THIRD_DIMENSION` (layer count); `16:16` `CONTROL` (`0 = THIRD_DIMENSION_DEFINES_ARRAY_SIZE`, `1 = ARRAY_SIZE_IS_ONE`) | **`0x0000_0001`** (`THIRD_DIMENSION = 1`, `CONTROL = 0`, matching NVK) |
| `0x1538` | `SET_ZT_SELECT` | `0:0` `TARGET_COUNT` (`0` = no ZT bound, `1` = ZT bound) | **`0x0000_0001`** (with `LAYOUT_BLOCKLINEAR` CT) or **`0x0000_0000`** (when CT is `LAYOUT_PITCH`) |
| `0x1558` | `SET_RENDER_ENABLE_C` | `2:0` `MODE` (`0 = FALSE`, `1 = TRUE`, `2 = CONDITIONAL`, `3 = IF_EQUAL`, `4 = IF_NOT_EQUAL`) | **`0x0000_0001`** (`MODE_TRUE`) |
| `0x1590` | `SET_ACTIVE_ZCULL_REGION` | `5:0` `ID` (`0..=62` active region, **`0x3f` = none/disabled**) | **`0x0000_003f`** (emit `0x3f` + `0x1968 = 0` when ZCULL is unused, matching `nvk_cmd_draw.c:1592`) |
| `0x179c` | `SET_ZT_LAYER` | `15:0` `OFFSET` (base array layer for ZT) | **`0x0000_0000`** |
| `0x19cc` | `SET_Z_COMPRESSION` | `0:0` `ENABLE` (`0 = FALSE`, `1 = TRUE`) | **`0x0000_0000`** (`ENABLE_FALSE` for `KIND = 0x6`) |
| `0x19d0` | `CLEAR_SURFACE` | `0:0` `Z_ENABLE`, `1:1` `STENCIL_ENABLE`, `2:2` `R_ENABLE`, `3:3` `G_ENABLE`, `4:4` `B_ENABLE`, `5:5` `A_ENABLE`, `9:6` `MRT_SELECT`, `25:10` `RT_ARRAY_INDEX` | **`0x0000_003d`** (`Z \| RGBA`, `MRT = 0`, `LAYER = 0`) — legal in a single method once CT0 is `LAYOUT_BLOCKLINEAR` (`nvk_cmd_clear.c:131-140, 209-210`) |

* **Uncompressed `ZF32` `NV_MMU_VER3` `PTE KIND` (`gh100/dev_mmu.h`):** Hopper/Blackwell defines `NV_MMU_PTE_KIND` `0x0 = PITCH`, `0x1 = Z16`, `0x2 = S8`, `0x3 = S8Z24`, `0x4 = ZF32_X24S8`, `0x5 = Z24S8`, **`0x6 = GENERIC_MEMORY`**, `0x7 = INVALID`, `0x8..0xe = COMPRESSIBLE*`, `0xf = SMSKED_MESSAGE`. There is **no** separate uncompressed `ZF32` PTE kind; uncompressed `ZF32` (`D32_SFLOAT`) uses **`PTE KIND = 0x6` (`vram_phys | 0x681`)**, identical to uncompressed block-linear color targets.
* **Block-linear geometry for `3440×1440` 32 bpp (`A8B8G8R8`/`A8R8G8B8` CT0 and `ZF32` ZT) with `y_log2 = 1` (`TWO_GOBS`, 16 rows):**
  * 1 GOB = `64 B × 8 rows = 512 B`; 1 block (`y_log2 = 1`) = `64 B × 16 rows = 1,024 B`.
  * `row_stride_B = align_up(3440 * 4, 64) = 13,760` B (`215` GOBs wide) -> `row_stride_el = 13760 / 4 = 3440` (written to both `0x0808` `SET_COLOR_TARGET_WIDTH(0)` and `0x1228` `SET_ZT_SIZE_A`).
  * `height_aligned = align_up(1440, 16) = 1440` rows (`90` blocks high).
  * `layer_size_B = 13,760 * 1440 = 19,814,400 = 0x012e_5800` B (64 KiB-aligned allocation: `0x012f_0000` = 19,857,408 B).
  * `ARRAY_PITCH` (`0x081c` / `0x0ff0`): `0x012e_5800 >> 2 = 0x004b_9600` (or `0x012f_0000 >> 2 = 0x004b_c000`).

## Open Unknowns & Active RE Frontier

[UNKNOWN] Most contracts in this document are verified verbatim against NVIDIA
`open-gpu-kernel-modules` `570.144`, mainline Linux Nouveau `r535`/`r570`, and
Mesa NVK/NAK Blackwell headers (`[COMMUNITY-RE]`); physical GB202 `570.144.00`
silicon bring-up has promoted `GR0` context promotion, `0xce97` color-only
indexed/instanced/alpha-blended 3D draws, and the `LAYOUT_PITCH` CT +
`SET_ZT_SELECT = 1` `0x19d0` `CLASS_ERROR = 0x3` trap to `[VERIFIED-HW]`,
leaving these active items:

1. **Block-linear CT0 (`0x0814 = 0x0010`, `KIND = 0x6`) + `ZF32` ZT (`0x1538 = 1`) `CLEAR_SURFACE = 0x3d` & depth-tested 3D draw on physical GB202:**
   Confirm switching CT0 from `LAYOUT_PITCH` (`0x1000`) to `LAYOUT_BLOCKLINEAR`
   (`0x0010`, `WIDTH = 3440`, `PTE KIND = 0x6`) clears `NV_PGRAPH_CLASS_ERROR = 0x3`
   on `0x19d0 = 0x3d` and produces pixel-exact depth-tested output after
   `0xcab5` detiling.
2. **Exact symbolic bitfield definition of `promoteEntry.physAttr = 4`:**
   Nouveau `r535/gr.c` hardcodes `physAttr = 4` for contiguous VRAM GR context
   buffers (`[COMMUNITY-RE]`, verified working on physical GB202 `[VERIFIED-HW]`);
   the symbolic `ctrl2080gpu.h` macro definition is outside the current sparse
   `570.144` header checkout.
3. **`QMDV05_00_SASS_VERSION` (`0x00`), `SET_QMD_VERSION` (`0x0288`), and `SET_SPA_VERSION` (`0x0310`) on bare-metal SM120:**
   Confirm on silicon that omitting `0x0288`/`0x0310` and setting
   `QMDV05_00_SASS_VERSION = 0x00` (matching Mesa NVK/NAK) executes SM120
   compute SASS cleanly, and verify whether `ptxas -arch=sm_120` `c[0x0]`
   (`0x358`/`0x360`/`0x370`/`0x380`) runs without additional hidden constant
   fields.
4. **Minimal `0xce97` optional workarounds verification:**
   Confirm on physical GB202 whether omitting optional MME `SET_PRIV_REG`
   workarounds (SM `0x4243a4` / `0x4246a8`) and `SET_VARIABLE_PIXEL_RATE_SAMPLE_ORDER`
   remains fault-free across full depth-tested multi-pass UI/3D workloads.

## Revision Log

- 2026-12-14 · r3 · Section 3.3: pitch `TEXHEAD_V2` `BORDER_SOURCE` (`MW(156)`) must be `1` (with `0` every sample reads one texel right and one down, `[VERIFIED-HW]`), the `RGBA32F`/`RGBA16F`/`RG32F`/`R32F` `COMPONENTS` codes, and the two hint fields a Blackwell compute runtime sets, from header words it wrote in this project's own process and a one-bit-at-a-time 3D readback on GB202.
- 2026-12-13 · r2 · Added Section 3.5 documenting the `NVCE97` (`0xce97`) hardware uniform-layout invariant (prohibiting `LAYOUT_PITCH` CT `0x0814 bit 12 = 1` combined with block-linear `SET_ZT_SELECT = 1`, observed as `NV_PGRAPH_CLASS_ERROR = 0x3` `INVALID_OPERATION` on `0x19d0` `CLEAR_SURFACE = 0x3d` `[VERIFIED-HW]`), complete `ZT`/clear/clip/ZCULL method bitfields from `clce97.h`, `NV_MMU_PTE_KIND_GENERIC_MEMORY = 0x6` confirmation for uncompressed `ZF32` from `gh100/dev_mmu.h`, and complete `LAYOUT_BLOCKLINEAR` CT0 + `0xcab5` detile contract for `3440×1440` 32 bpp surfaces.
- 2026-12-13 · r1 · Initial clean-room Stage-A specification of GB202 R570.144 `GR0` multi-buffer context promotion (`0x20800a32` 1,664 B, golden + 8-buffer user `0x2080012b`, `0x20800137`/`0x20800138` GPC/TPC queries, `NV_MMU_VER3` `PRIVILEGE` PTE PCF `0x12`/`0x16`), `NVCEC0` (`0xcec0`) SM120 channel init + complete `QMDV05_00` field/SMEM-carveout/`SEND_SIGNALING_PCAS2_B` (`0x3`) + `c[0x0]` contracts, and minimal `NVCE97` (`0xce97`) 3D init + `CLEAR_SURFACE` + textured quad (TIC v2/TSC) + 128-byte SM120 SPH v4 control-word contract.
