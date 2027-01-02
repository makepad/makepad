---
doc_id: rk3566.rk3566-audio
platform: rk3566
last_verified: 2027-01-01
revision: 12
confidence: COMMUNITY-RE
upstream_baseline: "Rockchip RK3568 TRM Part 1 V1.1 (2021-03-01), Rockchip RK809 datasheets V1.01 and V1.8 (2021); register, clock and GPIO state of an owned face-board-v1 robot under its stock system"
applies_to: "MicroDuck face-board-v1, RK3566: PDM microphone, I2S1 speaker path, RK809 codec"
---

# RK3566 audio with the RK809 codec

Registers, clocks and limits of the two audio paths of the MicroDuck's head. Wiring is in [the board specification](microduck-face-board-v1.md#audio), shared SoC facts in [the RK3566 map](rk3566-soc-io-map.md). MakepadOS has played its first chimes with it.

SoC facts without a tag are [COMMUNITY-RE], from the published RK3568 manual, which covers the RK3566. Codec facts are from the RK809 datasheet. The manual's PDM, I2S and GRF chapters are scanned pages that were read by OCR; the two pages with the PDM control and clock fields were also checked by eye. **VERIFY ON HARDWARE** marks what to measure first. [What the stock system leaves set up](#stock-state-of-the-speaker-path) was read on an owned robot.

## Clocks, resets and routing

All write-masked, except the fraction register. Gate 1 stops, reset 1 holds.

| Item | Register | Fields |
|---|---|---|
| I2S1 TX clock | CRU+0x13c | MCLK output 15: 0 the controller's clock, 1 12 MHz (reset). Mux [11:10]: 0 divided source, 1 fraction, 2 pad, 3 12 MHz. Source [9:8]: 0 GPLL, 1 CPLL (reset), 2 NPLL. Divider minus 1 [6:0] |
| I2S1 TX fraction | CRU+0x140 | Numerator [31:16], denominator [15:0]. **No write mask** |
| PDM clock | CRU+0x15c | [9:8]: 0 GPLL tap of nominal 300 MHz (reset), 1 CPLL 250 MHz, 2 GPLL 200 MHz, 3 GPLL 100 MHz |
| GPLL tap for 0 | CRU+0x22c | Divider minus 1 [12:8], reset 3. With the GPLL at 1188 MHz the tap is 297 MHz |
| Its gate | CRU+0x38c | 1 |
| Gates | CRU+0x314 | Audio bus 1 and 3, shared with the interrupt controller: never close them. I2S1 bus 11, PDM bus 14, PDM clock 15 |
| Gates | CRU+0x318 | I2S1 TX: source 8, fraction 9, clock 10, MCLK output 11 |
| Resets | CRU+0x410 / +0x414 | I2S1 bus 12 / I2S1 TX 2, RX 3, PDM bus 7, PDM 8 |
| Pin group | SYS_GRF+0x310 / +0x314 | I2S1 [11:10] / PDM [1:0]: value = group number, reset 0 |
| MCLK pad | SYS_GRF+0x504 / +0x508 | Bit 5: 1 the pad carries the TX clock / bit 1: 1 the TX clock comes from the CRU |

12.288 MHz is half of a 1188 MHz GPLL times 256/12375, exactly. [VERIFIED-HW] The stock system reports another split: the divider passes all 1188 MHz, and the fraction makes 12.288 MHz from that. So the fraction takes an input of 1188 MHz, and the 594 MHz of this specification are within that. [PROVISIONAL] The manual states no limit for the input rate or the ratio. **VERIFY ON HARDWARE** by counting FIFO frames against the system timer.

## PDM receiver

0xfe440000. FIFO: 128 words of 32 bits.

