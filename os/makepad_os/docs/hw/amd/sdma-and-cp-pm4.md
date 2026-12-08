---
doc_id: amd.sdma-and-cp-pm4
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public AMD SDMA v4/v5/v6 and CP PM4 Type-3 packet specifications, 2026-12-06"
applies_to: "SDMA v4..v7 and CP GFX/MEC PM4 (GFX9..GFX12)"
---

# SDMA Rings and Command Processor (CP) PM4 Packets

Command submission on AMD GPUs uses memory-mapped ring buffers in system DMA memory or VRAM, advanced by writing a 64-bit write pointer (`WPTR`) to the PCIe BAR2 **Doorbell** aperture.

## UEFI-preinitialized fast path vs cold PSP/SMU boot

1. **UEFI GOP fast path (primary on AMD Embedded APUs):** When UEFI boots with display output active, the platform firmware (PSP/MP0 + SMU/MP1 + AtomBIOS) has already brought up memory training, clocks, power rails, and basic GFX/DCN power states. The driver verifies `MP0` / `MP1` liveness, sets up `VM_CONTEXT0`, initializes SDMA0 and CP GFX RB0 rings, and runs hardware fence probes (`probe_sdma_fence`, `probe_gfx_fence`) without resetting the active display pipe.
2. **Cold firmware load (dGPU secondary / headless recovery) [PROVISIONAL]:** When `CP_ME_CNTL` reports halted/unloaded microcode (`ME`/`PFP`/`CE`/`MEC` or `SDMA` F32 microcontroller uninitialized), the driver must load signed microcode blobs (`pfp`, `me`, `mec`, `sdma`) through PSP (`MP0_SMN_C2PMSG_*`) before unhalting `CP_ME_CNTL` and `SDMA0_F32_CNTL`.

## SDMA v4 / v5 / v6 Ring Buffer & Packets

### Ring setup (`SDMA0_GFX_RB_*`)
- `RB_BASE` / `RB_BASE_HI`: 256-byte-aligned GPU VA of the power-of-two ring (`size = 2^N` dwords; `RB_SIZE` field stores `log2(ring_dwords)`).
- `RB_RPTR_ADDR_LO` / `HI`: GPU VA of a 64-bit host-visible write-back memory word where SDMA posts its read pointer.
- `RB_WPTR` / `RB_WPTR_HI`: write pointer in **bytes** (SDMA v4/v5/v6) modulo ring size; written to BAR2 doorbell at `doorbell_dw * 4` as a 64-bit store.
- `SDMA0_GFX_DOORBELL` & `SDMA0_GFX_DOORBELL_OFFSET`: enable doorbell routing (`ENABLE = 1`, `OFFSET = doorbell_dw`).

### Core SDMA packet encodings (32-bit little-endian dwords)

| Packet | Header (`dw0`) | Payload |
|---|---|---|
| `SDMA_OP_NOP` (`0x00`) | `(0x00) \| ((extra_dwords & 0x3FFF) << 16)` | `extra_dwords` zero words |
| `SDMA_OP_COPY` linear (`0x01`, subop `0x00`) | `0x01` | `dw1`: `count - 1` (bytes, GFX9+: `count - 1`), `dw2`: `0`, `dw3..4`: `src_va` (64-bit), `dw5..6`: `dst_va` (64-bit) |
| `SDMA_OP_FENCE` (`0x05`) | `0x05` | `dw1..2`: `fence_gpu_va` (64-bit), `dw3`: `seq: u32` |
| `SDMA_OP_TRAP` (`0x06`) | `0x06` | `dw1`: `ctx_id: u32` (raises IH interrupt) |
| `SDMA_OP_CONST_FILL` (`0x0B`) | `0x0B \| (2 << 30)` (32-bit fill) | `dw1..2`: `dst_va` (64-bit), `dw3`: `fill_value: u32`, `dw4`: `byte_count - 1` |

## Command Processor (CP) GFX Ring (`CP_RB0_*`) & PM4 Type-3 Packets

