---
doc_id: nvidia.gb202-nvenc
platform: nvidia
last_verified: 2026-12-14
revision: 7
confidence: VERIFIED-HW
upstream_baseline: "NVIDIA RM 570.144 and 610.57.04, NVIDIA open-gpu-doc C9B7 NVENC 8.2, NVIDIA Video Codec SDK 13.0"
applies_to: "GB202, PCI 10de:2b85, H.264, unprotected NV12 input"
---

# GB202 NVENC identification and H.264 submission

[COMMUNITY-RE] The GB202 encoder class is **`0xcfb7`**. NVIDIA's
[570.144](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/nvidia/generated/g_gpu_class_list.c)
and [610.57.04](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/nvidia/generated/g_gpu_class_list.c)
GB202 descriptors associate that [class ID](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/clcfb7.h)
with possible NVENC instances 0 through 3. The actual engine set depends
on the device. The [firmware handoff](gb202-handoff.md) records the PCI
identity and the three-engine product specification.

[VERIFIED-HW] The three GB202 encoder instances returned by Linux RM
610.57.04 were **0, 1 and 3**. Each reported `0xcfb7` as its sole
engine class. Treat the identifiers as a set. Assuming three consecutive
instances would select the absent instance 2 and omit instance 3.

[VERIFIED-HW] On GB202 with NVIDIA 610.57.04 under Linux, a synthetic
3440 × 1440 NV12 sequence encoded through `h264_nvenc` with an IDR
interval of 60 frames. All 120 frames decoded. NVML reported 100%
encoder capacity for H.264, HEVC and AV1.

[VERIFIED-HW] Controlled two-frame (IDR + P) H.264 owned-hardware
captures on physical GB202 (`10de:2b85`, Linux RM 610.57.04) across
three configurations (`256 × 256` QP 23, `256 × 256` QP 30 and
`3440 × 1440` QP 23) directly established the raw `0xcfb7` hardware
submission ABI: channel class `0xca6f`, object allocation parameters,
**2-word non-incrementing GPU VA method encoding** (critical Blackwell
delta vs `0xc9b7`), complete per-frame method sequence, `0xcfb70006`
picture setup header and control arrays, GOB-swizzled block-linear NV12
surface geometry, DMA completion status layout (`0x718`), and raw
Annex-B slice-only hardware bitstream output (`0x71c`).

[COMMUNITY-RE] NVIDIA's [NVML device queries](https://docs.nvidia.com/deploy/nvml-api/latest/api/group__nvmlDeviceQueries.html)
define encoder capacity relative to the device maximum for a codec.
The percentage alone cannot establish engine count or throughput.

## Synthetic 3440 × 1440 at 60 fps

[VERIFIED-HW] FFmpeg n9.0.1 on Linux encoded two runs per setting with
`h264_nvenc`. Each used 120 frames from `testsrc2`, delivered as 8-bit
NV12. The encoder used preset P4, constant QP, a 60-frame GOP, forced
IDRs every 60 frames, zero lookahead, no B frames and zero-latency mode.
Each run produced an H.264 elementary stream in memory. The frame counts,
byte totals and PSNR results repeated for each setting.

| Requested tune and QP | Profile ID | Stream bytes | Mb/s at 60 fps | Largest packet, bytes | Aggregate PSNR, dB | Encode process, frames/s |
|---|---:|---:|---:|---:|---:|---:|
| Low latency, 23 | 100 | 14,030,275 | 56.121 | 189,304 | 51.026 | 173.0–179.4 |
| Lossless, 0 | 244 | 38,145,019 | 152.580 | 452,078 | ∞ | 183.7–196.6 |

[VERIFIED-HW] The FFmpeg header trace showed level 5.2, progressive
215 × 90 macroblocks without cropping, `max_num_ref_frames = 3`, and
fixed timing with `time_scale = 120000` and `num_units_in_tick = 1000`.
Both streams used `chroma_format_idc = 1` and 8-bit samples. This includes
the stream labeled High 4:4:4 Predictive (profile 244), whose actual
samples were 4:2:0. The entropy coding mode flag was 1 for the low-latency
stream and 0 for lossless.

[VERIFIED-HW] Each decode returned 120 pictures at 3440 × 1440, with
keyframes at indices 0 and 60 and 118 P pictures. The trace counted two
IDR slices. FFmpeg compared all 120 decoded pictures against regenerated
source pictures in frame order after converting both to planar 4:2:0.
Lossless preserved every Y, U and V sample. At requested QP 23 the
minimum frame PSNR was 50.757 dB and all frames had some pixel error.

[VERIFIED-HW] Throughput divides 120 by wall time from encoder process
launch through collecting its output, including synthetic generation and
excluding decode. The source ran without real-time pacing. The two-second
sequence measures short-run throughput. Packet sizes depend on content.

[UNKNOWN] These short-run synthetic streams do not bound worst-case
output allocation on arbitrary desktop scenes, per-frame bare-metal
latency, sustained real-time pacing, or RGB-to-NV12 conversion cost.

## Resource manager discovery

[COMMUNITY-RE] These are host resource manager (RM) control IDs and
parameter layouts. The [570.144](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gpu.h)
and [610.57.04 subdevice interfaces](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gpu.h)
define the following controls on class `0x2080`. All array elements are
32-bit unsigned integers. Offsets are in bytes.

| Control ID | Bytes | Parameters and meaning |
|---|---:|---|
| `0x20800170` | 340 | Engine count at +0, then 84 inline engine-type slots at +4. Only the returned count is valid. |
| `0x20800124` | 16 | Engine type at +0, class count at +4, 64-bit host pointer to a separate array of 32-bit class IDs at +8. Check for `0xcfb7` on the selected engine. |
| `0x20800179` | 1,008 | Three successive arrays of 84 entries each. Engine types in, corresponding runlist register bases and runlist IDs out. |
| `0x2080017a` | 672 | Two successive arrays of 84 entries each. Engine types in, hardware engine IDs out. |

[COMMUNITY-RE] The [570.144 engine types](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/class/cl2080_notification.h)
and [610.57.04 engine types](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/cl2080_notification.h)
for instances 0, 1, 2 and 3 are respectively `0x1b`, `0x1c`, `0x1d`
and **`0x3f`**. The fourth ID breaks the sequence. In the fixed-array
runlist and hardware ID queries, type zero means unused. Results
`0xffffffff` and `0xfffffffb` denote absent and erroneous entries.
Keep engine type, instance index, hardware engine ID and runlist ID
separate.

[COMMUNITY-RE] Device class `0x0080` control `0x00801b02` returns the
capability bytes inline. Both releases ignore the 32-bit instance field.
This query cannot enumerate the engines.

| RM interface | Capability bytes | Instance offset | Total bytes |
|---|---:|---:|---:|
| [570.144 MSENC](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/ctrl/ctrl0080/ctrl0080msenc.h) | 4 | 4 | 8 |
| [610.57.04 NVENC](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrl0080/ctrl0080nvenc.h) | 6 | 8 | 12 |

[PROVISIONAL] The [GSP boot specification](gb202-gsp.md) covers a
different interface boundary. Host pointers have no established meaning
in a GPU System Processor (GSP) message. Confirm which controls the host
answers locally and the release-specific RPC layouts of the others.
Never forward an RM parameter block containing a host pointer verbatim.

## Linux x86-64 discovery with NVIDIA 610.57.04

