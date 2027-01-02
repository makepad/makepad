# RK3399 Hardware H.264 Encoder (`VEPU121`) and `RGA2` Colour Conversion

- **Target ID / Silicon:** Rockchip RK3399 `VPU` encoder half (Hantro H1 family, `prod_id 0x4831`) and `RGA2`, as fitted to the DHO900 board.
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md). No third-party source code was opened for this card, and it contains no driver code.
- **Sources:** Rockchip RK3399 TRM V1.3 Part 1 (CRU, PMU, GIC, NoC) and V1.1 Part 3 (chapter 2 RGA, chapter 5 codec); Rockchip RV1109/RV1126 TRM V1.0 Part 2 (chapter 13, the same `VEPU121` block); RK3288 TRM chapter 25; the owned board's device tree, read only; ITU-T H.264.

| Tag | Meaning |
| --- | --- |
| `[TRM]` | Stated by the vendor TRM. |
| `[DT-VERIFIED]` | Read from the owned board's device tree. |
| `[VERIFIED-HW]` | Read back from an owned board. |
| `[DERIVED]` | Follows from tagged facts, the H.264 standard or arithmetic; the reason is given. |
| `[COMMUNITY-RE]` | General public knowledge of the Hantro H1 family that the TRM does not state, recalled rather than read from a source. **Confirm with the named probe in §6.** |
| `[UNKNOWN]` | No source found. Do not guess; the safe value is given. |

**The encoder runs on the board** `[VERIFIED-HW]`: §6 lists each probe's outcome. Two readings of the TRM were wrong on silicon: the identity word (§1.4 step 6) and the sense of swreg59 bit 15 (§3.1). RGA2 (§4) has not been exercised.

## 0. Conclusions for Stage B

1. **Feed the Mali BGRA8888 buffer directly to the VEPU.** Its pre-processor converts RGB to YCbCr 4:2:0 with programmable coefficients `[TRM]`. No NV12 buffer and no RGA2 pass is needed. RGA2 (§4) is the fallback if probe P2 fails; it passed `[VERIFIED-HW]`.
2. **`os/video_codec/src/rk3399_vpu.rs` has the wrong VEPU register map.** Its word indices are the RK3288 H1 numbering. On RK3399 those offsets are JPEG quantisation tables, and the start register is never written (§5).
3. **The vendor's H.264 limit is 1920x1080 at 30 fps and 20 Mbit/s** `[TRM]`. At the same macroblock rate, 1696x1080 takes about 29.4 ms per picture (33.3 ms at 1920x1080) `[DERIVED]`. The board is faster: 14.0 ms for an IDR and 17.3 ms for a P picture of a mostly dark 1696x1080 desktop at QP 26 `[VERIFIED-HW]`. Busier pictures and memory traffic were not measured.
4. **The conversion matrix has no offset field**, so its natural output is full range. Signal `video_full_range_flag = 1` (§3.5, P3 `[VERIFIED-HW]`).

---

## 1. Topology, power, clocks, reset and MMU

### 1.1 MMIO and interrupts

| Block | Physical base | Size | SPI | GIC INTID | Evidence |
| --- | --- | --- | --- | --- | --- |
| `PMU` | `0xff31_0000` | 64 KiB | — | — | `[TRM]` |
| `CRU` | `0xff76_0000` | `0x1000` | — | — | `[TRM]` `[DT-VERIFIED]` |
| `GRF` | `0xff77_0000` | 64 KiB | — | — | `[TRM]`; no VEPU or RGA2 setup bit was found in it |
| `VEPU` (encoder) | `0xff65_0000` | `0x400` | 114 | **146** | `[TRM]` `[DT-VERIFIED]` |
| `VDPU` (decoder, post-processor) | `0xff65_0400` | `0x400` | 113 | 145 | `[TRM]` `[DT-VERIFIED]` |
| `VPU` MMU | `0xff65_0800` | `0x40` | 115 | 147 | `[TRM]` `[DT-VERIFIED]` |
| `VPU` prefetch cache (decoder) | `0xff65_0c00` | `0x30` | — | — | `[TRM]`; leave untouched |
| `RGA2` | `0xff68_0000` | 64 KiB | 55 | **87** | `[TRM]` |

- INTID = SPI + 32. All are level-high.
- The device tree has one `rockchip,rk3399-vpu` node (`0xff650000`, size `0x800`, interrupts `vepu` 114 and `vdpu` 113) and one `rockchip,iommu` node at `0xff650800`. **It has no RGA node**, so the RGA2 rows rest on the TRM alone.
- VEPU, VDPU and MMU share one power domain, one clock pair, one reset set and one AXI port `[TRM]`. Never run an encode and a VDPU job at the same time. `RKVDEC` (`0xff66_0000`, `PD_VDU`) is a separate block.
- Map the page `Device-nGnRnE`; use aligned 32-bit accesses only. All four VPU sub-blocks are in one 4 KiB page.

### 1.2 Power domain and bus idle `[TRM]`

Plain read-modify-write registers, **not** hiword-masked. Every change must hold the kernel's `PMU_LOCK`; reuse `pmu_power_up_and_unidle(pd, idle)`.

| Register | Offset | `VCODEC` | `VDU` (RKVDEC) | `RGA` | Meaning |
| --- | --- | --- | --- | --- | --- |
| `PMU_PWRDN_CON` | `0x14` | bit 16 | bit 17 | bit 18 | 1 = power down |
| `PMU_PWRDN_ST` | `0x18` | bit 16 | bit 17 | bit 18 | 1 = is off |
| `PMU_BUS_IDLE_REQ` | `0x60` | bit 3 | bit 4 | bit 5 | 1 = request idle |
| `PMU_BUS_IDLE_ST` | `0x64` | bit 3 | bit 4 | bit 5 | 1 = is idle |
| `PMU_BUS_IDLE_ACK` | `0x68` | bit 3 | bit 4 | bit 5 | 1 = acknowledged |

- New constants for `pmu.rs`: `PD_VCODEC = 1 << 16`, `PD_RGA = 1 << 18`, `IDLE_VCODEC = 1 << 3`, `IDLE_RGA = 1 << 5`.
- `[VERIFIED-HW]` The board's recorded state is `PWRDN_CON = 0x9ccf_0000`, `BUS_IDLE_REQ = 0x2140_16f8`: `VCODEC`, `VDU` and `RGA` are all **off and idled**, which matches these bit positions. The driver must power the domain up itself.
- `[VERIFIED-HW]` After a kexec from a running system the same registers read `PWRDN_CON = 0`, `BUS_IDLE_REQ = 0`, and the clocks and resets already hold the §1.4 values. The sequence is harmless then.
- The device tree's domain number for this block is 31 (`0x1f`) and for RGA 33 (`0x21`). Those are binding indices, not register bits.
- Accessing the block while it is off, idled, gated or in reset stalls the bus until the watchdog fires. Read everything back before the first access, as `usb3_reachable` does.
- Do not use a bus-idle request to stop a running encode (see the module comment in `pmu.rs`).

