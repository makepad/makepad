# RK3399 Mali-T860 MP4 (Midgard v5): Registers, Job Descriptors and Shader ISA

- **Target ID / Silicon:** ARM Mali-T860 MP4, `r2p0`, in the Rockchip RK3399 of the DHO900 board. `GPU_ID` = `0x0860_2000`.
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). It holds interface facts only: no code, and no third-party file, function or macro names.
- **Companion:** [rigol-dho900.md](rigol-dho900.md) §4 holds the discard and writeout-retry findings; §5.5 and §7.4 here build on them.

## 0. How to read this card

### 0.1 Evidence tags

| Tag | Meaning here |
| --- | --- |
| `[TRM]` | Stated by the Rockchip RK3399 TRM (V1.3 part 1, or V1.1 part 3 chapter 1, "GPU"). |
| `[ARM-DOC]` | Stated by Arm's public article "The Mali GPU: An Abstract Machine, Part 3 - The Midgard Shader Core". |
| `[VERIFIED-HW]` | A probe of §8.1 on an owned board gives the documented result only if the fact holds, and its console record is kept. |
| `[COMMUNITY-RE]` | Publicly known interface fact without a probe that isolates it. "In use" means the shipping driver relies on it and renders correctly; that supports the value used, not every reading of the field. |
| `[PROVISIONAL]` | One weak source, or a reading not yet tested. Confirm before relying on it. |
| `[UNKNOWN]` | No source. Do not guess. |

### 0.2 Limits of the evidence

1. **Neither public vendor source gives an encoding or a GPU register offset.** The TRM gives the base address, clocks, block diagram and three interrupts, then ends. The Arm article describes the pipelines and says it cannot disclose the arithmetic pipeline's internals. Every offset and bit position below therefore rests on a probe or on `[COMMUNITY-RE]`.
2. **`T31..T48` are not independent proof.** These early bring-up probes are known only from notes written beside the driver; no console record of them was found. Facts that rest on them alone are tagged `[COMMUNITY-RE]` with the probe number. The probes of §8.1 have records, and they re-test most of the same encodings.
3. **The encodings in use were collected from the existing driver's behaviour and notes.** This card separates fact from expression for the Stage-B author. It does not claim that each `[COMMUNITY-RE]` fact was found independently.

---

## 1. Block, power and bring-up

| Fact | Value | Evidence |
| --- | --- | --- |
| Register base | `0xff9a_0000` | `[TRM]` |
| Units | 4 shader cores, 1 hierarchical tiler, 1 MMU, 1 job manager, 256 KiB L2, 1 core group | `[TRM]` |
| Buses | 32-bit APB for registers, 128-bit AXI for memory | `[TRM]` |
| Interrupts | three lines: GPU, job, MMU | `[TRM]` |
| Clock | `aclk_gpu`, set by `CRU_CLKSEL_CON13`; gates `CRU_CLKGATE_CON13` bit 0 and `CRU_CLKGATE_CON30` bits 8, 10, 11 | `[TRM]` |
| Identity | `GPU_ID` = `0x0860_2000`: product `[31:16]`, major `[15:12]`, minor `[11:4]`, status `[3:0]` | `[VERIFIED-HW]` value |
| Present masks | shader `0xf`, tiler `0x1`, L2 `0x1`, address spaces `0xff`, job slots `0x7` | `[VERIFIED-HW]` |
| Address widths | 48-bit GPU virtual, 40-bit physical (`MMU_FEATURES` `[7:0]`, `[15:8]`) | `[VERIFIED-HW]` |

**Bring-up order** `[COMMUNITY-RE]`, in use:

1. Mask and clear the GPU interrupts, write the soft-reset command, wait for `RESET_COMPLETED`.
2. Power L2, then the tiler, then the shader cores: write each `PRESENT` mask to its `PWRON` register and wait until `READY` shows the whole mask.
3. Apply §3 if its probe finds it necessary. A reset returns configuration registers to their reset values.
4. Program an address space (§2.4), clean and invalidate the caches, then unmask interrupts.

**Power-down:** stop all slots, clean and invalidate caches, detach the address space, soft-reset, then power off shader cores, tiler and L2 in that order, each until `PWRTRANS` and `READY` read 0.

---

## 2. Registers

Offsets are from `0xff9a_0000`; all registers are 32 bits. A `_LO` register has its `_HI` half at `+4`. All of §2 is `[COMMUNITY-RE]` and in use unless tagged otherwise.

### 2.1 GPU control

| Offset | Register | Offset | Register |
| --- | --- | --- | --- |
| `0x000` | `GPU_ID` | `0x03c` | `GPU_FAULTSTATUS` |
| `0x004` | `L2_FEATURES` | `0x040` | `GPU_FAULTADDRESS_LO` |
| `0x008` | `CORE_FEATURES` | `0x050` | `PWR_KEY` |
| `0x00c` | `TILER_FEATURES` | `0x054`, `0x058` | `PWR_OVERRIDE0`, `1` |
| `0x010` | `MEM_FEATURES` | `0x090` | `CYCLE_COUNT_LO` |
| `0x014` | `MMU_FEATURES` | `0x098` | `TIMESTAMP_LO` |
| `0x018` | `AS_PRESENT` | `0x0b0..0x0b8` | `TEXTURE_FEATURES_0..2` |
| `0x01c` | `JS_PRESENT` | `0x0c0..0x0c8` | `JS0..JS2_FEATURES` |
| `0x020` | `GPU_IRQ_RAWSTAT` | `0xf00` | `JM_CONFIG` |
| `0x024` | `GPU_IRQ_CLEAR` | `0xf04` | `SHADER_CONFIG` (§3) |
| `0x028` | `GPU_IRQ_MASK` | `0xf08` | `TILER_CONFIG` |
| `0x02c` | `GPU_IRQ_STATUS` | `0xf0c` | `L2_MMU_CONFIG` |
| `0x030` | `GPU_COMMAND` | | |
| `0x034` | `GPU_STATUS` | | |

