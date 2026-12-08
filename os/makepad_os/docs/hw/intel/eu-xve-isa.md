---
doc_id: intel.eu-xve-isa
platform: intel
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public Intel Graphics PRMs (Vol. 2d / Vol. 7 3D-Media-GPGPU & EU ISA for Gen12/Xe-LP, Xe-HPG, Xe2) and Mesa Intel Brw/Elk compiler baseline, 2026-12-06"
applies_to: "Intel Gen12 / Xe-LP, Xe-HPG (Alchemist), Xe-LPG (Meteor/Arrow Lake), and Xe2 (Lunar Lake / Battlemage / Panther Lake)"
---

# Intel Gen12 / Xe-HPG / Xe2 EU & XVE 128-bit ISA Reference

## 1. Execution Units (EU / XVE) and Register File

| Property | `Gen12XeLp` (12.0) | `XeHpg` / `XeLpg` (12.55 / 12.70) | `Xe2` (20.01 / 20.04 / 30.00) |
|---|---|---|---|
| Vector engine | Gen12 EU | Xe Vector Engine (XVE) | Xe2 Vector Engine (XVE) |
| Native SIMD width | SIMD8 / SIMD16 | SIMD8 / SIMD16 | SIMD16 / SIMD32 |
| GRF register size | 32 bytes (8 × `f32`) | 32 bytes (8 × `f32`) | 64 bytes (16 × `f32`) |
| GRFs per thread | 128 (`r0..r127`, 4 KiB) | 128 (`r0..r127`, 256 large) | 256 (`r0..r255`, 16 KiB) |
| Architecture Register File (ARF) | `null`, `a0`, `acc0`, `f0..f1`, `ce0`, `ip`, `sr0` | Same | Same + `f0..f3` |
| SWSB width | 8 bits (`[15:8]`) | 8 bits (`[15:8]`) | 10 bits (`[17:8]`) |
| SBID tokens | 16 (`$0..$15`) | 16 (`$0..$15`) | 32 (`$0..$31`) |
| Dataport | Legacy HDC + URB + Sampler + RTW | LSC (`UGM`/`SLM`/`TGM`) + URB + Sampler + RTW | Unified LSC (`UGM`/`SLM`/`TGM`) + URB + Sampler + RTW |

## 2. 128-bit Native Instruction Encoding (`[u32; 4]`)

Every uncompressed Intel Gen12/Xe-HPG/Xe2 instruction is **128 bits (16 bytes, 4 little-endian DWORDs)**:

- **DWORD 0 (`[31:0]`)**:
  - `[6:0]`: 7-bit Opcode (`sync=0x01`, `jmpi=0x20`, `if=0x22`, `else=0x24`, `endif=0x25`, `while=0x27`, `break=0x28`, `cont=0x29`, `halt=0x2A`, `send=0x31`, `math=0x38`, `add=0x40`, `mul=0x41`, `mad=0x5B`, `nop=0x60`, `mov=0x61`, `sel=0x62`, `not=0x64`, `and=0x65`, `or=0x66`, `xor=0x67`, `shr=0x68`, `shl=0x69`, `asr=0x6C`, `cmp=0x70`)
  - `[15:8]`: SWSB (Software Scoreboard — 8 bits on Gen12/Xe-HPG; extended to `[17:8]` 10 bits on Xe2)
  - `[23:21]`: `ExecSize` (`0=1, 1=2, 2=4, 3=8, 4=16, 5=32`)
  - `[27:24]`: `PredCtrl` (`0=None`, `1=Normal`, `2=Any4h`, `...`)
  - `[28]`: `PredInv`
  - `[29]`: `CmptCtrl` (`0` = native 128-bit)
  - `[30]`: `BranchCtrl` / `DebugCtrl`
  - `[31]`: `MaskCtrl` (`NoMask` / `W` write-enable override)