### 1.3 Clocks and resets `[TRM]`

CRU registers are hiword-masked: `value = (mask << 16) | bits`. A gate bit of 1 stops the clock; a reset bit of 1 holds reset.

| Register | Address | `VCODEC` fields | `RGA` fields |
| --- | --- | --- | --- |
| `CLKSEL_CON7` | `0xff76_011c` | `[12:8]` hclk div-1, `[7:6]` aclk PLL, `[4:0]` aclk div-1 | — |
| `CLKSEL_CON11` | `0xff76_012c` | — | same layout for `aclk_rga`, `hclk_rga` |
| `CLKSEL_CON12` | `0xff76_0130` | — | `[7:6]` core PLL, `[4:0]` core div-1. **`[15:8]` belongs to `aclk_center`: never write it** |
| `CLKGATE_CON4` | `0xff76_0310` | bit 0 aclk source, bit 1 hclk source | bit 8 aclk, bit 9 hclk, bit 10 core source |
| `CLKGATE_CON16` | `0xff76_0340` | — | bit 8 aclk, 9 aclk NoC, 10 hclk, 11 hclk NoC |
| `CLKGATE_CON17` | `0xff76_0344` | bit 0 aclk, 1 aclk NoC, 2 hclk, 3 hclk NoC | — |
| `SOFTRST_CON5` | `0xff76_0414` | bit 0 aresetn NoC, **1 aresetn**, 2 hresetn NoC, **3 hresetn** | — |
| `SOFTRST_CON6` | `0xff76_0418` | — | bit 6 aresetn NoC, **7 aresetn**, 8 hresetn NoC, **9 hresetn**, **10 core** |

- PLL select: 0 = CPLL, 1 = GPLL, 2 = NPLL, 3 = PPLL. The rate is `parent / (field + 1)`. `hclk` divides from the **divided `aclk`**, not from the PLL.
- Use **GPLL** (the board runs it at 800 MHz) for `aclk = 400 MHz` and `hclk = 100 MHz`. The device tree assigns 400 MHz to both `aclk_vcodec` and `aclk_rga` `[DT-VERIFIED]`. Avoid NPLL, which the GPU clock policy may reprogram.

### 1.4 VPU bring-up sequence

`rmb` below is a read-back that must match; on a mismatch, fail closed and do not touch `0xff65_xxxx`.

| Step | Action |
| --- | --- |
| 1 | `CLKSEL_CON7 = 0x1fdf_0341` (GPLL / 2, then / 4) |
| 2 | `CLKGATE_CON4 = 0x0003_0000`, `CLKGATE_CON17 = 0x000f_0000` |
| 3 | `pmu_power_up_and_unidle(PD_VCODEC, IDLE_VCODEC)` must return true |
| 4 | `SOFTRST_CON5 = 0x000a_000a`, wait 10 us, `SOFTRST_CON5 = 0x000f_0000`, wait 10 us |
| 5 | `rmb`: power status, bus idle, both gate registers, `SOFTRST_CON5 & 0xf == 0` |
| 6 | Read `VEPU + 0x1b8` and log it. The TRM documents `0x4831_1220`; the board reads **`0x3a12_2158`** `[VERIFIED-HW]`, so it is no check |
| 7 | Read `VEPU + 0x194`; require the documented `0x1f52_2780` `[TRM]` `[VERIFIED-HW]`, `[11:0]` = maximum width 1920. The upper bits' meaning is `[UNKNOWN]`, but the word is a constant of this chip |
| 8 | Put the MMU in bypass (§1.5) |

The clocks go on before the power domain so that the bus-idle handshake can complete. The 10 us delays are conservative choices, not TRM figures.

### 1.5 MMU: keep it in bypass `[TRM]`

Offsets from `0xff65_0800`:

| Offset | Register | Fields |
| --- | --- | --- |
| `0x00` | `DTE_ADDR` | page directory, 4 KiB aligned |
| `0x04` | `STATUS` (reset `0x18`) | 0 paging enabled, 1 page fault active, 2 stall active, 3 idle, 4 replay buffer empty, 5 fault was a write, `[10:6]` faulting master |
| `0x08` | `COMMAND` | 0 enable paging, 1 disable paging, 2 enable stall, 3 disable stall, 4 zap cache, 5 page-fault done, 6 force reset |
| `0x0c` | `PAGE_FAULT_ADDR` | read only |
| `0x10` | `ZAP_ONE_LINE` | write only |
| `0x14` / `0x18` / `0x1c` / `0x20` | `INT_RAWSTAT` / `INT_CLEAR` / `INT_MASK` / `INT_STATUS` | 0 page fault, 1 read bus error; mask 1 = enabled |
| `0x24` | `AUTO_GATING` | bit 0, reset 1 |

- Reset leaves paging disabled, so addresses pass through as physical. After step 4, require `STATUS & 1 == 0` and write `INT_MASK = 0`.
- If paging is still enabled: `COMMAND = 2`, poll `STATUS` bit 2 set; `COMMAND = 1`, poll bit 0 clear; `COMMAND = 3`, poll bit 2 clear; bound each poll to 1 ms. If a poll fails, `COMMAND = 6` and repeat step 4.
- Every VEPU address register is 32 bits wide, so buffers must be physically contiguous and entirely below 4 GiB. All RAM on this board ends at `0xf800_0000` `[DT-VERIFIED]`, but still validate `base + length <= 1 << 32`.

---

## 2. DMA and cache rules

| Buffer | Memory | Before start | After completion |
| --- | --- | --- | --- |
| Mali desktop frame (input) | already contiguous, below 4 GiB, mapped write-combined | `dsb sy` only; Mali's L2 must be flushed, as it is for scanout | nothing |
| Reconstruction pair | contiguous, below 4 GiB; the CPU never reads it | nothing | nothing |
| Bitstream, NAL table, scratch | `DMA_FLAG_BELOW_4G \| DMA_FLAG_CACHE_WC` | `dsb sy` | `dsb sy` before the first CPU read |
| Any **cacheable** DMA buffer | — | clean (`DC CVAC`) CPU-written ranges; clean and invalidate (`DC CIVAC`) device-written ranges; `dsb sy` | invalidate again before reading (`DC CIVAC`), `dsb sy` |

- Do not assume the VPU or RGA2 snoops CPU caches. No coherent attribute appears on the VPU node.
- Hold the `DesktopScanout::try_read` guard from before the start write until completion **or** until a timed-out engine has been reset. Releasing it earlier lets Mali draw into a buffer that is being read.
- Buffer base addresses: at least 8-byte aligned, because the input offset fields hold a 0..7 byte offset `[DERIVED]`. Allocate everything 4 KiB aligned.

