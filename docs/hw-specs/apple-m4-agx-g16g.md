# Apple M4 (`apple,t8132`) AGX G16G GPU Hardware Interface Specification

- **Target Silicon / GPU:** Apple M4 (`apple,t8132`), `AGX` `G16G` (`AGX3B` shader ISA, `HAL 200`, `G16G` runtime binary size `0x19_c000` `[OWNED-HW-FACT]`; `catalog/gpus.toml` `[SPEC]` profile `["26.6", "27.2"]`)
- **Policy:** Clean-room Stage-A factual hardware specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md) and [apple-m4-t8132.md](apple-m4-t8132.md)
- **Provenance Tags (applied to every hardware fact):**
  - `[VERIFIED-HW]` — Directly observed and verified live on our owned M4 (`t8132`) hardware.
  - `[DT-VERIFIED]` — Observed directly in the owned M4 (`t8132`) Apple Device Tree (`ADT`) dump.
  - `[OWNED-HW-FACT]` — Observed directly in the owned M4 (`t8132`) `macOS` hardware ABI / `pmap-io-ranges` constant tables.
  - `[COMMUNITY-RE]` — Unprotectable public hardware interface facts (MMIO bases, register offsets, bitfields, PTE flag masks, wire struct layouts, and bring-up ordering) cross-checked against public Apple Silicon community hardware documentation (`m1n1`, Asahi Linux, Gravity Linux).
  - `[PUBLIC-HW-DOC]` — Unprotectable public hardware descriptor and AGX ISA encodings from Mesa `asahi` (`SPDX-License-Identifier: MIT`) and Dougall Johnson's `applegpu` hardware documentation.
  - `[SPEC]` — Public architectural specification (ARMv8/ARMv9 16 KiB translation, ARMv8.4 outer-shareable `tlbi *os`, RTKit v12 mailbox protocol, and TBDR GPU architecture).
  - `[NEEDS-LIVE-PROBE]` — Must be probed and confirmed on live owned M4 hardware during Stage-B bring-up before relying on it in production.

---

## 1. M4 (`t8132`) `sgx@0`, `gfx-asc`, PMGR, PMP & Pre-Boot Hardware Map

### 1.1 Device Tree Nodes, MMIO Windows, IRQs & Power Prerequisites `[DT-VERIFIED]` `[COMMUNITY-RE]`