[COMMUNITY-RE] NVIDIA publishes the [Linux request numbers](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/kernel-open/common/inc/nv-ioctl-numbers.h),
[descriptor registration](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/kernel-open/common/inc/nv-ioctl.h),
[RM request numbers](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/nvidia/arch/nvalloc/unix/include/nv_escape.h)
and [RM argument layouts](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/nvos.h).
With [Linux ioctl encoding](https://docs.kernel.org/userspace-api/ioctl/ioctl-decoding.html),
the bidirectional request has direction 3, type `0x46` and the size of
the **outer** record. All fields below are 32-bit unless specified.
Pointers are 64-bit addresses in the calling process. Only the pointed-to
parameter block's length goes in the size field at +24.

| Request | Bytes | Descriptor | Outer record |
|---|---:|---|---|
| `0xc00446c9` | 4 | GPU | Register the control descriptor, a signed integer at +0. |
| `0xc020462b` | 32 | Control | NVOS21 allocation. Root +0, parent +4, new handle +8, class +12, pointer +16, size +24, RM status +28. |
| `0xc020462a` | 32 | Control | NVOS54 control. Client +0, target object +4, control ID +8, flags +12, pointer +16, size +24, RM status +28. |
| `0xc0104629` | 16 | Control | NVOS00 release. Root +0, parent +4, object +8, RM status +12. |

[COMMUNITY-RE] The [root GPU controls](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrl0000/ctrl0000gpu.h)
use the client as both client and target. The operating system's GPU
minor number, RM GPU ID and device instance are separate identifiers.

| Control ID | Bytes | Root query |
|---|---:|---|
| `0x201` | 128 | Up to 32 attached GPU IDs. Stop at `0xffffffff` or the end of the array. |
| `0x21b` | 12 | GPU ID +0 in, PCI domain +4 and 16-bit bus and slot at +8 and +10 out. Match the intended PCI device locally. |
| `0x205` | 32 | GPU ID +0 in. Flags +4, device instance +8, subdevice instance +12, SLI status +16, board ID +20, GPU instance +24 and signed NUMA ID +28 out. |

[COMMUNITY-RE] The [public RM object parameter map](https://github.com/gvisor/gvisor/blob/master/pkg/sentry/devices/nvproxy/version.go)
identifies the root client argument as a single 32-bit handle. NVIDIA's
[device](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/cl0080.h)
and [subdevice](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/cl2080.h)
classes have the following nested arguments.

| Class | Bytes | Allocation parameter offsets |
|---|---:|---|
| `0x41` | 4 | Client handle at +0. |
| `0x80` | 56 | Device instance +0, sharing client +4, target client +8, target device +12, flags +16. Three 64-bit fields at +24, +32 and +40 for VA size, internal start and internal limit. VA mode +48, tail padding +52. |
| `0x2080` | 4 | Subdevice instance at +0. |

[PROVISIONAL] A query-only session opens its own `/dev/nvidiactl` and
the matching `/dev/nvidiaN` with read/write access for bidirectional
ioctls. Register the control descriptor on the GPU descriptor. Keep both
open for the session. Start with zeroed records, including padding.
Require successful system calls and zero RM status independently.

1. Allocate `0x41` with root, parent and requested new handle zero
   and a writable client-handle word. Check the returned handle and the
   new-handle field. Use the resulting nonzero client for the root
   queries. Stop if no attached ID matches the selected PCI device.
2. Allocate `0x80` under that client, using the returned device instance.
   Keep sharing local to the same client. Allocate `0x2080` under the
   resulting device handle using the returned subdevice instance.
   Each child belongs to the same root. Use distinct handles.
3. On the device, [class list V2](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrl0080/ctrl0080gpu.h)
   control `0x00800292` returns 804 bytes, a count followed by 200
   inline 32-bit class slots. Check the count before accessing any slot.
   Query `0x00801b02` with the 12-byte layout above.
4. On the subdevice, query `0x20800170` and restrict the result to
   distinct NVENC engine types. Query `0x20800124` separately for each.
   First request the count with a null pointer and zero count. For a
   positive count, supply that count and a writable array of that many
   32-bit slots. Reject any result exceeding the actual writable array.
   Only a per-engine result associates a class with a particular engine.
5. Release only this session's objects in reverse parent order and
   close both descriptors. Discovery requires no driver binding, GPU
   attach command, channel, encoder allocation, firmware change, MMIO,
   DMA mapping or access to another client's state.

### Physical query result

[VERIFIED-HW] On GB202 `10de:2b85` with Linux RM 610.57.04 the
`0x41` allocation returned the same client handle in the nested word
and in the outer new-handle field. Device query `0x00800292` returned
120 classes, including `0xcfb7` and `0xa0bc`. Query `0x00801b02`
succeeded with six zero capability bytes. The successful H.264 encode
above rules out interpreting those zero bytes as absence of NVENC.
Releasing the subdevice, device and client returned RM status zero
in all three cases.

[VERIFIED-HW] For each NVENC engine returned by `0x20800170`, the
count-only call to `0x20800124` returned one and the second call
returned one class.

| Engine type | Instance | Class result |
|---|---:|---|
| `0x1b` | 0 | `0xcfb7` |
| `0x1c` | 1 | `0xcfb7` |
| `0x1d` | 2 | Absent from the engine list |
| `0x3f` | 3 | `0xcfb7` |

### Limits of the status queries

[COMMUNITY-RE] NVIDIA's [software session controls](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrla0bc.h)
update session metadata. The [subdevice encoder statistics](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gpu.h)
describe session counts, average frame rates and latencies. Neither
interface describes the CFB7 per-picture DMA status record.

[COMMUNITY-RE] The [Video Codec SDK 13.0 programming guide](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html)
describes the Linux synchronous bitstream lock. It reports the picture
type and stream size in bytes. Section 8.16 describes an optional
block statistics capability with quantization and bit counts. A
3440 × 1440 H.264 picture has 19,350 such 16 × 16 blocks. These are
SDK outputs. The SDK's video-memory output prefix is distinct from the
raw `0x718` DMA status record verified below.

## Objects and scheduling

[VERIFIED-HW] Owned-hardware captures across all three GB202 H.264 runs
established the exact RM object hierarchy and allocation parameters used
for `0xcfb7` submission:

| Object | Class | Parent | Verified parameters |
|---|---|---|---|
| GPFIFO channel | `0xca6f` | `hDevice` | `BLACKWELL_CHANNEL_GPFIFO_B`; 4096 GPFIFO entries (`32 KiB`), `flags = 0`, `hContextShare = 0`, `hVASpace = 0`, `hUserdMemory = 0`, `userdOffset = 0`, `engineType = 0` at alloc (one channel allocated per physical NVENC instance 0, 1 and 3). |
| NVENC0 object | `0xcfb7` | `0xca6f` channel 0 | `NULL` (`0`-byte) parameter pointer (defaults to `engineInstance = 0`, paired with engine type `0x1b`). |
| NVENC1 object | `0xcfb7` | `0xca6f` channel 1 | 12-byte `NV_MSENC_ALLOCATION_PARAMETERS`: `[0x0000000c, 0x00000000, 0x00000001]` (`size = 12`, `prohibitMultipleInstances = 0`, `engineInstance = 1`, engine type `0x1c`). |
| NVENC3 object | `0xcfb7` | `0xca6f` channel 2 | 12-byte `NV_MSENC_ALLOCATION_PARAMETERS`: `[0x0000000c, 0x00000000, 0x00000003]` (`size = 12`, `prohibitMultipleInstances = 0`, `engineInstance = 3`, engine type `0x3f`; skips absent instance `2`). |
| SW session | `0xa0bc` | `hSubdevice` | `NVA0BC_NVENC_SW_SESSION`: `[codec = 0 (H.264), width (0x0100 or 0x0d70), height (0x0100 or 0x05a0), version = 1, hSysMem, ...]`. |

[COMMUNITY-RE] The [570.144 allocation interface](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/nvos.h)
names the 12-byte encoder parameter block `NV_MSENC_ALLOCATION_PARAMETERS`
and [610.57.04](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/nvos.h)
aliases it for NVENC (`+0x00 size`, `+0x04 prohibitMultipleInstances`,
`+0x08 engineInstance`). Always match `engineInstance` (`0`, `1` or `3`)
with the channel/group engine type (`0x1b`, `0x1c` or `0x3f`).

[COMMUNITY-RE] In NVIDIA 570.144 `gpuGetClassDescriptorList_GB202`, the
GB202 class list includes both Blackwell GPFIFO classes
[A, `0xc96f`](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/clc96f.h)
and [B, `0xca6f`](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/clca6f.h);
physical GB202 encoding uses **`0xca6f`** (`BLACKWELL_CHANNEL_GPFIFO_B`),
matching the consumer GB202 B-revision family (`0xce97`/`0xcec0`/`0xcab5`,
see [GB202 display and compute specification](gb202-display.md)).
In release **570**, [channel allocation](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/alloc/alloc_channel.h)
(`NV_CHANNEL_ALLOC_PARAMS`) gained a trailing `tpcConfigID` (`u32`,
`NV_CHANNEL_ALLOC_PARAMS_V570` in gVisor `nvgpu`), changing its exact
byte size relative to R535/R550. Channel group class `0xa06c`
(`KEPLER_CHANNEL_GROUP_A`) uses `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS`
(`+0x00 hObjectError`, `+0x04 hObjectECCError`, `+0x08 hVASpace`,
`+0x0c engineType`, `+0x10 bIsCallingContextVgpuPlugin`).

[COMMUNITY-RE] Channel bind, scheduling and work-submit doorbell
controls from [ctrla06c.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrla06c.h),
[ctrla06fgpfifo.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrla06f/ctrla06fgpfifo.h)
and [ctrlc36f.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/ctrl/ctrlc36f.h):

| Control ID | Target | Bytes | Payload and meaning |
|---|---|---:|---|
| `0xa06f0104` | `0xca6f` channel | 4 | `NVA06F_CTRL_CMD_BIND`: `u32 engineType` (`0x1b`, `0x1c` or `0x3f`). Group equivalent: `0xa06c0102`. `[VERIFIED-HW]` on bare-metal GSP-RM `570.144.00`. |
| `0xa06f0103` | `0xca6f` channel | **2** (`570.144` GSP-RM) / 3 (`610.57.04` Linux ioctl) | `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE`: on bare-metal GSP-RM `570.144.00`, **EXACTLY 2 bytes** `[bEnable, bSkipSubmit]` = **`[1, 0]`** enable / **`[0, 0]`** disable (`[VERIFIED-HW]`; `0xa06c0101` is also 2 bytes in 570.144, whereas Linux `610.57.04` ioctl captures carried 3 bytes `[bEnable, bSkipSubmit, bSkipEnable]`). |
| `0xc36f0108` | `0xca6f` channel | 4 | `NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN`: Linux CPU-RM ioctl only — returns `0x00000040` (`NV_ERR_INVALID_STATE`) when sent raw to GSP-RM `570.144.00` `[VERIFIED-HW]`. Bare-metal GB202 computes `0x40000000 \| ((runlist_id & 0x3fff) << 16) \| (hw_chid & 0xffff)` directly (see [gb202-gsp.md](gb202-gsp.md#channel-bind-2-byte-scheduling-and-gb202-worksubmittoken--doorbell-contract)). |

### Bare-metal GSP-RM 570.144 channel and Falcon context bring-up

[VERIFIED-HW] On bare-metal GB202 (`10de:2b85`) under signed GSP firmware
`570.144.00`, the following NVENC control-plane and host-FIFO steps passed
directly on silicon without allocating `0xa0bc`:

- Subdevice discovery (`0x20800170` + `0x20800179` + `0x20801112`)
  enumerated the same three encoder instances (`0x1b` -> `inst = 0,
  runlist_id = 5, RM_ENGINE_TYPE = 0x25, engineData[0] = 0xe97b6c00,
  MMU_FAULT_ID = 0x2c`; `0x1c` -> `inst = 1, runlist_id = 6,
  RM_ENGINE_TYPE = 0x26, engineData[0] = 0xe97b6c01, MMU_FAULT_ID = 0x2d`;
  `0x3f` -> `inst = 3, runlist_id = 8, RM_ENGINE_TYPE = 0x28,
  engineData[0] = 0xe97b6c03, MMU_FAULT_ID = 0x2f`).
- `0x208001b0` (`GET_CONSTRUCTED_FALCON_INFO`, 1,284 B) returned 18 Falcons;
  matching `engineData[0]` gave `ctxBufferSize = 0x1000` (4 KiB),
  `ctxAttr = 2`, `addrSpaceList = 3`, and `registerBase = 0x001c8000` /
  `0x001cc000` / `0x001d4000` for `NVENC0` / `NVENC1` / `NVENC3`.
- Direct `0xca6f` allocation (`flags = 0x00200100`, `internalFlags = 0x14`,
  `engineType = 0x1b`, pinned `hw_chid = 1`, SYSMEM
  `instanceMem`/`userdMem`/`ramfcMem`/`mthdbufMem`), `0xa06f0104` bind
  (`0x1b`), 2-byte `0xa06f0103` schedule (`[1, 0]`), **`0x2080012b`
  `PROMOTE_CTX` (560 B, `entryCount = 0`, zeroed 4 KiB `FB[1]` VRAM
  context buffer)**, and 12-byte `0xcfb7` allocation all returned `NV_OK`.
- Promoting the Falcon context completely eliminated Xid 32
  (`PBDMA_HANG_DURING_HTE`): `SET_OBJECT` (`0x20018000, 0x0000cfb7`),
  `0x0204 = 0x00186a00`, and two consecutive `256 × 256` H.264 High-Profile
  CABAC frames (`pic=0` IDR `7,483 B` in **125 us**, `pic=1` P-frame
  `214 B` in **120 us**, doorbell token `0x40050001`) executed with zero
  Xids and zero MMU faults and decoded cleanly under `ffmpeg -err_detect
  explode` with zero errors and zero warnings.
- On teardown, `0x2080012c` (`EVICT_CTX`, 20 B) returned `0x00000040`
  (`NV_ERR_INVALID_STATE`) on direct bare-metal channels; skip/ignore
  `0x2080012c` and rely on `FREE(0xcfb7)` -> `FREE(0xca6f)`.

[COMMUNITY-RE] Verified verbatim from NVIDIA `570.144` `g_sdk-structures.h`
and Linux Nouveau `r570/fifo.c`, `r535/fifo.c` (`r535_flcn_ctor`,
`r535_flcn_bind`), `uchan.c`, and `r535/nvenc.c`: unlike stateless Copy
Engine (`0xcab5`), **NVENC (`0xcfb7`) is a Falcon engine requiring explicit
context promotion via `0x2080012b`** before submitting `SET_OBJECT` or any
`0xcfb7` method. Required bare-metal `570.144.00` bring-up sequence (exact
wire structs and post-Xid teardown in [gb202-gsp.md](gb202-gsp.md#falcon-engine-context-discovery-and-promotion-0x208001b0-0x2080012b-0x2080012c)):

1. **Query `0x20801112` (`NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE`,
   3,212 B on `hSubdev`)** and match `engineData[2]` against
   **`RM_ENGINE_TYPE_NVENC0..3` = `0x25, 0x26, 0x27, 0x28`** (not
   `NV2080_ENGINE_TYPE` `0x1b`/`0x1c`/`0x3f`, which collide with
   `RM_ENGINE_TYPE_COPY18/19` and `OFA1` in R570 — see the translation table
   in [gb202-gsp.md](gb202-gsp.md#engine-discovery-0x20800170-0x20801112-grce-filter-and-copy-engine-ids-570144)).
   Record `runlist_id = engineData[3]` (`5`/`6`/`8`) and
   **`engDesc = engineData[0]`** (`ENGINE_INFO_TYPE_ENG_DESC = 0`;
   `engineData[4]` is `MMU_FAULT_ID`, not `ENG_DESC`).
2. **Query `0x208001b0` (`NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO`,
   1,284 B on `hSubdev`)** and find the entry with
   `constructedFalconsTable[i].engDesc == engDesc` to read
   **`ctxBufferSize`** (`+0x08` within the 20-byte entry; `0x1000` on GB202).
3. **Allocate and map the Falcon context buffer:** Allocate a zeroed
   `ctxBufferSize`-byte buffer in **`FB[1]` VRAM** (4 KiB-aligned, strictly
   above GOP scanout), map it into the channel's `NV_MMU_VER3` GPU VASpace
   at 4 KiB-aligned GPU VA `ctx_gpu_va` (`vram_phys | 0x81`), and flush the
   MMU TLB via BAR0 `0x00b830a0..0x00b830b0`.
4. **Allocate, bind, and schedule the direct `0xca6f` channel:**
   `GSP_RM_ALLOC` (`0xca6f`, `hParent = hDevice`, `flags = 0x00200100`,
   `internalFlags = 0x14`, `engineType = 0x1b`/`0x1c`/`0x3f`, pinned
   `hw_chid = 1`; SYSMEM `instanceMem`/`userdMem`/`ramfcMem`/`mthdbufMem`
   verified on silicon, no `0xa06c` TSG or `0x9067` ctxshare needed) ->
   `0xa06f0104` (`BIND`, 4 B `NV2080_ENGINE_TYPE`) -> `0xa06f0103`
   (`GPFIFO_SCHEDULE`, **2 bytes `[1, 0]`**).
5. **Promote the Falcon context — `0x2080012b`
   (`NV2080_CTRL_CMD_GPU_PROMOTE_CTX`, 560 B on `hSubdev`):** Populate
   `engineType = NV2080_ENGINE_TYPE_NVENCn` (`0x1b`/`0x1c`/`0x3f`),
   `hClient = hChanClient = hRoot`, `ChID = hw_chid`, `hObject = hChannel`,
   `hVirtMemory = 0`, `virtAddress = ctx_gpu_va`, `size = ctxBufferSize`,
   **`entryCount = 0`**, and zeroed `promoteEntry[16]`.
6. **Allocate `0xcfb7` (`hParent = hChannel`):** Pass the explicit 12-byte
   `NV_MSENC_ALLOCATION_PARAMETERS` (`size = 12`,
   `prohibitMultipleInstances = 0`, `engineInstance = inst`, per
   `r535_nvenc_alloc`).
7. **Submit `SET_OBJECT` + init word on subchannel `4`:** Push
   `[0x20018000, 0x0000cfb7]` followed by `[0x20018081, 0x00186a00]`, ring
   BAR0 `0x00bb0090` with `0x40000000 | ((runlist_id & 0x3fff) << 16) |
   hw_chid`, and on teardown keep `ctx_gpu_va` mapped until **after**
   `FREE(0xcfb7)` -> `FREE(0xca6f)` completes (following the post-Xid
   teardown protocol in
   [gb202-gsp.md](gb202-gsp.md#post-xid--post-rc-0x1004-cooperative-teardown-protocol)
   if an RC event occurs).

[VERIFIED-HW] Immediately after channel setup, every NVENC `0xca6f`
channel executes a 4-word initialization pushbuffer segment on
**subchannel 4**:

| Header (`u32`) | Subch / mode / cnt | Method | Value (`u32`) | Meaning |
|---|---|---|---|---|
| `0x20018000` | `subc=4, mode=1 (INC), cnt=1` | `0x0000` | `0x0000cfb7` | `SET_OBJECT` — binds `0xcfb7` to subchannel 4. |
| `0x20018081` | `subc=4, mode=1 (INC), cnt=1` | `0x0204` | `0x00186a00` | Channel init word (`1,600,000`, emitted once on every NVENC channel). |

[VERIFIED-HW] Across the two-frame captures, `pic=0` (IDR) executed on
`NVENC0` while `pic=1` (P-frame) executed on `NVENC1` (in the QP 23
runs) or `NVENC3` (in the QP 30 run), sharing reconstructed NV12
references, colocated motion buffers, scratch history and persistent RC
state across channels synchronized via GPFIFO host semaphore acquires.
A single-stream bare-metal encoder may submit all frames sequentially to
one `0xcfb7` channel (`NVENC0`, engine `0x1b`).

[COMMUNITY-RE] Class `0xa0bc` ([cla0bc.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/610.57.04/src/common/sdk/nvidia/inc/class/cla0bc.h))
is an independent software telemetry/accounting object in
`open-gpu-kernel-modules` (`nvencsession.c` / `nvencsessionctrl.c`),
updated via `NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO` for NVML
statistics; the host `0xcfb7` allocation path does not require `0xa0bc`
as a parent. [PROVISIONAL] Confirm on bare-metal GSP-RM 570.144 whether
GSP firmware imposes any hidden gate on `0xcfb7` execution when `0xa0bc`
is omitted.

## FIFO and command recognition

[VERIFIED-HW] Physical `0xca6f` GPFIFO entries match the 8-byte
Blackwell channel layout:

- Extended-base entry (`GP[0]`): `lo = 0x00000000`, `hi = 0x00000004`
  (opcode 4, extended base 0).
- Pushbuffer segment entry:
  `lo = (gpu_va & 0xffff_fffc) as u32` (address bits `[31:2]` in place,
  bit 0 = conditional fetch),
  `hi = (((gpu_va >> 32) & 0xff) as u32) | ((len_words as u32) << 10)`
  (address bits `[39:32]` in `[7:0]`, subroutine level in bit 9, 32-bit
  word count in `[30:10]`, sync in bit 31). Example observed on silicon:
  `lo = 0x20080004, hi = 0x00001001` fetches `4` words from
  `0x1_2008_0004`.

[COMMUNITY-RE] See the [GPFIFO field reference](https://github.com/maxime-peim/libcuda-research/blob/main/docs/gpfifo_pushbuffer_reference.md)
and [host pushbuffer format](https://raw.githubusercontent.com/NVIDIA/open-gpu-doc/master/manuals/turing/tu104/dev_ram.ref.txt)
for full GPFIFO and USERD fields (`GP_PUT` at USERD `+0x8c`).

[VERIFIED-HW] Pushbuffer method headers observed on `0xca6f` subchannel
4 use standard host encoding:
`header = (mode << 29) | (cnt << 16) | (subc << 13) | (mthd_byte_offset >> 2)`:

- `mode = 1` (incrementing): `0x20018xxx` (`cnt = 1`), `0x20028xxx`
  (`cnt = 2`), `0x20058xxx` (`cnt = 5`, e.g. `0x20058017` for 5-word
  host GPFIFO semaphore acquire at `mthd 0x005c`:
  `[va_lo, va_hi, payload_lo, payload_hi, flags = 0x00001000]`).
- `mode = 3` (non-incrementing / fixed): **`0x60028xxx`** (`cnt = 2`)
  used for **every** `0xcfb7` 64-bit GPU VA address method below.

## CFB7 H.264 pushbuffer method protocol

[COMMUNITY-RE] NVIDIA's public `open-gpu-doc` (`classes/video/`)
publishes NVENC method headers only through `clc9b7.h` (Ada, NVENC 8.2)
and `nvenc_drv.h`. Inside `open-gpu-kernel-modules`, `clcfb7.h` declares
only the class constant `0x0000cfb7` (`0xcbb7` is absent from GB202).
All method encodings, offsets and values below are directly observed on
physical GB202 (`10de:2b85`).

### Critical Blackwell delta: 2-word non-incrementing GPU VA methods

[VERIFIED-HW] Unlike `0xc9b7` (which passed a single 32-bit `va >> 8`
word), **every GPU VA buffer method on `0xcfb7`** (`0x0400`, `0x0440`,
`0x070c`, `0x0710`, `0x0718`, `0x071c`, `0x0720`, `0x0724`, `0x0728`,
`0x072c`, `0x0730`, `0x0734`, `0x0738`, `0x073c`, `0x0740`, `0x0744`,
`0x074c`) **must be submitted as a 2-word non-incrementing (`mode = 3`,
`cnt = 2`, `HDR = 0x60028xxx` on subchannel 4) pair**:

- **Word 0:** `((gpu_va >> 8) & 0xffff_ffff) as u32` (GPU VA bits
  `[39:8]`, 256-byte aligned).
- **Word 1:** `(gpu_va >> 40) as u32` (GPU VA upper bits `[63:40]`,
  observed `0x00000000` for VAs below 1 TiB).

Example observed on silicon: GPU VA `0x1_2003_4000` (`SETUP`) is
emitted to method `0x0710` with header `0x600281c4`, word 0 =
`0x01200340` (`0x01200340 << 8 = 0x1_2003_4000`), word 1 =
`0x00000000`.

### Verified CFB7 method table and submission order

[VERIFIED-HW] Complete subchannel-4 method map observed across IDR
(`pic=0`) and P-frame (`pic=1`) submissions on GB202:

| Method offset | PB header (`subc=4`) | Words / mode | Frames | Observed value / semantics |
|---|---|---|---:|---|
| `0x0000` | `0x20018000` | 1w INC | init | `0x0000cfb7` (`SET_OBJECT`). |
| `0x0204` | `0x20018081` | 1w INC | init | `0x00186a00` (channel init parameter). |
| `0x0200` | `0x20018080` | 1w INC | all | `0x00000001` (`APP_ID = 1`, H.264). |
| `0x0700` | `0x200181c0` | 1w INC | all | `0x00001303` (`CONTROL`: `[3:0]=3` H.264, bit 8 = force recon write, bit 9 = force coloc write, bit 12 `0x1000` set, `[31:24]=0` constant QP). |
| `0x0704` | `0x200181c1` | 1w INC | all | `pic_idx` (`0` for IDR, `1` for P-frame). |
| `0x0710` | `0x600281c4` | 2w NONINC | all | Picture setup + control arrays VA (CPU-visible, `0x9000` B). |
| `0x0720` | `0x600281c8` | 2w NONINC | all | Scratch history buffer VA (VRAM). |
| `0x0728` | `0x600281ca` | 2w NONINC | P only | Colocated motion data input VA (previous frame's `0x072c`). |
| `0x072c` | `0x600281cb` | 2w NONINC | all | Colocated motion data output VA (slot `pic_idx * stride`). |
| `0x0738` | `0x600281ce` | 2w NONINC | P only | P-frame auxiliary / ME buffer A VA (VRAM). |
| `0x073c` | `0x600281cf` | 2w NONINC | P only | P-frame auxiliary / ME buffer B VA (VRAM). |
| `0x0724` | `0x600281c9` | 2w NONINC | all | Persistent RC state VA (CPU-visible, `0x3000` B, shared across frames). |
| `0x0730` | `0x600281cc` | 2w NONINC | all | Reconstructed NV12 luma output VA (VRAM). |
| `0x074c` | `0x600281d3` | 2w NONINC | all | Reconstructed NV12 chroma (UV) output VA (VRAM). |
| `0x0718` | `0x600281c6` | 2w NONINC | all | Completion status output VA (CPU-visible, `0x1000` B). |
| `0x071c` | `0x600281c7` | 2w NONINC | all | Raw Annex-B slice bitstream output VA (CPU-visible). |
| `0x0734` | `0x600281cd` | 2w NONINC | all | Input NV12 luma (Y) VA (VRAM). |
| `0x0740` | `0x600281d0` | 2w NONINC | all | Input NV12 chroma U/UV VA (VRAM). |
| `0x0744` | `0x600281d1` | 2w NONINC | all | Input NV12 chroma V/UV VA — programmed **identical to `0x0740`** for semi-planar NV12. |
| `0x070c` | `0x600281c3` | 2w NONINC | all | Auxiliary zeroed buffer VA (CPU-visible; size `setup[+0x1d4] << 4`). |
| `0x0400 + 4i` | `0x60028100` (`i=0`) | 2w NONINC | P only | Reference slot `i` luma VA (previous pic's `0x0730`). |
| `0x0440 + 4i` | `0x60028110` (`i=0`) | 2w NONINC | P only | Reference slot `i` chroma VA (previous pic's `0x074c`). |
| `0x0300` | `0x200180c0` | 1w INC | all | `0x00000000` (`EXECUTE`; triggers encode with inline notification disabled). |
| `0x0240` | `0x20018090` / `0x20028090` | 1w/2w INC | all | Engine semaphore byte-address high bits `[39:32]` (NOT shifted by 8; e.g. `0x00000001`). |
| `0x0244` | `0x20018091` | 1w INC | all | Engine semaphore byte-address low bits `[31:0]`. |
| `0x0248` | `0x20018092` | 1w INC | all | Engine semaphore 32-bit release payload. |
| `0x0304` | `0x200180c1` | 1w INC | all | Engine semaphore operation: `0x00000000` = 32-bit release; `0x00000001` = 16-byte release with GPU timestamp; `0x00030000` = trailing flush/barrier (bits `[17:16] = 3`) emitted after the final completion release. |

[VERIFIED-HW] Minimal per-frame submission sequence observed on silicon:
1. Emit `0x0200 = 1`, `0x0700 = 0x00001303`, `0x0704 = pic_idx`.
2. Emit the 2-word non-incrementing VA pairs in order: `0x0710`,
   `0x0720`, (on P-frames: `0x0728`), `0x072c`, (on P-frames: `0x0738`,
   `0x073c`), `0x0724`, `0x0730`, `0x074c`, `0x0718`, `0x071c`, `0x0734`,
   `0x0740`, `0x0744`, `0x070c`, (on P-frames: `0x0400`, `0x0440`).
3. Emit `0x0300 = 0x00000000` (`EXECUTE`).
4. Emit post-execute completion semaphore release (`0x0240`, `0x0244`,
   `0x0248`, `0x0304 = 0x00000000`) followed by the trailing barrier
   `0x0304 = 0x00030000`. Wait for the CPU-visible semaphore word to
   reach the released payload before reading `0x0718` (status) and
   `0x071c` (bitstream).

## Observed buffer sizes and NV12 block-linear geometry

[VERIFIED-HW] Exact buffer sizes observed across `256 × 256` and
`3440 × 1440` runs on GB202 (all buffer VAs 256-byte aligned):

| Method | Role | `256 × 256` bytes | `3440 × 1440` bytes | Memory / notes |
|---|---|---:|---:|---|
| `0x0710` | Setup + control arrays | `0x9000` (36 KiB) | `0x9000` (36 KiB) | CPU-visible; 1 per in-flight frame. |
| `0x0718` | Completion status | `0x1000` (4 KiB) | `0x1000` (4 KiB) | CPU-visible; 1 per in-flight frame. |
| `0x0724` | Persistent RC state | `0x3000` (12 KiB) | `0x3000` (12 KiB) | CPU-visible; shared across frames. |
| `0x070c` | Aux zeroed buffer | `0x2000` (8 KiB) | `0x7000` (28 KiB) | CPU-visible; all zeros observed; `setup[+0x1d4] << 4`. |
| `0x0720` | Scratch history | `0x20000` (128 KiB) | `0x150000` (1,344 KiB) | VRAM; `setup[+0x19c] << 4` = `0x18000` / `0x143000`. |
| `0x0728`/`0x072c` | Coloc motion pool | `0x50000` (stride `0x4800`) | `0x800000` (stride `0x13be00`) | VRAM; `pic=0` writes `+0`, `pic=1` reads `+0` and writes `+stride`. |
| `0x0738`, `0x073c` | P-frame aux buffers (×2) | `0x10000` each (64 KiB) | `0x140000` each (1,280 KiB) | VRAM; emitted on P-frames only. |
| `0x0734`/`0x0740`/`0x0744` | Input NV12 (Y + UV) | `0x18000` (UV `+0x10000`) | `0x72c000` (UV `+0x4bf000`) | VRAM (`PTE KIND = 0x6`); block-linear `block_height = 2` (2 GOBs = 16 rows). |
| `0x0730`/`0x074c` | Recon NV12 (per DPB slot) | `0x18000` (UV `+0x10000`) | `0x72c000` (UV `+0x4bf000`) | VRAM (`PTE KIND = 0x6`); block-linear `block_height = 2` (2 GOBs = 16 rows). |
| `0x071c` | Bitstream output | `0x1a000` (104 KiB) | `0x739000` (7,573,504 B) | CPU-visible; exact match to `setup[+0x1a0]`. |

[VERIFIED-HW] All observed reference, input and reconstructed NV12
surfaces use **block-linear semi-planar NV12** with
`surface[+28] = 0x00000002`, which encodes **2 GOBs per block (`16` rows
per block, `y_log2 = 1`)**, 64-byte GOB width, 512 bytes per 64 B × 8-row
GOB, and **1,024 bytes per 64 B × 16-row block**.

[COMMUNITY-RE] Exact `nvenc_h264_surface_cfg_s` word at `surface[+28]`
(`setup[+0x0020]` ref, `setup[+0x0040]` input, `setup[+0x0060]` recon,
verified verbatim in NVIDIA `nvenc_drv.h`):

| Bits | Field | Meaning |
|---|---|---|
| `6:0` | `block_height` | **Linear GOB count per block** (NOT `log2`!): **`2`** = **2 GOBs = 16 rows per block** (`y_log2 = 1`, matching `NVCAB5_SET_DST_BLOCK_SIZE_HEIGHT_TWO_GOBS = 0x1`, Mesa NIL `IMAGE_USAGE_VIDEO_BIT` `y_log2 = 1`, and physical GB202 `570.144.00` silicon `[VERIFIED-HW]`). |
| `7:7` | `tiled_16x16` | `0` = block-linear; `1` = legacy 16×16 tiled (deprecated on Blackwell). |
| `9:8` | `memory_mode` | `0` = semi-planar NV12, `1` = planar. |
| `10:10` | `nv21_enable` | `0` = NV12 (`UV`), `1` = NV21 (`VU`). |
| `12:11` | `input_bl_mode` | `0` = GPU BL (simulation/cmod selector; keep `0` on hardware). |
| `31:13` | `reserved` | `0`. |

There is **no pitch-linear input flag** in `nvenc_h264_surface_cfg_s`
(`nvenc_drv.h` limits NVENC surfaces to block-linear or legacy tiled
16×16). Always supply block-linear NV12 to `0xcfb7`.

- **Pitch:** `align_up(width, 64)` -> `256` (`0x0100`) for `256 × 256`,
  **`3456` (`0x0d80`)** for `3440 × 1440` (`54 × 64`). Both luma and
  interleaved UV chroma planes use the same byte pitch.
- **Luma plane size:** `pitch * align_up(height, 16)` (Linux `610.57.04`
  aligned to 32 rows / 64 KiB page boundaries): `256 * 256 = 0x10000`
  (`256 × 256`), `3456 * 1440 = 4,976,640 = 0x4bf000` (`3440 × 1440`).
  Dividing by 512 bytes (`>> 9`) yields `0x0080` and `0x25f8`, matching
  `setup[+0x0034]` verbatim.
- **Chroma (UV) plane size:** `pitch * align_up(height / 2, 16)` (padded to
  32 rows = 736 in Linux `610.57.04`): `256 * 128 = 0x8000` (`256 × 256`),
  `3456 * 736 = 2,543,616 = 0x26d000` (`3440 × 1440`). Dividing by 512 bytes
  (`>> 9`) yields `0x0040` and `0x1368`, matching `setup[+0x003c]` verbatim.
- **Total NV12 surface bytes:** `luma + chroma` = `0x18000` (`256 × 256`)
  and **`0x72c000`** (`0x4bf000 + 0x26d000`, `3440 × 1440`). Chroma
  starts at offset `+0x10000` / **`+0x4bf000`** (256-byte aligned). In
  the observed Linux runs, luma and chroma VAs were mapped in separate
  GPU VA windows of the `0x72c000` surface with chroma at `+0x4bf000`,
  and both `0x0740` and `0x0744` carried the exact same UV base VA.

### GB202 `NV_MMU_VER3` `PTE KIND`, Blackwell GOB layouts, and `0xcab5` upload

[COMMUNITY-RE] Verified verbatim from `gh100/dev_mmu.h`, Linux DRM
`drm_fourcc.h` (`DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D` GB20x sector
layouts), Mesa NIL (`tiling.rs`, `copy.rs`, `image.rs`, `modifiers.rs`),
and `clcab5.h` + `nvk_cmd_copy.c`:

1. **Mandatory `NV_MMU_VER3` `PTE KIND = 0x6` (`NV_MMU_PTE_KIND_GENERIC_MEMORY`):**
   * `NV_MMU_VER3_PTE_KIND` occupies PTE bits `11:8`. All uncompressed
     block-linear VRAM surfaces on GB202 (NV12 input Y/UV and DPB recon)
     must be mapped with **`KIND = 0x6`** -> **`vram_phys | 0x681`**
     (cached RW) rather than `KIND = 0x0` (`NV_MMU_PTE_KIND_PITCH`,
     `vram_phys | 0x081`). Mapping block-linear video surfaces with
     `KIND = 0x0` bypasses GB202's L2/FB swizzle path and produces
     intra-GOB sector mismatches (`[VERIFIED-HW]` on bare-metal `570.144.00`,
     where `KIND = 0x0` exhibited a 4-byte interleave residual on `y = 4..7`).
   * GB202 uses the same PTE kind (`0x6`) for 8 bpp, 16 bpp, and 32 bpp
     surfaces; per-bpp sector layout is selected by the engine/DMA unit.
2. **Exact GB202 512-byte (`64 B × 8 rows`) GOB sector layouts:**
   Starting with **GB20x (Blackwell 2)**, NVIDIA split 8 bpp and 16 bpp
   surfaces away from Turing's desktop `16B×2` sector grid (`drm_fourcc.h`
   `sector_layout = 2` and `3`). Within a single 512-byte GOB (`x in 0..64`,
   `y in 0..8`):
   * **`TuringColor2D` (`sector_layout = 1`, pre-GB20x all bpp & GB20x 32+ bpp; `0xcab5` `KIND_BPP = BL_32 = 0`):** `16 B × 2` sectors in a `4 × 4` grid:
     `gob_off(x, y) = ((x & 32) << 3) | ((y & 4) << 5) | ((x & 16) << 2) | ((y & 3) << 4) | (x & 15)`
   * **`Blackwell8Bit` (`sector_layout = 2`, GB20x 8 bpp = NV12 Y luma `R8`; `0xcab5` `KIND_BPP = BL_8 = 1`):** `8 B × 4` sectors in a `2 × 8` grid (eight vertical `8 B × 8-row` 64-byte strips):
     `gob_off(x, y) = ((x & 56) << 3) | ((y & 7) << 3) | (x & 7)`
   * **`Blackwell16Bit` (`sector_layout = 3`, GB20x 16 bpp = NV12 UV chroma `R8G8`; `0xcab5` `KIND_BPP = BL_16 = 2`):** `16 B × 2` sectors in a `4 × 4` grid (four vertical `16 B × 8-row` 128-byte strips; `(x & 16)` and `(y & 4)` swapped vs `TuringColor2D`):
     `gob_off(x, y) = ((x & 48) << 3) | ((y & 7) << 4) | (x & 15)`
   * **2D block-linear plane offset for `block_height = 2` GOBs (`y_log2 = 1`, 16 rows / 1,024 B per block):**
     `blocks_per_row = pitch_bytes / 64`, `block_idx = (y >> 4) * blocks_per_row + (x >> 6)`, `gob_in_block = (y >> 3) & 1`, `byte_off = block_idx * 1024 + gob_in_block * 512 + gob_off(x & 63, y & 7)`.
3. **Hardware `0xcab5` (`BLACKWELL_DMA_COPY_B`) pitch-to-blocklinear upload (preferred over CPU swizzle):**
   Use Copy Engine `0xcab5` (full method table in
   [gb202-gsp.md](gb202-gsp.md#gpfifo-entries-pushbuffer-headers-and-blackwell-ce-0xcab5-pushbuffer-methods))
   to upload pitch-linear Y and UV into **`PTE KIND = 0x6` (`vram_phys | 0x681`)**
   VRAM so both the intra-GOB sector layout and GB202 L2/FB DRAM swizzle
   match hardware verbatim:
   * `0x0400/0x0404` `OFFSET_IN_UPPER/LOWER`: pitch-linear source plane VA; `0x0410` `PITCH_IN`: source stride in bytes.
   * `0x0408/0x040c` `OFFSET_OUT_UPPER/LOWER`: `KIND = 0x6` destination plane VA (`+0` for Y, `+0x10000`/`+0x4bf000` for UV); `0x0414` `PITCH_OUT`: `dst_pitch` (`align_up(width, 64)`).
   * `0x0418` `LINE_LENGTH_IN`: copy width in bytes (`256` or `3440`/`3456`); `0x041c` `LINE_COUNT`: plane height in rows (`256`/`128` or `1440`/`720`).
   * **`0x070c` `SET_DST_BLOCK_SIZE`:** `WIDTH = 0`, **`HEIGHT = 1` (`TWO_GOBS`, `y_log2 = 1`, 16 rows)**, `DEPTH = 0`, **`GOB_HEIGHT = 1` (`FERMI_8`)**, **`KIND_BPP`** (`17:16`):
     * `BL_8 (1)` = **`0x0001_1010`** (8-bit Y luma)
     * `BL_16 (2)` = **`0x0002_1010`** (16-bit UV chroma)
     * `BL_32 (0)` = **`0x0000_1010`** (`TuringColor2D`, 32+ bpp / legacy video fallback)
   * `0x0710` `SET_DST_WIDTH` = `dst_pitch` (`256` or `3456`), `0x0714` `SET_DST_HEIGHT` = `align_up(plane_height, 16)` (`256`/`128` or `1440`/`720` or `736`), `0x0718` `SET_DST_DEPTH` = `1`, `0x071c` `SET_DST_LAYER` = `0`, `0x074c` `DST_ORIGIN_X` = `0`, `0x0750` `DST_ORIGIN_Y` = `0`.
   * **`0x0300` `LAUNCH_DMA`:** **`0x0000_0286`** (`NON_PIPELINED | FLUSH | SRC=PITCH | DST=BLOCKLINEAR | MULTI_LINE=1`; or **`0x0000_028e`** with CE 1-word semaphore release).
   * [PROVISIONAL] Verify on physical GB202 silicon whether `0xcfb7` reads
     `KIND = 0x6` NV12 planes with GB202 native per-bpp layouts
     (`Y = BL_8` `0x0001_1010`, `UV = BL_16` `0x0002_1010`, consistent with
     Linux `610.57.04` mapping Y and UV in distinct GPU VA windows) or
     legacy `TuringColor2D` (`BL_32` `0x0000_1010` for both planes). For
     Milestone 4 SM120 `0xcec0` BGRA -> NV12, either write pitch NV12 and
     convert with `0xcab5` or write directly into `KIND = 0x6` VRAM using
     the silicon-confirmed `KIND_BPP` layout.

## Buffer sizes by resolution

[VERIFIED-HW] Sizes the setup header of one H.264 session declares, at 16
picture sizes on GB202 under Linux RM 610.57.04 (CQP, two reference
pictures, no B pictures). `W` and `H` are the width and height in 16 × 16
blocks, rounded up.

| Picture | `W` × `H` | Scratch (`+0x19c`) | Motion stride | Zeroed aux (`+0x1d4`) | Bitstream (`+0x1a0`) |
|---|---|---:|---:|---:|---:|
| 256 × 256 | 16 × 16 | `0x18000` | `0x4800` | `0x2000` | `0x1a000` |
| 640 × 360 | 40 × 23 | `0x3c000` | `0x10400` | `0x3000` | `0x59000` |
| 1000 × 700 | 63 × 44 | `0x5f000` | `0x2d600` | `0x4000` | `0x10a000` |
| 1024 × 768 | 64 × 48 | `0x60000` | `0x32000` | `0x4000` | `0x127000` |
| 1280 × 720 | 80 × 45 | `0x78000` | `0x3e800` | `0x4000` | `0x159000` |
| 1366 × 768 | 86 × 48 | `0x81000` | `0x43400` | `0x4000` | `0x18c000` |
| 1440 × 900 | 90 × 57 | `0x87000` | `0x57400` | `0x5000` | `0x1eb000` |
| 1600 × 900 | 100 × 57 | `0x96000` | `0x60e00` | `0x5000` | `0x222000` |
| 1920 × 1080 | 120 × 68 | `0xb4000` | `0x83400` | `0x6000` | `0x30c000` |
| 1920 × 1200 | 120 × 75 | `0xb4000` | `0x92400` | `0x6000` | `0x35d000` |
| 2000 × 1300 | 125 × 82 | `0xbc000` | `0xa8000` | `0x7000` | `0x3d4000` |
| 2560 × 1440 | 160 × 90 | `0xf0000` | `0xeb000` | `0x7000` | `0x560000` |
| 2560 × 1600 | 160 × 100 | `0xf0000` | `0xff000` | `0x8000` | `0x5f9000` |
| 3440 × 1440 | 215 × 90 | `0x143000` | `0x13be00` | `0x7000` | `0x739000` |
| 3840 × 2160 | 240 × 135 | `0x168000` | `0x205800` | `0xa000` | `0xc16000` |
| 4096 × 2304 | 256 × 144 | `0x180000` | `0x248000` | `0xa000` | `0xdc0000` |

[VERIFIED-HW] These formulas give every number of the table:

- scratch: `align_up(6144 * W, 4096)`
- motion stride: `align_up(64 * W * (align_up(H, 4) + 2), 512)`
- zeroed aux: `align_up(256 * H, 4096) + 4096`
- bitstream: `align_up(391 * W * H, 4096) + 4096`

[PROVISIONAL] `0x0738` and `0x073c` declare no size. One motion stride
rounded up to 64 KiB fits under the spacing Linux leaves after each buffer
at all 16 sizes; the exact need is unknown.

The surfaces follow [the geometry above](#observed-buffer-sizes-and-nv12-block-linear-geometry)
with a height rounded up to 16 rows.

### Setup words that follow the size and the rate

[VERIFIED-HW] `fps` is the configured frame rate, `mbs = W * H`.

| Offset | Value |
|---|---|
| `+0x0004`, `+0x0044` | width and height minus one, of whole 16 × 16 blocks |
| `+0x0024` | width and height minus one of the picture itself: the encoder repeats its last column and row into the rest of the block |
| `+0x0088` | `fps << 8` |
| `+0x00a0`, `+0x00a4` | pictures per IDR period, and that minus one |
| `+0x00ac` | `max(2_000_000 / fps / mbs, 1)` |
| `+0x00b0` | `2_000_000 / fps / mbs`, which may be zero |
| `+0x0200` | `0x80000000` plus `225 * (mbs / 4)` held to `202500..=1464843` |

The level in byte 1 of `+0x0064` and in the SPS is the lowest of H.264
table A-1 that holds the picture's size and its blocks per second. At 3440 ×
1440 that is 5.2 (`0x34`) at 60 fps, 6.0 (`0x3c`) at 120 and 6.1 (`0x3d`) at
240. [PROVISIONAL] `+0x0200` at a fixed `0x80031704` encodes every size too.

### Changing the size or the rate

A session can be set up again for another size or rate on the same
channel, object and buffers, when these hold the largest picture. The order
that matters:

1. Wait for the completion semaphore of every submitted picture. The engine
   still reads its input, references and setup until then.
2. Start the picture count, the reference slots and the frame number again.
   The next picture is an IDR with a new SPS and PPS.
3. Write the setup header for the new size before that picture.

Buffers of the largest size save remapping: a live PTE never changes its
`KIND`.

## Picture setup (`0x710`) and control arrays

[VERIFIED-HW] The `0x9000`-byte setup buffer begins on a 256-byte
boundary with signature word **`0xcfb70006`** at `+0x0000` (class
`0xcfb7`, version `0x00`, revision `0x06` — replacing `0xc9b70006`).
All fixed header offsets match the `0xc9b7` H.264 layout through
`+0x01a8`, with additional Blackwell fields through `+0x0208` and five
control-array directories at `+0x3000`, `+0x3c00`, `+0x4400`, `+0x5000`
and `+0x7000`.

### Fixed picture setup header (`+0x0000..+0x020f`)

[VERIFIED-HW] Every non-zero 32-bit little-endian word observed across
`256 × 256` (QP 23, QP 30) and `3440 × 1440` (QP 23) for IDR (`pic=0`)
and P-frame (`pic=1`):

| Offset | `256 × 256` (QP 23 / 30) | `3440 × 1440` (QP 23) | Role / verified delta |
|---|---|---|---|
| `+0x0000` | `0xcfb70006` | `0xcfb70006` | Signature (`class=0xcfb7, ver=0x00, rev=0x06`). |
| `+0x0004` | `0x00ff00ff` | `0x059f0d6f` | Ref surface: `(h - 1) << 16 \| (w - 1)`. |
| `+0x0008` | `0x01000100` | `0x0d800d80` | Ref surface: `(chroma_pitch << 16) \| luma_pitch` (`256` / `3456`). |
| `+0x0020` | `0x00000002` | `0x00000002` | Ref surface `+28`: `block_height = 2` (2 GOBs = 16 rows, `y_log2 = 1`), block-linear, semi-planar NV12. |
| `+0x0024` | `0x00ff00ff` | `0x059f0d6f` | Input surface: `(h - 1) << 16 \| (w - 1)`. |
| `+0x0028` | `0x01000100` | `0x0d800d80` | Input surface: `(chroma_pitch << 16) \| luma_pitch`. |
| `+0x0034` | `0x00000080` | `0x000025f8` | Input surface `+16`: `luma_plane_bytes >> 9` (`0x10000` / `0x4bf000`). |
| `+0x003c` | `0x00000040` | `0x00001368` | Input surface `+24`: `chroma_plane_bytes >> 9` (`0x8000` / `0x26d000`). |
| `+0x0040` | `0x00000002` | `0x00000002` | Input surface `+28`: `block_height = 2` (2 GOBs = 16 rows, `y_log2 = 1`), block-linear, semi-planar NV12. |
| `+0x0044` | `0x00ff00ff` | `0x059f0d6f` | Recon surface: `(h - 1) << 16 \| (w - 1)`. |
| `+0x0048` | `0x01000100` | `0x0d800d80` | Recon surface: `(chroma_pitch << 16) \| luma_pitch`. |
| `+0x0060` | `0x00000002` | `0x00000002` | Recon surface `+28`: `block_height = 2` (2 GOBs = 16 rows, `y_log2 = 1`), block-linear, semi-planar NV12. |
| `+0x0064` | `0x14491564` | `0x14493264` | Seq params: `[7:0]=0x64` (High profile 100), `[15:8]=0x15`/`0x32` (level 2.1 / 5.0), `[31:16]=0x1449`. |
| `+0x0068` | `0x00000500` | `0x00000500` | Pic params (CABAC + 8×8 transform flags). |
| `+0x006c` | `0x000000c0` | `0x000000c0` | Pic params word 1. |
| `+0x0070` | **`0x121e1722`** (QP 23) / **`0x18271e22`** (QP 30) | **`0x121e1722`** (QP 23) | **ONLY word that changes between QP 23 and QP 30:** LE bytes `[0]=0x22`, `[1]=P_QP (23/30)`, `[2]=B_QP (30/39)`, `[3]=I_QP (18/24)`. |
| `+0x0074` | `0x33000000` | `0x33000000` | RC max QP (`0x33 = 51`). |
| `+0x0078` | `0x03063333` | `0x03063333` | RC min/max QP bounds. |
| `+0x007c..+0x0088` | `0x100, 0x100, 0x100, 0x1e00` | `0x100, 0x100, 0x100, 0x1e00` | Constant-QP RC scaling defaults. |
| `+0x008c, +0x0090, +0x0098` | `0x003d0900` | `0x003d0900` | `4,000,000` (RC nominal rate constant). |
| `+0x0094` | `0x001e8480` (IDR) / `0x001e4880` (P) | `0x001e8480` (IDR) / `0x001e4880` (P) | RC word differing between IDR and P (`-0x3c00` on P). |
| `+0x009c` | `0x001e8480` | `0x001e8480` | `2,000,000`. |
| `+0x00a0, +0x00a4` | `0x000000fa`, `0x000000f9` | `0x000000fa`, `0x000000f9` | RC constants (`250`, `249`). |
| `+0x00a8` | `0x0000061a` | `0x00000014` | Resolution-scaled RC budget per MB (`floor(400000 / mb_count)`). |
| `+0x00ac, +0x00b0` | `0x00000104`, `0x00000104` | `0x00000003`, `0x00000003` | Resolution-scaled RC budget per MB (`floor(66666 / mb_count)`). |
| `+0x00b8, +0x00bc` | `0x00010040`, `0x00010100` | `0x00010040`, `0x00010100` | RC flags. |
| `+0x00c8..+0x016f` | See DPB table below | See DPB table below | Picture control / DPB reference table (IDR vs P). |
| `+0x017c` | `0x00000000` (IDR) / `0x00020001` (P) | `0x00000000` (IDR) / `0x00020001` (P) | `[15:0] = frame_num` (`0` / `1`), `[31:16] = poc` (`0` / `2`). |
| `+0x0180` | `0x00000000` | `0x00000000` | `idr_pic_id = 0`. |
| `+0x0188` | `0x00000000` | `0x00000000` | Four count-minus-one bytes (1 entry in each control array). |
| `+0x018c..+0x0198` | `0x5000, 0x3000, 0x3c00, 0x4400` | `0x5000, 0x3000, 0x3c00, 0x4400` | Control array byte offsets: slice (`+0x5000`), ME (`+0x3000`), MD (`+0x3c00`), quant (`+0x4400`). |
| `+0x019c` | `0x00001800` | `0x00014300` | Scratch history size parameter (`value << 4` = `0x18000` / `0x143000`, within `0x20000` / `0x150000` VRAM alloc). |
| `+0x01a0` | `0x0001a000` | `0x00739000` | Bitstream buffer capacity in bytes (exact match to `0x071c` alloc). |
| `+0x01a4` | `0x00000000` | `0x00000000` | Initial bitstream byte write offset (`0`). |
| `+0x01a8` | **`0x0000009c`** (IDR) / **`0x00000090`** (P) | **`0x0000009c`** (IDR) / **`0x00000090`** (P) | Picture type/flags: `[1:0]=0` frame, `[3:2]=3` IDR / `0` P, bit 4 = reference, bit 7 = `1`. |
| `+0x01b4, +0x01b8` | `0x00000100`, `0x00000100` | `0x00000100`, `0x00000100` | Extended scaling words. |
| `+0x01bc` | `0x00007000` | `0x00007000` | Extended control array offset (zeroed in capture). |
| `+0x01c8, +0x01cc` | `0x07000000`, `0x00c80008` | `0x07000000`, `0x00c80008` | Blackwell picture control extensions. |
| `+0x01d4` | `0x00000200` | `0x00000700` | `0x070c` aux buffer size `>> 4` (`0x2000` / `0x7000` B). |
| `+0x01d8` | `0x00000100` | `0x00000100` | Blackwell constant. |
| `+0x0200` | `0x80031704` | `0x80109b45` / `0x80031704` | Observed extended word (bit 31 set; varied across two `3440 × 1440` captures). |
| `+0x0208` | `0x00000999` | `0x00000999` | Observed extended constant. |

### DPB reference table (`+0x00c8..+0x016f`)

[VERIFIED-HW] Exact IDR vs single-reference P-frame words in
`+0x00c8..+0x016f`:

- **IDR (`pic=0`):**
  - `+0x00c8..+0x00d7`: four words of `0xfefefefe` (all 16 L0/L1 ref
    slot indices marked unused = `0xfe`).
  - `+0x00d8..+0x016f`: all zeros.
- **P-frame (`pic=1`, referencing DPB slot 0 = `pic=0`):**
  - `+0x00c8`: `0xfefefe00` (byte 0 = `0x00` selects reference slot 0;
    `+0x00cc..+0x00d7` remain `0xfefefefe`).
  - `+0x00d8`: `0xffffff01`, followed by `+0x00dc..+0x00e7 = 0xffffffff × 3`.
  - `+0x00e8..+0x0167`: eight 16-byte inactive slot records
    (`+0x00e8, +0x00f8, ..., +0x0158`), each `[0xffff0100, 0xffffffff, 0xffffffff, 0xffffffff]`.
  - `+0x0168..+0x016f`: two words of `0xfefefefe`.

### Baseline control arrays (`+0x3000`, `+0x3c00`, `+0x4400`, `+0x5000`) and RC buffer (`0x724`)

[VERIFIED-HW] All four control arrays inside the `0x9000`-byte setup
buffer and the initial `0x3000`-byte persistent RC buffer (`0x0724`)
were **bit-for-bit identical between `256 × 256` and `3440 × 1440`**.
All unlisted words within each region were zero:

- **Slice control (`+0x5000`, 16 bytes):**
  - IDR (`pic=0`): `[0x00900100, 0x00000000, 0x00330000, 0x00000000]`
  - P (`pic=1`): `[0x00b80100, 0x00000000, 0x00330000, 0x00000001]`
- **Motion estimation control (`+0x3000`):**
  - IDR (`pic=0`):
    - `+0x3000`: `0x00074002, 0x0f004001, 0x00fc1ffc, 0x28000000`
    - `+0x3014`: `0xa0000000`
    - `+0x302c`: `0x1c1c0000`, `+0x3030`: `0x0000001c`
  - P (`pic=1`):
    - `+0x3000`: `0x00074002, 0x0f004001, 0x00fc1ffc, 0x29aa26ac`
    - `+0x3014`: `0xa2000000`, `+0x3018`: `0x000001b6`
    - `+0x302c`: `0xff1e0c0c`, `+0x3030`: `0x000c0c1e`, `+0x3034`: `0x00000001`
    - `+0x3038..+0x307f`: six consecutive 12-byte blocks of
      `[0xff0c0c00, 0x00000c0c, 0x00000001]` (ending at `+0x307c = 0x00000001`)
    - `+0x3090`: `0x008c0000, 0x062d565b, 0x46880000`
- **Mode decision control (`+0x3c00`, 64 bytes; identical across IDR/P
  except `+0x3c3c`):**
  - `+0x3c00`: `0x00000000, 0x03ffffff, 0x0800000f, 0xffff0000`
  - `+0x3c10`: `0xffffffff, 0x0002ffff, 0xfffcfffe, 0xfffffffe`
  - `+0x3c20`: `0x00000000, 0x00030020, 0x00000002, 0x00130009`
  - `+0x3c30`: `0xffff0000, 0x3ce2ffff, 0x99080000`,
    `+0x3c3c`: **`0x00000121`** (IDR) / **`0x000001a1`** (P)
- **Quantization / scaling control (`+0x4400`, 148 bytes; identical
  across IDR, P and all resolutions):**
  - `+0x4400`: `0xaaff056b, 0x000fffaa, 0x000f0f0f, 0x00000000`
  - `+0x4410`: `0x036e03ff, 0x02aa0334, 0x0334036e, 0x020002aa`
  - `+0x4420`: `0x02aa0334, 0x019a0200, 0x020002aa, 0x019a019a`
  - `+0x4430`: `0x024a02aa, 0x01c80222, 0x0222024a, 0x015601c8`
  - `+0x4440`: `0x01c80222, 0x01240156, 0x015601c8, 0x01120124`
  - `+0x4450`: `0x015602aa`, followed by eight words of `0x02aa02aa`
    (`+0x4454..+0x4473`) and eight words of `0x01560156`
    (`+0x4474..+0x4493`).
- **Persistent RC state (`0x0724`, `0x3000` bytes):** Initialized with
  two identical blocks at `+0x0000..+0x0057` and `+0x0100..+0x0157`
  (except `+0x004c = 0xfff70007`, which is zero at `+0x014c`):
  - `+0x0000` / `+0x0100`: `0x0061a800, 0x00000000, 0x00000018, 0x0000000c`
  - `+0x0010` / `+0x0110`: `0x00000030, 0x00000018, 0x00000018, 0x00000018`
  - `+0x0020` / `+0x0120`: `0x0000000c, 0x0000000c, 0x0000000c, 0x00000030`
  - `+0x0030` / `+0x0130`: `0x00000030, 0x00000030, 0x00000f90, 0x00000000`
  - `+0x004c`: `0xfff70007` (zero at `+0x014c`)
  - `+0x0050` / `+0x0150`: `0x00000100, 0x0000001a, 0x00000000, 0x00000000`

## Completion status (`0x718`) and Annex-B bitstream (`0x71c`)

[VERIFIED-HW] Upon completion of an encode, `0xcfb7` writes the 128-byte
status record at offset `+0x0000` of the CPU-visible 4 KiB buffer passed
in method `0x0718`. Across all three controlled runs, the captured
completed IDR (`pic=0`) status record matched the output H.264 stream to
the single byte:

| Status offset | `256 × 256` QP 23 | `256 × 256` QP 30 | `3440 × 1440` QP 23 | Verified meaning |
|---|---|---|---|---|
| `+0x00` | `0x00000000` | `0x00000000` | `0x00000000` | Submitted `pic_idx` (`0`). |
| `+0x04` | `0x00000000` | `0x00000000` | `0x00000000` | `nvenc_pic_stat_s` status word: bits `[1:0]` = `error_status` (`0` on Linux `610.57.04`, **`2`** across all bare-metal `570.144.00` encodes `[VERIFIED-HW]`), bits `[31:2]` = **`ucode_error_status`** (**`0`** = no microcode error). |
| `+0x08` | `0x0000c3a8` (`50,088`) | `0x000093a8` (`37,800`) | `0x00171968` (`1,513,832`) | **Total output bit count** (`bytes * 8`). |
| `+0x0c` | `0x0000c388` (`50,056`) | `0x00009388` (`37,768`) | `0x00171948` (`1,513,800`) | Slice payload bit count (`total_bits - 32`, excluding 4-byte Annex-B start code). |
| `+0x10` | `0x00010003` | `0x00010003` | `0x00010003` | `[15:0] = pic_type` (`3` = IDR, `0` = P-frame `[VERIFIED-HW]`), `[31:16] = slice_count` (`1`). |
| `+0x14` | `0x00120000` (`QP 18`) | `0x00180000` (`QP 24`) | `0x00120000` (`QP 18`) | `[15:0] = ave_activity`, `[31:16] = avgQP` (matches I/P QP byte in `setup[+0x0070]`). |
| `+0x1c` | `0x0061a800` | `0x0061a800` | `0x0061a800` | `hrdFullness` RC state word echo (`6,400,000`). |
| `+0x20` | `0x00000000` | `0x00000000` | `0x00000000` | `bitstream_start_pos`: first slice byte offset in `0x071c` buffer (`0`). |
| `+0x24` | `0x00001875` (`6,261`) | `0x00001275` (`4,725`) | `0x0002e32d` (`189,229`) | **Exact encoded slice byte count** (`total_bits / 8`, NOT inclusive last offset — delta vs `0xc9b7` docs!). |
| `+0x28` | `0x00000100` (`256`) | `0x00000100` (`256`) | `0x00004b96` (`19,350`) | **`[15:0] = intra_mb_count`, `[31:16] = inter_mb_count`** (`nvenc_pic_stat_s`; on bare-metal `570.144.00` P-frame `[VERIFIED-HW]`: `0x00c4003c` = `60` intra + `196` inter = **`256`** exact). |
| `+0x2c`, `+0x34` | `0x000388c7` | `0x00037a4a` | `0x004d292d` | `cumulative_intra_cost`, `total_intra_cost` (with `+0x30`/`+0x38` inter costs on P-frames `[VERIFIED-HW]`). |
| `+0x78` | `0x00120000` | `0x00180000` | `0x00120000` | Echo of `avgQP << 16`. |

[COMMUNITY-RE] In NVIDIA `nvenc_drv.h` (`nvenc_pic_stat_s`), status word 1
(`+0x04`) splits into a 2-bit `error_status` field (bits `1:0`) and a
30-bit `ucode_error_status` field (bits `31:2`). Public NVENC reverse
engineering (`switch-frame-tap`) independently observed `error_status = 2`
with `ucode_error_status = 0` (`0x00000002`) routinely on valid, uncorrupted
NVENC frames including official system encoder runs. [VERIFIED-HW] On
bare-metal GB202 `570.144.00` silicon, every hardware encode (both `pic=0`
IDR and `pic=1` P-frame) returned `status[+0x04] == 0x00000002`
(`error_status = 2`, **`ucode_error_status = 0`**) while completing all 256
macroblocks in `120–125 us` and producing valid CABAC streams with zero
decoder warnings. [UNKNOWN] NVIDIA's public `nvenc_drv.h` does not define
the 2-bit `error_status` enum values (`0..3`), so why `570.144.00` emits
`error_status = 2` while Linux `610.57.04` emitted `0` (benign firmware
status flag vs minor RC/setup delta) remains undetermined. Gate bare-metal
completion on **`(status[+0x04] >> 2) == 0` (`ucode_error_status == 0`)**,
`total_bit_count > 0`, and `intra_mb_count + inter_mb_count == expected_mbs`,
logging `status[+0x04] & 3` as diagnostic telemetry.

[VERIFIED-HW] Byte-exact cross-check against the `3440 × 1440` QP 23
stream: `STATUS[+0x24]` reports `0x2e32d = 189,229` bytes for the raw
hardware IDR slice; adding the 75-byte host-prepended Annex-B header
(`40`-byte SPS + `8`-byte PPS + `15`-byte buffering-period SEI +
`12`-byte pic-timing SEI) yields **`189,304` bytes**, matching the exact
largest packet (`189,304` bytes) measured in the 120-frame FFmpeg run
above. (Note: in the Linux capture, the dumped status slot for all three
runs reflected `pic=0`'s completed IDR record due to a 1-page host-mapping
offset between the adjacent 4 KiB status buffers; `pic=1`'s P-frame
status record was not separately captured.)

### Raw hardware bitstream (`0x71c`) and host Annex-B SPS/PPS

[VERIFIED-HW] Hardware `0xcfb7` writes **raw Annex-B slice NALUs ONLY**
starting at byte `0` of the `0x071c` buffer, with **no SPS, PPS or SEI
NALUs**:

- **`pic=0` (IDR slice, NALU type 5):** begins directly with
  `00 00 00 01 65 b8 04 08 ...` (QP 23) or `00 00 00 01 65 b8 04 2f ...`
  (QP 30) at offset `0`.
- **`pic=1` (P-slice, NALU type 1):** begins directly with
  `00 00 00 01 61 e0 39 3f ...` (QP 23) or `00 00 00 01 61 e0 39 11 ...`
  (QP 30) at offset `0`.

[VERIFIED-HW] The host CPU must synthesize and prepend Annex-B SPS and
PPS NALUs ahead of IDR frames. Verified Annex-B SPS and PPS bytes
observed ahead of the exact `0xcfb7` `3440 × 1440` IDR slice (High
profile `0x64`, `215 × 90` macroblocks, `chroma_format_idc = 1`, zero
cropping):

- **PPS (8 bytes, identical across `256 × 256` and `3440 × 1440`):**
  `00 00 00 01 68 eb 8f 2c`
- **SPS for `3440 × 1440` (40 bytes, High profile `0x64`, level 5.0
  `0x32` in the 2-frame capture):**
  `00 00 00 01 67 64 00 32 ac 2b 20 06 b8 16 b6 02 20 00 00 7d 00 00 1d 4c 1c 00 00 0f 42 40 00 0f 42 41 77 94 47 c7 0a 92`
- **Note on H.264 level for 60 fps streaming:** At 60 fps (`120000/1000`
  VUI timing, `1,161,000` macroblocks/s), H.264 Annex A requires level
  **5.2** (`0x34` at 0-indexed SPS byte 7, `level_idc`, and in
  `setup[+0x0064]` byte 1, `0x14493464`), matching the 120-frame 60 fps
  stream verified above.

## Open Unknowns & Active RE Frontier

[UNKNOWN] The core `0xcfb7` H.264 submission, picture setup, control
array, DMA status and bitstream ABI is now verified on physical GB202
under Linux RM 610.57.04. The remaining unknowns for bare-metal
MakepadOS Milestone 3 and Milestone 4 are:

1. **Bare-metal GB202 `KIND = 0x6` (`vram_phys | 0x681`) + `0xcab5`
   pitch-to-blocklinear `KIND_BPP` proof (50+ dB PSNR):** Bare-metal
   `570.144.00` Falcon context promotion (`0x208001b0` + `0x2080012b` without
   `0xa0bc`, SYSMEM channel descriptors) and 2/2 valid H.264 IDR+P encodes
   (`125`/`120 us`) are now `[VERIFIED-HW]`. Remaining silicon proof for
   Milestone 3 is switching NV12 input/recon VRAM PTEs from `KIND = 0x0`
   (`vram_phys | 0x081`) to **`KIND = 0x6` (`vram_phys | 0x681`)** and
   uploading pitch NV12 through `0xcab5` (`SET_DST_BLOCK_SIZE` `HEIGHT = 1`,
   `GOB_HEIGHT = 1`, `LAUNCH_DMA = 0x00000286`), confirming whether `0xcfb7`
   achieves 50+ dB PSNR with native Blackwell per-bpp layouts
   (`Y = BL_8` `0x0001_1010`, `UV = BL_16` `0x0002_1010`) or `TuringColor2D`
   (`BL_32` `0x0000_1010` for both planes).
2. **`0x0718` `error_status` bits `1:0` (`0x2` on `570.144.00` vs `0x0` on
   `610.57.04`):** `ucode_error_status` (bits `31:2`) is `0` on every
   bare-metal encode `[VERIFIED-HW]`; determine whether `error_status = 2`
   clears once NV12 surfaces use `KIND = 0x6` / matching RC setup or is a
   benign `570.144` firmware status flag.
3. **Extended setup fields & buffer pruning:** Establish the exact meaning
   of `setup[+0x0200]` (`0x80031704` vs `0x80109b45`) and verify whether
   `0x070c` / `0x0738` / `0x073c` may be smaller or omitted for
   single-engine constant-QP encoding.
4. **Sustained desktop capture sizing:** Bound worst-case bitstream
   output bytes, per-frame bare-metal encode latency and sustained
   60 fps multi-frame pacing on real `3440 × 1440` desktop scenes.

[PROVISIONAL] Any bare-metal trial requires independent GSP and DMA
ownership, an isolated GPU VA space and bounded allocations disjoint
from the active display framebuffer. Do not recycle setup, input,
reference, status or bitstream buffers while writes may still be
outstanding, including after a timeout. Require a completed post-execute
semaphore release, `(STATUS[+0x04] >> 2) == 0` (`ucode_error_status == 0`),
`intra_mb_count + inter_mb_count == expected_mbs`, bounded `STATUS[+0x24]`
byte count, and an independently decoded H.264 frame before advancing.

## Revision Log

- 2026-12-12 · r1 · Recorded physical engine discovery, the Linux H.264 result and the limits of the earlier C9B7 picture interface.
- 2026-12-12 · r2 · Measured 60 fps synthetic stream headers, size, decode fidelity and short-run throughput.
- 2026-12-12 · r3 · Specified 570.144 GB202 channel/group ABI (`0xc96f`/`0xca6f`, V570 `tpcConfigID`, `0xa06c`, `0xa0bc` independence), confirmed `open-gpu-doc` stops at `clc9b7.h`, clarified NV12 block-linear vs pitch-linear and host SPS/PPS vs HW slice boundaries, and defined the minimal owned-hardware `0xcfb7` delta probe.
- 2026-12-13 · r4 · Promoted `0xcfb7` H.264 submission ABI to `[VERIFIED-HW]` from controlled physical GB202 IDR+P captures (`256 × 256` QP 23/30, `3440 × 1440` QP 23): `0xca6f`/`0xcfb7`/`0xa0bc` allocation and 3-byte `0xa06f0103` schedule, 2-word non-incrementing (`mode=3`, `cnt=2`, `0x60028xxx`) GPU VA method encoding, complete method sequence and buffer sizes, `0xcfb70006` picture setup header + DPB + baseline control arrays (`+0x3000/+0x3c00/+0x4400/+0x5000`) + `0x724` RC init, `gob_height = 2` (`3456` pitch, `+0x4bf000` UV, `0x72c000` total) NV12 geometry, `0x718` status record (`+0x24` exact slice byte count, `+0x28` MB count), and raw Annex-B slice-only `0x71c` output with verified `3440 × 1440` SPS/PPS.
- 2026-12-13 · r5 · Recorded bare-metal GB202 `570.144.00` `[VERIFIED-HW]` NVENC channel milestones (`0x1b`/`0x1c`/`0x3f` -> `runlist_id = 5`/`6`/`8`, `0xca6f` + `0xcfb7` + `0xa06f0104` + 2-byte `0xa06f0103` `[1, 0]` + host `sem_release` completion at `token = 0x40050001` without `0xa0bc`, and Xid 32 `PBDMA_HANG_DURING_HTE` when `SET_OBJECT` ran without Falcon context promotion); updated `0xa06f0103`/`0xc36f0108` table entries for bare-metal `570.144` vs Linux `610.57.04` ioctl deltas; and added the complete 7-step bare-metal `570.144` Falcon context promotion bring-up contract (`0x20801112` `RM_ENGINE_TYPE_NVENC0..3 = 0x25..=0x28` -> `0x208001b0` `ctxBufferSize` -> `FB[1]` VRAM context buffer mapped in `NV_MMU_VER3` -> `0x2080012b` `PROMOTE_CTX` 560 B `entryCount = 0` -> 12-byte `0xcfb7` -> subchannel 4 `SET_OBJECT` + `0x0204`).
- 2026-12-13 · r6 · Promoted bare-metal GB202 `570.144.00` Falcon context promotion (`0x20801112` `engineData[0]` = `ENG_DESC` `0xe97b6c00`/`01`/`03` vs `engineData[4]` = `MMU_FAULT_ID`, `0x208001b0` `ctxBufferSize = 0x1000`, `0x2080012b` eliminating Xid 32, `0x2080012c` returning `0x40` on direct channels) and 2/2 valid H.264 IDR+P encodes (`125`/`120 us` without `0xa0bc`, P-frame `status[+0x28]` `[15:0]=60` intra + `[31:16]=196` inter = 256 MBs) to `[VERIFIED-HW]`; decoded `status[+0x04] == 0x00000002` via `nvenc_pic_stat_s` (`bits 1:0` `error_status = 2`, `bits 31:2` `ucode_error_status = 0`); corrected `setup[+0x20/+0x40/+0x60]` (`nvenc_h264_surface_cfg_s.block_height : 7` is linear GOB count, so `2` = 2 GOBs = 16 rows = `y_log2 = 1`, with no pitch-linear flag); and specified `NV_MMU_VER3` `PTE KIND = 0x6` (`vram_phys | 0x681`), all three GB202 512-byte GOB sector layouts (`TuringColor2D` `BL_32`, `Blackwell8Bit` `BL_8`, `Blackwell16Bit` `BL_16` from `drm_fourcc.h` + Mesa NIL), and the exact `0xcab5` pitch-to-blocklinear DMA upload contract (`0x070c` `0x0001_1010`/`0x0002_1010`/`0x0000_1010`, `LAUNCH_DMA = 0x0000_0286`).
- 2026-12-14 · r7 · Measured the declared buffer sizes and the size and rate dependent setup words at 16 picture sizes and up to 240 fps (Linux RM 610.57.04), with formulas that give all of them, and the order for changing a session's size or rate.