| Size in bytes | 1696x1080 | 1920x1080 |
| --- | --- | --- |
| Macroblocks (`mb_w` x `mb_h`) | 106 x 68 = 7208 | 120 x 68 = 8160 |
| Input stride (as BGRA) | 6784 (1696 px) | 7680 (1920 px) |
| Reconstructed luma, `mb_w * mb_h * 256` | 1 845 248 | 2 088 960 |
| Reconstructed chroma, half of luma | 922 624 | 1 044 480 |
| One picture; allocate **two**, each plus a 4 KiB guard | 2 767 872 | 3 133 440 |
| H.264 bound of 400 bytes per macroblock (§A.3.1) | 2 883 200 | 3 264 000 |
| Bitstream buffer | 4 MiB | 4 MiB |

The reconstruction layout is private to the encoder: treat it as opaque. The guard pages are a precaution; probe P7 checks for overrun.

---

## 3. VEPU H.264 encoder

### 3.1 Register map (offsets from `0xff65_0000`) `[TRM]`

`swreg N` is at byte offset `N * 4`. The "Value" column is what a fixed-QP, single-slice, CAVLC, BGRA-input encode writes.

| swreg | Offset | Fields | Value |
| --- | --- | --- | --- |
| 0..31 | `0x000..0x07c` | JPEG quantisation tables, write only. The TRM's summary also attaches "QP rounding" to 5 and 23 without defining it `[UNKNOWN]` | do not write |
| 44, 45, 108 | `0x0b0`, `0x0b4`, `0x1b0` | bitmap of slices forced intra (0..31, 32..63, 64..95) | 0 |
| 46 | `0x0b8` | forced-intra rectangle in macroblocks: `[31:24]` top, `[23:16]` bottom, `[15:8]` left, `[7:0]` right | park (§3.2) |
| 47 | `0x0bc` | cyclic intra refresh: `[31:16]` first macroblock, `[15:0]` interval; 0 = off | 0 |
| 48 | `0x0c0` | input luma address, **or the RGB picture address** | BGRA physical base |
| 49, 50 | `0x0c4`, `0x0c8` | input Cb (or CbCr) and Cr addresses | for BGRA, repeat the luma address |
| 51, 52 | `0x0cc`, `0x0d0` | up to 64 bits of header already written before the start offset (high, low word) | 0 |
| 53 | `0x0d4` | output buffer size limit; holds the encoded length afterwards (§3.4) | capacity in bytes `[COMMUNITY-RE]` P8, multiple of 8 |
| 54 | `0x0d8` | AXI: `[31:24]` read ID, `[23:16]` write ID (hardware turns 0 into 1), `[13:8]` burst length, 2 incrementing bursts, 1 discard, 0 burst disable. Reset `0x0101_0000` | `0x0101_1000` (burst 16) |
| 55 | `0x0dc` | `[15:12]`, `[11:8]` ROI delta QPs, `[3:0]` signed MAD QP adjustment | 0 |
| 56, 57 | `0x0e0`, `0x0e4` | **reference** luma, chroma addresses | previous picture |
| 58 | `0x0e8` | output: `[31:11]` = (sum of macroblock QPs) / 2 | read |
| 59 | `0x0ec` | 28 quarter-pel off; `[25:24]` deblocking (0 on, 1 off, 2 off across slices); `[22:21]` CABAC init idc; 20 CABAC; 17 8x8 transform; 16 restrict 4x4 inter; **15 stream mode: 0 byte stream with start codes, 1 bare NAL** `[VERIFIED-HW]`, the reverse of the TRM's text; `[14:8]` slice setting, 0 = one slice | `0x0001_0000` |
| 60 | `0x0f0` | `[21:16]` output start bit offset; `[15:8]` reluctance to skip a macroblock, 0 = skips most `[VERIFIED-HW]`; `[5:4]` pixels beyond the right edge / 4; `[3:0]` rows beyond the bottom edge | §3.2 |
| 61 | `0x0f4` | `[22:20]` chroma byte offset, `[18:16]` luma byte offset, `[13:0]` input row length | row length in **pixels** `[VERIFIED-HW]` |
| 62 | `0x0f8` | output: `[21:0]` run-length sum | read |
| 63, 64 | `0x0fc`, `0x100` | **reconstructed** luma, chroma addresses | current picture |
| 65..69 | `0x104..0x114` | rate-control checkpoints 1..10, two per word, odd one in `[31:16]` | 0 |
| 70..72 | `0x118..0x120` | checkpoint error limits 1..6 | 0 |
| 73 | `0x124` | checkpoint delta QPs 1..7, 4 bits each from `[27:24]` down | 0 |
| 74 | `0x128` | `[29:24]` MAD threshold / 256; `[23:16]` slices encoded (output); **`[7:4]` input format**; `[3:2]` rotation (0 none, 1 right, 2 left); 0 write NAL sizes | §3.3 |
| 75 | `0x12c` | `[31:16]` intra 16x16 favour, `[15:0]` inter favour | §3.9 |
| 76 | `0x130` | **`[31:26]` PPS initial QP**; `[25:22]` alpha offset / 2, `[21:18]` beta offset / 2 (signed); `[17:13]` chroma QP offset (signed); `[4:1]` `idr_pic_id`; 0 constrained intra | `init_qp << 26 \| idr_pic_id << 1` |
| 77 | `0x134` | **output bitstream address** | 8-byte aligned |
| 78 | `0x138` | output NAL-size table address | table (§3.4) |
| 79 | `0x13c` | next luma address (stabilisation only) | scratch page |
| 80 | `0x140` | motion vector output address | scratch page |
| 81 | `0x144` | CABAC table address, unused with CAVLC | scratch page |
| 82, 83 | `0x148`, `0x14c` | two ROI rectangles. The TRM orders 82 as top, bottom, left, right and 83 as right, bottom, left, top | park (§3.2) |
| 84..93 | `0x150..0x174` | stabilisation outputs | — |
| 94 | `0x178` | `[7:6]` stabilisation mode, 0 = off | 0 |
| 95 | `0x17c` | `[31:16]` coefficient 2, `[15:0]` coefficient 1 | §3.5 |
| 96 | `0x180` | `[31:16]` coefficient **5**, `[15:0]` coefficient 3 | §3.5 |
| 97 | `0x184` | `[15:0]` coefficient 6 | §3.5 |
| 98 | `0x188` | most significant bit position of each channel: `[20:16]` B, `[12:8]` G, `[4:0]` R | `0x0007_0f17` for BGRA |
| 99 | `0x18c` | motion vector penalties, in the TRM's names `[30:21]` "1p", `[20:11]` "1p or 4p", `[10:1]` "4p": weights of the swreg120 table, no effect while it is 0 `[VERIFIED-HW]`; 0 several vectors per macroblock | §3.9 |
| 100 | `0x190` | **`[31:26]` slice QP, `[25:20]` maximum QP, `[19:14]` minimum QP**, `[12:0]` checkpoint distance (0 = off) | `qp << 26 \| qp << 20 \| qp << 14` |
| 101 | `0x194` | hardware configuration, read only | — |
| 102 | `0x198` | `[23:20]` zero-vector 16x16 favour / 2, `[19:11]` 4x4 penalty, `[10:0]` MVC fields | 0 |
| **103** | **`0x19c`** | **start:** `[28:20]` height and `[16:8]` width in macroblocks; `[7:6]` 0 = P, 1 = IDR; `[5:4]` 3 = H.264, 2 = JPEG; **0 enable** | §3.2, written last |
| 104 | `0x1a0` | `[31:16]` macroblocks done (output) | write 0 |
| 105 | `0x1a4` | byte swap: 31, 30, 29 input 8, 16, 32; 28, 27, 26 output 8, 16, 32; `[24:0]` test controls | `0x3c00_0000` (§3.3) |
| 106 | `0x1a8` | `[31:24]` `pic_parameter_set_id`, `[23:16]` previous 4x4 mode favour, **`[15:0]` `frame_num`** | favour (§3.9) and `frame_num` |
| 107 | `0x1ac` | `[29:20]` 16x8/8x16, `[19:10]` 8x8, `[9:0]` 8x4/4x8 penalties | 0 |
| **109** | **`0x1b4`** | **status and interrupt**, §3.6 | `0x0000_1400` |
| 110 | `0x1b8` | identity: `0x3a12_2158` on the board `[VERIFIED-HW]`, `0x4831_1220` in the TRM | read |
| 120..183 | `0x1e0..0x2dc` | motion vector penalty table, 64 words, **write only** | §3.9 |

