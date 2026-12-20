---
doc_id: apple.pmgr-wdt-clpc
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Power domains, watchdog ownership and CLPC

[DT-VERIFIED] The PMGR parent is a register window. A child such as `power-controller@310` encodes a parent-relative offset. Match its provider and dependency graph first. On T8140 `performance-controller@1` identifies CLPC in its own bus namespace. [MMIO catalog](catalog/mmio_map.toml)

## PMGR power state

[COMMUNITY-RE] Public PMGR power-state definitions, Linux `2800868f6322`. The control word at the selected child offset has the following fields.

| Bits | Field | Meaning |
|---|---|---|
| 3:0 / 7:4 | PS_TARGET / PS_ACTUAL | Requested and reported state. 0 power-gated, 4 clock-gated, 15 active |
| 8 / 9 | WAS_PWRGATED / WAS_CLKGATED | Latched history flags. Preserve their write semantics on an update |
| 10 / 11 | DEV_DISABLE / PARENT_OFF | Device inhibit and upstream-domain state |
| 19:16 / 27:24 / 28 | PS_MIN / PS_AUTO / AUTO_ENABLE | Hardware-managed minimum, automatic state, enable |
| 31 | RESET | Per-device reset on supported domains |

Acquire the parent domain, enable required clocks, then request the active state through PS_TARGET. Poll PS_ACTUAL before releasing reset or touching device registers. Hold dependent domains while DMA continues. For shutdown stop submissions, drain and mask the device, assert reset where supported and gate the domain before releasing its parent. On timeout retain the dependency and report the last state.

## Watchdogs

| Offset | Legacy Apple WDT bank |
|---|---|
| 0x00, 0x04, 0x08, 0x0c | WD0 current count, reset threshold, interrupt threshold, control |
| 0x10, 0x14, 0x1c | WD1 current count, threshold, control |
| 0x20, 0x24, 0x2c | WD2 current count, threshold, control |
| Control bits 0, 1, 2 | Interrupt enable, interrupt status, reset enable |

[COMMUNITY-RE] Establish reset ownership before changing thresholds. [PROVISIONAL] T8140/T8142/T6050/T8152 bring-up must account for both primary WDT and secondary WDT_SEC. Obtain each approved base, owner and control semantics from the handoff, disarm inherited timers through their identified control path, then verify the result before long initialisation. WD1/WD2 offsets above are channels in the legacy window. They do not identify a second controller. The flattened extract provides no WDT_SEC base. [DT-VERIFIED] The public T8140 DT describes the primary at 0x3082b0000 (0x4000 bytes), level-high IRQ 507 and the reference clock.

## CLPC and wake

[PROVISIONAL] Treat CPU clusters and GPU as separate performance-domain clients. Read OPP tables under the board/firmware tuple. T8152 P and M share a domain; T6050 M is a separate core tier. Keep firmware operating points until voltage/frequency ownership and acknowledgement are known. Clock maxima in the SoC matrix are observations at particular bins.

Before suspend, quiesce consumers, drain DMA, retain wake-source and mailbox state, then lower clocks and power in dependency order. On wake, restore parents, clocks, DMA protection, endpoint handshakes and device state before re-enabling interrupts. A dark wake can service an event with display and audio still gated. Treat this ordering as a MakepadOS safety contract pending an observed board sequence.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Record WDT_SEC resource tuples, counter clock and ownership on each named chip. Obtain CLPC request, completion, legal domain transitions and dark-wake traces with firmware builds.

## Revision Log

- 2026-12-06 · r1 · Specified PMGR state bits, legacy watchdog channels and the separate modern ownership question.
