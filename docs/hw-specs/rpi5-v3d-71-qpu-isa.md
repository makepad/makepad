# Raspberry Pi 5 (`BCM2712`) VideoCore VII (`V3D 7.1`) QPU Shader ISA & Execution ABI Specification

- **Target Silicon / GPU:** Broadcom `BCM2712` (Raspberry Pi 5), VideoCore VII `V3D 7.1` (`ver = 71`; 3 slices × 4 QPUs/slice = 12 QPUs, 16-wide SIMD, 64-bit dual-issue QPU ISA, unified 64-entry register file `rf0..rf63`, up to 8 MRT render targets). Companion SoC card: [rpi5-bcm2712-soc.md](rpi5-bcm2712-soc.md).
- **Policy:** Clean-room Stage-A factual hardware specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). Contains strictly unprotectable hardware interface facts — zero third-party source code, zero copyleft/proprietary comment blocks, zero third-party file:line citations, and zero vendor firmware binaries.
- **Target Consumer (Stage B):** Clean-room `MIT OR Apache-2.0` Rust shader backend (`os/platforms/rpi5/v3d_isa/`) compiling `makepad-shader` IR into V3D 7.1 QPU machine code for Coordinate Shaders (CS), Vertex Shaders (VS), and Fragment Shaders (FS).
- **Permitted Sources:** Official Raspberry Pi 5 / BCM2712 platform documentation (`[VENDOR-DOC]`), IEEE-754 / Khronos OpenGL ES 3.1 & Vulkan 1.3 architectural contracts (`[STANDARD]`), publicly documented V3D 7.1 hardware interface facts (`[COMMUNITY-RE]`), and bit-exact unprotectable V3D 7.1 ISA encoding tables & round-trip verified golden instruction vectors extracted under explicit user approval from public MIT-licensed Broadcom V3D QPU hardware tables (`[MIT-REF-VERIFIED]`). Runtime pipeline timing and silicon-level ABI details still needing live BCM2712 probe confirmation remain explicitly tagged `[PROVISIONAL]` (see Section 6).

### Provenance Tag Legend

| Tag | Meaning |
| --- | --- |
| `[VENDOR-DOC]` | Confirmed in official Raspberry Pi / Broadcom public hardware documentation. |
| `[STANDARD]` | Defined by an open industry standard (IEEE-754 binary32/binary16, OpenGL ES 3.1, Vulkan 1.3). |
| `[MIT-REF-VERIFIED]` | Bit-exact V3D 7.1 (`ver = 71`) hardware instruction bitfield, opcode, signal, magic write address, condition encoding, or 64-bit machine word verified by lossless pack/unpack round-trip against public MIT-licensed V3D 7.1 QPU tables. |
| `[COMMUNITY-RE]` | Publicly documented unprotectable V3D 7.1 hardware interoperability fact (architecture topology, register file structure, ABI semantics, silicon hazard rules). |
| `[PROVISIONAL]` | Expected V3D 7.1 runtime protocol sequence or cycle timing requiring confirmation on live BCM2712 silicon during Stage-B bring-up. |

---

## 0. Critical V3D 7.1 (`ver = 71`) vs V3D 4.2 (`ver = 42`) & VC4 Breaking Differences `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]`

> **Warning to Stage-B Implementers:** Do **NOT** reuse VideoCore IV (`VC4`, Pi 1–3) or VideoCore VI (`V3D 4.2`, Pi 4) instruction encodings, register classes, or entry payload indices for V3D 7.1 (`ver = 71`, Pi 5). V3D 7.1 introduces breaking QPU ISA and ABI changes listed below.

| Architectural Dimension | Legacy VC4 (`ver = 21`) | V3D 4.2 (`ver = 42`, Pi 4) | **V3D 7.1 (`ver = 71`, Pi 5)** | Provenance |
| --- | --- | --- | --- | --- |
| QPU Count & Slices | 12 QPUs (3 slices × 4) | 8 QPUs (2 slices × 4) | **12 QPUs (3 slices × 4)** | `[VENDOR-DOC]` `[COMMUNITY-RE]` |
| Accumulators (`r0..r5`) | Yes (`r0..r5`, `r4` SFU/TMU, `r5` rep) | Yes (`r0..r5`, `r5rep`) | **Removed (`has_accumulators = false`)** | `[MIT-REF-VERIFIED]` |
| Register File | Split Regfile A (32) + B (32) | Unified `rf0..rf63` + accumulators | **Unified `rf0..rf63` only (no accumulators)** | `[MIT-REF-VERIFIED]` |
| ALU Source Operand Fields (`[23:0]`) | `raddr_a`, `raddr_b` + 4×3-bit muxes | `mul_b[23:21]`, `mul_a[20:18]`, `add_b[17:15]`, `add_a[14:12]`, `raddr_a[11:6]`, `raddr_b[5:0]` | **`raddr_c[23:18]` (Mul A), `raddr_d[17:12]` (Mul B), `raddr_a[11:6]` (Add A), `raddr_b[5:0]` (Add B)** | `[MIT-REF-VERIFIED]` |
| Small Immediate Signals | `sig = 13` (replaces `raddr_b`) | `sig = 15` (`small_imm_b`), `14` (`smimm_b+ldvary`), `31` (`smimm_b+ldtmu`) | **4 standalone signals: `14 = small_imm_a`, `15 = small_imm_b`, `30 = small_imm_c`, `31 = small_imm_d`** | `[MIT-REF-VERIFIED]` |
| Small Immediate Float Order | `32..39 = 2^0..2^7`, `40..47 = 2^-8..2^-1` | `32..39 = 2^-8..2^-1`, `40..47 = 2^0..2^7` (48 entries; `48..63` invalid) | **Same as V4.2: `32..39 = 2^-8..2^-1`, `40..47 = 2^0..2^7` (`1.0f` is index `40`!); `48..63` invalid** | `[MIT-REF-VERIFIED]` |
| 32-bit `LDI` Instruction | Yes (`sig = 14`) | **Removed** (use `ldunif*` / `smimm`) | **Removed** (use `ldunif*` / `smimm` / synth) | `[MIT-REF-VERIFIED]` |
| Signal Destination Encoding | Implicit (`r4`/`r5`) | `sig_magic[52]` + `sig_addr[51:46]` replacing `cond[52:46]` | **Same: `sig_magic[52]` + `sig_addr[51:46]` replace `cond[52:46]` for `ldunifrf`, `ldunifarf`, `ldvary`, `ldtmu`, `ldtlb`, `ldtlbu`** | `[MIT-REF-VERIFIED]` |
| Implicit Signal Write Target | `r4` / `r5` | `r5` (`ldvary`, `ldunif`, `ldunifa`) | **`rf0` (`ldvary`, `ldunif`, `ldunifa`)** | `[MIT-REF-VERIFIED]` |
| Fragment Entry `payload_w` | `r0`/varying setup | `rf0` | **`rf3`** | `[COMMUNITY-RE]` |
| Compute Shader Entry Payloads | N/A | `rf0` / `rf2` | **`rf3` / `rf2`** | `[COMMUNITY-RE]` |
| Thread-End (`thrend`) Register Ban | General RF restrictions | Legacy RF/magic restrictions | **Explicit ban on `rf2` and `rf3` inside `thrend` delay slots** | `[COMMUNITY-RE]` |
| `rot` / `rotq` / `shuffle` | `sig = 13` / `r5` rotate | `sig = 23` (`rot`) | **Add ALU ops `252` (`rotq`), `253` (`rot`), `254` (`shuffle`); `sig = 23` reserved** | `[MIT-REF-VERIFIED]` |
| `mul nop` Encoding | `op_mul = 0` | `op_mul = 15, mux_b = 4, mux_a = 0` | **`op_mul = 14, raddr_d = 63`** | `[MIT-REF-VERIFIED]` |
| SFU (`recip`, `rsqrt`, `exp`, `log`, `sin`, `rsqrt2`) | Magic `waddr` writing `r4` | Add ops `186`/`188` or legacy magic `waddr` `19..24` | **Exclusively Add ALU `op_add = 188, raddr_b = 32..37`; magic `waddr` `19..24` reserved** | `[MIT-REF-VERIFIED]` |
| VPM Reads & Stores | `raddr = 48` / `waddr = 48` | Add ops `188`/`189` (load), `248` (store) + magic `vpm`/`vpmu` | **Add ops `188`/`189` (load), `190` (store `stvpmv/d/p`) + magic `vpm` (`14`) / `vpmu` (`15`)** | `[MIT-REF-VERIFIED]` |
| Magic Write `waddr` Aliases | `32..63` | `r0..r4`, `r5 = 5`, `r5rep = 55` | **`r0..r4` (`0..4`) reserved; `5 = quad`; `55 = rep`** | `[MIT-REF-VERIFIED]` |
| New V3D 7.1 ALU Ops | — | — | Add: `vfadd`, `vfsub`, `vfcmp`, `vfmov/abs/neg/nab`, `fmov`/`mov` (with `.sat`/`.nsat`/`.max0`), `vpack`/`v8pack`/`v10pack`/`v11fpack`, `ballot`/`bcastf`/`alleq`/`allfeq`, `setnnmode_*`. Mul: `v8dot`, `ftounorm16`/`ftosnorm16`, `vftounorm8`/`vftosnorm8`, `funpack*`, `vftounorm10*`. | `[MIT-REF-VERIFIED]` |
| Simultaneous Color Render Targets | 1 | 4 | **Up to 8 MRTs** | `[VENDOR-DOC]` `[COMMUNITY-RE]` |

---

## 1. V3D 7.1 QPU Execution Model & Microarchitecture

### 1.1 Slice, QPU & SIMD Execution Geometry `[VENDOR-DOC]` `[COMMUNITY-RE]`

- **GPU Topology:** BCM2712 integrates **3 slices**, each containing **4 QPUs** (**12 QPUs total**), paired with per-slice Texture Memory Units (TMUs), Special Function Unit (SFU) pipelines, and shared Tile Buffer (TLB) / Vertex Pipe Memory (VPM) infrastructure.
- **16-Wide SIMD ("Quad of Quads"):** Every QPU thread operates on a **16-element vector** of 32-bit lanes (`lane 0..15`):
  - **Fragment Shaders:** One 16-lane thread executes a **4×4 pixel block**, organized as four **2×2 pixel quads** (`quad 0..3`). Each 2×2 quad executes together on one clock cycle, so one 16-wide instruction retires across **4 consecutive clock cycles** on 4 physical 32-bit ALUs (`[VENDOR-DOC]` `[COMMUNITY-RE]`).
  - **Coordinate, Vertex & Compute Shaders:** One 16-lane thread executes up to **16 vertices or work-items** in parallel, masked by active-lane hardware flags when the draw/dispatch count is not a multiple of 16.
- **Dual-Issue Instruction Bundle:** Every 64-bit little-endian instruction word issues up to three concurrent operations on the same 16-lane wave:
  1. **Add ALU (`op_add[31:24]`):** 32-bit float/int/packed-f16 arithmetic, comparisons, bit ops, conversions, derivatives, SFU transcendentals, subgroup/rotate ops, VPM loads/stores, sync/query ops.
  2. **Mul ALU (`op_mul[63:58]`):** 32-bit float/packed-f16 multiply, 24-bit integer multiply, 4×8-bit dot product (`v8dot`), UNORM/SNORM pack/unpack conversions, auxiliary add/sub/mov/fmov.
  3. **Signal (`sig[57:53]`):** Thread switch (`thrsw`), uniform/varying/TMU/TLB load, TMU config write (`wrtmuc`), or small-immediate substitution (`small_imm_a/b/c/d`).

### 1.2 Unified Register File (`rf0..rf63`) & Multithreading Modes `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]`

- **Unified Register File:** V3D 7.1 removes all legacy accumulator registers (`r0..r5`). All shader temporaries, inputs, and intermediate values reside in a unified physical register file of 32-bit × 16-lane vector registers addressed as `rf0` through `rf63`.
- **Thread Count vs. Register Budget:** Each QPU partitions its physical register storage across active hardware threads to hide TMU, VPM, and memory latency:

| Thread Mode | Threads per QPU | Registers per Thread | Addressable Range | Shader State Setting | Compiler Selection Priority |
| --- | ---: | ---: | --- | --- | --- |
| **4-Thread Mode** | 4 | **32** | `rf0..rf31` | High occupancy (default target) | **1st choice** (best TMU/memory latency hiding) |
| **2-Thread Mode** | 2 | **64** | `rf0..rf63` | Reduced occupancy (`two_threads` / half threads) | **2nd choice** (fallback when 32 regs would spill) |

