---
doc_id: nvidia.gb202-display
platform: nvidia
last_verified: 2026-12-16
revision: 10
confidence: COMMUNITY-RE
upstream_baseline: "MIT NVIDIA open-gpu-kernel-modules 570.144 (ctrl0073*.h, ctrlc370chnc.h, ctrl2080internal.h, engine_idx.h, clca70/73/7d/7e.h, disp_channel.c, kern_disp.c, kern_disp_0300.c, disp_inst_mem.c, g_kern_disp_nvoc.c, g_disp_objs_nvoc.h, ctrlc372chnc.h, nvkms-modeset.c, nvkms-evo.c, nvkms-evo3.c, nvkms-evo4.c, nvkms-hdmi.c, nvkms-dpy.c, hdmipacket, modeset/timing), MIT NVIDIA open-gpu-kernel-modules 620.85.02 (nvos.h, clc37b.h, clca7a/7b.h, clcc7d/7e.h, clcdc0.h, clcec0.h), Linux mainline Nouveau (nvkm/engine/disp/gb202.c, gv100.c, subdev/gsp/rm/r535/disp.c, r570/nvrm/disp.h, dispnv50), Linux MIT amdgpu DC (dml1_frl_cap_chk.c, link_hdmi_frl.c), Intel i915 HDMI FRL series (2026-08) and drm_edid/drm_displayid/drm_scdc, NVIDIA SWREF DISPv04_01, DISPv05_01, DISPv05_02 and GB100 RAMFC, NVIDIA open-gpu-doc GV100 display, Turing interrupt map, GA100 controller/function/PBDMA, Blackwell (CE97/CEC0/clcdc0qmd.h QMDV05_00), Mesa NVK/NAK"
applies_to: "GB202, PCI 10de:2b85, NvDisplay 5.0, Blackwell 3D/Compute/Copy"
---

# GB202 native display, 3D and compute interface for release 570.144

## Physical display baseline

[VERIFIED-HW] On a physical x86-64 UEFI boot, PCI display function `10de:2b85`
reported PMC ID `0x1b2000a1` and NEW_ID `0x1b2a1000` with an active firmware
HDMI scanout at BAR1 offset `0x0`. The visible mode was 3440 × 1440 with a
4096-pixel row stride (16,384 bytes/row), packed 32-bit BGRX8888 format, and
total extent `0x1680000` bytes (23,592,960 bytes; 5,760 4 KiB pages). See
[firmware HDMI handoff](gb202-handoff.md) for the read-only probe and UEFI GOP
retention invariants.

[VERIFIED-HW] Under Linux RM 610.57.04, device class list query `0x00800292`
returned 120 classes on physical GB202 (see [NVENC specification](gb202-nvenc.md)).
That probe printed only encoder classes; the full display, 3D, compute, and copy
class dump on physical silicon remains to be logged.

[PROVISIONAL] Native display takeover and 3D/compute execution require an
already-authenticated [GSP boot](gb202-gsp.md) and isolated VRAM/DMA
[reservations](gb202-reservations.md). Never modify display channel or mirror
registers while firmware owns scanout without first completing GSP
initialization and establishing display ownership.

## GB202 NvDisplay 5.0 class set

[COMMUNITY-RE] In NVIDIA 570.144 `g_gpu_class_list.c` (`gpuGetClassDescriptorList_GB202`)
and Linux Nouveau (`drivers/gpu/drm/nouveau/include/nvif/class.h`,
`nvkm/engine/disp/gb202.c`), GB202 implements **NvDisplay 5.0 (NVD5.0)** (`DISPv0502`
in 570.144 NVOC HAL routing, whereas `DISPv0501` is Tegra SoC) using the
**`0xca7x`** class family rather than `0xc97x`, `0xcb7x`, or `0xcc7x`.
[VENDOR-HEADER] `clca70.h`, `clca73.h`, `clca7d.h`, and `clca7e.h` are verified
verbatim in MIT NVIDIA `open-gpu-kernel-modules` tag `570.144` (byte-identical to
tag `620.85.02`); `clca7a.h`, `clca7b.h`, and `clc37b.h` are verified verbatim in
tag `620.85.02` (hardware class registers are silicon-invariant across releases).

| Class ID | NVIDIA SDK identifier | Linux Nouveau identifier | Role |
|---|---|---|---|
| `0x0073` | `NV04_DISPLAY_COMMON` | — | RM control interface for heads, connectors, EDID, DP, and HDMI |
| `0xca70` | `NVCA70_DISPLAY` | `GB202_DISP` | Display engine root object (parent of display channels) |
| `0xca73` | `NVCA73_DISP_CAPABILITIES` | `GB202_DISP_CAPS` | Display capabilities register aperture (`dispCapabilities[0x400]`, `SYS_CAP` at `+0x0`) |
| `0xca7a` | `NVCA7A_CURSOR_IMM_CHANNEL_PIO` | `GB202_DISP_CURSOR` | Immediate PIO hardware cursor channel (`FREE` `+0x08`, `UPDATE` `+0x200`, `SET_INTERLOCK_FLAGS` `+0x204`, `SET_CURSOR_HOT_SPOT_POINT_OUT` `+0x208`, `SET_WINDOW_INTERLOCK_FLAGS` `+0x210`) |
| `0xca7b` | `NVCA7B_WINDOW_IMM_CHANNEL_DMA` | `GB202_DISP_WINDOW_IMM_CHANNEL_DMA` | Window immediate DMA channel (`UPDATE` `+0x200`, `SET_POINT_OUT(b)` `+0x208 + b*4`) |
| `0xca7d` | `NVCA7D_CORE_CHANNEL_DMA` | `GB202_DISP_CORE_CHANNEL_DMA` | Master Core DMA channel (head/window routing, timings, interlocks) |
| `0xca7e` | `NVCA7E_WINDOW_CHANNEL_DMA` | `GB202_DISP_WINDOW_CHANNEL_DMA` | Window DMA channel (surface binding, format, pitch, flips, notifiers) |

[VENDOR-HEADER] **Comparison of `NVCA7D`/`NVCA7E` vs `NVCC7D`/`NVCC7E`** (MIT
`open-gpu-kernel-modules` `620.85.02`, `clca7d.h`/`clcc7d.h` and
`clca7e.h`/`clcc7e.h`):

- `NVCA7D` and `NVCC7D` are **100% identical** in every method offset,
  bitfield range, and enum value.
- `NVCA7E` and `NVCC7E` are **100% identical** through method `0x0694`
  (`SET_SURFACE_ADDRESS_LO_TMO_LUT`); `NVCC7E` only appends telltale CRC
  methods at `0x0698..0x0728` (`SET_TELLTALE_CRC_REGION`,
  `SET_TELLTALE_GOLDEN_CRC_LOWER`/`UPPER`, `SET_TELLTALE_CRC_CONTROL`).

[PROVISIONAL] Ancillary RM classes (`0x0005` `NV01_EVENT` callback/OS event and
`0xc372` `NVC372_DISPLAY_SW`) belong to RM event/software infrastructure rather
than display pushbuffer hardware engines. Confirm exact presence in a physical
570.144 `0x00800292` class enumeration before allocating them.

### Architectural deltas in NvDisplay 5.0 (`0xca7x`) vs NvDisplay 3.x–4.x (`0xc37x`–`0xc67x`)

[COMMUNITY-RE] [VENDOR-HEADER] Linux Nouveau's GB202 display support
(`coreca7d.c`, `headca7d.c`, `wndwca7e.c`, `nvkm/engine/disp/gb202.c`) and MIT
`open-gpu-kernel-modules` `620.85.02` (`clca7b.h`/`clca7d.h`/`clca7e.h`)
establish four silicon-level breaks relative to Volta through Ada
(`C37x`–`C67x`):

1. **Direct 64-bit GPU addresses replace ContextDMA in pushbuffer methods.**
   Window (`0xca7e`) and Core (`0xca7d`) channels drop legacy ContextDMA binding
   (`SET_CONTEXT_DMA_ISO` + `SET_OFFSET`, `SET_CONTEXT_DMA_NOTIFIER`,
   `SET_CONTEXT_DMA_SEMAPHORE`) and instead accept direct 64-bit GPU addresses
   split into `HI`/`LO` method pairs (`SET_SURFACE_ADDRESS_HI_ISO(0)` /
   `LO_ISO(0)`, `SET_SURFACE_ADDRESS_HI_NOTIFIER` / `LO_NOTIFIER`,
   `SET_SURFACE_ADDRESS_HI_SEMAPHORE` / `LO_SEMAPHORE`). Pitch vs block-linear
   layout also moved out of `SET_STORAGE` (`0x0228`, which now holds only
   `BLOCK_HEIGHT`) into `SET_SURFACE_ADDRESS_LO_ISO(b)` bit `1:1` (`KIND`).
2. **Display DMA method/jump offsets and `PUT`/`GET` pointers widened.**
   `NVCA7B`/`NVCA7D`/`NVCA7E` widen `DMA_METHOD_OFFSET` from `13:2` to **`15:2`**,
   `DMA_JUMP_OFFSET` from `11:2` to **`15:2`** (64 KiB pushbuffers), and
   `PUT_PTR`/`GET_PTR` from `9:0` to **`13:0`** (14-bit DWORD index).
3. **Per-head method and mirror stride doubled from `0x400` to `0x800`.**
   In `CA7D`, `HEAD_SET_*` methods start at `0x2000` with stride `0x800` per
   head (`0x2000 + head * 0x800`). Reading the Core state mirror on GB202 with
   the older `0x400` stride reads the wrong head registers.
4. **GB202 interrupt, clock, and HDMI register changes.**
   The low-latency front-end interrupt uses re-arm at BAR0 `0x611f34`.
   Head 0 timing event status is at `0x611800` and its EN1 mask at
   `0x611ef0`. RAMHT size is `0x2000`. Pixel clocks widen to 35 bits
   (combining `0x68200c` low 31 bits with `0x6820c0` bits 3–0 shifted left by
   31). Legacy HDMI vendor-specific infoframe (VSI) registers at `0x6f0100`
   were removed in favor of the generic infoframe unit, and HDMI General
   Control Packet (GCP) controls sit at head-strided `0x6f0040` / `0x6f004c`.

## Active head discovery and UEFI GOP ownership handoff

### GSP-RM display bootstrap controls (`0x2080` subdevice)

[COMMUNITY-RE] Under 570.144 GSP-RM (MIT `open-gpu-kernel-modules` `570.144`
`kern_disp.c`, `disp_inst_mem.c`, `disp_channel.c`, `kern_disp_0300.c`,
`g_subdevice_nvoc.h`; Linux mainline Nouveau `r535/disp.c` and
`r570/nvrm/disp.h`), display bring-up issues three internal subdevice (`0x2080`)
controls: instance memory setup (`0x20800a49`), static capability discovery
(`0x20800a01`), and per-channel pushbuffer physical binding (`0x20800a58`)
immediately before every display channel `GSP_RM_ALLOC`. All integers are
little-endian; `NvBool` is 1 byte (`u8`) with natural x86-64 C alignment.

#### `0x20800a01` — `NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_STATIC_INFO` (36 bytes)

Note: R535's `bPrimaryVga` field between `numHeads` and `i2cPort` was removed
in release 570 (`36` bytes total, natural 4-byte alignment):

| Byte offset | Width | Field | Meaning |
|---:|---:|---|---|
| `+0x00` | 4 | `feHwSysCap` | Front-end hardware system capabilities bitmask |
| `+0x04` | 4 | `windowPresentMask` | Bitmask of physically present windows |
| `+0x08` | 1 | `bFbRemapperEnabled` | Framebuffer remapper enable flag (`+0x09..+0x0b` padding) |
| `+0x0c` | 4 | `numHeads` | Number of hardware display heads |
| `+0x10` | 4 | `i2cPort` | Primary display I2C port index/mask |
| `+0x14` | 4 | `internalDispActiveMask` | Active internal display mask |
| `+0x18` | 4 | `embeddedDisplayPortMask` | Embedded DisplayPort (eDP) mask |
| `+0x1c` | 1 | `bExternalMuxSupported` | External display MUX support flag |
| `+0x1d` | 1 | `bInternalMuxSupported` | Internal display MUX support flag (`+0x1e..+0x1f` padding) |
| `+0x20` | 4 | `numDispChannels` | Total number of hardware display channels |

#### `0x20800a49` — `NV2080_CTRL_CMD_INTERNAL_DISPLAY_WRITE_INST_MEM` (24 bytes)

| Byte offset | Width | Field | Meaning |
|---:|---:|---|---|
| `+0x00` | 8 | `instMemPhysAddr` | 8-byte aligned physical base address of display instance memory (`64 KiB` aligned in VRAM) |
| `+0x08` | 8 | `instMemSize` | 8-byte aligned byte size of display instance memory (`0x10000` = `64 KiB`; GB202 RAMHT size is `0x2000`) |
| `+0x10` | 4 | `instMemAddrSpace` | `NV_ADDRESS_SPACE`: **`1 = ADDR_SYSMEM`**, **`2 = ADDR_FBMEM`** (use `2` on discrete GB202) |
| `+0x14` | 4 | `instMemCpuCacheAttr` | Cache attribute: `0 = CACHED`, `1 = UNCACHED`, **`2 = WRITECOMBINED`** |

#### `0x20800a58` — `NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER` (56 bytes)

Mandatory subdevice (`0x2080`) control issued immediately **before**
`GSP_RM_ALLOC` for every display channel (`0xca7d`, `0xca7e`, `0xca7b`, `0xca7a`).
Struct alignment is 8 bytes (`NV_DECLARE_ALIGNED(NvU64, 8)`), giving 4 bytes of
trailing padding at `+0x34..+0x37` (56 bytes / `0x38` total):

| Byte offset | Width | Field | Meaning |
|---:|---:|---|---|
| `+0x00` | 4 | `addressSpace` | `NV_ADDRESS_SPACE`: `1 = ADDR_SYSMEM`, `2 = ADDR_FBMEM` (`+0x04..+0x07` padding) |
| `+0x08` | 8 | `physicalAddr` | 8-byte aligned GPU physical base address of the DMA pushbuffer (4 KiB aligned; `0` for PIO cursor) |
| `+0x10` | 8 | `limit` | 8-byte aligned pushbuffer byte limit (`byte_size - 1`, e.g. `0xffff` for 64 KiB; must satisfy `(1 << (channelPBSize + 12)) - 1 <= limit`) |
| `+0x18` | 4 | `cacheSnoop` | `0` = non-snooped (`ADDR_FBMEM` or non-coherent PCI); `1` = snooped (`ADDR_SYSMEM` coherent host RAM) |
| `+0x1c` | 4 | `hclass` | Display channel class ID (`0xca7d`, `0xca7e`, `0xca7b`, `0xca7a`) |
| `+0x20` | 4 | `channelInstance` | `0` for Core; window index `0..7` for Window/WIMM; head index for Cursor |
| `+0x24` | 1 | `valid` | `NvBool`: `1` for DMA channels (`0xca7d`/`0xca7e`/`0xca7b`), `0` for PIO cursor (`0xca7a`) (`+0x25..+0x27` padding) |
| `+0x28` | 4 | `pbTargetAperture` | `PBTARGETAPERTURE` (`kdispGetPBTargetAperture_v03_00` on discrete `DISPv0502`): `0 = IOVA`, **`1 = PHYS_NVM`** (`ADDR_FBMEM`), **`2 = PHYS_PCI`** (`ADDR_SYSMEM` + `cacheSnoop=0`), **`3 = PHYS_PCI_COHERENT`** (`ADDR_SYSMEM` + `cacheSnoop=1`) |
| `+0x2c` | 4 | `channelPBSize` | `ChannelPBSize` enum: `0 = 4 KiB`, `1 = 8 KiB`, `2 = 16 KiB`, `3 = 32 KiB`, `4 = 64 KiB` |
| `+0x30` | 4 | `subDeviceId` | One-hot subdevice ID (`1` = `BIT(0)` on single GPU; `+0x34..+0x37` trailing alignment padding) |

Note: `0x20800a4b` (`NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_IP_VERSION`, 4-byte
`u32 ipVersion`) and `0x20800ac6` (`NV2080_CTRL_CMD_INTERNAL_INIT_BRIGHTC_STATE_LOAD`,
4,104 bytes: `+0x00 status`, `+0x04 backLightDataSize`, `+0x06 backLightData[4096]`,
with `status = 0x56` `NV_ERR_NOT_SUPPORTED` when ACPI `_DSM` backlight is absent)
also exist in 570.144 `kern_disp.c` / Nouveau `r535_disp_oneinit`.

### Display common (`0x0073`) and display root (`0xc370`) RM controls in 570.144

[VENDOR-HEADER] All `0x0073` (`NV04_DISPLAY_COMMON`) command IDs, struct byte
sizes, field offsets, and enum values below are verified verbatim from MIT
NVIDIA `open-gpu-kernel-modules` tag **`570.144`** (`ctrl0073base.h`,
`ctrl0073common.h`, `ctrl0073system.h`, `ctrl0073specific.h`, `ctrl0073event.h`,
`ctrl0073dfp.h`, `ctrl0073dp.h`). Command IDs follow FINN encoding
`(0x0073 << 16) | (interface_id << 8) | cmd_id` (`0x01 = SYSTEM`,
`0x02 = SPECIFIC`, `0x03 = EVENT`, `0x11 = DFP`, `0x13 = DP`).

**Release 535 vs 570.144 FINN renumbering trap:** NVIDIA renumbered several
`SYSTEM` commands between R535 (`535.113.01`) and 570.144:
- `SYSTEM_GET_SUPPORTED`: `0x730120` (R535) -> **`0x730107`** (570.144; `0x730120` became `SYSTEM_EXECUTE_ACPI_METHOD`).
- `SYSTEM_GET_CONNECT_STATE`: `0x730122` (R535) -> **`0x730108`** (570.144).
- `SYSTEM_GET_ACTIVE`: `0x730126` (R535) -> **`0x73010c`** (570.144).

#### `NV04_DISPLAY_COMMON` (`0x0073`) verbatim 570.144 control table

