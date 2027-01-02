# Apple Silicon M1 to M6 Hardware Paper

- **Target ID / Silicon:** M1 (T8103, T6000/1/2), M2 (T8112, T6020/1/2), M3 (T8122, T6030/1/4/2), M4 (T8132, T6040/1) with A18 Pro (T8140), M5 (T8142, T6050), M6 (T8152)
- **Policy:** Clean-room Stage-A factual specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md)
- **Baseline:** 2026-12-24
- **Permitted sources used:** this repository's own hardware specifications, catalogs and MakepadOS code; public release notes, support pages and documentation of Gravity Linux, the Asahi project and Aurora Silicon; Apple product pages; Texas Instruments product pages and the TPS6598x host interface manual. Section 17 lists them
- **Not used:** third-party driver source, repositories, patches, pull requests or issues

This paper answers three questions per subsystem and generation: what MakepadOS drives today, what the latest Gravity Linux release publicly claims, and which hardware facts are missing. Register detail that an existing card already holds is linked, never copied. The T8132 cards stay authoritative for T8132.

## 1. Evidence, safety and firmware boundary

### 1.1 Tags

| Tag | Meaning here |
|---|---|
| `[VERIFIED-HW]` | Observed on owned hardware, always T8132 unless the line names another chip |
| `[DT-VERIFIED]` | Present in a device tree recorded in the repository catalog |
| `[COMMUNITY-RE]` | Published by a vendor, a standard or a public hardware project. A project's status claim is only its claim |
| `[PROVISIONAL]` | A reasoned transfer from another chip or part, or a source with a known weakness. Needs its named probe before a driver relies on it |
| `[UNKNOWN]` | No permitted source gives the value. A driver must not contain a guess for it |

A tag at the head of a table row or bullet covers the whole row or bullet unless a later tag narrows it. A tag in a section heading covers untagged lines below it.

In the per-generation tables, "MakepadOS today" reports what this tree's code does on the baseline date and needs no tag unless it names a hardware observation. "Not stated" means the public sources read here say nothing. Everything in "Unknowns and probes" is `[UNKNOWN]` unless tagged otherwise.

### 1.2 Safety invariants

**Speaker protection MUST mute on loss or uncalibrated amp; never bypass Secure Boot / SEP / Touch ID; never guess unverified MMIO/PMGR/voltage registers on unprobed silicon!**

These are MakepadOS requirements, so they carry no evidence tag.

1. **Speakers.** Internal speakers are muted at reset, at boot, on suspend and by default on every board. Unmute requires a board profile, a per-unit calibration, live current and voltage telemetry from every amplifier and a running protection service. Losing any one mutes in hardware first and reports second. A gain ceiling is no substitute.
2. **Trust chain.** Boot only through the owner-authorised 1TR and LocalPolicy flow. Never patch, emulate or work around iBoot, SPTM, TXM, SEP, Exclaves or biometric matching. A SEP client sends only messages whose meaning is known; public installer guidance warns that a SEP mistake can need a DFU restore `[COMMUNITY-RE]`.
3. **Unprobed registers.** Every base, offset, power domain, voltage and tunable comes from the live ADT or an evidence row for that exact chip. A neighbour's value is not evidence. An unlisted chip gets no write.
4. **Voltage.** Select only operating points that firmware already programmed. Never write a voltage, a PMIC rail or a P-state table.
5. **USB-C power.** Never source VBUS, swap roles or enter an alternate mode until the port controller reports the matching state. A failed read means disconnected.
6. **DMA.** A device gets a DART mapping before a descriptor and keeps its pages until DMA has provably stopped. Never use bypass to clear a fault.
7. **Storage.** Namespaces start read-only. Writes go only to an owned MakepadOS partition. [ANS contract](../../os/docs/hw/apple/ans2-nvme.md)
8. **Thermal.** Firmware fan control stays automatic. Losing a temperature source lowers performance, never raises it.
9. **Cameras and microphones.** No capture unless the privacy indicator works on that board.

### 1.3 Zero vendor firmware redistribution

Apple boot components, coprocessor firmware, device trees, ISP and speaker calibration, wireless firmware and biometric data stay on the owner's Mac. Drivers read tunables from the live ADT at run time. No table of vendor tunables enters the repository.

## 2. Coverage at a glance

MakepadOS state: **L** live on owned hardware (T8132) · **C** code selects this chip, with no live record in the tracked specs · **o** a driver exists but the kernel's bring-up policy turns it off for this chip · **p** parser, mock or passive discovery only · **–** no driver.
Public state of the open-source systems: **+** claimed working · **±** partial, limited to some machines or unreliable · **x** stated not working · **?** nothing found.
M1 to M3 public state comes from Asahi documentation, M4 and M5 from Gravity Linux. The M6 column uses Gravity Linux, which has no M6 device. Aurora Silicon's broader claims are in section 3.3. The public marks are `[COMMUNITY-RE]`; the MakepadOS marks come from reading this tree on the baseline date.

| Subsystem | M1 | M2 | M3 | M4 / A18 Pro | M5 | M6 |
|---|---|---|---|---|---|---|
| Boot to a kernel | C / + | C / + | C / + | L (T8132) / + | – / ± | – / x |
| AIC, timers, IPI | C / + | C / + | C / + | L (T8132) / + | C / ± | C / x |
| DART | C / + | C / + | C / + | L (T8132) / + | C / ± | C / x |
| Secondary CPUs | C / + | C / + | o / + | L (T8132) / + | – / ± | – / x |
| CPU frequency | – / + | – / + | – / + | L (T8132) / ? | – / ? | – / x |
| Suspend | – / + | – / + | – / + | – / ? (x in September) | – / ? | – / ? |
| ANS storage | C / + | C / + | o / + | L (T8132) / ? | – / ? | – / ? |
| PCIe root | C / + | C / + | o / + | L (T8132) / ? | – / ? | – / ? |
| USB 2 host | C / + | C / + | o / + | L (T8132) / ? | – / ? | – / ? |
| USB 3 | – / + | – / + | – / + | – / ? | – / ? | – / ? |
| HDMI | – / + | – / + | – / + | L (J773g) / + | – / ? | – / ? |
| Monitor over USB-C | – / ± | – / ± | – / ± | – / + | – / ? | – / ? |
| Thunderbolt / USB4 | – / ± | – / ± | – / ± | – / ± (base M4) | – / ? | – / ? |
| Internal panel through DCP | p / + | p / + | p / + | p / + | – / ? | – / ? |
| Keyboard and trackpad | p / + | p / + | p / + | p / ? | – / ? | – / ? |
| SMC sensors, battery | C / + | C / + | o / + | L (T8132), read-only / ? | – / ? | – / ? |
| Speakers | – / + | – / + | – / ? | – / + | – / ? | – / ? |
| Microphone | – / + | – / + | – / + | – / ? | – / ? | – / ? |
| Camera | – / + | – / + | – / + | – / ± (A18 Pro noisy) | – / ? | – / ? |
| GPU | – / + | – / + | – / x | L (T8132) / + | – / ± | – / x |
| ANE | p / ? | p / ? | p / ? | p / ? | p / ? | p / ? |
| Video codecs | – / ± | – / ± | – / ± | L (T8132) / ? | – / ? | – / ? |
| Wi-Fi | – / + | – / + | – / + | – / ± | – / ? | – / ? |
| Bluetooth | C / + | C / + | o / + | L (T8132) / ? | – / ? | – / ? |
| Ethernet | C / + | C / + | o / + | L (T8132) / ? | – / ? | – / ? |
| Touch ID, SEP | – / x | – / x | – / x | – / x | – / ± (M5 Air claim) | – / ? |