- **Spilling:** If a shader exceeds 64 live vector registers even in 2-thread mode, the compiler spills registers to per-thread scratch memory via general TMU writes (`tmud`/`tmua`) and reads (`tmua` + `thrsw` + `ldtmu`).
- **Special Architectural Role of `rf0` (`[MIT-REF-VERIFIED]` `[COMMUNITY-RE]`):**
  - On V3D 7.1, **exactly three signals perform an implicit write to `rf0`**:
    1. `ldunif` (`sig = 2, 3, 6, 7, 10, 11`): pops the next 32-bit uniform word into `rf0` (broadcast across all 16 lanes).
    2. `ldunifa` (`sig = 24`): pops the next 32-bit `unifa`-addressed word into `rf0`.
    3. `ldvary` (`sig = 8, 9, 10, 11, 20, 21`): delivers interpolated `A*x + B*y` to its explicit `sig_addr` register AND implicitly writes the replicated constant `C` term into `rf0`.
  - **Mandatory Register-Allocator Invariants for `rf0` (`[COMMUNITY-RE]`):**
    1. Allocate `rf0` **only as a last resort** (prefer starting general allocation at `rf4+`).
    2. **NEVER** assign a live temporary to `rf0` across any `ldunif`, `ldunifa`, or `ldvary` instruction.
    3. **NEVER** allocate the TMU spill base address or uninitialized undefined values to `rf0`.

### 1.3 Pipeline Latency, RAW/WAR Hazards & V3D 7.1 Scheduling Rules `[COMMUNITY-RE]` `[PROVISIONAL]`

| Hazard / Pipeline Interaction | Required Distance / Rule | Provenance |
| --- | --- | --- |
| Standard Add/Mul ALU write `rfN` → ALU read `rfN` | Directly forwardable in next instruction on V3D 7.1 for standard ALU ops, **subject to V3D 7.1 "reads/writes too soon" and bank read-stall checks** below. | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| V3D 7.1 "reads/writes too soon" hazard | Multi-cycle producers (signal loads, SFU results, packed/special writes) MUST NOT be read or overwritten before writeback completes; confirm exact per-unit latency on live BCM2712. | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| V3D 7.1 register read-stall check | Reading conflicting register banks/slots in the same cycle or right after specific writes stalls or faults the read stage; scheduler must avoid prohibited read-port combinations. | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `unifa` write (`magic 9`) → `ldunifa` / `ldunifarf` | **Minimum 3 intervening instructions** required between writing an address to `unifa` and executing `ldunifa`/`ldunifarf`. `unifa` sequences MUST NOT cross control-flow boundaries, `thrsw`, or `thrend`. | `[COMMUNITY-RE]` |
| `ldvary` pipelining (`rf0` `C` term) | Multiple `ldvary` instructions may be pipelined to hide varying latency, provided `rf0` (`C`) from `ldvary[k]` is consumed by `fadd` before `ldvary[k+1]` overwrites `rf0`, and no `ldunif`/branch conflicts with the in-flight `ldvary`. | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `wrtmuc` → subsequent TMU op | `wrtmuc` carries an explicit TMU-configuration dependency; scheduler must serialize `wrtmuc` before the TMU lookup that consumes the new configuration and preserve ordering across prior TMU lookups. | `[COMMUNITY-RE]` |
| SFU (`recip`, `rsqrt`, `sin`, `exp`, `log`, `rsqrt2`, `ballot`, `bcastf`, `alleq`, `allfeq`, `rotq`, `rot`, `shuffle`) | Multi-cycle SFU execution latency (historically 2–3 instruction slots before reading the destination `rfN` written by the SFU Add ALU op); confirm exact V3D 7.1 SFU latency on live silicon. | `[MIT-REF-VERIFIED]` (op set) / `[PROVISIONAL]` (cycles) |
| `tmua` / `tmus` lookup → `ldtmu` | Must insert at least one `thrsw` (plus its delay slots) between submitting a TMU read/sample request and consuming its result via `ldtmu`, respecting per-thread TMU FIFO depth limits (halved in 4-thread mode vs 2-thread mode). | `[COMMUNITY-RE]` |
| `vpm` write → consumer / end of shader | Must issue `vpmwt` (`op_add = 187, raddr_b = 16`) before depending on VPM write completion; V3D 7.1 updates legacy V4.2 placement rules near thread end. | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `TLB Z` write → following instructions | V3D 7.1 enforces post-TLB-Z-write ordering/instruction restrictions before subsequent TLB operations or thread end. | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `TSY` / barrier ops (`sync`/`syncu`/`syncb`, magic `16..18`) inside `thrsw` delay slots | **Prohibited.** Thread synchronization / barrier writes MUST NOT be placed inside `thrsw` delay slots. | `[COMMUNITY-RE]` `[MIT-REF-VERIFIED]` |

### 1.4 Thread Switch (`thrsw`), Thread End (`thrend` / `last_thrsw`) & Branch Delay Slots `[COMMUNITY-RE]` `[PROVISIONAL]`

1. **Normal Thread Switch (`thrsw`):**
   - Setting a `sig` encoding with `thrsw` (`sig = 1, 3, 5, 7, 9, 11, 13, 19, 21, 27`) yields execution to another ready hardware thread after its delay slots execute (**2 delay slots** after `thrsw`, i.e., a 3-instruction window including `thrsw`; confirm exact 2 vs 3 delay-slot count on live V3D 7.1 `[PROVISIONAL]`).
   - Prohibited inside `thrsw` delay slots: another `thrsw` (except consecutive `thrsw` if used for `thrend`), branches (subject to strict validation), `TSY` (`sync*`) writes, `unifa` sequences, and restricted `multop` / signal combinations (`[COMMUNITY-RE]`).
2. **Thread Termination (`thrend` / `last_thrsw`):**
   - A V3D QPU shader has no separate `HALT` opcode; program termination is signaled by the **final `thrsw` sequence (`last_thrsw` / `thrend`)** followed by its delay-slot tail (`[COMMUNITY-RE]`).
   - **Exact Termination Tail (`[PROVISIONAL]`):** Verify on live BCM2712 silicon whether V3D 7.1 requires two consecutive `thrsw` instructions + 2 delay slots or a single `last_thrsw` + 2/3 delay slots. Never terminate an instruction buffer immediately on `thrsw`.
   - **MANDATORY V3D 7.1 Register Restriction in `thrend` Delay Slots (`[COMMUNITY-RE]`):**
     - **Physical registers `rf2` and `rf3` MUST NOT be read or written inside the `thrend` delay slots on V3D 7.1.**
     - New TMU/VPM/unifa reads, `sync*` barriers, branches, and non-retiring magic writes are also prohibited in `thrend` delay slots.
3. **Branch Delay Slots (`[COMMUNITY-RE]`):**
   - Every QPU branch instruction executes **3 delay slots** immediately following the branch word unconditionally before the PC transfer takes effect.
   - Nested branches, `thrsw`, `thrend`, and restricted `multop` / signal combinations are prohibited inside branch delay slots.

---

## 2. 64-Bit Instruction Word Bitfield Layout (V3D 7.1) `[MIT-REF-VERIFIED]`

Every V3D 7.1 QPU instruction is a **fixed-width 64-bit little-endian word** (`u64`, 8-byte aligned in GPU virtual memory).

### 2.1 Format Discrimination: ALU vs. Branch `[MIT-REF-VERIFIED]`

| Condition on `inst[63:0]` | Decoded Instruction Type |
| --- | --- |
| `inst[63:58] != 0b000000` (`op_mul != 0`) | **Dual-Issue ALU Instruction** (Section 2.2) |
| `inst[63:58] == 0b000000` **AND** `(inst[57:53] & 0b11000) == 0b10000` (i.e., `inst[63:56] == 0b000000_10`; canonical pack sets `sig[57:53] = 16 = 0b10000`) | **Branch Instruction** (Section 2.3) |
| `inst[63:58] == 0b000000` **AND** `(inst[57:53] & 0b11000) != 0b10000` | **Invalid / Reserved** |

### 2.2 Dual-Issue ALU Instruction Word (`[63:0]`) `[MIT-REF-VERIFIED]`

```text
 63    58 57  53 52    46 45 44 43    38 37    32 31      24 23    18 17    12 11     6 5      0
+--------+------+--------+--+--+--------+--------+----------+--------+--------+--------+--------+
| op_mul |  sig |  cond* |mm|ma|waddr_m |waddr_a |  op_add  |raddr_c |raddr_d |raddr_a |raddr_b |
+--------+------+--------+--+--+--------+--------+----------+--------+--------+--------+--------+
    6b      5b      7b    1b 1b    6b       6b        8b        6b       6b       6b       6b
                 *When sig writes an explicit destination address:
                  bit [52] = sig_magic (1b), bits [51:46] = sig_addr (6b).
```

| Bits | Shift | Mask | Width | Field | V3D 7.1 Semantics |
| --- | ---: | --- | ---: | --- | --- |
| `[63:58]` | `58` | `0xfc00_0000_0000_0000` | 6 | `op_mul` | Multiply ALU opcode (non-zero; `14` with `raddr_d = 63` is `mul nop`). |
| `[57:53]` | `53` | `0x03e0_0000_0000_0000` | 5 | `sig` | 5-bit V3D 7.1 signal code (`0..31`, Section 3.3). |
| `[52:46]` | `46` | `0x001f_c000_0000_0000` | 7 | `cond` / `sig_dst` | **Dual-purpose field:** (a) When `sig` is an address-writing signal (`ldunifrf`, `ldunifarf`, `ldvary`, `ldtmu`, `ldtlb`, `ldtlbu`), bit `[52]` is `sig_magic` (`1` = magic `waddr`, `0` = physical `rf`) and bits `[51:46]` are `sig_addr` (`0..63`), and all ALU condition/flag fields MUST be `NONE`. (b) Otherwise, encodes the 7-bit ALU condition & flag push/update state (Section 3.5). |
| `[45]` | `45` | `0x0000_2000_0000_0000` | 1 | `mm` | Mul ALU magic write enable (`0` = `rf[waddr_m]`, `1` = `magic[waddr_m]`). |
| `[44]` | `44` | `0x0000_1000_0000_0000` | 1 | `ma` | Add ALU magic write enable (`0` = `rf[waddr_a]`, `1` = `magic[waddr_a]`). **Exception:** For `ldvpmv`/`ldvpmd`/`ldvpmg` (`op_add = 188, 189`), `ma = 1` selects the `_out` variant instead of magic write (destination is still `rf[waddr_a]`). For `stvpmv`/`stvpmd`/`stvpmp` (`op_add = 190`), `ma` is always `0`. |
| `[43:38]` | `38` | `0x0000_0fc0_0000_0000` | 6 | `waddr_m` | Mul ALU 6-bit write address (`rf0..rf63` if `mm = 0`; magic `waddr` if `mm = 1`, `6` = `nop`). |
| `[37:32]` | `32` | `0x0000_003f_0000_0000` | 6 | `waddr_a` | Add ALU 6-bit write address (`rf0..rf63` if `ma = 0`; magic `waddr` if `ma = 1`, `6` = `nop`). **Exception:** For `op_add = 190`, selects VPM store variant (`0` = `stvpmv`, `1` = `stvpmd`, `2` = `stvpmp`). |
| `[31:24]` | `24` | `0x0000_0000_ff00_0000` | 8 | `op_add` | Add ALU 8-bit opcode (Section 3.1). |
| `[23:18]` | `18` | `0x0000_0000_00fc_0000` | 6 | `raddr_c` | **Mul ALU source A** (`rf0..rf63`, or 6-bit small immediate index when `sig = 30` `small_imm_c`). |
| `[17:12]` | `12` | `0x0000_0000_0003_f000` | 6 | `raddr_d` | **Mul ALU source B** (`rf0..rf63`, or Mul unary/zero-arg sub-opcode selector, or small immediate index when `sig = 31` `small_imm_d`). |
| `[11:6]` | `6` | `0x0000_0000_0000_0fc0` | 6 | `raddr_a` | **Add ALU source A** (`rf0..rf63`, or small immediate index when `sig = 14` `small_imm_a`). |
| `[5:0]` | `0` | `0x0000_0000_0000_003f` | 6 | `raddr_b` | **Add ALU source B** (`rf0..rf63`, or Add unary/zero-arg sub-opcode selector, or small immediate index when `sig = 15` `small_imm_b`). |

- **Critical Consequence of `cond[52:46]` Signal Sharing (`[MIT-REF-VERIFIED]`):** Because `(sig_magic, sig_addr)` occupies `cond[52:46]` rather than `waddr_a`/`waddr_m`, an address-writing signal (`ldunifrf`, `ldunifarf`, `ldvary`, `ldtmu`, `ldtlb`, `ldtlbu`) CAN legally execute in parallel with **both** an Add ALU write and a Mul ALU write in the same 64-bit instruction — it only precludes using ALU condition/flag bits on that instruction!

