---
doc_id: dho900.dho900-fpga-instrument-map
platform: dho900
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "MakepadOS b15883ea72, DHO924S board drivers"
applies_to: "Rigol DHO924S with RK3399 and XC7Z015"
---

# DHO924S acquisition, generation and input protocols

## Configuration and sample clock

[COMMUNITY-RE] The XC7Z015 owns its QSPI and selects an existing image on a SPI1 BOOT request. Wire bytes for the main slot are **0d 42 4f 4f 54 0d 00 40 00 00**. [VERIFIED-HW] The recorded DHO924S SPI1 boot transaction uses big-endian slot bytes. The host transmits no raw bitstream on this path. [UNKNOWN] The extracts supply no verified host-side bit-reversed Xilinx bitstream loading path. Keep slot selection separate from any future raw loader.

Before BOOT, stop XDMA, discard BAR mappings and tear down PCIe. The driver waits three seconds, trains the link and checks BAR1 +0x4000. Main version 0xe2072115 permits instrument setup. Factory version 0xe1060816 means the early BOOT may have been missed; tear down before repeating. The implementation permits two repeat attempts. Polling a successful link alone cannot establish the running image. All instrument registers below are 32-bit **BAR1 byte offsets**. [BAR0 DMA engine](rk3399-soc-io-map.md#pcie-and-dma)

The LMX2582 uses a write-only three-wire bus. LE is GPIO0_A6, clock GPIO0_A3, data GPIO0_A2. Send 24 bits MSB first, write bit zero, seven-bit register index then sixteen data bits. Sample data on rising clock; pulse LE after the word. Program 46 words from high register to R0, with 50 ms between words. R0 starts calibration. The stock 100 MHz reference and N=25 with the prescaler give 5 GHz VCO, divided by four for 1.25 GHz. R38 [12:1] selects N, R44/R45 the numerator, R40/R41 denominator, R35/R36 the output divider. Verify the BAR1 +0x1210 counter is 62494–62506 after lane alignment.

## Four RT1642 front ends

GPIO2_B3/B2/B1 provide SCLK/MOSI/MISO. In channel order the chip selects are GPIO2_B4/A2/A5/A4. CS idles high, SPI mode zero, MSB first, half-period 5 µs. A write carries a register byte and a 16-bit word under one CS. Read with bit 7 set in the register byte. Register 0 returns the selected efuse bit. Keep one software shadow per register and channel for all write-only words.

| AFE register/field | Role |
|---|---|
| 0x07 [15], [14:13] | DC coupling and input gain path. AC clears bit 15; ground uses the readout path |
| 0x20 [2:0], 0x23 [13:11] | Input gain and path select |
| 0x29 [9:8], [7:6] | VGA and attenuation |
| 0x2a [13:12], [15:14] | SGA and return-path gains |
| 0x28 | 16-bit offset DAC. Apply calibrated slope/zero and saturate the code |
| 0x2e [13:11], [15:14] | Output mux and return mux |
| 0x2e [7:6], [10:9], [5:0] | Bandwidth filter A/B/C. 20 MHz = 0/0/5, 100 MHz = 1/0/23, 125 MHz = 2/0/23, full = 3/3/63 |
| 0x2a/0x2b and 0x2f–0x34 | Efuse select and per-chip trims. Last of six indexed values has five data bits |

Apply the calibrated scale record and channel gear GPIO together. Preserve unrelated shadow bits when updating a field. Reapply scale and offset after a bandwidth change. Only parse calibration from this specific instrument.

## ADC, SPU, SCU and memory calibration

| BAR1 offset | Programming contract |
|---|---|
| 0x1034 / 0x1038 | ADC SPI command / returned data. Bit 24 starts, bit 23 reads, [22:16] register, [15:0] value. Allow 100 µs for read result |
| 0x1000 / 0x1014 | SPU control / ADC control. Bit 1 of SPU pulses sync. Pulse ADC control bit 2 to latch lane error data |
| 0x1018, 0x1024/0x1028 | IDELAY scan and two 14-lane error masks. Sweep 32 taps for 28 lanes |
| 0x1020 / 0x1030 | Core alignment / preamble observation |
| 0x1008 [29] | DDR3 MIG init pass. Require it before enabling acquisition |
| 0x1470/74/7c, 0x1484/8c, 0x1494 | Six DDR skip-tap fields, loaded with SPU control bit 3 set |
| 0x14a0, 0x14a4, 0x1498, 0x14ac, 0x14b4 | MIG coarse write level, MPR capture, write-level capture, final PRBS DQS and DQ IDELAY observations |

On cold start, qualify the FPGA image and clock, initialise each AFE and read its own trim, then apply ADC words, SPU and SCU reset states. Select the ADC register's wire XOR mask (0x00→0x00e1, 0x0d→0x3000, 0x0f→0x7000, 0x54→0x1041, 0x55→0x0004). Inspect MIG results, clear memory reset and require DDR init. Apply available factory ADC mode and DDR tap records and recheck DDR. Sweep sync delay 0–7 for the falling edge of ADC reg 7 bit 1. With test pattern active scan the lane eyes using lane 2 as the reference. If scanning fails record the fallback to stored delays. Restore normal data, check the clock count, align preambles, apply trim and verify before reporting samples.

After trim the driver restores normal data, repeats preamble alignment, waits 1 ms, and sets all four AFE offset words at 0x1418 + 4n to 0x8000. Raw acquisition skips the display interpolation sinc RAM. Enable the four high-impedance AFE paths, set SCU mode bit 23 for analogue streaming and clear bits 24 and 26 for LA. [VERIFIED-HW] The landed driver records ADC control (0x1014) = 0x14f01301 at this point on the observed unit.

## Trigger and waveform readout

The twelve trigger forms are edge, pulse width, slope, runt, window, timeout, delay, pattern, duration, setup/hold, Nth edge and video. TPU register reads return zero. Preserve persistent fields in shadows and pulse strobes separately.

| Trigger field | Encoding |
|---|---|
| Engine 0/1/2 control | 0x201c / 0x2034 / 0x204c. Source A [5:0], edge A [7:6], source B [13:8], edge B [15:14], pattern [23:16], timing condition [26:24] |
| Engine timing | Two 48-bit times, low words at +4/+8 and high halves at +0xc. Engine tick 1.6 ns |
| Levels | A/B pairs CH1 0x2004/08, CH2 0x200c/10, CH3 0x20b8/bc, CH4 0x20c0/c4. AC-line source 48, external 49 |
| Logic | 0x2014/18, two bits per channel: 0 ignore, 2 high, 3 low. Operator [11:10] AND/OR/NOR = 0/1/2 |
| Mode | 0x205c [4:0] mode, [5] force pulse, [10:6] re-arm selection, [12] bypass. Holdoff and Nth-edge timeout use 6.4 ns ticks |
| SCU status | 0x4034. Decode auto bit 6, triggered bit 7, run bit 5 and wait bit 4 in that order. Bit 13 acknowledges stop |

For analogue channel 1–4 the comparator indices A and B are twice the zero-based channel index and that value plus one. Digital inputs D0–15 use indices 32–47. Convert the voltage threshold to ADC codes by truncating 32768 + 7500 × voltage / (volts per division × gain), then clamp to 1…65534. The low half of the comparator word holds the upper threshold and the high half holds the lower. Normal and high noise rejection use hysteresis widths of 0.3 and 0.7 division.

| Trigger selection | Engine and qualification |
|---|---|
| Edge / pulse width | Engine 0 uses both comparator sides with polarity-selected edges. Pulse width places the minimum accepted width in T1 |
| Slope / runt | Slope tests the traversal between two levels against an upper bound in T2. A positive runt crosses the low level without reaching the high level |
| Window / timeout | Engines 0 and 1 combine the two boundary events. A timed window requires the programmed dwell. Timeout requires no selected rising edge for T1 |
| Delay / pattern | Delay compares an edge on each of two sources against T1. Pattern gates a selected edge with the channel logic word |
| Duration / setup and hold | Duration qualifies a logic pattern by elapsed T1. Setup and hold use separate engines with their respective limits in T2 |
| Nth edge | Mode 3 with re-arm selection 0x17. Load idle interval in 6.4 ns ticks at 0x2068/6c and edge count at 0x2070 |
| Video | Mode 14 uses engines 0 and 2. At 0x21a4 the line number starts at bit 2. At 0x21a8 sync and line timing occupy the low and high halves in 4 ns units. At 0x21ac line count occupies [21:11]. PAL/NTSC profiles select 625/525 lines |

One enabled channel uses the full 1.25 GSa/s. Two use 625 MSa/s each. Three or four use the four-lane layout at 312.5 MSa/s. Set decimation, depth, pre/post counts, WPU gain/offset and TPU source/levels with the record stopped. Arm and wait for INFO +0x4080 bit 30. A timeout is a missing trigger; report a forced trigger explicitly.

For replay, set TX_LEN 0x1100 to requested points +0x248, first sample at 0x1108 and TX_WORDS 0x11f0 to points rounded up to eight. Assert frame control 0x1010 bit 31, configure record window and replay, receive exactly 2 × lane ratio × rounded points bytes on C2H. Release the strobe after transfer. After the eight-word header, unpack little-endian 16-bit sample words. Two-channel captures alternate the two enabled channels; three-channel captures retain four slots with the disabled channel discarded. Scale a sample by subtracting 32768 and multiplying by nV/div divided by 7500.

## AFG, logic analyser and factory data

AFG uses a 52-bit phase accumulator clocked at 156.25 MHz. Increment is floor(f / clock × 2⁵²). The 48-bit modulation accumulator uses 78.125 MHz. A/B/modulation bank selects at 0x3ff8/0x3ff0/0x3ff4 wrap the writes and return to zero. Write the four low-to-high increment words at 0x3048–0x3054. Phase at 0x3040 maps one turn to 65536. Upload one 8192-sample signed period through 0x3030/34/38. Sequence five output relay GPIOs with low four first, wait 3 ms, then apply the full code. Disable the output before releasing the generator path.

The 16-channel LA reads live bits at 0x12dc. Thresholds for D0–7 and D8–15 share 0x12d4. The conversion uses the calibrated zero plus 310.07 codes/V with input clamped to ±15 V for threshold programming. Keep this programming limit distinct from a probe voltage rating. The frequency counter has its own gate and totalise modes. DVM statistics operate on a completed acquisition. Roll transfers consume whole 216-byte chunks.

XADC at 0x1438 packs temperature [11:0] and VCCINT [27:16]. A zero word is unavailable. Convert temperature to °C as code × 503.975/4096 − 273.15, and rail voltage as code × 3/4096.

Factory calibration files have a 0x1c-byte little-endian header. Word offsets 0/4/8/0xc/0x10/0x14/0x18 carry header CRC, header body length (0x14), version, time, date, payload length and payload CRC respectively. Validate the header CRC across [0x08,0x1c), check bounded payload length and verify CRC-32 (reflected polynomial 0xedb88320, initial/final XOR all ones). DDR tap payloads use 48 bytes with little-endian words at 0, 8, 16, 24, 32, 40 and widths 6,12,12,12,10,12. Preserve calibration read-only.

## Front panel and touch

FT5422 is I2C2 address 0x38 with active-low reset GPIO4_A7, falling IRQ GPIO4_A6. Hold reset low for 5 ms, then allow 300 ms after release. Chip ID is 0x54. Read count from 0x02 and six bytes per contact beginning at 0x03. Count is low nibble, at most ten contacts. Byte 0 [7:6] encodes down/up/contact as 0/1/2; its low nibble and byte 1 form X. Byte 2 high nibble is ID and low nibble combines with byte 3 for Y. Byte 4 is weight, byte 5 high nibble is area. Reconcile contact IDs across frames, release vanished contacts, and transform to the 1024×600 panel coordinate system.

UART0 front-panel frames contain five bytes: 0xfa, command, data, CRC, 0xaf. CRC-7/MMC uses polynomial 0x09, initial zero, MSB first, over command and data. A zero data byte releases the held key or knob. A rejected frame may contain the next sync byte. Commands 1/2/3 carry LED masks [7:0]/[15:8]/[18:16], 4 power-LED flash, 5 power action, 6 version. For command 5, data 0/1/2/3 select UI loaded/off/cancel pending power-down/restart. Respond to the power key promptly when retaining power.

Key codes 0x01–0x1b in order are Ref, LA, GI, Horizontal Menu, Navigate, Nav Forward, Nav Play, Nav Back, Trigger Slope, Trigger Force, Clear, Run/Stop, Auto, Single, Measure, Cursor, Default, Analyse, Touch Lock, Quick, CH1, CH2, CH3, CH4, Math, Trigger Menu, Power. Encoder bases 0x8a/9a/aa/ba/ca/da/ea select horizontal position, vertical position, multipurpose 2/1, horizontal scale, vertical scale and trigger level. Add 0/1/2 for clockwise, counter-clockwise and push. LED bits 0–9 select Touch, LA, GI, B up/down, Intensity, B left/right, A left/right, A up/down, Slope2, Slope1. Bits 10–13 are CH1–4, 14/15 single orange/red, 16/17 run/stop.

## Register and field index

Offsets and masks below are hexadecimal. Within each device the register names follow the cited clean-room source. Base constants are physical addresses; other addresses are relative to the indicated block. Counts and timings retain the units in their names.

### FPGA image identification

[Register definitions](../../../platforms/rk3399/drivers/dho900_fpga/src/fpga_boot.rs)

| Symbol | Value |
|---|---|
| SLOT_FACTORY | 0x0 |
| SLOT_MAIN | 0x400000 |
| VERSION_MAIN | 0xe2072115 |
| VERSION_FACTORY | 0xe1060816 |
| REG_VERSION | 0x4000 |
| REG_VERSION_EXTRA | 0x401c |
| REG_DNA_LO | 0x4044 |
| REG_DNA_HI | 0x4048 |

### Clock synthesis

[Register definitions](../../../platforms/rk3399/drivers/dho900_fpga/src/pll_lmx2582.rs)

| Symbol | Value |
|---|---|
| STOCK_FREQ_HZ | 0x4a817c80 |
| ADC_CLK_REG | 0x1210 |
| ADC_CLK_MIN | 0xf41e |
| ADC_CLK_MAX | 0xf42a |
| WORD_GAP_NS | 0x2faf080 |
| N_STEP_HZ | 0xbebc200 |
| VCO_MIN_HZ | 0xd398b380 |
| VCO_MAX_HZ | 0x1a7316700 |
| CHDIV4_VCO_MAX_HZ | 0x12a05f200 |
| VTUNE_ADJ_FROM_HZ | 0x1836e2100 |
| PLL_N_MIN | 0x12 |

### RT1642 trim selectors

[Register definitions](../../../platforms/rk3399/drivers/dho900_fpga/src/afe_rt1642.rs)

| Symbol | Value |
|---|---|
| EFUSE_WORDS | 0x57, 0x60, 0x61, 0x62, 0x63, 0x64 |

### ADC interface, timing alignment and memory

[Register definitions](../../../platforms/rk3399/drivers/dho900_fpga/src/adc_spu.rs)

| Symbol | Value |
|---|---|
| SPU_CTRL | 0x1000 |
| DDR_STATUS | 0x1008 |
| FRAME_CTRL | 0x1010 |
| ADC_CTRL | 0x1014 |
| IDELAY | 0x1018 |
| CORE_ALIGN | 0x1020 |
| LANE_ERR_LO | 0x1024 |
| LANE_ERR_HI | 0x1028 |
| PREAMBLE | 0x1030 |
| ADC_SPI | 0x1034 |
| ADC_SPI_RD | 0x1038 |
| SPU_FINE_GAIN | 0x1058 |
| ADC_GAIN | 0x105c |
| ADC_CLK_COUNT | 0x1210 |
| AFE_OFFSET | 0x1418 |
| DAC_POLL | 0x1428 |
| DDR_TAPS | 0x1470, 0x1474, 0x147c, 0x1484, 0x148c, 0x1494 |
| MIG_RESULTS | 0x14a0, 0x14a4, 0x1498, 0x14ac, 0x14b4 |
| SCU_CTRL | 0x4004 |
| SCU_MODE | 0x4008 |
| DDR_INIT_PASS | 0x20000000 |
| LANES | 0x1c |
| IDELAY_TAPS | 0x20 |
| DEFAULT_LANE_DELAY | 0xa |
| ZERO_DELAYS | 0x1040080, 0x1048080, 0x1058080, 0x1058080, 0x1010000 |

### SCU, SPU, TPU and WPU

[Register definitions](../../../platforms/rk3399/drivers/dho900_fpga/src/acq_tpu_wpu.rs)

| Symbol | Value |
|---|---|
| ADC_RATE_HZ | 0x4a817c80 |
| DECIMATION_BASE_HZ | 0x3b9aca0 |
| HEADER_WORDS | 0x8 |
| COUNTS_PER_DIV | 0x1d4c |
| ZERO_CODE | 0x8000 |
| DECIM_A | 0x10d0 |
| DECIM_B | 0x10d4 |
| DECIM_C | 0x10d8 |
| SEGMENT | 0x10e0 |
| MEMSEL | 0x10e4 |
| SAMPLE_DELAY_A | 0x1080 |
| SAMPLE_DELAY_B | 0x1084 |
| INVERT | 0x1004 |
| TRIG_AVG | 0x404c |
| PRE | 0x4050 |
| POST | 0x4054 |
| GAIN | 0x14c8, 0x14d4, 0x14e0, 0x14ec |
| OFFSET | 0x14d0, 0x14dc, 0x14e8, 0x14f4 |
| ZOOM_GAIN | 0x1508, 0x150c, 0x1510, 0x1514 |
| ZOOM_OFFSET | 0x14f8, 0x14fc, 0x1500, 0x1504 |
| LEVEL | (0x2004, 0x2008), (0x200c, 0x2010), (0x20b8, 0x20bc), (0x20c0, 0x20c4) |
| LOGIC | 0x2014, 0x2018 |
| ENGINE | 0x201c, 0x2034, 0x204c |
| MODE | 0x205c |
| R_TIMEOUT_LO | 0x2068 |
| R_TIMEOUT_HI | 0x206c |
| ABR_COUNT | 0x2070 |
| HOLDOFF_LO | 0x2084 |
| HOLDOFF_HI | 0x2088 |
| IIR | 0x208c |
| VIDEO | 0x21a4, 0x21a8, 0x21ac |
| MODE_BYPASS | 0x1000 |
| MODE_FORCE | 0x20 |
| TICK_FS | 0x186a00 |
| SLOW_TICK_FS | 0x61a800 |
| VIDEO_TICK_PS | 0xfa0 |
| NOISE_NORMAL | 0.3 |
| NOISE_REJECT | 0.7 |
| WHEN_GREATER | 0x0 |
| WHEN_LESS | 0x1 |
| WHEN_TIME | 0x4 |
| SRC_AC_LINE | 0x30 |
| SRC_EXT | 0x31 |
| CTRL | 0x4004 |
| MODE | 0x4008 |
| REC | 0x400c |
| FIRST | 0x4010 |
| READ | 0x4014 |
| LAST | 0x4018 |
| AUTO | 0x4020 |
| STATUS | 0x4034 |
| SCAN | 0x4058 |
| AUTO_T1 | 0x4060 |
| AUTO_T2 | 0x4064 |
| R68 | 0x4068 |
| R6C | 0x406c |
| INFO | 0x4080 |
| INFO_DONE | 0x40000000 |
| STATUS_STOPPED | 0x2000 |
| TX_LEN | 0x1100 |
| TX_START | 0x1108 |
| TX_WORDS | 0x11f0 |
| TX_EXTRA | 0x248 |
| PASSTHROUGH | (0x1170, 0x40000001), (0x1174, 0x40000001), (0x1130, 0x10101), (0x1134, 0x10101), (0x1154, 0x1), (0x1158, 0x0), (0x115c, 0xffffffff), (0x1154, 0x3), (0x1160, 0x0), (0x1164, 0xffffffff), (0x1184, 0x40000001) |

### AFG, LA, counter, scan and XADC

[Register definitions](../../../platforms/rk3399/drivers/dho900_fpga/src/periph_blocks.rs)

| Symbol | Value |
|---|---|
| CTRL | 0x3000 |
| FM_DEV | 0x3004, 0x3008, 0x300c |
| MODE_B | 0x3010 |
| MODE_A | 0x3014 |
| WAVE_START | 0x3030 |
| WAVE_END | 0x3034 |
| WAVE_DATA | 0x3038 |
| PHASE | 0x3040 |
| INC | 0x3048, 0x304c, 0x3050, 0x3054 |
| AMP | 0x3070 |
| OFFSET | 0x3078 |
| BANK_B | 0x3ff0 |
| BANK_M | 0x3ff4 |
| BANK_A | 0x3ff8 |
| WAVE_LEN | 0x2000 |
| CLOCK_UHZ | 156250000000000.0 |
| MOD_CLOCK_UHZ | 78125000000000.0 |
| RELAY_SETTLE_NS | 0x2dc6c0 |
| TWO_52 | 4503599627370496.0 |
| TWO_48 | 281474976710656.0 |
| DEPTH_MODE | 0x128c |
| THRESHOLD | 0x12d4 |
| LIVE | 0x12dc |
| DEFAULT_THRESHOLD | 0x21b721b4 |
| CODES_PER_VOLT | 310.07 |
| LIMIT_MV | 0x3a98 |
| CFG_A | 0x2200 |
| CFG_B | 0x2204 |
| CFG_C | 0x2208 |
| MASK | 0x220c |
| CTRL | 0x2210 |
| GATE | 0x2214 |
| LATCH | 0x2218 |
| START | 0x221c |
| END | 0x2224 |
| EDGES | 0x222c |
| PERIOD | 0x2234 |
| TOTAL | 0x223c |
| RUN | 0x1 |
| TOTALIZE | 0x2 |
| CLEAR | 0x4 |
| GATE_TICK_PS | 0x1900 |
| RESULT_TICK_PS | 0x320 |
| MIN_SINGLE_PERIOD | 0x1e8480 |
| ROLL_TX | 0x11e8 |
| AVG_CLEAR | 0x10b4 |
| ROLL_STATUS | 0x1208 |
| SCAN_POS | 0x1204 |
| SCAN_CTRL | 0x40d0 |
| MASK_CTRL | 0x119c |
| MASK_SEL | 0x1184 |
| ZONE | 0x11d0 |
| ROLL_CHUNK_BYTES | 0xd8 |
| XADC | 0x1438 |
| CAL_HEADER_LEN | 0x1c |

### Panel wire commands

[Register definitions](../../../platforms/rk3399/drivers/dho900_input/src/frontpanel.rs)

| Symbol | Value |
|---|---|
| HEAD | 0xfa |
| TAIL | 0xaf |
| BAUD | 0x16e360 |
| LEDS_0_7 | 0x1 |
| LEDS_8_15 | 0x2 |
| LEDS_16_18 | 0x3 |
| POWER_LED_FLASH | 0x4 |
| POWER | 0x5 |
| VERSION | 0x6 |
| POWER_ON_MODE | 0xff |
| UI_LOADED | 0x0 |
| POWER_OFF | 0x1 |
| CANCEL_POWER_DOWN | 0x2 |
| RESTART | 0x3 |
| VERSION_QUERY | 0xbb |
| TOUCH | 0x1 |
| LA | 0x2 |
| GI | 0x4 |
| B_UP_DOWN | 0x8 |
| INTENSITY | 0x10 |
| B_LEFT_RIGHT | 0x20 |
| A_LEFT_RIGHT | 0x40 |
| A_UP_DOWN | 0x80 |
| SLOPE2 | 0x100 |
| SLOPE1 | 0x200 |
| CH | 0x400, 0x800, 0x1000, 0x2000 |
| SINGLE_ORANGE | 0x4000 |
| SINGLE_RED | 0x8000 |
| RUN | 0x10000 |
| STOP | 0x20000 |
| ALL | 0x7ffff |
| KEY_POWER | 0x74 |
| PANEL_KEY_BASE | 0x2c0 |
| KNOB_KEY_BASE | 0x2db |

### Touch reports and reset timings

[Register definitions](../../../platforms/rk3399/drivers/dho900_input/src/ft5422.rs)

| Symbol | Value |
|---|---|
| I2C_ADDR | 0x38 |
| WIDTH | 0x400 |
| HEIGHT | 0x258 |
| MAX_POINTS | 0xa |
| DEVICE_MODE | 0x0 |
| TD_STATUS | 0x2 |
| P1_XH | 0x3 |
| ID_G_THGROUP | 0x80 |
| ID_G_PERIODACTIVE | 0x88 |
| ID_G_CIPHER | 0xa3 |
| ID_G_FIRMID | 0xa6 |
| ID_G_FOCALTECH_ID | 0xa8 |
| FRAME_LEN | 0x3e |
| RESET_HOLD_NS | 0x4c4b40 |
| BOOT_WAIT_NS | 0x11e1a300 |
| CHIP_FT5422 | 0x54 |

### Panel UART interface

[Register definitions](../../../platforms/rk3399/drivers/dho900_input/src/uart.rs)

| Symbol | Value |
|---|---|
| UART0_BASE | 0xff180000 |
| UART_CLOCK_HZ | 0x16e3600 |
| RBR_THR_DLL | 0x0 |
| IER_DLH | 0x4 |
| FCR | 0x8 |
| LCR | 0xc |
| MCR | 0x10 |
| LSR | 0x14 |
| USR | 0x7c |
| LCR_DLAB | 0x80 |
| LCR_8N1 | 0x3 |
| FCR_ENABLE_RESET | 0x7 |
| LSR_DR | 0x1 |
| LSR_THRE | 0x20 |
| LSR_ERRORS | 0x1e |
| IER_RX | 0x1 |
| USR_BUSY | 0x1 |

### LMX2582 startup words

Program the listed register/data pairs in order. Values are hexadecimal.

| First word | Register / data |
|---|---|
| 1 | 0x46/0x0, 0x45/0x0, 0x44/0x89, 0x40/0x77, 0x3e/0x0, 0x3d/0x1, 0x3b/0x0, 0x30/0x3fc |
| 9 | 0x2f/0xdf, 0x2e/0xf63, 0x2d/0x0, 0x2c/0x0, 0x2b/0x0, 0x2a/0x0, 0x29/0x4, 0x28/0x0 |
| 17 | 0x27/0x8204, 0x26/0x32, 0x25/0x4000, 0x24/0xc21, 0x23/0x29b, 0x22/0xc3ea, 0x21/0x2a0a, 0x20/0x210a |
| 25 | 0x1f/0x601, 0x1e/0x34, 0x1d/0x84, 0x1c/0x2924, 0x19/0x0, 0x18/0x509, 0x17/0x8842, 0x16/0x2300 |
| 33 | 0x14/0x12c, 0x13/0x965, 0xe/0x420, 0xd/0x4000, 0xc/0x7001, 0xb/0x18, 0xa/0x10d8, 0x9/0x302 |
| 41 | 0x8/0x1084, 0x7/0x28b2, 0x4/0x1943, 0x2/0x500, 0x1/0x808, 0x0/0x221c |

### RT1642 shared initial values

Apply the following register/data pairs to each channel before loading its individual efuse trim. Values are hexadecimal.

| First word | Register / data |
|---|---|
| 1 | 0x20/0x8, 0x21/0xa91, 0x22/0x5a00, 0x23/0x1000, 0x24/0x0, 0x25/0x0, 0x26/0x3200, 0x27/0x44 |
| 9 | 0x28/0x0, 0x29/0x282, 0x2a/0x3c40, 0x2b/0x4c00, 0x2c/0xc, 0x2d/0x0, 0x2e/0x1ff9, 0x2f/0x5980 |
| 17 | 0x30/0x0, 0x31/0x0, 0x32/0xc000, 0x33/0x88, 0x34/0x9, 0x35/0x0, 0x36/0x0, 0x37/0xc000 |

### RT8847IQ cold-start wire register words (`0x00..=0x67`)

Program all 104 registers `0x00..=0x67` twice via `BAR1 +0x1034` (`0x0100_0000 | (reg << 16) | wire`), then write `0x0f/0x0201`. Registers omitted below carry wire value `0x0000`. Values are hexadecimal (`[VERIFIED-HW]` on DHO924S physical cold power-cycle: `adc_clk=62497`, `trim=0xff`, zero lane fallbacks, `63 Hz` live CH1 capture).

| Register | Wire value | Notes |
|---|---|---|
| 0x00, 0x04, 0x05, 0x06 | 0x0005, 0x0080, 0x8080, 0x01c3 | Core reset/sync & sample-clock/sync delays |
| 0x09, 0x0a, 0x0c, 0x0d, 0x0e, 0x0f | 0x7700, 0x8078, 0x3fff, 0x520f, 0x0078, 0x0201 | Reference, normal data mode (`0x620f ^ 0x3000`), LVDS/power mode |
| 0x16, 0x1e, 0x26, 0x2e, 0x36, 0x3e, 0x46, 0x4e | 0x0044 each | Per-core output zero-code baseline (8 cores) |
| 0x50, 0x51, 0x52, 0x53 | 0x0810, 0x0010, 0x0010, 0x0010 | Interface & path control |
| 0x54, 0x55 | 0x9460, 0x0004 | Single-channel CH1 input routing (`0x8421 ^ 0x1041`, `0 ^ 0x0004`) |
| 0x56, 0x57, 0x5b, 0x5f | 0x0007, 0x0080, 0x07de, 0x0800 | Bias / misc configuration |
| 0x60, 0x61, 0x62, 0x66, 0x67 | 0x0008, 0x6dff, 0x0060, 0x0001, 0x1402 | Output / termination configuration |

## Open Unknowns & Active RE Frontier

[UNKNOWN] The existing loader gives no public wire proof for raw bitstream bit order. Qualify factory-calibration payload variations, AFE trim applicability and DDR/lane timing on each board revision. Preserve calibration and slot contents while collecting evidence.

## Revision Log

- 2026-12-09 · r2 · Recorded the cold-start RT8847IQ `0x00..=0x67` wire register values and physical cold-POR verification (`adc_clk=62497`, `trim=0xff`).
- 2026-12-06 · r1 · Recorded the verified BOOT byte order, BAR distinction, analogue and acquisition sequences, and input protocol.