| Power register (`_LO`) | Shader | Tiler | L2 |
| --- | --- | --- | --- |
| `PRESENT` | `0x100` | `0x110` | `0x120` |
| `READY` | `0x140` | `0x150` | `0x160` |
| `PWRON` | `0x180` | `0x190` | `0x1a0` |
| `PWROFF` | `0x1c0` | `0x1d0` | `0x1e0` |
| `PWRTRANS` | `0x200` | `0x210` | `0x220` |
| `PWRACTIVE` | `0x240` | `0x250` | `0x260` |

- **`GPU_IRQ_*` bits:** 0 GPU fault, 7 multiple faults, 8 reset completed, 9 one power change, 10 all power changes done, 16 counter sample done, 17 cache clean done.
- **`GPU_COMMAND`:** 0 none, 1 soft reset, 2 hard reset, 3 clear counters, 4 sample counters, 5 start cycle counter, 6 stop cycle counter, 7 clean caches, 8 clean and invalidate caches.
- **`GPU_STATUS` bits:** 0 GPU active, 1 power transition active, 2 page fault, 4 counters active, 8 cycle counter active.

### 2.2 Job control and slots

| Offset | Register | Slot offset | Register |
| --- | --- | --- | --- |
| `0x1000` | `JOB_IRQ_RAWSTAT` | `+0x00` | `JS_HEAD_LO` |
| `0x1004` | `JOB_IRQ_CLEAR` | `+0x08` | `JS_TAIL_LO` |
| `0x1008` | `JOB_IRQ_MASK` | `+0x10` | `JS_AFFINITY_LO` |
| `0x100c` | `JOB_IRQ_STATUS` | `+0x18` | `JS_CONFIG` |
| `0x1010` | `JOB_IRQ_JS_STATE` | `+0x20` | `JS_COMMAND` |
| `0x1014` | `JOB_IRQ_THROTTLE` | `+0x24` | `JS_STATUS` |
| | | `+0x40` | `JS_HEAD_NEXT_LO` |
| | | `+0x50` | `JS_AFFINITY_NEXT_LO` |
| | | `+0x58` | `JS_CONFIG_NEXT` |
| | | `+0x60` | `JS_COMMAND_NEXT` |

- Slot `n` (`0..=2`) is at `0x1800 + n * 0x80`. Slot 0 runs fragment jobs, slot 1 vertex and tiler jobs, slot 2 compute and write-value jobs.
- `JOB_IRQ_*`: bit `n` is "slot n done", bit `16 + n` is "slot n failed".
- `JS_COMMAND`: 0 none, 1 start, 2 soft stop, 3 hard stop. 4 and 5 stop only a chain whose chain flag is 0; 6 and 7 only one whose flag is 1.
- `JS_CONFIG`: `[3:0]` address space, `[9:8]` cache action at start, bit 10 chain flag, `[13:12]` cache action at end, `[19:16]` thread priority, bit 24 disables descriptor write-back. Cache actions: 0 none, 1 clean, 2 invalidate, 3 both.

**Start a chain:** clear the slot's done and failed bits; write head address (non-zero, 64-byte aligned), affinity (the shader-present mask) and configuration to the `NEXT` registers; then write 1 to `JS_COMMAND_NEXT`. Observed end to end by `WRITE_VALUE` (§8.1) `[VERIFIED-HW]`.

**Finish:** wait for done, failed, or an MMU interrupt for the address space. A page fault stalls the slot: detach the address space first, then hard-stop, clear the latched interrupts and re-attach.

### 2.3 Status codes

`JS_STATUS` `[7:0]` and the first word of a job header use the same codes.

| Code | Meaning | Code | Meaning |
| --- | --- | --- | --- |
| `0x00` | not started | `0x51` | invalid instruction encoding |
| `0x01` | done | `0x52` | instruction type mismatch |
| `0x02` | interrupted | `0x53` | instruction operand fault |
| `0x03` | stopped | `0x54` | thread storage fault |
| `0x04` | terminated | `0x55` | barrier fault |
| `0x08` | active | `0x56` | alignment fault |
| `0x40` | job configuration fault | `0x58` | invalid data |
| `0x41` | job power fault | `0x59` | tile range fault |
| `0x42` | job read fault | `0x5a` | address range fault |
| `0x43` | job write fault | `0x60` | out of memory |
| `0x44` | job affinity fault | `0xc0..0xc3` | translation fault, level 0..3 |
| `0x48` | job bus fault | `0xc8..0xcb` | permission fault, level 0..3 |
| `0x50` | invalid program counter | `0xd0..0xd3`, `0xd8..0xdb`, `0xe0..0xe3` | table bus, access flag, address size fault |

### 2.4 MMU

| Offset | Register | Space offset | Register |
| --- | --- | --- | --- |
| `0x2000` | `MMU_IRQ_RAWSTAT` | `+0x00` | `AS_TRANSTAB_LO` |
| `0x2004` | `MMU_IRQ_CLEAR` | `+0x08` | `AS_MEMATTR_LO` |
| `0x2008` | `MMU_IRQ_MASK` | `+0x10` | `AS_LOCKADDR_LO` |
| `0x200c` | `MMU_IRQ_STATUS` | `+0x18` | `AS_COMMAND` |
| | | `+0x1c` | `AS_FAULTSTATUS` |
| | | `+0x20` | `AS_FAULTADDRESS_LO` |
| | | `+0x28` | `AS_STATUS` (bit 0 = busy) |