| Offset | Register | Fields |
|---|---|---|
| 0x00 | SYSCONFIG | Start 2. Clear 0: write 1, reads 1 until done |
| 0x04 | CTRL0 | Left justified 31; paths 3 to 0 enabled 30 to 27; 26 one 16-bit sample per word instead of two; gate unused filters 25; half scale in the CIC 24; integer divider for the filter [23:16]; integer divider [15:8]; rate class [7:5]: 1 16 kHz, 2 32 kHz, 3 48 kHz, 4 96 kHz; sample width minus 1 [4:0] |
| 0x08 | CTRL1 | Fraction: numerator [31:16], denominator [15:0] |
| 0x0c | CLK_CTRL | Data line of path 3 [15:14], 2 [13:12], 1 [11:10], 0 [9:8]; clock on 5; integer divider 4; swap channels 3; bypass the compensation filter 2; CIC ratio [1:0]: 0 16, 1 8, 2 4 |
| 0x10 | HPF_CTRL | Left 3, right 2; corner [1:0]: 3.79, 60, 243, 493 Hz |
| 0x14 | FIFO_CTRL | Threshold minus 1 [14:8]; level [7:0], read-only |
| 0x18 | DMA_CTRL | Enable 8; watermark minus 1 [6:0] |
| 0x1c / 0x20 / 0x24 | Interrupt enable / clear / state | Overflow 1, threshold 0. Only the overflow has a clear bit |
| 0x30 | RXFIFO | Reading takes one word: with two samples per word, left in [15:0] and right in [31:16] |
| 0x58 | VERSION | 0x59313031 |

CTRL0, CTRL1 and the clock fields accept writes only while the receiver is stopped. The microphone clock is 3.072 MHz for the 48 kHz family and 2.048 MHz for the 16 kHz family. The input map 1, 0, 2, 3 is 0xe100 in CLK_CTRL.

[PROVISIONAL] Microphone clock = block clock x numerator / denominator. The manual names the fields but gives no formula; the reset value 3000/60000 and a 61.44 MHz input give 3.072 MHz. [UNKNOWN] What the filter's own divider does in fractional mode. Leave it at reset.

[VERIFIED-HW] With a microphone clock of 2.048 MHz, rate class 1 and CIC code 0, ratio 16, 8,003 frames came in 1,000,379 us: half the nominal rate. [PROVISIONAL] So frames per second = microphone clock / (CIC ratio x 16), where the 16 are inferred from that one measurement. Then these setups give the nominal rates:

| Rate | Microphone clock | Rate class | CIC code, ratio |
|---|---|---|---|
| 16 kHz | 2.048 MHz | 1 | 1, 8 |
| 48 kHz | 3.072 MHz | 3 | 2, 4 |

**VERIFY ON HARDWARE**: count frames. The kernel does so for a second in each boot that stays, and offers the microphones only if 16,000 a second came, within 5 %.

Interrupt: SPI 76, INTID 108, level-high. The threshold's state has no clear bit, so reading the FIFO below the threshold is what takes the line down. With a threshold of 64 frames, 16 kHz give an interrupt every 4 ms and 4 ms to answer it.

## I2S1 transmitter

0xfe410000. Each path has a FIFO of 32 words of 32 bits.

| Offset | Register | Fields |
|---|---|---|
| 0x00 / 0x04 | TXCR / RXCR | Path selects, reset 0x72000000 / 0x01c80000; channels [16:15], 0 two; one sample per word 14; LSB first 11; format [10:9], 0 I2S; transfer [6:5], 0 I2S; width minus 1 [4:0] |
| 0x08 | CKR | Common LRCK [29:28]: 1 the transmitter's for both; slave 27; polarities 26 to 24; bit clocks per frame minus 1, RX [15:8] and TX [7:0] |
| 0x0c / 0x2c | TX / RX FIFO level | Path 0 [5:0] |
| 0x10 | DMACR | RX enable 24, level [20:16]; TX enable 8, level [4:0] |
| 0x14 | INTCR | RX threshold [24:20]; TX threshold [8:4]; clear underrun 2; enable underrun 1 and empty 0 |
| 0x18 | INTSR | TX underrun 1, TX empty 0 |
| 0x1c | XFER | RX 1, TX 0 |
| 0x20 | CLR | RX 1, TX 0. Write 1, reads 1 until done |
| 0x24 / 0x28 | TXDR / RXDR | Two 16-bit samples per word: left in [15:0] |
| 0x38 | CLKDIV | Master clock per bit clock, minus 1: RX [15:8], TX [7:0] |
| 0x3c | VERSION | [VERIFIED-HW] 0x20150001 |