### GFX ring setup
- `CP_RB0_BASE` / `CP_RB0_BASE_HI`: 256-byte-aligned GPU VA shifted right by 8 (`va >> 8`).
- `CP_RB0_CNTL`: `RB_BUFSZ = log2(ring_dwords) - 1`, `RB_BLKSZ = log2(fetch_dwords) - 1`, `RPTR_WRENA = 1`.
- `CP_RB0_RPTR_ADDR` / `HI`: write-back address of 32-bit hardware RPTR.
- `CP_RB_DOORBELL_CONTROL`: `DOORBELL_OFFSET = doorbell_dw`, `DOORBELL_EN = 1`.
- Write `WPTR` (in dwords, 64-bit) to `CP_RB0_WPTR` / `WPTR_HI` and ring BAR2 doorbell at `doorbell_dw * 4`.

### PM4 Type-3 packet header

```text
bits [31:30] = 0b11        (Type-3 packet)
bits [29:16] = count - 1   (number of body dwords minus 1; 0 means 1 body dword)
bits [15:8]  = opcode      (PKT3_*)
bits [7:1]   = 0           (reserved / shader_type: 0=GFX, 1=COMPUTE)
bit  [0]     = predicate   (0=unconditional)
```

### Register-space base offsets (in dwords)

| PM4 packet | Opcode | Base DWORD offset | Target block |
|---|---|---|---|
| `PKT3_SET_CONFIG_REG` | `0x68` | `0x0000_2000` | Global GFX config registers |
| `PKT3_SET_SH_REG` | `0x76` | `0x0000_2C00` | Shader program & user-data SGPRs (`SPI_SHADER_*`, `COMPUTE_*`) |
| `PKT3_SET_CONTEXT_REG` | `0x69` | `0x0000_A000` | 3D pipeline state (`CB_*`, `DB_*`, `PA_*`, `SPI_PS_*`, `VGT_*`) |
| `PKT3_SET_UCONFIG_REG` | `0x79` | `0x0000_C000` | User-config state (`VGT_PRIMITIVE_TYPE`, counters) |

### Key PM4 Type-3 opcodes

| Opcode | Value | Purpose |
|---|---|---|
| `PKT3_NOP` | `0x10` | No-op / ring padding |
| `PKT3_DISPATCH_DIRECT` | `0x15` | Launch compute grid `(dim_x, dim_y, dim_z, dispatch_initiator)` |
| `PKT3_DRAW_INDEX_2` | `0x27` | Indexed 3D draw (`max_size`, `index_base_lo`, `index_base_hi`, `index_count`, `draw_initiator`) |
| `PKT3_INDEX_TYPE` | `0x2A` | Select 16-bit (`0`) or 32-bit (`1`) index elements |
| `PKT3_DRAW_INDEX_AUTO` | `0x2D` | Non-indexed 3D draw (`vertex_count`, `draw_initiator`) |
| `PKT3_NUM_INSTANCES` | `0x2F` | Set hardware instance count (`>= 1`) |
| `PKT3_WAIT_REG_MEM` | `0x3C` | Poll register or memory word against reference & mask |
| `PKT3_INDIRECT_BUFFER` | `0x3F` | Jump to secondary PM4 command buffer (`ib_lo`, `ib_hi`, `ib_size \| vmid << 24`) |
| `PKT3_EVENT_WRITE` | `0x46` | Trigger VGT/CS/PS/CB events (`CACHE_FLUSH_AND_INV_TS_EVENT`, `CS_PARTIAL_FLUSH`, `PS_PARTIAL_FLUSH`) |
| `PKT3_RELEASE_MEM` | `0x49` | Flush caches (`BOTTOM_OF_PIPE_TS` / `CS_DONE`) and write 64-bit fence value + optional interrupt |
| `PKT3_ACQUIRE_MEM` | `0x58` | Coherency barrier invalidating L1/L2/CB/DB caches across an address span |

## Open Unknowns & Active RE Frontier

- [HARDWARE VERIFY] Doorbell DWORD index assignments (`default_gfx_doorbell_dw`, `default_sdma0_doorbell_dw`) and `CP_RB_DOORBELL_RANGE_LOWER/UPPER` bounds vary slightly between GFX9, GFX10.3, and GFX11; verify against live BAR2 doorbell range on target APU.
- [PROVISIONAL] Compute MEC HQD (`CP_HQD_*`) setup for dedicated async compute queues uses KIQ or direct SRBM/GRBM bank selection; primary compute dispatch also executes cleanly on GFX RB0 with `shader_type = 1`.

## Revision Log

- 2026-12-06 · r1 · Documented SDMA v4/v5/v6 and CP GFX/Compute PM4 Type-3 command submission contracts.