- **DWORD 1 (`[63:32]`)**:
  - `[35:32]`: `CondMod` (ALU/CMP: `1=Z/EQ, 2=NZ/NE, 3=G/GT, 4=GE, 5=L/LT, 6=LE`), `MathFC` (`1=INV, 2=LOG, 3=EXP, 4=SQRT, 5=RSQ, 6=SIN, 7=COS, 9=FDIV, 10=POW`), `SyncFC` (`0=NOP, 1=ALLRD, 2=ALLWR, 15=BAR`), or `SFID` for `send` (`0=NULL, 2=SAMPLER, 3=GATEWAY, 6=URB, 8=DP_DC0, 10=DP_DC1, 12=RTW, 13=SLM, 14=UGM, 15=TGM`)
  - `[39:36]`: `DstType` (`0=UD, 1=D, 2=UW, 3=W, 4=UB, 5=B, 8=F, 9=HF, 10=DF`)
  - `[47:40]`: `DstRegNum` (GRF `0..255` or ARF index)
  - `[51:48]`: `DstRegFile` + `DstSubReg` / `DstHorzStride` / `Saturate`
  - `[63:52]`: `Src0` regfile, type, modifiers (`abs`, `neg`), and regioning
- **DWORD 2 (`[95:64]`)**:
  - `[71:64]`: `Src0RegNum`
  - `[79:72]`: `Src1RegNum` (or `Src0` subreg / `send` payload reg)
  - `[87:80]`: `Src2RegNum` (3-src `mad` / `send` second payload reg)
  - `[95:88]`: `Src1`/`Src2` types, regfiles, modifiers (`abs`/`neg`), and `send` `ExDesc` flags (including `EOT` bit)
- **DWORD 3 (`[127:96]`)**:
  - 32-bit Immediate literal (`Imm32` for `mov`/`add`/`mul`/`and`/`cmp`/`jmpi`/`if`/`else`/`endif`/`while`), OR
  - 32-bit `send` Message Descriptor (`msg_len`, `rsp_len`, `header_present`, `binding_table_index` / LSC opcode & data size).

## 3. Software Scoreboard (SWSB) Dependency Model

Gen12 removed the legacy hardware register scoreboard in favor of explicit compiler-encoded **SWSB** annotations on every instruction:
1. **In-order ALU pipelines** (Float, Int, Long, All): encoded as register distance `@1..@7` (wait for the `N`-th preceding in-order instruction in the specified pipeline to commit its write).
2. **Out-of-order `send` / `math` operations**: assigned a **Scoreboard ID (SBID)** token (`$0..$15` on Gen12/Xe-HPG, `$0..$31` on Xe2):
   - Producer `send` carries `SetSbid($k)`.
   - Consumer (or explicit `sync.allrd {$k}` / `sync.allwr {$k}`) carries `WaitDst($k)` (read-after-write wait) or `WaitSrc($k)` (write-after-read wait before overwriting payload GRFs).
3. **Workgroup Barriers**: emitted via `send.gateway (barrier)` followed by `sync.bar` (`SyncFC = 15`).

## 4. `send` Shared Function Messages and Thread Termination (`EOT`)

Every Intel EU/XVE thread **must** terminate with a `send` instruction carrying the **`EOT` (End of Thread)** flag:
- **Vertex Shader (`VS`)**: writes clip-space `vertex_pos` + varyings to the URB (`SFID = URB`) with `EOT` on the final URB write.
- **Fragment / Pixel Shader (`PS`)**: writes color output to the Render Target (`SFID = RTW`, binding table slot 0) with `EOT`.
- **Compute Shader (`CS`)**: reads/writes global storage buffers via `SFID = UGM` (LSC untyped global memory on Xe-HPG/Xe-LPG/Xe2; `DP_DC1` on Gen12) and workgroup shared memory via `SFID = SLM`, then terminates via `SFID = GATEWAY` (`EOT`).
- **Math functions**: `math.sin` and `math.cos` accept **radians** natively; `math.inv` (`1/x`), `math.rsq` (`1/sqrt(x)`), `math.sqrt`, `math.exp` (`2^x`), and `math.log` (`log2(x)`) execute on the extended math unit with SWSB synchronization.

## Open Unknowns & Active RE Frontier

- [PROVISIONAL] Hardware-exact Gen12/Xe-HPG/Xe2 compacted 64-bit instruction encodings (`CmptCtrl = 1`) are intentionally omitted; MakepadOS emits canonical uncompressed 128-bit instructions, which are universally accepted on all Gen12/Xe/Xe2 silicon.
- [UNKNOWN] Exact EU thread dispatch GRF payload packing for `3DSTATE_PS` perspective barycentrics (`r2..r5`) and `COMPUTE_WALKER` inline local IDs requires live-silicon pixel readout verification (`HARDWARE VERIFY`).

## Revision Log

- 2026-12-06 · r1 · Initial Intel Gen12 / Xe-HPG / Xe2 128-bit EU/XVE ISA and SWSB specification.
