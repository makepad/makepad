---
doc_id: apple.display-dcp-and-agx
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Framebuffer handoff, display coprocessors and AGX

[COMMUNITY-RE] Preserve the framebuffer that firmware hands off. Read base, reg size, width, height, stride and format from the live `simple-framebuffer` node. Check that the last visible row fits the resource using checked arithmetic. Map only that grant and use its cache/coherency contract. A headless machine may supply a reservation without an active scanout. [Boot memory](boot-and-memory.md)

| Format | Bits of one little-endian 32-bit pixel |
|---|---|
| x2r10g10b10 | B [9:0], G [19:10], R [29:20], padding [31:30] |
| a8r8g8b8 / x8r8g8b8 | B [7:0], G [15:8], R [23:16], alpha or padding [31:24] |

The address of pixel (x,y) is base + y × stride + 4x. Validate with distinct red, green and blue bars and a padded row. Scanout depth alone does not establish HDR transfer, mastering metadata or the panel's colour space.

## DCP and external display

[DT-VERIFIED] `apple,dcp` and `apple,dcpext` identify different display engines. Match the board endpoints through the display pipe, crossbar, PHY and connector. Determine the real route for HDMI 2.1 or DP alt mode from the board graph and the negotiated lane configuration. For USB-C, PD orientation and link training precede mode admission.

[COMMUNITY-RE] DCP is a firmware service over RTKit. AFK/EPIC services use shared buffers and service discovery. Establish the transport, discover the service/version, map its command and response rings through the assigned IOMMU, then enumerate supported modes. Match transaction IDs and bounds-check every length before consuming a ring record. Submit a mode that the panel or sink and firmware both advertise. Retain the old scanout until the new buffer/mode is acknowledged and the display engine releases it. [RTKit](rtkit-mailbox.md)

Track pixel dimensions, refresh interval, visible safe region and colour state separately. The board table records refresh maximum, ProMotion, HDR and camera cutout applicability. VRR requires a supported range and presentation timing. Obtain notch or Dynamic Island geometry from the live panel configuration before placing UI in its safe area. A maximum refresh field alone is insufficient to calculate that geometry.

## GPU selection and firmware ABI

| Silicon | ISA / observed programming distinction |
|---|---|
| M1/M2 | AGX2. G13X/G14X fold multiple silicon variants into one Mesa identity. G13G has distinct 12.3, 13.5 and 27.2 firmware rows |
| M3/M4/Neo | AGX3B. G16S/C can negotiate USC 3 + HAL 200 and select the G17P runtime. A18 Pro is a native G17P member. Check chip ID as well as firmware |
| M5 | AGX3C HAL 300. G17G/S/C/D distinguish core and die configurations. Hardware ray tracing, mesh and per-core Neural Accelerators are distinct features |
| M6 | [PROVISIONAL] G18G AGX3D, HAL 300 record family, Gen10 descriptors and Gen5 samplers. The snapshot reports SKSM-only submission and several capabilities disabled in Mesa |

Use the [variant ABI table](catalog/gpus.toml). Record shader ISA, queue/submission profile, firmware build, descriptor encoding and feature mask as separate selection inputs. An ABI listed for a backend can still lack a running render node on a particular SKU. T6031's 27.2 admission and start are distinct. T6034 and T6032 remain unresolved.

[COMMUNITY-RE] UAT uses 16 KiB translation granules for GPU virtual addresses into shared memory. The CPU and GPU can address the same backing pages through different translations. Publish mappings, make command buffers visible, and retire them only after a fence and a confirmed translation invalidation. On an unrecognised firmware queue layout retain the boot framebuffer.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Capture AFK/EPIC service IDs, ring fields and mode transaction traces scoped to a firmware build. For 27.2/27.3 AGX3C/3D, resolve queue record layouts, fences and accelerator access. Confirm per-panel VRR/HDR/cutout geometry with active mode data.

## Revision Log

- 2026-12-06 · r1 · Separated scanout formats, panel capabilities, hardware identity and firmware submission profiles.