The bring-up policy enables SMC, secondary CPUs, PCIe, USB host and storage for M1 and M2 family chips and T8132 only. T8140, T6040, T6041 and every M3, M5 and M6 chip boot with all five off.

What this says: MakepadOS has depth on one chip. The largest shared gaps are USB-C high-speed lanes, laptop panels and input, audio, camera, Wi-Fi and chip parameterisation. None of these is covered by copying the T8132 path to another chip.

## 3. Public state of the art

### 3.1 Gravity Linux

`[COMMUNITY-RE]` The latest release post found is the M4 release of 2026-12-13. The home page names release 44; the post does not say it is the same version.

| Topic | Published claim | Limit |
|---|---|---|
| Machines | Alpha for all M4-class Macs and MacBook Neo. The project tested a 16-inch M4-Max laptop, a 13-inch M4 Air, the M4 mini and the Neo | A 15-inch M4 Air and M4-Pro mini were community-tested. All others are untested and sit behind a developer flag |
| Display | External monitors work over USB-C. The September alpha had HDMI only | HDR is unreliable. ProMotion and VRR are not mentioned |
| Thunderbolt | USB and PCIe tunnelling on base M4 | No claim for M4-Pro, M4-Max or tunnelled DisplayPort |
| Audio | A daemon with per-board and per-unit calibration and a fail-closed design | Sensing method, limits and mute latency are not described. Microphones and jack are not mentioned |
| GPU | Vulkan 1.4 and D3D12 on a rewritten driver | No firmware version list in the post |
| Neo | Works | 6 GHz Wi-Fi is unreliable, the camera image is noisy |
| Biometrics | Not working on M4. The post says it works on the M5 Air | No service protocol is described |
| M5 | GPU reverse engineering is done. An M5 Air alpha is planned after macOS 27.3 | No M5-Pro or M5-Max laptop to test |
| M6 | "Apple has changed many platform fundamentals" | No detail, no machine |
| Boot | Raw boot object, entry point 2048, lowest address 0. macOS 26.6.2 for M4 and A18 Pro, 27.0 for M5 | The same raw layout MakepadOS already uses |

The home page says all features are supported, while the release post lists the exceptions above. The post is newer and specific, so this paper follows it. The release is silent on Bluetooth, N1, Ethernet, CPU frequency, fans, video codecs, ANE and SD. Suspend was not working in September and is not mentioned in December.

### 3.2 Asahi documentation

`[COMMUNITY-RE]` M3 is generally available with display, CPU frequency, sleep, camera, microphones, USB 3 and AV1. The M3 GPU had only rendered a triangle under a bootloader. DisplayPort alternate mode is in progress on M1 to M3. Thunderbolt carries USB 3 and networking; PCIe and DisplayPort tunnels do not work yet. On M4, storage and PCIe enumerate, SPTM is mandatory for the Apple kernel, several core control registers are locked, and `wfi` loses state.

### 3.3 Aurora Silicon

`[PROVISIONAL]` A beta dated 2026-12-22 claims M1 to M6, including ProMotion, HDR, all monitor paths, Thunderbolt including 80 Gb/s, speakers, camera, Touch ID, ANE, codecs and deep sleep on most Macs. Press coverage of its device matrix reports 2,819 of 4,259 combinations untested, and 148 of 201 for M6. The matrix itself could not be read. Treat these as proof that a feature is reachable, never as a register source.

`[PROVISIONAL]` Search-result titles for that project mention an ASC mailbox revision 8, an `apple,t8152-aic3` interrupt controller, a third Thunderbolt host-router generation and suspend on J804. The linked pages were not opened. No design may depend on them.

## 4. Boot, exception level and SPTM