### 2.3 Branch Instruction Word (`[63:0]`) `[MIT-REF-VERIFIED]`

```text
 63    58 57 56 55              35 34  32 31      24 23 22 21 20 18 17 15 14 13 12 11     6 5    0
+--------+--+--+------------------+------+----------+--+-----+-----+-----+--+-----+--------+------+
| 000000 | 1| 0|     addr_low     | cond |addr_high |0 |msfig| 000 | bdu |ub| bdi |raddr_a |000000|
+--------+--+--+------------------+------+----------+--+-----+-----+-----+--+-----+--------+------+
    6b    1b 1b        21b           3b       8b     1b  2b    3b    3b   1b  2b      6b      6b
```

| Bits | Shift | Mask | Width | Field | V3D 7.1 Semantics |
| --- | ---: | --- | ---: | --- | --- |
| `[63:58]` | `58` | `0xfc00_0000_0000_0000` | 6 | `type` (`op_mul`) | Strictly `0b000000`. |
| `[57:56]` | `56` | `0x0300_0000_0000_0000` | 2 | `branch_tag` | Must be `0b10` (`(sig[57:53] & 24) == 16`); canonical pack sets `sig = 16` (`bit 57 = 1, bit 56 = 0`; note bits `[55:53]` overlap the top 3 bits of `addr_low[55:35]`!). |
| `[55:35]` | `35` | `0x00ff_fff8_0000_0000` | 21 | `addr_low` | Bits `[23:3]` of the 32-bit 8-byte-aligned branch byte offset (`(offset & 0x00ff_ffff) >> 3`). Valid when `bdi` is `ABS` (`0`) or `REL` (`1`). |
| `[34:32]` | `32` | `0x0000_0007_0000_0000` | 3 | `cond` | 3-bit branch condition (table below). |
| `[31:24]` | `24` | `0x0000_0000_ff00_0000` | 8 | `addr_high` | Bits `[31:24]` of the 32-bit branch byte offset (`offset >> 24`). Reconstructed 32-bit offset: `(addr_high << 24) \| (addr_low << 3)`. |
| `[23]` | `23` | `0x0000_0000_0080_0000` | 1 | `rsvd0` | `0`. |
| `[22:21]` | `21` | `0x0000_0000_0060_0000` | 2 | `msfign` | Multisample flag ignore mode (`0 = none`, `1 = p`, `2 = q`, `3` invalid). |
| `[20:18]` | `18` | `0x0000_0000_001c_0000` | 3 | `rsvd1` | `0`. |
| `[17:15]` | `15` | `0x0000_0000_0003_8000` | 3 | `bdu` | Uniform stream target mode when `ub = 1` (`0 = abs`, `1 = rel`, `2 = link_reg`, `3 = regfile`). Must be `0` when `ub = 0`. |
| `[14]` | `14` | `0x0000_0000_0000_4000` | 1 | `ub` | Uniform branch enable (`1` = update uniform pointer per `bdu`; `0` = leave uniform stream unchanged). |
| `[13:12]` | `12` | `0x0000_0000_0000_3000` | 2 | `bdi` | Instruction pointer target mode (`0 = abs`, `1 = rel`, `2 = link_reg`, `3 = regfile`). |
| `[11:6]` | `6` | `0x0000_0000_0000_0fc0` | 6 | `raddr_a` | Register file index (`rf0..rf63`) supplying target address when `bdi == 3` (`regfile`) or (`ub == 1 && bdu == 3`). |
| `[5:0]` | `0` | `0x0000_0000_0000_003f` | 6 | `rsvd2` | `0`. |

#### Branch Enums (`cond`, `msfign`, `bdi` / `bdu`) `[MIT-REF-VERIFIED]`

| `cond[34:32]` | Mnemonic | Meaning | `msfign[22:21]` | Meaning | `bdi` / `bdu` | Meaning |
| ---: | --- | --- | ---: | --- | ---: | --- |
| `0` (`000`) | *(always)* | Unconditional branch | `0` (`00`) | `none` (use all lanes) | `0` (`00`) | `abs` (absolute byte address) |
| `1` (`001`) | *(invalid)* | Reserved / invalid | `1` (`01`) | `p` (ignore zero-MSF pixels) | `1` (`01`) | `rel` (PC-relative byte offset from `branch_pc + 32` `[PROVISIONAL]`) |
| `2` (`010`) | `.a0` | Lane 0 Flag A set | `2` (`10`) | `q` (ignore zero-MSF 2×2 quads) | `2` (`10`) | `lr` (link register) |
| `3` (`011`) | `.na0` | Lane 0 Flag A clear | `3` (`11`) | *(invalid)* | `3` (`11`) | `regfile` (indirect via `raddr_a`) |
| `4` (`100`) | `.alla` | All active lanes Flag A set | | | | |
| `5` (`101`) | `.anyna` | Any active lane Flag A clear | | | | |
| `6` (`110`) | `.anya` | Any active lane Flag A set | | | | |
| `7` (`111`) | `.allna` | All active lanes Flag A clear | | | | |

### 2.4 Constant Loading & Complete 48-Entry Small Immediate Table `[MIT-REF-VERIFIED]`

- **No 32-bit `LDI` Instruction:** Arbitrary 32-bit constants are loaded from the uniform stream (`ldunifrf` / `ldunif`) or synthesized.
- **Four Small-Immediate Signals:** On V3D 7.1, `sig = 14` (`small_imm_a`), `sig = 15` (`small_imm_b`), `sig = 30` (`small_imm_c`), or `sig = 31` (`small_imm_d`) causes the corresponding 6-bit read field (`raddr_a`, `raddr_b`, `raddr_c`, or `raddr_d`) to index the 48-entry hardware constant table below (broadcast across all 16 lanes). At most one `small_imm_*` signal can be active per instruction word.
- **Exact Table Size = 48 Entries (`0..47`); indices `48..63` are INVALID!**

| Index | 32-Bit Value (Hex) | Meaning | Index | 32-Bit Value (Hex) | Meaning | Index | 32-Bit Value (Hex) | Meaning |
| ---: | --- | --- | ---: | --- | --- | ---: | --- | --- |
| `0` | `0x0000_0000` | `0` / `+0.0f` | `16` | `0xffff_fff0` | `-16` | `32` | `0x3b80_0000` | `2^-8` (`1/256`) |
| `1` | `0x0000_0001` | `1` | `17` | `0xffff_fff1` | `-15` | `33` | `0x3c00_0000` | `2^-7` (`1/128`) |
| `2` | `0x0000_0002` | `2` | `18` | `0xffff_fff2` | `-14` | `34` | `0x3c80_0000` | `2^-6` (`1/64`) |
| `3` | `0x0000_0003` | `3` | `19` | `0xffff_fff3` | `-13` | `35` | `0x3d00_0000` | `2^-5` (`1/32`) |
| `4` | `0x0000_0004` | `4` | `20` | `0xffff_fff4` | `-12` | `36` | `0x3d80_0000` | `2^-4` (`1/16`) |
| `5` | `0x0000_0005` | `5` | `21` | `0xffff_fff5` | `-11` | `37` | `0x3e00_0000` | `2^-3` (`1/8`) |
| `6` | `0x0000_0006` | `6` | `22` | `0xffff_fff6` | `-10` | `38` | `0x3e80_0000` | `2^-2` (`1/4`) |
| `7` | `0x0000_0007` | `7` | `23` | `0xffff_fff7` | `-9` | `39` | `0x3f00_0000` | `2^-1` (`0.5`) |
| `8` | `0x0000_0008` | `8` | `24` | `0xffff_fff8` | `-8` | **`40`** | **`0x3f80_0000`** | **`2^0` (`1.0`)** |
| `9` | `0x0000_0009` | `9` | `25` | `0xffff_fff9` | `-7` | `41` | `0x4000_0000` | `2^1` (`2.0`) |
| `10` | `0x0000_000a` | `10` | `26` | `0xffff_fffa` | `-6` | `42` | `0x4080_0000` | `2^2` (`4.0`) |
| `11` | `0x0000_000b` | `11` | `27` | `0xffff_fffb` | `-5` | `43` | `0x4100_0000` | `2^3` (`8.0`) |
| `12` | `0x0000_000c` | `12` | `28` | `0xffff_fffc` | `-4` | `44` | `0x4180_0000` | `2^4` (`16.0`) |
| `13` | `0x0000_000d` | `13` | `29` | `0xffff_fffd` | `-3` | `45` | `0x4200_0000` | `2^5` (`32.0`) |
| `14` | `0x0000_000e` | `14` | `30` | `0xffff_fffe` | `-2` | `46` | `0x4280_0000` | `2^6` (`64.0`) |
| `15` | `0x0000_000f` | `15` | `31` | `0xffff_ffff` | `-1` | `47` | `0x4300_0000` | `2^7` (`128.0`) |

> **VC4 Trap Warning:** Unlike legacy VC4 (where `32 = 1.0f` and `40 = 1/256`), on V3D 7.1 **`32..39` are `2^-8..2^-1` and `40..47` are `2^0..2^7`** (`1.0f` is index **`40`**, `0.5f` is index **`39`**). Indices `48..63` are invalid.

---

## 3. Complete Bit-Exact V3D 7.1 Opcode, Signal, Magic Register & Condition Tables `[MIT-REF-VERIFIED]`

### 3.0 Input Unpack & Output Pack Modifier Codes (Shared by Add & Mul ALUs) `[MIT-REF-VERIFIED]`

#### A. Float32 Input Unpack Codes (`f32_unpack`)

| Code | Mnemonic | Width Allowed | Semantics |
| ---: | --- | --- | --- |
| `0` | `.abs` | 2-bit (`0..3`) & 3-bit (`0..6`) | `abs(f32)` (forbidden on `vfpack`, `fround`, `ftrunc`, `ffloor`, `fceil`, `ftoin`, `ftoiz`, `ftouz`, `ftoc`, `fdx`, `fdy`) |
| **`1`** | *(none)* | 2-bit & 3-bit | **Identity (`f32` unchanged — note identity is `1`, NOT `0`!)** |
| `2` | `.l` | 2-bit & 3-bit | Unpack low 16 bits (`[15:0]`) from `f16` → `f32` |
| `3` | `.h` | 2-bit & 3-bit | Unpack high 16 bits (`[31:16]`) from `f16` → `f32` |
| `4` | `.sat` | **3-bit (`fmov` V3D 7.1 only)** | Clamp `f32` to `[0.0, 1.0]` |
| `5` | `.nsat` | **3-bit (`fmov` V3D 7.1 only)** | Clamp `f32` to `[-1.0, 1.0]` |
| `6` | `.max0` | **3-bit (`fmov` V3D 7.1 only)** | Clamp `f32` to `[0.0, +inf]` |

#### B. Float32 Output Pack Codes (`f32_pack`, 2-bit)

| Code | Mnemonic | Semantics |
| ---: | --- | --- |
| `0` | *(none)* | Write full 32-bit `f32` result |
| `1` | `.l` | Convert `f32` → `f16` into destination `[15:0]`, preserving `[31:16]` |
| `2` | `.h` | Convert `f32` → `f16` into destination `[31:16]`, preserving `[15:0]` |
| `3` | *(invalid)* | Reserved |

#### C. Packed Float16 Input Unpack Codes (`f16_unpack`, 3-bit, operand A only; operand B must be `none`)

| Code | Mnemonic | Semantics |
| ---: | --- | --- |
| `0` | *(none)* | Keep `[hi_f16, lo_f16]` unchanged |
| `1` | `.ff` | Convert `f32` → `f16` and replicate into both `[31:16]` and `[15:0]` |
| `2` | `.ll` | Replicate `[15:0]` into `[31:16]` (`[lo, lo]`) |
| `3` | `.hh` | Replicate `[31:16]` into `[15:0]` (`[hi, hi]`) |
| `4` | `.swp` | Swap halves (`[lo, hi]`) |

#### D. Int32 Input Unpack Codes (`i32_unpack`, 3-bit, `mov` Add & Mul only)

| Code | Mnemonic | Semantics |
| ---: | --- | --- |
| `0` | *(none)* | Raw 32-bit move unchanged |
| `1` | `.ul` | Zero-extend low 16 bits (`u16` → `u32`) |
| `2` | `.uh` | Zero-extend high 16 bits (`u16` → `u32`) |
| `3` | `.il` | Sign-extend low 16 bits (`i16` → `i32`) |
| `4` | `.ih` | Sign-extend high 16 bits (`i16` → `i32`) |

---

