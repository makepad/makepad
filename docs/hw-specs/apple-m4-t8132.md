# Apple Silicon M4 (`apple,t8132`) Hardware Interface & Provenance Card

- **Target ID / Silicon:** Apple M4 (`apple,t8132`, `Donan-P` / `Donan-E` clusters; 16 KiB architectural pages)
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md)
- **Permitted Sources:** ARM Architecture Reference Manual (ARMv8/ARMv9), USB/DWC3/CDC-ACM and DisplayPort/HDMI/E-DDC specifications, live boot/MMIO/ADT/wire probes on owned M4 hardware, Apple's documented `1TR` `kmutil` / `bputil` boot policy tooling, and [`os/docs/hw/apple/`](../../os/docs/hw/apple/README.md).

---

## 1. Zero Vendor Firmware Redistribution Boundary

MakepadOS **never** bundles, embeds, commits, or redistributes any Apple firmware or proprietary data:

- `iBoot`, `1TR` (One True Recovery), `SPTM` / `GL2` firmware, `LocalPolicy` signatures, live Apple Device Trees (`ADT`), and coprocessor firmwares (`DCP`, `SMC`, `ANS2`, `SEP`) remain exclusively on the owner's physical Mac.
- Stage-1 and kernel crates consume the firmware-supplied `AppleBootArgs` and live `ADT` in RAM at boot without shipping any extracted Apple binaries or trees in the repository.

---

## 2. Authorised 1TR `kmutil configure-boot` Stage-1 Handoff

- **Owner-authorised boot configuration:** MakepadOS configures a custom Stage-1 image exclusively via Apple's documented `1TR` workflow (`bputil` permissive security configuration + `kmutil configure-boot -v <sys_vol> -c <stage1>`), preserving macOS and Apple's Secure Boot / LocalPolicy trust chain untouched.
- **Stage-1 image layout (`apple_macho`):**
  - Six 16 KiB-aligned `SPTM` BootKC Mach-O segments (`__TEXT`, `__TEXT_EXEC`, `__TEXT_BOOT_EXEC`, `__PRELINK_INFO`, `__DATA`, `__LINKEDIT`) — or raw format (`kmutil configure-boot --raw --entry-point 2048 --lowest-virtual-address 0`), sharing identical bytes from offset `0x1000`.
  - `_start` opens `__TEXT_BOOT_EXEC` (one 16 KiB page), masks `DAIF`, captures `x0` (`AppleBootArgs` physical/virtual pointer), locates its runtime base via `adr`, applies `R_AARCH64_RELATIVE` relocations into file-backed `__DATA`, enables FP/SIMD (`CPACR_EL1` / `CPTR_EL2`), installs guarded `VBAR` (`stage1_io_vectors`) before running Rust, and probes addresses with `AT S1E{1,2}{R,W}` before dereferencing pointers under `SPTM`/`GL2` or `EL2`.
- **`AppleBootArgs` handoff (`0x000..0x2E0`):** Supplies `virt_base`, `phys_base`, `mem_size`, `top_of_kernel_data`, `device_tree_va`, `device_tree_len`, `command_line`, and framebuffer descriptor (`AppleBootVideo`: physical `base_addr`, `row_bytes`, `width`, `height`, pixel depth including `30 bpp` `X2R10G10B10`, `24/32 bpp` `X8R8G8B8`, `16 bpp` `R5G6B5`, `64 bpp` `Rgba16F`).

---

## 3. CPU, 16 KiB Paging, Memory Reservations & Idle Discipline

- **16 KiB translation regime:**
  - `TCR_EL1.TG0 = 2`, `TG1 = 1` (`16,384`-byte pages, `2,048` eight-byte descriptors per table: `L3 [24:14]`, `L2 [35:25]`, `L1 [46:36]`, with `L0` above bit 46).
  - Boot and kernel strictly enforce `W^X` (no writable+executable pages; JIT uses split `JitRx`/`JitRw` aliases with `sync_jit_icache`).
- **Firmware / CTRRv3 / Carveout Memory Reservation:**
  - Before initializing the frame allocator (`mm_heap`) or direct map, `apple_adt` and `apple_stage1` parse `/chosen/carveout-memory-map` (`region-id-*`), `/chosen/exclave-memory-map`, `/chosen/memory-map`, and `reserved-memory`, merging firmware carveouts, CTRR/SPTM protected spans, framebuffer, Stage-1/kernel spans, and FDT into `reserved-memory`.
  - Chainload and kernel boot reject any memory map that drops or overlaps live firmware or scanout reservations (`dropped != 0` is fatal).
- **Early SMP (`spin-table` and native wake):**
  - Secondaries boot one at a time via the FDT `spin-table` release address (or unlocked native `RVBAR` + `PMGR` registers where available), drop to `EL1`, install the boot CPU's 16 KiB tables and private 64 KiB stack, and support cooperative parking via `wfe` (`PARK_MAGIC`).
- **`wfe`-only idle & timer-polling invariant:**
  - Wait/halt loops (`apple_stage1::arch::halt`, entry parking, `apple_smp` parking, `apple_wdt` halt, `psci`) use **`wfe`** (never `wfit`, and avoid blocking `wfi` when USB/Ethernet polling is active).
  - Because `iBoot` leaves Apple's EL2 timer-FIQ gate closed on handoff, EL1 timer FIQs may not wake `wfi`; active bring-up polls `CNTVCT_EL0` / `CNTPCT_EL0` directly against `CNTFRQ_EL0`.

---

## 4. AIC3, DART IOMMU, USB-CDC & Display Architecture Overview

- **Interrupt Controller (`apple,t8132-aic3`, `AIC3` family; `AIC1`/`AIC2` compatible layers):** `[DT-VERIFIED]` `[VERIFIED-HW]`
  - Two named `reg` resources on `t8132`: `core` at `0x381000000` (`0x1cc000` bytes) and `event` at `0x381040000` (`0x4000` bytes).
  - Reading the `event` register acknowledges and pops `(die, type, number)` (`type == 1` for external IRQs).
  - Timers (`CNTP_CTL_EL0` / `CNTV_CTL_EL0`) signal FIQ separately and must be masked or re-armed before dispatch.
  - Fast IPI system registers: local request `S3_5_C15_C0_0`, global request `S3_5_C15_C0_1`, status/ack `S3_5_C15_C1_1`.
- **DART IOMMU (`apple,t8132-dart`, `apple,t8110-dart` profile):** `[DT-VERIFIED]` `[VERIFIED-HW]`
  - 16 KiB I/O page tables (2-level V2 PTE format on display DARTs) with hardware-enforced stream IDs (`ENABLE_STREAMS`, `DISABLE_STREAMS`, `TLB_CMD` flush with busy wait, `ERROR` / `ERROR_ADDR_LO/HI` fault reporting).
  - Every DMA master (`DWC3` USB, `ANS2` NVMe, `DCP`, `PCIe`) must bind and flush its DART stream before DMA descriptors are exposed.
- **USB-C CDC-ACM & Hotload Console (`DWC3` behind DART):** `[VERIFIED-HW]`
  - Stage-1 brings up the firmware-selected `DWC3` controller in device mode using 16 KiB DART-mapped DMA slabs and TRB rings (`EP0` + Bulk IN/OUT CDC-ACM), exposing live boot console logs and authenticated `KernelKexec` (`Image` + FDT) hotload.
- **Display & DCP (`simple-framebuffer` + `apple,t8132-dcp`):** `[VERIFIED-HW]`
  - Early boot renders to the physical `simple-framebuffer` (`x2r10g10b10` / `x8r8g8b8`) with explicit `dc cvac` + `dsb sy` cache cleaning.
  - Runtime display uses two distinct protocols over the `DCP` RTKit v12 ASCv6 mailbox: **AFKEPV2** ring-buffer endpoints (`0x20..0x2d`, including `0x2a` `dcpdptx-port-epic` for DPTX/PHY control) and **`ep=0x37`** (`DCPLink` shared-memory IOMFB RPC transport, non-AFK), requiring explicit IOMFB + AFK + RTKit quiesce confirmation and DART snapshot restoration before warm `KernelKexec`.

---

## 5. Display Coprocessor Hardware Topology, DART SIDs & `dptx-phy` (`t8132`)

### 5.1 Display Pipes, ASC Mailboxes & DART Bindings `[DT-VERIFIED]` `[VERIFIED-HW]`

Live hardware probes enumerate three `iop,ascwrap-v6` display coprocessor nodes (`ufp=0, 1, 2`):

| `ufp` | ASC Base | `dart-dcp` Base / SIDs | `dart-disp` Base / SIDs | Observed Live Role |
|---:|---:|---|---|---|
| `0` (`dispextE`) | `0x30ae00000` | `0x30a340000` — primary SID `23` (`27` remaps to `23`) | `0x30a300000` — primary SID `0` (`1,2,5,6,7,8,9,10` remap to `0`); secondary PIO-DMA SID `16` (`[DT-VERIFIED]`) | Active external HDMI scanout pipe on boot (`scan l2 valid=1` holds boot FB) |
| `1` | `0x286e00000` | `0x286340000` — SID `23` (`27 -> 23`) | `0x286300000` — SID `0` (`1,2,5..10 -> 0`) | Idle external pipe (`scan l2 valid=0`) |
| `2` | `0x48ae00000` | `0x48a340000` — SID `23` (`27 -> 23`) | `0x48a300000` — SID `0` (`1,2,5..10 -> 0`) | Idle pipe (`scan l2 valid=0`) |

- **DART Window & Parameters (`ufp=0`):** `[VERIFIED-HW]`
  - Both `dart-dcp` and `dart-disp` cover the 64 GiB IOVA span `[0x10000000000, 0x11000000000)` (`42`-bit VA / `42`-bit PA, `32` SIDs, locked `config = 0x1ff` / `0x1f9`, 2-level 16 KiB V2 page tables).
  - Framebuffer buffers presented to IOMFB must be 16 KiB page-aligned and dual-mapped: into `dart-disp` SID `0` (scanout DMA fetch) and `dart-dcp` SID `23` (firmware surface mapping when requested in swap records).
- **PMGR Auto-PM Detection:** `[VERIFIED-HW]`
  - Live `ufp=0..2` pipe PMGR domains may report `[0xff, 0x20ff, 0x1000030f]` (all-on bit `0xf0` on initial domains and auto-PM enabled `0x1000_000f` on the final domain) instead of unconditional `0xf0` across every entry.
- **RTKit Warm-Boot Re-entry Invariant:** `[VERIFIED-HW]`
  - On warm entry with `ASC CPU_CONTROL = 0x10` (`RUN` already set), if an endpoint-0 `HELLO` message (`type=1`) is not already in the inbox, the host sends `IOP_PWR_STATE(PWR_INIT)` before completing the RTKit v12 handshake.
  - DCP firmware retains cumulative AFK endpoint allocations across warm RTKit quiesce and can hang `AP_PWR_STATE(QUIESCED)` once cumulative allocations reach `64`.

### 5.2 RTKit Endpoint Map on `ufp=0, 1` `[VERIFIED-HW]`

Observed RTKit v12 endpoints `[00, 01, 02, 03, 04, 08, 0a, 20, 22, 23, 24, 25, 26, 27, 28, 29, 2a, 2b, 2c, 2d, 37]`:

| RTKit EP | Transport | Announced Service Channels (`ufp=0` live) | Role |
|---:|---|---|---|
| `0x20` | AFKEPV2 | `powerlog-service`, `system` | System / power logging (kept closed during HDMI bring-up) |
| `0x22` | AFKEPV2 | `dcpexpert-service` | Expert diagnostics (note: **not** `0x37`) |
| `0x23` | AFKEPV2 | `disp0-service` | Legacy/internal service channel (kept closed by host during external scanout) |
| `0x24` | AFKEPV2 | `ch=9` `dispextE:dcpav-controller-epic:`, `ch=11` `dispextE:dcpdp-controller-epic:`, `ch=13` `dispextE:dcpav-controller-epic:`, `ch=15` `dispextE:dcpdp-controller-epic:` | AV/DP controllers (two controller pairs: unit 0 on `ch=9,11` and unit 1 on `ch=13,15`) |
| `0x25` | AFKEPV2 | *(none observed at startup)* | Reserved AFK endpoint |
| `0x26` | AFKEPV2 | `ch=1` `disp0:dcpav-sac-epic:0` | SAC / audio control |
| `0x27` | AFKEPV2 | `dcpav-device-epic`, `dcpdp-device-epic` | AV/DP device proxy (DPCD/AUX properties) |
| `0x28` | AFKEPV2 | `dcpav-service-epic`, `dcpdp-service-epic` | AV/DP link service |
| `0x29` | AFKEPV2 | `dcpav-cec-interface-epic`, `dcpav-video-interface-epic`, `dcpav-audio-interface-epic` | CEC, video (mode copy fallback), and audio interfaces |
| `0x2a` | AFKEPV2 | `ch=1` `dispextE:dcpdptx-port-epic:0`, `ch=3` `dispextE:dcpdptx-port-epic:1` | **Primary DPTX remote port control** (DCP->AP PHY/HPD/link-training RPCs & AP->DCP port notifications) |
| `0x2b` | AFKEPV2 | `ch=1` `dispextE:dcpdptx-hdcp-interface`, `ch=3` `dispextE:dcpdptx-hdcp-interface` | HDCP port interfaces |
| `0x2c` | AFKEPV2 | *(none observed at startup)* | Reserved AFK endpoint |
| `0x2d` | AFKEPV2 | `ch=1` `md-manager` | Memory descriptor manager |
| **`0x37`** | **DCPLink** | Direct 64-bit mailbox + `0xc0000` shared memory (non-AFK) | **IOMFB RPC & Swap Transport** |