| Control ID | Identifier (`NV0073_CTRL_CMD_*`) | Bytes | Verbatim 570.144 parameter byte layout (little-endian, x86-64 C alignment) |
|---|---|---:|---|
| `0x730101` | `SYSTEM_GET_CAPS_V2` | 2 | `+0x00 capsTbl[2]` (`u8[2]` out: `[1]&0x04 HDMI_2_0`, `[1]&0x08 CROSS_BAR`, `[1]&0x20 GLITCHLESS_MODESET`) |
| `0x730102` | `SYSTEM_GET_NUM_HEADS` | **12** | `+0x00 subDeviceInstance` (in), **`+0x04 flags`** (in: bit `0:0 CLIENT` `0=total, 1=client-used`), **`+0x08 numHeads`** (out) |
| `0x730104` | `SYSTEM_GET_SCANLINE` | 20 | `+0x00 subDeviceInstance` (in), `+0x04 head` (in), `+0x08 currentScanline` (out; `0xffffffff` if inactive), `+0x0c bStereoEyeSupported` (`u8` out, +3B pad), `+0x10 stereoEye` (`0=RIGHT, 1=LEFT`) |
| `0x730105` | `SYSTEM_GET_VBLANK_COUNTER` | 16 | `+0x00 subDeviceInstance`, `+0x04 head`, `+0x08 lowLatencyHint` (`u8`, +3B pad), `+0x0c verticalBlankCounter` (out) |
| `0x730106` | `SYSTEM_GET_VBLANK_ENABLE` | 12 | `+0x00 subDeviceInstance`, `+0x04 head`, `+0x08 bEnabled` (`u8` out, +3B pad) |
| `0x730107` | `SYSTEM_GET_SUPPORTED` | 12 | `+0x00 subDeviceInstance` (in), `+0x04 displayMask` (out), `+0x08 displayMaskDDC` (out) |
| `0x730108` | `SYSTEM_GET_CONNECT_STATE` | **16** | `+0x00 subDeviceInstance` (in), **`+0x04 flags`** (in: `1:0 METHOD` `0=DEFAULT, 1=CACHED, 2=ECONODDC`; `4:4 DDC_DISABLE`; `5:5 LOAD_DISABLE`; `6:6 VBLANK_SAFE`), **`+0x08 displayMask`** (in/out), **`+0x0c retryTimeMs`** (out) |
| `0x73010b` | `SYSTEM_GET_HEAD_ROUTING_MAP` | 20 | `+0x00 subDeviceInstance`, `+0x04 displayMask` (in/out), `+0x08 oldDisplayMask`, `+0x0c oldHeadRoutingMap`, `+0x10 headRoutingMap` (out: 8×4-bit nibbles `DISPLAY0..7`) |
| `0x73010c` | `SYSTEM_GET_ACTIVE` | 16 | `+0x00 subDeviceInstance` (in), `+0x04 head` (in), `+0x08 flags` (in: bit `0:0 CLIENT` `0=any/boot, 1=client-only`), `+0x0c displayId` (out; `0` if inactive) |
| `0x73011e` | `SYSTEM_GET_BOOT_DISPLAYS` | 8 | `+0x00 subDeviceInstance` (in), `+0x04 bootDisplayMask` (out) |
| `0x73012d` | `SYSTEM_GET_HOTPLUG_UNPLUG_STATE` | 16 | `+0x00 subDeviceInstance`, `+0x04 flags` (bit `0:0 LID`: `0=OPEN, 1=CLOSED`), `+0x08 hotPlugMask` (out), `+0x0c hotUnplugMask` (out); physical RM internal alias `0x730401` |
| `0x73012f` | `SYSTEM_ARM_LIGHTWEIGHT_SUPERVISOR` | 20 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 bArmLWSV` (`u8`), `+0x09 bVrrState` (`u8`, +2B pad), `+0x0c vActive`, `+0x10 vfp` |
| `0x730240` | `SPECIFIC_GET_TYPE` | 12 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 displayType` (out: `0=UNKNOWN, 1=CRT, 2=DFP, 3=TV`) |
| `0x730245` | `SPECIFIC_GET_EDID_V2` | 2,064 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 bufferSize` (in/out, max `2048`), `+0x0c flags` (`0:0 COPY_CACHE`, `1:1 READ_MODE` `0=COOKED/1=RAW`, `3:2 DISPMUX`), `+0x10 edidBuffer[2048]` (out) |
| `0x730250` | `SPECIFIC_GET_CONNECTOR_DATA` | 72 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 flags` (`0:0 PRESENT`), `+0x0c DDCPartners`, `+0x10 count`, `+0x14 data[4]` (each 12 B: `index`, `type` e.g. `0x46=DP_EXT, 0x61=HDMI_A`, `location`), `+0x44 platform` |
| `0x730287` | `SPECIFIC_GET_ALL_HEAD_MASK` | 8 | `+0x00 subDeviceInstance` (in), `+0x04 headMask` (out) |
| `0x73028b` | `SPECIFIC_OR_GET_INFO` | 56 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 index` (out: OR index), `+0x0c type` (`0=NONE, 1=DAC, 2=SOR, 3=PIOR, 5=DSI`), `+0x10 protocol` (`1=TMDS_A, 2=TMDS_B, 5=DUAL_TMDS, 8=DP_A, 9=DP_B, 0x10=SOR_DSI, 0xffffffff=UNKNOWN`), `+0x14 ditherType`, `+0x18 ditherAlgo`, `+0x1c location`, `+0x20 rootPortId`, `+0x24 dcbIndex`, `+0x28 vbiosAddress` (`u64`, 8B aligned), `+0x30 bIsLitByVbios` (`u8`), `+0x31 bIsDispDynamic` (`u8`, +6B trailing pad) |
| `0x730301` | `EVENT_SET_NOTIFICATION` | 16 | `+0x00 subDeviceInstance`, `+0x04 hEvent`, `+0x08 event`, `+0x0c action` (`0=DISABLE, 1=SINGLE, 2=REPEAT`) |
| `0x731140` | `DFP_GET_INFO` | 16 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 flags` (`2:0 SIGNAL` `0=TMDS, 3=DP`; `5:3 LANE`; `8:8 HDMI_CAPABLE`; `14:14 HDMI_ALLOWED`), `+0x0c UHBRSupportedByDfp` (`2:0` = 10/13.5/20 Gbps bits) |
| `0x731343` | `DP_CTRL` | 28 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 cmd` (`0:0 SET_LANE_COUNT`, `1:1 SET_LINK_BW`, `4:4 FORMAT_MODE`, `7:7 ENHANCED_FRAMING`, `15:15 ENABLE_FEC`), `+0x0c data` (`4:0 LANE_COUNT`, `15:8 LINK_BW` `0x06/0x0a/0x14/0x1e`, `18:18 ENHANCED_FRAMING`, `22:19 TARGET`), `+0x10 err`, `+0x14 retryTimeMs`, `+0x18 eightLaneDpcdBaseAddr` |
| `0x731360` | `DP_GET_LINK_CONFIG` | 20 | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 laneCount` (`3:0`), `+0x0c linkBW` (`0x06=1.62G, 0x0a=2.7G, 0x14=5.4G, 0x1e=8.1G`), `+0x10 dp2LinkBW` (`15:0`, 10M units: `0x3e8=10G, 0x546=13.5G, 0x7d0=20G`) |
| `0x731362` | `DP_CONFIG_STREAM` | **84** | Shrunk vs R535 (120 B; `SST.Legacy` removed): `+0x00 subDeviceInstance`, `+0x04 head`, `+0x08 sorIndex`, `+0x0c dpLink`, `+0x10 bEnableOverride` (`u8`), `+0x11 bMST` (`u8`, +2B pad), `+0x14 singleHeadMultistreamMode`, `+0x18 hBlankSym`, `+0x1c vBlankSym`, `+0x20 colorFormat`, `+0x24 bEnableTwoHeadOneOr` (`u8`, +3B pad), `+0x28 MST` (28 B: `slotStart`, `slotEnd`, `PBN`, `Timeslice`, `sendACT`+3B pad, `singleHeadMSTPipeline`, `bEnableAudioOverRightPanel`+3B pad), `+0x44 SST` (16 B: `bEnhancedFraming`+3B pad, `tuSize`, `waterMark`, `bEnableAudioOverRightPanel`+3B pad) |
| `0x731363` | `DP_SET_RATE_GOV` | 16 | `+0x00 subDeviceInstance`, `+0x04 head`, `+0x08 sorIndex`, `+0x0c flags` (`0:0 ENABLE_RG`, `1:1 TRIGGER_MODE` `0=LOADV/1=IMM`, `2:2 WAIT_TRIGGER`, `3:3 OPERATION` `0=PROGRAM/1=CHECK`, `31:31 STATUS`) |
| `0x731365` | `DP_SET_MANUAL_DISPLAYPORT` | 4 | `+0x00 subDeviceInstance` (in; called once during Nouveau `r535_disp_oneinit`) |
| `0x731369` | `DP_GET_CAPS` | **64** | Expanded vs R535 (56 B): `+0x00 subDeviceInstance`, `+0x04 sorIndex`, `+0x08 maxLinkRate` (`2:0`), `+0x0c dpVersionsSupported` (`0:0 DP1_2`, `1:1 DP1_4`, `2:2 DP2_0`), `+0x10 UHBRSupportedByGpu` (`2:0`), `+0x14 minPClkForCompressed`, `+0x18..+0x21` 10×`NvBool` (`bIsMultistreamSupported`, `bIsSCEnabled`, `bHasIncreasedWatermarkLimits`, `bIsPC2Disabled`, `isSingleHeadMSTSupported`, `bFECSupported`, `bIsTrainPhyRepeater`, `bOverrideLinkBw`, `bUseRgFlushSequence`, `bSupportDPDownSpread`; +2B pad), `+0x24 DSC` (`NV0073_CTRL_CMD_DSC_CAP_PARAMS`, 28 B: `bDscSupported`+3B pad, `encoderColorFormatMask`, `lineBufferSizeKB`, `rateBufferSizeKB`, `bitsPerPixelPrecision`, `maxNumHztSlices`, `lineBufferBitDepth`) |

#### `NVC370` / `NVCA70` Display Root channel controls (`ctrlc370chnc.h`, 570.144)

[VENDOR-HEADER] All `NVC370` controls on the Display Root (`0xca70`) begin with
`NVC370_CTRL_CMD_BASE_PARAMS base` (`+0x00 subdeviceIndex: u32`, 4 bytes, per
570.144 `disp_objs.c` and `ctrlc370chnc.h`). None of these controls are required
after channel allocation before writing MMIO `PUT`, and `GET_CHANNEL_INFO`
reports **channel state**, not BAR0 USERD offsets:

| Control ID | Identifier (`NVC370_CTRL_CMD_*`) | Bytes | Verbatim 570.144 parameter byte layout |
|---|---|---:|---|
| `0xc3700101` | `IDLE_CHANNEL` | 28 | `+0x00 subdeviceIndex`, `+0x04 channelClass`, `+0x08 channelInstance`, `+0x0c desiredChannelStateMask` (`IDLE=1<<0`, `QUIESCENT1=1<<2`, `QUIESCENT2=1<<3`, `BUSY=1<<6`), `+0x10 accelerators`, `+0x14 timeout`, `+0x18 restoreDebugMode` (`u8`, +3B pad) |
| `0xc3700102` | `SET_ACCL` | 20 | `+0x00 subdeviceIndex`, `+0x04 channelClass`, `+0x08 channelInstance`, `+0x0c accelerators` (bits `0..9`: `IGNORE_PI`, `SKIP_NOTIF`, `SKIP_SEMA`, `IGNORE_INTERLOCK`, `IGNORE_FLIPLOCK`, `TRASH_ONLY`, `TRASH_AND_ABORT`, `SKIP_SYNCPOINT`, `IGNORE_TIMESTAMP`, `IGNORE_MGI`), `+0x10 accelMask` |
| `0xc3700103` | `GET_ACCL` | 20 | Same 20-byte `NVC370_CTRL_ACCL_PARAMS` layout (`accelerators` out; `accelMask` ignored) |
| `0xc3700104` | `GET_CHANNEL_INFO` | 20 | `+0x00 subdeviceIndex`, `+0x04 channelClass`, `+0x08 channelInstance`, `+0x0c IsChannelInDebugMode` (`u8` out, +3B pad), `+0x10 channelState` (`u32` out: `IDLE=1<<0`, `BUSY=1<<6`, `DEALLOC=1<<7`, `EFI_OPERATION=1<<13`, `VBIOS_OPERATION=1<<16`, `UNCONNECTED=1<<17`) |

Additional exported Display Root / SW controls confirmed in 570.144
`g_disp_objs_nvoc.h` (not required for minimal flip bring-up): `0x5070020c`
(`NV5070_CTRL_CMD_GET_RG_SCAN_LINE`), `0x50700202` (`GET_RG_STATUS`),
`0xc3700401` (`NVC370_CTRL_CMD_SET_SOR_FLUSH_MODE`), and `0xc3720101`
(`NVC372_CTRL_CMD_IS_MODE_POSSIBLE`).

### Ownership handoff, armed mirror readback, and Core Channel requirement

[COMMUNITY-RE] **`NV_VGPU_MSG_FUNCTION_GSP_SET_DISPLAY_OWNER` does not exist in
NVIDIA 570.144.** Display ownership transition from pre-boot UEFI GOP to the OS
driver is not performed by a single vGPU RPC. Instead, RM/GSP transfers display
control during display root (`0xca70`) and Core Channel (`0xca7d`) allocation
and modeset coordination.

[COMMUNITY-RE] **Can a Window Channel (`0xca7e`) flip alone on an active UEFI
GOP head without allocating and updating the Core Channel (`0xca7d`)? No.** On
NvDisplay 3.0–5.0, the Core Channel (`0xca7d`) exclusively owns:

1. Global display channel ownership takeover from firmware scanout.
2. Window-to-head assignment (`WINDOW_SET_CONTROL(w)` `OWNER`) and window format
   usage bounds (`WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS(w)`), which Nouveau's
   `coreca7d_init` initializes across all 8 windows and 4 heads.
3. Head output resource routing (`HEAD_SET_CONTROL_OUTPUT_RESOURCE(h)`), raster
   timings, and cross-channel interlock flags (`SET_INTERLOCK_FLAGS`,
   `SET_WINDOW_INTERLOCK_FLAGS`).

Until the Core Channel binds a Window `w` to the active HDMI head and commits a
Core `UPDATE`, hardware routing does not attach that Window Channel's surface to
the active head.

[COMMUNITY-RE] **Verified 570.144 / `r535` GSP-RM UEFI GOP 3440 × 1440 HDMI
takeover and channel bring-up sequence** (confirmed against Nouveau
`r535_disp_oneinit`/`r535_disp_init`/`r535_dmac_init` and 570.144 `kern_disp.c`,
`disp_inst_mem.c`, and `disp_channel.c`):

1. **Register 64 KiB VRAM Display Instance Memory (`0x20800a49`):** Allocate
   `0x10000` bytes aligned to `0x10000` in VRAM (zeroed) and send
   `NV2080_CTRL_CMD_INTERNAL_DISPLAY_WRITE_INST_MEM` (`0x20800a49`, 24 B) on
   subdevice `0x2080` with `instMemAddrSpace = 2` (`ADDR_FBMEM`) and
   `instMemCpuCacheAttr = 2` (`NV_MEMORY_WRITECOMBINED`).
2. **Allocate `NV04_DISPLAY_COMMON` (`0x0073`):** Allocate `0x0073` as a child
   of `hDevice` with 0-byte parameters.
3. **Query static display capabilities (`0x20800a01`):** Send
   `NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_STATIC_INFO` (`0x20800a01`, 36 B) on
   subdevice `0x2080` to obtain `windowPresentMask`, `numHeads`, and
   `numDispChannels`. (Optional: `0x20800ac6` with `status = 0x56` and
   `0x731365` `DP_SET_MANUAL_DISPLAYPORT` if DP outputs are initialized.)
4. **Discover the active firmware HDMI head and OR (`0x0073`):** Query
   `0x730102` (`GET_NUM_HEADS`, 12 B), `0x730287` (`GET_ALL_HEAD_MASK`, 8 B),
   `0x730107` (`GET_SUPPORTED`, 12 B), `0x730108` (`GET_CONNECT_STATE`, 16 B),
   `0x73010c` (`GET_ACTIVE`, 16 B, `flags = 0`) per head `0..numHeads-1`, plus
   `0x73028b` (`SPECIFIC_OR_GET_INFO`, 56 B) and `0x73011e` (`GET_BOOT_DISPLAYS`,
   8 B) to identify active head `h`, active `displayId`, and active SOR index `s`.
5. **Snapshot the live UEFI GOP armed mirror BEFORE Core allocation:** Read BAR0
   armed mirror at `0x688000 + 0x2000 + h * 0x800` (`0x68a004`, `0x68a008`,
   `0x68a00c`, `0x68a020`, `0x68a030`, `0x68a048`, `0x68a04c`, `0x68a058`,
   `0x68a064`, `0x68a068`, `0x68a06c`, `0x68a070`, `0x68a0c0`) and armed SOR
   control `0x688300 + s * 0x20` while firmware still scans out undisturbed.
6. **Allocate Display Root (`0xca70`):** Allocate `NVCA70_DISPLAY` (`0xca70`) as
   a child of `hDevice` (0-byte or 12-byte `NVCA70_ALLOCATION_PARAMETERS`).
7. **Bind pushbuffers and allocate Core (`0xca7d`) + Window `w` (`0xca7e`) —
   zero `NV01_CONTEXT_DMA` required:** For Core (`0xca7d`, `inst = 0`) and then
   Window `w` (`0xca7e`, `inst = w`, e.g. `0`):
   - Allocate a 4 KiB-aligned pushbuffer in VRAM (`ADDR_FBMEM = 2`,
     `pbTargetAperture = 1` `PHYS_NVM`) or coherent host DMA memory
     (`ADDR_SYSMEM = 1`, `cacheSnoop = 1`, `pbTargetAperture = 3`
     `PHYS_PCI_COHERENT`), sized to a valid `ChannelPBSize` (`4..64 KiB`).
   - Send **`0x20800a58`** (`INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER`, **56 B**) on
     subdevice `0x2080` with `valid = 1`, `limit = size - 1`, `hclass`,
     `channelInstance`, `pbTargetAperture`, `channelPBSize`, `subDeviceId = 1`.
   - Immediately send **`GSP_RM_ALLOC`** for `0xca7d` / `0xca7e` under `0xca70`
     with **`NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS` (40 B)** setting
     `channelInstance = inst`, **`hObjectBuffer = 0`**, `hObjectNotify = 0`,
     `offset = 0`, `pControl = 0`, `flags = 0`, `channelPBSize`, and
     `subDeviceId = 1`.
   - Because `0x20800a58` supplies the pushbuffer physical address directly to
     GSP and GB202 `NVCA7D`/`NVCA7E` methods accept direct 64-bit physical
     surface/notifier/semaphore addresses, **no `NV01_CONTEXT_DMA` (`0x0002`)
     allocations or RAMHT binds are needed** for NVD5.0 scanout.
   - No post-alloc RM control (`0xc3700101..0xc3700104`) is needed before
     ringing `PUT`. Verify `GET == 0` at `0x680004` (Core) and
     `0x690004 + w * 0x1000` (Window `w`).
8. **Commit initial Core + Window interlocked `UPDATE`:**
   - On Core (`0xca7d`, USERD `0x680000`), write direct 64-bit notifier
     (`0x0260`/`0x0264`, `0x020C` with `NOTIFY = 1`), replay captured armed head
     / SOR mirror state if needed to retain the HDMI SOR link seamlessly, attach
     Window `w` to head `h` (`WINDOW_SET_CONTROL(w)` `0x1000 + w*0x80`
     `OWNER = h`, `WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS(w)` `0x1004 + w*0x80`
     bit `2 = 1` `RGB_PACKED4BPP`, `WINDOW_SET_WINDOW_USAGE_BOUNDS(w)`
     `0x1010 + w*0x80`), set `SET_WINDOW_INTERLOCK_FLAGS` (`0x021C`, `1 << w`),
     emit `UPDATE` (`0x0200 = 0`), and write DWORD `PUT` to BAR0 `0x680000`.
   - On Window `w` (`0xca7e`, USERD `0x690000 + w*0x1000`), write direct 64-bit
     VRAM surface address (`0x0658`/`0x0670` with `TARGET = PHYSICAL_NVM = 1`,
     `KIND = PITCH = 0`, `ENABLE = 1`), `SET_SIZE` (`0x0224`), `SET_STORAGE`
     (`0x0228 = 0`), `SET_PARAMS` (`0x022C`, `0xE6` X8R8G8B8 or `0xCF` A8R8G8B8),
     `SET_PLANAR_STORAGE(0)` (`0x0230`, `16384 >> 6 = 0x100`), `SET_POINT_IN(0)`
     (`0x0290 = 0`), `SET_SIZE_IN` (`0x0298`), `SET_SIZE_OUT` (`0x02A4`),
     `SET_COMPOSITION_CONTROL`/`CONSTANT_ALPHA`/`FACTOR_SELECT`,
     `SET_PRESENT_CONTROL` (`0x0308`), direct 64-bit notifier (`0x0650`/`0x0654`,
     `0x0220`) and/or release semaphore (`0x0640`/`0x0644`, `0x020C`, `0x0214`),
     `SET_INTERLOCK_FLAGS` (`0x0370` bit `0 = 1` for Core interlock on initial
     attach; `0` on subsequent standalone flips), emit `UPDATE` (`0x0200 = 0`),
     and write DWORD `PUT` to BAR0 `0x690000 + w * 0x1000`.
   - Poll Core `NV_DISP_NOTIFIER` word 0 bits `31:30 == FINISHED (2)` and Window
     notifier / release semaphore completion.

[UNKNOWN] Whether allocating `0xca7d` on physical GB202 with 570.144 firmware
preserves the armed UEFI GOP SOR link across the first Core `UPDATE` without
replaying the armed mirror registers (`0x68a004..0x68a0c0` and `0x688300`), or
whether replaying them into `0xca7d` is mandatory to keep the HDMI link
glitch-free on the first Core commit.

## Display channel allocation and BAR0 apertures

### RM allocation parameter layouts (570.144)

[VENDOR-HEADER] In 570.144 `clca70.h`, Display Root (`0xca70`, `NVCA70_DISPLAY`,
child of Device `0x0080`) defines the 12-byte output parameter struct
`NVCA70_ALLOCATION_PARAMETERS` (`MESSAGE_ID = 0xca70`): `+0x00 numHeads` (`u32`),
`+0x04 numSors` (`u32`), `+0x08 numDsis` (`u32`). Passing `NULL` (`0`-byte)
parameters is also accepted by GSP-RM (used by Nouveau `r535_disp_init`).

[VENDOR-HEADER] [COMMUNITY-RE] Core (`0xca7d`), Window (`0xca7e`), and Window
Immediate (`0xca7b`) DMA channels are allocated as children of Display Root
(`0xca70`) using **`NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS`** (all 8 fields
accessed in MIT 570.144 `disp_channel.c` lines 71–89 & 241; verbatim struct
order in MIT `nvos.h` and Nouveau `r570/nvrm/disp.h`). Because `pControl` carries
`NV_ALIGN_BYTES(8)`, struct alignment is 8 bytes and total size in **570.144**
is **40 bytes (`0x28`)** (up from 32 bytes in R535 due to `subDeviceId` at
`+0x20` plus 4 bytes trailing alignment padding):

| Byte offset | Width | Field | Meaning |
|---:|---:|---|---|
| `+0x00` | 4 | `channelInstance` | `0` for Core (`0xca7d`); window index `0..7` for Window (`0xca7e`) or WIMM (`0xca7b`) |
| `+0x04` | 4 | `hObjectBuffer` | Context DMA handle in kernel RM; **`0`** over raw GSP-RM when `0x20800a58` registers the pushbuffer directly |
| `+0x08` | 4 | `hObjectNotify` | Legacy error notifier handle; unused by RM (set `0`) |
| `+0x0c` | 4 | `offset` | Initial `PUT`/`GET` offset (normally `0`) |
| `+0x10` | 8 | `pControl` | 8-byte aligned host virtual pointer (`NvP64`, `NV_ALIGN_BYTES(8)`); **must be `0`** across raw GSP RPC |
| `+0x18` | 4 | `flags` | Bit `1:1` `CONNECT_PB_AT_GRAB` (`0 = YES`, `1 = NO`); set `0` |
| `+0x1c` | 4 | `channelPBSize` | `ChannelPBSize` enum: `0 = 4 KiB`, `1 = 8 KiB`, `2 = 16 KiB`, `3 = 32 KiB`, `4 = 64 KiB` |
| `+0x20` | 4 | `subDeviceId` | One-hot subdevice ID (`1` = `BIT(0)` on single GPU; `+0x24..+0x27` 4-byte trailing padding -> **40 bytes** total) |

