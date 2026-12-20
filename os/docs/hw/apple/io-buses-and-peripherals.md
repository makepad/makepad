---
doc_id: apple.io-buses-and-peripherals
platform: apple
last_verified: 2026-12-12
revision: 2
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# Console, input, external I/O and media

[DT-VERIFIED] Select each block by the board tree, routing, pinmux and clock providers. A serial node may be an S5L UART or a DockChannel UART. The latter requires a different transport. [MMIO maps](mmio-bases.md) · [Board feature scope](catalog/features.toml)

## S5L UART, I2C and SPI

[COMMUNITY-RE] S5L UART and the baseline Apple serial buses use the register facts in Linux `2800868f6322`, serial_s3c, samsung_tty, i2c-pasemi and spi-apple. Preserve the firmware baud setting for the first output.

| S5L byte offset | Register and fields |
|---|---|
| 0x00, 0x04, 0x08, 0x0c | Line control, RX/TX mode and interrupt control, FIFO control, modem control |
| 0x10 | UTRSTAT bit 0 data ready, bit 1 TX buffer empty, bit 2 transmitter empty |
| 0x14 | UERSTAT receive error status |
| 0x18 | UFSTAT RX count [3:0], TX count [7:4], RX full bit 8, TX full bit 9 (16-byte FIFO profile) |
| 0x1c | Modem status |
| 0x20, 0x24 | UTXH transmit, URXH receive. Use the low data byte |
| 0x28, 0x2c | Integer baud divider and fractional/slot register where implemented |

Poll TX-full before writing and RX count/full before reading. Drain transmitter before retiming the clock. In interrupt mode clear only observed pending flags and drain RX before re-enabling it.

| Controller | Byte offsets | Transaction |
|---|---|---|
| PASemi-derived Apple I2C | TX FIFO 0x00, RX FIFO 0x04, status 0x14, control 0x1c | TX contains byte [7:0], START bit 8, STOP bit 9, READ bit 10. RX bit 8 marks empty. Issue address/START, data or repeated START/read, then STOP. Handle NACK before returning bytes |
| Apple SPI | CTRL 0x00 RUN bit 0, TX/RX reset bits 2/3. CFG 0x04 phase bit 1, polarity bit 2, word size [16:15] | Select peripheral mode with clock idle. Program divider 0x30, RX/TX counts 0x34/0x4c. Drain RX as TX advances |
| SPI FIFO/status | TX 0x10, RX 0x20, FIFO status 0x10c. TX full bit 4, RX empty bit 20. Status 0x08 RX/TX complete bits 0/2 | Release chip select after the last clock and completion. Match the controller revision before enabling interrupts |

## Keyboard, pointing devices and USB-C

For the T8132 device-mode console, see [USB-C recovery and the M4 EL2 handoff](usb-c-and-el2.md).

SPI-HID transports frame reports and protect them with CRC-16. Check packet length, CRC, report descriptor and fragment ordering before posting keyboard, contact or Force Touch events. DockChannel connects a host FIFO to the input coprocessor. Its shared-ring lifecycle requires negotiated buffers, bounded producer/consumer indices and a reset generation. Drain pending input before suspend and re-enumerate descriptors after firmware restart. Touch Bar, keyboard backlight and trackpad haptics need their own advertised services.

ATC PHY handles the high-speed lanes. The TIPD power-delivery controller negotiates role, orientation and alternate mode. Bring up the permitted power path, then PHY/mux and the matching DWC3 host/device or USB4/Thunderbolt router. Disconnect invalidates the negotiated lane assignment. Stop transfers before switching ownership to DP. The Neo J700 has one USB 3 / DisplayPort path and a USB 2 port; the snapshot gives it no Thunderbolt capability.

The internal PCIe root complex and USB4 PCIe tunnels are separate resources. Enumerate the actual endpoint, establish its DMA domain and obtain its board-specific calibration before enabling bus mastering. Broadcom wireless and Apple N1 need distinct drivers. J704 has Wi-Fi 6E in the board record while J813/J815 list N1 Wi-Fi 7 plus Thread. Match each Ethernet endpoint and advertised link capabilities per board.

## Audio and speaker protection

| MCA offset within a cluster | Function |
|---|---|
| 0x00 / 0x04 | Master clock enable bit 0 and configuration |
| 0x100 / 0x104 / 0x108 / 0x10c | Sync generator enable, clock source, high and low periods |
| 0x200 / 0x300 / 0x400 / 0x500 | RX-A / TX-A / RX-B / TX-B serialiser banks. Bank status enable bit 0 and reset bit 1 |
| 0x600 / 0x604 / 0x608 | Port enable, clock selector, data selector |
| 0x700 / 0x704 | Interrupt state and mask |

[COMMUNITY-RE] The MCA cluster stride is 0x4000 on this profile. Set slot width, clocks and channel route while the smart amplifiers are muted. **Internal speakers stay muted until a board-specific protection profile and its live feedback path are active.** The speakerguardd-style thermal model depends on the speaker/amp pairing, calibration, feedback current/voltage, excursion and thermal limits. An arbitrary gain ceiling cannot protect the coils. If calibration, telemetry or the protection service is lost, mute immediately and restore only after validation. The extracts give no universal temperature, impedance or gain limits.

## Other coprocessors

| Engine | Boundary to establish |
|---|---|
| SEP / Touch ID | [DT-VERIFIED] SEP nodes identify an isolated processor. [UNKNOWN] Publicly established mailbox services, enrolment and authenticated user-presence interface for these firmware builds |
| ANE | Match its mailbox, firmware data/text carve-outs and DART SID. Discover model/queue ABI before submitting tensors |
| AVD / AVE | AVD decodes, AVE encodes. Match codec, buffer ownership and firmware ABI. AV1 applicability is separately scoped in the feature catalog |
| ISP | Board cameras may be absent on a headless product using the same SoC. Match ISP, sensor, power controls, firmware and privacy LED before capturing |

Keep DMA mappings and clocks valid until the consumer or coprocessor explicitly completes. On timeout, quiesce the device before returning its frames.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Record DockChannel ring offsets, SPI-HID CRC parameters per transport, Force Touch report IDs, N1 firmware protocol, per-speaker protection profiles and AVD/ANE/ISP buffer formats with board-qualified evidence. SEP/Touch ID remains blocked on a documented service contract.

## Revision Log

- 2026-12-06 · r1 · Recorded bus layouts and defined device matching, audio protection and coprocessor ownership.
- 2026-12-12 · r2 · Linked the verified T8132 Stage-1 and USB-C recovery path.
