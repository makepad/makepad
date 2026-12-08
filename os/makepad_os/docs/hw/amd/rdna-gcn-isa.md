---
doc_id: amd.rdna-gcn-isa
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "AMD Vega (GFX9), RDNA2 (GFX10.3), and RDNA3 (GFX11) Public ISA Architecture Guides, 2026-12-06"
applies_to: "GCN5 (GFX9), RDNA2 (GFX10.3), RDNA3 (GFX11), RDNA3.5 (GFX11.5)"
---

# Clean-Room GCN5 / RDNA2 / RDNA3 Shader ISA and 3D Pipeline Reference

`makepad-os-amd-isa` targets three concrete AMD machine ISAs from one unified MIR and linear-scan allocator:
- **GCN5 (`GFX9`)**: Wave64 (`EXEC` = 64-bit), 32-bit `VINTRP`, `SMEM = 0b110000`, `EXP = 0b110001`.
- **RDNA2 (`GFX10.3`)**: Native Wave32 (`EXEC_LO` = 32-bit), 32-bit `VINTRP`, `SMEM = 0b111101`, `EXP = 0b111110`.
- **RDNA3 (`GFX11` / `GFX11.5`)**: Native Wave32, 64-bit `VINTERP` dual-source interpolation, renumbered `SOPP`/`SOP1`/`SOP2`/`VOP2` opcodes, `S_WAITCNT` packed bitfield (`expcnt[2:0]`, `lgkmcnt[9:4]`, `vmcnt[15:10]`).

## Register files and operands

- **SGPRs (`s0..s105`)**: Uniform per-wave scalar 32-bit registers (encoded `0..105`; `VCC_LO=106`, `VCC_HI=107`, `M0=124` on GFX9/10.3 or `125` on GFX11, `EXEC_LO=126`, `EXEC_HI=127`).
- **Inline constants**: `128..192` = integers `0..64`; `193..208` = `-1..-16`; `240..248` = floats `0.5, -0.5, 1.0, -1.0, 2.0, -2.0, 4.0, -4.0, 1/(2*pi)`.
- **32-bit literal**: `255` (`0xFF`) consumes an extra 32-bit instruction word immediately following the instruction.
- **DPP8 / DPP16**: `250` (`0xFA`) on `VOP1`/`VOP2` consumes a 32-bit DPP control word for cross-lane quad swizzles (`0xB1` = `[1,0,3,2]` for `dFdx`, `0x4E` = `[2,3,0,1]` for `dFdy`).
- **VGPRs (`v0..v255`)**: Per-lane vector 32-bit registers (encoded `256..511` in 9-bit `VSRC` fields, or `0..255` in 8-bit `VDST`/`VSRC1` fields).

## Instruction encoding formats

| Format | Width | Encoding prefix (`dw0`) | Notes |
|---|---|---|---|
| `VOP2` | 32-bit (+32 lit/DPP) | `bit 31 = 0`, `op[30:25]`, `vdst[24:17]`, `vsrc1[16:9]`, `src0[8:0]` | Core float/int ALU (`ADD`, `SUB`, `MUL`, `MIN`, `MAX`, `AND`, `OR`, `XOR`, `LSHLREV`, `LSHRREV`, `ASHRREV`, `FMAC`, `CNDMASK`) |
| `VOP1` | 32-bit (+32 lit/DPP) | `bits [31:25] = 0b0111111`, `vdst[24:17]`, `op[16:9]`, `src0[8:0]` | `MOV`, `CVT`, `FLOOR`, `CEIL`, `TRUNC`, `RNDNE`, `FRACT`, `EXP`, `LOG`, `RCP`, `RSQ`, `SQRT`, `SIN`, `COS`, `NOT` |
| `VOPC` | 32-bit (+32 lit) | `bits [31:25] = 0b0111110`, `op[24:17]`, `vsrc1[16:9]`, `src0[8:0]` | Vector comparisons writing `VCC` |
| `VOP3` | 64-bit | `dw0[31:26] = 0b110100`, `op[25:16]`, `clamp[15]`, `abs[10:8]`, `vdst[7:0]` | 3-source ops (`FMA_F32`, `MUL_LO_U32`, `BFE_U32`) and source modifiers (`abs`, `neg`) |
| `SOP2` | 32-bit (+32 lit) | `bits [31:30] = 0b10`, `op[29:23]`, `sdst[22:16]`, `ssrc1[15:8]`, `ssrc0[7:0]` | Scalar ALU & `EXEC` mask ops (`S_ANDN2_B32/64` for `discard`) |
| `SOP1` | 32-bit (+32 lit) | `bits [31:23] = 0b101111101`, `sdst[22:16]`, `op[15:8]`, `ssrc0[7:0]` | `S_MOV_B32/64`, `S_WQM_B32/64`, `S_AND_SAVEEXEC_B32/64` |
| `SOPC` | 32-bit (+32 lit) | `bits [31:23] = 0b101111110`, `op[22:16]`, `ssrc1[15:8]`, `ssrc0[7:0]` | Scalar compare writing `SCC` |
| `SOPK` | 32-bit | `bits [31:28] = 0b1011`, `op[27:23]`, `sdst[22:16]`, `simm16[15:0]` | 16-bit immediate scalar moves/adds |
| `SOPP` | 32-bit | `bits [31:23] = 0b101111111`, `op[22:16]`, `simm16[15:0]` | `S_NOP`, `S_ENDPGM`, `S_BRANCH`, `S_CBRANCH_*`, `S_WAITCNT`, `S_BARRIER` |
| `SMEM` | 64-bit | GFX9 `0b110000`, GFX10.3/11 `0b111101` | Scalar constant/uniform loads (`S_LOAD_DWORD`, `S_LOAD_DWORDX4`, `S_BUFFER_LOAD_DWORDX4`) |
| `MUBUF` | 64-bit | `dw0[31:26] = 0b111000` | Untyped vertex/instance/uniform buffer loads & stores via 128-bit `V#` |
| `MIMG` | 64-bit | `dw0[31:26] = 0b111100` | 2D texture sampling (`IMAGE_SAMPLE`, `_L`, `_C_LZ`, `_D`) via `T#` (SGPR8) + `S#` (SGPR4) |
| `VINTRP` / `VINTERP` | 32-bit (9/10.3) / 64-bit (11) | `0b110010` (GFX9/10.3) / `0b110011` (GFX11) | Fragment varying attribute interpolation (`P1`/`P2`/`MOV` or `P10`/`P2`) |
| `EXP` | 64-bit | GFX9 `0b110001`, GFX10.3/11 `0b111110` | Vertex outputs (`POS0`, `PARAM0..31`) and Fragment outputs (`MRT0..7`, `NULL`) |
| `DS` | 64-bit | `dw0[31:26] = 0b110110` | Workgroup LDS `DS_READ_B32` / `DS_WRITE_B32` |
| `GLOBAL` | 64-bit | `dw0[31:26] = 0b110111` | Flat 64-bit `GLOBAL_LOAD_DWORD` / `GLOBAL_STORE_DWORD` for compute storage buffers |

