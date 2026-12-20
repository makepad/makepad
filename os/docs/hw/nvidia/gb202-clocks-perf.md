---
doc_id: nvidia.gb202-clocks-perf
platform: nvidia
last_verified: 2026-12-14
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "NVIDIA open-gpu-kernel-modules 570.144 (g_subdevice_nvoc.c, g_subdevice_nvoc.h, g_sdk-structures.h, g_rpc_private.h, g_hal_stubs.h, g_kern_perf_nvoc.h, ctrl2080perf.h); Linux mainline Nouveau r535/gsp.c; PCI Express Base Specification"
applies_to: "GB202, PCI 10de:2b85, discrete GPU, Blackwell, GSP firmware 570.144.00"
---

# GB202 Clocks, P-State Control, and Perf Safety Contract

This document specifies the bare-metal R570.144 GSP-RM control interfaces for
reading GB202 (`10de:2b85`) performance states, requesting safe P-state boost
out of boot/idle `P8`, notifying GSP-RM of active high-resolution video encode
streams, and observing thermal/power/MMIO safety invariants. Transport framing
for `GSP_RM_CONTROL` (`RPC 76`), object handles (`hClient` `0x0000`, `hDevice`
`0x0080`, `hSubdev` `0x2080`), and async status-queue draining are defined in
[gb202-gsp.md](gb202-gsp.md).

All offsets, widths, command IDs, and bitfields below are unprotectable
hardware/ABI interoperability facts extracted from MIT-licensed NVIDIA
`open-gpu-kernel-modules` `570.144` headers/generated dispatch tables,
mainline Nouveau `r535`, and the PCI Express Base Specification. Any command
ID or struct layout not verified verbatim against primary headers is held
explicitly `[UNKNOWN]`.

## 1. GSP-RM Transport and Boot Clock Behavior

1. **Direct `GSP_RM_CONTROL` (`RPC 76`) vs. stubbed vGPU RPCs** `[COMMUNITY-RE]`:
   In `open-gpu-kernel-modules` `570.144` (`g_rpc_private.h` and
   `g_hal_stubs.h`), all legacy vGPU performance RPC functions are stubbed
   (`_STUB`) on `GB202`:
   - `RPC 42` (`PERF_GET_LEVEL_INFO`) — stubbed on `GB202`.
   - `RPC 92` (`CTRL_PERF_BOOST`) — stubbed on `GB202`.
   - `RPC 151` (`CTRL_PERF_RATED_TDP_GET_STATUS`) — stubbed on `GB202`.
   - `RPC 152` (`CTRL_PERF_RATED_TDP_SET_CONTROL`) — stubbed on `GB202`.

   Bare-metal GB202 clients must **not** emit those vGPU RPC numbers. All
   clock, P-state, power-source, and video-event controls travel inside
   `GSP_RM_CONTROL` (`RPC 76`, 24-byte control header + inline parameter
   bytes) targeting `hSubdev` (`0x2080` `NV20_SUBDEVICE_0`) under the
   kernel-privileged root client (`0x0000` `NV01_ROOT`).

2. **Why bare-metal cold boot starts and lingers in low-power clocks (`P8`)**
   `[COMMUNITY-RE]`:
   - Both mainline Nouveau (`r535/gsp.c`, `r535_registry_entries[]`) and
     minimal bare-metal GSP startup send only three DWORD registry keys in
     `SET_REGISTRY` (`RPC 73`): `RMSecBusResetEnable = 1`,
     `RMForcePcieConfigSave = 1`, and `RMDevidCheckIgnore = 1`. No special
     startup registry key is used by Nouveau to force clocks during cold boot.
   - On Linux with the full NVIDIA user-space stack, graphics, compute, and
     encode clients (`libcuda`, OpenGL/Vulkan drivers, `libnvidia-encode`, and
     display compositors) explicitly issue `NV2080_CTRL_CMD_PERF_BOOST`
     (`0x2080200a`) and/or `NV2080_CTRL_CMD_PERF_NOTIFY_VIDEOEVENT`
     (`0x2080205d`) when an active workload opens. Without those hints,
     intermittent or serial submit-and-wait workloads (such as a light desktop
     render or single-frame serial NVENC loop) can remain in `P8` or downclock
     between frames under GSP-RM's autonomous utilization governor.
   - PCIe link speed is coupled to GPU P-state on discrete Blackwell GPUs:
     boot/idle `P8` commonly parks the PCIe link at Gen1/Gen2 (2.5–5 GT/s),
     whereas active `P0`/`P2` trains up to Gen4/Gen5 (16–32 GT/s).

