# Apple M4 (`t8132`) CPU Cluster DVFS Hardware Interface & Provenance Card

- **Target ID / Silicon:** Apple M4 (`apple,t8132`, 10-core: 6× E-core `ECPU0` + 4× P-core `PCPU0`)
- **Policy:** Clean-room Stage-A factual hardware specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md).
- **Permitted Sources:** Live owned `t8132` hardware ADT telemetry and factual architectural register interfaces. Contains **zero** third-party source code, driver excerpts, or proprietary tables.

---

## 1. Zero Vendor Firmware Redistribution Boundary

No vendor bootloaders, DTBs/ADTs, firmware images, calibration blobs, or proprietary OPP tables are bundled or committed. Live `t8132` cluster DVFS apertures are validated against the device's own runtime `/arm-io/pmgr` ADT `reg` entries (falling back only to the verified `t8132` MMIO base constants below when booting from an earlier FDT handoff).

---

## 2. Cluster Topology & DVFS MMIO Windows (`t8132`)

All `/arm-io` child `reg` offsets add the parent `/arm-io` bus translation base `0x2_0000_0000`.

| Cluster | Core Affinity (`MPIDR_EL1`) | Core Count | DVFS Base PA | Window Size | Kernel Mapping |
| --- | --- | --- | --- | --- | --- |
| `ECPU0` | `Aff1 = 0`, `Aff0 = 0..5` | 6× Efficiency | `0x2_10e2_0000` | `0x1268` | 16 KiB `Device-nGnRnE` |
| `PCPU0` | `Aff1 = 1`, `Aff0 = 0..3` (`Aff1=1, Aff0=0` is boot core) | 4× Performance | `0x2_11e2_0000` | `0x12e8` | 16 KiB `Device-nGnRnE` |

- Either cluster's DVFS block may be programmed from **any** CPU.
- **Autonomous hardware voltage control:** Cluster voltage scaling is handled autonomously in hardware by the ACC/APSC controller; no PMP or SPMI rail programming is required to change CPU P-states.
- **Address discovery & trap:** Do **not** use `/cpus/cpu*/acc-impl-reg` (`0x2_10f0_0000` / `0x2_11f0_0000`). Discover the cluster DVFS windows from `/arm-io/pmgr` `reg` entries (`0x2_10e2_0000` / `0x2_11e2_0000`), and explicitly reject `0x2_10f0_0000` / `0x2_11f0_0000`.

---

## 3. Verified P-State Frequency Tables (`t8132`, 1-Based)

### 3.1 `ECPU0` (`P1..P8`)

| P-State | Frequency (MHz) | Role / Notes |
| --- | --- | --- |
| `P1` | `900` | Idle low target |
| `P2` | `1080` | — |
| `P3` | `1476` | — |
| `P4` | `1860` | — |
| `P5` | `2172` | Boot default / kexec restore target |
| `P6` | `2496` | — |
| `P7` | `2808` | — |
| `P8` | `2892` | Active boost / peak |

### 3.2 `PCPU0` (`P1..P20`)

| P-State | Frequency (MHz) | Role / Notes |
| --- | --- | --- |
| `P1` | `912` | Minimum |
| `P2` | `1260` | — |
| `P3` | `1512` | Idle low target |
| `P4` | `1800` | — |
| `P5` | `2088` | — |
| `P6` | `2352` | Boot default / kexec restore target |
| `P7` | `2616` | — |
| `P8..P17` | *(intermediate hardware steps)* | Hardware-clamped intermediate states |
| `P18` | `4104` | All-core sustained boost |
| `P19` | `4416` | Boost |
| `P20` | `4464` | Peak turbo target (hardware APSC clamps all-core load automatically) |

---

## 4. Register Map (Relative to `dvfs_base`)

### 4.1 `+0x0020` — `CLUSTER_PSTATE` (`u64`, Read-Modify-Write)