## Key GFX9 vs GFX10.3 vs GFX11 encoding differences

| Instruction | GFX9 | GFX10.3 | GFX11 |
|---|---|---|---|
| `S_ENDPGM` (`SOPP`) | `0x01` | `0x01` | `0x30` |
| `S_BRANCH` (`SOPP`) | `0x02` | `0x02` | `0x20` |
| `S_CBRANCH_SCC0/1` | `0x04 / 0x05` | `0x04 / 0x05` | `0x21 / 0x22` |
| `S_CBRANCH_EXECZ/NZ` | `0x08 / 0x09` | `0x08 / 0x09` | `0x25 / 0x26` |
| `S_BARRIER` | `0x0A` | `0x0A` | `0x3D` |
| `S_WAITCNT` | `0x0C` (`vm[3:0]\|exp[6:4]\|lgkm[11:8]`) | `0x0C` (`vm[3:0]\|exp[6:4]\|lgkm[13:8]`) | `0x09` (`exp[2:0]\|lgkm[9:4]\|vm[15:10]`) |
| `S_MOV_B32` (`SOP1`) | `0x00` | `0x03` | `0x00` |
| `V_ADD_F32` / `V_MUL_F32` (`VOP2`) | `0x01 / 0x05` | `0x03 / 0x08` | `0x03 / 0x08` |
| `V_AND_B32` / `V_OR_B32` / `V_XOR_B32` | `0x13 / 0x14 / 0x15` | `0x19 / 0x1A / 0x1B` | `0x1B / 0x1C / 0x1D` |
| `V_SIN_F32` / `V_COS_F32` (`VOP1`) | `0x29 / 0x2A` | `0x35 / 0x36` | `0x35 / 0x36` |

Note: AMD `V_SIN_F32` / `V_COS_F32` take input in **turns** (`radians / (2 * pi)`), so `lower.rs` multiplies radians by `1 / (2 * pi)` (`0.15915494`) before issuing `V_SIN_F32` / `V_COS_F32`.

## SPI Shader Resource Descriptors (`V#`, `T#`, `S#`) and Register Granules

- **`V#` (`SQ_BUF_RSRC`, 4 dwords / 16 B)**: `dw0 = base_lo`, `dw1 = base_hi[15:0] | stride[29:16]`, `dw2 = num_records`, `dw3 = dst_sel[11:0] | format | oob_select`.
- **`T#` (`SQ_IMG_RSRC`, 8 dwords / 32 B)**: `dw0 = base_addr >> 8`, `dw1 = base_addr_hi | format`, `dw2 = (width - 1) | ((height - 1) << 14)`, `dw3 = dst_sel | type=2D`, `dw4 = pitch - 1` (linear).
- **`S#` (`SQ_IMG_SAMP`, 4 dwords / 16 B)**: `dw0 = clamp_x/y/z`, `dw2 = xy_mag_filter | xy_min_filter | mip_filter`.
- **`SPI_SHADER_PGM_RSRC1`**: `VGPRS = ceil(vgpr_count / granule) - 1` (granule `4` for Wave64, `8` for Wave32 on RDNA2/3), `SGPRS = ceil(sgpr_count / 8) - 1`, `FLOAT_MODE = 0xC0`, `DX10_CLAMP = 1`.
- **`SPI_SHADER_PGM_RSRC2`**: `USER_SGPR` (number of SGPRs loaded from `SPI_SHADER_USER_DATA_*`, typically `2` for a 64-bit descriptor table pointer), `SCRATCH_EN = 0`.

## Open Unknowns & Active RE Frontier

- [HARDWARE VERIFY] GFX11 `VINTERP` requires LDS parameter loading (`LDS_PARAM_LOAD` / `V_INTERP_P10_F32` + `V_INTERP_P2_F32`) and `SPI_PS_INPUT_CNTL_n` attribute ordering to match the hardware prim-export packing on live RDNA3 silicon.
- [PROVISIONAL] RDNA4 (`GFX12`) splits `S_WAITCNT` into separate `S_WAIT_LOADCNT`, `S_WAIT_STORECNT`, `S_WAIT_SAMPLECNT`, `S_WAIT_EXPCNT`, `S_WAIT_KMCNT` instructions.

## Revision Log

- 2026-12-06 · r1 · Documented clean-room GCN5/RDNA2/RDNA3 instruction encodings, per-arch opcode tables, DPP derivatives, and descriptor formats.
