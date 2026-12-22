---
doc_id: apple.boot-and-memory
platform: apple
last_verified: 2026-12-20
revision: 4
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Boot handoff, memory ownership and CPU state

[COMMUNITY-RE] On the M1–M3 path, iBoot starts an authorised first stage. m1n1 can run at EL2 and provide the board FDT and an AArch64 Image, directly or through U-Boot. The bootloader combines a board DT with machine-specific ADT properties and reservations. Retain the supplied FDT pointer in x0, validate its magic, total size and bounds before walking it, and obtain the actual exception level from CurrentEL. Preserve the bootloader's working console and framebuffer through the transition.

[VERIFIED-HW] MakepadOS Stage-1 v17 on T8132 enters at EL2 with the MMU off. The [USB-C and EL2 guide](usb-c-and-el2.md) distinguishes this measurement from the kernel's own exception level after handoff.

[PROVISIONAL] The Apple kernel requests VHE when it receives EL2. Check the incoming and active levels, translation state, port probe and secondary startup independently on cold boot and after a warm kernel replacement. A kernel entered at EL1 remains at EL1.

[PROVISIONAL] The separate M4/M5/T8140/T8152 plan uses aura as a Mach-O first stage under iBoot and the SPTM/GL2 execution policy. The loader's execute-window placement, slide, accepted image span and EL available to the OS are firmware-specific. Use the authorised handoff and supplied executable mappings. A successful older m1n1 EL2 boot does not establish a matching handoff on these parts. The catalog's boot model describes which path needs qualification.

## Building the physical memory map

1. Read memory banks and `reserved-memory`, the FDT reservation list, firmware-owned regions and chosen framebuffer. Use checked half-open intervals. Subtract the boot image, page tables, stacks, DT and all carve-outs before handing RAM to the allocator.
2. On headless T6050, retain a supplied `/vram` reservation even if there is no framebuffer to map [PROVISIONAL]. Absence of a panel says nothing about firmware ownership of that RAM.
3. Map device ranges separately from normal memory. Allocate 16 KiB-aligned translation tables. Install exception vectors before enabling interrupts. Preserve the executable boot mapping until both PC and stack run at their final addresses.
4. Only advertise MTE after identifying the tag store and its reservation in the actual handoff. If bootargs or reservations disagree, keep tagged allocation disabled and keep the disputed range reserved. Check capability registers before executing any SME/SME2 instruction.

| Architectural field | Encoding or boundary | Driver use |
|---|---|---|
| TCR_EL1.TG0 [15:14] / TG1 [31:30] | 2 / 1 for 16 KiB | Set matching input widths, shareability and cache policy for both halves |
| Translation table | 16,384 bytes, 2,048 eight-byte entries | Byte offset [13:0], L3 [24:14], L2 [35:25], L1 [46:36] |
| Fourth level | L0 uses implemented VA bits above bit 46 | Derive the number of root entries from the selected VA width. A three-level walk covers up to 47 VA bits. |
| ACTLR / HID / CTXR | Implementation-defined by core and privilege level | Keep firmware state unless a documented per-core capability requires a change |
| Streaming vector length | M4 base and M4-Pro have 64-byte measured SVL in the snapshot | Probe streaming length, reserve per-thread ZA/vector state, and save it across migration |

[COMMUNITY-RE] ACTLR_EL1 uses system-register encoding S3_0_C1_C0_1. Its controls are implementation-defined. Treat HID and CTXR values as part of the firmware handoff until there is a specific core and revision binding. For MTE, TFSR_EL1 (S3_0_C5_C6_0) exposes asynchronous fault status bits 0 and 1 for the two translation regions. A usable status register alone cannot establish that the backing tag store has been reserved.

[VERIFIED-HW] The M4 and M4-Pro CPU records attribute 64-byte streaming vector length to measured hardware capability probes. The M3 base record reports a fault on an SME probe. Later parts need a matching observation before allocating fixed-size context buffers. The T6050 middle cluster uses an M field in the catalog. T8152 P and M share an operating-point table, which does not establish an independent M-core maximum. [Chip records](catalog/chips.toml)

[COMMUNITY-RE] Apple Silicon cores (M1–M4) omit ARMv8.5 `FEAT_RNG` (`ID_AA64ISAR0_EL1.RNDR == 0`). iBoot supplies hardware entropy from the Secure Enclave TRNG in the Apple Device Tree at `/chosen/random-seed` (typically 64 bytes). Before crediting `BOOT_FLAG_HW_CSPRNG`, validate that `/chosen/random-seed` is at least 32 bytes, is not all identical bytes (rejecting all-zero and all-0xFF faults), and when at least 64 bytes does not repeat its first 32 bytes in bytes `32..64`; mix it once into the kernel CSPRNG and wipe the staging copy immediately.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Obtain a sanitised aura handoff with permitted mappings and the exact build for each new SoC. Record the tag-store bootarg name and limits, T6050 headless VRAM span, per-core HID/CTXR allowlist and SVL on Neo/M5/M6. None of those ranges can be inferred from DRAM capacity.

## Revision Log

- 2026-12-06 · r1 · Separated the established EL2 handoff from the SPTM bring-up contract and specified allocator exclusions.
- 2026-12-12 · r2 · Linked the verified T8132 Stage-1 and USB-C recovery path.
- 2026-12-20 · r3 · Documented Apple Silicon `/chosen/random-seed` boot hardware entropy handoff and validation contract.
- 2026-12-21 · r4 · Separated the measured loader level from VHE kernel qualification.