## 2. Live P-State, Power-Source, and Clock Readout

### 2.1 Verified R570.144 Subdevice Readout Controls (`RPC 76` on `hSubdev`)

| Command ID | RM Control Name | Payload Size | Export Flags (`g_subdevice_nvoc.c`) | GSP-RM Direct Route | Provenance |
|---|---|---|---|---|---|
| `0x20802068` | `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` | **4 B** | `0x40048` | Yes (CPU-RM non-VF stub `_92bfc3`) | `[COMMUNITY-RE]` |
| `0x2080205a` | `NV2080_CTRL_CMD_PERF_GET_POWERSTATE` | **4 B** | `0x40048` | Yes (CPU-RM non-VF stub `_92bfc3`) | `[COMMUNITY-RE]` |
| `0x20802087` | `NV2080_CTRL_CMD_PERF_GET_VID_ENG_PERFMON_SAMPLE` | **12 B** | `0x40048` | Yes (CPU-RM non-VF stub `_92bfc3`) | `[COMMUNITY-RE]` |
| `0x2080200b` | `NV2080_CTRL_CMD_PERF_GET_LEVEL_INFO_V2` | `[UNKNOWN]` | `0x40048` | Yes (CPU-RM non-VF stub `_92bfc3`) | `[COMMUNITY-RE]` |
| `0x208010xx` | `NV2080_CTRL_CMD_CLK_GET_*` (per-domain kHz) | `[UNKNOWN]` | Bypassed to GSP-RM | Yes (no CPU-RM handler in `g_subdevice_nvoc.c`) | `[UNKNOWN]` |

### 2.2 `0x20802068` — `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` (`4` bytes)

Verified verbatim from `open-gpu-kernel-modules` `570.144`
(`g_sdk-structures.h`: `NV2080_CTRL_PERF_GET_CURRENT_PSTATE_PARAMS_v03_00`;
`g_subdevice_nvoc.c`: `id = 0x20802068`, `flags = 0x40048`) and
`ctrl2080perf.h` `[COMMUNITY-RE]`:

| Byte Offset | Width | Field | Dir | Encoding |
|---|---|---|---|---|
| `+0x00` | 4 (`u32`) | `currPstate` | OUT | One-hot bitmask `1 << N` for active performance state `P<N>` (zero-initialize request payload) |

Standard `NV2080_CTRL_PERF_PSTATES_*` bitmask decoding (`ctrl2080perf.h`)
`[COMMUNITY-RE]`:

| `currPstate` Value | P-State | Operational Meaning |
|---|---|---|
| `0x0000_0000` | `UNDEFINED` | No valid P-state reported |
| `0x0000_0001` | `P0` | Maximum 3D / compute / video performance |
| `0x0000_0002` | `P1` | High performance tier |
| `0x0000_0004` | `P2` | Compute / CUDA boost tier |
| `0x0000_0008` | `P3` | Intermediate performance tier |
| `0x0000_0020` | `P5` | Low-power / video playback tier |
| `0x0000_0100` | `P8` | Boot / desktop idle low-clock state |
| `0x0000_1000` | `P12` | Deep idle state (where supported) |

Send `0x20802068` (24-byte `GSP_RM_CONTROL` header + 4 zero bytes = 28-byte
RPC payload) right after `GSP_INIT_DONE`, during workload execution, and after
boost to verify live P-state transitions on silicon.

