---
doc_id: nvidia.gb202-handoff
platform: nvidia
last_verified: 2026-12-12
revision: 1
confidence: VERIFIED-HW
upstream_baseline: "UEFI 2.10 §12.9, NVIDIA 580.105.08, NVIDIA Video Codec SDK 13.0"
applies_to: "GB202, PCI 10de:2b85, x86-64 UEFI, firmware HDMI scanout"
---

# GB202 identification and firmware HDMI handoff

## Physical identification

[VERIFIED-HW] On a physical MakepadOS UEFI boot, PCI display function
`10de:2b85` had a 64 MiB BAR0 and 32 GiB BAR1. The companion audio
function was `10de:22e8`. The two aligned 32-bit identity reads below
left the firmware HDMI image active.

| BAR0 byte offset | Register | Observed value |
|---|---|---|
| `0x0000` | PMC ID (BOOT_0) | `0x1b2000a1` |
| `0x0a00` | PMC NEW_ID (BOOT_42) | `0x1b2a1000` |

[COMMUNITY-RE] [NVIDIA's supported products](https://download.nvidia.com/XFree86/Linux-x86_64/580.105.08/README/supportedchips.html)
identify device `2b85` in the GeForce Blackwell family. The public [BAR descriptions](https://envytools.readthedocs.io/en/latest/hw/bus/bars.html)
and [PMC identification registers](https://envytools.readthedocs.io/en/latest/hw/bus/pmc.html)
establish the register aperture and the two offsets on earlier generations.

[PROVISIONAL] Both reads have the same upper twelve bits, `0x1b2`.
Extracting NEW_ID bits 29–24 and 23–20 gives `0x1b` and `2`, consistent
with Makepad's GB20x model. The two full words differ on silicon. Neither
the mock's NEW_ID value nor the low byte of NEW_ID establishes stepping.
Preserve both raw words and the PCI revision separately.

## Read-only probe boundary

[PROVISIONAL] Identify the display function by class `03` and vendor/device
pair. Use already assigned resources and configuration reads. Require a
valid bridge route, active memory decoding and a powered function before
MMIO. If that cannot be established, retain the firmware image and report
the missing condition. The audio function needs no changes.

[PROVISIONAL] One uncached 4 KiB mapping at the assigned BAR0 base covers
both reads. Use little-endian 32-bit accesses only at the two listed
offsets. Treat inaccessible or all-ones data as inconclusive. The probe
requires no BAR sizing writes, power transition, PCI command change,
interrupt setup, DMA, reset, register sweep, VRAM read or firmware launch.
Normal PCI enumeration can already have sized BARs. A read-only probe
describes the additional accesses after enumeration.

## Active HDMI surface

[VERIFIED-HW] The linear framebuffer started at BAR1 offset `0x0`.
The visible mode was 3440 × 1440, with 4096 pixels per scanline,
Makepad format `2` (BGRX8888) and framebuffer size `0x1680000` bytes.
Each row advances 16,384 bytes. The visible span is 13,760 bytes followed
by 2,624 bytes of padding. The full extent is 23,592,960 bytes. This
observation ties the active framebuffer to the NVIDIA PCI function.

[COMMUNITY-RE] [UEFI 2.10 §12.9](https://uefi.org/specs/UEFI/2.10/12_Protocols_Console_Support.html)
defines the top-left address, pixel format and physical row stride.
PixelBltOnly offers no linear framebuffer. SetMode clears visible pixels.
Preserving the current display needs the existing mode metadata and
mapping, with no mode change or post-boot firmware protocol calls.

[PROVISIONAL] For a packed 32-bit direct mode, verify nonzero dimensions,
stride at least the visible width and a checked 64-bit extent of
`4 × stride_pixels × height` within the firmware allocation. Verify full
containment in a single assigned PCI aperture before attributing the
surface to a GPU. Recompute the offset each boot. Preserve the existing
framebuffer mapping and cache policy. The remainder of BAR1 has no
established allocation or scanout ownership. A GOP image alone cannot
establish native GPU rendering, HDMI refresh rate or display flip timing.

## Firmware and first accelerator test

[COMMUNITY-RE] NVIDIA's [module support matrix](https://download.nvidia.com/XFree86/Linux-x86_64/580.105.08/README/kernel_open.html)
places Blackwell in the open kernel module family, which depends on the
GPU System Processor. [GSP firmware documentation](https://download.nvidia.com/XFree86/Linux-x86_64/580.105.08/README/gsp.html)
describes versioned firmware images that can cover multiple GPU families.
The chip name alone cannot select a compatible image.

[PROVISIONAL] The observed firmware display requires no Makepad-initiated
GSP boot. Native acceleration requires a user-supplied signed image
and a verified release-specific boot and RPC ABI. The current hardware
profile list in `os/platforms/x86_64/nv/src/regs.rs` is empty. The mock
profile and CPU-rendered GOP path provide no silicon ABI evidence.
Keep firmware outside the repository. Validate release metadata offline
before any attempted takeover.

[PROVISIONAL] After establishing the firmware ABI and independent DMA
ownership, the first active accelerator test should copy a known 64 KiB
pattern from host memory through two separately allocated offscreen GPU
buffers and back. Require a completed hardware fence, byte-exact output,
intact guard regions and successful release. Do not select test storage
from an apparently unused part of BAR1. Keep this active test separate
from the identity probe and from display channel programming.

[COMMUNITY-RE] [NVIDIA's product specifications](https://www.nvidia.com/en-us/geforce/graphics-cards/compare/)
list three ninth-generation NVENC engines. The [NVENC application note,
§4](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-application-note/index.html)
distinguishes aggregate throughput from single-session performance.
Splitting a frame across engines is a separate HEVC or AV1 capability.
Engine count alone gives no single-stream DeskLink frame rate.

## Open Unknowns & Active RE Frontier

[UNKNOWN] The signed firmware release, initialization ABI, reserved VRAM
ranges, active display head and window layout still need independent
verification. Measure display latch completion and encoder output on
physical hardware separately from software presentation and submission.

## Revision Log

- 2026-12-12 · r1 · Recorded both physical GB202 identity words and the retained HDMI framebuffer.