- Space `n` (`0..=7`) is at `0x2400 + n * 0x40`. In `MMU_IRQ_*`, bit `n` is a page fault and bit `16 + n` a bus error of space `n`.
- `AS_COMMAND`: 0 none, 1 update, 2 lock, 3 unlock, 4 flush page tables, 5 flush page tables and memory. Wait for `AS_STATUS` bit 0 = 0 before and after each.
- `AS_TRANSTAB`: `[1:0]` mode (0 unmapped, 2 identity, 3 table), bit 2 inner-cacheable walks, bit 4 outer-shareable walks, `[47:12]` root table.
- `AS_MEMATTR`: eight attribute bytes chosen by the page's index. In use: `0x44` non-cacheable, `0x88` write-back.
- `AS_LOCKADDR`: `[5:0]` = `log2(bytes) - 1`, at least 11 (4 KiB); the rest is the region base aligned to its size.
- **Tables:** four levels of 512 eight-byte entries over 4 KiB pages. Bits `[1:0]` are the entry type and `[47:12]` the physical address. Levels 0 to 2 use type 3 (next table). A level-3 page uses type **1**; type 3 there gives fault `0xc3`. A page also holds `[4:2]` attribute index, bit 6 read enable, bit 7 write enable, `[9:8]` shareability (0 none, 2 outer, 3 inner), bit 10 access flag and bit 54 execute-never.
- The write-value probe crosses all four levels `[VERIFIED-HW]`.

---

## 3. `SHADER_CONFIG` (`0x0F04`) bit 16 `[PROVISIONAL]`

**What is known.** The register offset, and the claim that bit 16 relaxes type checking between load/store instructions and attribute formats, come from community knowledge only `[PROVISIONAL]`. The current driver sets bit 16 after every reset. No record was found of the register's reset value, of the bit reading back as written, or of a render with the bit clear. **Whether the write is needed is `[UNKNOWN]`.**

**Until the probe below has run, Stage B keeps the observable behaviour (bit 16 set) and marks it `[PROVISIONAL]`.**

### 3.1 Render probe on the owned DHO924S (not yet run)

**Question:** does any draw differ between bit 16 clear and set?

**Method**

1. Use the 64x64 quad harness with centre-pixel readback, one GPU owner, and no other jobs. Hold the scope for the run.
2. After each soft reset and power-up, read and log `SHADER_CONFIG` before any write.
3. Run A: write the logged value with bit 16 **clear**. Run B: the same value with bit 16 **set**. Change no other bit. Read back and log each.
4. Order the runs A, B, B, A, with a soft reset before each, so drift and leftover state cannot pass for an effect.
5. In each run draw the whole set below. Clear to a different colour per draw, so that a missing draw is told from a wrong one. Log pixel, `JS_STATUS`, the header status of every job, and `AS_FAULTSTATUS`.

**Attribute set.** Each row is one draw whose pixel is the loaded value.

| Path | Formats (§5.6) | Why |
| --- | --- | --- |
| Vertex load `0x94` | 32-bit float, 1 to 4 lanes | matching type: the control |
| Vertex load `0x94` | 8-bit unorm, 4 lanes; 16-bit float, 2 and 4 lanes | conversion on load |
| Vertex load `0x94` | 32-bit uint, 1, 2 and 4 lanes, moved as raw bits | type mismatch: the case the bit is said to govern |
| Varying store `0xd4`, load `0x98` | 32-bit float; 16-bit float; 32-bit uint, flat | the same three cases for varyings |
| Varying store `0xd5`, load `0x99` | 16-bit float | 16-bit operations |
| Per-instance and modulus buffers | 32-bit float and 32-bit uint | the addressing modes in use |

**Decision**

| Result | Action |
| --- | --- |
| The register does not hold bit 16 | Delete the write; record the readback `[VERIFIED-HW]`. |
| A and B agree in every draw and status, and both are correct | **Delete the write.** Record the covered formats. |
| Any draw or status differs, the same way in both pairs | Keep the write. Record the exact format and operation `[VERIFIED-HW]` and implement it afresh from this section. |
| Runs of the same kind disagree | No conclusion. Fix the harness and repeat. |

"Agree" holds only for the formats drawn. A format added later needs its own A/B run.

---

## 4. Job descriptors

Little-endian, 64-byte aligned. A chain is a list of jobs linked by `next`, run on one slot. All of §4 is `[COMMUNITY-RE]` and in use unless tagged; the probes of §8.1 draw through these structures, so the values in use are accepted by the hardware.

### 4.1 Header (32 bytes)

| Offset | Bits | Field |
| --- | --- | --- |
| `0x00` | 32 | status, written by the GPU (§2.3) |
| `0x04` | 32 | first incomplete task |
| `0x08` | 64 | fault address |
| `0x10` | `[0]` | 1 = 64-bit descriptor |
| | `[7:1]` | job type |
| | `[8]` | barrier |
| | `[9]` | invalidate cache |
| | `[11]` | suppress prefetch `[PROVISIONAL]` |
| | `[12]` | enable texture pipeline; set on every tiler job, as derivatives need it too `[PROVISIONAL]` |
| `0x12` | 16 | job index, from 1 |
| `0x14`, `0x16` | 16 each | indices of two jobs to wait for; 0 = none |
| `0x18` | 64 | address of the next job; 0 = end |

**Job types:** 1 null, 2 write value, 3 cache flush, 4 compute, 5 vertex, 6 geometry, 7 tiler, 8 fused, 9 fragment.

### 4.2 Write-value job (64 bytes)

After the header: `0x20` target address (64), `0x28` kind (32), `0x30` immediate (64). Kinds: 1 cycle counter, 2 timestamp, 3 zero, 4 to 7 immediate of 8, 16, 32, 64 bits. **Kind 3 writes 64 zero bits** `[VERIFIED-HW]`.

### 4.3 Fragment job (64 bytes)

- `0x20` and `0x24`: first and last tile, inclusive; x in `[11:0]`, y in `[27:16]`, in 16x16-pixel tiles.
- `0x28`: framebuffer descriptor address with tags: bit 0 = multi-target form (§4.6), bit 1 = depth/stencil extension present, `[4:2]` = colour targets - 1.

### 4.4 Vertex and tiler jobs (192 bytes)

One vertex job and one tiler job make a draw. The tiler job waits for its vertex job, and for the previous tiler job to keep draw order. Offsets are from the start of the job.

