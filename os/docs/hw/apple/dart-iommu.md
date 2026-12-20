---
doc_id: apple.dart-iommu
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# DART translation, SART filters and DMA bounds

[DT-VERIFIED] Match the individual IOMMU node and the consuming device's stream IDs. Several DARTs may belong to one device. The chip summary is a default for bring-up. [Per-instance map](mmio-bases.md)

[COMMUNITY-RE] Register and PTE facts below come from Apple DART, io-pgtable-dart and Apple SART definitions in Linux `2800868f6322`. Use 16 KiB-aligned pages on the covered Macs. T8020 encodes 36-bit output addresses. T6000 supports 42-bit output with the older controller register layout. T8110 supports a four-level mode and exposes its actual PA/VA widths at PARAMS3. Check for the expected 42-bit profile before allocating a large aperture.

| Operation | T8020 / T6000 | T8110 |
|---|---|---|
| Parameters | 0x00 page shift [27:24], 0x04 bypass capability bit 0 | Also 0x08 PA [29:24], VA [21:16]. 0x0c SID count [8:0] |
| Stream enable | 0xfc bitmap | 0xc00 enable, 0xc20 disable, bitmaps in 32-stream banks |
| TCR per SID | 0x100 + 4s. Translation bit 7, DART/DAPF bypass bits 8/12 | 0x1000 + 4s. Translation bit 0, DART/DAPF bypass 1/2, four-level bit 3 |
| TTBR | 0x200 + 16s + 4i, four slots. Valid bit 31, PA shifted right 12. USB4 layout can start at 0x400 | 0x1400 + 4s, one root. Valid bit 0, page number from PA shifted right 14 starts at bit 2 |
| Flush | SID select 0x34, command 0x20 bit 20. Busy bit 2 | TLB command 0x80. Operation [10:8] 1 flush SID or 0 flush all, SID [7:0], busy bit 31 |
| Fault | 0x40 status, valid bit 31, SID [27:24], address 0x50/0x54 low/high | 0x100 status, SID [27:20], valid bit 31, address 0x170/0x174 |

## Translation descriptors

| Field | T8020 leaf | T6000 / T8110 leaf |
|---|---|---|
| Valid | bit 0 | bit 0 |
| Output frame | PA in [35:12], aligned to granule | PA shifted right four into [37:10] |
| Restrictions | No-read bit 8, no-write bit 7, subpage-disable bit 1 | No-read bit 3, no-write bit 2, no-cache bit 1 |
| Subpage range | Start [63:52], inclusive end [51:40] | Same interval encoding. 0 through 0xfff covers all 4-byte units of a 16 KiB page |

A table holds 2,048 eight-byte descriptors. Use the hardware VA width to choose the level count and root slot. Check aligned interval endpoints and stream ownership before mapping. Write lower-level tables first and publish them to the device before making their parent valid. Install TTBR, set translation mode, invalidate the selected stream, wait for busy to clear and only then allow traffic. On unmap, quiesce DMA, clear the leaf, publish and invalidate, then release the page after completion. A failed flush leaves the backing storage pinned. Record fault status and address before acknowledgement.

## SART and DAPF

SART grants physical windows to storage firmware. It has 16 slots and 4 KiB address and size units. Preserve any pre-existing firmware slots.

| Version | Word at 4i | Base at 0x40 + 4i | Size |
|---|---|---|---|
| v2 | Flags [31:24] (allow 0xff), size [23:0] | PA >> 12 | Low 24 bits of configuration |
| v3 | Access flags (allow 0xff) | PA >> 12 | 0x80 + 4i, size [29:0] |

Reject overflows, misalignment and regions larger than the available fields. Program base and size before granting access, revoke access before releasing the memory. DAPF constrains the bus master to authorised ranges. Intersect requests with the actual grant; keep the channel idle if the request crosses a boundary. Never enable broad bypass to recover from a translation fault. [Storage contract](ans2-nvme.md)

## Open Unknowns & Active RE Frontier

[UNKNOWN] Obtain variant-specific DAPF register tuples, stream assignments and subpage fault traces on newer SoCs. Preserve bootloader-protected TCR/TTBR slots until the handoff identifies their owner.

## Revision Log

- 2026-12-06 · r1 · Distinguished controller layout, translated address width and storage DMA filters.
