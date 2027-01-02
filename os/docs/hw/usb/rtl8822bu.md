---
doc_id: usb.rtl8822bu
platform: usb
last_verified: 2026-12-30
revision: 6
confidence: COMMUNITY-RE
upstream_baseline: "Public rtw88 RTL8822B interface constants (chip, MAC, PHY, TX, firmware, coexistence and USB interface files), public USB descriptor captures, USB 2.0 / 3.x and IEEE 802.11-2020, surveyed 2026-12-25, 2026-12-29 and 2026-12-30; live Archer T3U 2357:012d bench telemetry on MakepadOS 2026-12-29 and 2026-12-30"
applies_to: "Realtek RTL8822BU / RTL8812BU 802.11ac 2x2 USB adapters, including TP-Link Archer T3U 2357:012d"
---

# Realtek RTL8822BU USB Wi-Fi interface

## Evidence and clean-room scope

[COMMUNITY-RE] Unless a paragraph or table carries another tag, its register
offsets, field positions and wire layouts come from the publicly documented
interface constants of the rtw88 driver family, which is dual-licensed with a
permissive BSD-3-Clause option. Only interoperability facts were recorded.
Names in capitals are labels for those registers. Queue maps, page numbers and
combined register values were recomputed here from the individual fields.

[VERIFIED-HW] applies only to the statements that carry it, all from one Archer
T3U (cut D, high speed). Enumeration, EFUSE, firmware boot, reception and, with
the antenna granted to WLAN, transmission on both bands work there. An
association has not been tried yet.

[PROVISIONAL] An implementer works from this file, the USB and IEEE 802.11
standards and telemetry from an owned adapter, without opening the surveyed
driver. If a value is missing here, extend this specification in a separate
analysis session. The implementation session leaves the gap open.

All registers and descriptor words are little-endian. `0x1103[3:0]` means bits
3 to 0 of the byte at `0x1103`. A 32-bit register such as `0x0100` can also be
accessed through its bytes `0x0100` to `0x0103`. "Set" and "clear" are
read-modify-write operations that preserve the other bits.

## USB identification and revisions