### 5.3 `dptx-phy`, Crossbar & HDMI HPD GPIO Hardware `[DT-VERIFIED]` `[VERIFIED-HW]`

- **Crossbar & Route Graph (`display-crossbar0`, `t8132`):** `[DT-VERIFIED]` `[VERIFIED-HW]`
  - Upstream ports (`ufp-endpoints`): `dispext0`, `dispext1`, `dispext2`, `dispext3`, `scodec0`.
  - Downstream ports (`dfp-endpoints`): index `0..5` = `atc0`, `atc1`, `atc2`, `atc3`, `lpdptx`, `dptx`.
  - Physical HDMI routes `ufp0,0` (`dispext0` pipe 0) to `dfp4,0` (`dp-switch-dfp-endpoint = 4`, `port-type = 6` HDMI, `port-number = 1`).
- **HDMI HPD & PCON GPIOs (`dp2hdmi-gpio0`):** `[DT-VERIFIED]` `[VERIFIED-HW]`
  - `hdmi_hpd` pin register at `0x3908240a4` (bit 0 = HPD input state; observed `raw = 0x00074b81`, `hpd = 1` with display connected).
  - Companion pins present in ADT: `function-reset`, `function-dp2hdmi_pwr_en`, `function-hdmi_pwr_en`, `function-hdmi_cec_en`; `pcon-stays-on = 1`.
- **`dptx-phy` MMIO Windows (`dptx-phy,t8122`):** `[DT-VERIFIED]` `[VERIFIED-HW]`
  - `reg[0]` (`block1`): `0x39a740000`, size `0x10000` (64 KiB) — PLL (`0x1000..0x22a4`), common PHY (`0x4000..0x4228`), 4 lanes (`0x5000..0x8244` at stride `0x1000`), AUX (`0xd000..0xd408`).
  - `reg[1]` (`block0`): `0x39a700000`, size `0x4000` (16 KiB) — wrapper control (`+0x00` version/status, `+0x10` UFP source select `[3:0]`, `+0x48` power groups, `+0xa0` shadow latch).
  - Before PHY activation on boot (after enabling the `dptx-phy` PMGR clock/power gate `0x300 -> 0x3ff`), live hardware reads `block0[0x00] = 0x400`, `block0[0x10] = 0x0`, `block0[0x48] = 0x444`, `block1[0x00] = 0x2`, `block1[0x10] = 0x0`.
- **Verified `dptx-phy` Register Programming Sequence (`[PROVISIONAL]` where not all rate transitions were exercised live):**
  - **Power groups (`block0 + 0x48`):** For PLL (`0x10, 0x20, 0x40`), AUX (`0x100, 0x200, 0x400`), PHY (`0x1, 0x2, 0x4`): set `bit0`, wait 1 us, set `bit1`, wait 1 us, clear `bit2`, wait 1 us (`[VERIFIED-HW]` moves `pwr` `0x444 -> 0x333`).
  - **Source select:** RMW `block0 + 0x10` bits `[3:0]` = `ufp_index & 0xf`.
  - **PLL/common/lane tunables (`block1`):**
    - `0x2014`: mask `0x00ff_0000`, val `0x30 << 16`; `0x20b8`: mask `0x000f_0000`, val `0x5 << 16`.
    - `0x2220`: clear `0x7`; `0x222c`: set `0x800`, set `0x100`; `0x2230`: mask `0x003e_0000`, val `0x10 << 17`; `0x2278`: clear `0x0800_0000`; `0x22a4`: set `0x1`.
    - If DT specifies `require-aux-phy-wa` (or on verified `apple,t8132` / `apple,j773g` hardware when the synthesized FDT PHY node omits that property `[VERIFIED-HW]`): `0x404c` (`0x7e <- 0x17 << 1`, `0x1 <- 1`), `0xd408` (`0xf8 <- 0x8 << 3`, `0x4 <- 0x4`, `0x1 <- 1`), `0xd00c` (`0x20 <- 0`, `0x7c0 <- 0xb << 6`), `0xd000` (`0x1f8 <- 0x8 << 3`, `0x4 <- 0x4`).
    - Per lane `i = 0..3` (`0x5040 + i * 0x1000`): mask `0x00f0_0000` write `0`, then `0x2 << 20`, then set `0x0008_0000`; `0x5244 + i * 0x1000`: clear `0x10`.
  - **PLL configure & activate (`block1`):** `0x2218 |= 0x1`, `0x2234 &= ~0x3`, `0x2200 |= 0x2`, `0x1000 &= ~0x2`, `0x4004 |= 0x8`; then for `i = 0..3` set `0x200` at `0x5000 + i * 0x1000`, wait 1 us, configure active lanes, clear `0xd000` bit `0` (AUX power up).
  - **Active lane count (`0..4`):** Set `block1 + 0x4000` bit `0x0400_0000`; for `i = 0..3`, clear/set `0x200` at `0x5000 + i * 0x1000` (`0` = active, `1` = disabled), wait 1 us, clear/set `0x100` similarly; if `lanes != 0`, clear `0x0400_0000` at `block1 + 0x4000`.
  - **Impedance calibration (`block1`, `[VERIFIED-HW]` returns `imp_ok=true, cal_code=0x2b`):** Clear then set `0x4224` bit `0x1`; write `0x4200` mask `0x3f0` with `0x3c << 4`, set `0x4200` bit `0x1`, poll `0x4204` bit `0x1 == 1` (up to 2 ms), clear `0x4200` bit `0x1`, read `cal_code = (reg(0x4210) >> 18) & 0x7f`, write `0x4228` bits `[22:16] = cal_code` and set bit `0x8000`.
  - **PLL link-rate table (`rate_code` -> `(r20b0, f_0, f_c, f_18, f_1c)`):** `[PROVISIONAL]`
    - `0x06` (1.62 Gbps RBR, half-rate): `(0x21c, 2, 0x0000, 5, 0x13)`
    - `0x0a` (2.70 Gbps HBR, half-rate): `(0x1c2, 2, 0x1fff, 5, 0x09)`
    - `0x14` (5.40 Gbps HBR2): `(0x1c2, 0, 0x1fff, 5, 0x04)`
    - `0x1e` (8.10 Gbps HBR3): `(0x2a3, 0, 0x2ffd, 6, 0x04)`
    - Rate update writes `0x20b0/0x20b4/0x20b8/0x2220 (downspread bit 0x80)/0x222c/0x2000 (bit 29 = !half)/0x201c (bit 5 = !half)`, cycles `block0 + 0xa0` shadow bits (`0x4`, `0x4_0000`, `0x8_0000`, `0x8`), executes PLL power-up (`0x100c` bits `0x7`, toggle `0x8`, poll `0x1014` bit `0x1 == 1` & `0x1008` bit `0x8 == 0`) and common PHY power-up (`0x5010 + i*0x1000` bits `[29:27] = 3`, `0x4000` bits `0x0100_0000 | 0x0200_0000 | 0x40`, `0x4004` bit `0x8`, clear `0x4004` bit `0x1`).

---

## 6. `AFKEPV2` & `DCPAVIPC` (`'ipcx'`) Wire Protocol (`ep=0x20..0x2d`)

### 6.1 Classic QE Ring & `AFKEPV2` Packet Header `[VERIFIED-HW]`

- **Ring Format (`flags = 0x0007_0006`):**
  - 16-byte queue entry header: `+0x00 u32 magic = 0x2050_4f49` (`'IOP '`), `+0x04 u32 payload_size`, `+0x08 u64 0`.
  - Doorbell message (`0x85` type): `old_wptr | (new_wptr << 16) | (rptr << 32)`.
- **V2 Packet Header (`+0x00..+0x07`, 8 bytes):**
  - `+0x00 u8 seq`
  - `+0x01 u8 flags` (`0` on AP->DCP TX)
  - `+0x02 u16 channel` (`0` for internal endpoint control; nonzero for service channels)
  - `+0x04 u32 body_len` (byte length after the 8-byte header; **must be `4` for channel-0 control packets**, never `0`)
- **Channel 0 Internal Control (`channel == 0`, `body_len = 4`, payload `u32 opcode @ +0x08`):**
  - Host sends `opcode = 4` (`AP_READY`) after ring init; receiving `opcode = 4` from DCP triggers host reply `opcode = 5` (`INIT_DONE`), and receiving `opcode = 5` completes channel-0 initialization.

### 6.2 EPIC Service Header & `DCPAVIPC` (`'ipcx'`) Framing `[VERIFIED-HW]` `[PROVISIONAL]`

For nonzero channels (`len >= 0x18`):
- **EPIC Service Header (`+0x08..+0x17`):**
  - `+0x08 u64 token`
  - `+0x10 u8 subtype`: `0x11` = `Publish`, `0x12` = `OpenReport`, `0x13` = `CloseReport`, `0xc0` = `DCPAVIPC`
  - `+0x11 u8 category`: `0` = Report, `1` = Command, `2` = Response
  - `+0x12 u8 flags`: `1` on `OpenReport` (`0x12`) / `CloseReport` (`0x13`), where total packet body is `16` bytes (`token` + `subtype/cat/flags` + 5 zero bytes)
- **Command / Response Envelope (`+0x18..+0x1f`, present when `subtype == 0xc0` and `category != 0`):**
  - `+0x18 u8 env_flags` (bit 0 = `1` marks out-of-line descriptor, carrying `>= 24` bytes at `+0x20` instead of inline `'ipcx'`)
  - `+0x19 u8 correlation` (echoed by responder)
  - `+0x1c u32 word` (command: response capacity `>= 0x40 + payload.len()`; response: IOReturn envelope status, `0` = OK)
  - *Note:* When `category == 0` (`Report`), there is no 8-byte `+0x18..+0x1f` command envelope: the `0x40`-byte `'ipcx'` header begins directly at packet offset `+0x18` (`[VERIFIED-HW]`).
- **Inline `'ipcx'` Header (`0x40` bytes, starting at `+0x20` for commands/responses or `+0x18` for reports):**
  - `+0x02 u16 flags` (bit 0: variable-length payload permitted `payload_len >= expected`; other command-specific flags `2`/`4`/`8`)
  - `+0x04 u32 cmd`
  - `+0x08 u32 payload_len` (`ipcx_bytes == 0x40 + payload_len`)
  - `+0x0c u32 magic` = `0x6970_6378` (`'ipcx'` LE)
  - `+0x40 ..` payload bytes (inside a full command/response packet, payload starts at packet offset `+0x60`; inside a report, at `+0x58`).

### 6.3 `dcpdptx-port-epic` (`ep=0x2a`) Command Set `[PROVISIONAL]` `[VERIFIED-HW]`

**27 DCP->AP commands (`cmd = 0..26`):**

| `cmd` | Name | Payload Len | Key Offsets (payload-relative) & Semantics |
|---:|---|---:|---|
| `0` | `Activate` | `0x10` | `status @ +0x00` (`0`); activates port/PHY (`[VERIFIED-HW]` seen on `ch=3`) |
| `1` | `Deactivate` | `0x10` | `status @ +0x00` (`0`); deactivates port (`[VERIFIED-HW]` seen on `ch=1`) |
| `2` | `GetMaxDriveSettings` | `0x20` | `status @ +0x00`; max settings `u64 @ +0x10` (`3 << 32`), `u32 @ +0x18` (`3`) |
| `3` | `SetDriveSettings` | `0x20` | `status @ +0x00`; `u32 count @ +0x10`, `count * 12` bytes @ `+0x20` |
| `4` | `GetDriveSettings` | `0x20` | `u32 count @ +0x00` in; `status @ +0x10`; `count * 12` bytes out @ `+0x20` |
| `5` | `WillChangeLinkConfiguration` | `0x10` | `status @ +0x00` |
| `6` | `DidChangeLinkConfiguration` | `0x10` | `status @ +0x00` |
| `7` | `GetMaxLinkRate` | `0x20` | `status @ +0x00`; `u64 rate @ +0x10` (`0x1e` = HBR3) |
| `8` | `GetLinkRate` | `0x20` | `status @ +0x00`; `u8 rate @ +0x10` (`0x1e`) |
| `9` | `SetLinkRate` | `0x20` | `status @ +0x00`; `u8 rate @ +0x10` (`0x06/0x0a/0x14/0x1e/0`) |
| `10` | `GetMaxLaneCount` | `0x20` | `status @ +0x00`; `u64 count @ +0x10` (`4`) (`[VERIFIED-HW]` seen on `ch=3`) |
| `11` | `GetActiveLaneCount` | `0x20` | `status @ +0x00`; `u64 count @ +0x10` |
| `12` | `SetActiveLaneCount` | `0x20` | `status @ +0x00`; `u32 count @ +0x10` (`0,1,2,4`) |
| `13` | `GetSupportsDownspread` | `0x30` | `u8 rate @ +0x00` in; `status @ +0x10`; `u8 supported @ +0x20` |
| `14` | `GetDownspread` | `0x20` | `status @ +0x00`; `u8 enabled @ +0x10` |
| `15` | `SetDownspread` | `0x20` | `status @ +0x00`; `u64 enabled @ +0x10` |
| `16` | `GetSupportsLaneMapping` | `0x20` | `status @ +0x00`; `u64 supported @ +0x10` (`0`) |
| `17` | `SetLaneMap` | `0x20` | `u64 map @ +0x00` in; `status @ +0x10` |
| `18` | `GetSupportsHPD` | `0x20` | `status @ +0x00`; `u64 supported @ +0x10` (`1`) (`[VERIFIED-HW]` seen on `ch=1,3`) |
| `19` | `ForceHotPlugDetect` | `0x10` | `status @ +0x00` |
| `20` | `InactiveSinkDetected` | `0x10` | `status @ +0x00` |
| `21` | `SetDisplayHints` | `0xa0` | `0..0x6c` hints in; zeroed/status-out `+0x70..+0x90`, `status @ +0x90` |
| `22` | `DeviceNotResponding` | `0x10` | `status @ +0x00` (`[VERIFIED-HW]` seen on `ch=3`) |
| `23` | `DeviceBusyTimeout` | `0x10` | `status @ +0x00` |
| `24` | `DeviceNotStarted` | `0x10` | `status @ +0x00` |
| `25` | `SetResourceAvailable` | `0x20` | `status @ +0x00`; `u64 avail @ +0x10` |
| `26` | `GetVirtualDeviceMode` | `0x20` | `status @ +0x00`; `u64 mode @ +0x10` (`0`) (`[VERIFIED-HW]` seen on `ch=1,3`) |