### 2.3 `0x2080205a` — `NV2080_CTRL_CMD_PERF_GET_POWERSTATE` (`4` bytes)

Verified from `g_subdevice_nvoc.c` (`id = 0x2080205a`, `flags = 0x40048`) and
`ctrl2080perf.h` (`NV2080_CTRL_PERF_GET_POWERSTATE_PARAMS`) `[COMMUNITY-RE]`:

| Byte Offset | Width | Field | Dir | Encoding |
|---|---|---|---|---|
| `+0x00` | 4 (`u32`) | `powerStateInfo.powerState` | OUT | `0x0000_0000` = `NV2080_CTRL_PERF_POWER_SOURCE_AC`, `0x0000_0001` = `NV2080_CTRL_PERF_POWER_SOURCE_BATTERY` |

Confirming `0` (`AC`) rules out GSP-RM capping clocks under a battery power
budget.

### 2.4 `0x20802087` — `NV2080_CTRL_CMD_PERF_GET_VID_ENG_PERFMON_SAMPLE` (`12` bytes)

Verified verbatim from `g_sdk-structures.h`
(`NV2080_CTRL_PERF_GET_VID_ENG_PERFMON_SAMPLE_PARAMS_v05_00`) and
`g_subdevice_nvoc.c` (`id = 0x20802087`, `flags = 0x40048`) `[COMMUNITY-RE]`:

| Byte Offset | Width | Field | Dir | Encoding |
|---|---|---|---|---|
| `+0x00` | 4 (`u32`) | `engineType` | IN | `NV2080_CTRL_CMD_PERF_VID_ENG` enum (`[UNKNOWN]` exact NVENC/NVDEC enum integer values pending `ctrl2080perf.h`) |
| `+0x04` | 4 (`u32`) | `clkPercentBusy` | OUT | Video engine clock busy percentage |
| `+0x08` | 4 (`u32`) | `samplingPeriodUs` | OUT | Sampling period in microseconds |

### 2.5 Per-Domain Clock Frequency Controls (`0x208010xx`, `GPCCLK` / `MCLK` / `NVDCLK` / `DISPCLK`)

1. **Direct GSP-RM routing** `[COMMUNITY-RE]`: The `0x208010xx` clock category
   has no CPU-RM handler in `g_subdevice_nvoc.c`; controls in this category
   pass directly to GSP-RM over `GSP_RM_CONTROL` (`RPC 76`).
2. **Pointer-struct incompatibility on GSP RPC** `[COMMUNITY-RE]`: Legacy
   `NV2080_CTRL_CMD_CLK_GET_INFO` uses an embedded `NvP64` pointer
   (`clkInfoList`) that cannot cross the bare-metal `GSP_RM_CONTROL` RPC
   boundary without CPU-RM serialization. Bare-metal GSP clients must use the
   inline-array `_V2` / `GET_DOMAINS` / `GET_EXTENDED_INFO` controls rather
   than raw pointer-bearing structs.
3. **Unverified exact wire encodings** `[UNKNOWN]`: `ctrl2080clk.h` is not yet
   present in the local `570.144` sparse reference checkout. Exact hex command
   IDs within `0x208010xx` (`GET_DOMAINS`, `GET_INFO_V2`,
   `GET_EXTENDED_INFO`, `GET_PSTATES2_INFO_V2`), exact `NV2080_CTRL_CLK_DOMAIN_*`
   bitmask values (`GPCCLK`, `GPC2CLK`, `MCLK`, `NVDCLK`, `DISPCLK`, `SYSCLK`),
   and exact `NV2080_CTRL_CLK_INFO` / `_V2_PARAMS` byte offsets and array
   lengths are held `[UNKNOWN]` and must **not** be guessed in Stage B.

### 2.6 Independent PCIe Link-Speed Corroboration (PCIe Capability)

Independently of `0x208010xx`, a bare-metal driver can read the GPU's standard
PCI Express Capability (`Cap ID = 0x10`) `Link Status` 16-bit register at
`cap_pcie + 0x12` (PCI Express Base Specification `[COMMUNITY-RE]`):