### 3.1 Complete V3D 7.1 Add ALU Opcode Table (`op_add[31:24]` + `raddr_b[5:0]`) `[MIT-REF-VERIFIED]`

#### Critical Commutative Ordering Rule (`fadd`/`faddnf` and `fmin`/`fmax`)

- `fadd` and `faddnf` share `op_add = 0..47`; `fmin` and `fmax` share `op_add = 128..175`.
- Hardware computes the unsigned 9-bit operand keys:
  - `key_a = (small_imm_a ? 256 : 0) + (f32_unpack(a) * 64) + raddr_a`
  - `key_b = (small_imm_b ? 256 : 0) + (f32_unpack(b) * 64) + raddr_b`
- **Decode rule:**
  - `key_a <= key_b` → **`fadd`** (in `0..47`) or **`fmin`** (in `128..175`).
  - `key_a >  key_b` → **`faddnf`** (in `0..47`) or **`fmax`** (in `128..175`).
- **Pack rule:** If the requested op's ordering is violated, swap `(raddr_a, a_unpack)` ↔ `(raddr_b, b_unpack)` **and** swap `small_imm_a` ↔ `small_imm_b` in `sig[57:53]`. (Note: identical operands with `key_a == key_b` always decode as `fadd`/`fmin`, never `faddnf`/`fmax`.)

#### A. Binary & Vector-Float Add ALU Operations

| `op_add` (Dec) | `op_add` (Hex) | Mnemonic | Arity | Exact Bit Formula & Constraints |
| --- | --- | --- | :---: | --- |
| `0..47` | `0x00..0x2F` | `fadd` / `faddnf` | 2 (D,A,B) | `op = (f32_pack << 4) \| (f32_unpack(a) << 2) \| f32_unpack(b)` (`pack ∈ 0..2`, `unpack ∈ 0..3`). Plain `none/none/none` = **`5` (`0x05`)**. Discriminated by `key_a <= key_b` (`fadd`) vs `key_a > key_b` (`faddnf`). |
| `48..52` | `0x30..0x34` | `vfadd` | 2 (D,A,B) | `op = 48 \| f16_unpack(a)` (`0..4`; plain = **`48`**). Packed `2×f16` add. |
| `53..55`, `57..59`, `61..63` | `0x35..0x37`, `0x39..0x3B`, `0x3D..0x3F` | `vfpack` | 2 (D,A,B) | `op = 48 \| (f32_unpack(a) << 2) \| f32_unpack(b)` where `a_unpack, b_unpack ∈ {1, 2, 3}` (`.abs` forbidden; `pack = none`). Plain `none/none` = **`53` (`0x35`)**. Packs `(a, b)` → `[f16(b):16, f16(a):16]`. |
| `56` | `0x38` | `add` | 2 (D,A,B) | 32-bit integer `a + b`. |
| `60` | `0x3C` | `sub` | 2 (D,A,B) | 32-bit integer `a - b`. |
| `64..111` | `0x40..0x6F` | `fsub` | 2 (D,A,B) | `op = 64 \| (f32_pack << 4) \| (f32_unpack(a) << 2) \| f32_unpack(b)`. Plain = **`69` (`0x45`)**. |
| `112..116` *(range 112..119)* | `0x70..0x74` | `vfsub` | 2 (D,A,B) | `op = 112 \| f16_unpack(a)` (`0..4`; plain = **`112`**). Packed `2×f16` sub. |
| `120` | `0x78` | `min` | 2 (D,A,B) | Signed `i32` min. |
| `121` | `0x79` | `max` | 2 (D,A,B) | Signed `i32` max. |
| `122` | `0x7A` | `umin` | 2 (D,A,B) | Unsigned `u32` min. |
| `123` | `0x7B` | `umax` | 2 (D,A,B) | Unsigned `u32` max. |
| `124` | `0x7C` | `shl` | 2 (D,A,B) | Shift left `a << (b & 31)`. |
| `125` | `0x7D` | `shr` | 2 (D,A,B) | Logical shift right `(u32)a >> (b & 31)`. |
| `126` | `0x7E` | `asr` | 2 (D,A,B) | Arithmetic shift right `(i32)a >> (b & 31)`. |
| `127` | `0x7F` | `ror` | 2 (D,A,B) | Rotate right `ror(a, b & 31)`. |
| `128..175` | `0x80..0xAF` | `fmin` / `fmax` | 2 (D,A,B) | `op = 128 \| (f32_pack << 4) \| (f32_unpack(a) << 2) \| f32_unpack(b)`. Plain = **`133` (`0x85`)**. Discriminated by `key_a <= key_b` (`fmin`) vs `key_a > key_b` (`fmax`). |
| `176..180` | `0xB0..0xB4` | `vfmin` | 2 (D,A,B) | `op = 176 \| f16_unpack(a)` (`0..4`; plain = **`176`**). |
| `181` | `0xB5` | `and` | 2 (D,A,B) | Bitwise AND `a & b`. |
| `182` | `0xB6` | `or` | 2 (D,A,B) | Bitwise OR `a \| b`. |
| `183` | `0xB7` | `xor` | 2 (D,A,B) | Bitwise XOR `a ^ b`. |
| `184` | `0xB8` | `vadd` | 2 (D,A,B) | Packed `2×i16` integer add. |
| `185` | `0xB9` | `vsub` | 2 (D,A,B) | Packed `2×i16` integer sub. |
| `189` | `0xBD` | `ldvpmg_in` / `ldvpmg_out` | 2 (D,A,B) | Generic VPM load (`ma = 0` → `_in`, `ma = 1` → `_out`; destination is `rf[waddr_a]`, NOT magic write!). |
| `190` | `0xBE` | `stvpmv` / `stvpmd` / `stvpmp` | 2 (A,B; no D) | VPM indexed store (`ma = 0`). Discriminated by `waddr_a`: **`0 = stvpmv`**, **`1 = stvpmd`**, **`2 = stvpmp`**. |
| `192..207` | `0xC0..0xCF` | `fcmp` | 2 (D,A,B) | `op = 192 \| (f32_unpack(a) << 2) \| f32_unpack(b)` (`pack = none` always!). Plain = **`197` (`0xC5`)**. |
| `208..212` *(range 208..215)* | `0xD0..0xD4` | `vfcmp` | 2 (D,A,B) | `op = 208 \| f16_unpack(a)` (`0..4`; plain = **`208`**). Packed `2×f16` compare. |
| `240..244` | `0xF0..0xF4` | `vfmax` | 2 (D,A,B) | `op = 240 \| f16_unpack(a)` (`0..4`; plain = **`240`**). |
| `247` | `0xF7` | `vpack` | 2 (D,A,B) | Pack low 16 bits of `a` and `b` into `[b[15:0] << 16 \| a[15:0]]`. |
| `248` | `0xF8` | `v8pack` | 2 (D,A,B) | Pack four 8-bit values from two `2×i16` inputs. |
| `250` | `0xFA` | `v10pack` | 2 (D,A,B) | Pack `RGB10A2` integer format. |
| `251` | `0xFB` | `v11fpack` | 2 (D,A,B) | Pack `R11G11B10F` float format. |
| `252` | `0xFC` | `rotq` | 2 (D,A,B) | Quad-local 4-lane vector rotate (SFU pipeline). |
| `253` | `0xFD` | `rot` | 2 (D,A,B) | 16-lane vector rotate `rot(a, b)` (SFU pipeline; replaces V4.2 `sig = 23`!). |
| `254` | `0xFE` | `shuffle` | 2 (D,A,B) | General 16-lane shuffle `shuffle(a, b)` (SFU pipeline). |

#### B. Unary & Zero-Operand Add ALU Operations (`op_add` + `raddr_b[5:0]` Sub-Opcode)

| `op_add` | `raddr_b[5:0]` | Mnemonic | Arity | Exact Sub-Opcode Encoding & Semantics |
| ---: | --- | --- | :---: | --- |
| `186` (`0xBA`) | `0` | `not` | 1 (D,A) | Bitwise NOT `~a`. |
| `186` | `1` | `neg` | 1 (D,A) | Two's-complement integer negate `-a`. |
| `186` | `2` | `flapush` | 1 (D,A) | Push Flag A state onto lane flag stack. |
| `186` | `3` | `flbpush` | 1 (D,A) | Push Flag B state onto lane flag stack. |
| `186` | `4` | `flpop` | 1 (D,A) | Pop lane flag stack. |
| `186` | `5` | `clz` | 1 (D,A) | Count leading zeros (moved from V4.2 `252`!). |
| `186` | `6` | `setmsf` | 1 (D,A) | Set Multisample Flags (used for fragment `discard`!). |
| `186` | `7` | `setrevf` | 1 (D,A) | Set reverse-face flag. |
| `187` (`0xBB`) | `0` | **`nop`** | 0 | **Add ALU no-op** (`waddr_a = 6, ma = 1, raddr_a = 0, raddr_b = 0`). |
| `187` | `1` | `tidx` | 0 (D) | Thread / QPU ID. |
| `187` | `2` | `eidx` | 0 (D) | SIMD element index `0..15`. |
| `187` | `3` | `lr` | 0 (D) | Link register read. |
| `187` | `4` / `5` / `6` / `7` | `vfla` / `vflna` / `vflb` / `vflnb` | 0 (D) | Vector flag read (`0xffffffff` or `0` per lane). |
| `187` | `8` / `9` | `xcd` / `ycd` | 0 (D) | Integer X / Y pixel coordinate. |
| `187` | `10` / `11` | `msf` / `revf` | 0 (D) | Read multisample flags / reverse-face flag. |
| `187` | `12` / `13` / `14` | `iid` / `sampid` / `barrierid` | 0 (D) | Instance ID / MSAA sample ID / compute barrier ID. |
| `187` | `15` / `16` | `tmuwt` / `vpmwt` | 0 (D) | Wait for pending TMU writes / VPM writes (write to `waddr_a = 6, ma = 1`). |
| `187` | `17` / `18` | `flafirst` / `flnafirst` | 0 (D) | Index of first lane with Flag A set / clear. |
| `187` | `32..34` / `36..38` | `fxcd` / `fycd` | 0 (D) | Float X / Y pixel coordinate (`raddr_b[1:0] ∈ 0..2`). |
| `187` | `48` / `49` / `50` / `51` | `setnnmode_uu` / `_su` / `_us` / `_ss` | 0 | Configure signedness mode (`u/s × u/s`) for Mul ALU `v8dot`. |
| `188` (`0xBC`) | `0` / `1` | `ldvpmv_in`/`_out`, `ldvpmd_in`/`_out` | 1 (D,A) | VPM input/output row load (`ma = 0` → `_in`, `ma = 1` → `_out`; dst is `rf[waddr_a]`). |
| `188` | `2` | `ldvpmp` | 1 (D,A) | VPM packed load (`ma = 0`). |
| `188` | `32`..`37` | `recip` (`32`), `rsqrt` (`33`), `exp` (`34`), `log` (`35`), `sin` (`36`), `rsqrt2` (`37`) | 1 (D,A) | **V3D 7.1 SFU transcendentals** (exclusively Add ALU ops writing `rf[waddr_a]`). |
| `188` | `38`..`41` | `ballot` (`38`), `bcastf` (`39`), `alleq` (`40`), `allfeq` (`41`) | 1 (D,A) | Subgroup/wave ballot, broadcast-first, all-equal (int/float) (SFU pipeline). |
| `191` (`0xBF`) | `0`, `5`, `10`, `15` | `vfmov` (`0`), `vfabs` (`5`), `vfneg` (`10`), `vfnab` (`15`) | 1 (D,A) | Packed `2×f16` sign manipulation (bit 0 = lo override, bit 1 = lo XOR, bit 2 = hi override, bit 3 = hi XOR). |
| `245` (`0xF5`) | `0..15` (`[5:4]=0`) | `fround` (`[1:0]=0..2`), `ftoin` (`[1:0]=3`) | 1 (D,A) | `raddr_b = base \| (f32_unpack(a) << 2) \| f32_pack` where `f32_unpack ∈ {1,2,3}` (`.abs` forbidden!). Plain `fround` = **`4`**, plain **`ftoin` = `7`**. |
| `245` | `16..31` (`[5:4]=1`) | `ftrunc` (`[1:0]=0..2`), `ftoiz` (`[1:0]=3`) | 1 (D,A) | Same bit layout (`base = 16`). Plain `ftrunc` = **`20`**, plain **`ftoiz` = `23`**. |
| `245` | `32..47` (`[5:4]=2`) | `ffloor` (`[1:0]=0..2`), `ftouz` (`[1:0]=3`) | 1 (D,A) | Same bit layout (`base = 32`). Plain `ffloor` = **`36`**, plain **`ftouz` = `39`**. |
| `245` | `48..63` (`[5:4]=3`) | `fceil` (`[1:0]=0..2`), `ftoc` (`[1:0]=3`) | 1 (D,A) | Same bit layout (`base = 48`). Plain `fceil` = **`52`**, plain **`ftoc` = `55`**. |
| `246` (`0xF6`) | `0..15` / `16..31` | `fdx` (`base=0`) / `fdy` (`base=16`) | 1 (D,A) | `raddr_b = base \| (f32_unpack(a) << 2) \| f32_pack` (`f32_unpack ∈ {1,2,3}`, `f32_pack ∈ {0,1,2}`). Plain `fdx` = **`4`**, plain `fdy` = **`20`**. |
| `246` | `32..34` / `36..38` | `itof` (`base=32`) / `utof` (`base=36`) | 1 (D,A) | `raddr_b = base \| f32_pack` (`f32_pack ∈ {0,1,2}`, `a_unpack = none`). Plain `itof` = **`32`**, plain `utof` = **`36`**. |
| `249` (`0xF9`) | `(u<<2) \| p` (`u∈0..6, p∈0..2`) | `fmov` | 1 (D,A) | `raddr_b = (f32_unpack(a) << 2) \| f32_pack`. Plain `fmov` = **`4`**; **`fmov.sat` = `16`**; `fmov.nsat` = `20`; `fmov.max0` = `24`. |
| `249` | `(u<<2) \| 3` (`u∈0..4`) | `mov` | 1 (D,A) | `raddr_b = (i32_unpack(a) << 2) \| 3`. Plain **`mov` = `3`**; `.ul` = `7`; `.uh` = `11`; `.il` = `15`; `.ih` = `19`. |