**AP->DCP Commands on `ep=0x24`, `0x26`, `0x29`, `0x2a`, `0x2b` (`[PROVISIONAL]`/`[VERIFIED-HW]`):**
- `ep=0x2a` (`dcpdptx-port-epic`):
  - `cmd=4` (`plen=0x20, flags=0`): Open
  - `cmd=5` (`plen=0x10, flags=0`): Close
  - `cmd=6` (`plen=0x10, flags=0`): `SetPowerState` (power=1 uses `cmd=6, plen=0x10` with zeroed args when enabled, `[PROVISIONAL]`)
  - `cmd=7` (`plen=0x10, flags=8`): `DisplayRelease`
  - `cmd=8` (`plen=0x20, flags=8`): `HotPlugDetectChange` (`u64 state @ payload + 0x10`, `[VERIFIED-HW]` returns `p10=1`)
  - `cmd=9` (`plen=0x10, flags=8`): `InterruptRequest` (`[VERIFIED-HW]` returns `status=0`)
  - `cmd=11` (`plen=0x20, flags=0`): `ConnectTo` (`u64 PortAttributes @ payload + 0x00`, `[VERIFIED-HW]` returns `status=0`)
  - `cmd=12` (`plen=0x30, flags=0`): `ValidateConnection` (`u64 PortAttributes @ payload + 0x00`, output return code @ `payload + 0x10`, status @ `payload + 0x20`)
- **`PortAttributes` 64-bit layout (`[PROVISIONAL]`):**
  - `[7:0]` `u8 role` (`1` = DFP), `[15:8]` `u8 supportsHPD`, `[31:16]` `u16 portType`, `[35:32]` `port` (`0`), `[39:36]` `endpoint` (`4` = `dptx-phy`), `[41:40]` `domain` (`0`), `[47]` `addressValid` (`1`). *Open gap:* passing `0x0000_8040_0001_0101` to `ValidateConnection` returned `p10 = 0xe000_02c2` (`kIOReturnBadArgument`) on live hardware (`[VERIFIED-HW]`); note `dptx-phy` reports `"port-type" = 6` (HDMI) in hardware registries while `portType=1` was sent.
- `ep=0x24` (`dcpav-controller-epic`): `cmd=6` (`plen=0x20, flags=0`), `u64 state @ +0x10` (`1` = on -> `[VERIFIED-HW]` returns `status=0, p10=1`).
- `ep=0x26` (`dcpav-sac-epic`): `cmd=7` (`plen=0x10, flags=0`), `BootComplete` (`[VERIFIED-HW]` returns `status=0`).
- `ep=0x29` (`dcpav-video-interface-epic`): `cmd=0x1f` (`copyTimingElements`, `plen=0x10`), `cmd=0x20` (`copyColorElements`, `plen=0x10`) `[PROVISIONAL]`.
- `ep=0x2b` (`dcpdptx-hdcp-interface`): `cmd=6` (`plen=0x20, flags=4`), `u64 hdcp_fuse_mask @ +0x10` (`0` disables HDCP -> `[VERIFIED-HW]` returns `status=0`).
- Standard IOReturn constants seen: `0xe000_02c2` (`kIOReturnBadArgument`), `0xe000_02c7` (`kIOReturnUnsupported`).

---

## 7. `ep=0x37` Direct IOMFB Link (`DCPLink`) Protocol `[VERIFIED-HW]`

Non-AFK 64-bit mailbox transport backed by a single 16 KiB-aligned, zero-initialized **`0xc0000`-byte (768 KiB)** shared buffer mapped in `dart-dcp` SID `23`.

### 7.1 Shared Buffer Stream Partition (`4` UIDs `0..3`, `0x8000` bytes per stream)

| Region | Offset Range | Role (from AP perspective) |
|---|---|---|
| AP-owned TX (`owner=0`) | `uid * 0x8000` (`0x00000..0x1ffff`) | AP writes `Axxx` calls |
| DCP-owned RX/TX (`owner=1`) | `0x20000 + uid * 0x8000` (`0x20000..0x3ffff`) | AP writes nested `Axxx` calls inside DCP-owned callback |
| DCP-owned callback (`owner=1`) | `0x40000 + uid * 0x8000` (`0x40000..0x5ffff`) | AP reads fresh DCP `Dxxx` callbacks |
| AP-owned callback (`owner=0`) | `0x60000 + uid * 0x8000` (`0x60000..0x7ffff`) | AP reads DCP `Dxxx` callbacks triggered inside an AP `Axxx` call |
| Shared variables | `0x80000..0xbffff` (`0x40000`) | Pipeline shared variable window |

### 7.2 Mailbox Handshake & Class 0/1/2 Word Encoding

1. **Class 0 (Peer version + buffer announce):**
   - DCP may emit `(w & 0xc3) == 0x00` with link version in `w >> 16`.
   - AP writes 16-byte header at buffer offset `0`: `+0x00 u64 heap_iova = 0`, `+0x08 u32 heap_size = 0`, `+0x0c u32 4`.
   - AP issues `dmb sy`/`dsb sy` and sends `0x40 | (shared_iova << 16)` (bits `[47:0]` of `42`-bit IOVA fit inside `[63:16]`; `owner` bit `8 = 0`).
2. **Class 1 (CRC & alignment negotiation):**
   - DCP sends `(w & 0x03) == 0x01`: `crc = (w >> 16) as u32`, `align = ((w >> 48) as u16).max(4)`.
   - Live hardware (`ufp=0`) reported `crc = 0x413ede0c`, `align = 64` (`[VERIFIED-HW]`; host build-dependent CRC).
   - AP replies `0x01 | (4 << 48)` (advertising min alignment `4`) and reserves outgoing stream records aligned to `max(peer_align, 4)`.
   - On `t8132`, DCP may emit one Class 1 confirmation (`0x01 | 0x100 | (align << 48)`, observed `0x0040_0000_0000_0101` `[VERIFIED-HW]`) immediately after the AP's class-1 reply.
3. **Class 2 (RPC calls, nested callbacks, replies, ACKs):**
   - **Shared-memory `RpcRecord` (little-endian):**
     - `+0x00 u32 selector` (4 ASCII bytes packed big-endian into `u32`, e.g. `"A413"` = `0x4134_3133` -> wire bytes `33 31 34 41`)
     - `+0x04 u32 input_bytes`
     - `+0x08 u32 output_bytes`
     - `+0x0c ..` `input[input_bytes]`, followed immediately by `output[output_bytes]` (`total = 12 + input_bytes + output_bytes`, unrounded; unset bytes prefilled `0xaa` by host).
   - **Mailbox word encoding:**
     - Call: `0x02 | (owner << 8) | (fresh << 9) | ((uid & 0x3f) << 10) | ((offset & 0xffff) << 16) | ((total & 0xffff) << 32)` (`owner=0` AP, `owner=1` DCP; `fresh=1` when acquiring a stream, `0` when reusing the active nested stream).
     - ACK / Reply check: `(w & 0xc3) == 0x42 && ((w >> 16) & 0xffff_ffff) == 0`; `link_status = (w >> 48) as u16` (`0` = `LINK_OK`, `1` = `LINK_ERR`, `2` = `LINK_UNSUPPORTED`, `4` = `BAD_ARGUMENT`).
     - Reply word to incoming DCP callback `incoming`: `(incoming & 0xff3e) | 0x40 | ((link_status as u64) << 48)` (preserves `owner`, `fresh`, `uid`, `class=2`; sets ACK bit `0x40`; clears `offset` and `total`).
   - **Mandatory Re-entrancy Rule:** While waiting on a Class 2 ACK for an `Axxx` call, DCP sends `Dxxx` callbacks on the active stream (`0x002` in `0x60000 + uid * 0x8000`) or fresh DCP streams (`0x302` in `0x40000 + uid * 0x8000`). The wait loop MUST service incoming `Dxxx` callbacks (and allow nested `Axxx` calls on the same active stream without overwriting prior reservations) and keep servicing companion AFK endpoints (`0x24..0x2b`) to avoid mutual deadlock.

---

## 8. IOMFB `Axxx` RPCs, `Dxxx` Callbacks & Swap/Mode Wire Formats

### 8.1 Verified `Axxx` Host->DCP Selectors (`[VERIFIED-HW]`/`[PROVISIONAL]`)

| Selector | In / Out (bytes) | Verified Field Layout & Behavior |
|---|---:|---|
| `A000` `late_init_signal` | `4 / 4` | In `{u8 ok}`; Out `{u8 ok}` (`[VERIFIED-HW]` `ok=true`) |
| `A029` `setup_video_limits` | `0 / 0` | Void (`[VERIFIED-HW]` inside `D121`) |
| `A038` `get_dfb_info` | `0x2c / 0x2c` | In `{u32 fourcc @0, u64[3] @4, u32[3] @0x1c, u8 fourcc_null @0x28}`; Out same + `u8 ok @0x28` |
| `A039` `get_dfb_compression_info` | `8 / 8` | In `{u32 info @0, u8 null @4}`; Out `{u32 info @0, u8 ok @4}` |
| `A103` `get_config_frame_size` | `0xc / 8` | In `{u32 w @0, u32 h @4, u8 w_null @8, u8 h_null @9}`; Out `{u32 w @0, u32 h @4}` (`[VERIFIED-HW]`) |
| `A104` `set_config_frame_size` | `8 / 0` | In `{u32 w @0, u32 h @4}` (`[VERIFIED-HW]`) |
| `A105` `program_config_frame_size` | `0 / 0` | Void (`[VERIFIED-HW]`) |
| `A364` `getVideoDataForIDs` | `0x7c / 0x74` | In `{Timing[0x50] @0, Color[0x20] @0x50, u32 timing_id @0x70, u32 color_id @0x74, u8 flag @0x78, u8 nulls[3] @0x79}`; Out `{Timing @0, Color @0x50, u8 ok @0x70, u8 ret @0x71}` (`[PROVISIONAL]`) |
| `A385` `set_create_DFB` | `4 / 4` | In `{u8 create @0}`; Out `{u8}` (`[VERIFIED-HW]` `4/4` accepted on `t8132`) |
| `A401` `start_signal` | `0 / 4` | Out `{u8 ok @0}` (`[VERIFIED-HW]` `ok=true`, triggers `D000`/`D121`/`D572`/`D576`) |
| `A402` `stop_signal` | `0 / 0` | Void (driver detach only; calling after `A473(0)` tears down link crashes DCP on hardware `[VERIFIED-HW]`) |
| `A403` `swap_begin` | `0 / 0` | Void (`[VERIFIED-HW]` `link=0`) |
| `A406` `swap_start` | `0x10 / 8` | In `{u32 init_id @0, u64 client @4, u8 id_null @0xc}`; Out `{u32 swap_id @0, u32 status @4}` (`[VERIFIED-HW]` `swap_id=1, status=0`) |
| `A407` `swap_submit` | `0x1bd8 / 0xc` | Shared `0xe78` prefix + `6 * SurfaceContents` (`0x22c` each) + scalar tail (`0x1b80..0x1bd7`); Out `{u8 ok @0, u32 w1 @1, u32 status @5}` (`[PROVISIONAL]`) |
| `A408` `swap_submit_main` | `0xe9c / 0xc` | Shared `0xe78` prefix (`SwapRec[0x588]` + `Surface[4 * 0x22c]` + `u64 disp_iova[4] @0xe38` + `u64 dcp_iova[4] @0xe58`) + scalar tail (`0xe78..0xe91`) + null flags (`0xe92..0xe99`); Out `{u8 ok @0, u32 w1 @1, u32 status @5}` |
| `A409` `swap_submit_blitter` | `0xd48 / 4` | Blitter tail submission (`[PROVISIONAL]`) |
| `A411` `set_display_device` | `4 / 4` | In `{u32 device @0}`; Out `{u32 status @0}` (`[PROVISIONAL]`) |
| `A413` `set_digital_out_mode` | `8 / 4` | In **`{u32 color_id @0, u32 timing_id @4}`** (colour first, timing second); Out `{u32 status @0}` (`[PROVISIONAL]`) |
| `A414` `get_digital_out_state` | `8 / 8` | In `{u32 state @0, u8 null @4}`; Out `{u32 state @0, u32 status @4}` (`[VERIFIED-HW]`) |
| `A433` `swap_cancel_all` | `8 / 4` | In `{u64 arg @0}`; Out `{u32 status @0}` (`[VERIFIED-HW]` `status=0`) |
| `A442` `set_parameter` | `0x28 / 4` | In `{u32 name @0, u64 vals[4] @4, u32 count @0x24}` (`count <= 4`); Out `{u32 status @0}` (`[PROVISIONAL]`) |
| `A445` `get_display_size` | `4 / 8` | In `{u8 w_null @0, u8 h_null @1}`; Out `{u32 w @0, u32 h @4}` (`[VERIFIED-HW]` `5120x2880`) |
| `A446` `do_create_default_fb` | `0 / 4` | Out `{u8 ok @0}` (`[VERIFIED-HW]` `ok=false`) |
| `A465` `set_display_refresh_props` | `0 / 4` | Out `{u8 ok @0}` (`[VERIFIED-HW]` `ok=true`) |
| `A468` `flush_supports_power` | `4 / 0` | In `{u8 supports @0}` (`[VERIFIED-HW]`) |
| `A469` `abort_swaps` | `8 / 4` | In `{u64 arg @0}`; Out `{u32 status @0}` (`[VERIFIED-HW]` `status=0`) |
| `A472` `update_dfb` | `0x230 / 4` | In `{SurfaceContents @0, u8 null @0x22c}`; Out `{u8 ok @0}` (`[PROVISIONAL]`) |
| `A473` `setPowerState` | `0x10 / 8` | In `{u64 state @0, u8 w2 @8, u8 w3 @9, u8 w5 @0xa, u8 w6 @0xb, u8 result_null @0xc}` (on: `[1,0,0,1]`; off: `[1,1,0,0], result_null=1`); Out `{u32 result @0, u32 status @4}` (`[VERIFIED-HW]`) |
| `A500` `link_shutdown_signal` | `4 / 0` | In `{u8 b0 @0, u8 b1 @1, 0xaa, 0xaa}` (`false, false` on shutdown) (`[VERIFIED-HW]`) |