| Bit Range | Field | Encoding |
|---|---|---|
| `3:0` | `Current Link Speed` | `1` = 2.5 GT/s (Gen1), `2` = 5.0 GT/s (Gen2), `3` = 8.0 GT/s (Gen3), `4` = 16.0 GT/s (Gen4), `5` = 32.0 GT/s (Gen5) |
| `9:4` | `Negotiated Link Width` | Active lane count (e.g., `16` for x16) |

Reading `Link Status` alongside `0x20802068` (`currPstate`) confirms both GPU
P-state transition (`P8` -> `P0`/`P2`) and PCIe Gen training without requiring
unverified `0x208010xx` clock structs.

## 3. Minimal Controls to Boost GB202 Out of Boot `P8`

### 3.1 Summary of Boost and State Controls (`RPC 76` on `hSubdev`)

| Command ID | RM Control Name | Payload Size | Export Flags (`g_subdevice_nvoc.c`) | Role | Provenance |
|---|---|---|---|---|---|
| `0x2080200a` | `NV2080_CTRL_CMD_PERF_BOOST` | **8 B** | `0x318` | Primary P-state boost (`BOOST_TO_MAX` / `BOOST_1LEVEL` / `CLEAR`) | `[COMMUNITY-RE]` / `[PROVISIONAL]` direct GSP-RM route |
| `0x2080205d` | `NV2080_CTRL_CMD_PERF_NOTIFY_VIDEOEVENT` | **4 B** | `0x40048` | Direct GSP-RM active video stream hint (`STREAM_4K_START` / `STOP`) | `[COMMUNITY-RE]` |
| `0x2080205b` | `NV2080_CTRL_CMD_PERF_SET_POWERSTATE` | **4 B** | `0x8` | Set power source (`0 = AC`, `1 = BATTERY`) if `0x2080205a` reports battery | `[COMMUNITY-RE]` |
| `0x20800aa0` | `NV2080_CTRL_CMD_INTERNAL_PERF_BOOST_SET_3X` | `[UNKNOWN]` | `0xc8` | Internal Perf 3.x boost set (fallback candidate if `0x2080200a` rejects direct RPC 76) | `[UNKNOWN]` struct layout |
| `0x20800aa1` | `NV2080_CTRL_CMD_INTERNAL_PERF_BOOST_CLEAR_3X` | `[UNKNOWN]` | `0xc8` | Internal Perf 3.x boost clear (paired with `0x20800aa0`) | `[UNKNOWN]` struct layout |
| `0x20800a7a` | `NV2080_CTRL_CMD_INTERNAL_PERF_CUDA_LIMIT_DISABLE` | **0 B** | `0xc0` (internal) | Clear CUDA P2 cap (only relevant if `CUDA_YES` boost is used) | `[COMMUNITY-RE]` ID & size |
| `0x2080206e` / `0x2080206f` | `NV2080_CTRL_CMD_PERF_RATED_TDP_GET/SET_CONTROL` | **8 B** | `0x4a` / `0x8` | Rated TDP client/action control (`client`, `input` enums `[UNKNOWN]`; not needed for normal P0 boost) | `[COMMUNITY-RE]` ID & size |

### 3.2 `0x2080200a` — `NV2080_CTRL_CMD_PERF_BOOST` (`8` bytes)

Verified verbatim struct layout from `open-gpu-kernel-modules` `570.144`
(`g_sdk-structures.h`: `NV2080_CTRL_PERF_BOOST_PARAMS_v03_00`;
`g_subdevice_nvoc.c`: `id = 0x2080200a`, `flags = 0x318`), with flag bitfields
and duration constants verified from `ctrl2080perf.h` `[COMMUNITY-RE]`:

