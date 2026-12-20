---
doc_id: intel.display-pipes-and-flips
platform: intel
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public Intel Display PRMs (Gen12 / Xe_LPD 13.0 / Xe_LPD+ 14.0 / Xe2_LPD 20.0) and Linux i915/xe display headers, 2026-12-06"
applies_to: "Intel Display Engines Gen12 (12.0), Xe_LPD (13.0), Xe_LPD+ (14.0), Xe2_HPD (14.1), and Xe2_LPD (20.0)"
---

# Intel Display Engine: Pipes A..D, UEFI GOP Handoff, and Atomic VSync Flips

## 1. Display Pipe and Primary Plane Register Map

Intel Display Engines expose up to 4 independent display pipes (**Pipe A = 0, Pipe B = 1, Pipe C = 2, Pipe D = 3**) spaced cleanly at `0x1000`-byte intervals inside BAR0 MMIO:

| Register | Pipe A Offset | Stride | Key Bitfields |
|---|---|---|---|
| `PIPE_HTOTAL` | `0x60000` | `+0x1000` | `[12:0]` active-1, `[28:16]` total-1 |
| `PIPE_VTOTAL` | `0x6000C` | `+0x1000` | `[12:0]` active-1, `[28:16]` total-1 |
| `PIPE_SRCSZ` | `0x6001C` | `+0x1000` | `[28:16]` width-1, `[12:0]` height-1 |
| `PIPE_CONF` | `0x70008` | `+0x1000` | `[31]` `PIPECONF_ENABLE`, `[30]` `PIPECONF_STATE_ENABLE` |
| `PIPE_FRMCOUNT` | `0x70040` | `+0x1000` | 32-bit monotonic VBlank frame counter |
| `PLANE_CTL_1` | `0x70180` | `+0x1000` | `[31]` `PLANE_CTL_ENABLE`, `[27:24]` pixel format (`0x4` = XRGB8888/ARGB8888), `[12:10]` tiling (`0` = Linear) |
| `PLANE_STRIDE_1` | `0x70188` | `+0x1000` | Linear stride in **64-byte blocks** (`stride_bytes / 64`) |
| `PLANE_POS_1` | `0x7018C` | `+0x1000` | `[28:16]` Y pos, `[12:0]` X pos |
| `PLANE_SIZE_1` | `0x70190` | `+0x1000` | `[28:16]` height-1, `[12:0]` width-1 |
| `PLANE_SURF_1` | `0x7019C` | `+0x1000` | `[31:12]` 4 KiB-aligned **GGTT offset** of primary scanout surface (armed trigger register!) |
| `PLANE_SURFLIVE_1` | `0x701AC` | `+0x1000` | `[31:12]` currently scanning-out live GGTT offset |

## 2. Seamless UEFI GOP Handoff

UEFI GOP firmware trains the eDP / DisplayPort / HDMI link, programs the DPLL/transcoder timings, maps the boot framebuffer into GGTT, and enables the active pipe and primary plane (`PLANE_1`).

MakepadOS preserves the firmware's trained link and mode timings without tearing down the display:
1. Scan Pipes A..D (`0..=3`): find the first pipe where `(PIPE_CONF & PIPECONF_ENABLE) != 0` and `(PLANE_CTL_1 & PLANE_CTL_ENABLE) != 0`.
2. Read active dimensions from `PLANE_SIZE_1` (falling back to `PIPE_SRCSZ`), stride from `PLANE_STRIDE_1 * 64`, current GGTT scanout offset from `PLANE_SURF_1 & 0xFFFF_F000`, and current frame counter from `PIPE_FRMCOUNT`.
3. `[PROVISIONAL]` **HARDWARE VERIFY**: Confirm `PLANE_SURF_1` GGTT offset matches the GGTT translation of `pal.fb.phys_base` before enabling double-buffered page flipping. If the UEFI GOP GGTT mapping is opaque or mismatched, MakepadOS stays in safe single-buffer UEFI GOP rendering mode with zero risk of display blanking.

## 3. Atomic Double-Buffered VSync Flips

Because `PLANE_SURF_1` is the double-buffered arming trigger on Intel Display hardware (and writing it commits all staged plane registers atomically on the next VBlank):
1. Ensure the new backbuffer is mapped into **GGTT** at a 4 KiB-aligned `new_ggtt_offset` (`(new_ggtt_offset & 0xFFF) == 0`) and flush CPU WC buffers + GPU render caches (`PIPE_CONTROL`).
2. Read `prev_frame = PIPE_FRMCOUNT`.
3. Write `PLANE_SURF_1 = new_ggtt_offset`.
4. Poll `PLANE_SURFLIVE_1 & 0xFFFF_F000 == new_ggtt_offset` (bounded timeout).
5. If `wait_vsync` is requested, poll `PIPE_FRMCOUNT != prev_frame` so the caller does not overwrite the previous frontbuffer before scanout moves off it.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] On Xe2_LPD (Lunar Lake) and Xe2_HPD (Battlemage), verify whether `PLANE_CTL_1` format encoding for `B8G8R8A8` vs `R8G8B8A8` (`RGBX` vs `BGRX` order bit `[20]`) matches UEFI GOP defaults across laptops and discrete cards (`HARDWARE VERIFY`).
- [PROVISIONAL] Native modesetting (DPLL, DDI link training, DPCD AUX channel) is deferred behind UEFI GOP handoff for initial bring-up.

## Revision Log

- 2026-12-06 · r1 · Initial Intel Display Engine Pipes A..D, UEFI GOP handoff, and atomic `PLANE_SURF` flip specification.