### 8.2 `Dxxx` DCP->AP Callbacks Observed & Wire Minimums `[VERIFIED-HW]` `[PROVISIONAL]`

| Selector | Min In / Out | Required AP Handling |
|---|---:|---|
| `D000` `did_boot_signal` | `0 / 4` | Write `u8 1` @ `+0x00` (`[VERIFIED-HW]`) |
| `D001` `did_power_on_signal` | `0 / 4` | Write `u8 1` @ `+0x00` (`[VERIFIED-HW]`) |
| `D002` `will_power_off_signal` | `0 / 0` | Record power-off transition; ACK (`[VERIFIED-HW]`) |
| `D003` `rt_bandwidth_setup_ap` | `var / var` | Zero output buffer; ACK (`[VERIFIED-HW]`) |
| `D100..D113`, `D206..D207` | `0..0x44 / 0..4` | Write `u8 1` (`D108..D113`, `D206..D207`) or `0` (`D100..D102`, `D107`, `D300`) (`[VERIFIED-HW]`) |
| `D121` `start_hardware_boot` | `0 / 4` | Execute nested sequence `A385 -> A446 -> (A039/A038 if true) -> A103 -> (A445 -> A104 -> A105 if 0x0) -> A029 -> A468(true) -> A465`, write `A465` boolean @ `+0x00` (`[VERIFIED-HW]`) |
| `D122..D124` | `0 / 4` | Write `u8 0` (not dark boot / hibernate / fastsim) |
| `D125` `read_edt_data` | `0x64 / 0x24` | In `{char key[0x40], u32 nvals @0x40 (<=8), u32 defaults[8] @0x44}`; Out `{u32 vals[8] @0, u8 found @0x20}` (`[VERIFIED-HW]`; keys observed: `initial-vbi-advance-lines`, `external-display-limit-compress`, `external-display-limit-scale`) |
| `D126` `read_edt_string` | `0x48 / 0x48` | In `{char key[0x40], u32 max_len @0x40, u8 null @0x44}`; Out `{char val[0x40], u32 len @0x40, u8 found @0x44}` |
| `D127` `prop_start` | `4 / 4` | In `u32 total_len`; allocate staging buffer; write `u8 1` @ `+0x00` (`[PROVISIONAL]`) |
| `D128` `prop_chunk` | `0x1008 / 4` | In `{u8 data[0x1000] @0, u32 offset @0x1000, u32 chunk_len @0x1004}`; copy into staging buffer; write `u8 1` @ `+0x00` |
| `D129` `prop_end` | `0x40 / 4` | In `char key[0x40]` (NUL-terminated XML plist, e.g. `TimingElements`, `ColorElements`); parse and write `u8 1` @ `+0x00` |
| `D400`, `D401`, `D411` | `0x4c..0x50 / 0xc..0xc04` | `D400` LUT / `D401` key (`SUMPTemperature`: copy default `u64 @0x44`, `u8 found=0 @8`), `D411` `map_device_memory(VORP, idx)` (`[VERIFIED-HW]`) |
| `D413..D415`, `D552`, `D561`, `D565` | `0x48..0x1048 / 4` | Pipeline property/boolean queries (`FMOI*`, `DisplayPipe*`, `IOMFB*`, `M3TimingParameters`, `ALSS/ACSS/SPLC`); write `u8 1` @ `+0x00` (`[VERIFIED-HW]`) |
| `D572` `powerUpDART` | `4 / 4` | In `{u8 disp_on @0 (bit 0), u8 arg1 @1 (bit 0)}`; verify/enable DARTs; write `u32 0` (link OK) @ `+0x00` (`[VERIFIED-HW]`) |
| `D575` `hotPlug_notify` | `0x58 / 0x4c` | In `{u64 state @0, u8 tiled_info[0x4b] @8, u8 flag @0x53, u8 info_null @0x54}`; if `info_null & 1 == 0`, copy `in[8..0x53]` to `out[0..0x4b]` |
| `D576` `powerstate_notify` | `4 / 0` | Record booleans `(in[0]&1 != 0, in[1]&1 != 0)`; ACK (`[VERIFIED-HW]`) |
| `D581` `swap_complete_hol` | `0xc / 0` | `u32 swap_id @0`, `u8 flag @4`, unaligned `u32 word @5`, `u8 flag2 @9` |
| `D582` `create_default_fb` | `8 / 4` | `(u32 w @0, u32 h @4)` -> optionally bind default surface (`A472`); write `u8 ok @0` |
| `D590` `swap_complete` | `0x730 / 0` | `u32 swap_id @0`, `u8 display_flag @4`, optional `0x22`-byte `SwapCompleteData @5` (4x `u32` HOL IDs, `u32 @0x10`, `u32 count @0x14`, `u8 @0x18`, unaligned `u64 @0x19`, `u8 @0x21`), up to 8 `0xe0`-byte blobs `@0x27`, `u32 count @0x727`, `u8 flag @0x72b`, `u8 data_null @0x72c` |
| `D593` `abort_swap` | `4 / 0` | `u32 swap_id @0`; marks swap aborted without display promotion |
| `D599` | `0 / 0` | Early boot ACK (`[VERIFIED-HW]`) |

### 8.3 `TimingElements` (`0x50` B), `ColorModes` (`0x20` B), `SwapRec` (`0x588` B) & `SurfaceContents` (`0x22c` B)

- **`TimingData` (`0x50` = 80 bytes LE, `[PROVISIONAL]`/`[VERIFIED-HW]` against macOS host registry dump):**
  - `+0x00 u32 flags` (bit 0 `IsInterlaced`, bit 1 `IsSplit`)
  - `+0x04..+0x23` Horizontal Axis (`32 B`): 8x `u32` `[Total, Active, SyncWidth, BackPorch, FrontPorch, PreciseSyncRate (16.16 fixed), SyncPolarity, PixelRepetition]`
  - `+0x24..+0x43` Vertical Axis (`32 B`): same 8x `u32` fields
  - `+0x44 u32 PixelClockHz`, `+0x48 u32 AspectRatio`, `+0x4c u32 ScanInformation`
- **`ColorData` (`0x20` = 32 bytes LE, `[PROVISIONAL]`):**
  - `+0x00 u32 Depth` (`8`, `10`, `12`), `+0x04 u32 PixelEncoding` (`0` = RGB, `3` = YCbCr 4:4:4), `+0x08 u32 DynamicRange`, `+0x0c u32 Colorimetry`, `+0x10 u32 EOTF` (`0` = SDR gamma, `2` = PQ), `+0x14 u32 SupportsDSC`, `+0x18..+0x1f u32[2]` (`0x0351_0420, 0x0000_00a8` observed across all modes).
- **`SwapRec` (`0x588` = 1416 bytes LE, `[PROVISIONAL]`):**
  - Default `0xff` spans (unset fields from host template): `(0xfc, 0x10)`, `(0x35e, 0x30)`, `(0x3e6, 8)`, `(0x406, 4)`, `(0x40e, 4)`, `(0x41a, 8)`, `(0x52c, 0x10)`, `(0x53d, 8)`, `(0x546, 8)`, `(0x54f, 8)`.
  - Known fields: `+0x000/+0x008/+0x010 u64` timestamps; `+0x098 u32 swap_id`; `+0x09c u32 surface_id[4]`; `+0x0ac Rect src_rect[4]` (`x,y,w,h` as `u32`); `+0x10c Rect dst_rect[4]`; `+0x14c u32 enabled` (layer bitmask, layer 0 = `1`); `+0x150 u32 completed` (layer bitmask); `+0x17c u32 intent` (`9` = idle buffer); `+0x34c u32 swap_type` (`8` never promotes on `D590`); `+0x353 u8 map_dcp` (bit 0 requests `dcp_iova[4]` mapping at `A407/A408 +0xe58`).
- **`SurfaceContents` (`0x22c` = 556 bytes packed, `0xaa`-prefilled template, `[PROVISIONAL]`):**
  - `+0x00 u8 tiled` (`0` linear), `+0x01 u8 allows_tearing`, `+0x02 u8 1`, `+0x03 u32 plane_count`, `+0x07 u32 plane_count_copy`, `+0x0b u32 pixel_fourcc` (`0x4247_5241` `'BGRA'` or `0x7733_3072` `'w30r'`), `+0x0f u32 ycbcr_matrix` (`0`), `+0x13/+0x14 u8 0`, `+0x15 u32 stride` (64B-aligned `width * 4` for linear), `+0x19 u16 bytes_per_element` (`4`), `+0x1b/+0x1c u8 elem_w/h` (`1, 1`), `+0x1d u32 base_offset` (`0`), `+0x21 u32 width`, `+0x25 u32 height`, `+0x29 u32 alloc_size`, `+0x2d u64 protection_options` (`0`), `+0x35 u32 surface_id`.
  - `+0x39..+0x50` (`3 * 8 B`) component slots (zeroed when absent) + `+0x51 u64 components_present` (`1`).
  - `+0x59..+0x148` (`3 * 0x50 B`) plane slots (slot 0: `u32 width @0`, `u32 height @4`, `u32 base @8`, `u32 offset @0xc`, `u32 stride @0x10`, `u32 plane_bytes @0x14`, `u16 bpp_elem @0x18` (`4`), `u8 ew/eh @0x1a/0x1b` (`1,1`), `u8 addr_fmt @0x29` (`0` linear); slots 1..2 zeroed) + `+0x149 u64 planes_present` (`1`).
  - `+0x151..+0x1ec` (`3 * 0x34 B`) compressed plane slots (zeroed) + `+0x1ed u64 compressed_present` (`0`); `+0x1f5..+0x200` zeroed, `+0x201 u32 hdr_present` (`0`).

### 8.4 `D590` DMA Ownership & Clean Kexec Quiesce Invariant `[VERIFIED-HW]` `[PROVISIONAL]`

