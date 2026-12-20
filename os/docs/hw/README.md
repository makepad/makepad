---
doc_id: library.index
platform: library
last_verified: 2026-12-12
revision: 3
confidence: COMMUNITY-RE
upstream_baseline: "MakepadOS hardware library, 2026-12-06"
applies_to: "Apple Silicon, Rigol DHO900, AMD GPUs / Embedded APUs, Intel GPUs / SoCs and USB peripherals"
---

# MakepadOS hardware library

Start with the board identity, follow its bus to the device, then select the protocol revision. A compatible can establish that a node exists. Writes also require its translated address, register extent, ownership and a matching protocol.

| Platform | Entry point | Canonical data |
|---|---|---|
| Apple Silicon Macs and transition kit | [Driver index](apple/README.md) | [SoCs and boards](apple/soc-matrix.md) · [Device Tree address maps](apple/mmio-bases.md) |
| Rigol DHO924S | [Boot and instrument safety](dho900/README.md) | [Rockchip host](dho900/rk3399-soc-io-map.md) · [Acquisition and panel](dho900/dho900-fpga-instrument-map.md) |
| AMD GPUs and Ryzen Embedded APUs | [Driver index](amd/README.md) | [PCI IDs](amd/catalog/pci_ids.toml) · [SoC catalog](amd/catalog/socs.toml) · [IP versions](amd/catalog/ip_versions.toml) |
| Intel GPUs and Core / Arc platforms | [Driver index](intel/README.md) | [PCI IDs](intel/catalog/pci_ids.toml) · [SoC catalog](intel/catalog/socs.toml) · [IP versions](intel/catalog/ip_versions.toml) |
| USB wheels | [Fanatec CSL DD](usb/fanatec-csl-dd.md) | HID input reports, GIP identification and actuation limits |
| Maintenance | [Update workflow](UPDATE-WORKFLOW.md) | [Apple RE questions](apple/open-gaps.md) |

## Evidence and licensing

Original specifications, tables and tooling are licensed under **MIT OR Apache-2.0**. Record externally observable facts such as offsets, field widths, DT identifiers, message boundaries and measured state transitions. Express the interpretation independently. Keep external implementations, excerpts, firmware, register traces containing user data and copied descriptions outside the library. Identify a public source by document, revision, board and subsystem. Omit people, machine identities, storage identifiers, environment paths and network configuration.

| Tag | Minimum evidence for the claim |
|---|---|
| [VERIFIED-HW] | A physical MakepadOS observation or an identifiable hardware dump establishes the specific value or transition. Record board, configuration and observed result. |
| [DT-VERIFIED] | A named public DTS, DTSI or Apple Device Tree (ADT) shows the property. Its interpretation is limited to that node and tree. |
| [COMMUNITY-RE] | A public reverse-engineering reference establishes the protocol or register semantics. Public Apple Silicon hardware documentation and clean-room probing baselines. |
| [PROVISIONAL] | A concrete observation or design hypothesis awaits confirmation across a named hardware or firmware boundary. |
| [UNKNOWN] | Evidence is absent or conflicting. State which measurement or record would settle it. |

## Citing and updating a spec

Give the stable `doc_id`, revision, section and board/compatible at the driver boundary. For example, an RK3399 link-training test can cite `dho900.rk3399-soc-io-map r1, PCIe and DMA` and assert the two-bit link-state predicate. A multi-chip driver should cite the catalog key as well. A mock validates agreement with the documented transaction. Reserve hardware verification for an observation on the device.

Every Markdown file starts with a delimited frontmatter block containing `doc_id`, `platform`, `last_verified`, integer `revision`, `confidence`, `upstream_baseline` and `applies_to`. The date records when the stated evidence was checked. Inline tags narrow claims inside a mixed-confidence document. The last two sections are **Open Unknowns & Active RE Frontier** and **Revision Log**. Append a dated entry for every substantive change.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Per-board validation coverage varies. Each platform lists the evidence still needed to promote its claims.

## Revision Log

- 2026-12-06 · r1 · Established the licensing, citation and evidence contract.
- 2026-12-06 · r2 · Linked the Intel Gen12 / Xe-HPG / Xe-LPG / Xe2 GPU and SoC hardware library.
- 2026-12-12 · r3 · Added the USB wheel protocol reference.
