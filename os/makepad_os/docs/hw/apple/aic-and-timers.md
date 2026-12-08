---
doc_id: apple.aic-and-timers
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# AIC interrupts, fast IPIs and architectural timers

[DT-VERIFIED] T8103 exposes `apple,aic`; T600x/T8112/T602x expose `apple,aic2`. T8122, **T6030 and T6031**, T8132, T8140/T8142, T6050 and T8152 have explicit AIC3 nodes. The v2 prediction for all T603x conflicts with the T6030/T6031 DTSI evidence. T6040/T6041 extracts omit the controller. Check inherited resources in the complete tree. [Addresses and compatibles](mmio-bases.md)

## Register layout

[COMMUNITY-RE] Values follow the AIC register definitions in Linux `2800868f6322`, irqchip/irq-apple-aic. Offsets are bytes. Map both DT resources on v2/v3.

| Layout | Offset | Fields |
|---|---|---|
| v1 INFO, CONFIG | 0x0004, 0x0010 | INFO [15:0] implemented IRQ lines |
| v1 WHOAMI, EVENT | 0x2000, 0x2004 | Reading EVENT acknowledges the event. [31:24] die, [23:16] type, [15:0] number |
| v1 IPI send/ack, mask set/clear | 0x2008/0x200c, 0x2024/0x2028 | Legacy IPI event type 4, self/other are distinct |
| v1 IRQ target | 0x3000 + 4n | CPU mask for line n. Capacity 1024 lines |
| v1 soft set/clear, mask set/clear, hardware state | 0x4000, 0x4080, 0x4100, 0x4180, 0x4200 | Bank word 4 × floor(n/32), bit n mod 32 |
| v2/v3 VERSION, INFO1, INFO3 | 0x0, 0x4, 0xc | INFO1 [15:0] active IRQs, [27:24] last die. INFO3 [15:0] capacity, [27:24] die capacity |
| v2/v3 RESET, CONFIG | 0x10, 0x14 | RESET bit 0. CONFIG bit 0 enables controller |
| v2/v3 interrupt configuration | 0x2000 / 0x10000 | Four bytes per capacity slot. Target [3:0], delay index [7:5] |
| v2/v3 EVENT | Second reg resource, offset zero | Decode die, type, number. IRQ type 1 |

[DT-VERIFIED] For example, t8140.dtsi gives T8140 a 0x1cc000-byte core range at 0x301000000 and a 0x4000-byte event range at 0x301040000. T8132 has the same two extents at 0x381000000 and 0x381040000. Use the named resources even when their address ranges overlap.

Let N be the supported bank capacity in INFO3, divisible by 32, and W = 4 × N/32. A die starts with 4N bytes of IRQ configuration followed by five W-byte arrays, in order soft-set, soft-clear, mask-set, mask-clear, hardware state. The next die starts 4N + 5W bytes later. Check these extents against `reg` before indexing. An IRQ number alone cannot identify a multi-die source.

## Interrupt service

Mask a level source during initialisation, clear its peripheral cause and install the handler before unmasking. For an IRQ event, validate the die and line, service the peripheral, order its acknowledgements, then unmask the IRQ. Reading an event speculatively can consume it.

The ARM physical and virtual timers signal FIQ separately from the external IRQ event bank. Inspect CNTP_CTL_EL0 or CNTV_CTL_EL0 on entry. ENABLE is bit 0, IMASK bit 1 and ISTATUS bit 2. Mask the firing timer in its handler before dispatch. An expired compare is level-sensitive and can immediately re-enter the handler until a future CVAL is installed or the timer is disabled. Publish the next deadline, synchronise and unmask. Check Fast IPI status independently on the same vector.

| Fast IPI register | Encoding | Operation |
|---|---|---|
| Local request | S3_5_C15_C0_0 | Target CPU [7:0] within the local cluster |
| Global request | S3_5_C15_C0_1 | CPU [7:0], cluster [23:16], type [29:28] |
| Status | S3_5_C15_C1_1 | Pending bit 0, acknowledge the observed IPI |

Publish mailbox data before issuing an IPI. Resolve cluster and core identifiers from CPU topology.

## Open Unknowns & Active RE Frontier

[PROVISIONAL] T6050 Ultra needs a per-die event trace and a mask/unmask check on each die. [UNKNOWN] Confirm the reachable fast-IPI registers under the aura handoff and the complete T604x resource tuples.

## Revision Log

- 2026-12-06 · r1 · Bound AIC register families to DT evidence and documented FIQ source acknowledgement.