1. **Buffer-Retirement Ownership Rule:** Receiving `D590 swap_complete(swap_id, display=true)` promotes the **newly submitted** swap and both its `dart-disp` (SID `0`) + `dart-dcp` (SID `23`) IOVAs onto active hardware scanout, retiring only the **previously displayed** buffer. A visible framebuffer MUST stay allocated and mapped in both DARTs until either a subsequent `D590` replaces it OR full display teardown completes.
2. **Shutdown / Kexec Teardown Order:**
   - Cancel/abort outstanding swaps (`A433(0)`, `A469(0)`), issue `A473(0, [1,1,0,0], result_null=true)`, query `A414` (`0` = digital output off), issue `A500(false, false)` (do **not** issue `A402` after `A473(0)` tears down the link), and wait for `DCPLink` idle/quiet. Power and DART-off confirmation is either fresh `D002`/`D576(false, false)` + `D572(false, false)`, or on `t8132` no-timings cold startup (§9 item 3) documented hardware off-state continuity (`A401` `D572(false, false)` + `D576(false, false)`, zero `D001`/`D572(true, ..)`/`D576(true, ..)`, `A414 == 0` at both startup and post-`A473(off)` teardown, and zero exported timings/outstanding swaps).
   - Send `AFK_SHUTDOWN (0xc0)` and wait for `0xc1` on all opened AFK endpoints (`0x24..0x2b`), then run `RTKit::quiesce()` (`AP_PWR_STATE(0x10)` then `IOP_PWR_STATE(0x10)`). On `t8132` (`AscV6`), single-CPU polled execution never sends `PWR_QUIESCED (0x10)` prior to quiesce, and live runs complete with `A2I_CONTROL` and `I2A_CONTROL` `CONTROL_EMPTY` (`1 << 17`: `A2I=0x27701`/`0x22201`, `I2A=0x28801`/`0x22201`), `ASC_CPU_CONTROL=0x10`, and `ASC_CPU_STATUS=0x6c` (`[VERIFIED-HW]`); host verification therefore requires `CONTROL_EMPTY` on both FIFOs both before each post and after `A2I` consumption with zero trailing endpoint traffic before releasing DARTs.
   - Release both `dart-disp` and `dart-dcp` (restoring pre-attach snapshots and flushing TLBs), wait at least one 60 Hz scanout interval (`25 ms`), verify zero new DART errors / zero SError / zero MMIO faults across every DART instance (`dart-*` and `dart-*-blk`), and only then free framebuffers. Re-sample all participating display DARTs and SError again right before final image transfer. Any incomplete retirement or DART fault MUST leak/retain the DMA buffers and forbid `KernelKexec`.

---

## 9. Live M4 Owned Hardware Telemetry & Open Bring-Up Gaps `[VERIFIED-HW]` `[UNKNOWN]`

Observed across live M4 (`t8132`) boot telemetry (`ufp=0` external HDMI connected, `hpd=1` at `0x3908240a4`):

1. **Working Subsystems Confirmed Live `[VERIFIED-HW]`:**
   - `dart-disp` (SID `0`) & `dart-dcp` (SID `23`), RTKit v12 boot across all endpoints `0x20..0x2d` & `0x37`, `AFKEPV2` handshake (`body_len=4` on ch-0 internal control `4`/`5`), `ep=0x37` `DCPLink` handshake (`0xc0000` shared buffer, CRC `0x413ede0c`, align `64`), `A401`, `A000`, `A473(on)` (`result=0xaaaaaaaa, status=0x0` with `result_null=true`), `A414`, `A403`, `A406` (`swap_id=1`), `A433`, `A469`, `A473(0)`, `A500`, `AFK_SHUTDOWN`, and nested `Dxxx` callback servicing (`D599`, `D108..D113`, `D413..D415`, `D552`, `D561`, `D565`, `D125`, `D100..D102`, `D206..D207`, `D121` nested sequence, `D000`, `D001`, `D002`, `D003`, `D400`, `D401`, `D411`, `D572`, `D576`) all run with zero SError and zero DART faults.
   - `dptx-phy` powers cleanly (`pwr=0x444 -> 0x333`, `impCal` passes `cal_code=0x2b`, `aux=0x2002`).
2. **Active Bring-Up Blocker Under Investigation `[UNKNOWN]`:**
   - Upon sending `AFK_OPEN (0x12)` on `ep=0x24`, `0x26`, `0x2a`, `0x2b`:
     - `ep=0x2a ch=1` (`dcpdptx-port-epic:0`) receives `GetVirtualDeviceMode -> 0`, `GetSupportsHPD -> 1`, and **`Deactivate` (`op=1`)**; `ep=0x2b ch=1` and `ep=0x24 ch=9,11` simultaneously receive 48-byte `CAT_REPORT` `cmd=0` packets carrying `0xe0115025` at report payload `+0x10`.
     - `ep=0x2a ch=3` (`dcpdptx-port-epic:1`) receives `GetVirtualDeviceMode -> 0`, `GetSupportsHPD -> 1`, **`Activate` (`op=0`)**, `GetMaxLaneCount -> 4`, and then repeated **`DeviceNotResponding` (`op=22`)** while `ep=0x2b ch=3` and `ep=0x24 ch=13,15` receive reports carrying `0xe0115022`.
     - Concurrently, DCP syslog reports `"HPD not present, skipping mode export"`, yielding `0 timings, 0 colour elements`, and `A408` swap submission (`5120x2880` fallback) returns `status = 0x4` (`BAD_ARGUMENT`) without emitting `D590` (safely pinning DMA to prevent kexec hazard).
   - **Open Questions for Stage B:**
     1. Why `dcpdptx-port-epic:0` (`ch=1`) receives `Deactivate` while `dcpdptx-port-epic:1` (`ch=3`) activates and times out (`DeviceNotResponding`): verify exact `PortAttributes` (`portType` / `role` / `address`) and `AP_SET_POWER_STATE(1)` (`cmd=6`, not `AP_OPEN` `cmd=4`) / `AFK_OPEN` ordering required on `ep=0x2a ch=1` and `ep=0x24..0x29` vs `dptx-phy` / `dp2hdmi-gpio0` state before DCP considers HPD asserted and exports `TimingElements` + `ColorElements`.
     2. Confirm first accepted `A413(color_id, timing_id)` + `A408` `SwapRec`/`SurfaceContents` scanout (`D590`) and post-scanout quiesce (`dart-disp` / `dart-dcp` zero faults across back-to-back `KernelKexec`).
3. **Stage-B Wave 1 Port Bring-Up Telemetry `[VERIFIED-HW]`** (cold boot, HDMI sink attached, `hpd=1`, prior to §10 mux/PCON wiring):
   - **Service naming per pipe:** the `apple,ufp = 0` pipe publishes `dispextE:` services (`ep=0x24` ch `9/11/13/15`, `ep=0x2a` ch `1/3`, `ep=0x2b` ch `1/3`) plus `disp0:dcpav-sac-epic:0` on `ep=0x26` ch `1`; the `apple,ufp = 1` pipe publishes `dispext0:` services (`ep=0x24` ch `1/3/5/7`, `ep=0x2a` ch `1/3`, `ep=0x2b` ch `1/3`, no `ep=0x26` service). Every publish carries token `0`. Channel numbers keep increasing across warm RTKit re-entries (allocations are cumulative, §5.1).
   - **Channel-0 control padding:** DCP-originated `AFKEPV2` channel-0 control packets carry the opcode in the low byte of the body word with the upper three bytes `0xff` (body `05 ff ff ff` = init done); the opcode is the low byte only.
   - **Controller power triggers port negotiation:** `dcpav-controller-epic` command `6` with `u64 1 @ +0x10` returns `status=0, p10=1`. The DCP then queries the port channels (`GetVirtualDeviceMode -> 0`, `GetSupportsHPD -> 1`, `Activate`/`Deactivate`) only if those `dcpdptx-port-epic` channels were opened before the power command; opening ports afterwards yields no port requests. `dcpdptx-hdcp-interface` command `6` with flags `4` and `u64 0` returns `status=0`.
   - **`ConnectTo` / `ValidateConnection`:** `ConnectTo` on a port makes the DCP `Deactivate` that port and report `InactiveSinkDetected`. `ValidateConnection` returns `0xe00002c2` (bad argument) for HDMI and DP route words to port `0` and `1` on both port channels (resolved by `portType = 6` in §10.3).
   - **Without `ConnectTo`:** both ports `Activate`; PHY activation and impedance calibration succeed (`cal_code=0x2b`); `HotPlugDetectChange(1)` returns `p10=1`, `InterruptRequest` returns `0`, `GetMaxLaneCount -> 4`; then repeated `DeviceNotResponding` (no AUX reply), later `DeviceNotStarted`, `SetDisplayHints(0xffffff)` and `InactiveSinkDetected`, with service reports `0xe0115025 -> 0xe0115022 -> 0xe0115023`. The firmware log reports HPD as not present and exports no timings. Identical on both pipes, with and without the §5.3 AUX tunables (readback `aux=0x2046`, `+0xc=0x4ac3`, `+0x408=0x447`, `pwr=0x333`), and for `dptx-phy` source select `0..4`.
   - **IOMFB on the `ufp = 1` pipe without timings:** `DCPLink` handshake `crc=0x413ede0c`, `align=64`; `A401 -> 1` emits `D572(false, false)` and `D576(false, false)`, `A000 -> 1`, `A473(on) -> (0xaaaaaaaa, 0)` (emitting no `D001`, no `D572`, and no `D576` when AUX/HPD stays silent), `A414 -> 0`; `D121` reports display size `3072x3152` (`5120x2880` on `ufp = 0`); `0` timing and `0` colour elements, zero scanout buffers mapped in `dart-disp` (`fw_slots = 0`).
   - **Warm re-entry:** after a clean teardown and `KernelKexec`, the DCP accepts the `DCPLink` class-0 buffer announce but never sends the class-1 reply (timeout), so the live pipe runs only from a cold `dptx-phy`; warm entries boot and quiesce RTKit without AFK or `DCPLink` traffic.
   - **Teardown and kexec:** `A433`, `A469`, `A473(0)`, `A414` (`0`), `A500(false, false)`, `AFK_SHUTDOWN`, RTKit quiesce and release of both DARTs complete with zero DART faults and zero SError, and every DCP DMA buffer is freed (the kernel allows `KernelKexec` only after each of these steps succeeds and freshly re-samples DARTs and SError immediately before `exec_arm64_image`); a cold boot followed by two Stage-2 -> Stage-2 `KernelKexec` cycles passes (`2/2`).

---

## 10. Verified M4 HDMI Crossbar, PCON & DP-AUX Prerequisites (Stage-A Wave 2)

### 10.1 Crossbar Routing (`display-crossbar0` / `dptx-phy` vs `atcN-dpxbar`) & Kexec Teardown

- **Crossbar hardware split (`[DT-VERIFIED]` `[OWNED-HW-FACT]`):**
  - `/arm-io/display-crossbar0` (`compatible = "display-crossbar,t8132"`, phandle `0xb8`) has no MMIO `reg` region (`ufp-count = 6`, `ufp-endpoints = ["dispext0", "dispext1", "dispext2", "dispext3", "scodec0"]`, `dfp-endpoints = ["atc0", "atc1", "atc2", "atc3", "lpdptx", "dptx"]`).
  - `/arm-io/atc0-dpxbar` (`0x40304c000`), `/arm-io/atc1-dpxbar` (`0x40b04c000`), and `/arm-io/atc3-dpxbar` (`0x41b04c000`, size `0x4000`, `compatible = "atc-dpxbar,t602x"`) only switch USB-C/CIO `atcN-dpphy` / `atcN-dpin0..1` (`dp-switch-dfp-endpoint = 0, 1, 3`). They are **not** on the HDMI `dfp4` (`dptx-phy`) path.
  - All `arm-io` node `reg` addresses add the `/arm-io` parent `ranges` base `0x2_0000_0000` (e.g., `pmgr` `reg[0] = 0x380700000`, `aop-gpio` `reg[0] = 0x390824000`, `dptx-phy` `block1 = 0x39a740000` / `block0 = 0x39a700000`).
- **UFP -> DFP routing matrix & pipe IDs (`[DT-VERIFIED]` `[OWNED-HW-FACT]`):**

  | ADT Node | ASC Base | `dp-switch-ufp-endpoint` | `dp-switch-ufp-port` | PMGR Gate (`psreg`, `psidx`, CPU reg) | Valid DFP Mask (`0..4`) | Drives `dfp4` (`dptx-phy`)? |
  |---|---:|---:|---:|---|---|---|
  | `/arm-io/dcp` | `0x30ae00000` | `0` | `0` | `0xb5` (`DISP_CPU`) | `0x00` | No (`iBoot` splash carrier only) |
  | `/arm-io/dcpext0` | `0x286e00000` | `1` | `0` | `0x2a` (`DISPEXT0_CPU`: `psreg=1`, `idx=0x1d` -> `0x380700174`) | `0x1c` (`{2, 3, 4}`) | **Yes (primary HDMI pipe)** |
  | `/arm-io/dcpext1` | `0x48ae00000` | `2` | `0` | `0x8b` (`DISPEXT1_CPU`: `psreg=4`, `idx=0x1e` -> `0x380700478`) | `0x18` (`{3, 4}`) | Yes |

- **Physical `dptx-phy` mux register (`[DT-VERIFIED]` `[OWNED-HW-FACT]`):**
  - `/arm-io/dptx-phy` (`compatible = "dptx-phy,t8122"`, `dp-switch-dfp-endpoint = 4`, `port-type = 6` HDMI, `port-number = 1`, `source-select-offset` absent -> `0`, `require-aux-phy-wa` absent).
  - PMGR domain: `clock-gates` / `power-gates = 0x66` (`DPTX_PHY`, `psreg = 3` (`+0x300`), `psidx = 0x19` -> MMIO `0x380700364`, bit `25` in `ps-regs[3]` mask `0xffffc003`).
  - **Source select register (`block0 + 0x10` = `0x39a700010`):**
    - Bitfield `[3:0]` (`mask = 0x0000_000f`) encodes `((ufp_addr >> 4) & 0xf) + source_select_offset` = `dp-switch-ufp-endpoint`:
      - `0x0` = `dcp` (`ufp-endpoint = 0`, boot default observed on live hardware)
      - **`0x1` = `dcpext0` (`ufp-endpoint = 1`)** — required for `dcpext0` (`0x286e00000`) to reach the HDMI PHY/AUX pins
      - `0x2` = `dcpext1` (`ufp-endpoint = 2`)
    - Programming sequence: read-modify-write `(read32(0x39a700010) & !0xf) | 0x1` (with `dptx-phy` PMGR gate `0x66` active). Leaving `0x39a700010[3:0] = 0x0` while driving `dcpext0` leaves AUX disconnected from `dptx-phy` and produces `DeviceNotResponding`.