---

### 3.2 Complete V3D 7.1 Mul ALU Opcode Table (`op_mul[63:58]` + `raddr_d[5:0]`) `[MIT-REF-VERIFIED]`

Note: `op_mul == 0` is reserved for Branch instructions; all Mul ALU operations have `op_mul ∈ 1..63`.

| `op_mul` (Dec) | `op_mul` (Hex) | `raddr_d[5:0]` | Mnemonic | Arity | Exact Encoding & Semantics |
| --- | --- | --- | --- | :---: | --- |
| `1` | `0x01` | *(src B)* | `add` | 2 (D,C,D) | 32-bit integer `c + d`. |
| `2` | `0x02` | *(src B)* | `sub` | 2 (D,C,D) | 32-bit integer `c - d`. |
| `3` | `0x03` | *(src B)* | `umul24` / `umul24_rtop0` | 2 (D,C,D) | Unsigned 24×24→32-bit multiply (adds `RTOP << 24` when paired with `multop`). |
| `4..8` | `0x04..0x08` | *(src B)* | `vfmul` | 2 (D,C,D) | Packed `2×f16` multiply: `op_mul = 4 + f16_unpack(c)` (`4 = none`, `5 = .ff`, `6 = .ll`, `7 = .hh`, `8 = .swp`; `d_unpack = none`, `pack = none`). |
| `9` | `0x09` | *(src B)* | `smul24` | 2 (D,C,D) | Signed 24×24→32-bit multiply. |
| `10` | `0x0A` | *(src B)* | `multop` | 2 (D,C,D) | Computes upper partial product into `RTOP` for full 32-bit integer multiply with `umul24`. |
| `11` | `0x0B` | *(src B)* | `v8dot` | 2 (D,C,D) | **New in V3D 7.1:** 4×8-bit integer dot product (signedness controlled by Add ALU `setnnmode_*`). |
| `14` | `0x0E` | `(u<<2) \| p` (`u∈0..6, p∈0..2`) | `fmov` | 1 (D,C) | `raddr_d = (f32_unpack(c) << 2) \| f32_pack`. Plain `fmov` = **`4`**; **`fmov.sat` = `16`**; `fmov.nsat` = `20`; `fmov.max0` = `24`. |
| `14` | `0x0E` | `(u<<2) \| 3` (`u∈0..4`) | `mov` | 1 (D,C) | `raddr_d = (i32_unpack(c) << 2) \| 3`. Plain **`mov` = `3`**; `.ul` = `7`; `.uh` = `11`; `.il` = `15`; `.ih` = `19`. |
| `14` | `0x0E` | `32` / `33` | `ftounorm16` / `ftosnorm16` | 1 (D,C) | Convert `f32` → `u16` UNORM / `i16` SNORM. |
| `14` | `0x0E` | `34` / `35` | `vftounorm8` / `vftosnorm8` | 1 (D,C) | Convert packed `2×f16` → packed `2×u8` UNORM / `2×i8` SNORM in `[15:0]`. |
| `14` | `0x0E` | `36` / `37` | `funpackunormlo` / `funpackunormhi` | 1 (D,C) | Unpack low/high `u16` UNORM → `f32`. |
| `14` | `0x0E` | `38` / `39` | `funpacksnormlo` / `funpacksnormhi` | 1 (D,C) | Unpack low/high `i16` SNORM → `f32`. |
| `14` | `0x0E` | `48` / `49` | `vftounorm10lo` / `vftounorm10hi` | 1 (D,C) | Convert packed `2×f16` → 10-bit UNORM low/high half. |
| `14` | `0x0E` | **`63`** | **`nop`** | 0 | **Mul ALU no-op** (`waddr_m = 6, mm = 1, raddr_c = 0, raddr_d = 63`). |
| `16..63` | `0x10..0x3F` | *(src B)* | `fmul` | 2 (D,C,D) | `op_mul = 16 + (f32_pack << 4) + (f32_unpack(c) << 2) + f32_unpack(d)` (`pack ∈ 0..2`, `unpack ∈ 0..3`). Plain `none/none/none` = **`21` (`0x15`)**. |

---

### 3.3 Complete 32-Entry 5-Bit V3D 7.1 Signal Table (`sig[57:53]`) `[MIT-REF-VERIFIED]`

- **Address-writing signals** (`cond[52:46]` holds `(sig_magic << 6) | sig_addr`): any `sig` containing `ldtmu`, `ldvary`, `ldunifrf`, `ldtlb`, `ldtlbu`, or `ldunifarf` (**codes `4..13, 16, 17, 20, 21, 25, 26, 27`**).
- **Implicit `rf0`-writing signals**: any `sig` containing `ldunif`, `ldvary`, or `ldunifa` (**codes `2, 3, 6, 7, 8, 9, 10, 11, 20, 21, 24`**).

| `sig` (Dec) | Binary | Hex | V3D 7.1 Signal Combination | Uses `cond` as `sig_dst`? | Writes `rf0` Implicitly? |
| ---: | :---: | :---: | --- | :---: | :---: |
| `0` | `00000` | `0x00` | `none` | No | No |
| `1` | `00001` | `0x01` | `thrsw` | No | No |
| `2` | `00010` | `0x02` | `ldunif` | No | **Yes (`rf0`)** |
| `3` | `00011` | `0x03` | `thrsw ; ldunif` | No | **Yes (`rf0`)** |
| `4` | `00100` | `0x04` | `ldtmu` | **Yes** | No |
| `5` | `00101` | `0x05` | `thrsw ; ldtmu` | **Yes** | No |
| `6` | `00110` | `0x06` | `ldtmu ; ldunif` | **Yes** | **Yes (`rf0`)** |
| `7` | `00111` | `0x07` | `thrsw ; ldtmu ; ldunif` | **Yes** | **Yes (`rf0`)** |
| `8` | `01000` | `0x08` | `ldvary` | **Yes** | **Yes (`rf0`)** |
| `9` | `01001` | `0x09` | `thrsw ; ldvary` | **Yes** | **Yes (`rf0`)** |
| `10` | `01010` | `0x0A` | `ldvary ; ldunif` | **Yes** | **Yes (`rf0`)** |
| `11` | `01011` | `0x0B` | `thrsw ; ldvary ; ldunif` | **Yes** | **Yes (`rf0`)** |
| `12` | `01100` | `0x0C` | `ldunifrf` | **Yes** | No |
| `13` | `01101` | `0x0D` | `thrsw ; ldunifrf` | **Yes** | No |
| `14` | `01110` | `0x0E` | **`small_imm_a`** *(raddr_a = smimm)* | No | No |
| `15` | `01111` | `0x0F` | **`small_imm_b`** *(raddr_b = smimm)* | No | No |
| `16` | `10000` | `0x10` | `ldtlb` | **Yes** | No |
| `17` | `10001` | `0x11` | `ldtlbu` | **Yes** | No |
| `18` | `10010` | `0x12` | `wrtmuc` | No | No |
| `19` | `10011` | `0x13` | `thrsw ; wrtmuc` | No | No |
| `20` | `10100` | `0x14` | `ldvary ; wrtmuc` | **Yes** | **Yes (`rf0`)** |
| `21` | `10101` | `0x15` | `thrsw ; ldvary ; wrtmuc` | **Yes** | **Yes (`rf0`)** |
| `22` | `10110` | `0x16` | `ucb` | No | No |
| `23` | `10111` | `0x17` | *(Reserved / invalid on V3D 7.1 — was `rot` on V4.2)* | — | — |
| `24` | `11000` | `0x18` | `ldunifa` | No | **Yes (`rf0`)** |
| `25` | `11001` | `0x19` | `ldunifarf` | **Yes** | No |
| `26` | `11010` | `0x1A` | **`ldtmu ; wrtmuc`** *(new in V3D 7.1)* | **Yes** | No |
| `27` | `11011` | `0x1B` | **`thrsw ; ldtmu ; wrtmuc`** *(new in V3D 7.1)* | **Yes** | No |
| `28` | `11100` | `0x1C` | *(Reserved / invalid)* | — | — |
| `29` | `11101` | `0x1D` | *(Reserved / invalid)* | — | — |
| `30` | `11110` | `0x1E` | **`small_imm_c`** *(raddr_c = smimm; new in V3D 7.1)* | No | No |
| `31` | `11111` | `0x1F` | **`small_imm_d`** *(raddr_d = smimm; new in V3D 7.1)* | No | No |

---

### 3.4 Complete 64-Entry V3D 7.1 Magic Write Address Table (`ma = 1` / `mm = 1` / `sig_magic = 1`) `[MIT-REF-VERIFIED]`

| ID (Dec) | Hex | V3D 7.1 Name | Category | Loads Uniform? | Function / Notes |
| ---: | :---: | --- | --- | :---: | --- |
| `0..4` | `0x00..0x04` | *(Reserved)* | — | No | Legacy `r0..r4` accumulators — **reserved / unused on V3D 7.x**. |
| `5` | `0x05` | **`quad`** | Replicate | No | V3D 7.x name for `5` (was `r5` on V4.x): per-quad replicate write. |
| `6` | `0x06` | **`nop`** (`-`) | Control | No | Discard write (required destination for `nop` ALU slots & flag-only ops). |
| `7` | `0x07` | **`tlb`** | Tile Buffer | No | Write 32-bit pixel color/depth/stencil word to Tile Buffer. |
| `8` | `0x08` | **`tlbu`** | Tile Buffer | **Yes** | Write 32-bit pixel data to TLB and pop TLB config word from uniform stream. |
| `9` | `0x09` | **`unifa`** | Uniforms | No | Set base address for subsequent `ldunifa`/`ldunifarf` loads (3-insn latency; marked V4.x in header comments, still checked by V7.1 `unifa` scheduler). |
| `10` | `0x0A` | **`tmul`** | TMU | No | TMU auxiliary / general control register. |
| `11` | `0x0B` | **`tmud`** | TMU | No | Push 32-bit data word into TMU write/atomic data FIFO (non-triggering). |
| `12` | `0x0C` | **`tmua`** | TMU | No | Push 32-bit byte address and **trigger** general TMU memory op. |
| `13` | `0x0D` | **`tmuau`** | TMU | **Yes** | Push 32-bit byte address, pop TMU config uniform, and **trigger** general TMU op. |
| `14` | `0x0E` | **`vpm`** | VPM | No | Sequential VPM vertex output write. |
| `15` | `0x0F` | **`vpmu`** | VPM | **Yes** | Sequential VPM write with uniform-supplied setup word. |
| `16` | `0x10` | **`sync`** | TSY | No | Thread synchronization / barrier write (disallowed in `thrsw` delay slots). |
| `17` | `0x11` | **`syncu`** | TSY | **Yes** | Thread synchronization write with uniform config word. |
| `18` | `0x12` | **`syncb`** | TSY | No | Thread barrier synchronization write. |
| `19..24` | `0x13..0x18` | *(Reserved)* | — | No | Legacy `recip`/`rsqrt`/`exp`/`log`/`sin`/`rsqrt2` magic writes — **reserved on V3D 7.x** (use Add ALU `op_add = 188, raddr_b = 32..37`). |
| `25..31` | `0x19..0x1F` | *(Reserved)* | — | No | Unused. |
| `32` | `0x20` | **`tmuc`** | TMU | No | Write TMU configuration parameter directly (alternative to `wrtmuc`). |
| `33` | `0x21` | **`tmus`** | TMU | No | Texture coordinate **S** (`U`, `f32`) — **triggers** texture lookup! |
| `34` | `0x22` | **`tmut`** | TMU | No | Texture coordinate **T** (`V`, `f32`, non-triggering). |
| `35` | `0x23` | **`tmur`** | TMU | No | Texture coordinate **R** (3D depth / array / cube Z, non-triggering). |
| `36` | `0x24` | **`tmui`** | TMU | No | Texture integer / array layer / image coordinate **I**. |
| `37` | `0x25` | **`tmub`** | TMU | No | Texture LOD bias **B** (or explicit LOD parameter). |
| `38` | `0x26` | **`tmudref`** | TMU | No | Shadow/depth comparison reference value (`Dref`). |
| `39` | `0x27` | **`tmuoff`** | TMU | No | Texel integer offset (`offset`). |
| `40` | `0x28` | **`tmuscm`** | TMU | No | Texture S coordinate — cubemap triggering variant. |
| `41` | `0x29` | **`tmusf`** | TMU | No | Texture S coordinate — fetch / unnormalized triggering variant. |
| `42` | `0x2A` | **`tmuslod`** | TMU | No | Texture S coordinate — explicit-LOD triggering variant. |
| `43` | `0x2B` | **`tmuhs`** | TMU | No | Half-float (`2×f16`) packed S/T coordinate — triggering variant. |
| `44` | `0x2C` | **`tmuhscm`** | TMU | No | Half-float cubemap S triggering variant. |
| `45` | `0x2D` | **`tmuhsf`** | TMU | No | Half-float fetch S triggering variant. |
| `46` | `0x2E` | **`tmuhslod`** | TMU | No | Half-float explicit-LOD S triggering variant. |
| `47..54` | `0x2F..0x36` | *(Reserved)* | — | No | Unused. |
| `55` | `0x37` | **`rep`** | Replicate | No | V3D 7.x name for `55` (was `r5rep` on V4.x): lane-0 scalar broadcast write. |
| `56..63` | `0x38..0x3F` | *(Reserved)* | — | No | Unused. |

