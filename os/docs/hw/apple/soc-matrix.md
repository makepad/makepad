---
doc_id: apple.soc-matrix
platform: apple
last_verified: 2026-12-24
revision: 2
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06; public release facts, 2026-12-24"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Apple SoC, GPU and Mac board reference

[COMMUNITY-RE] Core counts describe the cataloged configurations. Board fuses and firmware may expose fewer. P/E architecture names come from DT or ADT. T6050 includes middle cores, and T8152 has three tiers. CPU maxima are published operating points, in MHz, for the recorded configuration. M1 uses Firestorm/Icestorm, M2 Avalanche/Blizzard, M3 Everest/Sawtooth and M4 Donan/Brava; consult the chip row for each cluster.

A stub supplies a system firmware baseline. A board ADT dump at 27.3 establishes a tree at that version. A GPU firmware entry establishes a backend contract for that variant. Early G13 uses 12.3/13.5, G14G also uses 12.4, and later board-specific backends admit 26.x, 27.0 or 27.2. G17C includes 27.3 in its cataloged ABI set. The three columns below keep these distinct. A dash means the source supplies no value. [Chips](catalog/chips.toml) · [GPUs](catalog/gpus.toml) · [Boards](catalog/boards.toml)

[COMMUNITY-RE] Apple describes M5-Pro and M5-Max as two dies joined into one SoC. The catalog's `dies = 1` for them records the device-tree topology in this baseline. Keep the two facts apart: route interrupts and address per-die blocks by the live tree and the interrupt controller's die fields, never by packaging. M6 has two 16-core Neural Engines, recorded as 32 cores. The [M1 to M6 hardware paper](../../../../docs/hw-specs/apple-m1-m6-hardware-paper.md) compares driver coverage and open interfaces for every row.

[COMMUNITY-RE] The four capability columns of the GPU table record what the cataloged driver exposes, so `false` does not mean the silicon lacks a unit. Apple lists a third-generation ray tracing engine and Neural Accelerators on M6, and mesh shading on M5-Pro.

## Chips