- **`KernelKexec` save/restore contract (`[OWNED-HW-FACT]`):**
  - Before modifying `dptx-phy` or PCON state, snapshot: `0x39a700010` (`src_sel`), `0x39a700048` (power groups), `block1` PHY/PLL/AUX registers (`0x39a742200..0x2234`, `0x39a74404c`, `0x39a74d000`, `0x39a74d00c`, `0x39a74d408`), and PCON SMC key states (`'gP0f'`, `'gP1a'`, `'gP10'`).
  - On teardown before `KernelKexec`, quiesce DCP first, then restore `0x39a700010` (`src_sel` back to saved boot value, e.g. `0x0` if `iBoot` splash was on `/arm-io/dcp`) and saved `dptx-phy` / PCON control registers in reverse domain order (PHY -> AUX -> PLL off only if saved off).

### 10.2 `dp2hdmi-gpio0`, `aop-gpio`, `smc-pmu` (`'pKW4'`) & Parade `MCDP29xx` Bridge

- **`/arm-io/dp2hdmi-gpio0` properties (`[DT-VERIFIED]` `[OWNED-HW-FACT]`):**
  - `pcon-stays-on = 1` (present; keeps HDMI PCON/HPD rail alive across sleep/start).
  - `interrupts = [0x29, 0x0504]` (`aop-gpio` pin `0x29`).
  - Function descriptors (`[phandle(4), 4CC(4), payload(...)]`):

  | Property | Provider (`phandle`) | 4CC | Target ID / Key | DT Config / Base Payload | Polarity & Hardware Action |
  |---|---|---|---|---|---|
  | `function-hdmi_pwr_en` | `smc-pmu` (`0xf1`) | `'pKW4'` | `'gP0f'` (`0x67503066`) | `[00, 00, 80, 00]` | Enable `+5V` HDMI rail: write `[01, 00, 80, 00]`; disable: `[00, 00, 80, 00]` |
  | `function-dp2hdmi_pwr_en` | `smc-pmu` (`0xf1`) | `'pKW4'` | `'gP1a'` (`0x67503161`) | `[00, 00, 00, 00]` | Enable PCON power: write `[01, 00, 00, 00]`; disable: `[00, 00, 00, 00]` |
  | `function-reset` | `smc-pmu` (`0xf1`) | `'pKW4'` | `'gP10'` (`0x67503130`) | `[00, 00, 01, 00]` | **Active-low** reset (`val ^ 1`): deassert (`arg=0`) `[00, 00, 01, 00]`, assert (`arg=1`) `[01, 00, 01, 00]` |
  | `function-hdmi_hpd` | `aop-gpio` (`0xc2`) | `'GPIO'` | pin `0x29` (`0x3908240a4`) | `<00 01 00 00>` | Input, active-high; MMIO bit `0` (`DATA`) = live HPD (`[VERIFIED-HW]` `0x00074b81` -> `1`) |
  | `function-force-dpfu` | `aop-gpio` (`0xc2`) | `'GPIO'` | pin `0x24` (`0x390824090`) | `<01 00 00 00>` | Output, active-low (present in ADT; not driven during normal HDMI bring-up) |

- **`'pKW4'` (`smc-pmu`) write encoding (`[OWNED-HW-FACT]`):**
  - SMC key writes use the 4-byte ASCII key (`'gP0f'`, `'gP1a'`, `'gP10'`) and a 4-byte little-endian value initialized from the DT payload's trailing 4 bytes with bytes `[1:0]` overwritten by `(uint16_t)enable_arg` (`0` or `1`).
  - On start with `pcon-stays-on = 1`, host enables `hdmi_pwr_en` (`'gP0f'` = `arg 1`) and `dp2hdmi_pwr_en` (`'gP1a'` = `arg 1`; when `dp2hdmi_pwr_en` is present, PCON enable toggles `'gP1a'` without re-asserting `'gP10'` reset).
  - Recovery power-cycle timing: disable PCON (`'gP1a'` `arg=0`), wait **`100 ms`**, re-enable (`'gP1a'` `arg=1`); HPD debounce interval is **`100 ms`**.
- **`aop-gpio` pin MMIO layout (`0x390824000`, stride `4 B` per pin) (`[DT-VERIFIED]` `[OWNED-HW-FACT]`):**
  - Pin register address = `0x390824000 + 4 * pin` (`0x3908240a4` for `0x29`, `0x390824090` for `0x24`).
  - Input read masks bit `0` (`reg & 1`). Output configuration drives direction word `0xf` (high) or `0xe` (low).
- **Parade `MCDP29xx` DP-to-HDMI2.1 protocol converter (`[DT-VERIFIED]` `[OWNED-HW-FACT]`):**
  - No external AP-visible I2C node exists for the M4 HDMI PCON (`i2c2` exposes `atcrt*` retimers only). All `MCDP29xx` register accesses happen **in-band over DP-AUX (DPCD `0x5xx..0x6xx`)** *after* PCON power is up, `dptx-phy` AUX is active, and `src_sel` routes the active pipe to `dptx-phy`.
  - Observed `MCDP29xx` DPCD defaults sequence (over DP-AUX with `500 ms` reply timeout): write `DPCD 0x53f = 0x01`; RMW `DPCD 0x530 &= ~0x01`; read `DPCD 0x53b`; write `DPCD 0x53a = 0x00`; write `DPCD 0x53b` back; write `DPCD 0x600 = 0x01` (SET_POWER D0); write `18` default bytes to `DPCD 0x588..0x599`; RMW `DPCD 0x57e |= 0x82`.

### 10.3 `dptx-phy` AUX Prerequisites & `dcpdptx-port-epic` (`ep=0x2a`) Wire Contract

- **`dptx-phy` AUX power-up & prerequisite order (`[OWNED-HW-FACT]`):**
  - Before DCP issues DP-AUX transactions after `Activate` (`op=0`):
    1. Enable PMGR domain `0x66` (`0x380700364` -> `0xf`).
    2. Set `block0 + 0x10` (`0x39a700010`) `[3:0] = 0x1` (`dcpext0`) — **before or during PHY power-up** (cannot wait until after `Activate` if DCP immediately probes AUX on `Activate`).
    3. Bring `block0 + 0x48` (`0x39a700048`) PLL -> AUX -> PHY groups to `0x333` (`1 us` between stages).
    4. Program `block1` (`0x39a740000`) PLL/lane/AUX registers and clear bit `0` of `block1 + 0xd000` (`auxPowerUp`; observed `aux = 0x2046`, `0xd00c = 0x4ac3`, `0xd408 = 0x447` with `require-aux-phy-wa` tunables).
    5. Run impedance calibration (`0x4224`, `0x4200`, poll `0x4204` bit `0`, read `0x4210[24:18]`, write `0x4228`).
    6. Ensure `hdmi_pwr_en` (`'gP0f'`) and `dp2hdmi_pwr_en` (`'gP1a'`) are active via `smc-pmu` and `0x3908240a4[0] == 1` (`hdmi_hpd`).
- **Corrected `IODPTXPortAttributes` & `ep=0x2a` `ValidateConnection` / `ConnectTo` wire layout (`[OWNED-HW-FACT]`):**
  - Verified bit layout of 64-bit `IODPTXPortAttributes` and the corresponding `ep=0x2a` (`dcpdptx-port-epic`) AP->DCP `'ipcx'` payload bytes `[0..7]`:

  | 64-bit `IODPTXPortAttributes` Bits | `'ipcx'` Payload Offset / Type | Meaning | M4 `dptx-phy` HDMI Value |
  |---|---|---|---|
  | `[7:0]` | `+0x00` (`u8`) | `role` (`0` = UFP, `1` = DFP) | `0` (required on live `dcpext0`; `1` fails `0xe000_02c2`) |
  | `[15:8]` | `+0x01` (`u8`) | `supportsHPD` (`1` = true) | `1` |
  | `[31:16]` | `+0x02` (`u16`) | `portType` (ADT `"port-type"`, **not** hardcoded `1`) | **`6`** (HDMI; `2` = USB-C DP) |
  | `[35:32]` | `+0x04` bits `[3:0]` (`u32`) | `port` (`dp-switch-dfp-port`, default `0`) | `0` |
  | `[39:36]` | `+0x04` bits `[7:4]` (`u32`) | `endpoint` (`dp-switch-dfp-endpoint`) | `4` (`dptx-phy`) |
  | `[41:40]` | `+0x04` bits `[9:8]` (`u32`) | `domain` (`dp-switch-dfp-domain`, default `0`) | `0` |
  | `[47]` | `+0x04` bit `15` (`0x8000`) | `addressValid` (`1` when valid) | `1` (`0x8040`) |

  - Assembled 64-bit `IODPTXPortAttributes` for `dcpext0` -> `dptx-phy`: **`0x0000_8040_0006_0100`** (`role = 0`; sending `portType = 1` or `role = 1` produces `kIOReturnBadArgument = 0xe000_02c2`).
  - **Corrected `ValidateConnection` (`cmd = 12`, `plen = 0x30`, `flags = 0`) response offsets:**
    - Payload `[0..7]` in: `role`, `supportsHPD`, `portType` (`u16`), `IODPTXPortAddress` (`u32`).
    - Payload **`+0x10` (`u32`)** out: command `IOReturn` status (`0` = OK).
    - Payload **`+0x20` (`u32`)** out: validation result flags word (`*result`).
  - **`ConnectTo` (`cmd = 11`, `plen = 0x20`, `flags = 0`):**
    - Payload `[0..7]` in: same 8-byte `IODPTXPortAttributes` struct (`0x0000_8040_0006_0100` -> `[00, 01, 06, 00, 40, 80, 00, 00]`); payload `+0x10` (`u32`) out: status.
  - **`SetPowerState(1)` (`cmd = 6`, `plen = 0x10`, `flags = 0`):** zeroed `0x10`-byte payload, status at `+0x00` (`u32`).
  - **Dual-channel note on `dcpext0` (`ep=0x2a` `ch=1` `:0` vs `ch=3` `:1`):** `dcpext0` announces two controller/port units (`ch=1` `:0` paired with `ep=0x24 ch=1,3` and `ep=0x2b ch=1`; `ch=3` `:1` paired with `ep=0x24 ch=5,7` and `ep=0x2b ch=3`). Sending `SetPowerState(1)`, `ConnectTo`, and `HotPlugDetectChange(1)` to **only one active unit** (or after setting `0x39a700010[3:0] = 0x1` and confirming PCON `'gP0f'`/`'gP1a'`) avoids dual-unit contention on the single physical `dptx-phy` AUX channel.

### 10.4 Live 1080p HDMI Bring-Up, `dart-dispext0` PIODMA & `v26.6` Wire Contracts `[VERIFIED-HW]`

- **DPTX HBR2 (`0x1e`) PLL lock override:** when `dptx-phy` link rate programming (`SetLinkRate(0x1e)`) times out polling the hardware lock indicator, forcing the lane `0x5010 + i*0x1000` bits `[29:27] = 3` and `block1 + 0x4000` / `0x4004` soft-lock bits completes DP link training (`DidChangeLinkConfiguration`) cleanly.
- **`dart-dispext0` (`0x286300000`) dual-SID PTE & `PS_PROT` (`apiodma`) requirements:**
  - `dart-dispext0` remaps stream IDs `1, 2, 5..10 -> 0` and `0x12 (18) -> 0x10 (16)` (`apiodma` M3 PIODMA stream).
  - Both `SID 0` and `SID 16` must map low IOVAs (`0x100_0100_0000` for framebuffer, `0x100_0600_0000` / `0x100_0800_0000` for M3 buffers) with **leaf PTE bit `1` (`| 0x2`)** set and DART TLBs invalidated (`SID 0, 16, 18`); missing bit `1` or missing `SID 16` / `D201` DVA triggers `UMMS` (`+0x4000 = 0x10000`) + `FPAG` (`+0x8000`) and `apiodma_irq_AxiErr()`.
