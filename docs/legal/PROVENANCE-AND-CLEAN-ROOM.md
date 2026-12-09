# Engineering Provenance and Clean-Room Interoperability Policy

> **Notice:** This document is an internal engineering compliance policy for Makepad contributors and AI coding agents. It is not legal advice and remains subject to review by qualified legal counsel before formal release or licensing audits.

## 1. License and Compatibility Target

Makepad is dual-licensed under **`MIT OR Apache-2.0`**. Every crate, driver, kernel component, browser subsystem, and documentation specification in this repository must remain fully compatible with `MIT OR Apache-2.0`:

- **No copyleft contamination:** No GPL, LGPL, AGPL, MPL-incompatible, or proprietary third-party code may be copied, adapted, or translated line-by-line into the repository.
- **No external dependency imports via PRs or bulk dumps:** Contributors never commit third-party source snapshots, upstream conformance suites, SDK trees, or vendor drops (see [AGENTS.md](../../AGENTS.md)).
- **Informational notices only where optional external artifacts exist:** Any mention of third-party copyleft weights or optional user-downloaded data sets (for example, audio model metadata or synth patch installers) must clearly mark them as external, non-bundled, and excluded from commercial or binary distribution.

---

## 2. Permitted Sources of Hardware and Protocol Knowledge

When implementing bare-metal OS drivers (`os/makepad_os/`), GPU backends, browser engines (`libs/web/`), or JIT runtimes (`libs/relax/`), engineers and agents may rely **only** on the following sources:

1. **Official Vendor Documentation and Open Standards**
   - Vendor Technical Reference Manuals (TRMs), Programmer's Reference Manuals (PRMs), datasheets, and published errata (for example, ARM Architecture Reference Manual, PSCI, GICv3, Rockchip RK3399 TRM, Xilinx PG195 XDMA, LMX2582 datasheet, FocalTech FT5422 register specs).
   - Open standards and specifications (PCIe, USB/xHCI/DWC3/CDC, MIPI DSI, HDMI/E-DDC, I2C, SPI, IEEE 802.11/802.3, W3C, WHATWG, Khronos, ECMA-262, WebAssembly).
2. **Live Hardware Probing on Lawfully Owned Physical Devices**
   - Direct observation and hardware telemetry gathered from physical hardware owned or lawfully controlled by the developer (UART/USB serial logs, MMIO register readbacks, DMA status probes, PCIe configuration space dumps, and timing measurements).
3. **Unprotectable Hardware and Interoperability Facts Only**
   - Strictly factual interface parameters required for silicon or firmware interoperability: MMIO base addresses, register offsets, bitfield positions and masks, clock/PLL divider formulas, wire opcodes, descriptor layouts, and hardware-dictated struct fields.
   - Under copyright interoperability principles (merger doctrine / *scenes a faire*, EU Directive 2009/24/EC Art. 6 & Art. 8, US *Sega v. Accolade*, *Sony v. Connectix*, and DMCA §1201(f)), these unprotectable facts and independently authored interoperability implementations are distinct from expressive third-party source code.

---

## 3. Strictly Prohibited Practices

Contributors and AI coding agents must **never**:

- **Copy, adapt, or translate copyleft or proprietary source code:** Never perform line-by-line or structural translations of GPL/LGPL/AGPL or proprietary drivers, comments, creative helper abstractions, or non-trivial lookup tables not dictated by hardware.
- **Bundle or redistribute vendor firmware or proprietary assets:** Never commit, package, or redistribute vendor firmware blobs, kernelcaches, Apple Device Trees (ADTs), vendor Devicetree blobs (DTBs), FPGA bitstreams, bootloaders, BootROM dumps, microcode, or proprietary fonts/assets. Users supply or retain firmware strictly on their own lawfully owned hardware.
- **Defeat Secure Boot, DRM, or technological protection measures (TPMs):**
  - On **Apple Silicon**, MakepadOS boots only through Apple's documented One True Recovery (`1TR`) workflow using `kmutil configure-boot` and `bputil` with explicit owner authorization on the physical Mac.
  - On **Rigol DHO800/DHO900**, dual-boot installation preserves the stock `KRNL` boot partition, `uboot`, `trust`, `parameter`, `backup`, and `rigol` calibration intact, enforces a SHA-256 backup check before writing `recovery`, and provides automatic 3-strike (`max_strikes=3`) rollback to stock firmware.
