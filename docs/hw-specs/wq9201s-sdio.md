# WuQi WQ9201S SDIO Wi-Fi on the MicroDuck Face Board V1.0

The robot's Wi-Fi and Bluetooth chip is a WuQi `WQ9201S` on `SDMMC1` of the RK3566. The owned device tree settles the wiring, and the SDIO standard settles enumeration. Read-only reports from the running stock system now also give the card's seven functions, its bus state, the firmware file list and a short trace of steady traffic. **No clean source found so far gives the chip's own protocol: the meaning of its registers, firmware load addresses, message IDs and frame headers are [UNKNOWN].** **Gate 0 is partly done.** MakepadOS has enumerated the card once by itself, in its fifth trial boot, with CMD11 and all seven functions: see [the result](#first-enumeration-by-makepados). In its ninth it also ran the card at up to 12 MHz and [enabled function 1](#function-1-at-12-mhz), and in its twelfth it read [256 bytes with a CMD53](#first-cmd53-with-data) on 4 data lines. Gate 1 still needs its ten power cycles, and every later gate is pending.

## Evidence and scope

| Mark | Evidence used in this card |
| --- | --- |
| [DT-VERIFIED] | Properties in the device tree of the owned robot. |
| [VERIFIED-HW] | Read-only reports from the stock system running on that robot, the last set taken on 2026-12-31, or the logs of MakepadOS trial boots on it where the text says so. It covers the values seen, not their meaning. |
| [STANDARD] | Checked in review against the SDIO Simplified Specification 3.00, at the section cited beside the claim. Holds for a conforming card. Not observed on this one. |
| [STANDARD-UNCHECKED] | Written from knowledge of the SD, SDIO or IEEE 802.11 standards and not yet compared with their text. Check it before use. |
| [VENDOR-DOC] | WuQi's public one-page WQ9201 product brief of 2023. It covers the WQ9201 family and does not mention the `S` suffix. |
| [COMMUNITY-RE] | Public prose descriptions and measurements by projects that use the same chip, [listed below](#sources). Not repeated by us. |
| [PROVISIONAL] | An inference, unconfirmed protocol assumption or proposed step that still needs observation. |
| [UNKNOWN] | No permitted source gives the value. Never fill it with a guess. |

- **Policy:** Clean-room Stage A specification under the [provenance policy](../legal/PROVENANCE-AND-CLEAN-ROOM.md). It contains no third-party code, comments, tables or firmware.
- **Not opened:** the vendor's Linux driver. It is GPL-2.0, and this card was written without reading its source or patches. That is why the protocol sections list unknowns instead of numbers.
- **Not used:** issue and pull request text. No claim here rests on it.
- **Scope:** interface facts, timing, safety limits and gates. Driver structure, buffering, queues, API behaviour and error counters belong to Stage B planning.
- **SoC facts:** Clock, reset, interrupt and pin registers are in the [RK3566 map](../../os/docs/hw/rk3566/rk3566-soc-io-map.md).

### Firmware boundary

The chip needs proprietary WuQi firmware. **It is never committed, bundled, uploaded or redistributed.** MakepadOS reads the owner's existing files from the robot's own eMMC at run time. Bus captures of the download contain that firmware, so they stay on the owner's machines too.

## 1. Chip

| Item | Fact |
| --- | --- |
| Radio [VENDOR-DOC] | 2x2 Wi-Fi 6 (802.11 a/b/g/n/ac/ax), 2.4 and 5 GHz at the same time, up to 80 MHz and 1.2 Gbit/s PHY rate. Bluetooth 5.4, dual mode. |
| Host interfaces [VENDOR-DOC] | SDIO 3.0, PCIe 2 and USB 2.0. This board uses SDIO. |
| Structure [VENDOR-DOC] | Three subsystems (top level, Wi-Fi, Bluetooth), each with its own RISC-V CPU. The Wi-Fi and Bluetooth subsystems have ROM. The top level has eFuse and hash, RSA-4096 and ECC blocks. |
| Module name [COMMUNITY-RE] | The robot maker calls the module `WL6201S` and identifies it as the `WQ9201S`. |

[UNKNOWN] Whether the ROM checks a firmware signature. The RSA block makes it possible. The driver must pass the owner's files through unchanged and must not try to bypass a check.

## 2. Board wiring

### SDIO controller and pads

| Item | Value |
| --- | --- |
| Controller [DT-VERIFIED] | `SDMMC1`, DesignWare Mobile Storage Host, 0xfe2c0000, size 0x4000, SPI 99 (INTID 131), level high, FIFO depth 256. Status `okay`. |
| Bus [DT-VERIFIED] | 4 bits, non-removable, SDIO only (`no-sd`, `no-mmc`), high-speed and SDR104 allowed, SDIO interrupt allowed. **The clock limit is 150 MHz**, below SDR104's 208 MHz. |
| Data 0 to 3 [DT-VERIFIED] | GPIO2_A3, A4, A5, A6. Function 1, pull-up, drive level 2. |
| Command / clock [DT-VERIFIED] | GPIO2_A7 / GPIO2_B0. Function 1, pull-up, drive level 2. |
| Sample phase [DT-VERIFIED] | Default 180 degrees. Tuning replaces it at UHS speeds. |
| Clocks and reset [DT-VERIFIED] | Binding IDs: bus 0xb2, card 0xb3, drive 0x18c, sample 0x18d, reset 0xd6. The registers are in the RK3566 map. |

### Bus operating state

The stock system, with Wi-Fi connected [VERIFIED-HW]:

| Item | Observed |
| --- | --- |
| Host | `mmc2` is `SDMMC1` at 0xfe2c0000. Controller version `270a`, 32-bit host data width, FIFO depth 256, internal DMA with 32-bit addresses. |
| First clock | 400 kHz requested, 375 kHz actual |
| Working clock | 150 MHz requested, **148.5 MHz actual** |
| Bus | 4 bits, push-pull, timing `SDR104` (code 6), driver type B |
| Signalling | 1.80 V |
| Card supply setting | 3.3 to 3.4 V. This is the host's setting for the card supply, not a measurement and **not the signal level**. |
| Sample phase | Tuning at boot chose **135 degrees**. One boot only: tune again, never hard-code it. |

One snapshot of the controller's registers in that state [VERIFIED-HW]. The readings in the last column are [PROVISIONAL]: they follow the usual DesignWare layout and have not been compared with the RK3566 TRM.

| Register | Value | Reading |
| --- | --- | --- |
| `CTRL` | 0x02000030 | Internal DMA in use (bit 25), DMA and interrupts enabled (bits 5 and 4) |
| `CLKENA` | 0x00000001 | Card clock on, low-power clock stop off (bit 16) |
| `INTMASK` | 0x0100b7cf | [15:0] = 0xb7cf. In [31:16], where card interrupts live, **only bit 24 is set** |
| `RINTSTS` | 0x00000030 | FIFO data requests, bits 4 and 5. Both are masked, as expected with DMA |
| `CMD` | 0x20000174 | Last command index 52, with response and CRC check |
| `STATUS` | 0x0001a106 | Response index 52, FIFO empty, card not busy |

**The SDIO interrupt of this controller is therefore probably bit 24, not bit 16** [PROVISIONAL]. The TRM must confirm it before a driver unmasks either. `STATUS`, `RINTSTS` and `CMD` change with every transfer: they are not values to expect or to write.

### Control lines

| Line | Pad | State and meaning |
| --- | --- | --- |
| `WIFI_REG_ON` | GPIO2_C0 (line 80) | **Physically high is on, low is off.** See below. |
| `WIFI_WAKE_HOST` | GPIO2_B7 (line 79) | Input to the SoC, GPIO function, pull-down, declared active high [DT-VERIFIED]. |
| `BT_REG_ON` | GPIO2_C1 (line 81) | Output, high in the running stock system [VERIFIED-HW]. |
| `HOST_WAKE_BT` | GPIO2_B1 (line 73) | Output, high in the running stock system [VERIFIED-HW]. |
| `BT_WAKE_HOST` | GPIO2_B2 (line 74) | Input with an interrupt [VERIFIED-HW], declared active high [DT-VERIFIED]. It was high in both GPIO reports of the running stock system, whose interrupt list had counted nothing on it [VERIFIED-HW]. [UNKNOWN] Whether it ever goes low with Bluetooth stopped. |
| Bluetooth UART | GPIO2_B3 RX, B4 TX, B5 RTS, B6 CTS | UART1 at 0xfe650000, function 2 [DT-VERIFIED]. The stock system attaches HCI over it with H4 framing at 1,500,000 baud [VERIFIED-HW]. |

**`WIFI_REG_ON` polarity.** The tree describes this pad twice. The power sequence calls it a *reset* that is active low. The WLAN platform node calls it a *power enable* that is active high. Both mean the same: drive it high to run the chip [DT-VERIFIED]. The stock system agrees: with Wi-Fi connected, the line is an output, reads high, and is labelled `reset`, active low [VERIFIED-HW].

**`WIFI_WAKE_HOST` is probably unused by the stock driver.** The stock GPIO report shows no owner and no interrupt on it, while Wi-Fi is up [VERIFIED-HW]. The stock system reads and masks the card's interrupts through CCCR 0x04 and 0x05 ([section 6](#gate-0-live-steady-state-sdio-wire-observations)) [VERIFIED-HW]. So the driver most likely uses the SDIO interrupt on data line 1, or polls [PROVISIONAL]. Do not make bring-up depend on this pad.

### Power and clocks

- **I/O voltage.** The tree supplies `VCCIO4` from `vcc_1v8`, fixed at 1.8 V and always on [DT-VERIFIED]. The robot maker's notes put the radio lines in that bank [COMMUNITY-RE]. The pads therefore cannot signal at 3.3 V. The stock kernel's I/O-domain report gives `vccio4` as 1,800,000 uV, supplied by `vcc_1v8` [VERIFIED-HW]. The SoC's own selection agrees: MakepadOS read 0x54 from PMU_GRF+0x140 and 0xab from PMU_GRF+0x144 in its second trial boot [VERIFIED-HW]. By the [TRM's bit list](../../os/docs/hw/rk3566/rk3566-soc-io-map.md#io-voltage-selection) `VCCIO4` has 1.8 V on (bit 4 of the first), and 2.5 V (bit 11 of the first), 3.3 V (bit 4 of the second) and test mode (bit 11 of the second) off. Check these four bits again on every boot before driving the pads, and do not touch the pads if one differs.
- **Radio supply.** The SDIO node names no card supply or I/O supply [DT-VERIFIED]. `WIFI_REG_ON` is the only Wi-Fi power control in the tree. [UNKNOWN] Which board rail feeds the module.
- **32.768 kHz.** The RK809 provides `rk808-clkout1` and `rk808-clkout2`. The stock clock report shows both at 32,768 Hz and running, **with no consumer** [VERIFIED-HW]. The SoC can also put a 32 kHz clock on GPIO0_B0, function 2, which the tree selects [DT-VERIFIED]. No node connects any of the three to the radio. [UNKNOWN] Which one reaches the module, and whether it needs one. Leave all three as the loader set them.

### Shared radio power

`WIFI_REG_ON` may also reset or starve the Bluetooth side, which carries the gamepad link. [UNKNOWN] Whether it does, and whether the chip starts with `BT_REG_ON` low. Until that is measured, treat `WIFI_REG_ON` as a **shared radio control**. Before any change that can take it low, including a stock driver reload or a host controller rebind:

1. Put the robot in a safe, supported state with motion disabled, so losing the gamepad moves nothing.
2. Quiesce Bluetooth: disconnect its links, stop the HCI user and confirm that the UART is idle and that `BT_WAKE_HOST` is low, unless `BT_REG_ON` is low. Leave the stored pairings alone. None of these levels proves that a link from before a reboot is gone: disconnect it in the system that made it.
3. Quiesce SDIO: start no new transfer, finish or abort the current one, mask the card interrupt, then stop the card clock.
4. Only then drive the line low.

If Bluetooth cannot be quiesced, **leave the line as it is**, keep SDIO stopped and report the fault. An SDIO error alone never justifies cutting radio power: every step above still has to hold.

**A low line is not yet a chip without power.** The six SDIO pads are in a bank that is always on. Pull-ups there can feed the chip through its pads while `WIFI_REG_ON` is low [PROVISIONAL]. So with the line low, make the pads GPIO inputs with pull-downs and clear the controller's `PWREN`. Connect the pads again only when the line goes high.

Restarts of the robot without a loss of its supply [VERIFIED-HW]:

| From | To | First CMD5 with argument 0 |
| --- | --- | --- |
| Stock system | MakepadOS | Answered, 7 of 7 |
| MakepadOS | Stock system | Answered, 4 of 4. The line was low for about 9 s |
| MakepadOS | MakepadOS | No answer, 4 of 4. The line was low for 250 ms, with the pads pulled up |

In the last case one boot got an answer at its sixth try, after 32 s without one, and another got none in 25 tries 2 s apart. The line was high between tries. [UNKNOWN] Whether pulled-down pads and a longer pause cure it: no boot has tried them yet.

### Power-on sequence

This applies to a cold start, or after the shutdown above.

1. Set the six SDIO pads as above, and GPIO2_C0 as an output. Keep `BT_REG_ON` as found.
2. Drive GPIO2_C0 low. [UNKNOWN] The minimum low time and the time for the module to discharge.
3. Drive GPIO2_C0 high, then wait **200 ms** before the first command [DT-VERIFIED].
4. Start the card clock at 400 kHz or less and give at least 74 clocks before the first command [STANDARD-UNCHECKED].

## 3. SDIO enumeration

The reference is the [SDIO Simplified Specification 3.00][sdio3]. Unless marked, a statement in this section is [STANDARD-UNCHECKED]. Review checked these parts, which are [STANDARD]:

| Part | Section |
| --- | --- |
| Initialization, 1.8 V request and acceptance, CMD11 before CMD3 | 3.1.2 |
| CMD52 and CMD53 argument layouts, and the examples below | 5.1 to 5.3 |
| CCCR 0x07 bit 7, multi-block support, CIS address range | 6.9 to 6.12 |
| Tuple chain and its end | 16.2 |

### Identity

The stock system lists **seven I/O functions** on the card, at relative card address 1 [VERIFIED-HW]:

| Function | Vendor : device | Class | Stock use |
| --- | --- | --- | --- |
| 1 | 0x0297 : 0x5348 | 0x00 | Bound to the Wi-Fi driver |
| 2 | 0x0298 : 0x5349 | 0x07 | Bound to the Wi-Fi driver. **Parent of `wlan0`** |
| 3 | 0x0299 : 0x534a | 0x02 | Bound to the Wi-Fi driver |
| 4 | 0x029a : 0x534b | 0x03 | No driver |
| 5 | 0x029b : 0x534c | 0x04 | No driver |
| 6 | 0x029c : 0x534d | 0x04 | No driver |
| 7 | 0x029d : 0x534e | 0x06 | No driver |

- **The vendor ID differs per function.** Do not expect 0x0297 on all of them. It matches the ID reported for the same robot family [COMMUNITY-RE] on function 1 only.
- Every function reports revision 0.0 and four empty product strings [VERIFIED-HW].
- Class 0x07 is the standard code for a WLAN function [STANDARD-UNCHECKED], which fits function 2. [UNKNOWN] What functions 1 and 3 to 7 do. Their class codes do not prove a use.
- The **common** CIS names 0x0296 : 0x5347, which is none of the seven [VERIFIED-HW]. MakepadOS read it. The stock report lists functions only.
- The card chooses its relative address, so always use the value from CMD3.

A driver may bind only if the function count and all seven rows match. On any difference it logs the identity and stops.

### Commands

| Step | Command | Argument and result |
| --- | --- | --- |
| 1 | CMD52, optional | If the card may already be running: write 0x08 to CCCR 0x06 (I/O reset), argument 0x80000c08. A card that has just powered up may not answer. |
| 2 | CMD0 | Argument 0. No response. |
| 3 | CMD5 | Argument 0. R4 returns the voltage window. |
| 4 | CMD5, repeat | The chosen window in [23:0], and bit 24 (`S18R`) to ask for 1.8 V signalling. Repeat until R4 bit 31 is set. Give up after 1 s. |
| 4a | Voltage branch | Follow [the table below](#fixed-18-v-signalling) **before CMD3**. |
| 5 | CMD3 | R6 returns the relative card address in [31:16]. |
| 6 | CMD7 | The card address in [31:16]. Selects the card. R1b. |
| 7 | CMD52 | Read CCCR, FBR and CIS as below. |

R4: bit 31 ready, [30:28] number of I/O functions, bit 27 memory present, bit 24 `S18A` (1.8 V switch accepted), [23:0] voltage window.

#### Fixed 1.8 V signalling

The host pads on this board are fixed at 1.8 V. **Never attempt a physical 3.3 V level, a 3.3 V retry or a change to the `VCCIO4` supply.**

| R4 with bit 31 set | Meaning [STANDARD] | Action on this board |
| --- | --- | --- |
| `S18A` = 0 | A conforming card already signalling at 1.8 V answers this way. No switch follows. | If Gate 0 recorded the same answer, send no CMD11 and go on to CMD3. The bit alone does not prove the card's level: a card without 1.8 V support also leaves it 0. |
| `S18A` = 1 | The card accepts a switch. CMD11 comes after CMD5 and before CMD3. | **This board's answer.** Go on only if R4 equals the recorded one below. Do the CMD11 clock stop and restart with the host level left at 1.8 V, which works here [VERIFIED-HW]. |
| Anything else, or a difference from Gate 0 | Unexpected negotiation | Stop before CMD3, stop the card clock and report R4. Do not retry until the difference is understood. |

The card takes the `S18A` = 1 branch: after an I/O reset and CMD0, MakepadOS read the ready R4 0xf1ff8000 [VERIFIED-HW]. The stock bus ends up at 1.80 V in SDR104 [VERIFIED-HW]. **CMD11 succeeds on this board** [VERIFIED-HW]: MakepadOS sent it in its fifth trial boot, data line 0 went low and came back, and the card then answered CMD3. No capture shows the stock system's own CMD11.

#### First enumeration by MakepadOS

Fifth trial boot, one run, at 400 kHz or less, after an I/O reset and CMD0 and without a power cycle [VERIFIED-HW]:

| Item | Value | Reading |
| --- | --- | --- |
| R4 | 0xf1ff8000 | As in the fourth trial boot |
| CMD11, CMD3, CMD7 | Accepted | Relative card address 0x0001 |
| Common CIS | 0x0296 : 0x5347 | |
| CCCR 0x00 / 0x01 | 0x43 / 0x03 | |
| CCCR 0x08 | 0x87 | Bit 1 set: block mode is supported. Bit 4 clear: no interrupt between blocks |
| CCCR 0x13 | 0x01 | High speed supported, SDR12 selected |
| CCCR 0x07, read back after the switch to 4 bits | 0xc6 | [1:0] = 2, 4 bits. Bit 7 set. Bits 2 and 6 are the card's own |
| Functions 1 to 7 | IDs and classes as in [the identity table](#identity) | Class is the interface code of each function's block |
| Largest block, functions 1 to 7 | 512 bytes each | From each function's CIS |
| Host phase registers, CRU +0x588 and +0x58c | 4, 0 | As the loader left them. Not tuned |

No CMD53 was sent, so 4 bits are set on both sides and not proven on the data lines.

#### Function 1 at 12 MHz

Ninth trial boot, one run [VERIFIED-HW]. The enumeration at 400 kHz or less gave every value of the table above again. Once the identity was verified, the host clock went to at most 12 MHz, from the 24 MHz crystal, with 4 bits set, SDR12 and the phase registers left at 4 and 0:

| Step | Value | Reading |
| --- | --- | --- |
| Function 1 block size, 0x110 and 0x111, set and read back | 512 | |
| CCCR 0x02 after bit 1 was set | 0x02 | Function 1 enabled, no other |
| CCCR 0x03 | 0x02 | Function 1 ready, within its CIS timeout and without any firmware load by MakepadOS |
| CCCR 0x02 after bit 1 was cleared, back at 400 kHz or less | Bit 1 clear | Function 1 disabled |

The card clock then stopped, with `WIFI_REG_ON` high. "At most", because the controller may see half of the selected clock, and then the card ran at 6 MHz. These steps used CMD52 only, which runs on the command line, so the data lines are still not proven.

#### Functions 1 to 3 at 12 MHz, and a first CMD53

Tenth trial boot, one run [VERIFIED-HW]. The host was set up as in the ninth trial:

| Step | Value | Reading |
| --- | --- | --- |
| Block sizes of functions 1, 2 and 3, set and read back | 512 each | |
| CCCR 0x02 and 0x03 with all three enabled | 0x0e, 0x0e | Enabled and ready, without any firmware load by MakepadOS |
| CMD53 0x04000010: function 0, address 0, 16 bytes counting up | Timed out after about 1 s | The transfer did not complete |
| Back at 400 kHz or less | CMD52 works | Functions 3, 2 and 1 disabled and read back. The card clock then stopped |

[UNKNOWN] Why this CMD53 timed out. The log did not say whether the card answered it: both the wait for data and the wait for a busy card ahead of the command end after 1 s. A missing response ends much sooner, so it is unlikely [PROVISIONAL]. In the stock trace the only CMD53 to function 0 reads [0x09000](#gate-0-live-steady-state-sdio-wire-observations), not these registers. The data lines are still not proven.

#### CMD53 to address 0 stalls

Eleventh trial boot, one run [VERIFIED-HW]. The host was set up as in the tenth trial, and a transfer that moved nothing for 250 ms counted as failed. This host's registers ahead of the first CMD53:

| Register | Value | Reading |
| --- | --- | --- |
| `VERID` (+0x6c) | 0x5342270a | Version `270a`, as the stock system reports it |
| `HCON` (+0x70) | 0x04c434c1 | |
| `CARDTHRCTL` (+0x100) | 0x00000000 | After the reset of the controller, never written by MakepadOS |
| `CTRL`, `FIFOTH`, `TMOUT` | 0, 0x207f0080, 0xffffff40 | As MakepadOS set them |

Three reads followed, in this order:

| Read | Result |
| --- | --- |
| CMD53 0x04000010 at 12 MHz at most: function 0, address 0, 16 bytes counting up | R5 0x1000: accepted, state 1, no error flag. Then no data for 250 ms, with `TCBCNT` and `TBBCNT` 0 and no data error |
| The same at 400 kHz or less | The CMD52 before it, a read of CCCR 0x07, got R5 0x20c6: **state 2, data transfer**. The CMD53 itself got no response |
| CMD53 0x01200100, the stock system's read of 0x09000 | **Not sent.** The CMD52 before it got R5 flags 0x60: illegal command, state 2 |

- The card accepted the read of address 0 and sent no data that the host saw. It then stayed in its transfer state. A reset of the host controller and of its FIFO does not end that, and function 0 has no abort. **Do not send this CMD53**, and send no other after one that failed.
- The illegal command flag most likely belongs to the CMD53 before it, since a card reports it with its next response [PROVISIONAL].
- CMD52 still worked in that state: functions 3, 2 and 1 were disabled and read back.
- `RINTSTS` was 0x01000000 at both failures: **bit 24 set, bit 16 clear**. It fits the bit that the [stock system unmasks](#bus-operating-state). CCCR 0x05 was not read beside it and bit 24 stays set until it is cleared, so it is not proven that the card raised it then, or at all [PROVISIONAL].
- The card does serve 0x09000, and the data lines work at 400 kHz or less: see the next trial.

#### First CMD53 with data

Twelfth trial boot, one run [VERIFIED-HW]. The set-up was that of the eleventh trial, on 4 bits with functions 1 to 3 ready. The clock then went back to at most 400 kHz, and the stock system's read was the first CMD53 of the boot:

| Step | Value | Reading |
| --- | --- | --- |
| CCCR 0x05 ahead of the read | 0x00 | No function asks for service |
| `RINTSTS` right after that | 0x01000000 | Bit 24 set all the same. It stays set until it is cleared, and nothing had cleared it since the controller started |
| CMD53 0x01200100: function 0, fixed address 0x09000, 256 bytes, at 400 kHz or less | **All 256 bytes, no error** | The first 8 are 0. The log holds no others |
| Host clock to at most 12 MHz, right after it | Failed with a fault of the controller | The same read at that rate was not sent |
| Back at 400 kHz or less | CMD52 works | Functions 3, 2 and 1 disabled and read back. The card clock then stopped |

- **CMD53 works on this board, on 4 data lines at 400 kHz or less.** The host checks the CRC of each line.
- What wedged the card in the eleventh trial was therefore not the 4-bit bus as such. The read of **address 0** is the likely cause [PROVISIONAL]. It was first sent at 12 MHz, and no CMD53 has brought data at that rate yet, so the rate is not excluded.
- [UNKNOWN] What the 256 bytes mean. The stock system reads them with its firmware running, MakepadOS without any.

**The failed clock change.** The log names a fault of the controller and no register, so its cause is [PROVISIONAL]. The same change had worked earlier in that boot, after CMD52s only. `RINTSTS` bit 3 reports the end of a transfer, but the controller's data side needs a few more card clocks to finish, and at 400 kHz each takes 2.5 us or more. `STATUS` bit 10 shows it at work, apart from bit 9, which shows a card that holds data line 0. A driver for this controller (`270a`) should:

1. wait until `STATUS` bits 9 and 10 are both 0 before it changes a running clock;
2. set `CMD` bit 13, which waits for the previous data, in the clock updates of such a change. Not in a stop: a card that holds data line 0 would keep its clock;
3. clear an old `RINTSTS` bit 12, the refusal of a command, ahead of each update, and leave the card interrupt bits alone.

[UNKNOWN] Whether that is enough. The next trial logs `STATUS` right after the first read, and `RINTSTS`, `STATUS` and `CLKDIV` if the change fails again.

Fifteenth trial boot, one run [VERIFIED-HW]. After an I/O reset and CMD0, and without a power cycle, the card answered the first CMD5 **with an empty voltage window**, so the enumeration stopped there. Earlier trials got 0xff8000 from the same steps.

- The likely cause is a chip that still ran as the stock system had left it, through a warm reset of the board [PROVISIONAL]. An I/O reset does not take it out of that state.
- The next trial takes `WIFI_REG_ON` low for 100 ms first, under the rules for [shared radio power](#shared-radio-power). [UNKNOWN] Whether that helps, and how long the supply takes to discharge: 100 ms is our own choice.

#### Argument layouts

**CMD52, one byte.** Argument: bit 31 write, [30:28] function, bit 27 read after write, [25:9] address, [7:0] data. Bits 26 and 8 are 0.

**CMD53, many bytes.** Argument: bit 31 write, [30:28] function, bit 27 block mode, bit 26 address mode (1 counts up, 0 stays fixed as for a FIFO), [25:9] address, [8:0] count. In byte mode a count of 0 means 512. In block mode a count of 0 means "until aborted": do not use it.

**R5** carries response flags in [15:8] and data in [7:0]. Bit 15 CRC error, 14 illegal command, [13:12] state, 11 general error, 9 bad function number, 8 address out of range. Check bits 15, 14, 11, 9 and 8 on every reply.

| Example | Argument |
| --- | --- |
| CMD52 read, function 0, 0x09 | 0x00001200 |
| CMD52 write, function 0, 0x07 = 0x02. **Encoding example only:** it leaves bit 7 clear | 0x80000e02 |
| CMD52 write, function 0, 0x07 = 0x82: 4 bits, bit 7 set, all other bits 0 | 0x80000e82 |
| CMD53 write, function 1, block mode, counting up, address 0, 8 blocks | 0x9c000008 |

The address field has 17 bits, so one function reaches 128 KiB. Reaching the chip's RAM needs either a window register or an address carried in the data. [UNKNOWN] Which one this chip uses.

### Function 0 registers

| Address | Register | Use |
| --- | --- | --- |
| 0x00 / 0x01 | CCCR and SDIO revision / SD revision | Identify |
| 0x02 / 0x03 | I/O enable / I/O ready | Bit n for function n |
| 0x04 / 0x05 | Interrupt enable / pending | Bit 0 of 0x04 is the master enable, bit n is function n |
| 0x06 | Abort | [2:0] function to abort, bit 3 I/O reset |
| 0x07 | Bus interface | [1:0] width: 0 for 1 bit, 2 for 4 bits. Bit 7 (`CD Disable`) disconnects the card-detect pull-up on data line 3 |
| 0x08 | Card capability | Bit 1 (`SMB`) multi-block CMD53 supported, bit 4 interrupt between blocks supported, bit 5 its enable |
| 0x09 to 0x0b | Common CIS pointer | 24 bits, low byte first |
| 0x10, 0x11 | Function 0 block size | Low byte first |
| 0x12 | Power control | |
| 0x13 | Bus speed | Bit 0 high speed supported. [3:1] select: 0 SDR12, 1 SDR25, 2 SDR50, 3 SDR104, 4 DDR50 |
| 0x14 | UHS-I support | Bit 0 SDR50, 1 SDR104, 2 DDR50 |
| 0x15 | Driver strength | |
| 0x16 | Interrupt extension | Bit 0 asynchronous interrupt supported, bit 1 its enable |

Function n has its own block at n × 0x100: +0x00 interface code, +0x09 to +0x0b CIS pointer, +0x10 and +0x11 block size.

**Before the first CMD53**, in either width [STANDARD]:

- CCCR 0x07 bit 7 must be 1. Change the register by read, modify and write, so its other bits keep their values, then read it back.
- Block mode also needs CCCR 0x08 bit 1 to be 1. If it is 0, use byte mode only.

### CIS tuples

Each tuple is a code byte, a length byte (`TPL_LINK`) and the body. The data comes from the device, so these limits apply to every read:

- The common and function CIS lie in function 0, **0x1000 to 0x17FFF** inclusive [STANDARD]. Reject a pointer outside it. The code, length and whole body of each tuple must stay inside it. Check before reading, without address wrap.
- Code 0x00 is a one-byte filler with no length byte. Code 0xff ends the list and has no length byte.
- **`TPL_LINK` = 0xff marks the last tuple** [STANDARD] (SDIO 3.00 §16.2). Its body may hold up to 255 bytes. Keep the valid fields that lie inside the range above, then end the walk: never advance to another tuple.
- Check the tuple's length against the last column before reading a field. A shorter tuple leaves that field absent, not zero.

| Code | Tuple | Fields wanted, as body offsets | Least length |
| --- | --- | --- | --- |
| 0x20 | MANFID | Vendor ID at 0, device ID at 2, both u16, low byte first | 4 |
| 0x21 | FUNCID | 0x0c for SDIO, at 0 | 1 |
| 0x22 | FUNCE, common CIS | Type 0 at 0, largest function 0 block at 1 (u16), highest speed code at 3 | 4 |
| 0x22 | FUNCE, function CIS | Type 1 at 0, largest block at 12 (u16), enable timeout at 28 (u16, units of 10 ms) | 14 for the block size, 30 for the timeout |
| 0x15 | VERS_1 | Product strings, if present | 2, then bounded by the length |

### Bus speed

| Mode | Highest clock | Tuning |
| --- | --- | --- |
| SDR12 | 25 MHz | No |
| SDR25 | 50 MHz | No |
| SDR50 | 100 MHz | If the host controller needs it |
| SDR104 | 208 MHz, here at most 150 MHz | **Required** |

- Start in 1-bit mode at 400 kHz or less, then use 4 bits at SDR12, with CCCR 0x07 bit 7 set. Stay there until Gate 4 works.
- Tuning reads the standard 64-byte block with CMD19, up to 40 times, while the sample phase moves. Take the centre of the longest passing range. Tune again after a power cycle or a CRC error.
- Block size: the stock system uses **256 bytes** on function 2 [VERIFIED-HW]. Use that: the CIS of every function allows up to 512 [VERIFIED-HW]. [UNKNOWN] The size the stock system uses for the other functions, and whether the firmware download uses 256 too.

### Enabling a function

Set its block size, set its bit in 0x02, then read 0x03 until its bit is set or the CIS timeout passes. Enable interrupts only once there is a proven way to clear the cause in the chip.

## 4. Firmware load

### Owner's files

| Fact | Status |
| --- | --- |
| The files are in `/lib/firmware`, with the names and sizes below | [VERIFIED-HW] |
| Lookups of `RegData_01_4366.bin` and `RegData_00_4366.bin` fail as not found, and Wi-Fi still works | [VERIFIED-HW] |
| Vendor release in public use: 2.2.3.94 | [COMMUNITY-RE]. The robot's own release is not recorded. |
| The stock Wi-Fi driver also loads the **Bluetooth** firmware over SDIO, and Bluetooth answers only after that | [COMMUNITY-RE]. Not yet checked on the owned robot. |
| Version of each file, and which file goes to which CPU | [UNKNOWN] |

| File [VERIFIED-HW] | Bytes | Role suggested by the name only [PROVISIONAL] |
| --- | --- | --- |
| `wq9201_fw_wifi_1_1_sdio.bin` | 330,396 | Wi-Fi subsystem firmware |
| `wq9201_fw_dtop_1_1_sdio.bin` | 106,612 | Top-level subsystem firmware |
| `wq9201_fw_bt_1_1_uart.bin` | 51,324 | Bluetooth subsystem firmware |
| `wq9201_phy_1_1_4366_0102.bin` | 12,288 | Radio settings |
| `wq9201_oem_1_1_0366.bin` | 256 | Board settings |
| `wq_wlan_settings.ini` | 231 | Text settings |

These are the files of one stock release: another release may differ. A size check catches a wrong or cut file, but does not prove its content.

The running stock system's root partition is `rootfs_b`, partition 6, ext4 on the inspected robot [VERIFIED-HW]. Whether `/lib/firmware` sits directly on that partition (rather than a separate mount or overlay) has not yet been checked directly [PROVISIONAL]; confirm its backing mount at Gate 0. **MakepadOS reads those files read-only from the owner's eMMC at run time, and never commits, bundles or redistributes them. It must open that partition read-only and never write to it.** Do not replay its journal. The other slot is marked bad and may hold no usable files. Find the partition by its label and unique GUID, not by its number alone. The reference lengths are in the table above. The SHA-256 list is still to be made. It stays on the owner's machine, outside the repository, and is not written to the robot.

The settings file belongs to the same set. [UNKNOWN] Which of its keys only steer the Linux driver and which reach the firmware. Regulatory and calibration values matter for legal transmission, so do not enable the transmitter while that is open.

### Download protocol

| Item | Status |
| --- | --- |
| Boot-ROM state after reset, and how the host detects it | [UNKNOWN] |
| Chip and revision register | [UNKNOWN] |
| Window or address scheme for chip RAM | [UNKNOWN] |
| File container, sections, load addresses, entry points | [UNKNOWN] |
| Function, address mode and size of each CMD53 chunk, and any header before the data | [UNKNOWN] |
| Checksum or signature step and its result | [UNKNOWN] |
| Order of the Wi-Fi, Bluetooth and top-level images | [UNKNOWN] |
| Start doorbell | [UNKNOWN] |
| Ready bit, message or interrupt | [UNKNOWN] |
| Whether the card drops off the bus and must be enumerated again after start | [UNKNOWN] |

An accepted CMD53 proves only that the bytes crossed the bus. Success needs the chip's own ready signal. On any failure, stop SDIO and report the step. Leave `WIFI_REG_ON` as it is, unless the [shared radio shutdown](#shared-radio-power) has been completed. Do not reload into a running chip: a forced reload left SDIO stuck on the same robot family until a reboot [COMMUNITY-RE].

As a scale for timeouts: on another board with this chip, `wlan0` appears about 7 s after boot [COMMUNITY-RE]. That includes the system start, so it is not a load time.

## 5. Control protocol

### Division of work

| Observation | Meaning |
| --- | --- |
| The stock system presents an Ethernet interface `wlan0`, whose parent is SDIO function 2, and a second one, `p2p0` [VERIFIED-HW] | The stock driver offers Linux an Ethernet view of the link. Which side converts 802.11 frames is not proven by this. |

[UNKNOWN] Whether association, roaming and scanning run in the firmware (FullMAC) or on the host, how long a scan takes, whether data flows during one, and how a failed roam is reported. Gate 0 must observe these. No timeout or link-state rule can be derived yet.

### Message framing

[UNKNOWN] for every field: header length, byte order, message ID, sequence number, interface or station index, payload length, status, padding, checksum, and how a confirmation is told apart from an indication. The radio IP supplier is public, but message numbers of other chips that use the same IP are not evidence for this one.

Unconfirmed assumptions, to be tested by capture and not relied on:

- [PROVISIONAL] The chip answers a request with a confirmation and also sends unsolicited indications, possibly in between.
- [PROVISIONAL] Some field ties a confirmation to its request. Whether that is a sequence number, the message ID or order alone is [UNKNOWN].

Safety limit: any length the chip supplies is untrusted and must be checked against the bytes actually received.

### Messages needed for a station

These are roles a station generally needs, not observed messages. The whole table is [PROVISIONAL]: this chip may merge, split or omit them. IDs and layouts are all [UNKNOWN].

| Role | Request carries | Success is |
| --- | --- | --- |
| Start and version | Nothing, or start parameters | A version that matches the loaded file |
| `GET_MAC` | Interface | Six bytes, unicast, not zero, equal to the stock address. [UNKNOWN] eFuse or settings file |
| Set region | Country | A readback, or a status |
| Add interface | Station type, address | An interface index |
| `SCAN` | Channels, SSIDs, passive or active | Result indications, then an end indication |
| `CONNECT` | SSID, BSSID, channel, cipher, key management, IEs, and possibly the PMK | A connect indication with status 0 |
| `ADD_KEY` / open port | Key, index, pairwise or group, peer | A status. Needed only if the host owns the handshake |
| `DISCONNECT` | Reason code | A disconnect indication |
| `LINK_STATUS` | Interface | An indication, with reason on loss, or a query for signal and rate |
| `SET_POWER_SAVE` | Interface, on or off | A status. Keep it off until Gate 4 passes |

### WPA2-Personal

[STANDARD-UNCHECKED] The key management suite is 00-0F-AC:2 and the cipher is CCMP-128, 00-0F-AC:4. The PMK is PBKDF2-HMAC-SHA1 of the passphrase and SSID, 4096 rounds, 32 bytes. EAPOL frames use EtherType 0x888e.

[UNKNOWN] Which side owns the four-way handshake. Both alternatives below, and everything they imply, are unconfirmed for this chip:

- [PROVISIONAL] **Firmware owns it:** the connect request may carry the PMK or passphrase, and EAPOL frames may stay hidden from the host. Firmware ownership proves neither.
- [PROVISIONAL] **Host owns it:** EAPOL frames pass both ways before the port opens. The host derives the 48-byte pairwise key, installs its last 16 bytes and the group key, then opens the port. Group rekeying continues for as long as the link is up.

On the stock system, `iw phy` shows whether the driver offers the handshake as an offload. Never log the passphrase, PMK or keys. Another board joined both WPA2-PSK and WPA3 networks that require protected management frames with the stock software [COMMUNITY-RE].

## 6. Data path

| Item | Status |
| --- | --- |
| Transmit descriptor or header, its size and alignment | [UNKNOWN] |
| Receive header, status, payload offset | [UNKNOWN] |
| Payload form: Ethernet or 802.11 | [UNKNOWN] |
| Function and address of the transmit and receive ports | [PROVISIONAL] Function 2, from one write at 0x000e4 and one read at 0x000d0, [below](#gate-0-live-steady-state-sdio-wire-observations). [UNKNOWN] Whether the address is fixed or carries a length, queue or credit |
| How the host learns the receive length | [UNKNOWN] |
| Aggregation in either direction, its unit, layout and padding | [UNKNOWN] |
| Flow control: whether transmit credits exist, what carries them, when a buffer is returned | [UNKNOWN] |
| Interrupt status, mask and clear registers | The stock system masks function 2 through CCCR 0x04 [VERIFIED-HW]. [UNKNOWN] The chip's own status and clear registers |

Until the clear operation is known, a driver cannot use the interrupt safely: the level stays active and fires again at once. In 4-bit mode the SDIO interrupt is on data line 1 and is valid only in the interrupt period [STANDARD-UNCHECKED]. CCCR 0x05 shows which function asks for service, but reading it does not clear the cause.

### Gate 0 Live Steady-State SDIO Wire Observations

[VERIFIED-HW] for commands, addresses, sizes, directions and order, decoded from the stock kernel's MMC request trace with [the argument layouts](#argument-layouts). The excerpt holds **32 commands on `mmc2` over 51 ms**, with Wi-Fi connected. All 32 finished without error. No CMD53 payload was captured. Every meaning given below is [PROVISIONAL].

**Registers, all in function 0 by CMD52:**

| Address | Access | Values seen |
| --- | --- | --- |
| 0x00004, interrupt enable | Read, write | 0x0f: master and functions 1, 2, 3. 0x0b: the same with **function 2 masked** |
| 0x00005, interrupt pending | Read | 0x00, then 0x04: function 2 pending |
| 0x000f7 | Write | 0x02, twice |
| 0x000f9 | Write | 0x02, once |
| 0x000ea | Read | 0x02 after each write to 0x000f7, 0x00 after the write to 0x000f9 |

No write asks for a read-back (bit 27 is 0), so the byte in its reply does not prove the register's new value. Later reads of 0x00004 do return the value written.

0x000f7 and 0x000f9 behave like a set and clear pair for bit 1, with the state in 0x000ea [PROVISIONAL]. [UNKNOWN] What that bit means.

**Data, by CMD53, all at a fixed address (bit 26 is 0):**

| Function | Address | Direction | Mode and size | Seen |
| --- | --- | --- | --- | --- |
| **0** | 0x09000 | Read | Byte mode, 256 bytes | 4 times |
| 2 | 0x000e4 | Write | Byte mode, 256 bytes | Once |
| 2 | 0x000d0 | Read | Block mode, 2 blocks of 256 bytes | Once |

The block-mode read shows that function 2's block size is 256. The 0x09000 read is in **function 0**, not function 2, although the address lies in the CIS range. It comes before every function 2 transfer seen, so it may be a status block [PROVISIONAL].

**Order of commands:**

| Sequence | Steps |
| --- | --- |
| A, twice | 0x04 = 0x0b · read function 0 0x09000 · 0xf7 = 0x02 · read 0xea · 0x04 = 0x0f |
| B, once | 0x04 = 0x0b · read function 0 0x09000 · write function 2 0x000e4 · 0xf9 = 0x02 · read 0xea · 0x04 = 0x0f |
| C, once | Read 0x05, function 2 pending · 0x04 = 0x0b · read function 0 0x09000 · read function 2 0x000d0 · 0x04 = 0x0f |

Each change of 0x04 follows a read of it (29 commands across sequences A, B and C). The remaining 3 of the 32 captured commands are one idle read of 0x05 returning 0x00 before sequence C, one extra read of 0x04 by the worker thread inside sequence C after the interrupt worker masked function 2, and one trailing read of 0x04 where the capture buffer ended.

**No separate interrupt acknowledge appears.** Sequence C writes nothing but 0x04 between the pending bit and the unmask. Reading 0x09000, or draining 0x000d0, may clear the cause [PROVISIONAL]. The next read of 0x05 was not captured, so this is not settled.

**Still [UNKNOWN], and not derivable from this trace:**

- the boot-ROM firmware download, its load addresses and the start doorbell. These need a cold start or a driver reload under trace;
- the layout of the 256 bytes at 0x09000, and how the host learns the length 512 for the read at 0x000d0;
- every command and data packet header, including 802.11 and Ethernet framing. Trace events do not carry payload, so a cold trace alone does not give these either: see steps 5 and 6 of [section 7](#7-gate-0-capture-plan);
- the use of functions 1 and 3, which saw no transfer.

One sample of an address is not a constant to build from.

### Hardware safety limits

- Memory handed to the host controller's DMA must stay valid and unchanged until that transfer has completed or been stopped.
- [UNKNOWN] When the chip itself has finished with a transmitted frame. A completed CMD53 does not show it.
- After a CRC or timeout error on CMD53, abort the function through CCCR 0x06 before the next transfer [STANDARD-UNCHECKED]. Do not repeat a FIFO write without knowing how much the chip took.
- Any length or count inside a received frame is untrusted. Never read beyond the bytes received.

## 7. Gate 0 capture plan

### Status

| Step | State | Result |
| --- | --- | --- |
| 1 · Identity | **Mostly done** | Seven functions with IDs and classes, and the parent of `wlan0`. Missing: the firmware version the stock system reports |
| 2 · State | **Mostly done** | Bus state, controller snapshot, file names and sizes. Missing: the SHA-256 list, `iw phy`, the interrupt list and the full clock report |
| 3 · Enumeration trace | **Values from MakepadOS** | [One enumeration](#first-enumeration-by-makepados) gives the R4, CMD11, the common ID, CCCR bytes, and each function's ID, class and largest block. No trace of the stock system's enumeration, and no full CIS dump |
| 4 · Command trace | **Steady state only** | 32 commands. Missing: module load to the first `wlan0`, passive scan, connect, ping and disconnect |
| 5 · Payload bytes | **Open** | None captured |
| 6 · Variation | **Open** | None |

For Stage B:

- **Settled:** the identity table, CMD11, the CCCR bytes and block limits above, the stock bus state, block size 256 on function 2, the file names and sizes, and the use of CCCR 0x04 and 0x05.
- **Needs a trace from a cold start:** the firmware download and the start signal.
- **Needs payload evidence as well:** message and frame layouts.

The steady-state trace ran while a network was configured, so it recorded CMD52 data bytes that the [payload limits](#payload-limits) rule out for that phase. Only the single-byte register values listed in section 6 appeared in the CMD52 arguments and responses (and `mmc_request_*` tracepoints record no CMD53 data payloads), though unknown vendor-register semantics cannot be ruled out categorically. **Do not repeat it that way.** The limits below apply to every further capture.

### Plan

This turns the unknowns into owned-hardware evidence. It runs on the stock system and needs the owner's approval, because steps 3 to 5 stop Wi-Fi and may stop Bluetooth. It writes no file to the robot's storage: trace settings live in the kernel's volatile interfaces, and all output, including the checksum list, is streamed over USB to the owner's machine.

**Use the USB network link for the session.** A Wi-Fi session would cut itself off, and its own traffic would fill the capture. Complete the [shared radio shutdown](#shared-radio-power) preparation before steps 3 to 5.

1. **Read identity.** `vendor`, `device`, `class`, `modalias` and `uevent` under `/sys/bus/sdio/devices/*`. The number of functions is the number of entries for the card. Record the stock `wlan0` MAC address and the firmware version the stock system reports. Keep the address local.
2. **Read state.** Bus mode, clock, width and voltage from the `ios` entry of the SDIO host in debugfs. Firmware file paths, sizes and SHA-256. Module parameters. `iw phy`. The interrupt list. The full clock report: the existing excerpt omits `SDMMC1`.
3. **Trace enumeration.** Tracing must be running **before the SDIO host scans the bus**. Loading the Wi-Fi module is too late: the card may already be enumerated, and reloading a function driver does not promise a new scan. Rebinding the SDIO host controller with tracing on is one candidate [PROVISIONAL]. The capture counts only if it shows CMD5. If it does not, stop: tracing from boot would change the boot settings and needs separate approval. Required results:
   - every CMD5 argument and its R4, including the function count, voltage window and `S18A`;
   - whether CMD11 was sent, its response, its place relative to CMD3, and the bus voltage before and after;
   - the CMD3 and CMD7 responses;
   - the CMD52 arguments and R5 bytes for the CCCR, every FBR, the **common CIS** and **each function's CIS**. The stock kernel may read only part of these. List any missing range as missing.
4. **Trace commands.** The kernel's MMC request trace events report opcode, argument, response, block size and count. That gives the function, address, direction and size of CMD52 and CMD53 through [the argument layout](#argument-layouts). Record module load to the first `wlan0`, then one passive scan, one connect, one ping of a known size and one disconnect. Keep the stock system from joining a saved network by itself until the connect step. The connect step starts the sensitive phase, which is **metadata only**. The trace events also hold the data byte of each CMD52, and the kernel records event fields in its trace buffer before any user program can read them, so stripping them afterwards is too late. **Before any network is configured**, disable these events and every payload probe, or use a trace point that leaves the data out before it records. [UNKNOWN] Whether the stock kernel offers one. If not, the sensitive phase has no command trace. Enable the events again only once no network is configured and the link is down.
5. **Read selected payload bytes.** Only within the limits below. A dynamic probe on the kernel's own exported SDIO transfer functions could supply them. [UNKNOWN] Whether the stock kernel has dynamic probes enabled.
6. **Vary one thing at a time.** Two channels, two frame lengths, two lengths of network name. A field that follows the change is identified. One capture is not enough.

### Payload limits

| Phase | Allowed |
| --- | --- |
| Firmware download, before any network is configured | At most the first 64 bytes of a transfer, and **never more than its actual length**. Compared with the owned files to find offsets, chunk headers and load addresses. |
| Version, MAC and passive scan exchanges, with no network configured | Same limit. Keep the results local: they hold addresses and network names. |
| Connect, key installation, EAPOL, rekey, disconnect, and all traffic while a network is configured | **Metadata only**: time, direction, function, address and length. Payload and CMD52 trace events are disabled, or redacted before they are recorded, as in step 4. No CMD53 payload byte and no CMD52 data byte may enter the kernel trace buffer. |
| A byte range in that last phase | None, header bytes included, unless the layout of **that specific message** has independently established safe ranges. A header seen in other messages does not establish this. Never past the actual transfer length. |

If the phase is uncertain, use metadata only. Connect and key message layouts may therefore stay [UNKNOWN] after Gate 0. That is accepted.

| Rule | Reason |
| --- | --- |
| Use a test access point with a throwaway passphrase, **and** keep to the payload limits | A throwaway passphrase does not permit logging it, the PMK or any key |
| Write down offsets, sizes and values, never file contents | The captures contain proprietary firmware |
| Keep raw captures out of the repository | They also contain addresses and network names |
| Trace with kernel facilities, not by reading the vendor module's code | Keeps the evidence to observed bus behaviour |
| Reload the module or rebind the host once per boot, then reboot. Do not use its forced reset option | Forced reloads have left SDIO stuck |

If this is not enough, the remaining route is a programming guide from WuQi, under terms that allow a public driver. The vendor's driver source is not a permitted Stage A input.

## 8. Bring-up gates

Gate 0 is partly done ([status](#status)). Gate 1 has run once, with every value as expected, and has not passed: no power cycle was made. All later gates are pending, and each needs the one before it. A result records the gate, the values seen and the first failing step. Network names, addresses and keys stay local.

| Gate | Action | Pass |
| --- | --- | --- |
| **0 · Stock system** | The capture plan above | Vendor and device ID, function count, R4 with `S18A`, observed CMD11 behaviour, common and per-function CIS baselines, firmware file list with checksums, stock firmware version and MAC address, and a command trace from load to the passive scan. Connect to ping adds metadata only where step 4 allows it. This card is updated and its marks raised |
| **1 · Enumeration** | Bluetooth quiesced. Power on, CMD0, CMD5, the voltage branch, CMD3, CMD7, then CMD52 reads of CCCR, FBR and CIS. The only register writes are the I/O reset and CCCR 0x07 (width, with bit 7 set). No CMD53, no function enable, no chip register | R4, `S18A`, IDs, function count and CIS match Gate 0 over ten power cycles, each after the shared radio shutdown. The baseline for the values the stock system did not report is [the first enumeration](#first-enumeration-by-makepados) |
| **2 · Firmware** | Read the files read-only from eMMC, check them against the Gate 0 list, check the CMD53 conditions, load, wait for ready, then ask for version and MAC address | The ready signal, the version recorded at Gate 0 and the stock MAC address recorded at Gate 0. **Needs section 4, and the framing, version and `GET_MAC` parts of section 5** |
| **3 · Scan** | One passive scan | The scan's end is reported, and the test access point is in the results. **Needs the scan parts of section 5** |
| **4 · Network** | Connect with WPA2-PSK, DHCP, ping, then a TCP run | A lease, replies both ways, 10 minutes of TCP with no data error or stall, a clean disconnect and reconnect. **Needs the rest of section 5, and section 6** |

After Gate 4, raise the bus speed one mode at a time, with a data comparison at each. Then check that Bluetooth still works beside Wi-Fi.

**Ready for Stage B now.** Seen to work on the card: the command encoding, response checks, the `S18A` = 1 branch, CIS limits and the seven-function identity check. Against a simulated card only: the other voltage branches, the power sequence, and the file name and size check. Sections 4 to 6 supply no protocol constants to build from: the addresses observed in section 6 are for comparison with later traces.

## 9. Open unknowns

| Unknown | Settled by |
| --- | --- |
| CIS fields beyond the IDs and largest blocks, such as the enable timeouts | Gate 1 |
| Use of functions 1 and 3 to 7, and the block sizes the stock system sets | Gate 0 step 4 |
| Firmware file roles and version | Gate 0 steps 1, 4 and 5 |
| RAM window, load addresses, chunk format, start and ready | Gate 0 steps 4 and 5 |
| Whether the ROM checks signatures | Vendor document. Chip behaviour can suggest it, not prove it |
| Message header, IDs and nonsecret payloads | Gate 0 steps 5 and 6 |
| Connect and key message layouts | Vendor document. The payload limits may keep these out of Gate 0 |
| Where association, roaming and scanning run, and scan duration | `iw phy` and the timing in Gate 0 step 4 |
| Owner of the WPA2 handshake | `iw phy`, and whether the host network interface sees EAPOL frames (count only) |
| Frame headers, aggregation, credit | Transfer sizes in Gate 0 step 4. Content only from ranges the payload limits allow |
| Interrupt cause and clear registers, meaning of function 0 0x09000, 0xea, 0xf7 and 0xf9 | A longer CMD52 and CMD53 pattern around each interrupt in Gate 0 step 4, then step 5 |
| Meaning and use of `WIFI_WAKE_HOST` | Interrupt list, line level during traffic |
| 32 kHz source, module supply rail | Board schematic, or the maker |
| Minimum off time with the pads pulled down, link between the Wi-Fi and Bluetooth enables | Power-cycle tests at Gate 1 with Bluetooth quiesced |
| SDIO interrupt bit in the RK3566 host controller: bit 24 is likely, and was seen set with bit 16 clear | RK3566 TRM, or `RINTSTS` beside CCCR 0x05 |
| Region and calibration data path | Gate 0 step 5 and the settings file |

## Sources

- Owned robot: device tree, GPIO report, clock report excerpt, interface and module lists, partition report, SDIO function list, MMC host state and register snapshot, kernel log excerpt, firmware directory listing, and MMC request trace. Raw files are kept out of the repository.
- WuQi, [WQ9201 product brief](https://www.wuqi-micro.com/Public/Uploads/uploadfile2/files/20231023/WQ9201EN.pdf) and [product page](https://www.wuqi-micro.com/en/product-center/digital-wifi-chip/11).
- Pollen Robotics, [beta board notes](https://github.com/pollen-robotics/microduck_yocto/blob/main/docs/agents/beta-board.md): chip name, vendor ID, file pattern, Bluetooth order, forced reload fault.
- [Notes for another WQ9201S board](https://github.com/bbangert/nerves_system_recomputer_rk3576): settings file, start time, WPA2 and WPA3 results.
- SD Association, [SDIO Simplified Specification 3.00][sdio3].

[sdio3]: https://www.sdcard.org/cms/wp-content/themes/sdcard-org/dl.php?f=PartE1_SDIO_Simplified_Specification_Ver3.00.pdf
