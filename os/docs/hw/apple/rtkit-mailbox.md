---
doc_id: apple.rtkit-mailbox
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# ASC mailboxes and RTKit management

[COMMUNITY-RE] RTKit messages carry a 64-bit payload and a routing word with 32 significant low bits. The classic mailbox accesses **both** FIFO registers with 64-bit accesses. A route field width alone does not establish the MMIO access width. Linux `2800868f6322`, soc/apple/mailbox and rtkit, provides the classic register and protocol baseline.

| Application processor access | ASCv4 | M3 mailbox |
|---|---|---|
| A2I control | 0x110 | 0x50 |
| TX payload, routing/commit | 0x800, 0x808 | 0x60, 0x68 |
| I2A control | 0x114 | 0x80 |
| RX payload, routing/pop | 0x830, 0x838 | 0xa0, 0xa8 |
| Full / empty | Control bits 16 / 17 | Same |
| IRQ enable / acknowledge | Use the DT interrupt resources | 0x48 / 0x4c. Bits 0–3 select A2I empty, A2I nonempty, I2A empty, I2A nonempty |

Serialise the two TX writes. Check full, write payload, then routing. On RX, check nonempty, read payload, then routing. Drain before acknowledging a level interrupt. Keep endpoint routing and FIFO pointers separate. [DT-VERIFIED] T8152 has `apple,t8152-smc-mailbox` and an MTP mailbox with that fallback. [UNKNOWN] Its split 64/32-bit FIFO access semantics, IRQ offsets and masks require an independent trace. Match that binding before selecting a backend. The “M3 mailbox” name describes a mailbox IP family.

## Management endpoint 0

| Message type in [59:52] | Relevant fields | Action |
|---|---|---|
| 1 HELLO, 2 HELLO_ACK | Minimum [15:0], maximum [31:16] | Choose a version in the intersection and acknowledge the selected range |
| 8 EP_MAP and reply | Bitmap [31:0], base [34:32], last bit 51 | Endpoint = 32 × base + bit. Acknowledge each fragment and handle final flag |
| 5 STARTEP | Endpoint [39:32], start flag bit 1 | Start only an advertised endpoint with an installed receiver |
| 6/7 IOP_PWR request/ack | State [15:0] | Record actual coprocessor state and outstanding request |
| 0xb AP_PWR request/ack | State [15:0] | Synchronise host state separately from IOP state |

Linux baseline admits versions 11–12. Version 10 is a MakepadOS compatibility target [PROVISIONAL]. Treat an empty version intersection as an unsupported firmware. Negotiate HELLO, collect endpoint maps, start required system endpoints, complete power acknowledgements, then dispatch client traffic. Power and map traffic can interleave. Known states include on 0x20, idle 0x201, quiesced 0x10 and sleep 1.

| Endpoint | Service and ownership |
|---|---|
| 1 CRASHLOG | Firmware writes a shared record. On crash, stop client DMA and copy the bounded record before releasing buffers |
| 2 SYSLOG | Init type 8 describes entries, type 5 reports a record. Bound each read by the granted buffer |
| 3 DEBUG, 4 IOREPORT | Discover through EP_MAP and reserve independent state for each endpoint |
| 8 OSLOG | Uses a distinct request layout. Type [63:56], byte size [55:36], IOVA page number [35:0] |

Normal buffer requests use type 1, size in 4 KiB units [51:44] and IOVA [43:0]. Resolve firmware-provided windows against reserved resources. For host allocations, pin and map the requested span for this endpoint and SID before replying. Retain it through the final acknowledgement or quiesced reset. A 4 KiB wire unit is independent of the DART granule. [DART and SART](dart-iommu.md)

## Open Unknowns & Active RE Frontier

[UNKNOWN] Capture v10 negotiation, SMC FIFO transaction widths and a complete suspend/restart trace on 27.3. Never apply the classic register table solely from a similar mailbox name.

## Revision Log

- 2026-12-06 · r1 · Recorded the two classic mailbox layouts, management messages and buffer lifetime rules.