#### Special Read Paths (No Magic Read Address Table) `[MIT-REF-VERIFIED]`

`raddr_a/b/c/d` (`0..63`) index only physical registers `rf0..rf63` (or `small_immediates[0..47]` when `small_imm_a/b/c/d` is set). Hardware streams enter the register file exclusively via signals (`ldunif*`, `ldvary`, `ldtmu`, `ldtlb*`), entry payloads (`rf3 = payload_w`), or Add ALU query/load ops (`eidx`, `tidx`, `xcd`, `ycd`, `fxcd`, `fycd`, `msf`, `revf`, `iid`, `sampid`, `barrierid`, `ldvpm*`).

---

### 3.5 Complete 7-Bit ALU Condition & Flag Field (`cond[52:46]`) `[MIT-REF-VERIFIED]`

Valid whenever `sig` is **not** an address-writing signal. Each SIMD lane maintains two 1-bit flags (`Flag A`, `Flag B`).

#### Sub-Field Code Tables

| `pf` (2-bit) | Push Flag | `cond_if` (2-bit) | Predicate | `uf` (4-bit, `4..15`) | Update Flag |
| ---: | --- | ---: | --- | ---: | --- |
| `0` (`00`) | *(none)* | `0` (`00`) | `.ifa` (`Flag A == 1`) | `4` (`0x4`) / `5` (`0x5`) / `6` (`0x6`) / `7` (`0x7`) | `.andz` / `.andnz` / `.nornz` / `.norz` |
| `1` (`01`) | `.pushz` | `1` (`01`) | `.ifb` (`Flag B == 1`) | `8` (`0x8`) / `9` (`0x9`) / `10` (`0xA`) / `11` (`0xB`) | `.andn` / `.andnn` / `.nornn` / `.norn` |
| `2` (`10`) | `.pushn` | `2` (`10`) | `.ifna` (`Flag A == 0`) | `12` (`0xC`) / `13` (`0xD`) / `14` (`0xE`) / `15` (`0xF`) | `.andc` / `.andnc` / `.nornc` / `.norc` |
| `3` (`11`) | `.pushc` | `3` (`11`) | `.ifnb` (`Flag B == 0`) | | |

#### Complete 7-Bit `cond[52:46]` Packing Table (`0x00 .. 0x7F`)

| Range (`7-bit`) | Binary Pattern | Active Flag Combination | Decoding Formula |
| --- | :---: | --- | --- |
| `0x00` | `000_0000` | *(none)* | Unconditional Add & Mul, no flag writes. |
| `0x01..0x03` | `000_00pp` | `apf` | Add pushes flag (`pp = 1..3`: `pushz`, `pushn`, `pushc`). |
| `0x04..0x0F` | `000_uuuu` | `auf` | Add updates flag (`uuuu = 4..15`: `andz..norc`). |
| `0x10` | `001_0000` | *(invalid)* | Reserved / invalid. |
| `0x11..0x13` | `001_00pp` | `mpf` | Mul pushes flag (`pp = 1..3`). |
| `0x14..0x1F` | `001_uuuu` | `muf` | Mul updates flag (`uuuu = 4..15`). |
| `0x20..0x2F` | `010_aapp` | `ac` [+ `mpf`] | Add predicated (`aa = cond_if(ac) ∈ 0..3`); Mul optionally pushes flag (`pp = mpf ∈ 0..3`). |
| `0x30..0x3F` | `011_mmpp` | `mc` [+ `apf`] | Mul predicated (`mm = cond_if(mc) ∈ 0..3`); Add optionally pushes flag (`pp = apf ∈ 0..3`). |
| `0x40..0x7F` (`[3:2]==00`) | `1_mm_00aa` | `mc` + `ac` | Mul predicated (`mm = cond_if(mc)`) AND Add predicated (`aa = cond_if(ac)`). |
| `0x40..0x7F` (`[3:2]!=00`) | `1_mm_uuuu` | `mc` + `auf` | Mul predicated (`mm = cond_if(mc)`) AND Add updates flag (`uuuu = 4..15`). |

*(Any combination not present in the 11 rows above — such as `ac + auf`, `mc + muf`, `apf + mpf`, or `ac + muf` — is non-encodable in a single instruction.)*

---

## 4. V3D 7.1 Shader Stage ABIs

### 4.1 Coordinate Shader (CS) & Vertex Shader (VS) ABI `[COMMUNITY-RE]` `[PROVISIONAL]`

V3D 7.1 is a Tile-Based Deferred Renderer (TBDR). Each draw call binds two vertex-stage programs in `GL_SHADER_STATE_RECORD`:
- **Coordinate Shader (CS):** Runs during **Tile Binning** (PTB/clipper). Computes `gl_Position` (clip & viewport coordinates) and optional `gl_PointSize` — no varyings.
- **Vertex Shader (VS):** Runs during **Tile Rendering** only for visible primitives. Computes shaded coordinates **plus all fragment varyings**.

#### A. Vertex Input Arrival (VCM / VPM & System IDs) `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]` `[PROVISIONAL]`

- Hardware Vertex Cache Manager (VCM) fetches vertex attributes configured by `GL_SHADER_STATE_ATTRIBUTE_RECORD` into VPM input segments before launching the CS/VS thread.
- The shader reads each 32-bit × 16-vertex attribute vector via the Add ALU VPM load ops **`ldvpmv_in`** (`op_add = 188, raddr_b = 0, ma = 0`), **`ldvpmd_in`** (`raddr_b = 1`), **`ldvpmp`** (`raddr_b = 2`), or **`ldvpmg_in`** (`op_add = 189, ma = 0`), passing the VPM row offset in `raddr_a` (typically via `small_imm_a`).
- **System Inputs:** `gl_InstanceID` via `iid` (`op_add = 187, raddr_b = 12`); `gl_VertexID` via configured VPM input attribute / shader state (`[PROVISIONAL]`).
- **Uniforms:** Streamed sequentially via `ldunifrf` (`sig = 12`, `sig_addr = rfN`) or `ldunif` (`sig = 2` → `rf0`).

#### B. Coordinate Transformation Math (Clip Space → V3D Viewport Space) `[COMMUNITY-RE]` `[PROVISIONAL]`

Given homogeneous clip-space position `(Xc, Yc, Zc, Wc)`:
1. `rcp_w = recip(Wc)` (`op_add = 188, raddr_b = 32` — SFU reciprocal `1 / Wc`).
2. `xs_i16 = ftoin(Xc * rcp_w * vp_scale_x)` and `ys_i16 = ftoin(Yc * rcp_w * vp_scale_y)` (`op_add = 245, raddr_b = 7`), where `vp_scale_x = (viewport_width / 2.0) * 16.0` (signed `12.4` fixed-point in 1/16th pixel units relative to viewport center).
3. **Single-instruction XY pack (`[MIT-REF-VERIFIED]`):** `vpack rf_xy, rf_xs, rf_ys` (`op_add = 247`) packs `[ys_i16 << 16 | (xs_i16 & 0xFFFF)]` in 1 cycle with zero mask uniform!
4. `zs = Zc * rcp_w * vp_scale_z + vp_offset_z` (`f32`).

#### C. VPM Output Word Ordering (CS & VS) `[COMMUNITY-RE]` `[PROVISIONAL]`

Vertex outputs are written sequentially to magic `vpm` (`waddr = 14, ma/mm = 1`) or indexed via `stvpmv`/`stvpmd`/`stvpmp` (`op_add = 190, waddr_a = 0/1/2, ma = 0`), followed by **`vpmwt`** (`op_add = 187, raddr_b = 16`) before `thrend`.

| Word Index | Coordinate Shader (CS) VPM Output | Vertex Shader (VS) VPM Output | Format | Provenance |
| ---: | --- | --- | --- | --- |
| `0` | `Xc` (Clip-space X) *(verify optional header & clip-vs-screen ordering on live V3D 7.1!)* | `Xs, Ys` (packed `12.4` fixed-point XY) | `f32` / `i16 × 2` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `1` | `Yc` (Clip-space Y) | `Zs` (Viewport depth) | `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `2` | `Zc` (Clip-space Z) | `1 / Wc` (`rcp_w`) | `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `3` | `Wc` (Clip-space W) | *(VS varyings start here: `v[0]..v[N-1]`)* | `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `4` | `Xs, Ys` (packed `12.4` fixed-point `[Ys:16, Xs:16]`) | `v[1]` ... | `i16 × 2` / `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `5` | `Zs` (Viewport depth) | `v[2]` ... | `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `6` | `1 / Wc` (`rcp_w`) | `v[3]` ... | `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |
| `7` *(opt)* | `PointSize` (only if `point_size_in_shaded_vertex_data = 1`) | `PointSize` (before varyings if enabled) | `f32` | `[COMMUNITY-RE]` `[PROVISIONAL]` |

---

### 4.2 Fragment Shader (FS) ABI `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]` `[PROVISIONAL]`

#### A. Initial Hardware Entry State (V3D 7.1)

| Hardware State / Register | Value on FS Entry (V3D 7.1) | Notes | Provenance |
| --- | --- | --- | --- |
| **`rf3`** | **`payload_w`** (perspective factor `W` or `1/W` at pixel centers) | **CHANGED IN V3D 7.1** (was `rf0` on V4.2!). Copy to `rf4+` early so `rf3` is never touched in `thrend` delay slots! | `[COMMUNITY-RE]` |
| `rf1` / `rf2` | **`payload_z`** / optional **`payload_w_centroid`** | Verify exact `rf1` vs `rf2` assignment and `W` vs `1/W` polarity on live BCM2712. | `[PROVISIONAL]` |
| `rf0` | Implicit write sink for `ldvary` (`C`), `ldunif`, `ldunifa` | Never assume `payload_w` is in `rf0`. | `[MIT-REF-VERIFIED]` |
| `xcd` / `ycd` / `fxcd` / `fycd` | Screen pixel coordinates (`op_add = 187`, `raddr_b = 8, 9, 32..34, 36..38`) | Direct zero-operand Add ALU queries! | `[MIT-REF-VERIFIED]` |
| `msf` / `revf` | Active 4-bit per-pixel coverage mask / front-face flag (`op_add = 187`, `raddr_b = 10, 11`) | Helper pixels in 2×2 quads have `msf == 0`. | `[MIT-REF-VERIFIED]` |

