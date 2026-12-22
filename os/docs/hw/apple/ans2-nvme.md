---
doc_id: apple.ans2-nvme
platform: apple
last_verified: 2026-12-21
revision: 2
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# ANS storage queues and partition protection

[DT-VERIFIED] Select the controller using the complete compatible list. T8103 identifies ANS2 at 0x27bcc0000. T6030 supplies an ANS3-specific name plus an ANS2 fallback. T8132's 0x40000 is bus-relative. Preserve the boot firmware's RTKit and SART resources. [Address map](mmio-bases.md) · [DMA filters](dart-iommu.md)

## Classic T8103 linear submission

[COMMUNITY-RE] The following offsets are in the NVMe controller resource unless stated otherwise. The reference baseline is Linux `2800868f6322`, nvme/host/apple. Recheck the programming profile for other compatibles.

| Offset | Access |
|---|---|
| Coprocessor resource +0x44 | CPU control RUN bit 4 if cold start is required |
| 0x1300 | Boot status. Ready signature 0xde71ce55 |
| 0x24908 | Linear SQ control bit 0 enables tagged submission |
| 0x2490c, 0x24910 | Submit admin or I/O command by writing its tag |
| 0x1004, 0x100c | Admin and I/O CQ head doorbells |
| 0x28100, 0x28108, 0x28110 | NVMMU TCB count, admin TCB array base, I/O TCB array base |
| 0x28118, 0x28120 | Invalidate completed TCB by index, inspect invalidation status |
| 0x1210 | T8103 pending command configuration. The T8132 profile uses this address for I/O queue sizing |

A standard NVMe command is 64 bytes. Classic ANS uses the tag as the linear SQ slot and pairs it with a **128-byte** translation control block (TCB). Byte 0 is an opcode field (zero on the reference path), byte 1 carries DMA direction (bit 0 from device, bit 1 to device), byte 2 is the tag, bytes 4–5 mirror the command length field. PRP1 and PRP2 are little-endian 64-bit fields at 0x18/0x20. Initialise reserved storage for the selected ABI. The TCB ring and CQ have independent lifetimes.

1. Establish firmware DMA grants for only the required buffers, negotiate RTKit, verify boot status and the supported NVMe page size. Keep firmware-owned filter entries.
2. Allocate and publish DMA-visible queues and zeroed TCB arrays. Configure admin registers, NVMMU count/bases and linear mode. Identify the controller and namespace and validate LBA format before any filesystem reads.
3. Reserve a free tag, construct PRPs and a bounded TCB from the same buffer, publish the command and TCB, order the writes, then ring the selected SQ doorbell with that tag.
4. Read CQ phase and status with DMA ordering. Match the completion to the outstanding tag. Invalidate the NVMMU entry and confirm status, advance the CQ head, then release the tag and its mapping. Serialise the completion/reuse boundary. If reset or invalidation fails, keep pages pinned until DMA has stopped.

## Commands in flight and completion interrupt

A linear submission queue has no order. The entry, the TCB and the doorbell value are all the tag, so any free tag may be rung next, and completions name their tag in any order. A tag is free again only after its completion was taken, its TCB zeroed and its invalidation confirmed. The CQ head doorbell may cover several completions at once, each of which was retired first.

- `NVMMU_TCB_INVAL` takes a tag and no queue. The two TCB arrays share the tag numbers, so MakepadOS never has admin and I/O commands in flight together.
- ANS3 reports the invalidation in packed words from 0x29120, five bits per tag and four tags per word; bits 0–3 of a tag's field are zero when its TCB is retired.
- Identify on the T8132 reports `mdts=8` with 4 KiB pages (1 MiB per command). [DT-VERIFIED] Its device tree lists 64 queue entries.
- [DT-VERIFIED] `/arm-io/ans` lists the block's interrupts. `nvme-interrupt-idx` is the index of the NVMe completion line among them; the others belong to the coprocessor's mailbox.
- [UNKNOWN] Whether the line follows the I/O CQ when Create I/O CQ sets IEN with vector 0. The driver asks for it, creates the CQ without IEN if that is refused, and relies on the interrupt only after one arrived. Until then waits are timed.

## Mandatory APFS and macOS write protection

MakepadOS starts each namespace **read-only**. Read and verify GPT header/entry bounds and checksums, reconcile backup metadata, validate the namespace capacity and identify an explicitly owned MakepadOS store partition. Unrecognised, overlapping or ambiguous extents leave the namespace read-only. Expose a partition-relative writer with checked conversions for LBA, block size, length and end-exclusive LBA. A request straddling a boundary fails as a whole before DMA descriptors or doorbells are written.

APFS, recovery, iBoot system containers, EFI, GPT headers and backup tables remain protected. The same ownership check covers write-zeroes and deallocate/TRIM. Disable namespace-wide format, sanitize and raw admin passthrough in the store interface. Revalidate ownership after a namespace or media change. Exercise first/last owned block, one-block overrun, integer wrap, wrong namespace and corrupt GPT against an offline image.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Establish per-build ANS3/T8132 queue setup, reset fencing and vendor firmware lifetime on 27.3. The NVMe command format alone cannot determine a safe replacement for the classic tag doorbell.

## Revision Log

- 2026-12-21 · r2 · Recorded the rules for several tags in flight, the invalidation's shared tag space and the completion interrupt's index.
- 2026-12-06 · r1 · Recorded separate controller resources, linear tag lifetime and the mandatory partition boundary.
