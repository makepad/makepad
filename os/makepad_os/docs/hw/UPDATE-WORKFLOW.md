---
doc_id: library.update-workflow
platform: library
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "MakepadOS hardware library, 2026-12-06"
applies_to: "Apple Silicon and DHO900"
---

# Updating a hardware baseline

Use an offline copy of the public facts and keep the previous catalog snapshot for comparison. Record the upstream revision if available, firmware build, board code and relevant node path. Preserve the observed integer, units and order of compatible fallbacks. Remove identifying fields before preparing a change.

## Catalog edits

1. **New SoC.** Add a chip row with a stable ID. A new marketing name may share an existing SoC. Check `arm-io`, die count and sold core configurations independently. Keep middle cores in `m_cores`. Add its GPU identity first if known. An unresolved link uses `gpu_gen = "unknown"` plus a concrete `gpu_mapping_note`. Record the unresolved field in [open gaps](apple/open-gaps.md). For an M6 Pro/Max or M7, wait for a board-specific record before assigning an address or copying an earlier boot model.
2. **Board.** Add the lowercase J/K code, exact SoC and chip ID, then its public model reference. Record panel modes, external routes and ADT dump versions. A desktop with no panel uses `"none"`, zero Hz and false panel flags. Use `"unknown"` for an unreported value. Update scoped feature board lists. Unscoped features have an empty list and `applies_to_all = true`.
3. **GPU.** Add the exact variant, ISA and backend. Keep the hardware identity distinct from an alternate HAL profile. List admitted firmware ABIs as strings. Capability booleans describe the cataloged exposure. Leave an uncharacterised capability unknown.
4. **Firmware.** For a new 27.3 or later stub, record its ADT version on the board. Change a GPU ABI only when the matching GPU backend or a successful submission corroborates it. Check RTKit negotiation, DCP handoff, ANS queue layout and sleep/wake separately. Record the earlier working build alongside a regression.
5. **Status.** The feature table describes MakepadOS progress. `planned` names proposed work, `blocked-re` needs a specified hardware fact, `in-progress` needs an identifiable implementation and `implemented` needs validation for the stated scope. `unassigned` is a valid owner until a crate exists.

## Ingest, diff and render

From the repository root, run the standalone tool with Cargo. For example:

```sh
cargo run --offline --manifest-path os/makepad_os/tools/hw_docs/Cargo.toml -- check os/makepad_os/docs/hw
```

With the built `hw-docs` binary on the command path:

```sh
hw-docs ingest-dtsi updated-bases.txt os/makepad_os/docs/hw/apple/catalog/mmio_map.toml
hw-docs diff-catalog previous-catalog os/makepad_os/docs/hw/apple/catalog
hw-docs render-matrix os/makepad_os/docs/hw
hw-docs render-matrix os/makepad_os/docs/hw --boards
hw-docs render-matrix os/makepad_os/docs/hw --mmio-detail
hw-docs stats os/makepad_os/docs/hw
hw-docs check os/makepad_os/docs/hw
```

An extract section starts with `## t8152.dtsi`. Each subsequent row contains a hex unit address, a node name with unit address, and zero or more quoted compatible strings separated by commas. Space after `0x` is accepted. Repeat the full section when names repeat under different parents. `occurrence` distinguishes subsequent appearances of a node name in a source file. Resolve the parent from the full tree before using the address.

Ingest writes proposed stanzas to stdout. Add new identities and **replace** changed stanzas. Review deletions against a complete extract before removing rows. Ingesting the same extract again should print nothing. Diff two complete catalog directories and review old and new values. Paste the Chips and GPUs tables into the SoC matrix and the core-address table into the MMIO guide. Use the two section options to regenerate the complete board and per-SoC address tables. The repository test compares all four rendered sections to the published Markdown.

## Evidence review and landing gate

Promote an individual claim through [UNKNOWN], [PROVISIONAL], [COMMUNITY-RE], [DT-VERIFIED] and [VERIFIED-HW] when the respective evidence exists. For MMIO, a DT tuple supports address and compatibility. Evidence for access width, side effects or readiness must address those properties separately. On a contradiction keep both observations with their scope, demote the disputed inference and name the resolving test. Increment the revision, update the date and baseline, and append the diff and evidence to the revision log. **Every documentation PR must pass `hw-docs check os/makepad_os/docs/hw` before landing.**

## Open Unknowns & Active RE Frontier

[UNKNOWN] Extracts without parent paths can preserve repeated offsets but cannot identify which power domain owns each one. Include full paths in the next public baseline.

## Revision Log

- 2026-12-06 · r1 · Defined the offline catalog update and review gate.