| Byte Offset | Width | Field | Dir | Encoding |
|---|---|---|---|---|
| `+0x00` | 4 (`u32`) | `flags` | IN | Bitfield: `1:0` = `CMD`, `4:4` = `CUDA`, all other bits `0` |
| `+0x04` | 4 (`u32`) | `duration` | IN | Boost lease duration in seconds (`1..=3600`, `0xffff_ffff` = infinite, `0` when `CMD = CLEAR`) |

Exact `flags` bitfields (`ctrl2080perf.h`) `[COMMUNITY-RE]`:

| Bit Range | Field | Value | Symbol / Meaning |
|---|---|---|---|
| `1:0` | `CMD` | `0x0` | `NV2080_CTRL_PERF_BOOST_FLAGS_CMD_CLEAR` — release this client/subdevice boost |
| `1:0` | `CMD` | `0x1` | `NV2080_CTRL_PERF_BOOST_FLAGS_CMD_BOOST_1LEVEL` — raise performance by 1 P-state |
| `1:0` | `CMD` | `0x2` | `NV2080_CTRL_PERF_BOOST_FLAGS_CMD_BOOST_TO_MAX` — request maximum safe P-state (`P0` with `CUDA_NO`) |
| `4:4` | `CUDA` | `0x0` | `NV2080_CTRL_PERF_BOOST_FLAGS_CUDA_NO` — general graphics/video boost (full `P0`; **recommended**) |
| `4:4` | `CUDA` | `0x1` | `NV2080_CTRL_PERF_BOOST_FLAGS_CUDA_YES` — CUDA-profile boost (may cap consumer boards at `P2`) |

Exact `duration` constants (`ctrl2080perf.h`) `[COMMUNITY-RE]`:

- `NV2080_CTRL_PERF_BOOST_DURATION_MAX = 3600` (`0x0000_0e10`, 1 hour).
- `NV2080_CTRL_PERF_BOOST_DURATION_INFINITE = 0xffff_ffff` (persists until
  explicitly cleared or until `hSubdev`/`hClient` is freed).

Concrete 8-byte wire payloads (little-endian):

| Action | `+0x00 flags` | `+0x04 duration` | Behavior |
|---|---|---|---|
| **Bounded P0 boost (recommended)** | `0x0000_0002` | `0x0000_012c` (`300` s) | Raises GPU to `P0` within GSP/PMU thermal/TDP limits; auto-expires after 300 s if host stalls |
| **Short probe boost** | `0x0000_0002` | `0x0000_001e` (`30` s) | Safe 30 s bring-up verification lease |
| **Indefinite P0 boost** | `0x0000_0002` | `0xffff_ffff` | Holds `P0` until `CMD_CLEAR` or client/subdevice free |
| **Clear boost (return to idle scaling)** | `0x0000_0000` | `0x0000_0000` | Releases boost floor so GSP-RM returns to `P8` when idle |

**Direct GSP-RM routing caveat** `[PROVISIONAL]`:
In CPU-RM (`g_subdevice_nvoc.c` / `g_kern_perf_nvoc.h`), `0x2080200a` enters
`subdeviceCtrlCmdKPerfBoost_IMPL` -> `kperfBoostSet_IMPL`, which forwards an
RM control over `rpcRmApiControl_GSP` (`RPC 76`). Because `g_subdevice_nvoc.c`
also declares internal commands `0x20800aa0` (`INTERNAL_PERF_BOOST_SET_3X`)
and `0x20800aa1` (`INTERNAL_PERF_BOOST_CLEAR_3X`), bare-metal direct
acceptance of `0x2080200a` over `RPC 76` vs. translation to `0x20800aa0` /
`0x20800aa1` is tagged `[PROVISIONAL]` until either:
- Live GB202 silicon returns `NV_OK` on `0x2080200a` and `0x20802068` confirms
  `currPstate` leaving `0x100` (`P8`), **or**
- `kern_perf.c` and `ctrl2080internal.h` (`570.144`) are checked verbatim (if
  `0x2080200a` returns `NV_ERR_NOT_SUPPORTED` `0x40` directly from GSP-RM).

### 3.3 `0x2080205d` — `NV2080_CTRL_CMD_PERF_NOTIFY_VIDEOEVENT` (`4` bytes)