| Chip | SoC | P | M | E | P architecture | M architecture | E architecture | Max MHz P/M/E | GPU | ISA | GPU cores | Stub / DT ABI |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| A12Z Bionic (Developer Transition Kit) | T8027 | 4 | — | 4 | Vortex | — | Tempest | unknown / — / unknown | unknown | unknown | — | — |
| M1 | T8103 | 4 | — | 4 | Firestorm | — | Icestorm | 3204 / — / 2064 | G13G | AGX2 | 7, 8 | 13.5 |
| M1 Max | T6001 | 8 | — | 2 | Firestorm | — | Icestorm | 3228 / — / 2064 | G13X | AGX2 | 24, 32 | 13.5 |
| M1 Pro | T6000 | 8 | — | 2 | Firestorm | — | Icestorm | 3228 / — / 2064 | G13X | AGX2 | 14, 16 | 13.5 |
| M1 Ultra | T6002 | 16 | — | 4 | Firestorm | — | Icestorm | 3228 / — / 2064 | G13X | AGX2 | 48, 64 | 13.5 |
| M2 | T8112 | 4 | — | 4 | Avalanche | — | Blizzard | 3504 / — / 2424 | G14G | AGX2 | 8, 10 | 13.5, 27.2 |
| M2 Max | T6021 | 8 | — | 4 | Avalanche | — | Blizzard | 3504 / — / 2424 | G14X | AGX2 | 30, 38 | 13.5 |
| M2 Pro | T6020 | 8 | — | 4 | Avalanche | — | Blizzard | 3504 / — / 2424 | G14X | AGX2 | 16, 19 | 13.5 |
| M2 Ultra | T6022 | 16 | — | 8 | Avalanche | — | Blizzard | 3504 / — / 2424 | G14X | AGX2 | 60, 76 | 13.5 |
| M3 | T8122 | 4 | — | 4 | Everest | — | Sawtooth | 4056 / — / 2748 | G15G | AGX3B | 8, 10 | 26.6, 27.2 |
| M3-Max (14-core CPU) | T6034 | 10 | — | 4 | Everest | — | Sawtooth | 4056 / — / 2568 | unknown | AGX3B | 30 | — |
| M3-Max (16-core CPU) | T6031 | 12 | — | 4 | Everest | — | Sawtooth | 4056 / — / 2568 | G15C | AGX3B | 40 | 27.2 |
| M3-Pro | T6030 | 6 | — | 6 | Everest | — | Sawtooth | 4056 / — / 2748 | G15S | AGX3B | 14, 18 | 27.2 |
| M4 | T8132 | 4 | — | 6 | Donan-P | — | Donan-E | 4464 / — / 2892 | G16G | AGX3B | 8, 10 | 26.6.2, 27.2 |
| M4-Max | T6041 | 12 | — | 4 | Brava-P | — | Brava-E | 4512 / — / 2592 | G16C | AGX3B | 32, 40 | 26.6.2, 27.0.1 |
| M4-Pro | T6040 | 10 | — | 4 | Brava-P | — | Brava-E | 4512 / — / 2592 | G16S | AGX3B | 16, 20 | 26.6.2 |
| M3-Ultra | T6032 | 24 | — | 8 | Everest | — | Sawtooth | 4056 / — / 2568 | unknown | AGX3B | 60, 80 | — |
| M5 | T8142 | 4 | — | 6 | Everest | — | Sawtooth | 4608 / — / 3048 | G17G | AGX3C | 8, 10 | — |
| A18 Pro | T8140 | 2 | — | 4 | Everest | — | Sawtooth | 4044 / — / 2424 | G17P | AGX3B | 5 | — |
| M5-Max | T6050 | 6 | 12 | 0 | Everest | Sawtooth | none | 4608 / 4380 / 0 | G17C | AGX3C | 32, 40 | — |
| M5-Pro | T6050 | 6 | 12 | 0 | Everest | Sawtooth | none | 4608 / 4380 / 0 | G17S | AGX3C | 16, 20 | — |
| M5-Ultra | T6050 | 12 | 24 | 0 | Everest | Sawtooth | none | 4608 / 4380 / 0 | G17D | AGX3C | 64, 80 | — |
| M6 | T8152 | 2 | 4 | 6 | Everest | Sawtooth | Sawtooth | 4788 / unknown / 2940 | G18G | AGX3D | 10, 12 | — |

## GPUs

| ID | ISA | Path | Firmware ABIs | Ray tracing | Mesh | Cooperative matrix | Neural accelerators |
|---|---|---|---|---|---|---|---|
| G13G | AGX2 | agx2 | 12.3, 13.5, 27.2 | false | false | true | false |
| G13X | AGX2 | agx2 | 12.3, 13.5 | false | false | true | false |
| G14G | AGX2 | agx2 | 12.4, 13.5, 27.2 | false | false | true | false |
| G14X | AGX2 | agx2 | 13.5, 27.2 | false | false | true | false |
| G15C | AGX3B | native-agx3 | 27.2 | true | false | true | false |
| G15D | AGX3B | unknown | — | unknown | unknown | unknown | unknown |
| G15G | AGX3B | native-agx3 | 14.8.3, 26.6.2, 27.2 | true | false | true | false |
| G15P | AGX2 | unknown | — | unknown | unknown | false | unknown |
| G15S | AGX3B | native-agx3 | 14.7-14.8, 27.2 | true | false | true | false |
| G16C | AGX3B | unknown | — | unknown | unknown | true | false |
| G16G | AGX3B | native-agx3 | 26.6, 27.2 | true | false | true | false |
| G16P | AGX3B | unknown | — | unknown | unknown | unknown | unknown |
| G16S | AGX3B | unknown | — | unknown | unknown | true | false |
| G17A | AGX3B | unknown | — | unknown | unknown | unknown | unknown |
| G17C | AGX3C | hal300 | 27.0, 27.2, 27.3 | true | true | true | true |
| G17D | AGX3C | hal300 | 27.0 | true | true | true | true |
| G17G | AGX3C | hal300 | 27.0, 27.2 | true | true | true | true |
| G17P | AGX3B | native-agx3 | 26.6, 27.0, 27.2 | true | true | true | false |
| G17S | AGX3C | hal300 | 27.0, 27.2 | true | true | true | true |
| G18G | AGX3D | hal300 | 27.0, 27.2 | false | false | false | true |

