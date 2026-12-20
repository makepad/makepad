---
doc_id: nvidia.gb202-gsp
platform: nvidia
last_verified: 2026-12-14
revision: 23
confidence: COMMUNITY-RE
upstream_baseline: "NVIDIA 570.144 open-gpu-kernel-modules, GB202 GSP-RM, FMC and bootloader, Linux Nouveau/nova-core R570 references, NVIDIA open-gpu-doc"
applies_to: "GB202, PCI 10de:2b85, discrete GPU, x86-64, cold initialization"
---

# GB202 GSP boot, RPC, sequencer and offscreen CE interface for release 570.144

[VERIFIED-HW] The file measurements below come from in-place inspection of
installed firmware on a GB202 system. A separate MakepadOS boot established
FSP readiness with [firmware HDMI scanout](gb202-handoff.md) active.
The firmware remains external and user supplied.

[COMMUNITY-RE] NVIDIA's [GSP documentation](https://download.nvidia.com/XFree86/Linux-x86_64/570.144/README/gsp.html)
describes the versioned images. The [GB202 firmware selection](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/gb202.c.html)
and [NVIDIA packaging metadata](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/nouveau/extract-firmware-nouveau.py)
associate GB202 with the shared GA10x resource manager (RM) image but
GB202-specific first mutable code (FMC) and bootloader. All three inputs
belong to one release. Keep authentication intact. A section CRC detects
corruption and confers no authority to run an image.

## Container boundaries

