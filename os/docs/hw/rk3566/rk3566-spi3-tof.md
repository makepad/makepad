---
doc_id: rk3566.rk3566-spi3-tof
platform: rk3566
last_verified: 2027-01-01
revision: 2
confidence: PROVISIONAL
upstream_baseline: "Live device tree, clock readings and depth service journal of an owned face-board-v1 robot; ST VL53L8CX datasheet DS14161 Rev 12 (July 2025); ST user manual UM3109 Rev 7 (April 2024) and Rev 8 (3 MHz SPI clock correction); Rockchip RK3568 TRM V1.1 through the RK3566 map"
applies_to: "MicroDuck face board V1.0, RK3566, ST VL53L8CX depth sensor on SPI3_M0"
---

# RK3566 SPI3 and the VL53L8CX depth sensor

This is a Stage A specification of the head's time-of-flight sensor: its wiring, its SPI transactions, and two gates to bring it up. **No MakepadOS code has talked to it.** Shared SoC facts are in [the RK3566 map](rk3566-soc-io-map.md), the rest of the board in [its own file](microduck-face-board-v1.md).

| Tag | Meaning in this file |
|---|---|
| [DT-VERIFIED] | The device tree of the owned robot shows it |
| [VERIFIED-HW] | The running stock system on that robot reported it. MakepadOS has not seen it |
| [DATASHEET] | DS14161 Rev 12 |
| [MANUAL] | UM3109 Rev 7 (Rev 8 for the 3 MHz SPI clock correction) |
| [PROVISIONAL], [UNKNOWN] | As in [the library index](../README.md#evidence-and-licensing) |

**VERIFY ON HARDWARE** marks what a driver must measure first. A driver must not replace such a mark with a guess.

**What the sensor needs to range is mostly not public.** The datasheet and the manual describe the bus and the results, and leave registers, firmware and messages to ST's own driver. This file takes nothing from that driver. Gate 1 can be built from what is here. Gate 2 cannot be finished: see [what blocks ranging](#what-blocks-ranging).

[VERIFIED-HW] The journal of the stock depth service names a VL53L8CX that ranges in 8x8 zones at 15 Hz. This answers the board file's open question about the device on SPI3. Its rule to send nothing on SPI3 stands until that file is revised.

## SPI3 controller

| Item | Value | Evidence |
|---|---|---|
| Base | 0xfe640000 | [DT-VERIFIED] |
| Interrupt | SPI 106, INTID 138 | [DT-VERIFIED] |
| Function clock `clk_spi3` | 198 MHz, from `gpll_200m` | [VERIFIED-HW] |
| Bus clock `pclk_spi3` | 99 MHz, from `gpll_100m` | [VERIFIED-HW] |
| Clock limit in the tree | 8 MHz | [DT-VERIFIED] |
| Pin group | M0: SYS_GRF+0x30c bit 6 = 0 | From the TRM, in the RK3566 map |
| Clock gates, source select and resets | [UNKNOWN] | Not in the RK3566 map. Add them there from the TRM first |
| Registers and FIFO depth | [UNKNOWN] | Same |

### Clock rate

**Run the bus at 3 MHz or less**, although the tree allows 8 MHz:

- [DATASHEET] Table 8 gives 3 MHz as the maximum. Revision 3 of April 2023 lowered it to that.
- [MANUAL] UM3109 Revision 8 also corrected the earlier 20 MHz figure to 3 MHz, matching the datasheet.
- The tree's value is a limit for the controller's client, not a reading. [UNKNOWN] The rate the stock system uses.

198 MHz divided by 66 is exactly 3 MHz. [PROVISIONAL] The controller takes even divisors only. Take the divisor from the clock rate read back, not from the table above.

### Pins

[DT-VERIFIED] for the four SPI3_M0 pads/functions and the GPIO line names `TOF_INT` (gpio-142) and `TOF_SYNC` (gpio-143). The sideband mux (`0`) and input direction for `TOF_INT`/`TOF_SYNC` are [PROVISIONAL] intended configuration pending hardware readback. The registers follow from the mux rule in the RK3566 map: offsets in SYS_GRF, write-masked.

| Signal | Pad | Function | Field |
|---|---|---|---|
| TOF_CS, `SPI3_CS0_M0` | GPIO4_A6 (gpio-134) | 4 | 0x064 [10:8] |
| TOF_MISO, `SPI3_MISO_M0` | GPIO4_B0 (gpio-136) | 4 | 0x068 [2:0] |
| TOF_MOSI, `SPI3_MOSI_M0` | GPIO4_B2 (gpio-138) | 4 | 0x068 [10:8] |
| TOF_CLK, `SPI3_CLK_M0` | GPIO4_B3 (gpio-139) | 4 | 0x068 [14:12] |
| TOF_INT | GPIO4_B6 (gpio-142) | 0, input | 0x06c [10:8] |
| TOF_SYNC | GPIO4_B7 (gpio-143) | 0 | 0x06c [14:12] |

- GPIO4_B4 and B5 share register 0x06c and belong to the camera's I2C bus. Write with the mask of the own fields only.
- [DATASHEET] The sensor's I/O supply is 1.2 V or 1.8 V, and 1.98 V is its absolute maximum. [PROVISIONAL] These pads are in VCCIO6, like the camera's GPIO4_B4, which the loader leaves at 1.8 V. **VERIFY ON HARDWARE**: confirm the domain of each pad in the TRM, and read its level back **before driving a pin**. A 3.3 V level can destroy the sensor.
- [UNKNOWN] Whether TOF_SYNC goes to the sensor's SYNC input or to its LPn input. They are two pins with unrelated functions. Leave the pad as an input.

## Sensor interface

### Pins of the sensor

[DATASHEET] Table 3, unless marked.

| Pin | Role |
|---|---|
| SPI_I2C_N | High selects SPI, low I2C |
| NCS | Chip select, active low |
| GPIO1 | Interrupt output. Open drain, needs a pull-up |
| GPIO2 | SYNC input. Needs a pull-up. [MANUAL] Used only if external synchronisation is turned on; then a rising edge starts a measurement |
| LPn | Enables I2C. Not used with SPI, and tied high |
| AVDD / CORE_1V8 / IOVDD | 3.3 V / 1.8 V / 1.2 or 1.8 V |

- [PROVISIONAL] An open drain with a pull-up makes the interrupt active low. Neither document says so. **VERIFY ON HARDWARE**.
- [MANUAL] The interrupt clears itself after about 100 us. **Latch its edge.** At 15 Hz a loop that reads the level will miss nearly every pulse.
- [DATASHEET] There is no reset pin. [MANUAL] A reset is all three supplies off for 10 ms. [UNKNOWN] Whether this board can switch them.

### SPI transactions

[DATASHEET] Section 5.

| Item | Value |
|---|---|
| Mode | Clock polarity 1, phase 1 (mode 3). Data is captured on the rising edge |
| Bit order | Most significant bit first |
| Header | 16 bits: bit 15 is 1 to write and 0 to read, bits [14:0] are the register |
| Data | 8-bit registers, straight after the header, with no dummy byte |
| Length | Any. The register number goes up by one for each byte |
| During the header | MISO repeats the address. Discard those two bytes |
| Pause | The clock may stop inside a transaction for any time |
| Chip select | Going high ends the transaction at once. It must stay low from the header to the last byte |

```text
write 0x7fff <- 0x00            MOSI: ff ff 00
read 2 bytes from 0x0000        MOSI: 00 00 xx xx       MISO: -- -- ID REV
```

A FIFO smaller than a transaction is no problem while software refills it with chip select held low. Otherwise split the transfer and send a new header with the next address. [UNKNOWN] Whether the controller holds chip select by itself when its FIFO runs empty. **VERIFY ON HARDWARE**.

### Registers

[PROVISIONAL] for the whole table. Neither the datasheet nor the manual gives these values. Gate 1 is their test.

| Page | Register | Meaning |
|---|---|---|
| any | 0x7fff | Page select |
| 0 | 0x0000 | Device ID: 0xf0 |
| 0 | 0x0001 | Revision ID: 0x0c for VL53L8CX, 0x02 for VL53L5CX |

- A page has 32 KiB: the 15-bit address (`0x0000..=0x7fff`). Its last byte (`0x7fff`) aliases the page select register, and [UNKNOWN] where a write spanning `0x7fff` goes. Drivers must reject any write whose chunking would address `0x7fff` as data before issuing bus I/O until a verified bank-write protocol settles page boundaries.
- [UNKNOWN] Whether 0x7fff reads back the selected page, and which page the stock software leaves selected.
- [UNKNOWN] Whether other members of the family, such as the VL53L8CH, have the same two IDs.
- The VL53L5CX has no SPI. Its ID on this bus points to a fault, although it is a known one — report it for diagnostics, and never permit firmware upload to a VL53L5CX ID.

## Gate 1: chip ID

1. Confirm the pads' voltage domain, then set the clock, the mode and the mux.
2. Read 0x7fff and keep the value.
3. Write 0 to 0x7fff. This is the only write before the chip is known, and it cannot be avoided.
4. Read two bytes from 0x0000 in a single transaction (requires bus `MAX_DATA >= 2`).
5. Attempt to write the kept value back to 0x7fff on both success and error. If this write fails (or if `0x7fff` does not read back the active page), the selected page is unknown; preserve both any earlier ID error and any restore error in diagnostics.
6. Accept `0xf0 / 0x0c` (`VL53L8CX`) as the sole SPI-capable sensor; recognize `0xf0 / 0x02` (`VL53L5CX`) strictly as a diagnostic mismatch (never eligible for upload). On any other value stop, and send nothing more.

All zeros or all ones can indicate a stuck/undriven MISO line, and [DATASHEET] Section 5 also notes that an unused register may return zero. Since MISO repeats the address during the 16-bit header, logging those two bytes distinguishes a wiring fault from a wrong page/register.

Every later operation selects its own page, so nothing depends on step 5 having worked.

## Gate 2: firmware and ranging

### Firmware

[MANUAL] The host writes about 84 KB of firmware into the sensor and then runs a start routine. Without power the sensor forgets it, so this is repeated at each power-up.

- The firmware is ST's. It is never committed, packaged or downloaded. The driver gets it at run time as bytes that its owner already has, from the stock system's own storage.
- At 3 MHz, 84 KiB take at least 0.23 s. Load in steps, so that other work can run in between.
- [PROVISIONAL] The bytes go to consecutive pages, each from register 0.
- [UNKNOWN] The file's place and name in the stock system, its exact size, and the number of its first page.

### Messages

[UNKNOWN] The host and the firmware exchange blocks, each with a header and a payload. The width of the header, its fields and their order, the unit of its length, the padding, and the byte order on the wire are not public. The driver has a codec for a 32-bit little-endian header, whose fields its caller must place. Even that shape is a working assumption.

### Results

[MANUAL] Tables 3 and 4.

| Item | Size for 8x8 with one target per zone | Unit |
|---|---|---|
| Distance | 128 bytes, 16 bits for each zone | Millimetres, **after** conversion by the host |
| Target status | 64 bytes | Code |

**The raw distance is not in millimetres.** Section 5.4 of the manual says that the host converts the firmware's format, and does not say how. [UNKNOWN] The scale, whether the raw value is signed, the byte order on the wire, and where a result keeps the two arrays.

| Status | Meaning | Confidence |
|---|---|---|
| 5 | Valid | 100 % |
| 6 | Valid, wrap-around not checked. Usual for the first frame | 50 % |
| 9 | Valid, with a large pulse: perhaps two targets merged | 50 % |
| 4 | Target not consistent | Below 50 % |
| 10 | Valid, but nothing was seen there in the frame before | Below 50 % |
| 12 | Blurred by another target | Below 50 % |
| 13 | Target with inconsistent data | Below 50 % |
| 255 | No target | None |
| 0 - 3, 7, 8, 11 | Not updated, or a failed check | Ignored |

The driver counts 4, 5, 6, 9, 10, 12 and 13 as having a distance, like the robot's other software. That is right for stopping at an obstacle, where a false alarm costs little. A map should use only 5, 6 and 9.

[MANUAL] The sensor starts in 4x4 mode. 8x8 must be asked for, before the rate is set.

### Zones and field of view

[DATASHEET] Sections 2.2 and 8.1.

- The field is a square of 45 by 45 degrees, 65 degrees across the diagonal. Range is 20 to 4000 mm.
- Zones count along a row first. The lens turns the picture over in both directions.
- [PROVISIONAL] Seen from behind the sensor and looking out, zone 0 is therefore the **top left** one and a row runs to the right. This is read from a figure that looks into the lens. **VERIFY ON HARDWARE** with a hand in one corner.
- [UNKNOWN] How the sensor is turned in the head.
- [PROVISIONAL] The driver gives each zone an equal angle of 5.625 degrees. The datasheet does not describe the lens that closely.
- [UNKNOWN] Whether the board's active firmware configuration reports distance along the zone's ray or forward-depth compensated along the Z axis (ST describes forward-depth compensation for the VL53L8CX, while the board's active configuration is unmeasured). In a corner zone the two differ by 12 %. A flat wall at a known distance settles it.

## What blocks ranging

1. The first firmware page and the start routine after the upload.
2. The header of the messages, and those that set 8x8 and 15 Hz and start ranging.
3. The layout and the scale of a result.
4. A register or message that tells of new data, if the interrupt is not used.

A capture of the stock service's own traffic on SPI3, on the owned robot, could settle all four. Keep the capture out of the repository: it contains the firmware.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] SPI3's clock gates, source select, resets, registers and FIFO depth. Settled by the TRM.
- [UNKNOWN] The voltage domain of GPIO4_A6 to B7. Settled by the TRM and a read of PMU_GRF+0x140 and 0x144.
- [UNKNOWN] The stock bus rate and SPI mode. Settled by reading SPI3's registers in the stock system.
- [PROVISIONAL] Page select, device ID and revision ID. Settled by Gate 1.
- [UNKNOWN] The four points of [what blocks ranging](#what-blocks-ranging). Settled by a capture.
- [UNKNOWN] What TOF_SYNC connects to. Settled by a schematic.
- [UNKNOWN] Polarity of the interrupt, orientation of the sensor and the meaning of a distance off the axis. Settled by the tests named above.

## Revision Log

- 2027-01-01 · r1 · Initial specification from the owned robot's tree and journal and from ST's public datasheet and manual.
- 2027-01-01 · r2 · Stage A clean-room revision: UM3109 Rev 8 3 MHz correction, provisional sideband pin tags, `0x7fff` write-boundary & `MAX_DATA >= 2` Gate 1 rules, stuck-line vs unused-register qualification, and VL53L8CX forward-depth note.