Offsets not listed are undocumented; do not write them. The TRM's prose for swreg100 calls the maximum-QP field "minimum" once; the field name and the neighbouring field settle it.

The macroblock ranges are 9..255 wide and 6..255 high `[TRM]`, so reject pictures below **144x96** and above 1920x1088. The feature table's 96x96 minimum disagrees with the register range; use the stricter figure. Width must be a multiple of 4 and height a multiple of 2.

### 3.2 Values for the two target sizes `[DERIVED]`

| Register | 1696x1080 | 1920x1080 |
| --- | --- | --- |
| swreg60 (8 spare rows, none at the right; skip reluctance 32) | `0x0000_2008` | `0x0000_2008` |
| swreg61 | `0x0000_06a0` | `0x0000_0780` |
| swreg46, 82, 83 (parked) | `0x6a6a_6a6a` | `0x7878_7878` |
| swreg103, IDR | `0x0440_6a71` | `0x0440_7871` |
| swreg103, P | `0x0440_6a31` | `0x0440_7831` |

- General form: `swreg60 = 16 << 8 | ((mb_w * 16 - width) / 4) << 4 | (mb_h * 16 - height)`; `swreg61 = stride_bytes / 4`; `swreg103 = mb_h << 20 | mb_w << 8 | type << 6 | 3 << 4 | 1`.
- Take the row length from the frame's `stride_bytes`, not from its width: a 1708-pixel head has 6848-byte rows.
- "Park" puts all four rectangle edges at `max(mb_w, mb_h)`, outside the picture. An all-zero rectangle could select macroblock (0, 0), and using one value for every edge makes the TRM's inconsistent field order irrelevant.
- For QP 26: `swreg100 = 0x69a6_8000`, `swreg76 = 0x6800_0000 | idr_pic_id << 1`.

### 3.3 Input format and byte order

The TRM lists the formats in the order YUV420P, YUV420SP, YUV422 (YUYV), UYVY422, RGB565, RGB444, RGB888, RGB101010, **without numbers**. The same chapter's feature table also supports RGB555, which that list omits.

| Input | `[7:4]` | Evidence |
| --- | --- | --- |
| Planar 4:2:0 / NV12 / YUYV / UYVY | 0 / 1 / 2 / 3 | order `[TRM]` |
| 32-bit RGB ("RGB888") | **7** | `[VERIFIED-HW]`: RGB555 holds a slot of its own |

- `swreg74 = 0x0000_0071` for 32-bit RGB with NAL sizes on.
- BGRA in memory is the little-endian word `0xAARRGGBB`: R's top bit is 23, G's 15, B's 7, giving `swreg98 = 0x0007_0f17`. Alpha is not selected by any mask.
- **Byte order `[VERIFIED-HW]`** for all three rows below. The core consumes 64-bit bus words most significant byte first. A byte stream therefore needs all three swaps (a full 8-byte reversal). 32-bit pixels need only the two halves exchanged, so that the lower-addressed pixel comes first.

| Data | Swaps | Bits |
| --- | --- | --- |
| Output bitstream | 8, 16 and 32 | `0x1c00_0000` |
| BGRA input | 32 only | `0x2000_0000` |
| NV12 input | 8, 16 and 32 | `0xe000_0000` |

BGRA total: `0x3c00_0000`. NV12 total: `0xfc00_0000`.

### 3.4 Output length

1. **swreg53 after completion** holds the stream length **in bits**, start code included; bytes = value / 8 `[VERIFIED-HW]`. The TRM only documents its use as the limit.
2. **NAL-size table** (swreg74 bit 0, swreg78): the TRM's data-flow figure shows hardware writing NAL sizes for software to read. The entry format, 32-bit byte counts, is `[VERIFIED-HW]` for the first entry; it follows the output byte swaps. Reserve 4 KiB and zero it before each frame.
3. **Pattern check** for bring-up: fill the output buffer with `0xa5` and find the last changed byte.

P1 must show these agree. Afterwards use swreg53 alone and turn the table off. Reject a length of 0, a length above the capacity, or `irq_buffer_full`.

### 3.5 RGB to YCbCr coefficients

The TRM names coefficients 1, 2, 3, 5 and 6; there is no 4 and **no offset field**. Interpretation `[VERIFIED-HW]` (P3), unsigned 0.16 fixed point:

- `Y = (c1 * R + c2 * G + c3 * B) >> 16`
- `Cb = ((c5 * (B - Y)) >> 16) + 128`
- `Cr = ((c6 * (R - Y)) >> 16) + 128`

The values below are computed from the standards' luma weights: `c1 = Kr`, `c3 = Kb`, `c2 = 1 - Kr - Kb`, `c5 = 0.5 / (1 - Kb)`, `c6 = 0.5 / (1 - Kr)`, each times 65536 `[DERIVED]`.

| Matrix | c1, c2, c3, c5, c6 | swreg95 | swreg96 | swreg97 |
| --- | --- | --- | --- | --- |
| **BT.709** (use this) | 13933, 46871, 4732, 35318, 41615 | `0xb717_366d` | `0x89f6_127c` | `0x0000_a28f` |
| BT.601 | 19595, 38470, 7471, 36984, 46745 | `0x9646_4c8b` | `0x9078_1d2f` | `0x0000_b699` |

