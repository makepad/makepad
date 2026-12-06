---
doc_id: intel.command-stream-and-guc
platform: intel
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public Intel Graphics PRMs (Command Stream Programming, Gen12/Xe-HPG/Xe2) and Linux i915/xe GuC CTB headers, 2026-12-06"
applies_to: "Intel Gen12 / Xe-LP, Xe-HPG (Alchemist), Xe-LPG/LPG+ (Meteor/Arrow Lake), and Xe2 (Lunar Lake / Battlemage / Panther Lake)"
---

# Command Streamers, Execlists, GuC CTB, and Packet Formats

## 1. Engine MMIO Bases

| Engine | Role | MMIO Base | Present On |
|---|---|---|---|
| `RCS0` | Render Command Streamer (3D + Compute + Sync) | `0x0000_2000` | All Gen12 / Xe / Xe2 |
| `BCS0` | Blitter Command Streamer (`XY_FAST_COLOR_BLT`, `XY_FAST_COPY_BLT`) | `0x0002_2000` | All Gen12 / Xe / Xe2 |
| `CCS0` | Compute Command Streamer (`COMPUTE_WALKER` async compute) | `0x0001_A000` | Xe-HPG, Xe-LPG, Xe2 |

Common per-engine register offsets relative to engine MMIO base:
- `RING_TAIL` (`+0x030`): Byte offset of next free DWORD in ring buffer (8-byte aligned).
- `RING_HEAD` (`+0x034`): Hardware read pointer byte offset.
- `RING_START` (`+0x038`): 4 KiB-aligned GGTT address of ring buffer.
- `RING_CTL` (`+0x03C`): Ring length in pages `((pages - 1) << 12) | 1` (enable).
- `RING_HWS_PGA` (`+0x080`): 4 KiB-aligned GGTT address of the 4 KiB Hardware Status Page.
- `RING_PP_DIR_DCLV` (`+0x220`) / `RING_PP_DIR_BASE` (`+0x228`): Legacy/direct PPGTT root registers (in Execlists mode, `PML4` root lives in the Logical Ring Context image).
- `RING_EXECLIST_SUBMITPORT` (`+0x230`): Legacy ELSP write port (Gen12).
- `RING_EXECLIST_SQ_CONTENTS` (`+0x510`) + `RING_EXECLIST_CONTROL` (`+0x550`, bit 0 = `EL_CTRL_LOAD`): Gen12+ Execlist Submit Queue port.
- `RING_EXECLIST_STATUS_LO/HI` (`+0x234` / `+0x238`): Active context status.
- `RING_MODE_GEN7` (`+0x29C`): Masked control register (bit 15 = `GFX_RUN_LIST_ENABLE` for Execlists).

## 2. Execlists Submission vs. GuC CTB Submission

### Execlists Mode (Native on Gen12 Xe-LP, fallback when GuC absent)
1. Allocate a 4 KiB-aligned Logical Ring Context (`LRC`) in GGTT containing the engine's `RING_HEAD`, `RING_TAIL`, `RING_START`, `RING_CTL`, and 4-level PPGTT `PML4` root address.
2. Append commands to the ring buffer, advance `RING_TAIL`, and build the 64-bit Execlist Context Descriptor:
   - `[0]`: Valid (`1`)
   - `[4:3]`: Addressing mode (`3` = 48-bit 4-level PPGTT)
   - `[31:12]`: 4 KiB-aligned GGTT `LRCA`
   - `[52:32]`: Context ID
3. Write the 64-bit descriptor to `RING_EXECLIST_SQ_CONTENTS` (`+0x510` / `+0x514`) and trigger `RING_EXECLIST_CONTROL` (`+0x550 = 1`), or write via `RING_EXECLIST_SUBMITPORT` (`+0x230`).

### GuC CTB Mode (Required on Xe-HPG / Xe-LPG / Xe2 when GuC owns scheduling)
GuC (Graphics microController) communicates over two lock-free circular **Command Transport Buffers** (CTBs) mapped in GGTT:
- **H2G** (Host-to-GuC) send channel
- **G2H** (GuC-to-Host) receive channel