| USB VID:PID | Product | Evidence |
|---|---|---|
| `2357:012d` | TP-Link Archer T3U v1 | [COMMUNITY-RE] Driver ID table and [product inventory](https://techinfodepot.shoutwiki.com/wiki/TP-LINK_Archer_T3U), chip RTL8812BU |
| `2357:0138` | TP-Link Archer T3U Plus v1 | [COMMUNITY-RE] Driver ID table and [product inventory](https://techinfodepot.shoutwiki.com/wiki/TP-LINK_Archer_T3U_Plus), chip RTL8812BU |
| `2357:012e` | TP-Link Archer T3U Nano | [COMMUNITY-RE] In the ID table without a model name. A user's descriptor capture supplies the name. |
| `2357:0115` | TP-Link Archer T4U v3 | [COMMUNITY-RE] Driver ID table |
| `2357:0116`, `2357:0117` | TP-Link, model not stated | [COMMUNITY-RE] Driver ID table |
| `0bda:b812`, `0bda:b82c` | Realtek reference IDs | [COMMUNITY-RE] Driver ID table |
| `0bda:b81a`, `0bda:2102` | Realtek IDs | [COMMUNITY-RE] Driver ID table |
| `7392:b822`, `7392:c822`, `7392:d822`, `7392:e822`, `7392:f822` | Edimax | [COMMUNITY-RE] Driver ID table |
| `0b05:1841`, `0b05:184c`, `0b05:19aa`, `0b05:1870`, `0b05:1874` | ASUS | [COMMUNITY-RE] Driver ID table |
| `2001:331c`, `2001:331e`, `2001:331f`, `2001:3322` | D-Link | [COMMUNITY-RE] Driver ID table |
| `13b1:0043`, `13b1:0045`, `0846:9055` | Linksys, Netgear A6150 | [COMMUNITY-RE] Driver ID table |
| `20f4:808a`, `20f4:805a`, `056e:4011` | TRENDnet, ELECOM | [COMMUNITY-RE] Driver ID table |
| `2c4e:0107`, `2c4e:010a`, `0411:03d0`, `0411:03d1` | Mercusys, Buffalo | [COMMUNITY-RE] Driver ID table |
| `0e66:0025`, `04ca:8602` | Hawking, LiteOn | [COMMUNITY-RE] Driver ID table |

[COMMUNITY-RE] RTL8812BU is the Wi-Fi-only marketing name for the same
programming interface. The matching interface has class, subclass and protocol
`ff/ff/ff`. Match that triple as well as VID:PID, because combination parts
can expose separate Bluetooth interfaces.

[UNKNOWN] No source surveyed shows an Archer T3U v2 or v3 with a different
chip, and none rules it out. The product inventory warns that several
revisions exist. Reports that call `2357:0138` a "T3U v2" conflict with the ID
table, which calls it T3U Plus v1.

[PROVISIONAL] Treat VID:PID as a candidate only. Before the first register
write, require the vendor interface, one bulk IN endpoint, two to four bulk
OUT endpoints and a plausible chip identity word (see the power section). A
TP-Link product with an unlisted PID, or a listed PID that fails these checks,
is an unsupported hardware revision. Report its VID:PID, `bcdDevice` and
identity word, then release the interface without a power-on attempt.

### Endpoints and link speed

[COMMUNITY-RE] Two public descriptor captures agree on the endpoint layout.
Both show one configuration, one interface and five endpoints.

| Endpoint | Type | `0bda:b812` at SuperSpeed | `2357:012e` at high speed |
|---|---|---|---|
| `0x84` IN | Bulk, receive | 1024 bytes, `bMaxBurst` 3 | 512 bytes |
| `0x05` OUT | Bulk, transmit | 1024 bytes, `bMaxBurst` 3 | 512 bytes |
| `0x06` OUT | Bulk, transmit | 1024 bytes, `bMaxBurst` 3 | 512 bytes |
| `0x08` OUT | Bulk, transmit | 1024 bytes, `bMaxBurst` 3 | 512 bytes |
| `0x87` IN | Interrupt | 64 bytes, interval 3 | 64 bytes, interval 3 |

[COMMUNITY-RE] The captures reported `bcdUSB` 3.00 and 2.10 respectively.
`bMaxBurst` 3 permits four packets per burst. The high-speed device requested
500 mA. The interrupt endpoint is unused by the surveyed data path.

[UNKNOWN] No descriptor capture of `2357:012d` was found. Discover addresses,
packet sizes and bursts from the live descriptors, never from this table.
A SuperSpeed-capable adapter can enumerate at high speed and must still work.

[COMMUNITY-RE] Bulk OUT endpoints are numbered in **descriptor order**. Index
0 is the HIGH DMA class, 1 NORMAL, 2 LOW and 3 EXTRA. Queues map as follows.

| Bulk OUT count | VO | VI | BE | BK | MGMT | HI, beacon, H2C | `TXDMA_PQ_MAP` queue bits |
|---|---|---|---|---|---|---|---|
| 2 | 1 | 1 | 1 | 0 | 0 | 0 | `0xfea0` |
| 3 | 1 | 1 | 2 | 2 | 0 | 0 | `0xf5a0` |
| 4 | 1 | 1 | 2 | 2 | 3 | 0 | `0xc5a0` |

The endpoint that receives a frame must agree with both its descriptor `QSEL`
and the register map. A mismatch can strand FIFO pages.

### Optional SuperSpeed mode switch

[COMMUNITY-RE] The byte at `0x00ff` reads `0x20` when the device runs at
SuperSpeed. EFUSE logical byte `0x06` bit 7 advertises a software switch from
USB 2 to USB 3. The switch uses `PAD_CTRL2` (`0x00c4`): bits 19:18 select the
mode (1 is USB 2, 2 is USB 3), bit 20 reports transition support, bit 16
enables resume and bit 17 prevents chip-off. The device leaves the bus and
enumerates again.

[PROVISIONAL] Leave this switch out of first bring-up. High speed is enough to
prove association and traffic. A failed switch can look like a disconnect loop.

## Register access over endpoint zero

[COMMUNITY-RE] Registers use device-recipient vendor control transfers.

| Setup field | Read | Write |
|---|---|---|
| `bmRequestType` | `0xc0` | `0x40` |
| `bRequest` | `0x05` | `0x05` |
| `wValue` | 16-bit register address | 16-bit register address |
| `wIndex` | `0x0000` | `0x0000` |
| `wLength` | 1, 2 or 4 | 1, 2 or 4 |
| Data | Little-endian value | Little-endian value |
| Reference time limit | 1000 ms | 500 ms |

[COMMUNITY-RE] `wValue` spans `0x0000` to `0xffff`. The populated ranges are
the MAC and system block (`0x0000` to `0x07ff`), baseband (`0x0800` to
`0x1fff`, shared with extended MAC registers from `0x1000`), RF read windows
(`0x2800` and `0x2c00`) and USB-local registers (`0xfe00` and above).
[PROVISIONAL] Align an access to its own width. Unlisted addresses are
undefined and should not be swept with writes.

[COMMUNITY-RE] On this chip every access, read or write, to `0x0000` to
`0x00ff` or `0x1000` to `0x10ff` is followed by one extra one-byte vendor
write to `0x04e0`. Its data byte is the least significant byte just transferred.
Other addresses need no such companion write.

[PROVISIONAL] The reference access path performs no automatic retry. A read of
an ordinary configuration register can be repeated a small number of times. Do
not blindly repeat writes that start an operation, clear a flag, advance a
mailbox or touch a FIFO. After a timeout or stall, read the register back when
that is safe. Otherwise restart from power-off. Treat a disconnect as final for
the device instance. Serialize register transactions and indirect sequences.

## Chip identity, power and reset

### Identity

| Register | Field | Meaning |
|---|---|---|
| `SYS_CFG1` `0x00f0` | 15:12 | Cut: 0 is A, 1 is B, 2 is C, 3 is D, and so on |
| | 19:16 | Vendor code |
| | 23 | Set on test silicon, clear on production silicon |
| | 27 | Set for 2T2R, clear for 1T1R |
| `SYS_CFG2` `0x00fc` | 7:0 | [PROVISIONAL] Chip ID candidate, `0x0a` for RTL8822B |
| `SYS_CFG2` byte 3, `0x00ff` | 7:0 | `0x20` at SuperSpeed |

[PROVISIONAL] The `0x0a` chip ID was not corroborated by the survey. Log it and
bit 23 on the first owned device before making either a hard check.
All-zero, all-one and `0xeaeaeaea`-style words indicate an absent or
powered-down block. An Archer T3U should report 2T2R.

### Configuration before power-on

[COMMUNITY-RE] Perform this preparation first.

1. Write 0 to `RSV_CTRL` byte `0x001c`.
2. Set `PAD_CTRL1` (`0x0064`) bits 29:28. Clear `LED_CFG` (`0x004c`) bits
   26:25. Set `GPIO_MUXCFG` (`0x0040`) bit 2. This gives the WLAN block control
   of the front-end pins.
3. Clear `SYS_FUNC_EN` (`0x0002`) bits 1:0, `RF_CTRL` (`0x001f`) bits 2:0 and
   `WLRF1` (`0x00ec`) bits 26:24. Baseband and RF are now in reset.

[COMMUNITY-RE] The MAC is off when `CR` (`0x0100`) byte 0 reads `0xea`, or
when `0x00f5` bit 0 is set. Otherwise it is on. If firmware is still present
(`MCUFW_CTRL` 16-bit value `0xc078`), toggle bit 7 of the USB power request
byte `0xfe58` before this test. If the MAC is already on, perform a complete
power-off, repeat the preparation and power on once. A warm handoff is common
because USB devices keep state across a host restart.

### USB power-on transitions

[COMMUNITY-RE] The steps are ordered. Polls repeat at 50 µs intervals with a
one-second budget. A missed poll fails the power-on. Steps for PCIe and SDIO
variants are omitted.

| Stage | Transaction |
|---|---|
| Leave disabled state | Clear `0x004a[0]`. Clear `0x0005` bits 7, 4 and 3. |
| Core supply | Clear `0x0012[1]`, set `0x0012[0]`, set `0x0020[0]`, wait 1 ms, clear `0x0000[5]`. |
| Clock and power ready | Clear `0x0005[4:2]`. Poll `0x0006[1]` until 1. |
| USB and wake gates | Write `0xff1a = 0x00`. Set `0x0006[0]`. Clear `0x0005[7]`, then `0x0005[4:3]`. Set `0x10c3[0]`. |
| MAC enable | Set `0x0005[0]`. Poll `0x0005[0]` until hardware clears it. |
| Oscillator settings | Set `0x0020[3]`. On cut C only, write `0x10a8 = 0x00`, `0x10a9 = 0xef`, `0x10aa = 0x0c`. Then write `0x0029 = 0xf9`, clear `0x0024[2]`, set `0x00af[5]`. |

[COMMUNITY-RE] After the sequence, clear `0x00f5[0]`. Then enable the system
blocks:

1. Set bits 16 and 8 of `CPU_DMEM_CON` (`0x1080`): platform out of reset and
   download DMA enabled.
2. Set the bits of `0xdc` in byte `0x0003`.
3. Replace `0x1103[3:0]` with `0xc`.
4. If `MCUFW_CTRL` (`0x0080`) bit 20 is set, clear it and clear `GPIO_MUXCFG`
   bit 19. This detaches the boot flash path.

[PROVISIONAL] The meanings of the oscillator bytes are not documented. They are
power-sequence constants, so apply them as listed and only for the cut named.

### Power-off and detach

[COMMUNITY-RE] Power-off runs two ordered stages.

| Stage | Transaction |
|---|---|
| Quiesce | Clear `0x0093[3]`. Write 0 to `0x001f` and `0x00ef`. Write `0xff1a = 0x30`. Clear `0x0049[1]`. Set `0x0006[0]`. Clear `0x0002[1]` and `0x10c3[0]`. |
| MAC off | Set `0x0005[1]`. Poll `0x0005[1]` until 0. Clear `0x0020[3]`. Set `0x0000[5]`. |
| Disable | Write `0x0007 = 0x20`. Clear `0x0067[5]`, `0x004a[0]` and `0x0081[7:6]`. Set `0x0005[3]` and clear `0x0005[4]`. Clear `0x0090[1]`. |

[PROVISIONAL] Stop new transmissions, cancel bulk IN transfers and wait for
their completions before the quiesce stage. Do not issue register transfers
after a physical detach. Free transfer memory only once the host controller
returns it. Assume nothing about chip state on re-attachment.

### MAC start order

[COMMUNITY-RE] The dependency order is as follows. Revision 3 placed the MAC
start table before the MAC configuration. That was wrong.

1. Power on, then download firmware, including the save and restore of the
   arbiter word described there.
2. Map queues, load the page allocation, set up the H2C queue.
3. Configure the MAC ("MAC timing and protocol configuration"), then PHY status
   and the USB DMA settings.
4. Release baseband and RF. Clear `0x0808[29:28]`.
5. Apply the profile's start tables in the order MAC (kind 1), baseband, AGC,
   RF path A, RF path B.
6. Write the crystal value, set `0x0808[29:28]`, configure the TRX paths and RF
   mode table, set the energy-detect registers, then the RFE pin muxing.
7. Start bulk IN and send the two information packets.
8. **Set up the antenna arbiter and grant the antenna to WLAN.** This is
   required on boards without Bluetooth too.
9. Write the final `RCR`, set the port address, tune, write TX power, transmit.

[COMMUNITY-RE] The MAC start table therefore has the last word where it overlaps
step 3: `0x0502`, `0x0506`, `0x0512`, `0x0514`, `0x0516`, `0x06a2` and `0x07da`
keep the profile's values. It also supplies registers that step 3 never writes,
among them the AIFS and contention windows, `0x0420`, `0x0421`, `0x0525`,
`0x0551` and the response rate set `0x0440` to `0x0442`.
[VERIFIED-HW] Omitting that table did not free the stuck queues, so the order
alone does not explain them.

`CR` (`0x0100`) enables the engines.

| Bit | Function | Bit | Function |
|---|---|---|---|
| 0 | Host TX DMA | 5 | Scheduler |
| 1 | Host RX DMA | 6 | MAC transmitter |
| 2 | TX DMA | 7 | MAC receiver |
| 3 | RX DMA | 8 | Software beacon queue |
| 4 | Protocol engine | 9 | Hardware security engine |

Bits 17:16 are the port 0 network type. For queue mapping, write
`TXDMA_PQ_MAP` (`0x010c`), then write `CR = 0`, then `CR = 0xff`, then write
bit 31 to `H2CQ_CSR` (`0x1330`) and set `TXDMA_PQ_MAP` bit 0. The map holds
two-bit classes for VO (5:4), VI (7:6), BE (9:8), BK (11:10), MGMT (13:12) and
HIGH (15:14). Classes are 0 EXTRA, 1 LOW, 2 NORMAL and 3 HIGH.
[PROVISIONAL] Without a valid PHY profile use `CR = 0xbf`, which leaves the MAC
transmitter off.

### TX FIFO pages

[COMMUNITY-RE] The TX FIFO is 262144 bytes, in 2048 pages of 128 bytes. The RX
FIFO is 24576 bytes. The top 52 TX pages are reserved.

| First page | Pages | Use |
|---|---|---|
| 0 | 1996 | Transmit queues |
| 1996 | 8 | Host reserved pages |
| 2004 | 24 | H2C extra information |
| 2028 | 8 | H2C static information |
| 2036 | 8 | H2C packet queue |
| 2044 | 4 | Firmware transmit buffer |

| Bulk OUT count | HIGH | NORMAL | LOW | EXTRA | Gap | Public pages |
|---|---|---|---|---|---|---|
| 2 | 64 | 64 | 0 | 0 | 1 | 1867 |
| 3 | 64 | 64 | 64 | 0 | 1 | 1803 |
| 4 | 64 | 64 | 64 | 64 | 1 | 1739 |

[COMMUNITY-RE] Apply the allocation in this order.

1. Write 16-bit counts: HIGH to `0x0230`, LOW to `0x0234`, NORMAL to `0x0238`,
   EXTRA to `0x023c`, public to `0x0240`. The upper half of each register
   reports the pages now available.
2. Set bit 31 of `RQPN_CTRL_2` (`0x022c`) to load the counts.
3. Write boundary page 1996 as a 16-bit value to `0x0204`. Set bit 20 of
   `FWHW_TXQ_CTRL` (`0x0420`). Write 1996 to `0x0424`, `0x0206` and `0x0456`.
4. Write `RXFF_BNDY` (`0x011c`) with 24319 (`0x5eff`). This is the FIFO size
   less a 256-byte C2H area, less one.
5. For USB, place the maximum of 3 aggregated descriptors in `0x0208[7:4]` and
   byte `0x020b`, and set `TXDMA_OFFSET_CHK` (`0x020c`) bit 9.
6. Set `0x0208[0]` to build the linked page list. Poll it until 0, with at most
   1000 polls at 10 µs nominal spacing. Then write 0 to `0x0103`.

[COMMUNITY-RE] For the H2C packet queue, preserve bits 31:18 and set bits
17:0. `0x0244` and `0x024c` take the start `0x3fa00`. `0x0248` takes the end
`0x3fe00`. Set `0x0254[1:0]` to 1, then set `0x0254[2]`, then set `0x020d[7]`.
The low 18 bits of the read pointer (`0x10d0`) and write pointer (`0x10d4`)
must then be equal, which means the queue is empty.

### USB DMA settings

| Register | Setting |
|---|---|
| `RXDMA_MODE` `0x0290`, byte | Bit 1 set, burst count 3:2 set to 3, burst size 5:4 set to 0 for 1024, 1 for 512, 2 for 64. This gives `0x0e` at SuperSpeed, `0x1e` at high speed. |
| `TXDMA_OFFSET_CHK` `0x020c` | Bit 9 set, drop malformed data |
| `RXDMA_AGG_PG_TH` `0x0280` | Size threshold 7:0, timeout 15:8, bit 31 clear |
| `TXDMA_PQ_MAP` `0x010c` | Bit 2 enables receive aggregation |

[COMMUNITY-RE] The reference aggregation setting at both speeds is size `0x05`
and timeout `0x20`. The disabled setting is size 0 and timeout 1.
[UNKNOWN] The units of these fields are not documented.
[PROVISIONAL] A receive parser must accept several packets per transfer whether
or not aggregation was requested.

## EFUSE

### Physical read

[COMMUNITY-RE] The physical array holds 1024 bytes. `EFUSE_CTRL` (`0x0030`)
has data in bits 7:0, address in bits 17:8 and a flag in bit 31. For each byte:
write the address with the flag clear, poll until hardware sets the flag, then
take bits 7:0. Select the Wi-Fi bank first by writing 0 to
`LDO_EFUSE_CTRL` (`0x0034`) bits 9:8, and clear `0x0037[7]` so that the 2.5 V
programming supply is off. A 100 ms budget per byte is generous.

[PROVISIONAL] No separate access grant is used on this chip in the reference.
Related parts have a gate byte at `0x00cf`. Never write a grant, never enable
the programming supply and never write the data field. EFUSE programming is
irreversible and outside this specification.

### Logical decode

[COMMUNITY-RE] The logical map is 768 bytes, initially all `0xff`. Decode
starts at physical address 0. [PROVISIONAL] The last 96 physical bytes are a
protected area. Exclude them, which leaves 928 bytes to decode.

| Header form | Condition | Block | Word enables |
|---|---|---|---|
| End | First byte `0xff` | | |
| Two-byte | First byte bits 4:0 equal `0x0f` | Bits 2:0 from first byte 7:5, bits 6:3 from second byte 7:4 | Second byte 3:0 |
| One-byte | Otherwise | First byte 7:4 | First byte 3:0 |

A two-byte form whose second byte is `0xff` also ends the map. Word enables are
**active low**. For each clear bit `w` from 0 to 3, two data bytes follow and
belong at logical offset `block * 8 + w * 2`. A set bit consumes no data.
Later records replace earlier ones. Reject the map if a record would pass the
physical limit or logical byte 767.

### Logical offsets

| Offset | Size | Field |
|---|---|---|
| `0x000` | 2 | Map identifier |
| `0x006` | 1 | Bit 7: USB mode switch supported |
| `0x010` | 4 × 42 | TX power base indices, one record per RF path. Paths A and B are the first two. |
| `0x0b8` | 1 | Channel plan |
| `0x0b9` | 1 | Crystal capacitance, bits 5:0 |
| `0x0ba` | 1 | Thermal meter baseline |
| `0x0bc` | 1 | Power amplifier type |
| `0x0bd` | 2 | 2.4 GHz low-noise amplifier types |
| `0x0bf` | 2 | 5 GHz low-noise amplifier types |
| `0x0c1` | 1 | RF board option |
| `0x0c2` | 1 | RF feature option |
| `0x0c3` | 1 | Bluetooth setting, bit 0 means shared antenna |
| `0x0c4` | 2 | Map version, customer ID |
| `0x0c6` | 2 | TX baseband swing, 2.4 GHz then 5 GHz |
| `0x0c8` | 1 | TX power calibration rate |
| `0x0c9` | 1 | Antenna option |
| `0x0ca` | 1 | RFE type |
| `0x0cb` | 2 | Country code |
| `0x100` | 1 | USB vendor ID, low byte |
| `0x102` | 1 | USB product ID, low byte |
| `0x107` | 6 | **USB MAC address**, in transmission order |

[PROVISIONAL] The vendor and product entries are described as single bytes with
a gap. They are probably the low halves of 16-bit fields at `0x100` and
`0x102`. Compare them with the enumerated IDs. The PCIe and SDIO variants
store the MAC address elsewhere, so those offsets must not be used as
fallbacks. Reject an all-zero, all-one or multicast address and generate a
locally administered one.

[COMMUNITY-RE] An erased byte (`0xff`) means 0 for crystal capacitance,
amplifier types, board option and swing settings, and `0x7f` for channel plan.
[UNKNOWN] The behavior for an erased RFE type is not established. Known board
types are 2 (external front end), 3 and 5 (integrated front end with external
parts). The type fitted to the Archer T3U needs an EFUSE read.
[PROVISIONAL] Refuse to transmit when the type is erased or absent from the PHY
profile. A wrong antenna-switch setting can drive power into the wrong port.

[COMMUNITY-RE] Each 42-byte power record is laid out as follows. All
differences are signed four-bit values.

| Record offset | Size | Content |
|---|---|---|
| 0 | 6 | 2.4 GHz CCK base index for six channel groups |
| 6 | 5 | 2.4 GHz 40 MHz base index for five groups |
| 11 | 1 | One-stream difference: OFDM 3:0, 20 MHz 7:4 |
| 12 | 2 | Two-stream difference: 20 MHz 3:0, 40 MHz 7:4. Next byte: CCK 3:0, OFDM 7:4 |
| 14 | 4 | The same for three and four streams, unused here |
| 18 | 14 | 5 GHz 40 MHz base index for fourteen groups |
| 32 | 1 | One-stream difference: OFDM 3:0, 20 MHz 7:4 |
| 33 | 1 | Two-stream difference: 20 MHz 3:0, 40 MHz 7:4 |
| 34 | 4 | Three- and four-stream differences, unused here |
| 38 | 1 | One-stream VHT difference: 160 MHz 3:0, 80 MHz 7:4 |
| 39 | 1 | Two-stream VHT difference: 160 MHz 3:0, 80 MHz 7:4 |
| 40 | 2 | Three- and four-stream VHT differences, unused here |

[COMMUNITY-RE] The base-index groups cover these center channels.

| 2.4 GHz group | Channels | 5 GHz group | Channels | 5 GHz group | Channels |
|---|---|---|---|---|---|
| 0 | 1–2 | 0 | 36–42 | 7 | 124–130 |
| 1 | 3–5 | 1 | 44–50 | 8 | 132–138 |
| 2 | 6–8 | 2 | 52–58 | 9 | 140–144 |
| 3 | 9–11 | 3 | 60–64 | 10 | 149–155 |
| 4 | 12–14 | 4 | 100–106 | 11 | 157–161 |
| 5, CCK only | 14 | 5 | 108–114 | 12 | 165–171 |
| | | 6 | 116–122 | 13 | 173–177 |

[PROVISIONAL] Radiated power also depends on regulatory limits and per-rate
offsets. A base index alone is not a legal limit.

## Firmware download

### External image boundary

[PROVISIONAL] MakepadOS reads the MCU image from
`/firmware/rtw88/rtw8822b_fw.bin`. The file is **external, supplied by the user
and never bundled**. It must not be committed, embedded in an executable or
shipped inside an installer or a release image. The driver never fetches it. A
host tool may, when the user asks for it at install time (see "Boundary for PHY
tables"). If it is missing, report the expected path and leave the adapter
powered off. Logs may contain its size and version but no contents.

[COMMUNITY-RE] The RTL8822B MCU is the later "3081" WLAN CPU. It is **not** the
8051 core of older Realtek parts. The older download-page window and its
checksum-report handshake (`FWDL_CHK_RPT` at `0x0080[2]`) do not apply. This
chip uses reserved-page upload, an on-chip DMA channel and the bits below.

### Image layout

| Offset | Size | Header field |
|---|---|---|
| `0x00` | 2 | Signature |
| `0x02` | 1 | Category |
| `0x03` | 1 | Function |
| `0x04` | 2 | Version |
| `0x06` | 1 | Subversion |
| `0x07` | 1 | Subindex |
| `0x0c` | 4 | Feature flags |
| `0x10` | 4 | Build month, day, hour, minute, one byte each |
| `0x14` | 2 | Build year |
| `0x18` | 1 | Memory use, bit 4 means EMEM is present |
| `0x1c` | 2 | H2C format version |
| `0x20` | 4 | DMEM address |
| `0x24` | 4 | DMEM size |
| `0x30` | 4 | IMEM size |
| `0x34` | 4 | EMEM size |
| `0x38` | 4 | EMEM address |
| `0x3c` | 4 | IMEM address |

[COMMUNITY-RE] The header is 64 bytes. DMEM, IMEM and optional EMEM follow in
that order. Each stored section has 8 checksum bytes that its size field does
**not** include. Treat EMEM size as 0 when the memory-use bit is clear. The
file length must equal 64 plus every present section with its checksum bytes.
Clear bit 31 of each load address. Usual bases are `0x00030000` for IMEM,
`0x00100000` for EMEM and `0x00200000` for DMEM.

[PROVISIONAL] Use checked arithmetic and reject a length mismatch before
touching the device. [UNKNOWN] The survey did not establish the required
signature value. Log it without treating it as authentication.

### MCU control register

`MCUFW_CTRL` is at `0x0080`.

| Bit | Meaning |
|---|---|
| 0 | Download mode enabled |
| 3, 4 | IMEM downloaded, IMEM checksum good |
| 5, 6 | DMEM downloaded, DMEM checksum good |
| 13:12 | CPU clock selection, ignored in the ready test |
| 14 | Host finished the download (`FW_DW_RDY`) |
| 15 | Firmware initialized (`FW_INIT_RDY`) |

Ready means `(value & 0xcfff) == 0xc078` on the low 16 bits.

### Download sequence

[COMMUNITY-RE] The steps are ordered.

1. Hold the CPU: clear `0x0003[2]`, then clear `0x001d[0]`.
2. Save `0x010d`, `0x0100` (one byte), `0x0230` (16 bits), `0x022c` (32 bits)
   and `0x0550` (one byte). Before step 1, also read and keep arbiter word
   `0x38` through its indirect window (see the arbiter section).
3. Prepare the upload path: write `0x010d = 0xc0`, `0x0100 = 0x05`,
   `0x1330 = 0x80000000`, `0x0230 = 0x0200`. Set `0x022c[31]`. In `0x0550`,
   clear bit 3 and set bit 4.
4. Pulse resets: clear `0x1082[0]` and `0x0009[6]`, then set both. [PROVISIONAL]
   This reset is the likely reason why arbiter word `0x38` must be restored.
   [VERIFIED-HW] On the bench the word kept its value across the download.
5. Write 16-bit `MCUFW_CTRL` as its old value masked with `0x3800`, plus bit 0.
6. For DMEM, IMEM and then EMEM, set bit 25 of the DMA control register once.
   Then move the section, including its 8 checksum bytes, in chunks of at most
   4096 bytes. Each chunk is one reserved-page upload to page 0 followed by one
   DMA transfer.
7. After each section, test the DMA checksum status. On success set that
   section's two bits in byte `0x0080`. EMEM uses the IMEM pair, because the
   choice depends on the address being below `0x00200000`.
8. Restore the saved registers. Restore `0x1330` by writing bit 31 again.
9. Write bit 2 to `TXDMA_STATUS` (`0x0210`) to clear a page overflow.
10. If bits 6 and 4 of `MCUFW_CTRL` are both set, set bit 14 and clear bit 0.
11. Release the CPU: set `0x001d[0]`, then set `0x0003[2]`.
12. Write the whole kept value back to arbiter word `0x38`, after the CPU
    release and before the ready poll. A failed indirect access, on the save or
    on the restore, fails the download.
13. Poll for ready.

[COMMUNITY-RE] On failure, clear `MCUFW_CTRL` bit 0 and set `0x0003[2]`. A
ready timeout with `0x10fc & 0xffffff00` equal to `0xfaaaaa00` indicates a
rejected image key. The reference poll is 1000 reads spaced 10 µs apart.
[PROVISIONAL] USB transfer time makes that budget host-dependent. Use a
monotonic deadline of about 500 ms, then power off before another attempt.

| DMA channel 0 | Address | Fields |
|---|---|---|
| Source | `0x1200` | `0x18780000 + 48`, the TX buffer after its descriptor |
| Destination | `0x1204` | Section address plus bytes already moved |
| Control | `0x1208` | 17:0 length, 24 continue checksum, 25 reset checksum status, 27 checksum error, 29 checksum enable, 31 start and busy |

Wait for bit 31 to clear before and after each transfer. Use bits 31 and 29 on
every chunk and bit 24 on every chunk except the first of a section. After the
last chunk, bit 27 set means the section checksum failed.

### Reserved-page upload

[COMMUNITY-RE] A reserved-page upload sends one bulk OUT transfer on the HIGH
endpoint: a 48-byte TX descriptor, then the data. The descriptor sets
`TXPKTSIZE`, `OFFSET` 48, `LS` 1, `QSEL` 16 and the checksum.

1. Save `0x0550` and `0x0101`.
2. Write 16-bit `0x0204` as the target page in bits 11:0 plus bit 15. Writing 1
   clears the "page valid" flag.
3. Set `0x0101[0]`. In `0x0550`, clear bit 3 and set bit 4.
4. Send the transfer and wait for USB completion.
5. Poll `0x0204[15]` until hardware sets it.
6. Always restore `0x0204` to the reserved boundary plus bit 15, then `0x0550`,
   then `0x0101`.

[PROVISIONAL] During firmware download the page allocation does not exist yet.
The boundary restored in step 6 is then page 0. Page setup programs the final
value afterwards.

[COMMUNITY-RE] During firmware download, extend a chunk by one byte if
`48 + length` is a multiple of 512. This avoids an exact packet boundary. The
DMA length stays at the original value. In normal operation, end a transfer
that is an exact multiple of the packet size with a zero-length packet.

## H2C and C2H mailboxes

### Eight-byte H2C commands

| Item | Location |
|---|---|
| Box 0 to 3, command bytes 0 to 3 | `0x01d0`, `0x01d4`, `0x01d8`, `0x01dc` |
| Box 0 to 3, command bytes 4 to 7 | `0x01f0`, `0x01f4`, `0x01f8`, `0x01fc` |
| Box busy flags | `HMETFR` byte `0x01cc`, bits 3:0 |

[COMMUNITY-RE] Use the boxes in rotation, starting from 0 after each firmware
download. Wait until the box's busy bit is 0, with a 3 ms limit. Write bytes 4
to 7 **first**. Writing bytes 0 to 3 posts the command. Advance the box index
only after posting. Byte 0 is the command ID. Bit numbers below count from bit
0 of byte 0 (word 0) or byte 4 (word 1).

| ID | Command | Fields |
|---|---|---|
| `0x01` | Media status | Word 0: bit 8 connected, 23:16 MAC ID |
| `0x20` | Power mode | Word 0: 14:8 mode, 19:16 receive beacon mode, 23:20 smart power save, 31:24 awake interval. Word 1: 7:5 port, 15:8 state |
| `0x2c` | Default port | Word 0: 15:8 port, 23:16 MAC ID |
| `0x40` | Rate adaptation | Word 0: 15:8 MAC ID, 20:16 rate ID, 22:21 initial level, 23 short GI, 25:24 bandwidth, 26 LDPC, 27 no update, 29:28 VHT, 30 disable `PT` (the reference sets it, meaning undocumented). Word 1: rate mask |
| `0x42` | RSSI report | Word 0: 15:8 MAC ID, 31:24 RSSI. Word 1: bit 1 STBC |

[PROVISIONAL] Leave firmware power save off for first bring-up. It depends on
reserved-page null frames and a separate wake handshake.

### H2C packets

[COMMUNITY-RE] Longer commands are 32-byte payloads behind a TX descriptor with
`QSEL` 19, on the HIGH endpoint.

| Word | Bits | Field |
|---|---|---|
| 0 | 6:0 | Category, 1 |
| 0 | 15:8 | Command, `0xff` |
| 0 | 31:16 | Subcommand |
| 1 | 15:0 | Total length, 8 plus the used body bytes |
| 1 | 31:16 | Sequence, incremented for every packet |

| Subcommand | Length | Word 2 |
|---|---|---|
| `0x0d` general information | 12 | 23:16 is the firmware TX buffer offset from the reserved boundary, 48 pages here |
| `0x11` PHY information | 16 | 7:0 RFE type, 15:8 RF type (2 is 2T2R), 23:16 cut, 27:24 RX antennas, 31:28 TX antennas |
| `0x0e` IQ calibration | 9 | Bit 0 clear, bit 1 segmented |

Send general information and then PHY information after bulk IN is running.
The H2C descriptor sets only `TXPKTSIZE`, `QSEL` and the checksum. `OFFSET` and
`LS` stay 0. [UNKNOWN] Whether other values are tolerated has not been tested.

### C2H events

[COMMUNITY-RE] C2H events arrive on bulk IN with RX descriptor word 2 bit 28
set. They have no 802.11 header. After the descriptor, driver information and
shift bytes come ID, sequence and payload, in that order. The payload length is
the descriptor packet length minus 2.

| ID | Event |
|---|---|
| `0x03` | Transmit report |
| `0x0c` | Rate report: payload byte 0 rate 6:0 and short GI bit 7, byte 1 MAC ID, byte 6 bandwidth |
| `0x19` | Hardware feature report |
| `0x36` | Beacon filter: byte 1 low nibble type, bit 4 event, byte 2 RSSI plus 100 |
| `0xff` | Extended event, payload byte 0 is the sub-ID |

[COMMUNITY-RE] Bluetooth events (`0x09`, `0x0b`, `0x45`) can also arrive.
`0x01a0` is a register-based C2H area used for the feature report at boot.
[PROVISIONAL] Bound-check every event, then count and discard unknown IDs.

## Baseband, RF and channel tuning

### Release from reset

[COMMUNITY-RE] Set `0x0002[1:0]`, `0x001f[2:0]` and `0x00ec[26:24]`. Clear
`0x0808[29:28]` while the baseband profile is loaded and set them afterwards.
Write the EFUSE crystal value (bits 5:0) to both `0x0024[30:25]` and
`0x0028[6:1]`.

### Indirect RF registers

[COMMUNITY-RE] Each path has 256 RF registers of 20 bits. Writes go through a
serial command register. Reads use a direct window.

| Path | Write command register | Read address |
|---|---|---|
| A | `0x0c90` | `0x2800 + 4 × RF address`, bits 19:0 |
| B | `0x0e90` | `0x2c00 + 4 × RF address`, bits 19:0 |

A write command places the RF address in bits 27:20 and data in bits 19:0, with
bits 31:28 zero. Allow at least 13 µs after each write. There is no byte-enable,
so a partial change needs a read, a merge and a full write. Baseband registers
`0x0c00` to `0x0cff` serve path A. Path B equivalents are `0x0200` higher.
[PROVISIONAL] Serialize RF access. Confirm that RF register `0x18` reads back
the channel after a tune, since an unreadable window means RF is still in reset.

### Channel and bandwidth fields

RF register `0x18` selects the synthesizer channel on both paths.

| Bits | Field |
|---|---|
| 7:0 | Center channel number |
| 16, 9, 8 | Band: all clear for 2.4 GHz. Bits 16 and 8 set, 9 clear for 5 GHz |
| 11:10 | 3 for 20 MHz, 2 for 40 MHz, 1 for 80 MHz |
| 18:17 | 0 below channel 80, 1 for 80 to 144, 2 above 144 |

[COMMUNITY-RE] The RF write order is path A `0xbe[17:15]` (per-channel value,
from the PHY profile, 0 at 2.4 GHz), path A `0xdf[18]` (1 only for channel 144),
`0x18` on path A, `0x18` on path B, and finally path A `0xb8[19]` driven 0 then
1. The center channel, not the primary, goes into `0x18`.

The primary subchannel index is shared by the MAC, baseband and TX descriptor.

| Primary minus center | Index | Name |
|---|---|---|
| 20 MHz operation | 0 | None |
| +2 channels | 1 | Upper 20 |
| −2 channels | 2 | Lower 20 |
| +6 channels | 3 | Uppermost 20 |
| −6 channels | 4 | Lowest 20 |

For 80 MHz the upper and lower 40 MHz halves have indices 9 and 10. The table
follows 802.11 numbering, where one channel number is 5 MHz.

| Register | 20 MHz | 40 MHz | 80 MHz |
|---|---|---|---|
| `0x0668[8:7]` MAC mode | 0 | 1 | 2 |
| `0x0483` subchannel, 3:0 is 20 MHz index, 7:4 is 40 MHz index | 0 | Index, 0 | Index, 9 or 10 |
| `0x08ac` bits cleared first | `0x003003ff` | `0x00c00cff` | `0x031030ff` |
| `0x08ac[1:0]` width | 0 | 1 | 2 |
| `0x08ac[5:2]` primary index | 0 | Index | Index |
| `0x08c4[30]` | 1 | 1 | 1 |
| `0x0a00[4]` | Unchanged | 1 for upper, 0 for lower | Unchanged |
| `0x0948[29:28]` filter | 2 | 1 | 2 |
| `0x094c[29:28]` filter | 2 | 0 | 1 |
| `0x0c20[31]` TX filter, both paths | 1 | 0 | 0 |

[COMMUNITY-RE] Set the MAC clock field `0x0024[21:20]` to 0 (80 MHz) and write
80 to bytes `0x055c` and `0x0638`, which count microseconds. Band selection
also changes these functional bits:

| Register | 2.4 GHz | 5 GHz |
|---|---|---|
| `0x0808[28]` CCK receiver | 1 | 0 |
| `0x0454[7]` MAC CCK check | 0 | 1 |
| `0x0a80[18]` CCK transmitter disable | 0 | 1 |

`0x0808[28]` is also half of the baseband release field above, so apply the band
setting after release and never set 29:28 again on a 5 GHz channel.

Path masks use bit 0 for A and bit 1 for B. `0x0808[7:0]` holds the RX mask in
both nibbles and `0x080c[7:0]` the TX mask. Two-path operation is `0x33`.

### TRX path setup, RF mode LUT and RFE front-end switch

[COMMUNITY-RE] The baseband start table leaves the external RF front-end switch
pin muxes parked off (`0x0cb0`/`0x0eb0 = 0x77777777`,
`0x0cb4`/`0x0eb4 = 0x00007777`, `0x1990 = 0x00000000`). Explicit TRX
path setup, RFE pin-mux initialization and per-band RFE switch programming are
therefore required for a usable signal. They act after the MAC scheduler: they
cannot hold a frame in a MAC queue.

[COMMUNITY-RE] After loading the baseband, AGC and RF start tables, setting
`0x0808[29:28]` and applying crystal capacitance (`0x0024`/`0x0028`), apply the
one-time 2T2R TRX configuration (single-stream basic TX on path A, dual-path RX
on paths A and B):

| Register | Field | Value | Role |
|---|---|---|---|
| `0x0c08`, `0x0e08` | 15:0 | `0x3231` | Path A and B AGC TR mode (both paths active) |
| `0x093c` | 19:18 | `3` | CDD TX path enable |
| `0x093c` | 31:20 | `0x001` | 1-stream TX path select (path A) |
| `0x080c` | 29:28 | `1` | TX path control |
| `0x080c` | 30 | `1` | TX path control enable |
| `0x0940` | 15:4 | `0x43` | TX path select 1 (2T) |
| `0x080c` | 7:0 | `0x33` | TX path mask (A+B) |
| `0x0a04` | 31:28 | `0x8` | CCK TX path A |
| `0x0a04` | 27:24 | `0x0` | CCK RX path A |
| `0x0a2c` | 22, 18 | `0, 0` | RX descriptor path flags |
| `0x0808` | 7:0 | `0x33` | RX path mask (A+B) |
| `0x1904` | 16 | `1` | 2R antenna weight enable |
| `0x0800` | 28 | `1` | 2R HT-STF weight enable |
| `0x0850` | 23 | `1` | 2R MRC enable |
| `0x1c94` | 31:0 | `0xafffafff` | Beamforming grouping default |

[COMMUNITY-RE] Next program the path A indirect RF mode table:

1. Repeat up to 100 times: write path A RF `0xef = 0x80000`, write path A RF
   `0x33 = 0x00001`, wait 2 µs, and read path A RF `0x33`. Stop once it reads
   `0x00001` (fail init on timeout).
2. Write path A RF `0xef = 0x80000`, `0x33 = 0x00001`, `0x3e = 0x00034`,
   `0x3f = 0x4080c`, `0xef = 0x00000`, and `0xef = 0x00000` again.

[COMMUNITY-RE] Next initialize the RFE front-end pin muxing and select WLAN on
the DPDT antenna switch:

| Register | Field | Value | Role |
|---|---|---|---|
| `0x0064` | 29:28 | `3` | Top pad mux to WLAN |
| `0x004c` | 26:25 | `0` | LED/RFE pad mux |
| `0x004c` | 23 | `0` | `DPDT_SEL_EN` (BB/SW control) |
| `0x004c` | 24 | `1` | `DPDT_WL_SEL` (route DPDT to WLAN) |
| `0x0040` | 2 | `1` | WLAN GPIO mux enable |
| `0x1990` | 5:0 | `0x30` | RFE pin source (s0/s1) |
| `0x1990` | 11:10 | `3` | RFE pin source upper bits |
| `0x1991` | 1:0 | `0` | External switch buffer mux (`0x1990[9:8] = 0`) |
| `0x0974` | 7:0 | `0xff` | RFE pin output direction enable |
| `0x0974` | 11:10 | `3` | RFE pin direction upper bits |
| `0x0cbe` | 3 | `0` | Clear `RFE_BUF_EN` |

[COMMUNITY-RE] On every channel tune, apply the per-band baseband control
registers in addition to the three CCK bits above:

| Register | Field | 2.4 GHz | 5 GHz |
|---|---|---|---|
| `0x0814` | 15:10 | `15` | `34` |
| `0x0958` | 4:0 | `0` | `1` (ch 36–64), `2` (ch 100–144), `3` (ch 149–177) |
| `0x0860` | 28:17 | `0x96a` | `0x494` (ch 36–48), `0x453` (ch 50–64), `0x452` (ch 100–116), `0x412` (ch 118–177) |
| `0x0a24` | 31:0 | `0x384f6577` (ch 1–13), `0x00006577` (ch 14) | Unchanged |
| `0x0a28` | 15:0 | `0x1525` (ch 1–13), `0x0000` (ch 14) | Unchanged |
| `0x0cbc` | 9:8 | `2` | `1` |

At 80 MHz width on RFE types 2 and 3, also write `0x0840[15:12] = 6` and
`0x08c8[10] = 1`. On 20 MHz 5 GHz mid-band channels (`100` to `144`), write
`0x0838[7:4] = 4` after any profile CCA section (`0x082c`, `0x0830`, `0x0838`,
`0x083c`).

[COMMUNITY-RE] On every channel tune, program the per-band RFE front-end switch
registers on **both** path A (`reg`) and path B (`reg + 0x200`). Clear only bits
`11:10` and `5:0` (`mask = 0x0c3f`) in `0x0cbc`/`0x0ebc` so `0x0cbc[9:8]` set
above stays intact.

| RFE type | Register (path A / path B) | Field | 2.4 GHz | 5 GHz |
|---|---|---|---|---|
| 3, 5 (iFEM ext) | `0x0cb0` / `0x0eb0` | 23:0 | `0x745774` | `0x477547` |
| 3, 5 (iFEM ext) | `0x0cb4` / `0x0eb4` | 15:8 | `0x57` | `0x75` |
| 3, 5 (iFEM ext) | `0x0cbc` / `0x0ebc` | 11:10, 5:0 | `0` | `0` |
| 3, 5 (iFEM ext) | `0x0ca0` / `0x0ea0` | 15:0 | `0xa501` | `0xa5a5` |
| 2 (iFEM 2G / eFEM 5G) | `0x0cb0` / `0x0eb0` | 23:0 | `0x705770` | `0x177517` |
| 2 (iFEM 2G / eFEM 5G) | `0x0cb4` / `0x0eb4` | 15:8 | `0x57` | `0x75` |
| 2 (iFEM 2G / eFEM 5G) | `0x0cb8` / `0x0eb8` | bit 4 (2G) / bit 5 (5G) | `0` | `0` |
| 2 (iFEM 2G / eFEM 5G) | `0x0cbc` / `0x0ebc` | 11:10, 5:0 | `0` | `0` |
| 2 (iFEM 2G / eFEM 5G) | `0x0ca0` / `0x0ea0` | 15:0 | `0xa501` | `0xa501` |

[PROVISIONAL] Refuse to enable the transmitter for an unlisted RFE type unless a
matching profile `Kind::Channel` section supplies its front-end switch settings.

[COMMUNITY-RE] Supported 20 MHz channels are 1–14, 36–64, 100–144 and
149–165, spaced by four at 5 GHz. Channel 165 is 20 MHz only.

| Width | 5 GHz center channels |
|---|---|
| 40 MHz | 38, 46, 54, 62, 102, 110, 118, 126, 134, 142, 151, 159 |
| 80 MHz | 42, 58, 106, 122, 138, 155 |

[PROVISIONAL] A retune should block all TX queues, wait for them to drain, stop
the receiver, write band and width, write RF, then reapply gain and power
before re-enabling. Regulation decides which channels may transmit. Channels 52
to 144 generally require radar detection. Without that function they are
passive-scan and client-only at most. Channels 12 to 14 are region-limited.

### Gain, power and calibration interface

[COMMUNITY-RE] Receive gain index is `0x0c50[6:0]` for path A and `0x0e50[6:0]`
for path B, with a lower limit of `0x1c`. After a tune the reference moves both
down by 2 and back to restart gain control, then clears and restores the RX path
mask in `0x0808[7:0]` (`0x00`, then `0x33`). False alarms are counted at
`0x0f48` (OFDM) and `0x0a5c` (CCK), 16 bits each.

[COMMUNITY-RE] TX power indices are 6-bit values (maximum `0x3f`) in byte
arrays, one byte per hardware rate code, at `0x1d00` for path A and `0x1d80` for
path B. Write them only as aligned 32-bit groups of four rates, at
`base + (rate & 0x7c)`, with the lowest rate in the low byte. The groups in use
are `0x00` to `0x18` and `0x2c` to `0x3c`. Group `0x34` mixes one-stream and
two-stream VHT rates, so collect all four bytes first. No enable, bank or clock
bit is written around them. Baseband must be out of reset. Rewrite them after
every tune.

| Address | Role on this chip |
|---|---|
| `0x1d00`, `0x1d80` | TX power index per rate, paths A and B |
| `0x0c94[29:25]`, `0x0e94[29:25]` | Thermal tracking offset added to the index |
| `0x0c1c[31:21]`, `0x0e1c[31:21]` | Digital TX swing |
| `0x0c20` to `0x0c4c`, `0x0e20` to `0x0e4c` | Power registers on **older** parts only. Here `0x0c20[31]` is the TX filter field |
| `0x0c90`, `0x0e90` | RF serial write command, not power |

[VERIFIED-HW] On the bench every read of `0x1d00` and `0x1d80` returned 0, also
directly after a write.
[COMMUNITY-RE] The surveyed interface never reads these addresses and keeps the
values in host memory. [PROVISIONAL] Treat the arrays as write-only: a zero read
proves neither a failed write nor zero power. Keep a host copy for diagnostics.
A wrong power index weakens a transmission but does not stop the scheduler.

[COMMUNITY-RE] The per-front-end clear-channel thresholds at `0x082c`, `0x0830`
and `0x0838` are also rewritten on every tune. They are tuning values, so a
profile must supply them as kind 5 sections. Without them the baseband start
table's defaults remain.

[COMMUNITY-RE] IQ calibration runs in firmware. Send H2C packet `0x0e`, then
poll path A RF register `0x08` for `0xabcde`, every 20 ms for up to 6 s, then
write 0 to it. `0x1bf0[7:0]` holds the failure mask.
[PROVISIONAL] Treat a timeout or non-zero mask as a failed tune.

### Boundary for PHY tables

[COMMUNITY-RE] The initialization of this radio needs a large set of
vendor-tuned values: MAC defaults, baseband, AGC, two RF paths, clear-channel
thresholds, front-end switch settings, per-channel synthesizer constants, power
by rate, regulatory power limits and thermal tracking. They describe tuning
choices, not a protocol. They are **deliberately absent** from this document.

| Included here | Supplied from outside |
|---|---|
| Register addresses, field widths, access ordering | Values for undocumented analog, AGC and filter registers |
| Channel, band, width and path selectors | Per-channel and per-front-end constants |
| Power index addresses and EFUSE layout | Power-by-rate and regulatory limit tables |
| Calibration request and completion | Calibration algorithms and their coefficients |

[PROVISIONAL] No vendor firmware and no tuning table lives in this repository.
The driver must not contain these values, generate them from memory or download
them. It reads the optional file `/firmware/rtw88/rtw8822b_phy.bin`, which is
external and non-bundled under the same rules as the MCU image.

The host tools `dho900-img` and `makepados_installer` may produce that file for
the user. When the user asks for it, at install time, they fetch the user's own
copy of the upstream `linux-firmware` MCU image and of the RTL8822B tables,
which upstream offers under BSD-3-Clause, and compile the tables on the user's
machine. The tools hold download addresses and the format, but no value. Their
tests use made-up numbers. Downloads and results are never committed or shipped.

[COMMUNITY-RE] The 5 GHz synthesizer constant is a three-bit number for each
center channel, the same for every cut and front end. It is a kind 5 record for
path A, RF address `0xbe`, mask `0x38000`. A profile without one for a channel
does not allow that channel.

[PROVISIONAL] The following container is an original MakepadOS format, not a
vendor one. All integers are little-endian.

| Offset | Size | File header |
|---|---|---|
| `0x00` | 8 | ASCII `MPRTPHY1` |
| `0x08` | 2 | Chip, `0x8822` |
| `0x0a` | 2 | Header size, 32 |
| `0x0c` | 4 | Section count |
| `0x10` | 4 | Total file length |
| `0x14` | 4 | CRC-32 (IEEE 802.3) of the file with this field zero |
| `0x18` | 8 | Zero |

| Offset | Size | Section header, then its records |
|---|---|---|
| `0x00` | 1 | Kind: 1 MAC, 2 baseband, 3 AGC, 4 RF, 5 channel, 6 TX power |
| `0x01` | 1 | RF path: 0 A, 1 B, `0xff` not applicable |
| `0x02` | 2 | Cut mask, bit 0 is cut A |
| `0x04` | 4 | RFE type mask, bit 0 is type 0 |
| `0x08` | 1 | Band mask: bit 0 is 2.4 GHz, bit 1 is 5 GHz |
| `0x09` | 1 | Width mask: bit 0 is 20, bit 1 is 40, bit 2 is 80 MHz |
| `0x0a` | 2 | First and last center channel, one byte each |
| `0x0c` | 4 | Record count |

| Offset | Size | Record |
|---|---|---|
| `0x00` | 1 | Operation: 1 register write, 2 RF write, 3 delay |
| `0x01` | 1 | Access width 1, 2 or 4 for operation 1, otherwise 0 |
| `0x02` | 2 | Register or RF address, 0 for a delay |
| `0x04` | 4 | Mask of bits to replace |
| `0x08` | 4 | Value already in position, or delay in microseconds |

[PROVISIONAL] Validate the whole file before applying any record. Restrict
operation 1 to `0x0400` to `0x07ff`, `0x0800` to `0x0fff` and `0x1400` to
`0x1fff`, so that a profile cannot reach power, EFUSE, MCU or USB registers.
Limit RF addresses to `0xff`, RF data to 20 bits and one delay to 100 ms.
Apply matching sections in file order by kind 1 to 4 at start, and kinds 5 and
6 on each tune. Reject a file with no matching RF section for the fitted cut
and RFE type.

[PROVISIONAL] Without a valid profile the driver can still enumerate, decode
EFUSE, boot firmware and exchange mailbox messages. It must keep the MAC
transmitter off and report that the radio profile is missing.
[UNKNOWN] Whether reset defaults and measured gain settings can receive beacons
at 2.4 GHz is an open experiment. A receive-only trial, with `CR` bit 6 clear,
could establish a live-calibrated minimal profile from our own measurements.

## Transmit scheduling and the antenna arbiter

### What the stuck queue shows

[COMMUNITY-RE] `0x0418` is the beacon queue word and `0x041a`, its upper half,
the queue-empty flags. Bit 8 of the flags (bit 24 of `0x0418`) is the empty flag
of the CPU management queue. [PROVISIONAL] The other field positions below are
inferred from the bench values, which they fit exactly.

| Register | Bits | Meaning |
|---|---|---|
| `0x0410` management queue | 10:0 | Head page, `0x7ff` when none |
| | 21:11 | Tail page, `0x7ff` when none |
| | 22 | Queue empty |
| | 31:23 | Queue owner fields, 0 on the bench |
| `0x0414` | | High queue, probably the same layout |
| `0x0418` | 11:0 | Beacon head page |
| `0x041a` flags | 9 | Management queue empty |

[VERIFIED-HW] Decoded bench values, for probe requests of one page each:

| State | `0x0410` | Decoded | HIGH pages free |
|---|---|---|---|
| Idle | `0x007fffff` | Empty, no head, no tail | 64 |
| After 5 frames | `0x00002000` | Not empty, head 0, tail 4 | 59 |
| After 10 frames | `0x00004800` | Not empty, head 0, tail 9 | 54 |

`0x0418` changed from `0x0fffc7cc` to `0x0dffc7cc`. Its low 12 bits stay at
`0x7cc`, page 1996, which is the programmed boundary. Only flag 9 cleared.

[PROVISIONAL] The conclusions are:

- Endpoint choice, `QSEL`, descriptor size and checksum were accepted. The frames
  are linked in the intended queue, one page each, in order.
- The head never leaves page 0. The scheduler did not complete even the first
  frame. A frame that was sent without an answer would still return its page.
- The fault lies between the queue head and the air. RFE switches, antenna paths
  and TX power act later. The management and voice queues were both affected,
  which points to a shared gate.

| Register | Role | Relevant state |
|---|---|---|
| `0x0208` | 0 builds the page list, 7:4 descriptors per USB block | Bit 0 must read 0, 7:4 is 3 |
| `0x020b` | USB descriptors per block, second copy | 3 |
| `0x020c` | 9 drops malformed data, 15 enables the H2C queue | Both set |
| `0x0210` | TX DMA errors, bit 2 is page overflow | 0 |
| `0x0520` | 12 SIFS backoff, 15 **disables** energy detect | Both 0 |
| `0x0522` | Queue pause, 16 bits, bit 5 is the high queue | 0 |
| `0x0524` | 11 masks the countdown while energy is detected | 1 |
| `0x04d0`, `0x04d4` | Drop and sleep maps per MAC ID | Not written by the start sequence |

[COMMUNITY-RE] The survey found no separate release for a station before its
first frame. MAC ID 0 needs no H2C command for probe or authentication frames.
Media status and default port are sent for an associated link. No register maps
USB endpoints to FIFOs apart from `TXDMA_PQ_MAP`. `0xfe58` is only the power
request byte (bit 7 toggles) and `0xfe57` its answer.

### Missing step: grant the antenna to WLAN

[COMMUNITY-RE] An arbiter (PTA) shares the antenna between WLAN, Bluetooth and
LTE. The start sequence always configures it after the information packets.
A board without Bluetooth takes a WLAN-only branch but does not skip the setup.
Bluetooth is present when EFUSE `0x0c1[7:5]` is 1. Bluetooth shares the antenna
when `0x0c3[0]` is 1. Earlier revisions of this document omitted the arbiter.

[VERIFIED-HW] The missing grant was the cause of the stuck queue. Reception
needs no grant, while the transmit queues wait without a DMA error or pause.

[COMMUNITY-RE] Arbiter words are reached through an indirect window.

| Address | Role |
|---|---|
| `0x1700` | Access control, bit 29 means ready |
| `0x1704` | Write data |
| `0x1708` | Read data |

| Indirect word | Field | Setting |
|---|---|---|
| `0x38` | 7 | 0, LTE coexistence off |
| `0xa0` | 15:0 | `0xffff`, WLAN against LTE |
| `0xa4` | 15:0 | `0xffff`, Bluetooth against LTE |

[COMMUNITY-RE] Access rules and the remaining fields:

| Item | Value |
|---|---|
| Ready | `0x1700[29]` is 1. Poll before every access, up to 1000 reads 10 µs apart |
| Read an indirect word | Wait for ready, write `0x800f0000 + offset` to `0x1700`, read `0x1708` |
| Write an indirect word | Wait for ready, put the data in `0x1704`, write `0xc00f0000 + offset` to `0x1700` |
| Partial change | Read, merge and write all 32 bits |
| Word `0x38` bits 13:12 and 9:8 | WLAN grant, two copies |
| Word `0x38` bits 15:14 and 11:10 | Bluetooth grant, two copies |
| Grant values | 0 arbiter decides, 1 forced low, 3 forced high |
| `0x0070[26]` | Antenna path control owner: 1 WLAN, 0 Bluetooth. Accessed as bit 2 of byte `0x0073` |

The reference does not poll again between the read command and reading `0x1708`.
[PROVISIONAL] If a merge read times out, stop. Do not merge into a made-up zero.

[COMMUNITY-RE] The WLAN-only branch forces the Bluetooth grant low (1), then the
WLAN grant high (3), in both copies, and **then** sets `0x0070[26]`. Bits 15:8 of
word `0x38` are then `0x77`. The branch is chosen by the EFUSE board option alone.
It also turns off later coexistence changes, so scans, joins and band changes
keep these grants.

[COMMUNITY-RE] The setup also writes these direct registers.

| Register | Field | Value | Role |
|---|---|---|---|
| `0x0974` | 7:0 | `0xff` | Front-end pins as outputs |
| `0x1991` | 1:0 | 0 | External switch buffer mux |
| `0x0cbe` | 3 | 0 | Front-end buffer off |
| `0x0064` | 24, 20, 15 | 0 | Release debug and LED pin functions |
| `0x0040` | 19 | 0 | Release the flash pins |
| `0x0070` | 27 | 0 | Grant debug output off |
| `0xff1a` | 7:0 | 0 | Purpose undocumented |
| `0x0550` | 3 | 1 | Beacon function on |
| `0x0790` | 5:0 | 5 | Bluetooth report sample rate |
| `0x0778` | 7:0 | 1 | Bluetooth counters on |
| `0x0040` | 9, 5 | 1, 1 | Arbiter pins, arbiter on |
| `0x04c6` | 4 | 1 | Report WLAN transmit requests to the arbiter |
| `0x04c6` | 5 | 0 | Do not report energy-detect state |
| `0x0762` | 12 | 1 | Bluetooth grant polarity, 16-bit access |
| `0x06cc` | 3, 4, 27 | 1, 1, 1 | High priority for responses, beacons and the beacon queue |
| `0x004c` | 23, 24 | 0, 1 | Antenna switch driven by WLAN baseband |
| `0x0cb4` | 7:0 | `0x77` | Switch control pins from baseband |
| `0x0cbd` | 1:0 | 2 | Switch position, the same bits as `0x0cbc[9:8]`. Tuning to 5 GHz changes it to 1 |
| `0x00aa` | 15:0 | `0x8003` | Tells Bluetooth that WLAN is active and on (`0x8103` for RFE types 2 and 4) |

[COMMUNITY-RE] RFE types `0x12`, `0x15` and `0x16` have no antenna switch and skip
the `0x004c`, `0x0cb4` and `0x0cbd` rows. If EFUSE `0x0c3[0]` marks a shared
antenna, the reference also writes `0x06c0` and `0x06c4` `= 0x55555555` and
`0x06c8 = 0xf0ffffff`, also in the WLAN-only branch. Without a shared antenna it
leaves these three alone.

[COMMUNITY-RE] Order, after step 7 of the MAC start order:

1. Set `0x0002[1:0]` so that the baseband is out of reset.
2. Front-end rows (`0x0974`, `0x1991`, `0x0cbe`), then LTE coexistence off, then
   words `0xa0` and `0xa4`.
3. `0xff1a`, then the pin release and grant debug rows (`0x0064`, `0x0040[19]`,
   `0x0070[27]`).
4. Beacon, Bluetooth counter and arbiter enable rows, then the priority bits.
5. Bluetooth grant low, WLAN grant high, `0x0070[26] = 1`.
6. Antenna switch rows, `0x00aa`, and the priority tables for a shared antenna.

The reference has an earlier phase that briefly points the switch at Bluetooth
and gives `0x0070[26]` to WLAN only if `0x00aa[1]` reads 0 (Bluetooth off).
It runs between steps 2 and 3, so with Bluetooth off the owner bit is already 1
when step 5 writes the grants, and step 5 sets it again. [PROVISIONAL] A
WLAN-only driver should set `0x0070[26]` at that point as well, and can leave out
pointing the switch at Bluetooth.
The reference also sends Bluetooth scheduling H2C commands (`0x69`, and `0x60`
for a shared antenna). Whether they matter without Bluetooth is not known.

[PROVISIONAL] Read word `0x38` back and require `0x77` in bits 15:8. Repeat the
whole setup after every firmware download or MAC power cycle.

### Energy detection

[COMMUNITY-RE] The MAC also holds transmission while the baseband reports
energy above a threshold. PHY start sets the following, after the start tables.

| Register | Field | Value |
|---|---|---|
| `0x08a4` | 7:0 and 15:8 | `0x7f` each, busy and idle thresholds at maximum |
| `0x0520` | 15 | 0 |
| `0x0524` | 11 | 1 |
| `0x0944` | 29:28 | 1, detection source |
| `0x08a0` | 1:0 | 0, no averaging |
| `0x08dc` | 5 | 1, decision option |

[PROVISIONAL] Maximum thresholds suit bring-up. Some regions require lower ones in
service. The bench adapter sends without these writes.

### Bench result

[VERIFIED-HW] One boot held five probe requests without a grant, then ran the
setup above while they waited. Channel 6:

| State | Word `0x38` | `0x0410` | HIGH pages free | Probe responses |
|---|---|---|---|---|
| Power-on, and after the download | `0x0000dd03` | | | |
| Five frames, no grant | `0x0000dd03` | `0x00002000` | 59 | 0 |
| Grant given, no new frame | `0x00007703` | `0x007fffff` | 64 | 7 |
| Five more frames | `0x00007703` | `0x007fffff` | 64 | 20 |

- The power-on value forces the Bluetooth grant high and the WLAN grant low, also
  on this board without Bluetooth (EFUSE `0x0c1 = 0x01`). `0x0c3 = 0x11` marks a
  shared antenna. `0x0070[26]` already read 1 before the setup.
- The energy-detect fields changed nothing. The profile's baseband table already
  sets both thresholds to `0x7f`. With that table alone, `0x0520[15]` reads 0,
  `0x0524[11]` reads 1 and `0x08a0[1:0]` reads 3.
- Starts with the grant in place answered on channels 6 and 40 alike.

## Transmit descriptor

[COMMUNITY-RE] Every bulk OUT frame starts with a 48-byte descriptor of twelve
32-bit words. Start from zeros. Unlisted bits stay zero. Fields end in word 9,
but `OFFSET` is 48, not 40. Other fields known from related parts, such as a
first-segment flag, header length, group ID, partial AID, per-path selection or
power offset, are left 0 by the reference.

| Word | Bits | Field |
|---|---|---|
| 0 | 15:0 | `TXPKTSIZE`, bytes after the descriptor |
| 0 | 23:16 | `OFFSET`, 48 |
| 0 | 24 | `BMC`, receiver address is multicast or broadcast |
| 0 | 26 | `LS`, last segment, 1 for a whole frame |
| 0 | 31 | `DISQSELSEQ`, sequence is not selected by queue |
| 1 | 7:0 | `MACID` |
| 1 | 12:8 | `QSEL` |
| 1 | 20:16 | `RATE_ID` |
| 1 | 23:22 | `SEC_TYPE` |
| 1 | 28:24 | `PKT_OFFSET`, extra 8-byte units, 0 here |
| 1 | 29 | `MORE_DATA`, set only with `QSEL` 17 |
| 2 | 12 | `AGG_EN`, A-MPDU allowed |
| 2 | 19 | `SPE_RPT`, request a transmit report |
| 2 | 22:20 | A-MPDU density |
| 2 | 23 | `BT_NULL`, only for a QoS-Null reserved page |
| 3 | 7:6 | `HW_SSN_SEL`, hardware sequence counter |
| 3 | 8 | `USE_RATE`, use the descriptor rate |
| 3 | 10 | `DISDATAFB`, disable data rate fallback |
| 3 | 12 | `USE_RTS` |
| 3 | 15 | `NAVUSEHDR`, take NAV from the frame, only for PS-Poll |
| 3 | 21:17 | Maximum aggregate count |
| 4 | 6:0 | `DATARATE` |
| 4 | 12:8 | Data fallback limit, 0 on this chip |
| 4 | 28:24 | RTS rate |
| 5 | 4 | Short guard interval |
| 5 | 6:5 | Width: 0 is 20, 1 is 40, 2 is 80 MHz |
| 5 | 7 | LDPC |
| 5 | 9:8 | STBC |
| 5 | 12 | Short RTS preamble, set together with `USE_RTS` |
| 6 | 11:0 | `SW_DEFINE`, tag for transmit reports |
| 7 | 15:0 | `TXDESC_CHECKSUM` |
| 7 | 31:24 | `DMA_TXAGG_NUM`, frames in the USB transfer, **0 for a single frame** |
| 8 | 15 | `EN_HWSEQ`, hardware inserts the sequence number |
| 9 | 6:0, 7 | TIM offset and its enable, beacons only |
| 9 | 23:12 | `SW_SEQ`, software sequence number |
| 10, 11 | | Not used here |

| `QSEL` | Queue |
|---|---|
| 0 to 7 | Data TID. 0 and 3 are BE, 1 and 2 BK, 4 and 5 VI, 6 and 7 VO |
| 16 | Beacon and reserved page |
| 17 | High, multicast after DTIM |
| 18 | Management |
| 19 | H2C packet |

[COMMUNITY-RE] With three bulk OUT endpoints, `QSEL` 16 to 19 use the first
endpoint in descriptor order (HIGH), 4 to 7 the second (NORMAL) and 0 to 3 the
third (LOW). [VERIFIED-HW] On the T3U those are `0x05`, `0x06` and `0x08`, and
management frames sent this way reached the management queue.

### Checksum

[COMMUNITY-RE] USB requires the descriptor checksum. Zero its field, XOR the
first **sixteen** 16-bit little-endian words (bytes 0 to 31), and store the
result without inversion. Words 8 to 11 are not covered. Calculate it last,
after setting the aggregate count. [PROVISIONAL] The bench frames were linked
into their queue, so this layout and checksum are accepted by the hardware.

### Frame settings

| Field | Management frame | Unicast data, conservative start |
|---|---|---|
| `QSEL` | 18 | TID of the frame |
| `USE_RATE`, `DISDATAFB` | 1, 1 | 1, 1 |
| `DATARATE` | `0x00` at 2.4 GHz, `0x04` at 5 GHz | [PROVISIONAL] Same basic rate |
| `RATE_ID` | 8 at 2.4 GHz, 7 at 5 GHz | [PROVISIONAL] Same as management |
| `DISQSELSEQ`, `EN_HWSEQ` | 1, 1 | 0, 0 |
| `SW_SEQ` | 0 | Sequence number from the frame header |
| `AGG_EN` | 0 | [PROVISIONAL] 0 until block acknowledgement works |
| `SEC_TYPE` | 0 | **0, for software CCMP** |

[COMMUNITY-RE] Later rate-adapted data clears `USE_RATE` and `DISDATAFB` and
relies on H2C command `0x40`. Null and QoS-Null data frames (types `0x48` and
`0xc8`) use the management column (`USE_RATE`, `DISDATAFB`, lowest basic rate,
`DISQSELSEQ = 1`, `EN_HWSEQ = 1`), on their data queue.

### Software CCMP passthrough

[COMMUNITY-RE] `SEC_TYPE` 0 means no hardware encryption, 1 selects WEP or TKIP
and 3 selects CCMP. A software-encrypted MPDU uses 0. No key is loaded into the
chip and `CR` bit 9 stays clear.

[PROVISIONAL] The payload is the complete 802.11 MPDU produced by software:
header with the Protected Frame bit set, 8-byte CCMP header, ciphertext and
8-byte MIC. The hardware appends the FCS, so `TXPKTSIZE` includes the CCMP
header and MIC and excludes the FCS. IEEE 802.11 masks the sequence number,
Retry, Power Management and More Data bits out of the CCMP additional data, so
hardware changes to those fields do not invalidate the MIC. Data frames should
nevertheless use the software sequence number. EAPOL frames before key
installation use the same path with the Protected Frame bit clear.

### USB framing

[COMMUNITY-RE] Up to 3 frames can share a transfer of at most 20480 bytes. Each
frame has its own descriptor and starts on an 8-byte boundary. Padding follows
every frame except the last. Only the first descriptor carries the aggregate
count. All frames in a transfer belong to the same endpoint.
[PROVISIONAL] Send one frame per transfer first. Do not treat a completed USB
transfer as an over-the-air acknowledgement.

### Rate codes

| Code | Rate |
|---|---|
| `0x00` to `0x03` | CCK 1, 2, 5.5, 11 Mbit/s |
| `0x04` to `0x0b` | OFDM 6, 9, 12, 18, 24, 36, 48, 54 Mbit/s |
| `0x0c` to `0x1b` | HT MCS 0 to 15 |
| `0x2c` to `0x35` | VHT one stream, MCS 0 to 9 |
| `0x36` to `0x3f` | VHT two streams, MCS 0 to 9 |

## Receive descriptor

[COMMUNITY-RE] Every received packet starts with a 24-byte descriptor.

| Word | Bits | Field |
|---|---|---|
| 0 | 13:0 | `PKT_LEN`, payload bytes |
| 0 | 14 | `CRC32`, FCS error |
| 0 | 15 | `ICV_ERR` |
| 0 | 19:16 | `DRV_INFO_SIZE`, 8-byte units |
| 0 | 22:20 | Cipher: 0 none, 1 WEP40, 2 or 3 TKIP, 4 AES, 5 WEP104 |
| 0 | 25:24 | `SHIFT`, bytes |
| 0 | 26 | `PHYST`, PHY status present |
| 0 | 27 | `SWDEC`, software decryption required |
| 1 | 6:0 | MAC ID |
| 2 | 28 | C2H event |
| 2 | 30:29 | PPDU counter |
| 3 | 6:0 | `RX_RATE` |
| 4 | 5:4 | Width |
| 5 | 31:0 | Low half of the receive TSF |

[COMMUNITY-RE] The layout is descriptor, driver information, shift bytes,
payload. The payload starts at `24 + 8 × DRV_INFO_SIZE + SHIFT`. The next
descriptor starts at that offset plus `PKT_LEN`, rounded up to a multiple of
8 from the current descriptor. The reference uses 32768-byte transfers.

[PROVISIONAL] For each packet, check that the descriptor and entire payload fit
in the completed length before reading them. Stop parsing the transfer on the
first length error, because the next boundary is then unknown. The last packet
may omit its alignment padding. A CRC or ICV error drops only that packet. Skip
the 802.11 checks for C2H events.

[COMMUNITY-RE] With `RCR` bit 31 set, `PKT_LEN` includes the four-byte FCS.
Remove it in software before CCMP. [PROVISIONAL] For software CCMP the payload
must retain the CCMP header, ciphertext and MIC. Verify this with a frame whose
key is known before trusting the cipher and `SWDEC` fields.

### PHY status and signal strength

[COMMUNITY-RE] Enable PHY status by setting `RCR` bit 28, writing 4 to
`0x060f` (32 bytes), setting `0x0115[3:0]` to `0xf` and clearing
`0x07d4[9:8]`. The status occupies the driver information when `PHYST` is set.

| Page (byte 0 bits 3:0) | Byte | Content |
|---|---|---|
| 0, CCK | 1 | Power |
| 1, OFDM / HT / VHT | 1, 2 | Power on paths A and B |
| 1 | 5 | Subchannel: legacy 3:0, HT and VHT 7:4 |
| 1 | 15 | RF mode in 5:4 |
| 1 | 16, 17 | Signed error vector magnitude, paths A and B |
| 1 | 20, 21 | Signed frequency offset, paths A and B |
| 1 | 24, 25 | Signed signal-to-noise ratio in half dB, paths A and B |

Power in dBm is the raw byte minus 110. Use the stronger valid path for a
single signal figure. Ignore other page numbers. Only the first MPDU of an
aggregate may carry a status.

## Receive filter, addresses and operating modes

### Port 0 registers

| Register | Address | Content |
|---|---|---|
| `MACID` | `0x0610` to `0x0615` | Station address, written as six bytes |
| `BSSID` | `0x0618` to `0x061d` | BSSID, written as six bytes |
| Network type | `0x0100[17:16]` | 0 no link, 1 ad hoc, 2 infrastructure, 3 access point |
| AID | `0x06a8[10:0]` | Association ID without its two top bits |
| `BCN_CTRL` | `0x0550` | Bit 3 beacon function, bit 4 disables TSF update |
| `MAR` | `0x0620`, 8 bytes | Multicast hash filter |

### Receive configuration register

`RCR` is the 32-bit register at `0x0608`.

| Bit | Effect when set |
|---|---|
| 0 | Accept all unicast (monitor) |
| 1 | Accept unicast to `MACID` |
| 2 | Accept multicast |
| 3 | Accept broadcast |
| 6 | Limit data to the programmed BSSID |
| 7 | Limit beacons and probe responses to the programmed BSSID |
| 8 | Accept frames with FCS errors |
| 9 | Accept frames with ICV errors |
| 13 | Accept management frames |
| 26 | VHT response handling |
| 28 | Prepend PHY status |
| 29 | Keep the ICV |
| 30 | Keep the MIC |
| 31 | Keep the FCS |

[PROVISIONAL] The bit positions are established. The effect descriptions are
interpretations of short register names and need a receive test per bit.

[COMMUNITY-RE] The reference start value is `0xe400220e`, to which PHY status
bit 28 is added for `0xf400220e`. Preserve bit 28 in later full writes. After
the whole start sequence the reference writes `0xf410400e` instead: bits 13 and 9
are then clear, and bits 20 and 14 (packet length control, HT control field) set.
[PROVISIONAL] Management reception therefore does not depend on bit 13.
[COMMUNITY-RE]
Three 16-bit maps accept frames by subtype, one bit per subtype: management
`0x06a0`, control `0x06a2` and data `0x06a4`. Start values are `0xffff`,
`0x0fff` and `0xffff`. `0x060c` limits packet length in 512-byte units, `0x18`
for 12288 bytes.

### MAC timing and protocol configuration

[COMMUNITY-RE] Values written before the start table are slot time `0x051b = 9`, PIFS `0x0512 = 0x19`
and SIFS `0x0514 = 0x10100e0a`. EDCA registers for VO, VI, BE and BK are
`0x0500`, `0x0504`, `0x0508` and `0x050c`: AIFS in microseconds 7:0, CWmin
exponent 11:8, CWmax exponent 15:12, TXOP limit 26:16. AIFS is AIFSN times the
slot time plus SIFS (10 µs at 2.4 GHz, 16 µs at 5 GHz). `0x0522` (`TX_PAUSE`,
16 bits) pauses TX queues, with `0x0000` meaning none; pause with `0x00ff` (or
`0xffff`) and clear all 16 bits when unpausing. Take WMM values from the access
point.

[COMMUNITY-RE] In addition to the timing, address and filter registers above,
MAC init sets these protocol and WMAC registers. The profile's MAC start table
follows and overrides some of them (see "MAC start order"):

| Register | Width / field | Value | Role |
|---|---|---|---|
| `0x04bc` | bit 6 | `0` | Clear `PRE_TX_CMD` in `SW_AMPDU_BURST_MODE_CTRL` |
| `0x0455` | 8-bit | `0x70` | `AMPDU_MAX_TIME_V1` |
| `0x045e` | bit 2 | `1` | Set `EN_EOF_V1` in `TX_HANG_CTRL` |
| `0x04c8` | 32-bit | `0x202008ff` | `PROT_MODE_CTRL` (RTS len `0xff`, time `0x08`, max agg `0x20`/`0x20`) |
| `0x04ce` | 16-bit | `0x0801` | `BAR_MODE_CTRL + 2` (BAR retry `1`, RA try-rate agg `8`) |
| `0x1448`, `0x144a`, `0x144c`, `0x144e` | 8-bit each | `0x06` | Fast EDCA thresholds (VO, VI, BE, BK) |
| `0x05b4` | 6:4 | `0` | Clear `TSFT_SEL_TIMER0` |
| `0x0522` | 16-bit | `0x0000` | Unpause all TX queues |
| `0x0544` | 32-bit | `0x001b0005` | `RD_NAV_NXT` (RDG NAV `0x05`, TXOP NAV `0x1b`) |
| `0x055e` | 16-bit | `0x3030` | `RXTSF_OFFSET` (CCK `0x30`, OFDM `0x30`) |
| `0x0550` | bit 3 | `1` | Enable beacon function (`BCN_CTRL`) |
| `0x0540` | 32-bit | `0x00006404` | `TBTT_PROHIBIT` (`0x04`, hold time `0x64 << 8`) |
| `0x0558`, `0x0559` | 8-bit each | `0x04`, `0x02` | `DRVERLYINT`, `BCNDMATIM` |
| `0x0521` | bit 4 | `0` | Clear `SIFS_BK_EN` (`TX_PTCL_CTRL + 1`) |
| `0x0606`, `0x0605` | 8-bit each | `0x30`, `0x30` | `TCR + 2`, `TCR + 1` (TX function config) |
| `0x0718` | bit 6 | `1` | Skip the VHT SIG-B check (bit position from the start table) |
| `0x07d8` | 32-bit | `0xb0810041` | `WMAC_OPTION_FUNCTION + 8` |
| `0x07d4` | 8-bit, then 9:8 | `0x98`, then clear 9:8 | `WMAC_OPTION_FUNCTION + 4`, keeping PHY status enabled |

### State transitions

| State | Network type | Filter | Transmit |
|---|---|---|---|
| Idle | 0 | Receiver off or start value | None |
| Scan | 0, or unchanged when connected | Clear bit 7 so that all beacons arrive | Probe requests on permitted channels only |
| Join | 0 | `BSSID` written, bit 7 clear until associated (see the bench observations) | Authentication, association, management rate |
| Connected | 2 | Bits 1, 2, 3, 7 set, bit 0 clear | Data, after key installation when protected |
| Monitor | 0 | Bit 0 set, optionally bit 8, bits 6 and 7 clear | [PROVISIONAL] None |

[COMMUNITY-RE] On association, write address, BSSID, network type, AID and
beacon control in that order. Report the peer with H2C `0x01` (connected 1) and
select port 0 with H2C `0x2c`. For a station, set beacon control bit 3 and leave
bit 4 clear so that the TSF follows the access point.

[PROVISIONAL] Before a scan from the connected state, tell the access point
that the station sleeps, pause data queues and save channel, filter and gain.
Restore them on every exit path. On disconnect, stop data first, discard queued
encrypted frames, report H2C `0x01` with connected 0, set network type 0, then
clear AID and BSSID. Packet numbers must never restart under the same key.

## Bring-up checkpoints

[PROVISIONAL] Each stage proves one interface and ends safely.

1. Descriptors only: record VID:PID, speed, endpoints and bursts.
2. Read `0x00f0` and `0x00fc` without power-on.
3. Power on, decode EFUSE read-only, validate the MAC address, power off.
4. Download user-supplied firmware and observe `0xc078`. Repeat after a warm
   reattachment and after a full power cycle.
5. Build pages, send general information, and check that the H2C read and write
   pointers advance together.
6. With a user-supplied profile, tune to a quiet 2.4 GHz channel and receive
   beacons with the transmitter disabled.
7. Grant the antenna to WLAN and read the grant back. Transmit one probe request
   at the lowest rate and power on a permitted channel. First require that its
   page returns, then look for it with a second receiver.
8. Associate, complete the key handshake and exchange software-CCMP frames.

## Live Bench Observations (Archer T3U `2357:012d`)

[VERIFIED-HW] Observed on a MakepadOS ARM64 host (USB 2.0 High Speed root
port) with a TP-Link Archer T3U (`2357:012d`):

- `bcdDevice = 0x0210`, `SYS_CFG1 = 0x0c493d37` (cut D = `3`, 2T2R, production
  silicon), interface 0 class `ff/ff/ff`, endpoints `0x84` IN and `0x05`,
  `0x06`, `0x08` OUT (3 bulk OUT endpoints, `TXDMA_PQ_MAP` queue bits `0xf5a0`).
- Read-only EFUSE reports `rfe_type = 3`.
- Firmware download (`161,240` bytes), H2C `0x0d`/`0x11` info packets, firmware
  IQ calibration (`0x0e`, path A RF `0x08 == 0xabcde`, `IQK_STATUS == 0`) and
  beacon reception on both 2.4 GHz and 5 GHz succeed.
- Before the TRX path, RFE pin-mux and front-end switch writes, beacons arrived
  at `-47` to `-56` dBm and no join attempt was answered. Adding those writes did
  not change the transmit result: no probe response on channel 6 or 40.
- Queued frames stay in the MAC. The decoded queue words are in "What the stuck
  queue shows". `TX_PAUSE` and `TXDMA_STATUS` read 0, `CR` reads `0x04ff` and
  `RCR` reads `0xf400220e`.
- None of these released a page: the voice queue, software sequence numbers, an
  aggregate count of 1, media status and default port sent first, no information
  packets, IQ calibration first, receiver or receive paths off, network type 2,
  receive aggregation off, and running without the MAC start table.
- Those runs followed revision 3, which described no arbiter setup. With it, frames
  leave: see "Bench result" of the arbiter section.
- `RCR` bit 7 with network type 0 drops every probe response, also from the
  programmed BSSID. Beacons of that BSSID still arrive.
- An unanswered data frame leaves its queue after about 180 ms. After H2C `0x01` with
  connected 0 it leaves after 2 ms, and after connected 1 again after 180 ms.
  Management frames are not affected. H2C `0x01` also sets `CR` bit 9. Report the
  peer on association, before its key handshake.
- With `CR` bit 9 set and no key loaded, protected frames arrive unaltered: the FCS
  was right on 91 of 91, none with an ICV error, network type 0 and 2 alike.
- In a scan with `0x0550` bit 3 clear, access points repeated their probe responses
  (42 for 5 requests). With bit 3 set there were 15, as after a fresh start.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Archer T3U `2357:012d` SuperSpeed descriptors and `bMaxBurst` (high
  speed verified above).
- [UNKNOWN] Chips used in later T3U revisions. Compare VID:PID, `bcdDevice`
  and `0x00f0` with the printed hardware version.
- [UNKNOWN] Whether word `0x38` can be written while `0x0070[26]` is 0 on the
  bench board. The reference turns LTE coexistence off before it sets the bit.
- [UNKNOWN] The purpose of `0xff1a`, and whether the Bluetooth scheduling H2C
  commands affect a board without Bluetooth.
- [UNKNOWN] Bits 15:12 of `0x0418`, the layout of `0x0414` and the empty-flag
  positions other than 8 and 9. Queue one frame per class and compare.
- [UNKNOWN] Whether `0x1d00` and `0x1d80` can be read by any method.
- [UNKNOWN] The chip ID byte at `0x00fc` on the bench T3U.
- [UNKNOWN] Firmware signature and minimum compatible version. A traced successful boot with a user-supplied image helps.
- [UNKNOWN] Units of the receive aggregation size and timeout. Measure transfer
  lengths while varying one field.
- [UNKNOWN] The mapping from power index to radiated power on this board. Until settled, keep transmit power at a measured safe value.
- [UNKNOWN] Whether any useful reception is possible without a PHY profile, and
  which analog registers matter. Compare receive counters on a known signal.
- [UNKNOWN] Whether the companion write to `0x04e0` is needed on all cuts.
- [UNKNOWN] Location of the hardware security configuration beyond `CR` bit 9.
  Confirm by receiving an undecrypted protected frame with a known key.

## Revision Log

- 2026-12-30 · r6 · Bench result: the WLAN grant releases the transmit queues, and probe
  responses arrive on both bands. Recorded word `0x38` at power-on and after download,
  the effect of the BSSID filter, of the peer report and of the beacon function, and
  that energy-detect writes are not needed on this adapter.
- 2026-12-30 · r5 · Confirmed the arbiter access opcodes, grant fields, path owner
  bit and the save and restore of word `0x38` against the public coexistence
  interface. Made the order exact: the owner bit is set again after the grants.
  Added the priority bits, the Bluetooth status word, `0xff1a`, the shared-antenna tables
  and the RFE types without a switch.
- 2026-12-30 · r4 · Added the antenna arbiter and WLAN grant, the save and restore
  of its word across firmware download, energy-detect setup, decoded queue words
  and a deciding experiment. Corrected the MAC start table order (after MAC init,
  not before) and the claim that front-end switches explained the failed
  transmission. Completed the TX descriptor and TX power facts.
- 2026-12-29 · r3 · Recorded MAC start ordering (MAC profile table before MAC
  init), complete MAC TX/WMAC init registers, 2T2R TRX path setup, path A RF
  mode LUT, RFE pin-mux and DPDT WLAN switch init, per-band baseband/RFE
  front-end switch tables for RFE types 2/3/5, RX-path toggle during gain
  restart, null-data TX descriptor handling, and live Archer T3U bench
  observations.
- 2026-12-29 · r2 · "Boundary for PHY tables": values stay out of the
  repository, and the host installer tools may fetch the user's own upstream
  files at install time. Recorded the form of the 5 GHz synthesizer constant.
- 2026-12-25 · r1 · Recorded USB identity, register access, power, EFUSE,
  firmware, mailbox, RF, descriptor and filter interfaces, and the external
  firmware and PHY profile boundaries. No hardware probe yet.