Decoded BT.709 full-range (Y, Cb, Cr), exact at QP 20 on the board `[VERIFIED-HW]`: white (255, 128, 128), black (0, 128, 128), red (54, 98, 255), green (182, 29, 12), blue (18, 255, 116).

Limited range cannot be produced by scaling these values, because black would stay at 0 instead of 16. If P3 shows black at 16, the hardware adds an offset: signal limited range instead.

### 3.6 Status register swreg109 (`0x1b4`) `[TRM]`

| Bit | Meaning |
| --- | --- |
| 0 | encoder interrupt (summary) |
| 1 | **frame ready: success** |
| 2 | slice ready |
| 3 | fuse interrupt; the TRM gives no more. Read it as "feature disabled in this silicon" `[COMMUNITY-RE]` |
| 4 | **bus error** |
| 5 | **output buffer full** |
| 6 | **hardware timeout** |
| 8 | interrupt disable |
| 9 | interrupt clear |
| 10 | timeout interrupt enable |
| 12 | clock gating enable, reset 1 |
| 16 | slice-ready interrupt enable |
| 20 | do not write the reconstruction |
| 24 | write vectors and SADs to swreg80 |

- Start value: `0x0000_1400` (clock gating and timeout interrupt).
- Success is bit 1 set **and** bits 3..6 clear, with swreg104 `[31:16]` equal to `mb_w * mb_h` (P1 confirms that count).
- Acknowledge in this order: read swreg109; read swreg53, 58, 62 and 104; write `0x0000_1200` (clear, gating kept); read back and require bits 0..6 clear. If they stay set, write `0x0000_1000`, which zeroes the read/write status bits. Record which form works.
- Clear the status before unmasking or completing the level-triggered GIC interrupt.

### 3.7 One encode

1. Hold the frame guard; check size, stride and the 4 GiB rule.
2. Require swreg103 bit 0 clear and swreg109 bits 0..6 clear.
3. Write swreg103 = `0x30` (H.264, disabled), then the 64 words of swreg120..183 (§3.9). By analogy with the TRM's rule for the JPEG tables, table writes need the encoder disabled and the format selected `[DERIVED]`. The table has no readable reset value, so always write it after a reset.
4. Write swreg44..108 except 103, then swreg109 = `0x0000_1400`.
5. `dsb sy`, then write swreg103 with the enable bit, last.
6. Sleep on INTID 146, or poll swreg109 at 1 ms. Software deadline: **100 ms**.
7. Acknowledge (§3.6), `dsb sy`, copy the bytes out, drop the guard.
8. On success swap the reconstruction pair and advance `frame_num`.

**Ping-pong:** picture N writes buffer A (swreg63, 64); picture N+1 references A (swreg56, 57) and writes B. For an IDR still give the reference registers the other buffer's valid addresses.

**Recovery** from bits 3..6 or the deadline: write `1` to **`0xff65_04e8`** (`VDPU` swreg58 bit 0, a self-clearing soft reset of decoder, post-processor and encoder `[TRM]`), wait 10 us, recheck the identity. If the engine still looks busy, repeat §1.4 step 4 and §1.5. The reconstruction is then invalid: do not advance `frame_num`, and make the next picture an IDR. Only then release the frame guard.

### 3.8 Bitstream contract

In byte-stream mode the encoder writes one slice NAL with its 4-byte start code, NAL header (`0x25` for an IDR, `0x21` for a P picture), slice header (`slice_type` 2 and 0) and data `[VERIFIED-HW]`. The host prepends SPS and PPS to each IDR.

Several slice-header fields have **no register**, so the hardware fixes them and the parameter sets must agree:

| Syntax element | Value | Why |
| --- | --- | --- |
| `log2_max_frame_num_minus4` | **12** | `frame_num` is a 16-bit field with no width control `[DERIVED]`, P4 |
| `pic_order_cnt_type` | **2** | no picture-order register exists; output order = decode order `[DERIVED]`, P4 |
| `max_num_ref_frames` | 1 | one reference address pair |
| `frame_mbs_only_flag` | 1 | no interlace control |
| `entropy_coding_mode_flag` | 0 | swreg59 bit 20 |
| `pic_init_qp_minus26` | `init_qp - 26` | swreg76 `[31:26]`; slice QP travels as `slice_qp_delta` |
| `chroma_qp_index_offset` | swreg76 `[17:13]` | 0 here |
| `deblocking_filter_control_present_flag` | **1** | the slice header carries the filter mode and offsets `[COMMUNITY-RE]`, P4 |
| `constrained_intra_pred_flag` | swreg76 bit 0 | 0 here |
| `num_ref_idx_l0_default_active_minus1` | 0 | one reference |
| `weighted_pred_flag`, `redundant_pic_cnt_present_flag`, `bottom_field_pic_order_in_frame_present_flag` | 0 | no controls |
| `seq_parameter_set_id`, `pic_parameter_set_id` | 0 | swreg106 `[31:24]` |

**SPS, in order:** `profile_idc` 66; constraint byte `0xc0` (sets 0 and 1: Constrained Baseline); `level_idc` 40; `sps_id` ue 0; `log2_max_frame_num_minus4` ue 12; `pic_order_cnt_type` ue 2; `max_num_ref_frames` ue 1; gaps 0; `mb_w - 1` ue; `mb_h - 1` ue; `frame_mbs_only` 1; `direct_8x8_inference` 1; cropping 1 with left 0, right `(mb_w * 16 - width) / 2`, top 0, bottom `(mb_h * 16 - height) / 2` (4 for 1080 rows); VUI 1: aspect 0, overscan 0, video signal 1 (format 5, **full range 1**, colour description 1, then 1, 1, 1), chroma location 0, timing 0, NAL HRD 0, VCL HRD 0, `pic_struct` 0, bitstream restriction 1 (1, 0, 0, 10, 10, **reorder 0, buffering 1**).

**PPS, in order:** ue 0, ue 0, entropy 0, bottom-field order 0, slice groups ue 0, ref idx ue 0, ue 0, weighted 0, bi-weighted u(2) 0, `pic_init_qp` se `init_qp - 26`, `pic_init_qs` se 0, chroma offset se 0, deblocking control 1, constrained intra 0, redundant 0.

Worked bytes. Apple's `CMVideoFormatDescriptionCreateFromH264ParameterSets` accepts both sets and reports the right size, BT.709 and full range:

| NAL | Bytes |
| --- | --- |
| SPS 1696x1080 | `00 00 00 01 67 42 c0 28 8d 68 06 a0 22 7e 59 b8 08 08 08 3c 58 ba 80` |
| SPS 1920x1080 | `00 00 00 01 67 42 c0 28 8d 68 07 80 22 7e 59 b8 08 08 08 3c 58 ba 80` |
| PPS, `init_qp` 26 | `00 00 00 01 68 ce 3c 80` |