With MCLK at 12.288 MHz: CLKDIV 3 gives a 3.072 MHz bit clock, 63 in CKR gives 48 kHz. Order: stop, clear and wait, configure, start.

[UNKNOWN] What the pad carries while the FIFO is empty. A driver must write silence and never let the FIFO run dry.

## RK809 codec

At 0x20 on I2C0, 8-bit registers. **The same address holds the regulators of the CPU, the logic and the DRAM.**

| Range | Block | Access |
|---|---|---|
| 0x00 - 0x11 | Real-time clock | Never write |
| 0x12 - 0x4f | Codec | The only range a codec driver may write |
| 0x50 - 0xb0 | Battery gauge | Never write |
| 0xb7 - 0xfe | Supplies, identity, power sequencing, interrupts, GPIO | Never write |

- Inside the codec range, 0x19, 0x1c, 0x1d, 0x25, 0x26, 0x2e, 0x33 and 0x34 are not in the register list, 0x16 has a name but no description, and 0x23, 0x24, 0x2d, 0x39 and 0x3a are read-only.
- 0x40 and 0x41 drive the chip's own class D output. The board does not use it.
- A driver writes one byte per transfer. A longer write that starts at 0x4f could go on into 0x50.
- Identity, read-only: 0xed reads 0x80, and the high half of 0xee reads 9.
- [DATASHEET] The supplies' enables are at 0xb1 to 0xb4, the voltages of bucks 1 to 4 at 0xbb, 0xbe, 0xc1 and 0xc4, those of LDOs 1 to 9 at every second address from 0xcc to 0xdc, and the setup of buck 5 at 0xde: RK809 datasheet V2.4, pages 52, 53 and 93 to 116. All are static settings, and no read has a side effect. They are only for reading, to compare them before and after.
- [VERIFIED-HW] Under the stock system these 18 registers read, in that order: ff ff ff ff, 1e 20 00 20, 0c 0c 0c 6c 6c 6c 30 30 30, 09.

| Address | Register | Fields |
|---|---|---|
| 0x12 | Volume control | 6: the DAC ignores its volume registers |
| 0x14 | Reset | 6: soft reset, which returns the volume to code 0 |
| 0x15 | Enables | DAC clock 3, I2S receive clock 2, DAC 1, I2S receive 0. High half: the ADC side |
| 0x17 | Reference | 7 internal, do not write. 6 codec 1.8 V supply. Bias off 2, reference buffer off 1 |
| 0x2f | DAC power, 1 off | Class D 2, left 1, right 0 |
| 0x30 | DAC power control | Automatic power 7, smart power on 5 and off 4. Read-only status: DAC muted 1, DAC powered 0. Reset 0x82 |
| 0x31 / 0x32 | DAC volume, left / right | -0.375 dB per step. **Codes 0 to 2 are not allowed**, so the loudest is 3, -1.125 dB. 0xff is -95 dB. **They reset to 0** |
| 0x35 | DAC rate and polarity | 5 and 4: 1 turns the volume into gain. [2:0] 2: 48 kHz |
| 0x38 | DAC mute | 0: muted. Reset 0xa0, not muted |
| 0x3d | Headphone | Off 7 to 5; boost [4:3]: 0, 3, 6, 9 dB |
| 0x3f | Headphone pump | Enable 4, discharge 3, voltage [1:0] |
| 0x4b / 0x4e | I2S receive / transmit width | 0x0f 16 bits, 0x17 24 bits. No other code is defined |

[DATASHEET, V1.8 section 4.4.3] The headphone path for MCLK 12.288 MHz and 48 kHz, as register = value:

1. 0x30 = 0x02, 0x15 = 0xff, 0x17 = 0x40
2. PLL: 0x42 = 0x04, 0x43 = 0x58, 0x44 = 0x2d, 0x45 = 0x0c, 0x46 = 0xa5, 0x47 = 0x00
3. 0x35 = 0x02
4. I2S as a slave: 0x48, 0x49 and 0x4a = 0x00, 0x4b = 0x17, 0x4c = 0x20
5. 0x15 = 0x0f, 0x2f = 0x04
6. 0x3f = 0x11, 0x3d = 0x80