| Offset | Bits | Field |
| --- | --- | --- |
| `0x20` | 32 | invocations: `(vertices - 1) \| ((instances - 1) << s)` |
| `0x24` | `[27:22]` | `s` if there is more than one instance, else 32 |
| | `[31:28]` | 2 |
| | rest | 0 |
| `0x28` | `[3:0]` | primitive: 0 none (vertex job), 1 points, 2 lines, 4 line strip, 6 line loop, 8 triangles, `0xa` strip, `0xc` fan |
| | `[10:8]` | index type: 0 none, 1 u8, 2 u16, 3 u32 |
| | `[31:26]` | task split: 5 for vertex, 6 for tiler |
| `0x2c` | 32 | signed index bias |
| `0x34` | 32 | index count - 1 (tiler job) |
| `0x38` | 64 | index buffer |
| `0x40` | 32 | draw flags, below |
| `0x44` | 32 | first vertex |
| `0x50` | 64 | position varying buffer |
| `0x58` | 64 | uniform buffer table (§5.4) |
| `0x60` | 64 | table of texture descriptor addresses |
| `0x68` | 64 | sampler descriptors, contiguous |
| `0x70` | 64 | push uniforms |
| `0x78` | 64 | renderer state (§5.5) |
| `0x80` | 64 | attribute buffers; **on a tiler job: the varying buffers** |
| `0x88` | 64 | attribute descriptors; **on a tiler job: the varying descriptors** |
| `0x90`, `0x98` | 64 | varying buffers, varying descriptors |
| `0xa0` | 64 | viewport |
| `0xa8` | 64 | occlusion counter |
| `0xb0` | 64 | vertex job: thread storage descriptor; tiler job: tagged framebuffer address |
| `0xb8` | 32 | primitive size (float) |

- `s = ceil(log2(vertices))`. An instance occupies `1 << s` vertex ids, so a buffer of per-vertex varyings needs `instances << s` records. This power-of-two stride is the only one this card defines.
- **The tiler job's vertex count must cover the highest index, not only the index count.** A triangle that names a vertex beyond it is dropped without a fault. Observed as a missing strip in an owned board's 3D view.
- **Draw flags:** bit 0 position has four components, bit 1 draw descriptor is 64-bit, bit 2 texture descriptor is 64-bit, bit 5 front face is counter-clockwise, bit 6 cull front, bit 7 cull back; for instanced draws `[20:16]` and `[28:24]` both hold `s`. Bits 0 to 2 are always set.

### 4.5 Thread storage descriptor (64 bytes)

Word 1 = `0x1f`; all else 0 when the shader uses no stack or shared memory.

### 4.6 Multi-target framebuffer descriptor (128 bytes, then 64 per target)

| Offset | Bits | Field |
| --- | --- | --- |
| `0x04` | 32 | `0x1f` |
| `0x08` | 64 | thread storage descriptor |
| `0x10` | 64 | sample positions: 64 bytes, all `0x88` for one centred sample |
| `0x18` | 64 | shared memory base, 0 |
| `0x20`, `0x22` | 16 | width - 1, height - 1 |
| `0x24`, `0x26` | 16 | first x, first y |
| `0x28`, `0x2a` | 16 | width - 1, height - 1 again |
| `0x2c` | `[18:0]` | `0x1000`, meaning `[UNKNOWN]` |
| | `[20:19]` | targets - 1 |
| | `[21]` | depth/stencil extension present |
| | `[26:24]` | targets |
| `0x30` | `[7:0]` | clear stencil |
| | `[31:8]` | `0x100`, meaning `[UNKNOWN]` |
| `0x34` | 32 | clear depth (float) |
| `0x38` | 32 | polygon list size in bytes, header included |
| `0x3c` | 16 | bin levels: bit `i` = bins of `16 << i` pixels, 8 levels; `0x1000` = no geometry |
| `0x3e` | 16 | 0 |
| `0x40`, `0x48` | 64 | polygon list header, polygon list body |
| `0x50`, `0x58` | 64 | tiler heap start, end |
| `0x60` | 8 x 32 | level weights, 0 |

- **Polygon list:** with `b` bins over all enabled levels (each level halves the tile counts, rounded up), use a header of `8 * b + 512` bytes rounded up to 4 KiB and a body of `512 * (b + 1)`. Clear the header before each frame. `[PROVISIONAL]`: 4844 bins drew with a 4 MiB body and 9749 bins ended in fault `0x58`, which fits 512 bytes per bin.

**Colour target (64 bytes)**

| Offset | Bits | Field |
| --- | --- | --- |
| `0x00` | 32 | `0x0400_0000`, meaning `[UNKNOWN]` |
| `0x04` | `[2:0]` | 1 = write back |
| | `[4:3]` | channels - 1 |
| | `[8:5]` | 0 = 8 bits per channel |
| | `[11:10]` | 2 = linear layout |
| | `[27:16]` | channel swizzle (§5.6) |
| | `[31]` | 1 = write clean tiles too (set with a clear), 0 = preserve |
| `0x20` | 64 | buffer address |
| `0x28` | 32 | row stride in bytes, a multiple of 16 |
| `0x2c` | 32 | layer stride |
| `0x30` | 4 x 32 | clear colour, packed in the target's memory channel order, repeated |

Linear BGRA8888 with a clear is `0x860a_0819` at `0x04`. The §8.1 probes read their pixels and clear colours from such a target `[VERIFIED-HW]`.

---

## 5. Resource descriptors

`[COMMUNITY-RE]` and in use unless tagged.

### 5.1 Attribute and varying buffer (16 bytes)

| Bits | Field |
| --- | --- |
| `[5:0]` | mode: 1 linear, 2 divide by `1 << shift`, 3 modulo `1 << shift`, 4 divide by any number, 5 linear 3D |
| `[55:6]` | address; must be 64-byte aligned |
| `[60:56]` | shift |
| `[63:61]` | extra flags, 0 |
| `[95:64]` | stride in bytes |
| `[127:96]` | size in bytes |

- Mode 2 steps per instance (`id >> shift`); mode 3 repeats per-vertex data for each instance (`id % (1 << shift)`). An early probe is noted for both, without a record. Modes 4 and 5 are unused: their extra fields are `[UNKNOWN]`.