- Level 4.0 allows 245 760 macroblocks/s and 8192 per picture, which covers both sizes at 30 fps and the encoder's 20 Mbit/s.
- Keep `init_qp` at 26 for the whole stream and vary only the slice QP; the PPS then never changes.
- `frame_num`: 0 for an IDR, then +1 per delivered P picture, modulo 65536.
- `idr_pic_id`: 4 bits; alternate 0 and 1 so that consecutive IDRs differ.

### 3.9 Rate control

- **Fixed QP first:** maximum = minimum = slice QP, checkpoint distance 0, MAD threshold 0.
- **Optional CBR, per picture in software:** `next_qp = clamp(qp + round(6 * log2(actual_bytes / target_bytes)), 18, 42)`, limited to 3 steps per picture. This uses the standard's rule that the quantiser step doubles every 6 QP `[DERIVED]`; an IDR needs its own, larger target.
- **Average QP** = `(swreg58 >> 11) * 2 / macroblocks`; it should equal the fixed QP.
- **Mode-decision costs** steer choices only and cannot make the stream invalid `[DERIVED]`. They are added to prediction errors, so they grow with the quantiser step: `cost(qp) = cost(26) * 2^((qp - 26) / 6)`.

Values in use, found by sweeps on the owned board over real 1696x1080 desktop pictures (still, scrolled by 6 and 24 rows, shifted by 10 columns, and unrelated to the reference), at QP 18 to 42. No other project's table was used.

| Cost | Register | At QP 26 | Seen on the board `[VERIFIED-HW]` |
| --- | --- | --- | --- |
| Inter favour | swreg75 `[15:0]` | 256 | with it alone a still picture has hardly any coefficients but still takes 65 KB, all of it vectors and partitions. 1024 picks bad references after a scene cut |
| Vector weights | swreg99, all three fields | 64 | act only together with the table. The middle field does most of the work. 512 and up ruins scrolled pictures |
| Vector costs | swreg120..183 | table below, not scaled | with the favour above a still picture falls to 12 bytes |
| Intra 16x16 favour | swreg75 `[31:16]` | 256 | with the next row an IDR falls from 75 KB to 35 KB, and its squared error by a quarter |
| Predicted 4x4 mode favour | swreg106 `[23:16]` | 16 | see above; 64 is worse |
| Skip reluctance | swreg60 `[15:8]` | 32, not scaled; 255 after a P picture below a sixteenth of its share | at 0 to 4 a still picture keeps the errors of its coarse IDR (worst luma error 52); at 16 they are gone after a few pictures (15), but faint remnants of a moving pointer stay, and at 32 a few single pixels. 64 and 255 make a scroll at QP 18 cost three and five times as much |
| Zero-vector and partition costs | swreg102, 107 | 0 | no effect once vectors have costs. Without them, partition costs and the inter favour bring a still picture to 1.5 KB |

**Vector cost table:** 256 bytes, the first of each word in its top byte. Bytes 0..127 are for a difference of that many whole pixels, 128..255 for that many quarters. Each is twice the length of the difference's signed Exp-Golomb code (H.264 §9.1): 2 for 0, else `2 * (2 * floor(log2(2 * quarters)) + 1)`. The TRM does not give the layout, so it is inferred from the sweeps `[DERIVED]`: of the two half orders and two byte orders, this one gave the smallest vertical scroll and one of the smallest in the other cases.

---

## 4. RGA2: BGRA8888 to NV12 (fallback path)

Use this only if direct RGB input fails. It costs an NV12 buffer, a second engine and extra memory traffic.

**It will not finish in under 1 ms.** A 1696x1080 frame is 7.3 MB of reads and 2.7 MB of writes, so 1 ms would need about 10 GB/s. The TRM's NoC table budgets the RGA read port at 800 MB/s, which is about 9 ms per frame `[DERIVED]`.

### 4.1 Bring-up

`CLKSEL_CON11 = 0x1fdf_0341`; `CLKSEL_CON12 = 0x00df_0041`; `CLKGATE_CON4 = 0x0700_0000`; `CLKGATE_CON16 = 0x0f00_0000`; power up `PD_RGA`, `IDLE_RGA`; `SOFTRST_CON6 = 0x0680_0680`, 10 us, `0x07c0_0000`; read back as in §1.4.

RGA2 has its **own MMU**, one enable per channel, off at reset `[TRM]`. Keep `MMU_CTRL0 = 0` and `MMU_CTRL1 = 0`; addresses are then 32-bit physical.

### 4.2 Control registers (offsets from `0xff68_0000`) `[TRM]`

| Offset | Register | Fields |
| --- | --- | --- |
| `0x00` | `SYS_CTRL` (reset `0x44`) | 0 start (slave mode), 1 mode (0 slave, 1 master), 2 auto clock gating, 3 AXI soft reset, 4 core soft reset, 5 auto reset, 6 reset protection, 7 reset rescue |
| `0x04` | `CMD_CTRL` | 0 start command list, 1 append valid, 2 stop, `[12:3]` command count |
| `0x08` | `CMD_BASE` | command list address |
| `0x0c` | `STATUS1` | 0 busy, `[19:8]` current, `[31:20]` total commands |
| `0x10` | `INT` | flags 0 error, 1 MMU, 2 all done, 3 current done; clears 4 error, 5 MMU, 6 all, 7 current; enables 8 error, 9 MMU, 10 all |
| `0x14` | `MMU_CTRL0` | 1 command channel MMU enable |
| `0x1c` | `STATUS2` | 0 pipeline error, 1 bus error |
| `0x28` | `VERSION_INFO` | `[31:24]` major, `[23:20]` minor |

### 4.3 Command registers

The 32 words at `0x100..0x17c` are also the layout of one master-mode command: word `n` = offset `0x100 + 4n`. **Write all 32**; those not listed are 0.

| Word | Offset | Register | Value for BGRA to NV12 |
| --- | --- | --- | --- |
| 0 | `0x100` | `MODE_CTRL`: `[2:0]` 0 = bit blit, 3 blend sources, 7 current-done interrupt enable | `0x80` |
| 1 | `0x104` | `SRC_INFO`: `[3:0]` format, 4 R/B swap, 5 alpha swap, 6 CbCr swap, `[9:8]` YUV-to-RGB, `[11:10]` rotation, `[13:12]` mirror, `[15:14]` / `[17:16]` scaling | `0x11` (XBGR8888, R/B swapped) |
| 2 | `0x108` | `SRC_BASE0` | BGRA address |
| 3, 4, 5 | `0x10c..0x114` | `SRC_BASE1`, `2`, `3` | 0 |
| 6 | `0x118` | `SRC_VIR_INFO`: `[14:0]` stride in **32-bit words** | `stride_bytes / 4` |
| 7 | `0x11c` | `SRC_ACT_INFO`: `[28:16]` height, `[12:0]` width | `(h - 1) << 16 \| (w - 1)` |
| 8, 9 | `0x120`, `0x124` | scale factors, up in `[31:16]`, down in `[15:0]` | 0 |
| 14 | `0x138` | `DST_INFO`: `[3:0]` format, 4 R/B swap, 6 CbCr swap, `[17:16]` RGB-to-YUV, 18 clip | `0x0003_000a` (NV12, BT.709) |
| 15 | `0x13c` | `DST_BASE0` | Y address |
| 16 | `0x140` | `DST_BASE1` | CbCr address |
| 17 | `0x144` | `DST_BASE2` | 0 |
| 18 | `0x148` | `DST_VIR_INFO`: `[11:0]` stride in words | `y_stride_bytes / 4` |
| 19 | `0x14c` | `DST_ACT_INFO`: `[27:16]` height, `[11:0]` width | `(h - 1) << 16 \| (w - 1)` |
| 20, 21 | `0x150`, `0x154` | alpha controls; word 20 bit 0 enables | 0 |
| 27 | `0x16c` | `MMU_CTRL1`: channel enables at bits 0, 4, 8, 12 | 0 |