[VENDOR-HEADER] Cursor Immediate PIO (`0xca7a`) uses
**`NV50VAIO_CHANNELPIO_ALLOCATION_PARAMETERS`** (**16 bytes / `0x10`**,
`nvos.h`): `+0x00 channelInstance` (`u32`, head index), `+0x04 hObjectNotify`
(`u32`, `0`), `+0x08 pControl` (`NvP64`, `NV_ALIGN_BYTES(8)`, `0` over raw GSP
RPC). It is not required for Milestone 2 Window presentation.

[PROVISIONAL] Never place a host virtual address in `pControl` inside a raw GSP
RPC allocation message. As with other RM parameter blocks (see
[NVENC specification](gb202-nvenc.md)), host pointers have no established
meaning inside GSP firmware.

### BAR0 display register apertures and USERD (`PUT` / `GET`)

[COMMUNITY-RE] On Volta through Blackwell (**NVD3.0–NVD5.0**, including GB202
`DISPv0502`), MIT 570.144 `g_kern_disp_nvoc.c` binds discrete GPUs to
`kdispGetDisplayChannelUserBaseAndSize_v03_00` (`kern_disp_0300.c`:
`NV_UDISP_FE_CHN_ASSY_BASEADR(dispChannelNum)` with `kdispGetBaseOffset = 0`),
and Linux mainline Nouveau `gb202_disp_new` -> `r535_disp_new` (`r535_chan_user`
in `r535/disp.c`, matching `gv100.c`) confirms the exact BAR0 apertures.

**Critical correction vs pre-Volta NV50–Pascal:** On NVD3.0–NVD5.0, BAR0
**`0x640000`** (`0x1000` bytes) is **`NVCA73_DISP_CAPABILITIES` (`NV_PDISP_FE_SW`)**,
**NOT** channel USERD. Writing `PUT` to `0x640000` misses all channels.

| BAR0 base | Aperture size | Channel / block | `chid.user` | Doorbell / mirror offsets |
|---|---:|---|---:|---|
| `0x610000` | `0x10000` | `PDISP` global control, FE interrupts, RG counters | — | FE re-arm `0x611f34`, head 0 timing status `0x611800`, EN1 `0x611ef0` |
| **`0x640000`** | `0x1000` | **`NVCA73_DISP_CAPABILITIES`** (`NV_PDISP_FE_SW`) | — | Read-only capabilities aperture (`SYS_CAP` at `+0x0`) |
| **`0x680000`** | **`0x10000`** | **Core Channel (`0xca7d`, `inst = 0`) USERD + state mirror** | `0` | **`PUT = 0x680000`**, **`GET = 0x680004`** (14-bit DWORD index `13:0`); assembly mirror `0x680000 + M` (32 KiB); armed mirror `0x688000 + M` (32 KiB, head `h` at `0x688000 + 0x2000 + h * 0x800`) |
| **`0x690000 + w * 0x1000`** | **`0x1000`** | **Window Channel `w` (`0xca7e`, `w = 0..31`) USERD + mirror** | `1 + w` | **`PUT = 0x690000 + w * 0x1000`**, **`GET = 0x690004 + w * 0x1000`** (14-bit DWORD index `13:0`); 2 KiB assembly (`+0x000..+0x7ff`), 2 KiB armed (`+0x800..+0xfff`) |
| **`0x6b0000 + w * 0x1000`** | `0x1000` | **Window Immediate `w` (`0xca7b`, `w = 0..31`) USERD** | `33 + w` | `PUT = +0x0000`, `GET = +0x0004` |
| **`0x6d8000 + h * 0x1000`** | `0x1000` | **Cursor Immediate `h` (`0xca7a`, `h = 0..7`) PIO USERD** | `73 + h` | PIO channel (`FREE = +0x0008`, `UPDATE = +0x0200`; no DMA `PUT`/`GET`) |

[PROVISIONAL] After `0x20800a58` and `GSP_RM_ALLOC` succeed, perform a single
read-only 32-bit BAR0 sanity check confirming `GET == 0` at `0x680004` (Core)
and `0x690004 + w * 0x1000` (Window `w`) before writing the first `PUT`.

### Display pushbuffer command encoding (`clc37b.h` vs `clca7b.h`/`clca7d.h`/`clca7e.h`)

[VENDOR-HEADER] Display DMA channels (`0xca7d`, `0xca7e`, `0xca7b`) do **not**
use 8-byte Host GPFIFO entries. They execute a linear/ring pushbuffer of 32-bit
words. Verbatim bitfields from MIT NVIDIA `open-gpu-kernel-modules` `620.85.02`
(`clc37b.h` for NVD3.0 vs `clca7b.h`/`clca7d.h`/`clca7e.h` for GB202 NVD5.0):

| Field (`*_DMA_*`) | `NVC37B` (`clc37b.h`) | `NVCA7B`/`NVCA7D`/`NVCA7E` | Encoding & numeric values |
|---|---|---|---|
| `OPCODE` | `31:29` | `31:29` | `0 = METHOD` (incrementing), `1 = JUMP`, `2 = NONINC_METHOD`, `3 = SET_SUBDEVICE_MASK` (no `IMM` opcode exists in NvDisplay DMA) |
| `METHOD_COUNT` | `27:18` | `27:18` | 10-bit DWORD payload count (`0..1023`, shifted left by 18) |
| `METHOD_OFFSET` | `13:2` | **`15:2`** | DWORD-aligned method **byte** offset placed directly in bits `15:2` (i.e. `byte_off & 0xfffc`, or `(byte_off >> 2) << 2`; widened from `0x3ffc` to `0xfffc` on `CA7x`) |
| `JUMP_OFFSET` | `11:2` | **`15:2`** | DWORD-aligned pushbuffer target **byte** offset in bits `15:2` (`target_byte_off & 0xfffc`; widened from 4 KiB to 64 KiB on `CA7x`) |
| `SET_SUBDEVICE_MASK_VALUE` | `11:0` | `11:0` | Subdevice enable bitmask |
| `DATA_NOP` | `31:0` | `31:0` | `0x00000000` |
| `PUT` (`+0x0000`) / `GET` (`+0x0004`) | `9:0` | **`13:0`** | DWORD pushbuffer index (`0..16383`, up to 64 KiB on `CA7x`, vs `0..1023` = 4 KiB on `C37x`) |

[VENDOR-HEADER] **Exact 32-bit word packing formulas for GB202 (`NVCA7D`/`NVCA7E`/`NVCA7B`):**

- Incrementing method header (`count` DWORDs starting at `method_byte_off`):
  `(0u32 << 29) | ((count & 0x3ff) << 18) | (method_byte_off & 0xfffc)`
- Non-incrementing method header (`count` DWORDs written to `method_byte_off`):
  `(2u32 << 29) | ((count & 0x3ff) << 18) | (method_byte_off & 0xfffc)`
- Ring wrap jump word (to byte offset `target_byte_off`, typically `0`):
  `(1u32 << 29) | (target_byte_off & 0xfffc)`

## Core (`0xca7d`) and Window (`0xca7e`) pushbuffer methods and latch semantics

### Core Channel (`0xca7d`) methods and GB202 head mirror decoding

[VENDOR-HEADER] Verbatim `NVCA7D_*` pushbuffer method byte offsets, bitfields,
and enum values from MIT `open-gpu-kernel-modules` `620.85.02` (`clca7d.h`).
Window methods use confirmed **`0x80`** stride (`0x1000 + w * 0x80`); head
methods use confirmed **`0x800`** stride (`0x2000 + h * 0x800`); SOR methods
use `0x20` stride (`0x0300 + s * 0x20`). For Core Channel `0xca7d`, each method
byte offset `M` mirrors in BAR0 at assembly `0x680000 + M` and armed
`0x688000 + M` (`[COMMUNITY-RE]`).

| Method byte offset | Armed BAR0 | Identifier (`NVCA7D_*`) | Verbatim bitfields & enum values |
|---|---|---|---|
| `0x0200` | `0x688200` | `UPDATE` | `0:0` `RELEASE_ELV` (`0=FALSE, 1=TRUE`); `8:4` `FLIP_LOCK_PIN` (`0=NONE`); `19:12` `SPECIAL_HANDLING_REASON`; `21:20` `SPECIAL_HANDLING` (`0=NONE, 1=INTERRUPT_RM, 2=MODE_SWITCH`); `24:24` `INHIBIT_INTERRUPTS`; `28:28` `FORCE_FULLSCREEN` |
| `0x020C` | `0x68820C` | `SET_NOTIFIER_CONTROL` | `0:0` `MODE` (`0=WRITE, 1=WRITE_AWAKEN`); `12:12` `NOTIFY` (`0=DISABLE, 1=ENABLE`) |
| `0x0210` | `0x688210` | `SET_CONTROL` | `3:0` `FLIP_LOCK_PIN0..3` (`0=DISABLE, 1=ENABLE`) |
| `0x0218` | `0x688218` | `SET_INTERLOCK_FLAGS` | `7:0` `INTERLOCK_WITH_CURSOR(0..7)` (`0=DISABLE, 1=ENABLE`); **`16:16` `INTERLOCK_WITH_CORE`** (`0=DISABLE, 1=ENABLE`) |
| `0x021C` | `0x68821C` | `SET_WINDOW_INTERLOCK_FLAGS` | `31:0` `INTERLOCK_WITH_WINDOW(0..31)` (1 bit per window `i`, `0=DISABLE, 1=ENABLE`) |
| `0x0220 + h*4` | — | `GET_RG_SCAN_LINE(h)` | `15:0` `LINE`; `16:16` `VBLANK` (`0=FALSE, 1=TRUE`) |
| `0x0260` | `0x688260` | `SET_SURFACE_ADDRESS_HI_NOTIFIER` | `31:0` `ADDRESS_HI` (upper 32 bits of 64-bit notifier address) |
| `0x0264` | `0x688264` | `SET_SURFACE_ADDRESS_LO_NOTIFIER` | `31:4` `ADDRESS_LO` (bits `31:4` of address, 16-byte aligned); `3:2` `TARGET` (`0=IOVA, 1=PHYSICAL_NVM, 2=PHYSICAL_PCI, 3=PHYSICAL_PCI_COHERENT`); `0:0` `ENABLE` (`0=DISABLE, 1=ENABLE`) |
| `0x0300 + s*0x20` | `0x688300` | `SOR_SET_CONTROL(s)` | `7:0` `OWNER_MASK` (`0=NONE`, `1<<h = HEADh`); `11:8` `PROTOCOL` (`0=LVDS_CUSTOM, 1=SINGLE_TMDS_A, 2=SINGLE_TMDS_B, 5=DUAL_TMDS, 8=DP_A, 9=DP_B, 0xC=HDMI_FRL, 0xF=CUSTOM`); `16:16` `DE_SYNC_POLARITY`; `21:20` `PIXEL_REPLICATE_MODE` |
| `0x1000 + w*0x80` | `0x689000` | `WINDOW_SET_CONTROL(w)` | **`3:0` `OWNER`** (`0..7 = HEAD0..HEAD7`, **`0xF = NONE`**); `8:8` `HIDE` (`0=FALSE, 1=TRUE`); `9:9` `DISABLE_PHYSICAL_FLIPS`; `10:10` `ALLOW_SUPERFRAME` |
| `0x1004 + w*0x80` | `0x689004` | `WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS(w)` | `0:0` `RGB_PACKED1BPP`; `1:1` `RGB_PACKED2BPP`; **`2:2` `RGB_PACKED4BPP`** (BGRX8888/X8R8G8B8/A8R8G8B8); `3:3` `RGB_PACKED8BPP`; `4:4` `YUV_PACKED422`; `5:5` `YUV_PLANAR420`; `6:6` `YUV_PLANAR444`; `7:7` `YUV_SEMI_PLANAR420`; `8:8..16:16` remaining YUV/EXT flags |
| `0x1010 + w*0x80` | `0x689010` | `WINDOW_SET_WINDOW_USAGE_BOUNDS(w)` | `14:0` `MAX_PIXELS_FETCHED_PER_LINE`; `16:16` `ILUT_ALLOWED`; `22:20` `INPUT_SCALER_TAPS` (`1=TAPS_2, 4=TAPS_5`); `24:24` `UPSCALING_ALLOWED`; `26:25` `LAYOUT` (`0=PITCH_BLOCKLINEAR, 1=PITCH, 2=BLOCKLINEAR`); `28:28` `TMO_LUT_ALLOWED`; `30:30` `OVERFETCH_ENABLED` |
| `0x1014 + w*0x80` | `0x689014` | `WINDOW_SET_PHYSICAL(w)` | `31:0` `WINDOW` bitmask (`0=NONE`, `1<<p = WINDOWp`) |
| `0x2000 + h*0x800` | `0x68A000` | `HEAD_SET_PROCAMP(h)` | `1:0` `COLOR_SPACE` (`0=RGB, 1=YUV_601, 2=YUV_709, 3=YUV_2020`); `3:3` `CHROMA_LPF`; `4:4` `CHROMA_DOWN_V`; `28:28` `DYNAMIC_RANGE` (`0=VESA, 1=CEA`) |
| `0x2004 + h*0x800` | `0x68A004` | `HEAD_SET_CONTROL_OUTPUT_RESOURCE(h)` | `1:0` `CRC_MODE`; `2:2` `HSYNC_POLARITY` (`0=POS, 1=NEG`); `3:3` `VSYNC_POLARITY` (`0=POS, 1=NEG`); `7:4` `PIXEL_DEPTH` (`0=16_422, 1=18_444, 2=20_422, 3=24_422, 4=24_444, 5=30_444, 6=32_422, 7=36_444, 8=48_444, 9=16_444, 0xA=18_444NP`); `23:12` `COLOR_SPACE_FLAG`; `24:24` `COLOR_SPACE_OVERRIDE`; `31:26` `EXT_PACKET_WIN` (`0..31`, `0x3F=NONE`) |
| `0x2008 + h*0x800` | `0x68A008` | `HEAD_SET_CONTROL(h)` | `1:0` `STRUCTURE` (`0=PROGRESSIVE`); `2:2` `STEREO3D_STRUCTURE`; `3:3` `YUV420PACKER`; `8:4` `SINK_LOCK_PIN`; `11:10` `SINK_LOCK_MODE` |
| `0x200C + h*0x800` | `0x68A00C` | `HEAD_SET_PIXEL_CLOCK_FREQUENCY(h)` | `30:0` `HERTZ` (low 31 bits of 35-bit pixel clock in Hz); `31:31` `ADJ1000DIV1001` (`0=FALSE, 1=TRUE`) |
| `0x2020 + h*0x800 + b*4` | `0x68A020` | `HEAD_SET_DISPLAY_ID(h, b)` | `31:0` `CODE` (active RM display ID) |
| `0x2030 + h*0x800` | `0x68A030` | `HEAD_SET_HEAD_USAGE_BOUNDS(h)` | `2:0` `CURSOR`; `4:4` `OLUT_ALLOWED`; `5:5` `LTM_ALLOWED`; `8:8` `UPSCALING_ALLOWED`; `14:12` `OUTPUT_SCALER_TAPS`; `16:16` `OVERFETCH_ENABLED`; `31:17` `ELV_START` |
| `0x2048 + h*0x800` | `0x68A048` | `HEAD_SET_VIEWPORT_POINT_IN(h)` | `14:0` `X`; `30:16` `Y` |
| `0x204C + h*0x800` | `0x68A04C` | `HEAD_SET_VIEWPORT_SIZE_IN(h)` | `14:0` `WIDTH`; `30:16` `HEIGHT` |
| `0x2058 + h*0x800` | `0x68A058` | `HEAD_SET_VIEWPORT_SIZE_OUT(h)` | `14:0` `WIDTH`; `30:16` `HEIGHT` |
| `0x2064 + h*0x800` | `0x68A064` | `HEAD_SET_RASTER_SIZE(h)` | `15:0` `WIDTH` (`htotal`); `31:16` `HEIGHT` (`vtotal`) |
| `0x2068 + h*0x800` | `0x68A068` | `HEAD_SET_RASTER_SYNC_END(h)` | `14:0` `X` (`hsynce`); `30:16` `Y` (`vsynce`) |
| `0x206C + h*0x800` | `0x68A06C` | `HEAD_SET_RASTER_BLANK_END(h)` | `14:0` `X` (`hblanke`); `30:16` `Y` (`vblanke`) |
| `0x2070 + h*0x800` | `0x68A070` | `HEAD_SET_RASTER_BLANK_START(h)` | `14:0` `X` (`hblanks`); `30:16` `Y` (`vblanks`) |
| `0x20C0 + h*0x800` | `0x68A0C0` | `HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI(h)` | `3:0` `HERTZ` (upper 4 bits `<< 31` of 35-bit pixel clock) |

### Cursor image, hotspot and immediate position

[VENDOR-HEADER] NVIDIA `NVCA7D` (570.144) assigns image and composition state
to the Core DMA channel. Add `0x800 * h` to each method below for head `h`.
The armed mirror adds `0x688000` to the resulting byte offset. The two
cursor address arrays have separate bases, with `b = 0` for the first image.

| Method | Field | Encoding |
|---|---|---|
| `0x2030` | `HEAD_USAGE_BOUNDS.CURSOR[2:0]` | `0` none, `1..4` square sides 32, 64, 128, 256 respectively. The other fields share this word. |
| `0x2098` | `PRESENT_CONTROL_CURSOR[0]` | `0` mono, `1` stereo |
| `0x209c` | `CONTROL_CURSOR` | `[31]` enable, `[27:20]` hotspot Y in image, `[19:12]` hotspot X in image, `[9:8]` square sides 32, 64, 128, 256 encoded `0..3`, `[7:0]` format `0xcf` A8R8G8B8 or `0xe9` A1R5G5B5 |
| `0x20a0` | `CONTROL_CURSOR_COMPOSITION` | `[20]` bypass, `[16]` blend 0 or XOR 1, `[15:12]` viewport factor (0 zero, 2 K1, 7 NEG_K1_TIMES_SRC), `[11:8]` cursor factor (2 K1, 5 K1_TIMES_SRC), `[7:0]` K1 |
| `0x2170 + 4*b` | `SURFACE_ADDRESS_HI_CURSOR` | Address bits `63:32` |
| `0x2178 + 4*b` | `SURFACE_ADDRESS_LO_CURSOR` | `[31:4]` address bits `31:4`, `[3:2]` target (0 IOVA, 1 physical VRAM, 2 physical PCI, 3 coherent physical PCI), `[1]` pitch 0 or block-linear 1, `[0]` enable |
| `0x2228` | `CURSOR_COLOR_NORM_SCALE` | `[15:0]` scale |
| `0x2440` | `CURSOR_DIRTY` | `[0]` dirty |

[VENDOR-HEADER] NVIDIA `NVCA7A` (620.85.02) exposes position through the
per-head PIO aperture at BAR0 `0x6d8000 + 0x1000 * h`. The output point
and the image hotspot have different widths.

| PIO offset | Register | Encoding |
|---|---|---|
| `+0x008` | `FREE` | `[5:0]` count |
| `+0x200` | `UPDATE` | `[12]` force fullscreen, `[8:4]` flip-lock pin (0 none, 1 through 16 select pins 0 through 15, 20 through 23 internal flip locks, 24 through 31 internal scan locks), `[0]` release ELV |
| `+0x204` | `SET_INTERLOCK_FLAGS` | `[16]` Core, `[7:0]` cursor mask. A set bit enables the interlock. |
| `+0x208 + 4*b` | `SET_CURSOR_HOT_SPOT_POINT_OUT` | `[31:16]` Y, `[15:0]` X |
| `+0x210` | `SET_WINDOW_INTERLOCK_FLAGS` | `[31:0]` window mask, one enable bit per window |

[PROVISIONAL] There is no separate cursor pitch field in this class.
For a pitch-linear A8R8G8B8 image, a tightly packed square of the selected
size gives `4 * side` bytes per row. [UNKNOWN] Confirm the actual row stride,
negative coordinate encoding, PIO credit consumption and the point at which
the previous image can be released on physical GB202. An available PIO
credit alone gives no evidence that a Core surface change has latched.

### Window Channel (`0xca7e`) surface binding, formats, semaphores, and methods

[VENDOR-HEADER] Verbatim `NVCA7E_*` pushbuffer method byte offsets, bitfields,
and enum values from MIT `open-gpu-kernel-modules` `620.85.02` (`clca7e.h`).
Note three critical `NVCA7E` silicon details:

1. **Pitch-linear vs block-linear layout moved out of `SET_STORAGE`.**
   `NVCA7E_SET_STORAGE` (`0x0228`) contains **only** `BLOCK_HEIGHT` (`3:0`).
   Memory layout selection moved to `NVCA7E_SET_SURFACE_ADDRESS_LO_ISO(b)`
   (`0x0670 + b*4`) bit `1:1` (`KIND`: `0 = PITCH`, `1 = BLOCKLINEAR`).