### 5.2 Attribute and varying descriptor (8 bytes)

| Bits | Field |
| --- | --- |
| `[8:0]` | buffer index |
| `[9]` | 1 = byte offset is used |
| `[21:10]` | channel swizzle |
| `[29:22]` | format |
| `[63:32]` | byte offset in the record |

- Varying slot 0 is the position: four 32-bit floats, stride 16, in buffer 0. Slots 1 and up are generic varyings, in buffer 1.
- Offsets 4, 8, 12 and 20 work for four-lane 32-bit float varyings `[VERIFIED-HW]`: a record needs only 4-byte alignment.

### 5.3 Viewport (32 bytes)

Six floats: minimum x, minimum y, maximum x, maximum y, minimum z, maximum z. Then four 16-bit scissor bounds: minimum x, minimum y, maximum x, maximum y, the maxima inclusive.

### 5.4 Uniform buffer entry (8 bytes)

`[11:0]` = 16-byte units - 1 (so at most 64 KiB); `[63:12]` = address / 16.

### 5.5 Renderer state (64 bytes, then 16 per colour target)

| Offset | Bits | Field |
| --- | --- | --- |
| `0x00` | `[3:0]` | tag of the shader's first bundle (§6.1) |
| | `[63:4]` | shader address / 16 |
| `0x08`, `0x0a` | 16 | sampler count, texture count |
| `0x0c`, `0x0e` | 16 | attribute count, varying count. On a fragment shader both hold the varying count |
| `0x10` | `[7:0]` | uniform buffer count |
| | `[9:8]` | depth source, 0 |
| | `[15:10]` | fragment properties: see [rigol-dho900.md](rigol-dho900.md) §4 |
| | `[20:16]` | work registers used, at least 1 |
| | `[25:21]` | push uniform registers used |
| `0x14`, `0x18`, `0x1c` | float | depth bias units, slope factor, clamp |
| `0x20` | `[15:0]` | sample mask |
| | `[26:24]` | depth compare, below |
| `0x24` | `[15:0]` | stencil write masks, front and back |
| | `[23:21]` | alpha test compare: 7 = always |
| `0x28`, `0x2c` | `[15:8]`, `[18:16]` | stencil front, back: read mask, compare |
| `0x40` | | first colour target's blend |

- Compare codes: 0 never, 1 less, 2 equal, 3 less or equal, 4 greater, 5 not equal, 6 greater or equal, 7 always.
- **Fragment properties:** a shader without discard sets bits 10 and 15. A shader with discard, with no depth buffer attached, sets bit 14 alone, and its writeout must branch to itself (§7.4) `[VERIFIED-HW]`.

**Blend (16 bytes):** `0x00` bit 0 = read the destination, bit 1 = blend shader, bit 9 = fixed function; `0x08` = equation; `0x0c` = constant (float).

Equation: `[11:0]` RGB, `[23:12]` alpha, `[31:28]` channel write mask. Each half computes `A + B * C`. The words in use:

| Blend | `[23:0]` |
| --- | --- |
| replace | `0x12_2122` |
| premultiplied alpha | `0xd3_2d32` |
| straight alpha | `0xd3_2503` |
| add | `0x93_2932` |

The field split inside each 12-bit half is `[PROVISIONAL]`. Use these words; do not derive new ones without a probe.

### 5.6 Formats and swizzles

**Swizzle:** 12 bits, 3 per output channel, red first: 0 R, 1 G, 2 B, 3 A, 4 zero, 5 one. RGBA = `0x688`, BGRA = `0x60a`, BGR with alpha 1 = `0xa0a`.

**Format:** 8 bits: `(type << 5) | ((channels - 1) << 3) | size`.

| Format | 1 | 2 | 3 | 4 channels | Evidence |
| --- | --- | --- | --- | --- | --- |
| 8-bit unorm (type 5, size 3) | `0xa3` | `0xab` | — | `0xbb` | in use |
| 32-bit uint (type 4, size 5) | `0x85` | `0x8d` | — | `0x9d` | in use |
| 32-bit float (type 5, size 7) | `0xa7` | `0xaf` | `0xb7` | `0xbf` | 1 and 4 channels `[VERIFIED-HW]` as varyings |
| 16-bit float (type 6, size 7) | `0xc7` | `0xcf` | `0xd7` | `0xdf` | 2 and 4 channels `[VERIFIED-HW]` as varyings |

`0xae` and `0xbe` are **not** 16-bit float: varyings declared with them drew nothing `[VERIFIED-HW]`.

### 5.7 Linear 2D texture (48 bytes)

| Offset | Bits | Field |
| --- | --- | --- |
| `0x00`, `0x02` | 16 | width - 1, height - 1 |
| `0x04`, `0x06` | 16 | depth - 1, array size - 1 |
| `0x08` | `[11:0]` | format swizzle |
| | `[19:12]` | format |
| | `[20]` | sRGB |
| | `[21]` | 0 |
| | `[23:22]` | 2 = 2D |
| | `[27:24]` | layout: 1 tiled, 2 linear, 12 compressed |
| | `[29:28]` | 3 = 64-bit address with strides |
| `0x0c` | `[31:24]` | mip levels - 1 |
| `0x10` | `[11:0]` | view swizzle; `0x688` when the format swizzle does the work |
| `0x20` | 64 | texel address |
| `0x28`, `0x2c` | 32 | row stride, surface stride in bytes |

### 5.8 Sampler (32 bytes)

| Offset | Bits | Field |
| --- | --- | --- |
| `0x00` | `[0]`, `[1]` | 1 = nearest when magnifying, minifying; 0 = linear |
| | `[4:3]` | mip mode, 0 = nearest |
| | `[5]` | 1 = normalized coordinates |
| `0x02`, `0x04`, `0x06` | 16 | level bias, minimum, maximum; all 0 in use |
| `0x08` | `[3:0]`, `[7:4]`, `[11:8]` | wrap s, t, r: 8 repeat, 9 clamp to edge, `0xb` clamp to border, `0xc` mirrored repeat |
| | `[15]` | seamless cube |
| `0x10` | 4 x float | border colour |