Detail: [EL2, GXF and SPTM](apple-m4-el2-gxf-sptm.md), [boot and memory](../../os/docs/hw/apple/boot-and-memory.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | Kernel accepts an FDT with a spin table; no owned boot record | Working `[COMMUNITY-RE]` | EL2 entry, Apple system registers and GXF/SPRR usable, RVBAR writable, CPU start block PMGR +0x54000 `[COMMUNITY-RE]` | Cold-boot log for one board |
| M2 | Same | Working `[COMMUNITY-RE]` | As M1. CPU start +0x34000 (T8112), +0x28000 (T602x) `[COMMUNITY-RE]` | Same |
| M3 | Same, but secondary CPUs are off by policy | Working `[COMMUNITY-RE]` | As M1. CPU start +0x34000 (T8122, T6030), +0x88000 (T6031, T6034) `[COMMUNITY-RE]` | T6032 offset `[UNKNOWN]` |
| M4 | Stage-1 enters at EL2, MMU off, on T8132 `[VERIFIED-HW]` | Working `[COMMUNITY-RE]` | Core controls and GXF/SPRR locked, RVBAR fixed to the boot object's vectors, `wfe` only. CPU start +0x34000 (T8132, T8140), +0x88000 (T6040, T6041) `[COMMUNITY-RE]` | T6040, T6041 and T8140 entry log |
| M5 | None | In progress `[COMMUNITY-RE]` | Same policy class as M4. CPU start +0x34000 (T8142), +0x88000 (T6050) `[COMMUNITY-RE]` | Entry log, second die start, Exclave carve-outs |
| M6 | None | Not started in Gravity Linux `[COMMUNITY-RE]` | Boot class listed as the M4 to M5 one `[PROVISIONAL]` | MIDR parts, entry EL, CPU start block, mailbox generation: all `[UNKNOWN]` |

- **MIDR part numbers** `[COMMUNITY-RE]`. M1 0x22 to 0x29, M2 0x32 to 0x39, M3 0x42 to 0x49, M4 0x52 to 0x59, A18 Pro 0x60 and 0x61, M5 0x62 to 0x69. The exact cluster assignment is in the EL2 card. T8152 is `[UNKNOWN]`.
- **CPU start on a further die** adds 0x20_0000_0000 per die `[COMMUNITY-RE]`. This is unproven for T6050 `[PROVISIONAL]`.
- **macOS 27.0 beta 5** was reported to leave M5-Pro and M5-Max misconfigured, with secondary CPUs not starting `[COMMUNITY-RE]`. Record the firmware build with every SMP result.
- **M5 Exclaves** `[COMMUNITY-RE]`. macOS on M5 talks to Exclaves through SPTM. Sensors and some media services may sit behind that boundary. A service that needs an Exclave call is out of scope until its interface is public.
- **Suspend** `[COMMUNITY-RE]`. M1 to M3 cores can use deep `wfi`. From M4 `wfi` loses state, so suspend needs a resume path through the locked reset vectors. `[UNKNOWN]` which path firmware allows.

**Stage-B rule.** The start offset must be a per-chip table entry with no default. The current FDT writer emits the start property only for T8132, which is the safe behaviour to keep for unlisted chips.

## 5. Interrupts, timers and multi-die

Detail: [AIC and timers](../../os/docs/hw/apple/aic-and-timers.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | AIC1 and AIC2 code | Working `[COMMUNITY-RE]` | T8103 AIC1; T600x AIC2 `[DT-VERIFIED]` | T6002 second-die delivery |
| M2 | AIC2 code | Working `[COMMUNITY-RE]` | T8112 and T602x AIC2 `[DT-VERIFIED]` | T6022 second-die delivery |
| M3 | AIC3 code | Working `[COMMUNITY-RE]` | T8122, T6030, T6031 **AIC3** `[DT-VERIFIED]` | T6032 die layout |
| M4 | AIC3 live on T8132 `[VERIFIED-HW]` | Working `[COMMUNITY-RE]` | T8132 0x381000000, T8140 0x301000000, both AIC3 `[DT-VERIFIED]` | T6040 and T6041 node resources |
| M5 | Matched by the fallback name | In progress `[COMMUNITY-RE]` | T8142 0x381000000, T6050 0x280400000, AIC3 `[DT-VERIFIED]` | Die count and stride on T6050 |
| M6 | Matched by the fallback name | None `[COMMUNITY-RE]` | T8152 0x301000000, AIC3 `[DT-VERIFIED]` | One known interrupt masked, delivered, acknowledged |

- All recorded AIC3 nodes carry the fallback `apple,t8122-aic3` `[DT-VERIFIED]`. The older assumption that M3 and M4 use AIC2 is wrong.
- INFO1 [27:24] is the last die and INFO3 [27:24] the die capacity `[COMMUNITY-RE]`.
- **Physical dies and interrupt dies are different facts.** Apple says M5-Pro and M5-Max join two dies into one SoC `[COMMUNITY-RE]`, while the catalog records one die for them. Read INFO1 and the ADT die count on a T6050; route interrupts only by those.

## 6. DART, SART and coprocessor mailboxes

Detail: [DART](../../os/docs/hw/apple/dart-iommu.md), [RTKit](../../os/docs/hw/apple/rtkit-mailbox.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | T8020 and T6000 layouts | Working `[COMMUNITY-RE]` | T8103: 36-bit output, four roots. T600x: 42-bit output, old register layout `[COMMUNITY-RE]` | None blocking |
| M2 | T8110 layout | Working `[COMMUNITY-RE]` | T8110: TCR 0x1000, TTBR 0x1400, TLB 0x80, optional fourth level `[COMMUNITY-RE]` | None blocking |
| M3 | T8110 layout | Working `[COMMUNITY-RE]` | `apple,t8110-dart` fallback `[DT-VERIFIED]` | Locked streams per device |
| M4 | Live on T8132 | Working `[COMMUNITY-RE]` | Media and ANE instances run several translation units in lockstep; the leaf subpage end must be 0xfff `[VERIFIED-HW]` | T604x and T8140 instance count |
| M5 | Fallback match only | In progress `[COMMUNITY-RE]` | `apple,t8110-dart` fallback `[DT-VERIFIED]` | PARAMS registers per instance, tunables |
| M6 | Fallback match only | None `[COMMUNITY-RE]` | `apple,t8110-dart` fallback `[DT-VERIFIED]` | As M5. SMC and MTP mailbox access width and IRQ masks `[UNKNOWN]` |

- A fallback name proves the driver family. Address width, stream count and lock state come from the PARAMS and CONFIG registers of each instance `[COMMUNITY-RE]`.
- Two mailbox layouts are known: ASCv4 at 0x110 and 0x800, and the M3 family at 0x50 and 0x60 `[COMMUNITY-RE]`. T8132 display processors report `iop,ascwrap-v6` `[DT-VERIFIED]`. T8152 is `[UNKNOWN]`: read the node name, then prove a HELLO exchange with one harmless coprocessor.

## 7. CPU performance states, PMGR and CLPC

Detail: [T8132 DVFS](apple-m4-cpu-dvfs.md), [PMGR and watchdog](../../os/docs/hw/apple/pmgr-wdt-clpc.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | None, firmware state kept | Working `[COMMUNITY-RE]` | P and E tiers `[DT-VERIFIED]` | Cluster windows from the ADT |
| M2 | None | Working `[COMMUNITY-RE]` | P and E `[DT-VERIFIED]` | Same |
| M3 | None | Working `[COMMUNITY-RE]` | P and E `[DT-VERIFIED]` | Same, plus field layout |
| M4 | Live on T8132, P and E | Not stated | Windows 0x210e20000 and 0x211e20000. PSTATE +0x20: busy 31, set 25, target [4:0], preserve [15:12]. Status +0x50 `[VERIFIED-HW]` | T604x has two P clusters: windows and tables `[UNKNOWN]` |
| M5 | None | Not stated | T8142 P and E. T6050 P and M, no E `[DT-VERIFIED]` | CLPC ownership, per-die windows |
| M6 | None | None | P, M and E. P and M share a performance domain `[DT-VERIFIED]` | M-core maximum, domain arbitration |

- Writes at window +0x440f8 and +0x200f8 raise an SError on T8132 `[VERIFIED-HW]`. A driver written for another chip must not carry optional writes over.
- **Three tiers need a topology change.** Pro and Max M5 have two tiers with a different meaning from M4: super and performance, no efficiency. M6 has three. The scheduler must take the class from the tree's cluster type, because the core name `sawtooth` is an E core in the T8122 family and both an M and an E core in T8152 `[DT-VERIFIED]`.
- A request for either P or M on T8152 may move both `[PROVISIONAL]`. Probe: at a fixed firmware state, compare cycle and reference counters per core class while one class is loaded.
- `[UNKNOWN]` whether CLPC on T8140 and later owns the registers. If firmware rewrites a request within one second, leave control to it.

## 8. External display over USB-C

Detail: [T8132 display](apple-m4-t8132.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | None | In progress `[COMMUNITY-RE]` | ATC PHY T8103. Port controller on I2C `[COMMUNITY-RE]`. Two display crossbars `[DT-VERIFIED]` | PHY lane-mode registers |
| M2 | None | In progress `[COMMUNITY-RE]` | T8112 PHY falls back to T8103 `[DT-VERIFIED]`. Port controller on I2C `[COMMUNITY-RE]` | Same |
| M3 | None | In progress `[COMMUNITY-RE]` | T8122 PHY, T6030 falls back to it, needs new tunables. T6030/1 port controller on SPMI, T8122 on I2C `[COMMUNITY-RE]` | Tunables come from the ADT |
| M4 | HDMI only, J773g `[VERIFIED-HW]` | Working `[COMMUNITY-RE]` | T8132 crossbar, dpxbar and port facts below | Lane mode, PHY swing and pre-emphasis |
| M5 | None | Not stated | T6050 crossbar falls back to T8142 `[DT-VERIFIED]` | PHY node and its version |
| M6 | None | None | None in the catalog | Entire path `[UNKNOWN]` |

Apple's published limits for new products `[COMMUNITY-RE]`: M6 laptop two external displays, M6 iMac two (up to 6K), M6 mini three, M5-Pro three, M5-Max four.

### 8.1 Path on T8132

```text
connector -> port controller (PD, orientation, alternate mode)
DCP pipe -> display crossbar -> atcN-dpxbar -> ATC PHY lanes -> connector
                              \-> dptx-phy -> HDMI converter (separate path)
```

- Crossbar inputs `dispext0` to `dispext3` and `scodec0`; outputs 0 to 5 are `atc0`, `atc1`, `atc2`, `atc3`, `lpdptx`, `dptx` `[DT-VERIFIED]`.
- `atcN-dpxbar` windows are 0x40304c000, 0x40b04c000 and 0x41b04c000, each 0x4000 bytes, for outputs 0, 1 and 3. They name `atc-dpxbar,t602x` `[DT-VERIFIED]`. They are not on the HDMI path `[VERIFIED-HW]`.
- USB port bases are 0x402000000, 0x40a000000 and 0x41a000000. Within one: DWC3 +0x280000, common PHY block +0x800000, pipe handler +0xa84000, USB 2 PHY +0xa90000 `[VERIFIED-HW]` on the console port, `[DT-VERIFIED]` on the others.
- The DCP port service on endpoint 0x2a carries HPD, lane count, link rate, drive settings and lane map. Port type 6 is HDMI `[VERIFIED-HW]` and 2 is USB-C DisplayPort `[PROVISIONAL]`: the T8132 card lists it, no live USB-C link has used it. The host answers; it must report failure if a PHY step failed.
- `[UNKNOWN]` dpxbar register fields, ATC lane-mode select, DisplayPort PLL in the ATC block, swing and pre-emphasis encoding. The `dptx-phy` table must not be written to an ATC PHY.

### 8.2 Port controller

`[COMMUNITY-RE]` M1, M2 and base M3 use an Apple variant of the TI PD controller on I2C. M3-Pro and M3-Max use a successor on SPMI with a near-identical register set. T8132 places it on SPMI: controller 0x388908000, slave IDs 0xc, 0xa and 0x8 `[DT-VERIFIED]`.

`[COMMUNITY-RE]` The following is TI's published interface for TPS65981, TPS65982 and TPS65986 (SLVUAN1A). Its use for an Apple part is `[PROVISIONAL]` until the read-only probe below agrees.

| Register | Bytes | Fields used |
|---|---|---|
| 0x03 Mode | 4 | ASCII, `APP ` when running normally |
| 0x08 / 0x09 Cmd1 / Data1 | 4 / 64 | Four-character command. Cleared to zero on completion, `!CMD` if unknown |
| 0x14 / 0x16 / 0x18 | 8 each | Interrupt event, mask, write-one clear for line 1. 0x15, 0x17 and 0x19 serve line 2 |
| 0x1a Status | 4 | Plug 0, connection [3:1], orientation 4 (1 = CC2), source 5, DFP 6, VCONN 7, overcurrent 16, VBUS [21:20] |
| 0x3f Power status | 2 | Connection 0, sink 1, Type-C current [3:2] |
| 0x58 DP status | 17 | Byte 1: DP seen 0, mode active 1. Then status TX, status RX, configure and mode data, four bytes each |
| 0x59 Thunderbolt status | 13 | Byte 1: Intel ID seen 0, mode active 1, error [4:2] |
| 0x5f Data status | 4 | Data 0, orientation 1, active cable 2, overcurrent 3, USB 2 4, USB 3 5, USB 3 Gen 2 6, UFP 7, DP 8, DP sink 9, DP pins [11:10], Thunderbolt 16, legacy adapter 17, optical 18, cable speed [27:25], cable generation [29:28] |

- On I2C each transfer starts with a byte count: write is register, count, data; read is register, repeated start, count, data. Multi-byte values are little-endian. Four-character codes are in reading order.
- DP pins: value 0 without USB 3 is assignment E; value 1 is C without USB 3 and D with it. C and E use four DP lanes, D uses two plus USB 3.
- `[COMMUNITY-RE]` These manuals predate USB4. The USB4 bits of the Apple part are `[UNKNOWN]`.
- **Probe, read-only:** at rest read Mode and Status. Then attach, one at a time and in both orientations, a USB 2 device, a USB 3 device and a DisplayPort adapter. Record 0x1a, 0x3f, 0x58 and 0x5f. The table is accepted for that chip only if every bit follows the known attachment.
- Never write Cmd1 during discovery. Firmware already negotiates power; the first driver observes and reacts.
- SPMI framing: MakepadOS Stage-1 contains a read-only probe that issues a four-byte extended long read (slave 0xc, register 0, command word 0x00008c3b). No tracked record of a decoded reply exists, so the framing is `[PROVISIONAL]`. How the controller's 8-bit register space and byte counts map onto SPMI addresses is `[UNKNOWN]`.

### 8.3 Bring-up order

1. Port controller reports DP active, the orientation and the pin assignment.
2. Stop DWC3 traffic if its lanes are to be reassigned. Hold the port's power domain.
3. Apply the ADT tunables for this PHY and mode. Set lane mode and orientation.
4. Route the DCP pipe through the crossbar and the port's dpxbar.
5. Answer the DCP port service, raise HPD and let DCP train the link.
6. Admit only a mode that both EDID and DCP list. Keep the old surface until the swap completes.
7. On detach: HPD low, wait for DCP to release, disconnect routes, power down lanes, then report the port idle.

`[PROVISIONAL]` Standard values to check in the DisplayPort specification before use, since that text was not read for this paper: DP alternate mode ID 0xff01, Thunderbolt ID 0x8087, DPCD 0x100 to 0x106 for link settings and 0x202 to 0x207 for lane status.

## 9. Thunderbolt and USB4

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | None | USB 3 and network tunnels `[COMMUNITY-RE]` | A router per port, run by a Cortex-M3 with RTKit firmware. `apple,t8103-pciec` for tunnelled PCIe `[DT-VERIFIED]` | Host interface base and ring count |
| M2 | None | Same `[COMMUNITY-RE]` | T8112 tunnelled PCIe falls back to T8103, adds a PIO-DMA block `[DT-VERIFIED]` | Same |
| M3 | None | Same `[COMMUNITY-RE]` | Same class `[COMMUNITY-RE]` | Same |
| M4 | None | USB and PCIe tunnels on base M4 `[COMMUNITY-RE]` | Port 0 has `acio0`, `acio-cpu0`, `dart-acio0`, `apciec0` and `dart-apciec0` `[DT-VERIFIED]` | Same. TB5 on M4-Pro and M4-Max |
| M5 | None | Not stated | T6050: four tunnelled-PCIe PIO-DMA blocks `[DT-VERIFIED]`. TB5 with one controller per port on Pro and Max `[COMMUNITY-RE]` | 80 and 120 Gb/s lane modes |
| M6 | None | None | TB4, three ports on the laptop and up to four on iMac `[COMMUNITY-RE]` | Router generation |

- `[COMMUNITY-RE]` Router reset is controlled by bits inside the PMGR address range. The offsets are `[UNKNOWN]`; take them from the port's ADT node, never from a scan.
- `[COMMUNITY-RE]` The host router's rings, control packets, path and tunnel configuration follow the public USB4 specification. Stage B works from that text.
- `[UNKNOWN]` Whether Apple's host interface places the standard registers at the start of its window, its interrupt mapping, and the RTKit endpoint messages that start a router.
- MacBook Neo has no Thunderbolt `[DT-VERIFIED]`.

Probe order: ADT resources of one `acio` node with the port idle; RTKit HELLO and endpoint map only; standard capability words read-only; control-ring echo to the host router; one attached device enumerated; USB 3 tunnel; PCIe tunnel behind its own DART; DisplayPort tunnel last. Each step needs a clean unplug first.

**Security.** A tunnelled PCIe device is untrusted. Keep bus mastering off until its DART domain exists, and give it no mapping that is shared with an internal device.

## 10. Laptop panels, input and power

### 10.1 Internal display

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | Boot framebuffer, DCP library untested here | Working `[COMMUNITY-RE]` | Air and 13-inch LCD 60 Hz; 14 and 16-inch mini-LED 120 Hz. DCP interface follows firmware 13.5 `[COMMUNITY-RE]` | Panel power and backlight ownership |
| M2 | Same | Working `[COMMUNITY-RE]` | As M1 `[COMMUNITY-RE]` | Same |
| M3 | Same | Working `[COMMUNITY-RE]` | DCP interface follows 14.8.3 `[COMMUNITY-RE]` | Same |
| M4 | Boot framebuffer; DCP live only for external display | Working `[COMMUNITY-RE]` | DCP command records depend on the firmware build `[VERIFIED-HW]` | Internal `dcp` endpoint map |
| M5 | None | Not stated | LCD and mini-LED models, plus four OLED boards `[DT-VERIFIED]` | DCP version, OLED controls |
| M6 | None | None | J804 3024x1964 at 120 Hz, J833ct 4480x2520 at 60 Hz `[DT-VERIFIED]` | DCP presence and version |

- **OLED** `[COMMUNITY-RE]`. The M5-Pro and M5-Max OLED laptops have 14.2 and 16.3-inch panels, 10 to 120 Hz, up to 2,000 nits and touch built into the panel. Resolutions are 3024x1986 and 3472x2266 `[DT-VERIFIED]`.
- **OLED safety** `[UNKNOWN]`. Burn-in compensation, pixel refresh and average-brightness limiting have no public contract. Leave them with firmware. Do not send an HDR luminance request to an OLED board until a firmware-limited path is observed.
- **Backlight** `[UNKNOWN]`. Which service owns brightness, its units and limits. Probe: enumerate DCP properties on an owned laptop, change brightness in macOS, and find the single property that follows. Never write a PWM or a voltage rail directly.
- **ProMotion** `[UNKNOWN]`. Start at one fixed advertised timing. Allow variable timing only after DCP reports a minimum and maximum interval and accepts a presentation time.
- **HDR** `[COMMUNITY-RE]` is unreliable in the public release. Keep SDR as the default and fall back to it on any rejected colour state.
- **Camera cutout.** Take the safe area from the live panel configuration, never from the marketing resolution.

### 10.2 Keyboard, trackpad and touch panel

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | SPI-HID codec, no kernel user | Working `[COMMUNITY-RE]` | SPI-HID with CRC-16 `[COMMUNITY-RE]` | Per-board GPIO and interrupt from the ADT |
| M2 | None for DockChannel | Working `[COMMUNITY-RE]` | DockChannel on T8112 and T602x `[DT-VERIFIED]` | FIFO offsets and message layout |
| M3 | None | Working `[COMMUNITY-RE]` | DockChannel on T8122, T6030, T6031 `[DT-VERIFIED]` | Same |
| M4 | None | Not stated | DockChannel on T8132 and T8140 `[DT-VERIFIED]` | Same |
| M5 | None | Not stated | DockChannel UART on T8142 and T6050 `[DT-VERIFIED]` | Input block `[UNKNOWN]` |
| M6 | None | None | MTP mailbox and DockChannel UART on T8152 `[DT-VERIFIED]` | Mailbox layout and HID transport |

- DockChannel links the host to the multitouch processor, which runs RTKit. A DockChannel UART is a console and is a different client `[COMMUNITY-RE]`.
- `[UNKNOWN]` DockChannel data and count offsets, watermark interrupts, the packet header and checksum. Probe on an owned M4 laptop: read the two FIFO resources from the ADT, watch counts while one key is pressed, then parse HID descriptors before accepting any report.
- Trackpad haptics are an output that can be driven too hard. Do not send an actuator command until its report is described by the device.
- OLED touch: whether it shares the trackpad's processor is `[UNKNOWN]`.

### 10.3 Battery, charging, lid

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 to M3 | SMC key client, off by policy for the M3 family | Working `[COMMUNITY-RE]` | [SMC keys](../../os/docs/hw/apple/smc.md) `[COMMUNITY-RE]` | Notification payload per board |
| M4 | Live, reads only on T8132 | Not stated | Same protocol `[VERIFIED-HW]` | Laptop keys |
| M5 | None | Not stated | Same service expected `[PROVISIONAL]` | Mailbox and key metadata |
| M6 | None | None | `apple,t8152-smc-mailbox` `[DT-VERIFIED]` | Mailbox layout `[UNKNOWN]` |

- Read a key's length and type before its value. macOS 27 firmware changed a battery field from 32 bits to one byte, and a fixed-width reader caused false emergency shutdowns `[COMMUNITY-RE]`.
- An implausible or missing battery value never triggers an immediate power-off. Require several consistent samples and a second indicator.
- Charging policy stays with firmware. MakepadOS reads charge state only.
- Lid and power button arrive as SMC notifications `[COMMUNITY-RE]`; their payload is `[UNKNOWN]`. Record one open, close and press on an owned laptop.

## 11. Audio

Detail: [MCA offsets](../../os/docs/hw/apple/io-buses-and-peripherals.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | None | Speakers with a protection daemon `[COMMUNITY-RE]` | MCA on T8103 and T600x `[DT-VERIFIED]` | Amplifier per board |
| M2 | None | Same `[COMMUNITY-RE]` | MCA on T8112 and T602x `[DT-VERIFIED]` | Same |
| M3 | None | Microphones work `[COMMUNITY-RE]` | MCA on T8122, T6030, T6031 `[DT-VERIFIED]`. New microphone decimator `[COMMUNITY-RE]` | Decimator registers |
| M4 | HDMI audio service seen, unused | Speakers, fail-closed `[COMMUNITY-RE]` | No MCA node in the extract | Which block replaces or renames MCA |
| M5 | None | Not stated | `apple,t6050-display-admac` for display audio `[DT-VERIFIED]` | I2S block |
| M6 | None | None | None | Everything `[UNKNOWN]` |

### 11.1 Amplifiers and jack

| Part | Published facts | Apple use |
|---|---|---|
| TAS2764 | Digital-input mono amplifier with speaker current and voltage sense, thermal, over-current and brown-out protection, supply-tracking limiter, I2C with eight addresses, I2S/TDM up to eight channels `[COMMUNITY-RE]` | Board mapping `[UNKNOWN]` here; read the ADT compatible |
| TAS2770 | Digital-input mono amplifier. Current and voltage sense return to the host over the serial audio port for host-side protection `[COMMUNITY-RE]` | Same |
| SN012776, SSM3515 | No public register or sensing document found `[UNKNOWN]` | Same. Without telemetry a speaker stays muted |
| CS42L84 | No public document found. CS42L42 is a related public part; compatibility is `[UNKNOWN]` | Jack detection and output |

The amplifier's own thermal shutdown protects the amplifier. It does not know the voice coil's temperature or excursion.

### 11.2 Protection contract

`[COMMUNITY-RE]` The Asahi design estimates voice-coil heat with a two-stage thermal model fed by amplifier current and voltage. The kernel limits or disables output when the user-space service is absent or stops responding. These are its principles; its coefficients are not reproduced here.

The MakepadOS contract:

| State | Output | Leaves when |
|---|---|---|
| `Muted` | Hardware mute | Board profile matches, calibration is present and valid, every amplifier answers |
| `Priming` | Clocks run, digital silence | Fresh telemetry arrives from every channel and is plausible |
| `Active` | Gain set by the model | Any deadline miss, implausible sample, clock loss, amplifier fault or service exit goes to `Muted` |
| `Latched` | Hardware mute | Only an explicit restart after the cause is recorded |

- The model runs beside the audio callback without locks or allocation. It must act on the block it is about to play, using the telemetry of an earlier block.
- A watchdog outside the audio thread mutes through the amplifier control bus. Stopping the I2S clock alone is not a mute until proven for that part.
- Values that must come from measurement or a permitted public source for the exact board: coil resistance, thermal resistances and time constants, temperature limit, excursion limit, sense scaling, mute latency. All are `[UNKNOWN]` today, so **no internal speaker may be enabled by Stage B yet**.
- First output targets are the ones that cannot burn a coil: display audio, USB audio and, once documented, the jack.

## 12. Camera and ISP

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1, M2 | None | Working `[COMMUNITY-RE]` | T8103 layout below | Per-board sensor and calibration |
| M3 | None | Working, nearly unchanged; one start-up message differs for the M3-Max `[COMMUNITY-RE]` | Same class `[COMMUNITY-RE]` | Which message |
| M4 | None | Works; noisy on the Neo `[COMMUNITY-RE]` | No ISP node in the extract | Node, DART streams, firmware interface |
| M5, M6 | None | Not stated | None | Possible Exclave ownership `[PROVISIONAL]` |

`[COMMUNITY-RE]` Public notes for one T8103 laptop, which warn that other machines differ: resource 0 is the ISP, 1 its power block, 2 to 4 SPMI blocks. Revision is at 0x1800000. Four I2C channels sit at 0x2110000, 0x2111000, 0x2112000 and 0x2113000 and reach the sensors. ISP firmware controls the sensor; the host exchanges buffers and commands.

`[UNKNOWN]` The command layout, buffer pool formats, boot arguments and how calibration is passed. The mini and Studio have no camera, so none of the T8132 evidence applies. Gate: indicator behaviour is understood before the first frame.

## 13. GPU

Detail: [AGX G16G](apple-m4-agx-g16g.md), [GPU catalog](../../os/docs/hw/apple/catalog/gpus.toml).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | None | Working `[COMMUNITY-RE]` | G13G, G13X. AGX2. Firmware 12.3, 13.5; G13G also 27.2 `[COMMUNITY-RE]` | Second die on T6002 |
| M2 | None | Working `[COMMUNITY-RE]` | G14G, G14X. AGX2. 12.4, 13.5, 27.2 `[COMMUNITY-RE]` | Same for T6022 |
| M3 | None | A triangle in Asahi `[COMMUNITY-RE]` | G15G/S/C. AGX3B. 14.7 to 27.2 by variant `[COMMUNITY-RE]` | T6034 and T6032 identity |
| M4 | G16G live, HAL 200, RTKit 12 `[VERIFIED-HW]` | Working `[COMMUNITY-RE]` | G16G 26.6, 27.2. G16S/C may take the G17P profile. A18 Pro is G17P `[COMMUNITY-RE]` | USC and HAL version read from the device |
| M5 | None | Reverse engineering done `[COMMUNITY-RE]` | G17G/S/C/D. AGX3C, HAL 300, 27.0 to 27.3 by variant `[COMMUNITY-RE]` | Queue records, multi-die |
| M6 | None | None | G18G. AGX3D, HAL 300, tenth-generation descriptors, fifth-generation samplers, one submission path `[PROVISIONAL]` | Submission record, sampler and descriptor layout |

### 13.1 One driver for all generations

Keep these as separate inputs, because no single one implies the others:

| Input | Source at run time | Selects |
|---|---|---|
| Chip and die count | ADT | Bases, power domains, core mask |
| Shader core version | GPU ID registers | Instruction encoder: AGX2, AGX3B, AGX3C, AGX3D |
| HAL generation | Firmware and device identity | Init data and queue records: 200 or 300 |
| Firmware build | Boot data | Exact record layout |
| Descriptor generation | Variant table | Texture and sampler packing |

- Common: a GPU memory unit with 16 KiB pages, RTKit transport, ring submission, event stamps and a completion fence `[COMMUNITY-RE]`. This is the part to share.
- Differing: init data, queue records, descriptors and the encoder. Each needs its own typed layout with size assertions; no struct with optional fields.
- An unknown combination of core version, HAL and build keeps the boot framebuffer. It never tries the nearest layout.
- The catalog's ray tracing and mesh columns describe what one open-source driver exposes. Apple lists a third-generation ray tracing engine on M6 and mesh shading on M5-Pro `[COMMUNITY-RE]`.
- **GPU Neural Accelerators** (M5 and M6) are matrix units inside GPU cores, separate from the ANE `[COMMUNITY-RE]`. Instructions, tile format and power behaviour are `[UNKNOWN]`.

## 14. Storage, PCIe, network and radio

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | ANS2, Gen3 PCIe, BCM4378/4387 Bluetooth, BCM57762 Ethernet | Working `[COMMUNITY-RE]` | `nvme-ans2`, `t8103-pcie`, `t6000-pcie` `[DT-VERIFIED]` | Live qualification |
| M2 | Same | Working `[COMMUNITY-RE]` | T602x PCIe is its own family `[DT-VERIFIED]` | Same |
| M3 | Drivers exist, off by policy | Working `[COMMUNITY-RE]` | T6030 names ANS3 with an ANS2 fallback; PCIe falls back to T6020 `[DT-VERIFIED]` | Which TCB invalidation status applies |
| M4 | ANS, Gen4 PCIe, BCM4388 Bluetooth and 1 GbE live on T8132 `[VERIFIED-HW]` | Neo 6 GHz Wi-Fi unreliable `[COMMUNITY-RE]` | T8140 storage falls back to T8132 `[DT-VERIFIED]` | T604x nodes, 10 GbE part |
| M5 | None | Not stated | `t6050-nvme-ans2` has **no** fallback `[DT-VERIFIED]` | Queue profile. N1 except J704 |
| M6 | None | None | N1, 2.5 GbE with a 10 GbE option on mini `[COMMUNITY-RE]` | All bus nodes |

- **Storage.** Status for a completed TCB is at 0x28120 on ANS2; T8132 uses packed words from 0x29120, five bits per tag `[VERIFIED-HW]`. For a chip without a row, open read-only with one command in flight and check which location responds before using parallel tags.
- **Broadcom Wi-Fi.** The [BCM4388 card](apple-m4-bcm4388-wifi.md) holds the known PCI and firmware selection facts. Core enumeration, shared-memory layout, ring offsets and message layouts are `[UNKNOWN]`, so a driver cannot be written yet.
- **Apple N1.** Wi-Fi 7, Bluetooth 6 and Thread in one Apple part `[COMMUNITY-RE]`. Present on J813, J815, M5-Pro and M5-Max machines and all M6 machines, absent on J704 and J700 `[DT-VERIFIED]`. Bus, firmware loading, rings and radio calibration are `[UNKNOWN]`. The Broadcom code does not apply.
- **Ethernet.** 1 GbE through M4 uses BCM57762 where observed `[VERIFIED-HW]`. MakepadOS has code for Realtek RTL8126 and RTL8127. Which Apple board carries an RTL8127, an AQC113 or another part is `[UNKNOWN]`: read the PCI vendor and device ID, then choose.

## 15. Media engines and ANE

Detail: [AVE and AVD](apple-m4-ave-avd.md), [AVD decode](apple-m4-avd-decode.md), [ANE](apple-m4-ane.md).

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 | None for codecs, ANE discovery | Partial decode `[COMMUNITY-RE]` | ANE H13, direct registers without a mailbox `[COMMUNITY-RE]` | Codec revision |
| M2 | Same | Partial decode `[COMMUNITY-RE]` | ANE H14, mailbox at +0x1408000 `[COMMUNITY-RE]` | Same |
| M3 | Same | AV1 decode `[COMMUNITY-RE]` | First AV1 decoder `[COMMUNITY-RE]` | ANE H15 layout `[UNKNOWN]` |
| M4 | AVE, AVD and scaler live on T8132 `[VERIFIED-HW]` | Not stated | ANE H16G at 0x500000000 with three translation units `[DT-VERIFIED]`; T8140 at 0x400000000 `[DT-VERIFIED]` | ProRes block |
| M5 | None | Not stated | T6050 ANE at 0x508000000 `[DT-VERIFIED]` | Codec and ANE interface |
| M6 | None | None | Two 16-core engines `[COMMUNITY-RE]` | One or two processors, scheduling |

- AVD is a Cortex-M3 with fixed-function decoders `[COMMUNITY-RE]`.
- **ProRes on base M4 is contradictory.** Our T8132 media card found no ProRes node; Apple lists the engine and the catalog records one. It may sit under another name or inside another block. Resolve by listing every media-class node in a fresh T8132 ADT.
- **M6 dual ANE** `[COMMUNITY-RE]`. Software must discover engine count from the ADT. Do not present 32 cores as one device.

## 16. SEP and Touch ID

| Gen | MakepadOS today | Public state | Known interface | Unknowns and probes |
|---|---|---|---|---|
| M1 to M4 | None | Not working `[COMMUNITY-RE]` | SEP nodes on T600x to T8140 `[DT-VERIFIED]` | Services |
| M5 | None | Gravity Linux claims it on the M5 Air `[COMMUNITY-RE]` | SEP node on T6050 `[DT-VERIFIED]` | Services |
| M6 | None | None | None | Services |

`[PROVISIONAL]` Public notes, marked by their own authors as possibly wrong, describe a mailbox at SEP +0x8000 carrying endpoint [7:0], tag [15:8], type, parameter and a 32-bit data word [63:32]. The type boundary in that page is inconsistent. SEP runs its own system and does not speak RTKit.

There is no Stage-B lane for SEP. The kernel keeps SEP memory reserved and sends it nothing. A biometric feature starts only with a public, authorised service contract. The boot seed from the ADT already covers entropy.

## 17. Corrections and conflicts found

| Subject | Conflict | Handling | Resolving test |
|---|---|---|---|
| M5-Pro, M5-Max dies | Catalog has one die, Apple describes two | Both kept: physical packaging against tree topology | INFO1 and ADT die count on T6050 |
| GPU feature columns | False for features Apple advertises | Columns are driver exposure | Capability read plus one render |
| ProRes on T8132 | No node found against Apple's specification | Open | Fresh ADT listing |
| M3 and M4 interrupt controller | Often called AIC2 | AIC3 by device tree | Settled for listed chips |
| J833ct external displays | Unknown in the catalog | Two, stated by Apple | Settled |
| M5 core names | Code expects `hidra` names, catalog has Everest and Sawtooth | Read names from the live tree | CPU nodes on T8142 |
| T6050 tier | One chip ID covers Pro, Max and Ultra | Use core mask and die count, never the ID alone | GPU core count on a T6050 |
| Gravity Linux coverage | Home page says all, release post lists gaps | Release post used | Their next release |

Code gaps found while auditing, for Stage B: the SoC table has no T8140 or T8152, no M6 generation and no G18 GPU; its `t6051` row matches no known device tree; T6050 is reported as Pro unless two interrupt dies are seen, so Max is never reported. SMC writes are blocked by a test for T8132 alone. The bring-up policy hides this today, but enabling SMC on another chip would also enable its writes.

Public sources, all read as text on or before the baseline date:

- Gravity Linux: `gravitylinux.org`, its M4 release post, the September M4 mini alpha post, tethered-boot and installer-safety pages
- Asahi: `asahilinux.org` feature-support pages and progress reports of June to November 2026, and hardware pages for ISP, SEP, ASC and AGX
- Aurora Silicon: `aurorasilicon.org` announcement of 2026-12-22 and heise coverage
- Apple: M5-Pro and M5-Max newsroom text, M6 product text, support pages 128108, 148299 and 148300
- Texas Instruments: TAS2764 and TAS2770 product pages; SLVUAN1A, revised February 2017

Not reachable: Phoronix coverage, a public N1 wiki page and the Aurora device matrix.

## 18. Evidence and verification status

| Area | Status | Stage B may start |
|---|---|---|
| Per-chip parameters, core classes, GPU identity table | `[DT-VERIFIED]` names, `[COMMUNITY-RE]` offsets | Yes, offline tests |
| Port controller, observing only | `[COMMUNITY-RE]` register set, `[PROVISIONAL]` on Apple parts | Yes, read-only |
| SMC typed keys, battery and lid | `[COMMUNITY-RE]` | Yes, read-only |
| DVFS beyond T8132 | `[UNKNOWN]` windows | Topology only |
| DockChannel input | `[UNKNOWN]` FIFO layout | Probe first |
| USB-C display, USB 3 lanes | `[UNKNOWN]` lane mode | Probe first |
| Internal panel | `[UNKNOWN]` brightness and endpoint map | Probe first |
| Thunderbolt | `[UNKNOWN]` host interface base | Probe first |
| MCA and display audio | Offsets `[COMMUNITY-RE]`, M4 block `[UNKNOWN]` | M1 to M3 offline; no speakers |
| Speakers | `[UNKNOWN]` limits | No |
| ISP, Broadcom Wi-Fi, N1 | `[UNKNOWN]` protocol | No |
| M5 and M6 GPU | `[PROVISIONAL]` | Identity only |
| SEP | `[UNKNOWN]` services | No |

No measurement was taken for this paper. Every `[VERIFIED-HW]` line restates an existing T8132 record.