- **Verified `v26.6` (`AppleDCP-1041`) IOMFB / PIODMA callbacks & scanout:**
  - `D451` (`allocate_buffer`, `in=0x14`, `out=0x1c`): returns `(paddr=0 @ +0x00, dva @ +0x08, dva_size @ +0x10, mem_desc_id: u32 @ +0x18)` with a **unique non-zero `mem_desc_id`** per allocation; used twice (`0x40000` M3 IMem/DMem relay buffers).
  - `D201` (`map_piodma`, `in=0xc`, `out=0x10`): `in[0..8] = mem_desc_id`, `in[9] = buf_null`; response is packed `(buffer: u32 @ +0x00, dva: u64 @ +0x04, ret: u32 @ +0x0c)` (`ret = 0` on success, `1` on unknown/null ID). Returning the `dart-dispext0` `SID 16` PIODMA IOVA here unblocks `apiodma` without `AxiErr`.
  - `D202` (`unmap_piodma`, `in=0x18`, `out>=4`) and `D450` (`release_mem_desc`, `in=4`, `out>=1`) deregister relay descriptors cleanly.
  - `D115` (`get_tiling_state`, `in=0x10`, `out=8`): returns `(value = 0, ret = 1)`.
  - `D114` (`passthrough_dict`, `in=0x1044`, `out=0x1004`): echoes `in[0x40..0x1040]` into `out[0x00..0x1000]` when `in[0x1040] == 0`.
  - `A406` (`swap_start`, `in=0x10`, `out=8`): non-zero opaque `client` ID (`1`) at `+0x04`, trailing `0xaa` at `0x0d..0x10` -> `Ok([swap_id, 0])`.
  - **Build-pinned (see §10.4.1):** this record is `[VERIFIED-HW]` only on DCP build `AppleDCP-1041.61.1` (stage-two `iBoot-13822.61.10`); build `AppleDCP-1041.120.7` rejects it. `t8132` `0xe74`-byte `A408` swap submit (`0x560`-byte `SwapRec` with timestamps at `+0/+8/+0x10`, `completed=1`, `map_dcp=0`, 4 `SurfaceContents`, `disp_iova`, `dcp_iova`, null flags) drives `1920x1080@59.94Hz` (`timing=18`, `color=81`, `stride=7680`, `Bgrx8888`) to live monitor pixels with `D590(displayed=true)`, zero MMIO faults, and zero DART faults (`dart-dcp=(0,0)`, `dart-disp=(0,0)`).
- **Post-link warm quiesce note:** On live M4 after `ConnectTo` -> `VideoInterfaceIOAV` plug/unplug (`dptx` link training), `A433`, `A469`, `A473(off)`, `A411(0)`, `HotPlugDetectChange(false)`, `ConnectTo(0)`, `DisplayRelease`, `Close`, `A414=[0,0]`, `A500`, and `AFK_SHUTDOWN` all complete cleanly, but `dcpext0` does not ACK `AP_PWR_STATE(PWR_QUIESCED = 0x10)` during `RTKit::quiesce()` (leaving DMA cleanly pinned/retained before `KernelKexec`, `CPU_STATUS=0x4c->0xec`); `MGMT_IOP_PWR_STATE(PWR_SLEEP = 1)` succeeds during single-boot teardown, while warm re-entry wake from `PWR_SLEEP` remains open.

#### 10.4.1 DCP Firmware Build Matrix & Swap-Submit Record per Build `[VERIFIED-HW]` `[COMMUNITY-RE]` `[NEEDS-LIVE-PROBE]`

The IOMFB wire layout is selected by the **DCP firmware build**, not by the SoC alone. The two builds observed on the owned `t8132` unit, and the layouts publicly documented for neighbouring builds:

| DCP build (crash-record client string) | Boot chain tag (ADT `/chosen`) | `DCPLink` class-1 `crc` (§7.2) | Swap-submit selector | In / Out bytes | `SwapRec` bytes | Evidence |
|---|---|---:|---|---:|---:|---|
| `AppleDCP-1041.61.1` | `iboot-stage-two-tag = iBoot-13822.61.10` | `0x413ede0c` | `A408` | `0xe74 / 0xc` | `0x560` | `[VERIFIED-HW]` `D590(displayed=true)`, live pixels |
| `AppleDCP-1041.120.7` (RTKit `3255.160.4`) | `iboot-stage-two-tag = mBoot-18000.161.10.702.4` | `0x45bc9ef4` | `A408` | `0xe9c / 0xc` | `0x588` | `[VERIFIED-HW]` `D590(displayed=true)` at `1920x1080@59` (see "Working swap" below); the `0xe74` record crashes this build |
| OS `26.6.2`, `t8132` / `t6041` profile | — | — | `A407` | `0x1bd8 / 0xc` | `0x588` | `[COMMUNITY-RE]` (10-surface form) |
| OS `26.6.2`, `t8140` profile | — | — | `A408` | `0xe9c / 0xc` | `0x588` | `[COMMUNITY-RE]` (4-surface form) |
| OS `27.2.0`, `t8142` profile | — | — | `A457` | `0x1d30 / 0xc` | `0x6e0` | `[COMMUNITY-RE]` (10-surface form) |
| OS `12.3` / `13.x` | — | — | `A408` | — | — | `[COMMUNITY-RE]` |
| OS `14.7` | — | — | `A407` | — | — | `[COMMUNITY-RE]` |

- **Coverage statement:** no public reference covers `AppleDCP-1041.120.7`. The public `t8132` profile is qualified for OS firmware `26.6.2` only and refuses every other version string. The owned ADT carries no DCP interface-version property: between the two boot chains the `dcp*` / `iop-dcp*-nub` nodes differ only in `segment-ranges` and the firmware `uuid` `[DT-VERIFIED]`. The `DCPLink` class-1 `crc` is therefore the only pre-swap wire value known to distinguish the builds, and a host should select its record layout from it (and refuse an unknown value) `[VERIFIED-HW]`.
- **Label correction for §10.4:** the "`v26.6`" contracts in §10.4 were all measured on `AppleDCP-1041.61.1`. On that build `D006` is `in=0x50 / out=0x4c`; the public `26.6.2` layout gives `D006` as `in=0x54 / out=0x50` and `SwapRec` as `0x588`, so `AppleDCP-1041.61.1` predates the public `26.6.2` layout by at least those two size changes.

**Common record composition (all 26.x builds; `S` = `SwapRec` size, `N2` = auxiliary surface count: `0` in the 4-surface form, `6` in the 10-surface form) `[COMMUNITY-RE]`, 4-surface form `[VERIFIED-HW]` for `S = 0x560` (`AppleDCP-1041.61.1`) and `S = 0x588` (`AppleDCP-1041.120.7`):**

| Order | Field | Size | 4-surface `S=0x560` (`0xe74`) | 4-surface `S=0x588` (`0xe9c`) | 10-surface `S=0x588` (`0x1bd8`) |
|---:|---|---:|---:|---:|---:|
| 1 | `SwapRec` | `S` | `0x000` | `0x000` | `0x000` |
| 2 | `SurfaceContents[4]` | `4 * 0x22c` | `0x560` | `0x588` | `0x588` |
| 3 | `u64 disp_iova[4]` | `0x20` | `0xe10` | `0xe38` | `0xe38` |
| 4 | `u64 dcp_iova[4]` | `0x20` | `0xe30` | `0xe58` | `0xe58` |
| 5 | `SurfaceContents[N2]` | `N2 * 0x22c` | — | — | `0xe78` |
| 6 | `u64 aux_iova[N2]` | `N2 * 8` | — | — | `0x1b80` |
| 7 | `u8` flag | `1` | `0xe50` | `0xe78` | `0x1bb0` |
| 8 | `u64` | `8` | `0xe51` | `0xe79` | `0x1bb1` |
| 9 | `u64` | `8` | `0xe59` | `0xe81` | `0x1bb9` |
| 10 | `u8` flag | `1` | `0xe61` | `0xe89` | `0x1bc1` |
| 11 | `u32 clear` | `4` | `0xe62` | `0xe8a` | `0x1bc2` |
| 12 | `u32` | `4` | `0xe66` | `0xe8e` | `0x1bc6` |
| 13 | `u8 swap_null` | `1` | `0xe6a` | `0xe92` | `0x1bca` |
| 14 | `u8 surf_null[4]` | `4` | `0xe6b` | `0xe93` | `0x1bcb` |
| 15 | `u8 aux_surf_null[N2]` | `N2` | — | — | `0x1bcf` |
| 16 | `u8 out_bool_null` | `1` | `0xe6f` | `0xe97` | `0x1bd5` |
| 17 | `u8 u32_ptr_null` | `1` | `0xe70` | `0xe98` | `0x1bd6` |
| 18 | `u8 u32_out_null` | `1` | `0xe71` | `0xe99` | `0x1bd7` |
| 19 | padding | `2` (4-surface form only) | `0xe72` | `0xe9a` | — |

- Size identities: 4-surface total `= S + 0x914`; 10-surface total `= S + 0x1650`. The reply is `0xc` bytes in every 26.x form: `u8 ok @0`, `u32 @1`, `u32 status @5`, 3 pad bytes.
- Null-flag convention: a `*_null` byte of `1` marks the matching pointer argument absent. Absent layers set their `surf_null[i] = 1`; every `aux_surf_null[i] = 1` when no auxiliary surface is passed; `u32_ptr_null = u32_out_null = 1` `[COMMUNITY-RE]`.
- The `27.2.0` `t8142` form places `SurfaceContents[4]` at `0x6e0` and `disp_iova[4]` at `0xf90` (`S = 0x6e0`, 10-surface, total `0x1d30`) `[COMMUNITY-RE]`.

**`SwapRec` fields common to `S = 0x588` and `S = 0x6e0` `[COMMUNITY-RE]`** (offsets `0x000..0x353` agree with §8.3; fields at or below `0x353` are also what the verified `S = 0x560` record used):

| Offset | Type | Field / required value |
|---:|---|---|
| `0x000`, `0x008`, `0x020`, `0x030` | `u64` | Presentation timestamps (any non-zero value requests timed presentation) |
| `0x040` | `u64` | Flag word; bit `26` set together with real timestamps for variable-refresh presentation |
| `0x048` | `u64` | Flag word; bit `2` set in the same case |
| `0x098` | `u32` | `swap_id` (from `A406`) |
| `0x09c` | `u32[4]` | `surface_id` |
| `0x0ac` | `Rect[4]` | Source rectangles |
| `0x0ec` | `u32[4]` | Per-layer flags |
| `0x0fc` | `u32[4]` | Per-layer word (host template `0xff`) |
| `0x10c` | `Rect[4]` | Destination rectangles |
| `0x14c` | `u32` | `enabled` layer mask; bit `31` = background fill |
| `0x150` | `u32` | `completed` (written equal to `enabled`) |
| `0x154` | `u32` | Background colour (`0xff00_0000` = opaque black) |
| `0x188` | `u32[4]` | Active-region enable |
| `0x198` | `Rect[4]` | Active regions |
| `0x354` | `u32` | Brightness-update request |
| `0x358` | `u8[6]` | Brightness flags |
| `0x35e` | `f64` (unaligned) | Brightness in nits |
| `0x51e` (`S=0x588`) / `0x52e` (`S=0x6e0`) | `u8` | "presents a surface" marker, `1` on ordinary visible swaps |
| `0x570` (`S=0x588`) / `0x6c1` (`S=0x6e0`) | `u8` | "has completion" marker, `1` on ordinary visible swaps |

- For `S = 0x560` the placement of the two marker bytes is `[UNKNOWN]`: offset `0x570` lies beyond that record. Which `0x28` bytes separate `S = 0x560` from `S = 0x588` is `[UNKNOWN]`.
- **Template `0xff` spans per size `[VERIFIED-HW]` (accepted by both builds):** the six leading spans of §8.3 (`0xfc`..`0x421`) sit at the same offsets for both sizes; the four trailing spans are anchored to the record end, at `S - 0x5c` (`0x10` B), `S - 0x4b`, `S - 0x42` and `S - 0x39` (8 B each). That is `0x504`, `0x515`, `0x51e`, `0x527` for `S = 0x560` and `0x52c`, `0x53d`, `0x546`, `0x54f` for `S = 0x588`, which keeps the `0x51e` marker byte clear of every span in the larger record.

**Callbacks surrounding a swap on the public `26.6.2` layout `[COMMUNITY-RE]`** (answer each by the in/out lengths the firmware actually sends):

| Selector | In / Out | Required answer |
|---|---:|---|
| `D006` (frame-sync properties) | `0x54 / 0x50` | Copy request bytes `0x00..0x4f` to the reply, then clear reply bytes `0x49..0x4b`. `AppleDCP-1041.120.7` sends exactly `0x54 / 0x50` and accepts this answer `[VERIFIED-HW]`. (`AppleDCP-1041.61.1`: `0x50 / 0x4c`, answered with a single `u8 1`; on both builds it arrives between the `A408` post and `D590` `[VERIFIED-HW]`.) |
| `D134` | `0 / 4` | `u32 0`. First seen on `AppleDCP-1041.120.7`, once, after video-interface plug and before `ColorElements` `[VERIFIED-HW]`. |
| `D590` (swap complete) | `0x730 / 0` | `u32 swap_id @0`, `0x23` opaque bytes, `u64 timestamps[5] @0x27`. Lengths `0x730 / 0` measured on `AppleDCP-1041.120.7` `[VERIFIED-HW]`. |
| `D592` (swap complete, intent gated) | `0x14 / 0` | `u32 swap_id @0`, `u8 @4`, `u32 @5`, `u32 width @9`, `u32 height @0xd`; empty ACK |
| `D594`, `D595`, `D598` | `0 / 0` | Empty ACK |

**Working swap on `AppleDCP-1041.120.7` `[VERIFIED-HW]`** (three cold boots, identical):