---

## 6. Shader core and program structure

- A core has three kinds of pipeline: arithmetic, load/store (which also fetches varyings) and texture. Arithmetic units work on 128-bit registers, seen as 4 x FP32, 8 x FP16 and other widths `[ARM-DOC]`.
- Programs are sequences of **bundles** of one to four 16-byte words, little-endian, each run by one pipeline `[VERIFIED-HW]`.

### 6.1 Tags and chaining `[VERIFIED-HW]` for `0x1`, `0x5`, `0x8`, `0x9`, `0xd`

Bits `[3:0]` of a bundle are its own tag and `[7:4]` the tag of the bundle that follows it in memory. The last bundle names tag 1. The first bundle's tag goes in the renderer state (§5.5).

| Tag | Bundle | Words |
| --- | --- | --- |
| `0x1` | end of program (only as a next tag) | 0 |
| `0x2` | texture, vertex shader | 1 |
| `0x3` | texture, fragment shader | 1 |
| `0x4` | texture with barrier | 1 |
| `0x5` | load/store | 1 |
| `0x8..0xb` | arithmetic | 1 to 4 |
| `0xc..0xf` | arithmetic with colour writeout | 1 to 4 |

### 6.2 Registers

| Register | Role | Evidence |
| --- | --- | --- |
| `r0..r15` | work | `[VERIFIED-HW]` for `r0..r4` |
| `r16..r23` | push uniforms, highest first: vector `u` is `r(23 - u)` | `[COMMUNITY-RE]`, in use |
| `r24` | result of the vector multiplier, readable by the vector adder in the same bundle; as an unused source, "no register" | `[VERIFIED-HW]` |
| `r25` | the same for the scalar multiplier | `[COMMUNITY-RE]`, unused |
| `r26` | as an arithmetic source: the bundle's constant. As a store source: first store register | constant `[VERIFIED-HW]` |
| `r27` | second store register | `[VERIFIED-HW]` as store source |
| `r28`, `r29` | texture coordinate in, texel out | `[COMMUNITY-RE]`, in use |
| `r31` | branch condition | `[VERIFIED-HW]` |

- **`r27` lasts one bundle.** Write all lanes to be stored in the bundle just before the store. Reading `r27` from an arithmetic unit gives fault `0x53`. `[COMMUNITY-RE]` (`T31`, `T34`)
- The work register count includes the highest register used, plus one. Fewer registers allow more threads `[COMMUNITY-RE]`.

---

## 7. Instruction words

### 7.1 Arithmetic bundle

The bundle is packed in this order, then padded with zeros to a whole number of words. The constant, if any, is the last word. `[VERIFIED-HW]` for the vector multiplier, vector adder, extended branch and constant.

1. 32-bit control word;
2. one 16-bit register word per unit present, in unit order;
3. one body per unit present, in the same order;
4. the 48-bit branch, if present;
5. the 16-byte constant, if any source is `r26`.

**All register words come before any body.**

| Control bits | Meaning | Evidence |
| --- | --- | --- |
| `[3:0]`, `[7:4]` | tag, next tag | `[VERIFIED-HW]` |
| 17 | vector multiplier | `[VERIFIED-HW]` |
| 19 | scalar adder | `[COMMUNITY-RE]`, unused |
| 21 | vector adder | `[VERIFIED-HW]` |
| 23 | scalar multiplier | `[COMMUNITY-RE]`, unused |
| 25 | lookup unit (reciprocal, roots, exponent, sine) | `[COMMUNITY-RE]`, in use |
| 26 | short branch | `[COMMUNITY-RE]`, unused |
| 27 | extended branch | `[VERIFIED-HW]` |

Unit order is the order of these bits. The scalar units' bodies and the short branch are `[UNKNOWN]` here: do not emit them.

**Register word:** `[4:0]` source 1, `[9:5]` source 2, `[14:10]` destination, bit 15 = 0 `[VERIFIED-HW]`. Bit 15 = 1 is `[UNKNOWN]`.

**Vector body (48 bits)** `[VERIFIED-HW]`

| Bits | Field |
| --- | --- |
| `[7:0]` | operation |
| `[9:8]` | lane width: 1 = 16-bit, 2 = 32-bit (0 = 8-bit, 3 = 64-bit: `[COMMUNITY-RE]`, unused) |
| `[22:10]` | source 1 |
| `[35:23]` | source 2 |
| `[37:36]` | narrowing: 0 = to the low half, 1 = to the high half, 2 = none |
| `[39:38]` | output modifier |
| `[47:40]` | write mask |

**Source (13 bits)** `[VERIFIED-HW]`

| Bit | 32-bit operation | 16-bit operation |
| --- | --- | --- |
| 0 | absolute value | absolute value |
| 1 | negate | negate |
| 2 | when widening: 0 = low half, 1 = high half | the low half feeds both halves |
| 3 | 0 | the high half feeds both halves |
| 4 | widen four 16-bit floats to 32 bits | 0 |
| `[12:5]` | swizzle, 2 bits per lane, lane 0 lowest | the same, within each half |

Bits 2 and 3 must not both be set.

**Write mask** `[VERIFIED-HW]`: two bits per lane in 32-bit operations (`0x03` = x ... `0xc0` = w), also when narrowing; one bit per lane in 16-bit operations.

**Output modifier:** float results: 0 none, 1 clamp to at least 0, 2 clamp to -1..1, 3 clamp to 0..1. Integer results, comparisons included, use 2, which keeps the low bits. Values 0, 3, and 2 for integers are `[VERIFIED-HW]`; the others `[COMMUNITY-RE]`.

**Narrowing** applies to 32-bit float operations on the vector units, never to the lookup unit.

### 7.2 Arithmetic operations

`✓` = `[VERIFIED-HW]` in the width given. The rest are `[COMMUNITY-RE]`. "In use" means that shipping shaders may emit it.