2. **`ADDRESS_LO` sits in bits `31:4` (16-byte aligned).** For every direct
   64-bit address pair (`ISO`, `NOTIFIER`, `SEMAPHORE`, `ACQ_SEMAPHORE`,
   `BEGUN_SEMAPHORE_ARRAY`, `FINISH_SEMAPHORE_ARRAY`), `HI` holds
   `(addr >> 32) as u32` and `LO` packs `(addr as u32 & 0xffff_fff0)` in bits
   `31:4` OR'd with `TARGET` in `3:2`, optional `KIND` in `1:1` (`ISO` only),
   and `ENABLE` in `0:0`.
3. **Interlock bit positions differ from `NVCA7D`, and there is no standalone
   `NVCA7E_SET_CONTROL`.** On `NVCA7E_SET_INTERLOCK_FLAGS` (`0x0370`),
   `INTERLOCK_WITH_CORE` is bit **`0:0`** and `INTERLOCK_WITH_CURSOR(0..7)` is
   bits **`8:1`** (reversed from `NVCA7D_SET_INTERLOCK_FLAGS` `0x0218` where
   `CORE` is `16:16` and `CURSOR(0..7)` is `7:0`).

| Method byte offset | Identifier (`NVCA7E_*`) | Verbatim bitfields & enum values |
|---|---|---|
| `0x0200` | `UPDATE` | `0:0` `RELEASE_ELV` (`0=FALSE, 1=TRUE`); `8:4` `FLIP_LOCK_PIN` (`0=NONE`); `12:12` `INTERLOCK_WITH_WIN_IMM` (`0=DISABLE, 1=ENABLE`); `16:16` `FORCE_FULLSCREEN` (`0=FALSE, 1=TRUE`) |
| `0x0204` | `SET_SEMAPHORE_ACQUIRE_HI` | `31:0` `VALUE` (upper 32 bits of 64-bit acquire payload) |
| `0x0208` | `GET_LINE` | `15:0` `LINE` |
| `0x020C` | `SET_SEMAPHORE_CONTROL` | `11:11` `SKIP_ACQ` (`0=FALSE, 1=TRUE`); `13:12` `ACQ_MODE` (`0=EQ, 1=CGEQ, 2=STRICT_GEQ`); `14:14` `REL_MODE` (`0=WRITE, 1=WRITE_AWAKEN`); `15:15` `PAYLOAD_SIZE` (`0=PAYLOAD_32BIT, 1=PAYLOAD_64BIT`) |
| `0x0210` | `SET_SEMAPHORE_ACQUIRE` | `31:0` `VALUE` (low 32 bits of acquire payload) |
| `0x0214` | `SET_SEMAPHORE_RELEASE` | `31:0` `VALUE` (low 32 bits of release payload) |
| `0x0220` | `SET_NOTIFIER_CONTROL` | `0:0` `MODE` (`0=WRITE, 1=WRITE_AWAKEN`; enable is in `0x0654` bit `0:0`) |
| `0x0224` | `SET_SIZE` | `15:0` `WIDTH`; `31:16` `HEIGHT` (surface dimensions in pixels) |
| `0x0228` | `SET_STORAGE` | `3:0` `BLOCK_HEIGHT` (`0=1_GOB, 1=2_GOBS, 2=4_GOBS, 3=8_GOBS, 4=16_GOBS, 5=32_GOBS`; pitch vs block-linear is in `0x0670` bit `1:1`) |
| `0x022C` | `SET_PARAMS` | `7:0` `FORMAT` (see format table below); `18:18` `CLAMP_BEFORE_BLEND` (`0=DISABLE, 1=ENABLE`); `19:19` `SWAP_UV` (`0=DISABLE, 1=ENABLE`); `22:22` `FMT_ROUNDING_MODE` (`0=ROUND_TO_NEAREST, 1=ROUND_DOWN`) |
| `0x0230 + b*4` | `SET_PLANAR_STORAGE(b)` | `12:0` `PITCH` (64-byte units; e.g. `16384 >> 6 = 0x100` for 4096-pixel BGRX8888 stride) |
| `0x023C` | `SET_SEMAPHORE_RELEASE_HI` | `31:0` `VALUE` (upper 32 bits of 64-bit release payload) |
| `0x0240` / `0x0244` | `SET_SURFACE_ADDRESS_HI` / `LO_BEGUN_SEMAPHORE_ARRAY` | `HI[31:0]` `ADDRESS_HI`; `LO[31:4]` `ADDRESS_LO`, `LO[3:2]` `TARGET`, `LO[0:0]` `ENABLE` |
| `0x0248` / `0x024C` | `SET_SURFACE_ADDRESS_HI` / `LO_FINISH_SEMAPHORE_ARRAY` | `HI[31:0]` `ADDRESS_HI`; `LO[31:4]` `ADDRESS_LO`, `LO[3:2]` `TARGET`, `LO[0:0]` `ENABLE` |
| `0x0290 + b*4` | `SET_POINT_IN(b)` | `15:0` `X`; `31:16` `Y` (input crop origin) |
| `0x0298` | `SET_SIZE_IN` | `15:0` `WIDTH`; `31:16` `HEIGHT` (input crop size) |
| `0x02A4` | `SET_SIZE_OUT` | `15:0` `WIDTH`; `31:16` `HEIGHT` (output scaled size) |
| `0x02EC` | `SET_COMPOSITION_CONTROL` | `1:0` `COLOR_KEY_SELECT` (`0=DISABLE, 1=SRC, 2=DST`); `11:4` `DEPTH`; `16:16` `BYPASS` (`0=DISABLE, 1=ENABLE`) |
| `0x02F0` | `SET_COMPOSITION_CONSTANT_ALPHA` | `7:0` `K1`; `15:8` `K2` |
| `0x02F4` | `SET_COMPOSITION_FACTOR_SELECT` | `3:0` `SRC_COLOR_MATCH`, `7:4` `SRC_COLOR_NO_MATCH`, `11:8` `DST_COLOR_MATCH`, `15:12` `DST_COLOR_NO_MATCH`, `19:16` `SRC_ALPHA_MATCH`, `23:20` `SRC_ALPHA_NO_MATCH`, `27:24` `DST_ALPHA_MATCH`, `31:28` `DST_ALPHA_NO_MATCH` (`0=ZERO, 1=ONE, 2=K1, 3=K2, 4=NEG_K1, 5=K1_TIMES_SRC, 6=K1_TIMES_DST, 7=NEG_K1_TIMES_SRC, 8=NEG_K1_TIMES_DST`) |
| `0x0308` | `SET_PRESENT_CONTROL` | `3:0` `MIN_PRESENT_INTERVAL`; `6:4` `BEGIN_MODE` (`0=NON_TEARING, 1=IMMEDIATE`); `8:8` `TIMESTAMP_MODE` (`0=DISABLE, 1=ENABLE`); `13:12` `STEREO_MODE` (`0=MONO, 1=PAIR_FLIP, 2=AT_ANY_FRAME`) |
| `0x030C` | `SET_ACQ_SEMAPHORE_VALUE_HI` | `31:0` `VALUE` (dedicated acquire semaphore high payload) |
| `0x0330` | `SET_ACQ_SEMAPHORE_CONTROL` | `13:12` `ACQ_MODE` (`0=EQ, 1=CGEQ, 2=STRICT_GEQ`); `15:15` `PAYLOAD_SIZE` (`0=32BIT, 1=64BIT`) |
| `0x0334` | `SET_ACQ_SEMAPHORE_VALUE` | `31:0` `VALUE` (dedicated acquire semaphore low payload) |
| `0x0370` | `SET_INTERLOCK_FLAGS` | **`0:0` `INTERLOCK_WITH_CORE`** (`0=DISABLE, 1=ENABLE`); **`8:1` `INTERLOCK_WITH_CURSOR(0..7)`** (`((i)+1):((i)+1)`) |
| `0x0374` | `SET_WINDOW_INTERLOCK_FLAGS` | `31:0` `INTERLOCK_WITH_WINDOW(0..31)` (`0=DISABLE, 1=ENABLE`) |
| `0x0640` / `0x0644` | `SET_SURFACE_ADDRESS_HI` / `LO_SEMAPHORE` | `HI[31:0]` `ADDRESS_HI`; `LO[31:4]` `ADDRESS_LO`, `LO[3:2]` `TARGET`, `LO[0:0]` `ENABLE` (release/paired semaphore) |
| `0x0648` / `0x064C` | `SET_SURFACE_ADDRESS_HI` / `LO_ACQ_SEMAPHORE` | `HI[31:0]` `ADDRESS_HI`; `LO[31:4]` `ADDRESS_LO`, `LO[3:2]` `TARGET`, `LO[0:0]` `ENABLE` (dedicated acquire semaphore) |
| `0x0650` / `0x0654` | `SET_SURFACE_ADDRESS_HI` / `LO_NOTIFIER` | `HI[31:0]` `ADDRESS_HI`; `LO[31:4]` `ADDRESS_LO`, `LO[3:2]` `TARGET`, `LO[0:0]` `ENABLE` |
| `0x0658 + b*4` | `SET_SURFACE_ADDRESS_HI_ISO(b)` | `31:0` `ADDRESS_HI` (plane `b = 0..5`; `0x0658` = plane 0) |
| `0x0670 + b*4` | `SET_SURFACE_ADDRESS_LO_ISO(b)` | `31:4` `ADDRESS_LO`; `3:2` `TARGET` (`0=IOVA, 1=PHYSICAL_NVM, 2=PHYSICAL_PCI, 3=PHYSICAL_PCI_COHERENT`); **`1:1` `KIND`** (`0=PITCH, 1=BLOCKLINEAR`); `0:0` `ENABLE` (`0=DISABLE, 1=ENABLE`) |

[VENDOR-HEADER] **Key `NVCA7E_SET_PARAMS_FORMAT` (`0x022C` bits `7:0`) enum values** (`clca7e.h`):

| Format identifier | Hex value | Notes |
|---|---|---|
| `I8` | `0x1E` | 8-bit indexed |
| `R5G6B5` | `0xE8` | 16-bit RGB |
| `A1R5G5B5` / `R5G5B5A1` / `R4G4B4A4` | `0xE9` / `0x2E` / `0x2F` | 16-bit ARGB/RGBA |
| **`A8R8G8B8`** | **`0xCF`** | 32-bit BGRA8888 (alpha blended) |
| **`X8R8G8B8`** | **`0xE6`** | 32-bit BGRX8888 (matches UEFI GOP scanout format) |
| `A8B8G8R8` / `X8B8G8R8` | `0xD5` / `0xF9` | 32-bit RGBA8888 / RGBX8888 |
| `A2R10G10B10` / `A2B10G10R10` | `0xDF` / `0xD1` | 32-bit 10-bit per channel |
| `R16_G16_B16_A16` / `RF16_GF16_BF16_AF16` | `0xC6` / `0xCA` | 64-bit integer / FP16 |
| `Y8___V8U8_N420` | `0x38` | 8-bit 4:2:0 semi-planar (NV21; set `SWAP_UV = 1` at bit `19:19` for NV12) |

### Display notifier structure (`NV_DISP_NOTIFIER`) and latch completion semantics

[VENDOR-HEADER] In MIT `open-gpu-kernel-modules` `620.85.02`, `clca7d.h` (and
every NvDisplay `cl*7d.h` from `clc37d.h` through `clcc7d.h`) defines the
canonical 16-byte hardware display notifier **`NV_DISP_NOTIFIER`**
(`NV_DISP_NOTIFIER_SIZEOF = 0x10`, four 32-bit little-endian words; note that
`clc370_notification.h` defines only RM software/event notifier indices
`NVC370_NOTIFIERS_SW`, `RG_SEM_NOTIFICATION`, and `WIN_SEM_NOTIFICATION`, not
the DMA memory notifier words):

| Word index (byte offset) | Field (`NV_DISP_NOTIFIER__*`) | Bit range | Numeric enum values & meaning |
|---|---|---|---|
| Word `0` (`+0x00`) | `PRESENT_COUNT` | `7:0` | Present counter |
| Word `0` (`+0x00`) | `FIELD` | `8:8` | Field parity |
| Word `0` (`+0x00`) | `FLIP_TYPE` | `9:9` | `0x0 = NON_TEARING`, `0x1 = IMMEDIATE` |
| Word `0` (`+0x00`) | `R1`, `R2`, `R3` | `15:10`, `23:16`, `29:24` | Reserved |
| Word `0` (`+0x00`) | **`STATUS`** | **`31:30`** | **`0x0 = NOT_BEGUN`**, **`0x1 = BEGUN`**, **`0x2 = FINISHED`** |
| Word `1` (`+0x04`) | `R4` | `31:0` | Reserved |
| Word `2` (`+0x08`) | `TIMESTAMP_LO` | `31:0` | Hardware completion timestamp low 32 bits |
| Word `3` (`+0x0c`) | `TIMESTAMP_HI` | `31:0` | Hardware completion timestamp high 32 bits |

[COMMUNITY-RE] Unlike pre-NvDisplay EVO channels (which polled
`NV_DISP_NOTIFICATION_1` word `_3` at `+0x0c`), NvDisplay places `STATUS` in
**word `0` (`+0x00`) bits `31:30`** (`0 = NOT_BEGUN`, `1 = BEGUN`,
`2 = FINISHED`), while words `2` and `3` hold the 64-bit timestamp. In Linux
Nouveau (`corec37d.c`, `wndwc37e.c`), Core waits for `STATUS == FINISHED`
(`2`), while Window waits for `STATUS == BEGUN` (`1`) on its notifier
(referred to in Nouveau's legacy naming as `NV_DISP_BASE_NOTIFIER_1`, sharing
this 16-byte NvDisplay notifier layout).

[PROVISIONAL] Three distinct completion milestones exist on a Window Channel
flip, and **only the third safely releases the previous front buffer**:

1. **Pushbuffer parse (`GET == PUT`):** The front-end fetched methods into the
   **assembly** register state (`0x680000`). The display head is still scanning
   out the previous front buffer. Never recycle a front buffer on `GET == PUT`.
2. **Update acceptance (`NV_DISP_NOTIFIER` word 0 bits `31:30 == BEGUN (1)`):**
   The window update entered the pipeline and awaits its interlock / vblank
   latch boundary. The previous front buffer may still be scanning out.
3. **Active scanout latch / completion (`NV_DISP_NOTIFIER` `FINISHED (2)` and/or
   window release semaphore `0x0214` / `0x0640..0x0644` / finish semaphore
   array `0x0248..0x024C`):** Note that `NVCA7E_SET_SEMAPHORE_CONTROL`
   (`0x020C`) has no separate parse-vs-latch timing selector bit (only
   `SKIP_ACQ`, `ACQ_MODE`, `REL_MODE`, `PAYLOAD_SIZE`); hardware drives the
   release semaphore and `FINISHED` status upon update completion. Confirm on
   physical GB202 that the release semaphore write / `FINISHED` transition
   fires strictly after the vblank flip latch before recycling the previous
   front buffer.

[PROVISIONAL] Retain independent reader leases on both the active scanout front
buffer and any in-flight NV12 conversion / NVENC source buffer across late
latches. Require a nonzero completed-front sequence before presenting or
encoding a frame.

## Interrupt routing and event ownership

### R570.144 interrupt discovery

[COMMUNITY-RE] The [GSP system information record](gb202-gsp.md) sent before
firmware launch has a one-byte `bRouteDispIntrsToCPU` at offset 913. Zero
selects GSP display service, one requests CPU routing. GSP display supervisor
events and a host-owned low-latency display interrupt are separate concerns.
The host may only acknowledge event bits for which it has ownership.

[VENDOR-HEADER] The NVIDIA 570.144
[interrupt table control](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080internal.h)
on subdevice `0x2080` is `INTERNAL_INTR_GET_KERNEL_TABLE` (`0x20800a5c`).
The output uses **2,068 bytes** (`0x814`) with x86-64 alignment.

| Byte offset | Width | Meaning |
|---|---:|---|
| `0` | 4 | Number of valid entries, at most 128 |
| `4 + 16*i` | 2 | MC engine index, followed by two bytes of padding |
| `8 + 16*i` | 4 | PMC interrupt mask |
| `12 + 16*i` | 4 | Stall vector |
| `16 + 16*i` | 4 | Non-stall vector |
| `0x804 + 2*c` | 2 | Start and end subtree indices, one byte each. `0xff` denotes an invalid subtree. Two bytes of padding follow the seven pairs. |

[VENDOR-HEADER] Categories `c = 0..6` are default, engine, engine notification,
runlist, runlist notification, UVM owned and UVM shared, respectively. The
[R570.144 MC index assignments](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/intr/engine_idx.h)
include `GR0 = 84`, `CE4 = 19`, `NVENC0 = 38`, `DISP = 2`,
`DISP_GSP = 165`, `DISP_LOW = 176` and `GSP = 50`. The table index, MC
engine index, GPU vector and PCI MSI-X table entry have distinct meanings.
[UNKNOWN] The R570.144 control does not specify a vector sentinel. The
invalid subtree encoding applies only to the category map. A zero GPU
vector can identify leaf 0 bit 0.

### CPU interrupt tree