1. `DCPLink` handshake reports `crc = 0x45bc9ef4`, `align = 0x40`. Link training, timing export and `A413(color = 81, timing = 18)` run as in §10.4.2.
2. `A408` is posted with `in = 0xe9c`, `out = 0xc`: the 4-surface `S = 0x588` column of the composition table, timestamps at `+0x00`/`+0x08`/`+0x10`, `u8 1` at `0x51e` and at `0x570`, the `0xff` spans listed above, one linear `Bgrx8888` surface (`stride = 7680`), `dcp_iova[4] = 0`, null flags `[swap, surf0..3, out_bool, u32_ptr, u32_out] = [0, 0, 1, 1, 1, 0, 1, 0]`.
3. The firmware sends `D006` (`in = 0x54`, `out = 0x50`), answered as in the table above.
4. The `A408` reply is `ok = 0`, `u32 @1 = 0`, `status = 0`; then `D590` (`in = 0x730`, `out = 0`) reports the swap id with the display flag set. No crash record follows and the display path raises no SError.
- Probes 1, 2, 4 and 5 of the list below were not needed and were not run; the 10-surface `A407` form is untested on this build.
- A host selects the record from the class-1 `crc` (`0x413ede0c` -> `S = 0x560`, `0x45bc9ef4` -> `S = 0x588`) and submits no swap to a build whose `crc` it does not know.

**Observed failure of the `0xe74` record on `AppleDCP-1041.120.7` `[VERIFIED-HW]`** (identical in every run that reached a swap with that record):

1. `A413(color = 81, timing = 18)` returns `0`; the firmware logs the `1920x1080@59` mode set with `link: 1`; `A414` returns state `1`; `D576(true, true)` arrives.
2. `A403` returns; `A103` returns `1920 x 1080`; `A406` returns `(swap_id = 2, status = 0)`.
3. `A408` with `in = 0xe74`, `out = 0xc` is posted. No `Dxxx` callback, syslog line or class-2 ACK is seen after the post. The next event is the RTKit crashlog message on endpoint `1`; the crash record carries the text `ap_link: callback failed with: 0x5`. No `D590` and no `D006` arrive.
- **Differences from the working build before the swap:** one extra `D415` query (`IOMFBSwapAppleLookSupported`, answered `1`), the new `D134` (answered `u32 0`), the changed class-1 `crc`. Link training, timing export (`TimingElements`, `ColorElements`) and mode set behave as on `AppleDCP-1041.61.1`.
- **Meaning of `0x5`: `[UNKNOWN]`.** It is not one of the four link statuses in §7.2 (`0`, `1`, `2`, `4`). In the earlier §9 runs an `A408` with unacceptable content returned `status = 4` without a crash, so a crash inside `ap_link` points at the transport or argument-unmarshalling layer, not at swap validation. Because no AP callback was outstanding or unanswered at the crash, the leading hypothesis is that the `A408` record size (or the selector's argument list) no longer matches; this is an inference, not a measurement.

**Ordered probe list for Stage B on `AppleDCP-1041.120.7`** (closed by probe 3, see "Working swap" above; kept for the next unknown build; one cold boot per probe; every probe keeps the §8.4 DMA-retention rule):

1. **Attribution, no layout change:** log every endpoint-`0x37` mailbox word from the `A408` post to the crashlog message, and the complete printable crash record. Confirms whether any class-2 callback word precedes the crash.
2. **Size-mismatch signature:** on a boot that has not swapped, send a harmless selector with a deliberately wrong input length (`A403` with `in = 4` instead of `0`). If the DCP crashes with the same `ap_link: callback failed with: 0x5` text, `0x5` is the generic size/unmarshal failure and probes 3 to 5 are size searches; if it returns a link status instead, the `A408` crash is content- or state-related.
3. **`A408`, `in = 0xe9c`, `out = 0xc`** (4-surface form, `S = 0x588`): move every field after `SwapRec` up by `0x28` per the table above; keep the verified `SwapRec` bytes `0x000..0x55f`, zero-fill `0x560..0x587`, then set `u8 1` at `0x51e` and at `0x570`.
4. **`A407`, `in = 0x1bd8`, `out = 0xc`** (10-surface form, `S = 0x588`): same `SwapRec` and first four surfaces as probe 3; six auxiliary surfaces prefilled like absent layers with `aux_surf_null[0..5] = 1`.
5. **`A407`, `in = 0xe9c`** and **`A408`, `in = 0x1bd8`** (selector and form crossed), only if 3 and 4 both crash with the probe-2 signature.
6. On the first accepted submit, record the in/out lengths of `D006`, `D590`, and any of `D592`, `D594`, `D595`, `D598`, and the reply bytes of the submit, and promote the working row of the build matrix to `[VERIFIED-HW]` keyed by class-1 `crc = 0x45bc9ef4`.
7. If probes 3 to 5 all crash: hand back with the probe-1 and probe-2 captures; the record for this build is then outside all public documentation.

#### 10.4.2 Link-Training Sequence on `dcpdptx-port-epic` (`ep=0x2a`) `[VERIFIED-HW]`

Identical on `AppleDCP-1041.61.1` and `AppleDCP-1041.120.7` (HDMI sink through the PCON, `ch=1`). All requests are DCP->AP; "header form" and "per-lane form" are defined in §10.4.3:

| Step | DCP->AP request(s) | Observed value |
|---:|---|---|
| 1 | `GetMaxLinkRate`, `GetSupportsDownspread`, `GetMaxLinkRate`, `SetDownspread` | `0x1e`, `0`, `0x1e`, `0` |
| 2 | `WillChangeLinkConfiguration` -> `SetActiveLaneCount(0)` -> `SetLinkRate(0x1e)` -> `DidChangeLinkConfiguration` -> `SetActiveLaneCount(4)` | Rate `0x1e` = 8.1 Gbit/s per lane (HBR3) |
| 3 | `SetDriveSettings` header form (`count = 4`), then `GetMaxDriveSettings` | The "header form" is the per-lane form (`payload_len = 0x50`) with all four triples `(0, 0, 0)`; `+0x14` reads `0` and the `0xffff_ffff` seen in the first request sits in uninitialised envelope bytes (`+0x1c`) |
| 4 | Three rounds of `SetDriveSettings` per-lane form, each followed by `GetMaxDriveSettings` | Per-lane triples `(0, 1, 0)`, then `(0, 2, 0)`, then `(0, 3, 0)` on all four lanes |
| 5 | Steps 2 to 4 repeat once at rate `0x1e` | Same escalation `1, 2, 3` |
| 6 | `GetMaxLinkRate`, then step 2 with `SetLinkRate(0x14)` | Rate `0x14` = 5.4 Gbit/s per lane (HBR2) |
| 7 | `SetDriveSettings` header form + `GetMaxDriveSettings`, twice | No per-lane form at `0x14`; training completes, HPD is reported present, timings export |
| 8 | After `A413`: `GetMaxLinkRate`, `GetSupportsDownspread`, `GetMaxLinkRate`, `GetDriveSettings` | `GetDriveSettings` is group `1`, `payload_len = 0x50`, `lane_count = 4 @0x00`; no other request byte is an input |

- The escalating per-lane requests are ordinary DisplayPort clock-recovery adjustments `[SPEC]`: the sink asks for more voltage swing and the source re-drives. They arrive whenever training at a rate does not converge at level `0`, on both builds.
- **Consequence of not applying them:** with the PHY left at its power-up drive level, both HBR3 attempts exhaust levels `1..3` and the firmware falls back to HBR2, where training succeeds at level `0`. `1920x1080@59.94` fits HBR2 x 4 lanes. Replying with a failure status to the per-lane form (`0xe000_02c7`) stops training and no timings are exported `[VERIFIED-HW]`.
- **`dptx-phy` registers that realise a swing / pre-emphasis level on `t8132`: `[UNKNOWN]`.** Until they are specified, the port driver acknowledges the request, records the requested levels, and leaves the PHY unchanged.
- **Request census of one cold boot to a live swap on `AppleDCP-1041.120.7` `[VERIFIED-HW]`** (`ch = 1`): group `1` carries only `cmd 3` (`SetDriveSettings`) and `cmd 4` (`GetDriveSettings`), always with `payload_len = 0x50`; every other request is group `0`. `GetMaxDriveSettings` is group `0`, `cmd 2`, `payload_len = 0x20`. Group-`0` payload lengths other than `0x20`: `cmd 0`, `5`, `6` (`0x10`), `cmd 13` (`0x30`) and `cmd 21` (`0xa0`). 49 requests in all: 10 `SetDriveSettings`, 10 `GetMaxDriveSettings`, 1 `GetDriveSettings`.
- Naming correction for §10.4 first bullet: link-rate code `0x1e` is HBR3 and `0x14` is HBR2 `[SPEC]`.

#### 10.4.3 Drive-Settings Wire Contract (`GetMaxDriveSettings`, `SetDriveSettings`, `GetDriveSettings`) `[VERIFIED-HW]` `[COMMUNITY-RE]`

- **Command group:** the `u16` at `'ipcx'` header `+0x02` (called `flags` in §6.2) is the **command group** `[COMMUNITY-RE]`. Group `0` is the port command set of §6.3. Newer firmware adds group `1`, whose command numbers `3` and `4` overlap group `0` and carry the per-lane form. The AP->DCP commands listed with `flags = 8` in §6.3 are group `8`. On `t8132` (`AppleDCP-1041.120.7`) every `SetDriveSettings` and `GetDriveSettings` arrives with group `1` and `payload_len = 0x50`, and `GetMaxDriveSettings` with group `0` `[VERIFIED-HW]`; no group-`0` `cmd 3` or `cmd 4` is sent. Dispatch on `(group, cmd, payload_len)`, never on `cmd` alone.
- Every reply is the request payload returned in place with the same `payload_len`; the envelope status (§6.2 `+0x1c`) is `0`.

| Request | `cmd` | `payload_len` | Request layout | Reply layout |
|---|---:|---:|---|---|
| `GetMaxDriveSettings` | `2` | `0x20` | No inputs | `u32 status = 0 @0x00`; `u32 @0x10`, `u32 @0x14` = the two maximum levels. Public documentation replies `(3, 3)` `[COMMUNITY-RE]`; the owned unit trains with `(0, 3)` plus `u32 3 @0x18` `[VERIFIED-HW]`. Which word is swing and which is pre-emphasis is `[UNKNOWN]`. |
| `SetDriveSettings`, header form | `3` (group `1`) | `0x50` `[VERIFIED-HW]` | Not a separate form: the per-lane form below with four `(0, 0, 0)` triples, sent at the start of training at each rate `[VERIFIED-HW]` | As the per-lane form |
| `SetDriveSettings`, per-lane form | `3` (group `1`) | `0x20 + 12 * lane_count` (`0x50` for 4 lanes; reply capacity `0x90`) | `0x20`-byte envelope: `u32 lane_count @0x10`, `u32 0 @0x14`; the envelope bytes `0x00..0x0f` and `0x18..0x1f` are not initialised (stale words such as `0x20`, `'xcpi'`, pointer-like values or `0xffff_ffff` appear there) `[VERIFIED-HW]`. Then one 12-byte triple per lane at `0x20 + 12 * lane`: `u32 word0` (only `0` observed), `u32 word1` (`0..3` observed), `u32 word2` (only `0` observed) `[VERIFIED-HW]`. `word1` = voltage-swing level, `word2` = pre-emphasis level `[COMMUNITY-RE]`. | `u32 status @0x00`: `0` = applied, `1` = PHY could not apply. Envelope `0x04..0x1f` returned unchanged. Triples: echoed unchanged in the form that programs the PHY, zero-filled in the form that only acknowledges `[COMMUNITY-RE]`. The owned unit completes training on both builds when the request is acknowledged with `status = 0` `[VERIFIED-HW]`; on `AppleDCP-1041.120.7` the reply with the triples echoed unchanged is accepted and leads to a live swap `[VERIFIED-HW]` (the zero-filled treatment was not tried there). |
| `GetDriveSettings`, per-lane form | `4` (group `1`) | `0x20 + 12 * lane_count` (`0x50` live `[VERIFIED-HW]`) | `u32 lane_count @0x00` (`4` live); the rest carries no inputs (zeros, with stale words at `0x40` and `0x48`) `[VERIFIED-HW]` | Bytes `0x00..0x0f` returned unchanged; `u32 status = 0 @0x10`; `0x14..0x1f` zero; triples of the last applied `SetDriveSettings` at `0x20 + 12 * lane` `[COMMUNITY-RE]`. This is the request seen live after mode set; the owned unit reaches a live swap with this reply carrying the recorded triples (`(0, 0, 0)` after training settles at HBR2) `[VERIFIED-HW]`. Whether the firmware acts on the returned triples is `[UNKNOWN]`. |

- **Validity limits for a requested triple `[COMMUNITY-RE]` `[SPEC]`:** `word0 == 0`, `word1 <= 3`, `word2 <= 3`, `word1 + word2 <= 3`; `lane_count` is `1`, `2` or `4` and equals the lane count of the preceding `SetActiveLaneCount`. A request outside these limits is refused at the envelope level, not acknowledged.
- **State a port driver keeps:** the last accepted per-lane triples and their lane count. `SetLinkRate` invalidates them (a new rate restarts training at level `0`). A per-lane `GetDriveSettings` before any accepted per-lane `SetDriveSettings`, or with a different lane count, has no defined reply in public documentation (it is refused there) `[COMMUNITY-RE]`.
- **Older group-`0` form (public documentation for firmware up to `14.x`, `payload_len = 0x2c`) `[COMMUNITY-RE]`:** `u32 @0x00` carries the lane count in both directions for `GetDriveSettings` and `0` in the `SetDriveSettings` reply; seven `u32` words at `0x10..0x2b`; the two stored levels are the words at `0x20` and `0x28`, with `0x24` returned as `0`. Not observed on `t8132`.