| Code | Operation | Unit | Status |
| --- | --- | --- | --- |
| `0x10` | float add | adder | ✓ 16, 32 |
| `0x14` | float multiply | multiplier | ✓ 16 |
| `0x28`, `0x2c` | float minimum, maximum | adder | in use |
| `0x30` | float move, from **source 2** | multiplier | ✓ 16, 32 |
| `0x34..0x37` | round to nearest, truncate, floor, ceiling | adder | in use |
| `0x40`, `0x46` | integer add, subtract | adder | in use |
| `0x58` | integer multiply | multiplier | in use |
| `0x60..0x63` | minimum signed, unsigned; maximum signed, unsigned | adder | in use |
| `0x68`, `0x69`, `0x6e` | shift right signed, right unsigned, left | adder | in use |
| `0x70`, `0x71` | and, or | adder | ✓ 16 |
| `0x72` | not-and: `~(a & b)` | adder | ✓ 16, with both sources equal |
| `0x76` | exclusive or | adder | in use |
| `0x7b` | integer move, from **source 2** | adder | in use |
| `0x80..0x83` | float equal, not equal, less, less or equal | adder | ✓ 32 for `0x82` |
| `0x99`, `0x9d` | float to signed, to unsigned | adder | in use |
| `0xa0..0xa5` | integer equal; not equal; less unsigned; less or equal unsigned; less signed; less or equal signed | adder | ✓ 32 for `0xa1` |
| `0xb8`, `0xbc` | signed to float, unsigned to float | adder | in use |
| `0xc1`, `0xc5` | integer select, float select | adder | not used; select with and/or instead |
| `0xf0`, `0xf2`, `0xf3` | reciprocal, reciprocal square root, square root | lookup | in use |
| `0xf4`, `0xf5` | base-2 exponent, base-2 logarithm | lookup | in use |
| `0xf6`, `0xf7` | sine, cosine | lookup | in use; argument scaling `[UNKNOWN]` here, probe it |

- A true comparison gives all ones, a false one zero `[VERIFIED-HW]`.
- One-source operations other than the two moves read source 1.
- The lookup unit takes 32-bit lanes only.

### 7.3 Load/store bundle

`[3:0]` = 5, `[7:4]` = next tag, `[67:8]` = first operation, `[127:68]` = second operation. A lone operation is paired with a no-op, `0x03` in an otherwise zero word `[VERIFIED-HW]`. An all-zero operation gives fault `0x51` `[COMMUNITY-RE]` (`T30`).

| Code | Operation | Evidence |
| --- | --- | --- |
| `0x03` | no-op | `[VERIFIED-HW]` |
| `0x94` | load attribute, 32-bit lanes | `[VERIFIED-HW]` |
| `0x98`, `0x99` | load varying, 32-bit lanes; 16-bit lanes | `[VERIFIED-HW]` |
| `0x9c` | load window position | `[PROVISIONAL]`, unused; load varying slot 0 instead |
| `0xb0` | load 16 bytes from a uniform buffer | `[COMMUNITY-RE]`, in use |
| `0xd4`, `0xd5` | store varying, 32-bit lanes; 16-bit lanes | `[VERIFIED-HW]` |

**Operation word (60 bits)**

| Bits | Attributes and varyings | Uniform buffer load |
| --- | --- | --- |
| `[7:0]` | operation | operation |
| `[12:8]` | register; for a store: 0 = `r26`, 1 = `r27` | register |
| `[16:13]` | mask, one bit per 32-bit lane | mask |
| `[24:17]` | swizzle of 32-bit lanes | swizzle |
| `[29:27]` | 7 = no register | `[32:25]` = buffer index |
| `[32:31]` | 2 = varying table, 0 = attribute table | (part of the index) |
| `[37:35]` | 7 = no register | 7 = no register |
| `[50:42]` | varying load: interpolation | `[59:44]` = byte offset |
| `[58:51]` | slot | (part of the offset) |

- The attribute and varying column is `[VERIFIED-HW]` for the values in the table; the uniform column is `[COMMUNITY-RE]`, in use. Bits not listed are 0.
- **Interpolation:** perspective `0x50`, flat `0x58`, linear in screen space `0x40`. Perspective and flat load the right values `[VERIFIED-HW]`, but the probes do not separate perspective from screen-linear.
- **The mask counts 32-bit lanes in the 16-bit operations too** `[VERIFIED-HW]`: mask `0x3` stores all four 16-bit floats of a half register. (`0xf` also passed, in a record with room for 16 bytes.) To load them into the high half of a register use mask `0xc` with swizzle `0x44`.
- **Window position:** load varying slot 0 with screen-linear interpolation `[COMMUNITY-RE]`, in use.

### 7.4 Extended branch (48 bits)

| Bits | Field |
| --- | --- |
| `[2:0]` | 2 = jump, 4 = discard, 7 = colour writeout |
| `[6:3]` | tag of the target bundle |
| `[8:7]` | 0 |
| `[31:9]` | signed distance in 16-byte words **from the end of this bundle** |
| `[47:32]` | condition |

- **Condition:** `0xffff` always, `0x0001` if the condition is false: both `[VERIFIED-HW]`. "If true" is `0xfffe` `[PROVISIONAL]`; no probe uses it, so invert the comparison and use `0x0001`. The values fit a 16-entry truth table indexed by the four lanes of `r31`, a reading that is also `[PROVISIONAL]`.
- **Setting the condition:** the vector adder writes a comparison to **all four** lanes of `r31` in the same bundle as the branch `[VERIFIED-HW]`.
- **Discard:** target tag 0, distance field 2, which is part of the encoding `[VERIFIED-HW]`. The program goes on to its next bundle.
- **Colour writeout:** the bundle has a writeout tag (`0xc..0xf`), writes the colour to `r0` with mask **`0xbf`**, and ends the program. Its branch targets **its own first word**: own tag, distance `-(words)`. The hardware takes that branch to retry when the tile buffer is not ready, so the bundle runs again and must not read `r0` `[VERIFIED-HW]`. Why bit 6 of the mask is clear is `[UNKNOWN]`; `0xff` was not tested in a recorded probe.
- `r0` holds the colour in the target's memory channel order: swizzle to BGRA for a BGRA target `[VERIFIED-HW]`.