Verified from `g_subdevice_nvoc.c` (`id = 0x2080205d`, `flags = 0x40048`,
direct GSP-RM physical route) and `ctrl2080perf.h` `[COMMUNITY-RE]`:

| Byte Offset | Width | Field | Dir | Encoding |
|---|---|---|---|---|
| `+0x00` | 4 (`u32`) | `videoEvent` | IN | Event code in bits `15:0` (`EVENT_MASK = 0x0000_ffff`), optional flags in bits `31:16` |

Exact `NV2080_CTRL_PERF_VIDEOEVENT_*` constants (`ctrl2080perf.h`)
`[COMMUNITY-RE]`:

| Value | Symbol | Usage |
|---|---|---|
| `0x0000_0001` | `STREAM_HD_START` (`STREAM_START`) | Notify start of HD video stream |
| `0x0000_0002` | `STREAM_HD_STOP` (`STREAM_STOP`) | Notify stop of HD video stream |
| `0x0000_0003` | `STREAM_SD_START` | Notify start of SD video stream |
| `0x0000_0004` | `STREAM_SD_STOP` | Notify stop of SD video stream |
| `0x0000_0005` | `STREAM_4K_START` | Notify start of high-resolution (>1080p / 3440×1440 / 4K) video encode/decode stream |
| `0x0000_0006` | `STREAM_4K_STOP` | Notify stop of high-resolution video stream |
| `0x0000_0007` | `OFA_START` | Notify Optical Flow Accelerator start |
| `0x0000_0008` | `OFA_STOP` | Notify Optical Flow Accelerator stop |
| `0x0001_0000` | `FLAG_LINEAR_MODE` | Optional high-word flag bit |

Because `0x2080205d` has export flags `0x40048` (same physical GSP route as
`0x20802068`), sending `STREAM_4K_START` (`0x5`) while an active high-res
NVENC session runs (and `STREAM_4K_STOP` `0x6` on stop/teardown) is a direct
GSP-RM hint that operates independently of `kperfBoostSet_IMPL`.

### 3.4 `0x2080205b` — `NV2080_CTRL_CMD_PERF_SET_POWERSTATE` (`4` bytes)

Verified from `g_subdevice_nvoc.c` (`id = 0x2080205b`) and `ctrl2080perf.h`
`[COMMUNITY-RE]`:

| Byte Offset | Width | Field | Dir | Encoding |
|---|---|---|---|---|
| `+0x00` | 4 (`u32`) | `powerStateInfo.powerState` | IN | `0x0000_0000` = `AC`, `0x0000_0001` = `BATTERY` |

Only issue `0x2080205b` (`powerState = 0`) if `0x2080205a` reports `1`
(`BATTERY`).

### 3.5 Why Not `PERF_SET_FORCE_PSTATE` or Registry Clock Overrides

- `NV2080_CTRL_CMD_PERF_SET_FORCE_PSTATE` is **not** an exported public
  `Subdevice` control in `open-gpu-kernel-modules` `570.144`
  `g_subdevice_nvoc.c`, and hard-forcing P-states (or passing internal
  `RMForcePstate` registry overrides) bypasses GSP-RM's normal arbitration and
  hysteresis.
- Prefer `NV2080_CTRL_CMD_PERF_BOOST` (`0x2080200a`, bounded lease, `CUDA_NO`)
  plus `NOTIFY_VIDEOEVENT` (`0x2080205d`): these express a performance floor
  *within* GSP-RM's standard Perf/PMU arbiter rather than overriding hardware
  protection loops.

### 3.6 Recommended Minimal Bring-Up & Revert Sequence

1. **Before boost (baseline probe):**
   - Call `0x20802068` (`GET_CURRENT_PSTATE`, 4 B) and `0x2080205a`
     (`GET_POWERSTATE`, 4 B), and read PCIe `Link Status` (`cap_pcie + 0x12`).
   - Log `currPstate`, `powerState`, and PCIe link speed/width.
   - If `powerState == 1` (`BATTERY`), call `0x2080205b` with `0` (`AC`).