Bit 1 of 0x30 is read-only, so step 1 only turns the three power controls off: a driver writes 0x00.

This sequence sets no volume and no mute, so by itself it plays at the forbidden code 0. **Mute, set 0x35 = 0x02, set both volumes to 0xff, clear bit 6 of 0x12, in this order, and read them all back first.** With bit 5 or 4 of 0x35 set, 0xff would be the most gain instead of the least. The register text says that bit 6 of 0x17 is for sleep only, but the sequence sets it.

## Stock state of the speaker path

[VERIFIED-HW] Board: face-board-v1. Configuration: the stock system with its speaker path selected, **at rest between two sounds**. The transmitter is stopped (XFER reads 0) and the codec is muted (bit 0 of 0x38 is set). These are the values that the stock system sets up, not a picture of it playing.

Clocks, each fed by the one before:

| Clock | Rate |
|---|---|
| I2S1 TX source | 1188 MHz |
| I2S1 TX fraction | 12.288 MHz |
| I2S1 TX clock, MCLK output, MCLK pad, codec MCLK | 12.288 MHz |
| I2S1 bus clock, on its own branch | 148.5 MHz |

I2S1, at 0xfe410000:

| Offset | Value | Meaning |
|---|---|---|
| 0x00 | 0x7200000f | TXCR: two channels, I2S, 16 bits |
| 0x04 | 0x01c8000f | RXCR: the same |
| 0x08 | 0x10003f3f | CKR: the transmitter's LRCK for both, 64 bit clocks per frame |
| 0x10 | 0x000f0010 | DMACR: both requests off, levels 15 and 16 |
| 0x1c | 0 | XFER: stopped |
| 0x30, 0x34 | 0x3eff | [UNKNOWN] Not described here. A driver leaves them alone |
| 0x38 | 0x0303 | CLKDIV: 3.072 MHz bit clock |

Codec. Every address of its range that is not listed read 0, apart from the read-only 0x23, 0x24, 0x39 and 0x3a, which read 0xff:

| Address | Value | Against the sequence above |
|---|---|---|
| 0x12 | 0x03 | Both volumes in use, no bypass |
| 0x13, 0x18, 0x1e, 0x27, 0x29 | 0xf4, 0xc8, 0x02, 0x70, 0x66 | Not in the sequence |
| 0x15 | 0x0e | Without the I2S receive bit, as the stream is stopped |
| 0x17 | 0x40 | Same |
| 0x2f | 0x04 | Same: class D off, both DACs on |
| 0x30 | 0x02 | Same: power controls off, and the status says muted |
| 0x31, 0x32 | 0x03 | The loudest allowed code |
| 0x35 | 0x02 | Same: 48 kHz, attenuation |
| 0x38 | 0x01 | Muted |
| 0x3d | 0x98 | Same stages on, with **9 dB of boost** |
| 0x3e | 0x1f | Not in the sequence |
| 0x3f | 0x11 | Same |
| 0x40, 0x41 | 0x69, 0x44 | Class D output, which 0x2f keeps off |
| 0x42 - 0x47 | 0x04, 0x58, 0x2d, 0x0c, 0xa5, 0x00 | Same PLL values |
| 0x48 - 0x4a | 0x00 | Same: I2S slave |
| 0x4b | 0x0f | 16 bits instead of 24 |
| 0x4c | 0x20 | Same |
| 0x4e | 0x0f | Transmit width 16 bits. Not needed to play |

The stock route is therefore the datasheet's headphone path. The first trials played without the boost. Live speech uses the stock level: code 3 and 9 dB of boost. The probe for the first sound stays at 0 dB.