[COMMUNITY-RE] All offsets and lengths are in bytes. Integers are little
endian. For both ELF containers, [ELF headers](https://gabi.xinuos.com/elf/02-eheader.html)
and [section headers](https://gabi.xinuos.com/elf/03-sheader.html)
use file-relative offsets. Section names use a 32-bit byte index at
section header +0 into the selected section-name string table.

| Field | ELF64 RM | ELF32 FMC |
|---|---|---|
| Section table file offset | u64 at 40 | u32 at 32 |
| Header size | u16 at 52 | u16 at 40 |
| Section stride, count, names index | u16 at 58, 60, 62 | u16 at 46, 48, 50 |
| Section type, flags | u32 at +4, u64 at +8 | u32 at +4, u32 at +8 |
| Section file offset, length | u64 at +24, +32 | u32 at +16, +20 |
| Section info | u32 at +44 | u32 at +28 |

[PROVISIONAL] Require checked table extent, a valid names index, a
terminating zero inside the names table for each name, and unique
nonempty file-backed ranges for every required section. Reject overlaps
with headers, names or one another. Keep the entire identified image
and signature ranges, including trailing zeros. No host ELF relocation
or executable loading is involved.

### RM image

[VERIFIED-HW] `gsp-570.144.bin` has 63,571,696 bytes. The outer ELF64 is
type 1, machine 243, header and section stride 64. Its table at 63,570,800
has 14 entries including the null entry. The names index is 13.

| Section | File offset | Length | Trailing zero bytes |
|---|---:|---:|---:|
| `.fwimage` | 64 | 63,541,248 | 1,895 |
| `.fwversion` | 63,541,348 | 8 | 1 |
| `.fwsignature_gb20x` | 63,541,356 | 4,096 | 1,915 |

[VERIFIED-HW] The version occupies seven printable bytes (`570.144`)
plus NUL. The normalized numeric version is 570.144.00. The same section
names occur in release 610.57.04 with 19 table entries and an 84,258,816
byte image. Section names alone cannot determine ABI compatibility.

### First mutable code

[VERIFIED-HW] `fmc-570.144.bin` has 199,820 bytes. Its ELF32 header
is 52 bytes, followed at 52 by six 40-byte entries. Both ELF version
fields are 1. Program table offset and count are zero. Entry 0 is all
zero. The names table at index 1 starts at 292 and has length 42, flags
`0x20`, alignment 1 and entry size 1. All four binary sections have
alignment 4 and entry size 0. Each of the four CRCs matched its data.

| Exact name | File offset | Length |
|---|---:|---:|
| `hash` | 336 | 48 |
| `signature` | 384 | 96 |
| `publickey` | 480 | 97 |
| `image` | 580 | 199,240 |

[COMMUNITY-RE] The [FMC envelope](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/gh100.c.html) uses ELF type and
machine zero, version 1, no program headers, names type 3 and flags
`0x20`. Each of the four data sections has type 1, flags `0xfff00102`
and alignment 4. The info field holds the standard reflected CRC-32
(polynomial `0xedb88320`, initial and final XOR `0xffffffff`) over the
section's exact length. The three alignment bytes after the public key
are outside its CRC. [GB202 authentication dimensions](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/fsp/gb202.c.html)
are specific to chain-of-trust (COT) version 2.

### Bootloader

[VERIFIED-HW] `bootloader-570.144.bin` has 200,812 bytes. Its first six
u32s at 0, 4, 8, 12, 16, 20 are `0x10de`, 1, 200960, 24, 108, 200704.
The descriptor occupies [24,108) and the image [108,200812). The reported
allocation size is the file size rounded up to 256. The last 148 bytes
of that allocation are absent from the file.

[COMMUNITY-RE] The [container format](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/nouveau/extract-firmware-nouveau.py)
specifies vendor, format version, allocation size, descriptor offset,
image offset and image length in that order. The
[RISC-V descriptor](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/arch/nvalloc/common/inc/rmRiscvUcode.h) uses 21 u32s. Its offsets are
relative to the image. Descriptor byte offsets 0 and 28 identify format
and application versions. Offset/size pairs start at 4, 12 and 20 for
loader, parameters and RISC-V ELF. At 56 is monitor enable. ROM code and
data pairs start at 60 and 68. Framebuffer reservation size and the
signed-as-code indicator occupy 76 and 80.

[VERIFIED-HW] Monitor enable at descriptor +56 is 1. The six u32s at
+60 through +80 are zero. The three ranges below are contiguous and
each start is 256-byte aligned relative to the image. Together they
cover the first 199,168 bytes. The remaining 1,536 bytes are all zero.
They are part of the 200,704-byte payload and must be retained.

| Descriptor offsets | Role | Image-relative start | Length |
|---|---|---:|---:|
| 32, 36 | Manifest | 0 | 2,560 |
| 40, 44 | Monitor data | 2,560 | 43,008 |
| 48, 52 | Monitor code | 45,568 | 153,600 |

## Cold boot and DMA objects

[COMMUNITY-RE] GB202 uses the [FSP boot interface](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/fsp/gb202.c.html) with
the [FMC boot protocol](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/gh100.c.html). The firmware security processor
(FSP) authenticates FMC. FMC receives a boot parameter block pointing to
a write-protected region (WPR) descriptor and LibOS region list. ACR
allocates the protected GPU memory and authenticates the RM boot path.
The GSP-RM bootloader and RM image are separate DMA objects. The host
learns the final layout from [RM static information](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r570/gsp.c.html).

[PROVISIONAL] This is a cold, non-partitioned, discrete GPU profile.
Require exclusive ownership, BusMaster enablement, stable GPU-visible
DMA mappings, and explicit cache visibility (see
[DMA admission and coherency](gb202-reservations.md#host-dma-admission-busmaster-and-cache-coherency))
before exposing any pointer. All system addresses below are DMA byte
addresses in the GPU's address space. Keep backing pages pinned through
device ownership, including timeout and failure until the engine is
quiescent.

[COMMUNITY-RE] The [LibOS radix format](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/uproc/os/common/include/libos_init_args.h) and
[RM image mapping](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c) use 4,096-byte
pages. Each of three table levels holds up to 512 little-endian u64
page addresses per page. The root points to the middle level, the
middle to the last level and the last to consecutive logical image
pages. Entries hold aligned byte addresses with no CPU page-table flags.
Unused entries are zero. The measured RM image occupies 15,513 pages,
requiring one root, one middle page and 31 last-level pages. The last
page of addresses has 153 valid entries. The metadata size excludes the
33 table pages.

### WPR revision 1

[COMMUNITY-RE] [NVIDIA's WPR metadata](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/arch/nvalloc/common/inc/gsp/gsp_fw_wpr_meta.h)
defines a 256-byte record. Byte offsets below describe the cold boot
view. All fields are u64 unless marked. Sizes are bytes. Offsets in the
GPU memory layout are framebuffer-relative. [GB20x RM configuration](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r570/rm.c.html)
selects firmware placement, so the layout offsets start at zero. On
discrete non-CC cold boot, `flags` at offset 241 is `0`.

| Offset | Cold boot contents |
|---|---|
| 0, 8 | Magic `0xdc3aae21371a60b3`, revision 1 |
| 16, 24 | RM radix root DMA address, `.fwimage` length 63,541,248 |
| 32, 40 | Contiguous bootloader image DMA address, length 200,704 |
| 48, 56, 64 | Bootloader code, data and manifest offsets 45,568, 2,560 and 0 |
| 72, 80 | Contiguous GB20x RM signature DMA address, length 4,096 |
| 88, 96, 104 | Start of reservation, unprotected heap offset, unprotected heap size `0x220000` |
| 112, 120, 128 | Protected start, protected heap offset, protected heap size |
| 136, 144 | RM image and bootloader placement offsets |
| 152, 160 | FRTS offset and size `0x100000` |
| 168, 176 | Protected end and framebuffer capacity |
| 184, 192 | VGA workspace offset and size `0x20000` (or up to `0x100000` if display workspace requires 1 MiB) |
| 200 | Boot count, initially zero |
| 208–239 | Partition or crash-report information, unused in the basic profile |
| 240, 241, 242–243 | u8 VF count (`0`), u8 flags (`0`), two reserved bytes (`0`) |
| 244 | u32 PMU reservation `0x1820000` |
| 248 | Verification state, initially zero, written by trusted firmware |

[COMMUNITY-RE] The [LibOS 3 heap dimensions](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gsp/gsp_fw_heap.h)
and [capacity calculation](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/tu102.c.html) give 22 MiB for the OS,
14 MiB for base RM and 96 MiB client space. Add 96 KiB for each GiB of
physical framebuffer capacity, rounding capacity up to whole GiB and
the resulting allowance up to whole MiB. For example, 32 GiB implies a
3 MiB allowance and a 135 MiB heap (`0x8700000`). BAR1 length alone cannot
establish capacity. The PMU reservation rounds 8 MiB + 16 MiB + 4 KiB up
to 128 KiB granularity (`0x1820000`). The firmware-owned verification
marker is `0xa0a0a0a0a0a0a0a0`. Host software must never assert it.

### FMC arguments

[COMMUNITY-RE] [NVIDIA's GSP interface](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/arch/nvalloc/common/inc/gsp/gspifpub.h) and
[scalar widths](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/sdk/nvidia/inc/nvtypes.h) imply an 80-byte block with natural
eight-byte alignment on x86-64. DMA targets are 0 for local framebuffer,
1 for coherent system memory and 2 for noncoherent system memory.
The [discrete cold boot profile](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/gh100.c.html) uses `initFlags = 0` and
the values shown below. Selectors must agree with the actual mappings
and cache-maintenance policy. Padding is zero.

| Offset | Width | Field |
|---|---|---|
| 0 | u32 | Initialization flags (`0` on discrete non-CC cold boot) |
| 8, 12 | u32 each | Descriptor target 1 (coherent sysmem) and size 256 |
| 16 | u64 | WPR record DMA address |
| 24, 32 | u64, u32 | Explicit WPR base and size, unused (`0`) with implicit placement |
| 36 | u8 | RM boot requested, `1` |
| 40, 48 | u32, u64 | RM target 2 (noncoherent sysmem) and LibOS region-list DMA address |
| 56, 64, 72 | u32, u64, u32 | SPDM target, address and size, unused (`0`) in this profile |

## FSP transport and GSP handoff

[VERIFIED-HW] During a physical MakepadOS boot on GB202 with firmware
scanout active, BAR0 `0xad00bc` read `0x000000ff` and BAR0 `0x8f0334`
read `0x0000044c`. These indicate FSP ready and version 4.76. Channel-zero
head/tail pairs (`0x8f2c00/04`, `0x8f2c80/84`) read empty (`0x0`, `0x0`)
across consecutive samples.

[COMMUNITY-RE] The [GB202 scratch register](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_therm.h) and
[completion status](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_therm_addendum.h) define a full-width success
value of `0x000000ff` at BAR0 `0xad00bc`. Zero is also the reset value,
so one zero sample cannot distinguish boot in progress from failure.
The [FSP version register](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_fsp_pri.h) at `0x8f0334` contains
[major bits 11–8 and minor bits 7–0](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_fsp_addendum.h). FSP
readiness does not establish GSP-RM readiness.

[COMMUNITY-RE] The [FSP register map](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/hopper/gh100/dev_fsp_pri.h)
and [GB202-selected queue protocol](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/fsp/gh100.c.html) use channel zero.
These are BAR0 byte offsets for aligned 32-bit accesses.

| Offset | Function |
|---|---|
| `0x8f2ac0` | FSP EMEM control, word index bits 7–2, block bits 15–8, increment on write bit 24, increment on read bit 25 |
| `0x8f2ac4` | EMEM data word |
| `0x8f2c00`, `0x8f2c04` | Command head and tail |
| `0x8f2c80`, `0x8f2c84` | Response head and tail |

[COMMUNITY-RE] A head equal to its tail means empty. A nonempty packet
occupies the inclusive word range from head to tail, both byte offsets.
With the command channel free the packet occupies EMEM from byte zero.
Tail is published before head, after packet data is visible. A reply
remains owned by the receiver until consumed and acknowledged by clearing
response tail then head. A different offset, out-of-range length or
missing required response fields needs explicit handling before reuse.

### Chain-of-trust request

[COMMUNITY-RE] The [packed COT body](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/fsp/kern_fsp_cot_payload.h)
fills 860 bytes. The [single-packet transport](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/fsp/gh100.c.html) adds
two u32s. The first is `0xc0000000` (start and end bits 31 and 30).
The second is `0x1410de7e` (PCI vendor message `0x7e`, NVIDIA
`0x10de` in bits 23–8, request type `0x14` in bits 31–24).
Total size is 868 bytes, or 217 words, so head is zero and tail 864.
The table uses **body-relative** byte offsets. Unaligned u64s are
intentional. The FSP sees the inner FMC image separately from its
authentication values.

| Body offset | Width | Cold boot field |
|---|---|---|
| 0, 2 | u16 each | Version 2, body length 860 |
| 4 | u64 | Contiguous FMC `image` DMA address |
| 12, 20 | u64, u32 | System FRTS address and size, zero for framebuffer FRTS |
| 24, 32 | u64, u32 | FRTS offset from framebuffer end (`0x1c00000` reference) and size `0x100000` |
| 36 | 48 bytes | FMC `hash` |
| 84 | 384 bytes | FMC `publickey` followed by 287 zero bytes |
| 468 | 384 bytes | FMC `signature` followed by 288 zero bytes |
| 852 | u64 | FMC arguments DMA address |

[PROVISIONAL] The GB20x reference reservation yields an FRTS distance
parameter of `0x1c00000`, the sum of `0x220000` and `0x1820000` rounded
up to 2 MiB (see [FRTS placement](gb202-reservations.md#framebuffer-sizing-frts-end-placement-and-scanout-preservation)).
[NVIDIA's FSP reservation interface](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/src/kernel/gpu/fsp/arch/hopper/kern_fsp_gh100.c)
also allows platform-dependent end reservations and recovery margin.
Verify the final `frtsOffset` and `nonWprHeapOffset` from `GET_GSP_STATIC_INFO`
after initialization.

[COMMUNITY-RE] A complete response occupies 20 bytes. Require both
packet boundary bits, vendor message type `0x7e`, vendor `0x10de` and
response type `0x15`. Three u32s at packet offsets 8, 12, 16 carry the
task ID, echoed command type `0x14` and status. Status zero acknowledges
the command. FMC boot and RM initialization have separate completion
conditions.

### Mailboxes and completion

[COMMUNITY-RE] The [Blackwell GSP register family](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb100/dev_gsp.h),
[Falcon security status](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/include/nvhw/ref/gh100/dev_falcon_v4.h) and
[GB202-selected FMC handshake](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/gh100.c.html) distinguish three states.

* BAR0 `0x110040` and `0x110044` are the low and high Falcon mailbox
  words. A `0xbadf41xx` low word can indicate temporary inaccessibility.
  A nonzero low word paired with the original FMC argument address can
  still be the handoff value. A different nonzero result after access
  becomes valid indicates a boot failure.
* BAR0 `0x1100f4` bit 13 is privileged-register lockdown. Success requires
  that bit clear and mailbox 0 zero. The [RISC-V control register](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/hopper/gh100/dev_riscv_pri.h)
  at BAR0 `0x111388` (`NV_PRISCV_RISCV_CPUCTL`) has a halted indicator at
  bit 4 (`HALTED`). A running core by itself gives no RM service guarantee.
* RM readiness is a status queue event, `0x1001` (`GSP_INIT_DONE`). The
  [common startup protocol](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/gsp.c.html) also reports the
  bootloader application version (descriptor +28) through GSP +`0x80`
  (BAR0 `0x110080`). The event must precede ordinary RM object use.

[VERIFIED-HW] On physical MakepadOS GB202 (`10de:2b85`) silicon with
release `570.144.00`, full cold boot succeeded end-to-end: FSP COT v2
acknowledged with `task = 1` (status `0`); during FMC execution,
`0xbadf4100` lockdown appeared across mailbox 0 (`0x110040`), mailbox 1
(`0x110044`) and HWCFG2 (`0x1100f4`) before clearing to mailbox 0 = `0`
and lockdown bit 13 = `0`; zero `0x1002` CPU sequencer events were
emitted; and `GSP_INIT_DONE` (`0x1001`) arrived cleanly. Pre-boot passive
capacity reads returned `0x001183a4 = 0x7f5f` (32,607 MiB) and high-PRI
`0x001fa3e0 = 0x7f5f0`, whereas legacy `0x00100ce0` returned `0xbadf5040`.

[PROVISIONAL] Use bounded waits for each phase. Community reference
timings allow roughly four seconds each for FSP readiness and lockdown
release and roughly one second each for FSP queue availability and
reply, with scheduling variation. These are host waiting policies.
No verified GB202 worst-case latency is available. Preserve the last
valid status and stop on inaccessible MMIO, timeouts or failed
authentication.

## LibOS startup and RM queues

[COMMUNITY-RE] The [LibOS region list](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/uproc/os/common/include/libos_init_args.h)
takes a zero-initialized 4,096-byte page. Each 32-byte entry has a u64
name ID at +0, DMA address at +8, byte count at +16 and two single
bytes at +24 and +25 for kind and location. A contiguous host buffer
uses 1 and 1. Kind 2 denotes radix-3 backing. An unused entry has kind
zero. The numeric ID uses up to eight ASCII bytes in reading order
with the first character most significant among the used bytes. For
example, `RMARGS` is `0x0000524d41524753`, stored little endian.

[COMMUNITY-RE] The [shared startup profile](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/gsp.c.html)
provides three distinct 65,536-byte log buffers (`LOGINIT` first,
`LOGINTR`, `LOGRM`), then a 4,096-byte `RMARGS` region. The
[NVIDIA LibOS argument interface](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c)
also identifies optional task-specific logging regions.

[COMMUNITY-RE] The [570.144 initialization record](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gsp/gsp_init_args.h)
uses 64-bit length fields on this target. The following offsets are
relative to `RMARGS`. The [570 series cold start](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r570/gsp.c.html)
sets the DMEM stack flag. Queue offsets are measured from the beginning
of the shared area, including its address list.

| Offset | Width | Meaning in the discrete reference profile |
|---|---|---|
| 0 | u64 | DMA address of shared area |
| 8 | u32 | Number of page addresses, 129 |
| 16, 24 | u64 each | Command offset `0x1000`, status offset `0x41000` |
| 32, 36, 40 | u32, u32, u8 | Prior power level, flags and transition indicator, all zero |
| 44, 48 | u32, u8 | GPU instance (`0` on a single discrete non-MIG PF) and DMEM stack indicator (`1`) |
| 56, 64 | u64 each | Profiler buffer address and length, zero when unused |

### Queue geometry and ownership

[COMMUNITY-RE] [NVIDIA shared queue layout](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gsp/message_queue_priv.h),
[header fields](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/shared/msgq/inc/msgq/msgq_priv.h) and the [R570 transport selection](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r570/rm.c.html)
identify a command and a status queue. In the
[common queue profile](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/gsp.c.html) the first page contains
129 u64 DMA page addresses including its own at index 0. Pages 1–64
hold commands and 65–128 status. Total allocation is `0x81000` bytes.
Each queue comprises a header page and 63 slots of 4,096 bytes.

[COMMUNITY-RE] Header offsets are relative to the selected queue.
The host supplies the command header. Firmware produces status.

| Offset | u32 field | Command header at initialization |
|---|---|---:|
| 0 | Format | 0 |
| 4 | Queue length | 262144 |
| 8 | Slot length | 4096 |
| 12 | Slot count | 63 |
| 16 | Next write slot | 0 |
| 20 | Flags, bit 0 exchanges the read cursors | 1 |
| 24 | Read cursor offset | 32 |
| 28 | First slot offset | 4096 |
| 32 | Consumed position in the opposite queue | 0 |

[COMMUNITY-RE] For commands the producer index resides at command +16
and consumer index at status +32. For status these reside at status +16
and command +32. Indices count slots modulo 63. Equal indices mean
empty and one slot remains free to distinguish a full queue. The
[message transport](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/rpc.c.html) publishes complete slots
before moving the producer index and uses a zero write at GSP +`0xc00`
(BAR0 `0x110c00`) as command notification. Visibility of the producer
index precedes notification. Consumers observe the producer index before
reading complete slots, including any wrap, and release slots only
after consumption.

### RPC framing

[COMMUNITY-RE] [Queue element fields](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gsp/message_queue_priv.h) occupy
48 bytes, including alignment. The [RPC header](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/generated/g_rpc-message-header.h)
occupies 32 more. [R570 message constants](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/vgpu/rpc_headers.h)
define the version and signature. All offsets here are from the start
of the first slot.

| Offset | Width | Contents |
|---|---|---|
| 0, 16 | 16 bytes each | Authentication tag and additional authenticated data |
| 32, 36, 40 | u32 each | XOR checksum, queue sequence, occupied slot count |
| 44 | u32 | `elemFlags` / padding (`0` on non-CC PF) |
| 48, 52 | u32 each | `0x03000000`, `0x43505256` |
| 56, 60 | u32 each | RPC length including 32-byte RPC header, function or event ID |
| 64, 68 | u32 each | Result and private result, initially `0xffffffff` on requests |
| 72, 76 | u32 each | RPC sequence and `cpuRmGfid`/`spare` (`0` for bare-metal PF requests, including 72, 73, 65, 47) |
| 80 | variable | Payload |

[COMMUNITY-RE] For the [ordinary unencrypted transport](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/rpc.c.html)
and Linux `nova-core` `gsp/cmdq.rs`, the first 32 bytes (`authTagBuffer` and
`aadBuffer`) and `elemFlags` (+44) are zero on non-CC bare-metal PF. The
occupied slot count rounds `48 + rpc.length` up to whole 4,096-byte pages
(`DIV_ROUND_UP(48 + rpc.length, 4096)`). **Checksum scope:** the 64-bit XOR
accumulator (folded via `(sum64 >> 32) ^ (sum64 as u32)`) runs strictly over
bytes `0..(48 + rpc.length)` (i.e., the 48-byte queue element header plus the
exact `rpc.length` bytes of the RPC header and payload, with byte `idx` placed
at bit shift `(idx % 8) * 8`, equivalent to zero-padding only the final partial
8-byte lane when `rpc.length` is not 8-byte aligned) — **not** over the entire
`elemCount * 4096` allocation. GSP-RM does **not** guarantee zeroed trailing
bytes between `48 + rpc.length` and `elemCount * 4096` in status slots, so
receivers must neither assert trailing-byte zeros nor include bytes past
`48 + rpc.length` in checksum validation. Queue sequence advances per message
independently of RPC sequence. A single framed message occupies at most 16
slots in this profile (`65,536 - 80 = 65,456` max payload bytes). Larger
operations use continuation function 71 (`0x47`). A malformed length (`< 32`),
zero slot count or claimed extent beyond published data cannot be consumed as a
complete record. Note that header-only RPC replies (`rpc.length == 32`, 0 bytes
of payload beyond `rpc_message_header_v03_00`) are valid — notably
`ALLOC_MEMORY` (RPC 4) returns a 32-byte header-only completion reply whose
`NV_STATUS` resides in `rpc.result` (slot offset `+64`).

## Complete R570.144 `GspSystemInfo` (928 bytes) and startup registry

[COMMUNITY-RE] [NVIDIA message identifiers](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/vgpu/rpc_global_enums.h)
and the [shared initialization sequence](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/gsp.c.html)
show that the host queues `GSP_SET_SYSTEM_INFO` (function 72) then
`SET_REGISTRY` (function 73) before FMC launch. These initial requests
use RPC sequence zero and do not synchronously wait for a reply. After
launch the host services asynchronous events while awaiting
`GSP_INIT_DONE` (`0x1001`), including CPU sequencer requests (`0x1002`),
error notices (`0x1006`) and LibOS print records (`0x100c`).

### Complete 928-byte `GspSystemInfo` byte map

[COMMUNITY-RE] The x86-64 [system information record](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gsp/gsp_static_config.h)
uses the [ACPI method block](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/gpu/gpu_acpi_data.h) and
[R570 bus records](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r570/nvrm/gsp.h.html). Under natural 8-byte
alignment on x86-64 the payload length is exactly **928 bytes**, with
all bytes accounted for below (resolving every previously unnamed range
at offsets 40–63, 100–137, 158–159, 836–847, 897–899, 904–907, 909–912
and 914–919).

| Offset | Width | Field | Cold-boot GB202 encoding |
|---:|---:|---|---|
| 0 | 8 | `gpuPhysAddr` (`u64`) | BAR0 physical base address |
| 8 | 8 | `gpuPhysFbAddr` (`u64`) | BAR1 physical base address |
| 16 | 8 | `gpuPhysInstAddr` (`u64`) | BAR3 (instance memory) physical base address |
| 24 | 8 | `gpuPhysIoAddr` (`u64`) | BAR5 I/O port base (or `0`) |
| 32 | 8 | `nvDomainBusDeviceFunc` (`u64`) | Open RM encoding: `((domain & 0xffffffff) << 32) \| ((bus & 0xff) << 8) \| (device & 0xff)` (function omitted; for `0000:01:00.0`, equals `0x0000000000000100`) |
| 40 | 8 | `simAccessBufPhysAddr` (`u64`) | `0` (simulation only) |
| 48 | 8 | `notifyOpSharedSurfacePhysAddr` (`u64`) | `0` (unused) |
| 56 | 8 | `pcieAtomicsOpMask` (`u64`) | `0` (or probed PCIe atomics op mask) |
| 64 | 8 | `consoleMemSize` (`u64`) | Early console/log buffer sizing (`0x20000` reference or `0`) |
| 72 | 8 | `maxUserVa` (`u64`) | Host user VA ceiling (`1 << 47` on x86-64) |
| 80 | 4 | `pciConfigMirrorBase` (`u32`) | **`0x00092000`** on GH100/GB202 (`DRF_LO(NV_EP_PCFGM)` from `dev_xtl_ep_pri.h`; **not** legacy `0x00088000`) |
| 84 | 4 | `pciConfigMirrorSize` (`u32`) | **`0x00001000`** (4 KiB mirror, `0x92000..=0x92fff`) |
| 88 | 4 | `PCIDeviceID` (`u32`) | `(device << 16) \| vendor` (`0x2b8510de` on GB202) |
| 92 | 4 | `PCISubDeviceID` (`u32`) | `(subdevice << 16) \| subvendor` from PCI config `0x2c` |
| 96 | 4 | `PCIRevisionID` (`u32`) | PCI revision ID (low byte of config `0x08`, e.g. `0xa1`) |
| 100 | 4 | `pcieAtomicsCplDeviceCapMask` (`u32`) | `0` (or probed PCIe atomics completer mask) |
| 104 | 1 | `oorArch` (`u8`) | `0` on x86-64 |
| 105 | 7 | *(alignment padding)* | Zero bytes (aligns offset 112 to 8 bytes) |
| 112 | 8 | `clPdbProperties` (`u64`) | Core-logic PDB property mask (`0` for minimal boot) |
| 120 | 4 | `Chipset` (`u32`) | Chipset identifier (`0` if unknown/unmatched) |
| 124 | 1 | `bGpuBehindBridge` (`u8`) | `1` on discrete PCIe slot behind a root port/bridge |
| 125 | 1 | `bFlrSupported` (`u8`) | `1` if PCIe Device Capabilities advertises FLR, else `0` |
| 126 | 1 | `b64bBar0Supported` (`u8`) | `1` if BAR0 is 64-bit, `0` if 32-bit |
| 127 | 1 | `bMnocAvailable` (`u8`) | `0` on discrete desktop |
| 128 | 4 | `chipsetL1ssEnable` (`u32`) | `0` when L1 substates disabled/unprobed |
| 132 | 1 | `bUpstreamL0sUnsupported` (`u8`) | `0` (or `1` if upstream port lacks L0s) |
| 133 | 1 | `bUpstreamL1Unsupported` (`u8`) | `0` (or `1` if upstream port lacks L1) |
| 134 | 1 | `bUpstreamL1PorSupported` (`u8`) | `0` |
| 135 | 1 | `bUpstreamL1PorMobileOnly` (`u8`) | `0` |
| 136 | 1 | `bSystemHasMux` (`u8`) | `0` on discrete desktop |
| 137 | 1 | `upstreamAddressValid` (`u8`) | `1` when `FHBBusInfo` is populated, else `0` |
| 138 | 10 | `FHBBusInfo` (`BUSINFO`) | Upstream bridge / root port identity (layout below) |
| 148 | 10 | `chipsetIDInfo` (`BUSINFO`) | Host bridge / chipset identity (layout below) |
| 158 | 2 | *(alignment padding)* | Zero bytes (aligns offset 160 to 4 bytes) |
| 160 | 676 | `acpiMethodData` (`ACPI_METHOD_DATA`) | `+0` `u8 bValid` (`0` when unused), `+1..+3` zero pad, followed by `dodMethodData`, `jtMethodData`, `muxMethodData`, `capsMethodData` (all zero when `bValid == 0`) |
| 836 | 4 | `hypervisorType` (`u32`) | `0` on bare metal (non-virtualized) |
| 840 | 1 | `bIsPassthru` (`u8`) | `0` on bare metal |
| 841 | 7 | *(alignment padding)* | Zero bytes (aligns offset 848 to 8 bytes) |
| 848 | 8 | `sysTimerOffsetNs` (`u64`) | Monotonic/wall system timer offset in ns (or `0`) |
| 856 | 40 | `gspVFInfo` (`GSP_VF_INFO`) | All zero on bare-metal PF (layout below) |
| 896 | 1 | `bIsPrimary` (`u8`) | `1` if primary display adapter, else `0` |
| 897 | 1 | `isGridBuild` (`u8`) | `0` |
| 898 | 2 | *(alignment padding)* | Zero bytes (aligns offset 900 to 4 bytes) |
| 900 | 4 | `pcieConfigReg` (`GSP_PCIE_CONFIG_REG`) | `u32 linkCap`: raw PCIe Link Capabilities from P+`0x0c` (observed `0x0047f905`) |
| 904 | 4 | `gridBuildCsp` (`u32`) | `0` |
| 908 | 1 | `bPreserveVideoMemoryAllocations` (`u8`) | `0` on discrete cold boot |
| 909 | 1 | `bTdrEventSupported` (`u8`) | `0` |
| 910 | 1 | `bFeatureStretchVblankCapable` (`u8`) | `0` |
| 911 | 1 | `bEnableDynamicGranularityPageArrays` (`u8`) | `0` |
| 912 | 1 | `bClockBoostSupported` (`u8`) | `0` |
| 913 | 1 | `bRouteDispIntrsToCPU` (`u8`) | `0` (GSP services display interrupts) or `1` (route to CPU) |
| 914 | 6 | *(alignment padding)* | Zero bytes (aligns offset 920 to 8 bytes) |
| 920 | 8 | `hostPageSize` (`u64`) | `4096` (`0x1000`) |

[COMMUNITY-RE] Sub-structure layouts inside `GspSystemInfo`:

* **`BUSINFO` (10 bytes, at +138 and +148):** `u16 deviceID` (+0), `u16 vendorID` (+2), `u16 subdeviceID` (+4), `u16 subvendorID` (+6), `u8 revisionID` (+8), `u8 pad` (+9, zero). For Type 1 PCI-to-PCI bridges (`FHBBusInfo`), Type 1 headers omit Type 0's `0x2c..0x2f` subsystem registers; obtain `(subvendorID, subdeviceID)` by walking the conventional PCI capability list (pointer at `0x34`) for **PCI Capability ID `0x0d`** (Bridge Subsystem ID Capability, 8 bytes, per the PCI-to-PCI Bridge Architecture Specification):
  * `cap + 0x00` (`u32`): bits `7:0` = Capability ID `0x0d`, bits `15:8` = Next Capability Pointer, bits `31:16` = Reserved (`0`).
  * `cap + 0x04` (`u32`): bits `15:0` = Subsystem Vendor ID (`SSVID`, byte offset +4), bits `31:16` = Subsystem Device ID (`SSID`, byte offset +6).
  * Require `cap` dword-aligned with `cap + 0x07 <= 0xff`; if capability `0x0d` is absent, populate `subvendorID = 0`, `subdeviceID = 0`.
* **`GSP_VF_INFO` (40 bytes, at +856):** `u32 totalVFs` (+0), `u32 firstVFOffset` (+4), `u64 FirstVFBar0Address` (+8), `u64 FirstVFBar1Address` (+16), `u64 FirstVFBar2Address` (+24), `u8 b64bitBar0` (+32), `u8 b64bitBar1` (+33), `u8 b64bitBar2` (+34), `[u8; 5]` zero padding (+35..+39).
* **Critical GB202 PCI mirror offset:** Beginning with Hopper (`GH100`) and continuing on Blackwell (`GB100`/`GB202`), the BAR0 PCI configuration mirror (`NV_EP_PCFGM` in `dev_xtl_ep_pri.h`) moved from legacy `0x00088000` to **`0x00092000`** (`0x92000..=0x92fff`, length `0x1000`). Passing `0x88000` on GB202 points GSP-RM at the wrong BAR0 window.

### R570.144 registry record (`SET_REGISTRY`, RPC 73)

[COMMUNITY-RE] `PACKED_REGISTRY_TABLE` starts with `u32 size` (+0, total
payload bytes) and `u32 numEntries` (+4), followed by `numEntries`
16-byte `PACKED_REGISTRY_ENTRY` records:

* `+0` (`u32`): `nameOffset` (payload-relative offset to NUL-terminated ASCII key name)
* `+4` (`u8`): `type` (`1` = DWORD, `2` = binary, `3` = NUL-terminated string)
* `+5..+7` (`[u8; 3]`): **explicit struct alignment padding (must be zero)**
* `+8` (`u32`): inline value for type `1`, or payload-relative data offset for types `2` and `3`
* `+12` (`u32`): byte length (`4` for type `1`)

[COMMUNITY-RE] Baseline DWORD (`type = 1`, `length = 4`) keys sent by
Nouveau R535/R570 on bare-metal cold boot:

| Key name | Value | Role |
|---|---:|---|
| `RMSecBusResetEnable` | `1` | Enables RM PCI secondary bus reset handling |
| `RMForcePcieConfigSave` | `1` | Preserves PCI configuration across resets |
| `RMDevidCheckIgnore` | `1` | Permits boot when PCI Device ID is absent from internal name tables |

[VERIFIED-HW] Omitting `RMSetSriovMode` and sending these three baseline
DWORD keys succeeded cleanly through `GSP_INIT_DONE` (`0x1001`) and
`GET_GSP_STATIC_INFO` (RPC 65) on physical GB202 `570.144.00` cold boot.

## R570.144 RPC function IDs, event IDs and wire payloads

[COMMUNITY-RE] Function and event identifiers in NVIDIA 570.144
[rpc_global_enums.h](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/nvidia/inc/kernel/vgpu/rpc_global_enums.h):

### RPC function IDs (`NV_VGPU_MSG_FUNCTION_*`)

| Decimal | Hex | Identifier | Role |
|---:|---:|---|---|
| 0 | `0x00` | `NOP` | No-operation / keepalive |
| 1 | `0x01` | `SET_GUEST_SYSTEM_INFO` | Guest system info (vGPU) |
| 2 | `0x02` | `ALLOC_ROOT` | Legacy root allocation |
| 3 | `0x03` | `ALLOC_DEVICE` | Legacy device allocation |
| 4 | `0x04` | `ALLOC_MEMORY` | System/DMA memory descriptor registration |
| 7 | `0x07` | `MAP_MEMORY` | BAR/CPU memory mapping |
| 10 | `0x0a` | `FREE` | Free an RM object handle (`rpc_free_v03_00`) |
| 12 | `0x0c` | `ALLOC_VIDMEM` | Legacy vidmem allocation |
| 13 | `0x0d` | `UNMAP_MEMORY` | Unmap memory |
| 14 | `0x0e` | `MAP_MEMORY_DMA` | vGPU-only (`[VERIFIED-HW]` returns `0x0000002a` `NV_ERR_INVALID_FUNCTION` on GB202 GSP-RM; use host GMMU v3 page tables + `0x00801813`) |
| 15 | `0x0f` | `UNMAP_MEMORY_DMA` | vGPU-only (not implemented on GSP-RM; use `0x00801814` `UNSET_PAGE_DIRECTORY`) |
| 19 | `0x13` | `ALLOC_SUBDEVICE` | Legacy subdevice allocation |
| 47 | `0x2f` | `UNLOADING_GUEST_DRIVER` | Cooperative GSP-RM shutdown / PM transition |
| 65 | `0x41` | `GET_GSP_STATIC_INFO` | Query post-boot VRAM regions, WPR offsets, GPU metadata |
| 70 | `0x46` | `UPDATE_BAR_PDE` | Update BAR1/BAR2 root page directory entry |
| 71 | `0x47` | `CONTINUATION_RECORD` | Multi-frame RPC continuation chunk |
| 72 | `0x48` | `GSP_SET_SYSTEM_INFO` | Pre-launch 928-byte platform descriptor |
| 73 | `0x49` | `SET_REGISTRY` | Pre-launch packed registry table |
| 74 | `0x4a` | `GSP_INIT_POST_OBJGPU` | Post-init hook |
| 76 | `0x4c` | `GSP_RM_CONTROL` | Generic RM control invocation (`rpc_gsp_rm_control_v03_00`) |
| 103 | `0x67` | `GSP_RM_ALLOC` | Generic RM object allocation (`rpc_gsp_rm_alloc_v03_00`) |
| 200 | `0xc8` | `INVALIDATE_TLB` | Optional GSP TLB invalidation RPC (Nouveau uses BAR0 `0xb830a0..0xb830b0`) |

*(Display ownership and head handoff use RM object allocations and
controls via functions 103 and 76 rather than a top-level
`GSP_SET_DISPLAY_OWNER` enum ID in `rpc_global_enums.h`.)*

### Asynchronous event IDs (`NV_VGPU_MSG_EVENT_*`, base `0x1000`)

| Decimal | Hex | Identifier | Role |
|---:|---:|---|---|
| 4097 | `0x1001` | `GSP_INIT_DONE` | GSP-RM initialization complete; normal RPCs permitted |
| 4098 | `0x1002` | `GSP_RUN_CPU_SEQUENCER` | Host MMIO/core register script (`rpc_run_cpu_sequencer_v17_00`) |
| 4099 | `0x1003` | `POST_EVENT` | RM client event notification |
| 4100 | `0x1004` | `RC_TRIGGERED` | Robust Channel recovery / engine fault notification |
| 4101 | `0x1005` | `MMU_FAULT_QUEUED` | GPU MMU translation fault queued |
| 4102 | `0x1006` | `OS_ERROR_LOG` | Xid / driver error log record |
| 4108 | `0x100c` | `UCODE_LIBOS_PRINT` | LibOS diagnostic text log chunk |
| 4122 | `0x101a` | `PFM_REQ_HNDLR_STATE_SYNC_CALLBACK` | Platform request handler state sync |
| 4124 | `0x101c` | `GSP_LOCKDOWN_NOTICE` | GSP register lockdown notification |
| 4128 | `0x1020` | `GSP_POST_NOCAT_RECORD` | Crash/telemetry NOCAT record |
| 4129 | `0x1021` | `FECS_ERROR` | FECS context-switch microcode error notification |
| 4130 | `0x1022` | `RECOVERY_ACTION` | Post-fault recovery action advisory |

#### `RC_TRIGGERED` (`rpc_rc_triggered_v17_02`, event `0x1004`)

[COMMUNITY-RE] Verified verbatim from NVIDIA 570.144 `g_rpc-structures.h`
and Linux Nouveau `r570/nvrm/fifo.h` + `r570/fifo.c`. Fixed **48-byte
(`0x30`)** header followed inline by `rcJournalBuffer[rcJournalBufferSize]`
(total RPC payload length = **`48 + rcJournalBufferSize`**):

| Offset | Width | Field | Meaning |
|---:|---:|---|---|
| `0x00` (0) | 4 | `nv2080EngineType` (`u32`) | Faulting engine type (`NV2080_ENGINE_TYPE_*`; GSP RC reports `1` = `GRAPHICS` on generic PBDMA HTE faults) |
| `0x04` (4) | 4 | `chid` (`u32`) | Hardware channel ID (`hw_chid`) |
| `0x08` (8) | 4 | `gfid` (`u32`) | Guest Function ID (`0` on bare-metal PF) |
| `0x0c` (12) | 4 | `exceptLevel` (`u32`) | Recovery severity (`2` = `ROBUST_CHANNEL_ERROR_RECOVERY_LEVEL_FATAL`) |
| `0x10` (16) | 4 | `exceptType` (`u32`) | Xid / Robust Channel exception code (e.g., `0x20` = 32 `ROBUST_CHANNEL_PBDMA_ERROR`) |
| `0x14` (20) | 4 | `scope` (`u32`) | Notifier scope (`1` = `RC_NOTIFIER_SCOPE_TSG`) |
| `0x18` (24) | 2 | `partitionAttributionId` (`u16`) | Partition attribution ID (`+0x1a..+0x1b` 2-byte alignment pad; **not** a PBDMA error code) |
| `0x1c` (28) | 4 | `mmuFaultAddrLo` (`u32`) | Faulting GPU VA low 32 bits (`0` on non-MMU PBDMA faults) |
| `0x20` (32) | 4 | `mmuFaultAddrHi` (`u32`) | Faulting GPU VA high 32 bits (`0` on non-MMU PBDMA faults) |
| `0x24` (36) | 4 | `mmuFaultType` (`u32`) | MMU fault type code (`0` on non-MMU PBDMA faults) |
| `0x28` (40) | 1 | `bCallbackNeeded` (`NvBool` / `u8`) | Host callback flag (`0` or `1`; `+0x29..+0x2b` 3-byte alignment pad; **not** `chid`) |
| `0x2c` (44) | 4 | `rcJournalBufferSize` (`u32`) | Trailing binary RC journal length in bytes (**not** `NV_PPBDMA_INTR_0`) |
| `0x30` (48) | `rcJournalBufferSize` | `rcJournalBuffer[]` | GSP RC binary diagnostic journal |

[VERIFIED-HW] On physical GB202 `570.144.00` silicon, an unpromoted Falcon
engine `SET_OBJECT` fault emitted `event = 0x1004` with payload length
**13,136 bytes** (`48 + 0x3320` = `48 + 13,088` exact match): `+0x00 = 1`,
`+0x04 = 1` (`hw_chid`), `+0x08 = 0`, `+0x0c = 2`, `+0x10 = 0x20` (Xid 32,
`ROBUST_CHANNEL_PBDMA_ERROR`), `+0x14 = 1`, `+0x18 = 0x00e9`
(`partitionAttributionId`), `+0x28 = 1` (`bCallbackNeeded`),
`+0x2c = 0x00003320` (`rcJournalBufferSize = 13,088`), followed at `+0x30`
by the GSP RC diagnostic journal header (`+0x30 = 0x0cc89301` signature,
`+0x34 = 0x00000100` header length, `+0x40` 64-bit GPU PTIMER timestamp,
`+0x60 = 1` faulting `chid`, `+0x68 = 0x27` = 39 diagnostic register records)
and at `+0x74..` by 16-byte register snapshot records
`{ u32 reg_offset; u32 reg_tag; u64 reg_value; }` capturing idle PGRAPH
status (`0x00400700` `NV_PGRAPH_STATUS` tag `0x50`, `0x00400604`
`NV_PGRAPH_STATUS2` tag `0x51`, and `0x00400380`/`0x00400384`/`0x00400390`
`NV_PGRAPH_ACTIVITY0/1/4` tags `0x20`/`0x21`/`0x24`, all zero).

### Core RPC wire payload layouts (570.144)

[COMMUNITY-RE] All offsets are relative to the RPC payload start (frame
byte +80).

#### `GSP_RM_ALLOC` (`rpc_gsp_rm_alloc_v03_00`, function 103)

32-byte fixed header followed inline by `params[paramsSize]` at offset **32 (`0x20`)**:

| Offset | Width | Field |
|---:|---:|---|
| 0 | 4 | `hClient` (`u32`) |
| 4 | 4 | `hParent` (`u32`) |
| 8 | 4 | `hObject` (`u32`) |
| 12 | 4 | `hClass` (`u32`) |
| 16 | 4 | `status` (`u32`, `NV_STATUS` output) |
| 20 | 4 | `paramsSize` (`u32`) |
| 24 | 4 | `flags` (`u32`) |
| 28 | 4 | `reserved` (`[u8; 4]`, zero) |
| 32 | `paramsSize` | `params[]` (class-specific allocation parameter block) |

#### `GSP_RM_CONTROL` (`rpc_gsp_rm_control_v03_00`, function 76)

24-byte fixed header followed inline by `params[paramsSize]` at offset **24 (`0x18`)**:

| Offset | Width | Field |
|---:|---:|---|
| 0 | 4 | `hClient` (`u32`) |
| 4 | 4 | `hObject` (`u32`) |
| 8 | 4 | `cmd` (`u32`, RM control command ID) |
| 12 | 4 | `status` (`u32`, `NV_STATUS` output) |
| 16 | 4 | `paramsSize` (`u32`) |
| 20 | 4 | `flags` (`u32`) |
| 24 | `paramsSize` | `params[]` (command-specific input/output parameter block) |

#### `FREE` (`rpc_free_v03_00` / `NVOS00_PARAMETERS_v03_00`, function 10)

16-byte fixed payload:

| Offset | Width | Field |
|---:|---:|---|
| 0 | 4 | `hRoot` (`u32`, client handle) |
| 4 | 4 | `hObjectParent` (`u32`, parent handle) |
| 8 | 4 | `hObjectOld` (`u32`, handle to destroy) |
| 12 | 4 | `status` (`u32`, `NV_STATUS` output) |

#### `UNLOADING_GUEST_DRIVER` (`rpc_unloading_guest_driver_v1F_07`, function 47)

8-byte fixed payload:

| Offset | Width | Field | Cold unload value |
|---:|---:|---|---:|
| 0 | 1 | `bInPMTransition` (`u8`) | `0` (`1` for suspend/PM) |
| 1 | 1 | `bGc6Entering` (`u8`) | `0` |
| 2 | 2 | *(alignment padding)* | `0`, `0` |
| 4 | 4 | `newLevel` (`u32`) | `0` (`GPU_LEVEL_0`; `3`/`7` for PM sleep) |

#### `GET_GSP_STATIC_INFO` (`GspStaticConfigInfo_t`, function 65)

[VERIFIED-HW] On physical GB202 `570.144.00` silicon, `GET_GSP_STATIC_INFO`
returned **2,416 bytes** with **`F = offsetof(fb_length) = 1224` (`0x4c8`)**
(confirming `sizeof(sriovCaps) == 80` bytes in 570.144):

* `fb_length` (`F + 0` = `1224`): `0x7f5f00000` (32,607 MiB, matching BAR0 `0x001183a4 = 0x7f5f` and high-PRI `0x001fa3e0 = 0x7f5f0`; legacy `0x00100ce0` returned `0xbadf5040`).
* `gpuNameString` (`F + 36` = `1260`): NUL-terminated ASCII product name string verified at this offset.
* `bar1PdeBase` (`F + 312` = `1536`): `0x7e7996000`; `bar2PdeBase` (`F + 320` = `1544`): `0x7e7ba2000`.
* `fwWprLayoutOffset` (`F + 416` = `1640`): `nonWprHeapOffset = 0x7e7c00000`, `frtsOffset = 0x7f4200000`.
* `fbRegionInfoParams` (`+344`): `FB[1]` reported usable non-protected VRAM `0x20000..=0x7e192ffff` (31.52 GiB).

[COMMUNITY-RE] Sent with a zero-initialized 2,416-byte payload buffer, the
response returns the authoritative usable VRAM map and post-placement
WPR/FRTS offsets:

* **Prefix layout (bytes 0–1223):**
  * `+0` (`[u8; 23]`): `grCapsBits`, followed by 1 byte padding at `+23`.
  * `+24` (268 bytes): `gidInfo` (`NV2080_CTRL_GPU_GET_GID_INFO_PARAMS`: `u32 index`, `u32 flags`, `u32 length`, `[u8; 256] data`).
  * `+292` (48 bytes): `SKUInfo` (`NV2080_CTRL_BIOS_GET_SKU_INFO_PARAMS`: `u32 BoardID`, `[u8; 9] chipSKU`, `[u8; 5] chipSKUMod`, 2-byte pad, `u32 skuConfigVersion`, `[u8; 5] project`, `[u8; 5] projectSKU`, `[u8; 6] CDP`, `[u8; 2] projectSKUMod`, 2-byte pad, `u32 businessCycle`), followed by 4 bytes padding at `+340`.
  * **`+344` (776 bytes): `fbRegionInfoParams` (`NV2080_CTRL_CMD_FB_GET_FB_REGION_INFO_PARAMS`)**:
    * `+0` (`u32`): `numFBRegions` (valid count, `<= 16`), `+4` (`[u8; 4]` pad).
    * `+8` (`[FB_REGION_INFO; 16]`, stride **48 bytes** each): `+0` `u64 base`, `+8` `u64 limit` (inclusive end), `+16` `u64 reserved`, `+24` `u32 performance`, `+28` `u8 supportCompressed`, `+29` `u8 supportISO`, `+30` `u8 bProtected`, `+31` `[u8; 17] blackList`. Safe host/accelerator VRAM allocations must stay inside regions where `bProtected == 0` and outside any reserved range.
  * `+1120` (80 bytes): `sriovCaps` (`NV0080_CTRL_GPU_GET_SRIOV_CAPS_PARAMS`), followed by `u32 sriovMaxGfid` (`+1200`), `[u32; 3] engineCaps` (`+1204..+1215`), `u8 poisonFuseEnabled` (`+1216`), and 7 bytes padding (`+1217..+1223`).
* **Post-`sriovCaps` block (`F = 1224` / `0x4c8` `[VERIFIED-HW]` on 570.144):**
  * `F + 0` (`1224`, `u64`): `fb_length` (total physical FB length)
  * `F + 8` (`u64`): `fbio_mask`; `F + 16` (`u32`): `fb_bus_width`; `F + 20` (`u32`): `fb_ram_type`; `F + 24` (`u64`): `fbp_mask`; `F + 32` (`u32`): `l2_cache_size`
  * `F + 36` (`1260`, `[u8; 64]`): `gpuNameString` (NUL-terminated ASCII product name)
  * `F + 100` (`[u8; 64]`): `gpuShortNameString`; `F + 164` (`[u16; 64]`): `gpuNameString_Unicode`
  * `F + 292` (14 × `u8` SKU/PM flags): `bGpuInternalSku`, `bIsQuadroGeneric`, `bIsQuadroAd`, `bIsNvidiaNvs`, `bIsVgx`, `bGeforceSmb`, `bIsTitan`, `bIsTesla`, `bIsMobile`, `bIsGc6Rtd3Allowed`, `bIsGc8Rtd3Allowed`, `bIsGcOffRtd3Allowed`, `bIsGcoffLegacyAllowed`, `bIsMigSupported`
  * `F + 306` (`u16`): `RTD3GC6TotalBoardPower`; `F + 308` (`u16`): `RTD3GC6PerstDelay`; `F + 310` (`[u8; 2]` pad)
  * **`F + 312` (`1536`, `u64`): `bar1PdeBase`**; **`F + 320` (`1544`, `u64`): `bar2PdeBase`**
  * `F + 328` (`u8`): `bVbiosValid`, 3-byte pad, `u32 vbiosSubVendor`, `u32 vbiosSubDevice`, `u8 bPageRetirementSupported`, `u8 bSplitVasBetweenServerClientRm`, `u8 bClRootportNeedsNosnoopWAR`, 1-byte pad
  * `F + 344` (8 bytes): `displaylessMaxHeads` (`u32 numHeads`, `u32 maxNumHeads`); `F + 352` (12 bytes): `displaylessMaxResolution` (`u32 headIndex`, `u32 maxHResolution`, `u32 maxVResolution`); `F + 364` (4-byte pad); `F + 368` (`u64`): `displaylessMaxPixels`
  * `F + 376` (`3 × u32`): `hInternalClient`, `hInternalDevice`, `hInternalSubdevice`; `F + 388` (`4 × u8`): `bSelfHostedMode`, `bAtsSupported`, `bIsGpuUefi`, `bIsEfiInit`
  * `F + 392` (`2 × 12 = 24` bytes): `ecidInfo` (`u32 ecidLow`, `u32 ecidHigh`, `u32 ecidExtended` each)
  * **`F + 416` (`1640`, 16 bytes): `fwWprLayoutOffset` (`FW_WPR_LAYOUT_OFFSET`)**: `u64 nonWprHeapOffset` (`+0`), `u64 frtsOffset` (`+8`)

## R570.144 CPU sequencer (`0x1002`)

[COMMUNITY-RE] During initialization GSP-RM can emit asynchronous event
`0x1002` (`NV_VGPU_MSG_EVENT_GSP_RUN_CPU_SEQUENCER`) carrying
`rpc_run_cpu_sequencer_v17_00`:

| Offset | Width | Field |
|---:|---:|---|
| 0 | 4 | `bufferSizeDWord` (`u32`, total valid dwords in `commandBuffer[]`) |
| 4 | 4 | `cmdIndex` (`u32`, starting command count / index) |
| 8 | 32 | `regSaveArea[8]` (`[u32; 8]`, scratch register save slots for `REG_STORE`) |
| 40 | `4 * bufferSizeDWord` | `commandBuffer[]` (packed variable-length opcode stream) |

[COMMUNITY-RE] Commands in `commandBuffer[]` are packed back-to-back as
a leading `u32 opCode` followed immediately by only that opcode's
payload fields (not a fixed union stride). Advance the dword cursor by
the exact total dword count below and verify `cursor + size <= bufferSizeDWord`
before decoding each command:

| Opcode | Name | Payload dwords (after `u32 opCode`) | Total dwords | Semantics |
|---:|---|---|---:|---|
| 0 | `REG_WRITE` | `addr` (`u32`), `val` (`u32`) | 3 | Write `val` to BAR0 `addr` |
| 1 | `REG_MODIFY` | `addr` (`u32`), `mask` (`u32`), `val` (`u32`) | 4 | Read BAR0 `addr`, write `(old & ~mask) \| (val & mask)` |
| 2 | `REG_POLL` | `addr` (`u32`), `mask` (`u32`), `val` (`u32`), `timeout` (`u32`, us), `error` (`u32`) | 6 | Poll BAR0 `addr` until `(read & mask) == val`, failing on `timeout` |
| 3 | `DELAY_US` | `val` (`u32`, microseconds) | 2 | Busy-wait / sleep for `val` microseconds |
| 4 | `REG_STORE` | `addr` (`u32`), `index` (`u32`) | 3 | Read BAR0 `addr` into `regSaveArea[index]` (require `index < 8`) |
| 5 | `CORE_RESET` | *(none)* | 1 | Reset target Falcon/RISC-V core (SEC2 on legacy boot; verify applicability on GB202) |
| 6 | `CORE_START` | *(none)* | 1 | Start target Falcon/RISC-V core |
| 7 | `CORE_WAIT_FOR_HALT` | *(none)* | 1 | Poll target Falcon/RISC-V halted status |
| 8 | `CORE_RESUME` | *(none)* | 1 | Clear halt / resume target Falcon/RISC-V core |

### Sequencer MMIO validation and safety bounds

[PROVISIONAL] Never execute unvalidated MMIO commands from a queue frame:

1. Require `40 + 4 * bufferSizeDWord <= rpc_payload_len`, every `addr`
   to be 4-byte aligned and strictly inside BAR0 (`addr + 4 <= 0x04000000`),
   `REG_STORE` `index < 8`, and `DELAY_US` / `REG_POLL` `timeout` capped
   to a bounded host watchdog limit (e.g., `<= 4_000_000` us).
2. Restrict allowed MMIO write/modify targets to known GB202 GPU blocks
   needed during boot (e.g. GSP `0x110000..0x112000`, PGC6/AON
   `0x118000..0x11c000`, PFB/MMU `0x100000..0x101000` and
   `0x1fa000..0x1fb000`, SEC2 `0x840000..0x842000`, FSP `0x8f0000..0x8f3000`,
   and display/PMU/PBUS ranges logged on first boot). Log and abort
   fail-closed on any unexpected opcode (especially `CORE_*` on FMC-boot
   GB202 where FSP+FMC replaces legacy SEC2 booter) or out-of-whitelist
   address so the first live trial reveals the exact GB202 570.144 script
   before permitting broad writes.

## Safe GSP shutdown and recovery

[COMMUNITY-RE] Because GB202 has **no** host-side `booter_unload` binary
to tear down WPR2 once GSP stops responding (see
[WPR2 reset invariant](gb202-reservations.md#pre-launch-wpr2-active-check-and-blackwell-reset-invariant)),
clean cooperative shutdown is mandatory so that warm reboot back to
Linux succeeds cleanly without leaving WPR2 locked:

1. **Drain GPU work and free RM objects:** Wait for all submitted
   channel fences/semaphores to complete, disable scheduled channels
   (`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` `0xa06f0103` or
   `NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` `0xa06c0101`, **2 bytes `[0, 0]`**), then issue
   `FREE` (RPC 10) bottom-up on CE/engine objects, GPFIFO channels,
   channel groups, usermode, memory/VASpace handles, subdevice, device,
   and root client.
2. **Send `UNLOADING_GUEST_DRIVER` (RPC 47):** Issue
   `rpc_unloading_guest_driver_v1F_07` with `bInPMTransition = 0`,
   `bGc6Entering = 0`, `newLevel = 0` (`GPU_LEVEL_0`), and wait for its
   synchronous RPC reply. Inside GSP-RM, this flushes internal queues,
   releases host memory references, and tears down WPR2.
3. **Wait for GSP RISC-V halt:** Poll BAR0 `0x111388`
   (`NV_PRISCV_RISCV_CPUCTL`) bit 4 (`HALTED`) until set (bounded loop,
   e.g. up to 4 seconds / 4,000 ms, matching Nouveau `gh100_gsp_fini`
   guardrails plus post-unload settle margin).
4. **Verify WPR2 teardown and quiescence:** Read
   `NV_PFB_PRI_MMU_WPR2_ADDR_HI` (`0x001fa828`) and confirm bits `31:4`
   returned to `0`. Confirm no status-queue traffic continues.
5. **Release DMA pages only after quiescence:** Only after step 3
   confirms GSP RISC-V `HALTED == 1` (or, on timeout/hang, after
   clearing PCI Command BusMaster bit 2 on the display function and
   verifying PCIe Device Status Transactions Pending bit 21 == 0) may
   the host unpin or free the 15,826+ DMA pages.
6. **Recovery if GSP hung or WPR2 remained up:** Do **not** attempt a
   second FSP COT launch while `WPR2_ADDR_HI != 0`; log diagnostics from
   `LOGINIT`/`LOGINTR`/`LOGRM` and mailbox `0x110040/44`, clear BusMaster,
   and trigger a PCIe Secondary Bus Reset (SBR) on the upstream bridge or
   reboot/power-cycle to clear hardware WPR2 state.

### Post-Xid / post-RC (`0x1004`) cooperative teardown protocol

[COMMUNITY-RE] Verified against NVIDIA 570.144 `kernel_channel.c`
(`kchannelDestruct_IMPL`) and Linux Nouveau `r535/fifo.c`
(`r535_chan_ramfc_clear`) + `r535/gsp.c` (`r535_gsp_msg_recv`). When a
channel hits a Robust Channel fault (Xid 32 `event = 0x1004`, preceded by
`0x1020` NOCAT / `0x1006` `OS_ERROR_LOG` and optionally `0x1022`
`RECOVERY_ACTION`), aborting an in-flight RPC wait early on the async event
or jumping straight to `UNLOADING_GUEST_DRIVER` without freeing the
faulted channel leaves the status ring desynchronized and leaves
`mthdbufMem` mapped in GSP invisible BAR2, causing `UNLOADING_GUEST_DRIVER`
to time out `[VERIFIED-HW]`. Follow this exact teardown order instead:

1. **Drain all async events (`function >= 0x1000`) inside every synchronous
   RPC wait loop:** Consume, log, and advance the status-queue read pointer
   past `0x1004`, `0x1005`, `0x1006`, `0x100c`, `0x101c`, `0x1020`, `0x1021`,
   and `0x1022`, recording the RC fault in host state while **continuing to
   wait for the matching synchronous reply** (`function == expected_fn`).
   Never return early on an asynchronous event while a synchronous RPC reply
   is in flight.
2. **Best-effort channel disable:** Send `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE`
   (`0xa06f0103`, 2 bytes `[0, 0]`) and wait for its RPC 76 reply (draining
   any queued async events). After Xid 32, GSP RC has already preempted and
   error-removed the channel, so log and ignore non-OK `NV_STATUS`.
3. **Mandatory bottom-up `FREE` (RPC 10) before `UNLOADING_GUEST_DRIVER`:**
   * `FREE` engine child object(s) (e.g., `0xcfb7`, `0xcab5`).
   * If a Falcon/engine context was promoted via `0x2080012b`, optionally
     send `NV2080_CTRL_CMD_GPU_EVICT_CTX` (`0x2080012c`, 20 B on `hSubdev`,
     ignoring non-OK after RC).
   * **`FREE` the GPFIFO channel (`0xca6f`)** while `mthdbufMem` and any
     promoted engine context GPU VA remain mapped and valid — `FREE(hChannel)`
     unmaps `mthdbufMem` from GSP invisible BAR2 (`kchannelDestruct_IMPL`)
     and releases channel context bindings (`r535_chan_ramfc_clear`).
   * Only **after** `FREE(hChannel)` completes, unmap/release `mthdbufMem`
     and any promoted engine context VA; then `FREE` remaining channels,
     channel groups, `0xc761` usermode, and `0x0081`/`0x0082` memory handles.
   * Call `0x00801814` (`UNSET_PAGE_DIRECTORY`, 8 B on `hDevice`), then
     `FREE` `0x90f1` VASpace -> `0x2080` subdevice -> `0x0080` device ->
     `0x0000` root client.
4. **Send `UNLOADING_GUEST_DRIVER` (RPC 47, `0, 0, 0`):** Continue draining
   any trailing async events (`>= 0x1000`) until the RPC 47 reply arrives,
   then poll `0x111388` bit 4 (`HALTED`) up to 4 s and verify
   `WPR2_ADDR_HI` (`0x1fa828`) bits `31:4 == 0` before releasing DMA pages.

[VERIFIED-HW] On physical GB202 `570.144.00` silicon, cooperative
`UNLOADING_GUEST_DRIVER` (RPC 47 with `0, 0, 0`) halted GSP RISC-V
(`0x111388` bit 4) in **157 ms**, leaving `WPR2_ADDR_LO = 0x7ffffe00`
and `WPR2_ADDR_HI = 0x00000000` followed by a clean warm reboot to Linux.

## GB202 R570.144 first offscreen accelerator proof (CE + GPFIFO)

[VERIFIED-HW] On physical GB202 `570.144.00` silicon, Milestone 1-d
object creation and physical memory registration RPCs succeeded with
`status == 0`:

* `GSP_RM_ALLOC` (`0x0000` `NV01_ROOT`, kernel-privileged root, 72-byte `NV0000_ALLOC_PARAMETERS`, `processID = 0xffffffff`; `0x0041` `NV01_ROOT_CLIENT` also succeeds for user-privilege objects)
* `GSP_RM_ALLOC` (`0x0080` `NV01_DEVICE_0`, 56-byte `NV0080_ALLOC_PARAMETERS`)
* `GSP_RM_ALLOC` (`0x2080` `NV20_SUBDEVICE_0`, 4-byte `NV2080_ALLOC_PARAMETERS`)
* `GSP_RM_CONTROL` (`0x20800170` `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2`, 340 bytes), returning `COPY0 = 0x09`
* `GSP_RM_ALLOC` (`0x90f1` `FERMI_VASPACE_A`, 48-byte `NV_VASPACE_ALLOCATION_PARAMETERS`): succeeded with both `flags = 0x0` and **`flags = 0x00000008` (`IS_EXTERNALLY_OWNED`, `vaBase = 0x200000`, `vaSize = 1 << 40`)**
* `GSP_RM_CONTROL` (`0x00801813` `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY`, target = `hDevice`, **32 bytes**, `numEntries = 2`, **`flags = 0x00000001`** `SYSMEM_COH`, `subDeviceId = 0`, `pasid = 0`) -> **`NV_OK` (`0x00000000`)**
* BAR0 MMU TLB flush (`0x00b830a0` / `0x00b830a4` / `0x00b830b0 = 0x80000001`, wait bit 31 clear) -> **`OK`**
* `GSP_RM_CONTROL` (`0x00801814` `NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY`, target = `hDevice`, 8 bytes) -> **`NV_OK` (`0x00000000`)**
* `GSP_RM_ALLOC` (`0xc761` `BLACKWELL_USERMODE_A`, parent = `hSubdev`, `paramsSize = 0`) -> **`NV_OK` (`0x00000000`)**
* `GSP_RM_ALLOC` (`0xa06c` `KEPLER_CHANNEL_GROUP_A`, parent = `hDevice`, 20 bytes) -> **`NV_OK` (`0x00000000`)**
* `GSP_RM_ALLOC` (`0x9067` `FERMI_CONTEXT_SHARE_A`, parent = `hTsg`, 12 bytes) -> **`NV_OK` (`0x00000000`)**
* `GSP_RM_ALLOC` (`0x50a0` `NV50_MEMORY_VIRTUAL`, 128-byte `NV_MEMORY_ALLOCATION_PARAMS`, `flags = 0x00080000`, `size = 1 << 40`, `limit = (1 << 40) - 1`, `hVASpace = 3`, `numaNode = -1`)
* `ALLOC_MEMORY` (`RPC 4`, `0x0081` `NV01_MEMORY_LIST_SYSTEM`, 56-byte base header + N × 4 KiB PFNs, `format = 0`): succeeded for both uncached (`flags = 0x40000010`, 64 KiB / 16 PFNs, 184 bytes) and **cached** (`flags = 0x40001010`, both 64 KiB / 16 PFNs and 4 KiB / 1 PFN across 6 concurrent host DMA buffers).
* `ALLOC_MEMORY` (`RPC 4`, `0x0082` `NV01_MEMORY_LIST_FBMEM`, `format = 6`):
  * **`flags = 0x40000200` (`CONTIGUOUS`)** succeeded for a single PFN (`length = 0x1000`, `pageCount = 1`, `pteDesc = 1 << 16`, 64 bytes), whereas `CONTIGUOUS` with `pageCount = 16` returned `0x0000001f` (`NV_ERR_INVALID_ARGUMENT`).
  * **`flags = 0x40000210` (`NONCONTIGUOUS`)** succeeded for multiple 64 KiB multi-page VRAM slices inside `FB[1]` (`length = 0x10000`, `pageCount = 16`, `pteDesc = 16 << 16`, 16 × PFNs, 184 bytes).
* `GSP_RM_ALLOC` (`0x0040` `NV01_MEMORY_LOCAL_USER`, 128-byte `NV_MEMORY_ALLOCATION_PARAMS`, `type = 0`, `flags = 0`, `attr = 1 << 27`, `attr2 = 1 << 2`, `rangeLo = rangeHi = alignment = 0`, `size = 0x10000`, `limit = 0xffff`, `numaNode = 0`) succeeded and returned **`offset = 0x7e19f0000`** — inside **`FB[2]`** (GSP-RM's internal reserved region, NOT host-owned `FB[1]`). An earlier Trial #1 `0x0040` call carrying `type = 1` (`DEPTH`), nonzero `rangeLo`/`rangeHi`/`alignment` with `flags = 0`, `limit = 0`, and `numaNode = -1` returned `NV_STATUS = 0x0000001f`.
* **`MAP_MEMORY_DMA` (`RPC 14`) rejected on GSP-RM `[VERIFIED-HW]`:** Sending `RPC 14` (56 bytes) returned outer `rpc_message_header_v.rpc_result = 0x0000002a` (**`NV_ERR_INVALID_FUNCTION`**, `"Called function is not valid"`), confirming that `MAP_MEMORY_DMA` (14) and `UNMAP_MEMORY_DMA` (15) are vGPU-only RPCs absent from bare-metal GSP-RM's dispatch table. GPU VA mapping on GSP-RM instead uses host-built GMMU Version 3 page tables bound via `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY` (`0x00801813`) below.
* `GSP_RM_CONTROL` (`0x20802a08` `NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE`, target = `hSubdev`, 4 bytes) -> **`NV_OK`, `mthdbuf_size = 0x4000` (16 KiB)**
* `GSP_RM_ALLOC` (`0xca6f` `BLACKWELL_CHANNEL_GPFIFO_B`, parent = `hDevice`, 368-byte `NV_CHANNEL_ALLOC_PARAMS`, `hContextShare = 0`, `hPhysChannelGroup = 0`, `hVASpace = 3`, `flags = 0`, `internalFlags = 0`, SYSMEM physical descriptors with `mthdbufMem.size = 0x4000`) -> **`NV_OK`, `cid = 3`**
* `GSP_RM_ALLOC` (`0xcab5` `BLACKWELL_DMA_COPY_B`, parent = `0xca6f` channel, 8-byte `NVB0B5_ALLOCATION_PARAMETERS`: `version = 1`, `engineType = 0x09`) -> **`NV_OK`**
* `GSP_RM_CONTROL` (`0xa06f0104` `NVA06F_CTRL_CMD_BIND`, target = `0xca6f` channel, 4 bytes: `u32 engineType = 0x09`) -> **`NV_OK`**
* **`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06f0103`), `0xc36f0108`, `BLACKWELL_USERMODE_A` timer, and Trial #12 doorbell/TSG findings `[VERIFIED-HW]`:**
  * On a direct `0xca6f` channel (`hParent = hDevice`, `hPhysChannelGroup = 0`, `flags = 0`, `cid = 3`, `0xcab5` OK, `0xa06f0104` `BIND` OK), calling `0xa06f0103` returned `rpc_status = 0x00000000`, `inner_status = 0x0000001f` (`NV_ERR_INVALID_ARGUMENT`) across **all three sizes**: `paramsSize = 1` (`[1]`), `paramsSize = 3` (`[1, 0, 0]`), and `paramsSize = 4` (`[1, 0, 0, 0]`).
  * Calling **`NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN` (`0xc36f0108`, 4 bytes)** directly over `GSP_RM_CONTROL` (RPC 76) on `0xca6f` returned `rpc_status = 0x00000000`, **`inner_status = 0x00000040`** (**`NV_ERR_INVALID_STATE`** per `nvstatuscodes.h`, not `NV_ERR_NOT_SUPPORTED` = `0x56`). In `open-gpu-kernel-modules` `kchannelCtrlCmdGpfifoGetWorkSubmitToken_IMPL`, host CPU-RM never forwards `0xc36f0108` to GSP-RM on bare-metal `IS_GSP_CLIENT` (only under `IS_VIRTUAL`); instead it computes `workSubmitToken` locally from the runlist hardware doorbell ID and channel hardware `ChID`.
  * **`0x20800179`** (`COPY0 = 0x09`) returned **`runlist_pri_base = 0x00d00000`** and **`runlist_id = 0x00000000`** (`[VERIFIED-HW]`), and passive reads of **`BLACKWELL_USERMODE_A` (`0xc761`) BAR0 `0x00bb0080`/`0x00bb0084` (`TIME_0`/`TIME_1`)** returned live advancing timestamps (`0x18f0b8fbe0f1fd80..0x18f0b8fbe12b3ac0`, delta `0x776d3440`, ~2.003 s), confirming BAR0 `0x00bb0000` is the live GB202 usermode aperture (`+0x90` = `0x00bb0090` `NOTIFY_CHANNEL_PENDING`).
  * **Host CPU BAR0 reads at `0x00d00000` (`runlist_pri_base` for `COPY0 = 0x09`) `[VERIFIED-HW]`:** `+0x004` (`0x00d00004`) = `0x00000000`, `+0x008` (`0x00d00008`) = `0x00000000`, **`+0x088` (`0x00d00088`) = `0x00000300`**, and **`+0x108` (`0x00d00108`) = `0xbadf5040`** (explicit PRIV violation). Host drivers **must NOT fail-close** on CPU BAR0 `runlist_pri_base` or `NV_CHRAM_CHANNEL` reads.
  * **Grouped TSG `0xca6f` allocation & bind `[VERIFIED-HW]`, schedule-size root cause, and `0x00000000..=0x00000003` doorbell scan:**
    * Valid grouped TSG allocation (`0xa06c` -> `0x9067` -> `0xca6f` with **`hParent = hTsg`, `hContextShare = hCtxShare`, `hVASpace = 0`, `hPhysChannelGroup = 0`**, 4 SYSMEM physical descriptors with `mthdbufMem.size = 0x4000`) **succeeded `NV_OK`** (`cid = 4`), followed by **`0xcab5` -> `NV_OK`** and **`0xa06f0104` (`NVA06F_CTRL_CMD_BIND`, 4 B `0x09` on grouped `0xca6f`) -> `NV_OK`**.
    * Calling **`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06c0101`, target = `hTsg`, `bytes = 27` = 24 B header + 3 B `[1, 0, 0]`)** returned `rpc_status = 0x00000000`, **`inner_status = 0x0000001f` (`NV_ERR_INVALID_ARGUMENT`)** — matching `0xa06f0103`'s `inner_status = 0x1f` at 1 B, 3 B, and 4 B. Verbatim header inspection of `570.144` `ctrla06fgpfifo.h` and `ctrla06c.h` confirms both `NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS` and `NVA06C_CTRL_GPFIFO_SCHEDULE_PARAMS` are **exactly 2 bytes** (`+0 u8 bEnable`, `+1 u8 bSkipSubmit`, i.e., **`[1, 0]`** to enable and **`[0, 0]`** to disable; `paramsSize = 2`, total `GSP_RM_CONTROL` payload = **26 bytes**).
    * On the direct fallback channel (`cid = 5`, `0xcab5` OK, `0xa06f0104` OK, unscheduled because 3 B schedule had failed), writing `USERD.GPPut = 1` (`+0x08c`) and ringing BAR0 `0x00bb0090` with `0x00000000`, `0x00000001`, `0x00000002`, and `0x00000003` all timed out with `semaphore = 0`, `USERD +0x88 = 0`, zero MMU faults, and zero RC events. Verbatim inspection of `570.144` `kernel_fifo_gb202.c` and mainline Nouveau `engine/fifo/gb202.c` confirms GB202 requires **bit 30 (`0x40000000`, `NV_VIRTUAL_FUNCTION_DOORBELL_RUNLIST_DOORBELL_ENABLE`)** in the 32-bit doorbell token (`0x40000000 | ((runlist_id & 0x3fff) << 16) | (hw_chid & 0xffff)`), in addition to 2-byte scheduling (`0xa06f0103` or `0xa06c0101` `[1, 0]`) and host-pinned `hw_chid >= 1` (`rsvd_chids = 1` on R570).

[COMMUNITY-RE] After `GSP_INIT_DONE` (`0x1001`) and `GET_GSP_STATIC_INFO`
(RPC 65), the minimum offscreen hardware proof copies a known 64 KiB
pattern Host Sysmem -> VRAM A -> VRAM B -> Host Readback using a
Blackwell Copy Engine channel with a 64-bit hardware semaphore fence,
without touching display channels or raw BAR1 offsets.

### Enabled GB202 RM class IDs (570.144 `g_gpu_class_list.c`)

[COMMUNITY-RE] Exact RM object classes for GB202 in NVIDIA 570.144
([g_gpu_class_list.c](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/nvidia/generated/g_gpu_class_list.c));
classes marked `[VERIFIED-HW]` succeeded on GB202 `570.144.00` silicon:

| Object role | Class name | Hex ID | Parent | Allocation parameter struct / RPC |
|---|---|---:|---|---|
| Root client `[VERIFIED-HW]` | `NV01_ROOT` (`NV01_ROOT_CLIENT`) | `0x0000` (`0x0041`) | `0` (null) | `NV0000_ALLOC_PARAMETERS` (72 bytes) via `GSP_RM_ALLOC`; use `0x0000` for kernel privilege (`0x0081`/`0x0082`) |
| Device `[VERIFIED-HW]` | `NV01_DEVICE_0` | `0x0080` | Root | `NV0080_ALLOC_PARAMETERS` (56 bytes) via `GSP_RM_ALLOC` |
| Subdevice `[VERIFIED-HW]` | `NV20_SUBDEVICE_0` | `0x2080` | Device | `NV2080_ALLOC_PARAMETERS` (4 bytes: `u32 subDeviceId = 0`) |
| GPU VASpace `[VERIFIED-HW]` | `FERMI_VASPACE_A` | `0x90f1` | Device | `NV_VASPACE_ALLOCATION_PARAMETERS` (48 bytes) |
| Usermode doorbell `[VERIFIED-HW]` | `BLACKWELL_USERMODE_A` | `0xc761` | Subdevice | empty (`paramsSize = 0`; `0xc661` omitted on GB202) |
| Host DMA sysmem list `[VERIFIED-HW]` | `NV01_MEMORY_LIST_SYSTEM` | `0x0081` | Device | `rpc_alloc_memory_v13_01` via `ALLOC_MEMORY` (RPC 4, `0x40001010` cached or `0x40000010` uncached) |
| Physical VRAM list (GSP wire) `[VERIFIED-HW]` | `NV01_MEMORY_LIST_FBMEM` | `0x0082` | Device | `rpc_alloc_memory_v13_01` via `ALLOC_MEMORY` (RPC 4, `0x40000210` multi-page / `0x40000200` 1-PFN) |
| Local VRAM (GSP internal `FB[2]`) `[VERIFIED-HW]` | `NV01_MEMORY_LOCAL_USER` | `0x0040` | Device | `NV_MEMORY_ALLOCATION_PARAMS` (128 bytes); allocates from GSP-RM reserved `FB[2]`, not host `FB[1]` |
| Virtual memory range `[VERIFIED-HW]` | `NV50_MEMORY_VIRTUAL` | `0x50a0` | Device | `NV_MEMORY_ALLOCATION_PARAMS` (128 bytes, `flags = 0x00080000`) |
| Channel Group (TSG) `[VERIFIED-HW]` | `KEPLER_CHANNEL_GROUP_A` | `0xa06c` | Device | `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` (20 bytes) |
| Context Share (TSG subcontext) `[VERIFIED-HW]` | `FERMI_CONTEXT_SHARE_A` | `0x9067` | Channel Group | `NV_CTXSHARE_ALLOCATION_PARAMETERS` (12 bytes) |
| GPFIFO Channel `[VERIFIED-HW]` | `BLACKWELL_CHANNEL_GPFIFO_B` (`_A`) | `0xca6f` (`0xc96f`) | Device (`0x0080`) or Channel Group (`0xa06c`) | `NV_CHANNEL_ALLOC_PARAMS` (368 bytes) via `GSP_RM_ALLOC` (RPC 103; `rpcAllocChannelDma` is stubbed on GB202) |
| Copy Engine (CE0–CE7) `[VERIFIED-HW]` | `BLACKWELL_DMA_COPY_B` | `0xcab5` | GPFIFO Channel | `NVB0B5_ALLOCATION_PARAMETERS` (8 bytes: `version = 1`, `engineType = 0x09`; `0xc9b5` omitted on GB202) |

### Root client (`0x0000`/`0x0041`) and `FERMI_VASPACE_A` (`0x90f1`) allocation contracts

[VERIFIED-HW] All five object allocations below (`0x0000`, `0x0041`, `0x0080`,
`0x2080`, and `0x90f1`) succeeded over raw `GSP_RM_ALLOC` (RPC 103) on
GB202 `570.144.00` silicon; offsets are little-endian with x86-64 natural
alignment ([cl0000.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/class/cl0000.h),
[nvos.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/nvos.h),
[Nouveau R535 GSP client](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/gsp.c.html)):

1. **Root client via `GSP_RM_ALLOC` (`rpc_gsp_rm_alloc_v03_00`, function 103):**
   * Header handles: `hClient` = chosen nonzero client handle (e.g., `0xc1d00001`), `hParent = 0` (`NV01_NULL_OBJECT`), `hObject = hClient`, `hClass` = **`0x00000000` (`NV01_ROOT`, kernel-privileged root — `[VERIFIED-HW]` on GB202 `570.144.00` and required for `RPC 4` `0x0081`/`0x0082` physical memory lists)** vs `0x00000041` (`NV01_ROOT_CLIENT`, user-privilege client), `flags = 0`, `paramsSize = 72`.
   * Inline **`NV0000_ALLOC_PARAMETERS` (72 bytes, `0x48`):**
     * `+0` (`u32`): `hClient` (same client handle)
     * `+4` (`u32`): `processID` (`0xffffffff` for kernel-originated client in Nouveau)
     * `+8` (`[u8; 64]`): `processName` (`NV_PROC_NAME_MAX_LENGTH = 64`, NUL-terminated ASCII or zero)
2. **Device (`0x0080`, `NV0080_ALLOC_PARAMETERS`, 56 bytes) and Subdevice (`0x2080`, `NV2080_ALLOC_PARAMETERS`, 4 bytes):**
   * `NV0080_ALLOC_PARAMETERS`: `+0` `u32 deviceId` (`0`), `+4` `u32 hClientShare`, `+8` `u32 hTargetClient`, `+12` `u32 hTargetDevice`, `+16` `u32 flags`, `+20` 4-byte pad, `+24` `u64 vaSpaceSize`, `+32` `u64 vaStartInternal`, `+40` `u64 vaLimitInternal`, `+48` `u32 vaMode`, `+52` 4-byte pad.
   * `NV2080_ALLOC_PARAMETERS`: `+0` `u32 subDeviceId` (`0`).
3. **GPU VASpace (`0x90f1` `FERMI_VASPACE_A`, `NV_VASPACE_ALLOCATION_PARAMETERS`, 48 bytes / `0x30`):**

| Offset | Width | Field | Cold-boot RM-managed value / flags |
|---:|---:|---|---|
| `0x00` (0) | 4 | `index` (`u32`) | `0` (`NV_VASPACE_ALLOCATION_INDEX_GPU_NEW`) |
| `0x04` (4) | 4 | `flags` (`u32`) | `0` (`NONE`) or **`0x00000008` (`BIT(3)` = `NV_VASPACE_ALLOCATION_FLAGS_IS_EXTERNALLY_OWNED`)** for host-built page directories bound via `0x00801813` (`SET_PAGE_DIRECTORY`); exact bit positions for `ENABLE_PAGE_FAULTING` and `VA_INTERNALIZED` remain `[PROVISIONAL]` |
| `0x08` (8) | 8 | `vaSize` (`u64`) | Total virtual address window size (e.g., `1 << 40`, or `0` for RM default) |
| `0x10` (16) | 8 | `vaStartInternal` (`u64`) | `0` (unused) |
| `0x18` (24) | 8 | `vaLimitInternal` (`u64`) | `0` (unused) |
| `0x20` (32) | 4 | `bigPageSize` (`u32`) | `0` (RM default 64 KiB) or `0x10000` |
| `0x24` (36) | 4 | *(padding)* (`[u8; 4]`) | Zero |
| `0x28` (40) | 8 | `vaBase` (`u64`) | Base GPU VA (e.g., `0x100000` or `0` for RM default) |

### VRAM allocation, host sysmem registration and GPU VA mapping (R570.144)

[COMMUNITY-RE] Wire payloads in NVIDIA 570.144
([nvos.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/nvos.h),
[video_mem.c](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/nvidia/src/kernel/mem_mgr/video_mem.c),
[Nouveau R535 FBSR](https://codebrowser.dev/linux/linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp/rm/r535/fbsr.c.html)):

#### Architectural split for VRAM over GSP RPC (`0x0082` in `FB[1]` vs `0x0040` in `FB[2]`)

[VERIFIED-HW] Under NVIDIA's GSP-RM architecture, **the host CPU driver owns
the main 31.52 GiB physical VRAM heap** (the usable non-protected `FB[1]`
region returned by `GET_GSP_STATIC_INFO` — `0x20000..=0x7e192ffff` on this
GB202), whereas direct `0x0040` allocations inside GSP-RM draw only from
GSP-RM's small internal reserved region (`FB[2]`):

1. **Primary host-owned `FB[1]` VRAM wire path (`ALLOC_MEMORY`, RPC 4, `0x0082` `NV01_MEMORY_LIST_FBMEM`) `[VERIFIED-HW]`:**
   In `open-gpu-kernel-modules` `570.144`, host-side VRAM allocations carve
   physical VRAM pages from `FB[1]` and register them with GSP-RM via
   **`ALLOC_MEMORY` (RPC 4, `rpc_alloc_memory_v13_01`)** using
   **`hClass = 0x00000082` (`NV01_MEMORY_LIST_FBMEM`)** under a
   kernel-privileged **`NV01_ROOT` (`0x0000`)** client. On bare metal, carve
   disjoint 64 KiB-aligned VRAM slices inside `FB[1]` strictly above the live
   GOP framebuffer (`0x0..0x01680000`, e.g., `0x02000000` and `0x02100000`)
   and register each multi-page slice with **`flags = 0x40000210`
   (`NONCONTIGUOUS`)** and `format = 6` (`[VERIFIED-HW]` `NV_OK` on GB202
   `570.144.00`; note that `CONTIGUOUS` `0x40000200` accepts `pageCount = 1`
   only and rejects `pageCount = 16` with `0x1f`).
2. **Direct `0x0040` (`NV01_MEMORY_LOCAL_USER`) behavior `[VERIFIED-HW]`:**
   With corrected `NV_MEMORY_ALLOCATION_PARAMS` (`type = 0` `IMAGE`,
   `flags = 0`, `attr = 1 << 27`, `attr2 = 1 << 2`,
   `rangeLo = rangeHi = alignment = 0`, `size = 0x10000`, `limit = 0xffff`,
   `hVASpace = 0`, `numaNode = 0`), direct `GSP_RM_ALLOC` for `0x0040`
   returned **`NV_OK` (`0x00000000`)** on GB202 `570.144.00`, allocating
   **`offset = 0x7e19f0000`** inside **`FB[2]`** (GSP-RM's internal reserved
   region, outside host-owned `FB[1]`). Earlier Trial #1 failure (`0x1f`) was
   caused by `type = 1` (`NVOS32_TYPE_DEPTH`), nonzero `rangeLo`/`rangeHi` and
   `alignment` with `flags = 0`, `limit = 0`, and `numaNode = -1`. Because
   `0x0040` consumes GSP-RM's small `FB[2]` internal heap rather than the
   31.52 GiB `FB[1]` region, host drivers must use **`ALLOC_MEMORY` (RPC 4,
   `0x0082`, `flags = 0x40000210`)** for general VRAM buffers in `FB[1]`.

#### 1. `NV_MEMORY_ALLOCATION_PARAMS` (128 bytes / `0x80`, 8-byte aligned)

Used by `NV50_MEMORY_VIRTUAL` (`0x50a0`, `[VERIFIED-HW]` on GB202 `570.144.00`)
and GSP-internal `NV01_MEMORY_LOCAL_USER` (`0x0040`, `[VERIFIED-HW]` into
`FB[2]` on GB202 `570.144.00`) via `GSP_RM_ALLOC` (RPC 103):

| Offset | Width | Field | Encoding / notes |
|---:|---:|---|---|
| `0x00` (0) | 4 | `owner` (`u32`) | Owner client handle |
| `0x04` (4) | 4 | `type` (`u32`) | `NVOS32_TYPE`: **`0` = `IMAGE`** (standard linear buffers/images), **`1` = `DEPTH`** (depth/stencil — do not use for linear data), **`13` = `NOTIFIER`** |
| `0x08` (8) | 4 | `flags` (`u32`) | `NVOS32_ALLOC_FLAGS`: **`0x00080000` = `VIRTUAL`** (`[VERIFIED-HW]` for `0x50a0`); `0` for plain allocations (`USE_BEGIN_END`, `ALIGNMENT_FORCE`, `IGNORE_BANK_PLACEMENT`, `PERSISTENT_VIDMEM`, `MAP_NOT_REQUIRED`, `MEMORY_HANDLE_PROVIDED` bit masks remain `[UNKNOWN]`) |
| `0x0c` (12) | 4 | `width` (`u32`) | `0` for linear buffers |
| `0x10` (16) | 4 | `height` (`u32`) | `0` for linear buffers |
| `0x14` (20) | 4 | `pitch` (`i32`) | `0` for linear buffers |
| `0x18` (24) | 4 | `attr` (`u32`) | Bits `28:27` `PHYSICALITY` (`0` = `DEFAULT`, `1` = `CONTIGUOUS`, `2` = `ALLOW_NONCONTIGUOUS`, `3` = `NONCONTIGUOUS`); bits `26:25` `LOCATION` (`0` = `VIDMEM`, `1` = `PCI`, `2` = `COHERENT`); bits `24:23` `PAGE_SIZE` (`0` = `DEFAULT`, `1` = `HUGE`) |
| `0x1c` (28) | 4 | `attr2` (`u32`) | Bits `3:2` `GPU_CACHEABLE` (`1` = `YES`, `2` = `NO`); bits `21:20` `PAGE_SIZE_HUGE_2MB` (`1` = 2 MiB); bits `23:22` `PROTECTION_USER_READ_ONLY` (`1`) |
| `0x20` (32) | 4 | `format` (`u32`) | `0` (for `0x50a0`), or `6` (`NV_MMU_PTE_KIND_GENERIC_MEMORY`) / `0` for linear `IMAGE` |
| `0x24` (36) | 4 | `comprCovg` (`u32`) | `0` |
| `0x28` (40) | 4 | `zcullCovg` (`u32`) | `0` |
| `0x2c` (44) | 4 | *(padding)* | Zero |
| `0x30` (48) | 8 | `rangeLo` (`u64`) | `0` unless paired with `NVOS32_ALLOC_FLAGS_USE_BEGIN_END` |
| `0x38` (56) | 8 | `rangeHi` (`u64`) | `0` unless paired with `NVOS32_ALLOC_FLAGS_USE_BEGIN_END` |
| `0x40` (64) | 8 | `size` (`u64`) | Requested allocation size in bytes (e.g., `1 << 40` for `0x50a0`, `0x10000` for 64 KiB) |
| `0x48` (72) | 8 | `alignment` (`u64`) | `0` for default unless paired with `NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE` |
| `0x50` (80) | 8 | `offset` (`u64`) | Out (allocated physical VRAM offset) or requested VA offset for `0x50a0` |
| `0x58` (88) | 8 | `limit` (`u64`) | `size - 1` (required for `0x50a0` `[VERIFIED-HW]`; also set `size - 1` on `0x0040`) |
| `0x60` (96) | 8 | `address` (`u64`) | `0` |
| `0x68` (104) | 4 | `ctagOffset` (`u32`) | `0` |
| `0x6c` (108) | 4 | `hVASpace` (`u32`) | Target `FERMI_VASPACE_A` handle (required for `0x50a0`; `0` for `0x0040`) |
| `0x70` (112) | 4 | `internalFlags` (`u32`) | `0` |
| `0x74` (116) | 4 | `tag` (`u32`) | `0` |
| `0x78` (120) | 4 | `numaNode` (`i32`) | `0` for local vidmem (`-1` tolerated on `0x50a0` `[VERIFIED-HW]`; added in R545+) |
| `0x7c` (124) | 4 | *(padding)* | Zero (aligns total size to 128 bytes) |

#### 2. Host sysmem (`0x0081`) and physical VRAM (`0x0082`) registration: `ALLOC_MEMORY` (`rpc_alloc_memory_v13_01`, function 4)

Registers pre-pinned host DMA 4 KiB pages (`0x0081`) or host-allocated
physical VRAM 4 KiB pages inside `FB[1]` (`0x0082`) directly into GSP-RM
under `hDevice`. Because `struct pte_desc` contains an 8-byte aligned
`pte_pde[]` array (`NV_ALIGN_BYTES(8)`), `alignof(struct pte_desc) == 8`
and `sizeof(struct pte_desc) == 8` (4-byte bitfield + 4-byte internal pad),
making **`sizeof(rpc_alloc_memory_v13_01) == 56` bytes (`0x38`)** plus
`pageCount × 8` bytes of `pte_pde[]` starting at **`+0x38` (56)** (total
payload size **`56 + 8 * pageCount`**, e.g., **184 bytes** for 16 pages /
64 KiB; verified from Nouveau `r535/nvrm/fbsr.h` and `r535/fbsr.c`):

| Offset | Width | Field | Encoding / notes |
|---:|---:|---|---|
| `0x00` (0) | 4 | `hClient` (`u32`) | Client handle |
| `0x04` (4) | 4 | `hDevice` (`u32`) | Device handle (`0x0080`; both `0x0081` and `0x0082` allocate directly under `hDevice`) |
| `0x08` (8) | 4 | `hMemory` (`u32`) | New memory object handle |
| `0x0c` (12) | 4 | `hClass` (`u32`) | **`0x00000081`** (`NV01_MEMORY_LIST_SYSTEM`) for host DMA sysmem; **`0x00000082`** (`NV01_MEMORY_LIST_FBMEM`) for physical VRAM slices |
| `0x10` (16) | 4 | `flags` (`u32`) | `NVOS02_FLAGS`: bits `7:4` `PHYSICALITY` (`0` = `CONTIGUOUS`, `1` = `NONCONTIGUOUS` → `0x10`); bits `11:8` `LOCATION` (`0` = `PCI`, `1` = `AGP`, **`2` = `VIDMEM` → `0x200`**); bits `15:12` `COHERENCY` (**`0` = `UNCACHED`**, **`1` = `CACHED` → `0x1000`**, `2` = `WRITE_COMBINE` → `0x2000`, `3` = `WRITE_THROUGH` → `0x3000`, `4` = `WRITE_PROTECT` → `0x4000`, `5` = `WRITE_BACK` → `0x5000`); bits `31:30` `MAPPING` (**`1` = `NO_MAP` → `0x40000000`**, `2` = `NEVER_MAP`) |
| `0x14` (20) | 4 | `pteAdjust` (`u32`) | Sub-page byte offset (`0` for 4 KiB-aligned buffers) |
| `0x18` (24) | 4 | `format` (`u32`) | `0` for `0x0081` sysmem; **`6`** (`NV_MMU_PTE_KIND_GENERIC_MEMORY`) for `0x0082` VRAM |
| `0x1c` (28) | 4 | *(padding)* | Zero (aligns `length` to 8 bytes) |
| `0x20` (32) | 8 | `length` (`u64`) | Allocation length in bytes (multiple of 4,096; e.g., `0x10000` for 64 KiB) |
| `0x28` (40) | 4 | `pageCount` (`u32`) | Number of 4 KiB pages (`length >> 12`; e.g., `16` for 64 KiB) |
| `0x2c` (44) | 4 | *(padding)* | **Zero (aligns `struct pte_desc` to 8 bytes)** |
| `0x30` (48) | 4 | `pteDesc` header (`u32`) | Bits `1:0` = `idr` (`0` = flat PFN array); bits `15:2` = `reserved1` (`0`); bits `31:16` = `length` (`pageCount` when `idr == 0`, i.e., `pageCount << 16`) |
| `0x34` (52) | 4 | *(padding)* | **Zero (aligns `pte_pde[]` inside `struct pte_desc` to 8 bytes)** |
| `0x38` (56) | `8 * pageCount` | `pte_pde[]` (`[u64]`) | **4 KiB Page Frame Numbers (`phys_addr >> 12`), NOT raw byte addresses** (host DMA PFN for `0x0081`; FB physical PFN `(vram_phys >> 12) + i` for `0x0082`) |

* **Reply format and silicon-verified `CONTIGUOUS` vs `NONCONTIGUOUS` rule for `ALLOC_MEMORY` (RPC 4)** `[VERIFIED-HW]`: On physical GB202 `570.144.00` silicon, `RPC 4` returns a synchronous 32-byte header-only completion reply on the status queue (`rpc.length == 32`, 0 payload bytes, `NV_STATUS` in `rpc.result` at slot `+64`), and requires a kernel-privileged **`NV01_ROOT` (`0x0000`)** client (Trial #4 under user-privilege `0x0041` returned `0x0000001f`). Trial #5 established the exact `PHYSICALITY` wire rule on silicon:
  * **`0x0082` with `PHYSICALITY_CONTIGUOUS` (`flags = 0x40000200`)** expects **one single base PFN** (`pageCount = 1`, `pteDesc = 1 << 16`, 64 bytes -> **`NV_OK`** for 4 KiB) and **rejects multi-PFN lists (`pageCount = 16`) with `0x0000001f`** (`NV_ERR_INVALID_ARGUMENT`).
  * **`0x0082` with `PHYSICALITY_NONCONTIGUOUS` (`flags = 0x40000210`)** accepts **N explicit 4 KiB PFNs** (`pageCount = 16`, `pteDesc = 16 << 16`, 16 × `u64` PFNs at `0x02000000`, 184 bytes -> **`NV_OK`**).
  * **`0x0081` with `PHYSICALITY_NONCONTIGUOUS` (`flags = 0x40000010`)** accepts **N explicit 4 KiB host DMA PFNs** (`format = 0`, `pageCount = 16`, `pteDesc = 16 << 16`, 184 bytes -> **`NV_OK`**).
* **Ready-to-wire `ALLOC_MEMORY` flag presets:**
  * **Host DMA sysmem (`0x0081`), cached non-contiguous (`[VERIFIED-HW]`):** `(1 << 4) | (0 << 8) | (1 << 12) | (1 << 30)` = **`0x40001010`** with `format = 0` and `pageCount` PFNs (`dma_addr >> 12`, both 4 KiB and 64 KiB verified `NV_OK` on GB202 `570.144.00`). Uncached non-contiguous (`[VERIFIED-HW]`): **`0x40000010`**; contiguous 1-PFN cached `[COMMUNITY-RE]`: **`0x40001000`**.
  * **Local physical VRAM (`0x0082`), multi-page slice inside `FB[1]` (`[VERIFIED-HW]`):** `(1 << 4) | (2 << 8) | (0 << 12) | (1 << 30)` = **`0x40000210`** (`NONCONTIGUOUS`) with `format = 6` (`NV_MMU_PTE_KIND_GENERIC_MEMORY`), `pageCount = length >> 12`, `pteDesc = pageCount << 16`, and `pte_pde[i] = (vram_phys + i * 4096) >> 12`. For single-PFN (`pageCount = 1`, 64-byte) `CONTIGUOUS` registration: **`0x40000200`** (`[VERIFIED-HW]` for 4 KiB; `[UNKNOWN]` whether `CONTIGUOUS` with `pageCount = 1` also covers `length > 4096` from a single base PFN — prefer `0x40000210` with explicit PFNs).

#### 3. Host-built GMMU Version 3 page tables and `SET_PAGE_DIRECTORY` (`0x00801813`)

[VERIFIED-HW] **`MAP_MEMORY_DMA` (RPC 14) and `UNMAP_MEMORY_DMA` (RPC 15)
are NOT implemented by bare-metal GSP-RM:** calling RPC 14 on GB202
`570.144.00` returns outer `rpc_message_header_v.rpc_result = 0x0000002a`
(**`NV_ERR_INVALID_FUNCTION`**, `"Called function is not valid"`). Those
message numbers belong to legacy vGPU guest-to-host RPCs omitted from
GSP-RM's dispatcher.

[COMMUNITY-RE] On GSP-RM (matching Linux Nouveau `r535/vmm.c`,
`vmmgh100.c`, `vmmtu102.c`, `gh100/dev_mmu.h`, `ctrl0080dma.h`, and
`ctrl90f1.h`), the host driver constructs **Hopper/Blackwell GMMU Version 3
(`NV_MMU_VER3`) 6-level 57-bit page tables** in host coherent RAM (or
`FB[1]` VRAM) and binds the root page directory to `FERMI_VASPACE_A`
(`0x90f1`) via `GSP_RM_CONTROL` (RPC 76):

##### A. Page-directory bind/unbind RM controls (`GSP_RM_CONTROL`, RPC 76)

1. **`NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY` (`0x00801813`, target = `hDevice` `0x0080`, 32 bytes / `0x20`) `[VERIFIED-HW]`:**

| Offset | Width | Field | Encoding / notes |
|---:|---:|---|---|
| `0x00` (0) | 8 | `physAddress` (`u64`) | 4 KiB-aligned (`NV_DECLARE_ALIGNED(..., 8)`) physical address of Level 5 root Page Directory (`PGD`) |
| `0x08` (8) | 4 | `numEntries` (`u32`) | **`2`** on 57-bit Hopper/Blackwell (`1 << desc->bits` where `gh100_vmm_desc_16[5]` root PGD has `bits = 1`, `[VERIFIED-HW]`) |
| `0x0c` (12) | 4 | `flags` (`u32`) | Bits `1:0` `APERTURE`: **`0` = `VIDMEM`**, **`1` = `SYSMEM_COH`**, **`2` = `SYSMEM_NONCOH`**; bit `2:2` `PRESERVE_PDES` (`0` = `FALSE`, `1` = `TRUE`). **Do NOT set bit 3 (`0x8` `ALL_CHANNELS`)** when passing `hVASpace` — **`0x00000001`** (`SYSMEM_COH`) verified `NV_OK` on GB202 `570.144.00` (or **`0x00000000`** for `VIDMEM`) |
| `0x10` (16) | 4 | `hVASpace` (`u32`) | `FERMI_VASPACE_A` (`0x90f1`) handle (allocated with `flags = 0x00000008` `IS_EXTERNALLY_OWNED`, `[VERIFIED-HW]`) |
| `0x14` (20) | 4 | `chId` (`u32`) | `0` |
| `0x18` (24) | 4 | `subDeviceId` (`u32`) | `0` (broadcast / single GPU; `subDeviceIndex + 1` for unicast) |
| `0x1c` (28) | 4 | `pasid` (`u32`) | `0` (Process Address Space ID; brings total struct size to **32 bytes / `0x20`** `[VERIFIED-HW]`) |

2. **`NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY` (`0x00801814`, target = `hDevice` `0x0080`, 8 bytes / `0x08`) `[VERIFIED-HW]`:**

| Offset | Width | Field | Encoding / notes |
|---:|---:|---|---|
| `0x00` (0) | 4 | `hVASpace` (`u32`) | `FERMI_VASPACE_A` handle |
| `0x04` (4) | 4 | `subDeviceId` (`u32`) | `0` (broadcast / single GPU; `subDeviceIndex + 1` for unicast) |

3. **Optional `NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES` (`0x90f10106`, target = `hVASpace` `0x90f1`):**
   Used only if the VASpace defines a server-reserved internal range (not required when `vaStartInternal = 0, vaLimitInternal = 0`).
   * `+0x00` `u64 pageSize`, `+0x08` `u64 virtAddrLo`, `+0x10` `u64 virtAddrHi`, `+0x18` `u32 numLevelsToCopy`, `+0x1c` 4-byte pad, `+0x20` `levels[6]` (`GMMU_FMT_MAX_LEVELS = 6`, each `{ u64 physAddress; u64 size; u32 aperture; [PROVISIONAL: u8 pageShift + 3 pad -> 24 B stride] }`, where `aperture`: `1` = `GMMU_APERTURE_VIDEO`, `3` = `SYS_NONCOH`, `4` = `SYS_COH`).

##### B. Hopper/Blackwell GMMU Version 3 (`NV_MMU_VER3`) 6-level 57-bit page tables

[COMMUNITY-RE] From Linux Nouveau `vmmgh100.c` (`gh100_vmm_desc_12`, 4 KiB
leaf pages) and `include/nvhw/ref/gh100/dev_mmu.h` (reused by GB202):

| Level | Role | VA bits indexed | Entries × Entry size | Table size | Entry format |
|---:|---|---|---|---:|---|
| 5 (Root) | `PGD` (top) | `[56]` (1 bit) | `2 × 8 B` | 4 KiB | 64-bit `NV_MMU_VER3_PDE` |
| 4 | `PD3` | `[55:47]` (9 bits) | `512 × 8 B` | 4 KiB | 64-bit `NV_MMU_VER3_PDE` |
| 3 | `PD2` | `[46:38]` (9 bits) | `512 × 8 B` | 4 KiB | 64-bit `NV_MMU_VER3_PDE` |
| 2 | `PD1` | `[37:29]` (9 bits) | `512 × 8 B` | 4 KiB | 64-bit `NV_MMU_VER3_PDE` |
| 1 | `PD0` (Dual) | `[28:21]` (8 bits) | `256 × 16 B` | 4 KiB | 128-bit `NV_MMU_VER3_DUAL_PDE` (`data[0]` = 64 KiB LPT, `data[1]` = 4 KiB SPT) |
| 0 (Leaf) | `SPT` (4 KiB) | `[20:12]` (9 bits) | `512 × 8 B` | 4 KiB | 64-bit `NV_MMU_VER3_PTE` |

*(One 2 MiB GPU VA window — e.g. `0x0020_0000..0x003f_ffff` — requires only
**6 × 4 KiB zeroed pages = 24 KiB** total across all six levels!)*

* **64-bit `NV_MMU_VER3_PDE` (Levels 5..2) and 128-bit `NV_MMU_VER3_DUAL_PDE` (Level 1: low `u64` `+0` = 64 KiB LPT with `ADDRESS_BIG` bits `51:8`, high `u64` `+8` = 4 KiB SPT with `APERTURE_SMALL` bits `66:65`, `PCF_SMALL` bits `69:67`, `ADDRESS_SMALL` bits `115:76`; leave low `u64` `+0 = 0` when 64 KiB LPT is unused):**
  * Bit `0:0`: `IS_PTE` = **`0`** (directory pointer, not terminal leaf)
  * Bits `2:1`: `APERTURE`: **`0` = `INVALID`**, **`1` = `VIDEO_MEMORY`**, **`2` = `SYSTEM_COHERENT_MEMORY`**, **`3` = `SYSTEM_NON_COHERENT_MEMORY`**
  * Bits `5:3`: `PCF`: **`0` = `VALID_CACHED_ATS_ALLOWED`**, **`1` = `VALID_UNCACHED_ATS_ALLOWED`**, **`2` = `VALID_CACHED_ATS_NOT_ALLOWED`**, **`3` = `VALID_UNCACHED_ATS_NOT_ALLOWED`**
  * Bits `51:12`: `ADDRESS` (`ADDRESS_SHIFT = 12` → OR 4 KiB-aligned `child_phys_addr` directly since bits `11:0 == 0`)
  * **Ready-to-write PDE formulas (verified verbatim against `gh100/dev_mmu.h` and `vmmgh100.c`):**
    * Child table in coherent host sysmem: Nouveau `gh100_vmm_pde` writes `child_phys | (2 << 1) | (1 << 3)` = **`child_phys | 0x0c`** (`SYSMEM_COH | VALID_UNCACHED_ATS_ALLOWED`; cached variant without ATS is `child_phys | 0x14`).
    * Child table in VRAM (`FB[1]`): `child_phys | (1 << 1) | (2 << 3)` = **`child_phys | 0x12`** (`VIDEO_MEMORY | VALID_CACHED_ATS_NOT_ALLOWED`).
* **64-bit `NV_MMU_VER3_PTE` (Level 0 `SPT`, 4 KiB leaf page, verified verbatim against `gh100/dev_mmu.h` and `vmmgh100.c`):**
  * Bit `0:0`: `VALID` = **`1`**
  * Bits `2:1`: `APERTURE`: **`0` = `VIDEO_MEMORY`**, `1` = `PEER_MEMORY`, **`2` = `SYSTEM_COHERENT_MEMORY`**, **`3` = `SYSTEM_NON_COHERENT_MEMORY`** *(note: `VIDEO_MEMORY` is `0` in PTE vs `1` in PDE!)*
  * Bits `7:3`: `PCF`: **`0x10` = `REGULAR_RW_ATOMIC_CACHED_ACD`**, **`0x11` = `REGULAR_RW_ATOMIC_UNCACHED_ACD`**
  * Bits `11:8`: `KIND`: **`0x0`** = `NV_MMU_PTE_KIND_PITCH` (linear pitch for host sysmem and pitch VRAM buffers), **`0x6`** = `NV_MMU_PTE_KIND_GENERIC_MEMORY` (mandatory for all uncompressed block-linear VRAM surfaces on GB202, including NV12 video, 2D/3D render targets, and Copy Engine block-linear DMA, per `gh100/dev_mmu.h` and Mesa NIL `gb202_choose_pte_kind`)
  * Bits `51:12`: `ADDRESS` (`ADDRESS_SHIFT = 12` → OR 4 KiB-aligned `page_phys_addr` directly; `ADDRESS_VID` spans bits `39:12`)
  * **Ready-to-write 4 KiB Leaf PTE formulas:**
    * VRAM pitch RW cached (`KIND = 0x0`): `vram_phys | 1 | (0 << 1) | (0x10 << 3) | (0 << 8)` = **`vram_phys | 0x081`** (uncached: **`vram_phys | 0x089`**).
    * **VRAM block-linear RW cached (`KIND = 0x6`, `NV_MMU_PTE_KIND_GENERIC_MEMORY`):** `vram_phys | 1 | (0 << 1) | (0x10 << 3) | (0x6 << 8)` = **`vram_phys | 0x681`** (uncached: **`vram_phys | 0x689`**). Using `KIND = 0x0` for block-linear surfaces bypasses Blackwell's L2/FB swizzle path and produces intra-GOB swizzle mismatches.
    * Coherent host sysmem pitch RW (`KIND = 0x0`): Nouveau `gh100_vmm_valid` sets `vol = true` for `HOST` target, yielding `host_phys | 1 | (2 << 1) | (0x11 << 3)` = **`host_phys | 0x8d`** (`REGULAR_RW_ATOMIC_UNCACHED_ACD`, ensuring GPU L2 never serves stale lines for CPU-written pushbuffers/semaphores; cached variant is **`host_phys | 0x85`**).

###### 2 MiB VRAM leaf at PD0

[COMMUNITY-RE] A PD0 slot occupies 16 bytes and covers virtual addresses with the same bits
`[56:21]`. Setting bit 0 selects a terminal PTE. Its eight bytes start at slot offset 0.
The remaining 21 VA bits give the byte offset within the 2 MiB physical frame. The upper
eight bytes contain no terminal PTE fields and can be zero.
[NVIDIA R570 VER3 dual PDE and PTE field definitions](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/hopper/gh100/dev_mmu.h#L76-L185)

[COMMUNITY-RE] In the terminal word, bit 0 is valid, bits `[2:1]` select local VRAM with
value 0, and bits `[7:3]` select cached, read/write, atomic access with value `0x10`.
Pitch-linear memory uses kind 0 in bits `[11:8]`. The local VRAM address occupies bits
`[39:12]`, with `[20:12]` zero for a 2 MiB frame. The resulting word for this mapping is
the aligned physical byte address OR `0x81`.
[NVIDIA R570 VER3 PTE fields](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/hopper/gh100/dev_mmu.h#L123-L185),
[NVIDIA R570 GB202 memory kinds](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/570.144/src/common/inc/swref/published/blackwell/gb202/dev_mmu.h#L24-L26)

##### C. GPU MMU TLB flush (`tu102_vmm_flush`, shared by `gh100_vmm`) `[VERIFIED-HW]`

[VERIFIED-HW] On physical GB202 `570.144.00` silicon, BAR0
`0x00b830a0` / `0x00b830a4` / `0x00b830b0 = 0x80000001` executed cleanly and
cleared bit 31 (matching Nouveau `vmmgh100.c` / `vmmtu102.c` `tu102_vmm_flush`):

| BAR0 offset | Width | Role | Value written |
|---:|---:|---|---|
| `0x00b830a0` | 4 | `MMU_INVALIDATE_PDB` (low) | `(root_pd_phys >> 8) as u32` (no extra bits OR'd for VRAM PDB; `[PROVISIONAL]` verify whether sysmem PDB needs bit 1 aperture encoding or succeeds as-is) |
| `0x00b830a4` | 4 | `MMU_INVALIDATE_UPPER_PDB` | `(root_pd_phys >> 40) as u32` (`0` for physical addresses `< 1 TiB`) |
| `0x00b830b0` | 4 | `MMU_INVALIDATE` (trigger) | Write `0x80000001` (`TRIGGER | PAGE_ALL`; OR `0x04` for `HUB_ONLY` if BAR active), then poll until bit 31 (`0x80000000`) clears |

*(Flush CPU caches / `mfence` after writing page-table entries and before
triggering `0x00b830b0`; note also `0x00b830a0..0x00b830b0` lies in the
Hopper/Blackwell VF MMU window — verify passively that reads do not return
`0xbadfxxxx` before relying on it.)*

#### 4. Minimal R570.144 raw GSP RPC GPU VA mapping sequence

[COMMUNITY-RE] Because `MAP_MEMORY_DMA` (RPC 14) is absent from GSP-RM
(`0x0000002a` `NV_ERR_INVALID_FUNCTION` `[VERIFIED-HW]`), GPU VA mapping
without `nvidia.ko` / UVM uses six clean steps matching Nouveau
`r535/vmm.c` + `vmmgh100.c` (`NV50_MEMORY_VIRTUAL` `0x50a0` is not required):

1. Allocate `FERMI_VASPACE_A` (`0x90f1`, `[VERIFIED-HW]` with both `flags = 0x8` and `0x0`) with
   `NV_VASPACE_ALLOCATION_PARAMETERS`: `index = 0`,
   **`flags = 0x00000008` (`IS_EXTERNALLY_OWNED`)**, and full VA bounds
   (**`vaBase = 0, vaSize = 0`** for RM default 57-bit VA, or
   `vaBase = 0x0020_0000, vaSize = 1 << 40` — do not pass a tiny 2 MiB
   `vaSize` that mismatches the 57-bit root PGD span).
2. Allocate 6 zeroed 4 KiB-aligned pages (`24 KiB`) for the 6-level
   `NV_MMU_VER3` page table (Root `PGD`, `PD3`, `PD2`, `PD1`, Dual `PD0`,
   and Leaf `SPT`) in coherent host RAM (or `FB[1]` VRAM) and wire Level 5 ->
   Level 1 `PDE` entries (writing Level 0 `SPT` pointer into the **high `u64`
   `+8`** of the Level 1 Dual-PDE entry, with low `u64` `+0 = 0`).
3. Populate Level 0 `SPT` 4 KiB `NV_MMU_VER3_PTE` entries for every 4 KiB page
   of the GPFIFO/pushbuffer, Host Src, Host Dst, Host Semaphore
   (`host_phys | 0x85` coherent cached), and two disjoint 64 KiB `FB[1]`
   VRAM slices strictly above the GOP scanout (`0x0..0x01680000`, e.g.,
   `0x02000000` and `0x02100000`, PTE = `vram_phys | 0x81`) at chosen disjoint
   GPU VAs inside `0x0020_0000..0x003f_ffff`; flush CPU writes (`mfence`).
4. Bind the root Page Directory to `hVASpace` via `GSP_RM_CONTROL` (RPC 76,
   target = `hDevice`, cmd = **`0x00801813`** `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY`,
   **32 bytes**): `physAddress = root_pd_phys`, **`numEntries = 2`**,
   **`flags = 0x00000001`** (`SYSMEM_COH` only — or **`0x00000000`** for
   `VIDMEM` PDB; do NOT set bit 3 `0x8`), `hVASpace = hVASpace`, `chId = 0`,
   `subDeviceId = 0`, `pasid = 0`.
5. Register any buffers needed by RM handles (USERD, GPFIFO ring if referenced
   by `hObjectBuffer` / `hUserdMemory[0]`) via `ALLOC_MEMORY` (RPC 4, `0x0081`,
   `flags = 0x40001010` `[VERIFIED-HW]`), and flush GPU MMU TLB via BAR0
   `0x00b830a0..0x00b830b0` (`0x80000001`, wait bit 31 clear) if the register
   window is unlocked.
6. On teardown, unbind the root Page Directory via `GSP_RM_CONTROL` (RPC 76,
   target = `hDevice`, cmd = **`0x00801814`**
   `NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY`, 8 bytes: `hVASpace`, `0`)
   before calling `FREE` on `hVASpace` and `UNLOADING_GUEST_DRIVER`.

### Channel group, context share, `NV_CHANNEL_ALLOC_PARAMS` (R570.144) and USERD page

[COMMUNITY-RE] Field layouts verified verbatim against NVIDIA 570.144
([alloc_channel.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/alloc/alloc_channel.h),
[nvlimits.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/nvlimits.h),
[cl9067.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/class/cl9067.h),
[clb0b5sw.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/class/clb0b5sw.h),
`g_rpc_private.h`, `g_kernel_channel_nvoc.h`, `kernel_channel.c`, and
`kernel_fifo_gh100.c`) and mainline Linux Nouveau R535/R570 (`r570/fifo.c`,
`r570/nvrm/fifo.h`, `r535/fifo.c`, `r535/ce.c`, `nvif/chanc36f.c`):

* **Channel allocation RPC on GB202:** In `570.144` `g_rpc_private.h`,
  `rpcAllocChannelDma` (`NV_VGPU_MSG_FUNCTION_ALLOC_CHANNEL_DMA`) is bound to
  `rpcAllocChannelDma_STUB` across TU10X through GB202. Bare-metal GSP-RM
  always allocates `0xca6f`, `0xa06c`, `0x9067`, and `0xcab5` via
  **`GSP_RM_ALLOC` (RPC 103, `rpc_gsp_rm_alloc_v03_00`, 32-byte header)**
  followed inline by the class parameter struct.
* **`NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` (`0xa06c`, 20 bytes, parent = `hDevice`) `[VERIFIED-HW]`:** `+0` `u32 hObjectError` (`0`), `+4` `u32 hObjectECCError` (`0`), `+8` `u32 hVASpace`, `+12` `u32 engineType` (e.g., `0x09` `COPY0` or selected async `COPYn`), `+16` `u8 bIsCallingContextVgpuPlugin` (`0`), `+17..+19` zero pad.
* **`NV_CTXSHARE_ALLOCATION_PARAMETERS` (`0x9067` `FERMI_CONTEXT_SHARE_A`, 12 bytes, parent = Channel Group `0xa06c`) `[VERIFIED-HW]`:** `+0` `u32 hVASpace`, `+4` `u32 flags` (`0` default or `0x00000002` `NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_ASYNC`), `+8` `u32 subctxId` (`0` in; assigned subcontext ID out).
* **`NV_MEMORY_DESC_PARAMS` (24 bytes):** `+0` `u64 base`, `+8` `u64 size`, `+16` `u32 addressSpace` (`1` = `NV_ADDRESS_SPACE_SYSMEM`, `2` = `NV_ADDRESS_SPACE_FBMEM`), `+20` `u32 cacheAttrib` (`0` = `NV_MEMORY_CACHED`, `1` = `NV_MEMORY_UNCACHED`, `2` = `NV_MEMORY_WRITECOMBINED`).
* **`NV_CHANNEL_ALLOC_PARAMS` (`typedef NV_CHANNEL_ALLOC_PARAMS NV_CHANNELGPFIFO_ALLOCATION_PARAMETERS`, `0xca6f`/`0xc96f`, R570.144 / V570, total size 368 bytes / `0x170`, 8-byte aligned) `[VERIFIED-HW]`:** Constants: `NV_MAX_SUBDEVICES = 8`, `CC_CHAN_ALLOC_IV_SIZE_DWORD = 3`, `CC_CHAN_ALLOC_NONCE_SIZE_DWORD = 8`; `tpcConfigID` (`u32`) sits at offset **`360` (`0x168`)** and is the **final field** in R570.144 (364 B + 4 B 8-byte tail pad = **368 B**).

| Offset | Width | Field | Type / notes |
|---:|---:|---|---|
| `0x00` (0) | 4 | `hObjectError` | `u32` (`0` when error notifier is `NONE`) |
| `0x04` (4) | 4 | `hObjectBuffer` | `u32` (`0`; unused on GSP-RM — cleared to `0` by `_kchannelSendChannelAllocRpc`) |
| `0x08` (8) | 8 | `gpFifoOffset` | `u64` (4 KiB-aligned GPU VA of GPFIFO ring buffer mapped in the host GMMU v3 page tables) |
| `0x10` (16) | 4 | `gpFifoEntries` | `u32` (power-of-two entry count, e.g., `128` = 1 KiB ring or `1024` = 8 KiB ring) |
| `0x14` (20) | 4 | `flags` | `u32` (`NVOS04_FLAGS_*`, complete 32-bit table below; pin host-chosen `hw_chid` via **`(1 << 21) | ((hw_chid / 8) << 12) | ((hw_chid % 8) << 8)`**, with **`hw_chid >= 1`** on R570 because `r570_fifo.rsvd_chids == 1`) |
| `0x18` (24) | 4 | `hContextShare` | `u32` (**MUST be `0`** when `hParent == hDevice`; **set to `hCtxShare`** (`0x9067`, whose parent MUST be `hTsg`) when `hParent == hTsg` (`0xa06c`)) |
| `0x1c` (28) | 4 | `hVASpace` | `u32` (`hVASpace` when `hParent == hDevice` and `hContextShare == 0`; **MUST be `0`** when `hParent == hTsg` or `hContextShare != 0` — non-zero returns `0x1f`) |
| `0x20` (32) | 32 | `hUserdMemory[8]` | `[u32; 8]` (all `0` in physical descriptor mode per `r570_chan_alloc`) |
| `0x40` (64) | 64 | `userdOffset[8]` | `[u64; 8]` (all `0` for dedicated USERD backing) |
| `0x80` (128) | 4 | `engineType` | `u32` (selected CE engine type from `0x20801112`/`0x20800170`, e.g., async `COPYn` or `0x09` `COPY0`) |
| `0x84` (132) | 4 | `cid` | `u32` (`0` in; software unique counter `currentChannelUniqueId` out — **NOT the hardware `ChID` used by the doorbell!** Pin hardware `hw_chid` via `flags` below) |
| `0x88` (136) | 4 | `subDeviceId` | `u32` (`0`) |
| `0x8c` (140) | 4 | `hObjectEccError` | `u32` (`0`) |
| `0x90` (144) | 24 | `instanceMem` | `NV_MEMORY_DESC_PARAMS` (**REQUIRED on bare-metal GSP-RM**: `size = 0x1000` / 4 KiB `NV_RAMIN_ALLOC_SIZE`, 4 KiB-aligned) |
| `0xa8` (168) | 24 | `userdMem` | `NV_MEMORY_DESC_PARAMS` (**REQUIRED on bare-metal GSP-RM**: `size = 0x200` inside a **host-zeroed** 4 KiB-aligned page) |
| `0xc0` (192) | 24 | `ramfcMem` | `NV_MEMORY_DESC_PARAMS` (**REQUIRED on bare-metal GSP-RM**: `base = instanceMem.base`, `size = 0x200`) |
| `0xd8` (216) | 24 | `mthdbufMem` | `NV_MEMORY_DESC_PARAMS` (**REQUIRED on bare-metal GSP-RM**: `size` MUST match **`NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE` (`0x20802a08`, 4 B)** = `0x4000` `[VERIFIED-HW]`, `addressSpace = 1` SYSMEM, `cacheAttrib = 0` CACHED) |
| `0xf0` (240) | 4 | `hPhysChannelGroup` | `u32` (**always `0` from bare-metal clients**: `kchannelConstruct_IMPL` clears `hPhysChannelGroup` to `0` on entry and identifies the parent TSG from `GSP_RM_ALLOC.hParent`) |
| `0xf4` (244) | 4 | `internalFlags` | `u32` (`NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS_*`, complete bitfield table below; Nouveau `r570_chan_alloc` sets **`0x00000014`** (`USER | ERROR_NONE | ECC_NONE`) or **`0x00000015`** (`ADMIN | ERROR_NONE | ECC_NONE`)) |
| `0xf8` (248) | 24 | `errorNotifierMem` | `NV_MEMORY_DESC_PARAMS` (zero) |
| `0x110` (272) | 24 | `eccErrorNotifierMem` | `NV_MEMORY_DESC_PARAMS` (zero) |
| `0x128` (296) | 4 | `ProcessID` | `u32` (`0`) |
| `0x12c` (300) | 4 | `SubProcessID` | `u32` (`0`) |
| `0x130` (304) | 12 | `encryptIv[3]` | `[u32; 3]` (zero on non-CC) |
| `0x13c` (316) | 12 | `decryptIv[3]` | `[u32; 3]` (zero on non-CC) |
| `0x148` (328) | 32 | `hmacNonce[8]` | `[u32; 8]` (zero on non-CC) |
| `0x168` (360) | 4 | `tpcConfigID` | `u32` (`0`; final field in R570.144) |
| `0x16c` (364) | 4 | *(padding)* | Zero (aligns total size to 368 bytes / `0x170`) |

* **Exact `NVOS04_FLAGS_*` (`NV_CHANNEL_ALLOC_PARAMS +0x14`, 32 bits, verified verbatim from `r570/nvrm/fifo.h` and `kernel_channel.c`):**

| Bits | Field | Values / cold-boot setting |
|---:|---|---|
| `1:0` | `CHANNEL_TYPE` | `0` = `PHYSICAL` (required; `1` `VIRTUAL` and `2` `PHYSICAL_FOR_VIRTUAL` are obsolete) |
| `2:2` | `VPR` (`CC_SECURE`) | `0` = `FALSE` |
| `3:3` | `CHANNEL_SKIP_MAP_REFCOUNTING` | `0` = `FALSE` |
| `4:4` | `GROUP_CHANNEL_RUNQUEUE` | `0` = `DEFAULT` (`1` = `ONE`) |
| **`5:5`** | **`PRIVILEGED_CHANNEL`** | **`0` = `FALSE`, `1` = `TRUE`** *(supersedes an earlier revision's incorrect bit-3 entry)* |
| `6:6` | `DELAY_CHANNEL_SCHEDULING` | `0` = `FALSE`, `1` = `TRUE` |
| `7:7` | `CHANNEL_DENY_PHYSICAL_MODE_CE` | `0` = `FALSE` |
| **`10:8`** | **`CHANNEL_USERD_INDEX_VALUE`** | **`hw_chid % 8`** (3-bit USERD slot inside a 4 KiB page of eight 512 B slots) |
| **`11:11`** | **`CHANNEL_USERD_INDEX_FIXED`** | **`0` = `FALSE`** (`1` = `TRUE`; both `_kchannelSendChannelAllocRpc` and `r570_chan_alloc` pass `FALSE` together with `PAGE_FIXED = TRUE`) |
| **`20:12`** | **`CHANNEL_USERD_INDEX_PAGE_VALUE`** | **`hw_chid / 8`** (9-bit USERD page index, supporting `hw_chid = 0..4095`) |
| **`21:21`** | **`CHANNEL_USERD_INDEX_PAGE_FIXED`** | **`1` = `TRUE` (`0x00200000`)** — directs GSP-RM to allocate the exact host-requested `hw_chid` (`page * 8 + index`) |
| `22:22` | `CHANNEL_DENY_AUTH_LEVEL_PRIV` | `0` = `FALSE` |
| `23:23` | `CHANNEL_SKIP_SCRUBBER` | `0` = `FALSE` |
| `24:24` | `CHANNEL_CLIENT_MAP_FIFO` | `0` = `FALSE` |
| `25:25` | `SET_EVICT_LAST_CE_PREFETCH_CHANNEL` | `0` = `FALSE` |
| `26:26` | `CHANNEL_VGPU_PLUGIN_CONTEXT` | `0` = `FALSE` |
| `27:27` | `CHANNEL_PBDMA_ACQUIRE_TIMEOUT` | `0` = `FALSE` |
| `29:28` | `GROUP_CHANNEL_THREAD` | `0` = `DEFAULT` |
| `30:30` | `MAP_CHANNEL` | `0` = `FALSE` |
| `31:31` | `SKIP_CTXBUFFER_ALLOC` | `0` = `FALSE` |

  * **Ready-to-wire `hw_chid` pinning formula:** `r570_fifo.rsvd_chids = 1` reserves hardware `ChID 0` on R570, so the first host-allocatable hardware channel ID is **`hw_chid = 1`** (`1..2047`). Compute:
    `flags = (1 << 21) | ((hw_chid / 8) << 12) | ((hw_chid % 8) << 8)` (plus `(1 << 5)` if `PRIVILEGED_CHANNEL = TRUE`).
    For **`hw_chid = 1`**: **`flags = 0x00200100`** (unprivileged) or **`0x00200120`** (privileged).

* **Exact `NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS_*` (`NV_CHANNEL_ALLOC_PARAMS +0xf4`, verified verbatim from `g_kernel_channel_nvoc.h` and `r570/nvrm/fifo.h`):**

| Bits | Field | Values / cold-boot setting |
|---:|---|---|
| **`1:0`** | **`PRIVILEGE`** | **`0` = `USER`, `1` = `ADMIN`, `2` = `KERNEL`** *(supersedes an earlier revision's 1-bit entry)* |
| **`3:2`** | **`ERROR_NOTIFIER_TYPE`** | `0` = `UNKNOWN`, **`1` = `NONE`**, `2` = `CTXDMA`, `3` = `MEMORY` |
| **`5:4`** | **`ECC_ERROR_NOTIFIER_TYPE`** | `0` = `UNKNOWN`, **`1` = `NONE`**, `2` = `CTXDMA`, `3` = `MEMORY` |
| `6:6` | `GSP_OWNED` | `0` = `NO`, `1` = `YES` |
| `7:7` | `UVM_OWNED` | `0` = `NO`, `1` = `YES` |

  * **Ready-to-wire `internalFlags` presets:** **`0x00000014`** (`USER | ERROR_NOTIFIER_NONE | ECC_ERROR_NOTIFIER_NONE`, paired with `PRIVILEGED_CHANNEL = 0`) or **`0x00000015`** (`ADMIN | ERROR_NOTIFIER_NONE | ECC_ERROR_NOTIFIER_NONE`, paired with `PRIVILEGED_CHANNEL = 1`).

* **Exact `0xca6f` backing descriptors, aperture invariants, and parent/TSG rules:**
  1. **Query `mthdbufMem.size` dynamically via `NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE` (`0x20802a08`, target = `hSubdev` `0x2080`, 4 bytes out: `u32 size` -> `0x4000` `[VERIFIED-HW]`):**
     Back `mthdbufMem` with `ceil_4k(size)` contiguous zeroed host DMA pages (`addressSpace = 1` SYSMEM, `cacheAttrib = 0` CACHED).
  2. **Supply all four physical `NV_MEMORY_DESC_PARAMS` and obey the GH100+/GB202 USERD aperture rule:**
     Over raw `GSP_RM_ALLOC`, always populate `instanceMem` (`0x1000`), `ramfcMem` (`base = instanceMem.base`, `size = 0x200`), `userdMem` (`size = 0x200` inside a host-zeroed 4 KiB page), and `mthdbufMem` (`0x4000`, SYSMEM CACHED). Per `570.144` `kernel_fifo_gh100.c`, **if `userdMem` is in `SYSMEM`, neither the GPFIFO ring nor the pushbuffer may be placed in `FBMEM`** (all-SYSMEM `instanceMem`/`userdMem`/`ramfcMem`/`gpFifo`/`pushBuffer` is valid; alternatively, Nouveau `r570_chan_alloc` places `instanceMem`, `userdMem`, and `ramfcMem` in `FB[1]` VRAM with `addressSpace = 2, cacheAttrib = 1`, while keeping `mthdbufMem` in `SYSMEM`).
     In OpenRM `570.144` (`kernel_channel.c` `_kchannelSendChannelAllocRpc`), CPU-RM passes zeroed `instanceMem`/`ramfcMem`/`userdMem` descriptors and GSP-RM populates `RAMIN` (including the PDB bound to `hVASpace` via `0x00801813`) and `RAMFC` on the GPU side. (Note: Nouveau's channel constructor also calls `gv100_vmm_join` on `instanceMem` prior to `r570_chan_alloc`, writing the root PDB at `+0x200/+0x204` and subcontext-0 PDB block at `+0x298..+0x2a8`; keep `instanceMem` zeroed first when relying on `0x00801813`.)
  3. **Parent, TSG, and VASpace mutual-exclusion rules (`kernel_channel.c`):**
     `kchannelConstruct_IMPL` enforces four invariants before calling `_kchannelDescribeMemDescsFromParams`:
     * `(hContextShare != 0) && (hVASpace != 0)` -> **`NV_ERR_INVALID_ARGUMENT` (`0x1f`)**.
     * When `hParent == hDevice` (non-TSG parent): `hContextShare != 0` -> **`0x1f`**.
     * When `hParent == hTsg` (`0xa06c` parent): `hVASpace != 0` -> **`0x1f`**, and if `hContextShare != 0`, `hContextShare`'s parent MUST equal `hTsg`.
     * `hPhysChannelGroup` is cleared to `0` on entry (GSP-RM identifies the TSG solely from `hParent = hTsg`).
     This yields two verbatim-verified channel creation and scheduling paths:
     * **Path A (Primary — Nouveau R570 direct under `hDevice`, `r570/fifo.c` + `r535/fifo.c`):**
       1. `GSP_RM_ALLOC` (`0xca6f`, `hParent = hDevice`, 368 B): `hContextShare = 0`, `hPhysChannelGroup = 0`, `hVASpace = hVASpace`, `engineType = ce_engine`, `flags = 0x00200100` (pins `hw_chid = 1`; or `0x00200120` with `PRIVILEGED_CHANNEL = 1`), `internalFlags = 0x00000014` (or `0x00000015`), and all four physical descriptors.
       2. `GSP_RM_CONTROL` **`NVA06F_CTRL_CMD_BIND` (`0xa06f0104`, target = `hChannel`, 4 bytes: `u32 engineType`)** `[VERIFIED-HW]`.
       3. `GSP_RM_CONTROL` **`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06f0103`, target = `hChannel`, **EXACTLY 2 bytes `[1, 0]`** — `bEnable = 1, bSkipSubmit = 0`; total RPC payload = 26 bytes)**.
       4. `GSP_RM_ALLOC` (`0xcab5`, `hParent = hChannel`, 8 B: `version = 1`, `engineType = ce_engine`) `[VERIFIED-HW]`. (Allocating `0xcab5` before or after `0xa06f0104`/`0xa06f0103` is valid; Nouveau allocates `0xcab5` after schedule in `r535/ce.c`.)
       5. On teardown, disable with `0xa06f0103` (**2 bytes `[0, 0]`**) before `FREE`.
     * **Path B (Alternative — OpenRM explicit TSG under `hTsg`):**
       1. `GSP_RM_ALLOC` (`0xa06c`, `hParent = hDevice`, 20 B: `hVASpace = hVASpace`, `engineType = ce_engine`) -> `hTsg` `[VERIFIED-HW]`.
       2. `GSP_RM_ALLOC` (`0x9067`, `hParent = hTsg`, 12 B: `hVASpace = hVASpace`, `flags = 0`) -> `hCtxShare` `[VERIFIED-HW]`.
       3. `GSP_RM_ALLOC` (`0xca6f`, **`hParent = hTsg`**, 368 B): **`hContextShare = hCtxShare`**, **`hVASpace = 0`**, **`hPhysChannelGroup = 0`**, `engineType = ce_engine`, `flags = 0x00200100` (pins `hw_chid = 1`), `internalFlags = 0x00000014`, and all four physical descriptors `[VERIFIED-HW]`.
       4. `GSP_RM_ALLOC` (`0xcab5`, `hParent = hChannel`, 8 B: `version = 1`, `engineType = ce_engine`) `[VERIFIED-HW]`.
       5. `GSP_RM_CONTROL` **`NVA06F_CTRL_CMD_BIND` (`0xa06f0104`, target = `hChannel`, 4 B `ce_engine`)** `[VERIFIED-HW]`, then **`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06c0101`, target = `hTsg`, **EXACTLY 2 bytes `[1, 0]`** — total RPC payload = 26 bytes)**.
       6. On teardown, disable with `0xa06c0101` (**2 bytes `[0, 0]`** on `hTsg`) before `FREE`.
* **USERD control page (`Nvca6fControl` in `clca6f.h` / `nvif/chanc36f.c`, `userdMem.size = 0x200` inside a host-zeroed 4 KiB page):**

| Byte offset | Width | Field | Access | Meaning |
|---:|---:|---|---|---|
| `0x000` | 4 | *(readback flush target)* | R/O | Read after writing `+0x08c` (`GPPut`) and `wmb`/`mfence` to flush posted writes (especially for BAR1 VRAM USERD) prior to ringing BAR0 `0x00bb0090` |
| `0x040` | 4 | `Put` (`u32`) | R/W | Legacy pushbuffer put pointer (`Ignored00` on `Nvca6fControl`) |
| `0x044` | 4 | `Get` (`u32`) | R/O | Legacy pushbuffer get pointer (`Ignored00` on `Nvca6fControl`) |
| `0x048` | 4 | `Ref` (`u32`) | R/O | Legacy reference counter (`Ignored00` on `Nvca6fControl`) |
| `0x058` | 4 | `TopLevelGet` (`u32`) | R/O | Legacy top-level pushbuffer get low 32 bits (`Ignored00` on `Nvca6fControl`) |
| `0x05c` | 4 | `TopLevelGetHi` (`u32`) | R/O | Legacy top-level pushbuffer get upper bits + valid bit 31 (`Ignored00` on `Nvca6fControl`) |
| `0x088` | 4 | `GPGet` (`u32`) | R/O | Legacy Volta `GPGet` (**declared inside `Ignored00[0x23]` (`0x0000..0x008b`) in `clca6f.h`** — track completion via host semaphore release, as in `nvif_chan906f_gpfifo_read_get`) |
| `0x08c` | 4 | **`GPPut`** (`u32`) | R/W | **GPFIFO producer entry index** (the sole architectural field in `Nvca6fControl`; write modulo `gpFifoEntries`, fence + read `+0x000`, then write `workSubmitToken` to BAR0 `0x00bb0090`) |

* **`NVB0B5_ALLOCATION_PARAMETERS` / `NVC0B5_ALLOCATION_PARAMETERS` (`0xcab5`, 8 bytes, parent = `0xca6f` channel) `[VERIFIED-HW]`:** `+0` `u32 version` = **`1`** (`NVB0B5_ALLOCATION_PARAMETERS_VERSION_1`), `+4` `u32 engineType` = selected CE `NV2080_ENGINE_TYPE_COPYn` (matching the channel `engineType`).

### Engine discovery (`0x20800170`, `0x20801112`), GRCE filter, and Copy Engine IDs (570.144)

[VERIFIED-HW] `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2` (`0x20800170`, 340 bytes)
succeeded on physical GB202 `570.144.00` silicon and returned `COPY0 = 0x09`.
[COMMUNITY-RE] Subdevice (`0x2080`) engine discovery controls in NVIDIA
570.144 ([ctrl2080gpu.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gpu.h),
[ctrl2080ce.h](https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/570.144/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080ce.h),
`ctrl2080fifo.h`, `r535/fifo.c`, `r535/nvrm/fifo.h`, `gb202/dev_ce.h`,
`gpu_engine_type.h`; matches [gb202-nvenc.md](gb202-nvenc.md#resource-manager-discovery)):

| Control ID | Bytes | Payload layout (`GSP_RM_CONTROL`, RPC 76) |
|---|---:|---|
| `0x20800170` (`NV2080_CTRL_CMD_GPU_GET_ENGINES_V2`) | **340** | `+0` `u32 engineCount`; `+4` `[u32; 84] engineList` (`NV2080_ENGINE_TYPE_LAST = 84` / `0x54`; only indices `0..engineCount` are valid) |
| `0x20800179` | 1,008 | Three inline `[u32; 84]` arrays: engine types in, runlist PRI bases (`+336`) and runlist IDs (`+672`) out |
| `0x2080017a` | 672 | Two inline `[u32; 84]` arrays: engine types in, hardware engine IDs out |
| **`0x20801112` (`NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE`)** | **3,212** | `+0x00` `u32 baseIndex` (`0` in; iterate by `+numEntries` while `bMore != 0`), `+0x04` `u32 numEntries` (out, `<= 32`), `+0x08` `u8 bMore` (out), `+0x09..+0x0b` 3-byte pad, `+0x0c` `entries[32]` (`NV2080_CTRL_FIFO_DEVICE_ENTRY`, **100 bytes / `0x64` each**: `+0x00` `[u32; 16] engineData`, `+0x40` `[u32; 2] pbdmaIds`, `+0x48` `[u32; 2] pbdmaFaultIds`, `+0x50` `u32 numPbdmas`, `+0x54` `[u8; 16] engineName`) |
| `0x20802a03` (`NV2080_CTRL_CMD_CE_GET_CAPS_V2`) | variable | Copy Engine capability query (never pass raw host pointers such as `0x20800124` verbatim over GSP RPC) |
| `0x20802a08` (`NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE`) | **4** | `+0` `u32 size` out: required `mthdbufMem.size` in bytes for `NV_CHANNEL_ALLOC_PARAMS` (`[VERIFIED-HW]` returns **`0x4000` = 16 KiB** on GB202 `570.144.00`) |
| **`0x208001b0` (`NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO`)** | **1,284** | R570 Falcon context-size table (`+0x00` `u32 numConstructedFalcons <= 64`, `+0x04` `constructedFalconsTable[64]`, 20 B each; replaces R535 `0x20800a42`; `[VERIFIED-HW]` returned 18 entries on GB202 `570.144.00`) |
| **`0x2080012b` (`NV2080_CTRL_CMD_GPU_PROMOTE_CTX`)** | **560** | Bind a mapped engine/Falcon context buffer GPU VA into a channel's instance block (`NV_RAMIN_ENGINE_WFI_PTR`) prior to submitting Falcon engine methods (`[VERIFIED-HW]` on GB202 `NVENC0`) |
| **`0x2080012c` (`NV2080_CTRL_CMD_GPU_EVICT_CTX`)** | **20** | Explicit engine/Falcon context eviction (`+0x00 u32 engineType`, `+0x04 u32 hClient`, `+0x08 u32 ChID`, `+0x0c u32 hChanClient`, `+0x10 u32 hObject`); returns `0x00000040` (`NV_ERR_INVALID_STATE`) on direct bare-metal channels `[VERIFIED-HW]` — omit or ignore non-OK and let `FREE(hChannel)` clean up bindings |

* **`NV2080_CTRL_FIFO_DEVICE_ENTRY.engineData[16]` key indices (`r535/nvrm/fifo.h` / `570.144` `engine_info.h`, verified on GB202 `570.144.00` `[VERIFIED-HW]`):**
  * **`[0]` `ENGINE_INFO_TYPE_ENG_DESC`:** engine descriptor matched verbatim against `0x208001b0` (`constructedFalconsTable[i].engDesc`, e.g., `0xe97b6c00`/`0xe97b6c01`/`0xe97b6c03` for `NVENC0`/`NVENC1`/`NVENC3` `[VERIFIED-HW]`) to obtain Falcon `ctxBufferSize`
  * `[1]` `ENGINE_INFO_TYPE_FIFO_TAG`: FIFO engine tag
  * **`[2]` `ENGINE_INFO_TYPE_RM_ENGINE_TYPE`:** uses **`RM_ENGINE_TYPE_*`** (which **diverges** from `NV2080_ENGINE_TYPE_*` for `COPY10..19`, `NVDEC`, **`NVENC`**, `SW`, `SEC2`, `NVJPEG`, and `OFA` — see the R570 translation table below!)
  * `[3]` `ENGINE_INFO_TYPE_RUNLIST`: hardware **`runlist_id`** used in GB202 `workSubmitToken` bits `29:16`
  * `[4]` `ENGINE_INFO_TYPE_MMU_FAULT_ID`: hardware MMU fault ID (`0x2c`/`0x2d`/`0x2f` for `NVENC0`/`NVENC1`/`NVENC3` on GB202 `[VERIFIED-HW]`; **not** `ENG_DESC`)
  * `[11]` `ENGINE_INFO_TYPE_RUNLIST_PRI_BASE`: runlist PRI base address
  * `[14]` `ENGINE_INFO_TYPE_CHRAM_PRI_BASE`: channel RAM PRI base address
* **GB202 GRCE vs async LCE rule (`gb202/dev_ce.h` + `r535/fifo.c`):**
  BAR0 **`0x001040d8` (`NV_CE_GRCE_MASK`)** bits `9:0` (reset init `0x00f`) indicate which logical copy engines (`BIT(inst)` for `COPY0..COPY9`) are graphics-paired GRCEs. Per Nouveau `r535_fifo_runl_ctor`, **a lone GRCE (one whose bit is set in `NV_CE_GRCE_MASK` and whose runlist does NOT contain `GR0`) does not function as an async copy engine and must be skipped.** Query `0x20801112` to inspect all `COPYn` entries and their `runlist_id` (`engineData[3]`): prefer a dedicated async LCE (`(grce_mask & (1 << inst)) == 0`, e.g., `COPY4 = 0x0d` `[VERIFIED-HW]` on GB202 with `grce_mask = 0x00f` and `runlist_id = 0x0d`).

[COMMUNITY-RE] **Critical R570.144 `RM_ENGINE_TYPE_*` vs `NV2080_ENGINE_TYPE_*` numbering split** (verified verbatim from `r570/nvrm/engine.h` and `r570/fifo.c` `r570_fifo_xlat_rm_engine_type`): `0x20801112` `engineData[2]` returns `RM_ENGINE_TYPE_*` (where `COPY10..COPY19` occupy `0x13..=0x1c`, shifting all following engine families), whereas `0x20800170`, `0x20800179`, `NV_CHANNEL_ALLOC_PARAMS.engineType`, `0xa06f0104`, and `0x2080012b` (`PROMOTE_CTX`) all take **`NV2080_ENGINE_TYPE_*`**:

| Engine family | `RM_ENGINE_TYPE` (`0x20801112` `engineData[2]`) | `NV2080_ENGINE_TYPE` (`0x20800170` / `0xca6f` / `0x2080012b`) | Notes |
|---|---:|---:|---|
| `NULL` | `0x00` | `0x00` | Unused slot |
| `GR0..=GR7` | `0x01..=0x08` | `0x01..=0x08` | Identical in both enums |
| **`COPY0..=COPY9`** | **`0x09..=0x12`** | **`0x09..=0x12`** | Identical in both enums (`COPY4 = 0x0d` `[VERIFIED-HW]` async LCE on GB202) |
| `COPY10..=COPY19` | `0x13..=0x1c` | `0x34..=0x3d` | Inserted at `0x13..=0x1c` in `RM_ENGINE_TYPE` (note `RM 0x1b/0x1c` are `COPY18/19`, **not** `NVENC0/1`!) |
| `NVDEC0..=NVDEC7` | `0x1d..=0x24` | `0x13..=0x1a` | Video decode Falcon engines |
| **`NVENC0..=NVENC3`** | **`0x25, 0x26, 0x27, 0x28`** | **`0x1b, 0x1c, 0x1d, 0x3f`** | **Video encode Falcon engines (`NVENC0/1/3` -> `RM 0x25/0x26/0x28`, `NV2080 0x1b/0x1c/0x3f`, `runlist_id = 5/6/8` `[VERIFIED-HW]` on GB202)** |
| `SW` | `0x2d` | `0x22` | Software class engine (skipped by Nouveau) |
| `SEC2` | `0x31` | `0x26` | SEC2 engine |
| `NVJPEG0..=NVJPEG7` | `0x36..=0x3d` | `0x2b..=0x32` | JPEG Falcon engines |
| `OFA0..=OFA1` | `0x3e, 0x3f` | `0x33, 0x3e` | Optical Flow Accelerator Falcon engines (`RM 0x3f` is `OFA1`, **not** `NVENC3`!) |
| `LAST` | — | `0x54` (84) | Array bound for `0x20800170` |

### Falcon engine context discovery and promotion (`0x208001b0`, `0x2080012b`, `0x2080012c`)

[COMMUNITY-RE] Verified verbatim from NVIDIA 570.144 `g_sdk-structures.h`,
`g_subdevice_nvoc.c`, and Linux Nouveau `r570/fifo.c` (`r570_fifo_ectx_size`)
+ `r535/fifo.c` (`r535_flcn_ctor`, `r535_flcn_bind`). Unlike stateless Copy
Engine (`0xcab5`), **every Falcon engine (`NVENC`, `NVDEC`, `NVJPEG`, `OFA`)**
requires a mapped engine context buffer bound to the channel via
`NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`) before submitting engine
methods (including `SET_OBJECT`): without promotion, `NV_RAMIN_ENGINE_WFI_PTR`
in the channel instance block remains zero and the very first `SET_OBJECT`
triggers Xid 32 (`PBDMA_HANG_DURING_HTE`) `[VERIFIED-HW]`.

1. **Query Falcon context buffer sizes — `NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO` (`0x208001b0`, target = `hSubdev`, `1,284` bytes / `0x504`):**
   *(R570 moved this from R535's `0x20800a42` to `0x208001b0`.)*

| Offset | Width | Field | Meaning |
|---:|---:|---|---|
| `0x00` (0) | 4 | `numConstructedFalcons` (`u32`) | Number of valid entries (`<= 64`) |
| `0x04` (4) | 1,280 | `constructedFalconsTable[64]` | 64 entries of **20 bytes (`0x14`)** each: `+0x00 u32 engDesc` (match against `0x20801112` **`engineData[0]`**), `+0x04 u32 ctxAttr`, `+0x08 u32 ctxBufferSize` (context buffer byte size), `+0x0c u32 addrSpaceList`, `+0x10 u32 registerBase` |

[VERIFIED-HW] On physical GB202 `570.144.00` silicon, `0x208001b0` returned
18 constructed Falcons; matching `0x20801112` `engineData[0]` yielded
`NVENC0`/`NVENC1`/`NVENC3` `engDesc = 0xe97b6c00`/`0xe97b6c01`/`0xe97b6c03`,
each with `ctxAttr = 2`, `ctxBufferSize = 0x1000` (4 KiB), `addrSpaceList = 3`,
and `registerBase = 0x001c8000`/`0x001cc000`/`0x001d4000`. Promoting a zeroed
4 KiB `FB[1]` VRAM context buffer via `0x2080012b` (`entryCount = 0`) on a
direct `0xca6f` channel (with SYSMEM `instanceMem`/`userdMem`/`ramfcMem`)
returned `NV_OK`, eliminated Xid 32, and ran `0xcfb7` H.264 encodes cleanly.
On teardown, `0x2080012c` (`EVICT_CTX`) returned `0x00000040`
(`NV_ERR_INVALID_STATE`) and may be omitted in favor of `FREE(0xcfb7)` ->
`FREE(0xca6f)`.

2. **Allocate and map the context buffer:** Allocate a zeroed
   `ctxBufferSize`-byte buffer in **`FB[1]` VRAM** (4 KiB-aligned, strictly
   above GOP scanout, matching Nouveau `nvkm_gpuobj_new`), map it into the
   channel's `NV_MMU_VER3` GPU VASpace at a 4 KiB-aligned GPU VA `ctx_gpu_va`
   (`vram_phys | 0x81`), and flush the MMU TLB via BAR0 `0x00b830a0..0x00b830b0`.
3. **Promote the context — `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`, target = `hSubdev`, `560` bytes / `0x230`):**

| Offset | Width | Field | Value for Falcon engines (`NVENC` / `NVDEC` / `NVJPEG` / `OFA`) |
|---:|---:|---|---|
| `0x00` (0) | 4 | `engineType` (`u32`) | **`NV2080_ENGINE_TYPE_*`** (e.g., `0x1b` for `NVENC0`, `0x1c` for `NVENC1`, `0x3f` for `NVENC3`) |
| `0x04` (4) | 4 | `hClient` (`u32`) | Client handle (`0x0000` root handle) |
| `0x08` (8) | 4 | `ChID` (`u32`) | Hardware channel ID (`hw_chid`, e.g., `1`) |
| `0x0c` (12) | 4 | `hChanClient` (`u32`) | Client handle (same as `hClient`) |
| `0x10` (16) | 4 | `hObject` (`u32`) | `0xca6f` channel handle |
| `0x14` (20) | 4 | `hVirtMemory` (`u32`) | `0` (externally managed `NV_MMU_VER3` VASpace) |
| `0x18` (24) | 8 | `virtAddress` (`u64`) | Mapped 4 KiB-aligned GPU VA `ctx_gpu_va` of the zeroed context buffer |
| `0x20` (32) | 8 | `size` (`u64`) | `ctxBufferSize` in bytes |
| `0x28` (40) | 4 | `entryCount` (`u32`) | **`0`** (Falcon engines use top-level `virtAddress`/`size`; `promoteEntry[]` is only for multi-buffer GR contexts) |
| `0x2c` (44) | 4 | *(alignment padding)* | `0` |
| `0x30` (48) | 512 | `promoteEntry[16]` | 16 × 32 B (`+0x00 u64 gpuPhysAddr`, `+0x08 u64 gpuVirtAddr`, `+0x10 u64 size`, `+0x18 u32 physAttr`, `+0x1c u16 bufferId`, `+0x1e u8 bInitialize`, `+0x1f u8 bNonmapped`), all zero for Falcon engines |

4. **Channel setup order and lifetime (`r535/fifo.c` + `uchan.c` + `r535/nvenc.c`):**
   `0xca6f` (`GSP_RM_ALLOC`, direct under `hDevice`) -> `0xa06f0104` (`BIND`,
   4 B `NV2080_ENGINE_TYPE`) -> `0xa06f0103` (`GPFIFO_SCHEDULE`, 2 B `[1, 0]`)
   -> **`0x2080012b` (`PROMOTE_CTX`, 560 B, `entryCount = 0`)** -> `GSP_RM_ALLOC`
   Falcon engine class (e.g., `0xcfb7` with 12-byte
   `NV_MSENC_ALLOCATION_PARAMETERS`). Keep `ctx_gpu_va` mapped until **after**
   `FREE(hChannel)` completes (optionally calling `0x2080012c` `EVICT_CTX`
   20 B beforehand). Note: Nouveau places `instanceMem` (`0x1000`), `userdMem`
   (`0x200`), and `ramfcMem` (`0x200`) in `FB[1]` VRAM (`addressSpace = 2`,
   `cacheAttrib = 1`) and `mthdbufMem` (`0x4000`) in SYSMEM (`addressSpace = 1`,
   `cacheAttrib = 0`); if `0x2080012b` or engine execution faults with SYSMEM
   `instanceMem`, switch those three descriptors to `FB[1]` VRAM.

### Channel bind, 2-byte scheduling, and GB202 `workSubmitToken` / doorbell contract

[COMMUNITY-RE] Verified verbatim from NVIDIA `570.144` (`ctrla06fgpfifo.h`,
`ctrla06c.h`, `kernel_channel.c`, `kernel_fifo_gb202.c`, `kernel_fifo_gb100.c`,
`gb202/dev_runlist.h`) and mainline Linux Nouveau (`r570/fifo.c`, `r535/fifo.c`,
`engine/fifo/gb202.c`, `subdev/vfn/ga100.c`, `nvif/userc361.c`):

1. **`NVA06F_CTRL_CMD_BIND` (`0xa06f0104`, target = `hChannel` `0xca6f`, 4 bytes) `[VERIFIED-HW]`:**
   * `+0` `u32 engineType` (selected CE engine type). Succeeded `NV_OK` on both direct and grouped `0xca6f` channels on GB202 `570.144.00`. Issue **before** scheduling (`0xa06f0103` or `0xa06c0101`), matching `r535_chan_ramfc_write`.
2. **Exact 2-byte scheduling control — `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06f0103`) & `NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06c0101`):**
   * In `570.144` `ctrla06fgpfifo.h` and `ctrla06c.h` (`typedef NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS NVA06C_CTRL_GPFIFO_SCHEDULE_PARAMS`), **both** controls take **EXACTLY 2 bytes (`paramsSize = 2`, total `GSP_RM_CONTROL` payload = 26 bytes)**:

| Offset | Width | Field | Enable | Disable |
|---:|---:|---|---:|---:|
| `0x00` (0) | 1 | `bEnable` (`NvBool` / `u8`) | `1` | `0` |
| `0x01` (1) | 1 | `bSkipSubmit` (`NvBool` / `u8`) | `0` | `0` |

   * Earlier trials sent `1 B`, `3 B`, and `4 B` (never `2 B`), which caused GSP-RM parameter-size validation to reject every call with `inner_status = 0x0000001f` (`NV_ERR_INVALID_ARGUMENT`).
   * **Distinction from `0xa06f0108` and `0xc36f0108`:**
     * `0xa06f0108` is `NVA06F_CTRL_CMD_SET_ERROR_NOTIFIER` (`1` byte: `NvBool bNotify`), **not** a doorbell-token control.
     * `0xc36f0108` is `NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN` (`4` bytes), which is handled locally inside CPU-RM on bare-metal `IS_GSP_CLIENT` and returns `inner_status = 0x00000040` (`NV_ERR_INVALID_STATE`) when forwarded raw to GSP-RM `[VERIFIED-HW]`. Do **not** call `0xc36f0108` over raw GSP RPC.
3. **Exact GB202 `workSubmitToken` formula and BAR0 `0x00bb0090` doorbell write:**
   * In `570.144` `kernel_fifo_gb202.c` (`kfifoGenerateWorkSubmitTokenHal_GB202`), **GB202 adds `NV_VIRTUAL_FUNCTION_DOORBELL_RUNLIST_DOORBELL_ENABLE`** on top of `_RUNLIST_ID` and `_VECTOR` (unlike `GB100` in `kernel_fifo_gb100.c`, which omits that bit).
   * Mainline Nouveau `engine/fifo/gb202.c` (`gb202_chan_doorbell_handle`) encodes the exact 32-bit GB202 doorbell word:

     **`workSubmitToken = 0x40000000 | ((runlist_id & 0x3fff) << 16) | (hw_chid & 0xffff)`**

| Bits | Field | Encoding on GB202 |
|---:|---|---|
| `15:0` | `VECTOR` (`hw_chid`) | Hardware channel ID pinned in `NV_CHANNEL_ALLOC_PARAMS.flags` (e.g., **`1`** on R570, since `rsvd_chids = 1`) |
| `29:16` | `RUNLIST_ID` | Hardware runlist ID from `0x20801112` `engineData[3]` or `0x20800179` (`+672`) |
| **`30:30`** | **`RUNLIST_DOORBELL_ENABLE`** | **MUST be `1` (`0x40000000`) on GB202** — without bit 30, GB202 ignores the doorbell write |
| `31:31` | *(reserved)* | `0` |

   * Example: for `runlist_id = 0` and pinned `hw_chid = 1`, `workSubmitToken = 0x40000001`.
   * **BAR0 register:** `BLACKWELL_USERMODE_A` (`0xc761`) occupies `vfn->addr.priv + 0x030000` = `0x00b80000 + 0x030000` = **`0x00bb0000`** (`64 KiB`, `[VERIFIED-HW]` via advancing `TIME_0`/`TIME_1` at `0x00bb0080`/`0x00bb0084`), and `NOTIFY_CHANNEL_PENDING` resides at `+0x090` = **`0x00bb0090`**.
4. **Why CPU BAR0 `0x00d00004`/`0x00d00008`/`0x00d00108` are unreadable and never written by CPU submission:**
   * `[VERIFIED-HW]` On GB202 `570.144.00`, CPU BAR0 reads at `runlist_pri_base` (`0x00d00000`) returned `+0x004 = 0`, `+0x008 = 0`, `+0x088 = 0x00000300`, and `+0x108 = 0xbadf5040` (PRIV violation).
   * In `570.144` `published/blackwell/gb202/dev_runlist.h`, only `NV_CHRAM_CHANNEL(i)` (`0x000 + i * 4`) and `NV_RUNLIST_PREEMPT` (`0x014`) are published; legacy Ampere `NV_RUNLIST_CHANNEL_CONFIG`/`NV_RUNLIST_DOORBELL_CONFIG` are priv-restricted to GSP.
   * **CPU ring submission NEVER reads or writes `runlist_pri_base`:** it writes only **`USERD.GPPut` (`+0x08c`)** + fence + readback flush of `USERD +0x000`, followed by the single aligned 32-bit UC store of **`workSubmitToken` to BAR0 `0x00bb0090`** (`nvif_chanc36f_gpfifo_kick` + `nvif_userc361_doorbell`).

### GPFIFO entries, pushbuffer headers, and Blackwell CE (`0xcab5`) pushbuffer methods

[COMMUNITY-RE] Work submission structures verified verbatim against `clca6f.h`,
`clc36f.h`, `cl906f.h`, `cla0b5.h`, `clc5b5.h`, `clcab5.h`, `nvif/push906f.h`,
`nvif/chan506f.c`, and `nvif/chanc36f.c`:

1. **GPFIFO Entry (8 bytes = two `u32` words, `nvif_chan506f_gpfifo_push`):**
   * `GP_ENTRY0` (`+0`): bits `31:2` = pushbuffer GPU virtual byte address bits `31:2` (`va_lo & 0xffff_fffc`); bits `1:0` = `0` (`FETCH = 0` implicit).
   * `GP_ENTRY1` (`+4`):
     * Bits `7:0` = GPU virtual address bits `39:32` (`(va >> 32) & 0xff`; upper VA bits `48:40` = `0` for VAs `< 1 TiB`)
     * Bit `9` = `PRIV` / non-main sub-pushbuffer (`0` for main ring pushbuffer; `1` for indirect/non-main IB)
     * Bits `30:10` = pushbuffer length in 32-bit dwords (`(size_bytes >> 2) << 10`, up to `0x1fffff` dwords)
     * Bit `31` = `SYNC` / `NO_PREFETCH` (`0` = allow prefetch / proceed, `1` = wait / no prefetch)
2. **Pushbuffer Method Header (`u32`, `NV906F_DMA_*` in `cl906f.h` + `nvif/push906f.h`):**
   * Bits `11:0`: `METHOD_ADDRESS` = `method_byte_offset >> 2`
   * Bits `15:13`: `METHOD_SUBCHANNEL` (`0` for GPFIFO host methods `0xca6f`/`0xc36f`; **`4`** standard for Copy Engine `0xcab5` after `SET_OBJECT` `0x0000` = `0xcab5`)
   * Bits `28:16`: `METHOD_COUNT` (number of payload dwords following the header) or 13-bit inline data for `IMMD_DATA_METHOD`
   * Bits `31:29`: `SEC_OP`:
     * `0x1` (`0x20000000`) = **`INC_METHOD`** (incrementing method address by +4 per dword)
     * `0x3` (`0x60000000`) = **`NON_INC_METHOD`** (repeating same method address for all dwords)
     * `0x4` (`0x80000000`) = **`IMMD_DATA_METHOD`** (0 payload dwords; 13-bit immediate in bits `28:16`)
     * `0x5` (`0xa0000000`) = **`ONE_INC`** (increment once after first dword, then stay on second method address)
3. **Blackwell Copy Engine (`0xcab5` `BLACKWELL_DMA_COPY_B`, subchannel `4`) linear copy and CE-native semaphore methods:**

| Method byte offset | Method name | Meaning |
|---:|---|---|
| `0x0000` | `SET_OBJECT` | Bind class `0x0000cab5` to subchannel 4 (`header = 0x20018000`, `data = 0x0000cab5`) |
| `0x0240` | `SET_SEMAPHORE_A` | CE semaphore GPU VA upper bits |
| `0x0244` | `SET_SEMAPHORE_B` | CE semaphore GPU VA lower 32 bits |
| `0x0248` | `SET_SEMAPHORE_PAYLOAD` | 32-bit CE semaphore payload |
| `0x0300` | `LAUNCH_DMA` | Trigger transfer (bitfields below) |
| `0x0400` | `OFFSET_IN_UPPER` | Source GPU VA upper bits |
| `0x0404` | `OFFSET_IN_LOWER` | Source GPU VA lower 32 bits |
| `0x0408` | `OFFSET_OUT_UPPER` | Destination GPU VA upper bits |
| `0x040c` | `OFFSET_OUT_LOWER` | Destination GPU VA lower 32 bits |
| `0x0410` | `PITCH_IN` | Source row stride in bytes (`65536` for 1D 64 KiB copy) |
| `0x0414` | `PITCH_OUT` | Destination row stride in bytes (`65536`) |
| `0x0418` | `LINE_LENGTH_IN` | Copy width in bytes (`65536` for 1D 64 KiB copy; plane copy width in bytes for 2D when `REMAP_ENABLE = 0`) |
| `0x041c` | `LINE_COUNT` | Number of lines (`1` for 1D; plane height in rows for 2D) |
| `0x0700` | `SET_REMAP_CONST_A` | Constant fill word A when `REMAP_ENABLE = 1` |
| `0x0704` | `SET_REMAP_CONST_B` | Constant fill word B when `REMAP_ENABLE = 1` |
| `0x0708` | `SET_REMAP_COMPONENTS` | Component swizzle/fill descriptor (`DST_X/Y/Z/W` `2:0`/`6:4`/`10:8`/`14:12`, `COMPONENT_SIZE` `17:16`, `NUM_SRC_COMPONENTS` `21:20`, `NUM_DST_COMPONENTS` `25:24`) |
| `0x070c` | `SET_DST_BLOCK_SIZE` | Block-linear destination tile geometry (bitfields below; **includes Blackwell `KIND_BPP` at bits `17:16`**) |
| `0x0710` | `SET_DST_WIDTH` | Destination block-linear surface width in bytes (`align_up(width, 64)` when `REMAP_ENABLE = 0`) |
| `0x0714` | `SET_DST_HEIGHT` | Destination block-linear surface height in rows (`align_up(height, 8 << height_log2)`) |
| `0x0718` | `SET_DST_DEPTH` | Destination depth in slices (`1` for 2D surfaces) |
| `0x071c` | `SET_DST_LAYER` | Destination 3D slice index (`0` for 2D surfaces) |
| `0x0720` | `SET_DST_ORIGIN` | Legacy packed origin (`X` `15:0`, `Y` `31:16`); superseded on Pascal+/Blackwell by `0x074c`/`0x0750` |
| `0x0728` | `SET_SRC_BLOCK_SIZE` | Block-linear source tile geometry (identical bitfields to `0x070c`) |
| `0x072c` | `SET_SRC_WIDTH` | Source block-linear surface width in bytes (`align_up(width, 64)` when `REMAP_ENABLE = 0`) |
| `0x0730` | `SET_SRC_HEIGHT` | Source block-linear surface height in rows |
| `0x0734` | `SET_SRC_DEPTH` | Source depth in slices (`1` for 2D surfaces) |
| `0x0738` | `SET_SRC_LAYER` | Source 3D slice index (`0` for 2D surfaces) |
| `0x073c` | `SET_SRC_ORIGIN` | Legacy packed source origin (`X` `15:0`, `Y` `31:16`); superseded by `0x0744`/`0x0748` |
| `0x0744` | `SRC_ORIGIN_X` | 32-bit source X byte offset (`0` for full-plane copy) |
| `0x0748` | `SRC_ORIGIN_Y` | 32-bit source Y row offset (`0` for full-plane copy) |
| `0x074c` | `DST_ORIGIN_X` | 32-bit destination X byte offset (`0` for full-plane copy) |
| `0x0750` | `DST_ORIGIN_Y` | 32-bit destination Y row offset (`0` for full-plane copy) |

* **`SET_DST_BLOCK_SIZE` (`0x070c`) / `SET_SRC_BLOCK_SIZE` (`0x0728`) bitfields** `[COMMUNITY-RE]` (verified verbatim from `clcab5.h` and Mesa `nvk_cmd_copy.c`):
  * Bits `3:0` = `WIDTH`: **`0`** (`ONE_GOB`, always 64 bytes wide)
  * Bits `7:4` = `HEIGHT`: **`y_log2`** (`0` = `ONE_GOB` / 8 rows, **`1` = `TWO_GOBS` / 16 rows**, `2` = `FOUR_GOBS` / 32 rows, `3` = `EIGHT_GOBS`, `4` = `SIXTEEN_GOBS`, `5` = `THIRTYTWO_GOBS`)
  * Bits `11:8` = `DEPTH`: **`0`** (`ONE_GOB` for 2D surfaces)
  * Bits `15:12` = `GOB_HEIGHT`: **`1`** (`GOB_HEIGHT_FERMI_8`, 8 rows per GOB — must be `1`, not `0`)
  * **Bits `17:16` = `KIND_BPP` (Blackwell `0xcab5` addition selecting GB202 per-bpp GOB sector layout on `NV_MMU_PTE_KIND_GENERIC_MEMORY = 0x6` surfaces):**
    * **`0`** = `BL_32` (`TuringColor2D` `16B×2` sector grid, 32+ bpp) -> `y_log2 = 1` word **`0x0000_1010`**
    * **`1`** = `BL_8` (`Blackwell8Bit` `8B×4` sector grid, 8 bpp e.g. `R8` luma) -> `y_log2 = 1` word **`0x0001_1010`**
    * **`2`** = `BL_16` (`Blackwell16Bit` `16B×2` sector grid, 16 bpp e.g. `R8G8` UV chroma) -> `y_log2 = 1` word **`0x0002_1010`**
    * **`3`** = `BL_24` (`BlackwellZ24`, 24-bit depth) -> `y_log2 = 1` word **`0x0003_1010`**
* **`LAUNCH_DMA` (`0x0300`) bitfields** `[COMMUNITY-RE]`:
  * Bits `1:0` = `DATA_TRANSFER_TYPE` (`0` = `NONE`, `1` = `PIPELINED`, `2` = `NON_PIPELINED`)
  * Bit `2` = `FLUSH_ENABLE` (`1` = flush to memory before completion)
  * Bits `4:3` = `SEMAPHORE_TYPE` (`0` = `NONE`, `1` = `RELEASE_ONE_WORD_SEMAPHORE`, `2` = `RELEASE_FOUR_WORD_SEMAPHORE`)
  * Bits `6:5` = `INTERRUPT_TYPE` (`0` = `NONE`)
  * Bit `7` = `SRC_MEMORY_LAYOUT` (`0` = `BLOCKLINEAR`, `1` = `PITCH`)
  * Bit `8` = `DST_MEMORY_LAYOUT` (`0` = `BLOCKLINEAR`, `1` = `PITCH`)
  * Bit `9` = `MULTI_LINE_ENABLE` (`0` for single-line 1D copy, **`1` for 2D pitch/blocklinear copy**)
  * Bit `10` = `REMAP_ENABLE` (`0` for direct byte copy; `1` for constant fill / component remap)
  * Bit `12` = `SRC_TYPE` (`0` = `VIRTUAL`, `1` = `PHYSICAL`)
  * Bit `13` = `DST_TYPE` (`0` = `VIRTUAL`, `1` = `PHYSICAL`)
  * Copy-only flushed 1D virtual-to-virtual pitch transfer: `(2 << 0) | (1 << 2) | (1 << 7) | (1 << 8)` = **`0x00000186`** (with 1-word CE semaphore: **`0x0000018e`**).
  * **2D Pitch -> Blocklinear** flushed virtual transfer (`SRC=PITCH`, `DST=BLOCKLINEAR`, `MULTI_LINE=1`): `(2 << 0) | (1 << 2) | (1 << 7) | (0 << 8) | (1 << 9)` = **`0x00000286`** (with 1-word CE semaphore: **`0x0000028e`**). Destination VRAM pages must be mapped with **`NV_MMU_VER3` `PTE KIND = 0x6` (`vram_phys | 0x681`)**.
  * **2D Blocklinear -> Pitch** flushed virtual readback (`SRC=BLOCKLINEAR`, `DST=PITCH`, `MULTI_LINE=1`): `(2 << 0) | (1 << 2) | (0 << 7) | (1 << 8) | (1 << 9)` = **`0x00000306`** (with 1-word CE semaphore: **`0x0000030e`**).
  * Standalone CE-native 32-bit flushed semaphore release (zero-data copy test): `(0 << 0) | (1 << 2) | (1 << 3)` = **`0x0000000c`** (after `0x0240..0x0248`).
4. **Channel Semaphore Release (`0xc36f`/`0xc96f`/`0xca6f`, subchannel `0`, verified verbatim in `clc36f.h` and `nvif/chanc36f.c`):**

| Method byte offset | Method name | Exact bitfields / encoding |
|---:|---|---|
| `0x005c` | `SEM_ADDR_LO` | Semaphore GPU VA bits `31:2` (4-byte aligned) |
| `0x0060` | `SEM_ADDR_HI` | Semaphore GPU VA upper bits `39:32` (`7:0`) |
| `0x0064` | `SEM_PAYLOAD_LO` | Fence payload low 32 bits |
| `0x0068` | `SEM_PAYLOAD_HI` | Fence payload high 32 bits (64-bit release) |
| `0x006c` | `SEM_EXECUTE` | Bits `2:0` `OPERATION` (`0` = `ACQUIRE`, **`1` = `RELEASE`**); bit `12` `ACQUIRE_SWITCH_TSG` (`0` = `DIS`, `1` = `EN`); bit `20` `RELEASE_WFI` (**`0` = `DIS`**, **`1` = `EN`**); bit `24` `PAYLOAD_SIZE` (`0` = `32BIT`, **`1` = `64BIT`**); bit `25` `RELEASE_TIMESTAMP` (**`0` = `DIS`**, `1` = `EN`) |

* Confirmed channel semaphore release words:
  * **64-bit WFI release (no timestamp):** `(1 << 0) | (1 << 20) | (1 << 24)` = **`0x01100001`** (`0x01000001` without WFI).
  * **32-bit non-WFI release (minimal `nvif_chanc36f_sem_release`):** **`0x00000001`** (writes `SEM_PAYLOAD_LO` at `SEM_ADDR_LO/HI`).

[PROVISIONAL] Complete minimal offscreen `0xcab5` Copy + semaphore-release
verification sequence for GB202 `570.144.00`:

1. Under a kernel-privileged `NV01_ROOT` (`0x0000`) client (`0x0080` device,
   `0x2080` subdevice `[VERIFIED-HW]`), allocate `FERMI_VASPACE_A` (`0x90f1`,
   `flags = 0x00000008` `IS_EXTERNALLY_OWNED`, `vaBase = 0x0020_0000`,
   `vaSize = 1 << 40` `[VERIFIED-HW]`).
2. Build a 6-level `NV_MMU_VER3` page table (6 × 4 KiB = 24 KiB in coherent
   host RAM) mapping non-overlapping guarded host sysmem buffers (GPFIFO ring,
   Pushbuffer, Host Src, Host Dst, Host Semaphore; host PDE `child_phys | 0x0c`
   and host PTE `host_phys | 0x8d` uncached-ACD to guarantee L2 coherence with
   CPU reads/writes) and two disjoint 64 KiB `FB[1]` VRAM slices strictly above
   the GOP scanout (`0x0..0x01680000`, e.g., `0x02000000` and `0x02100000`, PTE
   `vram_phys | 0x81`) at disjoint GPU VAs in `0x0020_0000..0x003f_ffff`.
   Bind the root Page Directory via `0x00801813` (`SET_PAGE_DIRECTORY`, **32 B**,
   `numEntries = 2`, **`flags = 0x00000001`** `SYSMEM_COH` `[VERIFIED-HW]`) and
   flush MMU TLB via BAR0 `0x00b830a0..0x00b830b0` (`0x80000001`, wait bit 31
   clear `[VERIFIED-HW]`).
3. Query **`0x20801112`** (`NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE`,
   3,212 B) and passively read `NV_CE_GRCE_MASK` (`0x001040d8` bits `9:0`,
   ignoring if priv-masked): select an async Copy Engine `ce_engine` (`COPYn`)
   that is **not** a lone GRCE, and record its exact hardware **`runlist_id`**
   (`engineData[3]`; cross-check with `0x20800179`). Query **`0x20802a08`**
   (4 B -> **`0x4000`** `[VERIFIED-HW]`) for `mthdbufMem.size`. Allocate
   `BLACKWELL_USERMODE_A` (`0xc761`, `hParent = hSubdev`, 0 B `[VERIFIED-HW]`).
4. Allocate the GPFIFO channel (**Path A**, Nouveau R570 direct under
   `hDevice`): `GSP_RM_ALLOC` (`0xca6f`, `hParent = hDevice`, 368 B) with
   **`flags = 0x00200100`** (pinning **`hw_chid = 1`** above R570's
   `rsvd_chids = 1`; or `0x00200120` with `PRIVILEGED_CHANNEL = 1`),
   **`internalFlags = 0x00000014`** (or `0x00000015`), `hVASpace = hVASpace`,
   `hContextShare = 0`, `hPhysChannelGroup = 0`, `engineType = ce_engine`,
   `gpFifoOffset = gpfifo_va`, `gpFifoEntries = 128`, and all four zeroed
   physical descriptors (`instanceMem` `0x1000`, `ramfcMem` `0x200` at
   `instanceMem`, `userdMem` `0x200` inside a host-zeroed 4 KiB page,
   `mthdbufMem` `0x4000` SYSMEM CACHED — keeping `gpFifo` and pushbuffer in
   SYSMEM whenever `userdMem` is in SYSMEM).
5. Bind and schedule the channel, then attach the Copy Engine object:
   * `GSP_RM_CONTROL` **`0xa06f0104`** (`NVA06F_CTRL_CMD_BIND`, target =
     `hChannel`, **4 bytes**: `u32 ce_engine`) `[VERIFIED-HW]`
   * `GSP_RM_CONTROL` **`0xa06f0103`** (`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE`,
     target = `hChannel`, **EXACTLY 2 bytes `[1, 0]`** — total RPC payload
     = **26 bytes**)
   * `GSP_RM_ALLOC` **`0xcab5`** (`BLACKWELL_DMA_COPY_B`, `hParent = hChannel`,
     **8 bytes**: `version = 1`, `engineType = ce_engine`) `[VERIFIED-HW]`
   *(Path B grouped TSG fallback uses `0xa06c` -> `0x9067` -> `0xca6f` under
   `hTsg` with `hVASpace = 0`, `flags = 0x00200100`, `internalFlags = 0x14` ->
   `0xcab5` -> `0xa06f0104` 4 B -> **`0xa06c0101` 2 bytes `[1, 0]`** on `hTsg`.)*
6. Build pushbuffer commands: bind subchannel 4 (`SET_OBJECT` `0x0000` =
   `0x0000cab5`), emit three sequential `0xcab5` `LAUNCH_DMA` (`0x00000186`)
   64 KiB pitch transfers (`Host Src -> VRAM A -> VRAM B -> Host Dst`),
   followed by a 64-bit WFI channel semaphore release (`0x005c..0x006c`,
   `SEM_EXECUTE = 0x01100001`, subchannel 0) to `Host Semaphore` (and/or a
   CE-native 32-bit semaphore release `0x0000018e` on the final copy). Write
   GPFIFO entry 0 (`GP_ENTRY0 = pb_va_lo & ~3`, `GP_ENTRY1 = (pb_va >> 32) |
   (pb_dwords << 10)`), issue `sfence`/`mfence`, write **`USERD.GPPut = 1`**
   at `userd + 0x08c`, issue `mfence`, read back `userd + 0x000`, and write
   the exact GB202 doorbell token **`0x40000000 | ((runlist_id & 0x3fff) << 16)
   | hw_chid`** (e.g., `0x40000001` for `runlist_id = 0, hw_chid = 1`) as a
   32-bit UC store to BAR0 **`0x00bb0090`**.
7. Poll `Host Semaphore` (bounded timeout) for the expected 64-bit fence value,
   verify byte-exact 64 KiB `Host Dst == Host Src` readback and intact host
   guard pages, then tear down cleanly: disable via `0xa06f0103` (or
   `0xa06c0101`) **2 bytes `[0, 0]`**, `FREE` bottom-up, `0x00801814`
   (`UNSET_PAGE_DIRECTORY`, 8 B `[VERIFIED-HW]`), and `UNLOADING_GUEST_DRIVER`
   (RPC 47, `[VERIFIED-HW]`).

## Open Unknowns & Active RE Frontier

[UNKNOWN] A direct GB202 translation through a terminal 2 MiB PD0 entry still awaits hardware observation.

[UNKNOWN] Cold GSP boot (`570.144.00`), `GET_GSP_STATIC_INFO` (RPC 65),
cooperative `UNLOADING_GUEST_DRIVER` (RPC 47, 157–163 ms WPR2 teardown), RM
setup (`0x0000`/`0x0041`, `0x0080`, `0x2080`, `0x20800170`, `0x20800179`,
`0x20801112` with `engineData[0] = ENG_DESC` and `engineData[4] = MMU_FAULT_ID`,
`0x20802a08` `mthdbuf_size = 0x4000`, `0x208001b0` returning 18 Falcons
including `NVENC0/1/3` `0xe97b6c00`/`01`/`03` `ctxBufferSize = 0x1000`,
`0x2080012b` `PROMOTE_CTX` 560 B `entryCount = 0` on direct SYSMEM-backed
`0xca6f`, `0x2080012c` returning `0x40` on direct channels, `0x90f1` with
`flags = 0x00000008`, `0x50a0`, `0xc761` `BLACKWELL_USERMODE_A` with live
BAR0 `0x00bb0080`/`0x00bb0084` `TIME_0`/`TIME_1` and bit-30 `0x00bb0090`
doorbell, `0xa06c`, `0x9067`, `0xca6f` direct under `hDevice` with pinned
`hw_chid = 1`, `flags = 0x00200100`, `internalFlags = 0x00000014`, 2-byte
`0xa06f0103` `[1, 0]`/`[0, 0]`, `0xcab5` async LCE `COPY4 = 0x0d` /
`runlist_id = 0x0d` / `grce_mask = 0x00f` VRAM DMA & D2H readback,
`NVENC0`/`NVENC1`/`NVENC3` discovery `0x1b`/`0x1c`/`0x3f` -> `rl = 5`/`6`/`8`,
bare-metal `0xcfb7` H.264 IDR+P encode without `0xa0bc`, and `event = 0x1004`
`rpc_rc_triggered_v17_02` 48-byte header + `rcJournalBuffer` decode on Xid 32)
are `[VERIFIED-HW]` on GB202 silicon.

Remaining physical-silicon verification items:

1. **Physical verification of post-RC (`0x1004`) cooperative teardown:**
   Confirm that draining async events (`>= 0x1000`) inside every RPC wait
   loop and freeing `0xcfb7 -> 0xca6f -> ... -> 0x00801814 -> 0x90f1 ->
   0x2080 -> 0x0080 -> 0x0000` before `UNLOADING_GUEST_DRIVER` (RPC 47)
   always achieves clean WPR2 teardown even after a forced engine Xid.
2. **Display ownership transfer, native modeset, graphics 3D/compute
   channels, sustained NVENC H.264 encode, and interrupt routing:** See
   [gb202-display.md](gb202-display.md),
   [gb202-nvenc.md](gb202-nvenc.md), and
   [gb202-compute-3d.md](gb202-compute-3d.md) (`GR0` multi-buffer context
   promotion, `0xcec0` SM120 compute `QMDV05_00`, and `0xce97` 3D).

## Revision Log

- 2026-12-12 · r1 · Recorded 570.144 container measurements and the discrete GB202 boot and RM transport interfaces.
- 2026-12-12 · r2 · Completed all 928 bytes of R570.144 `GspSystemInfo` (including GB202 PCI config mirror `0x92000`/`0x1000` and `nvDomainBusDeviceFunc`), registry padding and baseline keys, full RPC function/event tables and wire payloads (`GSP_RM_ALLOC`, `GSP_RM_CONTROL`, `FREE`, `UNLOADING_GUEST_DRIVER`, `GET_GSP_STATIC_INFO`), CPU sequencer (`0x1002`) opcodes and safety bounds, cooperative GB202 shutdown/WPR2-teardown sequence, and GB202 first offscreen CE (`0xcab5`) + GPFIFO (`0xca6f`) + `BLACKWELL_USERMODE_A` (`0xc761`) specification.
- 2026-12-12 · r3 · Confirmed cold-boot `RMARGS +44` `gpuInstance = 0`, RPC header slot `+76` (`rpc_message_header_v03_00` `+28`) `cpuRmGfid`/`spare = 0` for bare-metal PF requests, and Type 1 PCI-to-PCI Bridge Subsystem ID Capability `0x0d` layout (`cap + 0x04`: bits `15:0` SSVID, bits `31:16` SSID).
- 2026-12-13 · r4 · Promoted physical M1-a GB202 `570.144.00` boot, `GET_GSP_STATIC_INFO` (2,416 B, `F = 1224`, `0x1183a4`/`0x1fa3e0` capacity match), and 157 ms WPR2 teardown to `[VERIFIED-HW]`; added complete R570.144 wire contracts for `NV0000_ALLOC_PARAMETERS` (72 B), `NV_VASPACE_ALLOCATION_PARAMETERS` (48 B), `NV_MEMORY_ALLOCATION_PARAMS` (128 B), `ALLOC_MEMORY` (`rpc_alloc_memory_v13_01`, `0x0081`, PFN `dma_addr >> 12`), `MAP_MEMORY_DMA` (56 B) / `UNMAP_MEMORY_DMA` (40 B), `NV_CHANNEL_ALLOC_PARAMS` (368 B with `tpcConfigID`), USERD offsets (`0x040..0x08c`), `0x20800170` (340 B, `COPY0..COPY9 = 0x09..=0x12`), `BLACKWELL_USERMODE_A` BAR0 `0x00bb0000` (`+0x90`), and `SEM_EXECUTE` `RELEASE_WFI` polarity (`DIS = 0`, `EN = 1`, `0x01100001`).
- 2026-12-13 · r5 · Promoted six M1-d Trial #1 GB202 `570.144.00` calls (`0x0041` 72 B, `0x0080` 56 B, `0x2080` 4 B, `0x20800170` `COPY0 = 0x09`, `0x90f1` 48 B, `0x50a0` 128 B) to `[VERIFIED-HW]`; documented the GSP-RM VRAM wire split (`ALLOC_MEMORY` RPC 4 with `0x0082` `NV01_MEMORY_LIST_FBMEM`, `flags = 0x40000200`, `format = 6`) and all `0x0040` `0x1f` root causes; corrected `NVOS32_TYPE` (`0 = IMAGE`, `1 = DEPTH`, `13 = NOTIFIER`) and `NVOS02_FLAGS_COHERENCY` (`0 = UNCACHED`, `1 = CACHED = 0x1000`, `2 = WRITE_COMBINE = 0x2000`, giving `0x40001010` for cached `0x0081` sysmem); added `NVOS46_FLAGS` subfield bit shifts (`<< 4`, `<< 8`, `<< 15`), `FERMI_CONTEXT_SHARE_A` (`0x9067`, 12 B), and tightened `NV_CHANNEL_ALLOC_PARAMS` (`hObjectBuffer = hRing`, `hContextShare`) and `NVB0B5_ALLOCATION_PARAMETERS` (`version = 1`, `engineType = 0x09`) guidance.
- 2026-12-13 · r6 · Corrected GSP status/command queue checksum scope in `RPC framing` (`0..(48 + rpc.length)` rather than `elemCount * 4096`; GSP-RM does not zero trailing slot bytes past `48 + rpc.length`), documented that `ALLOC_MEMORY` (RPC 4) returns a synchronous 32-byte header-only reply (`rpc.length == 32`, 0 payload bytes, `NV_STATUS` at `+64`), and re-verified `pte_pde[i].pte = (phys >> 12) + i` (4 KiB PFNs).
- 2026-12-13 · r7 · Fixed `rpc_alloc_memory_v13_01` C struct alignment (`sizeof == 56` / `0x38`, not 48: 4-byte pad at `+0x2c` before 8-byte-aligned `struct pte_desc`, `pteDesc` bitfield at `+0x30`, 4-byte internal pad at `+0x34`, and `pte_pde[]` at `+0x38`, total `56 + 8 * pageCount` = 184 B for 16 pages); promoted the 32-byte header-only `RPC 4` reply and `0..(48 + rpc.length)` status-frame checksum scope to `[VERIFIED-HW]` from M1-d Trial #3 on GB202 `570.144.00`.
- 2026-12-13 · r8 · Verified that Nouveau `r570/fbsr.c` (`r570_fbsr_init`) calls `r535_fbsr_memlist` (`rpc_alloc_memory_v13_01`) unchanged on R570 (`570.144.00`) under a kernel-privileged **`NV01_ROOT` (`0x0000`)** client (`r535/client.c` `r535_gsp_client_ctor`), whereas user-privilege `NV01_ROOT_CLIENT` (`0x0041`) returned `0x0000001f` on Trial #4 `RPC 4` `0x0082`.
- 2026-12-13 · r9 · Promoted M1-d Trial #5 physical GB202 `570.144.00` successes to `[VERIFIED-HW]`: `NV01_ROOT` (`0x0000`, 72 B, `processID = 0xffffffff`), `RPC 4` `0x0081` (`flags = 0x40000010`, `format = 0`, 16 PFNs, 184 B), `RPC 4` `0x0082` (`flags = 0x40000200` `CONTIGUOUS` for 1 PFN / 4 KiB vs `0x1f` on `pageCount = 16`, and **`flags = 0x40000210` `NONCONTIGUOUS`** for 16 PFNs / 64 KiB at `0x02000000` in `FB[1]`, 184 B), and `RPC 103` `0x0040` (`NV01_MEMORY_LOCAL_USER` 128 B allocating `offset = 0x7e19f0000` inside GSP-RM's internal `FB[2]` rather than host-owned `FB[1]`). Updated the 5-step mapping and 64 KiB CE test sequences to use `0x40000210` for multi-page `0x0082` VRAM slices and `0x40000010` for `0x0081` sysmem.
- 2026-12-13 · r10 · Promoted Trial #6 cached `0x0081` (`flags = 0x40001010`) and `MAP_MEMORY_DMA` (RPC 14) rejection (`0x0000002a` = `NV_ERR_INVALID_FUNCTION`, vGPU-only and unimplemented on GSP-RM) to `[VERIFIED-HW]`; replaced `MAP_MEMORY_DMA` with the complete host-built Hopper/Blackwell 6-level 57-bit `NV_MMU_VER3` page-table specification (`PDE`/`DUAL_PDE`/`PTE` bitfields, PCF/KIND/APERTURE encodings, `0x00801813` `SET_PAGE_DIRECTORY` 24 B, `0x00801814` `UNSET_PAGE_DIRECTORY` 8 B, `0x90f10106` `COPY_SERVER_RESERVED_PDES`, and BAR0 `0x00b830a0..0x00b830b0` TLB flush); corrected `NV_VASPACE_ALLOCATION_FLAGS_IS_EXTERNALLY_OWNED` (`0x00000008`), `NVA06C`/`NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS` (`3` bytes, not `4`), and `NV_CHANNEL_ALLOC_PARAMS` external descriptor baselines (`instanceMem` `0x1000`, `ramfcMem` `0x200`, `userdMem` `0x200`, `mthdbufMem` `0x2000`).
- 2026-12-13 · r11 · Promoted Trial #7 `[VERIFIED-HW]` findings (`0x90f1` succeeds with `flags = 0x00000008` `IS_EXTERNALLY_OWNED` and `0x0`; `0x00801813` dispatches on GB202 `570.144.00` with `rpc_status = 0`); fixed all three `0x00801813` `inner_status = 0x1f` root causes: `NV0080_CTRL_DMA_SET_PAGE_DIRECTORY_PARAMS` is **32 bytes (`0x20`)** (`+0x18 u32 subDeviceId`, `+0x1c u32 pasid`, not 24 bytes), `flags` must be `APERTURE` only (**`0x00000001` `SYSMEM_COH`** or `0x00000000` `VIDMEM`, without bit 3 `0x8`), `numEntries = 2` confirmed via `gh100_vmm_desc_16[5]` (`1 << 1`), and `0x90f1` must use full VA bounds (`vaBase = 0, vaSize = 0` or `0x0020_0000` / `1 << 40`) rather than 2 MiB `vaSize`.
- 2026-12-13 · r12 · Promoted Trial #8 physical GB202 `570.144.00` breakthroughs to `[VERIFIED-HW]`: `set_pdb` (`0x00801813` 32 B, `numEntries = 2`, `flags = 0x1`), BAR0 MMU TLB flush (`0x00b830a0..0x00b830b0`), `unset_pdb` (`0x00801814` 8 B), `BLACKWELL_USERMODE_A` (`0xc761`), `KEPLER_CHANNEL_GROUP_A` (`0xa06c`), and `FERMI_CONTEXT_SHARE_A` (`0x9067`). Confirmed `NV_CHANNEL_ALLOC_PARAMS` R570.144 size is **368 B (`0x170`)** with `tpcConfigID` at `+360` as the final field; added **`NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE` (`0x20802a08`, 4 B)** for querying exact `mthdbufMem.size`; documented `NVOS04_FLAGS` (`CHANNEL_TYPE` `1:0` `PHYSICAL = 0`, `VPR` `2:2`, `PRIVILEGED_CHANNEL` `3:3`) and `NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS` (`PRIVILEGE` `0:0`, `ERROR_NOTIFIER_TYPE` `2:1`); and resolved Trial #8 `0xca6f -> 0x1f` with both Nouveau `r570_chan_alloc` direct-under-`hDevice` (`hContextShare = 0`, `hPhysChannelGroup = 0`, `0xa06f0103`) and `_kchannelSendChannelAllocRpc` TSG-grouped (`hParent = hTsg`, `hPhysChannelGroup = hTsg`, `0xa06c0101`) contracts.
- 2026-12-13 · r13 · Promoted Trial #9 physical GB202 `570.144.00` wins to `[VERIFIED-HW]`: `0x20802a08` (`CE_GET_FAULT_METHOD_BUFFER_SIZE`) -> **`0x4000` (16 KiB)**, `0xca6f` (`BLACKWELL_CHANNEL_GPFIFO_B`, 368 B, direct under `hDevice`, `mthdbufMem.size = 0x4000`) -> **`cid = 3`**, and `0xcab5` (`BLACKWELL_DMA_COPY_B`, `version = 1`, `engineType = 0x09`) -> `NV_OK`. Resolved Trial #9 `0xa06f0103 -> 0x1f`: **`NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS` is 4 bytes (`paramsSize = 4`, NOT 3)** (`[1, 0, 0, 0]` enable / `[0, 0, 0, 0]` disable), preceded by **`NVA06F_CTRL_CMD_BIND` (`0xa06f0104`, 4 B `engineType = 0x09`)** and followed by `0xc36f0108` (4 B `workSubmitToken`) and `BLACKWELL_USERMODE_A` BAR0 `0x00bb0090`.
- 2026-12-13 · r14 · Promoted Trial #10 physical GB202 `570.144.00` win **`NVA06F_CTRL_CMD_BIND` (`0xa06f0104`, 4 B `engineType = 0x09` on `0xca6f`) -> `NV_OK`** to `[VERIFIED-HW]`, recorded grouped `NVA06C_CTRL_CMD_BIND` (`0xa06c0102`) provenance as `[PROVISIONAL]` (TSG already passes `engineType` in `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` `+0x0c`), and corrected `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06f0103`): `nvtypes.h` defines `typedef NvU8 NvBool;` (**1 byte**, alignment 1, zero trailing C padding), and Trial #10 falsified `paramsSize = 4` (`inner_status = 0x1f` on both `[1, 0, 0, 0]` and `[0, 0, 0, 0]` even after `0xa06f0104` succeeded). Because Trial #9 tested `paramsSize = 3` **without** `0xa06f0104` BIND and Trial #10 tested `paramsSize = 4` **after** `0xa06f0104` BIND, neither `0xa06f0104 -> 0xa06f0103 (3 B [1, 0, 0])` (primary, matching `NVA06C` and GB202 Linux captures) nor `0xa06f0104 -> 0xa06f0103 (1 B [1])` (single-`NvBool` fallback) has been tried yet; re-confirmed `0xc36f0108` (`GET_WORK_SUBMIT_TOKEN`) is 4 bytes (`NvU32 workSubmitToken`).
- 2026-12-13 · r15 · Recorded Trial #11 `[VERIFIED-HW]` elimination of `0xa06f0103` size mismatch (`inner_status = 0x1f` across all three sizes `1 B`, `3 B`, and `4 B` on a direct `0xca6f` channel after `0xa06f0104` BIND succeeded) and grouped `hParent = hTsg` + `hPhysChannelGroup = hTsg` rejection (`0x1f`). Verified from Linux Nouveau (`nvkm/engine/fifo/r535.c` `.start = NULL, .stop = NULL` and `subdev/gsp/rm/r535/fifo.c`) and `open-gpu-kernel-modules` `570.144` (`kernel_channel.c`): direct physical `0xca6f` channels allocated with `flags = 0` (`CHANNEL_TYPE_PHYSICAL` + `DELAY_CHANNEL_SCHEDULING_FALSE = 0`) are scheduled eagerly during `GSP_RM_ALLOC`, Nouveau never calls `0xa06f0103` or `0xa06c0101`, and bare-metal Path A proceeds directly from `0xca6f` -> `0xcab5` -> `0xa06f0104` to `workSubmitToken` acquisition (`0xc36f0108` 4 B primary, plus `0x20800179` 1,008 B `runlistIds[0]` with `((runlistId & 0x7f) << 16) | (cid & 0xfff)` hardware doorbell formula cross-check/fallback); also corrected TSG Path B `GSP_RM_ALLOC` to `hParent = hDevice` + `hPhysChannelGroup = hTsg` (not both `hTsg`).
- 2026-12-13 · r16 · Promoted Trial #12 `[VERIFIED-HW]` findings on GB202 `570.144.00`: `BLACKWELL_USERMODE_A` BAR0 `0x00bb0080`/`0x00bb0084` (`TIME_0`/`TIME_1`) live and advancing (~2.003 s delta), `0x20800179` `runlistId = 0`, and `0xc36f0108` returning `inner_status = 0x00000040` (`NV_ERR_INVALID_STATE` per `nvstatuscodes.h`, CPU-RM-only on bare-metal `IS_GSP_CLIENT` in `kchannelCtrlCmdGpfifoGetWorkSubmitToken_IMPL`). Resolved all four Trial #12 unknowns verbatim from `open-gpu-kernel-modules` (`kernel_channel.c`, `kernel_channel_group_api.c`, `clca6f.h`, `clc5b5.h`, `clcab5.h`) and `ga100/dev_runlist.h` + `gh100/dev_mmu.h`: (1) `NV_CHANNEL_ALLOC_PARAMS.cid` (`+0x84`) is software `currentChannelUniqueId`, **not** hardware `ChID`; (2) `workSubmitToken = (doorbell_id << 16) | (hw_chid & 0xfff)` where `doorbell_id` is `NV_RUNLIST_DOORBELL_CONFIG[31:16]` (`runlist_pri_base + 0x008`) and active `hw_chid` + `ENABLE`/`PENDING`/`FAULTED` state are directly observable via `NV_RUNLIST_CHANNEL_CONFIG` (`+0x004`) -> `NV_CHRAM_CHANNEL(chid)`; (3) fixed grouped TSG `0xca6f` allocation rules (**`hParent = hTsg`, `hContextShare = hCtxShare`, `hVASpace = 0`, `hPhysChannelGroup = 0`** -> `0xcab5` -> **`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` `0xa06c0101` 3 B `[1, 0, 0]`**, with `mthdbufMem` auto-attached to the TSG and no `PROMOTE_FAULT_METHOD_BUFFERS` needed); and (4) confirmed `Nvca6fControl` (`clca6f.h`) places `GPPut` at `+0x08c` (`+0x088` is inside `Ignored00`), and re-verified `NVCA6F_GP_ENTRY0/1`, `NV_MMU_VER3` PDE/PTE bits, `0xcab5` `LAUNCH_DMA`, and `SEM_EXECUTE` (`0x01100001`).
- 2026-12-13 · r17 · Promoted Trial #13 `[VERIFIED-HW]` findings on GB202 `570.144.00`: `0x20800179` (`COPY0 = 0x09`) returned `runlist_pri_base = 0x00d00000` and `runlist_id = 0x00000000`, while Level-0 host CPU BAR0 reads at `0x00d00004` (`NV_RUNLIST_CHANNEL_CONFIG`) and `0x00d00008` (`NV_RUNLIST_DOORBELL_CONFIG`) both returned `0x00000000` (GSP `PRIV_LEVEL_MASK` `SOLDIER_ON` and/or Blackwell offset shift relative to Ampere `ga100/dev_runlist.h` — host must never fail-close on CPU BAR0 runlist/CHRAM reads). Confirmed verbatim from `kernel_channel_group_api.c` (`kchangrpapiCtrlCmdBind_IMPL`) and `kernel_channel.c` (`kchannelBindToRunlist_IMPL`, `kchannelCtrlCmdBind_IMPL`, `_kchannelNotifyOfChid`) that **`NVA06F_CTRL_CMD_BIND` (`0xa06f0104`, 4 B `0x09` on `hChannel`)** is explicitly supported on grouped TSG channels prior to `0xa06c0101` (`[1, 0, 0]`), documented `_kchannelNotifyOfChid` (`hObjectError` `ContextDma` writeback of `ChID` into `NvNotification.info32` `+0x08`) plus cold-boot bounded `hw_chid = 0..=3` doorbell probing at `0x00bb0090`, and listed the exact 4 `570.144` reference files needed if `doorbell_id != 0` on GB202 `COPY0`.
- 2026-12-13 · r18 · Promoted Trial #14 `[VERIFIED-HW]` physical GB202 `570.144.00` findings: grouped TSG `0xca6f` (`hParent = hTsg`, `hContextShare = hCtxShare`, `hVASpace = 0`, `hPhysChannelGroup = 0`) succeeded `NV_OK` (`cid = 4`), `0xcab5` succeeded `NV_OK`, and `0xa06f0104` (`BIND`, 4 B `0x09` on grouped `0xca6f`) succeeded `NV_OK`; `0xa06c0101` (`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE`, target = `hTsg`, 3 B `[1, 0, 0]`) returned `rpc_status = 0x00000000`, `inner_status = 0x0000001f`; BAR0 `0x00d00088 = 0x00000300` and `0x00d00108 = 0xbadf5040`; and direct `0x00bb0090` tokens `0x00000000..=0x00000003` all timed out with zero faults. Updated `Open Unknowns & Active RE Frontier` with the exact mainline Nouveau `r535`/`r570` FIFO and `open-gpu-kernel-modules` `570.144` file list required to resolve the remaining schedule/doorbell/RAMFC delta verbatim.
- 2026-12-13 · r19 · Closed all M1-d channel-allocation, scheduling, and GB202 doorbell blockers verbatim from NVIDIA `570.144` (`ctrla06fgpfifo.h`, `ctrla06c.h`, `ctrl2080fifo.h`, `kernel_fifo_gb202.c`, `kernel_fifo_gh100.c`, `kernel_channel.c`, `g_kernel_channel_nvoc.h`, `g_rpc_private.h`, `gb202/dev_runlist.h`) and mainline Linux Nouveau (`r570/fifo.c`, `r570/nvrm/fifo.h`, `r535/fifo.c`, `engine/fifo/gb202.c`, `gb202/dev_ce.h`, `gh100/dev_mmu.h`, `nvif/chan506f.c`, `nvif/chanc36f.c`, `nvif/push906f.h`, `nvif/userc361.c`): (1) both **`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06f0103`)** and **`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06c0101`)** take **EXACTLY 2 bytes** (`+0 u8 bEnable`, `+1 u8 bSkipSubmit`: `[1, 0]` enable / `[0, 0]` disable; explaining why 1 B, 3 B, and 4 B all returned `0x1f`, and confirming `0xa06f0108` is 1-byte `SET_ERROR_NOTIFIER` rather than `GET_WORK_SUBMIT_TOKEN`); (2) **GB202 `workSubmitToken`** requires **bit 30 (`0x40000000`, `NV_VIRTUAL_FUNCTION_DOORBELL_RUNLIST_DOORBELL_ENABLE`)**: `0x40000000 | ((runlist_id & 0x3fff) << 16) | (hw_chid & 0xffff)` written to BAR0 `0x00bb0090` (CPU submission never writes `runlist_pri_base`); (3) added complete 32-bit `NVOS04_FLAGS_*` (fixing `PRIVILEGED_CHANNEL` bit 5 and documenting `USERD_INDEX_VALUE` `10:8`, `PAGE_VALUE` `20:12`, `PAGE_FIXED` `21:21` with R570 `rsvd_chids = 1` -> `flags = 0x00200100` for `hw_chid = 1`) and `NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS_*` (`PRIVILEGE` `1:0`, `ERROR_NOTIFIER_TYPE` `3:2 = 1`, `ECC_ERROR_NOTIFIER_TYPE` `5:4 = 1` -> `0x00000014`/`0x00000015`) tables, confirmed `rpcAllocChannelDma` is stubbed on GB202 so `GSP_RM_ALLOC` (RPC 103) is used, and recorded the GH100+/GB202 SYSMEM-USERD vs FBMEM-GPFIFO/PB invariant; (4) added exact 3,212-byte `NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE` (`0x20801112`) layout and `NV_CE_GRCE_MASK` (`0x001040d8`) lone-GRCE exclusion rule; and (5) re-verified `NV_MMU_VER3` (`gh100/dev_mmu.h` + `vmmgh100.c` uncached-ACD host PDE `0x0c` / PTE `0x8d`), `USERD` offsets (`+0x000` readback flush, `+0x08c` `GPPut`), `GP_ENTRY0/1`, `NV906F_DMA_*` pushbuffer opcodes (`INC`/`NON_INC`/`IMMD`/`ONE_INC`), and `0xcab5` + `0xc36f` semaphore-release sequences.
- 2026-12-13 · r20 · Promoted verified bare-metal GB202 `570.144.00` CE (`COPY4 = 0x0d` / `rl = 0x0d`) and `NVENC0` (`0x1b` / `rl = 5`, `0xca6f` + `0xa06f0104` + 2-byte `0xa06f0103` + bit-30 `token = 0x40050001` host `sem_release`) wins to `[VERIFIED-HW]`; added exact R570.144 `RM_ENGINE_TYPE_*` (`0x20801112` `engineData[2]`, where `NVENC0..3 = 0x25..=0x28` and `COPY10..19 = 0x13..=0x1c`) vs `NV2080_ENGINE_TYPE_*` (`NVENC0..3 = 0x1b/0x1c/0x1d/0x3f`) translation table; documented Falcon engine context discovery and promotion (`0x208001b0` `GET_CONSTRUCTED_FALCON_INFO` 1,284 B, `0x2080012b` `PROMOTE_CTX` 560 B with `entryCount = 0`, `0x2080012c` `EVICT_CTX` 20 B) explaining why unpromoted `0xcfb7` `SET_OBJECT` hit Xid 32 `PBDMA_HANG_DURING_HTE`; added `0x1021`/`0x1022` async events and complete 48-byte `rpc_rc_triggered_v17_02` (`0x1004`) + `rcJournalBuffer` layout matching GB202's 13,136-byte (`48 + 0x3320`) Xid 32 capture; and specified the post-Xid cooperative teardown protocol (drain `>= 0x1000` async events in every RPC wait loop and `FREE` bottom-up through `0xca6f` before `UNLOADING_GUEST_DRIVER` RPC 47).
- 2026-12-13 · r21 · Corrected `0x20801112` `engineData[0]` = `ENGINE_INFO_TYPE_ENG_DESC` (moving `ENGINE_INFO_TYPE_MMU_FAULT_ID` to `engineData[4]`, matching `r535/nvrm/fifo.h`, `570.144` `engine_info.h`, and physical GB202 `570.144.00`); promoted `0x208001b0` (18 Falcons, `NVENC0/1/3` `0xe97b6c00`/`01`/`03` `ctxBufferSize = 0x1000`, `ctxAttr = 2`, `addrSpaceList = 3`, `registerBase = 0x1c8000`/`0x1cc000`/`0x1d4000`), `0x2080012b` `PROMOTE_CTX` (with SYSMEM channel descriptors), `0x2080012c` returning `0x40` on direct channels, and bare-metal `0xcfb7` IDR+P encode to `[VERIFIED-HW]`; added **`NV_MMU_VER3` `PTE KIND = 0x6` (`NV_MMU_PTE_KIND_GENERIC_MEMORY`, `vram_phys | 0x681`)** for GB202 block-linear VRAM surfaces; and added the complete `0xcab5` (`BLACKWELL_DMA_COPY_B`, `clcab5.h` + Mesa `nvk_cmd_copy.c`) 2D pitch-to-blocklinear and blocklinear-to-pitch method set (`0x0700..0x0750`, including Blackwell `SET_DST_BLOCK_SIZE.KIND_BPP` bits `17:16` `BL_32`/`BL_8`/`BL_16`/`BL_24` and `LAUNCH_DMA = 0x00000286`/`0x00000306`).
- 2026-12-13 · r22 · Closed Open Unknown #1 after physical GB202 silicon confirmed `NV_MMU_VER3` `PTE KIND = 0x6` (`vram_phys | 0x681`) + `0xcab5` `BL_8` (`0x0001_1010`) / `BL_16` (`0x0002_1010`) pitch-to-blocklinear upload for `0xcfb7` (`Y = 48.55 dB`, bit-exact `U/V` on IDR, `49.67/61.51/72.21 dB` on P-frame `[VERIFIED-HW]`), and cross-linked [gb202-compute-3d.md](gb202-compute-3d.md) for `GR0` multi-buffer context promotion, `0xcec0` SM120 compute, and `0xce97` 3D.
- 2026-12-14 · r23 · Recorded the documented VER3 terminal PD0 encoding for 2 MiB pitch-linear VRAM.