- Formats: 0 ABGR8888, 1 XBGR8888, 2 packed BGR, 4 RGB565, 8 / 9 4:2:2 semi-planar / planar, 10 / 11 4:2:0 semi-planar / planar. Names run from the most significant byte, so memory-order B, G, R, X needs the R/B swap.
- CbCr swap 0 is NV12 (Cb first in memory) `[DERIVED]` from the TRM's word diagram.
- RGB-to-YUV: 0 bypass, 1 BT.601 range 0, 2 BT.601 range 1, 3 BT.709 range 0. There is **no BT.709 range 1**. Range 0 = limited and range 1 = full is `[COMMUNITY-RE]`; with BT.709 signal limited range after checking the output.
- "Minus one" in the active sizes is `[COMMUNITY-RE]`; the TRM does not say. Check the last row and column.
- 8-bit 4:2:0 strides need 8-byte alignment and even offsets `[TRM]`. For VEPU input use a 16-byte multiple.

### 4.4 Run and complete

`INT = 0x0000_07f0` (clear all, enable error, MMU and all-done); 32 command words; `dsb sy`; `SYS_CTRL = 0x45`. Wait for INTID 87 or `INT` bits 2 or 3, deadline 50 ms. Success needs `INT & 3 == 0`, `STATUS1 & 1 == 0`, `STATUS2 & 3 == 0`. Then `INT = 0xf0`. On failure write `SYS_CTRL = 0x5c`, wait 10 us, and fall back to the CRU reset.

Then encode with `swreg74 = 0x11`, `swreg48` = Y, `swreg49` = CbCr, `swreg61` = Y stride in pixels, `swreg105 = 0xfc00_0000`, and limited range in the SPS.

---

## 5. Corrections to `os/video_codec/src/rk3399_vpu.rs`

### 5.1 `VepuH264EncRegs`

| Current code | What that offset is on RK3399 | Correct register |
| --- | --- | --- |
| `[u32; 64]` | stops before the start register | 184 words, `0x000..0x2dc` |
| `regs[5]` = bitstream address | JPEG luma table 6 | swreg77 |
| `regs[11]` = luma address | JPEG luma table 12 | swreg48 |
| `regs[12]` = chroma address | JPEG luma table 13 | swreg49 |
| `regs[14]` = mode, IDR, enable | JPEG luma table 15 | swreg103, different bits |
| `regs[15]` = size | JPEG luma table 16 | swreg103 `[28:20]`, `[16:8]` |
| `regs[24]` = capacity | JPEG chroma table 9 | swreg53 |
| `regs[27]` = QP | JPEG chroma table 12 | swreg100, three fields, and swreg76 |

**Missing entirely:** reconstruction and reference addresses, row length and spill, input format, coefficients, masks, byte swaps, `frame_num`, `idr_pic_id`, stream mode, parked rectangles, AXI setup, status register, soft reset, length readback, identity check, SPS and PPS. The input format is also fixed to NV12.

### 5.2 `RgaBlitDesc::pack_regs`

It packs NV12-to-RGB, the opposite direction, and only words 1 to 4 land on their own registers.

| Word | Code writes | Hardware reads | Effect |
| --- | --- | --- | --- |
| 0 | 1, rotation, matrix | `MODE_CTRL` | selects **colour palette** mode; rotation and matrix belong in word 1 |
| 1 | `0xa` | `SRC_INFO` | format is right; matrix, rotation and scaling bits missing |
| 5 | source size | `SRC_BASE3` | wrong register (word 7) |
| 6 | width in pixels | source stride in **words** | four times too large for 8-bit planes |
| 7, 8 | scale factors | source size, X factor | shifted by one; `0x10000` also overflows 16 bits |
| 9..12 | destination format, address, size, stride | Y factor, two colours, colour key | words 14, 15, 19, 18 |
| 15 | never set | `DST_BASE0` | **would write to physical address 0** |

`csc_mode` 4 ("BT.709 full") does not fit the 2-bit field and does not exist.

### 5.3 Other items in the file

- `VDPU_BASE` holds `0xff65_0000`, which is the **encoder**. The decoder is at `0xff65_0400`.
- `codec_tests.rs` asserts the wrong indices (`vepu.regs[5]`, `rga_cmd[5]`, `rga_cmd[10]`); replace those assertions along with the code.
- `RkvdecH264Regs`, `RkvdecVp9Regs` and `VdpuH264Regs` were **not** audited here. Treat them as placeholders.

---

## 6. Probes that close the open points

Run in order, on the board, with a small synthetic picture first (192x128, flat colours, then a gradient with one distinct pixel in each corner). Log the raw registers and record the outcome in this card.

| Probe | Question | Method and pass condition |
| --- | --- | --- |
| P0 | Is the block alive? | §1.4 completes; identity `0x4831xxxx` |
| P1 | Output order, length, status | NV12 (format 1) grey IDR. The buffer starts `00 00 00 01` or `00 00 01` and then a type-5 NAL. swreg53 / 8, the NAL table and the pattern check agree; macroblock count is right. Try the other output swaps only if the start code is scrambled |
| P2 | RGB format, row length, input swap | BGRA with a padded stride. Format 7 then 6; row length in pixels then bytes; swap 32 only. Pass when the decoded corners and colours are in place. Pixel pairs exchanged means the wrong 32-bit swap; R and B exchanged means wrong masks |
| P3 | Colour range | Black, white, red, green, blue decode to the §3.5 values. Black at 16 means limited range |
| P4 | Slice header | Parse the slice with the SPS and PPS of §3.8. Use `frame_num` `0x5a5a` on a P picture and `idr_pic_id` 9 on an IDR, in captures not meant for decoding: both must appear at their widths, with no picture-order bits after them, and the deblocking fields after `slice_qp_delta` |
| P5 | Emulation prevention | Noise at QP 10: no `00 00 00`, `00 00 01` or `00 00 02` inside the NAL |
| P6 | References | 1 IDR and 100 P pictures of a moving gradient; the last decoded picture is as close to its source as the first, so there is no drift |
| P7 | Overrun | Fill the reconstruction guard pages with a pattern: unchanged |
| P8 | Buffer full | Capacity of 4096 bytes on noise: bit 5, no write past the limit, and the next IDR is good after recovery |
| P9 | Speed | Time from start to interrupt at 1696x1080 and 1920x1080; expect at most about 30 and 34 ms at 400 MHz |

