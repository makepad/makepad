---
doc_id: apple.open-gaps
platform: apple
last_verified: 2026-12-24
revision: 2
confidence: PROVISIONAL
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06; public release facts, 2026-12-24"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Apple Silicon bring-up evidence tracker

Priorities follow the cost of a wrong assumption. P0 can affect memory ownership, thermal protection, reboot or storage. P1 blocks driver bring-up. P2 concerns capability exposure. Update a row when a measurement resolves a particular board/build combination.

The [M1 to M6 hardware paper](../../../../docs/hw-specs/apple-m1-m6-hardware-paper.md) holds the interface facts and probe steps behind these rows, with the public state of other systems on 2026-12-24. A public claim that a feature works shows it is reachable. It closes no row here.

| Priority and confidence | Scope | Missing observation and acceptance evidence |
|---|---|---|
| P0 [PROVISIONAL] | M4/M5/Neo/M6 aura handoff | Record authorised execute-window bounds, exception level and mapping attributes. Cold and warm boots must agree on image and reserved spans |
| P0 [UNKNOWN] | T6050 headless VRAM, MTE tag store | Capture the actual reservation tuples and tagged-memory bootargs before/after enabling the feature. Demonstrate disjoint allocator ranges |
| P0 [UNKNOWN] | T8140/T8142/T6050/T8152 secondary watchdog | Identify both resources, owner and disarm status. Confirm an extended boot completes with reset reason available |
| P0 [UNKNOWN] | ANS and internal speaker protection | Obtain per-build queue and completion evidence using read-only media. Obtain per-board calibrated amp feedback and a verified mute-on-loss path |
| P0 [UNKNOWN] | Amplifier limits per board | Coil resistance, thermal constants, excursion and temperature limits, sense scaling and mute latency from a permitted source or measurement. Internal speakers stay muted on every board until then |
| P1 [PROVISIONAL] | Dual-die T6050 AIC3 | Apple describes M5-Pro and M5-Max as two-die packages too, so read the die fields on each tier. Record event resource, die number and delivery of a known interrupt on each die. Verify masking one leaves the other deliverable |
| P1 [PROVISIONAL] | T8152 first boot | Correlate board ID, MIDR part, handoff, CPU start block, mailbox layout, serial transport, interrupt controller and timer. Save evidence by stage and firmware build |
| P1 [PROVISIONAL] | AGX3C / AGX3D, 27.2 and 27.3+ | Cross-check chip ID, die count and firmware build; capture queue creation, completion, timestamp and recovery for one bounded render |
| P1 [UNKNOWN] | CLPC and dark wake | Trace requests, acknowledgements and effective clocks per P/M/E and GPU domain. Compare a dark wake with a full display wake |
| P1 [PROVISIONAL] | USB-C port controller | Read Mode, Status, Power and Data status on an idle port and with known USB and DisplayPort attachments in both orientations. Bits must match TI's published layout before a driver uses them |
| P1 [UNKNOWN] | ATC PHY and dpxbar | Lane mode, orientation, DisplayPort clock, swing and pre-emphasis fields per PHY version. Accept after one link trains in both orientations and detaches cleanly |
| P1 [UNKNOWN] | Thunderbolt host interface | Window layout, interrupt map, reset bits and the RTKit start sequence of one `acio` instance. Accept after a read-only capability check and one enumerated device |
| P1 [UNKNOWN] | Laptop panel, brightness and VRR | Internal DCP endpoint map, the owner and units of brightness, and the accepted refresh range. OLED boards also need the owner of panel compensation and luminance limiting |
| P1 [UNKNOWN] | DockChannel input | FIFO data and count offsets, interrupts, packet header and checksum. Accept after descriptors parse and one key and one contact decode |
| P1 [UNKNOWN] | M4 and later audio block | No MCA node appears in the extracts for M4, M5 or M6. Identify the serial audio block and its DMA client |
| P1 [UNKNOWN] | ISP command interface | Node, streams, firmware interface and calibration path on a laptop. Indicator behaviour comes before the first frame |
| P1 [UNKNOWN] | Broadcom WLAN function | Core enumeration, shared-memory record, ring and doorbell layout for BCM4388 |
| P1 [UNKNOWN] | Apple N1 | Identify endpoint, firmware/calibration source, DMA and reset sequence. Verify Wi-Fi and Thread independently |
| P1 [UNKNOWN] | SEP and Touch ID | One public project reports Touch ID on an M5 Air and none on M4, without a service description. Identify public service discovery and authorised biometric interface. Match transport/version on built-in and external sensors |
| P2 [UNKNOWN] | GPU Neural Accelerators | Distinguish a GPU per-core matrix operation from ANE execution. Record instruction or firmware capability, completion and a correctness vector |
| P2 [UNKNOWN] | ProRes on base T8132 | Apple lists the engine; the media card found no node. List every media-class node in a fresh tree |
| P2 [UNKNOWN] | T6034, T6032 and A12Z GPU mapping | Need explicit variant-to-SoC binding. T6034's own compatible and T6032's dual-die identity preclude assigning a neighbouring profile by name |
| P2 [UNKNOWN] | Modern panel geometry and video | Need active mode timing, usable cutout geometry, hardware decode and HDR evidence for the actual panel and firmware |

[DT-VERIFIED] T6030 and T6031 already name AIC3 compatibles. That resolves controller family for these nodes. Multi-die routing still needs evidence. [COMMUNITY-RE] The external display count of the M6 iMac is settled at two. [Interrupt map](aic-and-timers.md) · [Update procedure](../UPDATE-WORKFLOW.md)

## Open Unknowns & Active RE Frontier

Keep completed observations in the relevant specification and its revision log. [UNKNOWN] Future M6 Pro/Max or M7 product IDs, board codes and GPU variants require an identifiable public source before entering the catalog.

## Revision Log

- 2026-12-24 · r2 · Added USB-C, Thunderbolt, panel, input, audio, camera, wireless and ProRes gaps with acceptance evidence, and closed the M6 iMac display count.
- 2026-12-06 · r1 · Opened board- and firmware-scoped acceptance criteria for unresolved interfaces.