### 7.5 Texture bundle (one word) `[COMMUNITY-RE]`

In use for 2D samples in both stages and for derivatives. No recorded probe checks a texel value or a derivative.

| Bits | Field |
| --- | --- |
| `[3:0]`, `[7:4]` | tag (3 fragment, 2 vertex), next tag |
| `[11:8]` | operation: 1 sample, 2 sample with gradient, 4 fetch texel, 13 derivative |
| `[15:12]` | mode: 1 colour, 5 depth compare; for derivatives 0 = x, 1 = y |
| `[17:16]` | 3 = no partial execution |
| `[19:18]` | 2 = 2D |
| `[24]` | 1 = 32-bit coordinate |
| `[25]` | coordinate register: 0 = `r28`, 1 = `r29` |
| `[34:27]` | coordinate swizzle |
| `[37]` | 1 = 32-bit result |
| `[39:38]` | 1 = float result |
| `[40]` | result register: 0 = `r28`, 1 = `r29` |
| `[45:42]` | result mask |
| `[55:48]` | result swizzle |
| `[111:96]`, `[127:112]` | sampler index, texture index |

- Bits `[15:8]` in use: `0x11` sample, `0x0d` x derivative, `0x1d` y derivative.
- **`0x12`, `0x14` and `0x51` (gradient, fetch, depth compare) are `[PROVISIONAL]`.** Their operand layout is `[UNKNOWN]`. A fetch is not a gradient sample. Do not lower to them without a probe.
- With single-level textures, a vertex-stage or level-0 sample is a plain `0x11` with no level operand.

### 7.6 Reference words

Computed from the layouts above, as check values for an encoder.

| Word | Value |
| --- | --- |
| Always, writeout from a 2-word bundle: operation 7, tag `0xd`, distance -2 | `0xffff_ffff_fc6f` |
| Discard, always | `0xffff_0000_0404` |
| Jump over one word to a bundle of tag 8, if false | `0x0001_0000_0242` |
| Register word: destination `r0`, sources `r24`, `r3` | `0x0078` |
| Vector body: 32-bit float move, RGBA to BGRA, mask `0xbf` | `0xbf2c_6072_0230` |

The last value is `0x30 | 2 << 8 | 0xe4 << 15 | 0xc6 << 28 | 2 << 36 | 0xbf << 40`: operation, lane width, source 1 swizzle xyzw, source 2 swizzle zyxw, no narrowing, mask.

---

## 8. Evidence and open points

### 8.1 Recorded probes on the owned DHO924S

Each quad probe draws a 64x64 quad to linear BGRA8888 and reads back the centre pixel, allowing a difference of 1 per channel. Two results are left out because the readback timed out in the harness: `T_CLIP_CONTROL`, and one later repeat of `T_F16_ALU_A`, which had passed before.

| Probe | What a pass shows | Result |
| --- | --- | --- |
| `WRITE_VALUE` | slot 2 start and completion, header, write-value kind 3, four-level walk | pass |
| `T_F16_ALU_A` | constants, 16-bit add and multiply, forwarding through `r24`, half replication, clamp to 0..1 | pass |
| `T_F16_ALU_B` | one-lane 16-bit masks, absolute, negate, and/or/not-and, 32-bit less-than | pass |
| `T_F16_MIXED_LO`, `_HI` | narrowing to each half with 2-bit masks, widening from each half | pass |
| `T_F16_VARY_FMT` | formats `0xdf` and `0xcf` through 32-bit varying operations | pass; `0xbe` and `0xae` drew nothing |
| `T_F16_VARY_16`, `_MASKF` | 16-bit varying operations; store masks `0x3` and `0xf`; load masks `0x3` and `0xc` fill one half each | pass |
| `T_VARY_FLAT_4/8/12/20`, `T_VARY_PERSPECTIVE_20`, `T_VARY_NEIGHBOURS_20` | varying offsets, flat and perspective loads, formats `0xa7` and `0xbf` | pass |
| `T_CLIP_NEVER_NO_STATE` | jump taken on "if false" | pass |
| `T_CLIP_ALWAYS` | jump not taken; discard | pass |
| `T_CLIP_STATE_ONLY`, `T_CLIP_NEVER`, `T_STROKE` | writeout that targets "end of program" with property bit 14 set | drew nothing |
| `T_CLIP_NEVER_REPEAT` | the same with the writeout branching to itself | pass |

### 8.2 Open points

| Point | Status | Closed by |
| --- | --- | --- |
| Is `SHADER_CONFIG` bit 16 needed? | `[UNKNOWN]` | §3.1 |
| Texel values, derivatives, uniform buffer loads | in use, not isolated | one probe each with known contents |
| Perspective against screen-linear interpolation | not separated | a quad with varying w |
| "If true" condition; the truth-table reading | `[PROVISIONAL]` | `r31` with mixed lanes, sixteen condition values |
| Sine and cosine argument scaling | `[UNKNOWN]` | sweep over one period |
| Gradient, fetch and compare samples | `[UNKNOWN]` operands | not needed until a shader uses them |
| Unexplained constants in §4.6 | accepted by hardware | leave as they are |

### 8.3 For the Stage-B session

- Inputs: this card, [rigol-dho900.md](rigol-dho900.md), the vendor documents above and new probe results. The GPU entry in the SoC I/O map points back at the driver under review, so it is not evidence for it.
- Gate: encoder output for the existing shaders stays byte-identical, or the shader cache version is raised; then pixels are checked on the board.
- Cite this card by section in comments.

## Revision history

- 2026-12-24 · r1 · First issue. Collects the T860 register, descriptor and ISA facts with their evidence; adds the `SHADER_CONFIG` probe plan (not run).