| Node / Sub-window | Compatible / Role | Physical Base | Size | Interrupts / Gates / Notes |
|---|---|---:|---:|---|
| `sgx@0` `reg[0]` | `gpu,t8132`, `device_type = "sgx"` | `0x3_0000_0000` | `0x400_0000` (64 MiB) | `interrupt-parent` = AIC3 (`0xba`); `interrupts` = `[0x3cf, 0x3d0, 0x3d1, 0x3d2, 0x3e5, 0x3e7, 0x3de, 0x3e0]`; `interrupts-valid = 0xdf` `[DT-VERIFIED]` |
| `sgx@0` `reg[1]` | Fender / sub-region (`reg[0] + 0xd0_0000`) | `0x3_00d0_0000` | `0x18_0000` (1.5 MiB) | Sub-window containing chip ID, Fender control, TX cursors (`+0xd6_0000`/`+0xd6_4000`), and `FNDR` `[DT-VERIFIED]` `[OWNED-HW-FACT]` |
| `SAPT` (`pmap-io-ranges` `TPAS`) | GPU Secure Page Table / Aperture window | `0x3_00d5_0000` | `0x8000` (32 KiB) | Flags `0x0000_4007`; `reg[0] + 0xd5_0000` `[OWNED-HW-FACT]` |
| `FNDR` (`pmap-io-ranges` `RDNF`) | Fender sub-window | `0x3_00e0_0000` | `0x4000` (16 KiB) | Flags `0x0000_4007`; `reg[0] + 0xe0_0000` `[OWNED-HW-FACT]` |
| `sgx@0` `meta-sw-interrupt[0..1]` | AIC3 SW IRQ doorbells | `0x3_8101_4048` / `_4248` | `0x4000` | Software interrupt doorbell pages (`AIC3`) `[DT-VERIFIED]` |
| `gfx-asc@2600000` `reg[0]` | `iop,ascwrap-v6`, `role = "GFX"` | `0x3_0260_0000` | `0x8_8000` (544 KiB) | ASCv6 CPU control & mailbox (`agx_mbox` at `+0x8000`, size `0x4000`) `[DT-VERIFIED]` |
| `gfx-asc@2600000` `reg[1]` | Secondary ASC register (`IORVBAR`) | `0x3_0205_0000` | `0x8` (8 B) | Companion 8-byte ASC `IORVBAR` register (bit `0` = lock) `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| `iop-gfx-nub` | `iop-nub,rtbuddy-v2` (child of `gfx-asc`) | — | — | `firmware-name = "GFX"`, `pre-loaded = 1`, `KDebugCoreID = 17`, `power-managed = "true"`, `coredump-enable = 0x40` `[DT-VERIFIED]` |
| `pmgr` (`ps_gfx`) | Top-level GFX PMGR domain | `0x3_8070_0250` | `0x4` (in `0x3_8070_0000`, `0x14000`) | Top-level 32-bit PMGR register for GPU (no parent domain; `ps_pmp` = `0x3_8070_0488`, `ps_pms_sram` = `0x3_8070_0490`) `[COMMUNITY-RE]` |
| `pmp_report` | PMP power-vote block (`pmp_report_agx`) | `0x3_803c_0000` | `0x2_0000` | 64-bit vote registers for `pmp_report_agx` bit `4` (`0x10`) `[COMMUNITY-RE]` |

**Early Boot Prerequisites (MUST run before touching `sgx` or `gfx-asc`) `[COMMUNITY-RE]`:**
1. **Disable SAPT protection in RAM:** Read ADT `/arm-io/sapt` properties `table-address` (`u64`) and `n-entries` (`u64`, equal to `mem_size_actual / 0x4000`). Compute `table_size = (n_entries + 3) / 4` (4 × 16 KiB pages per byte), zero `table_size` bytes at `table-address`, and execute `dsb sy`.
2. **Clear DART `FPAG` clock protection (where present):** On DARTs exposing `clock-protection-slice-index` and an `FPAG` register bank, clear bit `4` (`0x10`) at `fpag_base + 0x140 + (slice - 1) * 0x40` (skip if readback is `0xdeadbeef` or `0xffff_ffff`).
3. **Power on `ps_gfx` (`0x3_8070_0250`):** Read 32-bit, clear `AUTO_ENABLE` (bit `28`), `WAS_CLKGATED` (bit `9`), `WAS_PWRGATED` (bit `8`), and `PS_TARGET` (bits `[3:0]`); OR `PS_TARGET = 0xf` (active); write back; poll `PS_ACTUAL` (bits `[7:4]`) until `== 0xf` (10 ms timeout; `0x4` = clock-gate, `0x0` = power-gate). *(ADT child gates `0x37` `GFX`, `0x13b` `GFX-ASC`, `0x13c` `GFX-BUSY`, `0x13d` `GFX-SGX`, clock ID `0x17d` `GFX_BYP` `[DT-VERIFIED]`.)*
4. **Assert `pmp_report_agx` vote (bit `4` = `0x10` at `0x3_803c_0000`):** Ensure `ps_gfx` is active first. Read 64-bit `0x3_803c_1880` (`tgt_read`), OR `0x10`, write 64-bit `0x3_803d_0c40` (`tgt_write = base + 0x10c40`). Read 64-bit `0x3_803c_0010` (`status`): if bit `0` (`PMP_REPORT_READY`) is set, poll 64-bit `0x3_803c_1900` (`actual`) until `(val & 0x10) != 0` (100 us interval, 50 ms timeout). Keep `ps_gfx` active and bit `4` asserted whenever PMP is running (PMP polls SGX MMIO and faults if `ps_gfx` is powered down). Optional companion blocks when PMP is active: `event-config` at `0x3_828a_c000` (`0x2c` B) and `perf-vote` at `0x3_8280_4000` (`0x4` B; low nibble = DCS F1..F6, high nibble = SoC VMIN..VOVD; default active vote `0x35`).

- **`sgx@0` capability flags `[DT-VERIFIED]`:** `uat-vaddr-size = 43` (`0x2b`, 42-bit IAS per TTBR signed split), `gptbat-ready = 1`, `agx-address-space-mgmt-mode = 1`, `has-kf = 1`, `gpu-supports-higher-mA = 1`, `gpu-turbo-controller-input = 1`, `metal-standard = 0x100`, `opengl-standard = 0x300`, `gpu-perf-base-pstate = 3`, `perf-state-count = 16` (`0x10`), `gpu-num-perf-states = 15` (`0x0f`).
- **ASC Mailbox Interrupt Order `[COMMUNITY-RE]`:** `[993, 994, 995, 996]` (`[0x3e1, 0x3e2, 0x3e3, 0x3e4]`) for `[send-empty, send-not-empty, recv-empty, recv-not-empty]` (note: raw ADT lists the two pairs reversed `[0x3e2, 0x3e1, 0x3e4, 0x3e3]`).

### 1.2 `asc` (`0x3_0260_0000`) & `sgx` (`0x3_0000_0000`) MMIO Registers `[OWNED-HW-FACT]` `[COMMUNITY-RE]`

| Block | Base (Size) | Offset | Width | Function / Required Value |
|---|---|---:|---:|---|
| `asc` | `0x3_0260_0000` (`0x8_8000`) | `+0x0040` | 32 | `IDLE_CTRL`: bit `0` idle control check `[COMMUNITY-RE]` |
| `asc` | `0x3_0260_0000` | `+0x0044` | 32 | `CPU_CONTROL`: bit `4` (`0x10`) = RUN. Cold check expects `(ctrl & 0x10) == 0`; set `\|= 0x10` to start ASC `[COMMUNITY-RE]` |
| `asc` | `0x3_0260_0000` | `+0x0048` | 32 | `CPU_STATUS`: cold idle check expects `(status & 3) == 2` `[COMMUNITY-RE]` |
| `agx_mbox` | `0x3_0260_8000` (`0x4000`) | `+0x0110` | 32 | `A2I_CONTROL`: bit `0` = ENABLE, bit `16` = FULL, bit `17` = EMPTY `[COMMUNITY-RE]` |
| `agx_mbox` | `0x3_0260_8000` | `+0x0114` | 32 | `I2A_CONTROL`: bit `0` = ENABLE, bit `16` = FULL, bit `17` = EMPTY, `[23:20]` = count `[COMMUNITY-RE]` |
| `agx_mbox` | `0x3_0260_8000` | `+0x0800` / `+0x0808` | 64 | `A2I_SEND0` (`msg0: u64`) / `A2I_SEND1` (`msg1: u32` endpoint in `[31:0]`). Poll `!FULL`, `dsb sy`, write SEND0 then SEND1 `[COMMUNITY-RE]` |
| `agx_mbox` | `0x3_0260_8000` | `+0x0830` / `+0x0838` | 64 | `I2A_RECV0` (`msg0: u64`) / `I2A_RECV1` (`msg1` in `[31:0]`). Poll `!EMPTY`, read RECV0 then RECV1, `dsb sy` `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` (`0x400_0000`) | `+0x00d8c0`, `+0x00d8c8`, `+0x017030` | 64 / 32 | Fault diagnostics (two 32-bit reads): `0xd8c0` = fault info (`[0]` valid, `[3:1]` reason, `[4]` read=1/write=0, `[8:7]` level, `[16:9]` unit, `[22:17]` vm_slot, `[29:23]` sideband); `0xd8c8` = `fault_va >> 6`; `0x17030` = status `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` | `+0xd0_4000` | 32 | `ID_VERSION`: non-zero and `!= 0xffff_ffff`; `(val >> 8) & 0xff` = revision (`0x00`=A0, `0x10`=B0, `0x11`=B1) `[OWNED-HW-FACT]` `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` | `+0xd0_4010`, `+0xd0_4014`, `+0xd0_401c` | 32 | `ID_COUNTS_1`, `ID_COUNTS_2`, `ID_CLUSTERS` `[OWNED-HW-FACT]` `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` | `+0xd0_6030` | 32 | Fender / dynamic gating control: **write `0x6`** before starting ASC (bit `2` disables dynamic Fender gating) `[OWNED-HW-FACT]` `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` | `+0xd6_0000` (16 KiB) | 32 | Host-owned `tail` (write) cursors for work channels `0..11` (`+0x00..+0x58`) and DevCtrl (`+0x60`). Also mapped to fw VA `0xffff_fc20_0002_0000` (`FW_SHARED_RO`) `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` | `+0xd6_4000` (16 KiB) | 32 | FW-owned `read` & `done` cursors for work channels `0..11` (`+0x00..+0xb8`) and DevCtrl (`+0xc0`/`+0xc8`). Also mapped to fw VA `0xffff_fc20_0002_8000` (`FW_SHARED_RW`) `[COMMUNITY-RE]` |
| `sgx` | `0x3_0000_0000` | `+0xe0_1000`, `+0xe0_1010`, `+0xe0_1014` | 32 | `FNDR`: GPC p-state (`[3:0]`), power IRQ enable (`[2:0]`), power IRQ status W1C `[OWNED-HW-FACT]` |
| `sgx` | `0x3_0000_0000` | `+0x100_0104`, `+0x100_0108` | 32 | Pre-boot SGX enable registers: **RMW `\|= 1`** on both before starting ASC `[COMMUNITY-RE]` |

### 1.3 Pre-Loaded Firmware Segments & Reserved Memory Regions (`ADT /arm-io/sgx`) `[DT-VERIFIED]` `[COMMUNITY-RE]`

All 5 iBoot/ADT GPU regions MUST be preserved (`no-map`, non-overlapping, 16 KiB-aligned base & size, physical `< 1 << 42`). Stage 1 / kernel MUST NOT wipe or relocate them (only `handoff` is initialized by host while ASC is stopped, and `ttbs` + `pagetables` are updated via UAT):

| Logical Role | ADT `/arm-io/sgx` / `iop-gfx-nub` Property | Observed Example PA (`t8132`) | GPU VA (if pre-mapped) | Size | Host Handling |
|---|---|---:|---:|---:|---|
| Pre-loaded FW `__TEXT` | `iop-gfx-nub` `segment-ranges[0]` | `0x100_00cc_0000` | `0xffff_fc00_0000_0000` | `0x6_0000` | Preserve untouched (`pre-loaded = 1`) `[DT-VERIFIED]` |
| Pre-loaded FW `__DATA` | `gfx-data-base` / `-size` (`segment-ranges[1]`) | `0x100_0115_0000` | `0xffff_fc00_0006_0000` | `0x13_c000` | Preserve intact; serves RTKit `EARLY_CRASHLOG` subrange (`WB`) `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| Hardware context table (`uat-ttbs`) | `gpu-region-base` / `ttbat-phys-addr-base` (`<< 14`) | `0x103_fffb_8000` | — | `0x4000` | Write 64 × 16 B `[ttbr0, ttbr1]` slots (`WB` + `dc cvac`) `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| Firmware L1 root & boot tables (`uat-pagetables`) | `gfx-shared-region-base` / `-size` | `0x103_fff7_8000` | — | `0x4_0000` | Borrow as firmware TTBR1 root; extend with kernel-owned L2/L3 tables; never free pre-existing tables `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| Shared L2 table (`uat-l2`) | `gfx-shared-l2-region-base` / `-size` | `0x103_fff7_4000` | — | `0x4000` | Preserve intact; referenced by bootloader-seeded `pagetables` `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| UAT/FW boot handoff (`uat-handoff`) | `gfx-handoff-base` / `-size` | `0x103_fff7_0000` | — | `0x4000` | Host initializes magic & fields while ASC is stopped (see §2.4) `[DT-VERIFIED]` `[COMMUNITY-RE]` |
| Firmware private VM aperture | `rtkit-private-vm-region-base` / `-size` | — | `0xffff_fc00_0000_0000` | `0x20_0000_0000` | 128 GiB `TTBR1` kernel/firmware GPU VA window `[DT-VERIFIED]` |
| `SAPT` (RAM) / `CARV` | `/arm-io/sapt` `table-address`, `n-entries` | `0x103_e52c_0000` / `0x103_e52b_c000` | — | `0x4_0000` / `0x4000` | Zero `(n_entries + 3) / 4` bytes + `dsb sy` during early boot `[OWNED-HW-FACT]` `[COMMUNITY-RE]` |

*(Always read physical addresses dynamically from the live ADT/FDT rather than hardcoding the example addresses above; qualified iBoot/firmware build tag: `mBoot-18000.161.10` `[COMMUNITY-RE]`. The examples are the `mBoot-18000.161.10.702.4` (`macOS 26.7.3`) values `[VERIFIED-HW]`: that build moved `__TEXT`, `__DATA` and the `SAPT` table relative to the earlier build (`__TEXT` `0x100_00cd_c000`+`0x5_c000`, `__DATA` `0x100_0116_4000`+`0xf_8000` at `0xffff_fc00_0005_c000`, `SAPT` `0x103_e52c_4000`), while `gpu-region-base`, `gfx-shared-region-base`, `gfx-shared-l2-region-base` and `gfx-handoff-base` stayed put. `text_size + data_size` stays `0x19_c000` and `__DATA` follows `__TEXT` directly in GPU VA.)*

### 1.4 `t8132` GPU `perf-states` Table (`16` entries, base = `3`) `[DT-VERIFIED]`

Each 8-byte `perf-states` tuple in `sgx@0` encodes `[freq_hz: u32, volt_mv: u32]` little-endian (`P0..P15`, paired with `perf-states-sram` for SRAM mV):

| State | Freq (MHz) | Volt (mV) | Role | State | Freq (MHz) | Volt (mV) | Role |
|---:|---:|---:|---|---:|---:|---:|---|
| `P0` | `0` | `125` | Off / idle | `P8` | `1170` | `810` | Active |
| `P1` | `338` | `600` | Active | `P9` | `1152` | `860` | Active |
| `P2` | `618` | `640` | Active | `P10` | `1278` | `860` | Active |
| `P3` | `796` | `670` | **Base** (`gpu-perf-base-pstate = 3`) | `P11` | `1204` | `890` | Active |
| `P4` | `928` | `715` | Active | `P12` | `1338` | `890` | Active |
| `P5` | `952` | `765` | Active | `P13` | `1326` | `965` | Active |
| `P6` | `1056` | `765` | Active | `P14` | `1470` | `965` | Active |
| `P7` | `1053` | `810` | Active | `P15` | `1578` | `1025` | Peak |

---

## 2. 42-bit Per-TTBR 16 KiB UAT (Unified Address Translator) & Handoff Region

### 2.1 Translation Geometry & Virtual Address Map `[COMMUNITY-RE]` `[SPEC]`

- **Granule:** `16 KiB` (`PAGE_SHIFT = 14`, `2,048` 8-byte descriptors per L2/L3 table).
- **Address Widths:** **IAS = 42 bits per TTBR** (`0 .. 0x400_0000_0000`, 43-bit signed split total), **OAS = 42 bits** (`phys_mask = 0x0000_03ff_ffff_c000`).
- **3-Level Walk:**
  - **L1 (`64` entries):** `VA[41:36]` (`shift = 36`, `index_mask = 0x3f << 36`)
  - **L2 (`2,048` entries):** `VA[35:25]` (`shift = 25`, `index_mask = 0x7ff << 25`)
  - **L3 (`2,048` entries):** `VA[24:14]` (`shift = 14`, `index_mask = 0x7ff << 14`)
- **VA Space Partition:**
  - **Firmware TTBR1 (`uat-pagetables` root):** `0xffff_fc00_0000_0000 .. 0xffff_ffff_ffff_c000`
    - `0xffff_fc00_0000_0000+`: iBoot pre-mapped FW `__TEXT`/`__DATA` (untouched)
    - `0xffff_fc20_0000_0000 .. 0xffff_fc20_ffff_ffff`: core FW control/status/rings/bundle/heaps
    - `0xffff_fc21_8020_0000 .. 0xffff_fc21_8100_0000`: FW MMIO register aperture (`HwData` MMIO table)
    - `0xffff_fc21_8100_0000` / `0x8100_8000`: mapping notification state & ring
    - `0xffff_fc21_8140_0000 .. +0x400_0000` (64 MiB): user timestamp aperture
    - `0xffff_fc22_0000_0000 .. 0xffff_fc23_0000_0000` (4 GiB): dynamic `Work` arena (`WORK_BASE`, aliased into client low space)
    - `0xffff_fc23_0000_0000+`: dynamic firmware objects (queues, TVB pools)
  - **Client/GPU TTBR0 (`0x4000 .. 0x3ff_ffff_8000`):**
    - `0x10_0000_0000`: `CONTEXT_BASE` (TA registers encode 32-bit offsets relative to `0x10_0000_0000`; fixed render aliases at `0x10_0008_0000`, `0x10_0008_8000 + i*0x28000` for 11 initial TVB blocks, `0x10_0024_0000`, `0x10_0025_8000`, plus VM kernel carveout `>= 512 MiB` inside `0x10_0000_0000..0x11_0000_0000`)
    - `0x70_0000_0000 .. 0x70_0518_0000`: global/device & private compute FList pool VAs (reserved from user buffer binds)
    - `0x71_0000_0000 .. 0x72_0000_0000`: 4 GiB GPU alias window for Compute `Work` pages (`0x71_0000_0000 + (work_va - WORK_BASE)`)
    - `0x72_0000_0000 .. 0x73_0000_0000`: 4 GiB GPU alias window for Render `Work` pages (`0x72_0000_0000 + (work_va - WORK_BASE)`)
    - `0x100_0000_0000`: **`USC_EXEC_BASE`** (`1 << 40`; all `bg`/`eot`/VS/FS/CS shader binary offsets are relative to `0x100_0000_0000`)

### 2.2 `TTBAT` (`uat-ttbs`) Table & Context Slot Binding `[COMMUNITY-RE]` `[OWNED-HW-FACT]`

- **Table Layout:** `64` slots × `16` bytes (`[ttbr0: u64, ttbr1: u64]`) at ADT `gpu-region-base` (`ttbat-phys-addr-base << 14`).
- **Entry Encoding (`u64`):** `(l1_pa & 0x0000_03ff_ffff_c000) | ((slot as u64) << 48) | 1`.
- **Firmware Root vs `TTBAT` Slot 0:** Firmware itself continues running on the bootloader-seeded **`uat-pagetables` (`gfx-shared-region`)** as its independent global TTBR1 root. `TTBAT` **Slot 0** holds a separate device-global `AddressSpace` (`low.ttb() | 1`, `high.ttb() | 1`) whose `low` root maps global GPU alias pages (`0x70_0000_0000+`, `0x71_...`, `0x72_...`).
- **Slots `1..63`:** Client VM ASIDs. Render and Compute use **separate `AddressSpace` low roots** per VM (sharing user buffer mappings) so their private TVB/FList VAs do not collide. Slot 1 is bound to the opening client during boot and later dynamically rebound to active compute/render roots.
- **Safe Context Slot Rebind Sequence (when `context_users[slot] == 0`):**
  1. Clear bit `0` (`&= !1`) on both `ttbs[slot*16]` and `ttbs[slot*16 + 8]`.
  2. `dc cvac` on `ttbs + slot*16`; `dsb oshst`.
  3. `tlbi aside1os, (slot << 48)`; `dsb osh`; `isb`.
  4. Write new `low | (slot << 48) | 1` and `high | (slot << 48) | 1` (when binding).
  5. `dc cvac` on `ttbs + slot*16`; `dsb sy`.

### 2.3 Exact Page-Table Entry Bits `[COMMUNITY-RE]` `[OWNED-HW-FACT]`

- **L1 / L2 Table Descriptor:** `(next_table_pa & 0x0000_03ff_ffff_c000) | 0x3` (`VALID | TABLE`).
- **L3 Page Descriptor:** `(phys_pa & 0x0000_03ff_ffff_c000) | 0x3 | (1 << 10) [AF] | (ng << 11) | (attr << 2) | (ap << 6) | (1 << 55) [GPU_ACCESS] | (pxn << 53) | (uxn << 54)`.
  - `ng = 0` for borrowed global firmware `uat-pagetables` root; `ng = 1` for owned `AddressSpace` tables (slot 0 and client slots `1..63`).
  - `attr`: `0` = Cached (FW private), `1` = Device (FW MMIO), `2` = Uncached/Coherent (FW shared & all GPU-accessible pages).
  - `ap`: `0` = default none, `1` = FW-only, `2` = GPU-only.

| Profile | `ap` | `uxn` | `pxn` | `attr` | `ng` | Fixed Flag Mask (`u64`) |
|---|---:|---:|---:|---:|---:|---:|
| `FW_PRIV_RW` | 1 | 1 | 0 | 0 | 0 | `0x00c0_0000_0000_0443` |
| `FW_SHARED_RW` | 1 | 1 | 0 | 2 | 0 | `0x00c0_0000_0000_044b` |
| `FW_SHARED_RO` | 1 | 0 | 0 | 2 | 0 | `0x0080_0000_0000_044b` |
| `FW_MMIO_RW` | 1 | 1 | 0 | 1 | 0 | `0x00c0_0000_0000_0447` |
| `FW_MMIO_RO` | 1 | 0 | 0 | 1 | 0 | `0x0080_0000_0000_0447` |
| `GPU_SHARED_RW` | 2 | 1 | 0 | 2 | 1 | `0x00c0_0000_0000_0c8b` |
| `GPU_SHARED_RO` | 2 | 0 | 0 | 2 | 1 | `0x0080_0000_0000_0c8b` |
| `GPU_SHARED_WO` | 2 | 0 | 1 | 2 | 1 | `0x00a0_0000_0000_0c8b` |

### 2.4 Cache Maintenance, ARMv8.4 TLBI & Handoff Page `[COMMUNITY-RE]` `[SPEC]`

- **Coherency:** G16G firmware RAM is hardware-coherent with CPU writeback mappings (`dsb sy` suffices on live firmware objects; no per-submission `dc civac` needed). **Page-table edits, `TTBAT` edits, and cold `uat-handoff` initialization MUST clean CPU cache lines (`dc cvac` per 64 B line) + `dsb sy`.**
- **UAT TLB Invalidation (NOT `sgx + 0xd0_80xx`):** Uses ARMv8.4 outer-shareable `tlbi` instructions (hardware-broadcast to UAT):
  - ASID flush: `tlbi aside1os, (asid << 48)` followed by `dsb sy`.
  - Range flush (loop `va` in `start..end` step `0x4000`, `op = (va >> 12) & 0x0000_0fff_ffff_fffc`):
    - Client ASID: `tlbi vae1os, op | (asid << 48)`
    - Global firmware (`uat-pagetables`): `tlbi vaae1os, op`
    - Followed by `dsb sy`.
- **Handoff Page (`uat-handoff`, WB mapped, initialized while ASC is stopped):**
  - `+0x000` (`u64`): `0x4b1d_0000_0000_0002` (AP magic; firmware writes its magic at `+0x008`)
  - `+0x018` (`u32`): `0xffff_ffff` (`CURRENT_CTX` = none)
  - `+0x640` (`u64`): `0` (clear end of 65-slot flush table: slots at `+0x020 + slot*0x18`, stride `0x18` = `[state, addr, size]`, slot `0x40` = shared)
  - Clean full 16 KiB page with `dc cvac` (64 B stride) + `dsb sy`.

---

## 3. `gfx-asc` RTKit v12 Boot & `G16G` Initialization Graph

### 3.1 RTKit v12 Endpoints, Quirks & Handshake `[COMMUNITY-RE]` `[SPEC]`

- **System endpoints:** `0x00` MGMT, `0x01` CRASHLOG, `0x02` SYSLOG, `0x03` DEBUG, `0x04` IOREPORT, `0x07` SYSTEM7, `0x08` OSLOG.
- **Application endpoints:** `0x20` Firmware Init & Async Notifications, `0x21` Doorbell Kicks.
- **Mandatory `t8132` GFX ASC RTKit quirks:**
  1. **`EARLY_CRASHLOG`:** Immediately when EP `0x01` appears in `EPMAP`, send `STARTEP(0x01)`. Firmware sends a buffer request on EP `0x01` carrying an IOVA inside `gpu-firmware` (`gfx-data`) (`size = bits[51:44] << 12`, `iova = bits[43:0]`). Map that subrange WB and **echo the exact received `msg` back on EP `0x01`**. Wait for this crashlog buffer handshake before sending `AP_PWR_STATE(ON = 0x20)`.
  2. **System EP `0x07`:** Start all remaining advertised system EPs (`0x02, 0x03, 0x04, 0x07, 0x08`) after `EPMAP_LAST`. On EP `0x07`, reply to buffer requests with `type = 5` in bits `[59:52]`, and echo message types `0x8` and `0xc` back unchanged.
  3. After `IOP_PWR_STATE_ACK(0x20)` + crashlog ready + `AP_PWR_STATE_ACK(0x20)`, send `STARTEP(0x20)` and `STARTEP(0x21)`.
- **Init Publication & Ack:**
  - Send on **`ep = 0x20`**: `0x0081_0c20_0010_0000` (`(0x81 << 48) | (ROOT_ADDRESS & 0x0fff_ffff_ffff)`, where `ROOT_ADDRESS = 0xffff_fc20_0010_0000`).
  - Poll **`status_a + 0x14`** (`0xffff_fc20_0003_f194`) until `u32 == 1` (timeout 3 s).
- **Firmware Notification:** Firmware notifies host on **`ep = 0x20`**, `msg = 0x0042_0000_0000_0000`.
- **Clean Quiesce / Shutdown (for Warm `KernelKexec`):** Drain active queues/stamps -> `AP_PWR_STATE(QUIESCED = 0x10)` -> wait ack -> `IOP_PWR_STATE(SLEEP = 0x01)` -> wait ack -> snapshot/restore `TTBAT` slots & `tlbi aside1os` (`dc cvac; dsb sy`).

### 3.2 `InitData` (`RootPointers`, `0xc8` B at `0xffff_fc20_0010_0000`, `FW_SHARED_RO`) `[COMMUNITY-RE]`

| Offset | Type | Value / Target VA | Role |
|---:|---|---|---|
| `+0x00` | `u64` | `0x0c89_c357_8392_04b8` | `G16G` ABI magic/version (`[0x04b8, 0x8392, 0xc357, 0x0c89]`) |
| `+0x08` | `u64` | `0xffff_fc20_0010_8000` | `region_a` (16 KiB zeroed, `FW_SHARED_RO`) |
| `+0x18` | `u64` | `0xffff_fc20_c04f_5a40` | `main_config` (`BUNDLE_ADDRESS + 0x1da40`, `0x500` B inside `bundle`) |
| `+0x20` | `u64` | `0xffff_fc20_000f_8000` | `region_c` (16 KiB, `FW_SHARED_RO`) |
| `+0x2c` | `u32` | `1` | Constant |
| `+0x30` | `u16`/`u8`/`u8` | `0x4000`, `14`, `3` | `uat_page_size`, `uat_page_bits`, `uat_num_levels` |
| `+0x34..+0x93` | `[0x20 B; 3]` | Shifts `(36, 25, 14)`, entries `(64, 2048, 2048)` | `UatLevelInfo[3]`: `+0x00=[8,14,14,shift]`, `+0x04=entries:u16`, `+0x06=0x4000:u16`, `+0x08=1:u64`, `+0x10=0x0000_03ff_ffff_c000:u64`, `+0x18=((entries-1)<<shift):u64` |
| `+0xa8` | `u64` | `0xffff_fc20_0003_f180` | `status_a` (inside `0xffff_fc20_0003_0000` `+0xc4000` `FW_SHARED_RW`; pre-init `+0x04 = 1`; fw writes `+0x14 = 1` on init accept) |
| `+0xb0` | `u64` | `0xffff_fc20_0003_0000` | `status_b` (pre-init `+0x04 = 1`) |
| `+0xb8` | `u64` | `0xffff_fc20_0003_eb00` | `extra_0` (`0x680` B thermal/power policy object) |
| `+0xc0` | `u64` | `0xffff_fc20_000f_3440` | `extra_1` (inside `0x30000..0xf4000` `FW_SHARED_RW`; `bundle + 0x8ed0` points to `extra_1 + 0x80`) |

### 3.3 `Bundle` (`0x24000` B allocated at `0xffff_fc20_c04d_8000`, `FW_PRIV_RW`), `RegionC` & `Extra0` `[COMMUNITY-RE]`

The `bundle` embeds `HwData`, power/DVFS/thermal controllers, all 12 Work TX rings, `MainConfig`, and the `0x4000`-byte DeviceControl ring (`+0x1df00..+0x21eff`):

- **`HwData` (`bundle + 0x0000 .. +0x3db3`):**
  - `+0x0028` (`u64`): `TIMESTAMP_BASE = 0xffff_fc21_8140_0000` (64 MiB user timestamp aperture).
  - `+0x0640 + slot * 0x28` (`MmioRegion`, 40 B each: `+0x00 phys: u64`, `+0x08 fw_va: u64`, `+0x10 size: u32`, `+0x14 stride: u32`, `+0x18 relative: u64`, `+0x20 flags: u32` where bit `1` = RW else RO):
    - **CRITICAL `+0x18` (`relative`) rule:** For SGX-relative slots (`17, 26, 27, 28, 29, 31, 32, 36, 40`), `+0x18` MUST store the **SGX byte offset** (`0x0, 0xd04000, 0xd0d000, 0xd58000, 0xd10000, 0xd40000, 0xd60000, 0xe00000, 0xe1c000`) — NOT boolean `1`. For all non-relative slots (`0, 3, 9, 10, 12, 14, 15, 22, 39, 41`), `+0x18` MUST be `0`.
    - Slot `0`: AIC `meta-sw-interrupt` page (last 20-byte entry, page-aligned, size `0x4000`, `relative = 0`, flags `2`).
    - Slot `3`: MCC instances (`0x2_201c_4000 + bit*(1<<25)` per set bit in `active-mcc-bit-vector`, default `0x3`, stride `0x18000`, `relative = 0`, flags `2`).
    - SGX-relative (`base = 0x3_0000_0000`, `+0x18 = offset`): `(17, 0x0, 0x20000, 2)`, `(26, 0xd04000, 0x8000, 2)`, `(27, 0xd0d000, 0x1000, 2)`, `(28, 0xd58000, 0x8000, 2)`, `(29, 0xd10000, 0x4000, 2)`, `(31, 0xd40000, 0x4000, 2)`, `(32, 0xd60000, 0x8000, 2)`, `(36, 0xe00000, 0x4000, 0)` [MTR thermal], `(40, 0xe1c000, 0x4000, 2)`.
    - SGX non-relative (`base = 0x3_0000_0000`, `+0x18 = 0`): `(22, 0x1000000, 0x8000, 2)`, `(39, 0xe08000, 0x8000, 2)`, `(41, 0xe1f800, 0x4000, 2)`.
    - Fixed SoC (`+0x18 = 0`): `(9, 0x3_803d_0000, 0x1000, 2)`, `(10, 0x3_803c_0000, 0x2000, 0)`, `(12, 0x5_0165_c000, 0x4000, 2)`, `(14, 0x3_8028_0000, 0x8000, 0)`, `(15, 0x3_8c84_0000, 0x24000, 0)`.
    - Pack sorted by slot index sequentially into FW VA starting at `0xffff_fc21_8020_0000` with 1 guard page (`0x4000`) between entries (limit `0xffff_fc21_8100_0000`), mapped `FW_MMIO_RW` (`flags & 2 != 0`) or `FW_MMIO_RO`.
  - Chip/clock scalars (`u32`): `+0xe90 = 0x8132`, `+0xe94 = rev >> 4`, `+0xe98 = rev & 7`, `+0xea0 = 1` (`gpc_en`), `+0xeb8 = 1`, `+0xec8 = 1`, `+0xed0 = 24000`, `+0xed8 = period_ms`, `+0xee0/+0xee4/+0xee8 = 1`, `+0xfc4 = max_pstate`, `+0x1cd8 = max_pstate`, `+0x2604 = 1`.
  - Perf tables (grouped by distinct voltage levels from ADT `perf-states`, index `0` = off, up to `16` states; frequencies in MHz, voltages in mV):
    - Table A (`+0xfc8`): `freq_a[s]` at `+0xfc8 + s*4`; `core_mv[s]` repeated 16× at `+0x1008 + s*0x40`; `sram_mv[s]` repeated 16× at `+0x1408 + s*0x40`.
    - Table B (`+0x1cdc`): `freq_b[s]` at `+0x1cdc + s*4`; `core_mv[s]` (1×) at `+0x1d1c + s*0x40`; `sram_mv[s]` (1×) at `+0x211c + s*0x40`.
    - Aux ladders: `+0x1808` `freq_b[s]`, `+0x1848` `1.02f` (`0x3f82_8f5c`) × `states`, `+0x18c8` `relative_a[s]`, `+0x1908` `relative_b[s]`, `+0x19c8` `index_a[s]`, `+0x1a08` `index_b[s]`.
  - Tail constants: `+0x258e` (`u16`) = `22`; `+0x2590 + g*16 + w*4` for `g ∈ {0, 1}`, **`w ∈ {1, 2, 3}` (3 words per 16 B group — NOT `w = 4`)** = `1`; `+0x25b4 + w*4` (`w = 0..11`) = `0xffff_ffff`.
- **Power / Perf / Thermal Controllers (`bundle + 0x5380 .. +0xb758`) — ALL blocks mandatory for DVFS above `P1`:**
  - **DVFS clamp invariant:** Firmware evaluates the minimum output across all active power/perf/thermal controllers and clamps to `[P1, max_pstate]` — **even when PMP is stopped (`pmp_report + 0x10` bit `0 == 0`)**. Leaving any controller block zeroed (zero `max_scaled`, zero `maximum_power`, or zero fast-die thermal limit) pins `FNDR_GPC_PSTATE_CTL` to `P1` (`338 MHz`).
  - Let `max_scaled = 100 * max_pstate` (`1000` for 11 levels), `base_scaled = 100 * base_pstate` (`300`), `dt = period_ms / 1000.0` (`0.008f` for `8 ms`), `fast_dt = period_clocks / 24000.0 / 1000.0`, `micros = period_ms * 1000`, `duty = 40`, `max_pwr = max_power_mw`, `max_pwr_f = max_pwr as f32`. Define IIR filter helper `F(n)`: `alpha = (n - 1) / n` (`f32`), `inv = 1 / n` (`f32`), `n4 = n * 4`, `dur_ms = n * period_ms`, `clks = dur_ms * 24000` (`u64`).
  - **Core scalars:** `+0x5384/+0x5388 = period_clocks`, `+0x5390/+0x53e0 = 4`, `+0x5394/+0x53e4 = 1.0f`, `+0x53ac/+0x53b0/+0x53ec/+0x53f0 = 1`, `+0x53d0/+0x5410 = 100`, `+0x53bc/+0x53fc = [0, base_scaled, 1, max_scaled]`, `+0x5440 + s*4 = 1.02f`, `+0x5d38 = 625`, `+0x6f6f` = 512 × `0x7fff` (`i16::MAX`).
  - **Instantaneous Power (`+0x5d44..+0x5db8`, `+0x7570..+0x75a8`, `+0x7bf0`, `+0x7c48..+0x7c50`, `+0x7fb0..+0x7fc4`):** with `F(313)` (`pwr_tc = 313`): `+0x5d44 = alpha`, `+0x5d4c = inv`, `+0x5d54 = 0.0202129f` (`Ki`), `+0x5d5c = 0.0f`, `+0x5d60 = max_pwr_f`, `+0x5d64 = 5.2831855f` (`Kp`), `+0x5d6c = -(max_scaled as f32) / max_pwr_f`; `u32`: `+0x5d70 = duty`, `+0x5d74/+0x5d78/+0x5db8 = max_scaled`, `+0x5d84/+0x7c48/+0x7c4c/+0x7c50 = max_pwr`. Bounds: `+0x7570 = 65536.0f`, `+0x7574 = duty as f32`, `+0x7578 = max_scaled as f32`, `+0x757c = max_freq_mhz:u32`, `+0x7590 = duty`, `+0x7598 = 100.0f`, `+0x759c = max_scaled`, `+0x75a4/+0x75a8 = F(5).(alpha, inv)`, `+0x7bf0 = max_scaled`, `+0x7fb0 = 65536.0f`, `+0x7fb4 = 0.0f`, `+0x7fc0 = duty`, `+0x7fc4 = max_scaled`.
  - **PPM (`+0x5df0..+0x5e58`):** with `p = F(16 / period_ms)` (`ppm_tc_ms = 16`): `+0x5df0 = p.n4`, `+0x5dfc = p.alpha`, `+0x5e04 = p.inv`, `+0x5e0c = 150.0f * dt`, `+0x5e14 = 0.0f`, `+0x5e18 = 65536.0f`, `+0x5e1c = 0.25f`, `+0x5e28 = duty`, `+0x5e2c = max_scaled`, `+0x5e3c = max_pwr`, `+0x5e48 = p.dur_ms`, `+0x5e50:u64 = p.clks`.
  - **Perf DVFS (`+0x5ea8..+0x5f44`):** defaults `tgt_util = 85`, `dz = 0`, `target = 85`, `boost = 95`, `c1 = F(5)`, `c2 = F(200)`: `u32`: `+0x5ea8 = target`, `+0x5eb0 = boost`, `+0x5eb4 = 50`, `+0x5eb8 = 6`, `+0x5ec0 = 6`, `+0x5ec4 = 1`, `+0x5ec8 = 0`, `+0x5ef8 = base_scaled`, `+0x5efc = max_scaled`, `+0x5f00 = base_scaled`, `+0x5f0c = target`, `+0x5f14 = dz`, `+0x5f40 = base_scaled`; `f32`: `+0x5ecc = c1.alpha`, `+0x5ed0 = c2.alpha`, `+0x5ed4 = c1.inv`, `+0x5ed8 = c2.inv`, `+0x5edc/+0x5ee0 = 0.7975f`, `+0x5ee4 = 0.0f`, `+0x5ee8 = 95.0f`, `+0x5eec/+0x5ef0 = 5.4f`, `+0x5ef4 = (max_scaled - base_scaled) as f32 / 95.0f`.
  - **Fast-Die Thermal (`+0x75e8..+0x767c`):** temperatures in **centidegrees (`0.01 °C`)** (`limit = 11000` [110 °C, valid `5000..=11000`], `release = 8000` [80 °C, valid `3000..limit`]): `+0x75e8:u64 = 0x6958` (fast-die sensor mask), `+0x75f0 = release`, `+0x75f8 = 4`, `+0x7604 = 0.0f`, `+0x760c = 1.0f`, `+0x7614 = 200.0f * fast_dt`, `+0x761c = 0.0f`, `+0x7620 = 65536.0f`, `+0x7624 = 120.0f`, `+0x762c = 0.0f`, `+0x7630 = duty`, `+0x7634/+0x7638/+0x7678 = max_scaled`, `+0x763c = 0`, `+0x7644 = limit`.
  - **Turbo Thermal (`+0x7898..+0x7b5e`, 2-byte aligned fields):** `mode` from ADT `gpu-turbo-controller-input` (`0`: `kp=300.0f, ki=1.3f, target=9600, delta=300, thresh=0`; `1`: `kp=250.0f, ki=1.15f, target=0, delta=0, thresh=700`; absent/`2`: `kp=250.0f, ki=1.15f, target=10150, delta=0, thresh=700`; `target` in `0.01 °C`): `u8`: `+0x7898 = prop_present`, `+0x7899 = (mode == 1)`; with `t = F(200)`: `f32`: `+0x7aaa = t.alpha`, `+0x7ab2 = t.inv`, `+0x7aba = ki`, `+0x7ac2 = 0.0f`, `+0x7ac6 = 65536.0f`, `+0x7aca = kp`, `+0x7ad2 = -100.0f / 65536.0f`, `+0x7ae6 = 3000.0f`, `+0x7b56 = 64.0f`, `+0x7b5a = 65536.0f`; `u32`: `+0x7ad6 = 900`, `+0x7ada/+0x7ade/+0x7b1e = 1000`, `+0x7aea = target`, `+0x7af2 = delta`, `+0x7b3a = 200`, `+0x7b52 = thresh`.
  - **Average Power (`+0x7c5c..+0x7dc0`):** `at = F(1)`, `ai = F(248 / period_ms)` (`n = 31`, `n4 = 124` for `8 ms`): `+0x7c5c/+0x7c60 = at.(alpha, inv)`, `+0x7c64 = at.n4`, `+0x7c68 = at.dur_ms`, `+0x7c6c:u64 = at.clks`; `+0x7d3c = ai.n4`, `+0x7d48/+0x7d50 = ai.(alpha, inv)`, `+0x7d58 = 16.875f * dt`, `+0x7d60 = 0.0f`, `+0x7d64 = 65536.0f`, `+0x7d68 = 2.42f`, `+0x7d70 = 0.0f`, `+0x7d74 = duty`, `+0x7d78/+0x7d7c/+0x7dbc = max_scaled`, `+0x7d84 = max_pwr_f`, `+0x7d88 = max_pwr`, `+0x7d94 = ai.dur_ms`, `+0x7d9c:u64 = ai.clks`.
  - **SE (`+0x7ecc..+0x7f84`):** `s1 = F(9)`, `s2 = F(3)`: `+0x7ecc = 50`, `+0x7ed0 = 1`, `+0x7ed8 = s1.alpha`, `+0x7edc = s2.alpha`, `+0x7ee0 = s1.inv`, `+0x7ee4 = s2.inv`, `+0x7ee8 = -50.0f * dt`, `+0x7eec = -100.0f * dt`, `+0x7ef0 = 0.0f`, `+0x7ef4/+0x7f40 = 65536.0f`, `+0x7ef8/+0x7efc = -5.0f`, `+0x7f04 = 100`, `+0x7f08 = max_scaled`, `+0x7f0c = base_scaled`, `+0x7f14 = micros as f32`, `+0x7f18 = 1400`, `+0x7f24 = s1.dur_ms`, `+0x7f28 = s2.dur_ms`, `+0x7f2c:u64 = s1.clks`, `+0x7f34:u64 = s2.clks`, `+0x7f68 = micros`, `+0x7f6c = (33 + period_ms / 2) / period_ms`, `+0x7f70 = 2500`, `+0x7f74 = 600`, `+0x7f78 = 2`, `+0x7f7c = 4`, `+0x7f80 = 50`.
  - **`0x81xx` (`+0x81ac..+0x8230`):** `c32 = F(32)`: `+0x81ac = 4`, `+0x81b8/+0x81c0 = c32.(alpha, inv)`, `+0x81c8 = 5.0f`, `+0x81d0 = 0.0f`, `+0x81d4 = 65536.0f`, `+0x81d8 = 15.0f`, `+0x81e4 = max_scaled - 100`, `+0x81e8/+0x81ec/+0x81f8/+0x822c = max_scaled`.
  - **Metrology & SMC keys:** `+0x8ed0 = extra_1 + 0x80`, `+0x8ed8:u64 = 0x6b79` (all 10 GPU MTR sensors), `+0xb698 = 0xffff_fc20_c050_0000` (16 KiB `FW_PRIV_RW`), SMC FourCCs BE at `+0xb6a0` `"g0TR"`, `+0xb708` `"g0t0"`, `+0xb70c` `"g0t1"`, `+0xb710` `"g0EB"`, `+0xb714` `"g0EL"`, `+0xb754` entropy `u32`.
- **`Extra0` Policy Object (`0x680` B at `0xffff_fc20_0003_eb00`):** Exact compact mirror of the `Bundle` controllers above (used when PMP manages GPU power; every field MUST match the corresponding `Bundle` word):
  - AvgPower: `+0x010 = bundle[+0x7d3c] / 4` (`248 / period_ms = 31` for `8 ms`, NOT `313`), `+0x014 = bundle[+0x7d58]` (`16.875f * dt`), `+0x018 = bundle[+0x7d68]` (`2.42f`), `+0x01c = bundle[+0x7d74]` (`40`), `+0x020 = 1`.
  - FastDie: `+0x0c8 = bundle[+0x7644]` (`11000` c°C), `+0x0cc = bundle[+0x75f0]` (`8000` c°C), `+0x0d8 = bundle[+0x7624]` (`120.0f`), `+0x0dc = bundle[+0x7614]` (`200.0f * fast_dt`).
  - Turbo: `+0x0f0 = bundle[+0x7aea]` (`target` in `0.01 °C`: `10150` mode 2 / `9600` mode 0 / `0` mode 1 — never raw `95`!), `+0x0f4 = bundle[+0x7b3a]` (`200`), `+0x108 = bundle[+0x7aca]` (`kp`), `+0x10c = bundle[+0x7aba]` (`ki`), `+0x110 = bundle[+0x5d38]` (`625`).
  - PPM: `+0x128 = 1`, `+0x12c = bundle[+0x5e3c]` (`max_pwr`), `+0x130 = bundle[+0x5e1c]` (`0.25f`), `+0x134 = 1.2f` (`0x3f99_999a`).
  - `0x81xx`: `+0x604 = bundle[+0x81d8]` (`15.0f`), `+0x608 = bundle[+0x81c8]` (`5.0f`), `+0x60c = 32`, `+0x610 = bundle[+0x81e8]` (`max_scaled`), `+0x620 = bundle[+0x81e4]` (`max_scaled - 100`).
- **`RegionC` (`16 KiB` at `0xffff_fc20_000f_8000`, `FW_SHARED_RO`):**
  - `+0x00` `ktrace_mask` (`0`, or `0xffff_ffff` for debug), `+0x24 = 4096`, `+0x30 = 1` (idle enable — if `0`, GFX stays pinned at PMGR state 15), `+0x54..+0x59` (`[u16; 3] = [0xffff, 40, 0xffff]`), `+0x78 = 1`, `+0x84 = max_power_mw`, `+0x88/+0x8c/+0x98 = 1000`, `+0x7ec/+0x7f0 = 1`, `+0x998 = 32`, `+0x99c = 8`, `+0x9a0 = 256`, `+0x9a4 = 1`, `+0x9bc = 40` (clock-gated off delay ms), `+0x9c8/+0x9cc = 64`, `+0x9d0 = 2`, `+0xe28 = 3` (fault control: `3` soft faults, `0` hard faults), `+0xe2c = 1`.
- **`MainConfig` (`0x500` B at `bundle + 0x1da40` = `0xffff_fc20_c04f_5a40`):**
  - `+0x00 = bundle` (`hwdata`), `+0x08 = bundle + 0xb980`, `+0x10 = bundle + 0xb980`, `+0x18 = 0xffff_fc20_0002_0068` (SGX cursor header).
  - `+0x20 + i*0x20` (`i = 0..16`): 17 × 32 B `Channel` entries `[state0: u64, state1: u64, state2: u64, ring: u64]` (see §3.5).
  - `+0x24c + k*8` (`k = 0..4`): `[0, bundle + 0x2680, bundle + 0x32c0, bundle + 0x4540, bundle + 0xb900]`.
  - `+0x2c8 + k*8` (`k = 0..5`): `[0xffff_fc20_c051_8000, 0x70_0027_8000, 0xffff_fc20_0012_8000, 0x70_0028_0000, 0xffff_fc20_0013_0000, 0]` (`0x70_0027_8000` aliases PA of `0xffff_fc20_0012_8000` [PB descriptor table, 16 B/slot] in slot-0 low root; `0x70_0028_0000` aliases PA of `0xffff_fc20_0013_0000`).
  - `+0x2f8 = 4`, `+0x3d8 = 0xff`, **`+0x469` (unaligned `u64`) = `bundle + 0x5380`**.
  - `+0x4c0 = 0x16` (`0x1da40 + 0x4c0 = 0x1df00`, pre-populating DeviceControl ring slot `0` with opcode `0x16`).

### 3.4 Mandatory Static Heaps & Opening Bootstrap Sequence `[COMMUNITY-RE]`

Before sending `ep = 0x20` `0x0081_0c20_0010_0000`:
1. Allocate 18 zeroed `FW_PRIV_RW` heaps (`0xffff_fc20_c002_0000 +0x8c000`, `c00b_0000 +0xc0000`, `c017_8000 +0x94000`, `c021_0000 +0x84000`, `c029_8000 +0xac000`, `c034_8000 +0x4000`, `c035_0000 +0x4000`, `c035_8000 +0x8000`, `c036_8000 +0x8000`, `c037_8000 +0xc000`, `c038_8000 +0x34000`, `c03c_0000 +0xc4000`, `c048_8000 +0x34000`, `c04c_0000 +0x10000`, `c051_0000 +0x4000`, `c053_0000 +0x4000`, `c05e_8000 +0x4000`, `c05e_c000 +0x4000`), 13 zeroed 16 KiB `FW_SHARED_RW` pages (`0xffff_fc20_0011_0000`, `0011_8000`, `0012_0000`, `0012_8000`, `0013_0000`, `0015_0000`, `0014_0000`, `001b_0000`, `001c_0000`, `001c_4000`, `001c_8000`, `001c_c000`, `c052_4000`), and `0xffff_fc20_001b_8000` (16 KiB `FW_SHARED_RO`).
2. Write `1u32` at `0xffff_fc20_001b_0000`, and 96 × `0x0000_0070_0000_1822u64` at stride `0x40` across `0xffff_fc20_001b_8000`.
3. Map SGX cursor pages into FW VA (`0x3_00d6_0000` -> `0xffff_fc20_0002_0000` `FW_SHARED_RO`, `0x3_00d6_4000` -> `0xffff_fc20_0002_8000` `FW_SHARED_RW`), zero all 12 work-channel MMIO cursors, and set DevCtrl cursors: `0xd640c0 = 0`, `0xd640c8 = 0`, **`0xd60060 = 1`** (slot `0` opcode `0x16` already present).
4. In slot-0 `AddressSpace` low root, allocate `GPU_SHARED_RO` regions `0x70_0000_0000 +0x8c000`, `0x70_0009_0000 +0xc0000`, `0x70_0015_8000 +0x94000`, `0x70_001f_0000 +0x84000`, and alias `0x70_0027_8000` / `0x70_0028_0000` (`GPU_SHARED_RW`) to PAs of `0xffff_fc20_0012_8000` / `0xffff_fc20_0013_0000`.
5. Pre-allocate bootstrap barrier queue pages (`0xffff_fc20_c000_0000 +0x8000` `FW_PRIV_RW`, `0001_0000 +0x8000` `FW_SHARED_RW`, `c001_0000 +0x8000` `FW_PRIV_RW`, `0000_0000 +0x4000` `FW_SHARED_RW`, `c050_8000 +0x4000` `FW_SHARED_RW`, `c052_0000 +0x4000` `FW_PRIV_RW`, `0013_8000 +0x4000` `FW_SHARED_RW`), write `BOOT_QUEUE` (`c000_4980`), `BOOT_POINTERS` (`0001_50c0`, cap `0x500`, write `2`), `BOOT_JOBS` (`0000_0030`), `BOOT_CONTEXT` (`c050_8080`), `BOOT_BARRIER` (`c052_0080`, satisfied barrier referencing `0xffff_fc20_0013_8000`), and write `BOOT_BARRIER` into `BOOT_RING` slots `0` and `1` (`c001_50c0` +0/+8).
6. Publish `TTBAT` slot `0`, `tlbi aside1os(0)`, send `ep = 0x20` `0x0081_0c20_0010_0000`, wait for `0xffff_fc20_0003_f194 == 1`.
7. **Opening Control Registration (`open_control`):**
   - Bind `TTBAT` slot `1` (ASID 1) to an opening `AddressSpace` mapping `0x70_0000_0000` (`0x400000` B directory of 20 × 512 4 KiB page VAs `0x70_0042_0000 + b*0x208000 + p*0x1000`), `0x70_0040_8000` (`0x10000` B operand table), and 20 × 2 MiB guarded buffers (stride `0x208000`).
   - Allocate `CONTROL_DATA` (`0xffff_fc20_c052_8000`, `FW_PRIV_RW`) with opening FList (`+0x00 = 1`, `+0x14 = 0x70_0000_0000`, `+0x1c = 0x400000 / 8`, `+0x28 = 1`, `+0x30 = 0x70_0040_8000`, `+0x4c = 0xffff_fc20_0014_8000`) and `CONTROL_AUX` (`0xffff_fc20_0014_8000`, `FW_SHARED_RW`), plus mapping-notification pages `0xffff_fc21_8100_0000` & `0xffff_fc21_8100_8000`.
   - Write DevCtrl ring slots `1` and `2` at `bundle + 0x1df40` (`0x80` B): slot `1` = opcode `0x16`; slot `2` = opcode `0x20` (`+0x00 = 0x20`, `+0x04 = 1`, `+0x08 = 0x3f`, `+0x14 = CONTROL_DATA`, `+0x1c = OPERAND_TABLE`, `+0x24 = OPERAND_TABLE`, `+0x2c = 160`, `+0x34 = 1`).
   - Confirm DevCtrl cursors `(0xd640c0, 0xd640c8, 0xd60060) == (1, 1, 1)`; write `3` to `0xd60060`. Write `0xffff_fc21_8100_0000` / `0x8100_8000` to `0xffff_fc20_0003_4f88` / `4f90` and `1u32` to `0xffff_fc20_0003_4fd4`. `tlbi aside1os(1); dsb sy; sleep 100 ms`.
   - Kick DevCtrl: **`ep = 0x21`, `msg = 0x0084_0000_0000_0011`**. Poll until `(0xd640c0, 0xd640c8, 0xd60060) == (3, 3, 3)` AND `0xffff_fc20_0003_f19c == 1`.
8. **Opening Barrier (`submit_barrier`):**
   - Zero `0xffff_fc20_0003_f190` and `0xffff_fc20_0003_f198`.
   - Write channel `1` (priority 0, stage 1 = 3D) ring slot `0` (`bundle + 0x16240`) with Work TX message `(tag=1, queue=BOOT_QUEUE, stage=1, head=2, event=1, first=1)`, write `1` to `sgx + 0xd60020`, `dsb sy`.
   - Poll until `CONTROL_DATA + 0x48 == 160` and `CONTROL_AUX` u32 is `0` or `1`.
   - Kick channel 1: **`ep = 0x21`, `msg = 0x0083_0000_0000_0001`**. Poll until `0xd64040 == 1`, `0xd64048 == 1`, and `BOOT_POINTERS + 0x30 == 2`. Firmware is now ready for Compute and 3D work.

### 3.5 Firmware Ring Channels, Doorbells, Inner Queues & Retirement `[COMMUNITY-RE]`

#### `MainConfig` Channel Table (`bundle + 0x1da40`, entries `+0x20 + i*0x20`, `i = 0..16`)

| Ch | Role | `state0` (read) | `state1` (done) | `state2` (tail / aux) | Ring FW VA | Entry Size × Cap |
|---|---|---|---|---|---|---|
| `0..11` | Work TX (`prio*3 + stage`, `0=TA, 1=3D, 2=CL`) | `0xffff_fc20_0002_8000 + rd_off` | `state0 + 8` | `0xffff_fc20_0002_0000 + tl_off` | `bundle + ring_off` | `0x18` B × 256 (`0x1800` B) |
| `12` | DeviceControl TX | `0x280c0` (`+0xd640c0`) | `0x280c8` (`+0xd640c8`) | `0x20060` (`+0xd60060`) | `bundle + 0x1df00` | `0x40` B × 256 (`0x4000` B) |
| `13` | Event RX + FWLog RX | `0xffff_fc20_0003_f1c0` (Event state) | `0xffff_fc20_0003_f440` (Event ring) | `0xffff_fc20_0003_f200` (FWLog states) | `0xffff_fc20_0004_3c40` (FWLog ring) | Event: **`0x48` B** × 256 |
| `14` | KTrace RX + Stats RX | `0xffff_fc20_0003_f3c0` (KTrace state) | `0xffff_fc20_000e_5c40` (KTrace ring) | `0xffff_fc20_0003_f400` (Stats state) | `0xffff_fc20_000e_ec40` (Stats ring) | KTrace: `0x48` B × 512; Stats: × 256 |
| `15` | Aux | `0xffff_fc20_0006_c440` | `0` | `0` | `0` | — |
| `16` | Unused | `0` | `0` | `0` | `0` | — |

Work TX per-channel offsets (`i = 0..11`, priority `3` = Low, `2` = Normal; user queues use prio `2` or `3`):
- `ring_off` (from `bundle`): `[0x10240, 0x16240, 0x1c240, 0xea40, 0x14a40, 0x1aa40, 0xd240, 0x13240, 0x19240, 0xba40, 0x11a40, 0x17a40]`
- `(rd_off, tl_off)` (from `0xd64000` / `0xd60000`): `(0x00,0x00), (0x40,0x20), (0x80,0x40), (0x10,0x08), (0x50,0x28), (0x90,0x48), (0x20,0x10), (0x60,0x30), (0xa0,0x50), (0x30,0x18), (0x70,0x38), (0xb0,0x58)`

#### Wire Messages, RX Draining & Doorbells
- **Work TX message (`0x18` B):** `+0x00 tag: u64`, `+0x08 queue_va: u64`, `+0x10 stage: u32` (`0=TA, 1=3D, 2=CL`), `+0x14 u32 = (head as u16) | ((event_id as u8) << 16) | ((first_use as u8) << 24)`.
- **DeviceControl TX (`0x40` B, opcode `u32` @ `+0x00`):**
  - `0x16`: opening noop/handshake.
  - `0x20`: opening FList (`+0x04=1, +0x08=0x3f, +0x14=0xffff_fc20_c052_8000, +0x1c=0x70_0040_8000, +0x24=0x70_0040_8000, +0x2c=160, +0x34=1`).
  - `0x14`: destroy queue context (`+0x08..+0x0b = [ctx[0x26], ctx[0x00], ctx[0x01], ctx[0x04]]`, `+0x0c = context_va: u64`).
  - `0x08`: TVB growth reply to Event `6` (`+0x04=grown(0|1), +0x08=bm_slot, +0x0c=ctx_id, +0x10=pool_counter, +0x14=subpipe, +0x18=halt_count:u64`).
  - `0x09`: memory-limit / partial-render ack to Event `7` (`+0x04=1, +0x08=fragment_queue_va:u64, +0x10=fragment_stamp:u32`).
- **Event RX (`0xffff_fc20_0003_f1c0`: `+0x00 host_read: u32`, `+0x20 fw_write: u32`; ring `0xffff_fc20_0003_f440`, 256 × `0x48` B):** `kind = u32 @ +0x00`: `0` = GPU Fault (fatal; inspect `0xd8c0`/`0xd8c8`, no resume handshake on G16), `1` = Completion hint, `4` = GPU Timeout (fatal), `6` = TVB growth request (`+0x04 ctx_id, +0x08 bm_slot, +0x0c pool_counter, +0x10 subpipe, +0x14 halt_count:u64`), `7` = TVB memory limit / partial render (`+0x04=0, +0x08=1, +0x0c frag_event, +0x10 frag_stamp`), `13` = Opening FList ack.
- **Mandatory Auxiliary RX Draining:** Copy `write` (`+0x20`) to `read` (`+0x00`) periodically across KTrace (`0xffff_fc20_0003_f3c0`), Stats (`0xffff_fc20_0003_f400`), and 6 FWLog streams (`0xffff_fc20_0003_f200 + k*0x30`, `k = 0..5`) or firmware stalls when full.
- **Publish Order & Doorbells (`ep = 0x21`):**
  1. Write inner ring entries -> write inner `pointers + 0x40` (`head`) -> write outer `Work` channel entry (**fragment stage `1` before tiling stage `0`, then compute stage `2`**) -> `dsb sy` -> write SGX MMIO `tail` (`0xd60000 + tl_off`) in same `[1, 0, 2]` order -> `dsb sy` -> send RTKit `ep = 0x21`.
  2. Work kick: `0x0083_0000_0000_0000 | ((priority as u64) << 2) | engine` (`engine = 0` kicks **TA + 3D together**, `engine = 2` kicks **Compute**; bootstrap prio-0 barrier uses `0x0083_0000_0000_0001`).
  3. DeviceControl kick: `0x0084_0000_0000_0011`.

#### Inner Per-Queue Workqueues, Stamps & 5 Retirement Conditions
Each client queue owns 3 lanes (`stage = 0: TA, 1: 3D, 2: CL`), `0xc000` B per lane (`0x24000` B total):
- `lane.queue` (`base + stage*0xc000`, 16 KiB `FW_PRIV_RW`): `0xb0`-byte `Queue` header (`+0x00 pointers_va`, `+0x08 ring_va`, `+0x10 jobs_va` [`base + 0x4100`], `+0x18 private_va` [`queue + 0xb0`], `+0x2c = 0xffff_ffff`, `+0x30 prio`, `+0x34 prio`, `+0x38 prio_mask`, `+0x40 first`, `+0x48 last`, `+0x4c = 0xffff_ffff`, `+0x50 uuid: u32`, `+0xa4 context_va` [`base + 0x4140`]). Priority profiles `(mask, first, last)`: `p0 = (0xffff_ffff_ffff_0000, 1, 1)`, `p1 = (0xffff_ffff_0000_0000, 0, 0)`, `p2 = (0xffff_0000_0000_0000, 0, 2)`, `p3 = (0, 0, 3)`. Non-preemptible Compute (`stage == 2`): override `+0x30 = 0`, `+0x48 = 1`.
- `lane.pointers` (`queue + 0x4000`, 16 KiB `FW_SHARED_RW`): `+0x00 gpu_done: u32`, `+0x30 gpu_read: u32`, `+0x40 cpu_head: u32`, `+0x50 capacity: u32 = 0x500` (1280), `+0x1040 firmware_stamp: u32` (init `first_stamp - 0x100`), `+0x2080` optional profiling timestamp. Lane 0 (`base + 0x4100`) also hosts `jobs` (`0x18` B: `+0x08 = base + 0x4100`) and `context` (`base + 0x4140`, `0x40` B: `[0]=0xff, [1]=0xff, [5]=1, [0x26]=2, [0x33]=0xff`).
- `lane.ring` (`queue + 0x8000`, 16 KiB `FW_SHARED_RW`): `0x500` × `u64` FW VAs of Work / Prelude / Dependency structs.
- **Event IDs & Stamps:** Dynamic queues lease `32 + idx*3 + stage` (`idx = 0..31`; `0..31` reserved for bootstrap). Stamp step = `0x100` (`first = 0xc00` for TA, `0x100` for 3D and CL); signed diff `(current.wrapping_sub(target) as i32) >= 0`.
- **Dependency / Barrier Item (`0x40` B):** `+0x00 = 4:u32`, `+0x04 = producer_fw_stamp_va:u64`, `+0x0c = producer_fw_stamp_va:u64`, `+0x14 = wait_val:u32`, `+0x20 = producer_event:u32`, `+0x24 = consumer_stamp:u32`, `+0x28 = consumer_uuid:u32`, `+0x30 = kind:u32` (`0` = TA->3D prelude, `1` = general dynamic dependency).
- **ALL 5 Retirement Conditions required before reusing Work storage or releasing ASID/TVB scene:**
  1. `firmware_stamp >= target` (TA & 3D, or CL).
  2. `driver_stamp >= target` (uncached `FW_SHARED_RW` page; firmware writes after cleaning JobMeta lines and before sending `0x0042_0000_0000_0000`).
  3. Notifier completed: per-Work `*(u32*)(notifier + 0x94) == 0`; shared submission `*(u32*)(notifier + 0x0c) >= running_work_total`.
  4. Inner workqueue cursors `pointers + 0x00` and `pointers + 0x30` reached submitted `head` (mod `0x500`).
  5. Outer channel MMIO `read` (`0xd64000 + rd_off`) and `done` (`+8`) reached `(epoch + 1) & 255` (and for renders, DevCtrl `0xd640c0 == 0xd640c8 == 0xd60060`).
- **In-flight ceiling:** Cap in-flight Works at `<= 64` per lane (`>= 128` stalls shared notifier); avoid cross-queue firmware dependency bursts on Compute (wait host-side on other-queue stamps).

---

## 4. Command Payloads: G1a (Compute), G1b (3D Clear) & G2 (Textured Quad)

### 4.1 G1a Compute Submission Wire Layouts (`G16G`) `[COMMUNITY-RE]`

- **Per-VM Compute FList Pool (VM Compute low root):**
  - Directory: VA `0x70_02cc_0000`, size `0x18000` B (`12,288` × `u64`), `GPU_SHARED_RW`, filled with `buffers * 512` 4 KiB page VAs (`buffers` in `1..=16`, default `16`): `va(p) = 0x70_0310_8000 + (p/512)*0x208000 + (p%512)*0x1000`.
  - Buffers: `buffers` × `0x200000` B (2 MiB) at `0x70_0310_8000 + b*0x208000` (`0x8000` unmapped guard gap), `GPU_SHARED_RW`.
  - Compute Support object (`0x100` B in 16 KiB `FW_PRIV_RW` page at `0xffff_fc20_c300_0000 + slot*0x4000`, `id = 3 + slot`; **strictly unique hardware FList slot ID `>= 3`**, never share `0`/`1`):
    `+0x00 id:u64`, `+0x08 id:u32`, `+0x14 0x70_02cc_0000`, `+0x1c 0x3000`, `+0x24 (pages % 0x3000)`, `+0x2c pages`, `+0x4c shared_state_va` (`0xffff_fc20_0280_0000 + slot*0x4000`, `FW_SHARED_RW`). **Before each Compute Work:** increment `u32` at `shared_state_va + 0x00` by `+1`.
- **Per-Compute Scratch & Preemption/Save Invariants (VM Compute low carveout):**
  - Allocate a `0x24000`-byte `GPU_SHARED_RW` lease in the VM's high kernel carveout (`>= CONTEXT_BASE = 0x10_0000_0000`, never in low `< 0x10_0000` user space; reference defaults use the VM kernel arena or `0x70_030e_0000` / `0x10_00c6_0000`):
    - `scratch = base` (`0x20000` B, sub-ranges `+0x0000`, `+0xf400`, `+0x1e800`, `+0x1f000` in `StartCompute +0x188..+0x1a0`)
    - `marker = base + 0x20000` (`0x4000` B in `StartCompute +0x178`): **MUST be zeroed before EVERY Compute Work reuse** (do not carry non-zero `marker` words across dispatches).
  - **`save_area` (`alias + 0x2000`, `0x2000` B):** Must be aliased `GPU_SHARED_RW` in BOTH slot `0` and the client Compute ASID and zeroed before every Compute Work. Hardware CDM context-save writes grid progress (`groups.y` at `+0x68`, `groups.x` at `+0x6c`, next `group.x` at `+0x70`) and state words into `save_area` and `scratch`; firmware restarts via `FinalizeCompute + 0x2bc = -0x258`. There is **no** separate `CDM_RESUME` stream, compute helper program (`helper = 0`), or extra `ComputeWork`/`InitData` preemption descriptor on `G16G`.
  - **`nonpreempt_compute` (`queue +0x30 = 0, +0x48 = 1`):** Disables priority-based preemption by lower-priority workqueues; firmware can still issue a hardware CDM save on thermal/power/watchdog events if `Bundle` controllers are zeroed or misconfigured (§3.3).
- **Per-Compute Work Slot (`0x8000` B from `WORK_BASE = 0xffff_fc22_0000_0000`):**
  - Page 0 (`work`, 16 KiB `FW_PRIV_RW`), also aliased into **both** slot-0 low root and client Compute low root at `alias = 0x71_0000_0000 + (work - WORK_BASE)` (`GPU_SHARED_RW`):
    - `+0x0000..+0x08bf`: `ComputeWork` (`0x8c0` B)
    - `+0x1000..+0x12ff`: `ComputeMicroSequence` (`0x300` B)
    - `+0x1400..+0x14ff`: `Notifier` (`+0x00 threshold_va:u64`, `+0x08 event_gen:u32`, `+0x0c count:u32 = 0`, `+0x10 flags:u32 = 0x50`, `+0x24 ctx_id:u32`; on reuse overwrite ONLY `+0x00..+0x14` and `+0x24..+0x28` to preserve FW list links)
    - `+0x1800`: `threshold: u32 = 1` | `+0x1900`: optional `0x40`-byte dependency structs
    - `+0x1a00`: **Mandatory 12-byte CDM Entry Trampoline** (`alias + 0x1a00` programmed into reg `0x1a420`):
      `+0x00 = 0x600fffff` (full CDM cache drain/invalidate barrier), `+0x04 = 0x2000_0000 | ((cdm_va >> 32) as u32)`, `+0x08 = cdm_va as u32` (CDM Stream Link).
    - `+0x2000..+0x3fff`: zeroed `save_area` (GPU VA `alias + 0x2000`).
  - Page 1 (`work + 0x4000`, 16 KiB `FW_SHARED_RW`): `+0x0000 driver_stamp: u32` (init `stamp - 0x100`), `+0x0040 user_timestamps: [u64; 2]`.
- **`ComputeWork` (`0x8c0` B) Exact Field Offsets:**
  - `+0x00 = 3:u32`, `+0x04 = counter:u64`, `+0x0c = ctx_id:u32`, `+0x10 = notifier_va:u64`.
  - `+0x20..+0x13f`: **24 × 12-byte `(reg_id: u32, val: u64)` pairs** (`id_val = (ctx_id << 32) | 1`):
    `0x1a510 = save_area`, `0x1a420 = alias + 0x1a00`, `0x1a4d0 = save_area + 0x1480`, `0x1a4d8 = save_area + 0x1488`, `0x1a4e0 = save_area + 0x1490`, `0x1a4e8 = save_area + 0x1498`, `0x1a440 = 0x1_5402_4201`, `0x1a458 = 0x10c0_8ae0`, `0x101d9 = 0x1c`, 8 zeros (`0x1a089, 0x1a091, 0x1a059, 0x1a061, 0x1a0b9, 0x1a0c1, 0x101d1, 0x0d479`), `0x1a0e9 = 8`, `0x107a1 = 0x00ff_0000`, `0x0a599 = 0x200_0040_0020`, `0x0d411 = 0x2_0000_0001`, and 3 context IDs (`0x1a540, 0x014a9, 0x0a351 = id_val`).
  - Trailer: `+0x720 alias + 0x20`, `+0x728 24 | (288 << 16)`, `+0x760 microseq_va`, `+0x768 0x300`, `+0x798 save_area`, `+0x7a0 cdm_end - 4`, `+0x7c8 0x5402_4201`, `+0x7cc 1`, `+0x7e0 ctx_id`, `+0x7e8 sampler_heap (or 0xffff_ffff if 0)`, `+0x7f0 sampler_cnt`, `+0x7f4 (cnt==0 ? 0 : cnt+1)`, `+0x800 driver_stamp_va`, `+0x808 fw_stamp_va`, `+0x810 stamp_val`, `+0x814 event_id`, `+0x81c 1`, `+0x820 counter:u32`, `+0x828 ordinal:u32`, `+0x834 ts_start_va (work+0x1700)`, `+0x83c ts_end_va (work+0x1708)`, **`+0x86a` (unaligned `u64`) `support_va`**, `+0x872 1:u8`, `+0x874 0x21b00:u32`, `+0x87c 0x11700:u32`, `+0x88b 1:u8`.
- **`ComputeMicroSequence` (`0x300` B):**
  - `StartCompute` (`+0x00 = 0x0b:u32`): `+0x14 work+0x20`, `+0x1c stats_va (0xffff_fc20_c500_8000)`, `+0x24 queue_va`, `+0x2c ctx_id:u32`, `+0x30 = 1:u32`, `+0x34 event_gen:u32`, `+0x44 work+0x76c`, `+0x50 counter:u32`, `+0x160 support_va`, `+0x178 marker_va`, `+0x188 scratch`, `+0x190 scratch+0xf400`, `+0x198 scratch+0x1e800`, `+0x1a0 scratch+0x1f000`, `+0x1a8 work+0x8ac`, `+0x1b0 counter:u32`, `+0x1b8 event_id:u32`.
  - `Timestamp Start` (`+0x1bc = 0x8000_0003`, update `0x834`) & `Timestamp End` (`+0x20c = 3`, update `0x83c`; `+0x208 = 1:u32`): `+0x04 work+0x82c`, `+0x0c work+0x834`, `+0x14 work+update`, `+0x1c queue_va`, `+0x24 work+0x4040`, `+0x2c work+0x89c`, `+0x34 work+0x7dc`, `+0x44 counter:u32`.
  - `FinalizeCompute` (`+0x258 = 0x0c:u32`): `+0x25c stats_va`, `+0x264 queue_va`, `+0x26c ctx_id:u32`, `+0x270 work+0x76c`, `+0x27c counter:u32`, `+0x284 fw_stamp_va`, `+0x28c stamp_val:u32`, `+0x2b4 microseq+0x160`, `+0x2bc = (-0x258i32) as u32`, `+0x2c1 work+0x8ac`, `+0x2c9 work+0x88c`, `+0x2d4 = 0x4000_0002` (Terminator).

### 4.2 G1b (3D Clear) & G2 (Textured Quad) 3D Render Wire Layouts (`G16G`) `[COMMUNITY-RE]`

`FastBlit` (`0x0a`) is NOT used on G16G. **G1b (3D Clear)** executes this exact `TA` + `3D` render pipeline with `process_empty_tiles = true` (`tile_config |= 0x10000`), a VDM stream containing only `Stream Terminate`, a background clear USC program (`bg`), and an end-of-tile store USC program (`eot` with `PBE`). **G2 (Textured Quad)** uses the identical pipeline with a full `VDM` stream (`PPP State Update` + `VDM State Update` + `Index List` + `Stream Terminate`), sampler heap, and VS/FS USC shaders.

- **Per-VM Render Private Window & `OperandPool` (VM Render low root, `CONTEXT_BASE = 0x10_0000_0000`, `start >= CONTEXT_BASE`, `end <= 0x11_0000_0000`, min 512 MiB):**
  - `PRIVATE_SIZE = 0x35d4000`; `buffers` in `8..=24` (default `24`; `< 8` hangs GPU).
  - `directory = start + 0x35d8000` (cap = `align_up(2 * buffers * 512, 2048)` × 8 B, prefilled with `buffers * 512` 4 KiB buffer page VAs).
  - `table = directory + 0x408000` (`0x10000` B; entry `i * 0x40 = (buffer_base + i*0x208000) | (1 << 61)`).
  - `buffer_base = table + 0x18000` (`buffers` × `0x200000` B at stride `0x208000`).
  - **Fixed accelerator aliases in VM Render low root (`GPU_SHARED_RW`):** `0x10_0008_0000` (`0x4000` B `pool_slots`), `0x10_0024_0000` (`0x4000` B = 80 × `0x30` B scenes), `0x10_0025_8000` (`0x1c000` B aliased to the **same physical pages** as FW `buffer_manager_page_list`), and `0x10_0008_8000 + i*0x28000` (`i = 0..10`, `0x20000` B + `0x8000` guard = 11 initial 128 KiB TVB blocks).
  - **Render Support object (`0x100` B at `0xffff_fc20_c300_0000 + slot*0x4000`, `id = 3 + slot`, shared state at `0xffff_fc20_0280_0000 + slot*0x4000`):** `+0x00 id:u64`, `+0x08 id:u32`, `+0x14 directory`, `+0x1c cap`, `+0x24 pages % cap`, `+0x2c pages`, `+0x30 table`, `+0x48 buffers * 8`, `+0x4c shared_state_va`. **Before each render:** increment `u32` at `shared_state_va + 0x00` by **`+2`** (1 TA + 1 3D).
- **Per-VM TVB Pool (`0x40000` B in FW VA, `bm_slot = 7 + support_idx`):**
  - Register PB descriptor at `0xffff_fc20_0012_8000 + bm_slot * 16` (`16` B): `[((0x10_0025_8000u64 >> 4) as u32 & 0xffff_fff8), 44u32, 0, 0]`.
  - Pages (`FW_PRIV_RW` except `+0x10000` `counter` which is `FW_SHARED_RW`):
    - `+0x00000 buffer_manager`: `+0x0c bm_slot`, `+0x20 page_list_va`, `+0x28=0x258000`, `+0x2c=0x10`, `+0x30=0x1c000`, `+0x34=0x2c (44)`, `+0x38=0x19b3 (6579 max)`, `+0x3c=11`, `+0x44 block_list_va`, `+0x4c block_ctrl_va`, `+0x54=0x2b`, `+0x58=0x20000`, `+0x64 counter_va`, `+0x7c=0x66cc`, `+0x80=0x2244`, `+0x84=0x248000`.
    - `+0x04000 buffer_thing`: 80 scenes × `0x80` B; scene `s`: `+0x00 = 0x10_0008_0000 + s*4`, `+0x08 = scene_list_va + s*4`, `+0x28 = 0x240000 + s*0x30`, `+0x40 = block_ctrl_va + 0x40`, `+0x48 = 1u64 << 32`.
    - `+0x08000 block_control`: `+0x00 = 11:u32`, `+0x04 = 11:u32`, `+0x60 = 1:u32`.
    - `+0x0c000 scene_list` (zeroed); `+0x10000 counter` (`FW_SHARED_RW`, init `1`, increment `+1` before each render).
    - `+0x14000 block_list` (`0x10000` B): entries `i = 0..10` at `i*8`: `u32 = 0x11 + i*5`.
    - `+0x24000 page_list` (`0x1c000` B, aliased at `0x10_0025_8000`): for `i=0..10, j=0..3`, `u32` at `(i*4+j)*4 = 0x11 + i*5 + j`.
  - **TVB Preludes (`0x40` B each):**
    - `tiling_prelude` (`InitBM`, lane `0`, **first render of a TVB pool only**): `+0x00=6, +0x04=ctx_id, +0x08=bm_slot, +0x10=11, +0x14=buffer_manager_va:u64, +0x1c=ta_stamp`.
    - `fragment_prelude` (`TA->3D` barrier, lane `1`, **every 3D Work**): `+0x00=4, +0x04=ta_fw_stamp_va:u64, +0x0c=ta_fw_stamp_va:u64, +0x14=ta_stamp, +0x20=ta_event, +0x24=frag_stamp, +0x28=frag_uuid`.
- **Per-Render Geometry & Scratch Math:**
  - `tx = ceil(w/32)`, `ty = ceil(h/32)`, `mx = (ceil(tx/4) + 3) & !3`, `my = (ceil(ty/4) + 3) & !3`, `ux = 32/utile_w`, `uy = 32/utile_h` (`(utile_w, utile_h)` in `(32,32)|(32,16)|(16,16)`).
  - `size1 = ceil(5 * mx * my * ux * uy / 4)`, `size2 = mx * my`, `size3 = 2 * mx * my * ux * uy`.
  - `x_blocks = (3*mx) | ((2*mx)<<9) | (mx<<18)`, `y_blocks = (3*my) | ((2*my)<<9) | (my<<18)`, `screen = ((ty-1)<<12) | (tx-1)`, `pixels = (w-1) | ((h-1)<<16)`, `macro_size = (my*uy) | ((mx*ux)<<16)`.
  - `utile_config = ((utile_w/16)<<12) | ((utile_h/16)<<14) | log2(samples)` (`samples` in `1|2|4`).
  - `tib_blocks = ceil(sample_size_B * utile_w * utile_h * samples / 2048)` (`<= 128`); `banks = (tib_blocks > 64) ? 4 : (tib_blocks > 32) ? 2 : 1`; `tib_encoding = (samples == 1) ? (tib_blocks & 0x3f) : (((samples * banks) << 16) | (tib_blocks & 0x3f))`.
  - `tile_config = 0x280 | (layers > 1 ? 1 : 0) | (process_empty_tiles ? 0x10000 : 0)`.
  - `tile_state = 0x3717f | ((tx-1)<<44) | ((ty-1)<<53) | (1<<37) | ((layers>1)<<32) | ((utile_config & 0xf000)<<28)`.
  - Scratch in VM Render arena (must stay within `CONTEXT_BASE .. CONTEXT_BASE + 4 GiB` so `ta_off(a) = a - CONTEXT_BASE` fits 32 bits): `tilemap` (`align16k(size1*64*layers)`), `tpc` (`align16k(size3*64*layers)`), 5 zeroed metadata pages (`meta = tpc + tpc_size`: `layermeta = meta`, `heapmeta = meta + (layers>1 ? 0x100 : 0)`, `deflake_3/2/1 = meta + 0x4000 / 0x4020 / 0x42a0`, `ta_status = meta + 0x8240` [`tiling_status_page = meta + 0x8000`], `frag_status = meta + 0xc2c0` [`frag_status_page = meta + 0xc000`], `aux_fb = meta + 0x10000`). **CRITICAL: write `0x0000_035b_6000_0000u64` at `aux_fb + 0x600`.**
- **Per-Render Work Slot (`0x1c000` B = `0x10000` `FW_PRIV_RW` + `0xc000` `FW_SHARED_RW`, GPU alias `0x72_0000_0000 + (va - WORK_BASE)` maps page 0 at `alias+0` and page 2 at `alias+0x4000`):**
  - `va + 0x0000`: `event_ctrl` (notifier) at `+0x200` (`+0x00 event_count_array_va, +0x08 frag_stamp:u32, +0x0c 0, +0x10 0x50, +0x24 ctx_id`); `TA Work` (`0x940` B) at `+0x2940` (`ta_reg_alias = alias + 0x2980`).
  - `va + 0x4000`: `tiling_prelude` at `+0x00`, optional deps at `+0x40/+0x80`, `TA MicroSequence` (`0x300` B) at `+0x2340`.
  - `va + 0x8000`: `3D Work` (`0xcc0` B) at `+0x1b40` (`frag_reg_alias = alias + 0x4000 + 0x1bc0`).
  - `va + 0xc000`: `fragment_prelude` at `+0x00`, optional deps at `+0x40/+0x80`, `3D MicroSequence` (`0x380` B) at `+0x1680`.
  - `va + 0x10000` / `+0x14000` (`FW_SHARED_RW`): `tiling_shared_tail` / `fragment_shared_tail`.
  - `va + 0x18000` (`FW_SHARED_RW`): `+0x00 tiling_driver_stamp`, `+0x40 fragment_driver_stamp`, `+0x80 event_count_array` (`u32 = 2`).
- **`TA Work` (`0x940` B) & `TA MicroSequence` (`0x300` B):**
  - Header: `+0x00=0:u32`, `+0x04 ta_counter:u64`, `+0x0c ctx_id:u32`, `+0x10 event_ctrl`, `+0x18 bm_slot:u64`, `+0x20 bm`, `+0x28 buffer_thing_scene`, `+0x30 empty_buf (0xffff_fc20_c060_2800)`.
  - `+0x40..+0x63f`: **71 ordered `(u32, u64)` TA registers** (preserve exact order): `0x01748=1`, `0x10141=512`, `0x1c039/0x1c9c8=ta_off(tilemap)`, `0x1c0a1=ta_off(tpc)`, `0x1c031/0x1c9c0=ta_off(heapmeta)|(1<<63)`, `0x1c051=0x3a0012006b0003`, `0x1c061=1`, `0x10149=utile_config`, `0x10139=msaa_ctrl`, `0x10111/0x1c9b0=ta_off(deflake_1)`, `0x10119/0x1c9b8=ta_off(deflake_2)`, `0x1c958=1`, `0x1c950=ta_off(deflake_3)|(1<<50)`, `0x1c930=0`, **`0x1c880=ta_off(vdm_encoder)`**, `0x1c079/0x1c9d8=ta_off(layermeta)`, `0x10151/0x1c199..0x1c1b9=0`, `0x1c8f8=0x8860`, `0x1c0b1/0x1c850=size1`, `0x10131=0x88`, `0x10121=ppp_ctrl`, `0x10129=pixels`, `0x101b9=screen`, `0x1c069=x_blocks`, `0x1c071=y_blocks`, `0x1c081=size2`, `0x1c0a9=size3`, `0x10171=256`, `0x10169=target_layers (layers>1 ? 0xe000|(layers-1) : 0x8000)`, `0x0a309=0`, `0x1c8e0/0x1c8e8=!0`, `0x1c898=0`, `0x101e1=28`, `0x1c9e8=target_layers&0x4fff`, 8 zeros (`0x1a099/a1/69/71/c9/d1/101c9/0d471`), `0x1a0f1=8`, `0x10799=0xff0000`, `0x1c830=bm_slot`, `0x1ca30/0x16c39=0x240000+scene*0x30`, `0x1c910=0x80001+scene*4`, `0x0a5a1=0xa9_0040_0020`, `0x0d419=0x2_0000_0001`, `0x1ca10/0x014a1/0x0a349=0x0800_9f52_0900_a6bb`, `0x10209/0x1c9f0/0x14320=0x120`, `0x14308=4`, `0x14318=ta_status|1`, `0x01740=1`.
  - Trailer (`tagged_page(a) = (1<<56) | (a>>8)`): `+0x740 ta_reg_alias`, **`+0x748 = 0x41u16 (65)`**, **`+0x74a = (65*12)u16`** (trailing 6 entries are FW-consumed), `+0x760 tpc`, `+0x768 (size3<<6)*layers`, `+0x770 ta_microseq`, `+0x778 0x300`, `+0x77c frag_event`, `+0x780 frag_stamp`, `+0x7a8 ta_off(deflake_1)`, `+0x840 0x0800_9f52`, `+0x848 0xffff_ffff`, `+0x84c sampler_array`, `+0x854 sampler_cnt`, `+0x858 sampler_max`, `+0x864 1:u8 (request_tvb_growth)`, `+0x878 ta_drv_stamp`, `+0x880 ta_fw_stamp`, `+0x888 ta_stamp`, `+0x88c ta_event`, `+0x894 0`, `+0x898 ta_uuid`, `+0x8a0 layers-1`, `+0x8d8/+0x8e0 user_ts_vtx`, `+0x8ff tagged_page(support)`, `+0x908 0xdaa0 | ((layers>1)<<62)`, `+0x910 tagged_page(ta_shared_tail)`.
  - `TA MicroSequence`: `+0x00=5` (`StartTA`: `+0x14 work+0x40, +0x1c bm, +0x24 buffer_thing, +0x2c ta_stats (0xffff_fc20_c04da684), +0x34 ta_queue, +0x3c work+0x85c, +0x44 ctx_id, +0x48 ta_counter:u32, +0x50 bm_slot:u64, +0x64 work+0x784, +0x6c work+0x8a8, +0x7c ta_uuid, +0x190 support, +0x1a8 ta_status_page, +0x1b8 1:u64, +0x1c0 ta_event`); `+0x1cc=0x8000_0003` & `+0x21c=3` (`+0x218=1`, TS start/end: `+0x04 work+0x8c0, +0x0c work+0x8c8, +0x14 work+0x8c8/0x8d0, +0x1c ta_queue, +0x24 (user_ts?work+0x8d8:0), +0x2c work+0x928, +0x34 work+0x83c, +0x44 ta_uuid`); `+0x268=6` (`FinalizeTA`: `+0x26c buffer_thing, +0x274 bm, +0x27c ta_stats, +0x284 ta_queue, +0x28c work+0x85c, +0x294 ctx_id, +0x29c work+0x784, +0x2a8 ta_uuid, +0x2b0 ta_fw_stamp, +0x2b8 ta_stamp, +0x2e0 microseq+0x190, +0x2e8 (-0x268i32) as u32, +0x2ed work+0x918, +0x2f5 0x0200_0000_0000_0001, +0x2fc 0x4000_0002`).
- **`3D Work` (`0xcc0` B) & `3D MicroSequence` (`0x380` B):**
  - **BG / EOT USC program encoding (`USC_EXEC_BASE = 1 << 40`):** `load_pipe = (bg.usc==0) ? 0 : (1<<40)+bg.usc`; `load_bind = (bg.usc==0) ? 0 : 0xffff_8000_0000_0000 | bg.rsrc_spec`; `store_pipe = (1<<40)+eot.usc` (**required non-zero**); `store_bind = eot.rsrc_spec`.
  - Header: `+0x00=1:u32`, `+0x04 frag_counter:u64`, `+0x0c ctx_id:u32`, `+0x14 frag_microseq`, `+0x1c 0x380`, `+0x20 event_ctrl`, `+0x28 bm`, `+0x30 buffer_thing_scene`, `+0x38 empty_buf`, `+0x40 tilemap`, `+0x48 msaa_ctrl`, `+0x50 samples:u32`, `+0x54 macro_size:u32`, `+0x68/0x6c merge_upper_x/y` (default `f32::from_bits(0x3fddb3d9) / w_or_h`), `+0x78 tx*ty:u64`.
  - `+0x80..+0x67f`: **87 ordered `(u32, u64)` 3D registers** (preserve exact order & trailing duplicate `0x01731`): `0x01739=1`, `0x10009=utile_config`, `0x15379=store_bind`, `0x15381=store_pipe`, `0x15369=load_bind`, `0x15371=load_pipe`, `0x15131/15139=merge_x/y`, 4 zeros (`0x100a1/15069/15071/16058`), `0x10019=msaa_ctrl`, `0x100b1/16030=macro_size`, `0x100d9=screen`, `0x0a301=0`, `0x10791=0xff0200`, `0x16098=heapmeta`, **`0x15109=scissor_array` (MUST be non-zero)**, `0x15101=dbias_array`, `0x15021=aux_fb_flags (0xc000 | dbias_int | few_prims)`, `0x15211=(h<<32)|w`, `0x15049=0x100000`, `0x10051=tib_encoding`, `0x15321=zls_pixels`, `0x15301=depth_clear`, `0x15309=stencil_clear|0x300`, `0x15311=oclqry`, `0x15319=zls_ctrl`, `0x15349=0x04040404`, `0x15351=0`, `0x15329/331=depth_buf`, `0x15339/341=stencil_buf`, 4 zeros (`0x15231/221/239/229`), `0x15401/421=depth_stride`, `0x15409/429=stencil_stride`, `0x153c1/3c9=depth_aux`, `0x15411/431=depth_aux_stride`, `0x153d1/3d9=stencil_aux`, `0x15419/439=stencil_aux_stride`, `0x16429=tilemap`, `0x16060=layermeta`, `0x16431=(4*size1)<<24`, `0x10039=tile_config`, 3 zeros (`0x16020/16451/15359`), `0x100b8=0x8860`, `0x16461/16090=aux_fb`, `0x101e9=28`, `0x160a8=0`, `0x16068=tile_state`, 8 zeros (`0x1a0a9/b1/79/81/d9/e1/101c1/0d469`), `0x1a0f9=8`, `0x0a5a9=0xd5_0040_0020`, `0x0d429=0x2_0000_0001`, `0x160e0/0x01499/0x0a341=0x0800_9f52_0900_a6ba`, `0x1c838=bm_slot`, `0x1ca28=0x240000+scene*0x30`, `0x10211/0x10420=0x121`, `0x14048=4`, `0x14080=frag_status|1`, **`0x01731=1`, `0x01731=1` (duplicate required)**.
  - Fixed constants at `+0x680..+0x69f`: `[0x8c020001dddc00, 0xa0001de1800, 0x8c020200029800, 0x220200039520]`.
  - Trailer: `+0x780 frag_reg_alias`, **`+0x788 = 0x51u16 (81)`**, **`+0x78a = (81*12)u16`**, `+0x7a0 dbias`, `+0x7b0 scissor`, `+0x7c0 oclqry`; FW-side bg/ZLS/TIB/eot mirror at `+0x8f8..+0xa57` (`+0x8f8/+0x900 load_bind/pipe`, `+0x928/+0x930 partial_load`, `+0x938 zls_ctrl`, `+0x940=0x04040404`, `+0x948..+0x9a7 depth/stencil bufs & strides`, `+0x9b8 tib_encoding:u32`, `+0x9c0 aux_fb_flags`, `+0x9c8 (h<<32)|w`, `+0x9d0 0x100000`, `+0x9d8 tile_config`, `+0x9f4 store_bind:u32`, `+0x9f8 (store_pipe & 0xffff_ffff)<<32`, `+0x9fc store_pipe:u64`, `+0xa14/+0xa18/+0xa1c partial_store`, `+0xa28 depth_clear:u32`, `+0xa2c (stencil_clear&0xff)|0x300:u32`, `+0xa30 sample_size_B:u64`, `+0xa50 zls_pixels`); `+0xb88 0x0800_9f52`, `+0xb90 0xffff_ffff`, `+0xb94/+0xb9c/+0xba0 sampler_array/cnt/max`, `+0xba4 process_empty_tiles:u32`, `+0xba8 1`, `+0xbac (samples>1):u32`, `+0xbc0 frag_drv_stamp`, `+0xbc8 frag_fw_stamp`, `+0xbd0 frag_stamp`, `+0xbd4 frag_event`, `+0xbdc 1`, `+0xbe0 frag_uuid`, `+0xbe8 layers-1`, `+0xc18 frag_queue_ptrs+0x2080`, `+0xc20/+0xc28 user_ts_frag`, `+0xc47 tagged_page(support)`, `+0xc50 0x113a0 | ((layers>1)<<62)`, `+0xc58 tagged_page(frag_shared_tail)`, `+0xc80 1u64<<32`.
  - `3D MicroSequence`: `+0x00=7` (`Start3D`: `+0x14 work+0x80, +0x1c buffer_thing, +0x24 frag_stats (0xffff_fc20_c04db2c8), +0x2c work+0xb70, +0x34 buffer_thing+0x54, +0x3c work+0xbb0, +0x44 work+0xbb4, +0x4c frag_queue, +0x54 work, +0x5c ctx_id, +0x60 ta_counter:u32, +0x68 bm_slot:u64, +0x7c work+0xa58, +0x84 work+0xbf0, +0xa0 frag_uuid, +0x1b0 support, +0x1c8 frag_status_page, +0x1e0 frag_event, +0x1e4 1:u32`); `+0x1ec=0x8000_0003` & `+0x23c=3` (`+0x238=1`, TS start/end: `+0x04 work+0xc08, +0x0c work+0xc10, +0x14 work+0xc10/0xc18, +0x1c frag_queue, +0x24 (user_ts?work+0xc20:0), +0x2c work+0xc70, +0x34 work+0xb84, +0x44 frag_uuid`); `+0x288=8` (`Finalize3D`: `+0x28c frag_uuid, +0x294 frag_fw_stamp, +0x29c frag_stamp, +0x2a4 buffer_thing, +0x2ac bm, +0x2b4 1:u32, +0x2b8 frag_stats, +0x2c0 work+0xbb0, +0x2c8 work+0xbb4, +0x2d0 work+0xb70, +0x2d8 frag_queue, +0x2e0 work, +0x2e8 ctx_id, +0x2ec work+0xa58, +0x320 microseq+0x1b0, +0x328 (-0x288i32) as u32, +0x32d work+0xc60, +0x335 0x1101_0000_0001, +0x344 0x4000_0002`).

### 4.3 `PBE`, `TEXTURE`, `SAMPLER`, `ZLS`, `VDM`, `CDM`, `PPP` & `USC` Descriptors `[PUBLIC-HW-DOC]`

*(Cross-checked against Mesa `src/asahi/` `SPDX-License-Identifier: MIT`; target HDMI scanout linear format is `B8G8R8X8` / `X8R8G8B8` or `X2R10G10B10` mapped in client `TTBR0` within the 40-bit descriptor aperture.)*

- **`PBE` (Pixel BackEnd) Descriptor (`24` bytes / `3 × u64`):**
  - Word 0 (`[63:0]`): `Dimension` (`[3:0]`, `2` = 2D), `Layout` (`[5:4]`: `0` = Linear, `1` = Twiddled, `2` = GPU, `3` = Interchange), `Channels` (`[12:6]`, `0x28` = `R8G8B8A8`, `0x26` = `R10G10B10A2`), `Type` (`[15:13]`: `0` = UNORM, `1` = SNORM, `2` = UINT, `3` = SINT, `4` = FLOAT), `Swizzle[0..3]` (`[23:16]`, 2 bits each: `0=R, 1=G, 2=B, 3=A`; `RGBA8` = `[0,1,2,3]`, `BGRA8`/`X2R10G10B10` = `[2,1,0,3]`), `Width - 1` (`[37:24]`, 14 bits), `Height - 1` (`[51:38]`, 14 bits), `Rotate 90` (`53`), `Flip vertical` (`54`), `Samples` (`56`: `0` = 1x, `1` = 4x), `Unk mipmapped` (`58`), `Compressed` (`59`), `Mode` (`[61:60]`).
  - Word 1 (`[127:64]`): `Buffer >> 4` (`[99:64]`, 36 bits -> 40-bit 16-byte aligned VA), `Level` (`[103:100]`, 4 bits). Linear: `Stride_bytes - 4` (`[124:104]`, 21 bits). Non-linear: `Levels - 1` (`[107:104]`), `Layers - 1` (`[121:108]`), `Page-aligned layers` (`124`), `sRGB` (`125`), `Extended` (`127`).
  - Word 2 (`[191:128]`): Linear 2D arrays (`Extended`): `Depth - 1` (`[138:128]`), `Layer stride >> 7` (`[165:139]`). Compressed: `Acceleration buffer >> 4` (`[191:128]`).
- **`bg` / `eot` Tilebuffer Wiring:**
  - Background clear (`bg.usc = usc_offset | 4`, relative to `USC_EXEC_BASE`): uniform `u2..u5` (`start=4, size=8` half-regs) holds `clear_rgba: [f32; 4]`; USC `Shared` uses `Tile32x32` (`0x2f`, `bytes/px = 8` for RGBA16/RGB10A2); shader moves `u2..u5 -> r0..r3` and executes `st_tile`.
  - End-of-tile store (`eot.usc = usc_offset | 4`, relative to `USC_EXEC_BASE`): binds `PBE` (`24` B) via `USC Texture` at `ts0`; shader sets `r0 = 0` (`32`-bit) and executes 10-byte `imgwblk r0, ts0, r0l, 0, 2d, <fmt>`.
- **`ZLS Control` (`8` B):** bits `0` `unk0`, `1..8` load/store tiling & compression, `14` `s_load`, `15` `z_load`, `18` `s_store`, `19` `z_store`, `[26:25]` `z_format` (`0=Z32Float`, `2=Z16`), `56` `z_resolve`, `58` `s_resolve`. `CR ISP ZLS Pixels` (`4` B): `[14:0] = w-1`, `[29:15] = h-1`. `CR PPP Control` (`4` B): `0 = OpenGL`, `1 = W Clamp`, `8 = Default point size`, `9 = Fixed point`.
- **`VDM` Stream (`bits[31:29]`):** `PPP State Update` (`0`, `8` B: `[7:0]=ptr_hi`, `[15:8]=size_words`, word1=`ptr_lo`), `Barrier` (`1`, `4` B: `bit 3 = usc_cache_inval`, `bit 27 = returns`, fixed `bit 5|6|8|11|20`), `VDM State Update` (`2`, 8B-padded), `Index List` (`3`: `[7:0]=buf_hi`, `[15:8]=Primitive` `TriangleList=6`/`TriangleStrip=9`, `16` restart, `[19:17]=IndexSize`, `[24:20]` present flags), `Stream Link` (`4`, `8` B), `Stream Terminate` (`6`, `32` B).
- **`CDM` Stream (`bits[31:29]`):** `Launch` (`0`), `Stream Link` (`1`, `8` B), `Stream Terminate` (`2`, `8` B), `Barrier` (`3`, `0x600f_ffff`), `Stream Return` (`4`, `8` B). Exact word layouts, the `G16G` `10`-word `Launch` and its live-measured pointer word are in §4.4.3.
- **`PPP` State Record (bit-ordered sub-blocks):** `0/1` Fragment control (`0` bit `9 = 1`), `2/3` Front face, `5/6` Back face, `8` Depth bias/scissor, `10` Region clip (`8` B: `max_x-1 [8:0]`, `min_x [24:16]`, `enable [31]`, `max_y-1 [40:32]`, `min_y [56:48]` in `32×32` tiles), `11` Viewport (`4`B zero + `24`B `[tx, sx, ty, sy, tz, sz]` floats), `17` Output select (`16 = Varyings`), `18/19` Varying counts, `21/22` Cull (`16 = CCW`, `5 = Clamp W`), `23` Fragment shader (`4` words), `27` Output size.
- **`CF Binding` (`UVS -> FS`):** Header `[7:0]=num_32bit_slots`, `[15:8]=num_cf_regs`; per binding `[1:0]=components-1`, `[4:2]=shade_model` (`Flat0=0, Flat2=2, Linear=3, Flat1=6, Perspective=7`), `[7:5]=source`, `[15:8]=base_slot`, `[23:16]=base_cf_reg` (`CF0 = 1/W` Linear for perspective varyings).
- **`TEXTURE` (`24` B) & `SAMPLER` (`8` B) & `USC` Control Stream:**
  - `TEXTURE` Word0: `Dimension[3:0]`, `Layout[5:4]`, `Channels[12:6]`, `Type[15:13]`, `Swizzle[0..3][27:16]` (`3`b each: `R=0,G=1,B=2,A=3,One=4,Zero=5`), `Width-1[41:28]`, `Height-1[55:42]`, `FirstLevel[59:56]`, `LastLevel[63:60]`. Word1: `Samples==4[0]`, `Address>>4[37:2]`, `UnkMip[38]`, `Compressed[39]`, `Mode[41:40]`, `Compression[43:42]`, `sRGB[44]`, `(Stride_bytes-16)>>4[63:46]` (linear) or `Depth-1[59:46]`+`PageAlignedLayers[62]`.
  - `SAMPLER`: `MinLOD[9:0]`, `MaxLOD[19:10]` (`4.6` fixed), `MaxAniso[22:20]`, `Magnify[24:23]`, `Minify[26:25]`, `MipFilter[28:27]`, `WrapS/T/R[37:29]`, `PixelCoords[38]`, `CompareFunc[41:39]`, `CompareEnable[42]`, `BorderColour[56:55]`, `SeamfulCube[57]`.
  - `USC` Control (legacy `G13`/`G14` only — superseded on `G16G` by executable Apple9 launch stubs in §4.4.2): `Uniform=0x1d` (`8`B), `UniformHigh=0x3d` (`8`B), `Texture=0xdd` (`8`B), `Sampler=0x9d` (`8`B), `Shared=0x4d` (`4`B), `Shader=0x0d` (`6`B), `Registers=0x8d` (`4`B), `FragmentProperties=0x58` (`4`B), `NoPreshader=0x88` (`2`B), `Preshader=0x38` (`8`B).

### 4.4 `Apple9` (`G16G`) Native Entry Arena, Executable Launch Stubs, `CDM`, and Phase-2 3D/WM Descriptors `[PUBLIC-HW-DOC]` `[VERIFIED-HW]`

`G16G` (`Apple9` / `AGX3B`) replaces the `G13`/`G14` tag-based `USC` control stream (§4.3) with an **executable Apple9 launch stub** plus a **compact entry arena** rooted at `USC_EXEC_BASE = 0x100_0000_0000` (`1 << 40`). All layouts below are verified against public MIT `Apple9` hardware docs and live M4 (`t8132`) silicon (`G1a` `64x64`/`512x512`/`512x504`, `G1b` `1920x1080` clear, and `G2` `1920x1080` textured quad all passing with 0 faults).

#### 4.4.1 Entry Arena (`USC_EXEC_BASE + 0`) & Entry Blocks `[PUBLIC-HW-DOC]` `[VERIFIED-HW]`

- **Entry Arena Header (`0x340` B at `USC_EXEC_BASE + 0`):**
  - `+0x00` (`u32`): `0x340`; `+0x40..+0x33f`: filled with `0x0006` trap halfwords.
  - Two 10-slot helper tables at `+0x100` and `+0x200` (each slot `0x10` B: `0f 00 54 ((10-i)*0x10) 00..00 06 00 06 00 06 00`, followed by two `0x10`-byte terminal records `f7 03 aa 00 8f 02 54 01 06 00 06 00 06 00 06 00`).
- **Entry Block (`0xc0` B, `64` B-aligned, within `(0x00ff_ffff - 0x2a) / 2` bytes of `USC_EXEC_BASE`):**
  - `+0x00` (`u32`): `0xc0`.
  - `+0x40..+0x7f` (**Compute only**): 64-byte sentinel constant program (`0e 00 00 00` followed by `30 × 0x0006`).
  - `+0x80` (`entry_offset = block_offset + 0x80`): 10-byte `JMP_EXEC_ANY` relative branch (`body_va - entry_va`, even `±4 GiB` inside USC heap) followed by 4-byte `STOP` (`0e 00 00 00`).
- **Shader Binary Prefetch Pad:** Append `1024` B of `0x0006` traps past `STOP` (rounded up to 64 B), and reserve a `1024` B mapped guard past the launch stub so USC instruction prefetch never crosses an unmapped page.

#### 4.4.2 Executable Launch Stubs (`1024` B Compute / `256` B Graphics) `[PUBLIC-HW-DOC]` `[VERIFIED-HW]`

Instead of `G13`-era `USC` control words, every stage executes a short Apple9 machine-code stub (64 B-aligned in `USC_EXEC_BASE..+4 GiB`, zero-padded to size):
1. Load `r2_r3 = resource_table` (`u64`, 2 × 8 B `literal32`).
2. Root argument words (`words = 2 * (1 + resource_count)` for direct Compute [`resource_count` in `1..=18`, `root[0] = groups_va`, `root[1..] = buffer VAs`]; `words = 12` [6 × `u64`: `textures, samplers, table, ...`] for Vertex/Fragment):
   - **Compute:** materialize `root_words[0..words]` directly into `r18..r(18+words-1)` via 8 B `literal32` instructions (no memory load round-trip).
   - **Vertex / Fragment:** load 64-bit pairs from `r2_r3` into `r18..r29` via 14 B `pointer_load` (pending on scoreboard slot 2).
3. **Allocation word (8 B):** `b[0] = 0x77, b[2] = 0x2a, b[3] = 0x41`;
   - Compute with threadgroup shared memory (`bytes == 0`, or `128..=32768` multiple of 64): `u16 @ +4 = (bytes << 2) | 0x80`, `b[6] = bytes >> 14`.
   - Fragment (`tile_bytes <= 128`, `samples ∈ {1, 2, 4}`, `units = (tile_bytes + 7) / 8`; for MSAA depth-only with `color_bytes == 0 && samples > 1`, use `tile_bytes = 8`):
     - `samples == 4`: `b[2] = 0xaa, b[3] = 2 * units, b[4] = 0x43`.
     - `samples == 1 | 2`: `b[3] = (samples == 1 ? 0x41 : 0x40) + 2 * units, b[4] = 0x4b`.
4. **Target word (10 B):** `u16 @ +0 = 0x0177`, 24-bit LE `@ +2 = 2 * entry_offset + 0x2a`, `b[7] = 0x02` (required: clearing hangs), `b[8] = 0x80` (required: clearing suppresses later dispatches).
5. **Frame word (10 B):** `b[0] = 0xf7, b[2] = 0x2a`, `u16 @ +3 = ((publication_count + 1) / 2) << 7` (`publication_count <= 1022`), `u16 @ +5 = frame_extent_a` (`max(scratch_size, atomic_frame_size)`), `u16 @ +7 = frame_extent_b` (`scratch_size`, 16 B-aligned, `<= 32768` B). Launch stubs carry **no** GPR register-count field: Apple9 allocates up to **`96` 32-bit GPRs (`r0..r95`, `192` half-regs)** dynamically per shader (occupancy tiers on `t8132`: `<=18` GPRs = 64 warps/core, `<=24` = 52, `<=28` = 48, `<=32` = 40, `<=36` = 36, `<=40` = 30, `<=44` = 28, `45..96` = 26 warps/core). For shaders exceeding 96 GPRs, hardware per-invocation scratch spilling uses async `SPILL_STORE` (`4 B`: `{0x0b, 0x00, 0x01, 0x02}`, `word 0..63` at `(4:4, 22:2)`, `s0 0..95` at `(9:6, 28:1)`, `!live0 @ 19`, `wait_slot @ 29:3`, slot `1`; `10 B`: `{0x0b, 0x01, 0x07, 0, 0x22, ...}`, `word 0..2047` at `(4:4, 22:2, 44:1, 50:4)`, `s0` at `(9:6, 40:1)`, `slot-1 @ 58:3`, `DEP_MASK_45_47_61_63`) and async `SPILL_LOAD` (`4 B`: `{0x0c, 0x80, 0x00, 0x07}`, `dst 0..63` at `(4:4, 22:2)`, `word 0..63 @ 9:6`, `slot-1 @ 29:3`, `wait == 0`; `8 B`: `{0x0c, 0x80, 0x01, 0x01, ...}`, `dst 0..95` at `(4:4, 22:2, 60:1)`, `word 0..1023` at `(9:6, 33:4)`, `slot-1 @ 29:3`, `DEP_MASK_45_47_61_63`), with `scratch_size = round_up_16(num_spill_words * 4)`.
6. **Argument transfers (4 B each):** `MOV cr(i), kill(r(18+i))` for `i = 0..words` (`wait_slot = 2` on `i == 0` for graphics, `0` for compute), optional 10 B `JMP_EXEC_ANY` to compiled preamble, then 4 B `STOP` (`0e 00 00 00`).

#### 4.4.3 `CDM` Control Stream Words (`G16G` Verified) `[PUBLIC-HW-DOC]` `[VERIFIED-HW]`

| Mode | Size | Word Layout (little-endian `u32`) |
|---|---:|---|
| Direct `Launch` | 40 B (+ 4 B barrier) | `w0 = 0x0088_0000`, `w1 = 0x0100_0040`, `w2 = (launch_va >> 6) as u32`, `w3 = 0x4000_0000 \| ((launch_va >> 40) as u32)`, `w4..w6 = global[0..3]` (threads), `w7..w9 = local[0..3]` (`prod <= 1024`), optional `w10 = 0x600f_ffff` (full CDM barrier) |
| Indirect global `Launch` | 36 B (+ 4 B barrier) | `w0 = 0x0888_0000`, `w1 = 0x0100_0040`, `w2..w3 = shader`, `w4 = indirect_va >> 32` (**high word first!**), `w5 = indirect_va as u32`, `w6..w8 = local[0..3]`, optional `w9 = 0x600f_ffff` |
| Indirect global+local `Launch` | 24 B (+ 4 B barrier) | `w0 = 0x1088_0000`, `w1 = 0x0100_0040`, `w2..w3 = shader`, `w4 = indirect_va >> 32`, `w5 = indirect_va as u32`, optional `w6 = 0x600f_ffff` |
| `Stream Link` / `Terminate` | 8 B each | Link: `[0x2000_0000 \| (va >> 32), va as u32]`; Terminate: `[0x4000_0000, 0]` (`ComputeWork + 0x7a0 = cdm_end - 4`) |

- **Fault-unit IDs observed (`0xd8c0` `[16:9]`):** `0xd0` (`sideband = 0x18`) = `CDM` control-stream fetch; `0x01` / `0x21` / `0x41` (`sideband = 0x52`) = USC compute/fragment fetch units. On `G16G`, GPU faults and timeouts both deliver Event RX `kind = 4` (`Timeout`).

#### 4.4.4 Phase-2 `Apple9` 3D & Window-Manager Descriptor ABI `[PUBLIC-HW-DOC]` `[VERIFIED-HW]`

- **`PBE`, `TEXTURE`, and `SAMPLER` Table Stride:** **`32` B** (not `24` B / `8` B as on `G13`/`G14`):
  - **`PBE` (`32` B, linear or twiddled/compressed):** `w0 = dim[3:0] | (layout[1:0] << 4) | (channels[6:0] << 6) | (type[2:0] << 13) | (swizzle[7:0] << 16) | ((w-1) << 24)`; `w1 = ((w-1) >> 8) | ((h-1) << 6) | ((samples==4) << 24) | (mipmapped << 26) | (compressed << 27)`; `q1 (+8) = (base >> 4) | (((stride >> 4) - 1) << 44)` (linear, 16 B-aligned, stride `<= 1 MiB`) or `((layers - 1) << 44) | (page_aligned << 60)` (layered) `| ((mipmapped || compressed) << 63)`; `+16 = metadata >> 4` (compressed), `b[21] |= level << 4`, `b[22] = levels - 1`.
  - **`TEXTURE` (`32` B):** `w0 = dim[3:0] | (layout[1:0] << 4) | (channels[6:0] << 6) | (type[2:0] << 13) | (sw0..3[2:0] << 16..25) | (((w-1) & 0xf) << 28)`; `w1 = ((w-1) >> 4) | ((h-1) << 10) | ((ms && samples==4) << 24) | (mip << 26) | (comp << 27) | (mode << 28)`; `q1 (+8) = (addr >> 4) | (srgb << 44) | (srgb2 << 45) | (((stride-16)>>4) << 46)` (linear) or `((depth-1) << 46) | (page_aligned << 62)` `| ((mip || comp) << 63)`; `+16 = accel_buf >> 4`, `b[21] |= first_level << 4`, `b[22] = last_level`.
  - **`SAMPLER` (`32` B):** `w0 = min_lod[9:0] | (max_lod[9:0] << 10) | (aniso_log2[2:0] << 20) | (mag_lin << 23) | (min_lin << 25) | (mip_filter << 27) | (wrap_s << 29)`; `w1 = wrap_t | (wrap_r << 3) | (1 << 7) | (7 << 8) | (border_color << 29) | (seamful_cube << 31)` (if `compare_enable`, replace `[10:7]` with `0x400..0x780`); `+8..+23` = 4 × `u32` custom border color. Unlike `G13`/`G14`, the Apple9 hardware `SAMPLER` descriptor has no unnormalized/`pixel_coordinates` bit; pixel-addressed textures must either normalize coordinates in the shader or use integer texel fetch.
- **`CF` Bindings Table (`0x2e0` B, 64 B-aligned in `USC_EXEC_BASE`):**
  - `+0x00 = (vs_slots) | (cf_slots << 8)` where `vs_slots = vs_user_varyings + has_prim_handle + 1 + any_reads_z` (`= scalar_outputs - 3` when no `reads_z` or primitive handle) and `cf_slots = 1 + fs_user_varyings + extras` (`max_cf` when contiguous from `CF1`).
  - `+0x04 = 0x0c` (binding `0`: `CF0 = 1/W`, `count = 1`, `shade = 3` [Linear], `src = 0`, `dst = 0`, always emitted).
  - Subsequent `u32` entries (`+0x04 + binding * 4`, up to `124` user varying scalars) pack `(count - 1) | (shade << 2) | (src_uvs << 8) | (dst_cf << 16)`: `count` is `1..=4` consecutive scalars for **all** shade models including `Perspective (7)` (no `<= 2` limit), `src_uvs = vs_idx + 1 + any_reads_z` (`= uv_slot - 3` without `reads_z`, since clip `xyz` are excluded and `UVS 4` maps to `src = 1`), `dst_cf = 1..=124`, `shade`: `Flat0 = 0, Flat2 = 2, Linear = 3, Flat1/Raw = 6, Perspective = 7`; HW `PrimID` = `0x60 | (dst << 16)`, `FragCoord.z` = `0x12c | (dst << 16)`, `PointCoord` = `0x4d | (dst << 16)`.
  - **Varying Group Order Invariant:** Physical VS `VARY_STORE` UVS slots starting at `UVS 4` MUST be packed contiguously in exact `PPP + 0x04` group order: group `0` (`Perspective`/`smooth`), then group `1` (`Flat`), then group `2` (`Linear`/`noperspective`), with `PPP + 0x04 = smooth | (flat << 8) | (linear << 16)`.
- **Apple9 Perspective Interpolation ISA (`ITER` + `FRCP` + `FMUL_PROJECT`):**
  - **`ITER` (`10` B, pixel-center, synchronous, `DEP_NONE`):** `{0x2f, 0x05, 0x54, 0x00, 0x03, 0x00, 0x00, 0x02, 0x10, 0x00}` with `dst` (`r0..r95`) in bits `[31:25]` and direct scalar `cf_slot` (`0..=127`, NOT `cf * 2`; bit `41` sits at bit `1` of `b[5]`, so `b[5] = cf_slot << 1`) in bits `[47:41]`. Unlike `ITER_FLAT` (`6` B, async on a scoreboard slot, writes `dst..dst+2` with flat scalar in `dst + 2`), `ITER` is synchronous and requires no `WAIT`.
  - **`FRCP` (`10` B, SFU, synchronous):** `0x2f` `family = 1` (bit 7), `func = 0` (`b[1]`), `b[2] = 0x54`, `dst` at `[31:25]`, `imm = 3` (`b[4]`), `src` at `[48:42]`, `b6_hi = (live0 ? 0x00 : 0x10) >> 1` at `[55:49]`, `prec = 0x48` (`b[7]`), `round = 0x20` (`b[8]`). Compute `W = FRCP(ITER(cf = 0))` once per fragment (or per block); `dst == src` is valid.
  - **`FMUL_PROJECT` (`8` B, synchronous, `DEP_NONE`):** base `{0x09, 0x05, 0x1c, 0x01, 0x00, 0x00, 0x00, 0x00}` with bits `[18:16] = 7`, bit `21 = 1`; scattered `dst` (`[7:4] = dst[3:0]`, `[23:22] = dst[5:4]`), `s0 = ITER(cf)` (`[14:9] = s0[5:0]`, `live0` sets bit `15` and clears bit `19`), `s1 = W` (`[30:25] = s1[5:0]`, `live1` sets bit `31` and clears bit `20`), direct scalar `b[5] = cf_slot` (`1..=124`, unshifted), and high register bits in `b[7] = ((s0 >> 6) & 1) | (((s1 >> 6) & 1) << 2) | (((dst >> 6) & 1) << 4)`. Because `FMUL_PROJECT` has no embedded wait mask (`DEP_NONE`), any asynchronous producer of `s0`/`s1` must be retired before it, while synchronous `ITER` -> `FRCP` -> `ITER` -> `FMUL_PROJECT` needs no `WAIT`.
- **`PPP` Record (`0x100` B for 1 viewport, up to `0x340` B for multi-viewport, 64 B-aligned inside `CONTEXT_BASE..+4 GiB`):**
  - Static prefix (`+0x00..+0xbf`): `+0x00 = 0x1004_0000`, `+0x04 = smooth | (flat << 8) | (linear << 16)`, direct bind group at `grp = ppp + 0x40`: `grp + 0x18 = max(max_varyings / 8, 1)` (integer **floor** division by `8` where `max_varyings = max(vs_varyings, fs_varyings) + primitive_components`, excluding clip `xyzw`; e.g., `6 -> 1`, `12 -> 1`, `16 -> 2`), `grp + 0x20` (`clip_dist` mask `[7:0]`, `point_size` bit `18`, `layer_vp` bits `[20:19]`, `reads_z` bit `21`), `grp + 0x2c = 4 + vs_varyings + extras` (`= scalar_outputs`).
  - Per-draw dynamic words (`grp = ppp + 0x40`):
    - `grp + 0x04`: `0x100 | (cf_binding_count << 16)` where `cf_binding_count` is the total number of emitted 32-bit CF binding words **including binding `0` (`CF0 = 1/W`)** (e.g. `3` for `smooth = 6` [entries `CF0`, `4`, `2`], `4` for `smooth = 12` [entries `CF0`, `4`, `4`, `4`]); `grp + 0x08`: `cf_table_usc_off`; `grp + 0x14`: `fs_launch_usc_off / 0x40`.
    - `grp + 0x34`: `depth_control`; `grp + 0x38/+0x40`: front/back `depth_face`; `grp + 0x3c/+0x44`: front/back `stencil`; `grp + 0x48`: `occlusion_index << 17`.
    - **`grp + 0x50` (Blending / Discard / HSR / Interlock):**
      - **Blending / partial write / discard / late-ZS (`reads_tile || uses_discard`):** MUST set **bit `29` (`1 << 29`)** to enable ordered tile access (plain opaque draws leave bit `29` clear for full hardware HSR).
      - **Discard (`uses_discard`):** also set **`0x4400_0000`** (punch-through + disable triangle merging).
      - **Disable triangle merging (derivatives / unfilled / non-triangle):** set **bit `26` (`1 << 26`)**.
      - **Pixel interlock under MSAA (`samples > 1`):** set **bit `23` (`1 << 23`)** (expensive: serializes microtiles; omit at `1x`).
      - Visibility mode in `[15:14]`; depth-control bit `21` mirrored into `grp + 0x50` bit `21`.
    - `grp + 0x54/+0x58`: front/back face2 (`polygon_mode << 18`, `(!writes_depth ? 3 : 0) << 22`, `object_type << 28`).
    - `grp + 0x5c`: `tile_bytes != 0 ? 0x1ffff : 0`.
    - `grp + 0x70`: raster control (cull front/back `[1:0]`, `(provoking_vertex + 1) << 7`, clip/clamp `[11:10]`, MSAA bit `15`, front winding bit `16`).
  - Viewport block (`+0xc0` single viewport, `+0x100` multi-viewport): count `((n - 1) << 12) | 0xc00`, tile-granular region clip pairs (`32×32` tiles, X sets bit `31`), multi-vp flag, `[tx, sx, ty, sy, tz, sz]` floats; scissor/depth-bias header at `+0xf0 = 0x100`, `+0xf4 = scissor_idx | (dbias_idx << 16)`.
- **`VDM` Draw Sequence:**
  - Direct draw state (`0x4000_002e`, `0`, `pipeline_word`, `vs_launch_usc_off`, `scalar_outputs | (scalar_outputs << 8)`, `provoking | (reads_prim_id << 6)`, `0`, `0x500`, 8 PPP update pairs, `ppp_rel + 0xf0`).
  - Direct non-indexed draw: `[0x61c4_0000 | (prim << 8), vertex_count, instance_count, first_vertex, 0xc000_0000]`.
  - Direct indexed draw (`index_buf` inside `USC_EXEC_BASE..+4 GiB`, `index_size ∈ {1, 2, 4}`): `[0x4000_0001, restart_idx, 0x61f0_0000 | (log2(idx_sz) << 17) | (prim << 8) | (restart << 16), idx_buf as u32, idx_count, instance_count, base_vertex, ceil((extent + (idx_buf & 3)) / 4) - 1, 1, 0xc000_0000]`.
  - Indirect non-indexed/indexed: `0x6404_0000` / `0x6430_0000` with indirect buffer VA stored **high word then low word** (matching `CDM` indirect).
- **`bg` / `eot` & MSAA Tilebuffer Rules:**
  - `bg`/`eot` `3D` register pointers (`0x15371`, `0x15381`, partial twins) hold full 64-bit `(1 << 40) + launch_off | 4` pointing to 256 B graphics launch stubs (`fragment = true`).
  - Both `bg` and foreground fragment shaders mask `TILE_STORE` by hardware sample coverage (`SR 0x10c2` for MSAA, or `1` for `1x`); `TILE_ACCESS(0x600)` + `TILE_ACCESS(0x80c)` acquire the color tile lock, `TILE_FENCE(0x020c)` releases it.
  - `EOT` uses `TILE_ACCESS(0x700)`, publishes `(tile_id.x * 32, tile_id.y * 32, tile_byte_off << 16)` to 4-aligned `cr` regs, executes `BLOCK_IMAGE_STORE` via PBE `0`, and drains with `TILE_FENCE(0x0300, wait_slot)`.

---

## 5. Milestone G3: AGX2 / AGX3B Binary Shader ISA Subset

### 5.1 Architectural ISA Properties & Operand Encodings `[PUBLIC-HW-DOC]`

- **Variable-Length Little-Endian Encoding:** Instructions are multiples of `2` bytes (`2..12` bytes), parsed little-endian (`byte 0` holds bits `[7:0]`), with `128`-byte alignment padded using `trap` (`0x0008`) after `stop` (`0x0088`).
- **`L` (Length) Bit & Extension Packing:** Bit `15` selects short (`L=0`) vs long (`L=1`) encoding; upper destination/source bits pack into a `16`-bit `extend` slot, omitting trailing zero extension words when `L=0`.
- **Register File, Uniforms & ABI:**
  - GPRs: `r0..r127` (`r0l..r127h` 16-bit halves; **`r0l` is the hardware control-flow nesting counter**, must be initialized to `0` before `if`/`jmp`/`pop_exec`; `r5`/`r6` hold `vertex_id` / `instance_id` in VS).
  - Uniforms: `u0..u255` (`u0l..u255h`, invariant per SIMD-group, bound via `USC Uniform` / `UniformHigh`).
  - Special registers: `sr80` = `thread_position_in_grid.x`, `sr81` = `.y`, `sr82` = `.z`.
- **`dalu` Destination (`10` bits):** `bit[0] = cache`, `bit[1] = size32`, `bit[2..9]` = half-reg index `0..255` (`size64` sets `bit 2 = 1` with `half` aligned by 4).
- **`alu_src` (`12` bits: `bits[9:0]` body + `bits[11:10]` extend):**
  - `Imm(u8)`: `flags[9:6] = 0b0000`, `val = bits[5:0] | (bits[11:10] << 6)`.
  - `Uniform`: `bit[8] = 1`, `bit[7] = size32`, `bit[6] = half[8]`, `val = half[7:0]`.
  - `GPR`: `flags[9:8] = size_flag` (`0=16b, 2=32b, 3=64b`), `flags[7:6] = cache_hint` (`0b01 = None`, `0b10 = Cache`, `0b11 = Discard`). **`RegCacheHint::None` MUST encode `0b01` (not `0b00`).**
- **8-bit Minifloat Immediate:** `sign = bit 7`, `exp = bits[6:4]`, `frac = bits[3:0]`; subnormal (`exp=0`) = `±frac / 64.0`, normal = `±(16 + frac) * 2^(exp - 7)`.

### 5.2 Core Instruction Bitfields (Round-Trip Verified) `[PUBLIC-HW-DOC]`

| Mnemonic | Opcode / Length | Verified Field Layout |
|---|---|---|
| `wait` / `pixwait` | `0x38` (`2`B) / `0x48` (`4`B) | `wait`: `bit[8] = scoreboard` (`wait a` = `38 00`, `wait b` = `38 01`); `pixwait`: `0x48 \| (mask << 8)` (`wait_pix 0xC` = `48 0c 00 00`) |
| `stop` / `trap` | `0x88` / `0x08` (`2` B) | `stop` = `88 00`; `trap` = `08 00` (alignment filler) |
| `mov_imm` (`ldimm`) | `0x62` (`4`/`6`/`8` B) | `16`b (`4` B): `d[5:0]@(14:9)`; `32`b (`6` B): `size32@8`; `r32..r127` uses `L=1@15`, `d_hi@(57:56)`, `imm32@[47:16]` (`u32` LE) |
| `get_sr` | `0x72` (`4` B) | `dst<=r31`, `sr[5:0]@21:16`, `sr[7:6]@27:26` (`72 05 10 04` = `r1, sr80`) |
| `fadd` / `fmul` | `0x2a` / `0x1a` (`4`/`6` B) | `32`b (`6` B with `16`b `extend` at `[47:32]`); `hadd`/`hmul` use `0x26`/`0x16` |
| `ffma` / `hfma` | `0x3a` / `0x36` (`6`/`8` B) | `D = A * B + C`, `3`-src ALU (`fmod` at `+10` for 32b, `+9` for 16b); `extend` at `[63:48]` |
| `iadd` | `0x0e` (`6`/`8` B) | `extend` at `[47:32]`, `shift[0]@39`, `shift[2:1]@53:52`, `negB@27` |
| `imad` | `0x1e` (`6`/`8` B) | `extend` at `[63:48]` (use `C = Imm(0)` for `imul`), `negC@27` |
| `bitop` / `shl`/`bfi` | `0x7e` / `0x2e` (`4`/`6`/`8` B) | `truth_table` (`mov=0b1010`, `and=0b1000`, `or=0b1110`, `xor=0b0110`) at `27:26,39:38`; `shl` (`0x2e`) with `bfi_mask` |
| `device_load`/`store` | `0x05` / `0x45` (`8` B) | `64`-bit body (`L=1@47`): `base` at `[19:16,29:26]` (`du0..`), `index` at `[25:20,35:32]`, `shift@43:42` (`I32` auto-scales index by 4), `sb@30`, `mask@55:52`, `fmt@9:7\|48` |
| `ld_tile` / `st_tile` | `0x49` / `0x09` (`8` B) | `fmt@27:24`, `mask@39:36`, `sample_mask=0xff` (`st_tile r0_r1_r2_r3, 0, 255, 0, u8norm, xyzw` = `09 01 00 04 f0 fc 00 03`) |
| `imgwblk` | `0xb1` (`10` B) | EOT block PBE store: `offset_reg@14:9\|57:56`, `tsN@37:32\|78`, `coord_reg@21:16\|59:58`, `dim`, `format@8\|66:64` (`u8norm=4`, `rgb10a2=8`) |
| `iter` / `iterproj` | `0x21` / `0x61` (`8` B) | `diter` (`size32@8, reg@14:9\|57:56, count@31:30`), `cf_i@21:16\|59:58`, `cf_j@29:24\|61:60`, `interp@49:48` (synchronous) |
| `st_var` | `0x11` (`4` B) | `val@14:9\|25:24`, `uvs_idx@21:16\|27:26`, `imm@23`, `last@7`, `0x8@31:28` |
| `smpf` | `0x31` (`8`/`12` B) | `dst`, `tsN@37:32\|78`, `ssN@61:56\|92`, `coords@21:16\|75:74`, `dim@42:40\|71`, `mask@51:48`, `lod_mode@54:52`, `sb@63` |
| `if_icmp` / `pop_exec` | `0x52` (`6` B) | `if_icmp` (`icond@15:13, nest@12:11, inv@8`); `pop_exec` (`0x52 \| (0b11<<9)`, `nest@14:11`) |
| `jmp_none` / `jmp_any` | `0xc020` / `0xc000` (`6` B) | Signed `i32` byte offset in `[47:16]` relative to **start** of `jmp` instruction |

### 5.3 Verified Milestone Shader Binaries `[PUBLIC-HW-DOC]`

Every milestone binary emitted by `os/platforms/apple/drivers/apple_agx` was round-trip verified with **0 unknown/invalid opcodes**:

1. **G1a Compute Fill (`solid` = `62` B + `trap` pad to `128` B; `xy_gradient` = `128` B):**
   - Uniforms: `u0_u1 = fb_va`, `u2 = width`, `u3 = height`, `u4 = stride_pixels` (`stride_bytes / 4`), `u5 = solid_pixel`.
   - `ldimm r0l, 0` -> `get_sr r1, sr80` -> `get_sr r2, sr81` -> `if r1, u2, 1, ult` -> `if r2, u3, 1, ult` -> `jmp_none +30/+88` -> `imad r3, r2, u4, r1` -> pixel pack / `mov r4, u5` -> `store r4, du0, r3, i32, x, a` -> `wait a` -> `pop_exec 2` -> `stop`.
2. **G1b 3D Clear `bg` & `eot` Shaders:**
   - **`bg` (`34` B, `u8norm`):** `7e0184098000 7e0586098000 7e0988098000 7e0d8a098000 09010004f0fc0003 8800`.
   - **`eot` (`18` B, `u8norm`):** `620100000000 b1800080004a00000a00 8800`.
3. **G2 Textured Quad VS (`60` B) & FS (`32` B):**
   - **VS:** `imul r7, r5, 6` -> `load r0..r3, du0, r7, i32, xyzw, a` -> `iadd r7, r7, 4` -> `load r4_r5, du0, r7, i32, xy, a` -> `wait a` -> `st_var r0..r5, 0..5 (, last)` -> `stop`.
   - **FS:** `iter r0_r1, cf1, cf0` (`6181018000000000`) -> `smpf r0_r1_r2_r3, ts0, ss0, r0, 0, 2d, xyzw, auto_lod, a` (`3101000000620f00`) -> `wait a` (`3800`) -> `pixwait 12, 0` (`480c0000`) -> `st_tile r0_r1_r2_r3, ...` (`09010004f0fc0003`) -> `stop` (`8800`).

---

## 6. Stage-B Live Bring-Up Gates on Owned M4 (`t8132`)

Upgrade each `[COMMUNITY-RE]` item to `[VERIFIED-HW]` as Stage B confirms it live on our M4 inside a clean `KEXEC 2/2` loop:

1. **Gate 0 — Power, UAT, RTKit v12, `InitData`, `open_control` & `submit_barrier`:**
   - Zero `/arm-io/sapt` table + `dsb sy`; power `ps_gfx` (`0x3_8070_0250`); assert `pmp_report_agx` bit `4` (`0x3_803c_0000`); verify `ID_VERSION` (`0xd0_4000`); RMW `|= 1` on `0x100_0104`/`0x100_0108` and write `6` to `0xd0_6030`.
   - Initialize `uat-handoff`, build `Bundle`/`InitData`/`RegionC`/`Extra0` inside borrowed `uat-pagetables`, publish `TTBAT` slot `0`, and `tlbi aside1os(0)`.
   - Start `gfx-asc`, complete RTKit v12 (`EARLY_CRASHLOG` + EP `0x07` + EPs `0x20`/`0x21`), send `0x0081_0c20_0010_0000`, confirm `status_a + 0x14 == 1`, complete `open_control` (`0x16` + `0x20` -> `0xffff_fc20_0003_f19c == 1`) and `submit_barrier` (prio-0 channel `1` -> `BOOT_POINTERS + 0x30 == 2`), and verify clean quiesce across warm `KernelKexec`.
2. **Gate 1 (`G1a`) — Compute Fill Straight Into Live 1080p HDMI Framebuffer:**
   - Map the live HDMI framebuffer into client Compute `TTBR0`, submit `build_compute_fill_cdm` via `ComputeWork` (`0x8c0` B) + mandatory 12-byte CDM trampoline (`0x600fffff` + Stream Link) + Compute FList pool (`id >= 3`), verify all 5 retirement conditions (`driver_stamp`, `fw_stamp`, notifier, inner & outer cursors), and confirm GPU-rendered pixels on live HDMI.
3. **Gate 2 (`G1b` + `G2`) — 3D Clear & Textured Quad on Live 1080p HDMI Framebuffer:**
   - Submit G1b (`bg` + `eot` clear, `process_empty_tiles = true`, empty VDM Terminate) and G2 (`build_textured_quad_pass`, `VDM`/`PPP`/`USC`/`TEXTURE`/`SAMPLER`/`PBE`) via `TA Work` (`0x940` B) + `3D Work` (`0xcc0` B) + TVB pool (`InitBM` + `TA->3D` barrier), confirm all 5 retirement conditions and zero faults (`0xd8c0`), and verify animated 3D output on live HDMI.

### 6.1 Live Results on `mBoot-18000.161.10.702.4` (`macOS 26.7.3`) `[VERIFIED-HW]`

Owned-board telemetry from cold Stage-1 hotloads (36 runs); every item below repeated on each run that reached it.

- **Gate 0 passes.** RTKit v12 up in `13.6 ms` (7 words sent, 6 received), `InitData` accepted in `1.0 ms`, `open_control` retired in `114.9 ms`, `submit_barrier` in `0.21 ms`; `status_a + 0x14 == 1`, `control + 0x48 == 0xa0`, barrier cursors `[1, 1, 1]`, 11 perf levels (base `3`), 535-page boot image.
- **Firmware-seeded root:** after boot the firmware L1 root holds 3 live entries: `L1[0]` (table, `0x403` low bits), and block-style descriptors in `L1[1]` and `L1[2]`; `L1[2]` points at the shared L2 table (`gfx-shared-l2-region-base`), which then holds 3 live entries. The root is all zero before `gfx-asc` starts, so the host seeds nothing there.
- **`EARLY_CRASHLOG`:** the EP `0x01` buffer request names a **physical** address inside `__DATA` (`0x100_011d_c000`, `0x8000` B on this build), not a GPU VA. The firmware fills the buffer with `0xef` bytes when it registers it; a buffer holding only `0xef`/`0x00` is empty.
- **`sgx` fault registers are power-gated.** `0xd8c0`/`0xd8c8`/`0x17030` sit in a GPU domain the firmware gates when idle (`0xe0_1000` reads `0x10` when gated, `0` while a job runs and `0x1` after a job ended in a fault): a read while gated raises an SError. Read them only directly after firmware activity (`submit_barrier`, a retired job, or an event `kind = 4`) and only while `0xe0_1000` bit `4` is clear, because the domain can gate again within the few microseconds after `submit_barrier` retires; they read `0` after a clean Gate 0.
- **GPU faults arrive as event `kind = 4`** (`[4, 0, 0, tag]`, `tag = 0xffff_ffff` for compute, `0x21` for the fragment lane), within `0.7`–`2 ms` of the kick (or on fault/preemption abort), with the fault registers valid; the session then reports `Faulted`. `kind = 4` is the general job-failure event: a job that hangs without faulting is reported the same way, but only when the next job is kicked.
- **CDM `Launch` uses the 10-word `Apple9` direct format (§4.4.3):** `w0 = 0x0088_0000`, `w1 = 0x0100_0040`, `{w3, w2}` packs `((launch_va >> 6) & 0xffff_ffff) | ((0x4000_0000 | (launch_va >> 40)) << 32)`, followed by `global[3]` and `local[3]`. Without the 2 shader words (`w2..w3`), the CDM reader (fault unit `0xd0`) runs off the end of the stream mapping.
- **All 4 bring-up gates (`Gate 0 + G1a + G1b + G2`) PASS with `0` GPU faults, `0` seam faults, `serror=false`, and empty `EARLY_CRASHLOG` on live `1920x1080` HDMI scanout (`ADT gpu-turbo-controller-input = 1`):**
  - `G1a ComputeProbe` (`64x64` solid `0xff3366cc`): **PASS** in `707 us`, `4,096/4,096` exact pixels, `crc32 = 0x71c51354`, `faults = 0`.
  - `G1a ComputeSurface` (`1920x1080` `XyGradient`, live HDMI): **PASS** in **`675 us`**, `2,073,600/2,073,600` exact pixels, `crc32 = 0x7795c20b`, `faults = 0`.
  - `G1b 3D Clear` (`1920x1080` `0xff3366cc`, live HDMI): **PASS** in **`695 us`** (23.5× faster than with unpopulated `Bundle` controllers), `2,073,600/2,073,600` exact pixels, `crc32 = 0x60a1d38d`, `faults = 0`.
  - `G2 3D Textured Quad` (`1920x1080`, `64x64` RGB checker, live HDMI): **PASS** in **`694 us`** (31× faster than with unpopulated `Bundle` controllers), `64/64` upright cells, `crc32 = 0x79e12e6b`, `faults = 0`.
  - **Resolved bring-up pitfalls (§3.3 / §4.1):** (1) Leaving `Bundle` power/perf/thermal controllers zeroed, passing `extra_0` `turbo_target = 95` (`0.95 °C`) / `avg_tc = 313`, or setting `HwData` MMIO `relative = 1` instead of byte offset clamps `FNDR_GPC_PSTATE_CTL` to `P1` (`338 MHz`) and exposes `> 8 ms` compute dispatches to emergency thermal/power ticks. Populating all 8 `Bundle` controllers + matching `Extra0` lifts DVFS and cuts every 1080p pass from `~16–21 ms` down to `~0.68–0.70 ms`. (2) Zeroing `COMPUTE_SCRATCH` (`+0x0000..+0x24000`, especially `marker` at `+0x20000`) and placing it in the `>= CONTEXT_BASE` kernel carveout (`0x70_030e_0000`) keeps sequential compute dispatches fault-free.
- **HDMI on this build:** the display coprocessor reports `AppleDCP-1041.120.7`; its swap record is the `0xe9c`-byte `A408` form of apple-m4-t8132.md §10.4.1, which reaches `D590(displayed=true)` at `1920x1080@59` (`timing 18`, `color 81`, `stride 7680`, `Bgrx8888`). The GPU bring-up then starts about `5.2 s` after boot with the scanout surface live, and Gate 0 passes unchanged with the display running.
- **`G3-WM` Live Apple9 GPU Window Manager & Double-Buffered HDMI Swapchain `[VERIFIED-HW]`:**
  - Single-pass multi-draw `TA` + `3D` compositing (`build_apple9_wm_scene_pass`: `19` WM ops / `21` draws sharing one `EntryArenaHeader`, one VBO, and one VDM stream terminated once by `0xc000_0000`) renders a full `1920x1080` MakepadOS desktop (`makepad-os-wm` `no_std`: top bar, `Switch OS` button, 2 tiled windows with a live animated `ShaderIR -> Apple9 ISA` `PANEL_STRAIGHT` Makepad SDF widget embedded in Window 2, 1 translucent floating window, and per-texel-alpha `12x18` cursor sprite) in **`694 us`** (`faults = 0`, `crc32 = 0xdf940077`, `13/13` quantitative pixel readback checks PASS).
  - On-chip hardware tilebuffer alpha blending (`PPP grp+0x50` bit `29` `ordered_tile_access`, `TILE_LOAD` -> `UNPACK_NORM(UNORM8)` -> `FSUB` + `FFMA` -> `PACK_UNORM_4X8` -> `TILE_STORE`) at `FLOATING_ALPHA = 216/255` matches exact integer `wm_blend_pixel` with `0` LSB error over two distinct tiled windows (`0xff321e43 == 0x321e43` and `0xff331f41 == 0x331f41`), and per-texel-alpha cursor blending preserves underlying pixels at `alpha = 0`.
  - Persistent 2-buffer HDMI swapchain (`slot 0` at `dart-disp` `0x100_0100_0000`, `slot 1` at `0x100_0200_0000`, both mapped on SIDs `0` and `16` with leaf PTE bit `1` set) alternates live backbuffers via `A406` (`swap_start`) + `A408` (`swap_submit_main`, `ts = now_24mhz + 1 ms`) -> `D590(displayed=true)`, recycling superseded buffers via `SwapTracker` with zero per-frame DART/DMA churn (`694`–`916 us` GPU pass, zero GPU/DART/MMIO/SError faults over continuous 18+ s live animation).
- **`G4-HAL` `ShaderIR -> Apple9 ISA` Compiler & 6-Pointer Graphics HAL ABI `[VERIFIED-HW]`:**
  - Single-pass multi-pipeline `TA` + `3D` render (`build_apple9_hal_draw_pass`, `695 us`, `faults = 0`, `checks = 9/9`, `tex = 64/64`, `crc32 = 0x905812d7`) executes all 3 canonical Makepad Splash shaders compiled end-to-end from `ShaderIR` by `makepad-os-agx-isa` (`AgxArch::Apple9`) through the 6-pointer graphics root table (`roots[0]` `TEXTURE`, `roots[1]` `SAMPLER`, `roots[2]` geometry, `roots[3]` instances, `roots[4]` uniforms, `roots[5]` reserved):
    - `DRAW_COLOR_PREMUL` (3-instance indexed `u16` VDM draw `0x61f0_0000`, `Blend::Premultiplied`, uniform `screen_size`): exact opaque blue `[31, 71, 143]`, red `[224, 61, 71]`, and premultiplied overlap `[125, 132, 150]`.
    - `TEXTURE_REPLACE` (indexed `u16` VDM draw, perspective-interpolated CF `uv_slot 4..5`, implicit-LOD `TEXTURE_SAMPLE` `0x3d`, `Blend::Replace`): `64/64` exact upright RGB checker cells.
    - `PANEL_STRAIGHT` (indexed `u16` VDM draw, gapless group-ordered `[Perspective(uv 4..5) -> Flat(uv 6..9)]` CF layout, uniform `radius`, structured `if/else` control flow via `IF_CMP`/`ELSE`/`POP_EXEC` with `EXEC_DEPTH`, native 2-op `FSQRT_FACTOR` (`0x2f` `family=0 func=1`) + `FMUL`, `FEXP2`, `FMIN`/`FMAX`, `SELECT`, `Blend::Straight`): exact SDF interior `[41, 133, 224]`, border `[113, 164, 216]`, drop shadow `[17, 23, 33]`, and transparent rounded corner `[25, 35, 49]`.
  - **Apple9 `VARY_STORE` publication hazard invariant:** `VARY_STORE cr(k) -> uvs[slot]` reads publication register `cr(k)` asynchronously without a producer scoreboard slot; vertex shaders must allocate a disjoint publication register (`cr = uvs_slot`, with launch `publication_count >= max_uvs_slot + 1`) across all exports in a vertex stage rather than reusing `cr0..cr3`, otherwise a later `PUB_MOV` overwrites an in-flight `VARY_STORE`.
  - **Non-DFU USB-C HID host probing:** scanning the 3 unattached non-DFU `t8132` USB-C host ports completes with `seam_faults = 0` and `serror = false`, cleanly skipping unpowered DWC3 cores while wiring live `XhciHost` HID pointer/keyboard events into `Compositor` when an external device is attached.
- **`G5-SPLASH-UI` Full 10-Shader Makepad Splash Studio Desktop, Native `FSIN_FACTOR` & Analytical TrueType SDF Typography `[VERIFIED-HW]`:**
  - First-class `makepad_hal::backend_id::AGX = 9` and `makepad_hal::dialect::AGX = 9` wired across `platform/hal`, `platform/src/os/hal/shader.rs`, and `makepad-os-hal-agx` (with `DEPTH32F` / `DEPTH24_STENCIL8` attachment acceptance and `TexSampleKind::Lod` lowering).
  - Native 1-cycle Apple9 SFU `FSIN_FACTOR` (`0x2f` `family=0 func=3 prec=0x40 round=0x00`) verified bit-for-bit on live silicon in `makepad-os-agx-isa`, replacing software Taylor loops for `sin`/`cos`.
  - Single-pass multi-draw `TA` + `3D` render (`build_apple9_hal_draw_pass`, `12` batched instanced draws, `150 KiB` payload) executes all 10 `makepad-script -> ShaderIR -> Apple9 ISA`-compiled Makepad Splash UI pipelines (`SPLASH_BACKDROP`, `SPLASH_CARD` with `if d > -1.0` drop-shadow skip, `SPLASH_PLASMA`, `SPLASH_SCOPE`, `SPLASH_BUTTON`, `SPLASH_ROTARY` `atan2`, `SPLASH_SLIDER`, `SPLASH_TOGGLE`, `SPLASH_TEXT` with `dFdx`/`dFdy` AA + linear-filtered SDF sampling, and `SPLASH_CURSOR`) plus a zero-dependency `no_std` analytical TrueType SDF font atlas (`IBMPlexSans-Text.ttf`, `512x512` `R8G8B8A8Unorm`, built in `17.4 ms`, `980` glyphs/frame):
    - `G5-SPLASH-UI` Frame 1 readback: **PASS** (`12/12` checks, `gpu = 1511 us`, `cpu = 88 us`, `crc32 = 0x8b35991e`, `faults = 0`).
    - Sustained 32-frame back-to-back 1080p burst (`P10` `1278 MHz` base rail, `5 us` tight retirement poll): **`min = 1281 us` / `avg = 1345 us`** (`780 FPS @1080p`, `~195 Hz @4K` including `~540 us` synchronous single-slot firmware round-trip floor; `~740 us` shader-only time ≈ `~338 Hz @4K` pipelined).
    - Steady-state HDMI swapchain soak (`soak-600`, skipping speculative idle-GPC `sgx` MMIO fault reads and relying on firmware fault event `kind = 4`, pacing directly off `D590` VSync backbuffer release): **PASS** (`frames = 600`, locked **`fps = 60`**, `flips_done = 600`, `last_gpu_us = 1445 us`, `last_cpu_us = 72 us`, `faults = 0`, `seam_faults = 0`, `serror = false`, `0` MMIO faults across 1,200+ continuous frames).
- **`G6-WM-JIT` Full 10-Core Resident `makepad-relax` + Real `makepad-app-wm` Desktop + Gigabit Ethernet `[VERIFIED-HW]`:**
  - Native Apple9 thread-local scratch spilling (`SPILL_STORE`/`SPILL_LOAD`, opcode `0x05`/`0x45` with `sr0` base) + MIR rematerialization and interval-tracked Poletto-Sarkar allocation in `makepad-os-agx-isa` eliminates GPR overflows (`> 96` live values) on complex Makepad shaders (`DrawVector`, `DrawSvg`, `DrawPhoneApp`).
  - Bare-metal 16 KiB M4 kernel boots all **10/10 Apple M4 cores** (`SMP 10/10 CPUs online, IPI ping 9/9`, exact 16 KiB L3 secondary trampoline avoiding Stage-1 CTRR 32 MiB block straddles, `wfe` idle discipline, cold-reset secondary `HCR_EL2.APK|API` + `SMCR_EL2`/`HFGRTR_EL2`/`HFGWTR_EL2` + `VMPIDR_EL2` + `SIQ_CFG_EL1 = 2`), passes `jit_host_std_tls_and_unwind_ok` (`4` threads, `4 ms`), and brings up live `BCM57762` Gigabit Ethernet -> `makepad-os-net` (`std::net` TCP/UDP/DHCPv4/DNS/mDNS, LAN DHCP lease bound in `< 1 s`).
  - Resident `makepad-relax` (`AppTarget::apple_wm()`, `backend_id::AGX`, `dialect::AGX`, `/sys/apple-handoff` `MKPAPL01`, `/src` `MKPGIT01` shipping `apps/wm` plus all 38 open-source Makepad apps) boots `G16G` in `172 ms` (`P10 = 1278 MHz`), JIT-compiles `32,863` real Rust functions across `123` crates in `36.69 s` across all 10 cores with `0` Apple9 shader compile errors and `0` panics, presents live double-buffered `1920x1080` `makepad-app-wm` frames on HDMI (`D590 displayed=true`, `flips=2..4`), and commits the warm `/cache/relax` cache (`327 MiB` in `5.80 s`) with `0` GPU/DART/MMIO/EL1/EL2/SError faults.
- **`G7-DESKLINK-HWENC` Fullscreen `1920x1080` `makepad-app-wm` + Zero-Copy `SCALER0 + AVE` Hardware H.264 DeskLink v9 over TLS 1.3 Gigabit Ethernet `[VERIFIED-HW]`:**
  - **4-buffer off-vblank swapchain + `SCALER0 + AVE` coexistence:** `apple_jit` exports `4x` contiguous linear `1920x1080` `BGRA8888` scanout buffers (`fb0`/`fb1` on `D590` HDMI + `fb2`/`fb3` off-vblank 120 Hz DeskLink buffers) alongside resident `SCALER0 + AVE` (`26 ms` bring-up, `1920x1080@120 12000 kbps`, `MKPVID01` via `/sys/apple-video-handoff`, `seam_faults = 0 -> 0`, `serror = false -> false`, asserting `SCALER0` `ARST` before child PMGR domains and guarding `FPAG` / `guarded()` under local IRQ/FIQ mask).
  - **10-core stability & FIQ-only invariants:** `apple_smp` maps `STAGE1_SECONDARY_ENTRY_PA` cacheable + `dc civac` + periodic `sev`; `Arm64::spsr_irqs_enabled` / `enable_irqs` keeps `DAIF.I` masked on `page-16k` FIQ-only Apple Silicon so external AIC IRQs cannot storm while `store_mmap` demand paging (`126/126` `.rcs` faults, `refused=0 io_err=0`) sees FIQs enabled; `apple_aic::handle_fiq` breaks any unrecognized level-sensitive FIQ storm; `apple_svc_entry` runs at `SCHED_CLASS_UI` with non-blocking `DISPLAY.try_lock()` and a rolling 30 s hardware `apple_wdt` recovery kick.
  - **Fullscreen `hal_agx` + zero-copy `MakepadOsStreamEncoder` + DeskLink v9:** `hal_agx` snaps `DIRECT_DISPLAY` `NORMAL`/`CHROMELESS` windows to `[0, 0, 1920, 1080]`, exports the retired GPU surface PA directly to `AppleAveHwEncProvider` (`KIND_APPLE_AVE = 7`, `FLAG_ZERO_COPY_SURFACE`), and `apps/wm` DeskLink v9 (`TilePlan::WHOLE` `1x1` for single-engine encoders, unified `LoopMsg` immediate transmit, TLS 1.3 + Fleet Identity with `getrandom` entropy + SNTPv4 UTC sync over `BCM57762` Gigabit Ethernet) streams live `1920x1080` hardware H.264:
    - Live LAN `desk-link-probe` (`12 s`, `--hz 120 --fps 120 --h264only --420 --input --dump`, `rc = 0`): `screen 0 of 1 ([1920, 1080]), input true`, steady-state hardware encode **`tile = 10.7 ms`, `total = 13.9 ms`, `write max = 2.8 ms`**, `backlog = 0`, `congested = 0 ms`, **`rtt median = 4.88 ms`**, **`pointer -> cursor round trip median = 5.32 ms`** (`23` moves), **`bitstream OK: SPS profile_idc 100 level_idc 51, key frame NAL types [5,7,8], 0 errors`**.
    - Offline hardware VideoToolbox decode proof (`makepad-app-desklink -- --dump-check`): **`4 pictures (1 IDR), 4 decoded at 1920x1080 (4 as GPU pictures), 21.9 ms per picture, hardware decoder: yes`**, with `0` GPU/DART/MMIO/SError faults and clean `REBOOT_CMD` back to Stage-1.
- **`G8-4K-PREFERRED-STANDALONE` Dynamic Native-Preferred `3840x2400` AGX/HDMI/DeskLink + Dynamic `TvbPool` Growth + `4.46 GHz` 10-Core SMP + Stage-1 v17 `MKPKRN01` `[VERIFIED-HW]`:**
  - **Dynamic EDID/DCP preferred-resolution & 64 MiB DART/AGX stride:** `apple_hid_display::iomfb::choose_mode` filters virtual modes, pairs each non-virtual progressive `TimingElement` with its nested compatible SDR `ColorModes` entry, and ranks `IsPreferred == true` first (stepping down cleanly if `A413` rejects). Both `SWAPCHAIN_DISP_IOVAS` (`0x100_0200_0000` + `64 MiB` stride, multi-L2 `set_disp_pte_bit1`, `D451` relay at `0x100_2000_0000`) and AGX `SURFACE0..3_VA` (`0x20_0000_0000` + `64 MiB` stride) handle arbitrary framebuffers up to `4096x4096` (`3840x2400` `35.16 MiB` > single 32 MiB L2 slot) with `2.0x` Retina logical scaling (`1920x1200` logical on `3840x2400` physical) and optional DCP `2x` hardware downscale when a 4K render targets a 1080p sink.
  - **Dynamic `TvbPool::grow` + `22 W` thermal headroom + `10/10` SMP `E2H=1`:** `AgxDevice` handles firmware `G16Event::Grow` replies (`11 -> 33 -> ... <= 6579` blocks, `0x20000` B per `0x28000` VA stride inside `CONTEXT_BASE + 0x8000_0000..`, ASID TLB invalidate + `growth_reply(true)`), `max_power_mw` raised to `22_000` under `ThermalPolicy::g16_default`, and `disable_tri_merging` restricted to shaders using derivatives/discard. Setting `HCR_EL2.E2H=1, TGE=0` in the secondary trampoline + `apple_cpu_dvfs::{prepare_for_smp, resume_after_smp}` restores deterministic `SMP 10/10 CPUs online, IPI ping 9/9` at full `4.46 GHz` P / `2.89 GHz` E DVFS (`4` P-cores, `6` E-cores).
  - **Live `3840x2400@60 Hz` `makepad-app-wm` + Slug Bezier `DrawText` + always-on UDP 9000 `ota_safe` + `3840x2400` zero-copy DeskLink:** `1024 MiB` `MKPLZ401` store (`mm_heap::MAX_ORDER = 17` on `page-16k`), `G16G` up in `132 ms` (`P10 = 1278 MHz`), resident `SCALER0 + AVE` up in `42 ms` (`3840x2400@120`, `35000 kbps`, `pool = 161 MiB`, `seam = 0 -> 0`, `serror = false -> false`), **`33,258` real `makepad-app-wm` functions cold-compiled in `11,335 ms` (`11.34 s`)** with `0` Apple9 shader compile errors under Slug Bezier `DrawText`, `126/126` `.rcs` demand pages (`refused = 0, io_err = 0`), `/cache/relax` committed (`334 MiB` in `2,776 ms`), `D590 swap 4/5 displayed=true`, always-on kernel `BCM57762` UDP 9000 `net-ping` passing (`rc = 0`, independent of `apps/wm`), live `desk-link-probe` `rc = 0` (`screen 0 of 1 ([3840, 2400]), input true`, `Apple Silicon AVE H.264 kind=7`, `tile = 39.1 ms`, `backlog = 0`, `SPS profile_idc 100 level_idc 61`, `NAL [5,7,8]`, `rtt median = 4.90 ms`, `pointer -> cursor round trip median = 5.57 ms` via `mkp_input_inject`), and offline macOS VideoToolbox `--dump-check` decoding **`2 pictures (1 IDR), 2 decoded at 3840x2400 (2 as GPU pictures), 42.7 ms per picture, hardware decoder: yes`**.
  - **Stage-1 v17 `MKPKRN01` + persistent store / A/B rollback plumbing:** `apple_stage1` v17 embeds a CRC-32 + SHA-256 verified 16 KiB Stage-2 `Image` in `__LINKEDIT` (`MKPKRN01`, `3 s` USB-C `MAKEPAD1` override window, `30 s` hardware WDT) and `apple-img` provides `stage1 --kernel`, `patch-store`, `unpack-store`, and `stage-v17` (`v17.sh`). On `t8132` (M4), `stage2_policy` keeps `ans_nvme: false` until a dedicated M4 ANS3 driver (`ans reg[9]` `nvme-secure-bar`, `sart_canary`/`exclusive-bounds`, full PMGR domain chain, and swapped ANS3 TCB DMA bits per `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.4.4–§5.4.5) replaces the M1/M2 ANS2 driver.