## Board reference

| Board | Product | SoC | Chip ID | Model | Panel pixels | Max Hz | Ext. displays | ADT versions |
|---|---|---|---|---|---|---|---|---|
| j180d | Mac Pro M2 Ultra | T6022 | m2-ultra | Mac14,8 | none | 0 | 8 | 13.5, 26.6.2, 27.2, 27.3 |
| j273a | Developer Transition Kit (A12Z, 2020) | T8027 | a12z | unknown | none | 0 | unknown | 11.0.1 |
| j274 | Mac mini M1 | T8103 | m1 | Macmini9,1 | none | 0 | 2 | 11.0.1, 13.5, 26.6.2, 27.2, 27.3 |
| j293 | MacBook Pro 13" M1 | T8103 | m1 | MacBookPro17,1 | 2560x1600 | 60 | 1 | 11.0.1, 26.6.2, 27.2, 27.3 |
| j313 | MacBook Air M1 | T8103 | m1 | MacBookAir10,1 | 2560x1600 | 60 | 1 | 11.0.1, 26.6.2, 27.2, 27.3 |
| j314c | MacBook Pro 14" M1 Max | T6001 | m1-max | MacBookPro18,4 | 3024x1964 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j314s | MacBook Pro 14" M1 Pro | T6000 | m1-pro | MacBookPro18,3 | 3024x1964 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j316c | MacBook Pro 16" M1 Max | T6001 | m1-max | MacBookPro18,2 | 3456x2234 | 120 | 4 | 13.5, 26.6.2, 27.2, 27.3 |
| j316s | MacBook Pro 16" M1 Pro | T6000 | m1-pro | MacBookPro18,1 | 3456x2234 | 120 | 2 | 13.5, 26.2, 26.6.2, 27.2, 27.2.1, 27.3 |
| j375c | Mac Studio M1 Max | T6001 | m1-max | Mac13,1 | none | 0 | 5 | 26.6.2, 27.2, 27.3 |
| j375d | Mac Studio M1 Ultra | T6002 | m1-ultra | Mac13,2 | none | 0 | 5 | 13.5, 26.6.2, 27.2, 27.3 |
| j413 | MacBook Air 13" M2 | T8112 | m2 | Mac14,2 | 2560x1664 | 60 | 1 | 13.5, 26.6.2, 27.2, 27.2.1, 27.3 |
| j414c | MacBook Pro 14" M2 Max | T6021 | m2-max | Mac14,5 | 3024x1964 | 120 | 4 | 13.5, 26.6.2, 27.2, 27.3 |
| j414s | MacBook Pro 14" M2 Pro | T6020 | m2-pro | Mac14,9 | 3024x1964 | 120 | 2 | 13.5, 26.6.2, 27.2, 27.3 |
| j415 | MacBook Air 15" M2 | T8112 | m2 | Mac14,15 | 2880x1864 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j416c | MacBook Pro 16" M2 Max | T6021 | m2-max | Mac14,6 | 3456x2234 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j416s | MacBook Pro 16" M2 Pro | T6020 | m2-pro | Mac14,10 | 3456x2234 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j433 | iMac 24" M3 (2 ports) | T8122 | m3 | Mac15,4 | 4480x2520 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j434 | iMac 24" M3 (4 ports) | T8122 | m3 | Mac15,5 | 4480x2520 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j456 | iMac 24", 4× USB-C M1 | T8103 | m1 | iMac21,1 | 4480x2520 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j457 | iMac 24", 2× USB-C M1 | T8103 | m1 | iMac21,2 | 4480x2520 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j473 | Mac mini M2 | T8112 | m2 | Mac14,3 | none | 0 | 2 | 26.6.2, 27.2, 27.3 |
| j474s | Mac mini M2 Pro | T6020 | m2-pro | Mac14,12 | none | 0 | 3 | 26.6.2, 27.2, 27.3 |
| j475c | Mac Studio M2 Max | T6021 | m2-max | Mac14,13 | none | 0 | 5 | 26.6.2, 27.2, 27.3 |
| j475d | Mac Studio M2 Ultra | T6022 | m2-ultra | Mac14,14 | none | 0 | 8 | 26.6.2, 27.2, 27.3 |
| j493 | MacBook Pro 13" M2 | T8112 | m2 | Mac14,7 | 2560x1600 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j504 | MacBook Pro 14" M3 | T8122 | m3 | Mac15,3 | 3024x1964 | 120 | 1 | 26.6.2, 27.2, 27.3 |
| j514c | MacBook Pro 14" M3-Max (16-core) | T6031 | m3-max-16c | Mac15,8 | 3024x1964 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j514m | MacBook Pro 14" M3-Max (14-core) | T6034 | m3-max-14c | Mac15,10 | 3024x1964 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j514s | MacBook Pro 14" M3-Pro | T6030 | m3-pro | Mac15,6 | 3024x1964 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j516c | MacBook Pro 16" M3-Max (16-core) | T6031 | m3-max-16c | Mac15,9 | 3456x2234 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j516m | MacBook Pro 16" M3-Max (14-core) | T6034 | m3-max-14c | Mac15,11 | 3456x2234 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j516s | MacBook Pro 16" M3-Pro | T6030 | m3-pro | Mac15,7 | 3456x2234 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j575c | Mac Studio M4-Max | T6041 | m4-max | Mac16,9 | none | 0 | 5 | 26.6.2, 27.2, 27.3 |
| j575d | Mac Studio M3-Ultra | T6032 | m3-ultra | Mac15,14 | none | 0 | 8 | 26.6.2, 27.2, 27.3 |
| j604 | MacBook Pro 14" M4 | T8132 | m4 | Mac16,1 | 3024x1964 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j613 | MacBook Air 13" M3 | T8122 | m3 | Mac15,12 | 2560x1664 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j614c | MacBook Pro 14" M4-Max | T6041 | m4-max | Mac16,6 | 3024x1964 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j614s | MacBook Pro 14" M4-Pro | T6040 | m4-pro | Mac16,8 | 3024x1964 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j615 | MacBook Air 15" M3 | T8122 | m3 | Mac15,13 | 2880x1864 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j616c | MacBook Pro 16" M4-Max | T6041 | m4-max | Mac16,5 | 3456x2234 | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j616s | MacBook Pro 16" M4-Pro | T6040 | m4-pro | Mac16,7 | 3456x2234 | 120 | 2 | 26.6.2, 27.0, 27.2, 27.2.1, 27.3 |
| j623 | iMac 24" M4 (2 ports) | T8132 | m4 | Mac16,2 | 4480x2520 | 60 | 1 | 26.6.2, 27.2, 27.3 |
| j624 | iMac 24" M4 (4 ports) | T8132 | m4 | Mac16,3 | 4480x2520 | 60 | 2 | 26.6.2, 27.2, 27.3 |
| j700 | MacBook Neo | T8140 | a18-pro | Mac17,5 | 2408x1506 | 60 | 1 | 26.6.2, 27.2, 27.2.1, 27.3 |
| j704 | MacBook Pro 14" M5 | T8142 | m5 | Mac17,2 | 3024x1964 | 120 | 2 | 26.6.2, 27.2, 27.3 |
| j713 | MacBook Air 13" M4 | T8132 | m4 | Mac16,12 | 2560x1664 | 60 | 2 | 26.6.2, 27.2, 27.3 |
| j714c | MacBook Pro 14" M5-Max | T6050 | m5-max | Mac17,7 | unknown | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j714s | MacBook Pro 14" M5-Pro | T6050 | m5-pro | Mac17,9 | 3024x1964 | 120 | 3 | 26.6.2, 27.2, 27.3 |
| j715 | MacBook Air 15" M4 | T8132 | m4 | Mac16,13 | 2880x1864 | 60 | 2 | 26.6.2, 27.2, 27.3 |
| j716c | MacBook Pro 16" M5-Max | T6050 | m5-max | Mac17,6 | unknown | 120 | 4 | 26.6.2, 27.2, 27.3 |
| j716s | MacBook Pro 16" M5-Pro | T6050 | m5-pro | Mac17,8 | 3456x2234 | 120 | 3 | 26.6.2, 27.2, 27.3 |
| j773g | Mac mini M4 | T8132 | m4 | Mac16,10 | none | 0 | 3 | 26.6.2, 27.2, 27.3 |
| j773s | Mac mini M4-Pro | T6040 | m4-pro | Mac16,11 | none | 0 | 3 | 26.6.2, 27.2, 27.3 |
| j775c | Mac Studio M5-Max | T6050 | m5-max | Mac17,14 | none | 0 | 5 | 27.2, 27.3 |
| j775d | Mac Studio M5-Ultra | T6050 | m5-ultra | Mac17,15 | none | 0 | 8 | 27.2, 27.3 |
| j804 | MacBook Pro 14" M6 | T8152 | m6 | Mac18,1 | 3024x1964 | 120 | 2 | 27.2, 27.3 |
| j813 | MacBook Air 13" M5 | T8142 | m5 | Mac17,3 | 2560x1664 | 60 | 2 | 26.6.2, 27.2, 27.3 |
| j815 | MacBook Air 15" M5 | T8142 | m5 | Mac17,4 | 2880x1864 | 60 | 2 | 26.6.2, 27.2, 27.3 |
| j833ct | iMac 24" M6 | T8152 | m6 | Mac18,2 | 4480x2520 | 60 | 2 | 27.2, 27.3 |
| j873g | Mac mini M6 | T8152 | m6 | Mac18,5 | none | 0 | 3 | 27.2, 27.3 |
| j873s | Mac mini M5-Pro | T6050 | m5-pro | Mac17,16 | none | 0 | 3 | 27.2, 27.3 |
| k114c | MacBook Pro 14" M5-Max (OLED) | T6050 | m5-max | Mac17,11 | 3024x1986 | 120 | 4 | 27.2, 27.3 |
| k114s | MacBook Pro 14" M5-Pro (OLED) | T6050 | m5-pro | Mac17,13 | 3024x1986 | 120 | 3 | 27.2, 27.2.1, 27.3 |
| k116c | MacBook Pro 16" M5-Max (OLED) | T6050 | m5-max | Mac17,10 | 3472x2266 | 120 | 4 | 27.2, 27.3 |
| k116s | MacBook Pro 16" M5-Pro (OLED) | T6050 | m5-pro | Mac17,12 | 3472x2266 | 120 | 3 | 27.2, 27.3 |

## Open Unknowns & Active RE Frontier

[UNKNOWN] T6034 and T6032 lack confirmed Mesa identities. The A12Z transition kit has no sourced GPU mapping, clock ceiling or boot contract in this baseline. J714c/J716c lack a sourced panel resolution. Two entries need a live check: the interrupt die count of an M5-Pro or M5-Max, and the ProRes block on base T8132, which Apple lists and the [T8132 media card](../../../../docs/hw-specs/apple-m4-ave-avd.md) did not find as a node. Preserve unknowns until a matching SKU and firmware dump settle them.

## Revision Log

- 2026-12-24 · r2 · Set the M6 iMac to two external displays from Apple's specification, separated packaging dies from tree topology, and scoped the GPU capability columns.
- 2026-12-06 · r1 · Recorded the SoC, GPU and board baseline including the historical DTK.