[VERIFIED-HW] The amplifier's control pad, GPIO1_B0, is line 40 of the stock system, an output, and **high** with the speaker path selected. Its line is not marked as inverted. [DT-VERIFIED] The pad's configuration has a pull-down. [VERIFIED-HW] The amplifier is **active high**: [the second chime](#bring-up-order) was heard with the pad high and not with it low.

## Bring-up order

1. The amplifier pad as an output at its off level, low, before anything else.
2. MCLK and I2S1, sending zeros.
3. The codec's identity, then mute, then the sequence above. Check that the regulators' registers have not changed: read them before and after.
4. Unmute the codec, let its output settle, and only then turn the amplifier on. Start with a signal at -40 dB of full scale. To stop: fade to zeros, amplifier off, mute the codec, and stop the clocks last.
5. The PDM receiver. Count frames per second, and find which channels carry a microphone. [VERIFIED-HW] Wait 400 ms after the receiver's start before a level counts: 100 ms were too short.

[VERIFIED-HW] The first two chimes, in MakepadOS's nineteenth and twentieth trial boots. The head's microphones listened for 200 ms at a time. The first silence began 100 ms after the receiver's start in the one, and 400 ms in the other:

| Window | RMS, 19th | Peak | Frames | RMS, 20th | Peak | Frames |
|---|---|---|---|---|---|---|
| First silence | 53.7 | 224 | 1613 | 31.5 | 109 | 1613 |
| Chime, GPIO1_B0 high | 86.8 | 338 | 1660 | 89.5 | 341 | 1661 |
| Chime, GPIO1_B0 low | 15.5 | 54 | 1660 | 43.8 | 134 | 1660 |
| Silence, GPIO1_B0 low | 15.1 | 45 | 1655 | 30.4 | 88 | 1655 |

In both, neither FIFO ran dry or over, the codec stopped without an error, and none of the 18 supply registers had changed. The nineteenth did not decide, because its first silence was too loud. The twentieth did: both silences are at about a third of the chime's RMS, and the chime with the pad low is at half of it, in a room that was louder than the first time. [UNKNOWN] Why 100 ms are too short: the receiver's high-pass filter, 60 Hz nominal and 30 Hz at half the frame rate, would be done within them by itself.

## Open Unknowns & Active RE Frontier

- [VERIFIED-HW] The datasheet's sequence alone plays. The stock system sets up the same route, but also 0x3e and five other registers that the sequence leaves out. [UNKNOWN] What they add.
- [UNKNOWN] How long the headphone stage and the amplifier take to settle. Settled by step 4 with a scope or a microphone.
- [UNKNOWN] Whether both channels of `facemic` carry a microphone. Settled by step 5.
- [UNKNOWN] The speaker's power limit. The stock system's level, code 3 with 9 dB of headphone boost, is the most that a driver sets. How loud the samples are that the stock system plays at it was not recorded.
- [PROVISIONAL] The fraction formulas of both clocks. Settled by counting frames.

## Revision Log

- 2027-01-01 · r12 · The CIC ratios for the nominal rates of the microphones, from the measured half rate, and their interrupt.
- 2027-01-01 · r11 · Live speech plays with the 9 dB of headphone boost that the stock system sets. The first-sound probe stays at 0 dB.
- 2027-01-01 · r10 · The amplifier is active high, and 400 ms are enough for the microphones: the levels of the second chime.
- 2027-01-01 · r9 · The levels of the first chime, and a longer wait for the microphones.
- 2027-01-01 · r8 · The I2S version of the silicon, and the measured rate of the microphones.
- 2027-01-01 · r7 · The addresses of the supplies are checked against the datasheet and a register dump. The stop order while the amplifier's active level is unknown.
- 2027-01-01 · r6 · The registers to compare around the first sound.
- 2027-01-01 · r5 · The amplifier's active level is an inference until the off level is measured.
- 2027-01-01 · r4 · The stock state of the clocks, I2S1 and the codec on an owned robot, the amplifier's pad, and the stop order.
- 2026-12-31 · r3 · The volume's direction before its level, and the undefined width codes.
- 2026-12-31 · r2 · Read-only status bits of 0x30, the inherited volume bypass and the amplifier's off level.
- 2026-12-31 · r1 · Initial audio specification from the RK3568 TRM and the RK809 datasheets. No hardware observation yet.