2. **Active session boost:**
   - Call `0x2080200a` (`PERF_BOOST`, 8 B) with `flags = 0x0000_0002`
     (`BOOST_TO_MAX | CUDA_NO`), `duration = 300` (5-minute bounded lease).
   - If running NVENC at high resolution, also call `0x2080205d`
     (`NOTIFY_VIDEOEVENT`, 4 B) with `videoEvent = 0x0000_0005`
     (`STREAM_4K_START`).
   - Re-read `0x20802068` (`GET_CURRENT_PSTATE`) and PCIe `Link Status` after
     a short settle (~50–200 ms) to confirm exit from `P8` (`0x100`) to `P0`
     (`0x1`) or `P2` (`0x4`).
3. **Periodic renewal (never per-frame):**
   - While rendering or encoding continuously, renew the bounded `PERF_BOOST`
     lease at most once every `30..=60` seconds (well below the 300 s expiry).
   - **Never** issue `PERF_BOOST` on every frame or encode call: high-rate
     boost RPCs serialize on GSP-RM's perf lock and can stall the GSP command
     queue (known cause of Xid 119 GSP RPC timeouts on Linux).
4. **Idle transition & pre-unload revert:**
   - When the session goes idle or **before** `UNLOADING_GUEST_DRIVER`
     (`RPC 51`):
     1. Call `0x2080205d` with `0x0000_0006` (`STREAM_4K_STOP`) if
        `STREAM_4K_START` was sent.
     2. Call `0x2080200a` with `flags = 0x0000_0000` (`CMD_CLEAR`),
        `duration = 0x0000_0000`.
   - Note that freeing `hSubdev` / `hClient` also releases client-scoped
     boosts inside GSP-RM, and bounded durations auto-expire if the host fails
     to clear.

## 4. Thermal, Power-Limit, and BAR0 MMIO Safety Caveats on GB202

1. **GSP/PMU closed-loop thermal, power, and fan protection remains active**
   `[COMMUNITY-RE]`:
   - On GB202, V/F curves, board TDP/EDP current limiters, thermal slowdown
     and emergency shutdown thresholds, and fan PWM curves are owned
     autonomously by GSP-RM and the PMU firmware.
   - `NV2080_CTRL_CMD_PERF_BOOST` (`BOOST_TO_MAX`) only requests the highest
     *permitted* P-state within those hardware/firmware limits; it does **not**
     disable thermal throttling, power capping, or fan control.
2. **Never write raw BAR0 clock, PLL, voltage, thermal, or fan registers**
   `[COMMUNITY-RE]`:
   - Under Blackwell GSP lockdown (`PRIV_LEVEL_MASK`), host CPU BAR0 accesses
     to `NV_PTRIM` (PLLs/clock dividers), `NV_THERM` (thermal/PWM), and
     `NV_PMGR` (I2C/VRMs/power rails) are either priv-masked (reading `0` or
     `0xbadfxxxx` and dropping writes) or risk desynchronizing GSP/PMU state
     and triggering fatal Xid 79 / 119 / 154 faults.
   - Never poll or poke raw BAR0 clock/thermal/fan registers from Stage B; use
     `GSP_RM_CONTROL` (`RPC 76`) exclusively.
3. **Thermal and board-power telemetry controls** `[COMMUNITY-RE]` / `[UNKNOWN]`:
   - `NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2` (`0x20800513`, `[COMMUNITY-RE]`
     command ID, routed directly to GSP-RM) and
     `NV2080_CTRL_CMD_PMGR_GET_MODULE_INFO` (`0x20802609`, verified in
     `g_subdevice_nvoc.c`) / PMGR power-policy controls expose GPU die
     temperature and board power draw through GSP-RM, but their exact R570.144
     parameter struct byte layouts are held `[UNKNOWN]` pending
     `ctrl2080thermal.h` and `ctrl2080pmgr.h`.
   - Until those telemetry structs are extracted verbatim, enforce bounded
     `PERF_BOOST` durations (`<= 300` s), clear boosts on idle and teardown,
     and do not touch `RATED_TDP_SET_CONTROL` (`0x2080206f`).