#### B. Barycentric Varying Interpolation (`ldvary` + `rf0` Protocol) `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]` `[PROVISIONAL]`

- Issue `ldvary rfN` (`sig = 8`, `cond[52:46] = (0 << 6) | N`): writes `A*x + B*y` to `rfN` and implicitly writes `C` to `rf0`.
- Compute `fadd rfN, rf0, rfN` (`op_add = 5`, **`raddr_a = 0, raddr_b = N`** so `key(0) <= key(N)` decodes as `fadd` and NOT `faddnf`!) → yields `v / W` (or final `v` if `noperspective`).
- Compute `fmul rfN, rfN, rf_w` (`op_mul = 21`) using `W` copied from entry `rf3` → yields perspective-correct `v`.
- Because `ldvary` puts its destination in `cond[52:46]`, it dual-issues concurrently with both `fadd` and `fmul` (see Golden Shader 3, PC 0–4!).

#### C. Fragment Discard (`discard`) `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]`

- Compare discard condition into `Flag A` (e.g., `fcmp.pushn -, rf_alpha, 0` → `op_add = 197, sig = 15 [small_imm_b=0], cond = 0x02 [apf=pushn]`).
- Clear active lane coverage flags via predicated **`setmsf.ifa -, 0`** (`op_add = 186, raddr_b = 6, raddr_a = 0, sig = 14 [small_imm_a=0], cond = 0x20 [ac=ifa]`).

#### D. 2D Texture Sampling via TMU (V3D 7.1) `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]` `[PROVISIONAL]`

1. Configure TMU binding via **`wrtmuc`** (`sig = 18`, or combined `sig = 19, 20, 21, 26, 27`) popping the TMU config uniform (`TEXTURE_SHADER_STATE` + `SAMPLER_STATE` binding), or direct write to magic `tmuc` (`waddr = 32`).
2. Write `V` coordinate (`f32`) to magic **`tmut`** (`waddr = 34, mm = 1`, non-triggering).
3. Write `U` coordinate (`f32`) to magic **`tmus`** (`waddr = 33, mm = 1`, **triggers** 2D lookup!).
4. Yield via **`thrsw`** (`sig = 1`) + 2 delay slots.
5. Drain RGBA texels from TMU response FIFO via **`ldtmu rfR..rfA`** (`sig = 4`, `cond[52:46] = rfN` — 4× `ldtmu` for `f32`, or 2× `ldtmu` for packed `2×f16`).

#### E. Tile Buffer (TLB) Color Output & Native V3D 7.1 `RGBA8` Fast Pack `[MIT-REF-VERIFIED]` `[COMMUNITY-RE]` `[PROVISIONAL]`

- **Native V3D 7.1 `RGBA8` 4-Instruction Fast Pack (zero `255.0f` uniform needed!):**
  1. `vfpack rf10, rfR, rfG` (`op_add = 53`) → packs `(R, G)` into `2×f16`.
  2. `vfpack rf11, rfB, rfA ; vftounorm8 rf10, rf10` (`op_add = 53` ; `op_mul = 14, raddr_d = 34`) → packs `(B, A)` into `2×f16` while clamping/converting `(R, G)` → `[G8:8, R8:8]` in `rf10[15:0]`.
  3. `nop ; vftounorm8 rf11, rf11` → clamps/converts `(B, A)` → `[A8:8, B8:8]` in `rf11[15:0]`.
  4. `vpack rf10, rf10, rf11 ; nop` (`op_add = 247`) → packs `[A8, B8, G8, R8]` into one `u32`!
- Write to TLB via **`mov tlbu, rf10`** (`op_mul = 14, raddr_d = 3, mm = 1, waddr_m = 8 [tlbu]`, popping the RT0 TLB config uniform word; or `waddr_m = 7 [tlb]` without uniform), then emit `thrend` (`thrsw` + delay-slot tail, zero `rf2`/`rf3` usage).

---

## 5. Worked Minimal Golden Shaders — Bit-Exact V3D 7.1 64-Bit Hex Vectors `[MIT-REF-VERIFIED]`

Every 64-bit hex instruction word below has been **losslessly pack/unpack round-trip verified for V3D 7.1 (`ver = 71`)** against the bitfield layout in Section 2 and tables in Section 3. Stage-B `os/platforms/rpi5/v3d_isa/` can embed these exact `u64` arrays directly as unit-test golden vectors!

> **Canonical Pure `nop ; nop` Word (V3D 7.1):** **`0x3800_3186_bb03_f000`** (`op_mul=14, sig=0, cond=0, mm=1, ma=1, wm=6, wa=6, op_add=187, rc=0, rd=63, ra=0, rb=0`).
> **Canonical `nop ; nop ; thrsw` Word (V3D 7.1):** **`0x3820_3186_bb03_f000`** (`sig=1`).

### 5.1 Golden Shader 1: Minimal 2D Pass-Through Coordinate Shader (CS) — 20 Instructions `[MIT-REF-VERIFIED]`

- **VPM Inputs:** Row `0` = `Xc` (`f32`), Row `1` = `Yc` (`f32`); assumes `Zc = 0.0f`, `Wc = 1.0f` (`1/Wc = 1.0f`).
- **Uniform Stream:** `u0 = vp_scale_x`, `u1 = vp_scale_y`, `u2 = zs_const`.
- **Registers:** `rf4..rf12` (4-thread safe; zero `rf0..rf3` usage).

| PC | 64-Bit Word (`u64` LE) | V3D 7.1 Assembly (`add ; mul ; sig`) | Notes |
| ---: | --- | --- | --- |
| `0` | `0x39c0_2184_bc03_f000` | `ldvpmv_in rf4, 0 ; nop ; small_imm_a(0)` | `rf4 = Xc` from VPM row 0 |
| `1` | `0x39c0_2185_bc03_f040` | `ldvpmv_in rf5, 1 ; nop ; small_imm_a(1)` | `rf5 = Yc` from VPM row 1 |
| `2` | `0x3981_b186_bb03_f000` | `nop ; nop ; ldunifrf rf6` | `rf6 = vp_scale_x` (`sig=12, cond=6`) |
| `3` | `0x3981_f186_bb03_f000` | `nop ; nop ; ldunifrf rf7` | `rf7 = vp_scale_y` (`sig=12, cond=7`) |
| `4` | `0x5582_5206_bb10_6000` | `nop ; fmul rf8, rf4, rf6 ; ldunifrf rf9` | `rf8 = Xc * vp_scale_x` ; `rf9 = zs_const` |
| `5` | `0x5400_02ca_f514_7207` | `ftoin rf10, rf8 ; fmul rf11, rf5, rf7` | `rf10 = Xs (12.4)` ; `rf11 = Yc * vp_scale_y` |
| `6` | `0x3bc0_030b_f500_32c7` | `ftoin rf11, rf11 ; mov rf12, 0 ; small_imm_c(0)` | `rf11 = Ys (12.4)` ; `rf12 = 0.0f (Zc)` |
| `7` | `0x3bc0_02ca_f7a0_328b` | `vpack rf10, rf10, rf11 ; mov rf11, 1.0 ; small_imm_c(40)` | `rf10 = [Ys:16, Xs:16]` ; `rf11 = 1.0f` (`smimm 40`) |
| `8` | `0x3800_3386_bb10_3000` | `nop ; mov vpm, rf4` | VPM out: `Xc` (`waddr_m = 14, mm = 1`) |
| `9` | `0x3800_3386_bb14_3000` | `nop ; mov vpm, rf5` | VPM out: `Yc` |
| `10` | `0x3800_3386_bb30_3000` | `nop ; mov vpm, rf12` | VPM out: `Zc` (`0.0f`) |
| `11` | `0x3800_3386_bb2c_3000` | `nop ; mov vpm, rf11` | VPM out: `Wc` (`1.0f`) |
| `12` | `0x3800_3386_bb28_3000` | `nop ; mov vpm, rf10` | VPM out: packed `[Ys:16, Xs:16]` |
| `13` | `0x3800_3386_bb24_3000` | `nop ; mov vpm, rf9` | VPM out: `Zs` |
| `14` | `0x3800_3386_bb2c_3000` | `nop ; mov vpm, rf11` | VPM out: `1/Wc` (`1.0f`) |
| `15` | `0x3800_3186_bb03_f010` | `vpmwt ; nop` | Wait for VPM write completion |
| `16` | `0x3820_3186_bb03_f000` | `nop ; nop ; thrsw` | `last_thrsw` / `thrend` |
| `17` | `0x3800_3186_bb03_f000` | `nop ; nop` | `thrend` delay slot 1 |
| `18` | `0x3800_3186_bb03_f000` | `nop ; nop` | `thrend` delay slot 2 |
| `19` | `0x3800_3186_bb03_f000` | `nop ; nop` | `thrend` delay slot 3 *(verify 2 vs 3 slots `[PROVISIONAL]`)* |

### 5.2 Golden Shader 2: Minimal 2D Pass-Through Vertex Shader (VS) — 24 Instructions `[MIT-REF-VERIFIED]`

- **VPM Inputs:** Rows `0..5` = `Xc`, `Yc`, `R`, `G`, `B`, `A`.
- **Uniform Stream:** `u0 = vp_scale_x`, `u1 = vp_scale_y`, `u2 = zs_const`.

| PC | 64-Bit Word (`u64` LE) | V3D 7.1 Assembly (`add ; mul ; sig`) | Notes |
| ---: | --- | --- | --- |
| `0` | `0x39c0_2184_bc03_f000` | `ldvpmv_in rf4, 0 ; nop ; small_imm_a(0)` | `rf4 = Xc` |
| `1` | `0x39c0_2185_bc03_f040` | `ldvpmv_in rf5, 1 ; nop ; small_imm_a(1)` | `rf5 = Yc` |
| `2` | `0x39c0_218d_bc03_f080` | `ldvpmv_in rf13, 2 ; nop ; small_imm_a(2)` | `rf13 = R` |
| `3` | `0x39c0_218e_bc03_f0c0` | `ldvpmv_in rf14, 3 ; nop ; small_imm_a(3)` | `rf14 = G` |
| `4` | `0x39c0_218f_bc03_f100` | `ldvpmv_in rf15, 4 ; nop ; small_imm_a(4)` | `rf15 = B` |
| `5` | `0x39c0_2190_bc03_f140` | `ldvpmv_in rf16, 5 ; nop ; small_imm_a(5)` | `rf16 = A` |
| `6` | `0x3981_b186_bb03_f000` | `nop ; nop ; ldunifrf rf6` | `rf6 = vp_scale_x` |
| `7` | `0x3981_f186_bb03_f000` | `nop ; nop ; ldunifrf rf7` | `rf7 = vp_scale_y` |
| `8` | `0x5582_5206_bb10_6000` | `nop ; fmul rf8, rf4, rf6 ; ldunifrf rf9` | `rf8 = Xc * vp_scale_x` ; `rf9 = zs_const` |
| `9` | `0x5400_02ca_f514_7207` | `ftoin rf10, rf8 ; fmul rf11, rf5, rf7` | `rf10 = Xs` ; `rf11 = Yc * vp_scale_y` |
| `10` | `0x3800_218b_f503_f2c7` | `ftoin rf11, rf11 ; nop` | `rf11 = Ys` |
| `11` | `0x3bc0_02ca_f7a0_328b` | `vpack rf10, rf10, rf11 ; mov rf11, 1.0 ; small_imm_c(40)` | `rf10 = [Ys:16, Xs:16]` ; `rf11 = 1.0f` |
| `12` | `0x3800_3386_bb28_3000` | `nop ; mov vpm, rf10` | VPM out: packed `[Ys:16, Xs:16]` |
| `13` | `0x3800_3386_bb24_3000` | `nop ; mov vpm, rf9` | VPM out: `Zs` |
| `14` | `0x3800_3386_bb2c_3000` | `nop ; mov vpm, rf11` | VPM out: `1/Wc` (`1.0f`) |
| `15` | `0x3800_3386_bb34_3000` | `nop ; mov vpm, rf13` | VPM out varying 0: `R` |
| `16` | `0x3800_3386_bb38_3000` | `nop ; mov vpm, rf14` | VPM out varying 1: `G` |
| `17` | `0x3800_3386_bb3c_3000` | `nop ; mov vpm, rf15` | VPM out varying 2: `B` |
| `18` | `0x3800_3386_bb40_3000` | `nop ; mov vpm, rf16` | VPM out varying 3: `A` |
| `19` | `0x3800_3186_bb03_f010` | `vpmwt ; nop` | Wait for VPM write completion |
| `20` | `0x3820_3186_bb03_f000` | `nop ; nop ; thrsw` | `last_thrsw` / `thrend` |
| `21..23` | `0x3800_3186_bb03_f000` (×3) | `nop ; nop` (×3) | `thrend` delay slots 1–3 |