| Bits | Name | Access | Semantics |
| --- | --- | --- | --- |
| `[42]` | `FIXED_FREQ_PLL_RECLOCK` | RW | Clear to `0` during init |
| `[31]` | `BUSY` | RO | `1` while a P-state transition is in progress; poll `== 0` (timeout `400 µs`) |
| `[25]` | `SET` | RW | Set to `1` to latch a new `DESIRED1` target |
| `[23]` | `M2_APSC_DIS` | RW | `0` = APSC autonomous power/clock scaling enabled, `1` = disabled |
| `[15:12]` | `DESIRED2` | RW | **Do not modify** — preserve verbatim on every RMW |
| `[7]` | `APSC_BUSY` | RO | `1` while an APSC mode change is in progress; poll `== 0` (timeout `400 µs`) |
| `[4:0]` | `DESIRED1` | RW | 1-based target P-state (`1..31`) |

### 4.2 `+0x0050` — `DVFS_STATUS` (`u32`, Read-Only)

| Bits | Name | Access | Semantics |
| --- | --- | --- | --- |
| `[9:5]` | `CUR_PS` | RO | Actual active P-state after hardware APSC / thermal / multi-core clamp |
| `[4:0]` | `TGT_PS` | RO | Latched target P-state |

---

## 5. Exact Initialization, Transition & Kexec Teardown Sequences

### 5.1 Cluster Initialization (Once per Cluster)

1. Poll `CLUSTER_PSTATE[31]` (`BUSY`) `== 0` (timeout `400 µs`).
2. Read-modify-write `CLUSTER_PSTATE`:
   `val = (val & !0x1f) | (1 << 25) | 1` (`P1`).
   Poll `BUSY` (`bit 31`) `== 0` (timeout `400 µs`).
3. Enable APSC: read-modify-write `CLUSTER_PSTATE`:
   `val = val & !(1 << 23)`.
   Poll `APSC_BUSY` (`bit 7`) `== 0` (timeout `400 µs`).
4. Clear `FIXED_FREQ_PLL_RECLOCK`: read-modify-write `CLUSTER_PSTATE`:
   `val = val & !(1 << 42)`.
5. Step to initial active P-state (`ECPU0 = P8`, `PCPU0 = P20`) using §5.2.

### 5.2 Stepping to Target P-State `ps`

1. Poll `CLUSTER_PSTATE[31]` (`BUSY`) `== 0` (timeout `400 µs`).
2. Read-modify-write `CLUSTER_PSTATE`:
   `val = (val & !0x1f) | (1 << 25) | (ps & 0x1f)`.
3. Poll `CLUSTER_PSTATE[31]` (`BUSY`) `== 0` (timeout `400 µs`).
4. Read back active P-state:
   `cur_ps = (read32(dvfs_base + 0x0050) >> 5) & 0x1f`.

### 5.3 Warm Kexec Teardown

Before transferring control to a kexec image (after secondary CPUs are parked):

1. Stop governor transitions.
2. For each initialized cluster, poll `BUSY == 0` (`400 µs`) and step back to firmware boot defaults:
   - `ECPU0 -> P5` (`2172 MHz`)
   - `PCPU0 -> P6` (`2352 MHz`)
3. Poll `BUSY == 0` (`400 µs`) so no transition remains in flight across the kexec boundary.

---

## 6. Critical `t8132` Safety Invariants

- **NEVER write `cluster_base + 0x440f8` or `cluster_base + 0x200f8` on `t8132`:** these legacy offsets raise an immediate asynchronous SError on M4. Mapping only the 16 KiB (`0x4000`) DVFS page enforces this boundary structurally.
- **ALWAYS read-modify-write `CLUSTER_PSTATE` (`+0x0020`):** never zero upper control bits or touch `DESIRED2` (`bits [15:12]`).
- **NEVER map or write `/cpus/cpu*/acc-impl-reg` (`0x2_10f0_0000` / `0x2_11f0_0000`) as DVFS:** always use the `/arm-io/pmgr` cluster DVFS bases (`0x2_10e2_0000` / `0x2_11e2_0000`).

---

## 7. Evidence & Verification Status

- Cluster bases, register offsets, bitfields, init/teardown protocol, safety invariants, and verified P-state frequency points: `[DT-VERIFIED]` / `[VERIFIED-HW]` (owned `t8132` hardware telemetry).
- Intermediate `PCPU0` states `P8..P17`: `[PROVISIONAL]` (hardware-managed intermediate steps; not directly targeted by the MakepadOS two-level load governor).
