---
doc_id: apple.index
platform: apple
last_verified: 2026-12-24
revision: 3
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Apple Silicon hardware library

Identify the board and SoC before selecting a driver. The catalogs include the developer transition kit as a historical identity. M5-Pro, Max and Ultra share T6050, so a SoC match alone cannot select a GPU backend or a die topology.

| Family | Example SoC | IRQ / DMA family | GPU programming profile |
|---|---|---|---|
| M1 | T8103, T600x | AIC1/2, T8020/T6000 DART | G13, AGX2 |
| M2 | T8112, T602x | AIC2, T8110-class DART | G14, AGX2 |
| M3 | T8122, T603x | AIC3 nodes on T8122/T6030/T6031 | G15, AGX3B |
| M4 | T8132, T6040/T6041 | AIC3 family, probe individual DT resources | G16, selected G17P runtime profiles |
| MacBook Neo | T8140 | AIC3, A18 Pro | G17P, AGX3B / HAL 200 |
| M5 | T8142, T6050 | AIC3, one or two dies | G17G/S/C/D, AGX3C / HAL 300 |
| M6 | T8152 | Early AIC3 binding | G18G, AGX3D [PROVISIONAL] |

## Driver index

| Consumer | Specification and binding decision |
|---|---|
| Loader and early kernel | [M4 USB-C recovery and EL2 handoff](usb-c-and-el2.md) · [Boot and memory](boot-and-memory.md) · [Interrupts and timers](aic-and-timers.md) · [Power and watchdog](pmgr-wdt-clpc.md) |
| DMA manager | [DART, SART and DAPF](dart-iommu.md) |
| Coprocessor clients | [Mailboxes and RTKit](rtkit-mailbox.md) · [SMC services](smc.md) |
| Block store | [ANS2 queues and partition safety](ans2-nvme.md) |
| Window system, scanout and rendering | [Framebuffer, DCP and AGX](display-dcp-and-agx.md) |
| Console, input, audio, external ports and accelerators | [I/O buses and peripherals](io-buses-and-peripherals.md) |
| Coverage and open interfaces, M1 to M6 | [Hardware paper](../../../../docs/hw-specs/apple-m1-m6-hardware-paper.md) |
| Board matching | [SoC and board matrix](soc-matrix.md) · [MMIO address maps](mmio-bases.md) |

## Catalog semantics

[Chips](catalog/chips.toml) and [boards](catalog/boards.toml) retain distinct product IDs. [GPUs](catalog/gpus.toml) identify Mesa profiles. The [address catalog](catalog/mmio_map.toml) retains DTSI basenames and fallback order. [Features](catalog/features.toml) specify test applicability and intended MakepadOS ownership.

A chip row also records published memory bandwidth in decimal GB/s, media engines and display-engine counts where the source identifies them. A Boolean media value confirms presence. An integer counts engines. Board rows carry their own port combinations, memory options, panel characteristics and fitted camera. Battery capacity is in mWh and panel diagonal is in tenths of an inch. Optional values are omitted where unreported. The T6051 and T6052 strings are site aliases for products whose hardware identity in this baseline is T6050. Match the live tree to the canonical `soc` field.

[DT-VERIFIED] applies to a concrete property in the named tree. [COMMUNITY-RE] includes facts distilled from the public register definitions in the Linux baseline `2800868f6322`. Catalog source locators such as `adt:VERSION/board.txt`, `dt:FILE` and `mesa:FILE` identify public facts recorded in the supplied Aurora hardware snapshot. [PROVISIONAL] boot models describe the intended handoff. A feature row alone cannot qualify a driver for [VERIFIED-HW].

## Open Unknowns & Active RE Frontier

The [frontier tracker](open-gaps.md) lists the evidence needed for new firmware, late silicon and power transitions. [UNKNOWN] also covers missing variant mappings and unreported board specifications.

## Revision Log

- 2026-12-06 · r1 · Indexed all Apple driver contracts and machine-readable catalogs.
- 2026-12-24 · r3 · Linked the M1 to M6 hardware paper.
- 2026-12-12 · r2 · Linked the verified T8132 Stage-1 and USB-C recovery path.
