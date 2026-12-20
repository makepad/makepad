---
doc_id: amd.dcn-display-engine
platform: amd
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Public AMD DCN 2.x/3.x/3.5 HUBP and OTG register architecture, 2026-12-06"
applies_to: "DCN 2.1 (Renoir/Cezanne), DCN 3.0..3.2 (RDNA2/RDNA3), DCN 3.5 (Strix), DCN 4.0.1 (RDNA4)"
---

# DCN Display Engine and Seamless UEFI GOP Handoff

AMD Display Core Next (**DCN**) separates memory fetch (**HUBP**), pixel processing (**DPP**), blending (**MPC**), output formatting (**OPP**), timing generation (**OPT / OTG**), and link encoding (**DIO / HPO**).

## UEFI GOP seamless handoff strategy

Full cold modesetting (HDMI/DP PHY training, DCCG/DISPCLK programming, FRL/AUX negotiation) differs across every PHY revision. On an embedded x86_64 board booted via UEFI, **UEFI GOP has already trained the HDMI/eDP/DisplayPort link, programmed PLLs and OTG timings, and enabled at least one HUBP -> OTG pipe**.

MakepadOS preserves that live display pipeline without blanking:
1. Locate `DCE_HWID` / `DCN_HWID` (`30`) segment 0 from IP Discovery (or static GFX9 DCN 2.1 base).
2. Probe pipes `0..4`: check `OTG{n}_OTG_CONTROL` bit 0 (`OTG_MASTER_EN == 1`).
3. Read active geometry from `OTG{n}_OTG_H_TOTAL`, `OTG{n}_OTG_V_TOTAL`, `OTG{n}_OTG_H_BLANK_START_END`, `OTG{n}_OTG_V_BLANK_START_END`, and compare against `KernelPalTable::fb` (`width`, `height`, `stride_pixels`, `phys_base`).
4. Read `HUBP{n}_DCSURF_PRIMARY_SURFACE_ADDRESS` and `_HIGH` plus `HUBP{n}_DCSURF_SURFACE_PITCH` to confirm the live scanout MC/VRAM address.

## Tear-free double-buffered VSync page-flip

To flip cleanly between two GPU-rendered linear `BGRA8888`/`RGBA8888` scanout surfaces (`front` and `back`) located in VRAM or GART-visible memory:
1. Snapshot `prev_frame = mmio.r32(OTG{n}_OTG_STATUS_FRAME_COUNT)`.
2. Lock surface update atomically: write `HUBP{n}_DCSURF_SURFACE_UPDATE_LOCK = 1`.
3. Program the new scanout address:
   - `HUBP{n}_DCSURF_PRIMARY_SURFACE_ADDRESS_HIGH = (addr >> 32) as u32`
   - `HUBP{n}_DCSURF_PRIMARY_SURFACE_ADDRESS = (addr as u32) & !0xFF` (256-byte aligned; hardware latches on low-word write + unlock).
4. Unlock surface update: write `HUBP{n}_DCSURF_SURFACE_UPDATE_LOCK = 0`.
5. Wait for hardware commit: poll `HUBP{n}_DCSURF_SURFACE_FLIP_PENDING` until bit 0 clears (`== 0`), and when VSync pacing is requested, poll `OTG{n}_OTG_STATUS_FRAME_COUNT != prev_frame`.

## Safe fallback when DCN pipe is unprobed

If the box boots headless or on an unrecognized DCN register stride where `OTG_MASTER_EN` is not observed at the expected offset, `hal_amd` renders directly into the active UEFI GOP framebuffer address (`pal.fb.phys_base`) via the hardware 3D engine (or copies via SDMA), ensuring the screen never goes black.

## Open Unknowns & Active RE Frontier

- [HARDWARE VERIFY] Per-pipe register stride between `HUBP0`/`HUBP1` and `OTG0`/`OTG1` shifts across DCN 2.1, DCN 3.1.2, DCN 3.1.4, and DCN 3.5; confirm exact `HUBP0` and `OTG0` offsets against the live embedded box's DCN IP version.
- [UNKNOWN] DisplayPort/HDMI hotplug re-training and dynamic mode switching after boot require full DCCG + DIO/HPO bring-up (deferred until after UEFI GOP seamless flip is verified on silicon).

## Revision Log

- 2026-12-06 · r1 · Documented DCN 2.x/3.x/3.5 HUBP+OTG probe, UEFI GOP seamless handoff, and double-buffered VSync flip protocol.
