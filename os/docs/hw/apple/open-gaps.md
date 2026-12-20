---
doc_id: apple.open-gaps
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: PROVISIONAL
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Apple Silicon bring-up evidence tracker

Priorities follow the cost of a wrong assumption. P0 can affect memory ownership, thermal protection, reboot or storage. P1 blocks driver bring-up. P2 concerns capability exposure. Update a row when a measurement resolves a particular board/build combination.

| Priority and confidence | Scope | Missing observation and acceptance evidence |
|---|---|---|
| P0 [PROVISIONAL] | M4/M5/Neo/M6 aura handoff | Record authorised execute-window bounds, exception level and mapping attributes. Cold and warm boots must agree on image and reserved spans |
| P0 [UNKNOWN] | T6050 headless VRAM, MTE tag store | Capture the actual reservation tuples and tagged-memory bootargs before/after enabling the feature. Demonstrate disjoint allocator ranges |
| P0 [UNKNOWN] | T8140/T8142/T6050/T8152 secondary watchdog | Identify both resources, owner and disarm status. Confirm an extended boot completes with reset reason available |
| P0 [UNKNOWN] | ANS and internal speaker protection | Obtain per-build queue and completion evidence using read-only media. Obtain per-board calibrated amp feedback and a verified mute-on-loss path |
| P1 [PROVISIONAL] | Dual-die T6050 AIC3 | Record event resource, die number and delivery of a known interrupt on each die. Verify masking one leaves the other deliverable |
| P1 [PROVISIONAL] | T8152 first boot | Correlate board ID, handoff, serial transport, interrupt controller and timer. Save evidence by stage and firmware build |
| P1 [PROVISIONAL] | AGX3C / AGX3D, 27.2 and 27.3+ | Cross-check chip ID, die count and firmware build; capture queue creation, completion, timestamp and recovery for one bounded render |
| P1 [UNKNOWN] | CLPC and dark wake | Trace requests, acknowledgements and effective clocks per P/M/E and GPU domain. Compare a dark wake with a full display wake |
| P1 [UNKNOWN] | Apple N1 | Identify endpoint, firmware/calibration source, DMA and reset sequence. Verify Wi-Fi and Thread independently |
| P1 [UNKNOWN] | SEP and Touch ID | Identify public service discovery and authorised biometric interface. Match transport/version on built-in and external sensors |
| P2 [UNKNOWN] | GPU Neural Accelerators | Distinguish a GPU per-core matrix operation from ANE execution. Record instruction or firmware capability, completion and a correctness vector |
| P2 [UNKNOWN] | T6034, T6032 and A12Z GPU mapping | Need explicit variant-to-SoC binding. T6034's own compatible and T6032's dual-die identity preclude assigning a neighbouring profile by name |
| P2 [UNKNOWN] | Modern panel geometry and video | Need active mode timing, usable cutout geometry, hardware decode and HDR evidence for the actual panel and firmware |

[DT-VERIFIED] T6030 and T6031 already name AIC3 compatibles. That resolves controller family for these nodes. Multi-die routing still needs evidence. [Interrupt map](aic-and-timers.md) · [Update procedure](../UPDATE-WORKFLOW.md)

## Open Unknowns & Active RE Frontier

Keep completed observations in the relevant specification and its revision log. [UNKNOWN] Future M6 Pro/Max or M7 product IDs, board codes and GPU variants require an identifiable public source before entering the catalog.

## Revision Log

- 2026-12-06 · r1 · Opened board- and firmware-scoped acceptance criteria for unresolved interfaces.