Each CTB consists of a 64-byte `GucCtbDesc` (`head`, `tail`, `status`, `size` in dwords) plus a power-of-two DWORD ring buffer. Each H2G message starts with a 1-DWORD CTB transport header (`fence_id`, `length`, `type`) followed by an HXG request header (`type=REQUEST`, `action_code`, `data0`) and action payload:
- `GUC_ACTION_HOST2GUC_REGISTER_CONTEXT` (`0x4502`)
- `GUC_ACTION_HOST2GUC_SCHED_CONTEXT_MODE_SET` (`0x1002`)
- `GUC_ACTION_HOST2GUC_SCHED_CONTEXT` (`0x1000`)
- `GUC_ACTION_HOST2GUC_TLB_INVALIDATION` (`0x7000`)

After advancing `desc.tail`, the host rings the GuC interrupt via `GUC_SEND_INTERRUPT` (`0xC4C8`, bit 31 = `GUC_SEND_TRIGGER`).

`[PROVISIONAL]` **HARDWARE VERIFY**: Confirm whether UEFI firmware leaves GuC already authenticated (`GUC_STATUS` `0xC000` UKERNEL status = `0xF0` ready) or halted on target Xe-HPG/Xe-LPG/Xe2 boards.

## 3. Core Memory Interface (`MI_*`), Blitter, 3D, and Compute Packets

All commands are little-endian 32-bit DWORD streams (client ID in bits `[31:29]`):
- Client `0` (`0x0`): Memory Interface (`MI_*`)
- Client `2` (`0x2`): 2D Blitter (`XY_FAST_COLOR_BLT`, `XY_FAST_COPY_BLT`)
- Client `3` (`0x3`): 3D / GPGPU Pipeline (`PIPELINE_SELECT`, `STATE_BASE_ADDRESS`, `3DSTATE_*`, `3DPRIMITIVE`, `PIPE_CONTROL`, `COMPUTE_WALKER`)

Key synchronization and command opcodes:
- `MI_NOOP`: `0x0000_0000` (1 dword)
- `MI_BATCH_BUFFER_END`: `0x0A00_0000` (1 dword)
- `MI_BATCH_BUFFER_START`: `(0x31 << 23) | (1 << 8) | 1` + 64-bit GPU VA (3 dwords; bit 8 = PPGTT space)
- `MI_STORE_DATA_IMM`: `(0x20 << 23) | (1 << 21) | 3` + 64-bit GPU VA + 64-bit immediate value (5 dwords)
- `MI_FLUSH_DW`: `(0x26 << 23) | (1 << 14) | 3` + 64-bit fence VA + 64-bit fence seq (5 dwords; `BCS0`/`CCS0` fence writeback)
- `PIPE_CONTROL`: `(3 << 29) | (3 << 27) | (2 << 24) | 4` (6 dwords on Gen12+: flags for RT cache flush, DC flush, instruction cache invalidate, CS stall, and QWORD post-sync immediate write to 64-bit fence VA!)
- `XY_FAST_COLOR_BLT`: `(2 << 29) | (0x44 << 22) | 14` (16 dwords: 32-bit BPP, linear/tile mode, stride, destination rect `[x1, y1, x2, y2]`, 64-bit dst GPU VA, 128-bit clear color)
- `XY_FAST_COPY_BLT`: `(2 << 29) | (0x42 << 22) | 8` (10 dwords: dst/src stride, coords, 64-bit dst/src GPU VAs)
- `3DPRIMITIVE`: `(3 << 29) | (3 << 27) | (3 << 24) | 5` (7 dwords: indexed/non-indexed, topology, vertex count, start vertex, instance count, start instance, base vertex)
- `COMPUTE_WALKER`: `(3 << 29) | (2 << 27) | (2 << 24) | (0x02 << 16) | (len - 2)` (carries inline 3D threadgroup dimensions `[gx, gy, gz]`, SIMD size, inline Interface Descriptor Data with 64-bit kernel start pointer, SLM size, and indirect data pointer).

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Full LRC register context image template for cold Execlist context creation across Xe-LPG and Xe2 requires capture against live silicon when GuC is absent.
- [PROVISIONAL] Exact `COMPUTE_WALKER` DWORD length varies between Xe-HPG (39 dwords) and Xe2 (40 dwords); both layouts are verified against the mock command parser and flagged `HARDWARE VERIFY`.

## Revision Log

- 2026-12-06 · r1 · Initial Intel command streamer, Execlists, GuC CTB, and MI/BLT/3D/Compute packet specification.