4. **Status-queue async event hygiene** `[VERIFIED-HW]` (per
   [gb202-gsp.md](gb202-gsp.md)):
   - Always drain any interleaved async GSP event frames (`0x1004` RC,
     `0x1020` NOCAT, etc.) when awaiting `GSP_RM_CONTROL` (`RPC 76`) replies
     for `0x20802068`, `0x2080200a`, `0x2080205a`, `0x2080205b`, or
     `0x2080205d`.

## Open Unknowns & Active RE Frontier

1. **`0x2080200a` direct GSP-RM RPC 76 acceptance vs. `0x20800aa0` / `0x20800aa1` (`[PROVISIONAL]` / `[UNKNOWN]`):**
   - `0x2080200a` (`NV2080_CTRL_CMD_PERF_BOOST`, 8 B) is verified in CPU-RM
     and forwarded over `rpcRmApiControl_GSP`, while `g_subdevice_nvoc.c` also
     exports `0x20800aa0` (`INTERNAL_PERF_BOOST_SET_3X`) and `0x20800aa1`
     (`INTERNAL_PERF_BOOST_CLEAR_3X`).
   - Settled either by a live GB202 silicon probe of `0x2080200a` followed by
     `0x20802068`, or by inspecting MIT `open-gpu-kernel-modules` `570.144`
     `src/nvidia/src/kernel/gpu/perf/kern_perf.c` (and `kern_perf_ctrl.c`) +
     `src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080internal.h`.
2. **Per-domain kHz clock frequency readout (`0x208010xx`) (`[UNKNOWN]`):**
   - Exact command IDs, `NV2080_CTRL_CLK_DOMAIN_*` bitmasks (`GPCCLK`,
     `GPC2CLK`, `MCLK`, `NVDCLK`, `DISPCLK`, `SYSCLK`), and inline-array
     struct layouts (`GET_DOMAINS`, `GET_INFO_V2`, `GET_EXTENDED_INFO`,
     `GET_PSTATES2_INFO_V2`) require verbatim inspection of MIT
     `open-gpu-kernel-modules` `570.144`
     `src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080clk.h`.
3. **Thermal °C and board power mW telemetry structs (`0x208005xx` / `0x208026xx`) (`[UNKNOWN]`):**
   - Exact wire layouts for `0x20800513` (`THERMAL_SYSTEM_EXECUTE_V2`),
     thermal sensor readout, and PMGR board power telemetry require verbatim
     inspection of MIT `open-gpu-kernel-modules` `570.144`
     `src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080thermal.h` and
     `src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080pmgr.h`.
4. **Remaining `ctrl2080perf.h` enum details (`[UNKNOWN]`):**
   - Exact `NV2080_CTRL_CMD_PERF_VID_ENG` values for `0x20802087`,
     `NV2080_CTRL_PERF_GET_LEVEL_INFO_V2_PARAMS` (`0x2080200b`) layout, and
     `NV2080_CTRL_PERF_RATED_TDP_CLIENT` / `ACTION` enum values require
     verbatim inspection of MIT `open-gpu-kernel-modules` `570.144`
     `src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080perf.h`.

## Revision Log

- 2026-12-14 · r1 · Initial clean-room GB202 R570.144 clocks, P-state readout (`0x20802068`, `0x2080205a`, `0x20802087`), P-state boost (`0x2080200a`), video-event hint (`0x2080205d`), power-source (`0x2080205b`), PCIe Link Status corroboration, stubbed vGPU RPC list (`42`/`92`/`151`/`152`), and thermal/power/BAR0 safety contract; unverified `ctrl2080clk.h` / `ctrl2080internal.h` / `ctrl2080thermal.h` / `ctrl2080pmgr.h` layouts explicitly held `[UNKNOWN]`.