- **Commit upstream conformance suites, raw firmware binaries, or raw disassemblies:** Upstream test suites (such as `local/conformance/`), raw firmware extracts, and raw disassemblies belong strictly in ephemeral or `local/` directories excluded from git, never in tracked commits.

---

## 4. Two-Stage Clean-Room Workflow (Human & AI-Agent Separation)

To maintain a clear evidentiary boundary between hardware analysis and clean-room Rust implementation, bring-up of non-trivial hardware interfaces and complex protocol targets follows a two-stage separation:

### Stage A — Analysis and Factual Specification

- **Permitted inputs:** Official datasheets/TRMs, open standards, lawfully owned device probe telemetry, and public `[COMMUNITY-RE]` interface references.
- **Required output:** A strictly factual hardware interface specification committed under [`docs/hw-specs/`](../hw-specs/README.md) (and, for structured machine-readable catalogs, [`os/makepad_os/docs/hw/`](../../os/makepad_os/docs/hw/README.md)).
- **Output constraints:**
  - Contains **only** register maps, bit definitions, bus protocols, state-transition invariants, timing constraints, and safety boundaries.
  - Contains **zero** third-party source code, **zero** GPL/proprietary comment blocks, and **zero** raw firmware dumps.
  - Uses explicit evidence tags (`[VERIFIED-HW]`, `[DT-VERIFIED]`, `[COMMUNITY-RE]`, `[PROVISIONAL]`, `[UNKNOWN]`) so every claim's provenance is auditable.

### Stage B — Clean-Room Rust Implementation

- **Context isolation:** Implementation happens in a fresh engineering or AI-agent session that is given **only** the Stage-A factual specification (`docs/hw-specs/<target>.md` and `os/makepad_os/docs/hw/`), official vendor/standard manuals, and live hardware telemetry from Makepad's own test rigs.
- **Output:** Idiomatic, original `MIT OR Apache-2.0` Rust code under `os/makepad_os/` with unit/mock tests validating the documented register transactions against the spec.
- **Comment discipline:** Driver comments cite the factual spec (`docs/hw-specs/<target>.md` or `doc_id` in `os/makepad_os/docs/hw/`) or official vendor datasheet section—never file-and-line citations to third-party GPL source files.

---

## 5. Off-Repo Evidentiary Archive Checklist (Private, Never Committed)

Maintain the following records **outside** the git repository (in private internal compliance storage) so provenance can be demonstrated to counsel or auditors without leaking private data or third-party artifacts into public history:

- [ ] **Proof of lawful device ownership:** Invoices, purchase receipts, or asset records for physical target hardware (oscilloscopes, Macs, GPUs, NICs, capture rigs).
- [ ] **Dated live hardware probe logs:** Raw serial/USB-CDC/MMIO/PCIe probe transcripts collected on owned devices, showing independently observed hardware behavior.
- [ ] **Clean-room handoff records:** Spec commits (`docs/hw-specs/` and `os/makepad_os/docs/hw/`) and corresponding clean-room implementation PR/commit hashes with agent briefs/transcripts showing Stage-A / Stage-B separation.
- [ ] **Pre-push scrub verification:** Confirmation that `sh tools/private_check/scan.sh staged` and `sh tools/private_check/scan.sh tree` pass with zero hits, and that no firmware blobs, raw disassemblies, or private machine/network identifiers exist in git history.

---

## 6. Automated Guards and Pre-Release Review Checklist

Every change touching `os/makepad_os/`, `docs/`, or third-party protocol implementations must pass:

1. **Automated private and copyleft scan (`tools/private_check/scan.sh`):**
   - `sh tools/private_check/scan.sh staged` (enforced by pre-commit hook and `devhub land`).
   - `sh tools/private_check/scan.sh tree` (enforced in CI, including the `copyleft-license` rule matching copyleft SPDX identifiers and `GNU General Public License` notices).
   - Exceptions in `tools/private_check/allow` are kept minimal, path-scoped, and justified.
2. **Hardware documentation hygiene check (`os/makepad_os/tools/hw_docs`):**
   - Enforces absence of copyleft markers, home paths (`/Users/`, `/home/`), `local/agent_state/` references, and RFC 1918 LAN addresses inside `os/makepad_os/docs/hw/`.
3. **Code review & provenance check before release:**
   - Verify `Cargo.toml` / `driver.toml` declare `license = "MIT OR Apache-2.0"`.
   - Verify no source comments cite third-party source file paths or line numbers for implementation logic.
   - Confirm counsel review has cleared any new hardware target or distribution artifact before public binary/OS release.