[VENDOR-HEADER] NVIDIA's [GA100 controller manual](https://nvidia.github.io/open-gpu-doc/manuals/ampere/ga100/dev_ctrl.ref.txt)
and [function manual](https://nvidia.github.io/open-gpu-doc/manuals/ampere/ga100/dev_func.ref.txt)
describe 32-bit leaf registers and one top-level bit per subtree.
The controller addresses below are for physical function zero.

| BAR0 status | Enable set | Enable clear | Meaning |
|---|---|---|---|
| `0xb73400` | `0xb73800` | `0xb73c00` | Read-only top-level pending bits |
| `0xb74000 + 4*i` | `0xb78000 + 4*i` | `0xb7c000 + 4*i` | Read/write leaf pending bits, 16 words per function on GA100 |

[PROVISIONAL] The [Turing interrupt map](https://github.com/NVIDIA/open-gpu-doc/blob/master/turing/host/turing_interrupt_map.csv)
groups GPU vectors in pairs of leaves. Under that topology vector `v` has
leaf `floor(v/32)`, bit `v mod 32`, and subtree `floor(v/64)`. A direct
subtree to MSI-X mapping places vectors 64 through 127 on entry 1. This
relationship, the controller offsets and write-one-to-clear (W1C) semantics
for pending CPU leaf bits require GB202 confirmation. The top-level status
has no acknowledgement write. A pending mask may include unrelated sources.

[VENDOR-HEADER] The [GA100 PBDMA manual](https://nvidia.github.io/open-gpu-doc/manuals/ampere/ga100/dev_pbdma.ref.txt)
defines host method `NON_STALL_INT` at `0x0020`. The 32-bit method data is
ignored. Routing comes from the channel's RAMFC `INTR_NOTIFY` state with
vector `[11:0]`, GSP enable `[30]` and CPU enable `[31]`. A masked interrupt
stops at the leaf. The method does not pause the channel. Pending notifications
must be serviced before unbinding it. The [GB100 RAMFC reference](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/inc/swref/published/blackwell/gb100/dev_ram.h)
assigns `INTR_NOTIFY_CTRL` to word 19. [UNKNOWN] The GB202 RAMFC field
layout and the mapping from a channel's notification to its engine's
non-stall vector are unconfirmed. Verify a single isolated release against
the leaf before and after the method, the R570.144 engine notification
subtree range and the delivered MSI-X entry. A host allocation of entry 1
alone does not establish that route.

### Display front-end interrupt registers

[VENDOR-HEADER] NVIDIA's
[DISPv05_02 register reference](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/inc/swref/published/disp/v05_02/dev_disp.h)
puts `EN1_HEAD_TIMING(h)` at `0x611ef0 + 4*h`, with `LAST_DATA` at bit 1.
The [DISPv05_01 reference](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/inc/swref/published/disp/v05_01/dev_disp.h)
gives `FE_INTR_RETRIGGER(k)` at `0x611f30 + 4*k`. Writing bit 0 triggers
the selected line. [COMMUNITY-RE] The GB202 low-latency line is `k = 1`
(`0x611f34`). A retrigger does not clear pending source bits.

[VENDOR-HEADER] The [GV100 display manual](https://nvidia.github.io/open-gpu-doc/manuals/volta/gv100/dev_display_withoffset.ref.txt)
and [DISPv04_01 reference](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/inc/swref/published/disp/v04_01/dev_disp.h)
distinguish the following front-end events. [PROVISIONAL] Their use on
GB202 requires confirming the corresponding event on the owned head `h`
or window `w`. Dispatch and summary registers are read-only.

| Event | W1C status (BAR0) | Dispatch bit at `0x611a00` | Additional indication | Source |
|---|---|---|---|---|
| Head timing | `0x611800 + 4*h`, bit 2 VBLANK, bit 1 LAST_DATA | `h` | The matching enable bits in the GV100 timing mask are 2 and 1 | GV100 |
| Window awaken | `0x611858`, bit `w` | 22 | `0x611c30` bit 8 AWAKEN | GV100 |
| Window semaphore | `0x611868`, bit `w` | 26 | `0x611c30` bit 9 WIN_SEM | DISPv04_01 |
| Raster semaphore | `0x611800 + 4*h`, bits 16 through 21 | — | `0x611c00 + 4*h` is the head timing summary | DISPv04_01 |

[UNKNOWN] Confirm EN1 bit 2 on GB202 and distinguish VBLANK from LAST_DATA
against the head's scan-line and blanking state. The Window release method
`0x020c` bit 14 selects `WRITE_AWAKEN`. Which window status it asserts, its
EN1 mask and the route from `DISP_LOW` to MSI-X need a single-window
measurement with a known release value. An interrupt may cover several
events. Only owned, observed pending bits are candidates for acknowledgement.
Completion still depends on the matching semaphore payload or notifier state.

## HDMI modeset above 60 Hz (TMDS and FRL)

[VENDOR-HEADER] Control IDs, field order, method offsets and enum values in this
section come from MIT `open-gpu-kernel-modules` tag `570.144` (`ctrl0073specific.h`,
`ctrl0073dfp.h`, `ctrlc372chnc.h`, `nvdisptypes.h`, `cl2080_notification.h`,
`nvHdmiFrlCommon.h`, `clca71.h`, `clca73.h`, `clca7d.h`). Byte sizes and field
offsets are computed from that field order with x86-64 C alignment (`NvBool` and
`NvU8` 1 byte, enums 4 bytes). Order (b) has been issued on GB202 up to `0x73029a`,
which fails; see "Training result on GB202".
The headers were read through a page-summarising fetch, not a local copy. The
`0x73029a` and `0xc3720101` layouts were confirmed by a second read, and the five
controls named below the control table against Nouveau. Assert `size_of` and field
offsets in the driver for every struct, and treat a non-OK status on first use of any
other layout as a possible layout error.

[COMMUNITY-RE] Ordering comes from two MIT clients of the same firmware interface:
the 570.144 `nvidia-modeset` client (below: "vendor client") and Linux Nouveau
(`r535/disp.c`, `gb202.c`, `headca7d.c`, `coreca7d.c`, `dispnv50/disp.c`, and the
2026 HDMI FRL patch series, tested by its author on GA106, not on GB202).

### Division of work: GSP-RM or client

| Task | Owner | Evidence |
|---|---|---|
| FRL link training, including the sink's SCDC training registers | **GSP-RM**, inside control `0x73029a` | [VENDOR-HEADER] the control is documented as performing the training; its export flag is `0x40` (route to physical RM) |
| TMDS scrambling and 1/40 clock ratio above 340 MHz, source side | **GSP-RM**, from the sink caps sent earlier | [PROVISIONAL] neither client programs the SOR scrambler over GSP |
| TMDS scrambling and clock ratio, sink side (SCDC `0x20`) | **GSP-RM** for the vendor client | [PROVISIONAL] no SCDC write was found in the vendor client files read; Nouveau also writes SCDC `0x20` itself before the core `UPDATE`. Read back SCDC `0x20`/`0x21` to settle it |
| Supervisor 1/2/3 sequence, PLL and SOR programming | **GSP-RM** | [COMMUNITY-RE] Nouveau's GSP function table has no supervisor handler and skips the register setup that enables those interrupts |
| Mode choice, FRL rate choice, fallback | **Client** | [COMMUNITY-RE] both clients |
| AVI InfoFrame and General Control Packet | **Client**, by register | [COMMUNITY-RE] both clients |

[COMMUNITY-RE] Physical RM reports modeset start and end with GSP event `0x1011`
(`DISPLAY_MODESET`). The CPU side uses it only to update ISO bandwidth requests.
[PROVISIONAL] A discrete-GPU client can log it and continue.

### HDMI controls on class `0x0073`

All are little-endian. "Dir" is the direction of the data field.

| Control ID | Identifier (`NV0073_CTRL_CMD_*`) | Bytes | Dir | Parameter layout |
|---|---|---:|---|---|
| `0x730273` | `SPECIFIC_SET_HDMI_ENABLE` | 12 | in | `+0x00 subDeviceInstance` (**`u8`**, +3B pad), `+0x04 displayId`, `+0x08 enable` (`u8`: `0`/`1`, +3B pad) |
| `0x730274` | `SPECIFIC_CTRL_HDMI` | 12 | in | `+0x00 subDeviceInstance` (**`u8`**), `+0x04 displayId`, `+0x08 bEnable` (`u8`). Vendor client issues it with `1` when it sends a General Control Packet that clears AVMUTE |
| `0x730275` | `SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM` | 12 | in | `+0x00 subDeviceInstance` (**`u8`**), `+0x04 displayId`, `+0x08 mute` (`u8`: `0`/`1`) |
| `0x730288` | `SPECIFIC_SET_OD_PACKET` | 60 | in | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 transmitControl`, `+0x0c packetSize`, `+0x10 targetHead`, `+0x14 bUsePsrHeadforSdp` (`u8`), **`+0x15 aPacket[36]`** (+3B trailing pad) |
| `0x730289` | `SPECIFIC_SET_OD_PACKET_CTRL` | 16 | in | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 type` (packet type byte), `+0x0c transmitControl` |
| `0x73028a` | `SPECIFIC_GET_PCLK_LIMIT` | 20 | out | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 pclkLimit`, `+0x0c orPclkLimit`, `+0x10 vbPclkLimit` (kHz) |
| `0x730293` | `SPECIFIC_SET_HDMI_SINK_CAPS` | 12 | in | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 caps` (bits below) |
| **`0x73029a`** | **`SPECIFIC_SET_HDMI_FRL_CONFIG`** | **16** | in/out | `+0x00 subDeviceInstance`, `+0x04 displayId`, **`+0x08 data`** (in: requested rate in bits `2:0`, all other bits `0`; out: resulting rate), **`+0x0c bFakeLt`** (`u8`, in), **`+0x0d bLtSkipped`** (`u8`, out, +2B pad) |
| `0x7302a2` | `SPECIFIC_GET_HDMI_GPU_CAPS` | 8 | out | `+0x00 subDeviceInstance`, `+0x04 caps` (bits `2:0` maximum FRL rate code) |
| `0x7302a4` | `SPECIFIC_DISPLAY_CHANGE` | 16 | in | `+0x00 subDeviceInstance`, `+0x04 newDevices` (display mask), `+0x08 properties` (`0`; bit 0 `SPANNING` is defined but unused), `+0x0c enable` (`1 = START`, `0 = END`) |
| `0x7302a6` | `SPECIFIC_GET_HDMI_SCDC_DATA` | 12 | out | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 offset` (`u8`, in), `+0x09 data` (`u8`, out, +2B pad). One byte per call; read only |
| `0x7302a8` | `SPECIFIC_GET_HDMI_FRL_CAPACITY_COMPUTATION` | 132 | in/out | See "FRL capacity" |
| `0x731152` | `DFP_ASSIGN_SOR` | 80 | in/out | `+0x00 subDeviceInstance`, `+0x04 displayId`, `+0x08 sorExcludeMask` (`u8`), `+0x0c slaveDisplayId`, `+0x10 forceSublinkConfig`, `+0x14 bIs2Head1Or` (`u8`), `+0x18 sorAssignList[4]`, `+0x28 sorAssignListWithTag[4]` (8 B each: `displayMask`, `sorType` `0=NONE, 1=SINGLE, 2=2H1OR_PRIMARY, 3=2H1OR_SECONDARY`), `+0x48 reservedSorMask` (`u8`), `+0x4c flags` (`0:0 AUDIO` `0=DEFAULT, 1=OPTIMAL`; `1:1 ACTIVE_SOR_NOT_AUDIO_CAPABLE`) |

[COMMUNITY-RE] The layouts of `0x730273`, `0x730275`, `0x730288`, `0x730293` and
`0x731152` also match Nouveau's independently maintained copies.

[VENDOR-HEADER] FRL rate code, used by every FRL field in this section: `0 = NONE`,
`1 = 3 lanes x 3 Gbps`, `2 = 3 x 6`, `3 = 4 x 6`, `4 = 4 x 8`, `5 = 4 x 10`,
`6 = 4 x 12`.

[VENDOR-HEADER] `SET_HDMI_SINK_CAPS` `caps` bits: `0:0` TMDS clock above 340 MHz
supported; `1:1` scrambling at or below 340 MHz supported; `2:2` SCDC supported;
`5:3` maximum FRL rate code; `6:6` DSC 1.2 supported; `9:7` maximum FRL rate code
with DSC. [COMMUNITY-RE] The vendor client fills them from the HDMI Forum EDID
block: bit 0 when `Max_TMDS_Character_Rate > 0`, bit 1 from `LTE_340Mcsc_scramble`,
bit 2 from `SCDC_Present`, and bits `5:3` from `Max_FRL_Rate`. It sends the control
at connect time, before any mode is set.

[VENDOR-HEADER] `SET_OD_PACKET` `transmitControl`: `0:0 ENABLE`, `1:1 OTHER_FRAME`,
`2:2 SINGLE_FRAME`, `3:3 ON_HBLANK`, `4:4 IMMEDIATE`, `5:5 VIDEO_FMT`
(`0 = SW_CONTROLLED`), `9:8 GEN_INFOFRAME_MODE`, `31:31 RESERVED_LEGACY_MODE`.

**Traps in `0x73029a`:**

1. [VENDOR-HEADER] A failed training is documented to return **`NV_OK` with `data`
   rate `NONE`**. The only other documented statuses are `NV_ERR_NOT_SUPPORTED`
   (`0x56`, GPU or sink without FRL) and `NV_ERR_INVALID_ARGUMENT` (`0x1f`).
   [VERIFIED-HW] GB202 also returns the undocumented `0x65` (`NV_ERR_TIMEOUT`). The
   vendor packet library checks only the status. Check the status **and** that the
   returned `data & 7` equals the requested rate.
2. [VENDOR-HEADER] `bLtSkipped = 1` means training was skipped because the
   configuration did not change. It is not a failure by itself.
3. [COMMUNITY-RE] Nouveau's 2026 series uses a struct with two more flag bytes
   (`bDoNotSkipLt`, `bLinkAssessmentOnly`). They do **not** exist in 570.144. Four
   flag bytes also fit in 16 bytes, so a wrong layout would pass a size check. Newer
   vendor headers have the same four: `+0x0c bFakeLt`, `+0x0d bDoNotSkipLt`,
   `+0x0e bLtSkipped`, `+0x0f bLinkAssessmentOnly`. On 570.144 leave `+0x0d` zero on
   input; it is the `bLtSkipped` output.
4. [PROVISIONAL] The control can block for a long time, because training waits on the
   sink (see "Sink-side training sequence"). Allow several seconds for this one RPC.
5. [VENDOR-HEADER] **`data` has no FFE, lane-pattern or link-status bits**, in 570.144
   or in the newest public header. The rate in bits `2:0` is its only field.
   [COMMUNITY-RE] Both clients send the bare rate code, so a zero upper part does not
   restrict FFE. [PROVISIONAL] RM picks the FFE limit that it writes to SCDC `0x31`.
6. [VENDOR-HEADER] The documentation states no precondition on SOR attach, head or
   clocks, only that the rate must not exceed the sink caps sent earlier.
   [COMMUNITY-RE] Newer vendor drivers also train a display that has no active head, at
   hotplug, and never train for assessment while it is active in TMDS. In 570.144 the
   same hotplug path first takes a temporary SOR assignment. [PROVISIONAL] So training
   needs an assigned SOR but no running head.

### GPU and SOR capability reads

[VENDOR-HEADER] In the capabilities aperture (BAR0 `0x640000`, `clca73.h`):

| BAR0 offset | Field |
|---|---|
| `0x640144 + s*8` | `SOR_CAP(s)`: `8:8 SINGLE_TMDS_A`, `9:9 SINGLE_TMDS_B`, `11:11 DUAL_TMDS`, **`28:28 HDMI_FRL`**, `29:29 HDMI_FRL_YUV422` |
| `0x640608 + s*4` | `SOR_CLK_CAP(s)`: `23:16 TMDS_MAX`, `7:0 DP_MAX`. [COMMUNITY-RE] `TMDS_MAX` is in 10 MHz units |
| `0x640020` | `SYS_CAPC`: `7:0 TILE_EXISTS(i)`, `15:8 TILE_SUPPORT_MULTI_TILE(i)` |
| `0x6405e8 + h*4` | [PROVISIONAL] `HEAD_CLK_CAP(h)`: `7:0 PCLK_MAX`, 10 MHz units. Absent from `clca73.h`; the vendor client applies it as a fallback definition |

[COMMUNITY-RE] The vendor client's `0xca7x` backend marks HDMI FRL as supported and
only asserts that `SOR_CAP` bit 28 agrees, so check bit 28 of the SOR in use.
Usable FRL rate = the lower of `GET_HDMI_GPU_CAPS` and the sink's `Max_FRL_Rate`.

### Core channel methods beyond the earlier table

[VENDOR-HEADER] `h` is the head (stride `0x800`), `t` the tile (stride `0x200`):

| Method | Identifier (`NVCA7D_*`) | Bitfields |
|---|---|---|
| `0x2014 + h*0x800` | `HEAD_SET_CONTROL_OUTPUT_SCALER` | `2:0 VERTICAL_TAPS`, `6:4 HORIZONTAL_TAPS` (`1=TAPS_2, 4=TAPS_5`) |
| `0x2018 + h*0x800` | `HEAD_SET_DITHER_CONTROL` | `0:0 ENABLE`, `2:2 OFFSET_ENABLE`, `5:4 BITS` (`1=TO_8`), `10:8 MODE`, `13:12 PHASE` |
| `0x201C + h*0x800` | `HEAD_SET_PIXEL_CLOCK_CONFIGURATION` | `0:0 NOT_DRIVER`, `4:4 HOPPING`, `9:8 HOPPING_MODE` (`0=VBLANK`) |
| **`0x2028 + h*0x800`** | **`HEAD_SET_PIXEL_CLOCK_FREQUENCY_MAX`** | `30:0 HERTZ`, `31:31 ADJ1000DIV1001` |
| `0x2060 + h*0x800` | `HEAD_SET_TILE_MASK` | `7:0 TILE` (bit per tile, `0 = NONE`) |
| `0x2078 + h*0x800` | `HEAD_SET_OVERSCAN_COLOR` | `9:0 RED_CR`, `19:10 GREEN_Y`, `29:20 BLUE_CB` |
| `0x2080 + h*0x800` | `HEAD_SET_HDMI_CTRL` | `2:0 VIDEO_FORMAT` (`0=NORMAL, 1=EXTENDED, 2=STEREO3D`), `11:4 HDMI_VIC` |
| **`0x20C4 + h*0x800`** | **`HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI_MAX`** | `3:0 HERTZ` |
| `0x2194 + h*0x800` | `HEAD_SET_SW_SPARE_A` | `31:0 CODE` (vendor client: reference clock preference) |
| **`0x2218 + h*0x800`** | **`HEAD_SET_MIN_FRAME_IDLE`** | `14:0 LEADING_RASTER_LINES`, `30:16 TRAILING_RASTER_LINES` |
| `0x2240 + h*0x800` / `0x229C + h*0x800` | `HEAD_SET_OCSC0CONTROL` / `OCSC1CONTROL` | `0:0 ENABLE` |
| `0x2280 + h*0x800` | `HEAD_SET_OLUT_CONTROL` | `0:0 INTERPOLATE`, `1:1 MIRROR`, `3:2 MODE` (`0=SEGMENTED, 1=DIRECT8, 2=DIRECT10`), `18:8 SIZE` |
| `0x215C + h*0x800` | `HEAD_SET_SURFACE_ADDRESS_LO_OLUT` | `31:4 ADDRESS_LO`, `3:2 TARGET`, `0:0 ENABLE` (HI at `0x2158`) |
| `0x22D4 + h*0x800` | `HEAD_SET_DSC_CONTROL` | `0:0 ENABLE`, `3:3 AUTO_RESET`, `4:4 FULL_ICH_ERR_PRECISION`, `5:5 FORCE_ICH_RESET`, `15:6 FLATNESS_DET_THRESH` |
| `0x22D8 + h*0x800` | `HEAD_SET_DSC_PPS_CONTROL` | `0:0 ENABLE`, `2:1 LOCATION`, `10:3 SIZE`, `11:11 FREQUENCY` |
| `0x22DC` / `0x22E0 + n*4` (`+ h*0x800`) | `HEAD_SET_DSC_PPS_HEAD` / `PPS_DATA0..31` | Header bytes / 32 PPS dwords |
| `0x2368` / `0x236C` (`+ h*0x800`) | `HEAD_SET_HDMI_DSC_HCACTIVE` / `HCBLANK` | `15:0 BYTES`, `31:16 TRI_BYTES` / `15:0 WIDTH` |
| `0x6000 + t*0x200` | `TILE_SET_TILE_SIZE` | `14:0 START`, `30:16 WIDTH` |

[VENDOR-HEADER] **`HEAD_SET_RASTER_VERT_BLANK2` does not exist on `0xca7d`.** The
header defines nothing at `0x2074 + h*0x800`; do not write it. (Second-field
blanking survives only as an IMP input, ignored for progressive rasters.)

[COMMUNITY-RE] **Raster encoding.** Both clients agree. The raster starts at the
leading edge of sync, and blank/sync positions are stored minus one. With front
porch `fp`, sync `sw`, back porch `bp`, active `act` on each axis:

- `RASTER_SIZE = fp + sw + bp + act` (no minus one)
- `SYNC_END = sw - 1`
- `BLANK_END = sw + bp - 1`
- `BLANK_START = sw + bp + act - 1`
- `MIN_FRAME_IDLE` for an unscaled full-active image: `LEADING = vsw + vbp`
  (minimum 2), `TRAILING = vfp`
- `HERTZ` (low 31 bits) at `0x200C` and `0x2028`; `hz >> 31` at `0x20C0` and
  `0x20C4`. Write all four.

[COMMUNITY-RE] **Required for uncompressed 8 bpc RGB, progressive:**

| Method | Value |
|---|---|
| `0x2064`, `0x2068`, `0x206C`, `0x2070` | Raster, as above |
| `0x200C`, `0x20C0`, `0x2028`, `0x20C4` | Pixel clock and maximum, both equal to the mode's clock; `ADJ1000DIV1001 = 0` |
| `0x2004` | `PIXEL_DEPTH = 4` (`24_444`), sync polarities from the mode, `CRC_MODE = 1`, `COLOR_SPACE_OVERRIDE = 0`, **`EXT_PACKET_WIN = 0x3F`** |
| `0x2008` | `0` (progressive, no lock) |
| `0x2020` | The RM display ID |
| `0x0300 + s*0x20` | `OWNER_MASK = 1 << h`; **`PROTOCOL = 1`** (`SINGLE_TMDS_A`) for HDMI TMDS at any rate, **`PROTOCOL = 0xC`** for HDMI FRL; `DE_SYNC_POLARITY = 0`; `PIXEL_REPLICATE_MODE = 0` |
| `0x22D4`, `0x22D8` | `ENABLE = 0` (DSC and PPS off) |

[PROVISIONAL] Written by the vendor client but not by Nouveau, hence recommended and
probably not mandatory: `0x2218` `MIN_FRAME_IDLE`, `0x2080 = 0`, `0x201C = 0`,
`0x2078 = 0`. Firmware may have left a 60 Hz `MIN_FRAME_IDLE` armed, so write it.

[COMMUNITY-RE] **Need no change when only the refresh rate changes:** viewport,
head and window usage bounds, window ownership, PROCAMP, OCSC0/OCSC1, and the
output LUT. Both clients keep a LUT or CSC configuration that was already valid.

[COMMUNITY-RE] **Tiles.** Hardware defaults tile `n` to head `n` and physical window
`n` to window `n`. The vendor client warns that a tile or physical window assigned
to two heads or windows hangs the display engine (XID 56), and that ownership of an
active head's tiles cannot change in a single update. With one tile keep the
existing assignment. `TILE_SIZE` (`START = 0`, `WIDTH = hactive`) depends on width
only, and Nouveau writes `0`.

### Timing vectors for 3440 x 1440

[PROVISIONAL] Computed from the CVT-RB v2 formula below, for testing the encoder.
Use the monitor's own EDID timing on hardware. `HI` is `0` in every row, and
`SYNC_END = (31, 7)`, `BLANK_END = (71, 13)`, `BLANK_START = (3511, 1453)`.

| Refresh | `RASTER_SIZE` | Pixel clock (Hz) | `MIN_FRAME_IDLE` (lead, trail) | 8 bpc link |
|---:|---|---:|---|---|
| 100 | 3520 x 1510 | `531520000` (`0x1fae5a00`) | 14, 56 | **TMDS** (< 600 MHz) or FRL 3 x 6 |
| 120 | 3520 x 1525 | `644160000` (`0x26651a00`) | 14, 71 | FRL 3 x 6 (1.5 % margin), prefer 4 x 6 |
| 144 | 3520 x 1543 | `782115000` (`0x2e9e20b8`) | 14, 89 | FRL 4 x 6 |
| 240 | 3520 x 1619 | `1367731000` (`0x5185eb38`) | 14, 165 | FRL 4 x 10 (5.7 % margin) |

[PROVISIONAL] **A 100 Hz TMDS mode is a useful first modeset:** it exercises the
timing, scrambling and SCDC path above 340 MHz without FRL, if the EDID offers it
and `Max_TMDS_Character_Rate * 5 MHz` covers its clock.

### Modeset order (a): HDMI TMDS up to 600 MHz

[COMMUNITY-RE] TMDS clock = pixel clock x bpc / 8 for RGB. TMDS is used while this is
at or below `SOR_CLK_CAP.TMDS_MAX`; FRL is used strictly above it.

1. Once per connection: read the EDID, then send `SET_HDMI_SINK_CAPS` (`0x730293`).
2. Run the IMP query (see below).
3. Optional: `DISPLAY_CHANGE` (`0x7302a4`) with `enable = 1`. Only the vendor client
   sends it, and it ignores a failure.
4. `DFP_ASSIGN_SOR` (`0x731152`) when `GET_CAPS_V2` reports the SOR crossbar
   (`capsTbl[1] & 0x08`). Use the SOR it returns. To keep the display on its current
   SOR `s`, send `sorExcludeMask = ~(1 << s)`, as the vendor client does when it
   restores cached assignments on resume.
5. `SET_HDMI_ENABLE` (`0x730273`) with `enable = 1`.
6. Stage the core methods above with `PROTOCOL = 1`, then the notifier and
   interlock flags, then `UPDATE` (`0x0200`) with `RELEASE_ELV = 1`,
   `SPECIAL_HANDLING = 0` and **`INHIBIT_INTERRUPTS = 0`**. Write `PUT`.
7. Wait for the core notifier `FINISHED`. GSP-RM runs the supervisor sequence
   between the `UPDATE` and this point.
8. Write the AVI InfoFrame. Optional: `DISPLAY_CHANGE` with `enable = 0`.
9. Above 340 MHz, read SCDC `0x20` (expect `0x03`) and `0x21` (expect bit 0 set).

[COMMUNITY-RE] A TMDS-to-TMDS change needs **no separate detach update** in the
vendor client. Everything goes in one core `UPDATE`. The 2026 Nouveau series is more
careful: it sends a separate disable flush for every connector whose sink advertises
an FRL rate, even in TMDS mode. If the single update fails on this monitor, use the
detach update of order (b) step 2 first.

### Modeset order (b): HDMI FRL

[COMMUNITY-RE] If **either the old or the new** mode uses FRL, the vendor client
detaches the head in its own update first:

1. Sink caps (with the FRL rate in bits `5:3`), IMP and capacity check, as above. Both
   clients send the sink caps at connector detection, not inside the modeset. The
   vendor client then sends `DISPLAY_CHANGE` with `enable = 1` and the new display
   mask, **before** the detach. Nouveau never sends it.
2. **Detach update.** Disable the window surface (`0xca7e` `0x0670` `ENABLE = 0`) and
   any armed cursor (`0xca7d` `0x2178 + h*0x800` `ENABLE = 0`), write
   `SOR_SET_CONTROL(s) = 0` (owner and protocol) and
   `HEAD_SET_DISPLAY_ID(h, 0) = 0`, then send an interlocked core `UPDATE` and wait
   for its notifier.
3. If the old mode was FRL: `SET_HDMI_FRL_CONFIG` with rate `NONE`, **after** the
   detach update has completed.
4. `DFP_ASSIGN_SOR`, then `SET_HDMI_ENABLE` with `enable = 1`.
5. Stage the timing methods, `PROTOCOL = 0xC`, the display ID and the window
   methods. Do not send `UPDATE` yet.
6. **`SET_HDMI_FRL_CONFIG`** with the chosen rate and `bFakeLt = 0`. GSP-RM trains the
   link now. Check the status and the returned rate.
7. Only after success: the interlocked core + window `UPDATE`, then wait for the
   notifier.
8. Write the AVI InfoFrame. Then audio, if used. The vendor client ends with
   `DISPLAY_CHANGE`, `enable = 0`, same mask.

[COMMUNITY-RE] **What the clients do not do before training.** Neither client's FRL
path writes the SCDC source version (`0x02`), clears SCDC `0x20`, waits for FLT ready,
or sends audio or OD packets first. Nouveau skips its own SCDC `0x20` write when it
selects FRL. [PROVISIONAL] The SCDC steps are therefore RM's. The vendor client makes
no clock or performance-state request on a discrete GPU: its bandwidth control is sent
only on SoC displays, and its only power call blocks GC6 entry. [VENDOR-HEADER]
`DISPLAY_CHANGE` is documented as announcing the change and doing the synchronization
it needs, with statuses `NV_OK` and `NV_ERR_INVALID_ARGUMENT`. Its export flag is
`0x40`, so physical RM serves it; what it does there is [UNKNOWN].

[COMMUNITY-RE] Nouveau agrees on the key point: it stages the SOR protocol, sends
`SET_HDMI_FRL_CONFIG`, and the core `UPDATE` follows. It also forces a separate
disable flush for FRL outputs.

**When training fails.** [COMMUNITY-RE] The vendor client makes up to six attempts at
the same rate. Only the `0x73029a` call is repeated, with identical parameters and no
delay, **and the head stays detached throughout**: no TMDS attach, rate `NONE` or new
SOR assignment in between. It then repeats the control with `bFakeLt = 1`, which
configures the GPU side without a trained sink, because driving a SOR with the FRL
protocol and no link configuration can hang. Nouveau makes one real attempt, then the
fake one. Neither lowers the rate at this point. The newest vendor driver keeps the
same six attempts. AMD's driver instead waits 200 ms before each retry.

[PROVISIONAL] A client that has not yet sent the attach `UPDATE` has a safer choice
than `bFakeLt`: send rate `NONE`, restage the last working TMDS timing with
`PROTOCOL = 1`, and commit that. Never send an attach `UPDATE` with `PROTOCOL = 0xC`
after a failed or unchecked training.

[VENDOR-HEADER] The sink can ask for retraining later. Subdevice notifier **`178`**
(`NV2080_NOTIFIERS_HDMI_FRL_RETRAINING_REQUEST`) reports it. [COMMUNITY-RE] Nouveau
answers by sending `SET_HDMI_FRL_CONFIG` again with the stored rate. It can be added
after the first light-up.

#### Sink-side training sequence

[COMMUNITY-RE] From the MIT AMD driver in Linux and Intel's 2026 i915 FRL series, which
train in the driver. RM's own steps and limits inside `0x73029a` are not public.

| Step | Source action | Sink signal awaited | Limit (AMD / Intel) |
|---|---|---|---|
| Prepare | AMD: write `0` to a nonzero rate in `0x31`; read sink version `0x01`; if it is `1`, write source version `0x02 = 1` | | |
| LTS:2 | | `0x40` bit 6 FLT ready | 220 ms / 250 ms |
| LTS:2 end | Transmit at base FFE level 0; write `0x31` = rate in `3:0`, highest FFE level in `7:4` (AMD `3`, Intel `0`) | | |
| LTS:3 | On each FLT update: read `0x41`/`0x42`, send the requested pattern per lane, clear the flag | `0x10` bit 5, until every lane requests `0` | 220 ms / 200 ms |
| LTS:P | Enable the FRL output without video | `0x10` bit 4 FRL start (bit 5 = retrain) | 200 ms / 200 ms |
| Failure | Write rate `0` to `0x31` | | |

[COMMUNITY-RE] Lane request codes with a special meaning: `0` training done, `0xE` next
FFE level, `0xF` lower the rate. In `0x31`, FFE `0` allows only the base level.

#### Training result on GB202

[VERIFIED-HW] With order (b), without `DISPLAY_CHANGE`, `0x73029a` returned RPC status
`0` and inner status `0x65` after about 221 ms. Several attempts at rates 3 and 5 gave
the same. Later, with the head back on TMDS, SCDC read `0x40 = 0x5e`, `0x31 = 0`,
`0x10 = 0`, `0x20 = 3`, and `0x21 = 0` 50 ms after the attach.

[PROVISIONAL] Reading of that result:

- About 220 ms fits **one** expired wait of 200 ms or more, not a chain of them.
- `0x5e` is FLT ready plus lanes 0-3 locked **without** clock detected. Lane 3 lock is
  an FRL state, so it may be left over from the attempt. The sink would then have seen
  the FRL signal, which points to LTS:3 or LTS:P rather than LTS:2. This is weak: the
  byte was read after the TMDS attach and has no baseline from before the attempt.
- `0x31 = 0` fits RM clearing the rate after a timeout.

[VERIFIED-HW] Second round. Order (b) with `DISPLAY_CHANGE` start before the detach and
end after the last attach, FLT ready (`0x40` bit 6) seen before training, up to six
attempts 200 ms apart with the head detached throughout, and in a later boot the FRL head
(`PROTOCOL = 0xC`, display ID, timing) staged on the core channel without `UPDATE` before
each attempt. Every attempt at rate 5 (4 x 10) and rate 3 (4 x 6) returned the same inner
`0x65` after 221 to 224 ms. GSP-RM posted about 90 identical NOCAT `ASSERT` records during
each attempt, one every 2.4 ms, and none between attempts. SCDC through `0x7302a6`:

| When | `0x01` | `0x02` | `0x10` | `0x20` | `0x21` | `0x31` | `0x40` | `0x41` | `0x42` |
|---|---|---|---|---|---|---|---|---|---|
| Firmware's 60 Hz TMDS mode, before the detach | `01` | `01` | `00` | `00` | `00` | `31` | `5e` | `00` | `00` |
| After a failed 4 x 10 attempt, detached | `01` | `01` | `00` | `00` | `00` | `35` | `5e` | `00` | `00` |
| After a failed 4 x 6 attempt, detached | `01` | `01` | `00` | `00` | `00` | `33` | `5e` | `00` | `00` |
| 85 Hz TMDS (458.5 MHz) armed, 500 ms later | `01` | `01` | `00` | `03` | `00` | `00` | `5e` | `00` | `00` |

[PROVISIONAL] Reading of the second round:

- `0x40 = 0x5e` on the working 60 Hz mode too, so it is the sink's resting state, not a
  leftover of training. FLT ready is set before training: LTS:2 passes.
- RM writes `0x31` itself (rate in `3:0`, FFE `3` in `7:4`): the end of LTS:2 happens.
- The sink never raises FLT update (`0x10` bit 5) and requests no pattern (`0x41`/`0x42`
  stay `0`), so it never enters LTS:3. Together with RM's assert on every poll this points
  to the GPU side not sending training patterns, not to the sink or the cable class: the
  vendor driver drove the same monitor model at 240.085 Hz over HDMI from another GB202 board.
- Neither `DISPLAY_CHANGE`, the wait for FLT ready, the retries nor a staged FRL head
  changes the result.
- **Never train under an armed TMDS head.** One `0x73029a` call (rate 3) with the head
  still armed with `PROTOCOL = 1` also returned `0x65`; the next core `UPDATE` never
  finished, and GSP-RM stopped answering RPCs until the next boot.

[VERIFIED-HW] Third round: one NOCAT record of each attempt decoded (event `0x1020`,
payload 1212 bytes, little-endian, every byte not listed is zero). The other records of an
attempt repeat it.

| Offset | Type | 4 x 10 attempts | 4 x 6 attempts |
|---:|---|---|---|
| `+0x008` | `u64` | `0x000981C5F949E7A0` | `0x000981C68800E460` |
| `+0x010` | `u32` | `5` | `5` |
| `+0x018` | text | `ASSERT` | `ASSERT` |
| `+0x020` | text | `NV_PGC6_AON_SECURE_SCRATCH_GROUP_05_0_GFW_BOOT_PROGRESS_N` | the same |
| `+0x060` | `u32` | `0x0174E2BE` | `0x0174E0F0` |
| `+0x0B0` | `u32` | `0x2C` | `0x2C` |
| `+0x0DC` | `u32` | `1` | `1` |

`+0x008` does not change between attempts at one rate; the two values are 2.394 s apart in
nanoseconds, as the first attempts at the two rates were. `+0x060` differs per rate.
BAR0 `0x118234` (`NV_PGC6_AON_SECURE_SCRATCH_GROUP_05`), read by the CPU right after each
refusal, was `0x00000000` every time. SCDC after the refusals was as in the second round.

[PROVISIONAL] Reading of the third round:

- The assert names its condition: the boot firmware (GFW) progress field, bits `7:0` of
  `0x118234`. RM checks it on every poll of the training, and it never reads complete, so
  RM never starts the pattern phase. This explains why the sink stays before LTS:3 and why
  rate, retries, `DISPLAY_CHANGE` and a staged head change nothing.
- `+0x008` is a time of first occurrence and `+0x060` a per-call-site or per-caller code.
- [UNKNOWN] Why the field is zero on this path while TMDS modes, 3D, copy and NVENC work.
  It is secure scratch, which a client must not write to get past the check.
- Measurement: log `0x118234` at the first BAR0 access after the firmware handoff, before
  any reset, then after each reset and after GSP-RM is up. A nonzero value that turns zero
  names the step that clears it.

Until then the GB202 driver keeps 60 Hz TMDS on this monitor and renders higher rates on a
virtual output only.

Measurements that separate the cases:

1. Read `0x40` on the working 60 Hz TMDS mode, before the detach, as the baseline.
   Done: `0x5e`, as above.
2. Right after the failure, **still detached**, read `0x01`, `0x02`, `0x10`, `0x20`,
   `0x31`, `0x40`, `0x41`, `0x42`. FLT ready clear: LTS:2. Nonzero `0x41`/`0x42`: LTS:3.
   Zero there with the lanes locked: LTS:P. RM or the sink may already have cleared them.
   Done: FLT ready set, no update flag, no requests, as above.
3. Send the control once with `bFakeLt = 1`. Success means the GPU side works and the
   sink handshake fails; `0x65` again means a GPU-side wait. Send rate `NONE` afterwards
   and never attach on it. Not yet done.
4. Decode one NOCAT record of the 90 an attempt posts: its assert names the failing poll.
   Done: the boot firmware progress field, third round above.

[COMMUNITY-RE] SCDC bytes for checking the result through `0x7302a6` (offsets also in
`ctrl0073specific.h`, bit meanings from Linux `drm_scdc.h`, and from the AMD driver for
FRL start): `0x10` update flags
(`4:4` FRL start, `5:5` FLT update), `0x20` TMDS configuration (`0:0` scrambling
enable, `1:1` clock ratio 1/40), `0x21` scrambler status (`0:0`), `0x31` `3:0` FRL
rate and `7:4` FFE levels, `0x40` status (`0:0` clock detected, `4:1` lanes 0-3
locked, `6:6` FLT ready, `7:7` DSC failure), `0x41`/`0x42` requested training
patterns per lane, `0x50..0x58` character error counters.

### IMP (is mode possible)

[COMMUNITY-RE] **Required by the vendor client, not by the firmware interface.** The
vendor client rejects a mode that IMP refuses. Nouveau never allocates `0xc372` and
modesets without it. [PROVISIONAL] The practical risk of skipping it is underflow or
a tile shortage at high pixel clocks, so query it above 60 Hz.

[COMMUNITY-RE] Allocate `NVC372_DISPLAY_SW` (`0xc372`) as a child of the **device**
with no parameters. [VENDOR-HEADER] `NVC372_CTRL_CMD_IS_MODE_POSSIBLE`
(`0xc3720101`) takes **2048 bytes (`0x800`)**. Zero the block, then:

| Byte offset | Type | Field | Value for one unscaled head |
|---:|---|---|---|
| `+0x000` | `u32` | `subdeviceIndex` | `0` |
| `+0x004` / `+0x005` | `u8` | `numHeads` / `numWindows` | `1` / `1` |
| `+0x008 + i*0x5c` | 92 B | `head[8]` | Head table below |
| `+0x2e8 + i*0x24` | 36 B | `window[32]` | Window table below |
| `+0x768` | `u32` | `options` | `0`; bit 0 `GET_MARGIN`, bit 1 `NEED_MIN_VPSTATE` |
| `+0x76c` | `u32` | `testMclkFreqKHz` | `0` |
| **`+0x770`** | `u8` | **`bIsPossible`** (out) | Nonzero = possible |
| `+0x771` | `u8[8]` | `bIsOSLDPossible` (out) | Ignore |
| `+0x77c`, `+0x780` | `u32` | `minImpVPState`, `minPState` (out) | Valid with option bit 1 |
| `+0x784`, `+0x788`, `+0x78c` | `u32` | `minRequiredBandwidthKBPS`, `floorBandwidthKBPS`, `minRequiredHubclkKHz` (out) | Informative |
| `+0x790`, `+0x7b0` | `u32[8]` | OSLD outputs | Ignore |
| `+0x7d0` | `u32` | `worstCaseMargin` (out, x `0x400`) | Valid with option bit 0 |
| `+0x7d4` | `u32` | `dispClkKHz` (out) | Display clock IMP selected |
| **`+0x7d8`** | `u32` | **`numTilingAssignments`** (out) | At least 1 when possible |
| `+0x7dc` | `u8[8]` | `tilingAssignments[i].numTiles` (out) | Entry 0 is mandatory, later ones optional |
| `+0x7e4` | 8 x 2 B | `tileList[i]`: `head` (index into `head[]`), `headDscSlices` (out) | One entry per tile needed |
| `+0x7f4`, `+0x7fc` | `char[8]`, `u8` | `worstCaseDomain` (out), `bUseCachedPerfState` (in) | `0` |

| `head[i]` offset | Type | Field | Value |
|---:|---|---|---|
| `+0x00` | `u8` | `headIndex` | `h` |
| `+0x04` | `u32` | `maxPixelClkKHz` | Pixel clock in kHz |
| `+0x08`, `+0x0c` | `u32` | `rasterSize` width, height | Same encoding as the core methods |
| `+0x10`, `+0x14` | `u32` | `rasterBlankStart` X, Y | Same |
| `+0x18`, `+0x1c` | `u32` | `rasterBlankEnd` X, Y | Same |
| `+0x20`, `+0x24` | `u32` | `rasterVertBlank2` yStart, yEnd | `0` |
| `+0x28..+0x34` | 4 x `u32` | master lock mode, master pin, slave lock mode, slave pin | `0`, `0x10`, `0`, `0x10` |
| `+0x38`, `+0x3c` | `u32` | `maxDownscaleFactorH`, `V` | `0x400` (1.0) |
| `+0x40` | `u8` | `outputScalerVerticalTaps` | `2` |
| `+0x41..+0x43` | `u8` | `bUpscalingAllowedV`, `bOverfetchEnabled`, `bLtmAllowed` | `0` |
| `+0x44`, `+0x46` | `u16` | `minFrameIdle` leading, trailing | As `MIN_FRAME_IDLE` |
| `+0x48` | `u8` | `lut` (`0=NONE, 1=257, 2=1025`) | `2` if the output LUT is allowed |
| `+0x49` | `u8` | `cursorSize32p` | `8` for 256 pixels, `0` for no cursor |
| `+0x4a` | `u8` | `tileMask` | `0` lets IMP choose; a nonzero mask forces the current tiles |
| `+0x4b`, `+0x4c` | `u8`, `u16` | `bEnableDsc`, `dscTargetBppX16` | `0` |
| `+0x50`, `+0x54` | `u32` | `possibleDscSliceCountMask`, `maxDscSliceWidth` | `0` |
| `+0x58..+0x5b` | `u8` | `bYUV420Format`, `bIs2Head1Or`, `bGetOSLDOutput`, `bDisableMidFrameAndDWCFWatermark` | `0` |

| `window[i]` offset | Type | Field | Value |
|---:|---|---|---|
| `+0x00`, `+0x04` | `u32` | `windowIndex`, `owningHead` | `w`, `h` |
| `+0x08`, `+0x0c` | `u32` | `formatUsageBound`, `rotatedFormatUsageBound` | `0x4` (4 bytes per pixel RGB), `0` |
| `+0x10` | `u32` | `maxPixelsFetchedPerLine` | The bound armed in `0x1010 + w*0x80` |
| `+0x14`, `+0x18` | `u32` | `maxDownscaleFactorH`, `V` | `0x400` |
| `+0x1c` | `u8` | `inputScalerVerticalTaps` | `2` |
| `+0x1d`, `+0x1e` | `u8` | `bUpscalingAllowedV`, `bOverfetchEnabled` | `0` |
| `+0x1f`, `+0x20` | `u8` | `lut`, `tmoLut` | `2` when the matching LUT is allowed |
| `+0x21` | `u8` | `surfaceLayout` (`0=PITCH_BLOCKLINEAR, 1=PITCH, 2=BLOCKLINEAR`, +2B pad) | `0` |

[COMMUNITY-RE] If assignment 0 needs `n > 1` tiles for the head, the client picks `n`
free tiles and programs `HEAD_SET_TILE_MASK`, `WINDOW_SET_PHYSICAL` with the same
number of bits, and `TILE_SET_TILE_SIZE` with width `ceil(hactive / n)` per tile (the
last takes the rest). [PROVISIONAL] A first driver can refuse such a mode.

### FRL capacity

[COMMUNITY-RE] FRL carries 16 data bits per 18-bit character. Further overhead comes
from the super block structure. These constants and steps are used by the MIT AMD
display driver in Linux (`dml1_frl_cap_chk.c`). The HDMI 2.1 specification itself is
not public and was not read.

- Characters per super block `S = 4 * 510 + lanes`.
- Overhead `= (lanes + 32 + 2.5) / S + 0.003`: **2.136 %** for 3 lanes, **2.184 %**
  for 4 lanes.
- Tolerances: pixel clock `+0.5 %`, link rate `-300 ppm`.

| Code | Link | Raw | After 16b/18b | Net of overhead and tolerance |
|---:|---|---:|---:|---:|
| 1 | 3 x 3 Gbps | 9 | 8.000 | 7.827 |
| 2 | 3 x 6 | 18 | 16.000 | 15.654 |
| 3 | 4 x 6 | 24 | 21.333 | 20.861 |
| 4 | 4 x 8 | 32 | 28.444 | 27.815 |
| 5 | 4 x 10 | 40 | 35.556 | 34.769 |
| 6 | 4 x 12 | 48 | 42.667 | 41.722 |

[COMMUNITY-RE] Uncompressed RGB check, with `R = link bps * (1 - 300e-6) / 18`
characters per second per lane and `k = bpc / 8`:

1. Line time `T = htotal / (pclk * 1.005)`. Characters per line
   `C = floor(T * R * lanes)`.
2. Audio packets per line `A = ceil(T * (audio_rate * layout_factor + 3000) * 1.001)`
   (`layout_factor = 0.25` for 2-channel LPCM; `A = 1` with no or 2-channel audio
   here).
3. Active tri-bytes `Ta = ceil(hactive * 3k / 3)`, blank tri-bytes
   `Tb = ceil(hblank * k)`.
4. **Blanking minimum: `Tb >= 32 + 32 * A`**, so at least 64 pixels at 8 bpc. CVT-RB
   v2's 80 pixels pass.
5. Minimum active time `1.5 * Ta / (lanes * R * (1 - overhead))`, minimum blank time
   `Tb / (lanes * R * (1 - overhead))`. The blank part of the line must cover its
   minimum. If the active part does not, it may borrow from blanking, at most
   **400 tri-bytes**.
6. Utilisation `(ceil(1.5 * Ta) + Tb - savings) / C` plus the overhead must not exceed
   1 (the driver tolerates 1.01), with
   `savings = floor(max(0, 7/8 * max(0, hblank*k - 32*(1 + A) - 7) - 4))`.

[COMMUNITY-RE] No FRL rule on `htotal` multiples was found in either client. The only
raster constraints found are the blanking minimum and the borrow limit.

[PROVISIONAL] Result for 3440 x 1440 with CVT-RB v2 timings, lowest rate that fits:

| Refresh | 8 bpc | 10 bpc |
|---:|---|---|
| 120 | 3 x 6 (margin 1.5 %) | 4 x 6 |
| 144 | 4 x 6 | 4 x 8 |
| 165 | 4 x 8 | 4 x 8 (2.8 %) |
| 200 | 4 x 8 (3.9 %) | 4 x 10 (4.1 %) |
| 240 | **4 x 10** (5.7 %) | 4 x 12 (2.2 %) |

Monitor timings with more blanking need more. A sink limited to 4 x 6 cannot run
240 Hz uncompressed and would need DSC.

[VENDOR-HEADER] **RM computes the same answer.** Control `0x7302a8` (132 bytes) is
also served by GSP-RM and should be the deciding check:

| Offset | Field |
|---:|---|
| `+0x00` | `cmd` (`u8`, +3B pad): `1 = UNCOMPRESSED_VIDEO`, `2 = COMPRESSED_VIDEO`, `3 = HAS_PRECAL_FRL_DATA`, `4`/`5` = get precalculated configuration, `6 = IS_FRL_DSC_POSSIBLE` |
| `+0x04` | `input`, 14 x `u32`: `numLanes` (`+0x04`), `frlBitRateGbps` per lane (`+0x08`), `pclk10KHz` (`+0x0c`), `hTotal` (`+0x10`), `hActive` (`+0x14`), `bpc` (`+0x18`), `pixelPacking` (`+0x1c`: `0=RGB, 1=YCbCr444, 2=YCbCr422, 3=YCbCr420`), `audioType` (`+0x20`: `0 = LPCM`, `3 = HBR`, `8 = none`), `numAudioChannels` (`+0x24`), `audioFreqKHz` (`+0x28`), then 4 DSC inputs (`+0x2c..+0x38`) |
| `+0x3c` | `result`: `frlRate` (`u32`), `bppTargetx16` (`u32`, `+0x40`), then `u8` flags `engageCompression` (`+0x44`), **`isAudioSupported` (`+0x45`)**, `dataFlowDisparityReqMet` (`+0x46`), `dataFlowMeteringReqMet` (`+0x47`), **`isVideoTransportSupported` (`+0x48`)**, +3B pad, then `triBytesBorrowed` (`+0x4c`), `hcActiveBytes`, `hcActiveTriBytes`, `hcBlankTriBytes`, `tBlankToTTotalX1k` (`+0x5c`) |
| `+0x60` | `preCalc`: `vic`, `packing`, `bpc`, `frlRate`, `bppX16` (`u32`), `bHasPreCalcFRLData` (`u8`, `+0x74`) |
| `+0x78` | `dsc`: `maxSliceCount`, `maxSliceWidth` (`u32`), `bIsDSCPossible` (`u8`, `+0x80`) |

[COMMUNITY-RE] The vendor client sets `cmd = 1`, starts at 3 x 3 and steps up to the
common maximum. It takes the first rate with both `isVideoTransportSupported` and
`isAudioSupported` set, rounding the pixel clock up to 10 kHz and using 2-channel
48 kHz LPCM if the sink's full audio does not fit.

### EDID: where the modes and limits are

[COMMUNITY-RE] Facts below come from the MIT parsers in 570.144
(`src/common/modeset/timing`) and Linux (`drm_edid.c`, `drm_displayid.c`), which
implement the public VESA and CTA formats. An 18-byte detailed timing descriptor has
a 16-bit clock in 10 kHz units, so it stops at 655.35 MHz. Faster modes must be in
DisplayID or CTA extended blocks.

**HDMI Forum block.** In a CTA extension (tag `0x02`, data blocks from byte 4 up to
the offset in byte 2). Either a vendor block (tag 3) with OUI `C4-5D-D8` (stored
`D8 5D C4`) or extended tag `0x79` (Sink Capability Data Block, two reserved bytes
in place of the rest of the OUI). Offsets count from the block's own header byte and
are the same for both. Check the block length before each read.

| Byte | Bits | Meaning |
|---:|---|---|
| 4 | `7:0` | Version (`1`) |
| 5 | `7:0` | `Max_TMDS_Character_Rate`, x 5 MHz; `0` = not above 340 MHz |
| 6 | `7`, `6`, `3` | `SCDC_Present`, `RR_Capable`, `LTE_340Mcsc_scramble` |
| 7 | `7:4`; `2:0` | `Max_FRL_Rate` (codes `1..6` as above; newer sinks may report more); 4:2:0 deep colour |
| 8 | `1` | `ALLM` |
| 9, 10 | `5:0`; `7:6` + byte 10 | `VRR_min`; `VRR_max` (10 bits) |
| 11 | `7`, `6`, `3`, `2:0` | `DSC_1p2`, native 4:2:0, all bpp, 16/12/10 bpc |
| 12 | `7:4`; `3:0` | `DSC_Max_FRL_Rate`; maximum slices code |
| 13 | `5:0` | DSC total chunk size in KiB, minus 1 |

Extended tag `0x78` (two-byte payload) overrides the extension block count in EDID
byte 126.

**Where DisplayID timings sit:**

- **Extension block with tag `0x70`:** byte 0 = `0x70`; the section starts at byte 1
  with version/revision (`0x1x` = 1.x, `0x2x` = 2.x), section byte count `n`, product
  type, extension count; data blocks start at byte 5; the section checksum follows
  the `n` bytes (all section bytes sum to 0 mod 256); byte 127 is the EDID checksum.
  Each data block is tag, revision, payload length, payload.
- **CTA extended data block** (tag 7): the extended tag, one revision byte, then the
  descriptors. `0x22` = Type VII (exactly one 20-byte descriptor, block length 22),
  `0x23` = Type VIII codes, `0x2A` = Type X.
- **Block tags in a DisplayID section:** 1.x `0x03` = Type I. 2.x `0x22` = Type VII,
  `0x24` = Type IX, `0x2A` = Type X.

**Type I and Type VII descriptor (20 bytes).** Every numeric field is little-endian
and stored **minus one**:

| Offset | Field |
|---:|---|
| 0-2 | Pixel clock: **10 kHz** units in Type I, **1 kHz** units in Type VII |
| 3 | `7` preferred (Type VII revision 2: YCbCr 4:2:0 instead), `6:5` stereo, `4` interlaced, `3:0` aspect ratio |
| 4-5, 6-7 | Horizontal active, horizontal blank |
| 8-9 | `14:0` horizontal front porch, `15` hsync positive |
| 10-11 | Horizontal sync width |
| 12-13, 14-15 | Vertical active, vertical blank |
| 16-17 | `14:0` vertical front porch, `15` vsync positive |
| 18-19 | Vertical sync width |

Back porch = blank - front porch - sync.

**Type X descriptor** (6, 7 or 8 bytes; bits `6:4` of the block's revision byte give
the bytes beyond 6; the vendor parser accepts only 6 or 7 inside a CTA block). With
6 bytes there is no high refresh part or extra vertical blank, and the v3 selector
alone means 160 pixels of horizontal blank:

| Offset | Bits | Field |
|---:|---|---|
| 0 | `2:0` | Formula: `0` CVT, `1` CVT-RB, `2` CVT-RB v2, `3` CVT-RB v3 |
| 0 | `3`, `4`, `7` | Early vsync (v3); rate x 1000/1001 (v2) or blanking selector (v3); YCbCr 4:2:0 |
| 1-2, 3-4 | | Horizontal and vertical active, minus 1 |
| 5 | `7:0` | Refresh in Hz, minus 1 (low 8 bits) |
| 6 | `1:0` | Refresh bits `9:8` |
| 6 | `4:2`, `7:5` | v3: horizontal blank step `d`; additional vertical blank time, x 35 us |
| 7 | `0` | Short minimum: 300 us base and x 20 us steps instead of 460 us and x 35 us |

**CVT-RB v2.** Horizontal blank 80 (front 8, sync 32, back 40). Vertical sync 8, back
porch 6, front porch at least 1. With `M = 460` us and integer refresh `r`:
`vblank = max(15, floor(M*V*r / (1e6 - M*r)) + 1)`;
`pclk_kHz = floor(r * (V + vblank) * (H + 80) / 1000)` (or `/ 1001`).

**CVT-RB v3.** Refresh is raised by 350 ppm: `r' = r * 1.00035`. Horizontal blank is
`80 + 8*d` with selector 0, or with selector 1 `160 + 8*d` for `d <= 5` and
`160 - 8*(d - 5)` for `d = 6, 7`; front 8, sync 32. Vertical blank time
`M = 460 + additional` us: `vblank = max(15, ceil(M*V*r' / (1e6 - M*r')))`. Pixel
clock rounds **up** to 1 kHz. Back porch is 6, or with early vsync about half the
blank (`floor(vblank / 2)`, limited to leave one front porch line). Check vector:
3440 x 1440 at 240 Hz, `d = 0`, no addition = 3520 x 1619, 1368210 kHz.
Both versions use positive hsync and negative vsync [PROVISIONAL].

### InfoFrames and packets

[COMMUNITY-RE] **AVI InfoFrame: rewrite it after a modeset.** The vendor client sends
it every frame for any HDMI sink. If colour format and range do not change, its
content does not depend on the refresh rate. [PROVISIONAL] A PC timing that is not a
CTA format uses VIC `0`, so a 60 to 240 Hz change leaves the packet identical and a
missing rewrite should not blank the picture.

[VENDOR-HEADER] Registers are in the SF user block. [COMMUNITY-RE] On GB202 it is at
BAR0 `0x6f0000` with stride `0x400` per head:

| BAR0 (`+ h*0x400`) | Register | Fields |
|---|---|---|
| `0x6f0000` | `AVI_INFOFRAME_CTRL` | `0:0 ENABLE`, `9:9 CHKSUM_HW` |
| `0x6f0004` | `AVI_INFOFRAME_STATUS` | `0:0 SENT` |
| `0x6f0008` | `HEADER` | `HB0`, `HB1`, `HB2` from bit 0 (`82 02 0D` for AVI version 2) |
| `0x6f000c`, `0x6f0010` | `SUBPACK0_LOW`, `_HIGH` | `PB0..PB3`, `PB4..PB6` (`PB0` is the checksum) |
| `0x6f0014`, `0x6f0018` | `SUBPACK1_LOW`, `_HIGH` | `PB7..PB10`, `PB11..PB13` |
| `0x6f001c` | `SUBPACK2_LOW` | `PB14..PB17` |
| `0x6f0040`, `0x6f004c` | General Control Packet control, `SB0` | Control `0:0` enable; `SB0` `7:0`: `0x10` = clear AVMUTE, `0x01` = set AVMUTE |
| `0x6f0130 + j*8` | `GENERIC_INFOFRAME_CTRL(j)`, `j = 0..9` | `0:0 ENABLE`, `3:1 RUN_MODE`, `5:4 LOC`, `10:6 OFFSET`, `18:14 SIZE`, `22:22 BUSY`, `23:23 SENT` |

Order for AVI: clear `ENABLE`, write the header and subpacks, set `ENABLE`. For the
General Control Packet, Nouveau clears and sets control bit 0 and writes `SB0`
[PROVISIONAL: the exact place of the `SB0` write was not confirmed].

- [COMMUNITY-RE] **HDMI Forum vendor InfoFrame: optional.** Neither client sends one for
  a plain 2D RGB mode. ALLM and HDMI 3D use vendor frames; VRR uses an extended
  metadata packet.
- [COMMUNITY-RE] **AVMUTE: optional.** The vendor client sets the General Control
  Packet's AVMUTE flag from its audio enable path, not from the timing change. If
  firmware or the driver set AVMUTE, clear it after the new mode is up.
- [COMMUNITY-RE] **Audio: optional.** With no audio enabled, skip `0x730275` and
  `0x730288`.

### Gaps

[UNKNOWN] Open points, with the measurement that settles each:

1. **Who writes SCDC `0x20` for TMDS above 340 MHz.** [VERIFIED-HW] RM does: after an
   85 Hz mode at 458.5 MHz, `0x20 = 3`. That monitor still never set scrambler status
   (`0x21` bit 0) within 500 ms, so a client checks `0x21` before it keeps a mode above
   340 MHz, and goes back to the firmware's mode when it stays clear.
2. **Which step of `0x73029a` times out.** Narrowed: the sink never enters LTS:3 (see
   "Training result on GB202"), and RM's assert on every poll names the boot firmware
   progress field, which reads zero. Open: why it is zero, and measurement 3 there.
3. **Whether 570.144 accepts `0x7302a8` and `0xc3720101`** sent directly by a raw GSP
   client. [VERIFIED-HW] It does. `0x7302a8` answered video and audio supported for
   3440 x 1440 at 240.084 Hz over 4 x 10 and at 144.05 and 120.04 Hz over 4 x 6.
   `0xc3720101` (display software object `0xc372` under the device) answered possible with
   1 of 4 tiles at every rate, display clock 349,829 kHz at 1,399.31 MHz (240 Hz),
   200,043 kHz at 144 Hz, 164,758 kHz at 120 Hz and 114,626 kHz at 85 Hz.
4. **Whether FRL works without raising clocks first.** The vendor client excludes FRL
   when asked to stay at boot (P8) clocks, and gives no reason. No client step that
   raises clocks on a discrete GPU was found, so RM does it or it is not needed.
   [VERIFIED-HW] The GPU already reported its boost performance state before every
   attempt above, so low clocks are not the cause of that failure.
5. **RM's own FRL margins.** They are inside the firmware. The formula above is AMD's
   and may differ near the limit.
6. **FRL on GB202 over raw GSP.** The only non-vendor report found is on GA106, without
   `DISPLAY_CHANGE`. [VERIFIED-HW] On GB202, `DISPLAY_CHANGE` (16 bytes) is accepted at
   both ends of the modeset, and the EDID is read through RM (`0x730245`); training still
   fails as above. What the vendor client does that a raw client does not is open.
7. **i2cPort numbering and address format of `0x7302ac`** (`DISP_I2C_READ_WRITE`, 276
   bytes), needed only if gap 1 requires a client SCDC write.
8. **Whether the firmware-armed tile and physical-window assignment suits the new
   mode.** Read the armed mirror of `0x2060`, `0x6000 + t*0x200` and
   `0x1014 + w*0x80` before the first modeset.
9. **The monitor's own EDID.** [VERIFIED-HW] Read through RM: 23 modes, HDMI Forum
   `Max_TMDS_Character_Rate` 600 MHz and `Max_FRL_Rate` 6. Its 3440 x 1440 modes are
   240.084 Hz (1,399.31 MHz, needs 4 x 10), 144.05 Hz and 120.04 Hz (659.03 MHz, both
   4 x 6), 84.96 Hz (458.5 MHz, TMDS) and 60.02 Hz (320.01 MHz, the firmware's). The
   CVT-RB v2 rows above remain computed.
10. **Whether the AVI and General Control Packet registers survive a modeset.** Read
    `0x6f0000 + h*0x400` and `0x6f0040 + h*0x400` before and after.

## Blackwell 3D, Compute and Copy classes on GB202 (570.144)

[COMMUNITY-RE] NVIDIA 570.144 `gpuGetClassDescriptorList_GB202`, `gvisor/nvproxy`,
and Mesa NVK assign GB202 (consumer Blackwell, SM120) the **Blackwell B**
acceleration class set (whereas GB100 datacenter uses the `A` variants):

| Engine | GB202 class ID | NVIDIA 570.144 identifier | GB100 (`A`) / Ada reference |
|---|---|---|---|
| 3D Graphics | **`0xce97`** | `BLACKWELL_B` | `0xcd97` (`BLACKWELL_A`); `0xc997` (`ADA_A`) |
| Compute | **`0xcec0`** | `BLACKWELL_COMPUTE_B` | `0xcdc0` (`BLACKWELL_COMPUTE_A`); `0xc9c0` (`ADA_COMPUTE_A`) |
| Copy Engine (CE) | **`0xcab5`** | `BLACKWELL_DMA_COPY_B` | `0xc9b5` (`BLACKWELL_DMA_COPY_A`); `0xc8b5` (`HOPPER_DMA_COPY_A`) |
| GPFIFO Channel | **`0xca6f`** (and `0xc96f`) | `BLACKWELL_CHANNEL_GPFIFO_B` (and `_A`) | `0xc96f` (`_A`); `0xc86f` (`HOPPER_CHANNEL_GPFIFO_A`) |

### Critical GB202 (SM120) deltas vs Ada (`0xc997` / `0xc9c0`)

[COMMUNITY-RE] Based on NVIDIA `open-gpu-doc` (`classes/compute/clcdc0qmd.h`,
`classes/compute/clcec0.h`, `classes/3d/clce97.h`), Mesa NVK/NAK
(`src/nouveau/compiler/nak/sph.rs`, `src/nouveau/vulkan/nvk_cmd_dispatch.c`),
and `tinygrad` (`ops_nv.py`):

1. **QMD v5.0 (`QMDV05_00`, 384 bytes / `0x180`, 96 dwords):**
   - Compute launches on `0xcec0` require **QMD v5.0** (`QMD_MAJOR_VERSION = 5`,
     `QMD_MINOR_VERSION = 0`), expanded from 256 bytes (64 dwords) to **384
     bytes** (`0x180`, 96 dwords, bits `3071:0`).
   - All address and size fields use **explicit architectural right-shifts**:
     program entry address `>> 4` (`_SHIFTED4`, 16-byte units), program
     prefetch address `>> 8` (`_SHIFTED`, 256-byte units), constant buffer base
     `>> 6` (`_SHIFTED6`, 64-byte units), constant buffer size `>> 4`
     (`_SHIFTED4`, 16-byte units), shared memory size `>> 7` (`_SHIFTED7`,
     128-byte units), and unshifted 57-bit byte addresses on release semaphores.
2. **Shader Program Header (SPH) for 3D (`0xce97`):**
   - Retains the **128-byte** (`0x80`, 32 `u32` words) **SPH version 4**
     envelope (bits 9–5 of word 0 equal `4`), shared across Turing, Ada
     (`sm89`), and Blackwell (`sm120`), with SM120-specific control bitfields.
3. **SM120 SASS, bindless constant buffers, and MME:**
   - SM120 SASS remaps instruction opcodes and modifier fields relative to SM89
     (Ada); Ada SASS binaries are not binary-compatible with GB202.
   - Bindless constant buffer (`cbuf`) addressing diverged on Hopper/Blackwell
     relative to Ada.
   - MME (Macro Method Expander) microcode is class-specific (`0xce97`);
     submitting Ada MME binaries or `0xc997` methods to `0xce97` raises graphics
     exceptions.
4. **Release 570 GPFIFO channel allocation ABI (`NV_CHANNEL_ALLOC_PARAMS_V570`):**
   - Release 570 appends a trailing `tpcConfigID` (`u32`) field to
     `NV_CHANNEL_ALLOC_PARAMS`. Mixing R535/R550 channel allocation structs with
     570.144 GSP-RM mismatches parameter sizes.

### SM120 Compute (`0xcec0`) launch methods and `QMDV05_00` bit map

[VENDOR-HEADER] In MIT `open-gpu-kernel-modules` `620.85.02`, `clcec0.h`
declares `#define BLACKWELL_COMPUTE_B 0xCEC0` and inherits the Blackwell
compute method table from `clcdc0.h` (`BLACKWELL_COMPUTE_A`). Verbatim
QMD-launch and shader-setup method offsets and bitfields:

| Method byte offset | Identifier (`NVCDC0_*`) | Verbatim bitfields & enum values |
|---|---|---|
| `0x0000` | `SET_OBJECT` | `15:0` `CLASS_ID` (`0xcec0`); `20:16` `ENGINE_ID` |
| `0x021C` | `INVALIDATE_SHADER_CACHES` | `0:0` `INSTRUCTION`; `1:1` `LOCKS`; `2:2` `FLUSH_DATA`; `4:4` `DATA`; `12:12` `CONSTANT` (`0=FALSE, 1=TRUE`) |
| `0x0288` | `SET_QMD_VERSION` | `15:0` `CURRENT`; `31:16` `OLDEST_SUPPORTED` |
| `0x02A0` / `0x02A4` | `SET_SHADER_SHARED_MEMORY_WINDOW_A` / `B` | `A[16:0]` `BASE_ADDRESS_UPPER`; `B[31:0]` `BASE_ADDRESS` |
| `0x02B4` | `SEND_PCAS_A` | `31:0` `QMD_ADDRESS_SHIFTED8` (256-byte aligned QMD GPU VA `>> 8`; 40-bit VA ceiling) |
| `0x02B8` | `SEND_PCAS_B` | **`23:0` `FROM`**; **`31:24` `DELTA`** (PCAS increment window, not boolean flags) |
| `0x02BC` | `SEND_SIGNALING_PCAS_B` | **`0:0` `INVALIDATE`** (`0=FALSE, 1=TRUE`); **`1:1` `SCHEDULE`** (`0=FALSE, 1=TRUE`) |
| `0x02C0` | `SEND_SIGNALING_PCAS2_B` | **`3:0` `PCAS_ACTION`** (`0=NOP, 1=INVALIDATE, 2=SCHEDULE, 3=INVALIDATE_COPY_SCHEDULE, 6=INCREMENT_PUT, 7=DECREMENT_DEPENDENCE, 8=PREFETCH, 9=PREFETCH_SCHEDULE, 0xA=INVALIDATE_PREFETCH_COPY_SCHEDULE, 0xB=INVALIDATE_PREFETCH_COPY_FORCE_REQUIRE_SCHEDULING, 0xC=INCREMENT_DEPENDENCE, 0xD=INCREMENT_CWD_REF_COUNTER`); **`13:8` `SELECT`**; **`23:14` `OFFSET_MINUS_ONE`** |
| `0x02E4` / `0x02E8` / `0x02EC` | `SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A`/`B`/`C` | `A[7:0]` `SIZE_UPPER`; `B[31:0]` `SIZE_LOWER`; `C[8:0]` `MAX_SM_COUNT`, `C[23:16]` `MAX_PLURAL_TPC_GPC_COUNT`, `C[31:24]` `MAX_SINGLETON_TPC_GPC_COUNT` |
| `0x0310` | `SET_SPA_VERSION` | `7:0` `MINOR`; `15:8` `MAJOR` |
| `0x0318` | `SET_INLINE_QMD_ADDRESS_A` | `8:0` `QMD_ADDRESS_SHIFTED8_UPPER`; **`30:30` `INLINE_SIZE`** (`0=INLINE_256`, **`1=INLINE_384`** for `QMDV05_00`) |
| `0x031C` | `SET_INLINE_QMD_ADDRESS_B` | `31:0` `QMD_ADDRESS_SHIFTED8_LOWER` |
| `0x0320 + i*4` | `LOAD_INLINE_QMD_DATA(i)` | `31:0` `V` (inline 96-dword `QMDV05_00` upload) |
| `0x0790` / `0x0794` | `SET_SHADER_LOCAL_MEMORY_A` / `B` | `A[24:0]` `ADDRESS_UPPER`; `B[31:0]` `ADDRESS_LOWER` |
| `0x07B0` / `0x07B4` | `SET_SHADER_LOCAL_MEMORY_WINDOW_A` / `B` | `A[16:0]` `BASE_ADDRESS_UPPER`; `B[31:0]` `BASE_ADDRESS` |

[COMMUNITY-RE] Verbatim `NVCDC0_QMDV05_00` (`clcdc0qmd.h`) multi-word bit
ranges (`MW(hi:lo)`, where bit `b` sits in 32-bit little-endian word `b / 32`
at bit `b % 32`, total size **384 bytes = 96 dwords = 3,072 bits**):

| Field (`NVCDC0_QMDV05_00_*`) | `MW(hi:lo)` | Word (byte off) | Encoding / notes |
|---|---|---|---|
| `DEPENDENCE_COUNTER` | `MW(143:128)` | W4 (`+0x10`) | Initial dependence count (0 for immediate launch) |
| `QMD_GROUP_ID` | `MW(149:144)` | W4 (`+0x10`) | QMD scheduling group ID |
| `QMD_TYPE` | `MW(153:151)` | W4 (`+0x10`) | QMD type selector |
| `REQUIRE_SCHEDULING_PCAS` | `MW(158:158)` | W4 (`+0x10`) | Require PCAS scheduling |
| `RELEASE_ENABLE(i)` (`i = 0..2`) | `MW((288+i*16):(288+i*16))` | W9–W10 | Enable release semaphore `i` (bits 288, 304, 320) |
| `RELEASE_STRUCTURE_SIZE(i)` | `MW((290+i*16):(289+i*16))` | W9–W10 | 0 = 4-word / 1 = 1-word structure size (per `i`) |
| `RELEASE_MEMBAR_TYPE(i)` | `MW((291+i*16):(291+i*16))` | W9–W10 | Memory barrier scope on release `i` |
| `RELEASE_REDUCTION_ENABLE(i)` | `MW((292+i*16):(292+i*16))` | W9–W10 | Reduction enable on release `i` |
| `RELEASE_PAYLOAD64B(i)` | `MW((300+i*16):(300+i*16))` | W9–W10 | 64-bit semaphore payload flag on release `i` |
| `SASS_VERSION` | `MW(455:448)` | W14 (`+0x38`) | Target SASS architecture version byte |
| `API_VISIBLE_CALL_LIMIT` | `MW(456:456)` | W14 (`+0x38`) | Call stack limit selector |
| `SAMPLER_INDEX` | `MW(457:457)` | W14 (`+0x38`) | Independent vs via-header sampler indexing |
| `QMD_MINOR_VERSION` | `MW(467:464)` | W14 (`+0x38`) | Set to **`0`** |
| `QMD_MAJOR_VERSION` | `MW(471:468)` | W14 (`+0x38`) | Set to **`5`** |
| `INVALIDATE_TEXTURE_HEADER_CACHE` .. `INVALIDATE_SHADER_CONSTANT_CACHE` | `MW(472:472)` .. `MW(477:477)` | W14 (`+0x38`) | Per-cache invalidation bits (472 header, 473 sampler, 474 tex data, 475 shader data, 476 icache, 477 cbuf) |
| `RELEASE_SEMAPHORE0_ADDR_LOWER` | `MW(511:480)` | W15 (`+0x3c`) | Unshifted low 32 bits of semaphore 0 VA |
| `RELEASE_SEMAPHORE0_ADDR_UPPER` | `MW(536:512)` | W16 (`+0x40`) | Bits 56–32 of 57-bit semaphore 0 VA |
| `RELEASE_SEMAPHORE0_PAYLOAD_LOWER` | `MW(575:544)` | W17 (`+0x44`) | Low 32 bits of semaphore 0 release payload |
| `RELEASE_SEMAPHORE0_PAYLOAD_UPPER` | `MW(607:576)` | W18 (`+0x48`) | High 32 bits of semaphore 0 release payload |
| `RELEASE_SEMAPHORE1_ADDR_LOWER` | `MW(799:768)` | W24 (`+0x60`) | Unshifted low 32 bits of semaphore 1 VA |
| `RELEASE_SEMAPHORE1_ADDR_UPPER` | `MW(824:800)` | W25 (`+0x64`) | Bits 56–32 of 57-bit semaphore 1 VA |
| `RELEASE_SEMAPHORE1_PAYLOAD_LOWER` | `MW(863:832)` | W26 (`+0x68`) | Low 32 bits of semaphore 1 release payload |
| `RELEASE_SEMAPHORE1_PAYLOAD_UPPER` | `MW(895:864)` | W27 (`+0x6c`) | High 32 bits of semaphore 1 release payload |
| `RELEASE_SEMAPHORE2_ADDR_LOWER` .. `PAYLOAD_UPPER` | `MW(927:896)` .. `MW(1023:992)` | W28–W31 (`+0x70..+0x7c`) | Semaphore 2 VA (57-bit) and 64-bit payload |
| `PROGRAM_ADDRESS_LOWER_SHIFTED4` | `MW(1055:1024)` | W32 (`+0x80`) | Low 32 bits of `(program_va >> 4)` (16-byte units) |
| `PROGRAM_ADDRESS_UPPER_SHIFTED4` | `MW(1076:1056)` | W33 (`+0x84`) | Upper 21 bits of `(program_va >> 4)` (57-bit VA) |
| `PROGRAM_PREFETCH_SIZE` | `MW(1085:1077)` | W33 (`+0x84`) | Instruction prefetch size |
| `PROGRAM_PREFETCH_TYPE` | `MW(1087:1086)` | W33 (`+0x84`) | `0 = PREFETCH_LAUNCH`, `1 = PREFTECH_POST` |
| `CTA_THREAD_DIMENSION0` | `MW(1103:1088)` | W34 (`+0x88`) | Block X dimension (16 bits) |
| `CTA_THREAD_DIMENSION1` | `MW(1119:1104)` | W34 (`+0x88`) | Block Y dimension (16 bits) |
| `CTA_THREAD_DIMENSION2` | `MW(1127:1120)` | W35 (`+0x8c`) | Block Z dimension (8 bits) |
| `REGISTER_COUNT` | `MW(1136:1128)` | W35 (`+0x8c`) | Registers per thread (9 bits; replaces `REGISTER_COUNT_V`) |
| `BARRIER_COUNT` | `MW(1141:1137)` | W35 (`+0x8c`) | Hardware barriers per CTA (5 bits) |
| `SHARED_MEMORY_SIZE_SHIFTED7` | `MW(1162:1152)` | W36 (`+0x90`) | Shared memory bytes `>> 7` (128-byte units, 11 bits) |
| `MIN/MAX/TARGET_SM_CONFIG_SHARED_MEM_SIZE` | `MW(1168:1163)`, `MW(1174:1169)`, `MW(1180:1175)` | W36 (`+0x90`) | SM carved shared memory configuration indices |
| `SHADER_LOCAL_MEMORY_LOW/HIGH_SIZE_SHIFTED4` | `MW(1199:1184)`, `MW(1215:1200)` | W37 (`+0x94`) | Per-thread local memory sizes `>> 4` |
| `GRID_WIDTH` | `MW(1279:1248)` | W39 (`+0x9c`) | Grid X CTA count (32 bits; replaces `CTA_RASTER_WIDTH`) |
| `GRID_HEIGHT` | `MW(1295:1280)` | W40 (`+0xa0`) | Grid Y CTA count (16 bits; replaces `CTA_RASTER_HEIGHT`) |
| `GRID_DEPTH` | `MW(1327:1312)` | W41 (`+0xa4`) | Grid Z CTA count (16 bits; replaces `CTA_RASTER_DEPTH`) |
| `CONSTANT_BUFFER_ADDR_LOWER_SHIFTED6(i)` (`i = 0..7`) | `MW((1375+i*64):(1344+i*64))` | W42–W56 | Low 32 bits of `(cbuf_va >> 6)` (64-byte units) |
| `CONSTANT_BUFFER_ADDR_UPPER_SHIFTED6(i)` (`i = 0..7`) | `MW((1394+i*64):(1376+i*64))` | W43–W57 | Upper 19 bits of `(cbuf_va >> 6)` (57-bit VA) |
| `CONSTANT_BUFFER_SIZE_SHIFTED4(i)` (`i = 0..7`) | `MW((1407+i*64):(1395+i*64))` | W43–W57 | Constant buffer byte size `>> 4` (16-byte units, 13 bits) |
| `CONSTANT_BUFFER_VALID(i)` (`i = 0..7`) | `MW((1856+i*4):(1856+i*4))` | W58 (`+0xe8`) | Valid bit for constant buffer slot `i` (stride 4 bits) |
| `PROGRAM_PREFETCH_ADDR_LOWER_SHIFTED` | `MW(1919:1888)` | W59 (`+0xec`) | Low 32 bits of `(program_va >> 8)` (256-byte units) |
| `PROGRAM_PREFETCH_ADDR_UPPER_SHIFTED` | `MW(1936:1920)` | W60 (`+0xf0`) | Upper 17 bits of `(program_va >> 8)` (57-bit VA) |
| `OUTER_PUT` / `OUTER_OVERFLOW` / `OUTER_GET` / `OUTER_STICKY_OVERFLOW` | `MW(3038:3008)`, `MW(3039:3039)`, `MW(3070:3040)`, `MW(3071:3071)` | W94–W95 (`+0x178..+0x17c`) | Outer queue pointers (end of 384-byte QMD) |

## Open Unknowns & Active RE Frontier

[UNKNOWN] In addition to cursor timing and interrupt routing above, these
physical-silicon behaviors need confirmation on GB202.

1. **Flicker-free UEFI GOP handoff & latch timing on physical GB202.**
   Verify on physical GB202 under 570.144 GSP firmware whether allocating
   `0xca7d` preserves the active 3440 × 1440 HDMI SOR link across the first Core
   `UPDATE` without replaying the armed mirror (`0x68a004..0x68a0c0` and
   `0x688300 + s * 0x20`), or whether armed mirror replay is mandatory; and
   confirm that `NVCA7E` release semaphore / `NV_DISP_NOTIFIER` `FINISHED (2)`
   completion fires strictly after the vblank flip latch before recycling the
   previous front buffer.
2. **Physical GB202 `0x00800292` full 120-class confirmation.**
   Log the full 120-class list on physical silicon to confirm presence of
   `0xca70`/`0xca73`/`0xca7a`/`0xca7b`/`0xca7d`/`0xca7e`/`0xce97`/`0xcec0`/`0xcab5`/`0xca6f`/`0x0005`/`0xc372`.

## Revision Log

- 2026-12-12 · r1 · Specified GB202 NvDisplay 5.0 (`0xca7x`) classes, direct-address Window/Core deltas, `0x800` head stride, `NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS`, `0x0073`/`0x2080` discovery controls, Core-required UEFI GOP handoff, latch semantics, and Blackwell `0xce97`/`0xcec0`/`0xcab5`/`0xca6f` deltas for release 570.144.
- 2026-12-13 · r2 · Closed verbatim `QMDV05_00` (`clcdc0qmd.h`) 384-byte bit map and `NVCEC0` PCAS methods (`0x02b4`/`0x02b8`/`0x02c0`), verbatim `0x20800a01` (36 B) and `0x20800a49` (24 B) wire layouts (`r570/nvrm/disp.h`), verbatim GB202 `CA7D` head timing/OR/35-bit pixel clock mirror offsets (`0x2004..0x20c0` + `h*0x800`), `NV_PDISP_FE_USER` (`0x640000`), `TARGET = PHYSICAL_NVM`, and minimal UEFI GOP takeover sequence; kept unverified raw SDK display header offsets honestly `[UNKNOWN]`.
- 2026-12-13 · r3 · Added verified `NV0073` DP control IDs (`0x731362` `DP_CONFIG_STREAM`, `0x731369` `DP_GET_CAPS`) and FINN `0x73` interface encoding, verbatim `pushc37b.h` `PUSH_HDR`/`PUSH_JMP` `>> 2` encoding, `NVC57E_SET_PARAMS = 0x0000022c` Ampere/Ada baseline, `chid.ctrl` vs `chid.user` USERD split (`0x640000 + chid.user * 0x1000` vs `gv100`/`r535`), and pre-NvDisplay `NV_DISP_NOTIFICATION_1` word `_3` vs NvDisplay notifier caveat; kept all unindexed `clc37b.h`/`clca7d.h`/`clca7e.h`/`ctrl0073`/`ctrlc370chnc.h` literals strictly `[UNKNOWN]` with exact unblock header list.
- 2026-12-13 · r4 · Closed Unknown #1 completely as `[VENDOR-HEADER]` from MIT NVIDIA `open-gpu-kernel-modules` `620.85.02` class headers (`clc37b.h`, `clca70/73/7a/7b/7d/7e.h`, `clcc7d/7e.h`, `clc370_notification.h`, `clcdc0.h`, `clcec0.h`): widened `NVCA7x` DMA pushbuffer header/jump/PUT/GET fields (`15:2`/`13:0`), complete `NVCA7D` Core and `NVCA7E` Window method tables (noting `SET_STORAGE` -> `LO_ISO` `KIND` move, `CA7E` vs `CA7D` interlock bit reversal, direct semaphore/begun-finish arrays, and `CA7D/E` vs `CC7D/E` equivalence), 16-byte `NV_DISP_NOTIFIER` (`STATUS` in word 0 bits `31:30`), and `NVCDC0`/`NVCEC0` `SEND_PCAS_A`/`B`/`SIGNALING_PCAS_B`/`SIGNALING_PCAS2_B` + `SET_INLINE_QMD_ADDRESS_A` (`INLINE_384`) bitfields.
- 2026-12-13 · r5 · Closed all remaining static 570.144 display control/channel/USERD unknowns from MIT `open-gpu-kernel-modules` `570.144` (`ctrl0073*.h`, `ctrlc370chnc.h`, `disp_channel.c`, `kern_disp.c`, `kern_disp_0300.c`, `disp_inst_mem.c`, `g_kern_disp_nvoc.c`) and Linux mainline Nouveau (`gb202.c`, `gv100.c`, `r535/disp.c`, `r570/nvrm/disp.h`): fixed `GET_NUM_HEADS` (`0x730102`, 12 B with `+0x04 flags`) and `GET_CONNECT_STATE` (`0x730108`, 16 B with `+0x04 flags`), added complete verbatim 570.144 `0x0073` (`SYSTEM`/`SPECIFIC`/`DFP`/`DP`) and `0xc3700101..0xc3700104` tables, added mandatory 56-byte `0x20800a58` (`INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER`) and `ADDR_SYSMEM=1`/`ADDR_FBMEM=2`/`PBTARGETAPERTURE` enums, expanded `NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS` to 40 bytes (`+0x20 subDeviceId` + 4B align pad) and `CHANNELPIO` to 16 bytes, corrected NVD3.0–NVD5.0 BAR0 USERD apertures (`0x640000` is `NVCA73` caps; Core=`0x680000` `0x10000`, Window `w`=`0x690000 + w*0x1000`, WIMM=`0x6b0000 + w*0x1000`, Cursor=`0x6d8000 + h*0x1000`), and documented the zero-`ContextDMA` GSP-RM bring-up sequence.
- 2026-12-14 · r6 · Added "HDMI modeset above 60 Hz (TMDS and FRL)" from MIT `open-gpu-kernel-modules` `570.144`, Linux Nouveau and the MIT Linux display code: `0x0073` HDMI/FRL/SCDC controls with byte layouts (including the 16-byte `0x73029a` and its `NV_OK`-on-failure trap), the remaining `0xca7d` modeset methods (no `RASTER_VERT_BLANK2` on this class), TMDS and FRL modeset order with the fallback, the 2048-byte `0xc3720101` IMP layout, FRL capacity rules, EDID/DisplayID/CVT-RB timing formats, GB202 packet registers, and the open gaps.
- 2026-12-15 · r9 · Decoded the NOCAT record of refused FRL trainings: layout, the assert on the boot firmware progress field (`0x118234` bits `7:0`, zero at every refusal), its reading and the measurement that finds what clears it.
- 2026-12-15 · r8 · Live results on GB202: second FRL round (`DISPLAY_CHANGE`, FLT ready wait, retries, staged head) with SCDC before and after, the sink never entering LTS:3, the armed-TMDS training trap, RM writing SCDC `0x20` above 340 MHz while the monitor did not descramble, `0x7302a8` and IMP answers, the monitor's EDID modes; gaps 1, 3, 4, 6 and 9 answered or narrowed.
- 2026-12-15 · r7 · FRL training follow-up: `0x73029a` `data` holds only the rate (no FFE or status bits), its documented statuses against the observed `0x65`, exact `DISPLAY_CHANGE` placement, the retry rule (head stays detached), the sink-side SCDC training sequence with public timeouts, the first GB202 training result with three separating measurements, and narrowed gaps 2, 4 and 6.
- 2026-12-16 · r10 · Added Core cursor state, immediate PIO fields, the R570.144 interrupt table and display event register evidence. Separated head timing status from EN1 and identified the remaining GB202 routing measurements.