### 5.3 Golden Shader 3: Minimal Interpolated-Color Fragment Shader (FS) — 14 Instructions `[MIT-REF-VERIFIED]`

- **Entry State:** `rf3 = payload_w` (saved to `rf4` at PC 0 so `rf3` is never touched near `thrend`).
- **Uniform Stream:** `u0 = tlb_config_word` (consumed by `tlbu` at PC 9).
- **Encoding Highlight:** Every `fadd rfN, rf0, rfN` places `raddr_a = 0, raddr_b = N` (`key_a = 64 <= key_b = 64 + N`) so hardware decodes **`fadd`** (not `faddnf`). Uses native V3D 7.1 `vfpack` + `vftounorm8` + `vpack` for 4-cycle `RGBA8` packing!

| PC | 64-Bit Word (`u64` LE) | V3D 7.1 Assembly (`add ; mul ; sig`) | Notes |
| ---: | --- | --- | --- |
| `0` | `0x3901_6184_f903_f0c3` | `mov rf4, rf3 ; nop ; ldvary rf5` | Save `W` → `rf4` ; start `R` (`rf5=AB0, rf0=C0`) |
| `1` | `0x3901_a185_0503_f005` | `fadd rf5, rf0, rf5 ; nop ; ldvary rf6` | `rf5 = R/W` ; start `G` (`rf6=AB1, rf0=C1`) |
| `2` | `0x5501_c146_0514_4006` | `fadd rf6, rf0, rf6 ; fmul rf5, rf5, rf4 ; ldvary rf7` | `rf6 = G/W` ; `rf5 = R` ; start `B` |
| `3` | `0x5502_0187_0518_4007` | `fadd rf7, rf0, rf7 ; fmul rf6, rf6, rf4 ; ldvary rf8` | `rf7 = B/W` ; `rf6 = G` ; start `A` |
| `4` | `0x5400_01c8_051c_4008` | `fadd rf8, rf0, rf8 ; fmul rf7, rf7, rf4` | `rf8 = A/W` ; `rf7 = B` |
| `5` | `0x5400_020a_3520_4146` | `vfpack rf10, rf5, rf6 ; fmul rf8, rf8, rf4` | `rf10 = f16(G,R)` ; `rf8 = A` |
| `6` | `0x3800_028b_352a_21c8` | `vfpack rf11, rf7, rf8 ; vftounorm8 rf10, rf10` | `rf11 = f16(A,B)` ; `rf10 = u8(G,R)` |
| `7` | `0x3800_12c6_bb2e_2000` | `nop ; vftounorm8 rf11, rf11` | `rf11 = u8(A,B)` |
| `8` | `0x3800_218a_f703_f28b` | `vpack rf10, rf10, rf11 ; nop` | `rf10 = [A8, B8, G8, R8]` |
| `9` | `0x3800_3206_bb28_3000` | `nop ; mov tlbu, rf10` | Write `RGBA8` to TLB RT0 (`waddr_m = 8, mm = 1`) |
| `10` | `0x3820_3186_bb03_f000` | `nop ; nop ; thrsw` | `last_thrsw` / `thrend` |
| `11..13` | `0x3800_3186_bb03_f000` (×3) | `nop ; nop` (×3) | `thrend` delay slots 1–3 (zero `rf2`/`rf3`) |

### 5.4 Golden Shader 4: Minimal 2D Textured Fragment Shader (FS) — 22 Instructions `[MIT-REF-VERIFIED]`

- **Entry State:** `rf3 = payload_w`; 2 interpolated varyings `(u, v)`.
- **Uniform Stream:** `u0 = tmu_config_p0` (consumed by `wrtmuc` at PC 3), `u1 = tlb_config_word` (consumed by `tlbu` at PC 17).

| PC | 64-Bit Word (`u64` LE) | V3D 7.1 Assembly (`add ; mul ; sig`) | Notes |
| ---: | --- | --- | --- |
| `0` | `0x3901_6184_f903_f0c3` | `mov rf4, rf3 ; nop ; ldvary rf5` | Save `W` → `rf4` ; start `u` |
| `1` | `0x3901_a185_0503_f005` | `fadd rf5, rf0, rf5 ; nop ; ldvary rf6` | `rf5 = u/W` ; start `v` |
| `2` | `0x5400_0146_0514_4006` | `fadd rf6, rf0, rf6 ; fmul rf5, rf5, rf4` | `rf6 = v/W` ; `rf5 = u` |
| `3` | `0x5640_1186_bb18_4000` | `nop ; fmul rf6, rf6, rf4 ; wrtmuc` | `rf6 = v` ; push `u0` to TMU config (`sig = 18`) |
| `4` | `0x3800_3886_bb18_3000` | `nop ; mov tmut, rf6` | Write `V` to `tmut` (`waddr_m = 34, mm = 1`) |
| `5` | `0x3800_3846_bb14_3000` | `nop ; mov tmus, rf5` | Write `U` to `tmus` (`waddr_m = 33, mm = 1`, **triggers sample**) |
| `6` | `0x3820_3186_bb03_f000` | `nop ; nop ; thrsw` | Yield QPU thread for TMU latency |
| `7..8` | `0x3800_3186_bb03_f000` (×2) | `nop ; nop` (×2) | `thrsw` delay slots 1–2 |
| `9` | `0x3881_7186_bb03_f000` | `nop ; nop ; ldtmu rf5` | Pop `R` (`f32`) (`sig = 4, cond = 5`) |
| `10` | `0x3881_b186_bb03_f000` | `nop ; nop ; ldtmu rf6` | Pop `G` (`f32`) (`sig = 4, cond = 6`) |
| `11` | `0x3881_f186_bb03_f000` | `nop ; nop ; ldtmu rf7` | Pop `B` (`f32`) (`sig = 4, cond = 7`) |
| `12` | `0x3882_3186_bb03_f000` | `nop ; nop ; ldtmu rf8` | Pop `A` (`f32`) (`sig = 4, cond = 8`) |
| `13` | `0x3800_218a_3503_f146` | `vfpack rf10, rf5, rf6 ; nop` | `rf10 = f16(G,R)` |
| `14` | `0x3800_028b_352a_21c8` | `vfpack rf11, rf7, rf8 ; vftounorm8 rf10, rf10` | `rf11 = f16(A,B)` ; `rf10 = u8(G,R)` |
| `15` | `0x3800_12c6_bb2e_2000` | `nop ; vftounorm8 rf11, rf11` | `rf11 = u8(A,B)` |
| `16` | `0x3800_218a_f703_f28b` | `vpack rf10, rf10, rf11 ; nop` | `rf10 = [A8, B8, G8, R8]` |
| `17` | `0x3800_3206_bb28_3000` | `nop ; mov tlbu, rf10` | Write `RGBA8` to TLB RT0 (`waddr_m = 8, mm = 1`) |
| `18` | `0x3820_3186_bb03_f000` | `nop ; nop ; thrsw` | `last_thrsw` / `thrend` |
| `19..21` | `0x3800_3186_bb03_f000` (×3) | `nop ; nop` (×3) | `thrend` delay slots 1–3 (zero `rf2`/`rf3`) |

### 5.5 Additional Encoder Unit-Test Golden Vectors (Branches, Flags, Commutation, SFU, V3D 7.1 Ops) `[MIT-REF-VERIFIED]`

| Test Case / V3D 7.1 Assembly | 64-Bit Word (`u64` LE) | What This Vector Verifies |
| --- | --- | --- |
| `fadd rf4, rf5, rf2` | `0x3800_2184_0503_f085` | Commutative swap `ra=2, rb=5` (`key_a <= key_b` → `fadd`) |
| `faddnf rf4, rf2, rf5` | `0x3800_2184_0503_f142` | Commutative swap `ra=5, rb=2` (`key_a > key_b` → `faddnf`) |
| `fmin rf4, rf5, rf2` | `0x3800_2184_8503_f085` | Commutative swap `ra=2, rb=5` (`op_add=133` → `fmin`) |
| `fmax rf4, rf2, rf5` | `0x3800_2184_8503_f142` | Commutative swap `ra=5, rb=2` (`op_add=133` → `fmax`) |
| `fmov rf5, rf5.sat` | `0x3800_2185_f903_f150` | V3D 7.1 3-bit `.sat` unpack (`op_add=249, rb=16`) |
| `fcmp.pushn -, rf5, 0` (`small_imm_b=0`) | `0x39e0_b186_c503_f140` | `fcmp` (`op_add=197`), `sig=15`, `cond=0x02` (`apf=pushn`) |
| `setmsf.ifa -, 0` (`small_imm_a=0`) | `0x39c8_3186_ba03_f006` | Fragment `discard`: `op_add=186, rb=6, sig=14, cond=0x20` (`ac=ifa`) |
| `recip rf4, rf5` | `0x3800_2184_bc03_f160` | V3D 7.1 SFU Add ALU op (`op_add=188, rb=32`) |
| `nop ; vfmul rf4, rf5.ff, rf6` | `0x1400_1106_bb14_6000` | Mul `vfmul` (`op_mul=5` for `.ff` unpack) |
| `nop ; v8dot rf4, rf5, rf6` | `0x2c00_1106_bb14_6000` | V3D 7.1 Mul `v8dot` (`op_mul=11`) |
| `stvpmv 0, rf4` (`small_imm_a=0`) | `0x39c0_2180_be03_f004` | V3D 7.1 VPM store (`op_add=190, waddr_a=0, ma=0, sig=14`) |
| `b.anyna.p rel +0x20` | `0x0200_0025_0020_1000` | Branch (`op_mul=0, sig=16, addr_low=4, cond=5, msfign=1, bdi=1`) |
| `b rel +0x100` | `0x0200_0100_0000_1000` | Unconditional relative branch (`addr_low=32, cond=0, bdi=1`) |
| `b rf12` | `0x0200_0000_0000_3300` | Unconditional indirect register branch (`bdi=3, raddr_a=12`) |

---

## 6. Stage-B Verification Status

### 6.1 ISA Encoding Tables — **ALL 6 LOCKED `[MIT-REF-VERIFIED]`**

1. **64-bit ALU & Branch bitfields + `cond[52:46]` `(sig_magic, sig_addr)` sharing:** Locked (§2.1–2.3).
2. **32-entry 5-bit `v71` signal map (`0..31`):** Locked (§3.3).
3. **8-bit `v71` Add ALU opcodes + `raddr_b` sub-opcodes + unpack/pack + commutative ordering:** Locked (§3.0–3.1).
4. **6-bit `v71` Mul ALU opcodes + `raddr_d` sub-opcodes + unpack/pack:** Locked (§3.2).
5. **64-entry 6-bit `v71` magic write register map (`0..63`):** Locked (§3.4).
6. **7-bit ALU `cond[52:46]`, Branch `cond`/`msfign`/`bdi`/`bdu`, and 48-entry `small_imm[0..47]`:** Locked (§2.3–2.4, §3.5).

### 6.2 Remaining Live-Silicon Protocol Invariants (`[PROVISIONAL]` — Confirm During BCM2712 Bring-Up)

1. **`thrend` / `last_thrsw` Exact Tail:** Confirm whether BCM2712 V3D 7.1 requires two consecutive `thrsw` instructions + 2 delay slots or a single `last_thrsw` + 2/3 delay slots, plus exact allowed instructions in each slot (beyond the verified `rf2`/`rf3` ban).
2. **Fragment Entry Payloads:** Confirm exact `rf1`/`rf2` assignment of `payload_z` / `payload_w_centroid`, and whether `payload_w` (`rf3`) delivers `W` or `1/W` directly.
3. **`ldvary` + `rf0` Pipeline Timing & SFU Latency:** Confirm exact cycle alignment between `ldvary rfN` and consuming `rf0` (`C`) / `rfN` (`A*x + B*y`), plus exact SFU (`recip`/`rsqrt`/`sin`/`exp`/`log`) result latency and V3D 7.1 read-stall combinations.
4. **CS/VS VPM Output Word Ordering:** Confirm exact VPM word-0 layout (`[Xc, Yc, Zc, Wc, XsYs, Zs, 1/Wc]` vs optional header / `stvpmv` indexed row offsets) matching `GL_SHADER_STATE_RECORD` on live BCM2712 hardware.
5. **TMU 2D Config & TLB Scoreboard Lock:** Confirm `wrtmuc` + `tmut` + `tmus` + `thrsw` + `ldtmu` against `TEXTURE_SHADER_STATE` descriptors and verify whether the first `tlbu`/`tlb` write acquires the tile scoreboard lock implicitly or requires a prior scoreboard-wait `thrsw`.