Outcomes on the board `[VERIFIED-HW]`:

| Probe | Outcome |
| --- | --- |
| P0 | pass: identity `0x3a12_2158`, configuration `0x1f52_2780`, MMU status `0x18` (bypass) |
| P1 | pass with output swap `0x1c00_0000`: swreg53 / 8, the NAL table and the bytes written agree (107 bytes); 96 of 96 macroblocks; swreg109 = `0x1403`, cleared by `0x1200`; average QP equals the fixed QP. With swreg59 bit 15 set the same picture is 103 bytes, without `00 00 00 01` |
| P2 | pass: format 7, row length in pixels, swap 32 only. 304 bytes, the same as the picture given as NV12; format 6 takes 982 to 16028 bytes |
| P3 | pass: white, black, red, green, blue and grey bars decode in VideoToolbox to exactly the §3.5 values, so there is no offset and no R/B exchange |
| P4 | pass: `idr_pic_id` 9 and `frame_num` `0x5a5a` read back at their widths, and VideoToolbox decodes IDR and P pictures of the desktop |
| P7 | pass at 192x128 and 1696x1080 |
| P5, P6, P8, P9 | not run as such. Desktop pictures at 1696x1080 took 14.0 ms (IDR, 75465 bytes) and 17.3 ms (P, 69012 bytes) |

A still 1696x1080 desktop with the costs of §3.9, one IDR at QP 26 and then P pictures at QP 23, 20, 18, 18, 18: 34820, then 6581, 14608, 14554, 1442 and 135 bytes. With every cost at 0: 75456, then 75875, 81792, 82469, 72501 and 65739 bytes.

Decode with two independent decoders, one of them VideoToolbox. If P2 fails for every combination, use §4.

---

## 7. CPU H.264 removal audit

Line numbers are as of this card's base commit.

### 7.1 Remove or change

| File | Now | Stage B |
| --- | --- | --- |
| `os/desklink/src/h264_ipcm.rs` | the CPU encoder and its test | **delete** |
| `os/desklink/src/lib.rs:6` | `pub mod h264_ipcm` | delete the line |
| `os/desklink/src/encoder.rs` | `impl VideoEncoder for H264IpcmEncoder` (81..), `HwH264Encoder.fallback` and its backoff (127..210), I_PCM tests | delete the impl and fallback; return errors (§7.2) |
| `os/desklink/src/server.rs:84` | default `create_encoder` builds the CPU encoder | return `Err` "no hardware H.264 encoder" |
| `os/desklink/src/server.rs:859, 1059, 1121` | tests of the fallback and of cursor-only frames | use a mock hardware backend; assert the error path |
| `os/desklink/domain/main.rs:5, 10, 125` | module, import, `None =>` arm | delete; `None` becomes the same `Err` |
| `os/relax_host/src/mali_video_bridge.rs` | CPU encoder that reports itself as `KIND_RK3399_VEPU` with `zero_copy_surface` | rewrite over the VEPU; no CPU pixel copy |
| `os/relax_host/src/gop_desklink.rs:9, 188, 192` | uses the encoder's constructor as a size check, then serves with the default encoder | plain size check; do not start the server without a hardware encoder |
| `os/relax_host/tests/mali_hwenc.rs` | compares with CPU encoder output | keep the ownership, `EAGAIN` and stride checks over a mock VEPU |
| `os/video_codec/src/rk3399_vpu.rs`, `tests/codec_tests.rs` | wrong register maps | §5 |
| `os/platforms/x86_64/nv/src/nvenc.rs:~855..960` | **a second CPU I_PCM encoder**, inside the NVENC mock (`test` or `mock-hw`) | see §7.3 |
| `os/platforms/x86_64/nv/src/nvenc.rs:200, 1139` | comments naming `h264_ipcm` | reword |
| `os/tools/boot_node_makepados.sh:251`, `build_baremetal_esp.sh:164`, `kvm_test_s2c.sh:108`, `kvm_test_desklink_e2e.sh:160`, `kvm_test_r8125.sh:167` | copy `h264_ipcm.rs` into the store | drop the name, **or the scripts fail on a missing file** |

`kvm_test_r8125.sh:167` also omits `encoder`, which `domain/main.rs` needs. Check that list while editing it.

### 7.2 Behaviour without a hardware encoder

- **No encoder at session start:** `create_encoder` returns `Err`. `server.rs:648` calls it before `Welcome` and today would just drop the connection; send the existing `ServerMsg::Refused { reason }` first, so the viewer can say why.
- **`mkp_hwenc_caps`** keeps answering "no encoder"; encode calls return `-EOPNOTSUPP` (95).
- **An encode fails:** send nothing for that picture, keep the viewer's last picture, and make the next attempt an IDR. Retry with a growing delay, and end the session with `ServerMsg::Bye { reason }` if the hardware stays down.
- `VideoEncoder::encode_frame` returns a plain tuple today and cannot report failure; it needs a `Result`.
- `-EAGAIN` (no new frame, or a resize in flight) stays a skipped picture, not a failure. The current `HwH264Encoder::submit` treats every error alike.

### 7.3 Decisions for the maintainer

1. **x86 firmware display (`cpu-gop`) and KVM guests lose Desk Link video**, since they have no hardware encoder. `kvm_test_desklink_e2e.sh` relies on a picture arriving; it needs a mock backend or must assert the refusal.
2. **The NVENC mock** is a CPU H.264 encoder. The `cpu-gop` feature turns on `mock-hw`, so it is compiled into that image, not only into tests. Emitting a fixed test payload would satisfy "no CPU H.264 encoders".
3. **System codecs in `platform/video`:** `linux_encoder.rs` uses GStreamer `x264enc`, `windows_encoder.rs` and `windows_stream_encoder.rs` can use Microsoft's software encoder, and `linux_stream_decoder.rs` prefers a software H.264 decoder. These are external libraries on hosted platforms, not our code. They are outside this strip unless the rule is meant to cover them.

### 7.4 Not encoders; leave alone

- `os/video_codec/src/h264/`: SPS, PPS and slice-header parsing for hardware decode. There is no CPU H.264 decoder in `os/`.
- `os/platforms/apple/drivers/apple_avd/src/bprobe.rs`: writes a small synthetic clip for the hardware decoder's self-test.
- `libs/mp4_write`, `libs/mp4_index`, `libs/mp4_session`, `platform/video/tests/fragmented_tracks.rs`: `ipcm` there is the MP4 tag for **PCM audio**.
- `libs/web/runtime/tests/media_progressive/fixture.rs`: a fixed test clip.
